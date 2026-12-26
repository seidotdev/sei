#!/usr/bin/env bash
# Make the npm package for web pages in the folder given, without publishing it.
# Needs the wasm32-unknown-unknown target, wasm-bindgen of the version in Cargo.lock, and a clang that
# can compile for WebAssembly.
set -euo pipefail
out=$(mkdir -p "$1" && cd "$1" && pwd)
cd "$(dirname "$0")/.."
wanted=$(grep -A1 '^name = "wasm-bindgen"$' Cargo.lock | sed -n 's/^version = "\(.*\)"/\1/p')
if [ "$(wasm-bindgen --version)" != "wasm-bindgen $wanted" ]; then
    echo "install it with: cargo install wasm-bindgen-cli --version $wanted --locked" >&2
    exit 1
fi
# The one of Xcode cannot.
if ! "${CC_wasm32_unknown_unknown:-clang}" --print-targets 2> /dev/null | grep -q wasm32; then
    echo "clang with WebAssembly is needed. On macOS: brew install llvm, and set" >&2
    echo "CC_wasm32_unknown_unknown and AR_wasm32_unknown_unknown to its clang and llvm-ar" >&2
    exit 1
fi
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cargo rustc --locked -p sei-client-core --target wasm32-unknown-unknown --profile web \
    --crate-type cdylib
wasm-bindgen --target web --remove-name-section --remove-producers-section --out-dir "$work" --out-name core \
    "${CARGO_TARGET_DIR:-target}/wasm32-unknown-unknown/web/sei_client_core.wasm"
cp sdk/web/package.json sdk/web/README.md sdk/web/index.js sdk/web/hub.js sdk/web/index.d.ts "$work"
cp LICENSE "$work"
(cd "$work" && npm pack --silent --pack-destination "$out")
