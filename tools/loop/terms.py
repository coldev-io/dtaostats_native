"""The emission terms of H+1 that the step writes beside its candidate (s3-terms-<label>.json), as
keys of each row's observed group, in the Python program's form:
  tao_emission      the subnet's TAO emission of H+1, in TAO (tao_emission_rao / 10^9);
  tao_emission_rao  the same in rao, a decimal string;
  etao              the split of the subnet's alpha_out of H+1: burn, recycle, owner, validator
                    (the whole slot, before root's part), miner and gamma, in alpha, then the
                    same six in rao as decimal strings (<part>_rao);
  yield_per_day     percent: 100 x 7200 x a / S0, where a is the validator alpha that the block-start
                    hook of H+1 adds to PendingValidatorEmission (after root's part) and S0 the
                    staked alpha base at H (the step's validator_pending_rao and stake_base_rao);
  yield_per_week    100 x 7200 x a x 7 / S0 (7 days);
  yield_per_4week   100 x 7200 x a x 28 / S0 (28 days);
  yield_per_year    100 x 7200 x a x 365.25 / S0 (365.25 days).
Each is computed from a and S0 on its own, in that order (see yields): those float steps give the
Python program's numbers on all 128 rows of the golden-2 block, and 7 x the day's float does not.
  emission_share    the subnet's share of H+1's block emission after the gate and the enable switch
                    (emission_share_bits / 2^64), from the step's port of the runtime's private
                    share code, checked against the hook's own shares line;
  emission_share_bits  its U64F64 bits, a decimal string;
  gate              the subnet's Hill gate factor in H+1 (gate_bits / 2^64); absent, with gate_bits, on
                    a row the Python program writes without them (the hook gates nothing there);
  gate_bits         its U64F64 bits, a decimal string.
The four yields go after alpha_burned_pct, the Python program's place for them. They are null on a
row whose S0 is 0 or below.
The step computes the values with the runtime's own functions on the state at H and checks them
against the hook it replays; a value it could not check is null in the file with its reason. Here a
key that stays null on a row (no file, a bad file, the file's own null, or S0 not above 0) gets that
reason in meta.native_null_reasons.observed.
"""
import json
import re

RAO = 10**9
U64_MAX = (1 << 64) - 1
ETAO_PARTS = ("burn", "recycle", "owner", "validator", "miner", "gamma")
YIELD_DAYS = {"yield_per_day": 1, "yield_per_week": 7, "yield_per_4week": 28, "yield_per_year": 365.25}
YIELDS = tuple(YIELD_DAYS)
FRAC64 = 1 << 64  # U64F64 fraction bits
SHARE_KEYS = ("emission_share", "emission_share_bits", "gate", "gate_bits")
KEYS = ("tao_emission", "tao_emission_rao", "etao") + YIELDS + SHARE_KEYS
YIELDS_AFTER = "alpha_burned_pct"
# the file's key each output key comes from (its reason, when the file nulls it)
_SOURCE = {"tao_emission": "tao_emission_rao", "tao_emission_rao": "tao_emission_rao", "etao": "etao_rao",
           "emission_share": "emission_share_bits", "emission_share_bits": "emission_share_bits",
           "gate": "gate_bits", "gate_bits": "gate_bits"}
_DIGITS = re.compile(r"(0|[1-9][0-9]{0,19})")
_SIGNED = re.compile(r"(0|-?[1-9][0-9]{0,39})")
_BITS = re.compile(r"(0|[1-9][0-9]{0,38})")
_FILE_KEYS = ("tao_emission_rao", "etao_rao", "validator_pending_rao", "stake_base_rao", "emission_share_bits",
              "gate_bits")
# null reasons that come from the data, not from a failure: the loop logs no WARN for them
DATA_NULLS = ("no gate factor", "the staked alpha base S0 is not above 0")


def _rao(value):
    """A rao amount: a decimal string of a u64. None for anything else."""
    if isinstance(value, str) and _DIGITS.fullmatch(value) and int(value) <= U64_MAX:
        return int(value)
    return None


def _signed(value):
    """A signed rao count: a decimal string, '-' allowed. None for anything else."""
    if isinstance(value, str) and _SIGNED.fullmatch(value):
        return int(value)
    return None


def _bits(value):
    """U64F64 bits: a decimal string of a u128. None for anything else."""
    if isinstance(value, str) and _BITS.fullmatch(value) and int(value) < (1 << 128):
        return int(value)
    return None


def observed_order(keys):
    """The observed group's keys with the four yields after alpha_burned_pct (or at the end)."""
    keys = [k for k in keys if k not in YIELDS]
    at = keys.index(YIELDS_AFTER) + 1 if YIELDS_AFTER in keys else len(keys)
    return tuple(keys[:at]) + YIELDS + tuple(keys[at:])


def load(path):
    """({netuid: {file key: int, {part: int} or None}}, {file key: reason}) from the step's terms
    file. A missing or malformed file gives ({}, reason for every file key)."""
    try:
        with open(path) as f:
            doc = json.load(f)
    except OSError as e:
        why = f"the step wrote no emission-terms file ({type(e).__name__})"
        return {}, dict.fromkeys(_FILE_KEYS, why)
    except ValueError:
        why = "the step's emission-terms file is not JSON"
        return {}, dict.fromkeys(_FILE_KEYS, why)
    try:
        reasons = {k: str(v) for k, v in doc["null_reasons"].items()}
        rows = {}
        for n, row in doc["per_netuid"].items():
            etao = row["etao_rao"]
            etao_v = None
            if etao is not None:
                if sorted(etao) != sorted(ETAO_PARTS):
                    raise ValueError(f"sn{n} etao parts {sorted(etao)}")
                etao_v = {p: _rao(etao[p]) for p in ETAO_PARTS}
                if None in etao_v.values():
                    raise ValueError(f"sn{n} etao is not rao")
            got = {"etao_rao": etao_v}
            for key, parse in (("tao_emission_rao", _rao), ("validator_pending_rao", _rao), ("stake_base_rao", _signed),
                               ("emission_share_bits", _bits), ("gate_bits", _bits)):
                raw = row[key]
                got[key] = None if raw is None else parse(raw)
                if raw is not None and got[key] is None:
                    raise ValueError(f"sn{n} {key} is not a rao count")
            rows[int(n)] = got
    except (KeyError, TypeError, AttributeError, ValueError) as e:
        why = f"the step's emission-terms file is malformed ({e})"
        return {}, dict.fromkeys(_FILE_KEYS, why)
    return rows, reasons


def yields(a, s0):
    """The four observed yields, in percent, from a and S0 in rao (S0 above 0): each one is
    100 x 7200 x a x days / S0 on its own, in that order (Python integers, so the day, week and
    4-week values are the exact quotient rounded once; the year's 365.25 makes it a float before
    the division). Taking the week as 7 x the day's float instead differs in the last bit on some rows."""
    return {key: 100 * 7200 * a * days / s0 for key, days in YIELD_DAYS.items()}


def observed(row):
    """The KEYS of one row of the file, as the Python program writes them; a key the file does not
    give (or a yield on a row whose S0 is not above 0) is None."""
    tao, etao = row.get("tao_emission_rao"), row.get("etao_rao")
    out = {"tao_emission": None if tao is None else tao / RAO,
           "tao_emission_rao": None if tao is None else str(tao),
           "etao": None}
    if etao is not None:
        out["etao"] = {p: etao[p] / RAO for p in ETAO_PARTS}
        out["etao"].update((f"{p}_rao", str(etao[p])) for p in ETAO_PARTS)
    a, s0 = row.get("validator_pending_rao"), row.get("stake_base_rao")
    out.update(yields(a, s0) if a is not None and s0 is not None and s0 > 0 else dict.fromkeys(YIELDS))
    for key in ("emission_share", "gate"):
        bits = row.get(f"{key}_bits")
        out[key] = None if bits is None else bits / FRAC64
        out[f"{key}_bits"] = None if bits is None else str(bits)
    return out


def fill(parts, path):
    """Put the terms file's values into each row's observed group (parts[n]["observed"], the row
    parts of document.rows_at_h), the yields after alpha_burned_pct, and return {key: reason} for
    each of KEYS left null on some row."""
    rows, reasons = load(path)
    missing = "the step's emission-terms file has no row for this subnet"
    out, not_above_0 = {}, {}
    for n in sorted(parts):
        row = rows.get(n, {})
        group = parts[n]["observed"]
        # only the keys the row has: a row the Python program writes without a gate has no gate keys
        values = {k: v for k, v in observed(row).items() if k in group}
        group.update(values)
        ordered = {k: group[k] for k in observed_order(group)}
        group.clear()  # the same dict, in the new order
        group.update(ordered)
        for key, value in values.items():
            if value is not None:
                continue
            if rows and n not in rows:
                why = missing
            elif key not in YIELDS:
                why = reasons.get(_SOURCE[key])
            elif row.get("validator_pending_rao") is None:
                why = reasons.get("validator_pending_rao")
            elif row.get("stake_base_rao") is None:
                why = reasons.get("stake_base_rao")
            else:
                not_above_0.setdefault(key, []).append(f"sn{n} S0 {row['stake_base_rao']}")
                continue
            out.setdefault(key, why or "the step's emission-terms file gives no value and no reason")
    for key, where in not_above_0.items():
        out.setdefault(key, "the staked alpha base S0 is not above 0 on these rows: " + "; ".join(where))
    return out


def failed_keys(reasons):
    """The keys of fill's {key: reason} whose null comes from a failure (no file, a bad file, a failed
    guard, a panic) rather than from the data (a row the hook does not gate, an S0 not above 0), sorted."""
    return sorted(k for k, why in reasons.items() if not why.startswith(DATA_NULLS))
