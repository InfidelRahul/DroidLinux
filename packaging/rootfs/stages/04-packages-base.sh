#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
# Stage 04: Essential Debian system utilities, networking, and C/C++/Python dev tools.
# Intentionally excludes Debian-packaged rustc/cargo (Rust comes from official Rustup in stage 06).

set -euo pipefail
source "$ROOTFS_SCRIPT_DIR/lib/common.sh"

SYSTEM_PKGS=(
    bash coreutils util-linux sudo systemd systemd-sysv dbus dbus-user-session
    udev procps psmisc file less nano vim htop tree unzip zip xz-utils tar gzip
    bzip2 rsync jq lsof pciutils usbutils iproute2 iputils-ping dnsutils
    ca-certificates gnupg
)

NETWORK_PKGS=(
    curl wget git openssh-client network-manager iptables nftables
)

DEV_PKGS=(
    build-essential gcc g++ make cmake pkg-config clang lld gdb
    python3 python3-pip python3-venv python3-dev
)

apt_install_available "$ROOTFS_DIR" "${SYSTEM_PKGS[@]}"
apt_install_available "$ROOTFS_DIR" "${NETWORK_PKGS[@]}"
apt_install_available "$ROOTFS_DIR" "${DEV_PKGS[@]}"

# Verify Debian rustc/cargo were NOT pulled in as the primary toolchain.
rootfs_sh "$ROOTFS_DIR" '
    for pkg in rustc cargo; do
        if dpkg -s "$pkg" >/dev/null 2>&1; then
            echo "ERROR: Debian package $pkg must not be installed (use official Rustup)." >&2
            exit 1
        fi
    done
    # Keep unnecessary network services disabled by default.
    for svc in ssh sshd nftables; do
        if [[ -e "/etc/systemd/system/multi-user.target.wants/${svc}.service" ]]; then
            rm -f "/etc/systemd/system/multi-user.target.wants/${svc}.service"
        fi
    done
'
