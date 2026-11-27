//! A coherent field-name assignment for proved private object layouts.
//! Identity, never an emitted spelling, joins a construction and its accesses.
use super::*;
use crate::compilation_policy::WorkKind;
use crate::output_budget::{AllocationBudget, AllocationClass::Scratch, AllocationError};

#[derive(Clone, Copy, Default)]
struct Class {
    present: bool,
    blocked: bool,
    base: Option<usize>,
    fields: usize,
    slot_start: usize,
}

pub(super) struct Plan {
    classes: Vec<Class>,
    /// Per-class frequency-ordered, inheritance-safe color for each flattened field slot.
    slot_colors: Vec<usize>,
    /// Logical short-name slots mapped around reserved public spellings.
    /// Empty when there are no reserved names, so the common map is identity.
    ordinals: Vec<usize>,
}

fn introducer(
    classes: &[Class],
    mut class_index: usize,
    slot: usize,
    budget: &mut AllocationBudget<'_>,
) -> Result<usize, AllocationError> {
    for _ in 0..classes.len() {
        budget.work(WorkKind::Analysis, 1)?;
        let Some(base) = classes[class_index].base else {
            return Ok(class_index);
        };
        if slot < classes[base].fields {
            class_index = base;
        } else {
            return Ok(class_index);
        }
    }
    Err(AllocationError::Capacity)
}

fn root(
    parents: &mut [usize],
    start: usize,
    budget: &mut AllocationBudget<'_>,
) -> Result<usize, AllocationError> {
    let mut at = start;
    for _ in 0..parents.len() {
        budget.work(WorkKind::Analysis, 1)?;
        if parents[at] == at {
            let result = at;
            at = start;
            while parents[at] != at {
                budget.work(WorkKind::Analysis, 1)?;
                let next = parents[at];
                parents[at] = result;
                at = next;
            }
            return Ok(result);
        }
        at = parents[at];
    }
    Err(AllocationError::Capacity)
}

impl Plan {
    pub(super) fn new(
        program: &Program<'_>,
        preserved: &[String],
        pristine: bool,
        budget: &mut AllocationBudget<'_>,
    ) -> Result<Self, AllocationError> {
        budget.work(WorkKind::Analysis, program.classes.len() as u64)?;
        let count = program
            .classes
            .iter()
            .map(|c| c.identity.index() + 1)
            .max()
            .unwrap_or(0);
        let mut classes = budget.filled(Scratch, count, Class::default())?;
        let mut parents = budget.vector(Scratch, count)?;
        for index in 0..count {
            budget.work(WorkKind::Analysis, 1)?;
            parents.push(index);
        }
        for definition in program.classes.iter() {
            budget.work(WorkKind::Analysis, 1)?;
            // Kept classes initialize through assignments. Without the explicit
            // pristine contract an inherited setter could observe their keys.
            // Even pristine Object.prototype has the __proto__ setter.
            let mut prototype_observable = definition.observed && !pristine;
            if definition.observed && pristine {
                for &(key, _) in &definition.fields {
                    budget.work(WorkKind::Analysis, 1)?;
                    prototype_observable |=
                        program.strings[key.index()].as_unicode() == Some("__proto__");
                }
            }
            classes[definition.identity.index()] = Class {
                present: true,
                blocked: definition.external
                    || definition.reflected
                    || prototype_observable
                    || definition.published,
                base: definition.base.map(|base| base.index()),
                fields: definition.fields.len(),
                slot_start: 0,
            };
        }
        for index in 0..count {
            budget.work(WorkKind::Analysis, 1)?;
            if let Some(base) = classes[index].base {
                let base = classes
                    .get(base)
                    .filter(|c| c.present)
                    .map(|_| base)
                    .ok_or(AllocationError::Capacity)?;
                let left = root(&mut parents, index, budget)?;
                let right = root(&mut parents, base, budget)?;
                parents[left] = right;
            }
        }
        let mut blocked = budget.filled(Scratch, count, false)?;
        for index in 0..count {
            let root = root(&mut parents, index, budget)?;
            blocked[root] |= classes[index].blocked;
        }
        let mut own_start = budget.filled(Scratch, count, 0usize)?;
        let mut own_offset = budget.filled(Scratch, count, 0usize)?;
        let mut own_count = budget.filled(Scratch, count, 0usize)?;
        let mut logical_count = 0usize;
        let mut total_slots = 0usize;
        for index in 0..count {
            budget.work(WorkKind::Analysis, 1)?;
            let root = parents[index];
            classes[index].blocked = blocked[root];
            if !classes[index].present || blocked[root] {
                continue;
            }
            // Flattened, base-first slots are the interference relation:
            // ancestors coexist on an instance; sibling-only fields do not.
            // The checked field identity still selects each access's slot.
            let base_fields = if let Some(base) = classes[index].base {
                if classes[index].fields < classes[base].fields {
                    return Err(AllocationError::Capacity);
                }
                classes[base].fields
            } else {
                0
            };
            own_start[index] = base_fields;
            own_offset[index] = logical_count;
            let added = classes[index].fields - base_fields;
            own_count[index] = added;
            logical_count = logical_count
                .checked_add(added)
                .ok_or(AllocationError::Capacity)?;
            classes[index].slot_start = total_slots;
            total_slots = total_slots
                .checked_add(classes[index].fields)
                .ok_or(AllocationError::Capacity)?;
        }
        // Build logical field entries `(origin_class, slot, static_frequency)`.
        let mut logical = budget.vector(Scratch, logical_count)?;
        for index in 0..count {
            if !classes[index].present || classes[index].blocked {
                continue;
            }
            for slot in own_start[index]..classes[index].fields {
                budget.work(WorkKind::Analysis, 1)?;
                logical.push((index, slot, 0u64));
            }
        }
        // Count static field reads, writes, checks, and instance initializations
        // so hot fields win the shortest 1-char spellings and share names across
        // unrelated classes (improving raw, gzip, and Brotli compression).
        if logical_count > 0 {
            for unit in &program.units {
                let data = unit.data();
                budget.work(WorkKind::Analysis, data.operations.len() as u64)?;
                for operation in &data.operations {
                    match &operation.kind {
                        OperationKind::Load(place)
                        | OperationKind::Store(place)
                        | OperationKind::CheckPlace(place) => {
                            if let Some(Place::ClassField { field, .. }) =
                                data.places.get(place.index())
                            {
                                let class_idx = field.nominal.index();
                                let slot = field.slot as usize;
                                if let Some(class) = classes
                                    .get(class_idx)
                                    .filter(|c| c.present && !c.blocked && slot < c.fields)
                                {
                                    let _ = class;
                                    let origin = introducer(&classes, class_idx, slot, budget)?;
                                    let entry = own_offset[origin] + (slot - own_start[origin]);
                                    logical[entry].2 = logical[entry].2.saturating_add(1);
                                }
                            }
                        }
                        OperationKind::Allocate {
                            kind: AllocationKind::Instance { class, keys },
                            ..
                        } => {
                            let class_idx = class.index();
                            if let Some(class) =
                                classes.get(class_idx).filter(|c| c.present && !c.blocked)
                            {
                                let limit = keys.len().min(class.fields);
                                for slot in 0..limit {
                                    let origin = introducer(&classes, class_idx, slot, budget)?;
                                    let entry = own_offset[origin] + (slot - own_start[origin]);
                                    logical[entry].2 = logical[entry].2.saturating_add(1);
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        // Build child links so coloring only inspects ancestors + descendants of
        // each field's introducing class (sibling subclasses do not interfere).
        let mut child_head = budget.filled(Scratch, count, usize::MAX)?;
        let mut child_next = budget.filled(Scratch, count, usize::MAX)?;
        for index in 0..count {
            budget.work(WorkKind::Analysis, 1)?;
            if !classes[index].present || classes[index].blocked {
                continue;
            }
            if let Some(base) = classes[index].base {
                child_next[index] = child_head[base];
                child_head[base] = index;
            }
        }
        let mut order = budget.vector(Scratch, logical_count)?;
        for index in 0..logical_count {
            order.push(index);
        }
        budget.work(WorkKind::Analysis, (logical_count as u64).saturating_mul(8))?;
        order.sort_by(|&a, &b| {
            logical[b]
                .2
                .cmp(&logical[a].2)
                .then_with(|| logical[a].1.cmp(&logical[b].1))
                .then_with(|| logical[a].0.cmp(&logical[b].0))
        });
        let mut assigned = budget.filled(Scratch, logical_count, usize::MAX)?;
        let mut stack = budget.vector(Scratch, count)?;
        let mut used = budget.vector(Scratch, count.max(1))?;
        let mut width = 0usize;
        for &entry in &order {
            let origin = logical[entry].0;
            used.clear();
            // Collect already-assigned colors in `origin`, its ancestors, and its descendants.
            let mut cursor = classes[origin].base;
            while let Some(ancestor) = cursor {
                budget.work(WorkKind::Analysis, 1)?;
                let start = own_offset[ancestor];
                for &color in &assigned[start..start + own_count[ancestor]] {
                    if color != usize::MAX {
                        if used.len() == used.capacity() {
                            let grow = used.len().max(8);
                            budget.reserve_vec(Scratch, &mut used, grow)?;
                        }
                        used.push(color);
                    }
                }
                cursor = classes[ancestor].base;
            }
            stack.clear();
            stack.push(origin);
            while let Some(node) = stack.pop() {
                budget.work(WorkKind::Analysis, 1)?;
                let start = own_offset[node];
                for &color in &assigned[start..start + own_count[node]] {
                    if color != usize::MAX {
                        if used.len() == used.capacity() {
                            let grow = used.len().max(8);
                            budget.reserve_vec(Scratch, &mut used, grow)?;
                        }
                        used.push(color);
                    }
                }
                let mut child = child_head[node];
                while child != usize::MAX {
                    budget.work(WorkKind::Analysis, 1)?;
                    stack.push(child);
                    child = child_next[child];
                }
            }
            let mut color = 0usize;
            while used.contains(&color) {
                budget.work(WorkKind::Analysis, 1)?;
                color = color.checked_add(1).ok_or(AllocationError::Capacity)?;
            }
            assigned[entry] = color;
            width = width.max(color + 1);
        }
        let mut slot_colors = budget.filled(Scratch, total_slots, 0usize)?;
        for index in 0..count {
            if !classes[index].present || classes[index].blocked {
                continue;
            }
            let base = classes[index].slot_start;
            for slot in 0..classes[index].fields {
                let origin = introducer(&classes, index, slot, budget)?;
                let entry = own_offset[origin] + (slot - own_start[origin]);
                slot_colors[base + slot] = assigned[entry];
            }
        }
        let mut ordinals = Vec::new();
        if !preserved.is_empty() {
            ordinals = budget.vector(Scratch, width)?;
            let mut ordinal = 0usize;
            while ordinals.len() != width {
                let mut bytes = [0; usize::BITS as usize];
                let spelling = spelling_bytes(ordinal, &mut bytes);
                let mut reserved = false;
                for name in preserved {
                    budget.work(WorkKind::Analysis, name.len() as u64 + 1)?;
                    reserved |= name.as_bytes() == spelling;
                }
                if !reserved {
                    ordinals.push(ordinal);
                }
                ordinal = ordinal.checked_add(1).ok_or(AllocationError::Capacity)?;
            }
        }
        discard(used, budget)?;
        discard(stack, budget)?;
        discard(assigned, budget)?;
        discard(order, budget)?;
        discard(child_next, budget)?;
        discard(child_head, budget)?;
        discard(logical, budget)?;
        discard(own_count, budget)?;
        discard(own_offset, budget)?;
        discard(own_start, budget)?;
        discard(parents, budget)?;
        discard(blocked, budget)?;
        Ok(Self {
            classes,
            slot_colors,
            ordinals,
        })
    }

    pub(super) fn slot(
        &self,
        field: FieldRef,
        budget: &mut AllocationBudget<'_>,
    ) -> Result<Option<usize>, AllocationError> {
        budget.work(WorkKind::Analysis, 1)?;
        let slot = field.slot as usize;
        let class = self
            .classes
            .get(field.nominal.index())
            .filter(|class| class.present && slot < class.fields)
            .ok_or(AllocationError::Capacity)?;
        Ok((!class.blocked).then(|| {
            let color = self.slot_colors[class.slot_start + slot];
            if self.ordinals.is_empty() {
                color
            } else {
                self.ordinals[color]
            }
        }))
    }

    /// Full legal identifier continuations, shared with lexical compaction. Keys may
    /// be keywords, and constructors create these as own data properties.
    pub(super) fn spelling(
        slot: usize,
        budget: &mut AllocationBudget<'_>,
    ) -> Result<String, AllocationError> {
        let mut bytes = [0; usize::BITS as usize];
        let spelling = spelling_bytes(slot, &mut bytes);
        budget.work(WorkKind::Render, spelling.len() as u64)?;
        budget.string(
            crate::output_budget::AllocationClass::Retained,
            std::str::from_utf8(spelling).expect("ASCII property alphabet"),
        )
    }
}

fn spelling_bytes(slot: usize, bytes: &mut [u8; usize::BITS as usize]) -> &[u8] {
    let length =
        crate::identifier_names::encode(slot, crate::identifier_names::ALPHABET, true, bytes);
    &bytes[..length]
}

fn discard<T>(value: Vec<T>, budget: &mut AllocationBudget<'_>) -> Result<(), AllocationError> {
    let bytes = value
        .capacity()
        .checked_mul(std::mem::size_of::<T>())
        .ok_or(AllocationError::Capacity)?;
    drop(value);
    budget.release(Scratch, bytes as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frequency_ordered_private_fields_give_hot_late_fields_one_char_names_and_share_across_siblings(
    ) {
        // Class with 60 fields where the last field (slot 59) is accessed heavily:
        // frequency ordering must assign it color 0 (`a`, 1 byte) instead of a 2-char name.
        let mut decls = String::from("class Wide {\n");
        let mut inits = String::new();
        for i in 0..60 {
            decls.push_str(&format!("  int f{i};\n"));
            inits.push_str(&format!("    this.f{i} = {i};\n"));
        }
        decls.push_str(&format!("  init() {{\n{inits}  }}\n}}\n"));
        decls.push_str(
            r#"
class Base { int coldBase; init(int v) { this.coldBase = v; } int getBase() { return this.coldBase; } }
class SubA extends Base { int hotA; init(int v, int a) { super(v); this.hotA = a; } int work() { return this.hotA + this.hotA + this.hotA + this.getBase(); } }
class SubB extends Base { int hotB; init(int v, int b) { super(v); this.hotB = b; } int work() { return this.hotB + this.hotB + this.hotB + this.getBase(); } }
export int run(int k) {
  Wide w = new Wide();
  int sum = 0;
  for (int i = 0; i < k; i++) {
    sum += w.f59 + w.f59 + w.f59 + w.f59;
  }
  SubA a = new SubA(1, 2);
  SubB b = new SubB(3, 4);
  return sum + w.f0 + a.work() + b.work();
}
"#,
        );
        let arena = bumpalo::Bump::new();
        let syntax = crate::parse_source(&arena, &decls).unwrap();
        let checked = crate::analyze(&syntax).unwrap();
        let program = from_checked_source(&syntax, &checked).unwrap();
        let mut budget = AllocationBudget::new(None);
        let plan = Plan::new(&program, &[], true, &mut budget).unwrap();

        assert_eq!(program.classes.len(), 4);
        assert_eq!(program.classes[0].name, "Wide");
        assert_eq!(program.classes[1].name, "Base");
        assert_eq!(program.classes[2].name, "SubA");
        assert_eq!(program.classes[3].name, "SubB");
        let wide = program.classes[0].identity;
        let slot59 = plan
            .slot(
                FieldRef {
                    nominal: wide,
                    slot: 59,
                },
                &mut budget,
            )
            .unwrap()
            .unwrap();
        assert_eq!(slot59, 0, "hottest field (f59) must get slot 0 (`a`)");
        let spelling59 = Plan::spelling(slot59, &mut budget).unwrap();
        assert_eq!(spelling59, "a");

        // Inherited field must get the exact same color on Base, SubA, and SubB,
        // and sibling subclasses SubA and SubB may reuse the same short color for their own fields.
        let base = program.classes[1].identity;
        let sub_a = program.classes[2].identity;
        let sub_b = program.classes[3].identity;
        let base_c0 = plan
            .slot(
                FieldRef {
                    nominal: base,
                    slot: 0,
                },
                &mut budget,
            )
            .unwrap()
            .unwrap();
        let sub_a_c0 = plan
            .slot(
                FieldRef {
                    nominal: sub_a,
                    slot: 0,
                },
                &mut budget,
            )
            .unwrap()
            .unwrap();
        let sub_b_c0 = plan
            .slot(
                FieldRef {
                    nominal: sub_b,
                    slot: 0,
                },
                &mut budget,
            )
            .unwrap()
            .unwrap();
        assert_eq!(base_c0, sub_a_c0);
        assert_eq!(base_c0, sub_b_c0);
        let sub_a_own = plan
            .slot(
                FieldRef {
                    nominal: sub_a,
                    slot: 1,
                },
                &mut budget,
            )
            .unwrap()
            .unwrap();
        let sub_b_own = plan
            .slot(
                FieldRef {
                    nominal: sub_b,
                    slot: 1,
                },
                &mut budget,
            )
            .unwrap()
            .unwrap();
        assert_ne!(sub_a_own, base_c0);
        assert_ne!(sub_b_own, base_c0);
        assert_eq!(
            sub_a_own, sub_b_own,
            "sibling subclasses reuse short colors"
        );
        // Verify full compiled output runs identically in Node with property mangling enabled!
        let cfg: crate::config::ProjectConfig = toml::from_str(
            "objective.codecs='raw'\neffort.level=13\n[policy]\nversion=3\n[policy.tactics]\nproperty-mangling='on'\nscalar-replacement='off'\ninlining='off'\n",
        )
        .unwrap();
        let built = crate::build::compile_source(
            &decls,
            &cfg,
            crate::build::ServiceOptions {
                preserve_root_exports: true,
                ..crate::build::ServiceOptions::default()
            },
        )
        .unwrap();
        let js = built
            .javascript(crate::js::selection::Objective::Raw)
            .unwrap()
            .javascript();
        let script = format!(
            "const m = await import('data:text/javascript,' + encodeURIComponent({})); console.log(m.run(2));",
            serde_json::to_string(js).unwrap()
        );
        let out = std::process::Command::new("node")
            .args(["--input-type=module", "-e", &script])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}\n{js}",
            String::from_utf8_lossy(&out.stderr)
        );
        // 2 * (4 * 59) + 0 + (2+2+2+1) + (4+4+4+3) = 472 + 7 + 15 = 494
        assert_eq!(String::from_utf8(out.stdout).unwrap().trim(), "494");
    }
}
