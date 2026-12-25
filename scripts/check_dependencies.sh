#!/bin/sh
# wavey-rt has no dependencies from outside, on no system, not even for its tests:
# everything a program gets with one of its crates, wavey-rt-core, wavey-rt-mio, wavey-rt
# and wavey-rt-identity (which has a workspace of its own), is in this repository. Fails
# if that is not so, or if anything is there that is not written down: the crates'
# normal, build and dev-dependencies, and all that those bring along, with every
# feature on, for any system at once and for each of those below.
#
#   scripts/check_dependencies.sh               all of them
#   scripts/check_dependencies.sh TARGET...     these targets only
#
# scripts/allowed-crates.txt is the list. One line is one crate:
#
#   NAME  BY  WHERE  why
#
# BY     which of core, mio, rt and identity may name it in their Cargo.toml, with commas;
#        "-" if it may only be brought along by another crate on the list
# WHERE  the targets that may have it: "*", or shell patterns with commas
#
# scripts/allowed-crates.pending.txt, if there is one, is a second list in the same
# form: what is on its way out. Delete the file when it is.
#
# Also fails for: a crate from crates.io or a git repository, whatever the list says;
# a crate whose line does not name its directory in WHY; a crate in two versions; a proc
# macro whose line does not say so in WHY; a line of the first list that none of the
# targets needs; and a lock file of the workspace or of wavey-rt-identity with a
# package from anywhere else.
#
# Not looked at: tools/, where crates from outside check ours, and which nothing here
# depends on.
set -eu
export LC_ALL=C
cd "$(dirname "$0")/.."
cargo=${CARGO:-cargo}
# The tree of a program that uses the crates, not one that these flags change.
unset RUSTFLAGS CARGO_ENCODED_RUSTFLAGS CARGO_BUILD_RUSTFLAGS CARGO_BUILD_TARGET

targets="
x86_64-unknown-linux-gnu
aarch64-unknown-linux-gnu
x86_64-unknown-linux-musl
i686-unknown-linux-gnu
armv7-unknown-linux-gnueabihf
riscv64gc-unknown-linux-gnu
powerpc64le-unknown-linux-gnu
aarch64-linux-android
x86_64-apple-darwin
aarch64-apple-darwin
aarch64-apple-ios
x86_64-pc-windows-msvc
x86_64-pc-windows-gnu
x86_64-unknown-freebsd
x86_64-unknown-netbsd
wasm32-wasip1
"

all=1
[ $# -eq 0 ] || { all=0; targets=$*; }

# What is in a lock file without a `source` is a directory of this repository.
for lock in Cargo.lock wavey-rt-identity/Cargo.lock; do
    [ -e "$lock" ] || continue
    if grep -q '^source = ' "$lock"; then
        echo "check_dependencies: $lock has packages from outside, and none is allowed" >&2
        exit 1
    fi
done

list=scripts/allowed-crates.txt
pending=scripts/allowed-crates.pending.txt
[ -e "$pending" ] || pending=/dev/null
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

# "TARGET DEPTH NAME VERSION [(proc-macro)] [(WHERE FROM)]", a line for every place
# in the trees. Cargo shows what a crate brings along only where it first appears,
# and where a crate is from only if that is not crates.io.
tree() { # what to call the target, then the arguments of cargo tree
    name=$1
    shift
    tree_of Cargo.toml -p wavey-rt-core -p wavey-rt-mio -p wavey-rt "$@"
    if [ -e wavey-rt-identity/Cargo.toml ]; then
        tree_of wavey-rt-identity/Cargo.toml -p wavey-rt-identity "$@"
    fi
}
tree_of() { # the manifest, then the arguments of cargo tree
    manifest=$1
    shift
    if ! "$cargo" tree --manifest-path "$manifest" --locked --all-features \
        -e normal,build,dev --prefix depth "$@" > "$tmp/tree" 2> "$tmp/err"
    then
        cat "$tmp/err" >&2
        echo "check_dependencies: cargo cannot show the tree of $manifest ($name)" >&2
        exit 1
    fi
    sed -n "s/^\([0-9][0-9]*\)\([^ ]*\) v\([^ ]*\)/$name \1 \2 \3/p" "$tmp/tree"
}
{
    [ "$all" = 0 ] || tree any --target all --no-dedupe
    for target in $targets; do tree "$target" --target "$target"; done
} > "$tmp/found"

root=$(pwd -P) awk -v list="$list" -v pending="$pending" -v all="$all" '
function complain(what) { print "check_dependencies: " what > "/dev/stderr"; bad = 1 }
# Does the target match one of the shell patterns (of which only "*" is known)?
function matches(target, patterns,    n, i, p) {
    if (target == "any") return 1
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
function place(target) { return target == "any" ? "any system" : target }
# Where the crate of this line is from: "" for crates.io, a directory of this tree
# without the path to it, or whatever else cargo says.
function origin(    from) {
    from = $0
    sub(/^[^ ]+ [^ ]+ [^ ]+ [^ ]+/, "", from)
    gsub(/ \((proc-macro|[*])\)/, "", from)
    gsub(/^ *\(|\) *$/, "", from)
    if (index(from, ENVIRON["root"] "/") == 1) from = substr(from, length(ENVIRON["root"]) + 2)
    return from
}
BEGIN {
    ours["wavey-rt-core"] = "core"; ours["wavey-rt-mio"] = "mio"; ours["wavey-rt"] = "rt"
    ours["wavey-rt-identity"] = "identity"
}
FILENAME == list || FILENAME == pending {
    if ($0 ~ /^[ \t]*(#|$)/) next
    if (NF < 4) { complain(FILENAME ":" FNR ": not NAME BY WHERE why: " $0); next }
    i = ++lines[$1]
    by[$1, i] = $2; where[$1, i] = $3; file[$1, i] = FILENAME
    if ($0 ~ /proc macro/) macro[$1] = 1
    why[$1] = why[$1] " " $0 " "
    next
}
{
    target = $1; depth = $2; name = $3; version = $4
    at[depth] = name
    parent = depth && (at[depth - 1] in ours) ? ours[at[depth - 1]] : ""
    from = origin()
    if (!(name in told_from) && (name in ours ? from != name : lines[name] && (from == "" || !index(why[name], " " from " ")))) {
        told_from[name] = 1
        if (name in ours) complain(name " " version " is not the one in this repository but from " (from == "" ? "crates.io" : from))
        else if (from == "") complain(name " " version " is from crates.io, and nothing from outside is allowed")
        else complain(name " " version " is from " from ", and its line does not say so")
    }
    if (name in ours) next
    if (!((name, target) in seen)) {
        seen[name, target] = version
        count[target]++
        if (!allowed(name, target)) complain(name " " version " is not on the list for " place(target))
        for (i = 1; i <= lines[name] && target != "any"; i++) if (matches(target, where[name, i])) used[name, i] = 1
    } else if (seen[name, target] != version && !((name, target) in twice)) {
        twice[name, target] = 1
        complain(name " is there twice for " place(target) ": " seen[name, target] " and " version)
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
    for (target in count) print (target == "any" ? "named by us, for any system" : target) ": " count[target] " crates" | "sort"
    close("sort")
    if (bad) print "check_dependencies: what is allowed, and how to change it: " list > "/dev/stderr"
    else print "all on the list"
    exit bad
}' "$list" "$pending" "$tmp/found"
