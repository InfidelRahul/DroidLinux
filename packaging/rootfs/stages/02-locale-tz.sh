#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
# Stage 02: Configure timezone (Asia/Kolkata) and locale (en_IN.UTF-8).
# Works gracefully both with systemd PID 1 and in chroot/container builds.

set -euo pipefail
source "$ROOTFS_SCRIPT_DIR/lib/common.sh"

rootfs_sh "$ROOTFS_DIR" "
    apt-get install -y --no-install-recommends locales tzdata
    ln -sf /usr/share/zoneinfo/${DEFAULT_TIMEZONE} /etc/localtime
    printf '%s\n' '${DEFAULT_TIMEZONE}' > /etc/timezone
    if command -v dpkg-reconfigure >/dev/null 2>&1; then
        dpkg-reconfigure -f noninteractive tzdata >/dev/null
    fi
    if ! grep -q '^${DEFAULT_LOCALE} UTF-8' /etc/locale.gen; then
        sed -i 's/^# *${DEFAULT_LOCALE} UTF-8/${DEFAULT_LOCALE} UTF-8/' /etc/locale.gen
        grep -q '^${DEFAULT_LOCALE} UTF-8' /etc/locale.gen || printf '%s UTF-8\n' '${DEFAULT_LOCALE}' >> /etc/locale.gen
    fi
    locale-gen
    update-locale LANG=${DEFAULT_LOCALE} LC_ALL=${DEFAULT_LOCALE}
    printf 'LANG=%s\nLC_ALL=%s\n' '${DEFAULT_LOCALE}' '${DEFAULT_LOCALE}' > /etc/default/locale
    printf 'LANG=%s\n' '${DEFAULT_LOCALE}' > /etc/locale.conf
    if command -v timedatectl >/dev/null 2>&1 && [[ -d /run/systemd/system ]]; then
        timedatectl set-timezone '${DEFAULT_TIMEZONE}' || true
    else
        echo '[locale-tz] systemd PID 1 not active during build; /etc/localtime and /etc/timezone configured directly.'
    fi
    LANG=${DEFAULT_LOCALE} LC_ALL=${DEFAULT_LOCALE} locale
"
