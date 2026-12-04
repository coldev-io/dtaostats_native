#!/bin/bash
# Move this crate to a new subtensor release with one command.
#
# Usage: tools/bump.sh <subtensor-commit-sha> [--src <local subtensor clone>] [--offline]
#
# The steps run in order. The first failure stops the bump with one line
# "BUMP STOP at step <x>: <what to check>" and exit 1. A stop, or an interrupt, first puts
# Cargo.toml and Cargo.lock back byte for byte as they were before the bump, so a failed bump
# leaves the repository as it found it. Ctrl-C stops at once. A TERM sent to this shell alone
# waits until the running command (a cargo container can take minutes) ends, then stops. Once a
# stop has begun, a further Ctrl-C, TERM or HUP is ignored until both files are back. Once the
# BUMP_SUMMARY line is out, the bump has finished: a reader that quits after it does not undo it,
# and the rest of the summary goes to standard error.
#   a  Get subtensor's root Cargo.toml and Cargo.lock, the manifests of its vendored patch crates,
#      and the runtime and pallet sources, all at that commit. With --src they are read from the
#      local clone (git show / git archive); without it, that one commit is fetched from
#      subtensor's git repo (the URL our Cargo.toml uses), which needs the network.
#   b  Re-derive the storage decls from subtensor's sources at the new commit
#      (tools/bump/decls.py) and stop if any item we read changed its kind, hasher or key type,
#      or is gone. This runs before any file of ours is changed. Items whose pallet is not in
#      subtensor's tree (System, Balances, Scheduler: their source is in polkadot-sdk) cannot be
#      re-derived here; they are listed as UNCHECKED.
#   c  Rewrite our Cargo.toml (tools/bump/manifest.py): every subtensor rev becomes the new commit,
#      the polkadot-sdk fork URL and rev follow subtensor's own, and the [patch] tables are
#      regenerated from subtensor's. Which patch entries our graph uses comes from a trial: a
#      manifest with all of them, resolved by cargo against subtensor's Cargo.lock.
#   d  Regenerate Cargo.lock: start from subtensor's own Cargo.lock and let cargo prune it to our
#      graph (cargo fetch in the pinned rust image), so every crate we share with subtensor stays
#      at subtensor's version.
#   e  Build (cargo build --release --locked) and print the binary's runtime version. A version
#      that is not the spec_version of the runtime source at the new commit stops the bump, and so
#      does a `version` subcommand that fails or prints no spec_version. A binary whose usage
#      names no `version` subcommand (an older one) is noted and the check skipped.
#   f  Run the unit tests (cargo test) and tests/run.sh with the new binary, which also runs
#      tests/golden.sh. When the runtime's spec_version is not the newest one a golden pair was
#      recorded at, the golden suite is skipped. A pair of an older spec beside a pair of the new
#      spec still runs: tests/golden.sh replays it with NATIVE_NODE_SPEC=<its spec>.
#   g  When spec_version changed, print the one command that records and pins a new golden pair
#      on your own node (tools/bump/record-golden.sh). It is printed, never run.
#   h  Print a summary: old and new commit, what changed, and what is left for a person to do.
#
# Options:
#   --src <clone>  read subtensor from this local clone; a missing object fails with a clear
#                  line (GIT_NO_LAZY_FETCH=1), the clone is never fetched from
#   --offline      no network at all: needs --src; containers run with --network none, cargo
#                  runs offline from the cargo home, which is mounted read-only
# Environment:
#   BUMP_IMAGE        the rust image (default: the pinned digest below)
#   BUMP_CARGO_HOME   the host directory mounted as the container's cargo home
#                     (default: $CARGO_HOME, else ~/.cargo)
#   BUMP_LOCK         a lock file that the heavy jobs of this machine share. Every cargo run (the
#                     two resolves in steps c and d, the build and the unit tests) waits for it
#                     with flock, up to 3600 s, and its log starts with the seconds waited.
#                     Unset: ~/coldev/.heavy.lock when that file exists, else no lock.
#                     Empty (BUMP_LOCK=): no lock. A bump that already runs under the lock
#                     (flock <lock file> tools/bump.sh ...) finds the open file it inherited and
#                     does not wait for the lock a second time.
#   BUMP_CPUS, BUMP_MEM, BUMP_TIMEOUT   container limits (default 4 cores, 16g, 3600 s)
#   BUMP_DOCKER       the docker command (default docker; the tests put a stand-in here)
# Work files go to target/bump/<sha12>/ (ignored by git). The Cargo.toml and Cargo.lock from
# before the bump are kept there in before/. A later run to the same commit never overwrites
# before/: it keeps it when it equals our files, and stops when it does not (copy the files back
# from there, or remove that directory, then run again).
set -u -o pipefail
# Where this run's own output goes (the terminal, or whatever ran us), kept on two spare
# descriptors: a stop can come while a step's output is sent to its log. With standard output
# closed there is nothing to keep, and a later stop could not report or restore: stop now, before
# any change. (A closed standard error is not seen here, as bash takes descriptor 2 for the script
# file; a stop then still restores, and only error text is lost.)
exec {OUT_FD}>&1 {ERR_FD}>&2 || {
  echo "BUMP STOP at step a: the bump's standard output is closed; nothing was changed" >&2
  exit 2
}

ROOT=$(cd "$(dirname "$0")/.." && pwd)
HERE=$ROOT/tools/bump
IMAGE=${BUMP_IMAGE:-rust@sha256:948f9b08a66e7fe01b03a98ef1c7568292e07ec2e4fe90d88c07bb14563c84ff}
CHOME=${BUMP_CARGO_HOME:-${CARGO_HOME:-$HOME/.cargo}}
if [ -n "${BUMP_LOCK+set}" ]; then
  LOCKF=$BUMP_LOCK
elif [ -f "$HOME/coldev/.heavy.lock" ]; then
  LOCKF=$HOME/coldev/.heavy.lock
else
  LOCKF=""
fi
CPUS=${BUMP_CPUS:-4}
MEM=${BUMP_MEM:-16g}
TIMEOUT=${BUMP_TIMEOUT:-3600}
DOCKER=${BUMP_DOCKER:-docker}

usage() { echo "usage: tools/bump.sh <subtensor-commit-sha> [--src <local subtensor clone>] [--offline]" >&2; exit 2; }
SHA=""; SRC=""; OFFLINE=0
while [ $# -gt 0 ]; do
  case $1 in
    --src) [ $# -ge 2 ] || usage; SRC=$2; shift 2 ;;
    --offline) OFFLINE=1; shift ;;
    -*) usage ;;
    *) [ -z "$SHA" ] || usage; SHA=$1; shift ;;
  esac
done
[ -n "$SHA" ] || usage
[ "$OFFLINE" = 0 ] || [ -n "$SRC" ] || { echo "BUMP STOP at step a: --offline needs --src <local subtensor clone>"; exit 1; }
if [ -n "$SRC" ]; then
  SRC_ABS=$(cd "$SRC" 2>/dev/null && pwd) || { echo "BUMP STOP at step a: --src $SRC is not a directory"; exit 1; }
  SRC=$SRC_ABS
fi

STEP=a; CHANGED=0; WD=""
# Put Cargo.toml and Cargo.lock back from before/ once a step has changed them.
restore() {
  [ "$CHANGED" = 1 ] || return 0
  if cp "$WD/before/Cargo.toml" "$ROOT/Cargo.toml" && cp "$WD/before/Cargo.lock" "$ROOT/Cargo.lock" \
    && cmp -s "$WD/before/Cargo.toml" "$ROOT/Cargo.toml" && cmp -s "$WD/before/Cargo.lock" "$ROOT/Cargo.lock"; then
    CHANGED=0
    say "BUMP NOTE Cargo.toml and Cargo.lock are restored, byte-equal to before the bump (copies in $WD/before/)"
  else
    say "BUMP NOTE could not restore Cargo.toml and Cargo.lock: copy them back from $WD/before/" \
        "(git checkout -- Cargo.toml Cargo.lock also restores the committed ones)"
  fi
}
# say <words>: one line on standard output, or on standard error when standard output has no reader.
say() { printf '%s\n' "$*" 2>/dev/null || printf '%s\n' "$*" >&2; }
stop() {
  exec 1>&"$OUT_FD" 2>&"$ERR_FD"
  # Nothing stops the restore half way: a second Ctrl-C, TERM or HUP, or a reader that quits, is
  # ignored from here on (the cp and cmp of the restore start with them ignored too).
  trap '' INT TERM HUP PIPE
  say "BUMP STOP at step $STEP: $*"
  restore
  exit 1
}
trap 'stop "interrupted"' INT TERM HUP
# A reader of this output that quits (tools/bump.sh | head ...) leaves the next write with no reader:
# stop there and restore, instead of dying of SIGPIPE half way. A trap, not an ignore, so that the
# commands started here keep the default.
trap 'stop "its output has no reader any more (the command reading it quit)"' PIPE
# Python with no network where the kernel allows it (a new network namespace with no route).
if unshare -rn true 2>/dev/null; then NONET="unshare -rn"; else NONET=""; fi
py() { $NONET python3 -I -B "$@"; }
# Reads of subtensor's clone never fetch a missing object.
sgit() { GIT_NO_LAZY_FETCH=1 $SGIT_NONET git -C "$SRC" "$@"; }
SGIT_NONET=""; [ "$OFFLINE" = 1 ] && SGIT_NONET=$NONET
sha12() { sha256sum "$1" | cut -c1-12; }
# why <log> <pattern>: the first line of a log that matches (extended regex, any case), else its
# last line; a lock that gave no turn is named first.
why() {
  local m=""
  m=$(grep -m 1 '^LOCK_TIMEOUT ' "$1" 2>/dev/null) \
    || m=$(grep -m 1 -i -E "$2" "$1" 2>/dev/null) \
    || m=$(last "$1")
  printf '%s' "$m"
}
# last <log>: the last line of a log that is not blank, else a note that it is empty, so that a
# stop line never ends in ": ".
last() {
  local m
  m=$(grep -v -e '^LOCK_WAIT_S ' -e '^[[:space:]]*$' "$1" 2>/dev/null | tail -n 1)
  printf '%s' "${m:-its log is empty}"
}
# waited <log>: the seconds a container waited for the lock, from the first line of its log.
waited() {
  local s; s=$(sed -n 's/^LOCK_WAIT_S //p' "$1" 2>/dev/null | head -n 1)
  if [ -n "$s" ]; then echo "lock wait ${s}s"; else echo "no lock"; fi
}
# The user and group the container runs as: our own, also inside unshare -r (where id says 0).
host_ids() {
  local u g a b c
  u=$(id -u); g=$(id -g)
  if [ "$u" = 0 ] && read -r a b c < /proc/self/uid_map && [ "$a" = 0 ] && [ "$c" = 1 ]; then
    u=$b; read -r a b c < /proc/self/gid_map; g=$b
  fi
  echo "$u:$g"
}
IDS=$(host_ids)
# held_lock <file>: true when this process inherited an open file on <file> that holds its lock
# (flock on the same open file succeeds at once), as under `flock <file> tools/bump.sh ...`.
held_lock() {
  local t f
  t=$(readlink -f "$1") || return 1
  for f in /proc/$$/fd/*; do
    [ "$(readlink "$f" 2>/dev/null)" = "$t" ] && flock -n "${f##*/}" 2>/dev/null && return 0
  done
  return 1
}
LOCK_NOTE="none"
if [ -n "$LOCKF" ]; then
  if held_lock "$LOCKF"; then
    LOCK_NOTE="$LOCKF, held by the caller already"
    echo "BUMP NOTE this bump runs under $LOCKF already; its cargo runs do not wait for it again"
    LOCKF=""
  else
    LOCK_NOTE=$LOCKF
  fi
fi
# container <tag> <dir under the repo> <command...>: one cargo command in the pinned image, under
# the lock when there is one.
container() {
  local tag=$1 dir=$2 rc; shift 2
  local args=(run --rm --name "coldev-p3-bump-$tag-$$" --cpus "$CPUS" --memory "$MEM" --memory-swap "$MEM"
    --user "$IDS" -e HOME=/tmp -e CARGO_HOME=/cargo -e CARGO_TARGET_DIR=/work/target
    -e "CARGO_BUILD_JOBS=${CPUS%.*}" -e SKIP_WASM_BUILD=1)
  if [ "$OFFLINE" = 1 ]; then
    args+=(--network none -e CARGO_NET_OFFLINE=true -v "$CHOME:/cargo:ro")
  else
    args+=(-e CARGO_NET_GIT_FETCH_WITH_CLI=true -v "$CHOME:/cargo")
  fi
  args+=(-v "$ROOT:/work" -w "/work/$dir" "$IMAGE" timeout "$TIMEOUT" nice -n 19 ionice -c3 "$@")
  if [ -n "$LOCKF" ]; then
    # The first output line says how long the lock was waited for; no turn within 3600 s is exit 75.
    flock -E 75 -w 3600 "$LOCKF" bash -c 'echo "LOCK_WAIT_S $(( $(date -u +%s) - $1 ))"; shift; exec "$@"' _ "$(date -u +%s)" \
      nice -n 19 ionice -c3 "$DOCKER" "${args[@]}"
    rc=$?
    [ "$rc" != 75 ] || echo "LOCK_TIMEOUT no turn on the lock $LOCKF within 3600 s"
    return "$rc"
  fi
  nice -n 19 ionice -c3 "$DOCKER" "${args[@]}"
}
T_START=$(date -u +%s); T_STEP=$T_START; SECS=""; WAITS=""
done_step() {
  local now; now=$(date -u +%s)
  SECS="$SECS $STEP=$((now - T_STEP))"
  echo "STEP $STEP ok $((now - T_STEP))s: $*"
  T_STEP=$now
}

CHOME=$(cd "$CHOME" 2>/dev/null && pwd) \
  || { echo "BUMP STOP at step a: the cargo home is not a directory (set BUMP_CARGO_HOME)"; exit 1; }
cd "$ROOT" || exit 2
NAME=$(sed -n 's/^name = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)
ST_URL=$(sed -n 's/^node-subtensor-runtime = {.*git = "\([^"]*\)".*/\1/p' Cargo.toml)
OLD=$(sed -n 's/^node-subtensor-runtime = {.*rev = "\([0-9a-f]*\)".*/\1/p' Cargo.toml)
[ -n "$NAME" ] && [ -n "$ST_URL" ] && [ -n "$OLD" ] \
  || { echo "BUMP STOP at step a: Cargo.toml has no package name or no node-subtensor-runtime git rev"; exit 1; }

# ---- a: subtensor's files at the new commit --------------------------------------------------
echo "BUMP start $(date -u +%FT%TZ) $OLD -> $SHA ($([ "$OFFLINE" = 1 ] && echo offline || echo online); lock: $LOCK_NOTE)"
if [ -n "$SRC" ]; then
  [ -d "$SRC" ] || stop "--src $SRC is not a directory"
  FULL=$(sgit rev-parse --verify --quiet "$SHA^{commit}") || stop "commit $SHA is not in $SRC; fetch it there first"
  [ "$FULL" = "$SHA" ] || [ "${#SHA}" -lt 40 ] || stop "$SHA resolves to $FULL in $SRC"
  SHA=$FULL
else
  printf '%s' "$SHA" | grep -Eq '^[0-9a-f]{40}$' || stop "without --src the commit must be given in full (40 hex)"
fi
WD=$ROOT/target/bump/${SHA:0:12}
# before/ is never overwritten: an earlier run's copies are kept when they equal our files now.
if [ -d "$WD/before" ]; then
  cmp -s "$WD/before/Cargo.toml" Cargo.toml && cmp -s "$WD/before/Cargo.lock" Cargo.lock \
    || stop "$WD/before/ holds the Cargo.toml and Cargo.lock from an earlier bump to this commit, and ours differ from them. After a bump to this commit that finished, that is expected and nothing is left to do (remove $WD to run it again). Otherwise copy those files back, or remove $WD, then run again; before/ is never overwritten"
  echo "BUMP NOTE kept $WD/before/ from an earlier run (it equals our Cargo.toml and Cargo.lock)"
fi
for x in "$WD"/*; do
  [ "$x" = "$WD/before" ] || rm -rf "$x" || stop "cannot clear $x"
done
mkdir -p "$WD/before" "$WD/tree" "$WD/vendor" "$WD/trial/src" || stop "cannot make $WD"
if [ ! -f "$WD/before/Cargo.toml" ]; then
  cp Cargo.toml Cargo.lock "$WD/before/" || stop "cannot copy Cargo.toml / Cargo.lock to $WD/before"
fi
if [ -z "$SRC" ]; then
  SRC=$WD/subtensor
  git init -q "$SRC" && git -C "$SRC" remote add origin "$ST_URL" \
    && git -C "$SRC" fetch -q --depth 1 origin "$SHA" \
    || stop "could not fetch commit $SHA from $ST_URL (network needed without --src)"
fi
sgit show "$SHA:Cargo.toml" > "$WD/subtensor-Cargo.toml" || stop "cannot read Cargo.toml at $SHA from $SRC"
sgit show "$SHA:Cargo.lock" > "$WD/subtensor-Cargo.lock" || stop "cannot read Cargo.lock at $SHA from $SRC"
py "$HERE/manifest.py" vendor-paths --upstream "$WD/subtensor-Cargo.toml" > "$WD/vendor-paths.log" 2>&1 \
  || stop "cannot list the vendored patch crates of subtensor's Cargo.toml: $(last "$WD/vendor-paths.log")"
while IFS= read -r p; do
  mkdir -p "$WD/vendor/$p" && sgit show "$SHA:$p/Cargo.toml" > "$WD/vendor/$p/Cargo.toml" \
    || stop "cannot read $p/Cargo.toml at $SHA from $SRC"
done < "$WD/vendor-paths.log"
TREE_PATHS="pallets/subtensor/src pallets/swap/src pallets/alpha-assets/src pallets/shield/src runtime/src/lib.rs"
# shellcheck disable=SC2086
sgit archive "$SHA" $TREE_PATHS | tar -x -C "$WD/tree" || stop "cannot read $TREE_PATHS at $SHA from $SRC"
NEW_SPEC=$(sed -n 's/^[[:space:]]*spec_version:[[:space:]]*\([0-9_]*\),.*/\1/p' "$WD/tree/runtime/src/lib.rs" | head -n 1 | tr -d _)
[ -n "$NEW_SPEC" ] || stop "no spec_version in runtime/src/lib.rs at $SHA"
PAIR_SPEC=$(for f in tests/fixtures/*/seed-*.json; do
  grep -o '"spec_version": *[0-9]*' "$f" | head -n 1 | grep -o '[0-9]*$'; done | sort -u | tr '\n' ' ' | sed 's/ $//')
# The newest of them decides whether the spec changed: a pair of an older spec beside it is replayed
# with NATIVE_NODE_SPEC by tests/golden.sh.
# shellcheck disable=SC2086
PAIR_TOP=$(printf '%s\n' $PAIR_SPEC | sort -n | tail -n 1)
done_step "subtensor ${SHA:0:12}: Cargo.toml $(sha12 "$WD/subtensor-Cargo.toml"), Cargo.lock $(sha12 "$WD/subtensor-Cargo.lock"), spec_version $NEW_SPEC (golden pairs at ${PAIR_SPEC:-none})"

# ---- b: storage decls, before any file of ours changes -------------------------------------------
STEP=b
DECLS_FILES=$(ls tests/fixtures/*/decls.txt tests/fixtures/*/decls-counters.txt tools/fixture/seed-items.txt tools/fixture/counter-items.txt 2>/dev/null)
[ -n "$DECLS_FILES" ] || stop "no decls or items files found"
# shellcheck disable=SC2086
py "$HERE/decls.py" --tree "$WD/tree" --out-dir "$WD/decls" $DECLS_FILES > "$WD/decls.log" 2>&1
rc=$?
grep -v '^DECLS_FILE ' "$WD/decls.log"
DECLS_SUMMARY=$(grep '^DECLS_SUMMARY' "$WD/decls.log")
case $rc in
  0) [ -n "$DECLS_SUMMARY" ] || stop "the declarations check gave no summary line (see $WD/decls.log)" ;;
  1) [ -n "$DECLS_SUMMARY" ] || stop "the declarations check failed before its result (exit 1): $(last "$WD/decls.log")"
     stop "storage declarations changed (lines above); the items and decls files and the golden pairs must be checked by hand before this release is used" ;;
  *) stop "the declarations check could not finish (exit $rc): it could not read an input, or its parser met a source shape it does not know; check the declarations by hand: $(last "$WD/decls.log")" ;;
esac
DECLS_EQUAL=$(grep -c '^DECLS_FILE .* byte-equal$' "$WD/decls.log")
DECLS_N=$(grep -c '^DECLS_FILE ' "$WD/decls.log")
UNCHECKED=$(grep '^DECLS UNCHECKED ' "$WD/decls.log" | cut -d' ' -f3 | sort -u | tr '\n' ' ' | sed 's/ $//')
UNCHECKED_N=$(grep -c '^DECLS UNCHECKED ' "$WD/decls.log")
DECLS_DIR=$(printf '%s\n' $DECLS_FILES | grep -m 1 '/decls\.txt$')
DECLS_DIR=target/bump/${SHA:0:12}/decls/${DECLS_DIR%/decls.txt}
done_step "${DECLS_SUMMARY#DECLS_SUMMARY }; re-derived files byte-equal to ours: $DECLS_EQUAL of $DECLS_N (in $WD/decls)"

# ---- c: our Cargo.toml -------------------------------------------------------------------------
STEP=c
py "$HERE/manifest.py" trial --ours Cargo.toml --upstream "$WD/subtensor-Cargo.toml" --sha "$SHA" \
  --vendor "$WD/vendor" --out "$WD/trial/Cargo.toml" > "$WD/trial-manifest.log" 2>&1 || stop "the trial manifest could not be written: $(last "$WD/trial-manifest.log")"
printf 'fn main() {}\n' > "$WD/trial/src/main.rs"
cp "$WD/subtensor-Cargo.lock" "$WD/trial/Cargo.lock"
container trial "target/bump/${SHA:0:12}/trial" cargo fetch > "$WD/trial-fetch.log" 2>&1 \
  || stop "the trial resolve failed, see $WD/trial-fetch.log: $(why "$WD/trial-fetch.log" 'error')"
WAITS="$WAITS c=$(waited "$WD/trial-fetch.log")"
py "$HERE/manifest.py" final --ours Cargo.toml --upstream "$WD/subtensor-Cargo.toml" --sha "$SHA" \
  --vendor "$WD/vendor" --unused-from "$WD/trial/Cargo.lock" --out "$WD/Cargo.toml.new" > "$WD/manifest.log" 2>&1 \
  || stop "the new Cargo.toml could not be written: $(last "$WD/manifest.log")"
grep -v '^DEP ' "$WD/manifest.log"
CHANGED=1
cp "$WD/Cargo.toml.new" Cargo.toml || stop "cannot write Cargo.toml"
TOML_LINES=$(diff "$WD/before/Cargo.toml" Cargo.toml | grep -c '^[<>]')
done_step "Cargo.toml $(sha12 "$WD/before/Cargo.toml") -> $(sha12 Cargo.toml), $TOML_LINES lines changed ($(waited "$WD/trial-fetch.log"))"

# ---- d: Cargo.lock -----------------------------------------------------------------------------
STEP=d
cp "$WD/subtensor-Cargo.lock" Cargo.lock || stop "cannot write Cargo.lock"
container lock . cargo fetch > "$WD/lock-fetch.log" 2>&1 \
  || stop "cargo could not resolve the new manifest, see $WD/lock-fetch.log: $(why "$WD/lock-fetch.log" 'error')"
WAITS="$WAITS d=$(waited "$WD/lock-fetch.log")"
py "$HERE/manifest.py" unused Cargo.lock > "$WD/lock-unused.log" 2>&1 \
  || stop "the new Cargo.lock still lists unused patch entries: $(grep -c '^UNUSED ' "$WD/lock-unused.log") (see $WD/lock-unused.log)"
py "$HERE/manifest.py" lockdiff "$WD/before/Cargo.lock" Cargo.lock > "$WD/lockdiff.log" 2>&1 \
  || stop "cannot compare the old and new Cargo.lock: $(last "$WD/lockdiff.log")"
LOCKDIFF=$(head -n 1 "$WD/lockdiff.log")
cat "$WD/lockdiff.log"
done_step "Cargo.lock $(sha12 "$WD/before/Cargo.lock") -> $(sha12 Cargo.lock) ($LOCKDIFF; $(waited "$WD/lock-fetch.log"))"

# ---- e: build ------------------------------------------------------------------------------------
STEP=e
OFF=(); [ "$OFFLINE" = 1 ] && OFF=(--offline)
container build . cargo build --release --locked "${OFF[@]}" > "$WD/build.log" 2>&1 \
  || stop "the build failed, see $WD/build.log: $(why "$WD/build.log" '^error')"
WAITS="$WAITS e=$(waited "$WD/build.log")"
BIN=$ROOT/target/release/$NAME
[ -x "$BIN" ] || stop "no binary at $BIN"
# The whole output of `version` is read first and line 1 taken from it (no pipe that could break).
VOUT=$($NONET "$BIN" version 2> "$WD/version.err"); vrc=$?
VERSION=${VOUT%%$'\n'*}
SPEC_RE='"spec_version": *([0-9]+)'
if [ "$vrc" != 0 ]; then
  # An older binary prints its usage, which names no version subcommand; anything else is a failure.
  if [ -z "$VOUT" ] && grep -q '^usage:' "$WD/version.err" && ! grep -qw version "$WD/version.err"; then
    VERSION="absent (the binary has no version subcommand; skipped)"
  else
    stop "the binary's version subcommand failed (exit $vrc): $(last "$WD/version.err")"
  fi
elif [[ $VERSION =~ $SPEC_RE ]]; then
  BIN_SPEC=${BASH_REMATCH[1]}
  [ "$BIN_SPEC" = "$NEW_SPEC" ] \
    || stop "the binary's runtime is spec_version $BIN_SPEC, but runtime/src/lib.rs at ${SHA:0:12} says $NEW_SPEC"
else
  stop "the binary's version subcommand printed no spec_version on its first line: ${VERSION:-an empty line}"
fi
echo "VERSION $VERSION"
done_step "built $NAME ($(waited "$WD/build.log")), binary sha12 $(sha12 "$BIN") ($(grep -m 1 'Finished' "$WD/build.log" | sed 's/^ *//'))"

# ---- f: tests ------------------------------------------------------------------------------------
STEP=f
container test . cargo test --release --locked "${OFF[@]}" > "$WD/unit.log" 2>&1 \
  || stop "the unit tests failed, see $WD/unit.log: $(why "$WD/unit.log" 'test result|^error')"
WAITS="$WAITS f=$(waited "$WD/unit.log")"
UNIT=$(grep 'test result' "$WD/unit.log" | head -n 1 | sed 's/^ *//')
echo "UNIT $UNIT"
if [ "$PAIR_TOP" = "$NEW_SPEC" ]; then
  sh tests/run.sh "$BIN" > "$WD/run.log" 2>&1; rc=$?
  GOLDEN="run with the new binary"
else
  sh tests/run.sh > "$WD/run.log" 2>&1; rc=$?
  GOLDEN="skipped: the newest pair was recorded at spec ${PAIR_TOP:-none}, the new runtime is spec $NEW_SPEC"
fi
cat "$WD/run.log"
[ "$rc" = 0 ] || stop "tests/run.sh failed (lines above; log in $WD/run.log)"
RUN=$(grep '^RUN_SUMMARY' "$WD/run.log")
done_step "unit tests ($(waited "$WD/unit.log")) and tests/run.sh pass; golden $GOLDEN"

# ---- g: a new golden pair ------------------------------------------------------------------------
STEP=g
LEFT=""
if [ "$PAIR_TOP" != "$NEW_SPEC" ]; then
  echo "SPEC_CHANGED spec_version ${PAIR_TOP:-none} -> $NEW_SPEC: the golden pairs no longer apply."
  echo "These lines name the old spec and must be reviewed first (the replay's runtime-version check,"
  echo "and verify.py's emit and drain rules, which were written for that spec):"
  for s in $PAIR_SPEC; do
    grep -n -w "$s" src/*.rs tools/verify/verify.py tools/fixture/*.txt 2>/dev/null | cut -c1-160 | sed 's/^/  /'
  done
  echo "Then record and pin a new golden pair on your own node (two blocks of light reads, B and B+1),"
  echo "with the decls files this bump re-derived from the new sources:"
  echo "RECORD tools/bump/record-golden.sh --url <your-node-url> --block <a block of spec $NEW_SPEC> --bin target/release/$NAME --decls-from $DECLS_DIR"
  LEFT="review the spec $PAIR_SPEC lines above, then run the RECORD command; tests/golden.sh replays an old pair with NATIVE_NODE_SPEC=<its spec>: remove a pair this runtime no longer reproduces"
  done_step "printed the record command (not run)"
else
  done_step "skipped: spec_version unchanged ($NEW_SPEC), the golden pairs still apply"
fi

# ---- h: summary ----------------------------------------------------------------------------------
STEP=h
done_step "summary"
echo "BUMP_SUMMARY subtensor ${OLD:0:12} -> ${SHA:0:12}, spec_version ${PAIR_TOP:-none} -> $NEW_SPEC"
# The bump has finished. A reader that quits after the line above saw a finished bump, so a later
# write with no reader must not undo it: no SIGPIPE from here on, and say puts such a line on
# standard error instead.
trap '' PIPE
say "  Cargo.toml  $(sha12 "$WD/before/Cargo.toml") -> $(sha12 Cargo.toml), $TOML_LINES lines changed"
say "  Cargo.lock  $(sha12 "$WD/before/Cargo.lock") -> $(sha12 Cargo.lock), ${LOCKDIFF#LOCKDIFF }"
say "  decls       ${DECLS_SUMMARY#DECLS_SUMMARY }; files byte-equal $DECLS_EQUAL of $DECLS_N"
say "  unchecked   $UNCHECKED_N lines not re-derived (their pallets' source is not in subtensor's tree): ${UNCHECKED:-none}"
say "  build       ok, $NAME sha12 $(sha12 "$BIN"); version: $VERSION"
say "  tests       unit: $UNIT; ${RUN:-no RUN_SUMMARY}; golden $GOLDEN"
say "  lock        $LOCK_NOTE;$WAITS"
say "  seconds    $SECS total=$(( $(date -u +%s) - T_START ))"
if [ "$TOML_LINES" = 0 ] && cmp -s "$WD/before/Cargo.lock" Cargo.lock; then
  say "  left        nothing: Cargo.toml and Cargo.lock are unchanged${LEFT:+; $LEFT}"
else
  CHECK=""
  [ "$UNCHECKED_N" = 0 ] || CHECK="; check the $UNCHECKED_N UNCHECKED lines by hand against the new polkadot-sdk revision"
  say "  left        review git diff Cargo.toml Cargo.lock and commit them$CHECK${LEFT:+; $LEFT}"
fi
exit 0
