#!/bin/sh
# Run as root under systemd on a Linux host with cgroup v2 and ext4.
# All filesystem-pressure tests run in an ext4 image created for this invocation.
set -eu
export LC_ALL=C

if [ "${1:-}" != --inside ]; then
    [ "$#" = 1 ] || { echo "usage: $0 /path/to/krustdb" >&2; exit 2; }
    binary=$(realpath "$1")
    [ -x "$binary" ] || { echo "missing executable: $binary" >&2; exit 2; }
    exec systemd-run --quiet --collect --wait --pipe --service-type=exec \
        --property=MemoryMax=512M --property=MemorySwapMax=0 --property=CPUQuota=100% \
        -- /usr/bin/unshare --mount --propagation private /bin/sh "$(realpath "$0")" --inside "$binary"
fi

db=$2
cg="/sys/fs/cgroup$(sed -n 's/^0:://p' /proc/self/cgroup)"
test "$(cat "$cg/memory.max")" = 536870912
test "$(cat "$cg/memory.swap.max")" = 0
read -r quota period < "$cg/cpu.max"
test "$quota" = "$period"
work=$(mktemp -d)
volume=$work/volume
mkdir "$volume"
cleanup() {
    if mountpoint -q "$volume"; then umount "$volume" || return 1; fi
    rm -rf "$work"
}
trap cleanup EXIT
truncate -s 48M "$work/volume.img"
mkfs.ext4 -q -F -m 0 "$work/volume.img"
mount -o loop,nosuid,nodev "$work/volume.img" "$volume"
log=$volume/events
test "$("$db" -L "$log" -e 'counter:140')" = 140
"$db" -L "$log" -e 'r:(til 20003;`a`b;0#0j);t:([]id:1 2 3;cells:r);count t' | grep -qx 3
"$db" -L "$log" -e '\l' >/dev/null
# Retain a little space so the failed write can reach a partial final record.
available=$(df -B1 --output=avail "$volume" | tail -1)
fallocate -l "$((available - 65536))" "$volume/filler"
if "$db" -L "$log" -e 'payload:til 131072;counter:999' > "$work/failed" 2>&1; then
    echo "full filesystem acknowledged an oversized commit" >&2
    exit 1
fi
grep -Eiq 'no space left|os error 28' "$work/failed" || { cat "$work/failed" >&2; exit 1; }
rm "$volume/filler"
test "$("$db" -L "$log" -e 'counter')" = 140
test "$("$db" -L "$log" -e '`payload in key `.')" = 0b
test "$("$db" -L "$log" -e 'counter+:2;counter')" = 142
"$db" --backup-log "$log" "$work/backup" >/dev/null
umount "$volume"
test "$("$db" -L "$work/backup/events" -e '(counter=142)&(r~t`cells)&r~(til 20003;`a`b;0#0j)')" = 1b
printf 'PASS %s, 512 MiB memory, no swap, one CPU quota, ext4 ENOSPC, restart and independent restore, peak cgroup memory %s bytes\n' \
    "$(uname -m)" "$(cat "$cg/memory.peak")"
