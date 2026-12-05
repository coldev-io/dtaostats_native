#!/usr/bin/env python3
"""Compare the forecast columns of two dtaostats.json files, subnet by subnet.

    python3 scripts/forecast_diff.py REFERENCE.json CANDIDATE.json [--markdown]

For every forecast key both files have (yield_per_*, price_drop_*, net_yield_per_*,
est_yield_per_*, *_no_root_sell, yield_4wpct, locked_increase_per_block), the absolute
difference in percentage points over all subnets: median, p95, max and the subnets with
the largest differences. Used to measure the time-step forecast against the per-block
one (DESIGN.md, "Time steps"). Standard library only.
"""
import json
import statistics
import sys

PREFIXES = ("yield_per_", "price_drop_", "net_yield_per_", "est_yield_per_", "yield_4wpct")


def load(path):
    with open(path) as f:
        return json.load(f)


def keys(doc):
    out = set()
    for k, v in doc.items():
        if k.startswith("sn") and isinstance(v, dict):
            out |= {key for key in v if key.startswith(PREFIXES) and key != "yield_per_year"}
    return sorted(out)


def pct(values, q):
    values = sorted(values)
    return values[min(len(values) - 1, int(round(q * (len(values) - 1))))]


def main():
    args = [a for a in sys.argv[1:] if not a.startswith("--")]
    markdown = "--markdown" in sys.argv
    ref, cand = load(args[0]), load(args[1])
    subnets = sorted({k for k in ref if k.startswith("sn") and k in cand and isinstance(ref[k], dict)},
                     key=lambda s: int(s[2:]))
    rows = []
    for key in keys(ref):
        diffs = []
        for sn in subnets:
            a, b = ref[sn].get(key), cand[sn].get(key)
            if isinstance(a, (int, float)) and isinstance(b, (int, float)):
                diffs.append((abs(a - b), sn, a, b))
        if not diffs:
            continue
        d = [x[0] for x in diffs]
        worst = sorted(diffs, reverse=True)[:3]
        rows.append((key, len(d), statistics.median(d), pct(d, 0.95), max(d),
                     ", ".join(f"{sn} {a:.3f}/{b:.3f}" for _, sn, a, b in worst)))
    if markdown:
        print("| key | subnets | median | p95 | max | largest (reference/candidate) |")
        print("| --- | --- | --- | --- | --- | --- |")
        for key, n, med, p95, mx, worst in rows:
            print(f"| `{key}` | {n} | {med:.4f} | {p95:.4f} | {mx:.4f} | {worst} |")
    else:
        for key, n, med, p95, mx, worst in rows:
            print(f"{key:40s} n={n:3d} median {med:8.4f} p95 {p95:8.4f} max {mx:8.4f}  {worst}")
    lr, lc = ref.get("locked_increase_per_block"), cand.get("locked_increase_per_block")
    if isinstance(lr, (int, float)) and isinstance(lc, (int, float)):
        print(f"locked_increase_per_block: {lr:.6f} vs {lc:.6f}")
    for f in ("forecast_steps", "forecast_seconds", "forecast_block"):
        print(f"{f}: {ref.get('meta', {}).get(f)} vs {cand.get('meta', {}).get(f)}")


if __name__ == "__main__":
    main()
