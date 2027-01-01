#!/usr/bin/env bash
# Host-only tests. No ADB, Android device or installation required.
set -euo pipefail
cd "$(dirname "$0")"
: "${JAVA_HOME:?Set JAVA_HOME to a JDK 17 or newer installation}"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
src=../../java/dev/rustflows
"$JAVA_HOME/bin/javac" --release 11 -encoding UTF-8 -d "$tmp" \
    "$src/AccessibilitySupport.java" "$src/PanelFrameConverter.java" "$src/LiveInputEngine.java" "$src/PanelTouchController.java" \
    ../dev/rustflows/InputEngineTest.java
"$JAVA_HOME/bin/java" -cp "$tmp" dev.rustflows.InputEngineTest
bash test-service.sh
bash test-jni.sh
bash test-settings.sh
