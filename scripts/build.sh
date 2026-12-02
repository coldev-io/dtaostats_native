#!/usr/bin/env sh
# Local build and tests without Docker (needs rustup).
#
#   scripts/build.sh          build target/release/dtaostats-native in the checkout
#   scripts/build.sh test     build, then run the offline tests
#
# Clones subtensor at SUBTENSOR_TAG (default v497) into SUBTENSOR_DIR (default
# ../subtensor-<tag>) once, links this crate into it, and builds there with the tag's own
# lockfile and Rust release.
set -eu
here="$(cd "$(dirname "$0")/.." && pwd)"
tag="${SUBTENSOR_TAG:-v497}"
dir="${SUBTENSOR_DIR:-$here/../subtensor-$tag}"

if [ ! -d "$dir" ]; then
  git clone --depth 1 --branch "$tag" https://github.com/opentensor/subtensor.git "$dir"
fi
[ -e "$dir/dtaostats-native" ] || ln -s "$here" "$dir/dtaostats-native"
sh "$here/scripts/prepare-subtensor.sh" "$dir" dtaostats-native

cd "$dir"
export SKIP_WASM_BUILD=1
cargo build --release -p dtaostats-native
echo "built: $dir/target/release/dtaostats-native"
if [ "${1:-}" = "test" ]; then
  cargo test --release -p dtaostats-native
fi
