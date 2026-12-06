#!/usr/bin/env sh
# Build dtaostats-native against the pinned subtensor release.
#  1. fetch subtensor (scripts/fetch-subtensor.sh);
#  2. build (no wasm: the runtime is linked natively);
#  3. compute the runtime's RFC-78 metadata hash with that binary and build again with
#     RUNTIME_METADATA_HASH set, exactly as subtensor's own `metadata-hash` release build does,
#     so `verify` can check signed transactions that commit to the metadata hash.
set -eu
cd "$(dirname "$0")/.."
./scripts/fetch-subtensor.sh
export SKIP_WASM_BUILD=1
BIN="${CARGO_TARGET_DIR:-.subtensor/target}/release/dtaostats-native"
cargo build --release --locked -p dtaostats-native "$@" 2>/dev/null || cargo build --release -p dtaostats-native "$@"
HASH="$("$BIN" metadata-hash)"
echo "runtime metadata hash: $HASH"
RUNTIME_METADATA_HASH="$HASH" cargo build --release -p dtaostats-native "$@"
echo "built $BIN"
