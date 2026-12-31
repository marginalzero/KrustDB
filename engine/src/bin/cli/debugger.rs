use krustdb_engine::{Database, DebugFrame, parse::{self, Expr}};
use std::io::{self, Write};

/// Stop on the next statement at or above the requested stack level.
pub(super) fn attach(db: &mut Database) {
    let mut stop_depth = usize::MAX;
    db.set_debugger(move |frame| {
        if frame.depth() > stop_depth { return; }
        stop_depth = prompt(frame).unwrap_or(0);
    });
}

fn prompt(frame: &mut DebugFrame<'_>) -> io::Result<usize> {
    let mut out = io::stderr().lock();
    let source = frame.source();
    let offset = source.floor_char_boundary(frame.offset().min(source.len()));
    let start = source[..offset].rfind('\n').map_or(0, |i| i + 1);
    let line = source[start..].lines().next().unwrap_or("");
    writeln!(out, "frame {} at byte {offset}\n{line}", frame.depth())?;
    for c in source[start..offset].chars() {
        write!(out, "{}", if c == '\t' { '\t' } else { ' ' })?;
    }
    writeln!(out, "^")?;
    loop {
        write!(out, "debug> ")?;
        out.flush()?;
        let mut command = String::new();
        if io::stdin().read_line(&mut command)? == 0 { return Ok(0); }
        match command.trim() {
            "s" | "step" => return Ok(usize::MAX),
            "n" | "next" => return Ok(frame.depth()),
            "f" | "finish" => return Ok(frame.depth().saturating_sub(1)),
            "c" | "continue" => return Ok(0),
            "locals" => {
                let mut locals: Vec<_> = frame.locals().iter().collect();
                locals.sort_by_key(|(name, _)| *name);
                for (name, value) in locals { writeln!(out, "{name} = {value}")?; }
            }
            cmd if cmd.starts_with("set ") => {
                let edit = cmd[4..].trim().split_once(char::is_whitespace);
                if let Some((name, literal)) = edit
                    && let Ok(node) = parse::parse(literal.trim())
                    && let Expr::Lit(value) = node.expr
                {
                    if let Err(error) = frame.edit(&[(name, value)]) { writeln!(out, "'{error}")?; }
                } else { writeln!(out, "usage: set NAME LITERAL")?; }
            }
            _ => writeln!(out, "step | next | finish | continue | locals | set NAME LITERAL")?,
        }
    }
}
