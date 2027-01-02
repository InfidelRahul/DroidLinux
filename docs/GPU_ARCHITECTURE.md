# DroidLinux — Android GPU Acceleration & Hardware Validation

**Status:** Active (`AndroidEglPresenter` + `gpu-host` live Vulkan/EGL capability probe + Path A Turnip KGSL + `AHardwareBuffer`/native-fence bridge)  
**Shared Architecture:** See `../dl-desktop/docs/GPU_ARCHITECTURE.md` (strictly platform-neutral; zero Android APIs inside `DLDesktop`).

---

## 1. Android Ownership

DroidLinux owns:
- `crates/gpu-host` (`libgpuhost.so`): probes `/dev/kgsl-3d0`, `/dev/dma_heap/system`, `/dev/mali0`, Android `libvulkan.so` (`1.4.0` loader, `Properties2`, `DriverProperties`, Vulkan 1.2/1.3 features, queue families, memory heaps, key extensions, `ExternalBuffer/Semaphore/FenceProperties`), and `libEGL.so` / `libGLESv2.so`.
- `crates/dl-platform-android`:
  - `renderer_android.rs` (`AndroidEglPresenter`): implements `dl_compositor::PresenterBackend` directly over `libEGL.so` + `libGLESv2.so`, with `EGL_KHR_swap_buffers_with_damage`, `EGL_ANDROID_presentation_time`, GLES3 `GL_UNPACK_ROW_LENGTH` zero-copy strided `wl_shm` uploads, `glTexSubImage2D` reuse on `kit_layer_textures`, HiDPI rounded corners, `EGL_CONTEXT_LOST` (`0x300E`) recovery, `GL_RENDERER` software detection, `ExtendedRenderMetrics`, `BufferFlowTrace`, and `GpuDiagnosticsReport`.
  - `dmabuf_android.rs` + `ahb_bridge.rs`: `AHardwareBuffer` allocation/send/receive over `ahb-bridge.sock` (`0600`, `SO_PEERCRED`), `EGLImageKHR` binding, and `EGL_ANDROID_native_fence_sync` acquire/release fences.
- `crates/android-jni` (`libdesktop_host.so`): forwards nanosecond `Choreographer` timestamps (`nativeVsyncNs`) and exposes `nativeGetGpuDiagnostics()`.
- `android/app/src/main/assets/gpu/libvulkan_freedreno_kgsl.so`: runtime-extracted MIT/BSL/SGI Turnip KGSL driver (`lfdevs/mesa-for-android-container` `mesa-27.0.0-devel-20261129-r2`, SHA-256 `71274aa1c08007c937ab1be3641af1bfc1132b36f5c3b6d9b39dc778f5af8b41`).

---

## 2. Live Hardware Validation Matrix

### Qualcomm Adreno (TM) 830 (`0x5143:0x44050001`) — **TESTED**
- **Kernel / OS:** Android 15, Linux `6.6.127`, NDK `29.0.14206865`
- **Device nodes:** `/dev/kgsl-3d0` `rw`, `/dev/dma_heap/system` `r`, `/dev/mali0` absent
- **Stock Android Vulkan (`1.3.284`, loader `1.4.0`, `driverID=8`, build `72c15dcb23`):**
  - `171` device extensions
  - `VK_EXT_external_memory_dma_buf`: **NO** (`features=0x0`)
  - `VK_EXT_image_drm_format_modifier`: **NO**
  - `VK_EXT_queue_family_foreign`: **YES**
  - `VK_KHR_external_memory_fd`: **YES** (`OPAQUE_FD=0x7`)
  - `VK_ANDROID_external_memory_android_hardware_buffer`: **YES** (`features=0x6`, `compat=0x400`)
  - `VK_KHR_external_semaphore_fd` / `VK_KHR_external_fence_fd`: `SYNC_FD=0x3` (**`OPAQUE_FD=0x0`**)
  - `VK_KHR_timeline_semaphore` / `synchronization2` / `dynamic_rendering`: **YES / YES / YES**
  - `VK_EXT_graphics_pipeline_library` / `extended_dynamic_state3`: **NO / NO**
- **Android EGL `1.5` / GLES `3.2`:**
  - `EGL_EXT_image_dma_buf_import`: **NO** · `EGL_EXT_image_dma_buf_import_modifiers`: **NO**
  - `EGL_ANDROID_image_native_buffer`: **YES** · `EGL_ANDROID_get_native_client_buffer`: **YES**
  - `EGL_KHR_fence_sync` + `EGL_ANDROID_native_fence_sync`: **YES**
  - `EGL_KHR_swap_buffers_with_damage`: **YES** (wired in `AndroidEglPresenter`, gated to window surfaces — calling it on a pbuffer **segfaults** on Adreno 830 `V@0800.80.2`)
  - `EGL_ANDROID_presentation_time`: **YES** (wired via `nativeVsyncNs`, gated to window surfaces — returns `EGL_BAD_SURFACE` `0x300d` on pbuffer)
  - `EGL_EXT_buffer_age`: **NO** (triggers `disable-buffer-age` workaround)
- **Live `dl-platform-android` device tests (`LD_LIBRARY_PATH=/system/lib64:/vendor/lib64`):** **3/3 PASS (`0.40s`)**
  - `ahb_bridge_socket_lifecycle_and_peer_check`: **ok**
  - `ahb_zero_copy_round_trip_with_native_fences_on_device`: **ok** (`stride=128`, `release_fence=Some(true)`, `rgba=(34,204,255,255)`, `zero_copy_path="gpu-import-no-cpu-copy"`)
  - `android_gles2_presenter_renders_shell_scene_to_pbuffer`: **ok** (`device='Adreno (TM) 830'`, `backend='host-direct-gpu'`, `hw=true`, `blur=true`, `swap_dmg=true`, `pres_time=true`, `formats=0`, `path='cpu-copy'`, `submitted=1`, idle redraw skipped, `workarounds=["disable-buffer-age", "no-egl-dmabuf-import", "safe-shm-toolkit-fallback"]`)
- **Debian 13 `trixie` Turnip KGSL (`1.4.368`, Mesa `27.0.0-devel`):**
  - `194` device extensions, `VK_EXT_external_memory_dma_buf=YES (0x6)`, `VK_EXT_image_drm_format_modifier=YES`, `VK_EXT_queue_family_foreign=YES`, `SEM SYNC_FD=0x3`
  - 1 MiB `vkCmdFillBuffer` + readback: **PASS** (`bad=0`, `submit_wait_us=7747`, `total_us=55709`)
- **Venus (`virglrenderer 1.3.0-3`, `virtio_icd.json` Mesa `25.0.7`):**
  - Over **Stock Android Vulkan**: **FAIL (`SIGABRT`, exit 134)** — `stuck in ring seqno wait with iter at 4096`. **Rejected** on stock Android Qualcomm Vulkan.
  - Over **Termux Turnip**: **PASS** (`bad=0`, `submit_wait_us=7548`, `total_us=84318`, `109` exts, `SEM_FD=0x0`). Not adopted because direct Path A Turnip KGSL is strictly faster and exposes `194` exts + `SYNC_FD`.
- **Lavapipe (`lvp_icd.json`, LLVM 19.1.7, `type=4`):**
  - `153` extensions, **PASS** (`bad=0`, `total_us=428254`). Active software fallback.
- **Zero-copy honesty report (Adreno 830):**
  - `AHardwareBuffer` producers over `ahb-bridge.sock`: **gpu-import-no-cpu-copy** + `SYNC_FD` acquire/release fences.
  - Ordinary glibc 2D `wl_shm` clients (`GSK_RENDERER=cairo`): **cpu-copy** (because Android EGL lacks `EGL_EXT_image_dma_buf_import` and Mesa Zink `wl_shm` swaps black without `zwp_linux_dmabuf_v1`).
  - Compositor-to-SurfaceFlinger: EGL window surface swap with `EGL_KHR_swap_buffers_with_damage` + `EGL_ANDROID_presentation_time`.

### ARM Mali / PanVK, PowerVR, Xclipse — **NOT YET PHYSICALLY VALIDATED**
- Capability detection and fallback rules are implemented; no hardware test results exist yet.
- `gpu-host` keeps `proxy_status="stub"` for non-KGSL GPUs until a compatible virtualized Vulkan host passes live device tests.

---

## 3. Multi-Vendor Capability Matrix & Command Transport (Phase E)

`gpu-host` selects backends strictly from runtime capabilities (not GPU brand strings):
- **Adreno (`/dev/kgsl-3d0` rw):** Path A `turnip-zink-kgsl` when non-software; emits `turnip-driver-not-staged` workaround when Turnip `.so`/ICD is not yet present in the rootfs.
- **Mali (`/dev/mali0` rw), PowerVR, Xclipse:** Path B `host-direct-gpu` when `EGL_ANDROID_image_native_buffer` + `EGL_ANDROID_native_fence_sync` are present; otherwise explicit software fallback (`llvmpipe-software`).
- **Conventional Linux (`/dev/dri/renderD128` rw):** Probed via `dri_render_rw` (native DRM/KMS/GBM path owned by `DLDesktop/crates/dl-compositor/src/native_linux.rs`).
- **GLES2 fallback in `probe_egl()`:** Tries GLES3 context first, then falls back to GLES2 so older mobile GPUs still report driver metadata.
- **Socket hardening:** `gpu-host.sock` validates `SO_PEERCRED` struct length + UID (logging rejections), caps concurrent clients at `16`, and enforces 2s read/write timeouts.
- **Versioned command-ring contract (`crates/gpu-host/src/transport.rs`):** Defines pointer-free `DLGC` v1 24-byte LE headers (`GpuOpcode`), 4 MiB payload cap, explicit fence flags, and wrapping SPSC `RingCursor` math (unit-tested). `proxy_status` remains honestly `"stub"` until a real Bionic GPU worker binds and passes live multi-vendor verification.

---

## 4. Verification & Diagnostics

- Live CLI probe: `libgpuhost.so --probe` outputs structured JSON (legacy `kgsl_rw`/`dma_heap_r`/`mali_rw`/`device` keys preserved plus `dri_render_rw`, Vulkan/EGL capability matrix, and `venus_supported`).
- Live compositor snapshot: `dl-compositor` writes `<runDir>/gpu-diag.json` (`0644`), exposed to Kotlin via `NativeBridge.nativeGetGpuDiagnostics()` (surfaced in `DesktopActivity` → `GPU Diagnostics`) and displayed by `dl-monitor`.
