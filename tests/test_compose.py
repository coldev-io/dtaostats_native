"""The one-command start and its fake nodes, checked as files: no docker, no network.

  - docker-compose.yml passes every setting of tools/loop/config.py (DEFAULTS), then its eight
    modelling choices (CHOICES), to the loop, in config.py's order, and nothing else;
  - every name there is a bare name (passed only when the shell sets it, so config.py's default
    applies otherwise) except OUT_DIR and BIN, which are ${NAME:-<the Dockerfile's ENV value>}: the
    image's own path when the shell leaves them unset or empty;
  - both fake nodes (tools/drill/fake_node.py for the compose drill, tools/loop/fake_node.py for the
    loop tests) listen on 127.0.0.1 only, and refuse any other address in code and on the command line.

PyYAML is not in the standard library, so the compose file's environment block is read by the small
strict reader below; when PyYAML is installed, its reading of the whole file must give the same block.

Run: python3 -I -B tests/test_compose.py (tests/run.sh runs it under unshare -rn).
"""
import contextlib
import fcntl
import importlib.util
import io
import os
import re
import shlex
import socket
import struct
import sys
import unittest

TESTS = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.dirname(TESTS)
LOOP_DIR = os.path.join(REPO, "tools", "loop")
if LOOP_DIR not in sys.path:
    sys.path.insert(0, LOOP_DIR)
import config  # noqa: E402

COMPOSE = os.path.join(REPO, "docker-compose.yml")
DOCKERFILE = os.path.join(REPO, "Dockerfile")
SERVICE = "native"
IMAGE_PATHS = ("OUT_DIR", "BIN")  # the settings whose default comes from the image, not config.py
FAKE_NODES = {"drill": os.path.join(REPO, "tools", "drill", "fake_node.py"),
              "loop": os.path.join(LOOP_DIR, "fake_node.py")}


def read(path):
    with open(path) as f:
        return f.read()


def environment_block(text):
    """The service's environment block as an ordered {name: value}, None for a bare name. The block is
    the lines after the one '    environment:' line, up to the first line indented less than six
    spaces; each line in it is blank, a comment, or exactly six spaces then NAME: or NAME: value."""
    lines = text.splitlines()
    starts = [i for i, line in enumerate(lines) if line == "    environment:"]
    if len(starts) != 1:
        raise AssertionError(f"docker-compose.yml has {len(starts)} '    environment:' lines, not 1")
    env = {}
    for line in lines[starts[0] + 1:]:
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        indent = len(line) - len(line.lstrip(" "))
        if indent < 6:
            break
        m = re.fullmatch(r" {6}([A-Z][A-Z0-9_]*):(?:[ \t]+(.*?))?[ \t]*", line)
        if not m:
            raise AssertionError(f"an environment line this reader does not know: {line!r}")
        name, value = m.groups()
        if name in env:
            raise AssertionError(f"{name} is in the environment block twice")
        if value is not None and value.startswith("#"):
            value = None
        env[name] = value
    return env


def dockerfile_env(text):
    """The ENV settings of the Dockerfile's last stage (the runtime image), from ENV KEY=VALUE lines."""
    env = {}
    for line in text.splitlines():
        if line.startswith("FROM "):
            env = {}
        elif line.startswith("ENV "):
            if line.rstrip().endswith("\\"):
                raise AssertionError(f"an ENV line continued on the next line: {line!r}")
            for word in shlex.split(line[4:]):
                key, sep, value = word.partition("=")
                if not sep:
                    raise AssertionError(f"an ENV line not in KEY=VALUE form: {line!r}")
                env[key] = value
    return env


def load_fake_node(which):
    spec = importlib.util.spec_from_file_location(f"fake_node_{which}", FAKE_NODES[which])
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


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


class ComposeEnvironment(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.env = environment_block(read(COMPOSE))
        cls.image_env = dockerfile_env(read(DOCKERFILE))

    def test_every_setting_and_choice_is_passed_in_config_order_and_nothing_else(self):
        self.assertEqual(len(config.CHOICES), 8)
        self.assertEqual(list(self.env), list(config.DEFAULTS) + list(config.CHOICES))

    def test_every_setting_but_the_image_paths_is_a_bare_name(self):
        for name, value in self.env.items():
            if name not in IMAGE_PATHS:
                with self.subTest(name=name):
                    self.assertIsNone(value, f"{name} has a value in docker-compose.yml; config.py holds the defaults")

    def test_the_image_paths_fall_back_to_the_dockerfile_values_when_unset_or_empty(self):
        for name in IMAGE_PATHS:
            with self.subTest(name=name):
                image_value = self.image_env.get(name)
                self.assertTrue(image_value and image_value.startswith("/"), f"the Dockerfile ENV {name}={image_value!r}")
                # ${NAME:-x}, with the colon: x when NAME is unset and also when it is set but empty.
                self.assertEqual(self.env[name], "${%s:-%s}" % (name, image_value))

    def test_the_image_binary_path_is_where_the_dockerfile_copies_the_binary(self):
        text = read(DOCKERFILE)
        workdir = re.findall(r"^WORKDIR (\S+)$", text.split("\nFROM ")[-1], re.M)
        copies = re.findall(r"^COPY --from=build \S+ (\S+)$", text, re.M)
        self.assertEqual(len(workdir), 1)
        self.assertEqual(len(copies), 1)
        self.assertEqual(os.path.join(workdir[0], copies[0]), self.image_env["BIN"])

    @unittest.skipUnless(importlib.util.find_spec("yaml"), "PyYAML is not installed")
    def test_pyyaml_reads_the_same_environment_block(self):
        import yaml
        whole = yaml.safe_load(read(COMPOSE))
        self.assertEqual(list(whole["services"]), [SERVICE])
        self.assertEqual(whole["services"][SERVICE]["environment"], self.env)

    def test_the_reader_refuses_what_it_does_not_know(self):
        good = "    environment:\n      A:\n      # note\n\n      B: ${B:-/x}\n    volumes:\n      - d:/d\n"
        self.assertEqual(environment_block(good), {"A": None, "B": "${B:-/x}"})
        for bad in ("    environment:\n      - A=1\n", "    environment:\n      A:\n      A:\n",
                    "    environment:\n        A:\n", "x: 1\n"):
            with self.subTest(bad=bad), self.assertRaises(AssertionError):
                environment_block(bad)


class FakeNodeBind(unittest.TestCase):
    def test_the_bind_address_is_loopback(self):
        for which in FAKE_NODES:
            with self.subTest(node=which):
                self.assertEqual(load_fake_node(which).BIND, "127.0.0.1")

    def test_serve_refuses_any_other_address(self):
        for which in FAKE_NODES:
            node = load_fake_node(which)
            for bind in ("0.0.0.0", "", "::", "127.0.0.2", "localhost"):
                with self.subTest(node=which, bind=bind), self.assertRaises(ValueError):
                    node.serve(None, 0, bind=bind)

    def test_the_command_line_refuses_any_other_address(self):
        missing = os.path.join(TESTS, "no-such-seed.json")  # never read: the address is checked first
        for which in FAKE_NODES:
            node = load_fake_node(which)
            for bind in ("0.0.0.0", "::"):
                with self.subTest(node=which, bind=bind):
                    err = io.StringIO()
                    with contextlib.redirect_stderr(err), contextlib.redirect_stdout(io.StringIO()) as out:
                        rc = node.main(["--seed", missing, "--port", "0", "--bind", bind])
                    self.assertEqual(rc, 2)
                    self.assertTrue(err.getvalue().startswith("REFUSED: the fake node listens on 127.0.0.1 only"),
                                    err.getvalue())
                    self.assertEqual(out.getvalue(), "")

    def test_a_server_from_serve_listens_on_loopback(self):
        try:
            loopback_up()
        except OSError as e:
            self.skipTest(f"the loopback interface cannot be brought up here: {e}")
        for which in FAKE_NODES:
            with self.subTest(node=which):
                server = load_fake_node(which).serve(None, 0)
                try:
                    self.assertEqual(server.server_address[0], "127.0.0.1")
                finally:
                    server.server_close()


if __name__ == "__main__":
    unittest.main(verbosity=2)
