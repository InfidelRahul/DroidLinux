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

`crates/dl-platform-android/src/dmabuf_android.rs` dynamically probes `libEGL.so`, `libGLESv2.so`, and `libandroid.so` on the active EGL context and reports real capabilities (`HostEvent::GpuCapsReported` → `wayland.log`):

- **Live probe on Termux Adreno 830:**
  - `ahb_interop = true` (`EGL_ANDROID_image_native_buffer`, `EGL_ANDROID_get_native_client_buffer`, `AHardwareBuffer_recvHandleFromUnixSocket`, `AHardwareBuffer_release`, `AHardwareBuffer_describe`, `glEGLImageTargetTexture2DOES`)
  - `explicit_sync = true` (`EGL_KHR_fence_sync`, `EGL_ANDROID_native_fence_sync`, `eglCreateSyncKHR`, `eglWaitSyncKHR`, `eglDupNativeFenceFDANDROID`)
  - `dmabuf_import = false`, `modifiers = false`, `formats = 0` (Android vendor `libEGL.so` does not expose `EGL_EXT_image_dma_buf_import` directly; Android zero-copy uses `AHardwareBuffer` instead).
- **Implemented & live-verified on Adreno 830 (`dl-platform-android` tests):**
  - Smithay `DmabufState` / `DmabufHandler` (v4 feedback) advertised automatically on Linux/Android hosts that expose `EGL_EXT_image_dma_buf_import`.
  - `$run_dir/ahb-bridge.sock` (`0600`, `SO_PEERCRED` verified, persistent `calloop` client connections on the GL thread) speaking the 24-byte `DLAH` v1 framing protocol (`AhbFrameHeader` + `AHardwareBuffer_sendHandleToUnixSocket` + optional trailing acquire `sync_file` FD via `SCM_RIGHTS` → `[status, has_release_fence, 0, 0]` + optional native release fence FD via `SCM_RIGHTS`).
  - `AhbProducer` (`allocate`, `write_rgba_and_unlock`, `send_frame`, `Drop` release) and compositor-side `RawAhbTex` (`import_ahb_frame_from_socket`, priority-1 zero-copy rendering in `CachedLayer::WindowSlot`, cleanup on window close and `detach_surface()`).
  - Live Adreno 830 E2E (`ahb_zero_copy_round_trip_with_native_fences_on_device`): `stride=128`, exact zero-copy pixel readback `rgba=(34,204,255,255)` matching `(0x22,0xCC,0xFF,0xFF)`, `release_fence=Some(true)` (native `sync_file` fence signaled within 2000ms), `acquire_fd=false` (CPU-write `AHardwareBuffer_unlock` flushes synchronously on Adreno 830 and returns `-1`; GPU producers supplying an acquire fence FD automatically trigger non-blocking GPU-side `eglWaitSyncKHR`).
  - Filesystem socket lifecycle verified (`ahb_bridge_socket_lifecycle_and_peer_check`): `0600` perms, same-UID accept, clean `[0,0,0,0]` reply without an active EGL surface, and removal on shutdown.
  - Automatic graceful fallback to `wl_shm` when a device or client does not submit DMA-BUF / `AHardwareBuffer` handles.
- **Rootless Android `glibc`/Bionic boundary & remaining work:**
  - Pure `glibc` (`aarch64-unknown-linux-gnu`) guest binaries running under `liblinuxshim.so` cannot directly `dlopen` Android Bionic `libandroid.so`, so first-party `dl-files`, `dl-terminal`, `dl-settings`, and `dl-monitor` remain on `wl_shm` unless routed through a Bionic helper daemon. Native Android/companion GPU producers (e.g. MediaCodec/VA-API or a future Turnip/Zink Bionic bridge) can connect directly to `ahb-bridge.sock` for zero-copy GPU sharing.
  - Conventional Linux `wp_linux_drm_syncobj_manager_v1` requires a DRM render node (`DrmDeviceFd`), so it is unavailable inside an unprivileged Android app sandbox.
  - Live on-device verification of APK install, `3168×1440 ↔ 2376×1080` switching, sustained `ahb-bridge.sock` producer traffic under load, and external HDMI display transitions remains to be tested interactively.
