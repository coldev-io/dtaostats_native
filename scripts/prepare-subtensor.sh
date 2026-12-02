#!/usr/bin/env sh
# Make a subtensor checkout build this crate as one extra workspace member.
#
#   scripts/prepare-subtensor.sh <subtensor checkout> <this crate's folder inside it>
#
# Two edits, both checked, so a new tag that breaks either one fails here, loudly:
#   1. add the crate to [workspace] members;
#   2. make `mint_gamma_emission` callable from outside the pallet. It is the chain's gamma
#      conversion, run at each subnet's epoch; the horizon stepper calls it instead of
#      copying it. Only its visibility changes, not its code.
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
