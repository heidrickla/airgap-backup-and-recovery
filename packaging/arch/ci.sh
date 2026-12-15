#!/usr/bin/env bash
set -euo pipefail

if (( $# != 2 )); then
    echo "Usage: bash packaging/arch/ci.sh PATH.deb OUTPUT_DIRECTORY" >&2
    exit 2
fi
repo=$(realpath -- "$(dirname "${BASH_SOURCE[0]}")/../..")
deb=$(realpath -- "$1")
out=$(realpath -m -- "$2")
epoch=${SOURCE_DATE_EPOCH:-$(git -C "$repo" log -1 --format=%ct)}
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT

install -d "$work/packaging/arch" "$work/docs" "$work/out"
install -m644 "$repo"/packaging/arch/{build.sh,PKGBUILD} "$work/packaging/arch/"
install -m644 "$repo/docs/ARCH.md" "$work/docs/"
install -m644 "$deb" "$deb.sha256" "$work/"
chown -R nobody: "$work"
runuser -u nobody -- env HOME="$work" TMPDIR="$work" SOURCE_DATE_EPOCH="$epoch" \
    bash "$work/packaging/arch/build.sh" "$work/${deb##*/}" "$work/out"
archive=("$work/out/"*.pkg.tar.zst)
bash "$repo/packaging/arch/check.sh" "$deb" "${archive[@]}"
install -d "$out"
install -m644 "${archive[0]}" "${archive[0]}.sha256" "$out/"
