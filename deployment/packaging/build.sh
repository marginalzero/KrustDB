#!/bin/sh
set -eu
scripts=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
root=$(CDPATH='' cd -- "$scripts/../.." && pwd)
cd "$root"
triple=$(rustc -vV | sed -n 's/^host: //p')
version=$(sed -n '/^\[workspace\.package\]/,/^\[/s/^version *= *"\([^"]*\)"/\1/p' "$root/Cargo.toml" | head -n 1)
[ -n "$version" ] || { echo "could not read workspace version from Cargo.toml" >&2; exit 1; }
dest=${1:-"$root/dist"}
mkdir -p "$dest"
dest=$(cd "$dest" && pwd)
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
cargo build --locked --release --target "$triple" --target-dir "$stage/target" -p krustdb-engine --bin krustdb
mkdir -p "$stage/krustdb/bin"
cp "$stage/target/$triple/release/krustdb" "$stage/krustdb/bin/"
cp LICENSE documentation/DEPLOYMENT.md "$stage/krustdb/"
case "$triple" in
  *-linux-*) cp "$scripts/krustdb.service" "$stage/krustdb/" ;;
  *-apple-*) cp "$scripts/macos-agent.sh" "$stage/krustdb/" ;;
esac
archive="krustdb-v$version-$triple.tar.gz"
(cd "$stage" && tar -czf "$dest/$archive" krustdb)
(cd "$dest" && shasum -a 256 "$archive" >"$archive.sha256")
