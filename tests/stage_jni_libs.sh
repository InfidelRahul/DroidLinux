#!/usr/bin/env bash
# Builds all DroidLinux Rust workspace binaries/libraries and stages them into
# android/app/src/main/jniLibs/arm64-v8a/lib*.so so Android SELinux permits execution.

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TARGET="${1:-aarch64-linux-android}"
OUT_DIR="$ROOT/target/$TARGET/release"
JNI_DIR="$ROOT/android/app/src/main/jniLibs/arm64-v8a"
mkdir -p "$JNI_DIR"

echo "==> Building full DroidLinux workspace for $TARGET"
EXTRA_FEATURES=()
if [[ "$TARGET" == "aarch64-linux-android" && -f "$ROOT/../dl-desktop/target/android-deps/lib/libxkbcommon.a" ]]; then
    echo "==> Enabling dl-compositor (found ../dl-desktop + libxkbcommon.a)"
    export DL_XKBCOMMON_LIB_DIR="$ROOT/../dl-desktop/target/android-deps/lib"
    EXTRA_FEATURES=(--features android-jni/dl-compositor)
fi
cargo build --release --workspace --manifest-path "$ROOT/Cargo.toml" --target "$TARGET" "${EXTRA_FEATURES[@]}"

cp "$OUT_DIR/libdesktop_host.so"     "$JNI_DIR/libdesktop_host.so"
cp "$OUT_DIR/linuxshim"              "$JNI_DIR/liblinuxshim.so"
cp "$OUT_DIR/host-probe"             "$JNI_DIR/libhostprobe.so"
cp "$OUT_DIR/gpu-host"               "$JNI_DIR/libgpuhost.so"
cp "$OUT_DIR/logind-shim"            "$JNI_DIR/liblogindshim.so"
chmod 755 "$JNI_DIR"/*.so

# Optionally stage Linux-ABI guest `dl-session` (never stage the Android Bionic binary).
DL_SESSION_SRC="$ROOT/../dl-desktop/target/linux-deps/dl-session"
if [[ -f "$DL_SESSION_SRC" ]]; then
    if readelf -dW "$DL_SESSION_SRC" 2>/dev/null | grep -q '\[libc\.so\]'; then
        echo "WARN: skipping $DL_SESSION_SRC (links Android Bionic libc.so; build via dl-desktop/scripts/build-dl-session-linux.sh)" >&2
    else
        mkdir -p "$ROOT/android/app/src/main/assets/dl"
        cp "$DL_SESSION_SRC" "$ROOT/android/app/src/main/assets/dl/dl-session"
        chmod 755 "$ROOT/android/app/src/main/assets/dl/dl-session"
        echo "==> Staged Linux-ABI dl-session asset into android/app/src/main/assets/dl/dl-session"
    fi
else
    echo "==> Note: no Linux-ABI dl-session at $DL_SESSION_SRC (DesktopService falls back to dl-session.sh)"
fi

echo "==> Staged libraries in $JNI_DIR:"
ls -lh "$JNI_DIR"/*.so
