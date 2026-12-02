#!/bin/sh
# Golden test: replay each fixture's seed one block with the given binary and check the result.
# For each fixture in tests/fixtures/:
#   1. run `<binary> step <seed> <fixture> <new temp dir>` (the decls files are read from the
#      seed's directory);
#   2. require the candidate's sha12 (first 12 hex of its sha256) to equal the fixture's pin;
#   3. run tools/verify/verify.py <seed> <candidate> <child> and require exit 0 and the
#      expected PAIR line as its last line.
# Steps 1 and 3 run under unshare -rn (a new network namespace with no route). Where the kernel
# does not permit unshare (as inside a container), they run only if this network namespace
# already has no interface but loopback (as under docker --network none). Anywhere else nothing
# runs: one line starting "GOLDEN_SUMMARY REFUSED:", exit 2, before any step or temp dir.
# One result line per fixture, then one summary line. The temp dir of a passing fixture is
# removed; a failing one keeps it and prints its path.
# Exit 0 when every fixture passes, 1 otherwise, 2 on a usage error or a refusal.
# Usage: tests/golden.sh <dtaostats-native-s3 binary>
set -u
if [ $# -ne 1 ] || [ ! -x "$1" ]; then
  echo "usage: tests/golden.sh <dtaostats-native-s3 binary> (an executable file)" >&2
  exit 2
fi
BIN=$1
ROOT=$(cd "$(dirname "$0")/.." && pwd)
FIX=$ROOT/tests/fixtures
VERIFY=$ROOT/tools/verify/verify.py
if unshare -rn true 2>/dev/null; then
  NONET="unshare -rn"; NOTE="unshare -rn"
elif [ "$(ls /sys/class/net 2>/dev/null | tr '\n' ' ')" = "lo " ]; then
  NONET=""; NOTE="no unshare here; network namespace has loopback only"
else
  echo "GOLDEN_SUMMARY REFUSED: unshare -rn is not permitted and the network namespace has interfaces besides loopback"
  exit 2
fi

sha12() { sha256sum "$1" | cut -c1-12; }

# fixture | seed block B | candidate pin (sha12) | expected last line of verify.py
FIXTURES="golden1|9632036|6a52e26f4cc1|PAIR B=9632036 128 of 128 subnets bit-equal on the 13 counters (emit set 128, drained 0)
golden2|9631888|028e3f96d663|PAIR B=9631888 128 of 128 subnets bit-equal on the 13 counters (emit set 128, drained 0)"

total=0; passed=0
while IFS='|' read -r name b pin want; do
  total=$((total + 1))
  seed=$FIX/$name/seed-$b.json
  child=$FIX/$name/child-$((b + 1)).json
  out=$(mktemp -d "${TMPDIR:-/tmp}/golden-$name.XXXXXX")
  $NONET "$BIN" step "$seed" "$name" "$out" > "$out/step.log" 2>&1
  step_rc=$?
  cand=$out/candidate-$name.json
  sha=missing
  [ -f "$cand" ] && sha=$(sha12 "$cand")
  verify_rc=-; last=-
  if [ "$step_rc" -eq 0 ] && [ "$sha" = "$pin" ]; then
    $NONET python3 -I -B "$VERIFY" "$seed" "$cand" "$child" > "$out/verify.log" 2>&1
    verify_rc=$?
    last=$(tail -n 1 "$out/verify.log")
  fi
  if [ "$step_rc" -eq 0 ] && [ "$sha" = "$pin" ] && [ "$verify_rc" = 0 ] && [ "$last" = "$want" ]; then
    verdict=PASS; passed=$((passed + 1))
    sed 's/^/  | /' "$out/verify.log"
    rm -rf "$out"
  else
    verdict="FAIL (outputs kept in $out)"
  fi
  echo "GOLDEN $name B=$b step_rc=$step_rc candidate_sha12=$sha pin=$pin verify_rc=$verify_rc last_line_expected=$([ "$last" = "$want" ] && echo yes || echo no) -> $verdict"
done <<EOF
$FIXTURES
EOF

echo "GOLDEN_SUMMARY $passed of $total fixtures PASS (binary sha12=$(sha12 "$BIN"); $NOTE)"
[ "$passed" -eq "$total" ]
