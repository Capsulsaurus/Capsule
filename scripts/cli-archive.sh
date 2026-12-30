#!/usr/bin/env bash
# Packs a built `capsule` into the archive that a pre-release of the command line publishes
# (.github/workflows/pre-release.yml), after it has run.
#
#   scripts/cli-archive.sh BINARY TAG TARGET DIST
#
# TAG is the tag of the pre-release, such as v0.1.0-alpha.1. It has to be a pre-release of the version
# in Cargo.toml, which is the one the binary states. Writes DIST/capsule-<TAG>-<TARGET>.tar.gz, and runs
# the binary as it lies in the archive: `--version`, and `demo`, which seals, restores and checks a photo.
set -euo pipefail

[ $# -eq 4 ] || { echo "usage: scripts/cli-archive.sh BINARY TAG TARGET DIST" >&2; exit 2; }
binary=$1 tag=$2 target=$3 dist=$4
die() { echo "cli-archive: $*" >&2; exit 1; }
root="$(cd "$(dirname "$0")/.." && pwd)"

version="$(sed -nE 's/^version = "(.*)"$/\1/p' "$root/Cargo.toml" | head -n 1)"
[[ "$tag" =~ ^v([0-9]+\.[0-9]+\.[0-9]+)-[0-9A-Za-z.-]+$ ]] || die "$tag is no tag of a pre-release"
[ "${BASH_REMATCH[1]}" = "$version" ] || die "$tag is no pre-release of $version, the version in Cargo.toml"

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
name="capsule-$tag-$target"
mkdir -p "$work/pack/$name" "$work/try" "$dist"
cp "$binary" "$work/pack/$name/capsule"
for text in README.md LICENSE NOTICE CHANGELOG.md; do
    cp "$root/$text" "$work/pack/$name/"
done
tar -czf "$work/$name.tar.gz" -C "$work/pack" "$name"

tar -xzf "$work/$name.tar.gz" -C "$work/try"
stated="$("$work/try/$name/capsule" --version)"
[[ "$stated" == *" $version+"* && "$stated" != *.dirty* ]] ||
    die "the binary states '$stated', not $version and a commit without changes"
(cd "$work/try" && HOME="$work/try" "./$name/capsule" demo >"$work/demo.log" 2>&1) ||
    { cat "$work/demo.log" >&2; die "'capsule demo' failed"; }
mv "$work/$name.tar.gz" "$dist/"
echo "$dist/$name.tar.gz: $stated"
