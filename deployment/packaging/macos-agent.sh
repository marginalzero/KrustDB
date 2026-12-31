#!/bin/sh
# Generate a per-user launchd agent for the supplied installation and data paths.
set -eu
binary=${1:-/usr/local/bin/krustdb}
state=${2:-"$HOME/Library/Application Support/KrustDB"}
plist=${3:-"$HOME/Library/LaunchAgents/com.marginalzero.krustdb.plist"}
for path in "$binary" "$state" "$plist"; do
  case "$path" in /*) ;; *) echo "Expected an absolute path: $path" >&2; exit 2 ;; esac
done
test -x "$binary" || { echo "Missing executable: $binary" >&2; exit 1; }
umask 077
mkdir -p "$state" "$(dirname "$plist")"
draft=$(mktemp "$plist.XXXXXX")
trap 'rm -f "$draft"' EXIT
plutil -create xml1 "$draft"
plutil -insert Label -string com.marginalzero.krustdb "$draft"
plutil -insert ProgramArguments -json '[]' "$draft"
i=0
for arg in "$binary" '-L' 'store.log' '-p' '5010'; do
  plutil -insert "ProgramArguments.$i" -string "$arg" "$draft"
  i=$((i + 1))
done
plutil -insert WorkingDirectory -string "$state" "$draft"
plutil -insert StandardOutPath -string "$state/service.log" "$draft"
plutil -insert StandardErrorPath -string "$state/service.err" "$draft"
plutil -insert RunAtLoad -bool true "$draft"
plutil -insert KeepAlive -json '{"SuccessfulExit":false}' "$draft"
plutil -lint "$draft"
mv "$draft" "$plist"
