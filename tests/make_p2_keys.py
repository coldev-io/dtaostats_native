"""Write tests/fixtures/p2-keys.json: the key names the Python program writes, read from its writer.

Usage: python3 -I -B tests/make_p2_keys.py <writer.py source file> <commit> > tests/fixtures/p2-keys.json
The source is read as text and parsed (never imported or run): LEGACY_KEYS and OBSERVED_KEYS, the row
dict and the meta dict that render_json builds, in order. A meta entry spread from a call the source
alone cannot list (such as **sim.meta()) is kept as that text, "**sim.meta()", where it stands. The
output records the commit and the sha12 (first 12 hex of the sha256) of the source file, so the fixture
can be refreshed and compared later.
"""
import ast
import hashlib
import json
import sys


def constant_tuple(node):
    if not isinstance(node, ast.Tuple) or not all(isinstance(e, ast.Constant) for e in node.elts):
        raise ValueError("not a tuple of constants")
    return [e.value for e in node.elts]


def main(argv):
    path, commit = argv[1], argv[2]
    with open(path, "rb") as f:
        data = f.read()
    tree = ast.parse(data.decode("utf-8"))
    tuples = {}
    for node in tree.body:
        if isinstance(node, ast.Assign) and len(node.targets) == 1 and isinstance(node.targets[0], ast.Name):
            if node.targets[0].id in ("LEGACY_KEYS", "OBSERVED_KEYS"):
                tuples[node.targets[0].id] = constant_tuple(node.value)
    meta, top, row = None, ["time", "block"], ["observed"]
    for node in ast.walk(tree):
        if isinstance(node, ast.FunctionDef) and node.name == "render_json":
            for sub in ast.walk(node):
                if (isinstance(sub, ast.Assign) and isinstance(sub.targets[0], ast.Name)
                        and sub.targets[0].id == "row" and isinstance(sub.value, ast.Dict)):
                    row = [k.value for k in sub.value.keys if k is not None]  # after **legacy
                if (isinstance(sub, ast.Assign) and isinstance(sub.targets[0], ast.Subscript)
                        and isinstance(sub.targets[0].slice, ast.Constant) and sub.targets[0].slice.value == "meta"
                        and isinstance(sub.value, ast.Dict)):
                    meta = []
                    for k, v in zip(sub.value.keys, sub.value.values):
                        if k is None and isinstance(v, ast.DictComp):  # **{key: run[key] for key in (...)}
                            meta += constant_tuple(v.generators[0].iter)
                        elif k is None:  # **sim.meta(): its keys are not in this source
                            meta.append("**" + ast.unparse(v))
                        else:
                            meta.append(k.value)
                if (isinstance(sub, ast.Call) and isinstance(sub.func, ast.Attribute) and sub.func.attr == "update"
                        and isinstance(sub.func.value, ast.Name) and sub.func.value.id == "doc"):
                    top += [kw.arg for kw in sub.keywords]
    if meta is None or set(tuples) != {"LEGACY_KEYS", "OBSERVED_KEYS"}:
        raise SystemExit("the writer source does not have the expected shape")
    out = {
        "about": "The key names the Python program writes in dtaostats.json, read from its writer source. "
                 "Row keys: today's 15 keys in order, then the keys after them in its row. "
                 "Made by tests/make_p2_keys.py.",
        "source": {"repository": "dtaostats_python", "commit": commit, "file": "dtaostats/writer.py",
                   "sha12": hashlib.sha256(data).hexdigest()[:12]},
        "legacy_keys": tuples["LEGACY_KEYS"],
        "row_keys": tuples["LEGACY_KEYS"] + row,
        "observed_keys": tuples["OBSERVED_KEYS"],
        "meta_keys": meta,
        "top_level_keys": top + ["next", "meta"],
    }
    sys.stdout.write(json.dumps(out, indent=1) + "\n")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
