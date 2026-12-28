#!/usr/bin/env bash
# Stages full glibc Linux-ABI `dl` binaries and `.dlfa` font atlases into the
# sibling Android APK's hot-swap dev overlay (`../DL/android/app/src/main/assets/dl/`).
#
# Usage:
#   ./scripts/stage-android-dev-assets.sh [--bin-dir DIR | --from-debs DIR] [--android-assets DIR]
#
# Refuses Android Bionic binaries (`[libc.so]`). At milestone releases, rebuild
# the Debian rootfs with the same modular `.deb` packages instead.

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
DL_DESKTOP_ROOT="${DL_DESKTOP_ROOT:-$ROOT/../dl-desktop}"
BIN_DIR=""
DEBS_DIR=""
ASSETS_DIR="$ROOT/android/app/src/main/assets/dl"

while [[ $# -gt 0 ]]; do
    case "$1" in
        --bin-dir) BIN_DIR="${2:?missing --bin-dir value}"; shift 2 ;;
        --from-debs) DEBS_DIR="${2:?missing --from-debs value}"; shift 2 ;;
        --android-assets) ASSETS_DIR="${2:?missing --android-assets value}"; shift 2 ;;
        -h|--help) sed -n '2,9p' "$0"; exit 0 ;;
        *) echo "ERROR: unknown argument: $1" >&2; exit 2 ;;
    esac
done

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

if [[ -z "$BIN_DIR" ]]; then
    DEBS_DIR="${DEBS_DIR:-$DL_DESKTOP_ROOT/target/deb}"
    [[ -d "$DEBS_DIR" ]] || { echo "ERROR: missing debs dir: $DEBS_DIR" >&2; exit 1; }
    command -v dpkg-deb >/dev/null 2>&1 || { echo "ERROR: dpkg-deb not found" >&2; exit 1; }
    mkdir -p "$TMP/unpack"
    for deb in "$DEBS_DIR"/dl-*_arm64.deb; do
        [[ -f "$deb" ]] || continue
        dpkg-deb -x "$deb" "$TMP/unpack"
    done
    BIN_DIR="$TMP/unpack/usr/bin"
fi

rm -rf "$ASSETS_DIR/bin" "$ASSETS_DIR/fonts" "$ASSETS_DIR/icons"
mkdir -p "$ASSETS_DIR/bin" "$ASSETS_DIR/fonts" "$ASSETS_DIR/icons"

STAGED=0
for name in dl-session dl-files dl-terminal dl-settings dl-monitor dl-about; do
    src="$BIN_DIR/$name"
    [[ -f "$src" ]] || continue
    if command -v readelf >/dev/null 2>&1; then
        if readelf -dW "$src" 2>/dev/null | grep -q '\[libc\.so\]'; then
            echo "ERROR: refusing Android Bionic binary for guest hot-swap overlay: $src" >&2
            exit 1
        fi
    fi
    install -m 0755 "$src" "$ASSETS_DIR/bin/$name"
    STAGED=$((STAGED + 1))
done

FONT_COUNT=0
for f in "$DL_DESKTOP_ROOT"/crates/dl-ui/assets/fonts/*.dlfa; do
    [[ -f "$f" ]] || continue
    install -m 0644 "$f" "$ASSETS_DIR/fonts/$(basename "$f")"
    FONT_COUNT=$((FONT_COUNT + 1))
done

ICON_COUNT=0
for f in "$DL_DESKTOP_ROOT"/crates/dl-ui/assets/icons/*.dlia; do
    [[ -f "$f" ]] || continue
    install -m 0644 "$f" "$ASSETS_DIR/icons/$(basename "$f")"
    ICON_COUNT=$((ICON_COUNT + 1))
done

echo "==> Staged $STAGED binaries, $FONT_COUNT font atlases, and $ICON_COUNT icon atlases into $ASSETS_DIR"
ls -lh "$ASSETS_DIR/bin" "$ASSETS_DIR/fonts" "$ASSETS_DIR/icons"
