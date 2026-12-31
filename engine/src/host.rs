//! Host services: everything the engine needs from the operating system.
//!
//! The CLI selects a `SystemHost` at startup. Tests use `TestHost`, which has
//! a simulated disk, a manual clock, captured output and a recorded exit.
use crate::{Origin, fs::{FileSystem, FileKind, Mounts, RealFs, SimFs}};
use std::{
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stream {
    Stdout,
    Stderr,
}

/// Which request origins may read and write files.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FilePolicy {
    /// Local evaluation only. IPC requests receive `'access`.
    #[default]
    LocalOnly,
    /// Local evaluation and IPC requests.
    AllOrigins,
}

impl FilePolicy {
    pub fn allows(self, origin: Origin) -> bool {
        match self {
            Self::LocalOnly => origin == Origin::Local,
            Self::AllOrigins => true,
        }
    }
}

pub trait Host: Send {
    fn files(&mut self) -> &mut dyn FileSystem;
    fn file_policy(&self) -> FilePolicy;
    /// Nanoseconds since 1970-01-01T00:00:00 UTC.
    fn wall_clock(&mut self) -> i64;
    /// Signed seconds to add for a UTC-to-local or local-to-UTC conversion.
    /// Embedded hosts use UTC unless they supply their own timezone.
    fn timezone_shift(&self, _unix_seconds: i64, _to_local: bool) -> Option<i64> { Some(0) }
    /// Time since a fixed, arbitrary point. It never moves backwards.
    fn monotonic(&mut self) -> Duration;
    fn write(&mut self, stream: Stream, bytes: &[u8]) -> io::Result<()>;
    /// Handle a suspended IPC request on the evaluator thread. An embedded
    /// host resumes dispatch by returning from this callback.
    fn pause_client_error(&mut self, _trace: &[u8]) {}

    /// End the process with `code`. A test host records the code and returns.
    fn exit(&mut self, code: i32);
    /// The operating-system user that owns local requests.
    fn user(&self) -> String;
    /// Console rows and columns from the environment, when it gives them.
    fn console_size(&self) -> Option<(i32, i32)>;

    /// q addresses use the network-order bits of the first IPv4 answer.
    fn resolve_ipv4(&self, name: &str) -> Option<std::net::Ipv4Addr> {
        use std::net::{IpAddr, ToSocketAddrs};
        if let Ok(ip) = name.parse() { return Some(ip); }
        (name, 0).to_socket_addrs().ok()?.find_map(|s| match s.ip() {
            IpAddr::V4(ip) => Some(ip),
            IpAddr::V6(_) => None,
        })
    }

    fn reverse_ipv4(&self, address: std::net::Ipv4Addr) -> Option<String> {
        dns_lookup::lookup_addr(&address.into()).ok()
    }

    /// OS name of this host for IPC diagnostics.
    fn hostname(&self) -> String {
        #[cfg(unix)]
        {
            let mut bytes = [0u8; 256];
            if unsafe { libc::gethostname(bytes.as_mut_ptr().cast(), bytes.len()) } == 0 {
                let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
                return String::from_utf8_lossy(&bytes[..end]).into_owned();
            }
        }
        std::env::var("COMPUTERNAME").unwrap_or_else(|_| "localhost".to_owned())
    }
    /// Route paths starting with `prefix` to a virtual filesystem.
    fn mount(&mut self, prefix: &str, backend: Box<dyn FileSystem>) -> io::Result<()> {
        let _ = (prefix, backend);
        Err(io::ErrorKind::Unsupported.into())
    }

    /// Stop routing `prefix`; files open on it stay usable until closed.
    fn unmount(&mut self, prefix: &str) -> io::Result<()> {
        let _ = prefix;
        Err(io::ErrorKind::Unsupported.into())
    }

    /// Run a command through the shell and return its standard output.
    fn shell(&mut self, command: &str) -> io::Result<Vec<u8>> {
        let _ = command;
        Err(io::ErrorKind::Unsupported.into())
    }

    fn getenv(&self, _name: &std::ffi::OsStr) -> Option<std::ffi::OsString> { None }

    fn shell_with_environment(&mut self, command: &str,
        _env: &std::collections::BTreeMap<std::ffi::OsString, std::ffi::OsString>) -> io::Result<Vec<u8>> {
        self.shell(command)
    }

    /// The directory relative file names resolve against.
    fn current_dir(&mut self) -> io::Result<PathBuf> {
        Err(io::ErrorKind::Unsupported.into())
    }

    fn set_current_dir(&mut self, path: &Path) -> io::Result<()> {
        let _ = path;
        Err(io::ErrorKind::Unsupported.into())
    }

    /// Isolate working-directory changes (for example during log replay) until
    /// [`commit_current_dir`](Self::commit_current_dir) or
    /// [`rollback_current_dir`](Self::rollback_current_dir). Returns `true`
    /// when isolation is handled without mutating process-wide state.
    fn isolate_current_dir(&mut self) -> bool {
        false
    }

    /// Commit any working-directory change recorded while isolated.
    fn commit_current_dir(&mut self) -> io::Result<()> {
        Ok(())
    }

    /// Discard any working-directory change recorded while isolated.
    fn rollback_current_dir(&mut self) {}
}

/// The real operating system.
pub struct SystemHost {
    files: Mounts<RealFs>,
    policy: FilePolicy,
    start: Instant,
    /// When `Some`, working-directory changes are held in `files` rather than
    /// mutating the process's working directory until committed.
    isolated_cwd: Option<Option<PathBuf>>,
}

impl SystemHost {
    pub fn new(policy: FilePolicy) -> Self {
        Self { files: Mounts::new(RealFs::new()), policy, start: Instant::now(), isolated_cwd: None }
    }
}

impl Default for SystemHost {
    fn default() -> Self {
        Self::new(FilePolicy::default())
    }
}

fn env_number(name: &str) -> Option<i32> {
    std::env::var(name).ok()?.trim().parse().ok()
}

#[derive(Debug)]
pub(crate) struct CommandFailure {
    status: std::process::ExitStatus,
    stderr: Vec<u8>,
}

impl std::fmt::Display for CommandFailure {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let detail = String::from_utf8_lossy(&self.stderr);
        if detail.trim().is_empty() { write!(out, "command failed: {}", self.status) } else { out.write_str(detail.trim()) }
    }
}

impl std::error::Error for CommandFailure {}

impl Host for SystemHost {
    fn files(&mut self) -> &mut dyn FileSystem {
        &mut self.files
    }

    fn file_policy(&self) -> FilePolicy {
        self.policy
    }

    fn wall_clock(&mut self) -> i64 {
        match SystemTime::now().duration_since(UNIX_EPOCH) {
            Ok(after) => i64::try_from(after.as_nanos()).unwrap_or(i64::MAX),
            Err(before) => -i64::try_from(before.duration().as_nanos()).unwrap_or(i64::MAX),
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn timezone_shift(&self, unix_seconds: i64, to_local: bool) -> Option<i64> {
        let stamp = unix_seconds as libc::time_t;
        if stamp as i128 != i128::from(unix_seconds) { return None; }
        let mut tm = std::mem::MaybeUninit::<libc::tm>::uninit();
        // Both reentrant libc functions initialize the supplied tm on success.
        unsafe {
            if to_local {
                if libc::localtime_r(&stamp, tm.as_mut_ptr()).is_null() { return None; }
                return Some(tm.assume_init().tm_gmtoff as _);
            }
            if libc::gmtime_r(&stamp, tm.as_mut_ptr()).is_null() { return None; }
            let mut local = tm.assume_init();
            local.tm_isdst = -1;
            let utc = libc::mktime(&mut local);
            // -1 is also the representable instant just before the Unix epoch.
            if utc == -1 && unix_seconds.abs_diff(-1) > 86400 { return None; }
            (utc as i64).checked_sub(unix_seconds)
        }
    }

    fn monotonic(&mut self) -> Duration {
        self.start.elapsed()
    }

    fn pause_client_error(&mut self, trace: &[u8]) {
        loop {
            let _ = self.write(Stream::Stderr, b"debug> ");
            let mut line = String::new();
            if !matches!(std::io::stdin().read_line(&mut line), Ok(n) if n != 0) { break; }
            match line.trim() {
                "\\" | "continue" => break,
                "where" => { let _ = self.write(Stream::Stderr, trace); }
                _ => { let _ = self.write(Stream::Stderr, b"where shows the stack; continue resumes requests\n"); }
            }
        }
    }

    fn write(&mut self, stream: Stream, bytes: &[u8]) -> io::Result<()> {
        match stream {
            Stream::Stdout => {
                let mut out = io::stdout().lock();
                out.write_all(bytes)?;
                out.flush()
            }
            Stream::Stderr => io::stderr().lock().write_all(bytes),
        }
    }

    fn exit(&mut self, code: i32) {
        let _ = io::stdout().flush();
        let _ = io::stderr().flush();
        std::process::exit(code);
    }

    fn user(&self) -> String {
        std::env::var("USER").or_else(|_| std::env::var("LOGNAME")).unwrap_or_default()
    }

    fn console_size(&self) -> Option<(i32, i32)> {
        Some((env_number("LINES")?, env_number("COLUMNS")?))
    }

    fn mount(&mut self, prefix: &str, backend: Box<dyn FileSystem>) -> io::Result<()> {
        self.files.mount(prefix, backend)
    }

    fn unmount(&mut self, prefix: &str) -> io::Result<()> {
        self.files.unmount(prefix)
    }

    /// Run a native shell command, retaining standard error on failure.
    fn shell(&mut self, command: &str) -> io::Result<Vec<u8>> {
        self.shell_with_environment(command, &Default::default())
    }

    fn getenv(&self, name: &std::ffi::OsStr) -> Option<std::ffi::OsString> { std::env::var_os(name) }

    fn shell_with_environment(&mut self, command: &str,
        env: &std::collections::BTreeMap<std::ffi::OsString, std::ffi::OsString>) -> io::Result<Vec<u8>> {
        #[cfg(windows)]
        let mut cmd = {
            use std::os::windows::process::CommandExt;
            let shell = std::env::var_os("SystemRoot").ok_or(io::ErrorKind::NotFound)?;
            let mut cmd = std::process::Command::new(Path::new(&shell).join("System32").join("cmd.exe"));
            /*
             * /D disables registry AutoRun. /S /C strips this one outer pair
             * of quotes, leaving the user's shell grammar untouched.
             */
            cmd.args(["/D", "/S", "/C"]).raw_arg(format!("\"{command}\""));
            cmd
        };
        #[cfg(not(windows))]
        let mut cmd = {
            let mut cmd = std::process::Command::new("sh");
            cmd.arg("-c").arg(command);
            cmd
        };
        cmd.envs(env).stdin(std::process::Stdio::null());
        if let Some(Some(dir)) = &self.isolated_cwd {
            cmd.current_dir(dir);
        }
        let output = cmd.output()?;
        if !output.status.success() {
            return Err(io::Error::other(CommandFailure { status: output.status, stderr: output.stderr }));
        }
        Ok(output.stdout)
    }

    fn current_dir(&mut self) -> io::Result<PathBuf> {
        if let Some(Some(dir)) = &self.isolated_cwd {
            return Ok(dir.clone());
        }
        std::env::current_dir()
    }

    /// The process's working directory: the one q's `\cd` changes.
    fn set_current_dir(&mut self, path: &Path) -> io::Result<()> {
        if let Some(staged) = &mut self.isolated_cwd {
            let base = match staged {
                Some(dir) => dir.clone(),
                None => std::env::current_dir()?,
            };
            let candidate = if path.is_absolute() { path.to_path_buf() } else { base.join(path) };
            let meta = std::fs::metadata(&candidate)?;
            if !meta.is_dir() {
                return Err(io::ErrorKind::NotADirectory.into());
            }
            let resolved = std::fs::canonicalize(&candidate)?;
            *staged = Some(resolved.clone());
            self.files.set_cwd(resolved);
            return Ok(());
        }
        std::env::set_current_dir(path)
    }

    fn isolate_current_dir(&mut self) -> bool {
        self.isolated_cwd = Some(None);
        true
    }

    fn commit_current_dir(&mut self) -> io::Result<()> {
        self.files.clear_cwd();
        if let Some(Some(dir)) = self.isolated_cwd.take() {
            std::env::set_current_dir(&dir)?;
        }
        Ok(())
    }

    fn rollback_current_dir(&mut self) {
        self.isolated_cwd = None;
        self.files.clear_cwd();
    }
}

struct TestState {
    wall: i64,
    monotonic: Duration,
    /// Added to the monotonic clock after each reading.
    tick: Duration,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    exit: Option<i32>,
    user: String,
    console: Option<(i32, i32)>,
    /// Shell commands run, in order.
    commands: Vec<String>,
}

/// A deterministic host. Clones share state, so a test keeps one clone to
/// drive the clock and inspect output after giving another to a `Database`.
#[derive(Clone)]
pub struct TestHost {
    pub fs: SimFs,
    /// The simulated disk behind a mount table.
    files: Mounts<SimFs>,
    policy: FilePolicy,
    state: Arc<Mutex<TestState>>,
    saved_cwd: Option<Option<PathBuf>>,
}

/// 2026-01-01T00:00:00Z.
const TEST_EPOCH: i64 = 1_767_225_600_000_000_000;

impl Default for TestHost {
    fn default() -> Self {
        Self::new(FilePolicy::default())
    }
}

impl TestHost {
    pub fn new(policy: FilePolicy) -> Self {
        let state = TestState {
            wall: TEST_EPOCH,
            monotonic: Duration::ZERO,
            tick: Duration::ZERO,
            stdout: Vec::new(),
            stderr: Vec::new(),
            exit: None,
            user: "tester".into(),
            console: None,
            commands: Vec::new(),
        };
        let fs = SimFs::new();
        Self { files: Mounts::new(fs.clone()), fs, policy, state: Arc::new(Mutex::new(state)), saved_cwd: None }
    }

    fn state(&self) -> MutexGuard<'_, TestState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn set_wall_clock(&self, nanos_since_unix_epoch: i64) {
        self.state().wall = nanos_since_unix_epoch;
    }

    /// Advance both clocks.
    pub fn advance(&self, by: Duration) {
        let mut state = self.state();
        state.monotonic += by;
        state.wall = state.wall.saturating_add(i64::try_from(by.as_nanos()).unwrap_or(i64::MAX));
    }

    /// Make every monotonic reading advance the clock by `step` afterwards,
    /// as if each timed operation took that long.
    pub fn set_tick(&self, step: Duration) {
        self.state().tick = step;
    }

    pub fn set_console_size(&self, size: Option<(i32, i32)>) {
        self.state().console = size;
    }

    pub fn stdout(&self) -> Vec<u8> {
        self.state().stdout.clone()
    }

    pub fn stderr(&self) -> Vec<u8> {
        self.state().stderr.clone()
    }

    pub fn exit_code(&self) -> Option<i32> {
        self.state().exit
    }

    /// The shell commands run so far.
    pub fn commands(&self) -> Vec<String> {
        self.state().commands.clone()
    }
}

impl Host for TestHost {
    fn files(&mut self) -> &mut dyn FileSystem {
        &mut self.files
    }

    fn file_policy(&self) -> FilePolicy {
        self.policy
    }

    fn wall_clock(&mut self) -> i64 {
        self.state().wall
    }

    fn monotonic(&mut self) -> Duration {
        let mut state = self.state();
        let now = state.monotonic;
        let tick = state.tick;
        state.monotonic += tick;
        now
    }

    fn write(&mut self, stream: Stream, bytes: &[u8]) -> io::Result<()> {
        let mut state = self.state();
        match stream {
            Stream::Stdout => state.stdout.extend_from_slice(bytes),
            Stream::Stderr => state.stderr.extend_from_slice(bytes),
        }
        Ok(())
    }

    fn exit(&mut self, code: i32) {
        self.state().exit.get_or_insert(code);
    }

    fn user(&self) -> String {
        self.state().user.clone()
    }

    fn console_size(&self) -> Option<(i32, i32)> {
        self.state().console
    }

    fn mount(&mut self, prefix: &str, backend: Box<dyn FileSystem>) -> io::Result<()> {
        self.files.mount(prefix, backend)
    }

    fn unmount(&mut self, prefix: &str) -> io::Result<()> {
        self.files.unmount(prefix)
    }

    /// Records the command; a test host runs nothing and prints nothing.
    fn shell(&mut self, command: &str) -> io::Result<Vec<u8>> {
        self.state().commands.push(command.to_owned());
        Ok(Vec::new())
    }

    fn current_dir(&mut self) -> io::Result<PathBuf> {
        Ok(self.files.cwd().map_or_else(|| PathBuf::from("/"), Path::to_owned))
    }

    fn set_current_dir(&mut self, path: &Path) -> io::Result<()> {
        let target = self.current_dir()?.join(path);
        if self.files.stat(&target)?.kind != FileKind::Directory {
            return Err(io::ErrorKind::NotADirectory.into());
        }
        self.files.set_cwd(target);
        Ok(())
    }

    fn isolate_current_dir(&mut self) -> bool {
        self.saved_cwd = Some(self.files.cwd().map(Path::to_owned));
        true
    }

    fn commit_current_dir(&mut self) -> io::Result<()> {
        self.saved_cwd = None;
        Ok(())
    }

    fn rollback_current_dir(&mut self) {
        if let Some(saved) = self.saved_cwd.take() {
            match saved {
                Some(dir) => self.files.set_cwd(dir),
                None => self.files.clear_cwd(),
            }
        }
    }
}
