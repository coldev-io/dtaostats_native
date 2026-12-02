"""The simulation, on its own cadence beside the per-block files.

At most one simulation process runs at a time, in the background, on a copy of the newest seed
(kept under OUT_DIR/sim/run-<block>/ until that process ends). Its command is SIM_CMD followed by
  <seed.json> <decls.txt> <out_dir> --label b<block> --blocks <max horizon> --horizons <h1,h2,...>
  --scenario none --oracle maintained --corrections on
and it writes <out_dir>/sim-b<block>.json:
  {"meta": {..., "sim_block": B, ...},
   "subnets": {"<netuid>": {"<scenario>": {"<h>": {"alpha_yield_pct": number or null,
                                                   "price_drop_pct": number or null,
                                                   "reason": text, only when a value is null}}}}}
The process may rewrite that file as each horizon is reached: a horizon not reached yet has both
values null with the reason "not reached yet", and meta.horizons_reached lists the reached ones.
Whenever the file changes (its mtime) and holds every configured horizon in this shape, the loop
carries it; when the process exits 0, its final file is carried. The carried result is saved as
OUT_DIR/sim/latest.json and loaded again at start, so a restart keeps publishing it. A failed run
logs one WARN line with its exit code and the end of its error output; the block files never wait
for a simulation.
"""
import json
import math
import os
import shutil
import subprocess
import threading
import time

SCENARIOS = ("none", "root", "root_miner")
LATEST = "latest.json"
NOT_REACHED = "not reached yet"


class BadResult(Exception):
    pass


def _strict_json(path):
    def no_constant(name):
        raise BadResult(f"{name} is not a JSON number")
    with open(path, "rb") as f:
        return json.loads(f.read().decode("utf-8"), parse_constant=no_constant)


def _number_or_null(x):
    return x is None or (isinstance(x, (int, float)) and not isinstance(x, bool) and math.isfinite(x))


def parse_result(doc, horizons):
    """{"sim_block": B, "subnets": {...}} keeping the configured horizons only; BadResult if the
    result does not hold every configured horizon in the agreed shape."""
    if not isinstance(doc, dict) or not isinstance(doc.get("meta"), dict):
        raise BadResult("no meta object")
    b = doc["meta"].get("sim_block")
    if not isinstance(b, int) or isinstance(b, bool) or b < 0:
        raise BadResult("meta.sim_block is not a block number")
    subnets = doc.get("subnets")
    if not isinstance(subnets, dict):
        raise BadResult("no subnets object")
    out = {}
    for netuid, per in subnets.items():
        if not netuid.isdigit() or not isinstance(per, dict):
            raise BadResult(f"subnet entry {netuid[:12]!r} is malformed")
        out[netuid] = {}
        for scenario, by_h in per.items():
            if scenario not in SCENARIOS or not isinstance(by_h, dict):
                raise BadResult(f"subnet {netuid}: scenario {scenario[:20]!r} is unknown or malformed")
            out[netuid][scenario] = {}
            for h in horizons:
                obj = by_h.get(str(h))
                if not isinstance(obj, dict):
                    raise BadResult(f"subnet {netuid} {scenario}: horizon {h} is missing")
                ay, pd = obj.get("alpha_yield_pct"), obj.get("price_drop_pct")
                if not (_number_or_null(ay) and _number_or_null(pd)):
                    raise BadResult(f"subnet {netuid} {scenario} {h}: a value is not a number or null")
                kept = {"alpha_yield_pct": ay, "price_drop_pct": pd}
                if ay is None or pd is None:
                    if not isinstance(obj.get("reason"), str):
                        raise BadResult(f"subnet {netuid} {scenario} {h}: a null value has no reason")
                    kept["reason"] = obj["reason"]
                out[netuid][scenario][str(h)] = kept
    if not out:
        raise BadResult("no subnet results")
    reached = doc["meta"].get("horizons_reached")
    if not (isinstance(reached, list) and all(isinstance(h, int) and h in horizons for h in reached)):
        reached = [h for h in horizons
                   if not any(obj.get("reason") == NOT_REACHED for per in out.values()
                              for by_h in per.values() for hh, obj in by_h.items() if hh == str(h))]
    return {"sim_block": b, "subnets": out, "horizons_reached": sorted(reached)}


class SimRunner:
    def __init__(self, cfg, nonet, decls_path, log, clock=time.monotonic):
        self.cmd, self.horizons, self.nonet, self.decls = tuple(cfg.sim_cmd), tuple(cfg.horizons), list(nonet), decls_path
        self.dir = os.path.join(cfg.out_dir, "sim")
        self.tmp = os.path.join(cfg.out_dir, "tmp")
        self.log, self.clock = log, clock
        self.proc = self.run = None
        self.current = None  # the newest finished simulation

    @property
    def enabled(self):
        return bool(self.cmd)

    @property
    def running(self):
        return self.proc is not None

    def load(self):
        """Load OUT_DIR/sim/latest.json, if any; clear run dirs a stopped process left behind."""
        os.makedirs(self.dir, exist_ok=True)
        for name in os.listdir(self.dir):
            if name.startswith("run-"):
                shutil.rmtree(os.path.join(self.dir, name), ignore_errors=True)
        path = os.path.join(self.dir, LATEST)
        if not os.path.exists(path):
            return None
        try:
            saved = _strict_json(path)
            sim = parse_result({"meta": {"sim_block": saved.get("sim_block"),
                                         "horizons_reached": saved.get("horizons_reached")},
                                "subnets": saved.get("subnets")}, self.horizons)
            sim["sim_s"] = float(saved["sim_s"])
            sim["label"] = str(saved.get("label"))
        except (OSError, ValueError, KeyError, TypeError, BadResult) as e:
            self.log.warning("the saved simulation %s is not used: %s", path, e)
            return None
        self.current = sim
        return sim

    def start(self, seed_path, block):
        """Start a simulation on a copy of this seed, unless one is running; True when started."""
        if not self.enabled or self.running:
            return False
        label = f"b{block}"
        run_dir = os.path.join(self.dir, f"run-{block}")
        shutil.rmtree(run_dir, ignore_errors=True)
        os.makedirs(run_dir)
        seed = os.path.join(run_dir, "seed.json")
        decls = os.path.join(run_dir, "decls.txt")
        shutil.copyfile(seed_path, seed)
        shutil.copyfile(self.decls, decls)
        out_dir = os.path.join(run_dir, "out")
        os.makedirs(out_dir)
        argv = [*self.nonet, *self.cmd, seed, decls, out_dir, "--label", label,
                "--blocks", str(max(self.horizons)), "--horizons", ",".join(str(h) for h in self.horizons),
                "--scenario", "none", "--oracle", "maintained", "--corrections", "on"]
        out = open(os.path.join(run_dir, "stdout.log"), "wb")
        err = open(os.path.join(run_dir, "stderr.log"), "wb")
        env = {**os.environ, "TMPDIR": self.tmp}
        try:
            proc = subprocess.Popen(argv, stdin=subprocess.DEVNULL, stdout=out, stderr=err, env=env,
                                    cwd=run_dir, start_new_session=True)
        except OSError as e:
            shutil.rmtree(run_dir, ignore_errors=True)
            self.log.warning("the simulation from block %d did not start: %s", block, e)
            return False
        finally:
            out.close()
            err.close()
        run = {"dir": run_dir, "label": label, "block": block, "t0": self.clock(), "t1": None, "out": out_dir,
               "result": os.path.join(out_dir, f"sim-{label}.json"), "mtime": None}

        def wait():
            proc.wait()
            run["t1"] = self.clock()

        threading.Thread(target=wait, daemon=True).start()
        self.proc, self.run = proc, run
        self.log.debug("simulation started from block %d (pid %d)", block, proc.pid)
        return True

    def poll(self):
        """'finished', 'failed', 'updated' (a running process rewrote its result) or None."""
        if self.proc is None:
            return None
        if self.proc.poll() is None or self.run["t1"] is None:
            return self._partial()
        proc, run = self.proc, self.run
        self.proc = self.run = None
        seconds = run["t1"] - run["t0"]
        try:
            if proc.returncode != 0:
                self.log.warning("the simulation from block %d failed: exit %d; error output ends: %s",
                                 run["block"], proc.returncode, self._tail(run))
                return "failed"
            try:
                sim = parse_result(_strict_json(run["result"]), self.horizons)
            except (OSError, ValueError, BadResult) as e:
                self.log.warning("the simulation from block %d exited 0 but its result is not used: %s",
                                 run["block"], e)
                return "failed"
            sim["sim_s"] = round(seconds, 3)
            sim["label"] = run["label"]
            self._save(sim)
            self.current = sim
            self.log.debug("simulation from block %d finished in %.1f s (sim_block %d)",
                           run["block"], seconds, sim["sim_block"])
            return "finished"
        finally:
            shutil.rmtree(run["dir"], ignore_errors=True)

    def _partial(self):
        """Carry the running process's result file when its mtime changed and it parses."""
        run = self.run
        try:
            mtime = os.stat(run["result"]).st_mtime_ns
        except OSError:
            return None
        if mtime == run["mtime"]:
            return None
        run["mtime"] = mtime
        try:
            sim = parse_result(_strict_json(run["result"]), self.horizons)
        except (OSError, ValueError, BadResult) as e:
            self.log.debug("the running simulation's result is not used yet: %s", e)
            return None
        sim["sim_s"] = round(self.clock() - run["t0"], 3)
        sim["label"] = run["label"]
        self._save(sim)
        self.current = sim
        return "updated"

    def stop(self):
        """End a running simulation (at loop exit) and remove its seed copy."""
        if self.proc is None:
            return
        try:
            self.proc.terminate()
            self.proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            self.proc.wait()
        except OSError:
            pass
        shutil.rmtree(self.run["dir"], ignore_errors=True)
        self.proc = self.run = None

    def _tail(self, run, lines=5, chars=400):
        try:
            with open(os.path.join(run["dir"], "stderr.log"), "rb") as f:
                text = f.read()[-4096:].decode("utf-8", "replace")
        except OSError:
            return "(no error output)"
        tail = " | ".join(ln.strip() for ln in text.strip().splitlines()[-lines:])
        return tail[-chars:] or "(no error output)"

    def _save(self, sim):
        data = json.dumps({"sim_block": sim["sim_block"], "sim_s": sim["sim_s"], "label": sim["label"],
                           "horizons": list(self.horizons), "horizons_reached": sim["horizons_reached"],
                           "subnets": sim["subnets"]},
                          sort_keys=True, separators=(",", ":"), allow_nan=False).encode()
        tmp = os.path.join(self.dir, f".{LATEST}.tmp-{os.getpid()}")
        with open(tmp, "wb") as f:
            f.write(data)
            f.flush()
            os.fsync(f.fileno())
        os.replace(tmp, os.path.join(self.dir, LATEST))
