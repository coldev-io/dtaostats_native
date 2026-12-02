"""Offline tests of the subtensor bump tools (tools/bump.sh and tools/bump/).

  - manifest.py rewrites a synthetic Cargo.toml against a synthetic subtensor Cargo.toml with other
    revisions and other [patch] tables, and gives the expected file byte for byte;
  - decls.py re-derives the storage decls from a synthetic source tree and names an item whose
    hasher changed; tools/bump.sh stops at that step and names it too (its container steps run a
    stand-in for docker, so no image, cargo or network is used);
  - record-golden.sh has no default node, its --plan reaches no node, and with a stand-in
    recorder, binary and checker it records, seals, replays, checks and pins in that order.
Nothing here opens a socket. tests/run.sh runs this file under unshare -rn (a new network
namespace with no route), so a mistake could not reach a node either.

Run: python3 -I -B tests/test_bump.py
"""
import hashlib
import json
import os
import shutil
import stat
import subprocess
import sys
import tempfile
import textwrap
import unittest

REPO = os.path.abspath(os.path.join(os.path.dirname(os.path.abspath(__file__)), ".."))
BUMP = os.path.join(REPO, "tools", "bump")
ST = "https://github.com/opentensor/subtensor"
SDK = "https://github.com/RaoFoundation/polkadot-sdk.git"
OLD = "1" * 40
NEW = "2" * 40
SDK_OLD = "a" * 40
SDK_NEW = "b" * 40


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, **kw)


def write(path, text, mode=None):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w", encoding="utf-8") as f:
        f.write(text)
    if mode is not None:
        os.chmod(path, mode)


OURS = textwrap.dedent(f"""\
    # Our crate, with comments that must stay.
    [package]
    name = "demo-replay"
    version = "0.0.1"
    edition = "2024"

    [dependencies]
    node-subtensor-runtime = {{ git = "{ST}", rev = "{OLD}", default-features = false, features = ["std"] }}
    frame-support = {{ git = "{SDK}", rev = "{SDK_OLD}", default-features = false }}
    # sp-externalities is not in subtensor's list: it follows frame-support's source.
    sp-externalities = {{ git = "{SDK}", rev = "{SDK_OLD}" }}
    substrate-fixed = {{ git = "https://github.com/encointer/substrate-fixed.git", tag = "v0.6.0" }}
    hex = {{ version = "0.4.3", default-features = false }}

    [workspace]

    # ---- subtensor/Cargo.toml (rev {OLD[:8]}) [patch] entries that our graph uses ----
    # subtensor patches w3f-bls with a path crate in its vendor/; here it comes from
    # subtensor's own repo at the same rev.
    [patch.crates-io]
    w3f-bls = {{ git = "{ST}", rev = "{OLD}" }}

    # A note of ours about this table, kept as it is.
    [patch."https://github.com/opentensor/polkadot-sdk"]
    sp-core = {{ git = "{SDK}", rev = "{SDK_OLD}" }}
    """)

UPSTREAM = textwrap.dedent(f"""\
    [workspace]
    members = ["runtime"]

    [workspace.dependencies]
    node-subtensor-runtime = {{ path = "runtime", default-features = false }}
    frame-support = {{ git = "{SDK}", rev = "{SDK_NEW}", default-features = false }}
    substrate-fixed = {{ git = "https://github.com/encointer/substrate-fixed.git", tag = "v0.7.0", default-features = false }}
    hex = {{ version = "0.4", default-features = false }}

    [patch.crates-io]
    evm-gasometer = {{ path = "vendor/evm-gasometer" }}
    w3f-bls = {{ path = "vendor/w3f-bls" }}
    zstd-sys = {{ git = "https://github.com/gztensor/zstd-sys" }}
    dup-one = {{ path = "vendor/dup/one", package = "dup" }}
    dup-two = {{ path = "vendor/dup/two", package = "dup" }}

    [patch."https://github.com/RaoFoundation/polkadot-sdk.git"]
    sc-informant = {{ path = "vendor/sc-informant" }}

    [patch."https://github.com/opentensor/polkadot-sdk"]
    sp-core = {{ git = "{SDK}", rev = "{SDK_NEW}" }}
    sc-network = {{ git = "{SDK}", rev = "{SDK_NEW}" }}

    [patch."https://github.com/example/new-fork"]
    foo = {{ git = "https://github.com/example/foo", branch = "main" }}
    """)

VENDOR = {"vendor/evm-gasometer": "0.43.0", "vendor/w3f-bls": "0.1.3", "vendor/dup/one": "1.0.0",
          "vendor/dup/two": "2.0.0", "vendor/sc-informant": "0.50.0"}


def unused_lock(entries):
    out = 'version = 4\n\n[[package]]\nname = "demo-replay"\nversion = "0.0.1"\n'
    for name, version, source in entries:
        out += f'\n[[patch.unused]]\nname = "{name}"\nversion = "{version}"\nsource = "{source}"\n'
    return out


EXPECTED = textwrap.dedent(f"""\
    # Our crate, with comments that must stay.
    [package]
    name = "demo-replay"
    version = "0.0.1"
    edition = "2024"

    [dependencies]
    node-subtensor-runtime = {{ git = "{ST}", rev = "{NEW}", default-features = false, features = ["std"] }}
    frame-support = {{ git = "{SDK}", rev = "{SDK_NEW}", default-features = false }}
    # sp-externalities is not in subtensor's list: it follows frame-support's source.
    sp-externalities = {{ git = "{SDK}", rev = "{SDK_NEW}" }}
    substrate-fixed = {{ git = "https://github.com/encointer/substrate-fixed.git", tag = "v0.7.0" }}
    hex = {{ version = "0.4.3", default-features = false }}

    [workspace]

    # ---- subtensor/Cargo.toml (rev {NEW[:8]}) [patch] entries that our graph uses ----
    # subtensor patches evm-gasometer and w3f-bls with path crates in its vendor/; here both come
    # from subtensor's own repo at the same rev.
    [patch.crates-io]
    evm-gasometer = {{ git = "{ST}", rev = "{NEW}" }}
    w3f-bls = {{ git = "{ST}", rev = "{NEW}" }}
    zstd-sys = {{ git = "https://github.com/gztensor/zstd-sys" }}

    # A note of ours about this table, kept as it is.
    [patch."https://github.com/opentensor/polkadot-sdk"]
    sp-core = {{ git = "{SDK}", rev = "{SDK_NEW}" }}

    [patch."https://github.com/example/new-fork"]
    foo = {{ git = "https://github.com/example/foo", branch = "main" }}
    """)


class ManifestRewrite(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="test-bump-manifest.")
        self.addCleanup(shutil.rmtree, self.tmp)
        write(os.path.join(self.tmp, "ours.toml"), OURS)
        write(os.path.join(self.tmp, "up.toml"), UPSTREAM)
        for path, version in VENDOR.items():
            write(os.path.join(self.tmp, "vendor", path, "Cargo.toml"),
                  f'[package]\nname = "x"\nversion = "{version}"\n')

    def manifest(self, *args):
        return run([sys.executable, "-I", "-B", os.path.join(BUMP, "manifest.py"), *args])

    def common(self, out):
        return ["--ours", os.path.join(self.tmp, "ours.toml"), "--upstream", os.path.join(self.tmp, "up.toml"),
                "--sha", NEW, "--vendor", os.path.join(self.tmp, "vendor"), "--out", os.path.join(self.tmp, out)]

    def read(self, name):
        with open(os.path.join(self.tmp, name), encoding="utf-8") as f:
            return f.read()

    def test_trial_lists_every_patch_entry_and_pins_same_named_path_crates(self):
        r = self.manifest("trial", *self.common("trial.toml"))
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        trial = self.read("trial.toml")
        for key in ("evm-gasometer", "w3f-bls", "zstd-sys", "dup-one", "dup-two", "sc-informant",
                    "sp-core", "sc-network", "foo"):
            self.assertIn(f"\n{key} = ", trial)
        self.assertIn(f'dup-one = {{ git = "{ST}", rev = "{NEW}", package = "dup", version = "=1.0.0" }}', trial)
        self.assertIn(f'dup-two = {{ git = "{ST}", rev = "{NEW}", package = "dup", version = "=2.0.0" }}', trial)
        self.assertIn('[patch."https://github.com/RaoFoundation/polkadot-sdk.git"]', trial)
        self.assertIn("PATCH tables=4 entries=9 kept=9 left_out=0 path_entries_to_git=5", r.stdout)

    def test_final_gives_the_expected_file(self):
        write(os.path.join(self.tmp, "trial.lock"), unused_lock([
            ("dup", "1.0.0", f"git+{ST}?rev={NEW}#{NEW}"),
            ("dup", "2.0.0", f"git+{ST}?rev={NEW}#{NEW}"),
            ("sc-informant", "0.50.0", f"git+{ST}?rev={NEW}#{NEW}"),
            ("sc-network", "0.51.1", f"git+{SDK}?rev={SDK_NEW}#{SDK_NEW}"),
        ]))
        r = self.manifest("final", *self.common("final.toml"), "--unused-from", os.path.join(self.tmp, "trial.lock"))
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertEqual(self.read("final.toml"), EXPECTED)
        self.assertIn("PATCH tables=4 entries=9 kept=5 left_out=4 path_entries_to_git=5", r.stdout)
        self.assertIn("hex 0.4.3 (subtensor: 0.4)", r.stdout)
        self.assertIn(f"DEP sp-externalities {SDK} rev {SDK_NEW}", r.stdout)

    def test_final_twice_is_stable(self):
        """The result, used as our manifest again at the same revision, comes back unchanged."""
        write(os.path.join(self.tmp, "trial.lock"), unused_lock([
            ("dup", "1.0.0", f"git+{ST}?rev={NEW}#{NEW}"), ("dup", "2.0.0", f"git+{ST}?rev={NEW}#{NEW}"),
            ("sc-informant", "0.50.0", f"git+{ST}?rev={NEW}#{NEW}"),
            ("sc-network", "0.51.1", f"git+{SDK}?rev={SDK_NEW}#{SDK_NEW}")]))
        write(os.path.join(self.tmp, "ours.toml"), EXPECTED)
        r = self.manifest("final", *self.common("again.toml"), "--unused-from", os.path.join(self.tmp, "trial.lock"))
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertEqual(self.read("again.toml"), EXPECTED)

    def test_a_subtensor_crate_that_is_gone_stops_the_rewrite(self):
        write(os.path.join(self.tmp, "up.toml"), UPSTREAM.replace(
            'node-subtensor-runtime = { path = "runtime", default-features = false }\n', ""))
        r = self.manifest("trial", *self.common("trial.toml"))
        self.assertEqual(r.returncode, 1)
        self.assertIn("MANIFEST STOP our dependency node-subtensor-runtime is not a crate of subtensor's "
                      "workspace", r.stdout)
        self.assertFalse(os.path.exists(os.path.join(self.tmp, "trial.toml")))

    def test_unused_and_lockdiff(self):
        write(os.path.join(self.tmp, "a.lock"), unused_lock([("sc-network", "0.51.1", f"git+{SDK}?rev={SDK_NEW}#x")]))
        r = self.manifest("unused", os.path.join(self.tmp, "a.lock"))
        self.assertEqual(r.returncode, 1)
        self.assertIn("UNUSED_COUNT 1", r.stdout)
        write(os.path.join(self.tmp, "b.lock"), unused_lock([]) + '\n[[package]]\nname = "x"\nversion = "1.0.0"\n')
        r = self.manifest("lockdiff", os.path.join(self.tmp, "a.lock"), os.path.join(self.tmp, "b.lock"))
        self.assertIn("LOCKDIFF old=1 new=2 kept=1 added=1 removed=0", r.stdout)


RUNTIME_RS = textwrap.dedent("""\
    pub const VERSION: RuntimeVersion = RuntimeVersion {
        spec_name: Cow::Borrowed("node-subtensor"),
        spec_version: 498,
    };
    construct_runtime!(
        pub struct Runtime {
            System: frame_system = 0,
            Balances: pallet_balances = 5,
            SubtensorModule: pallet_subtensor = 7,
            Swap: pallet_subtensor_swap = 28,
            MevShield: pallet_shield = 30,
            AlphaAssets: pallet_alpha_assets = 31,
        }
    );
    """)

SUBTENSOR_RS = textwrap.dedent("""\
    #[frame_support::pallet]
    pub mod pallet {
        /// MAP ( netuid ) --> foo
        #[pallet::storage]
        pub type Foo<T: Config> = StorageMap<_, HASHER, NetUid, u64, ValueQuery>;
        #[pallet::storage]
        pub type Bar<T> = StorageValue<_, u64, ValueQuery>;
        #[pallet::storage]
        pub type Baz<T: Config> =
            StorageDoubleMap<_, Identity, NetUid, Blake2_128Concat, u16, u64, ValueQuery>;
    }
    """)

ALIAS_RS = textwrap.dedent("""\
    #[storage_alias]
    pub type Bar<T: Config> = StorageMap<Pallet<T>, Identity, u16, u64>;
    """)

SHIELD_RS = textwrap.dedent("""\
    #[pallet::storage]
    pub type PendingX<T: Config> =
        CountedStorageMap<_, Identity, u32, u8, OptionQuery>;
    """)

ITEMS = textwrap.dedent("""\
    # Storage items (a synthetic list). '#' starts a comment.
    SubtensorModule Foo MAP Identity NetUid pallets/subtensor/src/lib.rs
    SubtensorModule Bar VALUE - - pallets/subtensor/src/lib.rs:7
    SubtensorModule Baz DMAP Identity,Blake2_128Concat NetUid,u16 pallets/subtensor/src/lib.rs
    MevShield CounterForPendingX VALUE - - pallets/shield/src/lib.rs:2
    System Number VALUE - - polkadot-sdk/frame/system
    Balances TotalIssuance SKIP
    """)


def make_tree(root, hasher):
    write(os.path.join(root, "runtime/src/lib.rs"), RUNTIME_RS)
    write(os.path.join(root, "pallets/subtensor/src/lib.rs"), SUBTENSOR_RS.replace("HASHER", hasher))
    write(os.path.join(root, "pallets/subtensor/src/migrations/old.rs"), ALIAS_RS)
    write(os.path.join(root, "pallets/subtensor/src/tests/mock.rs"),
          "pub type Foo<T> = StorageValue<_, u64, ValueQuery>;\n")
    write(os.path.join(root, "pallets/shield/src/lib.rs"), SHIELD_RS)
    for p in ("pallets/swap/src/lib.rs", "pallets/alpha-assets/src/lib.rs"):
        write(os.path.join(root, p), "// no storage read here\n")


class DeclsRederive(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="test-bump-decls.")
        self.addCleanup(shutil.rmtree, self.tmp)
        write(os.path.join(self.tmp, "items.txt"), ITEMS)

    def decls(self):
        return run([sys.executable, "-I", "-B", os.path.join(BUMP, "decls.py"), "--tree",
                    os.path.join(self.tmp, "tree"), "--out-dir", os.path.join(self.tmp, "out"), "items.txt"],
                   cwd=self.tmp)

    def test_unchanged_tree_rederives_the_same_file(self):
        make_tree(os.path.join(self.tmp, "tree"), "Identity")
        r = self.decls()
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertIn("DECLS_FILE items.txt", r.stdout)
        self.assertIn("byte-equal", r.stdout)
        self.assertIn("DECLS_SUMMARY files=1 unchanged=4 moved=0 kept_outside_subtensor=2 problems=0", r.stdout)

    def test_a_changed_hasher_is_named_and_fails(self):
        make_tree(os.path.join(self.tmp, "tree"), "Twox64Concat")
        r = self.decls()
        self.assertEqual(r.returncode, 1, r.stdout + r.stderr)
        self.assertIn("DECLS CHANGED SubtensorModule.Foo (items.txt): MAP Identity NetUid -> MAP "
                      "Twox64Concat NetUid at pallets/subtensor/src/lib.rs:5.", r.stdout)
        self.assertIn("problems=1", r.stdout)

    def test_a_gone_item_and_a_renamed_pallet_are_named(self):
        make_tree(os.path.join(self.tmp, "tree"), "Identity")
        write(os.path.join(self.tmp, "items.txt"), ITEMS + "SubtensorModule Gone VALUE - - x\nScheduler Agenda MAP Twox64Concat BlockNext y\n")
        r = self.decls()
        self.assertEqual(r.returncode, 1)
        self.assertIn("DECLS GONE SubtensorModule.Gone", r.stdout)
        self.assertIn("DECLS PALLET_GONE Scheduler.Agenda", r.stdout)

    def test_a_moved_declaration_is_reported_but_passes(self):
        make_tree(os.path.join(self.tmp, "tree"), "Identity")
        p = os.path.join(self.tmp, "tree/pallets/subtensor/src/lib.rs")
        with open(p, encoding="utf-8") as f:
            text = f.read()
        write(p, "// one more line\n" + text)
        r = self.decls()
        self.assertEqual(r.returncode, 0, r.stdout)
        self.assertIn("DECLS MOVED SubtensorModule.Bar (items.txt): pallets/subtensor/src/lib.rs:7 -> "
                      "pallets/subtensor/src/lib.rs:8", r.stdout)


FAKE_DOCKER = """#!/bin/sh
# Stands in for docker: records its arguments; `cargo fetch` and the rest change nothing.
echo "$*" >> "$FAKE_DOCKER_LOG"
exit 0
"""


class BumpStopsOnChangedDecls(unittest.TestCase):
    """tools/bump.sh on a synthetic subtensor commit whose Foo changed its hasher."""

    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="test-bump-run.")
        self.addCleanup(shutil.rmtree, self.tmp)

    def git(self, cwd, *args):
        r = run(["git", "-c", "user.name=test", "-c", "user.email=test@localhost", "-c", "init.defaultBranch=main",
                 "-c", "commit.gpgsign=false", *args], cwd=cwd)
        self.assertEqual(r.returncode, 0, r.stderr)
        return r.stdout.strip()

    def test_bump_stops_at_the_decls_step_and_names_the_item(self):
        st = os.path.join(self.tmp, "subtensor")
        make_tree(st, "Twox64Concat")
        write(os.path.join(st, "Cargo.toml"), UPSTREAM)
        write(os.path.join(st, "Cargo.lock"), unused_lock([]))
        for path, version in VENDOR.items():
            write(os.path.join(st, path, "Cargo.toml"), f'[package]\nname = "x"\nversion = "{version}"\n')
        self.git(st, "init", "-q")
        self.git(st, "add", "-A")
        self.git(st, "commit", "-q", "-m", "synthetic release")
        sha = self.git(st, "rev-parse", "HEAD")

        repo = os.path.join(self.tmp, "repo")
        write(os.path.join(repo, "Cargo.toml"), OURS)
        write(os.path.join(repo, "Cargo.lock"), unused_lock([]))
        os.makedirs(os.path.join(repo, "tools/bump"))
        shutil.copy(os.path.join(REPO, "tools/bump.sh"), os.path.join(repo, "tools/bump.sh"))
        for f in ("manifest.py", "decls.py"):
            shutil.copy(os.path.join(BUMP, f), os.path.join(repo, "tools/bump", f))
        write(os.path.join(repo, "tools/fixture/seed-items.txt"), ITEMS)
        write(os.path.join(repo, "tools/fixture/counter-items.txt"), ITEMS)
        write(os.path.join(repo, "tests/fixtures/g1/decls.txt"), ITEMS)
        write(os.path.join(repo, "tests/fixtures/g1/decls-counters.txt"), ITEMS)
        write(os.path.join(repo, "tests/fixtures/g1/seed-1.json"), json.dumps({"spec_version": 497}))
        docker = os.path.join(self.tmp, "fake-docker")
        write(docker, FAKE_DOCKER, 0o755)
        cargo_home = os.path.join(self.tmp, "cargo-home")
        os.makedirs(cargo_home)
        env = dict(os.environ, BUMP_DOCKER=docker, BUMP_CARGO_HOME=cargo_home,
                   FAKE_DOCKER_LOG=os.path.join(self.tmp, "docker.log"))
        env.pop("BUMP_LOCK", None)
        r = run(["bash", os.path.join(repo, "tools/bump.sh"), sha, "--src", st, "--offline"], env=env)
        out = r.stdout + r.stderr
        self.assertEqual(r.returncode, 1, out)
        for step in "abc":
            self.assertIn(f"STEP {step} ok", out)
        self.assertIn("DECLS CHANGED SubtensorModule.Foo", out)
        self.assertIn("BUMP STOP at step d: storage declarations changed", out)
        self.assertNotIn("STEP d ok", out)
        with open(os.path.join(self.tmp, "docker.log")) as f:
            calls = f.read().splitlines()
        self.assertEqual(len(calls), 2, calls)
        for c in calls:
            self.assertIn("--network none", c)
            self.assertIn("/cargo:ro", c)
            self.assertTrue(c.endswith("cargo fetch"), c)
        with open(os.path.join(repo, "Cargo.toml"), encoding="utf-8") as f:
            self.assertIn(f'rev = "{sha}"', f.read())


FAKE_RECORDER = """#!/usr/bin/env python3
# Stands in for tools/fixture/record_seed.py: no network; writes a small recording.
import json, os, sys
a = sys.argv[1:]
with open(os.environ["FAKE_LOG"], "a") as f:
    f.write(" ".join(a) + "\\n")
if "--plan" in a:
    print("PLAN fake"); sys.exit(0)
out, block = a[a.index("--out") + 1], int(a[a.index("--block") + 1])
with open(out, "w") as f:
    json.dump({"block": block, "spec_version": 498, "status": "OK", "kv": {}}, f)
if "--seal" in a:
    os.chmod(out, 0)
print(f"FIXTURE OK block={block}")
"""

FAKE_BIN = """#!/bin/sh
# Stands in for the replay binary: `step <seed> <label> <outdir>`; notes whether the child was sealed.
[ "$1" = step ] || exit 2
dir=$(dirname "$2")
state=open
for c in "$dir"/child-*.json; do [ "$(stat -c %a "$c")" = 0 ] && state=sealed; done
printf '{"label": "%s", "child_at_step": "%s"}\\n' "$3" "$state" > "$4/candidate-$3.json"
"""

FAKE_VERIFY = """#!/usr/bin/env python3
# Stands in for tools/verify/verify.py: reads the child (it must be readable now) and passes.
import json, sys
seed, cand, child = sys.argv[1:4]
json.load(open(child))
b = json.load(open(seed))["block"]
print(f"PAIR B={b} 3 of 3 subnets bit-equal on the 13 counters (emit set 3, drained 0)")
"""


class RecordGolden(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="test-bump-record.")
        self.addCleanup(shutil.rmtree, self.tmp)
        self.root = os.path.join(self.tmp, "repo")
        os.makedirs(os.path.join(self.root, "tools/bump"))
        shutil.copy(os.path.join(BUMP, "record-golden.sh"), os.path.join(self.root, "tools/bump"))
        shutil.copytree(os.path.join(REPO, "tools/fixture"), os.path.join(self.root, "tools/fixture"),
                        ignore=shutil.ignore_patterns("__pycache__"))
        os.makedirs(os.path.join(self.root, "tests/fixtures/golden1"))
        shutil.copy(os.path.join(REPO, "tests/golden.sh"), os.path.join(self.root, "tests/golden.sh"))
        for f in ("decls.txt", "decls-counters.txt"):
            shutil.copy(os.path.join(REPO, "tests/fixtures/golden1", f), os.path.join(self.root, "tests/fixtures/golden1"))
        self.script = os.path.join(self.root, "tools/bump/record-golden.sh")

    def test_no_url_is_a_usage_error(self):
        r = run(["bash", self.script, "--block", "100", "--bin", "/bin/true"])
        self.assertEqual(r.returncode, 2)
        self.assertIn("--url is required: there is no default node", r.stderr)
        self.assertEqual(sorted(os.listdir(os.path.join(self.root, "tests/fixtures"))), ["golden1"])

    def test_plan_prints_the_steps_and_reaches_no_node(self):
        r = run(["bash", self.script, "--url", "http://node.invalid:9944", "--block", "100", "--plan"])
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        for n in range(1, 7):
            self.assertIn(f"PLAN {n} ", r.stdout)
        self.assertEqual(r.stdout.count("PLAN decls="), 2, r.stdout)
        self.assertIn("PLAN no node was reached", r.stdout)
        self.assertNotIn("node.invalid", r.stdout)
        self.assertEqual(sorted(os.listdir(os.path.join(self.root, "tests/fixtures"))), ["golden1"])

    def test_records_seals_replays_checks_and_pins(self):
        fakes = {}
        for name, body in (("recorder", FAKE_RECORDER), ("bin", FAKE_BIN), ("verify", FAKE_VERIFY)):
            fakes[name] = os.path.join(self.tmp, f"fake-{name}")
            write(fakes[name], body, 0o755)
        log = os.path.join(self.tmp, "recorder.log")
        env = dict(os.environ, FAKE_LOG=log, RECORD_GOLDEN_RECORDER=f"{sys.executable} -I -B {fakes['recorder']}",
                   RECORD_GOLDEN_VERIFY=f"{sys.executable} -I -B {fakes['verify']}")
        r = run(["bash", self.script, "--url", "http://node.invalid:9944", "--block", "500", "--bin", fakes["bin"],
                 "--name", "golden3"], env=env)
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        with open(log) as f:
            calls = f.read().splitlines()
        self.assertEqual(len(calls), 2, calls)
        self.assertIn("--url http://node.invalid:9944 --items", calls[0])
        self.assertIn("seed-items.txt --block 500 ", calls[0])
        self.assertIn("counter-items.txt --no-accounts --block 501 ", calls[1])
        self.assertTrue(calls[1].endswith("--seal"))
        cand = '{"label": "golden3", "child_at_step": "sealed"}\n'
        pin = hashlib.sha256(cand.encode()).hexdigest()[:12]
        line = f"golden3|500|{pin}|PAIR B=500 3 of 3 subnets bit-equal on the 13 counters (emit set 3, drained 0)"
        self.assertIn(f"PINNED {line}", r.stdout)
        with open(os.path.join(self.root, "tests/golden.sh"), encoding="utf-8") as f:
            golden = f.read()
        with open(os.path.join(REPO, "tests/golden.sh"), encoding="utf-8") as f:
            before = f.read()
        self.assertEqual(golden, before.replace('(emit set 128, drained 0)"\n\ntotal=0',
                                                f'(emit set 128, drained 0)\n{line}"\n\ntotal=0', 1))
        fx = os.path.join(self.root, "tests/fixtures/golden3")
        self.assertEqual(sorted(os.listdir(fx)), ["child-501.json", "decls-counters.txt", "decls.txt", "seed-500.json"])
        self.assertTrue(os.stat(os.path.join(fx, "child-501.json")).st_mode & stat.S_IRUSR)
        r2 = run(["bash", self.script, "--url", "http://node.invalid:9944", "--block", "500", "--bin", fakes["bin"],
                  "--name", "golden3"], env=env)
        self.assertEqual(r2.returncode, 1)
        self.assertIn("exists already", r2.stdout)


if __name__ == "__main__":
    unittest.main(verbosity=2)
