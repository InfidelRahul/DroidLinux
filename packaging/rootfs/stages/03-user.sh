#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
# Stage 03: Create default admin account with sudo, conditional hardware groups,
# and securely hashed initial password (never hardcoded or logged).

set -euo pipefail
source "$ROOTFS_SCRIPT_DIR/lib/common.sh"

USER_NAME="${DEFAULT_USER}"
ROOTFS_SHELL="/bin/bash"
if [[ -x "$ROOTFS_DIR/usr/bin/zsh" ]]; then
    ROOTFS_SHELL="/usr/bin/zsh"
fi

rootfs_sh "$ROOTFS_DIR" "
    apt-get install -y --no-install-recommends sudo passwd adduser
    if ! getent group '${USER_NAME}' >/dev/null 2>&1; then
        if ! getent group 1000 >/dev/null 2>&1; then
            groupadd -g 1000 '${USER_NAME}'
        else
            groupadd '${USER_NAME}'
        fi
    fi
    if ! id '${USER_NAME}' >/dev/null 2>&1; then
        if ! getent passwd 1000 >/dev/null 2>&1; then
            useradd -m -u 1000 -g '${USER_NAME}' -s '${ROOTFS_SHELL}' -d '/home/${USER_NAME}' '${USER_NAME}'
        else
            useradd -m -g '${USER_NAME}' -s '${ROOTFS_SHELL}' -d '/home/${USER_NAME}' '${USER_NAME}'
        fi
    fi
    mkdir -p '/home/${USER_NAME}'
    chown '${USER_NAME}:${USER_NAME}' '/home/${USER_NAME}'
    chmod 0750 '/home/${USER_NAME}'

    # Add supplementary groups ONLY when they exist in /etc/group.
    for grp in sudo audio video render input plugdev netdev; do
        if getent group \"\$grp\" >/dev/null 2>&1; then
            usermod -aG \"\$grp\" '${USER_NAME}'
        fi
    done

    # Configure password-verified sudo access for admin.
    mkdir -p /etc/sudoers.d
    printf '%s ALL=(ALL:ALL) ALL\n' '${USER_NAME}' > '/etc/sudoers.d/${USER_NAME}'
    chmod 0440 '/etc/sudoers.d/${USER_NAME}'
    visudo -cf '/etc/sudoers.d/${USER_NAME}'

    # Disable unrestricted root SSH login if OpenSSH server config dir exists.
    if [[ -d /etc/ssh ]]; then
        mkdir -p /etc/ssh/sshd_config.d
        printf 'PermitRootLogin no\nPasswordAuthentication yes\n' > /etc/ssh/sshd_config.d/10-dl-hardening.conf
        chmod 0644 /etc/ssh/sshd_config.d/10-dl-hardening.conf
    fi
"

# Supply initial password securely via protected file or masked env var.
# Never echo or log the password value.
PW_VAL=""
if [[ -n "${PASSWORD_FILE:-}" && -f "$PASSWORD_FILE" ]]; then
    PW_VAL="$(tr -d '\r\n' < "$PASSWORD_FILE")"
elif [[ -n "${DL_INITIAL_PASSWORD:-}" ]]; then
    PW_VAL="$DL_INITIAL_PASSWORD"
fi

if [[ -n "$PW_VAL" ]]; then
    printf '%s:%s\n' "$USER_NAME" "$PW_VAL" | run_in_rootfs "$ROOTFS_DIR" /usr/sbin/chpasswd -c SHA512
    unset PW_VAL
    log_info "Configured SHA-512 hashed initial password for '${USER_NAME}' (change before exposing to untrusted networks)."
else
    # Verify whether a hash already exists before warning.
    HAS_HASH="$(rootfs_sh "$ROOTFS_DIR" "awk -F: '\$1==\"${USER_NAME}\"{print length(\$2)}' /etc/shadow")"
    if [[ "${HAS_HASH:-0}" -gt 10 ]]; then
        log_info "Preserving existing hashed password for '${USER_NAME}'."
    else
        log_warn "No password supplied (--password-file / DL_INITIAL_PASSWORD); '${USER_NAME}' account password remains locked."
    fi
fi
