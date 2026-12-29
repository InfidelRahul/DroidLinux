#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
# Stage 08: Install official Google Chrome ARM64 (.deb) — never substitutes Chromium.

set -euo pipefail
source "$ROOTFS_SCRIPT_DIR/lib/common.sh"

CHROME_URL="https://dl.google.com/linux/direct/google-chrome-stable_current_arm64.deb"
CHROME_DEB="${CACHE_DIR}/google-chrome-stable_current_arm64.deb"

if [[ ! -s "$CHROME_DEB" ]]; then
    log_info "Downloading official Google Chrome ARM64 package..."
    curl -fsSL "$CHROME_URL" -o "$CHROME_DEB"
fi

# Verify official package architecture and metadata before installing.
deb_pkg="$(dpkg-deb --field "$CHROME_DEB" Package)"
deb_arch="$(dpkg-deb --field "$CHROME_DEB" Architecture)"
deb_ver="$(dpkg-deb --field "$CHROME_DEB" Version)"
log_info "Verified package metadata: pkg=${deb_pkg} version=${deb_ver} arch=${deb_arch}"
[[ "$deb_pkg" == "google-chrome-stable" ]] || die "unexpected package name: $deb_pkg"
[[ "$deb_arch" == "arm64" ]] || die "expected arm64 Google Chrome package, got $deb_arch"

cp "$CHROME_DEB" "$ROOTFS_DIR/tmp/google-chrome-stable_current_arm64.deb"

rootfs_sh "$ROOTFS_DIR" '
    dpkg-deb --contents /tmp/google-chrome-stable_current_arm64.deb >/dev/null
    if ! dpkg -i /tmp/google-chrome-stable_current_arm64.deb; then
        apt-get install -f -y --no-install-recommends
        dpkg --configure -a
    fi
    rm -f /tmp/google-chrome-stable_current_arm64.deb
    command -v google-chrome-stable >/dev/null 2>&1 || { echo "ERROR: google-chrome-stable missing after install" >&2; exit 1; }
    google-chrome-stable --version
    test -f /usr/share/applications/google-chrome.desktop || { echo "ERROR: google-chrome.desktop missing" >&2; exit 1; }
    # Register Chrome as system default browser.
    if command -v update-alternatives >/dev/null 2>&1; then
        update-alternatives --install /usr/bin/x-www-browser x-www-browser /usr/bin/google-chrome-stable 200 || true
        update-alternatives --set x-www-browser /usr/bin/google-chrome-stable || true
        update-alternatives --install /usr/bin/gnome-www-browser gnome-www-browser /usr/bin/google-chrome-stable 200 || true
        update-alternatives --set gnome-www-browser /usr/bin/google-chrome-stable || true
    fi
'
