#!/usr/bin/env bash
# The web client as a release publishes it, and the check that a server serves that one and not
# another (share links design page, rule L2).
#
#   scripts/web-bundle.sh build VERSION OUTDIR
#       Builds the bundle and writes OUTDIR/capsule-web-vVERSION.tar.gz and its manifest,
#       OUTDIR/capsule-web-vVERSION.sha256. The same commit and tools give the same bytes in any
#       directory, on any machine of the same platform. The manifest names the tools.
#
#   scripts/web-bundle.sh check MANIFEST URL [PAGE]...
#       Fetches every file of the manifest from the server at URL, and `/` and each PAGE, which a
#       single-page client answers with index.html. Exit 0: all are the published bytes. Exit 1:
#       something differs or is missing. Exit 2: the server could not be asked.
#
# What a check proves is what this server gave this visitor now. A server can answer someone else,
# or the next request, with other code.
set -euo pipefail

usage() { sed -n '5,15s/^# \{0,1\}//p' "$0" >&2; exit 2; }

build() {
    [ $# -eq 2 ] || usage
    local version=$1 out repo commit flags name
    mkdir -p "$2"
    out="$(cd "$2" && pwd)"
    repo="$(cd "$(dirname "$0")/.." && pwd)"
    cd "$repo"
    name="capsule-web-v$version"
    commit="$(git rev-parse HEAD)"
    if [ -n "$(git status --porcelain)" ]; then
        echo "web-bundle: the tree has changes no commit holds; nobody could build this again." >&2
        exit 1
    fi

    # The compiler writes source paths into panic messages, so each root becomes a fixed name. The
    # variable replaces .cargo/config.toml's flags, which is why the getrandom one is repeated.
    flags="--cfg"$'\x1f''getrandom_backend="wasm_js"'
    flags+=$'\x1f'"--remap-path-prefix=$repo=/capsule"
    flags+=$'\x1f'"--remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=/cargo"
    flags+=$'\x1f'"--remap-path-prefix=$(rustc --print sysroot)/lib/rustlib/src/rust=/rustc/$(rustc -vV | sed -n 's/^commit-hash: //p')"

    rm -rf capsule-web/dist capsule-web/src/generated/wasm
    (cd capsule-web && bun install --frozen-lockfile)
    # Empty addresses: the bundle talks to the server it came from.
    CARGO_ENCODED_RUSTFLAGS="$flags" CAPSULE_BUILD_COMMIT="$commit" NODE_ENV=production \
        PUBLIC_API_URL='' PUBLIC_SHARE_URL='' \
        PUBLIC_SOURCE_URL="https://github.com/Capsulsaurus/Capsule/tree/v$version" \
        mise run build-web
    rm -f capsule-web/dist/.gitkeep

    (
        echo "# $name, built from commit $commit on $(uname -sm) with"
        echo "# $(rustc --version), $(wasm-bindgen --version) and bun $(bun --version)"
        # C order, so the lines do not depend on the locale.
        cd capsule-web/dist
        find . -type f | sed 's,^\./,,' | LC_ALL=C sort | while IFS= read -r file; do
            sha256sum -- "$file"
        done
    ) >"$out/$name.sha256"

    # The licence texts travel with the archive. A server need not serve them, so the manifest does
    # not list them.
    cp -R capsule-web/dist "$work/$name"
    cp LICENSE NOTICE "$work/$name/"
    # One order, owner and time, so the archive is as reproducible as its files.
    tar -C "$work" --sort=name --owner=0 --group=0 --numeric-owner --mode=u=rwX,go=rX \
        --mtime="@$(git show -s --format=%ct HEAD)" -cf - "$name" | gzip -n >"$out/$name.tar.gz"
}

check() {
    [ $# -ge 2 ] || usage
    local manifest=$1 url=${2%/} index hash file got status bad=0 count=0
    shift 2
    index="$(sed -nE 's/^([0-9a-f]{64})  index\.html$/\1/p' "$manifest")"
    [ -n "$index" ] || { echo "web-bundle: $manifest is not a manifest of the web client" >&2; exit 2; }

    # compare HASH PATH: whether the server answers PATH with the bytes of HASH.
    compare() {
        # No redirect is followed: a page served from elsewhere is not this server's.
        status="$(curl -sS --max-time 60 -o "$work/body" -w '%{http_code}' -- "$url$2")" || {
            echo "web-bundle: $url did not answer" >&2
            exit 2
        }
        count=$((count + 1))
        got="$(sha256sum <"$work/body")"
        if [ "$status" != 200 ]; then
            echo "missing: $2 (HTTP $status)" >&2
            bad=1
        elif [ "${got%% *}" != "$1" ]; then
            echo "differs: $2" >&2
            bad=1
        fi
    }

    while read -r hash file; do
        compare "$hash" "/$file"
    done < <(grep -E '^[0-9a-f]{64}  ' "$manifest")
    for file in / "$@"; do
        compare "$index" "$file"
    done
    if [ "$bad" -ne 0 ]; then
        echo "web-bundle: $url does not serve the published web client." >&2
        exit 1
    fi
    echo "web-bundle: $url served the published web client ($count addresses)."
}

[ $# -ge 1 ] || usage
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
command=$1
shift
case "$command" in
    build) build "$@" ;;
    check) check "$@" ;;
    *) usage ;;
esac
