# DroidLinux Architecture Blueprint & Master Plan

DroidLinux is an unrooted, native `arm64` **multi-OS Linux runtime** on Android built in **Rust** with a thin Kotlin Android host shell. It uses a strict three-layer split: the Android app provides only a minimal hardware and boot host, the native shim layer provides the kernel-compatibility ABI (`linuxshim` + host bridges), and each guest OS rootfs image owns its own packages, login screen, session, audio stack, themes, icons, and apps.

---

## 1. Non-Negotiable Principles & Constraints

- **No root, no VM, no emulation**: zero `su`, `chroot()`, `mount()`, `CLONE_NEWUSER`, `binfmt_misc`, `ptrace`/`proot`, or QEMU.
- **Native `arm64` execution**: `seccomp-BPF` + `SIGSYS` (`linuxshim`) intercepts only paths/credentials/IPC/exec/virtualization that the Android host kernel cannot serve directly.
- **OS-agnostic host**: no distro-specific package managers, usernames, session scripts, or hardcoded resolutions inside the Android app.
- **`#![no_std]` runtime safety**: `crates/shim-core` allocates zero heap memory and must never panic inside `SIGSYS` on its `512 KiB` `sigaltstack`.
- **Android compatibility**: `compileSdk = 37`, `targetSdk = 37` (Android 17), `minSdk = 28`, Build-Tools `37.0.0`, all native `.so` `LOAD` segments `0x4000`-aligned.
- **Engineering discipline**:
  - One feature or fix per git commit (never squash entire phases).
  - No guessing: capture concrete logs/syscall traces before changing runtime behavior.
  - Keep Termux-verified facts distinct from on-device verified behavior.
  - Never overwrite/rename `applicationId` (`dev.ubuntu.desktop`) without an explicit data-migration plan.

---

## 2. Three-Layer System Architecture

```mermaid
flowchart TD
    subgraph L1["Layer 1: Android Thin Boot Host (Kotlin + libdesktop_host.so)"]
        UI["DesktopActivity / ExternalDisplayPresentation / InputHandler"]
        SVC["DesktopService (Foreground Service, Categorized Logging)"]
        RM["RootfsManager (OverlayFS Profiles, Tarball Extract, OsBootConfig)"]
        WL["wayland-bridge (wayland-0, ANativeWindow / AHB)"]
        GPU["gpu-host (gpu-host.sock, Turnip/Zink/Vulkan)"]
        AV["aaudio.sock & vaapi.sock"]
    end

    subgraph L2["Layer 2: Kernel Compatibility Layer (linuxshim + Host Shims)"]
        SHIM["linuxshim (seccomp-BPF, SIGSYS, VFS, OverlayFS, ELF64, FD_CLOEXEC)"]
        FR["fakeroot-shm (memfd metadata arena)"]
        LD["logind-shim (org.freedesktop.login1 on guest system D-Bus)"]
        PF["preload-fastpath (optional LD_PRELOAD accelerator)"]
    end

    subgraph L3["Layer 3: Guest OS Rootfs Image (any arm64 Linux distro)"]
        CONF["/etc/droidlinux/boot.conf"]
        OS["Init / Login Manager / Session / Audio / Icons / Apps"]
    end

    UI --> SVC
    SVC --> RM
    SVC --> WL
    SVC --> GPU
    SVC --> AV
    SVC --> SHIM
    SVC --> LD
    SHIM --> FR
    SHIM --> PF
    SHIM --> CONF
    SHIM --> OS
    OS --> WL
    OS --> GPU
    OS --> AV
    OS --> LD
```

### Layer Responsibilities

| Layer | Owns | Must NOT Own |
|---|---|---|
| **Android Host** (`android/`, `android-jni`, `wayland-bridge`, `gpu-host`) | Rootfs import/profiles/reset, SAF `~/Android`, dynamic resolution & refresh rate, display/input/clipboard/audio/video/GPU sockets, `OsBootConfig` reading, categorized `session.log` | `apt`/`dnf`/`pacman`/`apk`, hardcoded `ubuntu`/`1000`, generated GNOME scripts, hardcoded `1280x720`/`60Hz` |
| **Kernel Compat** (`shim-core`/`linuxshim`, `fakeroot-shm`, `logind-shim`, `preload-fastpath`) | Syscall trap, userland `execve` + `FD_CLOEXEC`, `vfork`/`posix_spawn` COW isolation, 2-layer OverlayFS (`upper/` + `lower/` + `.wh.*`), `/proc/*` virtualization, `SysV IPC` fallback, `SO_PEERCRED`, cross-distro `bwrap`/DRM/D-Bus compat | Distro-specific desktop launch logic or package lists |
| **OS Image** (`lower/` + `profiles/<name>/upper/`, built via `rootfs-scripts/`) | `/etc/droidlinux/boot.conf`, users/passwords, package manager, init/session/login manager (`GDM`/`SDDM`/`LightDM`/`greetd`), `PipeWire`/`PulseAudio`, themes/icons/wallpapers, apps | Android host UI or seccomp/JNI logic |

---

## 3. Repository & Crate Map

| Path | Role |
|---|---|
| `crates/host-probe` (`libhostprobe.so`) | Phase 0 kernel/SELinux/seccomp/GPU capability probe |
| `crates/shim-core` (`liblinuxshim.so`) | `#![no_std]` seccomp-BPF + `SIGSYS` runtime, VFS, OverlayFS, ELF64 loader, `SysV` fallback |
| `crates/fakeroot-shm` | `#![no_std]` `memfd` metadata arena + futex lock + `fakeroot.bin` persistence |
| `crates/logind-shim` (`liblogindshim.so`) | Standalone or guest-bus `org.freedesktop.login1` D-Bus v1 daemon (`--auth-uid`) |
| `crates/wayland-bridge` | Wayland compositor (`wayland-0`), `aaudio.sock`, `vaapi.sock` |
| `crates/android-jni` (`libdesktop_host.so`) | JNI bridge, `ANativeWindow`/`ASurfaceTransaction` presenter, pure-Rust `.tar`/`.gz`/`.xz` extractor |
| `crates/gpu-host` (`libgpuhost.so`) | Vulkan GPU capability proxy (`turnip-zink-kgsl` on Adreno 830) |
| `crates/preload-fastpath` (`libpreload_fastpath.so`) | Optional `LD_PRELOAD` userspace path/UID fast path |
| `android/` | Kotlin thin boot host (`DesktopActivity`, `DesktopService`, `RootfsManager`, `InputHandler`, `ExternalDisplayPresentation`, `HostProbeActivity`, `NativeBridge`) |
| `rootfs-scripts/` | Image-side preparation scripts (`prep-26.04.sh`, `check-packages.sh`) — reference OS recipe |
| `tests/` | `run_host_probe.sh`, `test_bash.sh`, `test_shim_mini.sh`, `test_phase2.sh`, `test_wayland_bridge.py`, `stage_jni_libs.sh` |

---

## 4. OS Boot Contract (`/etc/droidlinux/boot.conf`)

Any `arm64` Linux rootfs can provide `/etc/droidlinux/boot.conf` (OverlayFS `upper/` overrides `lower/`):

```ini
NAME=Ubuntu 26.04.1 LTS
INIT=/bin/bash /usr/local/bin/droidlinux-session
USER=ubuntu
UID=1000
GID=1000
HOME=/home/ubuntu
ROOT=0
```

When omitted, `RootfsManager.resolveBootConfig()` auto-detects:
1. `NAME` from `/etc/os-release` (`PRETTY_NAME`, then `NAME`, else `"Linux"`).
2. Default user from `/etc/passwd` (first account with `uid` in `1000..65533`, else `root:0:0:/root`).
3. `INIT` in order:
   1. `/usr/local/bin/droidlinux-session`
   2. `/usr/local/bin/droidlinux-gnome-session` (legacy Ubuntu 26.04.1 compatibility)
   3. `/sbin/init`
   4. `/bin/bash` or `/bin/sh`

`DesktopService` attaches `logind-shim` using the resolved `user`/`uid`/`gid` **only** if the guest brings up `files/run/system_bus_socket`.

---

## 5. Current Status Snapshot (2026-12-25)

### Verified live on-device (Android 17, Adreno 830, Ubuntu 26.04.1 / GNOME Shell 50.1)
- Host probe ready (`svc +4`, `anon/memfd RX`, `O_PATH`, `/dev/kgsl-3d0` RW, `SysV` fallback required).
- `gpu-host` initializes Turnip/Zink on Adreno 830 (Vulkan `1.3.284`).
- OverlayFS directory merging + canonical `/data/data` path resolution (`org.gnome.shell` schema, 91 XMLs).
- `FD_CLOEXEC` enforcement on userland `execve` (eliminates GLib `g_spawn` / `dbus` / `ibus` / `gst-plugin-scanner` pipe deadlocks).
- Guest system D-Bus + `logind-shim` (`--auth-uid 1000`) + `PipeWire` + `WirePlumber`.
- Primary `Meta-0` headless GNOME Shell 50.1 + `mutter-devkit` streaming live to Android `SurfaceView`.
- Dynamic active display resolution & refresh rate with hardware `SafeArea` (`displayCutout` + `RoundedCorner`, live `1080x2227 @ 60Hz`, borderless fullscreen, immersive system bars, bottom-end floating chip, live `wl_output`/`xdg_toplevel` reconfigure).
- Full-screen blinking cursor surface fixed (cursor `32x32` surface separated from toplevel desktop surface).
- Session persistence across minimize, resume, and Back (`last_frame` cached re-blit, `DesktopService.isRunning` UI restore, `OnBackInvokedDispatcher` `moveTaskToBack`, clean guest-exit handling, fresh-boot `XDG_RUNTIME_DIR` cleanup).
- `ubuntushim` → `linuxshim` (`liblinuxshim.so`) rename, OS-agnostic `OsBootConfig`, and thin `DesktopService` / `RootfsManager` / UI (**M1 passed**).
- `bwrap` + `glycin 2.1.5` SVG & icon rendering (**M2 passed**): ignoring finite `RLIMIT_AS`/`RLIMIT_DATA` caps (`prlimit64`/`setrlimit`) eliminated `-ENOMEM` on `execve("/usr/bin/bwrap")`, virtualizing `/proc/sys/kernel/overflow{uid,gid}` as `65534` eliminated `-EACCES`, and Android's `-EINVAL` on `clone(CLONE_NEW*)` triggers `glycin`'s unsandboxed fallback cleanly — zero `St-WARNING` errors, crisp top-bar and dock SVG icons.
- Categorized, de-noised `session.log` + filter chips + raw `session-raw.log` fallback + `sandbox.log` syscall tracer.
- Interactive desktop verified via direct touch: top-bar clock/calendar, Activities toggle, Power/Quick Settings dropdown, GNOME Settings, and wallpaper setting.

### Termux-verified, pending on-device check
- Clean service stop & return to launcher when the guest exits (`DesktopService.onStateChanged`), plus flushing `wayland.log`/`sandbox.log` before stopping (`e6b85cf`).
- OS-managed `ROOT=1` boot (`DesktopService.kt` omits user identity flags and attaches `logind-shim --auth-uid 0`; clears all `user-*` runtime dirs on fresh boot).
- `shim-core` `mlock*` no-op and BPF `NETLINK_AUDIT -> EPROTONOSUPPORT` (`f102bbb`), plus resetting caught signal handlers to `SIG_DFL` on userland `execve` (`ef2f3b3`, fixing `gtkgreet`/`python3` `SIGCHLD` `SIGSEGV`).
- Dynamic multi-user `logind-shim` (`CreateSession` + `SCM_RIGHTS` FIFO fd, `ReleaseSession`, `GetUser`, `ListUsers`, signals, dynamic `user-<uid>` creation; `3f24514`).
- Full US QWERTY XKB keymap, `wl_keyboard.modifiers`, and `InputEvent::TextCommit` in `wayland-bridge` (`e957afd`), plus Android `GuestImeView` + `Keys` chip button and expanded `androidKeyToEvdev` (`a2b4298`).
- Guest Ubuntu 26.04.1 GDM-mode login + built-in OSK (guest-side only, zero Ubuntu logic in Android host): real `/usr/libexec/accounts-daemon` (`/org/freedesktop/Accounts/User1000`), `droidlinux-gdm-bridge` (`org.gnome.DisplayManager` → real `greetd` + PAM), `gnome-shell --headless --mode=gdm` + `mutter-devkit` (`RegisterSession`/`RegisterDisplay` clean, `1080x2227` shm frames), wrong-password rejection + valid-password auth + `c1 (_greetd) -> c2 (ubuntu)` session handoff, Ubuntu orange `gtkgreet` fallback, and `99_droidlinux-osk.gschema.override` (`screen-keyboard-enabled=true`).

### Known open items
- Tapping the top-bar orange screencast indicator (from `mutter-devkit`'s `RecordVirtual` stream) stops `Meta-0` and shuts down the session; will vanish once moving off `mutter-devkit` (**M5**).
- Confirm whether `Show Applications` (9 dots) opens App Grid vs hides Overview (and check `ls /usr/share/applications` + minimal rootfs `ubuntu-wallpapers`).
- Desktop currently uses software rendering (`LIBGL_ALWAYS_SOFTWARE=1` / `llvmpipe`), not `gpu-host` yet.
- `25s` D-Bus activation timeout logged for `org.gnome.Shell.CalendarServer` and screencast service.
- `apt` postinst previously logged `SIGSEGV`/`SIGILL` on `python3-ibus-1.0`/`ibus`/`gnome-keyring`/`gcr4` (deferred diagnostic).
- `applicationId` is still `dev.ubuntu.desktop` (renaming wipes app data unless migrated carefully).

---

## 6. Ordered Roadmap (Single Direction)

Every milestone has one clear verification gate before moving to the next:

### M1 — Confirm Thin Host & `linuxshim` Baseline *(PASSED 2026-12-25)*
- **Action**: Boot the already-installed Ubuntu 26.04.1 rootfs on `c6f40bf`+ APK.
- **Gate**: Categorized `Session Log` shows `[SERVICE] Booting Ubuntu 26.04.1 LTS ... user=ubuntu:1000`, `liblinuxshim.so` launches cleanly, GNOME Shell 50.1 renders fullscreen with no blinking cursor and persists across minimize/resume.

### M2 — Cross-Distro Sandbox / SVG / Icon Loading (`bwrap` & `glycin`) *(PASSED 2026-12-25)*
- **Action**: Diagnosed `bwrap` via `sandbox.log` (`execve` `-ENOMEM` from `RLIMIT_AS`, then `/proc/sys/kernel/overflowuid` `-EACCES`, then `clone(CLONE_NEW*)` `-EINVAL`). Fixed `RLIMIT_AS`/`RLIMIT_DATA` caps (`6464266`) and virtualized `/proc/sys/kernel/overflow{uid,gid}` (`2c8f354`); `glycin 2.1.5` falls back cleanly when `clone(CLONE_NEW*)` returns `-EINVAL`.
- **Gate**: Zero `Could not load a pixbuf from icon theme` warnings; GNOME top bar, orange Quick Settings pill, power icon, and dock icons (`Files`, `Help`, `Show Applications`) render sharply.

### M3 — End-to-End Input, Clipboard & Multi-Display Polish *(current gate)*
- **Action**: Verify tap, drag, scroll, long-press/right-click, hardware keyboard, IME text commit (`zwp_text_input_manager_v3`), bidirectional clipboard sync, and USB-C/HDMI `ExternalDisplayPresentation` + phone trackpad mode against real icons and open apps (Files, Settings, Terminal).
- **Gate**: Full interactive desktop usage without needing a physical mouse.

### M4 — Hardware GPU Acceleration (`gpu-host` + Zero-Copy Frames)
- **Action**: Wire guest Mesa/Vulkan/EGL to `gpu-host.sock` (Adreno 830 Turnip/Zink first, PanVK/Venus fallback path), remove hardcoded `LIBGL_ALWAYS_SOFTWARE=1` when GPU path is healthy, enable `dmabuf` / `AHardwareBuffer` (`ASurfaceTransaction_setBuffer`) presentation in `wayland-bridge` + `android-jni`, and replace per-frame `Vec` allocation in `read_shm_buffer` with reusable buffers for `wl_shm` fallback.
- **Gate**: `glxinfo`/`vulkaninfo` reports Adreno 830 hardware acceleration, smooth 60/120Hz desktop rendering without `llvmpipe`.

### M5 — Direct Wayland Session & Runtime Performance
- **Action**: Re-test direct `gnome-shell --devkit` (now that `FD_CLOEXEC` is fixed) vs headless + `mutter-devkit`; evaluate `preload-fastpath` (`LD_PRELOAD`); diagnose earlier `apt` postinst `SIGSEGV`/`SIGILL` (`py3compile` / `systemctl`) if still reproducible.
- **Gate**: Faster cold boot, stable `apt`/`dnf`/`pacman` installs inside guest, clean exit/restart cycles.

### M6 — Full OS Autonomy: Init, Login Screen & Second Distro
- **Action**:
  - Define generic session/login compatibility shims (`org.freedesktop.login1` extensions, optional `org.gnome.DisplayManager` / `accountsservice` / `polkit` D-Bus services) and non-root init support so OS images can run their own login screen (`GDM`/`SDDM`/`LightDM`/`greetd`) and user services.
  - Validate multi-OS booting with a second distro image (e.g., Debian 13, Arch Linux ARM, or Alpine) using only `/etc/droidlinux/boot.conf` and zero Android app changes.
  - Add profile switcher UI (multiple OS images / OverlayFS profiles side-by-side) and decide on `dev.ubuntu.desktop` → `dev.droidlinux.app` package rename with backup/migration docs.
- **Gate**: Two distinct `arm64` Linux distributions boot cleanly from the exact same unmodified DroidLinux APK.

---

## 7. Verification Checklist (Every Build)

1. Run targeted Rust/script tests (`tests/test_shim_mini.sh`, `tests/test_wayland_bridge.py`, `tests/test_phase2.sh`, `bash -n`).
2. Confirm `readelf -lW` `LOAD` segment alignment is `0x4000` (or `0x10000`) on every modified `.so`.
3. Confirm APK `lib/arm64-v8a/*.so` SHA-256 hashes match `target/aarch64-linux-android/release/`.
4. Verify APK V2 signature with `apksigner.jar`.
5. Keep git commits atomic (one feature/fix per commit) and never include `jniLibs/**/*.so` or build artifacts.
