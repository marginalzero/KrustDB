//! POSIX readability callbacks run on the evaluator thread. Registry mutations
//! release the lock before invoking user code, including self-removal.
use super::{K, ki, r0};
use std::cell::Cell;
use std::collections::HashMap;
use std::ptr;
use std::sync::{
    LazyLock, Mutex,
    atomic::{AtomicU64, Ordering},
};

type Callback = unsafe extern "C" fn(i32) -> K;

#[derive(Clone, Copy)]
struct Entry {
    owner: usize,
    generation: u64,
    callback: Callback,
}

static ENTRIES: LazyLock<Mutex<HashMap<i32, Entry>>> = LazyLock::new(Default::default);
static NEXT: AtomicU64 = AtomicU64::new(1);
thread_local! { static OWNER: Cell<usize> = const { Cell::new(0) }; }

pub(super) fn owner() -> usize { OWNER.get() }

#[unsafe(no_mangle)]
pub extern "C" fn krustdb_descriptor_owner_v1(owner: usize) -> usize {
    OWNER.replace(owner)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd1(signed: i32, callback: Option<Callback>) -> K {
    let Some(fd) = signed.checked_abs() else {
        return ptr::null_mut();
    };
    let mut entries = ENTRIES.lock().unwrap();
    // An existing registration owns this descriptor until sd0 or sd0x.
    if entries.contains_key(&fd) {
        return ptr::null_mut();
    }
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return ptr::null_mut();
    }
    if callback.is_none()
        || (signed < 0 && unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0)
    {
        unsafe {
            libc::close(fd);
        }
        return ptr::null_mut();
    }
    entries.insert(
        fd,
        Entry {
            owner: OWNER.get(),
            generation: NEXT.fetch_add(1, Ordering::Relaxed),
            callback: callback.unwrap(),
        },
    );
    ki(fd)
}

#[unsafe(no_mangle)]
pub extern "C" fn sd0x(fd: i32, close: i32) {
    if ENTRIES.lock().unwrap().remove(&fd).is_some() && close != 0 {
        unsafe {
            libc::close(fd);
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn sd0(fd: i32) {
    sd0x(fd, 1);
}

#[unsafe(no_mangle)]
pub extern "C" fn krustdb_descriptor_clear_v1(owner: usize) {
    super::vfs::clear(owner);
    ENTRIES.lock().unwrap().retain(|fd, entry| {
        if entry.owner != owner {
            return true;
        }
        unsafe {
            libc::close(*fd);
        }
        false
    });
}

#[unsafe(no_mangle)]
pub extern "C" fn krustdb_descriptor_poll_v1(owner: usize) -> bool {
    let snapshot: Vec<_> = ENTRIES
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, e)| e.owner == owner)
        .map(|(&fd, &entry)| (fd, entry))
        .collect();
    if snapshot.is_empty() {
        return false;
    }
    let mut descriptors: Vec<_> = snapshot
        .iter()
        .map(|(fd, _)| libc::pollfd {
            fd: *fd,
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();
    if unsafe {
        libc::poll(
            descriptors.as_mut_ptr(),
            descriptors.len() as libc::nfds_t,
            0,
        )
    } > 0
    {
        let previous = OWNER.replace(owner);
        for (p, (fd, entry)) in descriptors.iter().zip(snapshot) {
            if p.revents == 0 {
                continue;
            }
            if ENTRIES
                .lock()
                .unwrap()
                .get(&fd)
                .is_some_and(|e| e.generation == entry.generation)
            {
                unsafe {
                    r0((entry.callback)(fd));
                }
            }
        }
        OWNER.set(previous);
    }
    true
}
