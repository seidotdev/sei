"""Check the published schema against the same wire fixtures used by the Rust decoder, and against
what was published before: a client that was built for that must go on working.

The commit to compare with is $BASE, or else the main branch.
"""

import json
import os
import subprocess
import sys
from pathlib import Path

from jsonschema import Draft202012Validator

ROOT = Path(__file__).resolve().parents[1]
SCHEMA = "crates/sei-types/schema/sei-rpc-v1.json"
FIXTURES = "crates/sei-types/tests/fixtures/rpc.json"


def before(path: str):
    """The file as it was published, if it was."""
    for base in filter(None, (os.environ.get("BASE"), "origin/main")):
        shown = subprocess.run(["git", "show", f"{base}:{path}"], cwd=ROOT, capture_output=True)
        if shown.returncode == 0:
            return json.loads(shown.stdout)
    return None


def broken(old, new, at="schema"):
    """What a side that knows `old` says or expects, and `new` does not have."""
    if isinstance(old, dict) and isinstance(new, dict):
        for name in set(new.get("required", [])) - set(old.get("required", [])):
            yield f"{at}: {name} is required now"
        for key, value in old.items():
            if key == "required":
                for name in set(value) - set(new.get(key, [])):
                    yield f"{at}: {name} can be missing now"
            elif key == "enum":
                for name in set(value) - set(new.get(key, [])):
                    yield f"{at}: {name} is gone"
            elif key not in new:
                yield f"{at}: {key} is gone"
            else:
                yield from broken(value, new[key], f"{at}.{key}")
        if new.get("additionalProperties") is False and old.get("additionalProperties") is not False:
            yield f"{at}: more fields are refused now"
    elif isinstance(old, list) and isinstance(new, list) and len(new) >= len(old):
        for i, (was, now) in enumerate(zip(old, new)):
            yield from broken(was, now, f"{at}[{i}]")
    elif old != new:
        yield f"{at}: {old} became {new}"


# The check itself: one change of each kind.
assert list(broken({"enum": ["A", "B"]}, {"enum": ["A"]}))
assert list(broken({"properties": {"a": {}}}, {"properties": {"a": {}}, "required": ["a"]}))
assert list(broken({"type": "string"}, {"type": "number"}))
assert not list(broken({"enum": ["A"], "properties": {}}, {"enum": ["A", "B"], "properties": {"b": {}}}))

schema = json.loads((ROOT / SCHEMA).read_text())
Draft202012Validator.check_schema(schema)
validator = Draft202012Validator(schema)
fixtures = json.loads((ROOT / FIXTURES).read_text())
for frame in fixtures["valid"]:
    validator.validate(frame)
for frame in fixtures["invalid"]:
    if validator.is_valid(frame):
        raise ValueError(f"schema accepted invalid frame {frame}")

wrong = list(broken(before(SCHEMA) or {}, schema))
for frame in (before(FIXTURES) or {"valid": []})["valid"]:
    if frame not in fixtures["valid"]:
        wrong.append(f"an example that was valid is gone: {json.dumps(frame)}")
for what in wrong:
    print(what)
if wrong:
    sys.exit("Published clients would stop working. A change like this needs a new protocol version.")
