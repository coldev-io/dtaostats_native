"""A small JSON Schema checker, standard library only, for the features the native schema uses.

Supported: type (one name or a list), required, properties, patternProperties, additionalProperties
(false or a schema), $ref to "#/$defs/<name>", pattern, enum, const, items, minItems, maxItems,
minProperties, anyOf; title, description, format, $schema, $id and $defs are notes only. Any other
keyword makes the check fail, so the schema cannot quietly use a feature this checker skips.

Run: python3 tools/loop/schema_check.py <schema.json> <file.json> [<file.json> ...]
Prints one line per file and exits 1 when any file fails.
"""
import json
import re
import sys

NOTES = {"title", "description", "format", "$schema", "$id", "$defs"}
KNOWN = NOTES | {"type", "required", "properties", "patternProperties", "additionalProperties", "$ref", "pattern",
                 "enum", "const", "items", "minItems", "maxItems", "minProperties", "anyOf"}


def _is(value, name):
    if name == "object":
        return isinstance(value, dict)
    if name == "array":
        return isinstance(value, list)
    if name == "string":
        return isinstance(value, str)
    if name == "integer":
        return isinstance(value, int) and not isinstance(value, bool)
    if name == "number":
        return isinstance(value, (int, float)) and not isinstance(value, bool)
    if name == "boolean":
        return isinstance(value, bool)
    if name == "null":
        return value is None
    raise ValueError(f"unknown type name {name!r}")


def _same(a, b):
    """JSON equality: true is not 1, 1 is 1.0."""
    if isinstance(a, bool) or isinstance(b, bool):
        return isinstance(a, bool) and isinstance(b, bool) and a == b
    return a == b


def errors(schema, value, root=None, path="$"):
    """Every place where value breaks schema, as 'path: what' lines."""
    root = schema if root is None else root
    unknown = set(schema) - KNOWN
    if unknown:
        return [f"{path}: the schema uses keywords this checker does not know: {sorted(unknown)}"]
    if "$ref" in schema:
        ref = schema["$ref"]
        if not ref.startswith("#/$defs/"):
            return [f"{path}: unsupported $ref {ref}"]
        return errors(root["$defs"][ref[len("#/$defs/"):]], value, root, path)
    out = []
    if "type" in schema:
        names = schema["type"] if isinstance(schema["type"], list) else [schema["type"]]
        if not any(_is(value, n) for n in names):
            return [f"{path}: {type(value).__name__} is not {'/'.join(names)}"]
    if "const" in schema and not _same(value, schema["const"]):
        out.append(f"{path}: not the constant value")
    if "enum" in schema and not any(_same(value, e) for e in schema["enum"]):
        out.append(f"{path}: {value!r} is not one of {schema['enum']}")
    if "anyOf" in schema and not any(not errors(s, value, root, path) for s in schema["anyOf"]):
        out.append(f"{path}: matches none of anyOf")
    if isinstance(value, str) and "pattern" in schema and not re.search(schema["pattern"], value):
        out.append(f"{path}: {value[:40]!r} does not match {schema['pattern']}")
    if isinstance(value, list):
        if len(value) < schema.get("minItems", 0):
            out.append(f"{path}: fewer than {schema['minItems']} items")
        if "maxItems" in schema and len(value) > schema["maxItems"]:
            out.append(f"{path}: more than {schema['maxItems']} items")
        if "items" in schema:
            for i, item in enumerate(value):
                out += errors(schema["items"], item, root, f"{path}[{i}]")
    if isinstance(value, dict):
        if len(value) < schema.get("minProperties", 0):
            out.append(f"{path}: fewer than {schema['minProperties']} keys")
        for key in schema.get("required", []):
            if key not in value:
                out.append(f"{path}: missing required key {key!r}")
        props, patterns = schema.get("properties", {}), schema.get("patternProperties", {})
        extra = schema.get("additionalProperties", True)
        for key, item in value.items():
            where = f"{path}.{key}"
            matched = False
            if key in props:
                matched = True
                out += errors(props[key], item, root, where)
            for pat, sub in patterns.items():
                if re.search(pat, key):
                    matched = True
                    out += errors(sub, item, root, where)
            if not matched:
                if extra is False:
                    out.append(f"{where}: key not allowed")
                elif isinstance(extra, dict):
                    out += errors(extra, item, root, where)
    return out


def main(argv):
    if len(argv) < 3:
        print("usage: schema_check.py <schema.json> <file.json> [...]", file=sys.stderr)
        return 2
    with open(argv[1]) as f:
        schema = json.load(f)
    bad = 0
    for path in argv[2:]:
        with open(path) as f:
            found = errors(schema, json.load(f))
        bad += bool(found)
        print(f"{'FAIL' if found else 'OK'} {path}" + "".join(f"\n  {e}" for e in found[:20]))
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
