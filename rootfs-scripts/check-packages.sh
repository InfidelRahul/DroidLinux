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
    gnome-control-center
    evolution-data-server
    ibus
    pipewire
    pipewire-bin
    wireplumber
    libspa-0.2-modules
    mesa-utils
    mesa-vulkan-drivers
    libgl1-mesa-dri
    fonts-dejavu-core
    adwaita-icon-theme
    librsvg2-common
    glycin-loaders
    bubblewrap
    ubuntu-wallpapers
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
REINSTALL=()
INSTALLED_COUNT=0

add_missing_unique() {
    local pkg="$1"
    local p=""
    for p in "${MISSING[@]}"; do
        [[ "$p" == "$pkg" ]] && return 0
    done
    MISSING+=("$pkg")
}

check_required_binary() {
    local bin_path="$1"
    local pkg="$2"
    local bin_name="${bin_path##*/}"
    if [[ -x "${ROOTFS}${bin_path}" ]]; then
        return 0
    fi
    if [[ -z "$ROOTFS" ]] && command -v "$bin_name" >/dev/null 2>&1; then
        return 0
    fi
    if is_pkg_installed "$pkg"; then
        echo "[packages] MISSING BINARY: ${bin_path} (reinstalling package: ${pkg})"
        REINSTALL+=("$pkg")
    else
        echo "[packages] MISSING BINARY: ${bin_path} (package: ${pkg})"
        add_missing_unique "$pkg"
    fi
}

echo "[packages] Checking required DroidLinux packages${ROOTFS:+ in $ROOTFS}..."
for pkg in "${REQUIRED_PACKAGES[@]}"; do
    if is_pkg_installed "$pkg"; then
        INSTALLED_COUNT=$((INSTALLED_COUNT + 1))
    else
        echo "[packages] MISSING: $pkg"
        add_missing_unique "$pkg"
    fi
done

# Runtime binary sanity checks so missing executables are caught even if dpkg status is stale.
check_required_binary "/usr/bin/pipewire" "pipewire-bin"
check_required_binary "/usr/bin/wireplumber" "wireplumber"
check_required_binary "/usr/bin/ibus-daemon" "ibus"
check_required_binary "/usr/libexec/evolution-source-registry" "evolution-data-server"
check_required_binary "/usr/bin/gnome-control-center" "gnome-control-center"
if [[ ! -f "${ROOTFS}/usr/share/glib-2.0/schemas/org.gnome.shell.gschema.xml" ]]; then
    echo "[packages] MISSING SCHEMA: /usr/share/glib-2.0/schemas/org.gnome.shell.gschema.xml (package: gnome-shell-common)"
    if is_pkg_installed "gnome-shell-common"; then
        REINSTALL+=("gnome-shell-common")
    else
        add_missing_unique "gnome-shell-common"
    fi
fi
if need_mutter_devkit; then
    check_required_binary "/usr/libexec/mutter-devkit" "mutter-dev-bin"
fi

has_org_gnome_shell_schema() {
    if command -v gsettings >/dev/null 2>&1; then
        gsettings list-schemas 2>/dev/null | grep -qx 'org.gnome.shell'
        return $?
    fi
    return 1
}

repair_overlay_caches() {
    local schema_dir="/usr/share/glib-2.0/schemas"
    local compiled="${schema_dir}/gschemas.compiled"
    local repaired=0
    if command -v glib-compile-schemas >/dev/null 2>&1 && [[ -d "$schema_dir" ]]; then
        local xml_count=0
        for f in "$schema_dir"/*.gschema.xml; do
            [[ -e "$f" ]] && xml_count=$((xml_count + 1))
        done
        if [[ ! -s "$compiled" ]] || ! has_org_gnome_shell_schema; then
            echo "[packages] Recompiling GLib schemas (xml_count=${xml_count}, dir=${schema_dir})..."
            glib-compile-schemas "$schema_dir" 2>&1 || echo "[packages] WARNING: glib-compile-schemas exited non-zero"
            repaired=1
            local comp_bytes=0
            [[ -f "$compiled" ]] && comp_bytes="$(wc -c < "$compiled" 2>/dev/null || echo 0)"
            if has_org_gnome_shell_schema; then
                echo "[packages] GLib schemas repaired (compiled=${comp_bytes} bytes, org.gnome.shell=present)."
            else
                echo "[packages] WARNING: org.gnome.shell still missing after glib-compile-schemas (xml_count=${xml_count}, compiled=${comp_bytes} bytes)"
                ls -la "$schema_dir/org.gnome.shell"* "$compiled" 2>&1 || true
            fi
        else
            echo "[packages] GLib schemas OK (xml_count=${xml_count}, org.gnome.shell=present)."
        fi
    fi
    if [[ "$repaired" -eq 1 ]]; then
        if command -v update-desktop-database >/dev/null 2>&1 && [[ -d /usr/share/applications ]]; then
            echo "[packages] Refreshing desktop database..."
            update-desktop-database /usr/share/applications || true
        fi
        if command -v gio-querymodules >/dev/null 2>&1 && [[ -d /usr/lib/aarch64-linux-gnu/gio/modules ]]; then
            echo "[packages] Refreshing GIO module cache..."
            gio-querymodules /usr/lib/aarch64-linux-gnu/gio/modules || true
        fi
    fi
}

if [[ ${#MISSING[@]} -eq 0 && ${#REINSTALL[@]} -eq 0 ]]; then
    if [[ "$CHECK_ONLY" -eq 0 ]]; then
        repair_overlay_caches
    fi
    echo "[packages] OK: all ${INSTALLED_COUNT} required packages and binaries are installed."
    exit 0
fi

if [[ ${#MISSING[@]} -gt 0 ]]; then
    echo "[packages] ${#MISSING[@]} missing package(s): ${MISSING[*]}"
fi
if [[ ${#REINSTALL[@]} -gt 0 ]]; then
    echo "[packages] ${#REINSTALL[@]} package(s) missing binaries (will reinstall): ${REINSTALL[*]}"
fi

if [[ "$CHECK_ONLY" -eq 1 ]]; then
    echo "[packages] Install inside DroidLinux as virtual root with:"
    if [[ ${#MISSING[@]} -gt 0 ]]; then
        echo "  apt-get update && apt-get install -y --no-install-recommends ${MISSING[*]}"
    fi
    if [[ ${#REINSTALL[@]} -gt 0 ]]; then
        echo "  apt-get install -y --reinstall --no-install-recommends ${REINSTALL[*]}"
    fi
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
        echo "[packages] Re-run via: linuxshim --root ... -- /usr/local/bin/droidlinux-check-packages" >&2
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
if [[ ${#MISSING[@]} -gt 0 ]]; then
    echo "[packages] Installing missing packages: ${MISSING[*]}"
    "${APT_PREFIX[@]}" env DEBIAN_FRONTEND=noninteractive apt-get "${APT_OPTS[@]}" install -y --no-install-recommends "${MISSING[@]}"
fi
if [[ ${#REINSTALL[@]} -gt 0 ]]; then
    echo "[packages] Reinstalling packages with missing binaries: ${REINSTALL[*]}"
    "${APT_PREFIX[@]}" env DEBIAN_FRONTEND=noninteractive apt-get "${APT_OPTS[@]}" install -y --reinstall --no-install-recommends "${REINSTALL[@]}"
fi

echo "[packages] Verifying installation..."
STILL_MISSING=()
for pkg in "${MISSING[@]}" "${REINSTALL[@]}"; do
    if ! is_pkg_installed "$pkg"; then
        STILL_MISSING+=("$pkg")
    fi
done

if [[ ${#STILL_MISSING[@]} -gt 0 ]]; then
    echo "[packages] ERROR: still missing after install: ${STILL_MISSING[*]}" >&2
    exit 1
fi

repair_overlay_caches
echo "[packages] OK: all required DroidLinux packages are now installed."
