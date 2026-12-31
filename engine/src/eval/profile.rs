//! Cooperative sampling of a KrustDB evaluator. A target opts in by opening
//! a local listener in a directory accessible only to its OS user.
use super::{Builtin, Database, QError, Sym, Value};
use crate::{Column, value::Projection};
use std::sync::Arc;

pub(super) fn function() -> Value {
    let project = |verb, first| {
        Value::Projection(Arc::new(Projection {
            function: Value::Function(verb),
            args: vec![Some(first)],
        }))
    };
    let compose = |first, second| Value::Composition(Arc::new(vec![first, second]));
    let names = super::ops::symbols(
        ["name", "file", "line", "col", "text", "pos"]
            .into_iter()
            .map(Sym::new),
    );
    compose(
        Value::Function(Builtin::Flip),
        compose(
            project(Builtin::Dict, names),
            compose(
                Value::Function(Builtin::First),
                project(Builtin::Dict, Value::Long(-37)),
            ),
        ),
    )
}

const MAX_SAMPLE_BYTES: usize = 8 * 1024 * 1024;

impl Database {
    fn profile_data(&self) -> Result<Value, QError> {
        let mut bytes_remaining = MAX_SAMPLE_BYTES - 64;
        let string = |text: &[u8]| Value::Vector(Column::Chars(text.to_vec().into()));
        let mut names = Vec::new();
        let mut files = Vec::new();
        let mut lines = Vec::new();
        let mut columns = Vec::new();
        let mut sources = Vec::new();
        let mut positions = Vec::new();
        let mut active = std::collections::HashMap::new();
        for function in self.frames.iter().filter_map(|f| f.function.as_ref()) {
            active.insert(Arc::as_ptr(function), None::<&str>);
        }
        for (name, value) in &self.globals {
            if let Value::Lambda(f) = value
                && let Some(bound) = active.get_mut(&Arc::as_ptr(f))
                && bound.is_none_or(|old| name.as_str() < old)
            {
                *bound = Some(name.as_str());
            }
        }
        for frame in &self.frames {
            let (source, script, column, origin, name) = if let Some(function) = &frame.function {
                let syntax = &function.syntax;
                let name = active[&Arc::as_ptr(function)].unwrap_or_default();
                (
                    syntax.source.as_str(),
                    syntax.script.as_ref(),
                    syntax.origin,
                    syntax.origin,
                    name,
                )
            } else if let Some((source, script)) = &frame.profile_source {
                (source.as_ref(), script.as_ref(), 0, 0, "")
            } else {
                continue;
            };
            let file = script.map_or(&[][..], |(f, _)| f.as_os_str().as_encoded_bytes());
            /*
             * Each frame adds three long atoms and three char-vector headers.
             * Reserve their wire size and the optional root prefix before copying text.
             */
            let fixed = 3 * 8 + 3 * 6 + 2;
            let bytes = source
                .len()
                .saturating_add(name.len())
                .saturating_add(file.len())
                .saturating_add(fixed);
            bytes_remaining = bytes_remaining
                .checked_sub(bytes)
                .ok_or_else(|| QError::from_text("profile sample exceeds limit"))?;
            names.push(if name.is_empty() || name.starts_with('.') {
                string(name.as_bytes())
            } else {
                string(format!("..{name}").as_bytes())
            });
            files.push(string(file));
            lines.push(script.map_or(-1, |(_, n)| *n as i64));
            columns.push(column as i64);
            sources.push(string(source.as_bytes()));
            positions.push(frame.instruction.saturating_sub(origin) as i64);
        }
        let fields = Value::List(
            vec![
                Value::List(names.into()),
                Value::List(files.into()),
                Value::Vector(Column::Longs(lines.into())),
                Value::Vector(Column::Longs(columns.into())),
                Value::List(sources.into()),
                Value::Vector(Column::Longs(positions.into())),
            ]
            .into(),
        );
        Ok(Value::List(vec![fields].into()))
    }

    pub(super) fn profile_pid(&self, pid: &Value) -> Result<Value, QError> {
        self.check_file_access()?;
        let pid = super::ops::as_long(pid)
            .and_then(|n| u32::try_from(n).ok())
            .filter(|n| *n != 0)
            .ok_or_else(super::type_error)?;
        if pid == std::process::id() {
            return self.profile_data();
        }
        #[cfg(unix)]
        if let Some(endpoint) = &self.profiler {
            return endpoint.sample(pid).map_err(|e| QError::os(&e));
        }
        Err(QError::from_text("profiling is disabled"))
    }

    /// Enable same-user local sampling. Each target and sampler uses the
    /// same private directory. No listener is created until explicitly enabled.
    #[cfg(unix)]
    pub fn enable_profiler(&mut self, root: &std::path::Path) -> std::io::Result<()> {
        self.profiler = Some(Endpoint::bind(root)?);
        Ok(())
    }

    pub(super) fn profiling(&self) -> bool {
        #[cfg(unix)]
        {
            self.profiler.is_some()
        }
        #[cfg(not(unix))]
        {
            false
        }
    }

    pub(super) fn poll_profiler(&mut self) {
        #[cfg(unix)]
        if let Some(ep) = &mut self.profiler
            && let Some(stream) = ep.accept()
        {
            let identity = ep.identity;
            if let Ok(data) = self.profile_data() {
                let _ = Endpoint::reply(stream, identity, &data);
            }
        }
    }
}

#[cfg(unix)]
pub(super) use local::Endpoint;

#[cfg(unix)]
mod local {
    use crate::{Value, codec};
    use std::{
        fs,
        io::{self, Read, Write},
        os::unix::{
            fs::MetadataExt,
            net::{UnixListener, UnixStream},
        },
        path::{Path, PathBuf},
        time::{Duration, Instant},
    };

    use super::MAX_SAMPLE_BYTES;
    pub(in crate::eval) struct Endpoint {
        root: PathBuf,
        path: PathBuf,
        listener: UnixListener,
        next: Instant,
        pub(super) identity: [u8; 16],
    }

    impl Endpoint {
        pub(super) fn bind(root: &Path) -> io::Result<Self> {
            let md = fs::symlink_metadata(root)?;
            if !root.is_absolute()
                || !md.is_dir()
                || md.mode() & 0o077 != 0
                || md.uid() != unsafe { libc::geteuid() }
            {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "profiling requires an absolute, private, owner-only directory",
                ));
            }
            let root = root.canonicalize()?;
            let path = root.join(format!("{}.sock", std::process::id()));
            let binary = fs::metadata(std::env::current_exe()?)?;
            let mut identity = [0; 16];
            identity[..8].copy_from_slice(&binary.dev().to_le_bytes());
            identity[8..].copy_from_slice(&binary.ino().to_le_bytes());
            let listener = UnixListener::bind(&path)?;
            let endpoint = Self {
                root,
                path,
                listener,
                identity,
                next: Instant::now(),
            };
            endpoint.listener.set_nonblocking(true)?;
            Ok(endpoint)
        }

        pub(super) fn accept(&mut self) -> Option<UnixStream> {
            let now = Instant::now();
            if now < self.next {
                return None;
            }
            self.next = now + Duration::from_millis(1);
            self.listener.accept().ok().map(|(stream, _)| stream)
        }

        pub(super) fn reply(
            mut stream: UnixStream,
            identity: [u8; 16],
            data: &Value,
        ) -> io::Result<()> {
            let mut bytes = Vec::new();
            codec::encode(data, &mut bytes).map_err(io::Error::other)?;
            if bytes.len() > MAX_SAMPLE_BYTES {
                return Err(io::Error::other("profile sample exceeds limit"));
            }
            stream.set_write_timeout(Some(Duration::from_millis(50)))?;
            stream.write_all(&identity)?;
            stream.write_all(&(bytes.len() as u32).to_le_bytes())?;
            stream.write_all(&bytes)
        }

        pub(super) fn sample(&self, pid: u32) -> io::Result<Value> {
            let mut stream = UnixStream::connect(self.root.join(format!("{pid}.sock")))?;
            stream.set_read_timeout(Some(Duration::from_secs(2)))?;
            let mut identity = [0; 16];
            stream.read_exact(&mut identity)?;
            if identity != self.identity {
                return Err(io::Error::other("binary mismatch"));
            }
            let mut size = [0; 4];
            stream.read_exact(&mut size)?;
            let size = u32::from_le_bytes(size) as usize;
            if size > MAX_SAMPLE_BYTES {
                return Err(io::Error::other("profile sample exceeds limit"));
            }
            let mut data = vec![0; size];
            stream.read_exact(&mut data)?;
            match codec::decode(&data, true) {
                Ok((v, used)) if used == size => Ok(v),
                _ => Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid profile sample",
                )),
            }
        }
    }

    impl Drop for Endpoint {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eval::Frame;

    #[test]
    fn sample_budget_checks_repeated_frame_sources_before_copying_them() {
        let mut db = Database::new();
        let text: Arc<str> = "x".repeat(MAX_SAMPLE_BYTES / 2).into();
        for _ in 0..2 {
            db.frames.push(Frame {
                profile_source: Some((text.clone(), None)),
                ..Frame::default()
            });
        }
        assert_eq!(
            db.profile_data().unwrap_err().text(),
            "profile sample exceeds limit"
        );
        db.frames.pop();
        assert!(db.profile_data().is_ok());
    }
}
