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
Before that, as the run passes each horizon h, it writes a checkpoint <out_dir>/sim-b<block>.upto-<h>.json
in the same shape with meta.complete false and meta.horizons the horizons reached so far (the
cells of those only). `simulate` writes each file once, under a temporary name first, then links it
into place, and writes no checkpoint once a check has failed: a checkpoint present under its own
name is whole and safe to publish. While the process runs, the loop carries the newest of these
files present (the final one, else the checkpoint of the highest horizon), read whole with its
signature (modification time, size and inode, of the open file once read), never a temporary name;
a horizon the carried file has not reached gets both values null with the reason "not reached
yet", and meta.native_horizons_reached lists the reached ones. So each horizon is published at the
first block after the run passes it, long before the whole run ends. A final file may also be
rewritten in place as horizons are reached (with those reasons and meta.horizons_reached); each
change is carried. When the process exits 0, its final file is carried. The carried result is saved
as OUT_DIR/sim/latest.json and loaded again at start, so a restart keeps publishing it. A failed run
logs one WARN line with its exit code and the end of
its error output; the block files never wait for a simulation.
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

SCENARIOS = ("none", "root", "root_miner")
LATEST = "latest.json"
NOT_REACHED = "not reached yet"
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


def _number_or_null(x):
    return x is None or (isinstance(x, (int, float)) and not isinstance(x, bool) and math.isfinite(x))


def parse_result(doc, horizons):
    """{"sim_block": B, "subnets": {...}, "horizons_reached": [...]} keeping the configured horizons
    only; BadResult if the result does not hold every configured horizon in the agreed shape. A
    checkpoint (meta.complete false) holds only the horizons its meta.horizons lists, each a
    configured one: those are the reached ones, and every other configured horizon is filled in with
    both values null and the reason "not reached yet"."""
    if not isinstance(doc, dict) or not isinstance(doc.get("meta"), dict):
        raise BadResult("no meta object")
    b = doc["meta"].get("sim_block")
    if not isinstance(b, int) or isinstance(b, bool) or b < 0:
        raise BadResult("meta.sim_block is not a block number")
    subnets = doc.get("subnets")
    if not isinstance(subnets, dict):
        raise BadResult("no subnets object")
    upto = None  # the horizons a checkpoint holds
    if doc["meta"].get("complete") is False:
        hs = doc["meta"].get("horizons")
        if not (isinstance(hs, list) and hs
                and all(isinstance(h, int) and not isinstance(h, bool) and h in horizons for h in hs)):
            raise BadResult("a checkpoint's meta.horizons is not a list of configured horizons")
        upto = set(hs)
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
    return {"sim_block": b, "subnets": out, "horizons_reached": sorted(reached)}


class SimRunner:
    def __init__(self, cfg, nonet, decls_path, log, clock=time.monotonic):
        self.cmd, self.horizons, self.nonet, self.decls = tuple(cfg.sim_cmd), tuple(cfg.horizons), list(nonet), decls_path
        self.dir = os.path.join(cfg.out_dir, "sim")
        self.tmp = os.path.join(cfg.out_dir, "tmp")
        self.log, self.clock = log, clock
        self.max_seconds = cfg.sim_max_seconds
        self.proc = self.run = None
        self.current = None  # the newest finished simulation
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
        """Start a simulation on a copy of this seed, unless one is running or a failure's wait is on;
        True when started."""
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
        env = {**os.environ, "TMPDIR": self.tmp}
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
               "upto": [os.path.join(out_dir, f"sim-{label}.upto-{h}.json") for h in sorted(self.horizons, reverse=True)]}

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
            block = self.run["block"]
            self.stop()
            self.log.warning("the simulation from block %d was stopped after %.0f s (SIM_MAX_SECONDS=%d); "
                             "the next start in %g s", block, seconds, self.max_seconds, self._failed())
            return "failed"
        proc, run = self.proc, self.run
        self.proc = self.run = None
        seconds = run["t1"] - run["t0"]
        try:
            if proc.returncode != 0:
                self.log.warning("the simulation from block %d failed: exit %d; error output ends: %s; "
                                 "the next start in %g s", run["block"], proc.returncode, self._tail(run),
                                 self._failed())
                return "failed"
            try:
                sim = parse_result(_strict_json(run["result"]), self.horizons)
            except (OSError, ValueError, BadResult) as e:
                self.log.warning("the simulation from block %d exited 0 but its result is not used: %s; "
                                 "the next start in %g s", run["block"], e, self._failed())
                return "failed"
            sim["sim_s"] = round(seconds, 3)
            sim["label"] = run["label"]
            self._save(sim)
            self.current = sim
            self.failures, self.retry_at = 0, None
            self.log.debug("simulation from block %d finished in %.1f s (sim_block %d)",
                           run["block"], seconds, sim["sim_block"])
            return "finished"
        finally:
            shutil.rmtree(run["dir"], ignore_errors=True)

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
        """Carry the running process's newest result file (_newest) when it changed since it was last
        read and it parses. The file's bytes are read first and their signature (path, modification
        time, size and inode, of the open file once read) is kept, parsed or not: a file being written
        is read again as soon as it changes, a new checkpoint is read as soon as it lands, and a file
        read whole is not parsed twice."""
        run = self.run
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
            sim = parse_result(_strict_bytes(data), self.horizons)
        except (ValueError, BadResult) as e:
            self.log.debug("the running simulation's result is not used yet: %s", e)
            return None
        sim["sim_s"] = round(self.clock() - run["t0"], 3)
        sim["label"] = run["label"]
        self._save(sim)
        self.current = sim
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
