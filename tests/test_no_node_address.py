"""No node address in any tracked file.

Every file that `git ls-files` lists is read and fails the test if it holds:
  - a ws or wss URL (any host);
  - an http or https URL whose host is not in ALLOWED_HOSTS (userinfo is skipped: the host is
    what follows the last @);
  - one of NAMES (a public node domain, and the name of the main network), in any case.
Exceptions, each with its reason, and nothing broader:
  - FIXTURE_ENDPOINT: in a .json file under tests/fixtures/, the value of the top-level
    "endpoint" key records where the fixture was read. The file is parsed (a duplicate key
    anywhere cancels the exception) and only that one key is dropped before the scan. Its value
    must be one of FIXTURE_ENDPOINTS: the main network's public entrypoint, where the first
    fixtures were read, or FIXTURE_PLACEHOLDER, which stands for a node this repository does not
    name. Any other value is a finding, which does not print the value.
  - SUBMIT_WORK_LINE: submit_work.py is an upstream file that must stay byte-identical; the
    default of its --network option names a network, not an address. That one exact line, once,
    is left out of the name check; URLs are still checked on it, and the rest of the file is
    checked in full.
  - LOOPBACK_DEFAULT: tools/loop/config.py holds the block loop's default node URL, the local node
    on loopback. That exact URL, once, in that one file, is the only node address allowed. A second
    copy, another port, host or scheme, or the same URL in any other file is a finding.
  - PUBLIC_HOSTS_LINE: tools/loop/config.py names the main network's public domain in one
    constant, written out in one line, so that the loop can slow its requests when pointed at a
    host under it (it is never a default). That one exact line, once, in that one file, is left out
    of the name check; it is pinned here by its sha256, so this file does not name the domain. URLs
    are still checked on it. A second copy, any change to the line, or the line in any other file is
    a finding.
The self-tests build a temp git repo with planted addresses and show that the check fails on
each one, and that the exceptions reach no further than stated.

Run: python3 -I -B tests/test_no_node_address.py (tests/run.sh runs it under unshare -rn).
"""
import hashlib
import json
import os
import re
import shutil
import subprocess
import tempfile
import unittest

REPO = os.path.abspath(os.path.join(os.path.dirname(os.path.abspath(__file__)), ".."))

# The patterns are assembled from parts so that this file does not match itself.
SEP = ":" + "//"
ALLOWED_HOSTS = {"github.com", "json-schema.org", "coldev.local", "node.invalid", "node.example", "[::1]"}
NAMES = ("opentensor" + ".ai", "fin" + "ney")
WS_URL = re.compile(r"\bwss?" + SEP, re.I)
HTTP_URL = re.compile(r"\bhttps?" + SEP + r"([^\s/?#\"'<>\\`(),;{}|]*)", re.I)
NAME_RE = re.compile("|".join(re.escape(n) for n in NAMES), re.I)

FIXTURE_DIR = "tests/fixtures/"
SUBMIT_WORK = "submit_work.py"
SUBMIT_WORK_LINE = '    parser.add_argument("--network", default="' + NAMES[1] + '", help="Subtensor network")'
LOOPBACK_DEFAULT_FILE = "tools/loop/config.py"
LOOPBACK_DEFAULT = "http" + SEP + "127.0.0.1:9944"
PUBLIC_HOSTS_FILE = "tools/loop/config.py"
PUBLIC_HOSTS_LINE_SHA256 = "6146baedfc21e3df97ba03b515e192a1d7a372863047d3f9f2f02f6d99f7e2f2"
FIXTURE_PLACEHOLDER = "archive-node-redacted"
FIXTURE_ENDPOINTS = frozenset({"https" + SEP + "entrypoint-" + NAMES[1] + "." + NAMES[0] + ":443", FIXTURE_PLACEHOLDER})


def line_sha256(line):
    return hashlib.sha256(line.rstrip("\r").encode("utf-8", "surrogateescape")).hexdigest()


def url_host(authority):
    """The host of a URL authority: after the last @, without the port; [v6] keeps its brackets."""
    host = authority.rsplit("@", 1)[-1]
    if host.startswith("["):
        host = host[:host.find("]") + 1] if "]" in host else host
    else:
        host = host.split(":", 1)[0]
    return host.rstrip(".").lower()


def fixture_text(data):
    """FIXTURE_ENDPOINT: (the parsed file without its top-level "endpoint" key, as text, and True
    when that key held a value that is not in FIXTURE_ENDPOINTS); (None, False) if the file is not
    one JSON object with no duplicate key (then the raw text is scanned)."""
    dup = []

    def pairs(items):
        keys = [k for k, _ in items]
        if len(keys) != len(set(keys)):
            dup.append(True)
        return dict(items)

    try:
        doc = json.loads(data.decode("utf-8"), object_pairs_hook=pairs)
    except ValueError:
        return None, False
    if dup or not isinstance(doc, dict):
        return None, False
    bad = "endpoint" in doc and doc["endpoint"] not in FIXTURE_ENDPOINTS
    doc.pop("endpoint", None)
    return json.dumps(doc, ensure_ascii=False, indent=0), bad


def findings_in(path, data):
    """Every node address in one tracked file, as 'path:line: what'."""
    text, where, bad_endpoint = None, path, False
    if path.startswith(FIXTURE_DIR) and path.endswith(".json"):
        text, bad_endpoint = fixture_text(data)
        if text is not None:  # line numbers below count lines of the re-serialized file
            where = f"{path} (parsed, top-level endpoint dropped)"
    if text is None:
        text = data.decode("utf-8", "replace")
    lines = text.split("\n")
    name_lines = list(enumerate(lines, 1))
    if path == SUBMIT_WORK:
        exempt = next((i for i, ln in name_lines if ln.rstrip("\r") == SUBMIT_WORK_LINE), None)
        name_lines = [(i, ln) for i, ln in name_lines if i != exempt]
    if path == PUBLIC_HOSTS_FILE:
        exempt = next((i for i, ln in name_lines if line_sha256(ln) == PUBLIC_HOSTS_LINE_SHA256), None)
        name_lines = [(i, ln) for i, ln in name_lines if i != exempt]
    out = []
    if bad_endpoint:
        out.append(f"{path}: the top-level endpoint is neither the public entrypoint nor {FIXTURE_PLACEHOLDER!r}")
    loopback_left = 1 if path == LOOPBACK_DEFAULT_FILE else 0
    for i, ln in enumerate(lines, 1):
        if WS_URL.search(ln):
            out.append(f"{where}:{i}: ws/wss URL")
        for m in HTTP_URL.finditer(ln):
            host = url_host(m.group(1))
            if loopback_left and m.group(0) == LOOPBACK_DEFAULT:
                loopback_left = 0
                continue
            if host not in ALLOWED_HOSTS:
                out.append(f"{where}:{i}: http(s) URL to host {host!r} (not allowed)")
    for i, ln in name_lines:
        for m in NAME_RE.finditer(ln):
            out.append(f"{where}:{i}: the string {m.group()!r}")
    return out


def scan_repo(root):
    """(number of tracked files, findings) for the git work tree at root."""
    p = subprocess.run(["git", "-C", root, "ls-files", "-z"], capture_output=True, check=True)
    paths = [x.decode() for x in p.stdout.split(b"\0") if x]
    out = []
    for path in paths:
        with open(os.path.join(root, path), "rb") as f:
            out.extend(findings_in(path, f.read()))
    return len(paths), out


def check_repo(test, root):
    """The check itself: at least one tracked file, and no finding."""
    n, found = scan_repo(root)
    test.assertGreater(n, 0, "git ls-files listed no file")
    test.assertEqual(found, [], "node address in a tracked file:\n" + "\n".join(found))


class NoNodeAddress(unittest.TestCase):
    def test_tracked_files_hold_no_node_address(self):
        check_repo(self, REPO)


class SelfTest(unittest.TestCase):
    """Planted addresses in a temp git repo (never in this repo's files)."""

    def setUp(self):
        self.root = tempfile.mkdtemp(prefix="node-address-test-")
        subprocess.run(["git", "init", "-q", self.root], check=True, capture_output=True)
        self.put("README.md", "clean\n")

    def tearDown(self):
        shutil.rmtree(self.root)

    def put(self, path, text, track=True):
        full = os.path.join(self.root, path)
        os.makedirs(os.path.dirname(full), exist_ok=True)
        with open(full, "w") as f:
            f.write(text)
        if track:
            subprocess.run(["git", "-C", self.root, "add", path], check=True, capture_output=True)

    def found(self):
        return scan_repo(self.root)[1]

    def assert_check_fails(self, expect):
        with self.assertRaises(AssertionError) as ctx:
            check_repo(self, self.root)
        self.assertIn(expect, str(ctx.exception))

    def test_clean_repo_passes(self):
        check_repo(self, self.root)

    def test_planted_ws_url_fails(self):
        self.put("tools/x.py", 'URL = "ws' + "s" + SEP + 'node.example:443"\n')
        self.assert_check_fails("tools/x.py:1: ws/wss URL")

    def test_planted_http_host_fails(self):
        for i, url in enumerate(("https" + SEP + "rpc.chain-node.org:443", "http" + SEP + "10.0.0.7:9944/",
                                 "HTTP" + SEP + "Archive.Example.Net", "https" + SEP + "github.com.evil.org/x")):
            with self.subTest(url=url):
                self.put(f"src/f{i}.rs", f"// {url}\n")
                self.assert_check_fails(f"src/f{i}.rs:1: http(s) URL to host")

    def test_userinfo_does_not_hide_the_host(self):
        self.put("a.toml", 'u = "https' + SEP + 'github.com@node-7.chain.org/"\n')
        self.assert_check_fails("host 'node-7.chain.org'")

    def test_planted_names_fail(self):
        self.put("doc.txt", "see " + NAMES[0].upper() + "\n")
        self.put("cfg.json", '{"network": "' + NAMES[1].capitalize() + '"}\n')
        found = self.found()
        self.assertEqual(len(found), 2, found)

    def test_allowed_hosts_pass(self):
        lines = [f"https{SEP}{h}/x" for h in sorted(ALLOWED_HOSTS)] + [f"http{SEP}[::1]:9944", f"https{SEP}u:p@node.example:443"]
        self.put("ok.md", "\n".join(lines) + "\n")
        check_repo(self, self.root)

    def test_untracked_file_is_not_read(self):
        self.put("scratch.txt", "ws" + SEP + "x\n", track=False)
        check_repo(self, self.root)

    def test_fixture_endpoint_dropped_only_at_top_level(self):
        for i, allowed in enumerate(sorted(FIXTURE_ENDPOINTS)):
            self.put(f"tests/fixtures/g/seed{i}.json", json.dumps({"endpoint": allowed, "kv": {}}))
        check_repo(self, self.root)
        addr = "ws" + "s" + SEP + "node-1.chain.org:443"
        self.put("tests/fixtures/g/nested.json", json.dumps({"meta": {"endpoint": addr}}))
        self.assert_check_fails("tests/fixtures/g/nested.json")

    def test_fixture_endpoint_must_be_an_allowed_value(self):
        for i, value in enumerate(("ws" + "s" + SEP + "node-1.chain.org:443", "my-archive.example:9944",
                                   FIXTURE_PLACEHOLDER + " ", "", None)):
            with self.subTest(i=i):
                self.put("tests/fixtures/g/seed.json", json.dumps({"endpoint": value, "kv": {}}))
                found = self.found()
                self.assertEqual(found, ["tests/fixtures/g/seed.json: the top-level endpoint is neither the "
                                         f"public entrypoint nor {FIXTURE_PLACEHOLDER!r}"])
        self.put("tests/fixtures/g/seed.json", json.dumps({"kv": {}}))  # no endpoint key: nothing to check
        check_repo(self, self.root)

    def test_fixture_exception_needs_the_fixture_path_and_json(self):
        addr = "wss" + SEP + "node-1.chain.org:443"
        self.put("tests/seed.json", json.dumps({"endpoint": addr}))
        self.put("tests/fixtures/g/seed.txt", json.dumps({"endpoint": addr}))
        found = self.found()
        self.assertEqual(sorted(f.split(":")[0] for f in found), ["tests/fixtures/g/seed.txt", "tests/seed.json"])

    def test_fixture_with_duplicate_key_loses_the_exception(self):
        addr = "wss" + SEP + "node-1.chain.org:443"
        self.put("tests/fixtures/g/dup.json", '{"endpoint": "' + addr + '", "endpoint": "x"}')
        self.assert_check_fails("tests/fixtures/g/dup.json:1: ws/wss URL")

    def test_submit_work_exception_is_one_exact_line(self):
        self.put(SUBMIT_WORK, "import argparse\n" + SUBMIT_WORK_LINE + "\n")
        check_repo(self, self.root)
        self.put(SUBMIT_WORK, SUBMIT_WORK_LINE + "\n" + SUBMIT_WORK_LINE + "\n")
        self.assert_check_fails(f"{SUBMIT_WORK}:2: the string")
        self.put(SUBMIT_WORK, SUBMIT_WORK_LINE + "\n# https" + SEP + "node-2.chain.org\n")
        self.assert_check_fails(f"{SUBMIT_WORK}:2: http(s) URL")
        self.put("tools/submit_work.py", SUBMIT_WORK_LINE + "\n")
        self.assert_check_fails("tools/submit_work.py:1: the string")

    def test_the_loopback_default_is_allowed_once_in_its_one_file(self):
        line = 'DEFAULT_NODE_URL = "' + LOOPBACK_DEFAULT + '"\n'
        self.put(LOOPBACK_DEFAULT_FILE, "# settings\n" + line)
        check_repo(self, self.root)
        self.put(LOOPBACK_DEFAULT_FILE, line + line)
        self.assert_check_fails(LOOPBACK_DEFAULT_FILE + ":2: http(s) URL to host '127.0.0.1'")
        for other in (LOOPBACK_DEFAULT + "5", LOOPBACK_DEFAULT.replace("127.0.0.1", "127.0.0.2"),
                      LOOPBACK_DEFAULT.replace("http", "https", 1)):
            with self.subTest(other=other):
                self.put(LOOPBACK_DEFAULT_FILE, 'DEFAULT_NODE_URL = "' + other + '"\n')
                self.assert_check_fails(LOOPBACK_DEFAULT_FILE + ":1: http(s) URL to host")
        self.put(LOOPBACK_DEFAULT_FILE, line)
        self.put("tools/loop/loop.py", line)
        self.assert_check_fails("tools/loop/loop.py:1: http(s) URL to host '127.0.0.1'")

    def public_hosts_line(self):
        """The pinned line, read from this repo's own config.py (this file does not hold it)."""
        with open(os.path.join(REPO, PUBLIC_HOSTS_FILE)) as f:
            hits = [ln for ln in f.read().split("\n") if line_sha256(ln) == PUBLIC_HOSTS_LINE_SHA256]
        self.assertEqual(len(hits), 1)
        self.assertEqual(len(NAME_RE.findall(hits[0])), 1)  # the domain once
        return hits[0] + "\n"

    def test_the_public_hosts_line_is_allowed_once_in_its_one_file(self):
        line = self.public_hosts_line()
        self.put(PUBLIC_HOSTS_FILE, "# settings\n" + line)
        check_repo(self, self.root)
        self.put(PUBLIC_HOSTS_FILE, line + line)
        found = self.found()
        self.assertEqual(sorted({f.split(": the string")[0] for f in found}), [PUBLIC_HOSTS_FILE + ":2"])
        self.assertEqual(len(found), 1)
        for changed in (line.replace(" = ", "  = "), line.replace('"', "'"), "# " + line):
            with self.subTest(changed=line_sha256(changed)[:12]):
                self.put(PUBLIC_HOSTS_FILE, changed)
                self.assert_check_fails(PUBLIC_HOSTS_FILE + ":1: the string")
        self.put(PUBLIC_HOSTS_FILE, line + "# also " + NAMES[1] + "\n")
        self.assertEqual(self.found(), [PUBLIC_HOSTS_FILE + ":2: the string " + repr(NAMES[1])])
        self.put(PUBLIC_HOSTS_FILE, line)
        self.put("tools/loop/loop.py", line)
        self.assert_check_fails("tools/loop/loop.py:1: the string")


if __name__ == "__main__":
    unittest.main()
