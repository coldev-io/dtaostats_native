#!/bin/sh
# Build dtaostats-native without Docker.
#
# The program links the subtensor runtime, so it is built as one more member of the
# subtensor workspace, at the release named in SUBTENSOR_TAG: every runtime crate,
# version and patch is then exactly that release's. The workspace is cloned into
# .subtensor/ (or SUBTENSOR_DIR); the binary ends up in target/release/.
#
# Needs git, a C compiler and rustup (the Rust version comes from subtensor's
# rust-toolchain.toml). CARGO_BUILD_JOBS limits parallel compile jobs on a small machine.
set -eu
cd "$(dirname "$0")/.."
root=$(pwd)
tag=$(cat SUBTENSOR_TAG)
ws=${SUBTENSOR_DIR:-.subtensor}
if [ ! -d "$ws/.git" ]; then
  git clone --depth 1 --branch "$tag" https://github.com/opentensor/subtensor.git "$ws"
elif [ "$(git -C "$ws" describe --tags --exact-match 2>/dev/null)" != "$tag" ]; then
  git -C "$ws" fetch --depth 1 origin tag "$tag"
  git -C "$ws" checkout --detach "$tag"
fi
mkdir -p "$ws/dtaostats-native"
cp Cargo.toml "$ws/dtaostats-native/"
rm -rf "$ws/dtaostats-native/src"
cp -r src "$ws/dtaostats-native/"
grep -q '"dtaostats-native"' "$ws/Cargo.toml" || sed -i 's/^members = \[/members = [\n\t"dtaostats-native",/' "$ws/Cargo.toml"
cd "$ws"
# only the native runtime is needed, not its WebAssembly build
SKIP_WASM_BUILD=1 cargo build --release -p dtaostats-native
mkdir -p "$root/target/release"
cp target/release/dtaostats-native "$root/target/release/"
echo "built target/release/dtaostats-native against subtensor $tag"
