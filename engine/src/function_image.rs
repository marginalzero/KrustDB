//! q's observable representation of function values. The native execution
//! program stays private so its register layout can evolve independently.
use crate::parse::{Expr, Node, Statement};
use crate::value::Lambda;
use crate::{Builtin, Column, ErrorKind, QError, Sym, Value, ops};

struct Image<'a> {
    lambda: &'a Lambda,
    locals: Vec<String>,
    globals: Vec<String>,
    constants: Vec<Value>,
    code: Vec<u8>,
    positions: Vec<i64>,
    live: usize,
    peak: usize,
}

impl Image<'_> {
    fn emit(&mut self, pos: usize, bytes: &[u8]) {
        self.code.extend_from_slice(bytes);
        self.positions.resize(self.code.len(), pos as i64);
    }

    fn push(&mut self) {
        self.live += 1;
        self.peak = self.peak.max(self.live);
    }

    fn indexed(&mut self, pos: usize, base: u8, short: u8, n: usize) -> Result<(), QError> {
        let n = u8::try_from(n).map_err(|_| ops::limit())?;
        if n < short {
            self.emit(pos, &[base + n]);
        } else {
            self.emit(pos, &[base + short, n]);
        }
        self.push();
        Ok(())
    }

    fn local(&self, name: &str) -> Option<usize> {
        self.lambda
            .syntax
            .params
            .iter()
            .position(|s| s == name)
            .map(|i| i + 1)
            .or_else(|| self.locals.iter().position(|s| s == name).map(|i| i + 9))
    }

    fn literal(&mut self, pos: usize, v: &Value) -> Result<(), QError> {
        let op = match v {
            Value::List(x) if x.is_empty() => 11,
            Value::Long(0) => 12,
            Value::Long(1) => 13,
            Value::Symbol(s) if s.is_empty() => 15,
            Value::Unit => 16,
            Value::Hole => 17,
            _ => {
                let idx = self
                    .constants
                    .iter()
                    .position(|x| x.type_code() == v.type_code() && ops::matches(x, v))
                    .unwrap_or_else(|| {
                        self.constants.push(v.clone());
                        self.constants.len() - 1
                    });
                return self.indexed(pos, 160, 94, idx);
            }
        };
        self.emit(pos, &[op]);
        self.push();
        Ok(())
    }

    fn node(&mut self, node: &Node) -> Result<(), QError> {
        let pos = node.span.start;
        match &node.expr {
            Expr::Name(name) => {
                if name == ".z.s" {
                    return self.indexed(pos, 96, 31, 0);
                }
                if let Some(slot) = self.local(name) {
                    return self.indexed(pos, 96, 31, slot);
                }
                if let Some(b) = Builtin::from_name(name) {
                    return self.literal(pos, &Value::Function(b));
                }
                let index = self
                    .globals
                    .iter()
                    .skip(1)
                    .position(|n| n == name)
                    .map(|i| i + 1)
                    .unwrap_or_else(|| {
                        self.globals.push(name.clone());
                        self.globals.len() - 1
                    });
                self.indexed(pos, 128, 31, index)
            }
            Expr::Lit(value) => self.literal(pos, value),
            Expr::Assign(name, rhs) if self.local(name).is_some() => {
                self.node(rhs)?;
                let slot = u8::try_from(self.local(name).expect("known local"))
                    .map_err(|_| ops::limit())?;
                self.emit(pos, &[3, slot]);
                Ok(())
            }
            Expr::Return(value) | Expr::Signal(value) => {
                self.node(value)?;
                self.emit(pos, &[u8::from(matches!(node.expr, Expr::Signal(_)))]);
                Ok(())
            }
            Expr::Apply(f, args) => {
                for arg in args.iter().rev() {
                    self.node(arg)?;
                }
                let b = match &f.expr {
                    Expr::Lit(Value::Function(b)) => Some(*b),
                    Expr::Name(name) if self.local(name).is_none() => Builtin::from_name(name),
                    _ => None,
                };
                if let Some((tag, opcode)) = b.and_then(Builtin::opcode)
                    && ((tag == 101 && args.len() == 1) || (tag == 102 && args.len() == 2))
                    && opcode < 32
                    && !args.iter().any(|a| a.expr == Expr::Lit(Value::Hole))
                {
                    self.peak = self.peak.max(self.live + 1);
                    self.emit(
                        f.span.start,
                        &[if tag == 101 { 32 + opcode } else { 64 + opcode }],
                    );
                } else {
                    self.node(f)?;
                    let argc = u8::try_from(args.len()).map_err(|_| ops::limit())?;
                    self.emit(pos, &[10, argc]);
                    self.live -= 1;
                }
                self.live = self.live - args.len() + 1;
                Ok(())
            }
            _ => Err(QError::new(ErrorKind::Nyi)),
        }
    }
}

pub(crate) fn inspect(f: &Lambda) -> Result<Value, QError> {
    let syntax = &f.syntax;
    if syntax
        .parameter_patterns
        .iter()
        .any(|n| !matches!(n.expr, Expr::Name(_)))
    {
        return Err(QError::new(ErrorKind::Nyi));
    }
    let mut image = Image {
        lambda: f,
        locals: Vec::new(),
        globals: vec![f.namespace.trim_start_matches('.').into()],
        constants: Vec::new(),
        code: Vec::new(),
        positions: Vec::new(),
        live: 0,
        peak: 0,
    };
    for stmt in &syntax.body {
        if let Statement::Expr(n) | Statement::Return(n) = stmt {
            crate::parse::each_node(n, &mut |node| {
                if let Expr::Assign(name, _) = &node.expr
                    && syntax.locals.contains(name)
                    && !syntax.params.contains(name)
                    && !image.locals.contains(name)
                {
                    image.locals.push(name.clone());
                }
            });
        }
    }
    for (i, stmt) in syntax.body.iter().enumerate() {
        let pos = match stmt {
            Statement::Expr(n) | Statement::Return(n) => n.span.start,
            _ => syntax.origin,
        };
        if i > 0 {
            image.emit(pos, &[2]);
            image.live -= 1;
        }
        match stmt {
            Statement::Empty => image.literal(pos, &Value::Unit)?,
            Statement::Expr(n) => image.node(n)?,
            Statement::Return(n) => {
                image.node(n)?;
                image.emit(pos, &[0]);
            }
        }
    }
    if image.code.is_empty() {
        image.literal(syntax.origin, &Value::Unit)?;
    }
    if image.code.len() == 1 {
        image.positions[0] = 0;
    }
    let peak = u8::try_from(image.peak).map_err(|_| ops::limit())?;
    image.emit(syntax.origin, &[0, peak]);
    let symbols = |names: &[String]| ops::symbols(names.iter().map(|n| Sym::from_name_key(n)));
    let mut slots = vec![
        Value::Vector(Column::Bytes(image.code.into())),
        symbols(&syntax.params),
        symbols(&image.locals),
        symbols(&image.globals),
    ];
    slots.extend(image.constants);
    let (path, line) = syntax.script.as_ref().map_or((&[][..], 0), |(path, line)| {
        (path.as_os_str().as_encoded_bytes(), *line as i64)
    });
    slots.extend([
        Value::Vector(Column::Longs(image.positions.into())),
        Value::List(Vec::new().into()),
        Value::Vector(Column::Chars(path.to_vec().into())),
        Value::Long(line),
        Value::Vector(Column::Chars(syntax.source.as_bytes().to_vec().into())),
    ]);
    Ok(Value::List(slots.into()))
}
