"""Unit tests for tools/verify/verify.py on small synthetic files written to a temp dir.

The synthetic chain: seed block B = 1000, netuids 0-8, tempo 360, MaxEpochsPerBlock 2.
  0 root                        5 NetworkRegistrationAllowed false
  1, 8 plain emit-set subnets   6 NetworkRegistrationAllowed absent (allowed: in the emit set)
  2 drains at B+1 (its last     3 FirstEmissionBlockNumber not set
    epoch is tempo blocks old)  4 SubtokenEnabled false
  7 listed, NetworksAdded false (and its epoch is due: it must still not drain)
So the emit set is {1, 2, 6, 8} and the drained set {2}. Candidate and child carry distinct
non-zero values for every counter, except the pendings of the drained subnet (zero).

Run: python3 -I -B tests/test_verify.py (tests/run.sh runs it under unshare -rn).
"""
import ast
import contextlib
import io
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
VERIFY_PY = os.path.join(HERE, "..", "tools", "verify", "verify.py")
sys.path.insert(0, os.path.dirname(VERIFY_PY))
import verify  # noqa: E402

B = 1000
B1 = B + 1
SEED_HASH = "0x" + "ab" * 32
NETUIDS = list(range(9))
NOT_EMIT = [0, 3, 4, 5, 7]
DRAINED = 2
# The 13 counters with their value size in bytes and their phase: the expected rules, written
# out here rather than read from verify.py, so that a change to verify.py's table fails a test.
EXPECTED = [
    ("SubnetTaoInEmission", 8, "emission"),
    ("SubnetExcessTao", 8, "emission"),
    ("SubnetAlphaInEmission", 8, "emission"),
    ("SubnetAlphaOutEmission", 8, "emission"),
    ("SubnetProtocolAlpha", 8, "emission"),
    ("EmissionGateBar", 16, "gate"),
    ("PendingGammaEmission", 8, "pending"),
    ("PendingOwnerCut", 8, "pending"),
    ("PendingRootAlphaDivs", 8, "pending"),
    ("PendingServerEmission", 8, "pending"),
    ("PendingValidatorEmission", 8, "pending"),
    ("SubnetMovingPrice", 16, "price"),
    ("RootProp", 16, "root_prop"),
]
ITEMS = [item for item, _, _ in EXPECTED]
SIZE = {item: size for item, size, _ in EXPECTED}
PHASE = {item: phase for item, _, phase in EXPECTED}
PER_NETUID = [item for item in ITEMS if PHASE[item] != "gate"]
PAIR = "PAIR B=1000 4 of 4 subnets bit-equal on the 13 counters (emit set 4, drained 1)"


def le(x, size):
    return "0x" + x.to_bytes(size, "little").hex()


def key(item, n=None):
    return verify.sub_key(item, n)


def seed_rows(netuids=NETUIDS):
    """Per-netuid scheduler and emit-set inputs, as raw values (None = null in the seed)."""
    rows = {n: {"NetworksAdded": "0x01", "FirstEmissionBlockNumber": le(5, 8), "SubtokenEnabled": "0x01",
                "NetworkRegistrationAllowed": "0x01", "Tempo": le(360, 2), "PendingEpochAt": le(0, 8),
                "BlocksSinceLastStep": le(10, 8), "LastEpochBlock": le(B1 - 10, 8),
                "SubnetEpochConsensus": None} for n in netuids}
    rows[2]["LastEpochBlock"] = le(B1 - 360, 8)
    rows[3]["FirstEmissionBlockNumber"] = None
    rows[4]["SubtokenEnabled"] = "0x00"
    rows[5]["NetworkRegistrationAllowed"] = "0x00"
    rows[6]["NetworkRegistrationAllowed"] = None
    rows[7]["NetworksAdded"] = "0x00"
    rows[7]["LastEpochBlock"] = le(0, 8)
    return rows


def seed_doc(rows=None, max_epochs="0x02"):
    rows = seed_rows() if rows is None else rows
    kv = {key(item, n): v for n, r in rows.items() for item, v in r.items()}
    kv[key("MaxEpochsPerBlock")] = max_epochs
    return {"endpoint": "synthetic", "block": B, "hash": SEED_HASH, "parent": "0x" + "cd" * 32,
            "spec_version": 497, "netuids": sorted(rows), "kv": kv, "status": "OK"}


def counters(netuids=NETUIDS, drained=(DRAINED,)):
    kv = {}
    for idx, (item, size, phase) in enumerate(EXPECTED):
        if phase == "gate":
            kv[key(item)] = le(77, size)
            continue
        for n in netuids:
            v = 0 if (phase == "pending" and n in drained) else 1000 * (idx + 1) + n + 1
            kv[key(item, n)] = le(v, size)
    return kv


def counter_doc(kv, netuids=NETUIDS):
    return {"endpoint": "synthetic", "block": B1, "hash": None, "parent": SEED_HASH, "spec_version": 497,
            "netuids": list(netuids), "kv": kv, "status": "OK"}


def bump(hexval):
    """The same-size value plus one."""
    b = bytes.fromhex(hexval[2:])
    return le(int.from_bytes(b, "little") + 1, len(b))


def table(out):
    rows = {}
    for line in out.splitlines():
        t = line.split()
        if len(t) >= 7 and t[0] in ITEMS:
            rows[t[0]] = tuple(int(x) for x in t[2:7])
    return rows


def sets(out):
    m = re.search(r"not in it \[([0-9, ]*)\]; drained at B\+1 \[([0-9, ]*)\]", out)
    parse = lambda s: [int(x) for x in s.split(",") if x.strip()]  # noqa: E731
    return parse(m.group(1)), parse(m.group(2))


# Base table: (eligible, checked, equal, skipped, different) per phase.
BASE = {"emission": (9, 4, 4, 5, 0), "gate": (1, 1, 1, 0, 0), "pending": (9, 3, 3, 6, 0),
        "price": (9, 4, 4, 5, 0), "root_prop": (9, 3, 3, 6, 0)}


class Case(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="verify-test-")
        self.seed, self.cand, self.child = seed_doc(), counter_doc(counters()), counter_doc(counters())

    def tearDown(self):
        shutil.rmtree(self.tmp)

    def write(self, name, doc):
        path = os.path.join(self.tmp, name)
        data = doc if isinstance(doc, bytes) else (doc if isinstance(doc, str) else json.dumps(doc)).encode()
        with open(path, "wb") as f:
            f.write(data)
        return path

    def run_verify(self, seed=None, cand=None, child=None, spec=None):
        paths = [self.write(n, d) for n, d in (("seed.json", self.seed if seed is None else seed),
                                                ("candidate.json", self.cand if cand is None else cand),
                                                ("child.json", self.child if child is None else child))]
        opts = [] if spec is None else ["--spec", str(spec)]
        buf = io.StringIO()
        with contextlib.redirect_stdout(buf):
            rc = verify.main(["verify.py"] + opts + paths)
        return rc, buf.getvalue()

    def assert_bad(self, why, **files):
        rc, out = self.run_verify(**files)
        self.assertEqual(rc, 2, out)
        self.assertIn("BAD_INPUT", out)
        self.assertIn(why, out)
        return out


class Results(Case):
    def test_all_equal_gives_pair(self):
        rc, out = self.run_verify()
        self.assertEqual(rc, 0, out)
        self.assertEqual(out.splitlines()[-1], PAIR)
        self.assertEqual(table(out), {item: BASE[PHASE[item]] for item in ITEMS})
        self.assertEqual(sets(out), (NOT_EMIT, [DRAINED]))

    def test_one_changed_value_names_item_and_netuid(self):
        for item in ITEMS:
            with self.subTest(item=item):
                n = None if PHASE[item] == "gate" else 1
                child = counter_doc(counters())
                child["kv"][key(item, n)] = bump(child["kv"][key(item, n)])
                rc, out = self.run_verify(child=child)
                self.assertEqual(rc, 1, out)
                self.assertIn(f"DIFFERENT {item} netuid={'-' if n is None else n} ", out)
                last = out.splitlines()[-1]
                self.assertTrue(last.startswith(f"DIFF B=1000 {0 if n is None else 3} of 4 subnets"), last)
                self.assertIn(verify.name_of(item, n), last)
                self.assertEqual(table(out)[item][4], 1)

    def test_drained_rootprop_is_report_only(self):
        child = counter_doc(counters())
        child["kv"][key("RootProp", DRAINED)] = bump(child["kv"][key("RootProp", DRAINED)])
        rc, out = self.run_verify(child=child)
        self.assertEqual(rc, 0, out)
        self.assertEqual(out.splitlines()[-1], PAIR)
        self.assertRegex(out, r"REPORT_ONLY RootProp netuid=2 ours=\S+ bits .* chain=\S+ bits .*different; not counted")
        self.assertEqual(table(out)["RootProp"], BASE["root_prop"])
        self.assertRegex(out, r"\nRootProp .* report_only=1\n")

    def test_drained_subnet_other_counters_still_compared(self):
        for item in PER_NETUID:
            if PHASE[item] == "root_prop":
                continue
            with self.subTest(item=item):
                child = counter_doc(counters())
                child["kv"][key(item, DRAINED)] = bump(child["kv"][key(item, DRAINED)])
                rc, out = self.run_verify(child=child)
                self.assertEqual(rc, 1, out)
                self.assertIn(f"{item}[{DRAINED}]", out.splitlines()[-1])

    def test_rootprop_compared_where_not_drained(self):
        child = counter_doc(counters())
        child["kv"][key("RootProp", 8)] = bump(child["kv"][key("RootProp", 8)])
        rc, out = self.run_verify(child=child)
        self.assertEqual(rc, 1, out)
        self.assertIn("RootProp[8]", out.splitlines()[-1])

    def test_netuid_outside_emit_set_is_skipped(self):
        for n in NOT_EMIT:
            with self.subTest(netuid=n):
                child = counter_doc(counters())
                for item in PER_NETUID:
                    child["kv"][key(item, n)] = bump(child["kv"][key(item, n)])
                rc, out = self.run_verify(child=child)
                self.assertEqual(rc, 0, out)
                self.assertEqual(out.splitlines()[-1], PAIR)
                self.assertEqual(table(out), {item: BASE[PHASE[item]] for item in ITEMS})

    def test_registration_allowed_absent_means_allowed(self):
        child = counter_doc(counters())
        child["kv"][key("SubnetTaoInEmission", 6)] = bump(child["kv"][key("SubnetTaoInEmission", 6)])
        rc, out = self.run_verify(child=child)
        self.assertEqual(rc, 1, out)
        self.assertIn("SubnetTaoInEmission[6]", out.splitlines()[-1])

    def test_absent_or_zero_on_both_sides_is_skipped_never_a_match(self):
        cand, child = counter_doc(counters()), counter_doc(counters())
        cand["kv"][key("SubnetExcessTao", 1)] = None
        child["kv"][key("SubnetExcessTao", 1)] = le(0, 8)
        rc, out = self.run_verify(cand=cand, child=child)
        self.assertEqual(rc, 0, out)
        self.assertEqual(table(out)["SubnetExcessTao"], (9, 3, 3, 6, 0))
        child["kv"][key("SubnetExcessTao", 1)] = le(5, 8)  # absent against non-zero: a difference
        rc, out = self.run_verify(cand=cand, child=child)
        self.assertEqual(rc, 1, out)
        self.assertIn("DIFFERENT SubnetExcessTao netuid=1 ours=absent chain=5", out)

    def test_output_holds_no_storage_key(self):
        child = counter_doc(counters())
        child["kv"][key("PendingOwnerCut", 1)] = bump(child["kv"][key("PendingOwnerCut", 1)])
        for c in (None, child):
            _, out = self.run_verify(child=c)
            self.assertNotRegex(out, r"0x[0-9a-fA-F]{40,}")


class DrainedSet(Case):
    """The drained set follows drain_pending at B+1 (spec 497), derived from the seed alone."""

    def drained(self, rows, max_epochs="0x02", netuids=NETUIDS):
        cand = counter_doc(counters(netuids), netuids)
        rc, out = self.run_verify(seed=seed_doc(rows, max_epochs), cand=cand, child=cand)
        self.assertIn(rc, (0, 1), out)
        return sets(out)[1]

    def test_last_epoch_exactly_tempo_blocks_ago(self):
        rows = seed_rows()
        rows[1]["LastEpochBlock"] = le(B1 - 360, 8)
        self.assertEqual(self.drained(rows), [1, 2])
        rows[1]["LastEpochBlock"] = le(B1 - 359, 8)
        self.assertEqual(self.drained(rows), [2])

    def test_pending_epoch_at(self):
        rows = seed_rows()
        rows[1]["PendingEpochAt"] = le(B1, 8)
        self.assertEqual(self.drained(rows), [1, 2])
        rows[1]["PendingEpochAt"] = le(B1 + 1, 8)
        self.assertEqual(self.drained(rows), [2])

    def test_blocks_since_last_step_is_advanced_before_the_check(self):
        rows = seed_rows()
        rows[1]["BlocksSinceLastStep"] = le(360, 8)  # becomes 361 > tempo
        self.assertEqual(self.drained(rows), [1, 2])
        rows[1]["BlocksSinceLastStep"] = le(359, 8)  # becomes 360, not above tempo
        self.assertEqual(self.drained(rows), [2])
        rows[1]["BlocksSinceLastStep"] = le((1 << 64) - 1, 8)  # saturates, then capped at tempo + 1
        self.assertEqual(self.drained(rows), [1, 2])

    def test_tempo_zero_never_runs(self):
        rows = seed_rows()
        rows[2]["Tempo"] = le(0, 2)
        rows[2]["PendingEpochAt"] = le(B1, 8)
        self.assertEqual(self.drained(rows), [])

    def test_null_tempo_means_default(self):
        rows = seed_rows()
        rows[2]["Tempo"] = None  # default 360: still due
        self.assertEqual(self.drained(rows), [2])

    def test_per_block_cap_defers_in_storage_order(self):
        rows = seed_rows()
        for n in (1, 6, 8):
            rows[n]["LastEpochBlock"] = le(0, 8)
        self.assertEqual(self.drained(rows, max_epochs="0x01"), [1])
        self.assertEqual(self.drained(rows, max_epochs=None), [1, 2])  # default cap 2

    def test_due_null_subnet_takes_the_only_slot(self):
        rows = seed_rows()
        rows[1]["LastEpochBlock"] = le(0, 8)
        rows[8]["SubnetEpochConsensus"] = "0x01"
        self.assertEqual(self.drained(rows), [1, 2])  # Null but not due: no effect
        rows[8]["LastEpochBlock"] = le(0, 8)
        self.assertEqual(self.drained(rows), [8])

    def test_null_subnet_due_only_after_the_advance_keeps_storage_order(self):
        # epoch_schedule_for_block checks with the seed's BlocksSinceLastStep, before
        # drain_pending advances it: a Null subnet that is due only through the advance neither
        # takes the first slot nor lowers the cap.
        rows = seed_rows()
        rows[8]["SubnetEpochConsensus"] = "0x01"
        rows[8]["BlocksSinceLastStep"] = le(360, 8)  # = tempo: due only once advanced to 361
        self.assertEqual(self.drained(rows), [2, 8])
        rows[1]["LastEpochBlock"] = le(0, 8)
        self.assertEqual(self.drained(rows), [1, 2])  # 8 is deferred by the cap of 2

    def test_storage_order_is_little_endian_key_order(self):
        netuids = NETUIDS + [256]
        rows = seed_rows(netuids)
        rows[256]["LastEpochBlock"] = le(0, 8)
        self.assertEqual(self.drained(rows, max_epochs="0x01", netuids=netuids), [256])  # key 00 01 < 02 00

    def test_bad_consensus_value(self):
        rows = seed_rows()
        rows[1]["SubnetEpochConsensus"] = "0x02"
        self.assert_bad("SubnetEpochConsensus[1]", seed=seed_doc(rows))


class BadInputs(Case):
    def test_duplicate_header_key(self):
        text = json.dumps(self.child)[:-1] + ', "status": "OK"}'
        self.assert_bad("duplicate JSON key 'status'", child=text)

    def test_duplicate_kv_key_is_not_printed(self):
        k = key("RootProp", 1)
        text = json.dumps(self.cand).replace('"kv": {', f'"kv": {{"{k}": null, ', 1)
        out = self.assert_bad("duplicate JSON key (a storage key, not shown)", cand=text)
        self.assertNotIn(k[2:], out)

    def test_child_with_wrong_block(self):
        for block in (B1 + 1, B):
            with self.subTest(block=block):
                child = counter_doc(counters())
                child["block"] = block
                self.assert_bad(f"child: block {block} is not B+1 = {B1}", child=child)
        cand = counter_doc(counters())
        cand["block"] = B
        self.assert_bad("candidate: block", cand=cand)

    def test_nan_infinity_and_overflow(self):
        for token in ("NaN", "Infinity", "-Infinity", "1e999"):
            with self.subTest(token=token):
                text = json.dumps(self.child)[:-1] + f', "calls": {token}}}'
                self.assert_bad("child:", child=text)

    def test_byte_order_mark(self):
        self.assert_bad("byte order mark", seed=b"\xef\xbb\xbf" + json.dumps(self.seed).encode())

    def test_header_mismatch(self):
        cases = [("child", "parent", "0x" + "00" * 32, "parent is not the seed's block hash"),
                 ("candidate", "spec_version", 496, "spec_version 496 is not the seed's"),
                 ("child", "netuids", NETUIDS[:-1], "netuids differ"),
                 ("child", "status", "STOPPED: x", "status is not OK"),
                 ("seed", "spec_version", 496, "spec_version 497 is not the seed's 496")]
        for which, field, value, why in cases:
            with self.subTest(which=which, field=field):
                docs = {"seed": seed_doc(), "cand": counter_doc(counters()), "child": counter_doc(counters())}
                docs["cand" if which == "candidate" else which][field] = value
                self.assert_bad(why, **docs)
        child = counter_doc(counters())
        del child["parent"]
        self.assert_bad("missing header key 'parent'", child=child)

    def test_spec_comes_from_the_binary_or_the_seed(self):
        docs = {"seed": seed_doc(), "cand": counter_doc(counters()), "child": counter_doc(counters())}
        for d in docs.values():
            d["spec_version"] = 498
        # Without --spec the seed's own spec is the one checked: no spec is fixed in the script.
        rc, out = self.run_verify(**docs)
        self.assertEqual(rc, 0, out)
        self.assertIn("SETS from the seed (spec 498, from the seed)", out)
        self.assertIn("WARN spec 498: the emit and drain rules here were written from the runtime source at "
                      "spec 497; check them against the source of spec 498", out)
        rc, plain = self.run_verify()
        self.assertEqual(rc, 0, plain)
        self.assertNotIn("WARN", plain)
        self.assertEqual(out.splitlines()[-1], PAIR)
        # With --spec (the binary's runtime spec), the seed must be of that spec.
        rc, out = self.run_verify(spec=498, **docs)
        self.assertEqual(rc, 0, out)
        self.assertIn("SETS from the seed (spec 498, from the binary)", out)
        self.assert_bad("seed: spec_version 498; the binary's runtime is spec 497", spec=497, **docs)

    def test_missing_key(self):
        cand = counter_doc(counters())
        del cand["kv"][key("RootProp", 7)]  # outside the emit set still counts
        self.assert_bad("candidate: no key for RootProp[7]", cand=cand)
        child = counter_doc(counters())
        del child["kv"][key("EmissionGateBar")]
        self.assert_bad("child: no key for EmissionGateBar", child=child)
        seed = seed_doc()
        del seed["kv"][key("Tempo", 1)]
        self.assert_bad("seed: no key for SubtensorModule.Tempo[1]", seed=seed)

    def test_malformed_values(self):
        cand = counter_doc(counters())
        cand["kv"][key("SubnetAlphaInEmission", 1)] = "0x" + "01" * 7
        self.assert_bad("is 7 bytes, not 8", cand=cand)
        cand["kv"][key("SubnetAlphaInEmission", 1)] = "12"
        self.assert_bad("not 0x-hex or null", cand=cand)
        self.assert_bad("top level is not an object", child="[]")
        self.assert_bad("not valid JSON", child="{")


class Command(unittest.TestCase):
    """The script itself: exit codes through the interpreter, and its imports."""

    def test_exit_codes(self):
        tmp = tempfile.mkdtemp(prefix="verify-cli-")
        self.addCleanup(shutil.rmtree, tmp)
        child = counter_doc(counters())
        child["kv"][key("SubnetMovingPrice", 1)] = bump(child["kv"][key("SubnetMovingPrice", 1)])
        files = {"seed": seed_doc(), "same": counter_doc(counters()), "diff": child}
        paths = {}
        for name, doc in files.items():
            paths[name] = os.path.join(tmp, name + ".json")
            with open(paths[name], "w") as f:
                json.dump(doc, f)
        for cand, ch, want in (("same", "same", 0), ("same", "diff", 1), ("same", "seed", 2)):
            with self.subTest(child=ch):
                p = subprocess.run([sys.executable, "-I", "-B", VERIFY_PY, paths["seed"], paths[cand], paths[ch]],
                                   capture_output=True, text=True)
                self.assertEqual(p.returncode, want, p.stdout + p.stderr)
        p = subprocess.run([sys.executable, "-I", "-B", VERIFY_PY], capture_output=True, text=True)
        self.assertEqual(p.returncode, 2)
        for spec_args, want in ((["--spec", "497"], 0), (["--spec", "496"], 2), (["--spec", "x"], 2),
                                (["--spec"], 2)):
            with self.subTest(spec=spec_args):
                p = subprocess.run([sys.executable, "-I", "-B", VERIFY_PY, *spec_args, paths["seed"],
                                    paths["same"], paths["same"]], capture_output=True, text=True)
                self.assertEqual(p.returncode, want, p.stdout + p.stderr)

    def test_imports_hold_no_network_module(self):
        with open(VERIFY_PY) as f:
            tree = ast.parse(f.read())
        names = set()
        for node in ast.walk(tree):
            if isinstance(node, ast.Import):
                names.update(a.name.split(".")[0] for a in node.names)
            elif isinstance(node, ast.ImportFrom):
                names.add(node.module.split(".")[0])
        self.assertEqual(names, {"hashlib", "json", "math", "re", "sys"})

    def test_the_13_counters_in_order(self):
        self.assertEqual([item for item, _, _ in verify.GOLDEN], ITEMS)

    def test_storage_key_hash(self):
        self.assertEqual(verify.key_hex("System", "Account")[2:], verify.SYSTEM_ACCOUNT_PREFIX)
        self.assertEqual(verify.xxh64(b"", 0), 0xEF46DB3751D8E999)


if __name__ == "__main__":
    unittest.main()
