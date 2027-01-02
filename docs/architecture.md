# DroidLinux Unified Architecture

> **Status:** Living architectural specification grounded in `DroidLinux` (`main` @ `d6049a5`) and sibling `DLDesktop` (`main` @ `70ebab4`).  
> **Companion Documents:** [`platform-adapters.md`](./platform-adapters.md) · [`architecture-elevation-audit.md`](./architecture-elevation-audit.md) · [`migration-status.md`](./migration-status.md)  
> **Evidence Policy:** Static source inspection only in the current buildless audit container (`rustc`, `cargo`, `meson`, `ninja`, Android NDK, and `adb` are absent). Zero runtime, hardware-acceleration, or zero-copy performance claims are asserted as verified until tested on target hardware.

---

## 1. Purpose & Core Reality

DroidLinux executes native ARM64 **Linux ELF** binaries directly on the Android **Linux kernel** without QEMU, runtime PRoot, or `ptrace`. Because host and guest share the Linux kernel ABI:

- The runtime does **not** implement a foreign OS kernel personality (unlike Windows PE or Darwin Mach-O translation layers).
- Only Android-restricted syscalls, virtualized filesystem/credential semantics, and Bionic-isolated host boundaries (display, GPU, audio, media, lifecycle, permissions) require mediation.
- Desktop composition, window management, authentication, user accounts, lock screen, session lifecycle, power policy, and UI remain **Linux-owned** inside the sibling `DLDesktop` platform.

---

## 2. Four-Layer Architecture

```mermaid
flowchart TB
    subgraph L4["Layer D: Desktop Integration (DLDesktop)"]
        apps["6 First-Party Wayland Apps (dl-files, dl-terminal, dl-settings, dl-monitor, dl-about, dl-edit)"]
        shell["dl-shell + dl-kit + dl-design + dl-ui"]
        comp["dl-compositor (Smithay 0.7) + dl-session (DLIP v4)"]
        core["dl-core + dl-graphics + dl-ipc (Pure Rust, std)"]
        apps --> shell --> comp --> core
    end

    subgraph L3["Layer C: Linux Guest Environment (Distro-Independent)"]
        rootfs["Guest Rootfs (Debian 13 Trixie ARM64 first validation target)"]
        guest_daemons["Guest Services (PipeWire, D-Bus, XWayland, Mesa, user apps)"]
        rootfs --- guest_daemons
    end

    subgraph L2["Layer B: Host Abstraction Layer (Capability-Driven)"]
        traits["Existing Contracts: PresenterBackend, AuxLoopSetup, AuthBackend, AccountsBackend, AuthorizationBackend, SessionPowerBackend, DLKit Service Traits"]
        linux_ad["Conventional Linux Adapter (DLDesktop: dl-platform-linux + native_linux.rs + EglPresenter)"]
        android_ad["Android Adapter (DroidLinux: dl-platform-android + android-jni + android/ + wayland-bridge aux)"]
        traits --> linux_ad
        traits --> android_ad
    end

    subgraph L1["Layer A: Portable Runtime Core & Rootless Compatibility"]
        shim["shim-core (seccomp-BPF + SIGSYS + VFS + ELF64) + fakeroot-shm"]
        aux["logind-shim + host-probe + gpu-host (Bionic-isolated daemons)"]
        shim --- aux
    end

    L3 -->|"Wayland / DLIP v4 / Unix sockets"| L4
    L4 -->|"PresenterBackend + AuxLoopSetup + capability queries"| L2
    L2 -->|"One-way dep: DroidLinux -> DLDesktop"| L1
    L3 -.->|"Runs on host kernel under rootless mediation on Android"| L1
```

### Layer A — Portable Runtime Core (and Rootless Linux Mediation)

- **Scope:** Shared, pure-Rust desktop/runtime primitives (`dl-core`, `dl-graphics`, `dl-ipc` in `DLDesktop`) plus the rootless Linux-on-Android runtime crates in `DroidLinux` (`shim-core`, `fakeroot-shm`, `logind-shim`, `host-probe`, `gpu-host`).
- **Invariants:**
  - Direct Linux kernel execution for unrestricted syscalls; IP-whitelisted seccomp-BPF + `SIGSYS` traps only Android-restricted operations (`shim-core`).
  - No foreign OS ABI emulation and no fixed-VA global kernel heap.
  - Shared-memory metadata (`fakeroot-shm`, `#![no_std]`, `memfd` + `MAP_SHARED`) stays distinct from CPU `wl_shm` pools, GPU shared buffers (`AHardwareBuffer`/DMA-BUF), and display swapchains.
  - Standalone probes (`host-probe`, `gpu-host`) report observed capabilities from the running kernel/drivers instead of assuming GPU brand or Android version behavior.
- **Current vs. Target:**
  - *Exists today (static):* `shim-core` (8.3k LOC, Phase 0 traversal and missing-syscall traps applied at `f4eda66`), `fakeroot-shm` (570 LOC, `DLFR` v1 arena), `host-probe` (1.96k LOC), `logind-shim` (2.24k LOC, Phase 0 peer-auth/caps/FD negotiation applied at `42bf7c8`), `gpu-host` (1.24k LOC, `DLGP` capability probe daemon with `proxy_status="stub"`). `preload-fastpath` exists in the workspace but is **broken and unstaged**.
  - *Target (Phases G, C, D, E):* Multi-threaded `fork()` lock safety, `CLONE_THREAD` `sigaltstack`, checked user-pointer copies, `AT_SECURE`, OverlayFS `copy_up`/opaque dirs, `fakeroot-shm` v2 (sound interior mutability, crash-safe locking, atomic persistence, eviction/growth), cross-process 16 KiB-aligned SysV SHM, quarantined/removed `preload-fastpath`, and a real Bionic-isolated GPU command transport behind `gpu-host`.

### Layer B — Host Abstraction Layer

- **Scope:** Connects platform-independent desktop/runtime layers to host OS capabilities without embedding platform names in shared code.
- **Existing Contracts (Verified in Source):**
  - `DLDesktop/crates/dl-compositor/src/presenter.rs`: `PresenterBackend` trait, `PresenterFactory`, `AuxLoopSetup`.
  - `DLDesktop/crates/dl-core/src/capabilities.rs`: `PlatformCapabilities` (`GraphicsCapabilities`, `DisplayCapabilities`, `InputCapabilities`, `SystemCapabilities`, `IntegrationCapabilities`).
  - `DLDesktop/crates/dl-platform-linux/src/security.rs`: `AuthBackend`, `AccountsBackend`, `AuthorizationBackend`, `SecretBytes`, `BackendAvailability`.
  - `DLDesktop/crates/dl-platform-linux/src/session_lifecycle.rs`: `SessionPowerBackend`, `SessionLifecycleMachine` (9 states), `PowerCoordinator`.
  - `DLDesktop/crates/dl-kit/src/runtime/services.rs`: 17 service traits (`ClipboardService`, `FileDialogService`, `DragDropService`, `NotificationService`, `PrintService`, `UrlOpener`, `AppLauncher`, `SettingsService`, `SystemInfoService`, `A11yBridge`, `TextInputBridge`, `NetworkService`, `BluetoothService`, `PowerService`, `AudioService`, `AutostartService`, `RecentDocsService`).
  - `DLDesktop/crates/dl-design/src/contract.rs`: `ThemeDefinition`.
  - `DLDesktop/crates/dl-ui/{wayland_app,multi_window}.rs`: `WaylandApp`, `MultiWindowApp`.
- **Important Gap:** `DroidLinux` crates currently define **zero** `pub trait` declarations; Android mediation is implemented via concrete modules (`AndroidEglPresenter`, `ahb_bridge`, `dmabuf_android`, `dl_host`, `audio_bridge`, `vaapi_bridge`) and Kotlin framework classes. Phase B's trait boundary work only adds minimal traits where two real host adapters share behavior—avoiding speculative single-implementation wrappers.
- **Detailed Capability Matrix:** See [`platform-adapters.md`](./platform-adapters.md).

### Layer C — Linux Guest Environment (Distro-Independent)

- **Scope:** Userland rootfs, package manager, shell/CLI tools, PipeWire, D-Bus, Mesa, XWayland, fonts, browsers/editors, and installed `DLDesktop` binaries.
- **Distro-Independence Rule:** Shared runtime and desktop crates must not assume Debian/Ubuntu paths, package names, or user names (`admin`, `Asia/Kolkata`, `en_IN.UTF-8`). **Debian 13 (`trixie`) ARM64** is the *first validation target* built by `packaging/rootfs/` (stages `01-base`..`13-package`), not a hardcoded architectural dependency.
- **Current vs. Target:**
  - *Exists today:* Modular `proot`/`mmdebstrap` rootfs build pipeline for Debian 13 ARM64 plus APK-bundled `.deb` installation via `RootfsManager.kt`.
  - *Target (Phase J):* Root `chroot` bind-mount fixes in `packaging/rootfs/lib/common.sh`, HTTPS + SHA-256/GPG pinning for all fetched artifacts, parameterized user/locale/timezone, fail-closed `.deb` install (including `dl-edit`), atomic rootfs staging rename, and validation of a **second ARM64 Linux distro** (e.g., Arch Linux ARM or Fedora ARM64).

### Layer D — Desktop Integration (`DLDesktop`)

- **Scope:** Real multi-client Wayland desktop environment built on **Smithay `0.7`**, composed via **`PresenterBackend`** and **`AuxLoopSetup`**, and coordinated with `dl-session` over versioned **`DLIP v4`**.
- **Versioned `DLIP v4` (`DLDesktop/crates/dl-ipc/src/lib.rs`):**
  - 12-byte little-endian header: magic `b"DLIP"` (`[0..4]`), `PROTOCOL_VERSION = 4` (`[4..6]`), message kind `u16` (`[6..8]`), payload length `u32` (`[8..12]`, capped at `MAX_PAYLOAD_BYTES = 1 MiB`, `MAX_LIST_ITEMS = 4096`).
  - Separates ordinary launcher calls (`ListApps`, `LaunchApp`, `OpenPath`) from explicit command execution (`RunInTerminal`).
  - Includes power requests (`PowerAction::{PowerOff, Reboot, Logout, Suspend, Lock, SwitchUser}`), appearance state (`GetAppearance`/`AppearanceState`, `GetAppearanceExt`/`AppearanceExtState`), instance management, and lifecycle events (`EventInstanceStarted`, `EventInstanceExited`, `EventAppsChanged`).
  - *Known debt:* `dl-ipc/src/lib.rs:5` and `dl-session` doc comments still mention v1; capability negotiation, `Display`/`Error` impls, non-blocking client I/O inside `dl-compositor`, and `GetAppearanceExt` round-trip test coverage remain planned (Phase H).
- **Smithay `0.7` Composition & Host Extension Points:**
  - `dl-compositor` runs Smithay `0.7` on a single-threaded `calloop` event loop, exposing `PresenterBackend` (default feature `linux-egl` -> `EglPresenter`; optional `native-linux` -> DRM/KMS/GBM/libinput/XWayland in `native_linux.rs`; `default-features = false` for external hosts such as `AndroidEglPresenter`).
  - `AuxLoopSetup` lets external host adapters register private Unix-socket bridges (e.g., `ahb-bridge.sock` speaking `DLAH` v1) directly on the compositor loop with shutdown cleanup.
  - `HostCommand` / `HostEvent` (`dl-compositor/src/events.rs`) carry output geometry/safe-area updates, pointer/touch/keyboard/text events, window lifecycle notifications, clipboard updates, and GPU diagnostics snapshots across the host thread boundary.
- **Current vs. Target:**
  - *Exists today (static):* All 10 library crates and 6 apps exist with Phase 0 fixes applied (`31fa1b1`, `cdddc3a`, `8e6c324`, `70ebab4`): DRM `is_session_locked()` enforcement in `native_linux.rs`, `SystemMenu` session items and power confirmation in `dl-shell/src/kit_view.rs`, honest status reporting (stopped fabricating wifi/bt/battery/volume/`"Chromium 156"`), `dl-terminal -e`, `dl-settings` GPU JSON key alignment, `GreetdClient` secret zeroization, and Polkit `start-time`.
  - *Target (Phases F, H, I):* Wire `acknowledge_configure` in compositor commit handling, `wlr-layer-shell` rendering, clipboard/DnD handlers, `zwp_text_input_manager_v3` composing IME end-to-end, `HorizonBlurPipeline` in `EglPresenter`/`native_linux`, `X11Wm` + multi-monitor `Output` globals + VBlank pacing in `native_linux`, `dl-greeter` binary, Polkit privileged helper daemon, real `libpam.so.0` FFI, `logind_dbus` signal listeners, idle/DPMS/lock orchestrator, and `xdg-desktop-portal-dl`.

---

## 3. Repository Boundary & Exact Inventory

### 3.1 Strict One-Way Dependency Rule

```text
DroidLinux  ──(one-way Cargo path dep)──►  DLDesktop
```

- **`DroidLinux`** owns Android host integration, JNI, APK packaging, rootless Linux syscall/session compatibility, Bionic-isolated helper daemons, and rootfs build scripts.
- **`DLDesktop`** owns the entire portable desktop stack, Smithay compositor, session daemon, conventional Linux adapter, first-party apps, and Linux distro packaging. **Zero Android SDK, NDK, JNI, or runtime symbols are permitted in `DLDesktop`.**
- **Acyclic `DLDesktop` internal crate graph:**  
  `dl-core -> dl-graphics -> dl-design -> dl-kit -> dl-shell -> dl-compositor / apps/*`  
  (`dl-core` and `dl-graphics` stay independent of `dl-design`; `dl-core::tokens` compatibility re-exports remain only until `DroidLinux` migrates.)
- **Known checkout path mismatch:** `DroidLinux/crates/{dl-platform-android,android-jni}/Cargo.toml` reference `../../../dl-desktop/crates/...` (matching CI's `DL/` + `dl-desktop/` layout), whereas this local workspace names the sibling directory `DLDesktop/`. Build/docs tooling must reconcile this without breaking CI.

### 3.2 `DroidLinux` Inventory (9 Crates + 9 Kotlin Files + Rootfs Pipeline)

| Component | Path | Status (Static) | Responsibility |
|---|---|---|---|
| `host-probe` | `crates/host-probe/` | `IMPLEMENTED` / `UNVERIFIED` | Zero-dep `aarch64` raw-syscall probe (`libhostprobe.so`): SIGSYS offset, RW->RX/`memfd`/RWX, SysV IPC, GPU device nodes, `O_PATH`, SELinux, `auxv`. |
| `shim-core` | `crates/shim-core/` | `IMPLEMENTED` (hardening pending) | `#![no_std]` `aarch64` `liblinuxshim.so`: IP-whitelisted seccomp-BPF, `sigaltstack` SIGSYS handler, 2-layer OverlayFS VFS, ELF64 loader, virtual creds, synthetic `/proc/*`. Phase 0 path/syscall fixes landed. |
| `fakeroot-shm` | `crates/fakeroot-shm/` | `PARTIAL` | `#![no_std]` `memfd` `MAP_SHARED` 16 KiB-aligned arena (`DLFR` v1): 4,096 inode + 1,024 `pid_creds` slots, plain futex lock. `save_arena()` currently uncalled. |
| `logind-shim` | `crates/logind-shim/` | `PARTIAL` | Custom LE D-Bus v1 `org.freedesktop.login1` daemon (`liblogindshim.so`) + `systemd_scope` listener. Phase 0 added peer auth, frame caps, standalone `NEGOTIATE_UNIX_FD`. |
| `preload-fastpath` | `crates/preload-fastpath/` | `BROKEN` / `UNSTAGED` | Unstaged `LD_PRELOAD` `cdylib`; double-prefixes paths under `shim-core`. Candidate for quarantine/removal (Phase D). |
| `wayland-bridge` | `crates/wayland-bridge/` | `PARTIAL` (legacy) / `STUB` (`vaapi_bridge`) | Legacy `wayland-0` fallback (`--no-default-features`), `audio_bridge` (`DLAA` -> `libaaudio.so` with `OKAA`/`OKNS`), `vaapi_bridge` (`DLVA` -> honestly returns `ERRC`/`OKSW` until `AMediaCodec_configure` + output surface exist). Phase 0 FD/buffer bounds landed. |
| `gpu-host` | `crates/gpu-host/` | `PARTIAL` (`proxy_status="stub"`) | Zero-dep `DLGP` capability probe daemon (`libgpuhost.so`) + `gpu-probe.json`. No command transport yet; skipped as resident daemon by `DesktopService.kt:314`. |
| `dl-platform-android` | `crates/dl-platform-android/` | `IMPLEMENTED` / `UNVERIFIED` | Implements `dl_compositor::PresenterBackend` (`AndroidEglPresenter`), `ahb-bridge.sock` (`DLAH` v1 + `SCM_RIGHTS` + native fences), DMA-BUF/AHB loader. Phase 0 made bridge nonblocking and added `EGL_CONTEXT_LOST` rebuild. |
| `android-jni` | `crates/android-jni/` | `IMPLEMENTED` / `UNVERIFIED` | `libdesktop_host.so` (29 JNI fns under `dev.ubuntu.desktop.NativeBridge`), `dl_host.rs` (`--features dl-compositor`), pure-Rust `rootfs_extract.rs`. Phase 0 hardened extraction, MUTF-8, overlay reset, audio startup order, and `ANativeWindow` detach safety (`DL_LEAKED_WINDOWS`). |
| Android app | `android/` (9 `.kt` files) | `IMPLEMENTED` (thick Kotlin) | `DesktopActivity`, `DesktopService`, `RootfsManager`, `InputHandler`, `KeyboardAccessoryBar`, `HostProbeActivity`, `NativeBridge`, `GuestImeView`, `ExternalDisplayPresentation` (`dev.ubuntu.desktop`, `minSdk=28`, `compileSdk=targetSdk=37`, `arm64-v8a`). Target: slim to lifecycle/Surface/input/SAF/permissions/notifications. |
| Rootfs pipeline | `packaging/rootfs/` | `IMPLEMENTED` | 13-stage (`01-base`..`13-package`) Debian 13 (`trixie`) ARM64 rootfs builder. |

### 3.3 `DLDesktop` Inventory (10 Library Crates + 6 Apps)

| Component | Path | Status (Static) | Responsibility |
|---|---|---|---|
| `dl-core` | `crates/dl-core/` | `IMPLEMENTED` | Pure `std` geometry, `scale_120`, `DisplayTopology`, `WindowManager`, `LayoutEngine`, `GestureArbiter`, `PlatformCapabilities`, deprecated `tokens`. |
| `dl-graphics` | `crates/dl-graphics/` | `IMPLEMENTED` | Backend selection (`GpuBackendKind`), 12 `MaterialClass` presets, `FallbackMode`, `ZeroCopyPathClass`, `GpuDiagnosticsReport`, `FramePacer`, GLSL 1.00 shaders. `RenderGraph`/`DamageTracker` currently unused by `dl-compositor`. |
| `dl-design` | `crates/dl-design/` | `IMPLEMENTED` | DLDesign Colour System v1.0 (`DlPaletteV1`), WCAG 2.2 luminance, `SurfaceStack`, `FocusRingColours::V1`, `HlgTheme`, `ThemeRuntime`. |
| `dl-ipc` | `crates/dl-ipc/` | `IMPLEMENTED` | Pure `std` `DLIP v4` codec (`12 B` header, `1 MiB` max payload, `4096` max items). Blocking I/O; no capability negotiation yet. |
| `dl-ui` | `crates/dl-ui/` | `IMPLEMENTED` | `Canvas`, glyph/icon atlases, `rustybuzz`/`fontdue`/`unicode-bidi` shaping, `wayland_app.rs` & `multi_window.rs`. Lacks `xkbcommon` keymap and color emoji. |
| `dl-kit` | `crates/dl-kit/` | `IMPLEMENTED` | `dl_kit::sdk` facade, retained `ComponentTree`, `DLDeclarative`, `ServiceRegistry` (17 service traits, default `Unsupported`), `A11yTree`, `TestHarness`, 11 `sdk/examples/`. |
| `dl-shell` | `crates/dl-shell/` | `PARTIAL` | Shell library (`state.rs`, `scene.rs`, `kit_view.rs`, `ipc_client.rs`). Phase 0 restored `Lock`/`Switch User`/`Suspend`, power confirmation, and honest statuses. Hardware actions still await service wiring. |
| `dl-session` | `crates/dl-session/` | `IMPLEMENTED` | Safe `.desktop` scanner, `0600` `SO_PEERCRED` `DLIP v4` server, supervises `dbus-daemon`/`pipewire`/`wireplumber` (restart backoff pending), atomic `power_action`. |
| `dl-compositor` | `crates/dl-compositor/` | `PARTIAL` | Smithay `0.7` server (`PresenterBackend`, `AuxLoopSetup`), `EglPresenter` (`linux-egl`), `native_linux.rs` (`native-linux`). Phase 0 enforced `is_session_locked()`, input guards, honest zero-copy reporting. `ack_configure` commit wiring, `wlr-layer-shell` rendering, clipboard/DnD, `text-input-v3`, `X11Wm`, multi-output still pending. |
| `dl-platform-linux` | `crates/dl-platform-linux/` | `PARTIAL` | `LinuxHostProbe`, `LinuxDisplayService`, `GreetdClient` (Phase 0 zeroized), `LinuxAccountsBackend`, `SessionLifecycleMachine`, `PowerCoordinator`, `logind_dbus` (Phase 0 Polkit `start-time`), `a11y_dbus`, `dbus_services`, 14 CLI/sysfs/XDG service impls. No `libpam.so.0` FFI or native PipeWire binding yet. |
| 6 Apps | `apps/dl-{files,terminal,settings,monitor,about,edit}/` | `IMPLEMENTED` / `PARTIAL` | First-party Wayland apps on `dl_kit::sdk`. Phase 0 added `dl-terminal -e`, fixed `dl-settings` GPU JSON keys, and replaced `dl-about` hardcoded browser string. |
| Packaging | `packaging/{debian,linux,arch,fedora,opensuse,flatpak}/` | `PARTIAL` | References nonexistent `dl-greeter` and Polkit helper daemon; Arch/Fedora/openSUSE miss `dl-edit`/`dl-compositor`. |

### 3.4 Explicit Ownership Split (Android vs. Linux)

| Responsibility | Owner | Rationale |
|---|---|---|
| Activity/Service lifecycle, `Surface`/`ANativeWindow`, SAF, Android runtime permissions, TalkBack bridge, Android notifications, APK signing/packaging | **Android** (`DroidLinux/android/`, `android-jni`) | Android framework APIs are mandatory inside an app sandbox and cannot be moved into Linux guest userland. |
| Rootless syscall/VFS/ELF/credential mediation, `AHardwareBuffer`/EGL/fence bridge, `AAudio`/media bridges, GPU capability probing | **Android Host Runtime** (`DroidLinux/crates/*`) | Requires Bionic/NDK libraries and Android-kernel mediation outside glibc guest apps. |
| Authentication (`PAM`/`greetd`), user accounts (`/etc/passwd`/NSS), lock screen (`ext-session-lock-v1`), session lifecycle (9-state machine), power policy (`logind`/Polkit), Wayland compositor, window management, shell UI, first-party apps | **Linux** (`DLDesktop`) | Keeps a single desktop/security implementation shared identically between Android-hosted Linux and conventional Linux PCs. Android never duplicates login UI, lock screens, or shell menus in Kotlin. |

---

## 4. Design Decision Rationale

Research comparisons to `everettjf/PocketNT` and `tiann/iDroid` are **architectural references only** (zero code, branding, or design copying).

| Decision | Problem Solved | Owner | Interfaces Exposed | Alternatives Considered | How Tested |
|---|---|---|---|---|---|
| **Minimal IP-whitelisted seccomp-BPF + `SIGSYS` (`shim-core`)** | Android blocks privileged syscalls and isolates app storage without root. | `DroidLinux` (`shim-core`) | Direct `svc #0` trampoline; 2-layer OverlayFS VFS; `liblinuxshim.so` | Full syscall trapping (PocketNT `ntdll` / iDroid `ikernel`), QEMU, PRoot `ptrace`. Rejected: Linux-on-Linux shares the kernel ABI; full trapping or `ptrace` adds overhead and complexity without benefit. | Host VFS unit tests (needed) + ARM64 `test_shim_mini.sh` on 4 KiB and 16 KiB page Android devices. |
| **Native `fork()`/`execve()` (no speculative zygote)** | Launching Linux guest apps with low latency and low RAM overhead. | `shim-core`, `dl-session`, `DesktopService` | Standard POSIX `fork`/`execve`; `MAP_PRIVATE` ELF text sharing; `DLIP v4` `LaunchApp` | Pre-forked session zygote (PocketNT `spawn.hpp`). Deferred: Linux already shares clean ELF text pages natively; a zygote risks FD/thread/`SIGSYS_LOCK` hazards and is **rejected unless Phase C benchmarks prove clear latency win**. | Phase C/K process-launch microbenchmarks (before/after) + multi-thread `execve` stress tests. |
| **Distinct memory pools + `fakeroot-shm` arena** | Cross-process virtual UID/mode metadata without corrupting buffer pools. | `DroidLinux` (`fakeroot-shm`) + `dl-graphics` | `DLFR` v1 (`memfd` + `MAP_SHARED`); separate `wl_shm`, AHB/DMA-BUF, display swapchain classes | Giant fixed-VA global session heap (PocketNT `win32k/session.cpp`). Rejected: fragile under ASLR/Android sandboxing and mixes security/metadata domains with graphics buffers. | Concurrency stress, kill-9 lock recovery, CRC fuzzing, >4,096-inode `apt install` test (Phase D). |
| **Bionic-isolated GPU & media helper boundary** | Pure `glibc` Linux apps cannot `dlopen` Bionic `libvulkan.so`, `libEGL.so`, `libaaudio.so`, or `libmediandk.so`. | `DroidLinux` (`gpu-host`, `dl-platform-android`, `wayland-bridge/{audio,vaapi}_bridge`) | `DLGP`, `DLAH` v1 (`SCM_RIGHTS` + native fences), `DLAA`, `DLVA` Unix sockets with `SO_PEERCRED` | Linking Bionic drivers inside guest rootfs or letting `dl-compositor` block on IPC. Rejected: ABI clash and compositor frame stalls. Informed by PocketNT `pntgpu`/`pntsound` and iDroid `gpu-host`/`display_link`. | Capability probes across >=2 GPU vendors (not just Adreno), loopback PCM latency, honest `ERRC`/`OKSW` codec status, `ZeroCopyPathClass` verification. |
| **Smithay `0.7` behind `PresenterBackend` + `AuxLoopSetup`** | Real multi-client Wayland compositor reusable on Linux DRM and Android EGL without forking compositor logic. | `DLDesktop` (`dl-compositor`) | `PresenterBackend`, `PresenterFactory`, `AuxLoopSetup`, `HostCommand`/`HostEvent` | Custom Wayland compositor from scratch (legacy `wayland-bridge` path) or duplicating window management in Kotlin. Rejected: massive protocol/security burden; legacy `wayland-bridge` remains deprecated fallback only. | Protocol tests, lock-isolation tests, `EGL_CONTEXT_LOST` fault injection, frame-pacing traces, HDMI hotplug (Phase F). |
| **One-way repo split (`DroidLinux -> DLDesktop`)** | Prevent Android SDK/NDK leakage and desktop logic duplication across hosts. | Both repos | Cargo path deps, `dl-compositor` `default-features = false`, `PlatformCapabilities` | Monorepo or bidirectional deps. Rejected: violates ADR-0001 and blocks standalone Linux packaging of `DLDesktop`. | `DLDesktop` `./scripts/check-architecture-boundaries.sh` and `./scripts/compliance-check.sh` + clean Linux/Android builds. |
| **Explicit, observable fallbacks (never silent downgrades)** | Prevent misreporting CPU copies, null audio sinks, or stubbed codecs as accelerated hardware paths. | Both repos | `ZeroCopyPathClass`, `BackendAvailability`, `OKAA`/`OKNS`, `ERRC`/`OKSW`, `proxy_status="stub"`, `GpuDiagnosticsReport` | Silent transparent fallback masking failures (e.g., old `vaapi_bridge` `OKMC`). Rejected: hides bugs, misleads Settings UI, and invalidates benchmarks. | Unit tests checking honest default `false` flags + live device diagnostics verification. |
| **Versioned `DLIP v4` launcher/session RPC** | Keep compositor/shell UI isolated from direct shell execution and bound untrusted frames. | `DLDesktop` (`dl-ipc`, `dl-session`) | `b"DLIP"` v4, `0600` Unix socket + `SO_PEERCRED`, explicit `RunInTerminal` | Arbitrary `sh -c` from shell or unframed JSON. Rejected: injection risk and unbounded allocations. | Codec round-trip/rejection tests (add `GetAppearanceExt` test) + peer-UID rejection tests. |

---

## 5. Honest Status Summary: Exists Today vs. Target

> **Container Caveat:** No `rustc`, `cargo`, NDK, or Android device exists in the current environment; **Phase 0 fixes are `IMPLEMENTED (STATIC ONLY)`**.

| Area | Exists Today (`DroidLinux@d6049a5`, `DLDesktop@70ebab4`) | Target / Planned (Not Yet Built or Verified) |
|---|---|---|
| **Syscall & VFS runtime** | `shim-core` BPF/SIGSYS/VFS/ELF64 with Phase 0 traversal and syscall-trap patches | Threaded `fork()` safety, `CLONE_THREAD` `sigaltstack`, checked user ptrs, `AT_SECURE`, `copy_up`/opaque dirs, unit tests (Phase G) |
| **Shared memory & creds** | `fakeroot-shm` v1 (`DLFR`), uncalled `save_arena()`, broken/unstaged `preload-fastpath` | `fakeroot-shm` v2 soundness/recovery/persistence, 16 KiB cross-process SysV SHM, quarantine `preload-fastpath` (Phase D) |
| **GPU & zero-copy** | `gpu-host` live probe (`proxy_status="stub"`), `AndroidEglPresenter` (`wl_shm` + AHB + DMA-BUF code paths; **unverified on device**), honest `CpuCopy` vs. `gpu-import-no-cpu-copy` reporting | Verified VK struct layout, `/dev/dri/renderD*` probe, GLES2 fallback, versioned SHM ring GPU transport, multi-vendor device verification, DMA-BUF acquire/release fences + `y_inverted` (Phases E, F) |
| **Display & composition** | Smithay `0.7` `dl-compositor`, `EglPresenter`, `native_linux.rs` (Phase 0 lock check), `ahb_bridge` nonblocking (Phase 0), `EGL_CONTEXT_LOST` rebuild (Phase 0) | `acknowledge_configure` commit wiring, `wlr-layer-shell` rendering, real damage rects/target vsync, `HorizonBlurPipeline` wiring, `X11Wm`, multi-monitor `Output`, HDMI VSync/restore (Phases F, H) |
| **Audio & video** | `audio_bridge` (`DLAA` -> `libaaudio.so` + explicit `OKNS`, Phase 0 bounds), `vaapi_bridge` (honestly rejects with `ERRC`/`OKSW`), Linux CLI `wpctl`/`pactl` | Bounded SHM audio ring + native PipeWire integration, real `AMediaCodec_configure` + output surface/AHB decode (Phase I) |
| **Auth, session & security** | `greetd` client (Phase 0 zeroized), `SessionLifecycleMachine`, `PowerCoordinator`, `logind_dbus` (Phase 0 Polkit `start-time`), `logind-shim` (Phase 0 peer auth), `SystemMenu` fixes | `libpam.so.0` FFI backend, `dl-greeter` binary, Polkit helper daemon, `logind` signal listener, idle/DPMS/lock orchestrator, `xdg-desktop-portal-dl` (Phase H) |
| **Input, IME & a11y** | Touch/pointer/key forwarding (`HostCommand`), `GestureArbiter`, `AT-SPI2` (`a11y_dbus`) | Uncaptured mouse drag/buttons, stylus (`TOOL_TYPE_STYLUS`), `zwp_text_input_manager_v3` + composing IME, `xkbcommon` keymap in `dl-ui`, `a11y_dbus` live updates, `POST_NOTIFICATIONS` (Phase I) |
| **Portability & CI** | Debian 13 ARM64 rootfs builder, partial Linux distro specs, `ci.yml` missing 4 `.so`s | Rootfs pinning/bind-mounts/parameterization, atomic staging, 2nd ARM64 distro, 12-metric benchmarks (Phases J, K), CI hardening (Final deferred phase) |
