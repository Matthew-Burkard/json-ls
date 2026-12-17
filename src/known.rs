//! Schemas for well-known file names, for documents without `$schema`.

use crate::parser::{Kind, Node};

/// The schema URL for a document, going by its file name and, where formats
/// have several versions, by the version it declares.
pub fn schema_for(uri: &str, root: &Node) -> Option<&'static str> {
    let text = |key: &str| {
        let prop = root.props().iter().find(|p| p.key == key)?;
        match &prop.value.kind {
            Kind::String(s) => Some(s.as_str()),
            _ => None,
        }
    };
    match uri.rsplit('/').next()? {
        "openrpc.json" => Some("https://meta.open-rpc.org/"),
        "openapi.json" => {
            if text("swagger").is_some() {
                return Some("https://spec.openapis.org/oas/2.0/schema/2017-08-27");
            }
            // From 3.1 on, the plain schema leaves embedded JSON Schemas
            // unchecked. `schema-base` checks them, but only accepts the
            // default dialect.
            let custom_dialect = text("jsonSchemaDialect").is_some();
            let version = text("openapi").unwrap_or("");
            let is = |minor: &str| version == minor || version.starts_with(&format!("{minor}."));
            Some(if is("3.0") {
                "https://spec.openapis.org/oas/3.0/schema/2024-10-18"
            } else if is("3.1") && custom_dialect {
                "https://spec.openapis.org/oas/3.1/schema/2026-11-05"
            } else if is("3.1") {
                "https://spec.openapis.org/oas/3.1/schema-base/2026-11-05"
            } else if custom_dialect {
                "https://spec.openapis.org/oas/3.2/schema/2026-11-12"
            } else {
                "https://spec.openapis.org/oas/3.2/schema-base/2026-11-12"
            })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::parse;

    #[test]
    fn picks_by_name_and_version() {
        let pick = |name: &str, text: &str| {
            let root = parse(text).root.unwrap();
            schema_for(&format!("file:///a/{name}"), &root).map(String::from)
        };
        let has = |text: &str, part: &str| pick("openapi.json", text).unwrap().contains(part);
        assert!(pick("openrpc.json", "{}").unwrap().contains("open-rpc"));
        assert!(has(r#"{"swagger": "2.0"}"#, "/2.0/"));
        assert!(has(r#"{"openapi": "3.0.4"}"#, "/3.0/"));
        assert!(has(r#"{"openapi": "3.1.0"}"#, "/3.1/schema-base/"));
        assert!(has(
            r#"{"openapi": "3.1.0", "jsonSchemaDialect": "x"}"#,
            "/3.1/schema/"
        ));
        assert!(has("{}", "/3.2/"));
        assert_eq!(pick("my-openapi.json", "{}"), None);
    }
}
