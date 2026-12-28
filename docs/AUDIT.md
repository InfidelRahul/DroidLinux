# DroidLinux Subsystem Audit

**Repository:** `InfidelRahul/DroidLinux` (`feat/droidlinux-de`)  
**Archived Baseline:** `main` (`6de7c3d`, tagged `archive/ubuntu-systemd-gdm3`)  
**Ownership Boundary:** Owns ALL Android host code, JNI, `ANativeWindow`, `AHardwareBuffer`, EGLImage, native fences, input, audio, video, and rootless Linux runtime. Depends one-way on sibling `../dl-desktop` (`InfidelRahul/DLDesktop`, `main`).

## Branch Comparison (`feat/droidlinux-de` vs `main`)

| Area | `main` (`archive/ubuntu-systemd-gdm3`) | `feat/droidlinux-de` (Active Candidate) |
|---|---|---|
| Desktop stack | Prototype Ubuntu/systemd/GNOME flow | Debian 13 (Trixie) + `DLDesktop` (`dl-compositor` + `dl-shell` + `dl-*` apps) |
| Authoritative compositor | `crates/wayland-bridge` | `DLDesktop` (`dl-compositor`) plugged with `dl-platform-android::AndroidEglPresenter` |
| Android GPU bridge | `gpu-host` probe + stub proxy | Live-verified `dl-platform-android` (`AHardwareBuffer` + `EGLImage` + native fences + `ahb-bridge.sock`) |
| Promotion rule | **Do not merge blindly** | Promote to `main` only after interactive on-device APK E2E verification passes |

## Subsystem Matrix

Status labels match `dl-desktop/docs/AUDIT.md`: `COMPLETE AND VERIFIED`, `IMPLEMENTED, VALIDATION PENDING`, `PARTIALLY IMPLEMENTED`, `DOCUMENTATION ONLY`, `MISSING`, `BROKEN`.

| Subsystem | Path | Status | Evidence | Remaining Work |
|---|---|---|---|---|
| Android `AHardwareBuffer` / `EGLImage` / native fence bridge (`ahb-bridge.sock`, `DLAH` v1, `SO_PEERCRED`) | `crates/dl-platform-android` | `COMPLETE AND VERIFIED` | Live Adreno 830 tests **3/3** (`stride=128`, `rgba=(34,204,255,255)`, `release_fence=Some(true)`) | Sustained multi-producer load test & Mali device verification |
| JNI host binding (`libdesktop_host.so`) plugging `AndroidEglPresenter` into `DlCompositorServer` | `crates/android-jni` (`dl_host.rs`) | `COMPLETE AND VERIFIED` | **6/6** lib tests; `libdesktop_host.so` builds cleanly with `--features android-jni/dl-compositor`; logs honest `path_class=` | Interactive APK rotation, HDMI & `3168×1440 ↔ 2376×1080` live verification |
| Android `libc` / seccomp syscall shim (`ReentrantSigsysLock` B1 fixed, `parse_u32` B5 fixed, `SYS_CLONE3` B6 in `bpf.rs`) | `crates/shim-core` | `PARTIALLY IMPLEMENTED` | Existing concurrency/ABI fixes verified by source audit | `PATH_MAX_LEN` (`abi.rs:295`) remains `1024` vs Linux `4096` — do **not** bump blindly without auditing `#![no_std]` 64 KiB `sigaltstack` frame sizes across `vfs.rs` |
| `fakeroot-shm`, `preload-fastpath`, `host-probe` | `crates/{fakeroot-shm,preload-fastpath,host-probe}` | `COMPLETE AND VERIFIED` | `_reserved_pid1` layout preserved; `preload-fastpath` cross-built for `aarch64-unknown-linux-gnu` | Verify `--preload` injection flag at runtime in `DesktopService.kt` |
| Legacy `wayland-bridge` compositor | `crates/wayland-bridge` | `PARTIALLY IMPLEMENTED` | Retained strictly for shared `audio_bridge` / `vaapi_bridge` & temporary `--no-default-features` fallback | Retire compositor role once `dl-compositor` passes full device E2E |
| GPU host probe & Mali backend | `crates/gpu-host` | `PARTIALLY IMPLEMENTED` | Turnip/KGSL probed live on Adreno 830 (`Vulkan 1.3.284`) | Mali GPU path remains stub (`mali_rw=false` locally; Mali hardware unavailable) |
| Pure `glibc` guest apps using `AHardwareBuffer` directly | Guest `dl-*` binaries | `MISSING` | Guest `glibc` cannot directly `dlopen` Bionic `libandroid.so`; honestly classified as `CpuCopy` (`wl_shm`) | Build optional Bionic helper daemon if 2D guest apps need zero-copy GPU textures |
| Kotlin host lifecycle, hot-swap asset extractor (`assets/dl/bin/`), original wallpapers | `android/` | `IMPLEMENTED, VALIDATION PENDING` | `app-debug.apk` builds cleanly with 6 staged `glibc` binaries & 4 Horizon/Prism wallpapers | Manual on-device install & visual/touch E2E test |
| Cross-repo reproducible CI | `.github/workflows/ci.yml` | `IMPLEMENTED, VALIDATION PENDING` | Checks out sibling `DL` + `DLDesktop`, tests non-Android crates, cross-checks `preload-fastpath`, runs `compliance-check.sh --sbom`, checks NDK build when `ANDROID_NDK_HOME` is present | Observe green run on GitHub Actions runner |
| Hardware-mode publishing (`display-modes.txt`, `display-mode.req`) | `android/` + `dl-settings` | `IMPLEMENTED, VALIDATION PENDING` | Compiled and wired via `$DL_DISPLAY_BRIDGE_DIR` | Test live `3168×1440 ↔ 2376×1080` mode switching on device |
