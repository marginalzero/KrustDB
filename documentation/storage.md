# Storage, Durability, and Historical Databases

KrustDB stores plain q object files, compressed and encrypted block containers, durable write-ahead logs with checkpoints, and splayed or partitioned historical databases.

## Durable mode

`-L LOG` replays the log at startup, after the script, then appends a record for every top-level request that changes state and syncs it before replying. `-l LOG` writes without syncing, as q's `-l` does. The log is a q log file: the header `ff 01 00 00 00 00 00 00`, then one serialized record per request.

A record holds what the request committed, not the request: one function-and-argument record whose argument lists each changed name with its final value (`` (`set;`x;v) ``), the rows appended to a table that only grew (`` (`insert;`t;rows) ``) or a deletion. Replay applies those values without evaluating anything again, so a request that read the clock (`stamp:.z.p`), ran through `.z.pg` or `.z.ps` or changed several names recovers exactly the state that was acknowledged, in one step. q's `-11!` can replay the same records. The wire form carries an enumeration as the symbols it stands for, so a value holding enumerations (as an atom, a vector, a table or keyed-table column, or a list or dictionary item) is logged with a small q function that enumerates them again against their domain, such as `` {@[x;`s;{`sym$x}]} ``.

A named keyed-table upsert can log its accepted batch. In the root q namespace, a request that updates separate simple keyed tables and scalar bindings once each can carry those batches and scalar values in the same atomic record. Repeated edits to the same binding, rebindings and more complex mixed writes keep the existing full-value or source fallback.

A record is used only when decoding it, and running those functions, gives exactly the committed values: floats compared bit for bit, and each enumeration with its whole domain, since `insert` compares whole domains. Otherwise (a view definition, opening a database, a binding to an on-disk table, an enumeration inside a function, a domain that changed since its values were enumerated) a request evaluated directly is logged as its source text or as a function and its arguments, and replay evaluates it again. A message served by `.z.pg` or `.z.ps` has no such fallback, since its message replayed alone would bypass the handler: it fails with `'log: changes made by .z.pg or .z.ps have no log form` and changes nothing. Logs written before commit records hold only source records, so they recover what re-evaluation produces, not necessarily the original clock readings or handler results. A request that fails, or whose record cannot be written, leaves no change. An incomplete final record is removed on the next start. A damaged record or a record that fails on replay stops startup with its offset and leaves the file as it was. Damage that only looks like an unfinished record (a damaged length, say) is treated as corruption when whole records follow it, so acknowledged records after it are never cut off. Namespace and k-mode switches are recorded so that replayed source records run as they originally did.

`-L` acknowledges a change only after its record is synced: a crash, even of the machine, keeps every acknowledged change exactly once, and a change whose reply was lost may or may not be there. `-l` acknowledges after the write, before the sync: a process crash keeps everything, a machine crash can lose the most recent acknowledged changes, and neither repeats one.

`\l` with no argument checkpoints, as in q: every global goes into one exact commit record in `LOG.checkpoint` (itself a q log, so `-11!` can restore it), and `LOG` is replaced by a new, empty generation. Both files begin with a marker record naming the generation and the database (a random GUID chosen when the log is created), which does nothing when replayed. A checkpoint is never paired with another database's log: opening the two fails instead. A log written before markers named the database is given a name the first time it opens and replays. The checkpoint commits when its file is renamed into place; at startup a log of an older generation than the checkpoint is already covered and is replaced, not replayed, so a crash at any step neither loses nor repeats an acknowledged change. If the log cannot be replaced after the checkpoint commits, logging stops until a restart finishes the replacement. Checkpoints preserve pending textual views in their defining namespace and language mode. A cached view, a view with additional runtime dependencies, a view without source text, or an opened database causes the checkpoint to fail before publication.

```sh
krustdb --inspect-log db.log   # generation, records, the last valid byte and any damage
krustdb --inspect-lineage db.log  # verify db.log.checkpoint and report proof capacity
krustdb --repair-log db.log    # cut a damaged log back to its last complete record
```

`--inspect-lineage LOG` and `Database::inspect_lineage` read the checkpoint without opening a writer or replaying requests. They report the stored lineage size and the space left under the 2,147,483,647-byte limit after converting old entries to the current format. An absent checkpoint or one without lineage has no report. Inspection verifies the checkpoint and can read the entire snapshot. It excludes the active log and pending backup points.

Each new generation adds 93 bytes plus 16 per distinct retained prefix. Through 4,096 journal records the writer keeps every boundary, including the empty one. Larger generations keep the empty and final prefixes and verified backup points. Divide remaining bytes by the reported cost per generation to estimate how many more checkpoints fit **if the latest prefix count repeats**. A change in write rate or backup cadence can change that estimate. Inspection neither discards history nor raises the limit.

`Database::backup_log(dir)` copies the checkpoint and the log as acknowledged so far into another directory; opening that copy rebuilds the same state. Before changing anything it refuses the live log's own directory under any spelling (`.`, `..` and symbolic links resolved), a directory holding another database's log or checkpoint, and one holding a newer backup of the same database. Refreshing an older backup of the same database writes the checkpoint first and the log second, so a backup interrupted between them opens to a state the database really had: the old backup, the new checkpoint or the new backup. q's own interface works on log files: `` `:f set () `` writes the empty log header, `` h enlist (`upd;`t;x) `` appends one record through a file handle (a list appends one record per item), `` -11!`:f `` replays the records with `value` and returns their count, `` -11!(n;`:f) `` replays the first `n`, `` -11!(-1;`:f) `` counts them and `` -11!(-2;`:f) `` checks them. A last record cut short gives `'badtail`, and `-2` gives the count and the valid length; a tail too short for a record header, or a file that is not a log, gives `'type`.

## Historical databases

`\l dir` moves into the directory, as q does, and publishes it as a new generation:

- object files become globals;
- a directory with a `.d` manifest is a splayed table;
- directories named by date, month (`2026.12`), year (`2026`) or integer (`0`) are partitions, in the root or in the segments `par.txt` lists. Each table found in any partition becomes one partitioned table over all of them, with a virtual column named after the partition kind (`date`, `month`, `year` or `int`). Partitions sort by value; equal values keep segment order.
- `.Q.pf`, `.Q.pv`, `.Q.pt`, `.Q.pd`, `.Q.PD`, `.Q.D`, `.Q.u` and `.Q.pn` describe the partitions.

After loading a historical database, call `.Q.MAP[]` to retain its current partition columns for subsequent queries, counts and ordinal reads. A second call refreshes all retained partitions together. A failed refresh preserves the previous snapshot. Reloading the database releases the snapshot and resumes reads from disk. Size memory for the decompressed data when mapping compressed partitions.

Enumerated symbol columns resolve against the domain file named in their header, such as `sym` in the root. Only when that file is missing does the global of the same name stand in for it, as in q; a domain file that is damaged, of the wrong type or unreadable fails the read with its path, rather than labelling rows with another domain's symbols. A query opens only the columns its clauses and select phrase name, and a where clause that names only the partition column is decided per partition before any of that partition's files are opened. A query with no matching partition keeps the declared column types. A partition that lacks a table fails when read (`'./2020.01.01/t/s. OS reports: No such file or directory`) until `.Q.chk` writes it an empty table.

```
market/sym
market/2026.12.01/trade/{.d,sym,px,qty}
market/2026.12.02/trade/{.d,sym,px,qty}
```

### Writing splayed and partitioned tables

| Expression | Effect |
|---|---|
| `` `:t/ set t `` | Write a table splayed: each column file, then `.d`. Symbol columns must be enumerated (`'type` otherwise). A column of vectors of one type, such as strings, uses q 4.1's layout: `col` holds each item's end offset and `col#` the data. A column of mixed items or symbol lists has no splayed form here (`'type`) |
| `` .Q.en[`:db;t] `` · `` .Q.ens[`:db;t;`name] `` | Enumerate a table's symbol columns against the domain file, appending new symbols in the order they first appear |
| `` .Q.dpft[`:db;2026.12.01;`sym;`trade] `` | Write global `trade` as a partition, sorted by `sym`, with `sym` first and marked `p#`. `.Q.dpfts` names the domain; `.Q.dpt` and `.Q.dpts` skip the sort |
| `` `:t/ upsert rows `` · `` @[`:t/;`c;f] `` · `` .[`:f;();,;x] `` | Append to a splayed table, amend a column file or amend a standalone file. Amending a new column leaves the table's column list (`.d`) unchanged |
| `` get `:t/ `` · `` .Q.chk[`:db] `` | A splayed table (IPC clients receive q's reference form); fill partitions missing a table |

Use `.Q.dsftg[d;src;fields;spec;transform]` to import fixed-width records into a partition. For example, `src` can contain a file symbol, a byte offset and zero to read through the end. `spec` uses the binary record types and widths accepted by dyadic `1:`. The callback receives a table of at most `.Q.M` rows, capped at one million. The import validates the source range, accumulates the callback's output, enumerates symbol columns and publishes one append. Allow memory for the transformed result and the existing destination table during publication. [KX fixed-record import](https://code.kx.com/q/ref/dotq/#dsftg-load-process-save)

Enumeration appends to a symbol domain under an exclusive file lock. KrustDB syncs the domain before writing columns that refer to new symbols. Writers following this protocol agree on every symbol's position, and earlier positions never change. Enumerated columns are written with q's 4096-byte header naming their domain, and `u#`, `p#` and `g#` columns carry q's index image, built from q's cell hash.

To add a column to a splayed table, create its file with the same number of rows as the existing columns. Then include its name in `.d` in the desired order. Coordinate these two writes with other users of the table. In this example the first `cols` returns `` `a`b `` and the second returns `` `c`a`b ``.

```q
`:t/ set ([]a:1 2 3;b:4 5 6)
@[`:t/;`c;:;til 3]
get `:t/c
cols get `:t/
`:t/.d set `c`a`b
cols get `:t/
```

KrustDB stages splayed and partitioned tables in a hidden sibling directory under a table lock. Appends and column amendments preserve unrelated files, symlinks and permissions. Publishing a new table takes one rename. To replace a table, KrustDB records a durable intent, moves the old directory aside and renames the staged directory into place. A failure before commit leaves the old table intact. After commit, the call or the next open completes the replacement.

External readers can see a missing table between renames or combine columns from different generations. Coordinate the entire read with writers, or keep the directory open and verify its identity against the table path after reading. Retry the entire read if the path disappears or the identity changes.

### q 4.1 storage compatibility flags

Splayed upserts are atomic by default. Applications that depend on q 4.1's column-by-column type errors can set `--q41-partial-upsert` (or call `Database::set_q41_partial_upsert(true)`). If a later column rejects the incoming type, preceding columns keep their appended rows and the operation returns `type`. A retry can append those rows again. The engine publishes the prefix and unchanged suffix as one recoverable directory generation. Direct column reads show their physical lengths. A filtered query may gather available row positions across columns of unequal length. Materializing a ragged table or gathering unavailable positions signals `length`.

Programs that trap q 4.1 errors on historical queries can start the server with `--q41-partition-errors`. Partitioned `exec` then signals `nyi`, and selecting a direct `med` aggregate on a partitioned table signals `part`. To compute a median in that mode, select the input into memory first. The default engine supports both partitioned operations. Embedders can call `Database::set_q41_partition_errors(true)`. [KX median reference](https://code.kx.com/q/ref/med/)

## Local files

From a disposable directory, the following expressions save and reload a plain long vector across two invocations of the executable:

```q
`:prices set 4 5
get `:prices
```

`set` and `get` handle every value with a single-file form (and, with a trailing `/`, splayed tables; see [Historical databases](#historical-databases)): fixed-width vectors as flat files, and atoms, symbol vectors, dictionaries, tables, keyed tables and lambdas as sequential files, in q's formats. A symbol vector is written with a zero count and read to the end of the file, as q does, so symbols can be appended. Missing directories are created. A save writes and syncs a hidden temporary sibling, renames it over the target, then syncs the parent directory; a failure before the rename leaves the previous file and removes the temporary one. Malformed files are rejected before anything is allocated for them. A failed file operation reports q's error, such as `'x. OS reports: No such file or directory`.

A standalone mixed list can occupy a q mapped object file and its `#` data and `##` symbol companions. KrustDB serializes family writes in the parent directory and uses a synced undo journal to recover an interrupted replacement. KrustDB readers see a complete generation. Allow memory and free disk space for the prior family during replacement. Pause writes while copying these individual files or reading them with another engine. An unrelated file occupying a required companion name causes the save to fail.

| Verb | Effect |
|---|---|
| `` read1 `:f `` · `` read1 (`:f;i;n) `` | The file's bytes, or `n` bytes from offset `i` |
| `` read0 `:f `` · `` read0 (`:f;i;n) `` | The file's lines |
| `` `:f 0: lines `` · `` `:f 1: data `` | Replace the file with text lines or raw bytes |
| `` h:hopen `:f `` | A handle appending to the file: `h "text"` and `h bytes` write raw, `neg[h] lines` writes lines, `hclose h` closes |
| `` hcount `:f `` · `` hdel `:f `` | A file's size; remove a file or empty directory |
| `` key `:dir `` · `` key `:f `` | A directory's sorted entries, the file itself, or `()` when nothing is there |
| `` hsym `name `` · `` save `t `` · `` load `t `` | A file symbol; a global to or from the file named after it |

## Encoded files

A file can be compressed, and encrypted, in q's block containers: `kxzipped`, or `kxzippEd` when encrypted. Every reader sees logical bytes, so `get`, `\l`, splayed and partitioned columns, `read1`, `read0` and `hcount` work on encoded files as on plain ones; a ranged read decodes only the blocks it covers.

```q
(`:x;17;2;6) set til 100000      / 128 KiB logical blocks, zlib, level 6
.z.zd:17 5 1                      / the default for every set: zstd, level 1
(`:t/;`a`b!((17;2;6);(17;1;0))) set t   / per column of a splayed table
-21!`:x                           / compressedLength, uncompressedLength, algorithm, logicalBlockSize, zipLevel
-19!(`:x;`:y;17;4;9)              / write y as x's bytes, encoded
-36!(`:kek.key;"password")        / load the master key; algorithm + 16 encrypts
```

| Algorithm | Codec |
|---|---|
| 0 | none (a plain file) |
| 1 | q's IPC compression |
| 2 | zlib, level 0 to 9 |
| 3 | Snappy |
| 4 | LZ4 (LZ4HC), level 0 to 16 |
| 5 | Zstandard, level -7 to 22 |

The logical block size is 2^12 to 2^20 bytes; other values give q's errors, such as `'bad blockSize 2048 for tmp/x$`. A block that would not shrink is stored raw. zlib output is zlib's own, so sizes match q's (`` .z.zd:17 2 6; `:f set 1 2 3 `` gives a 77-byte file, as in q). Appends and amends keep a file's encoding; symbol domains and `.d` stay plain, so domains remain appendable. The footer's block directory is checked against the file before any block is read, and damage is reported for what it is (a footer or block outside the file, an inconsistent directory, a block that does not decode).

An encrypted file holds each block in AES-256-CBC under a random per-file key; its footer, with that key, is AES-256-CBC under the master key with an HMAC-SHA256 tag. The master key comes from a key file made by `openssl rand 32 | openssl enc -aes-256-cbc -md SHA256 -pbkdf2 -iter 50000 -salt -out kek.key`; each `Database` holds its own. Without it an encrypted file fails with `needs a master key`, and with the wrong one with `does not authenticate`.

Decoded blocks are cached per process, keyed by path, file version and block, so a replaced file is decoded afresh and readers missing one block together decode it once; a failed read is not cached. `-18!x` compresses a serialized value as q's IPC does, `-22!x` is its serialized length, and `.Q.gz` (`-35!`) gzips `(level;text)` and gunzips text. `krustdb_engine::crypto` provides NaCl-compatible boxes and Ed25519 signatures for host modules, with keys separate from storage keys.

## Virtual filesystems

`Database::mount("mem://", backend)` registers a virtual filesystem: every file verb on a path starting with the prefix goes to that backend. Each open file remembers its backend, so a handle keeps working after the prefix is unmounted, closes there exactly once, and the backend is dropped once its last file closes.
