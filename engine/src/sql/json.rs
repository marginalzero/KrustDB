//! Zero-dependency RFC 8259 JSON parser, JSONPath evaluator, and Unicode regex matcher.

use std::collections::HashMap;

use super::error::{SqlError, SqlErrorCode, SqlErrorPhase};

/// Parsed JSON value preserving exact 128-bit integers.
#[derive(Clone, Debug, PartialEq)]
pub enum JsonVal {
    Null,
    Bool(bool),
    Int(i128),
    Float(f64),
    String(String),
    Array(Vec<JsonVal>),
    Object(Vec<(String, JsonVal)>),
}

impl JsonVal {
    pub fn get(&self, key: &str) -> Option<&JsonVal> {
        match self {
            Self::Object(entries) => entries.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn as_object_map(&self) -> Option<HashMap<String, JsonVal>> {
        match self {
            Self::Object(entries) => {
                let mut m = HashMap::with_capacity(entries.len());
                for (k, v) in entries {
                    m.insert(k.clone(), v.clone());
                }
                Some(m)
            }
            _ => None,
        }
    }

    pub fn to_json_string(&self) -> String {
        let mut out = String::new();
        self.write_json(&mut out);
        out
    }

    pub fn write_json(&self, out: &mut String) {
        match self {
            Self::Null => out.push_str("null"),
            Self::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Self::Int(n) => out.push_str(&n.to_string()),
            Self::Float(f) => {
                if *f == 0.0 && f.is_sign_negative() {
                    out.push_str("-0.0");
                } else {
                    out.push_str(&format!("{f:?}"));
                }
            }
            Self::String(s) => write_json_string(out, s),
            Self::Array(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    item.write_json(out);
                }
                out.push(']');
            }
            Self::Object(entries) => {
                out.push('{');
                for (i, (k, v)) in entries.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write_json_string(out, k);
                    out.push(':');
                    v.write_json(out);
                }
                out.push('}');
            }
        }
    }
}

pub fn write_json_string(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

pub fn is_valid_json(input: &str) -> bool {
    parse_json(input).is_ok()
}

pub fn parse_json(input: &str) -> Result<JsonVal, String> {
    let mut p = Parser { bytes: input.as_bytes(), pos: 0, depth: 0 };
    let val = p.parse_value()?;
    p.skip_ws();
    if p.pos != p.bytes.len() {
        return Err(format!("trailing bytes at offset {}", p.pos));
    }
    Ok(val)
}

/// Evaluate a simple SQL/JSON path (`$`, `$.a.b`, `$."a.b"`, `$[0]`).
pub fn eval_json_path<'a>(root: &'a JsonVal, path: &str) -> Result<Option<&'a JsonVal>, SqlError> {
    let bytes = path.as_bytes();
    if bytes.first() != Some(&b'$') {
        return Err(SqlError::new(
            SqlErrorCode::InvalidParameterValue,
            SqlErrorPhase::Execute,
            format!("JSON path must start with '$', got '{path}'"),
        ));
    }
    let mut cur = root;
    let mut i = 1usize;
    while i < bytes.len() {
        match bytes[i] {
            b'.' => {
                i += 1;
                let key = if bytes.get(i) == Some(&b'"') {
                    let start = i;
                    let mut p = Parser { bytes: &bytes[start..], pos: 0, depth: 0 };
                    let s = p.parse_string().map_err(|e| {
                        SqlError::new(SqlErrorCode::InvalidParameterValue, SqlErrorPhase::Execute, e)
                    })?;
                    i += p.pos;
                    s
                } else {
                    let start = i;
                    while i < bytes.len() && bytes[i] != b'.' && bytes[i] != b'[' {
                        i += 1;
                    }
                    path[start..i].to_owned()
                };
                match cur.get(&key) {
                    Some(v) => cur = v,
                    None => return Ok(None),
                }
            }
            b'[' => {
                i += 1;
                let start = i;
                while i < bytes.len() && bytes[i] != b']' {
                    i += 1;
                }
                if i >= bytes.len() {
                    return Err(SqlError::new(
                        SqlErrorCode::InvalidParameterValue,
                        SqlErrorPhase::Execute,
                        "unclosed '[' in JSON path",
                    ));
                }
                let idx_str = &path[start..i];
                i += 1; // ']'
                let idx: usize = idx_str.parse().map_err(|_| {
                    SqlError::new(
                        SqlErrorCode::InvalidParameterValue,
                        SqlErrorPhase::Execute,
                        format!("invalid array index '{idx_str}' in JSON path"),
                    )
                })?;
                match cur {
                    JsonVal::Array(items) => match items.get(idx) {
                        Some(v) => cur = v,
                        None => return Ok(None),
                    },
                    _ => return Ok(None),
                }
            }
            other => {
                return Err(SqlError::new(
                    SqlErrorCode::InvalidParameterValue,
                    SqlErrorPhase::Execute,
                    format!("unexpected character '{}' in JSON path", other as char),
                ));
            }
        }
    }
    Ok(Some(cur))
}

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
    depth: usize,
}

impl<'a> Parser<'a> {
    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len()
            && matches!(self.bytes[self.pos], b' ' | b'\t' | b'\r' | b'\n')
        {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn parse_value(&mut self) -> Result<JsonVal, String> {
        self.skip_ws();
        self.depth += 1;
        if self.depth > 128 {
            return Err("JSON nesting too deep".to_owned());
        }
        let res = match self.peek() {
            Some(b'n') => self.expect_lit(b"null").map(|()| JsonVal::Null),
            Some(b't') => self.expect_lit(b"true").map(|()| JsonVal::Bool(true)),
            Some(b'f') => self.expect_lit(b"false").map(|()| JsonVal::Bool(false)),
            Some(b'"') => self.parse_string().map(JsonVal::String),
            Some(b'[') => self.parse_array(),
            Some(b'{') => self.parse_object(),
            Some(b'-' | b'0'..=b'9') => self.parse_number(),
            Some(b) => Err(format!("unexpected byte 0x{b:02x} at {}", self.pos)),
            None => Err("unexpected EOF".to_owned()),
        };
        self.depth -= 1;
        res
    }

    fn expect_lit(&mut self, lit: &[u8]) -> Result<(), String> {
        if self.bytes[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            Ok(())
        } else {
            Err(format!("expected literal at {}", self.pos))
        }
    }

    fn parse_string(&mut self) -> Result<String, String> {
        if self.peek() != Some(b'"') {
            return Err("expected '\"'".to_owned());
        }
        self.pos += 1;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                self.pos += 1;
                return Ok(out);
            }
            if b < 0x20 {
                return Err("unescaped control character in JSON string".to_owned());
            }
            if b == b'\\' {
                self.pos += 1;
                let esc = *self.bytes.get(self.pos).ok_or("unterminated escape")?;
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\x08'),
                    b'f' => out.push('\x0c'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let code = self.parse_hex4()?;
                        if (0xD800..=0xDBFF).contains(&code) {
                            if !self.bytes[self.pos..].starts_with(b"\\u") {
                                return Err("unpaired high surrogate".to_owned());
                            }
                            self.pos += 2;
                            let low = self.parse_hex4()?;
                            if !(0xDC00..=0xDFFF).contains(&low) {
                                return Err("invalid low surrogate".to_owned());
                            }
                            let cp = 0x10000
                                + (((u32::from(code) - 0xD800) << 10) | (u32::from(low) - 0xDC00));
                            out.push(char::from_u32(cp).ok_or("invalid unicode scalar")?);
                        } else if (0xDC00..=0xDFFF).contains(&code) {
                            return Err("unpaired low surrogate".to_owned());
                        } else {
                            out.push(char::from_u32(u32::from(code)).ok_or("invalid unicode scalar")?);
                        }
                    }
                    other => return Err(format!("invalid escape \\{}", other as char)),
                }
            } else {
                let s = std::str::from_utf8(&self.bytes[self.pos..])
                    .map_err(|_| "invalid UTF-8 in string".to_owned())?;
                let ch = s.chars().next().unwrap();
                out.push(ch);
                self.pos += ch.len_utf8();
            }
        }
        Err("unterminated JSON string".to_owned())
    }

    fn parse_hex4(&mut self) -> Result<u16, String> {
        let slice = self.bytes.get(self.pos..self.pos + 4).ok_or("short \\u")?;
        let s = std::str::from_utf8(slice).map_err(|_| "bad \\u")?;
        let v = u16::from_str_radix(s, 16).map_err(|_| "bad \\u hex")?;
        self.pos += 4;
        Ok(v)
    }

    fn parse_number(&mut self) -> Result<JsonVal, String> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => {
                self.pos += 1;
                if matches!(self.peek(), Some(b'0'..=b'9')) {
                    return Err("leading zero in JSON number".to_owned());
                }
            }
            Some(b'1'..=b'9') => {
                while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
                    self.pos += 1;
                }
            }
            _ => return Err("invalid JSON number".to_owned()),
        }
        let mut is_float = false;
        if self.peek() == Some(b'.') {
            is_float = true;
            self.pos += 1;
            let frac_start = self.pos;
            while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
                self.pos += 1;
            }
            if self.pos == frac_start {
                return Err("missing fractional digits".to_owned());
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            is_float = true;
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            let exp_start = self.pos;
            while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
                self.pos += 1;
            }
            if self.pos == exp_start {
                return Err("missing exponent digits".to_owned());
            }
        }
        let slice = std::str::from_utf8(&self.bytes[start..self.pos]).map_err(|_| "bad number")?;
        if is_float {
            let f: f64 = slice.parse().map_err(|_| format!("invalid float '{slice}'"))?;
            if !f.is_finite() {
                return Err("non-finite float".to_owned());
            }
            Ok(JsonVal::Float(f))
        } else {
            let n: i128 = slice.parse().map_err(|_| format!("invalid integer '{slice}'"))?;
            Ok(JsonVal::Int(n))
        }
    }

    fn parse_array(&mut self) -> Result<JsonVal, String> {
        self.pos += 1;
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(JsonVal::Array(items));
        }
        loop {
            items.push(self.parse_value()?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(JsonVal::Array(items));
                }
                _ => return Err(format!("expected ',' or ']' at {}", self.pos)),
            }
        }
    }

    fn parse_object(&mut self) -> Result<JsonVal, String> {
        self.pos += 1;
        let mut entries = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(JsonVal::Object(entries));
        }
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(format!("expected ':' at {}", self.pos));
            }
            self.pos += 1;
            let val = self.parse_value()?;
            entries.push((key, val));
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(JsonVal::Object(entries));
                }
                _ => return Err(format!("expected ',' or '}}' at {}", self.pos)),
            }
        }
    }
}

// --- Zero-dependency Unicode scalar regex matcher for REGEXP_LIKE ---

#[derive(Clone, Debug)]
enum ReNode {
    Empty,
    AnyChar,
    AnchorStart,
    AnchorEnd,
    Lit(char),
    Class { negated: bool, ranges: Vec<(char, char)> },
    Seq(Vec<ReNode>),
    Alt(Vec<ReNode>),
    Repeat { inner: Box<ReNode>, min: usize, max: Option<usize> },
}

pub fn regexp_like(text: &str, pattern: &str) -> Result<bool, SqlError> {
    if pattern.len() > 4096 || pattern.matches('(').count() > 64 {
        return Err(SqlError::new(SqlErrorCode::ProgramLimitExceeded, SqlErrorPhase::Execute, "pattern too complex"));
    }
    let pchars: Vec<char> = pattern.chars().collect();
    let mut pos = 0usize;
    let ast = parse_re_alt(&pchars, &mut pos).map_err(|msg| {
        SqlError::new(SqlErrorCode::InvalidParameterValue, SqlErrorPhase::Execute, msg)
    })?;
    if pos != pchars.len() {
        return Err(SqlError::new(
            SqlErrorCode::InvalidParameterValue,
            SqlErrorPhase::Execute,
            "unexpected ')' in regular expression",
        ));
    }
    let chars: Vec<char> = text.chars().collect();
    let mut budget = 1_000_000;
    for start in 0..=chars.len() {
        if !match_node(&ast, &chars, start, &mut budget)?.is_empty() {
            return Ok(true);
        }
    }
    Ok(false)
}

fn parse_re_alt(p: &[char], pos: &mut usize) -> Result<ReNode, String> {
    let mut branches = vec![parse_re_seq(p, pos)?];
    while *pos < p.len() && p[*pos] == '|' {
        *pos += 1;
        branches.push(parse_re_seq(p, pos)?);
    }
    if branches.len() == 1 {
        Ok(branches.pop().unwrap())
    } else {
        Ok(ReNode::Alt(branches))
    }
}

fn parse_re_seq(p: &[char], pos: &mut usize) -> Result<ReNode, String> {
    let mut items = Vec::new();
    while *pos < p.len() && !matches!(p[*pos], '|' | ')') {
        let atom = match p[*pos] {
            '^' => {
                *pos += 1;
                ReNode::AnchorStart
            }
            '$' => {
                *pos += 1;
                ReNode::AnchorEnd
            }
            '.' => {
                *pos += 1;
                ReNode::AnyChar
            }
            '(' => {
                *pos += 1;
                let inner = parse_re_alt(p, pos)?;
                if p.get(*pos) != Some(&')') {
                    return Err("unclosed '(' in regular expression".to_owned());
                }
                *pos += 1;
                inner
            }
            '[' => parse_re_class(p, pos)?,
            '\\' => {
                *pos += 1;
                let c = *p.get(*pos).ok_or("trailing backslash in regex")?;
                *pos += 1;
                match c {
                    'd' => ReNode::Class { negated: false, ranges: vec![('0', '9')] },
                    'D' => ReNode::Class { negated: true, ranges: vec![('0', '9')] },
                    'w' => ReNode::Class {
                        negated: false,
                        ranges: vec![('0', '9'), ('A', 'Z'), ('a', 'z'), ('_', '_')],
                    },
                    's' => ReNode::Class {
                        negated: false,
                        ranges: vec![(' ', ' '), ('\t', '\t'), ('\n', '\n'), ('\r', '\r')],
                    },
                    other => ReNode::Lit(other),
                }
            }
            '*' | '+' | '?' => return Err(format!("dangling quantifier '{}'", p[*pos])),
            ch => {
                *pos += 1;
                ReNode::Lit(ch)
            }
        };
        let node = match p.get(*pos) {
            Some('*') => {
                *pos += 1;
                ReNode::Repeat { inner: Box::new(atom), min: 0, max: None }
            }
            Some('+') => {
                *pos += 1;
                ReNode::Repeat { inner: Box::new(atom), min: 1, max: None }
            }
            Some('?') => {
                *pos += 1;
                ReNode::Repeat { inner: Box::new(atom), min: 0, max: Some(1) }
            }
            _ => atom,
        };
        items.push(node);
    }
    Ok(if items.is_empty() { ReNode::Empty } else { ReNode::Seq(items) })
}

fn parse_re_class(p: &[char], pos: &mut usize) -> Result<ReNode, String> {
    *pos += 1; // '['
    let negated = if p.get(*pos) == Some(&'^') {
        *pos += 1;
        true
    } else {
        false
    };
    let mut ranges = Vec::new();
    while *pos < p.len() && p[*pos] != ']' {
        let start = if p[*pos] == '\\' {
            *pos += 1;
            *p.get(*pos).ok_or("unterminated escape in char class")?
        } else {
            p[*pos]
        };
        *pos += 1;
        if p.get(*pos) == Some(&'-') && p.get(*pos + 1).is_some_and(|&c| c != ']') {
            *pos += 1;
            let end = p[*pos];
            *pos += 1;
            ranges.push((start, end));
        } else {
            ranges.push((start, start));
        }
    }
    if p.get(*pos) != Some(&']') {
        return Err("unclosed '[' in regular expression".to_owned());
    }
    *pos += 1;
    Ok(ReNode::Class { negated, ranges })
}

fn match_node(node: &ReNode, text: &[char], pos: usize, budget: &mut usize) -> Result<Vec<usize>, SqlError> {
    *budget = budget.checked_sub(1).ok_or_else(|| {
        SqlError::new(SqlErrorCode::ProgramLimitExceeded, SqlErrorPhase::Execute, "regular expression exceeded work limit")
    })?;
    Ok(match node {
        ReNode::Empty => vec![pos],
        ReNode::AnchorStart => if pos == 0 { vec![pos] } else { vec![] },
        ReNode::AnchorEnd => if pos == text.len() { vec![pos] } else { vec![] },
        ReNode::AnyChar => {
            if pos < text.len() && text[pos] != '\n' {
                vec![pos + 1]
            } else {
                vec![]
            }
        }
        ReNode::Lit(c) => {
            if pos < text.len() && text[pos] == *c {
                vec![pos + 1]
            } else {
                vec![]
            }
        }
        ReNode::Class { negated, ranges } => {
            if pos < text.len() {
                let ch = text[pos];
                let hit = ranges.iter().any(|&(a, b)| ch >= a && ch <= b);
                if hit != *negated { vec![pos + 1] } else { vec![] }
            } else {
                vec![]
            }
        }
        ReNode::Seq(items) => {
            let mut states = vec![pos];
            for item in items {
                let mut next = Vec::new();
                for s in states {
                    for ns in match_node(item, text, s, budget)? {
                        if !next.contains(&ns) {
                            next.push(ns);
                        }
                    }
                }
                states = next;
                if states.is_empty() {
                    break;
                }
            }
            states
        }
        ReNode::Alt(branches) => {
            let mut out = Vec::new();
            for b in branches {
                for ns in match_node(b, text, pos, budget)? {
                    if !out.contains(&ns) {
                        out.push(ns);
                    }
                }
            }
            out
        }
        ReNode::Repeat { inner, min, max } => {
            let mut results = Vec::new();
            let mut current = vec![pos];
            let mut count = 0usize;
            loop {
                if count >= *min {
                    for &s in &current {
                        if !results.contains(&s) {
                            results.push(s);
                        }
                    }
                }
                if max.is_some_and(|m| count >= m) {
                    break;
                }
                let mut next = Vec::new();
                for &s in &current {
                    for ns in match_node(inner, text, s, budget)? {
                        if ns > s && !next.contains(&ns) {
                            next.push(ns);
                        }
                    }
                }
                if next.is_empty() {
                    break;
                }
                current = next;
                count += 1;
            }
            results
        }
    })
}
