//! Optional accounting allocator for the KrustDB executable. Embedded users
//! retain their own allocator. The counter measures Rust heap requests, including
//! live allocations on secondary threads, excluding native and mapped pages.
//!
//! To avoid MESI cache-line contention on `LIVE` when `-w` is active under
//! parallel execution, small/medium allocations accumulate signed deltas into
//! 128-byte-padded per-thread shards and flush in 32 KiB batches, reclaiming
//! all shards whenever reservations approach `LIMIT`.
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{
    AtomicIsize, AtomicUsize,
    Ordering::{AcqRel, Acquire, Relaxed},
};

pub struct WorkspaceAllocator;

#[repr(align(128))]
struct PaddedUsize(AtomicUsize);

#[repr(align(128))]
struct PaddedIsize(AtomicIsize);

const SHARDS: usize = 64;
const BATCH: usize = 32 * 1024;
const MAX_SLACK: usize = SHARDS * BATCH * 2; // 4 MiB conservative slack bound

/*
 * Before arguments are parsed, count the small startup allocations too.
 * Zero switches the process permanently to the uncounted path.
 * `LIMIT`, `LIVE`, and every delta shard live on separate 128-byte cache lines.
 */
static LIMIT: PaddedUsize = PaddedUsize(AtomicUsize::new(usize::MAX));
static LIVE: PaddedIsize = PaddedIsize(AtomicIsize::new(0));
static SHARDS_DELTA: [PaddedIsize; SHARDS] = [const { PaddedIsize(AtomicIsize::new(0)) }; SHARDS];

#[inline(always)]
fn shard_index() -> usize {
    // Distinct OS thread stacks are separated by >= 512 KiB (1 << 19), so the
    // stack address gives a zero-allocation, zero-FFI per-thread shard index.
    let local = 0usize;
    let mut z = ((&raw const local as usize) >> 19) as u64;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    ((z ^ (z >> 27)) as usize) & (SHARDS - 1)
}

#[cold]
fn reclaim_all_shards() -> isize {
    let mut net = 0isize;
    for shard in &SHARDS_DELTA {
        net = net.saturating_add(shard.0.swap(0, AcqRel));
    }
    if net != 0 {
        LIVE.0.fetch_add(net, AcqRel).saturating_add(net)
    } else {
        LIVE.0.load(Acquire)
    }
}

pub fn configure_workspace_limit(mebibytes: usize) -> Result<(), &'static str> {
    let bytes = mebibytes
        .checked_mul(1 << 20)
        .filter(|&n| i64::try_from(n).is_ok() && n != usize::MAX)
        .ok_or("workspace limit is too large")?;
    LIMIT
        .0
        .compare_exchange(usize::MAX, bytes, AcqRel, Relaxed)
        .map_err(|_| "workspace limit was already configured")?;
    if bytes != 0 && reclaim_all_shards() > bytes as isize {
        exhausted();
    }
    Ok(())
}

pub(super) fn limit_bytes() -> i64 {
    let limit = LIMIT.0.load(Relaxed);
    if limit == usize::MAX { 0 } else { limit as i64 }
}

pub(super) fn fits_scratch(bytes: usize) -> bool {
    let limit = LIMIT.0.load(Relaxed);
    if limit == 0 || limit == usize::MAX {
        return true;
    }
    let live = LIVE.0.load(Relaxed).max(0) as usize;
    if bytes.saturating_mul(2) <= limit.saturating_sub(live.saturating_add(MAX_SLACK)) {
        return true;
    }
    let exact = reclaim_all_shards().max(0) as usize;
    bytes.saturating_mul(2) <= limit.saturating_sub(exact)
}

fn exhausted() -> ! {
    /*
     * The allocator may have been called while stderr or the runtime holds
     * a lock. A fixed diagnostic and immediate exit require no allocation.
     */
    let diagnostic = b"'wsfull\n";
    #[cfg(unix)]
    unsafe {
        libc::write(2, diagnostic.as_ptr().cast(), diagnostic.len());
        libc::_exit(1)
    }
    #[cfg(windows)]
    unsafe {
        unsafe extern "C" {
            fn _write(fd: i32, buf: *const u8, count: u32) -> i32;
            fn _exit(status: i32) -> !;
        }
        _write(2, diagnostic.as_ptr(), diagnostic.len() as u32);
        _exit(1)
    }
}

fn reserve(bytes: usize) {
    let limit = LIMIT.0.load(Relaxed);
    if limit == 0 || bytes == 0 {
        return;
    }
    let limit_i = limit.min(isize::MAX as usize) as isize;
    if bytes <= BATCH
        && limit > MAX_SLACK
        && LIVE.0.load(Relaxed) <= limit_i - (MAX_SLACK as isize)
    {
        let shard = &SHARDS_DELTA[shard_index()].0;
        let after = shard.fetch_add(bytes as isize, Relaxed) + (bytes as isize);
        if after >= BATCH as isize {
            let d = shard.swap(0, AcqRel);
            if d != 0 {
                let live = LIVE.0.fetch_add(d, AcqRel) + d;
                if live > limit_i && reclaim_all_shards() > limit_i {
                    exhausted();
                }
            }
        }
        return;
    }
    if bytes > limit {
        exhausted();
    }
    let live = LIVE.0.fetch_add(bytes as isize, AcqRel).saturating_add(bytes as isize);
    if live > limit_i && reclaim_all_shards() > limit_i {
        exhausted();
    }
}

fn release(bytes: usize) {
    let limit = LIMIT.0.load(Relaxed);
    if limit == 0 || bytes == 0 {
        return;
    }
    if bytes <= BATCH && limit > MAX_SLACK {
        let shard = &SHARDS_DELTA[shard_index()].0;
        let after = shard.fetch_sub(bytes as isize, Relaxed) - (bytes as isize);
        if after <= -(BATCH as isize) {
            let d = shard.swap(0, AcqRel);
            if d != 0 {
                LIVE.0.fetch_add(d, AcqRel);
            }
        }
        return;
    }
    LIVE.0.fetch_sub(bytes as isize, AcqRel);
}

/*
 * The system allocator supplies alignment and the original allocation layout.
 * Reservations are undone on failure. Shrinking releases capacity only after
 * the system allocator accepts the new layout.
 */
unsafe impl GlobalAlloc for WorkspaceAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        reserve(layout.size());
        let p = unsafe { System.alloc(layout) };
        if p.is_null() {
            release(layout.size());
        }
        p
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        reserve(layout.size());
        let p = unsafe { System.alloc_zeroed(layout) };
        if p.is_null() {
            release(layout.size());
        }
        p
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        release(layout.size());
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        let growth = size.saturating_sub(layout.size());
        if growth != 0 {
            reserve(growth);
        }
        let p = unsafe { System.realloc(ptr, layout, size) };
        if p.is_null() {
            release(growth);
        } else if size < layout.size() {
            release(layout.size() - size);
        }
        p
    }
}
