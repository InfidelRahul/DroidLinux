#!/bin/bash
# Check whether all required DroidLinux Ubuntu 26.04.1 LTS guest packages are
# installed, and install any missing packages via apt-get (unless --check-only
# or --rootfs is specified).
#
# Usage:
#   droidlinux-check-packages                 # check and install missing packages
#   droidlinux-check-packages --check-only    # report only (exit 1 if missing)
#   droidlinux-check-packages --rootfs DIR    # offline check against extracted rootfs

set -euo pipefail

CHECK_ONLY=0
ROOTFS=""

usage() {
    cat <<'EOF'
Usage: check-packages.sh [OPTIONS]

Options:
  --check-only     Check installed packages without running apt-get
  --rootfs DIR     Inspect an extracted Ubuntu rootfs offline (implies --check-only)
  -y, --yes        Install missing packages non-interactively (default)
  -h, --help       Show this help message
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --check-only)
            CHECK_ONLY=1
            shift
            ;;
        --rootfs)
            if [[ $# -lt 2 ]]; then
                echo "ERROR: --rootfs requires a directory path" >&2
                exit 2
            fi
            ROOTFS="$2"
            CHECK_ONLY=1
            shift 2
            ;;
        -y|--yes)
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "ERROR: unknown option: $1" >&2
            usage >&2
            exit 2
            ;;
    esac
done

if [[ -n "$ROOTFS" && ! -d "$ROOTFS" ]]; then
    echo "ERROR: rootfs directory not found: $ROOTFS" >&2
    exit 2
fi

STATUS_FILE="${ROOTFS}/var/lib/dpkg/status"

REQUIRED_PACKAGES=(
    bash
    coreutils
    grep
    ca-certificates
    dbus-bin
    dbus-daemon
    dbus-x11
    gnome-shell
    pipewire
    wireplumber
    mesa-utils
    mesa-vulkan-drivers
    libgl1-mesa-dri
    fonts-dejavu-core
)

# Pure-bash parser for dpkg status file so checks still work even if coreutils/grep fail.
status_file_has_installed() {
    local target="$1"
    [[ -f "$STATUS_FILE" ]] || return 1
    local cur_pkg=""
    local line=""
    while IFS= read -r line || [[ -n "$line" ]]; do
        if [[ -z "$line" ]]; then
            cur_pkg=""
        elif [[ "$line" == "Package: "* ]]; then
            cur_pkg="${line#Package: }"
        elif [[ "$cur_pkg" == "$target" && "$line" == "Status: "* ]]; then
            if [[ "$line" == *"install ok installed"* ]]; then
                return 0
            fi
            return 1
        fi
    done < "$STATUS_FILE"
    return 1
}

is_pkg_installed() {
    local pkg="$1"
    if [[ -z "$ROOTFS" ]] && command -v dpkg-query >/dev/null 2>&1; then
        local st=""
        st="$(dpkg-query -W -f='${Status}' "$pkg" 2>/dev/null || true)"
        [[ "$st" == "install ok installed" ]] && return 0
        return 1
    fi
    status_file_has_installed "$pkg"
}

# Include mutter-dev-bin (provides /usr/libexec/mutter-devkit) on GNOME 49+/50 (Ubuntu 26.04+).
need_mutter_devkit() {
    if [[ -n "$ROOTFS" ]]; then
        if [[ -f "$ROOTFS/etc/os-release" ]]; then
            local os_rel=""
            os_rel="$(<"$ROOTFS/etc/os-release")"
            if [[ "$os_rel" == *'VERSION_ID="26.'* || "$os_rel" == *'VERSION_ID="25.10'* || "$os_rel" == *'resolute'* ]]; then
                return 0
            fi
        fi
        # If gnome-shell exists in offline rootfs without mutter-devkit, flag it on modern builds.
        [[ -e "$ROOTFS/usr/libexec/mutter-devkit" ]] && return 0
        return 1
    fi
    if command -v gnome-shell >/dev/null 2>&1; then
        local help_out=""
        help_out="$(gnome-shell --help 2>&1 || true)"
        [[ "$help_out" == *"--devkit"* ]] && return 0
        return 1
    fi
    # If gnome-shell is not installed yet, check apt availability for mutter-dev-bin.
    if command -v apt-cache >/dev/null 2>&1; then
        apt-cache show mutter-dev-bin >/dev/null 2>&1 && return 0
    fi
    return 1
}

if need_mutter_devkit; then
    REQUIRED_PACKAGES+=(mutter-dev-bin)
fi

MISSING=()
INSTALLED_COUNT=0

echo "[packages] Checking required DroidLinux packages${ROOTFS:+ in $ROOTFS}..."
for pkg in "${REQUIRED_PACKAGES[@]}"; do
    if is_pkg_installed "$pkg"; then
        INSTALLED_COUNT=$((INSTALLED_COUNT + 1))
    else
        echo "[packages] MISSING: $pkg"
        MISSING+=("$pkg")
    fi
done

# Extra runtime binary sanity check for nested GNOME 49+/50.
if need_mutter_devkit && [[ ! -x "${ROOTFS}/usr/libexec/mutter-devkit" ]]; then
    if [[ -z "$ROOTFS" ]] && command -v mutter-devkit >/dev/null 2>&1; then
        :
    else
        already=0
        for p in "${MISSING[@]}"; do
            [[ "$p" == "mutter-dev-bin" ]] && already=1
        done
        if [[ "$already" -eq 0 ]]; then
            echo "[packages] MISSING BINARY: /usr/libexec/mutter-devkit (package: mutter-dev-bin)"
            MISSING+=(mutter-dev-bin)
        fi
    fi
fi

if [[ ${#MISSING[@]} -eq 0 ]]; then
    echo "[packages] OK: all ${INSTALLED_COUNT} required packages are installed."
    exit 0
fi

echo "[packages] ${#MISSING[@]} missing package(s): ${MISSING[*]}"

if [[ "$CHECK_ONLY" -eq 1 ]]; then
    echo "[packages] Install inside DroidLinux as virtual root with:"
    echo "  apt-get update && apt-get install -y --no-install-recommends ${MISSING[*]}"
    exit 1
fi

if ! command -v apt-get >/dev/null 2>&1; then
    echo "[packages] ERROR: apt-get not found; cannot install missing packages automatically." >&2
    exit 2
fi

APT_PREFIX=()
if [[ "${EUID:-1000}" -ne 0 ]]; then
    if command -v sudo >/dev/null 2>&1; then
        APT_PREFIX=(sudo)
    elif [[ -x /usr/local/bin/droidlinux-sudo && -n "${DROIDLINUX_SHIM:-}" && -n "${DROIDLINUX_ROOTFS:-}" ]]; then
        APT_PREFIX=(/usr/local/bin/droidlinux-sudo)
    else
        echo "[packages] ERROR: root privileges are required to run apt-get (current uid=${EUID:-unknown})." >&2
        echo "[packages] Re-run via: ubuntushim --root ... -- /usr/local/bin/droidlinux-check-packages" >&2
        echo "[packages] Or manually install: apt-get update && apt-get install -y --no-install-recommends ${MISSING[*]}" >&2
        exit 2
    fi
fi

echo "[packages] Preparing apt/dpkg directories and DNS..."
mkdir -p /tmp /var/log/apt /var/lib/apt/lists/partial /var/cache/apt/archives/partial /var/lib/dpkg/updates /var/lib/dpkg/triggers
chmod 1777 /tmp 2>/dev/null || true
if [[ ! -s /etc/resolv.conf ]]; then
    rm -f /etc/resolv.conf
    printf '# Generated by DroidLinux\nnameserver 8.8.8.8\nnameserver 1.1.1.1\n' > /etc/resolv.conf
fi

# Enable Ubuntu universe component if missing (needed for mutter-dev-bin on Ubuntu 26.04).
enable_universe_if_needed() {
    if apt-cache show mutter-dev-bin >/dev/null 2>&1; then
        return 0
    fi
    if [[ -f /etc/apt/sources.list.d/ubuntu.sources ]]; then
        if grep -q '^Components:' /etc/apt/sources.list.d/ubuntu.sources && \
           ! grep -Eq '^Components:.*\buniverse\b' /etc/apt/sources.list.d/ubuntu.sources; then
            echo "[packages] Enabling Ubuntu universe repository in ubuntu.sources..."
            sed -i 's/^Components:\(.*\)$/Components:\1 universe/' /etc/apt/sources.list.d/ubuntu.sources
            return 0
        fi
    elif [[ -f /etc/apt/sources.list ]]; then
        if ! grep -Eq '^deb .* \buniverse\b' /etc/apt/sources.list; then
            echo "[packages] Enabling Ubuntu universe repository in sources.list..."
            sed -i '/^deb /s/$/ universe/' /etc/apt/sources.list
            return 0
        fi
    fi
    return 1
}

APT_OPTS=(-o APT::Sandbox::User=root -o Acquire::Retries=3 -o Dpkg::Use-Pty=0)
echo "[packages] Updating apt package index..."
"${APT_PREFIX[@]}" env DEBIAN_FRONTEND=noninteractive apt-get "${APT_OPTS[@]}" update
if enable_universe_if_needed; then
    "${APT_PREFIX[@]}" env DEBIAN_FRONTEND=noninteractive apt-get "${APT_OPTS[@]}" update
fi
echo "[packages] Installing missing packages: ${MISSING[*]}"
"${APT_PREFIX[@]}" env DEBIAN_FRONTEND=noninteractive apt-get "${APT_OPTS[@]}" install -y --no-install-recommends "${MISSING[@]}"

echo "[packages] Verifying installation..."
STILL_MISSING=()
for pkg in "${MISSING[@]}"; do
    if ! is_pkg_installed "$pkg"; then
        STILL_MISSING+=("$pkg")
    fi
done

if [[ ${#STILL_MISSING[@]} -gt 0 ]]; then
    echo "[packages] ERROR: still missing after install: ${STILL_MISSING[*]}" >&2
    exit 1
fi

echo "[packages] OK: all required DroidLinux packages are now installed."
