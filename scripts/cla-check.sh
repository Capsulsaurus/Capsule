#!/usr/bin/env bash
# Whether the author of a pull request has agreed to the contributor licence agreement (licensing
# design page, rule O4). `.github/workflows/cla.yml` runs it from the base branch, never from the
# pull request.
#
#   GH_TOKEN=... scripts/cla-check.sh OWNER/REPO PULL_NUMBER
#
# A signature is one line in .github/cla/signatures.md and the commit that added it, and both must
# say the same thing: the commit names the signer as its author, GitHub shows it as verified, its
# subject is the agreement, and the two carry one date. None of that shows who made it: an author is
# free text, and "Verified" vouches only for whoever holds the key. So one of these must hold too:
#
# - the signer's own key signed the commit;
# - GitHub's key did, as `web-flow`, and the signer opened a pull request here with that commit alone.
#   The commit is no evidence by itself: `web-flow` commits from the web editor, but also squashes a
#   pull request under its opener's name, whoever merged it and wrote the message, in any repository.
#
# Exit 0: the author is exempt, or the base branch holds their signature, or the pull request is that
# signature and nothing else. Exit 1: none of these. Exit 2: the question could not be answered,
# which is never a pass.
set -euo pipefail

readonly FILE=.github/cla/signatures.md
readonly EXEMPT=(justin13888 'dependabot[bot]' 'github-actions[bot]' 'capsule-release[bot]')
readonly HOW="https://github.com/Capsulsaurus/Capsule/blob/master/$FILE"

[ $# -eq 2 ] || { echo "usage: scripts/cla-check.sh OWNER/REPO PULL_NUMBER" >&2; exit 2; }
repo=$1
number=$2
[[ "$number" =~ ^[0-9]+$ ]] || { echo "cla-check: '$number' is not a pull request number" >&2; exit 2; }

api() {
    gh api "$@" || { echo "cla-check: GitHub did not answer: $*" >&2; exit 2; }
}

pull=$(api "repos/$repo/pulls/$number")
author=$(jq -er '.user.login | select(. != "")' <<<"$pull") || exit 2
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

# Whether the author's own key signed commit $1. The REST answer does not say whose key it was.
# shellcheck disable=SC2016
signed_with_own_key() {
    local signature
    signature=$(api graphql -f owner="${repo%%/*}" -f name="${repo#*/}" -f sha="$1" -f query='
        query($owner: String!, $name: String!, $sha: GitObjectID!) {
            repository(owner: $owner, name: $name) {
                object(oid: $sha) {
                    ... on Commit { signature { isValid wasSignedByGitHub signer { login } } }
                }
            }
        }') || exit 2
    jq -e --arg login "$author" '.data.repository.object.signature
        | .isValid == true and .wasSignedByGitHub == false
            and (.signer.login // "" | ascii_downcase) == ($login | ascii_downcase)' \
        <<<"$signature" >/dev/null
}

# Whether pull request $1, which the author opened, held commit $2 and nothing else when they did.
# A pull request opens with at least one commit and a push adds to them, so a single commit was
# there from the start unless the branch was rewritten or the base was changed.
opened_with_only() {
    local commits events
    commits=$(api "repos/$repo/pulls/$1/commits?per_page=2") || exit 2
    jq -e --arg sha "$2" '[.[].sha] == [$sha]' <<<"$commits" >/dev/null || return 1
    events=$(api --paginate "repos/$repo/issues/$1/events?per_page=100" \
        --jq '.[] | .event // error("an event without a name")') || exit 2
    ! grep -qE '^(head_ref_force_pushed|base_ref_.*|automatic_base_change_.*)$' <<<"$events"
}

# Whether the author opened the merged pull request that brought commit $1 to the base branch, with
# that commit alone.
brought_by_author() {
    local pulls numbers pull_number
    pulls=$(api "repos/$repo/commits/$1/pulls?per_page=100") || exit 2
    numbers=$(jq -r --arg login "$author" --arg repo "$repo" --arg base "$base" '.[]
        | select((.user.login // "" | ascii_downcase) == ($login | ascii_downcase))
        | select((.base.repo.full_name // "" | ascii_downcase) == ($repo | ascii_downcase))
        | select(.base.ref == $base and .merged_at != null)
        | .number' <<<"$pulls") || exit 2
    for pull_number in $numbers; do
        if opened_with_only "$pull_number" "$1"; then return 0; fi
    done
    return 1
}

# The date and the committer of the signature that commit $1 makes in the author's name, or nothing
# when it makes none. Whether the author made it is for the functions above.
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
        | "\($date) \(.committer.login | ascii_downcase)"' <<<"$commit" || exit 2
}

# The signature on the base branch. The line must still be there: removing it withdraws the record.
signed=""
shas=$(api --paginate "repos/$repo/commits?sha=$base&path=$FILE&author=$author&per_page=100" --jq '.[].sha')
if [ -n "$shas" ]; then
    text=$(api "repos/$repo/contents/$FILE?ref=$base" -H 'Accept: application/vnd.github.raw+json')
    while IFS= read -r sha; do
        signature=$(signature_in "$sha")
        read -r date committer <<<"$signature"
        [ -n "$date" ] || continue
        if [ "$committer" = web-flow ]; then
            brought_by_author "$sha" || continue
        else
            signed_with_own_key "$sha" || continue
        fi
        if grep -qixF -- "- $author agrees to CLA.md, $date" <<<"$text"; then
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
        signature=$(signature_in "$sha")
        read -r date committer <<<"$signature"
        [ -n "$date" ] || continue
        if [ "$committer" = web-flow ]; then
            opened_with_only "$number" "$sha" || continue
        else
            signed_with_own_key "$sha" || continue
        fi
        # The whole change, not only that commit: another one may have touched someone else's line.
        if jq -e --arg line "- $author agrees to CLA.md, $date" \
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
A commit made in the editor must be the only one, there when the pull request was opened: to correct
it, open a new pull request.
EOF
    exit 1
fi

cat >&2 <<EOF
cla-check: $author has not signed the contributor licence agreement.
Signing is one small pull request of its own, made in the browser: $HOW
Once it is merged, re-run this check.
EOF
exit 1
