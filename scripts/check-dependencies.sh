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

# A web page has neither files, processes, a database nor a socket of its own.
tree=$(cargo tree --locked -p sei-client-core -e normal --target wasm32-unknown-unknown)
if grep -Eq '(^|[[:space:]])(rusqlite|tokio|nix|sei-(store|control|worker|proxy|link)) v[0-9]' <<< "$tree"; then
    echo "sei-client-core must stay usable in a web page" >&2
    echo "$tree" >&2
    exit 1
fi

# Whoever runs one of these runs nothing of a Space with it, and neither of them needs the other.
for alone in sei-relay sei-push; do
    tree=$(cargo tree --locked -p "$alone" -e normal --target all | tail -n +2)
    if grep -Eq '(^|[[:space:]])sei-(store|control|worker|proxy|cli|relay|push) v[0-9]' <<< "$tree"; then
        echo "$alone must stay a program of its own" >&2
        echo "$tree" >&2
        exit 1
    fi
done

# Check declared dependencies, including optional and target-specific edges.
cargo metadata --locked --format-version 1 | python3 -c '
import json, sys
metadata = json.load(sys.stdin)
packages = metadata["packages"]
portable, = (p for p in packages if p["name"] == "sei-transcript-ir")
if portable["id"] in metadata["workspace_members"]:
    sys.exit("sei-transcript-ir must be outside the workspace")
users = [p["name"] for p in packages if any(d["name"] == "sei-transcript-ir" for d in p["dependencies"])]
if users != ["sei-types"]:
    sys.exit(f"unexpected direct dependents of sei-transcript-ir: {users}")
# Outside the workspace it names its oldest compiler by itself, and only that of the others is tried.
client, = (p for p in packages if p["name"] == "sei-client")
if portable["rust_version"] != client["rust_version"]:
    sys.exit("sei-transcript-ir must have the rust-version of the workspace")
'
