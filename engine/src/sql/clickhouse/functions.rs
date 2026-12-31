use super::{*, expr::{Cell, Context, compare}};
use crate::sql::{decimal, json::{JsonVal, parse_json}, scalar::parse_timestamp_ns};

fn overflow() -> super::super::SqlError { error(Code::NumericValueOutOfRange, "integer overflow") }

pub(super) fn integer(v: &V) -> Result<i128> {
    match v {
        V::Integer(n) => Ok((*n).into()),
        V::BigInt(n) => Ok((*n).into()),
        V::Decimal { coeff, scale: 0 } => Ok(*coeff),
        _ => Err(bad("expected integer")),
    }
}

fn int_cell(n: i128, ty: &str) -> Result<Cell> {
    let unsigned = ty.starts_with("UInt");
    let bits: u32 = ty.trim_start_matches('U').strip_prefix("Int")
        .and_then(|s| s.parse().ok()).filter(|b| matches!(b, 8 | 16 | 32 | 64))
        .ok_or_else(|| bad("unsupported integer type"))?;
    let bound = 1i128 << (bits - u32::from(!unsigned));
    if n >= bound || n < if unsigned { 0 } else { -bound } { return Err(overflow()); }
    let v = if let Ok(n) = i64::try_from(n) { V::BigInt(n) } else { V::Decimal { coeff: n, scale: 0 } };
    Ok(Cell::new(ty, v))
}

pub(super) fn cast_integer(v: &V, ty: &str) -> Result<Cell> {
    let n = if let V::Varchar(s) = v { s.parse().map_err(|_| overflow())? } else { integer(v)? };
    int_cell(n, ty)
}

pub(super) fn literal(n: i128) -> Result<Cell> {
    for bits in [8,16,32,64] {
        let ty = format!("{}Int{bits}", if n >= 0 { "U" } else { "" });
        if let Ok(c) = int_cell(n, &ty) { return Ok(c); }
    }
    Err(overflow())
}

pub(super) fn arithmetic(a: Cell, op: &K, b: Cell) -> Result<Cell> {
    if let (V::Decimal { coeff: x, scale: sx }, V::Decimal { coeff: y, scale: sy }, K::Slash) = (&a.v, &b.v, op) {
        if *y == 0 { return Err(error(Code::DivisionByZero, "zero divisor")); }
        let coeff = x.checked_mul(10i128.pow((*sy).into())).and_then(|n| n.checked_div(*y)).ok_or_else(overflow)?;
        return Ok(Cell::new(a.ty, V::Decimal { coeff, scale: *sx }));
    }
    let x = integer(&a.v)?;
    let y = integer(&b.v)?;
    let n = match op {
        K::Plus => x.checked_add(y),
        K::Minus => x.checked_sub(y),
        K::Star => x.checked_mul(y),
        K::Percent => x.checked_rem(y),
        K::Slash => return Ok(Cell::new("Float64", V::Double(x as f64 / y as f64))),
        _ => return Err(unsupported("operator")),
    }.ok_or_else(overflow)?;
    let width = |ty: &str| inner(ty).trim_start_matches('U').trim_start_matches("Int").parse::<u32>().unwrap_or(64);
    let bits = (2 * width(&a.ty).max(width(&b.ty))).min(64);
    let signed = *op == K::Minus || a.ty.starts_with("Int") || b.ty.starts_with("Int");
    int_cell(n, &format!("{}Int{bits}", if signed { "" } else { "U" }))
}

pub(super) fn array(items: Vec<Cell>) -> Cell {
    let ty = items.first().map_or("Nothing", |c| c.ty.as_str());
    Cell::new(format!("Array({ty})"), V::Array(items.into_iter().map(|c| c.v).collect()))
}

pub(super) fn tuple(items: Vec<Cell>) -> Cell {
    let types = items.iter().map(|c| c.ty.as_str()).collect::<Vec<_>>().join(",");
    Cell::new(format!("Tuple({types})"), V::Array(items.into_iter().map(|c| c.v).collect()))
}

pub(super) fn array_type(ty: &str) -> Result<&str> {
    ty.strip_prefix("Array(").and_then(|s| s.strip_suffix(')')).ok_or_else(|| bad("array expected"))
}

pub(super) fn element(array: &Cell, index: &Cell) -> Result<Cell> {
    let V::Array(items) = &array.v else { return Err(bad("expected array or tuple")); };
    if let Some(types) = array.ty.strip_prefix("Map(").and_then(|s| s.strip_suffix(')')) {
        let (_, ty) = types.split_once(',').ok_or_else(|| bad("invalid map"))?;
        let v = items.as_chunks::<2>().0.iter().find(|pair| pair[0] == index.v)
            .map_or_else(|| default_value(ty), |pair| pair[1].clone());
        return Ok(Cell::new(ty, v));
    }
    let n = integer(&index.v)?;
    let pos = usize::try_from(if n > 0 { n-1 } else { items.len() as i128 + n }).unwrap_or(usize::MAX);
    let ty = if let Some(types) = array.ty.strip_prefix("Tuple(").and_then(|s| s.strip_suffix(')')) {
        types.split(',').nth(pos).ok_or_else(|| bad("tuple index out of range"))?
    } else { array_type(&array.ty)? };
    Ok(Cell::new(ty, items.get(pos).cloned().unwrap_or_else(|| default_value(ty))))
}

pub(super) fn cast(value: Cell, mut ty: Tokens) -> Result<Cell> {
    if ty.eat("nullable") {
        let sub = ty.group()?;
        ty.finish()?;
        if value.v.is_null() { return Ok(Cell::new(format!("Nullable({})", sub.text()), V::Null)); }
        let mut c = cast(value, sub)?;
        c.ty = format!("Nullable({})", c.ty);
        Ok(c)
    } else if ty.eat("enum8") {
        let mut valid = false;
        for mut item in ty.group()?.list()? {
            if let K::StringLit(label) = &item.split(1).items[0].kind {
                if !item.take(K::Eq) || item.text().parse::<i8>().is_err() { return Err(bad("Enum8 definition")); }
                valid |= value.v == V::Varchar(label.clone());
            }
        }
        ty.finish()?;
        if !valid { return Err(bad("unknown Enum8 label")); }
        Ok(Cell::new("Enum8", value.v))
    } else if ty.is("string") { Ok(Cell::text(render(&value.v)?)) }
    else { cast_integer(&value.v, ty.text()) }
}

fn render(v: &V) -> Result<String> {
    Ok(match v {
        V::Varchar(s) => s.clone(),
        V::Integer(n) => n.to_string(),
        V::BigInt(n) => n.to_string(),
        V::Double(n) if n.is_nan() => "nan".into(),
        V::Double(n) => n.to_string(),
        V::Decimal { coeff, scale } => decimal::format_decimal(*coeff, *scale),
        V::Array(items) => {
            let values = items.iter().map(|v| if let V::Varchar(s) = v {
                let mut out = String::new();
                crate::sql::json::write_json_string(&mut out, s);
                Ok(out)
            } else { render(v) }).collect::<Result<Vec<_>>>()?;
            format!("[{}]", values.join(","))
        }
        V::Null => "null".into(),
        _ => return Err(bad("unsupported string conversion")),
    })
}

fn string(c: &Cell) -> Result<&str> {
    if let V::Varchar(s) = &c.v { Ok(s) } else { Err(bad("string required")) }
}

fn items(c: &Cell) -> Result<&[V]> {
    if let V::Array(v) = &c.v { Ok(v) } else { Err(bad("array required")) }
}

fn nanos(c: &Cell) -> Result<i128> {
    if let V::TimestampTz(ns) = c.v { Ok(ns.into()) } else { Err(bad("DateTime required")) }
}

fn datetime(ns: i128) -> Result<Cell> {
    Ok(Cell::new("DateTime64", V::TimestampTz(i64::try_from(ns).map_err(|_| overflow())?)))
}

pub(super) fn scalar(name: &str, args: Vec<Cell>) -> Result<Cell> {
    let args = args.as_slice();
    match (name, args) {
        ("currentdatabase", []) => Ok(Cell::text("default")),
        ("tostring" | "tojsonstring", [v]) => Ok(Cell::text(render(&v.v)?)),
        ("totypename", [v]) => Ok(Cell::text(&v.ty)),
        ("tonullable", [v]) => Ok(Cell::new(format!("Nullable({})",inner(&v.ty)), v.v.clone())),
        ("assumenotnull", [v]) => Ok(Cell::new(inner(&v.ty), if v.v.is_null() { default_value(inner(&v.ty)) } else { v.v.clone() })),
        ("tolowcardinality", [v]) => Ok(Cell::new(format!("LowCardinality({})", v.ty), v.v.clone())),
        ("isnotnull", [v]) => Ok(Cell::boolean(!v.v.is_null())),
        ("isnull", [v]) => Ok(Cell::boolean(v.v.is_null())),
        ("ifnull", [v, alt]) => Ok(if v.v.is_null() { alt.clone() } else { v.clone() }),
        ("multiif" | "if", args) if args.len() >= 3 && args.len() % 2 == 1 => {
            for pair in args.as_chunks::<2>().0 {
                if pair[0].truth() { return Ok(pair[1].clone()); }
            }
            Ok(args[args.len()-1].clone())
        }
        ("touint64", [v]) => cast_integer(&v.v, "UInt64"),
        ("touint32", [v]) => cast_integer(&v.v, "UInt32"),
        ("toint64", [v]) => cast_integer(&v.v, "Int64"),
        ("accuratecastornull", [v, t]) => {
            let ty = string(t)?;
            let c = cast_integer(&v.v, ty);
            Ok(Cell::new(format!("Nullable({ty})"), c.map_or(V::Null, |v| v.v)))
        }
        ("intdiv" | "modulo", [a,b]) => {
            let (x,y) = (integer(&a.v)?, integer(&b.v)?);
            if y == 0 { return Err(error(Code::DivisionByZero, "zero divisor")); }
            let ty = if x < 0 || y < 0 { a.ty.trim_start_matches('U') } else { &a.ty };
            int_cell(if name == "intdiv" { x/y } else { x%y }, ty)
        }
        ("todecimal64", [v, scale]) => {
            let scale = u8::try_from(integer(&scale.v)?).map_err(|_| overflow())?;
            if scale > 18 { return Err(overflow()); }
            let s = render(&v.v)?;
            let (n,_,from) = decimal::parse_decimal_literal(s.trim_start_matches('-'), s.starts_with('-'))?;
            let coeff = if from > scale { n / 10i128.pow((from-scale).into()) } else { decimal::rescale(n, from, scale)? };
            decimal::check_precision(coeff, 18)?;
            Ok(Cell::new(format!("Decimal64({scale})"), V::Decimal { coeff, scale }))
        }
        ("isnan" | "isinfinite" | "isfinite", [v]) => {
            let V::Double(x) = v.v else { return Err(bad("float required")); };
            Ok(Cell::boolean(match name { "isnan" => x.is_nan(), "isinfinite" => x.is_infinite(), _ => x.is_finite() }))
        }
        ("length", [v]) => int_cell(string(v)?.len() as i128, "UInt64"),
        ("lengthutf8", [v]) => int_cell(string(v)?.chars().count() as i128, "UInt64"),
        ("tofixedstring", [v,len]) => {
            let n = usize::try_from(integer(&len.v)?).map_err(|_| overflow())?;
            let mut s = string(v)?.to_owned();
            if n > MAX_ROWS || n < s.len() { return Err(bad("invalid FixedString length")); }
            s.extend(std::iter::repeat_n('\0', n - s.len()));
            Ok(Cell::new(format!("FixedString({n})"), V::Varchar(s)))
        }
        ("hex", [v]) => Ok(Cell::text(string(v)?.bytes().map(|b| format!("{b:02X}")).collect::<String>())),
        ("toipv4", [v]) => Ok(Cell::new("IPv4", V::Varchar(string(v)?.parse::<std::net::Ipv4Addr>().map_err(|_| bad("invalid IPv4"))?.to_string()))),
        ("todatetime64", [v, scale, zone]) => {
            if string(zone)? != "UTC" { return Err(unsupported("only UTC supported")); }
            let precision = u8::try_from(integer(&scale.v)?).map_err(|_| overflow())?;
            if precision > 9 { return Err(overflow()); }
            datetime(parse_timestamp_ns(string(v)?, false, precision)?.into())
        }
        ("todatetime", [v,zone]) => {
            if string(zone)? != "UTC" { return Err(unsupported("only UTC supported")); }
            datetime(parse_timestamp_ns(string(v)?, false, 0)?.into())
        }
        ("fromunixtimestamp64nano", [v,zone]) if string(zone)? == "UTC" => datetime(integer(&v.v)?),
        ("tounixtimestamp64nano", [v]) => int_cell(nanos(v)?, "Int64"),
        ("tounixtimestamp", [v]) => int_cell(nanos(v)?.div_euclid(1_000_000_000), "UInt32"),
        ("tostartofminute", [v]) => datetime(nanos(v)?.div_euclid(60_000_000_000)*60_000_000_000),
        ("datediff", [unit,a,b]) => {
            let width = match string(unit)? {
                "day" => 86_400_000_000_000, "hour" => 3_600_000_000_000,
                "minute" => 60_000_000_000, "second" => 1_000_000_000,
                _ => return Err(unsupported("dateDiff unit")),
            };
            int_cell(nanos(b)?.div_euclid(width) - nanos(a)?.div_euclid(width), "Int64")
        }
        ("tuple", args) => Ok(tuple(args.to_vec())),
        ("tupleelement", [a,b]) => element(a,b),
        ("map", [k,v,..]) if args.len().is_multiple_of(2) =>
            Ok(Cell::new(format!("Map({},{})", k.ty,v.ty), V::Array(args.iter().map(|c| c.v.clone()).collect()))),
        ("arrayzip", [a, ..]) => {
            let size = items(a)?.len();
            let mut rows = vec![vec![]; size];
            for c in args {
                let ty = array_type(&c.ty)?;
                let values = items(c)?;
                if values.len() != size { return Err(bad("arrayZip length mismatch")); }
                for (r,v) in rows.iter_mut().zip(values) { r.push(Cell::new(ty,v.clone())); }
            }
            Ok(array(rows.into_iter().map(tuple).collect()))
        }
        ("arraysum", [a]) => {
            let sum = items(a)?.iter().try_fold(0i128, |n,v| n.checked_add(integer(v)?).ok_or_else(overflow))?;
            int_cell(sum, if array_type(&a.ty)?.starts_with('U') { "UInt64" } else { "Int64" })
        }
        ("arraysort", [a]) => {
            let mut values = items(a)?.to_vec();
            values.sort_by(compare);
            Ok(Cell::new(&a.ty, V::Array(values)))
        }
        ("jsonextractuint", [s,k]) => {
            let key = string(k)?;
            let doc = parse_json(string(s)?).ok();
            let n = match doc.as_ref().and_then(|d| d.get(key)) {
                Some(JsonVal::Int(n)) if u64::try_from(*n).is_ok() => *n,
                _ => 0,
            };
            int_cell(n, "UInt64")
        }
        _ => Err(error(Code::UndefinedFunction, format!("unsupported function or arity: {name}"))),
    }
}

impl Context<'_> {
    pub(super) fn aggregate(self, name: &str, args: Tokens, params: &[Cell]) -> Result<Cell> {
        let exprs = if args.empty() || args.text() == "*" { vec![] } else { args.list()? };
        let width = exprs.len();
        let valid = match name {
            "count" => width <= 1,
            "sumif" | "sumarrayif" | "argmax" | "argmin" => width == 2,
            "windowfunnel" => width >= 2 && params.len() == 1,
            "quantile" | "quantileexact" => width == 1 && params.len() == 1,
            _ => width == 1,
        };
        if !valid { return Err(bad("invalid aggregate arguments")); }
        if name == "count" && width == 0 { return int_cell(self.rows.len() as i128, "UInt64"); }
        let mut values = Vec::new();
        let mut ty = None;
        for row in self.rows {
            let ctx = Context { row, ..self };
            let cells = exprs.iter().map(|e| ctx.eval(*e)).collect::<Result<Vec<_>>>()?;
            ty.get_or_insert_with(|| cells[0].ty.clone());
            if cells[0].v.is_null() { continue; }
            if matches!(name, "sumif" | "sumarrayif") && !cells[1].truth() { continue; }
            values.push(cells);
        }
        let ty = match ty {
            Some(t) => t,
            None => self.eval(exprs[0])?.ty,
        };
        match name {
            "count" => int_cell(values.len() as i128, "UInt64"),
            "countif" => int_cell(values.iter().filter(|r| r[0].truth()).count() as i128, "UInt64"),
            "uniq" | "uniqexact" => {
                let set: HashSet<_> = values.iter().map(|r| SqlKey::from_value(&r[0].v)).collect();
                int_cell(set.len() as i128, "UInt64")
            }
            "grouparray" | "groupuniqarray" => {
                let mut seen = HashSet::new();
                let vals = values.into_iter().map(|mut r| r.remove(0).v)
                    .filter(|v| name == "grouparray" || seen.insert(SqlKey::from_value(v))).collect();
                Ok(Cell::new(format!("Array({})",inner(&ty)), V::Array(vals)))
            }
            "argmax" | "argmin" | "any" => {
                let selected = if name == "any" { values.first() } else {
                    values.iter().filter(|r| !r[1].v.is_null()).max_by(|a,b| {
                        let order = compare(&a[1].v, &b[1].v);
                        if name == "argmax" { order } else { order.reverse() }
                    })
                };
                Ok(selected.map_or_else(|| Cell::new(&ty, default_value(&ty)), |r| r[0].clone()))
            }
            "quantile" | "quantileexact" => {
                let p = match &params[0].v { V::Double(p) => *p, n => integer(n)? as f64 };
                if !(0.0..=1.0).contains(&p) || values.is_empty() { return Err(bad("invalid quantile")); }
                values.sort_by(|a,b| compare(&a[0].v,&b[0].v));
                if name == "quantileexact" {
                    let i = ((p * values.len() as f64) as usize).min(values.len()-1);
                    Ok(values[i][0].clone())
                } else {
                    let pos = p * (values.len()-1) as f64;
                    let a = integer(&values[pos.floor() as usize][0].v)? as f64;
                    let b = integer(&values[pos.ceil() as usize][0].v)? as f64;
                    Ok(Cell::new("Float64", V::Double(a+(b-a)*pos.fract())))
                }
            }
            "windowfunnel" => {
                let window = integer(&params[0].v)?;
                values.sort_by(|a,b| compare(&a[0].v, &b[0].v));
                let mut starts = vec![None; width-1];
                for row in values {
                    let t = integer(&row[0].v)?;
                    for j in 0..starts.len() {
                        if !row[j+1].truth() { continue; }
                        if j == 0 { starts[0] = Some(t); }
                        else if let Some(start) = starts[j-1] && t-start <= window { starts[j] = Some(start); }
                    }
                }
                int_cell(starts.iter().take_while(|s| s.is_some()).count() as i128, "UInt8")
            }
            _ => {
                let mut sum = 0i128;
                for r in &values {
                    let val = if name == "sumarrayif" { scalar("arraysum", vec![r[0].clone()])? } else { r[0].clone() };
                    sum = sum.checked_add(integer(&val.v)?).ok_or_else(overflow)?;
                }
                let input = if name == "sumarrayif" { array_type(&ty)? } else { inner(&ty) };
                let input = if name == "summerge" {
                    input.strip_prefix("AggregateFunction(sum,").and_then(|t| t.strip_suffix(')'))
                        .ok_or_else(|| bad("sumMerge requires a sum state"))?
                } else { input };
                let output = if input.starts_with('U') { "UInt64" } else { "Int64" };
                let mut result = int_cell(sum, output)?;
                if name == "sumstate" {
                    result.ty = format!("AggregateFunction(sum,{ty})");
                } else if name == "sumornull" || ty.starts_with("Nullable(") {
                    result.ty = format!("Nullable({output})");
                    if values.is_empty() { result.v = V::Null; }
                }
                Ok(result)
            }
        }
    }
}
