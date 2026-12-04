"""Tests of the block loop (tools/loop), offline. A fake node answers in the same process, or on
127.0.0.1 inside the test's own network namespace; no test reaches any other address.

Run: unshare -rn python3 -I -B -m unittest discover -s tests -p test_loop.py
LOOP_TEST_REAL_BIN names the replay binary (tests/run.sh passes the binary it is given); the tests that
run it are skipped without it. tests/loop_bin.sh stands in for it, so that "version" answers spec 497,
the spec the fixtures were recorded at.
"""
import contextlib
import csv
import fcntl
import hashlib
import io
import http.server
import io
import json
import logging
import os
import shutil
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import urllib.error
import urllib.parse
import urllib.request
from unittest import mock

TESTS = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.dirname(TESTS)
LOOP_DIR = os.path.join(REPO, "tools", "loop")
for _p in (LOOP_DIR, os.path.join(REPO, "tools", "verify")):
    if _p not in sys.path:
        sys.path.insert(0, _p)
import config  # noqa: E402
import document  # noqa: E402
import fake_node  # noqa: E402
import gamma  # noqa: E402
import health  # noqa: E402
import legacy  # noqa: E402
import loop  # noqa: E402
import schema_check  # noqa: E402
import seeder  # noqa: E402
import simrunner  # noqa: E402
import terms  # noqa: E402
import verify  # noqa: E402

FIX = os.path.join(TESTS, "fixtures")
SCHEMA_PATH = os.path.join(REPO, "schema", "dtaostats-native.schema.json")
with open(SCHEMA_PATH) as _f:
    SCHEMA = json.load(_f)
WRAPPER = os.path.join(TESTS, "loop_bin.sh")
FAKE_SIM = os.path.join(TESTS, "fake_sim.py")
REAL_BIN = os.environ.get("LOOP_TEST_REAL_BIN")
needs_bin = unittest.skipUnless(REAL_BIN and os.access(REAL_BIN, os.X_OK), "LOOP_TEST_REAL_BIN names no binary")
GOLDEN = {"golden1": 9632036, "golden2": 9631888}
# sha256 of the main network's public domain: the test pins config.PUBLIC_DOMAIN without naming it in
# this file.
PUBLIC_DOMAIN_SHA256 = "c89ea5765f1f372bdae0358d63dfdb2430932c4a2c3953cd7929174e44f6ef7b"
SIM_CMD = f"{sys.executable} -I -B {FAKE_SIM}"


def read_json(path):
    with open(path) as f:
        return json.load(f)


def golden_seed(name):
    return read_json(os.path.join(FIX, name, f"seed-{GOLDEN[name]}.json"))


def golden_child(name):
    return read_json(os.path.join(FIX, name, f"child-{GOLDEN[name] + 1}.json"))


class Capture(logging.Handler):
    def __init__(self):
        super().__init__(logging.DEBUG)
        self.records = []

    def emit(self, record):
        level = "WARN" if record.levelno == logging.WARNING else record.levelname  # the name the loop prints
        self.records.append((level, record.getMessage()))

    def lines(self, level, text=""):
        return [m for lv, m in self.records if lv == level and text in m]


def check_file(test, path):
    """The schema, and the rules a schema cannot state, on one written file."""
    with open(path, "rb") as f:
        data = f.read()
    doc = json.loads(data)
    test.assertEqual(schema_check.errors(SCHEMA, doc), [], path)
    meta = doc["meta"]
    rows = {k: v for k, v in doc.items() if k.startswith("sn")}
    reasons = meta["native_null_reasons"]
    for k, v in meta.items():
        if v is None:
            test.assertIn(k, reasons["meta"], f"meta.{k} is null without a reason")
    for row in rows.values():
        test.assertEqual(tuple(row)[:15], legacy.LEGACY_KEYS)
        for k, v in row.items():
            if v is None:
                test.assertTrue(k in reasons["rows"] or k in meta["model_pending"], f"{k} is null without a reason")
        gateless = tuple(k for k in legacy.OBSERVED_KEYS if k not in legacy.GATE_KEYS)
        test.assertIn(tuple(row["observed"]), (legacy.OBSERVED_KEYS, gateless))  # both gate keys, or neither
        test.assertEqual(list(row)[15:17], ["observed", "drain_note"])
        test.assertIn(row["drain_note"], (None, document.DRAIN_NOTE))
        for k, v in row["observed"].items():
            if v is None:
                test.assertIn(k, reasons["observed"], f"observed.{k} is null without a reason")
    test.assertEqual(list(meta["choices"]), list(config.CHOICES))
    test.assertIn("sell_scenario", meta["model_pending"])
    with_sim = [k for k, row in rows.items() if "sim" in row]
    test.assertIn(len(with_sim), (0, len(rows)), "some rows carry a sim group and some do not")
    if with_sim and rows:
        test.assertNotIn("sim", meta["model_pending"])
        test.assertEqual(meta["sim_age_blocks"], meta["block"] - meta["sim_block"])
        for row in rows.values():
            for by_h in row["sim"].values():
                test.assertEqual(list(by_h), [str(h) for h in meta["horizons"]])
    elif rows:
        test.assertIn("sim", meta["model_pending"])
    return doc, data


class Harness:
    """A loop on a fake node in the same process, with a sleep that only records its waits."""

    def __init__(self, test, blocks, env=None, fail=None, out=None):
        self.test = test
        self.dir = tempfile.mkdtemp(prefix="loop-test-")
        test.addCleanup(shutil.rmtree, self.dir, True)
        self.out = out or os.path.join(self.dir, "out")
        self.node = fake_node.FakeNode(blocks, fail=fail)
        self.calls_log = os.path.join(self.dir, "bin-calls.txt")
        old = os.environ.get("LOOP_TEST_CALLS")
        os.environ["LOOP_TEST_CALLS"] = self.calls_log
        test.addCleanup(lambda: os.environ.pop("LOOP_TEST_CALLS") if old is None
                        else os.environ.__setitem__("LOOP_TEST_CALLS", old))
        base = {"OUT_DIR": self.out, "BIN": WRAPPER, "SIM_CMD": "off", "POLL_SECONDS": "3", "LOG_LEVEL": "DEBUG"}
        self.cfg = config.load({**base, **(env or {})})
        self.waits = []
        self.loop = loop.Loop(self.cfg, transport=fake_node.InProcessTransport(self.node), sleep=self.waits.append)
        self.capture = Capture()
        loop.log.handlers = [self.capture]
        loop.log.setLevel(logging.DEBUG)
        loop.log.propagate = False
        test.addCleanup(lambda: self.loop.sims and self.loop.sims.stop())

    def start(self):
        self.loop.start()
        return self

    def at(self, i):
        """Move the head to block index i and run one poll; check any file written."""
        self.node.head = i
        path, wait = self.loop.iterate()
        if path:
            doc, data = check_file(self.test, path)
            with open(os.path.join(self.out, "dtaostats.json"), "rb") as f:
                self.test.assertEqual(f.read(), data, "the latest file and the block file differ")
        return path

    def bin_calls(self):
        try:
            with open(self.calls_log) as f:
                return [ln.split()[0] for ln in f if ln.strip()]
        except FileNotFoundError:
            return []

    def latest(self):
        return read_json(os.path.join(self.out, "dtaostats.json"))

    def block_files(self):
        return sorted(os.listdir(os.path.join(self.out, "blocks")))


def local_url(port):
    """The loopback default with another port (no new address in this file)."""
    return config.DEFAULT_NODE_URL.rsplit(":", 1)[0] + f":{port}"


def https_url(host):
    return urllib.parse.urlunsplit(("https", f"{host}:443", "", "", ""))


class AnsweringTransport:
    """Answers every post without any connection: a head hash for each request. Records the bodies."""

    def __init__(self):
        self.bodies = []

    def post(self, body):
        self.bodies.append(body)
        msg = json.loads(body)
        reqs = msg if isinstance(msg, list) else [msg]
        answers = [{"jsonrpc": "2.0", "id": r["id"], "result": "0x" + "11" * 32} for r in reqs]
        return 200, json.dumps(answers if isinstance(msg, list) else answers[0]).encode()


class Settings(unittest.TestCase):
    def test_the_default_node_is_the_local_node_on_loopback(self):
        cfg = config.load({})
        u = urllib.parse.urlsplit(cfg.node_url)
        self.assertEqual((u.scheme, u.hostname, u.port), ("http", "127.0.0.1", 9944))
        self.assertEqual(cfg.node_url, config.DEFAULT_NODE_URL)

    def test_every_setting_has_a_default_and_an_override_of_the_same_name(self):
        changes = {"NODE_URL": local_url(9955), "REQUEST_SPACING": "0.5", "RETENTION_BLOCKS": "5", "HORIZONS": "10,20",
                   "OUT_DIR": "/elsewhere", "BIN": "/other/bin", "SIM_CMD": "sim --x", "POLL_SECONDS": "1.5",
                   "MAX_CALLS_PER_BLOCK": "7", "BATCH_REQUESTS": "4", "LOG_LEVEL": "debug", "MAX_BLOCKS": "3",
                   "MAX_CALLS": "9", "CATCHUP_MAX_BLOCKS": "5", "SIM_MAX_SECONDS": "60", "FORECAST_STEP": "1800"}
        self.assertEqual(set(changes), set(config.DEFAULTS))
        default = config.load({})
        self.assertEqual((default.request_spacing, default.retention_blocks, default.horizons, default.out_dir,
                          default.sim_cmd, default.max_blocks, default.max_calls, default.log_level),
                         (0.0, 7200, (7200, 50400, 201600), "/data",
                          (sys.executable or "python3", "-I", config.FORECAST_PY, default.bin, "360"), 0, 0, "INFO"))
        self.assertEqual((default.forecast, default.forecast_step), (True, 360))
        self.assertEqual(config.load({"SIM_CMD": "sim --x"}).forecast, False)
        self.assertEqual((default.catchup_max_blocks, default.sim_max_seconds), (100, 21600))
        fields = {"NODE_URL": "node_url", "REQUEST_SPACING": "request_spacing", "RETENTION_BLOCKS": "retention_blocks",
                  "HORIZONS": "horizons", "OUT_DIR": "out_dir", "BIN": "bin", "SIM_CMD": "sim_cmd",
                  "POLL_SECONDS": "poll_seconds", "MAX_CALLS_PER_BLOCK": "max_calls_per_block",
                  "BATCH_REQUESTS": "batch_requests", "LOG_LEVEL": "log_level", "MAX_BLOCKS": "max_blocks",
                  "MAX_CALLS": "max_calls", "CATCHUP_MAX_BLOCKS": "catchup_max_blocks",
                  "SIM_MAX_SECONDS": "sim_max_seconds", "FORECAST_STEP": "forecast_step"}
        for name, value in changes.items():
            with self.subTest(name=name):
                self.assertNotEqual(getattr(config.load({name: value}), fields[name]), getattr(default, fields[name]))
        self.assertEqual(config.load({"SIM_CMD": "off"}).sim_cmd, ())

    def test_bad_settings_are_refused(self):
        for name, value in (("HORIZONS", "7200,7200"), ("HORIZONS", "50400,7200"), ("HORIZONS", "x"),
                            ("RETENTION_BLOCKS", "0"), ("REQUEST_SPACING", "-1"), ("POLL_SECONDS", "0"),
                            ("NODE_URL", "no scheme"), ("LOG_LEVEL", "loud"), ("MAX_CALLS", "-2"),
                            ("CATCHUP_MAX_BLOCKS", "-1"), ("CATCHUP_MAX_BLOCKS", "x"), ("SIM_MAX_SECONDS", "0"),
                            ("FORECAST_STEP", "0"), ("FORECAST_STEP", "x"), ("NODE_URL", "[::1")):
            with self.subTest(name=name, value=value), self.assertRaises(config.ConfigError):
                config.load({name: value})
        with self.assertRaises(config.ConfigError) as refused:  # a URL that does not parse is not echoed
            config.load({"NODE_URL": "user:secret@[::1"})  # host:port form: http with this netloc
        self.assertNotIn("secret", str(refused.exception))

    def test_the_node_address_forms(self):
        # host:port with no scheme is http; a ws or wss address is http or https on the same port (a node
        # answers both on one port); the listen-all hosts 0 and 0.0.0.0 mean this machine's loopback.
        # The URLs are built from the one default, so this file holds no node address.
        loopback = urllib.parse.urlsplit(config.DEFAULT_NODE_URL).hostname
        sep = ":" + "//"
        want = local_url(9955)
        for given in ("0:9955", "0.0.0.0:9955", f"{loopback}:9955", f"  {loopback}:9955  ", want,
                      "ws" + sep + f"{loopback}:9955", "ws" + sep + "0:9955", "WS" + sep + f"{loopback}:9955"):
            with self.subTest(given=given):
                self.assertEqual(config.load({"NODE_URL": given}).node_url, want)
        for given, url in (("wss" + sep + "node.example:443/rpc", "https" + sep + "node.example:443/rpc"),
                           ("node.example:9944", "http" + sep + "node.example:9944"),
                           ("http" + sep + "u:p@0:9955", "http" + sep + f"u:p@{loopback}:9955"),
                           ("https" + sep + "[::1]:9944", "https" + sep + "[::1]:9944")):
            with self.subTest(given=given):
                self.assertEqual(config.load({"NODE_URL": given}).node_url, url)
        self.assertEqual(config.load({"NODE_URL": "0:9944"}).node_url, config.DEFAULT_NODE_URL)
        for bad, words in (("node.example", "no scheme and no port"), ("0:99999", "not a number"),
                           ("ws" + sep + "h:x", "not a number"), ("ftp" + sep + "h:1", "is not a node address"),
                           ("http" + sep + ":9944", "is not a node address"), ("a b:1", "is not a node address")):
            with self.subTest(bad=bad), self.assertRaisesRegex(config.ConfigError, words):
                config.load({"NODE_URL": bad})
        with self.assertRaises(config.ConfigError) as caught:  # the password is never shown
            config.load({"NODE_URL": "http" + sep + "u:secret@h:x"})
        self.assertNotIn("secret", str(caught.exception))

    def test_an_empty_value_counts_as_unset(self):
        # docker compose passes a name set to nothing in the shell or an .env file (NAME=) as "".
        # The modelling choices too: a blank ALPHA_OUT= takes its default, as a blank setting does.
        default = config.load({})
        names = list(config.DEFAULTS) + list(config.CHOICES)
        self.assertEqual(len(names), 24)
        for name in names:
            for empty in ("", "  ", "\t"):
                with self.subTest(name=name, value=empty):
                    self.assertEqual(config.load({name: empty}), default)
        every_empty = {name: "" for name in names}
        self.assertEqual(config.load(every_empty), default)
        self.assertEqual(config.load(every_empty).chosen, legacy.DEFAULT_CHOICES)
        self.assertEqual(loop.settings([], every_empty), default)
        self.assertEqual(loop.settings(["--max-blocks", "3"], every_empty).max_blocks, 3)
        self.assertEqual(loop.settings(["--alpha-held", "unburned"], every_empty).chosen["ALPHA_HELD"], "unburned")
        self.assertEqual(config.load({"ROOT_SELL": " ", "MINER_SELL": "none"}).chosen["ROOT_SELL"], "all")

    def test_a_bad_value_stops_the_loop_at_start_with_one_line(self):
        for name, value in (("NODE_URL", "no scheme"), ("REQUEST_SPACING", "-1"), ("RETENTION_BLOCKS", "0"),
                            ("HORIZONS", "x"), ("SIM_CMD", "'unclosed"), ("SIM_MAX_SECONDS", "0"),
                            ("POLL_SECONDS", "0"), ("MAX_CALLS_PER_BLOCK", "0"), ("CATCHUP_MAX_BLOCKS", "-1"),
                            ("BATCH_REQUESTS", "x"), ("LOG_LEVEL", "loud"), ("MAX_BLOCKS", "-1"), ("MAX_CALLS", "-2")):
            with self.subTest(name=name, value=value):
                out = io.StringIO()
                with contextlib.redirect_stdout(out), contextlib.redirect_stderr(out), \
                        mock.patch.object(loop, "setup_logging", side_effect=AssertionError("logging set up")), \
                        mock.patch.object(loop, "Loop", side_effect=AssertionError("the loop started")):
                    rc = loop.main([], {name: value})
                lines = out.getvalue().splitlines()
                self.assertEqual(rc, loop.EXIT_SETUP)
                self.assertEqual(len(lines), 1, lines)
                self.assertRegex(lines[0], r"^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\dZ ERROR STOP BAD_SETTING: " + name + "\\b")

    def test_the_public_domain_and_floor_are_pinned(self):
        self.assertEqual(hashlib.sha256(config.PUBLIC_DOMAIN.encode()).hexdigest(), PUBLIC_DOMAIN_SHA256)
        self.assertEqual(config.PUBLIC_SPACING_FLOOR, 2.0)
        with open(os.path.join(LOOP_DIR, "config.py")) as f:  # one literal line, the only place
            self.assertEqual(sum(ln.startswith("PUBLIC_DOMAIN = ") for ln in f), 1)

    def test_a_look_alike_of_the_public_domain_uses_the_setting_as_given(self):
        for host in ("x" + config.PUBLIC_DOMAIN, config.PUBLIC_DOMAIN + ".example", "node.example"):
            cfg = config.load({"NODE_URL": https_url(host), "REQUEST_SPACING": "0"})
            self.assertEqual((cfg.request_spacing, cfg.warnings), (0.0, ()), host)

    def test_a_public_endpoint_gets_the_floor_with_one_warning(self):
        # the domain itself and hosts under it (example names, built here, never contacted)
        for host in (config.PUBLIC_DOMAIN, "node-1." + config.PUBLIC_DOMAIN, "a.b." + config.PUBLIC_DOMAIN):
            for given in ("0", "1.5"):
                cfg = config.load({"NODE_URL": https_url(host.upper() + "."), "REQUEST_SPACING": given})
                self.assertEqual(cfg.request_spacing, 2.0)
                self.assertEqual(len(cfg.warnings), 1)
            cfg = config.load({"NODE_URL": https_url(host), "REQUEST_SPACING": "5"})
            self.assertEqual((cfg.request_spacing, cfg.warnings), (5.0, ()))

    def test_local_and_private_hosts_use_the_setting_as_given(self):
        for host in ("127.0.0.1", "[::1]", "10.0.0.5", "192.168.1.20", "host.docker.internal", "subtensor",
                     "node.example", "archive.chain.example"):
            cfg = config.load({"NODE_URL": https_url(host), "REQUEST_SPACING": "0"})
            self.assertEqual((cfg.request_spacing, cfg.warnings), (0.0, ()), host)

    def test_the_floor_spaces_posts_on_a_fake_clock_with_no_connection(self):
        host = "node-1." + config.PUBLIC_DOMAIN
        cfg = config.load({"NODE_URL": https_url(host), "REQUEST_SPACING": "0", "OUT_DIR": "/nowhere"})
        now, waits = [100.0], []

        def sleep(s):
            waits.append(round(s, 6))
            now[0] += s

        transport = AnsweringTransport()
        lp = loop.Loop(cfg, transport=transport, clock=lambda: now[0], sleep=sleep)
        self.assertIs(lp.transport, transport)
        self.assertEqual(lp.rpc.spacing, 2.0)
        for _ in range(3):
            seeder.read_head(lp.rpc)
            now[0] += 0.5  # half a second of other work between posts
        self.assertEqual(len(transport.bodies), 3)
        self.assertEqual(waits, [1.5, 1.5])

    def test_the_loop_code_names_no_runtime_spec_number(self):
        for name in sorted(os.listdir(LOOP_DIR)):
            if name.endswith((".py", ".txt")):
                with open(os.path.join(LOOP_DIR, name)) as f:
                    self.assertNotIn("497", f.read(), name)


def sha12_of(path):
    with open(path, "rb") as f:
        return hashlib.sha256(f.read()).hexdigest()[:12]


def items(path):
    with open(path) as f:
        return [tuple((ln.split() + ["-", "-"])[:5]) for ln in f if ln.strip()]


class Seeder(unittest.TestCase):
    def test_the_decls_copies_keep_the_recorder_items(self):
        # decls-counters.txt is a byte copy; decls.txt has five comments rewritten in plain words.
        self.assertEqual(sha12_of(seeder.COUNTER_DECLS), "f2aef9779f5e")
        self.assertEqual(sha12_of(seeder.DECLS), "404805df7eae")
        ours, fixture = items(seeder.DECLS), items(os.path.join(FIX, "golden2", "decls.txt"))
        self.assertEqual(len(ours), 113)
        self.assertEqual(ours[:len(fixture)], fixture)
        self.assertEqual(items(seeder.COUNTER_DECLS)[:20], items(os.path.join(FIX, "golden2", "decls-counters.txt")))

    def test_the_golden2_seed_is_rebuilt_from_the_fake_node(self):
        seed = golden_seed("golden2")
        node = fake_node.FakeNode([fake_node.block_from_seed(seed)])
        rpc = seeder.Rpc(fake_node.InProcessTransport(node), 0, 10, 32)
        head = seeder.read_head(rpc)
        decls = seeder.read_decls()
        info = seeder.read_info(rpc, head, decls)
        rebuilt = seeder.read_seed(rpc, info, decls, "fake")
        for key in ("block", "hash", "parent", "state_root", "spec_version", "netuids"):
            self.assertEqual(rebuilt[key], seed[key], key)
        missing = [k for k in seed["kv"] if k not in rebuilt["kv"]]
        differ = sum(1 for k, v in seed["kv"].items() if k in rebuilt["kv"] and rebuilt["kv"][k] != v)
        self.assertEqual((len(missing), differ), (0, 0))
        fixture_items = items(os.path.join(FIX, "golden2", "decls.txt"))
        extra_exact, _ = seeder.build_keys(decls[len(fixture_items):], seed["netuids"], [], seed["block"])
        extra = set(rebuilt["kv"]) - set(seed["kv"])
        self.assertEqual(extra, {"0x" + k.hex() for k in extra_exact})
        self.assertTrue(all(rebuilt["kv"][k] is None for k in extra))
        c = rpc.counters
        self.assertEqual((c.calls, c.requests), (3, 33))  # 6 info reads + 3 key pages, then 24 storage reads
        for post in node.posts[1:]:  # every read after the head read names the head hash
            for method, params in post:
                self.assertIn(head, params, method)

    def test_the_transport_opener_has_no_proxy_and_no_redirect_handler(self):
        opener = seeder.HttpTransport(config.DEFAULT_NODE_URL).opener
        self.assertEqual([type(h) for h in opener.handle_open["http"]], [urllib.request.HTTPHandler])
        self.assertEqual(set(opener.handle_error["http"]), {"default"})  # no handler for a 3xx code
        self.assertFalse(any(isinstance(h, (urllib.request.HTTPRedirectHandler, urllib.request.ProxyHandler))
                             for h in opener.handlers))


SITE_ROW = dict(tao_in=3.0, alpha_in=10.0, alpha_out=6.0, alpha_held=5.0, alpha_burned=1.0, alpha_protocol=0.0,
                weight=(1, 2), registered_at=1, refund_block=2, miner_burned=0.5, miner_slot=0.41)
DUMP = "alpha_in + alpha_held - alpha_protocol <= 0"
RAO = 10**9
Q64 = 1 << 64
QUARTER = legacy.U64_MAX // 4  # four slot parts: just under a quarter
# The Python program's writer test values for one subnet, as this port's raw inputs (TotalAlphaStaked 495:
# the site's alpha_held 495 + 5 = 500 = 600 - 100, the chain's counters), and its R w of 1,600 TAO.
RAW_ROW = dict(tao_in=300 * RAO, alpha_in=1000 * RAO, alpha_out=600 * RAO, alpha_burned=100 * RAO,
               alpha_protocol=5 * RAO, alpha_staked=495 * RAO, quote=4 * 10**17, fee_rate=65_535,
               root_prop_bits=1 << 31, miner_burned=1 << 32, moving_price_bits=-(1 << 30), registered_at=7,
               emission_enabled=False, participant_alpha=2 * RAO, pool_alpha=3 * RAO, chain_buy_tao=1 << 70,
               tao_reservoir=11, alpha_reservoir=12, mechanism=1,
               emission_weights=(0, 0, QUARTER, QUARTER, legacy.U64_MAX - 2 * QUARTER), refund_block=10)
WEIGHTED_ROOT = 1600.0
# The four legacy keys from the chain's own numbers (the other option of each choice that has one).
CHAIN_FORMS = {**legacy.DEFAULT_CHOICES, "ALPHA_HELD": "unburned", "ALPHA_BURNED": "counter", "ROOT_PROP": "stored",
               "BURN_PCT": "slot"}


class LegacyKeys(unittest.TestCase):
    """The Python program's own test vectors (its writer, field and price tests), without the outputs this
    port does not compute (the emission terms of the block-start hook and two site-fitted values)."""

    def test_the_writer_vector(self):
        """Its test_subnet_record_follows_the_default_choices: alpha_held 495 + 5, alpha_burned 600 - 500,
        root_prop 1600 / (1600 + 1000 + 600), burnpct 0.41 x MinerBurned 1."""
        row, observed, undefined = legacy.subnet_row(RAW_ROW, 4, weighted_root=WEIGHTED_ROOT)
        self.assertEqual(tuple(row), legacy.LEGACY_KEYS)
        self.assertEqual(row, {
            "price": 0.3, "trading_price": 0.45, "low_price": 300_000 / 1495**2, "tao_in": 300.0,
            "alpha_in": 1000.0, "alpha_out": 600.0, "alpha_held": 500.0, "alpha_burned": 100.0, "alpha_ratio": 2.0,
            "tao_locked": 300_000 / 1495, "tao_dereg_excess": 300 / 9, "liq_price": 0.6, "root_prop": 0.5,
            "yield_4wpct": None, "burnpct": 0.41})
        self.assertEqual((undefined, legacy.NULL_REASONS), ({}, {}))
        chain, chain_observed, _ = legacy.subnet_row(RAW_ROW, 4, CHAIN_FORMS, WEIGHTED_ROOT)
        self.assertEqual(chain, {**row, "burnpct": 0.5})  # the subnet's own slot, just under a half, x 1
        self.assertEqual(chain_observed, observed)  # observed carries the chain's numbers whatever the choices
        expect = {
            "moving_price": -0.25, "registered_at": 7, "alpha_protocol": 5.0, "balancer_weight": 0.4,
            "fee_rate": 65_535, "emission_enabled": False, "alpha_emission": 2.0, "alpha_injected": 3.0,
            "chain_buy_tao": (1 << 70) / RAO, "eq_price": 1_200_000 / 1500**2,
            "low_ratio_pct": 100 * (300_000 / 1495**2) / 0.3, "liq_ratio_pct": 100 * 0.6 / 0.3,
            "alpha_burned_pct": 100 / 6, "alpha_out_unburned": 500.0, "alpha_burned_counter": 100.0,
            "root_prop_stored": 0.5, "burn_share": 0.5, "tao_in_rao": "300000000000", "alpha_in_rao": "1000000000000",
            "alpha_out_rao": "600000000000", "alpha_held_rao": "500000000000", "alpha_burned_rao": "100000000000",
            "alpha_protocol_rao": "5000000000", "alpha_emission_rao": "2000000000",
            "alpha_injected_rao": "3000000000", "chain_buy_tao_rao": "1180591620717411303424",
            "tao_reservoir_rao": "11", "alpha_reservoir_rao": "12",
            "trading_price_bits": str(((3 << 63) * ((300 << 64) // 1000)) >> 64), "root_prop_bits": str(1 << 31),
            "moving_price_bits": str(-(1 << 30)), "balancer_weight_bits": "400000000000000000"}
        self.assertEqual(tuple(observed), legacy.OBSERVED_KEYS)
        self.assertEqual({k: v for k, v in observed.items() if k in expect}, expect)
        self.assertEqual({k for k, v in observed.items() if v is None}, set(legacy.OBSERVED_NULL_REASONS))
        self.assertEqual(len(expect) + len(legacy.OBSERVED_NULL_REASONS), 43)
        gateless = legacy.subnet_row(RAW_ROW, 4, weighted_root=WEIGHTED_ROOT, gated=False)[1]
        self.assertEqual(list(gateless), [k for k in legacy.OBSERVED_KEYS if k not in ("gate", "gate_bits")])

    def test_liq_price_after_the_refund_deployment_block_uses_alpha_in_plus_held(self):
        row, observed, _ = legacy.subnet_row({**RAW_ROW, "registered_at": 11})
        self.assertEqual((row["liq_price"], observed["registered_at"]), (300 / 1500, 11))

    def test_the_trading_price_is_the_chains_spot_one_on_a_mechanism_0_subnet(self):
        pool = {**RAW_ROW, "tao_in": 120 * RAO, "alpha_in": 60 * RAO, "quote": 25 * 10**16}
        stable, observed, _ = legacy.subnet_row({**pool, "mechanism": 0})
        self.assertEqual((stable["trading_price"], observed["trading_price_bits"]), (1.0, str(Q64)))
        dynamic, observed, _ = legacy.subnet_row(pool)
        self.assertEqual((dynamic["trading_price"], observed["trading_price_bits"]), (6.0, str(6 * Q64)))

    def test_the_spot_price_takes_two_quotients_and_saturates(self):
        p = legacy.spot(1, 5, 7, legacy.PERQUINTILL * 3 // 5)
        self.assertEqual(p, ((2 * Q64 // 3) * (5 * Q64 // 7)) >> 64)
        self.assertNotEqual(p, 10 * Q64 // 21)
        self.assertEqual(legacy.spot(1, legacy.U64_MAX, 1, legacy.PERQUINTILL // 100), legacy.U128_MAX)
        self.assertEqual(legacy.spot(1, 77, 0, legacy.PERQUINTILL // 2), 0)

    def test_burnpct_with_burn_pct_slot_uses_the_subnets_own_miner_slot(self):
        self.assertEqual(legacy.site_metrics(**SITE_ROW)["burnpct"], 0.41 * 0.5)
        self.assertEqual(legacy.site_metrics(**{**SITE_ROW, "miner_slot": 0.33001})["burnpct"], 0.33001 * 0.5)
        default = legacy.udiv(legacy.canonical_weights()[4], legacy.U64_MAX, 32) / 2**32
        self.assertEqual(round(default, 8), 0.41000229)
        raw = {**RAW_ROW, "tao_in": 3, "alpha_in": 10, "alpha_out": 6, "alpha_burned": 1, "alpha_protocol": 0,
               "alpha_staked": 5, "quote": 5 * 10**17, "registered_at": 1, "miner_burned": 1 << 31,
               "emission_weights": None, "refund_block": 2}
        self.assertEqual(legacy.subnet_row(raw, chosen=CHAIN_FORMS)[0]["burnpct"], default * 0.5)
        self.assertEqual(legacy.subnet_row(raw)[0]["burnpct"], 0.41 * 0.5)  # BURN_PCT=site, the default
        self.assertEqual(legacy.subnet_row(raw)[1]["burn_share"], default * 0.5)
        self.assertEqual((legacy.miner_slot(None), legacy.miner_slot((1, 2, 3, 4, 5)), legacy.miner_slot((1, 2, 3))),
                         (legacy.canonical_weights()[4], 5, 0))

    def test_liq_price_switches_regime_after_the_refund_block(self):
        before = legacy.site_metrics(**{**SITE_ROW, "registered_at": 2})
        after = legacy.site_metrics(**{**SITE_ROW, "registered_at": 3})
        self.assertEqual((before["liq_price"], before["dissolve_regime_b"]), (3 / 5, False))
        self.assertEqual((after["liq_price"], after["dissolve_regime_b"]), (3 / 15, True))

    def test_inconsistent_holdings_are_undefined_never_a_negative_number(self):
        row = {**SITE_ROW, "tao_in": 120.0, "alpha_in": 60.0, "alpha_out": 70.0, "alpha_held": 60.0, "alpha_burned": 10.0}
        for protocol in (121.0, 120.0):
            m = legacy.site_metrics(**{**row, "alpha_protocol": protocol})
            self.assertEqual((m["tao_locked"], m["low_price"], m["low_ratio_pct"]), (0.0, 0.0, 0.0))
            self.assertEqual(m["undefined"], {"low_price": DUMP, "tao_locked": DUMP, "low_ratio_pct": DUMP})
            self.assertEqual((m["price"], m["eq_price"], m["liq_price"]), (2.0, 2.0, 2.0))
        m = legacy.site_metrics(**{**row, "alpha_protocol": 119.0})
        self.assertEqual((m["tao_locked"], m["low_price"], m["undefined"]), (7200.0, 7200.0, {}))

    def test_every_zero_denominator_is_undefined_and_named(self):
        def undefined(**change):
            return legacy.site_metrics(**{**SITE_ROW, **change})["undefined"]

        self.assertEqual(undefined(), {})
        self.assertEqual(undefined(alpha_in=0.0),
                         dict.fromkeys(("price", "low_ratio_pct", "liq_ratio_pct"), "alpha_in = 0"))
        self.assertEqual(undefined(alpha_held=0.0),
                         dict.fromkeys(("liq_price", "alpha_ratio", "liq_ratio_pct"), "alpha_held = 0"))
        self.assertEqual(undefined(alpha_in=0.0, alpha_held=0.0, registered_at=3), {
            "low_price": DUMP, "tao_locked": DUMP, "price": "alpha_in = 0", "eq_price": "alpha_in + alpha_held = 0",
            "liq_price": "alpha_in + alpha_held = 0", "alpha_ratio": "alpha_held = 0", "low_ratio_pct": DUMP,
            "liq_ratio_pct": "alpha_in + alpha_held = 0"})
        self.assertEqual(undefined(alpha_out=0.0), {"alpha_burned_pct": "alpha_out = 0"})
        self.assertEqual(undefined(tao_in=0.0), {"low_ratio_pct": "price = 0", "liq_ratio_pct": "price = 0"})
        m = legacy.site_metrics(**{**SITE_ROW, "alpha_in": 0.0, "alpha_held": 0.0, "registered_at": 3})
        self.assertTrue(all(m[key] == 0.0 for key in m["undefined"]))

    def test_a_negative_alpha_held_is_undefined_in_every_output_that_uses_it(self):
        held = dict.fromkeys(legacy.USES_HELD, "alpha_held < 0")
        for registered_at in (1, 3):
            m = legacy.site_metrics(**{**SITE_ROW, "alpha_held": -1.0, "registered_at": registered_at})
            self.assertEqual(m["undefined"], held)
            self.assertEqual([m[key] for key in legacy.USES_HELD[1:]], [0.0] * 8)
            self.assertEqual((m["price"], m["alpha_burned_pct"]), (0.3, 100 / 6))
        self.assertEqual(legacy.site_metrics(**{**SITE_ROW, "alpha_held": -20.0})["undefined"], held)
        self.assertNotIn("alpha_held", legacy.site_metrics(**{**SITE_ROW, "alpha_held": 0.0})["undefined"])
        # only the chain's counters can give it (ALPHA_HELD=unburned): 600 - 700
        row, observed, undefined = legacy.subnet_row({**RAW_ROW, "alpha_burned": 700 * RAO}, chosen=CHAIN_FORMS)
        self.assertEqual((row["alpha_held"], undefined["alpha_held"]), (0.0, "alpha_held < 0"))
        self.assertEqual(observed["alpha_out_unburned"], -100.0)
        for key in ("alpha_held_rao", "eq_price", "low_ratio_pct", "liq_ratio_pct"):
            self.assertIsNone(observed[key], key)
        self.assertEqual(observed["alpha_burned_pct"], 100 * 700 / 600)
        reasons = document.observed_null_reasons({7: {"observed": observed}}, {7: undefined})
        self.assertEqual(reasons["alpha_held_rao"], "undefined on these rows: sn7 alpha_held < 0")
        self.assertEqual(reasons["etao"], legacy.OBSERVED_NULL_REASONS["etao"])

    def test_the_dereg_excess_is_int_zero_when_alpha_in_is_not_above_alpha_held(self):
        row, *_ = legacy.subnet_row({**RAW_ROW, "alpha_out": 1200 * RAO, "alpha_staked": 1095 * RAO})  # Hd 1100
        self.assertTrue(row["tao_dereg_excess"] == 0 and type(row["tao_dereg_excess"]) is int)

    def test_an_empty_pool_keeps_numbers(self):
        row, *_ = legacy.subnet_row({**RAW_ROW, "alpha_in": 0})
        self.assertEqual((row["price"], row["trading_price"], row["tao_dereg_excess"]), (0, 0, 0))
        self.assertEqual([k for k, v in row.items() if v is None], ["yield_4wpct"])

    def test_the_observed_keys_follow_the_schema(self):
        with open(SCHEMA_PATH) as f:
            props = json.load(f)["$defs"]["observed"]["properties"]
        self.assertEqual(tuple(props), terms.observed_order(legacy.OBSERVED_KEYS))


# The Python program's rows without a gate factor on golden 2 (its file writes no gate / gate_bits there).
GOLDEN2_GATELESS = [10, 23, 27, 47, 52, 69, 70, 72, 74, 78, 84, 87, 95, 100, 108, 115, 119, 126, 129, 130]


def chosen_row(changes, netuid=4, **raw):
    """legacy.subnet_row on the writer vector, with some choices changed from the defaults."""
    return legacy.subnet_row({**RAW_ROW, **raw}, netuid, {**legacy.DEFAULT_CHOICES, **changes}, WEIGHTED_ROOT)


class Choices(unittest.TestCase):
    """The eight modelling choices, each at its default and at its other value, on the Python program's
    writer vector (T 300, A 1000, alpha_out 600, AlphaBurned 100, P 5, R w 1600)."""

    def test_the_eight_settings_are_the_python_programs(self):
        self.assertEqual(config.CHOICES, {
            "ALPHA_OUT": (("chain", "site"), "chain"), "ALPHA_HELD": (("site", "unburned"), "site"),
            "ALPHA_BURNED": (("site", "counter"), "site"), "ROOT_PROP": (("site", "stored"), "site"),
            "BURN_PCT": (("site", "slot"), "site"), "YIELD_BASE": (("site", "stake"), "site"),
            "ROOT_SELL": (("all", "none"), "all"), "MINER_SELL": (("all", "none"), "all")})
        self.assertEqual(list(config.CHOICES), list(legacy.DEFAULT_CHOICES))
        self.assertEqual(legacy.DEFAULT_CHOICES, {k: d for k, (_, d) in config.CHOICES.items()})
        self.assertEqual(config.load({}).chosen, legacy.DEFAULT_CHOICES)

    def test_alpha_out_chain_is_subnet_alpha_out_and_site_adds_the_sites_patch(self):
        chain, observed, _ = chosen_row({})
        self.assertEqual((chain["alpha_out"], chain["alpha_burned"], chain["root_prop"]), (600.0, 100.0, 0.5))
        for netuid, patch in ((1, 17_473), (64, 17_473), (65, 4_950), (66, 2_003), (67, 0)):
            with self.subTest(netuid=netuid):
                row, site_observed, _ = chosen_row({"ALPHA_OUT": "site"}, netuid)
                out = (600 + patch) * RAO
                self.assertEqual(row["alpha_out"], out / RAO)
                self.assertEqual(row["alpha_burned"], (out - 500 * RAO) / RAO)  # follows: out less the site's held
                self.assertEqual(row["root_prop"], WEIGHTED_ROOT / (WEIGHTED_ROOT + 1000 * RAO / 10**9 + out / 10**9))
                self.assertEqual(site_observed["alpha_burned_pct"], 100 * (out - 500 * RAO) / out)
                self.assertEqual(site_observed["alpha_out_rao"], "600000000000")  # the chain's, either way
        self.assertEqual(observed["alpha_out_rao"], "600000000000")

    def test_alpha_held_site_counts_the_stake_and_unburned_the_chains_counters(self):
        site, site_observed, _ = chosen_row({}, alpha_staked=395 * RAO)  # 395 + 5 = 400, not 600 - 100
        unburned, unburned_observed, _ = chosen_row({"ALPHA_HELD": "unburned"}, alpha_staked=395 * RAO)
        self.assertEqual((site["alpha_held"], unburned["alpha_held"]), (400.0, 500.0))
        self.assertEqual((site_observed["alpha_held_rao"], unburned_observed["alpha_held_rao"]),
                         ("400000000000", "500000000000"))
        T, A = 300 * RAO, 1000 * RAO
        for row, observed, held in ((site, site_observed, 400 * RAO), (unburned, unburned_observed, 500 * RAO)):
            self.assertEqual(observed["eq_price"], 4 * T * A / (A + held) ** 2)
            self.assertEqual(row["liq_price"], T / held)
            self.assertEqual(row["alpha_ratio"], A / held)
            self.assertEqual(observed["alpha_out_unburned"], 500.0)
        self.assertEqual(document.ALPHA_HELD_SOURCE, {
            "site": "TotalAlphaStaked + SubnetProtocolAlpha: the alpha staked on the subnet plus the protocol's "
                    "alpha, as the site counts it",
            "unburned": "SubnetAlphaOut - AlphaAssets.AlphaBurned: the subnet's outstanding alpha less the "
                        "burned-alpha counter"})

    def test_alpha_burned_site_is_alpha_out_less_the_sites_held_and_counter_is_alpha_burned(self):
        site, site_observed, _ = chosen_row({}, alpha_staked=395 * RAO)
        counter, counter_observed, _ = chosen_row({"ALPHA_BURNED": "counter"}, alpha_staked=395 * RAO)
        self.assertEqual((site["alpha_burned"], counter["alpha_burned"]), (200.0, 100.0))
        self.assertEqual((site_observed["alpha_burned_pct"], counter_observed["alpha_burned_pct"]),
                         (100 * 200 * RAO / (600 * RAO), 100 * 100 * RAO / (600 * RAO)))
        for observed in (site_observed, counter_observed):
            self.assertEqual((observed["alpha_burned_counter"], observed["alpha_burned_rao"]), (100.0, "100000000000"))

    def test_root_prop_site_is_the_root_weight_share_and_stored_is_root_prop(self):
        site, site_observed, _ = chosen_row({}, root_prop_bits=1 << 30)
        stored, stored_observed, _ = chosen_row({"ROOT_PROP": "stored"}, root_prop_bits=1 << 30)
        self.assertEqual((site["root_prop"], stored["root_prop"]), (0.5, 0.25))
        self.assertEqual((site_observed["root_prop_stored"], stored_observed["root_prop_stored"]), (0.25, 0.25))
        self.assertEqual(legacy.root_weight(100 * RAO, legacy.U64_MAX), 100.0)
        empty = {"alpha_in": 0, "alpha_out": 0, "alpha_burned": 0, "alpha_staked": 0, "alpha_protocol": 0}
        row, _, undefined = legacy.subnet_row({**RAW_ROW, **empty}, 4, legacy.DEFAULT_CHOICES, 0.0)
        self.assertEqual((row["root_prop"], undefined["root_prop"]), (0.0, legacy.ROOT_ZERO))
        row, _, undefined = legacy.subnet_row({**RAW_ROW, **empty}, 4, {**legacy.DEFAULT_CHOICES, "ROOT_PROP": "stored"},
                                              0.0)
        self.assertEqual((row["root_prop"], "root_prop" in undefined), (0.5, False))

    def test_burn_pct_site_is_041_and_slot_is_the_subnets_own_miner_slot(self):
        site, site_observed, _ = chosen_row({}, miner_burned=1 << 31)
        slot, slot_observed, _ = chosen_row({"BURN_PCT": "slot"}, miner_burned=1 << 31)
        self.assertEqual((site["burnpct"], slot["burnpct"]), (0.41 * 0.5, 0.5 * 0.5))
        self.assertEqual((site_observed["burn_share"], slot_observed["burn_share"]), (0.25, 0.25))

    def test_yield_base_and_the_selling_choices_change_no_key_of_the_rows(self):
        seed = golden_seed("golden2")
        default = document.rows_at_h(seed, 8_334_450)
        for changes in ({"YIELD_BASE": "stake"}, {"MINER_SELL": "none"}, {"ROOT_SELL": "none", "MINER_SELL": "none"}):
            with self.subTest(changes=changes):
                self.assertEqual(document.rows_at_h(seed, 8_334_450, {**legacy.DEFAULT_CHOICES, **changes}), default)
        flipped = document.rows_at_h(seed, 8_334_450, {**legacy.DEFAULT_CHOICES, "ALPHA_HELD": "unburned"})
        self.assertNotEqual(flipped, default)

    def test_each_choice_takes_its_two_values_and_a_bad_one_stops_the_start(self):
        for name, (allowed, default) in config.CHOICES.items():
            for value in allowed:
                env = {name: value, **({"MINER_SELL": "none"} if (name, value) == ("ROOT_SELL", "none") else {})}
                with self.subTest(name=name, value=value):
                    self.assertEqual(config.load(env).chosen[name], value)
            for bad in ("x", allowed[1].upper(), f" {allowed[1]}"):  # a blank one is unset (Settings)
                with self.subTest(name=name, bad=bad), self.assertRaises(config.ConfigError) as e:
                    config.load({name: bad})
                self.assertEqual(str(e.exception), f"{name} must be one of {', '.join(allowed)}, not {bad!r}")
        with self.assertRaises(config.ConfigError) as e:
            config.load({"ROOT_SELL": "none"})  # with MINER_SELL all, the default
        self.assertEqual(str(e.exception), "ROOT_SELL=none with MINER_SELL=all has no forecast scenario; use "
                                           "all/all, all/none or none/none")
        self.assertEqual(config.load({"MINER_SELL": "none"}).chosen["ROOT_SELL"], "all")

    def test_a_flag_wins_over_the_environment_and_a_bad_flag_stops_the_start_with_one_line(self):
        cfg = loop.settings(["--alpha-held", "unburned", "--burn-pct", "slot"],
                            {"ALPHA_HELD": "site", "BURN_PCT": "site", "ROOT_PROP": "stored"})
        self.assertEqual(cfg.chosen, {**legacy.DEFAULT_CHOICES, "ALPHA_HELD": "unburned", "BURN_PCT": "slot",
                                      "ROOT_PROP": "stored"})
        names = [f"--{name.lower().replace('_', '-')}" for name in config.CHOICES]
        self.assertEqual(names[0], "--alpha-out")
        for flag, name in zip(names, config.CHOICES):
            value = config.CHOICES[name][0][1]
            extra = ["--miner-sell", "none"] if name == "ROOT_SELL" else []
            self.assertEqual(loop.settings([flag, value, *extra], {}).chosen[name], value)
        with self.assertRaises(config.ConfigError):  # the flag wins, and the pair none / all is refused
            loop.settings(["--root-sell", "none"], {"ROOT_SELL": "all", "MINER_SELL": "all"})
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            code = loop.main(["--alpha-held", "x"], {"ALPHA_HELD": "site"})
        self.assertEqual(code, loop.EXIT_SETUP)
        lines = out.getvalue().splitlines()
        self.assertEqual(len(lines), 1)
        self.assertTrue(lines[0].endswith(" ERROR STOP BAD_SETTING: ALPHA_HELD must be one of site, unburned, "
                                          "not 'x'"), lines[0])
        # A blank flag is a value given on purpose: it is refused, not taken as unset as a blank variable is.
        for blank in ("", " "):
            with self.subTest(blank=blank), self.assertRaises(config.ConfigError) as e:
                loop.settings(["--alpha-held", blank], {"ALPHA_HELD": "unburned"})
            self.assertEqual(str(e.exception), f"ALPHA_HELD must be one of site, unburned, not {blank!r}")
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            code = loop.main(["--alpha-out", ""], {})
        self.assertEqual(code, loop.EXIT_SETUP)
        self.assertEqual(len(out.getvalue().splitlines()), 1)
        self.assertTrue(out.getvalue().rstrip("\n").endswith(" ERROR STOP BAD_SETTING: ALPHA_OUT must be one of "
                                                             "chain, site, not ''"), out.getvalue())

    def test_the_gate_keys_are_left_out_where_the_python_program_has_no_gate_factor(self):
        q64 = 1 << 64
        base = dict(networks_added=True, first_emission=b"\x01", subtoken_enabled=True, registration_allowed=True,
                    mechanism=1, moving_price_bits=1 << 32, miner_burned_bits=0)
        shares = legacy.demand_shares({
            0: base,  # root: never in the emit set
            1: base,
            2: {**base, "miner_burned_bits": 1 << 32},  # its miners burn everything: a zero share
            3: {**base, "moving_price_bits": -(1 << 32)},  # a negative moving price counts as 0
            4: {**base, "registration_allowed": False},
            5: {**base, "first_emission": None},
            6: {**base, "mechanism": 0},  # a stable subnet's price is 1.0
            7: {**base, "networks_added": False},
            8: {**base, "subtoken_enabled": False},
        })
        self.assertEqual(shares, {1: q64 // 2, 2: 0, 3: 0, 6: q64 // 2})
        parts, _, _ = document.rows_at_h(golden_seed("golden2"))
        self.assertEqual(sorted(n for n, p in parts.items() if "gate" not in p["observed"]), GOLDEN2_GATELESS)
        self.assertTrue(all(("gate" in p["observed"]) == ("gate_bits" in p["observed"]) for p in parts.values()))
        # NetworkRegistrationAllowed unset is the chain's default: registration allowed
        seed = golden_seed("golden2")
        kv, unset = dict(seed["kv"]), 0
        for n in seed["netuids"]:
            key = seeder.map_key(document.SUB, "NetworkRegistrationAllowed", "Identity", n)
            if kv.get(key) == "0x01":
                kv[key], unset = None, unset + 1
        self.assertGreater(unset, 0)
        self.assertEqual(document.gated(dict(seed, kv=kv)), document.gated(seed))


@needs_bin
class ChoicesInTheFile(unittest.TestCase):
    def test_a_non_default_pair_lands_in_meta_and_in_the_rows(self):
        h = Harness(self, [fake_node.block_from_seed(golden_seed("golden2"))],
                    env={"ALPHA_HELD": "unburned", "BURN_PCT": "slot"}).start()
        doc, _ = check_file(self, h.at(0))
        meta = doc["meta"]
        self.assertEqual(meta["choices"], {**legacy.DEFAULT_CHOICES, "ALPHA_HELD": "unburned", "BURN_PCT": "slot"})
        self.assertEqual(meta["alpha_held_source"], document.ALPHA_HELD_SOURCE["unburned"])
        rows = {k: v for k, v in doc.items() if k.startswith("sn")}
        for name, row in rows.items():
            self.assertEqual(row["burnpct"], row["observed"]["burn_share"], name)
            if row["observed"]["alpha_held_rao"] is not None:
                self.assertEqual(row["alpha_held"], row["observed"]["alpha_out_unburned"], name)
        self.assertEqual(len(h.capture.lines("INFO", "choices=ALPHA_OUT=chain,ALPHA_HELD=unburned,ALPHA_BURNED=site,"
                                                     "ROOT_PROP=site,BURN_PCT=slot,YIELD_BASE=site,ROOT_SELL=all,"
                                                     "MINER_SELL=all")), 1)
        h2 = Harness(self, [fake_node.block_from_seed(golden_seed("golden2"))]).start()
        doc2, _ = check_file(self, h2.at(0))
        self.assertEqual(doc2["meta"]["choices"], legacy.DEFAULT_CHOICES)
        self.assertEqual(doc2["meta"]["alpha_held_source"], document.ALPHA_HELD_SOURCE["site"])
        self.assertTrue(any(doc[name]["burnpct"] != doc2[name]["burnpct"] for name in rows))
        self.assertTrue(any(doc[name]["alpha_held"] != doc2[name]["alpha_held"] for name in rows))


class InfoValues(unittest.TestCase):
    def test_the_info_answers_decode_with_the_chains_defaults(self):
        def info(refund, api):
            return {"refund_block_raw": refund, "block_emission_raw": api[seeder.BLOCK_EMISSION_API],
                    "subnet_to_prune_raw": api[seeder.SUBNET_TO_PRUNE_API]}

        given = info("0x" + (8_334_450).to_bytes(8, "little").hex(), fake_node.api_answers(7 * RAO, 5))
        self.assertEqual(document.info_values(given), (8_334_450, 7 * RAO, 5))
        absent = info(None, fake_node.api_answers())
        self.assertEqual(document.info_values(absent), (0, fake_node.FAKE_BLOCK_EMISSION, None))
        for bad in ({"subnet_to_prune_raw": "0x0105"}, {"block_emission_raw": "0x01"}, {"refund_block_raw": "0x00"}):
            with self.subTest(bad=bad), self.assertRaises(document.BadSeed):
                document.info_values({**absent, **bad})


class TopKeys(unittest.TestCase):
    def test_the_observed_root_sell_counts_root_once_and_every_other_added_subnet(self):
        seed = golden_seed("golden2")
        sv = document.SeedValues(seed)
        self.assertTrue(0 in seed["netuids"] and sv.flag("NetworksAdded", 0))  # root is an added netuid too

        def key(n):
            return seeder.map_key("SubtensorModule", "SubnetRootSellTao", "Identity", n)

        self.assertTrue(all(seed["kv"].get(key(n)) in (None, "0x" + "00" * 8) for n in seed["netuids"]))
        seed["kv"][key(0)] = "0x" + (7 * RAO).to_bytes(8, "little").hex()
        seed["kv"][key(1)] = "0x" + (3).to_bytes(8, "little").hex()
        api = fake_node.api_answers()
        info = {"refund_block_raw": None, "block_emission_raw": api[seeder.BLOCK_EMISSION_API],
                "subnet_to_prune_raw": api[seeder.SUBNET_TO_PRUNE_API]}
        parts, _, _ = document.rows_at_h(seed)
        totals = document.top_at_h(seed, parts, info)["totals"]
        self.assertEqual(totals["root_sell_tao_observed_rao"], str(7 * RAO + 3))


class DrainNote(unittest.TestCase):
    def test_the_rows_of_null_consensus_subnets_get_the_note(self):
        seed = golden_seed("golden2")
        nulls = document.null_consensus(seed)  # read from the seed
        self.assertEqual(nulls, [24, 37, 42, 57, 58, 116, 120])
        rows, not_started, _ = document.rows_at_h(seed)
        noted = sorted(n for n, parts in rows.items() if parts["drain_note"] is not None)
        self.assertEqual(noted, sorted(set(nulls) - set(not_started)))  # 57 has not started: no row
        self.assertEqual(len(noted), 6)
        self.assertTrue(all(rows[n]["drain_note"] == document.DRAIN_NOTE for n in noted))
        self.assertEqual(document.DRAIN_NOTE,
                         "null consensus: if no UID holds stake, this drain goes to miners, not validators")

    def test_a_yuma_subnet_flipped_to_null_gets_the_note(self):
        seed = golden_seed("golden2")
        key = seeder.map_key("SubtensorModule", "SubnetEpochConsensus", "Identity", 1)
        self.assertIn(seed["kv"][key], (None, "0x00"))
        self.assertIsNone(document.rows_at_h(seed)[0][1]["drain_note"])
        seed["kv"][key] = "0x01"
        self.assertEqual(document.rows_at_h(seed)[0][1]["drain_note"], document.DRAIN_NOTE)
        seed["kv"][key] = "0x02"
        with self.assertRaises(document.BadSeed):
            document.rows_at_h(seed)


MERGED_KV_SHA256 = "3ed926145b2a7d4f14afb2d0497b33f979264609396f72051ce3b81ac0b614be"
# the canonical form (sorted keys, compact) of the kv of the recorded merge seed-golden2-gamma-merged.json
# (sha12 7daa48f67ff7): the golden-2 seed plus the 27 keys read at its hash. Its file is not copied here:
# its provenance notes name internal file roles and node addresses.


class GammaAddon(unittest.TestCase):
    def test_the_derived_keys_equal_the_recorded_list(self):
        keys = gamma.derive_keys(golden_seed("golden2"))
        with open(os.path.join(FIX, "gamma", "golden2-gamma-keys.txt")) as f:
            recorded = [ln.strip() for ln in f if ln.strip()]
        # compared without printing: the keys hold account ids
        self.assertTrue(keys == recorded, f"{len(keys)} derived keys, {len(recorded)} recorded, not equal")
        self.assertEqual(len(keys), 27)

    def test_the_merged_seed_equals_the_recorded_merge(self):
        seed = golden_seed("golden2")
        arch = read_json(os.path.join(FIX, "gamma", "golden2-gamma-9631888-arch.json"))
        served = dict(seed, kv={**seed["kv"], **arch["kv"]})
        node = fake_node.FakeNode([fake_node.block_from_seed(served)])
        rpc = seeder.Rpc(fake_node.InProcessTransport(node), 0, 10, 32)
        keys = gamma.derive_keys(seed)
        merged = gamma.merged(seed, gamma.read(rpc, seed, keys))
        canonical = json.dumps(merged["kv"], sort_keys=True, separators=(",", ":")).encode()
        self.assertEqual(hashlib.sha256(canonical).hexdigest(), MERGED_KV_SHA256)
        self.assertEqual((rpc.counters.calls, rpc.counters.requests), (1, 1))
        self.assertEqual(node.posts[0][0][1][1], seed["hash"])


def two_golden_blocks(name, tamper=None):
    """Block B (the golden seed) and block B+1, whose counters are the chain's own record of B+1 (the
    fixture's child file) over the seed's other storage."""
    seed, child = golden_seed(name), golden_child(name)
    kv1 = {**seed["kv"], **child["kv"]}
    if tamper:
        tamper(kv1)
    h1 = child.get("hash") if isinstance(child.get("hash"), str) else \
        "0x" + hashlib.sha256(f"block after {seed['hash']}".encode()).hexdigest()
    seed1 = dict(seed, block=seed["block"] + 1, hash=h1, parent=seed["hash"], kv=kv1)
    return [fake_node.block_from_seed(seed),
            fake_node.block_from_seed(seed1, timestamp_ms=fake_node.TIMESTAMP_BASE_MS + 12_000)]


@needs_bin
class GoldenEndToEnd(unittest.TestCase):
    def test_next_equals_the_chain_record_of_the_next_block(self):
        for name in GOLDEN:
            with self.subTest(name=name):
                seed, child = golden_seed(name), golden_child(name)
                h = Harness(self, [fake_node.block_from_seed(seed)]).start()
                doc = read_json(h.at(0))
                emit, drained = verify.derive_sets(seed, seed["block"] + 1)
                self.assertEqual((len(emit), drained), (128, []))
                chain, chain_top = document.counter_values(child["kv"], emit, "child")
                compared = 0
                for n in emit:
                    self.assertEqual(doc[f"sn{n}"]["next"], chain[n], f"netuid {n}")
                    compared += len(chain[n])
                self.assertEqual(doc["next"], chain_top)
                self.assertEqual(compared + 1, 128 * 12 + 1)
                self.assertEqual(h.bin_calls(), ["version", "step"])

    def test_the_meter_counts_128_of_128_and_finds_one_tampered_counter(self):
        h = Harness(self, two_golden_blocks("golden2")).start()
        B = GOLDEN["golden2"]
        self.assertIsNone(read_json(h.at(0))["meta"]["native_meter"])
        meta = read_json(h.at(1))["meta"]
        self.assertEqual(meta["native_meter"], {"predicted_at": B, "subnets": 128, "counters": 13, "equal": 128,
                                                "mismatch": []})
        self.assertEqual(meta["native_meter_total"], {"blocks": 1, "subnet_blocks": 128, "equal": 128})
        self.assertEqual(len(h.capture.lines("INFO", "meter=128/128")), 1)

        key = verify.sub_key("SubnetTaoInEmission", 5)

        def tamper(kv):
            v = int.from_bytes(bytes.fromhex(kv[key][2:]), "little") + 1
            kv[key] = "0x" + v.to_bytes(8, "little").hex()

        h = Harness(self, two_golden_blocks("golden2", tamper)).start()
        h.at(0)
        m = read_json(h.at(1))["meta"]["native_meter"]
        self.assertEqual((m["subnets"], m["equal"], len(m["mismatch"])), (128, 127, 1))
        miss = m["mismatch"][0]
        self.assertEqual((miss["netuid"], miss["counter"], int(miss["chain"]) - int(miss["ours"])),
                         (5, "SubnetTaoInEmission", 1))


@needs_bin
class TermsFailure(unittest.TestCase):
    """A missing or guard-failed emission-terms file: the terms keys are null with the file's reason,
    the block is still written, and one WARN names the keys and the block for each run of such blocks."""

    def test_a_missing_or_guard_failed_terms_file_nulls_the_keys_with_its_reason_and_the_blocks_go_on(self):
        seed = golden_seed("golden2")
        B = seed["block"]
        lost = "the step wrote no emission-terms file (FileNotFoundError)"
        guard = 'guard: the hook\'s line "Subnet emissions:..." is differs against the terms computed before the step'
        nulled = ("tao_emission_rao", "etao_rao", "validator_pending_rao", "emission_share_bits", "gate_bits")

        def missing(path):
            os.remove(path)

        def guard_failed(path):  # what the step writes when a hook line differs: every value but S0 null
            doc = read_json(path)
            for row in doc["per_netuid"].values():
                row.update(dict.fromkeys(nulled))
            doc["null_reasons"] = dict.fromkeys(nulled, guard)
            with open(path, "w") as f:
                json.dump(doc, f)

        plan = [missing, missing, None, guard_failed, guard_failed]
        now, real_fill = [None], terms.fill

        def fill(parts, path):
            if now[0] is not None:
                now[0](path)
            return real_fill(parts, path)

        h = Harness(self, fake_node.chain_from_seed(seed, len(plan))).start()
        with mock.patch.object(terms, "fill", fill):
            for i, how in enumerate(plan):
                now[0] = how
                doc = read_json(h.at(i))  # written, with a reason for every null (check_file)
                self.assertEqual(doc["meta"]["block"], B + i)
                reasons = doc["meta"]["native_null_reasons"]["observed"]
                rows = [v["observed"] for k, v in doc.items() if k.startswith("sn")]
                if how is None:
                    self.assertTrue(all(row["etao"] is not None and row["yield_per_day"] is not None for row in rows))
                    self.assertEqual(terms.failed_keys({k: reasons[k] for k in terms.KEYS if k in reasons}), [])
                    continue
                why = lost if how is missing else guard
                for k in terms.KEYS:
                    self.assertTrue(all(row.get(k) is None for row in rows), k)  # gate keys only on gated rows
                    self.assertEqual(reasons[k], why, k)
        self.assertEqual(h.bin_calls().count("step"), len(plan))
        warns = h.capture.lines("WARN", "emission terms")
        self.assertEqual(len(warns), 2, warns)  # one per run of failed blocks, not one per block
        self.assertTrue(warns[0].startswith(f"block {B}: ") and "etao" in warns[0] and lost in warns[0], warns[0])
        self.assertTrue(warns[1].startswith(f"block {B + 3}: ") and "tao_emission" in warns[1] and guard in warns[1],
                        warns[1])
        self.assertEqual(h.capture.lines("INFO", "emission terms"),
                         [f"block {B + 2}: the step's emission terms are whole again"])


@needs_bin
class Cadence(unittest.TestCase):
    def test_a_gap_past_the_catch_up_limit_jumps_to_the_newest_block_with_one_warning(self):
        seed = golden_seed("golden2")
        B = seed["block"]
        h = Harness(self, fake_node.chain_from_seed(seed, 6), env={"CATCHUP_MAX_BLOCKS": "2"}).start()
        h.at(0)
        h.at(4)
        warns = h.capture.lines("WARN", "gap")
        self.assertEqual(warns, [f"gap: blocks {B + 1} to {B + 3} were not read (3 blocks, more than "
                                 f"CATCHUP_MAX_BLOCKS=2 behind); jumping to block {B + 4}"])
        self.assertIsNone(h.at(4))  # the same head again: nothing to do
        h.at(5)
        self.assertEqual(h.block_files(), [f"dtaostats-{b}.json" for b in (B, B + 4, B + 5)])
        self.assertIsNone(read_json(os.path.join(h.out, "blocks", f"dtaostats-{B + 4}.json"))["meta"]["native_meter"])
        self.assertEqual(h.latest()["meta"]["native_meter"]["predicted_at"], B + 4)
        self.assertEqual(len(h.capture.lines("INFO", "flags=gap")), 1)
        self.assertEqual(h.bin_calls().count("step"), 3)

    def test_retention_keeps_the_newest_block_files(self):
        seed = golden_seed("golden2")
        B = seed["block"]
        h = Harness(self, fake_node.chain_from_seed(seed, 6), env={"RETENTION_BLOCKS": "3"}).start()
        for i in range(6):
            h.at(i)
        self.assertEqual(h.block_files(), [f"dtaostats-{B + i}.json" for i in (3, 4, 5)])
        self.assertEqual(h.latest()["block"], B + 5)

    def test_the_latest_file_is_replaced_atomically(self):
        seed = golden_seed("golden2")
        h = Harness(self, fake_node.chain_from_seed(seed, 6)).start()
        latest = os.path.join(h.out, "dtaostats.json")
        renames, real_replace = [], os.replace

        def replace(src, dst):
            renames.append((src, dst))
            real_replace(src, dst)

        bad, done = [], threading.Event()

        def reader():
            while not done.is_set():
                try:
                    with open(latest, "rb") as f:
                        json.loads(f.read())
                except FileNotFoundError:
                    pass
                except ValueError:
                    bad.append(1)

        t = threading.Thread(target=reader)
        t.start()
        try:
            os.replace = replace
            for i in range(4):
                h.at(i)
        finally:
            os.replace = real_replace
            done.set()
            t.join()
        self.assertEqual(bad, [])
        writes = [(s, d) for s, d in renames if d.endswith(".json") and "/sim/" not in d]
        self.assertEqual(len(writes), 8)
        for src, dst in writes:
            self.assertEqual(os.path.dirname(src), os.path.dirname(dst))
            self.assertTrue(os.path.basename(src).startswith(".tmp-"))
        self.assertEqual([os.path.basename(d) for _, d in writes[:2]], ["dtaostats-9631888.json", "dtaostats.json"])
        # a failed rename of the latest file leaves the previous one whole and no temp file behind
        with open(latest, "rb") as f:
            before = f.read()

        def failing(src, dst):
            if dst == latest:
                raise OSError(28, "No space left on device")
            real_replace(src, dst)

        os.replace = failing
        try:
            self.assertIsNone(h.at(4))
        finally:
            os.replace = real_replace
        with open(latest, "rb") as f:
            self.assertEqual(f.read(), before)
        self.assertEqual([n for n in os.listdir(h.out) if n.startswith(".tmp-")], [])
        self.assertEqual(len(h.capture.lines("WARN", "could not be written")), 1)


def storage_hashes(posts):
    """The block hash of each post that reads storage values, in order."""
    out = []
    for post in posts:
        hashes = sorted({params[1] for method, params in post if method == "state_queryStorageAt"})
        if hashes:
            out.append(hashes[0] if len(hashes) == 1 else tuple(hashes))
    return out


def asked(posts, name, i=0):
    """Parameter i of every request named `name`, in order."""
    return [params[i] for post in posts for method, params in post if method == name]


@needs_bin
class CatchUp(unittest.TestCase):
    """A new head at most CATCHUP_MAX_BLOCKS (100 by default) past the last block read: every block in
    between is read at its own hash and written, in order, before the head. Further on: a jump."""

    def run_gap(self, distance):
        seed = golden_seed("golden2")
        chain = fake_node.chain_from_seed(seed, distance + 1)
        h = Harness(self, chain).start()
        h.at(0)
        before = len(h.node.posts)
        h.at(distance)
        return seed["block"], chain, h, h.node.posts[before:]

    def meta_of(self, h, block):
        return read_json(os.path.join(h.out, "blocks", f"dtaostats-{block}.json"))["meta"]

    def test_the_next_block_needs_no_catch_up(self):
        B, chain, h, posts = self.run_gap(1)
        self.assertEqual(h.block_files(), [f"dtaostats-{B}.json", f"dtaostats-{B + 1}.json"])
        self.assertEqual(len(posts), 3)
        self.assertEqual(asked(posts, "chain_getBlockHash"), [B + 1])  # in the info post: no post of its own
        self.assertEqual(h.capture.lines("INFO", "catching up") + h.capture.lines("WARN"), [])
        self.assertEqual(h.latest()["meta"]["native_meter"]["predicted_at"], B)

    def test_one_missed_block_is_read_at_its_own_hash_before_the_head(self):
        B, chain, h, posts = self.run_gap(2)
        self.assertEqual(h.block_files(), [f"dtaostats-{B + i}.json" for i in range(3)])
        # the head; its info, which asks the hash of B+1 too; the info and storage of B+1; the head's storage
        self.assertEqual(len(posts), 5)
        self.assertEqual(asked(posts, "chain_getHeader"), [chain[2]["hash"], chain[1]["hash"]])
        self.assertEqual(storage_hashes(posts), [chain[1]["hash"], chain[2]["hash"]])
        self.assertEqual(h.capture.lines("INFO", "catching up"),
                         [f"catching up: blocks {B + 1} to {B + 1} (1 block) before the head"])
        self.assertEqual(h.capture.lines("WARN"), [])
        for i, calls in ((1, 2), (2, 3)):
            meta = self.meta_of(h, B + i)
            self.assertEqual((meta["native_meter"]["predicted_at"], meta["calls"]), (B + i - 1, calls))
        self.assertEqual(h.latest()["meta"]["native_meter_total"]["blocks"], 2)

    def test_a_head_100_blocks_on_is_reached_through_every_block_in_order(self):
        B, chain, h, posts = self.run_gap(100)
        self.assertEqual(h.block_files(), [f"dtaostats-{B + i}.json" for i in range(101)])
        self.assertEqual(len(posts), 1 + 1 + 99 * 2 + 1)
        self.assertEqual(asked(posts, "chain_getBlockHash"), list(range(B + 1, B + 100)))
        self.assertEqual(asked(posts, "chain_getHeader"), [chain[100]["hash"]] + [b["hash"] for b in chain[1:100]])
        self.assertEqual(storage_hashes(posts), [b["hash"] for b in chain[1:]])
        for i in range(1, 101):
            meta = self.meta_of(h, B + i)
            self.assertEqual((meta["block"], meta["native_meter"]["predicted_at"], meta["calls"]),
                             (B + i, B + i - 1, 2 if i < 100 else 3))
        for i in (1, 50, 99):
            check_file(self, os.path.join(h.out, "blocks", f"dtaostats-{B + i}.json"))
        self.assertEqual(h.latest()["meta"]["native_meter_total"]["blocks"], 100)
        self.assertEqual(len(h.capture.lines("INFO", "catching up: blocks")), 1)
        self.assertEqual(len(h.capture.lines("INFO", "flags=catch_up")), 99)
        self.assertEqual(h.capture.lines("WARN"), [])
        self.assertEqual(h.bin_calls().count("step"), 101)

    def test_a_head_101_blocks_on_is_a_jump_with_one_warning(self):
        B, chain, h, posts = self.run_gap(101)
        self.assertEqual(h.block_files(), [f"dtaostats-{B}.json", f"dtaostats-{B + 101}.json"])
        self.assertEqual(len(posts), 3)
        self.assertEqual(h.capture.lines("WARN"), [
            f"gap: blocks {B + 1} to {B + 100} were not read (100 blocks, more than CATCHUP_MAX_BLOCKS=100 behind); "
            f"jumping to block {B + 101}"])
        self.assertEqual(h.capture.lines("INFO", "catching up"), [])
        self.assertIsNone(h.latest()["meta"]["native_meter"])
        self.assertEqual(h.bin_calls().count("step"), 2)

    def test_a_missed_block_without_a_hash_is_skipped_with_one_warning(self):
        seed = golden_seed("golden2")
        B = seed["block"]
        h = Harness(self, fake_node.chain_from_seed(seed, 3)).start()
        h.at(0)
        del h.node.by_number[B + 1]  # the node no longer gives that block's hash
        before = len(h.node.posts)
        h.at(2)
        posts = h.node.posts[before:]
        # the head; its info (no hash for B+1); three tries of the hash alone; the head's storage
        self.assertEqual(len(posts), 6)
        self.assertEqual(asked(posts, "chain_getBlockHash"), [B + 1] * 4)
        self.assertEqual(h.waits[-2:], [1.0, 2.0])
        self.assertEqual(len(h.capture.lines("WARN", f"the hash of block {B + 1} failed 3 times")), 1)
        self.assertEqual(h.block_files(), [f"dtaostats-{B}.json", f"dtaostats-{B + 2}.json"])
        self.assertIsNone(h.latest()["meta"]["native_meter"])

    def test_a_hash_that_gives_another_block_ends_the_catch_up_with_one_warning(self):
        seed = golden_seed("golden2")
        B = seed["block"]
        chain = fake_node.chain_from_seed(seed, 4)
        h = Harness(self, chain).start()
        h.at(0)
        h.node.by_number[B + 1] = chain[2]  # the node gives block B+2's hash for block B+1
        n = len(h.node.posts)
        h.at(3)
        posts = h.node.posts[n:]
        self.assertEqual(h.capture.lines("WARN"), [f"the hash given for block {B + 1} is block {B + 2}; the catch-up stops"])
        # the head; its info (asking the hash of B+1); the info at that hash; the head's storage
        self.assertEqual(len(posts), 4)
        self.assertEqual(asked(posts, "chain_getHeader"), [chain[3]["hash"], chain[2]["hash"]])
        self.assertEqual(h.block_files(), [f"dtaostats-{B}.json", f"dtaostats-{B + 3}.json"])
        self.assertIsNone(h.latest()["meta"]["native_meter"])  # no meter across the blocks not read
        self.assertEqual(h.bin_calls().count("step"), 2)


LRU_KEY = "0x" + seeder.prefix("System", "LastRuntimeUpgrade").hex()


def lru_value(spec):
    """System.LastRuntimeUpgrade after an upgrade to `spec`: SCALE compact(spec) ++ the spec name."""
    assert 64 <= spec < 1 << 14  # the two-byte compact mode
    name = b"node-subtensor"
    return "0x" + (((spec << 2) | 1).to_bytes(2, "little") + bytes([len(name) << 2]) + name).hex()


def spec_chain(seed, specs):
    """Consecutive blocks that hold the seed's storage, with the given runtime spec versions. A block of
    another spec than the seed's also holds that spec in System.LastRuntimeUpgrade, as after an upgrade."""
    blocks = []
    for b, s in zip(fake_node.chain_from_seed(seed, len(specs)), specs):
        b = dict(b, spec_version=s)
        if s != seed["spec_version"]:
            b["store"] = {**b["store"], LRU_KEY: lru_value(s)}
        blocks.append(b)
    return blocks


def capture_log():
    capture = Capture()
    loop.log.handlers = [capture]
    loop.log.setLevel(logging.DEBUG)
    loop.log.propagate = False
    return capture


SPEC_FIX = "rebuild for the node's release: tools/bump.sh <that release's subtensor commit>"


@needs_bin
class SpecChange(unittest.TestCase):
    """The node moves to another runtime spec than this build's: the loop keeps writing, flags it, and
    runs the step and the simulation with NATIVE_NODE_SPEC set to the node's spec."""

    def mismatch(self, node, build, since):
        return {"node_spec": node, "build_spec": build, "since_block": since, "fix": SPEC_FIX}

    def test_the_test_chain_holds_the_new_spec_in_the_upgrade_marker(self):
        seed = golden_seed("golden2")
        ours = seed["spec_version"]
        self.assertEqual(seed["kv"][LRU_KEY], lru_value(ours))  # the encoding above is the chain's
        chain = spec_chain(seed, [ours, ours + 1])
        self.assertEqual((chain[0]["store"][LRU_KEY], chain[1]["store"][LRU_KEY]), (lru_value(ours), lru_value(ours + 1)))

    def test_another_spec_keeps_the_files_coming_flagged_and_the_same_spec_again_clears_the_flag(self):
        seed = golden_seed("golden2")
        B, ours = seed["block"], seed["spec_version"]
        other = ours + 1
        chain = spec_chain(seed, [ours, ours, other, other, ours])
        h = Harness(self, chain).start()
        h.at(0)
        h.at(1)
        self.assertIsNone(h.latest()["meta"]["native_spec_mismatch"])
        self.assertEqual(h.latest()["meta"]["native_null_reasons"]["meta"]["native_spec_mismatch"],
                         "the node runs this build's runtime spec")
        code, line = health.check(h.out)
        self.assertEqual(code, 0)
        self.assertNotIn("runtime spec", line)
        # the node moves to another spec: the block is still read, replayed and written, flagged
        path = h.at(2)
        self.assertEqual(os.path.basename(path), f"dtaostats-{B + 2}.json")
        meta = h.latest()["meta"]
        self.assertEqual(meta["native_spec_mismatch"], self.mismatch(other, ours, B + 2))
        self.assertEqual((meta["spec_version"], meta["stale"]), (other, False))
        self.assertNotIn("native_spec_mismatch", meta["native_null_reasons"]["meta"])
        self.assertEqual(meta["native_meter"]["predicted_at"], B + 1)  # the live check goes on across it
        self.assertGreater(len([k for k in h.latest() if k.startswith("sn")]), 0)  # rows, as on any block
        warns = h.capture.lines("WARN")
        self.assertEqual(len(warns), 1, warns)
        self.assertIn(f"the node runs runtime spec {other} from block {B + 2}; this build is spec {ours}. "
                      "Blocks are still written", warns[0])
        self.assertIn(f"fix: {SPEC_FIX}", warns[0])
        self.assertEqual(h.capture.lines("ERROR"), [])
        self.assertEqual(len(h.capture.lines("INFO", "flags=spec_mismatch")), 1)
        code, line = health.check(h.out)
        self.assertEqual(code, 0)
        self.assertIn(f"the node runs runtime spec {other} since block {B + 2}, this build spec {ours}", line)
        # the same spec on: no second warning, the flag stays, since the first block
        h.at(3)
        self.assertEqual(h.latest()["meta"]["native_spec_mismatch"], self.mismatch(other, ours, B + 2))
        self.assertEqual(len(h.capture.lines("WARN")), 1)
        self.assertEqual(len(h.capture.lines("INFO", "flags=spec_mismatch")), 2)
        # the node runs this build's spec again: one INFO line, the flag cleared
        h.at(4)
        self.assertIsNone(h.latest()["meta"]["native_spec_mismatch"])
        again = h.capture.lines("INFO", "again, this build's")
        self.assertEqual(again, [f"the node runs runtime spec {ours} again, this build's, at block {B + 4} "
                                 f"(it ran spec {other} from block {B + 2})"])
        self.assertEqual(h.block_files(), [f"dtaostats-{B + i}.json" for i in range(5)])
        self.assertEqual(h.bin_calls().count("step"), 5)
        self.assertEqual(h.bin_calls().count("version"), 1)
        self.assertIsNone(h.loop.mismatch)

    def test_another_spec_at_the_first_block_writes_a_flagged_file(self):
        seed = golden_seed("golden2")
        B, other = seed["block"], seed["spec_version"] + 1
        h = Harness(self, spec_chain(seed, [other])).start()
        path = h.at(0)
        self.assertEqual(os.path.basename(path), f"dtaostats-{B}.json")
        self.assertEqual(h.latest()["meta"]["native_spec_mismatch"], self.mismatch(other, other - 1, B))
        self.assertEqual(health.check(h.out)[0], 0)
        self.assertEqual(h.bin_calls().count("step"), 1)

    def test_the_step_is_told_the_nodes_spec_only_while_they_differ(self):
        self.assertEqual(loop.node_spec_env({"A": "1", "NATIVE_NODE_SPEC": "7"}, None), {"A": "1"})
        self.assertEqual(loop.node_spec_env({"A": "1"}, 499), {"A": "1", "NATIVE_NODE_SPEC": "499"})
        self.assertEqual(loop.node_spec_env({"NATIVE_NODE_SPEC": "7"}, 499), {"NATIVE_NODE_SPEC": "499"})

    def test_a_new_runtime_that_lacks_or_changed_a_runtime_api_skips_its_blocks_with_a_warning(self):
        seed = golden_seed("golden2")
        B, ours = seed["block"], seed["spec_version"]
        good = fake_node.api_answers()
        emission, prune = seeder.BLOCK_EMISSION_API, seeder.SUBNET_TO_PRUNE_API
        cases = {"no block emission API": ({prune: good[prune]}, [emission]),
                 "no subnet to prune API": ({emission: good[emission]}, [prune]),
                 "neither API": ({}, [emission, prune]),
                 "a changed answer": ({emission: 42, prune: good[prune]}, [emission])}
        for name, (api, named) in cases.items():
            with self.subTest(name):
                chain = spec_chain(seed, [ours, ours + 1, ours + 1])
                for b in chain[1:]:
                    b["api"] = api
                h = Harness(self, chain).start()
                h.at(0)
                latest = os.path.join(h.out, "dtaostats.json")
                with open(latest, "rb") as f:
                    before = f.read()
                n = len(h.node.posts)
                self.assertIsNone(h.at(1))
                # the head, one info post (no retry: the other spec explains the API errors), the storage
                self.assertEqual([[m for m, _ in p][0] for p in h.node.posts[n:]],
                                 ["chain_getFinalizedHead", "chain_getHeader", "state_queryStorageAt"])
                self.assertEqual(h.loop.mismatch, {"spec": ours + 1, "since": B + 1})
                warns = h.capture.lines("WARN")
                self.assertEqual(len(warns), 2, warns)
                self.assertIn(f"the node runs runtime spec {ours + 1} from block {B + 1}", warns[0])
                self.assertEqual([x for x in (emission, prune) if x in warns[0]], named)
                self.assertIn(f"block {B + 1} is skipped: ", warns[1])
                with open(latest, "rb") as f:
                    self.assertEqual(f.read(), before)  # kept as it was; the health check sees its age
                self.assertEqual(h.capture.lines("ERROR"), [])
                self.assertIsNone(h.at(2))
                self.assertEqual(len(h.capture.lines("WARN")), 3)  # one more skipped block, no second spec line

    def test_a_runtime_api_error_at_this_builds_spec_is_a_node_error_tried_again(self):
        seed = golden_seed("golden2")
        B = seed["block"]
        chain = fake_node.chain_from_seed(seed, 2)
        chain[1]["api"] = {seeder.SUBNET_TO_PRUNE_API: "0x00"}
        h = Harness(self, chain).start()
        h.at(0)
        n = len(h.node.posts)
        self.assertIsNone(h.at(1))
        self.assertEqual(len(h.node.posts) - n, 4)  # the head, then three tries of the info post
        warns = h.capture.lines("WARN", "failed 3 times")
        self.assertEqual(len(warns), 1)
        self.assertIn(f"the runtime API {seeder.BLOCK_EMISSION_API} at a block of runtime spec {seed['spec_version']}",
                      warns[0])
        self.assertIsNone(h.loop.mismatch)
        self.assertEqual(h.block_files(), [f"dtaostats-{B}.json"])

    def test_a_restart_during_another_spec_warns_once_more_and_keeps_writing(self):
        seed = golden_seed("golden2")
        B, ours = seed["block"], seed["spec_version"]
        other = ours + 1
        chain = spec_chain(seed, [ours, other, other])
        h = Harness(self, chain).start()
        h.at(0)
        h.at(1)
        h2 = Harness(self, chain, out=h.out).start()  # a new process on the same output folder
        path = h2.at(2)
        self.assertEqual(os.path.basename(path), f"dtaostats-{B + 2}.json")
        self.assertEqual(len(h2.capture.lines("WARN")), 1)
        self.assertEqual(h2.latest()["meta"]["native_spec_mismatch"], self.mismatch(other, ours, B + 2))
        self.assertEqual(health.check(h2.out)[0], 0)

    def test_a_catch_up_goes_on_through_a_spec_change(self):
        seed = golden_seed("golden2")
        B, ours = seed["block"], seed["spec_version"]
        chain = spec_chain(seed, [ours, ours, ours + 1, ours + 1, ours + 1])
        h = Harness(self, chain).start()
        h.at(0)
        h.node.head = 4
        path, _ = h.loop.iterate()
        self.assertEqual(os.path.basename(path), f"dtaostats-{B + 4}.json")
        self.assertEqual(h.block_files(), [f"dtaostats-{B + i}.json" for i in range(5)])
        self.assertEqual(len(h.capture.lines("WARN")), 1)
        for i, want in ((1, None), (2, self.mismatch(ours + 1, ours, B + 2)), (4, self.mismatch(ours + 1, ours, B + 2))):
            with open(os.path.join(h.out, "blocks", f"dtaostats-{B + i}.json")) as f:
                self.assertEqual(json.load(f)["meta"]["native_spec_mismatch"], want, i)

    def test_a_catch_up_goes_on_past_new_spec_blocks_that_lack_the_runtime_apis(self):
        seed = golden_seed("golden2")
        B, ours = seed["block"], seed["spec_version"]
        chain = spec_chain(seed, [ours, ours, ours + 1, ours + 1, ours + 1])
        for b in chain[2:]:
            b["api"] = {}  # the new runtime answers neither runtime API
        h = Harness(self, chain).start()
        h.at(0)
        h.node.head = 4
        path, _ = h.loop.iterate()
        self.assertEqual(os.path.basename(path), f"dtaostats-{B + 1}.json")  # the last file written
        self.assertEqual(h.block_files(), [f"dtaostats-{B}.json", f"dtaostats-{B + 1}.json"])
        warns = h.capture.lines("WARN")
        self.assertEqual(len(warns), 4, warns)  # the spec line, then blocks B+2, B+3 and the head skipped
        for api in (seeder.BLOCK_EMISSION_API, seeder.SUBNET_TO_PRUNE_API):
            self.assertIn(api, warns[0])
        self.assertEqual(h.capture.lines("ERROR"), [])


class Health(unittest.TestCase):
    def setUp(self):
        self.out = tempfile.mkdtemp(prefix="health-test-")
        self.addCleanup(shutil.rmtree, self.out, True)
        self.path = os.path.join(self.out, "dtaostats.json")

    def put(self, text):
        with open(self.path, "w") as f:
            f.write(text)
        return os.stat(self.path).st_mtime

    def test_missing_old_unreadable_and_stale_files_are_unhealthy(self):
        self.assertEqual(health.check(self.out)[0], 1)
        t = self.put(json.dumps({"block": 7, "meta": {"block": 7, "stale": False}}))
        self.assertEqual(health.check(self.out, now=t + 1), (0, "HEALTHY block 7, file 1 s old"))
        self.assertEqual(health.check(self.out, now=t + 299)[0], 0)
        self.assertEqual(health.check(self.out, now=t + 301)[0], 1)
        t = self.put("{not json")
        self.assertEqual(health.check(self.out, now=t)[0], 1)
        t = self.put(json.dumps({"meta": {"stale": True, "stale_since": 9, "stale_reason": "another spec"}}))
        self.assertEqual(health.check(self.out, now=t), (1, "UNHEALTHY stale since block 9: another spec"))

    def test_the_command_reads_the_output_folder_setting(self):
        cmd = [sys.executable, "-I", "-B", os.path.join(LOOP_DIR, "health.py")]
        env = {"OUT_DIR": self.out, "PATH": os.environ.get("PATH", "")}
        p = subprocess.run(cmd, env=env, capture_output=True, text=True, timeout=30)
        self.assertEqual((p.returncode, len(p.stdout.splitlines())), (1, 1))
        self.put(json.dumps({"block": 7, "meta": {"stale": False}}))
        p = subprocess.run(cmd, env=env, capture_output=True, text=True, timeout=30)
        self.assertEqual(p.returncode, 0, p.stdout)


class SimResultFile(unittest.TestCase):
    """The running simulation's result file, read as it is rewritten."""

    def runner(self):
        out = tempfile.mkdtemp(prefix="sim-test-")
        self.addCleanup(shutil.rmtree, out, True)
        cfg = config.load({"OUT_DIR": out, "SIM_CMD": "simulate", "HORIZONS": "10,20"})
        runner = simrunner.SimRunner(cfg, [], seeder.DECLS, loop.log)
        os.makedirs(runner.dir)
        path = os.path.join(out, "sim-b5.json")
        runner.run = {"result": path, "t0": runner.clock(), "label": "b5", "block": 5, "seen": None}
        return runner, path

    def test_a_result_read_while_it_is_written_is_read_again_once_whole(self):
        runner, path = self.runner()
        whole = json.dumps({"meta": {"sim_block": 5, "horizons_reached": [10, 20]}, "subnets": {"1": {"none": {
            h: {"alpha_yield_pct": 1.0, "price_drop_pct": 0.5} for h in ("10", "20")}}}}).encode()
        with open(path, "wb") as f:
            f.write(whole[:40])  # half written
        stamp = os.stat(path).st_mtime_ns
        self.assertIsNone(runner._partial())
        self.assertIsNone(runner.current)
        with open(path, "ab") as f:
            f.write(whole[40:])
        os.utime(path, ns=(stamp, stamp))  # the rest written within the same clock tick: the same time
        self.assertEqual(runner._partial(), "updated")
        self.assertEqual((runner.current["sim_block"], runner.current["horizons_reached"]), (5, [10, 20]))
        self.assertIsNone(runner._partial())  # unchanged: not carried again

    def test_a_result_that_grows_between_the_read_and_the_stat_is_read_again(self):
        runner, path = self.runner()
        whole = json.dumps({"meta": {"sim_block": 5, "horizons_reached": [10, 20]}, "subnets": {"1": {"none": {
            h: {"alpha_yield_pct": 1.0, "price_drop_pct": 0.5} for h in ("10", "20")}}}}).encode()
        with open(path, "wb") as f:
            f.write(whole[:40])
        stamp = os.stat(path).st_mtime_ns
        real_fstat = os.fstat

        def grow_then_fstat(fd):  # the writer adds the rest after the read, within the same clock tick
            with open(path, "ab") as f:
                f.write(whole[40:])
            os.utime(path, ns=(stamp, stamp))
            return real_fstat(fd)

        with mock.patch.object(simrunner.os, "fstat", grow_then_fstat):
            self.assertIsNone(runner._partial())  # the 40 bytes read do not parse
        self.assertEqual(os.stat(path).st_size, len(whole))
        self.assertEqual(runner._partial(), "updated")  # the size read (40) is kept, so the whole file is read
        self.assertEqual(runner.current["sim_block"], 5)

    def test_a_checkpoint_holds_the_horizons_reached_and_the_others_are_not_reached_yet(self):
        cell = {"alpha_yield_pct": 1.0, "price_drop_pct": 0.5}
        doc = {"meta": {"complete": False, "sim_block": 5, "horizons": [10]}, "subnets": {"1": {"none": {"10": cell}}}}
        sim = simrunner.parse_result(doc, (10, 20))
        self.assertEqual(sim["horizons_reached"], [10])
        self.assertEqual(sim["subnets"]["1"]["none"], {
            "10": cell, "20": {"alpha_yield_pct": None, "price_drop_pct": None, "reason": "not reached yet"}})
        for bad in ([], [15], [True], None, [10, 30], [10, 20]):  # [10, 20]: it lists 20 but does not hold it
            with self.subTest(horizons=bad), self.assertRaises(simrunner.BadResult):
                simrunner.parse_result(dict(doc, meta=dict(doc["meta"], horizons=bad)), (10, 20))
        whole = {"meta": {"complete": True, "sim_block": 5, "horizons": [10, 20]},
                 "subnets": {"1": {"none": {"10": cell, "20": cell}}}}
        self.assertEqual(simrunner.parse_result(whole, (10, 20))["horizons_reached"], [10, 20])

    def test_the_newest_whole_checkpoint_is_carried_and_a_temporary_name_is_never_read(self):
        runner, path = self.runner()
        out = os.path.dirname(path)
        runner.run["upto"] = [os.path.join(out, f"sim-b5.upto-{h}.json") for h in (20, 10)]
        cell = {"alpha_yield_pct": 1.0, "price_drop_pct": 0.5}

        def put(name, horizons, complete=False):
            doc = {"meta": {"complete": complete, "sim_block": 5, "horizons": horizons},
                   "subnets": {"1": {"none": {str(h): cell for h in horizons}}}}
            with open(os.path.join(out, name), "w") as f:
                json.dump(doc, f)

        self.assertIsNone(runner._partial())  # nothing yet
        put("sim-b5.upto-10.json", [10])
        self.assertEqual(runner._partial(), "updated")
        self.assertEqual(runner.current["horizons_reached"], [10])
        self.assertIsNone(runner._partial())  # the same file: not carried again
        with open(os.path.join(out, "sim-b5.upto-20.json.tmp"), "w") as f:
            f.write('{"meta": {"complete": fal')  # being written under its temporary name
        self.assertIsNone(runner._partial())
        put("sim-b5.upto-20.json", [10, 20])
        self.assertEqual(runner._partial(), "updated")
        self.assertEqual(runner.current["horizons_reached"], [10, 20])
        put("sim-b5.json", [10, 20], complete=True)
        self.assertEqual(runner._partial(), "updated")  # the final file wins over the checkpoints
        self.assertEqual(runner.current["subnets"]["1"]["none"]["20"], cell)

    def test_a_result_whose_sim_block_is_not_a_block_number_is_refused(self):
        by_h = {h: {"alpha_yield_pct": 1.0, "price_drop_pct": 0.5} for h in ("10", "20")}
        for bad in (True, False, -1, 1.5, "5", None):
            with self.subTest(sim_block=bad), self.assertRaises(simrunner.BadResult):
                simrunner.parse_result({"meta": {"sim_block": bad}, "subnets": {"1": {"none": by_h}}}, (10, 20))
        self.assertEqual(simrunner.parse_result({"meta": {"sim_block": 0}, "subnets": {"1": {"none": by_h}}},
                                                (10, 20))["sim_block"], 0)

    def test_rows_drop_a_simulation_older_than_21600_blocks(self):
        sim = {"sim_block": 1000, "subnets": {"1": {"none": {"10": {"alpha_yield_pct": 1.0, "price_drop_pct": 0.5}}}}}
        groups, carried = document.sim_groups(sim, [1, 2], (10,), 1000 + 21_600)
        self.assertTrue(carried)
        self.assertEqual(groups[1]["none"]["10"], {"alpha_yield_pct": 1.0, "price_drop_pct": 0.5})
        self.assertIsNone(groups[2]["none"]["10"]["alpha_yield_pct"])
        self.assertEqual(document.sim_groups(sim, [1, 2], (10,), 1000 + 21_601), ({}, False))
        self.assertEqual(document.SIM_STALE_BLOCKS, 21_600)

    def test_a_result_for_another_block_than_the_runs_is_refused(self):
        cell = {"alpha_yield_pct": 1.0, "price_drop_pct": 0.5}
        doc = {"meta": {"complete": False, "sim_block": 6, "horizons": [10]}, "subnets": {"1": {"none": {"10": cell}}}}
        with self.assertRaisesRegex(simrunner.BadResult, "meta.sim_block is 6, not the run's block 5"):
            simrunner.parse_result(doc, (10, 20), 5)
        self.assertEqual(simrunner.parse_result(doc, (10, 20), 6)["sim_block"], 6)
        runner, path = self.runner()
        upto = os.path.join(os.path.dirname(path), "sim-b5.upto-10.json")
        runner.run["upto"] = [upto]
        with open(upto, "w") as f:
            json.dump(doc, f)
        self.assertIsNone(runner._partial())  # sim_block 6 in the run of block 5: not carried
        self.assertIsNone(runner.current)

    def test_meta_horizons_wins_over_horizons_reached_in_a_checkpoint(self):
        cell = {"alpha_yield_pct": 1.0, "price_drop_pct": 0.5}
        doc = {"meta": {"complete": False, "sim_block": 5, "horizons": [10], "horizons_reached": [10, 20]},
               "subnets": {"1": {"none": {"10": cell, "20": cell}}}}
        sim = simrunner.parse_result(doc, (10, 20))
        self.assertEqual(sim["horizons_reached"], [10])
        self.assertEqual(sim["subnets"]["1"]["none"]["20"]["reason"], "not reached yet")

    def test_a_checkpoints_pending_checks_are_kept_and_only_from_a_checkpoint(self):
        cell = {"alpha_yield_pct": 1.0, "price_drop_pct": 0.5}
        doc = {"meta": {"complete": False, "sim_block": 5, "horizons": [10]}, "subnets": {"1": {"none": {"10": cell}}}}
        self.assertNotIn("run_checks_pending", simrunner.parse_result(doc, (10, 20)))  # an older simulate
        names = ["drains_vs_epochs", "bucket_conservation"]
        with_checks = dict(doc, meta=dict(doc["meta"], run_checks_pending=names))
        self.assertEqual(simrunner.parse_result(with_checks, (10, 20))["run_checks_pending"], names)
        for bad in ("drains_vs_epochs", [1], [""], {"a": 1}):
            with self.subTest(run_checks_pending=bad), self.assertRaises(simrunner.BadResult):
                simrunner.parse_result(dict(doc, meta=dict(doc["meta"], run_checks_pending=bad)), (10, 20))
        whole = {"meta": {"complete": True, "sim_block": 5, "horizons": [10, 20], "run_checks_pending": names},
                 "subnets": {"1": {"none": {"10": cell, "20": cell}}}}
        self.assertNotIn("run_checks_pending", simrunner.parse_result(whole, (10, 20)))

    def test_a_final_file_is_complete_only_when_its_meta_says_so(self):
        cell = {"alpha_yield_pct": 1.0, "price_drop_pct": 0.5}
        whole = {"meta": {"complete": True, "sim_block": 5, "horizons": [10, 20]},
                 "subnets": {"1": {"none": {"10": cell, "20": cell}}}}
        self.assertEqual(simrunner.parse_result(whole, (10, 20), 5, complete=True)["horizons_reached"], [10, 20])
        for bad in (False, "absent", "true", 1, None):
            meta = {k: v for k, v in whole["meta"].items() if k != "complete"}
            if bad != "absent":
                meta["complete"] = bad
            doc = dict(whole, meta=meta)
            with self.subTest(complete=bad):
                with self.assertRaisesRegex(simrunner.BadResult, "^not complete: its meta.complete is not true$"):
                    simrunner.parse_result(doc, (10, 20), 5, complete=True)
                # read while the run goes on, the same file is carried (as not complete)
                self.assertEqual(simrunner.parse_result(doc, (10, 20), 5)["horizons_reached"], [10, 20])

    def test_only_a_saved_result_marked_complete_is_loaded(self):
        runner, _ = self.runner()
        cell = {"alpha_yield_pct": 1.0, "price_drop_pct": None, "reason": "r"}
        sim = {"sim_block": 5, "sim_s": 1.5, "label": "b5", "horizons_reached": [10, 20],
               "subnets": {"1": {"none": {"10": cell, "20": cell}}}}
        runner._save(sim)
        path = os.path.join(runner.dir, simrunner.LATEST)
        saved = read_json(path)
        self.assertIs(saved["complete"], True)
        loaded = runner.load()
        self.assertEqual((loaded["sim_block"], loaded["subnets"], loaded["complete"]), (5, sim["subnets"], True))
        self.assertIs(runner.current, loaded)
        # a file not marked complete (one an older build saved, partial results included) is not loaded
        for bad in (False, "absent", "true", 1, None):
            doc = {k: v for k, v in saved.items() if k != "complete"}
            if bad != "absent":
                doc["complete"] = bad
            with open(path, "w") as f:
                json.dump(doc, f)
            runner.current = None
            with self.subTest(complete=bad):
                with self.assertLogs(loop.log, "WARNING") as logs:
                    self.assertIsNone(runner.load())
                self.assertIn("not complete: its meta.complete is not true", logs.output[0])
                self.assertIsNone(runner.current)
        for bad in ([], "x", 5):  # not an object: refused with one line, not a crash at start
            with open(path, "w") as f:
                json.dump(bad, f)
            with self.subTest(saved=bad):
                with self.assertLogs(loop.log, "WARNING") as logs:
                    self.assertIsNone(runner.load())
                self.assertIn("it is not a JSON object", logs.output[0])

    def test_no_checkpoint_is_read_while_a_complete_result_is_held_and_none_is_saved(self):
        runner, path = self.runner()
        upto = os.path.join(os.path.dirname(path), "sim-b5.upto-10.json")
        runner.run["upto"] = [upto]
        cell = {"alpha_yield_pct": 1.0, "price_drop_pct": 0.5}
        with open(upto, "w") as f:
            json.dump({"meta": {"complete": False, "sim_block": 5, "horizons": [10]},
                       "subnets": {"1": {"none": {"10": cell}}}}, f)
        held = {"sim_block": 1, "subnets": {}, "horizons_reached": [10, 20], "complete": True}
        runner.current = held
        self.assertIsNone(runner._partial())
        self.assertIs(runner.current, held)
        runner.current = None  # a cold start: the checkpoint is carried, not saved
        self.assertEqual(runner._partial(), "updated")
        self.assertEqual((runner.current["horizons_reached"], runner.current["complete"]), ([10], False))
        self.assertFalse(os.path.exists(os.path.join(runner.dir, simrunner.LATEST)))


@needs_bin
class NodeErrors(unittest.TestCase):
    def test_a_refusal_stops_reading_for_good_and_marks_the_latest_file_stale_without_exiting(self):
        for status in (403, 429):
            with self.subTest(status=status):
                seed = golden_seed("golden2")
                B = seed["block"]
                # posts 1-3 read block B; 4 the head again (no new block; a wait, and the head steps on);
                # 5 the head; 6 the info of B+1: refused, and so is any later post
                h = Harness(self, fake_node.chain_from_seed(seed, 3),
                            fail=lambda n, post, s=status: (s, b"too many requests") if n >= 6 else None)
                after = []

                def sleep(s):
                    h.waits.append(s)
                    h.node.head += 1
                    if h.loop.refused is not None:
                        after.append(s)
                    if len(after) == 4 or len(h.waits) >= 30:  # bounded: a loop that retries cannot hang
                        h.loop.request_stop()

                h.loop.sleep = sleep
                self.assertEqual(h.loop.run(), loop.EXIT_STOPPED)  # it ran on until the stop signal
                self.assertEqual(len(h.node.posts), 6)
                self.assertEqual(after, [3.0] * 4)  # four more polls, with no node call
                self.assertEqual(h.capture.lines("ERROR"), [
                    f"the node refused requests with HTTP {status}; reading has stopped; check the node's rate "
                    f"limit, then restart (NODE_URL={config.redact(h.cfg.node_url)})"])
                doc, _ = check_file(self, os.path.join(h.out, "dtaostats.json"))
                meta = doc["meta"]
                self.assertEqual((meta["stale"], meta["stale_since"], meta["stale_fix"], meta["stale_reason"]),
                                 (True, B + 1, loop.REFUSED_FIX,
                                  f"the node refused requests with HTTP {status}; reading has stopped"))
                self.assertEqual((doc["block"], len([k for k in doc if k.startswith("sn")])), (B, 128))
                self.assertEqual(h.block_files(), [f"dtaostats-{B}.json"])
                p = subprocess.run([sys.executable, "-I", "-B", os.path.join(LOOP_DIR, "health.py")],
                                   env={"OUT_DIR": h.out, "PATH": os.environ.get("PATH", "")},
                                   capture_output=True, text=True, timeout=30)
                self.assertEqual(p.returncode, 1, p.stdout)
                self.assertIn(f"HTTP {status}", p.stdout)

    def test_a_refusal_during_a_catch_up_ends_it_at_once(self):
        seed = golden_seed("golden2")
        B = seed["block"]
        # 1-3 block B; 4 the head (B+3); 5 its info; 6 the info of B+1; 7 the storage of B+1: refused
        h = Harness(self, fake_node.chain_from_seed(seed, 4),
                    fail=lambda n, post: (429, b"too many requests") if n >= 7 else None).start()
        h.at(0)
        for _ in range(3):
            self.assertIsNone(h.at(3))
        self.assertEqual(len(h.node.posts), 7)
        meta = h.latest()["meta"]
        self.assertEqual((meta["stale"], meta["stale_since"], meta["block"]), (True, B + 1, B))
        self.assertEqual(h.block_files(), [f"dtaostats-{B}.json"])
        self.assertEqual(health.check(h.out)[0], 1)
        self.assertEqual(len(h.capture.lines("ERROR", "HTTP 429")), 1)

    def test_a_refusal_before_any_file_writes_nothing_and_the_health_check_fails(self):
        h = Harness(self, [fake_node.block_from_seed(golden_seed("golden2"))],
                    fail=lambda n, post: (403, b"forbidden")).start()
        for _ in range(3):
            self.assertIsNone(h.at(0))
        self.assertEqual(len(h.node.posts), 1)
        self.assertFalse(os.path.exists(os.path.join(h.out, "dtaostats.json")))
        self.assertEqual(health.check(h.out)[0], 1)
        self.assertEqual((len(h.capture.lines("ERROR", "HTTP 403")), len(h.capture.lines("WARN", "no readable"))),
                         (1, 1))

    def test_a_failed_stale_mark_after_a_refusal_gives_one_warning_and_no_crash(self):
        seed = golden_seed("golden2")
        # posts 1-3 read block B; post 4, the next head, is refused
        h = Harness(self, fake_node.chain_from_seed(seed, 2),
                    fail=lambda n, post: (429, b"too many requests") if n >= 4 else None).start()
        h.at(0)
        with mock.patch.object(document, "replace_file", side_effect=OSError(28, "No space left on device")):
            self.assertIsNone(h.at(1))
        self.assertEqual(len(h.capture.lines("ERROR", "HTTP 429")), 1)
        self.assertEqual(len(h.capture.lines("WARN", "could not be marked stale")), 1)
        self.assertIsNotNone(h.loop.refused)
        self.assertFalse(h.latest()["meta"]["stale"])  # the file is as it was
        self.assertIsNone(h.at(1))
        self.assertEqual(len(h.node.posts), 4)

    def test_another_error_is_tried_again_at_the_same_hash(self):
        h = Harness(self, [fake_node.block_from_seed(golden_seed("golden2"))],
                    fail=lambda n, post: (500, b"busy") if n == 3 else None).start()
        self.assertIsNotNone(h.at(0))
        self.assertEqual(len(h.node.posts), 4)
        self.assertEqual(h.node.posts[2], h.node.posts[3])
        self.assertEqual(h.waits, [1.0])
        self.assertEqual(len(h.capture.lines("WARN", "try 2 of 3")), 1)
        self.assertEqual(h.latest()["meta"]["calls"], 4)

    def test_a_block_is_skipped_after_three_failed_tries(self):
        h = Harness(self, [fake_node.block_from_seed(golden_seed("golden2"))],
                    fail=lambda n, post: (500, b"busy") if n >= 3 else None).start()
        self.assertIsNone(h.at(0))
        self.assertEqual((len(h.node.posts), h.waits), (5, [1.0, 2.0]))
        self.assertEqual(len(h.capture.lines("WARN", "failed 3 times")), 1)
        self.assertFalse(os.path.exists(os.path.join(h.out, "dtaostats.json")))
        self.assertIsNone(h.at(0))  # the same head: not read again
        self.assertEqual(len(h.node.posts), 6)

    def test_an_unreachable_node_gives_one_line_naming_the_setting_and_a_capped_backoff(self):
        class Unreachable:
            def post(self, body):
                raise seeder.NodeUnreachable("connection refused")

        out = tempfile.mkdtemp(prefix="loop-test-")
        self.addCleanup(shutil.rmtree, out, True)
        cfg = config.load({"OUT_DIR": out, "BIN": WRAPPER, "SIM_CMD": "off", "NODE_URL": local_url(9)})
        waits = []

        def sleep(s):
            waits.append(s)
            if len(waits) == 9:
                lp.request_stop()

        lp = loop.Loop(cfg, transport=Unreachable(), sleep=sleep)
        capture = capture_log()
        self.assertEqual(lp.run(), loop.EXIT_STOPPED)
        self.assertEqual(waits, [1.0, 2.0, 4.0, 8.0, 16.0, 32.0, 60.0, 60.0, 60.0])
        warns = capture.lines("WARN")
        self.assertEqual(len(warns), 1)
        self.assertIn("NODE_URL=" + config.redact(cfg.node_url), warns[0])
        self.assertEqual(len(capture.lines("INFO", "stopped by a signal")), 1)


@needs_bin
class Caps(unittest.TestCase):
    def run_loop(self, env):
        h = Harness(self, fake_node.chain_from_seed(golden_seed("golden2"), 4), env=env)

        def sleep(s):  # each wait lets the head step on
            h.waits.append(s)
            h.node.head += 1

        h.loop.sleep = sleep
        return h, h.loop.run()

    def test_max_blocks_exits_cleanly_after_that_many_files(self):
        h, code = self.run_loop({"MAX_BLOCKS": "2"})
        self.assertEqual(code, loop.EXIT_STOPPED)
        self.assertEqual(len(h.block_files()), 2)
        self.assertEqual(len(h.capture.lines("INFO", "stopped after 2 block files")), 1)

    def test_max_calls_never_sends_a_post_past_the_cap(self):
        # a block takes 3 posts (head, info, storage); a poll on the same head takes 1
        for cap, posts, files in ((7, 7, 2), (6, 5, 1), (3, 3, 1), (2, 1, 0)):
            with self.subTest(cap=cap):
                h, code = self.run_loop({"MAX_CALLS": str(cap)})
                self.assertEqual(code, loop.EXIT_RUN_CAP)
                self.assertEqual((len(h.node.posts), h.loop.rpc.run_calls, len(h.block_files())),
                                 (posts, posts, files))
                errors = h.capture.lines("ERROR", "STOP RUN_CALL_CAP")
                self.assertEqual(len(errors), 1)
                self.assertIn(f"the run cap of {cap} posts: {posts} sent", errors[0])

    def test_the_run_cap_inside_a_catch_up_counts_the_info_and_storage_posts_only(self):
        set_env(self, FAKE_SIM_SLEEP="0.05")
        B = GOLDEN["golden2"]
        h = Harness(self, fake_node.chain_from_seed(golden_seed("golden2"), 4),
                    env={"SIM_CMD": SIM_CMD, "MAX_CALLS": "8"}).start()
        h.at(0)  # the head, the info, the storage and the simulation's add-on read
        self.assertEqual(len(h.node.posts), 4)
        self.assertTrue(wait_for(lambda: h.loop.sims.poll() == "finished"))  # a start is possible again
        h.node.head = 3
        with self.assertRaises(seeder.RunCap):
            h.loop.iterate()
        # the head and its info (6 posts), then B+1 caught up with its info and storage (8): its add-on
        # read would pass the cap, so B+1 is written with no simulation, and B+2 stops the run
        self.assertEqual((len(h.node.posts), h.loop.rpc.run_calls), (8, 8))
        self.assertEqual(h.block_files(), [f"dtaostats-{B}.json", f"dtaostats-{B + 1}.json"])
        self.assertIsNone(h.loop.sims.proc)

    def test_the_call_cap_per_block_allows_exactly_that_many_posts(self):
        transport = AnsweringTransport()
        rpc = seeder.Rpc(transport, 0, 2, 32)
        seeder.read_head(rpc)
        seeder.read_head(rpc)
        with self.assertRaises(seeder.CallCap):
            seeder.read_head(rpc)
        self.assertEqual(len(transport.bodies), 2)
        rpc.new_block()  # the next block has its own cap
        seeder.read_head(rpc)
        self.assertEqual(len(transport.bodies), 3)
        # a block takes 3 posts (head, info, storage): a cap of 3 writes it, a cap of 2 skips it
        for cap, files, posts in ((3, 1, 3), (2, 0, 2)):
            with self.subTest(cap=cap):
                h = Harness(self, [fake_node.block_from_seed(golden_seed("golden2"))],
                            env={"MAX_CALLS_PER_BLOCK": str(cap)}).start()
                h.at(0)
                self.assertEqual((len(h.block_files()), len(h.node.posts)), (files, posts))
                self.assertEqual(len(h.capture.lines("WARN", f"call cap {cap} reached; the block is skipped")),
                                 1 - files)

    def test_the_command_line_options_override_the_settings(self):
        cfg = loop.settings(["--max-blocks", "3", "--max-calls", "90", "--no-sim"],
                            {"SIM_CMD": SIM_CMD, "MAX_BLOCKS": "1", "MAX_CALLS": "5"})
        self.assertEqual((cfg.max_blocks, cfg.max_calls, cfg.sim_cmd), (3, 90, ()))
        cfg = loop.settings([], {"SIM_CMD": SIM_CMD})
        self.assertEqual((cfg.max_blocks, cfg.max_calls), (0, 0))
        self.assertTrue(cfg.sim_cmd)


class BinVersion(unittest.TestCase):
    """A binary that does not answer `version` never ends the process (a restart policy would turn that
    into a loop of restarts): one ERROR line naming the fix, the latest file marked stale once, no node
    call, and the binary asked again every poll."""

    def setUp(self):
        self.dir = tempfile.mkdtemp(prefix="loop-test-")
        self.addCleanup(shutil.rmtree, self.dir, True)
        self.out = os.path.join(self.dir, "out")
        for name in ("LOOP_TEST_SPEC", "LOOP_TEST_CALLS"):
            old = os.environ.get(name)
            self.addCleanup(lambda n=name, o=old: os.environ.pop(n, None) if o is None
                            else os.environ.__setitem__(n, o))
        self.calls = os.path.join(self.dir, "bin-calls.txt")
        os.environ["LOOP_TEST_CALLS"] = self.calls

    def run_loop(self, binary, polls, on_poll=None):
        """The loop on a fake node until `polls` waits; (loop, node, log capture, exit code, waits)."""
        node = fake_node.FakeNode(fake_node.chain_from_seed(golden_seed("golden2"), 2))
        cfg = config.load({"OUT_DIR": self.out, "BIN": binary, "SIM_CMD": "off"})
        waits = []

        def sleep(s):
            waits.append(s)
            if on_poll:
                on_poll(len(waits))
            if len(waits) >= polls:
                lp.request_stop()

        lp = loop.Loop(cfg, transport=fake_node.InProcessTransport(node), sleep=sleep)
        capture = capture_log()
        return lp, node, capture, lp.run(), waits

    def version_calls(self):
        try:
            with open(self.calls) as f:
                return sum(ln.split()[:1] == ["version"] for ln in f)
        except FileNotFoundError:
            return 0

    def test_a_failed_version_keeps_the_process_up_with_one_error_line_and_no_node_call(self):
        for name, binary, spec in (("exits 1", "/bin/false", None), ("missing", os.path.join(self.dir, "none"), None),
                                   ("not a number", WRAPPER, '"x"')):
            with self.subTest(name):
                shutil.rmtree(self.out, True)
                if spec is None:
                    os.environ.pop("LOOP_TEST_SPEC", None)
                else:
                    os.environ["LOOP_TEST_SPEC"] = spec
                lp, node, capture, code, waits = self.run_loop(binary, polls=5)
                self.assertEqual(code, loop.EXIT_STOPPED)  # it ran on until the stop signal
                self.assertEqual(waits, [3.0] * 5)
                self.assertEqual(node.posts, [])
                errors = capture.lines("ERROR")
                self.assertEqual(len(errors), 1)
                self.assertTrue(errors[0].startswith(loop.BIN_STALE + " ("), errors[0])
                self.assertTrue(errors[0].endswith("; fix: " + loop.BIN_FIX), errors[0])
                self.assertEqual(len(capture.lines("WARN", "no readable")), 1)
                self.assertEqual(len(capture.lines("INFO", "stopped by a signal")), 1)
                self.assertEqual(health.check(self.out)[0], 1)
                self.assertEqual(h_files(self.out), [])
                if binary == WRAPPER:
                    self.assertEqual(self.version_calls(), 1 + 5)  # at start, then once a poll

    def test_a_failed_version_marks_the_previous_latest_file_stale_once(self):
        os.environ["LOOP_TEST_SPEC"] = '"x"'
        os.makedirs(self.out)
        latest = os.path.join(self.out, "dtaostats.json")
        not_stale = {"stale_fix": "not stale", "stale_reason": "not stale", "stale_since": "not stale"}
        with open(latest, "w") as f:
            json.dump({"time": 1.0, "block": 7, "meta": {
                "block": 7, "stale": False, "stale_fix": None, "stale_reason": None, "stale_since": None,
                "native_null_reasons": {"meta": not_stale}}}, f)
        writes, real = [], document.replace_file

        def replace_file(path, data):
            writes.append(path)
            real(path, data)

        document.replace_file = replace_file
        self.addCleanup(setattr, document, "replace_file", real)
        lp, node, capture, code, waits = self.run_loop(WRAPPER, polls=4)
        self.assertEqual((code, node.posts, writes), (loop.EXIT_STOPPED, [], [latest]))
        doc = read_json(latest)
        self.assertEqual((doc["meta"]["stale"], doc["meta"]["stale_reason"], doc["meta"]["stale_fix"],
                          doc["meta"]["stale_since"]), (True, loop.BIN_STALE, loop.BIN_FIX, 8))
        self.assertEqual((doc["block"], doc["meta"]["native_null_reasons"]["meta"]), (7, {}))
        code, line = health.check(self.out)
        self.assertEqual(code, 1)
        self.assertIn(loop.BIN_STALE, line)
        self.assertEqual(len(capture.lines("ERROR")), 1)
        self.assertEqual(capture.lines("WARN"), [])

    @needs_bin
    def test_reading_starts_once_the_binary_answers(self):
        os.environ["LOOP_TEST_SPEC"] = '"x"'

        def on_poll(n):
            if n == 2:  # the binary is fixed after two polls
                os.environ["LOOP_TEST_SPEC"] = "497"

        lp, node, capture, code, waits = self.run_loop(WRAPPER, polls=4, on_poll=on_poll)
        B = GOLDEN["golden2"]
        self.assertEqual(code, loop.EXIT_STOPPED)
        self.assertEqual(h_files(self.out), [f"dtaostats-{B}.json"])
        # the block (head, info, storage), then the same head twice; nothing before the binary answered
        self.assertEqual(len(node.posts), 5)
        self.assertEqual(self.version_calls(), 4)
        starts = capture.lines("INFO", "the binary answers `version` again")
        self.assertEqual(len(starts), 1)
        self.assertIn("runtime spec 497", starts[0])
        self.assertEqual(len(capture.lines("ERROR")), 1)
        meta = read_json(os.path.join(self.out, "dtaostats.json"))["meta"]
        self.assertEqual((meta["stale"], meta["spec_version"]), (False, 497))
        self.assertEqual(health.check(self.out)[0], 0)


def h_files(out):
    """The block files under an output folder; [] when it has none."""
    try:
        return sorted(os.listdir(os.path.join(out, "blocks")))
    except FileNotFoundError:
        return []


def set_env(test, **values):
    """Environment values for the fake simulation (a child process reads them), undone after the test."""
    for name, value in values.items():
        old = os.environ.get(name)
        os.environ[name] = str(value)
        test.addCleanup(lambda n=name, o=old: os.environ.pop(n, None) if o is None else os.environ.__setitem__(n, o))


def wait_for(cond, seconds=20.0):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        if cond():
            return True
        time.sleep(0.05)
    return False


def pid_alive(pid):
    """True while the process exists and is not a zombie."""
    try:
        with open(f"/proc/{pid}/stat") as f:
            return f.read().rsplit(")", 1)[1].split()[0] != "Z"
    except OSError:
        return False


def child_pid(test, path):
    """The pid the fake simulation's child wrote to path; a child still up after the test is killed."""
    test.assertTrue(wait_for(lambda: os.path.exists(path)))
    with open(path) as f:
        pid = int(f.read())

    def cleanup():
        try:
            with open(f"/proc/{pid}/cmdline", "rb") as f:
                if pid_alive(pid) and f.read().startswith(b"sleep"):
                    os.kill(pid, signal.SIGKILL)
        except OSError:
            pass
    test.addCleanup(cleanup)
    return pid


def sim_intervals(path):
    """[(start, end)] of the fake simulation processes, from its log."""
    starts, out = {}, []
    with open(path) as f:
        for ln in f:
            what, pid, t = ln.split()
            if what == "start":
                starts[pid] = float(t)
            else:
                out.append((starts.pop(pid), float(t)))
    return out


def files_under(top):
    return sorted(os.path.relpath(os.path.join(d, n), top) for d, _, names in os.walk(top) for n in names)


@needs_bin
class Simulation(unittest.TestCase):
    def harness(self, blocks=None, **env):
        blocks = blocks or fake_node.chain_from_seed(golden_seed("golden2"), 8)
        return Harness(self, blocks, env={"SIM_CMD": SIM_CMD, **env}).start()

    def test_one_simulation_at_a_time_and_the_finished_one_is_carried(self):
        log_path = os.path.join(tempfile.mkdtemp(prefix="sim-log-"), "sim.log")
        self.addCleanup(shutil.rmtree, os.path.dirname(log_path), True)
        set_env(self, FAKE_SIM_LOG=log_path, FAKE_SIM_SLEEP="0.6")
        h = self.harness()
        B = GOLDEN["golden2"]
        h.at(0)
        meta = h.latest()["meta"]
        self.assertEqual(meta["calls"], 4)  # head, info, storage, and the gamma add-on read for the simulation
        self.assertIn("sim", meta["model_pending"])
        self.assertEqual(len(h.capture.lines("INFO", "flags=sim_started")), 1)
        run_dir = os.path.join(h.out, "sim", f"run-{B}")
        self.assertTrue(os.path.isfile(os.path.join(run_dir, "seed.json")))
        h.at(1)  # still running: no second process, no add-on read
        self.assertEqual(h.latest()["meta"]["calls"], 3)
        self.assertTrue(wait_for(lambda: h.loop.sims.poll() == "finished"))
        h.at(2)
        doc = h.latest()
        self.assertEqual((doc["meta"]["sim_block"], doc["meta"]["sim_age_blocks"]), (B, 2))
        self.assertEqual(doc["meta"]["native_horizons_reached"], [7200, 50400, 201600])
        self.assertEqual(doc["meta"]["oracle"], "maintained")
        row = doc["sn1"]
        self.assertEqual(row["sim"]["none"]["7200"], {"alpha_yield_pct": 1.5, "price_drop_pct": 0.25})
        self.assertEqual(list(row)[-4:], ["observed", "drain_note", "next", "sim"])
        self.assertFalse(os.path.exists(run_dir))  # the seed copy is gone when its simulation ends
        self.assertTrue(os.path.isfile(os.path.join(h.out, "sim", "latest.json")))
        self.assertEqual(len(h.capture.lines("INFO", "sim_age=2")), 1)
        # the next one started at block 2; let it end, and check no two ran at once
        self.assertTrue(wait_for(lambda: h.loop.sims.poll() == "finished"))
        spans = sim_intervals(log_path)
        self.assertEqual(len(spans), 2)
        self.assertLessEqual(spans[0][1], spans[1][0])
        for name in files_under(h.out):  # every file the loop and the simulation wrote is under OUT_DIR
            self.assertFalse(name.startswith(".."), name)

    def test_a_failed_simulation_gives_one_warning_blocks_nothing_and_waits_before_the_next_start(self):
        set_env(self, FAKE_SIM_EXIT="3", FAKE_SIM_SLEEP="0.05")
        h = self.harness(blocks=fake_node.chain_from_seed(golden_seed("golden2"), 10))
        now = [1000.0]
        h.loop.sims.clock = lambda: now[0]

        def calls_and_starts(i):
            self.assertIsNotNone(h.at(i))
            return h.latest()["meta"]["calls"], len(h.capture.lines("INFO", "flags=sim_started"))

        self.assertEqual(calls_and_starts(0), (4, 1))  # with the gamma add-on read
        self.assertTrue(wait_for(lambda: h.loop.sims.poll() == "failed"))
        warns = h.capture.lines("WARN", "the simulation from block")
        self.assertEqual(len(warns), 1)
        self.assertIn("exit 3", warns[0])
        self.assertIn("giving up", warns[0])
        self.assertTrue(warns[0].endswith("; the next start in 60 s"), warns[0])
        for i in (1, 2, 3):  # inside the wait: the block files go on, with no start and no add-on read
            now[0] += 19.0
            self.assertEqual(calls_and_starts(i), (3, 1))
            self.assertIn("sim", h.latest()["meta"]["model_pending"])
        now[0] += 3.0  # 60 s after the failure
        self.assertEqual(calls_and_starts(4), (4, 2))
        self.assertTrue(wait_for(lambda: h.loop.sims.poll() == "failed"))
        self.assertTrue(h.capture.lines("WARN", "the simulation from block")[-1].endswith("the next start in 120 s"))
        now[0] += 119.0  # the wait doubles after each failure
        self.assertEqual(calls_and_starts(5), (3, 2))
        now[0] += 1.0
        self.assertEqual(calls_and_starts(6), (4, 3))
        self.assertTrue(wait_for(lambda: h.loop.sims.poll() == "failed"))
        self.assertTrue(h.capture.lines("WARN", "the simulation from block")[-1].endswith("the next start in 240 s"))
        os.environ["FAKE_SIM_EXIT"] = "0"
        now[0] += 240.0
        self.assertEqual(calls_and_starts(7), (4, 4))
        self.assertTrue(wait_for(lambda: h.loop.sims.poll() == "finished"))
        os.environ["FAKE_SIM_EXIT"] = "3"
        self.assertEqual(calls_and_starts(8), (4, 5))  # a finished run ends the wait at once
        self.assertTrue(wait_for(lambda: h.loop.sims.poll() == "failed"))
        self.assertTrue(h.capture.lines("WARN", "the simulation from block")[-1].endswith("the next start in 60 s"))

    def test_a_simulation_past_its_time_limit_is_stopped_and_counts_as_failed(self):
        log_path = os.path.join(tempfile.mkdtemp(prefix="sim-log-"), "sim.log")
        self.addCleanup(shutil.rmtree, os.path.dirname(log_path), True)
        child_path = os.path.join(os.path.dirname(log_path), "child.pid")
        set_env(self, FAKE_SIM_LOG=log_path, FAKE_SIM_SLEEP="60", FAKE_SIM_CHILD=child_path)
        h = self.harness(SIM_MAX_SECONDS="100")
        now = [1000.0]
        h.loop.sims.clock = lambda: now[0]
        B = GOLDEN["golden2"]
        h.at(0)
        proc = h.loop.sims.proc
        self.assertIsNotNone(proc)
        self.assertTrue(wait_for(lambda: os.path.exists(log_path)))  # the simulation process is up
        child = child_pid(self, child_path)  # and so is the child it started, in its process group
        now[0] += 100.0
        self.assertIsNone(h.loop.sims.poll())  # at the limit: still running
        self.assertIsNone(proc.poll())
        self.assertTrue(pid_alive(child))
        now[0] += 1.0
        t = time.monotonic()
        self.assertEqual(h.loop.sims.poll(), "failed")
        self.assertLess(time.monotonic() - t, 10)
        self.assertIsNotNone(proc.poll())  # ended by the stop signal
        self.assertLess(proc.returncode, 0)
        self.assertTrue(wait_for(lambda: not pid_alive(child), 5))  # the whole group was stopped
        warns = h.capture.lines("WARN", "was stopped after")
        self.assertEqual(len(warns), 1)
        self.assertIn(f"the simulation from block {B} was stopped after 101 s (SIM_MAX_SECONDS=100)", warns[0])
        self.assertTrue(warns[0].endswith("the next start in 60 s"), warns[0])
        self.assertFalse(os.path.exists(os.path.join(h.out, "sim", f"run-{B}")))
        self.assertIsNone(h.loop.sims.proc)
        with open(log_path) as f:
            self.assertEqual([ln.split()[0] for ln in f], ["start"])
        self.assertIsNotNone(h.at(1))
        self.assertEqual(h.latest()["meta"]["calls"], 3)  # inside the wait: no new start

    def test_a_child_that_ignores_sigterm_gets_sigkill_after_the_grace_period(self):
        child_path = os.path.join(tempfile.mkdtemp(prefix="sim-child-"), "child.pid")
        self.addCleanup(shutil.rmtree, os.path.dirname(child_path), True)
        set_env(self, FAKE_SIM_SLEEP="60", FAKE_SIM_CHILD=child_path, FAKE_SIM_CHILD_IGNORE_TERM="1")
        h = self.harness()
        h.at(0)
        proc = h.loop.sims.proc
        child = child_pid(self, child_path)
        with mock.patch.object(simrunner, "STOP_GRACE_SECONDS", 1.0):
            t = time.monotonic()
            h.loop.sims.stop()
            took = time.monotonic() - t
        self.assertEqual(proc.returncode, -signal.SIGTERM)  # the first process ends on SIGTERM at once
        self.assertTrue(wait_for(lambda: not pid_alive(child), 5))  # its child, deaf to SIGTERM, gets SIGKILL
        self.assertGreaterEqual(took, 0.9)  # after the grace period, though the first process was gone
        self.assertLess(took, 5)
        self.assertIsNone(h.loop.sims.proc)

    def test_the_wait_after_failures_doubles_up_to_one_hour(self):
        out = tempfile.mkdtemp(prefix="sim-test-")
        self.addCleanup(shutil.rmtree, out, True)
        now = [0.0]
        runner = simrunner.SimRunner(config.load({"OUT_DIR": out, "SIM_CMD": "simulate"}), [], seeder.DECLS,
                                     loop.log, clock=lambda: now[0])
        self.assertEqual([runner._failed() for _ in range(9)], [60, 120, 240, 480, 960, 1920, 3600, 3600, 3600])
        self.assertEqual(runner.retry_at, 3600)

    def test_a_result_rewritten_as_horizons_are_reached_is_carried_each_time(self):
        set_env(self, FAKE_SIM_PARTIAL="1", FAKE_SIM_SLEEP="1.0")
        h = self.harness()
        B = GOLDEN["golden2"]
        h.at(0)
        result = os.path.join(h.out, "sim", f"run-{B}", "out", f"sim-b{B}.json")
        self.assertTrue(wait_for(lambda: os.path.exists(result)))
        h.at(1)
        doc = h.latest()
        self.assertEqual(doc["meta"]["native_horizons_reached"], [7200])
        self.assertEqual(len(h.capture.lines("INFO", "flags=sim_updated")), 1)
        sim = doc["sn1"]["sim"]["none"]
        self.assertEqual(sim["7200"]["alpha_yield_pct"], 1.5)
        self.assertEqual(sim["50400"], {"alpha_yield_pct": None, "price_drop_pct": None, "reason": "not reached yet"})
        self.assertTrue(wait_for(lambda: h.loop.sims.poll() == "finished"))
        h.at(2)
        self.assertEqual(h.latest()["meta"]["native_horizons_reached"], [7200, 50400, 201600])

    def test_each_checkpoint_is_published_in_the_next_block_file_before_the_run_ends(self):
        gates = tempfile.mkdtemp(prefix="sim-gate-")
        self.addCleanup(shutil.rmtree, gates, True)
        set_env(self, FAKE_SIM_UPTO="1", FAKE_SIM_GATE=gates)
        h = self.harness()
        B, hs = GOLDEN["golden2"], [7200, 50400, 201600]
        h.at(0)
        proc = h.loop.sims.proc
        out = os.path.join(h.out, "sim", f"run-{B}", "out")
        h.at(1)  # no checkpoint yet: no forecast
        self.assertIsNone(h.latest()["meta"]["sim_block"])
        for i, x in enumerate(hs):
            open(os.path.join(gates, f"go-{x}"), "w").close()  # the run passes horizon x
            self.assertTrue(wait_for(lambda: os.path.exists(os.path.join(out, f"sim-b{B}.upto-{x}.json"))))
            h.at(2 + i)
            self.assertIsNone(proc.poll())  # the run is still going
            doc = h.latest()
            self.assertEqual((doc["meta"]["sim_block"], doc["meta"]["native_horizons_reached"]), (B, hs[:i + 1]))
            self.assertEqual(doc["meta"]["native_run_checks_pending"], ["drains_vs_epochs", "bucket_conservation"])
            for y in hs:
                cell = doc["sn1"]["sim"]["none"][str(y)]
                if y in hs[:i + 1]:
                    self.assertEqual(cell, {"alpha_yield_pct": 1.5 + y / 1e6, "price_drop_pct": 0.25})
                else:
                    self.assertEqual(cell, {"alpha_yield_pct": None, "price_drop_pct": None, "reason": "not reached yet"})
            self.assertFalse(os.path.exists(os.path.join(h.out, "sim", "latest.json")))  # a checkpoint is never saved
        self.assertEqual(len(h.capture.lines("INFO", "flags=sim_updated")), 3)
        open(os.path.join(gates, "go-final"), "w").close()
        self.assertTrue(wait_for(lambda: h.loop.sims.poll() == "finished"))
        for name in os.listdir(gates):  # the next run waits at each horizon again
            os.unlink(os.path.join(gates, name))
        h.at(5)
        meta = h.latest()["meta"]
        self.assertEqual(meta["native_horizons_reached"], hs)
        self.assertNotIn("native_run_checks_pending", meta)
        self.assertEqual(read_json(os.path.join(h.out, "sim", "latest.json"))["horizons_reached"], hs)
        self.assertEqual(proc.returncode, 0)
        # the next run (started at block 5) writes its first checkpoint: the complete result stays
        self.assertEqual(len(h.capture.lines("INFO", "flags=sim_started")), 2)
        out2 = os.path.join(h.out, "sim", f"run-{B + 5}", "out")
        open(os.path.join(gates, "go-7200"), "w").close()
        self.assertTrue(wait_for(lambda: os.path.exists(os.path.join(out2, f"sim-b{B + 5}.upto-7200.json"))))
        h.at(6)
        doc = h.latest()
        self.assertEqual((doc["meta"]["sim_block"], doc["meta"]["native_horizons_reached"]), (B, hs))
        self.assertEqual(doc["sn1"]["sim"]["none"]["201600"]["alpha_yield_pct"], 1.5 + 201600 / 1e6)
        self.assertEqual(len(h.capture.lines("INFO", "flags=sim_updated")), 3)

    def test_an_unusable_final_file_withdraws_the_carried_checkpoint(self):
        gates = tempfile.mkdtemp(prefix="sim-gate-")
        self.addCleanup(shutil.rmtree, gates, True)
        B = GOLDEN["golden2"]
        set_env(self, FAKE_SIM_UPTO="1", FAKE_SIM_GATE=gates, FAKE_SIM_FINAL_BLOCK=str(B + 1))
        h = self.harness()
        h.at(0)
        out = os.path.join(h.out, "sim", f"run-{B}", "out")
        open(os.path.join(gates, "go-7200"), "w").close()
        self.assertTrue(wait_for(lambda: os.path.exists(os.path.join(out, f"sim-b{B}.upto-7200.json"))))
        h.at(1)
        self.assertEqual(h.latest()["meta"]["native_horizons_reached"], [7200])
        for name in ("go-50400", "go-201600", "go-final"):
            open(os.path.join(gates, name), "w").close()
        self.assertTrue(wait_for(lambda: h.loop.sims.poll() == "failed"))  # exit 0, the final names block B + 1
        warns = h.capture.lines("WARN", "exited 0 but its result is not used")
        self.assertEqual(len(warns), 1)
        self.assertIn(f"meta.sim_block is {B + 1}, not the run's block {B}", warns[0])
        self.assertIn("its carried result is withdrawn", warns[0])
        h.at(2)
        cell = h.latest()["sn1"]["sim"]["none"]["7200"]
        self.assertEqual(cell["reason"], simrunner.NOT_CHECKED.format(block=B, why="exit 0 with no usable final file"))
        self.assertFalse(os.path.exists(os.path.join(h.out, "sim", "latest.json")))

    def test_a_final_file_that_is_not_complete_withdraws_the_carried_checkpoint(self):
        B, hs = GOLDEN["golden2"], [7200, 50400, 201600]
        for how in ("absent", "false"):  # exit 0, and a final file without meta.complete true
            with self.subTest(final_complete=how):
                gates = tempfile.mkdtemp(prefix="sim-gate-")
                self.addCleanup(shutil.rmtree, gates, True)
                set_env(self, FAKE_SIM_UPTO="1", FAKE_SIM_GATE=gates, FAKE_SIM_FINAL_COMPLETE=how)
                h = self.harness()  # a cold start: nothing carried before the run
                h.at(0)
                proc = h.loop.sims.proc
                out = os.path.join(h.out, "sim", f"run-{B}", "out")
                open(os.path.join(gates, "go-7200"), "w").close()
                self.assertTrue(wait_for(lambda: os.path.exists(os.path.join(out, f"sim-b{B}.upto-7200.json"))))
                h.at(1)
                self.assertEqual(h.latest()["meta"]["native_horizons_reached"], [7200])
                for name in ("go-50400", "go-201600", "go-final"):
                    open(os.path.join(gates, name), "w").close()
                self.assertTrue(wait_for(lambda: h.loop.sims.poll() == "failed"))
                self.assertEqual(proc.returncode, 0)
                warns = h.capture.lines("WARN", "exited 0 but its result is not used")
                self.assertEqual(len(warns), 1)
                self.assertIn("not complete: its meta.complete is not true", warns[0])
                self.assertIn("its carried result is withdrawn: every horizon is null", warns[0])
                self.assertTrue(warns[0].endswith("the next start in 60 s"), warns[0])
                h.at(2)
                doc = h.latest()
                self.assertEqual((doc["meta"]["sim_block"], doc["meta"]["native_horizons_reached"]), (B, []))
                reason = simrunner.NOT_CHECKED.format(block=B, why="exit 0 with no usable final file")
                for y in hs:
                    self.assertEqual(doc["sn1"]["sim"]["none"][str(y)],
                                     {"alpha_yield_pct": None, "price_drop_pct": None, "reason": reason})
                self.assertFalse(os.path.exists(os.path.join(h.out, "sim", "latest.json")))

    def test_a_final_file_that_is_not_complete_keeps_the_held_result_and_saves_nothing(self):
        set_env(self, FAKE_SIM_UPTO="1", FAKE_SIM_FINAL_COMPLETE="false")
        h, saved = self.saved_harness(10)
        B = GOLDEN["golden2"]
        sims = h.loop.sims
        h.at(0)
        held = sims.current
        self.assertTrue(held["complete"])
        self.assertTrue(wait_for(lambda: sims.poll() == "failed"))
        self.assertIs(sims.current, held)
        warns = h.capture.lines("WARN", "exited 0 but its result is not used")
        self.assertEqual(len(warns), 1)
        self.assertIn("not complete", warns[0])
        self.assertNotIn("withdrawn", warns[0])  # nothing of the run was carried
        h.at(1)
        self.assertEqual(h.latest()["meta"]["sim_block"], B - 10)
        with open(os.path.join(h.out, "sim", "latest.json"), "rb") as f:
            self.assertEqual(f.read(), saved)

    def test_a_run_stopped_at_its_time_limit_withdraws_its_carried_checkpoint(self):
        gates = tempfile.mkdtemp(prefix="sim-gate-")
        self.addCleanup(shutil.rmtree, gates, True)
        set_env(self, FAKE_SIM_UPTO="1", FAKE_SIM_GATE=gates)
        h = self.harness(SIM_MAX_SECONDS="100")
        now = [1000.0]
        h.loop.sims.clock = lambda: now[0]
        B = GOLDEN["golden2"]
        h.at(0)
        out = os.path.join(h.out, "sim", f"run-{B}", "out")
        open(os.path.join(gates, "go-7200"), "w").close()
        self.assertTrue(wait_for(lambda: os.path.exists(os.path.join(out, f"sim-b{B}.upto-7200.json"))))
        h.at(1)
        self.assertEqual(h.latest()["meta"]["native_horizons_reached"], [7200])
        now[0] += 101.0
        self.assertEqual(h.loop.sims.poll(), "failed")
        warns = h.capture.lines("WARN", "was stopped after 101 s")
        self.assertEqual(len(warns), 1)
        self.assertIn("its carried result is withdrawn", warns[0])
        h.at(2)
        cell = h.latest()["sn1"]["sim"]["none"]["7200"]
        self.assertEqual(cell["reason"], simrunner.NOT_CHECKED.format(block=B, why="stopped after 101 s"))

    def test_an_older_simulate_without_pending_checks_adds_no_key(self):
        gates = tempfile.mkdtemp(prefix="sim-gate-")
        self.addCleanup(shutil.rmtree, gates, True)
        set_env(self, FAKE_SIM_UPTO="1", FAKE_SIM_GATE=gates, FAKE_SIM_CHECKS="")
        h = self.harness()
        B = GOLDEN["golden2"]
        h.at(0)
        open(os.path.join(gates, "go-7200"), "w").close()
        self.assertTrue(wait_for(lambda: os.path.exists(
            os.path.join(h.out, "sim", f"run-{B}", "out", f"sim-b{B}.upto-7200.json"))))
        h.at(1)
        meta = h.latest()["meta"]
        self.assertEqual(meta["native_horizons_reached"], [7200])
        self.assertNotIn("native_run_checks_pending", meta)

    def saved_harness(self, age, **env):
        """A harness whose OUT_DIR holds a complete saved result from `age` blocks before the first
        block (alpha_yield_pct 2.0 at every horizon on subnet 1); (harness, the saved bytes)."""
        B = GOLDEN["golden2"]
        out = os.path.join(tempfile.mkdtemp(prefix="loop-test-"), "out")
        self.addCleanup(shutil.rmtree, os.path.dirname(out), True)
        os.makedirs(os.path.join(out, "sim"))
        saved = {"complete": True, "sim_block": B - age, "sim_s": 12.5, "label": f"b{B - age}",
                 "horizons": [7200, 50400, 201600], "horizons_reached": [7200, 50400, 201600],
                 "subnets": {"1": {"none": {str(x): {"alpha_yield_pct": 2.0, "price_drop_pct": 0.5}
                                            for x in (7200, 50400, 201600)}}}}
        data = json.dumps(saved).encode()
        with open(os.path.join(out, "sim", "latest.json"), "wb") as f:
            f.write(data)
        blocks = fake_node.chain_from_seed(golden_seed("golden2"), 8)
        return Harness(self, blocks, env={"SIM_CMD": SIM_CMD, **env}, out=out).start(), data

    def test_a_complete_result_stays_published_while_the_next_run_writes_checkpoints(self):
        gates = tempfile.mkdtemp(prefix="sim-gate-")
        self.addCleanup(shutil.rmtree, gates, True)
        set_env(self, FAKE_SIM_UPTO="1", FAKE_SIM_GATE=gates)
        h, saved = self.saved_harness(10)
        B, hs = GOLDEN["golden2"], [7200, 50400, 201600]
        h.at(0)  # the saved result is carried and a run starts from B
        self.assertEqual(len(h.capture.lines("INFO", "flags=sim_started")), 1)
        out = os.path.join(h.out, "sim", f"run-{B}", "out")
        for i, x in enumerate(hs):
            open(os.path.join(gates, f"go-{x}"), "w").close()
            self.assertTrue(wait_for(lambda: os.path.exists(os.path.join(out, f"sim-b{B}.upto-{x}.json"))))
            h.at(1 + i)  # the next block after each checkpoint: every horizon of the complete result
            meta = h.latest()["meta"]
            self.assertEqual((meta["sim_block"], meta["native_horizons_reached"]), (B - 10, hs))
            self.assertNotIn("native_run_checks_pending", meta)
            self.assertEqual({k: v["alpha_yield_pct"] for k, v in h.latest()["sn1"]["sim"]["none"].items()},
                             {str(y): 2.0 for y in hs})
        self.assertEqual(h.capture.lines("INFO", "flags=sim_updated"), [])
        with open(os.path.join(h.out, "sim", "latest.json"), "rb") as f:
            self.assertEqual(f.read(), saved)
        open(os.path.join(gates, "go-final"), "w").close()
        self.assertTrue(wait_for(lambda: h.loop.sims.poll() == "finished"))  # the next complete result
        h.at(4)
        doc = h.latest()
        self.assertEqual((doc["meta"]["sim_block"], doc["meta"]["native_horizons_reached"]), (B, hs))
        self.assertEqual(doc["sn1"]["sim"]["none"]["201600"]["alpha_yield_pct"], 1.5 + 201600 / 1e6)
        self.assertEqual(read_json(os.path.join(h.out, "sim", "latest.json"))["sim_block"], B)

    def test_a_run_that_fails_its_end_checks_after_a_carried_checkpoint_is_withdrawn(self):
        gates = tempfile.mkdtemp(prefix="sim-gate-")
        self.addCleanup(shutil.rmtree, gates, True)
        set_env(self, FAKE_SIM_UPTO="1", FAKE_SIM_GATE=gates, FAKE_SIM_EXIT="3")
        h = self.harness()  # a cold start: nothing carried before the run
        B, hs = GOLDEN["golden2"], [7200, 50400, 201600]
        h.at(0)
        out = os.path.join(h.out, "sim", f"run-{B}", "out")
        open(os.path.join(gates, "go-7200"), "w").close()
        self.assertTrue(wait_for(lambda: os.path.exists(os.path.join(out, f"sim-b{B}.upto-7200.json"))))
        h.at(1)
        self.assertEqual(h.latest()["sn1"]["sim"]["none"]["7200"]["alpha_yield_pct"], 1.5 + 7200 / 1e6)
        for name in ("go-50400", "go-201600", "go-final"):
            open(os.path.join(gates, name), "w").close()
        self.assertTrue(wait_for(lambda: h.loop.sims.poll() == "failed"))  # exit 3 after its checkpoints
        warns = h.capture.lines("WARN", "the simulation from block")
        self.assertEqual(len(warns), 1)
        self.assertIn("exit 3", warns[0])
        self.assertIn("its carried result is withdrawn: every horizon is null until a run passes its end checks",
                      warns[0])
        h.at(2)
        doc = h.latest()
        self.assertEqual((doc["meta"]["sim_block"], doc["meta"]["native_horizons_reached"]), (B, []))
        self.assertNotIn("native_run_checks_pending", doc["meta"])
        reason = simrunner.NOT_CHECKED.format(block=B, why="exit 3")
        for y in hs:
            self.assertEqual(doc["sn1"]["sim"]["none"][str(y)],
                             {"alpha_yield_pct": None, "price_drop_pct": None, "reason": reason})
        self.assertFalse(os.path.exists(os.path.join(h.out, "sim", "latest.json")))  # nothing to load at a restart

    def test_a_failed_run_puts_back_the_result_carried_before_it(self):
        set_env(self, FAKE_SIM_UPTO="1", FAKE_SIM_EXIT="3")
        h, saved = self.saved_harness(10)
        B = GOLDEN["golden2"]
        sims = h.loop.sims
        h.at(0)
        held = sims.current
        self.assertTrue(held["complete"])
        self.assertTrue(wait_for(lambda: sims.poll() == "failed"))
        self.assertIs(sims.current, held)
        self.assertNotIn("withdrawn", h.capture.lines("WARN", "the simulation from block")[0])  # nothing was carried
        h.at(1)
        self.assertEqual(h.latest()["meta"]["sim_block"], B - 10)
        with open(os.path.join(h.out, "sim", "latest.json"), "rb") as f:
            self.assertEqual(f.read(), saved)
        # the same step when a checkpoint of the failed run had been carried over an earlier result
        run = {"block": B + 5, "label": f"b{B + 5}", "carried": True, "before": held}
        sims.current = {"sim_block": B + 5, "subnets": {}, "horizons_reached": [7200], "complete": False}
        text = sims._withdraw(run, "exit 3", 1.0)
        self.assertIs(sims.current, held)
        self.assertEqual(text, f"its carried result is withdrawn and the simulation from block {B - 10} is "
                               "carried again; ")

    def test_a_run_that_ends_by_itself_leaves_nothing_of_its_process_group(self):
        child_path = os.path.join(tempfile.mkdtemp(prefix="sim-child-"), "child.pid")
        self.addCleanup(shutil.rmtree, os.path.dirname(child_path), True)
        set_env(self, FAKE_SIM_SLEEP="0.3", FAKE_SIM_CHILD=child_path)
        h = self.harness()
        h.at(0)
        child = child_pid(self, child_path)
        self.assertTrue(pid_alive(child))
        self.assertTrue(wait_for(lambda: h.loop.sims.poll() == "finished"))
        self.assertTrue(wait_for(lambda: not pid_alive(child), 5))

    def test_a_saved_simulation_is_carried_after_a_restart_only_within_7200_blocks(self):
        B = GOLDEN["golden2"]
        for age, carried in ((7200, True), (7201, False)):
            with self.subTest(age=age):
                out = os.path.join(tempfile.mkdtemp(prefix="loop-test-"), "out")
                self.addCleanup(shutil.rmtree, os.path.dirname(out), True)
                os.makedirs(os.path.join(out, "sim"))
                saved = {"complete": True, "sim_block": B - age, "sim_s": 12.5, "label": f"b{B - age}",
                         "horizons": [7200, 50400, 201600], "horizons_reached": [7200, 50400, 201600],
                         "subnets": {"1": {"none": {str(x): {"alpha_yield_pct": 2.0, "price_drop_pct": 0.5}
                                                    for x in (7200, 50400, 201600)}}}}
                with open(os.path.join(out, "sim", "latest.json"), "w") as f:
                    json.dump(saved, f)
                h = Harness(self, fake_node.chain_from_seed(golden_seed("golden2"), 2), out=out).start()
                h.at(0)
                doc = h.latest()
                self.assertEqual("sim" in doc["sn1"], carried)
                if carried:
                    self.assertEqual(len(h.capture.lines("INFO", "carrying the saved simulation")), 1)
                    self.assertEqual(doc["meta"]["sim_age_blocks"], 7200)
                    self.assertEqual(doc["sn1"]["sim"]["none"]["7200"]["alpha_yield_pct"], 2.0)
                    self.assertIn("has no result for this subnet", doc["sn2"]["sim"]["none"]["7200"]["reason"])
                else:
                    self.assertEqual(len(h.capture.lines("INFO", "not carried")), 1)
                    self.assertIsNone(doc["meta"]["sim_block"])

    @needs_bin
    def test_a_saved_forecast_is_carried_only_at_the_same_step_and_a_verify_run_waits_for_its_own(self):
        B = GOLDEN["golden2"]
        for step, carried in (("360", True), ("720", False)):
            with self.subTest(step=step):
                out = os.path.join(tempfile.mkdtemp(prefix="loop-test-"), "out")
                self.addCleanup(shutil.rmtree, os.path.dirname(out), True)
                os.makedirs(os.path.join(out, "sim"))
                cells = {str(x): {"alpha_yield_pct": 2.0, "price_drop_pct": 0.5} for x in (360, 720)}
                saved = {"complete": True, "sim_block": B, "sim_s": 1.5, "label": f"b{B}",
                         "horizons": [360, 720], "horizons_reached": [360, 720],
                         "forecast": {"step_k": 360, "mode": "fast", "scenarios": ["miners_hold", "miners_sell"]},
                         "subnets": {"1": {"root": cells, "root-miner": cells}}}  # the simulator's names
                with open(os.path.join(out, "sim", "latest.json"), "w") as f:
                    json.dump(saved, f)
                h = Harness(self, fake_node.chain_from_seed(golden_seed("golden2"), 2), out=out,
                            env={"SIM_CMD": "", "HORIZONS": "360,720", "FORECAST_STEP": step}).start()
                h.at(0)
                doc = h.latest()
                self.assertEqual(h.capture.lines("WARN", "is not used"), [])  # the saved file itself loads
                waited = h.capture.lines("INFO", "computing the forecast before the file")
                self.assertEqual((doc["meta"]["forecast"]["step_k"], doc["meta"]["step"]), (int(step), int(step)))
                if carried:
                    self.assertEqual(len(h.capture.lines("INFO", "carrying the saved simulation")), 1)
                    self.assertEqual(len(waited), 0)
                    self.assertEqual(doc["sn1"]["sim"]["miners_hold"]["360"]["alpha_yield_pct"], 2.0)
                else:
                    self.assertEqual(len(h.capture.lines(
                        "INFO", "was made with FORECAST_STEP=360 and this run uses FORECAST_STEP=720: not carried")), 1)
                    self.assertEqual(len(waited), 1)
                    self.assertNotEqual(doc["sn1"]["sim"]["miners_hold"]["360"]["alpha_yield_pct"], 2.0)

    def test_the_gamma_add_on_is_merged_into_the_simulation_copy_only(self):
        seed = golden_seed("golden2")
        arch = read_json(os.path.join(FIX, "gamma", "golden2-gamma-9631888-arch.json"))
        served = dict(seed, kv={**seed["kv"], **arch["kv"]})
        set_env(self, FAKE_SIM_SLEEP="2.0")
        h = self.harness(blocks=[fake_node.block_from_seed(served)])
        h.at(0)
        self.assertEqual(h.latest()["meta"]["calls"], 4)
        addon = h.node.posts[3]
        self.assertEqual([m for m, _ in addon], ["state_queryStorageAt"])
        self.assertEqual(addon[0][1][1], seed["hash"])
        keys = gamma.derive_keys(seed)
        self.assertEqual(sorted(addon[0][1][0]), sorted(keys))
        copy = read_json(os.path.join(h.out, "sim", f"run-{seed['block']}", "seed.json"))
        stored = {k: v for k, v in arch["kv"].items() if v is not None}
        self.assertTrue(all(copy["kv"].get(k) == v for k, v in stored.items()))
        self.assertEqual(len(keys), 27)

    def test_a_failed_add_on_read_gives_one_warning_and_the_simulation_starts_without_it(self):
        h = self.harness(fail=None)
        h.node.fail = lambda n, post: (500, b"busy") if n == 4 else None
        h.at(0)
        warns = h.capture.lines("WARN", "gamma add-on")
        self.assertEqual(len(warns), 1)
        self.assertIn("starts without it", warns[0])
        self.assertEqual(len(h.capture.lines("INFO", "flags=sim_started")), 1)
        self.assertEqual(h.latest()["meta"]["calls"], 4)

    def test_the_run_cap_reached_at_the_add_on_post_still_writes_the_block_file(self):
        # With BATCH_REQUESTS 12 the storage of one block takes 2 posts: head, info and storage are 4
        # posts, and the gamma add-on read would be the 5th, past a run cap of 4.
        h = Harness(self, fake_node.chain_from_seed(golden_seed("golden2"), 3),
                    env={"SIM_CMD": SIM_CMD, "BATCH_REQUESTS": "12", "MAX_CALLS": "4"})

        def sleep(s):
            h.waits.append(s)
            h.node.head += 1

        h.loop.sleep = sleep
        self.assertEqual(h.loop.run(), loop.EXIT_RUN_CAP)
        B = GOLDEN["golden2"]
        self.assertEqual((len(h.node.posts), h.loop.rpc.run_calls), (4, 4))
        self.assertEqual(h.block_files(), [f"dtaostats-{B}.json"])
        doc, _ = check_file(self, os.path.join(h.out, "dtaostats.json"))
        self.assertEqual((doc["block"], doc["meta"]["calls"], doc["meta"]["stale"]), (B, 4, False))
        self.assertEqual(len(h.capture.lines("WARN", f"no simulation starts from block {B}")), 1)
        self.assertEqual(h.capture.lines("INFO", "sim_started"), [])
        errors = h.capture.lines("ERROR", "STOP RUN_CALL_CAP")
        self.assertEqual(len(errors), 1)
        self.assertIn("the run cap of 4 posts: 4 sent", errors[0])

    def test_the_head_check_leaves_out_the_add_on_post_so_the_block_within_the_cap_is_written(self):
        # head, info and storage are 3 posts, within a run cap of 3; the add-on read alone would pass it
        h = Harness(self, fake_node.chain_from_seed(golden_seed("golden2"), 3),
                    env={"SIM_CMD": SIM_CMD, "MAX_CALLS": "3"})

        def sleep(s):
            h.waits.append(s)
            h.node.head += 1

        h.loop.sleep = sleep
        self.assertEqual(h.loop.run(), loop.EXIT_RUN_CAP)
        B = GOLDEN["golden2"]
        self.assertEqual((len(h.node.posts), h.loop.rpc.run_calls), (3, 3))
        self.assertEqual(h.block_files(), [f"dtaostats-{B}.json"])
        self.assertEqual(len(h.capture.lines("WARN", f"no simulation starts from block {B}")), 1)
        self.assertEqual(h.capture.lines("INFO", "sim_started"), [])
        self.assertIn("the run cap of 3 posts: 3 sent", h.capture.lines("ERROR", "STOP RUN_CALL_CAP")[0])

    def test_a_refused_add_on_post_still_writes_the_block_file_then_stops_reading(self):
        # posts 1-3 read the block; post 4, the gamma add-on read, is refused, and so is any later one
        h = self.harness(fail=None)
        h.node.fail = lambda n, post: (429, b"too many requests") if n >= 4 else None
        B = GOLDEN["golden2"]
        self.assertIsNone(h.at(0))
        self.assertEqual(h.block_files(), [f"dtaostats-{B}.json"])
        self.assertEqual([m for m, _ in h.node.posts[3]], ["state_queryStorageAt"])
        doc, _ = check_file(self, os.path.join(h.out, "dtaostats.json"))
        self.assertEqual((doc["block"], doc["meta"]["stale"], doc["meta"]["stale_since"]), (B, True, B + 1))
        self.assertEqual(len(h.capture.lines("ERROR", "HTTP 429")), 1)
        self.assertEqual(h.capture.lines("INFO", "sim_started"), [])
        self.assertIsNone(h.loop.sims.proc)
        for i in (1, 2):
            self.assertIsNone(h.at(i))
        self.assertEqual(len(h.node.posts), 4)

    def test_no_sim_means_no_process_and_no_add_on_read(self):
        h = Harness(self, fake_node.chain_from_seed(golden_seed("golden2"), 2),
                    env={"SIM_CMD": "off"}).start()
        h.at(0)
        self.assertEqual(h.latest()["meta"]["calls"], 3)
        self.assertIsNone(h.loop.sims.proc)
        self.assertEqual(os.listdir(os.path.join(h.out, "sim")), [])


FAKE_NODE = os.path.join(LOOP_DIR, "fake_node.py")
LOOP_PY = os.path.join(LOOP_DIR, "loop.py")
GOLDEN2_SEED = os.path.join(FIX, "golden2", f"seed-{GOLDEN['golden2']}.json")


def loopback_only():
    """True when this process's network namespace has the loopback interface and nothing else."""
    try:
        return [name for _, name in socket.if_nameindex()] == ["lo"]
    except OSError:
        return False


def loopback_up():
    """Bring up the loopback interface of this network namespace (it starts down in a new one)."""
    get_flags, set_flags, up = 0x8913, 0x8914, 0x1
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    try:
        flags = struct.unpack("16sh22x", fcntl.ioctl(s, get_flags, struct.pack("16sh22x", b"lo", 0)))[1]
        if not flags & up:
            fcntl.ioctl(s, set_flags, struct.pack("16sh22x", b"lo", flags | up))
    finally:
        s.close()


class Forecast(unittest.TestCase):
    """The default simulation (SIM_CMD empty): the forecast, both sell scenarios from one run, the first
    file waiting for it, the shared sim columns, meta.forecast and the CSV beside the JSON."""

    def test_the_shared_sim_columns_are_14_for_three_horizons_in_the_agreed_order(self):
        cols = document.sim_columns((7200, 50400, 201600))
        self.assertEqual(len(cols), 14)
        self.assertEqual(cols[:4], ["sim.miners_hold.7200.price_drop_pct", "sim.miners_hold.7200.alpha_yield_pct",
                                    "sim.miners_hold.50400.price_drop_pct", "sim.miners_hold.50400.alpha_yield_pct"])
        self.assertEqual(cols[6], "sim.miners_sell.7200.price_drop_pct")
        self.assertEqual(cols[-2:], ["sim.miners_hold.201600.net_yield_pct", "sim.miners_sell.201600.est_yield_pct"])
        header = document.csv_header((7200, 50400, 201600))
        self.assertEqual(header[:16], ["netuid", *legacy.LEGACY_KEYS])
        self.assertEqual(header[-2:], ["block", "sim.run_id"])

    def test_the_run_id_hash_is_the_agreed_one(self):
        self.assertEqual(document.scenario_set_hash12(["miners_hold", "miners_sell"]), "90bd7616a33e")
        sim = {"sim_block": 9650300, "sim_s": 10.1, "forecast": {"step_k": 1800, "mode": "fast",
                                                                  "scenarios": ["miners_hold", "miners_sell"]}}
        fc = document.forecast_meta(sim, (7200, 50400, 201600))
        self.assertEqual(fc["run_id"], "9650300-1800-90bd7616a33e")
        self.assertEqual((fc["base_block"], fc["step_k"], fc["mode"], fc["horizons"]),
                         (9650300, 1800, "fast", [7200, 50400, 201600]))
        self.assertIsNone(document.forecast_meta({"sim_block": 1, "sim_s": 1.0}, (10,)))

    def test_the_yield_after_the_price_change(self):
        cell = {"alpha_yield_pct": 2.0, "price_drop_pct": 10.0}
        self.assertAlmostEqual(document.forecast_yield(cell, "net_yield_pct", 5.0)["net_yield_pct"], 105 * 0.9 - 100)
        none = document.forecast_yield(cell, "est_yield_pct", None)
        self.assertIsNone(none["est_yield_pct"])
        self.assertEqual(none["reason"], document.NO_OBSERVED_4W)
        self.assertNotIn("net_yield_pct", cell)  # the carried cell is not changed

    def test_yield_4wpct_is_the_4_week_yield_of_the_scenario_the_selling_choices_name(self):
        group = {"miners_hold": {"7200": {"price_drop_pct": 1.0},
                                 "201600": {"price_drop_pct": 3.0, "net_yield_pct": -1.5}},
                 "miners_sell": {"7200": {"price_drop_pct": 2.0},
                                 "201600": {"price_drop_pct": 5.0, "est_yield_pct": -3.25}}}
        self.assertEqual(document.yield_4wpct(group, None), -3.25)  # the defaults: all and all
        self.assertEqual(document.yield_4wpct(group, {"ROOT_SELL": "all", "MINER_SELL": "all"}), -3.25)
        self.assertEqual(document.yield_4wpct(group, {"ROOT_SELL": "all", "MINER_SELL": "none"}), -1.5)
        self.assertIsNone(document.yield_4wpct(group, {"ROOT_SELL": "none", "MINER_SELL": "none"}))
        self.assertIsNone(document.yield_4wpct(None, None))
        self.assertIsNone(document.yield_4wpct({"miners_sell": {"7200": {"price_drop_pct": 2.0}}}, None))
        self.assertIsNone(document.yield_4wpct({"miners_sell": {"201600": {"price_drop_pct": None,
                                                                           "est_yield_pct": None}}}, None))

    def test_a_row_takes_yield_4wpct_from_its_forecast_and_keeps_the_key_in_its_place(self):
        cells = {"7200": {"alpha_yield_pct": 0.1, "price_drop_pct": 1.0},
                 "201600": {"alpha_yield_pct": 2.0, "price_drop_pct": 10.0}}
        sim = {"sim_block": 100, "sim_s": 1.0, "horizons_reached": [7200, 201600],
               "subnets": {"1": {"root": {**cells, "201600": {"alpha_yield_pct": 2.0, "price_drop_pct": 4.0}},
                                 "root-miner": cells}}}
        groups, carried = document.sim_groups(sim, [1, 2], (7200, 201600), 100, {1: 5.0, 2: None})
        self.assertTrue(carried)
        part = {"legacy": dict.fromkeys(legacy.LEGACY_KEYS, 0.0), "observed": {}, "drain_note": None}
        row = document.assemble_row(part, None, groups[1], dict(legacy.DEFAULT_CHOICES))
        self.assertAlmostEqual(row["yield_4wpct"], 105 * 0.9 - 100)
        self.assertEqual(row["yield_4wpct"], row["sim"]["miners_sell"]["201600"]["est_yield_pct"])
        self.assertEqual(tuple(row)[:15], legacy.LEGACY_KEYS)
        hold = document.assemble_row(part, None, groups[1], {**legacy.DEFAULT_CHOICES, "MINER_SELL": "none"})
        self.assertAlmostEqual(hold["yield_4wpct"], 105 * 0.96 - 100)
        self.assertIsNone(document.assemble_row(part, None, groups[2], None)["yield_4wpct"])  # no result
        self.assertIsNone(document.assemble_row(part, None, None, None)["yield_4wpct"])  # no forecast
        self.assertEqual(part["legacy"]["yield_4wpct"], 0.0)  # the parts are not changed

    @needs_bin
    def test_yield_4wpct_is_filled_from_a_4_week_forecast_and_named_pending_only_while_null(self):
        blocks = fake_node.chain_from_seed(golden_seed("golden2"), 2)
        h = Harness(self, blocks, env={"SIM_CMD": "", "HORIZONS": "7200,201600", "FORECAST_STEP": "7200"}).start()
        h.at(0)
        doc = h.latest()
        rows = {k: v for k, v in doc.items() if k.startswith("sn")}
        for key, row in rows.items():
            self.assertEqual(row["yield_4wpct"], row["sim"]["miners_sell"]["201600"]["est_yield_pct"], key)
        ys = [row["yield_4wpct"] for row in rows.values()]
        self.assertGreaterEqual(sum(isinstance(y, float) for y in ys), 100)
        self.assertEqual("yield_4wpct" in doc["meta"]["model_pending"], any(y is None for y in ys))
        with open(os.path.join(h.out, "dtaostats.csv"), newline="") as f:
            table = list(csv.reader(f))
        col = table[0].index("yield_4wpct")
        self.assertEqual([r[col] for r in table[1:]], [document.csv_cell(row["yield_4wpct"]) for row in rows.values()])

    def test_a_failed_scenario_fails_the_forecast_with_no_file(self):
        d = tempfile.mkdtemp(prefix="forecast-")
        self.addCleanup(shutil.rmtree, d, True)
        seed = os.path.join(d, "seed.json")
        with open(seed, "w") as f:
            f.write("{}")
        p = subprocess.run([sys.executable, "-I", config.FORECAST_PY, "/bin/false", "360", seed, seed, d,
                            "--label", "b1", "--blocks", "10", "--horizons", "10", "--scenario", "none"],
                           capture_output=True, text=True)
        self.assertEqual(p.returncode, 1)
        self.assertIn("forecast: miners_hold (--scenario root) exited 1", p.stderr)
        self.assertFalse(os.path.exists(os.path.join(d, "sim-b1.json")))
        p = subprocess.run([sys.executable, "-I", config.FORECAST_PY, "/bin/true", "0", seed, seed, d, "--label", "x"],
                           capture_output=True, text=True)
        self.assertEqual(p.returncode, 1)
        self.assertIn("is not a positive block count", p.stderr)

    @needs_bin
    def test_the_first_file_waits_for_the_forecast_and_carries_both_scenarios_and_the_csv(self):
        blocks = fake_node.chain_from_seed(golden_seed("golden2"), 4)
        h = Harness(self, blocks, env={"SIM_CMD": "", "HORIZONS": "360,720", "FORECAST_STEP": "360"}).start()
        B = GOLDEN["golden2"]
        h.at(0)
        doc = h.latest()
        meta = doc["meta"]
        self.assertNotIn("sim", meta["model_pending"])
        fc = meta["forecast"]
        self.assertEqual(fc["run_id"], f"{B}-360-90bd7616a33e")
        self.assertEqual((fc["base_block"], fc["step_k"], fc["mode"], fc["scenarios"], fc["horizons"]),
                         (B, 360, "fast", ["miners_hold", "miners_sell"], [360, 720]))
        self.assertEqual(meta["step"], 360)
        self.assertNotIn("step", meta["native_null_reasons"]["meta"])
        self.assertEqual((meta["sim_block"], meta["sim_age_blocks"]), (B, 0))
        self.assertEqual(len(h.capture.lines("INFO", "computing the forecast before the file")), 1)
        rows = {k: v for k, v in doc.items() if k.startswith("sn")}
        # no 4-week horizon here, so yield_4wpct is null on every row and model_pending names it
        self.assertTrue(all(row["yield_4wpct"] is None for row in rows.values()))
        self.assertIn("yield_4wpct", meta["model_pending"])
        filled = 0
        for key, row in rows.items():
            sim = row["sim"]
            self.assertEqual(list(sim), ["miners_hold", "miners_sell"], key)
            for name, last_key in (("miners_hold", "net_yield_pct"), ("miners_sell", "est_yield_pct")):
                self.assertEqual(list(sim[name]), ["360", "720"])
                self.assertIn(last_key, sim[name]["720"])
                self.assertNotIn(last_key, sim[name]["360"])
                if isinstance(sim[name]["720"]["price_drop_pct"], float):
                    filled += 1
        self.assertGreaterEqual(filled, 2 * 100)
        # the CSV beside it: the same rows, in the same order, with the same values
        with open(os.path.join(h.out, "dtaostats.csv"), newline="") as f:
            table = list(csv.reader(f))
        header, body = table[0], table[1:]
        self.assertEqual(header, document.csv_header((360, 720)))
        self.assertEqual(len([c for c in header if c.startswith("sim.")]), 2 * (2 * 2 + 1) + 1)  # + sim.run_id
        self.assertEqual([r[0] for r in body], [k[2:] for k in rows])
        for r in body:
            row = rows["sn" + r[0]]
            got = dict(zip(header, r))
            self.assertEqual(got["block"], str(B))
            self.assertEqual(got["sim.run_id"], fc["run_id"])
            for k in legacy.LEGACY_KEYS:
                self.assertEqual(got[k], document.csv_cell(row[k]), k)
            for col in document.sim_columns((360, 720)):
                _, name, hz, field = col.split(".")
                v = row["sim"][name][hz][field]
                self.assertEqual(got[col], "" if v is None else repr(v) if isinstance(v, float) else str(v), col)
        # the next block starts the next run (no second run from block 0)
        h.at(1)
        self.assertTrue(wait_for(lambda: h.loop.sims.poll() == "finished", 60))
        h.at(2)
        self.assertEqual(h.latest()["meta"]["forecast"]["base_block"], B + 1)


class Trap:
    """An HTTP server on 127.0.0.1 (in the test's own network namespace) that records every request and
    answers it with one status, plus a Location header when one is given."""

    def __init__(self, test, status=200, location=None):
        self.requests = []
        trap = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def answer(self):
                n = int(self.headers.get("Content-Length") or 0)
                if n:
                    self.rfile.read(n)
                trap.requests.append((self.command, self.path))
                self.send_response(status)
                if location:
                    self.send_header("Location", location)
                self.send_header("Content-Length", "2")
                self.end_headers()
                self.wfile.write(b"{}")

            do_GET = do_POST = do_HEAD = do_CONNECT = answer

            def log_message(self, *args):
                pass

        self.server = http.server.ThreadingHTTPServer((fake_node.BIND, 0), Handler)
        self.port = self.server.server_address[1]
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        test.addCleanup(self.server.server_close)
        test.addCleanup(self.server.shutdown)


@unittest.skipUnless(loopback_only(), "needs a network namespace of its own with loopback only (unshare -rn)")
class CommandLine(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        try:
            loopback_up()
        except OSError as e:
            raise unittest.SkipTest(f"the loopback interface cannot be brought up here: {e}")

    def setUp(self):
        self.dir = tempfile.mkdtemp(prefix="loop-cli-")
        self.addCleanup(shutil.rmtree, self.dir, True)

    def start_node(self, *seeds, block_seconds="12", extra=()):
        argv = [sys.executable, "-I", "-B", FAKE_NODE, "--port", "0", "--block-seconds", block_seconds, *extra]
        for s in seeds:
            argv += ["--seed", s]
        p = subprocess.Popen(argv, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)

        def end():
            p.terminate()
            p.wait(timeout=10)
            p.stdout.close()
            p.stderr.close()

        self.addCleanup(end)
        line = p.stdout.readline()
        self.assertTrue(line.startswith("LISTEN 127.0.0.1:"), line)
        return int(line.split()[1].rsplit(":", 1)[1])

    def env(self, port, **more):
        return {"PATH": os.environ.get("PATH", ""), "NODE_URL": local_url(port), "OUT_DIR": os.path.join(self.dir, "out"),
                "BIN": WRAPPER, "LOOP_TEST_REAL_BIN": REAL_BIN or "", "POLL_SECONDS": "0.2", **more}

    def test_the_fake_node_serves_a_head_on_loopback(self):
        port = self.start_node(GOLDEN2_SEED)
        rpc = seeder.Rpc(seeder.HttpTransport(local_url(port)), 0, 10, 32)
        self.assertEqual(seeder.read_head(rpc), golden_seed("golden2")["hash"])
        self.assertEqual(rpc.counters.calls, 1)

    def test_posts_ignore_the_proxy_variables(self):
        port = self.start_node(GOLDEN2_SEED)
        proxy = Trap(self)
        names = ("http_proxy", "HTTP_PROXY", "https_proxy", "HTTPS_PROXY", "all_proxy", "ALL_PROXY", "no_proxy",
                 "NO_PROXY")
        for name in names:
            old = os.environ.pop(name, None)
            self.addCleanup(lambda n=name, o=old: os.environ.pop(n, None) if o is None else os.environ.__setitem__(n, o))
        for name in names[:6]:
            os.environ[name] = local_url(proxy.port)
        rpc = seeder.Rpc(seeder.HttpTransport(local_url(port)), 0, 10, 32)
        self.assertEqual(seeder.read_head(rpc), golden_seed("golden2")["hash"])
        self.assertEqual(proxy.requests, [])
        # the control: a default urllib opener, made now, sends the same post to the proxy
        try:
            urllib.request.build_opener().open(urllib.request.Request(local_url(port), data=b"{}", method="POST"),
                                               timeout=10).read()
        except urllib.error.HTTPError:
            pass
        self.assertEqual(len(proxy.requests), 1)

    def test_a_redirect_is_an_error_and_is_not_followed(self):
        target = Trap(self)
        for status in (301, 302, 303, 307, 308):
            with self.subTest(status=status):
                node = Trap(self, status=status, location=local_url(target.port))
                rpc = seeder.Rpc(seeder.HttpTransport(local_url(node.port)), 0, 10, 32)
                with self.assertRaises(seeder.NodeError) as caught:
                    seeder.read_head(rpc)
                self.assertNotIsInstance(caught.exception, seeder.NodeUnreachable)
                self.assertIn(f"HTTP {status} on chain_getFinalizedHead", str(caught.exception))
                self.assertEqual((len(node.requests), target.requests), (1, []))
        # the control: a default urllib opener follows a 302 to the target
        node = Trap(self, status=302, location=local_url(target.port))
        try:
            urllib.request.build_opener().open(urllib.request.Request(local_url(node.port), data=b"{}", method="POST"),
                                               timeout=10).read()
        except urllib.error.HTTPError:
            pass
        self.assertEqual(len(target.requests), 1)

    def test_the_fake_node_refuses_any_other_address(self):
        for bind in ("0.0.0.0", "::", "10.0.0.2", "localhost"):
            with self.subTest(bind=bind):
                p = subprocess.run([sys.executable, "-I", "-B", FAKE_NODE, "--seed", GOLDEN2_SEED, "--port", "0",
                                    "--bind", bind], capture_output=True, text=True, timeout=30)
                self.assertEqual(p.returncode, 2)
                self.assertIn("REFUSED", p.stderr)
                self.assertEqual(p.stdout, "")

    @needs_bin
    def test_the_loop_command_writes_a_file_and_exits_after_max_blocks_with_no_sim(self):
        port = self.start_node(GOLDEN2_SEED)
        sim_log = os.path.join(self.dir, "sim.log")
        env = self.env(port, SIM_CMD=SIM_CMD, FAKE_SIM_LOG=sim_log)
        p = subprocess.run([sys.executable, "-I", "-B", LOOP_PY, "--no-sim", "--max-blocks", "1"], env=env,
                           capture_output=True, text=True, timeout=120)
        self.assertEqual(p.returncode, 0, p.stdout + p.stderr)
        lines = p.stdout.splitlines()
        self.assertEqual(sum(" INFO block=" in ln for ln in lines), 1)
        self.assertEqual(sum(" INFO first file written " in ln for ln in lines), 1)
        self.assertEqual(sum(" INFO stopped after 1 block files" in ln for ln in lines), 1)
        self.assertTrue(any(" INFO start " in ln and " sim=off" in ln for ln in lines))
        self.assertEqual([ln for ln in lines if " WARN " in ln or " ERROR " in ln], [])
        self.assertEqual(os.listdir(os.path.join(self.dir, "out", "blocks")), [f"dtaostats-{GOLDEN['golden2']}.json"])
        check_file(self, os.path.join(self.dir, "out", "dtaostats.json"))
        self.assertFalse(os.path.exists(sim_log))

    @needs_bin
    def test_a_refusing_node_leaves_the_process_up_with_no_further_post(self):
        posts_log = os.path.join(self.dir, "posts.txt")
        # posts 1-3 read and write the first block; post 4, the next head read, is refused (HTTP 429)
        port = self.start_node(GOLDEN2_SEED, extra=("--refuse-from", "4", "--posts-log", posts_log))
        out_dir = os.path.join(self.dir, "out")
        latest = os.path.join(out_dir, "dtaostats.json")

        def stale():
            try:
                return read_json(latest)["meta"]["stale"] is True
            except (OSError, ValueError, KeyError, TypeError):
                return False

        p = subprocess.Popen([sys.executable, "-I", "-B", LOOP_PY, "--no-sim"], env=self.env(port),
                             stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
        try:
            self.assertTrue(wait_for(stale, 60))
            time.sleep(1.5)  # several polls at POLL_SECONDS=0.2
            self.assertIsNone(p.poll(), "the process exited on a refusal")
            health_run = subprocess.run([sys.executable, "-I", "-B", os.path.join(LOOP_DIR, "health.py")],
                                        env={"OUT_DIR": out_dir, "PATH": os.environ.get("PATH", "")},
                                        capture_output=True, text=True, timeout=30)
            p.send_signal(15)
            out, _ = p.communicate(timeout=30)
        finally:
            if p.poll() is None:
                p.kill()
                p.communicate()
        self.assertEqual(health_run.returncode, 1, health_run.stdout)
        self.assertIn("HTTP 429", health_run.stdout)
        with open(posts_log) as f:
            self.assertEqual([ln.split()[0] for ln in f], ["1", "2", "3", "4"])
        self.assertEqual(p.returncode, 0, out)
        errors = [ln for ln in out.splitlines() if " ERROR " in ln]
        self.assertEqual(len(errors), 1, out)
        self.assertIn("the node refused requests with HTTP 429; reading has stopped", errors[0])

    @needs_bin
    def test_a_stop_signal_ends_the_loop_cleanly(self):
        port = self.start_node(GOLDEN2_SEED)
        latest = os.path.join(self.dir, "out", "dtaostats.json")
        p = subprocess.Popen([sys.executable, "-I", "-B", LOOP_PY, "--no-sim"], env=self.env(port),
                             stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
        try:
            self.assertTrue(wait_for(lambda: os.path.exists(latest), 60))
            p.send_signal(15)
            out, _ = p.communicate(timeout=30)
        finally:
            if p.poll() is None:
                p.kill()
                p.communicate()
        self.assertEqual(p.returncode, 0, out)
        self.assertIn(" INFO stopped by a signal after block ", out)
        self.assertEqual([n for n in os.listdir(os.path.join(self.dir, "out")) if n.startswith(".tmp-")], [])
