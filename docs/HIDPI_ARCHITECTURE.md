# DroidLinux HiDPI, Compositor Ownership & Zero-Copy Graphics Architecture

## 1. Authoritative Compositor Ownership

- **DLDesktop (`../dl-desktop`)** is the single authoritative Wayland desktop compositor (`dl-compositor`), shell (`dl-shell`), window manager (`dl-core`), IPC (`dl-ipc` v4), and session daemon (`dl-session`).
- **DroidLinux (`DL`)** owns Android lifecycle (`DesktopActivity`, `DesktopService`), JNI (`libdesktop_host.so` via `crates/android-jni/src/dl_host.rs`), `ANativeWindow`, `AChoreographer` VSync, input forwarding, audio (`aaudio.sock`), video (`vaapi.sock`), and Linux runtime (`liblinuxshim.so`, `liblogindshim.so`, `libgpuhost.so`).
- `crates/wayland-bridge` is **no longer the active production desktop compositor** when built with `--features android-jni/dl-compositor` (enabled automatically by `tests/stage_jni_libs.sh`). It remains compiled only for its shared `audio_bridge` / `vaapi_bridge` modules and as a temporary `--no-default-features` fallback.

## 2. Coordinate Spaces (`physical_size`, `logical_size`, `scale_120`, `buffer_scale`)

| Term | Meaning | Owner / Protocol |
|---|---|---|
| `physical_size` | Native `ANativeWindow` / display pixels (e.g. `3168×1440` or `2376×1080`). | Smithay `Mode.size`, `glViewport` |
| `logical_size` | Desktop coordinate space (`physical_size / (scale_120 / 120.0)`). | `dl-core::OutputInfo`, `dl-shell`, input mapping |
| `scale_120` | Exact integer fractional scale in 1/120th units (`120=1.0×`, `180=1.5×`, `240=2.0×`). | `wp_fractional_scale_v1`, `dl-core::DisplayPreset` |
| `buffer_scale` | Integer backing scale for legacy clients (1–4×). | `wl_surface.set_buffer_scale`, `wl_output.scale` |

Required invariant with `DisplayPreset::Standard720` (`Auto` scale):

- `3168 × 1440` → `1584 × 720` logical at `scale_120 = 240` (`2.0×`).
- `2376 × 1080` → `1584 × 720` logical at `scale_120 = 180` (`1.5×`).
- The compositor **always renders at full native physical resolution** (`glViewport(0, 0, vw, vh)`), never upscaling a `1584×720` framebuffer.
- `OutputInfo::differs_from()` compares physical, logical, `scale_120`, refresh, rotation, and insets, so **same-aspect-ratio transitions** (`3168×1440 ↔ 2376×1080`) always update Smithay `Mode.size`, `wp_fractional_scale_v1`, and client configurations while preserving open windows, workspaces, and focus.

## 3. Runtime Display Settings Pipeline (`DLIP` v4)

`dl-settings` (`appearance.toml` v4: `resolution_preset`, `scale_override`) → `dl-session` → `dl-ipc` v4 → `dl-shell::SessionClient` → `dl_host::set_display_profile()` → `HostCommand::SetDisplayProfile` / `HostCommand::UpdateOutput` → `DlCompositorState::apply_output_reconfig()`.

- `DisplayPreset`: `Compact540`, `Standard720` (default), `Large900`, `Fhd1080`, `Res15K` (`1200p`), `Res2K` (`1440p`), `Res25K` (`1600p`), `Res3K` (`1800p`), `Res4K` (`2160p`), `Native` (`1:1`).
- `DisplayScaleOverride`: `Auto`, `1.0×`, `1.25×`, `1.5×`, `1.75×`, `2.0×`, `2.5×`, `3.0×` (`scale_120` = `120, 150, 180, 210, 240, 300, 360`).

## 4. Android Zero-Copy Buffer Sharing & Live Adreno 830 Probe

`crates/dl-compositor/src/dmabuf_android.rs` dynamically probes `libEGL.so`, `libGLESv2.so`, and `libandroid.so` on the active EGL context and reports real capabilities (`HostEvent::GpuCapsReported` → `wayland.log`):

- **Live probe on Termux Adreno 830:**
  - `ahb_interop = true` (`EGL_ANDROID_image_native_buffer`, `EGL_ANDROID_get_native_client_buffer`, `AHardwareBuffer_recvHandleFromUnixSocket`, `AHardwareBuffer_release`, `AHardwareBuffer_describe`, `glEGLImageTargetTexture2DOES`)
  - `explicit_sync = true` (`EGL_KHR_fence_sync`, `EGL_ANDROID_native_fence_sync`, `eglCreateSyncKHR`, `eglWaitSyncKHR`, `eglDupNativeFenceFDANDROID`)
  - `dmabuf_import = false`, `modifiers = false`, `formats = 0` (Android vendor `libEGL.so` does not expose `EGL_EXT_image_dma_buf_import` directly; Android zero-copy uses `AHardwareBuffer` instead).
- **Implemented:**
  - Smithay `DmabufState` / `DmabufHandler` (v4 feedback) advertised automatically on Linux/Android hosts that expose `EGL_EXT_image_dma_buf_import`.
  - Zero-copy `EGLImageKHR` texture binding (`import_dmabuf_into_texture` + `import_ahb_from_socket`), GPU-side `eglWaitSyncKHR` acquire fence waits, `eglDupNativeFenceFDANDROID` release fence export, and `buffer_destroyed` GPU image/texture reclamation.
  - Automatic graceful fallback to `wl_shm` when a device or client does not submit DMA-BUF / `AHardwareBuffer` handles.
- **Remaining work for full guest-to-host zero-copy on Adreno 830:**
  - Guest `dl-*` apps currently render via `wl_shm` (CPU raster → GPU texture composite).
  - Linux Turnip/Zink Vulkan apps inside `liblinuxshim.so` still need a guest-to-host `AHardwareBuffer` handle transport (`AHardwareBuffer_sendHandleToUnixSocket` / `dma-heap` bridge) wired into `dl-compositor` before third-party 3D apps bypass `wl_shm`.
  - Conventional Linux `wp_linux_drm_syncobj_manager_v1` requires a DRM render node (`DrmDeviceFd`), so it is unavailable inside an unprivileged Android app sandbox.
  - Live on-device verification of APK install, `3168×1440 ↔ 2376×1080` switching, `AHardwareBuffer` transport under load, and external HDMI display transitions remains to be tested on hardware.
