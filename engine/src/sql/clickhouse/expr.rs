use super::{*, functions::*};
use std::cmp::Ordering;

#[derive(Clone, Debug)]
pub(super) struct Cell {
    pub ty: String,
    pub v: V,
}

impl Cell {
    pub fn new(ty: impl Into<String>, v: V) -> Self { Self { ty: ty.into(), v } }
    pub fn text(s: impl Into<String>) -> Self { Self::new("String", V::Varchar(s.into())) }
    pub fn boolean(b: bool) -> Self { Self::new("UInt8", V::Integer(i32::from(b))) }
    pub fn truth(&self) -> bool { integer(&self.v).is_ok_and(|v| v != 0) }
}

#[derive(Clone, Copy)]
pub(super) struct Context<'a> {
    pub db: &'a Database,
    pub session: &'a ClickHouseSession,
    pub columns: &'a [Column],
    pub rows: &'a [Row],
    pub row: &'a [V],
    pub vars: &'a HashMap<String, Cell>,
    pub depth: usize,
}

pub(super) fn aggregate_name(s: &str) -> bool {
    matches!(s, "count" | "countif" | "sum" | "sumif" | "sumornull" | "sumarrayif" |
        "sumstate" | "summerge" | "uniq" | "uniqexact" | "argmax" | "argmin" | "any" |
        "grouparray" | "groupuniqarray" | "quantile" | "quantileexact" | "windowfunnel")
}

pub(super) fn compare(a: &V, b: &V) -> Ordering {
    match (a, b) {
        (V::Array(a), V::Array(b)) => a.iter().zip(b).map(|(x,y)| compare(x,y))
            .find(|o| !o.is_eq()).unwrap_or_else(|| a.len().cmp(&b.len())),
        (V::Double(a), V::Double(b)) => a.total_cmp(b),
        _ => match (integer(a), integer(b)) {
            (Ok(x), Ok(y)) => x.cmp(&y),
            _ => sort_cmp(a, b, false, Some(false)),
        }
    }
}

// Locate the weakest top-level operator. Rightmost among equals gives
// left associativity, and AND inside BETWEEN belongs to that predicate.
fn operator(p: Tokens) -> Option<usize> {
    let mut depth = 0i32;
    let mut best = None;
    let mut precedence = 10;
    let mut between = false;
    for (i, t) in p.items.iter().enumerate() {
        let prec = match &t.kind {
            K::LParen | K::LBracket => { depth += 1; continue; }
            K::RParen | K::RBracket => { depth -= 1; continue; }
            _ if depth != 0 || i == 0 => continue,
            _ if t.is_keyword("or") => 1,
            _ if t.is_keyword("and") => {
                if between { between = false; continue; }
                2
            }
            _ if t.is_keyword("between") => { between = true; 3 }
            _ if t.is_keyword("is") || t.is_keyword("in") => 3,
            K::Eq | K::NotEq | K::Lt | K::LtEq | K::Gt | K::GtEq => 3,
            K::Plus | K::Minus if !matches!(p.items[i-1].kind, K::Plus | K::Minus | K::Slash | K::Star | K::Eq | K::Lt | K::Gt) => 4,
            K::Star | K::Percent | K::Slash => 5,
            _ => continue,
        };
        if prec <= precedence { best = Some(i); precedence = prec; }
    }
    best
}

impl Context<'_> {
    pub fn eval(mut self, mut p: Tokens) -> Result<Cell> {
        self.depth += 1;
        if self.depth > 48 { return Err(error(Code::ProgramLimitExceeded, "expression nesting limit")); }
        if p.empty() { return Err(p.syntax("expected expression")); }
        if let Some(i) = operator(p) {
            let mut left = p.split(i);
            let op = &p.split(1).items[0];
            if op.is_keyword("in") && left.items.last().is_some_and(|t| t.is_keyword("global")) {
                left = left.split(left.items.len()-1);
            }
            let a = self.eval(left)?;
            if op.is_keyword("is") {
                let negate = p.eat("not");
                p.need("null")?;
                p.finish()?;
                return Ok(Cell::boolean(a.v.is_null() != negate));
            }
            if op.is_keyword("between") {
                let lo = self.eval(p.clause(&["and"]))?;
                p.need("and")?;
                let hi = self.eval(p)?;
                return Ok(Cell::boolean(!a.v.is_null() && !compare(&a.v,&lo.v).is_lt() && !compare(&a.v,&hi.v).is_gt()));
            }
            if op.is_keyword("in") {
                let group = p.group()?;
                p.finish()?;
                let values = if group.is("select") {
                    let result = self.session.select(self.db, group)?;
                    if result.columns.len() != 1 { return Err(bad("IN requires one column")); }
                    result.rows.into_iter().map(|mut r| r.remove(0)).collect::<Vec<_>>()
                } else {
                    group.list()?.into_iter().map(|e| self.eval(e).map(|c| c.v)).collect::<Result<_>>()?
                };
                return Ok(Cell::boolean(values.iter().any(|v| {
                    if a.v.is_null() || v.is_null() { self.session.transform_null_in && a.v.is_null() && v.is_null() }
                    else { compare(&a.v, v).is_eq() }
                })));
            }
            let b = self.eval(p)?;
            if op.is_keyword("and") { return Ok(Cell::boolean(a.truth() && b.truth())); }
            if op.is_keyword("or") { return Ok(Cell::boolean(a.truth() || b.truth())); }
            if a.v.is_null() || b.v.is_null() { return Ok(Cell::new("Nullable(UInt8)", V::Null)); }
            let order = compare(&a.v, &b.v);
            return match op.kind {
                K::Eq => Ok(Cell::boolean(order.is_eq())),
                K::NotEq => Ok(Cell::boolean(!order.is_eq())),
                K::Lt => Ok(Cell::boolean(order.is_lt())),
                K::LtEq => Ok(Cell::boolean(!order.is_gt())),
                K::Gt => Ok(Cell::boolean(order.is_gt())),
                K::GtEq => Ok(Cell::boolean(!order.is_lt())),
                _ => arithmetic(a, &op.kind, b),
            };
        }
        if p.take(K::Minus) {
            let c = self.eval(p)?;
            return match c.v {
                V::Double(n) => Ok(Cell::new("Float64", V::Double(-n))),
                _ => literal(-integer(&c.v)?),
            };
        }
        let mut cell = match &p.items[0].kind {
            K::LBracket => {
                p.split(1);
                let list = p.until(|t| t.kind == K::RBracket);
                if !p.take(K::RBracket) { return Err(p.syntax("unclosed array")); }
                let items = self.args(list)?;
                array(items)
            }
            K::LParen => {
                let list = p.group()?.list()?;
                if list.len() == 1 { self.eval(list[0])? }
                else { tuple(list.into_iter().map(|e| self.eval(e)).collect::<Result<_>>()?) }
            }
            K::Integer(n) => {
                p.split(1);
                literal(n.parse().map_err(|_| bad("integer out of range"))?)?
            }
            K::Decimal(n) | K::Float(n) => {
                p.split(1);
                Cell::new("Float64", V::Double(n.parse().map_err(|_| bad("invalid number"))?))
            }
            K::StringLit(s) => { p.split(1); Cell::text(s) }
            K::Ident(_) | K::QuotedIdent(_) => {
                let name = p.ident()?;
                if p.items.first().is_some_and(|t| t.kind == K::LParen) {
                    let args = p.group()?;
                    if aggregate_name(&name) {
                        let (params, args) = if p.items.first().is_some_and(|t| t.kind == K::LParen) {
                            (self.args(args)?, p.group()?)
                        } else { (Vec::new(), args) };
                        self.aggregate(&name, args, &params)?
                    } else if name == "cast" {
                        let mut args = args;
                        let value = self.eval(args.clause(&["as"]))?;
                        args.need("as")?;
                        cast(value, args)?
                    } else if name == "arraymap" {
                        self.array_map(args)?
                    } else {
                        scalar(&name, self.args(args)?)?
                    }
                } else if name.starts_with('{') && name.ends_with('}') {
                    let (param, ty) = name[1..name.len()-1].split_once(':').ok_or_else(|| bad("invalid parameter"))?;
                    let v = self.session.parameters.get(param).ok_or_else(|| error(Code::UndefinedParameter, param))?;
                    cast_integer(v, ty)?
                } else if name == "null" { Cell::new("Nullable(Nothing)", V::Null) }
                else if name == "nan" { Cell::new("Float64", V::Double(f64::NAN)) }
                else if name == "inf" { Cell::new("Float64", V::Double(f64::INFINITY)) }
                else if let Some(c) = self.vars.get(&name) { c.clone() }
                else {
                    let (table, col) = if p.take(K::Dot) { (Some(name), p.ident()?) } else { (None, name) };
                    let mut matches = self.columns.iter().enumerate()
                        .filter(|(_, c)| c.name == col && table.as_ref().is_none_or(|q| *q == c.qualifier));
                    let Some((i,c)) = matches.next() else {
                        return Err(error(Code::UndefinedColumn, format!("unknown column {col}")));
                    };
                    if matches.next().is_some() { return Err(error(Code::AmbiguousColumn, col)); }
                    Cell::new(&c.type_name, self.row.get(i).cloned().unwrap_or(V::Null))
                }
            }
            _ => return Err(p.syntax("expected value")),
        };
        while !p.empty() {
            let index = if p.take(K::LBracket) {
                let idx = self.eval(p.until(|t| t.kind == K::RBracket))?;
                if !p.take(K::RBracket) { return Err(p.syntax("missing ']'")); }
                idx
            } else if let K::Decimal(s) = &p.items[0].kind {
                p.split(1);
                literal(s.strip_prefix('.').and_then(|n| n.parse().ok()).ok_or_else(|| bad("tuple index"))?)?
            } else { return Err(p.syntax("unexpected expression suffix")); };
            cell = element(&cell, &index)?;
        }
        Ok(cell)
    }

    fn args(self, p: Tokens) -> Result<Vec<Cell>> {
        if p.empty() { return Ok(Vec::new()); }
        p.list()?.into_iter().map(|item| self.eval(item)).collect()
    }

    fn array_map(self, args: Tokens) -> Result<Cell> {
        let [mut lambda, input] = args.list()?[..] else { return Err(bad("arrayMap expects lambda and array")); };
        let var = lambda.ident()?;
        if !lambda.take(K::Minus) || !lambda.take(K::Gt) { return Err(lambda.syntax("expected ->")); }
        let input = self.eval(input)?;
        let V::Array(values) = input.v else { return Err(bad("arrayMap requires array")); };
        let mut vars = self.vars.clone();
        let mut result = Vec::new();
        for v in values {
            vars.insert(var.clone(), Cell::new(array_type(&input.ty)?, v));
            result.push(Self::with_vars(&self, &vars).eval(lambda)?);
        }
        Ok(array(result))
    }

    fn with_vars<'a>(&'a self, vars: &'a HashMap<String, Cell>) -> Context<'a> {
        Context { vars, ..*self }
    }
}
