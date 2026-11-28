//! TypeScript `.d.ts` declaration and machine-readable export-surface emitter
//! derived directly from LilScript's checked module interfaces.
use std::collections::BTreeSet;
use std::fmt::Write as _;

use serde_json::{json, Value};

use crate::check::{
    AbsencePin, CheckedModules, ClassInfo, EnumInfo, FunctionType, InterfaceTarget, NominalId,
    NominalKind, StructInfo, Type,
};
use crate::module::ModuleId;

/// Emit TypeScript `.d.ts` declarations for all exports of `root_module`
/// (including any transitively referenced nominal types).
pub fn emit_dts(checked: &CheckedModules<'_, '_>, root_module: ModuleId) -> String {
    let mut out = String::new();
    let mut emitted_types = BTreeSet::<NominalId>::new();
    let mut pending_types = Vec::<NominalId>::new();

    let exports = &checked.interfaces()[root_module].exports;
    for export in exports {
        match export.target {
            InterfaceTarget::Type(nominal) => {
                if emitted_types.insert(nominal) {
                    emit_nominal(&mut out, checked, nominal, true, &mut pending_types);
                }
            }
            InterfaceTarget::Value(symbol_id) => {
                let symbol = &checked.symbols()[symbol_id.0 as usize];
                collect_nominals(&symbol.ty, &mut pending_types);
                emit_value_export(&mut out, export.external, &symbol.ty, checked);
            }
        }
    }

    // Emit any non-exported nominal types referenced by exported signatures.
    let mut prefix = String::new();
    while let Some(nominal) = pending_types.pop() {
        if emitted_types.insert(nominal) {
            emit_nominal(&mut prefix, checked, nominal, false, &mut pending_types);
        }
    }
    if !prefix.is_empty() {
        prefix.push_str(&out);
        return prefix;
    }
    out
}

/// Emit structured JSON describing every export of `root_module` plus `.d.ts`.
pub fn exports_json(checked: &CheckedModules<'_, '_>, root_module: ModuleId) -> Value {
    let mut items = Vec::new();
    for export in &checked.interfaces()[root_module].exports {
        match export.target {
            InterfaceTarget::Value(symbol_id) => {
                let symbol = &checked.symbols()[symbol_id.0 as usize];
                let kind = match &symbol.ty {
                    Type::Function(_) => "function",
                    _ => "value",
                };
                items.push(json!({
                    "name": export.external,
                    "kind": kind,
                    "lilscript_type": symbol.ty.to_string(),
                    "ts_type": ts_type(&symbol.ty, checked),
                    "span": { "start": symbol.span.start, "end": symbol.span.end },
                }));
            }
            InterfaceTarget::Type(nominal) => {
                let (kind, span) = match nominal.kind() {
                    NominalKind::Class => ("class", checked.classes()[nominal.index()].span),
                    NominalKind::Struct => ("struct", checked.structs()[nominal.index()].span),
                    NominalKind::Enum => ("enum", checked.enums()[nominal.index()].span),
                };
                items.push(json!({
                    "name": export.external,
                    "kind": kind,
                    "span": { "start": span.start, "end": span.end },
                }));
            }
        }
    }
    json!({
        "exports": items,
        "dts": emit_dts(checked, root_module),
    })
}

fn emit_value_export(
    out: &mut String,
    name: &str,
    ty: &Type<'_>,
    checked: &CheckedModules<'_, '_>,
) {
    match ty {
        Type::Function(func) => {
            let _ = write!(out, "export declare function {name}(");
            write_params(out, func, checked);
            let _ = writeln!(out, "): {};", ts_type(&func.return_type, checked));
        }
        other => {
            let _ = writeln!(
                out,
                "export declare const {name}: {};",
                ts_type(other, checked)
            );
        }
    }
}

fn emit_nominal(
    out: &mut String,
    checked: &CheckedModules<'_, '_>,
    nominal: NominalId,
    exported: bool,
    pending: &mut Vec<NominalId>,
) {
    let prefix = if exported { "export " } else { "" };
    match nominal.kind() {
        NominalKind::Struct => {
            let info: &StructInfo<'_> = &checked.structs()[nominal.index()];
            let _ = write!(out, "{prefix}interface {}", info.declaration.name);
            write_type_params(out, &info.type_params);
            let _ = writeln!(out, " {{");
            for (field_name, field) in &info.fields {
                collect_nominals(&field.ty, pending);
                let _ = writeln!(out, "  {field_name}: {};", ts_type(&field.ty, checked));
            }
            let _ = writeln!(out, "}}");
        }
        NominalKind::Class => {
            let info: &ClassInfo<'_> = &checked.classes()[nominal.index()];
            let _ = write!(out, "{prefix}declare class {}", info.name);
            write_type_params(out, &info.type_params);
            if let Some(base) = &info.base {
                collect_nominals(base, pending);
                let _ = write!(out, " extends {}", ts_type(base, checked));
            }
            let _ = writeln!(out, " {{");
            for (field_name, field) in &info.fields {
                collect_nominals(&field.ty, pending);
                let _ = writeln!(out, "  {field_name}: {};", ts_type(&field.ty, checked));
            }
            if let Some(ctor) = &info.constructor {
                for param in &ctor.params {
                    collect_nominals(&param.ty, pending);
                }
                let _ = write!(out, "  constructor(");
                write_params(out, ctor, checked);
                let _ = writeln!(out, ");");
            }
            for (method_name, method) in &info.methods {
                for param in &method.signature.params {
                    if !param.receiver {
                        collect_nominals(&param.ty, pending);
                    }
                }
                collect_nominals(&method.signature.return_type, pending);
                let _ = write!(out, "  {method_name}");
                write_type_params(out, &method.type_params);
                let _ = write!(out, "(");
                write_params(out, &method.signature, checked);
                let _ = writeln!(
                    out,
                    "): {};",
                    ts_type(&method.signature.return_type, checked)
                );
            }
            let _ = writeln!(out, "}}");
        }
        NominalKind::Enum => {
            let info: &EnumInfo<'_> = &checked.enums()[nominal.index()];
            let _ = writeln!(out, "{prefix}declare enum {} {{", info.name);
            for (variant, ordinal) in &info.variants {
                let _ = writeln!(out, "  {variant} = {ordinal},");
            }
            let _ = writeln!(out, "}}");
        }
    }
}

fn write_type_params(out: &mut String, params: &[crate::check::TypeParameter<'_>]) {
    if params.is_empty() {
        return;
    }
    let _ = write!(out, "<");
    for (idx, param) in params.iter().enumerate() {
        if idx > 0 {
            let _ = write!(out, ", ");
        }
        let _ = write!(out, "{}", param.name);
    }
    let _ = write!(out, ">");
}

fn write_params(out: &mut String, func: &FunctionType<'_>, checked: &CheckedModules<'_, '_>) {
    let mut visible = 0usize;
    for param in &func.params {
        if param.receiver {
            continue;
        }
        if visible > 0 {
            let _ = write!(out, ", ");
        }
        if param.rest {
            let _ = write!(out, "...");
        }
        let opt = if param.optional { "?" } else { "" };
        let _ = write!(out, "p{visible}{opt}: {}", ts_type(&param.ty, checked));
        visible += 1;
    }
}

/// Convert a checked LilScript `Type` into its TypeScript `.d.ts` spelling.
pub fn ts_type(ty: &Type<'_>, checked: &CheckedModules<'_, '_>) -> String {
    match ty {
        Type::Int | Type::Float => "number".into(),
        Type::String => "string".into(),
        Type::Bool => "boolean".into(),
        Type::Null => "null".into(),
        Type::Void => "void".into(),
        Type::Symbol => "symbol".into(),
        Type::Regex => "RegExp".into(),
        Type::ArrayBuffer => "ArrayBuffer".into(),
        Type::SharedArrayBuffer => "SharedArrayBuffer".into(),
        Type::Int8Array => "Int8Array".into(),
        Type::Uint8Array => "Uint8Array".into(),
        Type::Uint8ClampedArray => "Uint8ClampedArray".into(),
        Type::Int16Array => "Int16Array".into(),
        Type::Uint16Array => "Uint16Array".into(),
        Type::Int32Array => "Int32Array".into(),
        Type::Uint32Array => "Uint32Array".into(),
        Type::Float32Array => "Float32Array".into(),
        Type::Float64Array => "Float64Array".into(),
        Type::Array(inner) => match inner.as_ref() {
            Type::Union(_) | Type::Intersection(_) | Type::Function(_) | Type::Nullable(_) => {
                format!("({})[]", ts_type(inner, checked))
            }
            _ => format!("{}[]", ts_type(inner, checked)),
        },
        Type::Record(value) => format!("Record<string, {}>", ts_type(value, checked)),
        Type::Map(k, v) => format!("Map<{}, {}>", ts_type(k, checked), ts_type(v, checked)),
        Type::Set(el) => format!("Set<{}>", ts_type(el, checked)),
        Type::Task(inner) => format!("Promise<{}>", ts_type(inner, checked)),
        Type::Generator(inner) => format!("Generator<{}>", ts_type(inner, checked)),
        Type::Nullable(inner) => {
            let base = ts_type(inner.as_ref(), checked);
            match inner.boundary {
                AbsencePin::Null => format!("{base} | null"),
                AbsencePin::Undefined => format!("{base} | undefined"),
                AbsencePin::Auto => format!("{base} | null | undefined"),
            }
        }
        Type::Union(members) => members
            .iter()
            .map(|m| ts_type(m, checked))
            .collect::<Vec<_>>()
            .join(" | "),
        Type::Intersection(members) => members
            .iter()
            .map(|m| ts_type(m, checked))
            .collect::<Vec<_>>()
            .join(" & "),
        Type::Struct(decl) => decl.name.to_string(),
        Type::Class(decl) => decl.name.to_string(),
        Type::Enum(decl) => decl.name.to_string(),
        Type::StructInstance { declaration, args } => {
            let rendered = args
                .iter()
                .map(|a| ts_type(a, checked))
                .collect::<Vec<_>>()
                .join(", ");
            format!("{}<{rendered}>", declaration.name)
        }
        Type::ClassInstance { declaration, args } => {
            let rendered = args
                .iter()
                .map(|a| ts_type(a, checked))
                .collect::<Vec<_>>()
                .join(", ");
            format!("{}<{rendered}>", declaration.name)
        }
        Type::TypeParameter(param) => param.name.to_string(),
        Type::Function(func) => {
            let mut buf = String::new();
            buf.push('(');
            write_params(&mut buf, func, checked);
            let _ = write!(buf, ") => {}", ts_type(&func.return_type, checked));
            buf
        }
        Type::ModuleNamespace(_) => "Record<string, unknown>".into(),
        Type::ModuleLoadError => "Error".into(),
        Type::Dynamic => "any".into(),
        _ => "unknown".into(),
    }
}

fn collect_nominals(ty: &Type<'_>, pending: &mut Vec<NominalId>) {
    match ty {
        Type::Struct(decl) => pending.push(decl.identity),
        Type::Class(decl) => pending.push(decl.identity),
        Type::Enum(decl) => pending.push(decl.identity),
        Type::StructInstance { declaration, args } => {
            pending.push(declaration.identity);
            for arg in args {
                collect_nominals(arg, pending);
            }
        }
        Type::ClassInstance { declaration, args } => {
            pending.push(declaration.identity);
            for arg in args {
                collect_nominals(arg, pending);
            }
        }
        Type::Array(inner)
        | Type::Record(inner)
        | Type::Set(inner)
        | Type::Task(inner)
        | Type::Generator(inner) => collect_nominals(inner, pending),
        Type::Nullable(inner) => collect_nominals(inner.as_ref(), pending),
        Type::Map(k, v) => {
            collect_nominals(k, pending);
            collect_nominals(v, pending);
        }
        Type::Union(items) | Type::Intersection(items) => {
            for item in items {
                collect_nominals(item, pending);
            }
        }
        Type::Function(func) => {
            for param in &func.params {
                collect_nominals(&param.ty, pending);
            }
            collect_nominals(&func.return_type, pending);
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ProjectConfig;
    use crate::module::EntrySource;

    #[test]
    fn emits_dts_and_exports_json_for_functions_classes_structs_and_enums() {
        let dir = std::env::temp_dir().join(format!("lilscript-dts-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let entry = dir.join("lib.lil");
        std::fs::write(
            &entry,
            r#"
struct InternalConfig { int retries; }
export enum Mode { Fast, Exact }
export struct Point { int x; int y; }
export class Counter {
    int value;
    init(int start) { this.value = start; }
    int add(int delta) { this.value = this.value + delta; return this.value; }
}
export int sum(Point p, Mode m, InternalConfig cfg) {
    return p.x + p.y + cfg.retries;
}
export int VERSION = 7;
"#,
        )
        .unwrap();
        let entries = [EntrySource::of(&entry)];
        let (dts, payload) =
            crate::with_checked_graph(&entries, &[], &ProjectConfig::default(), |checked| {
                let root = checked.modules.root();
                (
                    emit_dts(checked.semantics, root),
                    exports_json(checked.semantics, root),
                )
            })
            .unwrap();
        assert!(dts.contains("interface InternalConfig"), "{dts}");
        assert!(dts.contains("export declare enum Mode"), "{dts}");
        assert!(dts.contains("export interface Point"), "{dts}");
        assert!(dts.contains("export declare class Counter"), "{dts}");
        assert!(dts.contains("add(p0: number): number;"), "{dts}");
        assert!(
            dts.contains(
                "export declare function sum(p0: Point, p1: Mode, p2: InternalConfig): number;"
            ),
            "{dts}"
        );
        assert!(
            dts.contains("export declare const VERSION: number;"),
            "{dts}"
        );
        let exports = payload["exports"].as_array().unwrap();
        assert!(exports
            .iter()
            .any(|e| e["name"] == "sum" && e["kind"] == "function"));
        assert!(exports
            .iter()
            .any(|e| e["name"] == "Point" && e["kind"] == "struct"));
        assert!(exports
            .iter()
            .any(|e| e["name"] == "Counter" && e["kind"] == "class"));
        assert!(exports
            .iter()
            .any(|e| e["name"] == "Mode" && e["kind"] == "enum"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
