#!/usr/bin/env bash
# Whether the author of a pull request has agreed to the contributor licence agreement (licensing
# design page, rule O4). `.github/workflows/cla.yml` runs it from the base branch, never from the
# pull request.
#
#   GH_TOKEN=... scripts/cla-check.sh OWNER/REPO PULL_NUMBER
#
# A signature is one line in .github/cla/signatures.md and the commit that added it, and both must
# say the same thing: the commit is the signer's own, GitHub shows it as verified, its subject is
# the agreement, and the two carry one date. "Verified" vouches for the committer only, and anyone
# can write any author, so the committer must be the signer too, or `web-flow`, which is GitHub
# committing for whoever is signed in to its editor. Exit 0: the author is exempt, or the base branch holds
# their signature, or the pull request is that signature and nothing else. Exit 1: none of these.
# Exit 2: the question could not be answered, which is never a pass.
set -euo pipefail

readonly FILE=.github/cla/signatures.md
readonly EXEMPT=(justin13888 'dependabot[bot]' 'github-actions[bot]')
readonly HOW="https://github.com/Capsulsaurus/Capsule/blob/master/$FILE"

[ $# -eq 2 ] || { echo "usage: scripts/cla-check.sh OWNER/REPO PULL_NUMBER" >&2; exit 2; }
repo=$1
number=$2
[[ "$number" =~ ^[0-9]+$ ]] || { echo "cla-check: '$number' is not a pull request number" >&2; exit 2; }

api() {
    gh api "$@" || { echo "cla-check: GitHub did not answer: $*" >&2; exit 2; }
}

pull=$(api "repos/$repo/pulls/$number")
author=$(jq -er '.user.login' <<<"$pull") || exit 2
base=$(jq -er '.base.repo.default_branch' <<<"$pull") || exit 2

for login in "${EXEMPT[@]}"; do
    if [ "$author" = "$login" ]; then
        echo "cla-check: $author needs no signature."
        exit 0
    fi
done

# jq: whether a patch adds $line and nothing else. A last line without a newline comes back as
# removed and added again, which is no change to it.
# shellcheck disable=SC2016
readonly ADDS_ONLY='def adds_only($line):
    [(. // "" | split("\n"))[] | ascii_downcase] as $patch
    | [$patch[] | select(startswith("+")) | .[1:]] as $added
    | [$patch[] | select(startswith("-")) | .[1:]] as $removed
    | ($added - $removed) == [$line] and ($removed - $added) == []
        and ($added | length) == ($removed | length) + 1;'

# The date of the signature that commit $1 makes for the author, or nothing when it makes none.
signature_in() {
    local commit
    commit=$(api "repos/$repo/commits/$1") || exit 2
    jq -r --arg login "$author" --arg file "$FILE" "$ADDS_ONLY"'
        ($login | ascii_downcase) as $signer
        | (.commit.message | split("\n")[0]
            | capture("^docs\\(cla\\): I agree to the Capsule CLA, (?<date>[0-9]{4}-[0-9]{2}-[0-9]{2})$")
            | .date) as $date
        | select((.author.login // "" | ascii_downcase) == $signer)
        | select(.committer.login // "" | ascii_downcase | . == $signer or . == "web-flow")
        | select(.commit.verification.verified == true)
        | select((.parents | length) == 1)
        | select([.files[].filename] == [$file])
        | select(.files[0].patch | adds_only("- \($signer) agrees to cla.md, \($date)"))
        | $date' <<<"$commit"
}

# The signature on the base branch. The line must still be there: removing it withdraws the record.
signed=""
shas=$(api --paginate "repos/$repo/commits?sha=$base&path=$FILE&author=$author&per_page=100" --jq '.[].sha')
if [ -n "$shas" ]; then
    text=$(api "repos/$repo/contents/$FILE?ref=$base" -H 'Accept: application/vnd.github.raw+json')
    while IFS= read -r sha; do
        date=$(signature_in "$sha")
        if [ -n "$date" ] && grep -qixF -- "- $author agrees to CLA.md, $date" <<<"$text"; then
            signed="$date in $sha"
            break
        fi
    done <<<"$shas"
fi
if [ -n "$signed" ]; then
    echo "cla-check: $author signed on $signed."
    exit 0
fi

# Not signed yet: the one pull request that may pass is the signature itself.
files=$(api "repos/$repo/pulls/$number/files?per_page=2")
if jq -e --arg file "$FILE" '[.[].filename] == [$file]' <<<"$files" >/dev/null; then
    shas=$(api --paginate "repos/$repo/pulls/$number/commits?per_page=100" --jq '.[].sha')
    while IFS= read -r sha; do
        date=$(signature_in "$sha")
        # The whole change, not only that commit: another one may have touched someone else's line.
        if [ -n "$date" ] && jq -e --arg line "- $author agrees to CLA.md, $date" \
            "$ADDS_ONLY"'.[0].patch | adds_only($line | ascii_downcase)' <<<"$files" >/dev/null; then
            echo "cla-check: this pull request is $author's signature, dated $date."
            exit 0
        fi
    done <<<"$shas"
    cat >&2 <<EOF
cla-check: this pull request changes only the signature file, but it is not a signature.
One commit by $author, made in GitHub's editor or signed with their own key and shown as Verified,
must add exactly this line at the end:
    - $author agrees to CLA.md, $(date -u +%F)
and have exactly this message, with the same date:
    docs(cla): I agree to the Capsule CLA, $(date -u +%F)
EOF
    exit 1
fi

cat >&2 <<EOF
cla-check: $author has not signed the contributor licence agreement.
Signing is one small pull request of its own, made in the browser: $HOW
Once it is merged, re-run this check.
EOF
exit 1
