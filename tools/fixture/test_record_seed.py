"""Offline tests for record_seed.py. Run them with no network at all: tools/fixture/run-tests.sh
(unshare -rn python3 -I -B test_record_seed.py). Every test also runs with urlopen patched to
fail, and the URLs it passes cannot resolve."""
import contextlib
import hashlib
import io
import json
import os
import shutil
import stat
import sys
import tempfile
import unittest
import urllib.error
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import record_seed as rs  # noqa: E402

HEAD = "0x" + "11" * 32
PARENT = "0x" + "22" * 32
ROOT = "0x" + "33" * 32
URL = "https://node.invalid:443"  # .invalid never resolves (RFC 2606)
NO_NET = mock.Mock(side_effect=AssertionError("a test reached for the network"))
_PATCHES = [mock.patch.object(rs.urllib.request, "urlopen", NO_NET),
            mock.patch.object(rs.time, "sleep")]


def setUpModule():
    """No test may reach a node: a test that needs one patches its own fake over this."""
    for p in _PATCHES:
        p.start()


def tearDownModule():
    for p in reversed(_PATCHES):
        p.stop()


def fake_node(netuids=(0, 1, 2), block=100):
    """A stand-in for Rpc.call: a chain at `block` with the given netuids; every key present."""
    def call(self, method, params):
        self.calls += 1
        if method in ("chain_getFinalizedHead", "chain_getBlockHash"):
            return HEAD
        if method == "chain_getHeader":
            return {"number": hex(block), "parentHash": PARENT, "stateRoot": ROOT}
        if method == "state_getRuntimeVersion":
            return {"specVersion": 497}
        if method == "state_getKeysPaged":
            na = rs.prefix("SubtensorModule", "NetworksAdded")
            if params[0] != "0x" + na.hex():
                return []
            return ["0x" + (na + rs.hashed("Twox64Concat", n.to_bytes(2, "little"))).hex()
                    for n in netuids]
        if method == "state_queryStorageAt":
            return [{"changes": [[k, "0x01"] for k in params[0]]}]
        raise RuntimeError(method)
    return call


class Hashing(unittest.TestCase):
    def test_xxh64_vectors(self):
        self.assertEqual(rs.xxh64(b"", 0), 0xEF46DB3751D8E999)
        self.assertEqual(rs.xxh64(b"abc", 0), 0x44BC2CF5AD770999)
        # 39 bytes: the 32-byte stripe path, which no storage item name reaches
        self.assertEqual(rs.xxh64(b"Nobody inspects the spammish repetition", 0), 0xFBCEA83C8A378BF1)

    def test_storage_prefix(self):
        self.assertEqual(rs.prefix("System", "Account").hex(), rs.KNOWN_SYSTEM_ACCOUNT)

    def test_hashers(self):
        enc = (7).to_bytes(2, "little")
        self.assertEqual(rs.hashed("Identity", enc), enc)
        self.assertEqual(len(rs.hashed("Twox64Concat", enc)), 8 + 2)
        self.assertEqual(rs.hashed("Blake2_128Concat", enc)[:16],
                         hashlib.blake2b(enc, digest_size=16).digest())
        with self.assertRaises(ValueError):
            rs.hashed("Blake2_256", enc)


class Items(unittest.TestCase):
    def test_items_files(self):
        for name, n in (("seed-items.txt", 113), ("counter-items.txt", 26)):
            items = rs.read_items(os.path.join(HERE, name))
            self.assertEqual(len(items), n, name)
            for pallet, item, kind, hasher, keytype in items:
                self.assertIn(kind, ("VALUE", "MAP", "DMAP"), item)

    def test_build_keys(self):
        decls = [("SubtensorModule", "TotalIssuance", "VALUE", "-", "-"),
                 ("SubtensorModule", "Tempo", "MAP", "Identity", "NetUid"),
                 ("Scheduler", "Agenda", "MAP", "Twox64Concat", "BlockNext"),
                 ("SubtensorModule", "UnconvertedGammaEmission", "DMAP", "Identity,Identity", "NetUid,NetUid")]
        exact, paged = rs.build_keys(decls, [0, 5], [], block=99)
        tempo = rs.prefix("SubtensorModule", "Tempo")
        self.assertEqual(exact[0], rs.prefix("SubtensorModule", "TotalIssuance"))
        self.assertEqual(exact[1:3], [tempo + b"\x00\x00", tempo + b"\x05\x00"])
        self.assertEqual(exact[3], rs.prefix("Scheduler", "Agenda")
                         + rs.hashed("Twox64Concat", (100).to_bytes(4, "little")))
        self.assertEqual(paged, [rs.prefix("SubtensorModule", "UnconvertedGammaEmission")])
        with self.assertRaises(ValueError):
            rs.build_keys([("P", "I", "MAP", "Identity", "AccountId")], [0], [])

    def test_redact(self):
        self.assertEqual(rs.redact("https://u:secret@node.example:443/rpc?token=x#f"),
                         "https://node.example:443/rpc")
        self.assertEqual(rs.redact("http://[::1]:9944"), "http://[::1]:9944")


class Recording(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, self.dir)
        self.out = os.path.join(self.dir, "child.json")

    def run_main(self, argv):
        buf = io.StringIO()
        with contextlib.redirect_stdout(buf), contextlib.redirect_stderr(io.StringIO()):
            rc = rs.main(argv)
        return rc, buf.getvalue()

    def test_sealed_recording(self):
        items = os.path.join(HERE, "counter-items.txt")
        with mock.patch.object(rs.Rpc, "call", fake_node()):
            rc, text = self.run_main(["--items", items, "--no-accounts", "--block", "100",
                                      "--out", self.out, "--seal", "--url", "http://u:p@node.invalid:9/?k=v"])
        self.assertEqual(rc, 0)
        self.assertEqual(stat.S_IMODE(os.stat(self.out).st_mode), 0)
        with open(self.out + ".meta.json") as f:
            meta = json.load(f)
        self.assertEqual((meta["block"], meta["hash"], meta["parent"], meta["spec_version"]),
                         (100, HEAD, PARENT, 497))
        self.assertEqual(meta["status"], "OK")
        self.assertEqual(meta["netuids"], 3)
        self.assertEqual(meta["keys"], meta["present"])
        self.assertIn(f"SEALED sha12={meta['sha256'][:12]}", text)
        self.assertNotIn("kv", meta)
        os.chmod(self.out, 0o400)
        with open(self.out, "rb") as f:
            data = f.read()
        self.assertEqual(hashlib.sha256(data).hexdigest(), meta["sha256"])
        rec = json.loads(data)
        self.assertEqual(rec["endpoint"], "http://node.invalid:9/")
        self.assertEqual(len(rec["kv"]), meta["keys"])

    def test_stop_on_429_without_retry(self):
        err = urllib.error.HTTPError(URL, 429, "Too Many Requests", {}, None)
        items = os.path.join(HERE, "counter-items.txt")
        with mock.patch.object(rs.urllib.request, "urlopen", side_effect=err) as op:
            rc, text = self.run_main(["--items", items, "--out", self.out, "--url", URL])
        self.assertEqual(rc, 1)
        self.assertEqual(op.call_count, 1)
        self.assertIn("STOPPED: HTTP 429", text)

    def test_any_error_stops_without_retry(self):
        items = os.path.join(HERE, "counter-items.txt")
        for err in (urllib.error.URLError("refused"),
                    urllib.error.HTTPError(URL, 500, "Server Error", {}, None)):
            with mock.patch.object(rs.urllib.request, "urlopen", side_effect=err) as op, \
                    mock.patch.object(rs.time, "sleep") as sl:
                rc, text = self.run_main(["--items", items, "--url", URL])
            self.assertEqual(rc, 1)
            self.assertEqual(op.call_count, 1)
            self.assertEqual(sl.call_count, 0)
            self.assertIn("STOPPED:", text)

    def test_url_is_required(self):
        items = os.path.join(HERE, "counter-items.txt")
        calls = NO_NET.call_count
        err = io.StringIO()
        with self.assertRaises(SystemExit) as ctx, contextlib.redirect_stderr(err):
            rs.main(["--items", items, "--out", self.out])
        self.assertEqual(ctx.exception.code, 2)
        self.assertIn("--url is required", err.getvalue())
        self.assertEqual(NO_NET.call_count, calls)
        self.assertFalse(os.path.exists(self.out))

    def test_guards(self):
        items = os.path.join(HERE, "counter-items.txt")
        for extra in (["--min-gap", "1"], ["--chunk", "501"]):
            with self.assertRaises(SystemExit), contextlib.redirect_stderr(io.StringIO()):
                rs.main(["--items", items, "--plan"] + extra)


if __name__ == "__main__":
    unittest.main()
