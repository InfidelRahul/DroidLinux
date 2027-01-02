# DroidLinux Distro Compatibility & Portability

> **Status:** Grounded in `packaging/rootfs/`, `RootfsManager.kt`, and sibling `DLDesktop/packaging/`. See [`docs/migration-status.md`](./migration-status.md) for current verification tiers.

---

## 1. Distribution Independence Invariant

Portable runtime code (`shim-core`, `fakeroot-shm`, `host-probe`, `gpu-host`, `logind-shim`) and `DLDesktop` core crates do **not** require Ubuntu, Debian, `dpkg`, `apt`, or `systemd` PID 1. Distribution-specific provisioning lives exclusively in `packaging/rootfs/` and `DLDesktop/packaging/`.

## 2. Distribution Validation Matrix

| Distribution | Arch | Status | Notes |
|---|---|---|---|
| **Debian 13 (`trixie`)** | `arm64` | `IMPLEMENTED (PIPELINE)` / `HW VALIDATION PENDING` | Primary target (`packaging/rootfs/stages/01-base.sh`..`13-package.sh`); `01-base.sh` enforces `ID=debian` & `arm64`. |
| **Conventional Linux (`x86_64`)** | `x86_64` | `HOST TESTED` (`DLDesktop`) | `DLDesktop` crates compiled & tested on Ubuntu 24.04 `x86_64` with zero Android dependencies (`dl-platform-linux`). |
| **2nd ARM64 distribution** (e.g., Arch Linux ARM / Fedora ARM64) | `arm64` | `NOT YET VALIDATED` | Requires separate rootfs builder stage set + validation of dynamic linking, `DLDesktop`, GPU, audio, input, and session startup. |

## 3. Phase J Hardening Completed

- `packaging/rootfs/lib/common.sh`: root (`uid == 0`) `chroot` path now bind-mounts `/dev`, `/proc`, and `/sys` (`--rbind` + `--make-rslave`), stages `/etc/resolv.conf` safely (backing up any existing symlink/file), and cleans up in reverse order on return.
- `RootfsManager.kt`: `needsDebInstall()` now verifies `usr/bin/dl-edit` alongside the other 6 core `DLDesktop` binaries.
- `AndroidManifest.xml`: restricted `HostProbeActivity` to `android:exported="false"` (launched internally from `DesktopActivity`).

## 4. Remaining Portability & Supply-Chain Items

- Pin downloads with HTTPS + SHA-256/GPG verification across `packaging/rootfs/stages/{01-base,06-rustup,07-zsh,08-chrome,09-vscode,10-audio-fonts}.sh` and `scripts/build-libxkbcommon-android.sh`.
- Parameterize `DEFAULT_USER`, `DEFAULT_TIMEZONE`, and `DEFAULT_LOCALE` via CLI flags/env overrides in `packaging/rootfs/build-rootfs.sh` (currently hardcoded `admin`, `Asia/Kolkata`, `en_IN.UTF-8`).
- Add reproducible `tar` flags (`--sort=name`, `--mtime`, `--owner=0 --group=0`) in `13-package.sh` and clear `/etc/machine-id`.
- Stage rootfs tarball extraction into a temporary sibling dir before atomic rename in `RootfsManager.kt` and add fail-closed handling when `.deb` install exits non-zero.
- Add Android release `signingConfig`, launcher icons (`mipmap-*`), and update `DLDesktop/packaging/{arch,fedora,opensuse}/` to include `dl-edit` and `dl-compositor`.
