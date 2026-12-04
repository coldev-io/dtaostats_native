"""A stand-in for the simulate command in the loop tests: it writes a result in the agreed shape.

Usage (as the loop calls it): fake_sim.py <seed.json> <decls.txt> <out_dir> --label L --blocks N
  --horizons h1,h2,... --scenario none --oracle maintained --corrections on
Environment:
  FAKE_SIM_SLEEP    seconds to sleep before the result (default 0.2)
  FAKE_SIM_EXIT     exit code; not 0 = fail after writing two lines to stderr (default 0)
  FAKE_SIM_LOG      a file to append "start <pid> <time>" and "end <pid> <time>" lines to
  FAKE_SIM_PARTIAL  "1" = first write a result with only the first horizon reached, then the full one
  FAKE_SIM_UPTO     "1" = write as simulate does: a checkpoint sim-<label>.upto-<h>.json per horizon, then
                    the final file, each write-once; with FAKE_SIM_GATE (a folder) each waits for its
                    gate file there (go-<h>, then go-final). The yield of horizon h is FAKE_SIM_YIELD + h/1e6.
                    With FAKE_SIM_EXIT not 0, the run fails its end checks after the last checkpoint (and
                    go-final): the two stderr lines, that exit code, and no final file
  FAKE_SIM_CHECKS   the checkpoints' meta.run_checks_pending, comma-separated (default
                    "drains_vs_epochs,bucket_conservation"); "" = no such key (an older simulate)
  FAKE_SIM_FINAL_BLOCK  the final file's meta.sim_block in the checkpoint mode (default: the seed's block)
  FAKE_SIM_FINAL_COMPLETE  the final file's meta.complete, in both modes: "true" (the default), "false",
                    or "absent" (no such key); an earlier write of the final file in place
                    (FAKE_SIM_PARTIAL) has no such key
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


def final_meta(meta):
    """The final file's meta, with meta.complete as FAKE_SIM_FINAL_COMPLETE says."""
    how = os.environ.get("FAKE_SIM_FINAL_COMPLETE", "true")
    if how not in ("true", "false", "absent"):
        raise SystemExit(f"FAKE_SIM_FINAL_COMPLETE={how!r}")
    if how != "absent":
        meta["complete"] = how == "true"
    return meta


def write(out_dir, label, block, netuids, horizons, reached, value, final=False):
    subnets = {}
    for n in netuids:
        per = {}
        for h in horizons:
            if h in reached:
                per[str(h)] = {"alpha_yield_pct": value, "price_drop_pct": 0.25}
            else:
                per[str(h)] = {"alpha_yield_pct": None, "price_drop_pct": None, "reason": "not reached yet"}
        subnets[str(n)] = {"none": per}
    meta = {"sim_block": block, "label": label, "horizons_reached": sorted(reached)}
    doc = {"meta": final_meta(meta) if final else meta, "subnets": subnets}
    tmp = os.path.join(out_dir, f".sim-{label}.json.tmp")
    with open(tmp, "w") as f:
        json.dump(doc, f)
    os.replace(tmp, os.path.join(out_dir, f"sim-{label}.json"))


def write_once(path, doc):
    """As simulate writes a result: to <path>.tmp first, then linked to path (write-once)."""
    with open(path + ".tmp", "x") as f:
        json.dump(doc, f)
    os.link(path + ".tmp", path)
    os.unlink(path + ".tmp")


def gate(name):
    """With FAKE_SIM_GATE (a folder), wait until the file of that name is there (at most 60 s)."""
    folder = os.environ.get("FAKE_SIM_GATE")
    if not folder:
        return
    end = time.monotonic() + 60
    while not os.path.exists(os.path.join(folder, name)):
        if time.monotonic() > end:
            sys.exit(4)
        time.sleep(0.02)


def fail(code):
    print("fake simulation: something went wrong", file=sys.stderr)
    print("fake simulation: giving up", file=sys.stderr)
    log("end")
    return code


def write_checkpoints(out_dir, label, block, netuids, horizons, value):
    """simulate's way: sim-<label>.upto-<h>.json at each horizon (complete false, the horizons so far,
    their cells only, and the end checks not run yet), then the end checks and the final
    sim-<label>.json (complete true, unless FAKE_SIM_FINAL_COMPLETE says otherwise). Each waits for its gate file (go-<h>, then go-final) when
    FAKE_SIM_GATE is set. With FAKE_SIM_EXIT not 0 the end checks fail: no final file, that exit code."""
    checks = os.environ.get("FAKE_SIM_CHECKS", "drains_vs_epochs,bucket_conservation")
    for i, h in enumerate(horizons):
        gate(f"go-{h}")
        so_far = horizons[:i + 1]
        cells = {str(n): {"none": {str(x): {"alpha_yield_pct": value + x / 1e6, "price_drop_pct": 0.25}
                                   for x in so_far}} for n in netuids}
        meta = {"complete": False, "sim_block": block, "horizons": so_far, "blocks_run": h}
        if checks:
            meta["run_checks_pending"] = checks.split(",")
        write_once(os.path.join(out_dir, f"sim-{label}.upto-{h}.json"), {"meta": meta, "subnets": cells})
    gate("go-final")
    code = int(os.environ.get("FAKE_SIM_EXIT", "0"))
    if code:
        return fail(code)
    cells = {str(n): {"none": {str(x): {"alpha_yield_pct": value + x / 1e6, "price_drop_pct": 0.25}
                               for x in horizons}} for n in netuids}
    final_block = int(os.environ.get("FAKE_SIM_FINAL_BLOCK", block))
    write_once(os.path.join(out_dir, f"sim-{label}.json"),
               {"meta": final_meta({"sim_block": final_block, "horizons": horizons, "blocks_run": horizons[-1]}),
                "subnets": cells})
    log("end")
    return 0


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
    if os.environ.get("FAKE_SIM_UPTO") == "1":
        return write_checkpoints(args.out_dir, args.label, seed["block"], netuids, horizons, value)
    if os.environ.get("FAKE_SIM_PARTIAL") == "1":
        write(args.out_dir, args.label, seed["block"], netuids, horizons, {horizons[0]}, value)
        time.sleep(pause)
    time.sleep(pause)
    code = int(os.environ.get("FAKE_SIM_EXIT", "0"))
    if code:
        return fail(code)
    write(args.out_dir, args.label, seed["block"], netuids, horizons, set(horizons), value, final=True)
    log("end")
    return 0


if __name__ == "__main__":
    sys.exit(main())
