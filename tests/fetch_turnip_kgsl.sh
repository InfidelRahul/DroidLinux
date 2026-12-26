#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OUT_DIR="$ROOT/android/app/src/main/assets/gpu"
OUT_FILE="$OUT_DIR/libvulkan_freedreno_kgsl.so"
URL="https://github.com/lfdevs/mesa-for-android-container/releases/download/mesa-27.0.0-devel-20261129-r2/mesa-for-android-container_27.0.0-devel-20261129-r2_ubuntu_resolute_arm64.tar.gz"
TAR_SHA="96a1191afa179017579b6e0a6a1be391baf40349f4c455a71cdfd79177d3d367"
SO_SHA="114931f115cb1dadf2f47cfa2bb1432eee89314d30913b4462a08aaa85728e77"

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
