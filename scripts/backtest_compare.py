#!/usr/bin/env python3
"""Compare a backtest (`dtaostats-native backtest`) with the real chain.

    python3 scripts/backtest_compare.py START.json PREDICTED.json ACTUAL.json

START is the backtest's day0 output (the real state at the start block), PREDICTED its
dayN output, ACTUAL the real chain at the same end block (`dtaostats-native backtest
--snapshot END --days 0`, whose day0 is the real state). Prints a Markdown table: for
growth keys the predicted change over the window against the real one, for rate keys
the end values. Subnets registered or replaced during the window are left out and
counted. Standard library only.

`alpha_minted` needs the `counters.json` the backtest writes next to each output
(AlphaAssets::TotalAlphaIssuance and AlphaRecycled per subnet): their sum grows only
by what the coinbase mints, whatever users do with the alpha (recycle it, move it into
liquidity positions or limit orders, which alpha_in + alpha_out does not see).
"""
import json
import os
import statistics
import sys

# (key, kind, group): "delta" compares end - start, "level" compares end values. Groups:
# emission = set by the emission schedule; split = the subnets' shares of the block
# emission, which follow the moving prices (EMA of trades) through the emission gate;
# users = extrinsics the simulation does not run (burn_alpha, owners' weights);
# trades = pool reserves and stakes, moved by every stake and unstake.
SUBNET_KEYS = [
    ("alpha_minted", "delta", "emission"),  # TotalAlphaIssuance + AlphaRecycled
    ("alpha_issuance", "delta", "emission"),  # alpha_in + alpha_out
    ("alpha_emission", "level", "emission"),
    ("root_prop", "level", "emission"),
    ("tao_emission", "level", "split"),
    ("alpha_protocol", "delta", "split"),  # bought by the chain buys
    ("tao_in_emission", "level", "split"),
    ("chain_buy_tao", "level", "split"),
    ("alpha_in_emission", "level", "split"),
    ("alpha_burned_counter", "delta", "users"),
    ("miner_burn", "level", "users"),
    ("moving_price", "level", "trades"),
    ("price", "level", "trades"),
    ("tao_in", "level", "trades"),
    ("alpha_in", "level", "trades"),
    ("alpha_out", "delta", "trades"),
    ("alpha_staked", "delta", "trades"),
]
TOP_KEYS = [
    ("tao_issuance", "delta"),
    ("emission_per_block", "level"),
    ("tao_injected_per_block", "level"),
    ("chain_buy_per_block", "level"),
    ("alpha_burned_total", "delta"),
]


def load(path):
    with open(path) as f:
        doc = json.load(f)
    counters = os.path.join(os.path.dirname(path), "counters.json")
    if os.path.exists(counters):
        with open(counters) as f:
            c = json.load(f)
        for k, sn in doc.items():
            if k.startswith("sn") and k in c["total_alpha_issuance"]:
                sn["alpha_minted"] = c["total_alpha_issuance"][k] + c["alpha_recycled"].get(k, 0.0)
    return doc


def value(sn, key):
    if key == "alpha_issuance":
        return sn["alpha_in"] + sn["alpha_out"]
    return sn.get(key)


def top_value(doc, key):
    return doc["meta"][key] if key == "tao_issuance" else doc.get(key)


def rel(p, a):
    if a == 0:
        return 0.0 if p == 0 else float("inf")
    return abs(p - a) / abs(a)


def pct(e):
    return "> 1000 %" if e > 10 else f"{e:.2%}"


def quantile(xs, q):
    xs = sorted(xs)
    return xs[min(len(xs) - 1, round(q * (len(xs) - 1)))]


def main():
    start, pred, act = (load(p) for p in sys.argv[1:4])
    days = (act["block"] - start["block"]) / 7200
    print(f"blocks #{start['block']} -> #{act['block']} ({days:.2f} days); "
          f"predicted end block #{pred['block']}")
    same = [k for k in start if k.startswith("sn") and k in pred and k in act
            and start[k].get("registered_at") == act[k].get("registered_at")]
    skipped = sorted({k for k in act if k.startswith("sn")} - set(same), key=lambda k: int(k[2:]))
    print(f"{len(same)} subnets compared; left out (new or replaced): {' '.join(skipped) or '-'}\n")
    print("| key | compared | group | median rel. error | p90 | within 1 % | within 5 % "
          "| weighted error | sum predicted / sum real |")
    print("| --- | --- | --- | --- | --- | --- | --- | --- | --- |")
    for key, kind, group in SUBNET_KEYS:
        # weighted error: sum |predicted - real| / sum |real|, so small subnets with large
        # relative errors count by their size
        errs, sp, sa, dev, size = [], 0.0, 0.0, 0.0, 0.0
        for k in same:
            s, p, a = (value(d[k], key) for d in (start, pred, act))
            if None in (s, p, a):
                continue
            if kind == "delta":
                p, a = p - s, a - s
            if a == 0 and p == 0:
                continue
            errs.append(rel(p, a))
            sp, sa = sp + p, sa + a
            dev, size = dev + abs(p - a), size + abs(a)
        if not errs:
            continue
        what = "change" if kind == "delta" else "end value"
        w1 = sum(e <= 0.01 for e in errs)
        w5 = sum(e <= 0.05 for e in errs)
        ratio = f"{sp / sa:.4f}" if sa else "-"
        weighted = f"{dev / size:.2%}" if size else "-"
        print(f"| `{key}` | {what} | {group} | {pct(statistics.median(errs))} | {pct(quantile(errs, 0.9))} "
              f"| {w1}/{len(errs)} | {w5}/{len(errs)} | {weighted} | {ratio} |")
    print("\n| key | compared | predicted | real | rel. error |")
    print("| --- | --- | --- | --- | --- |")
    for key, kind in TOP_KEYS:
        s, p, a = (top_value(d, key) for d in (start, pred, act))
        if None in (s, p, a):
            continue
        if kind == "delta":
            p, a = p - s, a - s
        what = "change" if kind == "delta" else "end value"
        print(f"| `{key}` | {what} | {p:.6g} | {a:.6g} | {rel(p, a):.3%} |")


if __name__ == "__main__":
    main()
