# KrustDB

<p id="krustdb-readme-brand" align="center">
  <img id="krustdb-readme-icon" src="documentation/assets/krustdb-icon.png" alt="KrustDB" width="192" />
</p>

**Version:** `v0.1.0` (managed with [ssmver](https://github.com/hjoncour/ssmver) · [Versioning](documentation/versioning.md) · [Changelog](CHANGELOG.md))

KrustDB is a Rust column-store engine implementing q, k, qSQL, durable logging, historical databases, q IPC, a C library (`libkrustdb`), and optional native SQL. Runtime variables (`.z.K`/`.z.k`, `.Q.k`/`.Q.K`) report the kdb+ 4.1 compatibility target; package releases follow SemVer via [`ssmver.toml`](ssmver.toml) (`krustdb --version`).

## Quickstart

```sh
cargo build --release --locked
./target/release/krustdb --version
./target/release/krustdb -e '1+2'
./target/release/krustdb -p 5010
./target/release/krustdb setup.q -L trade.log -p 5010
```

```q
trade:([]sym:`A`B`A;px:10 20 30;qty:2 3 4)
exec sum px*qty from trade where sym=`A   / 140
`trade insert (`C;40;5)                    / ,3
```

## Documentation

| Topic | Guide |
|---|---|
| Language, values, array operations & scans | [documentation/language.md](documentation/language.md) |
| Storage, durability, HDBs & encoded files | [documentation/storage.md](documentation/storage.md) |
| Runtime, IPC connections & C library | [documentation/runtime.md](documentation/runtime.md) |
| Experimental native SQL & column archives | [SQL guide](documentation/sql.md) · [Column archives](documentation/column-store.md) |
| On-premises, cloud, TLS & native packages | [documentation/DEPLOYMENT.md](documentation/DEPLOYMENT.md) |
| Two-day tick deployment example | [documentation/examples/tick/README.md](documentation/examples/tick/README.md) |
| Verification, conformance & profiling | [documentation/verification.md](documentation/verification.md) |
| Qualification & component coverage | [documentation/roadmap/QUALIFICATION.md](documentation/roadmap/QUALIFICATION.md) |
| Versioning & releases (`ssmver`) | [documentation/versioning.md](documentation/versioning.md) · [CHANGELOG.md](CHANGELOG.md) |

## Verification

```sh
python3 capi/tests/workspace.py
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
```

See [documentation/verification.md](documentation/verification.md) for the conformance suite and evaluator profiler.

## License

KrustDB is licensed under the [GNU Affero General Public License, version 3 only](LICENSE) (`AGPL-3.0-only`). Third-party components retain their respective licenses.
