#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
# Modular reproducible Debian Stable (trixie) ARM64 rootfs builder for DroidLinux.
#
# Usage:
#   ./packaging/rootfs/build-rootfs.sh \
#     --target-dir /path/to/staging/debian-trixie-dl-arm64 \
#     [--bootstrap mmdebstrap|debootstrap|tarball] \
#     [--base-tarball /path/to/debian-trixie-arm64.tar.xz] \
#     [--debs-dir /path/to/dl-desktop/target/deb] \
#     [--password-file /path/to/secret-file] \
#     [--cache-dir /path/to/cache] \
#     [--out-archive /path/to/debian-trixie-dl-arm64.tar.xz] \
#     [--stages 01-base,02-locale-tz,...] \
#     [--skip-package]
#
# Password supply (never hardcoded in scripts, never logged):
#   Pass --password-file FILE (recommended, mode 0600) or export DL_INITIAL_PASSWORD.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
# shellcheck source=lib/common.sh
source "$SCRIPT_DIR/lib/common.sh"

export ROOTFS_SCRIPT_DIR="$SCRIPT_DIR"
export DEBIAN_SUITE="trixie"
export TARGET_ARCH="arm64"
export DEFAULT_USER="admin"
export DEFAULT_TIMEZONE="Asia/Kolkata"
export DEFAULT_LOCALE="en_IN.UTF-8"

TARGET_DIR=""
BOOTSTRAP_MODE="auto"
BASE_TARBALL=""
DEBS_DIR=""
PASSWORD_FILE=""
CACHE_DIR="${SCRIPT_DIR}/.cache"
OUT_ARCHIVE=""
STAGES_FILTER=""
SKIP_PACKAGE=0
KEEP_APT_CACHE=0

ALL_STAGES=(
    01-base
    02-locale-tz
    03-user
    04-packages-base
    05-dev-libs
    06-rustup
    07-zsh
    08-chrome
    09-vscode
    10-audio-fonts
    11-dldesktop
    12-validate
    13-package
)

while [[ $# -gt 0 ]]; do
    case "$1" in
        --target-dir)    TARGET_DIR="${2:?missing --target-dir}"; shift 2 ;;
        --bootstrap)     BOOTSTRAP_MODE="${2:?missing --bootstrap}"; shift 2 ;;
        --base-tarball)  BASE_TARBALL="${2:?missing --base-tarball}"; shift 2 ;;
        --debs-dir)      DEBS_DIR="${2:?missing --debs-dir}"; shift 2 ;;
        --password-file) PASSWORD_FILE="${2:?missing --password-file}"; shift 2 ;;
        --cache-dir)     CACHE_DIR="${2:?missing --cache-dir}"; shift 2 ;;
        --out-archive)   OUT_ARCHIVE="${2:?missing --out-archive}"; shift 2 ;;
        --stages)        STAGES_FILTER="${2:?missing --stages}"; shift 2 ;;
        --suite)         export DEBIAN_SUITE="${2:?missing --suite}"; shift 2 ;;
        --skip-package)  SKIP_PACKAGE=1; shift ;;
        --keep-apt-cache) KEEP_APT_CACHE=1; shift ;;
        -h|--help)
            sed -n '2,20p' "$0"
            exit 0
            ;;
        *) die "unknown argument: $1" ;;
    esac
done

[[ -n "$TARGET_DIR" ]] || die "--target-dir is required"
if [[ -z "$OUT_ARCHIVE" ]]; then
    OUT_ARCHIVE="${TARGET_DIR}.tar.xz"
fi
if [[ -z "$DEBS_DIR" ]]; then
    if [[ -d "$SCRIPT_DIR/../../../dl-desktop/target/deb" ]]; then
        DEBS_DIR="$(cd "$SCRIPT_DIR/../../../dl-desktop/target/deb" && pwd)"
    elif [[ -d "$SCRIPT_DIR/../../android/app/src/main/assets/dl/debs" ]]; then
        DEBS_DIR="$(cd "$SCRIPT_DIR/../../android/app/src/main/assets/dl/debs" && pwd)"
    fi
fi

if [[ "$BOOTSTRAP_MODE" == "auto" ]]; then
    if [[ -n "$BASE_TARBALL" ]]; then
        BOOTSTRAP_MODE="tarball"
    elif command -v mmdebstrap >/dev/null 2>&1; then
        BOOTSTRAP_MODE="mmdebstrap"
    elif command -v debootstrap >/dev/null 2>&1; then
        BOOTSTRAP_MODE="debootstrap"
    else
        die "no bootstrap method available: install mmdebstrap/debootstrap or pass --base-tarball"
    fi
fi

export ROOTFS_DIR="$TARGET_DIR"
export BOOTSTRAP_MODE BASE_TARBALL DEBS_DIR PASSWORD_FILE CACHE_DIR OUT_ARCHIVE KEEP_APT_CACHE

mkdir -p "$CACHE_DIR" "$(dirname "$TARGET_DIR")"

if [[ -n "$PASSWORD_FILE" ]]; then
    [[ -f "$PASSWORD_FILE" ]] || die "password file not found: $PASSWORD_FILE"
fi

should_run_stage() {
    local stage="$1"
    if [[ "$stage" == "13-package" && "$SKIP_PACKAGE" -eq 1 ]]; then
        return 1
    fi
    if [[ -z "$STAGES_FILTER" ]]; then
        return 0
    fi
    [[ ",$STAGES_FILTER," == *",$stage,"* ]]
}

log_info "DroidLinux RootFS builder starting"
log_info "  suite=${DEBIAN_SUITE} arch=${TARGET_ARCH} host_arch=$(detect_host_arch)"
log_info "  bootstrap=${BOOTSTRAP_MODE} target=${ROOTFS_DIR}"
log_info "  debs_dir=${DEBS_DIR:-<none>} cache_dir=${CACHE_DIR}"

# Guard against running services inside the rootfs during package configuration.
cleanup() {
    if [[ -d "$ROOTFS_DIR" ]]; then
        enable_service_autostart "$ROOTFS_DIR"
    fi
}
trap cleanup EXIT

for stage in "${ALL_STAGES[@]}"; do
    if ! should_run_stage "$stage"; then
        continue
    fi
    stage_script="$SCRIPT_DIR/stages/${stage}.sh"
    [[ -f "$stage_script" ]] || die "missing stage script: $stage_script"
    log_info "=== Running stage: $stage ==="
    if [[ "$stage" != "01-base" && "$stage" != "13-package" ]]; then
        disable_service_autostart "$ROOTFS_DIR"
        ensure_build_dns "$ROOTFS_DIR"
    fi
    bash "$stage_script"
    log_info "=== Completed stage: $stage ==="
done

log_info "All requested stages completed successfully."
