//! The `JS.*`, `Object.*`, `JSON.*` and `Task.*` builtins: typed spellings of
//! host operations on `JsValue`s. Each renders exactly as the old route's
//! emitter spelled it, and none assumes a pristine host. A `JS.methodN`
//! adapter of a private callback is the callback formed as a method
//! (`javascript_methods.rs`); any other adapter comes from one hoisted factory
//! per calling convention, transitional until R7's receivers retire the
//! adapters (plan M10.4).
use super::*;

impl Formation<'_, '_, '_, '_, '_> {
    fn host_call(
        &mut self,
        callee: js::ExprId,
        arguments: Vec<js::ExprId>,
        invocation: Invocation,
    ) -> Result<js::Expr, FormationError> {
        Ok(js::Expr::Call {
            callee,
            arguments,
            invocation,
        })
    }

    fn host_member(
        &mut self,
        object: js::ExprId,
        key: js::ExprId,
    ) -> Result<js::ExprId, FormationError> {
        // A literal identifier key prints as `o.name`; others as `o[key]`.
        self.expression(js::Expr::Member {
            object,
            property: js::Property::Computed(key),
        })
    }

    fn host_binary(
        &mut self,
        op: js::Binary,
        left: js::ExprId,
        right: js::ExprId,
    ) -> Result<js::Expr, FormationError> {
        Ok(js::Expr::Binary { op, left, right })
    }

    /// `e => function(a,...){return e(this,a,...)}`, one per convention: the
    /// adapter of a callback that is not private to it (a parameter, or a
    /// function other code also reads). A private callback never gets one.
    fn method_factory(&mut self, builtin: BuiltinCall) -> Result<js::BindingId, FormationError> {
        let (arity, receiver, rest) = match builtin {
            BuiltinCall::JsMethod0 => (0, true, false),
            BuiltinCall::JsMethod1 => (1, true, false),
            BuiltinCall::JsMethod2 => (2, true, false),
            BuiltinCall::JsMethod3 => (3, true, false),
            BuiltinCall::JsMethod4 => (4, true, false),
            BuiltinCall::JsMethod5 => (5, true, false),
            BuiltinCall::JsMethod6 => (6, true, false),
            BuiltinCall::JsMethod7 => (7, true, false),
            BuiltinCall::JsMethod8 => (8, true, false),
            BuiltinCall::JsMethod9 => (9, true, false),
            BuiltinCall::JsMethod10 => (10, true, false),
            BuiltinCall::JsMethodRest => (0, true, true),
            BuiltinCall::JsStaticRest => (0, false, true),
            _ => return Err(self.error(Span::default(), "not a method adapter")),
        };
        let key = (arity as u8) | (u8::from(receiver) << 4) | (u8::from(rest) << 5);
        for index in 0..self.host_factories.len() {
            self.work(1)?;
            if self.host_factories[index].0 == key {
                return Ok(self.host_factories[index].1);
            }
        }
        let root = self.module.root;
        let scope = self.module.regions[root.index()].scope;
        let outer_body = self.module.region_in(scope, self.budget)?;
        let outer_scope = self.module.regions[outer_body.index()].scope;
        let target = self.fresh_binding(outer_scope, "method")?;
        let inner_body = self.module.region_in(outer_scope, self.budget)?;
        let inner_scope = self.module.regions[inner_body.index()].scope;
        let mut parameters = self.budget.vector(AllocationClass::Retained, arity)?;
        let mut forwarded = self.budget.vector(AllocationClass::Retained, arity + 2)?;
        if receiver {
            let this = self.expression(js::Expr::This)?;
            self.append(&mut forwarded, this)?;
        }
        for _ in 0..arity {
            self.work(1)?;
            let parameter = self.fresh_binding(inner_scope, "argument")?;
            self.append(&mut parameters, parameter)?;
            let value = self.reference(parameter)?;
            self.append(&mut forwarded, value)?;
        }
        if rest {
            let arguments = self.text("arguments")?;
            let arguments = self.expression(js::Expr::Host(js::Host::new(arguments)))?;
            self.append(&mut forwarded, arguments)?;
        }
        let callee = self.reference(target)?;
        let call = self.expression(js::Expr::Call {
            callee,
            arguments: forwarded,
            invocation: Invocation::Value,
        })?;
        self.statement(inner_body, js::Statement::Return(Some(call)))?;
        let inner = js::FunctionId::try_new(self.module.functions.len())
            .ok_or(AllocationError::Capacity)?;
        self.budget.push(
            AllocationClass::Retained,
            &mut self.module.functions,
            js::Function {
                rest: false,
                parameters,
                body: inner_body,
                // The adapter's own receiver is the host's `this`.
                arrow: false,
                name: js::FunctionName::Unobserved,
                strict: false,
                length: None,
                suspension: crate::js::Suspension::None,
            },
        )?;
        let inner = self.expression(js::Expr::Function(inner))?;
        self.statement(outer_body, js::Statement::Return(Some(inner)))?;
        let mut outer_parameters = self.budget.vector(AllocationClass::Retained, 1)?;
        self.append(&mut outer_parameters, target)?;
        let outer = js::FunctionId::try_new(self.module.functions.len())
            .ok_or(AllocationError::Capacity)?;
        self.budget.push(
            AllocationClass::Retained,
            &mut self.module.functions,
            js::Function {
                rest: false,
                parameters: outer_parameters,
                body: outer_body,
                arrow: false,
                name: js::FunctionName::Unobserved,
                strict: false,
                length: None,
                suspension: crate::js::Suspension::None,
            },
        )?;
        let binding = self.fresh_binding(scope, "method_adapter")?;
        // Hoisted, so an adapter created during initialization is available.
        self.helper_statement(
            root,
            js::Statement::Function {
                binding,
                function: outer,
            },
        )?;
        self.budget.push(
            AllocationClass::Scratch,
            &mut self.host_factories,
            (key, binding),
        )?;
        Ok(binding)
    }

    pub(super) fn fresh_binding(
        &mut self,
        scope: js::ScopeId,
        spelling: &str,
    ) -> Result<js::BindingId, FormationError> {
        let spelling = self.text(spelling)?;
        Ok(self.module.binding_in(
            js::Binding {
                source_symbol: None,
                scope,
                spelling,
                pinned: false,
                class: None,
                defined: false,
            },
            self.budget,
        )?)
    }

    /// A constant string, possibly after effects scheduled before it; an
    /// object literal evaluates each key before its value, in order.
    pub(super) fn string_key(&self, key: js::ExprId) -> bool {
        match &self.module.expressions[key.index()] {
            js::Expr::Literal(js::Literal::String(_)) => true,
            js::Expr::Sequence(items) => items.last().is_some_and(|last| self.string_key(*last)),
            _ => false,
        }
    }

    /// A key `(e₁,…,eₙ,"k")` and its value `v`: the key `"k"` and the value
    /// `(e₁,…,eₙ,v)`. The key's sequence node leaves the tree and its items
    /// move; any other key and value stay as they are.
    fn key_prefix_to_value(
        &mut self,
        key: js::ExprId,
        value: js::ExprId,
    ) -> Result<(js::ExprId, js::ExprId), FormationError> {
        let mut key = key;
        let mut prefix = Vec::new();
        while matches!(&self.module.expressions[key.index()], js::Expr::Sequence(items) if !items.is_empty())
        {
            self.work(1)?;
            // The sequence node leaves the tree; its items move.
            let js::Expr::Sequence(mut items) = std::mem::replace(
                &mut self.module.expressions[key.index()],
                js::Expr::Literal(js::Literal::Undefined),
            ) else {
                unreachable!("matched above")
            };
            key = items.pop().expect("checked non-empty");
            self.budget
                .reserve_vec(AllocationClass::Retained, &mut prefix, items.len())?;
            prefix.extend(items);
        }
        if prefix.is_empty() {
            return Ok((key, value));
        }
        self.append(&mut prefix, value)?;
        let value = self.expression(js::Expr::Sequence(prefix))?;
        Ok((key, value))
    }

    /// `JS.add` of two string literals is their concatenation. A `JS.add`
    /// sum ending with a literal takes the next added literal into it, and
    /// one starting with a literal takes the previous one: a sum with a string
    /// operand is a string, and concatenation associates, so the one
    /// conversion of the other operand still happens once, in order. Only
    /// literals formed for `JS.add` operands change; a typed string recipe
    /// stays the string family's choice, and an observed literal stays.
    fn fold_string_sum(
        &mut self,
        left: js::ExprId,
        right: js::ExprId,
    ) -> Result<Option<js::Expr>, FormationError> {
        let string = |this: &Self, id: js::ExprId| match &this.module.expressions[id.index()] {
            js::Expr::Literal(js::Literal::String(value)) if !this.module.observed(id) => {
                Some(value.clone())
            }
            _ => None,
        };
        let joined = |a: &crate::literal::StringValue, b: &crate::literal::StringValue| {
            let mut units: Vec<u16> = a.code_units().collect();
            units.extend(b.code_units());
            crate::literal::StringValue::from_utf16(units)
        };
        self.work(1)?;
        if let (Some(a), Some(b)) = (string(self, left), string(self, right)) {
            return Ok(Some(js::Expr::Literal(js::Literal::String(joined(&a, &b)))));
        }
        let sum = |this: &Self, id: js::ExprId| {
            this.string_sums.binary_search(&id).is_ok().then(|| {
                match this.module.expressions[id.index()] {
                    js::Expr::Binary {
                        op: js::Binary::Add,
                        left,
                        right,
                    } => Some((left, right)),
                    _ => None,
                }
            })?
        };
        if let (Some((head, tail)), Some(b)) = (sum(self, left), string(self, right)) {
            if let Some(a) = string(self, tail) {
                self.module.expressions[tail.index()] =
                    js::Expr::Literal(js::Literal::String(joined(&a, &b)));
                return Ok(Some(js::Expr::Binary {
                    op: js::Binary::Add,
                    left: head,
                    right: tail,
                }));
            }
        }
        if let (Some(a), Some((head, rest))) = (string(self, left), sum(self, right)) {
            if let Some(b) = string(self, head) {
                self.module.expressions[head.index()] =
                    js::Expr::Literal(js::Literal::String(joined(&a, &b)));
                return Ok(Some(js::Expr::Binary {
                    op: js::Binary::Add,
                    left: head,
                    right: rest,
                }));
            }
        }
        Ok(None)
    }

    /// Whether `value` always evaluates to a number (never a BigInt): a
    /// number literal, `+x`, or arithmetic whose operands are numbers.
    fn numeric(&self, value: js::ExprId) -> bool {
        match &self.module.expressions[value.index()] {
            js::Expr::Literal(js::Literal::Number(_)) => true,
            js::Expr::Unary {
                op: js::Unary::Plus,
                ..
            } => true,
            js::Expr::Unary {
                op: js::Unary::Negate,
                value,
            } => self.numeric(*value),
            js::Expr::Binary {
                op:
                    js::Binary::Subtract
                    | js::Binary::Multiply
                    | js::Binary::Divide
                    | js::Binary::Remainder
                    | js::Binary::Add,
                left,
                right,
            } => self.numeric(*left) && self.numeric(*right),
            _ => false,
        }
    }

    /// One host builtin call with its already formed argument expressions.
    pub(super) fn host_builtin(
        &mut self,
        builtin: BuiltinCall,
        arguments: Vec<js::ExprId>,
        span: Span,
    ) -> Result<js::Expr, FormationError> {
        use BuiltinCall as B;
        let count = arguments.len();
        let wrong = |this: &Self| this.error(span, "host builtin operand count");
        let argument = |index: usize| arguments[index];
        let static_path: Option<&'static [&'static str]> = match builtin {
            B::ObjectKeys => Some(&["Object", "keys"]),
            B::ObjectValues => Some(&["Object", "values"]),
            B::ObjectHasOwn
                if self
                    .contract
                    .ecmascript
                    .allows(JsSyntaxFeature::ObjectHasOwn) =>
            {
                Some(&["Object", "hasOwn"])
            }
            B::ObjectHasOwn => Some(&["Object", "prototype", "hasOwnProperty", "call"]),
            B::ObjectAssign => Some(&["Object", "assign"]),
            B::JsonStringify => Some(&["JSON", "stringify"]),
            B::JsonParse => Some(&["JSON", "parse"]),
            B::TaskResolve => Some(&["Promise", "resolve"]),
            B::TaskReject => Some(&["Promise", "reject"]),
            B::TaskAll => Some(&["Promise", "all"]),
            B::JsEncodeURI => Some(&["encodeURI"]),
            B::JsEncodeURIComponent => Some(&["encodeURIComponent"]),
            B::JsIsArray => Some(&["Array", "isArray"]),
            _ => None,
        };
        if let Some(path) = static_path {
            let callee = self.host_path(path)?;
            let invocation = if path.len() == 1 {
                Invocation::Value
            } else {
                Invocation::Reference
            };
            return self.host_call(callee, arguments, invocation);
        }
        let prototype: Option<(&'static str, &'static str)> = match builtin {
            B::JsArrayPush => Some(("push", "call")),
            B::JsArrayPop => Some(("pop", "call")),
            B::JsArraySlice => Some(("slice", "call")),
            B::JsArrayIndexOf => Some(("indexOf", "call")),
            B::JsArraySort => Some(("sort", "call")),
            B::JsArraySplice => Some(("splice", "call")),
            B::JsArrayJoin => Some(("join", "call")),
            B::JsArrayShift => Some(("shift", "call")),
            B::JsArrayUnshift => Some(("unshift", "call")),
            B::JsArrayConcatApply => Some(("concat", "apply")),
            _ => None,
        };
        if let Some((method, invoke)) = prototype {
            if count == 0 {
                return Err(wrong(self));
            }
            let callee = self.host_path(&["Array", "prototype", method, invoke])?;
            return self.host_call(callee, arguments, Invocation::Reference);
        }
        let method: Option<&'static str> = match builtin {
            B::JsStringSlice => Some("slice"),
            B::JsStringIndexOf => Some("indexOf"),
            B::JsStringReplace => Some("replace"),
            B::JsStringMatch => Some("match"),
            B::JsStringSplit => Some("split"),
            B::JsRegexTest => Some("test"),
            B::JsRegexExec => Some("exec"),
            _ => None,
        };
        if let Some(method) = method {
            let Some((&receiver, rest)) = arguments.split_first() else {
                return Err(wrong(self));
            };
            let property = js::Property::Named(self.text(method)?);
            let callee = self.expression(js::Expr::Member {
                object: receiver,
                property,
            })?;
            let mut forwarded = self.budget.vector(AllocationClass::Retained, rest.len())?;
            for &value in rest {
                self.append(&mut forwarded, value)?;
            }
            return self.host_call(callee, forwarded, Invocation::Reference);
        }
        if builtin == B::JsAdd && count == 2 {
            if let Some(folded) = self.fold_string_sum(argument(0), argument(1))? {
                return Ok(folded);
            }
        }
        let binary = |op| (op, 2usize);
        let comparison = match builtin {
            B::JsAdd => Some(binary(js::Binary::Add)),
            B::JsMod => Some(binary(js::Binary::Remainder)),
            B::JsLessThan => Some(binary(js::Binary::Less)),
            B::JsLessThanOrEqual => Some(binary(js::Binary::LessEqual)),
            B::JsGreaterThan => Some(binary(js::Binary::Greater)),
            B::JsGreaterThanOrEqual => Some(binary(js::Binary::GreaterEqual)),
            B::JsStrictEqual => Some(binary(js::Binary::StrictEqual)),
            B::JsStrictNotEqual => Some(binary(js::Binary::StrictNotEqual)),
            _ => None,
        };
        if let Some((op, operands)) = comparison {
            if count != operands {
                return Err(wrong(self));
            }
            return self.host_binary(op, argument(0), argument(1));
        }
        Ok(match builtin {
            B::JsUndefined if count == 0 => js::Expr::Literal(js::Literal::Undefined),
            B::JsModuleUrl if count == 0 => {
                if self.contract.execution
                    == crate::compilation_contract::JavaScriptExecution::Script
                {
                    return Err(
                        self.error(span, "JS.moduleUrl requires ESM or Node CommonJS delivery")
                    );
                }
                if self.contract.ecmascript.year() < 2020 {
                    return Err(self.error(
                        span,
                        "JS.moduleUrl requires the ES2020 syntax contract or newer",
                    ));
                }
                // CommonJS's URL conversion reads these Node bindings. Reserve
                // them before naming, even when this formation is later printed
                // for several formats. The node kind owns the spelling.
                for name in ["require", "__filename"] {
                    let name = self.text(name)?;
                    self.budget
                        .push(AllocationClass::Retained, &mut self.module.reserved, name)?;
                }
                js::Expr::Host(js::Host {
                    name: self.text("moduleUrl")?,
                    kind: crate::catalog::HostKind::ModuleUrl,
                })
            }
            B::JsArray => js::Expr::Array(arguments),
            B::JsObject => {
                if count % 2 != 0 {
                    return Err(wrong(self));
                }
                let mut entries = self.budget.vector(AllocationClass::Retained, count / 2)?;
                for pair in arguments.chunks_exact(2) {
                    self.work(1)?;
                    // Keys are syntax, as in the old route's emitter: only a
                    // constant string names a plain-object entry.
                    if !self.string_key(pair[0]) {
                        return Err(self.error(span, "plain-object key is not a constant string"));
                    }
                    // Work scheduled before a key (a captured operand's
                    // store) runs before its value instead: evaluating a
                    // constant key does nothing, so `{k:(t=…,v)}` is
                    // `{[(t=…,"k")]:v}` without a computed key (diagnosis
                    // C3). Terser refuses to inline into a computed key at all
                    // (`lib/compress/inline.js`, `in_computed_key`).
                    let (key, value) = self.key_prefix_to_value(pair[0], pair[1])?;
                    self.append(&mut entries, (js::Property::Computed(key), value))?;
                }
                js::Expr::Object(entries)
            }
            B::JsTypeOf if count == 1 => js::Expr::Unary {
                op: js::Unary::TypeOf,
                value: argument(0),
            },
            B::JsIsNullish if count == 1 => {
                let null = self.literal(js::Literal::Null)?;
                self.host_binary(js::Binary::Equal, argument(0), null)?
            }
            B::JsIsFalse if count == 1 => {
                let literal = self.literal(js::Literal::Bool(false))?;
                self.host_binary(js::Binary::StrictEqual, argument(0), literal)?
            }
            B::JsIsUndefined if count == 1 => {
                let literal = self.literal(js::Literal::Undefined)?;
                self.host_binary(js::Binary::StrictEqual, argument(0), literal)?
            }
            B::JsString if count == 1 => {
                if matches!(
                    self.module.expressions[argument(0).index()],
                    js::Expr::Literal(js::Literal::String(_))
                ) {
                    return Ok(self.module.expressions[argument(0).index()].clone());
                }
                let empty = self.string(&crate::literal::StringValue::default())?;
                let empty = self.literal(js::Literal::String(empty))?;
                self.host_binary(js::Binary::Add, argument(0), empty)?
            }
            // Under the numeric-lengths assumption a length is already a Number.
            B::JsNumber
                if count == 1
                    && self.compact
                    && self.contract.assumptions.numeric_lengths
                    && self.length_member(argument(0)) =>
            {
                self.module.expressions[argument(0).index()].clone()
            }
            // `+5` and `+(+a*2)` are their operands: converting a number
            // returns it unchanged.
            B::JsNumber if count == 1 && self.numeric(argument(0)) => {
                self.module.expressions[argument(0).index()].clone()
            }
            B::JsNumber if count == 1 => js::Expr::Unary {
                op: js::Unary::Plus,
                value: argument(0),
            },
            B::JsAssume if count == 1 => self.module.expressions[argument(0).index()].clone(),
            B::JsBox if count == 1 => {
                let callee = self.host_path(&["Object"])?;
                self.host_call(callee, arguments, Invocation::Value)?
            }
            B::JsCall if count >= 2 => {
                let (callee, rest) = (argument(0), &arguments[1..]);
                if matches!(
                    self.module.expressions[rest[0].index()],
                    js::Expr::Literal(js::Literal::Undefined)
                ) {
                    let mut forwarded =
                        self.budget.vector(AllocationClass::Retained, rest.len())?;
                    for &value in &rest[1..] {
                        self.append(&mut forwarded, value)?;
                    }
                    return self.host_call(callee, forwarded, Invocation::Value);
                }
                let property = js::Property::Named(self.text("call")?);
                let call = self.expression(js::Expr::Member {
                    object: callee,
                    property,
                })?;
                let mut forwarded = self.budget.vector(AllocationClass::Retained, rest.len())?;
                for &value in rest {
                    self.append(&mut forwarded, value)?;
                }
                self.host_call(call, forwarded, Invocation::Reference)?
            }
            B::JsApply if count == 3 => {
                let property = js::Property::Named(self.text("apply")?);
                let apply = self.expression(js::Expr::Member {
                    object: argument(0),
                    property,
                })?;
                let mut forwarded = self.budget.vector(AllocationClass::Retained, 2)?;
                self.append(&mut forwarded, argument(1))?;
                self.append(&mut forwarded, argument(2))?;
                self.host_call(apply, forwarded, Invocation::Reference)?
            }
            B::JsConstruct if count >= 1 => {
                let mut forwarded = self.budget.vector(AllocationClass::Retained, count - 1)?;
                for &value in &arguments[1..] {
                    self.append(&mut forwarded, value)?;
                }
                js::Expr::Construct {
                    callee: argument(0),
                    arguments: forwarded,
                }
            }
            B::JsInvoke if count >= 2 => {
                let callee = self.host_member(argument(0), argument(1))?;
                let mut forwarded = self.budget.vector(AllocationClass::Retained, count - 2)?;
                for &value in &arguments[2..] {
                    self.append(&mut forwarded, value)?;
                }
                self.host_call(callee, forwarded, Invocation::Reference)?
            }
            B::JsGet if count == 2 => js::Expr::Member {
                object: argument(0),
                property: js::Property::Computed(argument(1)),
            },
            B::JsSet if count == 3 => {
                let target = self.host_member(argument(0), argument(1))?;
                js::Expr::Assign {
                    target,
                    value: argument(2),
                }
            }
            B::JsDelete if count == 2 => {
                let target = self.host_member(argument(0), argument(1))?;
                js::Expr::Unary {
                    op: js::Unary::Delete,
                    value: target,
                }
            }
            B::JsHas if count == 2 => {
                // `key in Object(value)`: a primitive receiver is boxed.
                let boxer = self.host_path(&["Object"])?;
                let mut boxed = self.budget.vector(AllocationClass::Retained, 1)?;
                self.append(&mut boxed, argument(0))?;
                let object = self.expression(js::Expr::Call {
                    callee: boxer,
                    arguments: boxed,
                    invocation: Invocation::Value,
                })?;
                self.host_binary(js::Binary::In, argument(1), object)?
            }
            B::JsIn if count == 2 => self.host_binary(js::Binary::In, argument(0), argument(1))?,
            B::JsInstanceOf if count == 2 => {
                self.host_binary(js::Binary::InstanceOf, argument(0), argument(1))?
            }
            B::JsSubtract if count == 2 => {
                self.host_binary(js::Binary::Subtract, argument(0), argument(1))?
            }
            B::JsMultiply if count == 2 => {
                self.host_binary(js::Binary::Multiply, argument(0), argument(1))?
            }
            B::JsDivide if count == 2 => {
                self.host_binary(js::Binary::Divide, argument(0), argument(1))?
            }
            B::JsNegate if count == 1 => js::Expr::Unary {
                op: js::Unary::Negate,
                value: argument(0),
            },
            B::JsMethod0
            | B::JsMethod1
            | B::JsMethod2
            | B::JsMethod3
            | B::JsMethod4
            | B::JsMethod5
            | B::JsMethod6
            | B::JsMethod7
            | B::JsMethod8
            | B::JsMethod9
            | B::JsMethod10
            | B::JsMethodRest
            | B::JsStaticRest
                if count == 1 =>
            {
                let factory = self.method_factory(builtin)?;
                let callee = self.reference(factory)?;
                self.host_call(callee, arguments, Invocation::Value)?
            }
            _ => return Err(self.error(span, "semantic JavaScript builtin implementation")),
        })
    }
}
