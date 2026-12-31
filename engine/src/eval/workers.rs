//! Run immutable kernels on ordered chunks. The owning evaluator resolves
//! captures and checks input compatibility before handing work to this module.
use super::check_deadline;
use crate::{Builtin, Column, QError, Value, bytecode::Program, ops};
use std::time::Instant;

#[derive(Clone, Copy)]
pub(super) enum Kernel<'a> {
    Builtin(Builtin),
    Compiled(&'a Program),
}

impl Kernel<'_> {
    pub(super) fn each(
        self,
        data: &Value,
        workers: usize,
        deadline: Option<Instant>,
    ) -> Result<Value, QError> {
        if let (Value::Vector(Column::Longs(xs)), Self::Compiled(program)) = (data, self)
            && program.long_kernel()
        {
            let mut longs = vec![0; xs.len()];
            if deadline.is_none()
                && let Some(dyad) = program.long_dyad()
            {
                /*
                 * A proven single operation has much less work per row than
                 * general bytecode. Avoid spawning for short, bounded runs.
                 */
                const INLINE_LONG_DYAD: usize = 16_384;
                super::schedule::fill(
                    &mut longs,
                    workers,
                    xs.len() <= INLINE_LONG_DYAD,
                    |start, worker, slots| {
                        let input = &xs[start..start + slots.len()];
                        for (slot, &x) in slots.iter_mut().zip(input) {
                            if worker.cancelled() {
                                break;
                            }
                            *slot = dyad.apply(x);
                        }
                        Ok(())
                    },
                )?;
            } else {
                self.fill(data, workers, deadline, &mut longs, |value| {
                    let Value::Long(n) = value else {
                        unreachable!("proven Long kernel")
                    };
                    n
                })?;
            }
            return Ok(Value::Vector(Column::Longs(longs.into())));
        }
        let mut values = vec![Value::Unit; data.count()];
        self.fill(data, workers, deadline, &mut values, std::convert::identity)?;
        Ok(Value::from_items(values))
    }

    fn small(self, data: &Value) -> bool {
        /*
         * One chunk cannot benefit from spawning. Small scalar bytecode
         * also loses to thread startup through 1k items on the review host.
         * List elements may themselves be large vectors. Keep scheduling
         * those as before even for a short outer list.
         */
        data.count() <= 1024
            && matches!(data, Value::Vector(_) if crate::bytecode::simple(data))
            && match self {
                Self::Builtin(_) => true,
                Self::Compiled(program) => program.small_scalar_kernel(),
            }
    }

    fn fill<T: Send>(
        self,
        data: &Value,
        workers: usize,
        deadline: Option<Instant>,
        result: &mut [T],
        store: impl Fn(Value) -> T + Sync,
    ) -> Result<(), QError> {
        super::schedule::fill(result, workers, self.small(data), |start, worker, slots| {
            // One private operand stack per chunk. Nested calls still own their frames.
            let mut stack = Vec::new();
            for (i, slot) in slots.iter_mut().enumerate() {
                // An earlier join or a spawn error already precludes publishing this buffer.
                if worker.cancelled() {
                    break;
                }
                let value = data
                    .item(start + i)
                    .expect("input and output lengths match");
                let evaluated = match self {
                    Self::Builtin(b) => {
                        check_deadline(deadline).and_then(|()| ops::monad(b, &value))
                    }
                    Self::Compiled(program) => program.run_with_stack(
                        std::slice::from_ref(&value),
                        deadline,
                        Some(worker),
                        &mut stack,
                    ),
                };
                // Drop residual operands from early returns before the next row.
                stack.clear();
                *slot = store(evaluated?);
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Mode, parse::parse_lambda};

    #[test]
    fn long_dyads_preserve_order_and_nulls_at_uneven_chunk_boundaries() {
        let mut rng = fastrand::Rng::with_seed(3499);
        for n in [2, 1024, 1025, 2051, 16_383, 16_384, 16_385] {
            let mut xs = (0..n).map(|_| rng.i64(..)).collect::<Vec<_>>();
            for (i, x) in xs.iter_mut().enumerate() {
                if i % 11 == 0 {
                    *x = i64::MIN;
                }
                if i % 17 == 0 {
                    *x = i64::MAX;
                }
            }
            let data = Value::Vector(Column::Longs(xs.clone().into()));
            for body in ["{x+1}", "{x*x}", "{7-x}", "{x-0W}", "{0N*x}"] {
                let syntax = parse_lambda(body, Mode::Q).unwrap();
                let program = syntax.program.as_ref().unwrap();
                let kernel = Kernel::Compiled(program);
                let expected = Value::from_items(
                    xs.iter()
                        .map(|&x| {
                            program
                                .run_with_stack(&[Value::Long(x)], None, None, &mut Vec::new())
                                .unwrap()
                        })
                        .collect(),
                );
                for workers in [1, 4, 7] {
                    let result = kernel.each(&data, workers, None).unwrap();
                    assert!(
                        result.identical(&expected),
                        "{body} on {n} rows with {workers} workers"
                    );
                }
            }
        }
    }

    #[test]
    fn uneven_batches_fill_each_slot_once_across_the_inline_cutoff() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        for n in [2, 1024, 1025, 2049] {
            let data = Value::Vector(Column::Longs((0..n as i64).collect()));
            let kernel = Kernel::Builtin(Builtin::Neg);
            for workers in [1, 2, 4, 7] {
                let mut out = vec![i64::MAX; n];
                let calls = AtomicUsize::new(0);
                let origin = std::thread::current().id();
                kernel
                    .fill(&data, workers, None, &mut out, |value| {
                        if workers == 1 || n <= 1024 {
                            assert_eq!(std::thread::current().id(), origin);
                        }
                        calls.fetch_add(1, Ordering::Relaxed);
                        let Value::Long(x) = value else { panic!() };
                        x
                    })
                    .unwrap();
                assert_eq!(calls.load(Ordering::Relaxed), n);
                assert!(out.iter().enumerate().all(|(i, &v)| v == -(i as i64)));
            }
        }
    }

    #[test]
    fn simultaneous_worker_panics_are_contained_at_the_join_boundary() {
        let data = Value::List(vec![Value::Long(1), Value::Long(2)].into());
        let kernel = Kernel::Builtin(Builtin::Neg);
        let mut slots = [0; 2];
        let error = kernel
            .fill(&data, 2, None, &mut slots, |_| {
                panic!("injected worker failure")
            })
            .unwrap_err();
        assert_eq!(error.kind(), crate::ErrorKind::Domain);
        assert_eq!(
            kernel.each(&data, 2, None).unwrap(),
            Value::Vector(Column::Longs(vec![-1, -2].into()))
        );
    }

    #[test]
    fn an_earlier_q_error_precedes_a_later_worker_panic() {
        let data =
            Value::List(vec![Value::Long(1), Value::Symbol("a".into()), Value::Long(2)].into());
        let kernel = Kernel::Builtin(Builtin::Neg);
        let (sent, received) = std::sync::mpsc::channel();
        let received = std::sync::Mutex::new(received);
        let mut slots = [0; 3];
        let error = kernel
            .fill(&data, 2, None, &mut slots, |value| {
                if value == Value::Long(-2) {
                    sent.send(()).unwrap();
                    panic!("injected later failure");
                }
                received
                    .lock()
                    .unwrap()
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .unwrap();
                1
            })
            .unwrap_err();
        assert_eq!(error.kind(), crate::ErrorKind::Type);
    }

    #[test]
    fn expired_typed_chunks_return_stop_without_exposing_partial_results() {
        let syntax = parse_lambda("{x+1}", Mode::Q).unwrap();
        let kernel = Kernel::Compiled(syntax.program.as_ref().unwrap());
        let data = Value::Vector(Column::Longs(vec![1; 1025].into()));
        for workers in [1, 4] {
            let error = kernel
                .each(&data, workers, Some(Instant::now()))
                .unwrap_err();
            assert_eq!(error.text(), "stop");
            let result = kernel.each(&data, workers, None).unwrap();
            assert_eq!(result, Value::Vector(Column::Longs(vec![2; 1025].into())));
        }
    }
}
