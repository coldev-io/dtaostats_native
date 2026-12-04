#!/bin/sh
# Every offline suite of this repo in one command, with no network:
#   recorder         tools/fixture/run-tests.sh (the recorder tests)
#   no-node-address  tests/test_no_node_address.py
#   verify           tests/test_verify.py
#   loop             tests/test_loop.py (the block loop; the tests that run the binary skip without $1)
#   parity           tests/test_schema_parity.py (the keys of the Python program's file; as loop)
#   terms            tests/test_terms.py (the step's emission terms and their reader; as loop, and the
#                    comparison with the Python program's golden-2 file when P2_GOLDEN2_JSON names it)
#   bump             tests/test_bump.py (the tools that move to a new subtensor release)
#   compose          tests/test_compose.py (docker-compose.yml, the Dockerfile's paths and the fake
#                    nodes' address, read as files: no docker)
#   golden           tests/golden.sh <binary>, only when a binary path is given as $1
# Each suite runs under unshare -rn (a new network namespace with no route). Where the kernel
# does not permit unshare (as inside a container), the suites run only if this network
# namespace already has no interface but loopback (as under docker --network none), and the
# recorder suite then runs the command of run-tests.sh without its unshare prefix. Anywhere
# else nothing runs (exit 2).
# Prints one line per suite (a failing suite also shows the tail of its output) and a summary
# line with the counts. Exit 0 when no suite fails, 1 otherwise.
# Usage: tests/run.sh [<dtaostats-native-s3 binary>]
set -u
ROOT=$(cd "$(dirname "$0")/.." && pwd)
if unshare -rn true 2>/dev/null; then
  NONET="unshare -rn"; MODE="unshare -rn"
elif [ "$(ls /sys/class/net 2>/dev/null | tr '\n' ' ')" = "lo " ]; then
  NONET=""; MODE="no unshare here; network namespace has loopback only"
else
  echo "RUN_SUMMARY REFUSED: unshare -rn is not permitted and the network namespace has interfaces besides loopback"
  exit 2
fi
LOGS=$(mktemp -d "${TMPDIR:-/tmp}/run-tests.XXXXXX")
suites=0; passed=0; failed=0; skipped=0; tests=0; counts=""

# suite <name> <what> <command...>: run one suite, keep its output, count its tests.
suite() {
  name=$1; what=$2; shift 2
  suites=$((suites + 1))
  "$@" > "$LOGS/$name.log" 2>&1
  rc=$?
  n=$(sed -n 's/^Ran \([0-9][0-9]*\) tests\{0,1\} in .*/\1/p' "$LOGS/$name.log" | tail -n 1)
  [ -z "$n" ] && n=$(sed -n 's/^GOLDEN_SUMMARY \([0-9][0-9]*\) of \([0-9][0-9]*\) .*/\2/p' "$LOGS/$name.log")
  [ -z "$n" ] && n=0
  tests=$((tests + n)); counts="$counts $name=$n"
  if [ "$rc" -eq 0 ]; then
    passed=$((passed + 1)); echo "SUITE $name PASS rc=0 tests=$n ($what)"
  else
    failed=$((failed + 1)); echo "SUITE $name FAIL rc=$rc tests=$n ($what); last lines:"
    tail -n 20 "$LOGS/$name.log" | sed 's/^/  | /'
  fi
}

if [ -n "$NONET" ]; then
  suite recorder "tools/fixture/run-tests.sh" sh "$ROOT/tools/fixture/run-tests.sh"
else
  suite recorder "run-tests.sh command without unshare" \
    sh -c 'cd "$1" && exec python3 -I -B test_record_seed.py' _ "$ROOT/tools/fixture"
fi
suite no-node-address "tests/test_no_node_address.py" $NONET python3 -I -B "$ROOT/tests/test_no_node_address.py"
suite verify "tests/test_verify.py" $NONET python3 -I -B "$ROOT/tests/test_verify.py"
suite bump "tests/test_bump.py" $NONET python3 -I -B "$ROOT/tests/test_bump.py"
suite compose "tests/test_compose.py" $NONET python3 -I -B "$ROOT/tests/test_compose.py"
LOOPBIN=""
if [ $# -ge 1 ]; then LOOPBIN=$(cd "$(dirname "$1")" && pwd)/$(basename "$1"); fi
suite loop "tests/test_loop.py" $NONET env LOOP_TEST_REAL_BIN="$LOOPBIN" \
  python3 -I -B -m unittest discover -s "$ROOT/tests" -p test_loop.py
suite parity "tests/test_schema_parity.py" $NONET env LOOP_TEST_REAL_BIN="$LOOPBIN" \
  python3 -I -B -m unittest discover -s "$ROOT/tests" -p test_schema_parity.py
suite terms "tests/test_terms.py" $NONET env LOOP_TEST_REAL_BIN="$LOOPBIN" \
  python3 -I -B -m unittest discover -s "$ROOT/tests" -p test_terms.py
if [ $# -ge 1 ]; then
  suite golden "tests/golden.sh, fixtures as tests" sh "$ROOT/tests/golden.sh" "$1"
  grep -E '^GOLDEN ' "$LOGS/golden.log" | sed 's/^/  /'
else
  suites=$((suites + 1)); skipped=$((skipped + 1)); echo "SUITE golden SKIPPED (no binary given)"
fi

echo "RUN_SUMMARY suites=$suites passed=$passed failed=$failed skipped=$skipped tests=$tests ($(echo $counts | tr ' ' ',')) mode: $MODE"
if [ "$failed" -eq 0 ]; then rm -rf "$LOGS"; exit 0; fi
echo "RUN_LOGS kept in $LOGS"
exit 1
