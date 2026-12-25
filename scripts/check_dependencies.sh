#!/bin/sh
# wavey-rt has no dependencies but cryptography. Fails if anything that is not
# written down gets into what a program builds with one of the three crates, for
# any of the systems below: their normal and build dependencies, and all that
# those bring along, with every feature on.
#
#   scripts/check_dependencies.sh               all of them
#   scripts/check_dependencies.sh TARGET...     these targets only
#
# scripts/allowed-crates.txt is the list. One line is one crate:
#
#   NAME  BY  WHERE  why
#
# BY     which of core, mio and rt may name it in their Cargo.toml, with commas;
#        "-" if it may only be brought along by another crate on the list
# WHERE  the targets that may have it: "*", or shell patterns with commas
#
# scripts/allowed-crates.pending.txt, if there is one, is a second list in the same
# form: what is on its way out. Delete the file when it is.
#
# Also fails for: a crate in two versions, a proc macro whose line does not say so
# in WHY, and a line of the first list that none of the targets needs.
#
# Dev-dependencies are not looked at: no program that uses wavey-rt builds them.
set -eu
export LC_ALL=C
cd "$(dirname "$0")/.."
cargo=${CARGO:-cargo}
# The tree of a program that uses the crates, not one that these flags change
# (`--cfg curve25519_dalek_backend` does).
unset RUSTFLAGS CARGO_ENCODED_RUSTFLAGS CARGO_BUILD_RUSTFLAGS CARGO_BUILD_TARGET

targets="
x86_64-unknown-linux-gnu
aarch64-unknown-linux-gnu
x86_64-unknown-linux-musl
aarch64-linux-android
x86_64-apple-darwin
aarch64-apple-darwin
aarch64-apple-ios
x86_64-pc-windows-msvc
x86_64-unknown-freebsd
"

all=1
[ $# -eq 0 ] || { all=0; targets=$*; }

list=scripts/allowed-crates.txt
pending=scripts/allowed-crates.pending.txt
[ -e "$pending" ] || pending=/dev/null
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

# "TARGET DEPTH NAME VERSION [(proc-macro)]", a line for every place in the trees.
# Cargo shows what a crate brings along only where it first appears.
for target in $targets; do
    if ! "$cargo" tree --locked --all-features -e normal,build --target "$target" \
        --prefix depth -p wavey-rt-core -p wavey-rt-mio -p wavey-rt > "$tmp/tree" 2> "$tmp/err"
    then
        cat "$tmp/err" >&2
        echo "check_dependencies: cargo cannot show the tree for $target" >&2
        exit 1
    fi
    sed -n "s/^\([0-9][0-9]*\)\([^ ]*\) v\([^ ]*\)/$target \1 \2 \3/p" "$tmp/tree"
done > "$tmp/found"

awk -v list="$list" -v pending="$pending" -v all="$all" '
function complain(what) { print "check_dependencies: " what > "/dev/stderr"; bad = 1 }
# Does the target match one of the shell patterns (of which only "*" is known)?
function matches(target, patterns,    n, i, p) {
    n = split(patterns, p, ",")
    for (i = 1; i <= n; i++) {
        gsub(/[.]/, "[.]", p[i])
        gsub(/[*]/, ".*", p[i])
        if (target ~ ("^" p[i] "$")) return 1
    }
    return 0
}
function allowed(name, target,    i) {
    for (i = 1; i <= lines[name]; i++) if (matches(target, where[name, i])) return 1
    return 0
}
function may_name(name, target, crate,    i) {
    for (i = 1; i <= lines[name]; i++)
        if (matches(target, where[name, i]) && index("," by[name, i] ",", "," crate ",")) return 1
    return 0
}
BEGIN { ours["wavey-rt-core"] = "core"; ours["wavey-rt-mio"] = "mio"; ours["wavey-rt"] = "rt" }
FILENAME == list || FILENAME == pending {
    if ($0 ~ /^[ \t]*(#|$)/) next
    if (NF < 4) { complain(FILENAME ":" FNR ": not NAME BY WHERE why: " $0); next }
    i = ++lines[$1]
    by[$1, i] = $2; where[$1, i] = $3; file[$1, i] = FILENAME
    if ($0 ~ /proc macro/) macro[$1] = 1
    next
}
{
    target = $1; depth = $2; name = $3; version = $4
    at[depth] = name
    parent = depth && (at[depth - 1] in ours) ? ours[at[depth - 1]] : ""
    if (name in ours) next
    if (!((name, target) in seen)) {
        seen[name, target] = version
        count[target]++
        if (!allowed(name, target)) complain(name " " version " is not on the list for " target)
        for (i = 1; i <= lines[name]; i++) if (matches(target, where[name, i])) used[name, i] = 1
    } else if (seen[name, target] != version && !((name, target) in twice)) {
        twice[name, target] = 1
        complain(name " is there twice for " target ": " seen[name, target] " and " version)
    }
    if (parent && allowed(name, target) && !may_name(name, target, parent) && !((parent, name) in told)) {
        told[parent, name] = 1
        complain("Cargo.toml of " parent " names " name ", which its line does not allow")
    }
    if ($0 ~ /\(proc-macro\)/ && !macro[name] && !(name in told_macro)) {
        told_macro[name] = 1
        complain(name " is a proc macro, and its line does not say so")
    }
}
END {
    if (all) for (name in lines) for (i = 1; i <= lines[name]; i++) if (!((name, i) in used)) {
        if (file[name, i] == pending) print name ": no longer needed, take it out of " pending
        else complain("no target needs the line of " name " in " list ", take it off")
    }
    for (target in count) print target ": " count[target] " crates" | "sort"
    close("sort")
    if (bad) print "check_dependencies: what is allowed, and how to change it: " list > "/dev/stderr"
    else print "all on the list"
    exit bad
}' "$list" "$pending" "$tmp/found"
