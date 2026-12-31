#!/bin/sh
# Install an Ubuntu single-writer service on an existing ext4 filesystem.
set -eu
umask 022
[ "$#" -eq 3 ] || { echo "usage: $0 PACKAGE_URL SHA256 EXT4_UUID" >&2; exit 2; }
url=$1 digest=$2 uuid=$3
case "$url" in https://*) ;; *) echo "HTTPS package URL required" >&2; exit 2 ;; esac
printf '%s\n' "$digest" | grep -Exq '[0-9a-f]{64}' && [ "${#digest}" -eq 64 ] || exit 2
printf '%s\n' "$uuid" | grep -Exq '[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}' && [ "${#uuid}" -eq 36 ] || exit 2
[ "$(id -u)" -eq 0 ] || { echo "run as root" >&2; exit 1; }

state=/var/lib/krustdb
if mountpoint -q "$state"; then
    [ "$(findmnt -rn -M "$state" -o UUID)" = "$uuid" ] || { echo "different filesystem already mounted" >&2; exit 1; }
elif [ -L "$state" ] || { [ -d "$state" ] && [ -n "$(ls -A "$state")" ]; }; then
    echo "refusing to cover existing database state" >&2
    exit 1
fi

stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
curl --fail --location --silent --show-error --retry 5 --connect-timeout 15 --max-time 300 \
    --proto '=https' --proto-redir '=https' --output "$stage/package" -- "$url"
printf '%s  %s\n' "$digest" "$stage/package" | sha256sum --check --status
tar -xzOf "$stage/package" krustdb/bin/krustdb >"$stage/krustdb"
tar -xzOf "$stage/package" krustdb/krustdb.service >"$stage/krustdb.service"
chmod 0755 "$stage/krustdb"
[ "$(cd "$stage" && ./krustdb -e '6*7')" = 42 ]

# Place each replacement on its destination filesystem before renaming.
publish() {
    input=$1 output=$2 mode=$3
    if [ -f "$output" ] && cmp -s "$input" "$output"; then return; fi
    tmp=$(mktemp "$output.XXXXXX")
    if ! install -m "$mode" "$input" "$tmp" || ! mv -fT "$tmp" "$output"; then
        rm -f "$tmp"
        return 1
    fi
    changed=yes
}
changed=no
install -d -m 0755 /usr/local/bin /etc/sysusers.d /etc/systemd/system/krustdb.service.d /etc/udev/rules.d
printf 'u krustdb - "KrustDB service" /var/lib/krustdb\n' >"$stage/sysusers"
publish "$stage/sysusers" /etc/sysusers.d/krustdb.conf 0644
systemd-sysusers /etc/sysusers.d/krustdb.conf
mkdir -p "$state"
cat >"$stage/mount" <<UNIT
[Unit]
Description=KrustDB data volume
JobTimeoutSec=150s

[Mount]
What=/dev/disk/by-uuid/$uuid
Where=$state
Type=ext4
Options=nosuid,nodev
TimeoutSec=120
UNIT
cat >"$stage/override" <<UNIT
[Unit]
BindsTo=var-lib-krustdb.mount
After=var-lib-krustdb.mount
ConditionPathIsMountPoint=$state

[Service]
DynamicUser=no
StateDirectory=
ReadWritePaths=$state
ExecStartPre=+/usr/bin/findmnt -rn -M $state -S UUID=$uuid
ExecStartPre=+/usr/bin/chown krustdb:krustdb $state
UNIT
printf 'ACTION=="add|change", SUBSYSTEM=="block", ENV{ID_FS_UUID}=="%s", TAG+="systemd", ENV{SYSTEMD_WANTS}+="krustdb.service"\n' "$uuid" >"$stage/udev"
publish "$stage/krustdb" /usr/local/bin/krustdb 0755
publish "$stage/krustdb.service" /etc/systemd/system/krustdb.service 0644
publish "$stage/mount" /etc/systemd/system/var-lib-krustdb.mount 0644
publish "$stage/override" /etc/systemd/system/krustdb.service.d/volume.conf 0644
publish "$stage/udev" /etc/udev/rules.d/90-krustdb-volume.rules 0644
udevadm control --reload
systemctl daemon-reload
systemctl enable krustdb.service
if [ "$changed" = yes ] && systemctl is-active --quiet krustdb.service; then
    systemctl restart krustdb.service
else
    systemctl start krustdb.service
fi
