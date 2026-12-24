#!/usr/bin/env bash
# Install the example application like somebody else would, with the packed library, and let it do
# everything with a real daemon. npm loads the client for AG-UI, so this needs the network.
set -euo pipefail
cd "$(dirname "$0")/.."
app=$(mktemp -d)
trap 'rm -rf "$app"' EXIT
cp examples/web/* "$app"
bash scripts/pack-web.sh "$app"
(cd "$app" && npm install --silent --no-audit --no-fund ./*.tgz)
SEI_OUTSIDE=$app cargo test --locked -p sei-cli --test exec outside::
