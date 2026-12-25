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
cargo build --release --workspace --manifest-path "$ROOT/Cargo.toml" --target "$TARGET"

cp "$OUT_DIR/libdesktop_host.so"     "$JNI_DIR/libdesktop_host.so"
cp "$OUT_DIR/linuxshim"              "$JNI_DIR/liblinuxshim.so"
cp "$OUT_DIR/host-probe"             "$JNI_DIR/libhostprobe.so"
cp "$OUT_DIR/gpu-host"               "$JNI_DIR/libgpuhost.so"
cp "$OUT_DIR/logind-shim"            "$JNI_DIR/liblogindshim.so"
cp "$OUT_DIR/gdm-shim"               "$JNI_DIR/libgdmshim.so"
cp "$OUT_DIR/libpreload_fastpath.so" "$JNI_DIR/libpreload_fastpath.so"
chmod 755 "$JNI_DIR"/*.so

echo "==> Staged libraries in $JNI_DIR:"
ls -lh "$JNI_DIR"/*.so
