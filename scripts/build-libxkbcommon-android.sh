#!/usr/bin/env bash
# Builds a minimal static PIC libxkbcommon.a for aarch64-linux-android
# (no X11, Wayland, xkbregistry, docs, tools, or XML dependencies).
#
# Usage:
#   ./scripts/build-libxkbcommon-android.sh [OUT_DIR]
# Optional env:
#   MESON_BIN=/path/to/meson
#   XKB_TAG=xkbcommon-1.13.3
#   CC=aarch64-linux-android-clang

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OUT_DIR="${1:-$ROOT/../dl-desktop/target/android-deps}"
XKB_TAG="${XKB_TAG:-xkbcommon-1.13.3}"
XKB_URL="https://codeload.github.com/xkbcommon/libxkbcommon/tar.gz/refs/tags/${XKB_TAG}"
MESON="${MESON_BIN:-$(command -v meson || true)}"
CC_BIN="${CC:-aarch64-linux-android-clang}"

if [[ -z "$MESON" || ! -x "$MESON" ]]; then
    echo "ERROR: meson not found (set MESON_BIN=/path/to/meson)" >&2
    exit 1
fi
if ! command -v "$CC_BIN" >/dev/null 2>&1; then
    echo "ERROR: compiler not found: $CC_BIN" >&2
    exit 1
fi
for tool in bison ninja curl tar; do
    if ! command -v "$tool" >/dev/null 2>&1; then
        echo "ERROR: required tool not found: $tool" >&2
        exit 1
    fi
done

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

echo "==> Fetching ${XKB_TAG} from ${XKB_URL}"
curl -fsSL "$XKB_URL" -o "$WORK/xkb.tar.gz"
tar -xzf "$WORK/xkb.tar.gz" -C "$WORK"
SRC_DIR="$(find "$WORK" -maxdepth 1 -type d -name 'libxkbcommon-*' | head -n 1)"
if [[ -z "$SRC_DIR" ]]; then
    echo "ERROR: failed to unpack libxkbcommon source" >&2
    exit 1
fi

BUILD_DIR="$WORK/build"
PREFIX="$OUT_DIR"
mkdir -p "$PREFIX/lib" "$PREFIX/include"

HOST_ARCH="$(uname -m)"
if [[ "$HOST_ARCH" != "aarch64" && "$HOST_ARCH" != "arm64" ]]; then
    AR_BIN="${AR:-$(dirname "$CC_BIN")/llvm-ar}"
    STRIP_BIN="$(dirname "$CC_BIN")/llvm-strip"
    CROSS_FILE="$WORK/android-arm64.cross"
    cat > "$CROSS_FILE" <<EOF
[binaries]
c = '$CC_BIN'
ar = '$AR_BIN'
strip = '$STRIP_BIN'

[built-in options]
c_args = ['-O2', '-fPIC']

[host_machine]
system = 'android'
cpu_family = 'aarch64'
cpu = 'aarch64'
endian = 'little'
EOF
    "$MESON" setup "$BUILD_DIR" "$SRC_DIR" \
        --cross-file "$CROSS_FILE" \
        --prefix="$PREFIX" \
        --libdir=lib \
        --default-library=static \
        -Db_staticpic=true \
        -Denable-x11=false \
        -Denable-wayland=false \
        -Denable-docs=false \
        -Denable-tools=false \
        -Denable-xkbregistry=false \
        -Denable-bash-completion=false
else
    CC="$CC_BIN" CFLAGS="-O2 -fPIC" "$MESON" setup "$BUILD_DIR" "$SRC_DIR" \
        --prefix="$PREFIX" \
        --libdir=lib \
        --default-library=static \
        -Db_staticpic=true \
        -Denable-x11=false \
        -Denable-wayland=false \
        -Denable-docs=false \
        -Denable-tools=false \
        -Denable-xkbregistry=false \
        -Denable-bash-completion=false
fi

ninja -C "$BUILD_DIR" install

echo "==> Built static libxkbcommon:"
ls -lh "$PREFIX/lib/libxkbcommon.a"
