#!/usr/bin/env python3
"""Fetch the complete state of a past block from an archive node, one request at a time.

    python3 scripts/fetch_state.py --block 9589500 --out data/finney-9589500.pairs
    dtaostats-native backtest --pairs data/finney-9589500.pairs --days 6

`frame-remote-externalities` (what `snapshot` uses) sends 4 requests in parallel with
growing batches, which public archive nodes answer with HTTP 429. This script asks for
1000 keys, then their values, then the next 1000, with one request in flight; it
slows down for good whenever the node answers 429 and backs off on any error. The
storage items `dtaostats-native` never needs are skipped (as in a default `snapshot`).

Output: the key/value pairs (each as a 4-byte little-endian length plus bytes) and the
block header next to it (`<out>.header.json`). Standard library only.
"""
import argparse
import http.client
import json
import os
import struct
import time
import urllib.parse

PAGE = 1000

# The storage items `dtaostats-native` leaves out of a scrape (SKIPPED in src/chain.rs):
# large, and read neither by empty blocks nor by the metrics. twox128(pallet) ++
# twox128(item); their key ranges are skipped without listing them.
SKIP = [
    "658faa385070e074c85bf6b568cf0555421d8174603a6a6036511a7619b402f0",  # SubtensorModule::AlphaV2
    "658faa385070e074c85bf6b568cf05557261f9a8fde18018cccf70368697902f",  # SubtensorModule::Alpha
    "1da53b775b270400e7e61ed5cbc5a146ea70f53d5a3306ce02aaf97049cf181a",  # EVM::AccountCodes
    "1da53b775b270400e7e61ed5cbc5a146cb5f006a99fd48a3b9f7ba4415e5543c",  # EVM::AccountCodesMetadata
    "1da53b775b270400e7e61ed5cbc5a146ab1160471b1418779239ba8e2b847e42",  # EVM::AccountStorages
    "4342193e496fab7ec59d615ed0dc553008362995834169885de7f4fd67196e67",  # Contracts::CodeInfoOf
    "4342193e496fab7ec59d615ed0dc55304d6c2b03b90028f3bf407eb433e96389",  # Contracts::PristineCode
    "4342193e496fab7ec59d615ed0dc5530060e99e5378e562537cf3bc983e17b91",  # Contracts::ContractInfoOf
    "26aa394eea5630e07c48ae0c9558cef7a44704b568d21667356a5a050c118746",  # System::BlockHash
    "2013754dd003840aea66b349f8241e25a44704b568d21667356a5a050c118746",  # Ethereum::BlockHash
    "2013754dd003840aea66b349f8241e25c8c156f8164e0465c74b8972ea68b4b3",  # Ethereum::CurrentBlock
    "2013754dd003840aea66b349f8241e25b1ef0b108928f2a3c149728bbd19fb48",  # Ethereum::CurrentReceipts
    "2013754dd003840aea66b349f8241e2582fbce236236c63b34351052f96f6751",  # Ethereum::CurrentTransactionStatuses
]


def skipped(key: str):
    """The skipped prefix `key` (hex, 0x...) falls under, if any."""
    return next((p for p in SKIP if key[2:].startswith(p)), None)


class Rpc:
    """JSON-RPC over one kept-alive HTTPS connection (reopened after an error)."""

    def __init__(self, url: str, pause: float):
        parts = urllib.parse.urlsplit(url.replace("wss://", "https://").replace("ws://", "http://"))
        self.secure, self.host = parts.scheme == "https", parts.netloc
        self.path, self.pause, self.min_pause, self.conn = parts.path or "/", pause, pause, None

    def connect(self):
        cls = http.client.HTTPSConnection if self.secure else http.client.HTTPConnection
        return cls(self.host, timeout=120)

    def __call__(self, method: str, params: list):
        body = json.dumps({"id": 1, "jsonrpc": "2.0", "method": method, "params": params})
        wait = 2.0
        while True:
            time.sleep(self.pause)
            try:
                self.conn = self.conn or self.connect()
                self.conn.request("POST", self.path, body, {"Content-Type": "application/json"})
                response = self.conn.getresponse()
                text = response.read()
                if response.status == 429:  # too fast for the node: slow down for good
                    self.pause = min(self.pause * 2 + 0.1, 5.0)
                if response.status != 200:
                    raise ConnectionError(f"HTTP {response.status}")
                reply = json.loads(text)
                if "error" not in reply:
                    self.pause = max(self.pause * 0.98, self.min_pause)
                    return reply["result"]
                problem = reply["error"]
            except (OSError, http.client.HTTPException, json.JSONDecodeError) as e:
                problem = e
                self.conn = None
            print(f"{method}: {problem}; retrying in {wait:.0f} s", flush=True)
            time.sleep(wait)
            wait = min(wait * 2, 120)


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--url", default="https://archive.chain.opentensor.ai:443")
    ap.add_argument("--block", type=int, required=True)
    ap.add_argument("--out", required=True)
    ap.add_argument("--pause", type=float, default=0.05, help="seconds between requests")
    args = ap.parse_args()
    rpc = Rpc(args.url, args.pause)

    at = rpc("chain_getBlockHash", [args.block])
    with open(args.out + ".header.json", "w") as f:
        json.dump(rpc("chain_getHeader", [at]), f)
    spec = rpc("state_getRuntimeVersion", [at])["specVersion"]
    print(f"block #{args.block} {at}, spec_version {spec}", flush=True)

    t0, n, size, start, pages = time.time(), 0, 0, None, 0
    with open(args.out + ".tmp", "wb") as out:
        while True:
            listed = rpc("state_getKeysPaged", ["0x", PAGE, start, at])
            if not listed:
                break
            keys = [k for k in listed if not skipped(k)]
            values = dict(rpc("state_queryStorageAt", [keys, at])[0]["changes"]) if keys else {}
            for key in keys:
                value = values.get(key)
                if value is None:  # listed but empty: nothing to store
                    continue
                k, v = bytes.fromhex(key[2:]), bytes.fromhex(value[2:])
                out.write(struct.pack("<I", len(k)) + k + struct.pack("<I", len(v)) + v)
                n, size = n + 1, size + len(k) + len(v)
            if len(listed) < PAGE:
                break
            start = listed[-1]
            prefix = skipped(start)
            if prefix:  # jump past the rest of a skipped item
                start = "0x" + prefix + "ff" * 128
            pages += 1
            if pages % 100 == 0:
                print(f"{n} keys, {size / 2**20:.0f} MiB, {time.time() - t0:.0f} s, "
                      f"pause {rpc.pause:.2f} s", flush=True)
    os.replace(args.out + ".tmp", args.out)
    print(f"done: {n} keys, {size / 2**20:.0f} MiB in {time.time() - t0:.0f} s -> {args.out}", flush=True)


if __name__ == "__main__":
    main()
