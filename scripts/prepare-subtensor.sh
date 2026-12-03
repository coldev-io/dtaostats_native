#!/usr/bin/env sh
# Make a subtensor checkout build this crate as one extra workspace member.
#
#   scripts/prepare-subtensor.sh <subtensor checkout> <this crate's folder inside it>
#
# Three edits, all checked, so a new tag that breaks one fails here, loudly:
#   1. add the crate to [workspace] members;
#   2. make `mint_gamma_emission` callable from outside the pallet. It is the chain's gamma
#      conversion, run at each subnet's epoch; the horizon stepper calls it instead of
#      copying it. Only its visibility changes, not its code;
#   3. likewise `enqueue_root_dividend`, the coinbase's entry point that queues a root
#      validator's dividend for its basket (staking/deferred_dividends.rs).
set -eu
src="$1"
member="$2"

if ! grep -q "\"$member\"" "$src/Cargo.toml"; then
  perl -0pi -e 's/(\[workspace\]\nmembers = \[\n)/$1\t"'"$member"'",\n/' "$src/Cargo.toml"
fi
grep -q "\"$member\"" "$src/Cargo.toml" || { echo "could not add $member to the workspace members" >&2; exit 1; }

gamma="$src/pallets/subtensor/src/subnets/gamma.rs"
perl -pi -e 's/pub\(crate\) fn mint_gamma_emission\(netuid: NetUid\)/pub fn mint_gamma_emission(netuid: NetUid)/' "$gamma"
grep -q "pub fn mint_gamma_emission(netuid: NetUid)" "$gamma" || {
  echo "mint_gamma_emission not found in $gamma: check the gamma call in src/horizon.rs against this tag" >&2
  exit 1
}

queue="$src/pallets/subtensor/src/staking/deferred_dividends.rs"
perl -pi -e 's/pub\(crate\) fn enqueue_root_dividend\(/pub fn enqueue_root_dividend(/' "$queue"
grep -q "pub fn enqueue_root_dividend(" "$queue" || {
  echo "enqueue_root_dividend not found in $queue: check the root dividend queue in src/horizon.rs against this tag" >&2
  exit 1
}
