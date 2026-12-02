"""Rewrite our Cargo.toml for a new subtensor revision, and read the lock files the bump makes.

Our crate links subtensor's runtime as git dependencies at one pinned revision. Its Cargo.toml
has two generated parts, and this script regenerates both from subtensor's root Cargo.toml at
the new revision; every other line, comment and section stays as it is.

1. Dependencies. A dependency on subtensor's repo moves to the new revision. A git dependency
   that subtensor's [workspace.dependencies] also lists (polkadot-sdk crates, substrate-fixed)
   takes subtensor's git URL and pin. A git dependency subtensor does not list follows the
   crates that came from the same source (old URL and pin -> the new one).
2. The [patch] tables, from the marker comment line to the end of the file. They follow
   subtensor's own [patch] tables, with two changes:
   - an entry that points at a path inside subtensor's repo (its vendor/ crates) points at
     subtensor's repo by git at the new revision instead (cargo finds the crate by name there);
   - an entry our crate graph does not use is left out. Which entries are unused comes from a
     trial: a Cargo.toml with every entry, resolved by cargo against subtensor's Cargo.lock,
     records the unused ones as [[patch.unused]] in the lock it writes.

Subcommands (Python standard library only, no network):
  vendor-paths --upstream U              the path entries' directories, one per line
  trial --ours C --upstream U --sha S --vendor V --out F
                                         our Cargo.toml with every patch entry (the trial)
  final --ours C --upstream U --sha S --vendor V --unused-from L --out F
                                         our new Cargo.toml without the entries L lists unused
  unused <Cargo.lock>                    print the patch entries a lock lists as unused
  lockdiff <old Cargo.lock> <new Cargo.lock>
                                         package counts: kept, added, removed
U is subtensor's root Cargo.toml at the new revision, S that revision (40 hex), and V a
directory holding <path>/Cargo.toml for each path entry (see vendor-paths).
Exit 0 on success, 1 when the manifest cannot be regenerated safely, 2 when an input cannot be
read (a missing file, a file that is not TOML); in both cases one line "MANIFEST STOP ..." says why.
"""
import argparse
import os
import posixpath
import re
import sys
import textwrap
import tomllib

MARKER_RE = re.compile(r"^# ---- subtensor/Cargo\.toml \(rev [0-9a-f]+\) \[patch\] entries that our graph uses ----$")
DEP_TABLES = ("dependencies", "dev-dependencies", "build-dependencies")
PIN_KEYS = ("rev", "tag", "branch")
BARE_KEY = re.compile(r"[A-Za-z0-9_-]+")


class Refuse(Exception):
    pass


def load_toml(path):
    with open(path, "rb") as f:
        return tomllib.load(f)


def toml_str(s):
    return '"' + s.replace("\\", "\\\\").replace('"', '\\"') + '"'


def toml_key(k):
    return k if BARE_KEY.fullmatch(k) else toml_str(k)


def toml_value(v):
    if isinstance(v, bool):
        return "true" if v else "false"
    if isinstance(v, int):
        return str(v)
    if isinstance(v, str):
        return toml_str(v)
    if isinstance(v, list):
        return "[" + ", ".join(toml_value(x) for x in v) + "]"
    raise Refuse(f"cannot write the value {v!r} in a patch entry")


def entry_line(key, spec):
    return f"{toml_key(key)} = {{ " + ", ".join(f"{toml_key(k)} = {toml_value(v)}" for k, v in spec.items()) + " }"


def norm_url(u):
    return u.rstrip("/").removesuffix(".git").lower()


def pin_of(spec):
    """(kind, value) of a git dependency's pin, or (None, None) for the default branch."""
    for k in PIN_KEYS:
        if k in spec:
            return k, spec[k]
    return None, None


# ---- our dependencies ----------------------------------------------------------------------

def dep_tables(doc):
    """(table name as in the file, table) for every dependency table of our manifest."""
    out = [(t, doc[t]) for t in DEP_TABLES if t in doc]
    for tgt, body in doc.get("target", {}).items():
        out += [(f"target.{tgt}.{t}", body[t]) for t in DEP_TABLES if t in body]
    return out


def subtensor_url(ours):
    spec = ours.get("dependencies", {}).get("node-subtensor-runtime")
    if not isinstance(spec, dict) or "git" not in spec:
        raise Refuse("our Cargo.toml has no git dependency on node-subtensor-runtime")
    return spec["git"]


def plan_deps(ours, up, sha):
    """-> {name: (url, pin kind, pin value)} for every git dependency, and note lines."""
    st_url = subtensor_url(ours)
    ws = up.get("workspace", {}).get("dependencies", {})
    by_pkg = {}
    for k, v in ws.items():
        by_pkg.setdefault(v.get("package", k) if isinstance(v, dict) else k, k)
    new, follow, notes, deferred = {}, {}, [], []
    for table, deps in dep_tables(ours):
        for name, spec in deps.items():
            if not isinstance(spec, dict):
                continue
            pkg = spec.get("package", name)
            u = ws.get(name) if name in ws else ws.get(by_pkg.get(pkg, ""))
            if "git" not in spec:
                if "version" in spec and isinstance(u, (dict, str)):
                    uv = u if isinstance(u, str) else u.get("version")
                    if uv and uv != spec["version"]:
                        notes.append(f"{name} {spec['version']} (subtensor: {uv})")
                continue
            old = (spec["git"], *pin_of(spec))
            if norm_url(spec["git"]) == norm_url(st_url):
                if not isinstance(u, dict) or "path" not in u:
                    raise Refuse(f"our dependency {name} is not a crate of subtensor's workspace at "
                                 f"{sha[:12]}: it was renamed or removed; find its new name")
                new[name] = (spec["git"], "rev", sha)
            elif isinstance(u, dict) and "git" in u:
                new[name] = (u["git"], *pin_of(u))
                follow.setdefault(old, set()).add(new[name])
            else:
                deferred.append((name, old))
    for name, old in deferred:
        targets = follow.get(old, set())
        if len(targets) > 1:
            raise Refuse(f"our dependency {name} comes from {old[0]} at {old[2]}, and subtensor now "
                         "takes crates of that source from more than one place: pick one by hand")
        new[name] = targets.pop() if targets else old
    return st_url, new, notes


def rewrite_deps(head, ours, new):
    """Rewrite the git URL and pin of each dependency line in head (the text above the marker)."""
    out, table, seen = [], None, set()
    names = {t for t, _ in dep_tables(ours)}
    for ln in head.split("\n"):
        h = re.match(r"^\s*\[([^\[\]]+)\]\s*(#.*)?$", ln)
        if h:
            table = h.group(1).strip()
        m = re.match(r"^(\s*)([A-Za-z0-9_-]+)(\s*=\s*\{)(.*)(\}\s*(?:#.*)?)$", ln)
        if m and table in names and m.group(2) in new and "git" in m.group(4):
            name, body = m.group(2), m.group(4)
            url, kind, val = new[name]
            body = re.sub(r'(\bgit\s*=\s*)"[^"]*"', lambda x: x.group(1) + toml_str(url), body, count=1)
            pin = re.search(r'\b(rev|tag|branch)(\s*=\s*)"[^"]*"', body)
            if pin and kind:
                body = body[:pin.start()] + kind + pin.group(2) + toml_str(val) + body[pin.end():]
            elif pin:
                body = re.sub(r',\s*\b(rev|tag|branch)\s*=\s*"[^"]*"', "", body, count=1)
            elif kind:
                body = re.sub(r'(\bgit\s*=\s*"[^"]*")', lambda x: f"{x.group(1)}, {kind} = {toml_str(val)}", body, count=1)
            ln = m.group(1) + name + m.group(3) + body + m.group(5)
            seen.add(name)
        out.append(ln)
    missing = sorted(set(new) - seen)
    if missing:
        raise Refuse("these git dependencies are not one-line inline tables, edit them by hand: "
                     + ", ".join(missing))
    return "\n".join(out)


# ---- the patch tables ------------------------------------------------------------------------

def split_marker(text):
    lines = text.split("\n")
    idx = [i for i, ln in enumerate(lines) if MARKER_RE.match(ln)]
    if len(idx) != 1:
        raise Refuse("our Cargo.toml needs exactly one marker line '# ---- subtensor/Cargo.toml (rev "
                     "...) [patch] entries that our graph uses ----' above the [patch] tables")
    i = idx[0]
    tail = lines[i + 1:]
    for ln in tail:
        h = re.match(r"^\s*\[([^\]]+)\]", ln)
        if h and not h.group(1).strip().startswith("patch"):
            raise Refuse(f"the table [{h.group(1)}] sits below the marker; only [patch] tables may")
    return "\n".join(lines[:i]) + "\n", tail


def old_comments(tail):
    """Comment lines directly above each [patch] table header below the marker."""
    out, pending = {}, []
    for ln in tail:
        s = ln.strip()
        if s.startswith("#"):
            pending.append(ln)
            continue
        h = re.match(r"^\[patch\.(.+)\]$", s)
        if h:
            key = h.group(1)
            out[tomllib.loads(f"[x.{key}]\n")["x"].popitem()[0]] = pending
        pending = []
    return out


def path_sentence(names, in_vendor):
    n = len(names)
    joined = names[0] if n == 1 else ", ".join(names[:-1]) + " and " + names[-1]
    where = "in its vendor/" if in_vendor else "in its own tree"
    if n == 1:
        s = f"subtensor patches {joined} with a path crate {where}; here it comes from subtensor's own repo at the same rev."
    else:
        both = "both" if n == 2 else f"all {n}"
        s = f"subtensor patches {joined} with path crates {where}; here {both} come from subtensor's own repo at the same rev."
    return textwrap.wrap(s, width=96, initial_indent="# ", subsequent_indent="# ",
                         break_on_hyphens=False, break_long_words=False)


def is_path_sentence(lines):
    text = " ".join(ln.strip().lstrip("#").strip() for ln in lines)
    return text.startswith("subtensor patches ") and " path crate" in text


def vendor_paths(up):
    """The directories of subtensor's path patch entries, each a plain relative path inside its repo."""
    out = []
    for table, entries in up.get("patch", {}).items():
        if not isinstance(entries, dict):
            raise Refuse(f"[patch.{table}] is not a table")
        for key, spec in entries.items():
            if not (isinstance(spec, dict) and "path" in spec):
                continue
            p = spec["path"]
            n = posixpath.normpath(p) if isinstance(p, str) else ""
            if (not n or n == "." or n.startswith("/") or n == ".." or n.startswith("../")
                    or "\\" in n or "\n" in n):
                raise Refuse(f"patch entry {table}.{key} has the path {p!r}, which is not a directory "
                             "inside subtensor's repo; edit it by hand")
            out.append(n)
    return out


def upstream_patches(up, st_url, sha, vendor):
    """[(table, [(key, spec, source base, pinned version or None, converted)])] in subtensor's order."""
    out = []
    vendor_paths(up)
    for table, entries in up.get("patch", {}).items():
        rows, pkgs = [], {}
        for key, spec in entries.items():
            if isinstance(spec, dict) and "path" in spec:
                pkgs.setdefault(spec.get("package", key), []).append(key)
        for key, spec in entries.items():
            if not isinstance(spec, dict):
                raise Refuse(f"patch entry {table}.{key} is not an inline table")
            version, converted = None, False
            if "path" in spec:
                converted = True
                path = spec["path"]
                if len(pkgs[spec.get("package", key)]) > 1:
                    mf = os.path.join(vendor, path, "Cargo.toml")
                    if not os.path.exists(mf):
                        raise Refuse(f"{mf} is missing: extract it from subtensor at {sha[:12]}")
                    version = load_toml(mf).get("package", {}).get("version")
                    if not isinstance(version, str):
                        raise Refuse(f"{path}/Cargo.toml gives no plain version; pin {key} by hand")
                new = {"git": st_url, "rev": sha}
                new.update((k, v) for k, v in spec.items() if k != "path")
                if version:
                    new["version"] = "=" + version
                spec = new
            elif "git" not in spec:
                raise Refuse(f"patch entry {table}.{key} has neither git nor path; edit it by hand")
            kind, val = pin_of(spec)
            base = "git+" + spec["git"] + (f"?{kind}={val}" if kind else "")
            rows.append((key, spec, base, version, converted))
        out.append((table, rows))
    return out


def render_patches(tables, comments, sha, keep):
    lines = [f"# ---- subtensor/Cargo.toml (rev {sha[:8]}) [patch] entries that our graph uses ----"]
    first = True
    for table, rows in tables:
        rows = [r for r in rows if keep(table, r)]
        if not rows:
            continue
        if not first:
            lines.append("")
        first = False
        conv = [r for r in rows if r[4]]
        cmt = list(comments.get(table, []))
        if is_path_sentence(cmt) or (conv and not cmt):
            cmt = path_sentence([r[0] for r in conv], True) if conv else []
        lines += cmt
        lines.append(f"[patch.{toml_key(table)}]")
        lines += [entry_line(r[0], r[1]) for r in rows]
    return "\n".join(lines) + "\n"


def unused_set(lock_path):
    lock = load_toml(lock_path)
    return [(u["name"], u.get("version"), u.get("source", "")) for u in lock.get("patch", {}).get("unused", [])]


def build(a, mode):
    with open(a.ours, encoding="utf-8") as f:
        text = f.read()
    ours = tomllib.loads(text)
    up = load_toml(a.upstream)
    if not re.fullmatch(r"[0-9a-f]{40}", a.sha):
        raise Refuse("the subtensor revision must be a full 40-hex commit id")
    st_url, new, notes = plan_deps(ours, up, a.sha)
    head, tail = split_marker(text)
    head = rewrite_deps(head, ours, new)
    tables = upstream_patches(up, st_url, a.sha, a.vendor)
    comments = old_comments(tail)
    if mode == "trial":
        keep = lambda table, r: True  # noqa: E731
    else:
        unused = unused_set(a.unused_from)

        def keep(table, r):
            pkg = r[1].get("package", r[0])
            return not any(n == pkg and s.split("#", 1)[0] == r[2] and (r[3] is None or v == r[3])
                           for n, v, s in unused)
    out = head + render_patches(tables, comments, a.sha, keep)
    tomllib.loads(out)
    with open(a.out, "w", encoding="utf-8") as f:
        f.write(out)
    for name in sorted(new):
        url, kind, val = new[name]
        print(f"DEP {name} {url} {kind or 'default-branch'} {val or ''}".rstrip())
    total = sum(len(r) for _, r in tables)
    kept = sum(1 for t, rows in tables for r in rows if keep(t, r))
    print(f"PATCH tables={len(tables)} entries={total} kept={kept} left_out={total - kept} "
          f"path_entries_to_git={sum(1 for _, rows in tables for r in rows if r[4])}")
    if notes:
        print("NOTE registry requirements that differ from subtensor's (left as they are): " + ", ".join(notes))
    return 0


def lockdiff(old, new):
    def pk(p):
        return {(x["name"], x["version"], x.get("source", "path")) for x in load_toml(p).get("package", [])}
    a, b = pk(old), pk(new)
    print(f"LOCKDIFF old={len(a)} new={len(b)} kept={len(a & b)} added={len(b - a)} removed={len(a - b)}")
    for tag, s in (("added", b - a), ("removed", a - b)):
        for n, v, src in sorted(s)[:15]:
            print(f"  {tag} {n} {v} {src.split('#')[0]}")
    return 0


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    sub = ap.add_subparsers(dest="cmd", required=True)
    v = sub.add_parser("vendor-paths")
    v.add_argument("--upstream", required=True)
    for name in ("trial", "final"):
        p = sub.add_parser(name)
        for opt in ("--ours", "--upstream", "--sha", "--vendor", "--out"):
            p.add_argument(opt, required=True)
        if name == "final":
            p.add_argument("--unused-from", required=True)
    u = sub.add_parser("unused")
    u.add_argument("lock")
    d = sub.add_parser("lockdiff")
    d.add_argument("old")
    d.add_argument("new")
    a = ap.parse_args(argv)
    try:
        if a.cmd == "vendor-paths":
            for p in vendor_paths(load_toml(a.upstream)):
                print(p)
            return 0
        if a.cmd in ("trial", "final"):
            return build(a, a.cmd)
        if a.cmd == "unused":
            un = unused_set(a.lock)
            for n, ver, src in un:
                print(f"UNUSED {n} {ver} {src.split('#')[0]}")
            print(f"UNUSED_COUNT {len(un)}")
            return 1 if un else 0
        return lockdiff(a.old, a.new)
    except Refuse as e:
        print(f"MANIFEST STOP {e}")
        return 1
    except (OSError, UnicodeDecodeError, tomllib.TOMLDecodeError) as e:
        print(f"MANIFEST STOP cannot read an input: {type(e).__name__}: {e}")
        return 2
    except Exception as e:  # an input of an unexpected shape: stop with one line, never a traceback
        print(f"MANIFEST STOP an input has a shape this script does not handle: {type(e).__name__}: {e}")
        return 2


if __name__ == "__main__":
    sys.exit(main())
