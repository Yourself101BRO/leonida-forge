#!/usr/bin/env bash
# Bundles the decoder's corresponding source into one archive.
#
# Release packages do not ship this archive: they reference the unmodified
# upstream revision at the pinned commit instead. This is an offline contingency
# tool, for the case where that upstream location has to be replaced. It archives
# a checkout at the pinned commit together with scripts/build-bink2-win64.ps1 and
# the exact configuration that script applies, so anyone can rebuild the shipped
# libraries from the archive alone. The upstream tree is never committed to this
# repository.
#
# Usage:
#   scripts/bundle-bink2-source.sh --source <checkout> --out <file.tar.gz>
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
        # A checkout with core.autocrlf=true on a Unix git, or the reverse,
        # reports every text file as changed. Accept either rule as clean.
        dirty=$(git -C "$source" -c core.autocrlf=true status --porcelain | wc -l)
    fi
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
if [ -d "$source/.git" ]; then
    # Archive the committed blobs. A working tree's line endings and any
    # untracked build products would change the bundle, and the pinned commit
    # already names exactly what ships. The archive is forced to LF so a
    # Windows checkout and a Linux checkout produce the same bytes.
    git -C "$source" -c core.autocrlf=false -c core.eol=lf archive --format=tar HEAD \
        | ( cd "$staging/$name" && tar -xf - )
else
    # Copy the tree without its build products or VCS metadata.
    ( cd "$source" && tar --exclude='./.git' --exclude='./ffbuild/config.*' \
        --exclude='*.dll' --exclude='*.lib' --exclude='*.a' --exclude='*.o' \
        -cf - . ) | ( cd "$staging/$name" && tar -xf - )
fi

# The build script is stored with one line ending, so a Windows checkout and a
# Linux checkout of the same commit produce the same archive.
build_script="$staging/$name/BUILD-SCRIPT-build-bink2-win64.ps1"
sed 's/\r$//' "$script" >"$build_script"
build_digest=$(sha256sum "$build_script" | cut -d' ' -f1)
{
    echo "source commit: $pinned"
    echo "source verification: $verified"
    echo "build script: scripts/build-bink2-win64.ps1"
    echo "  sha256: $build_digest"
    echo
    echo "configure arguments:"
    sed -n '/^\$configure = @(/,/^-join/p' "$build_script"
    echo
    echo "config.mak corrections applied before make:"
    grep -E "^sed -i 's/\^" "$build_script"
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
