#!/usr/bin/env bash
# Make the library for Swift and Kotlin applications in the folder given, without publishing it.
# Name the Rust targets to build it for, or none for this machine.
set -euo pipefail
out=$(mkdir -p "$1" && cd "$1" && pwd)
shift
cd "$(dirname "$0")/.."
host=$(rustc -vV | sed -n 's/^host: //p')
[ $# -gt 0 ] || set -- "$host"
version=$(cargo pkgid --locked -p sei-client | sed 's/.*[#@]//')
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
target=${CARGO_TARGET_DIR:-target}
build() {
    cargo rustc --locked -p sei-client --lib --features uniffi --release --target "$1" \
        --crate-type "$2"
}
# The names are read from a library for this machine, and are the same for all.
case $host in *apple*) shared=libsei_client.dylib ;; *) shared=libsei_client.so ;; esac
build "$host" cdylib
for language in swift kotlin; do
    cargo run --locked -q -p sei-client --features bindgen --bin sei-client-bindgen -- generate \
        --library "$target/$host/release/$shared" --language "$language" --no-format \
        --out-dir "$work/$language"
done
for triple in "$@"; do
    mkdir -p "$work/lib/$triple"
    # Android loads it, and so does Kotlin on this machine. Everybody else links it in.
    case $triple in
    *android*) build "$triple" cdylib && cp "$target/$triple/release/libsei_client.so" "$work/lib/$triple" ;;
    *) build "$triple" staticlib && cp "$target/$triple/release/libsei_client.a" "$work/lib/$triple" ;;
    esac
done
if [ -d "$work/lib/$host" ]; then cp "$target/$host/release/$shared" "$work/lib/$host"; fi
# It holds sei-link, which has files under the second license.
cp LICENSE LICENSE-APACHE NOTICE "$work"
tar -C "$work" -czf "$out/sei-client-$version.tar.gz" LICENSE LICENSE-APACHE NOTICE swift kotlin lib
echo "$out/sei-client-$version.tar.gz"
