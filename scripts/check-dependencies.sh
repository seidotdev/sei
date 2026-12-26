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

# A web page has neither files, processes, a database nor a socket of its own. Only what connects it
# needs tokio, in the parts that have none of these either: with the others, `mio` would be there.
if cargo tree --locked -p sei-client-core -e normal | grep -Eq '(^|[[:space:]])tokio v[0-9]'; then
    echo "sei-client-core must stay independent of the async runtime, except in a web page" >&2
    exit 1
fi
tree=$(cargo tree --locked -p sei-client-core -e normal --target wasm32-unknown-unknown)
if grep -Eq '(^|[[:space:]])(rusqlite|mio|nix|sei-(store|control|worker|proxy|link)) v[0-9]' <<< "$tree"; then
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
import json, re, sys
metadata = json.load(sys.stdin)
packages = metadata["packages"]
portable, = (p for p in packages if p["name"] == "sei-transcript-ir")
if portable["id"] in metadata["workspace_members"]:
    sys.exit("sei-transcript-ir must be outside the workspace")
users = [p["name"] for p in packages if any(d["name"] == "sei-transcript-ir" for d in p["dependencies"])]
if users != ["sei-types"]:
    sys.exit(f"unexpected direct dependents of sei-transcript-ir: {users}")
# Only the oldest compiler that the workspace names is tried, so every published crate names it too.
oldest = re.search("^rust-version = \"(.*)\"", open("Cargo.toml").read(), re.M)[1]
wrong = [p["name"] for p in packages
    if p["source"] is None and p["publish"] != [] and p["rust_version"] != oldest]
if wrong:
    sys.exit(f"these must have the rust-version of the workspace, {oldest}: {wrong}")
# crates.io refuses a crate that depends on a git repository, even an optional or a development
# dependency. So clients pass grants on as text and never look into them.
wrong = [p["name"] for p in packages if p["source"] is None and p["publish"] != []
    and any(d["name"] == "sei-relay-grant" for d in p["dependencies"])]
if wrong:
    sys.exit(f"these are published, so they must not use sei-relay-grant: {wrong}")
'
