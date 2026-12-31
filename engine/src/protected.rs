//! Host-supplied authorization for locked scripts. The engine never parses a
//! locked file as plaintext. Providers own its representation and keys.
use crate::{Origin, QError, Value};
use std::{fmt, path::Path, sync::Arc};

pub trait ProtectedResources: Send + Sync {
    /// Authorize and decode all public bindings before the engine installs any.
    /// Supply opaque callbacks for protected code and values for public data.
    fn open(&self, path: &Path, image: &[u8], origin: Origin) -> Result<Vec<(String, Value)>, QError>;

    /// Return a complete approved file image. Publication occurs only after success.
    fn seal(&self, path: &Path, source: &[u8], origin: Origin) -> Result<Vec<u8>, QError>;
}

type Callback = dyn Fn(&[Value]) -> Result<Value, QError> + Send + Sync;

pub struct ProtectedFunction {
    pub(crate) rank: usize,
    callback: Box<Callback>,
}

impl ProtectedFunction {
    pub fn new(rank: usize, callback: impl Fn(&[Value]) -> Result<Value, QError> + Send + Sync + 'static) -> Self {
        Self { rank, callback: Box::new(callback) }
    }
    pub fn into_value(self) -> Value { Value::Protected(Arc::new(self)) }
    pub(crate) fn call(&self, args: &[Value]) -> Result<Value, QError> { (self.callback)(args) }
}

impl PartialEq for ProtectedFunction {
    fn eq(&self, other: &Self) -> bool { std::ptr::eq(self, other) }
}
impl fmt::Debug for ProtectedFunction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str("locked") }
}
