"""The simulation, on its own cadence beside the per-block files.

At most one simulation process runs at a time, in the background, on a copy of the newest seed
(kept under OUT_DIR/sim/run-<block>/ until that process ends). Its command is SIM_CMD followed by
  <seed.json> <decls.txt> <out_dir> --label b<block> --blocks <max horizon> --horizons <h1,h2,...>
  --scenario none --oracle maintained --corrections on
and it writes, at the end, <out_dir>/sim-b<block>.json:
  {"meta": {..., "sim_block": B, "complete": true, "horizons": [h1, h2, ...], ...},
   "subnets": {"<netuid>": {"<scenario>": {"<h>": {"alpha_yield_pct": number or null,
                                                   "price_drop_pct": number or null,
                                                   "reason": text, only when a value is null}}}}}
With SIM_CMD empty (the default) the command is the forecast (forecast.py, FORECAST_STEP): it runs
both sell scenarios, root and root-miner, and writes only that one final file, with both scenarios'
cells and meta.forecast {step_k, mode, scenarios, seconds}; it writes no checkpoint, so its result
is carried only once it is complete.
Before that, as the run passes each horizon h, it writes a checkpoint <out_dir>/sim-b<block>.upto-<h>.json
in the same shape with meta.complete false, meta.horizons the horizons reached so far (the cells
of those only) and, from newer builds, meta.run_checks_pending (the end-of-run checks not run yet).
`simulate` writes each file once, under a temporary name first, then links it into place, and
writes no checkpoint once a check has failed: a checkpoint present under its own name is whole.
It is not yet checked: the run's end checks (drains against epochs, bucket conservation) come
after the last checkpoint, and a run that fails them exits non-zero with no final file.

A complete result is the final file of a run that exited 0, with meta.complete true (or the one
saved in OUT_DIR/sim/latest.json, marked complete). Once one is held it stays carried until the
next complete result replaces it: the checkpoints of later runs are not read. Only while no
complete result is held (a cold start, or nothing carried from latest.json) does the loop carry
the running process's newest file present (the final one, else the checkpoint of the highest
horizon), read whole with its signature (modification time, size and inode, of the open file once
read), never a temporary name;
a horizon it has not reached gets both values null with the reason "not reached yet",
meta.native_horizons_reached lists the reached ones, and meta.native_run_checks_pending repeats the
checkpoint's meta.run_checks_pending when it has one. So a fresh start fills in horizon by horizon,
and a later run never blanks a horizon. A final file may also be rewritten in place as horizons are
reached (with those reasons and meta.horizons_reached); each change is carried the same way. A
carried result's meta.sim_block must be the run's block. Only a complete result is saved to
latest.json, with "complete": true (loaded again at start, so a restart keeps publishing it); a
checkpoint never is, and a latest.json not marked complete (older builds of this loop saved
partial results there too) is not loaded. A run's final file whose meta.complete is not true is
not complete: it is not used, the same as a final file that does not parse.
When a run whose checkpoint was carried ends without a usable final file (a non-zero exit, no
file, a final file that is not complete or does not parse, the time limit), what was carried
before the run started is put back; when that was nothing, every cell is null with a reason that
the run's end checks did not pass. A failed run logs one WARN
line with its exit code, the end of its error output and what it put back; the block files never
wait for a simulation. When a run ends by itself, whatever is left of its process group gets
SIGKILL.
A run still going after SIM_MAX_SECONDS is stopped (its whole process group) and counts as failed.
After a failed run (an exit code not 0, an unusable result, a start that failed, the time limit)
the next start waits FIRST_RETRY_SECONDS, doubled after each further failure up to
MAX_RETRY_SECONDS, so a simulate command that keeps failing cannot start a run, nor its node read,
on every block; a finished run ends the wait.
"""
import json
import math
import os
import shutil
import signal
import subprocess
import threading
import time

SCENARIOS = ("none", "root", "root_miner", "root-miner")
LATEST = "latest.json"
NOT_REACHED = "not reached yet"
# Every cell, when a run whose checkpoints were carried at a cold start ends without passing its end checks.
NOT_CHECKED = ("the simulation from block {block} ended without a final result that passed its end checks "
               "({why}); the horizons it had reached are withdrawn")
FIRST_RETRY_SECONDS = 60.0  # the wait before the next start after a failed run; doubles per failure
MAX_RETRY_SECONDS = 3600.0
STOP_GRACE_SECONDS = 5  # between SIGTERM and SIGKILL when a run is stopped


class BadResult(Exception):
    pass


def _strict_bytes(data):
    def no_constant(name):
        raise BadResult(f"{name} is not a JSON number")
    return json.loads(data.decode("utf-8"), parse_constant=no_constant)


def _strict_json(path):
    with open(path, "rb") as f:
        return _strict_bytes(f.read())


def _wait_group(proc, end):
    """Wait until the process group led by proc is empty, or until the monotonic time `end`."""
    try:
        proc.wait(timeout=max(0.0, end - time.monotonic()))
    except subprocess.TimeoutExpired:
        return
    while time.monotonic() < end:
        try:
            os.killpg(proc.pid, 0)
        except OSError:
            return
        time.sleep(0.05)


def _kill_group(proc):
    """SIGKILL to whatever is left of the process group proc led (its own session: group id = pid)."""
    try:
        os.killpg(proc.pid, signal.SIGKILL)
    except OSError:
        pass  # the group is empty


def _number_or_null(x):
    return x is None or (isinstance(x, (int, float)) and not isinstance(x, bool) and math.isfinite(x))


def parse_result(doc, horizons, block=None, complete=False):
    """{"sim_block": B, "subnets": {...}, "horizons_reached": [...]} keeping the configured horizons
    only; BadResult if the result does not hold every configured horizon in the agreed shape, or (with
    `block`) if its meta.sim_block is not that block, or (with complete=True: a run's final file, or
    the saved result) if its meta.complete is not true. A checkpoint (meta.complete false) holds only
    the horizons its meta.horizons lists, each a configured one: those are the reached ones (meta.horizons
    wins over any meta.horizons_reached), and every other configured horizon is filled in with both
    values null and the reason "not reached yet". A checkpoint's meta.run_checks_pending, when it has
    one (a list of names), is kept as "run_checks_pending"."""
    if not isinstance(doc, dict) or not isinstance(doc.get("meta"), dict):
        raise BadResult("no meta object")
    if complete and doc["meta"].get("complete") is not True:
        raise BadResult("not complete: its meta.complete is not true")
    b = doc["meta"].get("sim_block")
    if not isinstance(b, int) or isinstance(b, bool) or b < 0:
        raise BadResult("meta.sim_block is not a block number")
    if block is not None and b != block:
        raise BadResult(f"meta.sim_block is {b}, not the run's block {block}")
    subnets = doc.get("subnets")
    if not isinstance(subnets, dict):
        raise BadResult("no subnets object")
    upto = pending = None  # the horizons a checkpoint holds; the end checks it says are not run yet
    if doc["meta"].get("complete") is False:
        hs = doc["meta"].get("horizons")
        if not (isinstance(hs, list) and hs
                and all(isinstance(h, int) and not isinstance(h, bool) and h in horizons for h in hs)):
            raise BadResult("a checkpoint's meta.horizons is not a list of configured horizons")
        upto = set(hs)
        pending = doc["meta"].get("run_checks_pending")
        if pending is not None and not (isinstance(pending, list)
                                        and all(isinstance(x, str) and x for x in pending)):
            raise BadResult("a checkpoint's meta.run_checks_pending is not a list of names")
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
                if upto is not None and h not in upto:
                    out[netuid][scenario][str(h)] = {"alpha_yield_pct": None, "price_drop_pct": None,
                                                     "reason": NOT_REACHED}
                    continue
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
    reached = sorted(upto) if upto is not None else doc["meta"].get("horizons_reached")
    if not (isinstance(reached, list) and all(isinstance(h, int) and h in horizons for h in reached)):
        reached = [h for h in horizons
                   if not any(obj.get("reason") == NOT_REACHED for per in out.values()
                              for by_h in per.values() for hh, obj in by_h.items() if hh == str(h))]
    sim = {"sim_block": b, "subnets": out, "horizons_reached": sorted(reached)}
    if upto is not None and pending is not None:
        sim["run_checks_pending"] = list(pending)
    fc = doc["meta"].get("forecast")
    if fc is not None:  # the forecast's own meta (forecast.py): its step, engine and scenarios
        step = fc.get("step_k") if isinstance(fc, dict) else None
        if not (isinstance(step, int) and not isinstance(step, bool) and step >= 1
                and fc.get("mode") in ("fast", "exact") and isinstance(fc.get("scenarios"), list)
                and all(isinstance(x, str) for x in fc["scenarios"])):
            raise BadResult("meta.forecast is malformed")
        sim["forecast"] = {"step_k": step, "mode": fc["mode"], "scenarios": list(fc["scenarios"])}
    return sim


class SimRunner:
    def __init__(self, cfg, nonet, decls_path, log, clock=time.monotonic):
        self.cmd, self.horizons, self.nonet, self.decls = tuple(cfg.sim_cmd), tuple(cfg.horizons), list(nonet), decls_path
        self.dir = os.path.join(cfg.out_dir, "sim")
        self.tmp = os.path.join(cfg.out_dir, "tmp")
        self.log, self.clock = log, clock
        self.max_seconds = cfg.sim_max_seconds
        self.proc = self.run = None
        self.current = None  # the carried result: complete (current["complete"]) or a running process's
        self.failures = 0  # failed runs since the last finished one
        self.retry_at = None  # clock time before which no run starts (after a failure)

    @property
    def enabled(self):
        return bool(self.cmd)

    @property
    def running(self):
        return self.proc is not None

    @property
    def ready(self):
        """True when a run may start now: on, none running, and not in the wait after a failure."""
        return (self.enabled and not self.running
                and (self.retry_at is None or self.clock() >= self.retry_at))

    def _failed(self):
        """Count a failed run and set the wait before the next start; the wait in seconds."""
        self.failures += 1
        wait = min(MAX_RETRY_SECONDS, FIRST_RETRY_SECONDS * 2 ** (self.failures - 1))
        self.retry_at = self.clock() + wait
        return wait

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
            if not isinstance(saved, dict):
                raise BadResult("it is not a JSON object")
            meta = {"sim_block": saved.get("sim_block"), "complete": saved.get("complete"),
                    "horizons_reached": saved.get("horizons_reached")}
            if saved.get("forecast") is not None:
                meta["forecast"] = saved["forecast"]
            sim = parse_result({"meta": meta, "subnets": saved.get("subnets")}, self.horizons, complete=True)
            sim["sim_s"] = float(saved["sim_s"])
            sim["label"] = str(saved.get("label"))
            sim["complete"] = True  # only a complete result is saved
        except (OSError, ValueError, KeyError, TypeError, BadResult) as e:
            self.log.warning("the saved simulation %s is not used: %s", path, e)
            return None
        self.current = sim
        return sim

    def start(self, seed_path, block, node_spec=None):
        """Start a simulation on a copy of this seed, unless one is running or a failure's wait is on;
        True when started. node_spec: the node's runtime spec when it is not this build's; the run is
        then told to accept it (NATIVE_NODE_SPEC), as the step is."""
        if not self.ready:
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
        env = {k: v for k, v in os.environ.items() if k != "NATIVE_NODE_SPEC"}
        env["TMPDIR"] = self.tmp
        if node_spec is not None:
            env["NATIVE_NODE_SPEC"] = str(node_spec)
        try:
            proc = subprocess.Popen(argv, stdin=subprocess.DEVNULL, stdout=out, stderr=err, env=env,
                                    cwd=run_dir, start_new_session=True)
        except OSError as e:
            shutil.rmtree(run_dir, ignore_errors=True)
            self.log.warning("the simulation from block %d did not start: %s; the next start in %g s",
                             block, e, self._failed())
            return False
        finally:
            out.close()
            err.close()
        run = {"dir": run_dir, "label": label, "block": block, "t0": self.clock(), "t1": None, "out": out_dir,
               "result": os.path.join(out_dir, f"sim-{label}.json"), "seen": None,
               "upto": [os.path.join(out_dir, f"sim-{label}.upto-{h}.json") for h in sorted(self.horizons, reverse=True)],
               "before": self.current, "carried": False}  # what to put back if a carried checkpoint fails

        def wait():
            proc.wait()
            run["t1"] = self.clock()

        threading.Thread(target=wait, daemon=True).start()
        self.proc, self.run = proc, run
        self.log.debug("simulation started from block %d (pid %d)", block, proc.pid)
        return True

    def poll(self):
        """'finished', 'failed', 'updated' (a running process wrote a newer result: a checkpoint, or
        its final file rewritten) or None."""
        if self.proc is None:
            return None
        if self.proc.poll() is None or self.run["t1"] is None:
            seconds = self.clock() - self.run["t0"]
            if seconds <= self.max_seconds:
                return self._partial()
            run = self.run
            self.stop()
            put_back = self._withdraw(run, f"stopped after {seconds:.0f} s", seconds)
            self.log.warning("the simulation from block %d was stopped after %.0f s (SIM_MAX_SECONDS=%d); "
                             "%sthe next start in %g s", run["block"], seconds, self.max_seconds, put_back,
                             self._failed())
            return "failed"
        proc, run = self.proc, self.run
        self.proc = self.run = None
        _kill_group(proc)  # the run ended by itself: nothing it started outlives it
        seconds = run["t1"] - run["t0"]
        try:
            if proc.returncode != 0:
                put_back = self._withdraw(run, f"exit {proc.returncode}", seconds)
                self.log.warning("the simulation from block %d failed: exit %d; error output ends: %s; "
                                 "%sthe next start in %g s", run["block"], proc.returncode, self._tail(run),
                                 put_back, self._failed())
                return "failed"
            try:
                sim = parse_result(_strict_json(run["result"]), self.horizons, run["block"], complete=True)
            except (OSError, ValueError, BadResult) as e:
                put_back = self._withdraw(run, "exit 0 with no usable final file", seconds)
                self.log.warning("the simulation from block %d exited 0 but its result is not used: %s; "
                                 "%sthe next start in %g s", run["block"], e, put_back, self._failed())
                return "failed"
            sim["sim_s"] = round(seconds, 3)
            sim["label"] = run["label"]
            sim["complete"] = True
            self._save(sim)
            self.current = sim
            self.failures, self.retry_at = 0, None
            self.log.debug("simulation from block %d finished in %.1f s (sim_block %d)",
                           run["block"], seconds, sim["sim_block"])
            return "finished"
        finally:
            shutil.rmtree(run["dir"], ignore_errors=True)

    def _withdraw(self, run, why, seconds):
        """A run ended without a usable final file: if a result of its own is carried (a checkpoint,
        or a final file read while it ran), put back what was carried before it started, or, when that
        was nothing, the same subnets with every cell null and the reason NOT_CHECKED. The text for
        the WARN line ("" when nothing of the run was carried)."""
        if not run.get("carried") or self.current is None or self.current.get("complete"):
            return ""
        before = run.get("before")
        if before is not None:
            self.current = before
            return (f"its carried result is withdrawn and the simulation from block {before['sim_block']} "
                    "is carried again; ")
        cell = {"alpha_yield_pct": None, "price_drop_pct": None,
                "reason": NOT_CHECKED.format(block=run["block"], why=why)}
        self.current = {"sim_block": run["block"], "horizons_reached": [], "sim_s": round(seconds, 3),
                        "label": run["label"], "complete": False,
                        "subnets": {n: {s: {str(h): dict(cell) for h in self.horizons} for s in per}
                                    for n, per in self.current["subnets"].items()}}
        return "its carried result is withdrawn: every horizon is null until a run passes its end checks; "

    def _newest(self, run):
        """(path, stat) of the newest result file of the running process: its final file, else the
        checkpoint of the highest horizon present; (None, None) when there is none yet. Only these
        exact names are looked at, never a temporary one."""
        for path in [run["result"], *run.get("upto", ())]:
            try:
                return path, os.stat(path)
            except OSError:
                continue
        return None, None

    def _partial(self):
        """While no complete result is held: carry the running process's newest result file (_newest)
        when it changed since it was last read and it parses (with the run's sim_block). The file's
        bytes are read first and their signature (path, modification time, size and inode, of the
        open file once read) is kept, parsed or not: a file being written is read again as soon as it
        changes, a new checkpoint is read as soon as it lands, and a file read whole is not parsed
        twice. What is carried here is not complete and is not saved."""
        run = self.run
        if self.current is not None and self.current.get("complete"):
            return None  # a complete result stays carried until the next complete result
        path, st = self._newest(run)
        if path is None or (path, st.st_mtime_ns, st.st_size, st.st_ino) == run["seen"]:
            return None
        try:
            with open(path, "rb") as f:
                data = f.read()
                after = os.fstat(f.fileno())
        except OSError:
            return None
        run["seen"] = (path, after.st_mtime_ns, len(data), after.st_ino)
        try:
            sim = parse_result(_strict_bytes(data), self.horizons, run["block"])
        except (ValueError, BadResult) as e:
            self.log.debug("the running simulation's result is not used yet: %s", e)
            return None
        sim["sim_s"] = round(self.clock() - run["t0"], 3)
        sim["label"] = run["label"]
        sim["complete"] = False
        self.current = sim
        run["carried"] = True
        return "updated"

    def stop(self):
        """End a running simulation (at loop exit, or past its time limit) and remove its seed copy:
        SIGTERM to its whole process group; then, once the group is empty or STOP_GRACE_SECONDS have
        passed, SIGKILL to whatever is left of the group, even when the first process has exited (a
        child that ignores SIGTERM does not outlive the run)."""
        if self.proc is None:
            return
        proc = self.proc
        end = time.monotonic() + STOP_GRACE_SECONDS
        for sig in (signal.SIGTERM, signal.SIGKILL):
            try:
                os.killpg(proc.pid, sig)  # the run has its own session, so its group id is its pid
            except OSError:
                break  # no process is left in the group
            if sig == signal.SIGTERM:
                _wait_group(proc, end)
        try:
            proc.wait(timeout=STOP_GRACE_SECONDS)
        except subprocess.TimeoutExpired:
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
        saved = {"complete": True,  # load() takes only a file marked complete
                 "sim_block": sim["sim_block"], "sim_s": sim["sim_s"], "label": sim["label"],
                 "horizons": list(self.horizons), "horizons_reached": sim["horizons_reached"],
                 "subnets": sim["subnets"]}
        if sim.get("forecast") is not None:
            saved["forecast"] = sim["forecast"]
        data = json.dumps(saved,
                          sort_keys=True, separators=(",", ":"), allow_nan=False).encode()
        tmp = os.path.join(self.dir, f".{LATEST}.tmp-{os.getpid()}")
        with open(tmp, "wb") as f:
            f.write(data)
            f.flush()
            os.fsync(f.fileno())
        os.replace(tmp, os.path.join(self.dir, LATEST))
