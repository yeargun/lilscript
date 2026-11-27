//! The edit journal (plan M5.2; architecture §8.1, "Target edits"): what a
//! rule changed, recorded by the typed helpers every edit of the tree goes
//! through.
//!
//! A rule runs between `open_journal` and `take_journal`. Each helper records
//! the slot it edits:
//! * a region whose statement list or scope changed;
//! * a node rewritten in place;
//! * a binding or a function record changed;
//! * the module's tables (imports, exports, root rows, scopes).
//!
//! Slots a rule creates need no entry: they are reachable only through an
//! edit of a slot that already existed. `renumber` carries the node entries
//! to their new ids. The journal's edit count is the scheduler's signal
//! (M5.3a): a rule that recorded nothing changed nothing, so a round in which
//! no rule recorded an edit is the fixed point. Its entries are the dirty
//! slots incremental work re-runs on (M5.7).
//!
//! Test and debug builds check a journal against the actual difference
//! (`check_journal`): every region, binding, function and table that differs
//! from the snapshot taken when the rule started is recorded, and a rule that
//! recorded an edit changed something.
//!
//! Prior art: Oxc's `PassChanges` (`oxc@591966d
//! crates/oxc_minifier/src/state.rs:29-60`) records the references a pass
//! removed and whether it asked for another pass, and a debug walk checks
//! the removals (`compression_pass.rs:68`); Closure reports each change to its
//! enclosing function scope (`Compiler.reportChangeToEnclosingScope`) and
//! verifies the reports in its validity checks (`ChangeVerifier`).

use super::*;

/// The slots that existed when a rule began. A bit is enough: repeating an
/// edit does not allocate or duplicate a dirty entry. New nodes are reached
/// through an existing parent edit and need no separate slot.
#[derive(Debug, Clone, Default, PartialEq)]
struct RecordedSlots {
    words: Vec<u64>,
    limit: usize,
}

impl RecordedSlots {
    fn new(limit: usize, budget: &mut AllocationBudget<'_>) -> Result<Self, AllocationError> {
        Ok(Self {
            words: budget.filled(AllocationClass::Retained, limit.div_ceil(64), 0)?,
            limit,
        })
    }

    fn mark(&mut self, slot: usize) {
        if slot < self.limit {
            self.words[slot / 64] |= 1 << (slot % 64);
        }
    }

    fn iter(&self) -> impl Iterator<Item = usize> + '_ {
        self.words.iter().enumerate().flat_map(|(index, &word)| {
            let mut remaining = word;
            std::iter::from_fn(move || {
                if remaining == 0 {
                    return None;
                }
                let bit = remaining.trailing_zeros() as usize;
                remaining &= remaining - 1;
                Some(index * 64 + bit)
            })
        })
    }

    fn bytes(&self) -> u64 {
        // Backing was allocated by the admitted usize Layout.
        (self.words.capacity() * std::mem::size_of::<u64>()) as u64
    }
}

/// What the rules changed since the journal was opened.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Journal {
    /// A rule is running: the helpers record only then.
    open: bool,
    /// Edits recorded, including repeats of one slot.
    edits: u64,
    regions: RecordedSlots,
    expressions: RecordedSlots,
    bindings: RecordedSlots,
    functions: RecordedSlots,
    /// Imports, exports, root rows or scopes changed.
    tables: bool,
    /// Node identity changes invalidate every expression-dependent proof even
    /// when permutation leaves arena lengths unchanged.
    renumbered: bool,
}

impl Journal {
    pub(super) fn clone_in(
        &self,
        budget: &mut AllocationBudget<'_>,
    ) -> Result<Self, AllocationError> {
        let copy = |slots: &RecordedSlots,
                    budget: &mut AllocationBudget<'_>|
         -> Result<RecordedSlots, AllocationError> {
            Ok(RecordedSlots {
                words: budget.copy_slice(AllocationClass::Retained, &slots.words)?,
                limit: slots.limit,
            })
        };
        Ok(Self {
            open: self.open,
            edits: self.edits,
            tables: self.tables,
            renumbered: self.renumbered,
            regions: copy(&self.regions, budget)?,
            expressions: copy(&self.expressions, budget)?,
            bindings: copy(&self.bindings, budget)?,
            functions: copy(&self.functions, budget)?,
        })
    }

    pub(super) fn changed_domains(&self) -> u8 {
        if self.renumbered {
            return 31;
        }
        u8::from(self.expressions.iter().next().is_some())
            | (u8::from(self.regions.iter().next().is_some()) << 1)
            | (u8::from(self.bindings.iter().next().is_some()) << 2)
            | (u8::from(self.functions.iter().next().is_some()) << 3)
            | (u8::from(self.tables) << 4)
    }

    /// The number of edits recorded: zero when the rule changed nothing.
    pub(crate) fn edits(&self) -> u64 {
        self.edits
    }

    fn edit(&mut self) -> bool {
        if self.open {
            self.edits = self.edits.saturating_add(1);
        }
        self.open
    }

    fn region(&mut self, region: RegionId) {
        if self.edit() {
            self.regions.mark(region.index());
        }
    }

    fn expression(&mut self, expression: ExprId) {
        if self.edit() {
            self.expressions.mark(expression.index());
        }
    }

    fn binding(&mut self, binding: BindingId) {
        if self.edit() {
            self.bindings.mark(binding.index());
        }
    }

    fn function(&mut self, function: FunctionId) {
        if self.edit() {
            self.functions.mark(function.index());
        }
    }

    fn tables(&mut self) {
        if self.edit() {
            self.tables = true;
        }
    }

    /// Carry the node entries through a renumbering; a node that did not
    /// survive leaves the journal (its parent's edit is recorded).
    pub(super) fn renumber(
        &mut self,
        map: &[Option<ExprId>],
        budget: &mut AllocationBudget<'_>,
    ) -> Result<(), AllocationError> {
        if !self.open {
            return Ok(());
        }
        let mut phase = budget.scope();
        let mut remapped = RecordedSlots::new(map.len(), &mut phase)?;
        phase.work(
            crate::compilation_policy::WorkKind::Edit,
            self.expressions.words.len() as u64 + self.expressions.limit as u64,
        )?;
        for id in self.expressions.iter() {
            if let Some(Some(new)) = map.get(id) {
                remapped.mark(new.index());
            }
        }
        phase.finish_retained()?;
        let old = std::mem::replace(&mut self.expressions, remapped);
        self.renumbered = true;
        let bytes = old.bytes();
        drop(old);
        budget.release(AllocationClass::Retained, bytes)
    }

    fn bytes(&self) -> u64 {
        self.regions.bytes()
            + self.expressions.bytes()
            + self.bindings.bytes()
            + self.functions.bytes()
    }

    /// Drop backing before its reservation, preserving the caller's arenas.
    pub(super) fn release(self, budget: &mut AllocationBudget<'_>) -> Result<(), AllocationError> {
        let bytes = self.bytes();
        drop(self);
        budget.release(AllocationClass::Retained, bytes)
    }
}

// The typed mutation helpers. Every edit of a tree slot that existed when the
// rule started goes through one of these (or through the root-row helpers,
// which record their region).
impl Module {
    /// Admit the complete dirty-slot map before a rule can edit the tree.
    pub(crate) fn open_journal_admitted(
        &mut self,
        budget: &mut AllocationBudget<'_>,
    ) -> Result<(), AllocationError> {
        assert!(!self.journal.open, "a target rule cannot nest its journal");
        let mut phase = budget.scope();
        let journal = Journal {
            open: true,
            edits: 0,
            regions: RecordedSlots::new(self.regions.len(), &mut phase)?,
            expressions: RecordedSlots::new(self.expressions.len(), &mut phase)?,
            bindings: RecordedSlots::new(self.bindings.len(), &mut phase)?,
            functions: RecordedSlots::new(self.functions.len(), &mut phase)?,
            tables: false,
            renumbered: false,
        };
        phase.finish_retained()?;
        self.journal = journal;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn open_journal(&mut self) {
        self.open_journal_admitted(&mut AllocationBudget::new(None))
            .unwrap();
    }

    /// Stop recording: what the rule changed.
    pub(crate) fn take_journal(&mut self) -> Journal {
        let mut journal = std::mem::take(&mut self.journal);
        journal.open = false;
        journal
    }

    /// Replace the node at `id`; returns whether it differed.
    pub(crate) fn set_expression(&mut self, id: ExprId, node: Expr) -> bool {
        if self.expressions[id.index()] == node {
            return false;
        }
        self.expressions[id.index()] = node;
        self.journal.expression(id);
        true
    }

    /// The node at `id`, for an edit in place.
    pub(crate) fn expression_mut(&mut self, id: ExprId) -> &mut Expr {
        self.journal.expression(id);
        &mut self.expressions[id.index()]
    }

    /// The statements of `region`, for an edit.
    pub(crate) fn statements_mut(&mut self, region: usize) -> &mut Vec<Statement> {
        self.journal
            .region(RegionId::try_new(region).expect("a region index"));
        &mut self.regions[region].statements
    }

    /// Replace statement `index` of `region`; returns whether it differed.
    pub(crate) fn set_statement(
        &mut self,
        region: usize,
        index: usize,
        statement: Statement,
    ) -> bool {
        if self.regions[region].statements[index] == statement {
            return false;
        }
        self.statements_mut(region)[index] = statement;
        true
    }

    /// Give `region` the scope `scope`.
    pub(crate) fn set_region_scope(&mut self, region: RegionId, scope: ScopeId) {
        if self.regions[region.index()].scope != scope {
            self.regions[region.index()].scope = scope;
            self.journal.region(region);
        }
    }

    /// The record of `binding`, for an edit.
    pub(crate) fn binding_mut(&mut self, binding: BindingId) -> &mut Binding {
        self.journal.binding(binding);
        &mut self.bindings[binding.index()]
    }

    /// The record of `function`, for an edit.
    pub(crate) fn function_mut(&mut self, function: FunctionId) -> &mut Function {
        self.journal.function(function);
        &mut self.functions[function.index()]
    }

    /// Imports, exports or scopes are about to change.
    pub(crate) fn tables_mut(&mut self) -> &mut Self {
        self.journal.tables();
        self
    }

    /// Record an edit of `region`'s statements made through a helper that
    /// borrows them directly (the root-row helpers).
    pub(super) fn journal_region(&mut self, region: usize) {
        self.journal
            .region(RegionId::try_new(region).expect("a region index"));
        if self.rows_of(region) {
            self.journal.tables();
        }
    }
}

#[cfg(any(test, debug_assertions))]
mod check {
    use super::*;
    use std::hash::{Hash, Hasher};

    fn hasher() -> std::collections::hash_map::DefaultHasher {
        std::collections::hash_map::DefaultHasher::new()
    }

    /// Each node's digest: its own shape and its children's digests, so a
    /// renumbering changes none.
    fn expression_digests(expressions: &[Expr]) -> Vec<u64> {
        let mut digests: Vec<Option<u64>> = vec![None; expressions.len()];
        let mut stack = Vec::new();
        for start in 0..expressions.len() {
            stack.push((start, false));
            while let Some((index, expanded)) = stack.pop() {
                if digests[index].is_some() {
                    continue;
                }
                let node = &expressions[index];
                if !expanded {
                    stack.push((index, true));
                    let _ = node.visit_children(|child| {
                        if child.index() < expressions.len() && digests[child.index()].is_none() {
                            stack.push((child.index(), false));
                        }
                        Ok::<(), ()>(())
                    });
                    continue;
                }
                let mut state = hasher();
                let mut shape = node.clone();
                shape.remap_children(|_| ExprId::new(0));
                format!("{shape:?}").hash(&mut state);
                let _ = node.visit_children(|child| {
                    digests
                        .get(child.index())
                        .copied()
                        .flatten()
                        .unwrap_or(u64::MAX)
                        .hash(&mut state);
                    Ok::<(), ()>(())
                });
                digests[index] = Some(state.finish());
            }
        }
        digests
            .into_iter()
            .map(|digest| digest.unwrap_or(0))
            .collect()
    }

    /// A region's digest: its scope and its statements, each with its nodes'
    /// digests in place of their ids.
    fn region_digest(region: &Region, digests: &[u64]) -> u64 {
        let mut state = hasher();
        region.scope.hash(&mut state);
        for statement in &region.statements {
            let mut shape = statement.clone();
            shape.remap_expressions(|_| ExprId::new(0));
            format!("{shape:?}").hash(&mut state);
            statement.visit_expressions(|root| {
                digests
                    .get(root.index())
                    .copied()
                    .unwrap_or(u64::MAX)
                    .hash(&mut state)
            });
        }
        state.finish()
    }

    impl Module {
        /// Check `journal`, recorded by a rule that started from `before`,
        /// against what actually differs now: every changed region still
        /// reachable, binding, function and table is recorded, and a rule
        /// that recorded an edit changed something.
        pub(crate) fn check_journal(
            &self,
            before: &Module,
            journal: &Journal,
        ) -> Result<(), String> {
            let old = expression_digests(&before.expressions);
            let new = expression_digests(&self.expressions);
            // The regions reachable now, and the ones holding each node the
            // journal names.
            let named: std::collections::HashSet<usize> = journal.expressions.iter().collect();
            let mut claimed = vec![false; self.regions.len()];
            for region in journal.regions.iter() {
                if let Some(slot) = claimed.get_mut(region) {
                    *slot = true;
                }
            }
            let mut reached = vec![false; self.regions.len()];
            let mut regions = vec![self.root];
            let mut nodes = Vec::new();
            while let Some(region) = regions.pop() {
                if std::mem::replace(&mut reached[region.index()], true) {
                    continue;
                }
                for statement in &self.regions[region.index()].statements {
                    statement.visit_regions(|child| regions.push(child));
                    if let Statement::Function { function, .. } = statement {
                        regions.push(self.functions[function.index()].body);
                    }
                    statement.visit_expressions(|root| nodes.push(root));
                    while let Some(id) = nodes.pop() {
                        if named.contains(&id.index()) {
                            claimed[region.index()] = true;
                        }
                        let node = &self.expressions[id.index()];
                        for function in node.created_functions() {
                            regions.push(self.functions[function.index()].body);
                        }
                        let _ = node.visit_children(|child| {
                            nodes.push(child);
                            Ok::<(), ()>(())
                        });
                    }
                }
            }
            let mut missing = Vec::new();
            let mut changed = false;
            for (index, region) in self.regions.iter().enumerate() {
                let Some(previous) = before.regions.get(index) else {
                    continue;
                };
                let differs = region_digest(region, &new) != region_digest(previous, &old);
                changed |= differs;
                if differs && reached[index] && !claimed[index] {
                    missing.push(format!("region {index}"));
                }
            }
            // A node rewritten outside every region (a dead one) changed the
            // arena, though no region shows it.
            changed |= self
                .expressions
                .iter()
                .zip(&before.expressions)
                .any(|(node, previous)| node != previous);
            let bindings: std::collections::HashSet<usize> = journal.bindings.iter().collect();
            for (index, binding) in self.bindings.iter().enumerate() {
                if before
                    .bindings
                    .get(index)
                    .is_some_and(|previous| previous != binding)
                {
                    changed = true;
                    if !bindings.contains(&index) {
                        missing.push(format!("binding {index}"));
                    }
                }
            }
            let functions: std::collections::HashSet<usize> = journal.functions.iter().collect();
            for (index, function) in self.functions.iter().enumerate() {
                if before
                    .functions
                    .get(index)
                    .is_some_and(|previous| previous != function)
                {
                    changed = true;
                    if !functions.contains(&index) {
                        missing.push(format!("function {index}"));
                    }
                }
            }
            let tables = self.imports != before.imports
                || self.exports != before.exports
                || self.root_rows != before.root_rows
                || self.integrated_hosts != before.integrated_hosts
                || self.scopes.get(..before.scopes.len()) != Some(&before.scopes[..]);
            changed |= tables;
            if tables && !journal.tables {
                missing.push("the tables".to_string());
            }
            if !missing.is_empty() {
                return Err(format!("unrecorded edits: {}", missing.join(", ")));
            }
            if journal.edits > 0 && !changed {
                return Err(format!("{} edits recorded, nothing changed", journal.edits));
            }
            Ok(())
        }
    }
}

#[cfg(test)]
#[path = "journal_tests.rs"]
mod tests;
