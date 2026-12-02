"""Read the raw chain storage of one block from a node, at ONE block hash, with exact keys.

This is the loop's form of the fixture recorder that made the replay's seed files: the same storage
items (decls.txt), the same keys and the same seed file layout. What differs:
  - reads go out as JSON-RPC batches, so that one block takes few HTTP posts (head, block info,
    storage; plus one post per extra page of keys);
  - there is no default node and no built-in spacing: the caller passes both (config.py);
  - every post is counted: calls (HTTP posts), requests, bytes up, bytes down, seconds in HTTP; a
    block stops at its call cap;
  - HTTP 403 or 429 raises NodeRefused (reading stops until a restart; no retry); no answer at all raises
    NodeUnreachable; anything else wrong raises NodeError (the loop retries the block a few times);
  - posts go straight to the node URL: no proxy from the environment, no redirect followed.

Every key is built from the item's declared hasher, so the node is only paged for NetworksAdded
(the netuid list) and for double maps. A key the node does not hold is recorded as null.
"""
import hashlib
import json
import os
import socket
import sys
import time
import urllib.error
import urllib.request

_HERE = os.path.dirname(os.path.abspath(__file__))
_VERIFY = os.path.join(os.path.dirname(_HERE), "verify")
if _VERIFY not in sys.path:
    sys.path.insert(0, _VERIFY)
import verify  # noqa: E402  (the storage-key hash, shared with the offline checker)

AGENT = "dtaostats-native-loop/0.1 (reads at one block hash)"
DECLS = os.path.join(_HERE, "decls.txt")
COUNTER_DECLS = os.path.join(_HERE, "decls-counters.txt")
KEYS_PER_REQUEST = 500  # storage keys in one state_queryStorageAt request, as the recorder reads
PAGE = 1000  # keys per state_getKeysPaged page
HTTP_TIMEOUT = 60


class NodeRefused(Exception):
    """HTTP 403 or 429: the node asks us to stop. Never retried."""

    def __init__(self, status, method):
        super().__init__(f"HTTP {status} on {method}: the node asks us to stop")
        self.status = status


class NodeError(Exception):
    """A failed read that may succeed on a later try (HTTP 5xx, an RPC error, a malformed answer)."""


class NodeUnreachable(NodeError):
    """No answer at all: connection refused, timeout, unknown host."""


class CallCap(NodeError):
    """The block reached its cap of HTTP posts."""


class RpcFailure:
    """The error answer to one request of a batch, given back in that request's place when the
    caller tolerates it (Rpc.batch); str() is the error text."""

    def __init__(self, text):
        self.text = text

    def __str__(self):
        return self.text


class RunCap(Exception):
    """The next post would pass the cap on the posts of the whole run (MAX_CALLS). Never sent."""

    def __init__(self, cap, sent, needed):
        super().__init__(f"the run cap of {cap} posts: {sent} sent, the next reads need {needed} more; "
                         "none of them was sent")
        self.cap, self.sent = cap, sent


# ---- transport ---------------------------------------------------------------------------------

def direct_opener():
    """A URL opener that goes to the node URL itself and nowhere else: no proxy (the proxy variables
    of the environment are ignored) and no redirect handler (a 3xx answer is an HTTP error of its
    own, never followed)."""
    opener = urllib.request.OpenerDirector()
    # ProxyHandler({}) names no proxy, so it adds no handler; with no other ProxyHandler, none comes
    # from the environment either.
    handlers = [urllib.request.ProxyHandler({}), urllib.request.UnknownHandler(), urllib.request.HTTPHandler(),
                urllib.request.HTTPDefaultErrorHandler(), urllib.request.HTTPErrorProcessor()]
    if hasattr(urllib.request, "HTTPSHandler"):
        handlers.append(urllib.request.HTTPSHandler())
    for handler in handlers:
        opener.add_handler(handler)
    return opener


class HttpTransport:
    """POST one body to the node URL; returns (HTTP status, response bytes). Direct only (direct_opener)."""

    def __init__(self, url, timeout=HTTP_TIMEOUT):
        self.url, self.timeout = url, timeout
        self.opener = direct_opener()

    def post(self, body):
        req = urllib.request.Request(self.url, data=body, method="POST", headers={
            "Content-Type": "application/json", "User-Agent": AGENT})
        try:
            with self.opener.open(req, timeout=self.timeout) as resp:
                return resp.status, resp.read()
        except urllib.error.HTTPError as e:
            return e.code, e.read() if e.fp else b""
        except (urllib.error.URLError, socket.timeout, TimeoutError, ConnectionError, OSError) as e:
            reason = getattr(e, "reason", e)
            raise NodeUnreachable(f"no answer: {type(reason).__name__}: {reason}")


class Counters:
    """The node traffic of one block."""

    def __init__(self):
        self.calls = self.requests = self.bytes_up = self.bytes_down = 0
        self.http_seconds = 0.0

    def as_meta(self):
        return {"calls": self.calls, "requests": self.requests, "bytes_up": self.bytes_up,
                "bytes_down": self.bytes_down, "http_seconds": round(self.http_seconds, 6)}


class Rpc:
    """JSON-RPC over a transport, with spacing between posts and a call cap per block.

    clock() gives monotonic seconds and sleep(s) waits; both are injected so that tests can use a
    fake clock. new_block() starts the counters of the next block."""

    def __init__(self, transport, spacing, max_calls, batch_requests, clock=time.monotonic,
                 sleep=time.sleep, run_cap=0):
        self.transport, self.spacing, self.max_calls = transport, spacing, max_calls
        self.run_cap, self.run_calls = run_cap, 0  # the posts of the whole run; 0 = no cap
        self.batch_requests = batch_requests
        self.clock, self.sleep = clock, sleep
        self.last_post = None
        self.counters = Counters()

    def new_block(self):
        self.counters = Counters()
        return self.counters

    def ensure(self, needed):
        """Raise RunCap unless `needed` more posts fit under the run cap."""
        if self.run_cap and self.run_calls + needed > self.run_cap:
            raise RunCap(self.run_cap, self.run_calls, needed)

    def batch(self, requests, tolerate=()):
        """One HTTP post with the given [(method, params)]; the results in the same order. An error
        answer to a request whose index is in `tolerate` comes back as an RpcFailure in its place;
        any other error answer fails the whole post (NodeError)."""
        c = self.counters
        self.ensure(1)
        if c.calls >= self.max_calls:
            raise CallCap(f"call cap {self.max_calls} reached")
        if self.last_post is not None and self.spacing > 0:
            wait = self.last_post + self.spacing - self.clock()
            if wait > 0:
                self.sleep(wait)
        if len(requests) == 1:
            method, params = requests[0]
            body = {"jsonrpc": "2.0", "id": 0, "method": method, "params": params}
        else:
            body = [{"jsonrpc": "2.0", "id": i, "method": m, "params": p} for i, (m, p) in enumerate(requests)]
        data = json.dumps(body, separators=(",", ":")).encode()
        c.calls += 1
        self.run_calls += 1
        c.requests += len(requests)
        c.bytes_up += len(data)
        t0 = self.clock()
        try:
            status, raw = self.transport.post(data)
        finally:
            t1 = self.clock()
            c.http_seconds += t1 - t0
            self.last_post = t1
        c.bytes_down += len(raw)
        first = requests[0][0]
        if status in (403, 429):
            raise NodeRefused(status, first)
        if status != 200:
            raise NodeError(f"HTTP {status} on {first}")
        try:
            msg = json.loads(raw)
        except ValueError:
            raise NodeError(f"an answer to {first} that is not JSON")
        answers = [msg] if isinstance(msg, dict) else msg
        if not isinstance(answers, list) or len(answers) != len(requests):
            if isinstance(msg, dict) and "error" in msg:
                raise NodeError(f"RPC error on {first}: {_error_text(msg['error'])}")
            raise NodeError(f"the answer to {first} does not hold {len(requests)} results")
        by_id = {}
        for a in answers:
            if not isinstance(a, dict) or "id" not in a:
                raise NodeError(f"a malformed answer in the batch of {first}")
            by_id[a["id"]] = a
        out = []
        for i, (method, _) in enumerate(requests):
            a = by_id.get(i)
            if a is None:
                raise NodeError(f"no answer for {method}")
            if "error" in a:
                text = f"RPC error on {method}: {_error_text(a['error'])}"
                if i not in tolerate:
                    raise NodeError(text)
                out.append(RpcFailure(text))
                continue
            out.append(a.get("result"))
        return out

    def batches(self, requests):
        """Many requests in as few posts as the batch size allows; the results in order."""
        out = []
        for i in range(0, len(requests), self.batch_requests):
            out.extend(self.batch(requests[i:i + self.batch_requests]))
        return out


def _error_text(err):
    if isinstance(err, dict):
        return "code %s %s" % (err.get("code"), str(err.get("message"))[:80])
    return str(err)[:80]


# ---- keys (the recorder's rules) ------------------------------------------------------------------

def twox(b, bits):
    return b"".join(verify.xxh64(b, s).to_bytes(8, "little") for s in range(bits // 64))


def prefix(pallet, item):
    return verify.twox128(pallet.encode()) + verify.twox128(item.encode())


def hashed(hasher, enc):
    if hasher == "Identity":
        return enc
    if hasher == "Twox64Concat":
        return twox(enc, 64) + enc
    if hasher == "Blake2_128Concat":
        return hashlib.blake2b(enc, digest_size=16).digest() + enc
    raise ValueError(f"hasher {hasher} not handled")


def map_key(pallet, item, hasher, netuid):
    """The key of one netuid's entry of a map keyed by a u16 netuid."""
    return "0x" + (prefix(pallet, item) + hashed(hasher, netuid.to_bytes(2, "little"))).hex()


def pallet_account(pallet_id, sub=b""):
    """The pallet's sub-account: modl ++ id ++ sub, zero-padded to 32 bytes."""
    return (b"modl" + pallet_id + sub).ljust(32, b"\0")[:32]


def pot_accounts(netuids):
    """The pallet pot accounts whose System.Account rows the seed holds."""
    pots = [pallet_account(b"subtensr", n.to_bytes(2, "little")) for n in netuids]
    return pots + [pallet_account(b"burntnsr"), pallet_account(b"subtensr", b"beta/esc"),
                   pallet_account(b"ten/swap")]


def read_decls(path=DECLS):
    """The items file: one item per line, fields pallet item kind hasher keytype, then a source note."""
    with open(path) as f:
        return [tuple((ln.split() + ["-", "-"])[:5]) for ln in f if ln.strip()]


def build_keys(decls, netuids, accounts, block=0):
    """(exact keys, prefixes to page) as bytes, in the recorder's order."""
    exact, paged = [], []
    for pallet, item, kind, hasher, keytype in decls:
        pfx = prefix(pallet, item)
        if kind in ("VALUE", "SKIP"):
            exact.append(pfx)
        elif kind == "MAP" and keytype == "NetUid":
            exact.extend(pfx + hashed(hasher, n.to_bytes(2, "little")) for n in netuids)
        elif kind == "MAP" and keytype == "BlockNext":
            exact.append(pfx + hashed(hasher, (block + 1).to_bytes(4, "little")))
        elif kind == "DMAP":
            paged.append(pfx)
        else:
            raise ValueError(f"{pallet}.{item}: {kind} {keytype} not handled")
    acc = prefix("System", "Account")
    exact.extend(acc + hashed("Blake2_128Concat", a) for a in accounts)
    return exact, paged


NETWORKS_ADDED = "0x" + prefix("SubtensorModule", "NetworksAdded").hex()
TIMESTAMP_NOW = "0x" + prefix("Timestamp", "Now").hex()
REFUND_BLOCK = "0x" + prefix("SubtensorModule", "TaoInRefundDeploymentBlock").hex()
BLOCK_EMISSION_API = "SubnetInfoRuntimeApi_get_block_emission"
SUBNET_TO_PRUNE_API = "SubnetInfoRuntimeApi_get_subnet_to_prune"


# ---- reads ---------------------------------------------------------------------------------------

def read_head(rpc):
    """The finalized head's hash (one post)."""
    head = rpc.batch([("chain_getFinalizedHead", [])])[0]
    if not isinstance(head, str) or not head.startswith("0x"):
        raise NodeError("the finalized head is not a hash")
    return head


def read_spec(rpc, block_hash):
    """The runtime spec version at a block hash (one post)."""
    version = rpc.batch([("state_getRuntimeVersion", [block_hash])])[0]
    try:
        return int(version["specVersion"])
    except (KeyError, TypeError, ValueError):
        raise NodeError("a malformed runtime version")


def storage_posts(rpc, n_keys):
    """The posts that reading n_keys storage keys takes."""
    requests = -(-n_keys // KEYS_PER_REQUEST)
    return -(-requests // rpc.batch_requests)


def _pages(rpc, prefixes, head, first):
    """{prefix: every key}, given the first pages. Extra pages go out together, one post a round."""
    keys = {p: list(page) for p, page in zip(prefixes, first)}
    still = [p for p, page in zip(prefixes, first) if len(page) >= PAGE]
    while still:
        pages = rpc.batches([("state_getKeysPaged", [p, PAGE, keys[p][-1], head]) for p in still])
        for p, page in zip(still, pages):
            if not isinstance(page, list):
                raise NodeError("a key page is not a list")
            keys[p].extend(page)
        still = [p for p, page in zip(still, pages) if len(page) >= PAGE]
    return keys


def read_block_hash(rpc, number):
    """The hash of block `number` (one post)."""
    h = rpc.batch([("chain_getBlockHash", [number])])[0]
    if not isinstance(h, str) or not h.startswith("0x"):
        raise NodeError(f"no hash for block {number}")
    return h


def read_info(rpc, head, decls, hash_of=None, spec=None):
    """At the hash `head`, in one post: the header, the runtime version, Timestamp.Now,
    TaoInRefundDeploymentBlock, the two runtime API answers (block emission, subnet to prune) and
    the first key pages; plus the hash of block number `hash_of` when one is given (next_hash, None
    when the node has no such block).

    The runtime version decides what a failed runtime API request means, so that one never fails
    the post on its own. At a block of another runtime spec than `spec` (this build's), a runtime
    that lacks or changed either API is expected: its answer is None and the reason is kept in
    info["api_errors"] (the loop freezes at that block and uses neither). At a block of `spec`, or
    with no `spec` given, it is a node error, as any other failed request is."""
    dmaps = ["0x" + p.hex() for p in build_keys(decls, [], [])[1]]
    paged = [NETWORKS_ADDED] + dmaps
    tail = [] if hash_of is None else [("chain_getBlockHash", [hash_of])]
    res = rpc.batch([("chain_getHeader", [head]), ("state_getRuntimeVersion", [head]),
                     ("state_getStorage", [TIMESTAMP_NOW, head]), ("state_getStorage", [REFUND_BLOCK, head]),
                     ("state_call", [BLOCK_EMISSION_API, "0x", head]),
                     ("state_call", [SUBNET_TO_PRUNE_API, "0x", head])]
                    + [("state_getKeysPaged", [p, PAGE, None, head]) for p in paged] + tail, tolerate=(4, 5))
    next_hash = res.pop() if tail else None
    header, version, now = res[0], res[1], res[2]
    refund, emission, prune = res[3], res[4], res[5]
    res = res[:3] + res[6:]
    if not isinstance(header, dict) or not isinstance(version, dict):
        raise NodeError("no header or runtime version for the head")
    try:
        info = {"block": int(header["number"], 16), "hash": head, "parent": header["parentHash"],
                "state_root": header["stateRoot"], "spec_version": int(version["specVersion"])}
    except (KeyError, TypeError, ValueError):
        raise NodeError("a malformed header or runtime version")
    info["timestamp_ms"] = None
    if isinstance(now, str) and len(now) == 18:
        info["timestamp_ms"] = int.from_bytes(bytes.fromhex(now[2:]), "little")
    if not all(isinstance(page, list) for page in res[3:]):
        raise NodeError("a key page is not a list")
    info["first_pages"] = (paged, res[3:])
    if refund is not None and not (isinstance(refund, str) and refund.startswith("0x")):
        raise NodeError("a malformed answer for refund_block")
    info["refund_block_raw"] = refund
    api_errors = {}
    for name, api, raw in (("block_emission_raw", BLOCK_EMISSION_API, emission),
                           ("subnet_to_prune_raw", SUBNET_TO_PRUNE_API, prune)):
        if isinstance(raw, RpcFailure):
            api_errors[api], raw = str(raw), None
        elif raw is not None and not (isinstance(raw, str) and raw.startswith("0x")):
            api_errors[api], raw = f"a malformed answer for {name[:-4]}", None
        info[name] = raw
    if api_errors:
        if spec is None or info["spec_version"] == spec:
            api, text = next(iter(api_errors.items()))
            raise NodeError(f"the runtime API {api} at a block of runtime spec {info['spec_version']}: {text}")
        info["api_errors"] = api_errors
    if tail:
        info["next_hash"] = next_hash if isinstance(next_hash, str) and next_hash.startswith("0x") else None
    return info


def read_seed(rpc, info, decls, endpoint):
    """The seed at the hash of info, in the recorder's layout. Uses the first pages read_info got."""
    t0 = rpc.clock()
    head = info["hash"]
    paged, first = info["first_pages"]
    keys_of = _pages(rpc, paged, head, first)
    netuids = sorted(int.from_bytes(bytes.fromhex(k[2:])[-2:], "little") for k in keys_of[NETWORKS_ADDED])
    exact, dmaps = build_keys(decls, netuids, pot_accounts(netuids), info["block"])
    keys = ["0x" + k.hex() for k in exact]
    for p in dmaps:
        keys.extend(keys_of["0x" + p.hex()])
    chunks = [keys[i:i + KEYS_PER_REQUEST] for i in range(0, len(keys), KEYS_PER_REQUEST)]
    rpc.ensure(storage_posts(rpc, len(keys)))
    results = rpc.batches([("state_queryStorageAt", [chunk, head]) for chunk in chunks])
    kv = {}
    for res in results:
        try:
            changes = res[0]["changes"]
        except (IndexError, KeyError, TypeError):
            raise NodeError("a malformed state_queryStorageAt answer")
        for k, v in changes:
            kv[k] = v
    if len(kv) != len(keys) or any(k not in kv for k in keys):
        raise NodeError(f"the storage answers hold {len(kv)} keys, not the {len(keys)} asked for")
    c = rpc.counters
    return {"endpoint": endpoint, "agent": AGENT, "block": info["block"], "hash": head,
            "parent": info["parent"], "state_root": info["state_root"], "spec_version": info["spec_version"],
            "netuids": netuids, "kv": kv, "status": "OK", "calls": c.calls, "bytes_up": c.bytes_up,
            "bytes_down": c.bytes_down, "seconds": round(rpc.clock() - t0, 1)}


def seed_bytes(seed):
    """The seed file's bytes, as the recorder writes them."""
    return json.dumps(seed).encode()
