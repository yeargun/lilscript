use std::collections::HashMap;
use std::error::Error;
use std::path::{Path, PathBuf};

use bumpalo::Bump;
use clap::Parser;
use lilscript::ast::{ClassMember, ExternClassMember, Item, Stmt};
use lilscript::check::analyze;
use lilscript::config::{load_project_config, ProjectConfig};
use lilscript::formatter::format_source;
use lilscript::lexer::{lex_lossless, SyntaxElement, TokenKind, TriviaKind};
use lilscript::lint::{lint_checked, DiagnosticSeverity, LintDiagnostic};
use lilscript::span::Span;
use lilscript::{check_source, parse_source, with_checked_program, ServiceError};
use lsp_server::{Connection, ErrorCode, Message, Notification, Request, Response};
use serde_json::{json, Value};

#[derive(Debug, Parser)]
#[command(name = "lilscript-lsp")]
#[command(about = "Language Server Protocol implementation for LilScript.")]
struct Args {}

#[path = "../lsp_graph.rs"]
mod graph;

#[derive(Debug, Clone)]
struct Document {
    text: String,
    version: Option<i64>,
}

fn main() {
    Args::parse();
    if let Err(error) = run() {
        eprintln!("lilscript-lsp: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn Error + Send + Sync>> {
    let (connection, io_threads) = Connection::stdio();
    let (initialize_id, _) = connection.initialize_start()?;
    connection.initialize_finish(
        initialize_id,
        json!({
            "capabilities": {
                "positionEncoding": "utf-16",
                "textDocumentSync": { "openClose": true, "change": 2 },
                "completionProvider": {
                    "resolveProvider": false,
                    "triggerCharacters": ["."]
                },
                "hoverProvider": true,
                "definitionProvider": true,
                "signatureHelpProvider": {
                    "triggerCharacters": ["(", ","]
                },
                "documentSymbolProvider": true,
                "workspaceSymbolProvider": true,
                "documentFormattingProvider": true,
                "referencesProvider": true,
                "renameProvider": true,
                "semanticTokensProvider": {
                    "full": true,
                    "legend": {
                        "tokenTypes": [
                            "keyword", "type", "class", "function", "variable",
                            "parameter", "property", "number", "string", "comment"
                        ],
                        "tokenModifiers": []
                    }
                },
                "codeActionProvider": {
                    "codeActionKinds": ["quickfix", "source.organizeImports"]
                }
            },
            "serverInfo": { "name": "lilscript-lsp", "version": env!("CARGO_PKG_VERSION") }
        }),
    )?;

    let mut documents = HashMap::<String, Document>::new();
    'connection: loop {
        let arena = Bump::new();
        let mut graph = graph::GraphClient::new(&arena);
        while let Ok(message) = connection.receiver.recv() {
            match message {
                Message::Request(request) => {
                    if connection.handle_shutdown(&request)? {
                        break 'connection;
                    }
                    let response = handle_request(request, &documents, &mut graph);
                    connection.sender.send(Message::Response(response))?;
                }
                Message::Notification(notification) => {
                    handle_notification(notification, &mut documents, &connection, &mut graph)?;
                }
                Message::Response(_) => {}
            }
            if graph.reset {
                continue 'connection;
            }
        }
        break;
    }

    drop(connection);
    io_threads.join()?;
    Ok(())
}

fn handle_notification(
    notification: Notification,
    documents: &mut HashMap<String, Document>,
    connection: &Connection,
    graph: &mut graph::GraphClient<'_>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    match notification.method.as_str() {
        "textDocument/didOpen" => {
            let Some(uri) = string_at(&notification.params, "/textDocument/uri") else {
                return Ok(());
            };
            let Some(text) = string_at(&notification.params, "/textDocument/text") else {
                return Ok(());
            };
            let version = integer_at(&notification.params, "/textDocument/version");
            documents.insert(
                uri.to_string(),
                Document {
                    text: text.to_string(),
                    version,
                },
            );
            graph.publish(connection, documents, uri)?;
        }
        "textDocument/didChange" => {
            let Some(uri) = string_at(&notification.params, "/textDocument/uri") else {
                return Ok(());
            };
            let Some(changes) = notification
                .params
                .pointer("/contentChanges")
                .and_then(Value::as_array)
            else {
                return Ok(());
            };
            let version = integer_at(&notification.params, "/textDocument/version");
            let mut text = documents
                .get(uri)
                .map(|doc| doc.text.clone())
                .unwrap_or_default();
            for change in changes {
                let Some(replacement) = change.get("text").and_then(Value::as_str) else {
                    continue;
                };
                if let Some(range) = change.get("range") {
                    let start = range
                        .pointer("/start")
                        .and_then(|pos| {
                            Some((
                                pos.get("line")?.as_u64()? as u32,
                                pos.get("character")?.as_u64()? as u32,
                            ))
                        })
                        .and_then(|(line, ch)| byte_offset(&text, line, ch));
                    let end = range
                        .pointer("/end")
                        .and_then(|pos| {
                            Some((
                                pos.get("line")?.as_u64()? as u32,
                                pos.get("character")?.as_u64()? as u32,
                            ))
                        })
                        .and_then(|(line, ch)| byte_offset(&text, line, ch));
                    if let (Some(start), Some(end)) = (start, end) {
                        if start <= end && end <= text.len() {
                            text.replace_range(start..end, replacement);
                        }
                    }
                } else {
                    text.clear();
                    text.push_str(replacement);
                }
            }
            documents.insert(uri.to_string(), Document { text, version });
            graph.publish(connection, documents, uri)?;
        }
        "textDocument/didClose" => {
            let Some(uri) = string_at(&notification.params, "/textDocument/uri") else {
                return Ok(());
            };
            documents.remove(uri);
            graph.publish(connection, documents, uri)?;
            send_notification(
                connection,
                "textDocument/publishDiagnostics",
                json!({ "uri": uri, "diagnostics": [] }),
            )?;
        }
        _ => {}
    }
    Ok(())
}

fn handle_request(
    request: Request,
    documents: &HashMap<String, Document>,
    graph: &mut graph::GraphClient<'_>,
) -> Response {
    let result = match request.method.as_str() {
        "textDocument/completion" => Ok(graph.completion(&request.params, documents)),
        "textDocument/hover" => Ok(graph.hover(&request.params, documents)),
        "textDocument/definition" => Ok(graph.definition(&request.params, documents)),
        "textDocument/signatureHelp" => Ok(graph.signature_help(&request.params, documents)),
        "textDocument/documentSymbol" => Ok(document_symbol_result(&request.params, documents)),
        "workspace/symbol" => Ok(graph.workspace_symbols(&request.params, documents)),
        "textDocument/formatting" => Ok(formatting_result(&request.params, documents)),
        "textDocument/codeAction" => Ok(code_action_result(&request.params, documents)),
        "textDocument/references" => Ok(graph.references(&request.params, documents)),
        "textDocument/rename" => graph.rename(&request.params, documents),
        "textDocument/semanticTokens/full" => {
            Ok(semantic_tokens_result(&request.params, documents))
        }
        _ => Err((
            ErrorCode::MethodNotFound as i32,
            format!("unsupported request `{}`", request.method),
        )),
    };

    match result {
        Ok(value) => Response::new_ok(request.id, value),
        Err((code, message)) => Response::new_err(request.id, code, message),
    }
}

fn send_notification(
    connection: &Connection,
    method: &str,
    params: Value,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    connection
        .sender
        .send(Message::Notification(Notification::new(
            method.to_string(),
            params,
        )))?;
    Ok(())
}

/// The compiler's own diagnostics for the open document: one check of its
/// module graph (or of the lone buffer), then the linter over the same graph.
fn diagnostics(uri: Option<&str>, source: &str) -> Vec<Value> {
    if let Some(path) = uri.and_then(file_uri_path) {
        if path.is_file() {
            return file_diagnostics(&path, source);
        }
    }
    match check_source(source, &ProjectConfig::default()) {
        Ok(()) => Vec::new(),
        Err(error) => vec![compiler_diagnostic(None, source, &error)],
    }
}

/// A saved file is checked with the buffer as its text, under its project's
/// configuration, exactly as a build of that file would check it.
fn file_diagnostics(path: &Path, source: &str) -> Vec<Value> {
    let config = match load_project_config(path, None) {
        Ok(loaded) => loaded.config,
        Err(error) => return vec![error_diagnostic(source, Span::empty(0), error.to_string())],
    };
    match with_checked_program(path, Some(source), &config, |checked| {
        lint_checked(checked, &config)
    }) {
        Err(error) => vec![compiler_diagnostic(Some(path), source, &error)],
        Ok(Ok(findings)) => lint_diagnostics(path, source, findings),
        Ok(Err(_)) => Vec::new(),
    }
}

/// A refusal in this document keeps its span; one in another module is
/// reported at the start of this document, naming that module.
fn compiler_diagnostic(path: Option<&Path>, source: &str, error: &ServiceError) -> Value {
    let Some(diagnostic) = &error.diagnostic else {
        return error_diagnostic(source, Span::empty(0), error.to_string());
    };
    let in_document = path.is_none_or(|path| {
        path.canonicalize()
            .is_ok_and(|current| current == diagnostic.path)
    });
    if in_document {
        error_diagnostic(source, diagnostic.span, diagnostic.message.clone())
    } else {
        error_diagnostic(
            source,
            Span::empty(0),
            format!("{}: {}", diagnostic.path.display(), diagnostic.message),
        )
    }
}

fn error_diagnostic(source: &str, span: Span, message: String) -> Value {
    json!({
        "range": span_range(source, span),
        "severity": 1,
        "source": "lilscript",
        "message": message
    })
}

fn lint_diagnostics(path: &Path, source: &str, findings: Vec<LintDiagnostic>) -> Vec<Value> {
    let current = path.canonicalize().ok();
    findings
        .into_iter()
        .filter(|diagnostic| {
            diagnostic.path == path
                || diagnostic.path.canonicalize().ok().as_deref() == current.as_deref()
        })
        .map(|diagnostic| {
            let severity = match diagnostic.severity {
                DiagnosticSeverity::Error => 1,
                DiagnosticSeverity::Warning => 2,
                DiagnosticSeverity::Hint => 4,
            };
            json!({
                "range": span_range(source, diagnostic.span),
                "severity": severity,
                "source": "lilscript-lint",
                "code": diagnostic.rule,
                "message": diagnostic.message,
                "data": {
                    "evidence": diagnostic.evidence,
                    "help": diagnostic.help,
                    "fix": diagnostic.fix
                }
            })
        })
        .collect()
}

fn formatting_result(params: &Value, documents: &HashMap<String, Document>) -> Value {
    let Some(uri) = request_uri(params) else {
        return Value::Array(Vec::new());
    };
    let Some(document) = documents.get(uri) else {
        return Value::Array(Vec::new());
    };
    let config = file_uri_path(uri)
        .and_then(|path| load_project_config(&path, None).ok())
        .map(|loaded| loaded.config.format)
        .unwrap_or_default();
    if !config.enabled {
        return Value::Array(Vec::new());
    }
    let Ok(formatted) = format_source(&document.text, &config) else {
        return Value::Array(Vec::new());
    };
    if formatted == document.text {
        return Value::Array(Vec::new());
    }
    json!([{
        "range": span_range(&document.text, Span::new(0, document.text.len())),
        "newText": formatted
    }])
}

fn code_action_result(params: &Value, documents: &HashMap<String, Document>) -> Value {
    let Some(uri) = request_uri(params) else {
        return Value::Array(Vec::new());
    };
    let Some(document) = documents.get(uri) else {
        return Value::Array(Vec::new());
    };
    let mut actions = Vec::new();
    if let Some(diagnostics) = params
        .pointer("/context/diagnostics")
        .and_then(Value::as_array)
    {
        for diagnostic in diagnostics {
            let Some(edits) = diagnostic
                .pointer("/data/fix/edits")
                .and_then(Value::as_array)
            else {
                continue;
            };
            let text_edits = edits
                .iter()
                .filter_map(|edit| {
                    let start = edit.pointer("/span/start")?.as_u64()? as usize;
                    let end = edit.pointer("/span/end")?.as_u64()? as usize;
                    let replacement = edit.get("replacement")?.as_str()?;
                    Some(json!({
                        "range": span_range(&document.text, Span::new(start, end)),
                        "newText": replacement
                    }))
                })
                .collect::<Vec<_>>();
            if text_edits.is_empty() {
                continue;
            }
            let mut changes = serde_json::Map::new();
            changes.insert(uri.to_string(), Value::Array(text_edits));
            let rule = diagnostic
                .get("code")
                .and_then(Value::as_str)
                .unwrap_or("lint");
            actions.push(json!({
                "title": format!("Apply {rule} fix"),
                "kind": "quickfix",
                "diagnostics": [diagnostic],
                "isPreferred": true,
                "edit": { "changes": changes }
            }));
        }
    }
    let edits = formatting_result(params, documents);
    if edits.as_array().is_some_and(|edits| !edits.is_empty()) {
        let mut changes = serde_json::Map::new();
        changes.insert(uri.to_string(), edits);
        actions.push(json!({
            "title": "Organize imports and format document",
            "kind": "source.organizeImports",
            "isPreferred": true,
            "edit": { "changes": changes }
        }));
    }
    Value::Array(actions)
}

fn references_result(params: &Value, documents: &HashMap<String, Document>) -> Value {
    let Some(uri) = request_uri(params) else {
        return Value::Array(Vec::new());
    };
    let Some((document, line, character)) = document_position(params, documents) else {
        return Value::Array(Vec::new());
    };
    let Some(offset) = byte_offset(&document.text, line, character) else {
        return Value::Array(Vec::new());
    };
    let spans = semantic_identifier_spans(&document.text, offset);
    Value::Array(
        spans
            .into_iter()
            .map(|span| json!({ "uri": uri, "range": span_range(&document.text, span) }))
            .collect(),
    )
}

fn rename_result(
    params: &Value,
    documents: &HashMap<String, Document>,
) -> Result<Value, (i32, String)> {
    let new_name = string_at(params, "/newName").ok_or_else(|| {
        (
            ErrorCode::InvalidParams as i32,
            "rename requires `newName`".to_string(),
        )
    })?;
    if !valid_identifier(new_name) || keyword_name(new_name) {
        return Err((
            ErrorCode::InvalidParams as i32,
            format!("`{new_name}` is not a valid LilScript identifier"),
        ));
    }
    let uri = request_uri(params).ok_or_else(|| {
        (
            ErrorCode::InvalidParams as i32,
            "rename requires a document URI".to_string(),
        )
    })?;
    let (document, line, character) = document_position(params, documents).ok_or_else(|| {
        (
            ErrorCode::InvalidParams as i32,
            "rename position is outside the open document".to_string(),
        )
    })?;
    let offset = byte_offset(&document.text, line, character).ok_or_else(|| {
        (
            ErrorCode::InvalidParams as i32,
            "rename position is outside the open document".to_string(),
        )
    })?;
    let spans = semantic_identifier_spans(&document.text, offset);
    if spans.is_empty() {
        return Err((
            ErrorCode::InvalidParams as i32,
            "the selected token does not resolve to a renameable symbol".to_string(),
        ));
    }
    let edits = spans
        .into_iter()
        .map(|span| json!({ "range": span_range(&document.text, span), "newText": new_name }))
        .collect::<Vec<_>>();
    let mut changes = serde_json::Map::new();
    changes.insert(uri.to_string(), Value::Array(edits));
    Ok(json!({ "changes": changes }))
}

fn semantic_identifier_spans(source: &str, offset: usize) -> Vec<Span> {
    let Some((_, selected_span)) = word_at(source, offset) else {
        return Vec::new();
    };
    let arena = Bump::new();
    let Ok(program) = parse_source(&arena, source) else {
        return Vec::new();
    };
    let Ok(semantics) = analyze(&program) else {
        return Vec::new();
    };
    // Every identifier with its symbol: the facts are keyed by identifier
    // node, and each node carries its span.
    let mut resolved = Vec::new();
    lilscript::ast_walk::each_identifier(&program, &mut |ident| {
        if let Some(symbol) = semantics.identifier_symbol(ident.id) {
            resolved.push((ident.span, symbol));
        }
    });
    let Some(&(_, selected_symbol)) = resolved.iter().find(|(span, _)| *span == selected_span)
    else {
        return Vec::new();
    };
    let mut spans: Vec<Span> = resolved
        .into_iter()
        .filter(|&(_, symbol)| symbol == selected_symbol)
        .map(|(span, _)| span)
        .collect();
    // An export or import of a declaration's own name visits one node twice.
    spans.sort_by_key(|span| (span.start, span.end));
    spans.dedup();
    spans
}

fn valid_identifier(name: &str) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || matches!(first, b'_' | b'$'))
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$'))
}

fn keyword_name(name: &str) -> bool {
    matches!(
        name,
        "int"
            | "float"
            | "number"
            | "string"
            | "bool"
            | "void"
            | "auto"
            | "func"
            | "struct"
            | "enum"
            | "record"
            | "match"
            | "class"
            | "object"
            | "extends"
            | "super"
            | "return"
            | "init"
            | "if"
            | "else"
            | "while"
            | "for"
            | "of"
            | "in"
            | "break"
            | "continue"
            | "extern"
            | "import"
            | "export"
            | "from"
            | "as"
            | "pure"
            | "true"
            | "false"
            | "null"
            | "new"
            | "is"
            | "async"
            | "generator"
            | "yield"
            | "await"
            | "throw"
            | "try"
            | "catch"
            | "finally"
    )
}

fn semantic_tokens_result(params: &Value, documents: &HashMap<String, Document>) -> Value {
    let Some(uri) = request_uri(params) else {
        return json!({ "data": [] });
    };
    let Some(document) = documents.get(uri) else {
        return json!({ "data": [] });
    };
    let Ok(elements) = lex_lossless(&document.text) else {
        return json!({ "data": [] });
    };
    let mut absolute = Vec::<(u32, u32, u32, u32)>::new();
    for element in &elements {
        match element {
            SyntaxElement::Token(token) => {
                let Some(token_type) = semantic_token_type(&token.kind) else {
                    continue;
                };
                append_semantic_span(&document.text, token.span, token_type, &mut absolute);
            }
            SyntaxElement::Trivia(trivia)
                if matches!(
                    trivia.kind,
                    TriviaKind::LineComment | TriviaKind::BlockComment
                ) =>
            {
                append_semantic_span(&document.text, trivia.span, 9, &mut absolute);
            }
            SyntaxElement::Trivia(_) => {}
        }
    }
    absolute.sort_unstable_by_key(|entry| (entry.0, entry.1));
    let mut data = Vec::with_capacity(absolute.len() * 5);
    let mut previous_line = 0;
    let mut previous_start = 0;
    for (line, start, length, token_type) in absolute {
        let delta_line = line - previous_line;
        let delta_start = if delta_line == 0 {
            start - previous_start
        } else {
            start
        };
        data.extend([delta_line, delta_start, length, token_type, 0]);
        previous_line = line;
        previous_start = start;
    }
    json!({ "data": data })
}

fn semantic_token_type(kind: &TokenKind<'_>) -> Option<u32> {
    Some(match kind {
        TokenKind::Int
        | TokenKind::Float
        | TokenKind::Number
        | TokenKind::String
        | TokenKind::Bool
        | TokenKind::Void
        | TokenKind::Auto => 1,
        TokenKind::IntLiteral(_) | TokenKind::FloatLiteral(_) => 7,
        TokenKind::StringLiteral(_) | TokenKind::TemplateLiteral(_) => 8,
        TokenKind::Ident(_) => 4,
        TokenKind::Func
        | TokenKind::Struct
        | TokenKind::Enum
        | TokenKind::Record
        | TokenKind::Class
        | TokenKind::Return
        | TokenKind::Init
        | TokenKind::If
        | TokenKind::Else
        | TokenKind::While
        | TokenKind::For
        | TokenKind::Of
        | TokenKind::Match
        | TokenKind::Break
        | TokenKind::Continue
        | TokenKind::Extern
        | TokenKind::Import
        | TokenKind::Export
        | TokenKind::From
        | TokenKind::As
        | TokenKind::Pure
        | TokenKind::True
        | TokenKind::False
        | TokenKind::Null
        | TokenKind::New
        | TokenKind::Is => 0,
        _ => return None,
    })
}

fn append_semantic_span(
    source: &str,
    span: Span,
    token_type: u32,
    tokens: &mut Vec<(u32, u32, u32, u32)>,
) {
    let mut segment_start = span.start;
    for (relative, ch) in source[span.start..span.end].char_indices() {
        if ch != '\n' {
            continue;
        }
        append_semantic_segment(
            source,
            segment_start,
            span.start + relative,
            token_type,
            tokens,
        );
        segment_start = span.start + relative + 1;
    }
    append_semantic_segment(source, segment_start, span.end, token_type, tokens);
}

fn append_semantic_segment(
    source: &str,
    start: usize,
    end: usize,
    token_type: u32,
    tokens: &mut Vec<(u32, u32, u32, u32)>,
) {
    if start >= end {
        return;
    }
    let (line, character) = position_pair(source, start);
    let length = source[start..end].encode_utf16().count() as u32;
    tokens.push((line, character, length, token_type));
}

fn file_uri_path(uri: &str) -> Option<PathBuf> {
    let encoded = uri.strip_prefix("file://")?;
    let bytes = encoded.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let high = hex_value(bytes[index + 1])?;
            let low = hex_value(bytes[index + 2])?;
            decoded.push(high * 16 + low);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).ok().map(PathBuf::from)
}

const fn hex_value(value: u8) -> Option<u8> {
    match value {
        b'0'..=b'9' => Some(value - b'0'),
        b'a'..=b'f' => Some(value - b'a' + 10),
        b'A'..=b'F' => Some(value - b'A' + 10),
        _ => None,
    }
}

fn completion_result(source: Option<&str>) -> Value {
    let mut items = vec![
        keyword("int", "Signed 32-bit integer type"),
        keyword("float", "IEEE-754 binary64 type"),
        keyword("number", "JavaScript-compatible IEEE-754 binary64 type"),
        keyword("enum", "Compact closed set of named variants"),
        keyword("record", "Open homogeneous string-keyed record literal"),
        keyword("match", "Exhaustive enum match expression"),
        keyword("of", "Iterate array or typed-array values"),
        keyword("string", "Immutable UTF-8 string type"),
        keyword("bool", "Boolean type"),
        keyword("auto", "Infer a declaration type from its initializer"),
        keyword("void", "No-value return type"),
        keyword("Map", "Typed mutable key/value collection"),
        keyword("Record", "Open homogeneous string-keyed object type"),
        keyword("Set", "Typed mutable unique-value collection"),
        keyword("ArrayBuffer", "Fixed-length byte storage"),
        keyword(
            "SharedArrayBuffer",
            "Fixed-length storage shared by byte views",
        ),
        keyword("Int8Array", "Signed 8-bit buffer view"),
        keyword("Uint8Array", "Unsigned byte buffer view"),
        keyword("Uint8ClampedArray", "Clamped unsigned byte buffer view"),
        keyword("Int16Array", "Signed 16-bit buffer view"),
        keyword("Uint16Array", "Unsigned 16-bit buffer view"),
        keyword("Int32Array", "Signed 32-bit buffer view"),
        keyword("Uint32Array", "Unsigned 32-bit buffer view"),
        keyword("Float32Array", "IEEE-754 single-precision buffer view"),
        keyword("Float64Array", "IEEE-754 double-precision buffer view"),
        keyword("Symbol", "Unique opaque identity value"),
        keyword("Regex", "JavaScript ECMAScript regular expression"),
        keyword("Task", "Typed asynchronous value"),
        keyword("Generator", "Typed synchronous yielded-value iterator"),
        keyword("async", "Declare a JavaScript-target asynchronous function"),
        keyword("generator", "Declare a JavaScript-target generator function"),
        keyword("yield", "Suspend a generator and produce its next value"),
        keyword("extends", "Inherit fields and non-virtual methods from one base class"),
        keyword("super", "Invoke the checked base constructor first"),
        keyword("await", "Unwrap a Task<T> inside an async function"),
        keyword("throw", "Raise a JavaScript-target exception"),
        keyword("try", "Start a structured exception region"),
        keyword("catch", "Handle a thrown or rejected JavaScript value"),
        keyword("finally", "Run a block for every completion path"),
        keyword("null", "Absent value for an explicitly nullable type"),
        keyword("is", "Narrow a union member with a portable runtime check"),
        keyword("return", "Return from the current function"),
        keyword("new", "Construct a class value"),
        keyword("object", "Declare a closed public object with ABI keys"),
        keyword("extern", "Declare a typed host boundary"),
        keyword("import", "Import exported bindings from a LilScript module"),
        keyword("export", "Expose a module binding to importers"),
        keyword("pure", "Require a function to be side-effect free"),
        keyword("debug", "Mark a void function or extern as strippable logging"),
        snippet("import", "import { ${1:name} } from \"${2:./module}\";", "Named module import"),
        snippet("export function", "export ${1:int} ${2:name}(${3:int} ${4:value}) {\n  return ${4:value};\n}", "Exported typed function"),
        snippet("pure function", "pure ${1:int} ${2:name}(${3:int} ${4:value}) {\n  return ${4:value};\n}", "Checked side-effect-free function"),
        snippet("struct", "struct ${1:Name} {\n  ${2:int} ${3:field};\n}", "Struct declaration"),
        snippet("class", "class ${1:Name} {\n  ${2:int} ${3:field};\n\n  init(${2:int} ${3:field}) {\n    this.${3:field} = ${3:field};\n  }\n}", "Class declaration"),
        snippet("object", "object ${1:Api} {\n  ${2:int} ${3:method}(${4:int} ${5:value}) {\n    return ${5:value};\n  }\n}", "Closed public object"),
        snippet("extern class", "extern class ${1:Document} {\n  ${2:string} ${3:title};\n  ${4:void} ${5:method}(${6:string} ${7:value});\n}", "Typed JavaScript host interface"),
        snippet("extern global", "extern ${1:Document} ${2:document};", "Typed JavaScript host global"),
        snippet("function", "${1:int} ${2:name}(${3:int} ${4:value}) {\n  return ${4:value};\n}", "Typed function"),
        snippet("async function", "async ${1:int} ${2:name}(${3:int} ${4:value}) {\n  return await Task.resolve(${4:value});\n}", "Typed asynchronous function"),
        snippet("generator function", "generator ${1:int} ${2:values}(${3:int} ${4:stop}) {\n  for (int index = 0; index < ${4:stop}; index++) {\n    yield index;\n  }\n}", "Typed synchronous generator"),
        snippet("derived class", "class ${1:Child} extends ${2:Base} {\n  init(${3:int} ${4:value}) {\n    super(${4:value});\n  }\n}", "Flattened non-virtual class inheritance"),
        snippet("try/catch", "try {\n  ${1}\n} catch (auto ${2:error}) {\n  ${3}\n} finally {\n  ${4}\n}", "Structured JavaScript exception handling"),
        snippet("if", "if (${1:condition}) {\n  ${2}\n}", "Conditional block"),
        snippet("for", "for (int ${1:index} = 0; ${1:index} < ${2:length}; ${1:index}++) {\n  ${3}\n}", "Counted loop"),
        snippet("while", "while (${1:condition}) {\n  ${2}\n}", "While loop"),
        snippet("map", "map((${1:int} ${2:value}) => ${3:value})", "Typed array map"),
        snippet("filter", "filter((${1:int} ${2:value}) => ${3:condition})", "Typed array filter"),
        snippet("reduce", "reduce((${1:int} ${2:total}, ${1:int} ${3:value}) => ${2:total} + ${3:value}, ${4:0})", "Typed array reduction"),
        snippet("Map", "Map<${1:string}, ${2:int}> ${3:values} = new Map();", "Typed map declaration"),
        snippet("Set", "Set<${1:int}> ${2:values} = new Set();", "Typed set declaration"),
        snippet("Uint8Array", "Uint8Array ${1:bytes} = new Uint8Array(${2:length});", "Unsigned byte view declaration"),
        snippet("Float32Array", "Float32Array ${1:values} = new Float32Array(${2:length});", "Single-precision float view declaration"),
        snippet("Int32Array", "Int32Array ${1:values} = new Int32Array(${2:length});", "Signed 32-bit view declaration"),
        snippet(
            "Regex",
            "Regex ${1:pattern} = new Regex(\"${2:pattern}\", \"${3:i}\");",
            "ECMAScript regular expression declaration",
        ),
        snippet(
            "dynamic import",
            "import(\"${1:./feature}\").then((auto ${2:module}) => ${2:module}.${3:run}()).catch((auto error) => print(error.message));",
            "Load a typed lazy module with explicit failure handling",
        ),
        snippet(
            "Math.imul",
            "Math.imul(${1:left}, ${2:right})",
            "Exact low-32-bit integer multiplication",
        ),
        snippet(
            "toUnsignedString",
            "toUnsignedString(${1:36})",
            "Format an integer's unsigned 32-bit bit pattern",
        ),
        function_item("print", "Portable observable output intrinsic"),
    ];

    if let Some(source) = source {
        append_document_completions(source, &mut items);
    }
    json!({ "isIncomplete": false, "items": items })
}

fn keyword(label: &str, detail: &str) -> Value {
    json!({ "label": label, "kind": 14, "detail": detail })
}

fn function_item(label: &str, detail: &str) -> Value {
    json!({ "label": label, "kind": 3, "detail": detail })
}

fn snippet(label: &str, insert_text: &str, detail: &str) -> Value {
    json!({
        "label": label,
        "kind": 15,
        "detail": detail,
        "insertText": insert_text,
        "insertTextFormat": 2
    })
}

fn append_document_completions(source: &str, items: &mut Vec<Value>) {
    let arena = Bump::new();
    let Ok(program) = parse_source(&arena, source) else {
        return;
    };
    for import in program.imports {
        for specifier in import.specifiers {
            items.push(json!({
                "label": specifier.local.name,
                "kind": 6,
                "detail": format!("imported from {}", import.source)
            }));
        }
    }
    for import in program.foreign_imports {
        for specifier in import.specifiers {
            items.push(json!({
                "label": specifier.local.name,
                "kind": 6,
                "detail": format!("typed foreign import from {}", import.source)
            }));
        }
    }
    for item in program.items {
        let entry = match item {
            Item::Enum(decl) => {
                json!({ "label": decl.name.name, "kind": 13, "detail": "LilScript enum" })
            }
            Item::Struct(decl) => {
                json!({ "label": decl.name.name, "kind": 22, "detail": "LilScript struct" })
            }
            Item::Class(decl) => {
                json!({
                    "label": decl.name.name,
                    "kind": 7,
                    "detail": "LilScript class"
                })
            }
            Item::ExternClass(decl) => {
                json!({ "label": decl.name.name, "kind": 7, "detail": "LilScript host interface" })
            }
            Item::Function(decl) => {
                json!({ "label": decl.name.name, "kind": 3, "detail": "LilScript function" })
            }
            Item::Extern(decl) => {
                json!({ "label": decl.name.name, "kind": 3, "detail": "LilScript extern function" })
            }
            Item::ExternGlobal(decl) => {
                json!({ "label": decl.name.name, "kind": 6, "detail": "LilScript host global" })
            }
            Item::Stmt(Stmt::VarDecl(decl, ..)) => {
                json!({ "label": decl.name.name, "kind": 6, "detail": "LilScript binding" })
            }
            Item::Stmt(_) => continue,
        };
        items.push(entry);
    }
}

fn hover_result(params: &Value, documents: &HashMap<String, Document>) -> Value {
    let Some((document, line, character)) = document_position(params, documents) else {
        return Value::Null;
    };
    let Some(offset) = byte_offset(&document.text, line, character) else {
        return Value::Null;
    };
    let Some((word, span)) = word_at(&document.text, offset) else {
        return Value::Null;
    };
    let Some(description) = language_help(word) else {
        return Value::Null;
    };
    json!({
        "contents": {
            "kind": "markdown",
            "value": format!("`{word}`\n\n{description}")
        },
        "range": span_range(&document.text, span)
    })
}

fn language_help(word: &str) -> Option<&'static str> {
    Some(match word {
        "int" => "Signed 32-bit integer. Ordinary multiplication follows JavaScript number multiplication followed by i32 normalization.",
        "Math" => "Built-in numeric namespace containing the explicit `Math.imul(int, int)` intrinsic.",
        "imul" => "Returns the exact low 32 bits of two integer operands. The compiler preserves explicit calls and never introduces them for ordinary `*`.",
        "toUnsignedString" => "Formats an int's unsigned 32-bit bit pattern with a radix from 2 through 36.",
        "toString" => "Formats a signed int with a radix from 2 through 36.",
        "float" => "IEEE-754 binary64 floating-point value.",
        "number" => "JavaScript-compatible IEEE-754 binary64 number; unlike `int`, arithmetic does not insert wrapping i32 coercions.",
        "enum" => "Declares a compact closed set of named variants.",
        "record" => "Creates a plain open record with statically homogeneous values.",
        "Record" => "Open string-keyed record type. Missing reads return `T?`, while direct writes require `T`.",
        "Object" => "Typed record namespace with `keys`, `values`, `hasOwn`, and `assign`.",
        "JSON" => "JSON namespace. `stringify` supports the portable scalar, array, and record subset; `parse` returns JavaScript-only `JsValue`.",
        "match" => "Selects an expression arm and requires exhaustive enum coverage.",
        "of" => "Iterates array or typed-array elements with live array-length semantics.",
        "string" => "Immutable UTF-8 text value.",
        "bool" => "Boolean value: `true` or `false`.",
        "Map" => "Invariant typed key/value collection with `get`, `set`, `has`, `delete`, `clear`, and `size`.",
        "Set" => "Invariant typed unique-value collection with `add`, `has`, `delete`, `clear`, and `size`.",
        "ArrayBuffer" => "Fixed-length byte storage. Create typed views such as `Uint8Array` or `Float32Array`.",
        "SharedArrayBuffer" => "Fixed-length storage shared by views; host security policy controls browser availability.",
        "Int8Array" => "Signed 8-bit view with indexed access, copy slices, and zero-copy subarrays.",
        "Uint8Array" => "Unsigned byte view with indexed access, copy slices, and zero-copy subarrays.",
        "Uint8ClampedArray" => "Unsigned byte view that clamps stores into the 0..255 range.",
        "Int16Array" => "Signed 16-bit view with indexed access, copy slices, and zero-copy subarrays.",
        "Uint16Array" => "Unsigned 16-bit view with indexed access, copy slices, and zero-copy subarrays.",
        "Int32Array" => "Signed 32-bit view with indexed access, copy slices, and zero-copy subarrays.",
        "Uint32Array" => "Unsigned 32-bit view exposed as `int` using ToInt32 bit-pattern semantics.",
        "Float32Array" => "IEEE-754 single-precision view with indexed access, copy slices, and zero-copy subarrays.",
        "Float64Array" => "IEEE-754 double-precision view with indexed access, copy slices, and zero-copy subarrays.",
        "Symbol" => "Unique opaque identity value for map keys and event channels.",
        "Regex" => "JavaScript-only ECMAScript regular expression. Use `test(string)` and inspect `source`, `flags`, `global`, `ignoreCase`, `multiline`, `dotAll`, `sticky`, or `unicode`.",
        "Task" => "Typed asynchronous value returned by dynamic module imports. Chain `then`, `catch`, and `finally` without an untyped Promise boundary.",
        "Generator" => "Typed synchronous iterator returned by a generator function and consumed directly by `for...of` or `yield*`.",
        "async" => "Declares a JavaScript-target function whose call returns `Task<T>` while its body returns `T`.",
        "generator" => "Declares a JavaScript-target function whose call returns `Generator<T>` while `yield` values have type `T`.",
        "yield" => "Produces one checked generator element; `yield*` delegates to an array, typed array, or compatible generator.",
        "extends" => "Declares non-virtual single inheritance with a flattened base-first field layout. Inherited members cannot be overridden.",
        "super" => "Calls a derived class's base constructor. It must be first and is required exactly once when the base declares `init`.",
        "await" => "Unwraps `Task<T>` to `T`; valid only inside an async function or method.",
        "throw" => "Throws any non-void value on the JavaScript target.",
        "try" => "Starts structured exception handling and requires catch, finally, or both.",
        "catch" => "Handles a general `JsValue`; use `(auto error)`, `(JsValue error)`, or omit the binding.",
        "finally" => "Runs for normal completion, throw, return, break, and continue.",
        "auto" => "Infers the binding type from its required initializer.",
        "null" => "Absent value assignable only to an explicitly nullable `T?` type.",
        "is" => "Checks a portable runtime type category and narrows a union binding in the selected branch.",
        "struct" => "Declares a positional value aggregate eligible for scalar replacement.",
        "class" => "Declares a nominal reference type with fields, one `init`, methods, and optional non-virtual single inheritance.",
        "object" => "Declares a closed public object whose keys are ABI and whose method bodies are ordinary private functions.",
        "init" => "Declares the constructor body for a class.",
        "extern" => "Declares a typed function, host interface, or host global. JavaScript host member names remain exact and are emitted without wrappers.",
        "import" => "Adds a relative `.lil` module to the closed-world compilation graph and binds selected exports.",
        "export" => "Makes a top-level module binding available to named imports without forcing it to remain in the final bundle.",
        "pure" => "Asserts that a function has no observable side effects; the compiler rejects a violated contract and infers purity without it.",
        "debug" => "Before `void` or `extern void`: the function's calls are strippable logging or assertions, dropped under `javascript.strip_debug` (their arguments are still evaluated), never because they are pure.",
        "map" => "Transforms every array element with a statically typed callback.",
        "filter" => "Returns elements for which a typed callback returns `true`.",
        "reduce" => "Combines array elements into one typed accumulator value.",
        "forEach" => "Invokes a typed callback for each array element.",
        "push" => "Appends one typed element and returns the new array length.",
        "pop" => "Removes and returns the final typed array element.",
        "includes" => "Tests whether a string contains another string.",
        "startsWith" => "Tests a string prefix.",
        "endsWith" => "Tests a string suffix.",
        "charCodeAt" => "Returns the UTF-16 code unit at an integer string index, or zero outside the string.",
        "toUpperCase" => "Returns an uppercase string.",
        "toLowerCase" => "Returns a lowercase string.",
        "abs" => "Returns the absolute value of a float.",
        "floor" => "Rounds a float toward negative infinity.",
        "ceil" => "Rounds a float toward positive infinity.",
        "min" => "Returns the smaller of two floats with JavaScript Math.min semantics.",
        "max" => "Returns the larger of two floats with JavaScript Math.max semantics.",
        "print" => "Portable output intrinsic supported by JavaScript and native targets.",
        _ => return None,
    })
}

fn document_symbol_result(params: &Value, documents: &HashMap<String, Document>) -> Value {
    let Some(uri) = request_uri(params) else {
        return json!([]);
    };
    let Some(document) = documents.get(uri) else {
        return json!([]);
    };
    let arena = Bump::new();
    let Ok(program) = parse_source(&arena, &document.text) else {
        return json!([]);
    };
    let mut symbols = Vec::new();
    for item in program.items {
        match item {
            Item::Enum(decl) => symbols.push(document_symbol(
                &document.text,
                decl.name.name,
                10,
                decl.span,
                decl.name.span,
                decl.variants
                    .iter()
                    .map(|variant| {
                        document_symbol(
                            &document.text,
                            variant.name.name,
                            22,
                            variant.name.span,
                            variant.name.span,
                            Vec::new(),
                        )
                    })
                    .collect(),
            )),
            Item::Struct(decl) => symbols.push(document_symbol(
                &document.text,
                decl.name.name,
                23,
                decl.span,
                decl.name.span,
                decl.fields
                    .iter()
                    .map(|field| {
                        document_symbol(
                            &document.text,
                            field.name.name,
                            8,
                            field.span,
                            field.name.span,
                            Vec::new(),
                        )
                    })
                    .collect(),
            )),
            Item::Class(decl) => {
                let children = decl
                    .members
                    .iter()
                    .map(|member| match member {
                        ClassMember::Field(field) => document_symbol(
                            &document.text,
                            field.name.name,
                            8,
                            field.span,
                            field.name.span,
                            Vec::new(),
                        ),
                        ClassMember::Constructor(constructor) => document_symbol(
                            &document.text,
                            "init",
                            9,
                            constructor.span,
                            constructor.span,
                            Vec::new(),
                        ),
                        ClassMember::Method(method) => document_symbol(
                            &document.text,
                            method.name.name,
                            6,
                            method.span,
                            method.name.span,
                            Vec::new(),
                        ),
                    })
                    .collect();
                symbols.push(document_symbol(
                    &document.text,
                    decl.name.name,
                    5,
                    decl.span,
                    decl.name.span,
                    children,
                ));
            }
            Item::ExternClass(decl) => {
                let children = decl
                    .members
                    .iter()
                    .map(|member| match member {
                        ExternClassMember::Field(field) => document_symbol(
                            &document.text,
                            field.name.name,
                            8,
                            field.span,
                            field.name.span,
                            Vec::new(),
                        ),
                        ExternClassMember::Method(method) => document_symbol(
                            &document.text,
                            method.name.name,
                            6,
                            method.span,
                            method.name.span,
                            Vec::new(),
                        ),
                        ExternClassMember::Constructor(constructor) => document_symbol(
                            &document.text,
                            "init",
                            9,
                            constructor.span,
                            constructor.span,
                            Vec::new(),
                        ),
                    })
                    .collect();
                symbols.push(document_symbol(
                    &document.text,
                    decl.name.name,
                    5,
                    decl.span,
                    decl.name.span,
                    children,
                ));
            }
            Item::Function(decl) => symbols.push(document_symbol(
                &document.text,
                decl.name.name,
                12,
                decl.span,
                decl.name.span,
                Vec::new(),
            )),
            Item::Extern(decl) => symbols.push(document_symbol(
                &document.text,
                decl.name.name,
                12,
                decl.span,
                decl.name.span,
                Vec::new(),
            )),
            Item::ExternGlobal(decl) => symbols.push(document_symbol(
                &document.text,
                decl.name.name,
                13,
                decl.span,
                decl.name.span,
                Vec::new(),
            )),
            Item::Stmt(Stmt::VarDecl(decl, ..)) => symbols.push(document_symbol(
                &document.text,
                decl.name.name,
                13,
                decl.span,
                decl.name.span,
                Vec::new(),
            )),
            Item::Stmt(_) => {}
        }
    }
    Value::Array(symbols)
}

fn document_symbol(
    source: &str,
    name: &str,
    kind: u8,
    span: Span,
    selection: Span,
    children: Vec<Value>,
) -> Value {
    json!({
        "name": name,
        "kind": kind,
        "range": span_range(source, span),
        "selectionRange": span_range(source, selection),
        "children": children
    })
}

fn request_uri(params: &Value) -> Option<&str> {
    string_at(params, "/textDocument/uri")
}

fn document_position<'a>(
    params: &Value,
    documents: &'a HashMap<String, Document>,
) -> Option<(&'a Document, u32, u32)> {
    let uri = request_uri(params)?;
    let document = documents.get(uri)?;
    let line = params.pointer("/position/line")?.as_u64()? as u32;
    let character = params.pointer("/position/character")?.as_u64()? as u32;
    Some((document, line, character))
}

fn string_at<'a>(value: &'a Value, pointer: &str) -> Option<&'a str> {
    value.pointer(pointer)?.as_str()
}

fn integer_at(value: &Value, pointer: &str) -> Option<i64> {
    value.pointer(pointer)?.as_i64()
}

fn span_range(source: &str, span: Span) -> Value {
    json!({
        "start": position_at(source, span.start),
        "end": position_at(source, span.end.max(span.start + usize::from(span.start < source.len())))
    })
}

fn position_at(source: &str, requested_offset: usize) -> Value {
    let (line, character) = position_pair(source, requested_offset);
    json!({ "line": line, "character": character })
}

fn position_pair(source: &str, requested_offset: usize) -> (u32, u32) {
    let mut offset = requested_offset.min(source.len());
    while !source.is_char_boundary(offset) {
        offset -= 1;
    }
    let mut line = 0_u32;
    let mut character = 0_u32;
    for ch in source[..offset].chars() {
        if ch == '\n' {
            line += 1;
            character = 0;
        } else {
            character += ch.len_utf16() as u32;
        }
    }
    (line, character)
}

fn byte_offset(source: &str, requested_line: u32, requested_character: u32) -> Option<usize> {
    let mut line = 0_u32;
    let mut character = 0_u32;
    for (offset, ch) in source.char_indices() {
        if line == requested_line && character >= requested_character {
            return Some(offset);
        }
        if ch == '\n' {
            if line == requested_line {
                return Some(offset);
            }
            line += 1;
            character = 0;
        } else if line == requested_line {
            character += ch.len_utf16() as u32;
        }
    }
    (line == requested_line).then_some(source.len())
}

fn word_at(source: &str, offset: usize) -> Option<(&str, Span)> {
    let bytes = source.as_bytes();
    let mut start = offset.min(bytes.len());
    while start > 0 && is_identifier_byte(bytes[start - 1]) {
        start -= 1;
    }
    let mut end = offset.min(bytes.len());
    while end < bytes.len() && is_identifier_byte(bytes[end]) {
        end += 1;
    }
    (start < end).then_some((&source[start..end], Span::new(start, end)))
}

const fn is_identifier_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$'
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_byte_spans_to_utf16_positions() {
        let source = "string value=\"😀\";\nint bad=1;";
        assert_eq!(
            position_at(source, source.find("bad").unwrap()),
            json!({ "line": 1, "character": 4 })
        );
    }

    #[test]
    fn returns_compiler_diagnostics() {
        let result = diagnostics(None, "int value=\"wrong\";");
        assert_eq!(result.len(), 1);
        assert!(result[0]["message"]
            .as_str()
            .unwrap()
            .contains("expected `int`"));
    }

    #[test]
    fn identifies_hover_words() {
        let source = "int[] values=[1];values.map((int value)=>value);";
        let offset = source.find("map").unwrap() + 1;
        assert_eq!(word_at(source, offset).unwrap().0, "map");
        assert!(language_help("map").unwrap().contains("array element"));
    }

    #[test]
    fn semantic_navigation_respects_shadowed_bindings() {
        let source = "int value=1;int read(){int value=2;return value;}print(value);";
        let global = source.find("value").unwrap() + 1;
        let local = source[source.find("read").unwrap()..]
            .find("value")
            .unwrap()
            + source.find("read").unwrap()
            + 1;

        assert_eq!(semantic_identifier_spans(source, global).len(), 2);
        assert_eq!(semantic_identifier_spans(source, local).len(), 2);
        assert_ne!(
            semantic_identifier_spans(source, global),
            semantic_identifier_spans(source, local)
        );
    }

    #[test]
    fn emits_delta_encoded_semantic_tokens() {
        let uri = "file:///tmp/semantic.lil";
        let mut documents = HashMap::new();
        documents.insert(
            uri.to_string(),
            Document {
                text: "// note\nint value=1;".to_string(),
                version: None,
            },
        );
        let tokens = semantic_tokens_result(&json!({ "textDocument": { "uri": uri } }), &documents);
        let data = tokens["data"].as_array().unwrap();
        assert_eq!(data.len() % 5, 0);
        assert!(data.len() >= 20);
    }

    #[test]
    fn lexer_accepts_documented_completion_keywords() {
        assert!(lilscript::lexer::lex(
            "struct Point{int? x;}Point? point=null;bool text=point is string;"
        )
        .is_ok());
        assert!(completion_result(None)["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["label"] == "Math.imul"));
        assert!(completion_result(None)["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["label"] == "toUnsignedString"));
    }

    #[test]
    fn resolves_modules_for_saved_document_diagnostics() {
        let directory =
            std::env::temp_dir().join(format!("lilscript-lsp-module-test-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(
            directory.join("math.lil"),
            "export pure int square(int value){return value*value;}",
        )
        .unwrap();
        let main = directory.join("main.lil");
        let source = "import {square as sq} from \"./math\";print(sq(4));";
        std::fs::write(&main, source).unwrap();
        let uri = format!("file://{}", main.display());

        assert!(diagnostics(Some(&uri), source).is_empty());
        let completions = completion_result(Some(source));
        assert!(completions["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["label"] == "sq"));
        std::fs::remove_dir_all(directory).unwrap();
    }

    /// A saved file in its own directory, removed when the test ends.
    struct SavedFile {
        directory: PathBuf,
        uri: String,
    }

    impl SavedFile {
        fn new(name: &str, source: &str) -> Self {
            let directory =
                std::env::temp_dir().join(format!("lilscript-lsp-{name}-{}", std::process::id()));
            std::fs::create_dir_all(&directory).unwrap();
            let path = directory.join("main.lil");
            std::fs::write(&path, source).unwrap();
            let uri = format!("file://{}", path.display());
            Self { directory, uri }
        }
    }

    impl Drop for SavedFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.directory);
        }
    }

    fn range_text<'a>(source: &'a str, diagnostic: &Value) -> &'a str {
        let offset = |position: &Value| {
            byte_offset(
                source,
                position["line"].as_u64().unwrap() as u32,
                position["character"].as_u64().unwrap() as u32,
            )
            .unwrap()
        };
        &source[offset(&diagnostic["range"]["start"])..offset(&diagnostic["range"]["end"])]
    }

    #[test]
    fn reports_the_compilers_unsupported_refusals_with_spans() {
        let source = "extern class Host{}class Loader extends Host{}print(1);";
        let saved = SavedFile::new("unsupported", source);
        for result in [
            diagnostics(Some(&saved.uri), source),
            diagnostics(None, source),
        ] {
            assert_eq!(result.len(), 1, "{result:?}");
            assert_eq!(result[0]["source"], "lilscript");
            assert_eq!(
                result[0]["message"],
                "unsupported source: a class with a host ancestor needs an init"
            );
            assert_eq!(
                range_text(source, &result[0]),
                "class Loader extends Host{}"
            );
        }
    }

    #[test]
    fn checks_the_open_buffer_rather_than_the_saved_file() {
        let saved = SavedFile::new("buffer", "int broken=\"wrong\";");
        assert!(diagnostics(Some(&saved.uri), "int fixed=1;print(fixed);").is_empty());

        let source = "print(1);int broken=\"wrong\";";
        let result = diagnostics(Some(&saved.uri), source);
        assert_eq!(result.len(), 1, "{result:?}");
        assert!(result[0]["message"]
            .as_str()
            .unwrap()
            .contains("expected `int`"));
        assert_eq!(range_text(source, &result[0]), "\"wrong\"");
    }

    #[test]
    fn a_refusal_in_an_imported_module_names_that_module() {
        let saved = SavedFile::new("imported", "");
        std::fs::write(
            saved.directory.join("math.lil"),
            "export int half=\"wrong\";",
        )
        .unwrap();
        let source = "import {half} from \"./math\";print(half);";
        let result = diagnostics(Some(&saved.uri), source);
        assert_eq!(result.len(), 1, "{result:?}");
        let message = result[0]["message"].as_str().unwrap();
        assert!(message.contains("math.lil: "), "{message}");
        assert!(message.contains("expected `int`"), "{message}");
        assert_eq!(
            result[0]["range"]["start"],
            json!({ "line": 0, "character": 0 })
        );
    }

    #[test]
    fn publishes_lint_findings_from_the_same_check() {
        let source = "int example(){return 1;print(2);}print(example());";
        let saved = SavedFile::new("lint", source);
        let result = diagnostics(Some(&saved.uri), source);
        let unreachable = result
            .iter()
            .find(|diagnostic| diagnostic["code"] == "correctness/unreachable-code")
            .unwrap();
        assert_eq!(unreachable["source"], "lilscript-lint");
        assert_eq!(range_text(source, unreachable), "print(2)");
        assert_eq!(
            unreachable["data"]["fix"]["applicability"],
            "machine-applicable"
        );
    }
}
