# DroidLinux — Custom Debian Stable (Trixie) ARM64 RootFS Architecture

## Overview

`packaging/rootfs/` implements a modular, idempotent, PRoot-independent **Debian Stable (`trixie`, `13.8`) ARM64** root filesystem builder (`build-rootfs.sh` + stages `01-base.sh` … `13-package.sh`).

When built on an unprivileged ARM64 host (e.g. Termux), `proot` is used strictly as the **build runner**; the resulting rootfs contains zero PRoot packages or hooks.

## Verified Toolchain & Application Versions (2026-12-29 Build)

| Component | Source | Verified Version / Details |
|---|---|---|
| Base OS | Official Debian Stable (`trixie`) deb822 APT | `Debian GNU/Linux 13.8 (trixie)`, `arm64` |
| Default user | `stages/03-user.sh` | `admin` (`uid=1000`, `gid=1000`, shell `/usr/bin/zsh`, groups: `sudo,audio,video,render,input,plugdev,netdev`) |
| Locale & timezone | `stages/02-locale-tz.sh` | `en_IN.UTF-8`, `Asia/Kolkata` (`/etc/localtime`, `/etc/timezone`) |
| Rust toolchain | Official `https://sh.rustup.rs` (under `/home/admin/.cargo` & `.rustup`) | `rustc 1.101.0 (4fe83d837 2026-12-22)`, `cargo 1.101.0`, `rustfmt 1.12.0-stable`, `clippy 0.1.101`, `rust-analyzer 1.101.0` (`aarch64-unknown-linux-gnu`, LLVM `23.1.8`). Debian `rustc`/`cargo` explicitly excluded. |
| Shell & prompt | Debian Trixie APT + `config/zsh/` | `zsh`, `zsh-autosuggestions`, `zsh-syntax-highlighting`, `fzf`, `bat` (`batcat`), `eza`, `zoxide`, `fastfetch`, `starship 1.22.1` |
| Browser | Official Google `.deb` (`dl.google.com`) | `Google Chrome 159.0.8154.112` (`arm64`), default browser |
| Code editor | Official Microsoft deb822 APT repo | `code 1.151.1-1797642995` (`arm64`, `com.microsoft.VSCode.desktop`), Zsh + Rustup settings |
| First-party terminal | `DLDesktop` CI `52518483149` (`bae85f6`) | `dl-terminal 0.2.0` (`arm64`, original VT/ANSI/xterm engine + `portable-pty`, zero `alacritty_terminal`), default `/usr/bin/x-terminal-emulator` |
| Third-party terminal | Debian Trixie APT | `alacritty 0.15.1-3` (`arm64`, `Alacritty.desktop`, kept separate with original name) |
| DLDesktop suite | `DLDesktop` CI `52518483149` (`bae85f6`) | `11` verified `.deb`s (`dl-about`, `dl-compositor`, `dl-desktop`, `dl-edit`, `dl-files`, `dl-fonts`, `dl-icons 1.13.2`, `dl-monitor`, `dl-session`, `dl-settings`, `dl-terminal`) |
| Audio & graphics | Debian Trixie APT | `pipewire`, `wireplumber`, `pipewire-alsa`, `pipewire-pulse`, `alsa-utils`, Mesa/Vulkan/EGL/GLES2/DRM/GBM/`libinput`/`libseat`/Wayland/`xwayland` |
| Fonts | Debian Trixie APT + official Nerd Font release | `fonts-inter`, `fonts-jetbrains-mono`, `fonts-noto-core`, `fonts-noto-mono`, `fonts-noto-color-emoji`, `JetBrainsMonoNerdFont` (`0755`/`0644`) |

## Security & Credentials

- Initial passwords are **never** hardcoded in distributed scripts or printed to logs.
- Pass `--password-file FILE` (mode `0600`) or export `DL_INITIAL_PASSWORD` at build time; `stages/03-user.sh` hashes via `chpasswd -c SHA512` over stdin.
- **Change the initial `admin` password before exposing the environment to any untrusted network.**
- `PermitRootLogin no` is written to `/etc/ssh/sshd_config.d/10-dl-hardening.conf`.

## Rust Update Policy

Do not auto-upgrade Rust on desktop startup. Update explicitly when needed:

```zsh
rustup update stable
rustup component add rustfmt clippy rust-analyzer
```

## Validation Summary (`stages/12-validate.sh`)

- **Automated software validation:** `pass=58`, `warn=0`, `fail=0` (plus Zsh login-shell `rustc` compile-and-run `DL_RUST_OK` and `~/.cargo/bin` deduplication verified).
- **Hardware-pending (`hw_pending=4`):**
  1. `timedatectl` under live `systemd` PID 1
  2. Live Wayland compositor scanout, DRM/KMS, EGL/Vulkan GPU acceleration, DMA-BUF zero-copy
  3. Physical audio playback/capture via PipeWire/WirePlumber/ALSA
  4. Interactive Chrome, VS Code, Alacritty, and DLDesktop touch/HID UI on physical display
