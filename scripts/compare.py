#!/usr/bin/env python3
"""Compare two dtaostats.json files key by key (e.g. this tool against another backend).

    python3 scripts/compare.py ours.json theirs.json [--tol 1e-9]

Prints, for every per-subnet key, on how many subnets the values agree within the
relative tolerance, the median and worst relative difference, and the worst subnet.
Standard library only.
"""
import argparse
import json
import statistics


def rel(a, b):
    if a == b:
        return 0.0
    return abs(a - b) / max(abs(a), abs(b), 1e-12)


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("ours")
    ap.add_argument("theirs")
    ap.add_argument("--tol", type=float, default=1e-9)
    args = ap.parse_args()
    a, b = (json.load(open(p)) for p in (args.ours, args.theirs))
    print(f"block {a.get('block')} vs {b.get('block')}")
    for k in sorted(set(a) | set(b)):
        if not k.startswith("sn") and not isinstance(a.get(k, b.get(k)), dict):
            print(f"  top-level {k:32} {a.get(k)!r:>24} {b.get(k)!r:>24}")
    subnets = sorted({k for k in a if k.startswith("sn")} & {k for k in b if k.startswith("sn")})
    only = ({k for k in a if k.startswith("sn")} ^ {k for k in b if k.startswith("sn")})
    print(f"{len(subnets)} subnets in both" + (f", only in one: {sorted(only)}" if only else ""))
    keys = list(dict.fromkeys(k for s in subnets for k in list(a[s]) + list(b[s])))
    print(f"{'key':36} {'agree':>9} {'median':>10} {'worst':>10}  worst subnet (ours / theirs)")
    for k in keys:
        diffs, worst = [], (0.0, None)
        same = n = 0
        for s in subnets:
            x, y = a[s].get(k), b[s].get(k)
            if isinstance(x, bool) or isinstance(y, bool) or not isinstance(x, (int, float)) \
                    or not isinstance(y, (int, float)):
                n += 1
                same += x == y
                if x != y and worst[1] is None:
                    worst = (1.0, (s, x, y))
                continue
            n += 1
            d = rel(float(x), float(y))
            diffs.append(d)
            same += d <= args.tol
            if d > worst[0]:
                worst = (d, (s, x, y))
        med = f"{statistics.median(diffs):.1e}" if diffs else "-"
        w = f"{worst[0]:.1e}" if diffs else "-"
        detail = f"{worst[1][0]} ({worst[1][1]!r} / {worst[1][2]!r})" if worst[1] else ""
        print(f"{k:36} {same:>4}/{n:<4} {med:>10} {w:>10}  {detail[:90]}")


if __name__ == "__main__":
    main()
