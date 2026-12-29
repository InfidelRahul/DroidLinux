#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
# Stage 01: Bootstrap clean Debian Stable (trixie) ARM64 base rootfs.
# Supports mmdebstrap, debootstrap, or extracting an official base tarball.

set -euo pipefail
source "$ROOTFS_SCRIPT_DIR/lib/common.sh"

DEBIAN_MIRROR="${DEBIAN_MIRROR:-http://deb.debian.org/debian}"
SECURITY_MIRROR="${SECURITY_MIRROR:-http://security.debian.org/debian-security}"

if [[ -f "$ROOTFS_DIR/etc/debian_version" && -f "$ROOTFS_DIR/usr/bin/apt-get" ]]; then
    log_info "Base rootfs already initialized in $ROOTFS_DIR (Debian $(cat "$ROOTFS_DIR/etc/debian_version")); verifying sources."
else
    mkdir -p "$ROOTFS_DIR"
    case "$BOOTSTRAP_MODE" in
        mmdebstrap)
            require_cmd mmdebstrap
            log_info "Bootstrapping Debian ${DEBIAN_SUITE} (${TARGET_ARCH}) via mmdebstrap..."
            mmdebstrap --arch="$TARGET_ARCH" --variant=minbase \
                --include=apt,ca-certificates,gpgv,debian-archive-keyring \
                "$DEBIAN_SUITE" "$ROOTFS_DIR" "$DEBIAN_MIRROR"
            ;;
        debootstrap)
            require_cmd debootstrap
            log_info "Bootstrapping Debian ${DEBIAN_SUITE} (${TARGET_ARCH}) via debootstrap..."
            debootstrap --arch="$TARGET_ARCH" --variant=minbase \
                --include=apt,ca-certificates,gpgv,debian-archive-keyring \
                "$DEBIAN_SUITE" "$ROOTFS_DIR" "$DEBIAN_MIRROR"
            ;;
        tarball)
            [[ -n "$BASE_TARBALL" && -f "$BASE_TARBALL" ]] || die "missing --base-tarball file: $BASE_TARBALL"
            log_info "Extracting base Debian ${DEBIAN_SUITE} (${TARGET_ARCH}) tarball: $BASE_TARBALL"
            if [[ "$(id -u)" -eq 0 ]]; then
                tar --numeric-owner -xf "$BASE_TARBALL" -C "$ROOTFS_DIR"
            elif command -v proot >/dev/null 2>&1; then
                # Extract safely under proot --link2symlink so hardlinks/symlinks/perms stay intact on Android storage.
                proot --link2symlink -0 tar -xf "$BASE_TARBALL" -C "$ROOTFS_DIR"
            else
                tar -xf "$BASE_TARBALL" -C "$ROOTFS_DIR" --no-same-owner
            fi
            ;;
        *)
            die "unsupported BOOTSTRAP_MODE: $BOOTSTRAP_MODE"
            ;;
    esac
fi

# Verify official Debian base (refuse Ubuntu).
[[ -f "$ROOTFS_DIR/etc/os-release" ]] || die "missing /etc/os-release in $ROOTFS_DIR"
grep -qi '^ID=debian$' "$ROOTFS_DIR/etc/os-release" || die "base rootfs is NOT Debian ($(grep '^PRETTY_NAME=' "$ROOTFS_DIR/etc/os-release" || true))"

# Configure official Debian Stable deb822 APT sources.
mkdir -p "$ROOTFS_DIR/etc/apt/sources.list.d"
rm -f "$ROOTFS_DIR/etc/apt/sources.list"
cat > "$ROOTFS_DIR/etc/apt/sources.list.d/debian.sources" <<EOF
Types: deb
URIs: ${DEBIAN_MIRROR}
Suites: ${DEBIAN_SUITE} ${DEBIAN_SUITE}-updates
Components: main contrib non-free-firmware
Signed-By: /usr/share/keyrings/debian-archive-keyring.gpg

Types: deb
URIs: ${SECURITY_MIRROR}
Suites: ${DEBIAN_SUITE}-security
Components: main contrib non-free-firmware
Signed-By: /usr/share/keyrings/debian-archive-keyring.gpg
EOF

# Set clean hostname & hosts file.
echo "droidlinux" > "$ROOTFS_DIR/etc/hostname"
cat > "$ROOTFS_DIR/etc/hosts" <<'EOF'
127.0.0.1   localhost
127.0.1.1   droidlinux
::1         localhost ip6-localhost ip6-loopback
EOF

disable_service_autostart "$ROOTFS_DIR"
ensure_build_dns "$ROOTFS_DIR"

rootfs_sh "$ROOTFS_DIR" '
    arch="$(dpkg --print-architecture)"
    echo "Debian $(cat /etc/debian_version) ($arch)"
    test "$arch" = "arm64" || { echo "ERROR: expected arm64 rootfs, got $arch" >&2; exit 1; }
    mkdir -p /var/lib/apt/lists/partial /var/cache/apt/archives/partial /tmp
    chmod 1777 /tmp
    apt-get update
'
