#!/usr/bin/env bash
# Bundles the decoder's corresponding source for redistribution with a binary.
#
# GCC-licensed object code must ship with its complete corresponding source,
# including the scripts that control its compilation. The upstream tree is never
# committed to this repository; this script archives a checkout at the pinned
# commit together with scripts/build-bink2-win64.ps1 and the exact configuration
# that script applies, so anyone can rebuild the shipped libraries.
#
# Usage:
#   scripts/bundle-bink2-source.sh --source <checkout> --out dist/bink2-source.tar.gz
#   scripts/bundle-bink2-source.sh --source <tree> --allow-unverified --out ...
#
# A checkout whose HEAD is not the pinned commit is refused. A tree without git
# metadata cannot be verified and needs --allow-unverified, which is recorded in
# the archive's BUILD-CONFIGURATION.txt.
set -euo pipefail

pinned=347a3c467ecb806f2e15b60599fb19229ccec69f
source=''
out=''
allow_unverified=0

while [ $# -gt 0 ]; do
    case "$1" in
        --source) source="$2"; shift 2 ;;
        --out) out="$2"; shift 2 ;;
        --allow-unverified) allow_unverified=1; shift ;;
        *) echo "unknown argument: $1" >&2; exit 2 ;;
    esac
done

if [ -z "$source" ] || [ -z "$out" ]; then
    echo "usage: $0 --source <checkout-or-tree> --out <file.tar.gz> [--allow-unverified]" >&2
    exit 2
fi
if [ ! -d "$source" ]; then
    echo "source directory not found: $source" >&2
    exit 1
fi
source=$(cd "$source" && pwd)
root=$(cd "$(dirname "$0")/.." && pwd)
script="$root/scripts/build-bink2-win64.ps1"
if [ ! -f "$script" ]; then
    echo "build script not found: $script" >&2
    exit 1
fi

verified='no git metadata: commit not verified'
if [ -d "$source/.git" ]; then
    head=$(git -C "$source" rev-parse HEAD)
    if [ "$head" != "$pinned" ]; then
        echo "the source is at $head, not the pinned $pinned" >&2
        exit 1
    fi
    verified="git HEAD $head"
    dirty=$(git -C "$source" status --porcelain | wc -l)
    if [ "$dirty" -ne 0 ]; then
        echo "the source tree has $dirty uncommitted changes" >&2
        exit 1
    fi
elif [ "$allow_unverified" -ne 1 ]; then
    echo "the source has no git metadata, so the pinned commit cannot be verified;" >&2
    echo "pass --allow-unverified only for a tree already built from the pin" >&2
    exit 1
fi

staging=$(mktemp -d)
trap 'rm -rf "$staging"' EXIT
name="librempeg-$pinned"
mkdir -p "$staging/$name"
# Copy the tree without its build products or VCS metadata.
( cd "$source" && tar --exclude='./.git' --exclude='./ffbuild/config.*' \
    --exclude='*.dll' --exclude='*.lib' --exclude='*.a' --exclude='*.o' \
    -cf - . ) | ( cd "$staging/$name" && tar -xf - )

cp "$script" "$staging/$name/BUILD-SCRIPT-build-bink2-win64.ps1"
{
    echo "source commit: $pinned"
    echo "source verification: $verified"
    echo "build script: scripts/build-bink2-win64.ps1"
    echo "  sha256: $(sha256sum "$script" | cut -d' ' -f1)"
    echo
    echo "configure arguments:"
    sed -n '/^\$configure = @(/,/^-join/p' "$script"
    echo
    echo "config.mak corrections applied before make:"
    grep -E "^sed -i 's/\^" "$script"
    echo
    echo "The staged tree contains no build products. Configure and build it with"
    echo "scripts/build-bink2-win64.ps1 -Source <this directory> -BashPath <bash>."
} >"$staging/$name/BUILD-CONFIGURATION.txt"

mkdir -p "$(dirname "$out")"
tmp_out="$out.tmp"
tar --sort=name --mtime=@0 --owner=0 --group=0 --numeric-owner \
    -czf "$tmp_out" -C "$staging" "$name"
mv "$tmp_out" "$out"
echo "wrote $out"
sha256sum "$out" | cut -d' ' -f1
