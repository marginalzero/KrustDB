//! Persistent, low-latency, panic-safe scoped worker pool for morsel-driven
//! parallel execution of columnar scans, filters, aggregations, sorts, and joins.
//!
//! Layout is designed around cache-coherence isolation (128-byte padding for
//! Apple Silicon cache lines and x86_64 spatial-prefetcher pairs):
//! - Read-only job dispatch metadata lives on its own cache line.
//! - Each worker owns a dedicated 128-byte-aligned completion slot so finishing
//!   workers never contend on a shared `remaining` atomic or invalidate dispatch data.
//! - Parallel result collection uses lock-free 128-byte-aligned slots with zero
//!   mutexes and zero false sharing.
use std::{
    cell::UnsafeCell,
    mem::MaybeUninit,
    panic::{AssertUnwindSafe, catch_unwind},
    ptr,
    sync::{
        Condvar, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicPtr, AtomicU64, AtomicUsize, Ordering},
    },
    thread,
};

/// 128-byte alignment isolates hot per-thread state across both Apple Silicon
/// (128B cache lines) and x86_64 adjacent-line prefetchers (2×64B).
#[repr(align(128))]
pub(crate) struct CachePadded<T>(pub(crate) T);

/// Upper bound on worker-pool parallelism (supports up to 192+ core metal instances).
pub(crate) const MAX_QUERY_THREADS: usize = 256;

#[cfg(target_vendor = "apple")]
fn detect_perf_cores() -> usize {
    let mut count: i32 = 0;
    let mut size = size_of::<i32>();
    // Prefer performance cores on Apple Silicon to avoid E-core stragglers.
    let rc = unsafe {
        libc::sysctlbyname(
            c"hw.perflevel0.physicalcpu".as_ptr(),
            (&raw mut count).cast(),
            &raw mut size,
            ptr::null_mut(),
            0,
        )
    };
    if rc == 0 && count > 0 {
        return (count as usize).min(MAX_QUERY_THREADS);
    }
    thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1)
        .min(MAX_QUERY_THREADS)
}

#[cfg(not(target_vendor = "apple"))]
fn detect_perf_cores() -> usize {
    thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1)
        .min(MAX_QUERY_THREADS)
}

fn env_threads_override() -> Option<usize> {
    static OVERRIDE: OnceLock<Option<usize>> = OnceLock::new();
    *OVERRIDE.get_or_init(|| {
        std::env::var("KRUSTDB_THREADS")
            .ok()
            .and_then(|val| val.parse::<usize>().ok())
            .filter(|&n| n >= 1)
            .map(|n| n.min(MAX_QUERY_THREADS))
    })
}

fn detected_default_threads() -> usize {
    static DETECTED: OnceLock<usize> = OnceLock::new();
    *DETECTED.get_or_init(|| detect_perf_cores().max(1))
}

fn default_threads() -> usize {
    env_threads_override().unwrap_or_else(detected_default_threads)
}

#[inline]
fn resolve_query_threads(worker_limit: usize, env_override: Option<usize>, detected: usize) -> usize {
    if let Some(n) = env_override {
        return n.clamp(1, MAX_QUERY_THREADS);
    }
    match worker_limit {
        0 => detected.clamp(1, MAX_QUERY_THREADS),
        n => n.clamp(1, MAX_QUERY_THREADS),
    }
}

/// Effective thread count for internal vectorized query kernels.
/// Respects `KRUSTDB_THREADS` (cached once) and explicit `-s N` settings while
/// defaulting to detected cores (all cores on Linux, P-cores on Apple Silicon).
#[inline]
pub(crate) fn query_threads(worker_limit: usize) -> usize {
    resolve_query_threads(worker_limit, env_threads_override(), detected_default_threads())
}

/// Read-only during worker execution: stays in MESI Shared state on all cores.
#[repr(align(128))]
struct Dispatch {
    /// Function pointer: `fn(data: *const (), tid: usize, total_threads: usize)`
    call: AtomicPtr<()>,
    data: AtomicPtr<()>,
    // Publish the participating worker count in the same atomic operation
    // as the job number. Workers that did not participate in the last job
    // can still be waking up while the next dispatch is being prepared.
    epoch: AtomicU64,
}

impl Dispatch {
    const STEP: u64 = MAX_QUERY_THREADS.next_power_of_two() as u64;

    fn next_epoch(&self, threads: usize) -> u64 {
        debug_assert!((2..=MAX_QUERY_THREADS).contains(&threads));
        let current = self.epoch.load(Ordering::Relaxed) & !(Self::STEP - 1);
        // Do not reuse a stale completion stamp, even on 32-bit hosts.
        current.checked_add(Self::STEP).expect("worker dispatch epoch exhausted") | (threads - 1) as u64
    }

    fn threads(epoch: u64) -> usize {
        (epoch & (Self::STEP - 1)) as usize + 1
    }
}

/// Private per-worker completion cache line: written only by its owning worker.
struct WorkerSlot {
    done_epoch: AtomicU64,
    panicked: AtomicBool,
}

/// Cold sleep/wake state isolated on its own cache line (untouched on hot spin path).
#[repr(align(128))]
struct SleepState {
    parked: AtomicUsize,
    coordinator_waiting: AtomicBool,
    wake_lock: Mutex<()>,
    wake_cv: Condvar,
    done_lock: Mutex<()>,
    done_cv: Condvar,
}

struct Shared {
    dispatch: Dispatch,
    sleep: SleepState,
    workers: Box<[CachePadded<WorkerSlot>]>,
}

struct Pool {
    busy: Mutex<()>,
    max_workers: usize,
    shared: &'static Shared,
}

const SPIN_ITERS: usize = 4000;

fn worker_loop(worker_idx: usize, shared: &'static Shared) {
    let tid = worker_idx + 1;
    let slot = &shared.workers[worker_idx].0;
    let mut seen_epoch = 0;
    loop {
        let mut epoch = shared.dispatch.epoch.load(Ordering::Acquire);
        if epoch == seen_epoch {
            for _ in 0..SPIN_ITERS {
                std::hint::spin_loop();
                epoch = shared.dispatch.epoch.load(Ordering::Acquire);
                if epoch != seen_epoch {
                    break;
                }
            }
        }
        if epoch == seen_epoch {
            shared.sleep.parked.fetch_add(1, Ordering::SeqCst);
            let mut guard = shared.sleep.wake_lock.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                epoch = shared.dispatch.epoch.load(Ordering::SeqCst);
                if epoch != seen_epoch {
                    break;
                }
                guard = shared.sleep.wake_cv.wait(guard).unwrap_or_else(|e| e.into_inner());
            }
            drop(guard);
            shared.sleep.parked.fetch_sub(1, Ordering::SeqCst);
        }
        seen_epoch = epoch;
        let total = Dispatch::threads(epoch);
        if tid < total {
            let call_ptr = shared.dispatch.call.load(Ordering::Acquire);
            let data_ptr = shared.dispatch.data.load(Ordering::Acquire);
            // SAFETY: this worker belongs to this exact epoch, so the
            // coordinator cannot replace the callback or release its data
            // before this worker publishes done_epoch below.
            let func: fn(*const (), usize, usize) = unsafe { std::mem::transmute(call_ptr) };
            let res = catch_unwind(AssertUnwindSafe(|| func(data_ptr, tid, total)));
            if res.is_err() {
                slot.panicked.store(true, Ordering::Relaxed);
            }
            // Publish completion on this worker's private cache line (SeqCst Dekker pair
            // with `coordinator_waiting` prevents lost wakeups on ARM64).
            slot.done_epoch.store(epoch, Ordering::SeqCst);
            if shared.sleep.coordinator_waiting.load(Ordering::SeqCst) {
                let _g = shared.sleep.done_lock.lock().unwrap_or_else(|e| e.into_inner());
                shared.sleep.done_cv.notify_one();
            }
        }
    }
}

fn global_pool() -> &'static Pool {
    static POOL: OnceLock<Pool> = OnceLock::new();
    POOL.get_or_init(|| {
        let max_threads = default_threads().max(1);
        let max_workers = max_threads.saturating_sub(1);
        let workers: Vec<CachePadded<WorkerSlot>> = (0..max_workers)
            .map(|_| {
                CachePadded(WorkerSlot {
                    done_epoch: AtomicU64::new(0),
                    panicked: AtomicBool::new(false),
                })
            })
            .collect();
        let shared: &'static Shared = Box::leak(Box::new(Shared {
            dispatch: Dispatch {
                call: AtomicPtr::new(ptr::null_mut()),
                data: AtomicPtr::new(ptr::null_mut()),
                epoch: AtomicU64::new(0),
            },
            sleep: SleepState {
                parked: AtomicUsize::new(0),
                coordinator_waiting: AtomicBool::new(false),
                wake_lock: Mutex::new(()),
                wake_cv: Condvar::new(),
                done_lock: Mutex::new(()),
                done_cv: Condvar::new(),
            },
            workers: workers.into_boxed_slice(),
        }));
        // Count only live, contiguous slots. On a large host with a process
        // thread limit, never wait for a worker that could not be started.
        let mut started = 0;
        for w in 0..max_workers {
            if thread::Builder::new()
                .name(format!("krustdb-q{w}"))
                .spawn(move || worker_loop(w, shared)).is_err()
            {
                break;
            }
            started += 1;
        }
        Pool {
            busy: Mutex::new(()),
            max_workers: started,
            shared,
        }
    })
}

/// Ensures all participating workers finish before the caller's stack frame
/// returns or unwinds.
struct WaitGuard {
    shared: &'static Shared,
    active_workers: usize,
    target_epoch: u64,
}

impl WaitGuard {
    #[inline]
    fn all_done(&self, order: Ordering) -> bool {
        for w in 0..self.active_workers {
            if self.shared.workers[w].0.done_epoch.load(order) != self.target_epoch {
                return false;
            }
        }
        true
    }
}

impl Drop for WaitGuard {
    fn drop(&mut self) {
        if self.all_done(Ordering::Acquire) {
            return;
        }
        for _ in 0..SPIN_ITERS {
            std::hint::spin_loop();
            if self.all_done(Ordering::Acquire) {
                return;
            }
        }
        let mut guard = self
            .shared
            .sleep
            .done_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.shared
            .sleep
            .coordinator_waiting
            .store(true, Ordering::SeqCst);
        while !self.all_done(Ordering::SeqCst) {
            guard = self
                .shared
                .sleep
                .done_cv
                .wait(guard)
                .unwrap_or_else(|e| e.into_inner());
        }
        self.shared
            .sleep
            .coordinator_waiting
            .store(false, Ordering::Relaxed);
    }
}

/// A scheduling hint for callers with a cheaper serial algorithm. The
/// normal pool dispatch must still handle a race or a nested invocation.
pub(crate) fn can_split() -> bool {
    let pool = global_pool();
    pool.max_workers != 0 && pool.busy.try_lock().is_ok()
}

/// Execute `f(tid, actual_threads)` in parallel across up to `requested` threads.
/// Thread `0` runs on the caller thread; threads `1..actual_threads` run on the
/// persistent worker pool. Non-reentrant calls fall back cleanly to 1 thread.
pub(crate) fn run_parallel<F: Fn(usize, usize) + Sync>(requested: usize, f: F) {
    if requested <= 1 {
        f(0, 1);
        return;
    }
    let pool = global_pool();
    let max_threads = pool.max_workers + 1;
    let threads = requested.min(max_threads);
    if threads <= 1 {
        f(0, 1);
        return;
    }
    let Ok(_guard) = pool.busy.try_lock() else {
        f(0, 1);
        return;
    };

    fn trampoline<F: Fn(usize, usize) + Sync>(data: *const (), tid: usize, total: usize) {
        // SAFETY: `data` points to `f` on caller's stack, kept live by `WaitGuard`.
        let f = unsafe { &*data.cast::<F>() };
        f(tid, total);
    }

    let shared = pool.shared;
    shared
        .dispatch
        .data
        .store((&raw const f).cast::<()>().cast_mut(), Ordering::Relaxed);
    shared
        .dispatch
        .call
        .store(trampoline::<F> as *mut (), Ordering::Relaxed);

    let next_epoch = shared.dispatch.next_epoch(threads);
    let active_workers = threads - 1;
    let wait_guard = WaitGuard {
        shared,
        active_workers,
        target_epoch: next_epoch,
    };
    // Publish job and wake any parked workers (SeqCst Dekker pair prevents lost wakeups on ARM64).
    shared.dispatch.epoch.store(next_epoch, Ordering::SeqCst);
    if shared.sleep.parked.load(Ordering::SeqCst) > 0 {
        let _w = shared.sleep.wake_lock.lock().unwrap_or_else(|e| e.into_inner());
        shared.sleep.wake_cv.notify_all();
    }

    // Run chunk 0 on caller thread.
    f(0, threads);

    // Wait for all workers before dropping `f` or `_guard`.
    drop(wait_guard);
    let mut any_panicked = false;
    for w in 0..active_workers {
        let slot = &shared.workers[w].0;
        if slot.panicked.load(Ordering::Relaxed) {
            slot.panicked.store(false, Ordering::Relaxed);
            any_panicked = true;
        }
    }
    assert!(
        !any_panicked,
        "worker thread panicked during parallel query execution"
    );
}

/// Attempt to execute `f(tid)` simultaneously on `threads` threads (`0` on the
/// caller thread, `1..threads` on persistent pool workers) without oversubscription
/// or single-thread fallback. Returns `false` if the pool is already busy or has
/// fewer threads than requested, letting callers fall back to scoped OS threads.
pub(crate) fn try_run_exact<F: Fn(usize) + Sync>(threads: usize, f: F) -> bool {
    if threads <= 1 {
        f(0);
        return true;
    }
    let pool = global_pool();
    if threads > pool.max_workers + 1 {
        return false;
    }
    let Ok(_guard) = pool.busy.try_lock() else {
        return false;
    };

    fn trampoline<F: Fn(usize) + Sync>(data: *const (), tid: usize, _total: usize) {
        // SAFETY: `data` points to `f` on caller's stack, kept live by `WaitGuard`.
        let f = unsafe { &*data.cast::<F>() };
        f(tid);
    }

    let shared = pool.shared;
    shared
        .dispatch
        .data
        .store((&raw const f).cast::<()>().cast_mut(), Ordering::Relaxed);
    shared
        .dispatch
        .call
        .store(trampoline::<F> as *mut (), Ordering::Relaxed);

    let next_epoch = shared.dispatch.next_epoch(threads);
    let active_workers = threads - 1;
    let wait_guard = WaitGuard {
        shared,
        active_workers,
        target_epoch: next_epoch,
    };
    shared.dispatch.epoch.store(next_epoch, Ordering::SeqCst);
    if shared.sleep.parked.load(Ordering::SeqCst) > 0 {
        let _w = shared.sleep.wake_lock.lock().unwrap_or_else(|e| e.into_inner());
        shared.sleep.wake_cv.notify_all();
    }

    f(0);

    drop(wait_guard);
    let mut any_panicked = false;
    for w in 0..active_workers {
        let slot = &shared.workers[w].0;
        if slot.panicked.load(Ordering::Relaxed) {
            slot.panicked.store(false, Ordering::Relaxed);
            any_panicked = true;
        }
    }
    assert!(
        !any_panicked,
        "worker thread panicked during parallel execution"
    );
    true
}

/// Run `tasks` logical work items `0..tasks` in parallel across up to `tasks`
/// pool threads. If fewer threads participate (e.g. re-entrancy fallback),
/// participating threads stride over all `0..tasks` so every work item runs.
pub(crate) fn for_each_task<F: Fn(usize) + Sync>(tasks: usize, f: F) {
    if tasks <= 1 {
        if tasks == 1 {
            f(0);
        }
        return;
    }
    run_parallel(tasks, |tid, actual| {
        let mut task = tid;
        while task < tasks {
            f(task);
            task += actual;
        }
    });
}

/// Fill disjoint sections of one output slice. Each task acquires its
/// section once, even if a nested call uses fewer workers than requested.
pub(crate) fn for_each_chunk_mut<T: Send>(out: &mut [T], workers: usize, fill: impl Fn(usize, &mut [T]) + Sync) {
    if out.is_empty() { return; }
    if workers <= 1 {
        fill(0, out);
        return;
    }
    let step = out.len().div_ceil(workers);
    let pieces: Vec<_> = out.chunks_mut(step).map(Mutex::new).collect();
    for_each_task(pieces.len(), |i| fill(i * step, &mut pieces[i].lock().unwrap()));
}

/// Execute `tasks` work items `0..tasks` in parallel and collect their results in
/// deterministic order using lock-free 128-byte-aligned slots (zero mutexes, zero
/// false sharing, panic-safe drop on unwind).
pub(crate) fn collect_parallel<R: Send, F>(tasks: usize, f: F) -> Vec<R>
where
    F: Fn(usize) -> R + Sync,
{
    if tasks == 0 {
        return Vec::new();
    }
    if tasks == 1 {
        return vec![f(0)];
    }

    struct Slot<R> {
        val: UnsafeCell<MaybeUninit<R>>,
        init: AtomicBool,
    }
    struct SyncSlots<R>(Vec<CachePadded<Slot<R>>>);
    // SAFETY: Each task index `0..tasks` is written by at most one thread before join.
    unsafe impl<R: Send> Sync for SyncSlots<R> {}
    impl<R> Drop for SyncSlots<R> {
        fn drop(&mut self) {
            for s in &mut self.0 {
                if *s.0.init.get_mut() {
                    // SAFETY: `init` is set only after `val` is initialized and cleared on take.
                    unsafe { s.0.val.get_mut().assume_init_drop(); }
                }
            }
        }
    }

    let mut slots = SyncSlots(
        (0..tasks)
            .map(|_| {
                CachePadded(Slot {
                    val: UnsafeCell::new(MaybeUninit::uninit()),
                    init: AtomicBool::new(false),
                })
            })
            .collect(),
    );

    let slots_ref = &slots;
    for_each_task(tasks, |task| {
        let res = f(task);
        let slot = &slots_ref.0[task].0;
        // SAFETY: Task indices are strictly disjoint across threads.
        unsafe { (*slot.val.get()).write(res); }
        slot.init.store(true, Ordering::Release);
    });

    let mut out = Vec::with_capacity(tasks);
    for s in &mut slots.0 {
        debug_assert!(*s.0.init.get_mut());
        *s.0.init.get_mut() = false;
        // SAFETY: Every task `0..tasks` completed and initialized its slot.
        out.push(unsafe { s.0.val.get_mut().assume_init_read() });
    }
    out
}

/// Partition `len` items into contiguous chunks aligned to `align` (power of 2)
/// across up to `threads`, returning one `R` per chunk in deterministic order.
pub(crate) fn map_chunks<R: Send, F>(
    len: usize,
    align: usize,
    min_per_thread: usize,
    threads: usize,
    f: F,
) -> Vec<R>
where
    F: Fn(std::ops::Range<usize>) -> R + Sync,
{
    let n_threads = threads.min(len / min_per_thread.max(1)).max(1);
    if n_threads <= 1 {
        return vec![f(0..len)];
    }
    let mask = align.saturating_sub(1);
    let raw_step = len.div_ceil(n_threads);
    let step = (raw_step + mask) & !mask;
    let mut ranges = Vec::with_capacity(n_threads);
    let mut start = 0;
    while start < len {
        let end = (start + step).min(len);
        ranges.push(start..end);
        start = end;
    }
    collect_parallel(ranges.len(), |idx| f(ranges[idx].clone()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parallel_map_chunks_matches_sequential_sum() {
        let data: Vec<i64> = (0..500_000).collect();
        let parts = map_chunks(data.len(), 8, 16_384, 4, |r| {
            data[r].iter().copied().sum::<i64>()
        });
        let total: i64 = parts.into_iter().sum();
        assert_eq!(total, data.iter().copied().sum::<i64>());
    }

    #[test]
    fn mutable_chunks_cover_uneven_and_nested_ranges_once() {
        for len in [0, 1, 5, 1027] {
            let mut data = vec![0; len];
            for_each_chunk_mut(&mut data, 4, |outer, part| {
                for_each_chunk_mut(part, 3, |inner, chunk| {
                    for (i, value) in chunk.iter_mut().enumerate() {
                        *value += outer + inner + i + 1;
                    }
                });
            });
            assert_eq!(data, (1..=len).collect::<Vec<_>>());
        }
    }

    #[test]
    fn collect_parallel_handles_more_tasks_than_workers() {
        let out = collect_parallel(17, |i| i * i);
        let expected: Vec<usize> = (0..17).map(|i| i * i).collect();
        assert_eq!(out, expected);
    }

    #[test]
    fn an_idle_worker_observes_the_width_of_its_own_epoch() {
        let dispatch = Dispatch {
            call: AtomicPtr::new(ptr::null_mut()),
            data: AtomicPtr::new(ptr::null_mut()),
            epoch: AtomicU64::new(0),
        };
        let narrow = dispatch.next_epoch(2);
        dispatch.epoch.store(narrow, Ordering::SeqCst);
        let delayed = dispatch.epoch.load(Ordering::Acquire);
        let wide = dispatch.next_epoch(MAX_QUERY_THREADS);
        dispatch.epoch.store(wide, Ordering::SeqCst);
        assert_eq!(Dispatch::threads(delayed), 2);
        assert_eq!(Dispatch::threads(wide), MAX_QUERY_THREADS);
        assert!(wide > narrow);
        assert!(dispatch.next_epoch(2) > wide);
    }

    #[test]
    fn changing_pool_width_executes_each_task_once() {
        let calls: [AtomicUsize; 17] = std::array::from_fn(|_| AtomicUsize::new(0));
        for width in [2, 6, 3, 17, 1, 4].into_iter().cycle().take(1200) {
            for_each_task(width, |i| { calls[i].fetch_add(1, Ordering::Relaxed); });
            for (i, count) in calls.iter().enumerate() {
                assert_eq!(count.swap(0, Ordering::Relaxed), usize::from(i < width));
            }
        }
    }

    #[test]
    fn resolve_query_threads_scales_past_8_and_32_cores() {
        assert_eq!(resolve_query_threads(0, None, 16), 16);
        assert_eq!(resolve_query_threads(0, None, 192), 192);
        assert_eq!(resolve_query_threads(64, None, 16), 64);
        assert_eq!(resolve_query_threads(192, None, 16), 192);
        assert_eq!(resolve_query_threads(0, Some(96), 16), 96);
        assert_eq!(resolve_query_threads(8, Some(96), 16), 96);
        assert_eq!(resolve_query_threads(512, None, 16), MAX_QUERY_THREADS);
        assert_eq!(resolve_query_threads(0, None, 512), MAX_QUERY_THREADS);
        assert_eq!(resolve_query_threads(0, None, 0), 1);
    }
}
