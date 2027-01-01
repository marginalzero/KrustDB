# Changelog

All notable changes to KrustDB will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning 2.0.0](https://semver.org/spec/v2.0.0.html). See [documentation/versioning.md](documentation/versioning.md) for the release policy.

## [Unreleased]

## [0.1.1] - 2027-01-01

### Changed

- Improved analytical scans, grouped reductions, text filters and joins on ARM64 and x86-64. The default archive reader still uses a 512 MiB input cache.
- The archive importer now records integer bounds and exact totals per partition. Existing archives remain readable. Reimport to populate the new statistics and rebuild optional scan indexes.
- Added patch bumps for performance and maintenance commits in branch mode.

### Fixed

- The archive reader now counts distinct values from runtime equality codes on every execution. Only a complete, dense equality index built during import can supply a full-column count directly.

## [0.1.0] - 2026-12-29

### Added

- **Core column-store engine (`krustdb-engine`)**: q/k evaluator, bytecode compiler for closed lambdas, qSQL queries, joins, views, namespaces, and parallel columnar execution kernels.
- **Storage & durability**: atomic single-file persistence (`set`/`get`), compressed and encrypted block containers (`zlib`, Snappy, LZ4, Zstandard, AES-256-CBC), splayed and partitioned historical databases (`.Q.MAP[]`, `.Q.dpft`, `.Q.dsftg`), durable write-ahead logs (`-L`/`-l`), checkpoints, lineage inspection, and backups.
- **Networking & C ABI (`krustdb-capi`)**: q IPC server/client (capabilities 0–6, compression, async fan-out `-25!`, socket inspection `-38!.z.H`), HTTP/WebSocket, native TLS/mTLS with live certificate rotation, and `libkrustdb` (`capi/include/krustdb.h`).
- **Experimental native SQL (`--features sql`)**: read-only SQL, extended analytical queries and SQL/JSON, isolated in-memory SQL writes/transactions, ClickHouse migration subset, and read-only column archive scans (`--column-store`).
- **Deployment & tooling**: native package scripts for Linux, macOS, and Windows, Docker image, Terraform reference modules (AWS, Azure, GCP), two-day tick example, and benchmark adapters.
- **Versioning (`0.1.0`, [`ssmver`](https://github.com/hjoncour/ssmver))**: `ssmver.toml` with lockstep Cargo workspace sync (`Cargo.toml` / `Cargo.lock`), `ssmver`-generated GitHub Release workflow (`.github/workflows/release.yaml`), `krustdb --version` / `-V`, `krustdb_engine::VERSION`, and versioned release package naming (`krustdb-v0.1.0-<target>`).
