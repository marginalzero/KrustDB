# Versioning and Releases

KrustDB uses [`ssmver`](https://github.com/hjoncour/ssmver) to manage [Semantic Versioning 2.0.0](https://semver.org/) (`MAJOR.MINOR.PATCH`), starting at **`0.1.0`**.

## Single source of truth (`ssmver.toml`)

The canonical version lives in [`ssmver.toml`](../ssmver.toml) and is synced in lockstep to root [`Cargo.toml`](../Cargo.toml) (`[workspace.package]`) and `Cargo.lock`, which `krustdb-engine` and `krustdb-capi` inherit via `version.workspace = true`.

- **CLI:** `krustdb --version` (or `-V`) prints `krustdb <version>`.
- **Rust API:** `krustdb_engine::VERSION` exposes the compiled package version string.
- **Release packages:** `deployment/packaging/build.sh` and `deployment/packaging/windows.py` embed the workspace version in archive names (`krustdb-v<version>-<target>.tar.gz` / `.zip`) and their `.sha256` manifests.
- **Changelog:** Human-readable release notes live in [`CHANGELOG.md`](../CHANGELOG.md).

## Developer setup

Install `ssmver` and activate its hooks once per clone. Keep the local `master` branch up to date before starting a new branch.

```sh
cargo install --locked --git https://github.com/hjoncour/ssmver.git --tag v0.7.0
ssmver init
ssmver status
```

In branch mode, `ssmver` applies one bump relative to the branch base. The highest commit prefix in [`ssmver.toml`](../ssmver.toml) determines its size. A series of `perf(archive):` commits produces one patch bump. A subsequent `feature:` commit would change that to one minor bump from the same base.

| Commit prefix | Bump |
|---|---|
| `fix:`, `perf:`, `refactor:`, `build:`, `chore:`, `ci:`, `doc:`, `test:`, `revert:` | Patch (`0.1.0` → `0.1.1`) |
| `feature:` | Minor (`0.1.0` → `0.2.0`) |
| `release:` | Major (`0.1.0` → `1.0.0`) |

Run `ssmver status` to verify both Cargo targets and `ssmver update` after upgrading the binary. Keep the README version and changelog current. Run `python3 .github/scripts/check-version.py origin/master` with Python 3.11 or newer to reproduce the pull request check. It compares the proposed version with the target branch and verifies the README and both workspace packages.

## Compatibility target vs. package version

KrustDB's SemVer version tracks KrustDB itself. The q runtime variables `.z.K` / `.z.k` (and standard library `.Q.k` / `.Q.K`) remain pinned to the kdb+ 4.1 compatibility target (`4.1` / `2026.10.23`) so q programs checking the dialect version continue to work.

## Automated releases

When a version bump in `ssmver.toml` is merged to `master`, the `ssmver`-generated [release workflow](../.github/workflows/release.yaml) creates the `vMAJOR.MINOR.PATCH` Git tag and GitHub Release. Run [Native packages](../.github/workflows/packages.yml) separately for a tag created with the default GitHub Actions token. It builds and verifies checksummed archives for Linux (`x86_64`, `aarch64`), macOS (`aarch64`), and Windows (`x86_64`).
