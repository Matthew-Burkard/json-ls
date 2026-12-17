//! Schema evaluation.
//!
//! The same evaluator drives diagnostics, hover and completion: for the latter
//! two it records which subschemas apply to a target node.

use crate::formats;
use crate::parser::{Kind, Node, Span};
use crate::schema::{Schema, SchemaSet};
use fancy_regex::Regex;
use serde_json::{Map, Value};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

#[derive(Debug, Clone)]
pub struct Violation {
    pub span: Span,
    kind: ViolationKind,
    /// Finishing the document could still fix this.
    incomplete: bool,
}

#[derive(Debug, Clone, PartialEq)]
enum ViolationKind {
    /// Expected one of these types.
    Type(Vec<String>),
    /// Expected one of these values, as JSON.
    Enum(Vec<String>),
    Other(String),
}

impl Violation {
    pub fn message(&self) -> String {
        match &self.kind {
            ViolationKind::Type(types) => format!("Expected {}", types.join(" or ")),
            ViolationKind::Enum(values) if values.len() == 1 => {
                format!("Value must be {}", values[0])
            }
            ViolationKind::Enum(values) => {
                let shown: Vec<_> = values.iter().take(20).map(String::as_str).collect();
                let more = if values.len() > 20 { ", …" } else { "" };
                format!("Value must be one of: {}{more}", shown.join(", "))
            }
            ViolationKind::Other(message) => message.clone(),
        }
    }
}

/// Compiled `pattern`s, kept between validations.
#[derive(Default)]
pub struct RegexCache(RefCell<HashMap<String, Option<Rc<Regex>>>>);

impl RegexCache {
    /// Patterns that fail to compile or are too expensive match everything.
    fn is_match(&self, pattern: &str, text: &str) -> bool {
        let mut cache = self.0.borrow_mut();
        let regex = match cache.get(pattern) {
            Some(regex) => regex.clone(),
            None => {
                let regex = Regex::new(&translate_pattern(pattern)).ok().map(Rc::new);
                cache.insert(pattern.to_string(), regex.clone());
                regex
            }
        };
        regex.is_none_or(|r| r.is_match(text).unwrap_or(true))
    }
}

/// Adapts ECMAScript regex syntax where Rust's gives it another meaning.
pub fn translate_pattern(pattern: &str) -> String {
    let mut out = String::with_capacity(pattern.len());
    let mut in_class = false;
    let mut chars = pattern.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some('d') => out.push_str(if in_class { "0-9" } else { "[0-9]" }),
                Some('D') if !in_class => out.push_str("[^0-9]"),
                Some('w') => out.push_str(if in_class {
                    "A-Za-z0-9_"
                } else {
                    "[A-Za-z0-9_]"
                }),
                Some('W') if !in_class => out.push_str("[^A-Za-z0-9_]"),
                Some(escaped) => out.extend(['\\', escaped]),
                None => out.push('\\'),
            },
            '[' if in_class => out.push_str("\\["),
            '[' => {
                in_class = true;
                out.push('[');
                if chars.next_if_eq(&'^').is_some() {
                    out.push('^');
                }
                // `[]` matches nothing and `[^]` anything; Rust would take
                // the bracket literally.
                if chars.next_if_eq(&']').is_some() {
                    in_class = false;
                    let negated = out.ends_with('^');
                    out.truncate(out.len() - if negated { 2 } else { 1 });
                    out.push_str(if negated { "[\\s\\S]" } else { "(?!)" });
                }
            }
            ']' => {
                in_class = false;
                out.push(']');
            }
            '&' | '~' if in_class => out.extend(['\\', c]),
            _ => out.push(c),
        }
    }
    out
}

/// A string that is equal for equal JSON values: object key order does not
/// matter, nor does writing 1 as 1.0.
fn canonical(value: &Value) -> String {
    match value {
        Value::Number(n) => match n.as_f64() {
            Some(0.0) => "0".into(),
            // Displaying a float never uses an exponent.
            Some(f) if n.is_f64() => f.to_string(),
            _ => n.to_string(),
        },
        Value::Array(items) => {
            let items: Vec<_> = items.iter().map(canonical).collect();
            format!("[{}]", items.join(","))
        }
        Value::Object(map) => {
            let mut members: Vec<_> = map
                .iter()
                .map(|(k, v)| format!("{}:{}", Value::from(k.as_str()), canonical(v)))
                .collect();
            members.sort();
            format!("{{{}}}", members.join(","))
        }
        _ => value.to_string(),
    }
}

fn type_matches(kind: &Kind, name: &str) -> bool {
    match kind {
        Kind::Missing => true,
        Kind::Null => name == "null",
        Kind::Bool(_) => name == "boolean",
        Kind::String(_) => name == "string",
        Kind::Array { .. } => name == "array",
        Kind::Object { .. } => name == "object",
        Kind::Number(n) => {
            let integral = || !n.is_f64() || n.as_f64().is_some_and(|f| f.fract() == 0.0);
            name == "number" || (name == "integer" && integral())
        }
    }
}

fn plural(n: u64, noun: &str) -> String {
    let suffix = match (n, noun) {
        (1, _) => "",
        _ => "s",
    };
    match noun {
        "property" if n != 1 => format!("{n} properties"),
        _ => format!("{n} {noun}{suffix}"),
    }
}

#[derive(Default)]
struct Outcome {
    errors: Vec<Violation>,
    /// Which children have been looked at, for the `unevaluated*` keywords.
    /// Empty means none.
    seen: Vec<bool>,
}

impl Outcome {
    fn see(&mut self, index: usize, len: usize) {
        self.seen.resize(len, false);
        self.seen[index] = true;
    }

    fn see_all(&mut self, len: usize) {
        self.seen = vec![true; len];
    }

    fn merge_seen(&mut self, other: &[bool]) {
        if self.seen.len() < other.len() {
            self.seen.resize(other.len(), false);
        }
        for (a, b) in self.seen.iter_mut().zip(other) {
            *a |= b;
        }
    }

    fn merge(&mut self, other: Outcome) {
        self.merge_seen(&other.seen);
        self.errors.extend(other.errors);
    }
}

struct Evaluator<'a> {
    set: &'a SchemaSet,
    regexes: &'a RegexCache,
    root: *const Node,
    /// Problems right at the cursor do not rule out an `anyOf` branch, because
    /// the user is still typing there.
    cursor: Option<usize>,
    target: Option<*const Node>,
    hits: Vec<Schema<'a>>,
    /// Base URIs entered so far, for dynamic references.
    scope: Vec<&'a str>,
    /// Schema and node pairs being evaluated, to stop on reference cycles.
    active: Vec<(usize, *const Node)>,
}

impl<'a> Evaluator<'a> {
    fn new(set: &'a SchemaSet, regexes: &'a RegexCache, root: &Node) -> Self {
        Evaluator {
            set,
            regexes,
            root,
            cursor: None,
            target: None,
            hits: Vec::new(),
            scope: Vec::new(),
            active: Vec::new(),
        }
    }
}

pub fn validate(set: &SchemaSet, regexes: &RegexCache, root: &Node) -> Vec<Violation> {
    let Some(schema) = set.root() else {
        return Vec::new();
    };
    let mut errors = Evaluator::new(set, regexes, root).eval(schema, root).errors;
    // Several branches may report the very same thing.
    let mut unique: Vec<Violation> = Vec::new();
    errors.sort_by_key(|e| e.span.start);
    for error in errors {
        let same = |u: &&Violation| u.span.start == error.span.start;
        if !unique
            .iter()
            .rev()
            .take_while(same)
            .any(|u| u.kind == error.kind)
        {
            unique.push(error);
        }
    }
    unique
}

/// The subschemas that apply to `target`, a node below `root`. Pass the cursor
/// while completing, to tolerate what is being typed.
pub fn schemas_for<'a>(
    set: &'a SchemaSet,
    regexes: &'a RegexCache,
    root: &Node,
    target: &Node,
    cursor: Option<usize>,
) -> Vec<Schema<'a>> {
    let Some(schema) = set.root() else {
        return Vec::new();
    };
    let mut evaluator = Evaluator::new(set, regexes, root);
    evaluator.target = Some(target);
    evaluator.cursor = cursor;
    evaluator.eval(schema, root);
    let mut hits: Vec<Schema> = Vec::new();
    for hit in evaluator.hits {
        if hits.iter().all(|h| h.address() != hit.address()) {
            hits.push(hit);
        }
    }
    hits
}

fn violation(span: Span, message: impl Into<String>) -> Violation {
    Violation {
        span,
        kind: ViolationKind::Other(message.into()),
        incomplete: false,
    }
}

fn unfinished(span: Span, message: impl Into<String>) -> Violation {
    Violation {
        incomplete: true,
        ..violation(span, message)
    }
}

impl<'a> Evaluator<'a> {
    fn eval(&mut self, schema: Schema<'a>, node: &Node) -> Outcome {
        let mut out = Outcome::default();
        let map = match schema.value {
            Value::Object(map) => map,
            Value::Bool(false) if !matches!(node.kind, Kind::Missing) => {
                out.errors
                    .push(violation(node.mark(), "No value is allowed here"));
                return out;
            }
            _ => return out,
        };
        let key = (schema.address(), node as *const Node);
        if self.active.contains(&key) {
            return out;
        }
        self.active.push(key);
        let enters = self.scope.last() != Some(&schema.base);
        if enters {
            self.scope.push(schema.base);
        }
        if self.target == Some(node as *const Node) {
            self.hits.push(schema);
        }

        self.eval_keywords(schema, map, node, &mut out);

        if enters {
            self.scope.pop();
        }
        self.active.pop();
        if matches!(node.kind, Kind::Missing) {
            out.errors.clear();
        }
        out
    }

    fn eval_keywords(
        &mut self,
        schema: Schema<'a>,
        map: &'a Map<String, Value>,
        node: &Node,
        out: &mut Outcome,
    ) {
        let set = self.set;
        let text = |key: &str| map.get(key).and_then(Value::as_str);
        if let Some(target) = text("$ref").and_then(|r| set.resolve(schema, r)) {
            let result = self.eval(target, node);
            out.merge(result);
        }
        if schema.doc.draft < 2019 && map.contains_key("$ref") {
            return;
        }
        if schema.doc.draft >= 2019 {
            let dynamic =
                text("$dynamicRef").and_then(|r| set.resolve_dynamic(schema, r, &self.scope));
            let recursive =
                text("$recursiveRef").and_then(|_| set.resolve_recursive(schema, &self.scope));
            for target in dynamic.into_iter().chain(recursive) {
                let result = self.eval(target, node);
                out.merge(result);
            }
        }

        self.general(map, node, out);
        match &node.kind {
            Kind::Number(n) => numeric(map, n.as_f64().unwrap_or(0.0), node, out),
            Kind::String(s) => self.string(map, s, node, out),
            Kind::Array { items, .. } => self.array(schema, map, items, node, out),
            Kind::Object { .. } => self.object(schema, map, node, out),
            _ => {}
        }
        self.combinators(schema, map, node, out);
        self.unevaluated(schema, map, node, out);
    }

    fn general(&mut self, map: &Map<String, Value>, node: &Node, out: &mut Outcome) {
        let mut push = |kind| {
            out.errors.push(Violation {
                span: node.mark(),
                kind,
                incomplete: false,
            })
        };
        let types: Vec<String> = match map.get("type") {
            Some(Value::String(t)) => vec![t.clone()],
            Some(Value::Array(ts)) => ts
                .iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect(),
            _ => vec![],
        };
        if !types.is_empty() && !types.iter().any(|t| type_matches(&node.kind, t)) {
            push(ViolationKind::Type(types));
        }
        let allowed = match (map.get("const"), map.get("enum")) {
            (Some(value), _) => std::slice::from_ref(value),
            (None, Some(Value::Array(values))) => values.as_slice(),
            _ => return,
        };
        let matches = match &node.kind {
            Kind::String(s) => allowed.iter().any(|v| v.as_str() == Some(s)),
            _ => {
                let actual = canonical(&node.to_value());
                allowed.iter().any(|v| canonical(v) == actual)
            }
        };
        if !matches {
            push(ViolationKind::Enum(
                allowed.iter().map(Value::to_string).collect(),
            ));
        }
    }

    fn string(&mut self, map: &Map<String, Value>, s: &str, node: &Node, out: &mut Outcome) {
        let length = s.chars().count() as u64;
        let mut push = |message| out.errors.push(violation(node.span.clone(), message));
        if let Some(min) = limit(map, "minLength").filter(|&min| length < min) {
            push(format!(
                "Must be at least {} long",
                plural(min, "character")
            ));
        }
        if let Some(max) = limit(map, "maxLength").filter(|&max| length > max) {
            push(format!("Must be at most {} long", plural(max, "character")));
        }
        if let Some(pattern) = map.get("pattern").and_then(Value::as_str)
            && !self.regexes.is_match(pattern, s)
        {
            push(format!("Must match the pattern {pattern}"));
        }
        if let Some(format) = map.get("format").and_then(Value::as_str)
            && !formats::is_valid(format, s)
        {
            push(format!("Not a valid {format}"));
        }
    }

    fn array(
        &mut self,
        schema: Schema<'a>,
        map: &'a Map<String, Value>,
        items: &[Node],
        node: &Node,
        out: &mut Outcome,
    ) {
        let count = items.len() as u64;
        if let Some(min) = limit(map, "minItems").filter(|&min| count < min) {
            let message = format!("Must have at least {}", plural(min, "item"));
            out.errors.push(unfinished(node.mark(), message));
        }
        if let Some(max) = limit(map, "maxItems").filter(|&max| count > max) {
            let message = format!("Must have at most {}", plural(max, "item"));
            out.errors.push(violation(node.mark(), message));
        }
        if map.get("uniqueItems") == Some(&Value::Bool(true)) {
            let mut known = std::collections::HashSet::new();
            for item in items.iter().filter(|i| !matches!(i.kind, Kind::Missing)) {
                if !known.insert(canonical(&item.to_value())) {
                    out.errors.push(violation(item.mark(), "Duplicate item"));
                }
            }
        }

        // `items` with a list is the older spelling of `prefixItems`.
        let (prefix, rest) = match (map.get("prefixItems"), map.get("items")) {
            (None, Some(Value::Array(prefix))) => (prefix.as_slice(), map.get("additionalItems")),
            (Some(Value::Array(prefix)), rest) => (prefix.as_slice(), rest),
            (_, rest) => (&[][..], rest),
        };
        for (i, item) in items.iter().enumerate() {
            let Some(sub) = prefix.get(i).or(rest) else {
                break;
            };
            if i >= prefix.len() && sub == &Value::Bool(false) {
                let message = format!("Must have at most {}", plural(prefix.len() as u64, "item"));
                out.errors.push(violation(item.mark(), message));
            } else {
                let result = self.eval(schema.child(sub), item);
                out.errors.extend(result.errors);
            }
            out.see(i, items.len());
        }

        if let Some(sub) = map.get("contains") {
            let mut found = 0;
            for (i, item) in items.iter().enumerate() {
                if self.matches(schema.child(sub), item) {
                    found += 1;
                    if schema.doc.draft >= 2020 {
                        out.see(i, items.len());
                    }
                }
            }
            let (min, max) = if schema.doc.draft >= 2019 {
                (limit(map, "minContains"), limit(map, "maxContains"))
            } else {
                (None, None)
            };
            let min = min.unwrap_or(1);
            if found < min {
                let message = format!("Must contain at least {}", plural(min, "matching item"));
                out.errors.push(unfinished(node.mark(), message));
            }
            if let Some(max) = max.filter(|&max| found > max) {
                let message = format!("Must contain at most {}", plural(max, "matching item"));
                out.errors.push(violation(node.mark(), message));
            }
        }
    }

    /// Whether a property must be exempt from "not allowed" checks: the root
    /// `$schema` is how documents name their schema, which schemas themselves
    /// rarely account for.
    fn is_schema_link(&self, node: &Node, key: &str) -> bool {
        std::ptr::eq(self.root, node) && key == "$schema"
    }

    fn object(
        &mut self,
        schema: Schema<'a>,
        map: &'a Map<String, Value>,
        node: &Node,
        out: &mut Outcome,
    ) {
        let props = node.props();
        let has = |name: &str| props.iter().any(|p| p.key == name);
        let missing = |name: &str, why: &str| {
            let message = format!("Missing required property \"{name}\"{why}");
            unfinished(node.mark(), message)
        };
        let names = |list: &'a Value| {
            list.as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
        };

        if let Some(required) = map.get("required") {
            let absent = names(required).filter(|n| !has(n));
            out.errors.extend(absent.map(|name| missing(name, "")));
        }
        let count = props.len() as u64;
        if let Some(min) = limit(map, "minProperties").filter(|&min| count < min) {
            let message = format!("Must have at least {}", plural(min, "property"));
            out.errors.push(unfinished(node.mark(), message));
        }
        if let Some(max) = limit(map, "maxProperties").filter(|&max| count > max) {
            let message = format!("Must have at most {}", plural(max, "property"));
            out.errors.push(violation(node.mark(), message));
        }

        let object = |key: &str| map.get(key).and_then(Value::as_object);
        let properties = object("properties");
        let patterns = object("patternProperties");
        let additional = map.get("additionalProperties");
        for (i, prop) in props.iter().enumerate() {
            let mut subs: Vec<&'a Value> = Vec::new();
            subs.extend(properties.and_then(|p| p.get(&prop.key)));
            for (pattern, sub) in patterns.into_iter().flatten() {
                if self.regexes.is_match(pattern, &prop.key) {
                    subs.push(sub);
                }
            }
            if subs.is_empty() && !self.is_schema_link(node, &prop.key) {
                subs.extend(additional);
            }
            for sub in subs {
                out.see(i, props.len());
                if sub == &Value::Bool(false) {
                    out.errors.push(not_allowed(prop));
                } else {
                    let result = self.eval(schema.child(sub), &prop.value);
                    out.errors.extend(result.errors);
                }
            }
            if let Some(sub) = map.get("propertyNames") {
                let name = Node {
                    span: prop.key_span.clone(),
                    kind: Kind::String(prop.key.clone()),
                };
                if !self.is_schema_link(node, &prop.key) {
                    let result = self.eval(schema.child(sub), &name);
                    out.errors.extend(result.errors);
                }
            }
        }

        // `dependencies` is the older spelling of both `dependent*` keywords.
        let dependents = ["dependencies", "dependentRequired", "dependentSchemas"];
        for (name, dependent) in dependents.into_iter().filter_map(object).flatten() {
            if !has(name) {
                continue;
            }
            match dependent {
                Value::Array(_) => {
                    let why = format!(", needed by \"{name}\"");
                    let absent = names(dependent).filter(|n| !has(n));
                    out.errors.extend(absent.map(|name| missing(name, &why)));
                }
                _ => {
                    let result = self.eval(schema.child(dependent), node);
                    out.merge(result);
                }
            }
        }
    }

    /// Evaluates for a yes or no answer only.
    fn matches(&mut self, schema: Schema<'a>, node: &Node) -> bool {
        let hits = self.hits.len();
        let valid = self.eval(schema, node).errors.is_empty();
        self.hits.truncate(hits);
        valid
    }

    fn combinators(
        &mut self,
        schema: Schema<'a>,
        map: &'a Map<String, Value>,
        node: &Node,
        out: &mut Outcome,
    ) {
        let list = |key: &str| map.get(key).and_then(Value::as_array);
        for sub in list("allOf").into_iter().flatten() {
            let result = self.eval(schema.child(sub), node);
            out.merge(result);
        }
        for key in ["anyOf", "oneOf"] {
            if let Some(subs) = list(key) {
                self.alternatives(schema, subs, key == "oneOf", node, out);
            }
        }
        if let Some(sub) = map.get("not")
            && self.matches(schema.child(sub), node)
        {
            out.errors.push(violation(
                node.mark(),
                "Matches a schema that is not allowed",
            ));
        }
        if let Some(condition) = map.get("if").filter(|_| schema.doc.draft >= 7) {
            let hits = self.hits.len();
            let result = self.eval(schema.child(condition), node);
            self.hits.truncate(hits);
            let holds = result.errors.is_empty();
            if holds {
                out.merge_seen(&result.seen);
            }
            if let Some(branch) = map.get(if holds { "then" } else { "else" }) {
                let result = self.eval(schema.child(branch), node);
                out.merge(result);
            }
        }
    }

    fn alternatives(
        &mut self,
        schema: Schema<'a>,
        subs: &'a [Value],
        exactly_one: bool,
        node: &Node,
        out: &mut Outcome,
    ) {
        let before = self.hits.len();
        let mut failed = Vec::new();
        let mut valid = 0;
        let mut plausible = Vec::new();
        let mut implausible = Vec::new();
        for sub in subs {
            let result = self.eval(schema.child(sub), node);
            let hits = self.hits.split_off(before);
            let at_cursor = |e: &Violation| {
                self.cursor
                    .is_some_and(|c| e.span.start <= c && c <= e.span.end)
                    && !(node.is_container() && e.span == node.mark())
            };
            if result.errors.iter().all(|e| e.incomplete || at_cursor(e)) {
                plausible.extend(hits);
            } else {
                implausible.extend(hits);
            }
            if result.errors.is_empty() {
                valid += 1;
                out.merge_seen(&result.seen);
            } else {
                failed.push(result);
            }
        }
        self.hits.extend(if plausible.is_empty() {
            implausible
        } else {
            plausible
        });

        if valid > 1 && exactly_one {
            let message = format!("Matches {valid} of the alternatives, but must match only one");
            out.errors.push(violation(node.mark(), message));
        }
        if valid == 0 && !failed.is_empty() {
            out.merge(closest(failed, node));
        }
    }

    fn unevaluated(
        &mut self,
        schema: Schema<'a>,
        map: &'a Map<String, Value>,
        node: &Node,
        out: &mut Outcome,
    ) {
        if schema.doc.draft < 2019 {
            return;
        }
        if let (Some(sub), Kind::Object { props, .. }) =
            (map.get("unevaluatedProperties"), &node.kind)
        {
            for (i, prop) in props.iter().enumerate() {
                let seen = out.seen.get(i) == Some(&true);
                if seen || self.is_schema_link(node, &prop.key) {
                    continue;
                }
                if sub == &Value::Bool(false) {
                    out.errors.push(not_allowed(prop));
                } else {
                    let result = self.eval(schema.child(sub), &prop.value);
                    out.errors.extend(result.errors);
                }
            }
            out.see_all(props.len());
        }
        if let (Some(sub), Kind::Array { items, .. }) = (map.get("unevaluatedItems"), &node.kind) {
            for (i, item) in items.iter().enumerate() {
                if out.seen.get(i) != Some(&true) {
                    let result = self.eval(schema.child(sub), item);
                    out.errors.extend(result.errors);
                }
            }
            out.see_all(items.len());
        }
    }
}

fn not_allowed(prop: &crate::parser::Prop) -> Violation {
    let message = format!("Property \"{}\" is not allowed", prop.key);
    violation(prop.key_span.clone(), message)
}

/// Picks what to report when no alternative matches: the combined expectation
/// if all of them are simple, otherwise the errors of the closest one.
fn closest(failed: Vec<Outcome>, node: &Node) -> Outcome {
    let mark = node.mark();
    let mut types = Vec::new();
    let mut values = Vec::new();
    let mut simple = true;
    for outcome in &failed {
        for error in &outcome.errors {
            let (into, from) = match &error.kind {
                ViolationKind::Type(t) if error.span == mark => (&mut types, t),
                ViolationKind::Enum(v) if error.span == mark => (&mut values, v),
                _ => {
                    simple = false;
                    break;
                }
            };
            for name in from {
                if !into.contains(name) {
                    into.push(name.clone());
                }
            }
        }
    }
    let combined = match (types.is_empty(), values.is_empty()) {
        (false, true) => Some(ViolationKind::Type(types)),
        (true, false) => Some(ViolationKind::Enum(values)),
        _ => None,
    };
    if let Some(kind) = combined.filter(|_| simple) {
        return Outcome {
            errors: vec![Violation {
                span: mark,
                kind,
                incomplete: false,
            }],
            seen: Vec::new(),
        };
    }
    // Being of the wrong type altogether is furthest away, then having a wrong
    // discriminator such as `"kind": "other"`.
    let distance = |outcome: &Outcome| {
        let wrong_type = outcome
            .errors
            .iter()
            .any(|e| e.span == mark && matches!(e.kind, ViolationKind::Type(_)));
        let wrong_values = outcome
            .errors
            .iter()
            .filter(|e| e.span != mark && matches!(e.kind, ViolationKind::Enum(_)))
            .count();
        // An alternative that knows none of the properties, such as a reference
        // object, is not what the user meant either.
        let unrelated = !outcome.seen.contains(&true);
        (wrong_type, unrelated, wrong_values, outcome.errors.len())
    };
    failed.into_iter().min_by_key(distance).unwrap_or_default()
}

/// A non-negative integer keyword.
fn limit(map: &Map<String, Value>, key: &str) -> Option<u64> {
    let n = map.get(key)?.as_f64()?;
    (n >= 0.0).then_some(n as u64)
}

fn numeric(map: &Map<String, Value>, n: f64, node: &Node, out: &mut Outcome) {
    let mut push = |message| out.errors.push(violation(node.span.clone(), message));
    let number = |key: &str| map.get(key).and_then(Value::as_f64);
    // Draft 4 uses a boolean to make the plain limit exclusive.
    let exclusive = |key: &str| map.get(key) == Some(&Value::Bool(true));

    if let Some(min) = number("minimum") {
        if exclusive("exclusiveMinimum") && n <= min {
            push(format!("Must be greater than {min}"));
        } else if n < min {
            push(format!("Must be at least {min}"));
        }
    }
    if let Some(max) = number("maximum") {
        if exclusive("exclusiveMaximum") && n >= max {
            push(format!("Must be less than {max}"));
        } else if n > max {
            push(format!("Must be at most {max}"));
        }
    }
    if let Some(min) = number("exclusiveMinimum").filter(|&min| n <= min) {
        push(format!("Must be greater than {min}"));
    }
    if let Some(max) = number("exclusiveMaximum").filter(|&max| n >= max) {
        push(format!("Must be less than {max}"));
    }
    if let Some(step) = number("multipleOf").filter(|&s| s > 0.0)
        && !is_multiple(n, step)
    {
        push(format!("Must be a multiple of {step}"));
    }
}

/// Splits a float into the integers `(digits, exponent)` of its shortest
/// decimal form.
fn decimal(n: f64) -> Option<(u128, i32)> {
    let text = format!("{:e}", n.abs());
    let (mantissa, exponent) = text.split_once('e')?;
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = format!("{whole}{fraction}").parse().ok()?;
    Some((
        digits,
        exponent.parse::<i32>().ok()? - fraction.len() as i32,
    ))
}

/// Exact decimal divisibility, so that 0.3 is a multiple of 0.1.
fn is_multiple(n: f64, step: f64) -> bool {
    let (Some((n, n_exp)), Some((step, step_exp))) = (decimal(n), decimal(step)) else {
        return true;
    };
    // A double has at most 17 digits, so these products fit in 128 bits.
    let shift = n_exp - step_exp;
    if shift >= 0 {
        (0..shift).fold(n % step, |rest, _| rest * 10 % step) == 0
    } else {
        let scale = 10u128.checked_pow(shift.unsigned_abs());
        let divisor = scale.and_then(|s| step.checked_mul(s));
        n == 0 || divisor.is_some_and(|d| n % d == 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::parse;
    use crate::schema::{Draft, SchemaDoc};
    use serde_json::json;
    use std::sync::Arc;

    fn messages(schema: Value, text: &str) -> Vec<String> {
        let doc = SchemaDoc::new("test:///schema.json", schema, 2020);
        let set = SchemaSet::new("test:///schema.json", vec![Arc::new(doc)]);
        let root = parse(text).root.unwrap();
        let errors = validate(&set, &RegexCache::default(), &root);
        errors.iter().map(Violation::message).collect()
    }

    #[test]
    fn combines_simple_alternatives() {
        let schema = json!({"anyOf": [{"type": "string"}, {"type": "number"}]});
        assert_eq!(messages(schema, "null"), ["Expected string or number"]);
        let schema = json!({"oneOf": [{"const": "a"}, {"const": "b"}]});
        assert_eq!(
            messages(schema, "\"c\""),
            [r#"Value must be one of: "a", "b""#]
        );
    }

    #[test]
    fn reports_the_branch_with_the_right_discriminator() {
        let schema = json!({"oneOf": [
            {"properties": {"kind": {"const": "a"}}, "required": ["kind"]},
            {"properties": {"kind": {"const": "b"}}, "required": ["kind", "x", "y"]}
        ]});
        assert_eq!(
            messages(schema, r#"{"kind": "b", "x": 1}"#),
            ["Missing required property \"y\""]
        );
    }

    #[test]
    fn prefers_listing_values_over_showing_a_pattern() {
        let schema = json!({"anyOf": [{"enum": ["a", "b"]}, {"pattern": "^[Aa]|[Bb]$"}]});
        assert_eq!(
            messages(schema, "\"c\""),
            [r#"Value must be one of: "a", "b""#]
        );
    }

    #[test]
    fn prefers_the_branch_that_knows_the_properties() {
        let schema = json!({"oneOf": [
            {"required": ["$ref"], "properties": {"$ref": {}}},
            {"properties": {"type": {"enum": ["string"]}}}
        ]});
        assert_eq!(
            messages(schema, r#"{"type": "strin"}"#),
            [r#"Value must be "string""#]
        );
    }

    #[test]
    fn root_schema_link_is_always_allowed() {
        let schema = json!({"additionalProperties": false, "properties": {"a": {}}});
        assert_eq!(
            messages(schema, r#"{"$schema": "x", "a": {"$schema": 1}, "b": 1}"#),
            ["Property \"b\" is not allowed"]
        );
    }

    #[test]
    fn translates_ecma_patterns() {
        let cache = RegexCache::default();
        assert!(cache.is_match(r"^[^[\]]+$", "ab"));
        assert!(!cache.is_match(r"^[^[\]]+$", "a[b"));
        assert!(cache.is_match(r"^[\w&&.-]+\/\d$", "a-b&/1"));
        assert!(!cache.is_match(r"^\d$", "߀"));
        assert!(cache.is_match("[^]", "\n"));
        assert!(!cache.is_match("[]", "a"));
    }

    fn compatible(compatibility: &str, draft: Draft) -> bool {
        let mut valid = true;
        for constraint in compatibility.split(',') {
            let version = constraint.trim_start_matches(['<', '=']).parse().unwrap();
            valid = match constraint {
                c if c.starts_with("<=") => draft <= version,
                c if c.starts_with('=') => draft == version,
                _ => draft >= version,
            };
            if draft <= version {
                break;
            }
        }
        valid
    }

    /// Runs the official test suite. Clone
    /// https://github.com/json-schema-org/JSON-Schema-Test-Suite and run
    /// `JSON_SCHEMA_TEST_SUITE=path cargo test -- --ignored --nocapture`.
    #[test]
    #[ignore = "needs a checkout of JSON-Schema-Test-Suite"]
    fn official_suite() {
        let path = std::env::var("JSON_SCHEMA_TEST_SUITE").unwrap();
        // The official meta-schemas, saved from json-schema.org.
        let metaschemas = std::env::var("JSON_SCHEMA_METASCHEMAS").ok();
        let mut meta = Vec::new();
        for entry in metaschemas
            .iter()
            .flat_map(|p| std::fs::read_dir(p).unwrap())
        {
            let text = std::fs::read_to_string(entry.unwrap().path()).unwrap();
            let value: Value = serde_json::from_str(&text).unwrap();
            let id = value.get("$id").or(value.get("id")).unwrap();
            let uri = id.as_str().unwrap().to_string();
            meta.push(Arc::new(SchemaDoc::new(&uri, value, 2020)));
        }
        let (mut passed, mut failed) = (0, 0);
        let mut unexpected = 0;
        let mut files: Vec<_> = std::fs::read_dir(format!("{path}/validation/tests"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == "json"))
            .collect();
        files.sort();
        for file in files {
            let text = std::fs::read_to_string(&file).unwrap();
            let suite: Value = serde_json::from_str(&text).unwrap();
            for case in suite["tests"].as_array().unwrap() {
                let tags = case["tags"].as_array();
                // `format` is deliberately always checked.
                if tags.is_some_and(|t| t.contains(&json!("format-annotation"))) {
                    continue;
                }
                for draft in [4, 6, 7, 2019, 2020] {
                    if !case["compatibility"]
                        .as_str()
                        .is_none_or(|c| compatible(c, draft))
                    {
                        continue;
                    }
                    let uri = "test:///schema.json";
                    let mut docs =
                        vec![Arc::new(SchemaDoc::new(uri, case["schema"].clone(), draft))];
                    for (uri, schema) in case["externalSchemas"].as_object().into_iter().flatten() {
                        docs.push(Arc::new(SchemaDoc::new(uri, schema.clone(), draft)));
                    }
                    docs.extend(meta.iter().cloned());
                    let set = SchemaSet::new(uri, docs);
                    for test in case["tests"].as_array().unwrap() {
                        let text = test["data"].to_string();
                        let root = parse(&text).root.unwrap();
                        let errors = validate(&set, &RegexCache::default(), &root);
                        if errors.is_empty() == test["valid"].as_bool().unwrap() {
                            passed += 1;
                        } else {
                            failed += 1;
                            // Formats are checked loosely or not at all, and
                            // custom vocabularies are not supported.
                            let name = file.file_stem().unwrap().to_str().unwrap();
                            if !name.starts_with("format-") && name != "vocabulary" {
                                unexpected += 1;
                            }
                            println!(
                                "{draft} {}: {} / {}",
                                file.file_stem().unwrap().display(),
                                case["description"],
                                test["description"]
                            );
                        }
                    }
                }
            }
        }
        println!("{passed} passed, {failed} failed");
        assert_eq!(unexpected, 0);
    }
}
