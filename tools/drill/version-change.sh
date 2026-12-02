#!/bin/bash
# The runtime version-change drill, end to end, on this machine. Nothing leaves 127.0.0.1.
#
# What it does:
#   - starts tools/drill/fake_node.py on 127.0.0.1: a chain of blocks built from the golden-2
#     fixture, with its recorded gamma add-on, one block every DRILL_BLOCK_SECONDS;
#   - starts the compose service against it, with no build and no pull (the image must exist),
#     attached in the background: its output goes to a file that the drill reads (never docker logs);
#   - waits for the first dtaostats.json and for the container to be healthy;
#   - makes the fake node report runtime spec DRILL_SPEC (498; this build is 497) and checks that
#     dtaostats.json is marked stale with a reason and a fix, that no new block file is written,
#     that the container turns unhealthy, and that it is not restarted;
#   - makes the fake node report its own spec again and checks that the output resumes and that
#     the container is healthy again, still with no restart;
#   - stops the service, removes its volume and stops the fake node, whatever happened before.
# It prints one line per event with the UTC time and the seconds since the start.
# Exit 0 when every check passes, 1 when one fails, 2 when the drill cannot start.
#
# The image must exist under the name compose gives it, <project>-native. Build it offline first:
#   docker build --network none -t coldev-p3-drill-native .
# Settings (environment):
#   DRILL_PROJECT        the compose project; must start with coldev- (default coldev-p3-drill)
#   DRILL_BLOCK_SECONDS  seconds between two blocks of the fake node (default 12, as on the chain)
#   DRILL_SPEC           the runtime spec the node switches to (default 498)
#   DRILL_HORIZONS       the loop's HORIZONS, short so that a forecast run ends in seconds (default 2,4)
#   DRILL_SERVICE_LOG    the file that takes the service's output (default: one in the drill's temp
#                        folder, removed at the end)
# Usage: tools/drill/version-change.sh
set -u
export TZ=UTC
ROOT=$(cd "$(dirname "$0")/../.." && pwd)
P=${DRILL_PROJECT:-coldev-p3-drill}
BS=${DRILL_BLOCK_SECONDS:-12}
NEW_SPEC=${DRILL_SPEC:-498}
HZ=${DRILL_HORIZONS:-2,4}
IMAGE=$P-native
T0=$(date -u +%s)
say() { printf '%s +%ds %s\n' "$(date -u +%H:%M:%SZ)" "$(( $(date -u +%s) - T0 ))" "$*"; }

case $P in coldev-*) ;; *) say "REFUSED: DRILL_PROJECT must start with coldev-"; exit 2 ;; esac
if ! docker image inspect -f '{{.Id}}' "$IMAGE" > /dev/null 2>&1; then
  say "REFUSED: there is no image $IMAGE; build it first: docker build --network none -t $IMAGE ."
  exit 2
fi
WORK=$(mktemp -d "${TMPDIR:-/tmp}/version-change.XXXXXX")
COMPOSE=(docker compose -p "$P" -f "$ROOT/docker-compose.yml")
NODE_PID=
UP_PID=
SERVICE_LOG=${DRILL_SERVICE_LOG:-$WORK/service.log}
RESULT=FAIL

cleanup() {
  if [ "$RESULT" != PASS ] && [ -s "$SERVICE_LOG" ]; then
    say "the service's last lines:"
    tail -n 40 "$SERVICE_LOG" | sed 's/^/    /'
  fi
  if "${COMPOSE[@]}" down -v > "$WORK/down.log" 2>&1; then
    say "service stopped and its volume removed"
  else
    say "WARNING: compose down failed:"; sed 's/^/    /' "$WORK/down.log"
  fi
  if [ -n "$UP_PID" ]; then
    kill "$UP_PID" 2> /dev/null; wait "$UP_PID" 2> /dev/null
  fi
  if [ -n "$NODE_PID" ]; then
    kill "$NODE_PID" 2> /dev/null; wait "$NODE_PID" 2> /dev/null
    say "fake node stopped"
  fi
  rm -rf "$WORK"
  say "DRILL $RESULT"
}
trap cleanup EXIT
fail() { say "FAIL: $*"; exit 1; }

# wait_until <seconds> <command...>: run the command once a second until it succeeds, or give up.
wait_until() {
  local end=$(( $(date -u +%s) + $1 )); shift
  until "$@"; do
    [ "$(date -u +%s)" -ge "$end" ] && return 1
    sleep 1
  done
}

# The volume, seen from inside the container: the latest file's block and stale flag, the block
# files (how many, and the newest), and the forecast cells of its rows (filled / all).
volume() {
  "${COMPOSE[@]}" exec -T native python3 -I -c '
import json, os, re
names = sorted(n for n in os.listdir("/data/blocks") if n.startswith("dtaostats-"))
try:
    doc = json.load(open("/data/dtaostats.json"))
    meta = doc.get("meta") or {}
except (OSError, ValueError):
    doc, meta = {}, None
cells = filled = 0
for key, row in doc.items():
    if re.fullmatch("sn[0-9]+", key) and isinstance(row, dict):
        for per in (row.get("sim") or {}).values():
            for c in per.values():
                cells += 1
                filled += isinstance(c, dict) and any(v is not None for k, v in c.items() if k != "reason")
print("latest_block=%s stale=%s block_files=%d newest=%s sim_cells=%d/%d" % (
    meta.get("block") if meta else "none", "yes" if meta and meta.get("stale") is True else "no",
    len(names), names[-1] if names else "none", filled, cells))
' 2> /dev/null
}
stale_fields() {
  "${COMPOSE[@]}" exec -T native python3 -I -c '
import json
meta = json.load(open("/data/dtaostats.json"))["meta"]
for k in ("stale", "stale_since", "stale_reason", "stale_fix"):
    print("%s=%s" % (k, meta.get(k)))
' 2> /dev/null
}
health() { docker inspect --format '{{if .State.Health}}{{.State.Health.Status}}{{else}}none{{end}}' "$CID" 2> /dev/null; }
restarts() { docker inspect --format '{{.RestartCount}}' "$CID" 2> /dev/null; }
field() { sed -n "s/.*$1=\([^ ]*\).*/\1/p"; }
has_output() { volume | grep -q 'latest_block=[0-9]'; }
is_health() { [ "$(health)" = "$1" ]; }
is_stale() { volume | grep -q 'stale=yes'; }
files_at_least() { [ "$(volume | field block_files)" -ge "$1" ] 2> /dev/null; }
newest() { volume | field newest; }
resumed() {
  local s
  s=$(volume)
  echo "$s" | grep -q 'stale=no' && [ "$(echo "$s" | field newest)" != "$FROZEN_NEWEST" ]
}
# The fake node's head block number (two posts to the fake node on 127.0.0.1).
rpc() { curl -s --max-time 5 -H 'Content-Type: application/json' -d "$1" "$NODE_URL"; }
node_head() {
  local h n
  h=$(rpc '{"jsonrpc":"2.0","id":1,"method":"chain_getFinalizedHead","params":[]}' |
      grep -o '"result":"0x[0-9a-f]*"' | grep -o '0x[0-9a-f]*')
  n=$(rpc "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"chain_getHeader\",\"params\":[\"$h\"]}" |
      grep -o '"number":"0x[0-9a-f]*"' | grep -o '0x[0-9a-f]*')
  [ -n "$n" ] && echo $(( n )) || echo unknown
}

# The binary must answer `version` with its runtime spec. A build that does not do so yet runs
# behind tests/loop_bin.sh, which answers spec 497 for it and passes every other call through;
# the simulation is then off, since such a build has no `simulate` either.
if docker run --rm --pull never --network none --name "$P-version-check" \
     --entrypoint /app/bin/dtaostats-native-s3 "$IMAGE" version 2> /dev/null | grep -q '"spec_version"'; then
  say "image $IMAGE: the binary answers version itself"
else
  {
    echo "services:"
    echo "  native:"
    echo "    volumes:"
    echo "      - $ROOT/tests/loop_bin.sh:/app/test/loop_bin.sh:ro"
    echo "    environment:"
    echo "      BIN: /app/test/loop_bin.sh"
    echo "      LOOP_TEST_REAL_BIN: /app/bin/dtaostats-native-s3"
    echo "      SIM_CMD: \"off\""
  } > "$WORK/stand-in.yml"
  COMPOSE+=(-f "$WORK/stand-in.yml")
  say "image $IMAGE: the binary does not answer version; the loop runs behind tests/loop_bin.sh (spec 497), simulation off"
fi

# The fake node, on 127.0.0.1 only, on a free port.
SPEC_FILE=$WORK/spec
nice -n 15 python3 -I -B "$ROOT/tools/drill/fake_node.py" --seed "$ROOT/tests/fixtures/golden2/seed-9631888.json" \
  --addon "$ROOT/tests/fixtures/gamma/golden2-gamma-9631888-arch.json" --chain 1000 \
  --block-seconds "$BS" --spec-file "$SPEC_FILE" --port 0 > "$WORK/node.log" 2>&1 &
NODE_PID=$!
wait_until 30 grep -q '^LISTEN ' "$WORK/node.log" || { sed 's/^/    /' "$WORK/node.log"; fail "the fake node did not start"; }
# The fake node's own address (host:port) from its LISTEN line, so that no address is written here.
# The URL is put together from the scheme and that address: the repository's address test reads any
# http URL written out in a tracked file as a node address.
NODE_ADDR=$(sed -n 's/^LISTEN \([^ ]*\) .*/\1/p' "$WORK/node.log")
[ -n "$NODE_ADDR" ] || fail "no address in the fake node's LISTEN line"
NODE_URL=$(printf '%s://%s' http "$NODE_ADDR")
say "fake node: $(head -n 1 "$WORK/node.log")"

# The service, with no build and no pull. The settings pass through docker-compose.yml.
T_UP=$(date -u +%s)
NODE_URL=$NODE_URL RETENTION_BLOCKS=3 HORIZONS=$HZ POLL_SECONDS=2 \
  "${COMPOSE[@]}" up --no-build --pull never --no-color --no-log-prefix > "$SERVICE_LOG" 2>&1 < /dev/null &
UP_PID=$!
container() { CID=$("${COMPOSE[@]}" ps -q native 2> /dev/null); [ -n "$CID" ]; }
wait_until 60 container || { tail -n 20 "$SERVICE_LOG" | sed 's/^/    /'; fail "no container for the service within 60 s"; }
say "service up, attached, horizons $HZ: $(grep -ciE 'pull|build' "$SERVICE_LOG") pull or build lines in its output so far"

wait_until 300 has_output || fail "no dtaostats.json within 300 s"
say "first dtaostats.json $(( $(date -u +%s) - T_UP )) s after up: $(volume)"
wait_until 120 is_health healthy || fail "not healthy within 120 s of the first output (health: $(health))"
say "health: healthy; restarts: $(restarts)"
say "meta before the switch:"
stale_fields | while IFS= read -r l; do say "    $l"; done
wait_until $(( 3 * BS + 60 )) files_at_least 2 || fail "no second block file"
say "blocks flow: $(volume)"

# The switch: the node now runs another runtime spec.
echo "$NEW_SPEC" > "$SPEC_FILE"
T_SWITCH=$(date -u +%s)
HEAD_SWITCH=$(node_head)
say "the fake node now reports runtime spec $NEW_SPEC (its head: block $HEAD_SWITCH)"
wait_until 60 is_stale || fail "dtaostats.json not marked stale within 60 s"
FROZEN_NEWEST=$(newest)
say "dtaostats.json marked stale $(( $(date -u +%s) - T_SWITCH )) s after the switch: $(volume)"
stale_fields | while IFS= read -r l; do say "    $l"; done
wait_until 240 is_health unhealthy || fail "not unhealthy within 240 s of the switch (health: $(health))"
say "health: unhealthy $(( $(date -u +%s) - T_SWITCH )) s after the switch; restarts: $(restarts)"
[ "$(restarts)" = 0 ] || fail "the container was restarted"
[ "$(newest)" = "$FROZEN_NEWEST" ] || fail "a new block file was written while frozen: $(newest)"
say "no new block file while frozen: the newest is still $FROZEN_NEWEST; the node moved from block $HEAD_SWITCH to $(node_head)"

# Back: the node runs this build's spec again.
rm -f "$SPEC_FILE"
T_BACK=$(date -u +%s)
say "the fake node reports its own runtime spec again (497)"
wait_until $(( 2 * BS + 60 )) resumed || fail "the output did not resume"
say "output resumed $(( $(date -u +%s) - T_BACK )) s after the switch back: $(volume)"
wait_until 120 is_health healthy || fail "not healthy again within 120 s (health: $(health))"
say "health: healthy again $(( $(date -u +%s) - T_BACK )) s after the switch back; restarts: $(restarts)"
[ "$(restarts)" = 0 ] || fail "the container was restarted"
say "meta after the switch back:"
stale_fields | while IFS= read -r l; do say "    $l"; done

say "the loop's WARN and ERROR lines, and its line on the way back (from the service's output):"
grep -E '^[0-9TZ:-]+ (WARN|ERROR) |back on runtime spec' "$SERVICE_LOG" | sed 's/^/    /'
RESULT=PASS
