#!/usr/bin/env bash
# Inspect normal dependencies, including conditional edges for all supported targets.
set -eu
for features in --no-default-features --all-features; do
    tree=$(cargo tree --locked -p sei-types -e normal --target all "$features")
    if grep -Eq '(^|[[:space:]])(rusqlite|tokio) v[0-9]' <<< "$tree"; then
        echo "sei-types must stay independent of the database and async runtime" >&2
        echo "$tree" >&2
        exit 1
    fi
done

# Check declared dependencies, including optional and target-specific edges.
cargo metadata --locked --format-version 1 | python3 -c '
import json, sys
metadata = json.load(sys.stdin)
packages = metadata["packages"]
portable, = (p for p in packages if p["name"] == "transcript-ir")
if portable["id"] in metadata["workspace_members"]:
    sys.exit("transcript-ir must be outside the workspace")
users = [p["name"] for p in packages if any(d["name"] == "transcript-ir" for d in p["dependencies"])]
if users != ["sei-types"]:
    sys.exit(f"unexpected direct dependents of transcript-ir: {users}")
'
