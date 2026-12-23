#!/usr/bin/env bash
# Fails when a script, task, workflow or container build calls cargo on the dependency graph
# without `--locked` (supply chain, rule N2). Part of `mise run lint-check-shell`.
#
#   scripts/locked-cargo-check.sh [FILE]...
#
# Without files it reads every tracked file that can hold such a call. Without `--locked`, cargo
# resolves a stale Cargo.lock anew and builds versions nobody reviewed.
set -euo pipefail

if [ $# -eq 0 ]; then
    cd "$(dirname "$0")/.."
    # Not `mapfile`: macOS ships bash 3.2. A file deleted and not yet staged is still listed.
    while IFS= read -r file; do
        [ ! -e "$file" ] || set -- "$@" "$file"
    done < <(git ls-files --cached --others --exclude-standard -- \
        mise.toml hk.pkl 'mise-tasks/*' '*.sh' '.github/workflows/*' '.github/actions/**' \
        '*Containerfile' '*.gradle.kts')
    [ $# -gt 0 ] || { echo "locked-cargo-check: found no files to read." >&2; exit 1; }
fi

# A call ends at the end of its line, continuations joined, or at `;`, `|` or `&`. Comments,
# task descriptions and echoed text are not calls. Exempt: `cargo fmt`, which resolves nothing,
# and `cargo fuzz`, which has no such flag and follows a `cargo fetch --locked` instead.
awk '
    function check(text, line,    parts, n, i, call) {
        sub(/^[[:space:]]*(#|\/\/).*/, "", text)
        sub(/[[:space:]]#[[:space:]].*/, "", text)
        if (text ~ /^[[:space:]]*(description|echo|if-no-files-found|- name:|name:)/) return
        gsub(/"[[:space:]]*,[[:space:]]*"/, " ", text)
        n = split(text, parts, /[;|&]/)
        for (i = 1; i <= n; i++) {
            call = parts[i]
            if (call ~ /^[[:space:]]*(then[[:space:]]+|\{[[:space:]]*)?echo[[:space:]]/) continue
            if (call !~ /(^|[^[:alnum:]_.\/-])(cargo|cross)([[:space:]]+\+[^[:space:]]+)?[[:space:]]+([^#]*[[:space:]])?(build|check|clippy|doc|run|rustc|test|bench|nextest|llvm-cov|mutants|deny|metadata|fetch|tree|install|ndk)([[:space:]"]|$)/) continue
            if (call ~ /cargo([[:space:]]+\+[^[:space:]]+)?[[:space:]]+(fmt|fuzz)[[:space:]]/) continue
            if (call ~ /--locked/) continue
            printf "%s:%d: cargo call without --locked: %s\n", FILENAME, line, call > "/dev/stderr"
            bad = 1
        }
    }
    FNR == 1 { held = "" }
    {
        if (held == "") start = FNR
        # Kotlin joins the parts of a list with a trailing `+`.
        if ($0 ~ /[^ ] \+$/) { held = held $0 " "; next }
        if ($0 ~ /\\$/ && $0 !~ /^[[:space:]]*#/) { held = held substr($0, 1, length($0) - 1) " "; next }
        check(held $0, start)
        held = ""
    }
    END { exit bad }
' "$@"
