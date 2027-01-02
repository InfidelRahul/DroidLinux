# Repository Orientation and Known Map

This is an orientation aid, not a substitute for inspecting the current branch.

## Two-repository layout

Per `docs/ANDROID_INTEGRATION.md`, `Cargo.toml`, and `.github/workflows/ci.yml`, `DroidLinux` and sibling `DLDesktop` are checked out side-by-side:

```text
<workspace-parent>/
├── DL/          (DroidLinux, branch main)
└── dl-desktop/  (DLDesktop, branch main)
```

`crates/dl-platform-android/Cargo.toml` and `crates/android-jni/Cargo.toml` reference `../../../dl-desktop/crates/...`, matching CI's `DL/` + `dl-desktop/` sibling checkout layout.

`DLDesktop` (`../dl-desktop`) owns:
- Platform-independent desktop crates: `dl-core`, `dl-graphics`, `dl-design`, `dl-ipc`, `dl-ui`, `dl-kit`, `dl-shell`, `dl-compositor`, `dl-session`
- Conventional Linux host adapter: `dl-platform-linux`
- First-party apps (6): `dl-files`, `dl-terminal`, `dl-settings`, `dl-monitor`, `dl-about`, `dl-edit`

## Known `DroidLinux` Rust workspace snapshot

The workspace `Cargo.toml` declares nine crates:

| Crate | Observed responsibility |
|---|---|
| `host-probe` | Host/kernel/SELinux/runtime capability probing |
| `shim-core` | `#![no_std]` seccomp-BPF + `SIGSYS` syscall, VFS, process/credential and arm64 ELF64 loader runtime core; also builds the `linuxshim` binary (`src/main.rs`) |
| `fakeroot-shm` | `#![no_std]` shared-memory (`memfd_create`) fakeroot metadata arena |
| `logind-shim` | Guest logind compatibility |
| `wayland-bridge` | Legacy compositor retained for `audio_bridge`, `vaapi_bridge`, and `--no-default-features` fallback |
| `dl-platform-android` | Android `PresenterBackend` adapter (`AndroidEglPresenter`, `ahb-bridge.sock`, `EGLImage`, native fence sync) |
| `android-jni` | Android JNI/native host adapter (`libdesktop_host.so`, optional feature `dl-compositor`, `dl_host.rs`, `rootfs_extract.rs`) |
| `gpu-host` | GPU capability/proxy integration |
| `preload-fastpath` | Optional guest-glibc preload optimization path |

Note: `gdm-shim` was removed and replaced by `dl-platform-android` (historically referenced on `archive/ubuntu-systemd-gdm3`). Recount crates from `Cargo.toml`; README counts may be stale.

## Known Android source snapshot

Nine Kotlin files in `android/app/src/main/java/dev/ubuntu/desktop/`:
- `DesktopActivity.kt`
- `DesktopService.kt`
- `ExternalDisplayPresentation.kt`
- `GuestImeView.kt`
- `HostProbeActivity.kt`
- `InputHandler.kt`
- `KeyboardAccessoryBar.kt`
- `NativeBridge.kt`
- `RootfsManager.kt`

Android build configuration (`android/app/build.gradle.kts`):
- `namespace = "dev.ubuntu.desktop"` / `applicationId = "dev.ubuntu.desktop"`. Do not rename casually; package identity changes affect upgrades and user data.
- `minSdk = 28`, `compileSdk = 37`, `targetSdk = 37`, `abiFilters += "arm64-v8a"`.
- `.cargo/config.toml` sets `-C link-arg=-Wl,-z,max-page-size=16384` for `aarch64-linux-android`.

## Current desktop path snapshot

The desktop stack migrated from the prototype Ubuntu/systemd/GNOME/Mutter flow (archived at `archive/ubuntu-systemd-gdm3`) to:
- **Guest rootfs:** **Debian 13 (Trixie)** built via `packaging/rootfs/stages/01-base.sh`–`13-package.sh` (including `11-dldesktop.sh`).
- **Compositor and shell:** sibling **`DLDesktop`** (`dl-compositor` + `dl-shell` + `dl-*` apps), wired into `DroidLinux` via `dl-platform-android` (`AndroidEglPresenter`, `ahb-bridge.sock`) and `android-jni` (`libdesktop_host.so`, feature `dl-compositor`).
- **Validation caveat:** interactive on-device APK E2E validation remains pending (see `docs/AUDIT.md`).

## Key docs, scripts, tests, and CI

- Docs: `docs/{ANDROID_INTEGRATION,AUDIT,BLUEPRINT,GPU_ARCHITECTURE,HIDPI_ARCHITECTURE,ROOTFS_ARCHITECTURE,phase0-probe-results}.md`
- Scripts: `scripts/{build-libxkbcommon-android,pack-android-debs}.sh`
- Tests: `tests/` (`fetch_turnip_kgsl.sh`, `run_host_probe.sh`, `stage_jni_libs.sh`, `test_bash.sh`, `test_phase2.sh`, `test_shim_mini.sh`, `test_wayland_bridge.py`)
- CI: `.github/workflows/ci.yml` (`host-checks` and `android-ndk-check`)

## Audit habits

- Verify crate manifests and source entry points before modifying responsibilities.
- Check build scripts, NDK/SDK versions and CI before assuming build commands.
- Search for JNI declarations and Rust exports together.
- Trace Surface, FD and socket ownership.
- Check docs against source. Mark plans, implemented behavior and tested behavior separately.
- Keep this file updated when crate responsibilities or package identity change.
