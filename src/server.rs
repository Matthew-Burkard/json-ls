//! The LSP main loop.

use crate::features::{self, Context};
use crate::format::format;
use crate::known;
use crate::parser::{self, Kind, Parsed, Span};
use crate::refs;
use crate::schema::{Fetched, Loaded, SchemaStore, join};
use crate::text::LineIndex;
use crate::validate::{RegexCache, validate};
use crossbeam_channel::{Receiver, Sender, select, unbounded};
use lsp_server::{Connection, ErrorCode, Message, Notification, Request, Response};
use lsp_types::{
    CompletionOptions, CompletionParams, Diagnostic, DiagnosticSeverity,
    DidChangeTextDocumentParams, DidCloseTextDocumentParams, DidOpenTextDocumentParams,
    DocumentFormattingParams, DocumentSymbolParams, DocumentSymbolResponse, GotoDefinitionParams,
    HoverParams, HoverProviderCapability, InitializeParams, Location, OneOf, Position,
    PublishDiagnosticsParams, Range, ReferenceParams, SaveOptions, ServerCapabilities,
    TextDocumentPositionParams, TextDocumentSyncCapability, TextDocumentSyncKind,
    TextDocumentSyncOptions, TextDocumentSyncSaveOptions, TextEdit, Uri,
};
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::collections::HashMap;
use std::error::Error;
use std::path::PathBuf;
use url::Url;

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

struct Document {
    uri: Uri,
    version: i32,
    /// Whether trailing commas are fine, as in `jsonc` files.
    lenient: bool,
    text: String,
    lines: LineIndex,
    parsed: Parsed,
    schema: Loaded,
}

impl Document {
    fn new(uri: Uri, version: i32, lenient: bool, text: String) -> Document {
        Document {
            uri,
            version,
            lenient,
            lines: LineIndex::new(&text),
            parsed: parser::parse(&text),
            text,
            schema: Loaded::default(),
        }
    }

    fn location(&self, span: &Span) -> Location {
        Location::new(self.uri.clone(), self.lines.range(&self.text, span))
    }

    /// The schema named by the root `$schema` property, or else the one that
    /// goes with the file name. Comes with where to report problems with it.
    fn schema_link(&self) -> Option<(&str, Span)> {
        let root = self.parsed.root.as_ref()?;
        if let Some(prop) = root.props().iter().find(|p| p.key == "$schema") {
            return match &prop.value.kind {
                Kind::String(link) if !link.is_empty() => Some((link, prop.value.span.clone())),
                _ => None,
            };
        }
        let known = known::schema_for(self.uri.as_str(), root)?;
        Some((known, root.mark()))
    }
}

/// Editors and the `url` crate may spell the same file differently.
fn normalize(uri: &str) -> String {
    let Ok(url) = Url::parse(uri) else {
        return uri.to_string();
    };
    let file = url.to_file_path().ok();
    let file = file.and_then(|path| Url::from_file_path(path).ok());
    file.unwrap_or(url).to_string()
}

/// The URIs of JSON files in a folder that contain references, leaving out
/// hidden and git-ignored ones.
fn json_files(folder: &PathBuf) -> Vec<String> {
    ignore::Walk::new(folder)
        .filter_map(|entry| Some(entry.ok()?.into_path()))
        .filter(|path| {
            path.extension()
                .is_some_and(|e| e == "json" || e == "jsonc")
        })
        .filter(|path| std::fs::read_to_string(path).is_ok_and(|t| t.contains("\"$ref\"")))
        .filter_map(|path| Some(Url::from_file_path(path).ok()?.to_string()))
        .collect()
}

pub fn run() -> Result<()> {
    let (connection, io_threads) = Connection::stdio();
    let (fetched_tx, fetched) = unbounded();
    serve(&connection, fetched_tx, fetched)?;
    // The writer thread ends once the connection is gone.
    drop(connection);
    io_threads.join()?;
    Ok(())
}

fn serve(
    connection: &Connection,
    fetched_tx: Sender<Fetched>,
    fetched: Receiver<Fetched>,
) -> Result<()> {
    let capabilities = ServerCapabilities {
        text_document_sync: Some(TextDocumentSyncCapability::Options(
            TextDocumentSyncOptions {
                open_close: Some(true),
                change: Some(TextDocumentSyncKind::FULL),
                save: Some(TextDocumentSyncSaveOptions::SaveOptions(
                    SaveOptions::default(),
                )),
                ..Default::default()
            },
        )),
        completion_provider: Some(CompletionOptions {
            trigger_characters: Some(vec!["\"".into(), ":".into(), " ".into()]),
            ..Default::default()
        }),
        hover_provider: Some(HoverProviderCapability::Simple(true)),
        document_symbol_provider: Some(OneOf::Left(true)),
        definition_provider: Some(OneOf::Left(true)),
        references_provider: Some(OneOf::Left(true)),
        document_formatting_provider: Some(OneOf::Left(true)),
        ..Default::default()
    };
    let params = connection.initialize(serde_json::to_value(capabilities)?)?;
    let params: InitializeParams = serde_json::from_value(params)?;
    #[allow(deprecated)] // Older clients only send the root.
    let folders: Vec<Uri> = match params.workspace_folders {
        Some(folders) => folders.into_iter().map(|f| f.uri).collect(),
        None => params.root_uri.into_iter().collect(),
    };
    let folders = folders
        .iter()
        .filter_map(|uri| Url::parse(uri.as_str()).ok()?.to_file_path().ok())
        .collect();
    let snippets = params
        .capabilities
        .text_document
        .and_then(|t| t.completion?.completion_item?.snippet_support)
        .unwrap_or(false);

    let mut server = Server {
        out: connection.sender.clone(),
        documents: HashMap::new(),
        store: SchemaStore::new(fetched_tx),
        regexes: RegexCache::default(),
        snippets,
        folders,
    };
    loop {
        select! {
            recv(connection.receiver) -> message => match message {
                Ok(Message::Request(request)) => {
                    if connection.handle_shutdown(&request)? {
                        return Ok(());
                    }
                    let response = server.request(request);
                    server.out.send(response.into())?;
                }
                Ok(Message::Notification(notification)) => {
                    if let Err(e) = server.notification(notification) {
                        eprintln!("json-ls: {e}");
                    }
                }
                Ok(Message::Response(_)) => {}
                Err(_) => return Ok(()),
            },
            recv(fetched) -> message => {
                let message = message?;
                let uri = message.uri.clone();
                server.store.finish_fetch(message);
                server.refresh_dependents(&uri)?;
            }
        }
    }
}

struct Server {
    out: Sender<Message>,
    /// Open documents by normalized URI.
    documents: HashMap<String, Document>,
    store: SchemaStore,
    regexes: RegexCache,
    snippets: bool,
    /// Workspace folders, searched for references.
    folders: Vec<PathBuf>,
}

impl Server {
    fn request(&self, request: Request) -> Response {
        let Request { id, method, params } = request;
        let result = match method.as_str() {
            "textDocument/completion" => self.answer(params, |p: CompletionParams| {
                let at = p.text_document_position;
                self.at(&at, features::completion).unwrap_or_default()
            }),
            "textDocument/hover" => self.answer(params, |p: HoverParams| {
                self.at(&p.text_document_position_params, features::hover)
                    .flatten()
            }),
            "textDocument/definition" => self.answer(params, |p: GotoDefinitionParams| {
                self.definition(&p.text_document_position_params)
            }),
            "textDocument/references" => self.answer(params, |p: ReferenceParams| {
                let declaration = p.context.include_declaration;
                self.references(&p.text_document_position, declaration)
            }),
            "textDocument/documentSymbol" => self.answer(params, |p: DocumentSymbolParams| {
                let document = self.document(&p.text_document.uri);
                let symbols = document.map(|d| features::symbols(&self.context(d)));
                DocumentSymbolResponse::Nested(symbols.unwrap_or_default())
            }),
            "textDocument/formatting" => self.answer(params, |p: DocumentFormattingParams| {
                let document = self.document(&p.text_document.uri)?;
                let indent = match p.options.insert_spaces {
                    true => " ".repeat(p.options.tab_size as usize),
                    false => "\t".to_string(),
                };
                let new_text = format(&document.text, &document.parsed, &indent)?;
                if new_text == document.text {
                    return Some(vec![]);
                }
                let range = document
                    .lines
                    .range(&document.text, &(0..document.text.len()));
                Some(vec![TextEdit { range, new_text }])
            }),
            _ => {
                let message = format!("unknown method: {method}");
                return Response::new_err(id, ErrorCode::MethodNotFound as i32, message);
            }
        };
        match result {
            Ok(value) => Response::new_ok(id, value),
            Err(e) => Response::new_err(id, ErrorCode::InvalidParams as i32, e.to_string()),
        }
    }

    fn answer<P: DeserializeOwned, R: serde::Serialize>(
        &self,
        params: Value,
        handler: impl FnOnce(P) -> R,
    ) -> serde_json::Result<Value> {
        serde_json::to_value(handler(serde_json::from_value(params)?))
    }

    fn document(&self, uri: &Uri) -> Option<&Document> {
        self.documents.get(&normalize(uri.as_str()))
    }

    fn context<'a>(&'a self, document: &'a Document) -> Context<'a> {
        Context {
            text: &document.text,
            lines: &document.lines,
            parsed: &document.parsed,
            schemas: &document.schema.set,
            regexes: &self.regexes,
            snippets: self.snippets,
        }
    }

    fn at<R>(
        &self,
        at: &TextDocumentPositionParams,
        feature: impl FnOnce(&Context, usize) -> R,
    ) -> Option<R> {
        let document = self.document(&at.text_document.uri)?;
        let offset = document.lines.offset(&document.text, at.position);
        Some(feature(&self.context(document), offset))
    }

    /// Runs `f` on a document, read from disk unless it is open.
    fn read<R>(&self, key: &str, f: impl FnOnce(&Document) -> R) -> Option<R> {
        if let Some(document) = self.documents.get(key) {
            return Some(f(document));
        }
        let path = Url::parse(key).ok()?.to_file_path().ok()?;
        let text = std::fs::read_to_string(path).ok()?;
        let document = Document::new(key.parse().ok()?, 0, false, text);
        Some(f(&document))
    }

    /// What the position is about, as a document and a path into it: the
    /// target if it is on a `$ref`, otherwise the property or item itself.
    /// The flag tells whether it was a `$ref`.
    fn subject(&self, at: &TextDocumentPositionParams) -> Option<(String, refs::Path, bool)> {
        let document = self.document(&at.text_document.uri)?;
        let root = document.parsed.root.as_ref()?;
        let offset = document.lines.offset(&document.text, at.position);
        if document.parsed.in_comment(offset) {
            return None;
        }
        let (path, _) = refs::node_at(root, offset)?;
        let key = normalize(document.uri.as_str());
        let Some(reference) = refs::reference_at(root, &path) else {
            return Some((key, path, false));
        };
        let (uri, fragment) = refs::target(&key, reference)?;
        let uri = normalize(&uri);
        let path = self.read(&uri, |d| refs::resolve(d.parsed.root.as_ref()?, &fragment))??;
        Some((uri, path, true))
    }

    fn landing(&self, key: &str, path: &[usize]) -> Option<Location> {
        self.read(key, |d| {
            let span = refs::landing(d.parsed.root.as_ref()?, path)?;
            Some(d.location(&span))
        })?
    }

    fn definition(&self, at: &TextDocumentPositionParams) -> Option<Location> {
        let (key, path, is_reference) = self.subject(at)?;
        is_reference.then(|| self.landing(&key, &path)).flatten()
    }

    fn references(&self, at: &TextDocumentPositionParams, declaration: bool) -> Vec<Location> {
        let Some((target, path, _)) = self.subject(at) else {
            return Vec::new();
        };
        let mut keys: Vec<String> = self.documents.keys().cloned().collect();
        keys.push(target.clone());
        keys.extend(self.folders.iter().flat_map(json_files));
        keys.sort();
        keys.dedup();

        let found = self.read(&target, |target_document| {
            let target_root = target_document.parsed.root.as_ref();
            let points_here = |base: &str, reference: &str| {
                refs::target(base, reference).is_some_and(|(uri, fragment)| {
                    normalize(&uri) == target
                        && target_root
                            .and_then(|r| refs::resolve(r, &fragment))
                            .as_ref()
                            == Some(&path)
                })
            };
            let mut locations = Vec::new();
            for key in &keys {
                self.read(key, |document| {
                    let mut all = Vec::new();
                    if let Some(root) = &document.parsed.root {
                        refs::references(root, &mut all);
                    }
                    let matching = all.iter().filter(|(r, _)| points_here(key, r));
                    locations.extend(matching.map(|(_, span)| document.location(span)));
                });
            }
            locations
        });
        let mut locations = found.unwrap_or_default();
        if declaration && !locations.is_empty() {
            locations.extend(self.landing(&target, &path));
        }
        locations
    }

    fn notification(&mut self, notification: Notification) -> Result<()> {
        let Notification { method, params } = notification;
        match method.as_str() {
            "textDocument/didOpen" => {
                let p: DidOpenTextDocumentParams = serde_json::from_value(params)?;
                let item = p.text_document;
                let lenient = item.language_id == "jsonc";
                let document = Document::new(item.uri, item.version, lenient, item.text);
                self.store.retry_failed();
                self.update(document)
            }
            "textDocument/didChange" => {
                let p: DidChangeTextDocumentParams = serde_json::from_value(params)?;
                let id = p.text_document;
                let Some(change) = p.content_changes.into_iter().next_back() else {
                    return Ok(());
                };
                let lenient = self.document(&id.uri).is_some_and(|d| d.lenient);
                self.update(Document::new(id.uri, id.version, lenient, change.text))
            }
            "textDocument/didSave" => {
                // Also picks up schema files changed outside the editor.
                self.store.retry_failed();
                let all: Vec<String> = self.documents.keys().cloned().collect();
                all.iter().try_for_each(|key| self.refresh(key))
            }
            "textDocument/didClose" => {
                let p: DidCloseTextDocumentParams = serde_json::from_value(params)?;
                let key = normalize(p.text_document.uri.as_str());
                self.documents.remove(&key);
                self.publish(p.text_document.uri, None, vec![])?;
                self.refresh_dependents(&key)
            }
            _ => Ok(()),
        }
    }

    fn update(&mut self, document: Document) -> Result<()> {
        let key = normalize(document.uri.as_str());
        self.documents.insert(key.clone(), document);
        self.refresh(&key)?;
        self.refresh_dependents(&key)
    }

    /// Refreshes the documents whose schema involves `uri`.
    fn refresh_dependents(&mut self, uri: &str) -> Result<()> {
        let dependents: Vec<String> = self
            .documents
            .iter()
            .filter(|(key, d)| *key != uri && d.schema.uris.contains(uri))
            .map(|(key, _)| key.clone())
            .collect();
        dependents.iter().try_for_each(|key| self.refresh(key))
    }

    /// Reloads the schema of a document and publishes its diagnostics.
    fn refresh(&mut self, key: &str) -> Result<()> {
        let Some(document) = self.documents.get(key) else {
            return Ok(());
        };
        let mut diagnostics: Vec<Diagnostic> = Vec::new();
        let mut report = |span: &Span, severity, message: String| {
            diagnostics.push(Diagnostic {
                range: visible(document.lines.range(&document.text, span)),
                severity: Some(severity),
                source: Some("json-ls".into()),
                message,
                ..Default::default()
            });
        };
        for error in &document.parsed.errors {
            match (error.trailing_comma, document.lenient) {
                (true, true) => {}
                (true, false) => {
                    report(
                        &error.span,
                        DiagnosticSeverity::WARNING,
                        error.message.clone(),
                    );
                }
                _ => report(
                    &error.span,
                    DiagnosticSeverity::ERROR,
                    error.message.clone(),
                ),
            }
        }

        let mut schema = Loaded::default();
        if let Some((link, span)) = document.schema_link() {
            match join(key, link) {
                Some(uri) => {
                    let documents = &self.documents;
                    schema = self.store.load(&uri, |uri| {
                        documents.get(uri).map(|d| (d.version, d.text.as_str()))
                    });
                }
                None => {
                    let message = format!("Cannot resolve schema {link}");
                    report(&span, DiagnosticSeverity::WARNING, message);
                }
            }
            for (uri, reason) in &schema.failures {
                let message = format!("Cannot load schema {uri}: {reason}");
                report(&span, DiagnosticSeverity::WARNING, message);
            }
        }
        if let Some(root) = &document.parsed.root {
            for violation in validate(&schema.set, &self.regexes, root) {
                report(
                    &violation.span,
                    DiagnosticSeverity::WARNING,
                    violation.message(),
                );
            }
        }
        let (uri, version) = (document.uri.clone(), document.version);
        if let Some(document) = self.documents.get_mut(key) {
            document.schema = schema;
        }
        self.publish(uri, Some(version), diagnostics)
    }

    fn publish(&self, uri: Uri, version: Option<i32>, diagnostics: Vec<Diagnostic>) -> Result<()> {
        let params = PublishDiagnosticsParams {
            uri,
            diagnostics,
            version,
        };
        let method = "textDocument/publishDiagnostics".to_string();
        self.out.send(Notification::new(method, params).into())?;
        Ok(())
    }
}

/// Widens an empty range, which some editors would not show.
fn visible(mut range: Range) -> Range {
    if range.start == range.end {
        range.end = Position::new(range.end.line, range.end.character + 1);
    }
    range
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Duration;

    struct Client(Connection);

    impl Client {
        fn start() -> Client {
            Client::start_in(json!({}))
        }

        fn start_in(mut params: Value) -> Client {
            params["capabilities"] = json!({});
            let (server, client) = Connection::memory();
            std::thread::spawn(move || {
                let (tx, rx) = unbounded();
                serve(&server, tx, rx).unwrap();
            });
            let client = Client(client);
            client.request("initialize", params);
            client.notify("initialized", json!({}));
            client
        }

        fn notify(&self, method: &str, params: Value) {
            let message = Notification::new(method.into(), params);
            self.0.sender.send(message.into()).unwrap();
        }

        fn receive(&self) -> Message {
            self.0
                .receiver
                .recv_timeout(Duration::from_secs(10))
                .unwrap()
        }

        fn request(&self, method: &str, params: Value) -> Value {
            let message = Request::new(1.into(), method.into(), params);
            self.0.sender.send(message.into()).unwrap();
            loop {
                if let Message::Response(response) = self.receive() {
                    return serde_json::to_value(response).unwrap()["result"].clone();
                }
            }
        }

        fn open(&self, uri: &str, text: &str) {
            let item = json!({"uri": uri, "languageId": "json", "version": 1, "text": text});
            self.notify("textDocument/didOpen", json!({"textDocument": item}));
        }

        /// Waits for the next diagnostics of a document.
        fn diagnostics(&self, uri: &str) -> Vec<String> {
            loop {
                let Message::Notification(n) = self.receive() else {
                    continue;
                };
                if n.params["uri"] == uri {
                    let list = n.params["diagnostics"].as_array().unwrap();
                    let message = |d: &Value| d["message"].as_str().unwrap().to_string();
                    return list.iter().map(message).collect();
                }
            }
        }
    }

    #[test]
    fn follows_schema_files_and_unsaved_changes_to_them() {
        let dir = std::env::temp_dir().join(format!("json-ls-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, text: &str| std::fs::write(dir.join(name), text).unwrap();
        write(
            "main.json",
            r#"{"properties": {"a": {"$ref": "part.json#/definitions/a"}}} // ok"#,
        );
        write("part.json", r#"{"definitions": {"a": {"type": "string"}}}"#);
        let uri = |name: &str| Url::from_file_path(dir.join(name)).unwrap().to_string();

        let client = Client::start();
        let doc = uri("doc.json");
        client.open(&doc, r#"{"$schema": "./main.json", /* comment */ "a": 1}"#);
        assert_eq!(client.diagnostics(&doc), ["Expected string"]);

        let part = uri("part.json");
        client.open(&part, r#"{"definitions": {"a": {"type": "null"}}}"#);
        assert_eq!(client.diagnostics(&doc), ["Expected null"]);
        client.notify(
            "textDocument/didClose",
            json!({"textDocument": {"uri": part}}),
        );
        assert_eq!(client.diagnostics(&doc), ["Expected string"]);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn navigates_references() {
        let dir = std::env::temp_dir().join(format!("json-ls-refs-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let uri = |name: &str| Url::from_file_path(dir.join(name)).unwrap().to_string();
        let other = "{\"$ref\": \"api.json#/schemas/Token\"}";
        std::fs::write(dir.join("other.json"), other).unwrap();
        let api = uri("api.json");
        let text = "{\n\"schemas\": {\n\"Token\": {},\n\"Tok\": {}},\n\"a\": {\"$ref\": \"#/schemas/Token\"},\n\"b\": {\"$ref\": \"other.json\"}}";

        let client = Client::start_in(json!({"rootUri": uri("")}));
        client.open(&api, text);
        let ask = |method: &str, line: u32, character: u32| {
            let params = json!({
                "textDocument": {"uri": api},
                "position": {"line": line, "character": character},
                "context": {"includeDeclaration": false}
            });
            client.request(method, params)
        };
        let place = |l: &Value| {
            let uri = l["uri"].as_str().unwrap();
            let name = uri.rsplit('/').next().unwrap().to_string();
            (name, l["range"]["start"]["line"].as_u64().unwrap())
        };

        let definition = "textDocument/definition";
        assert_eq!(place(&ask(definition, 4, 20)), ("api.json".into(), 2));
        assert_eq!(place(&ask(definition, 5, 20)), ("other.json".into(), 0));
        assert_eq!(ask(definition, 2, 2), Value::Null);

        // From the definition, and from one of the references to it.
        for (line, character) in [(2, 2), (4, 20)] {
            let found = ask("textDocument/references", line, character);
            let found: Vec<_> = found.as_array().unwrap().iter().map(place).collect();
            assert_eq!(found, [("api.json".into(), 4), ("other.json".into(), 0)]);
        }
        assert_eq!(ask("textDocument/references", 3, 2), json!([]));

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn fetches_remote_schemas() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.read(&mut [0; 4096]).unwrap();
            let body = r#"{"required": ["x"]}"#;
            let length = body.len();
            let head =
                format!("HTTP/1.1 200 OK\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n");
            stream.write_all((head + body).as_bytes()).unwrap();
        });

        let client = Client::start();
        let doc = "file:///doc.json";
        client.open(doc, &format!(r#"{{"$schema": "http://{address}/s.json"}}"#));
        assert!(client.diagnostics(doc).is_empty());
        assert_eq!(client.diagnostics(doc), ["Missing required property \"x\""]);
    }

    #[test]
    fn reports_schemas_that_do_not_load() {
        let client = Client::start();
        let doc = "file:///doc.json";
        client.open(doc, r#"{"$schema": "/no/such/schema.json"}"#);
        let messages = client.diagnostics(doc);
        assert_eq!(messages.len(), 1);
        assert!(messages[0].starts_with("Cannot load schema file:///no/such/schema.json"));
    }
}
