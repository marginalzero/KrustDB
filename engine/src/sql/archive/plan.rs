//! Bind the supported subset once per request. The executor receives typed
//! column positions, not strings or SQL syntax trees.
use super::{Archive, Result};
use crate::sql::{SqlField, SqlType, ast::*, parser};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Scalar {
    // Internal equality key. Never used for sorting by value or emitted directly.
    Code(usize, i64),
    ConditionalCode { checks: Vec<(usize, i64)>, col: usize, empty: u32 },
    Number(usize, i64),
    Literal(i64),
    Text(usize),
    Length(usize),
    Minute(usize),
    TruncateMinute(usize),
    Host(usize),
    Conditional(Vec<(usize, i64)>, usize),
}

impl Scalar {
    pub(super) fn text(&self) -> bool {
        matches!(self, Self::Text(_) | Self::Host(_) | Self::Conditional(..))
    }

    pub(super) fn inputs(&self, out: &mut Vec<usize>) {
        match self {
            Self::Literal(_) => {}
            Self::Number(c, _) | Self::Code(c, _) | Self::Text(c) | Self::Length(c) | Self::Minute(c)
            | Self::TruncateMinute(c) | Self::Host(c) => out.push(*c),
            Self::Conditional(conditions, c) | Self::ConditionalCode { checks: conditions, col: c, .. } => {
                out.extend(conditions.iter().map(|p| p.0));
                out.push(*c);
            }
        }
    }

    // Exclude encoded inputs that are already resident. A conditional
    // key still evaluates its predicates against the physical columns.
    pub(super) fn physical_inputs(&self, out: &mut Vec<usize>) {
        match self {
            Self::Code(..) => {}
            Self::ConditionalCode { checks, .. } => out.extend(checks.iter().map(|p| p.0)),
            _ => self.inputs(out),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Field {
    Key(Scalar),
    Count,
    Distinct(Scalar),
    Sum(Scalar),
    Avg(Scalar),
    Min(Scalar),
    Max(Scalar),
}

impl Field {
    pub(super) fn input(&self) -> Option<&Scalar> {
        match self {
            Self::Key(x) | Self::Distinct(x) | Self::Sum(x) | Self::Avg(x) | Self::Min(x) | Self::Max(x) => Some(x),
            Self::Count => None,
        }
    }

    fn metadata(&self, name: String) -> SqlField {
        let ty = match self {
            Self::Avg(_) => SqlType::Double,
            Self::Sum(_) => SqlType::Decimal { precision: 38, scale: 0 },
            Self::Distinct(_) | Self::Count => SqlType::BigInt,
            _ if self.input().is_some_and(Scalar::text) => SqlType::Varchar,
            _ => SqlType::BigInt,
        };
        SqlField::computed(name, ty, matches!(self, Self::Avg(_) | Self::Sum(_) | Self::Min(_) | Self::Max(_)))
    }
}

pub(super) enum Test {
    Compare(BinaryOp, i64),
    In(Vec<i64>, bool),
    Text(Vec<u8>, bool),
    Contains(Vec<u8>, bool),
}

pub(super) struct Plan {
    pub(super) fields: Vec<Field>,
    pub(super) metadata: Vec<SqlField>,
    pub(super) filters: Vec<(usize, Test)>,
    pub(super) keys: Vec<Scalar>,
    pub(super) having: Option<(BinaryOp, i64)>,
    pub(super) order: Vec<(usize, bool)>,
    pub(super) skip: usize,
    pub(super) take: usize,
    pub(super) aggregate: bool,
}

impl Plan {
    // In input order, seeing k different values of any one component
    // proves that at least k tuples have already appeared.
    pub(super) fn prefix_key(&self) -> Option<&Scalar> {
        if self.keys.len() < 2 || !self.filters.is_empty() || !self.order.is_empty() || self.having.is_some()
            || !(1..=128).contains(&self.skip.saturating_add(self.take))
            || !self.fields.iter().all(|f| matches!(f, Field::Key(_) | Field::Count))
            || !self.keys.iter().all(|k| matches!(k, Scalar::Number(..) | Scalar::Text(_)))
        {
            return None;
        }
        self.keys.first()
    }
}

fn number(e: &Expr) -> Result<i64> {
    match e {
        Expr::IntLiteral { raw, negative, .. } => {
            let v = raw.parse::<i128>().map_err(|_| "invalid integer")?;
            i64::try_from(if *negative { -v } else { v }).map_err(|_| "integer out of range".into())
        }
        Expr::Unary { op: UnaryOp::Neg, expr, .. } => number(expr)?.checked_neg().ok_or("integer out of range".into()),
        _ => Err("expected an integer literal".into()),
    }
}

fn bound(e: &Expr) -> Result<usize> {
    usize::try_from(number(e)?).map_err(|_| "negative or oversized window".into())
}

fn ident(e: &Expr) -> Option<&str> {
    if let Expr::Column { parts, .. } = e && let [name] = &parts[..] {
        Some(&name.value)
    } else {
        None
    }
}

fn comparison(op: BinaryOp) -> bool {
    matches!(op, BinaryOp::Eq | BinaryOp::NotEq | BinaryOp::Lt | BinaryOp::LtEq | BinaryOp::Gt | BinaryOp::GtEq)
}

impl Archive {
    fn column(&self, e: &Expr) -> Result<usize> {
        let name = ident(e).ok_or("expected an unqualified column")?;
        self.columns.iter().position(|(n, _)| n.eq_ignore_ascii_case(name))
            .ok_or_else(|| format!("unknown column {name}"))
    }

    fn typed(&self, e: &Expr, text: bool) -> Result<usize> {
        let c = self.column(e)?;
        if self.columns[c].1 != text { return Err("incompatible column type".into()); }
        Ok(c)
    }

    fn predicate(&self, expr: &Expr, tests: &mut Vec<(usize, Test)>) -> Result<()> {
        use BinaryOp as B;
        let test = match expr {
            Expr::Binary { op: B::And, left, right, .. } => {
                self.predicate(left, tests)?;
                return self.predicate(right, tests);
            }
            Expr::Binary { op, left, right, .. } if comparison(*op) => {
                match right.as_ref() {
                    Expr::StringLiteral { value, .. } if matches!(op, B::Eq | B::NotEq) => {
                        (self.typed(left, true)?, Test::Text(value.as_bytes().to_vec(), *op == B::NotEq))
                    }
                    _ => (self.typed(left, false)?, Test::Compare(*op, number(right)?)),
                }
            }
            Expr::InList { expr, list, negated, .. } => {
                (self.typed(expr, false)?, Test::In(list.iter().map(number).collect::<Result<_>>()?, *negated))
            }
            Expr::Like { expr, pattern, negated, escape: None, .. } => {
                let Expr::StringLiteral { value, .. } = pattern.as_ref() else { return Err("expected a string pattern".into()) };
                let needle = value.strip_prefix('%').and_then(|s| s.strip_suffix('%'))
                    .filter(|s| !s.contains(['%', '_', '\\'])).ok_or("expected a substring pattern")?;
                (self.typed(expr, true)?, Test::Contains(needle.as_bytes().to_vec(), *negated))
            }
            _ => return Err("unsupported archive predicate".into()),
        };
        tests.push(test);
        Ok(())
    }

    fn scalar(&self, e: &Expr) -> Result<Scalar> {
        use Scalar as S;
        match e {
            Expr::Column { .. } => {
                let c = self.column(e)?;
                Ok(if self.columns[c].1 { S::Text(c) } else { S::Number(c, 0) })
            }
            Expr::IntLiteral { .. } => Ok(S::Literal(number(e)?)),
            Expr::Binary { op: op @ (BinaryOp::Add | BinaryOp::Sub), left, right, .. } => {
                let v = number(right)?;
                let delta = if *op == BinaryOp::Add { v } else { v.checked_neg().ok_or("offset overflow")? };
                Ok(S::Number(self.typed(left, false)?, delta))
            }
            Expr::FunctionCall { name, args, .. } => match (name.as_str(), args.as_slice()) {
                ("octet_length", [arg]) => Ok(S::Length(self.typed(arg, true)?)),
                ("url_host", [arg]) => Ok(S::Host(self.typed(arg, true)?)),
                ("minute_of_hour", [arg]) => Ok(S::Minute(self.typed(arg, false)?)),
                ("minute_start", [arg]) => Ok(S::TruncateMinute(self.typed(arg, false)?)),
                _ => Err(format!("unsupported function {name}")),
            },
            Expr::Case { operand: None, whens, else_expr: Some(other), .. }
                if matches!(other.as_ref(), Expr::StringLiteral { value, .. } if value.is_empty()) =>
            {
                let [(pred, input)] = whens.as_slice() else { return Err("expected a single CASE branch".into()) };
                let mut tests = Vec::new();
                self.predicate(pred, &mut tests)?;
                let conditions = tests.into_iter().map(|(c, test)| match test {
                    Test::Compare(BinaryOp::Eq, n) => Ok((c, n)),
                    _ => Err("CASE requires integer equalities".to_string()),
                }).collect::<Result<_>>()?;
                Ok(S::Conditional(conditions, self.typed(input, true)?))
            }
            _ => Err("unsupported archive expression".into()),
        }
    }

    fn field(&self, e: &Expr) -> Result<Field> {
        let Expr::Aggregate { name, star, distinct, args, order_by, within_group, filter, .. } = e else {
            return Ok(Field::Key(self.scalar(e)?));
        };
        if filter.is_some() || !order_by.is_empty() || !within_group.is_empty() {
            return Err("aggregate modifiers are unsupported".into());
        }
        if *star && name == "count" && !distinct && args.is_empty() {
            return Ok(Field::Count);
        }
        let [arg] = args.as_slice() else { return Err("expected one aggregate argument".into()) };
        let x = self.scalar(arg)?;
        match (name.as_str(), *distinct) {
            ("count", true) => Ok(Field::Distinct(x)),
            ("count", false) => Ok(Field::Count),
            ("sum", false) if !x.text() => Ok(Field::Sum(x)),
            ("avg", false) if !x.text() => Ok(Field::Avg(x)),
            ("min", false) => Ok(Field::Min(x)),
            ("max", false) => Ok(Field::Max(x)),
            _ => Err(format!("unsupported aggregate {name}")),
        }
    }
}

impl Plan {
    pub(super) fn bind(store: &Archive, source: &str) -> Result<Self> {
        let Statement::Query(q) = parser::parse_statement(source).map_err(|e| e.to_string())? else {
            return Err("expected a SELECT".into());
        };
        let SetExpr::Select(s) = q.body else { return Err("expected one SELECT".into()) };
        let [FromItem::Table(t)] = s.from.as_slice() else { return Err("expected one table".into()) };
        if q.with_recursive || !q.with.is_empty() || s.distinct || !s.windows.is_empty() || s.qualify.is_some()
            || t.sample.is_some() || t.alias.is_some() || t.col_aliases.is_some()
            || !matches!(&t.parts[..], [id] if id.value.eq_ignore_ascii_case(&store.name))
        {
            return Err("invalid archive table or unsupported SELECT modifiers".into());
        }
        let mut fields = Vec::new();
        let mut metadata = Vec::new();
        for item in &s.projection {
            match item {
                SelectItem::Wildcard { qualifier: None, .. } => {
                    for (c, (name, text)) in store.columns.iter().enumerate() {
                        let f = Field::Key(if *text { Scalar::Text(c) } else { Scalar::Number(c, 0) });
                        metadata.push(f.metadata(name.clone()));
                        fields.push(f);
                    }
                }
                SelectItem::Expr { expr, alias, .. } => {
                    let f = store.field(expr)?;
                    let name = alias.as_ref().map(|v| v.value.clone())
                        .or_else(|| ident(expr).map(str::to_owned))
                        .unwrap_or_else(|| format!("expr_{}", fields.len() + 1));
                    metadata.push(f.metadata(name));
                    fields.push(f);
                }
                _ => return Err("qualified wildcard unsupported".into()),
            }
        }
        let resolve = |e: &Expr| -> Result<Field> {
            if let Some(name) = ident(e) {
                let mut matches = metadata.iter().enumerate().filter(|(_, f)| f.name.eq_ignore_ascii_case(name));
                if let Some((i, _)) = matches.next() {
                    if matches.next().is_some() { return Err(format!("ambiguous name {name}")); }
                    return Ok(fields[i].clone());
                }
            }
            if let Expr::IntLiteral { .. } = e {
                let i = bound(e)?.checked_sub(1).ok_or("invalid ordinal")?;
                return fields.get(i).cloned().ok_or("invalid ordinal".into());
            }
            store.field(e)
        };
        let mut keys = Vec::new();
        for item in &s.group_by {
            let GroupByItem::Expr(e) = item else { return Err("unsupported grouping set".into()) };
            let Field::Key(key) = resolve(e)? else { return Err("cannot group by an aggregate".into()) };
            keys.push(key);
        }
        let mut ordering = Vec::new();
        for item in &q.order_by {
            ordering.push((resolve(&item.expr)?, item.desc));
        }
        let mut order = Vec::new();
        for (field, desc) in ordering {
            let i = fields.iter().position(|f| *f == field).unwrap_or_else(|| {
                fields.push(field);
                fields.len() - 1
            });
            order.push((i, desc));
        }
        let aggregate = !keys.is_empty() || fields.iter().any(|f| !matches!(f, Field::Key(_)));
        if aggregate && fields.iter().any(|f| matches!(f, Field::Key(k) if !keys.contains(k) && !matches!(k, Scalar::Literal(_)))) {
            return Err("ungrouped field".into());
        }
        let having = match &s.having {
            None => None,
            Some(Expr::Binary { op, left, right, .. }) if aggregate && comparison(*op) && store.field(left)? == Field::Count =>
                Some((*op, number(right)?)),
            _ => return Err("HAVING requires a comparison on count".into()),
        };
        let mut filters = Vec::new();
        if let Some(expr) = &s.where_clause { store.predicate(expr, &mut filters)?; }
        let skip = q.offset.as_ref().map(bound).transpose()?.unwrap_or(0);
        let take = match q.limit {
            None => usize::MAX,
            Some(lim) if !lim.with_ties => bound(&lim.count)?,
            _ => return Err("WITH TIES unsupported".into()),
        };
        Ok(Self { fields, metadata, filters, keys, having, order, skip, take, aggregate })
    }
}
