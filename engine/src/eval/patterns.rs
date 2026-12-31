//! Match the full pattern before publishing any capture.
use super::{Database, Expr, Node, Session, reserved};
use crate::{Column, ErrorKind, QError, Sym, Value, ops};
use std::collections::BTreeSet;

/// Keep the original value and attributes until a filter changes a child.
fn replace_item(original: &Value, items: &mut Option<Vec<Value>>, index: usize, value: Value) {
    let output = items.get_or_insert_with(|| (0..original.count())
        .map(|i| original.item(i).expect("matched container")).collect());
    output[index] = value;
}

impl Database {
    pub(super) fn match_pattern(
        &mut self,
        session: &mut Session,
        pattern: &Node,
        subject: &Value,
        captures: &mut Vec<(String, Value)>,
    ) -> Result<Option<Value>, QError> {
        let mut changed = None;
        match &pattern.expr {
            Expr::Lit(Value::Hole) => {}
            Expr::Name(name) => captures.push((name.clone(), subject.clone())),
            Expr::List(slots) => {
                if !matches!(subject, Value::List(_) | Value::Vector(_) | Value::Table(_)) {
                    return Err(ops::type_err());
                }
                if subject.count() != slots.len() {
                    return Err(ops::length());
                }
                let mut items = None;
                for (i, p) in slots.iter().enumerate() {
                    let child = subject.item(i).ok_or_else(ops::length)?;
                    if let Some(value) = self.match_pattern(session, p, &child, captures)? {
                        replace_item(subject, &mut items, i, value);
                    }
                }
                changed = items.map(Value::from_items);
            }
            Expr::Table { keys, values } if values.is_empty() => {
                let Value::Dict(d) = subject else {
                    return Err(ops::type_err());
                };
                let Value::Vector(Column::Symbols(names)) = d.keys() else {
                    return Err(ops::type_err());
                };
                let mut items = None;
                /*
                 * Resolve each capture in source order. Building an index of
                 * the existing keys cannot intern names from later guards.
                 */
                let first = (keys.len() >= 8 && names.len() >= 32).then(|| {
                    let mut first = std::collections::HashMap::new();
                    for (i, &name) in names.iter().enumerate() {
                        first.entry(name).or_insert(i);
                    }
                    first
                });
                for (key, p) in keys {
                    let needle = Sym::from_name_key(key);
                    let i = match &first {
                        Some(first) => first.get(&needle).copied(),
                        None => names.iter().position(|k| *k == needle),
                    }.ok_or_else(|| QError::from_text("match"))?;
                    let child = d.values().item(i).ok_or_else(ops::length)?;
                    if let Some(value) = self.match_pattern(session, p, &child, captures)? {
                        replace_item(d.values(), &mut items, i, value);
                    }
                }
                if let Some(items) = items {
                    let dict = crate::Dict::new(d.keys().clone(), Value::from_items(items)).map_err(QError::from_text)?;
                    changed = Some(Value::Dict(std::sync::Arc::new(dict.with_attr(d.attr()))));
                }
            }
            Expr::Assign(name, guard) => {
                let filter = self.eval(session, guard)?;
                let value = if let Value::Symbol(tag) = filter {
                    let [byte] = tag.as_bytes() else {
                        return Err(ops::type_err());
                    };
                    let code = b" bg xhijefcspmdznuvt"
                        .iter()
                        .position(|b| *b == byte.to_ascii_lowercase() && *b != b' ')
                        .ok_or_else(ops::type_err)? as i16;
                    if subject.type_code()
                        != if byte.is_ascii_uppercase() {
                            code
                        } else {
                            -code
                        }
                    {
                        return Err(ops::type_err());
                    }
                    subject.clone()
                } else {
                    if filter.type_code() < 100 {
                        return Err(ops::type_err());
                    }
                    self.apply_value(session, &filter, vec![subject.clone()])?
                };
                if !value.identical(subject) {changed = Some(value.clone());}
                captures.push((name.clone(), value));
            }
            _ => return Err(ops::type_err()),
        }
        Ok(changed)
    }

    pub(super) fn bind_pattern(
        &mut self,
        session: &mut Session,
        pattern: &Node,
        value: &Value,
    ) -> Result<Value, QError> {
        let mut captures = Vec::new();
        let transformed = self.match_pattern(session, pattern, value, &mut captures)?;
        let mut planned = BTreeSet::new();
        for (name, _) in &captures {
            if reserved(session.mode, name) {
                return Err(QError::new(ErrorKind::Assign));
            }
            if !self.is_local(name) {
                let key = session.qualify(name);
                self.check_namespace_path(&key)?;
                planned.insert(key);
            }
        }
        for key in &planned {
            if key
                .match_indices('.')
                .skip(1)
                .any(|(i, _)| planned.contains(&key[..i]))
            {
                return Err(QError::name(key));
            }
        }
        for (name, v) in captures {
            self.assign(session, &name, v)?;
            if !self.is_local(&name) {
                self.value_set(session, &name, Value::List(Vec::new().into()))?;
            }
        }
        Ok(transformed.unwrap_or_else(|| value.clone()))
    }
}
