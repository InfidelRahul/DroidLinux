# DroidLinux

Unrooted, native `arm64` **Ubuntu 26.04.1 LTS minimal desktop (GNOME)** runtime on Android, built primarily in **Rust** with a minimal Kotlin Android app shell.

## Architecture Overview

Android already runs a real `aarch64` Linux kernel. DroidLinux avoids CPU emulation (no QEMU) and avoids `ptrace` (no `proot`). Instead, ~95% of Linux syscalls run directly on the host kernel while an in-process Rust `seccomp` + `SIGSYS` runtime (plus an optional `LD_PRELOAD` fast-path) handles virtual rootfs translation, userland ELF64 execution, virtual credentials (`uid=1000` default for GNOME, `uid=0` for `sudo`/`apt`), and zero-copy Wayland/GPU/AAudio bridging.

## Hard Constraints

- **No Root / No Custom Kernel**: runs inside `untrusted_app` (no `chroot()`, `mount()`, `CLONE_NEWUSER`, `binfmt_misc`, or `ptrace()`).
- **Prebuilt Rootfs & Default DE**: user-supplied Ubuntu 26.04.1 LTS minimal desktop `arm64` tarball running GNOME (`gnome-shell --nested --wayland`); `snapd` stripped, `.deb` APT only.
- **No `systemd` as PID 1**: replaced by a lightweight session supervisor and `logind-shim` (`org.freedesktop.login1` over `zbus`).
- **Non-Root Desktop User**: virtual `uid=1000`/`gid=1000` (`ubuntu`), `XDG_RUNTIME_DIR=/run/user/1000` (`0700`); virtual `uid=0` only via `sudo` shim or `--root`.
- **Android Packaging**: native binaries packaged as `android/app/src/main/jniLibs/arm64-v8a/lib*.so` so SELinux permits execution from `nativeLibraryDir`.
- **Signal-Handler Safety**: `shim-core` is `#![no_std]` with zero heap allocation and zero panics inside `SIGSYS` on a 64 KiB `sigaltstack`.

## Repository Layout

```text
DroidLinux/
├── Cargo.toml                      # Workspace root
├── .cargo/config.toml              # Cross-compile linkers (musl static + Android NDK)
├── crates/
│   ├── host-probe/                 # Phase 0: arm64 kernel & SELinux capability probe
│   ├── shim-core/                  # Phase 1–2: #![no_std] seccomp BPF + SIGSYS + VFS + ELF64
│   ├── fakeroot-shm/               # Phase 2: #![no_std] memfd shared arena + SysV IPC
│   ├── logind-shim/                # Phase 2: zbus org.freedesktop.login1 D-Bus service
│   ├── preload-fastpath/           # Phase 4: LD_PRELOAD glibc path/UID accelerator
│   ├── wayland-bridge/             # Phase 3–4: Wayland compositor + AHardwareBuffer + AAudio
│   ├── gpu-host/                   # Phase 4: Mali/PowerVR Vulkan proxy
│   └── android-jni/                # Phase 3: cdylib (libdesktop_host.so) JNI bridge
├── rootfs-scripts/                 # Phase 1+: prep-26.04.sh
├── tests/                          # Automated host & guest verification scripts
└── android/                        # Minimal Kotlin Android shell + jniLibs/arm64-v8a
```

## Phase Status

- **Phase 0 (current)**: Workspace scaffold, `crates/host-probe`, minimal Android APK wrapper, and device probe runner.
- **Phase 1**: `shim-core` + `prep-26.04.sh` (`bash` boot gate).
- **Phase 2**: `fakeroot-shm` + `logind-shim` + `/dev/shm` + `/run/user/1000` + `/proc` + DNS sync.
- **Phase 3**: `DesktopService` + `DesktopActivity` + `android-jni` + `wayland-bridge` (`wl_shm` + `AAudio`).
- **Phase 4**: `AHardwareBuffer` + Turnip/Zink + `gpu-host` + `preload-fastpath` + OverlayFS + Box64.
- **Phase 5**: External `Presentation` Desktop Mode + Seamless single-app mode + `VA-API`/`AMediaCodec`.

## Building & Running Phase 0 (`host-probe`)

### Static musl build (Linux/macOS host with rustup + musl cross-linker)

```bash
rustup target add aarch64-unknown-linux-musl
cargo build --release --target aarch64-unknown-linux-musl -p host-probe
adb push target/aarch64-unknown-linux-musl/release/host-probe /data/local/tmp/host-probe
adb shell chmod 755 /data/local/tmp/host-probe
adb shell /data/local/tmp/host-probe
```

### Android Bionic build (Termux or host with Android NDK)

```bash
cargo build --release --target aarch64-linux-android -p host-probe
cp target/aarch64-linux-android/release/host-probe android/app/src/main/jniLibs/arm64-v8a/libhostprobe.so
./target/aarch64-linux-android/release/host-probe
```

Use `./tests/run_host_probe.sh` to build, stage `libhostprobe.so`, and run available captures automatically.

## Git Convention

Every individual feature is committed separately rather than squashing an entire phase into a single commit, keeping debugging, `git bisect`, and cherry-picking straightforward.
