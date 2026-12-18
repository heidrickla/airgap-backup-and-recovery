#!/usr/bin/env bash
set -euo pipefail

recipe=$(dirname "$(realpath -- "${BASH_SOURCE[0]}")")
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
umask 022

if (( $# == 4 )) && [[ $1 == --staged ]]; then
    # Native build from the staging directory owned by this invocation of make.
    version=$3
    out=$(realpath -m -- "$4")
    root=$(realpath -- "$2")
elif (( $# == 2 )); then
    # Release builds reuse the exact binaries that passed the other package gate.
    deb=$(realpath -- "$1")
    out=$(realpath -m -- "$2")
    read -r digest filename < "$deb.sha256"
    if [[ ! "$digest" =~ ^[a-f0-9]{64}$ || "$filename" != "${deb##*/}" ]]; then
        echo "Invalid SHA-256 sidecar for ${deb##*/}" >&2
        exit 1
    fi
    install -m644 "$deb" "$work/airgap.deb"
    cd "$work"
    printf '%s  airgap.deb\n' "$digest" | sha256sum --strict --check -
    bsdtar -xOf airgap.deb control.tar.xz | bsdtar -xf - ./control
    grep -Fxq 'Package: airgap-backup-and-recovery' control
    grep -Fxq 'Architecture: amd64' control
    version=$(awk '$1 == "Version:" {print $2}' control)
    # The release runner may have no access to Git.
    export SOURCE_DATE_EPOCH=${SOURCE_DATE_EPOCH:-$(stat -c %Y control)}
    root=$work
    bsdtar -xOf airgap.deb data.tar.xz | bsdtar -xf - ./usr
    rm -- usr/share/doc/airgap-backup-and-recovery/README.Debian
else
    echo "Usage: bash packaging/arch/build.sh {--staged ROOT VERSION-REVISION | PATH.deb} OUTPUT_DIRECTORY" >&2
    exit 2
fi

cd "$work"
if [[ ! "$version" =~ ^([0-9]+\.[0-9]+\.[0-9]+)-([1-9][0-9]*)$ ]]; then
    echo "Expected an Airgap release version and positive revision, got $version" >&2
    exit 1
fi
pkgver=${BASH_REMATCH[1]}
pkgrel=${BASH_REMATCH[2]}
# makepkg preserves archive ownership. A local build must not install files owned by the builder.
bsdtar --uid 0 --gid 0 --uname root --gname root -cf airgap.tar -C "$root" ./usr
digest=$(sha256sum airgap.tar)
{
    printf 'pkgver=%s\npkgrel=%s\n' "$pkgver" "$pkgrel"
    printf "sha256sums=('%s')\n" "${digest%% *}"
    cat "$recipe/PKGBUILD"
} > PKGBUILD

export PKGDEST="$work" PKGEXT=.pkg.tar.zst
makepkg --clean --noconfirm --nosign
package="airgap-backup-and-recovery-$pkgver-$pkgrel-x86_64.pkg.tar.zst"
install -Dm644 "$package" "$out/$package"
(cd "$out" && sha256sum "$package" > "$package.sha256")
printf 'Built %s\n' "$out/$package"
