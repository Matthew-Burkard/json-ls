//! Comment-preserving formatter.

use crate::parser::{Parsed, TokenKind};

/// Formats a document, or returns `None` if it has syntax errors.
pub fn format(text: &str, parsed: &Parsed, indent: &str) -> Option<String> {
    use TokenKind::{BlockComment, Colon, Comma, LBrace, LBracket, LineComment, RBrace, RBracket};
    if parsed.fatal().is_some() {
        return None;
    }
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut out = String::with_capacity(text.len());
    let mut depth = 0usize;
    let mut prev: Option<(TokenKind, usize)> = None;

    for token in &parsed.tokens {
        let closes = matches!(token.kind, RBrace | RBracket);
        if closes {
            depth = depth.saturating_sub(1);
        }
        if let Some((prev_kind, prev_end)) = prev {
            let source_lines = text[prev_end..token.span.start].matches('\n').count();
            let opened = matches!(prev_kind, LBrace | LBracket);
            let newline = match token.kind {
                _ if prev_kind == LineComment => true,
                LineComment | BlockComment => source_lines > 0,
                RBrace | RBracket => !opened,
                Comma | Colon => false,
                _ if prev_kind == BlockComment => source_lines > 0,
                _ => opened || prev_kind == Comma,
            };
            if newline {
                // Keep at most one blank line, and none just inside brackets.
                if source_lines > 1 && !opened && !closes {
                    out.push_str(eol);
                }
                out.push_str(eol);
                out.push_str(&indent.repeat(depth));
            } else if !(matches!(token.kind, Comma | Colon) || (opened && closes)) {
                out.push(' ');
            }
        }
        out.push_str(&text[token.span.clone()]);
        if matches!(token.kind, LBrace | LBracket) {
            depth += 1;
        }
        prev = Some((token.kind, token.span.end));
    }
    out.push_str(eol);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::parse;

    #[test]
    fn keeps_comments() {
        let text = "// top\n{\"a\":[1,2 // two\n], /* b */ \"b\":{},\n\n\n  // c\n\"c\" : [ ]}";
        let expected = "// top\n{\n  \"a\": [\n    1,\n    2 // two\n  ], /* b */ \"b\": {},\n\n  // c\n  \"c\": []\n}\n";
        let once = format(text, &parse(text), "  ").unwrap();
        assert_eq!(once, expected);
        assert_eq!(format(&once, &parse(&once), "  ").unwrap(), once);
    }

    #[test]
    fn refuses_broken_documents() {
        assert!(format("{\"a\" 1}", &parse("{\"a\" 1}"), "  ").is_none());
    }
}
