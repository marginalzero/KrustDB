//! Per-thread C allocation statistics. Small freed objects can be reused by
//! their owner. A last reference released by another thread goes straight
//! back to the allocator and updates the originating thread's counters.
use std::{
    alloc::{self, Layout},
    cell::RefCell,
    ptr::{self, NonNull},
    sync::{
        Arc,
        atomic::{AtomicI64, Ordering::Relaxed},
    },
};

#[derive(Default)]
struct Usage {
    live: AtomicI64,
    reserved: AtomicI64,
    peak: AtomicI64,
}
#[repr(align(16))]
struct Prefix {
    owner: *const Usage,
}

const CLASSES: usize = 5; // 16, 32, 64, 128 and 256-byte K objects
const PER_CLASS: usize = 16;

#[derive(Default)]
struct Pool {
    usage: Arc<Usage>,
    free: [Vec<NonNull<u8>>; CLASSES],
}
thread_local! { static POOL: RefCell<Pool> = RefCell::default(); }

fn class(size: usize) -> Option<usize> {
    (size.is_power_of_two() && (16..=256).contains(&size)).then(|| size.ilog2() as usize - 4)
}
fn backing(layout: Layout) -> Layout {
    Layout::new::<Prefix>()
        .extend(layout)
        .expect("checked allocation layout")
        .0
}

pub(super) fn fits(layout: Layout) -> bool {
    Layout::new::<Prefix>().extend(layout).is_ok()
}

/// Return the block and release its ownership reference.
unsafe fn discard(base: NonNull<u8>, layout: Layout) {
    unsafe {
        let owner = Arc::from_raw((*base.as_ptr().cast::<Prefix>()).owner);
        owner.reserved.fetch_sub(layout.size() as i64, Relaxed);
        alloc::dealloc(base.as_ptr(), backing(layout));
    }
}
impl Pool {
    fn clear(&mut self) {
        for (i, free) in self.free.iter_mut().enumerate() {
            let layout = Layout::from_size_align(16 << i, 16).unwrap();
            for block in free.drain(..) {
                unsafe { discard(block, layout) };
            }
        }
    }
}
impl Drop for Pool {
    fn drop(&mut self) {
        self.clear();
    }
}

pub(super) fn allocate(layout: Layout) -> *mut u8 {
    POOL.with_borrow_mut(|pool| {
        let cached = class(layout.size()).and_then(|i| pool.free[i].pop());
        let block = if let Some(base) = cached {
            let object = unsafe { base.as_ptr().add(size_of::<Prefix>()) };
            unsafe {
                ptr::write_bytes(object, 0, layout.size());
            }
            object
        } else {
            let full = backing(layout);
            let base = unsafe { alloc::alloc_zeroed(full) };
            if base.is_null() {
                alloc::handle_alloc_error(full);
            }
            unsafe {
                base.cast::<Prefix>().write(Prefix {
                    owner: Arc::into_raw(Arc::clone(&pool.usage)),
                });
            }
            let reserved =
                pool.usage.reserved.fetch_add(layout.size() as i64, Relaxed) + layout.size() as i64;
            pool.usage.peak.fetch_max(reserved, Relaxed);
            unsafe { base.add(size_of::<Prefix>()) }
        };
        pool.usage.live.fetch_add(layout.size() as i64, Relaxed);
        block
    })
}

pub(super) unsafe fn release(object: *mut u8, layout: Layout) {
    let base = unsafe { NonNull::new_unchecked(object.sub(size_of::<Prefix>())) };
    let owner = unsafe { (*base.as_ptr().cast::<Prefix>()).owner };
    unsafe {
        (*owner).live.fetch_sub(layout.size() as i64, Relaxed);
    }
    if let Some(i) = class(layout.size()) {
        let cached = POOL.try_with(|cell| {
            let mut pool = cell.borrow_mut();
            if owner == Arc::as_ptr(&pool.usage) && pool.free[i].len() < PER_CLASS {
                pool.free[i].push(base);
                true
            } else {
                false
            }
        });
        if cached == Ok(true) {
            return;
        }
    }
    unsafe {
        discard(base, layout);
    }
    krustdb_engine::memory::released_allocation(layout.size());
}

pub(super) fn snapshot() -> [i64; 3] {
    POOL.with_borrow(|p| {
        [
            p.usage.live.load(Relaxed),
            p.usage.reserved.load(Relaxed),
            p.usage.peak.load(Relaxed),
        ]
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn gc(level: i64) -> i64 {
    if level != 0 {
        POOL.with_borrow_mut(Pool::clear);
    }
    krustdb_engine::memory::collect()
}

#[unsafe(no_mangle)]
pub extern "C" fn m9() {
    POOL.with_borrow_mut(|pool| {
        pool.clear();
        pool.usage
            .peak
            .store(pool.usage.reserved.load(Relaxed), Relaxed);
    });
}

fn main_thread() -> bool {
    #[cfg(target_vendor = "apple")]
    {
        unsafe { libc::pthread_main_np() != 0 }
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        unsafe { libc::syscall(libc::SYS_gettid) == libc::c_long::from(libc::getpid()) }
    }
    #[cfg(not(any(target_vendor = "apple", target_os = "linux", target_os = "android")))]
    {
        static MAIN: std::sync::OnceLock<std::thread::ThreadId> = std::sync::OnceLock::new();
        *MAIN.get_or_init(|| std::thread::current().id()) == std::thread::current().id()
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn m4(mode: i32) -> super::K {
    match mode {
        0 => unsafe { super::vector(7, &snapshot()) },
        1 => {
            let stats = if main_thread() {
                let table = super::interned()
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                [table.entries.len() as i64, table.bytes]
            } else {
                [i64::MIN; 2]
            };
            unsafe { super::vector(7, &stats) }
        }
        _ => super::pending("domain"),
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn setm(mode: i32) -> i32 {
    // All KrustDB interning remains safe for simultaneous Rust and C callers.
    static MODE: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
    MODE.swap(mode, Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn foreign_releases_charge_the_allocator_thread_and_cached_slots_are_cleared() {
        m9();
        let initial = snapshot()[0];
        let value = super::super::kj(42);
        assert!(snapshot()[0] > initial);
        let address = value as usize;
        std::thread::spawn(move || {
            unsafe {
                super::super::r0(address as super::super::K);
            }
            assert_eq!(snapshot()[0], 0);
        })
        .join()
        .unwrap();
        assert_eq!(snapshot()[0], initial);
        let obj = super::super::kj(17);
        unsafe {
            super::super::r0(obj);
        }
        assert!(snapshot()[1] > initial);
        m9();
        assert_eq!(snapshot(), [initial; 3]);
    }
}
