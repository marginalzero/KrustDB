use super::{*, expr::{Cell, Context, compare, aggregate_name}, functions::{integer, array_type}};
use std::cmp::Ordering;

const CLAUSES: &[&str] = &["prewhere", "where", "group", "order", "limit", "qualify", "having"];

fn count(p: &mut Tokens) -> Result<usize> {
    if p.empty() { return Err(p.syntax("missing count")); }
    p.split(1).text().parse().map_err(|_| bad("invalid count"))
}

fn relation_name(p: &mut Tokens) -> Result<String> {
    let mut name = p.ident()?;
    if p.take(K::Dot) { name.push('.'); name.push_str(&p.ident()?); }
    Ok(name)
}

fn aggregate(p: Tokens) -> bool {
    p.items.windows(2).any(|w| matches!(&w[0].kind, K::Ident(s) if aggregate_name(s)) && w[1].kind == K::LParen)
}

fn column(expr: Tokens) -> String {
    match expr.items.last().map(|t| &t.kind) {
        Some(K::Ident(s) | K::QuotedIdent(s)) => s.clone(),
        _ => expr.text().to_owned(),
    }
}

#[derive(Clone, Copy)]
struct Order<'a> {
    expr: Tokens<'a>,
    desc: bool,
    first: bool,
}

fn order(mut p: Tokens) -> Result<Order> {
    let expr = p.clause(&["asc","desc","nulls"]);
    let desc = p.eat("desc");
    if !desc { p.eat("asc"); }
    let mut first = false;
    if p.eat("nulls") {
        first = p.eat("first");
        if !first { p.need("last")?; }
    }
    p.finish()?;
    Ok(Order { expr, desc, first })
}

struct Output {
    row: Row,
    keys: Row,
    partition: RowKey,
}

impl ClickHouseSession {
    fn source(&self, db: &Database, p: &mut Tokens) -> Result<Block> {
        let mut alias = String::new();
        let mut block = if p.items.first().is_some_and(|t| t.kind == K::LParen) {
            self.select(db, p.group()?)?
        } else if p.eat("numbers") {
            let mut arg = p.group()?;
            let n = count(&mut arg)?;
            arg.finish()?;
            Block::numbers(n)?
        } else {
            let name = relation_name(p)?;
            alias = name.clone();
            if name == "system.columns" {
                let mut block = Block {
                    columns: ["database","table","name","type"].map(|s| Column::new(s,"String")).to_vec(),
                    rows: vec![],
                };
                for (table,t) in &self.tables {
                    for col in &t.block.columns {
                        block.rows.push(vec![V::Varchar("default".into()), V::Varchar(table.clone()),
                            V::Varchar(col.name.clone()), V::Varchar(col.type_name.clone())]);
                    }
                }
                block
            } else {
                let t = self.tables.get(&name).ok_or_else(|| error(Code::UndefinedTable, name))?;
                let mut block = t.block.clone();
                if p.eat("final") {
                    let (key, version) = t.replace.ok_or_else(|| unsupported("FINAL requires ReplacingMergeTree"))?;
                    block.rows.sort_by(|a,b| compare(&a[key], &b[key]).then_with(|| compare(&b[version], &a[version])));
                    block.rows.dedup_by(|a,b| a[key] == b[key]);
                }
                if p.eat("sample") && count(p)? != 1 { return Err(unsupported("only full SAMPLE supported")); }
                block
            }
        };
        if p.eat("as") || (!p.empty() && !["all","left","inner","any","cross","join","asof","on"].iter().any(|s| p.is(s))) {
            alias = p.ident()?;
        }
        for c in &mut block.columns { c.qualifier.clone_from(&alias); }
        Ok(block)
    }

    fn read_sources(&self, db: &Database, mut p: Tokens, vars: &HashMap<String, Cell>) -> Result<Block> {
        let left = self.source(db, &mut p)?;
        if p.empty() { return Ok(left); }
        let asof = p.eat("asof");
        p.eat("all");
        let outer = p.eat("left");
        let any = p.eat("any");
        p.eat("all");
        p.eat("inner");
        let cross = p.eat("cross");
        p.need("join")?;
        let right = self.source(db, &mut p)?;
        if !cross { p.need("on")?; } else { p.finish()?; }
        let mut columns = left.columns;
        let pad: Row = right.columns.iter().map(|c| if self.join_use_nulls { V::Null } else { default_value(&c.type_name) }).collect();
        columns.extend(right.columns.into_iter().map(|mut c| {
            if outer && self.join_use_nulls && !c.nullable() { c.type_name = format!("Nullable({})", c.type_name); }
            c
        }));
        let mut inequality = p;
        let nearest = if asof {
            inequality.until(|t| matches!(t.kind,K::Lt|K::LtEq|K::Gt|K::GtEq));
            if inequality.empty() { return Err(p.syntax("ASOF requires inequality")); }
            let backward = matches!(inequality.split(1).items[0].kind, K::Gt | K::GtEq);
            Some((backward, inequality.clause(&["and"])))
        } else { None };
        let mut rows = vec![];
        for l in left.rows {
            let mut best = None;
            let mut selected = None;
            let start = rows.len();
            for r in &right.rows {
                let mut row = l.clone();
                row.extend_from_slice(r);
                let ctx = Context { db, session: self, columns: &columns, row: &row, rows: &[], vars, depth: 0 };
                if !cross && !ctx.eval(p)?.truth() { continue; }
                if let Some((backward, expr)) = nearest {
                    let time = integer(&ctx.eval(expr)?.v)?;
                    if best.is_none_or(|prev| if backward { time >= prev } else { time <= prev }) {
                        best = Some(time);
                        selected = Some(row);
                    }
                } else {
                    rows.push(row);
                    if any { break; }
                }
                if rows.len() > MAX_ROWS { return Err(error(Code::ProgramLimitExceeded, "join exceeds row limit")); }
            }
            if let Some(row) = selected { rows.push(row); }
            if outer && rows.len() == start {
                let mut row = l;
                row.extend_from_slice(&pad);
                rows.push(row);
            }
        }
        Ok(Block { columns, rows })
    }

    // Use the native SQL engine's peer groups and frame membership calculations.
    fn windows(&self, db: &Database, query: Tokens) -> Result<Block> {
        let mut session = SqlSession::new();
        for (name, t) in &self.tables {
            let fields: Vec<SqlField> = t.block.columns.iter().map(|c|
                Ok(SqlField::computed(&c.name, native_type(&c.type_name)?, c.nullable()))
            ).collect::<Result<_>>()?;
            let mut rows = t.block.rows.clone();
            for row in &mut rows {
                for (v, f) in row.iter_mut().zip(&fields) { *v = v.coerce_to(f.data_type)?; }
            }
            session.register_native_table(name, fields, rows)?;
        }
        let res = db.evaluate_sql(&mut session, query.text())?;
        let mut p = query;
        p.need("select")?;
        let projection = p.clause(&["from"]).list()?;
        let mut columns = vec![];
        for (expr, f) in projection.iter().zip(&res.fields) {
            let ty = match f.data_type {
                SqlType::BigInt if expr.is("dense_rank") || expr.is("row_number") || expr.is("rank") => "UInt64",
                SqlType::BigInt => "Int64",
                SqlType::Integer => "Int32",
                SqlType::Varchar => "String",
                _ => return Err(unsupported("window result type")),
            };
            let nullable = f.nullable && !expr.is("laginframe") && ty != "UInt64";
            columns.push(Column::new(&f.name, if nullable { format!("Nullable({ty})") } else { ty.into() }));
        }
        Ok(Block { columns, rows: res.rows })
    }

    pub(super) fn select(&self, db: &Database, mut p: Tokens) -> Result<Block> {
        let mut tail = p;
        let first = tail.clause(&["union","intersect"]);
        if !tail.empty() {
            let union = tail.eat("union");
            if !union { tail.need("intersect")?; }
            let all = tail.eat("all");
            if !all { tail.need("distinct")?; }
            let mut a = self.select(db,first)?;
            let b = self.select(db,tail)?;
            if a.columns.len() != b.columns.len() { return Err(bad("set width mismatch")); }
            if union { a.rows.extend(b.rows); }
            else {
                if all { return Err(unsupported("INTERSECT ALL")); }
                let keys: HashSet<_> = b.rows.iter().map(|r| RowKey::from_values(r)).collect();
                a.rows.retain(|r| keys.contains(&RowKey::from_values(r)));
            }
            if !all {
                let mut seen = HashSet::new();
                a.rows.retain(|r| seen.insert(RowKey::from_values(r)));
            }
            return Ok(a);
        }
        if p.items.iter().any(|t| t.is_keyword("over") || t.is_keyword("qualify")) {
            return self.windows(db, p);
        }
        let mut vars = HashMap::new();
        if p.eat("with") {
            for mut def in p.clause(&["select"]).list()? {
                let expr = def.clause(&["as"]);
                def.need("as")?;
                let name = def.ident()?;
                def.finish()?;
                let ctx = Context { db, session: self, columns: &[], rows: &[], row: &[], vars: &vars, depth: 0 };
                vars.insert(name, ctx.eval(expr)?);
            }
        }
        if !p.eat("select") { return Err(unsupported("expected a read-only SELECT")); }
        let mut projection = p.clause(&["from","where","group","order","limit"]);
        let mut block = if p.eat("from") {
            self.read_sources(db,p.clause(CLAUSES),&vars)?
        } else { Block::singleton() };
        let mut filters = vec![];
        if p.eat("prewhere") { filters.push(p.clause(CLAUSES)); }
        if p.eat("where") { filters.push(p.clause(CLAUSES)); }
        for filter in filters {
            let mut kept = Vec::new();
            for row in block.rows {
                let ctx = Context { db, session: self, columns: &block.columns, rows: &[], row: &row, vars: &vars, depth: 0 };
                if ctx.eval(filter)?.truth() { kept.push(row); }
            }
            block.rows = kept;
        }
        if projection.take(K::Star) {
            let skip = if projection.eat("except") { projection.names()? } else { vec![] };
            projection.finish()?;
            p.finish()?;
            let positions: Vec<_> = block.columns.iter().enumerate()
                .filter_map(|(i,c)| (!skip.contains(&c.name)).then_some(i)).collect();
            return Ok(Block {
                columns: positions.iter().map(|&i| block.columns[i].clone()).collect(),
                rows: block.rows.iter().map(|r| positions.iter().map(|&i| r[i].clone()).collect()).collect(),
            });
        }
        let mut expressions = Vec::new();
        for mut item in projection.list()? {
            let mut expr = item.clause(&["as"]);
            let label = if item.eat("as") {
                let name = item.ident()?;
                item.finish()?;
                name
            } else if expr.items.len() >= 2 && expr.items[expr.items.len()-2].kind == K::RParen &&
                matches!(expr.items.last().map(|t| &t.kind), Some(K::Ident(_) | K::QuotedIdent(_))) {
                let value = expr.split(expr.items.len()-1);
                let name = expr.ident()?;
                expr = value;
                name
            } else { column(expr) };
            expressions.push((expr, label));
        }
        let mut keys = Vec::new();
        let mut rollup = false;
        if p.eat("group") {
            p.need("by")?;
            if p.eat("all") {
                keys.extend(expressions.iter().filter_map(|(e,_)| (!aggregate(*e)).then_some(*e)));
            } else {
                keys = p.clause(&["order","limit","with"]).list()?;
            }
            if p.eat("with") { p.need("rollup")?; rollup = true; }
        }
        let mut orders = vec![];
        let mut order_all = false;
        let mut fill = None;
        if p.eat("order") {
            p.need("by")?;
            order_all = p.eat("all");
            if !order_all {
                for item in p.clause(&["limit","with"]).list()? { orders.push(order(item)?); }
            }
            if p.eat("with") {
                p.need("fill")?;
                p.need("from")?;
                let from = count(&mut p)?;
                p.need("to")?;
                let to = count(&mut p)?;
                let step = if p.eat("step") { count(&mut p)? } else { 1 };
                if to.saturating_sub(from) > MAX_ROWS || step == 0 { return Err(bad("invalid fill range")); }
                fill = Some((from,to,step));
            }
        }
        let mut by = Vec::new();
        let mut limit = usize::MAX;
        if p.eat("limit") {
            limit = count(&mut p)?;
            if p.eat("by") { by = p.list()?; p.split(p.items.len()); }
        }
        p.finish()?;
        let grouped = !keys.is_empty() || expressions.iter().any(|(e,_)| aggregate(*e));
        let mut groups: Vec<Vec<Row>> = Vec::new();
        if !keys.is_empty() {
            let mut indices = HashMap::new();
            for row in block.rows {
                let ctx = Context { db, session: self, columns: &block.columns, rows: &[], row: &row, vars: &vars, depth: 0 };
                let vals = keys.iter().map(|e| ctx.eval(*e).map(|c| c.v)).collect::<Result<Vec<_>>>()?;
                let start = if rollup { 0 } else { vals.len() };
                for n in start..=vals.len() {
                    let idx = *indices.entry(RowKey::from_values(&vals[..n])).or_insert_with(|| {
                        groups.push(vec![]);
                        groups.len()-1
                    });
                    groups[idx].push(row.clone());
                }
            }
        } else if grouped { groups.push(block.rows); }
        else { groups.extend(block.rows.into_iter().map(|r| vec![r])); }

        let mut columns = vec![];
        let mut output = Vec::new();
        let empty = groups.is_empty();
        if empty { groups.push(vec![]); }
        for rows in &groups {
            let mut bindings = vars.clone();
            let row = rows.first().map_or(&[][..], Vec::as_slice);
            let ctx = Context { db, session: self, columns: &block.columns, rows, row, vars: &vars, depth: 0 };
            let mut values = vec![None; expressions.len()];
            let mut explode = None;
            // Resolve forward and backward aliases. A pass must resolve at
            // least one remaining expression, otherwise report the bind error.
            loop {
                let mut progress = false;
                let mut pending = None;
                for (i, (expr, label)) in expressions.iter().enumerate() {
                    if values[i].is_some() { continue; }
                    let mut e = *expr;
                    let expand = e.eat("arrayjoin");
                    if expand {
                        let arg = e.group()?;
                        e.finish()?;
                        e = arg;
                    }
                    let c = match (Context { vars: &bindings, ..ctx }).eval(e) {
                        Ok(value) => value,
                        Err(e) if e.code() == Code::UndefinedColumn => { pending = Some(e); continue; }
                        Err(e) => return Err(e),
                    };
                    if expand && explode.replace(i).is_some() {
                        return Err(unsupported("multiple arrayJoin expressions"));
                    }
                    bindings.insert(label.clone(), c.clone());
                    values[i] = Some(c);
                    progress = true;
                }
                let Some(e) = pending else { break; };
                if !progress { return Err(e); }
            }
            let values: Vec<_> = values.into_iter().flatten().collect();
            if columns.is_empty() {
                for (i, ((_,label),c)) in expressions.iter().zip(&values).enumerate() {
                    let ty = if explode == Some(i) { array_type(&c.ty)? } else { &c.ty };
                    columns.push(Column::new(label, ty));
                }
            }
            if empty { break; }
            let ctx = Context { vars: &bindings, ..ctx };
            let mut row: Row = values.into_iter().map(|c| c.v).collect();
            let keys = if order_all { row.clone() } else {
                orders.iter().map(|o| ctx.eval(o.expr).map(|c| c.v)).collect::<Result<Vec<_>>>()?
            };
            let partition = RowKey::from_values(&by.iter().map(|e| ctx.eval(*e).map(|c| c.v)).collect::<Result<Vec<_>>>()?);
            if let Some(i) = explode {
                let V::Array(items) = std::mem::replace(&mut row[i], V::Null) else { return Err(bad("arrayJoin requires array")); };
                for v in items {
                    row[i] = v;
                    output.push(Output { row: row.clone(), keys: keys.clone(), partition: partition.clone() });
                }
            } else { output.push(Output { row, keys, partition }); }
            if output.len() > MAX_ROWS { return Err(error(Code::ProgramLimitExceeded, "output exceeds row limit")); }
        }
        output.sort_by(|a,b| {
            for (i,(x,y)) in a.keys.iter().zip(&b.keys).enumerate() {
                let desc = orders.get(i).is_some_and(|o| o.desc);
                let first = orders.get(i).is_some_and(|o| o.first);
                let cmp = if x.is_null() || y.is_null() { sort_cmp(x,y,desc,Some(first)) }
                    else if desc { compare(y,x) } else { compare(x,y) };
                if !cmp.is_eq() { return cmp; }
            }
            Ordering::Equal
        });
        let mut counts = HashMap::new();
        let mut rows = Vec::new();
        for out in output {
            let n = counts.entry(out.partition).or_insert(0);
            if *n < limit { rows.push(out.row); *n += 1; }
        }
        if let Some((from,to,step)) = fill {
            if columns.len() != 1 { return Err(unsupported("WITH FILL requires one column")); }
            let existing: HashSet<_> = rows.iter().map(|r| integer(&r[0])).collect::<Result<_>>()?;
            for i in (from..to).step_by(step) {
                if !existing.contains(&(i as i128)) { rows.push(vec![V::BigInt(i as i64)]); }
            }
            rows.sort_by(|a,b| compare(&a[0],&b[0]));
        }
        Ok(Block { columns, rows })
    }
}
