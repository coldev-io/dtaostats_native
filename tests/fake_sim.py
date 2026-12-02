"""A stand-in for the simulate command in the loop tests: it writes a result in the agreed shape.

Usage (as the loop calls it): fake_sim.py <seed.json> <decls.txt> <out_dir> --label L --blocks N
  --horizons h1,h2,... --scenario none --oracle maintained --corrections on
Environment:
  FAKE_SIM_SLEEP    seconds to sleep before the result (default 0.2)
  FAKE_SIM_EXIT     exit code; not 0 = fail after writing two lines to stderr (default 0)
  FAKE_SIM_LOG      a file to append "start <pid> <time>" and "end <pid> <time>" lines to
  FAKE_SIM_PARTIAL  "1" = first write a result with only the first horizon reached, then the full one
  FAKE_SIM_YIELD    the alpha_yield_pct value of every row (default 1.5)
  FAKE_SIM_CHILD    a file path: first start a child process (in this process group) that writes its
                    pid there and sleeps 600 s; FAKE_SIM_CHILD_IGNORE_TERM=1 makes it ignore SIGTERM
"""
import argparse
import json
import os
import subprocess
import sys
import time

CHILD = 'echo $$ > "$FAKE_SIM_CHILD.tmp" && mv "$FAKE_SIM_CHILD.tmp" "$FAKE_SIM_CHILD"; exec sleep 600'


def start_child():
    if os.environ.get("FAKE_SIM_CHILD"):
        script = ('trap "" TERM; ' if os.environ.get("FAKE_SIM_CHILD_IGNORE_TERM") == "1" else "") + CHILD
        subprocess.Popen(["sh", "-c", script], stdin=subprocess.DEVNULL)


def log(what):
    path = os.environ.get("FAKE_SIM_LOG")
    if path:
        with open(path, "a") as f:
            f.write(f"{what} {os.getpid()} {time.time():.6f}\n")


def write(out_dir, label, block, netuids, horizons, reached, value):
    subnets = {}
    for n in netuids:
        per = {}
        for h in horizons:
            if h in reached:
                per[str(h)] = {"alpha_yield_pct": value, "price_drop_pct": 0.25}
            else:
                per[str(h)] = {"alpha_yield_pct": None, "price_drop_pct": None, "reason": "not reached yet"}
        subnets[str(n)] = {"none": per}
    doc = {"meta": {"sim_block": block, "label": label, "horizons_reached": sorted(reached)}, "subnets": subnets}
    tmp = os.path.join(out_dir, f".sim-{label}.json.tmp")
    with open(tmp, "w") as f:
        json.dump(doc, f)
    os.replace(tmp, os.path.join(out_dir, f"sim-{label}.json"))


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("seed")
    ap.add_argument("decls")
    ap.add_argument("out_dir")
    for name in ("--label", "--blocks", "--horizons", "--scenario", "--oracle", "--corrections"):
        ap.add_argument(name, required=True)
    args = ap.parse_args()
    log("start")
    start_child()
    with open(args.seed) as f:
        seed = json.load(f)
    horizons = [int(h) for h in args.horizons.split(",")]
    assert int(args.blocks) == max(horizons) and args.scenario == "none" and args.oracle == "maintained"
    assert args.corrections == "on" and os.path.exists(args.decls)
    netuids = [n for n in seed["netuids"] if n != 0]
    value = float(os.environ.get("FAKE_SIM_YIELD", "1.5"))
    pause = float(os.environ.get("FAKE_SIM_SLEEP", "0.2"))
    if os.environ.get("FAKE_SIM_PARTIAL") == "1":
        write(args.out_dir, args.label, seed["block"], netuids, horizons, {horizons[0]}, value)
        time.sleep(pause)
    time.sleep(pause)
    code = int(os.environ.get("FAKE_SIM_EXIT", "0"))
    if code:
        print("fake simulation: something went wrong", file=sys.stderr)
        print("fake simulation: giving up", file=sys.stderr)
        log("end")
        return code
    write(args.out_dir, args.label, seed["block"], netuids, horizons, set(horizons), value)
    log("end")
    return 0


if __name__ == "__main__":
    sys.exit(main())
