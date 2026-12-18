#!/usr/bin/env bash
set -euo pipefail

if (( $# != 2 )); then
    echo "Usage: bash packaging/arch/check.sh PATH.deb PATH.pkg.tar.zst" >&2
    exit 2
fi
recipe=$(dirname "$(realpath -- "${BASH_SOURCE[0]}")")
deb=$(realpath -- "$1")
archive=$(realpath -- "$2")
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
root="$work/root"
install -d "$root/var/lib/pacman" "$root/var/log" "$work/debian"

(cd "$(dirname "$archive")" && sha256sum --strict --check "${archive##*/}.sha256")
bsdtar -xOf "$deb" data.tar.xz | bsdtar -xf - -C "$work/debian"
# Files under /usr must belong to root even when a local user built the package.
bsdtar --numeric-owner -tvf "$archive" | awk '
    $3 != 0 || $4 != 0 { print "Unexpected owner:", $0 > "/dev/stderr"; bad=1 }
    END { exit bad }
'
bsdtar -tf "$archive" > "$work/files"
if grep -Eq '^([.]INSTALL$|etc/|var/|usr/local/|usr/share/libalpm/hooks/)' "$work/files"; then
    echo "Unexpected install script or host configuration in Arch package" >&2
    exit 1
fi

# Use pacman's real transaction engine with a new root and package database.
printf '[options]\nArchitecture = auto\nLocalFileSigLevel = Optional\n' > "$work/pacman.conf"
pac=(pacman --root "$root" --config "$work/pacman.conf" --noconfirm)
name=airgap-backup-and-recovery
"${pac[@]}" -U "$archive"
"${pac[@]}" -Qkk "$name"
for path in usr/bin usr/lib/systemd/system usr/share/airgap; do
    diff -r "$work/debian/$path" "$root/$path"
done
cmp "$work/debian/usr/share/doc/$name/copyright" "$root/usr/share/licenses/$name/LICENSE"
cmp "$recipe/../../docs/ARCH.md" "$root/usr/share/doc/$name/ARCH.md"
diff -r --exclude=README.Debian --exclude=copyright "$work/debian/usr/share/doc/$name" "$root/usr/share/doc/$name"
test ! -e "$root/usr/share/doc/$name/README.Debian"
test ! -e "$root/usr/share/doc/$name/copyright"
test ! -e "$root/etc"
"$root/usr/bin/airgap-engine" --help > "$work/engine-help"
"$root/usr/bin/airgap-console" --help > "$work/console-help"
grep -Fq 'airgap-console workstation-full-run' "$work/console-help"
version=$("${pac[@]}" -Q "$name" | cut -d' ' -f2)
for tool in engine console directory; do
    "$root/usr/bin/airgap-$tool" --version | grep -Fx "airgap-$tool ${version%-*}"
done
"$root/usr/bin/airgap-directory" --help | grep -qF 'airgap-directory verify-scope'
test -f "$root/usr/share/airgap/windows-recovery.ps1"
grep -Fq 'airgap-engine tree-backup' "$work/engine-help"
now=$(date +%s)
printf '{"observed_at":%s,"job":{"phase":"running","started":%s,"read_bytes":333}}\n' "$now" "$now" |
    "$root/usr/bin/airgap-console" backup-progress receive "$work/readback.json"
grep -Eq '"read_bytes":[[:space:]]*333' "$work/readback.json"

for path in etc/airgap/site.json etc/systemd/system/airgap-console.service.d/site.conf var/lib/airgap-console/state; do
    install -D /dev/null "$root/$path"
    printf 'local fixture\n' > "$root/$path"
done
"${pac[@]}" -U "$archive"
"${pac[@]}" -R "$name"
for path in etc/airgap/site.json etc/systemd/system/airgap-console.service.d/site.conf var/lib/airgap-console/state; do
    grep -Fxq 'local fixture' "$root/$path"
done
test ! -e "$root/usr/bin/airgap-engine"
test ! -e "$root/usr/bin/airgap-console"
test ! -e "$root/usr/bin/airgap-directory"
test ! -e "$root/usr/lib/systemd/system/airgap-console.service"
