//! Physical ownership witnesses derived from complete semantic occurrences.
//! A unique product bank has no whole-value observer. A transfer consumes one
//! SSA owner in the same activation that produced it. Neither answer changes
//! source value semantics, permits host aliases, or crosses a loop lifetime.
use super::activation::StructuredDominance;
use super::call_graph::Seal;
use super::uses::{CellUse, CellUseSite, UseIndex, ValueUse};
use super::*;
use crate::compilation_policy::WorkKind;
use crate::output_budget::{AllocationBudget, AllocationClass, AllocationError};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum StorageDemand {
    Products,
    Transfers,
}

#[derive(Default)]
pub(super) struct StorageProofs {
    unique: Vec<CellId>,
    unique_schemas: Vec<usize>,
    transfers: Vec<(UnitId, OpId, ValueId)>,
    borrowed: Vec<UnitId>,
    stack_cells: Vec<CellId>,
}
impl StorageProofs {
    pub fn borrowed(&self, body: UnitId) -> bool {
        self.borrowed.binary_search(&body).is_ok()
    }
    pub fn stack_cell(&self, cell: CellId) -> bool {
        self.stack_cells.binary_search(&cell).is_ok()
    }
    pub fn has_borrowed(&self) -> bool {
        !self.borrowed.is_empty()
    }
    /// An address-taken bit alone is insufficient: another closure can keep
    /// a callable alive while only invoking it directly. Follow every semantic
    /// occurrence, and require all aliases and calls to stay in the creation
    /// region of one synchronous activation. Unknown uses keep heap ownership.
    pub fn borrow_closures(
        &mut self,
        program: &Program<'_>,
        uses: &UseIndex,
        budget: &mut AllocationBudget<'_>,
    ) -> Result<(), AllocationError> {
        for body in &program.units {
            budget.work(WorkKind::Analysis, 1)?;
            if body.data().suspension != Suspension::None {
                continue;
            }
            let sites = uses.creators(body.id()).unwrap().sites();
            if sites.is_empty() {
                continue;
            }
            let mut valid = true;
            for site in sites {
                let data = program.unit(site.unit).unwrap();
                let op = &data.operations[site.operation.index()];
                if data.suspension != Suspension::None
                    || !borrowed_value(
                        program,
                        uses,
                        site.unit,
                        op.region,
                        op.result.unwrap(),
                        0,
                        budget,
                    )?
                {
                    valid = false;
                    break;
                }
            }
            if valid {
                budget.push(AllocationClass::Scratch, &mut self.borrowed, body.id())?;
            }
        }
        for (index, cell) in program.cells.iter().enumerate() {
            budget.work(WorkKind::Analysis, 1)?;
            if program.unit(cell.owner).unwrap().suspension != Suspension::None {
                continue;
            }
            let id = CellId::from_index(index).unwrap();
            let mut captured = false;
            let mut valid = true;
            for site in uses.cell(id).unwrap().sites() {
                budget.work(WorkKind::Analysis, 1)?;
                match *site {
                    CellUseSite::Unit {
                        unit,
                        usage: CellUse::Capture,
                    } => {
                        captured = true;
                        valid &= self.borrowed(unit);
                    }
                    CellUseSite::Export { .. } => valid = false,
                    _ => {}
                }
            }
            if valid && captured {
                budget.push(AllocationClass::Scratch, &mut self.stack_cells, id)?;
            }
        }
        Ok(())
    }
    pub fn unique(&self, cell: CellId) -> bool {
        self.unique.binary_search(&cell).is_ok()
    }
    pub fn unique_schema(&self, schema: usize) -> bool {
        self.unique_schemas.binary_search(&schema).is_ok()
    }
    pub fn transfers(&self, unit: UnitId, op: OpId, value: ValueId) -> bool {
        self.transfers.binary_search(&(unit, op, value)).is_ok()
    }
    pub fn build(
        program: &Program<'_>,
        uses: &UseIndex,
        seal: Seal,
        demand: StorageDemand,
        budget: &mut AllocationBudget<'_>,
    ) -> Result<Self, AllocationError> {
        let mut result = Self::default();
        if demand == StorageDemand::Transfers {
            for unit in &program.units {
                let id = unit.id();
                let data = unit.data();
                let parents = budget.filled(AllocationClass::Scratch, data.regions.len(), None)?;
                let positions =
                    budget.filled(AllocationClass::Scratch, data.operations.len(), 0)?;
                let dominance = StructuredDominance::build(data, parents, positions, |n| {
                    budget.work(WorkKind::Analysis, n as u64)
                })?;
                for (index, op) in data.operations.iter().enumerate() {
                    budget.work(WorkKind::Analysis, 1)?;
                    if !matches!(
                        op.kind,
                        OperationKind::Initialize(_) | OperationKind::CopyValue
                    ) && !matches!(op.kind, OperationKind::Store(p) if matches!(data.places[p.index()], Place::Cell(_)))
                    {
                        continue;
                    }
                    let args = data.operands(op.operands).unwrap_or(&[]);
                    let [source] = args else { continue };
                    if matches!(
                        program.types[data.values[source.index()].ty.index()],
                        Type::Int
                            | Type::Float
                            | Type::String
                            | Type::Bool
                            | Type::Null
                            | Type::Void
                            | Type::Enum(_)
                            | Type::Struct(_)
                            | Type::StructInstance { .. }
                    ) {
                        continue;
                    }
                    let definition = data.values[source.index()].definition;
                    let at = OpId::from_index(index).unwrap();
                    if data.operations[definition.index()].region != op.region {
                        continue;
                    }
                    let occurrences = uses.unit(id).unwrap().value_uses(*source).unwrap_or(&[]);
                    if !matches!(occurrences, [ValueUse::Operand { operation, .. }] if *operation == at)
                    {
                        continue;
                    }
                    if dominance.after(data, definition, at, |n| {
                        budget.work(WorkKind::Analysis, n as u64)
                    })? {
                        budget.push(
                            AllocationClass::Scratch,
                            &mut result.transfers,
                            (id, at, *source),
                        )?;
                    }
                }
                // Dominance buffers are owned by this formation scope. Drop their
                // actual storage here; the encompassing scope releases its charge.
            }
            return Ok(result);
        }
        let free = super::defaults::arguments_free_all_in(program, budget)?;
        let blocked = free.iter().any(|free| !free);
        super::analysis_storage::release(free, AllocationClass::Retained, budget)?;
        if blocked {
            return Ok(result);
        }
        for (index, cell) in program.cells.iter().enumerate() {
            budget.work(WorkKind::Analysis, 1)?;
            if cell.binding != CellBinding::Local
                || !matches!(program.types[cell.ty.index()], Type::Struct(_))
            {
                continue;
            }
            if seal != Seal::Module
                && program.unit(cell.owner).unwrap().kind == UnitKind::ModuleInitialization
            {
                continue;
            }
            let id = CellId::from_index(index).unwrap();
            let mut initialized = false;
            let mut valid = true;
            for usage in uses.cell(id).unwrap().sites() {
                budget.work(WorkKind::Analysis, 1)?;
                let CellUseSite::Unit { unit, usage } = *usage else {
                    valid = false;
                    break;
                };
                let data = program.unit(unit).unwrap();
                match usage {
                    CellUse::Capture => {}
                    CellUse::Initialize(at) => {
                        initialized = true;
                        valid &= fresh(
                            program,
                            uses,
                            unit,
                            data.operands(data.operations[at.index()].operands).unwrap()[0],
                            0,
                            budget,
                        )?;
                    }
                    CellUse::Read { operation, place } | CellUse::Write { operation, place } => {
                        let op = &data.operations[operation.index()];
                        if place == root(data, place) {
                            if matches!(op.kind, OperationKind::Store(_)) {
                                valid &= fresh(
                                    program,
                                    uses,
                                    unit,
                                    data.operands(op.operands).unwrap()[0],
                                    0,
                                    budget,
                                )?;
                            } else {
                                valid = false;
                            }
                        } else if matches!(op.kind, OperationKind::Load(_)) {
                            // Reading a product-valued leaf creates a snapshot;
                            // every mutable ancestor must then remain persistent.
                            valid &= op.result.is_none_or(|v| {
                                !matches!(
                                    program.types[data.values[v.index()].ty.index()],
                                    Type::Struct(_)
                                        | Type::StructInstance { .. }
                                        | Type::Nullable(_)
                                )
                            });
                        } else if matches!(op.kind, OperationKind::Store(_)) {
                            let value = data.operands(op.operands).unwrap()[0];
                            if matches!(
                                program.types[data.values[value.index()].ty.index()],
                                Type::Struct(_) | Type::StructInstance { .. }
                            ) {
                                valid &= fresh(program, uses, unit, value, 0, budget)?;
                            }
                        }
                    }
                    _ => valid = false,
                }
                if !valid {
                    break;
                }
            }
            if valid && initialized {
                budget.push(AllocationClass::Scratch, &mut result.unique, id)?;
            }
        }
        prove_unique_schemas(program, uses, seal, &mut result.unique_schemas, budget)?;
        Ok(result)
    }
}

fn borrowed_value(
    program: &Program<'_>,
    uses: &UseIndex,
    unit: UnitId,
    region: RegionId,
    value: ValueId,
    depth: usize,
    budget: &mut AllocationBudget<'_>,
) -> Result<bool, AllocationError> {
    budget.work(WorkKind::Analysis, 1)?;
    if depth >= 64 {
        return Ok(false);
    }
    let data = program.unit(unit).unwrap();
    for usage in uses.unit(unit).unwrap().value_uses(value).unwrap() {
        budget.work(WorkKind::Analysis, 1)?;
        let at = match *usage {
            ValueUse::CallCallee { prepare, call } => {
                let invoke = uses.unit(unit).unwrap().call_operation(call).unwrap();
                if data.operations[invoke.index()].region != region {
                    return Ok(false);
                }
                prepare
            }
            ValueUse::Operand { operation, .. } => {
                let op = &data.operations[operation.index()];
                match op.kind {
                    OperationKind::CopyValue => {
                        if !borrowed_value(
                            program,
                            uses,
                            unit,
                            region,
                            op.result.unwrap(),
                            depth + 1,
                            budget,
                        )? {
                            return Ok(false);
                        }
                    }
                    OperationKind::Initialize(cell) => {
                        if !borrowed_cell(
                            program,
                            uses,
                            unit,
                            region,
                            cell,
                            operation,
                            depth + 1,
                            budget,
                        )? {
                            return Ok(false);
                        }
                    }
                    _ => return Ok(false),
                }
                operation
            }
            _ => return Ok(false),
        };
        if data.operations[at.index()].region != region {
            return Ok(false);
        }
    }
    Ok(true)
}

fn borrowed_cell(
    program: &Program<'_>,
    uses: &UseIndex,
    unit: UnitId,
    region: RegionId,
    cell: CellId,
    initialize: OpId,
    depth: usize,
    budget: &mut AllocationBudget<'_>,
) -> Result<bool, AllocationError> {
    if depth >= 64 || program.cells[cell.index()].binding != CellBinding::Local {
        return Ok(false);
    }
    let data = program.unit(unit).unwrap();
    for usage in uses.cell(cell).unwrap().sites() {
        budget.work(WorkKind::Analysis, 1)?;
        let CellUseSite::Unit { unit: owner, usage } = *usage else {
            return Ok(false);
        };
        if owner != unit {
            return Ok(false);
        }
        match usage {
            CellUse::Initialize(at) if at == initialize => {}
            CellUse::Read { operation, place } => {
                let op = &data.operations[operation.index()];
                if op.region != region
                    || !matches!(data.places[place.index()], Place::Cell(id) if id == cell)
                {
                    return Ok(false);
                }
                match op.kind {
                    OperationKind::Load(_) => {
                        if !borrowed_value(
                            program,
                            uses,
                            unit,
                            region,
                            op.result.unwrap(),
                            depth + 1,
                            budget,
                        )? {
                            return Ok(false);
                        }
                    }
                    OperationKind::PrepareCall(call) => {
                        let invoke = uses.unit(unit).unwrap().call_operation(call).unwrap();
                        if data.operations[invoke.index()].region != region {
                            return Ok(false);
                        }
                    }
                    OperationKind::CheckPlace(_) => {}
                    _ => return Ok(false),
                }
            }
            _ => return Ok(false),
        }
    }
    Ok(true)
}
fn root(data: &UnitData, mut place: PlaceId) -> PlaceId {
    while let Place::Field { base, .. } = data.places[place.index()] {
        place = base;
    }
    place
}
fn fresh(
    program: &Program<'_>,
    uses: &UseIndex,
    unit: UnitId,
    value: ValueId,
    depth: usize,
    budget: &mut AllocationBudget<'_>,
) -> Result<bool, AllocationError> {
    budget.work(WorkKind::Analysis, 1)?;
    if depth >= 64 {
        return Ok(false);
    }
    let data = program.unit(unit).unwrap();
    if uses
        .unit(unit)
        .unwrap()
        .value_uses(value)
        .unwrap_or(&[])
        .len()
        != 1
    {
        return Ok(false);
    }
    let op = &data.operations[data.values[value.index()].definition.index()];
    match op.kind {
        OperationKind::CopyValue => fresh(
            program,
            uses,
            unit,
            data.operands(op.operands).unwrap()[0],
            depth + 1,
            budget,
        ),
        OperationKind::Allocate {
            kind: AllocationKind::Struct(_),
            ..
        } => {
            for &input in data.operands(op.operands).unwrap_or(&[]) {
                if matches!(
                    program.types[data.values[input.index()].ty.index()],
                    Type::Struct(_) | Type::StructInstance { .. } | Type::Nullable(_)
                ) && !fresh(program, uses, unit, input, depth + 1, budget)?
                {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        OperationKind::Select { yes, no } => {
            for region in [yes, no] {
                let Some(value) = data.regions[region.index()].result else {
                    return Ok(false);
                };
                if !fresh(program, uses, unit, value, depth + 1, budget)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        _ => Ok(false),
    }
}

/// Prove which closed private value-struct schemas are globally uniquely owned
/// (every instance is born fresh, stored into at most one container/cell slot,
/// never snapshotted, shallow-copied via array spread/slice, or exposed across
/// an export/foreign/dynamic boundary). When every schema on a field path is
/// uniquely owned, aggregate field writes (`arr[i].f = v`) can update the leaf
/// tuple slot in place (`arr[i][slot] = v`) without rebuilding the tuple.
fn prove_unique_schemas(
    program: &Program<'_>,
    uses: &UseIndex,
    seal: Seal,
    out: &mut Vec<usize>,
    budget: &mut AllocationBudget<'_>,
) -> Result<(), AllocationError> {
    use crate::check::Type;
    use crate::primitive::Intrinsic;

    let count = program.structs.len();
    if count == 0 || seal != Seal::Module {
        return Ok(());
    }
    let mut eligible = budget.filled(AllocationClass::Scratch, count, true)?;
    let mut by_nominal = budget.vector(AllocationClass::Scratch, count)?;
    for (index, def) in program.structs.iter().enumerate() {
        budget.work(WorkKind::Analysis, 1)?;
        by_nominal.push((def.identity, index));
        if !def.type_parameters.is_empty() {
            eligible[index] = false;
        }
    }
    by_nominal.sort_unstable_by_key(|(id, _)| *id);

    let schema_of = |id: NominalId| -> Option<usize> {
        by_nominal
            .binary_search_by_key(&id, |(known, _)| *known)
            .ok()
            .map(|pos| by_nominal[pos].1)
    };
    let direct_schema = |ty: &Type<'_>| -> Option<usize> {
        match ty {
            Type::Struct(decl) => schema_of(decl.identity),
            Type::Nullable(inner) => match inner.as_ref() {
                Type::Struct(decl) => schema_of(decl.identity),
                _ => None,
            },
            _ => None,
        }
    };
    fn disqualify_type(
        ty: &Type<'_>,
        by_nominal: &[(NominalId, usize)],
        eligible: &mut [bool],
        depth: usize,
    ) {
        if depth >= 32 {
            for flag in eligible.iter_mut() {
                *flag = false;
            }
            return;
        }
        match ty {
            Type::Struct(decl) => {
                if let Ok(pos) = by_nominal.binary_search_by_key(&decl.identity, |(id, _)| *id) {
                    eligible[by_nominal[pos].1] = false;
                }
            }
            Type::StructInstance { declaration, args } => {
                if let Ok(pos) =
                    by_nominal.binary_search_by_key(&declaration.identity, |(id, _)| *id)
                {
                    eligible[by_nominal[pos].1] = false;
                }
                for arg in args {
                    disqualify_type(arg, by_nominal, eligible, depth + 1);
                }
            }
            Type::Array(inner)
            | Type::Record(inner)
            | Type::Set(inner)
            | Type::Task(inner)
            | Type::Generator(inner) => {
                disqualify_type(inner, by_nominal, eligible, depth + 1);
            }
            Type::Map(k, v) => {
                disqualify_type(k, by_nominal, eligible, depth + 1);
                disqualify_type(v, by_nominal, eligible, depth + 1);
            }
            Type::Nullable(inner) => {
                disqualify_type(inner.as_ref(), by_nominal, eligible, depth + 1);
            }
            Type::Union(items) | Type::Intersection(items) => {
                for item in items {
                    disqualify_type(item, by_nominal, eligible, depth + 1);
                }
            }
            Type::ClassInstance { args, .. } => {
                for arg in args {
                    disqualify_type(arg, by_nominal, eligible, depth + 1);
                }
            }
            Type::Function(sig) => {
                for param in &sig.params {
                    disqualify_type(&param.ty, by_nominal, eligible, depth + 1);
                }
                disqualify_type(&sig.return_type, by_nominal, eligible, depth + 1);
            }
            _ => {}
        }
    }
    fn contains_struct(ty: &Type<'_>, depth: usize) -> bool {
        if depth >= 32 {
            return true;
        }
        match ty {
            Type::Struct(_) | Type::StructInstance { .. } => true,
            Type::Nullable(inner) => contains_struct(inner.as_ref(), depth + 1),
            Type::Array(inner)
            | Type::Record(inner)
            | Type::Set(inner)
            | Type::Task(inner)
            | Type::Generator(inner) => contains_struct(inner, depth + 1),
            Type::Map(k, v) => contains_struct(k, depth + 1) || contains_struct(v, depth + 1),
            Type::Union(items) | Type::Intersection(items) => {
                items.iter().any(|item| contains_struct(item, depth + 1))
            }
            _ => false,
        }
    }

    // Disqualify any struct exposed via exports, foreign bindings, or public classes.
    for export in program.exports.iter() {
        budget.work(WorkKind::Analysis, 1)?;
        match export.target {
            InterfaceTarget::Value(cell) => {
                disqualify_type(
                    &program.types[program.cells[cell.index()].ty.index()],
                    &by_nominal,
                    &mut eligible,
                    0,
                );
            }
            InterfaceTarget::Type(nominal) => {
                if let Some(idx) = schema_of(nominal) {
                    eligible[idx] = false;
                }
            }
        }
    }
    for cell in program.cells.iter() {
        budget.work(WorkKind::Analysis, 1)?;
        if cell.binding == CellBinding::Foreign {
            disqualify_type(
                &program.types[cell.ty.index()],
                &by_nominal,
                &mut eligible,
                0,
            );
        }
    }
    for class in program.classes.iter() {
        budget.work(WorkKind::Analysis, 1)?;
        if class.published || class.reflected || class.external {
            for &(_, field_ty) in &class.fields {
                disqualify_type(
                    &program.types[field_ty.index()],
                    &by_nominal,
                    &mut eligible,
                    0,
                );
            }
        }
    }

    let intrinsic_op = |resolved: crate::primitive::ResolvedIntrinsic| match resolved {
        crate::primitive::ResolvedIntrinsic::Property(op)
        | crate::primitive::ResolvedIntrinsic::Method(op)
        | crate::primitive::ResolvedIntrinsic::Constructor(op) => op,
    };

    // Inspect every operation in every unit for aliasing, shallow container
    // copies, whole-struct escapes, or dynamic crossings.
    for unit in &program.units {
        let uid = unit.id();
        let data = unit.data();
        let unit_uses = uses.unit(uid).unwrap();
        for (op_index, op) in data.operations.iter().enumerate() {
            budget.work(WorkKind::Analysis, 1)?;
            let operands = data.operands(op.operands).unwrap_or(&[]);

            // Any dynamic conversion touching a struct disqualifies it.
            if let Some(res) = op.result {
                if matches!(
                    program.types[data.values[res.index()].ty.index()],
                    Type::Dynamic
                ) {
                    for &arg in operands {
                        disqualify_type(
                            &program.types[data.values[arg.index()].ty.index()],
                            &by_nominal,
                            &mut eligible,
                            0,
                        );
                    }
                }
            }

            // Spreading a container of structs creates shallow element aliases.
            if matches!(
                op.kind,
                OperationKind::Allocate {
                    kind: AllocationKind::SpreadArray(_),
                    ..
                }
            ) {
                for &arg in operands {
                    disqualify_type(
                        &program.types[data.values[arg.index()].ty.index()],
                        &by_nominal,
                        &mut eligible,
                        0,
                    );
                }
            }

            // Disqualify structs inside containers passed to element-copying
            // intrinsics (slice, concat, filter, etc.) or opaque/builtin calls.
            match &op.kind {
                OperationKind::Intrinsic(resolved) => {
                    let safe = matches!(
                        intrinsic_op(*resolved),
                        Intrinsic::ArrayLength | Intrinsic::ArrayPush | Intrinsic::ArrayGet
                    );
                    if !safe {
                        for &arg in operands {
                            disqualify_type(
                                &program.types[data.values[arg.index()].ty.index()],
                                &by_nominal,
                                &mut eligible,
                                0,
                            );
                        }
                    }
                }
                OperationKind::Call(call_id) => {
                    let call = &data.calls[call_id.index()];
                    let opaque_callee = match call.target {
                        CallTarget::Intrinsic {
                            operation,
                            receiver,
                        } => {
                            let safe = matches!(
                                intrinsic_op(operation),
                                Intrinsic::ArrayLength | Intrinsic::ArrayPush | Intrinsic::ArrayGet
                            );
                            if !safe {
                                if let Some(recv) = receiver {
                                    disqualify_type(
                                        &program.types[data.values[recv.index()].ty.index()],
                                        &by_nominal,
                                        &mut eligible,
                                        0,
                                    );
                                }
                            }
                            !safe
                        }
                        CallTarget::Value { callee, .. } => matches!(
                            program.types[data.values[callee.index()].ty.index()],
                            Type::Dynamic
                        ),
                        CallTarget::Builtin(_) | CallTarget::Reference { .. } => true,
                    };
                    for arg in data.arguments(call.arguments).unwrap_or(&[]) {
                        match *arg {
                            CallArgument::Reference(place) => {
                                let root_place = root(data, place);
                                match data.places[root_place.index()] {
                                    Place::Cell(cell) => disqualify_type(
                                        &program.types[program.cells[cell.index()].ty.index()],
                                        &by_nominal,
                                        &mut eligible,
                                        0,
                                    ),
                                    Place::Value(val) => disqualify_type(
                                        &program.types[data.values[val.index()].ty.index()],
                                        &by_nominal,
                                        &mut eligible,
                                        0,
                                    ),
                                    _ => {
                                        for flag in eligible.iter_mut() {
                                            *flag = false;
                                        }
                                    }
                                }
                            }
                            CallArgument::Spread(val) => {
                                disqualify_type(
                                    &program.types[data.values[val.index()].ty.index()],
                                    &by_nominal,
                                    &mut eligible,
                                    0,
                                );
                            }
                            CallArgument::Value(val) if opaque_callee => {
                                disqualify_type(
                                    &program.types[data.values[val.index()].ty.index()],
                                    &by_nominal,
                                    &mut eligible,
                                    0,
                                );
                            }
                            CallArgument::Value(_) => {}
                        }
                    }
                }
                _ => {}
            }

            // Check every operation producing a direct struct (or nullable struct) value.
            let Some(res) = op.result else { continue };
            let Some(schema) = direct_schema(&program.types[data.values[res.index()].ty.index()])
            else {
                continue;
            };
            if !eligible[schema] {
                continue;
            }
            let res_uses = unit_uses.value_uses(res).unwrap_or(&[]);
            match &op.kind {
                OperationKind::Allocate {
                    kind: AllocationKind::Struct(_),
                    ..
                } => {
                    // Must have at most one consumer so two slots never alias one tuple.
                    if res_uses.len() > 1 {
                        eligible[schema] = false;
                    }
                }
                OperationKind::Constant(Constant::Null) => {}
                OperationKind::CopyValue => {
                    if !fresh(program, uses, uid, res, 0, budget)? {
                        eligible[schema] = false;
                    }
                }
                OperationKind::Load(_) => {
                    // Whole-struct loads may ONLY feed non-struct field reads or null checks.
                    let mut ok = true;
                    for usage in res_uses {
                        match *usage {
                            ValueUse::PlaceReceiver { operation, place } => {
                                let user = &data.operations[operation.index()];
                                let is_field_read =
                                    matches!(
                                        user.kind,
                                        OperationKind::Load(_) | OperationKind::CheckPlace(_)
                                    ) && matches!(data.places[place.index()], Place::Field { .. })
                                        && user.result.is_none_or(|v| {
                                            !contains_struct(
                                                &program.types[data.values[v.index()].ty.index()],
                                                0,
                                            )
                                        });
                                if !is_field_read {
                                    ok = false;
                                    break;
                                }
                            }
                            ValueUse::Operand { operation, .. } => {
                                let user = &data.operations[operation.index()];
                                if !matches!(
                                    user.kind,
                                    OperationKind::Binary(
                                        crate::ast::BinaryOp::Eq | crate::ast::BinaryOp::NotEq
                                    ) | OperationKind::Unary {
                                        op: crate::ast::UnaryOp::Not,
                                        ..
                                    }
                                ) {
                                    ok = false;
                                    break;
                                }
                            }
                            _ => {
                                ok = false;
                                break;
                            }
                        }
                    }
                    if !ok {
                        eligible[schema] = false;
                    }
                }
                _ => {
                    let _ = op_index;
                    eligible[schema] = false;
                }
            }
        }
    }

    for (index, &ok) in eligible.iter().enumerate() {
        if ok {
            budget.push(AllocationClass::Scratch, out, index)?;
        }
    }
    Ok(())
}
