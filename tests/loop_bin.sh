#!/bin/sh
# A stand-in for the native binary in the loop tests. It answers "version" itself, with runtime spec
# 497 (the spec the test fixtures were recorded at; LOOP_TEST_SPEC overrides it), and hands every
# other call, unchanged, to the real binary that LOOP_TEST_REAL_BIN names. When LOOP_TEST_CALLS names
# a file, each call is appended to it as one line. The real binary may be built from a newer runtime
# than the fixtures: unless the loop names the node's spec itself (NATIVE_NODE_SPEC), the stand-in's
# spec is named, so the real binary accepts the fixtures' seeds (a no-op when it is that spec).
if [ -n "${LOOP_TEST_CALLS:-}" ]; then
  echo "$*" >> "$LOOP_TEST_CALLS"
fi
if [ "${1:-}" = version ]; then
  printf "{\"spec_name\":\"node-subtensor\",\"spec_version\":%s,\"impl_version\":0,\"transaction_version\":0}\n" "${LOOP_TEST_SPEC:-497}"
  exit 0
fi
if [ -z "${LOOP_TEST_REAL_BIN:-}" ]; then
  echo "loop_bin.sh: LOOP_TEST_REAL_BIN does not name the real binary" >&2
  exit 70
fi
NATIVE_NODE_SPEC=${NATIVE_NODE_SPEC:-${LOOP_TEST_SPEC:-497}}
export NATIVE_NODE_SPEC
exec "$LOOP_TEST_REAL_BIN" "$@"
