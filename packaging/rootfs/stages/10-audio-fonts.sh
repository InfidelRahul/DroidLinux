#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
# Stage 10: Install audio (PipeWire/WirePlumber/ALSA), graphics runtime libs
# (Mesa/Vulkan/DRM/GBM/Wayland), and typography (Noto + Nerd Font fallback).

set -euo pipefail
source "$ROOTFS_SCRIPT_DIR/lib/common.sh"

AUDIO_PKGS=(
    pipewire
    pipewire-alsa
    pipewire-pulse
    wireplumber
    alsa-utils
    libpipewire-0.3-0t64
    libasound2t64
)

GRAPHICS_PKGS=(
    libwayland-client0
    libwayland-server0
    libwayland-egl1
    libxkbcommon0
    libegl1
    libgles2
    libgl1-mesa-dri
    libvulkan1
    mesa-vulkan-drivers
    libdrm2
    libgbm1
    libinput10
    libseat1
    libxcb-dri3-0
    libxcb-present0
    libxcb-xfixes0
    libxcb-sync1
    libxcb-randr0
    libxcb-shm0
    libx11-xcb1
    libxshmfence1
    xwayland
    xdg-utils
    desktop-file-utils
    shared-mime-info
)

FONT_PKGS=(
    fontconfig
    fonts-inter
    fonts-jetbrains-mono
    fonts-noto-core
    fonts-noto-mono
    fonts-noto-color-emoji
    fonts-dejavu-core
)

apt_install_available "$ROOTFS_DIR" "${AUDIO_PKGS[@]}"
apt_install_available "$ROOTFS_DIR" "${GRAPHICS_PKGS[@]}"
apt_install_available "$ROOTFS_DIR" "${FONT_PKGS[@]}"

# Install official Debian Alacritty as a separate third-party terminal app
# (retains its original name & desktop entry; first-party dl-terminal remains default).
apt_install_available "$ROOTFS_DIR" alacritty

# Install official JetBrainsMono Nerd Font (verifiable GitHub release).
NERD_CACHE="${CACHE_DIR}/JetBrainsMono-NerdFont.tar.xz"
NERD_DIR="$ROOTFS_DIR/usr/local/share/fonts/NerdFonts"
if [[ ! -f "$NERD_DIR/JetBrainsMonoNerdFont-Regular.ttf" ]]; then
    if [[ ! -s "$NERD_CACHE" ]]; then
        log_info "Downloading official JetBrainsMono Nerd Font release..."
        curl -fsSL "https://github.com/ryanoasis/nerd-fonts/releases/latest/download/JetBrainsMono.tar.xz" -o "$NERD_CACHE" \
            || log_warn "Could not download JetBrainsMono Nerd Font; continuing with Debian fonts."
    fi
    if [[ -s "$NERD_CACHE" ]]; then
        mkdir -p "$NERD_DIR"
        tar -xf "$NERD_CACHE" -C "$NERD_DIR" --wildcards '*.ttf' || true
        chmod 0755 "$NERD_DIR"
        chmod 0644 "$NERD_DIR"/*.ttf 2>/dev/null || true
    fi
fi

rootfs_sh "$ROOTFS_DIR" '
    fc-cache -f || true
    # Audio must fail gracefully when no sound card is attached.
    if [[ -d /etc/systemd/user/default.target.wants ]]; then
        echo "[audio] PipeWire user target units present."
    fi
'
