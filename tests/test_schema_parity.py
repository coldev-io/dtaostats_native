"""Key and value parity with the Python program's dtaostats.json (its writer at the commit the fixture names).

tests/fixtures/p2-keys.json holds the key names that program writes, read from its writer source by
tests/make_p2_keys.py, with the commit and the sha12 of that source. This file checks one output of the
block loop (the golden-2 fixture: two blocks, a simulation result carried) against it:
  - every row starts with today's 15 keys, in that program's order;
  - every row key and every meta key that program writes is here (but the two meta keys named in
    META_NOT_WRITTEN), the meta keys first and in its order, and every row's observed group has that
    program's observed keys, in its order; gate and gate_bits only on the rows that program gives them;
  - every null has a stated reason (meta.native_null_reasons, meta.model_pending, or a reason beside it);
  - the values this build computes equal that program's own golden-2 file, at the default choices and at
    the eight choices flipped (pinned below);
  - drain_note is on every row, that program's text on the Null-consensus rows and null on the others;
  - the top-level keys are that program's, in its order; block_emission and dereg_next are the two
    runtime API answers of the info post (the fake node gives 1 TAO a block and no subnet to prune, so
    dereg_next is null with that reason); the others equal that program's own code on the same seed.
Run: LOOP_TEST_REAL_BIN=<binary> unshare -rn python3 -I -B -m unittest discover -s tests -p test_schema_parity.py
"""
import hashlib
import json
import os
import unittest

from test_loop import (FIX, RAO, SIM_CMD, Harness, check_file, config, document, fake_node, golden_seed, legacy,
                       needs_bin, seeder, set_env, wait_for)

import terms  # noqa: E402  (tools/loop is on the path through test_loop)

with open(os.path.join(FIX, "p2-keys.json")) as _f:
    PY = json.load(_f)

DRAIN_NOTE_TEXT = "null consensus: if no UID holds stake, this drain goes to miners, not validators"
# The keys of that program's forecast meta (forecast/publish.py View.meta at the fixture commit), which its
# writer spreads into meta as **sim.meta(); the writer source alone does not list them.
SIM_META_KEYS = ("sim_s", "horizons", "sim_block", "sim_age_blocks", "sim_labels")
# That program's meta keys this build does not write.
META_NOT_WRITTEN = {
    "sim_labels": "the native simulation names no scenario labels",
    "settings": "the loop logs its settings in its start line; it does not copy them into each file",
}

# The Python program's top-level keys on the golden-2 seed, from its own code (the same run as below):
# the stored gate bar and rank, and its totals.
PYTHON_TOP = {"emission_gate_bar": 87896486709448646 / 2**64, "emission_gate_bar_bits": "87896486709448646",
              "emission_bar_rank": 48, "totals": {"tao_in_total": 1893244.973753916,
                                                  "root_sell_tao_observed_rao": "0", "root_sell_tao_per_block": None}}

# SubtensorModule.TaoInRefundDeploymentBlock at the golden-2 block, as the Python program's own site test
# records it. The fixture seed does not hold this item; the fake node serves it in the info post.
REFUND_BLOCK = 8_334_450
REGISTERED_AFTER_REFUND = 24  # rows of the golden-2 seed registered after that block

# The Python program's own golden-2 file (its golden test's run, main.run on its recorded node: dtaostats.json
# sha256 f82439ca9add..., reproduced byte for byte from a git archive of the fixture commit), and the same run
# with the eight choices flipped (FLIPPED; dtaostats.json sha256 e451bf39d891...). Pinned: the sha256 of the
# canonical JSON ({netuid: {"legacy": {...}, "observed": {...}}}, sorted keys, no spaces) of today's keys but
# yield_4wpct (14 a row) and the observed keys but the eleven this build leaves null (32 a row) on the 128
# rows: 5,888 values.
P2_GOLDEN2_SHA256 = "52c6eedb20807d0a0fbc6115db605df72330a8ce171e9287db05431b829c3075"
P2_FLIPPED_SHA256 = "458eac021a8953a5e0538e1df688d9904baae3b7ae715e55d123e34b4bf84853"
FLIPPED = {"ALPHA_OUT": "site", "ALPHA_HELD": "unburned", "ALPHA_BURNED": "counter", "ROOT_PROP": "stored",
           "BURN_PCT": "slot", "YIELD_BASE": "stake", "ROOT_SELL": "none", "MINER_SELL": "none"}
COMPARED_LEGACY = [k for k in PY["legacy_keys"] if k not in legacy.NULL_REASONS and k != "yield_4wpct"]
COMPARED_OBSERVED = [k for k in PY["observed_keys"] if k not in legacy.OBSERVED_NULL_REASONS]
# The rows that program writes without gate and gate_bits on golden 2 (no gate factor at H+1).
GATELESS = [10, 23, 27, 47, 52, 69, 70, 72, 74, 78, 84, 87, 95, 100, 108, 115, 119, 126, 129, 130]
NULL_CONSENSUS_ROWS = ["sn116", "sn120", "sn24", "sn37", "sn42", "sn58"]

_OUTPUT = {}


def served_seed():
    seed = golden_seed("golden2")
    refund = "0x" + REFUND_BLOCK.to_bytes(8, "little").hex()
    return dict(seed, kv={**seed["kv"], seeder.REFUND_BLOCK: refund})


def output(test):
    """The newest file of a two-block run on the golden-2 fixture with a simulation carried (made once)."""
    if "doc" not in _OUTPUT:
        set_env(test, FAKE_SIM_SLEEP="0.05")
        h = Harness(test, fake_node.chain_from_seed(served_seed(), 2), env={"SIM_CMD": SIM_CMD}).start()
        h.at(0)
        test.assertTrue(wait_for(lambda: h.loop.sims.poll() == "finished"))
        path = h.at(1)
        doc, data = check_file(test, path)
        _OUTPUT.update(doc=doc, data=data)
    return _OUTPUT["doc"]


def rows_of(doc):
    return {k: v for k, v in doc.items() if k.startswith("sn")}


def subset_sha256(doc):
    subset = {name[2:]: {"legacy": {k: row[k] for k in COMPARED_LEGACY},
                         "observed": {k: row["observed"][k] for k in COMPARED_OBSERVED}}
              for name, row in rows_of(doc).items()}
    return hashlib.sha256(json.dumps(subset, sort_keys=True, separators=(",", ":")).encode()).hexdigest()


def p2_meta_keys():
    """That program's meta keys in its order, its forecast's spread out, less the ones this build does not write."""
    keys = []
    for k in PY["meta_keys"]:
        keys += SIM_META_KEYS if k == "**sim.meta()" else [k]
    return [k for k in keys if k not in META_NOT_WRITTEN]


class Fixture(unittest.TestCase):
    def test_the_fixture_names_its_source(self):
        self.assertEqual(PY["source"], {"repository": "dtaostats_python", "commit": "8c40dc8c0c49",
                                        "file": "dtaostats/writer.py", "sha12": "4ea3c84576dc"})
        self.assertEqual(PY["row_keys"], PY["legacy_keys"] + ["observed", "drain_note"])
        self.assertEqual(tuple(PY["legacy_keys"]), legacy.LEGACY_KEYS)
        self.assertEqual(tuple(PY["observed_keys"]), legacy.OBSERVED_KEYS)
        self.assertEqual(document.DRAIN_NOTE, DRAIN_NOTE_TEXT)
        self.assertEqual(PY["meta_keys"].count("**sim.meta()"), 1)
        self.assertEqual(p2_meta_keys(), list(document.META_ORDER))

    def test_every_key_left_null_says_what_it_needs(self):
        self.assertEqual(PY["top_level_keys"], ["time", "block", *document.TOP_KEYS, "next", "meta"])
        self.assertEqual(legacy.NULL_REASONS, {})
        self.assertTrue(all(why.strip() for why in legacy.OBSERVED_NULL_REASONS.values()))
        self.assertTrue(all(why.strip() for why in META_NOT_WRITTEN.values()))
        self.assertTrue(document.NO_DEREG.strip())
        self.assertEqual((len(COMPARED_LEGACY), len(COMPARED_OBSERVED)), (14, 32))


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
            self.assertEqual(list(row)[15:17], ["observed", "drain_note"], name)
            gateless = int(name[2:]) in GATELESS
            self.assertEqual(list(row["observed"]),
                             [k for k in PY["observed_keys"] if not (gateless and k in legacy.GATE_KEYS)], name)
        expected = p2_meta_keys()
        self.assertEqual(list(doc["meta"])[:len(expected)], expected)

    def test_the_rows_without_a_gate_factor_are_the_python_programs(self):
        rows = rows_of(output(self))
        self.assertEqual(sorted(int(name[2:]) for name, row in rows.items() if "gate" not in row["observed"]),
                         GATELESS)
        self.assertEqual(sorted(document.gated(golden_seed("golden2")) & {int(n[2:]) for n in rows}),
                         sorted(int(n[2:]) for n in rows if int(n[2:]) not in GATELESS))
        for name, row in rows.items():
            self.assertEqual("gate" in row["observed"], "gate_bits" in row["observed"], name)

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
        # the step's emission terms fill three of them (tools/loop/terms.py)
        self.assertEqual(sorted(reasons["observed"]), sorted(set(legacy.OBSERVED_NULL_REASONS) - set(terms.KEYS)))
        self.assertEqual(reasons["rows"], {"drain_note": document.NO_DRAIN_NOTE})

    def test_the_values_equal_the_python_programs_golden_2_file(self):
        doc = output(self)
        self.assertEqual(subset_sha256(doc), P2_GOLDEN2_SHA256)
        self.assertEqual(doc["meta"]["choices"], legacy.DEFAULT_CHOICES)
        after = [name for name, row in rows_of(doc).items() if row["observed"]["registered_at"] > REFUND_BLOCK]
        self.assertEqual(len(after), REGISTERED_AFTER_REFUND)
        for name in after:  # the second regime: tao_in / (alpha_in + alpha_held), here from rounded inputs
            row = rows_of(doc)[name]
            self.assertAlmostEqual(row["liq_price"] * (row["alpha_in"] + row["alpha_held"]) / row["tao_in"], 1.0,
                                   places=12, msg=name)

    def test_with_the_eight_choices_flipped_the_values_equal_the_python_programs_file_made_the_same_way(self):
        h = Harness(self, fake_node.chain_from_seed(served_seed(), 1), env=FLIPPED).start()
        doc, _ = check_file(self, h.at(0))
        self.assertEqual(subset_sha256(doc), P2_FLIPPED_SHA256)
        self.assertEqual(doc["meta"]["choices"], FLIPPED)
        self.assertEqual(doc["meta"]["alpha_held_source"], document.ALPHA_HELD_SOURCE["unburned"])
        self.assertNotEqual(P2_FLIPPED_SHA256, P2_GOLDEN2_SHA256)

    def test_the_drain_note_is_on_every_row_with_the_python_programs_text_or_null(self):
        doc = output(self)
        noted = {name: row["drain_note"] for name, row in rows_of(doc).items() if row["drain_note"] is not None}
        self.assertEqual(sorted(noted), NULL_CONSENSUS_ROWS)
        self.assertEqual(set(noted.values()), {DRAIN_NOTE_TEXT})
        self.assertTrue(all("drain_note" in row for row in rows_of(doc).values()))

    def test_the_sell_scenario_is_the_shared_fixed_object_and_named_as_not_modelled(self):
        meta = output(self)["meta"]
        self.assertEqual(meta["sell_scenario"], {"yield_4wpct": "root_miner", "new_default": "none"})
        self.assertTrue({"sell_scenario", "yield_4wpct"} <= set(meta["model_pending"]))

    def test_the_top_level_keys_are_the_python_programs_in_its_order(self):
        doc = output(self)
        self.assertEqual([k for k in doc if not k.startswith("sn")], PY["top_level_keys"])
        self.assertEqual({k: doc[k] for k in PYTHON_TOP}, PYTHON_TOP)
        self.assertEqual((doc["block_emission"], doc["block_emission_rao"]),
                         (fake_node.FAKE_BLOCK_EMISSION / RAO, str(fake_node.FAKE_BLOCK_EMISSION)))
        self.assertEqual([k for k in PY["top_level_keys"] if doc[k] is None], ["dereg_next"])
        self.assertEqual(doc["meta"]["native_null_reasons"]["top"], {"dereg_next": document.NO_DEREG})
        self.assertIn("root_sell_tao_per_block", doc["meta"]["model_pending"])
        self.assertEqual(tuple(config.CHOICES), tuple(doc["meta"]["choices"]))


if __name__ == "__main__":
    unittest.main()
