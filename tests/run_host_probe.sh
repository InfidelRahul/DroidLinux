#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TARGET="${1:-auto}"
OUT_DIR="$ROOT/probe-output"
mkdir -p "$OUT_DIR"

if [[ "$TARGET" == "auto" ]]; then
    if command -v aarch64-linux-musl-gcc >/dev/null 2>&1; then
        TARGET="aarch64-unknown-linux-musl"
    else
        TARGET="aarch64-linux-android"
    fi
fi

echo "==> Building host-probe for target: $TARGET"
cargo build --release --manifest-path "$ROOT/Cargo.toml" --target "$TARGET" -p host-probe

BIN="$ROOT/target/$TARGET/release/host-probe"
JNI_DST="$ROOT/android/app/src/main/jniLibs/arm64-v8a/libhostprobe.so"
mkdir -p "$(dirname "$JNI_DST")"
cp "$BIN" "$JNI_DST"
chmod 755 "$JNI_DST"
echo "==> Staged $JNI_DST"

if [[ "$(uname -s)" == "Linux" && "$(uname -m)" == "aarch64" && -d /system/bin ]]; then
    echo "==> Running directly in local Android userspace (Termux/shell)"
    "$BIN" | tee "$OUT_DIR/local-text.txt"
    "$BIN" --json > "$OUT_DIR/local.json"
    echo "==> Saved $OUT_DIR/local-text.txt and $OUT_DIR/local.json"
elif command -v adb >/dev/null 2>&1 && adb get-state >/dev/null 2>&1; then
    echo "==> Pushing and running via adb shell"
    adb push "$BIN" /data/local/tmp/host-probe
    adb shell chmod 755 /data/local/tmp/host-probe
    adb shell /data/local/tmp/host-probe | tee "$OUT_DIR/adb-shell-text.txt"
    adb shell /data/local/tmp/host-probe --json > "$OUT_DIR/adb-shell.json"
    echo "==> Saved $OUT_DIR/adb-shell-text.txt and $OUT_DIR/adb-shell.json"
    echo "==> Next: build & install android/ APK to capture untrusted_app output via logcat:"
    echo "    cd android && ./gradlew installDebug && adb logcat -s DroidLinuxProbe"
else
    echo "==> No connected adb device and not running directly on Android arm64."
    echo "    Run manually when your device is connected:"
    echo "      adb push $BIN /data/local/tmp/host-probe"
    echo "      adb shell chmod 755 /data/local/tmp/host-probe"
    echo "      adb shell /data/local/tmp/host-probe"
fi
