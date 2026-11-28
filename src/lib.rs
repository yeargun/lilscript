pub(crate) mod admission_parse;
mod admission_replay;
mod arena_budget;
pub mod ast;
pub mod ast_walk;
pub mod build;
mod cache_identity;
pub(crate) mod catalog;
pub mod check;
pub mod compilation_contract;
pub mod compilation_policy;
#[cfg(test)]
mod compilation_policy_evidence_tests;
pub mod compression;
pub mod config;
pub mod diagnostics;
pub mod dts;
pub mod formatter;
mod host_modules;
mod identifier_names;
pub mod interpreter;
pub mod js;
/// Compatibility view of the catalog's host-property inventory.
pub mod js_platform {
    pub use crate::catalog::host_properties::{is_host_property, HOST_PROPERTY_NAMES};
}
mod js_regex;
mod js_string;
pub mod js_syntax_target;
pub mod lexer;
pub mod lint;
pub mod literal;
pub mod module;
pub mod native_capabilities;
mod native_providers;
mod native_symbols;
pub mod native_toolchain;
#[cfg(test)]
mod no_library_knowledge_tests;
mod output_budget;
pub mod package;
pub mod parser;
pub mod primitive;
pub mod program;
pub mod representation;
pub(crate) mod scalar_transfer;
#[cfg(test)]
mod scalar_transfer_tests;
pub(crate) mod schedule;
pub mod span;
mod stable_hash;
mod text_measure;
pub mod timing;
pub mod typed_array;

pub use build::{
    build_inputs, check_entries_for_target, check_path, check_source, check_source_for_target,
    compile_entries, compile_path, compile_source, configured_entries, with_checked_entries,
    with_checked_graph, with_checked_path, with_checked_program, with_checked_source, BuildInputs,
    CheckedProgram, CheckedSourceSession, ChunkExtension, FinishedSourceSession, GraphSession,
    GraphSessionStats, OutputPolicies, ServiceCompilation, ServiceError, ServiceJavaScript,
    ServiceJavaScriptBatch, ServiceOptions, ServiceOutput, ServiceTarget,
};
pub use check::{analyze, CheckError, CheckedModule, Type};
pub use compilation_contract::{
    JavaScriptAbiContract, JavaScriptCompilationContract, JavaScriptEffectPolicy,
    JavaScriptExecution, JavaScriptUnsafeAssumptions, JavaScriptWorld,
};
pub use diagnostics::{
    render_diagnostic, render_message_diagnostic, render_module_diagnostic, render_service_error,
    SourceDiagnostic,
};
pub use interpreter::{
    interpret_program, interpret_program_with_limits, InterpretError, InterpreterLimits,
};
pub use js::manifest::{manifest_v3, ManifestFile, ManifestOutput};
pub use lint::{
    lint_checked, lint_checked_with_providers, lint_path_with_providers, LintProviderDiagnostic,
    LintRuleContext, LintRuleProvider, WebRuleProvider,
};
pub use module::ModuleError;
pub use parser::{parse_source, ParseError, Parser};

pub(crate) mod source_maps;
