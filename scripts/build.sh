#!/usr/bin/env bash
# Build dtaostats-native against the subtensor release named in SUBTENSOR_TAG.
#
# The crate is linked into a checkout of that release as one more workspace member
# (support/* is already a member glob), so it builds with the release's own
# Cargo.lock, patches and toolchain. Subtensor's code is not changed. When the
# release pins the safe-bigmath revision that vendor/safe-bigmath was taken from,
# that crate is patched with a bit-identical fast path (see the README).
set -euo pipefail
cd "$(dirname "$0")/.."

TAG="${SUBTENSOR_TAG:-$(tr -d '[:space:]' < SUBTENSOR_TAG)}"
SRC=.subtensor
BIGMATH_REV=c37eadb7bfafea2ba4d5bf23d58beb4fcd12825b

if [ "$(git -C "$SRC" describe --tags --exact-match 2>/dev/null || true)" != "$TAG" ]; then
  echo "fetching subtensor $TAG"
  rm -rf "$SRC"
  git -c advice.detachedHead=false clone --quiet --depth 1 --branch "$TAG" https://github.com/opentensor/subtensor.git "$SRC"
fi
ln -sfn ../../dtaostats-native "$SRC/support/dtaostats-native"

FEATURES=""
if grep -q "safe-bigmath.*rev = \"$BIGMATH_REV\"" "$SRC/Cargo.toml"; then
  if ! grep -q 'dtaostats-native: fast pow' "$SRC/Cargo.toml"; then
    printf '\n# dtaostats-native: fast pow (bit-identical; see vendor/safe-bigmath)\n[patch."https://github.com/sam0x17/safe-bigmath"]\nsafe-bigmath = { path = "../vendor/safe-bigmath" }\n' >> "$SRC/Cargo.toml"
  fi
  FEATURES="--features fast-math"
else
  echo "warning: subtensor $TAG pins another safe-bigmath revision; building without the fast path"
fi

(cd "$SRC" && SKIP_WASM_BUILD=1 cargo build --release -p dtaostats-native $FEATURES)
mkdir -p bin && cp "$SRC/target/release/dtaostats-native" bin/
echo "built bin/dtaostats-native for subtensor $TAG ${FEATURES:+(fast math)}"
