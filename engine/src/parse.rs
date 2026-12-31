//! The reader: a lexer and a right-to-left parser for q and k. Every token
//! and every syntax node keeps the byte range of the source it came from,
//! and a failure names the text q would show and its position.
//!
//! The syntax covers literals of every type, names (dotted ones such as
//! `.z.w` included), assignment and indexed or modified assignment
//! (`a[i]+:x`), views (`v::x`), application by juxtaposition and with
//! brackets (holes included), verbs and their unary forms (`+:`),
//! iterators and derived functions, compositions (`'[f;g]` and
//! `(f g ::)`), general lists (holes included), table and dictionary
//! literals, lambdas, `;` sequences, `[a;b]` blocks, `$[c;a;b]`, `if`, `do`
//! and `while`, `:x` returns, `'x` signals, comments, and `select`, `exec`
//! and `delete` queries.
//!
//! [`tree`] gives q's public parse tree of a node, the value `parse`
//! returns; [`from_tree`] reads one back for `eval`. [`positioned`] adds
//! each node's source range, and [`tokens`] is `-4!`.
//!
//! In k mode, q keywords (`select`, `exec`, `insert`, `set`) are ordinary
//! names, a newline separates statements, and a verb with nothing on its
//! left is its unary form (`#x` count, `,x` enlist).
use crate::{Column, Value, error::{ErrorKind, QError}, literal, sym::Sym, value::{Adverb, Builtin, Lambda}};
use std::{collections::BTreeSet, sync::Arc};

/// The source language of an expression.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    #[default]
    Q,
    K,
}

/// A byte range of the source.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Span {
    pub start: usize,
    pub end: usize,
}

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    Lit(Value),
    Name(String),
    Verb(Builtin),
    Colon,
    LParen,
    RParen,
    LBracket,
    RBracket,
    LBrace,
    RBrace,
    Semi,
    Adverb(Adverb),
}

#[derive(Clone, Debug)]
struct Token {
    tok: Tok,
    pos: usize,
    end: usize,
    space_before: bool,
}

/// An expression and the source range it was read from. Nodes compare by
/// their expressions alone, so the same lambda read from two places is
/// one value.
#[derive(Clone, Debug)]
pub struct Node {
    pub expr: Expr,
    pub span: Span,
}

impl PartialEq for Node {
    fn eq(&self, other: &Self) -> bool {
        self.expr == other.expr
    }
}

impl Node {
    pub fn new(expr: Expr, span: Span) -> Node {
        Node { expr, span }
    }

    /// A constant that comes from no source.
    pub fn lit(value: Value) -> Node {
        Node { expr: Expr::Lit(value), span: Span::default() }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Expr {
    Lit(Value),
    Name(String),
    /// An unqualified language keyword supplied as a symbol in a public
    /// parse tree. Resolve bindings without substituting a source-level verb.
    BoundName(String),
    Assign(String, Box<Node>),
    PatternAssign(Box<Node>, Box<Node>),
    /// `name::expr` defines a view.
    View(String, Box<Node>, Option<Arc<str>>),
    Apply(Box<Node>, Vec<Node>),
    List(Vec<Node>),
    /// A table literal. Key columns (inside `[]`) make a keyed table, and
    /// with no other columns, a dictionary.
    Table { keys: Vec<(String, Node)>, values: Vec<(String, Node)> },
    Query(Query),
    Seq(Vec<Node>),
    Lambda(Arc<LambdaSyntax>),
    /// A function modified by an iterator: `f'`, `+/`.
    Derived(Adverb, Box<Node>),
    /// `'[f;g]`, `(f g ::)`.
    Compose(Vec<Node>),
    /// `name[i]:value`, or with a verb `name[i]+:value`; no indices for
    /// `name+:value`.
    Amend(String, Vec<Node>, Option<Builtin>, Box<Node>, bool),
    /// `'x` signals an error.
    Signal(Box<Node>),
    /// `:x` returns from the enclosing lambda.
    Return(Box<Node>),
    /// `if[c;…]`, `do[n;…]` and `while[c;…]`.
    Control(Control, Vec<Node>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Control {
    If,
    Do,
    While,
}

impl Control {
    fn from_name(name: &str) -> Option<Control> {
        Some(match name {
            "if" => Control::If,
            "do" => Control::Do,
            "while" => Control::While,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Control::If => "if",
            Control::Do => "do",
            Control::While => "while",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Statement {
    Expr(Node),
    /// `:expr` returns from the lambda.
    Return(Node),
    /// An empty statement, as after a trailing `;`. Its value is `::`.
    Empty,
}

/// A parsed lambda. Values bind it to the namespace where it was defined.
#[derive(Debug)]
pub struct LambdaSyntax {
    pub(crate) origin: usize,
    pub(crate) script: Option<(Arc<std::path::Path>, usize)>,
    pub(crate) program: Option<crate::bytecode::Program>,
    pub params: Vec<String>,
    pub parameter_patterns: Vec<Node>,
    /// Parameters and every undotted name assigned with `:` in the body.
    pub locals: BTreeSet<String>,
    pub body: Vec<Statement>,
    /// The source from `{` to `}`.
    pub source: String,
    pub mode: Mode,
}

impl PartialEq for LambdaSyntax {
    fn eq(&self, other: &Self) -> bool {
        self.mode == other.mode && self.source == other.source
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueryVerb {
    Select,
    Exec,
    Update,
    Delete,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Query {
    pub verb: QueryVerb,
    pub distinct: bool,
    pub limit: Option<Box<Node>>,
    /// `(ascending, column_name)` from `select[<col]` or `select[>col]`.
    pub order: Option<(bool, String)>,
    pub columns: Vec<(Option<String>, Node)>,
    pub by: Vec<(Option<String>, Node)>,
    pub source: Box<Node>,
    pub filters: Vec<Node>,
}

/// A failure to read source: q names the text it could not read.
fn parse_error(pos: usize, text: &str) -> QError {
    QError::with_text(ErrorKind::Parse, text).at(pos)
}

fn is_noun(tok: &Tok) -> bool {
    matches!(tok, Tok::Lit(_) | Tok::Name(_) | Tok::RParen | Tok::RBracket | Tok::RBrace)
}

fn is_name_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.')
}

/// The text q shows for a literal word it cannot read: the word, less a
/// type letter it recognizes at the end of the last word (`32768h` shows
/// as `32768`, `0Ns` as `0N`, but `2b` and `0Nb` stay whole).
fn literal_error_text(word: &str, last: bool) -> &str {
    if !last || word.len() < 2 { return word; }
    let Some(suffix) = word.as_bytes().last().copied().filter(|c| b"hijefpmdznuvtcs".contains(c)) else {
        return word;
    };
    let body = &word[..word.len() - 1];
    /*
     * After an exponent, an e can itself be the malformed exponent. A q
     * null or infinity marker before it makes the trailing real suffix explicit.
     */
    if suffix == b'e' && body.contains('e') && !body.ends_with(['N', 'W']) { word } else { body }

}

struct Lexer<'a> {
    src: &'a [u8],
    i: usize,
    tokens: Vec<Token>,
    mode: Mode,
}

impl<'a> Lexer<'a> {
    fn peek(&self, offset: usize) -> Option<u8> {
        self.src.get(self.i + offset).copied()
    }

    fn text(&self, start: usize, end: usize) -> String {
        String::from_utf8_lossy(&self.src[start..end.min(self.src.len())]).into_owned()
    }

    /// A `-` starts a negative number when it directly precedes a digit (or
    /// `.` and a digit) and either follows a non-noun or is separated from a
    /// preceding noun by space.
    fn negative_number_here(&self, space_before: bool) -> bool {
        self.peek(0) == Some(b'-')
            && (self.peek(1).is_some_and(|b| b.is_ascii_digit()) || (self.peek(1) == Some(b'.') && self.peek(2).is_some_and(|b| b.is_ascii_digit())))
            && self.tokens.last().is_none_or(|t| !is_noun(&t.tok) || space_before)
    }

    /// One literal word: digits, letters, `.`, and `:` between digits, with
    /// an optional leading `-` and a signed exponent such as `1e-5`.
    fn number_word(&mut self) -> &'a str {
        let start = self.i;
        if self.peek(0) == Some(b'-') { self.i += 1; }
        loop {
            match self.peek(0) {
                Some(b) if b.is_ascii_alphanumeric() || b == b'.' => self.i += 1,
                Some(b':') if self.peek(1).is_some_and(|b| b.is_ascii_digit()) && self.i > start => self.i += 1,
                Some(b'-' | b'+')
                    if self.src[self.i - 1] == b'e'
                        && self.i >= start + 2
                        && self.src[self.i - 2].is_ascii_digit()
                        && self.peek(1).is_some_and(|b| b.is_ascii_digit()) => self.i += 1,
                _ => break,
            }
        }
        std::str::from_utf8(&self.src[start..self.i]).expect("ASCII word")
    }

    fn after_blanks(&self, mut i: usize) -> usize {
        while matches!(self.src.get(i), Some(b' ' | b'\t')) {
            i += 1;
        }
        i
    }

    /// A numeric or temporal literal. Words separated only by blanks form one
    /// vector; byte and boolean literals stand alone.
    fn number(&mut self) -> Result<Value, QError> {
        let first = self.number_word();
        let mut words = vec![first];
        if literal::standalone(first).is_none() {
            loop {
                let j = self.after_blanks(self.i);
                let starts_number = match self.src.get(j) {
                    Some(b) if b.is_ascii_digit() => true,
                    Some(b'-' | b'.') => self.src.get(j + 1).is_some_and(u8::is_ascii_digit),
                    _ => false,
                };
                if j == self.i || !starts_number { break; }
                let saved = self.i;
                self.i = j;
                let word = self.number_word();
                // `1 0b` is not one vector; leave the boolean for the caller.
                if literal::standalone(word).is_some() {
                    self.i = saved;
                    break;
                }
                words.push(word);
            }
        }
        literal::literal(&words).map_err(|index| {
            let word = words[index];
            let pos = word.as_ptr() as usize - self.src.as_ptr() as usize;
            parse_error(pos, literal_error_text(word, index + 1 == words.len()))
        })
    }

    fn string(&mut self) -> Result<Value, QError> {
        let start = self.i;
        self.i += 1;
        let mut bytes = Vec::new();
        let invalid_escape = |lexer: &Self| {
            let mut end = lexer.i;
            while end < lexer.src.len() {
                match lexer.src[end] {
                    b'"' => return parse_error(start, &lexer.text(start, end + 1)),
                    b'\\' => end += 2,
                    _ => end += 1,
                }
            }
            parse_error(start, "\"")
        };
        loop {
            match self.peek(0) {
                None => return Err(parse_error(start, "\"")),
                Some(b'"') => { self.i += 1; break; }
                Some(b'\\') => {
                    if let Some(digits) = self.src.get(self.i + 1..self.i + 4)
                        && digits.iter().all(|d| (b'0'..=b'7').contains(d))
                    {
                        let value = digits.iter().fold(0u16, |n, &d| n * 8 + u16::from(d - b'0'));
                        bytes.push(u8::try_from(value).map_err(|_| invalid_escape(self))?);
                        self.i += 4;
                        continue;
                    }
                    let escaped = match self.peek(1) {
                        Some(b'n') => b'\n',
                        Some(b't') => b'\t',
                        Some(b'r') => b'\r',
                        Some(b @ (b'"' | b'\\')) => b,
                        _ => return Err(invalid_escape(self)),
                    };
                    bytes.push(escaped);
                    self.i += 2;
                }
                Some(b) => { bytes.push(b); self.i += 1; }
            }
        }
        Ok(if bytes.len() == 1 { Value::Char(bytes[0]) } else { Value::Vector(Column::Chars(bytes.into())) })
    }

    fn symbols(&mut self) -> Value {
        use crate::ops::cast::{empty_column_for, named_type};

        let mut symbols = Vec::new();
        while self.peek(0) == Some(b'`') {
            self.i += 1;
            let start = self.i;
            // `/` belongs to file symbols, such as `:db/2026.12.01.
            let file = self.peek(0) == Some(b':');
            while self.peek(0).is_some_and(|b| is_name_char(b) || b == b':' || (file && b == b'/')) { self.i += 1; }
            let name = String::from_utf8_lossy(&self.src[start..self.i]);
            // Recognize a typed empty such as `long$() before interning the name.
            if symbols.is_empty()
                && self.src[self.i..].starts_with(b"$()")
                && let Some(empty) = named_type(&name).and_then(empty_column_for)
            {
                self.i += 3;
                return Value::Vector(empty);
            }
            symbols.push(Sym::new(&name));
        }
        if symbols.len() == 1 { Value::Symbol(symbols[0]) } else { Value::Vector(Column::Symbols(symbols.into())) }
    }

    /// Whether the line starting at `at` is exactly `mark` (with blanks).
    fn line_is(&self, at: usize, mark: u8) -> bool {
        let end = (at..self.src.len()).find(|&k| self.src[k] == b'\n').unwrap_or(self.src.len());
        let line = &self.src[at..end];
        line.iter().filter(|b| !b.is_ascii_whitespace()).eq(std::iter::once(&mark))
    }

    fn run(mut self) -> Result<Vec<Token>, QError> {
        let mut space_before = false;
        while let Some(b) = self.peek(0) {
            let pos = self.i;
            let line_start = pos == 0 || self.src[pos - 1] == b'\n';
            /*
             * A line holding only `/` opens a comment that a line holding
             * only `\` closes.
             */
            if line_start && b == b'/' && self.line_is(pos, b'/') {
                loop {
                    match (self.i..self.src.len()).find(|&k| self.src[k] == b'\n') {
                        Some(newline) => {
                            self.i = newline + 1;
                            if self.line_is(self.i, b'\\') {
                                self.i = (self.i..self.src.len()).find(|&k| self.src[k] == b'\n').unwrap_or(self.src.len());
                                break;
                            }
                        }
                        None => { self.i = self.src.len(); break; }
                    }
                }
                continue;
            }
            if b.is_ascii_whitespace() {
                // In k a newline ends a statement.
                if b == b'\n' && self.mode == Mode::K
                    && self.tokens.last().is_some_and(|t| !matches!(t.tok, Tok::Semi | Tok::LParen | Tok::LBracket))
                {
                    self.tokens.push(Token { tok: Tok::Semi, pos, end: pos + 1, space_before: true });
                }
                self.i = self.after_blanks(pos + 1);
                space_before = true;
                continue;
            }
            // ` /` and a leading `/` start a comment that runs to the end of the line.
            if b == b'/' && (pos == 0 || space_before) {
                while self.peek(0).is_some_and(|b| b != b'\n') { self.i += 1; }
                continue;
            }
            let tok = match b {
                b'"' => Tok::Lit(self.string()?),
                b'`' => Tok::Lit(self.symbols()),
                // `0:`, `1:` and `2:` are file verbs.
                b'0'..=b'2'
                    if self.peek(1) == Some(b':')
                        && !self.peek(2).is_some_and(|c| c.is_ascii_digit() || c == b':') =>
                {
                    self.i += 2;
                    match b {
                        b'0' => Tok::Verb(Builtin::ZeroColon),
                        b'1' => Tok::Verb(Builtin::OneColon),
                        _ => Tok::Verb(Builtin::TwoColon),
                    }
                }
                b'0'..=b'9' => Tok::Lit(self.number()?),
                b'-' if self.negative_number_here(space_before) => Tok::Lit(self.number()?),
                b'.' if self.peek(1).is_some_and(|b| b.is_ascii_digit()) => Tok::Lit(self.number()?),
                b'.' if self.peek(1).is_some_and(|b| b.is_ascii_alphabetic()) => self.name(),
                b if b.is_ascii_alphabetic() => self.name(),
                b'+' | b'-' | b'*' | b'%' | b'&' | b'|' | b'^' | b'=' | b'<' | b'>' | b'$' | b',' | b'#' | b'_' | b'~' | b'!'
                | b'?' | b'@' | b'.' => {
                    let pair = [b, self.peek(1).unwrap_or(0)];
                    let two = match &pair {
                        b"<=" => Some(Builtin::LessEqual),
                        b">=" => Some(Builtin::GreaterEqual),
                        b"<>" => Some(Builtin::NotEqual),
                        _ => None,
                    };
                    match two {
                        Some(verb) => { self.i += 2; Tok::Verb(verb) }
                        None => { self.i += 1; Tok::Verb(Builtin::from_verb(b as char).expect("a verb")) }
                    }
                }
                b'\'' | b'/' | b'\\' => {
                    let with_colon = self.peek(1) == Some(b':');
                    self.i += 1 + usize::from(with_colon);
                    Tok::Adverb(match (b, with_colon) {
                        (b'\'', false) => Adverb::Each,
                        (b'\'', true) => Adverb::Prior,
                        (b'/', false) => Adverb::Over,
                        (b'/', true) => Adverb::EachRight,
                        (_, false) => Adverb::Scan,
                        (_, true) => Adverb::EachLeft,
                    })
                }
                b':' => { self.i += 1; Tok::Colon }
                b'(' => { self.i += 1; Tok::LParen }
                b')' => { self.i += 1; Tok::RParen }
                b'[' => { self.i += 1; Tok::LBracket }
                b'{' => { self.i += 1; Tok::LBrace }
                b'}' => { self.i += 1; Tok::RBrace }
                b']' => { self.i += 1; Tok::RBracket }
                b';' => { self.i += 1; Tok::Semi }
                _ => {
                    let width = std::str::from_utf8(&self.src[pos..]).ok().and_then(|s| s.chars().next()).map_or(1, char::len_utf8);
                    return Err(parse_error(pos, &self.text(pos, pos + width)));
                }
            };
            self.tokens.push(Token { tok, pos, end: self.i, space_before });
            space_before = false;
        }
        while self.tokens.last().is_some_and(|t| t.tok == Tok::Semi && self.src[t.pos] == b'\n') {
            self.tokens.pop();
        }
        Ok(self.tokens)
    }

    fn name(&mut self) -> Tok {
        let start = self.i;
        while self.peek(0).is_some_and(is_name_char) { self.i += 1; }
        Tok::Name(String::from_utf8_lossy(&self.src[start..self.i]).into_owned())
    }
}

/// A partition directory name such as `2026.12.01`, as days since 2000-01-01.
pub(crate) fn parse_date(word: &str) -> Option<i32> {
    match literal::literal(&[word]) {
        Ok(Value::Date(days)) => Some(days),
        _ => None,
    }
}

/// q keywords that apply an iterator: `f each x` is `each[f;x]`.
const KEYWORD_ITERATORS: [(&str, &str); 5] = [("each", "{x'y}"), ("over", "{x/y}"), ("scan", "{x\\y}"), ("prior", "{x':y}"), ("peach", "{x':y}")];

/// The value of `each`, `over`, `scan` or `prior`: q defines them as
/// lambdas applying an iterator.
pub fn keyword_function(name: &str) -> Option<Value> {
    let keyword = name.strip_prefix(".q.").unwrap_or(name);
    if keyword == "lj" {
        static LEFT_JOIN: std::sync::LazyLock<Value> = std::sync::LazyLock::new(|| {
            Value::Projection(Arc::new(crate::value::Projection {
                function: Value::Function(Builtin::Lj),
                args: vec![None],
            }))
        });
        return Some(LEFT_JOIN.clone());
    }
    fn lambda(source: &str) -> Value {
        let syntax = parse_lambda(source, Mode::Q).expect("the keyword lambdas parse");
        Value::Lambda(Arc::new(Lambda { syntax, namespace: ".".into() }))
    }
    static RAND: std::sync::LazyLock<Value> = std::sync::LazyLock::new(|| lambda("{first 1?x}"));
    static ITERATORS: std::sync::LazyLock<[Value; KEYWORD_ITERATORS.len()]> =
        std::sync::LazyLock::new(|| KEYWORD_ITERATORS.map(|(_, source)| lambda(source)));
    if keyword == "rand" { return Some(RAND.clone()); }
    let at = KEYWORD_ITERATORS.iter().position(|(name, _)| *name == keyword)?;
    Some(ITERATORS[at].clone())
}

/// Names that act as dyadic verbs when they appear between two nouns.
fn infix_name(name: &str) -> bool {
    Builtin::is_infix_keyword(name) || KEYWORD_ITERATORS.iter().any(|(n, _)| *n == name)
}

struct Parser<'a> {
    tokens: &'a [Token],
    pos: usize,
    /// Byte offset reported for an error at the end of input.
    end: usize,
    mode: Mode,
    /// The complete source, for lambda text and error text.
    src: &'a str,
    script: Option<(Arc<std::path::Path>, usize)>,
}

impl<'a> Parser<'a> {
    fn new(tokens: &'a [Token], end: usize, mode: Mode, src: &'a str) -> Self {
        Self { tokens, pos: 0, end, mode, src, script: None }
    }

    fn peek(&self) -> Option<&'a Tok> {
        self.tokens.get(self.pos).map(|t| &t.tok)
    }

    fn here(&self) -> usize {
        self.tokens.get(self.pos).map_or(self.end, |t| t.pos)
    }

    /// The end of the last token read.
    fn last_end(&self) -> usize {
        match self.pos.checked_sub(1).and_then(|p| self.tokens.get(p)) {
            Some(t) => t.end,
            None => self.here(),
        }
    }

    fn node(&self, expr: Expr, start: usize) -> Node {
        Node::new(expr, Span { start, end: self.last_end().max(start) })
    }

    fn token_text(&self, token: &Token) -> &'a str {
        self.src.get(token.pos..token.end).unwrap_or("")
    }

    /// The error for the current token, or for the end of input the last
    /// one read.
    fn unexpected(&self) -> QError {
        match self.tokens.get(self.pos).or_else(|| self.pos.checked_sub(1).and_then(|p| self.tokens.get(p))) {
            Some(token) => parse_error(token.pos, self.token_text(token)),
            None => parse_error(self.end, ""),
        }
    }

    fn at_expression_end(&self) -> bool {
        matches!(self.peek(), None | Some(Tok::RParen | Tok::RBracket | Tok::RBrace | Tok::Semi))
    }

    /// Expect the closer of a group opened at `open`; at the end of input
    /// the unclosed opener is the error.
    fn close(&mut self, tok: Tok, open: usize) -> Result<(), QError> {
        if self.peek() == Some(&tok) {
            self.pos += 1;
            return Ok(());
        }
        if self.peek().is_none() {
            return Err(parse_error(open, self.src.get(open..open + 1).unwrap_or("")));
        }
        Err(self.unexpected())
    }

    fn double_colon_at(&self, at: usize) -> bool {
        matches!((self.tokens.get(at), self.tokens.get(at + 1)), (Some(a), Some(b)) if a.tok == Tok::Colon && b.tok == Tok::Colon && b.pos == a.pos + 1)
    }

    fn sequence(&mut self) -> Result<Node, QError> {
        let start = self.here();
        // An empty program, or one of comments only, is `::`.
        if self.tokens.is_empty() {
            return Ok(Node::new(Expr::Lit(Value::Unit), Span { start: 0, end: 0 }));
        }
        let mut nodes = vec![self.expr()?];
        while self.peek() == Some(&Tok::Semi) {
            /*
             * At the top level a view definition takes the rest of the line:
             * `v::a+1; a:2` defines `v` as `a+1; a:2`.
             */
            if let Some(Node { expr: Expr::View(_, body, Some(source)), .. }) = nodes.last_mut() {
                let continuation = self.last_end();
                let mut statements = vec![std::mem::replace(body.as_mut(), Node::lit(Value::Unit))];
                while self.peek() == Some(&Tok::Semi) {
                    self.pos += 1;
                    statements.push(if matches!(self.peek(), None | Some(Tok::Semi)) {
                        Node::new(Expr::Lit(Value::Unit), Span { start: self.last_end(), end: self.last_end() })
                    } else {
                        self.expr()?
                    });
                }
                let span = Span { start: statements[0].span.start, end: self.last_end() };
                **body = Node::new(Expr::Seq(statements), span);
                let end = if self.peek().is_none() { self.end } else { span.end };
                *source = Arc::from(format!("{}{}", source, &self.src[continuation..end]));
                if let Some(last) = nodes.last_mut() {
                    last.span.end = span.end;
                }
                break;
            }
            self.pos += 1;
            // An empty statement, as in `a;;b` or after a trailing `;`, is `::`.
            if matches!(self.peek(), None | Some(Tok::Semi)) {
                nodes.push(Node::new(Expr::Lit(Value::Unit), Span { start: self.last_end(), end: self.last_end() }));
                continue;
            }
            nodes.push(self.expr()?);
        }
        Ok(if nodes.len() == 1 { nodes.pop().unwrap() } else { self.node(Expr::Seq(nodes), start) })
    }

    fn expr(&mut self) -> Result<Node, QError> {
        let start = self.here();
        if self.at_expression_end() {
            return Err(self.unexpected());
        }
        // `:x` returns from the enclosing lambda.
        if self.peek() == Some(&Tok::Colon) && !self.double_colon_at(self.pos) && !self.ends_after_current() {
            self.pos += 1;
            let value = self.expr()?;
            return Ok(self.node(Expr::Return(Box::new(value)), start));
        }
        /*
         * A projected infix keyword in operand position must be captured with
         * parentheses. Its qualified namespace binding is an ordinary name.
         */
        if self.mode == Mode::Q
            && let Some(Tok::Name(name)) = self.peek()
            && Builtin::is_infix_keyword(name)
            && self.tokens.get(self.pos + 1).is_some_and(|t| matches!(t.tok, Tok::Colon | Tok::Verb(_)))
            && matches!(keyword_function(name), Some(Value::Projection(_)))
        {
            return Err(parse_error(start, name));
        }
        // `name+:expr` applies the verb to the value and assigns the result.
        if let (Some(Tok::Name(name)), Some(verb), Some(colon)) = (self.peek(), self.tokens.get(self.pos + 1), self.tokens.get(self.pos + 2))
            && let Tok::Verb(op) = verb.tok
            && !verb.space_before
            && colon.tok == Tok::Colon
            && colon.pos == verb.end
        {
            let global=self.double_colon_at(self.pos+2);
            self.pos += 3+usize::from(global);
            let value = self.expr()?;
            return Ok(self.node(Expr::Amend(name.clone(), Vec::new(), Some(op), Box::new(value),global), start));
        }
        /*
         * A query keyword starts a query even before a colon: `select:1`
         * is a query missing its `from`.
         */
        if self.mode == Mode::Q
            && let Some(Tok::Name(word)) = self.peek()
            && matches!(word.as_str(), "select" | "exec" | "update" | "delete")
        {
            let verb = match word.as_str() {
                "select" => QueryVerb::Select,
                "exec" => QueryVerb::Exec,
                "update" => QueryVerb::Update,
                _ => QueryVerb::Delete,
            };
            return self.query(verb);
        }
        /*
         * `name:expr` assigns and `name::expr` (adjacent colons) defines a
         * view; `f::` with nothing after it applies `f` to the generic null.
         */
        let null_after = self.double_colon_at(self.pos + 1)
            && matches!(self.tokens.get(self.pos + 3).map(|t| &t.tok), None | Some(Tok::RParen | Tok::RBracket | Tok::RBrace | Tok::Semi));
        if let (Some(Tok::Name(name)), Some(colon)) = (self.peek(), self.tokens.get(self.pos + 1))
            && colon.tok == Tok::Colon
            && !null_after
        {
            if self.double_colon_at(self.pos + 1) {
                self.pos += 3;
                let rhs_start = self.last_end();
                let value = self.expr()?;
                let rhs_end = if self.peek().is_none() { self.end } else { self.last_end() };
                let source = Arc::from(&self.src[rhs_start..rhs_end]);
                return Ok(self.node(Expr::View(name.clone(), Box::new(value), Some(source)), start));
            }
            self.pos += 2;
            // `x:` alone projects assignment: `(:;`x)`.
            if self.at_expression_end() {
                let name = self.node(Expr::Name(name.clone()), start);
                let assign = Node::new(Expr::Lit(Value::Function(Builtin::Assign)), Span { start: colon.pos, end: colon.end });
                return Ok(self.node(Expr::Apply(Box::new(assign), vec![name]), start));
            }
            let value = self.expr()?;
            return Ok(self.node(Expr::Assign(name.clone(), Box::new(value)), start));
        }
        // `name[i]:value` assigns into the named value.
        if let Some(Tok::Name(name)) = self.peek()
            && self.tokens.get(self.pos + 1).is_some_and(|t| t.tok == Tok::LBracket && !t.space_before)
            && Control::from_name(name).is_none()
        {
            let saved = self.pos;
            self.pos += 2;
            let mut indices = self.bracket_args(saved + 1)?;
            if indices.is_empty() {
                let bracket = self.tokens[saved + 1].end;
                indices.push(Node::new(Expr::Lit(Value::Unit), Span { start: bracket, end: bracket }));
            }
            let colon = self.tokens.get(self.pos);
            let doubled = self.double_colon_at(self.pos);
            if colon.is_some_and(|c| c.tok == Tok::Colon) {
                self.pos += 1+usize::from(doubled);
                let value = self.expr()?;
                return Ok(self.node(Expr::Amend(name.clone(), indices, None, Box::new(value),doubled), start));
            }
            if let (Some(verb), Some(after)) = (colon, self.tokens.get(self.pos + 1))
                && let Tok::Verb(op) = verb.tok
                && after.tok == Tok::Colon
                && after.pos == verb.end
            {
                let global=self.double_colon_at(self.pos+1);
                self.pos += 2+usize::from(global);
                let value = self.expr()?;
                return Ok(self.node(Expr::Amend(name.clone(), indices, Some(op), Box::new(value),global), start));
            }
            self.pos = saved;
        }
        let parenthesized = self.peek() == Some(&Tok::LParen);
        let left_start = self.pos;
        let left = self.term()?;
        if self.mode == Mode::Q && matches!(self.tokens[left_start].tok, Tok::Verb(_))
            && matches!(left.expr, Expr::Derived(Adverb::Over, _))
            && self.tokens.get(self.pos).is_some_and(|t| t.space_before && matches!(t.tok, Tok::Lit(_) | Tok::Name(_)))
        {
            return Err(parse_error(left.span.end, " "));
        }
        if parenthesized && self.mode == Mode::Q && self.peek() == Some(&Tok::Colon)
            && !self.double_colon_at(self.pos) && !matches!(left.expr, Expr::Apply(..)) {
            self.pos += 1;
            let rhs = self.expr()?;
            return Ok(self.node(Expr::PatternAssign(Box::new(left), Box::new(rhs)), start));
        }
        if self.at_expression_end() {
            return Ok(left);
        }
        // Assigning into anything but a name, as in `(x)[1]:5`.
        if self.peek() == Some(&Tok::Colon) && !self.double_colon_at(self.pos) {
            return Err(QError::new(ErrorKind::Nyi).at(self.here()));
        }
        /*
         * A detached apostrophe cannot start a signal in juxtaposition.
         * Bracketed composition and a captured iterator remain values.
         */
        if self.mode == Mode::Q && self.peek() == Some(&Tok::Adverb(Adverb::Each))
            && !self.bracket_follows() && !self.ends_after_current()
        {
            return Err(parse_error(self.here(), "'"));
        }
        // A derived function between two values applies to both: `0 +/ x`.
        let saved = self.pos;
        if !matches!(self.peek(), Some(Tok::Verb(_))) || self.adverb_follows() {
            if let Ok(callable @ Node { expr: Expr::Derived(..), .. }) = self.term()
                /*
                 * In `type (+/)` the iterator is enclosed. In `3 (1 2 0)/0`
                 * the trailing adverb forms a dyadic call with the count.
                 */
                && matches!(self.tokens[self.pos - 1].tok, Tok::Adverb(_))
            {
                if self.at_expression_end() {
                    return Ok(self.node(Expr::Apply(Box::new(callable), vec![left]), start));
                }
                let right = self.expr()?;
                return Ok(self.node(Expr::Apply(Box::new(callable), vec![left, right]), start));
            }
            self.pos = saved;
        }
        match self.peek() {
            // A verb applied with brackets is a value: `f @[x;1]`.
            Some(Tok::Verb(_)) if self.bracket_follows() => {
                let right = self.expr()?;
                Ok(self.juxtapose(left, None, right, start))
            }
            /*
             * A colon suffix selects the unary verb. Unlike a trailing
             * dyad such as (1+), it cannot project on a left operand.
             */
            Some(Tok::Verb(_)) if self.tokens.get(self.pos + 1).is_some_and(|colon|
                colon.tok == Tok::Colon && colon.pos == self.tokens[self.pos].end)
                && !self.double_colon_at(self.pos + 1)
                && self.tokens.get(self.pos + 2).is_none_or(|t| matches!(t.tok,
                    Tok::Semi | Tok::RParen | Tok::RBracket | Tok::RBrace)) => {
                Err(QError::new(ErrorKind::Rank).at(self.here()))
            }
            Some(Tok::Verb(verb)) => {
                let verb = *verb;
                let token = &self.tokens[self.pos];
                let verb_node = Node::new(Expr::Lit(Value::Function(verb)), Span { start: token.pos, end: token.end });
                self.pos += 1;
                // `(1+)`: a verb with no right argument projects on the left.
                if self.at_expression_end() {
                    return Ok(self.node(Expr::Apply(Box::new(verb_node), vec![left]), start));
                }
                let right = self.expr()?;
                Ok(self.juxtapose(verb_node, Some(left), right, start))
            }
            Some(Tok::Name(name)) if self.mode == Mode::Q && infix_name(name) && !self.bracket_follows() => {
                let token = &self.tokens[self.pos];
                let name_node = Node::new(Expr::Name(name.clone()), Span { start: token.pos, end: token.end });
                self.pos += 1;
                // `(sum each)`: no right argument projects on the left.
                if self.at_expression_end() {
                    return Ok(self.node(Expr::Apply(Box::new(name_node), vec![left]), start));
                }
                let right = self.expr()?;
                Ok(self.juxtapose(name_node, Some(left), right, start))
            }
            _ => {
                let right = self.expr()?;
                Ok(self.juxtapose(left, None, right, start))
            }
        }
    }

    /// A trailing binary verb projects on its left argument. An unparenthesized
    /// chain ending in that projection composes the enclosing verbs with it.
    fn juxtapose(&self, function: Node, left: Option<Node>, right: Node, start: usize) -> Node {
        let trailing = self.tokens.get(self.pos.saturating_sub(1)).is_some_and(|t|
            matches!(t.tok, Tok::Verb(op) if op.rank() == 2));
        if trailing && matches!(right.expr, Expr::Apply(..) | Expr::Compose(_)) {
            let outer = if let Some(value) = left {
                Node::new(Expr::Apply(Box::new(function), vec![value]), Span { start, end: right.span.start })
            } else { function };
            let mut chain = vec![outer];
            match right.expr {
                Expr::Compose(rest) => chain.extend(rest),
                _ => chain.push(right),
            }
            return self.node(Expr::Compose(chain), start);
        }
        let mut args = Vec::with_capacity(1 + usize::from(left.is_some()));
        args.extend(left);
        args.push(right);
        self.node(Expr::Apply(Box::new(function), args), start)
    }

    /// Whether the token after the current one is attached to it and is
    /// an iterator.
    fn adverb_follows(&self) -> bool {
        self.tokens.get(self.pos + 1).is_some_and(|t| matches!(t.tok, Tok::Adverb(_)) && !t.space_before)
    }

    /// Whether `[` directly follows the current token.
    fn bracket_follows(&self) -> bool {
        self.tokens.get(self.pos + 1).is_some_and(|t| t.tok == Tok::LBracket && !t.space_before)
    }

    fn ends_after_current(&self) -> bool {
        matches!(self.tokens.get(self.pos + 1).map(|t| &t.tok), None | Some(Tok::Semi | Tok::RParen | Tok::RBracket | Tok::RBrace))
    }

    /// Bracket arguments after the `[` at token `open`, through `]`. An
    /// empty slot is a hole: `f[1;]`. Empty brackets give no arguments.
    fn bracket_args(&mut self, open: usize) -> Result<Vec<Node>, QError> {
        let open_pos = self.tokens[open].pos;
        let mut args = Vec::new();
        if self.peek() != Some(&Tok::RBracket) {
            loop {
                if matches!(self.peek(), Some(Tok::Semi | Tok::RBracket)) {
                    args.push(Node::new(Expr::Lit(Value::Hole), Span { start: self.here(), end: self.here() }));
                } else {
                    args.push(self.expr()?);
                }
                if self.peek() != Some(&Tok::Semi) {
                    break;
                }
                self.pos += 1;
            }
        }
        self.close(Tok::RBracket, open_pos)?;
        Ok(args)
    }

    fn term(&mut self) -> Result<Node, QError> {
        let start = self.here();
        let mut literal_token = false;
        let mut node = match self.peek() {
            Some(Tok::Lit(value)) => {
                // A number or symbol atom: `/` and `\` cannot modify one.
                literal_token = value.type_code() < 0 && !matches!(value, Value::Char(_));
                self.pos += 1;
                self.node(Expr::Lit(value.clone()), start)
            }
            // `if[c;…]`, `do[n;…]`, `while[c;…]`.
            Some(Tok::Name(name)) if Control::from_name(name).is_some() && self.tokens.get(self.pos + 1).is_some_and(|t| t.tok == Tok::LBracket) => {
                let control = Control::from_name(name).expect("checked");
                self.pos += 2;
                let args = self.bracket_args(self.pos - 1)?;
                if args.first().is_none_or(|a|a.expr==Expr::Lit(Value::Hole)) {
                    return Err(parse_error(start, control.name()));
                }
                self.node(Expr::Control(control, args), start)
            }
            Some(Tok::Name(name)) => { self.pos += 1; self.node(Expr::Name(name.clone()), start) }
            Some(Tok::LParen) => { self.pos += 1; self.parenthesized(start)? }
            Some(Tok::LBrace) => self.lambda()?,
            // `[a;b]` evaluates each in turn, giving the last.
            Some(Tok::LBracket) => {
                self.pos += 1;
                let mut items = Vec::new();
                if self.peek() != Some(&Tok::RBracket) {
                    loop {
                        items.push(if matches!(self.peek(), Some(Tok::Semi | Tok::RBracket)) {
                            Node::new(Expr::Lit(Value::Unit), Span { start: self.here(), end: self.here() })
                        } else {
                            self.expr()?
                        });
                        if self.peek() != Some(&Tok::Semi) { break; }
                        self.pos += 1;
                    }
                }
                self.close(Tok::RBracket, start)?;
                self.node(Expr::Seq(items), start)
            }
            // A verb and a colon, as in `(+:)` or `#:x`, is its unary form.
            Some(Tok::Verb(verb))
                if self.tokens.get(self.pos + 1).is_some_and(|c| c.tok == Tok::Colon && c.pos == self.tokens[self.pos].end)
                    && !self.double_colon_at(self.pos + 1) =>
            {
                let unary = verb.monadic().unwrap_or(*verb);
                self.pos += 2;
                self.node(Expr::Lit(Value::Function(unary)), start)
            }
            /*
             * A verb with an iterator, or with nothing after it, is a value:
             * `+/`, `(+;1;2)`.
             */
            Some(Tok::Verb(verb)) if self.adverb_follows() || self.ends_after_current() || self.bracket_follows() => {
                let builtin = *verb;
                self.pos += 1;
                self.node(Expr::Lit(Value::Function(builtin)), start)
            }
            // `::`, the generic null.
            Some(Tok::Colon) if self.double_colon_at(self.pos) => {
                self.pos += 2;
                self.node(Expr::Lit(Value::Unit), start)
            }
            // `(:)` and the `:` of `@[x;i;:;y]`.
            Some(Tok::Colon) if self.ends_after_current() => {
                self.pos += 1;
                self.node(Expr::Lit(Value::Function(Builtin::Assign)), start)
            }
            // k prefix verbs apply to the whole expression on their right.
            Some(Tok::Verb(verb)) if self.mode == Mode::K && verb.monadic().is_some() => {
                let verb = verb.monadic().expect("checked");
                let token = &self.tokens[self.pos];
                let verb_node = Node::new(Expr::Lit(Value::Function(verb)), Span { start: token.pos, end: token.end });
                self.pos += 1;
                let argument = self.expr()?;
                return Ok(self.node(Expr::Apply(Box::new(verb_node), vec![argument]), start));
            }
            Some(Tok::Verb(Builtin::Subtract)) if self.tokens.get(self.pos + 1).is_some_and(|t| t.space_before) => {
                return Err(parse_error(self.tokens[self.pos].end, " "));
            }
            // A verb with nothing on its left, as in `--1`.
            Some(Tok::Verb(_)) => return Err(self.unexpected()),
            // `'[f;g]` composes functions.
            Some(Tok::Adverb(Adverb::Each))
                if self.tokens.get(self.pos + 1).is_some_and(|t| t.tok == Tok::LBracket && !t.space_before) =>
            {
                self.pos += 2;
                let functions = self.bracket_args(self.pos - 1)?;
                self.node(Expr::Compose(functions), start)
            }
            // An iterator on its own, as in `(/)`.
            Some(Tok::Adverb(adverb)) if self.ends_after_current() => {
                let adverb = *adverb;
                self.pos += 1;
                self.node(Expr::Lit(Value::Iterator(adverb)), start)
            }
            // `'x` signals an error.
            Some(Tok::Adverb(Adverb::Each)) => {
                self.pos += 1;
                let message = self.expr()?;
                return Ok(self.node(Expr::Signal(Box::new(message)), start));
            }
            _ => return Err(self.unexpected()),
        };
        /*
         * Brackets after a term apply it, with or without a space between; an
         * iterator directly after it derives a function.
         */
        while let Some(token) = self.tokens.get(self.pos) {
            match token.tok {
                Tok::LBracket => {
                    self.pos += 1;
                    let args = self.bracket_args(self.pos - 1)?;
                    node = self.node(Expr::Apply(Box::new(node), args), start);
                }
                /*
                 * Over and scan cannot modify a number or symbol atom: `2/3`,
                 * `` `a/b ``. Each can: `0 1'[x;y]` picks from x or y.
                 */
                Tok::Adverb(Adverb::Over | Adverb::Scan) if !token.space_before && literal_token => {
                    return Err(parse_error(token.pos, self.token_text(token)));
                }
                Tok::Adverb(adverb) if !token.space_before => {
                    self.pos += 1;
                    node = self.node(Expr::Derived(adverb, Box::new(node)), start);
                }
                _ => break,
            }
            literal_token = false;
        }
        Ok(node)
    }

    fn lambda(&mut self) -> Result<Node, QError> {
        let start = self.here();
        let open = self.tokens[self.pos].pos;
        self.pos += 1;
        let mut explicit = None;
        let mut parameter_patterns = Vec::new();
        if self.peek() == Some(&Tok::LBracket) {
            self.pos += 1;
            let mut names = Vec::new();
            while self.peek() != Some(&Tok::RBracket) {
                let start = self.here();
                let param = self.expr()?;
                let mut captures = Vec::new();
                pattern_names(&param, &mut captures)?;
                if captures.iter().any(|n| n.contains('.')) { return Err(self.unexpected()); }
                names.push(self.src[start..self.last_end()].to_string());
                parameter_patterns.push(param);
                match self.peek() {
                    Some(Tok::Semi) => self.pos += 1,
                    Some(Tok::RBracket) => {}
                    _ => return Err(self.unexpected()),
                }
            }
            self.pos += 1;
            // A lambda takes at most eight parameters.
            if names.len() > 8 {
                return Err(QError::with_text(ErrorKind::Limit, "params").at(open));
            }
            explicit = Some(names);
        }
        let mut body = Vec::new();
        loop {
            let statement = match self.peek() {
                Some(Tok::Semi | Tok::RBrace) => Statement::Empty,
                None => return Err(parse_error(open, "{")),
                Some(Tok::Colon) if !self.double_colon_at(self.pos) && !self.ends_after_current() => {
                    self.pos += 1;
                    Statement::Return(self.expr()?)
                }
                _ => Statement::Expr(self.expr()?),
            };
            body.push(statement);
            match self.peek() {
                Some(Tok::Semi) => self.pos += 1,
                Some(Tok::RBrace) => break,
                None => return Err(parse_error(open, "{")),
                _ => return Err(self.unexpected()),
            }
        }
        let close = self.tokens[self.pos].end;
        self.pos += 1;
        // Without a parameter list, the highest of x, y and z used sets the rank.
        let params = explicit.unwrap_or_else(|| {
            let mut used = BTreeSet::new();
            for statement in &body { statement_names(statement, &mut used); }
            let rank = if used.contains("z") { 3 } else if used.contains("y") { 2 } else { 1 };
            ["x", "y", "z"][..rank].iter().map(|n| (*n).to_owned()).collect()
        });
        let mut locals: BTreeSet<String> = params.iter().cloned().collect();
        for pattern in &parameter_patterns {
            let mut captures = Vec::new();
            pattern_names(pattern, &mut captures)?;
            locals.extend(captures);
        }
        for statement in &body { statement_assignments(statement, &mut locals); }
        // Short definitions cannot exhaust even the smallest slot pool.
        if close - open > 110 { check_lambda_slots(&body, &params, &locals, self.mode)?; }
        let source = self.src[open..close].to_owned();
        let program = if parameter_patterns.iter().all(|p| matches!(p.expr, Expr::Name(_))) {
            crate::bytecode::Program::compile(&params, &body, self.mode)
        } else { None };
        Ok(self.node(Expr::Lambda(Arc::new(LambdaSyntax { origin: open, script: self.script.clone(), program, params, parameter_patterns, locals, body, source, mode: self.mode })), start))
    }

    fn parenthesized(&mut self, start: usize) -> Result<Node, QError> {
        // `(::)` is the generic null.
        if self.double_colon_at(self.pos) && self.tokens.get(self.pos + 2).is_some_and(|t| t.tok == Tok::RParen) {
            self.pos += 3;
            return Ok(self.node(Expr::Lit(Value::Unit), start));
        }
        if self.peek() == Some(&Tok::RParen) {
            self.pos += 1;
            return Ok(self.node(Expr::Lit(Value::List(Vec::new().into())), start));
        }
        if self.peek() == Some(&Tok::LBracket) {
            return self.table(start);
        }
        // Items separated by `;`, an empty one being a hole: `(1;;3)`.
        let mut items = Vec::new();
        let mut separated = false;
        loop {
            if matches!(self.peek(), Some(Tok::Semi | Tok::RParen)) {
                items.push(Node::new(Expr::Lit(Value::Hole), Span { start: self.here(), end: self.here() }));
            } else {
                items.push(self.expr()?);
            }
            if self.peek() != Some(&Tok::Semi) {
                break;
            }
            separated = true;
            self.pos += 1;
        }
        self.close(Tok::RParen, start)?;
        if separated {
            return Ok(self.node(Expr::List(items), start));
        }
        let mut inner = items.pop().expect("one item");
        // A chain of functions ending in `::` composes them: `(neg abs::)`.
        if let Some(functions) = composition(&inner) {
            return Ok(self.node(Expr::Compose(functions), start));
        }
        // Parentheses keep the span of what they enclose.
        inner.span = Span { start, end: self.last_end() };
        Ok(inner)
    }

    /// Table or dictionary columns, `name:expr` or `expr`, separated by `;`
    /// and ending at `close`. An unnamed column takes the name of the name
    /// it reads, or `x`.
    fn column_definitions(&mut self, close: Tok, open: usize) -> Result<Vec<(String, Node)>, QError> {
        let mut columns = Vec::new();
        if self.peek() == Some(&close) {
            self.pos += 1;
            return Ok(columns);
        }
        loop {
            let column = match (self.peek(), self.tokens.get(self.pos + 1)) {
                (Some(Tok::Name(name)), Some(colon)) if colon.tok == Tok::Colon && !self.double_colon_at(self.pos + 1) => {
                    self.pos += 2;
                    (name.clone(), self.expr()?)
                }
                _ => {
                    let node = self.expr()?;
                    let name = match &node.expr { Expr::Name(n) => n.rsplit('.').next().unwrap_or(n).to_owned(), _ => "x".to_owned() };
                    (name, node)
                }
            };
            columns.push(column);
            match self.peek() {
                Some(Tok::Semi) => self.pos += 1,
                Some(tok) if *tok == close => { self.pos += 1; return Ok(columns); }
                None => return Err(parse_error(open, "(")),
                _ => return Err(self.unexpected()),
            }
        }
    }

    fn table(&mut self, start: usize) -> Result<Node, QError> {
        self.pos += 1;
        let mut keys = self.column_definitions(Tok::RBracket, start)?;
        let mut values = self.column_definitions(Tok::RParen, start)?;
        // Repeated names become `a`, `a1`, `a2`, ...
        let mut seen = BTreeSet::new();
        for (name, _) in keys.iter_mut().chain(values.iter_mut()) {
            let mut unique = name.clone();
            let mut n = 0;
            while !seen.insert(unique.clone()) {
                n += 1;
                unique = format!("{name}{n}");
            }
            *name = unique;
        }
        Ok(self.node(Expr::Table { keys, values }, start))
    }

    /// `select[n;<c] distinct cols by grp from t where c1, c2`,
    /// `exec ...`, `update ...`, or `delete ...`.
    /// The query extends to the end of the enclosing expression.
    fn query(&mut self, verb: QueryVerb) -> Result<Node, QError> {
        let keyword_pos = self.here();
        self.pos += 1;
        let mut limit = None;
        let mut order = None;
        // `select[n]`, `select[-n]`, `select[start count]`, `select[<c]`, `select[n;>c]`.
        if verb == QueryVerb::Select && self.peek() == Some(&Tok::LBracket) {
            let open_pos = self.here();
            self.pos += 1;
            let bracket_start = self.pos;
            let mut depth = 0usize;
            while let Some(token) = self.tokens.get(self.pos) {
                match token.tok {
                    Tok::LParen | Tok::LBracket | Tok::LBrace => depth += 1,
                    Tok::RBracket if depth == 0 => break,
                    Tok::RParen | Tok::RBracket | Tok::RBrace => depth -= 1,
                    _ => {}
                }
                self.pos += 1;
            }
            if self.peek() != Some(&Tok::RBracket) {
                return Err(parse_error(open_pos, "["));
            }
            let inner = &self.tokens[bracket_start..self.pos];
            self.pos += 1;
            let parts = split_semis(inner);
            let parse_order = |part: &[Token]| -> Option<(bool, String)> {
                match part {
                    [Token { tok: Tok::Verb(Builtin::Less), .. }, Token { tok: Tok::Name(col), .. }] => Some((true, col.clone())),
                    [Token { tok: Tok::Verb(Builtin::Greater), .. }, Token { tok: Tok::Name(col), .. }] => Some((false, col.clone())),
                    _ => None,
                }
            };
            match parts.as_slice() {
                [only] if !only.is_empty() => {
                    if let Some(ord) = parse_order(only) {
                        order = Some(ord);
                    } else {
                        limit = Some(Box::new(self.sub_expr(only, open_pos)?));
                    }
                }
                [first, second] if first.is_empty() && !second.is_empty() => {
                    order = Some(parse_order(second).ok_or_else(|| parse_error(second[0].pos, "select"))?);
                }
                [first, second] if !first.is_empty() && !second.is_empty() => {
                    limit = Some(Box::new(self.sub_expr(first, open_pos)?));
                    order = Some(parse_order(second).ok_or_else(|| parse_error(second[0].pos, "select"))?);
                }
                _ => return Err(parse_error(open_pos, "[")),
            }
        }
        let start = self.pos;
        let mut depth = 0usize;
        let mut by_pos = None;
        let mut from = None;
        let mut filter = None;
        while let Some(token) = self.tokens.get(self.pos) {
            match &token.tok {
                Tok::LParen | Tok::LBracket | Tok::LBrace => depth += 1,
                Tok::RParen | Tok::RBracket | Tok::RBrace | Tok::Semi if depth == 0 => break,
                Tok::RParen | Tok::RBracket | Tok::RBrace => depth -= 1,
                Tok::Name(n) if depth == 0 && n == "by" && from.is_none() && by_pos.is_none() => by_pos = Some(self.pos),
                Tok::Name(n) if depth == 0 && n == "from" && from.is_none() => from = Some(self.pos),
                Tok::Name(n) if depth == 0 && n == "where" && from.is_some() && filter.is_none() => filter = Some(self.pos),
                _ => {}
            }
            self.pos += 1;
        }
        let stop = self.pos;
        // A query with no `from`, such as `select:1`, reports the `from`.
        let from = from.ok_or_else(|| parse_error(keyword_pos, "from"))?;
        if verb == QueryVerb::Delete && let Some(bp) = by_pos {
            return Err(parse_error(bp, "by"));
        }
        let source_end = filter.unwrap_or(stop);
        let col_end = by_pos.unwrap_or(from);
        let mut col_tokens = &self.tokens[start..col_end];
        let mut distinct = false;
        /*
         * `select distinct ... from t` (only when there is no `by` clause;
         * with `by`, `distinct` is a normal unary function on the column).
         */
        if verb == QueryVerb::Select
            && by_pos.is_none()
            && let Some(Token { tok: Tok::Name(word), .. }) = col_tokens.first()
            && word == "distinct"
            && !matches!(col_tokens.get(1).map(|t| &t.tok), Some(Tok::Colon))
        {
            distinct = true;
            col_tokens = &col_tokens[1..];
        }
        let columns = split_commas(col_tokens)
            .into_iter()
            .map(|part| self.sub_column(part))
            .collect::<Result<Vec<_>, _>>()?;
        let by = match by_pos {
            Some(bp) => split_commas(&self.tokens[bp + 1..from])
                .into_iter()
                .map(|part| self.sub_column(part))
                .collect::<Result<Vec<_>, _>>()?,
            None => Vec::new(),
        };
        let source = self.sub_expr(&self.tokens[from + 1..source_end], self.tokens[from].pos)?;
        let filters = match filter {
            Some(w) => split_commas(&self.tokens[w + 1..stop])
                .into_iter()
                .map(|part| self.sub_expr(part, self.tokens[w].pos))
                .collect::<Result<Vec<_>, _>>()?,
            None => Vec::new(),
        };
        if verb == QueryVerb::Delete && !columns.is_empty() && !filters.is_empty() {
            return Err(QError::new(ErrorKind::Nyi).at(keyword_pos));
        }
        Ok(self.node(Expr::Query(Query { verb, distinct, limit, order, columns, by, source: Box::new(source), filters }), keyword_pos))
    }

    fn sub_expr(&self, tokens: &[Token], fallback: usize) -> Result<Node, QError> {
        let end = tokens.last().map_or(fallback, |t| t.end);
        let mut parser = Parser::new(tokens, end, self.mode, self.src);
        parser.script.clone_from(&self.script);
        let node = parser.expr()?;
        if parser.pos != tokens.len() {
            return Err(parser.unexpected());
        }
        Ok(node)
    }

    fn sub_column(&self, tokens: &[Token]) -> Result<(Option<String>, Node), QError> {
        if let [Token { tok: Tok::Name(name), .. }, Token { tok: Tok::Colon, pos, end, .. }, rest @ ..] = tokens
            && !matches!(rest.first(), Some(Token { tok: Tok::Colon, pos: next, .. }) if next == end)
        {
            return Ok((Some(name.clone()), query_phrase(self.sub_expr(rest, *pos)?)));
        }
        let fallback = tokens.first().map_or(self.end, |t| t.pos);
        let node = self.sub_expr(tokens, fallback)?;
        Ok((None, query_phrase(node)))
    }
}

/// A qSQL evaluation list applies its head to the evaluated arguments. The
/// apostrophe character in a projection tree is data. Only the ordinary q
/// evaluator (including a lambda called from a query) interprets it as signal.
pub(crate) fn query_phrase(node: Node) -> Node {
    match node.expr {
        Expr::Signal(message) => {
            let head = Node::new(Expr::Lit(Value::Char(b'\'')), node.span);
            Node::new(Expr::Apply(Box::new(head), vec![*message]), node.span)
        }
        _ => node,
    }
}

/// Implicit column name for an unnamed query phrase, matching q:
/// bare names (excluding virtual `i` and builtins), unary calls, right-data
/// dyads (`wavg`, `xbar`, `#`, moving windows), and left-operand arithmetic
/// (`p+1` -> `p`, `2*p` -> `x`, comparisons -> `x`).
pub fn inferred_name(node: &Node) -> Option<String> {
    match &node.expr {
        Expr::Name(n) | Expr::BoundName(n) => {
            if n == "i" || Builtin::from_name(n).is_some() {
                None
            } else if !n.starts_with('.') && let Some(part) = n.rsplit('.').next() {
                Some(part.to_owned())
            } else {
                Some(n.clone())
            }
        }
        Expr::Apply(callable, args) => match args.as_slice() {
            [only] => inferred_name(only),
            [lhs, rhs] => {
                if matches!(&callable.expr, Expr::Name(n) if KEYWORD_ITERATORS.iter().any(|(k, _)| *k == n)) {
                    return inferred_name(rhs);
                }
                let op = match &callable.expr {
                    Expr::Lit(Value::Function(b)) => Some(*b),
                    Expr::Name(n) => Builtin::from_name(n),
                    _ => None,
                };
                match op {
                    Some(
                        Builtin::Wavg | Builtin::Wsum | Builtin::Xbar | Builtin::Cov | Builtin::Scov | Builtin::Cor
                        | Builtin::Msum | Builtin::Mavg | Builtin::Mmin | Builtin::Mmax | Builtin::Mcount | Builtin::Mdev
                        | Builtin::Ema | Builtin::Take | Builtin::Drop | Builtin::Cut | Builtin::Sublist | Builtin::Rotate
                        | Builtin::Xprev | Builtin::Xrank | Builtin::Fill | Builtin::Cast
                    ) => inferred_name(rhs),
                    Some(
                        Builtin::Add | Builtin::Subtract | Builtin::Multiply | Builtin::Divide
                        | Builtin::Div | Builtin::Mod | Builtin::Xexp | Builtin::Xlog
                        | Builtin::And | Builtin::Or
                    ) => inferred_name(lhs),
                    Some(_) => None,
                    None => inferred_name(lhs),
                }
            }
            _ => args.iter().find_map(inferred_name),
        },
        Expr::List(items) => items.iter().find_map(inferred_name),
        Expr::Assign(name, _) => Some(name.clone()),
        _ => None,
    }
}

/// Resolve and disambiguate column names for a query phrase list (`x`, `x1`, `a`, `a1`, ...).
pub fn resolve_query_names(cols: &[(Option<String>, Node)]) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::with_capacity(cols.len());
    for (explicit, node) in cols {
        let base = explicit.clone().or_else(|| inferred_name(node)).unwrap_or_else(|| "x".to_owned());
        let mut unique = base.clone();
        let mut n = 0usize;
        while !seen.insert(unique.clone()) {
            n += 1;
            unique = format!("{base}{n}");
        }
        out.push(unique);
    }
    out
}

fn split_semis(tokens: &[Token]) -> Vec<&[Token]> {
    if tokens.is_empty() {
        return Vec::new();
    }
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0;
    for (i, token) in tokens.iter().enumerate() {
        match token.tok {
            Tok::LParen | Tok::LBracket | Tok::LBrace => depth += 1,
            Tok::RParen | Tok::RBracket | Tok::RBrace => depth = depth.saturating_sub(1),
            Tok::Semi if depth == 0 => {
                parts.push(&tokens[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(&tokens[start..]);
    parts
}

/// The functions of `f g … ::` applied by juxtaposition, outermost first.
fn composition(node: &Node) -> Option<Vec<Node>> {
    let mut functions = Vec::new();
    let mut at = node;
    loop {
        match &at.expr {
            Expr::Apply(f, args) if args.len() == 1 => {
                functions.push((**f).clone());
                at = &args[0];
            }
            Expr::Lit(Value::Unit) if !functions.is_empty() => return Some(functions),
            _ => return None,
        }
    }
}

fn split_commas(tokens: &[Token]) -> Vec<&[Token]> {
    if tokens.is_empty() {
        return Vec::new();
    }
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0;
    for (i, token) in tokens.iter().enumerate() {
        match token.tok {
            Tok::LParen | Tok::LBracket | Tok::LBrace => depth += 1,
            Tok::RParen | Tok::RBracket | Tok::RBrace => depth = depth.saturating_sub(1),
            Tok::Verb(Builtin::Join) if depth == 0 => {
                parts.push(&tokens[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(&tokens[start..]);
    parts
}

/// Parse a complete q program: one or more `;`-separated expressions.
pub fn parse(source: &str) -> Result<Node, QError> {
    parse_in(source, Mode::Q)
}

/// Parse a complete program in the given language mode.
pub fn parse_in(source: &str, mode: Mode) -> Result<Node, QError> {
    parse_at(source, mode, None)
}

pub(crate) fn parse_at(source: &str, mode: Mode, script: Option<(Arc<std::path::Path>, usize)>) -> Result<Node, QError> {
    let tokens = Lexer { src: source.as_bytes(), i: 0, tokens: Vec::new(), mode }.run()?;
    let mut parser = Parser::new(&tokens, source.len(), mode, source);
    parser.script = script;
    let node = parser.sequence()?;
    if parser.pos != tokens.len() {
        return Err(parser.unexpected());
    }
    Ok(node)
}

/// Parse lambda source such as `{x+y}`, as received over IPC.
pub fn parse_lambda(source: &str, mode: Mode) -> Result<Arc<LambdaSyntax>, QError> {
    match parse_in(source, mode)?.expr {
        Expr::Lambda(syntax) => Ok(syntax),
        _ => Err(QError::new(ErrorKind::Parse)),
    }
}

/// A value inside a parse tree: a symbol is a name there, so a symbol
/// constant is enlisted (`` ,`a ``), as is a symbol list (`` ,`a`b ``); a
/// hole retains the projection opcode, distinct from an explicit generic null.
fn quote(value: &Value) -> Value {
    match value {
        Value::Symbol(s) => Value::Vector(Column::Symbols(vec![*s].into())),
        Value::Vector(Column::Symbols(_)) => Value::List(vec![value.clone()].into()),
        value => value.clone(),
    }
}

/// q's parse tree of a node, as `parse` returns it: an application is a
/// general list of the function and its arguments (`(+;1;2)`), a name is
/// a symbol (a q keyword its value), a constant symbol is enlisted, a list
/// is `(enlist;…)`, a sequence `(";";…)`, a return `(":";x)`, a signal
/// `("'";x)`, and `if`, `do` and `while` are symbols. Lambdas bind to
/// `namespace`.
pub fn tree(node: &Node, namespace: &str) -> Value {
    let symbol = |s: &str| Value::Symbol(Sym::from_name_key(s));
    let all = |nodes: &[Node]| -> Vec<Value> { nodes.iter().map(|n| tree(n, namespace)).collect() };
    let list = |head: Value, rest: Vec<Value>| Value::List(std::iter::once(head).chain(rest).collect());
    match &node.expr {
        Expr::Lit(value) => quote(value),
        Expr::BoundName(name) => symbol(name),
        Expr::Name(name) if name == ".Q.en" => crate::ops::q_helpers::constant(name).expect("registered q helper"),
        Expr::Name(name) => keyword_function(name)
            .or_else(|| Builtin::from_name(name).map(Value::Function))
            .unwrap_or_else(|| symbol(name)),
        Expr::PatternAssign(pattern, value) => list(Value::Function(Builtin::Assign), vec![tree(pattern, namespace), tree(value, namespace)]),
        Expr::Assign(name, value) => list(Value::Function(Builtin::Assign), vec![symbol(name), tree(value, namespace)]),
        Expr::View(name, value, _) => list(Value::Unit, vec![symbol(name), tree(value, namespace)]),
        Expr::Apply(f, args) => list(tree(f, namespace), all(args)),
        Expr::List(items) => list(Value::Function(Builtin::Enlist), all(items)),
        Expr::Seq(items) => list(Value::Char(b';'), all(items)),
        Expr::Signal(message) => list(Value::Char(b'\''), vec![tree(message, namespace)]),
        Expr::Return(value) => list(Value::Char(b':'), vec![tree(value, namespace)]),
        Expr::Control(control, args) => list(symbol(control.name()), all(args)),
        Expr::Lambda(syntax) => Value::Lambda(Arc::new(Lambda { syntax: Arc::clone(syntax), namespace: namespace.to_owned() })),
        Expr::Derived(adverb, f) => Value::List((vec![Value::Iterator(*adverb), tree(f, namespace)]).into()),
        Expr::Compose(functions) => list(Value::Iterator(Adverb::Each), all(functions)),
        Expr::Amend(name, indices, op, value, global) => {
            if *global {
                return list(Value::Function(Builtin::Dot),vec![quote(&symbol(name)),Value::List(all(indices).into()),Value::Function(op.unwrap_or(Builtin::Assign)),tree(value,namespace)]);
            }
            let target = if indices.is_empty() { symbol(name) } else { list(symbol(name), all(indices)) };
            let verb = op.map_or(Value::Function(Builtin::Assign), |op| Value::Function(op.monadic().unwrap_or(op)));
            list(verb, vec![target, tree(value, namespace)])
        }
        Expr::Table { keys, values } => {
            // `([]a:1 2)` is `flip `a!enlist 1 2`; keys alone are a dictionary.
            let dictionary = |columns: &[(String, Node)]| {
                let names = Value::Vector(Column::Symbols(columns.iter().map(|(n, _)| Sym::from_name_key(n)).collect()));
                list(Value::Function(Builtin::Dict), vec![quote(&names), list(Value::Function(Builtin::Enlist), columns.iter().map(|(_, n)| tree(n, namespace)).collect())])
            };
            let table = |columns: &[(String, Node)]| list(Value::Function(Builtin::Flip), vec![dictionary(columns)]);
            match (keys.is_empty(), values.is_empty()) {
                (_, true) => dictionary(keys),
                (true, false) => table(values),
                (false, false) => list(Value::Function(Builtin::Dict), vec![table(keys), table(values)]),
            }
        }
        Expr::Query(query) => {
            /*
             * The functional form: `?[t;c;b;a]` (plus optional `n`, `g`), or `![t;c;b;a]`
             * for update/delete. Arguments are evaluated before the call, so where
             * clauses and unnamed exec/by trees are quoted.
             */
            let constant = |value: Value| match value {
                Value::Symbol(_) | Value::List(_) => Value::List(vec![value].into()),
                value => value,
            };
            let filters = match query.filters.is_empty() {
                true => Value::List(Vec::new().into()),
                false => constant(Value::List(query.filters.iter().map(|f| tree(f, namespace)).collect())),
            };
            let dictionary = |cols: &[(Option<String>, Node)]| -> Value {
                if cols.is_empty() {
                    return Value::List(Vec::new().into());
                }
                let names = resolve_query_names(cols);
                let values: Vec<Value> = cols.iter().map(|(_, n)| tree(n, namespace)).collect();
                Value::Dict(Arc::new(crate::value::Dict::new(
                    Value::Vector(Column::Symbols(names.iter().map(|n| Sym::from_name_key(n)).collect())),
                    Value::from_items(values),
                ).expect("one value per name")))
            };
            let source = tree(&query.source, namespace);
            match query.verb {
                QueryVerb::Delete => {
                    let names: Vec<Sym> = query.columns.iter().map(|(n, node)| {
                        let s = n.clone().or_else(|| match &node.expr { Expr::Name(name) => Some(name.clone()), _ => None }).unwrap_or_default();
                        Sym::from_name_key(&s)
                    }).collect();
                    let col_val = Value::Vector(Column::Symbols(names.into()));
                    let col_arg = if col_val.count() == 0 { col_val } else { quote(&col_val) };
                    list(Value::Function(Builtin::Dict), vec![source, filters, Value::Bool(false), col_arg])
                }
                QueryVerb::Update => {
                    let by = if query.by.is_empty() { Value::Bool(false) } else { dictionary(&query.by) };
                    let columns = dictionary(&query.columns);
                    list(Value::Function(Builtin::Dict), vec![source, filters, by, columns])
                }
                QueryVerb::Exec => {
                    let by = if query.by.is_empty() {
                        Value::List(Vec::new().into())
                    } else if query.by.len() == 1 && query.by[0].0.is_none() {
                        constant(tree(&query.by[0].1, namespace))
                    } else {
                        dictionary(&query.by)
                    };
                    let columns = if query.columns.is_empty() {
                        Value::List(Vec::new().into())
                    } else if query.columns.len() == 1 && query.columns[0].0.is_none() {
                        constant(tree(&query.columns[0].1, namespace))
                    } else {
                        dictionary(&query.columns)
                    };
                    list(Value::Function(Builtin::Find), vec![source, filters, by, columns])
                }
                QueryVerb::Select => {
                    let by = if query.distinct {
                        Value::Bool(true)
                    } else if query.by.is_empty() {
                        Value::Bool(false)
                    } else {
                        dictionary(&query.by)
                    };
                    let columns = dictionary(&query.columns);
                    let mut args = vec![source, filters, by, columns];
                    if query.limit.is_some() || query.order.is_some() {
                        let limit_tree = match &query.limit {
                            Some(n) => tree(n, namespace),
                            None => Value::Long(i64::MAX),
                        };
                        args.push(limit_tree);
                    }
                    if let Some((asc, col)) = &query.order {
                        let op = Value::Function(if *asc { Builtin::Iasc } else { Builtin::Idesc });
                        args.push(constant(Value::List(vec![op, symbol(col)].into())));
                    }
                    list(Value::Function(Builtin::Find), args)
                }
            }
        }
    }
}

/// A parse tree with each node's source range.
#[derive(Clone, Debug, PartialEq)]
pub struct Positioned {
    /// The node's parse tree, as [`tree`] gives it.
    pub tree: Value,
    pub span: Span,
    /// The nodes it is built from, in source order.
    pub children: Vec<Positioned>,
}

/// The positioned parse tree of `source`.
pub fn positioned(source: &str, mode: Mode) -> Result<Positioned, QError> {
    Ok(position(&parse_in(source, mode)?))
}

fn position(node: &Node) -> Positioned {
    let nodes: Vec<&Node> = match &node.expr {
        Expr::PatternAssign(pattern, rhs) => vec![pattern, rhs],
        Expr::Lit(_) | Expr::Name(_) | Expr::BoundName(_) | Expr::Lambda(_) => Vec::new(),
        Expr::Assign(_, value) | Expr::View(_, value, _) | Expr::Signal(value) | Expr::Return(value) | Expr::Derived(_, value) => vec![value],
        Expr::Apply(f, args) => std::iter::once(&**f).chain(args).collect(),
        Expr::List(items) | Expr::Seq(items) | Expr::Compose(items) | Expr::Control(_, items) => items.iter().collect(),
        Expr::Amend(_, indices, _, value,_) => indices.iter().chain(std::iter::once(&**value)).collect(),
        Expr::Table { keys, values } => keys.iter().chain(values).map(|(_, n)| n).collect(),
        Expr::Query(query) => query.limit.as_deref().into_iter()
            .chain(query.columns.iter().map(|(_, n)| n))
            .chain(query.by.iter().map(|(_, n)| n))
            .chain(std::iter::once(&*query.source))
            .chain(&query.filters)
            .collect(),
    };
    let mut children: Vec<Positioned> = nodes.into_iter().map(position).collect();
    children.sort_by_key(|c| c.span.start);
    Positioned { tree: tree(node, "."), span: node.span, children }
}

/// Read a parse tree back as a node, for `eval`: the inverse of [`tree`].
/// A general list applies its first item to the rest, unless the first is
/// data (`(1;2)` is the list `1 2`); a one-item list is a constant; a
/// symbol is a name.
pub fn from_tree(tree: &Value) -> Result<Node, QError> {
    let node = |expr| Node::new(expr, Span::default());
    let name = |value: &Value| match value {
        Value::Symbol(s) => Some(s.name_key().into_owned()),
        _ => None,
    };
    // An assignment target: `` `a `` or `` (`a;i;j) ``.
    let target = |value: &Value| -> Option<(String, Vec<Node>)> {
        match value {
            Value::Symbol(s) => Some((s.name_key().into_owned(), Vec::new())),
            Value::List(items) => {
                let first = name(items.first()?)?;
                let indices = items[1..].iter().map(from_tree).collect::<Result<_, _>>().ok()?;
                Some((first, indices))
            }
            _ => None,
        }
    };
    Ok(match tree {
        Value::Symbol(s) => {
            let name = s.name_key();
            if !name.starts_with('.') && (Builtin::from_name(&name).is_some() || keyword_function(&name).is_some()) {
                node(Expr::BoundName(name.into_owned()))
            } else {
                node(Expr::Name(name.into_owned()))
            }
        }
        Value::List(items) if items.is_empty() => node(Expr::Lit(Value::List(Vec::new().into()))),
        Value::List(items) if items.len() == 1 => node(Expr::Lit(items[0].clone())),
        // A one-symbol list is the symbol itself, quoted.
        Value::Vector(Column::Symbols(symbols)) if symbols.len() == 1 => node(Expr::Lit(Value::Symbol(symbols[0]))),
        Value::List(items) => {
            let (head, rest) = (&items[0], &items[1..]);
            let all = || rest.iter().map(from_tree).collect::<Result<Vec<_>, _>>();
            let pair = |value: &Value| -> Option<(String, Vec<Node>)> { if rest.len() == 2 { target(value) } else { None } };
            let control = match head {
                Value::Symbol(s) => s.as_utf8().and_then(Control::from_name),
                _ => None,
            };
            if let Some(control) = control {
                node(Expr::Control(control, all()?))
            } else if matches!(head, Value::Char(b';')) {
                node(Expr::Seq(all()?))
            } else if matches!(head, Value::Char(b'\'')) && rest.len() == 1 {
                node(Expr::Signal(Box::new(from_tree(&rest[0])?)))
            } else if matches!(head, Value::Char(b':')) && rest.len() == 1 {
                node(Expr::Return(Box::new(from_tree(&rest[0])?)))
            } else if let (Value::Function(Builtin::Assign), Some((n, indices))) = (head, pair(&rest[0])) {
                let value = Box::new(from_tree(&rest[1])?);
                if indices.is_empty() { node(Expr::Assign(n, value)) } else { node(Expr::Amend(n, indices, None, value,false)) }
            } else if matches!(head, Value::Function(Builtin::Assign)) && rest.len() == 2 {
                node(Expr::PatternAssign(Box::new(from_tree(&rest[0])?), Box::new(from_tree(&rest[1])?)))
            } else if let (Value::Function(verb), Some((n, indices))) = (head, pair(&rest[0]))
                && let Some(op) = verb.dyadic()
            {
                // `(+:;`a;1)` is `a+:1`.
                node(Expr::Amend(n, indices, Some(op), Box::new(from_tree(&rest[1])?),false))
            } else if let (Value::Unit, true, Some(n)) = (head, rest.len() == 2, name(&rest[0])) {
                node(Expr::View(n, Box::new(from_tree(&rest[1])?), None))
            } else if let Value::Iterator(adverb) = head {
                // `(/;+)` derives `+/`, and `(';f;g)` composes.
                match rest {
                    [f] => node(Expr::Derived(*adverb, Box::new(from_tree(f)?))),
                    _ if *adverb == Adverb::Each => node(Expr::Compose(all()?)),
                    _ => return Err(QError::new(ErrorKind::Rank)),
                }
            } else if !matches!(head, Value::Symbol(_) | Value::List(_)) && head.type_code() < 100 && head.list_count().is_none() {
                // Data first: the items are a list.
                node(Expr::List(items.iter().map(from_tree).collect::<Result<_, _>>()?))
            } else {
                let f = from_tree(head)?;
                node(Expr::Apply(Box::new(f), all()?))
            }
        }
        value => node(Expr::Lit(value.clone())),
    })
}

/// q's tokens of `source`, as `-4!` gives them: every lexical unit as
/// written, with blanks and comments as tokens of their own. Each number
/// of a vector is its own token.
pub fn tokens(source: &str) -> Result<Vec<Span>, QError> {
    let bytes = source.as_bytes();
    let mut spans = Vec::new();
    let mut depth: Vec<u8> = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let start = i;
        let b = bytes[i];
        let previous_noun = spans.last().is_some_and(|s: &Span| {
            let last = bytes[s.end - 1];
            last.is_ascii_alphanumeric() || matches!(last, b')' | b']' | b'}' | b'"' | b'_' | b'.')
        });
        i = match b {
            b' ' | b'\t' | b'\r' | b'\n' => {
                let mut j = i;
                while j < bytes.len() && matches!(bytes[j], b' ' | b'\t' | b'\r' | b'\n') { j += 1; }
                // A blank and the comment after it are one token.
                if j < bytes.len() && bytes[j] == b'/' {
                    while j < bytes.len() && bytes[j] != b'\n' { j += 1; }
                }
                j
            }
            b'/' if start == 0 => bytes[i..].iter().position(|&c| c == b'\n').map_or(bytes.len(), |n| i + n),
            b'"' => {
                let mut j = i + 1;
                while j < bytes.len() && bytes[j] != b'"' { j += if bytes[j] == b'\\' { 2 } else { 1 }; }
                (j + 1).min(bytes.len())
            }
            b'`' => {
                let mut j = i;
                while j < bytes.len() && bytes[j] == b'`' {
                    j += 1;
                    while j < bytes.len() && (is_name_char(bytes[j]) || bytes[j] == b':' || bytes[j] == b'/') { j += 1; }
                }
                j
            }
            b'0'..=b'9' => word_end(bytes, i),
            b'-' | b'.' if bytes.get(i + 1).is_some_and(u8::is_ascii_digit) && (b == b'.' || !previous_noun || bytes.get(i.wrapping_sub(1)) == Some(&b' ')) => word_end(bytes, i + 1),
            b if b.is_ascii_alphabetic() || b == b'.' => {
                let mut j = i;
                while j < bytes.len() && is_name_char(bytes[j]) { j += 1; }
                j
            }
            b'(' | b'[' | b'{' => {
                depth.push(b);
                i + 1
            }
            b')' | b']' | b'}' => {
                let open = match b { b')' => b'(', b']' => b'[', _ => b'{' };
                if depth.pop() != Some(open) {
                    return Err(parse_error(i, &source[i..i + 1]));
                }
                i + 1
            }
            b'\'' | b'/' | b'\\' if bytes.get(i + 1) == Some(&b':') => i + 2,
            b'<' | b'>' if matches!(bytes.get(i + 1), Some(b'=' | b'>')) => i + 2,
            _ => i + source[i..].chars().next().map_or(1, char::len_utf8),
        };
        spans.push(Span { start, end: i });
    }
    Ok(spans)
}

fn word_end(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'.' || (bytes[i] == b':' && bytes.get(i + 1).is_some_and(u8::is_ascii_digit))) {
        i += 1;
    }
    i
}

/// Visit the nodes of an expression, not entering nested lambdas.
pub(crate) fn each_node(node: &Node, visit: &mut impl FnMut(&Node)) {
    walk(node, true, visit);
}

fn walk(node: &Node, query_columns: bool, visit: &mut impl FnMut(&Node)) {
    visit(node);
    match &node.expr {
        Expr::PatternAssign(pattern, rhs) => { walk(pattern, query_columns, visit); walk(rhs, query_columns, visit); }
        Expr::Lit(_) | Expr::Name(_) | Expr::BoundName(_) | Expr::Lambda(_) => {}
        Expr::Assign(_, rhs) | Expr::View(_, rhs, _) | Expr::Derived(_, rhs) | Expr::Signal(rhs) | Expr::Return(rhs) => walk(rhs, query_columns, visit),
        Expr::Compose(items) | Expr::List(items) | Expr::Seq(items) | Expr::Control(_, items) => {
            for item in items { walk(item, query_columns, visit); }
        }
        Expr::Amend(_, indices, _, rhs,_) => {
            for index in indices { walk(index, query_columns, visit); }
            walk(rhs, query_columns, visit);
        }
        Expr::Apply(callable, args) => {
            walk(callable, query_columns, visit);
            for arg in args { walk(arg, query_columns, visit); }
        }
        Expr::Table { keys, values } => {
            for (_, column) in keys.iter().chain(values) { walk(column, query_columns, visit); }
        }
        Expr::Query(query) => {
            if let Some(limit) = &query.limit { walk(limit, query_columns, visit); }
            walk(&query.source, query_columns, visit);
            if !query_columns { return; }
            for (_, column) in &query.columns { walk(column, query_columns, visit); }
            for (_, group) in &query.by { walk(group, query_columns, visit); }
            for filter in &query.filters { walk(filter, query_columns, visit); }
        }
    }
}

fn statement_node(statement: &Statement) -> Option<&Node> {
    match statement {
        Statement::Expr(node) | Statement::Return(node) => Some(node),
        Statement::Empty => None,
    }
}

/// q 4.1 shares 239 slots between referenced globals, locals and pooled
/// literals. Parameters and inline constants have separate encodings.
fn check_lambda_slots(body: &[Statement], params: &[String], locals: &BTreeSet<String>, mode: Mode) -> Result<(), QError> {
    let nlocals = locals.iter().filter(|n| !params.contains(n)).count();
    if nlocals > 110 { return Err(QError::from_text("locals")); }
    let mut globals = BTreeSet::new();
    let mut constants = Vec::new();
    for node in body.iter().filter_map(statement_node) {
        /*
         * A query compiles its column references to symbol constants. A
         * pattern has its own capture layout. Count ordinary expressions
         * separately so their names do not get misclassified.
         */
        let mut special = false;
        each_node(node, &mut |n| special |= matches!(n.expr, Expr::Query(_) | Expr::PatternAssign(..)));
        if special { continue; }
        each_node(node, &mut |n| match &n.expr {
            Expr::Name(name) | Expr::View(name, _, _) | Expr::Amend(name, ..) | Expr::Assign(name, _)
                if !locals.contains(name) && name != ".z.s"
                    && !(mode == Mode::Q && Builtin::from_name(name).is_some()) => {
                if globals.len() <= 110 { globals.insert(name.clone()); }
            }
            Expr::Lit(v) if constants.len() < 240 => {
                let inline = matches!(v, Value::Long(0 | 1) | Value::Unit | Value::Hole | Value::Function(_))
                    || matches!(v, Value::Symbol(s) if s.is_empty())
                    || matches!(v, Value::List(items) if items.is_empty());
                if !inline && !constants.iter().any(|c: &Value| c.type_code() == v.type_code() && crate::ops::matches(c, v)) {
                    constants.push(v.clone());
                }
            }
            _ => {}
        });
    }
    if globals.len() > 110 { return Err(QError::from_text("globals")); }
    if globals.len() + nlocals + constants.len() > 239 { return Err(crate::ops::limit()); }
    Ok(())
}

fn statement_names(statement: &Statement, out: &mut BTreeSet<String>) {
    if let Some(node) = statement_node(statement) {
        /*
         * The projection, grouping and predicates are qSQL column expressions.
         * Only the source and limit belong to the enclosing lambda.
         */
        walk(node, false, &mut |n| if let Expr::Name(name) | Expr::BoundName(name) = &n.expr { out.insert(name.clone()); });
    }
}

pub(crate) fn pattern_names(pattern: &Node, names: &mut Vec<String>) -> Result<(), QError> {
    match &pattern.expr {
        Expr::Name(name) | Expr::Assign(name, _) => names.push(name.clone()),
        Expr::List(nodes) => { for p in nodes { pattern_names(p,names)?; } }
        Expr::Table { keys, values } if values.is_empty() => { for (_,p) in keys { pattern_names(p,names)?; } }
        Expr::Lit(Value::Hole) => {},
        _ => return Err(QError::new(ErrorKind::Type)),
    }
    Ok(())
}

fn statement_assignments(statement: &Statement, out: &mut BTreeSet<String>) {
    if let Some(node) = statement_node(statement) {
        each_node(node, &mut |n| match &n.expr {
            Expr::Assign(name, _) if !name.contains('.') => { out.insert(name.clone()); }
            Expr::PatternAssign(p, _) => {
                let mut names = Vec::new();
                if pattern_names(p,&mut names).is_ok() { out.extend(names.into_iter().filter(|n| !n.contains('.'))); }
            }
            _ => {}
        });
    }
}

/// Names an expression reads, not entering nested lambdas. The target of
/// an amend such as `a+:1` or `a[i]:v` is read too.
pub fn names_in(node: &Node) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    each_node(node, &mut |n| match &n.expr {
        Expr::Name(name) | Expr::Amend(name, ..) => { out.insert(name.clone()); }
        _ => {}
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lit(v: Value) -> Node { Node::lit(v) }

    fn apply(f: Node, args: Vec<Node>) -> Node {
        Node::lit(Value::Unit).with(Expr::Apply(Box::new(f), args))
    }

    impl Node {
        fn with(mut self, expr: Expr) -> Node {
            self.expr = expr;
            self
        }
    }

    #[test]
    fn horizontal_spacing_preserves_words_line_boundaries_and_token_ranges() {
        for n in [1, 2, 7, 8, 15, 16, 17, 127, 4096] {
            for blank in [" ", "\t", "\t  "] {
                let gap = blank.repeat(n);
                let source = format!("1{gap}-2{gap}0b{gap}/ comment\n3");
                for mode in [Mode::Q, Mode::K] {
                    let tokens = Lexer { src: source.as_bytes(), i: 0, tokens: Vec::new(), mode }.run().unwrap();
                    assert_eq!(tokens.len(), if mode == Mode::K { 4 } else { 3 });
                    assert_eq!(tokens[0].tok, Tok::Lit(Value::Vector(Column::Longs(vec![1, -2].into()))));
                    assert_eq!((tokens[0].pos, tokens[0].end), (0, 3 + gap.len()));
                    assert!(tokens[1].space_before);
                    assert_eq!(tokens[1].pos, 3 + 2 * gap.len());
                    assert_eq!(tokens[1].tok, Tok::Lit(Value::Bool(false)));
                    if mode == Mode::K {
                        assert_eq!(tokens[2].tok, Tok::Semi);
                        assert_eq!(tokens[2].pos, source.len() - 2);
                    }
                    assert_eq!(tokens.last().unwrap().tok, Tok::Lit(Value::Long(3)));
                    assert_eq!(tokens.last().unwrap().pos, source.len() - 1);
                }
            }
        }
    }

    #[test]
    fn typed_empty_literals_keep_their_tags_without_consuming_neighbors() {
        for tag in (1..=19).filter(|&t| t != 3) {
            let empty = crate::ops::cast::empty_column_for(tag).unwrap();
            let name = crate::value::type_name(&empty);
            let literal = format!("`{name}$()");
            for mode in [Mode::Q, Mode::K] {
                let source = format!("  {literal};42");
                let tokens = Lexer { src: source.as_bytes(), i: 0, tokens: Vec::new(), mode }.run().unwrap();
                assert_eq!(tokens.len(), 3);
                let token = &tokens[0];
                assert_eq!(token.tok, Tok::Lit(Value::Vector(empty.clone())));
                assert_eq!((token.pos, token.end, token.space_before), (2, 2 + literal.len(), true));
                assert_eq!(tokens[1].tok, Tok::Semi);
                assert_eq!(tokens[2].tok, Tok::Lit(Value::Long(42)));
            }
        }
    }

    #[test]
    fn only_a_single_exact_type_name_forms_an_empty_literal() {
        for name in ["", "Long", "longer", "long.", "g", ":long", ":dir/long", "long:"] {
            let text = format!("`{name}$()");
            let mut lexer = Lexer { src: text.as_bytes(), i: 0, tokens: Vec::new(), mode: Mode::Q };
            assert_eq!(lexer.symbols(), Value::Symbol(Sym::new(name)));
            assert_eq!(lexer.i, 1 + name.len());
        }
        for suffix in [" $()", "$( )", "$0", "$(", "$", ""] {
            let text = format!("`long{suffix}");
            let mut lexer = Lexer { src: text.as_bytes(), i: 0, tokens: Vec::new(), mode: Mode::Q };
            assert_eq!(lexer.symbols(), Value::Symbol(Sym::new("long")));
            assert_eq!(lexer.i, 5);
        }
        let mut lexer = Lexer { src: b"`x`long$()", i: 0, tokens: Vec::new(), mode: Mode::Q };
        assert_eq!(lexer.symbols(), Value::Vector(Column::Symbols(vec![Sym::new("x"), Sym::new("long")].into())));
        assert_eq!(lexer.i, 7);
    }

    #[test]
    fn verbs_bind_right_to_left() {
        let three = parse("2*3+4").unwrap();
        let add = apply(lit(Value::Function(Builtin::Add)), vec![lit(Value::Long(3)), lit(Value::Long(4))]);
        assert_eq!(three, apply(lit(Value::Function(Builtin::Multiply)), vec![lit(Value::Long(2)), add]));
    }

    #[test]
    fn negative_literals_follow_q_spacing() {
        assert_eq!(parse("1 -2").unwrap(), lit(Value::Vector(Column::Longs(vec![1, -2].into()))));
        assert!(matches!(parse("x-2").unwrap().expr, Expr::Apply(..)));
        assert!(matches!(parse("x -2").unwrap().expr, Expr::Apply(f, _) if f.expr == Expr::Name("x".into())));
    }

    #[test]
    fn a_suffix_types_the_whole_vector() {
        assert_eq!(parse("1 0N 3i").unwrap(), lit(Value::Vector(Column::Ints(vec![1, i32::MIN, 3].into()))));
        assert_eq!(parse("0Wi").unwrap(), lit(Value::Int(i32::MAX)));
        assert_eq!(parse("7j").unwrap(), lit(Value::Long(7)));
        assert_eq!(parse("1i 2").unwrap_err().position(), Some(0));
        assert_eq!(parse("3000000000i").unwrap_err().kind(), ErrorKind::Parse);
    }

    #[test]
    fn double_colon_defines_a_view_and_k_mode_changes_keywords() {
        assert!(matches!(parse("v::x+1").unwrap().expr, Expr::View(name, _, _) if name == "v"));
        assert!(matches!(parse("select from t").unwrap().expr, Expr::Query(_)));
        assert!(matches!(parse_in("select from t", Mode::K).unwrap().expr, Expr::Apply(..)));
        assert!(matches!(parse_in("a:1\nb:2\n", Mode::K).unwrap().expr, Expr::Seq(items) if items.len() == 2));
        assert_eq!(parse("#1 2").unwrap_err().kind(), ErrorKind::Parse);
        let count = apply(lit(Value::Function(Builtin::Count)), vec![lit(Value::Vector(Column::Longs(vec![1, 2].into())))]);
        assert_eq!(parse_in("#1 2", Mode::K).unwrap(), count);
    }

    #[test]
    fn lambdas_find_their_rank_and_locals() {
        let Expr::Lambda(f) = parse("{[a;b] c:a+b; :c; 1}").unwrap().expr else { panic!() };
        assert_eq!((f.params.clone(), f.source.as_str()), (vec!["a".to_owned(), "b".to_owned()], "{[a;b] c:a+b; :c; 1}"));
        assert_eq!(f.locals.iter().map(String::as_str).collect::<Vec<_>>(), ["a", "b", "c"]);
        assert!(matches!(f.body[1], Statement::Return(_)));
        let Expr::Lambda(g) = parse("{x+z}").unwrap().expr else { panic!() };
        assert_eq!(g.params, ["x", "y", "z"]);
        let Expr::Lambda(h) = parse("{.a.b:1;}").unwrap().expr else { panic!() };
        assert_eq!((h.params.len(), h.locals.len(), h.body.len()), (1, 1, 2));
        // q accepts a repeated parameter; the first argument binds it.
        let Expr::Lambda(d) = parse("{[a;a] a}").unwrap().expr else { panic!() };
        assert_eq!(d.params, ["a", "a"]);
        assert_eq!(parse("{[a;b;c;d;e;f;g;h;i] i}").unwrap_err().text(), "params");
        assert_eq!(parse("{x").unwrap_err().position(), Some(0));
        assert_eq!(parse("{x").unwrap_err().text(), "{");
    }

    #[test]
    fn dates_are_literals() {
        assert_eq!(parse("2000.01.02").unwrap(), lit(Value::Date(1)));
        assert_eq!(parse("1999.12.31 2026.12.01").unwrap(), lit(Value::Vector(Column::Dates(vec![-1, 9831].into()))));
        assert_eq!(parse("2026.02.30").unwrap_err().text(), "2026.02.30");
        assert_eq!(parse("0Nd").unwrap(), lit(Value::Date(i32::MIN)));
    }

    #[test]
    fn errors_report_a_byte_position_and_qs_text() {
        assert_eq!(parse("1+(2").unwrap_err().position(), Some(2));
        assert_eq!(parse("1+(2").unwrap_err().text(), "(");
        assert_eq!(parse("1 \u{e9} 2").unwrap_err().position(), Some(2));
        assert_eq!(parse("1 \u{e9} 2").unwrap_err().text(), "\u{e9}");
        assert_eq!(parse("1+2)").unwrap_err().position(), Some(3));
        assert_eq!(parse("1+2)").unwrap_err().text(), ")");
        for (source, text) in [("2b", "2b"), ("32768h", "32768"), ("1in 1 2", "1in"), ("1i 2", "1i"), ("0Ns", "0N"), ("0Nb", "0Nb"), ("\"\\x\"", "\"\\x\""), ("2020.13m", "2020.13")] {
            assert_eq!(parse(source).unwrap_err().text(), text, "{source}");
        }
    }

    #[test]
    fn spans_cover_the_source_of_each_node() {
        let node = parse("a: 1+f[x;2]").unwrap();
        assert_eq!(node.span, Span { start: 0, end: 11 });
        let Expr::Assign(_, rhs) = &node.expr else { panic!() };
        assert_eq!(rhs.span, Span { start: 3, end: 11 });
        let Expr::Apply(plus, args) = &rhs.expr else { panic!() };
        assert_eq!((plus.span, args[0].span, args[1].span), (Span { start: 4, end: 5 }, Span { start: 3, end: 4 }, Span { start: 5, end: 11 }));
        // Parentheses keep the source the surrounding expression sees.
        assert_eq!(parse("(1+2)*3").unwrap().expr, parse("(1+2)*3").unwrap().expr);
        let Expr::Apply(_, args) = parse("(1+2)*3").unwrap().expr else { panic!() };
        assert_eq!(args[0].span, Span { start: 0, end: 5 });
    }
}
