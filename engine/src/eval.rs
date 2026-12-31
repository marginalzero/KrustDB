//! The engine: database state, sessions, request contexts and evaluation.
//!
//! One `Database` is owned by one thread. The CLI, scripts, the IPC server
//! and the C library all reach the same evaluator through `evaluate` and
//! `apply`. Everything the engine needs from the operating system goes
//! through its `Host`; connections go through its `Hub`.
mod aggregate;
mod disk;
mod enumerate;
mod binary_input;
mod files;
pub(crate) use files::column_component;
mod text_input;
mod log;
mod net;
mod publish;
mod patterns;
mod password;
mod query;
mod selection;
use selection::{Selection, filter_rows};
mod restricted;
mod profile;
mod schedule;
pub(crate) use schedule::WorkerLimit;
mod workers;

pub use log::{LineageUsage, LogDamage, LogInspection, LogReport, LogSync, checkpoint_path};

use crate::{
    Column, Table, TableError, Value, ops,
    error::{ErrorKind, QError},
    fs::{self, FileKind},
    host::{Host, Stream, SystemHost},
    ipc::Hub,
    parse::{self, Control, Expr, LambdaSyntax, Mode, Node, Statement},
    items::Attr,
    sym::Sym,
    value::{Adverb, Builtin, Dict, DisplayOptions, Lambda, Projection},
};
use log::{Log, Undo};
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
};

pub(crate) fn check_deadline(deadline: Option<std::time::Instant>) -> Result<(), QError> {
    if deadline.is_some_and(|at| std::time::Instant::now() >= at) { return Err(QError::from_text("stop")); }
    Ok(())
}

/// Where a request came from. The host's file policy decides what each
/// origin may do; a nested request inherits the origin of its caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    Local,
    Ipc,
}

/// The connection handler a request is running in, if any.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Callback {
    /// Scheduled server callback `.z.ts`.
    Timer,
    /// `.z.po`, after a connection is admitted.
    Open,
    /// `.z.pc`, after a peer closes its connection.
    Close,
    /// A synchronous request: `.z.pg` or the default handler.
    Sync,
    /// An asynchronous request: `.z.ps` or the default handler.
    Async,
}

/// Per-request identity: visible to the program as `.z.w` and `.z.u`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RequestContext {
    pub origin: Origin,
    pub handle: i32,
    pub user: String,
    pub peer: Option<SocketAddr>,
    pub callback: Option<Callback>,
}

impl RequestContext {
    /// The process itself: handle 0.
    pub fn local(user: String) -> Self {
        Self { origin: Origin::Local, handle: 0, user, peer: None, callback: None }
    }

    pub fn remote(handle: i32, user: String, peer: Option<SocketAddr>) -> Self {
        Self { origin: Origin::Ipc, handle, user, peer, callback: None }
    }
}

/// State scoped to one console, script or client connection: the current
/// namespace, the q/k language mode and console display settings.
#[derive(Clone, Debug)]
pub struct Session {
    namespace: String,
    mode: Mode,
    display: DisplayOptions,
}

impl Default for Session {
    fn default() -> Self {
        Self { namespace: ".".into(), mode: Mode::Q, display: DisplayOptions::default() }
    }
}

impl Session {
    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    pub fn display(&self) -> DisplayOptions {
        self.display
    }

    /// The global key for a name written in this session.
    fn qualify(&self, name: &str) -> String {
        if self.namespace == "." || name.starts_with('.') {
            name.to_owned()
        } else {
            format!("{}.{name}", self.namespace)
        }
    }
}

/// A published database generation: the globals loaded from one directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Catalog {
    pub root: PathBuf,
    display_root: PathBuf,
    /// Globals published from the directory, in file-name order: object
    /// files, splayed tables and partitioned tables.
    pub names: Vec<String>,
    /// Increases with every successful `open_database` in this process.
    pub generation: u64,
    partitions: Arc<Vec<disk::Partition>>,
    inventory: Option<Arc<disk::PartitionInventory>>,
    partition_view: Option<BTreeSet<i64>>,
    virtual_parts: Option<Arc<BTreeSet<PathBuf>>>,
    mapped_parts: Option<disk::MappedParts>,
}

/// A named expression evaluated on first read and cached until something it
/// depends on changes.
#[derive(Clone, Debug)]
struct View {
    node: ViewSyntax,
    source: Option<Arc<str>>,
    namespace: String,
    mode: Mode,
    dependencies: BTreeSet<String>,
    cached: Option<Value>,
}

impl View {
    #[inline]
    fn depends_on(&self, name: &str) -> bool {
        match self.dependencies.len() {
            0 => false,
            1 => self.dependencies.first().is_some_and(|s| s == name),
            _ => self.dependencies.contains(name),
        }
    }
}

/*
 * Borrow dependency names and disjoint cache slots for this walk only.
 * Taking the slot once bounds the stack even through cycles and diamonds.
 * An empty cache can still lead to a cached downstream view.
 */
fn invalidate_cascade(views: &mut BTreeMap<String, View>, pending: &[Cow<'_, str>]) {
    let mut dependents: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut targets = Vec::new();
    for (name, view) in views {
        if view.dependencies.is_empty() {
            continue;
        }
        for dependency in &view.dependencies {
            dependents
                .entry(dependency)
                .or_default()
                .push(targets.len());
        }
        targets.push(Some((name.as_str(), &mut view.cached)));
    }
    let mut stack: Vec<_> = pending.iter().map(AsRef::as_ref).collect();
    while let Some(node) = stack.pop() {
        if let Some(children) = dependents.get(node) {
            for &index in children {
                if let Some((name, cache)) = targets[index].take() {
                    *cache = None;
                    stack.push(name);
                }
            }
        }
    }
}

/// Whether a parsed syntax tree contains no heap-valued literals, lambdas, or
/// view definitions, making it safe to reuse across repeated evaluations
/// without altering reference counts (`-16!`) or `-w` workspace limits.
fn node_is_cacheable(node: &Node) -> bool {
    match &node.expr {
        Expr::Lit(v) => {
            v.is_atom() || matches!(v, Value::Function(_) | Value::Iterator(_) | Value::Unit)
        }
        Expr::Name(_) | Expr::BoundName(_) => true,
        Expr::Assign(_, rhs) => node_is_cacheable(rhs),
        Expr::Apply(f, args) => node_is_cacheable(f) && args.iter().all(node_is_cacheable),
        Expr::List(nodes) | Expr::Seq(nodes) | Expr::Compose(nodes) => {
            nodes.iter().all(node_is_cacheable)
        }
        Expr::Derived(_, f) | Expr::Signal(f) | Expr::Return(f) => node_is_cacheable(f),
        Expr::Query(q) => {
            q.limit.as_deref().is_none_or(node_is_cacheable)
                && q.columns.iter().all(|(_, n)| node_is_cacheable(n))
                && q.by.iter().all(|(_, n)| node_is_cacheable(n))
                && node_is_cacheable(&q.source)
                && q.filters.iter().all(node_is_cacheable)
        }
        _ => false,
    }
}

/// Cloning inline syntax cannot change q reference observations. Keep
/// cloning trees with heap-valued literals as before, including on undo.
#[derive(Clone, Debug)]
enum ViewSyntax { Shared(Arc<Node>), Owned(Box<Node>) }

impl ViewSyntax {
    fn new(node: &Node) -> Self {
        fn shareable(node: &Node) -> bool {
            match &node.expr {
                Expr::Lit(v) => v.is_atom() || matches!(v, Value::Function(_) | Value::Iterator(_) | Value::Unit),
                Expr::Name(_) | Expr::BoundName(_) => true,
                Expr::Apply(f, args) => shareable(f) && args.iter().all(shareable),
                Expr::List(nodes) | Expr::Seq(nodes) => nodes.iter().all(shareable),
                Expr::Derived(_, f) => shareable(f),
                _ => false,
            }
        }
        if shareable(node) { Self::Shared(Arc::new(node.clone())) }
        else { Self::Owned(Box::new(node.clone())) }
    }
}

impl std::ops::Deref for ViewSyntax {
    type Target = Node;
    fn deref(&self) -> &Node {
        match self { Self::Shared(n) => n, Self::Owned(n) => n }
    }
}

type Locals = HashMap<String, Value>;

/// Process-wide identity for one instrumented lambda invocation.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct FrameId(u64);

/// A stopped lambda. Returning from the callback resumes the same instruction.
pub struct DebugFrame<'a> {
    frame: &'a mut Frame,
    depth: usize,
    id: FrameId,
    source: &'a str,
    offset: usize,
}

impl DebugFrame<'_> {
    pub fn depth(&self) -> usize { self.depth }
    pub fn id(&self) -> FrameId { self.id }
    pub fn source(&self) -> &str { self.source }
    /// Byte offset of the next statement in the lambda source.
    pub fn offset(&self) -> usize { self.offset }
    pub fn locals(&self) -> &HashMap<String, Value> { &self.frame.vars }

    /// Edit initialized locals. A missing name rejects the entire patch.
    pub fn edit(&mut self, edits: &[(&str, Value)]) -> Result<(), QError> {
        for (name, _) in edits {
            if !self.frame.vars.contains_key(*name) { return Err(QError::name(name)); }
        }
        for (name, value) in edits {
            self.frame.set_var((*name).to_owned(), value.clone());
        }
        Ok(())
    }
}

type DebugCallback = Box<dyn FnMut(&mut DebugFrame<'_>) + Send>;

/// One level of evaluation: the top of a request, or a lambda call.
type ProfileSource = (Arc<str>, Option<(Arc<Path>, usize)>);

#[derive(Default)]
struct Frame {
    profile_source: Option<ProfileSource>,
    debug_id: Option<FrameId>,
    instruction: usize,
    /// The columns of the query being evaluated, which shadow other names.
    columns: Option<Locals>,
    /// Lambda parameters and locals assigned so far.
    vars: HashMap<String, Value>,
    /// Per-local write revision incremented on every local assignment.
    var_revs: HashMap<String, u64>,
    lambda: Option<Arc<LambdaSyntax>>,
    /// The lambda running in this frame, for `.z.s`.
    function: Option<Arc<Lambda>>,
}

impl Frame {
    fn set_var(&mut self, name: String, value: Value) {
        *self.var_revs.entry(name.clone()).or_insert(0) += 1;
        self.vars.insert(name, value);
    }
}

/// Snapshot of the binding a plain-name left argument resolved to when
/// evaluated, together with its write revision so `aj`/`ajf` can detect any
/// intervening write to that binding without inspecting pointer identity.
enum LeftBinding {
    Local { frame_depth: usize, name: String, rev: u64 },
    Global { key: String, rev: u64 },
}

/// Lambda calls nested deeper than this, or using more stack than the
/// thread's budget, signal `'stack`.
const MAX_FRAMES: usize = 10_000;

thread_local! {
    /// Stack bytes evaluation may use on this thread. The default suits a
    /// 2 MB thread stack; a thread started with a larger stack raises it
    /// with [`set_stack_budget`].
    static STACK_BUDGET: std::cell::Cell<usize> = const { std::cell::Cell::new(1024 * 1024) };
}

/// Let evaluation on the calling thread use up to `bytes` of stack. The
/// thread's stack must be comfortably larger: half its size is a safe
/// budget.
pub fn set_stack_budget(bytes: usize) {
    STACK_BUDGET.with(|budget| budget.set(bytes));
}

/// An address on the current stack.
fn stack_address() -> usize {
    let marker = 0u8;
    std::hint::black_box(&marker) as *const u8 as usize
}

/// Stack bytes used since `base`, which an outer call recorded.
fn stack_used(base: usize) -> usize {
    if base == 0 { 0 } else { base.abs_diff(stack_address()) }
}

#[derive(Default)]
struct LaunchArguments {
    raw: Vec<Value>,
    script_args: Vec<Value>,
    script: Option<Sym>,
    quiet: bool,
}

/// A retired name still identifies a revision. The spelling is immutable
/// and needs no spare capacity in either the live map or a rollback snapshot.
type BindingRevisions = HashMap<Box<str>, u64>;

/// Global database state.
pub struct Database {
    launch: LaunchArguments,
    #[cfg(unix)]
    pub(crate) vfs_versions: HashMap<usize, u64>,
    #[cfg(unix)]
    process_vfs: Option<crate::fs::c_vfs::Enumerate>,
    named_enum_used: bool,
    random: ops::order::RandomState,
    /// `\o`: the offset of local time from UTC, as given (hours, or
    /// minutes when 24 or more) and in minutes.
    utc_offset: Option<i32>,
    client_timeout: i32,
    client_error_mode: i32,
    // During startup or replay, defer process-wide allocator settings until commit.
    staged_gc: Option<Option<bool>>,
    listening_port: u16,
    week_start: i32,
    q41_partition_errors: bool,
    q41_partial_upsert: bool,
    initial_precision: i32,
    restricted_eval: bool,
    execution_deadline: Option<std::time::Instant>,
    http_size: [i32; 2],
    timer_ms: i32,
    timer_due: std::time::Duration,
    host: Box<dyn Host>,
    hub: Hub,
    /*
     * Sync calls may nest on the same connection. Each active call owns its
     * own decision about whether to send the automatic reply.
     */
    active_replies: Vec<(i32,bool)>,
    deferred_replies: HashMap<i32, std::collections::VecDeque<crate::ipc::Event>>,
    environment: std::collections::BTreeMap<std::ffi::OsString, std::ffi::OsString>,
    tracing: bool,
    #[cfg(unix)]
    profiler: Option<profile::Endpoint>,
    debugger: Option<DebugCallback>,
    protected: Option<Arc<dyn crate::protected::ProtectedResources>>,
    worker_limit: usize,
    worker_callback: bool,
    workers: usize,
    extensions: HashMap<(PathBuf,String,usize),Value>,
    globals: HashMap<String, Value>,
    views: BTreeMap<String, View>,
    /// Views being computed, innermost last.
    evaluating: Vec<String>,
    /// Counts changes to globals. A view caches its result only when no
    /// change happened while it was being computed.
    changes: u64,
    /// Per-key revision incremented whenever a global or view binding changes,
    /// so `aj`/`ajf` can detect intervening writes without relying on `Arc`
    /// allocation identity.
    binding_revs: BindingRevisions,
    roots: Vec<PathBuf>,
    published: Option<Arc<Catalog>>,
    contexts: Vec<RequestContext>,
    frames: Vec<Frame>,
    /// The session of each open connection, by handle.
    sessions: HashMap<i32, Session>,
    /// How many requests are in progress; 0 between top-level requests.
    depth: usize,
    log: Option<Log>,
    /// Undo records for the top-level request, when it is being logged.
    journal: Option<Vec<Undo>>,
    /// The stack address where the current top-level request began.
    stack_base: usize,
    /// Open file handles from `` hopen `:path ``.
    file_handles: HashMap<i32, files::FileHandle>,
    /// File handles that were closed, so writing to one reports it.
    closed_handles: files::ClosedFiles,
    /// The master key for encrypted files, loaded with `-36!`.
    callback_tls: Option<(i32, Value)>,
    password_file: Option<password::PasswordFile>,
    master_key: Option<crate::encoded::Key>,
    /// The value of a `:x` return on its way out of a lambda.
    returning: Option<Value>,
    /// When each global or view was first bound, so a namespace lists its
    /// names in the order they were defined.
    born: BTreeMap<String, u64>,
    births: u64,
    /// Set while `.z.vs` runs, so its own assignments do not call it again.
    notifying: bool,
    /// Per-table locks currently held by this database, allowing re-entrant
    /// same-table mutations (such as nested column amendments) without blocking
    /// while tracking per-table publication generations.
    active_table_locks: HashMap<publish::TableLockKey, publish::ActiveTableLock>,
    /// Only the last successfully synchronized symbol file, never its contents.
    synced_domain: Option<enumerate::DomainVersion>,
    /// Bounded per-mode cache of parsed short source strings (e.g. repeated IPC queries).
    /// Only trees without heap-valued literals or lambdas are cached so reference
    /// counts (`-16!`) and `-w` workspace accounting remain unaffected.
    q_parse_cache: crate::fast_hash::FastHashMap<Box<str>, Arc<Node>>,
    k_parse_cache: crate::fast_hash::FastHashMap<Box<str>, Arc<Node>>,
}

impl Drop for Database {
    fn drop(&mut self) {
        if let Some(log) = self.log.take() {
            let files = self.host.files();
            let _ = files.close(log.fd);
            let _ = files.close(log.lock_fd);
        }
        let handles: Vec<_> = self.file_handles.drain().map(|(_, h)| h.fd).collect();
        let files = self.host.files();
        for fd in handles {
            let _ = files.close(fd);
        }
    }
}

impl Default for Database {
    fn default() -> Self {
        Self::new()
    }
}

fn mark_table_col_sorted(table: &Table, time_name: &str) -> Option<Table> {
    let idx = table.columns().iter().position(|(name, _)| name == time_name)?;
    let col = &table.columns()[idx].1;
    if col.attr() != Attr::None || !col.has(Attr::Sorted) {
        return None;
    }
    let mut columns = table.columns().to_vec();
    columns[idx].1 = col.with_attr(Attr::Sorted);
    Table::with_any_names(columns).ok().map(|t| t.with_attr(table.attr()))
}

fn table_with_sorted_col(value: &Value, time_name: &str) -> Option<Value> {
    match value {
        Value::Table(table) => mark_table_col_sorted(table, time_name).map(|t| Value::Table(Arc::new(t))),
        Value::Dict(dict) => {
            let (Value::Table(keys), Value::Table(values)) = (dict.keys(), dict.values()) else {
                return None;
            };
            if keys.columns().iter().any(|(name, _)| name == time_name) {
                let updated = mark_table_col_sorted(keys, time_name)?;
                let dict = Dict::new(Value::Table(Arc::new(updated)), Value::Table(Arc::clone(values)))
                    .ok()?
                    .with_attr(dict.attr());
                Some(Value::Dict(Arc::new(dict)))
            } else {
                let updated = mark_table_col_sorted(values, time_name)?;
                let dict = Dict::new(Value::Table(Arc::clone(keys)), Value::Table(Arc::new(updated)))
                    .ok()?
                    .with_attr(dict.attr());
                Some(Value::Dict(Arc::new(dict)))
            }
        }
        _ => None,
    }
}

/// Nanoseconds from 1970-01-01 to 2000-01-01, the q epoch.
const Q_EPOCH_NANOS: i64 = 946_684_800_000_000_000;

/// Connection handlers a program may assign.
const HANDLERS: [&str; 14] = [".z.ts", ".z.pg", ".z.ps", ".z.po", ".z.pc", ".z.vs", ".z.ph", ".z.pp", ".z.ws", ".z.wo", ".z.wc", ".z.pw", ".z.ac", ".z.pm"];

fn table_error(err: TableError) -> QError {
    match err {
        TableError::Length => QError::new(ErrorKind::Length),
        TableError::Schema | TableError::Type => QError::new(ErrorKind::Type),
        TableError::MissingColumn(name) | TableError::DuplicateColumn(name) => QError::name(&Sym::from_name_key(&name).to_str_lossy()),
        TableError::Capacity => QError::with_text(ErrorKind::Limit, "wsfull"),
    }
}

fn valid_name(name: &str) -> bool {
    let body = name.strip_prefix('.').unwrap_or(name);
    body.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
        && body.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.')
}

/// Functions and constants provided by the standard q namespace. Language
/// primitives in .Q.res are resolved by the q parser outside this dictionary.
static Q_MEMBERS: std::sync::LazyLock<Vec<&'static str>> = std::sync::LazyLock::new(|| {
    let reserved: HashSet<_> = ops::q_helpers::RESERVED.split_ascii_whitespace().collect();
    let mut names: Vec<_> = Builtin::ALL.iter().map(|b| b.keyword())
        .filter(|n| n.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
            && n.bytes().all(|b| b.is_ascii_alphanumeric()) && !reserved.contains(n))
        .chain(["csv", "each", "over", "peach", "prior", "rand", "scan"]).collect();
    names.sort_unstable();
    names.dedup();
    names
});

fn q_member(name: &str) -> Option<Value> {
    if Q_MEMBERS.binary_search(&name).is_err() { return None; }
    match name {
        "csv" => Some(Value::Char(b',')),
        _ => parse::keyword_function(name).or_else(|| Builtin::from_name(name).map(Value::Function)),
    }
}

/// q keywords resolve in q mode. `.q.name` resolves in either mode.
fn builtin(mode: Mode, name: &str) -> Option<Builtin> {
    match name.strip_prefix(".q.") {
        Some(keyword) => Q_MEMBERS.binary_search(&keyword).ok().and_then(|_| Builtin::from_name(keyword)),
        None if mode == Mode::Q => Builtin::from_name(name),
        None => None,
    }
}

/// Names a program may not assign. q keywords are ordinary names in k.
pub(crate) fn reserved(mode: Mode, name: &str) -> bool {
    (mode == Mode::Q && Builtin::from_name(name).is_some())
        // Handlers and `.z.zd`, the default file encoding, are assignable.
        || (name.starts_with(".z.") && !HANDLERS.contains(&name) && name != ".z.zd")
        || matches!(name, "select" | "exec" | "delete" | "each" | "over" | "scan" | "prior" | "peach" | "if" | "do" | "while")
}

fn domain() -> QError {
    QError::new(ErrorKind::Domain)
}

fn type_error() -> QError {
    QError::new(ErrorKind::Type)
}

/// Physical source line and bytes of each complete q script statement.
fn script_statements(text: &[u8]) -> Vec<(usize, Vec<u8>)> {
    let mut statements = Vec::new();
    let mut current: Option<(usize, Vec<u8>)> = None;
    let mut block = false;
    for (index, raw) in text.split(|&b| b == b'\n').enumerate() {
        let line = raw.strip_suffix(b"\r").unwrap_or(raw);
        if index == 0 && line.starts_with(b"#!") { continue; }
        if line == b"\\" {
            if !block { break; }
            block = false;
            continue;
        }
        if block { continue; }
        if matches!(line.first(), Some(b' ' | b'\t')) && let Some((_, body)) = &mut current {
            body.push(b'\n');
            body.extend_from_slice(line);
            continue;
        }
        statements.extend(current.take());
        if line == b"/" { block = true; }
        else if !line.is_empty() && !line.starts_with(b"/") {
            current = Some((index + 1, line.to_vec()));
        }
    }
    statements.extend(current);
    statements
}

fn script_tree(value: &Value) -> Result<Value, QError> {
    let joined;
    let bytes: &[u8] = match value {
        Value::Vector(Column::Chars(bytes) | Column::Bytes(bytes)) => bytes,
        Value::List(records) => {
            let mut data = Vec::new();
            for (index, record) in records.iter().enumerate() {
                if index > 0 { data.push(b'\n'); }
                match record {
                    Value::Char(c) => data.push(*c),
                    Value::Vector(Column::Chars(chars)) => data.extend_from_slice(chars),
                    _ => return Err(type_error()),
                }
            }
            joined = data;
            &joined
        }
        _ => return Err(type_error()),
    };
    let (lines, bodies): (Vec<_>, Vec<_>) = script_statements(bytes).into_iter().map(|(line, body)| {
        (line as i64, Value::Vector(Column::Chars(body.into())))
    }).unzip();
    Ok(Value::List(vec![Value::Vector(Column::Longs(lines.into())), Value::List(bodies.into())].into()))
}

/// Names a view reads directly. Column names inside a query are not globals,
/// so only its source counts; globals read in its clauses, or by a lambda it
/// calls, are recorded when the view runs.
fn collect_dependencies(node: &Node, session: &Session, out: &mut BTreeSet<String>) {
    match &node.expr {
        Expr::Lit(_) | Expr::Lambda(_) => {}
        Expr::BoundName(name) => { out.insert(session.qualify(name)); }
        Expr::Name(name) => {
            if (name.starts_with(".q.") || builtin(session.mode, name).is_none()) && !name.starts_with(".z.") {
                out.insert(session.qualify(name));
                out.insert(name.clone());
            }
        }
        Expr::PatternAssign(p,rhs) => { collect_dependencies(p,session,out); collect_dependencies(rhs,session,out); }
        Expr::Assign(_, rhs) | Expr::View(_, rhs, _) | Expr::Signal(rhs) | Expr::Return(rhs) => collect_dependencies(rhs, session, out),
        Expr::Apply(callable, args) => {
            collect_dependencies(callable, session, out);
            for arg in args { collect_dependencies(arg, session, out); }
        }
        Expr::List(items) | Expr::Seq(items) | Expr::Control(_, items) => {
            for item in items { collect_dependencies(item, session, out); }
        }
        Expr::Table { keys, values } => {
            for (_, column) in keys.iter().chain(values) { collect_dependencies(column, session, out); }
        }
        Expr::Query(query) => collect_dependencies(&query.source, session, out),
        Expr::Derived(_, function) => collect_dependencies(function, session, out),
        Expr::Compose(functions) => {
            for function in functions { collect_dependencies(function, session, out); }
        }
        Expr::Amend(_, indices, _, rhs,_) => {
            for index in indices { collect_dependencies(index, session, out); }
            collect_dependencies(rhs, session, out);
        }
    }
}

/// `-22!x`: the length of `-8!x`, without building it for a fixed-width
/// vector.
fn serialized_len(value: &Value) -> Result<i64, QError> {
    if let Value::Vector(column) = value
        && !matches!(column, Column::Symbols(_) | Column::Enums(..))
        && let Some(width) = u8::try_from(column.type_code()).ok().and_then(crate::codec::width)
    {
        let header = if column.len() as u64 > u64::from(u32::MAX) { 18 } else { 14 };
        return Ok(header + column.len() as i64 * width as i64);
    }
    let mut body = Vec::new();
    crate::codec::encode_for(value, &mut body, 6).map_err(QError::from_text)?;
    Ok(8 + body.len() as i64)
}

fn text_of(value: &Value) -> Result<String, QError> {
    match value {
        Value::Char(c) => Ok((*c as char).to_string()),
        Value::Vector(Column::Chars(text)) => {
            String::from_utf8(text.to_vec()).map_err(|_| QError::new(ErrorKind::Parse))
        }
        _ => Err(type_error()),
    }
}

/// Positive standard handles write the raw bytes of simple values. Negative
/// handles write text records with a newline after each one.
fn output_bytes(value: &Value, lines: bool) -> Result<Vec<u8>, QError> {
    if lines { return files::line_bytes(value); }
    match value {
        Value::Char(b) | Value::Byte(b) => Ok(vec![*b]),
        Value::Bool(b) => Ok(vec![u8::from(*b)]),
        Value::Vector(c @ (Column::Chars(_) | Column::Bytes(_) | Column::Bools(_))) =>
            crate::codec::payload(c).ok_or_else(type_error),
        _ => Err(type_error()),
    }
}

impl Database {
    /// A database on the real operating system, with local-only file access.
    pub fn new() -> Self {
        Self::with_host(Box::new(SystemHost::default()))
    }

    pub fn with_host(host: Box<dyn Host>) -> Self {
        Self {
            host,
            hub: Hub::new(),
            launch: LaunchArguments::default(),
            #[cfg(unix)] vfs_versions: HashMap::new(),
            #[cfg(unix)] process_vfs: None,
            named_enum_used: false,
            random: ops::order::RandomState::new(-314_159),
            utc_offset: None,
            client_timeout: 0,
            client_error_mode: 0,
            staged_gc: None,
            listening_port: 0,
            week_start: 2,
            q41_partition_errors: false,
            q41_partial_upsert: false,
            initial_precision: DisplayOptions::default().precision,
            restricted_eval: false,
            execution_deadline: None,
            http_size: [36, 2000],
            timer_ms: 0,
            timer_due: std::time::Duration::ZERO,
            environment: Default::default(),
            active_replies: Vec::new(),
            deferred_replies: HashMap::new(),
            tracing: false,
            #[cfg(unix)]
            profiler: None,
            debugger: None,
            protected: None,
            worker_limit: 0,
            worker_callback: false,
            workers: 0,
            extensions: HashMap::new(),
            globals: HashMap::new(),
            views: BTreeMap::new(),
            evaluating: Vec::new(),
            changes: 0,
            binding_revs: HashMap::new(),
            roots: Vec::new(),
            published: None,
            contexts: Vec::new(),
            frames: Vec::new(),
            sessions: HashMap::new(),
            depth: 0,
            log: None,
            journal: None,
            stack_base: 0,
            file_handles: HashMap::new(),
            closed_handles: files::ClosedFiles::default(),
            callback_tls: None,
            password_file: None,
            master_key: None,
            returning: None,
            born: BTreeMap::new(),
            births: 0,
            notifying: false,
            active_table_locks: HashMap::new(),
            synced_domain: None,
            q_parse_cache: crate::fast_hash::FastHashMap::default(),
            k_parse_cache: crate::fast_hash::FastHashMap::default(),
        }
    }

    /// Call the host at each lambda statement, including normally compiled calls.
    pub fn set_debugger(&mut self, callback: impl FnMut(&mut DebugFrame<'_>) + Send + 'static) {
        self.debugger = Some(Box::new(callback));
    }

    pub fn set_protected_resources(&mut self, provider: Arc<dyn crate::protected::ProtectedResources>) { self.protected = Some(provider); }

    pub fn clear_debugger(&mut self) { self.debugger = None; }

    /// Fails for a retired frame and for an identity from another database.
    pub fn debug_local(&self, id: FrameId, name: &str) -> Result<&Value, QError> {
        let frame = self.frames.iter().find(|frame| frame.debug_id == Some(id))
            .ok_or_else(|| QError::new(ErrorKind::Index))?;
        frame.vars.get(name).ok_or_else(|| QError::name(name))
    }

    pub fn configure_workers(&mut self, n: usize) -> Result<(), QError> {
        if n > 256 { return Err(ops::limit()); }
        self.worker_limit = n;
        self.workers = n;
        Ok(())
    }

    fn parallel_each(&mut self, session: &mut Session, f: &Value, args: Vec<Value>) -> Result<Value,QError> {
        if self.worker_callback || self.workers == 0 || !matches!(args[0], Value::Vector(_) | Value::List(_)) || args[0].count() < 2 {
            return self.derived(session,Adverb::Each,f,args);
        }
        let captured;
        let program = match f {
            Value::Lambda(l) if l.rank() == 1 => {
                if let Some(p) = l.syntax.program.as_ref() { Some(p) }
                else if self.debugger.is_none() && !self.tracing && self.evaluating.is_empty()
                    && l.syntax.parameter_patterns.iter().all(|p| matches!(p.expr, Expr::Name(_))) {
                    /*
                     * Resolve only actual immutable bindings of this lambda's namespace.
                     * Views and dynamic system variables require the owning evaluator.
                     */
                    let capture = |name: &str| {
                        if l.syntax.locals.contains(name) || name.starts_with(".z.") { return None; }
                        let key = if name.starts_with('.') || l.namespace == "." { name.to_owned() }
                            else { format!("{}.{name}", l.namespace) };
                        self.globals.get(&key).cloned()
                    };
                    captured = crate::bytecode::Program::compile_captured(&l.syntax.params, &l.syntax.body, l.syntax.mode, &capture);
                    captured.as_ref()
                } else { None }
            }
            _ => None,
        };
        /*
         * Stateful callbacks cannot share the owning database between threads.
         * Only compiled kernels and pure built-in reducers use secondary threads.
         */
        let kernel = match f {
            Value::Function(b @ (Builtin::Sum | Builtin::Max | Builtin::Min | Builtin::Prd | Builtin::Avg | Builtin::Neg | Builtin::Abs)) => Some(workers::Kernel::Builtin(*b)),
            _ => program.map(workers::Kernel::Compiled),
        };
        let data = &args[0];
        let accepts = |v: &Value| program.map_or_else(|| crate::bytecode::simple(v), |p| p.accepts(std::slice::from_ref(v)));
        let compatible = || match data {
            Value::List(items) | Value::Vector(Column::Mixed(items)) => items.iter().all(accepts),
            Value::Vector(column) => accepts(&column.item(0)),
            _ => false,
        };
        let Some(kernel) = kernel.filter(|_| self.debugger.is_none() && compatible()) else {
            /*
             * Callbacks requiring the evaluator run in order with secondary binding rules.
             * Nested peach inherits that context and uses ordinary each.
             */
            self.worker_callback = true;
            let result = self.derived(session, Adverb::Each, f, args);
            self.worker_callback = false;
            return result;
        };
        kernel.each(data, self.workers, self.execution_deadline)
    }

    /// Register a named function from a trusted native library before loading scripts.
    /// # Safety
    /// The caller must verify the native library and its declared K signature.
    pub unsafe fn register_extension(&mut self, runtime:&Path, file:&Path, name:&str, arity:usize)->Result<(),QError> {
        let path=file.canonicalize().map_err(|e|QError::os(&e))?;
        let native=unsafe {crate::extension::NativeFunction::load(runtime,&path,name,arity)?};
        #[cfg(unix)] native.mount_filesystems(self);
        self.extensions.insert((path,name.to_owned(),arity),Value::Native(native));
        Ok(())
    }

    /// # Safety
    /// The registry and all process-owned C tables it exposes must remain
    /// valid for this database and its open descriptors.
    #[cfg(unix)]
    pub unsafe fn attach_process_vfs(&mut self, registry:crate::fs::c_vfs::Enumerate) {
        self.process_vfs = Some(registry);
        let seen = self.vfs_versions.get(&0).copied().unwrap_or(0);
        let version = unsafe {crate::fs::c_vfs::install(self, None, registry, 0, seen)};
        if seen != version { self.vfs_versions.insert(0, version); }
    }

    /// Expose the launcher's settings before evaluating the startup script.
    pub fn set_launch_arguments(&mut self, raw: &[std::ffi::OsString], args: &[std::ffi::OsString], script: Option<&Path>, quiet: bool) {
        let strings = |args: &[std::ffi::OsString]| args.iter().map(|arg|
            Value::Vector(Column::Chars(arg.as_encoded_bytes().to_vec().into()))).collect();
        self.launch = LaunchArguments {
            raw: strings(raw), script_args: strings(args), quiet,
            script: script.map(|p| Sym::from_bytes(p.as_os_str().as_encoded_bytes())),
        };
    }

    /// Default precision for new console, script and IPC sessions.
    pub fn set_initial_precision(&mut self, digits: i32) {
        self.initial_precision = digits.clamp(0, 17);
    }

    /// q's process-wide date input order, including delimited file input.
    pub fn set_date_order(&mut self, order: i32) {
        ops::cast::DATE_ORDER.store(order, std::sync::atomic::Ordering::Relaxed);
    }

    fn initial_session(&self) -> Session {
        let mut session = Session::default();
        session.display.precision = self.initial_precision;
        session
    }

    /// A session for the process console, sized from the host when it knows
    /// the console dimensions.
    pub fn console_session(&self) -> Session {
        let mut session = self.initial_session();
        if let Some((rows, cols)) = self.host.console_size() {
            session.display.rows = rows.clamp(10, 2000);
            session.display.cols = cols.clamp(10, 2000);
        }
        session
    }

    /// The context of the request being evaluated.
    pub fn context(&self) -> RequestContext {
        self.contexts.last().cloned().unwrap_or_else(|| RequestContext::local(self.host.user()))
    }

    /// Run `f` with `context` as the current request. The previous context is
    /// restored when `f` returns, whether it produced a value or an error.
    pub fn with_context<R>(&mut self, context: RequestContext, f: impl FnOnce(&mut Self) -> R) -> R {
        let depth = self.contexts.len();
        let previous = self.execution_deadline;
        let tracing = self.tracing;
        if context.origin == Origin::Ipc && self.client_error_mode != 0 { self.tracing = true; }
        if context.origin == Origin::Ipc && self.client_timeout > 0 {
            let at = std::time::Instant::now() + std::time::Duration::from_secs(self.client_timeout as u64);
            self.execution_deadline = Some(previous.map_or(at, |outer| outer.min(at)));
        }
        self.contexts.push(context);
        let result = f(self);
        self.execution_deadline = previous;
        self.tracing = tracing;
        self.contexts.truncate(depth);
        result
    }

    /// The stored value of a variable, by its fully qualified name. Views
    /// are not variables; read them through `evaluate`.
    pub fn global(&self, name: &str) -> Option<&Value> {
        self.globals.get(name)
    }

    pub fn is_view(&self, name: &str) -> bool {
        self.views.contains_key(name)
    }

    /// Directories opened with `open_database`, in first-opened order.
    pub fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    /// The most recently published database generation. A caller can keep
    /// the returned catalog while later generations are published.
    pub fn published(&self) -> Option<Arc<Catalog>> {
        self.published.clone()
    }

    pub fn generation(&self) -> u64 {
        self.published.as_ref().map_or(0, |catalog| catalog.generation)
    }

    /// Number of distinct binding names tracked and current map capacity.
    /// Both include retired names. This constant-time observation lets callers
    /// decide when to run the more expensive [Self::revision_pressure] scan.
    /// Capacity is measured in entries, not bytes or an admission limit.
    pub fn revision_occupancy(&self) -> (usize, usize) {
        (self.binding_revs.len(), self.binding_revs.capacity())
    }

    /// Number of retained binding revisions, bytes in their names and
    /// number whose names no longer refer to globals or views. O(names).
    pub fn revision_pressure(&self) -> (usize, usize, usize) {
        let mut bytes = 0;
        let mut retired = 0;
        for key in self.binding_revs.keys() {
            bytes += key.len();
            if !self.globals.contains_key(key.as_ref()) && !self.views.contains_key(key.as_ref()) {
                retired += 1;
            }
        }
        (self.binding_revs.len(), bytes, retired)
    }

    /// Evaluate source in the session's mode. A leading `q)` or `k)` selects
    /// the mode for this source only; a leading `\` is a system command.
    pub fn evaluate(&mut self, session: &mut Session, source: &str) -> Result<Value, QError> {
        self.evaluate_at(session, source, None)
    }

    fn evaluate_at(&mut self, session: &mut Session, source: &str, script: Option<(Arc<Path>, usize)>) -> Result<Value, QError> {
        let record = || Some(Value::Vector(Column::Chars(source.as_bytes().to_vec().into())));
        self.request(session, record, |db, session| db.evaluate_source(session, source, script, false))
    }

    /// Apply a callable to arguments. Builtins and lambdas check their rank.
    /// Handle 0 evaluates a string as a nested request against this process;
    /// handles 1 and 2 write to standard output and error (-1 and -2 add
    /// newlines); a connection handle sends the argument to that process.
    pub fn apply(&mut self, session: &mut Session, callable: &Value, args: Vec<Value>) -> Result<Value, QError> {
        let record = self.log.is_some().then(|| {
            let mut items = vec![callable.clone()];
            items.extend(args.iter().cloned());
            Value::List(items.into())
        });
        self.request(session, || record, |db, session| db.apply_value(session, callable, args))
    }

    /// Run one request. At the top level this is the unit of logging: in
    /// durable mode a request that changed state is appended to the log
    /// before its result is returned, and a request that failed, or whose
    /// record could not be written, leaves no change behind. A top-level
    /// result that is an on-disk table is loaded.
    ///
    /// The log holds what the request committed when a record can hold it
    /// exactly; otherwise the request itself, from `record`, which replay
    /// evaluates again. `record` gives `None` when evaluating the request
    /// again would not repeat it (a message a handler such as `.z.pg`
    /// served): such a request is then undone and fails instead of being
    /// acknowledged.
    fn request(
        &mut self,
        session: &mut Session,
        record: impl FnOnce() -> Option<Value>,
        run: impl FnOnce(&mut Self, &mut Session) -> Result<Value, QError>,
    ) -> Result<Value, QError> {
        let top = self.depth == 0;
        #[cfg(unix)]
        if top && !self.extensions.is_empty() {
            let extensions: Vec<_> = self.extensions.values().filter_map(|v| match v {
                Value::Native(f) => Some(Arc::clone(f)), _ => None,
            }).collect();
            for extension in extensions { extension.mount_filesystems(self); }
        }
        let start = (top && self.log.is_some()).then(|| (session.namespace.clone(), session.mode));
        if top {
            self.stack_base = stack_address();
        }
        self.depth += 1;
        if start.is_some() {
            debug_assert!(self.journal.is_none());
            self.journal = Some(Vec::new());
        }
        let _scope = crate::sym::scope(match self.context().origin {
            Origin::Local => crate::sym::Source::Local,
            Origin::Ipc => crate::sym::Source::Remote,
        });
        let result = run(self, session);
        // Keep depth and the journal active through lazy loads and deadline checks.
        let result = self.finish_request_value(session, top, result);
        self.depth -= 1;
        let Some(start) = start else { return result };
        self.finish_logged_request(start, result, record)
    }

    fn finish_request_value(&mut self, session: &mut Session, top: bool,
        mut result: Result<Value, QError>) -> Result<Value, QError> {
        if top && let Ok(Value::Disk(table)) = &result
            && (self.context().origin == Origin::Local || !matches!(table.layout, crate::disk::Layout::Splayed { .. }))
        {
            let table = Arc::clone(table);
            result = self.load_disk_table(session, table);
        }
        if result.is_ok() && let Err(error) = check_deadline(self.execution_deadline) { result = Err(error); }
        result
    }

    /// The caller can deliver a successful reply only after append_log
    /// has satisfied the selected synchronization policy.
    fn finish_logged_request(&mut self, start: (String, Mode), result: Result<Value, QError>,
        record: impl FnOnce() -> Option<Value>) -> Result<Value, QError> {
        let journal = self.journal.take().unwrap_or_default();
        if journal.is_empty() {
            return result;
        }
        match result {
            Err(error) => {
                self.rollback(journal);
                Err(error)
            }
            Ok(value) => {
                match self.append_log(&start, &journal, record) {
                    Ok(()) => Ok(value),
                    Err(error) => {
                        self.rollback(journal);
                        Err(error)
                    }
                }
            }
        }
    }

    fn language_handler(&mut self, session: &Session, language: u8) -> Result<Value, QError> {
        let handler = self.lookup_global(session, &format!(".{}.e", char::from(language)))?;
        match handler {
            Value::Unit | Value::Function(_) | Value::Lambda(_) | Value::Projection(_)
            | Value::Composition(_) | Value::Derived(..) | Value::Iterator(_)
            | Value::Native(_) | Value::Protected(_) => Ok(handler),
            _ => Err(type_error()),
        }
    }

    fn evaluate_source(&mut self, session: &mut Session, source: &str, script: Option<(Arc<Path>, usize)>, ipc_text: bool) -> Result<Value, QError> {
        if let Some(position) = source.find('\0') {
            return Err(QError::new(ErrorKind::Parse).at(position));
        }
        let lead = source.len() - source.trim_start().len();
        let remaining = &source[lead..];
        if let [language, b')', ..] = remaining.as_bytes()
            && language.is_ascii_alphabetic() && !matches!(language, b'q' | b'k') {
            let handler = self.language_handler(session, *language)?;
            let text = Value::Vector(Column::Chars(remaining.as_bytes()[2..].to_vec().into()));
            return self.apply_value(session, &handler, vec![text]);
        }
        let (mode, offset) = match &source[lead..] {
            rest if rest.starts_with("k)") => (Mode::K, lead + 2),
            rest if rest.starts_with("q)") => (Mode::Q, lead + 2),
            _ => (session.mode, 0),
        };
        let body = &source[offset..];
        if body.bytes().all(|b| b.is_ascii_whitespace() || b==b';') {return Ok(Value::Unit);}
        let trimmed = if offset == 0 { remaining } else { body.trim_start() };
        if let Some(command) = trimmed.strip_prefix('\\') {
            return self.system(session, command.trim_end());
        }
        let profile_source = self.profiling().then(|| (Arc::<str>::from(body), script.clone()));
        let can_cache = script.is_none() && body.len() <= 512 && profile_source.is_none();
        let cached = can_cache.then(|| {
            let cache = match mode {
                Mode::Q => &self.q_parse_cache,
                Mode::K => &self.k_parse_cache,
            };
            cache.get(body).cloned()
        }).flatten();
        let node: Arc<Node> = if let Some(hit) = cached {
            hit
        } else {
            let parsed = parse::parse_at(body, mode, script).map_err(|e| e.shifted(offset))?;
            let shared = Arc::new(parsed);
            if can_cache && node_is_cacheable(&shared) {
                let cache = match mode {
                    Mode::Q => &mut self.q_parse_cache,
                    Mode::K => &mut self.k_parse_cache,
                };
                if cache.len() >= 256 {
                    cache.clear();
                }
                cache.insert(Box::from(body), Arc::clone(&shared));
            }
            shared
        };
        let saved = std::mem::replace(&mut session.mode, mode);
        self.frames.push(Frame { profile_source, ..Frame::default() });
        let result = self.eval(session, &node).map(|value| {
            let tail = match &node.expr { Expr::Seq(nodes) => nodes.last().unwrap_or(&node), _ => &node };
            if matches!(tail.expr, Expr::PatternAssign(..)) || ipc_text && matches!(tail.expr, Expr::Assign(..) | Expr::Amend(..)) { Value::Unit } else { value }
        });
        self.frames.pop();
        session.mode = saved;
        // `:x` outside a lambda gives `x`.
        self.caught(result)
    }

    /// `parse`: q's parse tree of a string, in its `q)` or `k)` mode.
    fn parse_text(&mut self, session: &Session, text: &Value) -> Result<Value, QError> {
        let Value::Vector(Column::Chars(bytes)) = text else { return Err(type_error()) };
        let source = String::from_utf8_lossy(bytes).into_owned();
        let (mode, body) = match source.strip_prefix("k)").map(|b| (Mode::K, b)).or_else(|| source.strip_prefix("q)").map(|b| (Mode::Q, b))) {
            Some((mode, body)) => (mode, body.to_owned()),
            None => (session.mode, source.clone()),
        };
        if let Some(command) = body.trim_start().strip_prefix('\\') {
            let prefix = projection(&Value::Function(Builtin::Join), vec![Value::Char(b'\\')]);
            let command_fn = Value::Composition(Arc::new(vec![Value::Function(Builtin::Value), prefix]));
            return Ok(Value::List(vec![command_fn, Value::Vector(Column::Chars(command.as_bytes().to_vec().into()))].into()));
        }
        Ok(parse::tree(&parse::parse_in(&body, mode)?, &session.namespace))
    }

    fn apply_value(&mut self, session: &mut Session, callable: &Value, args: Vec<Value>) -> Result<Value, QError> {
        if self.restricted_eval { return self.apply_restricted(session, callable, args); }
        match callable {
            // `::` is the identity: `(::) 5`.
            Value::Char(language) if language.is_ascii_alphabetic()
                && matches!(args.as_slice(), [Value::Char(_) | Value::Vector(Column::Chars(_))]) => {
                if matches!(language, b'q' | b'k') {
                    let source = text_of(&args[0])?;
                    return self.evaluate(session, &format!("{}){source}", char::from(*language)));
                }
                let handler = self.language_handler(session, *language)?;
                self.apply_value(session, &handler, args)
            }
            Value::Unit if args.len() == 1 => Ok(args.into_iter().next().expect("one argument")),
            Value::Function(builtin) => {
                if !args.is_empty() && args.len() < builtin.rank() {
                    return Ok(projection(callable, args));
                }
                // `tables[]`: a unary primitive applied to nothing gets `::`.
                let args = if args.is_empty() && builtin.rank() == 1 && *builtin != Builtin::Enlist { vec![Value::Unit] } else { args };
                if args.len() > builtin.max_args() || (args.is_empty() && *builtin != Builtin::Enlist) {
                    return Err(QError::new(ErrorKind::Rank));
                }
                self.builtin(session, *builtin, args)
            }
            Value::Protected(f) => {
                if !args.is_empty() && args.len() < f.rank { return Ok(projection(callable, args)); }
                if args.is_empty() && f.rank == 1 { return f.call(&[Value::Unit]); }
                if f.rank == 0 && args.len() == 1 { return f.call(&[]); }
                if args.len() != f.rank { return Err(QError::new(ErrorKind::Rank)); }
                f.call(&args)
            }
            Value::Native(f) => {
                if args.len()<f.arity {return Ok(projection(callable,args));}
                let result = f.call(args);
                #[cfg(unix)]
                {
                    f.mount_filesystems(self);
                    if let Some(registry)=self.process_vfs { unsafe {self.attach_process_vfs(registry);} }
                }
                result
            }
            Value::Lambda(lambda) => {
                if args.len() > 1 && args.len() < lambda.rank() || (args.len() == 1 && lambda.rank() > 1) {
                    return Ok(projection(callable, args));
                }
                self.call_lambda(session, lambda, args)
            }
            Value::Projection(projection) => {
                /*
                 * Supplied arguments fill the holes in order, then follow the
                 * fixed ones.
                 */
                let mut supplied = args.into_iter();
                let mut filled: Vec<Option<Value>> = projection.args.iter()
                    .map(|arg| arg.clone().or_else(|| supplied.next()))
                    .collect();
                filled.extend(supplied.map(Some));
                let complete = filled.iter().all(Option::is_some)
                    && rank_of(&projection.function).is_none_or(|rank| filled.len() >= rank);
                if !complete {
                    return Ok(Value::Projection(Arc::new(Projection { function: projection.function.clone(), args: filled })));
                }
                let args = filled.into_iter().map(|arg| arg.expect("complete")).collect();
                self.apply_value(session, &projection.function, args)
            }
            Value::Composition(functions) => {
                let (last, rest) = functions.split_last().ok_or_else(type_error)?;
                let mut result = self.apply_value(session, last, args)?;
                for function in rest.iter().rev() {
                    result = self.apply_value(session, function, vec![result])?;
                }
                Ok(result)
            }
            Value::Derived(adverb, function) => {
                if derived_projects(*adverb, function, args.len()) {
                    return Ok(projection(callable, args));
                }
                self.derived(session, *adverb, function, args)
            }
            // A symbol applies the value it names: `` `f 1 ``.
            Value::Symbol(name) if !name.starts_with_byte(b':') && !args.is_empty() => {
                let value = self.lookup_global(session, &name.name_key())?;
                self.apply_value(session, &value, args)
            }
            Value::Iterator(adverb) => match args.as_slice() {
                [function] => Ok(Value::Derived(*adverb, Arc::new(function.clone()))),
                [_, _, ..] if *adverb == Adverb::Each => Ok(Value::Composition(Arc::new(args))),
                _ => Err(QError::new(ErrorKind::Rank)),
            },
            /*
             * Writing to an output or file handle returns the handle in the
             * type it was given.
             */
            Value::Long(handle) => self.handle(session, *handle, true, args),
            Value::Int(handle) => self.handle(session, i64::from(*handle), false, args),
            Value::Disk(table) if self.q41_partial_upsert && matches!(table.layout, crate::disk::Layout::Splayed { .. })
                && matches!(args.as_slice(), [index] if matches!(index, Value::Symbol(_)) || ops::as_long(index).is_some()) => {
                self.splayed_scalar_index(table, &args[0])
            }
            Value::Disk(_) => {
                let loaded = self.materialize(session, callable.clone())?;
                self.apply_value(session, &loaded, args)
            }
            // A collection applied to an index looks the index up.
            Value::Vector(_) | Value::List(_) | Value::Dict(_) | Value::Table(_) => match args.as_slice() {
                [] => Ok(callable.clone()),
                indices => ops::index::depth_index(callable, indices),
            },
            _ => Err(type_error()),
        }
    }

    /// Apply a function modified by an iterator.
    fn derived(&mut self, session: &mut Session, adverb: Adverb, f: &Value, mut args: Vec<Value>) -> Result<Value, QError> {
        let monadic = rank_of(f) == Some(1);
        let call = |db: &mut Self, session: &mut Session, args: Vec<Value>| db.apply_value(session, f, args);
        match (adverb, args.len()) {
            /*
             * `0 1 0'[a;b]`: the case iterator takes item i from the
             * argument the selector names.
             */
            (Adverb::Each, n) if n >= 1 && matches!(f, Value::Vector(Column::Shorts(_) | Column::Ints(_) | Column::Longs(_))) => {
                let selectors = ops::items(f).expect("a vector");
                let count = selectors.len();
                let lists: Vec<Option<Vec<Value>>> = args.iter().map(ops::items).collect();
                if lists.iter().all(Option::is_none) {
                    return Err(type_error());
                }
                if lists.iter().flatten().any(|items| items.len() != count) {
                    return Err(QError::new(ErrorKind::Length));
                }
                let mut results = Vec::with_capacity(count);
                for (i, selector) in selectors.iter().enumerate() {
                    let pick = ops::as_long(selector).and_then(|s| usize::try_from(s).ok()).filter(|&s| s < n)
                        .ok_or_else(|| QError::new(ErrorKind::Length))?;
                    results.push(match &lists[pick] {
                        Some(items) => items[i].clone(),
                        None => args[pick].clone(),
                    });
                }
                Ok(Value::from_items(results))
            }
            (Adverb::Each, _) if matches!(f, Value::Long(_) | Value::Int(_) | Value::Short(_)) => Err(QError::new(ErrorKind::Length)),
            // With a unary function `':` is each-parallel: `max':x`.
            (Adverb::Prior, 1) if monadic => self.parallel_each(session, f, args),
            /*
             * `f/[x;y;z]` and `f\[x;y;z]` fold a function of three or more
             * arguments over lists taken in step; atoms repeat.
             */
            (Adverb::Over | Adverb::Scan, n) if n >= 3 => {
                let mut rest = args.split_off(1);
                let mut accumulator = args.pop().expect("a seed");
                let lists: Vec<Option<Vec<Value>>> = rest.iter().map(ops::items).collect();
                let mut count = None;
                for items in lists.iter().flatten() {
                    match count {
                        Some(c) if c != items.len() => return Err(QError::new(ErrorKind::Length)),
                        _ => count = Some(items.len()),
                    }
                }
                let mut steps = Vec::new();
                for i in 0..count.unwrap_or(1) {
                    let mut row = vec![accumulator];
                    row.extend(rest.iter_mut().zip(&lists).map(|(arg, items)| items.as_ref().map_or_else(|| arg.clone(), |v| v[i].clone())));
                    accumulator = call(self, session, row)?;
                    steps.push(accumulator.clone());
                }
                Ok(if adverb == Adverb::Over { accumulator } else { Value::from_items(steps) })
            }
            /*
             * Over a dictionary: a fold of its values, or a scan keeping its
             * keys.
             */
            (Adverb::Over | Adverb::Scan, 1) if !monadic && matches!(&args[0], Value::Dict(d) if !d.is_keyed_table()) => {
                let Value::Dict(d) = args.pop().expect("one") else { unreachable!() };
                let values = self.derived(session, adverb, f, vec![d.values().clone()])?;
                if adverb == Adverb::Over { Ok(values) } else { ops::dict(d.keys().clone(), values) }
            }
            /*
             * Intrinsic folds cannot observe references held by the history.
             * User callbacks, scans and seeded folds retain the generic path.
             */
            (Adverb::Over, 1) if !self.restricted_eval && matches!(f, Value::Function(Builtin::Join))
                && matches!(&args[0], Value::List(chunks) if chunks.len() > 1
                    && chunks.iter().all(|v| matches!(v, Value::Vector(Column::Longs(xs)) if !xs.is_empty()))) =>
            {
                ops::list::raze(&args[0])
            }
            (Adverb::Over, 1) if !self.restricted_eval
                && matches!(f, Value::Function(Builtin::Add | Builtin::Multiply | Builtin::Subtract))
                && matches!(&args[0], Value::Vector(Column::Longs(xs)) if !xs.is_empty()) =>
            {
                let Value::Vector(Column::Longs(xs)) = &args[0] else { unreachable!() };
                let Value::Function(op) = f else { unreachable!() };
                Ok(Value::Long(xs[1..].iter().fold(xs[0], |a, &b| ops::num::long_op(*op, a, b))))
            }
            // Folding an atom gives the atom.
            (Adverb::Over | Adverb::Scan, 1) if !monadic
                && !matches!(&args[0], Value::Vector(_) | Value::Table(_) | Value::List(_) | Value::Dict(_)) => Ok(args.pop().expect("one")),
            // Each over a dictionary keeps its keys.
            (Adverb::Each, 1) if matches!(&args[0], Value::Dict(d) if !d.is_keyed_table()) => {
                let Value::Dict(d) = args.pop().expect("one") else { unreachable!() };
                let values = self.derived(session, Adverb::Each, f, vec![d.values().clone()])?;
                ops::dict(d.keys().clone(), values)
            }
            (Adverb::Each, n) if n >= 1 => {
                /*
                 * A dictionary iterates its values. Keep the underlying arrays
                 * intact and materialize just the argument row being called.
                 */
                let inputs: Vec<_> = args.iter().map(|mut arg| {
                    while let Value::Dict(d) = arg { arg = d.values(); }
                    arg
                }).collect();
                let mut lengths = inputs.iter().filter_map(|arg| arg.list_count());
                let Some(count) = lengths.next() else { return call(self, session, args); };
                if lengths.any(|len| len != count) { return Err(QError::new(ErrorKind::Length)); }
                if count != 0 && matches!(f, Value::Function(Builtin::At)) && args.len() == 2
                    && matches!(inputs[0], Value::Vector(Column::Shorts(_) | Column::Ints(_) | Column::Longs(_)))
                    && (ops::as_long(inputs[1]).is_some() || matches!(inputs[1], Value::Vector(Column::Shorts(_) | Column::Ints(_) | Column::Longs(_))))
                { return Err(type_error()); }
                /*
                 * A homogeneous unary input has the same program eligibility
                 * for every row. Do not bypass instrumentation or projections.
                 */
                if count > 0 && !self.restricted_eval && self.debugger.is_none()
                    && !self.profiling() && !self.tracing
                    && let (Value::Lambda(lambda), [Value::Vector(Column::Longs(xs))]) = (f, args.as_slice())
                    && lambda.rank() == 1
                    && let Some(program) = &lambda.syntax.program
                    && program.accepts(&[Value::Long(xs[0])])
                {
                    if self.frames.len() >= MAX_FRAMES || stack_used(self.stack_base) > STACK_BUDGET.with(std::cell::Cell::get) {
                        return Err(QError::new(ErrorKind::Stack));
                    }
                    if self.execution_deadline.is_none()
                        && let Some(dyad) = program.long_dyad()
                    {
                        let values = xs.iter().map(|&x| dyad.apply(x)).collect();
                        return Ok(Value::Vector(Column::Longs(values)));
                    }
                    let mut scratch = Vec::new();
                    let mut longs = Vec::new();
                    let mut generic = None;
                    for &x in xs.iter() {
                        let result = program.run_with_stack(&[Value::Long(x)], self.execution_deadline, None, &mut scratch)?;
                        match result {
                            Value::Long(n) if generic.is_none() => {
                                if longs.is_empty() { longs.reserve_exact(count); }
                                longs.push(n);
                            }
                            other => {
                                /*
                                 * A branch may change result type on any row.
                                 * Convert the scalar prefix once, never replay the program.
                                 */
                                generic.get_or_insert_with(|| {
                                    let mut out = Vec::with_capacity(count);
                                    out.extend(std::mem::take(&mut longs).into_iter().map(Value::Long));
                                    out
                                }).push(other);
                            }
                        }
                    }
                    return Ok(match generic {
                        Some(items) => Value::from_items(items),
                        None => Value::Vector(Column::Longs(longs.into())),
                    });
                }
                if args.len() == 1
                    && !self.restricted_eval
                    && self.debugger.is_none()
                    && !self.profiling()
                    && !self.tracing
                    && matches!(f, Value::Function(Builtin::Count))
                    && let Value::List(items) = &args[0]
                    && !items.is_empty()
                {
                    return Ok(Value::Vector(Column::Longs(
                        items.iter().map(|v| v.count() as i64).collect(),
                    )));
                }
                let mut results = Vec::with_capacity(count);
                for i in 0..count {
                    let row = inputs.iter().map(|&arg| arg.item(i).unwrap_or_else(|| arg.clone())).collect();
                    results.push(call(self, session, row)?);
                }
                if results.is_empty() && args.len() == 1 && matches!(args[0], Value::Vector(_)) {
                    return Ok(Value::List(Vec::new().into()));
                }
                Ok(Value::from_items(results))
            }
            (Adverb::Over | Adverb::Scan, 1) if monadic => {
                /*
                 * Converge: repeat until the result stops changing or returns
                 * to the start.
                 */
                let start = args.pop().expect("one");
                let mut steps = vec![start.clone()];
                let mut current = start.clone();
                loop {
                    let next = call(self, session, vec![current.clone()])?;
                    if next == current || next == start {
                        break;
                    }
                    steps.push(next.clone());
                    current = next;
                }
                Ok(if adverb == Adverb::Over { current } else { Value::from_items(steps) })
            }
            (Adverb::Over | Adverb::Scan, 2) if monadic => {
                // `n f/ x` repeats n times; `p f/ x` repeats while p holds.
                let mut current = args.pop().expect("two");
                let control = args.pop().expect("two");
                let mut steps = vec![current.clone()];
                let count = match control {
                    Value::Long(n) => Some(n),
                    Value::Int(n) => Some(i64::from(n)),
                    _ => None,
                };
                let mut done = 0;
                loop {
                    let go = match count {
                        Some(n) => done < n,
                        None => matches!(self.apply_value(session, &control, vec![current.clone()])?, Value::Bool(true)),
                    };
                    if !go {
                        break;
                    }
                    current = call(self, session, vec![current])?;
                    steps.push(current.clone());
                    done += 1;
                }
                Ok(if adverb == Adverb::Over { current } else { Value::from_items(steps) })
            }
            (Adverb::Over | Adverb::Scan, n @ (1 | 2)) => {
                let x = args.pop().expect("an argument");
                let mut items = ops::items(&x).unwrap_or_else(|| vec![x.clone()]).into_iter();
                let seed = if n == 2 { args.pop() } else { items.next() };
                let Some(mut accumulator) = seed else {
                    if adverb == Adverb::Scan {
                        return Ok(x);
                    }
                    // Folding nothing: the verb's identity where it has one.
                    return Ok(match (f, &x) {
                        (Value::Function(Builtin::Add), Value::Vector(c)) => ops::monad(Builtin::Sum, &Value::column(c.clone()))?,
                        (Value::Function(Builtin::Multiply), Value::Vector(c)) => ops::monad(Builtin::Prd, &Value::column(c.clone()))?,
                        (Value::Function(Builtin::And), Value::Vector(c)) => ops::monad(Builtin::Min, &Value::column(c.clone()))?,
                        (Value::Function(Builtin::Or), Value::Vector(c)) => ops::monad(Builtin::Max, &Value::column(c.clone()))?,
                        (_, Value::Vector(c)) if c.is_empty() => Value::List(Vec::new().into()),
                        _ => x,
                    });
                };
                if adverb == Adverb::Scan && n == 2 && x.list_count() == Some(0) {
                    return Ok(x);
                }
                let mut steps = if n == 1 { vec![accumulator.clone()] } else { Vec::new() };
                for item in items {
                    accumulator = call(self, session, vec![accumulator, item])?;
                    steps.push(accumulator.clone());
                }
                Ok(if adverb == Adverb::Over { accumulator } else { Value::from_items(steps) })
            }
            (Adverb::Prior, 1) if matches!(&args[0], Value::Dict(d) if !d.is_keyed_table()) => {
                let Value::Dict(d) = args.pop().expect("one") else { unreachable!() };
                let values = self.derived(session, Adverb::Prior, f, vec![d.values().clone()])?;
                ops::dict(d.keys().clone(), values)
            }
            (Adverb::Prior, n @ (1 | 2)) => {
                let x = args.pop().expect("an argument");
                let Some(items) = ops::items(&x) else {
                    return if n == 1 { Ok(x) } else { Err(type_error()) };
                };
                if items.is_empty() {
                    return Ok(if matches!(f, Value::Function(_)) { x } else { Value::List(Vec::new().into()) });
                }
                /*
                 * Without a seed the first item is paired with the verb's
                 * identity, or with a null.
                 */
                let seed = if n == 2 {
                    args.pop()
                } else {
                    Some(match f {
                        Value::Function(Builtin::Add | Builtin::Subtract) => ops::zero_like(&items[0], 0),
                        Value::Function(Builtin::Multiply | Builtin::Divide) => ops::zero_like(&items[0], 1),
                        // The first item of a general list follows an empty list.
                        _ if matches!(x, Value::List(_)) => Value::List(Vec::new().into()),
                        _ => ops::prototype(&items[0]),
                    })
                };
                let mut results = Vec::with_capacity(items.len());
                for (i, item) in items.iter().enumerate() {
                    let previous = if i == 0 { seed.clone() } else { Some(items[i - 1].clone()) };
                    results.push(match previous {
                        Some(previous) => call(self, session, vec![item.clone(), previous])?,
                        None => item.clone(),
                    });
                }
                Ok(Value::from_items(results))
            }
            (Adverb::EachRight | Adverb::EachLeft, 2) => {
                let y = args.pop().expect("two");
                let x = args.pop().expect("two");
                let each_right = adverb == Adverb::EachRight;
                let over = if each_right { &y } else { &x };
                let items = ops::items(over).unwrap_or_else(|| vec![over.clone()]);
                let results = items.into_iter()
                    .map(|item| call(self, session, if each_right { vec![x.clone(), item] } else { vec![item, y.clone()] }))
                    .collect::<Result<_, _>>()?;
                Ok(Value::from_items(results))
            }
            _ => Err(QError::new(ErrorKind::Rank)),
        }
    }

    fn call_lambda(&mut self, session: &mut Session, lambda: &Arc<Lambda>, mut args: Vec<Value>) -> Result<Value, QError> {
        // `f[]` passes the generic null to a one-argument lambda.
        if args.is_empty() && lambda.rank() == 1 {
            args.push(Value::Unit);
        }
        // `{[]42}` takes one argument and ignores it.
        if lambda.rank() == 0 && args.len() == 1 {
            args.clear();
        }
        if args.len() != lambda.rank() {
            return Err(QError::new(ErrorKind::Rank));
        }
        if self.frames.len() >= MAX_FRAMES || stack_used(self.stack_base) > STACK_BUDGET.with(std::cell::Cell::get) {
            return Err(QError::new(ErrorKind::Stack));
        }
        let syntax = Arc::clone(&lambda.syntax);
        if self.debugger.is_none() && !self.profiling() && !self.tracing && let Some(program) = &syntax.program && program.accepts(&args) {
            return program.run_until(&args, self.execution_deadline);
        }
        // A repeated parameter name takes its first argument: `{[a;a]a}[1;2]`.
        let mut vars = Locals::default();
        let patterned = syntax.parameter_patterns.iter().any(|p| !matches!(p.expr, Expr::Name(_)));
        if !patterned {
            for (name, arg) in syntax.params.iter().zip(args.iter()) {
                vars.entry(name.clone()).or_insert_with(|| arg.clone());
            }
        }
        let saved_namespace = std::mem::replace(&mut session.namespace, lambda.namespace.clone());
        let saved_mode = std::mem::replace(&mut session.mode, syntax.mode);
        let debug_id = self.debugger.as_ref().map(|_| {
            use std::sync::atomic::{AtomicU64, Ordering};
            static NEXT: AtomicU64 = AtomicU64::new(1);
            FrameId(NEXT.fetch_add(1, Ordering::Relaxed))
        });
        self.frames.push(Frame {
            profile_source: None,
            debug_id,
            instruction: syntax.origin,
            columns: None,
            vars,
            var_revs: HashMap::new(),
            lambda: Some(Arc::clone(&syntax)),
            function: Some(Arc::clone(lambda)),
        });
        let result = (|| {
            if patterned {
                let mut captures = Vec::new();
                for (p,value) in syntax.parameter_patterns.iter().zip(&args) {
                    self.match_pattern(session,p,value,&mut captures)?;
                }
                let frame = self.frames.last_mut().expect("lambda frame");
                for (name,value) in captures { frame.vars.entry(name).or_insert(value); }
            }
            self.run_body(session, &syntax.body)
        })();
        let frame = self.frames.pop().expect("active lambda");
        let result = result.map_err(|mut error| {
            if self.tracing {
                error.calls.push((Arc::clone(lambda), frame.instruction.saturating_sub(syntax.origin)));
            }
            error
        });
        session.namespace = saved_namespace;
        session.mode = saved_mode;
        result
    }

    fn run_body(&mut self, session: &mut Session, body: &[Statement]) -> Result<Value, QError> {
        let mut last = Value::Unit;
        let depth = if self.debugger.is_some() { self.frames.iter().filter(|f| f.lambda.is_some()).count() } else { 0 };
        for statement in body {
            if let Statement::Expr(node) | Statement::Return(node) = statement
                && let Some(frame) = self.frames.last_mut() {
                frame.instruction = node.span.start;
            }
            if let Some(callback) = &mut self.debugger
                && let Statement::Expr(node) | Statement::Return(node) = statement
                && let Some(frame) = self.frames.last_mut()
                && let Some(id) = frame.debug_id
                && let Some(syntax) = frame.lambda.clone()
            {
                callback(&mut DebugFrame { id, depth, offset: node.span.start.saturating_sub(syntax.origin),
                    source: &syntax.source, frame });
            }
            let result = match statement {
                Statement::Expr(node) => self.eval(session, node),
                Statement::Return(node) => {
                    let result = self.eval(session, node);
                    return self.caught(result);
                }
                Statement::Empty => Ok(Value::Unit),
            };
            last = match result {
                Err(error) if error.kind() == ErrorKind::Return => return Ok(self.returning.take().unwrap_or(Value::Unit)),
                result => result?,
            };
        }
        Ok(last)
    }

    /// A result with a pending `:x` return taken as its value.
    fn caught(&mut self, result: Result<Value, QError>) -> Result<Value, QError> {
        match result {
            Err(error) if error.kind() == ErrorKind::Return => Ok(self.returning.take().unwrap_or(Value::Unit)),
            result => result,
        }
    }

    fn handle(&mut self, session: &mut Session, handle: i64, long: bool, mut args: Vec<Value>) -> Result<Value, QError> {
        let given = |h: i64| if long { Value::Long(h) } else { Value::Int(h as i32) };
        if args.len() != 1 {
            return Err(QError::new(ErrorKind::Rank));
        }
        let argument = args.pop().expect("one argument");
        match handle {
            0 => {
                let source = text_of(&argument)?;
                self.nested(session, source)
            }
            1 | -1 | 2 | -2 => {
                let bytes = output_bytes(&argument, handle < 0)?;
                let stream = if handle.abs() == 1 { Stream::Stdout } else { Stream::Stderr };
                self.host.write(stream, &bytes).map_err(|e| QError::os(&e))?;
                Ok(given(handle))
            }
            /*
             * Descriptor 3 is reserved by the runtime. Allocated connections
             * and q file handles start at 4.
             */
            3 | -3 => Err(QError::with_text(ErrorKind::Domain, "Cannot write to handle 3. OS reports: Invalid argument")),
            _ => {
                if let Some(result) = self.write_handle(handle, &argument) {
                    return result.map(|_| given(handle));
                }
                let connection = i32::try_from(handle.unsigned_abs()).map_err(|_| domain())?;
                self.call(connection, argument, handle > 0)
            }
        }
    }

    fn nested(&mut self, session: &mut Session, source: String) -> Result<Value, QError> {
        let outer = self.context();
        let inner = RequestContext { handle: 0, peer: None, ..outer };
        self.with_context(inner, |db| db.evaluate(session, &source))
    }

    /// `value` and `get`: evaluate a string, read a file or global named by
    /// a symbol, or apply the first item of a list to the rest.
    fn value_of(&mut self, session: &mut Session, value: Value) -> Result<Value, QError> {
        match value {
            Value::Char(_) | Value::Vector(Column::Chars(_)) => {
                let source = text_of(&value)?;
                self.evaluate(session, &source)
            }
            Value::Symbol(s) if s.starts_with_byte(b':') => {
                let path = files::file_path(&Value::Symbol(s))?;
                self.load_file(&path)
            }
            Value::Symbol(name) => self.lookup_global(session, &name.name_key()),
            Value::Enum(domain, i) => Ok(domain.resolve_value(i)),
            Value::Vector(column @ Column::Enums(..)) => Ok(Value::Vector(column.resolved())),
            Value::Dict(dict) => Ok(dict.values().clone()),
            Value::Unit => Ok(Value::Long(0)),
            Value::Function(b) => b.opcode().map(|(_, code)| Value::Long(i64::from(code))).ok_or_else(type_error),
            Value::Lambda(f) => crate::function_image::inspect(&f),
            Value::Projection(projection) => {
                let mut items = vec![projection.function.clone()];
                items.extend(projection.args.iter().map(|arg| arg.clone().unwrap_or(Value::Hole)));
                Ok(Value::List(items.into()))
            }
            Value::Composition(functions) => Ok(Value::List(functions.to_vec().into())),
            Value::Derived(_, function) => Ok((*function).clone()),
            Value::List(mut items) if !items.is_empty() => {
                let callable = match items.make_mut().remove(0) {
                    Value::Symbol(name) => self.lookup_global(session, &name.name_key())?,
                    text @ Value::Vector(Column::Chars(_)) => {
                        if items.is_empty() { return Err(QError::new(ErrorKind::Length)); }
                        self.evaluate(session, &text_of(&text)?)?
                    }
                    callable => callable,
                };
                self.apply_value(session, &callable, items.to_vec())
            }
            _ => Err(type_error()),
        }
    }

    /// Evaluate a script: `.k` files in k mode, others in q mode. An error
    /// stops the script and names the file and line. The session's namespace
    /// and mode are restored afterwards.
    pub fn load_script(&mut self, session: &mut Session, path: &Path) -> Result<(), QError> {
        self.check_file_access()?;
        let bytes = fs::read_file(self.host.files(), path)
            .map_err(|e| files::os_error_path(path, &e).in_frame(path.display().to_string()))?;
        if matches!(path.extension().and_then(|e| e.to_str()), Some("q_" | "k_")) {
            self.check_binding_write()?;
            let provider = self.protected.as_ref().ok_or_else(|| QError::new(ErrorKind::Access))?;
            let bindings = provider.open(path, &bytes, self.context().origin)?;
            let mode = if path.extension().is_some_and(|e| e == "k_") { Mode::K } else { Mode::Q };
            let mut keys = BTreeSet::new();
            for (name, _) in &bindings {
                if !valid_name(name) || reserved(mode, name) { return Err(QError::new(ErrorKind::Assign)); }
                let key = session.qualify(name);
                self.check_namespace_path(&key)?;
                if !keys.insert(key) { return Err(QError::new(ErrorKind::Assign)); }
            }
            if keys.iter().any(|key| key.match_indices('.').skip(1).any(|(i, _)| keys.contains(&key[..i]))) {
                return Err(type_error());
            }
            for (name, value) in bindings { self.bind(session.qualify(&name), value)?; }
            return Ok(());
        }
        let mode = if path.extension().is_some_and(|e| e == "k") { Mode::K } else { Mode::Q };
        let saved = (session.namespace.clone(), std::mem::replace(&mut session.mode, mode));
        let script = Arc::<Path>::from(path);
        let result = script_statements(&bytes).into_iter().try_for_each(|(line, statement)| {
            self.evaluate_at(session, &String::from_utf8_lossy(&statement), Some((Arc::clone(&script), line)))
                .map(drop)
                .map_err(|e| e.in_frame(format!("{}:{line}", path.display())))
        });
        (session.namespace, session.mode) = saved;
        result
    }

    fn check_file_access(&self) -> Result<(), QError> {
        if self.host.file_policy().allows(self.context().origin) {
            Ok(())
        } else {
            Err(QError::new(ErrorKind::Access))
        }
    }

    /// Ending the process is reserved for local requests.
    fn exit(&mut self, code: i32) -> Result<Value, QError> {
        if self.context().origin != Origin::Local {
            return Err(QError::new(ErrorKind::Access));
        }
        self.host.exit(code);
        Ok(Value::Unit)
    }

    /// Configure the process UTC offset from a q command-line or system setting.
    pub fn set_utc_offset(&mut self, setting: &str) -> Result<(), QError> {
        self.utc_offset = match setting {
            "0N" | "0Ni" => None,
            _ => Some(setting.parse::<i32>().map_err(|_| domain())?).filter(|&v| v != i32::MIN),
        };
        Ok(())
    }

    fn clock_shift(&self, unix_seconds: i64, to_local: bool) -> Result<i64, QError> {
        if let Some(n) = self.utc_offset {
            let seconds = i64::from(n) * if n.unsigned_abs() < 24 { 3600 } else { 60 };
            return Ok(if to_local { seconds } else { -seconds });
        }
        self.host.timezone_shift(unix_seconds, to_local).ok_or_else(ops::domain)
    }

    fn convert_clock(&self, value: &Value, to_local: bool) -> Result<Value, QError> {
        let timestamp = |n: i64| -> Result<i64, QError> {
            if matches!(n, i64::MIN | i64::MAX) || n == -i64::MAX { return Ok(n); }
            let unix = n.div_euclid(1_000_000_000) + Q_EPOCH_NANOS / 1_000_000_000;
            let shift = self.clock_shift(unix, to_local)?;
            n.checked_add(shift.checked_mul(1_000_000_000).ok_or_else(ops::domain)?).ok_or_else(ops::domain)
        };
        let datetime = |d: f64| -> Result<f64, QError> {
            if !d.is_finite() { return Ok(d); }
            let unix = (d * 86400.0).floor() as i64;
            let shift = self.clock_shift(unix.checked_add(Q_EPOCH_NANOS / 1_000_000_000).ok_or_else(ops::domain)?, to_local)?;
            Ok(d + shift as f64 / 86400.0)
        };
        Ok(match value {
            Value::Timestamp(n) => Value::Timestamp(timestamp(*n)?),
            Value::Datetime(d) => Value::Datetime(datetime(*d)?),
            Value::Vector(Column::Timestamps(v)) => Value::Vector(Column::Timestamps(v.iter().copied().map(timestamp).collect::<Result<Vec<_>, _>>()?.into())),
            Value::Vector(Column::Datetimes(v)) => Value::Vector(Column::Datetimes(v.iter().copied().map(datetime).collect::<Result<Vec<_>, _>>()?.into())),
            Value::List(items) => Value::from_items(items.iter().map(|v| self.convert_clock(v, to_local)).collect::<Result<_, _>>()?),
            _ if to_local => return ops::monad(Builtin::Reciprocal, value),
            _ => {
                let t = ops::dyad(Builtin::Subtract, &ops::dyad(Builtin::Add, value, value)?, &ops::monad(Builtin::Reciprocal, value)?)?;
                return ops::dyad(Builtin::Add, &t, &ops::dyad(Builtin::Subtract, value, &ops::monad(Builtin::Reciprocal, &t)?)?);
            }
        })
    }

    fn set_gc_mode(&mut self, enabled: bool) {
        if let Some(staged) = &mut self.staged_gc {
            *staged = Some(enabled);
        } else {
            crate::memory::set_immediate_gc(enabled);
        }
    }

    fn finish_gc_settings(&mut self, parent: Option<Option<bool>>, committed: bool) {
        let staged = std::mem::replace(&mut self.staged_gc, parent).flatten();
        if committed && let Some(enabled) = staged {
            self.set_gc_mode(enabled);
        }
    }

    pub fn set_week_start(&mut self, offset: i32) { self.week_start = offset; }

    pub(crate) fn set_listening_port(&mut self, port: u16) { self.listening_port = port; }

    pub fn set_client_timeout(&mut self, seconds: i32) -> Result<(), QError> {
        if seconds < 0 { return Err(domain()); }
        self.client_timeout = seconds;
        Ok(())
    }

    fn system(&mut self, session: &mut Session, command: &str) -> Result<Value, QError> {
        if command.is_empty() {
            session.mode = match session.mode { Mode::Q => Mode::K, Mode::K => Mode::Q };
            return Ok(Value::Unit);
        }
        if command == "\\" {
            return self.exit(0);
        }
        let (name, argument) = command.split_once(char::is_whitespace).unwrap_or((command, ""));
        let argument = argument.trim();
        match name {
            "_" if argument.is_empty() => Ok(Value::Bool(false)),
            "_" => {
                self.check_file_access()?;
                let provider = self.protected.clone().ok_or_else(|| QError::new(ErrorKind::Access))?;
                let path = Path::new(argument);
                let mut target = path.to_owned();
                match path.extension().and_then(|e| e.to_str()) {
                    Some("q") => target.set_extension("q_"),
                    Some("k") => target.set_extension("k_"),
                    _ => return Err(ops::domain()),
                };
                let bytes = fs::read_file(self.host.files(), path).map_err(|e| QError::os(&e))?;
                let image = provider.seal(path, &bytes, self.context().origin)?;
                fs::publish(self.host.files(), &target, &image).map_err(|e| QError::os(&e))?;
                Ok(files::file_symbol(&target, false))
            }
            "backup" => {
                if argument.is_empty() { return Err(ops::domain()); }
                let paths = self.backup_log(Path::new(argument))?;
                Ok(Value::from_items(paths.iter().map(|p| files::file_symbol(p, false)).collect()))
            }
            // `\l` alone checkpoints a logged process.
            "l" if argument.is_empty() => self.checkpoint(),
            "l" => {
                self.check_binding_write()?;
                self.check_file_access()?;
                let path = Path::new(argument);
                let meta = self.host.files().stat(path).map_err(|e| files::os_error_path(path, &e).in_frame(argument))?;
                if meta.kind == FileKind::Directory {
                    self.load_database_directory(session, path, true, true)?;
                } else {
                    self.load_script(session, path)?;
                }
                Ok(Value::Unit)
            }
            "d" if argument.is_empty() => Ok(Value::Symbol(Sym::new(&session.namespace))),
            "d" => {
                let single = argument.strip_prefix('.').is_some_and(|n| n.is_empty() || (valid_name(n) && !n.contains('.')));
                if !single {
                    return Err(QError::with_text(ErrorKind::Domain, argument));
                }
                session.namespace = argument.to_owned();
                Ok(Value::Unit)
            }
            "u" if argument.is_empty() => self.reload_password_file(),
            "x" if self.password_file.is_some() => Err(QError::new(ErrorKind::Access)),
            "x" if !argument.is_empty() => {
                self.check_binding_write()?;
                let key = session.qualify(argument);
                let global = self.globals.remove(&key);
                let view = self.views.remove(&key);
                let born = self.born.remove(&key);
                self.journal(Undo::Binding { key: key.clone(), global, view: view.map(Box::new), born, upsert: None });
                self.changed(&key);
                Ok(Value::Unit)
            }
            "a" | "v" | "f" => {
                let namespace = if argument.is_empty() { &session.namespace } else { argument };
                let prefix = if namespace == "." { String::new() } else { format!("{namespace}.") };
                let mut names = Vec::new();
                if namespace == ".q" {
                    for &member in Q_MEMBERS.iter() {
                        let key = format!(".q.{member}");
                        if !self.globals.contains_key(&key) && !self.views.contains_key(&key)
                            && name == if member == "csv" { "v" } else { "f" }
                        {
                            names.push(Sym::new(member));
                        }
                    }
                }
                for (key, value) in &self.globals {
                    let Some(member) = key.strip_prefix(&prefix) else { continue; };
                    if member.is_empty() || member.contains('.') { continue; }
                    let category = match value {
                        Value::Table(_) | Value::Disk(_) => "a",
                        Value::Dict(d) if d.is_keyed_table() => "a",
                        v if v.type_code() >= 100 && !matches!(v, Value::Unit | Value::Hole) => "f",
                        _ => "v",
                    };
                    if name == category { names.push(Sym::from_name_key(member)); }
                }
                names.sort_unstable_by(|a,b| a.as_bytes().cmp(b.as_bytes()));
                Ok(ops::symbols(names))
            }
            "b" | "B" if argument.is_empty() => Ok(self.view_names(session, name == "B")),
            "C" if argument.is_empty() => Ok(Value::Vector(Column::Ints(self.http_size.to_vec().into()))),
            "C" => {
                let mut words = argument.split_whitespace();
                let mut next = || words.next().and_then(|s| s.parse::<i32>().ok()).ok_or_else(domain);
                let (rows, cols) = (next()?, next()?);
                if words.next().is_some() { return Err(domain()); }
                self.set_http_size(rows, cols);
                Ok(Value::Unit)
            }
            "c" => self.console_size(session, argument),
            "g" if argument.is_empty() => Ok(Value::Int(i32::from(self.staged_gc.flatten().unwrap_or_else(crate::memory::immediate_gc)))),
            "g" => {
                let mode: i32 = argument.parse().map_err(|_| domain())?;
                self.set_gc_mode(mode != 0);
                Ok(Value::Unit)
            }
            "W" if argument.is_empty() => Ok(Value::Int(self.week_start)),
            "W" => {
                self.set_week_start(argument.parse().map_err(|_| domain())?);
                Ok(Value::Unit)
            }
            "p" if argument.is_empty() => Ok(Value::Int(i32::from(self.listening_port))),
            "e" if argument.is_empty() => Ok(Value::Int(self.client_error_mode)),
            "e" => {
                self.client_error_mode = argument.parse::<i32>().ok().filter(|n| (0..=2).contains(n))
                    .ok_or_else(|| QError::from_text("invalid"))?;
                Ok(Value::Unit)
            }
            "T" if argument.is_empty() => Ok(Value::Int(self.client_timeout)),
            "T" => {
                self.set_client_timeout(argument.parse().map_err(|_| domain())?)?;
                Ok(Value::Unit)
            }
            "P" if argument.is_empty() => Ok(Value::Int(session.display.precision)),
            "P" => {
                let digits: i32 = argument.parse().map_err(|_| domain())?;
                session.display.precision = digits.clamp(0, 17);
                Ok(Value::Unit)
            }
            "t" if argument.is_empty() => Ok(Value::Int(self.timer_ms)),
            "t" if argument.bytes().all(|b| b.is_ascii_digit()) => {
                let ms: i32 = argument.parse().map_err(|_| domain())?;
                self.timer_ms = ms;
                self.timer_due = self.host.monotonic().saturating_add(std::time::Duration::from_millis(ms as u64));
                Ok(Value::Unit)
            }
            "t" if !argument.is_empty() => self.time(session, 1, argument),
            "s" if argument.is_empty() => Ok(Value::Int(self.workers as i32)),
            "s" => {
                if self.context().handle != 0 { return Err(QError::from_text("adjust secondary thread count from handle 0 only")); }
                let n = argument.parse::<usize>().map_err(|_| domain())?;
                if n > self.worker_limit { return Err(QError::from_text("enable secondary threads via cmd line -s only")); }
                self.workers = n;
                Ok(Value::Unit)
            }
            "cd" => self.change_dir(argument),
            "z" if argument.is_empty() => Ok(Value::Int(ops::cast::DATE_ORDER.load(std::sync::atomic::Ordering::Relaxed))),
            "z" => {
                self.set_date_order(argument.parse().map_err(|_| domain())?);
                Ok(Value::Unit)
            }
            "w" if argument.is_empty() || argument == "0" => Ok(Value::Vector(Column::Longs(crate::memory::workspace().into_iter().collect()))),
            "o" if argument.is_empty() => Ok(Value::Int(self.utc_offset.unwrap_or(i32::MIN))),
            "o" => {
                self.set_utc_offset(argument)?;
                Ok(Value::Unit)
            }
            "S" if argument.is_empty() => Ok(Value::Int(self.random.seed as i32)),
            "S" if argument == "0N" => Ok(Value::Guid(self.random.snapshot())),
            "S" if argument.len()==36 => {
                let Value::Guid(bytes)=ops::cast::parse_text_field(2,argument.as_bytes()) else { return Err(domain()); };
                self.random.restore(bytes)?;
                Ok(Value::Unit)
            }
            "S" => {
                let seed = i64::from(argument.parse::<i32>().map_err(|_| domain())?);
                if seed == 0 {return Err(domain());}
                self.random = ops::order::RandomState::new(seed);
                Ok(Value::Unit)
            }
            _ => match name.strip_prefix("t:") {
                Some(count) if !argument.is_empty() => {
                    let count = count.parse().map_err(|_| domain())?;
                    self.time(session, count, argument)
                }
                // Anything that is not a q command runs in the shell.
                _ if !files::is_q_command(name) => self.shell(command),
                _ => Err(QError::new(ErrorKind::Nyi)),
            },
        }
    }

    /// Reproduce q 4.1's exec and median errors on partitioned tables.
    pub fn set_q41_partition_errors(&mut self, enabled: bool) {
        self.q41_partition_errors = enabled;
    }

    /// Publish preceding splayed columns when an incoming column has the wrong type.
    /// This q 4.1 behavior can leave different physical column lengths after an error.
    pub fn set_q41_partial_upsert(&mut self, enabled: bool) {
        self.q41_partial_upsert = enabled;
    }

    /// `\c` reports or sets console rows and columns, each kept within
    /// 10..=2000. `\c 0N 0N` resets them from the host.
    pub fn set_http_size(&mut self, rows: i32, columns: i32) {
        self.http_size = [rows.clamp(10, 2000), columns.clamp(10, 2000)];
    }

    fn web_table_page(&mut self, session: &mut Session, offset: &Value, name: &Value) -> Result<Value, QError> {
        let start = ops::as_long(offset).ok_or_else(type_error)?;
        let Value::Symbol(name) = name else { return Err(type_error()); };
        let source = self.lookup_global(session, &name.name_key())?;
        let n = match &source {
            Value::Table(t) => t.row_count(),
            Value::Dict(d) if d.is_keyed_table() => d.count(),
            Value::Disk(t) => self.disk_rows(t)?,
            _ => return Err(type_error()),
        };
        let page_size = (self.http_size[0] - 4) as usize;
        let end_page = n.saturating_sub(page_size);
        let start = usize::try_from(start.max(0)).unwrap_or(usize::MAX).min(end_page);
        let end = n.min(start.saturating_add(page_size));
        let rows: Vec<usize> = (start..end).collect();
        let page = match source {
            Value::Disk(t) if t.field().is_some() => {
                self.partition_index(&t, &Value::Vector(Column::Longs(rows.iter().map(|&i| i as i64).collect())))?
            }
            other => ops::list::pick(&self.materialize(session, other)?, &rows),
        };
        let up = start.saturating_sub(page_size);
        let down = end.min(end_page);
        let nav = format!(r#"<a href="?[0">home</a> <a href="?[{up}">up</a> <a href="?[{down}">down</a> <a href="?[{end_page}">end</a> {n}[{start}]"#);
        let chars = |s: &str| Value::Vector(Column::Chars(s.as_bytes().to_vec().into()));
        let mut lines = vec![chars(&nav), chars("")];
        let mut options = session.display;
        // The console renderer reserves three extra lines for its prompt.
        options.rows = self.http_size[0] + 3;
        options.cols = self.http_size[1];
        lines.extend(crate::value::render(&page, &options).lines().map(chars));
        Ok(Value::List(lines.into()))
    }

    fn console_size(&mut self, session: &mut Session, argument: &str) -> Result<Value, QError> {
        if argument.is_empty() {
            return Ok(Value::Vector(Column::Ints(vec![session.display.rows, session.display.cols].into())));
        }
        let field = |text: &str| -> Result<Option<i32>, QError> {
            match text {
                "0N" | "0Ni" => Ok(None),
                _ => text.strip_suffix('i').unwrap_or(text).parse().map(Some).map_err(|_| domain()),
            }
        };
        let fields: Vec<&str> = argument.split_whitespace().collect();
        let [rows, cols] = fields.as_slice() else { return Err(domain()) };
        let (rows, cols) = match (field(rows)?, field(cols)?) {
            (Some(rows), Some(cols)) => (rows, cols),
            (None, None) => self.host.console_size().unwrap_or((25, 80)),
            _ => return Err(domain()),
        };
        session.display.rows = rows.clamp(10, 2000);
        session.display.cols = cols.clamp(10, 2000);
        Ok(Value::Unit)
    }

    /// `\t expr` and `\t:n expr`: milliseconds on the host's monotonic clock.
    fn time(&mut self, session: &mut Session, count: u64, source: &str) -> Result<Value, QError> {
        let start = self.host.monotonic();
        for _ in 0..count {
            self.evaluate(session, source)?;
        }
        let elapsed = self.host.monotonic().saturating_sub(start);
        Ok(Value::Long(i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)))
    }

    /// `\b` lists the views in the session's namespace; `\B` lists those
    /// that must be recomputed before their next read.
    fn view_names(&self, session: &Session, pending_only: bool) -> Value {
        let prefix = (session.namespace != ".").then(|| format!("{}.", session.namespace));
        let names = self.views.iter()
            .filter(|(_, view)| !pending_only || view.cached.is_none())
            .filter_map(|(key, _)| match &prefix {
                None => (!key.starts_with('.')).then(|| Sym::from_name_key(key)),
                Some(prefix) => key.strip_prefix(prefix.as_str()).filter(|rest| !rest.contains('.')).map(Sym::from_name_key),
            })
            .collect();
        Value::Vector(Column::Symbols(names))
    }

    /// The key a name refers to: an undotted name belongs to the current
    /// namespace, so in `.ns` it never reads a root global.
    fn resolve(&self, session: &Session, name: &str) -> Option<String> {
        let key = session.qualify(name);
        (self.globals.contains_key(&key) || self.views.contains_key(&key)).then_some(key)
    }

    /// Record a global read by the view being computed.
    fn track(&mut self, key: &str) {
        if let Some(current) = self.evaluating.last()
            && current != key
            && let Some(view) = self.views.get_mut(current)
        {
            view.dependencies.insert(key.to_owned());
        }
    }

    /// A name as an expression sees it: a query column, then a lambda local,
    /// then a global.
    fn lookup(&mut self, session: &Session, name: &str) -> Result<Value, QError> {
        let result = self.lookup_plain(session, name);
        /*
         * `d.year`, `p.minute`: a temporal part of a value that is not a
         * namespace path.
         */
        if let Err(error) = &result
            && error.kind() == ErrorKind::Name
            && let Some((prefix, part)) = name.rsplit_once('.')
            && !prefix.is_empty()
            && !name.starts_with('.')
            && let Ok(value) = self.lookup(session, prefix)
        {
            let foreign = match &value {
                Value::Enum(domain, _) | Value::Vector(Column::Enums(domain, _)) => self.foreign_target(domain.name),
                _ => None,
            };
            if let Some(target) = foreign {
                let Value::Table(values) = target.values() else { unreachable!() };
                let column = values.column(part).map_err(|_| QError::name(part))?;
                let data = Value::column(column.clone());
                return Ok(match value {
                    Value::Enum(_, i) => ops::index::item_or_null(&data, i64::from(i)),
                    Value::Vector(Column::Enums(_, indices)) => ops::list::pick_or_null(&data, &indices.iter().map(|&i| i64::from(i)).collect::<Vec<_>>()),
                    _ => unreachable!(),
                });
            }
            if matches!(value, Value::Dict(_)) { return Err(QError::name(part)); }
            return ops::cast::dot_part(part, &value, self.week_start);
        }
        result
    }

    fn frame_binding(&self, name: &str) -> Option<Result<Value, QError>> {
        if let Some(frame) = self.frames.last() {
            if let Some(value) = frame.columns.as_ref().and_then(|c| c.get(name)) {
                return Some(Ok(value.clone()));
            }
            if let Some(syntax) = &frame.lambda
                && syntax.locals.contains(name)
            {
                return Some(frame.vars.get(name).cloned().ok_or_else(|| QError::name(name)));
            }
        }
        None
    }

    fn lookup_plain(&mut self, session: &Session, name: &str) -> Result<Value, QError> {
        self.frame_binding(name).unwrap_or_else(|| self.lookup_global(session, name))
    }

    fn lookup_bound_name(&mut self, session: &Session, name: &str) -> Result<Value, QError> {
        if let Some(value) = self.frame_binding(name) { return value; }
        let key = session.qualify(name);
        self.track(&key);
        if self.views.contains_key(&key) { return self.read_view(&key); }
        self.globals.get(&key).cloned().ok_or_else(|| QError::name(name))
    }

    fn lookup_global(&mut self, session: &Session, name: &str) -> Result<Value, QError> {
        // `each`, `over`, `scan` and `prior` are q lambdas.
        if let Some(member) = name.strip_prefix(".q.") {
            self.track(name);
            if let Some(value) = self.globals.get(name) { return Ok(value.clone()); }
            if self.views.contains_key(name) { return self.read_view(name); }
            if let Some(value) = q_member(member) { return Ok(value); }
        }
        if session.mode == Mode::Q && !name.starts_with('.') && let Some(f) = parse::keyword_function(name) {
            return Ok(f);
        }
        let qualified = session.qualify(name);
        if !self.globals.contains_key(&qualified) && !self.views.contains_key(&qualified)
            && let Some(value) = ops::q_helpers::constant(&qualified)
        {
            self.track(&qualified);
            return Ok(value);
        }
        match name {
            ".z.e" => {
                let handle = self.context().handle;
                let status = self.hub.link(handle).and_then(|link| link.peer.tls.as_ref())
                    .or_else(|| self.callback_tls.as_ref().filter(|(h,_)| *h == handle).map(|(_,status)| status));
                return match status {
                    Some(value) => Ok(value.clone()),
                    None => ops::dict(ops::symbols([]), Value::List(Vec::new().into())),
                };
            }
            // This runtime has no installed vendor license record.
            ".z.l" => return Ok(Value::List(Default::default())),
            ".z.K" => return Ok(Value::Float(ops::q_helpers::Q_VERSION)),
            ".z.k" => return Ok(Value::Date(ops::q_helpers::Q_RELEASE_DATE)),
            ".z.X" => return Ok(Value::List(self.launch.raw.clone().into())),
            ".z.x" => return Ok(Value::List(self.launch.script_args.clone().into())),
            ".z.f" => return Ok(Value::Symbol(self.launch.script.unwrap_or_else(|| Sym::new("")))),
            ".z.q" => return Ok(Value::Bool(self.launch.quiet)),
            ".z.H" | ".z.W" => return Ok(self.hub.handles(name == ".z.W")),
            ".z.h" => return Ok(Value::Symbol(Sym::new(&self.host.hostname()))),
            ".z.i" => return Ok(Value::Int(std::process::id() as i32)),
            ".z.c" => return Ok(Value::Int(std::thread::available_parallelism().map_or(1, |n| n.get() as i32))),
            ".z.o" => {
                let os = match (std::env::consts::OS, std::env::consts::ARCH) {
                    ("macos", _) => "m64",
                    ("linux", "aarch64") => "l64arm",
                    ("linux", "x86_64") => "l64",
                    ("windows", "x86_64") => "w64",
                    (os, _) => os,
                };
                return Ok(Value::Symbol(Sym::new(os)));
            }
            ".z.a" => {
                use std::net::IpAddr;
                let address = self.context().peer.map(|s| s.ip()).or_else(|| self.host.resolve_ipv4(&self.host.hostname()).map(IpAddr::V4));
                let bits = match address {
                    Some(IpAddr::V4(v4)) => u32::from(v4),
                    Some(IpAddr::V6(v6)) => v6.to_ipv4_mapped().map_or(0, u32::from),
                    None => 0,
                };
                return Ok(Value::Int(bits as i32));
            }
            ".z.w" => return Ok(Value::Int(self.context().handle)),
            "csv" if !self.globals.contains_key("csv") => return Ok(Value::Char(b',')),
            ".Q.pn" if self.globals.contains_key(".Q.pt") => {
                let mut tables: Vec<Arc<crate::disk::DiskTable>> = self.globals.values()
                    .filter_map(|v| match v { Value::Disk(t) if t.field().is_some() => Some(Arc::clone(t)), _ => None })
                    .collect();
                tables.sort_by(|a, b| a.name.cmp(&b.name));
                return self.partition_counts(&tables);
            }
            ".z.u" => return Ok(Value::Symbol(Sym::new(&self.context().user))),
            ".z.b" => return self.view_dependents(),
            // The running lambda; at the top level there is none.
            ".z.s" => {
                return match self.frames.iter().rev().find_map(|frame| frame.function.clone()) {
                    Some(lambda) => Ok(Value::Lambda(lambda)),
                    None => Err(QError::new(ErrorKind::Nyi)),
                };
            }
            ".Q.prf0" => return Ok(profile::function()),
            // `.Q.gz` is `-35!`, a projection as in q.
            ".Q.gz" => {
                let args = vec![Some(Value::Long(-35)), None];
                return Ok(Value::Projection(Arc::new(crate::value::Projection { function: Value::Function(Builtin::Dict), args })));
            }
            ".z.p" | ".z.P" | ".z.d" | ".z.D" | ".z.t" | ".z.T" | ".z.n" | ".z.N" | ".z.z" | ".z.Z" => {
                let unix = self.host.wall_clock();
                let mut nanos = unix.saturating_sub(Q_EPOCH_NANOS);
                // The upper-case forms are local time.
                if name[3..].bytes().all(|b| b.is_ascii_uppercase()) {
                    let seconds = self.clock_shift(unix.div_euclid(1_000_000_000), true)?;
                    nanos = nanos.checked_add(seconds.checked_mul(1_000_000_000).ok_or_else(ops::domain)?).ok_or_else(ops::domain)?;
                }
                let day = crate::value::NANOS_PER_DAY;
                let (days, of_day) = (nanos.div_euclid(day), nanos.rem_euclid(day));
                return Ok(match &name[3..] {
                    "p" | "P" => Value::Timestamp(nanos),
                    "d" | "D" => Value::Date(days as i32),
                    "t" | "T" => Value::Time((of_day / 1_000_000) as i32),
                    "n" | "N" => Value::Timespan(of_day),
                    _ => Value::Datetime(nanos as f64 / day as f64),
                });
            }
            _ => {}
        }
        if let Some(builtin) = builtin(session.mode, name) {
            return Ok(Value::Function(builtin));
        }
        let Some(key) = self.resolve(session, name) else {
            if (name.starts_with(".h.") || name == ".z.ph") && let Some(v) = ops::markup::binding(name) { return Ok(v); }
            // A namespace reads as a dictionary of its names.
            let candidate = session.qualify(name);
            if let Some(namespace) = self.namespace_dict(&candidate)? {
                self.track(&candidate);
                return Ok(namespace);
            }
            return Err(QError::name(name));
        };
        self.track(&key);
        if self.views.contains_key(&key) {
            return self.read_view(&key);
        }
        Ok(self.globals[&key].clone())
    }

    fn read_view(&mut self, key: &str) -> Result<Value, QError> {
        let view = &self.views[key];
        if let Some(value) = &view.cached {
            return Ok(value.clone());
        }
        /*
         * A view read while it is being computed, directly or through a
         * cycle, reads as its last value: `::` before it has one.
         */
        if self.evaluating.iter().any(|k| k == key) {
            return Ok(Value::Unit);
        }
        let node = view.node.clone();
        let mut session = Session { namespace: view.namespace.clone(), mode: view.mode, ..Session::default() };
        let changes = self.changes;
        self.evaluating.push(key.to_owned());
        self.frames.push(Frame::default());
        let result = self.eval(&mut session, &node);
        self.frames.pop();
        self.evaluating.pop();
        if let Ok(value) = &result
            && self.changes == changes
            && let Some(view) = self.views.get_mut(key)
        {
            view.cached = Some(value.clone());
        }
        result
    }

    fn binding_revision(&self, key: &str) -> Option<u64> {
        self.binding_revs.get(key).copied()
    }

    pub(super) fn bump_binding_rev(&mut self, key: &str) {
        if let Some(rev) = self.binding_revs.get_mut(key) {
            *rev += 1;
        } else {
            self.binding_revs.insert(key.into(), 1);
        }
    }

    /// Note a change to `key`: every view that depends on it, directly or
    /// through other views, recomputes on its next read.
    fn changed(&mut self, key: &str) {
        self.changes += 1;
        self.bump_binding_rev(key);
        if self.views.is_empty() {
            return;
        }
        const SCAN_LIMIT: usize = 3;
        let large = self.views.len() > 32;
        let mut dirty = vec![Cow::Borrowed(key)];
        dirty.extend(
            key.match_indices('.')
                .filter(|(i, _)| *i > 0)
                .map(|(i, _)| Cow::Borrowed(&key[..i])),
        );

        /*
         * The work list doubles as the visited set. A deep namespace
         * can supply enough roots to justify a reverse index immediately.
         */
        if large && dirty.len() > SCAN_LIMIT {
            return invalidate_cascade(&mut self.views, &dirty);
        }
        let mut next = 0;
        while next < dirty.len() {
            let current = dirty[next].clone();
            for (name, view) in &mut self.views {
                if !view.depends_on(current.as_ref()) {
                    continue;
                }
                view.cached = None;
                if dirty.iter().any(|id| id == name) {
                    continue;
                }
                /*
                 * Restart the current scan through the graph. Clearing
                 * a cache twice is safe because no evaluation can intervene.
                 */
                if large && dirty.len() == SCAN_LIMIT {
                    return invalidate_cascade(&mut self.views, &dirty[next..]);
                }
                dirty.push(Cow::Owned(name.clone()));
            }
            next += 1;
        }
    }

    fn check_binding_write(&self) -> Result<(), QError> {
        if self.worker_callback { Err(QError::from_text("noupdate")) } else { Ok(()) }
    }

    /// Publish a variable. A view with the same name is replaced.
    fn bind(&mut self, key: String, value: Value) -> Result<(), QError> {
        self.check_binding_write()?;
        self.check_namespace_path(&key)?;
        self.clear_namespace_children(&key);
        let born = self.born.get(&key).copied();
        self.note_birth(&key);
        let view = self.views.remove(&key);
        let global = self.globals.insert(key.clone(), value);
        self.journal(Undo::Binding { key: key.clone(), global, view: view.map(Box::new), born, upsert: None });
        self.changed(&key);
        Ok(())
    }

    /// Assign a name: a lambda local if the lambda assigns it, else a global.
    fn assign(&mut self, session: &Session, name: &str, value: Value) -> Result<(), QError> {
        if reserved(session.mode, name) {
            return Err(QError::new(ErrorKind::Assign));
        }
        if let Some(frame) = self.frames.last_mut()
            && let Some(syntax) = &frame.lambda
            && syntax.locals.contains(name)
        {
            frame.set_var(name.to_owned(), value);
            return Ok(());
        }
        self.assign_global(session, name, value)
    }

    fn assign_global(&mut self, session: &Session, name: &str, value: Value) -> Result<(), QError> {
        if reserved(session.mode, name) {
            return Err(QError::new(ErrorKind::Assign));
        }
        let key = session.qualify(name);
        self.bind(key, value)?;
        Ok(())
    }

    /// A dotted name needs a namespace at each level: `.a.b.c` cannot be
    /// bound while `.a.b` holds a value.
    fn check_namespace_path(&self, key: &str) -> Result<(), QError> {
        for (pos, _) in key.match_indices('.').filter(|(pos, _)| *pos > 0) {
            let prefix = &key[..pos];
            if self.globals.contains_key(prefix) || self.views.contains_key(prefix) {
                return Err(QError::name(key));
            }
        }
        Ok(())
    }

    /// Rebinding a namespace to a value replaces its contained bindings.
    fn clear_namespace_children(&mut self, key: &str) {
        if self.born.contains_key(key) { return; }
        let prefix = format!("{key}.");
        let children: Vec<_> = self.born.range(prefix.clone()..)
            .take_while(|(name, _)| name.starts_with(&prefix))
            .map(|(name, _)| name.clone()).collect();
        for child in children {
            let global = self.globals.remove(&child);
            let view = self.views.remove(&child);
            let born = self.born.remove(&child);
            self.journal(Undo::Binding { key: child.clone(), global, view: view.map(Box::new), born, upsert: None });
            self.changed(&child);
        }
    }

    fn note_birth(&mut self, key: &str) {
        if !self.globals.contains_key(key) && !self.views.contains_key(key) {
            self.born.insert(key.to_owned(), self.births);
            self.births += 1;
        }
    }

    /// The names directly in a namespace, in the order they were first
    /// bound: for `.` the root names, for `.ns` the names under `.ns.`.
    fn members(&self, namespace: &str) -> Vec<String> {
        let prefix = if namespace == "." { String::new() } else { format!("{namespace}.") };
        let mut first: HashMap<&str, u64> = HashMap::new();
        if namespace == ".q" {
            first.extend(Q_MEMBERS.iter().map(|&name| (name, 0)));
        } else if namespace == ".Q" {
            first.extend(ops::q_helpers::NAMES.iter().enumerate().map(|(i, &name)| (name, i as u64)));
        }
        for (key, &birth) in self.born.range(prefix.clone()..) {
            let Some(rest) = key.strip_prefix(&prefix) else { break };
            let name = rest.split('.').next().unwrap_or(rest);
            if !name.is_empty() {
                let earliest = first.entry(name).or_insert(birth);
                *earliest = (*earliest).min(birth);
            }
        }
        let mut names: Vec<(&str, u64)> = first.into_iter().collect();
        names.sort_by(|a, b| a.1.cmp(&b.1).then(a.0.cmp(b.0)));
        names.into_iter().map(|(name, _)| name.to_owned()).collect()
    }

    /// The dictionary a namespace reads as: `` `.``-led for `.ns`, with a
    /// nested namespace as a nested dictionary; plain names for the root.
    /// `None` when `name` is a value or has nothing under it.
    fn namespace_dict(&mut self, name: &str) -> Result<Option<Value>, QError> {
        let root = name == ".";
        if !root && (self.globals.contains_key(name) || self.views.contains_key(name)) {
            return Ok(None);
        }
        let members = self.members(name);
        if members.is_empty() && !root {
            return Ok(None);
        }
        let (mut keys, mut values) = if root { (Vec::new(), Vec::new()) } else { (vec![Sym::new("")], vec![Value::Unit]) };
        for member in members {
            let key = if root { member.clone() } else { format!("{name}.{member}") };
            let value = if let Some(value) = self.globals.get(&key) {
                value.clone()
            } else if self.views.contains_key(&key) {
                self.read_view(&key)?
            } else {
                if let Some(value) = ops::q_helpers::constant(&key).or_else(|| (name == ".q").then(|| q_member(&member)).flatten()) {
                    keys.push(Sym::from_name_key(&member));
                    values.push(value);
                    continue;
                }
                match self.namespace_dict(&key)? {
                    Some(value) => value,
                    None => continue,
                }
            };
            keys.push(Sym::from_name_key(&member));
            values.push(value);
        }
        let values = if values.is_empty() { Value::List(Vec::new().into()) } else { Value::from_items(values) };
        ops::dict(ops::symbols(keys), values).map(Some)
    }

    /// `` key ` ``: q's namespaces, then those the program made, in the
    /// order they were made.
    fn namespaces(&self) -> Value {
        const BUILT_IN: [&str; 5] = ["q", "Q", "h", "j", "o"];
        let mut first: HashMap<&str, u64> = HashMap::new();
        for key in self.globals.keys().chain(self.views.keys()) {
            if let Some(rest) = key.strip_prefix('.')
                && let Some(name) = rest.split('.').next()
                && !name.is_empty()
                && name != "z"
                && !BUILT_IN.contains(&name)
            {
                let birth = self.born.get(key).copied().unwrap_or(u64::MAX);
                let earliest = first.entry(name).or_insert(birth);
                *earliest = (*earliest).min(birth);
            }
        }
        let mut made: Vec<(&str, u64)> = first.into_iter().collect();
        made.sort_by(|a, b| a.1.cmp(&b.1).then(a.0.cmp(b.0)));
        ops::symbols(BUILT_IN.iter().copied().chain(made.into_iter().map(|(name, _)| name)).map(Sym::from_name_key))
    }

    /// The keys of a namespace without reading its values or running views:
    /// plain names for the root `.`, `` ` ``-led for `.ns`. `None` when `name`
    /// is a value or has nothing under it.
    fn namespace_keys(&self, name: &str) -> Option<Value> {
        let root = name == ".";
        if !root && (self.globals.contains_key(name) || self.views.contains_key(name)) {
            return None;
        }
        let members = self.members(name);
        if members.is_empty() && !root {
            return None;
        }
        let mut keys = Vec::with_capacity(members.len() + usize::from(!root));
        if !root {
            keys.push(Sym::new(""));
        }
        keys.extend(members.iter().map(|m| Sym::from_name_key(m)));
        Some(ops::symbols(keys))
    }

    /// `key` of a symbol: the namespaces, a namespace's names, or the key of
    /// the named value.
    fn key_of_name(&mut self, session: &mut Session, name: Sym) -> Result<Value, QError> {
        if name.is_empty() {
            return Ok(self.namespaces());
        }
        let key = name.name_key();
        let candidate = session.qualify(&key);
        if let Some(keys) = self.namespace_keys(&candidate) {
            self.track(&candidate);
            return Ok(keys);
        }
        match self.lookup_global(session, &key)? {
            Value::Symbol(_) => Err(type_error()),
            value => self.builtin(session, Builtin::Key, vec![value]),
        }
    }

    /// `.z.b`: each name a view reads, with the views that read it.
    fn view_dependents(&self) -> Result<Value, QError> {
        let mut dependents: BTreeMap<&str, Vec<Sym>> = BTreeMap::new();
        for (view, definition) in &self.views {
            for dependency in &definition.dependencies {
                dependents.entry(dependency).or_default().push(Sym::from_name_key(view));
            }
        }
        let keys = ops::symbols(dependents.keys().map(|k| Sym::from_name_key(k)));
        let values: Vec<Value> = dependents.into_values().map(ops::symbols).collect();
        ops::dict(keys, if values.is_empty() { Value::List(Vec::new().into()) } else { Value::List(values.into()) })
    }

    fn define_view(&mut self, session: &Session, name: &str, node: &Node, source: Option<Arc<str>>) -> Result<Value, QError> {
        self.check_binding_write()?;
        if name.starts_with('.') || reserved(session.mode, name) {
            return Err(QError::new(ErrorKind::Assign));
        }
        let key = session.qualify(name);
        self.check_namespace_path(&key)?;
        self.clear_namespace_children(&key);
        let mut dependencies = BTreeSet::new();
        collect_dependencies(node, session, &mut dependencies);
        let born = self.born.get(&key).copied();
        self.note_birth(&key);
        let global = self.globals.remove(&key);
        let view = View { node: ViewSyntax::new(node), source, namespace: session.namespace.clone(), mode: session.mode, dependencies, cached: None };
        let previous = self.views.insert(key.clone(), view);
        self.journal(Undo::Binding { key: key.clone(), global, view: previous.map(Box::new), born, upsert: None });
        self.changed(&key);
        Ok(Value::Unit)
    }

    /// Whether `name` is a local of the running lambda.
    fn is_local(&self, name: &str) -> bool {
        self.frames.last().and_then(|frame| frame.lambda.as_ref()).is_some_and(|syntax| syntax.locals.contains(name))
    }

    /// After a root global is assigned, call `.z.vs` with its name and the
    /// index assigned (`()` for the whole value). Assignments the handler
    /// makes do not call it again.
    fn value_set(&mut self, session: &mut Session, name: &str, index: Value) -> Result<(), QError> {
        let key = session.qualify(name);
        if self.notifying || key.contains('.') {
            return Ok(());
        }
        let Some(handler) = self.globals.get(".z.vs").cloned() else { return Ok(()) };
        self.notifying = true;
        let result = self.apply_value(session, &handler, vec![Value::Symbol(Sym::from_name_key(&key)), index]);
        self.notifying = false;
        result.map(|_| ())
    }

    fn in_lambda(&self) -> bool {
        self.frames.last().is_some_and(|frame| frame.lambda.is_some())
    }

    /// Run `f` with a query's columns in scope.
    fn with_columns<R>(&mut self, columns: Locals, f: impl FnOnce(&mut Self) -> R) -> R {
        if self.frames.is_empty() {
            self.frames.push(Frame::default());
        }
        let saved = self.frames.last_mut().expect("a frame").columns.replace(columns);
        let result = f(self);
        if let Some(frame) = self.frames.last_mut() {
            frame.columns = saved;
        }
        result
    }

    fn eval(&mut self, session: &mut Session, node: &Node) -> Result<Value, QError> {
        if self.profiling() {
            if let Some(frame) = self.frames.last_mut() { frame.instruction = node.span.start; }
            self.poll_profiler();
        }
        check_deadline(self.execution_deadline)?;
        if self.restricted_eval { return self.eval_restricted(session, node); }
        if self.tracing && let Some(frame) = self.frames.last_mut() {
            frame.instruction = node.span.start;
        }
        match &node.expr {
            Expr::Lit(value) => Ok(value.clone()),
            Expr::Name(name) => self.lookup(session, name),
            Expr::BoundName(name) => self.lookup_bound_name(session,name),
            Expr::PatternAssign(p,rhs) => {
                let value = self.eval(session,rhs)?;
                self.bind_pattern(session,p,&value)
            }
            Expr::Assign(name, rhs) => {
                let value = self.eval(session, rhs)?;
                let global = !self.is_local(name);
                self.assign(session, name, value.clone())?;
                if global {
                    self.value_set(session, name, Value::List(Vec::new().into()))?;
                }
                Ok(value)
            }
            /*
             * Inside a lambda, `::` assigns a global rather than defining a view.
             * In a lambda `a::x` assigns the global, or the local `a` when
             * there is one.
             */
            Expr::View(name, definition, _) if self.in_lambda() => {
                let value = self.eval(session, definition)?;
                if let Some(frame) = self.frames.last_mut()
                    && frame.lambda.as_ref().is_some_and(|syntax| syntax.locals.contains(name.as_str()))
                {
                    frame.set_var(name.clone(), value);
                } else {
                    self.assign_global(session, name, value)?;
                    self.value_set(session, name, Value::List(Vec::new().into()))?;
                }
                Ok(Value::Unit)
            }
            Expr::View(name, definition, source) => self.define_view(session, name, definition, source.clone()),
            Expr::Seq(nodes) => {
                let Some((last, preceding)) = nodes.split_last() else { return Ok(Value::Unit) };
                for node in preceding { self.eval(session, node)?; }
                self.eval(session, last)
            }
            // `$[c;a;b]` evaluates only the branch it takes.
            Expr::Apply(callable, args) if args.len() >= 3 && callable.expr == Expr::Lit(Value::Function(Builtin::Cast)) => {
                let mut i = 0;
                while i + 1 < args.len() {
                    if truthy(&self.eval(session, &args[i])?)? {
                        return self.eval(session, &args[i + 1]);
                    }
                    i += 2;
                }
                if i < args.len() { self.eval(session, &args[i]) } else { Ok(Value::Unit) }
            }
            Expr::Apply(callable, args) => {
                // Zero-allocation fast path for `count each string sym_or_enum_vec`.
                if args.len() == 1
                    && !self.restricted_eval
                    && self.debugger.is_none()
                    && !self.profiling()
                    && !self.tracing
                    && let Expr::Derived(Adverb::Each, count_fn) = &callable.expr
                    && matches!(count_fn.expr, Expr::Lit(Value::Function(Builtin::Count)))
                    && let Expr::Apply(str_fn, str_args) = &args[0].expr
                    && str_args.len() == 1
                    && matches!(str_fn.expr, Expr::Lit(Value::Function(Builtin::String)))
                    && !matches!(str_args[0].expr, Expr::Lit(Value::Hole))
                {
                    let inner = self.eval(session, &str_args[0])?;
                    match inner {
                        Value::Vector(Column::Symbols(syms)) if !syms.is_empty() => {
                            let threads = crate::pool::query_threads(self.worker_limit);
                            let lens: Vec<i64> = if threads > 1 && syms.len() >= 65_536 {
                                let parts = crate::pool::map_chunks(syms.len(), 64, 16_384, threads, |r| {
                                    syms[r].iter().map(|s| s.as_bytes().len() as i64).collect::<Vec<i64>>()
                                });
                                let mut out = Vec::with_capacity(syms.len());
                                for p in parts {
                                    out.extend(p);
                                }
                                out
                            } else {
                                syms.iter().map(|s| s.as_bytes().len() as i64).collect()
                            };
                            return Ok(Value::Vector(Column::Longs(lens.into())));
                        }
                        Value::Vector(Column::Enums(domain, ords))
                            if !domain.uses_ordinals() && !ords.is_empty() =>
                        {
                            let dom_lens: Vec<i64> =
                                domain.symbols.iter().map(|s| s.as_bytes().len() as i64).collect();
                            let lens: Vec<i64> = ords
                                .iter()
                                .map(|&o| {
                                    let u = o as u32 as usize;
                                    if u < dom_lens.len() { dom_lens[u] } else { 0 }
                                })
                                .collect();
                            return Ok(Value::Vector(Column::Longs(lens.into())));
                        }
                        other => {
                            let strs = ops::cast::string_digits(&other, session.display.digits())?;
                            return self.derived(session, Adverb::Each, &Value::Function(Builtin::Count), vec![strs]);
                        }
                    }
                }
                /*
                 * q evaluates right to left: arguments before the function.
                 * Capture the left argument's binding and revision at the moment
                 * it is read so a time-only `aj`/`ajf` can detect writes to that
                 * binding while evaluating `args[0]` or `callable`.
                 */
                let mut left_binding = None;
                let mut values = Vec::with_capacity(args.len());
                for (i, arg) in args.iter().enumerate().rev() {
                    let val = self.eval(session, arg)?;
                    if args.len() == 3
                        && i == 1
                        && matches!(val, Value::Table(_) | Value::Dict(_))
                        && let Expr::Name(name) = &arg.expr
                    {
                        left_binding = self.snapshot_left_binding(session, name);
                    }
                    values.push(val);
                }
                values.reverse();
                let callable = self.eval(session, callable)?;
                /*
                 * An argument left out in the source, as in `f[1;]`, makes a
                 * projection instead of a call.
                 */
                let elided = |node: &Node| matches!(node.expr, Expr::Lit(Value::Hole));
                // An index left out selects everything.
                if matches!(callable, Value::Vector(_) | Value::List(_) | Value::Dict(_) | Value::Table(_)) {
                    let values = values.into_iter().map(|v| if matches!(v, Value::Hole) { Value::Unit } else { v }).collect();
                    return self.apply_value(session, &callable, values);
                }
                if args.iter().any(elided) {
                    let args = args.iter().zip(values).map(|(node, v)| (!elided(node)).then_some(v)).collect();
                    return Ok(Value::Projection(Arc::new(Projection { function: callable, args })));
                }
                if args.len() == 3
                    && let Value::Function(func @ (Builtin::Aj | Builtin::Ajf)) = callable
                    && let Some(binding) = left_binding
                {
                    let (result, marked_time) = ops::joins::asof_join(
                        &values[0],
                        &values[1],
                        &values[2],
                        true,
                        func == Builtin::Ajf,
                    )?;
                    if let Some(time_name) = marked_time {
                        self.mark_binding_time_sorted(binding, &time_name)?;
                    }
                    return Ok(result);
                }
                self.apply_value(session, &callable, values)
            }
            Expr::Derived(adverb, function) => Ok(Value::Derived(*adverb, Arc::new(self.eval(session, function)?))),
            Expr::Compose(functions) => {
                let mut values = Vec::with_capacity(functions.len());
                for function in functions.iter().rev() {
                    values.push(self.eval(session, function)?);
                }
                values.reverse();
                if values.iter().any(|v| matches!(v, Value::Hole)) {
                    let args = values.into_iter().map(|v| (!matches!(v, Value::Hole)).then_some(v)).collect();
                    return Ok(Value::Projection(Arc::new(Projection { function: Value::Iterator(Adverb::Each), args })));
                }
                Ok(Value::Composition(Arc::new(values)))
            }
            Expr::Amend(name, indices, op, rhs,force_global) => {
                let value = self.eval(session, rhs)?;
                let mut at = Vec::with_capacity(indices.len());
                for index in indices.iter().rev() {
                    let index = self.eval(session, index)?;
                    at.push(if matches!(index, Value::Hole) { Value::Unit } else { index });
                }
                at.reverse();
                let current = if *force_global { self.lookup_global(session, name) } else { self.lookup(session, name) };
                let current = match current {
                    Ok(value) => value,
                    Err(error) if at.is_empty() && error.kind() == ErrorKind::Name && error.text() == name
                        && ((!force_global && self.is_local(name)) || self.resolve(session, name).is_none()) => {
                        match op {
                            Some(Builtin::Add) => Value::Bool(false),
                            Some(Builtin::Multiply) => Value::Bool(true),
                            Some(Builtin::Join) => Value::List(Vec::new().into()),
                            _ => return Err(error),
                        }
                    }
                    Err(error) => return Err(error),
                };
                let updated = match (op, at.is_empty()) {
                    (Some(Builtin::Join), true) => append_in_place(current, value)?,
                    (Some(op), true) => self.apply_value(session, &Value::Function(*op), vec![current, value])?,
                    _ => {
                        let f = Value::Function(op.unwrap_or(Builtin::Assign));
                        let mut update = |old: Option<Value>, y: Option<Value>| -> Result<Value, QError> {
                            match (&f, old, y) {
                                (Value::Function(Builtin::Assign), _, Some(y)) | (_, None, Some(y)) => Ok(y),
                                (_, Some(old), Some(y)) => self.apply_value(session, &f, vec![old, y]),
                                _ => Err(type_error()),
                            }
                        };
                        ops::index::amend(current, &at, Some(&value), &mut update)?
                    }
                };
                let global = *force_global || !self.is_local(name);
                if *force_global {self.assign_global(session,name,updated)?;} else {self.assign(session, name, updated)?;}
                if global {
                    let index = match at.len() {
                        0 => Value::List(Vec::new().into()),
                        1 => at.pop().expect("one index"),
                        _ => Value::List(at.into()),
                    };
                    self.value_set(session, name, index)?;
                }
                Ok(Value::Unit)
            }
            Expr::Signal(message) => {
                let message = self.eval(session, message)?;
                Err(signal_error(&message))
            }
            Expr::List(items) => {
                let mut values = Vec::with_capacity(items.len());
                for item in items.iter().rev() {
                    values.push(self.eval(session, item)?);
                }
                values.reverse();
                // A list with holes, `(1;;3)`, projects `enlist`.
                if values.iter().any(|v| matches!(v, Value::Hole)) {
                    let args = values.into_iter().map(|v| (!matches!(v, Value::Hole)).then_some(v)).collect();
                    return Ok(Value::Projection(Arc::new(Projection { function: Value::Function(Builtin::Enlist), args })));
                }
                Ok(Value::from_items(values))
            }
            /*
             * `:x` leaves the lambda with `x`: the value travels out as an
             * error that the call catches, and traps pass on.
             */
            Expr::Return(value) => {
                let value = self.eval(session, value)?;
                self.returning = Some(value);
                Err(QError::new(ErrorKind::Return))
            }
            Expr::Control(control, args) => {
                let (test, body) = (&args[0], &args[1..]);
                let run = |db: &mut Self, session: &mut Session| -> Result<(), QError> {
                    check_deadline(db.execution_deadline)?;
                    for node in body {
                        db.eval(session, node)?;
                    }
                    Ok(())
                };
                match control {
                    Control::If => {
                        if truthy(&self.eval(session, test)?)? {
                            run(self, session)?;
                        }
                    }
                    Control::Do => {
                        let times = ops::as_long(&self.eval(session, test)?).ok_or_else(type_error)?;
                        for _ in 0..times {
                            run(self, session)?;
                        }
                    }
                    Control::While => {
                        while truthy(&self.eval(session, test)?)? {
                            run(self, session)?;
                        }
                    }
                }
                Ok(Value::Unit)
            }
            Expr::Table { keys, values } => {
                let mut evaluate_columns = |definitions: &[(String, Node)]| -> Result<Vec<(String, Value)>, QError> {
                    let mut columns = Vec::with_capacity(definitions.len());
                    for (name, node) in definitions.iter().rev() {
                        columns.push((name.clone(), self.eval(session, node)?));
                    }
                    columns.reverse();
                    Ok(columns)
                };
                // Keys alone are a dictionary: `([a:1;b:2])`.
                if values.is_empty() {
                    let (names, items): (Vec<_>, Vec<_>) = evaluate_columns(keys)?.into_iter()
                        .map(|(name, value)| (Sym::from_name_key(&name), value)).unzip();
                    let names = Value::Vector(Column::Symbols(names.into()));
                    let values = if items.is_empty() { Value::List(Vec::new().into()) } else { Value::from_items(items) };
                    return Ok(Value::Dict(Arc::new(Dict::new(names, values).map_err(QError::from_text)?)));
                }
                let values = build_table(evaluate_columns(values)?)?;
                if keys.is_empty() {
                    return Ok(Value::Table(Arc::new(values)));
                }
                let keys = build_table(evaluate_columns(keys)?)?;
                if keys.row_count() != values.row_count() {
                    return Err(QError::new(ErrorKind::Length));
                }
                let dict = Dict::new(Value::Table(Arc::new(keys)), Value::Table(Arc::new(values))).map_err(QError::from_text)?;
                Ok(Value::Dict(Arc::new(dict)))
            }
            Expr::Query(query) => self.query(session, query),
            Expr::Lambda(syntax) => Ok(Value::Lambda(Arc::new(Lambda {
                syntax: Arc::clone(syntax),
                namespace: session.namespace.clone(),
            }))),
        }
    }

    /// Record which local or global binding `name` resolved to, along with its
    /// current write revision, so `mark_binding_time_sorted` can skip updating
    /// if a later argument or callable expression writes to that binding.
    fn snapshot_left_binding(&self, session: &Session, name: &str) -> Option<LeftBinding> {
        if let Some(frame) = self.frames.last() {
            if frame.columns.as_ref().is_some_and(|c| c.contains_key(name)) {
                return None;
            }
            if frame.lambda.as_ref().is_some_and(|syntax| syntax.locals.contains(name)) {
                let rev = frame.var_revs.get(name).copied().unwrap_or(0);
                return Some(LeftBinding::Local {
                    frame_depth: self.frames.len(),
                    name: name.to_owned(),
                    rev,
                });
            }
        }
        let key = self.resolve(session, name)?;
        if self.views.contains_key(&key) {
            return None;
        }
        let rev = self.binding_revision(&key).unwrap_or(0);
        Some(LeftBinding::Global { key, rev })
    }

    /// Promote `time_name` to `Attr::Sorted` on `binding` after a successful
    /// time-only `aj`/`ajf`, only when nothing wrote to that binding between
    /// reading the left argument and executing the join.
    fn mark_binding_time_sorted(&mut self, binding: LeftBinding, time_name: &str) -> Result<(), QError> {
        match binding {
            LeftBinding::Local { frame_depth, name, rev } => {
                if self.frames.len() != frame_depth {
                    return Ok(());
                }
                if let Some(frame) = self.frames.last_mut()
                    && frame.var_revs.get(&name).copied().unwrap_or(0) == rev
                    && let Some(current) = frame.vars.get(&name)
                    && let Some(updated) = table_with_sorted_col(current, time_name)
                {
                    frame.set_var(name, updated);
                }
            }
            LeftBinding::Global { key, rev } => {
                if self.binding_revision(&key).unwrap_or(0) != rev {
                    return Ok(());
                }
                if self.views.contains_key(&key) {
                    return Ok(());
                }
                if let Some(current) = self.globals.get(&key)
                    && let Some(updated) = table_with_sorted_col(current, time_name)
                {
                    self.bind(key, updated)?;
                }
            }
        }
        Ok(())
    }

    fn builtin(&mut self, session: &mut Session, builtin: Builtin, mut args: Vec<Value>) -> Result<Value, QError> {
        use Builtin as B;
        match (builtin, args.len()) {
            (B::Enlist, 0) => Ok(ops::list::enlist(vec![Value::Unit])),
            (B::Enlist, _) => Ok(ops::list::enlist(args)),
            (B::At | B::Dot, 3 | 4) => self.amend_or_trap(session, builtin, args),
            (B::Find, 3) => ops::order::vector_cond(&args[0], &args[1], &args[2]),
            (B::Find, 4..=6) => self.functional_select(session, args),
            (B::Dict, 4) => self.functional_modify(session, args),
            (B::Dict, 3) => Err(QError::new(ErrorKind::Rank)),
            (B::Fby, 2) => {
                let right = args.pop().unwrap();
                let left = args.pop().unwrap();
                self.eval_fby(session, left, right)
            }
            (B::QW, 1) => {
                let keys = ops::symbols(["used","heap","peak","wmax","mmap","mphy","syms","symw"].map(Sym::new));
                let values = crate::memory::workspace().into_iter().chain(Sym::stats()).collect();
                ops::dict(keys, Value::Vector(Column::Longs(values)))
            }
            (B::Dict, 2) if matches!(args[0], Value::Long(-10)) => {
                let code = match &args[1] {
                    Value::Char(byte) => i64::from(*byte),
                    value => ops::as_long(value).ok_or_else(type_error)?,
                };
                /*
                 * All modern named domains share slot 20. Legacy slots are
                 * vacant in an engine instance that creates only named domains.
                 */
                Ok(Value::Bool(code != 20 || !self.named_enum_used))
            }
            (B::Dict, 2) if matches!(args[0], Value::Long(-16)) => Ok(Value::Int(args[1].ref_count())),
            (B::Dict, 2) if matches!(args[0], Value::Long(-20)) => Ok(Value::Long(crate::memory::collect())),
            (B::Dict, 2) if matches!(args[0], Value::Long(-23)) => {
                let value = args.pop().expect("right argument");
                value.touch_mapped();
                Ok(value)
            }
            // All engine values currently use the ordinary memory domain.
            (B::Dict, 2) if matches!(args[0], Value::Long(-120)) => Ok(Value::Long(0)),
            (B::QGc, 1) => Ok(Value::Long(crate::memory::collect())),
            (B::QTs, 2) => {
                let args_list = args.pop().unwrap();
                let start = self.host.monotonic();
                let initial = crate::memory::used();
                let result = self.dot(session, args.pop().unwrap(), args_list)?;
                let elapsed = self.host.monotonic().saturating_sub(start).as_millis() as i64;
                let delta = crate::memory::used().zip(initial).map_or(i64::MIN, |(after,before)| after-before);
                let stats = Value::Vector(Column::Longs(vec![elapsed,delta].into()));
                Ok(Value::List(vec![stats,result].into()))
            }
            (B::QOpt, 1) => {
                let (options, positional) = ops::q_helpers::command_options(&args[0])?;
                self.bind(".Q.x".into(), positional)?;
                Ok(options)
            }
            (B::QDef, 2) => ops::q_helpers::command_defaults(&args[0], &args[1]),
            (B::QFu, 2) => {
                let input = args.pop().unwrap();
                let function = &args[0];
                if !matches!(input, Value::Vector(_) | Value::List(_)) {
                    return self.apply_value(session, function, vec![input]);
                }
                if let Some((keys, inverse)) = ops::order::symbol_inverse(&input) {
                    let result = self.apply_value(session, function, vec![keys])?;
                    return self.at(session, result, inverse);
                }
                let Value::Dict(groups) = ops::order::group(&input)? else { unreachable!() };
                let result = self.apply_value(session, function, vec![groups.keys().clone()])?;
                let mut inverse = vec![0i64; input.count()];
                let Value::List(positions) = groups.values() else { unreachable!() };
                for (i, members) in positions.iter().enumerate() {
                    let Value::Vector(Column::Longs(rows)) = members else { unreachable!() };
                    for &row in rows.iter() { inverse[row as usize] = i as i64; }
                }
                self.at(session, result, Value::Vector(Column::Longs(inverse.into())))
            }
            (B::QFc, 2) => {
                let input = args.pop().unwrap();
                let function = &args[0];
                let width = self.workers.min(input.count());
                if width < 2 || !crate::bytecode::simple(&input) || !matches!(&input, Value::Vector(_))
                    || self.debugger.is_some() || !matches!(function, Value::Lambda(f) if f.rank()==1 && f.syntax.program.is_some()) {
                    return self.apply_value(session, function, vec![input]);
                }
                let Value::Vector(column) = &input else { unreachable!("simple vector") };
                let n = column.len();
                let chunk = n.div_ceil(width);
                let mut parts = Vec::with_capacity(width);
                for start in (0..n).step_by(chunk) {
                    let end = start.saturating_add(chunk).min(n);
                    parts.push(Value::Vector(column.simple_chunk(start..end)));
                }
                let result = self.parallel_each(session, function, vec![Value::List(parts.into())])?;
                ops::list::raze(&result)
            }
            (B::QFf, 2) => ops::tables::append_null_columns(&args[0], &args[1]),
            (B::QFt, 2) => {
                let key_count = |v: &Value| match v {
                    Value::Dict(d) if d.is_keyed_table() => match d.keys() {
                        Value::Table(t) => Some(t.columns().len()), _ => unreachable!(),
                    },
                    Value::Table(_) => Some(0),
                    _ => None,
                };
                let original = key_count(&args[1]).ok_or_else(type_error)?;
                let input = args[1].key_columns(0)?;
                let output = self.apply_value(session,&args[0],vec![input])?;
                let keys = key_count(&output).ok_or_else(type_error)?;
                if keys >= original { Ok(output) } else { output.key_columns(0)?.key_columns(original as i64) }
            }
            (B::QView, 1) => self.partition_view(&args[0]),
            (B::QPar, 3) => {
                self.check_file_access()?;
                let root = files::file_path(&args[0])?;
                let Value::Symbol(name) = args[2] else { return Err(type_error()); };
                Ok(files::file_symbol(&self.partition_target(&root, &args[1], name)?, false))
            }
            (B::QDd, 2) => ops::q_helpers::path(&args[0], &args[1..]),
            (B::QBtoa | B::QAtob, 1) => ops::q_helpers::base64(&args[0], builtin == B::QBtoa),
            (B::QX10 | B::QJ10 | B::QX12 | B::QJ12, 1) => ops::q_helpers::identifier(
                &args[0], matches!(builtin, B::QX10 | B::QJ10), matches!(builtin, B::QX10 | B::QX12)),
            (B::Getenv, 1) | (B::Setenv, 2) => self.environment_variable(&args),
            (B::QTy, 1) => Ok(ops::q_helpers::ty(&args[0])),
            (B::QId, 1) => ops::q_helpers::id(&args[0]),
            (B::QF, 2) => ops::q_helpers::fixed(None, &args[0], &args[1]),
            (B::QFmt, 3) => ops::q_helpers::fixed(Some(&args[0]), &args[1], &args[2]),
            (B::Ww, 5) => {
                let bounds = ops::joins::WindowBounds::offsets(&args[0])?;
                ops::joins::window_join(&args[1], &args[2], &args[3], &args[4], bounds, |f, a| {
                    self.apply_value(session, f, a)
                })
            }
            (B::QAjf0, 5) => ops::joins::asof_table_helper(&args),
            (B::Ej, 3) => ops::joins::equi_join(&args[0], &args[1], &args[2]),
            (B::Aj | B::Aj0 | B::Ajf | B::Ajf0, 3) | (B::Wj | B::Wj1, 4) => {
                let window = matches!(builtin, B::Wj | B::Wj1);
                let target = &args[if window { 2 } else { 1 }];
                let left = match target {
                    Value::Symbol(name) => self.lookup_global(session, &name.name_key())?,
                    value => value.clone(),
                };
                let result = if window {
                    let bounds = if builtin == B::Wj { ops::joins::WindowBounds::Offsets(0, 1) } else { ops::joins::WindowBounds::Inclusive };
                    ops::joins::window_join(&args[0], &args[1], &left, &args[3], bounds, |f, a| {
                        self.apply_value(session, f, a)
                    })?
                } else {
                    ops::joins::asof_join(&args[0], &left, &args[2], matches!(builtin, B::Aj | B::Ajf),
                        matches!(builtin, B::Ajf | B::Ajf0))?.0
                };
                if let Value::Symbol(name) = target {
                    self.assign_global(session, &name.name_key(), result)?;
                    Ok(target.clone())
                } else {
                    Ok(result)
                }
            }
            (B::At, 2) => {
                let y = args.pop().unwrap();
                let x = args.pop().unwrap();
                self.at(session, x, y)
            }
            (B::Dot, 2) => {
                let y = args.pop().unwrap();
                let x = args.pop().unwrap();
                self.dot(session, x, y)
            }
            (B::Find, 2) if ops::as_long(&args[0]).is_some()
                && matches!(&args[1], Value::Symbol(name) if name.as_bytes().first().is_some_and(|&b| b >= b'9')) => {
                let Value::Symbol(name) = args[1] else { unreachable!() };
                let population = self.lookup_global(session, &name.name_key())?;
                let count = population.list_count().ok_or_else(type_error)?;
                let bound = i32::try_from(count).map_err(|_| ops::limit())?;
                let domain = match population {
                    Value::Vector(ref c) if !matches!(c, Column::Symbols(_)) => {
                        Arc::new(crate::Domain::ordinals(Sym::from_name_key(&session.qualify(&name.name_key()))))
                    }
                    value => Self::enum_domain(session, name, value)?,
                };
                if count == 0 && !matches!(ops::as_long(&args[0]), Some(0 | i64::MIN)) {
                    return Err(QError::new(ErrorKind::Length));
                }
                let draws = ops::order::roll(&mut self.random, &args[0], &Value::Long(i64::from(bound)))?;
                let Value::Vector(Column::Longs(indices)) = draws else { unreachable!() };
                self.named_enum_used = true;
                Ok(Value::Vector(Column::Enums(domain, indices.iter().map(|&i| i as i32).collect())))
            }
            (B::Find, 2) if ops::as_long(&args[0]).is_some() && !matches!(args[1], Value::Dict(_)) => {
                ops::order::roll(&mut self.random, &args[0], &args[1])
            }
            (B::Count, 2) => Err(QError::new(ErrorKind::Nyi)),
            (B::Count, 1) => match &args[0] {
                Value::Disk(table) => {
                    let table = Arc::clone(table);
                    Ok(Value::Long(self.disk_rows(&table)? as i64))
                }
                value => Ok(Value::Long(value.count() as i64)),
            },
            (B::Get | B::Value, 1) => {
                let value = args.pop().unwrap();
                self.value_of(session, value)
            }
            (B::Set, 2) => {
                let value = args.pop().unwrap();
                let target = match args.pop().unwrap() {
                    Value::Symbol(target) => target,
                    /*
                     * `` (`:file;17;2;6) set x ``, or for a splayed table
                     * `` (`:dir/;`a`b!(..;..)) set t ``.
                     */
                    Value::List(items) => {
                        let (target, encoding) = files::encoding_target(&items)?;
                        let path = files::file_path(&Value::Symbol(target))?;
                        self.save_file_with(&path, &value, &encoding)?;
                        return Ok(Value::Symbol(target));
                    }
                    _ => return Err(type_error()),
                };
                if target.starts_with_byte(b':') {
                    let path = files::file_path(&Value::Symbol(target))?;
                    self.save_file(&path, &value)?;
                } else {
                    self.assign_global(session, &target.name_key(), value)?;
                }
                Ok(Value::Symbol(target))
            }
            (B::Insert, 2) => {
                let row = args.pop().unwrap();
                let Value::Symbol(name) = args.pop().unwrap() else { return Err(type_error()) };
                self.insert(session, &name.name_key(), row)
            }
            (B::Exit, 1) => {
                let code = match args[0] {
                    Value::Long(n) => i32::try_from(n).map_err(|_| domain())?,
                    Value::Int(n) => n,
                    _ => return Err(type_error()),
                };
                self.exit(code)
            }
            (B::Hopen, 1) => match &args[0] {
                Value::Symbol(s) if s.as_bytes().starts_with(b":fifo://") => {
                    let path = files::path_from_bytes(&s.as_bytes()[8..])?;
                    self.open_file_handle(&path, true)
                }
                Value::Symbol(s) if is_file_target(s.as_bytes()) => {
                    let path = files::file_path(&args[0])?;
                    self.open_file_handle(&path, false)
                }
                target => self.hopen(target),
            },
            (B::Read0, 1) => self.read0(&args[0]),
            (B::Read1, 1) => self.read1(&args[0]),
            (B::Dict, 2) if ops::as_long(&args[0]) == Some(-7) => self.hcount(&args[1]),
            (B::Hcount, 1) => self.hcount(&args[0]),
            (B::Hdel, 1) => self.hdel(&args[0]),
            (B::Rsave | B::Rload, 1) => self.splayed_global(session,builtin,None,&args[0]),
            (B::Dsave, 2) => self.splayed_global(session,builtin,Some(&args[0]),&args[1]),
            (B::QTrp, 3) => {
                let previous = std::mem::replace(&mut self.tracing, true);
                let result = self.apply_value(session, &args[0], vec![args[1].clone()]);
                self.tracing = previous;
                match result {
                    Ok(value) => Ok(value),
                    Err(error) if error.kind() == ErrorKind::Return => Err(error),
                    Err(error) => {
                        let chars = |s: &str| Value::Vector(Column::Chars(s.as_bytes().to_vec().into()));
                        let frames = error.calls.iter().map(|(function, position)| {
                            let position = Value::Long(*position as i64);
                            let location = Value::List(vec![Value::List(Vec::new().into()), chars(""), Value::Long(0), chars(function.source())].into());
                            let call = Value::List(vec![Value::Lambda(Arc::clone(function)), position.clone()].into());
                            Value::List(vec![call, location, position].into())
                        }).collect::<Vec<_>>();
                        self.apply_value(session, &args[2], vec![chars(error.text()), Value::List(frames.into())])
                    }
                }
            }
            (B::QBt, 1) => {
                let mut trace = String::new();
                for (i, frame) in self.frames.iter().enumerate().rev() {
                    let Some(function) = &frame.lambda else { continue; };
                    let pos = frame.instruction.saturating_sub(function.origin);
                    trace.push_str(&trace_line(i, &function.source, pos));
                    trace.push('\n');
                }
                self.host.write(crate::host::Stream::Stdout, trace.as_bytes()).map_err(|e| QError::os(&e))?;
                Ok(Value::Unit)
            }
            (B::QSbt, 1) => {
                let Value::List(frames) = &args[0] else {return Err(type_error());};
                if frames.is_empty() { return Ok(args.pop().expect("trace argument")); }
                let mut lines = Vec::new();
                for (i,frame) in frames.iter().enumerate() {
                    let location = frame.item(1).and_then(|loc| loc.item(3)).ok_or_else(type_error)?;
                    let position = frame.item(2).and_then(|v| ops::as_long(&v)).ok_or_else(type_error)?;
                    let source = text_of(&location)?;
                    let pos = usize::try_from(position).map_err(|_| type_error())?.min(source.len());
                    lines.push(trace_line(i, &source, pos));
                }
                Ok(Value::Vector(Column::Chars(lines.join("\n").into_bytes().into())))
            }
            (B::QFs, 2) => self.file_line_chunks(session,&args[0],&args[1],131000),
            (B::QLo, 3) => {
                let Value::Symbol(name) = args[0] else { return Err(type_error()); };
                let bytes = name.as_bytes();
                let path = files::path_from_bytes(bytes.strip_prefix(b":").unwrap_or(bytes))?;
                let flag = |v: &Value| match ops::as_long(v) {
                    Some(0) => Ok(false), Some(1) => Ok(true), Some(_) => Err(domain()), None => Err(type_error()),
                };
                self.load_database_directory(session, &path, flag(&args[1])?, flag(&args[2])?)?;
                Ok(Value::Unit)
            }
            (B::QFk, 1) => {
                let key = match &args[0] {
                    Value::Vector(Column::Enums(d, _)) if self.foreign_target(d.name).is_some() => d.name,
                    _ => Sym::new(""),
                };
                Ok(Value::Symbol(key))
            }
            (B::QFpn, 3) => self.pipe_line_chunks(session, &args[0], &args[1], ops::as_long(&args[2]).ok_or_else(type_error)?),
            (B::QFsn, 3) => self.file_line_chunks(session,&args[0],&args[1],ops::as_long(&args[2]).ok_or_else(type_error)?),
            (B::TwoColon, 2) => {
                self.check_file_access()?;
                let mut file=files::file_path(&args[0])?;
                let Value::List(spec)=&args[1] else {return Err(type_error());};
                let [Value::Symbol(sym),n]=&spec[..] else {return Err(type_error());};
                let arity=ops::as_long(n).and_then(|n|usize::try_from(n).ok()).ok_or_else(type_error)?;
                if file.extension().is_none(){file.set_extension("so");}
                let path=file.canonicalize().map_err(|e|files::os_error_path(&file,&e))?;
                self.extensions.get(&(path,sym.to_string(),arity)).cloned().ok_or_else(||QError::new(ErrorKind::Access))
            }
            (B::Save, 1) => self.save_global(session, &args[0]),
            (B::Load, 1) => self.load_global(session, &args[0]),
            (B::Key, 1) if matches!(&args[0], Value::Symbol(s) if s.starts_with_byte(b':')) => self.key_path(&args[0]),
            (B::Key, 1) if matches!(&args[0], Value::Symbol(_)) => {
                let Value::Symbol(name) = args[0] else { unreachable!() };
                self.key_of_name(session, name)
            }
            (B::View, 1) => {
                let Value::Symbol(name) = args[0] else { return Err(type_error()) };
                let name = name.name_key();
                let view = self.views.get(&session.qualify(&name)).ok_or_else(|| QError::name(&name))?;
                let text = view.source.as_deref().ok_or_else(|| QError::new(ErrorKind::Nyi))?;
                Ok(Value::Vector(Column::Chars(text.as_bytes().to_vec().into())))
            }
            (B::Views, 1) => Ok(self.view_names(&Session::default(), false)),
            (B::QDsftg, 5) => self.import_partition_records(session, &args),
            (B::QMap, 1) if args[0] == Value::Unit => self.map_partitions(),
            (B::QBv | B::QBvi, 1) => self.build_partition_prototypes(&args[0], builtin == B::QBvi),
            (B::QCn, 1) | (B::QInd, 2) => {
                let Value::Disk(table) = &args[0] else { return Err(QError::from_text("pn")); };
                if table.field().is_none() { return Err(QError::from_text("pn")); }
                if builtin == B::QCn { self.table_partition_counts(table) } else { self.partition_index(table, &args[1]) }
            }
            (B::QAddr, 1) => {
                let Value::Symbol(name) = &args[0] else { return Err(type_error()); };
                let ip = std::str::from_utf8(name.as_bytes()).ok().and_then(|n| self.host.resolve_ipv4(n));
                Ok(Value::Int(ip.map_or(-1, |ip| u32::from(ip) as i32)))
            }
            (B::UrlHost, 1) => ops::text::url_host(&args[0]),
            (B::QHost, 1) => {
                let Value::Int(bits) = args[0] else { return Err(type_error()); };
                let ip = std::net::Ipv4Addr::from(bits as u32);
                Ok(Value::Symbol(Sym::new(&self.host.reverse_ipv4(ip).unwrap_or_default())))
            }
            (B::Dict, 2) if matches!(ops::as_long(&args[0]), Some(-12 | -13)) => {
                let op = if ops::as_long(&args[0]) == Some(-12) { B::QHost } else { B::QAddr };
                self.builtin(session, op, vec![args.pop().expect("two arguments")])
            }
            (B::Hsym, 1) => hsym(&args[0]),
            (B::QEn | B::QEns, _) => {
                let domain = if builtin == B::QEns {
                    let Value::Symbol(name) = args.pop().unwrap() else { return Err(type_error()) };
                    name.name_key().into_owned()
                } else {
                    "sym".to_owned()
                };
                let table = args.pop().unwrap();
                let root = files::file_path(&args[0])?;
                let table = self.materialize(session, table)?;
                self.enumerate_table(session, &root, &domain, &table)
            }
            (B::QHdpf, 4) => {
                let root = files::file_path(&args[1])?;
                let Value::Symbol(field) = args[3] else { return Err(type_error()) };
                self.rollover_tables(&args[0], &root, &args[2], field)
            }
            (B::QDpft | B::QDpfts | B::QDpt | B::QDpts, _) => {
                let domain = match builtin {
                    B::QDpfts | B::QDpts => match args.pop().unwrap() { Value::Symbol(s) => s.name_key().into_owned(), _ => return Err(type_error()) },
                    _ => "sym".to_owned(),
                };
                let Value::Symbol(name) = args.pop().unwrap() else { return Err(type_error()) };
                let field = match builtin {
                    B::QDpft | B::QDpfts => match args.pop().unwrap() { Value::Symbol(s) => Some(s), _ => return Err(type_error()) },
                    _ => None,
                };
                let partition = args.pop().unwrap();
                let root = files::file_path(&args[0])?;
                let target = self.write_partition(session, &root, &partition, field, name, &domain)?;
                Ok(if field.is_some() { Value::Symbol(name) } else { files::file_symbol(&target, false) })
            }
            (B::QChk, 1) => {
                let root = files::file_path(&args[0])?;
                self.check_partitions(&root)
            }
            (B::QQp, 1) => Ok(match &args[0] {
                Value::Disk(t) => Value::Bool(t.field().is_some()), _ => Value::Long(0),
            }),
            (B::QQt, 1) => Ok(Value::Bool(matches!(&args[0], Value::Table(_) | Value::Disk(_))
                || matches!(&args[0], Value::Dict(d) if d.is_keyed_table()))),
            (B::QTableValue, 1) => match &args[0] {
                Value::Symbol(s) if s.starts_with_byte(b':') => self.load_file(&files::file_path(&args[0])?),
                Value::Symbol(s) => self.lookup_global(session, &s.name_key()),
                value => Ok(value.clone()),
            },
            (B::QTableDict, 1) => {
                if let Value::Disk(t) = &args[0] && t.field().is_some() { return self.partition_column_dict(t); }
                let value = self.materialize(session, args.pop().unwrap())?;
                let table = ops::list::make_dict(&Value::Long(0), &value)?;
                ops::list::flip(&table)
            }
            (B::Tables, 1) => {
                let mut names: Vec<String> = self.globals.iter()
                    .filter(|(k, v)| !k.contains('.') && matches!(v, Value::Table(_) | Value::Disk(_)) || matches!(v, Value::Dict(d) if d.is_keyed_table()) && !k.contains('.'))
                    .map(|(k, _)| k.clone())
                    .collect();
                names.sort();
                Ok(ops::symbols(names.iter().map(|n| Sym::from_name_key(n))))
            }
            (B::Upsert, 2) => {
                let rows = self.materialize(session, args.pop().unwrap())?;
                let target = args.pop().unwrap();
                match &target {
                    Value::Symbol(path) if path.starts_with_byte(b':') => {
                        let dir = files::file_path(&target)?;
                        self.check_file_access()?;
                        self.append_splayed(&files::trim_trailing_slashes(&dir), &rows)?;
                        Ok(target)
                    }
                    Value::Symbol(name) => {
                        self.upsert_named(session, &name.name_key(), rows)?;
                        Ok(target)
                    }
                    table => ops::tables::upsert(table, rows),
                }
            }
            (B::Cols, 1) if matches!(args[0], Value::Disk(_)) => {
                let Value::Disk(table) = &args[0] else { unreachable!() };
                Ok(ops::symbols(table.schema().iter().map(|n| Sym::from_name_key(n))))
            }
            (B::ZeroColon | B::OneColon, 2) if matches!(&args[0], Value::Symbol(s) if s.starts_with_byte(b':')) => {
                self.write_file(&args[0], &args[1], builtin == B::ZeroColon)
            }
            (B::ZeroColon, 2) if matches!(&args[0], Value::Char(_) | Value::Vector(Column::Chars(_))) && matches!(&args[1], Value::Table(_) | Value::Dict(_)) => {
                ops::tables::prepare_text(&args[0], &args[1])
            }
            (B::OneColon, 2) => self.read_binary_records(&args[0], &args[1]),
            (B::ZeroColon, 2) => self.read_text_records(&args[0], &args[1]),
            (B::Ssr, 3) => {
                let replacement = args.pop().unwrap();
                let pattern = args.pop().unwrap();
                let text = match args.pop().unwrap() {
                    Value::Vector(Column::Chars(text)) => text,
                    Value::List(items) if items.is_empty() => Default::default(),
                    _ => return Err(type_error()),
                };
                let pattern = ops::text::text_of(&pattern).ok_or_else(type_error)?;
                if let Some(with) = ops::text::text_of(&replacement) {
                    return ops::text::replace(&text, pattern, with);
                }
                let found = ops::text::search(&text, pattern)?;
                let mut out = Vec::with_capacity(text.len());
                let mut at = 0;
                for (start, width) in found {
                    out.extend_from_slice(&text[at..start]);
                    let matched = Value::Vector(Column::Chars(text[start..start + width].to_vec().into()));
                    let with = self.apply_value(session, &replacement, vec![matched])?;
                    out.extend_from_slice(ops::text::text_of(&with).ok_or_else(type_error)?);
                    at = start + width;
                }
                out.extend_from_slice(&text[at..]);
                Ok(Value::Vector(Column::Chars(out.into())))
            }
            // `-4!` tokens, `-5!` parse and `-6!` eval.
            (B::Dict, 2) if matches!(ops::as_long(&args[0]), Some(-6..=-4)) && !matches!(args[0], Value::Bool(_)) => {
                let x = args.pop().unwrap();
                match ops::as_long(&args[0]) {
                    Some(-4) => {
                        let Value::Vector(Column::Chars(bytes)) = &x else { return Err(type_error()) };
                        let source = String::from_utf8_lossy(bytes).into_owned();
                        let tokens = parse::tokens(&source)?;
                        Ok(Value::List(tokens.iter().map(|span| Value::Vector(Column::Chars(source.as_bytes()[span.start..span.end].to_vec().into()))).collect()))
                    }
                    Some(-5) => self.parse_text(session, &x),
                    _ => self.builtin(session, B::Eval, vec![x]),
                }
            }
            (B::Parse, 1) => self.parse_text(session, &args[0]),
            // `eval`: evaluate a parse tree.
            (B::Reval, 1) => self.reval(session, &args[0]),
            (B::Dict, 2) if ops::as_long(&args[0]) == Some(-24) => self.reval(session, &args[1]),
            (B::Eval, 1) => {
                let node = parse::from_tree(&args[0])?;
                self.eval(session, &node)
            }
            (B::QS, 1) => {
                let mut text = crate::value::render(&args[0], &session.display);
                if !text.is_empty() { text.push('\n'); }
                Ok(Value::Vector(Column::Chars(text.into_bytes().into())))
            }
            (B::Ltime | B::Gtime, 1) => self.convert_clock(&args[0], builtin == B::Ltime),
            (B::String, 1) => ops::cast::string_digits(&args[0], session.display.digits()),
            (B::HtmlPre | B::HtmlXmp | B::HtmlText, 1) => ops::markup::block(&args[0], builtin),
            (B::HtmlLinks, 1) => ops::markup::links(&args[0]),
            (B::HtmlDocument, 1) => self.write_marqdown(&args[0]),
            (B::HtmlTablePage, 2) => self.web_table_page(session, &args[0], &args[1]),
            (B::ExcelSheets, 1) => ops::markup::excel_sheets(&args[0]),
            (B::XmlTable | B::ExcelTable, 1) => ops::markup::table_xml(&args[0], builtin == B::ExcelTable),
            (B::HtmlEscape | B::XmlEscape, 1) => ops::markup::escape(&args[0], builtin == B::XmlEscape),
            (B::UrlMap, 1) => ops::markup::url_map(&args[0]),
            (B::UrlEncode | B::UrlDecode, 1) => ops::markup::url(&args[0], builtin == B::UrlDecode),
            (B::HttpGet, 1) => ops::markup::http_request(&args[0], None),
            (B::HttpPost, 3) => ops::markup::http_request(&args[0], Some((&args[1], &args[2]))),
            (B::HttpResponse, 3) => ops::markup::response(&args[0], &args[1], &args[2]),
            (B::JsonEncode, 1) => ops::json::encode(&args[0], session.display.digits(), false),
            (B::JsonOptions, 1) => ops::json::with_options(&args[0], session.display.digits()),
            (B::JsonDecode, 1) => ops::json::decode(&args[0]),
            (B::Dict, 2) if matches!(ops::as_long(&args[0]), Some(-1 | -2 | -15 | -27 | -33)) => {
                let x = &args[1];
                match ops::as_long(&args[0]) {
                    Some(-1) => hsym(x),
                    Some(-2) => ops::monad(B::Attr, x),
                    Some(-15) => ops::monad(B::Md5, x),
                    Some(-33) => ops::monad(B::QSha1, x),
                    _ => ops::q_helpers::format_pair(x),
                }
            }
            (B::Dict, 2) if ops::as_long(&args[0]) == Some(-26) => crate::tls::settings().map_err(|e| QError::os(&e)),
            (B::Dict, 2) if ops::as_long(&args[0]) == Some(-25) => self.hub.broadcast(&args[1]),
            (B::Dict, 2) if ops::as_long(&args[0]) == Some(-39) => script_tree(&args[1]),
            (B::Dict, 2) if ops::as_long(&args[0]) == Some(-14) => ops::text::csv_field(&args[1]),
            (B::Dict, 2) if ops::as_long(&args[0]) == Some(-38) => self.hub.socket_table(&args[1]),
            (B::Dict, 2) if ops::as_long(&args[0]) == Some(-30) => self.defer_reply(&args[1]),
            (B::Dict, 2) if matches!(args[0], Value::Long(-32 | -44)) => {
                ops::q_helpers::base64(&args[1], matches!(args[0], Value::Long(-32)))
            }
            (B::Dict, 2) if ops::as_long(&args[0]) == Some(-29) => ops::json::decode(&args[1]),
            (B::Dict, 2) if ops::as_long(&args[0]) == Some(-31) => ops::json::with_options(&args[1], session.display.digits()),
            (B::QS1, 1) => Ok(Value::Vector(Column::Chars(self.enum_source(session, &args[0]).into_bytes().into()))),
            (B::Dict, 2) if ops::as_long(&args[0]) == Some(-3) && !matches!(args[0], Value::Bool(_)) => {
                Ok(Value::Vector(Column::Chars(self.enum_source(session, &args[1]).into_bytes().into())))
            }
            (B::Show, 1) => {
                let mut text = crate::value::render(&args[0], &session.display);
                text.push('\n');
                let _ = self.host.write(crate::host::Stream::Stdout, text.as_bytes());
                Ok(Value::Unit)
            }
            // `-11!`: replay, count or check a log file.
            (B::Dict, 2) if ops::as_long(&args[0]) == Some(-11) && !matches!(args[0], Value::Bool(_)) => {
                let target = args.pop().unwrap();
                self.replay_file(session, &target)
            }
            /*
             * Encoded files: `-19!` compresses a file, `-21!` reports on one,
             * `-35!` (`.Q.gz`) is gzip and `-36!` loads the master key.
             */
            (B::Dict, 2) if matches!(ops::as_long(&args[0]), Some(-19 | -21 | -35 | -36)) && !matches!(args[0], Value::Bool(_)) => {
                let y = args.pop().unwrap();
                self.encoded_internal(ops::as_long(&args[0]).expect("matched"), y)
            }
            /*
             * `-8!x` and `-9!x`: serialize and deserialize as IPC messages;
             * `-18!x` serializes and compresses, `-22!x` is the serialized
             * length.
             */
            (B::Dict, 2) if matches!(ops::as_long(&args[0]), Some(-8 | -9 | -18 | -22)) && !matches!(args[0], Value::Bool(_)) => {
                let y = args.pop().unwrap();
                let n = ops::as_long(&args[0]);
                if n == Some(-22) {
                    return Ok(Value::Long(serialized_len(&y)?));
                }
                if n != Some(-9) {
                    let mut bytes = crate::codec::encode_frame(&y, 0, 6).map_err(QError::from_text)?;
                    if n == Some(-18) && let Some(compressed) = crate::codec::compress(&bytes) {
                        bytes = compressed;
                    }
                    return Ok(Value::Vector(Column::Bytes(bytes.into())));
                }
                let Value::Vector(Column::Bytes(bytes)) = y else { return Err(type_error()) };
                let bad_message = || QError::with_text(ErrorKind::Other, "badmsg");
                let (little, compressed) = crate::codec::frame_flags(&bytes).map_err(|_| bad_message())?;
                let expanded;
                let frame: &[u8] = if compressed {
                    expanded = crate::codec::decompress(&bytes).ok_or_else(bad_message)?;
                    &expanded
                } else { &bytes };
                match crate::codec::decode_message(&frame[8..], little) {
                    Ok(Ok(value)) => Ok(value),
                    Ok(Err(text)) => Err(QError::from_text(&text)),
                    Err(_) => Err(bad_message()),
                }
            }
            // `0N!x` shows `x` and returns it.
            (B::Dict, 2) if matches!(args[0], Value::Long(i64::MIN)) => {
                let x = args.pop().unwrap();
                let text = format!("{}\n", crate::value::render(&x, &session.display));
                self.host.write(Stream::Stdout, text.as_bytes()).map_err(|e| QError::os(&e))?;
                Ok(x)
            }
            (B::Dict, 2) if matches!(args[0], Value::Long(-37)) => self.profile_pid(&args[1]),
            // Negative longs select internal verbs, even when the argument is a table.
            (B::Dict, 2) if matches!(args[0], Value::Long(-17)) => Err(ops::nyi()),
            (B::Dict, 2) if matches!(args[0], Value::Long(n) if n < 0) => Err(domain()),
            (B::System, 1) => {
                let command = text_of(&args[0])?;
                self.system(session, command.trim())
            }
            (B::Hclose, 1) => {
                if let Some(handle) = ops::as_long(&args[0]).and_then(|h| i32::try_from(h).ok())
                    && let Some(result) = self.close_file_handle(handle)
                {
                    return result;
                }
                self.hclose(&args[0])
            }
            (B::Cast, 2) if matches!(&args[0], Value::Symbol(n) if n.as_utf8().is_some_and(|n| ops::cast::temporal_part(n, &Value::Unit, self.week_start).is_some())) => {
                let Value::Symbol(name) = &args[0] else { unreachable!() };
                ops::cast::temporal_part(&name.to_string(), &args[1], self.week_start).expect("a temporal part")
            }
            (B::Cast, 2) => match &args[0] {
                Value::Symbol(name) if !name.as_utf8().is_some_and(ops::cast::is_type_name) => self.enumerate(session, *name, &args[1]),
                _ => ops::dyad(B::Cast, &args[0], &args[1]),
            },
            // `` `sym!0 1 ``: an enumeration from indices into a domain.
            (B::Dict, 2) if matches!(&args[0], Value::Symbol(_))
                && (ops::as_long(&args[1]).is_some() || matches!(&args[1], Value::Vector(c) if ops::num::is_int(c.type_code()) && c.type_code() != 1)) => {
                let Value::Symbol(name) = args[0] else { unreachable!() };
                let domain = self.domain_of(session, name)?;
                self.named_enum_used = true;
                let index = |n: i64| if n == i64::MIN { i32::MIN } else { i32::try_from(n).unwrap_or(i32::MIN) };
                match &args[1] {
                    Value::Vector(c) => Ok(Value::Vector(Column::Enums(domain, (0..c.len()).map(|i| index(ops::as_long(&c.item(i)).expect("integral"))).collect()))),
                    atom => Ok(Value::Enum(domain, index(ops::as_long(atom).expect("integral")))),
                }
            }
            // `` `sym?`d ``: enumerate, adding missing symbols to the domain.
            (B::Find, 2) if matches!(&args[0], Value::Symbol(s) if !s.starts_with_byte(b':')) && matches!(&args[1], Value::Symbol(_) | Value::Vector(Column::Symbols(_))) => {
                let Value::Symbol(name) = args[0] else { unreachable!() };
                let key = self.resolve(session, &name.name_key()).ok_or_else(type_error)?;
                let Some(Value::Vector(Column::Symbols(existing))) = self.globals.get(&key) else { return Err(type_error()) };
                let mut domain = existing.to_vec();
                let wanted: Vec<Sym> = match &args[1] {
                    Value::Symbol(s) => vec![*s],
                    Value::Vector(Column::Symbols(v)) => v.to_vec(),
                    _ => unreachable!(),
                };
                if wanted.len() == 1 {
                    if !domain.contains(&wanted[0]) { domain.push(wanted[0]); }
                } else {
                    let mut known: HashSet<Sym> = domain.iter().copied().collect();
                    domain.extend(wanted.iter().filter(|s| known.insert(**s)).copied());
                }
                if domain.len() != existing.len() {
                    self.bind(key, Value::Vector(Column::Symbols(domain.into())))?;
                }
                self.enumerate(session, name, &args[1])
            }
            (B::Xasc | B::Xdesc, 2) if matches!(args[1], Value::Symbol(_)) => {
                let Value::Symbol(name) = args[1] else { unreachable!() };
                let name_str = name.name_key();
                let current = self.lookup_global(session, &name_str)?;
                let sorted = ops::dyad(builtin, &args[0], &current)?;
                self.assign_global(session, &name_str, sorted)?;
                Ok(Value::Symbol(name))
            }
            // `type` needs no data, so an on-disk table stays on disk.
            (B::Fkeys | B::Meta, 1) => {
                let x = args.pop().unwrap();
                if let Value::Disk(table) = &x {
                    let columns = self.disk_metadata_columns(table)?;
                    return ops::tables::column_metadata(&columns, |name| self.foreign_target(name).is_some(), builtin == B::Fkeys);
                }
                ops::tables::meta_with_foreign(&x, |name| self.foreign_target(name).is_some(), builtin == B::Fkeys)
            }
            (B::Type, 1) => Ok(Value::Short(args[0].type_code())),
            (b, 1) => {
                let x = self.materialize(session, args.pop().unwrap())?;
                ops::monad(b, &x)
            }
            (b, 2) => {
                let y = self.materialize(session, args.pop().unwrap())?;
                let x = self.materialize(session, args.pop().unwrap())?;
                ops::dyad(b, &x, &y)
            }
            _ => Err(QError::new(ErrorKind::Rank)),
        }
    }

    fn foreign_target(&mut self, name: Sym) -> Option<Arc<Dict>> {
        let key = name.name_key();
        self.track(&key);
        match self.globals.get(key.as_ref()) {
            Some(Value::Dict(target)) if target.is_keyed_table() => Some(Arc::clone(target)),
            _ => None,
        }
    }

    fn enum_source(&mut self, session: &Session, value: &Value) -> String {
        use crate::value::EnumDisplay;
        crate::value::render_domain_source(value, &session.display, |domain| {
            let key = session.qualify(&domain.name.name_key());
            self.track(&key);
            match self.globals.get(&key) {
                Some(Value::Vector(Column::Symbols(symbols))) => EnumDisplay::Symbols(symbols.clone()),
                Some(Value::Dict(target)) if target.is_keyed_table() => {
                    let Value::Table(keys) = target.keys() else { unreachable!() };
                    match keys.columns() {
                        [(_, Column::Symbols(symbols))] => EnumDisplay::Symbols(symbols.clone()),
                        _ => EnumDisplay::Ordinals,
                    }
                }
                None if self.binding_revision(&key).is_none() => EnumDisplay::Stored,
                _ => EnumDisplay::Ordinals,
            }
        })
    }

    /// The domain can be a symbol vector or the symbol key of a keyed table.
    fn enum_domain(session: &Session, name: Sym, value: Value) -> Result<Arc<crate::value::Domain>, QError> {
        let (name, symbols) = match value {
            Value::Vector(Column::Symbols(v)) => (name, v.to_vec()),
            Value::Dict(d) if d.is_keyed_table() => {
                let Value::Table(keys) = d.keys() else { unreachable!() };
                let symbols = match keys.columns() {
                    [(_, Column::Symbols(v))] => v.to_vec(),
                    _ => Vec::new(),
                };
                (Sym::from_name_key(&session.qualify(&name.name_key())), symbols)
            }
            _ => return Err(type_error()),
        };
        Ok(Arc::new(crate::value::Domain::symbols(name, symbols)))
    }

    fn domain_of(&mut self, session: &mut Session, name: Sym) -> Result<Arc<crate::value::Domain>, QError> {
        let key = name.name_key();
        match self.lookup_global(session, &key) {
            Ok(Value::Vector(c)) if !matches!(c, Column::Symbols(_)) => {
                Ok(Arc::new(crate::Domain::ordinals(Sym::from_name_key(&session.qualify(&key)))))
            }
            Ok(value) => Self::enum_domain(session, name, value),
            Err(error) if error.kind() == ErrorKind::Name && error.text() == key.as_ref()
                && self.resolve(session, &key).is_none() => {
                Ok(Arc::new(crate::value::Domain::symbols(name, Vec::new())))
            }
            Err(error) => Err(error),
        }
    }

    /// Look up the actual row ordinal in a foreign key table. For a batch of
    /// rows, build the hash index once and preserve the incoming row order.
    fn enumerate_key_rows(keys: &Table, domain: Arc<crate::value::Domain>, input: &Value) -> Result<Value, QError> {
        let missing = || QError::from_text("cast");
        let ordinal = |r: usize| i32::try_from(r).map_err(|_| ops::limit());
        let target: Vec<_> = keys.columns().iter().map(|(_, c)| c).collect();
        let batch = |columns: &[&Column], n| -> Result<Value, QError> {
            let hits = ops::joins::match_first_positions(columns, n, &target, keys.row_count())?;
            let indices = hits.into_iter().map(|hit| ordinal(hit.ok_or_else(missing)?)).collect::<Result<_, _>>()?;
            Ok(Value::Vector(Column::Enums(domain.clone(), indices)))
        };
        match input {
            Value::Table(probe) => {
                if probe.columns().len() != target.len() { return Err(ops::length()); }
                let columns = keys.columns().iter().map(|(name, _)| probe.column(name).map_err(|_| type_error())).collect::<Result<Vec<_>, _>>()?;
                batch(&columns, probe.row_count())
            }
            Value::Vector(c) if target.len() == 1 => batch(&[c], c.len()),
            Value::List(items) if items.is_empty() => Ok(Value::Vector(Column::Enums(domain, Default::default()))),
            row => {
                let fields = if let Value::Dict(d) = row {
                    if d.count() != target.len() { return Err(ops::length()); }
                    keys.columns().iter().map(|(name, _)| ops::index::index(row, &Value::Symbol(Sym::from_name_key(name)))).collect::<Result<Vec<_>, _>>()?
                } else if target.len() == 1 && row.is_atom() {
                    vec![row.clone()]
                } else {
                    ops::items(row).ok_or_else(type_error)?
                };
                if fields.len() != target.len() { return Err(ops::length()); }
                let columns = fields.iter().map(|v| Column::singleton(v).ok_or_else(type_error)).collect::<Result<Vec<_>, _>>()?;
                let probe: Vec<_> = columns.iter().collect();
                if !probe.iter().zip(&target).all(|(p, k)| ops::order::columns_compatible(p, k)) {
                    return Err(type_error());
                }
                let row = (0..keys.row_count()).find(|&r| ops::order::same_table_row_across(&probe, 0, &target, r)).ok_or_else(missing)?;
                Ok(Value::Enum(domain, ordinal(row)?))
            }
        }
    }

    fn enumerate(&mut self, session: &mut Session, name: Sym, x: &Value) -> Result<Value, QError> {
        let value = self.enumerate_value(session, name, x)?;
        self.named_enum_used = true;
        Ok(value)
    }

    fn enumerate_value(&mut self, session: &Session, name: Sym, x: &Value) -> Result<Value, QError> {
        let value = self.lookup_global(session, &name.name_key())
            .map_err(|_| QError::with_text(ErrorKind::Other, name.to_string()))?;
        let domain = Self::enum_domain(session, name, value.clone())?;
        if let Value::Dict(target) = &value
            && let Value::Table(keys) = target.keys()
            && (!matches!(keys.columns(), [(_, Column::Symbols(_))]) || matches!(x, Value::Table(_) | Value::Dict(_)))
        {
            return Self::enumerate_key_rows(keys, domain, x);
        }
        match x {
            Value::List(items) if items.is_empty() => Ok(Value::Vector(Column::Enums(domain, Vec::new().into()))),
            Value::Symbol(s) => {
                let i = domain.ordinal(*s)?;
                Ok(Value::Enum(domain, i))
            }
            Value::Vector(c) => match c.resolved() {
                Column::Symbols(v) => {
                    let indices = domain.symbol_indices(&v, crate::value::EmptySymbol::Lookup)?;
                    Ok(Value::Vector(Column::Enums(domain, indices.into())))
                }
                _ => Err(type_error()),
            },
            _ => Err(type_error()),
        }
    }

    /// `x@y`: apply a function to one argument, or index data.
    fn at(&mut self, session: &mut Session, x: Value, y: Value) -> Result<Value, QError> {
        match x {
            Value::Vector(_) | Value::List(_) | Value::Dict(_) | Value::Table(_) => ops::index::index(&x, &y),
            Value::Symbol(name) => {
                let value = self.lookup_global(session, &name.name_key())?;
                self.at(session, value, y)
            }
            Value::Long(_) | Value::Int(_) | Value::Short(_) if matches!(y, Value::Long(_) | Value::Int(_)) => Err(domain()),
            x => self.apply_value(session, &x, vec![y]),
        }
    }

    /// `x . y`: apply a function to a list of arguments, or index data at
    /// depth.
    fn dot(&mut self, session: &mut Session, x: Value, y: Value) -> Result<Value, QError> {
        let args = match &y {
            Value::Vector(_) | Value::List(_) => ops::items(&y).expect("a list"),
            _ => return Err(type_error()),
        };
        match x {
            Value::Vector(_) | Value::List(_) | Value::Dict(_) | Value::Table(_) => {
                if args.is_empty() {
                    return Err(type_error());
                }
                ops::index::depth_index(&x, &args)
            }
            Value::Symbol(name) => {
                let value = self.lookup_global(session, &name.name_key())?;
                self.dot(session, value, y)
            }
            x => {
                if args.is_empty() {
                    return Err(type_error());
                }
                self.apply_value(session, &x, args)
            }
        }
    }

    /// `@[x;i;f]`, `@[x;i;f;y]`, `.[x;i;f]` and `.[x;i;f;y]`: amend data,
    /// or with a function first and three arguments, trap its errors.
    fn amend_or_trap(&mut self, session: &mut Session, verb: Builtin, mut args: Vec<Value>) -> Result<Value, QError> {
        let data = matches!(args[0], Value::Vector(_) | Value::List(_) | Value::Dict(_) | Value::Table(_) | Value::Symbol(_));
        if args.len() == 3 && !data {
            let handler = args.pop().unwrap();
            let argument = args.pop().unwrap();
            let function = args.pop().unwrap();
            let result = if verb == Builtin::At {
                self.at(session, function, argument)
            } else {
                self.dot(session, function, argument)
            };
            return match result {
                Ok(value) => Ok(value),
                // A return leaving a lambda is not an error to trap.
                Err(error) if error.kind() == ErrorKind::Return => Err(error),
                Err(error) => {
                    let text = Value::Vector(Column::Chars(error.text().as_bytes().to_vec().into()));
                    match &handler {
                        Value::Unit => Ok(text),
                        Value::Function(_) | Value::Lambda(_) | Value::Projection(_) | Value::Composition(_) | Value::Derived(..) | Value::Iterator(_) => {
                            self.apply_value(session, &handler, vec![text])
                        }
                        other => Ok(other.clone()),
                    }
                }
            };
        }
        let y = if args.len() == 4 { args.pop() } else { None };
        let f = args.pop().unwrap();
        let at = args.pop().unwrap();
        let target = args.pop().unwrap();
        if let Value::Symbol(path) = &target
            && path.starts_with_byte(b':')
        {
            let path = files::file_path(&target)?;
            let column = match &at {
                Value::List(items) if items.is_empty() => None,
                Value::Unit => None,
                at => Some(at),
            };
            return self.amend_file(session, &path, column, &f, y.as_ref());
        }
        let path: Vec<Value> = if verb == Builtin::At {
            vec![at]
        } else {
            match &at {
                Value::Vector(_) | Value::List(_) => ops::items(&at).expect("a list"),
                atom => vec![atom.clone()],
            }
        };
        // `@[`.;`a;:;5]` amends names in a namespace.
        if let Value::Symbol(namespace) = &target
            && (namespace.eq_str(".") || {
                let ns = namespace.name_key();
                namespace.starts_with_byte(b'.') && !self.globals.contains_key(ns.as_ref()) && !self.views.contains_key(ns.as_ref())
            })
            && let Some(Value::Symbol(_) | Value::Vector(Column::Symbols(_))) = path.first()
        {
            let names = ops::items(&path[0]).unwrap_or_else(|| vec![path[0].clone()]);
            let spread = names.len() > 1 && y.as_ref().and_then(Value::list_count) == Some(names.len());
            let ys = match (&y, spread) {
                (Some(y), true) => ops::items(y).expect("a list").into_iter().map(Some).collect(),
                _ => vec![y.clone(); names.len()],
            };
            for (name, y) in names.into_iter().zip(ys) {
                let Value::Symbol(name) = name else { return Err(type_error()) };
                let name = name.name_key();
                let key = if namespace.eq_str(".") { name.into_owned() } else { format!("{}.{name}", namespace.name_key()) };
                let old = self.globals.get(&key).cloned();
                let new = if path.len() == 1 {
                    match (&f, old, y) {
                        (Value::Function(Builtin::Assign), _, Some(y)) | (_, None, Some(y)) => y,
                        (_, Some(old), Some(y)) => self.apply_value(session, &f, vec![old, y])?,
                        (_, old, None) => self.apply_value(session, &f, vec![old.unwrap_or(Value::Unit)])?,
                    }
                } else {
                    let mut update = |old: Option<Value>, y: Option<Value>| -> Result<Value, QError> {
                        match (&f, old, y) {
                            (Value::Function(Builtin::Assign), _, Some(y)) | (_, None, Some(y)) => Ok(y),
                            (_, Some(old), Some(y)) => self.apply_value(session, &f, vec![old, y]),
                            (_, old, None) => self.apply_value(session, &f, vec![old.unwrap_or(Value::Unit)]),
                        }
                    };
                    ops::index::amend(old.unwrap_or(Value::List(Vec::new().into())), &path[1..], y.as_ref(), &mut update)?
                };
                self.check_namespace_path(&key)?;
                self.bind(key, new)?;
            }
            return Ok(target);
        }
        let (name, current) = match &target {
            Value::Symbol(name) => (Some(*name), self.lookup_global(session, &name.name_key()).unwrap_or(Value::List(Vec::new().into()))),
            value => (None, value.clone()),
        };
        let mut update = |old: Option<Value>, y: Option<Value>| -> Result<Value, QError> {
            match (&f, old, y) {
                (Value::Function(Builtin::Assign), _, Some(y)) => Ok(y),
                (_, None, Some(y)) => Ok(y),
                (_, Some(old), Some(y)) => self.apply_value(session, &f, vec![old, y]),
                (_, Some(old), None) => self.apply_value(session, &f, vec![old]),
                (_, None, None) => self.apply_value(session, &f, vec![Value::Unit]),
            }
        };
        let updated = ops::index::amend(current, &path, y.as_ref(), &mut update)?;
        match name {
            Some(name) => {
                self.assign_global(session, &name.name_key(), updated)?;
                Ok(Value::Symbol(name))
            }
            None => Ok(updated),
        }
    }

    /// Validate the complete batch, then publish the new table once. A reader
    /// that retained the previous table keeps seeing its old contents.
    fn insert(&mut self, session: &Session, name: &str, row: Value) -> Result<Value, QError> {
        self.check_binding_write()?;
        let key = self.resolve(session, name).ok_or_else(type_error)?;
        let range = |start: usize, added: usize| Value::Vector(Column::Longs((start as i64..(start + added) as i64).collect()));
        match self.globals.get(&key) {
            Some(Value::Disk(_)) => Err(QError::with_text(ErrorKind::Other, "splay")),
            Some(Value::Table(table)) => {
                let batch = ops::tables::conform(table.columns(), table.row_count(), row)?;
                let start = table.row_count();
                let added = batch.row_count();
                let same = table.columns().iter().zip(batch.columns())
                    .all(|((_, a), (_, b))| std::mem::discriminant(a) == std::mem::discriminant(b));
                if !same {
                    // An empty general column takes the type of its first rows.
                    let columns = ops::tables::appended(table.columns(), batch)?;
                    self.bind(key, Value::Table(Arc::new(Table::new(columns).map_err(table_error)?)))?;
                    return Ok(range(start, added));
                }
                let Some(Value::Table(table)) = self.globals.get_mut(&key) else { unreachable!() };
                let attrs = self.journal.as_ref().map(|_| table.append_attributes());
                // Copies the columns only when another reader still holds this table.
                Arc::make_mut(table).append(batch).map_err(table_error)?;
                if let Some(attrs) = attrs {
                    self.journal(Undo::Rows { key: key.clone(), rows: start, attrs });
                }
                self.changed(&key);
                Ok(range(start, added))
            }
            Some(Value::Dict(d)) if d.is_keyed_table() => {
                let (value, start, added) = ops::tables::insert_keyed(d, row)?;
                self.bind(key, value)?;
                Ok(range(start, added))
            }
            _ => Err(type_error()),
        }
    }

    /// `` `t upsert rows ``: a simple table appends; a keyed table replaces
    /// the rows whose keys exist.
    fn upsert_named(&mut self, session: &Session, name: &str, rows: Value) -> Result<(), QError> {
        let key = self.resolve(session, name).ok_or_else(type_error)?;
        match self.globals.get(&key) {
            Some(Value::Dict(d)) if d.attr() == crate::Attr::Sorted => Err(QError::from_text("step")),
            Some(Value::Dict(d)) if d.is_keyed_table() => {
                let delta = self.journal.as_ref().and_then(|_| {
                    let fixed = |v: &Value| matches!(v, Value::Table(t) if t.columns().iter()
                        .all(|(_, c)| (1..=19).contains(&c.type_code())));
                    let eligible = match &rows {
                        Value::Table(_) => fixed(&rows),
                        Value::Dict(batch) => fixed(batch.keys()) && fixed(batch.values()),
                        _ => false,
                    };
                    eligible.then(|| Box::new(rows.clone()))
                });
                let value = ops::tables::upsert(&Value::Dict(Arc::clone(d)), rows)?;
                self.bind(key, value)?;
                if let Some(Undo::Binding { upsert, .. }) = self.journal.as_mut().and_then(|j| j.last_mut()) {
                    *upsert = delta;
                }
                Ok(())
            }
            _ => self.insert(session, name, rows).map(|_| ()),
        }
    }
}

/// Whether `hopen` of a file symbol names a file rather than a
/// `:host:port` connection.
fn is_file_target(symbol: &[u8]) -> bool {
    if symbol.starts_with(b":tcps://") || symbol.starts_with(b":[") {return false;}
    let Some(rest) = symbol.strip_prefix(b":") else { return false };
    match rest.iter().position(|&b| b == b':') {
        Some(idx) => {
            let after = &rest[idx + 1..];
            let port = after.split(|&b| b == b':').next().unwrap_or_default();
            std::str::from_utf8(port).ok().and_then(|p| p.parse::<u16>().ok()).is_none()
        }
        None => true,
    }
}

fn trace_line(index: usize, source: &str, position: usize) -> String {
    let pos = source.floor_char_boundary(position.min(source.len()));
    let start = source[..pos].rfind('\n').map_or(0, |i| i + 1);
    let line = source[start..].lines().next().unwrap_or("");
    let prefix = format!("[{index}]  ");
    let indentation: String = source[start..pos].chars().map(|c| if c == '\t' { '\t' } else { ' ' }).collect();
    format!("{prefix}{line}\n{}{indentation}^", " ".repeat(prefix.len()))
}

/// `hsym`: a symbol as a file symbol.
fn hsym(value: &Value) -> Result<Value, QError> {
    let one = |s: &Sym| {
        if s.starts_with_byte(b':') {
            *s
        } else {
            let mut bytes = Vec::with_capacity(s.len() + 1);
            bytes.push(b':');
            bytes.extend_from_slice(s.as_bytes());
            Sym::from_bytes(&bytes)
        }
    };
    match value {
        Value::Symbol(s) => Ok(Value::Symbol(one(s))),
        Value::Vector(Column::Symbols(v)) => Ok(Value::Vector(Column::Symbols(v.iter().map(one).collect()))),
        _ => Err(type_error()),
    }
}

pub(crate) fn signal_error(message: &Value) -> QError {
    let text = match message {
        Value::Symbol(s) => s.to_string(),
        Value::Vector(Column::Chars(v)) => String::from_utf8_lossy(&v[..v.len().min(254)]).into_owned(),
        _ => "stype".to_owned(),
    };
    QError::from_text(&text)
}

/// The truth of a condition in `$[c;a;b]`: a nonzero atom.
pub(crate) fn truthy(value: &Value) -> Result<bool, QError> {
    if let Some(n)=ops::as_long(value) {return Ok(n!=0);}
    match value {
        Value::Char(n)=>Ok(*n!=0),
        Value::Date(n)|Value::Month(n)|Value::Minute(n)|Value::Second(n)|Value::Time(n)=>Ok(*n!=0),
        Value::Timestamp(n)|Value::Timespan(n)=>Ok(*n!=0),
        _=>Err(type_error()),
    }
}

/// Append assignment infers list rank from the first item at each level.
fn append_rank(mut value: &Value) -> usize {
    let mut rank = 0;
    while let Value::List(list) = value {
        rank += 1;
        let Some(first) = list.first() else { return rank };
        value = first;
    }
    rank + usize::from(matches!(value, Value::Vector(_)))
}

/// `x,:y` on a vector keeps the attribute while the items still have it;
/// a parted attribute is dropped.
fn append_in_place(current: Value, value: Value) -> Result<Value, QError> {
    if matches!(&current, Value::Table(_)) || matches!(&current, Value::Dict(d) if d.is_keyed_table()) {
        return ops::tables::append_records(&current, value);
    }
    if let Value::List(list) = &current && !list.is_empty()
        && append_rank(&current) == append_rank(&value) + 1 {
        let mut items = list.to_vec();
        items.push(value);
        return Ok(Value::from_items(items));
    }
    if let Value::Vector(mut column) = current {
        if matches!(&value, Value::List(list) if list.is_empty()) { return Ok(Value::Vector(column)); }
        let attr = column.attr();
        let addition = match (&column, value) {
            (Column::Enums(domain, _), Value::Symbol(s)) => Column::Enums(domain.clone(),
                ops::tables::enum_indices(domain, &[s])?.into()),
            (Column::Enums(domain, _), Value::Vector(Column::Symbols(symbols))) => Column::Enums(domain.clone(),
                ops::tables::enum_indices(domain, &symbols)?.into()),
            (Column::Symbols(_), Value::Enum(domain, index)) if !domain.uses_ordinals() =>
                Column::Symbols(vec![domain.resolve(index)].into()),
            (Column::Symbols(_), Value::Vector(Column::Enums(domain, indices))) if !domain.uses_ordinals() =>
                Column::Symbols(indices.iter().map(|index| domain.resolve(*index)).collect()),
            (_, Value::Vector(c)) => c,
            (_, atom) => Column::singleton(&atom).ok_or_else(type_error)?,
        };
        column.extend(addition).map_err(|_| type_error())?;
        // Column::extend has already validated the retained attribute.
        let keep = attr != Attr::Parted && column.attr() == attr;
        return Ok(Value::Vector(column.with_attr(if keep { attr } else { Attr::None })));
    }
    ops::dyad(Builtin::Join, &current, &value)
}

/// Build a table from named values. Atoms repeat to the length of the vectors.
fn build_table(values: Vec<(String, Value)>) -> Result<Table, QError> {
    let length = values.iter().find_map(|(_, v)| match v {
        Value::Vector(c) => Some(c.len()),
        Value::List(items) => Some(items.len()),
        Value::Table(t) => Some(t.row_count()),
        _ => None,
    }).ok_or_else(|| QError::new(ErrorKind::Rank))?;
    let columns = values.into_iter().map(|(name, value)| {
        let column = match value {
            Value::Vector(c) => c,
            Value::List(items) => Column::Mixed(items),
            Value::Table(t) => Column::NestedTable(t),
            atom => Column::repeat(&atom, length).ok_or_else(type_error)?,
        };
        Ok((name, column))
    }).collect::<Result<Vec<_>, QError>>()?;
    Table::new(columns).map_err(table_error)
}

/// How many arguments a callable takes, when it has a fixed number.
fn rank_of(value: &Value) -> Option<usize> {
    match value {
        Value::Function(builtin) => Some(builtin.rank()),
        Value::Native(f)=>Some(f.arity),
        Value::Protected(f) => Some(f.rank),
        Value::Lambda(lambda) => Some(lambda.rank()),
        Value::Projection(projection) => {
            let holes = projection.args.iter().filter(|a| a.is_none()).count();
            let missing = rank_of(&projection.function).map_or(0, |rank| rank.saturating_sub(projection.args.len()));
            Some(holes + missing)
        }
        Value::Composition(functions) => functions.last().and_then(rank_of),
        Value::Derived(Adverb::EachRight | Adverb::EachLeft, _) => Some(2),
        Value::Derived(_, function) => rank_of(function),
        Value::Iterator(_) | Value::Vector(_) | Value::List(_) | Value::Dict(_) | Value::Table(_) => Some(1),
        _ => None,
    }
}

/// Whether a derived function given `count` arguments projects instead of
/// running: `f'[x]` for a binary `f`, `g/[x]` for a ternary `g`, `f/:[x]`.
fn derived_projects(adverb: Adverb, function: &Value, count: usize) -> bool {
    if count == 0 {
        return false;
    }
    match (adverb, rank_of(function)) {
        (Adverb::EachRight | Adverb::EachLeft, _) => count < 2,
        // A vector before `'` selects between its arguments.
        (Adverb::Each, _) if matches!(function, Value::Vector(_) | Value::List(_)) => false,
        (Adverb::Each, _) => least_args(function).is_some_and(|least| count < least),
        (Adverb::Over | Adverb::Scan | Adverb::Prior, Some(rank)) => rank >= 3 && count < rank,
        _ => false,
    }
}

/// The fewest arguments a function runs with: its rank, except that `+/`,
/// `+\` and `-':` (and each of them) also run with one.
fn least_args(function: &Value) -> Option<usize> {
    match function {
        Value::Derived(Adverb::Over | Adverb::Scan | Adverb::Prior, g) if rank_of(g).is_some_and(|r| r <= 2) => Some(1),
        Value::Derived(Adverb::Each, g) => least_args(g),
        _ => rank_of(function),
    }
}

/// A projection of `function` with `args` fixed and the rest open.
fn projection(function: &Value, args: Vec<Value>) -> Value {
    Value::Projection(Arc::new(Projection { function: function.clone(), args: args.into_iter().map(Some).collect() }))
}

#[test]
fn writes_with_no_views_still_advance_revisions_and_later_views_invalidate() {
    let (mut db, mut s) = (Database::new(), Session::default());
    let changes = db.changes;
    for (i, q) in ["price:1", "price:2", r"\x price", "price:3"].into_iter().enumerate() {
        db.evaluate(&mut s, q).unwrap();
        assert!(db.views.is_empty());
        assert_eq!(db.changes, changes + i as u64 + 1);
        assert_eq!(db.binding_revs["price"], i as u64 + 1);
    }
    db.evaluate(&mut s, "adjusted::price+1").unwrap();
    db.evaluate(&mut s, "total::adjusted+1").unwrap();
    assert_eq!(db.evaluate(&mut s, "total").unwrap(), Value::Long(5));
    assert!(db.views["total"].cached.is_some());
    db.evaluate(&mut s, "price:4").unwrap();
    assert!(db.views["total"].cached.is_none());
    assert_eq!(db.evaluate(&mut s, "total").unwrap(), Value::Long(6));
    db.evaluate(&mut s, "adjusted:10;total:11").unwrap();
    assert!(db.views.is_empty());
    assert_eq!(db.binding_revs["total"], 2);
    db.evaluate(&mut s, "price:5").unwrap();
    assert_eq!(db.binding_revs["price"], 6);
}

#[test]
fn revision_snapshot_retains_removed_names_and_exact_spelling() {
    let (mut db, mut s) = (Database::new(), Session::default());
    db.evaluate(&mut s, "v:1;watch::v+1").unwrap();
    db.evaluate(&mut s, r"\x absent").unwrap();
    let bytes = Sym::from_bytes(&[255, 254, b'x']);
    let raw = bytes.name_key();
    db.bump_binding_rev(&raw);
    db.bump_binding_rev(&raw);
    let pressure = db.revision_pressure();
    let snapshot = db.snapshot_state();
    db.evaluate(&mut s, "absent:2;v:9;extra:1").unwrap();
    db.bump_binding_rev(&raw);
    db.restore_state(snapshot);
    assert_eq!(db.revision_pressure(), pressure);
    assert_eq!(db.binding_revs[raw.as_ref()], 2);
    assert_eq!(db.binding_revs["absent"], 1);
    assert!(!db.binding_revs.contains_key("extra"));
    db.evaluate(&mut s, "absent:7;v:4").unwrap();
    assert_eq!(db.binding_revs["absent"], 2);
    assert_eq!(db.evaluate(&mut s, "watch").unwrap(), Value::Long(5));
}

#[test]
fn revision_hits_and_new_names_have_independent_counters() {
    let mut db = Database::new();
    let before = db.revision_pressure();
    let prefix = ".prices.";
    let mut name = format!("{prefix}bid");
    db.bump_binding_rev(&name);
    name.truncate(prefix.len());
    name.push_str("ask");
    for i in 1..=64 {
        db.bump_binding_rev(&name);
        db.bump_binding_rev(".prices.bid");
        assert_eq!(db.binding_revs[".prices.ask"], i);
        assert_eq!(db.binding_revs[".prices.bid"], i + 1);
    }
    let bytes = ".prices.ask".len() + ".prices.bid".len();
    assert_eq!(db.revision_pressure(), (before.0 + 2, before.1 + bytes, before.2 + 2));
}

#[test]
fn view_invalidation_matches_whole_names_as_dependencies_change() {
    let (mut db, mut s) = (Database::new(), Session::default());
    db.evaluate(&mut s, "adjusted::price+1").unwrap();
    let names = ["price", "prices", "Price", "pricé", "offer", "bid", "last", "size"];
    for inputs in [&names[..0], &names[..1], &names[..], &names[3..4], &names[..0]] {
        let view = db.views.get_mut("adjusted").unwrap();
        view.dependencies = inputs.iter().map(|&name| name.to_owned()).collect();
        for name in names {
            db.views.get_mut("adjusted").unwrap().cached = Some(Value::Long(42));
            db.changed(name);
            assert_eq!(db.views["adjusted"].cached.is_none(), inputs.contains(&name));
        }
    }
}


#[test]
fn view_invalidation_matches_reachability_across_cycles_and_namespace_roots() {
    let (mut db, mut s) = (Database::new(), Session::default());
    db.evaluate(&mut s, "template::input+1").unwrap();
    let template = db.views.remove("template").unwrap();
    let mut rng = fastrand::Rng::with_seed(8261);

    for n in [2, 31, 32, 33, 64, 129] {
        let names: Vec<_> = (0..n).map(|i| format!("v{i}")).collect();
        for trial in 0..24 {
            let paths = [
                ".desk",
                ".desk.book",
                ".desk.book.market",
                ".desk.book.market.price",
            ];
            let roots = &paths[..1 + trial % paths.len()];
            db.views.clear();
            for (i, name) in names.iter().enumerate() {
                let mut view = template.clone();
                view.dependencies.clear();
                if trial % 4 == 0 && i < n - 1 {
                    view.dependencies.insert(names[(i + 1) % (n - 1)].clone());
                } else {
                    for _ in 0..rng.usize(0..=3) {
                        view.dependencies.insert(names[rng.usize(0..n)].clone());
                    }
                }
                if i < n - 1 && (i == 0 || rng.usize(0..7) == 0) {
                    let path = roots[rng.usize(0..roots.len())];
                    view.dependencies.insert(path.into());
                }
                view.cached = (i % 7 != 1).then_some(Value::Long(i as i64));
                db.views.insert(name.clone(), view);
            }

            // Start with every namespace prefix. Pending views still propagate changes.
            let mut dirty: BTreeSet<_> = roots.iter().copied().collect();
            loop {
                let before = dirty.len();
                for (id, view) in &db.views {
                    if view.dependencies.iter().any(|d| dirty.contains(d.as_str())) {
                        dirty.insert(id.as_str());
                    }
                }
                if before == dirty.len() {
                    break;
                }
            }
            let expected: Vec<_> = db
                .views
                .iter()
                .map(|(id, view)| {
                    if dirty.contains(id.as_str()) {
                        None
                    } else {
                        view.cached.clone()
                    }
                })
                .collect();
            db.changed(roots.last().unwrap());
            assert!(
                db.views.values().map(|v| &v.cached).eq(expected.iter()),
                "{n} {trial}"
            );
        }
    }
}

#[test]
fn cascades_follow_runtime_dependencies_and_survive_rebinding() {
    let (mut db, mut s) = (Database::new(), Session::default());
    for src in [
        "price:7",
        "name:`price",
        "chosen::get name",
        "copy::chosen+1",
        "other::42",
    ] {
        db.evaluate(&mut s, src).unwrap();
    }
    for i in 0..40 {
        db.evaluate(&mut s, &format!("v{i}::copy+{i}")).unwrap();
    }
    assert_eq!(db.evaluate(&mut s, "v39").unwrap(), Value::Long(47));
    assert_eq!(db.evaluate(&mut s, "other").unwrap(), Value::Long(42));
    assert!(db.views["chosen"].dependencies.contains("price"));
    db.evaluate(&mut s, "price:11").unwrap();
    assert!(db.views["v39"].cached.is_none());
    assert_eq!(db.views["other"].cached, Some(Value::Long(42)));
    assert_eq!(db.evaluate(&mut s, "v39").unwrap(), Value::Long(51));
    db.evaluate(&mut s, "copy:2;price:100").unwrap();
    assert_eq!(db.evaluate(&mut s, "v39").unwrap(), Value::Long(41));
}
