"""A fake node for the drills: tools/loop/fake_node.py with three additions, and without its
--refuse-from and --posts-log.

  --chain N        serve N consecutive blocks built from the one --seed, the head moving one block
                   every --block-seconds (the plain node serves one block per seed file);
  --addon FILE     merge the kv of FILE (a recorded add-on read, such as the gamma add-on of the
                   same block) into the served storage;
  --spec-file F    while F holds a number, every block reports that runtime spec version, and its
                   System.LastRuntimeUpgrade holds that spec, as after a real upgrade; without the
                   file, each block reports its seed's own. A drill writes or removes F while the
                   node runs, to make the node change runtime version and change back.

The rest of this text is the plain node's.

A fake node for tests and local smoke runs: JSON-RPC answers from seed files, no chain behind it.

It serves the reads the loop makes: chain_getFinalizedHead, chain_getHeader, chain_getBlockHash,
state_getRuntimeVersion, state_getKeysPaged, state_queryStorageAt, state_getStorage, state_call (the
two runtime API answers of each block) and batches of them. A block's storage is the kv of a seed
file; a key whose value is null there is absent.

In tests the node is used in-process (InProcessTransport). From the command line it listens on
127.0.0.1 only and its finalized head steps through the given seeds in order, one every
--block-seconds:

  python3 tools/loop/fake_node.py --seed <seed.json> [--seed <seed2.json> ...] --port N

--port 0 picks a free port; the first output line is "LISTEN 127.0.0.1:<port> ...".
"""
import argparse
import hashlib
import http.server
import json
import os
import sys
import threading
import time

_HERE = os.path.dirname(os.path.abspath(__file__))
_LOOP = os.path.join(os.path.dirname(_HERE), "loop")  # seeder.py lives with the loop
if _LOOP not in sys.path:
    sys.path.insert(0, _LOOP)
import seeder  # noqa: E402

BIND = "127.0.0.1"  # the only address the command line listens on
TIMESTAMP_BASE_MS = 1_796_183_253_104  # Timestamp.Now given to a fixture block that lacks it


# The two runtime API answers a served block gives unless told otherwise: a block emission of
# FAKE_BLOCK_EMISSION rao (SCALE u64) and no subnet to prune (SCALE Option::None).
FAKE_BLOCK_EMISSION = 1_000_000_000
# System.LastRuntimeUpgrade, which an overridden spec rewrites (SCALE: compact(spec) ++ the spec name).
LRU_KEY = "0x" + seeder.prefix("System", "LastRuntimeUpgrade").hex()


def lru_value(spec):
    """The LastRuntimeUpgrade value after an upgrade to `spec` (64 <= spec < 16384)."""
    name = b"node-subtensor"
    return "0x" + (((spec << 2) | 1).to_bytes(2, "little") + bytes([len(name) << 2]) + name).hex()


def api_answers(block_emission=FAKE_BLOCK_EMISSION, subnet_to_prune=None):
    prune = "0x00" if subnet_to_prune is None else "0x01" + subnet_to_prune.to_bytes(2, "little").hex()
    return {seeder.BLOCK_EMISSION_API: "0x" + block_emission.to_bytes(8, "little").hex(),
            seeder.SUBNET_TO_PRUNE_API: prune}


def block_from_seed(seed, spec_version=None, timestamp_ms=None, api=None):
    """One served block from a seed: its header fields, its present keys and its API answers."""
    store = {k: v for k, v in seed["kv"].items() if v is not None}
    if seeder.TIMESTAMP_NOW not in store:
        ms = TIMESTAMP_BASE_MS if timestamp_ms is None else timestamp_ms
        store[seeder.TIMESTAMP_NOW] = "0x" + ms.to_bytes(8, "little").hex()
    return {"number": seed["block"], "hash": seed["hash"], "parent": seed["parent"],
            "state_root": seed.get("state_root") or "0x" + "00" * 32,
            "spec_version": seed["spec_version"] if spec_version is None else spec_version,
            "store": store, "keys": sorted(store), "api": api or api_answers()}


def chain_from_seed(seed, count):
    """`count` consecutive blocks that all hold the seed's storage: the first is the seed's own block,
    the others get made-up hashes, 12 s apart in Timestamp.Now."""
    first = block_from_seed(seed)
    blocks, parent = [first], first["hash"]
    for i in range(1, count):
        number = seed["block"] + i
        h = "0x" + hashlib.sha256(f"fake block {number} after {first['hash']}".encode()).hexdigest()
        store = dict(first["store"])
        store[seeder.TIMESTAMP_NOW] = "0x" + (TIMESTAMP_BASE_MS + 12_000 * i).to_bytes(8, "little").hex()
        blocks.append({**first, "number": number, "hash": h, "parent": parent, "store": store})
        parent = h
    return blocks


class _RpcError(Exception):
    def __init__(self, code, message):
        super().__init__(message)
        self.code = code


class FakeNode:
    """The JSON-RPC side. `head` is the index of the finalized head in `blocks`; tests move it.
    `fail(post_number, requests)` may return (status, body bytes) to answer a post with instead.
    Every post is recorded in `posts` as its list of (method, params)."""

    def __init__(self, blocks, head=0, fail=None, head_index=None, spec_override=None):
        self.blocks = list(blocks)
        self.spec_override = spec_override  # a callable: the spec version every block reports, or None
        self.head = head
        self.fail = fail
        self.head_index = head_index  # a callable that gives the head index (the command line timer)
        self.posts = []
        self.by_hash = {b["hash"]: b for b in self.blocks}
        self.by_number = {b["number"]: b for b in self.blocks}
        self.lock = threading.Lock()

    def head_block(self):
        i = self.head_index() if self.head_index else self.head
        return self.blocks[min(i, len(self.blocks) - 1)]

    def handle(self, body):
        """(HTTP status, response bytes) for one POST body."""
        with self.lock:
            try:
                msg = json.loads(body)
            except ValueError:
                return 400, json.dumps({"jsonrpc": "2.0", "id": None,
                                        "error": {"code": -32700, "message": "Parse error"}}).encode()
            reqs = msg if isinstance(msg, list) else [msg]
            self.posts.append([(r.get("method"), r.get("params")) for r in reqs if isinstance(r, dict)])
            if self.fail:
                override = self.fail(len(self.posts), self.posts[-1])
                if override is not None:
                    return override
            answers = [self.answer(r) for r in reqs]
            out = answers if isinstance(msg, list) else answers[0]
            return 200, json.dumps(out, separators=(",", ":")).encode()

    def answer(self, req):
        rid = req.get("id") if isinstance(req, dict) else None
        try:
            result = self.call(req["method"], req.get("params") or [])
        except _RpcError as e:
            return {"jsonrpc": "2.0", "id": rid, "error": {"code": e.code, "message": str(e)}}
        except (KeyError, TypeError, IndexError, ValueError, AttributeError):
            return {"jsonrpc": "2.0", "id": rid, "error": {"code": -32602, "message": "Invalid params"}}
        return {"jsonrpc": "2.0", "id": rid, "result": result}

    def block_at(self, params, i):
        h = params[i] if len(params) > i and params[i] is not None else self.head_block()["hash"]
        if h not in self.by_hash:
            raise _RpcError(-32000, "Unknown block")
        return self.by_hash[h]

    def stored(self, b, key):
        """A block's value of one storage key; LastRuntimeUpgrade follows an overridden spec."""
        spec = self.spec_override() if self.spec_override else None
        if spec is not None and key.lower() == LRU_KEY:
            return lru_value(spec)
        return b["store"].get(key.lower())

    def call(self, method, params):
        if method == "chain_getFinalizedHead":
            return self.head_block()["hash"]
        if method == "chain_getHeader":
            b = self.block_at(params, 0)
            return {"parentHash": b["parent"], "number": hex(b["number"]), "stateRoot": b["state_root"],
                    "extrinsicsRoot": "0x" + "00" * 32, "digest": {"logs": []}}
        if method == "state_getRuntimeVersion":
            b = self.block_at(params, 0)
            spec = self.spec_override() if self.spec_override else None
            return {"specName": "node-subtensor", "implName": "node-subtensor", "authoringVersion": 1,
                    "specVersion": b["spec_version"] if spec is None else spec, "implVersion": 1, "apis": [],
                    "transactionVersion": 1, "stateVersion": 1}
        if method == "state_getStorage":
            return self.stored(self.block_at(params, 1), params[0])
        if method == "state_getKeysPaged":
            pfx, count, start = params[0].lower(), int(params[1]), params[2]
            if count > 1000:
                raise _RpcError(-32602, "count above 1000")
            b = self.block_at(params, 3)
            keys = [k for k in b["keys"] if k.startswith(pfx) and (start is None or k > start.lower())]
            return keys[:count]
        if method == "chain_getBlockHash":
            b = self.by_number.get(int(params[0]))
            return None if b is None else b["hash"]
        if method == "state_call":
            b = self.block_at(params, 2)
            if params[0] not in b["api"]:
                raise _RpcError(-32000, "the runtime has no such API")
            return b["api"][params[0]]
        if method == "state_queryStorageAt":
            b = self.block_at(params, 1)
            return [{"block": b["hash"], "changes": [[k, self.stored(b, k)] for k in params[0]]}]
        raise _RpcError(-32601, "Method not found")


class InProcessTransport:
    """The loop's transport, answered by a FakeNode in the same process: no socket at all."""

    def __init__(self, node):
        self.node = node

    def post(self, body):
        return self.node.handle(body)


class _Handler(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        n = int(self.headers.get("Content-Length") or 0)
        status, data = self.server.node.handle(self.rfile.read(n))
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def log_message(self, *args):
        pass


def serve(node, port, bind=BIND):
    """A threading HTTP server for the node on 127.0.0.1 (not started yet)."""
    if bind != BIND:
        raise ValueError(f"the fake node listens on {BIND} only, not {bind!r}")
    server = http.server.ThreadingHTTPServer((bind, port), _Handler)
    server.node = node
    return server


def main(argv=None):
    ap = argparse.ArgumentParser(description="A fake node on 127.0.0.1 that serves seed files.")
    ap.add_argument("--seed", action="append", required=True, help="a seed file; repeat for more blocks")
    ap.add_argument("--port", type=int, required=True, help="the port; 0 picks a free one")
    ap.add_argument("--bind", default=BIND, help=f"the address to listen on: {BIND} is the only one allowed")
    ap.add_argument("--block-seconds", type=float, default=12.0,
                    help="seconds before the head steps to the next seed (default 12)")
    ap.add_argument("--chain", type=int, default=1, help="serve this many consecutive blocks from the one seed")
    ap.add_argument("--addon", help="a recorded add-on read whose kv is merged into the served storage")
    ap.add_argument("--spec-file", help="while this file holds a number, every block reports that spec version")
    args = ap.parse_args(argv)
    if args.bind != BIND:
        print(f"REFUSED: the fake node listens on {BIND} only, not {args.bind!r}", file=sys.stderr)
        return 2
    if args.block_seconds <= 0:
        print("REFUSED: --block-seconds must be above 0", file=sys.stderr)
        return 2
    if args.chain < 1 or (args.chain > 1 and len(args.seed) != 1):
        print("REFUSED: --chain needs a count of at least 1 and exactly one --seed", file=sys.stderr)
        return 2
    addon = {}
    if args.addon:
        with open(args.addon) as f:
            addon = json.load(f)["kv"]
    blocks = []
    for i, path in enumerate(args.seed):
        with open(path) as f:
            seed = json.load(f)
        seed["kv"] = {**seed["kv"], **addon}
        if args.chain > 1:
            blocks = chain_from_seed(seed, args.chain)
        else:
            blocks.append(block_from_seed(seed, timestamp_ms=TIMESTAMP_BASE_MS + 12_000 * i))

    def spec_from_file():
        try:
            with open(args.spec_file) as f:
                text = f.read().strip()
        except OSError:
            return None
        return int(text) if text.isdigit() else None

    t0 = time.monotonic()
    node = FakeNode(blocks, head_index=lambda: int((time.monotonic() - t0) / args.block_seconds),
                    spec_override=spec_from_file if args.spec_file else None)
    server = serve(node, args.port)
    print(f"LISTEN {BIND}:{server.server_address[1]} blocks={len(blocks)} first={blocks[0]['number']} "
          f"last={blocks[-1]['number']} block_seconds={args.block_seconds:g} addon_keys={len(addon)} "
          f"spec_file={'yes' if args.spec_file else 'no'}", flush=True)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        server.server_close()
    return 0


if __name__ == "__main__":
    sys.exit(main())
