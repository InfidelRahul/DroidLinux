#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OUT_DIR="$ROOT/android/app/src/main/assets/gpu"
OUT_FILE="$OUT_DIR/libvulkan_freedreno_kgsl.so"
URL="https://github.com/lfdevs/mesa-for-android-container/releases/download/mesa-27.0.0-devel-20261129-r2/mesa-for-android-container_27.0.0-devel-20261129-r2_debian_trixie_arm64.tar.gz"
TAR_SHA="1ac857cee1c491689f24b6cba77ac13cd255e26dc082e666e66b806c13192e44"
SO_SHA="71274aa1c08007c937ab1be3641af1bfc1132b36f5c3b6d9b39dc778f5af8b41"

mkdir -p "$OUT_DIR"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

curl -fsSL -o "$TMP/mfac.tar.gz" "$URL"
echo "$TAR_SHA  $TMP/mfac.tar.gz" | sha256sum -c -
tar -xzf "$TMP/mfac.tar.gz" -C "$TMP" ./usr/lib/aarch64-linux-gnu/libvulkan_freedreno.so
SO_PATH="$TMP/usr/lib/aarch64-linux-gnu/libvulkan_freedreno.so"
echo "$SO_SHA  $SO_PATH" | sha256sum -c -
cp "$SO_PATH" "$OUT_FILE.tmp"
chmod 0644 "$OUT_FILE.tmp"
mv "$OUT_FILE.tmp" "$OUT_FILE"
sha256sum "$OUT_FILE"
