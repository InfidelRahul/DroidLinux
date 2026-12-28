# DroidLinux Android Host Integration

Per `../dl-desktop/docs/ADR/0001-platform-ownership-separation.md`, **DroidLinux** owns every Android-specific component and consumes **DLDesktop** one-way via sibling Cargo path dependencies (`../dl-desktop`).

## Required Sibling Directory Layout

```text
<workspace-parent>/
├── DL/          (https://github.com/InfidelRahul/DroidLinux, branch feat/droidlinux-de)
└── dl-desktop/  (https://github.com/InfidelRahul/DLDesktop, branch main)
```

## Runtime Ownership

- `android/` (`DesktopActivity`, `DesktopService`, `RootfsManager`) manages Android lifecycle, `ANativeWindow`, `AChoreographer` VSync, touch/keyboard input, display modes (`display-modes.txt` / `display-mode.req`), `$DL_DISPLAY_BRIDGE_DIR`, explicit `/etc/sudoers.d/admin` setup, and first-start / APK-upgrade `dpkg -i` installation of bundled `.deb` packages from `assets/dl/debs/`.
- `crates/dl-platform-android/` implements `dl_compositor::PresenterBackend` (`AndroidEglPresenter`), `ahb-bridge.sock` (`DLAH` v1 + `SCM_RIGHTS` + native fence sync), and `RawAhbTex`.
- `crates/android-jni/src/dl_host.rs` builds `libdesktop_host.so` (`--features android-jni/dl-compositor`), attaching `android_presenter_factory()` and `make_ahb_aux_hook()` into `DlCompositorServer`.

## Honest Buffer Path Classification

Live Adreno 830 probe:
- `dmabuf_import = false`, `modifiers = false`, `formats = 0` (vendor Android `libEGL.so` does not expose `EGL_EXT_image_dma_buf_import`).
- `ahb_interop = true`, `explicit_sync = true` (`ahb-bridge.sock` verified zero-copy round-trip with native `sync_file` release fence).
- `dl.gpu` logs `path_class=gpu-import-available(wl_shm-for-glibc-2d)` because pure `glibc` guest binaries (`dl-files`, `dl-terminal`, `dl-settings`, `dl-monitor`, `dl-about`) cannot directly `dlopen` Bionic `libandroid.so` and therefore submit `wl_shm` (`CpuCopy`) pixels unless routed through a Bionic companion producer.

## Build & Stage Commands

```sh
# 1. Build libxkbcommon for Android NDK API 28 (when NDK is installed)
./scripts/build-libxkbcommon-android.sh

# 2. Pack verified Debian ARM64 glibc `.deb` packages into android/app/src/main/assets/dl/debs/
./scripts/pack-android-debs.sh

# 3. Stage libdesktop_host.so and JNI libs
./tests/stage_jni_libs.sh

# 4. Build debug APK
cd android && ./gradlew assembleDebug --offline
```
