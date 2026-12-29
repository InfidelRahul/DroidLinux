#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
# Stage 06: Install official latest upstream Rust toolchain via Rustup for admin.
# Installs into /home/admin/.cargo and /home/admin/.rustup with components:
# rustfmt, clippy, rust-analyzer. Never installs Debian packaged rustc/cargo.

set -euo pipefail
source "$ROOTFS_SCRIPT_DIR/lib/common.sh"

USER_NAME="${DEFAULT_USER}"
RUSTUP_CACHE="${CACHE_DIR}/rustup-init.sh"
if [[ ! -s "$RUSTUP_CACHE" ]]; then
    log_info "Downloading official Rustup installer (https://sh.rustup.rs)..."
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs -o "$RUSTUP_CACHE"
fi

# Copy installer to rootfs /tmp with safe permissions for admin execution.
cp "$RUSTUP_CACHE" "$ROOTFS_DIR/tmp/rustup-init.sh"
chmod 0644 "$ROOTFS_DIR/tmp/rustup-init.sh"

rootfs_as_user "$ROOTFS_DIR" "$USER_NAME" '
    export HOME="/home/'"${USER_NAME}"'"
    export CARGO_HOME="$HOME/.cargo"
    export RUSTUP_HOME="$HOME/.rustup"
    if [[ ! -x "$CARGO_HOME/bin/rustup" ]]; then
        sh /tmp/rustup-init.sh -y --default-toolchain stable --no-modify-path
    else
        echo "[rustup] Already installed; updating stable toolchain."
    fi
    export PATH="$CARGO_HOME/bin:$PATH"
    rustup default stable
    rustup update stable
    for comp in rustfmt clippy rust-analyzer; do
        if ! rustup component add "$comp"; then
            echo "[rustup] WARNING: component $comp unavailable for host target." >&2
        fi
    done
    rustc -vV
    rustc --version
    cargo --version
    rustup show
    rustup toolchain list
'

rm -f "$ROOTFS_DIR/tmp/rustup-init.sh"

# Write clean native ARM64 Cargo config without obsolete toolchain overrides.
mkdir -p "$ROOTFS_DIR/home/${USER_NAME}/.cargo"
cat > "$ROOTFS_DIR/home/${USER_NAME}/.cargo/config.toml" <<'EOF'
# Native ARM64 GNU/Linux Cargo configuration (official Rustup stable toolchain).
[net]
git-fetch-with-cli = true
EOF

# Ensure strict admin ownership (never leave toolchain owned by root).
rootfs_sh "$ROOTFS_DIR" "
    chown -R '${USER_NAME}:${USER_NAME}' '/home/${USER_NAME}/.cargo' '/home/${USER_NAME}/.rustup'
    rm -f /tmp/rustup-init.sh
"
