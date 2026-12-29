#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
# Stage 07: Install Zsh developer environment, Starship prompt, and modular dotfiles.

set -euo pipefail
source "$ROOTFS_SCRIPT_DIR/lib/common.sh"

USER_NAME="${DEFAULT_USER}"
ZSH_PKGS=(
    zsh
    zsh-common
    zsh-autosuggestions
    zsh-syntax-highlighting
    zsh-completions
    fzf
    bat
    eza
    zoxide
    command-not-found
    fastfetch
    starship
)

apt_install_available "$ROOTFS_DIR" "${ZSH_PKGS[@]}"

# Install official Starship ARM64 release binary if not available in Debian APT.
if [[ ! -x "$ROOTFS_DIR/usr/bin/starship" && ! -x "$ROOTFS_DIR/usr/local/bin/starship" ]]; then
    log_info "Starship not packaged in Debian ${DEBIAN_SUITE}; installing official ARM64 release binary..."
    STAR_TAR="${CACHE_DIR}/starship-aarch64-unknown-linux-gnu.tar.gz"
    STAR_SHA="${CACHE_DIR}/starship-aarch64-unknown-linux-gnu.tar.gz.sha256"
    curl -fsSL "https://github.com/starship/starship/releases/latest/download/starship-aarch64-unknown-linux-gnu.tar.gz" -o "$STAR_TAR"
    curl -fsSL "https://github.com/starship/starship/releases/latest/download/starship-aarch64-unknown-linux-gnu.tar.gz.sha256" -o "$STAR_SHA"
    expected="$(awk '{print $1}' "$STAR_SHA")"
    actual="$(sha256sum "$STAR_TAR" | awk '{print $1}')"
    [[ "$expected" == "$actual" ]] || die "starship SHA-256 mismatch: expected=$expected actual=$actual"
    tar -xzf "$STAR_TAR" -C "$ROOTFS_DIR/usr/local/bin" starship
    chmod 0755 "$ROOTFS_DIR/usr/local/bin/starship"
fi

# Deploy modular Zsh dotfiles and Starship config into /home/admin.
HOME_DIR="$ROOTFS_DIR/home/${USER_NAME}"
mkdir -p "$HOME_DIR/.config/zsh" "$HOME_DIR/.local/share/zsh"
install -m 0644 "$ROOTFS_SCRIPT_DIR/config/zsh/zshenv" "$HOME_DIR/.zshenv"
install -m 0644 "$ROOTFS_SCRIPT_DIR/config/zsh/zprofile" "$HOME_DIR/.zprofile"
install -m 0644 "$ROOTFS_SCRIPT_DIR/config/zsh/zshrc" "$HOME_DIR/.zshrc"
install -m 0644 "$ROOTFS_SCRIPT_DIR/config/zsh/starship.toml" "$HOME_DIR/.config/starship.toml"
for f in options.zsh history.zsh completion.zsh aliases.zsh plugins.zsh; do
    install -m 0644 "$ROOTFS_SCRIPT_DIR/config/zsh/$f" "$HOME_DIR/.config/zsh/$f"
done

# Set Zsh as default login shell for admin (keeping Bash installed for scripts).
rootfs_sh "$ROOTFS_DIR" "
    if [[ -x /usr/bin/zsh ]]; then
        grep -q '^/usr/bin/zsh$' /etc/shells || echo /usr/bin/zsh >> /etc/shells
        chsh -s /usr/bin/zsh '${USER_NAME}' || usermod -s /usr/bin/zsh '${USER_NAME}'
    fi
    chown -R '${USER_NAME}:${USER_NAME}' '/home/${USER_NAME}/.zshenv' '/home/${USER_NAME}/.zprofile' '/home/${USER_NAME}/.zshrc' '/home/${USER_NAME}/.config' '/home/${USER_NAME}/.local'
"
