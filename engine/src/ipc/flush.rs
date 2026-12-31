//! Optional local measurements of explicit writer acknowledgements.
use super::{Hub, Link};
use std::io;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Instant;

/// Per-link waits during explicit flushes. A broadcast can contribute many
/// samples. Counts include failed waits, but exclude invalid handle lists
/// rejected before any wait. Reading multiple counters is not atomic.
#[derive(Default)]
pub struct FlushMetrics {
    waits: [AtomicU64; 5],
    errors: AtomicU64,
    timeouts: AtomicU64,
}

impl FlushMetrics {
    /// Counts in disjoint intervals [0,1), [1,10), [10,50), [50,1000)
    /// and [1000,∞) milliseconds, including time spent enqueuing the fence.
    pub fn waits(&self) -> [u64; 5] {
        std::array::from_fn(|i| self.waits[i].load(Relaxed))
    }

    /// All failed waits, including timeouts.
    pub fn errors(&self) -> u64 {
        self.errors.load(Relaxed)
    }

    /// Waits that exhausted the explicit flush deadline.
    pub fn timeouts(&self) -> u64 {
        self.timeouts.load(Relaxed)
    }
}

impl Hub {
    pub(crate) fn flush(&self, link: &Link, deadline: Instant) -> io::Result<()> {
        let Some(metrics) = &self.flush_metrics else {
            return link.flush(deadline);
        };
        let start = Instant::now();
        let result = link.flush(deadline);
        let bucket = match start.elapsed().as_millis() {
            0 => 0,
            1..=9 => 1,
            10..=49 => 2,
            50..=999 => 3,
            _ => 4,
        };
        metrics.waits[bucket].fetch_add(1, Relaxed);
        if let Err(error) = &result {
            metrics.errors.fetch_add(1, Relaxed);
            if error.kind() == io::ErrorKind::TimedOut {
                metrics.timeouts.fetch_add(1, Relaxed);
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::{MAX_FRAME, Outgoing, Stream, link};
    use crate::{Column, Value};
    use std::net::{TcpListener, TcpStream};
    use std::sync::{Arc, mpsc};
    use std::time::Duration;

    fn controlled() -> (Link, mpsc::Receiver<Outgoing>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let stream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let mut link = link(Stream::plain(stream, false), String::new(), 3, MAX_FRAME).unwrap();
        let (sender, receiver) = mpsc::channel();
        link.outbox = sender;
        (link, receiver)
    }

    #[test]
    fn metrics_keep_deadlines_and_distinguish_timeout_from_disconnect() {
        let mut hub = Hub::new();
        let metrics = Arc::new(FlushMetrics::default());
        let (link, receiver) = controlled();
        assert_eq!(
            hub.flush(&link, Instant::now()).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        assert_eq!(metrics.waits(), [0; 5]);
        hub.flush_metrics = Some(metrics.clone());
        assert_eq!(
            hub.flush(&link, Instant::now()).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        drop(receiver);
        assert_eq!(
            hub.flush(&link, Instant::now()).unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
        assert_eq!(metrics.waits().iter().sum::<u64>(), 2);
        assert_eq!((metrics.errors(), metrics.timeouts()), (2, 1));
    }

    #[test]
    fn broadcast_observes_each_wait_only_after_handle_preflight() {
        let mut hub = Hub::new();
        let metrics = Arc::new(FlushMetrics::default());
        hub.flush_metrics = Some(metrics.clone());
        let (link, receiver) = controlled();
        let id = hub.allocate().unwrap();
        hub.links.insert(id, link);
        let flush = |ids: Vec<i32>| {
            hub.broadcast(&Value::List(
                vec![Value::Vector(Column::Ints(ids.into())), Value::Unit].into(),
            ))
        };
        assert_eq!(flush(vec![]), Ok(Value::Unit));
        assert!(flush(vec![id, 0]).is_err());
        assert!(receiver.try_recv().is_err());
        let worker = std::thread::spawn(move || {
            for delay in [75, 0] {
                let Outgoing::Flush(ack) = receiver.recv().unwrap() else {
                    panic!("expected fence")
                };
                std::thread::sleep(Duration::from_millis(delay));
                ack.send(()).unwrap();
            }
        });
        assert_eq!(flush(vec![id, id]), Ok(Value::Unit));
        worker.join().unwrap();
        let waits = metrics.waits();
        assert_eq!(waits.iter().sum::<u64>(), 2);
        assert!(waits[3] + waits[4] >= 1);
        assert_eq!(metrics.errors(), 0);
        assert!(flush(vec![id, id]).is_err());
        assert_eq!(metrics.waits().iter().sum::<u64>(), 3);
        assert_eq!((metrics.errors(), metrics.timeouts()), (1, 0));
    }
}
