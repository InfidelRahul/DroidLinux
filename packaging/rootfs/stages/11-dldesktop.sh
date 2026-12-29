#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
# Stage 11: Install DLDesktop Debian packages and deploy default admin configs
# (terminal TOML theme/profile/keybindings, Dock pins, default browser/terminal).

set -euo pipefail
source "$ROOTFS_SCRIPT_DIR/lib/common.sh"

USER_NAME="${DEFAULT_USER}"
[[ -n "${DEBS_DIR:-}" && -d "$DEBS_DIR" ]] || die "missing --debs-dir containing DLDesktop .deb packages"

mapfile -t DEBS < <(find "$DEBS_DIR" -maxdepth 1 -name '*.deb' | sort)
[[ "${#DEBS[@]}" -gt 0 ]] || die "no .deb packages found in $DEBS_DIR"

mkdir -p "$ROOTFS_DIR/tmp/dl-debs"
rm -f "$ROOTFS_DIR/tmp/dl-debs"/*.deb
for deb in "${DEBS[@]}"; do
    cp "$deb" "$ROOTFS_DIR/tmp/dl-debs/"
done

log_info "Installing ${#DEBS[@]} DLDesktop package(s) from $DEBS_DIR..."
rootfs_sh "$ROOTFS_DIR" '
    if ! dpkg -i --force-confdef --force-confold /tmp/dl-debs/*.deb; then
        apt-get install -f -y --no-install-recommends
        dpkg --configure -a
    fi
    rm -rf /tmp/dl-debs
    for bin in dl-session dl-files dl-terminal dl-settings dl-monitor dl-about dl-edit; do
        command -v "$bin" >/dev/null 2>&1 || { echo "ERROR: missing installed binary $bin" >&2; exit 1; }
    done
    test -f /usr/share/wayland-sessions/dl.desktop || { echo "ERROR: missing dl.desktop Wayland session" >&2; exit 1; }
    test -f /usr/share/applications/org.dl.terminal.desktop || { echo "ERROR: missing org.dl.terminal.desktop" >&2; exit 1; }
    if command -v update-desktop-database >/dev/null 2>&1; then
        update-desktop-database /usr/share/applications || true
    fi
'

# Deploy default DLDesktop Terminal TOML configs (VS Code Dark+ theme, Zsh login profile).
TERM_CFG_DIR="$ROOTFS_DIR/home/${USER_NAME}/.config/dldesktop/terminal"
mkdir -p "$TERM_CFG_DIR/themes" "$TERM_CFG_DIR/profiles"
install -m 0644 "$ROOTFS_SCRIPT_DIR/config/terminal/config.toml" "$TERM_CFG_DIR/config.toml"
install -m 0644 "$ROOTFS_SCRIPT_DIR/config/terminal/keybindings.toml" "$TERM_CFG_DIR/keybindings.toml"
install -m 0644 "$ROOTFS_SCRIPT_DIR/config/terminal/themes/vscode-dark.toml" "$TERM_CFG_DIR/themes/vscode-dark.toml"
install -m 0644 "$ROOTFS_SCRIPT_DIR/config/terminal/profiles/zsh.toml" "$TERM_CFG_DIR/profiles/zsh.toml"

# Deploy default DLDesktop session/appearance/Dock and XDG browser defaults.
mkdir -p "$ROOTFS_DIR/home/${USER_NAME}/.config/dl"
install -m 0644 "$ROOTFS_SCRIPT_DIR/config/dldesktop/shell.toml" "$ROOTFS_DIR/home/${USER_NAME}/.config/dl/shell.toml"
install -m 0644 "$ROOTFS_SCRIPT_DIR/config/dldesktop/mimeapps.list" "$ROOTFS_DIR/home/${USER_NAME}/.config/mimeapps.list"

# Write /etc/dl/debs-stamp matching pack-android-debs.sh so Android-hosted boots
# skip redundant dpkg reinstallation when the rootfs already carries the same guest .debs.
mkdir -p "$ROOTFS_DIR/etc/dl"
(
    cd "$DEBS_DIR"
    find . -maxdepth 1 -name 'dl-*.deb' ! -name 'dl-desktop-deps_*' ! -name 'dl-compositor_*' -printf '%f\n' \
        | LC_ALL=C sort \
        | xargs -r sha256sum
) > "$ROOTFS_DIR/etc/dl/debs-stamp"
chmod 0644 "$ROOTFS_DIR/etc/dl/debs-stamp"

# Set DLTerminal as default terminal alternative when supported.
rootfs_sh "$ROOTFS_DIR" "
    if command -v update-alternatives >/dev/null 2>&1; then
        update-alternatives --install /usr/bin/x-terminal-emulator x-terminal-emulator /usr/bin/dl-terminal 200 || true
        update-alternatives --set x-terminal-emulator /usr/bin/dl-terminal || true
    fi
    chown -R '${USER_NAME}:${USER_NAME}' '/home/${USER_NAME}/.config'
"
