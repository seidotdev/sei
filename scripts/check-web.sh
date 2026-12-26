#!/usr/bin/env bash
# Install the npm package for web pages like an application does, and use it with a real daemon. To do
# it in real browsers too: SEI_WEB_DRIVERS="chromedriver geckodriver", which must be installed.
set -euo pipefail
cd "$(dirname "$0")/.."
app=$(mktemp -d)
trap 'rm -rf "$app"' EXIT
bash scripts/pack-web.sh "$app"
echo '{ "private": true, "type": "module" }' > "$app/package.json"
(cd "$app" && npm install --silent --offline --no-audit --no-fund ./*.tgz)
SEI_WEB_SDK=$app cargo test --locked -p sei-cli --test exec page::
