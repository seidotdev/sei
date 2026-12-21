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
