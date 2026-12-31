//! POSIX VFS callback layout, as used by C extensions. The runtime which
//! allocated a directory listing also decodes and releases its K value.
use super::{Fd, FileKind, FileSystem, Metadata, OpenMode};
use crate::extension::NativeFunction;
use std::{
    collections::HashSet,
    ffi::{CStr, CString, OsString, c_char, c_void},
    io,
    os::unix::ffi::{OsStrExt, OsStringExt},
    path::Path,
    sync::Arc,
};

type Stat = unsafe extern "C" fn(*const c_char, *mut libc::stat) -> i32;
#[repr(C)]
pub struct Callbacks {
    pub prefix: Option<unsafe extern "C" fn() -> *const c_char>,
    pub open: Option<unsafe extern "C" fn(*const c_char, i32, i32) -> i32>,
    pub stat: Option<Stat>,
    pub fstat: Option<unsafe extern "C" fn(*mut Self, *mut libc::stat) -> i32>,
    pub lstat: Option<Stat>,
    pub read: Option<unsafe extern "C" fn(*mut Self, *mut u8, usize) -> isize>,
    pub write: Option<unsafe extern "C" fn(*mut Self, *const u8, usize) -> isize>,
    pub seek: Option<unsafe extern "C" fn(*mut Self, i64, i32) -> i64>,
    pub pread: Option<unsafe extern "C" fn(*mut Self, *mut u8, usize, i64) -> isize>,
    pub close: Option<unsafe extern "C" fn(*mut Self) -> i32>,
    pub list: Option<unsafe extern "C" fn(*const c_char) -> *mut c_void>,
    pub block_size: Option<unsafe extern "C" fn(i32) -> i64>,
}
pub type Descriptor = extern "C" fn(i32) -> *mut Callbacks;
pub type EmitName = unsafe extern "C" fn(*mut c_void, *const c_char);
pub type ListNames =
    unsafe extern "C" fn(*mut Callbacks, *const c_char, EmitName, *mut c_void) -> i32;
pub type Visitor =
    unsafe extern "C" fn(*mut c_void, *const c_char, *mut Callbacks, Descriptor, ListNames);
pub type Enumerate = unsafe extern "C" fn(usize, u64, Visitor, *mut c_void) -> u64;

struct Backend {
    table: std::ptr::NonNull<Callbacks>,
    descriptor: Descriptor,
    list_names: ListNames,
    open: HashSet<i32>,
    // Keep callbacks loaded until the last open object and mount are gone.
    library: Option<Arc<NativeFunction>>,
}

/*
 * A registered table is immutable and the plugin contract permits calls
 * from the engine's owning thread. Mounts serializes each backend's methods.
 */
unsafe impl Send for Backend {}

struct Install<'a> {
    db: &'a mut crate::Database,
    library: Option<Arc<NativeFunction>>,
}

/// # Safety
/// The runtime and installed callbacks must remain live while the database
/// can use them. A plugin installation supplies its library ownership here.
pub unsafe fn install(
    db: &mut crate::Database,
    library: Option<Arc<NativeFunction>>,
    enumerate: Enumerate,
    owner: usize,
    seen: u64,
) -> u64 {
    unsafe extern "C" fn visit(
        ctx: *mut c_void,
        name: *const c_char,
        table: *mut Callbacks,
        descriptor: Descriptor,
        list_names: ListNames,
    ) {
        let ctx = unsafe { &mut *ctx.cast::<Install>() };
        let Ok(prefix) = unsafe { CStr::from_ptr(name) }.to_str() else {
            return;
        };
        let Some(table) = std::ptr::NonNull::new(table) else {
            return;
        };
        let backend = Backend {
            table,
            descriptor,
            list_names,
            open: HashSet::new(),
            library: ctx.library.clone(),
        };
        // Mounts use first registration order, including existing Rust mounts.
        let _ = ctx.db.mount(prefix, Box::new(backend));
    }
    let mut ctx = Install { db, library };
    unsafe { enumerate(owner, seen, visit, (&raw mut ctx).cast()) }
}

fn name(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes()).map_err(io::Error::other)
}
fn status(rc: i32) -> io::Result<()> {
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
fn count(n: isize, limit: usize) -> io::Result<usize> {
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    if n as usize > limit {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(n as usize)
}
fn metadata(stat: libc::stat) -> io::Result<Metadata> {
    let kind = match stat.st_mode & libc::S_IFMT {
        libc::S_IFDIR => FileKind::Directory,
        libc::S_IFREG => FileKind::File,
        _ => return Err(io::ErrorKind::Unsupported.into()),
    };
    Ok(Metadata {
        kind,
        len: stat.st_size.try_into().map_err(io::Error::other)?,
    })
}
impl Backend {
    fn close_raw(&self, fd: i32) -> io::Result<()> {
        let _owner = self.library.as_ref().map(|f| f.enter_owner());
        let object = (self.descriptor)(fd);
        status(unsafe {
            if object.is_null() {
                libc::close(fd)
            } else {
                ((*object).close.ok_or(io::ErrorKind::Unsupported)?)(object)
            }
        })
    }
}
impl Drop for Backend {
    fn drop(&mut self) {
        for fd in std::mem::take(&mut self.open) {
            let _ = self.close_raw(fd);
        }
    }
}
impl FileSystem for Backend {
    fn open(&mut self, path: &Path, mode: OpenMode) -> io::Result<Fd> {
        let _owner = self.library.as_ref().map(|f| f.enter_owner());
        let flags = match mode {
            OpenMode::Read => libc::O_RDONLY,
            OpenMode::ReadWrite => libc::O_RDWR | libc::O_CREAT | libc::O_APPEND,
            OpenMode::CreateNew => libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
        };
        let fd = unsafe {
            (self.table.as_ref().open.ok_or(io::ErrorKind::Unsupported)?)(
                name(path)?.as_ptr(),
                flags,
                0o666,
            )
        };
        status(fd)?;
        if !self.open.insert(fd) {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        Ok(Fd(fd as u64))
    }
    fn read_at(&mut self, fd: Fd, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let _owner = self.library.as_ref().map(|f| f.enter_owner());
        let fd = fd.0 as i32;
        let object = (self.descriptor)(fd);
        let offset = i64::try_from(offset).map_err(io::Error::other)?;
        let n = unsafe {
            if object.is_null() {
                libc::pread(fd, buf.as_mut_ptr().cast(), buf.len(), offset)
            } else {
                ((*object).pread.ok_or(io::ErrorKind::Unsupported)?)(
                    object,
                    buf.as_mut_ptr(),
                    buf.len(),
                    offset,
                )
            }
        };
        count(n, buf.len())
    }
    fn write(&mut self, fd: Fd, buf: &[u8]) -> io::Result<usize> {
        let _owner = self.library.as_ref().map(|f| f.enter_owner());
        let fd = fd.0 as i32;
        let object = (self.descriptor)(fd);
        let n = unsafe {
            if object.is_null() {
                libc::write(fd, buf.as_ptr().cast(), buf.len())
            } else {
                ((*object).write.ok_or(io::ErrorKind::Unsupported)?)(
                    object,
                    buf.as_ptr(),
                    buf.len(),
                )
            }
        };
        count(n, buf.len())
    }
    fn close(&mut self, fd: Fd) -> io::Result<()> {
        let fd = fd.0 as i32;
        if !self.open.remove(&fd) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        self.close_raw(fd)
    }
    fn stat(&mut self, path: &Path) -> io::Result<Metadata> {
        let _owner = self.library.as_ref().map(|f| f.enter_owner());
        let mut st = std::mem::MaybeUninit::uninit();
        status(unsafe {
            (self.table.as_ref().stat.ok_or(io::ErrorKind::Unsupported)?)(
                name(path)?.as_ptr(),
                st.as_mut_ptr(),
            )
        })?;
        metadata(unsafe { st.assume_init() })
    }
    fn file_len(&mut self, fd: Fd) -> io::Result<u64> {
        let _owner = self.library.as_ref().map(|f| f.enter_owner());
        let fd = fd.0 as i32;
        let object = (self.descriptor)(fd);
        let mut st = std::mem::MaybeUninit::uninit();
        status(unsafe {
            if object.is_null() {
                libc::fstat(fd, st.as_mut_ptr())
            } else {
                ((*object).fstat.ok_or(io::ErrorKind::Unsupported)?)(object, st.as_mut_ptr())
            }
        })?;
        Ok(metadata(unsafe { st.assume_init() })?.len)
    }
    fn list_os(&mut self, path: &Path) -> io::Result<Vec<OsString>> {
        let _owner = self.library.as_ref().map(|f| f.enter_owner());
        unsafe extern "C" fn emit(ctx: *mut c_void, s: *const c_char) {
            unsafe {
                (&mut *ctx.cast::<Vec<OsString>>())
                    .push(OsString::from_vec(CStr::from_ptr(s).to_bytes().to_vec()))
            };
        }
        let mut result = Vec::new();
        let rc = unsafe {
            (self.list_names)(
                self.table.as_ptr(),
                name(path)?.as_ptr(),
                emit,
                (&raw mut result).cast(),
            )
        };
        if rc == -2 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        status(rc)?;
        result.sort();
        Ok(result)
    }
    fn list(&mut self, path: &Path) -> io::Result<Vec<String>> {
        self.list_os(path)?
            .into_iter()
            .map(|n| {
                n.into_string()
                    .map_err(|_| io::ErrorKind::InvalidData.into())
            })
            .collect()
    }
    // The native table has no atomic publication, fsync, locking, or directory mutation callbacks.
    fn try_lock(&mut self, _fd: Fd) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
    fn lock(&mut self, _fd: Fd) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
    fn truncate(&mut self, _fd: Fd, _len: u64) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
    fn sync_file(&mut self, _fd: Fd) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
    fn rename(&mut self, _from: &Path, _to: &Path) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
    fn remove(&mut self, _path: &Path) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
    fn create_dir(&mut self, _path: &Path) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
    fn remove_dir(&mut self, _path: &Path) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
    fn sync_dir(&mut self, _path: &Path) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
}
