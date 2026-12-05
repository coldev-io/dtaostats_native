#!/usr/bin/env sh
# Fetch opentensor/subtensor at the pinned release tag into .subtensor/ and make this crate a
# member of its Cargo workspace, so the build uses subtensor's own Cargo.lock, [patch] table and
# polkadot-sdk revision. Nothing from subtensor is committed to this repository.
#
#   scripts/fetch-subtensor.sh            # tag and commit from ./SUBTENSOR_TAG
#   SUBTENSOR_TAG=v499 scripts/fetch-subtensor.sh   # another release (commit not checked)
set -eu
cd "$(dirname "$0")/.."
read -r PIN_TAG PIN_SHA < SUBTENSOR_TAG
TAG="${SUBTENSOR_TAG:-$PIN_TAG}"
[ "$TAG" = "$PIN_TAG" ] || PIN_SHA=""
DIR=.subtensor
if [ -d "$DIR/.git" ] && [ "$(git -C "$DIR" describe --tags --exact-match 2>/dev/null)" = "$TAG" ]; then
  # Our lock file = subtensor's lock file plus this crate's few extra dependencies. Use it for the
# pinned tag (an upgrade starts from the new tag's own lock).
if [ -n "$PIN_SHA" ] && [ -f Cargo.lock ]; then cp Cargo.lock "$DIR/Cargo.lock"; fi
echo "subtensor $TAG already in $DIR"
else
  rm -rf "$DIR"
  git -c advice.detachedHead=false clone --quiet --depth 1 --branch "$TAG" \
    "${SUBTENSOR_REPO:-https://github.com/opentensor/subtensor}" "$DIR"
fi
if [ -n "$PIN_SHA" ]; then
  HEAD_SHA="$(git -C "$DIR" rev-parse HEAD)"
  [ "$HEAD_SHA" = "$PIN_SHA" ] || { echo "tag $TAG is $HEAD_SHA, expected $PIN_SHA" >&2; exit 1; }
fi
# Add this crate ("..", seen from .subtensor) to the workspace members once.
grep -q '^	"\.\.",' "$DIR/Cargo.toml" || sed -i 's/^members = \[/members = [\n\t"..",/' "$DIR/Cargo.toml"
grep -q '^	"\.\.",' "$DIR/Cargo.toml" || { echo "could not add member to $DIR/Cargo.toml" >&2; exit 1; }
# Our lock file = subtensor's lock file plus this crate's few extra dependencies. Use it for the
# pinned tag (an upgrade starts from the new tag's own lock).
if [ -n "$PIN_SHA" ] && [ -f Cargo.lock ]; then cp Cargo.lock "$DIR/Cargo.lock"; fi
echo "subtensor $TAG ($(git -C "$DIR" rev-parse --short HEAD)) ready in $DIR"
