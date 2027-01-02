#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
# Shared helpers for the modular DroidLinux Debian ARM64 rootfs builder.

set -euo pipefail

log_info()  { printf '[rootfs][INFO]  %s\n' "$*"; }
log_warn()  { printf '[rootfs][WARN]  %s\n' "$*" >&2; }
log_error() { printf '[rootfs][ERROR] %s\n' "$*" >&2; }
die()       { log_error "$*"; exit 1; }

require_cmd() {
    local c="$1"
    command -v "$c" >/dev/null 2>&1 || die "required host command not found: $c"
}

detect_host_arch() {
    case "$(uname -m)" in
        aarch64|arm64) echo "arm64" ;;
        x86_64|amd64)  echo "amd64" ;;
        *) uname -m ;;
    esac
}

# Executes a command inside TARGET_DIR using chroot (when uid=0) or proot
# (when running unprivileged, e.g. on Termux/ARM64 Linux build hosts).
# Never installs or depends on proot inside the resulting rootfs.
run_in_rootfs() {
    local rootfs="$1"
    shift
    local clean_path="/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
    if [[ "$(id -u)" -eq 0 ]]; then
        local -a mounted=()
        local m host_resolv="" resolv_backed_up=0 rc=0
        for m in dev proc sys; do
            mkdir -p "$rootfs/$m"
            if ! mountpoint -q "$rootfs/$m" 2>/dev/null; then
                mount --rbind "/$m" "$rootfs/$m"
                mount --make-rslave "$rootfs/$m" 2>/dev/null || true
                mounted+=("$rootfs/$m")
            fi
        done
        if [[ -r /etc/resolv.conf ]]; then
            host_resolv="/etc/resolv.conf"
        fi
        if [[ -n "$host_resolv" ]]; then
            if [[ -L "$rootfs/etc/resolv.conf" || -e "$rootfs/etc/resolv.conf" ]]; then
                mv -f "$rootfs/etc/resolv.conf" "$rootfs/etc/resolv.conf.dl-bak"
                resolv_backed_up=1
            fi
            cp -f "$host_resolv" "$rootfs/etc/resolv.conf"
        fi
        env -i HOME=/root PATH="$clean_path" TERM=xterm-256color \
            DEBIAN_FRONTEND=noninteractive LANG=C.UTF-8 \
            chroot "$rootfs" "$@" || rc=$?
        if [[ -n "$host_resolv" ]]; then
            rm -f "$rootfs/etc/resolv.conf"
            if [[ "$resolv_backed_up" -eq 1 ]]; then
                mv -f "$rootfs/etc/resolv.conf.dl-bak" "$rootfs/etc/resolv.conf"
            fi
        fi
        local i
        for (( i=${#mounted[@]}-1; i>=0; i-- )); do
            umount -R "${mounted[i]}" 2>/dev/null || umount -l "${mounted[i]}" 2>/dev/null || true
        done
        return "$rc"
    elif command -v proot >/dev/null 2>&1; then
        local -a binds=("-b" "/dev" "-b" "/proc" "-b" "/sys")
        local host_resolv=""
        if [[ -r /etc/resolv.conf ]]; then
            host_resolv="/etc/resolv.conf"
        elif [[ -r "${PREFIX:-/data/data/com.termux/files/usr}/etc/resolv.conf" ]]; then
            host_resolv="${PREFIX:-/data/data/com.termux/files/usr}/etc/resolv.conf"
        else
            host_resolv="${CACHE_DIR:-/tmp}/dl-build-resolv.conf"
            mkdir -p "$(dirname "$host_resolv")"
            printf 'nameserver 8.8.8.8\nnameserver 1.1.1.1\n' > "$host_resolv"
        fi
        # Bind over /etc/resolv.conf even if the rootfs holds a dangling systemd-resolved symlink.
        binds+=("-b" "$host_resolv:/etc/resolv.conf")
        env -i HOME=/root PATH="$clean_path" TERM=xterm-256color \
            DEBIAN_FRONTEND=noninteractive LANG=C.UTF-8 \
            PROOT_NO_SECCOMP=1 \
            proot --link2symlink -0 -r "$rootfs" "${binds[@]}" -w /root "$@"
    else
        die "need either root (chroot) or proot on the build host to run stage inside $rootfs"
    fi
}

# Runs a shell script string inside the rootfs as root.
rootfs_sh() {
    local rootfs="$1"
    local script="$2"
    run_in_rootfs "$rootfs" /bin/bash -euo pipefail -c "$script"
}

# Runs a shell script string inside the rootfs as the specified user.
rootfs_as_user() {
    local rootfs="$1"
    local user="$2"
    local script="$3"
    run_in_rootfs "$rootfs" /usr/sbin/runuser -u "$user" -- /bin/bash -euo pipefail -c "$script" 2>/dev/null \
        || run_in_rootfs "$rootfs" /bin/su -s /bin/bash "$user" -c "set -euo pipefail; $script"
}

# Returns the APT cache directory mounted/copied inside rootfs.
apt_install_available() {
    local rootfs="$1"
    shift
    local pkgs="$*"
    rootfs_sh "$rootfs" "
        set -euo pipefail
        to_install=()
        missing=()
        for p in $pkgs; do
            if apt-cache show \"\$p\" >/dev/null 2>&1; then
                to_install+=(\"\$p\")
            else
                missing+=(\"\$p\")
            fi
        done
        if [[ \${#missing[@]} -gt 0 ]]; then
            echo \"[apt] Skipping unavailable package(s) in current Debian release: \${missing[*]}\" >&2
        fi
        if [[ \${#to_install[@]} -gt 0 ]]; then
            apt-get install -y --no-install-recommends \"\${to_install[@]}\"
        fi
    "
}

# Installs a policy-rc.d guard during build so daemons do not start against
# the host kernel / PID 1 during dpkg configure steps.
disable_service_autostart() {
    local rootfs="$1"
    mkdir -p "$rootfs/usr/sbin"
    cat > "$rootfs/usr/sbin/policy-rc.d" <<'EOF'
#!/bin/sh
exit 101
EOF
    chmod 0755 "$rootfs/usr/sbin/policy-rc.d"
}

enable_service_autostart() {
    local rootfs="$1"
    rm -f "$rootfs/usr/sbin/policy-rc.d"
}

# Writes a resolv.conf inside the rootfs temporarily for APT/curl when building
# without overriding an existing symlinked target.
ensure_build_dns() {
    local rootfs="$1"
    if [[ ! -f "$rootfs/etc/resolv.conf" ]] && [[ ! -L "$rootfs/etc/resolv.conf" ]]; then
        printf 'nameserver 1.1.1.1\nnameserver 8.8.8.8\n' > "$rootfs/etc/resolv.conf"
    fi
}

# Filters out lines matching sensitive markers before writing logs.
sanitize_cmd_output() {
    sed -E 's/(password|token|secret)=[^[:space:]]+/\1=<redacted>/gi'
}
