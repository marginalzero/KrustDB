//! Per-connection limits cover frames waiting for evaluation, deferred replies,
//! and bytes held by a blocked writer. The socket reader may wait for space
//! while the evaluator always uses a nonblocking reservation.
use std::io;
use std::sync::{Arc, Condvar, LazyLock, Mutex, atomic::{AtomicUsize, Ordering}};

const MAX_PENDING_FRAMES: usize = 256;


pub(super) struct Budget {
    max_bytes: usize,
    used: Mutex<(usize, usize)>,
    space: Condvar,
}

pub(crate) struct Reservation {
    budget: Arc<Budget>,
    bytes: usize,
}

impl Budget {
    pub(super) fn new(frame: usize) -> Self {
        Self { max_bytes: frame.saturating_mul(2), used: Mutex::default(), space: Condvar::new() }
    }

    pub(super) fn queued(&self) -> (usize, usize) {
        *self.used.lock().expect("frame budget")
    }

    pub(super) fn reserve(self: &Arc<Self>, bytes: usize, wait: bool) -> io::Result<Reservation> {
        if bytes > self.max_bytes { return Err(io::ErrorKind::InvalidData.into()); }
        let mut used = self.used.lock().expect("frame budget");
        while used.0 == MAX_PENDING_FRAMES || bytes > self.max_bytes - used.1 {
            if !wait { return Err(io::ErrorKind::WouldBlock.into()); }
            used = self.space.wait(used).expect("frame budget");
        }
        used.0 += 1;
        used.1 += bytes;
        Ok(Reservation { budget: Arc::clone(self), bytes })
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let mut used = self.budget.used.lock().expect("frame budget");
        used.0 -= 1;
        used.1 -= self.bytes;
        self.budget.space.notify_one();
    }
}

/*
 * Incoming requests cannot consume the response pool. Releasing memory
 * never needs the evaluator or another socket. Per-peer wire credits above
 * still implement -38! and the existing blocking admission policy.
 */
pub(super) struct Pool {
    used: AtomicUsize,
    limit: usize,
}

impl Pool {
    fn new(limit: usize) -> Self {
        Self { used: AtomicUsize::new(0), limit }
    }

    fn from_env(name: &str, default: usize) -> Self {
        let limit = match std::env::var(name) {
            Ok(raw) => raw.parse().unwrap_or_else(|_| {
                eprintln!("invalid {name}, using {default} bytes");
                default
            }),
            Err(_) => default,
        };
        Self::new(limit)
    }

    pub(super) fn take(&'static self, bytes: usize) -> io::Result<Credit> {
        let mut credit = Credit { pool: self, bytes: 0 };
        credit.grow(bytes)?;
        Ok(credit)
    }
}

pub(super) static INPUT: LazyLock<Pool> = LazyLock::new(||
    Pool::from_env("KRUSTDB_IPC_INPUT_BYTES", 1 << 30));
pub(super) static REPLIES: LazyLock<Pool> = LazyLock::new(||
    Pool::from_env("KRUSTDB_IPC_REPLY_BYTES", 1 << 28));
pub(super) static OUTPUT: LazyLock<Pool> = LazyLock::new(||
    Pool::from_env("KRUSTDB_IPC_OUTPUT_BYTES", 1 << 30));

pub(crate) struct Credit {
    pool: &'static Pool,
    bytes: usize,
}

impl Credit {
    pub(super) fn grow(&mut self, bytes: usize) -> io::Result<()> {
        let counter = &self.pool.used;
        let mut used = counter.load(Ordering::Relaxed);
        loop {
            let new = used.checked_add(bytes).filter(|n| *n <= self.pool.limit)
                .ok_or(io::ErrorKind::WouldBlock)?;
            match counter.compare_exchange_weak(used, new, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => break,
                Err(current) => used = current,
            }
        }
        self.bytes += bytes;
        Ok(())
    }
}

impl Drop for Credit {
    fn drop(&mut self) {
        self.pool.used.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Column, Value, codec, ipc};
    use std::{io::BufReader, sync::mpsc};

    #[test]
    fn incoming_credits_follow_frames_through_decode_and_delivery() {
        let numbers = Value::Vector(Column::Longs(vec![7; 2000].into()));
        let raw = codec::encode_frame(&numbers, 2, 6).unwrap();
        let compressed = codec::compress(&raw).unwrap();
        let call = codec::encode_frame(&Value::Long(42), 1, 6).unwrap();
        let bad = ipc::frame(0, &[1, 0, 1, 0, 0, 0, 2], 64, 6).unwrap();
        let error = ipc::frame(2, b"\x80fail\0", 64, 6).unwrap();
        let all = [&call[..], &compressed, &bad, &error, &call].concat();
        for capacity in [1, 7, 8, 41, 8192] {
            let (send, received) = mpsc::channel();
            let stream = BufReader::with_capacity(capacity, all.as_slice());
            let result = ipc::read_frames(stream, 3, &send, raw.len(), 6);
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
            let mut queue = received.try_iter();
            for (want, kind, queued, resident) in [
                (Ok(Value::Long(42)), 1, call.len(), call.len()),
                (
                    Ok(numbers.clone()),
                    2,
                    raw.len(),
                    compressed.len() + raw.len() + 16_000 + 128,
                ),
                (Err("type".to_owned()), 0, bad.len(), bad.len() + 1 + 128),
                (Err("fail".to_owned()), 2, error.len(), error.len()),
                (Ok(Value::Long(42)), 1, call.len(), call.len()),
            ] {
                let Some(ipc::Event::Message {
                    handle,
                    kind: actual,
                    body,
                    _capacity,
                    _resident,
                }) = queue.next()
                else {
                    panic!("expected message")
                };
                assert_eq!((handle, actual, body), (3, kind, want));
                assert_eq!(_capacity.bytes, queued);
                assert_eq!(_resident.bytes, resident);
                let pool = if kind == 2 { &REPLIES } else { &INPUT };
                assert!(std::ptr::eq(_resident.pool, &**pool));
            }
            assert!(queue.next().is_none());
        }
    }

    #[test]
    fn incomplete_or_oversized_input_never_reaches_the_evaluator() {
        let value = Value::Vector(Column::Bytes(vec![17; 4096].into()));
        let raw = codec::encode_frame(&value, 1, 6).unwrap();
        let compressed = codec::compress(&raw).unwrap();
        for bytes in [&raw, &compressed] {
            for len in [0, 7, 8, 9, bytes.len() - 1, bytes.len()] {
                let (send, received) = mpsc::channel();
                let stream = BufReader::new(&bytes[..len]);
                let limit = raw.len() - usize::from(len == bytes.len());
                let result = ipc::read_frames(stream, 3, &send, limit, 6);
                let expected = if len == bytes.len() {
                    io::ErrorKind::InvalidData
                } else {
                    io::ErrorKind::UnexpectedEof
                };
                assert_eq!(result.unwrap_err().kind(), expected);
                assert!(received.try_recv().is_err());
            }
        }
    }

    #[test]
    fn growth_rejects_without_partial_credit_and_shared_storage_charges_once() {
        static POOL: LazyLock<Pool> = LazyLock::new(|| Pool::new(1024));
        let mut permit = POOL.take(40).unwrap();
        permit.grow(984).unwrap();
        assert!(permit.grow(usize::MAX).is_err());
        let shared = Arc::new(permit);
        let copy = shared.clone();
        drop(shared);
        assert!(POOL.take(1).is_err());
        drop(copy);
        assert!(POOL.take(1024).is_ok());
    }

    #[test]
    fn bytes_and_frame_count_are_released_after_consume_or_drop() {
        let budget = Arc::new(Budget::new(1024));
        let full = budget.reserve(2048, false).unwrap();
        assert_eq!(budget.reserve(1, false).err().unwrap().kind(), io::ErrorKind::WouldBlock);
        let reader = Arc::clone(&budget);
        let waiter = std::thread::spawn(move || reader.reserve(1, true).unwrap());
        drop(full);
        drop(waiter.join().unwrap());
        let held: Vec<_> = (0..MAX_PENDING_FRAMES).map(|_| budget.reserve(1, false).unwrap()).collect();
        assert_eq!(budget.queued(), (MAX_PENDING_FRAMES, MAX_PENDING_FRAMES));
        assert!(budget.reserve(1, false).is_err());
        drop(held);
        assert_eq!(budget.queued(), (0, 0));
        assert!(budget.reserve(2048, false).is_ok());
    }
}
