//! Persistent warm stdio JSON-Lines type, navigation, and fast-dev server
//! (`lilscript --server`), designed for both AI coding agents and incremental
//! dev servers (`lilpack dev`).
use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::path::PathBuf;

use bumpalo::Bump;
use serde_json::{json, Value};

use lilscript::config::{load_project_config, DeliveryMode, SourceMaps};
use lilscript::module::{EntrySource, ModuleError, SourceOverride};
use lilscript::span::Span;
use lilscript::{
    configured_entries, lint_checked, render_service_error, CheckedProgram, GraphSession,
    ServiceError, ServiceOptions, ServiceTarget,
};

/// Convert a byte span inside `source` to 1-based `(line, column, end_line, end_column)`.
pub fn span_lines_columns(source: &str, span: Span) -> (usize, usize, usize, usize) {
    let (line, column) = offset_to_line_col(source, span.start);
    let (end_line, end_column) = offset_to_line_col(source, span.end.max(span.start));
    (line, column, end_line, end_column)
}

fn offset_to_line_col(source: &str, byte_offset: usize) -> (usize, usize) {
    let clamped = byte_offset.min(source.len());
    let mut safe = clamped;
    while safe > 0 && !source.is_char_boundary(safe) {
        safe -= 1;
    }
    let prefix = &source[..safe];
    let line = prefix.bytes().filter(|&b| b == b'\n').count() + 1;
    let line_start = prefix.rfind('\n').map_or(0, |i| i + 1);
    let col = source[line_start..safe].chars().count() + 1;
    (line, col)
}

/// Convert 1-based `(line, column)` to a byte offset inside `source`.
fn line_col_to_offset(source: &str, line: usize, column: usize) -> Option<usize> {
    let target_line = line.saturating_sub(1);
    let target_col = column.saturating_sub(1);
    let mut offset = 0usize;
    for (idx, chunk) in source.split_inclusive('\n').enumerate() {
        if idx == target_line {
            let line_text = chunk.trim_end_matches(&['\r', '\n'][..]);
            for (c, (byte_idx, _)) in line_text.char_indices().enumerate() {
                if c == target_col {
                    return Some(offset + byte_idx);
                }
            }
            return Some(offset + line_text.len());
        }
        offset += chunk.len();
    }
    if target_line == source.bytes().filter(|&b| b == b'\n').count() {
        return Some(source.len());
    }
    None
}

fn word_at(source: &str, offset: usize) -> Option<(&str, Span)> {
    let bytes = source.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut pos = offset.min(bytes.len());
    if pos == bytes.len() || !is_word(bytes[pos]) {
        if pos > 0 && is_word(bytes[pos - 1]) {
            pos -= 1;
        } else {
            return None;
        }
    }
    let mut start = pos;
    while start > 0 && is_word(bytes[start - 1]) {
        start -= 1;
    }
    let mut end = pos + 1;
    while end < bytes.len() && is_word(bytes[end]) {
        end += 1;
    }
    Some((&source[start..end], Span::new(start, end)))
}

/// Serialize a single diagnostic using the canonical machine-readable schema.
pub fn diagnostic_json(
    path: &str,
    source: &str,
    span: Span,
    severity: &str,
    message: &str,
) -> Value {
    let (line, column, end_line, end_column) = span_lines_columns(source, span);
    json!({
        "path": path,
        "line": line,
        "column": column,
        "end_line": end_line,
        "end_column": end_column,
        "severity": severity,
        "message": message,
    })
}

pub fn module_error_diagnostic_json(error: &ModuleError) -> Value {
    let path = error.path.display().to_string();
    diagnostic_json(&path, &error.source, error.span, "error", &error.message)
}

pub fn service_error_diagnostic_json(error: &ServiceError) -> Value {
    if let Some(diag) = &error.diagnostic {
        module_error_diagnostic_json(diag)
    } else {
        json!({
            "path": Value::Null,
            "line": 1,
            "column": 1,
            "end_line": 1,
            "end_column": 1,
            "severity": "error",
            "message": error.to_string(),
        })
    }
}

/// Run the persistent stdio JSON-Lines server until EOF or `shutdown`.
pub fn run_server() -> Result<(), String> {
    let stdin = std::io::stdin();
    let mut lines = stdin.lock().lines();
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    'epoch: loop {
        let arena = Bump::new();
        let mut session = GraphSession::new(&arena);
        for line in lines.by_ref() {
            let line = line.map_err(|error| format!("failed to read server stdin: {error}"))?;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let (response, reset, quit) = handle_line(&mut session, trimmed);
            let encoded = serde_json::to_string(&response)
                .map_err(|error| format!("failed to serialize server response: {error}"))?;
            writeln!(out, "{encoded}")
                .map_err(|error| format!("failed to write server stdout: {error}"))?;
            out.flush()
                .map_err(|error| format!("failed to flush server stdout: {error}"))?;
            if quit {
                return Ok(());
            }
            if reset {
                continue 'epoch;
            }
        }
        return Ok(());
    }
}

/// Process one JSON-Lines request against a warm `GraphSession`.
/// Returns `(response_json, needs_new_epoch, should_quit)`.
pub fn handle_line(session: &mut GraphSession<'_>, line: &str) -> (Value, bool, bool) {
    let request: Value = match serde_json::from_str(line) {
        Ok(value) => value,
        Err(error) => {
            return (
                json!({
                    "ok": false,
                    "error": format!("invalid JSON request: {error}"),
                }),
                false,
                false,
            );
        }
    };
    let id = request.get("id").cloned();
    let op = request
        .get("op")
        .and_then(Value::as_str)
        .unwrap_or_default();

    let (mut body, reset, quit) = match op {
        "ping" => (
            json!({
                "ok": true,
                "protocol": 1,
                "version": env!("CARGO_PKG_VERSION"),
            }),
            false,
            false,
        ),
        "shutdown" => (json!({ "ok": true }), false, true),
        "check" => handle_check(session, &request),
        "exports" => handle_exports(session, &request),
        "hover" => handle_hover(session, &request),
        "definition" => handle_definition(session, &request),
        "symbols" => handle_symbols(session, &request),
        "compile_dev" => handle_compile_dev(&request),
        other => (
            json!({
                "ok": false,
                "error": format!("unknown server op `{other}`"),
            }),
            false,
            false,
        ),
    };

    if let (Some(id), Some(obj)) = (id, body.as_object_mut()) {
        obj.insert("id".into(), id);
    }
    (body, reset, quit)
}

fn parse_overrides(request: &Value) -> BTreeMap<PathBuf, String> {
    let mut map = BTreeMap::new();
    if let Some(overrides) = request.get("overrides").and_then(Value::as_object) {
        for (path, source) in overrides {
            if let Some(text) = source.as_str() {
                let raw = PathBuf::from(path);
                let canonical = raw.canonicalize().unwrap_or(raw);
                map.insert(canonical, text.to_owned());
            }
        }
    }
    map
}

fn request_path(request: &Value) -> Result<PathBuf, String> {
    let path = request
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| "request requires string field `path`".to_string())?;
    Ok(PathBuf::from(path))
}

fn request_config_path(request: &Value) -> Option<PathBuf> {
    request
        .get("config")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn handle_check(session: &mut GraphSession<'_>, request: &Value) -> (Value, bool, bool) {
    let path = match request_path(request) {
        Ok(path) => path,
        Err(error) => return (json!({ "ok": false, "error": error }), false, false),
    };
    let config_path = request_config_path(request);
    let loaded = match load_project_config(&path, config_path.as_deref()) {
        Ok(loaded) => loaded,
        Err(error) => {
            return (
                json!({
                    "ok": false,
                    "diagnostics": [diagnostic_json(&path.display().to_string(), "", Span::empty(0), "error", &error.to_string())],
                }),
                false,
                false,
            );
        }
    };
    let entries = configured_entries(&path, &loaded.config);
    let buffers = parse_overrides(request);
    let overrides: Vec<SourceOverride<'_>> = buffers
        .iter()
        .map(|(path, source)| SourceOverride {
            path,
            source: source.as_str(),
        })
        .collect();

    let result = session.check_diagnostics(&entries, &overrides, &loaded.config);
    let reset = session.needs_new_epoch(&loaded.config);
    match result {
        Err(error) => (
            json!({
                "ok": false,
                "diagnostics": [service_error_diagnostic_json(&error)],
            }),
            reset,
            false,
        ),
        Ok(errors) if !errors.is_empty() => (
            json!({
                "ok": false,
                "diagnostics": errors.iter().map(module_error_diagnostic_json).collect::<Vec<_>>(),
            }),
            reset,
            false,
        ),
        Ok(_) => {
            let lint_warnings = session
                .inspect(&entries, &overrides, &path, &loaded.config, |checked| {
                    lint_checked(checked, &loaded.config).map(|findings| {
                        findings
                            .into_iter()
                            .map(|finding| {
                                let source = checked
                                    .modules
                                    .modules
                                    .iter()
                                    .find(|m| m.path == finding.path)
                                    .map_or("", |m| m.source);
                                diagnostic_json(
                                    &finding.path.display().to_string(),
                                    source,
                                    finding.span,
                                    "warning",
                                    &format!("{} ({})", finding.message, finding.rule),
                                )
                            })
                            .collect::<Vec<_>>()
                    })
                })
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default();
            let reset = reset || session.needs_new_epoch(&loaded.config);
            (
                json!({
                    "ok": true,
                    "diagnostics": lint_warnings,
                    "stats": session.stats(),
                }),
                reset,
                false,
            )
        }
    }
}

fn handle_exports(session: &mut GraphSession<'_>, request: &Value) -> (Value, bool, bool) {
    let path = match request_path(request) {
        Ok(path) => path,
        Err(error) => return (json!({ "ok": false, "error": error }), false, false),
    };
    let config_path = request_config_path(request);
    let loaded = match load_project_config(&path, config_path.as_deref()) {
        Ok(loaded) => loaded,
        Err(error) => {
            return (
                json!({ "ok": false, "error": error.to_string() }),
                false,
                false,
            )
        }
    };
    let entries = configured_entries(&path, &loaded.config);
    let buffers = parse_overrides(request);
    let overrides: Vec<SourceOverride<'_>> = buffers
        .iter()
        .map(|(path, source)| SourceOverride {
            path,
            source: source.as_str(),
        })
        .collect();
    let canonical = path.canonicalize().unwrap_or_else(|_| path.clone());
    let result = session.inspect(&entries, &overrides, &path, &loaded.config, |checked| {
        let module_id = checked
            .modules
            .modules
            .iter()
            .position(|module| module.path == canonical)
            .unwrap_or(checked.modules.root());
        lilscript::dts::exports_json(checked.semantics, module_id)
    });
    let reset = session.needs_new_epoch(&loaded.config);
    match result {
        Ok(mut payload) => {
            if let Some(obj) = payload.as_object_mut() {
                obj.insert("ok".into(), Value::Bool(true));
            }
            (payload, reset, false)
        }
        Err(error) => (
            json!({
                "ok": false,
                "error": render_service_error(&error),
                "diagnostics": [service_error_diagnostic_json(&error)],
            }),
            reset,
            false,
        ),
    }
}

fn handle_hover(session: &mut GraphSession<'_>, request: &Value) -> (Value, bool, bool) {
    let path = match request_path(request) {
        Ok(path) => path,
        Err(error) => return (json!({ "ok": false, "error": error }), false, false),
    };
    let line = request.get("line").and_then(Value::as_u64).unwrap_or(1) as usize;
    let column = request.get("column").and_then(Value::as_u64).unwrap_or(1) as usize;
    let config_path = request_config_path(request);
    let loaded = match load_project_config(&path, config_path.as_deref()) {
        Ok(loaded) => loaded,
        Err(error) => {
            return (
                json!({ "ok": false, "error": error.to_string() }),
                false,
                false,
            )
        }
    };
    let entries = configured_entries(&path, &loaded.config);
    let buffers = parse_overrides(request);
    let overrides: Vec<SourceOverride<'_>> = buffers
        .iter()
        .map(|(path, source)| SourceOverride {
            path,
            source: source.as_str(),
        })
        .collect();
    let canonical = path.canonicalize().unwrap_or_else(|_| path.clone());
    let result = session.inspect(&entries, &overrides, &path, &loaded.config, |checked| {
        let module_id = checked
            .modules
            .modules
            .iter()
            .position(|module| module.path == canonical)?;
        let source = checked.modules.modules[module_id].source;
        let offset = line_col_to_offset(source, line, column)?;
        let (word, span) = word_at(source, offset)?;
        let view = checked.semantics.view(module_id)?;
        let mut ty_str = None;
        lilscript::ast_walk::each_identifier(&checked.syntax[module_id], &mut |ident| {
            if ident.span == span {
                ty_str = view
                    .binding_type(ident.id)
                    .or_else(|| {
                        view.identifier_symbol(ident.id)
                            .map(|symbol| &checked.semantics.symbols()[symbol.0 as usize].ty)
                    })
                    .map(ToString::to_string)
                    .or(ty_str.take());
            }
        });
        let ty_str = ty_str.or_else(|| {
            view.type_binding(word)
                .map(|id| format!("type {}", view.nominal_name(id).unwrap_or(word)))
        })?;
        let (sl, sc, el, ec) = span_lines_columns(source, span);
        Some(json!({
            "ok": true,
            "found": true,
            "symbol": word,
            "type": ty_str,
            "line": sl,
            "column": sc,
            "end_line": el,
            "end_column": ec,
        }))
    });
    let reset = session.needs_new_epoch(&loaded.config);
    match result {
        Ok(Some(payload)) => (payload, reset, false),
        Ok(None) => (json!({ "ok": true, "found": false }), reset, false),
        Err(error) => (
            json!({
                "ok": false,
                "error": render_service_error(&error),
                "diagnostics": [service_error_diagnostic_json(&error)],
            }),
            reset,
            false,
        ),
    }
}

fn symbol_at_span(
    checked: &CheckedProgram<'_, '_, '_>,
    module: usize,
    span: Span,
) -> Option<lilscript::check::SymbolId> {
    let view = checked.semantics.view(module)?;
    let mut found = None;
    lilscript::ast_walk::each_identifier(&checked.syntax[module], &mut |ident| {
        if ident.span == span {
            found = view.identifier_symbol(ident.id).or(found);
        }
    });
    found
}

fn handle_definition(session: &mut GraphSession<'_>, request: &Value) -> (Value, bool, bool) {
    let path = match request_path(request) {
        Ok(path) => path,
        Err(error) => return (json!({ "ok": false, "error": error }), false, false),
    };
    let line = request.get("line").and_then(Value::as_u64).unwrap_or(1) as usize;
    let column = request.get("column").and_then(Value::as_u64).unwrap_or(1) as usize;
    let config_path = request_config_path(request);
    let loaded = match load_project_config(&path, config_path.as_deref()) {
        Ok(loaded) => loaded,
        Err(error) => {
            return (
                json!({ "ok": false, "error": error.to_string() }),
                false,
                false,
            )
        }
    };
    let entries = configured_entries(&path, &loaded.config);
    let buffers = parse_overrides(request);
    let overrides: Vec<SourceOverride<'_>> = buffers
        .iter()
        .map(|(path, source)| SourceOverride {
            path,
            source: source.as_str(),
        })
        .collect();
    let canonical = path.canonicalize().unwrap_or_else(|_| path.clone());
    let result = session.inspect(&entries, &overrides, &path, &loaded.config, |checked| {
        let module_id = checked
            .modules
            .modules
            .iter()
            .position(|module| module.path == canonical)?;
        let source = checked.modules.modules[module_id].source;
        let offset = line_col_to_offset(source, line, column)?;
        let (word, span) = word_at(source, offset)?;
        let target = if let Some(symbol_id) = symbol_at_span(checked, module_id, span) {
            let symbol = &checked.semantics.symbols()[symbol_id.0 as usize];
            let owner = checked
                .semantics
                .symbol_module(symbol_id)
                .unwrap_or(module_id);
            Some((owner, symbol.span))
        } else {
            let view = checked.semantics.view(module_id)?;
            let nominal = view.type_binding(word)?;
            let owner = checked
                .semantics
                .nominal_module(nominal)
                .unwrap_or(module_id);
            let decl_span = match nominal.kind() {
                lilscript::check::NominalKind::Class => {
                    checked.semantics.classes()[nominal.index()].span
                }
                lilscript::check::NominalKind::Struct => {
                    checked.semantics.structs()[nominal.index()].span
                }
                lilscript::check::NominalKind::Enum => {
                    checked.semantics.enums()[nominal.index()].span
                }
            };
            Some((owner, decl_span))
        }?;
        let input = &checked.modules.modules[target.0];
        let (sl, sc, el, ec) = span_lines_columns(input.source, target.1);
        Some(json!({
            "ok": true,
            "found": true,
            "path": input.path.display().to_string(),
            "line": sl,
            "column": sc,
            "end_line": el,
            "end_column": ec,
        }))
    });
    let reset = session.needs_new_epoch(&loaded.config);
    match result {
        Ok(Some(payload)) => (payload, reset, false),
        Ok(None) => (json!({ "ok": true, "found": false }), reset, false),
        Err(error) => (
            json!({
                "ok": false,
                "error": render_service_error(&error),
                "diagnostics": [service_error_diagnostic_json(&error)],
            }),
            reset,
            false,
        ),
    }
}

fn handle_symbols(session: &mut GraphSession<'_>, request: &Value) -> (Value, bool, bool) {
    let path = match request_path(request) {
        Ok(path) => path,
        Err(error) => return (json!({ "ok": false, "error": error }), false, false),
    };
    let query = request
        .get("query")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let config_path = request_config_path(request);
    let loaded = match load_project_config(&path, config_path.as_deref()) {
        Ok(loaded) => loaded,
        Err(error) => {
            return (
                json!({ "ok": false, "error": error.to_string() }),
                false,
                false,
            )
        }
    };
    let entries = configured_entries(&path, &loaded.config);
    let buffers = parse_overrides(request);
    let overrides: Vec<SourceOverride<'_>> = buffers
        .iter()
        .map(|(path, source)| SourceOverride {
            path,
            source: source.as_str(),
        })
        .collect();
    let result = session.inspect(&entries, &overrides, &path, &loaded.config, |checked| {
        let mut symbols = Vec::new();
        let mut push =
            |name: &str, kind: &str, module_id: usize, span: Span, ty: Option<String>| {
                if !query.is_empty() && !name.to_ascii_lowercase().contains(&query) {
                    return;
                }
                let Some(input) = checked.modules.modules.get(module_id) else {
                    return;
                };
                let (sl, sc, el, ec) = span_lines_columns(input.source, span);
                let mut item = json!({
                    "name": name,
                    "kind": kind,
                    "path": input.path.display().to_string(),
                    "line": sl,
                    "column": sc,
                    "end_line": el,
                    "end_column": ec,
                });
                if let Some(ty) = ty {
                    item["type"] = json!(ty);
                }
                symbols.push(item);
            };
        for sym in checked.semantics.symbols() {
            if let Some(owner) = checked.semantics.symbol_module(sym.id) {
                let kind = match &sym.ty {
                    lilscript::Type::Function(_) => "function",
                    _ => "value",
                };
                push(sym.name, kind, owner, sym.span, Some(sym.ty.to_string()));
            }
        }
        for cls in checked.semantics.classes() {
            if let Some(owner) = cls.module {
                push(cls.name, "class", owner, cls.span, None);
            }
        }
        for st in checked.semantics.structs() {
            if let Some(owner) = st.module {
                push(st.declaration.name, "struct", owner, st.span, None);
            }
        }
        for en in checked.semantics.enums() {
            if let Some(owner) = en.module {
                push(en.name, "enum", owner, en.span, None);
            }
        }
        symbols
    });
    let reset = session.needs_new_epoch(&loaded.config);
    match result {
        Ok(symbols) => (json!({ "ok": true, "symbols": symbols }), reset, false),
        Err(error) => (
            json!({
                "ok": false,
                "error": render_service_error(&error),
                "diagnostics": [service_error_diagnostic_json(&error)],
            }),
            reset,
            false,
        ),
    }
}

fn handle_compile_dev(request: &Value) -> (Value, bool, bool) {
    let path = match request_path(request) {
        Ok(path) => path,
        Err(error) => return (json!({ "ok": false, "error": error }), false, false),
    };
    let config_path = request_config_path(request);
    let source_maps = request
        .get("source_maps")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let mut loaded = match load_project_config(&path, config_path.as_deref()) {
        Ok(loaded) => loaded,
        Err(error) => {
            return (
                json!({ "ok": false, "error": error.to_string() }),
                false,
                false,
            )
        }
    };
    loaded.config.delivery.mode = DeliveryMode::Single;
    loaded.config.delivery.source_maps = if source_maps {
        SourceMaps::Inline
    } else {
        SourceMaps::Off
    };
    loaded.config.apply_fast_development();

    let entries = [EntrySource::of(&path)];
    let options = ServiceOptions {
        target: ServiceTarget::JavaScript,
        preserve_root_exports: true,
        logical_work: 40_000_000_000,
        ..ServiceOptions::default()
    }
    .for_config(&loaded.config);

    let inputs = match lilscript::build_inputs(&entries, &loaded.config, options) {
        Ok(inputs) => inputs,
        Err(error) => {
            return (
                json!({
                    "ok": false,
                    "error": render_service_error(&error),
                    "diagnostics": [service_error_diagnostic_json(&error)],
                }),
                false,
                false,
            );
        }
    };
    let mut files = inputs.files;
    if let Some(config_file) = &loaded.path {
        files.push(
            config_file
                .canonicalize()
                .unwrap_or_else(|_| config_file.clone()),
        );
    }
    if let Some(root) = &loaded.config.config_dir {
        let lockfile = root.join("lilscript.lock");
        if lockfile.is_file() {
            files.push(lockfile.canonicalize().unwrap_or(lockfile));
        }
    }
    files.sort();
    files.dedup();

    match lilscript::compile_entries(&entries, &loaded.config, options) {
        Ok(result) => {
            let primary = loaded.config.objective.codec();
            let Some(selected) = result.javascript(primary) else {
                return (
                    json!({
                        "ok": false,
                        "error": "missing compiled JavaScript artifact",
                    }),
                    false,
                    false,
                );
            };
            let code = if selected.files().len() == 1 {
                selected.files()[0].code.as_str()
            } else {
                selected.javascript()
            };
            (
                json!({
                    "ok": true,
                    "code": code,
                    "dependencies": files.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
                }),
                false,
                false,
            )
        }
        Err(error) => (
            json!({
                "ok": false,
                "error": render_service_error(&error),
                "diagnostics": [service_error_diagnostic_json(&error)],
            }),
            false,
            false,
        ),
    }
}
