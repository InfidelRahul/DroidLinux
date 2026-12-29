# DroidLinux — Modular Debian Stable (Trixie) ARM64 RootFS Pipeline

Builds a portable, systemd-compatible, PRoot-independent **Debian Stable (`trixie`) ARM64** root filesystem featuring:

- **Default user:** `admin` (UID 1000, primary group `admin`, shell `/usr/bin/zsh`, `sudo` via `/etc/sudoers.d/admin`, conditional hardware groups `audio`/`video`/`render`/`input`/`plugdev`/`netdev`)
- **Timezone & locale:** `Asia/Kolkata`, `en_IN.UTF-8`
- **Official Rust toolchain:** latest upstream **Rustup** `stable` (`aarch64-unknown-linux-gnu`) under `/home/admin/.cargo` and `/home/admin/.rustup` with `rustfmt`, `clippy`, and `rust-analyzer` (Debian `rustc`/`cargo` explicitly excluded)
- **Zsh developer environment:** `zsh`, `zsh-autosuggestions`, `zsh-syntax-highlighting`, `zsh-completions`, `fzf`, `bat`, `eza`, `zoxide`, `command-not-found`, `fastfetch`, `starship` (two-line prompt, VS Code Dark+ palette, modular `~/.config/zsh/*.zsh`)
- **Desktop apps:** official **Google Chrome ARM64** (`.deb`), official **Visual Studio Code ARM64** (Microsoft deb822 APT repo)
- **DLDesktop:** complete Debian `.deb` suite (`dl-fonts`, `dl-icons`, `dl-session`, `dl-compositor` when standalone, `dl-files`, `dl-terminal`, `dl-settings`, `dl-monitor`, `dl-about`, `dl-edit`, `dl-desktop`)
- **Audio, graphics & fonts:** PipeWire, WirePlumber, ALSA utils, Mesa/Vulkan/DRM/GBM/Wayland runtime libs, Noto Sans/Mono/Color Emoji, Inter, JetBrains Mono, and JetBrainsMono Nerd Font

## Stage Layout

| Stage | Script | Responsibility |
|---|---|---|
| 01 | `stages/01-base.sh` | Debian Stable ARM64 bootstrap (`mmdebstrap`, `debootstrap`, or `--base-tarball`) + deb822 APT sources |
| 02 | `stages/02-locale-tz.sh` | `Asia/Kolkata` + `en_IN.UTF-8` (graceful without systemd PID 1) |
| 03 | `stages/03-user.sh` | `admin` user, sudoers, conditional groups, SHA-512 password hash via protected stdin, SSH hardening |
| 04 | `stages/04-packages-base.sh` | Essential system, networking, and C/C++/Python dev packages (excludes Debian `rustc`/`cargo`) |
| 05 | `stages/05-dev-libs.sh` | Native Rust/Wayland/DRM/GBM/EGL/GLES/input/seat/PipeWire/font dev libraries |
| 06 | `stages/06-rustup.sh` | Official `https://sh.rustup.rs` installed for `admin` + `rustfmt`, `clippy`, `rust-analyzer` |
| 07 | `stages/07-zsh.sh` | Zsh packages, Starship prompt, modular `~/.zshrc` & `~/.config/zsh/*.zsh` |
| 08 | `stages/08-chrome.sh` | Official Google Chrome ARM64 `.deb`, architecture verification, default browser |
| 09 | `stages/09-vscode.sh` | Official Microsoft VS Code ARM64 APT repo + Zsh/Rustup user settings |
| 10 | `stages/10-audio-fonts.sh` | PipeWire/WirePlumber/ALSA, Mesa/Vulkan/Wayland runtime, Noto + Nerd Font |
| 11 | `stages/11-dldesktop.sh` | DLDesktop `.deb` install, Wayland session, terminal TOML configs, Dock/XDG defaults |
| 12 | `stages/12-validate.sh` | Automated checks separating `[PASS]`/`[FAIL]`/`[WARN]` from `[HW-PENDING]` |
| 13 | `stages/13-package.sh` | Cleanup & reproducible `tar.xz` + `.sha256` archive generation |

## Usage

Supply the initial password securely via `--password-file` (mode `0600`) or `DL_INITIAL_PASSWORD` environment variable. Passwords are never hardcoded in scripts and never printed to logs. **Change the initial password before exposing the environment to any untrusted network.**

### Linux workstation / CI (`mmdebstrap` or `debootstrap`)

```bash
./packaging/rootfs/build-rootfs.sh \
  --target-dir /tmp/build/debian-trixie-dl-arm64 \
  --bootstrap mmdebstrap \
  --debs-dir ../dl-desktop/target/deb \
  --password-file /path/to/initial-password.txt \
  --out-archive /tmp/build/debian-trixie-dl-arm64.tar.xz
```

### Unprivileged ARM64 build host (Termux + `proot` reusing clean Debian tarball)

`proot` is used **only as the build runner**; the resulting rootfs has zero dependency on PRoot.

```bash
./packaging/rootfs/build-rootfs.sh \
  --target-dir ~/rootfs/debian-trixie-dl-custom-arm64 \
  --bootstrap tarball \
  --base-tarball ~/rootfs/debian-trixie-arm64.tar.xz \
  --debs-dir ../dl-desktop/target/deb \
  --password-file ~/.config/dl-build-pw \
  --out-archive ~/rootfs/debian-trixie-dl-custom-arm64.tar.xz
```

### Re-running specific stages

```bash
./packaging/rootfs/build-rootfs.sh \
  --target-dir ~/rootfs/debian-trixie-dl-custom-arm64 \
  --bootstrap tarball \
  --stages 11-dldesktop,12-validate \
  --skip-package
```
