//! Databases on disk: opening a root directory, and queries over splayed
//! and partitioned tables that read only the columns they need.
use super::{
    Catalog, Database, Selection, Session, builtin, filter_rows,
    aggregate::{AggState, FastAggKind, PartitionResults},
    query::{
        FastAggInput, FastAggSpec, QueryPlan, apply_sort_and_limit,
        check_dup_col_group, fused, grouped, sorted_key_side, value_to_column,
    },
    table_error, type_error, valid_name,
};
use crate::{
    Builtin, Column, Table, Value,
    disk::{DiskTable, Layout, PartitionKind},
    error::{ErrorKind, QError},
    fs::{self, FileKind},
    items::Attr,
    ops::{self, reduce::Rows},
    parse::{self, Expr, QueryVerb},
    pool,
    storage::{self, Stored},
    sym::Sym,
    value::{Dict, Domain},
};
use super::log::Undo;
use std::{collections::{BTreeMap, BTreeSet, HashMap}, io, path::{Path, PathBuf}, sync::Arc};

mod part;
use part::{Part, extend_ordinals};

const MAX_CONSISTENT_RETRIES: usize = 64;

/// A read-only snapshot shared by catalog clones and rollback records.
#[derive(Clone, Debug)]
pub(super) struct MappedParts(Arc<HashMap<PathBuf, Arc<Table>>>);

impl PartialEq for MappedParts {
    fn eq(&self, other: &Self) -> bool { Arc::ptr_eq(&self.0, &other.0) }
}

impl Eq for MappedParts {}

/// Enumeration domains read during one operation, by name. Columns read
/// in one operation share a domain, so partitions can be joined.
pub(super) type Domains = HashMap<String, Arc<Domain>>;

/// A stored ordinal must name a symbol in the destination or be the Int null.
/// Vectorized branchless SIMD scan across P-cores for large HDB partitions.
pub(super) fn valid_enum_indices(domain: &Domain, indices: &[i32]) -> bool {
    let Ok(limit) = u32::try_from(domain.symbols.len()) else {
        return true;
    };
    fn check_chunk(slice: &[i32], limit: u32) -> bool {
        let mut bad = 0u32;
        let (chunks, tail) = slice.as_chunks::<16>();
        for c in chunks {
            let mut lane_bad = 0u32;
            for &i in c {
                let ok = ((i as u32) < limit) | (i == i32::MIN);
                lane_bad |= u32::from(!ok);
            }
            bad |= lane_bad;
        }
        for &i in tail {
            let ok = ((i as u32) < limit) | (i == i32::MIN);
            bad |= u32::from(!ok);
        }
        bad == 0
    }
    let threads = pool::query_threads(0);
    if threads <= 1 || indices.len() < 131_072 {
        return check_chunk(indices, limit);
    }
    pool::map_chunks(indices.len(), 64, 65_536, threads, |r| {
        check_chunk(&indices[r], limit)
    })
    .into_iter()
    .all(|ok| ok)
}

pub(super) fn os_error(path: &Path, error: &std::io::Error) -> QError {
    super::files::os_error(&path.display().to_string(), error)
}

/// Keep the spelling used at load time in q diagnostics.
fn column_error(catalog: Option<&Catalog>, root: &Path, path: &Path, error: &io::Error) -> QError {
    if let Some(catalog) = catalog && catalog.root == root && catalog.display_root != root
        && let Ok(suffix) = path.strip_prefix(root) {
        return os_error(&catalog.display_root.join(suffix), error);
    }
    os_error(path, error)
}

pub(super) fn anchored_directory(fs: &mut dyn fs::FileSystem, path: &Path) -> io::Result<PathBuf> {
    if path.is_absolute() {
        return Ok(path.to_owned());
    }
    let manifest = fs.anchored_path(&path.join(".d"))?;
    Ok(manifest.parent().unwrap_or(path).to_owned())
}

/// A partition's value as a sort key; ties keep segment order.
pub(super) fn partition_order(value: &Value) -> i64 {
    match value {
        Value::Date(n) | Value::Month(n) | Value::Int(n) => i64::from(*n),
        Value::Long(n) => *n,
        _ => 0,
    }
}

/// Segment entries are relative to the database containing par.txt.
fn segment_entries(fs: &mut dyn fs::FileSystem, root: &Path) -> Result<Option<Vec<PathBuf>>, QError> {
    let path = root.join("par.txt");
    let bytes = match fs::read_file(fs, &path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(os_error(&path, &e)),
    };
    let entries: Vec<_> = bytes.split(|b| *b == b'\n').map(<[u8]>::trim_ascii)
        .filter(|line| !line.is_empty()).map(super::files::path_from_bytes).collect::<Result<_, _>>()?;
    if entries.is_empty() { return Err(QError::with_text(ErrorKind::Domain, "empty par.txt")); }
    Ok(Some(entries))
}

fn is_database_script(path: &Path) -> bool {
    !path.file_name().is_some_and(|s| s.as_encoded_bytes().starts_with(b".")) &&
        matches!(path.extension().and_then(|e| e.to_str()), Some("q" | "k" | "q_" | "k_"))
}

fn segment_path(root: &Path, entry: &Path) -> PathBuf {
    if root == Path::new(".") { entry.to_owned() } else { root.join(entry) }
}

/// One partition directory: its value and where it lives.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Partition {
    kind: PartitionKind,
    value: Value,
    dir: PathBuf,
    segment: usize,
}

/// Facts from the last successful .Q.bv or .Q.bvi. These are retained
/// independently of the active view, which is reset by a catalog reload.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct PartitionInventory {
    root_id: fs::FileId,
    partition_dirs: BTreeSet<PathBuf>,
    tables: BTreeSet<String>,
    missing: Arc<BTreeSet<PathBuf>>,
}

fn table_manifests(files: &mut dyn fs::FileSystem, parts: &[Partition]) -> Result<BTreeMap<String, PathBuf>, QError> {
    let mut tables = BTreeMap::new();
    for partition in parts {
        for name in files.list(&partition.dir).map_err(|e| os_error(&partition.dir, &e))? {
            if name.starts_with('.') { continue; }
            let path = partition.dir.join(&name);
            match files.stat(&path.join(".d")) {
                Ok(metadata) if metadata.kind == FileKind::File => { tables.insert(name, path); }
                Ok(_) => {}
                Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => {}
                Err(e) => return Err(os_error(&path.join(".d"), &e)),
            }
        }
    }
    Ok(tables)
}

fn partitioned_handle(root: &Path, field: &str, name: &str, columns: Vec<String>, partitions: &[Partition]) -> Arc<DiskTable> {
    let parts = partitions.iter().map(|p| (p.value.clone(), p.dir.join(name))).collect();
    Arc::new(DiskTable {
        name: name.to_owned(), root: root.to_owned(), columns,
        layout: Layout::Partitioned { field: field.to_owned(), parts },
    })
}

/// Outcome of attempting streaming partitioned aggregation. When an input
/// column's runtime type is unsupported on the first surviving partition,
/// `Fallback` carries the already-filtered partition piece and resumes the
/// general path at `next_part` so no `where` predicate is evaluated twice.
enum StreamOutcome {
    Done(Value),
    Fallback {
        next_part: usize,
        domains: Domains,
        pieces: Vec<Table>,
        total_rows: usize,
        selected_i: Vec<i64>,
    },
}

/// Only immutable syntax and column names are retained, for one execution.
/// Global bindings, purity checks and file generations remain dynamic.
struct ClauseColumns {
    names: Vec<String>,
    uses_i: bool,
}

impl ClauseColumns {
    fn bind(schema: &[String], nodes: &[&parse::Node]) -> Self {
        let mut names = BTreeSet::new();
        for node in nodes { names.extend(parse::names_in(node)); }
        let uses_i = names.contains("i");
        let fields = schema.iter().filter(|c| c.as_str() != "i")
            .filter(|c| super::query::mentions_column(&names, c)).cloned().collect();
        Self { names: fields, uses_i }
    }
}

struct ScanColumns {
    filters: Vec<ClauseColumns>,
    by: Vec<ClauseColumns>,
    wanted: Vec<String>,
    track_i: bool,
    stored: BTreeSet<String>,
    reads: Vec<String>,
}

impl ScanColumns {
    fn prepare(plan: &QueryPlan, schema: &[String], table: &DiskTable) -> Self {
        let filters = plan.filters.iter().map(|n| ClauseColumns::bind(schema, &[n])).collect();
        let by = plan.by.iter().map(|(_,n)| ClauseColumns::bind(schema, &[n])).collect();
        let nodes: Vec<_> = plan.columns.iter().chain(&plan.by).map(|(_,n)| n).collect();
        let projection = ClauseColumns::bind(schema, &nodes);
        let mut wanted = if plan.columns.is_empty() { schema.to_vec() } else { projection.names };
        if !plan.columns.is_empty() {
            let mut seen = BTreeSet::new();
            wanted.retain(|name| seen.insert(name.clone()));
        }
        let mut result = Self {
            filters, by, wanted, track_i: projection.uses_i,
            stored: table.columns.iter().cloned().collect(), reads: Vec::new(),
        };
        result.reads = result.columns_for(result.filters.iter().map(|c| c.names.as_slice()));
        result
    }

    fn active_reads(&self, field: Option<&str>, active: &[ActiveFilter<'_>]) -> std::borrow::Cow<'_, [String]> {
        /*
         * Pruning only removes partition-only clauses. A physically stored
         * column of the same name is the one case that can alter the reads.
         */
        if field.is_some_and(|n| self.stored.contains(n)) {
            std::borrow::Cow::Owned(self.columns_for(active.iter().map(|(_, names, _)| *names)))
        } else {
            std::borrow::Cow::Borrowed(&self.reads)
        }
    }

    fn columns_for<'a>(&'a self, clauses: impl Iterator<Item = &'a [String]>) -> Vec<String> {
        let mut seen = BTreeSet::new();
        clauses.flatten().chain(&self.wanted)
            .filter(|n| self.stored.contains(*n) && seen.insert(n.as_str())).cloned().collect()
    }
}

type ActiveFilter<'a> = (&'a parse::Node, &'a [String], bool);

impl Database {
    fn active_filters<'a>(&mut self, session: &mut Session, filters: &'a [parse::Node],
        columns: &'a ScanColumns, field: Option<&str>, value: Option<&Value>)
        -> Result<Option<Vec<ActiveFilter<'a>>>, QError>
    {
        let mut active = Vec::with_capacity(filters.len());
        for (filter, inputs) in filters.iter().zip(&columns.filters) {
            if let (Some(field), Some(value)) = (field, value)
                && !inputs.uses_i && inputs.names.iter().all(|n| n == field)
                && self.is_prunable_partition_filter(session, filter, field)
            {
                let scope = HashMap::from([(field.to_owned(), value.clone())]);
                match self.with_columns(scope, |db| db.eval(session, filter))? {
                    Value::Bool(true) => continue,
                    Value::Bool(false) => return Ok(None),
                    _ => {}
                }
            }
            active.push((filter, inputs.names.as_slice(), inputs.uses_i));
        }
        Ok(Some(active))
    }

    pub(super) fn load_database_directory(&mut self, session: &mut Session, root: &Path, cd: bool, scripts: bool) -> Result<(), QError> {
        self.check_binding_write()?;
        self.check_file_access()?;
        let root = anchored_directory(self.host.files(), root).map_err(|e| os_error(root, &e))?;
        let mut sources = Vec::new();
        if scripts {
            let names = self.host.files().list_os(&root).map_err(|e| os_error(&root, &e))?;
            for name in names {
                let path = root.join(name);
                if is_database_script(&path) && self.host.files().stat(&path).map_err(|e| os_error(&path, &e))?.kind == FileKind::File {
                    sources.push(path);
                }
            }
            sources.sort();
        }
        let cwd = self.host.current_dir().ok();
        let parent_gc = self.staged_gc;
        self.staged_gc = Some(parent_gc.flatten());
        let snapshot = self.snapshot_state();
        let undo_len = self.journal.as_ref().map(Vec::len);
        let result = (|| {
            if cd { self.host.set_current_dir(&root).map_err(|e| os_error(&root, &e))?; }
            self.open_database(if cd { Path::new(".") } else { &root })?;
            let namespace = std::mem::replace(&mut session.namespace, ".".into());
            let result = sources.iter().try_for_each(|source| self.load_script(session, source));
            session.namespace = namespace;
            result
        })();
        if result.is_err() {
            self.restore_state(snapshot);
            if let (Some(n), Some(journal)) = (undo_len, &mut self.journal) { journal.truncate(n); }
            if let Some(cwd) = cwd && self.host.current_dir().ok().as_ref() != Some(&cwd) {
                self.host.set_current_dir(&cwd).map_err(|e| os_error(&cwd, &e))?;
            }
        }
        self.finish_gc_settings(parent_gc, result.is_ok());
        result
    }

    pub(super) fn segment_dirs(&mut self, root: &Path) -> Result<Vec<PathBuf>, QError> {
        Ok(segment_entries(self.host.files(), root)?.map_or_else(|| vec![root.to_owned()],
            |entries| entries.iter().map(|e| segment_path(root, e)).collect()))
    }

    pub(super) fn partition_target(&mut self, root: &Path, value: &Value, table: Sym) -> Result<PathBuf, QError> {
        let partition = PartitionKind::directory(value).ok_or_else(type_error)?;
        let name = super::files::column_component(&table.name_key())?;
        let segments = self.segment_dirs(root)?;
        let index = partition_order(value).rem_euclid(segments.len() as i64) as usize;
        Ok(segments[index].join(partition).join(name))
    }

    /// Publish a database directory as a new generation. Object files become
    /// globals named after the file. A subdirectory with a `.d` manifest is a
    /// splayed table. Subdirectories named by date, month, year or integer
    /// are partitions, in this root or in the segments `par.txt` lists; each
    /// table found in any partition becomes one partitioned table over all
    /// of them. An interrupted partition replacement is completed first.
    /// Everything is read and checked before any binding changes.
    pub fn open_database(&mut self, root: &Path) -> Result<Catalog, QError> {
        self.check_binding_write()?;
        self.check_file_access()?;
        let display_root = root.to_owned();
        let anchored =
            anchored_directory(self.host.files(), root).map_err(|e| os_error(root, &e))?;
        let root = anchored.as_path();
        let entries = segment_entries(self.host.files(), root)?;
        let segments = entries.as_ref().map_or_else(|| vec![root.to_owned()],
            |paths| paths.iter().map(|p| segment_path(root, p)).collect());
        for segment in &segments {
            self.recover_partitions(segment)?;
        }
        self.recover_dir_tables(root)?;
        self.finish_appends_under(root, &segments)?;
        let names = self.host.files().list(root).map_err(|e| os_error(root, &e))?;
        let (files, key) = (self.host.files(), self.master_key.as_ref());
        let mut loaded: Vec<(String, Value)> = Vec::new();
        for name in &names {
            if name.starts_with('.') || name == "par.txt" {
                continue;
            }
            let path = root.join(name);
            let kind = files.stat(&path).map_err(|e| os_error(&path, &e))?.kind;
            if kind == FileKind::Directory {
                if PartitionKind::parse(name).is_none() && files.stat(&path.join(".d")).is_ok() {
                    let columns = read_manifest(files, &path)?;
                    let table = DiskTable { name: name.clone(), root: root.to_owned(), columns, layout: Layout::Splayed { dir: path, source: super::files::path_symbol(&display_root.join(name), true) } };
                    loaded.push((name.clone(), Value::Disk(Arc::new(table))));
                }
                continue;
            }
            if is_database_script(&path) { continue; }
            if !valid_name(name) {
                return Err(QError::with_text(ErrorKind::Name, name.clone()).in_frame(path.display().to_string()));
            }
            let value = storage::load_value_keyed(files, &path, key).map_err(|e| os_error(&path, &e))?;
            loaded.push((name.clone(), value));
        }
        // Partitions across segments, sorted by value; ties keep segment order.
        let mut kind = None;
        let mut partitions: Vec<Partition> = Vec::new();
        for (segment_index, segment) in segments.iter().enumerate() {
            /*
             * Use one discovery snapshot for root files and local partitions.
             * This listing was obtained after all recovery and append work.
             */
            let separate;
            let entries = if segment == root { &names } else {
                separate = files.list(segment).map_err(|e| os_error(segment, &e))?;
                &separate
            };
            for name in entries {
                let dir = segment.join(name);
                let Some((k, value)) = PartitionKind::parse(name) else { continue };
                if !files.stat(&dir).is_ok_and(|m| m.kind == FileKind::Directory) || kind.is_some_and(|known| known != k) {
                    continue;
                }
                kind = Some(k);
                partitions.push(Partition { kind: k, value, dir, segment: segment_index });
            }
        }
        partitions.sort_by_key(|p| partition_order(&p.value));
        /*
         * A flat HDB publishes schemas from its newest partition. For a
         * segmented HDB keep discovering schemas across the configured roots.
         */
        let prototypes = if entries.is_some() { &partitions[..] } else { &partitions[partitions.len().saturating_sub(1)..] };
        let tables = table_manifests(files, prototypes)?;
        let field = kind.map_or("date", PartitionKind::field);
        for (name, latest) in &tables {
            let columns = read_manifest(files, latest)?;
            let table = partitioned_handle(root, field, name, columns, &partitions);
            loaded.push((name.clone(), Value::Disk(table)));
        }
        let display_segments = entries.as_deref().unwrap_or(std::slice::from_ref(&display_root));
        let segment_symbols: Vec<_> = display_segments.iter().map(|path| {
            let Value::Symbol(name) = super::files::file_symbol(path, false) else { unreachable!() };
            name
        }).collect();
        if entries.is_some() {
            loaded.push((".Q.P".into(), ops::symbols(segment_symbols.iter().copied())));
        }
        if let Some(kind) = kind {
            let values: Vec<Value> = partitions.iter().map(|p| p.value.clone()).collect();
            let mut distinct = values.clone();
            distinct.dedup();
            let column = Column::from_atoms(&distinct).expect("partition values share a type");
            loaded.push((kind.field().to_owned(), Value::column(column.clone())));
            let homes: Vec<_> = partitions.iter().map(|p| segment_symbols[p.segment]).collect();
            loaded.push((".Q.pf".into(), Value::Symbol(Sym::new(kind.field()))));
            let all = Value::Vector(Column::from_atoms(&values).expect("homogeneous partition values"));
            loaded.push((".Q.PV".into(), all.clone()));
            loaded.push((".Q.pv".into(), all));
            let mut names: Vec<_> = tables.keys().map(|n| Sym::from_name_key(n)).collect();
            names.sort_unstable();
            loaded.push((".Q.pt".into(), Value::Vector(Column::Symbols(names.into()).with_attr(Attr::Sorted))));
            loaded.push((".Q.PD".into(), Value::Vector(Column::Symbols(homes.clone().into()))));
            loaded.push((".Q.pd".into(), Value::Vector(Column::Symbols(homes.into()))));
            let segment_list = if entries.is_some() {
                ops::symbols(segment_symbols)
            } else { Value::List(Vec::new().into()) };
            loaded.push((".Q.D".into(), segment_list));
            loaded.push((".Q.u".into(), Value::Bool(distinct.len() == values.len())));
        }
        let catalog = Catalog {
            root: root.to_owned(),
            display_root,
            names: loaded.iter().map(|(n, _)| n.clone()).collect(),
            generation: self.generation() + 1,
            partitions: Arc::new(partitions),
            inventory: self.published.as_ref().filter(|previous| previous.root == root)
                .and_then(|previous| previous.inventory.clone()),
            partition_view: None,
            virtual_parts: None,
            mapped_parts: None,
        };
        self.journal(Undo::Catalog { roots: self.roots.clone(), published: self.published.clone() });
        let mut obsolete = Vec::new();
        if let Some(prior) = &self.published {
            if prior.virtual_parts.is_some() { obsolete.extend([".Q.vt".to_owned(), ".Q.vp".to_owned()]); }
            if entries.is_none() && prior.names.iter().any(|name| name == ".Q.P") { obsolete.push(".Q.P".to_owned()); }
            if prior.root == root {
                for name in &prior.names {
                    if !tables.contains_key(name)
                        && matches!(self.globals.get(name), Some(Value::Disk(disk)) if disk.root == root && disk.field().is_some()) {
                        obsolete.push(name.clone());
                    }
                }
            }
        }
        for key in obsolete {
            let global = self.globals.remove(&key);
            let view = self.views.remove(&key);
            let born = self.born.remove(&key);
            self.journal(Undo::Binding { key: key.clone(), global, view: view.map(Box::new), born, upsert: None });
            self.changed(&key);
        }
        for (name, value) in loaded {
            self.bind(name, value)?;
        }
        if !self.roots.iter().any(|r| r == root) { self.roots.push(root.to_owned()); }
        self.published = Some(Arc::new(catalog.clone()));
        Ok(catalog)
    }

    pub(super) fn partition_view(&mut self, requested: &Value) -> Result<Value, QError> {
        self.check_binding_write()?;
        let invalid = || QError::with_text(ErrorKind::Domain, "invalid partition filter");
        let Some(catalog) = self.published.clone() else { return Err(invalid()); };
        let Some(Value::Vector(values)) = self.globals.get(".Q.PV") else { return Err(invalid()); };
        let Some(Value::Vector(homes)) = self.globals.get(".Q.PD") else { return Err(invalid()); };
        let Some(Value::Symbol(field)) = self.globals.get(".Q.pf") else { return Err(invalid()); };
        if values.len() != homes.len() || !catalog.names.iter().any(|name| name == ".Q.PV") { return Err(invalid()); }
        let name = field.name_key().into_owned();
        let wanted = if matches!(requested, Value::Unit) {
            None
        } else {
            let items = ops::items(requested).unwrap_or_else(|| vec![requested.clone()]);
            if items.iter().any(|v| v.type_code() != -values.type_code()) { return Err(invalid()); }
            Some(items.iter().map(partition_order).collect::<std::collections::BTreeSet<_>>())
        };
        let rows: Vec<usize> = (0..values.len()).filter(|&i| wanted.as_ref()
            .is_none_or(|set| set.contains(&partition_order(&values.item(i))))).collect();
        if rows.is_empty() { return Err(invalid()); }
        let visible = Value::Vector(values.select_rows(&rows));
        let locations = Value::Vector(homes.select_rows(&rows));
        let table_names: Vec<_> = self.globals.iter().filter_map(|(name,v)| match v {
            Value::Disk(t) if t.root == catalog.root && t.field().is_some() => Some(name.clone()), _ => None,
        }).collect();
        self.journal(Undo::Catalog { roots: self.roots.clone(), published: Some(catalog) });
        Arc::make_mut(self.published.as_mut().expect("loaded catalog")).partition_view = wanted;
        self.bind(name, visible.clone())?;
        self.bind(".Q.pv".into(), visible)?;
        self.bind(".Q.pd".into(), locations)?;
        for name in table_names { self.changed(&name); }
        Ok(Value::Unit)
    }

    pub(super) fn map_partitions(&mut self) -> Result<Value, QError> {
        self.check_binding_write()?;
        self.check_file_access()?;
        let Some(catalog) = self.published.clone() else { return Ok(Value::Unit); };
        let mut mapped = HashMap::new();
        let mut domains = Domains::new();
        let mut changed = Vec::new();
        for name in &catalog.names {
            let Some(Value::Disk(table)) = self.globals.get(name).cloned() else { continue; };
            let Layout::Partitioned { parts, .. } = &table.layout else { continue; };
            if catalog.root != table.root { continue; }
            for (_, dir) in parts {
                if catalog.virtual_parts.as_ref().is_some_and(|absent| absent.contains(dir)) { continue; }
                let (data, verified_domains) = self.with_consistent_part(dir, |db| {
                    let mut attempt = domains.clone();
                    let columns = read_manifest(db.host.files(), dir)?.into_iter().map(|name| {
                        let column = db.read_column(&table.root, dir, &name, &mut attempt)?;
                        Ok((name, column))
                    }).collect::<Result<_, QError>>()?;
                    Ok((Table::new(columns).map_err(table_error)?, attempt))
                })?;
                domains = verified_domains;
                mapped.insert(dir.clone(), Arc::new(data));
            }
            changed.push(name.clone());
        }
        self.journal(Undo::Catalog { roots: self.roots.clone(), published: Some(catalog) });
        Arc::make_mut(self.published.as_mut().expect("loaded catalog")).mapped_parts =
            Some(MappedParts(Arc::new(mapped)));
        for name in changed { self.changed(&name); }
        Ok(Value::Unit)
    }

    fn mapped_part(&self, table: &DiskTable, dir: &Path) -> Option<&Arc<Table>> {
        let catalog = self.published.as_ref()?;
        if table.field().is_none() || catalog.root != table.root { return None; }
        catalog.mapped_parts.as_ref()?.0.get(dir)
    }

    pub(super) fn build_partition_prototypes(&mut self, arg: &Value, incremental: bool) -> Result<Value, QError> {
        self.check_binding_write()?;
        let first = match arg {
            Value::Unit => false,
            Value::Symbol(s) if s.as_bytes().is_empty() => true,
            _ => return Err(type_error()),
        };
        let Some(catalog) = self.published.clone() else { return Err(QError::from_text("pn")); };
        let root_id = self.host.files().identity(&catalog.root).ok();
        let prior = catalog.inventory.as_deref().filter(|i| incremental && Some(i.root_id) == root_id);
        let mut scanned_tables = BTreeSet::new();
        let mut missing = BTreeSet::new();
        let mut segments: BTreeMap<Sym, BTreeMap<Sym, Vec<Value>>> = BTreeMap::new();
        let mut templates = BTreeMap::new();
        let mut candidates: BTreeMap<_, _> = catalog.names.iter()
            .filter_map(|name| match self.globals.get(name) {
                Some(Value::Disk(table)) if table.field().is_some() => Some((name.clone(), table.clone())),
                _ => None,
            }).collect();
        let mut additions = Vec::new();
        if first && let Some(partition) = catalog.partitions.first() {
            let field = partition.kind.field();
            for (name, path) in table_manifests(self.host.files(), std::slice::from_ref(partition))? {
                if candidates.contains_key(&name) || self.globals.contains_key(&name) || self.views.contains_key(&name) { continue; }
                let columns = read_manifest(self.host.files(), &path)?;
                let table = partitioned_handle(&catalog.root, field, &name, columns, &catalog.partitions);
                candidates.insert(name.clone(), table.clone());
                additions.push((name, table));
            }
        }
        for (name, t) in &candidates {
            let Layout::Partitioned { field, parts } = &t.layout else { continue; };
            let Some((partition, exemplar)) = (if first { parts.first() } else { parts.last() }) else { continue; };
            let sym = Sym::from_name_key(name);
            let mut absent = Vec::new();
            let previous = prior.filter(|inventory| inventory.tables.contains(name));
            for (value, path) in parts {
                if let Some(inventory) = previous && path.parent().is_some_and(|p| inventory.partition_dirs.contains(p)) {
                    if inventory.missing.contains(path) { absent.push((value, path)); }
                    continue;
                }
                match self.host.files().stat(path) {
                    Ok(meta) if meta.kind == FileKind::Directory => {}
                    Ok(_) => return Err(type_error()),
                    Err(e) if e.kind() == io::ErrorKind::NotFound && !self.has_pending_recovery(path) => {
                        absent.push((value, path));
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(os_error(path, &e)),
                }
            }
            if absent.iter().any(|(_, path)| *path == exemplar) { continue; }
            let prototype = self.with_consistent_part(exemplar, |db| {
                let mut domains = Domains::new();
                let mut cols = vec![(field.clone(), DiskTable::partition_column(partition, 0))];
                for column in read_manifest(db.host.files(), exemplar)? {
                    let stored = db.read_column(&t.root, exemplar, &column, &mut domains)?;
                    cols.push((column, stored.select_rows(&[]).with_attr(stored.attr())));
                }
                Table::new(cols).map_err(table_error)
            })?;
            scanned_tables.insert(name.clone());
            templates.insert(sym,Value::Table(Arc::new(prototype)));
            for (value,path) in absent {
                missing.insert(path.clone());
                let segment = path.parent().and_then(Path::parent).unwrap_or(Path::new("."));
                let Value::Symbol(home) = super::files::file_symbol(segment,false) else { unreachable!() };
                segments.entry(home).or_default().entry(sym).or_default().push(value.clone());
            }
        }
        let dict = |data: BTreeMap<Sym,Value>| {
            ops::dict(ops::symbols(data.keys().copied()), Value::List(data.into_values().collect()))
        };
        let vp = dict(templates)?;
        let vt = dict(segments.into_iter().map(|(home, tables)| {
            dict(tables.into_iter().map(|(name, values)| (name, Value::from_items(values))).collect()).map(|v| (home,v))
        }).collect::<Result<_,_>>()?)?;
        self.journal(Undo::Catalog { roots: self.roots.clone(), published: Some(catalog) });
        let updated = Arc::make_mut(self.published.as_mut().expect("loaded catalog"));
        let missing = Arc::new(missing);
        updated.inventory = root_id.map(|root_id| Arc::new(PartitionInventory {
            root_id,
            partition_dirs: updated.partitions.iter().map(|p| p.dir.clone()).collect(),
            tables: scanned_tables,
            missing: missing.clone(),
        }));
        updated.virtual_parts = Some(missing);
        if !additions.is_empty() {
            updated.names.extend(additions.iter().map(|(n, _)| n.clone()));
            for (name, table) in additions { self.bind(name, Value::Disk(table))?; }
            let mut names: Vec<_> = candidates.keys().map(|n| Sym::from_name_key(n)).collect();
            names.sort_unstable();
            self.bind(".Q.pt".into(), Value::Vector(Column::Symbols(names.into()).with_attr(Attr::Sorted)))?;
        }
        self.bind(".Q.vp".into(),vp)?;
        self.bind(".Q.vt".into(),vt)?;
        Ok(Value::Unit)
    }

    /// Pin the selected partition set for an entire query, including any
    /// fallback that runs after a user predicate changes the active view.
    fn filtered_disk_table(&self, table: &DiskTable) -> Option<DiskTable> {
        let catalog = self.published.as_ref()?;
        let wanted = catalog.partition_view.as_ref();
        let missing = catalog.virtual_parts.as_ref();
        if wanted.is_none() && missing.is_none_or(|m| m.is_empty()) { return None; }
        let Layout::Partitioned { field, parts } = &table.layout else { return None; };
        if catalog.root != table.root { return None; }
        let parts = parts.iter().filter(|(v,p)| wanted.is_none_or(|w| w.contains(&partition_order(v)))
            && !missing.is_some_and(|m| m.contains(p))).cloned().collect();
        Some(DiskTable { name: table.name.clone(), columns: table.columns.clone(), root: table.root.clone(),
            layout: Layout::Partitioned { field: field.clone(), parts } })
    }

    /// The domain `name` for columns under `root`: the file of that name in
    /// the root, or the global of that name when there is no file. A file
    /// that is there but cannot be read or decoded is an error with its
    /// path: falling back to a global of the same length would label rows
    /// with another domain's symbols.
    pub(super) fn domain(&mut self, root: &Path, name: &str, domains: &mut Domains) -> Result<Arc<Domain>, QError> {
        if let Some(found) = domains.get(name) {
            return Ok(Arc::clone(found));
        }
        let loaded = self.read_domain(root, name, None)?;
        domains.insert(name.to_owned(), Arc::clone(&loaded));
        Ok(loaded)
    }

    /// Always reopen the current source, even if we already have a domain
    /// for this name from before an update callback ran.
    pub(super) fn read_domain(
        &mut self,
        root: &Path,
        name: &str,
        previous: Option<&Arc<Domain>>,
    ) -> Result<Arc<Domain>, QError> {
        let path = root.join(super::files::column_component(name)?);
        let object = storage::open_object(self.host.files(), &path, self.master_key.as_ref(), None);
        if let (Ok(file), Some(domain)) = (&object, previous)
            && domain.name.name_key() == name
            && file.matches_symbols(&domain.symbols)
        {
            self.named_enum_used = true;
            return Ok(Arc::clone(domain));
        }
        let symbols = match object.and_then(storage::Object::into_value) {
            Ok(Value::Vector(Column::Symbols(symbols))) => symbols,
            Ok(_) => return Err(type_error().in_frame(path.display().to_string())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => match self.globals.get(name) {
                Some(Value::Vector(Column::Symbols(symbols))) => symbols.clone(),
                _ => return Err(os_error(&path, &error)),
            },
            Err(error) => return Err(os_error(&path, &error).in_frame(path.display().to_string())),
        };
        self.named_enum_used = true;
        Ok(Arc::new(Domain::from_items(Sym::from_name_key(name), symbols)))
    }

    /// Read one stored column, resolving an enumeration against its domain
    /// in the database root.
    pub(super) fn read_column(&mut self, root: &Path, dir: &Path, name: &str, domains: &mut Domains) -> Result<Column, QError> {
        self.read_column_at(root, dir, name, domains, None)
    }

    fn read_column_at(&mut self, root: &Path, dir: &Path, name: &str, domains: &mut Domains, row: Option<&mut i64>) -> Result<Column, QError> {
        let path = dir.join(super::files::column_component(name)?);
        match storage::load_selected(self.host.files(), &path, self.master_key.as_ref(), Some(root), Some(&self.globals), &mut false, row).map_err(|e| column_error(self.published.as_deref(), root, &path, &e))? {
            Stored::Value(Value::Vector(column)) => Ok(column),
            Stored::Value(Value::List(items)) => Ok(Column::Mixed(items)),
            Stored::Value(Value::Table(t)) => Ok(Column::NestedTable(t)),
            Stored::Value(_) => Err(type_error().in_frame(path.display().to_string())),
            Stored::Enumerated { domain, indices } => {
                let domain = self.domain(root, &domain, domains)?;
                if !valid_enum_indices(&domain, &indices) {
                    return Err(QError::new(ErrorKind::Domain).in_frame(path.display().to_string()));
                }
                Ok(Column::Enums(domain, indices))
            }
        }
    }

    /// Run `f` against one on-disk table directory while guaranteeing that
    /// every file read inside `f` comes from the same immutable directory
    /// generation. Recovers any pending intent first, pins the directory inode
    /// across `f`, and retries if a concurrent writer swaps the directory.
    pub(super) fn with_consistent_part<R>(
        &mut self,
        dir: &Path,
        mut f: impl FnMut(&mut Self) -> Result<R, QError>,
    ) -> Result<R, QError> {
        for _ in 0..MAX_CONSISTENT_RETRIES {
            self.recover_table_if_needed(dir)?;
            let files = self.host.files();
            let fd = match files.open_dir(dir) {
                Ok(fd) => fd,
                Err(e) if e.kind() == io::ErrorKind::Unsupported => return f(self),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    if self.has_pending_recovery(dir) { continue; }
                    /*
                     * Preserve the column-level q error for a missing partition.
                     * A publication may complete between these observations.
                     */
                    let result = f(self);
                    if let Err(column_error) = result
                        && self.host.files().stat(dir).is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
                        && !self.has_pending_recovery(dir)
                    {
                        return Err(column_error);
                    }
                    continue;
                }
                Err(e) => return Err(os_error(dir, &e)),
            };
            let start_id = match self.host.files().dir_identity(fd) {
                Ok(id) => id,
                Err(e) => {
                    let _ = self.host.files().close_dir(fd);
                    return Err(os_error(dir, &e));
                }
            };
            let result = f(self);
            let files = self.host.files();
            let current = files.identity(dir);
            let _ = files.close_dir(fd);
            match current {
                Ok(id) if id == start_id => return result,
                Ok(_) => continue,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(os_error(dir, &e)),
            }
        }
        Err(os_error(dir, &io::Error::other("table changed repeatedly during read")))
    }

    pub(super) fn partition_column_dict(&mut self, table: &DiskTable) -> Result<Value, QError> {
        let visible = self.filtered_disk_table(table);
        let selected = visible.as_ref().unwrap_or(table);
        let Layout::Partitioned { field, parts } = &selected.layout else { return Err(type_error()); };
        let mut domains = Domains::new();
        let data = if let Some((_, dir)) = parts.last() {
            let (mut cols, _) = self.query_columns(table, dir, &table.columns, &mut domains, None)?;
            table.columns.iter().map(|name| Value::column(cols.remove(name).expect("requested column"))).collect::<Vec<_>>()
        } else {
            self.empty_result(table, &table.columns, &mut domains)?.columns().iter().map(|(_, c)| Value::column(c.clone())).collect()
        };
        let Layout::Partitioned { parts: all, .. } = &table.layout else { unreachable!() };
        let view = self.published.as_ref().filter(|catalog| catalog.root == table.root)
            .and_then(|catalog| catalog.partition_view.as_ref());
        let mut values: Vec<_> = all.iter().filter(|(v, _)| view.is_none_or(|set| set.contains(&partition_order(v))))
            .map(|(v, _)| v.clone()).collect();
        values.dedup();
        let partition_values = Value::from_items(values);
        let names = ops::symbols(std::iter::once(Sym::from_name_key(field)).chain(table.columns.iter().map(|n| Sym::from_name_key(n))));
        ops::dict(names, Value::List(std::iter::once(partition_values).chain(data).collect()))
    }

    pub(super) fn splayed_scalar_index(&mut self, table: &DiskTable, index: &Value) -> Result<Value, QError> {
        let Layout::Splayed { dir, .. } = &table.layout else { return Err(type_error()) };
        self.with_consistent_part(dir, |db| {
            let mut domains = Domains::new();
            if let Value::Symbol(name) = index {
                let name = name.name_key();
                if !table.columns.iter().any(|c| c == name.as_ref()) {
                    return Ok(Value::Vector(Column::Longs(Default::default())));
                }
                return Ok(Value::column(db.read_column(&table.root, dir, &name, &mut domains)?));
            }
            let row = ops::as_long(index).ok_or_else(type_error)?;
            let mut cells = Vec::with_capacity(table.columns.len());
            for name in &table.columns {
                let mut row = row;
                let col = db.read_column_at(&table.root, dir, name, &mut domains, Some(&mut row))?;
                cells.push(match usize::try_from(row) {
                    Ok(i) if i < col.len() => col.item(i),
                    _ => col.null_item(),
                });
            }
            ops::dict(ops::symbols(table.columns.iter().map(|n| Sym::from_name_key(n))), Value::from_items(cells))
        })
    }

    fn query_columns(&mut self, table: &DiskTable, dir: &Path, names: &[String], domains: &mut Domains, filter_column: Option<&str>)
        -> Result<(HashMap<String, Column>, usize), QError>
    {
        if let Some(data) = self.mapped_part(table, dir) {
            let columns = names.iter().map(|name| {
                Ok((name.clone(), data.column(name).map_err(table_error)?.clone()))
            }).collect::<Result<_, QError>>()?;
            return Ok((columns, data.row_count()));
        }
        let (columns, rows, verified_domains) = self.with_consistent_part(dir, |db| {
            let mut attempt = domains.clone();
            let columns: HashMap<_, _> = names.iter().map(|name| {
                Ok((name.clone(), db.read_column(&table.root, dir, name, &mut attempt)?))
            }).collect::<Result<_, QError>>()?;
            let filter_height = filter_column.and_then(|name| columns.get(name)).map(Column::len);
            let height = filter_height.or_else(|| columns.values().next().map(Column::len));
            if filter_height.is_none() && columns.values().any(|c| Some(c.len()) != height) {
                return Err(QError::new(ErrorKind::Length).in_frame(dir.display().to_string()));
            }
            let rows = match height {
                Some(n) => n,
                None => db.part_rows_pinned(table, dir)?,
            };
            Ok((columns, rows, attempt))
        })?;
        *domains = verified_domains;
        Ok((columns, rows))
    }

    /// The row count of one part, from the header and length of its first
    /// column file.
    fn part_rows(&mut self, table: &DiskTable, dir: &Path) -> Result<usize, QError> {
        if let Some(data) = self.mapped_part(table, dir) { return Ok(data.row_count()); }
        self.with_consistent_part(dir, |db| db.part_rows_pinned(table, dir))
    }

    fn part_rows_pinned(&mut self, table: &DiskTable, dir: &Path) -> Result<usize, QError> {
        let Some(first) = table.columns.first() else { return Ok(0) };
        let path = dir.join(super::files::column_component(first)?);
        /*
         * Logical bytes and length, so an encoded column reads the header
         * it was written with; only its first block is decoded.
         */
        let (files, key) = (self.host.files(), self.master_key.as_ref());
        let (header, len) = crate::encoded::header(files, &path, key).map_err(|e| column_error(self.published.as_deref(), &table.root, &path, &e))?;
        /*
         * A sequential first column, such as a symbol vector whose count is
         * zero and whose symbols run to the end, is counted from its value;
         * fixed-width columns from their header and length.
         */
        if matches!(&header[..], [0xff, 0 | 1, ..]) {
            return match storage::load_stored_keyed(self.host.files(), &path, self.master_key.as_ref()).map_err(|e| column_error(self.published.as_deref(), &table.root, &path, &e))? {
                Stored::Value(value) => value.list_count().ok_or_else(|| type_error().in_frame(path.display().to_string())),
                Stored::Enumerated { indices, .. } => Ok(indices.len()),
            };
        }
        storage::flat_count(&header, len).map_err(|e| column_error(self.published.as_deref(), &table.root, &path, &e))
    }

    pub(super) fn disk_rows(&mut self, table: &DiskTable) -> Result<usize, QError> {
        let filtered = self.filtered_disk_table(table);
        let table = filtered.as_ref().unwrap_or(table);
        table.parts().into_iter().map(|(_, dir)| self.part_rows(table, dir)).sum()
    }

    /// Read a splayed table directory's manifest without acquiring locks.
    pub(super) fn splayed_unlocked(&mut self, dir: &Path, source: Sym) -> Result<Value, QError> {
        let columns = read_manifest(self.host.files(), dir)?;
        let root = dir.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new(".")).to_owned();
        let name = dir.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        Ok(Value::Disk(Arc::new(DiskTable { name, root, columns, layout: Layout::Splayed { dir: dir.to_owned(), source } })))
    }

    /// Load every column of an on-disk table. Columns of different lengths
    /// cannot form a table.
    pub(super) fn load_disk_table(&mut self, session: &mut Session, table: Arc<DiskTable>) -> Result<Value, QError> {
        let everything = QueryPlan {
            verb: QueryVerb::Select,
            distinct: false,
            limit: None,
            order: None,
            columns: Vec::new(),
            columns_as_dict: false,
            by: Vec::new(),
            by_as_dict: false,
            filters: Vec::new(),
            delete_cols: Vec::new(),
        };
        self.disk_query_plan(session, &everything, table)
    }

    /// An on-disk table as an ordinary value for verbs that need its data:
    /// a splayed table loads; a partitioned one cannot be used this way.
    pub(super) fn materialize(&mut self, session: &mut Session, value: Value) -> Result<Value, QError> {
        match value {
            Value::Disk(table) if matches!(table.layout, Layout::Splayed { .. }) => self.load_disk_table(session, table),
            Value::Disk(_) => Err(QError::with_text(ErrorKind::Other, "par")),
            value => Ok(value),
        }
    }

    /// Recognize a leading date=max date (or min date) over the visible
    /// partition labels. Evaluating it in each part would select every part.
    fn partition_extreme(&self, session: &Session, filter: &parse::Node, field: &str, schema: &[String]) -> Option<Builtin> {
        let Expr::Apply(comparison, operands) = &filter.expr else { return None };
        let [left, right] = operands.as_slice() else { return None };
        if self.resolve_unshadowed_builtin(session, comparison, schema) != Some(Builtin::Equal) { return None; }
        let is_field = |node: &parse::Node| matches!(&node.expr, Expr::Name(n) if n == field);
        let reduced = if is_field(left) { right } else if is_field(right) { left } else { return None };
        let Expr::Apply(function, input) = &reduced.expr else { return None };
        let [input] = input.as_slice() else { return None };
        if !is_field(input) { return None; }
        self.resolve_unshadowed_builtin(session, function, schema).filter(|b| matches!(b, Builtin::Min | Builtin::Max))
    }

    /// Run a query plan over an on-disk table. Each part opens only the columns
    /// its where clauses, by phrases, and select phrase name. Scalar partition
    /// filters prune partitions before any file is opened. Partitioned tables
    /// with combinable four-part aggregates stream partial state across
    /// partitions instead of concatenating all rows in memory.
    pub(super) fn disk_query_plan(&mut self, session: &mut Session, plan: &QueryPlan, table: Arc<DiskTable>) -> Result<Value, QError> {
        let table = self.filtered_disk_table(&table).map(Arc::new).unwrap_or(table);
        let schema = table.schema();
        if self.q41_partition_errors && matches!(table.layout, Layout::Partitioned { .. }) {
            if matches!(plan.verb, QueryVerb::Exec) {
                return Err(QError::new(ErrorKind::Nyi));
            }
            if matches!(plan.verb, QueryVerb::Select) && plan.columns.iter().any(|(_, node)| {
                matches!(&node.expr, Expr::Apply(head, args) if args.len() == 1
                    && self.resolve_unshadowed_builtin(session, head, &schema) == Some(Builtin::Med))
            }) {
                return Err(QError::with_text(ErrorKind::Other, "part"));
            }
        }
        let mut table = table;
        let mut remaining;
        let mut plan = plan;
        if let Layout::Partitioned { field, parts } = &table.layout
            && let Some(filter) = plan.filters.first()
            && let Some(extreme) = self.partition_extreme(session, filter, field, &schema)
            && let Some((label, _)) = if extreme == Builtin::Min { parts.first() } else { parts.last() }
        {
            // Equal-valued partitions in different segments all contribute.
            let parts = parts.iter().filter(|(v, _)| v == label).cloned().collect();
            let layout = Layout::Partitioned { field: field.clone(), parts };
            table = Arc::new(DiskTable { name: table.name.clone(), root: table.root.clone(), columns: table.columns.clone(), layout });
            remaining = plan.clone();
            remaining.filters.remove(0);
            plan = &remaining;
        }
        let field = table.field().map(str::to_owned);
        let deps = ScanColumns::prepare(plan, &schema, &table);
        let wanted = deps.wanted.as_slice();
        let track_i = deps.track_i;

        let mut start_part = 0usize;
        let mut domains = Domains::new();
        let mut pieces: Vec<Table> = Vec::new();
        let mut total_rows = 0usize;
        let mut selected_i: Vec<i64> = Vec::new();

        /*
         * Streaming four-part aggregation for partitioned tables (Decision C-1).
         * Eligible only when every `by` phrase is strictly row-wise elementwise
         * and every aggregate input references at least one column (or virtual `i`).
         */
        let can_fast_disk_agg = matches!(table.layout, Layout::Partitioned { .. })
            || (matches!(table.layout, Layout::Splayed { .. }) && !self.q41_partial_upsert);
        if can_fast_disk_agg
            && matches!(plan.verb, QueryVerb::Select | QueryVerb::Exec)
            && !plan.columns.is_empty()
            && !plan.distinct
        {
            let filters_pure = plan.filters.iter().all(|f| self.rowwise_expr_info(session, f, &schema, true).is_some());
            if filters_pure && !track_i && self.allow_direct_inputs()
                && let Some(result) = self.try_fast_partition_agg(session, plan, &table, &deps)?
            {
                return Ok(result);
            }
            if matches!(table.layout, Layout::Partitioned { .. }) {
                let by_streamable = plan.by.iter().all(|(_, node)| {
                    self.rowwise_expr_info(session, node, &schema, filters_pure).is_some()
                });
                if by_streamable {
                    let specs: Option<Vec<FastAggSpec>> = plan.columns.iter()
                        .map(|(_, node)| self.recognize_fast_agg(session, node, &schema, filters_pure))
                        .collect();
                    if let Some(specs) = specs {
                        match self.try_streaming_partition_agg(session, plan, &specs, &table, &deps)? {
                            StreamOutcome::Done(result) => return Ok(result),
                            StreamOutcome::Fallback {
                                next_part,
                                domains: carried_domains,
                                pieces: carried_pieces,
                                total_rows: carried_rows,
                                selected_i: carried_i,
                            } => {
                                start_part = next_part;
                                domains = carried_domains;
                                pieces = carried_pieces;
                                total_rows = carried_rows;
                                selected_i = carried_i;
                            }
                        }
                    }
                }
            }
        }

        'parts: for (value, dir) in table.parts().into_iter().skip(start_part) {
            /*
             * Prune partitions before opening files only for pure filters whose
             * scalar-broadcasting semantics on the partition column are known.
             * User functions and side-effecting predicates run once in row filtering.
             */
            let Some(active_filters) = self.active_filters(session, &plan.filters, &deps, field.as_deref(), value)?
                else { continue 'parts };
            let to_read = deps.active_reads(field.as_deref(), &active_filters);
            /*
             * A splayed predicate can select valid positions in a longer sibling
             * column after a q-compatible partial append. Check every gather below.
             */
            let filter_column = if self.q41_partial_upsert && matches!(table.layout, Layout::Splayed { .. }) {
                active_filters.first().and_then(|(_, needed, _)| needed.first()).map(String::as_str)
            } else { None };
            let (loaded, row_count) = self.query_columns(&table, dir, &to_read, &mut domains, filter_column)?;

            let part = Part {
                stored: &loaded,
                height: row_count,
                label: field.as_deref().zip(value),
                partial: filter_column.is_some(),
            };
            let selected = part.filtered(self, session, &active_filters)?;
            let selection = part.selection(selected.as_ref());
            if matches!(selection, Rows::Selected([]) | Rows::FullMatch(0)) {
                continue 'parts;
            }
            if !wanted.is_empty() {
                pieces.push(part.table(wanted, selection)?);
            }
            total_rows += selection.len();
            if track_i {
                extend_ordinals(&mut selected_i, selection);
            }
        }
        let mut pieces = pieces.into_iter();
        let combined = match pieces.next() {
            Some(mut combined) => {
                for piece in pieces {
                    if combined.row_count() == 0 || piece.row_count() == 0 {
                        combined.check_append_schema(&piece).map_err(table_error)?;
                        if combined.row_count() == 0 { combined = piece; }
                    } else {
                        combined.append(piece).map_err(table_error)?;
                    }
                }
                combined
            }
            None if wanted.is_empty() => Table::new(Vec::new()).map_err(table_error)?,
            None => self.empty_result(&table, wanted, &mut domains)?,
        };
        // The rows are filtered; execute the projection/grouping in memory.
        let mut projection = plan.clone();
        projection.filters.clear();
        let override_rows = wanted.is_empty().then_some(total_rows);
        let virtual_i = track_i.then_some(selected_i.as_slice());
        self.query_table_with_count(session, &projection, Arc::new(combined), 0, override_rows, virtual_i)
    }

    /// Pure AST pre-check so non-aggregate queries never open partition files
    /// speculatively in `try_fast_partition_agg` before falling back.
    fn is_fast_partition_agg_syntax(
        &self,
        session: &Session,
        node: &parse::Node,
        schema: &[String],
        stored: &BTreeSet<String>,
        allow_first_last: bool,
    ) -> bool {
        let is_stored_col = |n: &parse::Node| {
            matches!(&n.expr, Expr::Name(name) if name != "i" && !name.contains('.') && stored.contains(name))
        };
        let Expr::Apply(callable, args) = &node.expr else {
            return false;
        };
        let Some(b) = self.resolve_unshadowed_builtin(session, callable, schema) else {
            return false;
        };
        match (b, args.as_slice()) {
            (Builtin::Count, [arg]) => {
                matches!(&arg.expr, Expr::Name(n) if n == "i") || is_stored_col(arg)
            }
            (Builtin::Sum, [arg]) => {
                if is_stored_col(arg) {
                    return true;
                }
                let Expr::Apply(inner_op, inner_args) = &arg.expr else {
                    return false;
                };
                self.resolve_unshadowed_builtin(session, inner_op, schema) == Some(Builtin::Multiply)
                    && matches!(inner_args.as_slice(), [lhs, rhs] if is_stored_col(lhs) && is_stored_col(rhs))
            }
            (Builtin::Wsum | Builtin::Wavg, [w, v]) => is_stored_col(w) && is_stored_col(v),
            (
                Builtin::Avg
                | Builtin::Min
                | Builtin::Max
                | Builtin::Var
                | Builtin::Svar
                | Builtin::Dev
                | Builtin::Sdev,
                [arg],
            ) => is_stored_col(arg),
            (Builtin::First | Builtin::Last, [arg]) => allow_first_last && is_stored_col(arg),
            _ => false,
        }
    }

    fn is_fast_partition_filter_syntax(
        &self,
        session: &Session,
        filter: &parse::Node,
        schema: &[String],
        stored: &BTreeSet<String>,
        field: Option<&str>,
    ) -> bool {
        if let Some(f) = field
            && self.is_prunable_partition_filter(session, filter, f)
        {
            return true;
        }
        let is_stored_col = |n: &parse::Node| {
            matches!(&n.expr, Expr::Name(name) if name != "i" && !name.contains('.') && stored.contains(name))
        };
        let Expr::Apply(op_node, args) = &filter.expr else {
            return false;
        };
        let Some(b) = self.resolve_unshadowed_builtin(session, op_node, schema) else {
            return false;
        };
        let [lhs, rhs] = args.as_slice() else {
            return false;
        };
        if b == Builtin::Within {
            return is_stored_col(lhs)
                && matches!(
                    &rhs.expr,
                    Expr::Lit(Value::Vector(c)) if c.len() == 2
                )
                || (is_stored_col(lhs)
                    && matches!(
                        &rhs.expr,
                        Expr::List(items) if items.len() == 2 && items.iter().all(|i| matches!(i.expr, Expr::Lit(_)))
                    ));
        }
        matches!(
            b,
            Builtin::Equal
                | Builtin::NotEqual
                | Builtin::Less
                | Builtin::LessEqual
                | Builtin::Greater
                | Builtin::GreaterEqual
        ) && ((is_stored_col(lhs) && matches!(rhs.expr, Expr::Lit(_)))
            || (is_stored_col(rhs) && matches!(lhs.expr, Expr::Lit(_))))
    }

    /// Zero-allocation, parallel SIMD fast path for partitioned HDB queries:
    /// - Ungrouped & partition-key-grouped fused scans (e.g. `select sum qty where sym=\`S0`,
    ///   `select sum px*qty`, `select sum px*qty by date`) with zero `Column::resolved()` or
    ///   intermediate expression vectors.
    /// - Single-column direct-indexed grouped scans (e.g. `select sum qty, sum px*qty by sym`)
    ///   accumulating directly into L1-resident slot arrays across all partitions.
    fn try_fast_partition_agg(
        &mut self,
        session: &mut Session,
        plan: &QueryPlan,
        table: &DiskTable,
        deps: &ScanColumns,
    ) -> Result<Option<Value>, QError> {
        let schema = table.schema();
        let field = table.field().map(str::to_owned);
        if !plan.filters.iter().all(|f| {
            self.is_fast_partition_filter_syntax(session, f, &schema, &deps.stored, field.as_deref())
        }) {
            return Ok(None);
        }
        let by_partition = matches!(plan.by.as_slice(), [(_, node)]
            if matches!(&node.expr, Expr::Name(name) if Some(name.as_str()) == field.as_deref()))
            && field.as_ref().is_some_and(|name| !deps.stored.contains(name));

        if !plan.has_by() || by_partition {
            if !plan.columns.iter().all(|(_, node)| {
                self.is_fast_partition_agg_syntax(session, node, &schema, &deps.stored, true)
            }) {
                return Ok(None);
            }
            return self.try_fast_partition_fused(session, plan, table, deps, &schema, field.as_deref(), by_partition);
        }

        if let [(_, by_node)] = plan.by.as_slice()
            && let Expr::Name(by_col_name) = &by_node.expr
            && by_col_name != "i"
            && !by_col_name.contains('.')
            && deps.stored.contains(by_col_name)
            && plan.columns.iter().all(|(_, node)| {
                self.is_fast_partition_agg_syntax(session, node, &schema, &deps.stored, false)
            })
        {
            return self.try_fast_partition_grouped(
                session,
                plan,
                table,
                deps,
                &schema,
                field.as_deref(),
                by_col_name,
            );
        }

        Ok(None)
    }

    #[allow(clippy::too_many_arguments)]
    fn try_fast_partition_fused(
        &mut self,
        session: &mut Session,
        plan: &QueryPlan,
        table: &DiskTable,
        deps: &ScanColumns,
        schema: &[String],
        field: Option<&str>,
        by_partition: bool,
    ) -> Result<Option<Value>, QError> {
        let wanted = deps.wanted.as_slice();
        let by_names: Vec<String> = plan.by.iter().map(|(n, _)| n.clone().unwrap_or_else(|| "x".into())).collect();
        let col_names: Vec<String> = plan.columns.iter().map(|(n, _)| n.clone().unwrap_or_else(|| "x".into())).collect();
        if plan.verb == QueryVerb::Select && by_partition {
            check_dup_col_group(&by_names, &col_names)?;
        }

        let threads = pool::query_threads(self.worker_limit);
        let mut domains = Domains::new();
        let mut surviving_parts = 0usize;
        let mut wanted_protos: Option<Vec<(String, Column)>> = None;
        let mut global_partials: Option<Vec<fused::Partial>> = None;
        let mut group_keys: Vec<Value> = Vec::new();
        let mut group_partials: Vec<Vec<fused::Partial>> = Vec::new();

        let parts = table.parts();
        let mut empty_prototype = None;
        'parts: for (part_index, &(value, dir)) in parts.iter().enumerate() {
            let Some(active_filters) = self.active_filters(session, &plan.filters, deps, field, value)?
                else { continue 'parts };
            if active_filters.iter().any(|(_, names, uses_i)| {
                *uses_i || names.iter().any(|n| !deps.stored.contains(n))
            }) {
                if surviving_parts == 0 {
                    return Ok(None);
                }
                return Err(type_error());
            }
            let to_read = deps.active_reads(field, &active_filters);
            let (loaded, row_count) = self.query_columns(table, dir, &to_read, &mut domains, None)?;
            // If this is the last physical part, its validated columns can
            // type an empty result. Do not use an earlier part when the last
            // one is pruned, virtual, or supplies a partition field.
            if part_index + 1 == parts.len() && surviving_parts == 0 && !wanted.is_empty()
                && wanted.iter().all(|n| field != Some(n.as_str()) && loaded.contains_key(n))
            {
                empty_prototype = Some(wanted.iter().map(|n| (n.clone(), loaded[n].select_rows(&[]))).collect());
            }
            if row_count == 0 {
                continue 'parts;
            }

            let find_col = |node: &parse::Node| -> Option<&Column> {
                let Expr::Name(name) = &node.expr else { return None };
                if name == "i" || name.contains('.') {
                    return None;
                }
                loaded.get(name)
            };

            let mut preds = Vec::with_capacity(active_filters.len());
            let mut all_preds_parsed = true;
            for &(filter, _, _) in &active_filters {
                match self.parse_fused_pred(session, filter, schema, &find_col) {
                    Some(p) => preds.push(p),
                    None => {
                        all_preds_parsed = false;
                        break;
                    }
                }
            }

            let (part_partials, matched) = if all_preds_parsed {
                let mut range = 0..row_count;
                let mut active_preds = Vec::with_capacity(preds.len());
                for pred in preds {
                    if !pred.narrow_sorted(&mut range) {
                        active_preds.push(pred);
                    }
                }
                if range.is_empty() {
                    continue 'parts;
                }
                let mut specs = Vec::with_capacity(plan.columns.len());
                for (_, node) in &plan.columns {
                    match self.parse_fused_agg(session, node, schema, &find_col) {
                        Some(s) => specs.push(s),
                        None => {
                            if surviving_parts == 0 {
                                return Ok(None);
                            }
                            let any = active_preds.is_empty()
                                || (range.start..range.end)
                                    .any(|row| active_preds.iter().all(|p| p.test(row)));
                            if !any {
                                continue 'parts;
                            }
                            return Err(type_error());
                        }
                    }
                }
                fused::eval_fused_partials(&active_preds, &specs, range, threads)
            } else {
                if surviving_parts == 0 {
                    return Ok(None);
                }
                let part = Part {
                    stored: &loaded,
                    height: row_count,
                    label: field.zip(value),
                    partial: false,
                };
                let selected = part.filtered(self, session, &active_filters)?;
                let selection = part.selection(selected.as_ref());
                if selection.len() == 0 {
                    continue 'parts;
                }
                if let Some(ref protos) = wanted_protos {
                    for (name, proto) in protos {
                        if !proto.same_type(&loaded[name]) {
                            return Err(type_error());
                        }
                    }
                }
                let mut specs = Vec::with_capacity(plan.columns.len());
                for (_, node) in &plan.columns {
                    let Some(s) = self.parse_fused_agg(session, node, schema, &find_col) else {
                        return Err(type_error());
                    };
                    specs.push(s);
                }
                let mut partials: Vec<fused::Partial> = specs.iter().map(fused::Partial::empty).collect();
                match selection {
                    Rows::All(n) | Rows::FullMatch(n) => {
                        for row in 0..n {
                            for (p, s) in partials.iter_mut().zip(&specs) {
                                p.push(s, row);
                            }
                        }
                    }
                    Rows::Selected(rows) => {
                        for &row in rows {
                            for (p, s) in partials.iter_mut().zip(&specs) {
                                p.push(s, row);
                            }
                        }
                    }
                }
                (partials, true)
            };

            if !matched {
                continue 'parts;
            }
            if let Some(ref protos) = wanted_protos {
                for (name, proto) in protos {
                    if !proto.same_type(&loaded[name]) {
                        return Err(type_error());
                    }
                }
            } else {
                wanted_protos = Some(
                    wanted
                        .iter()
                        .filter(|n| deps.stored.contains(*n))
                        .map(|n| (n.clone(), loaded[n].select_rows(&[])))
                        .collect(),
                );
            }
            surviving_parts += 1;

            if !by_partition {
                match &mut global_partials {
                    None => global_partials = Some(part_partials),
                    Some(acc) => {
                        for (dst, src) in acc.iter_mut().zip(part_partials) {
                            dst.combine(src);
                        }
                    }
                }
            } else {
                let label = value.expect("partitioned aggregate");
                if group_keys.last().is_none_or(|k| !ops::matches(k, label)) {
                    group_keys.push(label.clone());
                    group_partials.push(part_partials);
                } else {
                    let acc = group_partials.last_mut().expect("nonempty");
                    for (dst, src) in acc.iter_mut().zip(part_partials) {
                        dst.combine(src);
                    }
                }
            }
        }

        if surviving_parts == 0 {
            let empty = if wanted.is_empty() {
                Table::new(Vec::new()).map_err(table_error)?
            } else if let Some(columns) = empty_prototype {
                Table::new(columns).map_err(table_error)?
            } else {
                self.empty_result(table, wanted, &mut domains)?
            };
            let mut proj = plan.clone();
            proj.filters.clear();
            return Ok(Some(self.query_table_with_count(
                session,
                &proj,
                Arc::new(empty),
                0,
                Some(0),
                None,
            )?));
        }

        if !by_partition {
            let finished = col_names
                .into_iter()
                .zip(global_partials.expect("surviving").into_iter().map(fused::Partial::finish))
                .map(|(name, value)| (Some(name), value))
                .collect();
            return Self::project_ungrouped(plan, finished, true).map(Some);
        }

        let mut order: Vec<usize> = (0..group_keys.len()).collect();
        order.sort_by(|&a, &b| ops::order::cmp(&group_keys[a], &group_keys[b]));
        let key_col = Column::from_values(order.iter().map(|&g| group_keys[g].clone()).collect());
        let key_cols = vec![(by_names[0].clone(), key_col)];
        let key_side = if plan.verb == QueryVerb::Select && plan.by_as_dict {
            Value::Table(Arc::new(
                Table::with_any_names(key_cols)
                    .map_err(table_error)?
                    .with_attr(Attr::None),
            ))
        } else {
            sorted_key_side(key_cols, plan.by_as_dict)?
        };
        let mut per_col: Vec<Vec<Value>> = (0..col_names.len())
            .map(|_| Vec::with_capacity(order.len()))
            .collect();
        let mut finished_rows: Vec<Option<Vec<Value>>> = group_partials
            .into_iter()
            .map(|row| Some(row.into_iter().map(fused::Partial::finish).collect()))
            .collect();
        for g in order {
            let vals = finished_rows[g].take().expect("unique group");
            for (dst, v) in per_col.iter_mut().zip(vals) {
                dst.push(v);
            }
        }
        let finished_cols: Vec<(String, Value)> = col_names
            .into_iter()
            .zip(per_col.into_iter().map(Value::from_items))
            .collect();
        if plan.verb == QueryVerb::Exec && !plan.columns_as_dict && finished_cols.len() == 1 {
            return Ok(Some(ops::dict(
                key_side,
                finished_cols.into_iter().next().expect("one").1,
            )?));
        }
        let val_cols: Vec<(String, Column)> = finished_cols
            .into_iter()
            .map(|(n, v)| Ok((n, Column::of_list(v).ok_or_else(type_error)?)))
            .collect::<Result<Vec<_>, QError>>()?;
        let val_table = Value::Table(Arc::new(Table::with_any_names(val_cols).map_err(table_error)?));
        let out = ops::dict(key_side, val_table)?;
        Ok(Some(apply_sort_and_limit(
            out,
            plan.order.as_ref(),
            plan.limit.as_ref(),
        )?))
    }

    #[allow(clippy::too_many_arguments)]
    fn try_fast_partition_grouped(
        &mut self,
        session: &mut Session,
        plan: &QueryPlan,
        table: &DiskTable,
        deps: &ScanColumns,
        schema: &[String],
        field: Option<&str>,
        by_col_name: &str,
    ) -> Result<Option<Value>, QError> {
        enum GlobalKey {
            Enum(Arc<Domain>, usize),
            Sym(usize),
            Bool,
            Byte(bool),
        }

        let wanted = deps.wanted.as_slice();
        let by_names: Vec<String> = plan.by.iter().map(|(n, _)| n.clone().unwrap_or_else(|| "x".into())).collect();
        let col_names: Vec<String> = plan.columns.iter().map(|(n, _)| n.clone().unwrap_or_else(|| "x".into())).collect();
        if plan.verb == QueryVerb::Select {
            check_dup_col_group(&by_names, &col_names)?;
        }

        let threads = pool::query_threads(self.worker_limit);
        let mut domains = Domains::new();
        let mut surviving_parts = 0usize;
        let mut wanted_protos: Option<Vec<(String, Column)>> = None;
        let mut global_key: Option<GlobalKey> = None;
        let mut global_seen: Vec<u64> = Vec::new();
        let mut global_bufs: Vec<grouped::AggBuf> = Vec::new();

        'parts: for (value, dir) in table.parts() {
            let Some(active_filters) = self.active_filters(session, &plan.filters, deps, field, value)?
                else { continue 'parts };
            if active_filters.iter().any(|(_, names, uses_i)| {
                *uses_i || names.iter().any(|n| !deps.stored.contains(n))
            }) {
                if surviving_parts == 0 {
                    return Ok(None);
                }
                return Err(type_error());
            }
            let to_read = deps.active_reads(field, &active_filters);
            let (loaded, row_count) = self.query_columns(table, dir, &to_read, &mut domains, None)?;
            if row_count == 0 {
                continue 'parts;
            }

            let find_all = |node: &parse::Node| -> Option<&Column> {
                let Expr::Name(name) = &node.expr else { return None };
                if name == "i" || name.contains('.') {
                    return None;
                }
                loaded.get(name)
            };
            let find_agg_col = |node: &parse::Node| -> Option<&Column> {
                let c = find_all(node)?;
                (!matches!(c, Column::Mixed(_) | Column::Enums(..) | Column::NestedTable(_)))
                    .then_some(c)
            };

            // Parse active row filters (if any).
            let mut preds = Vec::with_capacity(active_filters.len());
            for &(filter, _, _) in &active_filters {
                match self.parse_fused_pred(session, filter, schema, &find_all) {
                    Some(p) => preds.push(p),
                    None => {
                        if surviving_parts == 0 {
                            return Ok(None);
                        }
                        return Err(type_error());
                    }
                }
            }
            let mut range = 0..row_count;
            let mut active_preds = Vec::with_capacity(preds.len());
            for pred in preds {
                if !pred.narrow_sorted(&mut range) {
                    active_preds.push(pred);
                }
            }
            if range.is_empty() {
                continue 'parts;
            }

            // Validate/match grouping key column and parse aggregates.
            let by_col = &loaded[by_col_name];
            let part_dkey = match (&global_key, by_col) {
                (None, Column::Enums(dom, ords)) if grouped::enum_domain_is_direct(dom) => {
                    Some(grouped::DirectKey::Enum(dom, ords, dom.symbols.len() + 1))
                }
                (Some(GlobalKey::Enum(gdom, slots)), Column::Enums(dom, ords))
                    if Arc::ptr_eq(gdom, dom) || gdom == dom =>
                {
                    Some(grouped::DirectKey::Enum(dom, ords, *slots))
                }
                (None, Column::Symbols(xs)) if Sym::max_id() <= grouped::DIRECT_SYM_LIMIT => {
                    Some(grouped::DirectKey::Sym(xs, crate::sym::SymSpan::global()))
                }
                (Some(GlobalKey::Sym(_)), Column::Symbols(xs)) => {
                    Some(grouped::DirectKey::Sym(xs, crate::sym::SymSpan::global()))
                }
                (None | Some(GlobalKey::Bool), Column::Bools(xs)) => {
                    Some(grouped::DirectKey::Bool(xs))
                }
                (None | Some(GlobalKey::Byte(false)), Column::Bytes(xs)) => {
                    Some(grouped::DirectKey::Byte(xs))
                }
                (None | Some(GlobalKey::Byte(true)), Column::Chars(xs)) => {
                    Some(grouped::DirectKey::Byte(xs))
                }
                _ => None,
            };

            let Some(dkey) = part_dkey else {
                if surviving_parts == 0 {
                    return Ok(None);
                }
                let any = active_preds.is_empty()
                    || (range.start..range.end)
                        .any(|row| active_preds.iter().all(|p| p.test(row)));
                if !any {
                    continue 'parts;
                }
                return Err(type_error());
            };

            let mut aggs = Vec::with_capacity(plan.columns.len());
            for (_, node) in &plan.columns {
                match self.parse_group_agg(session, node, schema, &find_agg_col, false) {
                    Some(a) if !matches!(a, grouped::GroupAgg::First(_) | grouped::GroupAgg::Last(_)) => {
                        aggs.push(a);
                    }
                    _ => {
                        if surviving_parts == 0 {
                            return Ok(None);
                        }
                        let any = active_preds.is_empty()
                            || (range.start..range.end)
                                .any(|row| active_preds.iter().all(|p| p.test(row)));
                        if !any {
                            continue 'parts;
                        }
                        return Err(type_error());
                    }
                }
            }

            let dom = dkey.domain();
            let words = dom.div_ceil(64);
            let bytes_per_thread: usize = aggs
                .iter()
                .map(|a| dom.saturating_mul(grouped::AggBuf::slot_bytes(a)))
                .fold(words * 8, usize::saturating_add);
            let direct_threads = if crate::memory::fits_scratch(bytes_per_thread.saturating_mul(threads)) {
                threads
            } else if crate::memory::fits_scratch(bytes_per_thread) {
                1
            } else {
                if surviving_parts == 0 {
                    return Ok(None);
                }
                1
            };

            // Execute this partition across P-cores into per-thread direct buffers.
            let (part_seen, part_bufs): (Vec<u64>, Vec<grouped::AggBuf>) =
                if active_preds.is_empty()
                    && range.start == 0
                    && matches!(
                        (&dkey, aggs.as_slice()),
                        (grouped::DirectKey::Enum(..), [grouped::GroupAgg::SumLong(_)])
                    )
                {
                    let (grouped::DirectKey::Enum(_, ords, slots), [grouped::GroupAgg::SumLong(qtys)]) =
                        (&dkey, aggs.as_slice())
                    else {
                        unreachable!()
                    };
                    let (sums, seen) = grouped::run_direct_enum_sum_long_parts(
                        ords,
                        qtys,
                        None,
                        range.len(),
                        *slots,
                        direct_threads,
                    );
                    (seen, vec![grouped::AggBuf::SumLong(sums)])
                } else if active_preds.is_empty() {
                    let base_offset = range.start;
                    let parts = pool::map_chunks(range.len(), 64, 65_536, direct_threads, |r| {
                        let mut seen = vec![0u64; words];
                        let mut bufs: Vec<grouped::AggBuf> = aggs
                            .iter()
                            .map(|a| grouped::AggBuf::new_sized(a, dom))
                            .collect();
                        let mut gids = [0u32; grouped::BLOCK];
                        let mut pos = base_offset + r.start;
                        let end = base_offset + r.end;
                        while pos < end {
                            let b_len = (end - pos).min(grouped::BLOCK);
                            dkey.fill_block(pos, &mut gids[..b_len], &mut seen);
                            for (buf, spec) in bufs.iter_mut().zip(&aggs) {
                                buf.update_block_contig(spec, &gids[..b_len], pos);
                            }
                            pos += b_len;
                        }
                        (seen, bufs)
                    });
                    let mut iter = parts.into_iter();
                    let (mut seen, mut bufs) = iter.next().unwrap();
                    for (b, other_bufs) in iter {
                        for (dst, src) in seen.iter_mut().zip(b) {
                            *dst |= src;
                        }
                        for (dst_buf, src_buf) in bufs.iter_mut().zip(other_bufs) {
                            dst_buf.merge_direct(src_buf);
                        }
                    }
                    (seen, bufs)
                } else {
                    let base_offset = range.start;
                    let parts = pool::map_chunks(range.len(), 64, 65_536, direct_threads, |r| {
                        let mut seen = vec![0u64; words];
                        let mut bufs: Vec<grouped::AggBuf> = aggs
                            .iter()
                            .map(|a| grouped::AggBuf::new_sized(a, dom))
                            .collect();
                        let mut gids = [0u32; grouped::BLOCK];
                        let mut row_buf = [0usize; grouped::BLOCK];
                        let mut n = 0usize;
                        let start = base_offset + r.start;
                        let end = base_offset + r.end;
                        for row in start..end {
                            if active_preds.iter().all(|p| p.test(row)) {
                                let id = match dkey {
                                    grouped::DirectKey::Enum(_, ords, slots) => {
                                        let u = ords[row] as u32;
                                        if u < (slots - 1) as u32 { u + 1 } else { 0 }
                                    }
                                    grouped::DirectKey::Sym(xs, _) => xs[row].raw_id(),
                                    grouped::DirectKey::Bool(xs) => u32::from(xs[row]),
                                    grouped::DirectKey::Byte(xs) => u32::from(xs[row]),
                                    _ => unreachable!(),
                                };
                                grouped::mark_seen(&mut seen, id as usize);
                                gids[n] = id;
                                row_buf[n] = row;
                                n += 1;
                                if n == grouped::BLOCK {
                                    for (buf, spec) in bufs.iter_mut().zip(&aggs) {
                                        buf.update_block_indexed(spec, &gids[..n], &row_buf[..n]);
                                    }
                                    n = 0;
                                }
                            }
                        }
                        if n > 0 {
                            for (buf, spec) in bufs.iter_mut().zip(&aggs) {
                                buf.update_block_indexed(spec, &gids[..n], &row_buf[..n]);
                            }
                        }
                        (seen, bufs)
                    });
                    let mut iter = parts.into_iter();
                    let (mut seen, mut bufs) = iter.next().unwrap();
                    for (b, other_bufs) in iter {
                        for (dst, src) in seen.iter_mut().zip(b) {
                            *dst |= src;
                        }
                        for (dst_buf, src_buf) in bufs.iter_mut().zip(other_bufs) {
                            dst_buf.merge_direct(src_buf);
                        }
                    }
                    (seen, bufs)
                };

            if part_seen.iter().all(|&w| w == 0) {
                continue 'parts;
            }

            if let Some(ref protos) = wanted_protos {
                for (name, proto) in protos {
                    if !proto.same_type(&loaded[name]) {
                        return Err(type_error());
                    }
                }
            } else {
                wanted_protos = Some(
                    wanted
                        .iter()
                        .filter(|n| deps.stored.contains(*n))
                        .map(|n| (n.clone(), loaded[n].select_rows(&[])))
                        .collect(),
                );
            }
            surviving_parts += 1;

            if global_key.is_none() {
                global_key = Some(match by_col {
                    Column::Enums(dom, _) => GlobalKey::Enum(Arc::clone(dom), dom.symbols.len() + 1),
                    Column::Symbols(_) => GlobalKey::Sym(dom),
                    Column::Bools(_) => GlobalKey::Bool,
                    Column::Bytes(_) => GlobalKey::Byte(false),
                    Column::Chars(_) => GlobalKey::Byte(true),
                    _ => unreachable!(),
                });
                global_seen = part_seen;
                global_bufs = part_bufs;
            } else {
                if let Some(GlobalKey::Sym(ref mut gdom)) = global_key
                    && dom > *gdom
                {
                    *gdom = dom;
                    global_seen.resize(words, 0);
                    for buf in &mut global_bufs {
                        buf.ensure_len(dom);
                    }
                }
                for (dst, src) in global_seen.iter_mut().zip(part_seen) {
                    *dst |= src;
                }
                for (dst_buf, src_buf) in global_bufs.iter_mut().zip(part_bufs) {
                    dst_buf.merge_direct(src_buf);
                }
            }
        }

        if surviving_parts == 0 {
            let empty = if wanted.is_empty() {
                Table::new(Vec::new()).map_err(table_error)?
            } else {
                self.empty_result(table, wanted, &mut domains)?
            };
            let mut proj = plan.clone();
            proj.filters.clear();
            return Ok(Some(self.query_table_with_count(
                session,
                &proj,
                Arc::new(empty),
                0,
                Some(0),
                None,
            )?));
        }

        let mut order = grouped::active_ids(&global_seen);
        let key_col = match global_key.expect("surviving") {
            GlobalKey::Enum(domain, _) => {
                order.sort_unstable_by(|&a, &b| {
                    grouped::enum_slot_sym(&domain, a).cmp(&grouped::enum_slot_sym(&domain, b))
                });
                let ords: Vec<i32> = order
                    .iter()
                    .map(|&id| if id == 0 { i32::MIN } else { (id - 1) as i32 })
                    .collect();
                Column::Enums(domain, ords.into())
            }
            GlobalKey::Sym(_) => {
                order.sort_unstable_by(|&a, &b| {
                    Sym::from_raw(a as u32).cmp(&Sym::from_raw(b as u32))
                });
                Column::Symbols(order.iter().map(|&id| Sym::from_raw(id as u32)).collect())
            }
            GlobalKey::Bool => Column::Bools(order.iter().map(|&id| id != 0).collect()),
            GlobalKey::Byte(is_char) => {
                let vals: Vec<u8> = order.iter().map(|&id| id as u8).collect();
                if is_char {
                    Column::Chars(vals.into())
                } else {
                    Column::Bytes(vals.into())
                }
            }
        };

        let key_cols = vec![(by_names[0].clone(), key_col)];
        let merged_enum =
            surviving_parts > 1 && matches!(key_cols.as_slice(), [(_, Column::Enums(..))]);
        let key_side = if plan.verb == QueryVerb::Select && plan.by_as_dict && merged_enum {
            Value::Table(Arc::new(
                Table::with_any_names(key_cols)
                    .map_err(table_error)?
                    .with_attr(Attr::Sorted),
            ))
        } else {
            sorted_key_side(key_cols, plan.by_as_dict)?
        };

        let out_cols: Vec<Column> = global_bufs
            .into_iter()
            .map(|buf| buf.finish_value_only(&order))
            .collect();

        if plan.verb == QueryVerb::Exec && !plan.columns_as_dict && out_cols.len() == 1 {
            return Ok(Some(ops::dict(
                key_side,
                Value::column(out_cols.into_iter().next().expect("one")),
            )?));
        }
        let val_cols: Vec<(String, Column)> = col_names.into_iter().zip(out_cols).collect();
        let val_table = Value::Table(Arc::new(Table::with_any_names(val_cols).map_err(table_error)?));
        let out = ops::dict(key_side, val_table)?;
        Ok(Some(apply_sort_and_limit(
            out,
            plan.order.as_ref(),
            plan.limit.as_ref(),
        )?))
    }

    /// Stream combinable four-part aggregates across partitions without
    /// concatenating every partition's rows into memory. Validates stored and
    /// evaluated column types across partitions and falls back cleanly on the
    /// first surviving partition without re-evaluating `where` predicates.
    fn try_streaming_partition_agg(
        &mut self,
        session: &mut Session,
        plan: &QueryPlan,
        specs: &[FastAggSpec],
        table: &DiskTable,
        deps: &ScanColumns,
    ) -> Result<StreamOutcome, QError> {
        let wanted = deps.wanted.as_slice();
        let track_i = deps.track_i;
        let by_names: Vec<String> = plan.by.iter().map(|(n, _)| n.clone().unwrap_or_else(|| "x".into())).collect();
        let col_names: Vec<String> = plan.columns.iter().map(|(n, _)| n.clone().unwrap_or_else(|| "x".into())).collect();
        if plan.verb == QueryVerb::Select && plan.has_by() {
            check_dup_col_group(&by_names, &col_names)?;
        }

        let schema = table.schema();
        let field = table.field().map(str::to_owned);
        let by_partition = matches!(plan.by.as_slice(), [(_, node)]
            if matches!(&node.expr, Expr::Name(name) if Some(name.as_str()) == field.as_deref()));
        let operands: Vec<_> = specs.iter().map(|spec| match &spec.input {
            FastAggInput::Unary(a) => ClauseColumns::bind(&schema, &[a]),
            FastAggInput::Binary(a,b) => ClauseColumns::bind(&schema, &[a,b]),
        }).collect();

        let mut domains = Domains::new();
        /*
         * Global grouped state: keys stored as row `Vec<Value>` (in encounter order)
         * plus one `AggState` per requested aggregate column.
         */
        let mut surviving_parts = 0usize;
        let mut group_keys: Vec<Vec<Value>> = Vec::new();
        let mut results = PartitionResults::default();
        let mut template: Option<Vec<AggState>> = None;
        let mut wanted_protos: Option<Vec<(String, Column)>> = None;
        let mut by_protos: Option<Vec<Column>> = None;
        let mut input_protos: Option<Vec<(Column, Option<Column>)>> = None;
        let mut key_buckets = ops::order::RowCandidates::default();

        let build_fallback = |part_idx: usize,
                              part: &Part<'_>,
                              rows: Rows<'_>,
                              domains: Domains| -> Result<StreamOutcome, QError> {
            let mut pieces = Vec::new();
            if !wanted.is_empty() {
                pieces.push(part.table(wanted, rows)?);
            }
            let mut selected_i = Vec::new();
            if track_i {
                extend_ordinals(&mut selected_i, rows);
            }
            Ok(StreamOutcome::Fallback {
                next_part: part_idx + 1,
                domains,
                pieces,
                total_rows: rows.len(),
                selected_i,
            })
        };

        'parts: for (part_idx, (value, dir)) in table.parts().into_iter().enumerate() {
            let Some(active_filters) = self.active_filters(session, &plan.filters, deps, field.as_deref(), value)?
                else { continue 'parts };
            let to_read = deps.active_reads(field.as_deref(), &active_filters);
            let (loaded, row_count) = self.query_columns(table, dir, &to_read, &mut domains, None)?;

            let part = Part {
                stored: &loaded,
                height: row_count,
                label: field.as_deref().zip(value),
                partial: false,
            };
            /*
             * A whole fixed-width operand has the same payload after an
             * identity gather. Keep mixed collapse and computed expressions
             * on the ordinary path, with original scope and alias counts.
             */
            let direct_name = |arg: &parse::Node| matches!(&arg.expr, Expr::Name(name) if part.plain_field(name).is_some());
            let count_i = |spec: &FastAggSpec| {
                matches!(spec.kind, FastAggKind::Count)
                    && matches!(&spec.input, FastAggInput::Unary(arg) if matches!(&arg.expr, Expr::Name(n) if n == "i"))
            };
            // The physical label already supplies the sole key for every row in this part.
            let label_group = by_partition
                && value.is_some()
                && field
                    .as_ref()
                    .is_some_and(|name| !deps.stored.contains(name));
            let direct_keys = !plan.has_by()
                || label_group
                || (self.allow_direct_inputs() && plan.by.iter().all(|(_, arg)| direct_name(arg)));
            let selected = part.filtered(self, session, &active_filters)?;
            let selection = part.selection(selected.as_ref());
            let part_len = selection.len();
            if part_len == 0 { continue 'parts; }
            let whole = match selection {
                Rows::All(_) => true,
                Rows::FullMatch(_) => self.allow_direct_inputs(),
                Rows::Selected(_) => false,
            };
            let direct = whole
                && direct_keys
                && specs.iter().all(|spec| match &spec.input {
                    FastAggInput::Unary(a) => direct_name(a) || count_i(spec),
                    FastAggInput::Binary(a, b) => direct_name(a) && direct_name(b),
                });
            surviving_parts += 1;
            let scope_for = |needed: &[String], uses_i| {
                if direct {
                    Ok(part.direct_scope(needed))
                } else {
                    part.scope(needed, selection, uses_i)
                }
            };

            /*
             * Validate stored column types across surviving partitions before
             * evaluating expressions or accumulating (matching `Table::append`).
             */
            if let Some(ref protos) = wanted_protos {
                for (name, proto) in protos {
                    if !proto.same_type(&loaded[name]) {
                        return Err(type_error());
                    }
                }
            }

            // Evaluate `by` columns on this partition's surviving rows.
            let mut part_by: Vec<Column> = Vec::with_capacity(plan.by.len());
            for ((_, node), inputs) in plan.by.iter().zip(&deps.by) {
                if by_partition { break; }
                let scope = scope_for(&inputs.names, inputs.uses_i)?;
                let val = self.with_columns(scope, |db| db.eval(session, node))?;
                part_by.push(value_to_column(val, part_len)?);
            }
            if let Some(ref protos) = by_protos {
                for (proto, col) in protos.iter().zip(&part_by) {
                    if !proto.same_type(col) {
                        return Err(type_error());
                    }
                }
            }

            /*
             * Evaluate aggregate input columns on this partition's surviving rows.
             * Never broadcast a scalar atom to `part_len` rows.
             */
            let as_exact_col = |v: Value| -> Option<Column> {
                match v {
                    Value::Vector(c) if c.len() == part_len => Some(c),
                    Value::List(items) if items.len() == part_len => Some(Column::Mixed(items)),
                    Value::Table(t) if t.row_count() == part_len => Some(Column::NestedTable(t)),
                    _ => None,
                }
            };
            let mut part_inputs: Vec<(Column, Option<Column>)> = Vec::with_capacity(specs.len());
            for (spec, inputs) in specs.iter().zip(&operands) {
                if direct && count_i(spec) {
                    /*
                     * Count needs the logical length only. Supply the empty
                     * long prototype to the existing type and fallback checks.
                     */
                    part_inputs.push((Column::Longs(Default::default()), None));
                    continue;
                }
                match &spec.input {
                    FastAggInput::Unary(arg) => {
                        let scope = scope_for(&inputs.names, inputs.uses_i)?;
                        let val = self.with_columns(scope, |db| db.eval(session, arg))?;
                        let Some(col) = as_exact_col(val) else {
                            if template.is_none() {
                                return build_fallback(part_idx, &part, selection, domains);
                            }
                            return Err(type_error());
                        };
                        part_inputs.push((col, None));
                    }
                    FastAggInput::Binary(w, v) => {
                        let scope = scope_for(&inputs.names, inputs.uses_i)?;
                        let (vw, vv) = self.with_columns(scope, |db| Ok((db.eval(session, w)?, db.eval(session, v)?)))?;
                        let (Some(cw), Some(cv)) = (as_exact_col(vw), as_exact_col(vv)) else {
                            if template.is_none() {
                                return build_fallback(part_idx, &part, selection, domains);
                            }
                            return Err(type_error());
                        };
                        part_inputs.push((cw, Some(cv)));
                    }
                }
            }
            if let Some(ref protos) = input_protos {
                for ((p1, p2), (c1, c2)) in protos.iter().zip(&part_inputs) {
                    if !p1.same_type(c1) {
                        return Err(type_error());
                    }
                    if let (Some(p2), Some(c2)) = (p2, c2)
                        && !p2.same_type(c2)
                    {
                        return Err(type_error());
                    }
                }
            }

            /*
             * Initialize per-aggregate template states and column type prototypes
             * from the first surviving partition.
             */
            if template.is_none() {
                let mut tmpl = Vec::with_capacity(specs.len());
                for (spec, (c1, c2)) in specs.iter().zip(&part_inputs) {
                    let Some(st) = AggState::new(spec.kind, c1, c2.as_ref()) else {
                        return build_fallback(part_idx, &part, selection, domains);
                    };
                    tmpl.push(st);
                }
                wanted_protos = Some(
                    wanted.iter()
                        .filter(|n| deps.stored.contains(*n))
                        .map(|n| (n.clone(), loaded[n].select_rows(&[])))
                        .collect(),
                );
                by_protos = Some(part_by.iter().map(|c| c.select_rows(&[])).collect());
                input_protos = Some(
                    part_inputs.iter()
                        .map(|(c1, c2)| (c1.select_rows(&[]), c2.as_ref().map(|c| c.select_rows(&[]))))
                        .collect(),
                );
                template = Some(tmpl);
            }
            let tmpl = template.as_ref().expect("initialized");

            if !plan.has_by() || by_partition {
                /*
                 * All surviving rows in this physical part have the same key.
                 * Segments with the same label are consecutive in catalog order.
                 */
                let new = if by_partition {
                    let label = value.expect("partitioned aggregate");
                    let new = group_keys
                        .last()
                        .is_none_or(|key| !ops::matches(&key[0], label));
                    if new {
                        group_keys.push(vec![label.clone()]);
                    }
                    new
                } else {
                    surviving_parts == 1
                };
                results.whole(new, tmpl, &part_inputs, part_len)?;
            } else {
                let by_refs: Vec<&Column> = part_by.iter().collect();
                let mut key_row = Vec::new();
                super::aggregate::grouped_states(
                    &by_refs,
                    part_len,
                    &part_inputs,
                    tmpl,
                    pool::query_threads(self.worker_limit),
                    |rep, partial| {
                        let h = ops::order::hash_table_row(&by_refs, rep);
                        key_row.clear();
                        key_row.reserve_exact(by_refs.len());
                        key_row.extend(by_refs.iter().map(|c| c.item(rep)));
                        let g = key_buckets.insert(h, group_keys.len(), |g| {
                            group_keys[g]
                                .iter()
                                .zip(&key_row)
                                .all(|(a, b)| ops::matches(a, b))
                        });
                        if g == group_keys.len() {
                            group_keys.push(std::mem::take(&mut key_row));
                        }
                        results.merge(g, partial);
                    },
                )?;
            }
        }

        drop(key_buckets);
        // Zero matching rows across all partitions -> fall back to typed empty result.
        if surviving_parts == 0 {
            let empty = if wanted.is_empty() {
                Table::new(Vec::new()).map_err(table_error)?
            } else {
                self.empty_result(table, wanted, &mut domains)?
            };
            let mut proj = plan.clone();
            proj.filters.clear();
            let empty_i: &[i64] = &[];
            return Ok(StreamOutcome::Done(
                self.query_table_with_count(session, &proj, Arc::new(empty), 0, Some(0), track_i.then_some(empty_i))?,
            ));
        }

        if !plan.has_by() {
            let finished = col_names
                .into_iter()
                .zip(results.finish_one())
                .map(|(name, value)| (Some(name), value))
                .collect();
            // Every streaming operand references a column or the virtual row number.
            return Self::project_ungrouped(plan, finished, true).map(StreamOutcome::Done);
        }

        // Sort global groups lexicographically by key row.
        let mut order: Vec<usize> = (0..group_keys.len()).collect();
        order.sort_by(|&a, &b| {
            for (ka, kb) in group_keys[a].iter().zip(&group_keys[b]) {
                let o = ops::order::cmp(ka, kb);
                if o != std::cmp::Ordering::Equal {
                    return o;
                }
            }
            std::cmp::Ordering::Equal
        });

        let mut key_cols: Vec<(String, Column)> = Vec::with_capacity(by_names.len());
        for (c_idx, name) in by_names.iter().enumerate() {
            let items: Vec<Value> = order.iter().map(|&g| group_keys[g][c_idx].clone()).collect();
            key_cols.push((name.clone(), Column::from_values(items)));
        }
        drop(group_keys);
        let merged_enum = surviving_parts > 1 && matches!(key_cols.as_slice(), [(_, Column::Enums(..))]);
        let key_side = if !track_i && plan.verb == QueryVerb::Select && plan.by_as_dict && (by_partition || merged_enum) {
            /*
             * A partition-label summary has no key attribute. Regrouping an enum
             * across partitions marks the key table sorted, but not its column.
             */
            let attr = if by_partition { Attr::None } else { Attr::Sorted };
            Value::Table(Arc::new(Table::with_any_names(key_cols).map_err(table_error)?.with_attr(attr)))
        } else {
            sorted_key_side(key_cols, plan.by_as_dict)?
        };

        let finished_cols: Vec<_> = col_names
            .into_iter()
            .zip(results.finish_groups(order))
            .collect();

        if plan.verb == QueryVerb::Exec && !plan.columns_as_dict && finished_cols.len() == 1 {
            return Ok(StreamOutcome::Done(ops::dict(key_side, finished_cols.into_iter().next().expect("one").1)?));
        }
        let val_cols: Vec<(String, Column)> = finished_cols.into_iter().map(|(n, v)| {
            Ok((n, Column::of_list(v).ok_or_else(type_error)?))
        }).collect::<Result<Vec<_>, QError>>()?;
        let val_table = Value::Table(Arc::new(Table::with_any_names(val_cols).map_err(table_error)?));
        let out = ops::dict(key_side, val_table)?;
        Ok(StreamOutcome::Done(apply_sort_and_limit(out, plan.order.as_ref(), plan.limit.as_ref())?))
    }

    pub(super) fn disk_metadata_columns(&mut self, table: &DiskTable) -> Result<Vec<(String, Column)>, QError> {
        fn sample(column: &Column) -> Column {
            // The first nested item determines the capitalized meta type.
            let rows: &[usize] = if matches!(column, Column::Mixed(v) if !v.is_empty()) { &[0] } else { &[] };
            column.select_rows(rows).with_attr(column.attr())
        }
        let mut parts = table.parts();
        while let Some((label, dir)) = parts.pop() {
            let mut columns = Vec::new();
            if let (Some(label), Some(field)) = (label, table.field()) {
                columns.push((field.to_owned(), DiskTable::partition_column(label, 0)));
            }
            if let Some(data) = self.mapped_part(table, dir) {
                columns.extend(data.columns().iter().map(|(name, c)| (name.clone(), sample(c))));
                return Ok(columns);
            }
            match self.host.files().stat(dir) {
                Err(e) if e.kind() == io::ErrorKind::NotFound && !parts.is_empty() && !self.has_pending_recovery(dir) => continue,
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(os_error(dir, &e)),
                _ => {}
            }
            let stored = self.with_consistent_part(dir, |db| {
                let mut domains = Domains::new();
                read_manifest(db.host.files(), dir)?.into_iter().map(|name| {
                    let column = db.read_column(&table.root, dir, &name, &mut domains)?;
                    Ok((name, sample(&column)))
                }).collect::<Result<Vec<_>, QError>>()
            })?;
            columns.extend(stored);
            return Ok(columns);
        }
        Err(QError::from_text("par"))
    }

    /// A result with no rows that keeps each column's stored type.
    fn empty_result(&mut self, table: &DiskTable, wanted: &[String], domains: &mut Domains) -> Result<Table, QError> {
        let parts: Vec<(Option<Value>, PathBuf)> = table.parts().into_iter().map(|(v, d)| (v.cloned(), d.to_owned())).collect();
        let last = parts.iter().rev().find(|(_, dir)| self.host.files().stat(dir).is_ok() || self.has_pending_recovery(dir)).or(parts.last()).cloned();
        let Some((part_value, dir)) = last else {
            if self.published.as_ref().is_some_and(|c| c.root == table.root && c.virtual_parts.is_some())
                && let Some(vp) = self.globals.get(".Q.vp")
                && let Ok(Value::Table(template)) = ops::index::index(vp, &Value::Symbol(Sym::from_name_key(&table.name))) {
                let columns = wanted.iter().map(|n| template.column(n).cloned().map(|c| (n.clone(), c)).map_err(table_error))
                    .collect::<Result<_,_>>()?;
                return Table::new(columns).map_err(table_error);
            }
            let columns = wanted.iter().map(|name| {
                if table.field() == Some(name.as_str()) {
                    Ok((name.clone(), Column::Dates(Vec::new().into())))
                } else {
                    Err(type_error())
                }
            }).collect::<Result<Vec<_>, QError>>()?;
            return Table::new(columns).map_err(table_error);
        };
        if let Some(data) = self.mapped_part(table, &dir) {
            let columns = wanted.iter().map(|name| {
                let col = match &part_value {
                    Some(v) if table.field() == Some(name.as_str()) => DiskTable::partition_column(v, 0),
                    _ => data.column(name).map_err(table_error)?.select_rows(&[]),
                };
                Ok((name.clone(), col))
            }).collect::<Result<_, QError>>()?;
            return Table::new(columns).map_err(table_error);
        }
        let (result, updated_domains) = self.with_consistent_part(&dir, |db| {
            let mut attempt_domains = domains.clone();
            let columns = wanted.iter().map(|name| {
                let column = match &part_value {
                    Some(value) if table.field() == Some(name.as_str()) => DiskTable::partition_column(value, 0),
                    _ => db.read_column(&table.root, &dir, name, &mut attempt_domains)?.select_rows(&[]),
                };
                Ok((name.clone(), column))
            }).collect::<Result<Vec<_>, QError>>()?;
            Table::new(columns).map(|t| (t, attempt_domains)).map_err(table_error)
        })?;
        *domains = updated_domains;
        Ok(result)
    }

    /// Whether `filter` is a pure expression with known scalar-broadcasting
    /// semantics on the partition column `field`, safe to pre-evaluate on a
    /// partition's scalar value before reading any column files.
    fn is_prunable_partition_filter(&self, session: &Session, filter: &parse::Node, field: &str) -> bool {
        self.is_scalar_partition_expr(session, filter, field)
    }

    fn resolve_builtin(&self, session: &Session, node: &parse::Node) -> Option<Builtin> {
        match &node.expr {
            Expr::Lit(Value::Function(b)) => Some(*b),
            Expr::Name(name) => {
                if name.starts_with(".q.") && self.resolve(session, name).is_some() { None } else { builtin(session.mode, name) }
            },
            _ => None,
        }
    }

    fn is_pure_data_name(&self, session: &Session, name: &str) -> bool {
        if name.starts_with(".z.") {
            return false;
        }
        let is_data = |v: &Value| {
            !matches!(
                v,
                Value::Function(_)
                    | Value::Lambda(_)
                    | Value::Projection(_)
                    | Value::Composition(_)
                    | Value::Derived(..)
                    | Value::Iterator(_)
            )
        };
        if let Some(val) = self.frames.last().and_then(|f| f.vars.get(name)) {
            return is_data(val);
        }
        let key = session.qualify(name);
        if self.views.contains_key(&key) {
            return false;
        }
        self.globals.get(&key).is_some_and(is_data)
    }

    fn is_pure_constant_expr(&self, session: &Session, node: &parse::Node, field: &str) -> bool {
        match &node.expr {
            Expr::Lit(_) => true,
            Expr::Name(name) => name != field && self.is_pure_data_name(session, name),
            Expr::List(items) => items.iter().all(|item| self.is_pure_constant_expr(session, item, field)),
            Expr::Apply(callable, args) => {
                let Some(b) = self.resolve_builtin(session, callable) else {
                    return false;
                };
                let pure_const = matches!(
                    b,
                    Builtin::Add
                        | Builtin::Subtract
                        | Builtin::Multiply
                        | Builtin::Divide
                        | Builtin::Div
                        | Builtin::Mod
                        | Builtin::And
                        | Builtin::Or
                        | Builtin::Fill
                        | Builtin::Equal
                        | Builtin::NotEqual
                        | Builtin::Less
                        | Builtin::LessEqual
                        | Builtin::Greater
                        | Builtin::GreaterEqual
                        | Builtin::Cast
                        | Builtin::Join
                        | Builtin::Enlist
                        | Builtin::Neg
                        | Builtin::Not
                        | Builtin::Null
                        | Builtin::Abs
                        | Builtin::Floor
                        | Builtin::Ceiling
                        | Builtin::Signum
                        | Builtin::Reciprocal
                        | Builtin::Sqrt
                        | Builtin::Log
                        | Builtin::Exp
                        | Builtin::Sin
                        | Builtin::Asin
                        | Builtin::Cos
                        | Builtin::Acos
                        | Builtin::Tan
                        | Builtin::Atan
                        | Builtin::Xbar
                        | Builtin::Xexp
                        | Builtin::Xlog
                        | Builtin::In
                        | Builtin::Within
                        | Builtin::Til
                        | Builtin::Reverse
                        | Builtin::First
                        | Builtin::Last
                        | Builtin::Min
                        | Builtin::Max
                        | Builtin::Sum
                );
                pure_const && args.iter().all(|arg| self.is_pure_constant_expr(session, arg, field))
            }
            _ => false,
        }
    }

    fn is_scalar_partition_expr(&self, session: &Session, node: &parse::Node, field: &str) -> bool {
        match &node.expr {
            Expr::Lit(_) => true,
            Expr::Name(name) => name == field || self.is_pure_data_name(session, name),
            Expr::Apply(callable, args) => {
                let Some(b) = self.resolve_builtin(session, callable) else {
                    return false;
                };
                match (b, args.as_slice()) {
                    (
                        Builtin::Not
                        | Builtin::Neg
                        | Builtin::Null
                        | Builtin::Abs
                        | Builtin::Floor
                        | Builtin::Ceiling
                        | Builtin::Signum
                        | Builtin::Reciprocal
                        | Builtin::Sqrt
                        | Builtin::Log
                        | Builtin::Exp
                        | Builtin::Sin
                        | Builtin::Asin
                        | Builtin::Cos
                        | Builtin::Acos
                        | Builtin::Tan
                        | Builtin::Atan,
                        [arg],
                    ) => self.is_scalar_partition_expr(session, arg, field),
                    (
                        Builtin::Equal
                        | Builtin::NotEqual
                        | Builtin::Less
                        | Builtin::LessEqual
                        | Builtin::Greater
                        | Builtin::GreaterEqual
                        | Builtin::And
                        | Builtin::Or
                        | Builtin::Add
                        | Builtin::Subtract
                        | Builtin::Multiply
                        | Builtin::Divide
                        | Builtin::Div
                        | Builtin::Mod
                        | Builtin::Fill
                        | Builtin::Xbar
                        | Builtin::Xexp
                        | Builtin::Xlog,
                        [lhs, rhs],
                    ) => {
                        self.is_scalar_partition_expr(session, lhs, field)
                            && self.is_scalar_partition_expr(session, rhs, field)
                    }
                    (Builtin::Cast, [lhs, rhs]) => {
                        self.is_pure_constant_expr(session, lhs, field)
                            && self.is_scalar_partition_expr(session, rhs, field)
                    }
                    (Builtin::In | Builtin::Within, [lhs, rhs]) => {
                        self.is_scalar_partition_expr(session, lhs, field)
                            && self.is_pure_constant_expr(session, rhs, field)
                    }
                    _ => false,
                }
            }
            _ => false,
        }
    }

    pub(super) fn table_partition_counts(&mut self, table: &DiskTable) -> Result<Value, QError> {
        let catalog = self.published.as_ref().filter(|c| c.root == table.root).cloned();
        let view = catalog.as_ref().and_then(|c| c.partition_view.as_ref());
        let missing = catalog.as_ref().and_then(|c| c.virtual_parts.as_deref());
        let rows = table.parts().into_iter()
            .filter(|(v,_)| view.is_none_or(|w| v.is_some_and(|v| w.contains(&partition_order(v)))))
            .map(|(_, dir)| if missing.is_some_and(|m| m.contains(dir)) { Ok(0) } else { self.part_rows(table, dir).map(|n| n as i64) })
            .collect::<Result<_, _>>()?;
        Ok(Value::Vector(Column::Longs(rows)))
    }

    /// Group requested ordinals by partition, retaining the original positions
    /// for the final gather. Read stored data only for parts contributing rows.
    pub(super) fn partition_index(&mut self, table: &DiskTable, indices: &Value) -> Result<Value, QError> {
        let Value::Vector(Column::Longs(indices)) = indices else { return Err(type_error()); };
        let filtered = self.filtered_disk_table(table);
        let table = filtered.as_ref().unwrap_or(table);
        let mut wanted: Vec<_> = indices.iter().enumerate()
            .filter_map(|(pos, &n)| usize::try_from(n).ok().map(|n| (n,pos))).collect();
        wanted.sort_unstable();
        let mut reorder = vec![-1i64; indices.len()];
        let mut combined: Option<Table> = None;
        let mut domains = Domains::new();
        let mut first = 0usize;
        let mut done = 0;
        for (partition, dir) in table.parts() {
            if done == wanted.len() { break; }
            let mapped = self.mapped_part(table, dir).cloned();
            let data = mapped.as_deref();
            let read = |db: &mut Self| {
                let rows = match data { Some(t) => t.row_count(), None => db.part_rows_pinned(table, dir)? };
                let end = first.checked_add(rows).ok_or_else(ops::limit)?;
                let selected = wanted[done..].partition_point(|(n,_)| *n < end);
                let mut cache = domains.clone();
                let batch = if selected == 0 { None } else {
                    let local: Vec<_> = wanted[done..done+selected].iter().map(|(n,_)| n-first).collect();
                    let mut columns = vec![(table.field().expect("partitioned table").to_owned(),
                        DiskTable::partition_column(partition.expect("partitioned table"), selected))];
                    for name in &table.columns {
                        let column = match data {
                            Some(t) => t.column(name).map_err(table_error)?.clone(),
                            None => db.read_column(&table.root, dir, name, &mut cache)?,
                        };
                        if column.len() != rows { return Err(ops::length()); }
                        columns.push((name.clone(), column.select_rows(&local)));
                    }
                    Some(Table::new(columns).map_err(table_error)?)
                };
                Ok((rows, selected, batch, cache))
            };
            let (rows, selected, batch, cache) = if data.is_some() { read(self)? } else { self.with_consistent_part(dir, read)? };
            domains = cache;
            if let Some(batch) = batch {
                if let Some(all) = &mut combined { all.append(batch).map_err(table_error)?; } else { combined = Some(batch); }
            }
            for (i, &(_, pos)) in wanted[done..done+selected].iter().enumerate() { reorder[pos] = (done+i) as i64; }
            done += selected;
            first += rows;
        }
        let combined = match combined {
            Some(data) => data,
            None => self.empty_result(table, &table.schema(), &mut domains)?,
        };
        ops::index::index(&Value::Table(Arc::new(combined)), &Value::Vector(Column::Longs(reorder.into())))
    }

    /// `.Q.pn`: each partitioned table's row count per partition.
    pub(super) fn partition_counts(&mut self, tables: &[Arc<DiskTable>]) -> Result<Value, QError> {
        let mut names = Vec::new();
        let mut counts = Vec::new();
        for table in tables {
            names.push(Sym::new(&table.name));
            counts.push(self.table_partition_counts(table)?);
        }
        let keys = Value::Vector(Column::Symbols(names.into()).with_attr(Attr::Sorted));
        Ok(Value::Dict(Arc::new(Dict::new(keys, Value::List(counts.into())).map_err(QError::from_text)?)))
    }

    /// Capture an immutable in-memory snapshot of a splayed, partitioned,
    /// segmented or mapped on-disk table without mutating database state.
    #[cfg(feature = "sql")]
    pub(crate) fn snapshot_disk_table(&self, table: &DiskTable) -> Result<Table, QError> {
        let filtered = self.filtered_disk_table(table);
        let selected = filtered.as_ref().unwrap_or(table);
        let field = selected.field().map(str::to_owned);
        let parts = selected.parts();
        let mut real_fs = crate::fs::RealFs::new();
        let mut domains: Domains = HashMap::new();
        let mut pieces: Vec<Table> = Vec::with_capacity(parts.len());

        let resolve_domain = |fs: &mut dyn fs::FileSystem,
                              root: &Path,
                              name: &str,
                              domains: &mut Domains|
         -> Result<Arc<Domain>, QError> {
            if let Some(found) = domains.get(name) {
                return Ok(Arc::clone(found));
            }
            let path = root.join(super::files::column_component(name)?);
            let object = storage::open_object(fs, &path, self.master_key.as_ref(), None);
            let symbols = match object.and_then(storage::Object::into_value) {
                Ok(Value::Vector(Column::Symbols(symbols))) => symbols,
                Ok(_) => return Err(type_error().in_frame(path.display().to_string())),
                Err(error) if error.kind() == io::ErrorKind::NotFound => match self.globals.get(name) {
                    Some(Value::Vector(Column::Symbols(symbols))) => symbols.clone(),
                    _ => return Err(os_error(&path, &error)),
                },
                Err(error) => return Err(os_error(&path, &error).in_frame(path.display().to_string())),
            };
            let dom = Arc::new(Domain::from_items(Sym::from_name_key(name), symbols));
            domains.insert(name.to_owned(), Arc::clone(&dom));
            Ok(dom)
        };

        for (part_value, dir) in parts {
            let mut cols: Vec<(String, Column)> =
                Vec::with_capacity(selected.columns.len() + usize::from(field.is_some()));
            let row_count = if let Some(mapped) = self.mapped_part(table, dir) {
                let rows = mapped.row_count();
                if let (Some(f), Some(v)) = (&field, part_value) {
                    cols.push((f.clone(), DiskTable::partition_column(v, rows)));
                }
                for name in &selected.columns {
                    let col = mapped.column(name).map_err(table_error)?.clone();
                    cols.push((name.clone(), col));
                }
                rows
            } else {
                let mut stored_cols: Vec<(String, Column)> = Vec::with_capacity(selected.columns.len());
                let mut height: Option<usize> = None;
                for name in &selected.columns {
                    let path = dir.join(super::files::column_component(name)?);
                    let loaded = storage::load_selected(
                        &mut real_fs,
                        &path,
                        self.master_key.as_ref(),
                        Some(&selected.root),
                        Some(&self.globals),
                        &mut false,
                        None,
                    )
                    .map_err(|e| column_error(self.published.as_deref(), &selected.root, &path, &e))?;
                    let col = match loaded {
                        Stored::Value(Value::Vector(column)) => column,
                        Stored::Value(Value::List(items)) => Column::Mixed(items),
                        Stored::Value(Value::Table(t)) => Column::NestedTable(t),
                        Stored::Value(_) => return Err(type_error().in_frame(path.display().to_string())),
                        Stored::Enumerated { domain, indices } => {
                            let dom = resolve_domain(&mut real_fs, &selected.root, &domain, &mut domains)?;
                            if !valid_enum_indices(&dom, &indices) {
                                return Err(QError::new(ErrorKind::Domain).in_frame(path.display().to_string()));
                            }
                            Column::Enums(dom, indices)
                        }
                    };
                    if let Some(h) = height
                        && col.len() != h
                    {
                        return Err(QError::new(ErrorKind::Length).in_frame(dir.display().to_string()));
                    }
                    height = Some(col.len());
                    stored_cols.push((name.clone(), col));
                }
                let rows = height.unwrap_or(0);
                if let (Some(f), Some(v)) = (&field, part_value) {
                    cols.push((f.clone(), DiskTable::partition_column(v, rows)));
                }
                cols.extend(stored_cols);
                rows
            };
            let piece = Table::new(cols).map_err(table_error)?;
            debug_assert_eq!(piece.row_count(), row_count);
            pieces.push(piece);
        }

        let mut iter = pieces.into_iter();
        let Some(mut combined) = iter.next() else {
            return Table::new(Vec::new()).map_err(table_error);
        };
        for piece in iter {
            if combined.row_count() == 0 || piece.row_count() == 0 {
                combined.check_append_schema(&piece).map_err(table_error)?;
                if combined.row_count() == 0 {
                    combined = piece;
                }
            } else {
                combined.append(piece).map_err(table_error)?;
            }
        }
        Ok(combined)
    }
}

pub(super) fn read_manifest(files: &mut dyn fs::FileSystem, dir: &Path) -> Result<Vec<String>, QError> {
    let names = manifest_symbols(files, dir)?;
    Ok(names.iter().map(|n| n.name_key().into_owned()).collect())
}

pub(super) fn manifest_symbols(
    files: &mut dyn fs::FileSystem,
    dir: &Path,
) -> Result<crate::Items<Sym>, QError> {
    let path = dir.join(".d");
    match storage::load_value_in(files, &path).map_err(|e| os_error(&path, &e))? {
        Value::Vector(Column::Symbols(names)) => Ok(names),
        _ => Err(type_error().in_frame(path.display().to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FilePolicy, TestHost};

    #[test]
    fn domain_recheck_reuses_only_an_exact_fresh_image() {
        let host = TestHost::new(FilePolicy::AllOrigins);
        let mut db = Database::with_host(Box::new(host.clone()));
        let root = Path::new("/");
        let path = root.join("sym");
        let names = vec![Sym::new("x"), Sym::from_bytes(b"\xfe"), Sym::new("")];
        let value = Value::Vector(Column::Symbols(names.clone().into()));
        storage::save_value_in(db.host.files(), &path, &value).unwrap();
        db.globals.insert("sym".into(), value);
        let old = db.domain(root, "sym", &mut Domains::new()).unwrap();
        let check = |db: &mut Database| db.read_domain(root, "sym", Some(&old));
        assert!(Arc::ptr_eq(&old, &check(&mut db).unwrap()));
        host.fs.fail_next(fs::Fault::Read);
        assert!(check(&mut db).is_err());
        let mut bytes = host.fs.contents(&path).unwrap();
        bytes.extend_from_slice(b"ext");
        host.fs.overwrite(&path, &bytes);
        assert!(check(&mut db).is_err());
        bytes.push(0);
        host.fs.overwrite(&path, &bytes);
        let extended = check(&mut db).unwrap();
        assert_eq!(
            extended.symbols,
            [names.clone(), vec![Sym::new("ext")]].concat()
        );
        bytes[1] = 0;
        bytes[4..8].copy_from_slice(&3u32.to_be_bytes());
        host.fs.overwrite(&path, &bytes);
        assert_eq!(check(&mut db).unwrap(), extended);
        assert_eq!(old.symbols, names);
    }

    #[test]
    fn a_swap_can_finish_between_a_missing_lookup_and_an_intent_check() {
        use crate::fs::Fault;
        let host = TestHost::new(FilePolicy::AllOrigins);
        let mut db = Database::with_host(Box::new(host.clone()));
        let mut session = Session::default();
        db.evaluate(&mut session, "`:t/ set ([]a:1 2;b:101 102)")
            .unwrap();
        let expected = db.evaluate(&mut session, "([]a:1 2;b:101 102)").unwrap();
        for (path, fault) in [
            ("`:/t/", Fault::MissingStat("/t")),
            ("`:/t", Fault::MissingStat("/t/.d")),
            ("`:t/", Fault::MissingCanonical("/t")),
            ("`:t", Fault::MissingStat("/t")),
        ] {
            host.fs.fail_next(fault);
            let result = db.evaluate(&mut session, &format!("get {path}"));
            assert!(
                result.as_ref().is_ok_and(|v| v.identical(&expected)),
                "{fault:?} {path} {result:?}"
            );
        }
    }

    #[test]
    fn direct_column_lookup_needs_no_canonical_name_for_a_manifest_hit() {
        use crate::fs::Fault;
        let host = TestHost::new(FilePolicy::AllOrigins);
        let mut db = Database::with_host(Box::new(host.clone()));
        let mut session = Session::default();
        db.evaluate(
            &mut session,
            "`:db/t/ set .Q.en[`:db;([]x:`a`b;v:1 2)];`:db/t/sym set `b`a;`:db/t/X set get `:db/t/x",
        )
        .unwrap();
        host.fs.fail_next(Fault::MissingCanonical("/db/t/x"));
        assert_eq!(
            db.evaluate(&mut session, "(value get `:db/t/x)~`a`b")
                .unwrap(),
            Value::Bool(true)
        );
        host.fs.fail_next(Fault::MissingCanonical("/db/t/X"));
        let error = db.evaluate(&mut session, "get `:db/t/X").unwrap_err();
        assert!(error.text().contains("db/t/X"), "{error}");
        assert_eq!(
            db.evaluate(&mut session, "(value get `:db/t/X)~`b`a")
                .unwrap(),
            Value::Bool(true)
        );
    }

    #[test]
    fn stable_directory_and_missing_path_keep_their_get_behavior() {
        let host = TestHost::new(FilePolicy::AllOrigins);
        let mut db = Database::with_host(Box::new(host.clone()));
        let mut session = Session::default();
        db.evaluate(&mut session, "`:plain/value set 7").unwrap();
        assert_eq!(
            db.evaluate(&mut session, "(get `:plain)`value").unwrap(),
            Value::Long(7)
        );
        assert_eq!(
            db.evaluate(&mut session, "get `:plain/value").unwrap(),
            Value::Long(7)
        );
        for path in ["absent", "absent/", "plain/absent"] {
            let err = db
                .evaluate(&mut session, &format!("get `:{path}"))
                .unwrap_err();
            let expected = os_error(Path::new(path), &io::ErrorKind::NotFound.into());
            assert_eq!(err.text(), expected.text());
        }
    }

    #[test]
    fn report_contention_when_every_read_crosses_a_directory_swap() {
        let host = TestHost::new(FilePolicy::AllOrigins);
        let dir = Path::new("/table");
        host.fs.create_dir(dir);
        let mut db = Database::with_host(Box::new(host));
        let mut attempts = 0;
        let err = db.with_consistent_part(dir, |db| {
            let files = db.host.files();
            files.rename(dir, &PathBuf::from(format!("/old{attempts}"))).unwrap();
            files.create_dir(dir).unwrap();
            attempts += 1;
            Ok(42)
        }).unwrap_err();
        assert_eq!(attempts, MAX_CONSISTENT_RETRIES);
        assert!(err.text().contains("changed repeatedly"), "{err}");
    }
}
