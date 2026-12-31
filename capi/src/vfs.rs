//! Native VFS registration preserves registration order and descriptor
//! associations. Calls into plugins always happen outside registry locks.
use super::{K, descriptors, items};
struct Owned(K);
impl Drop for Owned {
    fn drop(&mut self) {
        unsafe { super::r0(self.0) }
    }
}

use krustdb_engine::fs::c_vfs::{Callbacks, EmitName, Visitor};
use std::{
    ffi::{CStr, CString, c_char, c_void},
    ptr,
    sync::{
        LazyLock, Mutex,
        atomic::{AtomicPtr, Ordering},
    },
};

#[derive(Default)]
struct Registry {
    version: u64,
    tables: Vec<(usize, CString, usize)>,
}
static TABLES: LazyLock<Mutex<Registry>> = LazyLock::new(Default::default);
static HANDLES: [AtomicPtr<Callbacks>; 4096] = [const { AtomicPtr::new(ptr::null_mut()) }; 4096];

#[unsafe(no_mangle)]
pub unsafe extern "C" fn vfsRegister(table: *mut Callbacks) -> i32 {
    let Some(t) = (unsafe { table.as_ref() }) else {
        return -1;
    };
    let Some(prefix_fn) = t.prefix else {
        return -1;
    };
    let p = unsafe { prefix_fn() };
    if p.is_null() {
        return -1;
    }
    let prefix = unsafe { CStr::from_ptr(p) };
    if prefix.to_bytes().is_empty() || prefix.to_str().is_err() {
        return -1;
    }
    let mut registry = TABLES.lock().unwrap();
    if registry
        .tables
        .iter()
        .any(|(_, n, _)| n.as_c_str() == prefix)
    {
        return -1;
    }
    if registry.tables.len() < 256 {
        registry
            .tables
            .push((descriptors::owner(), prefix.to_owned(), table.addr()));
        registry.version += 1;
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn vfsS(path: *const c_char) -> *mut Callbacks {
    if path.is_null() {
        return ptr::null_mut();
    }
    let path = unsafe { CStr::from_ptr(path) }.to_bytes();
    TABLES
        .lock()
        .unwrap()
        .tables
        .iter()
        .find(|(_, p, _)| path.starts_with(p.as_bytes()))
        .map_or(ptr::null_mut(), |(_, _, t)| *t as *mut Callbacks)
}
#[unsafe(no_mangle)]
pub extern "C" fn vfsd(fd: i32) -> *mut Callbacks {
    if !(1..4096).contains(&fd) {
        return ptr::null_mut();
    }
    HANDLES[fd as usize].load(Ordering::Acquire)
}
#[unsafe(no_mangle)]
pub extern "C" fn vfsAssociate(fd: i32, t: *mut Callbacks) -> i32 {
    if !(1..4096).contains(&fd) {
        return -1;
    }
    HANDLES[fd as usize].store(t, Ordering::Release);
    fd
}
#[unsafe(no_mangle)]
pub extern "C" fn vfsDisassociate(fd: i32) -> i32 {
    vfsAssociate(fd, ptr::null_mut())
}

pub(super) fn clear(owner: usize) {
    let mut registry = TABLES.lock().unwrap();
    let before = registry.tables.len();
    registry.tables.retain(|(o, _, _)| *o != owner);
    if registry.tables.len() != before {
        registry.version += 1;
    }
}
unsafe extern "C" fn list_names(
    t: *mut Callbacks,
    path: *const c_char,
    emit: EmitName,
    ctx: *mut c_void,
) -> i32 {
    let Some(list_fn) = (unsafe { (*t).list }) else {
        return -2;
    };
    let list = Owned(unsafe { list_fn(path) } as K);
    if list.0.is_null() {
        return -1;
    }
    unsafe {
        if (*list.0).t != 11 || (*list.0).n < 0 {
            return -2;
        }
        for &s in std::slice::from_raw_parts(items::<*const c_char>(list.0), (*list.0).n as usize) {
            if s.is_null() {
                return -2;
            }
            emit(ctx, s);
        }
    }
    0
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn krustdb_vfs_enumerate_v1(
    owner: usize,
    seen: u64,
    visit: Visitor,
    ctx: *mut c_void,
) -> u64 {
    let registry = TABLES.lock().unwrap();
    let version = registry.version;
    if version == seen {
        return seen;
    }
    let tables: Vec<_> = registry
        .tables
        .iter()
        .filter(|(o, _, _)| *o == owner)
        .cloned()
        .collect();
    drop(registry);
    for (_, prefix, t) in tables {
        unsafe { visit(ctx, prefix.as_ptr(), t as *mut Callbacks, vfsd, list_names) };
    }
    version
}
