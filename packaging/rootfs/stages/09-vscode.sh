#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
# Stage 09: Install official Microsoft Visual Studio Code ARM64 from Microsoft's APT repo.

set -euo pipefail
source "$ROOTFS_SCRIPT_DIR/lib/common.sh"

USER_NAME="${DEFAULT_USER}"

rootfs_sh "$ROOTFS_DIR" '
    arch="$(dpkg --print-architecture)"
    test "$arch" = "arm64" || { echo "ERROR: VS Code stage requires arm64 rootfs, got $arch" >&2; exit 1; }
    install -d -m 0755 /usr/share/keyrings
    curl -fsSL https://packages.microsoft.com/keys/microsoft.asc | gpg --dearmor --yes -o /usr/share/keyrings/microsoft.gpg
    chmod 0644 /usr/share/keyrings/microsoft.gpg
    cat > /etc/apt/sources.list.d/vscode.sources <<EOF
Types: deb
URIs: https://packages.microsoft.com/repos/code
Suites: stable
Components: main
Architectures: arm64
Signed-By: /usr/share/keyrings/microsoft.gpg
EOF
    apt-get update
    apt-get install -y --no-install-recommends code
    pkg_arch="$(dpkg-query -W -f="\${Architecture}" code)"
    test "$pkg_arch" = "arm64" || { echo "ERROR: expected arm64 code package, got $pkg_arch" >&2; exit 1; }
    command -v code >/dev/null 2>&1 || { echo "ERROR: code executable missing" >&2; exit 1; }
    test -f /usr/share/applications/com.microsoft.VSCode.desktop || test -f /usr/share/applications/code.desktop || { echo "ERROR: VS Code desktop entry missing" >&2; exit 1; }
    code --version --no-sandbox --user-data-dir=/tmp/vscode-ver-check || code --version || true
    rm -rf /tmp/vscode-ver-check
'

# Configure Zsh integrated terminal and Rustup-aware settings for admin without duplicating Rust.
VSCODE_USER_DIR="$ROOTFS_DIR/home/${USER_NAME}/.config/Code/User"
mkdir -p "$VSCODE_USER_DIR"
install -m 0644 "$ROOTFS_SCRIPT_DIR/config/vscode/settings.json" "$VSCODE_USER_DIR/settings.json"
rootfs_sh "$ROOTFS_DIR" "chown -R '${USER_NAME}:${USER_NAME}' '/home/${USER_NAME}/.config/Code'"
