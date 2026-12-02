"""Tests of the block loop (tools/loop), offline. A fake node answers in the same process, or on
127.0.0.1 inside the test's own network namespace; no test reaches any other address.

Run: unshare -rn python3 -I -B -m unittest discover -s tests -p test_loop.py
LOOP_TEST_REAL_BIN names the replay binary (tests/run.sh passes the binary it is given); the tests that
run it are skipped without it. tests/loop_bin.sh stands in for it, so that "version" answers spec 497,
the spec the fixtures were recorded at.
"""
import fcntl
import hashlib
import json
import logging
import os
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import urllib.parse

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
        test.assertEqual(tuple(row["observed"]), legacy.OBSERVED_KEYS)
        for k, v in row["observed"].items():
            if v is None:
                test.assertIn(k, reasons["observed"], f"observed.{k} is null without a reason")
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
                   "MAX_CALLS": "9"}
        self.assertEqual(set(changes), set(config.DEFAULTS))
        default = config.load({})
        self.assertEqual((default.request_spacing, default.retention_blocks, default.horizons, default.out_dir,
                          default.sim_cmd, default.max_blocks, default.max_calls, default.log_level),
                         (0.0, 7200, (7200, 50400, 201600), "/data", (default.bin, "simulate"), 0, 0, "INFO"))
        fields = {"NODE_URL": "node_url", "REQUEST_SPACING": "request_spacing", "RETENTION_BLOCKS": "retention_blocks",
                  "HORIZONS": "horizons", "OUT_DIR": "out_dir", "BIN": "bin", "SIM_CMD": "sim_cmd",
                  "POLL_SECONDS": "poll_seconds", "MAX_CALLS_PER_BLOCK": "max_calls_per_block",
                  "BATCH_REQUESTS": "batch_requests", "LOG_LEVEL": "log_level", "MAX_BLOCKS": "max_blocks",
                  "MAX_CALLS": "max_calls"}
        for name, value in changes.items():
            with self.subTest(name=name):
                self.assertNotEqual(getattr(config.load({name: value}), fields[name]), getattr(default, fields[name]))
        self.assertEqual(config.load({"SIM_CMD": "off"}).sim_cmd, ())

    def test_bad_settings_are_refused(self):
        for name, value in (("HORIZONS", "7200,7200"), ("HORIZONS", "50400,7200"), ("HORIZONS", "x"),
                            ("RETENTION_BLOCKS", "0"), ("REQUEST_SPACING", "-1"), ("POLL_SECONDS", "0"),
                            ("NODE_URL", "no scheme"), ("LOG_LEVEL", "loud"), ("MAX_CALLS", "-2")):
            with self.subTest(name=name, value=value), self.assertRaises(config.ConfigError):
                config.load({name: value})

    def test_the_public_endpoint_list_and_floor_are_pinned(self):
        domain = "opentensor" + ".ai"
        self.assertEqual(config.PUBLIC_HOSTS, {"entrypoint-" + "fin" + "ney." + domain, "archive.chain." + domain})
        self.assertEqual(config.PUBLIC_SPACING_FLOOR, 2.0)

    def test_a_public_endpoint_gets_the_floor_with_one_warning(self):
        for host in sorted(config.PUBLIC_HOSTS):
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
        host = sorted(config.PUBLIC_HOSTS)[0]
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
        self.assertEqual((c.calls, c.requests), (3, 30))
        for post in node.posts[1:]:  # every read after the head read names the head hash
            for method, params in post:
                self.assertIn(head, params, method)


SITE_ROW = dict(tao_in=3.0, alpha_in=10.0, alpha_out=6.0, alpha_held=5.0, alpha_burned=1.0, alpha_protocol=0.0)
DUMP = "alpha_in + alpha_held - alpha_protocol <= 0"
RAO = 10**9


class LegacyKeys(unittest.TestCase):
    """The Python program's own test vectors (its tests of the writer and of the field code)."""

    def test_the_writer_vector(self):
        row, undefined = legacy.legacy_row(tao_in=300 * RAO, alpha_in=1000 * RAO, alpha_out=600 * RAO,
                                           alpha_burned=100 * RAO, alpha_protocol=5 * RAO, root_prop_bits=1 << 31)
        self.assertEqual(tuple(row), legacy.LEGACY_KEYS)
        self.assertEqual(row, {
            "price": 0.3, "trading_price": None, "low_price": 300_000 / 1495**2, "tao_in": 300.0,
            "alpha_in": 1000.0, "alpha_out": 600.0, "alpha_held": 500.0, "alpha_burned": 100.0, "alpha_ratio": 2.0,
            "tao_locked": 300_000 / 1495, "tao_dereg_excess": 300 / 9, "liq_price": None, "root_prop": 0.5,
            "yield_4wpct": None, "burnpct": None})
        self.assertEqual(undefined, {})
        self.assertEqual(set(legacy.NULL_REASONS), {"trading_price", "liq_price", "burnpct"})

    # The vectors below are the Python program's own (its field tests), without the outputs this port
    # does not compute (liq_price, liq_ratio_pct and two site-fitted ones).

    def test_inconsistent_holdings_are_undefined_never_a_negative_number(self):
        row = {**SITE_ROW, "tao_in": 120.0, "alpha_in": 60.0, "alpha_out": 70.0, "alpha_held": 60.0, "alpha_burned": 10.0}
        for protocol in (121.0, 120.0):
            m = legacy.site_metrics(**{**row, "alpha_protocol": protocol})
            self.assertEqual((m["tao_locked"], m["low_price"], m["low_ratio_pct"]), (0.0, 0.0, 0.0))
            self.assertEqual(m["undefined"], {"low_price": DUMP, "tao_locked": DUMP, "low_ratio_pct": DUMP})
            self.assertEqual((m["price"], m["eq_price"]), (2.0, 2.0))
        m = legacy.site_metrics(**{**row, "alpha_protocol": 119.0})
        self.assertEqual((m["tao_locked"], m["low_price"], m["undefined"]), (7200.0, 7200.0, {}))

    def test_every_zero_denominator_is_undefined_and_named(self):
        def undefined(**change):
            return legacy.site_metrics(**{**SITE_ROW, **change})["undefined"]

        self.assertEqual(undefined(), {})
        self.assertEqual(undefined(alpha_in=0.0), dict.fromkeys(("price", "low_ratio_pct"), "alpha_in = 0"))
        self.assertEqual(undefined(alpha_held=0.0), {"alpha_ratio": "alpha_held = 0"})
        self.assertEqual(undefined(alpha_in=0.0, alpha_held=0.0), {
            "low_price": DUMP, "tao_locked": DUMP, "price": "alpha_in = 0", "eq_price": "alpha_in + alpha_held = 0",
            "alpha_ratio": "alpha_held = 0", "low_ratio_pct": DUMP})
        self.assertEqual(undefined(alpha_out=0.0), {"alpha_burned_pct": "alpha_out = 0"})
        self.assertEqual(undefined(tao_in=0.0), {"low_ratio_pct": "price = 0"})
        m = legacy.site_metrics(**{**SITE_ROW, "alpha_in": 0.0, "alpha_held": 0.0})
        self.assertTrue(all(m[key] == 0.0 for key in m["undefined"]))

    def test_a_negative_alpha_held_is_undefined_in_every_output_that_uses_it(self):
        held = dict.fromkeys(legacy.USES_HELD, "alpha_held < 0")
        m = legacy.site_metrics(**{**SITE_ROW, "alpha_held": -1.0})
        self.assertEqual(m["undefined"], held)
        for key in ("low_price", "tao_locked", "eq_price", "alpha_ratio", "tao_dereg_excess", "low_ratio_pct"):
            self.assertEqual(m[key], 0.0, key)
        self.assertEqual((m["price"], m["alpha_burned_pct"]), (0.3, 100 / 6))
        self.assertEqual(legacy.site_metrics(**{**SITE_ROW, "alpha_held": -20.0})["undefined"], held)
        self.assertNotIn("alpha_held", legacy.site_metrics(**{**SITE_ROW, "alpha_held": 0.0})["undefined"])
        row, undefined = legacy.legacy_row(tao_in=3, alpha_in=10, alpha_out=1, alpha_burned=2, alpha_protocol=0,
                                           root_prop_bits=0)
        self.assertEqual((row["alpha_held"], undefined["alpha_held"]), (0.0, "alpha_held < 0"))

    def test_the_dereg_excess_is_int_zero_when_alpha_in_is_not_above_alpha_held(self):
        row, _ = legacy.legacy_row(tao_in=300 * RAO, alpha_in=1000 * RAO, alpha_out=1200 * RAO,
                                   alpha_burned=100 * RAO, alpha_protocol=5 * RAO, root_prop_bits=0)
        self.assertTrue(row["tao_dereg_excess"] == 0 and type(row["tao_dereg_excess"]) is int)

    def test_an_empty_pool_keeps_numbers(self):
        row, _ = legacy.legacy_row(tao_in=300 * RAO, alpha_in=0, alpha_out=600 * RAO, alpha_burned=100 * RAO,
                                   alpha_protocol=5 * RAO, root_prop_bits=0)
        self.assertEqual((row["price"], row["tao_dereg_excess"]), (0.0, 0))
        self.assertEqual([k for k, v in row.items() if v is None], ["trading_price", "liq_price", "yield_4wpct", "burnpct"])


RAW_ROW = dict(tao_in=300 * RAO, alpha_in=1000 * RAO, alpha_out=600 * RAO, alpha_burned=100 * RAO,
               alpha_protocol=5 * RAO, root_prop_bits=1 << 31, moving_price_bits=-(1 << 31), registered_at=77,
               quote=5 * 10**17, fee_rate=33, emission_enabled=True, participant_alpha=RAO, pool_alpha=RAO // 4,
               chain_buy_tao=0, tao_reservoir=12, alpha_reservoir=34)


class ObservedGroup(unittest.TestCase):
    def test_the_observed_group_has_the_python_keys_in_order_with_reasons_for_its_nulls(self):
        legacy_keys, observed, undefined = legacy.subnet_row(RAW_ROW)
        self.assertEqual(tuple(observed), legacy.OBSERVED_KEYS)
        self.assertEqual(len(observed), 35)
        self.assertEqual(legacy_keys, legacy.legacy_row(**{k: RAW_ROW[k] for k in (
            "tao_in", "alpha_in", "alpha_out", "alpha_burned", "alpha_protocol", "root_prop_bits")})[0])
        self.assertEqual(undefined, {})
        self.assertEqual({k for k, v in observed.items() if v is None}, set(legacy.OBSERVED_NULL_REASONS))
        self.assertEqual((observed["moving_price"], observed["moving_price_bits"]), (-0.5, str(-(1 << 31))))
        self.assertEqual((observed["balancer_weight"], observed["balancer_weight_bits"]), (0.5, str(5 * 10**17)))
        self.assertEqual((observed["alpha_held_rao"], observed["alpha_burned_pct"]), (str(500 * RAO), 100 / 6))
        self.assertEqual((observed["alpha_injected"], observed["alpha_injected_rao"]), (0.25, str(RAO // 4)))
        self.assertEqual(observed["eq_price"], 4 * 300 * 1000 / 1500**2)
        with open(SCHEMA_PATH) as f:
            props = json.load(f)["$defs"]["observed"]["properties"]
        self.assertEqual(tuple(props), legacy.OBSERVED_KEYS)

    def test_an_undefined_ratio_is_null_in_the_observed_group_and_named_with_its_rows(self):
        raw = {**RAW_ROW, "alpha_burned": 700 * RAO}  # alpha_held = 600 - 700 < 0
        legacy_keys, observed, undefined = legacy.subnet_row(raw)
        self.assertEqual(legacy_keys["alpha_held"], 0.0)
        for key in ("alpha_held_rao", "eq_price", "low_ratio_pct"):
            self.assertIsNone(observed[key], key)
        self.assertEqual(observed["alpha_burned_pct"], 100 * 700 / 600)
        reasons = document.observed_null_reasons({7: {"observed": observed}}, {7: undefined})
        self.assertEqual(reasons["alpha_held_rao"], "undefined on these rows: sn7 alpha_held < 0")
        self.assertEqual(reasons["etao"], legacy.OBSERVED_NULL_REASONS["etao"])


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
class Cadence(unittest.TestCase):
    def test_a_gap_jumps_to_the_newest_block_with_one_warning_and_no_queue(self):
        seed = golden_seed("golden2")
        B = seed["block"]
        h = Harness(self, fake_node.chain_from_seed(seed, 6)).start()
        h.at(0)
        h.at(4)
        warns = h.capture.lines("WARN", "gap")
        self.assertEqual(len(warns), 1)
        self.assertIn(f"blocks {B + 1} to {B + 3} were not read (3 blocks); jumping to block {B + 4}", warns[0])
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


def spec_chain(seed, specs):
    """Consecutive blocks that hold the seed's storage, with the given runtime spec versions."""
    return [dict(b, spec_version=s) for b, s in zip(fake_node.chain_from_seed(seed, len(specs)), specs)]


def capture_log():
    capture = Capture()
    loop.log.handlers = [capture]
    loop.log.setLevel(logging.DEBUG)
    loop.log.propagate = False
    return capture


STALE_FIX = "rebuild for the node's release: tools/bump.sh <that release's subtensor commit>"


@needs_bin
class SpecChange(unittest.TestCase):
    def test_another_spec_freezes_the_output_and_the_same_spec_again_resumes_it(self):
        seed = golden_seed("golden2")
        B, ours = seed["block"], seed["spec_version"]
        other = ours + 1
        h = Harness(self, spec_chain(seed, [ours, ours, other, other, ours, ours])).start()
        latest = os.path.join(h.out, "dtaostats.json")
        h.at(0)
        h.at(1)
        good = h.latest()
        self.assertEqual(health.check(h.out)[0], 0)
        self.assertNotIn("native_stale", good["meta"])
        # the node moves to another spec: no step, no new block file, the latest file rewritten once
        self.assertIsNone(h.at(2))
        stale = h.latest()
        check_file(self, latest)
        reason = f"the node runs runtime spec {other}; this build is spec {ours}"
        expect = json.loads(json.dumps(good))
        expect["meta"].update(stale=True, stale_reason=reason, stale_fix=STALE_FIX, stale_since=B + 2)
        for k in ("stale_fix", "stale_reason", "stale_since"):
            expect["meta"]["native_null_reasons"]["meta"].pop(k, None)
        self.assertEqual(stale, expect)
        self.assertEqual(h.block_files(), [f"dtaostats-{B}.json", f"dtaostats-{B + 1}.json"])
        code, line = health.check(h.out)
        self.assertEqual(code, 1)
        self.assertIn(f"stale since block {B + 2}", line)
        self.assertEqual(len(h.capture.lines("WARN", "output frozen")), 1)
        with open(latest, "rb") as f:
            frozen = f.read()
        # while frozen: one call a poll, nothing written, the process stays up
        for i in (2, 3, 3):
            n = len(h.node.posts)
            self.assertIsNone(h.at(i))
            self.assertEqual(h.node.posts[n:], [[("state_getRuntimeVersion", [])]])
            with open(latest, "rb") as f:
                self.assertEqual(f.read(), frozen)
        self.assertEqual(len(h.capture.lines("WARN", "output frozen")), 1)
        # the node is back on our spec: output resumes with one line, and no gap warning
        path = h.at(4)
        self.assertEqual(os.path.basename(path), f"dtaostats-{B + 4}.json")
        resumed = h.capture.lines("INFO", "output resumes")
        self.assertEqual(len(resumed), 1)
        self.assertIn(f"runtime spec {ours} at block {B + 4}", resumed[0])
        self.assertEqual(h.capture.lines("WARN", "gap"), [])
        meta = h.latest()["meta"]
        self.assertEqual((meta["stale"], meta["stale_reason"], meta["stale_fix"], meta["stale_since"]),
                         (False, None, None, None))
        self.assertEqual(health.check(h.out)[0], 0)
        h.at(5)
        self.assertEqual(h.latest()["meta"]["native_meter"]["predicted_at"], B + 4)
        self.assertEqual(h.block_files(), [f"dtaostats-{b}.json" for b in (B, B + 1, B + 4, B + 5)])
        self.assertEqual(h.bin_calls().count("step"), 4)
        self.assertEqual(h.bin_calls().count("version"), 1)

    def test_another_spec_before_any_file_writes_a_stale_file_with_meta_only(self):
        seed = golden_seed("golden2")
        other = seed["spec_version"] + 1
        h = Harness(self, spec_chain(seed, [other])).start()
        self.assertIsNone(h.at(0))
        doc, _ = check_file(self, os.path.join(h.out, "dtaostats.json"))
        self.assertEqual([k for k in doc if k.startswith("sn")], [])
        self.assertEqual((doc["meta"]["stale"], doc["meta"]["stale_since"]), (True, seed["block"]))
        self.assertEqual(doc["meta"]["stale_fix"], STALE_FIX)
        self.assertEqual(h.block_files(), [])
        self.assertEqual(health.check(h.out)[0], 1)
        self.assertEqual(h.bin_calls().count("step"), 0)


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


@needs_bin
class NodeErrors(unittest.TestCase):
    def test_a_refusal_stops_the_loop_with_no_retry(self):
        for status in (403, 429):
            with self.subTest(status=status):
                h = Harness(self, [fake_node.block_from_seed(golden_seed("golden2"))],
                            fail=lambda n, post, s=status: (s, b"refused") if n == 3 else None)
                self.assertEqual(h.loop.run(), loop.EXIT_REFUSED)
                self.assertEqual(len(h.node.posts), 3)
                errors = h.capture.lines("ERROR", "STOP NODE_REFUSED")
                self.assertEqual(len(errors), 1)
                self.assertIn(str(status), errors[0])
                self.assertEqual((h.waits, h.block_files()), ([], []))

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

    def test_the_command_line_options_override_the_settings(self):
        cfg = loop.settings(["--max-blocks", "3", "--max-calls", "90", "--no-sim"],
                            {"SIM_CMD": SIM_CMD, "MAX_BLOCKS": "1", "MAX_CALLS": "5"})
        self.assertEqual((cfg.max_blocks, cfg.max_calls, cfg.sim_cmd), (3, 90, ()))
        cfg = loop.settings([], {"SIM_CMD": SIM_CMD})
        self.assertEqual((cfg.max_blocks, cfg.max_calls), (0, 0))
        self.assertTrue(cfg.sim_cmd)


class BinVersion(unittest.TestCase):
    def test_a_failed_version_stops_the_loop_at_start_with_one_line(self):
        out = tempfile.mkdtemp(prefix="loop-test-")
        self.addCleanup(shutil.rmtree, out, True)
        old = os.environ.get("LOOP_TEST_SPEC")
        self.addCleanup(lambda: os.environ.pop("LOOP_TEST_SPEC", None) if old is None
                        else os.environ.__setitem__("LOOP_TEST_SPEC", old))
        for name, binary, spec in (("exits 1", "/bin/false", None), ("missing", os.path.join(out, "none"), None),
                                   ("not a number", WRAPPER, '"x"')):
            with self.subTest(name):
                if spec is None:
                    os.environ.pop("LOOP_TEST_SPEC", None)
                else:
                    os.environ["LOOP_TEST_SPEC"] = spec
                node = fake_node.FakeNode([fake_node.block_from_seed(golden_seed("golden2"))])
                cfg = config.load({"OUT_DIR": out, "BIN": binary, "SIM_CMD": "off"})
                lp = loop.Loop(cfg, transport=fake_node.InProcessTransport(node), sleep=lambda s: None)
                capture = capture_log()
                self.assertEqual(lp.run(), loop.EXIT_SETUP)
                self.assertEqual(len(capture.records), 1)
                self.assertEqual(capture.records[0][0], "ERROR")
                self.assertIn("STOP BIN_VERSION", capture.records[0][1])
                self.assertEqual(node.posts, [])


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
        self.assertEqual(doc["meta"]["horizons_reached"], [7200, 50400, 201600])
        self.assertEqual(doc["meta"]["oracle"], "maintained")
        row = doc["sn1"]
        self.assertEqual(row["sim"]["none"]["7200"], {"alpha_yield_pct": 1.5, "price_drop_pct": 0.25})
        self.assertEqual(list(row)[-2:] if "drain_note" in row else list(row)[-1:], ["sim"])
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

    def test_a_failed_simulation_gives_one_warning_and_blocks_nothing(self):
        set_env(self, FAKE_SIM_EXIT="3", FAKE_SIM_SLEEP="0.05")
        h = self.harness()
        h.at(0)
        self.assertTrue(wait_for(lambda: h.loop.sims.poll() == "failed"))
        warns = h.capture.lines("WARN", "the simulation from block")
        self.assertEqual(len(warns), 1)
        self.assertIn("exit 3", warns[0])
        self.assertIn("giving up", warns[0])
        self.assertIsNotNone(h.at(1))
        self.assertIn("sim", h.latest()["meta"]["model_pending"])
        self.assertEqual(len(h.capture.lines("INFO", "flags=sim_started")), 2)  # a new one starts

    def test_a_result_rewritten_as_horizons_are_reached_is_carried_each_time(self):
        set_env(self, FAKE_SIM_PARTIAL="1", FAKE_SIM_SLEEP="1.0")
        h = self.harness()
        B = GOLDEN["golden2"]
        h.at(0)
        result = os.path.join(h.out, "sim", f"run-{B}", "out", f"sim-b{B}.json")
        self.assertTrue(wait_for(lambda: os.path.exists(result)))
        h.at(1)
        doc = h.latest()
        self.assertEqual(doc["meta"]["horizons_reached"], [7200])
        self.assertEqual(len(h.capture.lines("INFO", "flags=sim_updated")), 1)
        sim = doc["sn1"]["sim"]["none"]
        self.assertEqual(sim["7200"]["alpha_yield_pct"], 1.5)
        self.assertEqual(sim["50400"], {"alpha_yield_pct": None, "price_drop_pct": None, "reason": "not reached yet"})
        self.assertTrue(wait_for(lambda: h.loop.sims.poll() == "finished"))
        h.at(2)
        self.assertEqual(h.latest()["meta"]["horizons_reached"], [7200, 50400, 201600])

    def test_a_saved_simulation_is_carried_after_a_restart_only_within_7200_blocks(self):
        B = GOLDEN["golden2"]
        for age, carried in ((7200, True), (7201, False)):
            with self.subTest(age=age):
                out = os.path.join(tempfile.mkdtemp(prefix="loop-test-"), "out")
                self.addCleanup(shutil.rmtree, os.path.dirname(out), True)
                os.makedirs(os.path.join(out, "sim"))
                saved = {"sim_block": B - age, "sim_s": 12.5, "label": f"b{B - age}",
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

    def start_node(self, *seeds, block_seconds="12"):
        argv = [sys.executable, "-I", "-B", FAKE_NODE, "--port", "0", "--block-seconds", block_seconds]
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
