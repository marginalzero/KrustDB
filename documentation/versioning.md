# Versioning and Releases

KrustDB uses [`ssmver`](https://github.com/hjoncour/ssmver) to manage [Semantic Versioning 2.0.0](https://semver.org/) (`MAJOR.MINOR.PATCH`), starting at **`0.1.0`**.

## Single source of truth (`ssmver.toml`)

The canonical version lives in [`ssmver.toml`](../ssmver.toml) and is synced in lockstep to root [`Cargo.toml`](../Cargo.toml) (`[workspace.package]`) and `Cargo.lock`, which `krustdb-engine` and `krustdb-capi` inherit via `version.workspace = true`.

- **CLI:** `krustdb --version` (or `-V`) prints `krustdb <version>`.
- **Rust API:** `krustdb_engine::VERSION` exposes the compiled package version string.
- **Release packages:** `deployment/packaging/build.sh` and `deployment/packaging/windows.py` embed the workspace version in archive names (`krustdb-v<version>-<target>.tar.gz` / `.zip`) and their `.sha256` manifests.
- **Changelog:** Human-readable release notes live in [`CHANGELOG.md`](../CHANGELOG.md).

## Developer setup

Install `ssmver` and activate the local git hooks in your clone:

```sh
cargo install --git https://github.com/hjoncour/ssmver.git
ssmver init
ssmver status
```

`ssmver` bumps `ssmver.toml` and propagates the version to managed Cargo targets automatically based on commit message prefixes configured in [`ssmver.toml`](../ssmver.toml):

| Commit prefix | Bump |
|---|---|
| `fix:` | Patch (`0.1.0` → `0.1.1`) |
| `feature:` | Minor (`0.1.0` → `0.2.0`) |
| `release:` | Major (`0.1.0` → `1.0.0`) |

Run `ssmver status` to verify all managed targets match `ssmver.toml`, or `ssmver update` after upgrading the `ssmver` binary.

## Compatibility target vs. package version

KrustDB's SemVer version tracks KrustDB itself. The q runtime variables `.z.K` / `.z.k` (and standard library `.Q.k` / `.Q.K`) remain pinned to the kdb+ 4.1 compatibility target (`4.1` / `2026.10.23`) so q programs checking the dialect version continue to work.

## Automated releases

When a version bump in `ssmver.toml` is merged to `master`, the `ssmver`-generated [release workflow](../.github/workflows/release.yaml) creates the `vMAJOR.MINOR.PATCH` Git tag and GitHub Release. Pushing a `vMAJOR.MINOR.PATCH` tag also triggers the [Native packages](../.github/workflows/packages.yml) workflow to build and verify checksummed archives for Linux (`x86_64`, `aarch64`), macOS (`aarch64`), and Windows (`x86_64`).
