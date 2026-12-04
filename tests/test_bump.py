"""Offline tests of the subtensor bump tools (tools/bump.sh and tools/bump/).

  - manifest.py rewrites a synthetic Cargo.toml against a synthetic subtensor Cargo.toml with other
    revisions and other [patch] tables, and gives the expected file byte for byte; a bad input
    stops it with one line;
  - decls.py re-derives the storage decls from a synthetic source tree, names an item whose
    hasher changed, lists the items it cannot re-derive as UNCHECKED, and tells an input error
    (exit 2) from a changed item (exit 1);
  - tools/bump.sh on a synthetic subtensor commit (its container steps run a stand-in for docker,
    so no image, cargo or network is used): a changed declaration stops it before any file of
    ours changes; a full bump runs steps a to h with every cargo run under the lock; a failure
    after Cargo.toml and Cargo.lock changed puts both back byte for byte, and a later run never
    overwrites the copies kept from before;
  - record-golden.sh has no default node and no default decls, its --plan reaches no node, and
    with a stand-in recorder, binary and checker it records, seals, replays, checks and pins in
    that order.
Nothing here opens a socket. tests/run.sh runs this file under unshare -rn (a new network
namespace with no route), so a mistake could not reach a node either.

Run: python3 -I -B tests/test_bump.py
"""
import contextlib
import hashlib
import importlib.util
import io
import json
import os
import shutil
import signal
import stat
import subprocess
import sys
import tempfile
import textwrap
import time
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



def default_signals():
    """preexec_fn of the interrupt tests: SIGINT and SIGQUIT back to their defaults in the bump's
    shell. A shell starts its background jobs with both ignored, the child inherits that, and a
    shell cannot trap a signal that was ignored when it started; without this, the interrupt tests
    fail whenever the test suite itself was started in the background."""
    signal.signal(signal.SIGINT, signal.SIG_DFL)
    signal.signal(signal.SIGQUIT, signal.SIG_DFL)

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

    def test_an_input_of_an_unknown_shape_is_one_line_exit_2(self):
        write(os.path.join(self.tmp, "odd.lock"), 'version = 3\npatch = "not a table"\n')
        r = self.manifest("unused", os.path.join(self.tmp, "odd.lock"))
        self.assertEqual(r.returncode, 2, r.stdout + r.stderr)
        self.assertEqual(r.stdout, "MANIFEST STOP an input has a shape this script does not handle: "
                                   "AttributeError: 'str' object has no attribute 'get'\n")
        self.assertEqual(r.stderr, "")

    def test_vendor_paths_stay_inside_subtensor_repo(self):
        r = self.manifest("vendor-paths", "--upstream", os.path.join(self.tmp, "up.toml"))
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertEqual(r.stdout.split(), ["vendor/evm-gasometer", "vendor/w3f-bls", "vendor/dup/one",
                                            "vendor/dup/two", "vendor/sc-informant"])
        for bad in ("../outside", "/abs/path", "vendor/../../x", "."):
            with self.subTest(path=bad):
                write(os.path.join(self.tmp, "up.toml"), UPSTREAM.replace('"vendor/w3f-bls"', f'"{bad}"'))
                for args in (["vendor-paths", "--upstream", os.path.join(self.tmp, "up.toml")],
                             ["trial", *self.common("trial.toml")]):
                    r = self.manifest(*args)
                    self.assertEqual(r.returncode, 1, r.stdout + r.stderr)
                    self.assertIn("MANIFEST STOP patch entry crates-io.w3f-bls has the path", r.stdout)

    def test_an_unreadable_input_is_one_line_not_a_traceback(self):
        write(os.path.join(self.tmp, "up.toml"), "[patch.crates-io\n")
        for args in (["vendor-paths", "--upstream", os.path.join(self.tmp, "up.toml")],
                     ["trial", *self.common("trial.toml")],
                     ["unused", os.path.join(self.tmp, "missing.lock")]):
            with self.subTest(cmd=args[0]):
                r = self.manifest(*args)
                self.assertEqual(r.returncode, 2, r.stdout + r.stderr)
                self.assertTrue(r.stdout.startswith("MANIFEST STOP cannot read an input"), r.stdout)
                self.assertEqual(r.stderr, "")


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
        self.assertIn("DECLS_SUMMARY files=1 unchanged=4 moved=0 unchecked=2 problems=0", r.stdout)
        self.assertIn("DECLS UNCHECKED System.Number (items.txt): not re-derived, the source of pallet System "
                      "is not in subtensor's tree", r.stdout)
        self.assertIn("DECLS UNCHECKED Balances.TotalIssuance (items.txt): not re-derived, the line is marked "
                      "SKIP", r.stdout)

    def test_an_input_error_exits_2_not_1(self):
        make_tree(os.path.join(self.tmp, "tree"), "Identity")
        write(os.path.join(self.tmp, "tree/runtime/src/lib.rs"), RUNTIME_RS.split("construct_runtime!")[0])
        r = self.decls()
        self.assertEqual(r.returncode, 2, r.stdout + r.stderr)
        self.assertIn("DECLS ERROR no construct_runtime!", r.stdout)
        make_tree(os.path.join(self.tmp, "tree"), "Identity")
        with open(os.path.join(self.tmp, "items.txt"), "wb") as f:
            f.write(b"SubtensorModule Foo MAP \xff\xfe NetUid x\n")
        r = self.decls()
        self.assertEqual(r.returncode, 2, r.stdout + r.stderr)
        self.assertIn("DECLS ERROR cannot read an input: UnicodeDecodeError", r.stdout)
        self.assertEqual(r.stderr, "")

    def test_a_parser_failure_is_one_line_and_no_result(self):
        """When the parser meets a shape it does not know (here its declaration reader raises),
        decls.py stops with exit 2 and one line naming the parser: no traceback, no summary."""
        make_tree(os.path.join(self.tmp, "tree"), "Identity")
        spec = importlib.util.spec_from_file_location("decls_under_test", os.path.join(BUMP, "decls.py"))
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)

        def declarations(tree, base, item):
            raise ValueError("a generic argument list that never closes")

        mod.Tree.declarations = declarations
        cwd = os.getcwd()
        os.chdir(self.tmp)
        self.addCleanup(os.chdir, cwd)
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            rc = mod.main(["--tree", os.path.join(self.tmp, "tree"), "--out-dir", os.path.join(self.tmp, "out"),
                           "items.txt"])
        self.assertEqual(rc, 2, out.getvalue())
        self.assertEqual(out.getvalue(), "DECLS ERROR the parser could not read the sources or an items file (a "
                                         "shape it does not know?): ValueError: a generic argument list that "
                                         "never closes\n")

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
# Stands in for docker: records its arguments. The resolve in the repository adds a line to
# Cargo.lock (as cargo rewrites it); FAKE_FETCH_FAIL or FAKE_BUILD_FAIL make that resolve or the
# build fail the way cargo does (FAKE_FETCH_FAIL=quiet: with no output), FAKE_LOCK_UNUSED leaves
# an unused patch entry in the new lock, and FAKE_BUILD_SLEEP makes the build take that many
# seconds after it touched FAKE_MARK. Nothing else changes.
echo "$*" >> "$FAKE_DOCKER_LOG"
root=""; prev=""
for a in "$@"; do
  [ "$prev" = "-v" ] && case $a in *:/work) root=${a%:/work} ;; esac
  prev=$a
done
case "$*" in
  *"-w /work/. "*"cargo fetch")
    [ -z "${FAKE_FETCH_FAIL:-}" ] || { [ "$FAKE_FETCH_FAIL" = quiet ] || echo "error: failed to select a version (stand-in)"; exit 101; }
    echo "# rewritten by the stand-in resolve" >> "$root/Cargo.lock"
    [ -z "${FAKE_LOCK_UNUSED:-}" ] || printf '\n[[patch.unused]]\nname = "sc-network"\nversion = "0.51.1"\nsource = "path+stand-in"\n' >> "$root/Cargo.lock" ;;
  *"cargo build "*)
    [ -z "${FAKE_MARK:-}" ] || : > "$FAKE_MARK"
    [ -z "${FAKE_BUILD_SLEEP:-}" ] || sleep "$FAKE_BUILD_SLEEP"
    [ -z "${FAKE_BUILD_FAIL:-}" ] || { echo "error: could not compile (stand-in)"; exit 101; }
    echo "    Finished release profile [optimized] target(s) in 0.01s (stand-in)" ;;
  *"cargo test "*) echo "test result: ok. 3 passed; 0 failed (stand-in)" ;;
esac
exit 0
"""

FAKE_REPLAY_BIN = """#!/bin/sh
# Stands in for the built binary: only its `version` subcommand is used by the bump. FAKE_BIN_MODE
# makes it an older binary without that subcommand (absent), a failing one (fail), one that fails
# with a usage text that names `version` (usagever: a failure, not an older binary), one that gives
# no spec_version (nospec), or one with a long output (long: taking line 1 through a pipe would
# break the binary's output and lose its exit code).
mode=${FAKE_BIN_MODE:-ok}
if [ "$1" != version ] || [ "$mode" = absent ]; then
  echo "usage: step <seed.json> <label> <outdir> | run --seed <seed.json>" >&2; exit 2
fi
case $mode in
  fail) echo "error: the runtime version could not be read (stand-in)" >&2; exit 1 ;;
  usagever) echo "usage: step <seed.json> <label> <outdir> | version" >&2; exit 2 ;;
  nospec) echo "{}" ;;
  *) echo "{\\"spec_name\\": \\"node-subtensor\\", \\"spec_version\\": ${FAKE_BIN_SPEC:-498}}"
     [ "$mode" != long ] || seq 1 200000 ;;
esac
"""

STUB_RUN_SH = """#!/bin/sh
[ -z "${FAKE_RUN_FAIL:-}" ] || { echo "SUITE stub FAIL rc=1 (stand-in)"; exit 1; }
echo "RUN_SUMMARY suites=1 passed=1 failed=0 skipped=0 tests=1 (stub=1) mode: stand-in"
"""

# Stand-ins put first on PATH by two tests, each slow on one file only. {real} is the real command.
SLOW_CP = """#!/bin/sh
# cp, slow when it puts Cargo.lock back from before/ (the second copy of the bump's restore), so
# that a test can send a signal while the restore runs. It marks the moment in $SLOW_CP_MARK.
case "$1" in
  */before/Cargo.lock) : > "$SLOW_CP_MARK"; sleep 2 ;;
esac
exec {real} "$@"
"""
SLOW_SHA256SUM = """#!/bin/sh
# sha256sum, slow on before/Cargo.toml (the first line after BUMP_SUMMARY reads it), so that a
# reader that quits right after BUMP_SUMMARY is gone before the next line is written.
case "$1" in
  */before/Cargo.toml) sleep 1 ;;
esac
exec {real} "$@"
"""


def sha(path):
    with open(path, "rb") as f:
        return hashlib.sha256(f.read()).hexdigest()


class BumpRun(unittest.TestCase):
    """tools/bump.sh on a synthetic subtensor commit, with a stand-in for docker."""

    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="test-bump-run.")
        self.addCleanup(shutil.rmtree, self.tmp)
        self.lock = os.path.join(self.tmp, "heavy.lock")
        self.docker_log = os.path.join(self.tmp, "docker.log")

    def git(self, cwd, *args):
        r = run(["git", "-c", "user.name=test", "-c", "user.email=test@localhost", "-c", "init.defaultBranch=main",
                 "-c", "commit.gpgsign=false", *args], cwd=cwd)
        self.assertEqual(r.returncode, 0, r.stderr)
        return r.stdout.strip()

    def make(self, hasher="Identity", upstream=UPSTREAM, runtime=None):
        """The synthetic subtensor commit and our repository; -> the commit id."""
        st = self.st = os.path.join(self.tmp, "subtensor")
        make_tree(st, hasher)
        if runtime is not None:
            write(os.path.join(st, "runtime/src/lib.rs"), runtime)
        write(os.path.join(st, "Cargo.toml"), upstream)
        write(os.path.join(st, "Cargo.lock"), unused_lock([]))
        for path, version in VENDOR.items():
            write(os.path.join(st, path, "Cargo.toml"), f'[package]\nname = "x"\nversion = "{version}"\n')
        self.git(st, "init", "-q")
        self.git(st, "add", "-A")
        self.git(st, "commit", "-q", "-m", "synthetic release")
        self.sha = self.git(st, "rev-parse", "HEAD")

        repo = self.repo = os.path.join(self.tmp, "repo")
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
        write(os.path.join(repo, "tests/run.sh"), STUB_RUN_SH)
        write(os.path.join(repo, "target/release/demo-replay"), FAKE_REPLAY_BIN, 0o755)
        self.docker = os.path.join(self.tmp, "fake-docker")
        write(self.docker, FAKE_DOCKER, 0o755)
        self.cargo_home = os.path.join(self.tmp, "cargo-home")
        os.makedirs(self.cargo_home, exist_ok=True)
        self.before = {f: sha(os.path.join(repo, f)) for f in ("Cargo.toml", "Cargo.lock")}
        self.wd = os.path.join(repo, "target/bump", self.sha[:12])
        return self.sha

    def env(self, lock="set", **extra):
        env = dict(os.environ, BUMP_DOCKER=self.docker, BUMP_CARGO_HOME=self.cargo_home,
                   FAKE_DOCKER_LOG=self.docker_log, **extra)
        for k in ("BUMP_LOCK", "FAKE_FETCH_FAIL", "FAKE_BUILD_FAIL", "FAKE_BIN_SPEC", "FAKE_BIN_MODE",
                  "FAKE_LOCK_UNUSED", "FAKE_BUILD_SLEEP", "FAKE_MARK", "FAKE_RUN_FAIL"):
            if k not in extra:
                env.pop(k, None)
        if lock == "set":
            env["BUMP_LOCK"] = self.lock
        elif lock == "empty":
            env["BUMP_LOCK"] = ""
        return env

    def cmd(self):
        return ["bash", os.path.join(self.repo, "tools/bump.sh"), self.sha, "--src", self.st, "--offline"]

    def bump(self, prefix=(), lock="set", **extra):
        r = subprocess.run([*prefix, *self.cmd()], capture_output=True, text=True, env=self.env(lock, **extra),
                           timeout=120)
        return r, r.stdout + r.stderr

    def interrupt(self, sig, group, sleep):
        """Start a bump whose build takes `sleep` seconds; once the build has started, send sig to
        the whole process group (as Ctrl-C does) or to the bump's shell alone."""
        mark = os.path.join(self.tmp, "build-started")
        p = subprocess.Popen(self.cmd(), stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
                             env=self.env(FAKE_BUILD_SLEEP=sleep, FAKE_MARK=mark), start_new_session=True,
                             preexec_fn=default_signals)
        try:
            deadline = time.monotonic() + 60
            while not os.path.exists(mark):
                self.assertIsNone(p.poll(), "the bump ended before its build started")
                self.assertLess(time.monotonic(), deadline, "the build did not start")
                time.sleep(0.05)
            sent = time.monotonic()
            if group:
                os.killpg(p.pid, sig)
            else:
                p.send_signal(sig)
            out, _ = p.communicate(timeout=60)
            return p.returncode, out, time.monotonic() - sent
        finally:
            if p.poll() is None:
                os.killpg(p.pid, signal.SIGKILL)
                p.wait()

    def assert_interrupted(self, rc, out):
        self.assertEqual(rc, 1, out)
        self.assertIn("BUMP STOP at step e: interrupted", out)
        self.assertIn("BUMP NOTE Cargo.toml and Cargo.lock are restored, byte-equal to before the bump", out)
        self.assertNotIn("STEP e ok", out)
        with open(os.path.join(self.wd, "build.log")) as f:
            self.assertNotIn("BUMP", f.read())
        self.assert_unchanged()

    def calls(self):
        if not os.path.exists(self.docker_log):
            return []
        with open(self.docker_log) as f:
            return f.read().splitlines()

    def assert_unchanged(self):
        for f, h in self.before.items():
            self.assertEqual(sha(os.path.join(self.repo, f)), h, f)
            self.assertEqual(sha(os.path.join(self.wd, "before", f)), h, f"before/{f}")

    def test_a_changed_declaration_stops_before_any_file_changes(self):
        self.make("Twox64Concat")
        r, out = self.bump()
        self.assertEqual(r.returncode, 1, out)
        self.assertIn("STEP a ok", out)
        self.assertIn("DECLS CHANGED SubtensorModule.Foo", out)
        self.assertIn("BUMP STOP at step b: storage declarations changed", out)
        for step in "bcdefgh":
            self.assertNotIn(f"STEP {step} ok", out)
        self.assertEqual(self.calls(), [])
        self.assertNotIn("restored", out)
        self.assert_unchanged()

    def test_a_declarations_input_error_is_not_reported_as_a_change(self):
        self.make(runtime=RUNTIME_RS.split("construct_runtime!")[0])
        r, out = self.bump()
        self.assertEqual(r.returncode, 1, out)
        self.assertIn("BUMP STOP at step b: the declarations check could not finish (exit 2): it could not read "
                      "an input, or its parser met a source shape it does not know; check the declarations by "
                      "hand: DECLS ERROR no construct_runtime!", out)
        self.assertNotIn("declarations changed", out)
        self.assert_unchanged()

    def test_a_vendor_path_outside_subtensor_stops_at_step_a(self):
        self.make(upstream=UPSTREAM.replace('"vendor/w3f-bls"', '"../../outside"'))
        r, out = self.bump()
        self.assertEqual(r.returncode, 1, out)
        self.assertIn("BUMP STOP at step a: cannot list the vendored patch crates of subtensor's Cargo.toml: "
                      "MANIFEST STOP patch entry crates-io.w3f-bls has the path '../../outside'", out)
        self.assertFalse(os.path.exists(os.path.join(self.repo, "target", "outside")))
        self.assertEqual(self.calls(), [])
        self.assert_unchanged()

    def test_a_full_bump_runs_every_step_with_each_cargo_run_under_the_lock(self):
        self.make()
        r, out = self.bump()
        self.assertEqual(r.returncode, 0, out)
        steps = [ln.split()[1] for ln in out.splitlines() if ln.startswith("STEP ") and " ok " in ln]
        self.assertEqual(steps, list("abcdefgh"), out)
        calls = self.calls()
        self.assertEqual([c.rsplit(" nice -n 19 ionice -c3 ", 1)[1] for c in calls],
                         ["cargo fetch", "cargo fetch", "cargo build --release --locked --offline",
                          "cargo test --release --locked --offline"], calls)
        for c in calls:
            self.assertIn("--network none", c)
            self.assertIn("/cargo:ro", c)
            self.assertIn("--name coldev-p3-bump-", c)
        for log in ("trial-fetch.log", "lock-fetch.log", "build.log", "unit.log"):
            with open(os.path.join(self.wd, log)) as f:
                self.assertTrue(f.readline().startswith("LOCK_WAIT_S "), log)
        self.assertIn(f"lock: {self.lock})", out)
        self.assertIn("VERSION {\"spec_name\": \"node-subtensor\", \"spec_version\": 498}", out)
        self.assertIn("SPEC_CHANGED spec_version 497 -> 498", out)
        self.assertIn(f"--decls-from target/bump/{self.sha[:12]}/decls/tests/fixtures/g1\n", out)
        self.assertIn("  unchecked   8 lines not re-derived (their pallets' source is not in subtensor's tree): "
                      "Balances.TotalIssuance System.Number", out)
        self.assertIn("check the 8 UNCHECKED lines by hand", out)
        with open(os.path.join(self.repo, "Cargo.toml"), encoding="utf-8") as f:
            self.assertIn(f'rev = "{self.sha}"', f.read())
        for f, h in self.before.items():
            self.assertEqual(sha(os.path.join(self.wd, "before", f)), h, f"before/{f}")

    def test_pairs_of_an_older_and_of_the_new_spec_run_golden_with_the_new_binary(self):
        """The newest pair's spec decides: a pair at 497 beside one at 498 is no spec change for a
        runtime of spec 498, so tests/run.sh gets the new binary (tests/golden.sh replays the 497
        pair with NATIVE_NODE_SPEC) and no record command is printed."""
        self.make()
        write(os.path.join(self.repo, "tests/fixtures/g2/seed-2.json"), json.dumps({"spec_version": 498}))
        r, out = self.bump()
        self.assertEqual(r.returncode, 0, out)
        self.assertIn("spec_version 498 (golden pairs at 497 498)", out)
        self.assertNotIn("SPEC_CHANGED", out)
        self.assertNotIn("RECORD ", out)
        self.assertIn("skipped: spec_version unchanged (498), the golden pairs still apply", out)
        self.assertIn("golden run with the new binary", out)
        self.assertIn("spec_version 498 -> 498", out)

    def test_a_failure_after_the_rewrite_restores_both_files(self):
        self.make()
        for env, step, why in (
                (dict(FAKE_FETCH_FAIL="1"), "d", "cargo could not resolve the new manifest"),
                (dict(FAKE_FETCH_FAIL="quiet"), "d", "/lock-fetch.log: its log is empty"),
                (dict(FAKE_LOCK_UNUSED="1"), "d", "the new Cargo.lock still lists unused patch entries: 1 "),
                (dict(FAKE_BUILD_FAIL="1"), "e", "the build failed"),
                (dict(FAKE_BIN_SPEC="497"), "e", "the binary's runtime is spec_version 497, but"),
                (dict(FAKE_BIN_MODE="long", FAKE_BIN_SPEC="497"), "e", "the binary's runtime is spec_version 497, but"),
                (dict(FAKE_BIN_MODE="fail"), "e", "the binary's version subcommand failed (exit 1): error: the "
                                                  "runtime version could not be read (stand-in)"),
                (dict(FAKE_BIN_MODE="usagever"), "e", "the binary's version subcommand failed (exit 2): usage: "
                                                      "step <seed.json> <label> <outdir> | version"),
                (dict(FAKE_BIN_MODE="nospec"), "e", "the binary's version subcommand printed no spec_version on "
                                                    "its first line: {}"),
                (dict(FAKE_RUN_FAIL="1"), "f", "tests/run.sh failed")):
            with self.subTest(env=env, step=step):
                r, out = self.bump(**env)
                self.assertEqual(r.returncode, 1, out)
                stops = [ln for ln in out.splitlines() if ln.startswith("BUMP STOP")]
                self.assertEqual(len(stops), 1, out)
                self.assertTrue(stops[0].startswith(f"BUMP STOP at step {step}: "), stops[0])
                self.assertIn(why, stops[0])
                self.assertFalse(stops[0].rstrip().endswith(":"), stops[0])
                self.assertIn("STEP c ok", out)
                self.assertIn("BUMP NOTE Cargo.toml and Cargo.lock are restored, byte-equal to before the bump", out)
                self.assert_unchanged()

    def test_a_closed_output_stops_before_anything_changes(self):
        """Started with its standard output closed, the bump has no copy of it for a stop line, so it
        stops at once with exit 2 and changes nothing (a run that went on would fail at step e)."""
        self.make()
        r, out = self.bump(prefix=("bash", "-c", 'exec "$@" >&-', "_"), FAKE_BUILD_FAIL="1")
        self.assertEqual(r.returncode, 2, out)
        stops = [ln for ln in r.stderr.splitlines() if "BUMP STOP" in ln]
        self.assertEqual(stops, ["BUMP STOP at step a: the bump's standard output is closed; nothing was changed"],
                         r.stderr)
        self.assertEqual(r.stdout, "")
        self.assertFalse(os.path.exists(os.path.join(self.repo, "target/bump")), out)
        for f, h in self.before.items():
            self.assertEqual(sha(os.path.join(self.repo, f)), h, f)

    def test_a_reader_that_quits_mid_run_leaves_the_files_as_they_were(self):
        """`tools/bump.sh | <a reader that quits>`: the bump's next write finds no reader. It stops
        there with exit 1 and puts both files back; its stop line goes to standard error."""
        self.make()
        for after in ("start", "b", "c", "d"):
            marker = "BUMP start" if after == "start" else f"STEP {after} ok"
            with self.subTest(reader_quits_after=marker):
                err = os.path.join(self.tmp, f"stderr-{after}")
                with open(err, "w") as ef:
                    p = subprocess.Popen(self.cmd(), stdout=subprocess.PIPE, stderr=ef, text=True,
                                         env=self.env(FAKE_BUILD_SLEEP="1"))
                    try:
                        seen = []
                        for line in p.stdout:
                            seen.append(line)
                            if line.startswith(marker):
                                break
                        p.stdout.close()
                        rc = p.wait(timeout=120)
                    finally:
                        if p.poll() is None:
                            p.kill()
                            p.wait()
                with open(err) as f:
                    text = f.read()
                self.assertTrue(seen and seen[-1].startswith(marker), "".join(seen))
                self.assertEqual(rc, 1, text)
                if after == "start":
                    # Quit before any step: the stop comes early (no file changed yet, nothing to restore).
                    self.assertRegex(text, r"BUMP STOP at step [a-h]: its output has no reader any more \(the "
                                           r"command reading it quit\)\n")
                    for f, h in self.before.items():
                        self.assertEqual(sha(os.path.join(self.repo, f)), h, f)
                    continue
                self.assertRegex(text, r"BUMP STOP at step [c-h]: its output has no reader any more \(the command "
                                       r"reading it quit\)\n")
                self.assertIn("BUMP NOTE Cargo.toml and Cargo.lock are restored, byte-equal to before the bump", text)
                self.assert_unchanged()

    def test_a_reader_that_quits_after_the_summary_leaves_the_finished_bump(self):
        """`tools/bump.sh | head`: a reader that quits right after the BUMP_SUMMARY line saw a finished
        bump, and it stays finished: exit 0, no stop, the new Cargo.toml kept, and the rest of the
        summary on standard error. A slow sha256sum (a stand-in) makes the reader quit before the
        next line is written."""
        self.make()
        slow = os.path.join(self.tmp, "slow-bin")
        write(os.path.join(slow, "sha256sum"), SLOW_SHA256SUM.format(real=shutil.which("sha256sum")), 0o755)
        env = self.env()
        env["PATH"] = slow + os.pathsep + env["PATH"]
        err = os.path.join(self.tmp, "stderr-summary")
        with open(err, "w") as ef:
            p = subprocess.Popen(self.cmd(), stdout=subprocess.PIPE, stderr=ef, text=True, env=env)
            try:
                seen = []
                for line in p.stdout:
                    seen.append(line)
                    if line.startswith("BUMP_SUMMARY"):
                        break
                p.stdout.close()
                rc = p.wait(timeout=120)
            finally:
                if p.poll() is None:
                    p.kill()
                    p.wait()
        with open(err) as f:
            text = f.read()
        self.assertTrue(seen and seen[-1].startswith("BUMP_SUMMARY"), "".join(seen))
        self.assertEqual(rc, 0, text)
        self.assertNotIn("BUMP STOP", text)
        self.assertNotIn("restored", text)
        self.assertRegex(text, r"(?m)^  Cargo\.toml  [0-9a-f]{12} -> [0-9a-f]{12}, ")
        self.assertIn("  left        review git diff Cargo.toml Cargo.lock and commit them", text)
        with open(os.path.join(self.repo, "Cargo.toml"), encoding="utf-8") as f:
            self.assertIn(f'rev = "{self.sha}"', f.read())
        for f, h in self.before.items():
            self.assertEqual(sha(os.path.join(self.wd, "before", f)), h, f"before/{f}")

    def test_a_second_signal_during_the_restore_is_ignored_until_both_files_are_back(self):
        """A failed build stops the bump and starts the restore. A slow cp (a stand-in) holds the copy
        of Cargo.lock while a second signal comes: a TERM to the bump's shell alone, or a Ctrl-C to
        the whole process group. Neither stops the restore half way: both files are back, exit 1,
        one stop line."""
        self.make()
        slow = os.path.join(self.tmp, "slow-bin")
        write(os.path.join(slow, "cp"), SLOW_CP.format(real=shutil.which("cp")), 0o755)
        mark = os.path.join(self.tmp, "restore-started")
        for sig, group in ((signal.SIGTERM, False), (signal.SIGINT, True)):
            with self.subTest(signal=sig.name, to_the_group=group):
                if os.path.exists(mark):
                    os.unlink(mark)
                env = self.env(FAKE_BUILD_FAIL="1")
                env.update(PATH=slow + os.pathsep + env["PATH"], SLOW_CP_MARK=mark)
                p = subprocess.Popen(self.cmd(), stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
                                     env=env, start_new_session=True, preexec_fn=default_signals)
                try:
                    deadline = time.monotonic() + 60
                    while not os.path.exists(mark):
                        self.assertIsNone(p.poll(), "the bump ended before its restore started")
                        self.assertLess(time.monotonic(), deadline, "the restore did not start")
                        time.sleep(0.02)
                    if group:
                        os.killpg(p.pid, sig)
                    else:
                        p.send_signal(sig)
                    out, _ = p.communicate(timeout=60)
                finally:
                    if p.poll() is None:
                        os.killpg(p.pid, signal.SIGKILL)
                        p.wait()
                self.assertEqual(p.returncode, 1, out)
                stops = [ln for ln in out.splitlines() if ln.startswith("BUMP STOP")]
                self.assertEqual(len(stops), 1, out)
                self.assertTrue(stops[0].startswith("BUMP STOP at step e: the build failed"), stops[0])
                self.assertIn("BUMP NOTE Cargo.toml and Cargo.lock are restored, byte-equal to before the bump", out)
                self.assert_unchanged()

    def test_a_closed_error_output_still_restores_after_a_failure(self):
        """A closed standard error is not detected at the start (bash takes descriptor 2 for the
        script file); a failure past step c still puts both files back, its stop line on stdout."""
        self.make()
        r, out = self.bump(prefix=("bash", "-c", 'exec "$@" 2>&-', "_"), FAKE_BUILD_FAIL="1")
        self.assertEqual(r.returncode, 1, out)
        self.assertIn("BUMP STOP at step e: the build failed", r.stdout)
        self.assertIn("BUMP NOTE Cargo.toml and Cargo.lock are restored, byte-equal to before the bump", r.stdout)
        self.assert_unchanged()

    def test_a_later_run_never_overwrites_the_copies_from_before(self):
        self.make()
        r, out = self.bump(FAKE_BUILD_FAIL="1")
        self.assertEqual(r.returncode, 1, out)
        self.assertIn("error: could not compile (stand-in)", out)
        self.assert_unchanged()
        with open(os.path.join(self.repo, "Cargo.toml"), "a", encoding="utf-8") as f:
            f.write("# edited after the failed bump\n")
        edited = sha(os.path.join(self.repo, "Cargo.toml"))
        r, out = self.bump()
        self.assertEqual(r.returncode, 1, out)
        self.assertIn("BUMP STOP at step a: " + self.wd + "/before/ holds the Cargo.toml and Cargo.lock from an "
                      "earlier bump to this commit, and ours differ from them. After a bump to this commit that "
                      "finished, that is expected and nothing is left to do", out)
        self.assertEqual(sha(os.path.join(self.repo, "Cargo.toml")), edited)
        self.assertEqual(sha(os.path.join(self.wd, "before", "Cargo.toml")), self.before["Cargo.toml"])
        shutil.copy(os.path.join(self.wd, "before", "Cargo.toml"), os.path.join(self.repo, "Cargo.toml"))
        r, out = self.bump()
        self.assertEqual(r.returncode, 0, out)
        self.assertIn("BUMP NOTE kept " + self.wd + "/before/ from an earlier run", out)

    def test_a_later_run_stops_when_only_the_lock_file_differs(self):
        self.make()
        r, out = self.bump(FAKE_BUILD_FAIL="1")
        self.assertEqual(r.returncode, 1, out)
        self.assert_unchanged()
        with open(os.path.join(self.repo, "Cargo.lock"), "a", encoding="utf-8") as f:
            f.write("# edited after the failed bump\n")
        edited = sha(os.path.join(self.repo, "Cargo.lock"))
        r, out = self.bump()
        self.assertEqual(r.returncode, 1, out)
        self.assertIn("BUMP STOP at step a: " + self.wd + "/before/ holds the Cargo.toml and Cargo.lock", out)
        self.assertEqual(sha(os.path.join(self.repo, "Cargo.lock")), edited)
        self.assertEqual(sha(os.path.join(self.wd, "before", "Cargo.lock")), self.before["Cargo.lock"])

    def test_ctrl_c_mid_step_restores_and_reports_on_the_terminal(self):
        self.make()
        rc, out, _ = self.interrupt(signal.SIGINT, group=True, sleep="30")
        self.assert_interrupted(rc, out)

    def test_a_term_to_the_shell_alone_waits_for_the_running_step(self):
        self.make()
        rc, out, waited = self.interrupt(signal.SIGTERM, group=False, sleep="3")
        self.assert_interrupted(rc, out)
        self.assertGreater(waited, 2.0)

    def test_an_empty_lock_setting_takes_no_lock_and_an_older_binary_is_noted(self):
        self.make()
        home = os.path.join(self.tmp, "home")
        write(os.path.join(home, "coldev/.heavy.lock"), "")
        r, out = self.bump(lock="empty", HOME=home, FAKE_BIN_MODE="absent")
        self.assertEqual(r.returncode, 0, out)
        self.assertIn("(offline; lock: none)", out)
        self.assertIn("VERSION absent (the binary has no version subcommand; skipped)", out)
        for log in ("trial-fetch.log", "lock-fetch.log", "build.log", "unit.log"):
            with open(os.path.join(self.wd, log)) as f:
                self.assertNotIn("LOCK_WAIT_S", f.read(), log)

    def test_a_lock_held_elsewhere_is_waited_for(self):
        """While another process holds the lock, the bump waits for its turn; so it does when it
        inherited an open file on the lock that holds no lock (that is not a lock the caller holds)."""
        self.make()
        for prefix in ((), ("bash", "-c", 'exec 7< "$0"; exec "$@"', self.lock)):
            with self.subTest(inherited_file=bool(prefix)):
                for f in ("Cargo.toml", "Cargo.lock"):
                    if os.path.exists(os.path.join(self.wd, "before", f)):
                        shutil.copy(os.path.join(self.wd, "before", f), os.path.join(self.repo, f))
                mark = os.path.join(self.tmp, "lock-taken")
                if os.path.exists(mark):
                    os.remove(mark)
                holder = subprocess.Popen(["flock", self.lock, "sh", "-c", 'touch "$0"; sleep 5', mark])
                try:
                    deadline = time.monotonic() + 30
                    while not os.path.exists(mark):
                        self.assertLess(time.monotonic(), deadline, "the holder did not take the lock")
                        time.sleep(0.05)
                    r, out = self.bump(prefix=prefix)
                finally:
                    holder.wait(timeout=60)
                self.assertEqual(r.returncode, 0, out)
                self.assertNotIn("this bump runs under", out)
                with open(os.path.join(self.wd, "trial-fetch.log")) as f:
                    first = f.readline().split()
                self.assertEqual(first[0], "LOCK_WAIT_S", first)
                self.assertGreaterEqual(int(first[1]), 1, first)

    def test_the_default_lock_and_a_lock_the_caller_holds(self):
        self.make()
        home = os.path.join(self.tmp, "home")
        write(os.path.join(home, "coldev/.heavy.lock"), "")
        r, out = self.bump(lock="unset", HOME=home)
        self.assertEqual(r.returncode, 0, out)
        self.assertIn(f"lock: {home}/coldev/.heavy.lock)", out)
        with open(os.path.join(self.wd, "build.log")) as f:
            self.assertTrue(f.readline().startswith("LOCK_WAIT_S "))
        shutil.copy(os.path.join(self.wd, "before", "Cargo.toml"), os.path.join(self.repo, "Cargo.toml"))
        shutil.copy(os.path.join(self.wd, "before", "Cargo.lock"), os.path.join(self.repo, "Cargo.lock"))
        r, out = self.bump(lock="unset", HOME=os.path.join(self.tmp, "no-home"))
        self.assertEqual(r.returncode, 0, out)
        self.assertIn("lock: none)", out)
        shutil.copy(os.path.join(self.wd, "before", "Cargo.toml"), os.path.join(self.repo, "Cargo.toml"))
        shutil.copy(os.path.join(self.wd, "before", "Cargo.lock"), os.path.join(self.repo, "Cargo.lock"))
        # Under `flock <lock> tools/bump.sh`, waiting for the same lock again would never end.
        r, out = self.bump(prefix=("flock", "-w", "10", self.lock))
        self.assertEqual(r.returncode, 0, out)
        self.assertIn(f"BUMP NOTE this bump runs under {self.lock} already", out)
        with open(os.path.join(self.wd, "build.log")) as f:
            self.assertFalse(f.readline().startswith("LOCK_WAIT_S "))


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
# Stands in for the replay binary: `version`, and `step <seed> <label> <outdir>`, which notes
# whether the child was sealed.
if [ "$1" = version ]; then echo '{"spec_name": "node-subtensor", "spec_version": 498}'; exit 0; fi
[ "$1" = step ] || exit 2
dir=$(dirname "$2")
state=open
for c in "$dir"/child-*.json; do [ "$(stat -c %a "$c")" = 0 ] && state=sealed; done
printf '{"label": "%s", "child_at_step": "%s"}\\n' "$3" "$state" > "$4/candidate-$3.json"
"""

FAKE_VERIFY = """#!/usr/bin/env python3
# Stands in for tools/verify/verify.py: notes its --spec, reads the child (it must be readable
# now) and passes.
import json, os, sys
a = sys.argv[1:]
with open(os.environ["FAKE_LOG"], "a") as f:
    f.write("verify " + " ".join(a[:2] if a[:1] == ["--spec"] else ["no-spec"]) + "\\n")
if a[:1] == ["--spec"]:
    a = a[2:]
seed, cand, child = a[:3]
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
        os.makedirs(os.path.join(self.root, "tests/fixtures"))
        shutil.copy(os.path.join(REPO, "tests/golden.sh"), os.path.join(self.root, "tests/golden.sh"))
        # The decls a bump re-derived: the fixtures' files with other source positions.
        self.decls = os.path.join(self.tmp, "rederived")
        for f in ("decls.txt", "decls-counters.txt"):
            with open(os.path.join(REPO, "tests/fixtures/golden1", f), encoding="utf-8") as src:
                write(os.path.join(self.decls, f), src.read() + "# re-derived at the new commit\n")
        self.script = os.path.join(self.root, "tools/bump/record-golden.sh")
        self.fakes = {}
        for name, body in (("recorder", FAKE_RECORDER), ("bin", FAKE_BIN), ("verify", FAKE_VERIFY)):
            self.fakes[name] = os.path.join(self.tmp, f"fake-{name}")
            write(self.fakes[name], body, 0o755)
        self.log = os.path.join(self.tmp, "recorder.log")
        self.env = dict(os.environ, FAKE_LOG=self.log,
                        RECORD_GOLDEN_RECORDER=f"{sys.executable} -I -B {self.fakes['recorder']}",
                        RECORD_GOLDEN_VERIFY=f"{sys.executable} -I -B {self.fakes['verify']}")

    def record(self, *args):
        return run(["bash", self.script, "--url", "http://node.invalid:9944", "--block", "500", "--bin",
                    self.fakes["bin"], *args], env=self.env)

    def test_no_url_is_a_usage_error(self):
        r = run(["bash", self.script, "--block", "100", "--bin", "/bin/true", "--decls-from", self.decls])
        self.assertEqual(r.returncode, 2)
        self.assertIn("--url is required: there is no default node", r.stderr)
        self.assertEqual(os.listdir(os.path.join(self.root, "tests/fixtures")), [])

    def test_no_decls_dir_is_a_usage_error(self):
        r = self.record("--name", "golden3")
        self.assertEqual(r.returncode, 2, r.stdout + r.stderr)
        self.assertIn("--decls-from is required", r.stderr)
        self.assertEqual(os.listdir(os.path.join(self.root, "tests/fixtures")), [])
        self.assertFalse(os.path.exists(self.log))

    def test_plan_prints_the_steps_and_reaches_no_node(self):
        r = run(["bash", self.script, "--url", "http://node.invalid:9944", "--block", "100", "--plan"])
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        for n in range(1, 7):
            self.assertIn(f"PLAN {n} ", r.stdout)
        self.assertEqual(r.stdout.count("PLAN decls="), 2, r.stdout)
        self.assertIn("PLAN no node was reached", r.stdout)
        self.assertNotIn("node.invalid", r.stdout)
        self.assertEqual(os.listdir(os.path.join(self.root, "tests/fixtures")), [])

    def test_records_seals_replays_checks_and_pins(self):
        r = self.record("--name", "golden3", "--decls-from", self.decls)
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        with open(self.log) as f:
            calls = f.read().splitlines()
        self.assertEqual(len(calls), 3, calls)
        self.assertIn("--url http://node.invalid:9944 --items", calls[0])
        self.assertIn("seed-items.txt --block 500 ", calls[0])
        self.assertIn("counter-items.txt --no-accounts --block 501 ", calls[1])
        self.assertTrue(calls[1].endswith("--seal"))
        self.assertEqual(calls[2], "verify --spec 498")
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
        for f in ("decls.txt", "decls-counters.txt"):
            self.assertEqual(sha(os.path.join(fx, f)), sha(os.path.join(self.decls, f)), f)
        self.assertTrue(os.stat(os.path.join(fx, "child-501.json")).st_mode & stat.S_IRUSR)
        r2 = self.record("--name", "golden3", "--decls-from", self.decls)
        self.assertEqual(r2.returncode, 1)
        self.assertIn("exists already", r2.stdout)

    def test_a_pinned_name_is_matched_as_text(self):
        for name in ("golden1", "golden2"):
            with self.subTest(name=name):
                r = self.record("--name", name, "--decls-from", self.decls)
                self.assertEqual(r.returncode, 1, r.stdout + r.stderr)
                self.assertIn(f"RECORD_GOLDEN STOP: {name} is pinned in tests/golden.sh already", r.stdout)
        self.assertFalse(os.path.exists(self.log))
        # A dot in the name is a dot, not "any character": golden. matches no pinned name.
        r = self.record("--name", "golden.", "--decls-from", self.decls)
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertIn("PINNED golden.|500|", r.stdout)


if __name__ == "__main__":
    unittest.main(verbosity=2)
