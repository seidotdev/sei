#!/usr/bin/env bash
# Build a small application with the package for Kotlin, and use it with a real daemon.
# Needs `java` and `kotlinc`. KOTLIN_JARS is a folder with jna.jar and coroutines.jar, which are
# net.java.dev.jna:jna and org.jetbrains.kotlinx:kotlinx-coroutines-core-jvm.
set -euo pipefail
jars=$(cd "$KOTLIN_JARS" && pwd)
cd "$(dirname "$0")/.."
app=$(mktemp -d)
trap 'rm -rf "$app"' EXIT
bash scripts/pack-native.sh "$app"
tar -C "$app" -xzf "$app"/sei-client-*.tar.gz
kotlinc -nowarn -cp "$jars/jna.jar:$jars/coroutines.jar" -d "$app/app.jar" \
    "$app/kotlin/uniffi/sei_client/sei_client.kt" crates/sei-cli/tests/exec/sdk.kt
library=$(dirname "$app"/lib/*/libsei_client.a)
cat > "$app/app" <<EOF
#!/bin/sh
exec java -Djna.library.path="$library" \
    -cp "$app/app.jar:$(dirname "$(dirname "$(command -v kotlinc)")")/lib/kotlin-stdlib.jar:$jars/jna.jar:$jars/coroutines.jar" SdkKt "\$@"
EOF
chmod +x "$app/app"
SEI_KOTLIN_APP=$app/app cargo test --locked -p sei-cli --test exec sdk::an_application_in_kotlin -- --nocapture
