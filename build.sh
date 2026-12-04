#!/bin/sh
# Build dtaostats-native inside a subtensor checkout, so the runtime and every
# polkadot-sdk crate are exactly the chain's. To follow a runtime upgrade, set
# SUBTENSOR_REF to the new release (tag or commit) and run this again.
set -eu
SUBTENSOR_REPO=${SUBTENSOR_REPO:-https://github.com/opentensor/subtensor.git}
SUBTENSOR_REF=${SUBTENSOR_REF:-$(cat SUBTENSOR_REF)}
DIR=${BUILD_DIR:-build/subtensor}
HERE=$(cd "$(dirname "$0")" && pwd)

if [ ! -d "$DIR/.git" ]; then
    git clone --filter=blob:none "$SUBTENSOR_REPO" "$DIR"
fi
git -C "$DIR" fetch --quiet origin "$SUBTENSOR_REF" || true
git -C "$DIR" checkout --quiet --force "$SUBTENSOR_REF" 2>/dev/null || git -C "$DIR" checkout --quiet --force FETCH_HEAD
ln -sfn "$HERE/native" "$DIR/dtaostats-native"
grep -q '"dtaostats-native"' "$DIR/Cargo.toml" ||
    sed -i 's/^members = \[/members = [\n\t"dtaostats-native",/' "$DIR/Cargo.toml"

# The runtime's own toolchain (rust-toolchain.toml); no wasm build is needed.
cd "$DIR"
TOOLCHAIN=$(sed -n 's/^channel = "\([^"]*\)".*/\1/p' rust-toolchain.toml)
RUSTUP_TOOLCHAIN=${RUSTUP_TOOLCHAIN:-$TOOLCHAIN} CARGO_NET_GIT_FETCH_WITH_CLI=true SKIP_WASM_BUILD=1 \
    cargo build --release -p dtaostats-native
echo "built $DIR/target/release/dtaostats-native (subtensor $(git rev-parse --short HEAD))"
