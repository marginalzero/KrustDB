# Verification, Conformance, and Profiling

## Workspace tests and lint

```sh
python3 capi/tests/workspace.py
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
```

The workspace runner builds the shared library and passes its path to the C client tests. The tests include round trips of every single-file value (a lambda saved by one process runs in another), injected short writes, full disks, failed renames and failed cleanup on both the real and simulated disks, a virtual filesystem's lifecycle, seeded model runs (among them a generated gather checked against an elementwise model, stable grading, and indexed against unindexed lookup), numerical reference checks for windows, weighted averages, statistics and matrices, fixed file fixtures from `25-files-io.qt`, separate reader and writer processes, interrupted replacement, simulated crashes and injected disk faults, partitioned databases built from independent file images, encoded files of every codec built by independent tools (Python's zlib, the `zstd` command, OpenSSL, hand-assembled literal blocks; see `engine/tests/fixtures/encoded/make.py`) with reads across block boundaries, shared and retried block decodes, wrong keys and damaged footers, RFC 8032 and NaCl box vectors, a checkpointed counter that must recover as 8 (not 3 or 11), every fault in a checkpoint followed by a crash or a clean restart, seeded fault schedules, server processes killed mid-request and mid-checkpoint with every acknowledged update checked to appear exactly once, a restore from a backup in another directory, nested calls between two server processes, and a separately compiled C client.

## Conformance suite

The [public workflow](../.github/workflows/conformance.yml) runs the Rust workspace, linked C client and Clippy on Linux and macOS. SQL tests also run on x86-64 and ARM64 Linux, with a separate CLI check for the default build.

The external q recordings and SQL conformance catalog require access to a private test repository. Only eligible private repositories run those actions. The [qualification report](roadmap/QUALIFICATION.md) describes earlier reference runs. To reproduce them locally, set `DB_TESTS` to the absolute path of a checkout of that suite and run these commands from the KrustDB workspace root.

```sh
cargo build --release --locked -p krustdb-engine --bin krustdb
binary="$PWD/target/release/krustdb"
server="$binary -p {port} --remote-files --q41-partition-errors --q41-partial-upsert"
(cd "$DB_TESTS" && tools/conform run --server "$server" wire)
(cd "$DB_TESTS" && tools/conform run --server "$server" --portable-contracts)
(cd "$DB_TESTS" && python3 compat/run.py portable --subject "$server")
```

Run the portable command even when the main catalog exits with failures, and report original catalog and portable counts separately along with both Git revisions, the platform, and the server flags.

Omit `--portable-contracts` to compare directly with the pinned q recordings. The conformance report distinguishes exact matches from accepted portable differences.

## Sampling a running evaluator

On Unix, start the target and sampling processes with the same `KRUSTDB_PROFILE_DIR`, an absolute path to a directory owned by the account running KrustDB with permissions `0700`. Use the same executable for both processes. From the sampling process, run `.Q.prf0 pid` with the target process ID to obtain the function name, source file, line, column, source text and instruction offset of each active q frame.

The target takes the snapshot at an evaluator or server-loop boundary. A target waiting for console input or inside a long native operation can time out. Profiling uses the interpreter for sampled lambda calls. The listener is local to the private directory and is removed on normal exit.
