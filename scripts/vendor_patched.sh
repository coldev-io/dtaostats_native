#!/bin/sh
# Check out the two dependencies this tool builds with a patch, at their pinned commits,
# and apply the patches in patches/ (DESIGN.md, "Patched dependencies"):
#
#   vendor/subtensor     subtensor release (the runtime); patches/pallet-subtensor-step.patch
#                        adds the forecast's time step: block emission, price moving
#                        averages and Null epoch cap of a block standing for K (1 = unchanged)
#   vendor/safe-bigmath  the swap's fixed-point pow; patches/safe-bigmath-ln2-cache.patch
#                        computes ln 2 once per precision and memoizes results (bit-identical)
#
# .cargo/config.toml points cargo at these directories ([patch] ... path = "vendor/...").
# Run before any cargo command; the Dockerfile and `docker compose run test` do. Needs git
# and github.com. Idempotent: a checkout that is already at the commit with the patch is
# kept. scripts/bump_subtensor.py rewrites the subtensor pin.
set -eu

# --- pins (SUBTENSOR_* written by scripts/bump_subtensor.py) ---
SUBTENSOR_URL=https://github.com/opentensor/subtensor
SUBTENSOR_TAG=v498
SUBTENSOR_COMMIT=24df82f16984c684f0380344c27c3715995cb1dd
SAFE_BIGMATH_URL=https://github.com/sam0x17/safe-bigmath
SAFE_BIGMATH_COMMIT=c37eadb7bfafea2ba4d5bf23d58beb4fcd12825b

ROOT=$(cd "$(dirname "$0")/.." && pwd)
mkdir -p "$ROOT/vendor"

checkout() { # name url commit patch
    dir="$ROOT/vendor/$1"
    patch="$ROOT/patches/$4"
    want="$3 $(sha256sum "$patch" | cut -d' ' -f1)"
    if [ -f "$dir/.dtaostats-vendored" ] && [ "$(cat "$dir/.dtaostats-vendored")" = "$want" ]; then
        echo "vendor/$1: $3 with $4 (unchanged)"
        return
    fi
    rm -rf "$dir"
    git init -q "$dir"
    git -C "$dir" fetch -q --depth 1 "$2" "$3"
    git -C "$dir" -c advice.detachedHead=false checkout -q FETCH_HEAD
    [ "$(git -C "$dir" rev-parse HEAD)" = "$3" ] || { echo "vendor/$1: fetched the wrong commit" >&2; exit 1; }
    git -C "$dir" apply "$patch"
    rm -rf "$dir/.git"
    echo "$want" > "$dir/.dtaostats-vendored"
    echo "vendor/$1: $3 with $4"
}

checkout subtensor "$SUBTENSOR_URL" "$SUBTENSOR_COMMIT" pallet-subtensor-step.patch
checkout safe-bigmath "$SAFE_BIGMATH_URL" "$SAFE_BIGMATH_COMMIT" safe-bigmath-ln2-cache.patch
