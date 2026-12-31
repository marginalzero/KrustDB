//! Native entry points are registered by the embedding application at startup.
//! The value owns both libraries. Only q data crosses the runtime boundary.
use crate::{QError, Value, codec};
use libloading::Library;
use std::{ffi::c_void, path::Path, sync::Arc};
type Native = unsafe extern "C" fn();
type Receive = unsafe extern "C" fn(*mut c_void, *const u8, usize);
type Bridge = unsafe extern "C" fn(Native, usize, *const u8, usize, Receive, *mut c_void);

#[derive(Debug)]
struct DescriptorHooks {
    owner: unsafe extern "C" fn(usize) -> usize,
    poll: unsafe extern "C" fn(usize) -> bool,
    clear: unsafe extern "C" fn(usize),
}

pub(crate) struct OwnerGuard<'a>(Option<(&'a DescriptorHooks, usize)>);
impl Drop for OwnerGuard<'_> {
    fn drop(&mut self) {
        if let Some((hooks, previous))=self.0 { unsafe { (hooks.owner)(previous); } }
    }
}

#[derive(Debug)]
pub struct NativeFunction {
    owner_token: Box<u8>,
    #[cfg(unix)]
    vfs: Option<crate::fs::c_vfs::Enumerate>,
    descriptors: Option<DescriptorHooks>,
    _libraries: Option<(Library, Library)>,
    bridge: Bridge,
    entry: Native,
    pub arity: usize,
    pub name: String,
}
impl PartialEq for NativeFunction {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}
impl NativeFunction {
    /// # Safety
    /// The runtime must export the KrustDB v1 bridge, and the named plugin
    /// symbol must accept exactly arity K arguments and return an owned K.
    pub unsafe fn load(
        runtime: &Path,
        plugin: &Path,
        name: &str,
        arity: usize,
    ) -> Result<Arc<Self>, QError> {
        if arity > 8 {
            return Err(QError::from_text("rank"));
        }
        let err = |e: libloading::Error| QError::from_text(&format!("extension: {e}"));
        unsafe {
            #[cfg(unix)]
            let rt: Library = libloading::os::unix::Library::open(
                Some(runtime),
                libloading::os::unix::RTLD_NOW | libloading::os::unix::RTLD_GLOBAL,
            )
            .map_err(err)?
            .into();
            #[cfg(not(unix))]
            let rt = Library::new(runtime).map_err(err)?;
            let bridge = *rt.get::<Bridge>(b"krustdb_call_native_v1").map_err(err)?;
            let descriptors = (|| Some(DescriptorHooks {
                owner: *rt.get(b"krustdb_descriptor_owner_v1").ok()?,
                poll: *rt.get(b"krustdb_descriptor_poll_v1").ok()?,
                clear: *rt.get(b"krustdb_descriptor_clear_v1").ok()?,
            }))();
            let owner_token = Box::new(0);
            let owner = std::ptr::from_ref(owner_token.as_ref()).addr();
            let previous = descriptors.as_ref().map(|h| (h.owner)(owner));
            // Constructors can register callbacks while the library is loaded.
            let loaded = Library::new(plugin).and_then(|lib| {
                let entry = *lib.get::<Native>(name.as_bytes())?;
                Ok((lib, entry))
            });
            if let (Some(h), Some(old)) = (&descriptors, previous) {
                (h.owner)(old);
                if loaded.is_err() { (h.clear)(owner); }
            }
            let (lib, entry) = loaded.map_err(err)?;
            Ok(Arc::new(Self {
                owner_token,
                #[cfg(unix)]
                vfs: rt.get(b"krustdb_vfs_enumerate_v1").ok().map(|v| *v),
                descriptors,
                _libraries: Some((lib, rt)),
                bridge,
                entry,
                arity,
                name: name.to_owned(),
            }))
        }
    }
    /// Construct a function embedded in the running process.
    ///
    /// # Safety
    /// The caller must keep both code pointers loaded until all copies of the
    /// resulting value are released. The entry must have the declared K ABI.
    pub unsafe fn from_entry(entry: Native, bridge: Bridge, arity: usize) -> Result<Arc<Self>, QError> {
        if arity > 8 { return Err(QError::from_text("rank")); }
        Ok(Arc::new(Self { owner_token: Box::new(0), #[cfg(unix)] vfs:None, descriptors: None, _libraries: None, entry, bridge, arity, name: "dl".into() }))
    }
    fn owner_id(&self) -> usize { std::ptr::from_ref(self.owner_token.as_ref()).addr() }

    pub(crate) fn enter_owner(&self) -> OwnerGuard<'_> {
        OwnerGuard(self.descriptors.as_ref().map(|h| (h, unsafe { (h.owner)(self.owner_id()) })))
    }

    #[cfg(unix)]
    pub(crate) fn mount_filesystems(self: &Arc<Self>, db: &mut crate::Database) {
        if let Some(enumerate) = self.vfs {
            let owner = self.owner_id();
            let seen = db.vfs_versions.get(&owner).copied().unwrap_or(0);
            let version = unsafe { crate::fs::c_vfs::install(db, Some(self.clone()), enumerate, owner, seen) };
            if version != seen { db.vfs_versions.insert(owner, version); }
        }
    }

    pub(crate) fn poll_descriptors(&self) -> bool {
        self.descriptors.as_ref().is_some_and(|hooks| unsafe { (hooks.poll)(self.owner_id()) })
    }

    pub(crate) fn call(&self, args: Vec<Value>) -> Result<Value, QError> {
        if args.len() != self.arity {
            return Err(QError::from_text("rank"));
        }
        let mut bytes = Vec::new();
        codec::encode(&Value::List(args.into()), &mut bytes).map_err(QError::from_text)?;
        let mut answer = Vec::<u8>::new();
        unsafe extern "C" fn receive(out: *mut c_void, data: *const u8, n: usize) {
            unsafe {
                (&mut *out.cast::<Vec<u8>>())
                    .extend_from_slice(std::slice::from_raw_parts(data, n));
            }
        }
        unsafe {
            let _guard = self.enter_owner();
            (self.bridge)(
                self.entry,
                self.arity,
                bytes.as_ptr(),
                bytes.len(),
                receive,
                (&raw mut answer).cast(),
            );
        }
        codec::decode_message(&answer, true)
            .map_err(|_| QError::from_text("extension"))?
            .map_err(|s| QError::from_text(&s))
    }
}

impl Drop for NativeFunction {
    fn drop(&mut self) {
        if let Some(hooks)=&self.descriptors {
            unsafe { (hooks.clear)(self.owner_id()); }
        }
    }
}
