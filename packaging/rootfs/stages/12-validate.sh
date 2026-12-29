#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
# Stage 12: Automated validation of the built Debian ARM64 rootfs.
# Clearly separates software-level checks ([PASS]/[FAIL]/[WARN]) from
# physical hardware checks ([HW-PENDING]).

set -euo pipefail
source "$ROOTFS_SCRIPT_DIR/lib/common.sh"

USER_NAME="${DEFAULT_USER}"
REPORT_FILE="${ROOTFS_DIR}/tmp/dl-validation-report.txt"

log_info "Running automated validation inside $ROOTFS_DIR..."

set +e
rootfs_sh "$ROOTFS_DIR" '
    PASS=0; FAIL=0; WARN=0; HWP=0
    pass() { printf "[PASS]       %s\n" "$*"; PASS=$((PASS+1)); }
    fail() { printf "[FAIL]       %s\n" "$*"; FAIL=$((FAIL+1)); }
    warn() { printf "[WARN]       %s\n" "$*"; WARN=$((WARN+1)); }
    hwp()  { printf "[HW-PENDING] %s\n" "$*"; HWP=$((HWP+1)); }

    # 1. Base system
    if grep -qi "^ID=debian$" /etc/os-release; then pass "OS is Debian ($(grep ^PRETTY_NAME= /etc/os-release | cut -d= -f2-))"; else fail "OS is not Debian"; fi
    arch="$(dpkg --print-architecture)"
    if [[ "$arch" == "arm64" ]]; then pass "Architecture is arm64"; else fail "Expected arm64, got $arch"; fi
    if apt-get check >/dev/null 2>&1; then pass "APT database healthy"; else fail "APT check failed"; fi
    if id "'"${USER_NAME}"'" >/dev/null 2>&1; then pass "User '"${USER_NAME}"' exists ($(id '"${USER_NAME}"'))"; else fail "User '"${USER_NAME}"' missing"; fi
    sh_val="$(getent passwd '"${USER_NAME}"' | cut -d: -f7)"
    if [[ "$sh_val" == "/usr/bin/zsh" ]]; then pass "Default shell for '"${USER_NAME}"' is /usr/bin/zsh"; else fail "Unexpected shell: $sh_val"; fi
    if [[ -f /etc/sudoers.d/'"${USER_NAME}"' ]] && visudo -cf /etc/sudoers.d/'"${USER_NAME}"' >/dev/null 2>&1; then pass "Sudoers rule valid"; else fail "Sudoers rule missing/invalid"; fi
    tz="$(cat /etc/timezone 2>/dev/null || true)"
    if [[ "$tz" == "'"${DEFAULT_TIMEZONE}"'" ]]; then pass "Timezone is $tz"; else fail "Expected '"${DEFAULT_TIMEZONE}"', got $tz"; fi
    if LANG='"${DEFAULT_LOCALE}"' LC_ALL='"${DEFAULT_LOCALE}"' locale >/dev/null 2>&1; then pass "Locale '"${DEFAULT_LOCALE}"' active"; else fail "Locale '"${DEFAULT_LOCALE}"' broken"; fi
    if [[ -d /run/systemd/system ]]; then
        timedatectl >/dev/null 2>&1 && pass "timedatectl responsive" || warn "timedatectl returned non-zero"
    else
        hwp "timedatectl requires active systemd PID 1"
    fi
    pw_len="$(awk -F: "\$1==\"'"${USER_NAME}"'\"{print length(\$2)}" /etc/shadow)"
    if [[ "${pw_len:-0}" -gt 20 ]]; then pass "Password hash configured in /etc/shadow (SHA-512)"; else warn "Account password appears locked/empty"; fi

    # 2. Essential tools (and NO Debian rustc/cargo)
    for tool in bash git curl wget gcc g++ clang lld cmake make pkg-config gdb python3 zsh starship fzf batcat eza zoxide fastfetch jq; do
        if command -v "$tool" >/dev/null 2>&1; then
            pass "Tool present: $tool"
        elif [[ "$tool" == "batcat" ]] && command -v bat >/dev/null 2>&1; then
            pass "Tool present: bat"
        else
            warn "Tool missing: $tool"
        fi
    done
    if dpkg -s rustc >/dev/null 2>&1 || dpkg -s cargo >/dev/null 2>&1; then
        fail "Debian rustc/cargo should NOT be installed"
    else
        pass "Debian rustc/cargo excluded (Rustup used)"
    fi

    # 3. Official Google Chrome & VS Code ARM64
    if command -v google-chrome-stable >/dev/null 2>&1 && [[ -f /usr/share/applications/google-chrome.desktop ]]; then
        pass "Google Chrome ARM64: $(google-chrome-stable --version)"
    else
        fail "Google Chrome ARM64 missing"
    fi
    if command -v code >/dev/null 2>&1 && { [[ -f /usr/share/applications/com.microsoft.VSCode.desktop ]] || [[ -f /usr/share/applications/code.desktop ]]; }; then
        c_arch="$(dpkg-query -W -f="\${Architecture}" code 2>/dev/null || true)"
        if [[ "$c_arch" == "arm64" ]]; then
            pass "VS Code ARM64 installed (arch=$c_arch)"
        else
            fail "VS Code architecture mismatch: $c_arch"
        fi
    else
        fail "VS Code ARM64 missing"
    fi

    # 4. DLDesktop binaries, session, terminal config
    for bin in dl-session dl-files dl-terminal dl-settings dl-monitor dl-about dl-edit; do
        if command -v "$bin" >/dev/null 2>&1; then
            if ldd "$(command -v "$bin")" 2>&1 | grep -q "not found"; then
                fail "Missing shared library for $bin"
            else
                pass "DLDesktop binary healthy: $bin"
            fi
        else
            fail "DLDesktop binary missing: $bin"
        fi
    done
    [[ -f /usr/share/wayland-sessions/dl.desktop ]] && pass "Wayland session registered: dl.desktop" || fail "dl.desktop missing"
    if command -v dl-compositor >/dev/null 2>&1; then
        pass "Standalone compositor installed: dl-compositor"
    else
        warn "dl-compositor not installed (Android-hosted guest variant)"
    fi
    if command -v alacritty >/dev/null 2>&1; then
        pass "Third-party terminal present (separate from dl-terminal): $(alacritty --version)"
    else
        warn "Third-party alacritty not installed"
    fi
    x_term="$(readlink -f /usr/bin/x-terminal-emulator 2>/dev/null || true)"
    if [[ "$x_term" == "/usr/bin/dl-terminal" ]]; then
        pass "Default x-terminal-emulator is first-party /usr/bin/dl-terminal"
    else
        fail "Expected default x-terminal-emulator=/usr/bin/dl-terminal, got $x_term"
    fi
    for cfg in config.toml keybindings.toml themes/vscode-dark.toml profiles/zsh.toml; do
        [[ -f "/home/'"${USER_NAME}"'/.config/dldesktop/terminal/$cfg" ]] && pass "Terminal config present: $cfg" || fail "Terminal config missing: $cfg"
    done

    # 5. Graphics & audio libs (software check vs hardware check)
    for lib in libwayland-client.so.0 libwayland-server.so.0 libxkbcommon.so.0 libEGL.so.1 libGLESv2.so.2 libdrm.so.2 libgbm.so.1 libvulkan.so.1; do
        if ldconfig -p 2>/dev/null | grep -q "$lib"; then pass "Library present: $lib"; else warn "Library missing: $lib"; fi
    done
    command -v pipewire >/dev/null 2>&1 && pass "PipeWire installed" || fail "PipeWire missing"
    command -v wireplumber >/dev/null 2>&1 && pass "WirePlumber installed" || fail "WirePlumber missing"
    hwp "Live Wayland compositor scanout, DRM/KMS, EGL/Vulkan GPU acceleration, DMA-BUF zero-copy"
    hwp "Physical audio playback/capture via PipeWire/WirePlumber/ALSA"
    hwp "Interactive Chrome, VS Code, and DLDesktop touch/HID UI on real display"

    printf "SUMMARY: pass=%d warn=%d fail=%d hw_pending=%d\n" "$PASS" "$WARN" "$FAIL" "$HWP"
    [[ "$FAIL" -eq 0 ]]
' | tee "$REPORT_FILE"
STATUS=${PIPESTATUS[0]}
set -e

# 6. Validate Rustup, components, Zsh PATH, and real compile+run inside Zsh login shell as admin.
log_info "Validating Rustup stable toolchain + hello-world build inside Zsh as ${USER_NAME}..."
set +e
rootfs_as_user "$ROOTFS_DIR" "$USER_NAME" '
    zsh -l -c "
        set -euo pipefail
        echo \"[zsh] SHELL=\$SHELL PATH=\$PATH\"
        which rustup rustc cargo rustfmt clippy-driver rust-analyzer
        rustc -vV
        cargo --version
        rustfmt --version
        cargo clippy --version
        rust-analyzer --version
        tmp=\"\$(mktemp -d)\"
        trap \"rm -rf \$tmp\" EXIT
        printf \"fn main() { println!(\\\"DL_RUST_OK\\\"); }\\n\" > \"\$tmp/hello.rs\"
        rustc \"\$tmp/hello.rs\" -o \"\$tmp/hello\"
        out=\"\$(\$tmp/hello)\"
        test \"\$out\" = \"DL_RUST_OK\"
        echo \"[PASS]       Compiled and executed Rust binary from Zsh login shell: \$out\"
        # Ensure Cargo PATH is not duplicated
        count=\"\$(printf \"%s\" \"\$PATH\" | tr \":\" \"\\n\" | grep -cx \"\$HOME/.cargo/bin\" || true)\"
        test \"\$count\" -eq 1 && echo \"[PASS]       ~/.cargo/bin appears exactly once in Zsh PATH\" || echo \"[WARN]       ~/.cargo/bin count in PATH=\$count\"
        # Verify starship & zsh config load cleanly
        zsh -i -c \"starship --version && alias ll && alias gs\"
    "
' | tee -a "$REPORT_FILE"
RUST_STATUS=${PIPESTATUS[0]}
set -e

[[ "$STATUS" -eq 0 && "$RUST_STATUS" -eq 0 ]] || die "Validation failed (system=$STATUS, rust/zsh=$RUST_STATUS). See $REPORT_FILE"
log_info "Automated software validation PASSED (hardware checks marked [HW-PENDING])."
