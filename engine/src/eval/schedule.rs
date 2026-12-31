//! Divide an output buffer into ordered, disjoint chunks. Only this
//! module can change which chunks may still contribute an earlier error.
use crate::{QError, ops, pool::{self, CachePadded}};
use std::{
    cell::UnsafeCell,
    sync::atomic::{AtomicUsize, Ordering},
};

/// A failed earlier chunk can stop this worker. The limit follows nested
/// bytecode calls so a long-running loop also yields during cancellation.
#[derive(Clone, Copy)]
pub(crate) struct WorkerLimit<'a> {
    first_cancelled: &'a AtomicUsize,
    batch: usize,
}

impl WorkerLimit<'_> {
    pub(crate) fn cancelled(self) -> bool {
        self.batch >= self.first_cancelled.load(Ordering::Relaxed)
    }
}

/// Give each task its first input ordinal and read-only cancellation state.
/// A failing task cancels only higher ordinals until the owner joins it.
pub(super) fn fill<T: Send>(
    result: &mut [T],
    workers: usize,
    small: bool,
    run: impl Fn(usize, WorkerLimit<'_>, &mut [T]) -> Result<(), QError> + Sync,
) -> Result<(), QError> {
    let len = result.len();
    if len == 0 {
        return Ok(());
    }
    let width = len.div_ceil(workers.min(len));
    let first_cancelled = AtomicUsize::new(usize::MAX);
    let run_chunk = |batch: usize, slots: &mut [T]| {
        let worker = WorkerLimit {
            first_cancelled: &first_cancelled,
            batch,
        };
        let answer = run(batch * width, worker, slots);
        if answer.is_err() {
            first_cancelled.fetch_min(batch + 1, Ordering::Relaxed);
        }
        answer
    };
    if width == len || small {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_chunk(0, result)))
            .map_err(|_| ops::domain())??;
        return Ok(());
    }

    // Fast path: dispatch directly onto the persistent worker pool (~0.2 us)
    // whenever all batches can run simultaneously without thread-spawn overhead.
    let n_batches = len.div_ceil(width);
    struct MutPtr<T>(*mut T);
    impl<T> MutPtr<T> {
        #[inline]
        fn ptr(&self) -> *mut T {
            self.0
        }
    }
    unsafe impl<T: Send> Send for MutPtr<T> {}
    unsafe impl<T: Send> Sync for MutPtr<T> {}
    let ptr = MutPtr(result.as_mut_ptr());
    type BatchSlot = CachePadded<UnsafeCell<Option<Result<(), QError>>>>;
    let outcomes: Vec<BatchSlot> = (0..n_batches)
        .map(|_| CachePadded(UnsafeCell::new(None)))
        .collect();
    struct OutcomePtr(*const BatchSlot);
    impl OutcomePtr {
        #[inline]
        fn ptr(&self) -> *const BatchSlot {
            self.0
        }
    }
    unsafe impl Sync for OutcomePtr {}
    let out_ptr = OutcomePtr(outcomes.as_ptr());

    if pool::try_run_exact(n_batches, |batch| {
        let start = batch * width;
        let chunk_len = (len - start).min(width);
        // SAFETY: batches partition `result` into disjoint `[start..start+chunk_len)` slices
        // and `batch` uniquely owns `outcomes[batch]`.
        let slots = unsafe { std::slice::from_raw_parts_mut(ptr.ptr().add(start), chunk_len) };
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_chunk(batch, slots)))
            .unwrap_or_else(|_| {
                first_cancelled.fetch_min(batch + 1, Ordering::Relaxed);
                Err(ops::domain())
            });
        unsafe { *(*out_ptr.ptr().add(batch)).0.get() = Some(outcome); }
    }) {
        let mut answer = Ok(());
        for slot in outcomes {
            let joined = slot.0.into_inner().expect("every batch executed");
            answer = answer.and(joined);
        }
        return answer;
    }

    std::thread::scope(|scope| -> Result<(), QError> {
        let mut tasks = Vec::new();
        let mut answer = Ok(());
        for (batch, slots) in result.chunks_mut(width).enumerate() {
            match std::thread::Builder::new()
                .name("krustdb-worker".into())
                .spawn_scoped(scope, move || run_chunk(batch, slots))
            {
                Ok(task) => tasks.push(task),
                Err(e) => {
                    first_cancelled.store(0, Ordering::Relaxed);
                    answer = Err(QError::os(&e));
                    break;
                }
            }
        }
        /*
         * Join every task in input order. An unjoined panic would
         * escape the scope and replace an earlier failure.
         */
        for task in tasks {
            let joined = task.join().unwrap_or_else(|_| {
                first_cancelled.store(0, Ordering::Relaxed);
                Err(ops::domain())
            });
            answer = answer.and(joined);
        }
        answer
    })
}

#[test]
fn short_calls_honor_deadlines_and_worker_cancellation() {
    use crate::{Mode, Value, parse::parse_lambda};
    let syntax = parse_lambda("{7-x}", Mode::Q).unwrap();
    let program = syntax.program.as_ref().unwrap();
    let first_cancelled = AtomicUsize::new(1);
    let worker = WorkerLimit {
        first_cancelled: &first_cancelled,
        batch: 1,
    };
    let args = [Value::Long(9)];
    for (deadline, limit) in [
        (None, Some(worker)),
        (Some(std::time::Instant::now()), None),
    ] {
        let error = program.run_worker(&args, deadline, limit).unwrap_err();
        assert_eq!(error.text(), "stop");
    }
    first_cancelled.store(2, Ordering::Relaxed);
    let value = program.run_worker(&args, None, Some(worker)).unwrap();
    assert_eq!(value, Value::Long(-2));
}
