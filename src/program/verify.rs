use super::*;
use crate::output_budget::{AllocationBudget, AllocationClass::Scratch, AllocationError};
#[path = "verify_scratch.rs"]
mod scratch;
use crate::check::binary_types::{
    checked_binary_type_with, BinaryTypeError, TypeConstructionAdmission,
};
use crate::check::type_admission::TypeQueryAdmission;
use crate::check::type_relation::{
    is_type_assignable_with as structurally_assignable, type_equal_with, RelationAdmission,
    RelationEvent,
};
use crate::check::type_substitution::substitute_signature_with;

#[cfg(test)]
#[path = "verify_admission_tests.rs"]
mod admission_tests;
use scratch::work;
use std::borrow::Cow;
use std::cmp::Ordering;

#[derive(Debug)]
pub(super) enum VerificationError {
    Invalid(&'static str),
    TypeMismatch {
        unit: UnitId,
        operation: OpId,
        span: crate::span::Span,
    },
    Allocation(AllocationError),
}
impl From<&'static str> for VerificationError {
    fn from(reason: &'static str) -> Self {
        Self::Invalid(reason)
    }
}
impl From<AllocationError> for VerificationError {
    fn from(error: AllocationError) -> Self {
        Self::Allocation(error)
    }
}
impl VerificationError {
    // Only standalone inspection renders operation payloads. Fixed edits carry
    // bounded IDs/span and preserve admission failures as their own variant.
    pub(super) fn into_string(self, program: &Program<'_>) -> String {
        match self {
            Self::Invalid(reason) => reason.to_owned(),
            Self::TypeMismatch {
                unit, operation, ..
            } => {
                let data = program.unit(unit).expect("verified unit identity");
                let operation = &data.operations[operation.index()];
                if std::env::var_os("LILSCRIPT_DEBUG_VERIFY").is_some() {
                    let operands = data.operands(operation.operands).unwrap_or(&[]);
                    eprintln!(
                        "type mismatch in module {} unit {:?} ({:?}) at {:?}: result {:?}, operands {:?}",
                        data.module.index(),
                        data.function_name
                            .map(|name| &program.strings[name.index()]),
                        data.callable_type.map(|ty| &program.types[ty.index()]),
                        operation.span,
                        operation
                            .result
                            .map(|value| &program.types[data.values[value.index()].ty.index()]),
                        operands
                            .iter()
                            .map(|value| &program.types[data.values[value.index()].ty.index()])
                            .collect::<Vec<_>>(),
                    );
                }
                format!("semantic operation type mismatch: {:?}", operation.kind)
            }
            Self::Allocation(error) => error.to_string(),
        }
    }
}

fn type_matches(
    left: Option<&Type<'_>>,
    right: Option<&Type<'_>>,
    query: &mut TypeQueryAdmission<'_, '_>,
) -> Result<bool, VerificationError> {
    match (left, right) {
        (Some(left), Some(right)) => Ok(type_equal_with(left, right, query)?),
        (None, None) => Ok(true),
        _ => Ok(false),
    }
}

fn validate_signature(
    signature: &crate::check::FunctionSignature<'_>,
    query: &mut TypeQueryAdmission<'_, '_>,
) -> Result<(), VerificationError> {
    query.admit(RelationEvent::SignatureValidation(signature))?;
    signature
        .validate_parameters()
        .map_err(VerificationError::Invalid)
}

/// One borrowed type/root summary per canonical place; later operation checks
/// need no recursive projection walk or repeated nominal table search.
struct VerifiedPlace<'program, 'src> {
    ty: Option<Cow<'program, Type<'src>>>,
    root: PlaceId,
    writable: bool,
}

fn verify_places<'program, 'src>(
    program: &'program Program<'src>,
    unit: &'program UnitData,
    budget: &mut AllocationBudget<'_>,
) -> Result<Vec<VerifiedPlace<'program, 'src>>, VerificationError> {
    let value_type = |value: ValueId| {
        unit.values
            .get(value.index())
            .and_then(|value| program.types.get(value.ty.index()))
            .ok_or("place has a dangling value or value type")
    };
    let mut places: Vec<VerifiedPlace<'program, 'src>> =
        budget.vector(Scratch, unit.places.len())?;
    work(budget, unit.places.len())?;
    for (index, place) in unit.places.iter().enumerate() {
        let own = PlaceId::from_index(index).ok_or("place table exceeds capacity")?;
        let (ty, root, writable) = match *place {
            Place::Cell(cell) => {
                let cell = program
                    .cells
                    .get(cell.index())
                    .ok_or("dangling place cell")?;
                (
                    Some(&program.types[cell.ty.index()]),
                    own,
                    cell.binding != CellBinding::Foreign,
                )
            }
            Place::Value(value) => (Some(value_type(value)?), own, false),
            Place::Field { base, field } => {
                if base.index() >= index {
                    return Err("field projection base must precede its place".into());
                }
                let parent = &places[base.index()];
                let field = program.field(field).ok_or("unknown semantic field")?;
                let owner = parent
                    .ty
                    .as_deref()
                    .ok_or("field projection base has no type")?;
                let ty = super::schema::field_type(
                    program,
                    owner,
                    field,
                    &mut TypeQueryAdmission::new(budget),
                )?
                .ok_or("field projection has an incompatible nominal owner or type arguments")?;
                let root = parent.root;
                let writable = parent.writable;
                places.push(VerifiedPlace {
                    ty: Some(ty),
                    root,
                    writable,
                });
                continue;
            }
            Place::Member { receiver, key } => {
                if key.index() >= program.strings.len() {
                    return Err("invalid member key".into());
                }
                let ty = match value_type(receiver)? {
                    Type::Array(element) | Type::Record(element) => Some(element.as_ref()),
                    dynamic @ Type::Dynamic => Some(dynamic),
                    _ => None,
                };
                (ty, own, true)
            }
            Place::ClassField { receiver, field } => {
                if matches!(value_type(receiver)?, Type::Intersection(_)) {
                    let ty = super::schema::class_field_type(
                        program,
                        value_type(receiver)?,
                        field,
                        &mut TypeQueryAdmission::new(budget),
                    )?
                    .ok_or("shape intersection field has an incompatible owner")?;
                    let writable = !program.class(field.nominal).is_some_and(|class| {
                        class
                            .discriminant
                            .is_some_and(|(slot, _)| slot == field.slot)
                    });
                    places.push(VerifiedPlace {
                        ty: Some(ty),
                        root: own,
                        writable,
                    });
                    continue;
                }
                let (Type::Class(declaration) | Type::ClassInstance { declaration, .. }) =
                    value_type(receiver)?
                else {
                    return Err("class field of a non-class receiver".into());
                };
                let class = program
                    .class(declaration.identity)
                    .ok_or("class field of an undeclared class")?;
                // The field belongs to the receiver's class or one of its
                // bases, and its slot names the same field in both layouts.
                let mut current = Some(declaration.identity);
                while current.is_some_and(|class| class != field.nominal) {
                    TypeQueryAdmission::new(budget).work(1)?;
                    current = current
                        .and_then(|class| program.class(class))
                        .and_then(|class| class.base);
                }
                if current.is_none() {
                    return Err("class field outside its receiver's class chain".into());
                }
                let declared = program
                    .class_field(field)
                    .ok_or("class field slot outside its class")?;
                let &(key, declared_ty) = class
                    .fields
                    .get(field.slot as usize)
                    .ok_or("class field slot outside the receiver's class")?;
                if key != declared.0 {
                    return Err("class field slot disagrees with its declaring class".into());
                }
                // An internal, non-generic class declares its field's type.
                let ty = match value_type(receiver)? {
                    Type::Class(_) if !class.external => Some(&program.types[declared_ty.index()]),
                    _ => None,
                };
                (
                    ty,
                    own,
                    !class
                        .discriminant
                        .is_some_and(|(slot, _)| slot == field.slot),
                )
            }
            Place::Index { receiver, key } => {
                value_type(key)?;
                let ty = match value_type(receiver)? {
                    Type::Array(element) | Type::Record(element) => Some(element.as_ref()),
                    dynamic @ Type::Dynamic => Some(dynamic),
                    _ => None,
                };
                (ty, own, true)
            }
        };
        places.push(VerifiedPlace {
            ty: ty.map(Cow::Borrowed),
            root,
            writable,
        });
    }
    Ok(places)
}

pub(super) fn verify(program: &Program<'_>) -> Result<(), String> {
    verify_selected(program, None, &mut AllocationBudget::new(None))
        .map(|_| ())
        .map_err(|error| error.into_string(program))
}

pub(super) fn verify_admitted(
    program: &Program<'_>,
    budget: &mut AllocationBudget<'_>,
) -> Result<VerificationReceipt, VerificationError> {
    verify_selected(program, None, budget)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct VerificationReceipt {
    pub units: usize,
    pub operations: usize,
}

/// Publication derives this set from actual changed revisions. Unselected
/// bodies and the exact unchanged type-table owner must already be certified;
/// this path reuses that table validation for unit-only replacements.
pub(super) fn verify_replacements(
    program: &Program<'_>,
    changed: &[UnitId],
) -> Result<VerificationReceipt, String> {
    verify_selected(program, Some(changed), &mut AllocationBudget::new(None))
        .map_err(|error| error.into_string(program))
}

fn verify_selected(
    program: &Program<'_>,
    selected: Option<&[UnitId]>,
    budget: &mut AllocationBudget<'_>,
) -> Result<VerificationReceipt, VerificationError> {
    let mut scope = budget.scope();
    let named_functions = verify_tables(program, &mut scope)?;
    let receipt = match selected {
        Some(units) => verify_units(
            program,
            units.iter().copied(),
            Some(&named_functions),
            &mut scope,
        ),
        None => verify_units(
            program,
            program.units.iter().map(FrozenUnit::id),
            Some(&named_functions),
            &mut scope,
        ),
    }?;
    verify_default_transport(program, &mut scope)?;
    Ok(receipt)
}

fn verify_default_transport(
    program: &Program<'_>,
    budget: &mut AllocationBudget<'_>,
) -> Result<(), VerificationError> {
    if program.units.iter().any(|unit| {
        unit.data().native_default_length.is_some()
            || unit.data().calls.iter().any(|call| call.omit_trailing != 0)
    }) {
        work(
            budget,
            program
                .units
                .iter()
                .map(|unit| {
                    unit.data().operations.len()
                        + unit.data().calls.len()
                        + unit.data().parameters.len()
                })
                .sum(),
        )?;
        let mut phase = budget.scope();
        let graph = super::call_graph::CallGraph::build_in(
            program,
            super::call_graph::Seal::Module,
            &mut phase,
        )?;
        let proof = super::defaults::plan_in(program, &graph, &mut phase)?;
        if proof.calls.iter().any(|&(unit, call, _)| {
            program.unit(unit).unwrap().calls[call.index()].omit_trailing != 0
        }) || proof
            .lengths
            .iter()
            .any(|&(unit, _)| program.unit(unit).unwrap().native_default_length.is_some())
        {
            return Err(
                "default transport disagrees with retained entry guards or activation observations"
                    .into(),
            );
        }
    }
    Ok(())
}

fn verify_tables(
    program: &Program<'_>,
    budget: &mut AllocationBudget<'_>,
) -> Result<Vec<usize>, VerificationError> {
    let fail = |message: &'static str| Err(VerificationError::Invalid(message));
    verify_type_contracts(program, budget)?;
    verify_modules(program, budget)?;
    let mut named_functions = budget.filled(Scratch, program.units.len(), 0usize)?;
    let mut scope = budget.scope();
    let budget = &mut scope;
    // Nominal tables are keyed by identity, in identity order. Spellings are
    // display data: two modules may each declare an enum or class of one name.
    let mut previous_enum = None;
    work(budget, program.enums.len())?;
    for definition in program.enums.iter() {
        if !definition.identity.is_enum()
            || previous_enum
                .replace(definition.identity)
                .is_some_and(|previous| previous >= definition.identity)
        {
            return fail("enum definitions are not in identity order");
        }
        let mut variants = budget.scope();
        let mut names = variants.vector(Scratch, definition.variants.len())?;
        let mut values = variants.vector(Scratch, definition.variants.len())?;
        let mut name_work = 1;
        let mut value_work = 1;
        let mut flag_mask = 0u32;
        if definition.variants.is_empty() {
            return fail("empty enum domain");
        }
        work(&mut variants, definition.variants.len())?;
        for (ordinal, variant) in definition.variants.iter().enumerate() {
            match (definition.abi, variant.value) {
                (crate::ast::EnumAbi::Ordinal, Constant::Integer(value))
                    if value as usize == ordinal => {}
                (crate::ast::EnumAbi::Int, Constant::Integer(_)) => {}
                (crate::ast::EnumAbi::Flags, Constant::Integer(value))
                    if (value as u32).is_power_of_two() =>
                {
                    flag_mask |= value as u32;
                }
                (crate::ast::EnumAbi::String, Constant::String(value)) => {
                    let Some(text) = program.strings.get(value.index()) else {
                        return fail("enum ABI string is out of bounds");
                    };
                    value_work = value_work.max(text.storage_bytes().saturating_add(1));
                }
                _ => return fail("enum literal disagrees with its ABI"),
            }
            names.push(variant.name.as_str());
            values.push(variant.value);
            name_work = name_work.max(variant.name.len().saturating_add(1));
        }
        if !scratch::unique(&mut names, &mut variants, name_work, Ord::cmp)?
            || !scratch::unique(&mut values, &mut variants, value_work, |a, b| {
                match (a, b) {
                    (Constant::Integer(a), Constant::Integer(b)) => a.cmp(b),
                    (Constant::String(a), Constant::String(b)) => program.strings[a.index()]
                        .code_units()
                        .cmp(program.strings[b.index()].code_units()),
                    _ => unreachable!("enum ABI values were checked"),
                }
            })?
        {
            return fail("duplicate enum variant");
        }
        if definition.flag_mask != flag_mask {
            return fail("enum flag mask disagrees with its declarations");
        }
    }
    let mut previous_class = None;
    work(budget, program.classes.len())?;
    for definition in program.classes.iter() {
        if definition.shape {
            if definition.accessors.len() != definition.fields.len()
                || definition.external
                || definition.observed
                || definition.published
                || definition.value.is_some()
                || definition.constructor.is_some()
                || definition.base.is_some()
                || !definition.base_arguments.is_empty()
                || !definition.prototype.is_empty()
            {
                return fail("shape metadata disagrees with its plain storage contract");
            }
            if let Some((slot, tag)) = definition.discriminant {
                let Some(&(_, ty)) = definition.fields.get(slot as usize) else {
                    return fail("shape discriminant is outside its schema");
                };
                if definition.accessors[slot as usize]
                    || !matches!(
                        (tag, program.types.get(ty.index())),
                        (Constant::Integer(_), Some(Type::Int))
                            | (Constant::String(_), Some(Type::String))
                            | (Constant::Boolean(_), Some(Type::Bool))
                    )
                    || matches!(tag, Constant::String(id) if id.index() >= program.strings.len())
                {
                    return fail(
                        "shape discriminant is not a literal data field of its declared type",
                    );
                }
            }
        } else if !definition.accessors.is_empty() {
            return fail("ordinary class carries shape accessor metadata");
        } else if definition.discriminant.is_some() {
            return fail("ordinary class carries a shape discriminant");
        }
        if !definition.identity.is_class()
            || previous_class
                .replace(definition.identity)
                .is_some_and(|previous| previous >= definition.identity)
            || definition.module.index() >= program.modules.len()
        {
            return fail("class definitions are not in identity order");
        }
        if let Some(base) = definition.base {
            let Some(base) = program.class(base) else {
                return fail("class extends an undeclared class");
            };
            // A base's fields lead the derived class's flattened layout.
            if base.shape
                || base.fields.len() > definition.fields.len()
                || base
                    .fields
                    .iter()
                    .zip(&definition.fields)
                    .any(|((base, _), (own, _))| base != own)
                || (definition.external && !base.external)
            {
                return fail("class layout disagrees with its base");
            }
        }
        work(budget, definition.fields.len())?;
        for &(key, ty) in &definition.fields {
            if key.index() >= program.strings.len() || ty.index() >= program.types.len() {
                return fail("invalid class field");
            }
        }
    }
    work(budget, program.cells.len())?;
    let checked_cells = program
        .cells
        .iter()
        .position(|cell| cell.synthetic)
        .unwrap_or(program.cells.len());
    for (index, cell) in program.cells.iter().enumerate() {
        let Some(owner) = program.unit(cell.owner) else {
            return fail("cell has a dangling unit owner");
        };
        let identity = if index < checked_cells {
            !cell.synthetic
                && cell
                    .source_symbol
                    .is_some_and(|symbol| symbol.0 as usize == index)
        } else {
            // Cloned callable bodies retain every parameter's checked source
            // identity. The owning signature and exact ordinal are validated
            // below; generated local storage may have no source identity.
            cell.synthetic
                && match cell.source_symbol {
                    Some(symbol) => (symbol.0 as usize) < checked_cells,
                    None => cell.binding == CellBinding::Local,
                }
                && matches!(
                    cell.binding,
                    CellBinding::Local | CellBinding::Function(_) | CellBinding::Parameter(_)
                )
        };
        if !identity
            || cell.ty.index() >= program.types.len()
            || cell.region.index() >= owner.regions.len()
        {
            return fail("invalid cell identity, type or region");
        }
        if let CellBinding::Parameter(position) = cell.binding {
            if owner.parameters.get(position as usize).map(|id| id.index()) != Some(index)
                || program
                    .parameter(CellId::from_index(index).unwrap())
                    .is_none()
            {
                return fail("parameter binding has an invalid owning ordinal");
            }
        }
        if let CellBinding::Function(function) = cell.binding {
            named_functions[cell.owner.index()] += 1;
            let Some(function) = program.unit(function) else {
                return fail("dangling function binding");
            };
            work(
                budget,
                cell.name
                    .len()
                    .checked_add(1)
                    .ok_or(AllocationError::Capacity)?,
            )?;
            if function.kind != UnitKind::Function
                || function.module != owner.module
                || !function
                    .function_name
                    .and_then(|id| program.strings.get(id.index()))
                    .is_some_and(|name| name.as_unicode() == Some(cell.name.as_str()))
            {
                return fail("function declaration lost its creation name or kind");
            }
            let mut query_scope = budget.scope();
            if !type_matches(
                function
                    .callable_type
                    .and_then(|id| program.types.get(id.index())),
                program.types.get(cell.ty.index()),
                &mut TypeQueryAdmission::new(&mut query_scope),
            )? {
                return fail("function declaration disagrees with its owned signature");
            }
        }
    }
    let mut previous_member = None;
    work(budget, program.fields.len())?;
    for field in program.fields.iter() {
        if previous_member
            .replace(field.identity.index())
            .is_some_and(|previous| previous >= field.identity.index())
        {
            return fail("nominal fields are not in canonical member order");
        }
        if field.ty.index() >= program.types.len() {
            return fail("invalid field identity or type");
        }
    }
    let mut nominal_names = budget.vector(Scratch, program.structs.len())?;
    let mut nominal_name_work = 2;
    let mut owned_fields = budget.filled(Scratch, program.fields.len(), false)?;
    work(budget, program.structs.len())?;
    for (definition_index, definition) in program.structs.iter().enumerate() {
        let Some(members) = program.fields.get(definition.fields.clone()) else {
            return fail("invalid nominal field range");
        };
        if !definition.identity.is_struct()
            || definition.identity.index() != definition_index
            || definition.module.index() >= program.modules.len()
            || definition.span.start > definition.span.end
        {
            return fail("invalid nominal definition identity");
        }
        nominal_names.push((definition.module, definition.name.as_str()));
        nominal_name_work = nominal_name_work.max(definition.name.len().saturating_add(2));
        {
            let mut parameters = budget.scope();
            let mut names = parameters.vector(Scratch, definition.type_parameters.len())?;
            let mut name_work = 1;
            work(&mut parameters, definition.type_parameters.len())?;
            for name in &definition.type_parameters {
                names.push(*name);
            }
            if !scratch::unique(&mut names, &mut parameters, name_work, Ord::cmp)? {
                return fail("invalid nominal definition identity");
            }
        }
        work(budget, members.len())?;
        for (index, field) in members.iter().enumerate() {
            if std::mem::replace(&mut owned_fields[definition.fields.start + index], true)
                || field.owner != definition.identity
                || field.index != index
            {
                return fail("nominal field has an incorrect or duplicate owner");
            }
        }
    }
    if !scratch::unique(&mut nominal_names, budget, nominal_name_work, Ord::cmp)? {
        return fail("invalid nominal definition identity");
    }
    work(budget, owned_fields.len())?;
    if owned_fields.iter().any(|owned| !owned) {
        return fail("field has no nominal definition");
    }
    Ok(named_functions)
}

/// Only the transaction-owned footprint can reuse unchanged table validation.
pub(super) fn verify_fixed_replacements(
    edits: &super::publication::FixedUnitEdits<'_, '_>,
    budget: &mut AllocationBudget<'_>,
) -> Result<VerificationReceipt, VerificationError> {
    let receipt = verify_units(
        edits.program(),
        edits.changes().iter().map(|change| change.unit),
        None,
        budget,
    )?;
    verify_default_transport(edits.program(), budget)?;
    Ok(receipt)
}

fn verify_units(
    program: &Program<'_>,
    selected: impl IntoIterator<Item = UnitId>,
    named_functions: Option<&[usize]>,
    budget: &mut AllocationBudget<'_>,
) -> Result<VerificationReceipt, VerificationError> {
    let fail = |message: &'static str| Err(VerificationError::Invalid(message));
    let mut receipt = VerificationReceipt::default();
    for id in selected {
        let mut unit_scope = budget.scope();
        let budget = &mut unit_scope;
        work(budget, 1)?;
        let index = id.index();
        let frozen = program
            .units
            .get(index)
            .ok_or("replacement names a missing unit")?;
        if frozen.id().index() != index {
            return fail("unit identity does not match program owner");
        }
        let unit = frozen.data();
        let places = verify_places(program, unit, budget).inspect_err(|error| {
            if std::env::var_os("LILSCRIPT_DEBUG_VERIFY").is_some() {
                eprintln!(
                    "place verification failed in module {} unit {:?}: {error:?}",
                    unit.module.index(),
                    unit.function_name
                        .map(|name| &program.strings[name.index()]),
                );
            }
        })?;
        receipt.units += 1;
        receipt.operations += unit.operations.len();
        match (unit.kind, unit.function_name) {
            (UnitKind::ModuleInitialization, None) => {}
            (UnitKind::Function | UnitKind::Closure, Some(name))
                if name.index() < program.strings.len() => {}
            _ => return fail("invalid callable creation name"),
        }
        if unit
            .declared_length
            .is_some_and(|length| length as usize >= unit.parameters.len())
        {
            return fail("invalid declared function length");
        }
        if unit.native_default_length.is_some_and(|length| {
            unit.kind == UnitKind::ModuleInitialization || length as usize >= unit.parameters.len()
        }) {
            return fail("invalid private native-default length");
        }
        // Fixed edits cannot alter callable/header/parameter metadata. Its
        // previous full verification already established this equality. Calls,
        // Returns and Closure results still query the declared types below.
        if named_functions.is_some() {
            if let Some(signature) = callable_signature(program, unit)? {
                let mut scope = budget.scope();
                let mut query = TypeQueryAdmission::new(&mut scope);
                validate_signature(signature, &mut query)?;
                if signature.params.len() != unit.parameters.len() {
                    return fail("callable parameters disagree with its owned signature");
                }
                for (parameter, cell) in signature.params.iter().zip(&unit.parameters) {
                    query.admit(RelationEvent::ParameterPair)?;
                    let actual = program
                        .cells
                        .get(cell.index())
                        .and_then(|cell| program.types.get(cell.ty.index()));
                    if !type_matches(actual, Some(&parameter.ty), &mut query)? {
                        return fail("callable parameters disagree with its owned signature");
                    }
                }
            }
        }
        if unit.entry.index() >= unit.regions.len()
            || unit.regions[unit.entry.index()].parent.is_some()
        {
            return fail("invalid unit entry region");
        }
        if let Some(region) = unit.parameter_region {
            if unit.suspension != Suspension::Generator
                || unit
                    .regions
                    .get(region.index())
                    .is_none_or(|r| r.parent != Some(unit.entry))
            {
                return fail("invalid generator parameter region");
            }
        }
        let prefix_uses = verify_instantiation_prefix(
            program,
            frozen.id(),
            named_functions.map_or(unit.instantiation_prefix as usize / 2, |counts| {
                counts[index]
            }),
            budget,
        )?;
        let prefix_use = |value: ValueId, operation: OpId| -> Result<(), VerificationError> {
            if prefix_uses
                .get(value.index())
                .copied()
                .flatten()
                .is_some_and(|owner| owner != operation)
            {
                Err("instantiated callable value escapes its initialization pair".into())
            } else {
                Ok(())
            }
        };
        work(budget, unit.parameters.len())?;
        for (position, parameter) in unit.parameters.iter().enumerate() {
            if !program.cells.get(parameter.index()).is_some_and(|cell| {
                cell.owner == frozen.id()
                    && cell.region == unit.entry
                    && cell.binding == CellBinding::Parameter(position as u32)
            }) {
                return fail("invalid parameter cell");
            }
        }
        let mut captures = budget.copy_slice(Scratch, &unit.captures)?;
        let unique_captures = scratch::unique(&mut captures, budget, 1, Ord::cmp)?;
        work(
            budget,
            captures
                .len()
                .checked_mul(2)
                .ok_or(AllocationError::Capacity)?,
        )?;
        if captures
            .iter()
            .any(|&cell| program.is_reference_parameter(cell))
            || !unique_captures
            || captures.iter().any(|id| {
                !program
                    .cells
                    .get(id.index())
                    .is_some_and(|cell| cell.owner != frozen.id())
            })
        {
            return fail("invalid or duplicate capture cell");
        }
        let capture_lookup = (usize::BITS - captures.len().leading_zeros()) as usize + 1;
        let mut region_seen = budget.filled(Scratch, unit.regions.len(), false)?;
        let mut op_seen = budget.filled(Scratch, unit.operations.len(), false)?;
        let mut defined = budget.filled(Scratch, unit.values.len(), false)?;
        let mut available = budget.filled(Scratch, unit.values.len(), false)?;
        let mut active_regions = budget.filled(Scratch, unit.regions.len(), false)?;
        let mut introduced = Vec::new();
        // Rewind availability on leaving a region. Branch-local definitions
        // never leak into siblings; parent definitions remain accessible.
        enum Task {
            Enter(RegionId, bool),
            Op(OpId, RegionId, bool),
            Publish(ValueId),
            Leave(RegionId, usize),
        }
        let mut tasks = Vec::new();
        budget.push(Scratch, &mut tasks, Task::Enter(unit.entry, false))?;
        let mut allocations = Vec::new();
        let mut prepared = budget.filled(Scratch, unit.calls.len(), None)?;
        let mut consumed = budget.filled(Scratch, unit.calls.len(), false)?;
        let mut pending_calls = Vec::new();
        let mut arguments_owned = budget.filled(Scratch, unit.call_arguments.len(), false)?;
        let mut instances_owned = budget.filled(Scratch, unit.call_instantiations.len(), false)?;
        let mut has_references = false;
        work(budget, unit.calls.len())?;
        for site in &unit.calls {
            if let Some(id) = site.contract.instantiation {
                let owner = instances_owned
                    .get_mut(id.index())
                    .ok_or("dangling call instantiation")?;
                if *owner {
                    return fail("call instantiation has multiple owners");
                }
                *owner = true;
            }
            let arguments = unit
                .arguments(site.arguments)
                .ok_or("invalid call argument range")?;
            work(budget, arguments.len())?;
            for (offset, argument) in arguments.iter().enumerate() {
                has_references |= matches!(argument, CallArgument::Reference(_));
                let owned = &mut arguments_owned[site.arguments.start as usize + offset];
                if *owned {
                    return fail("call argument ranges overlap");
                }
                *owned = true;
            }
        }
        work(budget, arguments_owned.len())?;
        if arguments_owned.iter().any(|owned| !owned) {
            return fail("unowned call argument");
        }
        work(budget, instances_owned.len())?;
        if instances_owned.iter().any(|owned| !owned) {
            return fail("unowned call instantiation");
        }
        let mut references_prepared = if has_references {
            budget.filled(Scratch, unit.call_arguments.len(), false)?
        } else {
            Vec::new()
        };
        let mut last_reference: Vec<Option<u32>> = if has_references {
            budget.filled(Scratch, unit.calls.len(), None)?
        } else {
            Vec::new()
        };
        while let Some(task) = tasks.pop() {
            work(budget, 1)?;
            match task {
                Task::Enter(region, in_loop) => {
                    let Some(body) = unit.regions.get(region.index()) else {
                        return fail("dangling child region");
                    };
                    if region_seen[region.index()] {
                        return fail("region has multiple owners or a cycle");
                    }
                    region_seen[region.index()] = true;
                    active_regions[region.index()] = true;
                    budget.push(Scratch, &mut tasks, Task::Leave(region, introduced.len()))?;
                    work(budget, body.operations.len())?;
                    for op in body.operations.iter().rev() {
                        budget.push(Scratch, &mut tasks, Task::Op(*op, region, in_loop))?;
                    }
                }
                Task::Leave(region, checkpoint) => {
                    if pending_calls
                        .last()
                        .is_some_and(|(_, owner)| *owner == region)
                    {
                        return fail("prepared call escapes its owning region");
                    }
                    if let Some(result) = unit.regions[region.index()].result {
                        if prefix_uses.get(result.index()).copied().flatten().is_some() {
                            return fail(
                                "instantiated callable value escapes through a region result",
                            );
                        }
                        if !available.get(result.index()).copied().unwrap_or(false) {
                            return fail("region yields an unavailable value");
                        }
                    }
                    work(budget, introduced.len() - checkpoint)?;
                    for value in introduced.drain(checkpoint..) {
                        available[value] = false;
                    }
                    active_regions[region.index()] = false;
                }
                Task::Publish(value) => {
                    available[value.index()] = true;
                    budget.push(Scratch, &mut introduced, value.index())?;
                }
                Task::Op(id, region, in_loop) => {
                    // Fixed edits change kinds, operands and places only.
                    // Their source origins and module ranges retain the prior
                    // full verification, without another global-range lookup.
                    let origin_work = if named_functions.is_some() {
                        (usize::BITS - program.modules.len().leading_zeros()) as usize
                    } else {
                        0
                    };
                    work(budget, 8 + 3 * capture_lookup + origin_work)?;
                    let Some(op) = unit.operations.get(id.index()) else {
                        return fail("dangling operation");
                    };
                    if op_seen[id.index()] || op.region != region {
                        return fail("operation has incorrect or multiple owners");
                    }
                    op_seen[id.index()] = true;
                    if named_functions.is_some()
                        && op
                            .origin
                            .is_some_and(|origin| program.source_origin(origin).is_none())
                    {
                        return fail("operation origin is outside its source module");
                    }
                    let Some(operands) = unit.operands(op.operands) else {
                        return fail("invalid operand range");
                    };
                    work(
                        budget,
                        operands
                            .len()
                            .checked_mul(2)
                            .ok_or(AllocationError::Capacity)?,
                    )?;
                    if operands
                        .iter()
                        .any(|value| !available.get(value.index()).copied().unwrap_or(false))
                    {
                        return fail("operation reads an unavailable value");
                    }
                    for &value in operands {
                        prefix_use(value, id)?;
                    }
                    if let Some(value) = op.result {
                        let Some(result) = unit.values.get(value.index()) else {
                            return fail("dangling result");
                        };
                        if defined[value.index()]
                            || result.definition != id
                            || result.ty.index() >= program.types.len()
                        {
                            return fail("invalid result definition or type");
                        }
                        defined[value.index()] = true;
                        budget.push(Scratch, &mut tasks, Task::Publish(value))?;
                    }
                    let access_cell = |cell: CellId| -> Result<(), VerificationError> {
                        let cell_info = program.cells.get(cell.index()).ok_or("dangling cell")?;
                        if cell_info.owner == frozen.id() {
                            if !active_regions[cell_info.region.index()] {
                                return Err("cell used outside its lexical region".into());
                            }
                        } else if captures.binary_search(&cell).is_err() {
                            return Err("foreign cell missing from capture signature".into());
                        }
                        Ok(())
                    };
                    let access_place = |place_id: PlaceId| -> Result<(), VerificationError> {
                        let place = places
                            .get(place_id.index())
                            .ok_or("dangling evaluated place")?;
                        let check_value = |value: ValueId| -> Result<(), VerificationError> {
                            prefix_use(value, id)?;
                            if available.get(value.index()).copied().unwrap_or(false) {
                                Ok(())
                            } else {
                                Err("place reads an unavailable captured value".into())
                            }
                        };
                        match unit.places[place.root.index()] {
                            Place::Cell(cell) => access_cell(cell),
                            Place::Value(value) => check_value(value),
                            Place::Field { .. } => {
                                unreachable!("verified root is not a projection")
                            }
                            Place::Member { receiver, key } => {
                                check_value(receiver)?;
                                if key.index() >= program.strings.len() {
                                    return Err("invalid member key".into());
                                }
                                Ok(())
                            }
                            Place::ClassField { receiver, .. } => check_value(receiver),
                            Place::Index { receiver, key } => {
                                check_value(receiver)?;
                                check_value(key)
                            }
                        }
                    };
                    let (arity, result) = match &op.kind {
                        OperationKind::Constant(value) => {
                            if let Constant::String(id) = value {
                                if id.index() >= program.strings.len() {
                                    return fail("invalid string value");
                                }
                            }
                            (Some(0), true)
                        }
                        // `let x;` (R3): a local of this unit, with no value.
                        OperationKind::Declare(cell) => {
                            access_cell(*cell)?;
                            if program.cells[cell.index()].owner != frozen.id()
                                || program.cells[cell.index()].binding != CellBinding::Local
                            {
                                return fail("a declaration does not own its local");
                            }
                            (Some(0), false)
                        }
                        OperationKind::Initialize(cell) => {
                            access_cell(*cell)?;
                            if program.cells[cell.index()].owner != frozen.id()
                                || matches!(
                                    program.cells[cell.index()].binding,
                                    CellBinding::Parameter(_)
                                )
                            {
                                return fail("initialization does not own its cell");
                            }
                            if matches!(
                                program.cells[cell.index()].binding,
                                CellBinding::Function(_)
                            ) && operands
                                .first()
                                .and_then(|value| prefix_uses.get(value.index()))
                                .copied()
                                .flatten()
                                != Some(id)
                            {
                                return fail(
                                    "named function initialization is outside its prefix pair",
                                );
                            }
                            (Some(1), false)
                        }
                        OperationKind::Load(place) => {
                            access_place(*place)?;
                            (Some(0), true)
                        }
                        OperationKind::CheckPlace(place) => {
                            access_place(*place)?;
                            let checked = &places[place.index()];
                            let checkable = matches!(
                                unit.places[place.index()],
                                Place::Field { .. }
                            ) || matches!(unit.places[place.index()], Place::Cell(cell) if program.is_reference_parameter(cell));
                            if !checkable
                                || !matches!(
                                    unit.places[checked.root.index()],
                                    Place::Cell(_)
                                        | Place::Member { .. }
                                        | Place::ClassField { .. }
                                        | Place::Index { .. }
                                )
                                || !checked.writable
                            {
                                return fail(
                                    "place check requires a writable stored field or reference formal",
                                );
                            }
                            (Some(0), false)
                        }
                        OperationKind::Store(place) => {
                            access_place(*place)?;
                            if !places[place.index()].writable {
                                return fail("store target is a read-only evaluated place");
                            }
                            (Some(1), false)
                        }
                        OperationKind::CopyValue | OperationKind::Unary { .. } => (Some(1), true),
                        OperationKind::IsUndefined { .. } => (Some(1), true),
                        OperationKind::TypeTest(target) => {
                            if target.index() >= program.types.len() {
                                return fail("type test has a dangling target");
                            }
                            // An internal class's test reads its constructor.
                            let internal = match &program.types[target.index()] {
                                crate::check::Type::Class(declaration) => program
                                    .class(declaration.identity)
                                    .is_some_and(|class| !class.external && !class.shape),
                                _ => false,
                            };
                            (Some(if internal { 2 } else { 1 }), true)
                        }
                        OperationKind::ClosedClassTest(class) => {
                            if !program.class(*class).is_some_and(|class| {
                                class.observed && !class.external && !class.shape
                            }) {
                                return fail("closed dispatch requires an internal class identity");
                            }
                            (Some(1), true)
                        }
                        OperationKind::Template => {
                            if operands.is_empty() {
                                return fail("template without operands");
                            }
                            (None, true)
                        }
                        OperationKind::IntBinary(_) | OperationKind::Binary(_) => (Some(2), true),
                        OperationKind::Enum { operation, .. } => (
                            Some(if *operation == crate::primitive::EnumOperation::Has {
                                2
                            } else {
                                1
                            }),
                            true,
                        ),
                        OperationKind::Intrinsic(_) => (None, true),
                        OperationKind::PrepareCall(call) => {
                            let Some(target) = unit.calls.get(call.index()) else {
                                return fail("dangling call preparation");
                            };
                            if prepared[call.index()].is_some() {
                                return fail("call reference is prepared more than once");
                            }
                            match target.contract.signature {
                                Some(signature) if signature.index() >= program.types.len() => {
                                    return fail("call has a dangling checked signature");
                                }
                                None if !matches!(
                                    target.target,
                                    CallTarget::Builtin(_)
                                        | CallTarget::Intrinsic {
                                            operation: ResolvedIntrinsic::Constructor(_),
                                            receiver: None,
                                        }
                                ) =>
                                {
                                    return fail("call lost its checked signature");
                                }
                                _ => {}
                            }
                            match &target.target {
                                CallTarget::Value { callee, invocation } => {
                                    prefix_use(*callee, id)?;
                                    if *invocation == Invocation::Reference
                                        || !available.get(callee.index()).copied().unwrap_or(false)
                                    {
                                        return fail("invalid prepared callable value");
                                    }
                                }
                                CallTarget::Reference { place } => access_place(*place)?,
                                CallTarget::Intrinsic {
                                    receiver: Some(receiver),
                                    ..
                                } => {
                                    prefix_use(*receiver, id)?;
                                    if !available.get(receiver.index()).copied().unwrap_or(false) {
                                        return fail("invalid prepared intrinsic receiver");
                                    }
                                }
                                _ => {}
                            }
                            prepared[call.index()] = Some(region);
                            (Some(0), false)
                        }
                        OperationKind::Call(call) => {
                            if prepared.get(call.index()).copied().flatten() != Some(region)
                                || consumed[call.index()]
                            {
                                return fail(
                                    "call does not consume a fresh prepared reference in its region",
                                );
                            }
                            if pending_calls.pop() != Some((*call, region)) {
                                return fail("prepared calls are not properly nested");
                            }
                            consumed[call.index()] = true;
                            let site = &unit.calls[call.index()];
                            work(budget, unit.arguments(site.arguments).unwrap().len())?;
                            for (position, argument) in
                                unit.arguments(site.arguments).unwrap().iter().enumerate()
                            {
                                match *argument {
                                    CallArgument::Value(value) | CallArgument::Spread(value) => {
                                        prefix_use(value, id)?;
                                        if !available.get(value.index()).copied().unwrap_or(false) {
                                            return fail("call reads an unavailable argument");
                                        }
                                    }
                                    CallArgument::Reference(_) => {
                                        if !references_prepared
                                            [site.arguments.start as usize + position]
                                        {
                                            return fail(
                                                "call consumes an unprepared reference argument",
                                            );
                                        }
                                    }
                                }
                            }
                            (Some(0), true)
                        }
                        OperationKind::PrepareReference { call, position } => {
                            let site = unit
                                .calls
                                .get(call.index())
                                .ok_or("dangling reference preparation")?;
                            if pending_calls.last() != Some(&(*call, region))
                                || prepared[call.index()] != Some(region)
                                || consumed[call.index()]
                            {
                                return fail("reference preparation is outside its active call");
                            }
                            let arguments = unit.arguments(site.arguments).unwrap();
                            let Some(CallArgument::Reference(place)) =
                                arguments.get(*position as usize)
                            else {
                                return fail(
                                    "reference preparation does not select a reference argument",
                                );
                            };
                            let index = site.arguments.start as usize + *position as usize;
                            if references_prepared[index]
                                || last_reference[call.index()]
                                    .is_some_and(|previous| previous >= *position)
                            {
                                return fail("reference arguments are not prepared once in order");
                            }
                            let previous = last_reference[call.index()]
                                .map_or(0, |position| position as usize + 1);
                            work(budget, (*position as usize).saturating_sub(previous))?;
                            for argument in &arguments[previous..*position as usize] {
                                if let CallArgument::Value(value) | CallArgument::Spread(value) =
                                    *argument
                                {
                                    if !available.get(value.index()).copied().unwrap_or(false) {
                                        return fail(
                                            "reference preparation precedes an earlier value argument",
                                        );
                                    }
                                }
                            }
                            access_place(*place)?;
                            let checked = &places[place.index()];
                            if !checked.writable
                                || !matches!(unit.places[checked.root.index()], Place::Cell(_))
                            {
                                return fail(
                                    "reference argument requires a writable lexical place",
                                );
                            }
                            references_prepared[index] = true;
                            last_reference[call.index()] = Some(*position);
                            (Some(0), false)
                        }
                        OperationKind::Closure(child) => {
                            let Some(body) = program.unit(*child) else {
                                return fail("dangling closure body");
                            };
                            if body.kind == UnitKind::ModuleInitialization {
                                return fail("module initialization cannot be a closure body");
                            }
                            work(
                                budget,
                                body.captures
                                    .len()
                                    .checked_mul(capture_lookup)
                                    .ok_or(AllocationError::Capacity)?,
                            )?;
                            for cell in &body.captures {
                                access_cell(*cell)?;
                            }
                            (Some(0), true)
                        }
                        OperationKind::Allocate { identity, kind } => {
                            budget.push(Scratch, &mut allocations, *identity)?;
                            let arity = match kind {
                                AllocationKind::Object(keys) | AllocationKind::Record(keys) => {
                                    TypeQueryAdmission::new(budget).work(keys.len())?;
                                    if keys.iter().any(|key| key.index() >= program.strings.len()) {
                                        return fail("invalid aggregate key");
                                    }
                                    Some(keys.len())
                                }
                                _ => None,
                            };
                            (arity, true)
                        }
                        OperationKind::ShortCircuit { .. } | OperationKind::Select { .. } => {
                            (Some(1), true)
                        }
                        OperationKind::If { .. } => (Some(1), false),
                        OperationKind::Loop { .. } | OperationKind::Block(_) => (Some(0), false),
                        OperationKind::ForIn { key, body } => {
                            if !program.cells.get(key.index()).is_some_and(|cell| {
                                cell.owner == frozen.id() && cell.region == *body
                            }) {
                                return fail("invalid for-in key binding");
                            }
                            (Some(1), false)
                        }
                        OperationKind::ForOf { item, body } => {
                            if !program.cells.get(item.index()).is_some_and(|cell| {
                                cell.owner == frozen.id() && cell.region == *body
                            }) {
                                return fail("invalid for-of item binding");
                            }
                            (Some(1), false)
                        }
                        OperationKind::Await => {
                            if unit.suspension != Suspension::Async {
                                return fail("await outside an async body");
                            }
                            (Some(1), true)
                        }
                        OperationKind::LoadModule { module, specifier } => {
                            if module.index() >= program.modules.len()
                                || specifier.index() >= program.strings.len()
                            {
                                return fail("dynamic import of an unknown module");
                            }
                            (Some(0), true)
                        }
                        OperationKind::ConstructClass => (None, true),
                        OperationKind::SuperConstruct => {
                            if unit.constructor_of.is_none() {
                                return fail(
                                    "super construction outside a host-derived constructor",
                                );
                            }
                            (None, false)
                        }
                        OperationKind::Yield { .. } => {
                            if unit.suspension != Suspension::Generator {
                                return fail("yield outside a generator body");
                            }
                            (Some(1), false)
                        }
                        OperationKind::Try { catch, .. } => {
                            if let Some((Some(cell), catch_region)) = catch {
                                if !program.cells.get(cell.index()).is_some_and(|cell| {
                                    cell.owner == frozen.id() && cell.region == *catch_region
                                }) {
                                    return fail("invalid catch binding");
                                }
                            }
                            (Some(0), false)
                        }
                        OperationKind::Return => {
                            if unit.kind == UnitKind::ModuleInitialization || operands.len() > 1 {
                                return fail("invalid return completion");
                            }
                            (None, false)
                        }
                        OperationKind::Throw => (Some(1), false),
                        OperationKind::Break | OperationKind::Continue => {
                            if !in_loop {
                                return fail("loop completion has no target");
                            }
                            (Some(0), false)
                        }
                    };
                    if arity.is_some_and(|arity| arity != operands.len())
                        || result != op.result.is_some()
                    {
                        return fail("operation signature mismatch");
                    }
                    if let OperationKind::PrepareCall(call) = op.kind {
                        budget.push(Scratch, &mut pending_calls, (call, region))?;
                    }
                    // Expected types and query adapter are dropped inside
                    // verify_types before this allocation scope releases them.
                    {
                        let mut query_scope = budget.scope();
                        verify_types(
                            program,
                            frozen.id(),
                            id,
                            unit,
                            op,
                            operands,
                            &places,
                            &mut query_scope,
                        )?;
                    }
                    for child in op.kind.child_regions() {
                        work(budget, 1)?;
                        if !unit
                            .regions
                            .get(child.index())
                            .is_some_and(|child| child.parent == Some(region))
                        {
                            return fail("child region has incorrect parent");
                        }
                        let loop_context = in_loop
                            || matches!(
                                op.kind,
                                OperationKind::Loop { .. }
                                    | OperationKind::ForIn { .. }
                                    | OperationKind::ForOf { .. }
                            );
                        budget.push(Scratch, &mut tasks, Task::Enter(child, loop_context))?;
                    }
                }
            }
        }
        if !scratch::unique(&mut allocations, budget, 1, Ord::cmp)? {
            return fail("duplicate allocation-site identity");
        }
        for length in [
            region_seen.len(),
            op_seen.len(),
            defined.len(),
            consumed.len(),
        ] {
            work(budget, length)?;
        }
        if region_seen.iter().any(|seen| !seen)
            || op_seen.iter().any(|seen| !seen)
            || defined.iter().any(|seen| !seen)
            || consumed.iter().any(|seen| !seen)
        {
            return fail("unowned semantic storage");
        }
    }
    Ok(receipt)
}

/// The payload owner admits its iterative traversal before invoking these
/// existing node checks; no recursive validation or second type graph exists.
fn verify_type_contracts(
    program: &Program<'_>,
    budget: &mut AllocationBudget<'_>,
) -> Result<(), VerificationError> {
    use crate::check::type_payload::{measure_payload, Payload, PayloadError};
    work(budget, program.types.len())?;
    for ty in program.types.iter() {
        measure_payload(Payload::Type(ty), budget, |node| match node {
            Payload::Type(ty) => validate_nominal_type(ty, &program.structs),
            Payload::Signature(signature) => signature.validate_parameters(),
            Payload::Default(_) => Ok(()),
        })
        .map_err(|error| match error {
            PayloadError::Allocation(error) => VerificationError::Allocation(error),
            PayloadError::Visitor(error) => VerificationError::Invalid(error),
        })?;
    }
    Ok(())
}

/// Allocation-free node validation, shared with the already admitted input
/// payload traversal. Nested traversal and diagnostic text work belong to the
/// caller; canonical declaration indexing avoids repeated schema scans.
pub(super) fn validate_nominal_type(
    ty: &Type<'_>,
    structs: &[StructDefinition],
) -> Result<(), &'static str> {
    let (declaration, arguments) = match ty {
        Type::Struct(declaration) => (declaration, None),
        Type::StructInstance { declaration, args } => (declaration, Some(args.len())),
        _ => return Ok(()),
    };
    let definition = structs
        .get(declaration.identity.index())
        .filter(|definition| {
            declaration.identity.is_struct() && definition.identity == declaration.identity
        })
        .ok_or("dangling canonical nominal type identity")?;
    if declaration.name != definition.name {
        return Err("nominal type diagnostic name disagrees with its declaration");
    }
    if arguments.is_some_and(|count| count != definition.type_parameters.len()) {
        return Err("nominal type argument count disagrees with its declaration");
    }
    Ok(())
}

pub(super) fn validate_interface_target(
    program: &Program<'_>,
    target: InterfaceTarget,
) -> Result<(), &'static str> {
    match target {
        InterfaceTarget::Value(cell) if cell.index() < program.cells.len() => Ok(()),
        InterfaceTarget::Type(identity)
            if identity.is_struct()
                && program
                    .structs
                    .get(identity.index())
                    .is_some_and(|definition| {
                        definition.identity == identity
                            && definition.module.index() < program.modules.len()
                    }) =>
        {
            Ok(())
        }
        InterfaceTarget::Type(identity)
            if program
                .class(identity)
                .is_some_and(|definition| definition.module.index() < program.modules.len())
                || program.enum_definition(identity).is_some() =>
        {
            Ok(())
        }
        InterfaceTarget::Value(_) => Err("dangling export binding"),
        InterfaceTarget::Type(_) => Err("dangling canonical type export"),
    }
}

/// Interfaces own module identity and alias meaning. The temporary indexes
/// validate each import/export once; they are not another retained module graph.
fn verify_modules(
    program: &Program<'_>,
    budget: &mut AllocationBudget<'_>,
) -> Result<(), VerificationError> {
    let mut scope = budget.scope();
    let budget = &mut scope;
    work(budget, 1)?;
    if program.modules.is_empty()
        || program.entries.is_empty()
        || program
            .entries
            .iter()
            .any(|entry| entry.module.index() >= program.modules.len())
        || program.public.end > program.exports.len()
        || program.public.start > program.public.end
    {
        return Err("invalid semantic entry module".into());
    }
    let mut initializer_owners = budget.filled(Scratch, program.units.len(), None)?;
    let mut export_owners = budget.filled(Scratch, program.exports.len(), None)?;
    let mut exports = budget.vector(Scratch, program.exports.len())?;
    let mut dependencies = Vec::new();
    let mut export_name_work = 2;
    work(budget, program.modules.len())?;
    let mut source_offset = 0usize;
    for (index, module) in program.modules.iter().enumerate() {
        if module.source_offset as usize != source_offset {
            return Err("source origin ranges are not contiguous".into());
        }
        source_offset = source_offset
            .checked_add(module.source.len())
            .filter(|&end| end <= u32::MAX as usize)
            .ok_or("source origin capacity")?;
        if module.dependencies.len() != module.dependency_spans.len() {
            return Err("module dependency spans are not parallel".into());
        }
        let id = ModuleId::from_index(index).ok_or("semantic module identity capacity")?;
        let unit = program
            .unit(module.initializer)
            .ok_or("dangling module initializer")?;
        if unit.kind != UnitKind::ModuleInitialization
            || unit.module != id
            || initializer_owners[module.initializer.index()]
                .replace(id)
                .is_some()
        {
            return Err("module initializer has an incorrect or duplicate owner".into());
        }
        let values = program
            .exports
            .get(module.exports.clone())
            .ok_or("invalid module export range")?;
        work(budget, values.len())?;
        for (offset, export) in values.iter().enumerate() {
            if export_owners[module.exports.start + offset]
                .replace(id)
                .is_some()
            {
                return Err("overlapping module export ranges".into());
            }
            exports.push((
                id,
                export.name.as_str(),
                matches!(export.target, InterfaceTarget::Value(_)),
                export.target,
            ));
            export_name_work = export_name_work.max(export.name.len().saturating_add(2));
            validate_interface_target(program, export.target)?;
        }
        work(budget, module.dependencies.len())?;
        for &dependency in &module.dependencies {
            if dependency.index() >= program.modules.len() {
                return Err("dangling static module dependency".into());
            }
            budget.push(Scratch, &mut dependencies, (id, dependency))?;
        }
        work(budget, module.foreign_imports.len())?;
        for import in &module.foreign_imports {
            let Some(cell) = import.cell else {
                if import.source.is_empty() || !import.imported.is_empty() {
                    return Err("side-effect import must name a source without a binding".into());
                }
                continue;
            };
            let cell = program
                .cells
                .get(cell.index())
                .ok_or("foreign import names a dangling cell")?;
            if cell.binding != CellBinding::Foreign
                || import.source.is_empty()
                || import.imported.is_empty()
            {
                return Err("foreign import must bind a foreign cell to a named export".into());
            }
        }
    }
    // One name may export a class's type and its constructor value.
    if !scratch::unique(&mut exports, budget, export_name_work, |left, right| {
        (left.0, left.1, left.2).cmp(&(right.0, right.1, right.2))
    })? {
        return Err("duplicate public export within a module".into());
    }
    scratch::sort(&mut dependencies, budget, 2, Ord::cmp)?;
    work(budget, export_owners.len())?;
    // The public surface: one entry's is its module's range; several
    // entries' is their exports appended once, in entry order (plan M3.3).
    if let [entry] = program.entries.as_slice() {
        if program.public != program.modules[entry.module.index()].exports {
            return Err("the public surface is not the entry's exports".into());
        }
    } else {
        let mut position = program.public.start;
        for entry in program.entries.iter() {
            let range = program.modules[entry.module.index()].exports.clone();
            work(budget, range.len())?;
            for index in range {
                let (Some(public), Some(own)) =
                    (program.exports.get(position), program.exports.get(index))
                else {
                    return Err("the public surface is not the entries' exports".into());
                };
                if public.name != own.name || public.target != own.target {
                    return Err("the public surface is not the entries' exports".into());
                }
                position += 1;
            }
        }
        if position != program.public.end {
            return Err("the public surface is not the entries' exports".into());
        }
    }
    let appended = |index: usize| program.entries.len() > 1 && program.public.contains(&index);
    if export_owners
        .iter()
        .enumerate()
        .any(|(index, owner)| owner.is_none() != appended(index))
    {
        return Err("export table entry has no module owner".into());
    }
    work(budget, program.units.len())?;
    for (index, frozen) in program.units.iter().enumerate() {
        let unit = frozen.data();
        if frozen.id().index() != index || unit.module.index() >= program.modules.len() {
            return Err("unit identity or source module is invalid".into());
        }
        if (unit.kind == UnitKind::ModuleInitialization) != initializer_owners[index].is_some() {
            return Err("initialization unit has no matching module interface".into());
        }
        if unit.kind != UnitKind::ModuleInitialization && unit.instantiation_prefix != 0 {
            return Err("noninitializer unit has a module instantiation prefix".into());
        }
    }
    let roots = program
        .entries
        .iter()
        .map(|entry| entry.module)
        .collect::<Vec<_>>();
    let expected =
        super::module_contract::initialization_order_admitted(&program.modules, &roots, budget)
            .map_err(|error| match error {
                crate::module::StaticOrderError::Invalid(reason) => {
                    VerificationError::Invalid(reason)
                }
                crate::module::StaticOrderError::Resources(error) => {
                    VerificationError::Allocation(error)
                }
            })?;
    work(budget, expected.len())?;
    if expected.as_slice() != program.initialization.as_slice() {
        return Err(
            "module initialization schedule differs from ordered static dependencies".into(),
        );
    }
    work(budget, program.modules.len())?;
    for (index, module) in program.modules.iter().enumerate() {
        let id = ModuleId::from_index(index).unwrap();
        work(budget, module.imports.len())?;
        for import in &module.imports {
            let dependency = scratch::find(&dependencies, budget, |row, budget| {
                scratch::scalar(row, &(id, import.module), budget)
            })?;
            let value = matches!(import.target, InterfaceTarget::Value(_));
            let export = scratch::find(&exports, budget, |row, budget| {
                let module = scratch::scalar(&row.0, &import.module, budget)?;
                if module != Ordering::Equal {
                    return Ok(module);
                }
                let name = scratch::text(row.1, &import.name, budget)?;
                if name != Ordering::Equal {
                    return Ok(name);
                }
                scratch::scalar(&row.2, &value, budget)
            })?;
            if dependency.is_none() || export.map(|row| row.3) != Some(import.target) {
                return Err("module import does not name its dependency's canonical export".into());
            }
        }
    }
    work(budget, program.modules.len())?;
    for module in program.modules.iter() {
        work(budget, module.exports.len())?;
        for export in &program.exports[module.exports.clone()] {
            let InterfaceTarget::Value(cell) = export.target else {
                continue;
            };
            let cell = &program.cells[cell.index()];
            let owner = program
                .unit(cell.owner)
                .ok_or("export has a dangling cell owner")?;
            if owner.kind != UnitKind::ModuleInitialization || cell.region != owner.entry {
                return Err("module export does not refer to module-level storage".into());
            }
        }
    }
    Ok(())
}

/// The only value use allowed for a module-instantiated callable is its paired
/// cell initialization. Subsequent source evaluation reads the canonical cell,
/// so separating all prefixes from suffixes cannot move another value recipe.
fn verify_instantiation_prefix(
    program: &Program<'_>,
    id: UnitId,
    named_functions: usize,
    budget: &mut AllocationBudget<'_>,
) -> Result<Vec<Option<OpId>>, VerificationError> {
    let unit = program.unit(id).ok_or("missing instantiation unit")?;
    work(budget, 1)?;
    if unit.kind != UnitKind::ModuleInitialization {
        if unit.instantiation_prefix != 0 || named_functions != 0 {
            return Err("named function storage is outside module instantiation".into());
        }
        return Ok(Vec::new());
    }
    let operations = &unit.regions[unit.entry.index()].operations;
    let prefix = unit.instantiation_prefix as usize;
    if prefix > operations.len() || prefix % 2 != 0 || prefix / 2 != named_functions {
        return Err("module instantiation prefix does not cover its named function cells".into());
    }
    if named_functions == 0 {
        return Ok(Vec::new());
    }
    let mut allowed = budget.filled(Scratch, unit.values.len(), None)?;
    let mut scope = budget.scope();
    let mut cells = scope.vector(Scratch, named_functions)?;
    let mut bodies = scope.vector(Scratch, named_functions)?;
    work(&mut scope, prefix)?;
    for pair in operations[..prefix].chunks_exact(2) {
        let creation = unit
            .operations
            .get(pair[0].index())
            .ok_or("dangling instantiation creation")?;
        let initialize = unit
            .operations
            .get(pair[1].index())
            .ok_or("dangling instantiation initialization")?;
        let OperationKind::Closure(body) = creation.kind else {
            return Err("module instantiation prefix contains ordinary evaluation".into());
        };
        let OperationKind::Initialize(cell) = initialize.kind else {
            return Err("module instantiation creation has no paired initialization".into());
        };
        let child = program
            .unit(body)
            .ok_or("dangling instantiated function body")?;
        let storage = program
            .cells
            .get(cell.index())
            .ok_or("dangling instantiated function cell")?;
        let value = creation
            .result
            .ok_or("instantiated function has no value")?;
        if child.kind != UnitKind::Function
            || child.module != unit.module
            || storage.owner != id
            || storage.region != unit.entry
            || storage.binding != CellBinding::Function(body)
            || creation.region != unit.entry
            || initialize.region != unit.entry
            || unit.operands(creation.operands) != Some(&[][..])
            || unit.operands(initialize.operands) != Some(&[value][..])
            || initialize.result.is_some()
            || value.index() >= unit.values.len()
            || allowed[value.index()].replace(pair[1]).is_some()
        {
            return Err("invalid or repeated named function instantiation pair".into());
        }
        cells.push(cell);
        bodies.push(body);
    }
    if !scratch::unique(&mut cells, &mut scope, 1, Ord::cmp)?
        || !scratch::unique(&mut bodies, &mut scope, 1, Ord::cmp)?
    {
        return Err("invalid or repeated named function instantiation pair".into());
    }
    Ok(allowed)
}

fn callable_signature<'a, 'src>(
    program: &'a Program<'src>,
    unit: &UnitData,
) -> Result<Option<&'a crate::check::FunctionSignature<'src>>, VerificationError> {
    match (
        unit.kind,
        unit.callable_type
            .and_then(|id| program.types.get(id.index())),
    ) {
        (UnitKind::ModuleInitialization, None) if unit.callable_type.is_none() => Ok(None),
        (UnitKind::Function | UnitKind::Closure, Some(Type::Function(signature))) => {
            Ok(Some(signature))
        }
        (UnitKind::Function | UnitKind::Closure, Some(Type::GenericFunction(function))) => {
            Ok(Some(&function.signature))
        }
        _ => Err("invalid owned callable signature".into()),
    }
}

/// Check representation-independent operation signatures. Source refinements
/// still require their own proof owner before edits may move narrowed reads;
/// compatible declared/result types alone do not establish such a proof.
fn verify_types(
    program: &Program<'_>,
    unit_id: UnitId,
    operation_id: OpId,
    unit: &UnitData,
    operation: &Operation,
    operands: &[ValueId],
    places: &[VerifiedPlace<'_, '_>],
    budget: &mut AllocationBudget<'_>,
) -> Result<(), VerificationError> {
    let mut query = TypeQueryAdmission::new(budget);
    query.work(1)?;
    let value_type = |id: ValueId| &program.types[unit.values[id.index()].ty.index()];
    let operand = |index: usize| value_type(operands[index]);
    let result = operation.result.map(value_type);
    let error = || VerificationError::TypeMismatch {
        unit: unit_id,
        operation: operation_id,
        span: operation.span,
    };
    let expect = |valid| if valid { Ok(()) } else { Err(error()) };
    let region_result = |id: RegionId| -> Result<&Type<'_>, VerificationError> {
        let body = unit
            .regions
            .get(id.index())
            .ok_or("dangling expression region")?;
        let value = body
            .result
            .ok_or("expression region has no normal result")?;
        let value = unit
            .values
            .get(value.index())
            .ok_or("dangling expression result")?;
        program
            .types
            .get(value.ty.index())
            .ok_or(VerificationError::Invalid("invalid expression result type"))
    };
    let statement_region = |id: RegionId| -> Result<(), VerificationError> {
        if unit
            .regions
            .get(id.index())
            .ok_or("dangling statement region")?
            .result
            .is_some()
        {
            Err("statement region unexpectedly yields a value".into())
        } else {
            Ok(())
        }
    };
    match &operation.kind {
        OperationKind::Enum {
            declaration,
            operation,
        } => {
            use crate::primitive::EnumOperation as E;
            let Some(definition) = program.enum_definition(*declaration) else {
                return Err(error());
            };
            query.work(1)?;
            let is_enum = |ty: &Type<'_>| matches!(ty, Type::Enum(ty) if ty.identity == *declaration && ty.abi == definition.abi);
            let primitive = |ty: &Type<'_>| {
                if definition.abi == crate::ast::EnumAbi::String {
                    matches!(ty, Type::String)
                } else {
                    matches!(ty, Type::Int)
                }
            };
            expect(match operation {
                E::Abi => {
                    definition.abi != crate::ast::EnumAbi::Ordinal
                        && is_enum(operand(0))
                        && result.is_some_and(primitive)
                }
                E::Ordinal => {
                    definition.abi != crate::ast::EnumAbi::Flags
                        && is_enum(operand(0))
                        && matches!(result, Some(Type::Int))
                }
                E::Has => {
                    definition.abi == crate::ast::EnumAbi::Flags
                        && is_enum(operand(0))
                        && is_enum(operand(1))
                        && matches!(result, Some(Type::Bool))
                }
                E::From => {
                    definition.abi != crate::ast::EnumAbi::Ordinal
                        && primitive(operand(0))
                        && matches!(result, Some(Type::Nullable(inner)) if is_enum(inner))
                }
            })
        }
        OperationKind::Constant(constant) => {
            let enum_type = match result {
                Some(Type::Enum(declaration)) => Some(declaration),
                Some(Type::Nullable(inner)) => match inner.as_ref() {
                    Type::Enum(declaration) => Some(declaration),
                    _ => None,
                },
                _ => None,
            };
            let literal_type = match constant {
                literal
                    if enum_type.is_some()
                        && !matches!(literal, Constant::Null | Constant::Undefined) =>
                {
                    let declaration = enum_type.unwrap();
                    query.work(1)?;
                    if let Some(definition) = program.enum_definition(declaration.identity) {
                        if declaration.abi != definition.abi {
                            return Err(error());
                        }
                        if definition.abi == crate::ast::EnumAbi::Flags {
                            return expect(
                                matches!(literal, Constant::Integer(value) if (*value as u32) & !definition.flag_mask == 0),
                            );
                        }
                        for variant in &definition.variants {
                            query.work(1)?;
                            if variant.value == *literal {
                                return Ok(());
                            }
                        }
                    }
                    return Err(error());
                }
                Constant::Integer(_) => Type::Int,
                Constant::Number(_) => Type::Float,
                Constant::String(_) => Type::String,
                Constant::Boolean(_) => Type::Bool,
                Constant::Null => Type::Null,
                Constant::Undefined
                    if program.source_contract.unified_absence()
                        && matches!(result, Some(Type::Nullable(_) | Type::Null)) =>
                {
                    Type::Null
                }
                Constant::Undefined => Type::Dynamic,
            };
            expect(class_assignable(
                program,
                result.unwrap(),
                &literal_type,
                &mut query,
            )?)
        }
        OperationKind::Declare(cell) => {
            let cell = &program.cells[cell.index()];
            expect(cell.binding == CellBinding::Local && cell.region == operation.region)
        }
        OperationKind::Initialize(cell) => {
            let cell = &program.cells[cell.index()];
            expect(
                cell.binding != CellBinding::Foreign
                    && cell.region == operation.region
                    && class_assignable(
                        program,
                        &program.types[cell.ty.index()],
                        operand(0),
                        &mut query,
                    )?,
            )
        }
        OperationKind::Load(place) | OperationKind::Store(place) => {
            let writing = matches!(operation.kind, OperationKind::Store(_));
            match &unit.places[place.index()] {
                Place::Cell(cell) => {
                    let cell = &program.cells[cell.index()];
                    let declared = &program.types[cell.ty.index()];
                    // Compatibility preserves source refinement, not motion.
                    expect(if writing {
                        cell.binding != CellBinding::Foreign
                            && class_assignable(program, declared, operand(0), &mut query)?
                    } else {
                        class_assignable(program, declared, result.unwrap(), &mut query)?
                    })
                }
                Place::Value(_) => {
                    let declared = places[place.index()]
                        .ty
                        .as_deref()
                        .ok_or("missing value place type")?;
                    // A checked value view either preserves/refines an existing
                    // type, or widens a selected branch to its original join.
                    // It never makes an immutable SSA value writable.
                    expect(
                        !writing
                            && (class_assignable(program, declared, result.unwrap(), &mut query)?
                                || class_assignable(
                                    program,
                                    result.unwrap(),
                                    declared,
                                    &mut query,
                                )?),
                    )
                }
                Place::Field { .. } => {
                    let declared = places[place.index()]
                        .ty
                        .as_deref()
                        .ok_or("missing value place type")?;
                    expect(if writing {
                        places[place.index()].writable
                            && class_assignable(program, declared, operand(0), &mut query)?
                    } else {
                        class_assignable(program, declared, result.unwrap(), &mut query)?
                    })
                }
                _ => Ok(()),
            }
        }
        OperationKind::CopyValue => {
            expect(type_matches(result, Some(operand(0)), &mut query)? && !operand(0).is_void())
        }
        OperationKind::IsUndefined { parameter, .. } => {
            if let Some(position) = parameter {
                let cell = *unit
                    .parameters
                    .get(*position as usize)
                    .ok_or("default guard parameter position")?;
                let optional = program.parameter(cell).is_some_and(|parameter| {
                    parameter.optional
                        || (parameter.rest
                            && unit.parameters[..*position as usize].iter().any(|cell| {
                                program
                                    .parameter(*cell)
                                    .is_some_and(|parameter| parameter.optional)
                            }))
                });
                if !optional {
                    return Err(
                        "default guard requires an optional parameter or its trailing rest".into(),
                    );
                }
            }
            expect(matches!(result, Some(Type::Bool)) && !operand(0).is_void())
        }
        OperationKind::TypeTest(target) => expect(
            matches!(result, Some(Type::Bool))
                && !operand(0).is_void()
                && (crate::primitive::runtime_type_test(&program.types[target.index()]).is_some()
                    || matches!(program.types[target.index()], Type::Class(declaration)
                        if program.class(declaration.identity).is_some_and(|class| !class.shape || class.discriminant.is_some()))
                    || matches!(program.types[target.index()], Type::ClassInstance { declaration, .. }
                        if program.class(declaration.identity).is_some_and(|class| class.shape && class.discriminant.is_some()))),
        ),
        OperationKind::ClosedClassTest(_) => {
            expect(matches!(result, Some(Type::Bool)) && !operand(0).is_void())
        }
        OperationKind::Template => {
            if !matches!(result, Some(Type::String)) {
                return Err(error());
            }
            for &value in operands {
                if !crate::check::binary_types::is_stringable_with(value_type(value), &mut query)? {
                    return Err(error());
                }
            }
            Ok(())
        }
        OperationKind::IntBinary(_) => expect(
            matches!(result, Some(Type::Int))
                && operands
                    .iter()
                    .all(|id| matches!(value_type(*id), Type::Int)),
        ),
        OperationKind::Binary(op) => {
            if matches!(op, BinaryOp::And | BinaryOp::Or | BinaryOp::Nullish) {
                return Err(error());
            }
            let expected = checked_binary_type_with(*op, operand(0), operand(1), &mut query)
                .map_err(|failure| match failure {
                    BinaryTypeError::Semantic(_) => error(),
                    BinaryTypeError::Admission(error) => VerificationError::Allocation(error),
                })?;
            expect(type_matches(result, Some(&expected), &mut query)?)
        }
        OperationKind::Unary { op, integer } => expect(match op {
            UnaryOp::Not => {
                !integer && matches!(operand(0), Type::Bool) && matches!(result, Some(Type::Bool))
            }
            UnaryOp::Neg => {
                operand(0).is_numeric()
                    && type_matches(result, Some(operand(0)), &mut query)?
                    && *integer == matches!(operand(0), Type::Int)
            }
        }),
        OperationKind::Intrinsic(ResolvedIntrinsic::Property(_)) => expect(operands.len() == 1),
        OperationKind::Intrinsic(_) => {
            Err("standalone intrinsic must identify a property read".into())
        }
        OperationKind::ShortCircuit { kind, right } => {
            let right = region_result(*right)?;
            match kind {
                ShortCircuit::BooleanAnd | ShortCircuit::BooleanOr | ShortCircuit::Nullish => {
                    let op = match kind {
                        ShortCircuit::BooleanAnd => BinaryOp::And,
                        ShortCircuit::BooleanOr => BinaryOp::Or,
                        _ => BinaryOp::Nullish,
                    };
                    let expected = checked_binary_type_with(op, operand(0), right, &mut query)
                        .map_err(|failure| match failure {
                            BinaryTypeError::Semantic(_) => error(),
                            BinaryTypeError::Admission(error) => {
                                VerificationError::Allocation(error)
                            }
                        })?;
                    expect(type_matches(result, Some(&expected), &mut query)?)
                }
                ShortCircuit::JavaScriptAnd | ShortCircuit::JavaScriptOr => expect(
                    !operand(0).is_void()
                        && !right.is_void()
                        && matches!(result, Some(Type::Dynamic)),
                ),
            }
        }
        OperationKind::Select { yes, no } => expect(
            matches!(operand(0), Type::Bool)
                && class_assignable(program, result.unwrap(), region_result(*yes)?, &mut query)?
                && class_assignable(program, result.unwrap(), region_result(*no)?, &mut query)?,
        ),
        OperationKind::If { yes, no } => {
            statement_region(*yes)?;
            if let Some(no) = no {
                statement_region(*no)?;
            }
            expect(matches!(operand(0), Type::Bool))
        }
        OperationKind::ForIn { key, body } => {
            statement_region(*body)?;
            expect(
                !operand(0).is_void()
                    && matches!(
                        program.types[program.cells[key.index()].ty.index()],
                        Type::String
                    ),
            )
        }
        OperationKind::ForOf { item, body } => {
            statement_region(*body)?;
            // What the iterator protocol yields (R14).
            let element = match operand(0) {
                Type::Generator(element) | Type::Set(element) => element.as_ref(),
                // A map's entry, `[k, v]`, which the loop's bindings read.
                Type::Dynamic | Type::Map(..) => &Type::Dynamic,
                _ => return Err(error()),
            };
            expect(class_assignable(
                program,
                &program.types[program.cells[item.index()].ty.index()],
                element,
                &mut query,
            )?)
        }
        OperationKind::Await => {
            let Type::Task(fulfilled) = operand(0) else {
                return Err(error());
            };
            expect(type_matches(result, Some(fulfilled), &mut query)?)
        }
        OperationKind::LoadModule { module, .. } => expect(matches!(
            result,
            Some(Type::Task(namespace))
                if matches!(namespace.as_ref(), Type::ModuleNamespace(found) if *found as usize == module.index())
        )),
        // A host-derived class's own constructor, with every parameter.
        OperationKind::ConstructClass => {
            let Some(Type::Class(declaration) | Type::ClassInstance { declaration, .. }) = result
            else {
                return Err(error());
            };
            query.work(1)?;
            let class = declaration.identity;
            program
                .class(class)
                .ok_or("construction of an unknown class")?;
            let type_arguments = match result.unwrap() {
                Type::ClassInstance { args, .. } => args.as_slice(),
                _ => &[],
            };
            let (signature, receiver) =
                host_constructor_signature(program, class, type_arguments, &mut query)?
                    .ok_or("construction of a class without a host constructor")?;
            // The first operand is the constructor itself.
            let Some((&constructor, arguments)) = operands.split_first() else {
                return Err(error());
            };
            let definition = program.class(class).unwrap();
            let expected_constructor = definition
                .constructor
                .or_else(|| definition.value.map(|cell| program.cells[cell.index()].ty));
            if value_type(constructor).callable_signature().is_none()
                || expected_constructor.is_none()
                || !type_equal_with(
                    value_type(constructor),
                    &program.types[expected_constructor.unwrap().index()],
                    &mut query,
                )?
            {
                return Err(error());
            }
            expect(constructor_arguments(
                program, arguments, &signature, receiver, &mut query, value_type,
            )?)
        }
        // The base constructor of this constructor's class.
        OperationKind::SuperConstruct => {
            let class = unit
                .constructor_of
                .ok_or("super construction outside a constructor")?;
            let base = program
                .class(class)
                .and_then(|class| class.base)
                .ok_or("super construction without a base class")?;
            query.work(1)?;
            program
                .class(base)
                .ok_or("super construction of an unknown base")?;
            let definition = program.class(class).unwrap();
            let mut type_arguments = Vec::new();
            for &argument in &definition.base_arguments {
                let argument = query.clone_type(&program.types[argument.index()])?;
                query.push_type(&mut type_arguments, argument)?;
            }
            let (signature, receiver) =
                host_constructor_signature(program, base, &type_arguments, &mut query)?
                    .ok_or("super construction of a base without a constructor")?;
            expect(constructor_arguments(
                program, operands, &signature, receiver, &mut query, value_type,
            )?)
        }
        OperationKind::Yield { delegate } => {
            let signature =
                callable_signature(program, unit)?.ok_or("initialization cannot yield")?;
            let Type::Generator(element) = signature.return_type.as_ref() else {
                return Err(error());
            };
            let yielded = match (delegate, operand(0)) {
                (false, value) => value,
                (true, Type::Array(inner) | Type::Generator(inner)) => inner.as_ref(),
                (true, typed) => match crate::typed_array::TypedArrayKind::from_type(typed) {
                    Some(kind) if kind.element_is_float() => &Type::Float,
                    Some(_) => &Type::Int,
                    None => return Err(error()),
                },
            };
            expect(class_assignable(program, element, yielded, &mut query)?)
        }
        OperationKind::Loop { test, body, update } => {
            statement_region(*body)?;
            let test_body = unit.regions.get(test.index()).ok_or("dangling loop test")?;
            if test_body.result.is_some() {
                expect(matches!(region_result(*test)?, Type::Bool))?;
            } else if !test_body.operations.is_empty() {
                return Err("nonempty loop test has no condition result".into());
            }
            if unit
                .regions
                .get(update.index())
                .ok_or("dangling loop update")?
                .result
                .is_some()
            {
                region_result(*update)?;
            }
            Ok(())
        }
        OperationKind::Block(body) => statement_region(*body),
        OperationKind::Try {
            body,
            catch,
            finally,
        } => {
            if catch.is_none() && finally.is_none() {
                return Err("try has no catch or finally region".into());
            }
            statement_region(*body)?;
            if let Some((_, catch)) = catch {
                statement_region(*catch)?;
            }
            if let Some(finally) = finally {
                statement_region(*finally)?;
            }
            Ok(())
        }
        OperationKind::Closure(child) => {
            let body = program.unit(*child).ok_or("dangling closure body")?;
            expect(type_matches(
                body.callable_type
                    .and_then(|id| program.types.get(id.index())),
                result,
                &mut query,
            )?)
        }
        OperationKind::Allocate { kind, .. } => match kind {
            AllocationKind::SpreadArray(spread) => {
                let Some(Type::Array(element)) = result else {
                    return Err(error());
                };
                if spread.len() != operands.len() {
                    return Err(error());
                }
                for (value, &spreads) in operands.iter().zip(spread) {
                    let actual = value_type(*value);
                    let valid = if spreads {
                        // A spread operand is a checked array of the element.
                        matches!(actual, Type::Array(inner)
                            if class_assignable(program, element, inner, &mut query)?)
                    } else {
                        class_assignable(program, element, actual, &mut query)?
                    };
                    if !valid {
                        return Err(error());
                    }
                }
                Ok(())
            }
            AllocationKind::Array | AllocationKind::Record(_) => {
                let element = match (kind, result) {
                    (AllocationKind::Array, Some(Type::Array(element)))
                    | (AllocationKind::Record(_), Some(Type::Record(element))) => element,
                    _ => return Err(error()),
                };
                for value in operands {
                    if !class_assignable(program, element, value_type(*value), &mut query)? {
                        return Err(error());
                    }
                }
                Ok(())
            }
            // A JS object literal.
            AllocationKind::Object(keys) => {
                if let Some(ty @ Type::Intersection(_)) = result {
                    let fields = super::schema::shape_fields(program, ty, &mut query)?
                        .ok_or("object construction requires a valid shape intersection")?;
                    expect(fields.len() == keys.len() && fields.len() == operands.len())?;
                    for (((field, ty), key), value) in fields.iter().zip(keys).zip(operands) {
                        if program.class_field(*field).map(|(key, _)| key) != Some(*key)
                            || !class_assignable(program, ty, value_type(*value), &mut query)?
                        {
                            return Err(error());
                        }
                    }
                    Ok(())
                } else {
                    expect(matches!(result, Some(Type::Dynamic)))
                }
            }
            // An internal class instance of its result's class, holding
            // exactly its declared fields in order.
            AllocationKind::Instance { class, keys } => expect(match result {
                Some(Type::Class(declaration) | Type::ClassInstance { declaration, .. }) => {
                    declaration.identity == *class
                        && program.class(*class).is_some_and(|class| {
                            !class.external
                                && class.fields.len() == keys.len()
                                && class
                                    .fields
                                    .iter()
                                    .zip(keys)
                                    .all(|((key, _), actual)| key == actual)
                        })
                }
                _ => false,
            }),
            AllocationKind::Struct(identity) => {
                let definition = program
                    .structs
                    .get(identity.index())
                    .filter(|definition| definition.identity == *identity)
                    .ok_or("unknown struct allocation")?;
                let owner = result.ok_or_else(error)?;
                let schema = super::schema::struct_definition(program, owner)
                    .ok_or("struct construction has an invalid instantiated schema")?;
                expect(
                    schema.identity == definition.identity
                        && operands.len() == definition.fields.len(),
                )?;
                for (field, &value) in program.fields[definition.fields.clone()]
                    .iter()
                    .zip(operands)
                {
                    let expected = super::schema::field_type(program, owner, field, &mut query)?
                        .ok_or("struct construction field owner mismatch")?;
                    if !class_assignable(program, &expected, value_type(value), &mut query)? {
                        return Err(error());
                    }
                }
                Ok(())
            }
        },
        OperationKind::PrepareCall(call) => match unit.calls[call.index()].target {
            CallTarget::Intrinsic {
                operation: ResolvedIntrinsic::Method(_),
                receiver: Some(_),
            } => Ok(()),
            CallTarget::Intrinsic {
                operation: ResolvedIntrinsic::Constructor(constructor),
                receiver: None,
            } if crate::primitive::builtin_constructor(constructor) => Ok(()),
            CallTarget::Intrinsic { .. } => Err(
                "prepared intrinsic must identify a receiver method or supported constructor"
                    .into(),
            ),
            _ => Ok(()),
        },
        OperationKind::Call(call) => {
            let site = &unit.calls[call.index()];
            let arguments = unit
                .arguments(site.arguments)
                .ok_or("invalid call argument range")?;
            query.work(
                arguments
                    .len()
                    .checked_mul(2)
                    .ok_or(AllocationError::Capacity)?,
            )?;
            let value_argument = |argument: &CallArgument| match *argument {
                CallArgument::Value(value) => Some(value_type(value)),
                CallArgument::Reference(_) | CallArgument::Spread(_) => None,
            };
            let supplied = site.contract.supplied as usize;
            let omitted = site.omit_trailing as usize;
            if omitted > arguments.len() {
                return Err("call omits more target arguments than it owns".into());
            }
            let convention = match site.target {
                CallTarget::Intrinsic { operation, .. } => operation
                    .call_default_convention()
                    .ok_or("prepared intrinsic has no call convention")?,
                CallTarget::Value { .. } | CallTarget::Reference { .. }
                    if matches!(
                        site.contract.defaults,
                        DefaultConvention::ApplyAtCallee | DefaultConvention::PreserveOmission
                    ) =>
                {
                    // Both preserve the caller's actual argument count. The
                    // selected value owns any default evaluation, including
                    // a host function reached through a source alias. Value
                    // forwarding must not change this checked contract merely
                    // by making the foreign declaration directly visible.
                    site.contract.defaults
                }
                ref target if super::host_call(program, unit, target) => {
                    DefaultConvention::PreserveOmission
                }
                _ => DefaultConvention::ApplyAtCallee,
            };
            if site.contract.defaults != convention || supplied > arguments.len() {
                return Err("call argument convention disagrees with its target".into());
            }
            if omitted != 0
                && (convention != DefaultConvention::ApplyAtCallee
                    || !matches!(site.target, CallTarget::Value { .. }))
            {
                return Err("target argument omission requires an owned materialized call".into());
            }
            if convention == DefaultConvention::PreserveOmission && supplied != arguments.len() {
                return Err("preserved omission has synthesized arguments".into());
            }
            if convention == DefaultConvention::ApplyAtCallee && supplied != arguments.len() {
                return Err("callee-owned omission has synthesized arguments".into());
            }
            // MaterializeAtCaller: arguments past `supplied` are the omitted
            // parameters' checked defaults, evaluated by the caller.
            if let CallTarget::Builtin(builtin) = site.target {
                if crate::catalog::builtin_call_contract(builtin).is_none()
                    && crate::catalog::host_builtin(builtin)
                {
                    // A host builtin: checked by the checker, operands are
                    // values. `f.call(t, ...xs)` and `new C(...xs)` spread
                    // after their first operand (R7).
                    let spreads = matches!(builtin, BuiltinCall::JsCall | BuiltinCall::JsConstruct);
                    return expect(
                        site.contract.signature.is_none()
                            && site.contract.instantiation.is_none()
                            && supplied == arguments.len()
                            && arguments.iter().enumerate().all(|(position, argument)| {
                                match argument {
                                    CallArgument::Value(_) => true,
                                    CallArgument::Spread(_) => spreads && position > 0,
                                    CallArgument::Reference(_) => false,
                                }
                            }),
                    );
                }
                let contract = crate::catalog::builtin_call_contract(builtin)
                    .ok_or("builtin has no supported semantic call contract")?;
                expect(
                    site.contract.signature.is_none()
                        && site.contract.instantiation.is_none()
                        && supplied == arguments.len()
                        && arguments.len() == contract.arity
                        && arguments
                            .iter()
                            .all(|argument| matches!(argument, CallArgument::Value(_)))
                        && type_matches(result, Some(&contract.result), &mut query)?,
                )?;
                if let Some(expected) = contract.argument.as_ref() {
                    for argument in arguments {
                        if !type_matches(value_argument(argument), Some(expected), &mut query)? {
                            return Err(error());
                        }
                    }
                }
                return Ok(());
            }
            if let CallTarget::Intrinsic {
                operation: ResolvedIntrinsic::Constructor(constructor),
                receiver: None,
            } = site.target
            {
                if crate::primitive::intrinsic_call_contract(ResolvedIntrinsic::Constructor(
                    constructor,
                ))
                .is_none()
                {
                    // A builtin whose result the checker chose: verify the
                    // checked shape against the actual operands and result.
                    query.work(arguments.len() + 1)?;
                    if !crate::primitive::builtin_constructor(constructor)
                        || site.contract.signature.is_some()
                        || site.contract.instantiation.is_some()
                        || supplied != arguments.len()
                    {
                        return Err(error());
                    }
                    let first = match arguments.first() {
                        Some(argument) => Some(value_argument(argument).ok_or_else(error)?),
                        None => None,
                    };
                    if arguments
                        .iter()
                        .any(|argument| value_argument(argument).is_none())
                    {
                        return Err(error());
                    }
                    let result = result.ok_or_else(error)?;
                    return expect(crate::primitive::constructor_accepts(
                        constructor,
                        arguments.len(),
                        first,
                        result,
                    ));
                }
            }
            if let CallTarget::Intrinsic {
                operation: operation @ ResolvedIntrinsic::Constructor(_),
                receiver,
            } = site.target
            {
                let contract = crate::primitive::intrinsic_call_contract(operation)
                    .ok_or("constructor has no supported semantic call contract")?;
                query.work(contract.defaults.len())?;
                expect(
                    site.contract.signature.is_none()
                        && site.contract.instantiation.is_none()
                        && receiver.is_none()
                        && contract.receiver.is_none()
                        && supplied == arguments.len()
                        && contract.accepts_arity(supplied),
                )?;
                for (expected, actual) in contract.parameters.iter().zip(arguments) {
                    let Some(actual) = value_argument(actual) else {
                        return Err(error());
                    };
                    if !class_assignable(program, expected, actual, &mut query)? {
                        return Err(error());
                    }
                }
                return expect(type_matches(result, Some(contract.result), &mut query)?);
            }
            let signature = site
                .contract
                .signature
                .ok_or("call lost its checked signature")?;
            let callee_type = program
                .types
                .get(signature.index())
                .ok_or("call has a dangling checked signature")?;
            if let CallTarget::Value { callee, .. } = site.target {
                if !type_equal_with(callee_type, value_type(callee), &mut query)? {
                    return Err("call signature disagrees with its prepared value".into());
                }
            }
            if let CallTarget::Reference { place } = site.target {
                if let Some(declared) = places[place.index()].ty.as_deref() {
                    if !type_equal_with(declared, callee_type, &mut query)?
                        && !(matches!(declared, Type::Nullable(_) | Type::Union(_))
                            && class_assignable(program, declared, callee_type, &mut query)?)
                    {
                        return Err("call signature disagrees with its prepared place".into());
                    }
                }
            }
            if let CallTarget::Intrinsic {
                operation,
                receiver: Some(receiver),
            } = site.target
            {
                if let Some(contract) = crate::primitive::intrinsic_call_contract(operation) {
                    if !type_matches(
                        contract.receiver.as_ref(),
                        Some(value_type(receiver)),
                        &mut query,
                    )? || !contract.matches_with(callee_type, &mut query)?
                    {
                        return Err("call signature disagrees with its primitive operation".into());
                    }
                }
            }
            let effective = if let Type::GenericFunction(function) = callee_type {
                validate_signature(&function.signature, &mut query)?;
                for parameter in &function.signature.params {
                    query.admit(RelationEvent::ParameterPair)?;
                    if parameter.passing != crate::primitive::ParameterPassing::Value {
                        return Err("generic reference call ABI is unsupported".into());
                    }
                }
                let id = site
                    .contract
                    .instantiation
                    .ok_or("generic call lost its checked instantiation")?;
                let instance = unit
                    .call_instantiations
                    .get(id.index())
                    .ok_or("dangling call instantiation")?;
                if instance.declaration != signature
                    || instance.arguments.len() != function.type_params.len()
                {
                    return Err("generic call instantiation disagrees with declaration".into());
                }
                for &argument in &instance.arguments {
                    query.work(1)?;
                    if program.types.get(argument.index()).is_none() {
                        return Err("generic call has a dangling type argument".into());
                    }
                }
                let effective = program
                    .types
                    .get(instance.signature.index())
                    .ok_or("generic call has a dangling effective signature")?;
                if !matches!(effective, Type::Function(_)) {
                    return Err(
                        "generic call effective signature is not ordinary callable metadata".into(),
                    );
                }
                // Read the original ordered checker decision, then apply the
                // shared forward substitution. No inverse signature matching.
                let substituted = substitute_signature_with(
                    &function.signature,
                    &mut |name: crate::check::TypeParameterId,
                          query: &mut TypeQueryAdmission<'_, '_>| {
                        for (parameter, &argument) in
                            function.type_params.iter().zip(&instance.arguments)
                        {
                            query.work(1)?;
                            if parameter.identity == name {
                                return Ok(Some(&program.types[argument.index()]));
                            }
                        }
                        Ok(None)
                    },
                    &mut query,
                )?;
                let expected = Type::Function(substituted);
                if !type_equal_with(&expected, effective, &mut query)? {
                    return Err(
                        "generic call effective signature disagrees with retained arguments".into(),
                    );
                }
                effective
            } else {
                if site.contract.instantiation.is_some() {
                    return Err("nongeneric call has a generic instantiation".into());
                }
                callee_type
            };
            let argument_matches = |expected: &crate::check::FunctionParameter<'_>,
                                    actual: &CallArgument,
                                    query: &mut TypeQueryAdmission<'_, '_>|
             -> Result<bool, VerificationError> {
                Ok(match (expected.passing, *actual) {
                    (crate::primitive::ParameterPassing::Value, CallArgument::Value(value)) => {
                        let actual = value_type(value);
                        if expected.optional && program.source_contract.unified_absence() {
                            match actual {
                                Type::Null => true,
                                Type::Nullable(inner) => {
                                    class_assignable(program, &expected.ty, inner, query)?
                                }
                                _ => class_assignable(program, &expected.ty, actual, query)?,
                            }
                        } else {
                            class_assignable(program, &expected.ty, actual, query)?
                        }
                    }
                    (
                        crate::primitive::ParameterPassing::MutableReference,
                        CallArgument::Reference(place),
                    ) => type_matches(
                        places[place.index()].ty.as_deref(),
                        Some(&expected.ty),
                        query,
                    )?,
                    _ => false,
                })
            };
            let has_references = arguments
                .iter()
                .any(|argument| matches!(argument, CallArgument::Reference(_)));
            if has_references && !matches!(site.target, CallTarget::Value { .. }) {
                return Err("reference arguments require an owned callable value ABI".into());
            }
            let full_arity = |signature: &crate::check::FunctionType<'_>,
                              query: &mut TypeQueryAdmission<'_, '_>|
             -> Result<bool, VerificationError> {
                query.work(signature.params.len())?;
                Ok(signature.accepts_arity(supplied)
                    && match convention {
                        DefaultConvention::MaterializeAtCaller => {
                            arguments.len() == signature.params.len()
                        }
                        DefaultConvention::ApplyAtCallee | DefaultConvention::PreserveOmission => {
                            arguments.len() == supplied
                        }
                    })
            };
            if convention == DefaultConvention::MaterializeAtCaller && supplied < arguments.len() {
                // Arguments past `supplied` claim to be the omitted
                // parameters' checked defaults. Each must be exactly that
                // evaluation, or a forged count could relabel real arguments.
                let CallTarget::Intrinsic { operation, .. } = site.target else {
                    return Err("caller default evaluations need a catalog operation".into());
                };
                for position in supplied..arguments.len() {
                    query.work(1)?;
                    let CallArgument::Value(value) = arguments[position] else {
                        return Err("caller default evaluations must be values".into());
                    };
                    let Some(default) = crate::primitive::intrinsic_default(operation, position)
                    else {
                        return Err("caller default evaluations need a checked default".into());
                    };
                    if !materialized_default(unit, &default, value, arguments) {
                        return Err(
                            "caller default evaluations disagree with the checked defaults".into(),
                        );
                    }
                }
            }
            match effective {
                Type::Function(signature) => {
                    validate_signature(signature, &mut query)?;
                    for (parameter, argument) in signature.params.iter().zip(arguments) {
                        query.admit(RelationEvent::ParameterPair)?;
                        if matches!(
                            (parameter.passing, argument),
                            (
                                crate::primitive::ParameterPassing::Value,
                                CallArgument::Reference(_)
                            ) | (
                                crate::primitive::ParameterPassing::MutableReference,
                                CallArgument::Value(_)
                            )
                        ) {
                            return Err(
                                "call argument passing mode disagrees with its signature".into()
                            );
                        }
                    }
                    expect(full_arity(signature, &mut query)?)?;
                    // A host callee takes a declared rest parameter's arguments
                    // one by one (R7): each is an element, or a spread array.
                    let host_rest =
                        signature.has_rest() && convention == DefaultConvention::PreserveOmission;
                    let fixed = if host_rest {
                        signature.fixed_params()
                    } else {
                        signature.params.len()
                    };
                    for (expected, actual) in signature.params[..fixed].iter().zip(arguments) {
                        query.admit(RelationEvent::ParameterPair)?;
                        if !argument_matches(expected, actual, &mut query)? {
                            return Err(error());
                        }
                    }
                    if host_rest {
                        let array = &signature.params[fixed].ty;
                        let Type::Array(element) = array else {
                            return Err("a rest parameter is an array".into());
                        };
                        for actual in arguments.iter().skip(fixed) {
                            query.admit(RelationEvent::ParameterPair)?;
                            let fits = match *actual {
                                CallArgument::Value(value) => class_assignable(
                                    program,
                                    element,
                                    value_type(value),
                                    &mut query,
                                )?,
                                CallArgument::Spread(value) => {
                                    matches!(value_type(value), Type::Array(_) | Type::Dynamic)
                                }
                                CallArgument::Reference(_) => false,
                            };
                            if !fits {
                                return Err(error());
                            }
                        }
                    } else if arguments.len() > signature.params.len() {
                        return Err(error());
                    }
                    expect(type_matches(
                        result,
                        Some(signature.return_type.as_ref()),
                        &mut query,
                    )?)
                }
                Type::Dynamic => expect(
                    !has_references
                        && supplied == arguments.len()
                        && type_matches(result, Some(callee_type), &mut query)?,
                ),
                Type::Union(members) => {
                    for member in members {
                        query.work(1)?;
                        if let Type::Function(signature) = member {
                            validate_signature(signature, &mut query)?;
                        }
                    }
                    expect(!has_references && supplied == arguments.len())?;
                    for member in members {
                        query.work(1)?;
                        let Type::Function(signature) = member else {
                            return Err(error());
                        };
                        expect(signature.params.len() == supplied)?;
                        for (expected, actual) in signature.params.iter().zip(arguments) {
                            query.admit(RelationEvent::ParameterPair)?;
                            if !argument_matches(expected, actual, &mut query)? {
                                return Err(error());
                            }
                        }
                        let Some(result) = result else {
                            return Err(error());
                        };
                        if !class_assignable(program, result, &signature.return_type, &mut query)? {
                            return Err(error());
                        }
                    }
                    Ok(())
                }
                _ => Err(error()),
            }
        }
        OperationKind::Throw => expect(!operand(0).is_void()),
        OperationKind::Return => {
            let signature =
                callable_signature(program, unit)?.ok_or("initialization cannot return")?;
            let actual = if operands.is_empty() {
                &Type::Void
            } else {
                operand(0)
            };
            // An async body resolves its task with `T`; a generator's body
            // returns nothing.
            let expected = match (unit.suspension, signature.return_type.as_ref()) {
                (Suspension::Async, Type::Task(fulfilled)) => fulfilled.as_ref(),
                (Suspension::Generator, Type::Generator(_)) => &Type::Void,
                (Suspension::None, declared) => declared,
                _ => return Err(error()),
            };
            if unit.suspension == Suspension::Async {
                let actual = crate::check::binary_types::TypeConstructionAdmission::clone_type(
                    &mut query, actual,
                )?;
                let settled = crate::check::task_types::settled_with(actual, &mut query)?;
                expect(class_assignable(program, expected, &settled, &mut query)?)
            } else {
                expect(class_assignable(program, expected, actual, &mut query)?)
            }
        }
        OperationKind::PrepareReference { .. }
        | OperationKind::CheckPlace(_)
        | OperationKind::Break
        | OperationKind::Continue => Ok(()),
    }
}

/// Whether `value` is the caller-side evaluation of `default`, as conversion
/// produces it: the default's constant, a copy of an earlier argument, a load
/// of the named binding, or a fresh array. String contents are not decoded.
fn materialized_default(
    unit: &UnitData,
    default: &crate::check::DefaultValue<'_>,
    value: ValueId,
    _arguments: &[CallArgument],
) -> bool {
    use crate::check::DefaultValue;
    let definition = |value: ValueId| {
        unit.values
            .get(value.index())
            .and_then(|data| unit.operations.get(data.definition.index()))
    };
    // A value transfer may wrap the evaluation in one copy.
    let mut value = value;
    if let Some(operation) = definition(value) {
        if matches!(operation.kind, OperationKind::CopyValue) {
            if let Some(&[source]) = unit.operands(operation.operands) {
                value = source;
            }
        }
    }
    let Some(operation) = definition(value) else {
        return false;
    };
    match (default, &operation.kind) {
        (DefaultValue::Int(expected), OperationKind::Constant(Constant::Integer(actual))) => {
            i64::from(*actual) == *expected
        }
        (DefaultValue::Int(expected), OperationKind::Constant(Constant::Number(bits))) => {
            f64::from_bits(*bits) == *expected as f64
        }
        (DefaultValue::Float(expected), OperationKind::Constant(Constant::Number(bits))) => {
            bits == expected
        }
        (DefaultValue::String(_), OperationKind::Constant(Constant::String(_))) => true,
        (DefaultValue::Bool(expected), OperationKind::Constant(Constant::Boolean(actual))) => {
            actual == expected
        }
        (DefaultValue::Null, OperationKind::Constant(Constant::Null))
        | (DefaultValue::Undefined, OperationKind::Constant(Constant::Undefined)) => true,
        (
            DefaultValue::Array(_),
            OperationKind::Allocate {
                kind: AllocationKind::Array,
                ..
            },
        ) => true,
        (
            DefaultValue::Struct { declaration, .. },
            OperationKind::Allocate {
                kind: AllocationKind::Struct(identity),
                ..
            },
        )
        | (
            DefaultValue::NewClass { declaration, .. },
            OperationKind::Allocate {
                kind:
                    AllocationKind::Instance {
                        class: identity, ..
                    },
                ..
            },
        ) => declaration.identity == *identity,
        _ => false,
    }
}

/// The checker's assignability: the structural relation, then upcasts along
/// an internal class's declared base chain, which that relation cannot see.
/// Arrays stay invariant, as in the checker.
/// The parameters of a class's JavaScript constructor: an extern class's
/// declared host constructor, or a host-derived class's constructor unit
/// without its instance parameter.
/// A constructor's operands: every parameter supplied in order, except
/// trailing ones the constructor builds itself.
fn constructor_arguments<'program, 'src>(
    program: &'program Program<'src>,
    arguments: &[ValueId],
    signature: &crate::check::FunctionType<'src>,
    receiver: usize,
    query: &mut TypeQueryAdmission<'_, '_>,
    value_type: impl Fn(ValueId) -> &'program Type<'src>,
) -> Result<bool, AllocationError> {
    let parameters = &signature.params[receiver..];
    if arguments.len() > parameters.len()
        || parameters[arguments.len()..]
            .iter()
            .any(|parameter| receiver == 0 || !parameter.optional)
    {
        return Ok(false);
    }
    for (&operand, parameter) in arguments.iter().zip(parameters) {
        let actual = value_type(operand);
        let matches = if parameter.optional && program.source_contract.unified_absence() {
            match actual {
                Type::Null => true,
                Type::Nullable(inner) => class_assignable(program, &parameter.ty, inner, query)?,
                _ => class_assignable(program, &parameter.ty, actual, query)?,
            }
        } else {
            class_assignable(program, &parameter.ty, actual, query)?
        };
        if !matches {
            return Ok(false);
        }
    }
    Ok(true)
}

fn host_constructor_signature<'program, 'src>(
    program: &'program Program<'src>,
    class: NominalId,
    arguments: &[Type<'src>],
    query: &mut TypeQueryAdmission<'_, '_>,
) -> Result<Option<(crate::check::FunctionType<'src>, usize)>, AllocationError> {
    let Some(definition) = program.class(class) else {
        return Ok(None);
    };
    query.work(1)?;
    let (signature, receiver) = if definition.external {
        match definition.constructor.map(|ty| &program.types[ty.index()]) {
            Some(Type::Function(signature)) => (signature, 0),
            _ => return Ok(None),
        }
    } else {
        // A kept class's constructor unit is its value cell's function.
        let Some(unit) = definition
            .value
            .and_then(|cell| match program.cells.get(cell.index())?.binding {
                CellBinding::Function(unit) => program.unit(unit),
                _ => None,
            })
            .filter(|unit| unit.constructor_of == Some(class))
        else {
            return Ok(None);
        };
        match unit
            .callable_type
            .and_then(|ty| program.types[ty.index()].callable_signature())
        {
            Some(signature) => (signature, 1),
            _ => return Ok(None),
        }
    };
    Ok(
        super::schema::class_signature(program, class, arguments, signature, query)?
            .map(|signature| (signature, receiver)),
    )
}

fn class_assignable(
    program: &Program<'_>,
    expected: &Type<'_>,
    actual: &Type<'_>,
    query: &mut TypeQueryAdmission<'_, '_>,
) -> Result<bool, AllocationError> {
    if structurally_assignable(expected, actual, query)? {
        return Ok(true);
    }
    query.work(1)?;
    Ok(match (expected, actual) {
        (Type::Array(expected), Type::Array(actual)) => {
            crate::check::absence::same_storage_pin(expected, actual)
                && class_assignable(program, expected, actual, query)?
                && class_assignable(program, actual, expected, query)?
        }
        (Type::Task(expected), Type::Task(actual))
        | (Type::Generator(expected), Type::Generator(actual)) => {
            class_assignable(program, expected, actual, query)?
        }
        (Type::Nullable(expected), Type::Nullable(actual)) => {
            class_assignable(program, expected, actual, query)?
        }
        (Type::Nullable(expected), actual) => class_assignable(program, expected, actual, query)?,
        (Type::Union(expected), Type::Union(actual)) => {
            let mut all = true;
            for actual in actual {
                let mut any = false;
                for expected in expected {
                    any |= class_assignable(program, expected, actual, query)?;
                }
                all &= any;
            }
            all
        }
        (Type::Union(expected), actual) => {
            let mut any = false;
            for expected in expected {
                any |= class_assignable(program, expected, actual, query)?;
            }
            any
        }
        (expected, Type::Union(actual)) => {
            let mut all = true;
            for actual in actual {
                all &= class_assignable(program, expected, actual, query)?;
            }
            all
        }
        // An instance of a generic class, or of a class with a generic base:
        // walk up the chain, substituting each class's parameters into its
        // base's arguments, and compare the arguments where the names meet.
        (
            Type::ClassInstance { .. } | Type::Class(_),
            Type::ClassInstance { .. } | Type::Class(_),
        ) if matches!(expected, Type::ClassInstance { .. })
            || matches!(actual, Type::ClassInstance { .. }) =>
        {
            let (target, target_args): (NominalId, &[Type<'_>]) = match expected {
                Type::ClassInstance { declaration, args } => (declaration.identity, args),
                Type::Class(declaration) => (declaration.identity, &[]),
                _ => unreachable!(),
            };
            let (mut current, mut args): (NominalId, Vec<Type<'_>>) = match actual {
                Type::ClassInstance { declaration, args } => (declaration.identity, args.clone()),
                Type::Class(declaration) => (declaration.identity, Vec::new()),
                _ => unreachable!(),
            };
            loop {
                query.work(1)?;
                if current == target {
                    if args.len() != target_args.len() {
                        break false;
                    }
                    let mut equal = true;
                    for (left, right) in target_args.iter().zip(&args) {
                        equal &= type_equal_with(left, right, query)?;
                    }
                    break equal;
                }
                let Some(class) = program.class(current) else {
                    break false;
                };
                let Some(base) = class.base else {
                    break false;
                };
                let mut next = Vec::with_capacity(class.base_arguments.len());
                for &argument in &class.base_arguments {
                    next.push(crate::check::type_substitution::substitute_type_with(
                        &program.types[argument.index()],
                        &mut |name: crate::check::TypeParameterId,
                              query: &mut TypeQueryAdmission<'_, '_>| {
                            query.work(class.type_params.len())?;
                            Ok(class
                                .type_params
                                .iter()
                                .position(|parameter| *parameter == name)
                                .and_then(|index| args.get(index)))
                        },
                        query,
                    )?);
                }
                current = base;
                args = next;
            }
        }
        (Type::Class(expected), Type::Class(actual)) => {
            // Conversion admits only non-generic inheritance.
            let mut current = actual.identity;
            loop {
                query.work(1)?;
                let Some(base) = program.class(current).and_then(|class| class.base) else {
                    break false;
                };
                if base == expected.identity {
                    break true;
                }
                current = base;
            }
        }
        _ => false,
    })
}
