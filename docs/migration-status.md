# DroidLinux Migration Status Tracker

> Tracks phase-by-phase progress for the architecture elevation documented in [`docs/architecture-elevation-audit.md`](./architecture-elevation-audit.md).  
> **Rule:** Never mark a subsystem complete from compilation or static inspection alone. Distinguish `STATIC`, `HOST TEST`, `CROSS-COMPILE`, `EMULATOR`, `DEVICE`, and `CONVENTIONAL LINUX` evidence.

| Phase | Scope | Status | Verification Evidence | Next Action / Gate |
|---|---|---|---|---|
| **A** | Complete source-code audit (`DroidLinux` + `DLDesktop`), PocketNT vs. iDroid comparison, inventory, missing register, dep graph, migration plan, risk register, verification matrix | `COMPLETE (STATIC)` | Read-only static audit of `DroidLinux@1a803b6` and `DLDesktop@7b65d23`; `cargo`/`rustc`/`adb` unavailable in audit container | Await user authorization to start Phase 0 / Phase B implementation |
| **0** | P0 safety, soundness, correctness & honesty fixes across `DroidLinux` (`vfs.rs`, `bpf.rs`, `rootfs_extract.rs`, `wayland-bridge`, `ahb_bridge`, `vaapi_bridge`, `audio_bridge`, `logind-shim`, `android-jni`) and `DLDesktop` (`native_linux` lock check, `kit_view`, `dl-terminal -e`, `dl-settings` GPU JSON, `dl-about`, `pending_configure_serials`, `GreetdClient` zeroize, Polkit `start-time` + `a{ss}` details) | `IMPLEMENTED (STATIC ONLY)` | Independent diff review + `DLDesktop` `compliance-check.sh` PASS + boundary rules 2–12 PASS + Python simulations; `cargo`/`rustc`/NDK unavailable — build & runtime tests pending | Build/test on Rust + NDK host; wire `acknowledge_configure` in `dl-compositor` commit handler; then proceed to Phase B / Phase G |
| **B** | Unified runtime architecture & host trait boundaries (`docs/architecture.md`, `docs/platform-adapters.md`, slim Kotlin helpers, stale branding cleanup) | `IMPLEMENTED (STATIC ONLY)` | `docs/architecture.md`, `docs/platform-adapters.md` grounded in source; Kotlin balance/XML checks PASS; `DLDesktop` `compliance-check.sh` PASS; Gradle/`cargo` unavailable | Build/test on Rust + Android SDK host; proceed to Phase G |
| **G** | Linux runtime hardening (`fork()` deadlock, `CLONE_THREAD` `sigaltstack`, checked user ptrs, `AT_SECURE`, `ET_EXEC` guard, OverlayFS `copy_up`/opaque dirs, `docs/security-model.md`) | `NOT STARTED` | — | Depends on Phase 0 |
| **C** | Process architecture & execution optimization (`execve` safety, `dl-session` backoff, `DesktopService` restart/reaper, zygote go/no-go benchmark) | `NOT STARTED` | — | Depends on Phase G |
| **D** | Memory architecture (`fakeroot-shm` v2 soundness/recovery/persistence, quarantine `preload-fastpath`, cross-process SysV SHM, `docs/memory-architecture.md`) | `NOT STARTED` | — | Depends on Phase G |
| **E** | GPU architecture modernization (`gpu-host` probes, verified VK layouts, versioned SHM ring transport, multi-vendor capability selection, `docs/gpu-architecture.md`) | `NOT STARTED` | — | Depends on Phase D |
| **F** | Display & frame pipeline (`EGL_CONTEXT_LOST`, detach UAF, DMA-BUF fences, real damage/vsync, `HorizonBlurPipeline`, `native_linux` `X11Wm`/multi-output, HDMI VSync/restore, `docs/display-pipeline.md`) | `NOT STARTED` | — | Depends on Phase E |
| **H** | Linux-owned session integration (`dl-greeter`, Polkit helper, `libpam.so.0` FFI, `logind` signals, `wlr-layer-shell`, clipboard/DnD, idle/lock, `dl-ipc` caps, portal baseline) | `NOT STARTED` | — | Depends on Phases 0, B |
| **I** | Touch, keyboard, IME & audio (uncaptured mouse, stylus, `text-input-v3` + composing IME, `dl-ui` `xkbcommon`, remaining gestures, bounded audio ring + native PipeWire, `a11y_dbus`, `POST_NOTIFICATIONS`) | `NOT STARTED` | — | Depends on Phase H |
| **J** | Portability, rootfs hardening & 2nd ARM64 distro (`common.sh` chroot bind mounts, SHA-256/HTTPS pinning, parameterized user/locale, atomic rootfs staging, release APK readiness, 2nd distro, `docs/distro-compatibility.md`) | `NOT STARTED` | — | Depends on Phases G, H |
| **K** | Reproducible benchmarking & validation (12-metric before/after harness, `docs/benchmarking.md`) | `NOT STARTED` | — | Depends on Phases B–J |
| **Final** | CI & release pipeline hardening (deferred per engineering rule #17: stage all 5 `.so`s + Turnip/debs, `fmt`, `clippy`, Android lint, Kotlin tests, `assembleRelease`) | `DEFERRED` | — | Runs only after migration stabilizes |

## Environment Blockers Noted During Phase A

- Audit container (`x86_64`, Linux `6.8.0-1073-azure`) lacks `rustc`, `cargo`, `meson`, `ninja`, Android NDK/SDK env vars, and `adb` / physical ARM64 Android hardware.
- Local sibling directory name is `DLDesktop`, whereas `DroidLinux/crates/{dl-platform-android,android-jni}/Cargo.toml` reference `../../../dl-desktop/crates/...` (matching CI's `DL/` + `dl-desktop/` checkout layout).
- `DLDesktop` `git push origin main` returned HTTP `403` in this container; push requires write-scoped credentials.
