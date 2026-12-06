#!/usr/bin/env bash
# Build dtaostats-native against the subtensor release named in
# subtensor.version (a commit or tag). The crate is copied into the checkout
# as support/dtaostats-native - an existing workspace member glob - so the
# subtensor sources are used unmodified.
#
#   scripts/build.sh [checkout-dir]     -> target/release/dtaostats-native
set -euo pipefail

here="$(cd "$(dirname "$0")/.." && pwd)"
rev="$(tr -d '[:space:]' < "$here/subtensor.version")"
src="${1:-$here/build/subtensor}"

if [ ! -d "$src/.git" ]; then
    echo "[build] cloning subtensor into $src"
    git clone --filter=blob:none https://github.com/opentensor/subtensor.git "$src"
fi
echo "[build] subtensor at $rev"
git -C "$src" fetch --quiet origin "$rev" 2>/dev/null || git -C "$src" fetch --quiet origin
git -C "$src" checkout --quiet --detach "$rev"

dest="$src/support/dtaostats-native"
rm -rf "$dest"
mkdir -p "$dest"
cp -r "$here/Cargo.toml" "$here/src" "$dest/"

echo "[build] cargo build (native only, no wasm)"
cd "$src"
# The crate adds a few dependency features to subtensor's lockfile, so the
# build cannot be --locked; versions still come from that lockfile.
SKIP_WASM_BUILD=1 cargo build --release -p dtaostats-native
mkdir -p "$here/target/release"
cp "$src/target/release/dtaostats-native" "$here/target/release/"
echo "[build] done: $here/target/release/dtaostats-native"
