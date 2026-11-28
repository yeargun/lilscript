//! Editor semantics over the same configured graph, including unsaved imports.
use super::*;
use lilscript::module::SourceOverride;
use lilscript::{configured_entries, CheckedProgram, GraphSession};
use std::collections::{BTreeMap, BTreeSet};

pub(super) struct GraphClient<'a> {
    session: GraphSession<'a>,
    pub reset: bool,
}
impl<'a> GraphClient<'a> {
    pub fn new(arena: &'a Bump) -> Self {
        Self {
            session: GraphSession::new(arena),
            reset: false,
        }
    }

    fn inspect<R>(
        &mut self,
        uri: &str,
        documents: &HashMap<String, Document>,
        client: impl for<'v> FnOnce(&CheckedProgram<'v, 'a, 'a>, usize) -> R,
    ) -> Result<Option<R>, String> {
        let Some(path) = file_uri_path(uri).filter(|path| path.is_file()) else {
            return Ok(None);
        };
        let config = load_project_config(&path, None)
            .map_err(|error| error.to_string())?
            .config;
        let entries = configured_entries(&path, &config);
        let buffers = buffers(documents);
        let overrides = buffers
            .iter()
            .map(|(path, source)| SourceOverride { path, source })
            .collect::<Vec<_>>();
        let canonical = path.canonicalize().map_err(|error| error.to_string())?;
        let result = self
            .session
            .inspect(&entries, &overrides, &path, &config, |checked| {
                checked
                    .modules
                    .modules
                    .iter()
                    .position(|module| module.path == canonical)
                    .map(|module| client(checked, module))
            })
            .map_err(|error| error.to_string());
        self.reset |= self.session.needs_new_epoch(&config);
        result
    }

    /// One check per configured entry graph, followed by diagnostics for every
    /// open member. Editing/closing a dependency therefore refreshes its users.
    pub fn publish(
        &mut self,
        connection: &Connection,
        documents: &HashMap<String, Document>,
        focus: &str,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let buffers = buffers(documents);
        let overrides = buffers
            .iter()
            .map(|(path, source)| SourceOverride { path, source })
            .collect::<Vec<_>>();
        let mut groups = BTreeSet::new();
        let mut uris = documents.keys().collect::<Vec<_>>();
        uris.sort();
        for uri in uris {
            let document = &documents[uri];
            let Some(path) = file_uri_path(uri).filter(|path| path.is_file()) else {
                publish(connection, uri, document, diagnostics(None, &document.text))?;
                continue;
            };
            let loaded = match load_project_config(&path, None) {
                Ok(loaded) => loaded,
                Err(error) => {
                    publish(
                        connection,
                        uri,
                        document,
                        vec![error_diagnostic(
                            &document.text,
                            Span::empty(0),
                            error.to_string(),
                        )],
                    )?;
                    continue;
                }
            };
            let entries = configured_entries(&path, &loaded.config);
            if !groups.insert(format!("{:?}:{entries:?}", loaded.path)) {
                continue;
            }
            let selected = file_uri_path(focus).unwrap_or_else(|| path.clone());
            let result =
                self.session
                    .inspect(&entries, &overrides, &selected, &loaded.config, |checked| {
                        let findings = match lint_checked(checked, &loaded.config) {
                            Ok(findings) => findings,
                            Err(error) => {
                                return BTreeMap::from([(
                                    path.clone(),
                                    vec![error_diagnostic(
                                        &document.text,
                                        Span::empty(0),
                                        error.to_string(),
                                    )],
                                )])
                            }
                        };
                        let mut by_path = BTreeMap::<PathBuf, Vec<LintDiagnostic>>::new();
                        for finding in findings {
                            by_path
                                .entry(finding.path.clone())
                                .or_default()
                                .push(finding);
                        }
                        checked
                            .modules
                            .modules
                            .iter()
                            .map(|module| {
                                (
                                    module.path.clone(),
                                    lint_diagnostics(
                                        &module.path,
                                        module.source,
                                        by_path.remove(&module.path).unwrap_or_default(),
                                    ),
                                )
                            })
                            .collect::<BTreeMap<_, _>>()
                    });
            self.reset |= self.session.needs_new_epoch(&loaded.config);
            match result {
                Ok(findings) => {
                    for (other_uri, other) in documents {
                        if let Some(path) =
                            file_uri_path(other_uri).and_then(|path| path.canonicalize().ok())
                        {
                            if let Some(diagnostics) = findings.get(&path) {
                                publish(connection, other_uri, other, diagnostics.clone())?;
                            }
                        }
                    }
                }
                Err(error) => {
                    // Collect multi-error semantic diagnostics when available so
                    // open editors see every independent error in one pass.
                    let multi = self
                        .session
                        .check_diagnostics(&entries, &overrides, &loaded.config)
                        .ok()
                        .filter(|list| !list.is_empty());
                    let mut by_path = BTreeMap::<PathBuf, Vec<Value>>::new();
                    if let Some(errors) = multi {
                        for err in errors {
                            let canonical = PathBuf::from(&err.path)
                                .canonicalize()
                                .unwrap_or_else(|_| PathBuf::from(&err.path));
                            let diag = error_diagnostic(&err.source, err.span, err.message);
                            by_path.entry(canonical).or_default().push(diag);
                        }
                    }
                    // Report on each open document belonging to this configured
                    // graph, so a dependency's error cannot leave stale success.
                    for (other_uri, other) in documents {
                        let Some(other_path) = file_uri_path(other_uri) else {
                            continue;
                        };
                        let same = load_project_config(&other_path, None).ok().is_some_and(
                            |other_config| {
                                other_config.path == loaded.path
                                    && configured_entries(&other_path, &other_config.config)
                                        == entries
                            },
                        );
                        if same {
                            let canonical = other_path
                                .canonicalize()
                                .unwrap_or_else(|_| other_path.clone());
                            let list = if !by_path.is_empty() {
                                by_path.get(&canonical).cloned().unwrap_or_default()
                            } else {
                                vec![compiler_diagnostic(Some(&other_path), &other.text, &error)]
                            };
                            publish(connection, other_uri, other, list)?;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    pub fn completion(&mut self, params: &Value, documents: &HashMap<String, Document>) -> Value {
        let uri = request_uri(params).unwrap_or("");
        let source = documents.get(uri).map(|document| document.text.as_str());
        let mut result = completion_result(source);
        let details = self.inspect(uri, documents, |checked, module| {
            let view = checked.semantics.view(module).unwrap();
            let mut details = BTreeMap::new();
            lilscript::ast_walk::each_identifier(&checked.syntax[module], &mut |ident| {
                if let Some(ty) = view.binding_type(ident.id) {
                    details
                        .entry(ident.name.to_owned())
                        .or_insert_with(|| ty.to_string());
                }
            });
            details
        });
        if let Ok(Some(details)) = details {
            if let Some(items) = result["items"].as_array_mut() {
                for item in items {
                    if let Some(detail) =
                        item["label"].as_str().and_then(|label| details.get(label))
                    {
                        item["detail"] = json!(detail);
                    }
                }
            }
        }
        result
    }

    pub fn hover(&mut self, params: &Value, documents: &HashMap<String, Document>) -> Value {
        let Some((document, line, character)) = document_position(params, documents) else {
            return Value::Null;
        };
        let Some((word, span)) = byte_offset(&document.text, line, character)
            .and_then(|offset| word_at(&document.text, offset))
        else {
            return Value::Null;
        };
        let detail = self.inspect(
            request_uri(params).unwrap_or(""),
            documents,
            |checked, module| {
                let view = checked.semantics.view(module).unwrap();
                let mut detail = None;
                lilscript::ast_walk::each_identifier(&checked.syntax[module], &mut |ident| {
                    if ident.span == span {
                        detail = view
                            .binding_type(ident.id)
                            .or_else(|| {
                                view.identifier_symbol(ident.id).map(|symbol| {
                                    &checked.semantics.symbols()[symbol.0 as usize].ty
                                })
                            })
                            .map(ToString::to_string)
                            .or(detail.take());
                    }
                });
                detail.or_else(|| {
                    view.type_binding(word)
                        .map(|id| format!("type {}", view.nominal_name(id).unwrap_or(word)))
                })
            },
        );
        if let Ok(Some(Some(detail))) = detail {
            json!({"contents":{"kind":"markdown","value":format!("```lilscript\n{detail} {word}\n```")},"range":span_range(&document.text, span)})
        } else {
            hover_result(params, documents)
        }
    }

    pub fn definition(&mut self, params: &Value, documents: &HashMap<String, Document>) -> Value {
        let Some((document, line, character)) = document_position(params, documents) else {
            return Value::Null;
        };
        let Some((word, span)) = byte_offset(&document.text, line, character)
            .and_then(|offset| word_at(&document.text, offset))
        else {
            return Value::Null;
        };
        let open_uris = document_uris(documents);
        self.inspect(
            request_uri(params).unwrap_or(""),
            documents,
            |checked, module| {
                let target = if let Some(symbol_id) = symbol_at(checked, module, span) {
                    let symbol = &checked.semantics.symbols()[symbol_id.0 as usize];
                    let owner = checked.semantics.symbol_module(symbol_id).unwrap_or(module);
                    Some((owner, symbol.span))
                } else {
                    let view = checked.semantics.view(module)?;
                    let nominal = view.type_binding(word)?;
                    let owner = checked.semantics.nominal_module(nominal).unwrap_or(module);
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
                let uri = open_uris
                    .get(&input.path)
                    .map(|uri| (*uri).to_owned())
                    .unwrap_or_else(|| path_uri(&input.path));
                Some(json!({
                    "uri": uri,
                    "range": span_range(input.source, target.1)
                }))
            },
        )
        .ok()
        .flatten()
        .flatten()
        .unwrap_or(Value::Null)
    }

    pub fn signature_help(
        &mut self,
        params: &Value,
        documents: &HashMap<String, Document>,
    ) -> Value {
        let Some((document, line, character)) = document_position(params, documents) else {
            return Value::Null;
        };
        let Some(offset) = byte_offset(&document.text, line, character) else {
            return Value::Null;
        };
        let Some((callee_span, active_param)) = enclosing_call_callee(&document.text, offset)
        else {
            return Value::Null;
        };
        self.inspect(
            request_uri(params).unwrap_or(""),
            documents,
            |checked, module| {
                let view = checked.semantics.view(module)?;
                let mut ty = None;
                lilscript::ast_walk::each_identifier(&checked.syntax[module], &mut |ident| {
                    if ident.span == callee_span {
                        ty = view
                            .binding_type(ident.id)
                            .or_else(|| {
                                view.identifier_symbol(ident.id)
                                    .map(|s| &checked.semantics.symbols()[s.0 as usize].ty)
                            })
                            .or(ty);
                    }
                });
                let lilscript::Type::Function(func) = ty? else {
                    return None;
                };
                let callee = &document.text[callee_span.start..callee_span.end];
                let param_labels: Vec<String> = func
                    .params
                    .iter()
                    .enumerate()
                    .map(|(i, p)| {
                        let rest = if p.rest { "..." } else { "" };
                        let opt = if p.optional { "?" } else { "" };
                        format!("{rest}{} p{i}{opt}", p.ty)
                    })
                    .collect();
                let label = format!(
                    "{callee}({}) -> {}",
                    param_labels.join(", "),
                    func.return_type
                );
                let parameters: Vec<Value> =
                    param_labels.iter().map(|p| json!({ "label": p })).collect();
                let active = if parameters.is_empty() {
                    0
                } else {
                    active_param.min(parameters.len() - 1)
                };
                Some(json!({
                    "signatures": [{
                        "label": label,
                        "parameters": parameters,
                    }],
                    "activeSignature": 0,
                    "activeParameter": active,
                }))
            },
        )
        .ok()
        .flatten()
        .flatten()
        .unwrap_or(Value::Null)
    }

    pub fn workspace_symbols(
        &mut self,
        params: &Value,
        documents: &HashMap<String, Document>,
    ) -> Value {
        let query = params
            .get("query")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let Some(anchor_uri) = documents.keys().min().cloned() else {
            return json!([]);
        };
        let open_uris = document_uris(documents);
        self.inspect(&anchor_uri, documents, |checked, _| {
            let mut results = Vec::new();
            let mut push = |name: &str, kind: u32, module_id: usize, span: Span| {
                if !query.is_empty() && !name.to_ascii_lowercase().contains(&query) {
                    return;
                }
                let Some(input) = checked.modules.modules.get(module_id) else {
                    return;
                };
                let uri = open_uris
                    .get(&input.path)
                    .map(|uri| (*uri).to_owned())
                    .unwrap_or_else(|| path_uri(&input.path));
                results.push(json!({
                    "name": name,
                    "kind": kind,
                    "location": {
                        "uri": uri,
                        "range": span_range(input.source, span),
                    }
                }));
            };
            for sym in checked.semantics.symbols() {
                if let Some(owner) = checked.semantics.symbol_module(sym.id) {
                    let kind = match &sym.ty {
                        lilscript::Type::Function(_) => 12, // Function
                        _ => 13,                            // Variable
                    };
                    push(sym.name, kind, owner, sym.span);
                }
            }
            for cls in checked.semantics.classes() {
                if let Some(owner) = cls.module {
                    push(cls.name, 5, owner, cls.span); // Class
                }
            }
            for st in checked.semantics.structs() {
                if let Some(owner) = st.module {
                    push(st.declaration.name, 23, owner, st.span); // Struct
                }
            }
            for en in checked.semantics.enums() {
                if let Some(owner) = en.module {
                    push(en.name, 10, owner, en.span); // Enum
                }
            }
            Value::Array(results)
        })
        .ok()
        .flatten()
        .unwrap_or_else(|| json!([]))
    }

    pub fn references(&mut self, params: &Value, documents: &HashMap<String, Document>) -> Value {
        let Some((document, line, character)) = document_position(params, documents) else {
            return json!([]);
        };
        let Some((_, span)) = byte_offset(&document.text, line, character)
            .and_then(|offset| word_at(&document.text, offset))
        else {
            return json!([]);
        };
        let open_uris = document_uris(documents);
        self.inspect(request_uri(params).unwrap_or(""),documents,|checked,module| {
            let Some(symbol) = symbol_at(checked,module,span) else { return json!([]); };
            let mut locations = Vec::new();
            for (owner, syntax) in checked.syntax.iter().enumerate() {
                let view = checked.semantics.view(owner).unwrap();
                let input = &checked.modules.modules[owner];
                let uri = open_uris
                    .get(&input.path)
                    .map(|uri| (*uri).to_owned())
                    .unwrap_or_else(|| path_uri(&input.path));
                let mut spans = BTreeSet::new();
                lilscript::ast_walk::each_identifier(syntax,&mut |ident| {
                    if view.identifier_symbol(ident.id)==Some(symbol) {spans.insert((ident.span.start,ident.span.end));}
                });
                for (start,end) in spans {locations.push(json!({"uri":uri,"range":span_range(input.source,Span::new(start,end))}));}
            }
            Value::Array(locations)
        }).ok().flatten().unwrap_or_else(|| references_result(params,documents))
    }

    pub fn rename(
        &mut self,
        params: &Value,
        documents: &HashMap<String, Document>,
    ) -> Result<Value, (i32, String)> {
        let failure = |message: &str| (ErrorCode::InvalidParams as i32, message.to_owned());
        let name =
            string_at(params, "/newName").ok_or_else(|| failure("rename requires newName"))?;
        if !valid_identifier(name) || keyword_name(name) {
            return Err(failure("newName must be a LilScript identifier"));
        }
        let (document, line, character) = document_position(params, documents)
            .ok_or_else(|| failure("rename position is outside the open document"))?;
        let (word, span) = byte_offset(&document.text, line, character)
            .and_then(|offset| word_at(&document.text, offset))
            .ok_or_else(|| failure("select an identifier"))?;
        let open_uris = document_uris(documents);
        let result=self.inspect(request_uri(params).unwrap_or(""),documents,|checked,module| {
            let symbol=symbol_at(checked,module,span).ok_or_else(||failure("select a checked value binding"))?;
            let source = &checked.syntax[module];
            let view = checked.semantics.view(module).unwrap();
            let imported = source.imports.iter().flat_map(|import| import.specifiers).find(|specifier|
                specifier.local.name==word && view.identifier_symbol(specifier.local.id)==Some(symbol));
            let foreign = source.foreign_imports.iter().flat_map(|import| import.specifiers).find(|specifier|
                specifier.local.name==word && view.identifier_symbol(specifier.local.id)==Some(symbol));
            if checked.semantics.symbols()[symbol.0 as usize].is_foreign() && foreign.is_none() {
                return Err(failure("a host global's external name cannot be renamed inside this graph"));
            }
            let alias = imported.is_some_and(|specifier| specifier.local.span!=specifier.imported.span)
                || foreign.is_some() || checked.semantics.symbols()[symbol.0 as usize].name!=word;
            if checked.semantics.symbols().iter().any(|existing| existing.id!=symbol && existing.name==name) {
                return Err(failure("the requested name already belongs to a binding in this graph"));
            }
            let mut changes=serde_json::Map::new();
            for (owner,syntax) in checked.syntax.iter().enumerate() {
                if alias && owner!=module {continue;}
                let view=checked.semantics.view(owner).unwrap();
                let input=&checked.modules.modules[owner];
                let mut edits=BTreeMap::new();
                let preserves_alias = !alias && syntax.imports.iter().flat_map(|import| import.specifiers).any(|specifier|
                    specifier.local.name==word && specifier.local.span!=specifier.imported.span && view.identifier_symbol(specifier.local.id)==Some(symbol));
                lilscript::ast_walk::each_identifier(syntax,&mut |ident| {
                    if !preserves_alias && ident.name==word && view.identifier_symbol(ident.id)==Some(symbol) {
                        edits.insert((ident.span.start,ident.span.end),name.to_owned());
                    }
                });
                for specifiers in syntax.imports.iter().map(|import|import.specifiers).chain(syntax.foreign_imports.iter().map(|import|import.specifiers)) {
                    for specifier in specifiers {
                        if view.identifier_symbol(specifier.local.id)!=Some(symbol) {continue;}
                        if alias {
                            if specifier.local.name==word && specifier.local.span==specifier.imported.span {
                                edits.insert((specifier.local.span.start,specifier.local.span.end),format!("{} as {name}",specifier.imported.name));
                            }
                        } else if specifier.imported.name==word {
                            edits.insert((specifier.imported.span.start,specifier.imported.span.end),name.to_owned());
                        }
                    }
                }
                if !edits.is_empty() {
                    let uri = open_uris
                        .get(&input.path)
                        .map(|uri| (*uri).to_owned())
                        .unwrap_or_else(|| path_uri(&input.path));
                    changes.insert(uri,Value::Array(edits.into_iter().map(|((start,end),name)|
                    json!({"range":span_range(input.source,Span::new(start,end)),"newText":name})).collect())); }
            }
            Ok(json!({"changes":changes}))
        }).map_err(|message| (ErrorCode::InvalidParams as i32,message))?;
        result.unwrap_or_else(|| rename_result(params, documents))
    }
}

fn document_uris(documents: &HashMap<String, Document>) -> BTreeMap<PathBuf, &str> {
    documents
        .keys()
        .filter_map(|uri| {
            let path = file_uri_path(uri)?.canonicalize().ok()?;
            Some((path, uri.as_str()))
        })
        .collect()
}
fn buffers(documents: &HashMap<String, Document>) -> BTreeMap<PathBuf, &str> {
    documents
        .iter()
        .filter_map(|(uri, document)| {
            let path = file_uri_path(uri)?.canonicalize().ok()?;
            Some((path, document.text.as_str()))
        })
        .collect()
}
fn publish(
    connection: &Connection,
    uri: &str,
    document: &Document,
    diagnostics: Vec<Value>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    send_notification(
        connection,
        "textDocument/publishDiagnostics",
        json!({"uri":uri,"version":document.version,"diagnostics":diagnostics}),
    )
}
fn symbol_at(
    checked: &CheckedProgram<'_, '_, '_>,
    module: usize,
    span: Span,
) -> Option<lilscript::check::SymbolId> {
    let view = checked.semantics.view(module)?;
    let mut result = None;
    lilscript::ast_walk::each_identifier(&checked.syntax[module], &mut |ident| {
        if ident.span == span {
            result = view.identifier_symbol(ident.id).or(result);
        }
    });
    result
}

/// Scan backwards from `offset` to find the enclosing `callee(...)` call and
/// zero-based comma count (`activeParameter`) for `textDocument/signatureHelp`.
fn enclosing_call_callee(source: &str, offset: usize) -> Option<(Span, usize)> {
    let bytes = source.as_bytes();
    let mut i = offset.min(bytes.len());
    let mut depth = 0usize;
    let mut commas = 0usize;
    while i > 0 {
        i -= 1;
        match bytes[i] {
            b')' | b']' | b'}' => depth += 1,
            b'(' => {
                if depth == 0 {
                    let mut end = i;
                    while end > 0 && bytes[end - 1].is_ascii_whitespace() {
                        end -= 1;
                    }
                    let mut start = end;
                    while start > 0
                        && (bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_')
                    {
                        start -= 1;
                    }
                    if start < end {
                        return Some((Span::new(start, end), commas));
                    }
                    return None;
                }
                depth -= 1;
            }
            b'[' | b'{' => {
                depth = depth.saturating_sub(1);
            }
            b',' if depth == 0 => commas += 1,
            _ => {}
        }
    }
    None
}
fn path_uri(path: &Path) -> String {
    let mut uri = String::from("file://");
    for byte in path.to_string_lossy().bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~:".contains(&byte) {
            uri.push(byte as char);
        } else {
            use std::fmt::Write;
            let _ = write!(uri, "%{byte:02X}");
        }
    }
    uri
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Work {
        path: PathBuf,
        root: String,
        helper: String,
        documents: HashMap<String, Document>,
    }
    impl Work {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir()
                .join(format!("lilscript-d3-editor-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            std::fs::write(
                path.join("lilscript.toml"),
                "[delivery.entries]\nmain='main.lil'\n",
            )
            .unwrap();
            let main =
                "import {plus as added} from \"./helper\";export int answer(){return added(3);}";
            let dependency = "export int plus(int n){return n+1;}";
            std::fs::write(path.join("main.lil"), main).unwrap();
            std::fs::write(path.join("helper.lil"), dependency).unwrap();
            let root = path_uri(&path.join("main.lil"));
            let helper = path_uri(&path.join("helper.lil"));
            let documents = [
                (
                    root.clone(),
                    Document {
                        text: main.into(),
                        version: Some(1),
                    },
                ),
                (
                    helper.clone(),
                    Document {
                        text: dependency.into(),
                        version: Some(2),
                    },
                ),
            ]
            .into_iter()
            .collect();
            Self {
                path,
                root,
                helper,
                documents,
            }
        }
        fn params(&self, uri: &str, word: &str) -> Value {
            let offset = self.documents[uri].text.rfind(word).unwrap();
            json!({"textDocument":{"uri":uri},"position":position_at(&self.documents[uri].text,offset)})
        }
        fn apply(&mut self, changes: &Value) {
            for (uri, edits) in changes["changes"].as_object().unwrap() {
                let document = self.documents.get_mut(uri).unwrap();
                let mut edits = edits
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|edit| {
                        let start = &edit["range"]["start"];
                        let end = &edit["range"]["end"];
                        (
                            byte_offset(
                                &document.text,
                                start["line"].as_u64().unwrap() as u32,
                                start["character"].as_u64().unwrap() as u32,
                            )
                            .unwrap(),
                            byte_offset(
                                &document.text,
                                end["line"].as_u64().unwrap() as u32,
                                end["character"].as_u64().unwrap() as u32,
                            )
                            .unwrap(),
                            edit["newText"].as_str().unwrap(),
                        )
                    })
                    .collect::<Vec<_>>();
                edits.sort_by_key(|(start, _, _)| std::cmp::Reverse(*start));
                for (start, end, text) in edits {
                    document.text.replace_range(start..end, text);
                }
            }
        }
    }
    impl Drop for Work {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
    #[test]
    fn d3_editor_hover_completion_and_references_use_imported_bindings() {
        let work = Work::new("queries space");
        let arena = Bump::new();
        let mut graph = GraphClient::new(&arena);
        let params = work.params(&work.root, "added");
        let hover = graph.hover(&params, &work.documents);
        assert!(
            hover["contents"]["value"].as_str().unwrap().contains("int"),
            "{hover}"
        );
        let completion = graph.completion(&params, &work.documents);
        let added = completion["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["label"] == "added")
            .unwrap();
        assert!(added["detail"].as_str().unwrap().contains("int"), "{added}");
        let refs = graph.references(&params, &work.documents);
        let refs = refs.as_array().unwrap();
        assert!(refs.iter().any(|item| item["uri"] == work.helper));
        assert!(refs.iter().any(|item| item["uri"] == work.root));
    }
    #[test]
    fn d3_editor_rename_preserves_aliases_and_updates_cross_module_imports() {
        let mut work = Work::new("rename");
        let arena = Bump::new();
        let mut graph = GraphClient::new(&arena);
        let mut params = work.params(&work.root, "added");
        params["newName"] = json!("increment");
        let edit = graph.rename(&params, &work.documents).unwrap();
        assert_eq!(edit["changes"].as_object().unwrap().len(), 1);
        work.apply(&edit);
        assert!(work.documents[&work.root]
            .text
            .contains("plus as increment"));
        let mut params = work.params(&work.helper, "plus");
        params["newName"] = json!("sum");
        let edit = graph.rename(&params, &work.documents).unwrap();
        assert_eq!(edit["changes"].as_object().unwrap().len(), 2);
        work.apply(&edit);
        assert!(work.documents[&work.root].text.contains("sum as increment"));
        assert!(graph
            .inspect(&work.root, &work.documents, |_, _| ())
            .unwrap()
            .is_some());
    }

    #[test]
    fn d3_editor_keeps_explicit_same_name_and_foreign_import_aliases() {
        let mut work = Work::new("alias-boundaries");
        let arena = Bump::new();
        let mut graph = GraphClient::new(&arena);
        work.documents.get_mut(&work.root).unwrap().text =
            "import {plus as plus} from \"./helper\";export int answer(){return plus(3);}".into();
        let mut params = work.params(&work.helper, "plus");
        params["newName"] = json!("sum");
        let edit = graph.rename(&params, &work.documents).unwrap();
        work.apply(&edit);
        assert!(work.documents[&work.root].text.contains("sum as plus"));
        assert!(graph
            .inspect(&work.root, &work.documents, |_, _| ())
            .unwrap()
            .is_some());
        work.documents.get_mut(&work.root).unwrap().text="import extern {read} from \"external\";extern int read();export int answer(){return read();}".into();
        let mut params = work.params(&work.root, "read");
        params["newName"] = json!("localRead");
        let edit = graph.rename(&params, &work.documents).unwrap();
        work.apply(&edit);
        assert!(work.documents[&work.root]
            .text
            .contains("read as localRead"));
        assert!(graph
            .inspect(&work.root, &work.documents, |_, _| ())
            .unwrap()
            .is_some());
    }
    #[test]
    fn d3_editor_dependency_edits_and_close_refresh_all_graph_diagnostics() {
        let mut work = Work::new("diagnostics");
        let arena = Bump::new();
        let mut graph = GraphClient::new(&arena);
        let (server, client) = Connection::memory();
        graph.publish(&server, &work.documents, &work.root).unwrap();
        let initial = client.receiver.try_iter().collect::<Vec<_>>();
        assert_eq!(initial.len(), 2);
        work.documents.get_mut(&work.helper).unwrap().text =
            "export string plus(int n){return \"wrong\";}".into();
        graph
            .publish(&server, &work.documents, &work.helper)
            .unwrap();
        let changed = client.receiver.try_iter().collect::<Vec<_>>();
        assert!(changed.iter().any(|message|matches!(message,Message::Notification(note) if note.params["uri"]==work.root && !note.params["diagnostics"].as_array().unwrap().is_empty())),"{changed:?}");
        work.documents.remove(&work.helper);
        graph
            .publish(&server, &work.documents, &work.helper)
            .unwrap();
        let restored = client.receiver.try_iter().collect::<Vec<_>>();
        assert!(restored.iter().any(|message|matches!(message,Message::Notification(note) if note.params["uri"]==work.root && note.params["diagnostics"].as_array().unwrap().is_empty())),"{restored:?}");
    }

    #[test]
    fn d5_definition_signature_help_workspace_symbols_and_multi_error_diagnostics() {
        let mut work = Work::new("d5-nav");
        let arena = Bump::new();
        let mut graph = GraphClient::new(&arena);

        // Cross-file go-to-definition from imported alias `added` -> `helper.lil`
        let def_params = work.params(&work.root, "added");
        let def = graph.definition(&def_params, &work.documents);
        assert_eq!(def["uri"], work.helper, "{def}");

        // Signature help inside `added(3)`
        let call_offset =
            work.documents[&work.root].text.find("added(3)").unwrap() + "added(".len();
        let sig_params = json!({
            "textDocument": { "uri": work.root },
            "position": position_at(&work.documents[&work.root].text, call_offset),
        });
        let sig = graph.signature_help(&sig_params, &work.documents);
        assert!(
            sig["signatures"][0]["label"]
                .as_str()
                .unwrap()
                .contains("added(int p0) -> int"),
            "{sig}"
        );
        assert_eq!(sig["activeParameter"], 0);

        // Workspace symbols search across modules
        let syms = graph.workspace_symbols(&json!({ "query": "plus" }), &work.documents);
        let syms = syms.as_array().unwrap();
        assert!(
            syms.iter()
                .any(|s| s["name"] == "plus" && s["location"]["uri"] == work.helper),
            "{syms:?}"
        );

        // Multi-error diagnostics publish ALL independent semantic errors in one pass
        work.documents.get_mut(&work.root).unwrap().text =
            "import {plus as added} from \"./helper\";\nexport int bad1(){return \"no\";}\nexport string bad2(){return 123;}\n"
                .into();
        let (server, client) = Connection::memory();
        graph.publish(&server, &work.documents, &work.root).unwrap();
        let notes = client.receiver.try_iter().collect::<Vec<_>>();
        let root_diags = notes
            .iter()
            .find_map(|msg| match msg {
                Message::Notification(n) if n.params["uri"] == work.root => {
                    n.params["diagnostics"].as_array().cloned()
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(
            root_diags.len(),
            2,
            "expected both independent errors published together: {root_diags:?}"
        );
    }
}
