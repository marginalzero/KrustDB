//! Host allocator measurements for q workspace commands. Unsupported counters
//! are q long nulls. Peak heap is the largest reserved size observed here.
mod budget;
pub use budget::{WorkspaceAllocator, configure_workspace_limit};

use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering::Relaxed};

pub(crate) static MAPPED: AtomicU64 = AtomicU64::new(0);
const LARGE_ALLOCATION: usize = 64 * 1024 * 1024;
static IMMEDIATE_GC: AtomicBool = AtomicBool::new(false);

/// Select q's process-wide immediate collection policy for large released buffers.
pub fn set_immediate_gc(enabled: bool) {
    IMMEDIATE_GC.store(enabled, Relaxed);
}

pub(crate) fn immediate_gc() -> bool {
    IMMEDIATE_GC.load(Relaxed)
}

/// Called after an owned buffer has returned its allocation to the host.
/// A mapped region releases its pages through its own unmap operation.
pub fn released_allocation(bytes: usize) {
    if bytes >= LARGE_ALLOCATION && immediate_gc() {
        collect();
    }
}

const UNKNOWN: i64 = i64::MIN;
static PEAK: AtomicI64 = AtomicI64::new(0);

#[cfg(target_vendor = "apple")]
fn heap_sizes() -> (i64, i64) {
    let mut stats = std::mem::MaybeUninit::uninit();
    unsafe {
        libc::malloc_zone_statistics(std::ptr::null_mut(), stats.as_mut_ptr());
        let stats = stats.assume_init();
        (stats.size_in_use as i64, stats.size_allocated as i64)
    }
}
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn heap_sizes() -> (i64, i64) {
    type Info = unsafe extern "C" fn() -> libc::mallinfo2;
    static INFO: std::sync::OnceLock<Option<Info>> = std::sync::OnceLock::new();
    let function = INFO.get_or_init(|| unsafe {
        // Older glibc releases can still run the executable.
        let symbol = libc::dlsym(libc::RTLD_DEFAULT, c"mallinfo2".as_ptr());
        (!symbol.is_null()).then(|| std::mem::transmute::<*mut libc::c_void, Info>(symbol))
    });
    let Some(function) = function else {
        return (UNKNOWN, UNKNOWN);
    };
    let stats = unsafe { function() };
    (
        stats.uordblks.saturating_add(stats.hblkhd) as i64,
        stats.arena.saturating_add(stats.hblkhd) as i64,
    )
}
#[cfg(not(any(target_vendor = "apple", all(target_os = "linux", target_env = "gnu"))))]
fn heap_sizes() -> (i64, i64) {
    (UNKNOWN, UNKNOWN)
}

#[cfg(any(target_vendor = "apple", target_os = "linux"))]
fn physical_bytes() -> i64 {
    let pages = unsafe { libc::sysconf(libc::_SC_PHYS_PAGES) } as i64;
    let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as i64;
    if pages <= 0 || size <= 0 {
        UNKNOWN
    } else {
        pages.checked_mul(size).unwrap_or(UNKNOWN)
    }
}
#[cfg(not(any(target_vendor = "apple", target_os = "linux")))]
fn physical_bytes() -> i64 {
    UNKNOWN
}

/// Per-index admission threshold for optional retained lookup structures.
/// The allocator still enforces the process-wide workspace limit.
pub(crate) fn index_budget() -> usize {
    let limit = budget::limit_bytes();
    if limit <= 0 { 0 } else { (limit as usize / 8).max(1) }
}

/// A planning ceiling, independent of the allocator's hard workspace limit.
/// Container limits can be much lower than the physical host memory.
#[cfg(feature = "sql")]
pub(crate) fn archive_memory() -> usize {
    let mut limit = usize::try_from(physical_bytes()).unwrap_or(usize::MAX);
    if let Ok(n) = usize::try_from(budget::limit_bytes()) && n != 0 {
        limit = limit.min(n);
    }
    #[cfg(target_os = "linux")]
    for path in ["/sys/fs/cgroup/memory.max", "/sys/fs/cgroup/memory/memory.limit_in_bytes"] {
        if let Ok(s) = std::fs::read_to_string(path) && let Ok(n) = s.trim().parse::<usize>() && n != 0 {
            limit = limit.min(n);
        }
    }
    limit
}

/// Returns `true` when `bytes` of temporary scratch memory fit comfortably
/// within the configured `-w` workspace budget (or when no limit is set).
pub(crate) fn fits_scratch(bytes: usize) -> bool {
    budget::fits_scratch(bytes)
}

pub(crate) fn workspace() -> [i64; 6] {
    let (used, heap) = heap_sizes();
    let peak = if heap == UNKNOWN {
        UNKNOWN
    } else {
        heap.max(PEAK.fetch_max(heap, Relaxed))
    };
    [
        used,
        heap,
        peak,
        budget::limit_bytes(),
        MAPPED.load(Relaxed) as i64,
        physical_bytes(),
    ]
}

pub(crate) fn used() -> Option<i64> {
    let used = heap_sizes().0;
    (used != UNKNOWN).then_some(used)
}

/// Request release of allocator pages. On Darwin the allocator reports the
/// released bytes. On glibc report the observed reduction in reserved heap.
pub fn collect() -> i64 {
    #[cfg(target_vendor = "apple")]
    {
        unsafe extern "C" {
            fn malloc_zone_pressure_relief(zone: *mut libc::malloc_zone_t, goal: usize) -> usize;
        }
        unsafe { malloc_zone_pressure_relief(std::ptr::null_mut(), 0) as i64 }
    }
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        let before = heap_sizes().1;
        unsafe {
            libc::malloc_trim(0);
        }
        let after = heap_sizes().1;
        if before == UNKNOWN || after == UNKNOWN {
            0
        } else {
            before.saturating_sub(after).max(0)
        }
    }
    #[cfg(not(any(target_vendor = "apple", all(target_os = "linux", target_env = "gnu"))))]
    {
        0
    }
}

/// Logical bytes reserved by instrumented operators across this process.
/// Output is counted while under construction, not after handoff. This
/// excludes allocator slack, hash tables and mappings. No admission policy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OperatorMemory {
    pub scratch: u64,
    pub output: u64,
    pub peak_scratch: u64,
    pub peak_output: u64,
}

static SCRATCH: AtomicU64 = AtomicU64::new(0);
static OUTPUT: AtomicU64 = AtomicU64::new(0);
static PEAK_SCRATCH: AtomicU64 = AtomicU64::new(0);
static PEAK_OUTPUT: AtomicU64 = AtomicU64::new(0);

/// Individually sampled counters for fixed-width equijoins.
pub fn operator_memory() -> OperatorMemory {
    OperatorMemory {
        scratch: SCRATCH.load(Relaxed),
        output: OUTPUT.load(Relaxed),
        peak_scratch: PEAK_SCRATCH.load(Relaxed),
        peak_output: PEAK_OUTPUT.load(Relaxed),
    }
}

pub(crate) struct JoinReservation { scratch: u64, output: u64 }

impl JoinReservation {
    pub(crate) fn new(count: usize, batch: usize, widths: impl Iterator<Item = usize>) -> Option<Self> {
        let mut row = 0usize;
        let mut widest = 0;
        for width in widths {
            row = row.checked_add(width)?;
            widest = widest.max(width);
        }
        let output = row.checked_mul(count)? as u64;
        let scratch = (2 * size_of::<usize>()).checked_add(widest)?.checked_mul(count.min(batch))? as u64;
        fn reserve(counter: &AtomicU64, bytes: u64) -> Option<u64> {
            let mut n = counter.load(Relaxed);
            loop {
                match counter.compare_exchange_weak(n, n.checked_add(bytes)?, Relaxed, Relaxed) {
                    Ok(old) => return Some(old),
                    Err(current) => n = current,
                }
            }
        }
        let s = reserve(&SCRATCH, scratch)?;
        let Some(o) = reserve(&OUTPUT, output) else {
            SCRATCH.fetch_sub(scratch, Relaxed);
            return None;
        };
        PEAK_SCRATCH.fetch_max(s + scratch, Relaxed);
        PEAK_OUTPUT.fetch_max(o + output, Relaxed);
        Some(Self { scratch, output })
    }
}

impl Drop for JoinReservation {
    fn drop(&mut self) {
        SCRATCH.fetch_sub(self.scratch, Relaxed);
        OUTPUT.fetch_sub(self.output, Relaxed);
    }
}

#[test]
fn operator_reservations_bound_position_scratch_and_check_overflow() {
    assert!(JoinReservation::new(usize::MAX, 1, [8].into_iter()).is_none());
    let a = JoinReservation::new(4000, 2048, [8, 4].into_iter()).unwrap();
    let b = JoinReservation::new(3, 2048, [8].into_iter()).unwrap();
    assert_eq!(a.scratch, (2048 * (2 * size_of::<usize>() + 8)) as u64);
    assert_eq!(a.output, 48000);
    assert!(operator_memory().output >= a.output + b.output);
    drop((a, b));
    assert!(operator_memory().peak_output >= 48024);
}
