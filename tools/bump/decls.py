"""Check the storage items we read against subtensor's own storage declarations.

The recorder (tools/fixture/record_seed.py) builds every storage key from a line of an items
file: pallet, item, kind (VALUE / MAP / DMAP), hasher and key type. The replay reads the same
fields from the decls files next to each fixture. Those fields were copied from subtensor's
storage declarations at the pinned revision. When subtensor moves, a declaration can change
its hasher or key type, or disappear; the keys we build would then be wrong without any error.

This script reads subtensor's source tree at the new revision (a directory, for example from
`git archive`), finds each item's declaration and derives the kind, hashers and key types again.
For every given file it writes the re-derived file under --out-dir (same relative path) and
prints one line per item that is not unchanged. It runs nothing and needs no network.

Items of a pallet whose source is not in subtensor's tree (System, Balances, Scheduler: their
source is in polkadot-sdk) and lines already marked SKIP cannot be re-derived here. They are
kept as they are, each is printed as a "DECLS UNCHECKED" line and counted as unchecked in the
summary, and their pallet must still be in the runtime. A person checks them when the
polkadot-sdk revision moves.

Usage: python3 -I -B decls.py --tree <subtensor source root> --out-dir <dir> <file>...
  (each file's path relative to the current directory is its path under --out-dir)
Exit 0 when every item is unchanged or only moved within the source, 1 when an item changed,
is gone or cannot be read (the bump stops), 2 when the check cannot finish (a missing source
directory, an items file that cannot be read, or a source shape the parser does not know): one
"DECLS ERROR" line says which. Exit 2 is not a result: the declarations were not checked.
"""
import argparse
import hashlib
import os
import re
import sys

# Runtime pallet name -> (crate name in the runtime, source directory in subtensor's tree).
PALLETS = {
    "SubtensorModule": ("pallet_subtensor", "pallets/subtensor/src"),
    "Swap": ("pallet_subtensor_swap", "pallets/swap/src"),
    "AlphaAssets": ("pallet_alpha_assets", "pallets/alpha-assets/src"),
    "MevShield": ("pallet_shield", "pallets/shield/src"),
}
RUNTIME = "runtime/src/lib.rs"
STORAGE_KINDS = ("StorageValue", "StorageMap", "StorageDoubleMap", "StorageNMap",
                 "CountedStorageMap", "CountedStorageNMap")


def generic_args(text, start):
    """Split the top-level arguments of the generic list that opens at text[start] == '<'."""
    depth, i, args, cur = 0, start, [], ""
    while i < len(text):
        c = text[i]
        if c == "<":
            depth += 1
            if depth == 1:
                i += 1
                continue
        elif c == ">" and text[i - 1] != "-":
            depth -= 1
            if depth == 0:
                args.append(cur.strip())
                return args
        elif c == "," and depth == 1:
            args.append(cur.strip())
            cur = ""
            i += 1
            continue
        if depth >= 1:
            cur += c
        i += 1
    return None


def strip_comments(s):
    s = re.sub(r"/\*.*?\*/", " ", s, flags=re.S)
    return re.sub(r"//[^\n]*", " ", s)


def norm(a):
    return " ".join(strip_comments(a).split())


def attributes_above(text, pos):
    """The attribute lines directly above the declaration at pos (doc comments are skipped)."""
    lines = text[:pos].split("\n")
    lines.pop()  # the start of the declaration's own line
    attrs = []
    while lines:
        ln = lines.pop().strip()
        if not ln or ln.startswith("//"):
            continue
        if ln.startswith("#["):
            attrs.append(ln)
            continue
        break
    return attrs


def source_files(base):
    """The .rs files under base, in a fixed order, without test directories."""
    out = []
    for dp, dns, fs in os.walk(base):
        dns.sort()
        rel = os.path.relpath(dp, base)
        if any(part.startswith("tests") for part in rel.split(os.sep)):
            continue
        out.extend(os.path.join(dp, f) for f in sorted(fs) if f.endswith(".rs"))
    return out


class Tree:
    def __init__(self, root):
        self.root = root
        self.cache = {}

    def texts(self, base):
        if base not in self.cache:
            files = []
            for p in source_files(os.path.join(self.root, base)):
                with open(p, encoding="utf-8", errors="replace") as f:
                    files.append((os.path.relpath(p, self.root), f.read()))
            self.cache[base] = files
        return self.cache[base]

    def declarations(self, base, item):
        """Every `pub type <item>... = <storage kind><...>` under base, as dicts."""
        pat = re.compile(r"(?m)^[ \t]*pub(?:\([^)]*\))?[ \t]+type[ \t]+" + re.escape(item) + r"\b")
        kind_re = re.compile(r"\s*=\s*(?:\w+::)*(\w+)\s*<")
        found = []
        for rel, text in self.texts(base):
            for m in pat.finditer(text):
                i = m.end()
                while i < len(text) and text[i].isspace():
                    i += 1
                if i < len(text) and text[i] == "<":
                    depth = 0
                    while i < len(text):
                        depth += {"<": 1, ">": -1}.get(text[i], 0)
                        i += 1
                        if depth == 0:
                            break
                k = kind_re.match(text, i)
                if not k or k.group(1) not in STORAGE_KINDS:
                    continue
                args = generic_args(text, k.end() - 1)
                if args is None:
                    continue
                attrs = attributes_above(text, m.start())
                found.append({
                    "kind": k.group(1), "args": [norm(a) for a in args], "file": rel,
                    "line": text.count("\n", 0, m.start()) + 1,
                    "storage": any(a.replace(" ", "").startswith("#[pallet::storage]") for a in attrs),
                    "prefix_attr": any("storage_prefix" in a for a in attrs),
                })
        return found


def fields_of(decl):
    """(kind, hashers, key types) as the items files write them, and None; or None and why not."""
    kind, a = decl["kind"], decl["args"]
    if any("=" in x for x in a):
        return None, f"{kind} uses named generic arguments"
    try:
        if kind == "StorageValue":
            return ("VALUE", "-", "-"), None
        if kind in ("StorageMap", "CountedStorageMap"):
            return ("MAP", a[1], a[2]), None
        if kind == "StorageDoubleMap":
            return ("DMAP", f"{a[1]},{a[3]}", f"{a[2]},{a[4]}"), None
        if kind in ("StorageNMap", "CountedStorageNMap"):
            keys = re.findall(r"NMapKey\s*<\s*([^,<>]+?)\s*,\s*([^<>]+?)\s*>", a[1])
            if not keys:
                return None, f"{kind} key tuple not read"
            return ("NMAP", ",".join(h for h, _ in keys), ",".join(k for _, k in keys)), None
    except IndexError:
        return None, f"{kind} with too few generic arguments"
    return None, f"{kind} not handled"


def derive(tree, pallet, item):
    """-> (fields, file, line, problem). A CounterFor<X> item is the counter of a counted map X."""
    base = PALLETS[pallet][1]
    decls = tree.declarations(base, item)
    counter = False
    if not decls and item.startswith("CounterFor"):
        decls = [d for d in tree.declarations(base, item[len("CounterFor"):])
                 if d["kind"].startswith("Counted")]
        counter = True
    if not decls:
        return None, None, None, "GONE"
    # A declaration under #[pallet::storage] wins over a storage alias of the same name.
    pick = [d for d in decls if d["storage"]] or decls
    results = {(("VALUE", "-", "-"), None) if counter else fields_of(d) for d in pick}
    if len(results) > 1:
        where = ", ".join(f"{d['file']}:{d['line']}" for d in pick)
        return None, None, None, f"AMBIGUOUS ({len(pick)} declarations that differ: {where})"
    d = pick[0]
    f, why = results.pop()
    if d["prefix_attr"]:
        return None, d["file"], d["line"], "RENAMED (its storage name is set by a storage_prefix attribute)"
    if f is None:
        return None, d["file"], d["line"], f"UNREAD ({why})"
    return f, d["file"], d["line"], None


def runtime_pallets(root):
    """Pallet name -> crate path, from construct_runtime! in the runtime's lib.rs."""
    with open(os.path.join(root, RUNTIME), encoding="utf-8") as f:
        text = f.read()
    m = re.search(r"construct_runtime!\s*\(", text)
    if not m:
        return None
    depth, i = 1, m.end()
    while i < len(text) and depth:
        depth += {"(": 1, ")": -1}.get(text[i], 0)
        i += 1
    body = strip_comments(text[m.end():i - 1])
    return dict(re.findall(r"(?m)^\s*(\w+)\s*:\s*([\w:]+)\s*(?:=\s*\d+\s*)?,?\s*$", body))


def sha12(path):
    with open(path, "rb") as f:
        return hashlib.sha256(f.read()).hexdigest()[:12]


def check_file(tree, path, out_path, rt, counts, problems):
    """Re-derive one items or decls file into out_path; count and collect what differs."""
    with open(path, encoding="utf-8") as f:
        lines = f.read().split("\n")
    out = []
    for ln in lines:
        body = ln.split("#", 1)[0]
        t = body.split()
        if len(t) < 2:
            out.append(ln)
            continue
        pallet, item = t[0], t[1]
        name = f"{pallet}.{item}"
        if pallet not in rt:
            problems.append(f"DECLS PALLET_GONE {name} ({path}): the runtime has no pallet named "
                            f"{pallet}. Find its new name in construct_runtime! ({RUNTIME}).")
            out.append(ln)
            continue
        if pallet not in PALLETS or (len(t) > 2 and t[2] == "SKIP"):
            counts["unchecked"] += 1
            why = ("the line is marked SKIP" if len(t) > 2 and t[2] == "SKIP" else
                   f"the source of pallet {pallet} is not in subtensor's tree (it is in polkadot-sdk)")
            print(f"DECLS UNCHECKED {name} ({path}): not re-derived, {why}; kept as it is. Check it "
                  "by hand when that source moves.")
            out.append(ln)
            continue
        crate = PALLETS[pallet][0]
        if rt[pallet].split("::")[-1] != crate:
            problems.append(f"DECLS PALLET_MOVED {name} ({path}): pallet {pallet} is now "
                            f"{rt[pallet]}, not {crate}. Check which source holds its storage.")
            out.append(ln)
            continue
        have = tuple((t[2:5] + ["-", "-", "-"])[:3])
        where_old = t[5] if len(t) > 5 else ""
        f, wfile, wline, why = derive(tree, pallet, item)
        if why == "GONE":
            problems.append(f"DECLS GONE {name} ({path}): no storage declaration named {item} under "
                            f"{PALLETS[pallet][1]}. It was renamed or removed: find what replaced "
                            "it, then fix the items and decls files by hand.")
            out.append(ln)
            continue
        if why:
            at = "" if wfile is None else f" at {wfile}:{wline}"
            problems.append(f"DECLS {why.split(' ', 1)[0]} {name} ({path}): {why}{at}. Read the "
                            "declaration and fix the items and decls files by hand.")
            out.append(ln)
            continue
        where_new = f"{wfile}:{wline}" if ":" in where_old else wfile
        if f != have:
            problems.append(f"DECLS CHANGED {name} ({path}): {' '.join(have)} -> {' '.join(f)} at "
                            f"{wfile}:{wline}. Keys built from the old fields would be wrong: check "
                            "the declaration, fix the items and decls files, and record new golden "
                            "pairs.")
            out.append(ln)
            continue
        new = " ".join([pallet, item, *f, where_new, *t[6:]])
        if "#" in ln:
            new += ln[len(body.rstrip()):]
        if where_new != where_old:
            counts["moved"] += 1
            print(f"DECLS MOVED {name} ({path}): {where_old} -> {where_new} "
                  "(same kind, hasher and key type)")
        else:
            counts["same"] += 1
        out.append(new)
    os.makedirs(os.path.dirname(out_path) or ".", exist_ok=True)
    with open(out_path, "w", encoding="utf-8") as f:
        f.write("\n".join(out))


def main(argv=None):
    ap = argparse.ArgumentParser(description="Re-derive the storage decls from subtensor's source.")
    ap.add_argument("--tree", required=True, help="subtensor's source tree at the new revision")
    ap.add_argument("--out-dir", required=True, help="where the re-derived files are written")
    ap.add_argument("files", nargs="+")
    a = ap.parse_args(argv)
    try:
        return check(a)
    except (OSError, UnicodeDecodeError) as e:
        print(f"DECLS ERROR cannot read an input: {type(e).__name__}: {e}")
        return 2
    except Exception as e:  # the parser met a source or items line it does not know: no result
        print(f"DECLS ERROR the parser could not read the sources or an items file (a shape it does "
              f"not know?): {type(e).__name__}: {e}")
        return 2


def check(a):
    for base in [p[1] for p in PALLETS.values()] + [RUNTIME]:
        if not os.path.exists(os.path.join(a.tree, base)):
            print(f"DECLS ERROR {base} is not in {a.tree}")
            return 2
    rt = runtime_pallets(a.tree)
    if not rt:
        print(f"DECLS ERROR no construct_runtime! in {RUNTIME}")
        return 2
    tree = Tree(a.tree)
    counts = {"same": 0, "moved": 0, "unchecked": 0}
    problems = []
    for path in a.files:
        out_path = os.path.join(a.out_dir, os.path.relpath(path))
        check_file(tree, path, out_path, rt, counts, problems)
        same = sha12(path) == sha12(out_path)
        print(f"DECLS_FILE {os.path.relpath(path)} current={sha12(path)} rederived={sha12(out_path)} "
              f"{'byte-equal' if same else 'differs'}")
    for p in problems:
        print(p)
    print(f"DECLS_SUMMARY files={len(a.files)} unchanged={counts['same']} moved={counts['moved']} "
          f"unchecked={counts['unchecked']} problems={len(problems)}")
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
