#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
# Packs verified Debian ARM64 glibc `.deb` packages into the Android APK asset
# bundle (`android/app/src/main/assets/dl/debs/`) for first-start / APK-upgrade
# installation via `dpkg -i` inside the guest rootfs.
#
# Replaces the legacy hot-swap `assets/dl/{bin,fonts,icons}` overlay.

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
DL_DESKTOP_ROOT="${DL_DESKTOP_ROOT:-$ROOT/../dl-desktop}"
DEBS_DIR="${1:-$DL_DESKTOP_ROOT/target/deb}"
ASSETS_DL="$ROOT/android/app/src/main/assets/dl"
OUT_DIR="$ASSETS_DL/debs"

[[ -d "$DEBS_DIR" ]] || { echo "ERROR: missing debs dir: $DEBS_DIR" >&2; exit 1; }
command -v dpkg-deb >/dev/null 2>&1 || { echo "ERROR: dpkg-deb not found" >&2; exit 1; }

# Remove legacy hot-swap overlay directories permanently.
rm -rf "$ASSETS_DL/bin" "$ASSETS_DL/fonts" "$ASSETS_DL/icons" "$OUT_DIR"
mkdir -p "$OUT_DIR"

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

PACKED=0
for deb in "$DEBS_DIR"/dl-*.deb; do
    [[ -f "$deb" ]] || continue
    base="$(basename "$deb")"
    # Exclude standalone deps-only meta package and standalone Linux compositor
    # (Android hosts the shared compositor crate inside libdesktop_host.so).
    [[ "$base" == dl-desktop-deps_* || "$base" == dl-compositor_* ]] && continue

    # Verify zero Android Bionic binaries inside arm64 packages.
    if [[ "$base" == *_arm64.deb ]] && command -v readelf >/dev/null 2>&1; then
        mkdir -p "$TMP/$base"
        dpkg-deb -x "$deb" "$TMP/$base"
        while IFS= read -r elf; do
            if readelf -dW "$elf" 2>/dev/null | grep -q '\[libc\.so\]'; then
                echo "ERROR: refusing Android Bionic binary inside $base: $elf" >&2
                exit 1
            fi
        done < <(find "$TMP/$base/usr/bin" -type f 2>/dev/null || true)
    fi

    install -m 0644 "$deb" "$OUT_DIR/$base"
    PACKED=$((PACKED + 1))
done

[[ "$PACKED" -gt 0 ]] || { echo "ERROR: no dl-*.deb packages found in $DEBS_DIR" >&2; exit 1; }

(
    cd "$OUT_DIR"
    sha256sum dl-*.deb | LC_ALL=C sort > debs.sha256
)

echo "==> Packed $PACKED verified .deb packages into $OUT_DIR"
ls -lh "$OUT_DIR"
cat "$OUT_DIR/debs.sha256"
