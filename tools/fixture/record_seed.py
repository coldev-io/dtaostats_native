"""Record a fixture: raw storage of a subtensor chain at ONE block hash, with exact keys.

Every key is generated from the storage item's declared hasher (an items file, see
seed-items.txt), so the node is only paged for NetworksAdded (the netuid list) and for
double maps. Absent keys are recorded as null. The output JSON holds the block header
fields, the spec version, the netuids and the raw key -> SCALE value map.

A fixture pair is two recordings: the seed at block B, and the counters at B+1. The
harness steps the seed one block and compares its result with the B+1 recording.
With --seal the B+1 file is sealed as soon as it is written: its sha256 is printed and
stored in <out>.meta.json (header fields and counts, no values), and <out> is set to
mode 000, so nobody reads it before the harness result is frozen.

Light reads only: at most --max-calls calls, one call every --min-gap seconds (at
least 2), at most 500 keys per call. It stops at the first failed call (HTTP 403 / 429
included) and never retries; a stopped run still writes its status. Run one recording
at a time.
"""
import argparse
import hashlib
import json
import os
import sys
import time
import urllib.error
import urllib.parse
import urllib.request

AGENT = "coldev-sn72-dev/0.1 (light reads, one block hash)"
P1, P2, P3, P4, P5 = (11400714785074694791, 14029467366897019727, 1609587929392839161,
                      9650029242287828579, 2870177450012600261)
M = (1 << 64) - 1


def rotl(x, r):
    return ((x << r) | (x >> (64 - r))) & M


def rnd(acc, lane):
    return (rotl((acc + lane * P2) & M, 31) * P1) & M


def xxh64(data, seed):
    n, i = len(data), 0

    def word(j, w=8):
        return int.from_bytes(data[j:j + w], "little")

    if n >= 32:
        v = [(seed + P1 + P2) & M, (seed + P2) & M, seed, (seed - P1) & M]
        while i + 32 <= n:
            v = [rnd(v[k], word(i + 8 * k)) for k in range(4)]
            i += 32
        h = (rotl(v[0], 1) + rotl(v[1], 7) + rotl(v[2], 12) + rotl(v[3], 18)) & M
        for x in v:
            h = ((h ^ rnd(0, x)) * P1 + P4) & M
    else:
        h = (seed + P5) & M
    h = (h + n) & M
    while i + 8 <= n:
        h = (rotl(h ^ rnd(0, word(i)), 27) * P1 + P4) & M
        i += 8
    if i + 4 <= n:
        h = (rotl(h ^ ((word(i, 4) * P1) & M), 23) * P2 + P3) & M
        i += 4
    while i < n:
        h = (rotl(h ^ ((data[i] * P5) & M), 11) * P1) & M
        i += 1
    h ^= h >> 33
    h = (h * P2) & M
    h ^= h >> 29
    h = (h * P3) & M
    return h ^ (h >> 32)


def twox(b, bits):
    return b"".join(xxh64(b, s).to_bytes(8, "little") for s in range(bits // 64))


def prefix(pallet, item):
    return twox(pallet.encode(), 128) + twox(item.encode(), 128)


def hashed(hasher, enc):
    if hasher == "Identity":
        return enc
    if hasher == "Twox64Concat":
        return twox(enc, 64) + enc
    if hasher == "Blake2_128Concat":
        return hashlib.blake2b(enc, digest_size=16).digest() + enc
    raise ValueError(f"hasher {hasher} not handled")


KNOWN_SYSTEM_ACCOUNT = "26aa394eea5630e07c48ae0c9558cef7b99d880ec681799c0cf30e8886371da9"


def pallet_account(pallet_id, sub=b""):
    """PalletId::into_sub_account_truncating: b"modl" ++ id ++ sub, zero-padded to 32 bytes."""
    return (b"modl" + pallet_id + sub).ljust(32, b"\0")[:32]


class Stop(Exception):
    pass


class Rpc:
    def __init__(self, url, max_calls, min_gap):
        self.url, self.max_calls, self.min_gap = url, max_calls, min_gap
        self.calls = self.bytes_up = self.bytes_down = 0
        self.last = 0.0

    def call(self, method, params):
        if self.calls >= self.max_calls:
            raise Stop(f"call cap {self.max_calls} reached")
        wait = self.last + self.min_gap - time.monotonic()
        if wait > 0:
            time.sleep(wait)
        body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).encode()
        req = urllib.request.Request(self.url, data=body, headers={
            "Content-Type": "application/json", "User-Agent": AGENT})
        self.calls += 1
        self.bytes_up += len(body)
        self.last = time.monotonic()
        try:
            with urllib.request.urlopen(req, timeout=60) as resp:
                raw = resp.read()
        except urllib.error.HTTPError as e:
            if e.code in (403, 429):
                raise Stop(f"HTTP {e.code} on {method}: the node asks us to stop")
            raise Stop(f"HTTP {e.code} on {method}")
        except (urllib.error.URLError, TimeoutError) as e:
            raise Stop(f"{type(e).__name__} on {method}: {e}")
        self.bytes_down += len(raw)
        msg = json.loads(raw)
        if "error" in msg:
            raise Stop(f"RPC error on {method}: {msg['error']}")
        return msg["result"]


def need(value, what):
    if value is None:
        raise Stop(f"no answer for {what}")
    return value


def page_all(rpc, pfx_hex, head):
    keys, start = [], None
    while True:
        page = need(rpc.call("state_getKeysPaged", [pfx_hex, 1000, start, head]), f"keys {pfx_hex[:20]}")
        keys.extend(page)
        if len(page) < 1000:
            return keys
        start = page[-1]


def redact(url):
    """The endpoint as stored and printed: no userinfo, query or fragment."""
    u = urllib.parse.urlsplit(url)
    host = u.hostname or ""
    if ":" in host:
        host = f"[{host}]"
    if u.port:
        host += f":{u.port}"
    return urllib.parse.urlunsplit((u.scheme, host, u.path, "", ""))


def read_items(path):
    """Items file: one storage item per line, '#' starts a comment.
    Fields: pallet item kind hasher keytype source (kind VALUE / MAP / DMAP)."""
    items = []
    with open(path) as f:
        for ln in f:
            ln = ln.split("#", 1)[0].strip()
            if ln:
                items.append(tuple((ln.split() + ["-", "-"])[:5]))
    return items


def build_keys(decls, netuids, accounts, block=0):
    exact, paged = [], []
    for pallet, item, kind, hasher, keytype in decls:
        pfx = prefix(pallet, item)
        if kind == "VALUE":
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


def main(argv=None):
    if prefix("System", "Account").hex() != KNOWN_SYSTEM_ACCOUNT:
        sys.exit("twox128 self-check failed")
    ap = argparse.ArgumentParser()
    ap.add_argument("--url", help="the node to read (required unless --plan; there is no default node)")
    ap.add_argument("--items", required=True, help="items file (seed-items.txt or counter-items.txt)")
    ap.add_argument("--out", help="output JSON (not needed with --plan)")
    ap.add_argument("--block", type=int, help="block number; default = the finalized head")
    ap.add_argument("--max-calls", type=int, default=60)
    ap.add_argument("--chunk", type=int, default=500, help="keys per storage call (at most 500)")
    ap.add_argument("--min-gap", type=float, default=2.0, help="seconds between calls (at least 2)")
    ap.add_argument("--no-accounts", action="store_true", help="skip the System.Account pot rows")
    ap.add_argument("--plan", action="store_true", help="print the key plan for netuids 0-128; no network")
    ap.add_argument("--seal", action="store_true",
                    help="after writing --out: print its sha256, write <out>.meta.json, chmod 000 <out>")
    args = ap.parse_args(argv)
    if not args.plan and not args.url:
        ap.error("--url is required: there is no default node")
    if args.min_gap < 2.0:
        sys.exit("--min-gap below 2 s is not allowed (light reads)")
    if args.chunk > 500:
        sys.exit("--chunk above 500 keys is not allowed (light reads)")

    decls = read_items(args.items)

    def accounts(netuids):
        if args.no_accounts:
            return []
        pots = [pallet_account(b"subtensr", n.to_bytes(2, "little")) for n in netuids]
        return pots + [pallet_account(b"burntnsr"), pallet_account(b"subtensr", b"beta/esc"),
                       pallet_account(b"ten/swap")]

    if args.plan:
        exact, paged = build_keys(decls, list(range(129)), accounts(list(range(129))))
        n_calls = 5 + 1 + len(paged) + -(-len(exact) // args.chunk)
        print(f"PLAN decls={len(decls)} exact_keys={len(exact)} paged_prefixes={len(paged)} "
              f"calls~{n_calls} (+1 per extra page) at {args.min_gap}s = ~{n_calls * args.min_gap:.0f}s")
        return 0

    rpc = Rpc(args.url, args.max_calls, args.min_gap)
    t0 = time.monotonic()
    out = {"endpoint": redact(args.url), "agent": AGENT}
    try:
        fin = need(rpc.call("chain_getFinalizedHead", []), "finalized head")
        if args.block is None:
            head = fin
        else:
            fin_n = int(need(rpc.call("chain_getHeader", [fin]), "header")["number"], 16)
            if args.block > fin_n:
                raise Stop(f"block {args.block} is past the finalized head {fin_n}")
            head = need(rpc.call("chain_getBlockHash", [args.block]), "block hash")
        header = need(rpc.call("chain_getHeader", [head]), "header")
        out.update(block=int(header["number"], 16), hash=head, parent=header["parentHash"],
                   state_root=header["stateRoot"])
        out["spec_version"] = need(rpc.call("state_getRuntimeVersion", [head]), "version")["specVersion"]
        na = prefix("SubtensorModule", "NetworksAdded")
        netuids = sorted(int.from_bytes(bytes.fromhex(k[2:])[-2:], "little")
                         for k in page_all(rpc, "0x" + na.hex(), head))
        out["netuids"] = netuids
        exact, paged = build_keys(decls, netuids, accounts(netuids), out["block"])
        keys = ["0x" + k.hex() for k in exact]
        for p in paged:
            keys.extend(page_all(rpc, "0x" + p.hex(), head))
        kv = {}
        for i in range(0, len(keys), args.chunk):
            res = need(rpc.call("state_queryStorageAt", [keys[i:i + args.chunk], head]), "storage chunk")
            for k, v in res[0]["changes"]:
                kv[k] = v
        out["kv"] = kv
        status = "OK"
    except Stop as e:
        status = f"STOPPED: {e}"
    secs = time.monotonic() - t0
    out.update(status=status, calls=rpc.calls, bytes_up=rpc.bytes_up, bytes_down=rpc.bytes_down,
               seconds=round(secs, 1))
    kv = out.get("kv", {})
    present = sum(1 for v in kv.values() if v is not None)
    sealed = ""
    if args.out:
        data = json.dumps(out).encode()
        with open(args.out, "wb") as f:
            f.write(data)
        if args.seal:
            sha = hashlib.sha256(data).hexdigest()
            meta = {k: out.get(k) for k in ("block", "hash", "parent", "state_root", "spec_version",
                                            "status", "calls", "seconds")}
            meta.update(netuids=len(out.get("netuids", [])), keys=len(kv), present=present,
                        sha256=sha, file=args.out, sealed_mode="000")
            with open(args.out + ".meta.json", "w") as f:
                json.dump(meta, f, indent=1)
            os.chmod(args.out, 0)
            sealed = f" SEALED sha12={sha[:12]}"
    h, p = out.get("hash") or "", out.get("parent") or ""
    print(f"FIXTURE {status} block={out.get('block')} spec={out.get('spec_version')} "
          f"hash={h[:14]} parent={p[:14]} "
          f"netuids={len(out.get('netuids', []))} keys={len(kv)} present={present} "
          f"calls={rpc.calls} up={rpc.bytes_up} down={rpc.bytes_down} s={secs:.1f}{sealed}")
    return 0 if status == "OK" else 1


if __name__ == "__main__":
    sys.exit(main())
