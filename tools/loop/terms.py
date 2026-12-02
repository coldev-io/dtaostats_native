"""The emission terms of H+1 that the step writes beside its candidate (s3-terms-<label>.json), as
three keys of each row's observed group, in the Python program's form:
  tao_emission      the subnet's TAO emission of H+1, in TAO (tao_emission_rao / 10^9);
  tao_emission_rao  the same in rao, a decimal string;
  etao              the split of the subnet's alpha_out of H+1: burn, recycle, owner, validator
                    (the whole slot, before root's part), miner and gamma, in alpha, then the
                    same six in rao as decimal strings (<part>_rao).
The step computes them with the runtime's own functions on the state at H and checks them against
the hook it replays; a value it could not check is null in the file with its reason. Here a key
that stays null on a row (no file, a bad file, or the file's own null) gets that reason in
meta.native_null_reasons.observed.
"""
import json
import re

RAO = 10**9
U64_MAX = (1 << 64) - 1
KEYS = ("tao_emission", "tao_emission_rao", "etao")
ETAO_PARTS = ("burn", "recycle", "owner", "validator", "miner", "gamma")
_DIGITS = re.compile(r"(0|[1-9][0-9]{0,19})")


def _rao(value):
    """A rao amount: a decimal string of a u64. None for anything else."""
    if isinstance(value, str) and _DIGITS.fullmatch(value) and int(value) <= U64_MAX:
        return int(value)
    return None


def load(path):
    """({netuid: {"tao_emission_rao": int or None, "etao_rao": {part: int} or None}},
    {file key: reason}) from the step's terms file. A missing or malformed file gives ({}, reason
    for every key)."""
    try:
        with open(path) as f:
            doc = json.load(f)
    except OSError as e:
        why = f"the step wrote no emission-terms file ({type(e).__name__})"
        return {}, {"tao_emission_rao": why, "etao_rao": why}
    except ValueError:
        why = "the step's emission-terms file is not JSON"
        return {}, {"tao_emission_rao": why, "etao_rao": why}
    try:
        reasons = {k: str(v) for k, v in doc["null_reasons"].items()}
        rows = {}
        for n, row in doc["per_netuid"].items():
            tao = row["tao_emission_rao"]
            etao = row["etao_rao"]
            tao_v = None if tao is None else _rao(tao)
            etao_v = None
            if etao is not None:
                if sorted(etao) != sorted(ETAO_PARTS):
                    raise ValueError(f"sn{n} etao parts {sorted(etao)}")
                etao_v = {p: _rao(etao[p]) for p in ETAO_PARTS}
                if None in etao_v.values():
                    raise ValueError(f"sn{n} etao is not rao")
            if tao is not None and tao_v is None:
                raise ValueError(f"sn{n} tao_emission_rao is not rao")
            rows[int(n)] = {"tao_emission_rao": tao_v, "etao_rao": etao_v}
    except (KeyError, TypeError, AttributeError, ValueError) as e:
        why = f"the step's emission-terms file is malformed ({e})"
        return {}, {"tao_emission_rao": why, "etao_rao": why}
    return rows, reasons


def observed(row):
    """{tao_emission, tao_emission_rao, etao} of one row of the file, as the Python program writes
    them; a key the file does not give is None."""
    tao, etao = row.get("tao_emission_rao"), row.get("etao_rao")
    out = {"tao_emission": None if tao is None else tao / RAO,
           "tao_emission_rao": None if tao is None else str(tao),
           "etao": None}
    if etao is not None:
        out["etao"] = {p: etao[p] / RAO for p in ETAO_PARTS}
        out["etao"].update((f"{p}_rao", str(etao[p])) for p in ETAO_PARTS)
    return out


def fill(parts, path):
    """Put the terms file's values into each row's observed group (parts[n]["observed"], the row
    parts of document.rows_at_h) and return {key: reason} for each of KEYS left null on some row."""
    rows, reasons = load(path)
    missing = "the step's emission-terms file has no row for this subnet"
    out = {}
    for n in sorted(parts):
        values = observed(rows.get(n, {}))
        for key, value in values.items():
            parts[n]["observed"][key] = value
            if value is None:
                # no rows at all: the file is missing or bad, and its reason covers every row
                file_reason = reasons.get("etao_rao" if key == "etao" else "tao_emission_rao")
                why = file_reason if n in rows or not rows else missing
                out.setdefault(key, why or "the step's emission-terms file gives no value and no reason")
    return out
