#!/usr/bin/env bash
# On a Mac: build a small application with the package for Swift, and use it with a real daemon.
set -euo pipefail
cd "$(dirname "$0")/.."
app=$(mktemp -d)
trap 'rm -rf "$app"' EXIT
bash scripts/pack-native.sh "$app"
tar -C "$app" -xzf "$app"/sei-client-*.tar.gz
swiftc -parse-as-library -o "$app/app" crates/sei-cli/tests/exec/sdk.swift \
    "$app/swift/sei_client.swift" "$app"/lib/*/libsei_client.a \
    -Xcc "-fmodule-map-file=$app/swift/sei_clientFFI.modulemap" \
    -framework Security -framework CoreFoundation -framework SystemConfiguration
SEI_SWIFT_APP=$app/app cargo test --locked -p sei-cli --test exec sdk::an_application_in_swift
