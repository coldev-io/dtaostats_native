"""Health check of the block loop, for a container healthcheck. Standard library only, no network.

Exit 1 when OUT_DIR/dtaostats.json is missing, is older than MAX_AGE_SECONDS (by its mtime), cannot be
read as JSON, or has meta.stale true (the node refused requests, or the binary does not answer); else
0. A node on another runtime spec than this build is healthy while the files keep coming: the line
names both specs (meta.native_spec_mismatch). OUT_DIR comes from the environment, with the default of
config.py. Prints one line.
Run: python3 tools/loop/health.py
"""
import json
import os
import sys
import time

_HERE = os.path.dirname(os.path.abspath(__file__))
if _HERE not in sys.path:
    sys.path.insert(0, _HERE)
import config  # noqa: E402

MAX_AGE_SECONDS = 300
LATEST = "dtaostats.json"


def check(out_dir, now=None):
    """(exit code, one line)."""
    path = os.path.join(out_dir, LATEST)
    try:
        age = (time.time() if now is None else now) - os.stat(path).st_mtime
    except OSError:
        return 1, f"UNHEALTHY {path} is missing"
    if age > MAX_AGE_SECONDS:
        return 1, f"UNHEALTHY {path} is {age:.0f} s old (limit {MAX_AGE_SECONDS} s)"
    try:
        with open(path, "rb") as f:
            meta = json.loads(f.read()).get("meta") or {}
    except (OSError, ValueError, AttributeError):
        return 1, f"UNHEALTHY {path} is not a JSON object"
    if meta.get("stale") is True:
        return 1, f"UNHEALTHY stale since block {meta.get('stale_since')}: {meta.get('stale_reason')}"
    line = f"HEALTHY block {meta.get('block')}, file {age:.0f} s old"
    mismatch = meta.get("native_spec_mismatch")
    if isinstance(mismatch, dict):
        line += (f"; the node runs runtime spec {mismatch.get('node_spec')} since block {mismatch.get('since_block')}, "
                 f"this build spec {mismatch.get('build_spec')}: see meta.native_meter")
    return 0, line


def main():
    code, line = check(os.environ.get("OUT_DIR", config.DEFAULTS["OUT_DIR"]))
    print(line)
    return code


if __name__ == "__main__":
    sys.exit(main())
