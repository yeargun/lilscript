//! Field initializers become the stores they make.
//!
//! A class's `init` that only stores its parameters (and literals) into
//! fields of its receiver is a function `(o,a,b)=>{o.x=a;o.y=b}`, called once
//! per construction right after the object's own literal:
//! `let o={x:null,y:null};f(o,v,w);`. At such a call it becomes its stores,
//! `o.x=v;o.y=w;`, which the store fold then writes into the literal,
//! `let o={x:v,y:w}`: a construction is its literal, and a function every
//! construction called goes.
//!
//! The rewrite is exact where it applies:
//! * The object is fresh: the call directly follows its literal, and no
//!   argument mentions it, so nothing can observe the stores' interleaving
//!   with the arguments' evaluation.
//! * Arguments keep their order: those with effects are read by the stores
//!   in argument order, and an argument no store reads runs nothing.
//! * A parameter the body defaults (`if(a===void 0)a=D`) receives a literal
//!   at the call, so the default is decided here: `D` for `void 0`, else the
//!   literal itself. Any other argument keeps the call.
//! * The body reads no frame of its own and suspends nothing. Each such
//!   call is rewritten on its own; other uses keep calling the function,
//!   which its binding (never assigned) always holds.
//!
//! The stores target keys the object's literal already has: an own data
//! property shadows any inherited setter, so the fold that takes them needs
//! no assumption about the builtins (R10).
use super::*;
use crate::compilation_policy::WorkKind::Analysis;

/// A field-initializing body: the defaults it applies to parameters, and its
/// stores in order.
struct Initializer {
    function: FunctionId,
    /// For each parameter, the literal the body gives it for `undefined`.
    defaults: Vec<Option<Literal>>,
    /// Each store: the key, and the parameter or literal it stores.
    stores: Vec<(String, Stored)>,
}

#[derive(Clone)]
enum Stored {
    Parameter(usize),
    Literal(Literal),
}

impl Module {
    /// Rewrite each field-initializer call that follows its object's literal
    /// into the stores it makes. Returns how many calls.
    pub(crate) fn inline_initializers(
        &mut self,
        budget: &mut AllocationBudget<'_>,
    ) -> Result<usize, AllocationError> {
        self.with_reach_tree(budget, |module, reach, budget| {
            let mut call_statements = vec![0usize; module.bindings.len()];
            for &region in &reach.regions {
                for statement in &module.regions[region.index()].statements {
                    budget.work(Analysis, 1)?;
                    if let Some((callee, _)) = module.call_statement(statement) {
                        call_statements[callee.index()] += 1;
                    }
                }
            }
            let mut initializers: Vec<Option<(RegionId, usize, Initializer)>> = Vec::new();
            for &region in &reach.regions {
                for (at, statement) in module.regions[region.index()].statements.iter().enumerate()
                {
                    budget.work(Analysis, 1)?;
                    let Statement::Let {
                        binding,
                        value: Some(value),
                    } = *statement
                    else {
                        continue;
                    };
                    let Expr::Function(function) = module.expressions[value.index()] else {
                        continue;
                    };
                    // Each qualifying construction is rewritten on its own: other
                    // uses keep calling the function, which the binding always
                    // holds.
                    if !reach.bindings[binding.index()].fixed()
                        || module.bindings[binding.index()].pinned
                        || call_statements[binding.index()] == 0
                    {
                        continue;
                    }
                    if let Some(initializer) = module.initializer(function) {
                        if initializers.len() <= binding.index() {
                            initializers.resize_with(binding.index() + 1, || None);
                        }
                        initializers[binding.index()] = Some((region, at, initializer));
                    }
                }
            }
            if initializers.iter().all(Option::is_none) {
                return Ok(0);
            }
            // A call must run after the declaration: the declaring region's
            // statement holding it follows the declaration and hoists nothing.
            let parents = module.region_parents(budget)?;
            let follows = |site: (RegionId, usize), declaring: RegionId, at: usize| {
                let mut path = site;
                for _ in 0..verify::MAX_NESTING * 4 {
                    if path.0 == declaring {
                        return path.1 > at
                            && !matches!(
                                module.regions[declaring.index()].statements[path.1],
                                Statement::Function { .. }
                            );
                    }
                    match parents[path.0.index()] {
                        Some(parent) => path = parent,
                        None => return false,
                    }
                }
                false
            };
            let mut sites = Vec::new();
            for &region in &reach.regions {
                let statements = &module.regions[region.index()].statements;
                for index in 1..statements.len() {
                    budget.work(Analysis, 1)?;
                    let Some((callee, call)) = module.call_statement(&statements[index]) else {
                        continue;
                    };
                    let Some(Some((declaring, at, initializer))) = initializers.get(callee.index())
                    else {
                        continue;
                    };
                    if !follows((region, index), *declaring, *at) {
                        continue;
                    }
                    if let Some(stores) =
                        module.site_stores(initializer, call, &statements[index - 1], budget)?
                    {
                        sites.push((region, index, stores));
                    }
                }
            }
            let count = sites.len();
            for (region, index, stores) in sites.into_iter().rev() {
                let mut replacement = Vec::with_capacity(stores.len());
                for (object, key, value) in stores {
                    let object = module.expression_in(Expr::Binding(object), None, budget)?;
                    let target = module.expression_in(
                        Expr::Member {
                            object,
                            property: Property::Named(key),
                        },
                        None,
                        budget,
                    )?;
                    let value = match value {
                        Value::Moved(id) => id,
                        Value::Literal(literal) => {
                            module.expression_in(Expr::Literal(literal), None, budget)?
                        }
                    };
                    let assign =
                        module.expression_in(Expr::Assign { target, value }, None, budget)?;
                    replacement.push(Statement::Evaluate(assign));
                }
                let count = replacement.len();
                // Each store the initializer became keeps its statement's row.
                module.splice_statements(region.index(), index..index + 1, replacement, |rows| {
                    vec![rows[0]; count]
                });
            }
            Ok(count)
        })?
    }

    /// An initializer's store that writes, before anything can see the
    /// object, the value every construction's fresh literal already holds
    /// is no store at all: `let o={a:null,m:new Map};init(o,x)` with
    /// `init=(p,x)=>{p.a=null;p.m=new Map;…}` keeps the literal and loses
    /// both stores. The literal's key order and layout stay as they are.
    ///
    /// A construction is `let o={…};init(o,…)` or `(o={…},init(o,…),o)`, the
    /// arguments not mentioning `o`; every use of `init` must be one (or the
    /// initializer is created at its one construction). In the body, a
    /// statement that does not mention the receiver cannot see the fresh
    /// object, so the walk passes it; it stops at the first other statement
    /// that mentions the receiver. Values are inert (literals, functions
    /// excepted, arrays and objects of them, empty Maps and Sets), so a
    /// fresh one equal in shape is as good as the literal's. Returns how
    /// many stores went.
    pub(crate) fn drop_redundant_init_stores(
        &mut self,
        budget: &mut AllocationBudget<'_>,
    ) -> Result<usize, AllocationError> {
        let dropped = self.with_reach_tree(budget, |module, reach, budget| {
            // Every construction: its initializer, its literal, and where its
            // call stands.
            let mut constructions: Vec<(Initialized, ExprId, Site)> = Vec::new();
            let mut callee_sites = vec![0usize; module.bindings.len()];
            let mut declared: Vec<Option<FunctionId>> = vec![None; module.bindings.len()];
            // The classes bindings always hold, for `super(...)` to find its base.
            let mut held: Vec<Option<ExprId>> = vec![None; module.bindings.len()];
            for &region in &reach.regions {
                let statements = &module.regions[region.index()].statements;
                for (index, statement) in statements.iter().enumerate() {
                    budget.work(Analysis, 1)?;
                    if let Statement::Let {
                        binding,
                        value: Some(value),
                    } = *statement
                    {
                        match module.expressions[value.index()] {
                            Expr::Function(function) => declared[binding.index()] = Some(function),
                            // An export is no write: `extends` reads the
                            // binding once, as the class is created.
                            Expr::Class { .. } if !reach.bindings[binding.index()].written => {
                                held[binding.index()] = Some(value);
                            }
                            _ => {}
                        }
                    }
                    // `let o={…};init(o,…)`
                    if index > 0 {
                        if let (
                            Statement::Let {
                                binding: object,
                                value: Some(literal),
                            },
                            Statement::Evaluate(call),
                        ) = (&statements[index - 1], statement)
                        {
                            if let Some(site) = module.construction(*call, *object, *literal, budget)? {
                                if let Initialized::Named(callee) = site {
                                    callee_sites[callee.index()] += 1;
                                }
                                constructions.push((
                                    site,
                                    *literal,
                                    Site::Statement(region, index, *call),
                                ));
                            }
                        }
                    }
                }
            }
            // `(o={…},init(o,…),o)`
            for &(id, _) in &reach.expressions {
                budget.work(Analysis, 1)?;
                let Expr::Sequence(items) = &module.expressions[id.index()] else {
                    continue;
                };
                for (at, pair) in items.windows(2).enumerate() {
                    let Expr::Assign { target, value } = module.expressions[pair[0].index()] else {
                        continue;
                    };
                    let Expr::Binding(object) = module.expressions[target.index()] else {
                        continue;
                    };
                    if let Some(site) = module.construction(pair[1], object, value, budget)? {
                        if let Initialized::Named(callee) = site {
                            callee_sites[callee.index()] += 1;
                        }
                        constructions.push((site, value, Site::Item(id, at + 1, pair[1])));
                    }
                }
            }
            // An initializer qualifies when all its uses are constructions: a
            // named one by count, one created at its call by being there.
            let mut sites: Vec<(FunctionId, Vec<ExprId>, Vec<Site>)> = Vec::new();
            for &(initialized, literal, site) in &constructions {
                budget.work(Analysis, 1)?;
                let function = match initialized {
                    Initialized::Created(function) => function,
                    Initialized::Named(binding) => {
                        let Some(function) = declared[binding.index()] else {
                            continue;
                        };
                        if !reach.bindings[binding.index()].fixed()
                            || module.bindings[binding.index()].pinned
                            || reach.bindings[binding.index()].mentions != callee_sites[binding.index()]
                        {
                            continue;
                        }
                        function
                    }
                };
                match sites.iter_mut().find(|(found, _, _)| *found == function) {
                    Some((_, literals, calls)) => {
                        literals.push(literal);
                        calls.push(site);
                    }
                    None => sites.push((function, vec![literal], vec![site])),
                }
            }
            let mut dropped = 0;
            // Calls of initializers left with nothing to do.
            let mut emptied: Vec<Site> = Vec::new();
            for (function, literals, calls) in sites {
                budget.work(Analysis, 1)?;
                let Some(&receiver) = module.functions[function.index()].parameters.first() else {
                    continue;
                };
                let body = module.functions[function.index()].body;
                let mut seen: Vec<String> = Vec::new();
                let mut redundant = Vec::new();
                for (at, statement) in module.regions[body.index()].statements.iter().enumerate() {
                    budget.work(Analysis, 1)?;
                    if !module.statement_mentions(statement, receiver) {
                        continue;
                    }
                    let Statement::Evaluate(store) = *statement else {
                        break;
                    };
                    let Some((Property::Named(key), value)) = module.object_store(store, receiver) else {
                        break;
                    };
                    if module.mentions_within(value, receiver, budget)? {
                        break;
                    }
                    if seen.contains(&key) {
                        continue;
                    }
                    seen.push(key.clone());
                    if !module.inert_value(value, budget)?
                        || matches!(module.expressions[value.index()], Expr::Function(_))
                    {
                        continue;
                    }
                    let mut everywhere = true;
                    for &literal in &literals {
                        let Expr::Object(entries) = &module.expressions[literal.index()] else {
                            everywhere = false;
                            break;
                        };
                        let held = entries
                            .iter()
                            .rev()
                            .find(|(entry, _)| matches!(entry, Property::Named(name) if *name == key));
                        everywhere &= held.is_some_and(|&(_, held)| module.same_inert(held, value));
                    }
                    if everywhere {
                        redundant.push(at);
                    }
                }
                for &at in redundant.iter().rev() {
                    module.remove_statement(body.index(), at);
                }
                dropped += redundant.len();
                if module.regions[body.index()].statements.is_empty()
                    && !module.functions[function.index()]
                        .parameters
                        .iter()
                        .any(|parameter| module.bindings[parameter.index()].pinned)
                {
                    for &site in &calls {
                        let call = match site {
                            Site::Statement(_, _, call) | Site::Item(_, _, call) => call,
                        };
                        let Expr::Call { arguments, .. } = &module.expressions[call.index()] else {
                            continue;
                        };
                        let mut inert = true;
                        for &argument in &arguments[1..] {
                            inert = inert && module.inert_value(argument, budget)?;
                        }
                        if inert {
                            emptied.push(site);
                        }
                    }
                }
            }
            // Remove those calls: statements from the last, items likewise.
            emptied.sort_unstable_by_key(|site| match *site {
                Site::Statement(region, index, _) => std::cmp::Reverse((0, region.index(), index)),
                Site::Item(sequence, at, _) => std::cmp::Reverse((1, sequence.index(), at)),
            });
            for site in emptied {
                match site {
                    Site::Statement(region, _, call) => {
                        // Found again: an emptied body may have shifted it.
                        let Some(index) = module.regions[region.index()]
                            .statements
                            .iter()
                            .position(|statement| matches!(statement, Statement::Evaluate(found) if *found == call))
                        else {
                            continue;
                        };
                        module.remove_statement(region.index(), index);
                    }
                    Site::Item(sequence, _, call) => {
                        if let Expr::Sequence(items) = &module.expressions[sequence.index()] {
                            if let Some(at) = items.iter().position(|&item| item == call) {
                                if items.len() > 2 {
                                    if let Expr::Sequence(items) = module.expression_mut(sequence) {
                                        items.remove(at);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            Ok::<_, AllocationError>((dropped, held))
        })??;
        let (dropped, held) = dropped;
        Ok(dropped + self.drop_constructor_placeholders(&held, budget)?)
    }

    /// A published class's constructor first stores each field's default
    /// (`this.f=null`), then its body stores the fields (R3). A default store
    /// is dead when the body stores the field before anything else can see
    /// the instance: no statement in between mentions `this` (an instance
    /// that has not escaped is visible to nothing), and the store's value
    /// does not either. Removing a suffix of the defaults whose own stores
    /// come in the same order keeps the order in which the fields are
    /// created, the key order `Object.keys` observes.
    ///
    /// `held` is, for each binding, the class it always holds.
    pub(crate) fn drop_constructor_placeholders(
        &mut self,
        held: &[Option<ExprId>],
        budget: &mut AllocationBudget<'_>,
    ) -> Result<usize, AllocationError> {
        let mut dropped = 0;
        let mut disordered = false;
        for index in 0..self.expressions.len() {
            budget.work(Analysis, 1)?;
            let Expr::Class {
                constructor: Some(constructor),
                ..
            } = &self.expressions[index]
            else {
                continue;
            };
            let body = self.functions[constructor.index()].body;
            let statements = &self.regions[body.index()].statements;
            // A derived class's defaults follow its `super(...)`. The base
            // constructor creates the instance; when no constructor up the
            // chain lets it escape, nothing but this constructor holds it
            // after `super(...)` returns, as for a root class at its entry.
            let base = match &self.expressions[index] {
                Expr::Class { base, .. } => *base,
                _ => None,
            };
            let mut start = 0;
            // The keys the base constructors create: stores into them are no
            // defaults of this class's own fields.
            let mut inherited: Vec<&str> = Vec::new();
            while start < statements.len()
                && !matches!(statements[start], Statement::Evaluate(store) if self.this_store(store).is_some())
            {
                if let Statement::Evaluate(call) = statements[start] {
                    if let Expr::SuperCall { arguments } = &self.expressions[call.index()] {
                        let mut quiet = true;
                        for &argument in arguments {
                            quiet = quiet && !self.expression_observes_this(argument, budget)?;
                        }
                        if quiet {
                            let kept = match base {
                                Some(base) => self.base_keeps_instance(base, held, budget)?,
                                None => None,
                            };
                            if let Some(keys) = kept {
                                inherited = keys;
                                start += 1;
                                continue;
                            }
                        }
                    }
                }
                if self.statement_observes_this(&statements[start], budget)? {
                    break;
                }
                start += 1;
            }
            let mut defaults: Vec<(usize, &str)> = Vec::new();
            let mut at = start;
            while at < statements.len() {
                budget.work(Analysis, 1)?;
                let Statement::Evaluate(store) = statements[at] else {
                    break;
                };
                let Some((name, value)) = self.this_store(store) else {
                    break;
                };
                if !self.placeholder_value(value, budget)?
                    || defaults.iter().any(|(_, seen)| *seen == name)
                    || inherited.contains(&name)
                {
                    break;
                }
                defaults.push((at, name));
                at += 1;
            }
            if defaults.is_empty() {
                continue;
            }
            // Where the body first stores each default's field.
            let mut first: Vec<Option<usize>> = vec![None; defaults.len()];
            while at < statements.len() {
                budget.work(Analysis, 1)?;
                if let Statement::Evaluate(store) = statements[at] {
                    if let Some((name, value)) = self.this_store(store) {
                        // A closure stored into the instance runs nothing
                        // now, and only the instance holds it.
                        if self.closure_value(value)
                            || !self.expression_observes_this(value, budget)?
                        {
                            if let Some(k) = defaults.iter().position(|(_, field)| *field == name) {
                                first[k].get_or_insert(at);
                            }
                            at += 1;
                            continue;
                        }
                    }
                }
                if self.statement_observes_this(&statements[at], budget)? {
                    break;
                }
                at += 1;
            }
            // The longest suffix of defaults stored again, in their order.
            let mut keep = defaults.len();
            let mut next: Option<usize> = None;
            while keep > 0 {
                let Some(position) = first[keep - 1] else {
                    break;
                };
                if next.is_some_and(|next| position >= next) {
                    break;
                }
                next = Some(position);
                keep -= 1;
            }
            let mut removed: Vec<usize> = defaults[keep..].iter().map(|(at, _)| *at).collect();
            // A default the body stores a parameter over (`this.f=null;…;
            // this.f=p`) takes the parameter in place when nothing between
            // writes it: the field is created at the same point, holding its
            // final value, which nothing could read in between. A closure
            // (`this.f=null;…;this.f=a=>g(this,a)`) takes its place too: its
            // creation runs nothing and its captures are by reference, so it
            // is the same closure created earlier.
            let parameters = &self.functions[constructor.index()].parameters;
            let mut moved: Vec<(usize, usize, ExprId)> = Vec::new();
            for (k, &(at, _)) in defaults[..keep].iter().enumerate() {
                budget.work(Analysis, 1)?;
                let Some(position) = first[k] else { continue };
                let Statement::Evaluate(store) = self.regions[body.index()].statements[position]
                else {
                    continue;
                };
                let Some((_, value)) = self.this_store(store) else {
                    continue;
                };
                let parameter = match self.expressions[value.index()] {
                    Expr::Binding(binding) if parameters.contains(&binding) => Some(binding),
                    Expr::Function(_) => None,
                    _ => continue,
                };
                let mut written = false;
                for between in (at + 1..position).filter(|_| parameter.is_some()) {
                    let statement = &self.regions[body.index()].statements[between];
                    let mut roots: Vec<ExprId> = Vec::new();
                    let mut regions: Vec<RegionId> = Vec::new();
                    statement.visit_expressions(|id| roots.push(id));
                    statement.visit_regions(|id| regions.push(id));
                    while let Some(region) = regions.pop() {
                        for nested in &self.regions[region.index()].statements {
                            nested.visit_expressions(|id| roots.push(id));
                            nested.visit_regions(|id| regions.push(id));
                        }
                    }
                    while let Some(id) = roots.pop() {
                        budget.work(Analysis, 1)?;
                        let expression = &self.expressions[id.index()];
                        if matches!(expression, Expr::Assign { target, .. }
                            if matches!(self.expressions[target.index()], Expr::Binding(found) if Some(found) == parameter))
                        {
                            written = true;
                        }
                        let _ = expression.visit_children(|child| {
                            roots.push(child);
                            Ok::<_, AllocationError>(())
                        });
                    }
                    if written {
                        break;
                    }
                }
                if !written {
                    let Statement::Evaluate(placeholder) =
                        self.regions[body.index()].statements[at]
                    else {
                        continue;
                    };
                    moved.push((position, at, placeholder));
                    let _ = value;
                }
            }
            for &(position, _, placeholder) in &moved {
                let Statement::Evaluate(store) = self.regions[body.index()].statements[position]
                else {
                    continue;
                };
                let Some((_, value)) = self.this_store(store) else {
                    continue;
                };
                let Expr::Assign { target, .. } = self.expressions[placeholder.index()] else {
                    continue;
                };
                // The value node stands later in the arena than the store it
                // now belongs to: expression order is restored below.
                self.set_expression(placeholder, Expr::Assign { target, value });
                disordered = true;
                removed.push(position);
            }
            removed.sort_unstable();
            removed.dedup();
            for &at in removed.iter().rev() {
                self.remove_statement(body.index(), at);
            }
            dropped += removed.len();
        }
        if disordered {
            self.renumber(budget)?;
        }
        Ok(dropped)
    }

    /// Whether constructing through `base` (a class's `extends` operand)
    /// leaves the instance with no one but the derived constructor: every
    /// constructor up the chain is a class this module declares, and none
    /// mentions `this` except to store values that do not mention it.
    /// Then the keys those stores create; otherwise `None`. JavaScript code
    /// that replaces a published class's base (`Object.setPrototypeOf`) is
    /// outside what this assumes.
    fn base_keeps_instance(
        &self,
        base: ExprId,
        held: &[Option<ExprId>],
        budget: &mut AllocationBudget<'_>,
    ) -> Result<Option<Vec<&str>>, AllocationError> {
        let mut base = base;
        let mut keys: Vec<&str> = Vec::new();
        // A chain longer than this is not followed.
        for _ in 0..64 {
            budget.work(Analysis, 1)?;
            let class = match self.expressions[base.index()] {
                Expr::Class { .. } => base,
                Expr::Binding(binding) => match held.get(binding.index()).copied().flatten() {
                    Some(class) => class,
                    None => return Ok(None),
                },
                _ => return Ok(None),
            };
            let Expr::Class {
                base: next,
                constructor,
                ..
            } = &self.expressions[class.index()]
            else {
                return Ok(None);
            };
            if let Some(constructor) = constructor {
                let body = self.functions[constructor.index()].body;
                for statement in &self.regions[body.index()].statements {
                    budget.work(Analysis, 1)?;
                    if let Statement::Evaluate(id) = *statement {
                        if let Some((key, value)) = self.this_store(id) {
                            if self.expression_observes_this(value, budget)? {
                                return Ok(None);
                            }
                            if !keys.contains(&key) {
                                keys.push(key);
                            }
                            continue;
                        }
                        if let Expr::SuperCall { arguments } = &self.expressions[id.index()] {
                            for &argument in arguments {
                                if self.expression_observes_this(argument, budget)? {
                                    return Ok(None);
                                }
                            }
                            continue;
                        }
                    }
                    if self.statement_observes_this(statement, budget)? {
                        return Ok(None);
                    }
                }
            }
            match next {
                Some(next) => base = *next,
                None => return Ok(Some(keys)),
            }
        }
        Ok(None)
    }

    /// A function or arrow expression: evaluating it creates a closure and
    /// runs none of its body.
    fn closure_value(&self, value: ExprId) -> bool {
        matches!(self.expressions[value.index()], Expr::Function(_))
    }

    /// `this.name=value`: a named store into the instance.
    fn this_store(&self, store: ExprId) -> Option<(&str, ExprId)> {
        let Expr::Assign { target, value } = self.expressions[store.index()] else {
            return None;
        };
        let Expr::Member {
            object,
            property: Property::Named(name),
        } = &self.expressions[target.index()]
        else {
            return None;
        };
        (matches!(self.expressions[object.index()], Expr::This) && name != "__proto__")
            .then_some((name.as_str(), value))
    }

    /// A default whose evaluation does nothing: a literal, or an array or
    /// object of them, or a closure (`this.f=a=>{}`), whose creation runs
    /// none of its body.
    fn placeholder_value(
        &self,
        value: ExprId,
        budget: &mut AllocationBudget<'_>,
    ) -> Result<bool, AllocationError> {
        if self.closure_value(value) {
            return Ok(true);
        }
        if self.expression_observes_this(value, budget)? {
            return Ok(false);
        }
        if self.inert_value(value, budget)? {
            return Ok(true);
        }
        // `new Uint8Array(0)`: a builtin construction of literals runs no
        // code under pristine builtins, and its fresh object is unobserved.
        Ok(self.pristine_builtins
            && matches!(&self.expressions[value.index()], Expr::ConstructIntrinsic { arguments, .. }
                if arguments.iter().all(|argument| matches!(self.expressions[argument.index()], Expr::Literal(_)))))
    }

    fn expression_observes_this(
        &self,
        value: ExprId,
        budget: &mut AllocationBudget<'_>,
    ) -> Result<bool, AllocationError> {
        let mut pending = vec![value];
        let mut regions: Vec<RegionId> = Vec::new();
        loop {
            if let Some(id) = pending.pop() {
                budget.work(Analysis, 1)?;
                let expression = &self.expressions[id.index()];
                match expression {
                    Expr::This
                    | Expr::SuperCall { .. }
                    | Expr::SuperMember { .. }
                    | Expr::Function(_)
                    | Expr::Class { .. } => return Ok(true),
                    Expr::Call {
                        invocation: Invocation::DirectEval,
                        ..
                    } => return Ok(true),
                    _ => {}
                }
                expression.visit_children(|child| {
                    pending.push(child);
                    Ok::<_, AllocationError>(())
                })?;
            } else if let Some(region) = regions.pop() {
                for statement in &self.regions[region.index()].statements {
                    statement.visit_expressions(|id| pending.push(id));
                    statement.visit_regions(|id| regions.push(id));
                }
            } else {
                return Ok(false);
            }
        }
    }

    /// Whether a statement mentions the instance anywhere, in its nested
    /// blocks and in any function it creates included.
    fn statement_observes_this(
        &self,
        statement: &Statement,
        budget: &mut AllocationBudget<'_>,
    ) -> Result<bool, AllocationError> {
        if matches!(statement, Statement::Function { .. }) {
            return Ok(true);
        }
        let mut roots: Vec<ExprId> = Vec::new();
        let mut regions: Vec<RegionId> = Vec::new();
        statement.visit_expressions(|id| roots.push(id));
        statement.visit_regions(|id| regions.push(id));
        while let Some(region) = regions.pop() {
            budget.work(Analysis, 1)?;
            for statement in &self.regions[region.index()].statements {
                if matches!(statement, Statement::Function { .. }) {
                    return Ok(true);
                }
                statement.visit_expressions(|id| roots.push(id));
                statement.visit_regions(|id| regions.push(id));
            }
        }
        for root in roots {
            if self.expression_observes_this(root, budget)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// A construction: `init(o,…)` right after `o` receives the literal,
    /// with the other arguments not mentioning `o`: the initializer, created
    /// at the call or named by a binding.
    fn construction(
        &self,
        call: ExprId,
        object: BindingId,
        literal: ExprId,
        budget: &mut AllocationBudget<'_>,
    ) -> Result<Option<Initialized>, AllocationError> {
        if !matches!(self.expressions[literal.index()], Expr::Object(_)) {
            return Ok(None);
        }
        let Expr::Call {
            callee,
            arguments,
            invocation: Invocation::Value | Invocation::Reference,
        } = &self.expressions[call.index()]
        else {
            return Ok(None);
        };
        if !arguments
            .first()
            .is_some_and(|first| matches!(self.expressions[first.index()], Expr::Binding(found) if found == object))
        {
            return Ok(None);
        }
        for &argument in &arguments[1..] {
            if self.mentions_within(argument, object, budget)? {
                return Ok(None);
            }
        }
        Ok(match self.expressions[callee.index()] {
            Expr::Function(function) => Some(Initialized::Created(function)),
            Expr::Binding(binding) => Some(Initialized::Named(binding)),
            _ => None,
        })
    }

    /// Two inert values of the same shape: equal literals (numbers by bits),
    /// arrays and objects of such, or empty Maps or Sets of one kind.
    fn same_inert(&self, left: ExprId, right: ExprId) -> bool {
        match (
            &self.expressions[left.index()],
            &self.expressions[right.index()],
        ) {
            (Expr::Literal(Literal::Number(a)), Expr::Literal(Literal::Number(b))) => {
                a.to_bits() == b.to_bits()
            }
            (Expr::Literal(a), Expr::Literal(b)) => a == b,
            (Expr::Array(a), Expr::Array(b)) => {
                a.len() == b.len() && a.iter().zip(b).all(|(x, y)| self.same_inert(*x, *y))
            }
            (Expr::Object(a), Expr::Object(b)) => {
                a.len() == b.len()
                    && a.iter().zip(b).all(|((kx, x), (ky, y))| match (kx, ky) {
                        (Property::Named(kx), Property::Named(ky)) => {
                            kx == ky && self.same_inert(*x, *y)
                        }
                        _ => false,
                    })
            }
            (
                Expr::ConstructIntrinsic {
                    operation: a,
                    arguments: x,
                },
                Expr::ConstructIntrinsic {
                    operation: b,
                    arguments: y,
                },
            ) => a == b && x.is_empty() && y.is_empty(),
            _ => false,
        }
    }

    /// `f(…);` with a binding callee: the callee and the call.
    fn call_statement(&self, statement: &Statement) -> Option<(BindingId, ExprId)> {
        let Statement::Evaluate(call) = *statement else {
            return None;
        };
        let Expr::Call {
            callee,
            invocation: Invocation::Value | Invocation::Reference,
            ..
        } = &self.expressions[call.index()]
        else {
            return None;
        };
        match self.expressions[callee.index()] {
            Expr::Binding(binding) => Some((binding, call)),
            _ => None,
        }
    }

    /// The initializer `function` is, if its body only defaults parameters
    /// and then stores parameters or literals into its first parameter.
    fn initializer(&self, function: FunctionId) -> Option<Initializer> {
        let declared = &self.functions[function.index()];
        if declared.suspension != Suspension::None
            || declared.length.is_some()
            || declared.strict
            || declared.parameters.is_empty()
            || !self.frame_free(function)
        {
            return None;
        }
        let parameters = &declared.parameters;
        let position = |binding: BindingId| parameters.iter().position(|&p| p == binding);
        let mut defaults = vec![None; parameters.len()];
        let mut stores = Vec::new();
        let mut read = vec![false; parameters.len()];
        let statements = &self.regions[declared.body.index()].statements;
        for (at, statement) in statements.iter().enumerate() {
            match statement {
                // `if(p===void 0)p=D`, before any store.
                Statement::If {
                    condition,
                    yes,
                    no: None,
                } if stores.is_empty() => {
                    let Expr::Binary {
                        op: Binary::StrictEqual,
                        left,
                        right,
                    } = &self.expressions[condition.index()]
                    else {
                        return None;
                    };
                    let tested = match (
                        &self.expressions[left.index()],
                        &self.expressions[right.index()],
                    ) {
                        (Expr::Binding(tested), Expr::Literal(Literal::Undefined))
                        | (Expr::Literal(Literal::Undefined), Expr::Binding(tested)) => *tested,
                        _ => return None,
                    };
                    let index = position(tested).filter(|&index| index > 0)?;
                    let [Statement::Evaluate(assign)] = self.regions[yes.index()].statements[..]
                    else {
                        return None;
                    };
                    let Expr::Assign { target, value } = &self.expressions[assign.index()] else {
                        return None;
                    };
                    let (Expr::Binding(target), Expr::Literal(default)) = (
                        &self.expressions[target.index()],
                        &self.expressions[value.index()],
                    ) else {
                        return None;
                    };
                    if *target != tested || defaults[index].is_some() {
                        return None;
                    }
                    defaults[index] = Some(default.clone());
                }
                Statement::Evaluate(assign) => {
                    let Expr::Assign { target, value } = &self.expressions[assign.index()] else {
                        return None;
                    };
                    let Expr::Member {
                        object,
                        property: Property::Named(key),
                    } = &self.expressions[target.index()]
                    else {
                        return None;
                    };
                    if !matches!(self.expressions[object.index()], Expr::Binding(receiver) if receiver == parameters[0])
                        || key == "__proto__"
                    {
                        return None;
                    }
                    let stored = match &self.expressions[value.index()] {
                        Expr::Binding(binding) => {
                            let index = position(*binding).filter(|&index| index > 0)?;
                            if std::mem::replace(&mut read[index], true) {
                                return None;
                            }
                            Stored::Parameter(index)
                        }
                        Expr::Literal(literal) => Stored::Literal(literal.clone()),
                        _ => return None,
                    };
                    stores.push((key.clone(), stored));
                }
                Statement::Return(None) if at + 1 == statements.len() => {}
                _ => return None,
            }
        }
        (!stores.is_empty()).then_some(Initializer {
            function,
            defaults,
            stores,
        })
    }

    /// The stores the call makes at this site, when it follows its object's
    /// literal and its arguments allow: object, key and value per store.
    fn site_stores(
        &self,
        initializer: &Initializer,
        call: ExprId,
        previous: &Statement,
        budget: &mut AllocationBudget<'_>,
    ) -> Result<Option<Vec<(BindingId, String, Value)>>, AllocationError> {
        let Expr::Call { arguments, .. } = &self.expressions[call.index()] else {
            return Ok(None);
        };
        let parameters = &self.functions[initializer.function.index()].parameters;
        if arguments.len() != parameters.len()
            || arguments
                .iter()
                .any(|argument| matches!(self.expressions[argument.index()], Expr::Spread(_)))
        {
            return Ok(None);
        }
        let Expr::Binding(object) = self.expressions[arguments[0].index()] else {
            return Ok(None);
        };
        // The object's own literal, just before, with every stored key.
        let Statement::Let {
            binding,
            value: Some(literal),
        } = *previous
        else {
            return Ok(None);
        };
        let Expr::Object(entries) = &self.expressions[literal.index()] else {
            return Ok(None);
        };
        if binding != object
            || !initializer.stores.iter().all(|(key, _)| {
                entries
                    .iter()
                    .any(|(entry, _)| matches!(entry, Property::Named(name) if name == key))
            })
        {
            return Ok(None);
        }
        // No argument can see the object, and the ones that run code are read
        // in their own order.
        let mut last = 0;
        for (index, &argument) in arguments.iter().enumerate().skip(1) {
            budget.work(Analysis, 1)?;
            if self.mentions_within(argument, object, budget)? {
                return Ok(None);
            }
            let read = initializer
                .stores
                .iter()
                .position(|(_, stored)| matches!(stored, Stored::Parameter(p) if *p == index));
            let inert = self.inert_value(argument, budget)?;
            match read {
                None if !inert => return Ok(None),
                Some(at) if !inert => {
                    if at < last {
                        return Ok(None);
                    }
                    last = at;
                }
                _ => {}
            }
        }
        let mut stores = Vec::with_capacity(initializer.stores.len());
        for (key, stored) in &initializer.stores {
            let value = match stored {
                Stored::Literal(literal) => Value::Literal(literal.clone()),
                Stored::Parameter(index) => {
                    let argument = arguments[*index];
                    match (
                        &initializer.defaults[*index],
                        &self.expressions[argument.index()],
                    ) {
                        (None, _) => Value::Moved(argument),
                        (Some(default), Expr::Literal(Literal::Undefined)) => {
                            Value::Literal(default.clone())
                        }
                        // A typed argument is never `undefined`.
                        (Some(_), _)
                            if self.never_undefined(argument)
                                || self.bindings[parameters[*index].index()].defined =>
                        {
                            Value::Moved(argument)
                        }
                        (Some(_), _) => return Ok(None),
                    }
                }
            };
            stores.push((object, key.clone(), value));
        }
        Ok(Some(stores))
    }
}

impl Module {
    /// Whether `id` can never evaluate to `undefined`: a value the body's
    /// default would leave as it is.
    fn never_undefined(&self, id: ExprId) -> bool {
        match &self.expressions[id.index()] {
            Expr::Literal(Literal::Undefined) => false,
            Expr::Literal(_)
            | Expr::Function(_)
            | Expr::Object(_)
            | Expr::Array(_)
            | Expr::Template(_)
            | Expr::Regex(_)
            | Expr::Construct { .. }
            | Expr::ToInt32(_)
            | Expr::IntBinary { .. }
            | Expr::IntNegate(_) => true,
            // Only `&&`, `||` and `??` can yield an operand as it is.
            Expr::Binary { op, .. } => !matches!(op, Binary::And | Binary::Or | Binary::Nullish),
            Expr::Unary { op, .. } => *op != Unary::Void,
            _ => self.known(id).is_some(),
        }
    }
}

/// Where a construction's call stands: a call statement (region, index), or
/// an item of a sequence expression (sequence, position).
#[derive(Clone, Copy)]
enum Site {
    Statement(RegionId, usize, ExprId),
    Item(ExprId, usize, ExprId),
}

/// The initializer of a construction.
#[derive(Clone, Copy)]
enum Initialized {
    /// Created at the call: its one use.
    Created(FunctionId),
    /// A binding's function; every use must be a construction.
    Named(BindingId),
}

/// A store's value at a site: an argument moved in, or a literal.
enum Value {
    Moved(ExprId),
    Literal(Literal),
}
