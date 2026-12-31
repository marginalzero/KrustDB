//! Token slices for statement grammars layered on the SQL expression parser.
//! Clause boundaries respect quoting, comments, subscripts and nested queries.
use super::{SqlError, SqlErrorCode, SqlErrorPhase, lexer::{Token, TokenKind as K, tokenize}};

pub(super) type Result<T> = std::result::Result<T, SqlError>;

pub(super) fn error(code: SqlErrorCode, message: impl Into<String>) -> SqlError {
    SqlError::new(code, SqlErrorPhase::Execute, message)
}

pub(super) fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

pub(super) fn statement(source: &str) -> Result<Vec<Token>> {
    let mut tokens = tokenize(source)?;
    tokens.pop();
    if tokens.last().is_some_and(|t| t.kind == K::Semicolon) { tokens.pop(); }
    let mut stack = Vec::new();
    for t in &tokens {
        match t.kind {
            K::LParen => stack.push(K::RParen),
            K::LBracket => stack.push(K::RBracket),
            K::RParen | K::RBracket if stack.pop().as_ref() != Some(&t.kind) =>
                return Err(error(SqlErrorCode::SyntaxError, "unbalanced delimiter").at(t.span, source)),
            K::Semicolon => return Err(error(SqlErrorCode::SyntaxError, "multiple statements").at(t.span, source)),
            _ => {}
        }
        if stack.len() > 64 {
            return Err(error(SqlErrorCode::ProgramLimitExceeded, "nesting limit exceeded"));
        }
    }
    if tokens.is_empty() || !stack.is_empty() {
        return Err(error(SqlErrorCode::SyntaxError, "empty or incomplete statement"));
    }
    Ok(tokens)
}

#[derive(Clone, Copy)]
pub(super) struct Tokens<'a> {
    pub source: &'a str,
    pub items: &'a [Token],
}

impl<'a> Tokens<'a> {
    pub fn text(self) -> &'a str {
        match (self.items.first(), self.items.last()) {
            (Some(a), Some(b)) => &self.source[a.span.start..b.span.end],
            _ => "",
        }
    }

    pub fn syntax(self, message: &str) -> SqlError {
        let span = self.items.first().map_or(super::Span::empty(self.source.len()), |t| t.span);
        error(SqlErrorCode::SyntaxError, message).at(span, self.source)
    }

    pub fn empty(self) -> bool { self.items.is_empty() }

    pub fn finish(self) -> Result<()> {
        if self.empty() { Ok(()) } else { Err(self.syntax("unexpected trailing input")) }
    }

    pub fn is(self, word: &str) -> bool {
        self.items.first().is_some_and(|t| t.is_keyword(word))
    }

    pub fn eat(&mut self, word: &str) -> bool {
        if !self.is(word) { return false; }
        self.items = &self.items[1..];
        true
    }

    pub fn need(&mut self, word: &str) -> Result<()> {
        if self.eat(word) { Ok(()) } else { Err(self.syntax(&format!("expected {word}"))) }
    }

    pub fn take(&mut self, kind: K) -> bool {
        if self.items.first().is_some_and(|t| t.kind == kind) {
            self.items = &self.items[1..];
            true
        } else { false }
    }

    pub fn ident(&mut self) -> Result<String> {
        let Some(K::Ident(s) | K::QuotedIdent(s)) = self.items.first().map(|t| &t.kind) else {
            return Err(self.syntax("expected identifier"));
        };
        self.items = &self.items[1..];
        Ok(s.clone())
    }

    pub fn split(&mut self, n: usize) -> Self {
        let (items, rest) = self.items.split_at(n);
        self.items = rest;
        Self { source: self.source, items }
    }

    pub fn until(&mut self, stop: impl Fn(&Token) -> bool) -> Self {
        let mut level = 0usize;
        for (i, t) in self.items.iter().enumerate() {
            if level == 0 && stop(t) { return self.split(i); }
            match t.kind {
                K::LParen | K::LBracket => level += 1,
                K::RParen | K::RBracket => level = level.saturating_sub(1),
                _ => {}
            }
        }
        self.split(self.items.len())
    }

    pub fn clause(&mut self, words: &[&str]) -> Self {
        self.until(|t| words.iter().any(|w| t.is_keyword(w)))
    }

    pub fn group(&mut self) -> Result<Self> {
        if !self.take(K::LParen) { return Err(self.syntax("expected '('")); }
        let body = self.until(|t| t.kind == K::RParen);
        if !self.take(K::RParen) { return Err(self.syntax("expected ')'")); }
        Ok(body)
    }

    pub fn list(mut self) -> Result<Vec<Self>> {
        let mut out = Vec::new();
        loop {
            let item = self.until(|t| t.kind == K::Comma);
            if item.empty() { return Err(self.syntax("empty list item")); }
            out.push(item);
            if !self.take(K::Comma) { break; }
        }
        Ok(out)
    }

    pub fn names(&mut self) -> Result<Vec<String>> {
        self.group()?.list()?.into_iter().map(|mut item| {
            let name = item.ident()?;
            item.finish()?;
            Ok(name)
        }).collect()
    }
}
