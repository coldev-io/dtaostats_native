"""Tests of the emission terms and the observed yields (the step's s3-terms-<label>.json and
tools/loop/terms.py), offline.

The reader's own tests need nothing. The tests marked needs_bin run the replay binary that
LOOP_TEST_REAL_BIN names (tests/run.sh passes it) on the golden fixtures. The comparison with the
Python program's own file on the golden-2 block also needs P2_GOLDEN2_JSON: the path of that file,
which is read only (never copied into this repo) and must have the sha12 below; without it that
test is skipped.
Run: LOOP_TEST_REAL_BIN=<binary> unshare -rn python3 -I -B -m unittest discover -s tests -p test_terms.py
"""
import atexit
import hashlib
import json
import os
import shutil
import subprocess
import tempfile
import unittest

from test_loop import FIX, GOLDEN, Harness, fake_node, golden_seed, legacy, needs_bin, read_json

import terms  # noqa: E402  (tools/loop is on the path through test_loop)

# The golden fixtures of tests/golden.sh (the loop tests' two blocks at spec 497, and one at spec 498),
# the size of each one's emit set, and their candidate pins: the terms must not move them.
FIXTURES = dict(GOLDEN, golden498=9650300)
EMIT_SET = {"golden1": 128, "golden2": 128, "golden498": 132}
PINS = {"golden1": "6a52e26f4cc1", "golden2": "028e3f96d663", "golden498": "d8bdc491ea65"}
P2_FILE = os.environ.get("P2_GOLDEN2_JSON")
P2_SHA12 = "f82439ca9add"  # the Python program's file on the golden-2 block, at its commit 8c40dc8c0c49
needs_p2 = unittest.skipUnless(P2_FILE and os.path.isfile(P2_FILE), "P2_GOLDEN2_JSON names no file")

GOOD = {"null_reasons": {}, "per_netuid": {
    "1": {"in_emit_set": True, "tao_emission_rao": "464349",
          "etao_rao": {"burn": "0", "recycle": "0", "owner": "179995422", "validator": "410002288",
                       "miner": "410002288", "gamma": "0"},
          "validator_pending_rao": "1000", "stake_base_rao": "7200000",
          "emission_share_bits": "17131458032631767", "gate_bits": "4437656674279201654"},
    "2": {"in_emit_set": False, "tao_emission_rao": "0", "etao_rao": dict.fromkeys(terms.ETAO_PARTS, "0"),
          "validator_pending_rao": "0", "stake_base_rao": "5", "emission_share_bits": "0",
          "gate_bits": str(1 << 63)}}}


def write(d, doc):
    path = os.path.join(d, "s3-terms-b1.json")
    with open(path, "w") as f:
        f.write(doc if isinstance(doc, str) else json.dumps(doc))
    return path


def rows(*netuids):
    return {n: {"observed": dict.fromkeys(legacy.OBSERVED_KEYS)} for n in netuids}


class Reader(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.mkdtemp(prefix="terms-test-", dir=os.environ.get("TMPDIR"))
        self.addCleanup(shutil.rmtree, self.dir, True)

    def test_a_good_file_fills_the_three_keys_in_the_python_programs_form(self):
        parts = rows(1, 2)
        self.assertEqual(terms.fill(parts, write(self.dir, GOOD)), {})
        o = parts[1]["observed"]
        self.assertEqual((o["tao_emission"], o["tao_emission_rao"]), (464349 / 10**9, "464349"))
        self.assertEqual(list(o["etao"]), [*terms.ETAO_PARTS, *(f"{p}_rao" for p in terms.ETAO_PARTS)])
        self.assertEqual(o["etao"]["owner"], 0.179995422)
        self.assertEqual(o["etao"]["validator_rao"], "410002288")
        # 100 x 7200 x 1000 / 7,200,000 = 100 percent a day; 7, 28 and 365.25 days
        self.assertEqual([o[k] for k in terms.YIELDS], [100.0, 700.0, 2800.0, 36525.0])
        # the group keeps its order, with the four yields after alpha_burned_pct (the Python program's place)
        self.assertEqual(tuple(o), terms.observed_order(legacy.OBSERVED_KEYS))
        at = list(o).index("alpha_burned_pct")
        self.assertEqual(list(o)[at + 1:at + 5], list(terms.YIELDS))
        self.assertEqual([k for k in o if k not in terms.YIELDS], [k for k in legacy.OBSERVED_KEYS if k not in terms.YIELDS])
        o2 = parts[2]["observed"]
        self.assertEqual((o2["tao_emission"], o2["etao"]["miner"], o2["etao"]["miner_rao"]), (0.0, 0.0, "0"))
        self.assertEqual([o2[k] for k in terms.YIELDS], [0.0] * 4)
        # the share and the gate: bits / 2^64, and the bits as a decimal string
        self.assertEqual((o["emission_share"], o["emission_share_bits"]), (17131458032631767 / 2**64, "17131458032631767"))
        self.assertEqual((o["gate"], o["gate_bits"]), (4437656674279201654 / 2**64, "4437656674279201654"))
        self.assertEqual((o2["emission_share"], o2["gate"], o2["gate_bits"]), (0.0, 0.5, str(1 << 63)))
        # the keys this build does not give stay as they were
        self.assertIsNone(o["moving_price"])

    def test_a_row_the_hook_does_not_gate_has_a_null_gate_with_the_files_reason(self):
        doc = json.loads(json.dumps(GOOD))
        doc["per_netuid"]["2"]["gate_bits"] = None
        doc["null_reasons"] = {"gate_bits": "no gate factor on these rows: sn2 share 0 before the gate"}
        parts = rows(1, 2)
        why = terms.fill(parts, write(self.dir, doc))
        self.assertEqual(why, dict.fromkeys(("gate", "gate_bits"), doc["null_reasons"]["gate_bits"]))
        self.assertEqual((parts[2]["observed"]["gate"], parts[2]["observed"]["gate_bits"]), (None, None))
        self.assertEqual(parts[2]["observed"]["emission_share_bits"], "0")
        self.assertEqual(parts[1]["observed"]["gate_bits"], "4437656674279201654")

    def test_each_yield_is_its_own_quotient_of_a_and_the_base(self):
        # a and S0 of three golden-2 rows (our step's values), where other float steps give another last
        # bit: a / S0 x 720000 on the first day, 7 x the day's float on the second week and 4-week, and
        # 365.25 x the day's float on the third year
        want = {(127823451, 180001972278590): (0.5112882017623686, 3.57901741233658, 14.31606964934632, 186.74801569370513),
                (12254396, 206381622706411): (0.04275169951808853, 0.29926189662661973, 1.197047586506479, 15.615058248981835),
                (84174550, 144870585401398): (0.4183435569896935, 2.9284048989278544, 11.713619595711418, 152.79998419048553)}
        for (a, s0), values in want.items():
            self.assertEqual(tuple(terms.yields(a, s0).values()), values, (a, s0))
        self.assertNotEqual(0.29926189662661973, terms.yields(12254396, 206381622706411)["yield_per_day"] * 7)

    def test_a_row_whose_base_is_not_above_0_has_null_yields_named_by_row(self):
        doc = json.loads(json.dumps(GOOD))
        doc["per_netuid"]["1"]["stake_base_rao"] = "-12"
        doc["per_netuid"]["2"]["stake_base_rao"] = "0"
        parts = rows(1, 2)
        why = terms.fill(parts, write(self.dir, doc))
        self.assertTrue(all(parts[n]["observed"][k] is None for n in (1, 2) for k in terms.YIELDS))
        self.assertEqual(parts[1]["observed"]["tao_emission_rao"], "464349")  # the other keys stay
        self.assertEqual(sorted(why), sorted(terms.YIELDS))
        self.assertEqual(why["yield_per_day"], "the staked alpha base S0 is not above 0 on these rows: sn1 S0 -12; sn2 S0 0")

    def test_the_files_null_a_or_base_gives_null_yields_with_the_files_reason(self):
        for key in ("validator_pending_rao", "stake_base_rao"):
            with self.subTest(key=key):
                doc = json.loads(json.dumps(GOOD))
                doc["per_netuid"]["1"][key] = None
                doc["null_reasons"] = {key: f"guard: {key} failed"}
                parts = rows(1, 2)
                why = terms.fill(parts, write(self.dir, doc))
                self.assertEqual(why, dict.fromkeys(terms.YIELDS, f"guard: {key} failed"))
                self.assertTrue(all(parts[1]["observed"][k] is None for k in terms.YIELDS))
                self.assertEqual(parts[2]["observed"]["yield_per_day"], 0.0)

    def test_no_file_leaves_the_keys_null_with_a_reason(self):
        parts = rows(1)
        why = terms.fill(parts, os.path.join(self.dir, "none.json"))
        self.assertEqual(sorted(why), sorted(terms.KEYS))
        self.assertTrue(all(v.startswith("the step wrote no emission-terms file") for v in why.values()))
        self.assertTrue(all(parts[1]["observed"][k] is None for k in terms.KEYS))

    def test_a_malformed_file_gives_no_value(self):
        bad_rao = json.loads(json.dumps(GOOD))
        bad_rao["per_netuid"]["1"]["tao_emission_rao"] = "12a"
        bad_parts = json.loads(json.dumps(GOOD))
        del bad_parts["per_netuid"]["1"]["etao_rao"]["gamma"]
        too_big = json.loads(json.dumps(GOOD))
        too_big["per_netuid"]["1"]["etao_rao"]["burn"] = str(1 << 64)
        bad_base = json.loads(json.dumps(GOOD))
        bad_base["per_netuid"]["1"]["stake_base_rao"] = "7.5"
        bad_a = json.loads(json.dumps(GOOD))
        bad_a["per_netuid"]["2"]["validator_pending_rao"] = "-1"
        no_a = json.loads(json.dumps(GOOD))
        del no_a["per_netuid"]["2"]["validator_pending_rao"]
        bad_bits = json.loads(json.dumps(GOOD))
        bad_bits["per_netuid"]["1"]["gate_bits"] = str(1 << 128)
        no_share = json.loads(json.dumps(GOOD))
        del no_share["per_netuid"]["1"]["emission_share_bits"]
        for doc in ("{not json", {"per_netuid": {}}, bad_rao, bad_parts, too_big, bad_base, bad_a, no_a, bad_bits, no_share):
            with self.subTest(doc=str(doc)[:40]):
                parts = rows(1, 2)
                why = terms.fill(parts, write(self.dir, doc))
                self.assertEqual(sorted(why), sorted(terms.KEYS))
                self.assertTrue(all(parts[n]["observed"][k] is None for n in (1, 2) for k in terms.KEYS))

    def test_the_files_own_nulls_keep_their_reasons_and_a_missing_row_is_named(self):
        doc = json.loads(json.dumps(GOOD))
        doc["per_netuid"]["2"]["etao_rao"] = None
        doc["null_reasons"] = {"etao_rao": "guard: the floored alpha_out is not SubnetAlphaOutEmission at B+1 on sn2"}
        parts = rows(1, 2, 3)
        why = terms.fill(parts, write(self.dir, doc))
        self.assertIsNone(parts[2]["observed"]["etao"])
        self.assertEqual(parts[2]["observed"]["tao_emission_rao"], "0")
        self.assertEqual(parts[1]["observed"]["etao"]["owner_rao"], "179995422")
        self.assertEqual(why["etao"], doc["null_reasons"]["etao_rao"])
        self.assertEqual(why["tao_emission"], "the step's emission-terms file has no row for this subnet")  # sn3

    def test_only_a_failure_counts_for_the_loops_warning(self):
        why = {"gate": "no gate factor on these rows: sn3 not in the emit set",
               "yield_per_day": "the staked alpha base S0 is not above 0 on these rows: sn2 S0 0",
               "tao_emission": "the step wrote no emission-terms file (FileNotFoundError)",
               "etao": "guard: the hook's etao part lines (owner_cut_i, ...) differ on these rows: sn2",
               "emission_share": "the share port panicked: x"}
        self.assertEqual(terms.failed_keys(why), ["emission_share", "etao", "tao_emission"])
        self.assertEqual(terms.failed_keys({}), [])


_STEPS = {}


def step(name):
    """(the step's terms file, its s3-step file, the candidate's sha12) on one golden seed, run once."""
    if name not in _STEPS:
        out = tempfile.mkdtemp(prefix=f"terms-{name}-", dir=os.environ.get("TMPDIR"))
        atexit.register(shutil.rmtree, out, True)
        seed = os.path.join(FIX, name, f"seed-{FIXTURES[name]}.json")
        # the seed's own spec, named as the node's (NATIVE_NODE_SPEC): the binary then takes a fixture
        # recorded before its runtime bump, as tests/golden.sh runs it
        env = dict(os.environ, NATIVE_NODE_SPEC=str(read_json(seed)["spec_version"]))
        p = subprocess.run([os.environ["LOOP_TEST_REAL_BIN"], "step", seed, name, out], capture_output=True,
                           stdin=subprocess.DEVNULL, timeout=300, env=env)
        assert p.returncode == 0, p.stderr.decode()[-500:]
        with open(os.path.join(out, f"s3-terms-{name}.json"), "rb") as f:
            data = f.read()
        with open(os.path.join(out, f"candidate-{name}.json"), "rb") as f:
            cand = hashlib.sha256(f.read()).hexdigest()[:12]
        meta = read_json(os.path.join(out, f"s3-step-{name}.json"))
        _STEPS[name] = (json.loads(data), hashlib.sha256(data).hexdigest()[:12], meta, cand)
    return _STEPS[name]


@needs_bin
class Step(unittest.TestCase):
    def test_every_guard_holds_on_every_golden_block_and_the_candidate_pins_hold(self):
        for name in FIXTURES:
            with self.subTest(name=name):
                doc, sha, meta, cand = step(name)
                k = EMIT_SET[name]
                self.assertEqual(cand, PINS[name])
                self.assertEqual(meta["terms_sha12"], sha)
                self.assertEqual((doc["block_b"], doc["block_b1"]), (FIXTURES[name], FIXTURES[name] + 1))
                self.assertEqual(doc["guards"]["hook_lines"], {"Running coinbase for block": "equal",
                                                               "Subnets to emit to": "equal",
                                                               "Subnet emissions": "equal"})
                aoe = doc["guards"]["alpha_out_emission"]
                self.assertEqual((aoe["checked"], aoe["equal"], aoe["differ"]), (k, k, []))
                parts = doc["guards"]["etao_parts"]
                self.assertEqual((parts["checked"], parts["equal"], parts["differ"]), (k, k, []))
                pva = doc["guards"]["pending_validator_alpha"]
                self.assertEqual((pva["checked"], pva["equal"], pva["differ"]), (k, k, []))
                self.assertEqual(doc["guards"]["emission_shares"], {"hook_line": "equal", "emissions": "equal"})
                # the only nulls: the gate of a row the hook gates no subnet
                self.assertEqual(list(doc["null_reasons"]), ["gate_bits"])
                self.assertTrue(doc["null_reasons"]["gate_bits"].startswith("no gate factor on these rows: "))
                gated = [n for n, r in doc["per_netuid"].items() if r["gate_bits"] is not None]
                self.assertTrue(all(int(n) in doc["emit_set"] for n in gated))
                self.assertTrue(all(r["emission_share_bits"] is not None for r in doc["per_netuid"].values()))
                shares = sum(int(r["emission_share_bits"]) for r in doc["per_netuid"].values())
                self.assertLess(abs(shares - 2**64), 2**64 // 10**9, shares)  # the shares sum to 1
                # a is at most the whole validator slot, and above 0 on some row; S0 is on every row
                for n, r in doc["per_netuid"].items():
                    self.assertLessEqual(int(r["validator_pending_rao"]), int(r["etao_rao"]["validator"]), n)
                    self.assertIsInstance(int(r["stake_base_rao"]), int)
                self.assertTrue(any(int(r["validator_pending_rao"]) > 0 for r in doc["per_netuid"].values()))
                # a row for every subnet of the seed but root; the k of the emit set are the ones
                # the hook pays, every other row is 0
                seed = read_json(os.path.join(FIX, name, f"seed-{FIXTURES[name]}.json"))
                self.assertEqual(sorted(map(int, doc["per_netuid"])), sorted(n for n in seed["netuids"] if n != 0))
                self.assertEqual(len(doc["emit_set"]), k)
                outside = {n: r for n, r in doc["per_netuid"].items() if int(n) not in doc["emit_set"]}
                self.assertEqual(len(outside), len(doc["per_netuid"]) - k)
                for n, r in outside.items():
                    self.assertEqual((r["in_emit_set"], r["tao_emission_rao"], set(r["etao_rao"].values()),
                                      r["validator_pending_rao"]), (False, "0", {"0"}, "0"), n)
                total = sum(int(r["tao_emission_rao"]) for r in doc["per_netuid"].values())
                self.assertTrue(0 < total <= int(doc["block_emission_rao"]), total)


# The 20 rows of the golden-2 block that the hook does not gate (a share of 0 before the gate). The
# Python program writes no gate key on them, and with main's gate presence (merged) neither do we: the
# gate keys must be absent on exactly these rows. The terms file itself has a null gate there.
GATELESS_G2 = (10, 23, 27, 47, 52, 69, 70, 72, 74, 78, 84, 87, 95, 100, 108, 115, 119, 126, 129, 130)


@needs_bin
class Gateless(unittest.TestCase):
    def test_the_20_rows_the_hook_does_not_gate_have_no_gate_keys(self):
        h = Harness(self, [fake_node.block_from_seed(golden_seed("golden2"))]).start()
        doc = read_json(h.at(0))
        rows = {int(k[2:]): v["observed"] for k, v in doc.items() if k.startswith("sn")}
        self.assertEqual(len(rows), 128)
        self.assertEqual(tuple(n for n, o in sorted(rows.items()) if "gate" not in o), GATELESS_G2)
        self.assertTrue(all(("gate" in o) == ("gate_bits" in o) for o in rows.values()))
        self.assertTrue(all(o["gate"] is not None for n, o in rows.items() if n not in GATELESS_G2))
        for n in GATELESS_G2:
            self.assertEqual((rows[n]["emission_share"], rows[n]["emission_share_bits"]), (0.0, "0"))


@needs_bin
@needs_p2
class PythonProgram(unittest.TestCase):
    def test_the_loop_gives_the_python_programs_terms_and_yields_on_the_golden2_block(self):
        with open(P2_FILE, "rb") as f:
            data = f.read()
        self.assertEqual(hashlib.sha256(data).hexdigest()[:12], P2_SHA12)
        p2 = json.loads(data)
        self.assertEqual(p2["block"], GOLDEN["golden2"])
        h = Harness(self, [fake_node.block_from_seed(golden_seed("golden2"))]).start()
        doc = read_json(h.at(0))
        ours = {k: v for k, v in doc.items() if k.startswith("sn")}
        theirs = {k: v for k, v in p2.items() if k.startswith("sn")}
        self.assertEqual(sorted(ours), sorted(theirs))
        # the Python program leaves gate and gate_bits out of a row the hook does not gate, and so do we
        gone = "absent"  # a key the row does not have
        differ = {name: {k: (ours[name]["observed"].get(k, gone), theirs[name]["observed"].get(k, gone)) for k in terms.KEYS
                         if ours[name]["observed"].get(k, gone) != theirs[name]["observed"].get(k, gone)}
                  for name in theirs}
        differ = {name: d for name, d in differ.items() if d}
        self.assertEqual(differ, {})
        nonzero = [name for name, row in theirs.items() if row["observed"]["tao_emission_rao"] != "0"]
        self.assertEqual((len(theirs), len(nonzero)), (128, 102))
        gated = [name for name, row in theirs.items() if "gate_bits" in row["observed"]]
        self.assertEqual(len(gated), 108)
        self.assertEqual(sorted(gated), sorted(name for name, row in ours.items() if "gate_bits" in row["observed"]))
        # the four yields: a number on all 128 rows (equal above), in the Python program's order
        self.assertEqual(sum(all(isinstance(row["observed"][k], float) for k in terms.YIELDS) for row in ours.values()), 128)
        self.assertEqual(list(ours["sn1"]["observed"]), [k for k in theirs["sn1"]["observed"] if k in ours["sn1"]["observed"]])
        nulls = doc["meta"]["native_null_reasons"]["observed"]
        self.assertEqual(sorted(k for k in terms.KEYS if k in nulls), [])


if __name__ == "__main__":
    unittest.main()
