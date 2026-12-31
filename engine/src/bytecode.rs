//! Cached stack programs for closed arithmetic and control-flow lambdas.
//! Functions that need global state or other unsupported operators run in the evaluator.
use crate::{
    Builtin, QError, Value,
    eval::WorkerLimit,
    ops,
    parse::{Control, Expr, Node, Statement},
};

#[derive(Debug, PartialEq)]
pub(crate) struct Program {
    code: Vec<Op>,
    stack_size: usize,
    arity: usize,
    extra_slots: usize,
    call_depth: usize,
    callable_params: Vec<(usize, usize)>,
}
#[derive(Debug, PartialEq)]
enum Op {
    Load(usize),
    Store(usize),
    Drop,
    Jump(usize),
    JumpIfFalse(usize),
    BeginCount(usize),
    NextCount(usize),
    Return,
    Signal,
    Amend { indices: usize, op: Builtin },
    Const(Value),
    ApplyParam { slot: usize, nargs: usize },
    Call(std::sync::Arc<crate::parse::LambdaSyntax>),
    Unary(Builtin),
    Binary(Builtin),
}

pub(crate) fn simple(v: &Value) -> bool {
    (1..=19).contains(&v.type_code().unsigned_abs())
}

/// One operation on a Long argument. An operand without a constant
/// reads the argument, including when both operands refer to it.
#[derive(Clone, Copy)]
pub(crate) struct LongDyad {
    op: Builtin,
    left: Option<i64>,
    right: Option<i64>,
}

impl LongDyad {
    pub(crate) fn apply(self, x: i64) -> i64 {
        ops::num::long_op(self.op, self.left.unwrap_or(x), self.right.unwrap_or(x))
    }
}

fn pure_call(b: Builtin, argc: usize) -> Option<Op> {
    use Builtin as B;
    match (b, argc) {
        (B::Neg | B::Abs | B::Not | B::Floor | B::Sqrt | B::Signum, 1) => Some(Op::Unary(b)),
        (B::Add | B::Subtract | B::Multiply | B::Divide | B::Equal | B::Less | B::Greater
            | B::GreaterEqual | B::LessEqual | B::NotEqual | B::And | B::Or, 2) => Some(Op::Binary(b)),
        _ => None,
    }
}

impl Program {
    /// On a Long argument, every operand of this validated straight-line
    /// program is a Long. The three dyads preserve that type even on overflow.
    pub(crate) fn long_kernel(&self) -> bool {
        self.arity == 1 && self.preserves_longs(true)
    }

    /// Assume every argument is a Long. Inspect one level of statically
    /// bound calls, keeping the cost bounded even for shared callees.
    fn preserves_longs(&self, allow_calls: bool) -> bool {
        self.code.iter().all(|op| match op {
            Op::Load(i) => *i < self.arity,
            Op::Const(Value::Long(_))
            | Op::Binary(Builtin::Add | Builtin::Subtract | Builtin::Multiply) => true,
            Op::Call(f) if allow_calls => {
                f.program.as_ref().is_some_and(|p| p.preserves_longs(false))
            }
            _ => false,
        })
    }

    pub(crate) fn long_dyad(&self) -> Option<LongDyad> {
        // The stack program emits the right operand first.
        let [right, left, Op::Binary(op)] = self.code.as_slice() else {
            return None;
        };
        if self.arity != 1 || !self.preserves_longs(false) {
            return None;
        }
        let constant = |operand: &Op| match operand {
            Op::Load(0) => None,
            Op::Const(Value::Long(n)) => Some(*n),
            _ => unreachable!("validated Long operands"),
        };
        Some(LongDyad {
            op: *op,
            left: constant(left),
            right: constant(right),
        })
    }

    /*
     * No calls, captured vectors, writes or control flow. On a simple
     * scalar argument each instruction then has a bounded scalar cost.
     */
    pub(crate) fn small_scalar_kernel(&self) -> bool {
        self.code.len() <= 8 && self.code.iter().all(|op| match op {
            Op::Load(0) | Op::Unary(_) | Op::Binary(_) => true,
            Op::Const(v) => v.type_code() < 0 && simple(v),
            _ => false,
        })
    }


    pub(crate) fn compile(
        params: &[String],
        body: &[Statement],
        mode: crate::Mode,
    ) -> Option<Self> {
        Self::compile_captured(params, body, mode, &|_| None)
    }

    pub(crate) fn compile_captured(
        params: &[String], body: &[Statement], mode: crate::Mode,
        capture: &dyn Fn(&str) -> Option<Value>,
    ) -> Option<Self> {
        let mut code = Vec::new();
        let mut names = params.to_vec();
        fn emit(
            node: &Node,
            names: &mut Vec<String>,
            code: &mut Vec<Op>,
            mode: crate::Mode,
            capture: &dyn Fn(&str) -> Option<Value>,
        ) -> Option<()> {
            use Builtin as B;
            match &node.expr {
                Expr::Name(n) => {
                    let op = if let Some(slot) = names.iter().position(|p| p == n) {
                        Op::Load(slot)
                    } else { Op::Const(capture(n).filter(simple)?) };
                    code.push(op);
                }
                Expr::Lit(v) if simple(v) => code.push(Op::Const(v.clone())),
                Expr::Assign(n, value) if !n.contains('.') && !crate::eval::reserved(mode, n) => {
                    emit(value, names, code, mode, capture)?;
                    let slot = names.iter().position(|p| p == n).unwrap_or_else(|| {
                        names.push(n.clone());
                        names.len() - 1
                    });
                    code.push(Op::Store(slot));
                }
                Expr::Amend(name, indices, op, rhs, false) => {
                    let slot = names.iter().position(|local| local == name)?;
                    let op = op.unwrap_or(B::Assign);
                    if !matches!(op, B::Assign | B::Add | B::Subtract | B::Multiply | B::Divide
                        | B::And | B::Or | B::Equal | B::Less | B::Greater) { return None; }
                    emit(rhs, names, code, mode, capture)?;
                    for index in indices.iter().rev() {
                        if index.expr == Expr::Lit(Value::Hole) {
                            code.push(Op::Const(Value::Unit));
                        } else {
                            emit(index, names, code, mode, capture)?;
                        }
                    }
                    // RHS and subscripts may themselves reassign this local.
                    code.push(Op::Load(slot));
                    if indices.is_empty() {
                        if op == B::Assign { return None; }
                        code.push(Op::Binary(op));
                    } else {
                        code.push(Op::Amend { indices: indices.len(), op });
                    }
                    code.push(Op::Store(slot));
                    code.push(Op::Drop);
                    code.push(Op::Const(Value::Unit));
                }
                Expr::Return(value) | Expr::Signal(value) => {
                    emit(value, names, code, mode, capture)?;
                    code.push(if matches!(node.expr, Expr::Return(_)) {
                        Op::Return
                    } else {
                        Op::Signal
                    });
                }
                Expr::Control(control, args) => {
                    let (test, body) = args.split_first()?;
                    let start = code.len();
                    emit(test, names, code, mode, capture)?;
                    let branch = code.len();
                    code.push(Op::JumpIfFalse(0));
                    let slots = names.len();
                    for stmt in body {
                        emit(stmt, names, code, mode, capture)?;
                        code.push(Op::Drop);
                    }
                    /*
                     * Newly introduced locals are not definitely initialized
                     * after a skipped body. Use the evaluator for those cases.
                     */
                    if names.len() != slots {
                        return None;
                    }
                    match control {
                        Control::If => {}
                        Control::While => code.push(Op::Jump(start)),
                        Control::Do => code.push(Op::NextCount(branch + 1)),
                    }
                    code[branch] = if *control == Control::Do {
                        Op::BeginCount(code.len())
                    } else {
                        Op::JumpIfFalse(code.len())
                    };
                    code.push(Op::Const(Value::Unit));
                }
                Expr::Apply(f, args)
                    if f.expr == Expr::Lit(Value::Function(B::Cast)) && args.len() >= 3 =>
                {
                    let mut ends = Vec::new();
                    let slots = names.len();
                    let (pairs, rest) = args.as_chunks::<2>();
                    for pair in pairs {
                        emit(&pair[0], names, code, mode, capture)?;
                        let skip = code.len();
                        code.push(Op::JumpIfFalse(0));
                        emit(&pair[1], names, code, mode, capture)?;
                        ends.push(code.len());
                        code.push(Op::Jump(0));
                        code[skip] = Op::JumpIfFalse(code.len());
                    }
                    if let [otherwise] = rest {
                        emit(otherwise, names, code, mode, capture)?;
                    } else {
                        code.push(Op::Const(Value::Unit));
                    }
                    if names.len() != slots {
                        return None;
                    }
                    for end in ends {
                        code[end] = Op::Jump(code.len());
                    }
                }
                Expr::Apply(f, args) if matches!(f.expr, Expr::Lambda(_)) => {
                    let Expr::Lambda(function) = &f.expr else { unreachable!() };
                    let nested = function.program.as_ref()?;
                    // Deeper static nesting falls back to the evaluator and its stack budget.
                    if !nested.callable_params.is_empty() || nested.arity != args.len() || nested.call_depth >= 16 { return None; }
                    for arg in args.iter().rev() { emit(arg, names, code, mode, capture)?; }
                    code.push(Op::Call(function.clone()));
                }
                Expr::Apply(f, args) if matches!(f.expr, Expr::Name(_)) => {
                    let Expr::Name(name) = &f.expr else { unreachable!() };
                    let call = if let Some(slot) = names.iter().position(|n| n == name) {
                        Op::ApplyParam { slot, nargs: args.len() }
                    } else {
                        match capture(name)? {
                            Value::Function(b) => pure_call(b, args.len())?,
                            Value::Lambda(f) => {
                                let p = f.syntax.program.as_ref()?;
                                if f.rank() != args.len() || !p.callable_params.is_empty() || p.call_depth >= 16 { return None; }
                                Op::Call(f.syntax.clone())
                            }
                            _ => return None,
                        }
                    };
                    for arg in args.iter().rev() { emit(arg, names, code, mode, capture)?; }
                    code.push(call);
                }
                Expr::Apply(f, args) => {
                    let Expr::Lit(Value::Function(b)) = f.expr else {
                        return None;
                    };
                    let op = pure_call(b, args.len())?;
                    for a in args.iter().rev() {
                        emit(a, names, code, mode, capture)?;
                    }
                    code.push(op);
                }
                _ => return None,
            }
            Some(())
        }
        for (i, statement) in body.iter().enumerate() {
            if i != 0 {
                code.push(Op::Drop);
            }
            match statement {
                Statement::Empty => code.push(Op::Const(Value::Unit)),
                Statement::Expr(node) => emit(node, &mut names, &mut code, mode, capture)?,
                Statement::Return(node) => {
                    emit(node, &mut names, &mut code, mode, capture)?;
                    break;
                }
            }
        }
        let stack_size = Self::validate(&code, names.len())?;
        let call_depth = code.iter().filter_map(|op| match op {
            Op::Call(function) => Some(1 + function.program.as_ref()?.call_depth),
            _ => None,
        }).max().unwrap_or(0);
        let mut callable_params = Vec::new();
        for op in &code {
            if let Op::ApplyParam { slot, nargs } = op {
                // An immutable parameter can be checked before interpreting any instructions.
                if *slot >= params.len() || code.iter().any(|op| matches!(op, Op::Store(i) | Op::Load(i) if i == slot)) {
                    return None;
                }
                if !callable_params.contains(&(*slot, *nargs)) { callable_params.push((*slot, *nargs)); }
            }
        }
        Some(Self {
            call_depth,
            callable_params,
            code,
            stack_size,
            arity: params.len(),
            extra_slots: names.len() - params.len(),
        })
    }

    fn validate(code: &[Op], slots: usize) -> Option<usize> {
        let mut seen = vec![None; code.len() + 1];
        let mut pending = vec![(0, 0usize)];
        let mut maximum = 0;
        while let Some((pc, depth)) = pending.pop() {
            let at = seen.get_mut(pc)?;
            if let Some(previous) = *at {
                if previous != depth {
                    return None;
                }
                continue;
            }
            *at = Some(depth);
            maximum = maximum.max(depth);
            let Some(op) = code.get(pc) else {
                if depth != 1 {
                    return None;
                }
                continue;
            };
            let next_depth = match op {
                Op::Load(i) | Op::Store(i) if *i >= slots => return None,
                Op::Load(_) | Op::Const(_) => depth + 1,
                Op::ApplyParam { slot, nargs } if *slot < slots => depth.checked_sub(*nargs)? + 1,
                Op::Call(f) => depth.checked_sub(f.program.as_ref()?.arity)? + 1,
                Op::Unary(_) | Op::Store(_) if depth >= 1 => depth,
                Op::Amend { indices, .. } => depth.checked_sub(indices.checked_add(2)?)? + 1,
                Op::Binary(_) if depth >= 2 => depth - 1,
                Op::Drop => depth.checked_sub(1)?,
                Op::Jump(target) => {
                    pending.push((*target, depth));
                    continue;
                }
                Op::JumpIfFalse(target) => {
                    pending.push((*target, depth.checked_sub(1)?));
                    depth - 1
                }
                Op::BeginCount(target) => {
                    pending.push((*target, depth.checked_sub(1)?));
                    depth
                }
                Op::NextCount(target) if depth >= 1 => {
                    pending.push((*target, depth));
                    depth - 1
                }
                Op::Signal | Op::Return if depth >= 1 => continue,
                _ => return None,
            };
            pending.push((pc + 1, next_depth));
        }
        Some(maximum)
    }

    pub(crate) fn accepts(&self, args: &[Value]) -> bool {
        if self.callable_params.is_empty() { return args.iter().all(simple); }
        args.len() == self.arity && args.iter().enumerate().all(|(i, v)| {
            simple(v) || self.callable_params.iter().any(|(slot, _)| *slot == i)
        }) && self.callable_params.iter().all(|&(i, nargs)| match &args[i] {
            Value::Vector(_) => simple(&args[i]) && nargs > 0,
            Value::Lambda(f) => f.rank() == nargs && f.syntax.program.as_ref().is_some_and(|p| p.callable_params.is_empty()),
            Value::Function(b) => pure_call(*b, nargs).is_some(),
            _ => false,
        })
    }

    #[cfg(test)]
    pub(crate) fn run(&self, args: &[Value]) -> Result<Value, QError> {
        self.run_until(args, None)
    }

    pub(crate) fn run_until(&self, args: &[Value], deadline: Option<std::time::Instant>) -> Result<Value, QError> {
        self.run_worker(args, deadline, None)
    }

    pub(crate) fn run_worker(&self, args: &[Value], deadline: Option<std::time::Instant>, worker: Option<WorkerLimit<'_>>) -> Result<Value, QError> {
        /*
         * A three-instruction dyad polls once on entry. Keep that poll when
         * a nested call can return without allocating its own operand stack.
         */
        if deadline.is_none()
            && let [Value::Long(x)] = args
            && let Some(dyad) = self.long_dyad()
        {
            if worker.is_some_and(WorkerLimit::cancelled) {
                return Err(QError::from_text("stop"));
            }
            return Ok(Value::Long(dyad.apply(*x)));
        }
        let mut stack = Vec::with_capacity(self.stack_size);
        self.run_with_stack(args, deadline, worker, &mut stack)
    }

    /// The caller owns scratch for this invocation level. Nested programs
    /// retain a private stack and no value survives between loop iterations.
    pub(crate) fn run_with_stack(&self, args: &[Value], deadline: Option<std::time::Instant>,
        worker: Option<WorkerLimit<'_>>, stack: &mut Vec<Value>) -> Result<Value, QError> {
        stack.clear();
        if args.len() != self.arity {
            return Err(QError::new(crate::ErrorKind::Rank));
        }
        stack.reserve(self.stack_size);
        // Keep read-only arguments borrowed on the arithmetic fast path.
        let mut locals = Vec::new();
        let mut pc = 0;
        let mut remaining = 0u8;
        while let Some(op) = self.code.get(pc) {
            if deadline.is_some() || worker.is_some() {
                if remaining == 0 {
                    crate::eval::check_deadline(deadline)?;
                    if worker.is_some_and(WorkerLimit::cancelled) { return Err(QError::from_text("stop")); }
                }
                remaining = remaining.wrapping_sub(1);
            }
            pc += 1;
            let value = match op {
                Op::Load(i) => locals
                    .get(*i)
                    .or_else(|| args.get(*i))
                    .expect("validated local")
                    .clone(),
                Op::Store(i) => {
                    if locals.is_empty() {
                        locals.extend_from_slice(args);
                        locals.resize(self.arity + self.extra_slots, Value::Unit);
                    }
                    locals[*i] = stack.last().expect("validated assignment").clone();
                    continue;
                }
                Op::Drop => {
                    stack.pop();
                    continue;
                }
                Op::Jump(target) => {
                    pc = *target;
                    continue;
                }
                Op::JumpIfFalse(target) => {
                    if !crate::eval::truthy(&stack.pop().expect("validated condition"))? {
                        pc = *target;
                    }
                    continue;
                }
                Op::BeginCount(target) => {
                    let count = ops::as_long(&stack.pop().expect("validated count"))
                        .ok_or_else(|| QError::new(crate::ErrorKind::Type))?;
                    if count <= 0 {
                        pc = *target;
                        continue;
                    }
                    Value::Long(count)
                }
                Op::NextCount(target) => {
                    let Some(Value::Long(count)) = stack.pop() else {
                        return Err(QError::new(crate::ErrorKind::Type));
                    };
                    if count <= 1 {
                        continue;
                    }
                    pc = *target;
                    Value::Long(count - 1)
                }
                Op::Return => return Ok(stack.pop().expect("validated return")),
                Op::Signal => {
                    return Err(crate::eval::signal_error(
                        &stack.pop().expect("validated signal"),
                    ));
                }
                Op::Amend { indices, op } => {
                    let current = stack.pop().expect("validated local");
                    let first_index = stack.len() - indices;
                    stack[first_index..].reverse();
                    let rhs = &stack[first_index - 1];
                    let updated = ops::index::amend(current, &stack[first_index..], Some(rhs), &mut |old, new| {
                        let new = new.ok_or_else(ops::type_err)?;
                        match old {
                            Some(old) if *op != Builtin::Assign => ops::dyad(*op, &old, &new),
                            _ => Ok(new),
                        }
                    })?;
                    stack.truncate(first_index - 1);
                    updated
                }
                Op::ApplyParam { slot, nargs } => {
                    let first = stack.len() - nargs;
                    let actual = &mut stack[first..];
                    actual.reverse();
                    let value = match &args[*slot] {
                        Value::Vector(_) => ops::index::depth_index(&args[*slot], actual)?,
                        Value::Lambda(f) => f.syntax.program.as_ref().expect("checked lambda").run_worker(actual, deadline, worker)?,
                        Value::Function(b) => match actual {
                            [x] => ops::monad(*b, x)?,
                            [x, y] => ops::dyad(*b, x, y)?,
                            _ => unreachable!("checked primitive rank"),
                        },
                        _ => unreachable!("checked callable parameter"),
                    };
                    stack.truncate(first);
                    value
                }
                Op::Call(function) => {
                    let callee = function.program.as_ref().expect("validated lambda call");
                    let first = stack.len() - callee.arity;
                    stack[first..].reverse();
                    let value = callee.run_worker(&stack[first..], deadline, worker)?;
                    stack.truncate(first);
                    value
                }
                Op::Const(v) => v.clone(),
                Op::Unary(b) => ops::monad(*b, &stack.pop().expect("compiled operand"))?,
                Op::Binary(b) => {
                    let left = stack.pop().expect("compiled left operand");
                    let right = stack.pop().expect("compiled right operand");
                    ops::dyad(*b, &left, &right)?
                }
            };
            stack.push(value);
        }
        Ok(stack.pop().expect("compiled result"))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Mode, parse::parse_lambda};
    #[test]
    fn typed_output_requires_a_proof_for_the_entire_worker_program() {
        for (src, eligible) in [
            ("{x}", true), ("{x*2-x+1}", true), ("{x+1.0}", false),
            ("{x%2}", false), ("{x=2}", false), ("{x+y}", false),
            ("{a:x;a}", false), ("{$[x=0;1.0;x]}", false),
        ] {
            let syntax = parse_lambda(src, Mode::Q).unwrap();
            assert_eq!(syntax.program.as_ref().unwrap().long_kernel(), eligible, "{src}");
        }
    }

    #[test]
    fn typed_output_checks_every_argument_and_instruction_of_closed_calls() {
        for (src, eligible) in [
            ("{7+{x+1}[x]}", true),
            ("{{x*3}[{7-x}[x]]}", true),
            ("{{[a;b]a-b}[x;7]}", true),
            ("{{1+(x*2)}[x]}", true),
            ("{{[a;b]a-b}[x;7.0]}", false),
            ("{{x%2}[x]}", false),
            ("{1+{x>0}[x]}", false),
            ("{{x*3}[{7.0-x}[x]]}", false),
            ("{{$[x=0;1.0;x]}[x]}", false),
            ("{{{x+1}[x]}[x]}", false),
        ] {
            let syntax = parse_lambda(src, Mode::Q).unwrap();
            let program = syntax.program.as_ref().expect(src);
            assert_eq!(program.long_kernel(), eligible, "{src}");
            assert!(program.long_dyad().is_none(), "{src}");
        }
    }

    #[test]
    fn a_single_long_dyad_matches_the_full_program() {
        let mut rng = fastrand::Rng::with_seed(71298);
        for src in [
            "{x+1}", "{x-x}", "{0W-x}", "{x*0N}", "{x*x}", "{7*x}", "{x-2}",
        ] {
            let syntax = parse_lambda(src, Mode::Q).unwrap();
            let program = syntax.program.as_ref().unwrap();
            let dyad = program.long_dyad().expect(src);
            for x in [i64::MIN, -i64::MAX, 0, 1, i64::MAX, 1 << 62]
                .into_iter()
                .chain((0..1024).map(|_| rng.i64(..)))
            {
                let args = [Value::Long(x)];
                let expected = program
                    .run_with_stack(&args, None, None, &mut Vec::new())
                    .unwrap();
                assert_eq!(Value::Long(dyad.apply(x)), expected, "{src} on {x}");
                assert_eq!(program.run(&args).unwrap(), expected, "{src} on {x}");
            }
        }
        for src in [
            "{x}",
            "{x+1.0}",
            "{x%1}",
            "{x=0}",
            "{x+y}",
            "{x+2*x}",
            "{a:x;a+2}",
        ] {
            let syntax = parse_lambda(src, Mode::Q).unwrap();
            assert!(
                syntax.program.as_ref().unwrap().long_dyad().is_none(),
                "{src}"
            );
        }
    }

    #[test]
    fn local_stores_and_early_returns_match_the_evaluator() {
        let mut db = crate::Database::new();
        let mut session = crate::Session::default();
        for src in [
            "{a:x*2;a:a+1;a-x}",
            "{x:x+2;:x;missing}",
            "{x+1;}",
            "{x+(x:3)}",
        ] {
            let syntax = parse_lambda(src, Mode::Q).unwrap();
            let result = syntax
                .program
                .as_ref()
                .unwrap()
                .run(&[Value::Long(4)])
                .unwrap();
            db.set_debugger(|_| {});
            assert_eq!(
                db.evaluate(&mut session, &format!("{src} 4")).unwrap(),
                result
            );
            db.clear_debugger();
        }
        assert!(Program::validate(&[Op::Drop], 0).is_none());
        assert!(Program::validate(&[Op::Load(2)], 1).is_none());
        assert!(
            Program::validate(&[Op::Const(Value::Long(1)), Op::Binary(Builtin::Add)], 0).is_none()
        );
    }
    #[test]
    fn nested_long_calls_preserve_operand_order_and_argument_types() {
        let mut db = crate::Database::new();
        let mut session = crate::Session::default();
        db.set_debugger(|_| {});
        for src in [
            "{{7-x}[x]}",
            "{{x-7}[x]}",
            "{{x*x}[{x+1}[x]]}",
            "{0+{x*0N}[x]}",
            "{{x+1.0}[x]}",
            "{{[a;b]a-b}[x;7]}",
        ] {
            let syntax = parse_lambda(src, Mode::Q).unwrap();
            let p = syntax.program.as_ref().expect(src);
            for x in ["0N", "0W", "-0W", "7", "-2", "7i", "1.5", "1 0N 3", "`q"] {
                let arg = db.evaluate(&mut session, x).unwrap();
                let expected = db.evaluate(&mut session, &format!("{src}[{x}]"));
                match (p.run(&[arg]), expected) {
                    (Ok(got), Ok(want)) => assert!(got.identical(&want), "{src} on {x}"),
                    (actual, want) => assert_eq!(actual, want, "{src} on {x}"),
                }
            }
        }
    }

    #[test]
    fn cancellation_fixture_runs_on_secondary_threads() {
        let syntax = parse_lambda("{if[x=0;do[10000;1+1];'`first];{while[1b;x+:1];x}[x]}", Mode::Q).unwrap();
        let program = syntax.program.as_ref().expect("worker-eligible lambda");
        assert!(program.accepts(&[Value::Long(1)]));
    }
    #[test]
    fn compiled_control_flow_matches_interpreted_execution() {
        let mut db = crate::Database::new();
        db.set_debugger(|_| {});
        let mut session = crate::Session::default();
        for src in [
            "{{[a;b]a-b}[x+1;x-2]}",
            "{a:x;{a:x+1;:a}x;a}",
            "{x+{{x*2}x}x}",
            "{{if[x<0;'`bad];x}x}",
            "{a:x;do[x;a:a+1];a}",
            "{a:x;while[a>1;a:a-2];a}",
            "{if[x>0;:x+3];0}",
            "{a:0;do[x;do[x;a:a+1]];a}",
            "{do[x;if[x>1;:17]];42}",
            "{$[x<0;1;x=0;2;3]}",
            "{$[x<0;1;x=0;2]}",
            "{$[x<0;'`bad;x]}",
            "{do[1.2;x];3}",
            "{if[1 2;x];0}",
        ] {
            let syntax = parse_lambda(src, Mode::Q).unwrap();
            let program = syntax.program.as_ref().unwrap_or_else(|| panic!("{src}"));
            for x in [-2, 0, 1, 4] {
                let compiled = program
                    .run(&[Value::Long(x)])
                    .map_err(|e| e.text().to_owned());
                let interpreted = db
                    .evaluate(&mut session, &format!("{src}[{x}]"))
                    .map_err(|e| e.text().to_owned());
                assert_eq!(compiled, interpreted, "{src}[{x}]");
            }
        }
        assert!(
            parse_lambda("{if[x;a:1];a}", Mode::Q)
                .unwrap()
                .program
                .is_none()
        );
        assert!(Program::validate(&[Op::Jump(2)], 0).is_none());
        assert!(
            Program::validate(
                &[
                    Op::Const(Value::Long(1)),
                    Op::JumpIfFalse(3),
                    Op::Const(Value::Unit)
                ],
                0
            )
            .is_none()
        );
    }
    #[test]
    fn indexed_and_augmented_locals_match_the_interpreter() {
        let mut db = crate::Database::new();
        db.set_debugger(|_| {});
        let mut session = crate::Session::default();
        for src in [
            "{x[1]:12;x}", "{x[2 0]+:3 7;x}", "{x[0 0]+:2;x}", "{x[1]:99}",
            "{x[1]:10 20;x}", "{x[42]:0;x}", "{a:x;a[1]-:4;a}", "{x*:3;x}",
            "{a:0;x[a:1]:a:2;x}", "{x[0;0]:3;x}", "{x[1]:x:3 4 5;x}",
        ] {
            let syntax = parse_lambda(src, Mode::Q).unwrap();
            let compiled = syntax.program.as_ref().unwrap_or_else(|| panic!("{src}"))
                .run(&[Value::Vector(crate::Column::Longs(vec![1, 2, 3].into()))])
                .map_err(|e| e.text().to_owned());
            let interpreted = db.evaluate(&mut session, &format!("{src}[1 2 3]"))
                .map_err(|e| e.text().to_owned());
            assert_eq!(compiled, interpreted, "{src}");
        }
        assert!(parse_lambda("{global[0]:x}", Mode::Q).unwrap().program.is_none());
        assert!(parse_lambda("{x[0]::5}", Mode::Q).unwrap().program.is_none());
    }

    #[test]
    fn callable_parameters_use_runtime_values_and_preserve_interpreter_fallback() {
        let mut db = crate::Database::new();
        let mut session = crate::Session::default();
        for (src, args, permitted) in [
            ("{[f;x]f[x]}", vec!["{x*3}", "4"], true),
            ("{[f;x]f[x]}", vec!["neg", "4"], true),
            ("{[v;i]v[i]}", vec!["10 20 30", "2 0 1"], true),
            ("{[f;x;y]f[x;y]}", vec!["-", "17", "3"], true),
            ("{[f;x]f[x]}", vec!["{x+missing}", "4"], false),
            ("{[f;x]f[x]}", vec!["{x+y}", "4"], false),
            ("{[f;x]f[x]}", vec!["`named", "4"], false),
        ] {
            let syntax = parse_lambda(src, Mode::Q).unwrap();
            let p = syntax.program.as_ref().unwrap();
            let values = args.iter().map(|arg| db.evaluate(&mut session, arg).unwrap()).collect::<Vec<_>>();
            assert_eq!(p.accepts(&values), permitted, "{src} {args:?}");
            if permitted {
                db.set_debugger(|_| {});
                let interpreted = db.evaluate(&mut session, &format!("{src}[{}]", args.join(";")));
                db.clear_debugger();
                assert_eq!(p.run(&values), interpreted);
            }
        }
        assert!(parse_lambda("{[f;x]f:x;f[0]}", Mode::Q).unwrap().program.is_none());
    }

    #[test]
    fn arithmetic_program_keeps_right_association_and_parameter_order() {
        let syntax = parse_lambda("{[x;y]x-y*3}", Mode::Q).unwrap();
        let program = syntax.program.as_ref().unwrap();
        assert_eq!(
            program.run(&[Value::Int(13), Value::Long(4)]).unwrap(),
            Value::Long(1)
        );
        for src in ["{x+global}", "{v::x+1}"] {
            assert!(parse_lambda(src, Mode::Q).unwrap().program.is_none());
        }
    }
}
