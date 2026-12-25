#!/bin/sh
# Each folder in third_party is an exact copy of one commit of another repository
# of ours. The list next to it, NAME.files, says which:
#
#   commit HASH       the commit
#   without PATH      left out of the copy: this folder, with all that is in it
#   MODE blob HASH    PATH, each file of the copy, as `git ls-tree -r` prints them
#
# Change the code in its own repository, not here.
#
#   scripts/third_party_copy.sh                       fails if a copy is not what its list says
#   scripts/third_party_copy.sh NAME REPO             fails as well if the list of NAME is not
#                                                     what that commit holds in the repository REPO
#   scripts/third_party_copy.sh NAME REPO COMMIT      replaces copy and list by those of COMMIT;
#                                                     what is left out stays so
#
# To copy another repository, or to leave out something else, write the `without`
# lines, or an empty list, and then use the last form.
set -eu
export LC_ALL=C
if [ $# -eq 1 ] || [ $# -gt 3 ]; then
    sed -n '2,/^set/s/^# \{0,1\}//p' "$0" >&2
    exit 2
fi
only=${1:-}
[ $# -eq 0 ] || repo=$(cd "$2" && pwd)
wanted=${3:-}
cd "$(dirname "$0")/../third_party"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

# The list for commit $1 of the repository, without the folders in $tmp/without.
of_commit() {
    echo "commit $1"
    sed 's/^/without /' "$tmp/without"
    git -C "$repo" ls-tree -r "$1" | awk -F '\t' -v without="$tmp/without" '
        BEGIN { while ((getline line < without) > 0) out[++n] = line "/" }
        { for (i = 1; i <= n; i++) if (index($2, out[i]) == 1) next; print }' | sort -k 4
}

check() {
    list=$copy.files
    if [ ! -f "$list" ]; then
        echo "third_party/$copy has no list, third_party/$list" >&2
        return 1
    fi
    sed -n 's/^without //p' "$list" > "$tmp/without"

    if [ "$copy" = "$only" ] && [ -n "$wanted" ]; then
        commit=$(git -C "$repo" rev-parse --verify "$wanted^{commit}")
        while read -r folder; do
            git -C "$repo" cat-file -e "$commit:$folder"
        done < "$tmp/without"
        rm -rf "$copy"
        mkdir "$copy"
        git -C "$repo" archive "$commit" | tar -x -C "$copy"
        while read -r folder; do rm -rf "${copy:?}/$folder"; done < "$tmp/without"
        of_commit "$commit" > "$tmp/list"
        cp "$tmp/list" "$list"
    fi

    if [ -L "$copy" ]; then
        echo "third_party/$copy is a link, not a copy" >&2
        return 1
    fi
    commit=$(sed -n 's/^commit //p' "$list")
    (cd "$copy" && find . ! -type d | sed 's|^\./||') > "$tmp/names"
    {
        grep -E '^(commit|without) ' "$list"
        (cd "$copy" && xargs git hash-object --no-filters -- < "$tmp/names" | paste - "$tmp/names" |
            while read -r hash file; do
                mode=100644
                [ ! -x "$file" ] || mode=100755
                [ ! -L "$file" ] || mode=120000
                printf '%s blob %s\t%s\n' "$mode" "$hash" "$file"
            done) | sort -k 4
    } > "$tmp/is"
    if ! diff -u "$list" "$tmp/is"; then
        echo "third_party/$copy differs from commit $commit" >&2
        return 1
    fi

    if [ "$copy" = "$only" ]; then
        of_commit "$commit" > "$tmp/list"
        if ! diff -u "$tmp/list" "$list"; then
            echo "third_party/$list is not the list of commit $commit in $repo" >&2
            return 1
        fi
    fi
    without=$(sed 's/.*/, without &/' "$tmp/without" | tr -d '\n')
    echo "third_party/$copy is commit $commit$without"
}

if [ -n "$only" ] && [ ! -f "$only.files" ]; then
    echo "third_party/$only.files is not there: see the top of this script" >&2
    exit 2
fi
# Every folder needs a list, and every list its folder. The first that is wrong
# ends it: not `check || ...`, in which `set -e` would not count.
for copy in $(for each in *; do echo "${each%.files}"; done | sort -u); do
    check
done
