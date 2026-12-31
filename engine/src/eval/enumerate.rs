//! Enumerating tables and extending the append-only symbol file for `.Q.en`.
//! Publish the new binding only after the locked append has succeeded.
use super::{Database, Session, disk::os_error, type_error};
use crate::{
    Column, Domain, Items, QError, Sym, Table, Value,
    fs::{self, FileSystem, OpenMode},
    ops, storage,
};
use std::{collections::HashMap, num::NonZeroU64, path::Path, sync::Arc};

/// The symbols of a domain file's bytes, dropping a final name cut short
/// by an interrupted append. Returns the symbols and the length to keep.
fn domain_symbols(bytes: &[u8]) -> Result<(Vec<Sym>, usize), QError> {
    if bytes.len() < 8 || bytes[..3] != [0xff, 1, 11] {
        return Err(type_error());
    }
    let declared = u32::from_le_bytes(bytes[4..8].try_into().expect("four bytes")) as usize;
    let mut symbols = Vec::new();
    let at = 8 + crate::codec::append_symbols(&bytes[8..], &mut symbols);
    if symbols.len() < declared {
        return Err(type_error());
    }
    Ok((symbols, at))
}

/// The existing prefix cannot move. New spellings get their ordinal at
/// first use, but their indices are not published until the append succeeds.
struct Ordinals<'a> {
    existing: &'a [Sym],
    positions: Option<HashMap<Sym, i32>>,
    added: Vec<Sym>,
    scans_left: usize,
}

impl Ordinals<'_> {
    fn scan(&mut self, name: Sym) -> i32 {
        let prefix = self.existing.len();
        if let Some(i) = self.added.iter().position(|&s| s == name) {
            return (prefix + i) as i32;
        }
        if let Some(i) = self.existing.iter().rposition(|&s| s == name) {
            return i as i32;
        }
        let i = prefix + self.added.len();
        self.added.push(name);
        i as i32
    }

    fn indices(&mut self, mut names: impl ExactSizeIterator<Item = Sym>) -> Items<i32> {
        // Share the budget for scans of a large domain across the table and its keys.
        if self.positions.is_none() && names.len() <= self.scans_left {
            self.scans_left -= names.len();
            return names.map(|s| self.scan(s)).collect();
        }
        /*
         * Repeated comparisons on a tiny domain cost less than hashing every row.
         * Switch once to a complete index if this column introduces more names.
         */
        const SMALL_DOMAIN: usize = 16;
        if self.positions.is_none()
            && names.len() >= 64
            && self.existing.len() + self.added.len() <= SMALL_DOMAIN
        {
            let mut out = Vec::with_capacity(names.len());
            while let Some(s) = names.next() {
                out.push(self.scan(s));
                if self.existing.len() + self.added.len() > SMALL_DOMAIN {
                    out.extend(names.map(self.lookup()));
                    break;
                }
            }
            return out.into();
        }
        names.map(self.lookup()).collect()
    }

    fn lookup(&mut self) -> impl FnMut(Sym) -> i32 + '_ {
        let existing = self.existing;
        /*
         * A pre-existing duplicate maps to its last position. Use the actual
         * prefix length, not the number of unique keys, to number new names.
         */
        let positions = self.positions.get_or_insert_with(|| {
            existing
                .iter()
                .chain(&self.added)
                .enumerate()
                .map(|(i, &s)| (s, i as i32))
                .collect()
        });
        let added = &mut self.added;
        move |s| {
            *positions.entry(s).or_insert_with(|| {
                let i = existing.len() + added.len();
                added.push(s);
                i as i32
            })
        }
    }

    fn enum_indices(&mut self, domain: &Domain, items: &[i32]) -> Items<i32> {
        let count = domain.symbols.len();
        if items.len() < 64 || count > 4096 || count > items.len() / 16 {
            return self.indices(items.iter().map(|&i| domain.resolve(i)));
        }
        /*
         * Memoize only encountered ordinals, in row order. All invalid
         * indices resolve to the null symbol and share one extra slot.
         */
        let mut lookup = self.lookup();
        let mut mapped = vec![None; count];
        let mut missing = None;
        items
            .iter()
            .map(|&i| {
                let slot = mapped.get_mut(i as usize).unwrap_or(&mut missing);
                *slot.get_or_insert_with(|| lookup(domain.resolve(i)))
            })
            .collect()
    }

    fn index<'t>(&mut self, source: &'t Table) -> IndexedTable<'t> {
        let mut replacements = Vec::new();
        for (i, (_, column)) in source.columns().iter().enumerate() {
            let indices = match column {
                Column::Symbols(names) => self.indices(names.iter().copied()),
                Column::Enums(domain, items) if !domain.uses_ordinals() => {
                    self.enum_indices(domain, items)
                }
                _ => continue,
            };
            replacements.push((i, indices.with_attr(column.attr())));
        }
        IndexedTable {
            source,
            replacements,
        }
    }
}

struct IndexedTable<'a> {
    source: &'a Table,
    replacements: Vec<(usize, Items<i32>)>,
}

impl IndexedTable<'_> {
    fn bind(self, domain: &mut impl FnMut() -> Arc<Domain>) -> Result<Value, QError> {
        let mut columns = self.source.columns().to_vec();
        for (i, indices) in self.replacements {
            columns[i].1 = Column::Enums(domain(), indices);
        }
        let table = Table::new(columns).map_err(|_| type_error())?;
        Ok(Value::Table(Arc::new(table)))
    }
}

/// A version is useful only for the same open-file identity and length.
/// Backends without reliable versions or descriptor identities must sync.
#[derive(PartialEq, Eq)]
pub(super) struct DomainVersion {
    file: fs::FileId,
    version: NonZeroU64,
    length: usize,
}

impl DomainVersion {
    fn read(files: &mut dyn FileSystem, fd: fs::Fd, length: usize) -> Option<Self> {
        Some(Self {
            version: NonZeroU64::new(files.version(fd).ok()?)?,
            file: files.fd_identity(fd).ok()?,
            length,
        })
    }
}

struct DomainBuffers {
    symbols: Vec<Sym>,
    snapshot: Vec<Sym>,
}

impl DomainBuffers {
    fn snapshot(&mut self, name: Sym) -> Arc<Domain> {
        let mut copy = std::mem::take(&mut self.snapshot);
        copy.extend_from_slice(&self.symbols);
        Arc::new(Domain::symbols(name, copy))
    }
}

/// Assign ordinals under the exclusive lock. Return the complete domain
/// and the prepared columns only after synchronizing the file.
fn with_domain<T>(
    files: &mut dyn FileSystem,
    path: &Path,
    synced: &mut Option<DomainVersion>,
    prepare: impl FnOnce(&mut Ordinals<'_>) -> T,
) -> Result<(DomainBuffers, T), QError> {
    let previous = synced.take();
    fs::prepare_file_parent(files, path).map_err(|e| os_error(path, &e))?;
    let fd = files
        .open(path, OpenMode::ReadWrite)
        .map_err(|e| os_error(path, &e))?;
    let result = (|| {
        files.lock(fd).map_err(|e| os_error(path, &e))?;
        let mut bytes = fs::read_fd(files, fd).map_err(|e| os_error(path, &e))?;
        let initialize = bytes.is_empty();
        if initialize {
            /*
             * Make the directory entry durable before any writer can see a
             * complete header. A retry after a failed sync still sees an empty file.
             */
            files
                .sync_dir(storage::family::parent(path))
                .map_err(|e| os_error(path, &e))?;
            if let Err(error) = fs::write_all(files, fd, &storage::EMPTY_SYMBOLS) {
                let _ = files.truncate(fd, 0);
                return Err(os_error(path, &error));
            }
            bytes = storage::EMPTY_SYMBOLS.to_vec();
        }
        let (mut symbols, end) = domain_symbols(&bytes)?;
        let repair = end < bytes.len();
        drop(bytes);
        if repair {
            files
                .truncate(fd, end as u64)
                .map_err(|e| os_error(path, &e))?;
        }
        let (added, result) = {
            let mut ordinals = Ordinals {
                existing: &symbols,
                positions: None,
                added: Vec::new(),
                scans_left: 8,
            };
            let prepared = prepare(&mut ordinals);
            (ordinals.added, prepared)
        };
        if added.is_empty() {
            /*
             * A previous writer may have exited before syncing complete names.
             * Only reuse a sync for an unchanged version under the same lock.
             */
            let current = DomainVersion::read(files, fd, end);
            if initialize || repair || current.is_none() || current != previous {
                files.sync_file(fd).map_err(|e| os_error(path, &e))?;
            }
            *synced = current;
            let buffers = DomainBuffers {
                symbols,
                snapshot: Vec::new(),
            };
            return Ok((buffers, result));
        }
        /*
         * Extending a large domain by a single name must not double its
         * capacity. Reserve the known growth before committing any names.
         */
        symbols.reserve_exact(added.len());
        let tail: Vec<u8> = added
            .iter()
            .flat_map(|s| s.as_bytes().iter().copied().chain([0]))
            .collect();
        symbols.extend(added);
        /*
         * An append always binds an enum column. Reserve its independent
         * snapshot before writing, but copy the names after releasing the lock.
         */
        let buffers = DomainBuffers {
            snapshot: Vec::with_capacity(symbols.len()),
            symbols,
        };
        let appended = fs::write_all(files, fd, &tail).and_then(|()| files.sync_file(fd));
        if let Err(error) = appended {
            // Leave the domain as it was.
            let _ = files.truncate(fd, end as u64);
            return Err(os_error(path, &error));
        }
        *synced = DomainVersion::read(files, fd, end + tail.len());
        Ok((buffers, result))
    })();
    let _ = files.close(fd);
    result
}

impl Database {
    /// `.Q.en`: enumerate a table's symbol columns against the domain file
    /// `domain` in `root`, extending it, and make the domain the global of
    /// that name. Enumerated columns from another domain are re-enumerated
    /// by spelling.
    pub(super) fn enumerate_table(
        &mut self,
        session: &mut Session,
        root: &Path,
        domain: &str,
        table: &Value,
    ) -> Result<Value, QError> {
        self.check_file_access()?;
        let (keys, values) = match table {
            Value::Table(t) => (None, t),
            Value::Dict(d) if d.is_keyed_table() => {
                let (Value::Table(k), Value::Table(v)) = (d.keys(), d.values()) else {
                    unreachable!()
                };
                (Some(k), v)
            }
            _ => return Err(type_error()),
        };
        let path = root.join(super::files::column_component(domain)?);
        let (mut buffers, (keys, values)) = with_domain(
            self.host.files(),
            &path,
            &mut self.synced_domain,
            |ordinals| {
                let keys = keys.map(|k| ordinals.index(k));
                let values = ordinals.index(values);
                (keys, values)
            },
        )?;
        let name = Sym::from_name_key(domain);
        let mut shared = None;
        let mut binding = || Arc::clone(shared.get_or_insert_with(|| buffers.snapshot(name)));
        let values = values.bind(&mut binding)?;
        let result = match keys {
            None => values,
            Some(k) => ops::dict(k.bind(&mut binding)?, values)?,
        };
        self.assign_global(
            session,
            domain,
            Value::Vector(Column::Symbols(buffers.symbols.into())),
        )?;
        self.named_enum_used |= shared.is_some();
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::{Fault, SimFs};

    fn extend_domain(
        files: &mut dyn FileSystem,
        path: &Path,
        names: &[Sym],
    ) -> Result<Vec<Sym>, QError> {
        with_domain(files, path, &mut None, |ordinals| {
            ordinals.indices(names.iter().copied())
        })
        .map(|(buffers, _)| buffers.symbols)
    }

    #[test]
    fn repeated_enum_indices_map_on_first_use_and_share_one_missing_symbol() {
        let files = &mut SimFs::new();
        let path = Path::new("/sym");
        let [a, b, empty] = ["A", "B", ""].map(Sym::new);
        let raw = Sym::from_bytes(&[0xfe]);
        let source = Arc::new(Domain::symbols(
            Sym::new("source"),
            vec![Sym::new("unused"), raw, b, raw, empty, a],
        ));
        let input = [2, 3, 1, 1, 5, i32::MIN, 4, -1, 7, i32::MAX];
        let pattern = [1, 3, 3, 3, 2, 4, 4, 4, 4, 4];
        for repeats in [1, 32] {
            fs::publish(
                files,
                path,
                &[storage::EMPTY_SYMBOLS.as_slice(), b"A\0B\0A\0"].concat(),
            )
            .unwrap();
            let items = Items::from(input.repeat(repeats)).with_attr(crate::Attr::Grouped);
            let col = Column::Enums(Arc::clone(&source), items);
            let table = Table::new(vec![("s".to_owned(), col)]).unwrap();
            let (names, indexed) =
                with_domain(files, path, &mut None, |ord| ord.index(&table)).unwrap();
            let [(0, positions)] = indexed.replacements.as_slice() else {
                panic!()
            };
            assert_eq!(names.symbols, [a, b, a, raw, empty]);
            assert_eq!(positions.attr(), crate::Attr::Grouped);
            assert_eq!(&positions[..], pattern.repeat(repeats));
        }
    }

    #[test]
    fn a_repeated_column_can_grow_from_a_small_scan_to_an_index() {
        let [a, b, empty] = ["A", "B", ""].map(Sym::new);
        let raw = Sym::from_bytes(&[0xfe]);
        let mut ord = Ordinals {
            existing: &[a, b, a],
            positions: None,
            added: Vec::new(),
            scans_left: 8,
        };
        let first = [raw, a, b, empty].repeat(64);
        let result = ord.indices(first.iter().copied());
        assert_eq!(&result[..], [3, 2, 1, 4].repeat(64));
        assert!(ord.positions.is_none());

        let growing: Vec<_> = (0..32).map(|i| Sym::new(&format!("Z{i}"))).collect();
        let mut column = growing.repeat(4);
        column.extend([raw, a, b, empty]);
        let result = ord.indices(column.into_iter());
        let mut expected = (5..37).cycle().take(128).collect::<Vec<_>>();
        expected.extend([3, 2, 1, 4]);
        assert_eq!(&result[..], expected);
        assert!(ord.positions.is_some());
        assert_eq!(&ord.added[..2], &[raw, empty]);
        assert_eq!(&ord.added[2..], growing);
        assert_eq!(&ord.indices(first.into_iter())[..], [3, 2, 1, 4].repeat(64));
    }

    #[test]
    fn a_few_lookups_share_a_scan_budget_across_columns() {
        let files = &mut SimFs::new();
        let path = Path::new("/sym");
        let [a, b, c, d] = ["A", "B", "C", "D"].map(Sym::new);
        fs::publish(
            files,
            path,
            &[storage::EMPTY_SYMBOLS.as_slice(), b"A\0B\0A\0"].concat(),
        )
        .unwrap();
        let (names, ()) = with_domain(files, path, &mut None, |ord| {
            assert!(ord.indices(std::iter::empty()).is_empty());
            assert!(ord.positions.is_none());
            for _ in 0..2 {
                assert_eq!(&ord.indices([a, c, b, c].into_iter())[..], &[2, 3, 1, 3]);
            }
            assert!(ord.positions.is_none());
            assert_eq!(&ord.indices([c, d, a].into_iter())[..], &[3, 4, 2]);
            assert!(ord.positions.is_some());
            assert_eq!(&ord.indices([d, a].into_iter())[..], &[4, 2]);
        })
        .unwrap();
        assert_eq!(names.symbols, [a, b, a, c, d]);
    }

    #[test]
    fn new_domains_survive_a_crash_even_without_an_append() {
        let path = Path::new("/sym");
        let a = Sym::new("a");
        for names in [&[][..], &[a][..]] {
            let files = &mut SimFs::new();
            let value = Value::Vector(Column::Symbols(names.to_vec().into()));
            assert_eq!(extend_domain(files, path, names).unwrap(), names);
            files.crash();
            assert_eq!(storage::load_value_in(files, path).unwrap(), value);
        }
    }

    #[test]
    fn domain_initialization_can_retry_after_partial_writes_and_sync_errors() {
        let path = Path::new("/sym");
        let words = [Sym::new("a"), Sym::new("b")];
        for fault in [
            Fault::Write { accept: 3 },
            Fault::NoSpace { accept: 7 },
            Fault::SyncFile,
            Fault::SyncDir,
        ] {
            let files = &mut SimFs::new();
            files.fail_next(fault);
            assert!(extend_domain(files, path, &words).is_err());
            assert_eq!(extend_domain(files, path, &words).unwrap(), words);
            files.crash();
            assert_eq!(
                files.contents(path).unwrap(),
                [storage::EMPTY_SYMBOLS.as_slice(), b"a\0b\0"].concat()
            );
        }
    }

    #[test]
    fn an_interrupted_append_is_durable_before_reusing_its_ordinals() {
        let path = Path::new("/sym");
        let old = [storage::EMPTY_SYMBOLS.as_slice(), b"a\0"].concat();
        let words = [Sym::new("a"), Sym::new("b")];
        for tail in [b"b\0".as_slice(), b"b\0partial"] {
            let files = &mut SimFs::new();
            fs::publish(files, path, &old).unwrap();
            let fd = files.open(path, OpenMode::ReadWrite).unwrap();
            fs::write_all(files, fd, tail).unwrap();
            files.close(fd).unwrap();
            assert_eq!(extend_domain(files, path, &words).unwrap(), words);
            files.crash();
            assert_eq!(
                files.contents(path).unwrap(),
                [old.as_slice(), b"b\0"].concat()
            );
        }
    }

    #[test]
    fn failed_domain_writes_release_the_lock_and_preserve_ordinals() {
        for fault in [
            Fault::Read,
            Fault::Write { accept: 2 },
            Fault::NoSpace { accept: 1 },
            Fault::SyncFile,
        ] {
            let files = &mut SimFs::new();
            let path = Path::new("/sym");
            let old = b"\xff\x01\x0b\0\0\0\0\0a\0\xff\0a\0";
            fs::publish(files, path, old).unwrap();
            let words = [
                Sym::new("a"),
                Sym::new("xyz"),
                Sym::new("xyz"),
                Sym::new(""),
            ];
            files.fail_next(fault);
            assert!(extend_domain(files, path, &words).is_err());
            assert_eq!(files.contents(path).unwrap(), old);
            let fd = files.open(path, OpenMode::ReadWrite).unwrap();
            files.try_lock(fd).unwrap();
            files.close(fd).unwrap();
            files.crash();
            assert_eq!(files.contents(path).unwrap(), old);
            let names = extend_domain(files, path, &words).unwrap();
            assert_eq!(
                names,
                [
                    words[0],
                    Sym::from_bytes(b"\xff"),
                    words[0],
                    words[1],
                    words[3]
                ]
            );
            files.crash();
            assert_eq!(
                files.contents(path).unwrap(),
                [old.as_slice(), b"xyz\0\0"].concat()
            );
        }
    }
}
