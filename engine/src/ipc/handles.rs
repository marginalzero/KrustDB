//! q socket inspection and broadcast share the same ordered handle lookup.
use super::{Frame, Hub, Link, MAX_CLIENTS, MAX_FRAME, Outgoing, flush_deadline, web};
use crate::{Attr, Column, Dict, QError, Table, Value, codec};
use std::{io, sync::Arc};

/// Keep the original integers for diagnostics. A null Int handle must
/// retain its own bit width, even when lookup uses a wider intermediate.
#[derive(Clone, Copy)]
enum HandleIds<'a> {
    Ints(&'a [i32]),
    Longs(&'a [i64]),
}

impl<'a> HandleIds<'a> {
    fn vector(value: &'a Value) -> Result<Self, QError> {
        match value {
            Value::Vector(Column::Ints(v)) => Ok(Self::Ints(v)),
            Value::Vector(Column::Longs(v)) => Ok(Self::Longs(v)),
            _ => Err(crate::ops::type_err()),
        }
    }

    fn links(self, hub: &Hub) -> impl ExactSizeIterator<Item = Result<(i64, &Link), QError>> {
        let n = match self {
            Self::Ints(v) => v.len(),
            Self::Longs(v) => v.len(),
        };
        let mut previous = None;
        (0..n).map(move |i| {
            let id = match self {
                Self::Ints(v) => i64::from(v[i]),
                Self::Longs(v) => v[i],
            };
            /*
             * Only reuse the lookup. Each occurrence still observes its own
             * queue state or takes its own delivery permit.
             */
            if let Some((last, link)) = previous
                && id == last
            {
                return Ok((id, link));
            }
            let link = i32::try_from(id)
                .ok()
                .and_then(|h| hub.link(h))
                .ok_or_else(|| QError::from_text(&format!("{id} is not an ipc handle")))?;
            previous = Some((id, link));
            Ok((id, link))
        })
    }

    /// Validate every id before serialization, flush or reservation. Holding
    /// a shared borrow of the hub keeps the same links for the delivery pass.
    fn preflight(self, hub: &Hub) -> Result<Option<(i64, &Link)>, QError> {
        let mut ipc: Option<(i64, &Link)> = None;
        for entry in self.links(hub) {
            let (id, link) = entry?;
            if !link.websocket && ipc.is_none_or(|(_, old)| link.capability < old.capability) {
                ipc = Some((id, link));
            }
        }
        Ok(ipc)
    }
}

impl Hub {
    /// Sorted active sockets and their pending output bytes.
    pub(crate) fn handles(&self, with_sizes: bool) -> Value {
        let mut handles: Vec<i32> = self.links.keys().copied().collect();
        handles.sort_unstable();
        let sizes = with_sizes.then(|| {
            handles
                .iter()
                .map(|h| self.links[h].budget.queued().1 as i64)
                .collect()
        });
        let keys = Value::Vector(Column::Ints(handles.into()).with_attr(Attr::Sorted));
        match sizes {
            Some(sizes) => Value::Dict(Arc::new(
                Dict::new(keys, Value::Vector(Column::Longs(sizes))).expect("aligned handles"),
            )),
            None => keys,
        }
    }

    /// Socket properties follow the requested handle order, including duplicates.
    pub(crate) fn socket_table(&self, x: &Value) -> Result<Value, QError> {
        let handles = match x {
            Value::Int(h) => HandleIds::Ints(std::slice::from_ref(h)),
            Value::Long(h) => HandleIds::Longs(std::slice::from_ref(h)),
            _ => HandleIds::vector(x)?,
        }
        .links(self);
        let mut protocols = Vec::with_capacity(handles.len());
        let mut compression = Vec::with_capacity(handles.len());
        let mut messages = Vec::with_capacity(handles.len());
        let mut bytes = Vec::with_capacity(handles.len());
        for entry in handles {
            let (_, link) = entry?;
            let (n, m) = link.budget.queued();
            protocols.push(if link.websocket { b'w' } else { b'q' });
            compression.push(link.compresses_ipc());
            messages.push(n as i64);
            bytes.push(m as i64);
        }
        let families = vec![b't'; protocols.len()]; // All current transports use TCP.
        let table = Table::new(vec![
            ("p".into(), Column::Chars(protocols.into())),
            ("f".into(), Column::Chars(families.into())),
            ("z".into(), Column::Bools(compression.into())),
            ("n".into(), Column::Longs(messages.into())),
            ("m".into(), Column::Longs(bytes.into())),
        ])
        .expect("one row per socket");
        Ok(if matches!(x, Value::Int(_) | Value::Long(_)) {
            Value::row(&table, Some(0))
        } else {
            Value::Table(Arc::new(table))
        })
    }

    pub(crate) fn broadcast(&self, x: &Value) -> Result<Value, QError> {
        let Value::List(pair) = x else {
            return Err(crate::ops::type_err());
        };
        let [handles, message] = &pair[..] else {
            return Err(crate::ops::length());
        };
        let ids = HandleIds::vector(handles)?;
        let ipc = ids.preflight(self)?;
        let links = ids.links(self);
        if message == &Value::Unit {
            let deadline = flush_deadline();
            for entry in links {
                let (_, link) = entry?;
                self.flush(link, deadline).map_err(|e| QError::os(&e))?;
            }
            return Ok(Value::Unit);
        }

        let mut plain = Vec::new();
        if let Some((id, link)) = ipc {
            plain = codec::encode_limited(message, 0, link.capability, self.max_frame)
                .map_err(|text| {
                    QError::from_text(&format!("{text} error serializing for handle {id}"))
                })?
                .ok_or_else(crate::ops::limit)?;
        }
        let plain = Frame::reserve(plain).map_err(|e| QError::os(&e))?;
        let mut compressed = None;
        let mut websocket = None;
        /*
         * A list can repeat a handle far beyond its queue limit. Grow the
         * reservation list only as recipients are admitted.
         */
        let mut pending = Vec::with_capacity(links.len().min(MAX_CLIENTS));
        for entry in links {
            let (_, link) = entry?;
            let frame = if link.websocket {
                if websocket.is_none() {
                    let wire =
                        web::outgoing(message).map_err(|e| QError::from_text(&e.to_string()))?;
                    if wire.len() > MAX_FRAME {
                        return Err(crate::ops::limit());
                    }
                    websocket = Some(Frame::reserve(wire).map_err(|e| QError::os(&e))?);
                }
                websocket.as_ref().expect("prepared websocket frame")
            } else if link.compresses_ipc() && plain.bytes.len() > 2000 {
                if compressed.is_none() {
                    compressed = Some(match codec::compress(&plain.bytes) {
                        Some(wire) => Frame::reserve(wire).map_err(|e| QError::os(&e))?,
                        None => plain.clone(),
                    });
                }
                compressed.as_ref().expect("prepared compressed frame")
            } else {
                &plain
            };
            // Reserve every recipient before submitting the first message.
            let permit = link
                .budget
                .reserve(frame.bytes.len(), false)
                .map_err(|e| QError::os(&e))?;
            pending.push((link, Outgoing::Frame(frame.clone(), permit)));
        }
        for (link, message) in pending {
            link.outbox
                .send(message)
                .map_err(|_| QError::os(&io::ErrorKind::BrokenPipe.into()))?;
        }
        Ok(Value::Unit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Items;

    #[test]
    fn handles_borrow_the_requested_slice_without_numeric_promotion() {
        let ints: Items<i32> = vec![i32::MIN, 4, 4].into();
        let longs: Items<i64> = vec![i64::MAX, 4, 4].into();
        let small = Value::Vector(Column::Ints(ints.clone()));
        let wide = Value::Vector(Column::Longs(longs.clone()));
        assert!(
            matches!(HandleIds::vector(&small), Ok(HandleIds::Ints(v)) if std::ptr::eq(v, &ints[..]))
        );
        assert!(
            matches!(HandleIds::vector(&wide), Ok(HandleIds::Longs(v)) if std::ptr::eq(v, &longs[..]))
        );
        for scalar in [Value::Int(4), Value::Long(4)] {
            assert!(HandleIds::vector(&scalar).is_err());
        }
    }
}
