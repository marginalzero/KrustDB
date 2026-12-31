//! Zero-dependency SQL lexer with exact byte spans, nested block comments,
//! UTF-8 BOM handling, and embedded NUL rejection.

use super::error::{Span, SqlError, SqlErrorCode, SqlErrorPhase};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TokenKind {
    /// Unquoted identifier, ASCII-folded to lowercase.
    Ident(String),
    /// Double-quoted identifier, spelling preserved verbatim.
    QuotedIdent(String),
    /// Unsigned integer digits (leading sign is handled by the parser).
    Integer(String),
    /// Decimal literal containing `.` (no exponent).
    Decimal(String),
    /// Approximate numeric literal containing exponent (`e`/`E`).
    Float(String),
    /// Single-quoted UTF-8 string literal.
    StringLit(String),
    /// Hexadecimal binary literal `X'...'`.
    HexLit(Vec<u8>),
    /// Positional parameter `$1`, `$2`, ...
    Param(u32),
    Comma,
    Semicolon,
    Dot,
    LParen,
    RParen,
    LBracket,
    RBracket,
    Star,
    Plus,
    Minus,
    Slash,
    Percent,
    Eq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    Concat,
    DoubleColon,
    Eof,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Token {
    pub kind: TokenKind,
    pub span: Span,
}

impl Token {
    pub fn is_keyword(&self, kw: &str) -> bool {
        matches!(&self.kind, TokenKind::Ident(s) if s == kw)
    }
}

pub const MAX_COMMENT_DEPTH: usize = 64;

/// Tokenize an entire SQL statement.
///
/// Permits one leading UTF-8 BOM (`\u{feff}`), discards `--` and balanced
/// nested `/* ... */` comments, and rejects embedded NUL bytes with `22021`.
pub fn tokenize(source: &str) -> Result<Vec<Token>, SqlError> {
    tokenize_dialect(source, false)
}

pub(super) fn tokenize_dialect(source: &str, clickhouse: bool) -> Result<Vec<Token>, SqlError> {
    let bytes = source.as_bytes();
    let mut pos = 0;

    // Permit at most one leading UTF-8 BOM.
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        pos = 3;
    }

    let mut tokens = Vec::new();

    while pos < bytes.len() {
        let b = bytes[pos];

        // Embedded NUL byte is always a lexical encoding error (22021).
        if b == 0 {
            return Err(SqlError::new(
                SqlErrorCode::InvalidCharacterValue,
                SqlErrorPhase::Lex,
                "embedded NUL byte in SQL input",
            )
            .at(Span::new(pos, pos + 1), source));
        }

        // Whitespace
        if matches!(b, b' ' | b'\t' | b'\n' | b'\r' | b'\x0c') {
            pos += 1;
            continue;
        }

        // Single-line comment `-- ...`
        if b == b'-' && bytes.get(pos + 1) == Some(&b'-') {
            pos += 2;
            while pos < bytes.len() {
                if bytes[pos] == 0 {
                    return Err(SqlError::new(
                        SqlErrorCode::InvalidCharacterValue,
                        SqlErrorPhase::Lex,
                        "embedded NUL byte in SQL comment",
                    )
                    .at(Span::new(pos, pos + 1), source));
                }
                if matches!(bytes[pos], b'\n' | b'\r') {
                    break;
                }
                pos += 1;
            }
            continue;
        }

        // Balanced nested block comment `/* ... */`
        if b == b'/' && bytes.get(pos + 1) == Some(&b'*') {
            let start = pos;
            pos += 2;
            let mut depth = 1usize;
            while depth > 0 {
                if pos >= bytes.len() {
                    return Err(SqlError::new(
                        SqlErrorCode::SyntaxError,
                        SqlErrorPhase::Lex,
                        "unterminated block comment",
                    )
                    .at(Span::new(start, bytes.len()), source));
                }
                if bytes[pos] == 0 {
                    return Err(SqlError::new(
                        SqlErrorCode::InvalidCharacterValue,
                        SqlErrorPhase::Lex,
                        "embedded NUL byte in block comment",
                    )
                    .at(Span::new(pos, pos + 1), source));
                }
                if bytes[pos] == b'/' && bytes.get(pos + 1) == Some(&b'*') {
                    depth += 1;
                    if depth > MAX_COMMENT_DEPTH {
                        return Err(SqlError::new(
                            SqlErrorCode::SyntaxError,
                            SqlErrorPhase::Lex,
                            "block comment nesting exceeds maximum depth",
                        )
                        .at(Span::new(pos, pos + 2), source));
                    }
                    pos += 2;
                } else if bytes[pos] == b'*' && bytes.get(pos + 1) == Some(&b'/') {
                    depth -= 1;
                    pos += 2;
                } else {
                    pos += 1;
                }
            }
            continue;
        }

        let start = pos;

        // Hex literal `X'...'` or `x'...'`
        if (b == b'X' || b == b'x') && bytes.get(pos + 1) == Some(&b'\'') {
            pos += 2;
            let content_start = pos;
            while pos < bytes.len() && bytes[pos] != b'\'' {
                if bytes[pos] == 0 {
                    return Err(SqlError::new(
                        SqlErrorCode::InvalidCharacterValue,
                        SqlErrorPhase::Lex,
                        "embedded NUL byte in hex literal",
                    )
                    .at(Span::new(pos, pos + 1), source));
                }
                pos += 1;
            }
            if pos >= bytes.len() {
                return Err(SqlError::new(
                    SqlErrorCode::SyntaxError,
                    SqlErrorPhase::Lex,
                    "unterminated hex literal",
                )
                .at(Span::new(start, bytes.len()), source));
            }
            let hex = &bytes[content_start..pos];
            pos += 1;
            if !hex.len().is_multiple_of(2) {
                return Err(SqlError::new(
                    SqlErrorCode::SyntaxError,
                    SqlErrorPhase::Lex,
                    "hex literal must have an even number of digits",
                )
                .at(Span::new(start, pos), source));
            }
            let mut out = Vec::with_capacity(hex.len() / 2);
            for pair in hex.as_chunks::<2>().0 {
                let hi = hex_digit(pair[0]).ok_or_else(|| {
                    SqlError::new(
                        SqlErrorCode::SyntaxError,
                        SqlErrorPhase::Lex,
                        "invalid hex digit in binary literal",
                    )
                    .at(Span::new(start, pos), source)
                })?;
                let lo = hex_digit(pair[1]).ok_or_else(|| {
                    SqlError::new(
                        SqlErrorCode::SyntaxError,
                        SqlErrorPhase::Lex,
                        "invalid hex digit in binary literal",
                    )
                    .at(Span::new(start, pos), source)
                })?;
                out.push((hi << 4) | lo);
            }
            tokens.push(Token { kind: TokenKind::HexLit(out), span: Span::new(start, pos) });
            continue;
        }

        // Single-quoted string literal (`''` escapes a quote)
        if b == b'\'' {
            pos += 1;
            let mut value = String::new();
            let mut closed = false;
            while pos < bytes.len() {
                if bytes[pos] == 0 {
                    return Err(SqlError::new(
                        SqlErrorCode::InvalidCharacterValue,
                        SqlErrorPhase::Lex,
                        "embedded NUL byte in string literal",
                    )
                    .at(Span::new(pos, pos + 1), source));
                }
                if bytes[pos] == b'\'' {
                    if bytes.get(pos + 1) == Some(&b'\'') {
                        value.push('\'');
                        pos += 2;
                    } else {
                        pos += 1;
                        closed = true;
                        break;
                    }
                } else {
                    let ch = source[pos..].chars().next().expect("valid utf-8 boundary");
                    value.push(ch);
                    pos += ch.len_utf8();
                }
            }
            if !closed {
                return Err(SqlError::new(
                    SqlErrorCode::SyntaxError,
                    SqlErrorPhase::Lex,
                    "unterminated string literal",
                )
                .at(Span::new(start, bytes.len()), source));
            }
            tokens.push(Token { kind: TokenKind::StringLit(value), span: Span::new(start, pos) });
            continue;
        }

        if clickhouse && b == b'{' {
            let Some(end) = source[pos..].find('}') else {
                return Err(SqlError::new(SqlErrorCode::SyntaxError, SqlErrorPhase::Lex, "unclosed named parameter"));
            };
            pos += end + 1;
            tokens.push(Token { kind: TokenKind::Ident(source[start..pos].to_owned()), span: Span::new(start, pos) });
            continue;
        }

        // Double-quoted identifier (`""` escapes a double quote)
        if b == b'"' || (clickhouse && b == 96) {
            pos += 1;
            let mut name = String::new();
            let mut closed = false;
            while pos < bytes.len() {
                if bytes[pos] == 0 {
                    return Err(SqlError::new(
                        SqlErrorCode::InvalidCharacterValue,
                        SqlErrorPhase::Lex,
                        "embedded NUL byte in quoted identifier",
                    )
                    .at(Span::new(pos, pos + 1), source));
                }
                if bytes[pos] == b {
                    if bytes.get(pos + 1) == Some(&b) {
                        name.push(b as char);
                        pos += 2;
                    } else {
                        pos += 1;
                        closed = true;
                        break;
                    }
                } else {
                    let ch = source[pos..].chars().next().expect("valid utf-8 boundary");
                    name.push(ch);
                    pos += ch.len_utf8();
                }
            }
            if !closed {
                return Err(SqlError::new(
                    SqlErrorCode::SyntaxError,
                    SqlErrorPhase::Lex,
                    "unterminated quoted identifier",
                )
                .at(Span::new(start, bytes.len()), source));
            }
            if name.is_empty() {
                return Err(SqlError::new(
                    SqlErrorCode::SyntaxError,
                    SqlErrorPhase::Lex,
                    "zero-length delimited identifier",
                )
                .at(Span::new(start, pos), source));
            }
            tokens.push(Token { kind: TokenKind::QuotedIdent(name), span: Span::new(start, pos) });
            continue;
        }

        // Positional parameter `$1`, `$2`, ...
        if b == b'$' {
            pos += 1;
            if bytes.get(pos) == Some(&b'-') {
                pos += 1;
                while pos < bytes.len() && bytes[pos].is_ascii_digit() {
                    pos += 1;
                }
                return Err(SqlError::new(
                    SqlErrorCode::UndefinedParameter,
                    SqlErrorPhase::Lex,
                    "parameter index must be a positive integer",
                )
                .at(Span::new(start, pos), source));
            }
            let digits_start = pos;
            while pos < bytes.len() && bytes[pos].is_ascii_digit() {
                pos += 1;
            }
            if pos == digits_start {
                return Err(SqlError::new(
                    SqlErrorCode::UndefinedParameter,
                    SqlErrorPhase::Lex,
                    "expected parameter number after '$'",
                )
                .at(Span::new(start, pos), source));
            }
            let num_str = &source[digits_start..pos];
            let index: u32 = num_str.parse().map_err(|_| {
                SqlError::new(
                    SqlErrorCode::UndefinedParameter,
                    SqlErrorPhase::Lex,
                    format!("invalid parameter index '${num_str}'"),
                )
                .at(Span::new(start, pos), source)
            })?;
            if index == 0 {
                return Err(SqlError::new(
                    SqlErrorCode::UndefinedParameter,
                    SqlErrorPhase::Lex,
                    "parameter index $0 is invalid; parameters start at $1",
                )
                .at(Span::new(start, pos), source));
            }
            tokens.push(Token { kind: TokenKind::Param(index), span: Span::new(start, pos) });
            continue;
        }

        // Unsupported '?' positional parameter marker -> 42P02
        if b == b'?' {
            return Err(SqlError::new(
                SqlErrorCode::UndefinedParameter,
                SqlErrorPhase::Lex,
                "positional '?' parameter marker is not supported; use $1, $2, ...",
            )
            .at(Span::new(start, start + 1), source));
        }

        // Numeric literal
        if b.is_ascii_digit() || (b == b'.' && bytes.get(pos + 1).is_some_and(u8::is_ascii_digit)) {
            let mut has_dot = false;
            let mut has_exp = false;
            while pos < bytes.len() && bytes[pos].is_ascii_digit() {
                pos += 1;
            }
            if pos < bytes.len() && bytes[pos] == b'.' {
                has_dot = true;
                pos += 1;
                while pos < bytes.len() && bytes[pos].is_ascii_digit() {
                    pos += 1;
                }
                if pos < bytes.len() && bytes[pos] == b'.' {
                    return Err(SqlError::new(
                        SqlErrorCode::SyntaxError,
                        SqlErrorPhase::Lex,
                        "invalid numeric literal with multiple decimal points",
                    )
                    .at(Span::new(start, pos + 1), source));
                }
            }
            if pos < bytes.len() && matches!(bytes[pos], b'e' | b'E') {
                has_exp = true;
                pos += 1;
                if pos < bytes.len() && matches!(bytes[pos], b'+' | b'-') {
                    pos += 1;
                }
                let exp_start = pos;
                while pos < bytes.len() && bytes[pos].is_ascii_digit() {
                    pos += 1;
                }
                if pos == exp_start {
                    return Err(SqlError::new(
                        SqlErrorCode::SyntaxError,
                        SqlErrorPhase::Lex,
                        "incomplete exponent in numeric literal",
                    )
                    .at(Span::new(start, pos), source));
                }
            }
            // Reject identifier characters glued directly onto a numeric literal.
            if pos < bytes.len() && (bytes[pos].is_ascii_alphabetic() || bytes[pos] == b'_') {
                return Err(SqlError::new(
                    SqlErrorCode::SyntaxError,
                    SqlErrorPhase::Lex,
                    "invalid trailing characters in numeric literal",
                )
                .at(Span::new(start, pos + 1), source));
            }
            let text = source[start..pos].to_owned();
            let kind = if has_exp {
                TokenKind::Float(text)
            } else if has_dot {
                TokenKind::Decimal(text)
            } else {
                TokenKind::Integer(text)
            };
            tokens.push(Token { kind, span: Span::new(start, pos) });
            continue;
        }

        // Unquoted identifier or keyword (ASCII folded to lowercase)
        if b.is_ascii_alphabetic() || b == b'_' || b >= 0x80 {
            let mut name = String::new();
            while pos < bytes.len() {
                let ch = source[pos..].chars().next().expect("valid utf-8 boundary");
                if ch.is_ascii_alphanumeric() || ch == '_' || (!ch.is_ascii() && ch.is_alphanumeric()) {
                    name.push(ch.to_ascii_lowercase());
                    pos += ch.len_utf8();
                } else {
                    break;
                }
            }
            tokens.push(Token { kind: TokenKind::Ident(name), span: Span::new(start, pos) });
            continue;
        }

        // Two-character and single-character punctuation / operators
        let kind = match (b, bytes.get(pos + 1).copied()) {
            (b'<', Some(b'>')) | (b'!', Some(b'=')) => { pos += 2; TokenKind::NotEq }
            (b'<', Some(b'=')) => { pos += 2; TokenKind::LtEq }
            (b'>', Some(b'=')) => { pos += 2; TokenKind::GtEq }
            (b'|', Some(b'|')) => { pos += 2; TokenKind::Concat }
            (b':', Some(b':')) => { pos += 2; TokenKind::DoubleColon }
            (b',', _) => { pos += 1; TokenKind::Comma }
            (b';', _) => { pos += 1; TokenKind::Semicolon }
            (b'.', _) => { pos += 1; TokenKind::Dot }
            (b'(', _) => { pos += 1; TokenKind::LParen }
            (b')', _) => { pos += 1; TokenKind::RParen }
            (b'[', _) => { pos += 1; TokenKind::LBracket }
            (b']', _) => { pos += 1; TokenKind::RBracket }
            (b'*', _) => { pos += 1; TokenKind::Star }
            (b'+', _) => { pos += 1; TokenKind::Plus }
            (b'-', _) => { pos += 1; TokenKind::Minus }
            (b'/', _) => { pos += 1; TokenKind::Slash }
            (b'%', _) => { pos += 1; TokenKind::Percent }
            (b'=', _) => { pos += 1; TokenKind::Eq }
            (b'<', _) => { pos += 1; TokenKind::Lt }
            (b'>', _) => { pos += 1; TokenKind::Gt }
            _ => {
                let ch = source[pos..].chars().next().expect("valid utf-8 boundary");
                let end = pos + ch.len_utf8();
                return Err(SqlError::new(
                    SqlErrorCode::SyntaxError,
                    SqlErrorPhase::Lex,
                    format!("unexpected character '{ch}'"),
                )
                .at(Span::new(start, end), source));
            }
        };
        tokens.push(Token { kind, span: Span::new(start, pos) });
    }

    tokens.push(Token { kind: TokenKind::Eof, span: Span::empty(bytes.len()) });
    Ok(tokens)
}

fn hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}
