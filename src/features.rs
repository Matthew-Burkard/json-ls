//! Completion, hover and document symbols.

use crate::parser::{Kind, Node, Parsed, Span, TokenKind};
use crate::refs;
use crate::schema::{Schema, SchemaSet};
use crate::text::LineIndex;
use crate::validate::{RegexCache, schemas_for};
use lsp_types::{
    CompletionItem, CompletionItemKind, CompletionItemTag, CompletionTextEdit, DocumentSymbol,
    Documentation, Hover, HoverContents, InsertTextFormat, MarkupContent, MarkupKind, SymbolKind,
    TextEdit,
};
use serde_json::Value;

pub struct Context<'a> {
    pub text: &'a str,
    pub lines: &'a LineIndex,
    pub parsed: &'a Parsed,
    pub schemas: &'a SchemaSet,
    pub regexes: &'a RegexCache,
    /// Whether the client understands snippets.
    pub snippets: bool,
}

/// What can be completed at the cursor.
enum Slot {
    Key {
        replace: Span,
        /// Index of the property being edited, if it already exists.
        current: Option<usize>,
        has_colon: bool,
    },
    Value {
        replace: Span,
    },
}

/// Finds what is being edited at `offset`. `path` receives the child indices
/// leading to the object (for keys) or value in question. Between array items
/// there is no such value yet, so one is inserted.
fn locate(node: &mut Node, parsed: &Parsed, offset: usize, path: &mut Vec<usize>) -> Option<Slot> {
    if !node.is_container() {
        let inside = node.span.start <= offset && offset <= node.span.end;
        let replace = node.span.clone();
        return inside.then_some(Slot::Value { replace });
    }
    if !node.encloses(offset) {
        return None;
    }
    let before = parsed.token_before(offset)?.clone();
    match &mut node.kind {
        Kind::Object { props, .. } => {
            for (i, prop) in props.iter_mut().enumerate() {
                if prop.key_span.start < offset && offset <= prop.key_span.end {
                    return Some(Slot::Key {
                        replace: prop.key_span.clone(),
                        current: Some(i),
                        has_colon: prop.after_colon.is_some(),
                    });
                }
                let Some(colon) = prop.after_colon else {
                    continue;
                };
                let absent = matches!(prop.value.kind, Kind::Missing) && prop.value.span.is_empty();
                if absent && before.span.end == colon {
                    prop.value.span = offset..offset;
                }
                if prop.value.span.start <= offset && offset <= prop.value.span.end {
                    path.push(i);
                    return locate(&mut prop.value, parsed, offset, path);
                }
            }
            // Not between a key, its colon and its value.
            let dangling = before.kind == TokenKind::Colon
                || props.iter().any(|p| p.key_span.end == before.span.end);
            (!dangling).then_some(Slot::Key {
                replace: offset..offset,
                current: None,
                has_colon: false,
            })
        }
        Kind::Array { items, .. } => {
            for (i, item) in items.iter_mut().enumerate() {
                if item.span.start <= offset && offset <= item.span.end {
                    path.push(i);
                    return locate(item, parsed, offset, path);
                }
            }
            let index = items.iter().filter(|i| i.span.end <= offset).count();
            let missing = Node {
                span: offset..offset,
                kind: Kind::Missing,
            };
            items.insert(index, missing);
            path.push(index);
            Some(Slot::Value {
                replace: offset..offset,
            })
        }
        _ => None,
    }
}

pub fn completion(cx: &Context, offset: usize) -> Vec<CompletionItem> {
    if cx.parsed.in_comment(offset) {
        return Vec::new();
    }
    let Some(mut root) = cx.parsed.root.clone() else {
        return Vec::new();
    };
    let mut path = Vec::new();
    let Some(slot) = locate(&mut root, cx.parsed, offset, &mut path) else {
        return Vec::new();
    };
    let Some(target) = path.iter().try_fold(&root, |node, &i| node.child(i)) else {
        return Vec::new();
    };
    let schemas = schemas_for(cx.schemas, cx.regexes, &root, target, Some(offset));
    match slot {
        Slot::Key {
            replace,
            current,
            has_colon,
        } => {
            let taken: Vec<&str> = target
                .props()
                .iter()
                .enumerate()
                .filter(|(i, _)| Some(*i) != current)
                .map(|(_, p)| p.key.as_str())
                .collect();
            let mut items = complete_keys(cx, &schemas, &taken, &replace, has_colon);
            let has = |key: &str| taken.contains(&key) || items.iter().any(|i| i.label == key);
            if path.is_empty() && !has("$schema") {
                let item = key_item(cx, "$schema", None, false, &replace, has_colon);
                items.push(item);
            }
            items
        }
        Slot::Value { replace } => complete_values(cx, &schemas, &replace),
    }
}

fn escape_snippet(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('$', "\\$")
        .replace('}', "\\}")
}

fn complete_keys(
    cx: &Context,
    schemas: &[Schema],
    taken: &[&str],
    replace: &Span,
    has_colon: bool,
) -> Vec<CompletionItem> {
    let required: Vec<&str> = schemas
        .iter()
        .filter_map(|s| s.get("required")?.as_array())
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let mut items: Vec<CompletionItem> = Vec::new();
    let mut add = |name: &str, schema: Option<Schema>| {
        if !taken.contains(&name) && items.iter().all(|i| i.label != name) {
            let is_required = required.contains(&name);
            items.push(key_item(cx, name, schema, is_required, replace, has_colon));
        }
    };
    for schema in schemas {
        let properties = schema.get("properties").and_then(Value::as_object);
        for (name, sub) in properties.into_iter().flatten() {
            if sub != &Value::Bool(false) {
                add(name, Some(schema.child(sub)));
            }
        }
        let names = schema
            .get("propertyNames")
            .and_then(|n| n.get("enum")?.as_array());
        for name in names.into_iter().flatten().filter_map(Value::as_str) {
            add(name, None);
        }
    }
    for name in &required {
        add(name, None);
    }
    items
}

fn key_item(
    cx: &Context,
    name: &str,
    schema: Option<Schema>,
    required: bool,
    replace: &Span,
    has_colon: bool,
) -> CompletionItem {
    let schemas = schema.map_or(vec![], |s| with_references(cx.schemas, s));
    let key = Value::from(name).to_string();
    let mut new_text = if cx.snippets {
        escape_snippet(&key)
    } else {
        key.clone()
    };
    if !has_colon {
        new_text.push_str(": ");
        if cx.snippets {
            new_text.push_str(&value_snippet(&schemas));
        }
        if cx.parsed.needs_comma(replace.end) {
            new_text.push(',');
        }
    }
    let deprecated = schemas
        .iter()
        .any(|s| s.get("deprecated") == Some(&Value::Bool(true)));
    CompletionItem {
        label: name.to_string(),
        kind: Some(CompletionItemKind::PROPERTY),
        detail: type_names(&schemas),
        documentation: documentation(&schemas),
        tags: deprecated.then(|| vec![CompletionItemTag::DEPRECATED]),
        sort_text: Some(format!("{}{name}", if required { 0 } else { 1 })),
        filter_text: Some(filter_text(cx, replace, name)),
        ..edit_item(cx, replace, new_text)
    }
}

/// Clients filter against the text being replaced, which may start with a
/// quote.
fn filter_text(cx: &Context, replace: &Span, plain: &str) -> String {
    let quoted = cx.text[replace.clone()].starts_with('"');
    if quoted {
        Value::from(plain).to_string()
    } else {
        plain.to_string()
    }
}

fn edit_item(cx: &Context, replace: &Span, new_text: String) -> CompletionItem {
    let format = if cx.snippets {
        InsertTextFormat::SNIPPET
    } else {
        InsertTextFormat::PLAIN_TEXT
    };
    CompletionItem {
        insert_text_format: Some(format),
        text_edit: Some(CompletionTextEdit::Edit(TextEdit {
            range: cx.lines.range(cx.text, replace),
            new_text,
        })),
        ..Default::default()
    }
}

/// The schema followed by what its `$ref`s lead to.
fn with_references<'a>(set: &'a SchemaSet, schema: Schema<'a>) -> Vec<Schema<'a>> {
    let mut chain = vec![schema];
    while let Some(next) = chain.last().and_then(|s| {
        let reference = s.get("$ref")?.as_str()?;
        set.resolve(*s, reference)
    }) {
        if chain.iter().any(|s| s.address() == next.address()) {
            break;
        }
        chain.push(next);
    }
    chain
}

fn types<'a>(schemas: &[Schema<'a>]) -> Vec<&'a str> {
    let mut names = Vec::new();
    for schema in schemas {
        let found: Vec<&str> = match schema.get("type") {
            Some(Value::String(t)) => vec![t],
            Some(Value::Array(ts)) => ts.iter().filter_map(Value::as_str).collect(),
            _ => vec![],
        };
        for name in found {
            if !names.contains(&name) {
                names.push(name);
            }
        }
    }
    names
}

fn type_names(schemas: &[Schema]) -> Option<String> {
    let names = types(schemas);
    (!names.is_empty()).then(|| names.join(" | "))
}

/// A snippet for the value of a freshly inserted property.
fn value_snippet(schemas: &[Schema]) -> String {
    let only = schemas.iter().find_map(|s| {
        let single = s
            .get("enum")
            .and_then(Value::as_array)
            .filter(|e| e.len() == 1);
        s.get("const").or(single.map(|e| &e[0]))
    });
    if let Some(value) = only {
        return escape_snippet(&value.to_string());
    }
    if let Some(value) = schemas.iter().find_map(|s| s.get("default")) {
        return match value {
            Value::String(s) => {
                let quoted = Value::from(s.as_str()).to_string();
                format!(
                    "\"${{1:{}}}\"",
                    escape_snippet(&quoted[1..quoted.len() - 1])
                )
            }
            // Pre-filling a whole structure would be more to delete than help.
            Value::Array(_) => "[$1]".into(),
            Value::Object(_) => "{$1}".into(),
            _ => format!("${{1:{value}}}"),
        };
    }
    // With an enum, leave the quotes out so the values can be completed.
    let has_enum = schemas.iter().any(|s| s.get("enum").is_some());
    match types(schemas)[..] {
        ["string"] if !has_enum => "\"$1\"",
        ["object"] => "{$1}",
        ["array"] => "[$1]",
        _ => "$1",
    }
    .to_string()
}

fn complete_values(cx: &Context, schemas: &[Schema], replace: &Span) -> Vec<CompletionItem> {
    let mut items: Vec<CompletionItem> = Vec::new();
    let comma = if cx.parsed.needs_comma(replace.end) {
        ","
    } else {
        ""
    };
    let mut add = |value: &Value, detail: Option<&str>, docs: Option<Documentation>| {
        let label = value.to_string();
        if items.iter().any(|i| i.label == label) {
            return;
        }
        let inserted = if cx.snippets {
            escape_snippet(&label)
        } else {
            label.clone()
        };
        // A string matches both with and without its opening quote.
        let filter = match value {
            Value::String(s) => filter_text(cx, replace, s),
            _ => label.clone(),
        };
        items.push(CompletionItem {
            kind: Some(CompletionItemKind::VALUE),
            detail: detail.map(String::from),
            documentation: docs,
            sort_text: Some(format!("{:04}", items.len())),
            filter_text: Some(filter),
            label,
            ..edit_item(cx, replace, inserted + comma)
        });
    };
    for schema in schemas {
        let docs = || documentation(std::slice::from_ref(schema));
        if let Some(value) = schema.get("const") {
            add(value, None, docs());
        }
        let described = ["markdownEnumDescriptions", "enumDescriptions"]
            .iter()
            .find_map(|key| schema.get(key)?.as_array());
        let values = schema.get("enum").and_then(Value::as_array);
        for (i, value) in values.into_iter().flatten().enumerate() {
            let own = described.and_then(|d| d.get(i)?.as_str()).map(markdown);
            add(value, None, own.map(Documentation::MarkupContent));
        }
        if let Some(value) = schema.get("default") {
            add(value, Some("default"), docs());
        }
        for value in schema
            .get("examples")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            add(value, Some("example"), docs());
        }
    }
    // Values that follow from the type alone, unless the choice is narrower.
    let closed = |s: &Schema| s.get("enum").is_some() || s.get("const").is_some();
    for name in types(schemas) {
        let narrowed = schemas
            .iter()
            .any(|s| closed(s) && s.get("type").is_none_or(|t| t == name));
        if narrowed {
            continue;
        }
        match name {
            "boolean" => {
                add(&Value::Bool(true), None, None);
                add(&Value::Bool(false), None, None);
            }
            "null" => add(&Value::Null, None, None),
            "object" => add(&Value::Object(Default::default()), None, None),
            "array" => add(&Value::Array(vec![]), None, None),
            _ => {}
        }
    }
    items
}

fn markdown(text: &str) -> MarkupContent {
    MarkupContent {
        kind: MarkupKind::Markdown,
        value: text.to_string(),
    }
}

/// Titles and descriptions, without repetition.
fn describe(schemas: &[Schema]) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    for schema in schemas {
        let text = |key: &str| schema.get(key).and_then(Value::as_str);
        let title = text("title").map(|t| format!("**{t}**"));
        let description = text("markdownDescription").or(text("description"));
        for part in title.into_iter().chain(description.map(String::from)) {
            if !parts.contains(&part) {
                parts.push(part);
            }
        }
    }
    parts
}

fn documentation(schemas: &[Schema]) -> Option<Documentation> {
    let parts = describe(schemas);
    (!parts.is_empty()).then(|| Documentation::MarkupContent(markdown(&parts.join("\n\n"))))
}

pub fn hover(cx: &Context, offset: usize) -> Option<Hover> {
    if cx.parsed.in_comment(offset) {
        return None;
    }
    let root = cx.parsed.root.as_ref()?;
    let (path, span) = refs::node_at(root, offset)?;
    let target = refs::follow(root, &path)?;
    let schemas = schemas_for(cx.schemas, cx.regexes, root, target, None);
    let mut parts = describe(&schemas);
    if let Some(names) = type_names(&schemas) {
        parts.push(format!("Type: `{names}`"));
    }
    let mut values: Vec<String> = Vec::new();
    for schema in &schemas {
        let listed = schema
            .get("enum")
            .and_then(Value::as_array)
            .into_iter()
            .flatten();
        for value in schema.get("const").into_iter().chain(listed) {
            let code = format!("`{value}`");
            if !values.contains(&code) {
                values.push(code);
            }
        }
    }
    if !values.is_empty() {
        let more = if values.len() > 30 { ", …" } else { "" };
        values.truncate(30);
        parts.push(format!("Allowed: {}{more}", values.join(", ")));
    }
    if let Some(default) = schemas.iter().find_map(|s| s.get("default")) {
        parts.push(format!("Default: `{default}`"));
    }
    if parts.is_empty() {
        return None;
    }
    Some(Hover {
        contents: HoverContents::Markup(markdown(&parts.join("\n\n"))),
        range: Some(cx.lines.range(cx.text, &span)),
    })
}

pub fn symbols(cx: &Context) -> Vec<DocumentSymbol> {
    cx.parsed
        .root
        .as_ref()
        .map_or(vec![], |root| child_symbols(cx, root))
}

fn child_symbols(cx: &Context, node: &Node) -> Vec<DocumentSymbol> {
    let symbol = |name: String, full: Span, selection: &Span, value: &Node| {
        let (kind, detail) = match &value.kind {
            Kind::Missing => (SymbolKind::KEY, None),
            Kind::Null => (SymbolKind::NULL, None),
            Kind::Bool(b) => (SymbolKind::BOOLEAN, Some(b.to_string())),
            Kind::Number(n) => (SymbolKind::NUMBER, Some(n.to_string())),
            Kind::String(s) => (SymbolKind::STRING, Some(s.clone())),
            Kind::Array { .. } => (SymbolKind::ARRAY, None),
            Kind::Object { .. } => (SymbolKind::OBJECT, None),
        };
        #[allow(deprecated)] // The struct has no other constructor.
        DocumentSymbol {
            name,
            detail,
            kind,
            tags: None,
            deprecated: None,
            range: cx.lines.range(cx.text, &full),
            selection_range: cx.lines.range(cx.text, selection),
            children: Some(child_symbols(cx, value)).filter(|c| !c.is_empty()),
        }
    };
    match &node.kind {
        Kind::Object { props, .. } => props
            .iter()
            .map(|p| {
                // Clients reject empty names.
                let name = if p.key.trim().is_empty() {
                    "\"\""
                } else {
                    &p.key
                };
                let end = p.value.span.end.max(p.key_span.end);
                symbol(
                    name.to_string(),
                    p.key_span.start..end,
                    &p.key_span,
                    &p.value,
                )
            })
            .collect(),
        Kind::Array { items, .. } => items
            .iter()
            .enumerate()
            .map(|(i, item)| symbol(i.to_string(), item.span.clone(), &item.mark(), item))
            .collect(),
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::parse;
    use crate::schema::SchemaDoc;
    use serde_json::json;
    use std::sync::Arc;

    fn schema() -> SchemaSet {
        let schema = json!({
            "definitions": {
                "level": {"description": "How much to log", "enum": ["debug", "info"]}
            },
            "required": ["name"],
            "properties": {
                "level": {"$ref": "#/definitions/level"},
                "name": {"type": "string", "title": "Name"},
                "tags": {"type": "array", "items": {"enum": ["x", "y"]}},
                "on": {"type": "boolean"},
                "shape": {"oneOf": [
                    {"properties": {"kind": {"const": "circle"}, "radius": {"type": "number"}}},
                    {"properties": {"kind": {"const": "square"}, "side": {"type": "number"}}}
                ]}
            }
        });
        let doc = SchemaDoc::new("test:///s.json", schema, 7);
        SchemaSet::new("test:///s.json", vec![Arc::new(doc)])
    }

    /// Runs `f` with `|` in the text marking the cursor.
    fn at_cursor<T>(text: &str, f: impl Fn(&Context, usize) -> T) -> T {
        let offset = text.find('|').unwrap();
        let text = text.replacen('|', "", 1);
        let cx = Context {
            text: &text,
            lines: &LineIndex::new(&text),
            parsed: &parse(&text),
            schemas: &schema(),
            regexes: &RegexCache::default(),
            snippets: true,
        };
        f(&cx, offset)
    }

    fn labels(text: &str) -> Vec<String> {
        let mut items = at_cursor(text, completion);
        items.sort_by(|a, b| a.sort_text.cmp(&b.sort_text));
        items.into_iter().map(|i| i.label).collect()
    }

    /// The document after accepting the completion with this label.
    fn accept(text: &str, label: &str) -> String {
        at_cursor(text, |cx, offset| {
            let items = completion(cx, offset);
            let item = items.into_iter().find(|i| i.label == label).unwrap();
            let Some(CompletionTextEdit::Edit(edit)) = item.text_edit else {
                panic!()
            };
            let start = cx.lines.offset(cx.text, edit.range.start);
            let end = cx.lines.offset(cx.text, edit.range.end);
            format!("{}{}{}", &cx.text[..start], edit.new_text, &cx.text[end..])
        })
    }

    #[test]
    fn completes_keys() {
        let all = ["name", "$schema", "level", "on", "shape", "tags"];
        assert_eq!(labels("{|}"), all);
        assert_eq!(labels("{\"|\"}"), all);
        assert_eq!(labels("{ // why\n  na|"), all);
        assert_eq!(
            labels("{\"name\": \"\", |}"),
            ["$schema", "level", "on", "shape", "tags"]
        );
        assert!(labels("{ /* | */ }").is_empty());
        assert!(labels("{\"name\" |: 1}").is_empty());
    }

    #[test]
    fn completes_values() {
        assert_eq!(labels("{\"level\": |}"), ["\"debug\"", "\"info\""]);
        assert_eq!(labels("{\"level\": \"|\"}"), ["\"debug\"", "\"info\""]);
        assert_eq!(
            labels("{\"level\": |\n\"on\": true}"),
            ["\"debug\"", "\"info\""]
        );
        assert_eq!(labels("{\"on\": |}"), ["true", "false"]);
        assert_eq!(labels("{\"tags\": [|]}"), ["\"x\"", "\"y\""]);
        assert_eq!(labels("{\"tags\": [\"x\", |"), ["\"x\"", "\"y\""]);
    }

    #[test]
    fn narrows_alternatives_to_what_is_written() {
        assert_eq!(labels("{\"shape\": {\"kind\": \"square\", |}}"), ["side"]);
        assert_eq!(labels("{\"shape\": {|}}"), ["kind", "radius", "side"]);
        let kinds = ["\"circle\"", "\"square\""];
        assert_eq!(labels("{\"shape\": {\"kind\": \"squ|\"}}"), kinds);
    }

    #[test]
    fn inserts_valid_text() {
        assert_eq!(accept("{\"na|\"}", "name"), "{\"name\": \"$1\"}");
        assert_eq!(
            accept("{|\n\"on\": true}", "tags"),
            "{\"tags\": [$1],\n\"on\": true}"
        );
        assert_eq!(accept("{\"o|\": true}", "on"), "{\"on\": true}");
        assert_eq!(
            accept("{\"level\": \"d|\"}", "\"info\""),
            "{\"level\": \"info\"}"
        );
        assert_eq!(accept("{|}", "$schema"), "{\"\\$schema\": $1}");
    }

    #[test]
    fn hovers() {
        let text = |t: &str| {
            at_cursor(t, hover).map(|h| match h.contents {
                HoverContents::Markup(m) => m.value,
                _ => panic!(),
            })
        };
        let level = "How much to log\n\nAllowed: `\"debug\"`, `\"info\"`";
        assert_eq!(text("{\"le|vel\": \"info\"}").unwrap(), level);
        assert_eq!(text("{\"level\": \"in|fo\"}").unwrap(), level);
        assert_eq!(
            text("{\"na|me\": \"\"}").unwrap(),
            "**Name**\n\nType: `string`"
        );
        assert_eq!(text("{\"unk|nown\": 1}"), None);
    }
}
