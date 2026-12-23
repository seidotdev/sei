#!/usr/bin/env bash
# Install the npm package for web pages like an application does, and use it with a real daemon.
set -euo pipefail
cd "$(dirname "$0")/.."
app=$(mktemp -d)
trap 'rm -rf "$app"' EXIT
bash scripts/pack-web.sh "$app"
echo '{ "private": true, "type": "module" }' > "$app/package.json"
(cd "$app" && npm install --silent --offline --no-audit --no-fund ./*.tgz)
SEI_WEB_SDK=$app cargo test --locked -p sei-cli --test exec sdk::a_web_page
