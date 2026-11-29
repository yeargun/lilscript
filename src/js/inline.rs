//! Target-level inlining of single-expression arrow functions, and the arena
//! renumbering that lets an edit splice a subtree anywhere.
//!
//! `let f=(a,b)=>E; … f(x,y) …` becomes `… E[x/a,y/b] …` when evaluating `E`
//! with the arguments in place runs exactly what the call ran, in the same
//! order. The call evaluates `x`, then `y`, then `E`. So `E` must read each
//! parameter once, in parameter order, outside any branch, and before its last
//! parameter read it may only evaluate what cannot observe or change state:
//! literals, other parameter reads and, with pristine builtins, standard
//! globals and their properties. Everything after that read runs after every
//! argument in both forms. An arrow has no own `this`, `arguments` or frame a
//! program can observe, and `E` creates no function, so nothing captures an
//! argument. `f` is never reassigned or exported.

use super::reach::Reach;
use super::*;
use crate::compilation_policy::WorkKind::Analysis;
use crate::output_budget::{AllocationBudget, AllocationError};

/// Call sites deeper than this keep their call, so no chain of inlined
/// bodies approaches the verifier's nesting limit.
const SITE_DEPTH: usize = verify::MAX_NESTING / 2;

struct Template {
    parameters: Vec<BindingId>,
    body: ExprId,
    /// How often the body reads each parameter.
    reads: Vec<usize>,
    /// The evaluation position of each parameter's first read, and whether
    /// it sits in a branch.
    first: Vec<Option<(usize, bool)>>,
    /// How many leading evaluations are inert.
    prefix: usize,
    /// The body is `{E}` rather than `(…)=>E`: its call yields `undefined`,
    /// so only a call whose value is discarded may become `E`.
    discards: bool,
    strictness: u8,
}

#[derive(Clone, Copy)]
enum CallSite {
    Absent,
    At(RegionId, usize),
    Shared,
}

struct CallContexts {
    frames: Frames,
    sites: Vec<CallSite>,
}

#[cfg(test)]
mod context_tests {
    use super::*;
    use crate::compilation_policy::{BudgetLedger, BudgetPlan, ResourceLimits, WorkDomain};

    #[test]
    fn shared_expression_dags_have_linear_context_work_and_no_unique_call_proof() {
        for depth in [1, 8, 32, 128, 512] {
            let mut module = Module::default();
            module.expressions.push(Expr::Literal(Literal::Null));
            let call = ExprId::new(module.expressions.len());
            module.expressions.push(Expr::Call {
                callee: ExprId::new(0),
                arguments: vec![],
                invocation: Invocation::Value,
            });
            let mut shared = call;
            for _ in 0..depth {
                let next = ExprId::new(module.expressions.len());
                module
                    .expressions
                    .push(Expr::Sequence(vec![shared, shared]));
                shared = next;
            }
            let unique = ExprId::new(module.expressions.len());
            module.expressions.push(Expr::Call {
                callee: ExprId::new(0),
                arguments: vec![],
                invocation: Invocation::Value,
            });
            module.regions[module.root.index()].statements =
                vec![Statement::Evaluate(shared), Statement::Evaluate(unique)];
            // 512 shared levels describe 2^512 evaluation paths. Indexing
            // placements must still finish within a linear work allowance.
            let mut ledger = BudgetLedger::new(
                ResourceLimits::default(),
                BudgetPlan {
                    baseline_work: 100_000,
                    optional_work: 64 * module.expressions.len() as u64,
                    baseline_retained_bytes: 0,
                    retained_bytes: 1_000_000,
                },
            )
            .unwrap();
            {
                let mut budget = AllocationBudget::new(Some((&mut ledger, WorkDomain::Optional)));
                let contexts = module
                    .inline_call_contexts(&[module.root], &mut budget)
                    .unwrap();
                assert!(matches!(contexts.sites[call.index()], CallSite::Shared));
                assert!(
                    matches!(contexts.sites[unique.index()], CallSite::At(region, 1) if region == module.root)
                );
            }
            assert_eq!(ledger.retained_bytes(), 0);
        }
    }
}

/// A body may inherit the destination's mode only when both have one
/// known, equal mode. Module execution makes every context strict.
pub(super) fn same_strictness(left: u8, right: u8) -> bool {
    matches!(left, 1 | 2) && left == right
}

impl Module {
    /// Inline each single-expression arrow whose body has at most `limit`
    /// nodes, or whose only call is inlined, at every call that passes its
    /// parameters. A body of one expression statement, `{E}`, is inlined
    /// where the call's value is discarded (a statement, a sequence item
    /// before the last, a loop's update). Returns the number of inlined calls
    /// after restoring expression postorder.
    pub(crate) fn inline_expression_functions(
        &mut self,
        limit: usize,
        frames_hidden: bool,
        strict: bool,
        budget: &mut AllocationBudget<'_>,
    ) -> Result<usize, AllocationError> {
        self.inline_expression_functions_chosen(limit, frames_hidden, strict, None, budget)
    }

    pub(crate) fn inline_expression_functions_chosen(
        &mut self,
        limit: usize,
        frames_hidden: bool,
        strict: bool,
        choice: Option<(&ChoiceMap, bool)>,
        budget: &mut AllocationBudget<'_>,
    ) -> Result<usize, AllocationError> {
        self.with_reach(budget, |module, reach, budget| {
            // Root constants declared with a literal before any root statement can
            // run code: every read inside a function finds them initialized.
            let mut early = vec![false; module.bindings.len()];
            for statement in &module.regions[module.root.index()].statements {
                budget.work(Analysis, 1)?;
                let Statement::Let { binding, value } = *statement else {
                    break;
                };
                match value {
                    Some(value) if !module.inert_value(value, budget)? => break,
                    Some(value) => {
                        early[binding.index()] = reach.bindings[binding.index()].fixed()
                            && matches!(module.expressions[value.index()], Expr::Literal(_));
                    }
                    None => {}
                }
            }
            let mut templates: Vec<Option<Template>> = Vec::new();
            for &region in &reach.regions {
                for position in 0..module.regions[region.index()].statements.len() {
                    budget.work(Analysis, 1)?;
                    let Statement::Let {
                        binding,
                        value: Some(value),
                    } = module.regions[region.index()].statements[position]
                    else {
                        continue;
                    };
                    let Expr::Function(function) = module.expressions[value.index()] else {
                        continue;
                    };
                    if !reach.bindings[binding.index()].fixed()
                        || module.bindings[binding.index()].pinned
                    {
                        continue;
                    }
                    let Some((body, nodes, reads, first, prefix, discards)) =
                        module.template_body(function, binding, budget)?
                    else {
                        continue;
                    };
                    // Reentered host code can observe a frame unless the
                    // contract hides it, independently of strict execution.
                    if !frames_hidden && !module.runs_no_user_code(body) {
                        continue;
                    }
                    if nodes > limit && reach.bindings[binding.index()].calls != 1 {
                        continue;
                    }
                    if reach.bindings[binding.index()].calls > 1 {
                        if let Some((choices, seed)) = choice {
                            let saving = 20i64.saturating_sub((nodes as i64).saturating_mul(
                                reach.bindings[binding.index()].calls.saturating_sub(1) as i64,
                            ));
                            if !module.binary_choice(
                                binding,
                                ChoiceFamily::ExpressionInlining,
                                seed,
                                "duplicate-expression",
                                saving,
                                choices,
                                budget,
                            )? {
                                continue;
                            }
                        }
                    }
                    if templates.len() <= binding.index() {
                        templates.resize_with(binding.index() + 1, || None);
                    }
                    templates[binding.index()] = Some(Template {
                        parameters: module.functions[function.index()].parameters.clone(),
                        body,
                        reads,
                        first,
                        prefix,
                        discards,
                        strictness: reach.strict_regions
                            [module.functions[function.index()].body.index()],
                    });
                }
            }
            if templates.iter().all(Option::is_none) {
                return Ok(0);
            }
            let template =
                |binding: BindingId| templates.get(binding.index()).and_then(Option::as_ref);
            // Expressions whose value nothing reads.
            let mut discarded = vec![false; module.expressions.len()];
            for &region in &reach.regions {
                for statement in &module.regions[region.index()].statements {
                    match statement {
                        Statement::Evaluate(value)
                        | Statement::Loop {
                            update: Some(value),
                            ..
                        } => discarded[value.index()] = true,
                        _ => {}
                    }
                }
            }
            for &(id, _) in &reach.expressions {
                if let Expr::Sequence(items) = &module.expressions[id.index()] {
                    for item in &items[..items.len().saturating_sub(1)] {
                        discarded[item.index()] = true;
                    }
                }
            }
            let sites = {
                // Only candidate discovery needs this index. Release its complete
                // scratch owner before publishing any copied expression nodes.
                let mut phase = budget.scope();
                let budget = &mut phase;
                let mut contexts: Option<CallContexts> = None;
                let mut sites = Vec::new();
                for &(id, depth) in &reach.expressions {
                    budget.work(Analysis, 1)?;
                    let Expr::Call {
                        callee,
                        arguments,
                        invocation: Invocation::Value | Invocation::Reference,
                    } = &module.expressions[id.index()]
                    else {
                        continue;
                    };
                    let Expr::Binding(binding) = module.expressions[callee.index()] else {
                        continue;
                    };
                    let Some(found) = template(binding) else {
                        continue;
                    };
                    if !strict
                        && !same_strictness(found.strictness, reach.strict_expressions[id.index()])
                    {
                        continue;
                    }
                    if found.discards && !discarded[id.index()] {
                        continue;
                    }
                    if depth > SITE_DEPTH
                        || arguments.len() != found.parameters.len()
                        || arguments.iter().any(|argument| {
                            matches!(module.expressions[argument.index()], Expr::Spread(_))
                        })
                    {
                        continue;
                    }
                    // An argument read exactly once is read in argument order, outside a
                    // branch, with only inert evaluations before the last such read.
                    // One whose value cannot change may also be read again or not at
                    // all. Where the call is the function's only one (so the function
                    // goes), a stable argument may also be read at any time. For
                    // repeated calls the compatibility policy only substitutes
                    // repeatable arguments, avoiding repeated expression expansion.
                    // Broader duplicating alternatives belong to call search (S3).
                    let single = reach.bindings[binding.index()].calls == 1;
                    let mut fits = true;
                    let mut last: Option<usize> = None;
                    for (index, &argument) in arguments.iter().enumerate() {
                        let reads = found.reads[index];
                        let stable = if single {
                            let mut stable =
                                module.stable(argument, index, arguments, reach, &early, budget)?;
                            if !stable
                                && module.repeatable(argument, index, arguments, reach, budget)?
                            {
                                if let Expr::Binding(binding) = module.expressions[argument.index()]
                                {
                                    if contexts.is_none() {
                                        contexts = Some(
                                            module.inline_call_contexts(&reach.regions, budget)?,
                                        );
                                    }
                                    let contexts = contexts.as_ref().unwrap();
                                    if let CallSite::At(region, position) =
                                        contexts.sites[id.index()]
                                    {
                                        stable = module.initialized_at(
                                            binding,
                                            region,
                                            position,
                                            &contexts.frames,
                                            budget,
                                        )?;
                                    }
                                }
                            }
                            stable
                        } else {
                            reads != 1
                                && module.repeatable(argument, index, arguments, reach, budget)?
                        };
                        if (single && stable) || (reads == 0 && stable) {
                            continue;
                        }
                        if reads != 1 && !stable {
                            fits = false;
                            break;
                        }
                        match found.first[index] {
                            Some((position, false)) if last.is_none_or(|last| position > last) => {
                                last = Some(position);
                            }
                            _ => {
                                fits = false;
                                break;
                            }
                        }
                    }
                    if !fits || last.is_some_and(|last| last >= found.prefix) {
                        continue;
                    }
                    sites.push((id, binding));
                }
                sites
            };
            // A site inside another template's body is edited in place, so later
            // copies of that body carry it inlined: the same evaluations either way.
            for &(site, binding) in &sites {
                let found = template(binding).unwrap();
                let Expr::Call { arguments, .. } = module.expressions[site.index()].clone() else {
                    unreachable!("a recorded site is a call");
                };
                let origin = module.origins[site.index()];
                let mut placed = vec![false; arguments.len()];
                let root = module.clone_template(
                    found,
                    found.body,
                    &arguments,
                    &mut placed,
                    origin,
                    budget,
                )?;
                module.set_expression(site, root);
                // A parameter root evaluates the actual argument, not the
                // template's parameter read. Its representation pin travels too.
                let source = match module.expressions[found.body.index()] {
                    Expr::Binding(binding) => found
                        .parameters
                        .iter()
                        .position(|&p| p == binding)
                        .map_or(found.body, |index| arguments[index]),
                    _ => found.body,
                };
                module.origins[site.index()] = module.origins[source.index()].or(origin);
                module.copy_behaviour_in(source, site, budget)?;
            }
            if sites.is_empty() {
                return Ok(0);
            }
            module.renumber(budget)?;
            Ok(sites.len())
        })?
    }

    /// Index call occurrences once, only when a single-use template needs a
    /// local initialization proof. Reuse the target's frame/dominance owner;
    /// an expression with several placements supplies no unique site proof.
    fn inline_call_contexts(
        &self,
        regions: &[RegionId],
        budget: &mut AllocationBudget<'_>,
    ) -> Result<CallContexts, AllocationError> {
        use crate::output_budget::AllocationClass::Scratch;
        let frames = self.frames(budget)?;
        let mut sites = budget.filled(Scratch, self.expressions.len(), CallSite::Absent)?;
        let mut pending = Vec::new();
        for &region in regions {
            for (position, statement) in self.regions[region.index()].statements.iter().enumerate()
            {
                budget.work(Analysis, 1)?;
                let mut count = 0;
                statement.visit_expressions(|_| count += 1);
                budget.reserve_vec(Scratch, &mut pending, count)?;
                statement
                    .visit_expressions(|root| pending.push((root, CallSite::At(region, position))));
                while let Some((id, context)) = pending.pop() {
                    budget.work(Analysis, 1)?;
                    // The expression arena is a DAG. A second placement makes
                    // every descendant shared, but expand each node at most
                    // twice (first placement, then shared). Walking all paths
                    // would make a small repeatedly shared subtree exponential.
                    let context = match sites[id.index()] {
                        CallSite::Absent => context,
                        CallSite::At(..) => CallSite::Shared,
                        CallSite::Shared => continue,
                    };
                    sites[id.index()] = context;
                    let node = &self.expressions[id.index()];
                    let mut count = 0;
                    let _ = node.visit_children(|_| {
                        count += 1;
                        Ok::<_, ()>(())
                    });
                    budget.reserve_vec(Scratch, &mut pending, count)?;
                    let _ = node.visit_children(|child| {
                        pending.push((child, context));
                        Ok::<_, ()>(())
                    });
                }
            }
        }
        Ok(CallContexts { frames, sites })
    }

    /// `E` and its node count, when `function` is an arrow `(…)=>E` that a
    /// call site may take in place, or a body `{E}` (`{E;return}`) that a call
    /// whose value is discarded may take (the last element says which).
    #[allow(clippy::type_complexity)]
    fn template_body(
        &self,
        function: FunctionId,
        binding: BindingId,
        budget: &mut AllocationBudget<'_>,
    ) -> Result<
        Option<(
            ExprId,
            usize,
            Vec<usize>,
            Vec<Option<(usize, bool)>>,
            usize,
            bool,
        )>,
        AllocationError,
    > {
        let frame_free = self.frame_free(function);
        let function = &self.functions[function.index()];
        // The call-site check preserves strict `delete` and assignment
        // semantics, including bodies with an explicit directive. A function
        // that is not an arrow is its body only while it reads no own frame.
        if !(function.arrow || frame_free)
            || function.suspension != Suspension::None
            || function.length.is_some()
            || function.rest
        {
            return Ok(None);
        }
        let (body, discards) = match self.regions[function.body.index()].statements[..] {
            [Statement::Return(Some(body))] => (body, false),
            [Statement::Evaluate(body)] | [Statement::Evaluate(body), Statement::Return(None)] => {
                (body, true)
            }
            _ => return Ok(None),
        };
        // Evaluation order: each node after its operands, as JavaScript runs them.
        let mut events = Vec::new();
        if !self.evaluation_order(body, &function.parameters, false, &mut events, budget)? {
            return Ok(None);
        }
        let mut reads = vec![0usize; function.parameters.len()];
        let mut first = vec![None; function.parameters.len()];
        for (position, &(id, branch)) in events.iter().enumerate() {
            if let Expr::Binding(read) = self.expressions[id.index()] {
                if read == binding {
                    return Ok(None);
                }
                if let Some(index) = function.parameters.iter().position(|&p| p == read) {
                    first[index].get_or_insert((position, branch));
                    reads[index] += 1;
                }
            }
        }
        let prefix = events
            .iter()
            .take_while(|&&(id, _)| self.inert(id, &function.parameters))
            .count();
        Ok(Some((body, events.len(), reads, first, prefix, discards)))
    }

    /// Appends `root`'s nodes in evaluation order, with whether each sits in
    /// a branch. False for anything a call site cannot take in place.
    fn evaluation_order(
        &self,
        root: ExprId,
        parameters: &[BindingId],
        branch: bool,
        events: &mut Vec<(ExprId, bool)>,
        budget: &mut AllocationBudget<'_>,
    ) -> Result<bool, AllocationError> {
        budget.work(Analysis, 1)?;
        // A bound on the walk, which is linear: a single-use body moves whole
        // (a kernel's default object literal has sixty entries).
        if events.len() > 1024 {
            return Ok(false);
        }
        let expression = &self.expressions[root.index()];
        let operands_then_self = |this: &Self,
                                  operands: &[ExprId],
                                  events: &mut Vec<(ExprId, bool)>,
                                  budget: &mut AllocationBudget<'_>|
         -> Result<bool, AllocationError> {
            for &operand in operands {
                if !this.evaluation_order(operand, parameters, branch, events, budget)? {
                    return Ok(false);
                }
            }
            events.push((root, branch));
            Ok(true)
        };
        match expression {
            Expr::Literal(_) => events.push((root, branch)),
            Expr::Binding(_) => events.push((root, branch)),
            Expr::Host(name) => {
                if matches!(
                    name.kind,
                    crate::catalog::HostKind::Arguments | crate::catalog::HostKind::Eval
                ) {
                    return Ok(false);
                }
                events.push((root, branch));
            }
            Expr::Unary {
                op: Unary::Delete, ..
            } => return Ok(false),
            Expr::Unary { value, .. } | Expr::ToInt32(value) | Expr::IntNegate(value) => {
                return operands_then_self(self, &[*value], events, budget);
            }
            Expr::Binary {
                op: Binary::And | Binary::Or | Binary::Nullish,
                left,
                right,
            } => {
                if !self.evaluation_order(*left, parameters, branch, events, budget)?
                    || !self.evaluation_order(*right, parameters, true, events, budget)?
                {
                    return Ok(false);
                }
                events.push((root, branch));
            }
            Expr::Binary { left, right, .. } | Expr::IntBinary { left, right, .. } => {
                return operands_then_self(self, &[*left, *right], events, budget);
            }
            Expr::Conditional { condition, yes, no } => {
                if !self.evaluation_order(*condition, parameters, branch, events, budget)?
                    || !self.evaluation_order(*yes, parameters, true, events, budget)?
                    || !self.evaluation_order(*no, parameters, true, events, budget)?
                {
                    return Ok(false);
                }
                events.push((root, branch));
            }
            Expr::Member { object, property } => {
                let mut operands = vec![*object];
                if let Property::Computed(key) = property {
                    operands.push(*key);
                }
                return operands_then_self(self, &operands, events, budget);
            }
            Expr::Call {
                callee,
                arguments,
                invocation: Invocation::Value | Invocation::Reference,
            } => {
                let mut operands = vec![*callee];
                operands.extend_from_slice(arguments);
                return operands_then_self(self, &operands, events, budget);
            }
            Expr::Construct { callee, arguments } => {
                let mut operands = vec![*callee];
                operands.extend_from_slice(arguments);
                return operands_then_self(self, &operands, events, budget);
            }
            Expr::Intrinsic {
                receiver,
                arguments,
                ..
            } => {
                let mut operands = vec![*receiver];
                operands.extend_from_slice(arguments);
                return operands_then_self(self, &operands, events, budget);
            }
            Expr::ConstructIntrinsic { arguments, .. } | Expr::Array(arguments) => {
                return operands_then_self(self, arguments, events, budget);
            }
            Expr::Sequence(items) => return operands_then_self(self, items, events, budget),
            Expr::Template(parts) => {
                let operands: Vec<ExprId> = parts
                    .iter()
                    .filter_map(|part| match part {
                        TemplatePart::Expression(value) => Some(*value),
                        TemplatePart::String(_) => None,
                    })
                    .collect();
                return operands_then_self(self, &operands, events, budget);
            }
            Expr::Object(entries) => {
                let mut operands = Vec::new();
                for (key, value) in entries {
                    if let Property::Computed(key) = key {
                        operands.push(*key);
                    }
                    operands.push(*value);
                }
                return operands_then_self(self, &operands, events, budget);
            }
            // `o[k]=v`: the object, the key and the value in order, then the
            // store. A binding target stays out: a parameter would become
            // its argument's expression.
            Expr::Assign { target, value } => {
                let Expr::Member { object, property } = &self.expressions[target.index()] else {
                    return Ok(false);
                };
                let mut operands = vec![*object];
                if let Property::Computed(key) = property {
                    operands.push(*key);
                }
                operands.push(*value);
                return operands_then_self(self, &operands, events, budget);
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// At a call that is not the function's only one, the narrower test that
    /// measured best: a literal, or a binding no other function mentions (no
    /// call reaches it) that the call's other arguments do not mention. Its
    /// first read keeps the order rule, so an uninitialized binding throws
    /// where the argument would have, and later reads see the same value.
    fn repeatable(
        &self,
        argument: ExprId,
        index: usize,
        arguments: &[ExprId],
        reach: &Reach,
        budget: &mut AllocationBudget<'_>,
    ) -> Result<bool, AllocationError> {
        match self.expressions[argument.index()] {
            Expr::Literal(_) => Ok(true),
            Expr::Binding(binding) if !reach.captured[binding.index()] => {
                for (other, &value) in arguments.iter().enumerate() {
                    if other != index && self.mentions_within(value, binding, budget)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// Whether this argument's value is the same whenever, and however often,
    /// the body reads it. A literal is. So is a parameter nothing assigns, or
    /// one no other function mentions (no call reaches it) that the call's
    /// other arguments do not mention: a parameter is initialized before any
    /// code reads it. So is a root constant initialized before any code runs.
    fn stable(
        &self,
        argument: ExprId,
        index: usize,
        arguments: &[ExprId],
        reach: &Reach,
        early: &[bool],
        budget: &mut AllocationBudget<'_>,
    ) -> Result<bool, AllocationError> {
        match self.expressions[argument.index()] {
            Expr::Literal(_) => Ok(true),
            Expr::Binding(binding) if early[binding.index()] => Ok(true),
            Expr::Binding(binding) if reach.parameters[binding.index()] => {
                if reach.bindings[binding.index()].fixed() {
                    return Ok(true);
                }
                if reach.captured[binding.index()] {
                    return Ok(false);
                }
                for (other, &value) in arguments.iter().enumerate() {
                    if other != index && self.mentions_within(value, binding, budget)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// Whether evaluating this node can neither observe nor change state,
    /// nor throw: it may run before an argument instead of after it.
    fn inert(&self, id: ExprId, parameters: &[BindingId]) -> bool {
        match &self.expressions[id.index()] {
            Expr::Literal(_) => true,
            Expr::Binding(binding) => {
                parameters.contains(binding)
                    || self.pristine_builtins && self.standard_global(*binding)
            }
            Expr::Host(host) => {
                self.pristine_builtins && matches!(host.kind, crate::catalog::HostKind::Standard(_))
            }
            Expr::Member { object, property } => {
                self.pristine_builtins
                    && self.literal_key(property)
                    && self.standard_member(*object)
            }
            Expr::Unary {
                op: Unary::Not | Unary::TypeOf | Unary::Void,
                ..
            } => true,
            Expr::Binary {
                op: Binary::StrictEqual | Binary::StrictNotEqual,
                ..
            } => true,
            // A fresh literal of inert parts runs no code and cannot fail
            // (resource exhaustion aside, D3.10); a spread would iterate.
            Expr::Array(elements) => elements.iter().all(|element| {
                !matches!(self.expressions[element.index()], Expr::Spread(_))
                    && self.inert(*element, parameters)
            }),
            Expr::Object(entries) => entries
                .iter()
                .all(|(key, value)| self.literal_key(key) && self.inert(*value, parameters)),
            Expr::Regex(_) => true,
            _ => false,
        }
    }

    fn literal_key(&self, property: &Property) -> bool {
        self.static_property_key(property)
    }

    /// The node that replaces a call: `root` copied with each parameter read
    /// replaced by its argument. New nodes follow every existing one.
    fn clone_template(
        &mut self,
        template: &Template,
        root: ExprId,
        arguments: &[ExprId],
        placed: &mut [bool],
        origin: Option<SourceOriginId>,
        budget: &mut AllocationBudget<'_>,
    ) -> Result<Expr, AllocationError> {
        budget.work(Analysis, 1)?;
        let mut node = self.expressions[root.index()].clone();
        if let Expr::Binding(binding) = node {
            if let Some(index) = template.parameters.iter().position(|&p| p == binding) {
                placed[index] = true;
                return Ok(self.expressions[arguments[index].index()].clone());
            }
        }
        let mut children = Vec::new();
        let _ = node.visit_children(|child| {
            children.push(child);
            Ok::<_, ()>(())
        });
        let mut replaced = Vec::with_capacity(children.len());
        for child in children {
            let argument = match self.expressions[child.index()] {
                Expr::Binding(binding) => template.parameters.iter().position(|&p| p == binding),
                _ => None,
            };
            let id = match argument {
                // The first read takes the argument itself; a repeated one,
                // allowed only for a literal or a stable binding, a copy.
                Some(index) if !std::mem::replace(&mut placed[index], true) => arguments[index],
                Some(index) => {
                    let copy = self.expressions[arguments[index].index()].clone();
                    let id = self.expression_in(
                        copy,
                        self.origins[arguments[index].index()].or(origin),
                        budget,
                    )?;
                    self.copy_author_choices(arguments[index], id);
                    id
                }
                None => {
                    let copy =
                        self.clone_template(template, child, arguments, placed, origin, budget)?;
                    let id =
                        self.expression_in(copy, self.origins[child.index()].or(origin), budget)?;
                    // The copy evaluates as the template's node does.
                    self.copy_behaviour_in(child, id, budget)?;
                    id
                }
            };
            replaced.push(id);
        }
        let mut next = replaced.into_iter();
        node.remap_children(|_| next.next().expect("one replacement per child"));
        Ok(node)
    }
}

impl Module {
    /// `f(x);` becomes `f`'s statements with `x` in place, when `f` is a
    /// `let`-bound arrow nothing reassigns or exports, this is its only call,
    /// and its body is only expression statements. Every argument is stable
    /// (a literal, or a binding no call can reach that no other argument
    /// mentions, declared earlier in the call's region or a parameter): the
    /// call evaluated it first, and every later read sees that same value.
    /// A classic script keeps a frame its body's user code could observe.
    /// Returns the number of inlined calls.
    pub(crate) fn inline_statement_functions(
        &mut self,
        frames_hidden: bool,
        strict: bool,
        budget: &mut AllocationBudget<'_>,
    ) -> Result<usize, AllocationError> {
        self.with_reach(budget, |module, reach, budget| {
            let mut other_use = vec![false; module.bindings.len()];
            // Bindings read other than as a callee (they must keep their value).
            for &(id, _) in &reach.expressions {
                let _ = module.expressions[id.index()].visit_children(|child| {
                    if let Expr::Binding(binding) = module.expressions[child.index()] {
                        let callee = matches!(
                            &module.expressions[id.index()],
                            Expr::Call { callee, .. } if *callee == child
                        );
                        if !callee {
                            other_use[binding.index()] = true;
                        }
                    }
                    Ok::<_, ()>(())
                });
            }
            // Candidate bodies, by binding.
            let mut bodies: Vec<Option<(FunctionId, Vec<ExprId>)>> =
                vec![None; module.bindings.len()];
            for &region in &reach.regions {
                for statement in &module.regions[region.index()].statements {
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
                    if !reach.bindings[binding.index()].fixed()
                        || other_use[binding.index()]
                        || reach.bindings[binding.index()].calls != 1
                        || module.bindings[binding.index()].pinned
                    {
                        continue;
                    }
                    let declared = &module.functions[function.index()];
                    if !declared.arrow
                        || declared.rest
                        || declared.suspension != Suspension::None
                        || declared.length.is_some()
                    {
                        continue;
                    }
                    let mut roots = Vec::new();
                    let mut plain = true;
                    let statements = &module.regions[declared.body.index()].statements;
                    for (position, statement) in statements.iter().enumerate() {
                        match statement {
                            Statement::Evaluate(root) => roots.push(*root),
                            Statement::Return(None) if position + 1 == statements.len() => {}
                            _ => plain = false,
                        }
                    }
                    if !plain || roots.is_empty() {
                        continue;
                    }
                    let mut fits = true;
                    for &root in &roots {
                        fits = fits
                            && module.movable_statement(root, &declared.parameters, binding)
                            && (frames_hidden || module.runs_no_user_code(root));
                    }
                    if fits {
                        bodies[binding.index()] = Some((function, roots));
                    }
                }
            }
            // The one call of each candidate, as a statement.
            let mut sites = Vec::new();
            for &region in &reach.regions {
                for (index, statement) in
                    module.regions[region.index()].statements.iter().enumerate()
                {
                    budget.work(Analysis, 1)?;
                    let Statement::Evaluate(mut call) = *statement else {
                        continue;
                    };
                    // A discarded `void f()` is the call.
                    if let Expr::Unary {
                        op: Unary::Void,
                        value,
                    } = module.expressions[call.index()]
                    {
                        call = value;
                    }
                    // A binding callee has no receiver: `Reference` and `Value`
                    // invocations of it are the same call.
                    let Expr::Call {
                        callee,
                        ref arguments,
                        invocation: Invocation::Value | Invocation::Reference,
                    } = module.expressions[call.index()]
                    else {
                        continue;
                    };
                    let Expr::Binding(binding) = module.expressions[callee.index()] else {
                        continue;
                    };
                    let Some((function, _)) = &bodies[binding.index()] else {
                        continue;
                    };
                    let body = module.functions[function.index()].body;
                    if !strict
                        && !same_strictness(
                            reach.strict_regions[body.index()],
                            reach.strict_regions[region.index()],
                        )
                    {
                        continue;
                    }
                    let parameters = &module.functions[function.index()].parameters;
                    if arguments.len() != parameters.len()
                        || arguments.iter().any(|argument| {
                            matches!(module.expressions[argument.index()], Expr::Spread(_))
                        })
                    {
                        continue;
                    }
                    let mut stable = true;
                    for (position, &argument) in arguments.iter().enumerate() {
                        stable = stable
                            && module.settled(
                                argument, position, arguments, region, index, reach, budget,
                            )?;
                    }
                    if stable {
                        sites.push((region, index, binding));
                    }
                }
            }
            if sites.is_empty() {
                return Ok(0);
            }
            // Splice from the last site backwards so indices stay valid.
            sites.sort_unstable_by(|a, b| (a.0.index(), a.1).cmp(&(b.0.index(), b.1)).reverse());
            for &(region, index, binding) in &sites {
                let Statement::Evaluate(mut call) =
                    module.regions[region.index()].statements[index]
                else {
                    unreachable!("a recorded site is a call statement");
                };
                if let Expr::Unary {
                    op: Unary::Void,
                    value,
                } = module.expressions[call.index()]
                {
                    call = value;
                }
                let Expr::Call { arguments, .. } = module.expressions[call.index()].clone() else {
                    unreachable!("a recorded site is a call");
                };
                let (function, roots) = bodies[binding.index()].clone().unwrap();
                let parameters = module.functions[function.index()].parameters.clone();
                let origin = module.origins[call.index()];
                let mut statements = Vec::with_capacity(roots.len());
                for root in roots {
                    let copy = module.substitute(root, &parameters, &arguments, origin, budget)?;
                    let id = module.expression_in(
                        copy,
                        module.origins[root.index()].or(origin),
                        budget,
                    )?;
                    module.copy_author_choices(root, id);
                    statements.push(Statement::Evaluate(id));
                }
                // The inlined body runs where the call did: its row.
                let count = statements.len();
                module.splice_statements(region.index(), index..index + 1, statements, |rows| {
                    vec![rows[0]; count]
                });
            }
            module.renumber(budget)?;
            Ok(sites.len())
        })?
    }

    /// Whether a body statement may run at a call site: no own `this`,
    /// `arguments`, function creation, suspension or assignment to a
    /// parameter, and no mention of the function itself.
    fn movable_statement(&self, root: ExprId, parameters: &[BindingId], own: BindingId) -> bool {
        let expression = &self.expressions[root.index()];
        let own_ok = match expression {
            Expr::This
            | Expr::Function(_)
            | Expr::Class { .. }
            | Expr::SuperCall { .. }
            | Expr::SuperMember { .. }
            | Expr::Await(_)
            | Expr::Yield { .. }
            | Expr::LoadModule { .. } => false,
            Expr::Host(host) => !matches!(
                host.kind,
                crate::catalog::HostKind::Arguments | crate::catalog::HostKind::Eval
            ),
            Expr::Binding(binding) => *binding != own,
            Expr::Assign { target, .. } => !matches!(
                self.expressions[target.index()],
                Expr::Binding(binding) if parameters.contains(&binding)
            ),
            Expr::Unary {
                op: Unary::Delete,
                value,
            } => !matches!(self.expressions[value.index()], Expr::Binding(_)),
            _ => true,
        };
        let mut children = true;
        let _ = expression.visit_children(|child| {
            children &= self.movable_statement(child, parameters, own);
            Ok::<_, ()>(())
        });
        own_ok && children
    }

    /// Whether this argument keeps one value from the call through every
    /// statement of the body: a literal, or a binding no call can reach that
    /// no other argument mentions, initialized before the call (a parameter,
    /// or declared earlier in the call's own region).
    #[allow(clippy::too_many_arguments)]
    fn settled(
        &self,
        argument: ExprId,
        position: usize,
        arguments: &[ExprId],
        region: RegionId,
        index: usize,
        reach: &Reach,
        budget: &mut AllocationBudget<'_>,
    ) -> Result<bool, AllocationError> {
        match self.expressions[argument.index()] {
            Expr::Literal(_) => Ok(true),
            Expr::Binding(binding) if !reach.captured[binding.index()] => {
                let initialized = reach.parameters[binding.index()]
                    || self.regions[region.index()].statements[..index]
                        .iter()
                        .any(|statement| matches!(statement, Statement::Let { binding: found, .. } if *found == binding));
                if !initialized {
                    return Ok(false);
                }
                for (other, &value) in arguments.iter().enumerate() {
                    if other != position && self.mentions_within(value, binding, budget)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// `root` copied with every parameter read replaced by a copy of its
    /// (settled) argument.
    fn substitute(
        &mut self,
        root: ExprId,
        parameters: &[BindingId],
        arguments: &[ExprId],
        origin: Option<SourceOriginId>,
        budget: &mut AllocationBudget<'_>,
    ) -> Result<Expr, AllocationError> {
        budget.work(Analysis, 1)?;
        let mut node = self.expressions[root.index()].clone();
        if let Expr::Binding(binding) = node {
            if let Some(index) = parameters.iter().position(|&p| p == binding) {
                return Ok(self.expressions[arguments[index].index()].clone());
            }
        }
        let mut children = Vec::new();
        let _ = node.visit_children(|child| {
            children.push(child);
            Ok::<_, ()>(())
        });
        let mut replaced = Vec::with_capacity(children.len());
        for child in children {
            let copy = self.substitute(child, parameters, arguments, origin, budget)?;
            let id = self.expression_in(copy, origin, budget)?;
            let source = match self.expressions[child.index()] {
                Expr::Binding(binding) => parameters
                    .iter()
                    .position(|&p| p == binding)
                    .map_or(child, |index| arguments[index]),
                _ => child,
            };
            self.origins[id.index()] = self.origins[source.index()].or(origin);
            self.copy_author_choices(source, id);
            replaced.push(id);
        }
        let mut next = replaced.into_iter();
        node.remap_children(|_| next.next().expect("one replacement per child"));
        Ok(node)
    }

    /// `let c=d` goes, and `c` reads as `d`, when neither is ever assigned
    /// and `d` is initialized there (a parameter, or declared earlier in the
    /// same region): both always hold the same value. Nothing before the
    /// declaration mentions `c`, so no read of it met its temporal dead zone.
    /// Returns the number of aliases removed.
    pub(crate) fn eliminate_aliases(
        &mut self,
        budget: &mut AllocationBudget<'_>,
    ) -> Result<usize, AllocationError> {
        self.with_reach(budget, |module, reach, budget| {
        let mut replacement: Vec<Option<BindingId>> = vec![None; module.bindings.len()];
        let mut removed = 0;
        for &region in &reach.regions {
            budget.work(
                Analysis,
                1 + module.regions[region.index()].statements.len() as u64,
            )?;
            let aliases: Vec<(usize, BindingId, BindingId)> = module.regions[region.index()]
                .statements
                .iter()
                .enumerate()
                .filter_map(|(index, statement)| match *statement {
                    Statement::Let {
                        binding,
                        value: Some(value),
                    } => match module.expressions[value.index()] {
                        Expr::Binding(source)
                            if reach.bindings[binding.index()].fixed()
                                && reach.bindings[source.index()].fixed()
                                && !module.bindings[binding.index()].pinned
                                && source != binding =>
                        {
                            Some((index, binding, source))
                        }
                        _ => None,
                    },
                    _ => None,
                })
                .collect();
            if aliases.is_empty() {
                continue;
            }
            let wanted: Vec<BindingId> = aliases.iter().map(|&(_, alias, _)| alias).collect();
            let first = module.first_mentions(region, &wanted, budget)?;
            let mut remove = Vec::new();
            for (index, alias, source) in aliases {
                let initialized = reach.parameters[source.index()]
                    || module.regions[region.index()].statements[..index].iter().any(
                        |statement| matches!(statement, Statement::Let { binding, .. } if *binding == source),
                    );
                // A source that is itself an alias being removed reads as its
                // own source.
                let source = replacement[source.index()].unwrap_or(source);
                if initialized && first.get(&alias).is_none_or(|&mention| mention > index) {
                    replacement[alias.index()] = Some(source);
                    remove.push(index);
                }
            }
            for &index in remove.iter().rev() {
                module.remove_statement(region.index(), index);
                removed += 1;
            }
        }
        if removed != 0 {
            // Follow chains of aliases to the binding that remains.
            for index in 0..replacement.len() {
                let mut target = replacement[index];
                let mut steps = 0;
                while let Some(next) = target.and_then(|t| replacement[t.index()]) {
                    target = Some(next);
                    steps += 1;
                    if steps > replacement.len() {
                        break;
                    }
                }
                replacement[index] = target;
            }
            budget.work(Analysis, module.expressions.len() as u64)?;
            for index in 0..module.expressions.len() {
                if let Expr::Binding(binding) = module.expressions[index] {
                    if let Some(source) = replacement[binding.index()] {
                        module.set_expression(ExprId::new(index), Expr::Binding(source));
                    }
                }
            }
        }
        Ok(removed)
        })?
    }
}

impl Module {
    /// A constant namespace object is its members: `let M={k:f};…M.k(x)`
    /// reads as `f(x)`. `M` is never assigned, exported or pinned, and every
    /// use of it reads a literal key, so nothing can change or observe its
    /// properties: each read yields the value the literal gave, which is
    /// the same `f` when `f` is never assigned (it was initialized when the
    /// literal read it). A method call passes `M` as `this`, so there `f`
    /// must be an arrow. A literal member value is copied. When every use is
    /// replaced and the literal only reads bindings declared before it in
    /// its region, the declaration goes. Returns the replaced reads.
    pub(crate) fn flatten_constant_objects(
        &mut self,
        budget: &mut AllocationBudget<'_>,
    ) -> Result<usize, AllocationError> {
        self.with_reach_tree(budget, |module, reach, budget| {
        let mut arrows = vec![false; module.bindings.len()];
        // Where each binding is assigned: a statement of a region, or (None)
        // somewhere a later evaluation could run it.
        let mut writes: Vec<Vec<Option<(RegionId, usize)>>> = vec![Vec::new(); module.bindings.len()];
        let mut assigned_arrow = vec![true; module.bindings.len()];
        // Each reachable node's parent, and how it uses the node.
        #[derive(Clone, Copy, PartialEq)]
        enum Role {
            Object,
            Callee,
            Target,
            Other,
        }
        let mut parent: Vec<Option<(ExprId, Role)>> = vec![None; module.expressions.len()];
        for &(id, _) in &reach.expressions {
            budget.work(Analysis, 1)?;
            let expression = &module.expressions[id.index()];
            if let Expr::Assign { target, value } = expression {
                if let Expr::Binding(binding) = module.expressions[target.index()] {
                    let arrow = matches!(
                        module.expressions[value.index()],
                        Expr::Function(function) if module.functions[function.index()].arrow
                    );
                    assigned_arrow[binding.index()] &= arrow;
                }
            }
            let _ = expression.visit_children(|child| {
                let role = match expression {
                    Expr::Member { object, .. } if *object == child => Role::Object,
                    Expr::Call { callee, .. } if *callee == child => Role::Callee,
                    Expr::Assign { target, .. } if *target == child => Role::Target,
                    Expr::Unary {
                        op: Unary::Delete, ..
                    } => Role::Target,
                    _ => Role::Other,
                };
                parent[child.index()] = Some((id, role));
                Ok::<_, ()>(())
            });
        }
        // Statement roots and loop heads also use bindings.
        let mut root_use = vec![false; module.bindings.len()];
        let mut literals: Vec<(RegionId, usize, BindingId, ExprId)> = Vec::new();
        let mut assigned_literals: Vec<(usize, BindingId, ExprId, ExprId)> = Vec::new();
        for &region in &reach.regions {
            for (index, statement) in module.regions[region.index()].statements.iter().enumerate() {
                budget.work(Analysis, 1)?;
                statement.visit_expressions(|root| {
                    if let Expr::Binding(binding) = module.expressions[root.index()] {
                        root_use[binding.index()] = true;
                    }
                });
                if let Statement::Evaluate(root) = *statement {
                    if let Expr::Assign { target, value } = module.expressions[root.index()] {
                        if let Expr::Binding(binding) = module.expressions[target.index()] {
                            writes[binding.index()].push(Some((region, index)));
                            // `M={…}` in the root, for `M` declared without a
                            // value: a literal from this statement on.
                            if region == module.root
                                && matches!(module.expressions[value.index()], Expr::Object(_))
                            {
                                assigned_literals.push((index, binding, value, target));
                            }
                        }
                    }
                }
                match *statement {
                    Statement::Let {
                        binding,
                        value: Some(value),
                    } => match &module.expressions[value.index()] {
                        Expr::Object(_) => literals.push((region, index, binding, value)),
                        Expr::Function(function) => {
                            arrows[binding.index()] = module.functions[function.index()].arrow;
                        }
                        _ => {}
                    },
                    _ => {}
                }
            }
        }
        // Where each binding is read.
        let mut uses: Vec<Vec<ExprId>> = vec![Vec::new(); module.bindings.len()];
        for &(id, _) in &reach.expressions {
            if let Expr::Binding(binding) = module.expressions[id.index()] {
                uses[binding.index()].push(id);
            }
        }
        // A binding holds one value from the literal's creation on when
        // nothing assigns it, or when only statements before the literal in
        // its own region do: those ran before the literal read it.
        let assignments = |binding: BindingId| {
            // Writes found as statement roots, against all reachable writes.
            writes[binding.index()].len()
        };
        // An assigned literal counts when it is its binding's only write and
        // the binding is declared without a value: before the statement it
        // is `undefined`, so every flattened read must run after it.
        // The target of the literal's own assignment is no read of it.
        let mut assigned: Vec<bool> = vec![false; module.bindings.len()];
        let mut own_targets: Vec<ExprId> = Vec::new();
        for (index, binding, value, target) in assigned_literals {
            let declared_empty = module.regions[module.root.index()].statements.iter().any(|statement| {
                matches!(statement, Statement::Let { binding: found, value: None } if *found == binding)
            });
            if reach.bindings[binding.index()].assignments == 1
                && declared_empty
                && !module.exports.iter().any(|export| export.binding == binding)
            {
                assigned[binding.index()] = true;
                own_targets.push(target);
                literals.push((module.root, index, binding, value));
            }
        }
        let settled_at = |binding: BindingId, region: RegionId, index: usize| {
            !reach.bindings[binding.index()].external
                && (reach.bindings[binding.index()].fixed()
                || !reach.bindings[binding.index()].implicit_writes
                    && assignments(binding) == reach.bindings[binding.index()].assignments
                    && writes[binding.index()].iter().all(
                        |site| matches!(site, Some((found, at)) if *found == region && *at < index),
                    ))
        };
        // A read of `M` before its declaration throws; the flattened read
        // would not. So nothing earlier in its region may mention `M`, not
        // even a function that could be called before the declaration runs.
        let mut first: Vec<Option<usize>> = vec![None; module.bindings.len()];
        {
            let mut by_region: Vec<(RegionId, Vec<BindingId>)> = Vec::new();
            for &(region, _, object, _) in &literals {
                match by_region.iter_mut().find(|(found, _)| *found == region) {
                    Some((_, list)) => list.push(object),
                    None => by_region.push((region, vec![object])),
                }
            }
            for (region, objects) in by_region {
                for (binding, at) in module.first_mentions(region, &objects, budget)? {
                    first[binding.index()] = Some(at);
                }
            }
        }
        // A root literal may be flattened where its reads cannot meet its
        // TDZ even when earlier code mentions it: reads in later root
        // statements, and in functions a later root statement creates (they
        // cannot run before they exist). Earlier ones stay reads of `M`.
        let frames = module.frames(budget)?;
        let order = module.order(&frames, budget)?;
        let owners = module.expression_owners(budget)?;
        let mut replaced = 0;
        let mut removals: Vec<(RegionId, usize)> = Vec::new();
        for (region, index, object, value) in literals {
            budget.work(Analysis, 1)?;
            let early =
                assigned[object.index()] || first[object.index()].is_some_and(|at| at <= index);
            if !reach.bindings[object.index()].fixed() && !assigned[object.index()]
                || root_use[object.index()]
                || module.bindings[object.index()].pinned
                || early && region != module.root
            {
                continue;
            }
            let Expr::Object(entries) = module.expressions[value.index()].clone() else {
                continue;
            };
            let mut members: Vec<(StringValue, ExprId)> = Vec::with_capacity(entries.len());
            let mut plain = true;
            for (key, item) in &entries {
                let name = match key {
                    Property::Named(name) => StringValue::from(name.as_str()),
                    Property::Computed(key) => match &module.expressions[key.index()] {
                        Expr::Literal(Literal::String(name)) => name.clone(),
                        _ => {
                            plain = false;
                            break;
                        }
                    },
                };
                if name.as_unicode() == Some("__proto__") {
                    plain = false;
                    break;
                }
                // The last entry for a key wins.
                members.retain(|(known, _)| *known != name);
                members.push((name, *item));
            }
            if !plain {
                continue;
            }
            // Every use reads a literal key and stores nothing, or is an alias
            // `A=M`: a root statement after the literal, the only write of an
            // `A` declared without a value, which holds `M` from then on. Each
            // site records the root statement its code must run after.
            let member_site = |site: ExprId| {
                let (member, Role::Object) = parent[site.index()]? else {
                    return None;
                };
                let Expr::Member { property, .. } = &module.expressions[member.index()] else {
                    return None;
                };
                let key = match property {
                    Property::Named(name) => StringValue::from(name.as_str()),
                    Property::Computed(key) => match &module.expressions[key.index()] {
                        Expr::Literal(Literal::String(name)) => name.clone(),
                        _ => return None,
                    },
                };
                let role = parent[member.index()].map(|(_, role)| role);
                (role != Some(Role::Target)).then_some((member, key, role == Some(Role::Callee)))
            };
            let mut sites = Vec::new();
            let mut all_reads = true;
            let mut aliased = false;
            for &site in &uses[object.index()] {
                if own_targets.contains(&site) {
                    continue;
                }
                if let Some((member, key, callee)) = member_site(site) {
                    sites.push((member, key, callee, early.then_some(index)));
                    continue;
                }
                let alias = match parent[site.index()] {
                    Some((assign, Role::Other)) if region == module.root => {
                        match module.expressions[assign.index()] {
                            Expr::Assign { target, value } if value == site => {
                                match module.expressions[target.index()] {
                                    Expr::Binding(alias)
                                        if reach.bindings[alias.index()].assignments == 1
                                            && !root_use[alias.index()]
                                            && !module.bindings[alias.index()].pinned
                                            && !module
                                                .exports
                                                .iter()
                                                .any(|export| export.binding == alias) =>
                                    {
                                        match writes[alias.index()][..] {
                                            [Some((found, at))]
                                                if found == module.root && at > index =>
                                            {
                                                Some((alias, at, target))
                                            }
                                            _ => None,
                                        }
                                    }
                                    _ => None,
                                }
                            }
                            _ => None,
                        }
                    }
                    _ => None,
                };
                let Some((alias, at, assigned)) = alias else {
                    all_reads = false;
                    break;
                };
                aliased = true;
                for &alias_site in &uses[alias.index()] {
                    if alias_site == assigned {
                        continue;
                    }
                    let Some((member, key, callee)) = member_site(alias_site) else {
                        all_reads = false;
                        break;
                    };
                    sites.push((member, key, callee, Some(at)));
                }
                if !all_reads {
                    break;
                }
            }
            if !all_reads {
                continue;
            }
            let mut every = !aliased;
            for (member, key, callee, after) in sites {
                if let Some(after) = after {
                    if !owners[member.index()]
                        .is_some_and(|owner| module.runs_after_root(owner, after, &order))
                    {
                        every = false;
                        continue;
                    }
                }
                let Some(&(_, item)) = members.iter().find(|(known, _)| *known == key) else {
                    every = false;
                    continue;
                };
                let replacement = match module.expressions[item.index()] {
                    Expr::Literal(ref literal) if !callee => Some(Expr::Literal(literal.clone())),
                    Expr::Binding(binding)
                        if binding != object
                            && settled_at(binding, region, index)
                            && (!callee
                                || arrows[binding.index()]
                                || !reach.bindings[binding.index()].fixed() && assigned_arrow[binding.index()]) =>
                    {
                        Some(Expr::Binding(binding))
                    }
                    _ => None,
                };
                match replacement {
                    Some(replacement) => {
                        module.set_expression(member, replacement);
                        module.copy_author_choices(item, member);
                        replaced += 1;
                    }
                    None => every = false,
                }
            }
            // The literal goes when nothing reads it and evaluating it could
            // not throw: it reads only bindings declared before it here.
            if every && !assigned[object.index()] {
                let earlier = &module.regions[region.index()].statements[..index];
                let settled = members.iter().all(|&(_, item)| match module.expressions[item.index()] {
                    Expr::Literal(_) | Expr::Function(_) => true,
                    Expr::Binding(binding) => earlier.iter().any(|statement| {
                        matches!(statement, Statement::Let { binding: found, .. } if *found == binding)
                    }),
                    _ => false,
                });
                if settled {
                    removals.push((region, index));
                }
            }
        }
        removals.sort_unstable_by(|a, b| (a.0.index(), a.1).cmp(&(b.0.index(), b.1)).reverse());
        for (region, index) in removals {
            module.remove_statement(region.index(), index);
        }
        Ok(replaced)
        })?
    }

    /// A function bound by `let`, never assigned or exported, whose every
    /// reference calls it, has a name nothing can read. Earlier edits (a
    /// flattened namespace) can leave a formerly escaping function so.
    pub(crate) fn unobserve_called_names(
        &mut self,
        budget: &mut AllocationBudget<'_>,
    ) -> Result<usize, AllocationError> {
        self.with_reach_tree(budget, |module, reach, budget| {
            let mut escaped = vec![false; module.bindings.len()];
            for &(id, _) in &reach.expressions {
                budget.work(Analysis, 1)?;
                let expression = &module.expressions[id.index()];
                let _ = expression.visit_children(|child| {
                    if let Expr::Binding(binding) = module.expressions[child.index()] {
                        if !matches!(expression, Expr::Call { callee, .. } if *callee == child) {
                            escaped[binding.index()] = true;
                        }
                    }
                    Ok::<_, ()>(())
                });
            }
            for &region in &reach.regions {
                for statement in &module.regions[region.index()].statements {
                    statement.visit_expressions(|root| {
                        if let Expr::Binding(binding) = module.expressions[root.index()] {
                            escaped[binding.index()] = true;
                        }
                    });
                }
            }
            for export in &module.exports {
                escaped[export.binding.index()] = true;
            }
            let mut unobserved = Vec::new();
            for &region in &reach.regions {
                for statement in &module.regions[region.index()].statements {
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
                    if !escaped[binding.index()]
                        && !module.bindings[binding.index()].pinned
                        && module.functions[function.index()].name != FunctionName::Unobserved
                    {
                        unobserved.push(function);
                    }
                }
            }
            for &function in &unobserved {
                module.function_mut(function).name = FunctionName::Unobserved;
            }
            Ok(unobserved.len())
        })?
    }
}
