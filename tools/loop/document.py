"""The per-block JSON: its rows and groups, its meta, and the atomic writes of its two files.

Layout (keys in this order; groups and meta in a fixed order too, so the bytes are deterministic):
  time            when the file was written (seconds since 1970, UTC)
  block           block number H
  sn<netuid>      one row per started non-root subnet, in ascending price (then netuid), as today:
                    today's 15 keys first, in today's order, as the modelling choices count them
                      (legacy.py; config.CHOICES);
                    observed: the Python program's observed keys at H, in its order (legacy.py);
                      the ones this build does not compute are null with their reason; gate and
                      gate_bits only where that program writes them (legacy.demand_shares);
                    drain_note: the note on a subnet whose epoch consensus is Null, else null;
                    next: the 12 per-subnet counters of H+1 from the replay, raw decimal strings;
                    sim: <scenario>.<horizon> from the newest simulation result, when there is one
                      and it is not stale; every row carries the same run, or no row does.
  emission_gate_bar ... totals   the Python program's top-level keys at H, in its order (top_at_h)
  next            the global counter of H+1 from the replay: EmissionGateBar (raw bits as a string)
  meta            how the file was made (build_meta), the choices of the run in meta.choices.
The same bytes go to blocks/dtaostats-<block>.json and to dtaostats.json.
"""
import csv
import hashlib
import io
import json
import os
import re
import sys
import tempfile
import time

_HERE = os.path.dirname(os.path.abspath(__file__))
for _p in (_HERE, os.path.join(os.path.dirname(_HERE), "verify")):
    if _p not in sys.path:
        sys.path.insert(0, _p)
import legacy  # noqa: E402
import seeder  # noqa: E402
import verify  # noqa: E402  (the decoder of the 13 counters)

SUB = "SubtensorModule"
# The row key for a Null-consensus subnet, kept in this one constant: its name may still change.
DRAIN_NOTE_KEY = "drain_note"
DRAIN_NOTE = "null consensus: if no UID holds stake, this drain goes to miners, not validators"
# Why drain_note is null on a row (the Python program writes null there too).
NO_DRAIN_NOTE = "the subnet's epoch consensus at H (SubtensorModule.SubnetEpochConsensus) is Yuma, not Null"
SIM_STALE_BLOCKS = 21_600  # rows drop a simulation older than this (3 days of blocks)
# meta.alpha_held_source by ALPHA_HELD, in the Python program's words.
ALPHA_HELD_SOURCE = {
    "site": "TotalAlphaStaked + SubnetProtocolAlpha: the alpha staked on the subnet plus the protocol's alpha, "
            "as the site counts it",
    "unburned": "SubnetAlphaOut - AlphaAssets.AlphaBurned: the subnet's outstanding alpha less the burned-alpha "
                "counter",
}
# meta.sell_scenario: the fixed object of the shared schema, in the Python program's words. This program does
# not run every scenario it names (its forecast has no scenario without a sale), so meta.model_pending always
# lists sell_scenario, and yield_4wpct while some row has it null.
SELL_SCENARIO = {"yield_4wpct": "root_miner", "new_default": "none"}
NOT_REACHED = "not reached yet"
# The forecast (SIM_CMD empty, forecast.py): the simulate scenario -> the forecast name, in the forecast's
# order, and the yield after the price change that each one's last horizon gains (the shared format).
FORECAST_NAMES = {"root": "miners_hold", "root-miner": "miners_sell"}
FORECAST_ORDER = ("miners_hold", "miners_sell")
FORECAST_YIELD = {"miners_hold": "net_yield_pct", "miners_sell": "est_yield_pct"}
# The legacy yield_4wpct (the site's est_yield_per_4week%) is read from the row's forecast cell at 4 weeks.
FOUR_WEEKS = "201600"
NO_OBSERVED_4W = "the row's observed 4-week yield (observed.yield_per_4week) is null, so this yield is too"
CSV_LATEST = "dtaostats.csv"
METER_MISMATCHES = 5
BLOCK_FILE = re.compile(r"dtaostats-(\d+)\.json\Z")
LATEST = "dtaostats.json"
BLOCKS_DIR = "blocks"

# The Python program's meta keys, in its order; then the keys it adds for simulations.
# The chain's value of a key that is absent from storage, where it is not zero.
SWAP_BALANCER_DEFAULT = 5 * 10**17  # Swap.SwapBalancer: the default balancer, half of 10^18 parts
FEE_RATE_DEFAULT = 33  # Swap.FeeRate: the default fee rate, in parts of 65535
EMISSION_BAR_RANK_DEFAULT = 32  # SubtensorModule.EmissionBarRank
FRAC64 = 1 << 64  # U64F64 fraction bits
# The Python program's top-level keys between the rows and next, in its order.
TOP_KEYS = ("emission_gate_bar", "emission_gate_bar_bits", "emission_bar_rank", "block_emission",
            "block_emission_rao", "dereg_next", "totals")
# dereg_next is null when the runtime API answers that no subnet would be deregistered.
NO_DEREG = "the runtime API (SubnetInfoRuntimeApi_get_subnet_to_prune) names no subnet to deregister at H"
# The Python program's meta keys this program writes, in that program's order (its forecast's sim_labels and
# its settings are not written here), then choices.
META_ORDER = ("block", "hash", "time", "spec_version", "calls", "requests", "bytes_up", "bytes_down",
              "http_seconds", "wall_seconds", "sim_s", "horizons", "sim_block", "sim_age_blocks", "step",
              "sell_scenario", "oracle", "version", "labels", "not_started", "model_pending", "rejected_lots",
              "alpha_held_source", "selfcheck", "choices")
NO_SIM = "no simulation result is carried (meta.model_pending lists sim)"
NO_REPLAY = "no replay ran for this file"
META_NULL_REASONS = {
    "time": "Timestamp.Now is absent at H",
    "step": "no forecast result is carried (meta.forecast is null)",
    "labels": "the group labels do not fit: next here is the state of H+1 after any epoch drain",
    "rejected_lots": "the native simulation reports no rejected claim slices",
    "selfcheck": "no runtime self-check; the live next-block meter (native_meter) checks the replay instead",
    "oracle": NO_SIM, "sim_block": NO_SIM, "sim_age_blocks": NO_SIM, "native_horizons_reached": NO_SIM,
    "native_meter": "no meter: the block before this one was not processed just before it",
    "native_step_s": NO_REPLAY, "native_seed_sha12": NO_REPLAY, "native_drained": NO_REPLAY,
    "not_started": NO_REPLAY, "alpha_held_source": NO_REPLAY,
    "stale_reason": "not stale", "stale_fix": "not stale", "stale_since": "not stale",
    "native_spec_mismatch": "the node runs this build's runtime spec",
    "forecast": "no forecast result is carried: SIM_CMD is not the forecast, or no forecast run has finished yet",
}


class BadSeed(Exception):
    """A seed or candidate value that cannot be used; the block is skipped."""


# ---- values at H, from the seed --------------------------------------------------------------------

class SeedValues:
    """Typed reads of a seed kv. A key the decls name is always in the kv (null = absent)."""

    def __init__(self, seed):
        self.kv = seed["kv"]

    def raw(self, item, netuid, pallet=SUB, hasher="Identity"):
        key = seeder.map_key(pallet, item, hasher, netuid)
        if key not in self.kv:
            raise BadSeed(f"the seed has no key for {pallet}.{item}[{netuid}]")
        v = self.kv[key]
        if v is None:
            return None
        if not isinstance(v, str) or not verify.HEX_VALUE.match(v):
            raise BadSeed(f"{pallet}.{item}[{netuid}] is not hex")
        return bytes.fromhex(v[2:])

    def uint(self, item, netuid, size, default=0, signed=False, **kw):
        """A little-endian integer of `size` bytes; `default` (the chain's value) when the key is absent."""
        b = self.raw(item, netuid, **kw)
        if b is None:
            return default
        if len(b) != size:
            raise BadSeed(f"{item}[{netuid}] is {len(b)} bytes, not {size}")
        return int.from_bytes(b, "little", signed=signed)

    def flag(self, item, netuid, default=False):
        b = self.raw(item, netuid)
        if b is None:
            return default
        if b not in (b"\x00", b"\x01"):
            raise BadSeed(f"{item}[{netuid}] is not a bool")
        return b == b"\x01"


def not_started(seed):
    """Netuids with FirstEmissionBlockNumber unset AND SubtokenEnabled false: no row, as on the site."""
    sv = SeedValues(seed)
    return [n for n in seed["netuids"]
            if sv.raw("FirstEmissionBlockNumber", n) is None and not sv.flag("SubtokenEnabled", n)]


def null_consensus(seed):
    """Netuids whose SubnetEpochConsensus at H is Null (enum index 1). An absent key is Yuma (index 0)."""
    sv = SeedValues(seed)
    out = []
    for n in seed["netuids"]:
        b = sv.raw("SubnetEpochConsensus", n)
        if b is None or b == b"\x00":
            continue
        if b == b"\x01":
            out.append(n)
        else:
            raise BadSeed(f"SubnetEpochConsensus[{n}] is not Yuma (0) or Null (1)")
    return out


def _compact(b, i):
    """(value, next index) of a SCALE compact integer at b[i]."""
    mode = b[i] & 3
    if mode == 0:
        return b[i] >> 2, i + 1
    if mode == 1:
        return int.from_bytes(b[i:i + 2], "little") >> 2, i + 2
    if mode == 2:
        return int.from_bytes(b[i:i + 4], "little") >> 2, i + 4
    n = (b[i] >> 2) + 4
    return int.from_bytes(b[i + 1:i + 1 + n], "little"), i + 1 + n


def emission_weights(sv, netuid):
    """SubnetEmissionWeights of one subnet: a tuple of at most five u64 parts, or None when absent."""
    b = sv.raw("SubnetEmissionWeights", netuid)
    if b is None:
        return None
    count, i = _compact(b, 0)
    if count > 5 or len(b) != i + 8 * count:
        raise BadSeed(f"SubnetEmissionWeights[{netuid}] is not a vector of at most 5 u64")
    return tuple(int.from_bytes(b[i + 8 * k:i + 8 * k + 8], "little") for k in range(count))


def info_values(info):
    """(TaoInRefundDeploymentBlock, the block emission in rao, the subnet to prune or None) from the
    raw answers of the info post; the chain's defaults where a value is absent."""
    def hexbytes(name):
        raw = info.get(name)
        return None if raw is None else bytes.fromhex(raw[2:])

    refund = hexbytes("refund_block_raw")
    emission = hexbytes("block_emission_raw")
    prune = hexbytes("subnet_to_prune_raw")
    if refund is not None and len(refund) != 8:
        raise BadSeed("TaoInRefundDeploymentBlock is not a u64")
    if emission is None or len(emission) != 8:
        raise BadSeed("the block emission answer is not a u64")
    if prune not in (b"\x00",) and (prune is None or len(prune) != 3 or prune[0] != 1):
        raise BadSeed("the subnet to prune answer is not an optional u16")
    return (0 if refund is None else int.from_bytes(refund, "little"), int.from_bytes(emission, "little"),
            None if prune == b"\x00" else int.from_bytes(prune[1:], "little"))


def global_uint(seed, item, size, default=0):
    """A little-endian SubtensorModule value of `size` bytes from the seed; `default` when it is absent."""
    kv = seed["kv"]
    key = "0x" + seeder.prefix(SUB, item).hex()
    if key not in kv:
        raise BadSeed(f"the seed has no key for {SUB}.{item}")
    if kv[key] is None:
        return default
    b = bytes.fromhex(kv[key][2:])
    if len(b) != size:
        raise BadSeed(f"{item} is {len(b)} bytes, not {size}")
    return int.from_bytes(b, "little")


def gated(seed):
    """The netuids the Python program has a gate factor for at H+1: the emit set, less a zero demand share
    (legacy.demand_shares), from the state at H."""
    sv = SeedValues(seed)
    subnets = {n: {"networks_added": sv.flag("NetworksAdded", n),
                   "first_emission": sv.raw("FirstEmissionBlockNumber", n),
                   "subtoken_enabled": sv.flag("SubtokenEnabled", n),
                   "registration_allowed": sv.flag("NetworkRegistrationAllowed", n, default=True),
                   "mechanism": sv.uint("SubnetMechanism", n, 2),
                   "moving_price_bits": sv.uint("SubnetMovingPrice", n, 16, signed=True),
                   "miner_burned_bits": sv.uint("MinerBurned", n, 16)}
               for n in seed["netuids"] if n != 0}
    return {n for n, share in legacy.demand_shares(subnets).items() if share}


def rows_at_h(seed, refund_block=0, chosen=None):
    """({netuid: row parts}, not-started netuids, {netuid: undefined outputs}) of the started non-root
    subnets. Row parts: legacy (the 15 keys), observed, drain_note (or None). refund_block is
    TaoInRefundDeploymentBlock at H (a value of the info post, not of the seed); chosen = the run's
    modelling choices ({setting: value}; the defaults when None)."""
    sv = SeedValues(seed)
    skip = set(not_started(seed))
    nulls = set(null_consensus(seed))
    with_gate = gated(seed)
    weighted_root = legacy.root_weight(sv.uint("SubnetTAO", 0, 8),
                                       global_uint(seed, "TaoWeight", 8, legacy.TAO_WEIGHT_DEFAULT))
    rows, undefined = {}, {}
    for n in seed["netuids"]:
        if n == 0 or n in skip:
            continue
        swap = {"pallet": "Swap", "hasher": "Twox64Concat"}
        raw = {
            "tao_in": sv.uint("SubnetTAO", n, 8),
            "alpha_in": sv.uint("SubnetAlphaIn", n, 8),
            "alpha_out": sv.uint("SubnetAlphaOut", n, 8),
            "alpha_burned": sv.uint("AlphaBurned", n, 8, pallet="AlphaAssets", hasher="Twox64Concat"),
            "alpha_protocol": sv.uint("SubnetProtocolAlpha", n, 8),
            "alpha_staked": sv.uint("TotalAlphaStaked", n, 8),
            "root_prop_bits": sv.uint("RootProp", n, 16),
            "moving_price_bits": sv.uint("SubnetMovingPrice", n, 16, signed=True),
            "registered_at": sv.uint("NetworkRegisteredAt", n, 8),
            "quote": sv.uint("SwapBalancer", n, 8, default=SWAP_BALANCER_DEFAULT, **swap),
            "fee_rate": sv.uint("FeeRate", n, 2, default=FEE_RATE_DEFAULT, **swap),
            "emission_enabled": sv.flag("SubnetEmissionEnabled", n, default=True),
            "participant_alpha": sv.uint("SubnetAlphaOutEmission", n, 8),
            "pool_alpha": sv.uint("SubnetAlphaInEmission", n, 8),
            "chain_buy_tao": sv.uint("SubnetExcessTao", n, 8),
            "tao_reservoir": sv.uint("BalancerTaoReservoir", n, 8, **swap),
            "alpha_reservoir": sv.uint("BalancerAlphaReservoir", n, 8, **swap),
            "mechanism": sv.uint("SubnetMechanism", n, 2),
            "miner_burned": sv.uint("MinerBurned", n, 16),
            "emission_weights": emission_weights(sv, n),
            "refund_block": refund_block,
        }
        values, observed, why = legacy.subnet_row(raw, n, chosen, weighted_root, n in with_gate)
        rows[n] = {"legacy": values, "observed": observed, "drain_note": DRAIN_NOTE if n in nulls else None}
        if why:
            undefined[n] = why
    return rows, sorted(skip), undefined


def top_at_h(seed, parts, info):
    """The Python program's top-level keys at H, in its order: the stored emission gate bar and bar
    rank; the block emission and the subnet to prune, from the two runtime API answers of the info
    post; and the totals (tao_in_total over the rows; root_sell_tao_observed_rao, SubnetRootSellTao
    summed as that program sums it: over root and every added subnet, each netuid once).
    totals.root_sell_tao_per_block is null (meta.model_pending names it)."""
    sv = SeedValues(seed)

    def value(item, size, default=0):
        return global_uint(seed, item, size, default)

    bar = value("EmissionGateBar", 16)
    _, emission, prune = info_values(info)
    added = [n for n in seed["netuids"] if n != 0 and sv.flag("NetworksAdded", n)]  # root is counted once, above
    root_sell = sv.uint("SubnetRootSellTao", 0, 8) + sum(sv.uint("SubnetRootSellTao", n, 8) for n in added)
    top = {
        "emission_gate_bar": bar / FRAC64,
        "emission_gate_bar_bits": str(bar),
        "emission_bar_rank": value("EmissionBarRank", 2, EMISSION_BAR_RANK_DEFAULT),
        "block_emission": emission / legacy.RAO,
        "block_emission_rao": str(emission),
        "dereg_next": prune,
        "totals": {
            "tao_in_total": sum(int(p["observed"]["tao_in_rao"]) for p in parts.values()) / legacy.RAO,
            "root_sell_tao_observed_rao": str(root_sell),
            "root_sell_tao_per_block": None,
        },
    }
    return {k: top[k] for k in TOP_KEYS}


def observed_null_reasons(parts, undefined):
    """{key: reason} for every null in the rows' observed groups: the keys this port does not compute,
    and the ratios undefined on some rows (0.0 in today's keys), with those rows and their causes."""
    out, where = {}, {}
    for n in sorted(parts):
        for k, v in parts[n]["observed"].items():
            if v is not None:
                continue
            if k in legacy.OBSERVED_NULL_REASONS:
                out[k] = legacy.OBSERVED_NULL_REASONS[k]
            else:
                cause = undefined.get(n, {}).get("alpha_held" if k == "alpha_held_rao" else k, "undefined")
                where.setdefault(k, []).append(f"sn{n} {cause}")
    for k, rows in where.items():
        out[k] = "undefined on these rows: " + "; ".join(rows)
    return dict(sorted(out.items()))


def row_null_reasons(parts):
    """{key: reason} for the null keys of today's part of the rows: drain_note where a row has no note."""
    return {DRAIN_NOTE_KEY: NO_DRAIN_NOTE} if any(p["drain_note"] is None for p in parts.values()) else {}


def undefined_text(undefined):
    """One line naming every undefined output, by row and cause; "" when there is none."""
    parts = []
    for n in sorted(undefined):
        by_cause = {}
        for output, why in undefined[n].items():
            by_cause.setdefault(why, []).append(output)
        parts += [f"sn{n} {why}: {', '.join(outs)}" for why, outs in by_cause.items()]
    return "; ".join(parts)


# ---- the 13 counters: H+1 from the replay, and the chain's own at H+1 --------------------------------

def check_candidate(cand, seed):
    """The candidate must be the step of this seed: block H+1, parent = the seed hash, same netuids."""
    try:
        verify.check_header(cand, "candidate")
    except verify.BadInput as e:
        raise BadSeed(str(e))
    if cand["block"] != seed["block"] + 1 or cand["parent"] != seed["hash"] or cand["netuids"] != seed["netuids"]:
        raise BadSeed("the candidate is not the step of this seed (block, parent or netuids differ)")


def counter_values(kv, netuids, label):
    """({netuid: the 12 per-subnet counters}, {"EmissionGateBar": bits}) as raw decimal strings, from a
    kv that holds them (a step candidate, or a seed). A null value is the storage default, 0."""
    per, top = {n: {} for n in netuids}, {}
    for item, vtype, phase in verify.GOLDEN:
        for n in ([None] if phase == "gate" else netuids):
            try:
                b = verify.counter_value(kv, verify.sub_key(item, n), label, item, n, vtype)
            except verify.BadInput as e:
                raise BadSeed(str(e))
            text = "0" if b is None else str(verify.decode(vtype, b)[0])
            (top if n is None else per[n])[item] = text
    return {n: dict(sorted(v.items())) for n, v in per.items()}, top


def meter(predicted, predicted_top, predicted_at, chain_seed):
    """The next-block meter: the `next` values predicted at H against the chain's values in the seed
    of H+1, all 13 counters on every subnet both hold. A subnet is equal when its 12 counters and the
    global EmissionGateBar all match."""
    netuids = [n for n in sorted(predicted) if n in set(chain_seed["netuids"])]
    chain, chain_top = counter_values(chain_seed["kv"], netuids, "seed of H+1")
    misses = []
    gate_ok = predicted_top["EmissionGateBar"] == chain_top["EmissionGateBar"]
    if not gate_ok:
        misses.append({"netuid": None, "counter": "EmissionGateBar",
                       "ours": predicted_top["EmissionGateBar"], "chain": chain_top["EmissionGateBar"]})
    equal = 0
    for n in netuids:
        bad = [item for item in predicted[n] if predicted[n][item] != chain[n][item]]
        equal += gate_ok and not bad
        misses += [{"netuid": n, "counter": item, "ours": predicted[n][item], "chain": chain[n][item]}
                   for item in bad]
    return {"predicted_at": predicted_at, "subnets": len(netuids), "counters": len(verify.GOLDEN),
            "equal": equal, "mismatch": misses[:METER_MISMATCHES]}


# ---- the simulation groups ------------------------------------------------------------------------

def forecast_yield(cell, key, observed_4w):
    """The cell with its 4-week yield after the price change (the shared format): key = net_yield_pct
    (miners_hold) or est_yield_pct (miners_sell) = (100 + the row's observed 4-week yield) x p_H / p_0
    - 100, with p_H / p_0 = 1 - price_drop_pct / 100. Null, with a reason, when either input is."""
    out = dict(cell)
    d = cell.get("price_drop_pct")
    number = lambda x: isinstance(x, (int, float)) and not isinstance(x, bool)  # noqa: E731
    if number(d) and number(observed_4w):
        out[key] = (100.0 + observed_4w) * (1.0 - d / 100.0) - 100.0
    else:
        out[key] = None
        if "reason" not in out:
            out["reason"] = NO_OBSERVED_4W
    return out


def yield_4wpct_source(choices):
    """(forecast name, key) of the legacy yield_4wpct under the selling choices, as the Python program picks
    it: ROOT_SELL=all and MINER_SELL=all (the defaults) -> miners_sell's est_yield_pct; ROOT_SELL=all and
    MINER_SELL=none -> miners_hold's net_yield_pct. None for ROOT_SELL=none (with MINER_SELL=none): that
    scenario has no sale, and the forecast does not run one."""
    chosen = {**legacy.DEFAULT_CHOICES, **(choices or {})}
    if chosen["ROOT_SELL"] != "all":
        return None
    return ("miners_sell", "est_yield_pct") if chosen["MINER_SELL"] == "all" else ("miners_hold", "net_yield_pct")


def yield_4wpct(sim_group, choices):
    """The row's yield_4wpct: the value of yield_4wpct_source's key in the 4-week (FOUR_WEEKS) cell of the
    row's sim group. None when there is no source or no group, when no 4-week cell holds that key (the
    201600 horizon is not configured, or is not the last one) or when the value is null."""
    src = yield_4wpct_source(choices)
    if src is None or not sim_group:
        return None
    name, key = src
    return ((sim_group.get(name) or {}).get(FOUR_WEEKS) or {}).get(key)


def sim_groups(sim, netuids, horizons, block, observed_4w=None):
    """({netuid: sim group} or {} when the rows carry none, carried: bool).

    sim = the newest simulation result ({"sim_block", "subnets": {netuid text: {scenario: {h: obj}}}}),
    complete or with some horizons not reached yet, or None. A stale one (older than
    SIM_STALE_BLOCKS) is not carried. A row the run has no result for gets null values with a reason,
    so that every row carries the same run and every configured horizon. The forecast's scenarios
    take their forecast names (FORECAST_NAMES: root = miners_hold, root-miner = miners_sell), in
    that order, and their last horizon gains net_yield_pct / est_yield_pct (forecast_yield) from the
    row's observed.yield_per_4week (observed_4w: {netuid: value or None})."""
    if sim is None or block - sim["sim_block"] > SIM_STALE_BLOCKS:
        return {}, False
    found = {s for per in sim["subnets"].values() for s in per}
    scenarios = [s for s in FORECAST_NAMES if s in found] + sorted(found - set(FORECAST_NAMES))
    missing = {"alpha_yield_pct": None, "price_drop_pct": None,
               "reason": f"the simulation from block {sim['sim_block']} has no result for this subnet"}
    last = str(max(horizons))
    out = {}
    for n in netuids:
        per = sim["subnets"].get(str(n)) or {}
        group = {}
        for s in scenarios:
            cells = {str(h): dict((per.get(s) or {}).get(str(h)) or missing) for h in horizons}
            name = FORECAST_NAMES.get(s, s)
            if name in FORECAST_YIELD:
                cells[last] = forecast_yield(cells[last], FORECAST_YIELD[name], (observed_4w or {}).get(n))
            group[name] = cells
        out[n] = group
    return out, True


def forecast_meta(sim, horizons):
    """meta.forecast (the shared format) of a carried forecast result, else None: run_id =
    "<base block>-<step>-<the first 12 hex of sha256 of the scenario names joined by commas>"."""
    fc = (sim or {}).get("forecast")
    if not fc:
        return None
    names = list(fc["scenarios"])
    return {"run_id": f"{sim['sim_block']}-{fc['step_k']}-{scenario_set_hash12(names)}",
            "base_block": sim["sim_block"], "step_k": fc["step_k"], "mode": fc["mode"],
            "seconds": float(sim["sim_s"]), "scenarios": names, "horizons": list(horizons)}


def scenario_set_hash12(names):
    return hashlib.sha256(",".join(names).encode()).hexdigest()[:12]


# ---- the CSV beside the JSON -----------------------------------------------------------------------

def sim_columns(horizons):
    """The shared sim columns (the shared format), by their JSON path: scenario (miners_hold, miners_sell)
    x horizon ascending x (price_drop_pct, alpha_yield_pct), then the last horizon's net_yield_pct and
    est_yield_pct. 14 for three horizons."""
    cols = [f"sim.{name}.{h}.{col}" for name in FORECAST_ORDER for h in horizons
            for col in ("price_drop_pct", "alpha_yield_pct")]
    return cols + [f"sim.{name}.{max(horizons)}.{FORECAST_YIELD[name]}" for name in FORECAST_ORDER]


def csv_header(horizons):
    """netuid, today's 15 keys, the shared sim columns, then block and sim.run_id."""
    return ["netuid", *legacy.LEGACY_KEYS, *sim_columns(horizons), "block", "sim.run_id"]


def csv_cell(x):
    """A JSON value as CSV text: null = empty, a float as the shortest text that reads back the same
    number (Python's repr, as json writes it), an integer as digits, text as it is."""
    if x is None:
        return ""
    if isinstance(x, bool):
        return "true" if x else "false"
    if isinstance(x, (int, float)):
        return json.dumps(x, allow_nan=False)
    return str(x)


def csv_bytes(doc, horizons):
    """The CSV of a document built by build_doc: one line per row, in the JSON's order (ascending
    price, then netuid), with the same values; the sim columns empty where the row has no forecast."""
    buf = io.StringIO()
    w = csv.writer(buf, lineterminator="\n")
    w.writerow(csv_header(horizons))
    run_id = ((doc.get("meta") or {}).get("forecast") or {}).get("run_id")
    for key, row in doc.items():
        if not (key.startswith("sn") and key[2:].isdigit() and isinstance(row, dict)):
            continue
        sim = row.get("sim") or {}
        cells = []
        for col in sim_columns(horizons):
            _, name, h, field = col.split(".")
            cells.append(((sim.get(name) or {}).get(h) or {}).get(field))
        w.writerow([key[2:], *(csv_cell(row.get(k)) for k in legacy.LEGACY_KEYS), *map(csv_cell, cells),
                    csv_cell(doc["block"]), csv_cell(run_id)])
    return buf.getvalue().encode()


def assemble_row(parts, nxt, sim_group, choices=None):
    """Today's 15 keys first, in today's order, then observed and drain_note (the note or null), as the
    Python program writes them, then next and sim. yield_4wpct comes from the sim group under the selling
    choices (yield_4wpct)."""
    row = dict(parts["legacy"])
    row["yield_4wpct"] = yield_4wpct(sim_group, choices)
    row["observed"] = parts["observed"]
    row[DRAIN_NOTE_KEY] = parts["drain_note"]
    row["next"] = nxt
    if sim_group is not None:
        row["sim"] = sim_group
    return row


def build_doc(write_time, block, rows, top_next, meta, top=None):
    """The whole file as an ordered dict: rows in ascending price, then netuid, as today; then the
    top-level keys (top_at_h), next and meta."""
    doc = {"time": write_time, "block": block}
    for n in sorted(rows, key=lambda n: (rows[n]["price"], n)):
        doc[f"sn{n}"] = rows[n]
    doc.update(top or {})
    if top_next is not None:
        doc["next"] = top_next
    doc["meta"] = meta
    return doc


# ---- meta ------------------------------------------------------------------------------------------

def iso_ms(ms):
    """Timestamp.Now (milliseconds) as ISO 8601 UTC with milliseconds."""
    return time.strftime("%Y-%m-%dT%H:%M:%S", time.gmtime(ms // 1000)) + f".{ms % 1000:03d}Z"


def build_meta(*, info, counters, wall_seconds, version, horizons, sim, carried, has_rows, not_started_list,
               step_s, binary_sha12, seed_sha12, drained, meter_now, meter_total, observed_nulls=None,
               top_nulls=None, row_nulls=None, choices=None, spec_mismatch=None, yield_null=True):
    """meta: the Python program's key names, with this program's value where it has one and null
    where it has none; then keys of its own (the stale keys and the native_ keys). Every null is
    named in native_null_reasons with its reason (or, for yield_4wpct and sim, in model_pending).
    choices = the run's modelling choices ({setting: value}; the defaults when None), recorded in
    meta.choices in the Python program's order; meta.alpha_held_source names ALPHA_HELD's definition.
    meta.sell_scenario is the shared schema's fixed object, which this program does not model:
    model_pending always lists sell_scenario. spec_mismatch = meta.native_spec_mismatch: None, or the
    node's runtime spec, this build's, the block since when and the fix, while they differ. yield_null:
    whether some row's yield_4wpct is null; model_pending then lists yield_4wpct."""
    chosen = {**legacy.DEFAULT_CHOICES, **(choices or {})}
    sim_block = sim["sim_block"] if carried else None
    pending = {"sell_scenario"}
    if has_rows:
        pending.add("root_sell_tao_per_block")
        if yield_null:
            pending.add("yield_4wpct")
    if not carried:
        pending.add("sim")
    values = {
        "block": info["block"],
        "hash": info["hash"],
        "time": None if info.get("timestamp_ms") is None else iso_ms(info["timestamp_ms"]),
        "spec_version": info["spec_version"],
        **counters.as_meta(),
        "wall_seconds": round(wall_seconds, 6),
        "sim_s": float(sim["sim_s"]) if carried else 0.0,
        "step": (sim.get("forecast") or {}).get("step_k") if carried else None,
        "sell_scenario": dict(SELL_SCENARIO),
        "oracle": "maintained" if carried else None,
        "version": version,
        "labels": None,
        "not_started": not_started_list,
        "model_pending": sorted(pending),
        "rejected_lots": None,
        "alpha_held_source": ALPHA_HELD_SOURCE[chosen["ALPHA_HELD"]] if has_rows else None,
        "selfcheck": None,
        "choices": {name: chosen[name] for name in legacy.DEFAULT_CHOICES},
        "horizons": list(horizons),
        "sim_block": sim_block,
        "sim_age_blocks": None if sim_block is None else info["block"] - sim_block,
        "native_horizons_reached": list(sim["horizons_reached"]) if carried else None,
        "native_binary_sha12": binary_sha12,
        "native_drained": drained,
        "native_meter": meter_now,
        "native_meter_total": dict(meter_total),
        "native_seed_sha12": seed_sha12,
        "native_step_s": None if step_s is None else round(step_s, 6),
        "native_spec_mismatch": None if spec_mismatch is None else dict(spec_mismatch),
        "forecast": forecast_meta(sim, horizons) if carried else None,
        "stale": False,
        "stale_fix": None,
        "stale_reason": None,
        "stale_since": None,
    }
    if carried and sim.get("run_checks_pending") is not None:  # a checkpoint that names its pending checks
        values["native_run_checks_pending"] = list(sim["run_checks_pending"])
    values["native_null_reasons"] = null_reasons(values, has_rows, observed_nulls, top_nulls, row_nulls)
    meta = {k: values[k] for k in META_ORDER}
    meta.update((k, values[k]) for k in sorted(values) if k not in meta)
    return meta


def top_null_reasons(top):
    """{key: reason} for the null top-level keys (dereg_next when no subnet would go)."""
    return {"dereg_next": NO_DEREG} if top.get("dereg_next", 0) is None else {}


def null_reasons(meta, has_rows, observed_nulls=None, top_nulls=None, row_nulls=None):
    """{"meta", "rows", "observed", "top": {key: reason}} for every null this file holds (rows: today's
    keys and drain_note; observed: the keys of the rows' observed groups; top: the top-level keys).
    totals.root_sell_tao_per_block is named in meta.model_pending instead."""
    return {"meta": {k: META_NULL_REASONS.get(k, "no value for this block") for k in sorted(meta)
                     if meta[k] is None},
            "rows": dict(sorted({**legacy.NULL_REASONS, **(row_nulls or {})}.items())) if has_rows else {},
            "observed": dict(sorted((observed_nulls or {}).items())) if has_rows else {},
            "top": dict(sorted((top_nulls or {}).items())) if has_rows else {}}


def render(doc):
    """The file bytes: compact, in the order the dicts were built, no NaN or infinity."""
    return json.dumps(doc, separators=(",", ":"), allow_nan=False).encode()


def stale_bytes(previous, *, reason, fix, since, info, version, horizons, binary_sha12, meter_total, counters,
                now, choices=None):
    """The latest file marked stale (the node runs another runtime spec, it refused requests, or the
    binary does not answer `version`): the last good content with meta.stale true and the stale
    reason, fix and since; a file with meta only when there is no good content (then info must be
    given, and `now`, the loop's wall clock in seconds since 1970, is its time; choices, the run's
    modelling choices, go to its meta.choices)."""
    doc = None
    if previous:
        try:
            doc = json.loads(previous)
        except ValueError:
            doc = None
    if not isinstance(doc, dict) or not isinstance(doc.get("meta"), dict):
        meta = build_meta(info=info, counters=counters, wall_seconds=0.0, version=version, horizons=horizons,
                          sim=None, carried=False, has_rows=False, not_started_list=None, step_s=None,
                          binary_sha12=binary_sha12, seed_sha12=None, drained=None, meter_now=None,
                          meter_total=meter_total, choices=choices)
        doc = {"time": now, "block": info["block"], "meta": meta}
    meta = doc["meta"]
    meta.update(stale=True, stale_fix=fix, stale_reason=reason, stale_since=since)
    reasons = meta.get("native_null_reasons")
    if isinstance(reasons, dict) and isinstance(reasons.get("meta"), dict):
        for k in ("stale_fix", "stale_reason", "stale_since"):
            reasons["meta"].pop(k, None)
    return render(doc)


# ---- files -----------------------------------------------------------------------------------------

def replace_file(path, data):
    """Write data under a temp name in the same directory, then rename it over path."""
    fd, tmp = tempfile.mkstemp(dir=os.path.dirname(path), prefix=".tmp-", suffix=".json")
    try:
        with os.fdopen(fd, "wb") as f:
            f.write(data)
            f.flush()
            os.fsync(f.fileno())
        os.chmod(tmp, 0o644)
        os.replace(tmp, path)
    except BaseException:
        try:
            os.unlink(tmp)
        except FileNotFoundError:
            pass
        raise


def write_csv(out_dir, data):
    """dtaostats.csv beside dtaostats.json: the rows of the newest block file, renamed into place."""
    replace_file(os.path.join(out_dir, CSV_LATEST), data)


def write_block(out_dir, block, data):
    """blocks/dtaostats-<block>.json, then dtaostats.json: the same bytes, each renamed into place."""
    path = os.path.join(out_dir, BLOCKS_DIR, f"dtaostats-{block}.json")
    replace_file(path, data)
    replace_file(os.path.join(out_dir, LATEST), data)
    return path


def prune(out_dir, keep):
    """Delete the block files beyond the newest `keep`, oldest first; returns how many."""
    d = os.path.join(out_dir, BLOCKS_DIR)
    found = sorted((int(m.group(1)), name) for name in os.listdir(d) if (m := BLOCK_FILE.match(name)))
    gone = 0
    for _, name in found[:max(0, len(found) - keep)]:
        try:
            os.unlink(os.path.join(d, name))
            gone += 1
        except FileNotFoundError:
            pass
    return gone
