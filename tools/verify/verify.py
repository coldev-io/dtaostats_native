"""Compare a replayed block with the chain's own record of it, on the 13 golden counters.

Usage: python3 -I -B tools/verify/verify.py [--spec <N>] <seed.json> <candidate.json> <child.json>

  --spec N        the runtime spec_version the replay binary was built for (tests/golden.sh reads
                  it from `<binary> version`); the seed must be of that spec. Without it, the spec
                  is the seed's own spec_version. Candidate and child must match the seed's.
  seed.json       raw chain storage at block B (the layout tools/fixture/record_seed.py writes)
  candidate.json  the counters after the replay stepped block B+1 (same layout, `step` output)
  child.json      the counters the chain recorded at block B+1 (same layout)

The emit set and the drained set are derived from the seed alone, by these rules, written from
the runtime source at spec 497 (pallets/subtensor/src at that spec). The spec is not fixed here:
when subtensor moves, tools/bump.sh lists the lines that name the old spec so a person checks
these rules against the new source.
  emit set   coinbase/subnet_emissions.rs get_subnets_to_emit_to over get_all_subnet_netuids:
             not root, NetworksAdded, FirstEmissionBlockNumber set, SubtokenEnabled, and
             NetworkRegistrationAllowed (an absent value means allowed);
  drained    coinbase/run_coinbase.rs drain_pending at B+1: the subnets whose epoch is due and
             gets one of the MaxEpochsPerBlock slots. Exactly these get LastMechansimStepBlock
             = B+1 and have their pending counters set to zero.

Each counter is compared as raw bytes. A value that is absent or zero on both sides is skipped:
absent or zero never counts as a match. Per item the output gives eligible / checked / equal /
skipped / different, and the last line is either
  PAIR B=<B> <n> of <N> subnets bit-equal on the 13 counters (emit set <N>, drained <D>)
or a DIFF line naming the first differences.

Exit codes: 0 every checked value is equal; 1 at least one value differs; 2 bad input (not
strict JSON: a duplicate key, NaN / Infinity, a byte order mark; blocks that are not B and B+1;
a header that does not match the seed; a missing key or a malformed value), and any other
failure to finish the check.

Standard library only, no network code. The output names items and netuids and prints counter
values; it never prints a storage key, an account id or an endpoint.
"""
import hashlib
import json
import math
import re
import sys

# The spec whose runtime source the emit and drain rules below were written from. Another spec is
# still checked, with one WARN line: a person compares these rules with that spec's source.
RULES_SPEC = 497

# The 13 counters, in output order: (item, value type, phase). The phase says where block_step
# (coinbase/block_step.rs) writes the item in block B+1, and so how it is compared:
#   gate       one global value with no netuid; always compared;
#   emission   written by the coinbase for each emit-set subnet; compared on the emit set;
#   pending    added to by the coinbase; where the subnet drains, the drain then empties them
#              (the gamma pending is allotted to its shares and keeps the rounding remainder);
#              compared on the emit set, drained subnets included;
#   price      the moving price, updated after the drain; compared on the emit set, drained
#              subnets included;
#   root_prop  updated after the drain from the pool, which the epoch payout of a drained
#              subnet has moved (the payout needs epoch inputs a seed does not hold); compared
#              on the emit set except at a drained subnet, where both values are printed as
#              report only and never counted.
GOLDEN = [
    ("SubnetTaoInEmission", "u64", "emission"),
    ("SubnetExcessTao", "u64", "emission"),
    ("SubnetAlphaInEmission", "u64", "emission"),
    ("SubnetAlphaOutEmission", "u64", "emission"),
    ("SubnetProtocolAlpha", "u64", "emission"),
    ("EmissionGateBar", "U64F64", "gate"),
    ("PendingGammaEmission", "u64", "pending"),
    ("PendingOwnerCut", "u64", "pending"),
    ("PendingRootAlphaDivs", "u64", "pending"),
    ("PendingServerEmission", "u64", "pending"),
    ("PendingValidatorEmission", "u64", "pending"),
    ("SubnetMovingPrice", "I96F32", "price"),
    ("RootProp", "U96F32", "root_prop"),
]
# Phases that are report only at a drained subnet; every other phase is compared there.
REPORT_WHEN_DRAINED = {"root_prop"}
# Byte size, fractional bits and signedness of each value type.
TYPES = {"u64": (8, 0, False), "U64F64": (16, 64, False), "U96F32": (16, 32, False),
         "I96F32": (16, 32, True)}

# Storage defaults at spec 497 (pallets/subtensor/src/lib.rs and the runtime's constants), used
# when the seed holds a key with a null value.
DEFAULT_TEMPO = 360
DEFAULT_MAX_EPOCHS_PER_BLOCK = 2

DIFF_LINES = 50  # difference lines printed before the final line
FIRST_NAMED = 5  # differences named on the DIFF line


class BadInput(Exception):
    """An input file that cannot be compared; exit code 2."""


# ---- storage keys: twox128(pallet) ++ twox128(item) [++ the hashed netuid] ----------------

P1, P2, P3, P4, P5 = (11400714785074694791, 14029467366897019727, 1609587929392839161,
                      9650029242287828579, 2870177450012600261)
MASK = (1 << 64) - 1


def _rotl(x, r):
    return ((x << r) | (x >> (64 - r))) & MASK


def _round(acc, value):
    return (_rotl((acc + value * P2) & MASK, 31) * P1) & MASK


def xxh64(data, seed):
    """xxHash64 of `data` with `seed`."""
    n, i = len(data), 0

    def word(j, size=8):
        return int.from_bytes(data[j:j + size], "little")

    if n >= 32:
        v = [(seed + P1 + P2) & MASK, (seed + P2) & MASK, seed, (seed - P1) & MASK]
        while i + 32 <= n:
            v = [_round(v[k], word(i + 8 * k)) for k in range(4)]
            i += 32
        h = (_rotl(v[0], 1) + _rotl(v[1], 7) + _rotl(v[2], 12) + _rotl(v[3], 18)) & MASK
        for x in v:
            h = ((h ^ _round(0, x)) * P1 + P4) & MASK
    else:
        h = (seed + P5) & MASK
    h = (h + n) & MASK
    while i + 8 <= n:
        h = (_rotl(h ^ _round(0, word(i)), 27) * P1 + P4) & MASK
        i += 8
    if i + 4 <= n:
        h = (_rotl(h ^ ((word(i, 4) * P1) & MASK), 23) * P2 + P3) & MASK
        i += 4
    while i < n:
        h = (_rotl(h ^ ((data[i] * P5) & MASK), 11) * P1) & MASK
        i += 1
    h ^= h >> 33
    h = (h * P2) & MASK
    h ^= h >> 29
    h = (h * P3) & MASK
    return h ^ (h >> 32)


def twox128(b):
    return xxh64(b, 0).to_bytes(8, "little") + xxh64(b, 1).to_bytes(8, "little")


# The known prefix of System.Account: a self-check of the hash before any key is built.
SYSTEM_ACCOUNT_PREFIX = "26aa394eea5630e07c48ae0c9558cef7b99d880ec681799c0cf30e8886371da9"


def key_hex(pallet, item, netuid=None):
    """Storage key of a plain value, or of an Identity-hashed map entry keyed by a u16 netuid
    (every map item this tool reads is one)."""
    k = twox128(pallet.encode()) + twox128(item.encode())
    if netuid is not None:
        k += netuid.to_bytes(2, "little")
    return "0x" + k.hex()


def sub_key(item, netuid=None):
    return key_hex("SubtensorModule", item, netuid)


def name_of(item, netuid):
    return item if netuid is None else f"{item}[{netuid}]"


# ---- strict input ---------------------------------------------------------------------------

HEADER_NAME = re.compile(r"[a-z_]{1,32}\Z")
HEX_VALUE = re.compile(r"0x(?:[0-9a-fA-F]{2})*\Z")


def load_strict(path, label):
    """Read one JSON object: UTF-8 without a byte order mark, no duplicate key, no NaN or
    Infinity, no number that overflows to infinity."""
    try:
        with open(path, "rb") as f:
            data = f.read()
    except OSError as e:
        raise BadInput(f"{label}: cannot read ({e.strerror})")
    if data.startswith(b"\xef\xbb\xbf"):
        raise BadInput(f"{label}: starts with a byte order mark")
    try:
        text = data.decode("utf-8")
    except UnicodeDecodeError:
        raise BadInput(f"{label}: not UTF-8")

    def pairs(items):
        obj = {}
        for k, v in items:
            if k in obj:
                # Header names are printed; any other key could carry an account id, so not.
                shown = repr(k) if HEADER_NAME.match(k) else "(a storage key, not shown)"
                raise BadInput(f"{label}: duplicate JSON key {shown}")
            obj[k] = v
        return obj

    def constant(name):
        raise BadInput(f"{label}: {name} is not a JSON number")

    def finite(s):
        x = float(s)
        if not math.isfinite(x):
            raise BadInput(f"{label}: a number overflows to infinity")
        return x

    try:
        doc = json.loads(text, object_pairs_hook=pairs, parse_constant=constant, parse_float=finite)
    except ValueError as e:
        if isinstance(e, json.JSONDecodeError):
            raise BadInput(f"{label}: not valid JSON (line {e.lineno} column {e.colno})")
        raise
    if not isinstance(doc, dict):
        raise BadInput(f"{label}: the top level is not an object")
    return doc, hashlib.sha256(data).hexdigest()[:12]


def need(doc, field, label):
    if field not in doc:
        raise BadInput(f"{label}: missing header key {field!r}")
    return doc[field]


def is_int(x):
    return isinstance(x, int) and not isinstance(x, bool)


def check_header(doc, label):
    """Fields every file must carry: status OK, an integer block, the netuid list and the kv map."""
    if need(doc, "status", label) != "OK":
        raise BadInput(f"{label}: status is not OK")
    block = need(doc, "block", label)
    if not is_int(block) or block < 0:
        raise BadInput(f"{label}: block is not a non-negative integer")
    spec = need(doc, "spec_version", label)
    if not is_int(spec):
        raise BadInput(f"{label}: spec_version is not an integer")
    netuids = need(doc, "netuids", label)
    if (not isinstance(netuids, list) or not all(is_int(n) and 0 <= n <= 0xFFFF for n in netuids)
            or len(set(netuids)) != len(netuids)):
        raise BadInput(f"{label}: netuids is not a list of distinct u16 values")
    if not isinstance(need(doc, "kv", label), dict):
        raise BadInput(f"{label}: kv is not an object")
    need(doc, "parent", label)


def raw_bytes(value, where):
    """A kv value: None for null, else the bytes of a 0x-hex string."""
    if value is None:
        return None
    if not isinstance(value, str) or not HEX_VALUE.match(value):
        raise BadInput(f"{where}: value is not 0x-hex or null")
    return bytes.fromhex(value[2:])


# ---- the emit set and the drained set, from the seed ----------------------------------------

class SeedReader:
    """Typed reads of the seed's raw values. Every key read must be in the seed's kv (a null
    value means the storage default); a missing key is bad input."""

    def __init__(self, seed):
        self.kv = seed["kv"]

    def raw(self, item, netuid=None):
        k = sub_key(item, netuid)
        if k not in self.kv:
            raise BadInput(f"seed: no key for SubtensorModule.{name_of(item, netuid)}")
        return raw_bytes(self.kv[k], f"seed SubtensorModule.{name_of(item, netuid)}")

    def flag(self, item, netuid, default):
        b = self.raw(item, netuid)
        if b is None:
            return default
        if b not in (b"\x00", b"\x01"):
            raise BadInput(f"seed: SubtensorModule.{name_of(item, netuid)} is not a bool")
        return b == b"\x01"

    def uint(self, item, netuid, size, default):
        b = self.raw(item, netuid)
        if b is None:
            return default
        if len(b) != size:
            raise BadInput(f"seed: SubtensorModule.{name_of(item, netuid)} is not {size} bytes")
        return int.from_bytes(b, "little")


def derive_sets(seed, b1):
    """Return (emit set, drained set) at block b1 = B+1, in chain order."""
    rd = SeedReader(seed)
    # get_all_subnet_netuids: NetworksAdded entries whose value is true, in storage order. The
    # key is the netuid's 2 little-endian bytes (Identity hasher), so storage order sorts by them.
    added = sorted((n for n in seed["netuids"] if rd.flag("NetworksAdded", n, False)),
                   key=lambda n: n.to_bytes(2, "little"))
    subnets = [n for n in added if n != 0]  # netuid 0 is root

    # get_subnets_to_emit_to.
    emit = []
    for n in subnets:
        first = rd.raw("FirstEmissionBlockNumber", n)  # an optional value: null means not set
        if first is not None and len(first) != 8:
            raise BadInput(f"seed: SubtensorModule.FirstEmissionBlockNumber[{n}] is not 8 bytes")
        if first is not None and rd.flag("SubtokenEnabled", n, False) \
                and rd.flag("NetworkRegistrationAllowed", n, True):
            emit.append(n)

    # drain_pending at b1 over every subnet (emit set or not).
    cap = rd.uint("MaxEpochsPerBlock", None, 1, DEFAULT_MAX_EPOCHS_PER_BLOCK)
    sched = {}
    for n in subnets:
        consensus = rd.uint("SubnetEpochConsensus", n, 1, 0)
        if consensus not in (0, 1):
            raise BadInput(f"seed: SubtensorModule.SubnetEpochConsensus[{n}] is not 0 (Yuma) or 1 (Null)")
        sched[n] = dict(tempo=rd.uint("Tempo", n, 2, DEFAULT_TEMPO),
                        pending=rd.uint("PendingEpochAt", n, 8, 0),
                        since=rd.uint("BlocksSinceLastStep", n, 8, 0),
                        last=rd.uint("LastEpochBlock", n, 8, 0),
                        null=consensus == 1)

    def due(s, since):
        """should_run_epoch_with_tempo, with BlocksSinceLastStep = since."""
        if s["tempo"] == 0:
            return False
        if s["pending"] > 0 and b1 >= s["pending"]:
            return True
        if since > s["tempo"]:
            return True
        return max(b1 - s["last"], 0) >= s["tempo"]

    # epoch_schedule_for_block: the first due Null-consensus subnet (seen with the seed's
    # BlocksSinceLastStep) takes the first slot, and the cap drops to at most 1.
    first_null = next((n for n in subnets if sched[n]["null"] and due(sched[n], sched[n]["since"])), None)
    order = subnets
    if first_null is not None:
        cap = min(cap, 1)
        order = [first_null] + [n for n in subnets if n != first_null]

    drained, ran = [], 0
    for n in order:
        s = sched[n]
        # BlocksSinceLastStep is advanced (capped at tempo + 1) before the due check.
        since = min(s["since"] + 1, s["tempo"] + 1)
        if not due(s, since):
            continue
        if ran >= cap:
            continue  # over the per-block cap: deferred to the next block, not drained
        # The epoch input check (no duplicate hotkey in Keys) reads Keys, which a seed does not
        # hold; with no Keys it passes, as it does in the replay of the same seed.
        ran += 1
        drained.append(n)
    return emit, drained


# ---- comparison ------------------------------------------------------------------------------

def decode(vtype, b):
    """(integer bits, printable value) of a counter value."""
    _, frac, signed = TYPES[vtype]
    bits = int.from_bytes(b, "little", signed=signed)
    if frac == 0:
        return bits, str(bits)
    return bits, f"{bits} bits (~{bits / (1 << frac):.12g})"


def counter_value(kv, key, label, item, netuid, vtype):
    """Raw bytes of one counter (None when null). A missing key or a wrong size is bad input."""
    if key not in kv:
        raise BadInput(f"{label}: no key for {name_of(item, netuid)}")
    b = raw_bytes(kv[key], f"{label} {name_of(item, netuid)}")
    if b is not None and len(b) != TYPES[vtype][0]:
        raise BadInput(f"{label}: {name_of(item, netuid)} is {len(b)} bytes, not {TYPES[vtype][0]} ({vtype})")
    return b


def is_default(b):
    return b is None or not any(b)


def show(vtype, b):
    return "absent" if b is None else decode(vtype, b)[1]


def run(seed_path, cand_path, child_path, spec=None):
    """spec: the runtime spec the replay binary was built for, or None to take the seed's own."""
    seed, seed_sha = load_strict(seed_path, "seed")
    cand, cand_sha = load_strict(cand_path, "candidate")
    child, child_sha = load_strict(child_path, "child")
    for doc, label in ((seed, "seed"), (cand, "candidate"), (child, "child")):
        check_header(doc, label)
    if key_hex("System", "Account")[2:] != SYSTEM_ACCOUNT_PREFIX:
        raise BadInput("internal: storage-key hash self-check failed")

    B = seed["block"]
    b1 = B + 1
    if spec is not None and seed["spec_version"] != spec:
        raise BadInput(f"seed: spec_version {seed['spec_version']}; the binary's runtime is spec {spec}")
    spec_from = "the binary" if spec is not None else "the seed"
    spec = seed["spec_version"]
    if spec != RULES_SPEC:
        print(f"WARN spec {spec}: the emit and drain rules here were written from the runtime source at "
              f"spec {RULES_SPEC}; check them against the source of spec {spec}")
    if not isinstance(seed.get("hash"), str):
        raise BadInput("seed: hash is not a string")
    for doc, label in ((cand, "candidate"), (child, "child")):
        if doc["block"] != b1:
            raise BadInput(f"{label}: block {doc['block']} is not B+1 = {b1} (seed block B = {B})")
        if doc["parent"] != seed["hash"]:
            raise BadInput(f"{label}: parent is not the seed's block hash")
        if doc["spec_version"] != seed["spec_version"]:
            raise BadInput(f"{label}: spec_version {doc['spec_version']} is not the seed's {seed['spec_version']}")
        if doc["netuids"] != seed["netuids"]:
            raise BadInput(f"{label}: netuids differ from the seed's")

    print(f"INPUT seed sha12={seed_sha} block={B} spec={seed['spec_version']} netuids={len(seed['netuids'])} keys={len(seed['kv'])}")
    print(f"INPUT candidate sha12={cand_sha} block={cand['block']} keys={len(cand['kv'])}")
    print(f"INPUT child sha12={child_sha} block={child['block']} keys={len(child['kv'])}")

    emit, drained = derive_sets(seed, b1)
    emit_s, drained_s = set(emit), set(drained)
    not_emit = [n for n in seed["netuids"] if n not in emit_s]
    print(f"SETS from the seed (spec {spec}, from {spec_from}): emit set {len(emit)}, not in it {not_emit}; "
          f"drained at B+1 {sorted(drained)}")

    rows, diffs, report_only, notes = [], [], [], []
    for item, vtype, phase in GOLDEN:
        r = dict(eligible=0, checked=0, equal=0, skipped=0, different=0, report=0)
        targets = [None] if phase == "gate" else list(seed["netuids"])
        for n in targets:
            key = sub_key(item, n)
            cv = counter_value(cand["kv"], key, "candidate", item, n, vtype)
            xv = counter_value(child["kv"], key, "child", item, n, vtype)
            r["eligible"] += 1
            if n is not None and n not in emit_s:
                r["skipped"] += 1
                continue
            if n in drained_s and phase in REPORT_WHEN_DRAINED:
                r["skipped"] += 1
                r["report"] += 1
                report_only.append((item, n, vtype, cv, xv))
                continue
            if is_default(cv) and is_default(xv):
                r["skipped"] += 1
                continue
            r["checked"] += 1
            if cv == xv:
                r["equal"] += 1
                if phase == "pending" and n in drained_s:
                    notes.append(f"NOTE {item} netuid={n}: drained at B+1 but not zero (equal on both sides)")
            else:
                r["different"] += 1
                diffs.append((item, n, vtype, cv, xv))
        rows.append((item, phase, r))

    print(f"{'ITEM':26s} {'PHASE':9s} {'eligible':>8s} {'checked':>7s} {'equal':>5s} {'skipped':>7s} {'different':>9s}")
    for item, phase, r in rows:
        extra = f"  report_only={r['report']}" if r["report"] else ""
        print(f"{item:26s} {phase:9s} {r['eligible']:8d} {r['checked']:7d} {r['equal']:5d} "
              f"{r['skipped']:7d} {r['different']:9d}{extra}")
    for item, n, vtype, cv, xv in report_only:
        same = "equal" if cv == xv else "different"
        print(f"REPORT_ONLY {item} netuid={n} ours={show(vtype, cv)} chain={show(vtype, xv)} ({vtype}; {same}; "
              f"not counted: drained at B+1, so the value follows the epoch payout)")
    for line in notes:
        print(line)

    # Optional cross-check: where both files carry LastMechansimStepBlock, the subnets that
    # drained at B+1 on each side, next to the set derived from the seed. Printed only.
    lm = [(n, sub_key("LastMechansimStepBlock", n)) for n in seed["netuids"]]
    sides = []
    for doc, label in ((cand, "candidate"), (child, "chain")):
        if all(k in doc["kv"] for _, k in lm):
            got = []
            for n, k in lm:
                b = raw_bytes(doc["kv"][k], f"{label} LastMechansimStepBlock[{n}]")
                if b is not None and len(b) == 8 and int.from_bytes(b, "little") == b1:
                    got.append(n)
            sides.append(f"{label} {got}")
    if sides:
        print(f"DRAINED_CROSSCHECK LastMechansimStepBlock == B+1: {'; '.join(sides)}; seed rules {sorted(drained)}")

    for item, n, vtype, cv, xv in diffs[:DIFF_LINES]:
        line = f"DIFFERENT {item} netuid={'-' if n is None else n} ours={show(vtype, cv)} chain={show(vtype, xv)}"
        if cv is not None and xv is not None:
            line += f" ours-chain={decode(vtype, cv)[0] - decode(vtype, xv)[0]}"
        print(line + f" ({vtype})")
    if len(diffs) > DIFF_LINES:
        print(f"... {len(diffs) - DIFF_LINES} more differences")

    gate_differs = any(n is None for _, n, _, _, _ in diffs)
    bad_netuids = {n for _, n, _, _, _ in diffs if n is not None}
    # A subnet is bit-equal when none of its 12 per-subnet counters differs and the global
    # EmissionGateBar is equal (the gate is one of every subnet's 13).
    ok = 0 if gate_differs else sum(1 for n in emit if n not in bad_netuids)
    tail = f"subnets bit-equal on the 13 counters (emit set {len(emit)}, drained {len(drained)})"
    if not diffs:
        print(f"PAIR B={B} {ok} of {len(emit)} {tail}")
        return 0
    named = ", ".join(name_of(item, n) for item, n, _, _, _ in diffs[:FIRST_NAMED])
    more = f" (+{len(diffs) - FIRST_NAMED} more)" if len(diffs) > FIRST_NAMED else ""
    print(f"DIFF B={B} {ok} of {len(emit)} {tail}; {len(diffs)} different: {named}{more}")
    return 1


def main(argv):
    args, spec = argv[1:], None
    if args[:1] == ["--spec"]:
        if len(args) < 2 or not re.fullmatch(r"[0-9]{1,9}", args[1]):
            print("verify.py: --spec needs the runtime's spec_version, a number", file=sys.stderr)
            return 2
        spec, args = int(args[1]), args[2:]
    if len(args) != 3:
        print("usage: verify.py [--spec <spec_version>] <seed.json> <candidate.json> <child.json>", file=sys.stderr)
        return 2
    try:
        return run(args[0], args[1], args[2], spec)
    except BadInput as e:
        print(f"BAD_INPUT {e}")
        return 2
    except Exception as e:  # any other failure to finish the check is not a result either
        tb = e.__traceback__
        while tb.tb_next:
            tb = tb.tb_next
        print(f"BAD_INPUT check did not finish: {type(e).__name__} at verify.py line {tb.tb_lineno}")
        return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv))
