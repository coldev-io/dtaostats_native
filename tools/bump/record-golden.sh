#!/bin/bash
# Record a new golden pair on your own node and pin it in tests/golden.sh, in one command.
#
# Usage: tools/bump/record-golden.sh --url <node-url> --block <B> --bin <replay binary>
#                                    --decls-from <dir> [--name <fixture name>] [--plan]
#
# There is no default node: --url is required, also with --plan (which reaches no node). The URL
# is your own node's HTTP RPC address. B is a block of the runtime the binary was built from.
# --decls-from is required too: the directory with the decls.txt and decls-counters.txt that
# tools/bump.sh re-derived from the new sources (it prints this command with that directory,
# target/bump/<commit>/decls/tests/fixtures/<fixture>); the old fixtures' files would carry the
# old release's source positions.
# The steps, in order; the first failure stops with one line and exit 1:
#   1. read the seed, raw storage at block B, with tools/fixture/record_seed.py and
#      tools/fixture/seed-items.txt, into tests/fixtures/<name>/seed-<B>.json;
#   2. read the counters at block B+1 with tools/fixture/counter-items.txt into
#      child-<B+1>.json, sealed at once (mode 000), so nothing reads it before step 5;
#   3. copy decls.txt and decls-counters.txt next to them, from --decls-from;
#   4. replay block B+1 from the seed with the binary (its `step` mode, no network) and take the
#      candidate's sha12 (the first 12 hex of its sha256) as the pin;
#   5. unseal the child and compare the candidate with it (tools/verify/verify.py, no network,
#      given the binary's runtime spec when the binary has a `version` subcommand); its last
#      line must be a PAIR line, which it prints only when every value is equal;
#   6. add "<name>|<B>|<pin>|<PAIR line>" to the FIXTURES list in tests/golden.sh.
# Light reads only: the recorder makes one call every 2 s or more, at most --max-calls (60 for
# the seed, 30 for the counters), and stops at the first refusal; the two reads are about 40
# calls in all. --plan prints these steps and the recorder's key plan for both items files.
# Exit 0 when the pair is recorded and pinned, 1 when a step fails, 2 on a usage error.
# For the tests, RECORD_GOLDEN_RECORDER and RECORD_GOLDEN_VERIFY replace the recorder and
# verify.py commands.
set -u -o pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
RECORDER=${RECORD_GOLDEN_RECORDER:-python3 -I -B $ROOT/tools/fixture/record_seed.py}
VERIFY=${RECORD_GOLDEN_VERIFY:-python3 -I -B $ROOT/tools/verify/verify.py}

usage() {
  echo "usage: tools/bump/record-golden.sh --url <node-url> --block <B> --bin <replay binary> --decls-from <dir> [--name <fixture name>] [--plan]" >&2
  echo "$1" >&2
  exit 2
}
URL=""; B=""; BIN=""; NAME=""; DECLS_FROM=""; PLAN=0
while [ $# -gt 0 ]; do
  case $1 in
    --url) [ $# -ge 2 ] || usage "--url needs a value"; URL=$2; shift 2 ;;
    --block) [ $# -ge 2 ] || usage "--block needs a value"; B=$2; shift 2 ;;
    --bin) [ $# -ge 2 ] || usage "--bin needs a value"; BIN=$2; shift 2 ;;
    --name) [ $# -ge 2 ] || usage "--name needs a value"; NAME=$2; shift 2 ;;
    --decls-from) [ $# -ge 2 ] || usage "--decls-from needs a value"; DECLS_FROM=$2; shift 2 ;;
    --plan) PLAN=1; shift ;;
    *) usage "unknown argument: $1" ;;
  esac
done
[ -n "$URL" ] || usage "--url is required: there is no default node"
case $URL in http:*|https:*) ;; *) usage "--url must be an http or https address (the recorder speaks HTTP JSON-RPC)" ;; esac
printf '%s' "$B" | grep -Eq '^[0-9]+$' || usage "--block must be a block number"
B1=$((B + 1))
NAME=${NAME:-golden-$B}
printf '%s' "$NAME" | grep -Eq '^[A-Za-z0-9._-]+$' || usage "--name may hold letters, digits, dot, dash and underscore only"
DIR=$ROOT/tests/fixtures/$NAME
SEED=$DIR/seed-$B.json
CHILD=$DIR/child-$B1.json
GOLDEN=$ROOT/tests/golden.sh
ITEMS=$ROOT/tools/fixture

if [ "$PLAN" = 1 ]; then
  echo "PLAN 1 seed     $RECORDER --url <url> --items $ITEMS/seed-items.txt --block $B --out $SEED --max-calls 60"
  echo "PLAN 2 counters $RECORDER --url <url> --items $ITEMS/counter-items.txt --no-accounts --block $B1 --out $CHILD --max-calls 30 --seal"
  echo "PLAN 3 decls    copy decls.txt and decls-counters.txt from ${DECLS_FROM:-<the --decls-from dir that tools/bump.sh printed>}"
  echo "PLAN 4 replay   ${BIN:-<binary>} step $SEED $NAME <temp dir>: pin = sha12 of candidate-$NAME.json"
  echo "PLAN 5 verify   unseal the counters; $VERIFY <seed> <candidate> <counters>: last line PAIR"
  echo "PLAN 6 pin      add $NAME|$B|<pin>|<PAIR line> to FIXTURES in $GOLDEN"
  $RECORDER --plan --items "$ITEMS/seed-items.txt" || exit 1
  $RECORDER --plan --items "$ITEMS/counter-items.txt" --no-accounts || exit 1
  echo "PLAN no node was reached"
  exit 0
fi

[ -n "$BIN" ] && [ -x "$BIN" ] || usage "--bin must name the replay binary (an executable file)"
[ -n "$DECLS_FROM" ] || usage "--decls-from is required: the decls directory tools/bump.sh re-derived and printed"
for f in decls.txt decls-counters.txt; do
  [ -f "$DECLS_FROM/$f" ] || usage "$DECLS_FROM/$f is missing (see --decls-from)"
done
[ ! -e "$DIR" ] || { echo "RECORD_GOLDEN STOP: $DIR exists already; pick another --name"; exit 1; }
# The names already pinned: the first field of each line of the FIXTURES list, compared as text.
sed -n '/^FIXTURES="/,/"$/p' "$GOLDEN" | sed 's/^FIXTURES="//' | cut -d'|' -f1 | grep -qxF -- "$NAME" \
  && { echo "RECORD_GOLDEN STOP: $NAME is pinned in tests/golden.sh already"; exit 1; }
if unshare -rn true 2>/dev/null; then NONET="unshare -rn"; else NONET=""; fi
sha12() { sha256sum "$1" | cut -c1-12; }
# The runtime spec the binary was built for, when it has a `version` subcommand; verify.py then
# requires the seed to be of that spec (without it, verify.py takes the seed's own spec).
SPEC=$($NONET "$BIN" version 2>/dev/null | sed -n 's/.*"spec_version": *\([0-9][0-9]*\).*/\1/p' | head -n 1)
SPEC_ARGS=""; [ -z "$SPEC" ] || SPEC_ARGS="--spec $SPEC"
fail() { echo "RECORD_GOLDEN STOP at step $1: $2 (files kept in $DIR)"; exit 1; }

mkdir -p "$DIR" || exit 1
echo "RECORD_GOLDEN start $(date -u +%FT%TZ) name=$NAME B=$B"
$RECORDER --url "$URL" --items "$ITEMS/seed-items.txt" --block "$B" --out "$SEED" --max-calls 60 \
  || fail 1 "the seed read at block $B did not finish"
$RECORDER --url "$URL" --items "$ITEMS/counter-items.txt" --no-accounts --block "$B1" --out "$CHILD" \
  --max-calls 30 --seal || fail 2 "the counter read at block $B1 did not finish"
[ "$(stat -c %a "$CHILD" 2>/dev/null)" = 0 ] || fail 2 "the counter file is not sealed (mode 000)"
cp "$DECLS_FROM/decls.txt" "$DECLS_FROM/decls-counters.txt" "$DIR/" || fail 3 "cannot copy the decls files"

OUT=$(mktemp -d "${TMPDIR:-/tmp}/record-golden.XXXXXX")
$NONET "$BIN" step "$SEED" "$NAME" "$OUT" > "$OUT/step.log" 2>&1 \
  || fail 4 "the replay failed: $(tail -n 1 "$OUT/step.log") (log in $OUT)"
CAND=$OUT/candidate-$NAME.json
[ -f "$CAND" ] || fail 4 "the replay wrote no candidate (log in $OUT)"
PIN=$(sha12 "$CAND")
echo "RECORD_GOLDEN candidate frozen: pin $PIN"

chmod 644 "$CHILD" || fail 5 "cannot unseal $CHILD"
# shellcheck disable=SC2086
$NONET $VERIFY $SPEC_ARGS "$SEED" "$CAND" "$CHILD" > "$OUT/verify.log" 2>&1; vrc=$?
LAST=$(tail -n 1 "$OUT/verify.log")
sed 's/^/  | /' "$OUT/verify.log"
[ "$vrc" = 0 ] || fail 5 "verify.py exit $vrc: $LAST"
printf '%s' "$LAST" | grep -Eq "^PAIR B=$B [0-9]+ of [0-9]+ " || fail 5 "the last line is not a PAIR line for B=$B: $LAST"
case $LAST in *'"'*|*'$'*|*'`'*|*'\'*|*'|'*) fail 6 "the PAIR line holds a character golden.sh cannot quote" ;; esac

LINE="$NAME|$B|$PIN|$LAST"
python3 -I -B - "$GOLDEN" "$LINE" <<'PY' || fail 6 "could not add the pin to tests/golden.sh"
import re
import sys

path, line = sys.argv[1], sys.argv[2]
with open(path, encoding="utf-8") as f:
    text = f.read()
m = re.search(r'(?ms)^FIXTURES="(.*?)"$', text)
if not m:
    sys.exit("no FIXTURES list in " + path)
body = m.group(1) + "\n" + line
with open(path + ".tmp", "w", encoding="utf-8") as f:
    f.write(text[:m.start(1)] + body + text[m.end(1):])
PY
mv "$GOLDEN.tmp" "$GOLDEN" || fail 6 "could not write tests/golden.sh"
rm -rf "$OUT"
echo "PINNED $LINE"
echo "RECORD_GOLDEN_SUMMARY name=$NAME B=$B seed sha12 $(sha12 "$SEED") child sha12 $(sha12 "$CHILD") pin $PIN"
echo "Pairs pinned at another spec_version fail from now on: remove their lines from FIXTURES in tests/golden.sh."
exit 0
