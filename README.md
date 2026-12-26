# DroidLinux

Unrooted, native `arm64` **Ubuntu 26.04.1 LTS minimal desktop (GNOME)** runtime on Android, built in **Rust** with a Kotlin Android app shell.

## Architecture Overview

Android runs a real `aarch64` Linux kernel. DroidLinux avoids CPU emulation (no QEMU) and avoids `ptrace` (no `proot`). Most Linux syscalls run natively on the host kernel while `shim-core` (`#![no_std]` seccomp-BPF + `SIGSYS` on a 64 KiB `sigaltstack`) and `preload-fastpath` (`LD_PRELOAD`) handle virtual rootfs translation, 2-layer OverlayFS, userland ELF64 execution, virtual credentials (`uid=1000` default for GNOME, `uid=0` via `--root` / `sudo`), and zero-copy Wayland/GPU/AAudio/VA-API bridging.

## Workspace Layout

```text
DroidLinux/
├── Cargo.toml                      # Workspace root (all 9 crates)
├── .cargo/config.toml              # Cross-compile linkers (musl static + Android NDK/Termux)
├── crates/
│   ├── host-probe/                 # Phase 0: kernel & SELinux capability probe
│   ├── shim-core/                  # Phase 1–2: #![no_std] seccomp BPF + SIGSYS + VFS + OverlayFS + ELF64
│   ├── fakeroot-shm/               # Phase 2: #![no_std] memfd shared arena + futex lock + fakeroot.bin
│   ├── logind-shim/                # Phase 2: D-Bus v1 org.freedesktop.login1 service
│   ├── gdm-shim/                   # Opt-in org.gnome.DisplayManager <-> greetd D-Bus adapter
│   ├── wayland-bridge/             # Phase 3–5: Wayland compositor + AAudio + VA-API/AMediaCodec
│   ├── android-jni/                # Phase 3–4: cdylib (libdesktop_host.so) JNI + ANativeWindow/AHB
│   ├── gpu-host/                   # Phase 4: Vulkan capability proxy (Turnip/Zink, Venus/PanVK)
│   └── preload-fastpath/           # Phase 4: LD_PRELOAD userspace path/UID accelerator
├── rootfs-scripts/
│   └── prep-26.04.sh               # Strip snapd, configure uid=1000 ubuntu user, PipeWire, Mesa
├── tests/
│   ├── run_host_probe.sh           # Build & run Phase 0 probe
│   ├── test_bash.sh                # Ubuntu 26.04.1 LTS /bin/bash boot gate
│   ├── test_shim_mini.sh           # Live freestanding arm64 ELF64 + OverlayFS + SysV test
│   ├── test_phase2.sh              # Live dbus-daemon + gdbus org.freedesktop.login1 test
│   ├── test_wayland_bridge.py      # Live Wayland, SCM_RIGHTS, AAudio, and VA-API test
│   └── stage_jni_libs.sh           # Build workspace & stage jniLibs/arm64-v8a/lib*.so
├── docs/
│   └── phase0-probe-results.md     # Recorded Android 15 kernel 6.6 baseline
└── android/                        # Kotlin Android shell (DesktopActivity, DesktopService, Presentation, Input)
```

## Build & Verify

```bash
# Build all 9 Rust crates and stage jniLibs/arm64-v8a/lib*.so
./tests/stage_jni_libs.sh aarch64-linux-android

# Run live verification checks on an arm64 Android device
./target/aarch64-linux-android/release/host-probe
./tests/test_shim_mini.sh
./tests/test_phase2.sh
python3 tests/test_wayland_bridge.py
./target/aarch64-linux-android/release/gpu-host --probe

# Prepare and test an extracted Ubuntu 26.04.1 LTS arm64 rootfs tarball
./rootfs-scripts/prep-26.04.sh /path/to/ubuntu-26.04.1-rootfs
./tests/test_bash.sh /path/to/ubuntu-26.04.1-rootfs
```

## Git Convention

Every individual feature and bug fix is committed separately (never squashing an entire phase into one commit) for clean debugging, `git bisect`, and cherry-picking.
