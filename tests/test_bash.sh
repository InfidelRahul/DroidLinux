#!/usr/bin/env bash
# Phase 1 verification gate: boot /bin/bash from an Ubuntu 26.04.1 LTS arm64 rootfs.
# Usage: ./tests/test_bash.sh /path/to/ubuntu-26.04.1-rootfs

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
ROOTFS="${1:-}"
SHIM="${DROIDLINUX_SHIM:-$ROOT/target/aarch64-linux-android/release/ubuntushim}"
RUN_DIR="$(mktemp -d)"
trap 'rm -rf "$RUN_DIR"' EXIT

if [[ -z "$ROOTFS" || ! -d "$ROOTFS" ]]; then
    echo "Usage: $0 <path-to-ubuntu-26.04.1-rootfs>" >&2
    exit 1
fi
if [[ ! -x "$SHIM" ]]; then
    echo "ERROR: ubuntushim not built at $SHIM" >&2
    exit 1
fi

mkdir -p "$RUN_DIR/shm" "$RUN_DIR/user-1000"
chmod 0700 "$RUN_DIR/user-1000"

echo "==> Running Phase 1 bash gate via $SHIM"
"$SHIM" --rootfs "$ROOTFS" --run-dir "$RUN_DIR" -- /bin/bash -ec '
    set -euo pipefail
    echo "[1] ls /"
    ls / >/dev/null
    echo "[2] cat /etc/os-release"
    grep -E "^(NAME|VERSION)=" /etc/os-release
    echo "[3] pipes"
    out="$(printf "alpha\nbeta\ngamma\n" | grep beta | tr a-z A-Z)"
    [[ "$out" == "BETA" ]]
    echo "[4] subshells and cwd clamp"
    cd /../../../../../../etc
    [[ "$(pwd)" == "/etc" ]]
    echo "[5] identity check (non-root default uid=1000)"
    [[ "$(id -u)" == "1000" ]]
    [[ "$(id -g)" == "1000" ]]
    echo "[6] virtual /proc/self/exe"
    [[ "$(readlink /proc/self/exe)" == "/bin/bash" ]]
    echo "PASS: all Phase 1 bash assertions succeeded"
'
