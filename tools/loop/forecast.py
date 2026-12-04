"""The forecast of one update: both sell scenarios from one seed, as one simulation result.

simrunner.py runs this when SIM_CMD is empty (the default), with the arguments it gives a simulate
command, behind the binary and the step:
  forecast.py <BIN> <step> <seed.json> <decls.txt> <out_dir> --label L --blocks N --horizons h1,h2,...
              --scenario <any> [the other simulate options, passed on as they are]
It runs "<BIN> simulate" once per scenario, one after the other, each into its own folder, with the
given --scenario replaced:
  miners_hold = --scenario root        root sells its alpha dividends at each epoch drain; the
                                       validators keep their weights; the miners keep their alpha
  miners_sell = --scenario root-miner  the same, and the miners sell their alpha at each drain
and with --engine fast --step <step> when the step is above 1 (step 1 = the exact engine: the
runtime's whole block hook every block, the verify mode). Each run must exit 0 and leave a final
file whose meta.complete is true. Then one file is written, under a temporary name first and then
renamed into place: <out_dir>/sim-<L>.json =
  {"meta": {"sim_block", "complete": true, "horizons", "blocks_run",
            "forecast": {"step_k", "mode": "fast" or "exact", "scenarios": ["miners_hold", "miners_sell"],
                         "seconds": {"miners_hold": s, "miners_sell": s}}},
   "subnets": {"<netuid>": {"root": {<h>: cell}, "root-miner": {<h>: cell}}}}
with each scenario's cells as simulate wrote them. A failure of either run: one line on stderr
naming the scenario, the run's exit code and the end of its error output; exit 1; no file.
"""
import json
import os
import subprocess
import sys
import time

SCENARIOS = (("miners_hold", "root"), ("miners_sell", "root-miner"))


def fail(text):
    print(f"forecast: {text}", file=sys.stderr)
    return 1


def option(args, name):
    """The value after `name` in args; None when absent."""
    for i, a in enumerate(args[:-1]):
        if a == name:
            return args[i + 1]
    return None


def without(args, name):
    """args less `name` and its value."""
    out, i = [], 0
    while i < len(args):
        if args[i] == name and i + 1 < len(args):
            i += 2
            continue
        out.append(args[i])
        i += 1
    return out


def tail(path, chars=300):
    try:
        with open(path, "rb") as f:
            text = f.read()[-4096:].decode("utf-8", "replace")
    except OSError:
        return "(no error output)"
    return " | ".join(ln.strip() for ln in text.strip().splitlines()[-3:])[-chars:] or "(no error output)"


def main(argv):
    if len(argv) < 5:
        return fail("usage: forecast.py <BIN> <step> <seed.json> <decls.txt> <out_dir> --label L ...")
    binary, step_text, seed, decls, out_dir, rest = argv[0], argv[1], argv[2], argv[3], argv[4], argv[5:]
    if not step_text.isdigit() or int(step_text) < 1:
        return fail(f"the step {step_text!r} is not a positive block count")
    step = int(step_text)
    label = option(rest, "--label")
    if not label:
        return fail("no --label")
    rest = without(rest, "--scenario")
    engine = ["--engine", "fast", "--step", str(step)] if step > 1 else []
    merged, seconds, meta0 = {}, {}, None
    for name, scenario in SCENARIOS:
        d = os.path.join(out_dir, name)
        os.makedirs(d, exist_ok=True)
        err = os.path.join(d, "stderr.log")
        t0 = time.monotonic()
        with open(os.path.join(d, "stdout.log"), "wb") as o, open(err, "wb") as e:
            rc = subprocess.run([binary, "simulate", seed, decls, d, *rest, "--scenario", scenario, *engine],
                                stdin=subprocess.DEVNULL, stdout=o, stderr=e).returncode
        seconds[name] = round(time.monotonic() - t0, 3)
        if rc != 0:
            return fail(f"{name} (--scenario {scenario}) exited {rc}: {tail(err)}")
        try:
            with open(os.path.join(d, f"sim-{label}.json"), "rb") as f:
                doc = json.loads(f.read().decode("utf-8"))
        except (OSError, ValueError) as x:
            return fail(f"{name} (--scenario {scenario}) left no usable final file: {x}")
        meta = doc.get("meta") if isinstance(doc, dict) else None
        if not isinstance(meta, dict) or meta.get("complete") is not True or not isinstance(doc.get("subnets"), dict):
            return fail(f"{name} (--scenario {scenario}): its final file is not complete")
        if meta0 is not None and meta.get("sim_block") != meta0.get("sim_block"):
            return fail(f"{name}: sim_block {meta.get('sim_block')} is not {meta0.get('sim_block')}")
        meta0 = meta0 or meta
        for n, per in doc["subnets"].items():
            cells = per.get(scenario) if isinstance(per, dict) else None
            if not isinstance(cells, dict):
                return fail(f"{name}: subnet {n[:12]} has no {scenario} cells")
            merged.setdefault(n, {})[scenario] = cells
    out = {"meta": {"sim_block": meta0.get("sim_block"), "complete": True, "horizons": meta0.get("horizons"),
                    "blocks_run": meta0.get("blocks_run"),
                    "forecast": {"step_k": step, "mode": "fast" if step > 1 else "exact",
                                 "scenarios": [name for name, _ in SCENARIOS], "seconds": seconds}},
           "subnets": merged}
    final = os.path.join(out_dir, f"sim-{label}.json")
    tmp = final + f".tmp-{os.getpid()}"
    with open(tmp, "w") as f:
        json.dump(out, f, allow_nan=False)
    os.replace(tmp, final)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
