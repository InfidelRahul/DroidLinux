# DroidLinux Display & Frame Pipeline

> **Status:** Grounded in `DroidLinux` (`dl-platform-android`, `android/`) and `DLDesktop` (`dl-compositor`). See [`docs/migration-status.md`](./migration-status.md) for current verification tiers.

---

## 1. Frame Lifecycle & Timing

- **Android host (`DesktopActivity.kt`):** Uses Java `android.view.Choreographer` (`nativeVsyncNs`) plus `Surface.setFrameRate` LTPO modulation (`0f` idle, peak Hz for 1,200 ms on input).
- **Compositor (`DLDesktop/crates/dl-compositor`):** Single-threaded `calloop` event loop owning `PresenterBackend` (`AndroidEglPresenter` on Android, `EglPresenter` on EGL Linux, `DrmCompositor` on `native-linux`).
- **Idle skip:** Both `AndroidEglPresenter` and `EglPresenter` skip GL/EGL swap when nothing changed.
- **Presentation time:** `AndroidEglPresenter` forwards `frameTimeNanos` via `eglPresentationTimeANDROID` (gated to window surfaces to avoid Adreno 830 pbuffer `EGL_BAD_SURFACE`). Note: `frameTimeNanos` is the current frame start, not a predicted future target vsync; `EglPresenter` does not yet override `set_presentation_time_ns`.

## 2. Buffer Synchronization & Honesty

| Path | Mechanism | Sync | Classification |
|---|---|---|---|
| `ahb-bridge.sock` (`DLAH` v1) | `AHardwareBuffer` -> `EGLImageKHR` -> GL texture (nonblocking header read, size + `wm` validation) | GPU `eglWaitSyncKHR` acquire fence + `eglDupNativeFenceFDANDROID` release fence | `gpu-import-no-cpu-copy` (compositor side) |
| `zwp_linux_dmabuf_v1` | `eglCreateImageKHR(EGL_LINUX_DMA_BUF_EXT)` | Acquire/release fences not yet wired (`acquire_fence_fd: None`) | `gpu-import-no-cpu-copy` where supported |
| `wl_shm` | `glTexImage2D` (`GL_UNPACK_ROW_LENGTH` on aligned GLES3 strides) | Implicit GL ordering | `cpu-copy` (never claimed zero-copy) |

## 3. External Display Hotplug (Phase F)

- `ExternalDisplayPresentation` now:
  - rounds `display.refreshRate` (`roundToInt().coerceAtLeast(30)`) instead of truncating,
  - resets safe-area/notch insets to `0` so phone cutouts never clip an HDMI monitor,
  - triggers `DesktopActivity`'s `startVsync()`/`stopVsync()` callbacks on external surface attach/destroy.
- `DesktopActivity.refreshExternalDisplay()` now:
  - detaches the phone surface before showing the HDMI presentation,
  - writes `<runDir>/display-count.txt` (`2` on HDMI, `1` on phone) feeding `dl_host.rs`'s `multiple_outputs` capability,
  - restores phone `inputHandler` bounds, `nativeUpdateOutput(w, h, hz)`, and insets on disconnect before re-attaching the phone surface.

## 4. Recovery & Open Phase F Work

- **Completed in Phase 0:** `reset_lost_context()` rebuilds `EGLContext` after `EGL_CONTEXT_LOST` (`0x300E`); `DL_LEAKED_WINDOWS` prevents `ANativeWindow` UAF on detach timeout; `native_linux.rs` enforces fail-closed DRM session-lock rendering and honest `PresenterCaps::classify_buffer_path` diagnostics.
- **Note on `cached_kit_layers`:** `MemoryRenderBuffer::from_slice(..., 1, ...)` in `renderer.rs` pairs with explicit logical `SmSize` scaling inside `MemoryRenderBufferRenderElement::from_buffer`, preserving HiDPI layout without double-scaling.
- **Still open (hardware/driver follow-ups):**
  - Partial damage rects in `eglSwapBuffersWithDamageKHR` (currently full `[0, 0, vw, vh]`).
  - Target future vsync deadline calculation for `eglPresentationTimeANDROID`.
  - DMA-BUF acquire/release fences + `y_inverted` support in `renderer_android.rs`.
  - Wiring `HorizonBlurPipeline` inside `EglPresenter` and `native_linux.rs`.
  - `native_linux.rs`: `X11Wm`, per-connector `Output` globals, VBlank-driven dispatch (replacing 16 ms poll), live `gpu-diag.json` refresh.
  - Measuring the 8 display metrics (frame time, latency, missed frames, presentation latency, CPU/GPU util, bandwidth, allocation overhead) on real hardware in Phase K.
