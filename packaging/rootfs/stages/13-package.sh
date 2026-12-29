#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
# Stage 13: Safely clean build-time leftovers and package reproducible tar.xz + sha256.

set -euo pipefail
source "$ROOTFS_SCRIPT_DIR/lib/common.sh"

enable_service_autostart "$ROOTFS_DIR"
rm -f "$ROOTFS_DIR/tmp/dl-validation-report.txt"
rm -rf "$ROOTFS_DIR/tmp/dl-debs" "$ROOTFS_DIR/tmp/rustup-init.sh" "$ROOTFS_DIR/tmp/vscode-ver-check"

if [[ "${KEEP_APT_CACHE:-0}" -ne 1 ]]; then
    rootfs_sh "$ROOTFS_DIR" '
        apt-get clean || true
        rm -rf /var/lib/apt/lists/*
        mkdir -p /var/lib/apt/lists/partial
    '
fi

mkdir -p "$(dirname "$OUT_ARCHIVE")"
TMP_ARCHIVE="${OUT_ARCHIVE}.tmp.$$"
rm -f "$TMP_ARCHIVE"

log_info "Packing rootfs archive -> $OUT_ARCHIVE (this may take a few minutes)..."
if [[ "$(id -u)" -eq 0 ]]; then
    tar --numeric-owner -C "$ROOTFS_DIR" -c . | xz -T0 -6 > "$TMP_ARCHIVE"
else
    tar -C "$ROOTFS_DIR" -c . | xz -T0 -6 > "$TMP_ARCHIVE"
fi

mv "$TMP_ARCHIVE" "$OUT_ARCHIVE"
sha256sum "$OUT_ARCHIVE" > "${OUT_ARCHIVE}.sha256"
ls -lh "$OUT_ARCHIVE" "${OUT_ARCHIVE}.sha256"
log_info "RootFS archive packaged and checksummed."
