//! Remote reval evaluates data and in-memory queries. Its primitive dispatch
//! uses the same pure array kernels as the regular evaluator.
use super::*;

fn no_update(session: &Session, name: &str) -> QError {
    let path = session.qualify(name);
    let (parent, leaf) = path.rsplit_once('.').unwrap_or((".", &path));
    let parent = if parent.is_empty() { "." } else { parent };
    QError::with_text(ErrorKind::Access, format!("noupdate: `{parent} `{leaf}"))
}

fn access() -> QError {
    QError::new(ErrorKind::Access)
}

impl Database {
    pub(super) fn reval(&mut self, session: &mut Session, tree: &Value) -> Result<Value, QError> {
        let node = parse::from_tree(tree)?;
        if self.context().origin == Origin::Local {
            return self.eval(session, &node);
        }
        let previous = std::mem::replace(&mut self.restricted_eval, true);
        let result =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.eval(session, &node)));
        self.restricted_eval = previous;
        result.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    }

    fn restricted_name(&self, session: &Session, name: &str) -> Result<Value, QError> {
        if let Some(frame) = self.frames.last()
            && let Some(value) = frame
                .columns
                .as_ref()
                .and_then(|c| c.get(name))
                .or_else(|| frame.vars.get(name))
        {
            return Ok(value.clone());
        }
        let key = session.qualify(name);
        if self.views.contains_key(&key) {
            return Err(access());
        }
        self.globals
            .get(&key)
            .cloned()
            .or_else(|| Builtin::from_name(name).map(Value::Function))
            .ok_or_else(|| QError::name(name))
    }

    pub(super) fn eval_restricted(
        &mut self,
        session: &mut Session,
        node: &Node,
    ) -> Result<Value, QError> {
        let result = match &node.expr {
            Expr::Lit(v) => Ok(v.clone()),
            Expr::Name(name) => self.restricted_name(session, name),
            Expr::BoundName(name) => self.frame_binding(name).unwrap_or_else(||
                self.globals.get(&session.qualify(name)).cloned().ok_or_else(|| QError::name(name))),
            Expr::Seq(items) => {
                let mut value = Value::Unit;
                for item in items {
                    value = self.eval(session, item)?;
                }
                Ok(value)
            }
            Expr::Apply(callable, items) => {
                let mut args = Vec::with_capacity(items.len());
                for item in items.iter().rev() {
                    args.push(self.eval(session, item)?);
                }
                args.reverse();
                let function = self.eval(session, callable)?;
                self.apply_restricted(session, &function, args)
            }
            Expr::Assign(n, _) | Expr::Amend(n, ..) | Expr::View(n, ..) => {
                Err(no_update(session, n))
            }
            _ => Err(access()),
        }?;
        if matches!(result, Value::Disk(_)) {
            return Err(access());
        }
        Ok(result)
    }

    pub(super) fn apply_restricted(
        &mut self,
        session: &mut Session,
        f: &Value,
        mut args: Vec<Value>,
    ) -> Result<Value, QError> {
        use Builtin as B;
        let Value::Function(op) = f else {
            return Err(access());
        };
        match (*op, args.as_slice()) {
            (B::System, _) => Err(QError::with_text(ErrorKind::Access, "sys")),
            (B::Set, [Value::Symbol(name), _]) => Err(no_update(session, &name.name_key())),
            (B::Hopen, [port @ (Value::Int(_) | Value::Long(_))]) => self.hopen(port),
            (B::Find, [_, _, _, _, ..]) if args.len() <= 6 => {
                if let Value::Symbol(name) = &args[0] {
                    if name.starts_with_byte(b':') {
                        return Err(access());
                    }
                    args[0] = self.restricted_name(session, &name.name_key())?;
                }
                if !matches!(args[0], Value::Table(_) | Value::Dict(_)) {
                    return Err(access());
                }
                self.functional_select(session, args)
            }
            (B::Dict, [Value::Symbol(name), _, _, _]) => Err(no_update(session, &name.name_key())),
            (B::Dict, [Value::Table(_) | Value::Dict(_), _, _, _]) => {
                self.functional_modify(session, args)
            }
            (B::Enlist, _) => Ok(ops::list::enlist(args)),
            (B::Dict, [left, _]) if ops::as_long(left).is_some_and(|n| n < 0) => Err(access()),
            (_, [x]) => ops::monad(*op, x),
            (_, [x, y]) => ops::dyad(*op, x, y),
            _ => Err(access()),
        }
    }
}
