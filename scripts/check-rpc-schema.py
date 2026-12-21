"""Check the published schema against the same wire fixtures used by the Rust decoder."""

import json
from pathlib import Path

from jsonschema import Draft202012Validator


crate = Path(__file__).resolve().parents[1] / "crates/sei-types"
schema = json.loads((crate / "schema/sei-rpc-v1.json").read_text())
Draft202012Validator.check_schema(schema)
validator = Draft202012Validator(schema)
fixtures = json.loads((crate / "tests/fixtures/rpc.json").read_text())
for frame in fixtures["valid"]:
    validator.validate(frame)
for frame in fixtures["invalid"]:
    if validator.is_valid(frame):
        raise ValueError(f"schema accepted invalid frame {frame}")
