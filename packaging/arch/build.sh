#!/usr/bin/env bash
set -euo pipefail

if (( $# != 2 )); then
    echo "Usage: bash packaging/arch/build.sh PATH.deb OUTPUT_DIRECTORY" >&2
    exit 2
fi
recipe=$(dirname "$(realpath -- "${BASH_SOURCE[0]}")")
deb=$(realpath -- "$1")
out=$(realpath -m -- "$2")
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
umask 022

# Verify the exact artifact before makepkg reads or extracts it.
read -r digest filename < "$deb.sha256"
if [[ ! "$digest" =~ ^[a-f0-9]{64}$ || "$filename" != "${deb##*/}" ]]; then
    echo "Invalid SHA-256 sidecar for ${deb##*/}" >&2
    exit 1
fi
install -m644 "$deb" "$work/airgap.deb"
printf '%s  airgap.deb\n' "$digest" > "$work/airgap.deb.sha256"
cd "$work"
sha256sum --strict --check airgap.deb.sha256

bsdtar -xOf airgap.deb control.tar.xz | bsdtar -xf - ./control
grep -Fxq 'Package: airgap-backup-and-recovery' control
grep -Fxq 'Architecture: amd64' control
version=$(awk '$1 == "Version:" {print $2}' control)
if [[ ! "$version" =~ ^([0-9]+\.[0-9]+\.[0-9]+)-([1-9][0-9]*)$ ]]; then
    echo "Expected an Airgap release version and positive revision, got $version" >&2
    exit 1
fi
pkgver=${BASH_REMATCH[1]}
pkgrel=${BASH_REMATCH[2]}
install -m644 "$recipe/../../docs/ARCH.md" ARCH.md
doc_digest=$(sha256sum ARCH.md)
{
    printf 'pkgver=%s\npkgrel=%s\n' "$pkgver" "$pkgrel"
    printf "sha256sums=('%s' '%s')\n" "$digest" "${doc_digest%% *}"
    cat "$recipe/PKGBUILD"
} > PKGBUILD

# dpkg-deb stamps control with the build time. Use the verified input even in a
# source archive or a container where the runner owns the Git checkout.
SOURCE_DATE_EPOCH=${SOURCE_DATE_EPOCH:-$(stat -c %Y control)}
export SOURCE_DATE_EPOCH
export PKGDEST="$work"
makepkg --clean --noconfirm --nosign
package="airgap-backup-and-recovery-$pkgver-$pkgrel-x86_64.pkg.tar.zst"
install -Dm644 "$package" "$out/$package"
(cd "$out" && sha256sum "$package" > "$package.sha256")
printf 'Built %s\n' "$out/$package"
