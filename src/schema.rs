//! Schema documents: indexing, `$ref` resolution and loading.

use crate::parser;
use crossbeam_channel::Sender;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use url::Url;

/// JSON Schema dialect, as its release number (4, 6, 7, 2019 or 2020).
pub type Draft = u16;
pub const LATEST: Draft = 2020;

/// Keywords whose value is a schema, or (for `items` and friends) a list of
/// schemas.
const SCHEMA_KEYWORDS: &[&str] = &[
    "additionalItems",
    "additionalProperties",
    "allOf",
    "anyOf",
    "contains",
    "contentSchema",
    "else",
    "if",
    "items",
    "not",
    "oneOf",
    "prefixItems",
    "propertyNames",
    "then",
    "unevaluatedItems",
    "unevaluatedProperties",
];

/// Keywords whose value maps arbitrary names to schemas.
const SCHEMA_MAP_KEYWORDS: &[&str] = &[
    "$defs",
    "definitions",
    "dependencies",
    "dependentSchemas",
    "patternProperties",
    "properties",
];

/// Keywords holding instance data, which must not be searched for schemas.
const DATA_KEYWORDS: &[&str] = &["const", "default", "enum", "examples"];

/// One loaded schema file. Boxed values never move once indexed, so subschemas
/// can be identified by address.
pub struct SchemaDoc {
    pub draft: Draft,
    root: Box<Value>,
    root_base: String,
    /// Absolute URI (without fragment) to JSON pointer.
    resources: HashMap<String, String>,
    /// `uri#name` to JSON pointer.
    anchors: HashMap<String, String>,
    dynamic_anchors: HashSet<String>,
    /// Base URIs established by `$id`, by schema address.
    bases: HashMap<usize, String>,
    /// URIs of other documents this one refers to.
    external: Vec<String>,
}

fn address(value: &Value) -> usize {
    value as *const Value as usize
}

/// Splits off the fragment, percent-decoded. An absent fragment is empty.
pub fn split_fragment(uri: &str) -> (&str, String) {
    let (uri, fragment) = uri.split_once('#').unwrap_or((uri, ""));
    let fragment = percent_encoding::percent_decode_str(fragment);
    (uri, fragment.decode_utf8_lossy().into_owned())
}

pub fn join(base: &str, reference: &str) -> Option<String> {
    let joined = match Url::parse(base) {
        Ok(base) => base.join(reference),
        Err(_) => Url::parse(reference),
    };
    joined.ok().map(String::from)
}

fn escape_pointer(token: &str) -> String {
    token.replace('~', "~0").replace('/', "~1")
}

impl SchemaDoc {
    /// Parses a schema, which may itself contain comments.
    pub fn parse(uri: &str, text: &str, default_draft: Draft) -> Result<SchemaDoc, String> {
        let parsed = parser::parse(text);
        if let Some(e) = parsed.fatal() {
            let line = text[..e.span.start].matches('\n').count() + 1;
            return Err(format!("{} on line {line}", e.message));
        }
        let root = parsed.root.ok_or("the file is empty")?.to_value();
        Ok(SchemaDoc::new(uri, root, default_draft))
    }

    pub fn new(uri: &str, root: Value, default_draft: Draft) -> SchemaDoc {
        let root = Box::new(root);
        let dialect = root.get("$schema").and_then(Value::as_str).unwrap_or("");
        let draft = match dialect {
            d if d.contains("draft-03") || d.contains("draft-04") => 4,
            d if d.contains("draft-06") => 6,
            d if d.contains("draft-07") => 7,
            d if d.contains("2019-09") => 2019,
            d if d.contains("2020-12") => 2020,
            _ => default_draft,
        };
        let uri = split_fragment(uri).0.to_string();
        let mut doc = SchemaDoc {
            draft,
            root: Box::new(Value::Null),
            root_base: uri.clone(),
            resources: HashMap::from([(uri.clone(), String::new())]),
            anchors: HashMap::new(),
            dynamic_anchors: HashSet::new(),
            bases: HashMap::new(),
            external: Vec::new(),
        };
        doc.index(&root, &uri, "", true);
        if let Some(base) = doc.bases.get(&address(&root)) {
            doc.root_base = base.clone();
        }
        doc.root = root;
        let resources = &doc.resources;
        doc.external.retain(|uri| !resources.contains_key(uri));
        doc.external.sort();
        doc.external.dedup();
        doc
    }

    /// Records identifiers and references below `value`. Identifiers only
    /// count in known schema positions, references are collected everywhere
    /// because a `$ref` may point into an unknown keyword.
    fn index(&mut self, value: &Value, base: &str, pointer: &str, known: bool) {
        let map = match value {
            Value::Object(map) => map,
            Value::Array(items) => {
                for (i, item) in items.iter().enumerate() {
                    self.index(item, base, &format!("{pointer}/{i}"), known);
                }
                return;
            }
            _ => return,
        };
        let text = |key: &str| map.get(key).and_then(Value::as_str);
        let mut base = base.to_string();

        if known {
            let id = text(if self.draft == 4 { "id" } else { "$id" });
            // Up to draft 7, `$ref` hides all of its siblings.
            if let Some(id) = id.filter(|_| self.draft >= 2019 || !map.contains_key("$ref"))
                && let Some(absolute) = join(&base, id)
            {
                let (uri, fragment) = split_fragment(&absolute);
                if !id.starts_with('#') {
                    base = uri.to_string();
                    self.resources.insert(base.clone(), pointer.to_string());
                    self.bases.insert(address(value), base.clone());
                }
                if !fragment.is_empty() && !fragment.starts_with('/') {
                    let anchor = format!("{base}#{fragment}");
                    self.anchors.insert(anchor, pointer.to_string());
                }
            }
            if self.draft >= 2019 {
                for key in ["$anchor", "$dynamicAnchor"] {
                    if let Some(name) = text(key) {
                        let anchor = format!("{base}#{name}");
                        if key == "$dynamicAnchor" {
                            self.dynamic_anchors.insert(anchor.clone());
                        }
                        self.anchors.insert(anchor, pointer.to_string());
                    }
                }
            }
        }
        for key in ["$ref", "$dynamicRef", "$recursiveRef"] {
            if let Some(uri) = text(key).and_then(|r| join(&base, r)) {
                self.external.push(split_fragment(&uri).0.to_string());
            }
        }

        for (key, child) in map {
            let key = key.as_str();
            let pointer = format!("{pointer}/{}", escape_pointer(key));
            if DATA_KEYWORDS.contains(&key) {
                continue;
            }
            match child {
                Value::Object(members) if SCHEMA_MAP_KEYWORDS.contains(&key) => {
                    for (name, member) in members {
                        let pointer = format!("{pointer}/{}", escape_pointer(name));
                        self.index(member, &base, &pointer, known);
                    }
                }
                _ => {
                    let known = known && SCHEMA_KEYWORDS.contains(&key);
                    self.index(child, &base, &pointer, known);
                }
            }
        }
    }

    fn root(&self) -> Schema<'_> {
        Schema {
            value: &self.root,
            base: &self.root_base,
            doc: self,
        }
    }
}

/// A subschema together with what is needed to resolve references inside it.
#[derive(Clone, Copy)]
pub struct Schema<'a> {
    pub value: &'a Value,
    pub base: &'a str,
    pub doc: &'a SchemaDoc,
}

impl<'a> Schema<'a> {
    pub fn get(&self, key: &str) -> Option<&'a Value> {
        self.value.get(key)
    }

    pub fn address(&self) -> usize {
        address(self.value)
    }

    /// Wraps a value found somewhere below this schema.
    pub fn child(&self, value: &'a Value) -> Schema<'a> {
        let base = self.doc.bases.get(&address(value));
        Schema {
            value,
            base: base.map_or(self.base, String::as_str),
            doc: self.doc,
        }
    }

    fn walk(self, pointer: &str) -> Option<Schema<'a>> {
        pointer.split('/').skip(1).try_fold(self, |at, token| {
            let token = token.replace("~1", "/").replace("~0", "~");
            let value = match at.value {
                Value::Object(map) => map.get(&token),
                Value::Array(items) => items.get(token.parse::<usize>().ok()?),
                _ => None,
            };
            Some(at.child(value?))
        })
    }
}

/// The schema of a document along with everything it transitively refers to.
#[derive(Default)]
pub struct SchemaSet {
    root_uri: String,
    docs: Vec<Arc<SchemaDoc>>,
}

impl SchemaSet {
    pub fn new(root_uri: &str, docs: Vec<Arc<SchemaDoc>>) -> SchemaSet {
        SchemaSet {
            root_uri: root_uri.to_string(),
            docs,
        }
    }

    pub fn root(&self) -> Option<Schema<'_>> {
        self.lookup(&self.root_uri)
    }

    /// Finds the schema an absolute URI identifies.
    pub fn lookup(&self, uri: &str) -> Option<Schema<'_>> {
        let (uri, fragment) = split_fragment(uri);
        let find = |doc: &&Arc<SchemaDoc>| doc.resources.contains_key(uri);
        let doc = self.docs.iter().find(find)?;
        if !fragment.is_empty() && !fragment.starts_with('/') {
            let pointer = doc.anchors.get(&format!("{uri}#{fragment}"))?;
            return doc.root().walk(pointer);
        }
        let resource = doc.root().walk(&doc.resources[uri])?;
        resource.walk(&fragment)
    }

    pub fn resolve(&self, from: Schema, reference: &str) -> Option<Schema<'_>> {
        self.lookup(&join(from.base, reference)?)
    }

    /// Resolves `$dynamicRef`. `scope` lists the base URIs entered so far,
    /// outermost first.
    pub fn resolve_dynamic(
        &self,
        from: Schema,
        reference: &str,
        scope: &[&str],
    ) -> Option<Schema<'_>> {
        let uri = join(from.base, reference)?;
        let (_, name) = split_fragment(&uri);
        let is_dynamic =
            |anchor: &str| self.docs.iter().any(|d| d.dynamic_anchors.contains(anchor));
        if is_dynamic(&uri) {
            let mut candidates = scope.iter().map(|base| format!("{base}#{name}"));
            if let Some(anchor) = candidates.find(|a| is_dynamic(a)) {
                return self.lookup(&anchor);
            }
        }
        self.lookup(&uri)
    }

    /// Resolves draft 2019-09's `$recursiveRef`, which is always `#`.
    pub fn resolve_recursive(&self, from: Schema, scope: &[&str]) -> Option<Schema<'_>> {
        let recursive = |s: &Schema| s.get("$recursiveAnchor") == Some(&Value::Bool(true));
        let initial = self.lookup(from.base)?;
        if !recursive(&initial) {
            return Some(initial);
        }
        let outermost = scope
            .iter()
            .filter_map(|base| self.lookup(base))
            .find(recursive);
        Some(outermost.unwrap_or(initial))
    }
}

/// The result of an HTTP fetch, delivered to the main loop.
pub struct Fetched {
    pub uri: String,
    pub result: Result<String, String>,
}

#[derive(PartialEq, Clone, Copy)]
enum Stamp {
    Remote,
    /// Open in the editor at this version.
    Open(i32),
    /// On disk with this modification time.
    File(Option<SystemTime>),
}

enum State {
    Loading,
    Failed(String),
    Ready(Arc<SchemaDoc>),
}

impl From<Result<SchemaDoc, String>> for State {
    fn from(result: Result<SchemaDoc, String>) -> State {
        match result {
            Ok(doc) => State::Ready(Arc::new(doc)),
            Err(message) => State::Failed(message),
        }
    }
}

/// Caches schemas. Files are re-read when they change, remote schemas are
/// fetched once in the background.
pub struct SchemaStore {
    entries: HashMap<String, (Stamp, State)>,
    fetched: Sender<Fetched>,
}

/// What came of loading a schema and its references.
#[derive(Default)]
pub struct Loaded {
    pub set: SchemaSet,
    pub failures: Vec<(String, String)>,
    /// Every URI involved, including failed and pending ones.
    pub uris: HashSet<String>,
}

impl SchemaStore {
    pub fn new(fetched: Sender<Fetched>) -> SchemaStore {
        SchemaStore {
            entries: HashMap::new(),
            fetched,
        }
    }

    /// Loads a schema and everything it refers to. `open` provides the version
    /// and text of documents that are open in the editor, which take
    /// precedence over the file on disk.
    pub fn load<'t>(
        &mut self,
        root: &str,
        open: impl Fn(&str) -> Option<(i32, &'t str)>,
    ) -> Loaded {
        let root_uri = split_fragment(root).0.to_string();
        let mut loaded = Loaded::default();
        let mut docs = Vec::new();
        let mut queue = vec![root_uri.clone()];
        while let Some(uri) = queue.pop() {
            if !loaded.uris.insert(uri.clone()) {
                continue;
            }
            match self.entry(&uri, &open) {
                State::Loading => {}
                State::Failed(message) => loaded.failures.push((uri, message.clone())),
                State::Ready(doc) => {
                    // A remote schema has no business reading local files.
                    let remote = !uri.starts_with("file:");
                    let allowed = |u: &&String| !(remote && u.starts_with("file:"));
                    queue.extend(doc.external.iter().filter(allowed).cloned());
                    docs.push(doc.clone());
                }
            }
        }
        // A reference may name a resource embedded in another document by its
        // `$id`, in which case failing to fetch it separately is fine.
        loaded
            .failures
            .retain(|(uri, _)| !docs.iter().any(|d| d.resources.contains_key(uri)));
        loaded.set = SchemaSet::new(root, docs);
        loaded
    }

    fn entry<'t>(&mut self, uri: &str, open: impl Fn(&str) -> Option<(i32, &'t str)>) -> &State {
        let url = Url::parse(uri).ok();
        let path = url.as_ref().and_then(|u| u.to_file_path().ok());
        let is_http = uri.starts_with("http://") || uri.starts_with("https://");
        let text = open(uri);
        let stamp = match (&text, &path) {
            (Some((version, _)), _) => Stamp::Open(*version),
            (None, Some(path)) => Stamp::File(path.metadata().and_then(|m| m.modified()).ok()),
            (None, None) => Stamp::Remote,
        };
        let fresh = self.entries.get(uri).is_some_and(|(s, _)| *s == stamp);
        if !fresh {
            let state = if let Some((_, text)) = text {
                SchemaDoc::parse(uri, text, LATEST).into()
            } else if let Some(path) = path {
                std::fs::read_to_string(path)
                    .map_err(|e| e.to_string())
                    .and_then(|text| SchemaDoc::parse(uri, &text, LATEST))
                    .into()
            } else if is_http {
                let (uri, fetched) = (uri.to_string(), self.fetched.clone());
                std::thread::spawn(move || {
                    let result = fetch(&uri);
                    // The receiver only goes away when the server exits.
                    let _ = fetched.send(Fetched { uri, result });
                });
                State::Loading
            } else {
                State::Failed("unsupported URI".into())
            };
            self.entries.insert(uri.to_string(), (stamp, state));
        }
        &self.entries[uri].1
    }

    pub fn finish_fetch(&mut self, fetched: Fetched) {
        let Fetched { uri, result } = fetched;
        let doc = result.and_then(|text| SchemaDoc::parse(&uri, &text, LATEST));
        self.entries.insert(uri, (Stamp::Remote, doc.into()));
    }

    /// Forgets failures so that the next load tries again.
    pub fn retry_failed(&mut self) {
        self.entries
            .retain(|_, (_, state)| !matches!(state, State::Failed(_)));
    }
}

fn fetch(uri: &str) -> Result<String, String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(20)))
        .build()
        .into();
    agent
        .get(uri)
        .header("Accept", "application/schema+json, application/json, */*")
        .call()
        .and_then(|mut response| response.body_mut().read_to_string())
        .map_err(|e| e.to_string())
}
