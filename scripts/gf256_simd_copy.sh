#!/bin/sh
# third_party/gf256-simd is an exact copy of one commit of the gf256-simd
# repository, less its compare/ folder. third_party/gf256-simd.files names the
# commit and lists the files of the copy as `git ls-tree -r` prints them.
# Change the kernels in that repository, not here.
#
#   scripts/gf256_simd_copy.sh                  fails if the copy is not what the list says
#   scripts/gf256_simd_copy.sh REPO             fails as well if the list is not what that
#                                               commit holds in the repository at REPO
#   scripts/gf256_simd_copy.sh REPO COMMIT      replaces copy and list by those of COMMIT
set -eu
export LC_ALL=C
[ $# -eq 0 ] || repo=$(cd "$1" && pwd)
cd "$(dirname "$0")/../third_party"
copy=gf256-simd
list=$copy.files

# The list for commit $1 of the repository.
of_commit() {
    echo "commit $1"
    git -C "$repo" ls-tree -r "$1" | grep -v '	compare/' | sort -k 4
}

if [ $# -eq 2 ]; then
    commit=$(git -C "$repo" rev-parse --verify "$2^{commit}")
    rm -rf "$copy"
    mkdir "$copy"
    git -C "$repo" archive "$commit" | tar -x -C "$copy"
    rm -rf "$copy/compare"
    of_commit "$commit" > "$list"
fi

if [ -L "$copy" ]; then
    echo "third_party/$copy is a link, not a copy" >&2
    exit 1
fi
commit=$(sed -n 's/^commit //p' "$list")
tmp=$(mktemp)
names=$(mktemp)
trap 'rm -f "$tmp" "$names"' EXIT

(cd "$copy" && find . ! -type d | sed 's|^\./||') > "$names"
{
    echo "commit $commit"
    (cd "$copy" && xargs git hash-object --no-filters -- < "$names" | paste - "$names" |
        while read -r hash file; do
            mode=100644
            [ ! -x "$file" ] || mode=100755
            [ ! -L "$file" ] || mode=120000
            printf '%s blob %s\t%s\n' "$mode" "$hash" "$file"
        done) | sort -k 4
} > "$tmp"
if ! diff -u "$list" "$tmp"; then
    echo "third_party/$copy differs from commit $commit" >&2
    exit 1
fi

if [ $# -ge 1 ]; then
    of_commit "$commit" > "$tmp"
    if ! diff -u "$tmp" "$list"; then
        echo "third_party/$list is not the list of commit $commit in $repo" >&2
        exit 1
    fi
fi
echo "third_party/$copy is commit $commit"
