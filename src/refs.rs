//! Navigation between `$ref`s and what they point to.
//!
//! This works on any document, not just schemas: OpenAPI and the like use
//! `$ref` in the same way.

use crate::parser::{Kind, Node, Span};
use crate::schema::{join, split_fragment};

/// Child indices leading from the root to a node.
pub type Path = Vec<usize>;

/// The innermost property or item at `offset`, and the part of it that was
/// hit: its key, its scalar value or its opening bracket.
pub fn node_at(root: &Node, offset: usize) -> Option<(Path, Span)> {
    let mut path = Path::new();
    let mut node = root;
    loop {
        let next = match &node.kind {
            Kind::Object { props, .. } => {
                if let Some(i) = props.iter().position(|p| p.key_span.contains(&offset)) {
                    path.push(i);
                    return Some((path, props[i].key_span.clone()));
                }
                props.iter().position(|p| p.value.span.contains(&offset))
            }
            Kind::Array { items, .. } => items.iter().position(|i| i.span.contains(&offset)),
            _ => None,
        };
        let Some(i) = next else {
            let mark = node.mark();
            return mark.contains(&offset).then_some((path, mark));
        };
        path.push(i);
        node = node.child(i)?;
    }
}

pub fn follow<'a>(root: &'a Node, path: &[usize]) -> Option<&'a Node> {
    path.iter().try_fold(root, |node, &i| node.child(i))
}

/// Where to send the cursor for a node: its key if it has one.
pub fn landing(root: &Node, path: &[usize]) -> Option<Span> {
    if let Some((&last, parent)) = path.split_last()
        && let Some(prop) = follow(root, parent)?.props().get(last)
    {
        return Some(prop.key_span.clone());
    }
    Some(follow(root, path)?.mark())
}

/// The reference at `path`, if that is a `$ref` property.
pub fn reference_at<'a>(root: &'a Node, path: &[usize]) -> Option<&'a str> {
    let (&last, parent) = path.split_last()?;
    let prop = follow(root, parent)?.props().get(last)?;
    match &prop.value.kind {
        Kind::String(reference) if prop.key == "$ref" => Some(reference),
        _ => None,
    }
}

/// Splits a reference made in the document `base` into the URI of the document
/// it points into and the decoded fragment.
pub fn target(base: &str, reference: &str) -> Option<(String, String)> {
    let absolute = join(base, reference)?;
    let (uri, fragment) = split_fragment(&absolute);
    Some((uri.to_string(), fragment))
}

/// Finds what a fragment, either a JSON pointer or an anchor, identifies.
pub fn resolve(root: &Node, fragment: &str) -> Option<Path> {
    if !fragment.is_empty() && !fragment.starts_with('/') {
        let mut path = Path::new();
        return find_anchor(root, fragment, &mut path).then_some(path);
    }
    let mut path = Path::new();
    let mut node = root;
    for token in fragment.split('/').skip(1) {
        let token = token.replace("~1", "/").replace("~0", "~");
        let index = match &node.kind {
            Kind::Object { props, .. } => props.iter().position(|p| p.key == token)?,
            _ => token.parse().ok()?,
        };
        node = node.child(index)?;
        path.push(index);
    }
    Some(path)
}

fn find_anchor(node: &Node, name: &str, path: &mut Path) -> bool {
    let declares = node.props().iter().any(|p| match &p.value.kind {
        Kind::String(s) => match p.key.as_str() {
            "$anchor" | "$dynamicAnchor" => s == name,
            // Up to draft 7.
            "$id" | "id" => s.strip_prefix('#') == Some(name),
            _ => false,
        },
        _ => false,
    });
    if declares {
        return true;
    }
    let mut index = 0;
    while let Some(child) = node.child(index) {
        path.push(index);
        if find_anchor(child, name, path) {
            return true;
        }
        path.pop();
        index += 1;
    }
    false
}

/// Every `$ref` below `node`, with the span of its value.
pub fn references<'a>(node: &'a Node, found: &mut Vec<(&'a str, Span)>) {
    for prop in node.props() {
        if let (Kind::String(reference), "$ref") = (&prop.value.kind, prop.key.as_str()) {
            found.push((reference, prop.value.span.clone()));
        }
    }
    let mut index = 0;
    while let Some(child) = node.child(index) {
        references(child, found);
        index += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::parse;

    #[test]
    fn resolves_pointers_and_anchors() {
        let text = r#"{"paths": {"/a b": [1, {"$anchor": "here"}]}, "x~y": 2}"#;
        let root = parse(text).root.unwrap();
        let at = |reference: &str| {
            let (_, fragment) = target("file:///a.json", reference).unwrap();
            let path = resolve(&root, &fragment)?;
            Some(&text[landing(&root, &path)?])
        };
        assert_eq!(at("#"), Some("{"));
        assert_eq!(at("#/paths"), Some("\"paths\""));
        assert_eq!(at("#/paths/~1a%20b"), Some("\"/a b\""));
        assert_eq!(at("#/paths/~1a%20b/0"), Some("1"));
        assert_eq!(at("#/x~0y"), Some("\"x~y\""));
        assert_eq!(at("#here"), Some("{"));
        assert_eq!(at("#/nope"), None);
        assert_eq!(at("#nope"), None);
    }
}
