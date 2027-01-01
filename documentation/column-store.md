# Immutable column archives

Use [the Parquet importer](../tools/pack.py) to store a read-only dataset as q vectors. The optional [native SQL reader](sql.md) can query the resulting directory directly.

## Try a small archive

From the repository root, build the SQL executable and create an isolated Python environment with NumPy and PyArrow. The example uses Python 3.12 or later and a new temporary directory.

```sh
cargo build --release --locked -p krustdb-engine --features sql --bin krustdb
work=$(mktemp -d)
python3 -m venv "$work/venv"
py="$work/venv/bin/python"
"$py" -m pip install numpy==2.6.0 pyarrow==27.0.0
"$py" - "$work/orders.parquet" <<'PY'
import sys
import pyarrow as pa
import pyarrow.parquet as pq

pq.write_table(pa.table({"shop": ["A", "B", "A"], "units": [3, 5, 4]}), sys.argv[1])
PY
db="$PWD/target/release/krustdb"
"$py" tools/pack.py --table orders --out "$work/orders" "$work/orders.parquet"
echo 'SELECT shop, SUM(units) FROM orders GROUP BY shop ORDER BY shop' | "$db" --column-store "$work/orders"
```

The totals are 7 units for A and 5 for B. The CLI accepts one SELECT per line and returns a JSON object with column metadata and rows or an error. Exact integer sums are decimal strings. The directory name and table name are independent.

## Index an archive

Stop readers before adding indexes to a complete, trusted archive.

```sh
"$db" --index-archive "$work/orders"
```

The builder writes a temporary directory and renames it to `scan/` only after it finishes. It refuses to replace an existing index. The manifest must match the index when the reader opens the archive. Keep the entire directory immutable because the reader does not check every byte of the original columns at open time.

The importer compresses vectors with Zstandard by default. Add `--compression lz4` to trade more disk space for faster decoding. Both codecs support indexed and unindexed archives. The reader detects the codec from each file. Changing compression requires a new import.

For a new archive, `--index-with` builds the index before publication. The importer uses smaller compression blocks for point reads and sorts each local dictionary to group common prefixes. It remaps the IDs to preserve input row order.

```sh
"$py" tools/pack.py --index-with "$db" --table orders --out "$work/indexed" "$work/orders.parquet"
echo 'SELECT COUNT(DISTINCT shop) FROM orders' | "$db" --column-store "$work/indexed"
```

Indexes cost additional space and import time. Range bounds skip partitions that cannot match. Equality codes support grouping and distinct counts across partitions. Substring filters rule out blocks where a sequence is absent and check possible matches against the original bytes. No query results are stored.

New indexes record whether every local dictionary in a column is strictly sorted. For a short ordered page, the reader can rank rows by local dictionary position and then compare the winning strings across partitions. Older indexes remain readable and use the original text ordering path.

For clustered integer columns that fit in a signed 32-bit value, the index builder can store a lossless run-length encoding. It records each value and the end of its consecutive rows within a partition. The builder skips columns averaging fewer than 32 rows per run. Count filters and byte-key histograms can scan these records directly. Very long runs also let the reader intersect successive predicates using the original row positions. Decoded runs share the input cache budget.

The substring index marks the first and last blocks of any dictionary value that spans multiple blocks. A missing trigram at either end rules out the value before the reader fetches further blocks. Positive candidates still require a comparison with the original bytes. Older indexes retain their original first-block checks.

An equality index records during import whether every ID in its domain actually occurs. An unfiltered distinct count can use that domain size after validating the complete indexed ID stream. When the reader builds equality codes at query time, it counts the IDs on every execution, including cache hits. Partial reads, filters, unused dictionary entries and gaps in an integer range also require counting the IDs that occur. Older indexes use the existing scan.

When grouping string lengths by a clustered integer key, the reader can add up run lengths across partitions before opening the strings. A group that is too small to meet a minimum count in `HAVING` cannot qualify after empty values are removed. The reader checks the final count again after filtering.

## Format and limits

The importer accepts non-null integers fitting a signed 64-bit value and UTF-8 text or binary columns. Supply matching schemas across input files and unique ASCII identifiers, ignoring case. Use a fresh output directory. The format supports up to 4,096 columns and 4,096 nonempty partitions of up to one million rows each.

A `columns` manifest records the format, table name, partition row counts and field names and types. Each numbered partition stores a q vector per column. Numeric values use unsigned bytes or signed 16-, 32- or 64-bit integers. Dictionary-encoded strings use an ID vector, `.off` offsets and `.str` bytes. All integer bit patterns represent values, even where a standalone q reader might interpret a sentinel.

The importer writes a `statistics` file for archives with integer columns, with or without scan indexes. Each partition records the minimum, maximum and exact signed 128-bit sum for each integer column. The reader verifies the metadata against the manifest. It can use these bounds to skip partitions and combine statistics for ungrouped aggregates when every row of each surviving partition qualifies. Partial selections still read the values. No results of SQL statements are stored. Existing archives without this file remain readable.

Keep the manifest, statistics, vectors and any scan indexes together as one immutable archive. Reimport the archive to change the data. The metadata checksum covers the manifest and statistics, so replacing a vector in isolation can leave the metadata stale.

The [archive planner](../engine/src/sql/archive/plan.rs) handles single-table projections, filters, grouping, aggregates, ordering and pagination. It has no joins, updates or disk spill. `octet_length` measures bytes. `minute_of_hour` and `minute_start` use signed Unix seconds in UTC. `url_host` extracts hosts from supported HTTP or HTTPS URLs with a path, leaving unmatched strings unchanged.

The default decoded-input cache is 512 MiB per handle. Set `KRUSTDB_COLUMN_CACHE_BYTES=0` to disable retention. This budget excludes active query data, intermediate results and output. Set `KRUSTDB_THREADS` to control parallelism. Rust callers can use `krustdb_engine::sql::archive::Archive::open(path, cache_bytes)`, `query(sql)`, `cached_bytes()` and `clear()`.

The reader leaves at least half its memory target outside the input cache. It uses the smallest available limit from physical memory, the configured workspace and the Linux cgroup memory ceiling when exposed at the cgroup root. To plan for a smaller share, set `KRUSTDB_COLUMN_MEMORY_BYTES` to a positive byte count or call `Archive::open_with_memory_target(path, cache_bytes, memory_bytes)`. This target guides planning. It cannot guarantee a process-wide memory bound.

When the memory target provides less than 24 bytes per input row, the reader reduces its cache for wider scans and grouping by URL host. At 2 GiB for 100 million rows these queries retain at most 128 MiB. Narrow scans can use a larger share again, up to one quarter of the target for a single ordinary input or half for one or two indexed inputs.

On these smaller readers, the engine can build equality codes one column at a time and release columns used only for filters before fetching the grouping keys. Sparse string projections keep just the selected dictionary entries. For short pages ranked by count over two wide numeric keys, the engine can process subsets of the hash buckets in separate passes and merge their winners before applying the offset. These choices trade additional reads for lower peak memory.

On a constrained reader, large text frequency queries first compute upper bounds on group counts. For untransformed text keys, the reader can use up to a quarter of the target to keep each local spelling's weight, first row and hash tag. It can then fetch just the likely winners, compare the actual strings and verify the cutoff including ties. If the list is too large or a hash collision prevents verification, it can scan the column again. If the bounds cannot eliminate groups, the ordinary grouping plan remains available.

Even without a `scan/` directory, a handle can retain the per-row equality codes it builds for a column. Later queries can reuse them for grouping and distinct counts within the same cache budget. The reader evaluates filters and aggregates on each request. Worker scratch space and filtered text projections are local to the current query.

On older archives, a complete numeric scan can also retain partition bounds in that budget. Later filters can skip partitions outside the requested range. A filtered count can use a partition's row count when its bounds prove that every row qualifies.

An ordered read can skip a partition only when its best possible key cannot enter the requested page. A complete dictionary sort can retain bounds for nonempty strings using the first eight bytes. The reader checks tied prefixes against the full strings and preserves input order for equal keys. These bounds stay in memory and are discarded by `clear()`.

For byte lengths, an indexed reader can use dictionary offsets directly. An unindexed reader first validates the text and UTF-8 boundaries. With retention enabled, a complete check covers later length reads on the same immutable column until `clear()`. Reading the actual strings still requires their bytes.
