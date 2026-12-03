#!/usr/bin/env bash
# Points this crate at another subtensor release.
#
#   scripts/sync-subtensor.sh v499
#
# Everything that must match subtensor is copied from its repository at that tag:
#   * the tag itself and the polkadot-sdk revision     -> Cargo.toml, "subtensor pin"
#   * the [patch] tables its workspace builds with      -> Cargo.toml, "subtensor patches"
#   * the versions of every shared dependency          -> Cargo.lock
#   * the Rust toolchain                                -> rust-toolchain.toml, Dockerfile
#
# Afterwards: cargo build --release --locked, fix whatever the compiler points at in
# src/ (a renamed storage item or function), then run the tests and
# `dtaostats-native verify`. README.md, "Merging a subtensor upgrade", has the details.
set -euo pipefail

TAG=${1:?usage: scripts/sync-subtensor.sh <subtensor tag, e.g. v499>}
REPO=https://github.com/opentensor/subtensor
cd "$(dirname "$0")/.."

UPSTREAM=$(mktemp -d)
trap 'rm -rf "$UPSTREAM"' EXIT
echo "fetching $REPO at $TAG"
git -c advice.detachedHead=false clone --quiet --depth 1 --branch "$TAG" "$REPO" "$UPSTREAM"

# --- Cargo.toml, pinned dependencies ------------------------------------------------
# Crates from the subtensor repository get the new tag. Every other pinned crate gets
# the source subtensor's own workspace uses for it.
pin_line() {
    local name=$1 line=$2
    if [[ $line == *"$REPO"* ]]; then
        echo "$name = { git = \"$REPO\", tag = \"$TAG\" }"
        return
    fi
    local spec source
    spec=$(grep -m1 -E "^$name = \{" "$UPSTREAM/Cargo.toml") ||
        { echo "error: subtensor $TAG no longer lists $name in its workspace dependencies" >&2; exit 1; }
    source=$(grep -oE '(git|rev|tag|branch|version) = "[^"]*"' <<<"$spec" | paste -sd, | sed 's/,/, /g')
    echo "$name = { $source }"
}

# --- Cargo.toml, patch tables ---------------------------------------------------------
# Cargo ignores the [patch] tables of a dependency, so subtensor's are repeated here.
# Crates it vendors by path are taken from its repository at the tag instead. A path
# entry with a `package` key patches one of several versions of a crate, which a git
# source cannot express; subtensor has those only for node networking crates, which
# the runtime does not use, so they are left out.
patch_tables() {
    awk '/^\[patch/ { on = 1 } /^\[/ && !/^\[patch/ { on = 0 } on' "$UPSTREAM/Cargo.toml" |
        grep -vE '^\s*(#|$)' |
        grep -vE 'path = .*package = ' |
        sed -E "s|path = \"[^\"]*\"|git = \"$REPO\", tag = \"$TAG\"|" |
        sed -E 's/^\[patch/\n[patch/' | sed '1{/^$/d}'
}

rewrite_manifest() {
    local patches=$1 in_pins=0 in_patches=0 line
    while IFS= read -r line; do
        case $line in
            "# >>> subtensor pin"*) in_pins=1; echo "$line" ;;
            "# <<< subtensor pin"*) in_pins=0; echo "$line" ;;
            "# >>> subtensor patches"*) in_patches=1; echo "$line"; cat "$patches" ;;
            "# <<< subtensor patches"*) in_patches=0; echo "$line" ;;
            *)
                if ((in_patches)); then
                    continue
                elif ((in_pins)) && [[ $line =~ ^([A-Za-z0-9_-]+)\ = ]]; then
                    pin_line "${BASH_REMATCH[1]}" "$line"
                else
                    echo "$line"
                fi
                ;;
        esac
    done <Cargo.toml >Cargo.toml.new
    mv Cargo.toml.new Cargo.toml
}

PATCHES=$(mktemp)
patch_tables >"$PATCHES"
rewrite_manifest "$PATCHES"

# --- Cargo.lock: start from subtensor's, so shared dependencies keep its versions ------
# Cargo's notes on the way are long (one per unused patch) and only matter if it fails.
resolve() {
    local notes
    notes=$(cargo metadata --format-version 1 2>&1 >/dev/null) || { echo "$notes" >&2; exit 1; }
}
cp "$UPSTREAM/Cargo.lock" Cargo.lock
echo "resolving dependencies"
resolve

# Patches for crates outside this crate's dependency graph only produce warnings; drop them.
UNUSED=$(awk '/^\[\[patch.unused\]\]/ { getline; gsub(/name = |"/, ""); print }' Cargo.lock | sort -u)
if [[ -n $UNUSED ]]; then
    grep -vE "^($(paste -sd'|' <<<"$UNUSED")) = " "$PATCHES" |
        awk '/^\[patch/ { header = $0; next } NF { if (header != "") { print ""; print header; header = "" } print }' |
        sed '1{/^$/d}' >"$PATCHES.used"
    rewrite_manifest "$PATCHES.used"
    resolve
fi
rm -f "$PATCHES" "$PATCHES.used"

# --- Toolchain ------------------------------------------------------------------------
CHANNEL=$(grep -m1 -oE '^channel = "[^"]+"' "$UPSTREAM/rust-toolchain.toml" | cut -d'"' -f2)
sed -i -E "s/^channel = \"[^\"]+\"/channel = \"$CHANNEL\"/" rust-toolchain.toml
sed -i -E "s/^FROM rust:[^ -]+/FROM rust:$CHANNEL/" Dockerfile

echo "now on subtensor $TAG (rust $CHANNEL). Next:"
echo "  cargo build --release --locked    # the compiler names whatever src/ must follow"
echo "  cargo test --release --locked"
echo "  ./target/release/dtaostats-native verify --node <node url>"
