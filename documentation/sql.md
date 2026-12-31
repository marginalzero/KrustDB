# Experimental native SQL

Build the engine with the optional `sql` feature. The default binary keeps the q console, k mode and legacy IPC. A SQL error always terminates the SQL request. It never triggers another language.

```sh
cargo build --locked --release -p krustdb-engine --features sql --bin krustdb
target/release/krustdb --sql 'SELECT 2 + 3 AS total'
target/release/krustdb -e 'k)2+3'
```

The SQL command starts a fresh database, accepts one read-only statement and returns a JSON object with ordered columns and positional rows. Use the Rust interface to share registered data. The line-oriented `--sql-adapter` is a trusted, local test transport. Keep it off the network.

## Reading a local column archive

`krustdb --column-store DIRECTORY` accepts a SELECT per input line against a single immutable archive. From Rust, use `sql::archive::Archive::open(path, cache_bytes)` and `archive.query(sql)`. This entry point reuses the SQL parser and result types and has its own restricted binder and scan executor. Only open trusted local data. It runs outside a registered database session and does not apply that session's table policy. See the [layout, supported expressions and cache controls](column-store.md).

For repeated cold reads, run `krustdb --index-archive DIRECTORY` once on a completed archive before opening it for queries, or call `Archive::build_index(path)`. This adds an optional `scan/` directory. Existing archives still open without an index. Keep the index, manifest and column files together as one immutable unit. Reimport to a new directory when the source changes.

## Reading registered data

```rust
use krustdb_engine::{Database, Session, sql::{SqlSession, SqlValue}};

let mut db = Database::new();
let mut q = Session::default();
let mut sql = SqlSession::new();
db.evaluate(&mut q, "stock:([]qty:2 7 9i)").unwrap();
db.register_sql_table(&mut sql, "inventory", "stock").unwrap();
let stmt = db.prepare_sql(&sql, "SELECT qty FROM inventory WHERE qty > $1 ORDER BY qty").unwrap();
let result = db.execute_prepared(&sql, &stmt, &[SqlValue::Integer(5)]).unwrap();
assert_eq!(result.rows.len(), 2);
```

Registration grants access to a relation by name. Use `TablePolicy` for column allowlists, row filters and metadata access. Resolve a fresh statement snapshot for each execution. Keyed tables expose keys followed by values. SQL uses independent nulls, checked integer arithmetic, exact decimals up to 38 digits, three-valued predicates and whole-row bag semantics. A physical column called `i` remains an ordinary column.

The native parser, binder and executor share KrustDB data without sending queries to an external database. The executor hashes eligible single-column equality joins, preserving duplicate and outer row order. Simple BIGINT aggregates and small ordered or unordered pages on supported q snapshots can scan columns directly. The executor still checks input limits and q conversion errors. Other plans use buffered rows, and more complex joins can scan both inputs exhaustively. Resource checks are cooperative and the memory estimate is approximate. There is no disk spill, streaming cursor, network SQL endpoint or performance guarantee. Time-zone conversion reads system TZif files.

Use `execute_sql_asof` with `AsofRequest` to specify the time comparison, key, tie column and optional nanosecond tolerance. `TIME_BUCKET` rounds down relative to its origin, including negative offsets.

## Extended queries

Supported forms include recursive UNION, LATERAL sources, NATURAL joins, GROUPING SETS, ROLLUP, CUBE, QUALIFY, ordered aggregates, UNNEST with ordinality, generate_series, scalar JSON extraction and simple row patterns. Recursion has a 10,000-iteration guard. A query can expand up to 4,096 grouping sets. The JSON path subset handles fields and array indexes. The pattern matcher handles ordered variable sequences and a subset of measures and predicates.

```sql
WITH RECURSIVE step(n) AS (
    VALUES (1) UNION ALL SELECT n + 1 FROM step WHERE n < 4
)
SELECT n, SUM(n) OVER (ORDER BY n) AS cumulative FROM step ORDER BY n
```

## In-memory writes

```rust
use krustdb_engine::{Database, sql::write::WriteStore};

let db = Database::new();
let store = WriteStore::default();
let mut writer = store.connect();
writer.execute(&db, "CREATE TABLE bins(k INTEGER PRIMARY KEY, n INTEGER CHECK(n>=0))", &[]).unwrap();
writer.execute(&db, "BEGIN", &[]).unwrap();
writer.execute(&db, "INSERT INTO bins VALUES(1,5),(2,9)", &[]).unwrap();
writer.execute(&db, "COMMIT", &[]).unwrap();
```

Only tables created in a `WriteStore` are writable. Relations imported with `WriteStore::new(sql_session)` stay read-only and can change outside the store. The transaction snapshot guarantee covers SQL-owned tables. Connections share the store's committed catalog. Each statement stages a private candidate. A failed statement leaves the previous transaction state available. SAVEPOINT, ROLLBACK TO and RELEASE act on the latest matching name. A failed deferred check leaves the transaction available for repair or rollback. A concurrent commit causes a stale writer to receive SQLSTATE `40001`. Roll back and retry the whole transaction. Dropping a connection discards its uncommitted state.

A successful commit makes data visible **in this process only**. Closing the last store and connection loses all data. There is no persistent log, recovery, distributed transaction or write path into q globals or historical files.

The supported subset includes table creation and CTAS, column addition and renaming, views, index declarations, primary and unique keys, CHECK, generated columns, simple foreign keys, selected cascades, INSERT, UPDATE, DELETE, targeted conflicts, MERGE and RETURNING. Index declarations validate uniqueness where requested. Scans do not use physical secondary indexes. MERGE accepts named relations and applies the first qualifying clause to each matched or unmatched source row. Multiple changes to one target fail atomically. Bind parameters currently apply to reads.

## ClickHouse migration subset

Use `sql::clickhouse::ClickHouseSession` explicitly. The compatibility target is ClickHouse local 26.12.3.7 with one worker, `join_use_nulls=0`, `transform_null_in=0` and UTC conversions. Use `setting` and `bind` for session settings and integer parameters. `SETTINGS` on a query is temporary. Use `query_registered` for a named list of visible KrustDB relations. It checks authorization and loads their current snapshots on each call. The trusted `initialize` method accepts a limited set of setup statements in memory.

```rust
use krustdb_engine::{Database, sql::clickhouse::ClickHouseSession};

let db = Database::new();
let ch = ClickHouseSession::default();
let block = ch.query(&db, "SELECT sumIf(number,number>1) AS n FROM numbers(5)").unwrap();
assert_eq!(block.columns[0].type_name, "UInt64");
```

The dialect includes selected typed conversions, arrays and lambdas, per-key limits, PREWHERE, explicit ALL, ANY and ASOF joins, conditionals, aggregate combinators and window functions. Its integer type labels retain signedness and width. Full-range UInt64 results can use a scale-zero decimal payload. Date/time helpers use UTC. Non-finite floats require an explicit conversion before JSON output.

The migration layer executes locally. It models insert-block views and a single replacement key with a version for FINAL. SAMPLE supports the full sample only. Aggregate states are internal. Small-domain uniq and quantile calculations use full input values. Large-scale approximation behavior, ClickHouse storage formats, network protocols, distributed semantics, general DDL and unrestricted SQL compatibility are outside this subset.

## Verification

```sh
cargo test --locked -p krustdb-engine
cargo test --locked -p krustdb-engine --features sql --test 'sql_*'
python3 capi/tests/workspace.py
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
```
