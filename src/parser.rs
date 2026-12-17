//! Error-tolerant parser for JSON with comments.
//!
//! The parser always produces a tree, however broken the input, so that
//! completion and hover keep working while the user is typing.

use serde_json::{Number, Value};
use std::ops::Range;

pub type Span = Range<usize>;

/// Deeper documents are rejected, which keeps every recursive walk bounded.
const MAX_DEPTH: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    LBrace,
    RBrace,
    LBracket,
    RBracket,
    Comma,
    Colon,
    String,
    Number,
    Word,
    LineComment,
    BlockComment,
    Unknown,
}

#[derive(Debug, Clone)]
pub struct Token {
    pub kind: TokenKind,
    pub span: Span,
}

impl Token {
    pub fn is_comment(&self) -> bool {
        matches!(self.kind, TokenKind::LineComment | TokenKind::BlockComment)
    }

    fn starts_value(&self) -> bool {
        use TokenKind::*;
        matches!(self.kind, LBrace | LBracket | String | Number | Word)
    }
}

#[derive(Debug, Clone)]
pub struct Node {
    pub span: Span,
    pub kind: Kind,
}

#[derive(Debug, Clone)]
pub enum Kind {
    /// A position where a value is required but absent or unreadable.
    Missing,
    Null,
    Bool(bool),
    Number(Number),
    String(String),
    Array {
        items: Vec<Node>,
        closed: bool,
    },
    Object {
        props: Vec<Prop>,
        closed: bool,
    },
}

#[derive(Debug, Clone)]
pub struct Prop {
    pub key: String,
    pub key_span: Span,
    /// Offset just past the `:`, if there is one.
    pub after_colon: Option<usize>,
    pub value: Node,
}

impl Node {
    pub fn to_value(&self) -> Value {
        match &self.kind {
            Kind::Missing | Kind::Null => Value::Null,
            Kind::Bool(b) => Value::Bool(*b),
            Kind::Number(n) => Value::Number(n.clone()),
            Kind::String(s) => Value::String(s.clone()),
            Kind::Array { items, .. } => Value::Array(items.iter().map(Node::to_value).collect()),
            Kind::Object { props, .. } => Value::Object(
                props
                    .iter()
                    .filter(|p| !matches!(p.value.kind, Kind::Missing))
                    .map(|p| (p.key.clone(), p.value.to_value()))
                    .collect(),
            ),
        }
    }

    pub fn is_container(&self) -> bool {
        matches!(self.kind, Kind::Array { .. } | Kind::Object { .. })
    }

    /// Where to underline a problem with this node. Containers are marked on
    /// their opening bracket rather than across all of their lines.
    pub fn mark(&self) -> Span {
        if self.is_container() {
            self.span.start..self.span.start + 1
        } else {
            self.span.clone()
        }
    }

    /// Whether `offset` is strictly between the brackets of this container.
    pub fn encloses(&self, offset: usize) -> bool {
        let closed = match self.kind {
            Kind::Array { closed, .. } | Kind::Object { closed, .. } => closed,
            _ => return false,
        };
        self.span.start < offset && (offset < self.span.end || (!closed && offset == self.span.end))
    }

    pub fn child(&self, index: usize) -> Option<&Node> {
        match &self.kind {
            Kind::Array { items, .. } => items.get(index),
            Kind::Object { props, .. } => props.get(index).map(|p| &p.value),
            _ => None,
        }
    }

    pub fn props(&self) -> &[Prop] {
        match &self.kind {
            Kind::Object { props, .. } => props,
            _ => &[],
        }
    }
}

#[derive(Debug, Clone)]
pub struct SyntaxError {
    pub span: Span,
    pub message: String,
    /// Trailing commas are tolerated in `jsonc` documents.
    pub trailing_comma: bool,
}

#[derive(Debug)]
pub struct Parsed {
    pub root: Option<Node>,
    /// Every token of the source, comments included.
    pub tokens: Vec<Token>,
    pub errors: Vec<SyntaxError>,
}

impl Parsed {
    /// The first error that is more serious than a trailing comma.
    pub fn fatal(&self) -> Option<&SyntaxError> {
        self.errors.iter().find(|e| !e.trailing_comma)
    }

    pub fn in_comment(&self, offset: usize) -> bool {
        self.tokens.iter().any(|t| {
            t.span.start < offset
                && match t.kind {
                    TokenKind::LineComment => offset <= t.span.end,
                    TokenKind::BlockComment => offset < t.span.end,
                    _ => false,
                }
        })
    }

    /// The last non-comment token ending at or before `offset`.
    pub fn token_before(&self, offset: usize) -> Option<&Token> {
        let end = self.tokens.partition_point(|t| t.span.end <= offset);
        self.tokens[..end].iter().rev().find(|t| !t.is_comment())
    }

    /// Whether inserting something that ends at `offset` needs a `,` after it.
    pub fn needs_comma(&self, offset: usize) -> bool {
        let start = self.tokens.partition_point(|t| t.span.start < offset);
        let next = self.tokens[start..].iter().find(|t| !t.is_comment());
        next.is_some_and(Token::starts_value)
    }
}

pub fn parse(text: &str) -> Parsed {
    let mut errors = Vec::new();
    let tokens = lex(text, &mut errors);
    let mut parser = Parser {
        text,
        tokens: tokens.iter().filter(|t| !t.is_comment()).collect(),
        pos: 0,
        depth: 0,
        errors,
    };
    let root = parser.document();
    let mut errors = parser.errors;
    errors.sort_by_key(|e| e.span.start);
    Parsed {
        root,
        tokens,
        errors,
    }
}

fn error(errors: &mut Vec<SyntaxError>, span: Span, message: impl Into<String>) {
    errors.push(SyntaxError {
        span,
        message: message.into(),
        trailing_comma: false,
    });
}

fn lex(text: &str, errors: &mut Vec<SyntaxError>) -> Vec<Token> {
    let bytes = text.as_bytes();
    let mut tokens = Vec::new();
    let mut pos = if text.starts_with('\u{feff}') { 3 } else { 0 };
    let run = |from: usize, accept: fn(char) -> bool| {
        text[from..]
            .find(|c| !accept(c))
            .map_or(text.len(), |n| from + n)
    };

    while pos < bytes.len() {
        let start = pos;
        let kind = match bytes[pos] {
            b' ' | b'\t' | b'\n' | b'\r' => {
                pos += 1;
                continue;
            }
            b'{' => TokenKind::LBrace,
            b'}' => TokenKind::RBrace,
            b'[' => TokenKind::LBracket,
            b']' => TokenKind::RBracket,
            b',' => TokenKind::Comma,
            b':' => TokenKind::Colon,
            b'/' if bytes.get(pos + 1) == Some(&b'/') => {
                pos = run(pos, |c| c != '\n' && c != '\r');
                TokenKind::LineComment
            }
            b'/' if bytes.get(pos + 1) == Some(&b'*') => {
                match text[pos + 2..].find("*/") {
                    Some(n) => pos += n + 4,
                    None => {
                        pos = text.len();
                        error(errors, start..start + 2, "Unterminated comment");
                    }
                }
                TokenKind::BlockComment
            }
            quote @ (b'"' | b'\'') => {
                pos += 1;
                let closed = loop {
                    match bytes.get(pos) {
                        None | Some(b'\n' | b'\r') => break false,
                        Some(&c) if c == quote => {
                            pos += 1;
                            break true;
                        }
                        // Skip the escaped character, unless it is a newline.
                        Some(b'\\')
                            if !matches!(bytes.get(pos + 1), None | Some(b'\n' | b'\r')) =>
                        {
                            pos += 2;
                        }
                        Some(_) => pos += 1,
                    }
                };
                // `pos` may have landed inside a multi-byte character.
                while !text.is_char_boundary(pos) {
                    pos += 1;
                }
                if !closed {
                    error(errors, start..pos, "Unterminated string");
                } else if quote == b'\'' {
                    error(errors, start..pos, "Strings must use double quotes");
                }
                TokenKind::String
            }
            b'0'..=b'9' | b'-' | b'+' | b'.' => {
                pos = run(pos, |c| c.is_ascii_alphanumeric() || "+-.".contains(c));
                TokenKind::Number
            }
            _ => {
                pos = run(pos, |c| c.is_alphanumeric() || "_$-.".contains(c));
                if pos > start {
                    TokenKind::Word
                } else {
                    pos += text[pos..].chars().next().map_or(1, char::len_utf8);
                    TokenKind::Unknown
                }
            }
        };
        if pos == start {
            pos += 1;
        }
        tokens.push(Token {
            kind,
            span: start..pos,
        });
    }
    tokens
}

struct Parser<'a> {
    text: &'a str,
    tokens: Vec<&'a Token>,
    pos: usize,
    depth: usize,
    errors: Vec<SyntaxError>,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<TokenKind> {
        self.tokens.get(self.pos).map(|t| t.kind)
    }

    fn span(&self) -> Span {
        match self.tokens.get(self.pos) {
            Some(t) => t.span.clone(),
            None => self.text.len()..self.text.len(),
        }
    }

    /// End of the most recently consumed token.
    fn prev_end(&self) -> usize {
        match self.pos.checked_sub(1) {
            Some(i) => self.tokens[i].span.end,
            None => 0,
        }
    }

    fn error(&mut self, span: Span, message: impl Into<String>) {
        error(&mut self.errors, span, message);
    }

    /// Reports something absent right after the previous token.
    fn expected(&mut self, what: &str) {
        let end = self.prev_end();
        let start = self.text[..end]
            .char_indices()
            .next_back()
            .map_or(0, |c| c.0);
        self.error(start..end, format!("Expected {what}"));
    }

    fn document(&mut self) -> Option<Node> {
        if self.tokens.is_empty() {
            self.error(0..self.text.len(), "Expected a JSON value");
            return None;
        }
        while self.peek().is_some() && !self.tokens[self.pos].starts_value() {
            let span = self.span();
            self.error(span, "Expected a JSON value");
            self.pos += 1;
        }
        self.peek()?;
        let root = self.value();
        if self.peek().is_some() {
            let span = self.span();
            self.error(span, "Expected end of file");
        }
        Some(root)
    }

    /// Parses a value. The current token must start one.
    fn value(&mut self) -> Node {
        let span = self.span();
        let raw = &self.text[span.clone()];
        let kind = match self.peek() {
            Some(open @ (TokenKind::LBrace | TokenKind::LBracket)) => {
                if self.depth == MAX_DEPTH {
                    self.error(span.clone(), "Document is nested too deeply");
                    self.pos = self.tokens.len();
                    Kind::Missing
                } else {
                    self.pos += 1;
                    self.depth += 1;
                    let node = if open == TokenKind::LBrace {
                        self.object(span.start)
                    } else {
                        self.array(span.start)
                    };
                    self.depth -= 1;
                    return node;
                }
            }
            Some(TokenKind::String) => Kind::String(self.string()),
            Some(TokenKind::Number) => {
                self.pos += 1;
                match parse_number(raw) {
                    Some(n) => Kind::Number(n),
                    None => {
                        self.error(span.clone(), "Invalid number");
                        Kind::Missing
                    }
                }
            }
            _ => {
                self.pos += 1;
                match raw {
                    "true" => Kind::Bool(true),
                    "false" => Kind::Bool(false),
                    "null" => Kind::Null,
                    _ => {
                        self.error(span.clone(), "Expected a JSON value");
                        Kind::Missing
                    }
                }
            }
        };
        Node { span, kind }
    }

    /// Consumes the current string token and decodes it.
    fn string(&mut self) -> String {
        let span = self.span();
        self.pos += 1;
        let raw = &self.text[span.clone()];
        let quote = &raw[..1];
        let body = raw[1..].strip_suffix(quote).unwrap_or(&raw[1..]);
        let base = span.start + 1;

        let mut out = String::with_capacity(body.len());
        let mut chars = body.char_indices();
        while let Some((at, c)) = chars.next() {
            if c < ' ' {
                self.error(
                    base + at..base + at + 1,
                    "Control characters must be escaped in strings",
                );
            }
            if c != '\\' {
                out.push(c);
                continue;
            }
            let Some((esc_at, esc)) = chars.next() else {
                break;
            };
            let simple = match esc {
                '"' | '\\' | '/' => Some(esc),
                'b' => Some('\u{8}'),
                'f' => Some('\u{c}'),
                'n' => Some('\n'),
                'r' => Some('\r'),
                't' => Some('\t'),
                _ => None,
            };
            if let Some(c) = simple {
                out.push(c);
                continue;
            }
            let hex = |from: usize| {
                let digits = body.get(from..from + 4)?;
                let valid = digits.bytes().all(|b| b.is_ascii_hexdigit());
                valid
                    .then(|| u32::from_str_radix(digits, 16).ok())
                    .flatten()
            };
            let Some(mut code) = (esc == 'u').then(|| hex(esc_at + 1)).flatten() else {
                let end = esc_at + esc.len_utf8();
                self.error(base + at..base + end, "Invalid escape sequence");
                continue;
            };
            let mut next = esc_at + 5;
            if (0xd800..0xdc00).contains(&code)
                && body[next..].starts_with("\\u")
                && let Some(low) = hex(next + 2).filter(|l| (0xdc00..0xe000).contains(l))
            {
                code = 0x10000 + ((code - 0xd800) << 10) + (low - 0xdc00);
                next += 6;
            }
            out.push(char::from_u32(code).unwrap_or('\u{fffd}'));
            while chars.offset() < next {
                chars.next();
            }
        }
        out
    }

    fn array(&mut self, start: usize) -> Node {
        let mut items = Vec::new();
        let closed = self.members(TokenKind::RBracket, |p| {
            if p.tokens[p.pos].starts_value() {
                let item = p.value();
                items.push(item);
                true
            } else {
                false
            }
        });
        let end = if closed {
            self.prev_end()
        } else {
            self.text.len()
        };
        Node {
            span: start..end,
            kind: Kind::Array { items, closed },
        }
    }

    fn object(&mut self, start: usize) -> Node {
        let mut props: Vec<Prop> = Vec::new();
        let closed = self.members(TokenKind::RBrace, |p| {
            let key_span = p.span();
            let key = match p.peek() {
                Some(TokenKind::String) => p.string(),
                Some(TokenKind::Word | TokenKind::Number) => {
                    p.pos += 1;
                    p.error(key_span.clone(), "Property names must be in double quotes");
                    p.text[key_span.clone()].to_string()
                }
                _ => return false,
            };
            if props.iter().any(|other| other.key == key) {
                p.error(key_span.clone(), format!("Duplicate property \"{key}\""));
            }
            props.push(p.prop_rest(key, key_span));
            true
        });
        let end = if closed {
            self.prev_end()
        } else {
            self.text.len()
        };
        Node {
            span: start..end,
            kind: Kind::Object { props, closed },
        }
    }

    fn prop_rest(&mut self, key: String, key_span: Span) -> Prop {
        let mut after_colon = None;
        let mut value = None;
        if self.peek() == Some(TokenKind::Colon) {
            self.pos += 1;
            let colon = self.prev_end();
            after_colon = Some(colon);
            if self.peek().is_some() && self.tokens[self.pos].starts_value() {
                // `"a": <newline> "b": 1` is a property without a value
                // followed by another property.
                let next_is_key = self.peek() == Some(TokenKind::String)
                    && self.tokens.get(self.pos + 1).map(|t| t.kind) == Some(TokenKind::Colon)
                    && self.text[colon..self.span().start].contains('\n');
                if !next_is_key {
                    value = Some(self.value());
                }
            }
            if value.is_none() {
                self.expected("a value");
            }
        } else {
            self.expected("':'");
        }
        let end = self.prev_end();
        Prop {
            key,
            key_span,
            after_colon,
            value: value.unwrap_or(Node {
                span: end..end,
                kind: Kind::Missing,
            }),
        }
    }

    /// Parses comma-separated members up to `close`. `member` consumes one
    /// member, or returns false without consuming anything. Returns whether
    /// the closing bracket was found.
    fn members(&mut self, close: TokenKind, mut member: impl FnMut(&mut Self) -> bool) -> bool {
        let mut comma: Option<Span> = None;
        let mut first = true;
        loop {
            let Some(kind) = self.peek() else {
                let what = if close == TokenKind::RBrace {
                    "'}'"
                } else {
                    "']'"
                };
                self.expected(what);
                return false;
            };
            let span = self.span();
            if kind == close {
                if let Some(span) = comma {
                    self.errors.push(SyntaxError {
                        span,
                        message: "Trailing comma".into(),
                        trailing_comma: true,
                    });
                }
                self.pos += 1;
                return true;
            }
            if kind == TokenKind::Comma {
                if first || comma.is_some() {
                    self.error(span.clone(), "Unexpected comma");
                }
                comma = Some(span);
                first = false;
                self.pos += 1;
                continue;
            }
            let before = self.prev_end();
            if member(self) {
                // A missing value was already reported in the same spot.
                let reported = self.errors.iter().any(|e| e.span.end == before);
                if !first && comma.is_none() && !reported {
                    self.error(before - 1..before, "Expected ','");
                }
                comma = None;
                first = false;
                continue;
            }
            let mismatched = matches!(kind, TokenKind::RBrace | TokenKind::RBracket);
            if mismatched && self.depth > 1 {
                // Most likely our own bracket is missing and this one closes
                // the parent.
                let what = if close == TokenKind::RBrace {
                    "'}'"
                } else {
                    "']'"
                };
                self.expected(what);
                return true;
            }
            let what = if close == TokenKind::RBrace {
                "Expected a property name"
            } else {
                "Expected a JSON value"
            };
            self.error(span, what);
            self.pos += 1;
        }
    }
}

fn parse_number(raw: &str) -> Option<Number> {
    if let Ok(n) = serde_json::from_str::<Number>(raw) {
        return Some(n);
    }
    // Grammatical, but too large for a double.
    let body = raw.strip_prefix('-').unwrap_or(raw);
    let digits = body
        .bytes()
        .all(|b| b.is_ascii_digit() || b"+-.eE".contains(&b));
    let huge = digits && raw.parse::<f64>().is_ok_and(f64::is_infinite);
    let max = if raw.starts_with('-') {
        f64::MIN
    } else {
        f64::MAX
    };
    huge.then(|| Number::from_f64(max)).flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn messages(text: &str) -> Vec<String> {
        parse(text).errors.into_iter().map(|e| e.message).collect()
    }

    #[test]
    fn comments_are_allowed_everywhere() {
        let text = "// top\n{ /* a */ \"a\" /* b */ : /* c */ [1, // one\n 2 /* d */], // e\n \"b\": 2 }\n/* end */";
        let parsed = parse(text);
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        let expected = serde_json::json!({"a": [1, 2], "b": 2});
        assert_eq!(parsed.root.unwrap().to_value(), expected);
    }

    #[test]
    fn comment_markers_inside_strings_are_text() {
        let parsed = parse(r#"{"url": "http://x/*y*/"}"#);
        assert!(parsed.errors.is_empty());
        assert_eq!(parsed.root.unwrap().to_value()["url"], "http://x/*y*/");
    }

    #[test]
    fn decodes_escapes() {
        let parsed = parse(r#""a\n\u0041\ud83d\ude00\/é""#);
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        assert_eq!(parsed.root.unwrap().to_value(), "a\nA😀/é");
        assert_eq!(messages(r#""\x""#), ["Invalid escape sequence"]);
        assert_eq!(messages(r#""\u12é""#), ["Invalid escape sequence"]);
    }

    #[test]
    fn recovers_from_errors() {
        let parsed = parse("{\"a\": \n \"b\": 1 \"c\": [1, 2 }");
        let value = parsed.root.unwrap().to_value();
        assert_eq!(value, serde_json::json!({"b": 1, "c": [1, 2]}));
        let messages: Vec<_> = parsed.errors.iter().map(|e| e.message.as_str()).collect();
        assert_eq!(
            messages,
            ["Expected a value", "Expected ','", "Expected ']'"]
        );
    }

    #[test]
    fn reports_syntax_errors() {
        assert_eq!(messages("[1,]"), ["Trailing comma"]);
        assert_eq!(messages("[,1]"), ["Unexpected comma"]);
        assert_eq!(messages("[01]"), ["Invalid number"]);
        assert_eq!(
            messages("{a: 1}"),
            ["Property names must be in double quotes"]
        );
        assert_eq!(messages("{'a': 1}"), ["Strings must use double quotes"]);
        assert_eq!(
            messages("{\"a\": 1, \"a\": 2}"),
            ["Duplicate property \"a\""]
        );
        assert_eq!(messages("1 2"), ["Expected end of file"]);
        assert_eq!(messages("[1] /* x"), ["Unterminated comment"]);
        assert_eq!(messages(""), ["Expected a JSON value"]);
    }

    #[test]
    fn survives_garbage() {
        let deep = "[".repeat(100_000);
        assert!(parse(&deep).fatal().is_some());
        let pieces = [
            "{", "}", "[", "]", ",", ":", "\"", "'", "\\", "é", "/*", "//", "\n", "1", "a", "#",
        ];
        // A cheap deterministic fuzz: parse must neither panic nor hang.
        let mut seed = 1u64;
        for _ in 0..20_000 {
            let mut text = String::new();
            for _ in 0..12 {
                seed = seed
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                text.push_str(pieces[(seed >> 33) as usize % pieces.len()]);
            }
            parse(&text);
        }
    }
}
