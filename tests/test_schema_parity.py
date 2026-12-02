"""Key parity with the Python program's dtaostats.json (its writer at the commit the fixture names).

tests/fixtures/p2-keys.json holds the key names that program writes, read from its writer source by
tests/make_p2_keys.py, with the commit and the sha12 of that source. This file checks one output of the
block loop (the golden-2 fixture: two blocks, a simulation result carried) against it:
  - every row starts with today's 15 keys, in that program's order;
  - every row key and every meta key that program writes is here, the meta keys first and in its order,
    and every row's observed group has that program's observed keys, in its order;
  - every null has a stated reason (meta.native_null_reasons, meta.model_pending, or a reason beside it);
  - the values this build computes equal that program's own row code on the same seed (pinned below);
  - the keys both programs write with the same meaning are listed in SHARED_ROW_KEYS; drain_note is one
    of them, agreed for both programs with the same text, though the fixture commit does not write it yet;
  - the top-level keys are that program's, in its order; block_emission and dereg_next are the two
    runtime API answers of the info post (the fake node gives 1 TAO a block and no subnet to prune, so
    dereg_next is null with that reason); the others equal that program's own code on the same seed.
Run: LOOP_TEST_REAL_BIN=<binary> unshare -rn python3 -I -B -m unittest discover -s tests -p test_schema_parity.py
"""
import hashlib
import json
import os
import unittest

from test_loop import (FIX, RAO, SIM_CMD, Harness, check_file, document, fake_node, golden_seed, legacy,
                       needs_bin, seeder, set_env, wait_for)

import terms  # noqa: E402  (tools/loop is on the path through test_loop)

with open(os.path.join(FIX, "p2-keys.json")) as _f:
    PY = json.load(_f)

DRAIN_NOTE_TEXT = "null consensus: if no UID holds stake, this drain goes to miners, not validators"
# The row keys both programs write, with the same meaning. drain_note: agreed for both, the same key and text.
SHARED_ROW_KEYS = tuple(PY["legacy_keys"]) + ("observed", "drain_note")
SHARED_BY_AGREEMENT = {"drain_note": DRAIN_NOTE_TEXT}

# The Python program's top-level keys on the golden-2 seed, from its own code (the same run as below):
# the stored gate bar and rank, and its totals.
PYTHON_TOP = {"emission_gate_bar": 87896486709448646 / 2**64, "emission_gate_bar_bits": "87896486709448646",
              "emission_bar_rank": 48, "totals": {"tao_in_total": 1893244.973753916,
                                                  "root_sell_tao_observed_rao": "0", "root_sell_tao_per_block": None}}

# SubtensorModule.TaoInRefundDeploymentBlock at the golden-2 block, as the Python program's own site test
# records it. The fixture seed does not hold this item; the fake node serves it in the info post.
REFUND_BLOCK = 8_334_450
REGISTERED_AFTER_REFUND = 24  # rows of the golden-2 seed registered after that block

# The Python program's own row code (its writer's subnet_record at commit cf4d649, run read-only on the
# golden-2 seed values that its own storage decoder gives, with refund block REFUND_BLOCK and no emission
# terms, which change only the seven observed keys this build leaves null) gives these values for the 128
# rows: today's keys but yield_4wpct (14 a row) and the observed keys but the seven nulls (28 a row), 5,376
# values. Pinned as the sha256 of their canonical JSON ({netuid: {"legacy": {...}, "observed": {...}}},
# sorted keys, no spaces).
PYTHON_ROW_CODE_SHA256 = "5d64e67b81d8cdc35b637a839428a79ccadde4a693e9ce0dca9ef715daed97f1"
COMPARED_LEGACY = [k for k in PY["legacy_keys"] if k not in legacy.NULL_REASONS and k != "yield_4wpct"]
COMPARED_OBSERVED = [k for k in PY["observed_keys"] if k not in legacy.OBSERVED_NULL_REASONS]

_OUTPUT = {}


def output(test):
    """The newest file of a two-block run on the golden-2 fixture with a simulation carried (made once)."""
    if "doc" not in _OUTPUT:
        set_env(test, FAKE_SIM_SLEEP="0.05")
        seed = golden_seed("golden2")
        refund = "0x" + REFUND_BLOCK.to_bytes(8, "little").hex()
        served = dict(seed, kv={**seed["kv"], seeder.REFUND_BLOCK: refund})
        h = Harness(test, fake_node.chain_from_seed(served, 2), env={"SIM_CMD": SIM_CMD}).start()
        h.at(0)
        test.assertTrue(wait_for(lambda: h.loop.sims.poll() == "finished"))
        path = h.at(1)
        doc, data = check_file(test, path)
        _OUTPUT.update(doc=doc, data=data)
    return _OUTPUT["doc"]


def rows_of(doc):
    return {k: v for k, v in doc.items() if k.startswith("sn")}


class Fixture(unittest.TestCase):
    def test_the_fixture_names_its_source(self):
        self.assertEqual(PY["source"], {"repository": "dtaostats_python", "commit": "cf4d649",
                                        "file": "dtaostats/writer.py", "sha12": "c0e35d79d50d"})
        self.assertEqual(PY["row_keys"][:15], PY["legacy_keys"])
        self.assertEqual(tuple(PY["legacy_keys"]), legacy.LEGACY_KEYS)
        self.assertEqual(tuple(PY["observed_keys"]), legacy.OBSERVED_KEYS)
        self.assertEqual(document.DRAIN_NOTE, DRAIN_NOTE_TEXT)

    def test_every_key_left_null_says_what_it_needs(self):
        self.assertEqual(PY["top_level_keys"], ["time", "block", *document.TOP_KEYS, "next", "meta"])
        self.assertEqual(legacy.NULL_REASONS, {})
        self.assertTrue(all(why.strip() for why in legacy.OBSERVED_NULL_REASONS.values()))
        self.assertTrue(document.NO_DEREG.strip())
        self.assertEqual((len(COMPARED_LEGACY), len(COMPARED_OBSERVED)), (14, 28))


@needs_bin
class Parity(unittest.TestCase):
    def test_every_row_starts_with_todays_15_keys_in_order(self):
        rows = rows_of(output(self))
        self.assertEqual(len(rows), 128)
        for name, row in rows.items():
            self.assertEqual(list(row)[:15], PY["legacy_keys"], name)

    def test_every_row_key_meta_key_and_observed_key_of_the_python_program_is_written(self):
        doc = output(self)
        for name, row in rows_of(doc).items():
            self.assertEqual([k for k in PY["row_keys"] if k not in row], [], name)
            self.assertEqual(list(row["observed"]), list(terms.observed_order(PY["observed_keys"])), name)
        meta = list(doc["meta"])
        self.assertEqual(meta[:len(PY["meta_keys"])], PY["meta_keys"])

    def test_every_null_has_a_stated_reason(self):
        doc = output(self)
        meta = doc["meta"]
        reasons = meta["native_null_reasons"]
        self.assertEqual([k for k, v in meta.items() if v is None and k not in reasons["meta"]], [])

        def nulls(obj, path):
            if isinstance(obj, dict):
                has_reason = isinstance(obj.get("reason"), str)
                for k, v in obj.items():
                    if v is None and not has_reason:
                        yield path + (k,)
                    yield from nulls(v, path + (k,))
            elif isinstance(obj, list):
                for i, v in enumerate(obj):
                    yield from nulls(v, path + (i,))

        for name, row in rows_of(doc).items():
            for where in nulls(row, ()):
                key = where[-1]
                ok = ((len(where) == 1 and (key in reasons["rows"] or key in meta["model_pending"]))
                      or (where[:1] == ("observed",) and len(where) == 2 and key in reasons["observed"]))
                self.assertTrue(ok, f"{name}.{'.'.join(map(str, where))} is null without a reason")
        # the step's emission terms fill all of them (tools/loop/terms.py); gate and gate_bits stay null, with
        # the reason, on a row the hook does not gate
        self.assertEqual(sorted(set(reasons["observed"]) - {"gate", "gate_bits"}),
                         sorted(set(legacy.OBSERVED_NULL_REASONS) - set(terms.KEYS)))
        self.assertTrue(all(reasons["observed"][k].startswith("no gate factor")
                            for k in {"gate", "gate_bits"} & set(reasons["observed"])))

    def test_the_values_equal_the_python_row_code_on_the_same_seed(self):
        doc = output(self)
        subset = {name[2:]: {"legacy": {k: row[k] for k in COMPARED_LEGACY},
                             "observed": {k: row["observed"][k] for k in COMPARED_OBSERVED}}
                  for name, row in rows_of(doc).items()}
        canonical = json.dumps(subset, sort_keys=True, separators=(",", ":")).encode()
        self.assertEqual(hashlib.sha256(canonical).hexdigest(), PYTHON_ROW_CODE_SHA256)
        after = [name for name, row in rows_of(doc).items() if row["observed"]["registered_at"] > REFUND_BLOCK]
        self.assertEqual(len(after), REGISTERED_AFTER_REFUND)
        for name in after:  # the second regime: tao_in / (alpha_in + alpha_held), here from rounded inputs
            row = rows_of(doc)[name]
            self.assertAlmostEqual(row["liq_price"] * (row["alpha_in"] + row["alpha_held"]) / row["tao_in"], 1.0,
                                   places=12, msg=name)

    def test_the_shared_keys_have_the_same_names_and_the_agreed_text(self):
        doc = output(self)
        for key in SHARED_ROW_KEYS:
            self.assertTrue(key in PY["row_keys"] or key in SHARED_BY_AGREEMENT, key)
        noted = {name: row["drain_note"] for name, row in rows_of(doc).items() if "drain_note" in row}
        self.assertEqual(sorted(noted), ["sn116", "sn120", "sn24", "sn37", "sn42", "sn58"])
        self.assertEqual(set(noted.values()), {SHARED_BY_AGREEMENT["drain_note"]})

    def test_the_top_level_keys_are_the_python_programs_in_its_order(self):
        doc = output(self)
        self.assertEqual([k for k in doc if not k.startswith("sn")], PY["top_level_keys"])
        self.assertEqual({k: doc[k] for k in PYTHON_TOP}, PYTHON_TOP)
        self.assertEqual((doc["block_emission"], doc["block_emission_rao"]),
                         (fake_node.FAKE_BLOCK_EMISSION / RAO, str(fake_node.FAKE_BLOCK_EMISSION)))
        self.assertEqual([k for k in PY["top_level_keys"] if doc[k] is None], ["dereg_next"])
        self.assertEqual(doc["meta"]["native_null_reasons"]["top"], {"dereg_next": document.NO_DEREG})
        self.assertIn("root_sell_tao_per_block", doc["meta"]["model_pending"])


if __name__ == "__main__":
    unittest.main()
