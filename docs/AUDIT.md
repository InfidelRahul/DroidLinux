# DroidLinux Subsystem Audit

**Repository:** `InfidelRahul/DroidLinux` (`main`, fast-forwarded from `feat/droidlinux-de` at `925f7c4`)  
**Archived Baseline:** tag `archive/ubuntu-systemd-gdm3` (`6de7c3d`, local tag)  
**Ownership Boundary:** Owns ALL Android host code, JNI, `ANativeWindow`, `AHardwareBuffer`, EGLImage, native fences, input, audio, video, and rootless Linux runtime. Depends one-way on sibling `../dl-desktop` (`InfidelRahul/DLDesktop`, `main`).

## Branch History

| Area | `archive/ubuntu-systemd-gdm3` (`6de7c3d`) | `main` (Promoted from `feat/droidlinux-de`) |
|---|---|---|
| Desktop stack | Prototype Ubuntu/systemd/GNOME flow | Debian 13 (Trixie) + `DLDesktop` (`dl-compositor` + `dl-shell` + `dl-*` apps) |
| Authoritative compositor | `crates/wayland-bridge` | `DLDesktop` (`dl-compositor`) plugged with `dl-platform-android::AndroidEglPresenter` |
| Android GPU bridge | `gpu-host` probe + stub proxy | Live-verified `dl-platform-android` (`AHardwareBuffer` + `EGLImage` + native fences + `ahb-bridge.sock`) |
| Device E2E gate | Archived | Interactive on-device APK E2E verification remains pending |

## Subsystem Matrix

Status labels match `dl-desktop/docs/AUDIT.md`: `COMPLETE AND VERIFIED`, `IMPLEMENTED, VALIDATION PENDING`, `PARTIALLY IMPLEMENTED`, `DOCUMENTATION ONLY`, `MISSING`, `BROKEN`.

| Subsystem | Path | Status | Evidence | Remaining Work |
|---|---|---|---|---|
| Android `AHardwareBuffer` / `EGLImage` / native fence bridge (`ahb-bridge.sock`, `DLAH` v1, `SO_PEERCRED`) + unified `dl_shell::kit_view` chrome cutover + O(1) generation-based `kit_layer_textures` GL cache | `crates/dl-platform-android` | `IMPLEMENTED, VALIDATION PENDING` | `renderer_android.rs` cut over to `build_backdrop_and_windows_scene()` + `build_shell_kit_layers()` (`T5.4`) and switched from full-buffer FNV-1a hashing to O(1) `state.shell_chrome_generation()` texture caching (`[Option<(c_uint, Rect, u64)>; 3]`, zero-upload draw path at exact saved `Rect`s); NDK `29.0.14206865` (`aarch64-linux-android`) cross-check PASSED (1.34s) | Physical Adreno 830 runtime re-verification (`adb` unavailable in Termux) |
| JNI host binding (`libdesktop_host.so`) plugging `AndroidEglPresenter` into `DlCompositorServer` + hierarchical `ShellA11yNode` JNI bridge | `crates/android-jni` (`dl_host.rs`, `lib.rs`) | `IMPLEMENTED, VALIDATION PENDING` | Exposes `nativeGetA11yGeneration()`, hierarchical `nativeGetA11yNodes()`, & `nativePerformA11yAction(nodeId, action, text)` backed by `shared_a11y_gen` & `HostCommand::PerformShellA11yAction`; NDK `29.0.14206865` release `libdesktop_host.so` (`4.8M`) built & staged | Interactive APK rotation, HDMI, `3168×1440 ↔ 2376×1080` & TalkBack live verification |
| Android `libc` / seccomp syscall shim (`ReentrantSigsysLock` B1, `parse_u32` B5, `SYS_CLONE3` B6, full Linux `PATH_MAX_LEN=4096`) | `crates/shim-core` | `COMPLETE AND VERIFIED` | `PATH_MAX_LEN` audited (iterative `vfs::resolve`, `.bss` `ShimState`, `512 KiB` `sigaltstack`, ~100 KiB peak), bumped to `4096`, release built, and `test_shim_mini.sh` passed **5/5** (incl. `1664`-byte nested guest path) | Symlink-chain stress test in full Debian rootfs |
| `fakeroot-shm`, `preload-fastpath`, `host-probe` | `crates/{fakeroot-shm,preload-fastpath,host-probe}` | `COMPLETE AND VERIFIED` | `_reserved_pid1` layout preserved; `preload-fastpath` cross-built for `aarch64-unknown-linux-gnu` (deliberately not staged as Bionic `.so` in `DesktopService.kt`) | Stage guest-`glibc` `libpreload_fastpath.so` via `--preload` once benchmarked |
| Legacy `wayland-bridge` compositor | `crates/wayland-bridge` | `PARTIALLY IMPLEMENTED` | Retained strictly for shared `audio_bridge` / `vaapi_bridge` & temporary `--no-default-features` fallback | Retire compositor role once `dl-compositor` passes full device E2E |
| GPU host probe & Mali backend | `crates/gpu-host` | `PARTIALLY IMPLEMENTED` | Turnip/KGSL probed live on Adreno 830 (`Vulkan 1.3.284`) | Mali GPU path remains stub (`mali_rw=false` locally; Mali hardware unavailable) |
| Pure `glibc` guest apps using `AHardwareBuffer` directly | Guest `dl-*` binaries | `MISSING` | Guest `glibc` cannot directly `dlopen` Bionic `libandroid.so`; honestly classified as `CpuCopy` (`wl_shm`) | Build optional Bionic helper daemon if 2D guest apps need zero-copy GPU textures |
| Kotlin host lifecycle, Gradle `9.7.1` wrapper, config-preserving `.deb` installer (`dpkg --force-confdef --force-confold`), hierarchical `ShellA11yProvider` TalkBack bridge | `android/` | `IMPLEMENTED, VALIDATION PENDING` | Committed `gradlew`, `gradlew.bat`, `gradle/wrapper/*`; `DesktopActivity.kt` implements `ShellA11yProvider`; `DesktopService.kt` preserves user `/etc/` configs and only writes `/etc/dl/debs-stamp` on exit `0`; packed **10** CI-built ARM64 `glibc` guest `.deb`s (incl. `dl-edit_0.2.0_arm64.deb`, excl. `dl-compositor`) from `DLDesktop` `debian-arm64` run `52493647477` (`verify-deb-packages.sh` **10/10**); `gradlew assembleDebug` **PASSED in 14s** (`17M` `app-debug.apk`) | Install & E2E-test APK on a connected arm64 device (`android-tools` / `adb 37.0.1` installed locally; 0 devices attached) |
| Cross-repo CI tracking `DLDesktop` `main` | `.github/workflows/ci.yml` | `COMPLETE AND VERIFIED` | SHA-256-compatible `git clone`/`init` tracking `InfidelRahul/DLDesktop` `ref: main` (zero immutable SHA pins); `DroidLinux` CI run **`52494958560`** **PASSED** (`host-checks` 38s on `ubuntu-24.04-arm` incl. `fakeroot-shm` & `wayland-bridge` + `android-ndk-check` incl. `meson>=1.4.0` `libxkbcommon.a`, release `libdesktop_host.so`, `shim-core`, & `gradlew assembleDebug`) | Optional `cargo fmt --check` once legacy formatting passes |
| Hardware-mode publishing (`display-modes.txt`, `display-mode.req`) | `android/` + `dl-settings` | `IMPLEMENTED, VALIDATION PENDING` | Compiled and wired via `$DL_DISPLAY_BRIDGE_DIR` | Test live `3168×1440 ↔ 2376×1080` mode switching on device |
