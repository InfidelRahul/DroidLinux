#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
# Stage 05: Native development libraries required to compile DLDesktop (Rust/Smithay/Wayland).

set -euo pipefail
source "$ROOTFS_SCRIPT_DIR/lib/common.sh"

DEV_LIBS=(
    libssl-dev
    libudev-dev
    libxkbcommon-dev
    libwayland-dev
    libegl1-mesa-dev
    libgles2-mesa-dev
    libdrm-dev
    libgbm-dev
    libinput-dev
    libseat-dev
    libsystemd-dev
    libdbus-1-dev
    libfontconfig1-dev
    libfreetype-dev
    libasound2-dev
    libpipewire-0.3-dev
)

apt_install_available "$ROOTFS_DIR" "${DEV_LIBS[@]}"
