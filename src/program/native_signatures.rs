//! Physical callable signature planning inside the native target owner.
//! Source types stay borrowed. The explicit stack follows only supported
//! function parameter/result edges and never creates a semantic type graph.

use super::{native_type, work, NativeError, NativeType, TypeTables};
use crate::check::type_admission::TypeQueryAdmission;
use crate::check::type_relation::type_equal_with;
use crate::check::{FunctionSignature, Type};
use crate::output_budget::{AllocationBudget, AllocationClass::Scratch, AllocationError};
use crate::program::Program;
use std::mem::size_of;

#[derive(Debug)]
pub(in crate::program) struct NativeSignature<'program, 'src> {
    pub(in crate::program) source: &'program FunctionSignature<'src>,
    pub(in crate::program) parameters: Vec<NativeType>,
    pub(in crate::program) result: NativeType,
    pub(in crate::program) task_result: Option<NativeType>,
    pub(in crate::program) needed: bool,
    ty: &'program Type<'src>,
}

impl NativeSignature<'_, '_> {
    pub(in crate::program) fn has_optional(&self) -> bool {
        self.source.params.iter().any(|p| p.optional)
    }
}

struct Frame<'program, 'src> {
    ty: &'program Type<'src>,
    values: Vec<NativeType>,
}

/// Lookup uses the common paid equality owner. No borrowed signature gets
/// reconstructed as a cloned Type just to test its semantic identity.
pub(super) fn lookup(
    signatures: &[NativeSignature<'_, '_>],
    ty: &Type<'_>,
    budget: &mut AllocationBudget<'_>,
) -> Result<Option<usize>, NativeError> {
    for (index, signature) in signatures.iter().enumerate() {
        work(budget, 1)?;
        // Source generic equality permits alpha-renaming. Physical bindings
        // belong to a specific binder, so different declarations cannot reuse
        // a signature before their concrete storage has been established.
        if let (Type::GenericFunction(left), Type::GenericFunction(right)) = (signature.ty, ty) {
            work(budget, left.type_params.len() + right.type_params.len())?;
            if left.type_params != right.type_params {
                continue;
            }
        }
        let mut query = budget.scope();
        if type_equal_with(signature.ty, ty, &mut TypeQueryAdmission::new(&mut query))? {
            return Ok(Some(index));
        }
    }
    Ok(None)
}

/// The parameter/result schema of a callable source type.
pub(super) fn signature_of<'a, 'src>(ty: &'a Type<'src>) -> Option<&'a FunctionSignature<'src>> {
    match ty {
        Type::Function(signature) => Some(signature),
        Type::GenericFunction(function) => Some(&function.signature),
        _ => None,
    }
}

pub(super) fn register<'program, 'src>(
    program: &'program Program<'src>,
    tables: &mut TypeTables<'program, 'src>,
    ty: &'program Type<'src>,
    budget: &mut AllocationBudget<'_>,
) -> Result<usize, NativeError> {
    if let Some(index) = lookup(&tables.signatures, ty, budget)? {
        return Ok(index);
    }
    let mut stack = Vec::new();
    push_frame(&mut stack, ty, budget)?;
    let result = loop {
        let frame = stack.last().unwrap();
        let Some(source) = signature_of(frame.ty) else {
            unreachable!("only callable types enter the native signature stack")
        };
        work(budget, 1)?;
        if frame.values.len() > source.params.len() {
            let mut frame = stack.pop().unwrap();
            let result = frame.values.pop().unwrap();
            let task_result = if let Type::Task(inner) = source.return_type.as_ref() {
                Some(
                    if matches!(inner.as_ref(), Type::Function(_) | Type::GenericFunction(_)) {
                        NativeType::Callable(register(program, tables, inner, budget)?)
                    } else {
                        native_type(program, inner, tables, budget)?.ok_or_else(|| {
                            NativeError::unsupported(
                                None,
                                None,
                                Default::default(),
                                "native task payload type",
                            )
                        })?
                    },
                )
            } else {
                None
            };
            let index = tables.signatures.len();
            budget.push(
                Scratch,
                &mut tables.signatures,
                NativeSignature {
                    source,
                    parameters: frame.values,
                    result,
                    task_result,
                    needed: false,
                    ty: frame.ty,
                },
            )?;
            if let Some(parent) = stack.last_mut() {
                // The frame vector admitted its complete parameter/result
                // capacity before the child was traversed.
                parent.values.push(NativeType::Callable(index));
            } else {
                break index;
            }
            continue;
        }
        let child = if let Some(parameter) = source.params.get(frame.values.len()) {
            &parameter.ty
        } else {
            &source.return_type
        };
        if matches!(child, Type::Function(_) | Type::GenericFunction(_)) {
            if let Some(index) = lookup(&tables.signatures, child, budget)? {
                stack
                    .last_mut()
                    .unwrap()
                    .values
                    .push(NativeType::Callable(index));
            } else {
                push_frame(&mut stack, child, budget)?;
            }
        } else {
            let Some(value) = native_type(program, child, tables, budget)? else {
                return Err(NativeError::unsupported(
                    None,
                    None,
                    Default::default(),
                    "native callable payload type",
                ));
            };
            if value == NativeType::Void && frame.values.len() < source.params.len() {
                return Err(NativeError::unsupported(
                    None,
                    None,
                    Default::default(),
                    "native void callable parameter",
                ));
            }
            stack.last_mut().unwrap().values.push(value);
        }
    };
    let bytes = stack
        .capacity()
        .checked_mul(size_of::<Frame<'_, '_>>())
        .and_then(|bytes| u64::try_from(bytes).ok())
        .ok_or(AllocationError::Capacity)?;
    drop(stack);
    budget.release(Scratch, bytes)?;
    Ok(result)
}

fn push_frame<'program, 'src>(
    stack: &mut Vec<Frame<'program, 'src>>,
    ty: &'program Type<'src>,
    budget: &mut AllocationBudget<'_>,
) -> Result<(), NativeError> {
    let Some(signature) = signature_of(ty) else {
        return Err(NativeError::unsupported(
            None,
            None,
            Default::default(),
            "native callable type",
        ));
    };
    // Each optional signature carries presence metadata. Source defaults run
    // in the callee, independently of zero-valued physical argument sentinels.
    work(budget, signature.params.len())?;
    let capacity = signature
        .params
        .len()
        .checked_add(1)
        .ok_or(AllocationError::Capacity)?;
    let values = budget.vector(Scratch, capacity)?;
    budget.push(Scratch, stack, Frame { ty, values })?;
    Ok(())
}

/// Child signature IDs precede their parents. Marking a used physical ABI is
/// one paid descending walk, with no second graph or recursive helper demand.
pub(super) fn require(
    signatures: &mut [NativeSignature<'_, '_>],
    index: usize,
    budget: &mut AllocationBudget<'_>,
) -> Result<(), NativeError> {
    if signatures[index].needed {
        return Ok(());
    }
    signatures[index].needed = true;
    for current in (0..=index).rev() {
        work(budget, 1)?;
        if !signatures[current].needed {
            continue;
        }
        for position in 0..=signatures[current].parameters.len() {
            work(budget, 1)?;
            let value = signatures[current]
                .parameters
                .get(position)
                .copied()
                .unwrap_or(signatures[current].result);
            if let NativeType::Callable(child) = value {
                debug_assert!(child < current);
                signatures[child].needed = true;
            }
        }
    }
    Ok(())
}
