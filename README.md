# DroidLinux

Unrooted, native `arm64` **Hybrid Linux runtime** on Android, built in **Rust** with a thin Kotlin Android host shell.

## Architecture Overview

Android runs a real `aarch64` Linux kernel. DroidLinux avoids CPU emulation (no QEMU) and avoids `ptrace` (no `proot`). Non-trapped Linux syscalls run natively on the host kernel while `shim-core` (`#![no_std]` seccomp-BPF + `SIGSYS` on a `512 KiB` `sigaltstack`) and optional `preload-fastpath` (`LD_PRELOAD`) handle virtual rootfs translation, direct RW filesystem access (optional OverlayFS retained), userland ELF64 execution, virtual credentials (`fakeroot-shm`), and Wayland/GPU/AAudio/VA-API host bridging.

`DL/` is kept strictly **distro-agnostic and DE-agnostic**. The standalone cross-platform **`dl`** desktop environment (`dl-core`, `dl-graphics`, `dl-ipc`, `dl-ui`, `dl-kit`, `dl-compositor`, `dl-shell`, `dl-session`, `dl-platform-linux`, and built-in Linux apps) lives in the sibling repository at `../dl-desktop/` (`InfidelRahul/DLDesktop`, branch **`main`** — zero immutable commit pins). See `../dl-desktop/docs/ARCHITECTURE_BOUNDARIES.md` for strict platform ownership rules.

> [!NOTE]
> The older Ubuntu + GNOME + `systemd` PID 1 + `gdm3` / `gdm-shim` prototype is preserved on git tag `archive/ubuntu-systemd-gdm3`.

## Workspace Layout

```text
DL/
├── Cargo.toml                      # Workspace root (9 crates)
├── .cargo/config.toml              # Cross-compile linkers (full glibc + Android NDK/Termux)
├── crates/
│   ├── host-probe/                 # Kernel & SELinux capability probe
│   ├── shim-core/                  # #![no_std] seccomp BPF + SIGSYS + VFS + ELF64 + SysV fallback
│   ├── fakeroot-shm/               # #![no_std] memfd shared arena + futex lock + pid_creds + fakeroot.bin
│   ├── logind-shim/                # Standalone org.freedesktop.login1 + user-scope D-Bus service
│   ├── wayland-bridge/             # Legacy compositor + shared AAudio + VA-API/AMediaCodec bridges
│   ├── dl-platform-android/        # ANativeWindow, AHardwareBuffer, EGLImage, native fences, ahb-bridge
│   ├── android-jni/                # cdylib (libdesktop_host.so) JNI + DlCompositorServer + A11y bridge
│   ├── gpu-host/                   # Vulkan capability probe/proxy (Path A Turnip/Zink, Path B fallback)
│   └── preload-fastpath/           # Optional LD_PRELOAD userspace path/UID accelerator
├── packaging/
│   └── rootfs/                     # Modular Debian Stable (trixie) ARM64 rootfs builder (01–13)
├── scripts/
│   ├── build-libxkbcommon-android.sh
│   └── pack-android-debs.sh        # Stages 10 verified guest .deb packages (excl. dl-compositor)
├── tests/
│   ├── run_host_probe.sh           # Build & run Phase 0 probe
│   ├── test_bash.sh                # Guest /bin/bash boot gate
│   ├── test_shim_mini.sh           # Live freestanding arm64 ELF64 + OverlayFS + SysV test
│   ├── test_phase2.sh              # Live dbus-daemon + gdbus org.freedesktop.login1 test
│   ├── test_wayland_bridge.py      # Live Wayland, SCM_RIGHTS, AAudio, and VA-API test
│   └── stage_jni_libs.sh           # Build workspace & stage jniLibs/arm64-v8a/lib*.so
├── docs/
│   ├── BLUEPRINT.md                # Active Hybrid + ../dl-desktop + Debian blueprint
│   └── phase0-probe-results.md     # Recorded Android 15 kernel 6.6 baseline
└── android/                        # Thin Kotlin Android shell (DesktopActivity, DesktopService, Presentation, Input)
```

## Build & Verify

```bash
# Build all Android Rust crates (with NDK 29) and stage jniLibs/arm64-v8a/lib*.so
./tests/stage_jni_libs.sh aarch64-linux-android

# Build the Android APK with the committed Gradle 9.7.1 wrapper
cd android && ./gradlew assembleDebug

# Provisioning guest DLDesktop packages (.deb) safely inside the rootfs
# DesktopService.kt runs `dpkg -i --force-confdef --force-confold` and only
# writes `/etc/dl/debs-stamp` after exit code 0 (preserving user /etc configs).

# Run live verification checks on an arm64 Android device
./target/aarch64-linux-android/release/host-probe
./tests/test_shim_mini.sh
./tests/test_phase2.sh
python3 tests/test_wayland_bridge.py
./target/aarch64-linux-android/release/gpu-host --probe

# Test an extracted arm64 Linux rootfs /bin/bash boot gate
./tests/test_bash.sh /path/to/arm64-rootfs
```

## Git Convention

Every individual feature and bug fix is committed separately (never squashing an entire phase into one commit) for clean debugging, `git bisect`, and cherry-picking.
