//! A direct, admitted C11 executable client of the checked program.
//! The target plan owns storage/call legality; this writer only schedules those
//! recipes in the original structured order. It creates neither CFG nor C AST.

use super::native_memory;
use super::native_plan::{
    NativePlan, NativeType, PlaceRecipe, PreparedTarget, RecordKey, Tagged, ValueStorage,
};
use super::native_runtime::{self, Helper};
#[path = "native_control.rs"]
mod control;
use control::{Completion, TryFrame};
#[path = "native_arguments.rs"]
mod arguments;
#[path = "native_array_types.rs"]
mod array_types;
#[path = "native_arrays.rs"]
mod arrays;
#[path = "native_binary.rs"]
mod binary;
#[path = "native_classes.rs"]
mod classes;
#[path = "native_collections.rs"]
mod collections;
#[path = "native_dynamic.rs"]
mod dynamic;
#[path = "native_enums.rs"]
mod enums;
#[path = "native_exports.rs"]
mod exports;
#[path = "native_frames.rs"]
mod frames;
#[path = "native_host.rs"]
mod host;
#[path = "native_interface.rs"]
mod interface;
#[path = "native_ownership.rs"]
mod ownership;
#[path = "native_products.rs"]
mod products;
#[path = "native_records.rs"]
mod records;
#[path = "native_static.rs"]
mod static_data;
#[path = "native_strings.rs"]
mod strings;
#[path = "native_tasks.rs"]
mod tasks;
use super::publication::PublicationError;
use super::uses::UseIndex;
use super::*;
use crate::compilation_policy::WorkKind;
use crate::output_budget::{AllocationBudget, AllocationClass, AllocationError};
pub(in crate::program) use binary::RUNTIME as BINARY_RUNTIME;
pub(in crate::program) use collections::RUNTIME as COLLECTIONS_RUNTIME;
pub(in crate::program) use dynamic::RUNTIME as DYNAMIC_RUNTIME;
use std::fmt;
use std::mem::{self, size_of};

#[derive(Debug)]
pub enum NativeError {
    Publication(PublicationError),
    Allocation(AllocationError),
    Admission(crate::compilation_policy::AdmissionError),
    Artifact(super::publication::CandidateError),
    Unsupported {
        unit: Option<UnitId>,
        operation: Option<OpId>,
        span: Span,
        feature: &'static str,
    },
    WrongTarget,
    UnsupportedAbi,
}
impl NativeError {
    pub(super) fn unsupported(
        unit: Option<UnitId>,
        operation: Option<OpId>,
        span: Span,
        feature: &'static str,
    ) -> Self {
        Self::Unsupported {
            unit,
            operation,
            span,
            feature,
        }
    }
}
impl From<PublicationError> for NativeError {
    fn from(error: PublicationError) -> Self {
        Self::Publication(error)
    }
}
impl From<AllocationError> for NativeError {
    fn from(error: AllocationError) -> Self {
        Self::Allocation(error)
    }
}
impl From<super::publication::CandidateError> for NativeError {
    fn from(error: super::publication::CandidateError) -> Self {
        Self::Artifact(error)
    }
}

/// A declared native provider is mapped to an exact checked Foreign cell.
/// Provider link names occupy the versioned callback ABI's `host_` namespace.
#[derive(Debug, Clone, Copy)]
pub struct NativeHostBinding<'a> {
    pub cell: CellId,
    pub link_name: &'a str,
}

/// Callback ABI v3 supports synchronous entry/reentry on the originating
/// thread. Input handles are borrowed; retaining them acquires an owner.
/// A returned handle transfers an owner. Hosts release retained callbacks
/// before execution ends; concurrent calls and foreign unwinding are excluded.
/// String ABI v2 includes an owner. Inputs borrow; returned handles/strings
/// transfer an owner. A retained slice keeps its backing allocation alive.
/// Static host string storage uses a null owner; temporary storage must be copied.
#[derive(Debug, Clone, Copy)]
pub struct NativeHostBindings<'a> {
    pub callback_abi_version: u32,
    pub bindings: &'a [NativeHostBinding<'a>],
}
impl NativeHostBindings<'_> {
    pub const ABI_VERSION: u32 = super::native_memory::CALLBACK_ABI_VERSION;
    pub const EMPTY: Self = Self {
        callback_abi_version: Self::ABI_VERSION,
        bindings: &[],
    };
}

pub(super) struct NativeArtifacts {
    pub(super) c: String,
    pub(super) header: String,
    pub(super) ownership_transfers: u32,
    pub(super) initialization_guards_removed: u32,
}

/// Unqualified inspection text stays allocation-admitted until this facade
/// drops or transfers it. Deployment uses retain_native_c and a qualified receipt.
/// The callback cannot return a borrow of the facade or its backing storage.
///
/// Borrowed text cannot escape its compilation callback:
///
/// ```compile_fail
/// use lilscript::compilation_policy::{ResolvedPolicy, WorkDomain};
/// use lilscript::program::publication::{Compilation, SemanticId};
///
/// fn cannot_escape<'src>(compilation: &mut Compilation<'src>,
///     source: SemanticId, policy: &ResolvedPolicy)
/// {
///     let borrowed = compilation.with_native_c(source, policy, WorkDomain::Baseline,
///         |output| output.as_str()).unwrap();
///     let _ = borrowed.len();
/// }
/// ```
///
/// A live text borrow also prevents a handoff from invalidating that borrow:
///
/// ```compile_fail,E0502
/// use lilscript::compilation_policy::{ResolvedPolicy, WorkDomain};
/// use lilscript::program::publication::{Compilation, SemanticId};
///
/// fn cannot_take_while_borrowed<'src>(compilation: &mut Compilation<'src>,
///     source: SemanticId, policy: &ResolvedPolicy)
/// {
///     compilation.with_native_c(source, policy, WorkDomain::Baseline, |output| {
///         let borrowed = output.as_str();
///         let handed_off = output.take_c();
///         let _ = (borrowed.len(), handed_off.len());
///     }).unwrap();
/// }
/// ```
pub struct BudgetedNativeOutput<'budget, 'ledger> {
    text: String,
    header: String,
    ownership_transfers: u32,
    initialization_guards_removed: u32,
    budget: &'budget mut AllocationBudget<'ledger>,
}
impl<'budget, 'ledger> BudgetedNativeOutput<'budget, 'ledger> {
    pub(super) fn new(
        artifacts: NativeArtifacts,
        budget: &'budget mut AllocationBudget<'ledger>,
    ) -> Self {
        Self {
            text: artifacts.c,
            header: artifacts.header,
            ownership_transfers: artifacts.ownership_transfers,
            initialization_guards_removed: artifacts.initialization_guards_removed,
            budget,
        }
    }
    /// Managed SSA owners transferred without retaining and releasing a copy.
    pub fn ownership_transfers(&self) -> u32 {
        self.ownership_transfers
    }
    pub fn initialization_guards_removed(&self) -> u32 {
        self.initialization_guards_removed
    }
    /// Generated declarations for a separately compiled host translation unit.
    /// Empty when no host bindings were requested. The C artifact is always a
    /// self-contained translation unit and does not include this header.
    pub fn header(&self) -> &str {
        &self.header
    }
    pub fn take_header(&mut self) -> String {
        let text = mem::take(&mut self.header);
        self.budget
            .release(AllocationClass::Retained, text.capacity() as u64)
            .expect("native header owns its exact admitted capacity");
        text
    }
    pub fn as_str(&self) -> &str {
        &self.text
    }
    /// Transfer the existing buffer to the caller, ending compiler ownership.
    /// Afterwards as_str and any later take_c return empty text.
    pub fn take_c(&mut self) -> String {
        let text = mem::take(&mut self.text);
        self.budget
            .release(AllocationClass::Retained, text.capacity() as u64)
            .expect("native output owns its exact admitted capacity");
        text
    }
}
impl Drop for BudgetedNativeOutput<'_, '_> {
    fn drop(&mut self) {
        let text = mem::take(&mut self.text);
        let header = mem::take(&mut self.header);
        let capacity = text.capacity() + header.capacity();
        drop((text, header));
        self.budget
            .release(AllocationClass::Retained, capacity as u64)
            .expect("native output releases after its actual buffer drops");
    }
}

pub(super) fn check(
    program: &Program<'_>,
    uses: &UseIndex,
    hosts: &NativeHostBindings<'_>,
    budget: &mut AllocationBudget<'_>,
) -> Result<(), NativeError> {
    let mut phase = budget.scope();
    phase.retain(
        AllocationClass::Scratch,
        size_of::<NativePlan<'_, '_>>() as u64,
    )?;
    let plan = NativePlan::build_with_hosts(program, uses, hosts, &mut phase)?;
    drop(plan);
    Ok(())
}

pub(super) fn form(
    program: &Program<'_>,
    uses: &UseIndex,
    hosts: &NativeHostBindings<'_>,
    scalar: bool,
    dead_code: bool,
    static_data: bool,
    stack_storage: bool,
    generic_specialization: bool,
    cycle_threshold: u32,
    regex_limits: (u32, u64),
    artifact: crate::config::NativeArtifact,
    symbol_prefix: &str,
    budget: &mut AllocationBudget<'_>,
) -> Result<NativeArtifacts, NativeError> {
    let mut phase = budget.scope();
    phase.retain(
        AllocationClass::Scratch,
        size_of::<NativePlan<'_, '_>>() as u64 + size_of::<Emitter<'_, '_, '_, '_, '_>>() as u64,
    )?;
    let mut plan =
        NativePlan::build_with_options(program, uses, hosts, generic_specialization, &mut phase)?;
    plan.resolve_effects(uses, dead_code, &mut phase)?;
    if artifact.is_library() {
        plan.helpers.require(Helper::Exceptions);
    }
    let static_storage = static_data::StaticStorage::build(&mut plan, static_data, &mut phase)?;
    let initialization_guards_removed = plan
        .cells
        .iter()
        .filter(|cell| cell.global && !cell.global_guard)
        .count() as u32;
    let mut storage = if scalar {
        super::physical_storage::StorageProofs::build(
            program,
            uses,
            super::call_graph::Seal::Module,
            super::physical_storage::StorageDemand::Transfers,
            &mut phase,
        )?
    } else {
        super::physical_storage::StorageProofs::default()
    };
    if stack_storage {
        storage.borrow_closures(program, uses, &mut phase)?;
    }
    let mut emitter = Emitter {
        plan: &plan,
        static_storage,
        elide_exception_checks: dead_code,
        cycle_threshold,
        regex_limits,
        artifact,
        symbol_prefix,
        storage,
        operation: None,
        ownership_transfers: 0,
        budget: &mut phase,
        text: String::new(),
        stack: Vec::new(),
        field_path: Vec::new(),
        active_regions: Vec::new(),
        exception_regions: Vec::new(),
        try_frames: Vec::new(),
        error_exit: false,
        return_exit: false,
    };
    // Both artifacts use the same borrowed physical signature and presentation
    // owner. Nothing is recovered from printed C or a second source graph.
    if !hosts.bindings.is_empty() || artifact.is_library() || !program.exports().is_empty() {
        emitter.header()?;
    }
    let header = mem::take(&mut emitter.text);
    emitter.program()?;
    let text = mem::take(&mut emitter.text);
    let ownership_transfers = emitter.ownership_transfers;
    drop(emitter);
    drop(plan);
    // All actual plan and emission scratch buffers have gone. Only complete
    // text transfers to the publication owner; a failure exposes no partial C.
    phase.finish_retained()?;
    Ok(NativeArtifacts {
        c: text,
        header,
        ownership_transfers,
        initialization_guards_removed,
    })
}

#[derive(Clone, Copy)]
enum Destination {
    Value(ValueId),
    Cell(CellId),
    Place(PlaceId),
}

#[derive(Clone, Copy)]
enum Task {
    Region {
        region: RegionId,
        next: usize,
        enclosing_loop: Option<OpId>,
        destination: Option<ValueId>,
    },
    EnterRegion {
        region: RegionId,
        next: usize,
        enclosing_loop: Option<OpId>,
        destination: Option<ValueId>,
    },
    Text(&'static str),
    LoopTest {
        operation: OpId,
        condition: ValueId,
    },
    LoopUpdate(OpId),
    LoopEnd(OpId),
    ForOfBody {
        operation: OpId,
        item: CellId,
        body: RegionId,
    },
    ForOfEnd(OpId),
    TryBodyEnd(OpId),
    TryCatchEnd(OpId),
    TryFinallyEnd(OpId),
}

struct Emitter<'plan, 'program, 'src, 'budget, 'ledger> {
    plan: &'plan NativePlan<'program, 'src>,
    static_storage: static_data::StaticStorage,
    elide_exception_checks: bool,
    cycle_threshold: u32,
    regex_limits: (u32, u64),
    artifact: crate::config::NativeArtifact,
    symbol_prefix: &'plan str,
    storage: super::physical_storage::StorageProofs,
    operation: Option<OpId>,
    ownership_transfers: u32,
    budget: &'budget mut AllocationBudget<'ledger>,
    text: String,
    stack: Vec<Task>,
    field_path: Vec<(usize, Option<usize>)>,
    // The current lexical path in the original region tree, not a cleanup CFG.
    active_regions: Vec<RegionId>,
    exception_regions: Vec<bool>,
    try_frames: Vec<TryFrame>,
    error_exit: bool,
    return_exit: bool,
}
impl Emitter<'_, '_, '_, '_, '_> {
    fn write(&mut self, arguments: fmt::Arguments<'_>) -> Result<(), NativeError> {
        self.budget
            .write_fmt(AllocationClass::Retained, &mut self.text, arguments)?;
        Ok(())
    }
    fn text(&mut self, text: &str) -> Result<(), NativeError> {
        self.budget
            .push_str(AllocationClass::Retained, &mut self.text, text)?;
        Ok(())
    }
    fn push(&mut self, task: Task) -> Result<(), NativeError> {
        self.budget
            .push(AllocationClass::Scratch, &mut self.stack, task)?;
        Ok(())
    }
    fn region(
        &mut self,
        region: RegionId,
        enclosing_loop: Option<OpId>,
    ) -> Result<(), NativeError> {
        self.region_result(region, enclosing_loop, None)
    }
    fn region_result(
        &mut self,
        region: RegionId,
        enclosing_loop: Option<OpId>,
        destination: Option<ValueId>,
    ) -> Result<(), NativeError> {
        self.push(Task::EnterRegion {
            region,
            next: 0,
            enclosing_loop,
            destination,
        })
    }
    fn program(&mut self) -> Result<(), NativeError> {
        self.namespace_macros(true)?;
        self.text(native_runtime::PROLOGUE)?;
        self.write(format_args!(
            "#define LS_NATIVE_STATIC_DATA {}\n",
            u8::from(self.static_storage.has_objects())
        ))?;
        self.write(format_args!(
            "#define LS_NATIVE_STACK_DATA {}\n",
            u8::from(self.storage.has_borrowed())
        ))?;
        let threshold = self.cycle_threshold;
        self.write(format_args!(
            "#define LS_NATIVE_CYCLE_THRESHOLD UINT32_C({threshold})\n"
        ))?;
        if self.plan.helpers.contains(Helper::Regex) {
            let (stack, polls) = self.regex_limits;
            self.write(format_args!("#define LS_NATIVE_REGEX_STACK_LIMIT UINT32_C({stack})\n#define LS_NATIVE_REGEX_POLL_LIMIT UINT64_C({polls})\n"))?;
        }
        for helper in self.plan.helpers.iter() {
            self.text(helper.definition())?;
        }
        let program = self.plan.program;
        self.type_declarations()?;
        self.value_types()?;
        self.object_view_declarations()?;
        self.product_boxes()?;
        if self.plan.needs_callable_runtime() {
            self.text(native_memory::INTERFACE)?;
            self.text(native_memory::QUALIFICATION_IMPLEMENTATION)?;
            // Callable signatures may mention arrays; arrays hold no callables.
            self.callable_types()?;
            self.dynamic_callables()?;
            self.adapters()?;
            self.array_types()?;
            if self.plan.helpers.contains(Helper::Strings) {
                if let Some(array) = self.plan.string_array() {
                    self.string_split_runtime(array)?;
                }
            }
            self.class_types()?;
            self.host_interface()?;
            self.capture_types()?;
        }
        for (index, needed) in self.plan.strings.iter().copied().enumerate() {
            self.budget.work(WorkKind::Render, 1)?;
            if !needed {
                continue;
            }
            let value = &program.strings[index];
            // The empty value has no backing allocation or zero-length array.
            if value.code_units().next().is_none() {
                continue;
            }
            self.write(format_args!(
                "static LS_NATIVE_UNUSED const uint16_t ls_s{index}[] = {{"
            ))?;
            for unit in value.code_units() {
                self.write(format_args!("{unit},"))?;
            }
            self.text("};\n")?;
        }
        self.static_graphs()?;
        self.globals()?;
        for frozen in &program.units {
            if !self.plan.created[frozen.id().index()] {
                continue;
            }
            self.signature(frozen.id())?;
            self.text(";\n")?;
        }
        if self.plan.needs_callable_runtime() {
            self.closure_recipes()?;
        }
        self.task_callbacks()?;
        self.provider_implementations()?;
        self.suspension_frames()?;
        for frozen in &program.units {
            if !self.plan.created[frozen.id().index()] {
                continue;
            }
            self.unit(frozen.id())?;
        }
        self.export_implementations()?;
        if self.artifact.is_library() {
            return self.library_lifecycle();
        }
        if !program.exports().is_empty() {
            self.library_lifecycle()?;
            let prefix = self.symbol_prefix;
            return self.write(format_args!("int main(int argc,char **argv) {{\nif({0}_initialize(argc,(const char *const *)argv)) {0}_drain();\nint status=ls_native_raised?1:0;\nif(ls_native_raised) ls_native_report_error();\n{0}_shutdown();return status;\n}}\n",prefix));
        }
        self.text("int main(int argc,char **argv) {\n(void)argc;(void)argv;\nif (!ls_runtime_init()) return 1;\n")?;
        self.provider_initialize()?;
        if self.plan.needs_callable_runtime() {
            self.write(format_args!(
                "ls_native_identity_counter = UINT64_C({});\n",
                program.units.len() + self.plan.hosts.bindings.len()
            ))?;
        }
        for unit in program.initialization.iter() {
            self.write(format_args!(
                "ls_init{}();\nif (ls_native_raised) goto ls_shutdown;\n",
                unit.index()
            ))?;
        }
        if self.plan.helpers.contains(Helper::Tasks) {
            self.text("ls_task_drain();\n")?;
        }
        if self.plan.helpers.contains(Helper::Strings) {
            self.text("fflush(stdout);\n")?;
        }
        // Module bindings outlive their initializers; execution ends here.
        self.text("ls_shutdown: LS_NATIVE_UNUSED;\nint ls_exit_code = ls_native_raised ? 1 : 0;\nif (ls_native_raised) ls_native_report_error();\n")?;
        if self.plan.helpers.contains(Helper::Tasks) {
            self.text("ls_task_discard_jobs();\n")?;
        }
        if self.plan.helpers.contains(Helper::Exceptions) {
            self.text("ls_value_clear(&ls_native_thrown);\n")?;
        }
        self.release_globals()?;
        self.provider_shutdown()?;
        if self.plan.needs_callable_runtime() {
            self.text("ls_native_collect_cycles();\n")?;
        }
        self.text("return ls_exit_code;\n}\n")
    }
    /// File-scope slots for module bindings that functions use. A function
    /// reaches one through its guard, since JavaScript throws when a binding
    /// is read before its initializer runs; the initializer itself is proven
    /// to follow the declaration and writes the slot directly.
    fn globals(&mut self) -> Result<(), NativeError> {
        let mut first = true;
        for (index, cell) in self.plan.cells.iter().enumerate() {
            self.budget.work(WorkKind::Render, 1)?;
            if !cell.global {
                continue;
            }
            let ValueStorage::Value(ty) = cell.storage else {
                unreachable!("native globals are value storage")
            };
            self.write(format_args!(
                "static LS_NATIVE_UNUSED {ty} ls_c{index}{};\n",
                ty.empty_slot()
            ))?;
            if !cell.global_guard {
                continue;
            }
            if first {
                self.text("#include <stdlib.h>\nstatic LS_NATIVE_UNUSED void ls_native_unbound(void) {\nls_native_raise_error(\"ReferenceError\",\"LilScript native module binding used before initialization\");\n}\n")?;
                first = false;
            }
            self.write(format_args!(
                "static LS_NATIVE_UNUSED bool ls_ready{index};\nstatic LS_NATIVE_UNUSED {ty} *ls_g{index}(void) {{\nif (!ls_ready{index}) ls_native_unbound();\nreturn &ls_c{index};\n}}\n"
            ))?;
        }
        Ok(())
    }
    fn signature(&mut self, id: UnitId) -> Result<(), NativeError> {
        let unit = self.plan.program.unit(id).unwrap();
        let result = match unit.suspension {
            Suspension::Generator => NativeType::Generator,
            Suspension::Async => NativeType::Task,
            Suspension::None => self.plan.units[id.index()].return_type,
        };
        let name = if unit.kind == UnitKind::ModuleInitialization {
            "ls_init"
        } else {
            "ls_fn"
        };
        self.write(format_args!(
            "static LS_NATIVE_UNUSED {} {name}{}(",
            result,
            id.index()
        ))?;
        let environment = self.plan.units[id.index()].has_environment;
        if environment {
            self.text("void *ls_env LS_NATIVE_UNUSED")?;
        }
        if unit.parameters.is_empty() && !environment {
            self.text("void")?;
        }
        for (index, cell) in unit.parameters.iter().copied().enumerate() {
            if index != 0 || environment {
                self.text(",")?;
            }
            let ValueStorage::Value(ty) = self.plan.cell_storage(cell) else {
                unreachable!("native plan has only by-value parameters")
            };
            self.write(format_args!(
                "{} {}ls_{}{} LS_NATIVE_UNUSED",
                ty,
                if self.plan.reference_parameter(cell) {
                    "*"
                } else {
                    ""
                },
                if self.plan.boxed_cell(cell) { "p" } else { "c" },
                cell.index()
            ))?;
        }
        if unit.kind != UnitKind::ModuleInitialization
            && self.plan.signatures[self.plan.signature_for_unit(id)].has_optional()
        {
            self.text(",ls_native_arguments ls_args LS_NATIVE_UNUSED")?;
        }
        self.text(")")
    }
    fn unit(&mut self, id: UnitId) -> Result<(), NativeError> {
        debug_assert!(self.active_regions.is_empty() && self.try_frames.is_empty());
        self.error_exit = false;
        self.return_exit = false;
        let unit = self.plan.program.unit(id).unwrap();
        let suspended = unit.suspension != Suspension::None;
        if suspended {
            self.suspension_begin(id)?;
        } else {
            self.signature(id)?;
            self.text(" {\n")?;
            self.temporary_declaration()?;
        }
        self.exception_regions.clear();
        for _ in &unit.regions {
            self.budget
                .push(AllocationClass::Scratch, &mut self.exception_regions, false)?;
        }
        if !suspended {
            self.control_declarations(id)?;
            self.iteration_declarations(id)?;
            if self.plan.needs_callable_runtime() {
                self.parameter_owners(id)?;
            }
            // Initialize sites are unique by plan validation. This visits only this
            // unit's operations, never all program cells for each function. A
            // declared local (`let x;`, R3) is declared here too.
            for operation in &unit.operations {
                self.budget.work(WorkKind::Render, 1)?;
                if let OperationKind::Initialize(cell) | OperationKind::Declare(cell) =
                    operation.kind
                {
                    if self.plan.global_cell(cell) {
                        continue;
                    }
                    if let ValueStorage::Value(ty) = self.plan.cell_storage(cell) {
                        if self.plan.boxed_cell(cell) {
                            if self.storage.stack_cell(cell) {
                                self.write(format_args!(
                                    "ls_box{0} ls_sb{0} = {{0}};\n",
                                    cell.index()
                                ))?;
                            }
                            self.write(format_args!(
                                "ls_box{} *ls_c{} = NULL;\n",
                                cell.index(),
                                cell.index()
                            ))?;
                        } else {
                            self.write(format_args!(
                                "{} ls_c{} LS_NATIVE_UNUSED{};\n",
                                ty,
                                cell.index(),
                                ty.empty_slot()
                            ))?;
                        }
                    }
                }
            }
            for operation in &unit.operations {
                if let OperationKind::Closure(body) = operation.kind {
                    if self.storage.borrowed(body)
                        && self.plan.units[body.index()].has_environment
                        && self.has_boxes(body)?
                    {
                        self.write(format_args!(
                            "ls_env{} ls_se{} = {{0}};\n",
                            body.index(),
                            operation.result.unwrap().index()
                        ))?;
                    }
                }
            }
            for (index, storage) in self.plan.units[id.index()]
                .values
                .iter()
                .copied()
                .enumerate()
            {
                self.budget.work(WorkKind::Render, 1)?;
                if let ValueStorage::Value(ty) = storage {
                    if ty != NativeType::Void {
                        self.write(format_args!(
                            "{} ls_v{index} LS_NATIVE_UNUSED{};\n",
                            ty,
                            ty.empty_slot()
                        ))?;
                    }
                }
            }
            // A callable read from a place when its call is prepared.
            for (call_index, target) in self.plan.units[id.index()].calls.iter().enumerate() {
                self.budget.work(WorkKind::Render, 1)?;
                if let PreparedTarget::Placed { signature, .. } = *target {
                    self.write(format_args!(
                        "ls_callable{signature} ls_pc{call_index} = {{0}};\n"
                    ))?;
                }
            }
        }
        // Every reference argument owns one ordered address temporary. Later
        // arguments can change the pointee value, never the selected location.
        for (call_index, call) in unit.calls.iter().enumerate() {
            for (position, argument) in unit.arguments(call.arguments).unwrap().iter().enumerate() {
                self.budget.work(WorkKind::Render, 1)?;
                if let CallArgument::Reference(place) = *argument {
                    let ty = self.plan.place_type(id, place);
                    self.write(format_args!("{ty} *ls_a{call_index}_{position};\n"))?;
                }
            }
        }
        // Static function symbols implement all roots' verified instantiation
        // prefixes before main starts evaluation. Only this module's suffix
        // executes here; its local scalar storage is never made global.
        let next = if unit.kind == UnitKind::ModuleInitialization {
            unit.instantiation_prefix as usize
        } else {
            0
        };
        self.push(Task::EnterRegion {
            region: unit.entry,
            next,
            enclosing_loop: None,
            destination: None,
        })?;
        while let Some(task) = self.stack.pop() {
            self.budget.work(WorkKind::Render, 1)?;
            match task {
                Task::EnterRegion {
                    region,
                    next,
                    enclosing_loop,
                    destination,
                } => {
                    if self.plan.needs_callable_runtime() {
                        self.region_owners(id, region)?;
                        self.budget.push(
                            AllocationClass::Scratch,
                            &mut self.active_regions,
                            region,
                        )?;
                    }
                    self.push(Task::Region {
                        region,
                        next,
                        enclosing_loop,
                        destination,
                    })?;
                }
                Task::Region {
                    region,
                    next,
                    enclosing_loop,
                    destination,
                } => {
                    if let Some(operation) =
                        unit.regions[region.index()].operations.get(next).copied()
                    {
                        self.push(Task::Region {
                            region,
                            next: next + 1,
                            enclosing_loop,
                            destination,
                        })?;
                        self.operation(id, operation, enclosing_loop)?;
                        if self.operation_can_raise(id, operation) {
                            self.check_exception(id)?;
                        }
                        self.clear_temporaries()?;
                    } else {
                        if let Some(destination) = destination {
                            let source = unit.regions[region.index()].result.unwrap();
                            self.operation = None;
                            self.copy_value(id, Destination::Value(destination), source)?;
                            if self.plan.conversion_can_raise(
                                self.plan
                                    .value_type(self.plan.units[id.index()].values[source.index()]),
                                self.plan.value_type(
                                    self.plan.units[id.index()].values[destination.index()],
                                ),
                            ) {
                                self.check_exception_region(region)?;
                            }
                            self.clear_temporaries()?;
                        }
                        self.finish_exception_region(id, region)?;
                        if self.plan.needs_callable_runtime() {
                            self.cleanup_region(id, region)?;
                            let completed = self.active_regions.pop();
                            debug_assert_eq!(completed, Some(region));
                        }
                        if suspended && self.generator_parameters(id) == Some(region) {
                            self.text("base->pc=SIZE_MAX;return;\nls_body:;\n")?;
                        }
                    }
                }
                Task::Text(text) => self.text(text)?,
                Task::ForOfBody {
                    operation,
                    item,
                    body,
                } => self.for_of_body(id, operation, item, body)?,
                Task::ForOfEnd(op) => self.for_of_end(id, op)?,
                Task::TryBodyEnd(op) => self.try_body_end(id, op)?,
                Task::TryCatchEnd(op) => self.try_catch_end(id, op)?,
                Task::TryFinallyEnd(op) => self.try_finally_end(id, op)?,
                Task::LoopTest {
                    operation,
                    condition,
                } => {
                    self.write(format_args!(
                        "if (!ls_v{}) goto ls_end{};\n",
                        condition.index(),
                        operation.index()
                    ))?;
                }
                Task::LoopUpdate(operation) => self.write(format_args!(
                    "ls_update{}: LS_NATIVE_UNUSED;\n",
                    operation.index()
                ))?,
                Task::LoopEnd(operation) => self.write(format_args!(
                    "goto ls_test{};\nls_end{}: ;\n",
                    operation.index(),
                    operation.index()
                ))?,
            }
        }
        debug_assert!(self.active_regions.is_empty());
        self.control_exits(id)?;
        self.text("}\n")?;
        if suspended {
            self.suspension_factory(id)?;
        }
        Ok(())
    }
    fn operation(
        &mut self,
        id: UnitId,
        op: OpId,
        enclosing_loop: Option<OpId>,
    ) -> Result<(), NativeError> {
        self.operation = Some(op);
        let unit = self.plan.program.unit(id).unwrap();
        let operation = &unit.operations[op.index()];
        let args = unit.operands(operation.operands).unwrap();
        let result = operation.result;
        let stored_result = result.filter(|value| matches!(self.plan.units[id.index()].values[value.index()], ValueStorage::Value(ty) if ty != NativeType::Void));
        if matches!(operation.kind, OperationKind::Allocate { .. }) {
            if let Some(value) = result {
                if self.static_allocation(id, value)? {
                    return Ok(());
                }
            }
        }
        match &operation.kind {
            OperationKind::Constant(value) => {
                let value_id = result.unwrap();
                let destination = Destination::Value(value_id);
                let to = self
                    .plan
                    .value_type(self.plan.units[id.index()].values[value_id.index()]);
                let from = match value {
                    Constant::Integer(_) => NativeType::I32,
                    Constant::Number(_) => NativeType::F64,
                    Constant::Boolean(_) => NativeType::Bool,
                    Constant::String(_) => NativeType::String,
                    Constant::Null => to,
                    _ => unreachable!("native plan rejects unsupported constants"),
                };
                // Shared folding can leave a primitive literal in a nullable
                // or union-typed slot. Preserve that slot's representation,
                // including ownership, just like an ordinary value transfer.
                let (prefix, suffix) = Self::conversion(from, to);
                self.assignment_start(id, destination, true)?;
                self.text(&prefix)?;
                match value {
                    Constant::Integer(value) => {
                        self.write(format_args!("ls_from_u32(UINT32_C({}))", *value as u32))?
                    }
                    Constant::Number(bits) => {
                        self.write(format_args!("ls_f64_bits(UINT64_C({bits}))"))?
                    }
                    Constant::Boolean(value) => self.text(if *value { "true" } else { "false" })?,
                    Constant::String(string) => {
                        let value = &self.plan.program.strings[string.index()];
                        if value.code_units().next().is_none() {
                            self.text("(ls_string){0}")?;
                        } else {
                            self.write(format_args!(
                                "(ls_string){{ls_s{0},sizeof ls_s{0}/sizeof *ls_s{0},NULL}}",
                                string.index(),
                            ))?;
                        }
                    }
                    Constant::Null => self.text("(ls_value){0}")?,
                    _ => unreachable!("native plan rejects unsupported constants"),
                }
                self.text(suffix)?;
                self.assignment_end(id, destination)?;
            }
            // `let x;`: the C local is declared at the function's start (see
            // `unit`); its first store gives it a value (R3).
            OperationKind::Declare(_) => {}
            OperationKind::Enum {
                declaration,
                operation,
            } => {
                if let Some(result) = stored_result {
                    self.enum_operation(id, result, *declaration, *operation, args)?;
                }
            }
            OperationKind::Initialize(cell) => {
                if self.plan.boxed_cell(*cell) {
                    self.write(format_args!("ls_box_initialize{0}(ls_c{0},", cell.index()))?;
                    let ty = self.plan.value_type(self.plan.cell_storage(*cell));
                    self.converted(id, args[0], ty)?;
                    self.text(");\n")?;
                } else if matches!(self.plan.cell_storage(*cell), ValueStorage::Value(_)) {
                    self.copy_value(id, Destination::Cell(*cell), args[0])?;
                    if self.plan.cells[cell.index()].global_guard {
                        self.write(format_args!("ls_ready{} = true;\n", cell.index()))?;
                    }
                }
            }
            OperationKind::Load(place) => {
                if let Some(result) = stored_result {
                    let destination = Destination::Value(result);
                    let from = self.plan.place_type(id, *place);
                    let to = self
                        .plan
                        .value_type(self.plan.units[id.index()].values[result.index()]);
                    // An optional read of a position: past the end is null.
                    if let (
                        PlaceRecipe::Element {
                            receiver,
                            index,
                            array,
                        },
                        NativeType::Dynamic(_),
                        false,
                    ) = (
                        self.plan.units[id.index()].places[place.index()].recipe,
                        to,
                        matches!(from, NativeType::Dynamic(_)),
                    ) {
                        self.assignment_start(id, destination, false)?;
                        self.write(format_args!(
                            "ls_array{array}_optional(ls_v{},ls_v{},&ls_temps)",
                            receiver.index(),
                            index.index()
                        ))?;
                        return self.assignment_end(id, destination);
                    }
                    let (prefix, suffix) = Self::conversion(from, to);
                    self.assignment_start(id, destination, false)?;
                    self.text(&prefix)?;
                    self.place(id, *place)?;
                    self.text(suffix)?;
                    self.assignment_end(id, destination)?;
                }
            }
            OperationKind::Store(place) => {
                if let PlaceRecipe::Member { receiver, .. } =
                    self.plan.units[id.index()].places[place.index()].recipe
                {
                    self.write(format_args!(
                        "if(!ls_native_mutable(ls_v{})) {{\n",
                        receiver.index()
                    ))?;
                    self.check_exception(id)?;
                    self.text("}\n")?;
                }
                let captured = match self.plan.units[id.index()].places[place.index()].recipe {
                    PlaceRecipe::Cell(cell)
                        if self.plan.boxed_cell(cell) && !self.plan.reference_parameter(cell) =>
                    {
                        Some(cell)
                    }
                    _ => None,
                };
                if let Some(cell) = captured {
                    self.write(format_args!("ls_box_initialize{}(", cell.index()))?;
                    self.box_pointer(id, cell)?;
                    self.text(",")?;
                    self.converted(
                        id,
                        args[0],
                        self.plan.value_type(self.plan.cell_storage(cell)),
                    )?;
                    self.text(");\n")?;
                } else if matches!(
                    self.plan.units[id.index()].places[place.index()].recipe,
                    PlaceRecipe::Field { .. }
                ) {
                    self.store_product_field(id, *place, args[0])?;
                } else if let PlaceRecipe::Record {
                    receiver,
                    key,
                    omit_absent,
                } = self.plan.units[id.index()].places[place.index()].recipe
                {
                    self.write(format_args!("ls_shape_set(ls_v{},", receiver.index()))?;
                    self.record_key(key)?;
                    self.text(",")?;
                    self.converted(id, args[0], NativeType::Dynamic(Tagged::ANY))?;
                    self.write(format_args!(",{omit_absent});\n"))?;
                } else if let PlaceRecipe::IndexedUnion {
                    receiver,
                    index: Some(index),
                    array,
                    kind,
                } = self.plan.units[id.index()].places[place.index()].recipe
                {
                    let (r, i) = (receiver.index(), index.index());
                    let element = self.plan.arrays[array];
                    self.write(format_args!(
                        "if (ls_v{r}.tag == LS_ARRAY) ls_array{array}_set((ls_array{array} *)ls_v{r}.as.o,ls_v{i},"
                    ))?;
                    self.converted(id, args[0], element)?;
                    self.write(format_args!(
                        ");\nelse ls_typed_set_{}(ls_value_to_typed({},ls_v{r}),ls_v{i},",
                        binary::kind_name(kind),
                        kind.bytes_per_element()
                    ))?;
                    self.converted(id, args[0], element)?;
                    self.text(");\n")?;
                } else if let PlaceRecipe::TypedElement {
                    receiver,
                    index,
                    kind,
                } = self.plan.units[id.index()].places[place.index()].recipe
                {
                    self.write(format_args!(
                        "ls_typed_set_{}(ls_v{},ls_v{},",
                        binary::kind_name(kind),
                        receiver.index(),
                        index.index()
                    ))?;
                    let element = if kind.element_is_float() {
                        NativeType::F64
                    } else {
                        NativeType::I32
                    };
                    self.converted(id, args[0], element)?;
                    self.text(");\n")?;
                } else if let PlaceRecipe::Element {
                    receiver,
                    index,
                    array,
                } = self.plan.units[id.index()].places[place.index()].recipe
                {
                    // Setting one past the end appends, as in JavaScript.
                    self.write(format_args!(
                        "ls_array{array}_set(ls_v{},ls_v{},",
                        receiver.index(),
                        index.index()
                    ))?;
                    self.converted(id, args[0], self.plan.arrays[array])?;
                    self.text(
                        ");
",
                    )?;
                } else {
                    self.copy_value(id, Destination::Place(*place), args[0])?;
                }
                if let PlaceRecipe::Cell(cell) =
                    self.plan.units[id.index()].places[place.index()].recipe
                {
                    if self.plan.cells[cell.index()].global_guard {
                        self.write(format_args!("ls_ready{} = true;\n", cell.index()))?;
                    }
                }
                if let Some(result) = stored_result {
                    self.copy_value(id, Destination::Value(result), args[0])?;
                }
            }
            OperationKind::Allocate {
                kind: AllocationKind::Record(keys),
                ..
            } => {
                let result = result.unwrap();
                self.assignment_start(id, Destination::Value(result), true)?;
                self.text("ls_record_new()")?;
                self.assignment_end(id, Destination::Value(result))?;
                for (&key, &value) in keys.iter().zip(args) {
                    self.write(format_args!("ls_record_set(ls_v{},", result.index()))?;
                    self.record_key(RecordKey::Literal(key))?;
                    self.text(",")?;
                    self.converted(id, value, NativeType::Dynamic(Tagged::ANY))?;
                    self.text(");\n")?;
                }
            }
            OperationKind::Allocate {
                kind: kind @ (AllocationKind::Array | AllocationKind::SpreadArray(_)),
                ..
            } => {
                let result = result.unwrap();
                let ValueStorage::Value(NativeType::Array(array)) =
                    self.plan.units[id.index()].values[result.index()]
                else {
                    unreachable!("native array allocation is a value")
                };
                self.write(format_args!(
                    "ls_array{array}_take(&(ls_v{}),ls_array{array}_new({}));\n",
                    result.index(),
                    args.len()
                ))?;
                for (index, &value) in args.iter().enumerate() {
                    if matches!(kind, AllocationKind::SpreadArray(flags) if flags[index]) {
                        let ValueStorage::Value(NativeType::Array(source)) =
                            self.plan.units[id.index()].values[value.index()]
                        else {
                            unreachable!("verified spread")
                        };
                        let (prefix, suffix) =
                            Self::conversion(self.plan.arrays[source], self.plan.arrays[array]);
                        self.write(format_args!("for(size_t ls_i=0;ls_i<ls_v{}->length;ls_i++) {{ ls_array{array}_push(ls_v{},{prefix}ls_array{source}_get(ls_v{},(int32_t)ls_i,&ls_temps){suffix}); ls_native_temporaries_clear(&ls_temps); }}\n",value.index(),result.index(),value.index()))?;
                    } else {
                        self.write(format_args!("ls_array{array}_push(ls_v{},", result.index()))?;
                        self.converted(id, value, self.plan.arrays[array])?;
                        self.text(");\n")?;
                    }
                }
            }
            OperationKind::Intrinsic(ResolvedIntrinsic::Property(intrinsic))
                if matches!(
                    intrinsic,
                    crate::primitive::Intrinsic::RegexSource
                        | crate::primitive::Intrinsic::RegexFlags
                        | crate::primitive::Intrinsic::RegexGlobal
                        | crate::primitive::Intrinsic::RegexIgnoreCase
                        | crate::primitive::Intrinsic::RegexMultiline
                        | crate::primitive::Intrinsic::RegexDotAll
                        | crate::primitive::Intrinsic::RegexSticky
                        | crate::primitive::Intrinsic::RegexUnicode
                ) =>
            {
                self.regex_property(id, result.unwrap(), args[0], *intrinsic)?;
            }
            OperationKind::Intrinsic(ResolvedIntrinsic::Property(intrinsic))
                if *intrinsic == crate::primitive::Intrinsic::BufferByteLength
                    || crate::typed_array::classify_typed_array_intrinsic(*intrinsic).is_some() =>
            {
                self.binary_property(id, result.unwrap(), args[0], *intrinsic)?;
            }
            OperationKind::Intrinsic(ResolvedIntrinsic::Property(
                crate::primitive::Intrinsic::MapSize | crate::primitive::Intrinsic::SetSize,
            )) => {
                self.write(format_args!(
                    "ls_v{} = ls_map_size(ls_v{});\n",
                    result.unwrap().index(),
                    args[0].index()
                ))?;
            }
            OperationKind::Intrinsic(ResolvedIntrinsic::Property(
                crate::primitive::Intrinsic::ArrayLength,
            )) => {
                self.write(format_args!(
                    "ls_v{} = (int32_t)ls_v{}->length;
",
                    result.unwrap().index(),
                    args[0].index()
                ))?;
            }
            OperationKind::Allocate {
                kind: AllocationKind::Instance { keys, .. } | AllocationKind::Object(keys),
                ..
            } if self.plan.units[id.index()].values[result.unwrap().index()]
                == ValueStorage::Value(NativeType::Shape) =>
            {
                self.allocate_shape(id, result.unwrap(), keys, args)?;
            }
            OperationKind::Allocate {
                kind: AllocationKind::Instance { .. },
                ..
            } => {
                let result = result.unwrap();
                let ValueStorage::Value(NativeType::Object(class)) =
                    self.plan.units[id.index()].values[result.index()]
                else {
                    unreachable!("native class instance is a value")
                };
                self.allocate_object(id, result, class, args)?;
            }
            OperationKind::Allocate {
                kind: AllocationKind::Struct(_),
                ..
            } => {
                let result = result.unwrap();
                let ValueStorage::Value(ty) = self.plan.units[id.index()].values[result.index()]
                else {
                    unreachable!("native struct allocation is a value")
                };
                self.assignment_start(id, Destination::Value(result), false)?;
                self.write(format_args!("({ty}){{"))?;
                if args.is_empty() {
                    self.text("0")?;
                }
                let NativeType::Struct(layout) = ty else {
                    unreachable!("native struct allocation has a struct layout")
                };
                let fields = self.plan.program.structs[layout].fields.clone();
                for (index, (value, field)) in args.iter().zip(fields).enumerate() {
                    if index != 0 {
                        self.text(",")?;
                    }
                    self.converted(id, *value, self.plan.field_type(field))?;
                }
                self.text("}")?;
                self.assignment_end(id, Destination::Value(result))?;
            }
            OperationKind::CopyValue => {
                if let Some(result) = stored_result {
                    self.copy_value(id, Destination::Value(result), args[0])?;
                }
            }
            OperationKind::IntBinary(kind) => {
                let result = result.unwrap().index();
                let left = args[0].index();
                let right = args[1].index();
                match kind {
                    IntBinary::Add | IntBinary::Subtract => {
                        let token = if *kind == IntBinary::Add { "+" } else { "-" };
                        self.write(format_args!("ls_v{result} = ls_from_u32((uint32_t)((uint32_t)ls_v{left} {token} (uint32_t)ls_v{right}));\n"))?;
                    }
                    _ => {
                        let helper = match kind {
                            IntBinary::Multiply => Helper::Multiply,
                            IntBinary::Divide => Helper::Divide,
                            IntBinary::Remainder => Helper::Remainder,
                            IntBinary::UnsignedShiftRight => Helper::UnsignedShiftRight,
                            _ => unreachable!(),
                        };
                        self.write(format_args!(
                            "ls_v{result} = {}(ls_v{left},ls_v{right});\n",
                            helper.name()
                        ))?;
                    }
                }
            }
            OperationKind::Binary(kind) => {
                self.binary(id, *kind, result.unwrap(), args[0], args[1])?;
            }
            OperationKind::Template => {
                let destination = Destination::Value(result.unwrap());
                self.assignment_start(id, destination, true)?;
                self.concatenation(id, args)?;
                self.assignment_end(id, destination)?;
            }
            OperationKind::Unary { op, integer } => {
                let result = result.unwrap().index();
                let value = args[0].index();
                match op {
                    UnaryOp::Not => self.write(format_args!("ls_v{result} = !ls_v{value};\n"))?,
                    UnaryOp::Neg if *integer => self.write(format_args!("ls_v{result} = ls_from_u32((uint32_t)(UINT32_C(0) - (uint32_t)ls_v{value}));\n"))?,
                    UnaryOp::Neg => self.write(format_args!("ls_v{result} = ls_f64(-(double)ls_v{value});\n"))?,
                }
            }
            OperationKind::Intrinsic(ResolvedIntrinsic::Property(
                crate::primitive::Intrinsic::StringLength,
            )) => {
                self.write(format_args!(
                    "ls_v{} = ls_string_length(ls_v{});\n",
                    result.unwrap().index(),
                    args[0].index()
                ))?;
            }
            OperationKind::Call(call) => self.call(id, *call, result)?,
            OperationKind::ConstructClass => {
                let result = result.unwrap();
                let ValueStorage::Value(NativeType::Object(class)) =
                    self.plan.units[id.index()].values[result.index()]
                else {
                    unreachable!("native class construction is an instance")
                };
                let identity = self.plan.program.classes[class].identity;
                let constructor = self
                    .plan
                    .constructor_unit(identity)
                    .expect("native plan admits the constructor");
                self.text("{\n")?;
                self.prepare_constructor_arguments(id, constructor, &args[1..])?;
                self.allocate_empty_object(id, result, class)?;
                self.write(format_args!(
                    "ls_fn{}(ls_v{}",
                    constructor.index(),
                    result.index()
                ))?;
                self.constructor_call_arguments(id, constructor, &args[1..])?;
                self.text("}\n")?;
            }
            OperationKind::SuperConstruct => {
                let data = self.plan.program.unit(id).unwrap();
                let base = data
                    .constructor_of
                    .and_then(|class| self.plan.program.class(class))
                    .and_then(|class| class.base)
                    .expect("native plan admits the base");
                let constructor = self
                    .plan
                    .constructor_unit(base)
                    .expect("native plan admits the base constructor");
                let instance = data.parameters[0];
                self.text("{\n")?;
                self.prepare_constructor_arguments(id, constructor, args)?;
                self.write(format_args!("ls_fn{}(", constructor.index()))?;
                self.cell_place(id, instance)?;
                self.constructor_call_arguments(id, constructor, args)?;
                self.text("}\n")?;
            }
            OperationKind::ClosedClassTest(identity) => {
                let class = self
                    .plan
                    .program
                    .class_index(*identity)
                    .expect("checked closed class identity");
                self.class_type_test(id, result.unwrap(), args[0], class)?;
            }
            OperationKind::TypeTest(target)
                if super::schema::is_shape(
                    self.plan.program,
                    &self.plan.program.types[target.index()],
                ) =>
            {
                self.shape_test(id, result.unwrap(), args[0], *target)?;
            }
            OperationKind::TypeTest(target) => {
                if let crate::check::Type::Class(declaration) =
                    &self.plan.program.types[target.index()]
                {
                    let class = self
                        .plan
                        .program
                        .class_index(declaration.identity)
                        .expect("native plan admits class type tests");
                    self.class_type_test(id, result.unwrap(), args[0], class)?;
                } else {
                    let test = crate::primitive::runtime_type_test(
                        &self.plan.program.types[target.index()],
                    )
                    .expect("native plan admits runtime type tests");
                    self.type_test(id, result.unwrap(), args[0], test)?;
                }
            }
            OperationKind::IsUndefined { parameter, nullish } => {
                let result = result.unwrap().index();
                if let Some(position) = parameter {
                    self.write(format_args!("ls_v{result} = ls_args.count <= {position} || (ls_args.absent && ls_args.absent[{position}]);\n"))?;
                    return Ok(());
                }
                match self.plan.units[id.index()].values[args[0].index()] {
                    ValueStorage::Value(NativeType::Dynamic(_)) if *nullish => self.write(
                        format_args!("ls_v{result} = ls_v{}.tag == LS_NULL;\n", args[0].index()),
                    )?,
                    ValueStorage::Value(NativeType::Callable(_)) => self.write(format_args!(
                        "ls_v{result} = ls_v{}.code == NULL;\n",
                        args[0].index()
                    ))?,
                    _ => self.write(format_args!("ls_v{result} = false;\n"))?,
                }
            }
            OperationKind::PrepareReference { call, position } => {
                let CallArgument::Reference(place) =
                    unit.arguments(unit.calls[call.index()].arguments).unwrap()[*position as usize]
                else {
                    unreachable!("verified native reference preparation")
                };
                self.write(format_args!("ls_a{}_{} = &(", call.index(), position))?;
                self.place(id, place)?;
                self.text(");\n")?;
            }
            // The native plan proves initialization and static addressability
            // at this exact schedule position. No leaf read/coercion is needed.
            OperationKind::CheckPlace(place) => {
                if let PlaceRecipe::Field { base, .. } =
                    self.plan.units[id.index()].places[place.index()].recipe
                {
                    self.text("(void)(")?;
                    self.place(id, base)?;
                    self.text(");\n")?;
                }
            }
            OperationKind::PrepareCall(call) => {
                // An argument may replace the stored callable: hold our own.
                if let PreparedTarget::Placed { place, signature } =
                    self.plan.units[id.index()].calls[call.index()]
                {
                    self.write(format_args!(
                        "ls_callable{signature}_copy(&ls_pc{},",
                        call.index()
                    ))?;
                    self.place(id, place)?;
                    self.text(");\n")?;
                }
            }
            OperationKind::Closure(body) => {
                if let Some(result) = stored_result {
                    self.create_closure(id, *body, result)?;
                }
            }
            OperationKind::Block(region) => self.region(*region, enclosing_loop)?,
            OperationKind::If { yes, no } => {
                self.write(format_args!("if (ls_v{}) {{\n", args[0].index()))?;
                self.push(Task::Text("}\n"))?;
                if let Some(no) = no {
                    self.region(*no, enclosing_loop)?;
                    self.push(Task::Text("} else {\n"))?;
                }
                self.region(*yes, enclosing_loop)?;
            }
            OperationKind::Select { yes, no } => {
                let destination = result.unwrap();
                self.write(format_args!("if (ls_v{}) {{\n", args[0].index()))?;
                self.push(Task::Text("}\n"))?;
                self.region_result(*no, enclosing_loop, Some(destination))?;
                self.push(Task::Text("} else {\n"))?;
                self.region_result(*yes, enclosing_loop, Some(destination))?;
            }
            OperationKind::ShortCircuit {
                kind: ShortCircuit::Nullish,
                right,
            } => {
                let destination = result.unwrap();
                self.write(format_args!(
                    "if (ls_v{}.tag != LS_NULL) {{\n",
                    args[0].index()
                ))?;
                self.copy_value(id, Destination::Value(destination), args[0])?;
                self.text("} else {\n")?;
                self.push(Task::Text("}\n"))?;
                self.region_result(*right, enclosing_loop, Some(destination))?;
            }
            OperationKind::ShortCircuit { kind, right } => {
                let destination = result.unwrap();
                self.write(format_args!(
                    "ls_v{} = ls_v{};\nif ({}ls_v{}) {{\n",
                    destination.index(),
                    args[0].index(),
                    if *kind == ShortCircuit::BooleanOr {
                        "!"
                    } else {
                        ""
                    },
                    args[0].index()
                ))?;
                self.push(Task::Text("}\n"))?;
                self.region_result(*right, enclosing_loop, Some(destination))?;
            }
            OperationKind::Loop { test, body, update } => {
                self.write(format_args!("ls_test{}: ;\n", op.index()))?;
                self.push(Task::LoopEnd(op))?;
                self.region(*update, Some(op))?;
                self.push(Task::LoopUpdate(op))?;
                self.region(*body, Some(op))?;
                if let Some(condition) = unit.regions[test.index()].result {
                    self.push(Task::LoopTest {
                        operation: op,
                        condition,
                    })?;
                }
                self.region(*test, Some(op))?;
            }
            OperationKind::ForOf { item, body } => self.for_of(id, op, *item, *body, args[0])?,
            OperationKind::Await => self.await_value(id, op, args[0], result.unwrap())?,
            OperationKind::Yield { delegate } => self.yield_value(id, op, args[0], *delegate)?,
            OperationKind::Try {
                body,
                catch,
                finally,
            } => self.start_try(id, op, *body, *catch, *finally, enclosing_loop)?,
            OperationKind::Throw => {
                self.text("ls_native_throw(")?;
                self.converted(id, args[0], NativeType::Dynamic(Tagged::ANY))?;
                self.text(");\n")?;
                self.complete(id, Completion::Throw)?;
            }
            OperationKind::Return
                if !self.try_frames.is_empty()
                    || unit.suspension != Suspension::None
                    || !self.plan.units[id.index()].iterators.is_empty() =>
            {
                self.defer_return(id, args.first().copied())?
            }
            OperationKind::Return if self.plan.needs_callable_runtime() => {
                self.return_value(id, args.first().copied())?;
            }
            OperationKind::Return => {
                if self.plan.units[id.index()].return_type == NativeType::Void {
                    self.text("return;\n")?;
                } else if let Some(value) = args.first() {
                    self.write(format_args!("return ls_v{};\n", value.index()))?;
                } else {
                    self.text("return;\n")?;
                }
            }
            OperationKind::Break | OperationKind::Continue => {
                let enclosing = enclosing_loop.expect("verified loop completion");
                self.complete(
                    id,
                    if matches!(operation.kind, OperationKind::Break) {
                        Completion::Break(enclosing)
                    } else {
                        Completion::Continue(enclosing)
                    },
                )?;
            }
            _ => unreachable!("native plan validates every supported recipe before emission"),
        }
        Ok(())
    }
    /// Emit the chosen root plus field slots without recursive formatting or
    /// cloning complete paths for every projection. Operand effects already
    /// occurred in source order before this scheduled load/store.
    fn place(&mut self, unit: UnitId, mut place: PlaceId) -> Result<(), NativeError> {
        debug_assert!(self.field_path.is_empty());
        loop {
            self.budget.work(WorkKind::Render, 1)?;
            match self.plan.units[unit.index()].places[place.index()].recipe {
                PlaceRecipe::Cell(cell) => {
                    self.cell_place(unit, cell)?;
                    break;
                }
                PlaceRecipe::Value(value) => {
                    self.write(format_args!("ls_v{}", value.index()))?;
                    break;
                }
                PlaceRecipe::Record { receiver, key, .. } => {
                    self.write(format_args!("ls_record_get(ls_v{},", receiver.index()))?;
                    self.record_key(key)?;
                    self.text(")")?;
                    break;
                }
                PlaceRecipe::TaskMethod { .. } => {
                    unreachable!("task methods are only prepared call targets")
                }
                PlaceRecipe::RegexLastIndex { receiver } => {
                    self.write(format_args!(
                        "((ls_regex *)ls_v{})->last_index",
                        receiver.index()
                    ))?;
                    break;
                }
                PlaceRecipe::Member {
                    receiver,
                    class,
                    slot,
                } => {
                    self.write(format_args!(
                        "((ls_object{class} *)ls_v{})->ls_m{slot}",
                        receiver.index()
                    ))?;
                    break;
                }
                // An element read by value; stores use `set` instead.
                PlaceRecipe::IndexedUnion {
                    receiver,
                    index,
                    array,
                    kind,
                } => {
                    let r = receiver.index();
                    match index {
                        Some(index) => self.write(format_args!(
                            "(ls_v{r}.tag == LS_ARRAY ? ls_array{array}_get((ls_array{array} *)ls_v{r}.as.o,ls_v{i},&ls_temps) : ls_typed_get_{}(ls_value_to_typed({},ls_v{r}),ls_v{i}))",
                            binary::kind_name(kind), kind.bytes_per_element(),
                            i = index.index()
                        ))?,
                        None => self.write(format_args!(
                            "(ls_v{r}.tag == LS_ARRAY ? ls_array_length((ls_array{array} *)ls_v{r}.as.o) : ls_typed_length(ls_value_to_typed({},ls_v{r})))",kind.bytes_per_element()
                        ))?,
                    }
                    break;
                }
                PlaceRecipe::StringElement { receiver, index } => {
                    self.write(format_args!(
                        "ls_string_index(ls_v{},ls_v{})",
                        receiver.index(),
                        index.index()
                    ))?;
                    break;
                }
                PlaceRecipe::TypedElement {
                    receiver,
                    index,
                    kind,
                } => {
                    self.write(format_args!(
                        "ls_typed_get_{}(ls_v{},ls_v{})",
                        binary::kind_name(kind),
                        receiver.index(),
                        index.index()
                    ))?;
                    break;
                }
                PlaceRecipe::Element {
                    receiver,
                    index,
                    array,
                } => {
                    self.write(format_args!(
                        "ls_array{array}_get(ls_v{},ls_v{},&ls_temps)",
                        receiver.index(),
                        index.index()
                    ))?;
                    break;
                }
                PlaceRecipe::Field { base, slot, unbox } => {
                    if let Some(index) = unbox {
                        self.write(format_args!("ls_value_to_t{index}("))?;
                    }
                    self.budget.push(
                        AllocationClass::Scratch,
                        &mut self.field_path,
                        (slot, unbox),
                    )?;
                    place = base;
                }
            }
        }
        while let Some((slot, unbox)) = self.field_path.pop() {
            if unbox.is_some() {
                self.text(")")?;
            }
            self.write(format_args!(".ls_f{slot}"))?;
        }
        Ok(())
    }

    fn binary(
        &mut self,
        unit: UnitId,
        kind: BinaryOp,
        result: ValueId,
        left: ValueId,
        right: ValueId,
    ) -> Result<(), NativeError> {
        if self.string_binary(unit, kind, result, left, right)? {
            return Ok(());
        }
        let values = &self.plan.units[unit.index()].values;
        if matches!(kind, BinaryOp::Eq | BinaryOp::NotEq)
            && [left, right].iter().any(|value| {
                matches!(
                    values[value.index()],
                    ValueStorage::Value(NativeType::Dynamic(_))
                )
            })
        {
            self.write(format_args!(
                "ls_v{} = {}ls_value_equal(",
                result.index(),
                if kind == BinaryOp::NotEq { "!" } else { "" }
            ))?;
            self.converted(unit, left, NativeType::Dynamic(Tagged::ANY))?;
            self.text(",")?;
            self.converted(unit, right, NativeType::Dynamic(Tagged::ANY))?;
            return self.text(");\n");
        }
        if matches!(kind, BinaryOp::Eq | BinaryOp::NotEq)
            && matches!(
                self.plan
                    .value_type(self.plan.units[unit.index()].values[left.index()]),
                NativeType::Callable(_)
            )
        {
            self.write(format_args!("ls_v{} = (", result.index()))?;
            self.value(unit, left)?;
            self.text(").identity ")?;
            self.text(if kind == BinaryOp::Eq { "== (" } else { "!= (" })?;
            self.value(unit, right)?;
            return self.text(").identity;\n");
        }
        // A bitwise operand stored as a double converts with ToInt32 (R11).
        let int32 = [left, right].map(|value| {
            if matches!(values[value.index()], ValueStorage::Value(NativeType::F64)) {
                format!("ls_to_i32(ls_v{})", value.index())
            } else {
                format!("ls_v{}", value.index())
            }
        });
        let (result, left, right) = (result.index(), left.index(), right.index());
        let token = match kind {
            BinaryOp::Add => "+",
            BinaryOp::Sub => "-",
            BinaryOp::Mul => "*",
            BinaryOp::Div => "/",
            BinaryOp::BitAnd => "&",
            BinaryOp::BitOr => "|",
            BinaryOp::Xor => "^",
            BinaryOp::Eq => "==",
            BinaryOp::NotEq => "!=",
            BinaryOp::Less => "<",
            BinaryOp::LessEq => "<=",
            BinaryOp::Greater => ">",
            BinaryOp::GreaterEq => ">=",
            BinaryOp::ShiftLeft | BinaryOp::ShiftRight | BinaryOp::UnsignedShiftRight => {
                let helper = match kind {
                    BinaryOp::ShiftLeft => Helper::ShiftLeft,
                    BinaryOp::ShiftRight => Helper::ShiftRight,
                    _ => Helper::UnsignedShiftRight,
                };
                return self.write(format_args!(
                    "ls_v{result} = {}({},{});\n",
                    helper.name(),
                    int32[0],
                    int32[1]
                ));
            }
            BinaryOp::Mod => {
                return self.write(format_args!(
                    "ls_v{result} = ls_f64(fmod((double)ls_v{left},(double)ls_v{right}));\n"
                ));
            }
            _ => unreachable!("native plan supported binary recipe"),
        };
        match kind {
            BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div => {
                self.write(format_args!(
                    "ls_v{result} = ls_f64((double)ls_v{left} {token} (double)ls_v{right});\n"
                ))
            }
            BinaryOp::BitAnd | BinaryOp::BitOr | BinaryOp::Xor => self.write(format_args!(
                "ls_v{result} = ls_from_u32((uint32_t){} {token} (uint32_t){});\n",
                int32[0], int32[1]
            )),
            _ => self.write(format_args!(
                "ls_v{result} = ls_v{left} {token} ls_v{right};\n"
            )),
        }
    }
    fn prepare_constructor_arguments(
        &mut self,
        unit: UnitId,
        constructor: UnitId,
        args: &[ValueId],
    ) -> Result<(), NativeError> {
        let signature = self.plan.signature_for_unit(constructor);
        let mut checked = false;
        for (index, &value) in args.iter().enumerate() {
            let to = self.plan.signatures[signature].parameters[index + 1];
            checked |= self.plan.conversion_can_raise(
                self.plan
                    .value_type(self.plan.units[unit.index()].values[value.index()]),
                to,
            );
            self.write(format_args!("{to} ls_ctor_argument{index} = "))?;
            self.converted_argument(unit, value, signature, index + 1)?;
            self.text(";\n")?;
        }
        if checked {
            self.check_exception(unit)?;
        }
        Ok(())
    }
    /// Presence remains separate from already converted physical arguments.
    fn constructor_call_arguments(
        &mut self,
        unit: UnitId,
        constructor: UnitId,
        args: &[ValueId],
    ) -> Result<(), NativeError> {
        let signature = self.plan.signature_for_unit(constructor);
        let parameters = self.plan.signatures[signature].parameters.clone();
        for index in 0..args.len() {
            self.budget.work(WorkKind::Render, 1)?;
            self.write(format_args!(",ls_ctor_argument{index}"))?;
        }
        for parameter in &parameters[args.len() + 1..] {
            self.write(format_args!(",({parameter}){{0}}"))?;
        }
        if self.plan.signatures[signature].has_optional() {
            let mut missing = vec!["false".to_owned()];
            for (index, value) in args.iter().enumerate() {
                let ty = self
                    .plan
                    .value_type(self.plan.units[unit.index()].values[value.index()]);
                missing.push(
                    if self.plan.signatures[signature].source.params[index + 1].optional {
                        self.absent_argument(&format!("ls_v{}", value.index()), ty)
                    } else {
                        "false".to_owned()
                    },
                );
            }
            self.argument_presence(args.len() + 1, &missing)?;
        }
        self.text(
            ");
",
        )
    }
    fn call(
        &mut self,
        unit: UnitId,
        call: CallId,
        result: Option<ValueId>,
    ) -> Result<(), NativeError> {
        let data = self.plan.program.unit(unit).unwrap();
        let args = data.arguments(data.calls[call.index()].arguments).unwrap();
        let target = self.plan.units[unit.index()].calls[call.index()];
        if matches!(
            target,
            PreparedTarget::TaskBuiltin(_) | PreparedTarget::TaskMethod { .. }
        ) {
            return self.task_call(unit, call, result.unwrap(), target);
        }
        if let PreparedTarget::RecordBuiltin(builtin) = target {
            return self.record_builtin(unit, call, result.unwrap(), builtin);
        }
        if let PreparedTarget::Assume = target {
            let CallArgument::Value(value) = args[0] else {
                unreachable!("native checked views take a value")
            };
            let destination = Destination::Value(result.unwrap());
            let actual = self.plan.units[unit.index()].values[value.index()];
            let from = self.plan.value_type(actual);
            let to = self.destination_type(unit, destination);
            if !self.plan.compatible(ValueStorage::Value(to), actual)
                && !self.plan.callable_view(from, to)
                && !matches!((from, to), (NativeType::Object(_), NativeType::Object(_)))
            {
                let (prefix, suffix) = Self::conversion(NativeType::Dynamic(Tagged::ANY), to);
                self.assignment_start(unit, destination, false)?;
                self.text(&prefix)?;
                self.converted(unit, value, NativeType::Dynamic(Tagged::ANY))?;
                self.text(suffix)?;
                return self.assignment_end(unit, destination);
            }
            return self.copy_value(unit, destination, value);
        }
        if let PreparedTarget::Print = target {
            let CallArgument::Value(value) = args[0] else {
                unreachable!("native Print takes a value")
            };
            match self.plan.units[unit.index()].values[value.index()] {
                ValueStorage::Value(NativeType::I32) => self.write(format_args!(
                    "printf(\"%ld\\n\",(long)ls_v{});\n",
                    value.index()
                ))?,
                ValueStorage::Value(NativeType::Bool) => self.write(format_args!(
                    "puts(ls_v{} ? \"true\" : \"false\");\n",
                    value.index()
                ))?,
                ValueStorage::Value(NativeType::F64) => {
                    self.write(format_args!("ls_print_number(ls_v{});\n", value.index()))?
                }
                ValueStorage::Value(NativeType::String) => {
                    self.write(format_args!("ls_print_string(ls_v{});\n", value.index()))?
                }
                ValueStorage::Value(NativeType::Dynamic(_)) => {
                    self.write(format_args!("ls_print_value(ls_v{});\n", value.index()))?
                }
                _ => unreachable!("native plan print contract"),
            }
            return Ok(());
        }
        if let PreparedTarget::ArrayMethod {
            receiver,
            array,
            method,
        } = target
        {
            return self.array_method(unit, call, result, receiver, array, method);
        }
        if let PreparedTarget::ScalarMethod { receiver, method } = target {
            return self.scalar_method(unit, call, result, receiver, method);
        }
        if let PreparedTarget::Construct(intrinsic) = target {
            if intrinsic == crate::primitive::Intrinsic::RegexNew {
                return self.construct_regex(unit, call, result.unwrap());
            }
            if matches!(
                intrinsic,
                crate::primitive::Intrinsic::MapNew
                    | crate::primitive::Intrinsic::SetNew
                    | crate::primitive::Intrinsic::SymbolNew
            ) {
                return self.construct(unit, result.unwrap(), intrinsic);
            }
            return self.construct_binary(unit, call, result.unwrap(), intrinsic);
        }
        if let PreparedTarget::BinaryMethod { receiver, method } = target {
            return self.binary_method(unit, call, result.unwrap(), receiver, method);
        }
        if let PreparedTarget::CollectionMethod { receiver, method } = target {
            return self.collection_method(unit, call, result.unwrap(), receiver, method);
        }
        let checked_callable = match target {
            PreparedTarget::Callable { callee, .. } => Some(format!("ls_v{}", callee.index())),
            PreparedTarget::Placed { .. } => Some(format!("ls_pc{}", call.index())),
            _ => None,
        };
        if let Some(name) = checked_callable {
            self.write(format_args!("if (!{name}.code) ls_native_raise_error(\"TypeError\",\"value is not callable\");\n"))?;
            self.check_exception(unit)?;
        }
        let storage = result.map(|value| self.plan.units[unit.index()].values[value.index()]);
        // What the callee produces and what each of its parameters takes.
        let signature = match target {
            PreparedTarget::Function(function) => Some(self.plan.signature_for_unit(function)),
            PreparedTarget::Callable { signature, .. }
            | PreparedTarget::Placed { signature, .. }
            | PreparedTarget::Host { signature, .. } => Some(signature),
            _ => None,
        };
        let produced = match target {
            PreparedTarget::ArrayPop { array, .. } => Some(self.plan.arrays[array]),
            _ => signature.map(|signature| self.plan.signatures[signature].result),
        };
        let product_result = match (produced, storage) {
            (Some(from), Some(ValueStorage::Value(to))) if to != NativeType::Void && from != to => {
                Some((from, to))
            }
            _ => None,
        };
        let (prefix, suffix) = match (produced, storage) {
            (Some(from), Some(ValueStorage::Value(to))) if to != NativeType::Void => {
                Self::conversion(from, to)
            }
            _ => (String::new(), ""),
        };
        let parameter_type = |plan: &NativePlan<'_, '_>, index: usize| match target {
            PreparedTarget::ArrayPush { array, .. } => Some(plan.arrays[array]),
            _ => signature.map(|signature| plan.signatures[signature].parameters[index]),
        };
        // Complete checked conversions before invoking user code. A failing
        // typed view must never call the callee with an inert error sentinel.
        self.text("{\n")?;
        for (index, argument) in args.iter().enumerate() {
            if let (CallArgument::Value(value), Some(parameter)) =
                (*argument, parameter_type(self.plan, index))
            {
                self.write(format_args!("{parameter} ls_argument{index} = "))?;
                if let Some(signature) =
                    signature.filter(|_| !matches!(target, PreparedTarget::Host { .. }))
                {
                    self.converted_argument(unit, value, signature, index)?;
                } else {
                    self.converted(unit, value, parameter)?;
                }
                self.text(";\n")?;
            }
        }
        if args
            .iter()
            .enumerate()
            .any(|(i, arg)| match (arg, parameter_type(self.plan, i)) {
                (CallArgument::Value(value), Some(to)) => self.plan.conversion_can_raise(
                    self.plan
                        .value_type(self.plan.units[unit.index()].values[value.index()]),
                    to,
                ),
                _ => false,
            })
        {
            self.check_exception(unit)?;
        }
        if let Some((from, _)) = product_result {
            self.write(format_args!("{{\n{from} ls_call_result = "))?;
        } else {
            if let Some(ValueStorage::Value(ty)) = storage {
                if ty != NativeType::Void {
                    self.assignment_start(unit, Destination::Value(result.unwrap()), true)?;
                }
            }
            self.text(&prefix)?;
        }
        let floating = produced.unwrap_or(match storage {
            Some(ValueStorage::Value(ty)) => ty,
            _ => NativeType::Void,
        }) == NativeType::F64;
        if floating {
            self.text("ls_f64(")?;
        }
        let leading_argument = match target {
            PreparedTarget::Function(unit) => {
                self.write(format_args!("ls_fn{}(", unit.index()))?;
                false
            }
            PreparedTarget::Placed { .. } => {
                self.write(format_args!(
                    "ls_pc{0}.code(ls_pc{0}.environment",
                    call.index()
                ))?;
                true
            }
            PreparedTarget::Callable { callee, .. } => {
                self.write(format_args!(
                    "ls_v{0}.code(ls_v{0}.environment",
                    callee.index()
                ))?;
                // The owning SSA receiver was frozen before later arguments.
                // A public host invocation acquires its own protective owner.
                true
            }
            PreparedTarget::Host { binding, .. } => {
                self.write(format_args!(
                    "{}(",
                    self.plan.hosts.bindings[binding].link_name
                ))?;
                false
            }
            PreparedTarget::MathImul => {
                self.text("ls_imul(")?;
                false
            }
            PreparedTarget::CodeUnitAt { receiver } => {
                self.write(format_args!("ls_code_unit_at(ls_v{}", receiver.index()))?;
                true
            }
            PreparedTarget::CharCodeAt { receiver } => {
                self.write(format_args!("ls_char_code_at(ls_v{}", receiver.index()))?;
                true
            }
            PreparedTarget::CharCodeAtNumber { receiver } => {
                self.write(format_args!(
                    "ls_char_code_at_number(ls_v{}",
                    receiver.index()
                ))?;
                true
            }
            PreparedTarget::CharAt { receiver } => {
                self.write(format_args!("ls_char_at(ls_v{}", receiver.index()))?;
                true
            }
            PreparedTarget::ArrayPush { receiver, array } => {
                self.write(format_args!(
                    "ls_array{array}_push(ls_v{}",
                    receiver.index()
                ))?;
                true
            }
            PreparedTarget::ArrayPop { receiver, array } => {
                self.write(format_args!("ls_array{array}_pop(ls_v{}", receiver.index()))?;
                true
            }
            PreparedTarget::Print
            | PreparedTarget::RecordBuiltin(_)
            | PreparedTarget::TaskBuiltin(_)
            | PreparedTarget::TaskMethod { .. }
            | PreparedTarget::Assume
            | PreparedTarget::ArrayMethod { .. }
            | PreparedTarget::ScalarMethod { .. }
            | PreparedTarget::Construct(_)
            | PreparedTarget::BinaryMethod { .. }
            | PreparedTarget::CollectionMethod { .. } => unreachable!(),
        };
        for (index, value) in args.iter().enumerate() {
            if index != 0 || leading_argument {
                self.text(",")?;
            }
            let parameter = parameter_type(self.plan, index);
            match *value {
                CallArgument::Value(value) => match parameter {
                    Some(_) => self.write(format_args!("ls_argument{index}"))?,
                    None => self.value(unit, value)?,
                },
                CallArgument::Reference(_) => {
                    self.write(format_args!("ls_a{}_{}", call.index(), index))?
                }
                CallArgument::Spread(_) => unreachable!("the native plan refuses spread arguments"),
            }
        }
        // Omitted physical slots are inert sentinels. The presence descriptor
        // makes the selected callee evaluate its own source default.
        if let (Some(signature), false) = (signature, matches!(target, PreparedTarget::Host { .. }))
        {
            let parameters = self.plan.signatures[signature].parameters.len();
            for position in args.len()..parameters {
                if position != 0 || leading_argument {
                    self.text(",")?;
                }
                self.write(format_args!(
                    "({}){{0}}",
                    self.plan.signatures[signature].parameters[position]
                ))?;
            }
        }
        if let Some(signature) =
            signature.filter(|_| !matches!(target, PreparedTarget::Host { .. }))
        {
            if self.plan.signatures[signature].has_optional() {
                let missing = args
                    .iter()
                    .enumerate()
                    .map(|(index, argument)| match argument {
                        CallArgument::Value(value)
                            if self.plan.signatures[signature].source.params[index].optional =>
                        {
                            self.absent_argument(
                                &format!("ls_v{}", value.index()),
                                self.plan.value_type(
                                    self.plan.units[unit.index()].values[value.index()],
                                ),
                            )
                        }
                        _ => "false".to_owned(),
                    })
                    .collect::<Vec<_>>();
                self.argument_presence(args.len(), &missing)?;
            }
        }
        if floating {
            self.text(")")?;
        }
        self.text(")")?;
        if let Some((from, to)) = product_result {
            self.text(";\nif (!ls_native_raised) {\n")?;
            self.assignment_start(unit, Destination::Value(result.unwrap()), false)?;
            self.write(format_args!("{prefix}ls_call_result{suffix}"))?;
            self.assignment_end(unit, Destination::Value(result.unwrap()))?;
            // Make the failed path explicit to C definite-assignment analysis.
            // This sentinel is ignored while status is set; it is not a
            // source-language default or a successful call result.
            self.text("} else {\n")?;
            self.assignment_start(unit, Destination::Value(result.unwrap()), true)?;
            self.write(format_args!("({to}){{0}}"))?;
            self.assignment_end(unit, Destination::Value(result.unwrap()))?;
            self.text("}\n")?;
            if let Some(drop) = from.release("ls_call_result") {
                self.text(&drop)?;
            }
            self.text("}\n")?;
        } else {
            self.text(suffix)?;
            let mut ended = false;
            if let Some(ValueStorage::Value(ty)) = storage {
                if ty != NativeType::Void {
                    self.assignment_end(unit, Destination::Value(result.unwrap()))?;
                    ended = true;
                }
            }
            if !ended {
                self.text(";\n")?;
            }
        }
        if let PreparedTarget::Placed { signature, .. } = target {
            self.write(format_args!(
                "ls_callable{signature}_clear(&ls_pc{});\n",
                call.index()
            ))?;
        }
        self.text("}\n")?;
        Ok(())
    }
}
