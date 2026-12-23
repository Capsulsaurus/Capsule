#!/usr/bin/env bash
# Completes a release's assets before they are attested and published: checks that every archive
# carries the licence texts, writes the SBOM of each one that holds a binary, and the checksums of
# all of them (supply chain, rule N4).
#
#   SYFT=/path/to/syft scripts/release-assets.sh DIST
#
# DIST holds the archives release.yml built and the web client's manifest (scripts/web-bundle.sh),
# and nothing else. It gains `<archive>.spdx.json` and
# `SHA256SUMS`, which `sha256sum -c` reads. The binaries are built with cargo-auditable, so each
# names its own dependencies: the SBOM is read out of what is shipped, not out of a lockfile.
set -euo pipefail

[ $# -eq 1 ] && [ -d "$1" ] || { echo "usage: scripts/release-assets.sh DIST" >&2; exit 2; }
cd "$1"
die() { echo "release-assets: $*" >&2; exit 1; }

shopt -s nullglob
archives=(*.tar.gz *.zip)
manifests=(capsule-web-*.sha256)
others=(*)
[ ${#archives[@]} -gt 0 ] || die "no archive in $1"
[ $((${#archives[@]} + ${#manifests[@]})) -eq ${#others[@]} ] || die "$1 holds a file nobody expected: ${others[*]}"

for archive in "${archives[@]}"; do
    case "$archive" in
        *.zip) entries="$(unzip -Z1 "$archive")" base="${archive%.zip}" ;;
        *) entries="$(tar -tzf "$archive")" base="${archive%.tar.gz}" ;;
    esac
    for text in LICENSE NOTICE; do
        grep -qxF "$base/$text" <<<"$entries" || die "$archive has no $text"
    done
    grep -qE '/capsule(\.exe)?$' <<<"$entries" || continue
    "${SYFT:-syft}" scan "file:$archive" --quiet --source-name "$archive" -o "spdx-json=$base.spdx.json"
    # A binary built without cargo-auditable gives an SBOM that names the archive and nothing else.
    jq -e '[.packages[].name] | index("capsule-core")' "$base.spdx.json" >/dev/null ||
        die "the SBOM of $archive names none of its crates"
done

files=(*)
sha256sum -- "${files[@]}" >SHA256SUMS
