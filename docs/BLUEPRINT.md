# DroidLinux (`DL/`) & `dl` Desktop — Architecture Blueprint & Completion Roadmap

DroidLinux is an unrooted, native `arm64` **Hybrid Linux runtime host** on Android, paired with a standalone, portable, cross-platform custom Linux desktop environment (**`dl`**).

- **`DL/`** *(this repo)*: thin Android host shell + `#![no_std]` kernel-compatibility runtime (`seccomp-BPF` + `SIGSYS` + `fakeroot-shm` + `logind-shim` + host AV/GPU bridges). **Distro-agnostic and DE-agnostic.**
- **`../dl-desktop/`** *(separate Cargo workspace repo)*: **`dl`** — a real, Wayland-native, portrait-first/touch-first, Golden Gate-inspired Linux desktop environment targeting both **compatible Android hosts** and **conventional Linux computers**.
- **First guest validation target:** clean, unmodified minimal **Debian `arm64`** rootfs (zero injected bridge files). A second non-Debian `arm64` distro is mandatory in Phase 6 to prove zero distro coupling.

> The archived Ubuntu + GNOME + `systemd` PID 1 + `gdm3` / `gdm-shim` prototype is preserved on git tag `archive/ubuntu-systemd-gdm3`. Generic kernel-compat fixes discovered during that work remain intact in `DL/`.

---

## 1. Non-Negotiable Principles & Security Invariants

| Principle | Requirement |
|---|---|
| **No root / VM / `ptrace` / emulation** | Zero `su`, `chroot()`, `mount()`, `CLONE_NEWUSER`, `binfmt_misc`, `ptrace`/`proot`, or QEMU. Normal syscalls execute directly on Android's Linux kernel via BPF `ALLOW`. |
| **Rust-first (~90%)** | Portable runtime, IPC, compositor, window manager, shell, session daemon, and core logic live in Rust. Kotlin stays a narrow Android lifecycle/`Surface`/input/IME/SAF/notification/permission adapter. |
| **Zero foreign kernel emulation** | Guest Linux binaries share Android's `aarch64` Linux kernel ABI directly; `shim-core` only intercepts paths, credentials, `execve`, SysV IPC fallback, and Android-blocked syscalls. |
| **Distro & device independence** | No Ubuntu/Debian-only paths, package names, `systemd` PID 1 assumptions, or single-device hardcoding in `DL/` or `dl-core`. |
| **Real desktop, real apps** | Genuine Wayland clients, real PTYs, real Linux files and permissions. Never simulate windows over a single screenshot or swap to a phone launcher skin. |
| **Portrait-first desktop identity** | On smartphones, portrait is the primary workspace layout; landscape expands the **exact same** workspace preserving windows, focus, workspaces, dock state, and selection. |
| **`#![no_std]` `SIGSYS` safety** | `crates/shim-core` performs zero heap allocations and must never panic inside `SIGSYS` on its `512 KiB` `sigaltstack`. |
| **Safe IPC & host boundaries** | All local sockets live in `0700` runtime dirs with `SO_PEERCRED` verification. `dl-launcher.sock` exposes typed RPC only — **never** arbitrary shell command execution. |
| **Android compatibility** | `compileSdk = 37`, `targetSdk = 37`, `minSdk = 28`, Build-Tools `37.0.0`, every native `.so` `LOAD` segment aligned to `0x4000` (`16 KiB`). |
| **Data & upgrade safety** | Preserve `applicationId` (`dev.ubuntu.desktop`), `files/lower/`, `files/run/`, `files/fakeroot.bin` arena header layout, and existing `lib*.so` names unless an explicit reversible migration exists. |
| **Evidence-driven engineering** | Distinguish static inspection, host unit tests, cross-compilation, emulator tests, and physical-device verification. Measure frame pacing, latency, CPU, and memory before claiming speedups. |
| **Atomic commits** | Every feature and fix gets its own atomic commit (rollbacks and cleanups exempted). |

---

## 2. Two-Repository Architecture

```text
../
├── DL/                              # Android Host & Hybrid Linux Runtime (8 crates)
│   ├── crates/
│   │   ├── host-probe/              # Kernel/SELinux/seccomp/GPU capability probe (libhostprobe.so)
│   │   ├── shim-core/               # #![no_std] seccomp-BPF + SIGSYS + VFS + ELF64 (liblinuxshim.so)
│   │   ├── fakeroot-shm/            # #![no_std] memfd arena + futex lock + pid_creds + fakeroot.bin
│   │   ├── logind-shim/             # Multi-user org.freedesktop.login1 + user-scope socket (liblogindshim.so)
│   │   ├── wayland-bridge/          # Legacy single-window bridge; keeps aaudio.sock & vaapi.sock AV bridges
│   │   ├── android-jni/             # cdylib (libdesktop_host.so): JNI, ANativeWindow/AHB, tar/gz/xz extractor
│   │   ├── gpu-host/                # GPU probe (Path A kgsl vs Path B stub) (libgpuhost.so)
│   │   └── preload-fastpath/        # Optional LD_PRELOAD fast path (to be built vs guest glibc in Phase 6)
│   ├── android/                     # Thin Kotlin host shell (pure Android framework APIs, zero AndroidX)
│   ├── tests/                       # run_host_probe.sh, test_shim_mini.sh, test_phase2.sh, test_wayland_bridge.py
│   └── docs/                        # BLUEPRINT.md, phase0-probe-results.md
│
└── dl-desktop/                      # Universal `dl` Desktop Environment (separate Cargo workspace)
    ├── crates/
    │   ├── dl-core/                 # Pure Rust: Platform traits, Capabilities, WM, LayoutEngine, DesignTokens
    │   ├── dl-ipc/                  # Versioned length-framed typed RPC for dl-launcher.sock
    │   ├── dl-compositor/           # Multi-client Wayland compositor + scene graph + Android/Linux backends
    │   ├── dl-shell/                # Top Bar, Dock, Workspace, Chrome, Overview, Launcher, Quick Settings
    │   └── dl-session/              # Guest daemon (dbus, pipewire, XDG discovery, app supervisor, dl-launcher.sock)
    └── apps/                        # Phase 5 real Linux Wayland clients (toolkit chosen via prototype)
        ├── dl-terminal/             # Real PTY, tabs, scrollback, touch/IME
        ├── dl-files/                # Real Linux FS & permissions, tabs, split view, MIME associations
        ├── dl-settings/             # Single ~/.config/dl/*.toml model, atomic writes, capability-gated
        └── dl-monitor/              # Real /proc CPU, memory, storage, GPU, process list
```

### Strict Dependency Direction

```text
apps/* ──────► dl-ipc / freedesktop D-Bus
dl-shell ────► dl-core ◄──── dl-compositor ◄──── host adapters (DL/android-jni | Linux DRM/KMS)
dl-session ──► dl-ipc
```

`dl-core` and `dl-ipc` never import Android SDK classes, `shim-core`, Smithay, or distro-specific libraries.

---

## 3. Runtime Topology (Android Hybrid vs. Conventional Linux)

### Android Host Topology (Zero `SIGSYS` on Graphics, Input, or VSync)

```text
┌─────────────────────────────────────────────────────────────────────────┐
│ Android App Process (outside linuxshim)                                 │
│  ├── Kotlin Host Shell (Activity/Service, Surface, SafeArea, IME,       │
│  │   Touch/Pointer/Keys, ExternalDisplayPresentation, SAF, Clipboard,   │
│  │   Battery/Network read-only capabilities, RootfsManager)             │
│  ├── libdesktop_host.so (android-jni)                                   │
│  │   ├── dl-compositor (embedded lib, single-threaded epoll/calloop)    │
│  │   │   ├── dl-shell (in-process first; splittable to layer-shell)     │
│  │   │   └── EGL/GLES on ANativeWindow + AChoreographer VSync           │
│  │   │       (+ wl_shm fallback; dmabuf/AHardwareBuffer in Phase 6)     │
│  │   ├── aaudio.sock  (NDK libaaudio.so low-latency PCM bridge)         │
│  │   └── vaapi.sock   (NDK AMediaCodec hardware decode bridge)          │
│  └── liblogindshim.so (attached once system_bus_socket appears)         │
└───────────────────┬───────────────────────────────┬─────────────────────┘
                    │ /run/android-bridge/wayland-0 │ dl-launcher.sock
                    ▼ (SO_PEERCRED, 0700)           ▼ (SO_PEERCRED, 0700)
┌─────────────────────────────────────────────────────────────────────────┐
│ Minimal Debian arm64 Rootfs (inside linuxshim, Direct Disk RW)          │
│  ├── dl-session (executed from /run/android-bridge/; ZERO rootfs edits) │
│  │   ├── system + session dbus-daemon                                   │
│  │   ├── pipewire + wireplumber (audio routing)                         │
│  │   ├── XDG .desktop / icon / MIME discovery + XDG autostart           │
│  │   └── app lifecycle supervisor (PID tracking, clean shutdown)        │
│  └── Real Linux Wayland Apps (dl-terminal, dl-files, browsers, etc.)    │
└─────────────────────────────────────────────────────────────────────────┘
```

### Conventional Linux Host Topology

The exact same `dl-compositor`, `dl-shell`, `dl-session`, and `apps/*` compile into native `x86_64`/`aarch64` Linux binaries using:
- **Display/input backend:** `DRM/KMS` + `GBM`/`EGL`/`GLES` + `libinput` + `udev` (with a nested window backend for fast development).
- **Session integration:** standard `logind` or `seatd`, `PipeWire`, `NetworkManager`, `BlueZ`, and `org.freedesktop.Notifications` (gracefully optional via `PlatformCapabilities`).
- **Legacy X11:** rootless `XWayland`.

---

## 4. Core Contracts & Design Decisions

### 4.1 `dl-core` Platform Abstraction & Capabilities

Host adapters expose **capabilities**, never platform identity:
- `graphics`: `hardware_acceleration`, `dmabuf_import`, `explicit_sync`, `blur_supported`
- `display`: `rotation`, `multiple_outputs`, `refresh_rate_control`, `safe_area_insets`
- `input`: `touch`, `pointer`, `keyboard`, `stylus`
- `system`: `audio`, `networking`, `battery`, `notifications`
- `integration`: `clipboard`, `ime`, `file_portal`

Shell features query capabilities at runtime and hide or explicitly mark unavailable controls — never fake host hardware control.

### 4.2 Window Management & Portrait-First Layout Engine (`dl-core`)

- **Window state machine:** `Created -> Mapped -> Focused | Unfocused | Minimized | Maximized | Fullscreen -> Closed` (explicit, event-driven, robust to client disconnect, honoring Wayland configure/ack).
- **Floating default:** genuine overlapping windows with move, resize, snapping, z-order, always-on-top, modal parent/child, grouping, workspaces, and focus history (`Alt+Tab`). Optional split/tiled mode later.
- **LayoutEngine inputs (never a portrait/landscape boolean):** logical width/height, scale/density, rotation, safe-area insets (cutouts/rounded corners), touch vs. pointer vs. keyboard availability, window count, min/max client sizes, and active workspace.
- **Portrait-first rules:** keep Top Bar, Dock, and desktop background recognizably desktop-like on phones; touch-sized chrome & resize handles; preserve full geometry/workspace state across rotation and surface recreation; never force every app full-screen.

### 4.3 `dl-ipc` Protocol (`dl-launcher.sock`)

- **Transport:** Unix-domain stream socket in `files/run/` (`0700`), `SO_PEERCRED`-verified on accept.
- **Framing:** fixed header (`magic = "DLIP"`, `version: u16`, `kind: u16`, `len: u32`) + bounded payload (no unbounded reads, strict max message size).
- **Typed messages (zero arbitrary shell execution):**
  - `Ping` / `Pong`
  - `ListApps` → `AppsList { apps: Vec<AppEntry> }` (scanned inside guest from XDG `.desktop` + icon paths)
  - `LaunchApp { desktop_id, args }` → `LaunchResult { instance_id, pid }`
  - `OpenPath { path }` → MIME-resolved launch inside guest
  - `RunInTerminal { command }` → explicit user-triggered terminal action (never triggered by search typing)
  - `TerminateInstance { instance_id }` / `ListInstances`
  - `RequestPower { action: PowerAction }` (`PowerOff`, `Reboot`, `Logout`)
  - Events: `InstanceStarted`, `InstanceExited { instance_id, exit_code }`, `AppsChanged`
- **No secrets or raw shell strings** on ordinary launcher RPCs.

### 4.4 Compositor Engine & Rendering Strategy

- **Engine selection gate (Phase 1):** run a time-boxed **Smithay** cross-compile spike on `aarch64-linux-android` checking dependency graph, C libs (`libxkbcommon`/EGL/GLES), Termux buildability, `.so` size, and `0x4000` `LOAD` alignment.
  - Pass → lock **Smithay** (best long-term `DRM/KMS`, `libinput`, `xdg_popup`, `layer-shell`, `XWayland` conformance).
  - Fail/hostile on Android → build a lean, single-threaded `epoll` compositor in `dl-compositor` reusing `dl-core` (which stays backend-agnostic).
- **Eliminate known `wayland-bridge` bottlenecks in `dl-compositor`:**
  1. Single-threaded `epoll`/`calloop` loop + `eventfd` input wakeup (eliminates per-client `16ms` idle polling wakeups).
  2. Persistent `wl_shm_pool` mappings + dirty-rect upload to reusable `EGL/GLES` texture with shader swizzle (eliminates per-frame `mmap` → `Vec<u8>` (~9 MB @ 1080×2227) → `munmap` → CPU pixel loop).
  3. `AChoreographer` VSync pacing for `wl_surface.frame` callbacks (supports LTPO 1–120+ Hz cleanly).
  4. Native `wl_touch` dispatch alongside `wl_pointer` (stop forcing touch → pointer except in trackpad/HDMI mode).
  5. Keep mutexes out of rendering/I/O critical paths so `surfaceDestroyed()` never stalls on a blit.
- **Guest GPU acceleration (Phase 6, measured):**
  - Path A (Adreno): `/dev/kgsl-3d0` + `/dev/dma_heap/system` + Turnip KGSL (`libvulkan_freedreno_kgsl.so`, re-verified against Debian `glibc` sonames) → `zwp_linux_dmabuf_v1` → `AHardwareBuffer` / `ASurfaceTransaction`.
  - Path B (Mali / non-Adreno): software `llvmpipe` fallback until a real Vulkan-to-Vulkan proxy is implemented in `gpu-host` (resident `gpu-host` daemon is **not** spawned until Path B proxy exists).

### 4.5 OS Boot Contract (`/etc/dl/boot.conf` or legacy `/etc/droidlinux/boot.conf`)

Optional INI keys: `NAME`, `INIT`, `USER`, `UID`, `GID`, `HOME`, `SHELL`, `ROOT`, `ENV`. When omitted, `RootfsManager.resolveBootConfig()` reads `/etc/os-release`, picks the first user with `uid` in `1000..65533` from `/etc/passwd` (else `root:0`), and prefers `/usr/local/bin/dl-session` → `/usr/local/bin/droidlinux-session` → `/sbin/init` → shell.

---

## 5. Design System (`dl-core::tokens` & `~/.config/dl/`)

- **Direction:** refined translucent floating surfaces, crisp typography, subtle shadows, adaptive light/dark appearance, smooth interruptible motion — original `dl` branding and assets only.
- **Restrained materials:** translucency/blur are capability-gated; always maintain text contrast, low overdraw, and graceful flat fallback under low-memory / thermal / software-renderer conditions.
- **Portable versioned config (`~/.config/dl/`, atomic writes with validation & default recovery):** `desktop.toml`, `appearance.toml`, `windows.toml`, `workspaces.toml`, `shortcuts.toml`, `input.toml`, `platform.toml`.

---

## 6. Completion Roadmap & Exit Gates

| Phase | Scope | Exit Gate |
|---|---|---|
| **0. Stabilize `DL/`** | Remove `gdm-shim`, `--pid1` (`pid_virt.rs`, `cgroup_vfs.rs`), `gdm3`, dead `greetd` helpers, duplicate Ubuntu scripts; fix `logind-shim` static `LockedHint`; set `test = false` on `linuxshim` bin; drop idle `gpu-host` spawn & Bionic `libpreload_fastpath.so` staging; generalize `test_bash.sh`; remove `/home/ubuntu/Android` fallback; preserve all generic kernel-compat fixes & `fakeroot.bin` ABI. | Release build (0 warnings), `0x4000` alignment check, `cargo test --workspace`, `test_shim_mini.sh`, `test_phase2.sh`, `test_wayland_bridge.py`, and `gpu-host --probe` all pass; clean commits on `feat/droidlinux-de`. |
| **1. `../dl-desktop` Core + Spike** | Create `../dl-desktop` repo & Cargo workspace: `dl-core` (capabilities, WM state machine, portrait-first floating `LayoutEngine`, `DesignTokens`, unit tests) + `dl-ipc` (typed framed RPC codec + tests) + time-boxed **Smithay `aarch64-linux-android` cross-compile spike**. | `dl-core` & `dl-ipc` unit tests pass on host; Smithay vs. custom `epoll` compositor decision locked with real build output. |
| **2. Vertical Slice: Multi-Client `dl-compositor`** | Implement `wl_compositor`, `wl_subcompositor`, `wl_shm`, `wl_seat` (real `wl_touch` + `wl_pointer` + keyboard/XKB), `wl_output`, `xdg_wm_base`/`xdg_surface`/`xdg_toplevel` (floating default)/`xdg_popup`, `wl_data_device`, `wlr-layer-shell`, `xdg-decoration`, `fractional-scale`, `viewporter`, `zwp_text_input_v3`. Wire Android backend (`EGL/GLES` on `ANativeWindow` + `AChoreographer` VSync, `wl_shm` fallback) + Linux nested dev window. | **Vertical slice gate:** 1–2 real Wayland clients float, overlap, focus, move/resize, receive touch + pointer + IME, close cleanly, and survive rotation, background/resume, and client crash on real hardware. |
| **3. `dl-session` + Minimal Debian `arm64`** | Replace `dl-session.sh` placeholder with Rust `dl-session` executed from `/run/android-bridge/` inside an unmodified minimal Debian `arm64` rootfs. Supervise `dbus-daemon`, `pipewire`/`wireplumber`, XDG `.desktop`/icon/MIME scan, autostart, app lifecycle, and `dl-launcher.sock`. | Host fetches real Debian apps/icons over `dl-launcher.sock`, launches and terminates them cleanly; zero files added to the Debian tarball. |
| **4. `dl-shell` (Portrait-First Desktop)** | Build behind compositor-independent interfaces (in-process first, splittable to `wlr-layer-shell` later): persistent Workspace, Top Bar, Dock, touch-friendly floating window chrome, Overview & Workspaces, Launcher & Universal Search (explicit terminal run action), Quick Settings (capability-gated), and `org.freedesktop.Notifications`. | Coherent portrait-first desktop expanding smoothly to landscape, tablet, and HDMI `ExternalDisplayPresentation` on device. |
| **5. Built-in Real Linux Apps** | Prototype **Slint vs. Iced vs. custom** on one tiny Wayland/touch/IME client before locking toolkit. Build `dl-terminal` (real PTY), `dl-files` (real FS/permissions/MIME), `dl-settings` (`~/.config/dl/*.toml`), and `dl-monitor` (real `/proc` telemetry). Later: editor, image viewer, archive manager, package-manager-adapter software center. | All 4 core apps run identically as real Wayland clients on Android (Debian) and conventional Linux. |
| **6. GPU Zero-Copy, AV Plugins, Fast Path & Portability** | Adreno Path A Turnip/Zink + `zwp_linux_dmabuf_v1` + `AHardwareBuffer`/`ASurfaceTransaction` (with measured FPS/latency/CPU/power); guest PipeWire/`AAudio` & `VA-API`/`AMediaCodec` plugins; Debian-`glibc` `preload-fastpath` (fixing path-boundary bug); Mali Path B Vulkan proxy; Linux `DRM/KMS` + `libinput` + rootless `XWayland` + `.desktop` session packaging; **2nd non-Debian `arm64` distro test**. | Measured benchmarks (no guessed percentages); unmodified APK boots 2+ Linux distros cleanly; Android and conventional Linux validated separately. |

---

## 7. Current Status & Open Items (Honest Baseline)

### Completed & Verified on `aarch64-linux-android` (Termux)
- **Phase 0 (`DL/`):** `gdm-shim`, `--pid1`, `gdm3`, dead `greetd` helpers, and Ubuntu scripts removed; `logind-shim` static `LockedHint` fixed; `preload-fastpath` rootfs component-boundary bug fixed with dynamic `DROIDLINUX_UID` + unit tests; `handler.rs` repeated `/proc/self/fd/` `readlinkat` consolidated into `fmt_proc_self_fd` / `readlink_proc_fd`.
- **Phase 1–2 (`dl-desktop/` + `DL/android-jni`):** Smithay `0.7.1` locked (links with static PIC `libxkbcommon.a`, `NEEDED` only `libdl.so`/`libc.so`, `0x4000` `LOAD` alignment); `dl-compositor` wired behind optional `android-jni/dl-compositor` feature with `Choreographer` VSync and native `wl_touch` routing; standalone non-feature `DL/` build remains green.
- **Phase 3 (`dl-session` + Debian Turnip KGSL):** pure-Rust `dl-session` daemon passes unit + live `0600` Unix-socket integration tests; `build-dl-session-linux.sh` targets full `glibc` (`aarch64-unknown-linux-gnu`); `DesktopService.kt` prefers `/run/android-bridge/dl/dl-session` with explicit Wayland/XDG/D-Bus env vars; Turnip KGSL switched to `debian_trixie_arm64` (verified SHA-256, `0x10000` `LOAD`, zero `libdisplay-info` dependency).
- **Phase 4–5 (`dl-ui`, `dl-shell`, 4 real Wayland apps):** `dl-shell` state machine, declarative `SceneBuilder`, `dl-ipc` `SessionClient`, `dl-ui` SDF rounded-rect/bitmap-font canvas + `MemoryRenderBuffer` compositor layers, and live `SessionClient` + UTC clock sync in `dl_host.rs` implemented and verified; `dl-files`, `dl-terminal` (live PTY test), `dl-settings` (atomic versioned config), and `dl-monitor` (`/proc` parser) built and tested with 0 clippy warnings, and verified end-to-end as separate OS processes against `DlCompositorServer` (`apps_e2e`).
- **Phase 6 prep (`dl-platform-linux`, packaging, CI, APK):** non-privileged Linux host probe/capability mapping, `packaging/linux/` `.desktop` manifests, GitHub Actions CI workflows for both repos, and full `8.7 MB` `app-debug.apk` built cleanly via cached Gradle 9.7.1 + AGP 9.5.3 + Android SDK 37 (`env -u LD_PRELOAD` for `aapt2`). Legacy `DL/.cargo/config.toml` and `tests/run_host_probe.sh` switched to full `aarch64-unknown-linux-gnu`.

### Pending CI / Physical-Device Validation (Not Yet Run Here)
- **Hard unrooted Android ceiling (unchanged):** no real kernel namespaces (Docker/Podman), `cgroup v2`, `udev`, kernel modules, real multi-user kernel isolation, or `/dev/dri/renderD128`.
- **On-device APK install & interactive run:** `app-debug.apk` builds and packages cleanly (`compileDebugKotlin` 0 errors, 1 pre-existing `SHOW_IMPLICIT` deprecation warning), but installing and testing live EGL rendering, VSync pacing, touch/rotation, and Debian Trixie Turnip/Zink loading requires running on the target Android UI.
- **Full `glibc` `dl-session`, built-in apps & `preload-fastpath` builds:** automated via `.github/workflows/ci.yml` on Linux/CI hosts with `aarch64-unknown-linux-gnu` `rust-std`.
- **Turnip/Zink runtime & zero-copy `dmabuf`:** `zwp_linux_dmabuf_v1` + `AHardwareBuffer` / `ASurfaceTransaction`, guest PipeWire/`AAudio` & `VA-API`/`AMediaCodec` plugins, Mali Path B Vulkan proxy, live Debian Trixie rootfs boot, Linux `DRM/KMS` + `libinput` + rootless `XWayland` runtime, and 2nd non-Debian `arm64` distro test remain to be executed on target hosts with measured benchmarks.
- **`nativeResetOverlay` naming:** still named for OverlayFS though used to wipe Direct RW `rootfsDir`; keep ABI name until a coordinated `NativeBridge` cleanup.
