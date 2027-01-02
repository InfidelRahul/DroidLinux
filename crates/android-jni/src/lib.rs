//! JNI bridge (`libdesktop_host.so`) for DroidLinux Kotlin Android shell.
//!
//! - Production backend (default feature `dl-compositor`): hosts `DLDesktop`'s
//!   authoritative Smithay `dl-compositor` with `ANativeWindow` EGL/GLES2 native-resolution
//!   rendering, live `AHardwareBuffer`/DMA-BUF/fence probing, `aaudio.sock`, and `vaapi.sock`.
//! - Legacy fallback (`--no-default-features`): retains `wayland-bridge` software/AHB paths
//!   strictly until full hardware compatibility validation completes.

#[cfg(all(feature = "dl-compositor", feature = "legacy-wayland-bridge-compositor"))]
compile_error!("Enable either `dl-compositor` or `legacy-wayland-bridge-compositor`, not both.");

#[cfg(not(any(feature = "dl-compositor", feature = "legacy-wayland-bridge-compositor")))]
compile_error!("Production Android builds require `dl-compositor` (default feature). For dev-only legacy debugging, pass `--no-default-features --features legacy-wayland-bridge-compositor`.");

#[cfg(all(not(debug_assertions), feature = "legacy-wayland-bridge-compositor"))]
compile_error!("`legacy-wayland-bridge-compositor` is dev/debug-only; release builds must use DLDesktop `dl-compositor`.");

#[cfg(feature = "dl-compositor")]
mod dl_host;
mod rootfs_extract;

use std::ffi::{c_void, CStr};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Component, Path};
#[cfg(feature = "legacy-wayland-bridge-compositor")]
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
#[cfg(feature = "legacy-wayland-bridge-compositor")]
use std::sync::{Arc, Mutex};
use std::thread;

#[cfg(feature = "legacy-wayland-bridge-compositor")]
use wayland_bridge::audio_bridge::run_audio_bridge;
#[cfg(feature = "legacy-wayland-bridge-compositor")]
use wayland_bridge::vaapi_bridge::run_vaapi_bridge;
#[cfg(feature = "legacy-wayland-bridge-compositor")]
use wayland_bridge::{DisplayConfig, FramePayload, InputEvent, WaylandCompositor};

// Minimal JNI types with verified table indices (`GetStringUTFChars=169`, `ReleaseStringUTFChars=170`).
pub type JNIEnv = *mut *const *const c_void;
pub type JObject = *mut c_void;
pub type JString = *mut c_void;
pub type JBoolean = u8;
pub type JInt = i32;
pub type JDouble = f64;

const JNI_GET_STRING_UTF_CHARS: usize = 169;
const JNI_RELEASE_STRING_UTF_CHARS: usize = 170;
const JNI_NEW_STRING_UTF: usize = 167;
const JNI_GET_ARRAY_LENGTH: usize = 171;
const JNI_GET_BYTE_ARRAY_ELEMENTS: usize = 184;
const JNI_RELEASE_BYTE_ARRAY_ELEMENTS: usize = 192;
const RTLD_LAZY: i32 = 1;
#[cfg(feature = "legacy-wayland-bridge-compositor")]
const WINDOW_FORMAT_RGBA_8888: i32 = 1;

#[repr(C)]
struct ANativeWindowBuffer {
    width: i32,
    height: i32,
    stride: i32,
    format: i32,
    bits: *mut u8,
    reserved: [u32; 6],
}

extern "C" {
    fn dlopen(filename: *const u8, flag: i32) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const u8) -> *mut c_void;
}

#[allow(dead_code)]
pub(crate) struct AndroidGfxApi {
    pub(crate) from_surface: extern "C" fn(JNIEnv, JObject) -> *mut c_void,
    pub(crate) release_window: extern "C" fn(*mut c_void),
    set_geometry: extern "C" fn(*mut c_void, i32, i32, i32) -> i32,
    lock: extern "C" fn(*mut c_void, *mut ANativeWindowBuffer, *mut c_void) -> i32,
    unlock_and_post: extern "C" fn(*mut c_void) -> i32,
    sc_create_from_window: Option<extern "C" fn(*mut c_void, *const u8) -> *mut c_void>,
    sc_release: Option<extern "C" fn(*mut c_void)>,
    tx_create: Option<extern "C" fn() -> *mut c_void>,
    tx_delete: Option<extern "C" fn(*mut c_void)>,
    tx_set_buffer: Option<extern "C" fn(*mut c_void, *mut c_void, *mut c_void, i32)>,
    tx_apply: Option<extern "C" fn(*mut c_void)>,
    ahb_recv: Option<extern "C" fn(i32, *mut *mut c_void) -> i32>,
    ahb_release: Option<extern "C" fn(*mut c_void)>,
}

impl AndroidGfxApi {
    pub(crate) fn load() -> Option<Self> {
        unsafe {
            let h = dlopen(b"libandroid.so\0".as_ptr(), RTLD_LAZY);
            if h.is_null() {
                return None;
            }
            macro_rules! req {
                ($s:expr) => {{
                    let p = dlsym(h, $s.as_ptr());
                    if p.is_null() {
                        return None;
                    }
                    core::mem::transmute(p)
                }};
            }
            macro_rules! opt {
                ($s:expr) => {{
                    let p = dlsym(h, $s.as_ptr());
                    if p.is_null() {
                        None
                    } else {
                        Some(core::mem::transmute(p))
                    }
                }};
            }
            Some(Self {
                from_surface: req!(b"ANativeWindow_fromSurface\0"),
                release_window: req!(b"ANativeWindow_release\0"),
                set_geometry: req!(b"ANativeWindow_setBuffersGeometry\0"),
                lock: req!(b"ANativeWindow_lock\0"),
                unlock_and_post: req!(b"ANativeWindow_unlockAndPost\0"),
                sc_create_from_window: opt!(b"ASurfaceControl_createFromWindow\0"),
                sc_release: opt!(b"ASurfaceControl_release\0"),
                tx_create: opt!(b"ASurfaceTransaction_create\0"),
                tx_delete: opt!(b"ASurfaceTransaction_delete\0"),
                tx_set_buffer: opt!(b"ASurfaceTransaction_setBuffer\0"),
                tx_apply: opt!(b"ASurfaceTransaction_apply\0"),
                ahb_recv: opt!(b"AHardwareBuffer_recvHandleFromUnixSocket\0"),
                ahb_release: opt!(b"AHardwareBuffer_release\0"),
            })
        }
    }
}

#[cfg(feature = "legacy-wayland-bridge-compositor")]
struct SurfaceTarget {
    api: AndroidGfxApi,
    window: *mut c_void,
    control: Mutex<*mut c_void>,
}

#[cfg(feature = "legacy-wayland-bridge-compositor")]
unsafe impl Send for SurfaceTarget {}
#[cfg(feature = "legacy-wayland-bridge-compositor")]
unsafe impl Sync for SurfaceTarget {}

#[cfg(feature = "legacy-wayland-bridge-compositor")]
impl SurfaceTarget {
    fn from_surface(env: JNIEnv, surface: JObject) -> Option<Self> {
        let api = AndroidGfxApi::load()?;
        let window = (api.from_surface)(env, surface);
        if window.is_null() {
            return None;
        }
        // Defer ASurfaceControl_createFromWindow until dmabuf mode so it never
        // conflicts with ANativeWindow_lock() during wl_shm software blitting.
        Some(Self { api, window, control: Mutex::new(core::ptr::null_mut()) })
    }

    fn blit_shm(
        &self,
        width: u32,
        height: u32,
        stride: u32,
        format: u32,
        pixels: &[u8],
        log_path: Option<&str>,
    ) {
        if width == 0 || height == 0 || pixels.is_empty() {
            return;
        }
        let geom_rc = (self.api.set_geometry)(
            self.window,
            width as i32,
            height as i32,
            WINDOW_FORMAT_RGBA_8888,
        );
        let mut buf = ANativeWindowBuffer {
            width: 0,
            height: 0,
            stride: 0,
            format: 0,
            bits: core::ptr::null_mut(),
            reserved: [0; 6],
        };
        let lock_rc = (self.api.lock)(self.window, &mut buf, core::ptr::null_mut());
        if lock_rc != 0 || buf.bits.is_null() {
            if !BLIT_ERR_LOGGED.swap(true, Ordering::Relaxed) {
                append_diag(
                    log_path,
                    &format!(
                        "blit ERR geom_rc={geom_rc} lock_rc={lock_rc} bits_null={}",
                        buf.bits.is_null()
                    ),
                );
            }
            return;
        }
        let rows = (height as usize).min(buf.height.max(0) as usize);
        let cols = (width as usize).min(buf.width.max(0) as usize);
        let dst_stride_bytes = buf.stride.max(0) as usize * 4;
        let force_opaque = format == 1; // WL_SHM_FORMAT_XRGB8888
        for y in 0..rows {
            let src_row = y * stride as usize;
            let dst_row = y * dst_stride_bytes;
            for x in 0..cols {
                let si = src_row + x * 4;
                if si + 3 >= pixels.len() {
                    break;
                }
                // Wayland ARGB8888/XRGB8888 little-endian is [B, G, R, A]; Android RGBA_8888 is [R, G, B, A].
                unsafe {
                    let dp = buf.bits.add(dst_row + x * 4);
                    *dp = pixels[si + 2];
                    *dp.add(1) = pixels[si + 1];
                    *dp.add(2) = pixels[si];
                    *dp.add(3) = if force_opaque { 0xFF } else { pixels[si + 3] };
                }
            }
        }
        let post_rc = (self.api.unlock_and_post)(self.window);
        let count = BLIT_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
        if matches!(count, 1 | 2 | 5 | 10 | 30) || post_rc != 0 {
            let px_hex = |y: usize, x: usize| -> String {
                if pixels.len() < 4 || rows == 0 || cols == 0 {
                    return String::from("none");
                }
                let cy = y.min(rows - 1);
                let cx = x.min(cols - 1);
                let idx = (cy * stride as usize + cx * 4).min(pixels.len() - 4);
                format!(
                    "{:02x}{:02x}{:02x}{:02x}",
                    pixels[idx], pixels[idx + 1], pixels[idx + 2], pixels[idx + 3]
                )
            };
            let cx = cols / 2;
            append_diag(
                log_path,
                &format!(
                    "blit #{count} src={width}x{height} dst={}x{} stride={} fmt={format} geom_rc={geom_rc} post_rc={post_rc} y60={} y90={} mid={} bot={}",
                    buf.width,
                    buf.height,
                    buf.stride,
                    px_hex(60, cx),
                    px_hex(90, cx),
                    px_hex(rows / 2, cx),
                    px_hex(rows.saturating_sub(100), cx)
                ),
            );
        }
    }

    fn submit_dmabuf(&self, fd: i32, acquire_fence_fd: i32, log_path: Option<&str>) -> bool {
        if !DMABUF_ERR_LOGGED.swap(true, Ordering::Relaxed) {
            append_diag(
                log_path,
                &format!(
                    "dmabuf ERR unsupported legacy path: raw DMA-BUF fd={fd} (acquire_fence_fd={acquire_fence_fd}) cannot be passed to AHardwareBuffer_recvHandleFromUnixSocket, which expects a Unix domain socket fd"
                ),
            );
        }
        false
    }
}

#[cfg(feature = "legacy-wayland-bridge-compositor")]
impl Drop for SurfaceTarget {
    fn drop(&mut self) {
        let ctrl = *self.control.lock().unwrap();
        if !ctrl.is_null() {
            if let Some(rel) = self.api.sc_release {
                rel(ctrl);
            }
        }
        if !self.window.is_null() {
            (self.api.release_window)(self.window);
        }
    }
}

#[cfg(feature = "legacy-wayland-bridge-compositor")]
struct LastShmFrame {
    width: u32,
    height: u32,
    stride: u32,
    format: u32,
    pixels: Vec<u8>,
}

#[cfg(feature = "legacy-wayland-bridge-compositor")]
struct HostState {
    compositor: Option<Arc<WaylandCompositor>>,
    target: Arc<Mutex<Option<SurfaceTarget>>>,
    last_frame: Arc<Mutex<Option<LastShmFrame>>>,
    guest_clipboard: Arc<Mutex<Option<String>>>,
    log_path: String,
}

#[cfg(feature = "legacy-wayland-bridge-compositor")]
static HOST: Mutex<Option<HostState>> = Mutex::new(None);
#[cfg(feature = "legacy-wayland-bridge-compositor")]
static PENDING_TARGET: Mutex<Option<SurfaceTarget>> = Mutex::new(None);
#[cfg(feature = "legacy-wayland-bridge-compositor")]
static BLIT_COUNT: AtomicU32 = AtomicU32::new(0);
#[cfg(feature = "legacy-wayland-bridge-compositor")]
static BLIT_ERR_LOGGED: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "legacy-wayland-bridge-compositor")]
static DMABUF_ERR_LOGGED: AtomicBool = AtomicBool::new(false);

pub(crate) fn append_diag(log_path: Option<&str>, msg: &str) {
    if let Some(p) = log_path {
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(p) {
            let _ = writeln!(f, "{msg}");
        }
    }
}

unsafe fn jstring_to_string(env: JNIEnv, s: JString) -> String {
    if env.is_null() || s.is_null() {
        return String::new();
    }
    let table = *env;
    let get_utf: extern "C" fn(JNIEnv, JString, *mut JBoolean) -> *const i8 =
        core::mem::transmute(*table.add(JNI_GET_STRING_UTF_CHARS));
    let rel_utf: extern "C" fn(JNIEnv, JString, *const i8) =
        core::mem::transmute(*table.add(JNI_RELEASE_STRING_UTF_CHARS));
    let ptr = get_utf(env, s, core::ptr::null_mut());
    if ptr.is_null() {
        return String::new();
    }
    let res = CStr::from_ptr(ptr as *const _).to_string_lossy().into_owned();
    rel_utf(env, s, ptr);
    res
}

fn encode_modified_utf8(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len().saturating_add(1));
    let mut tmp = [0u8; 4];
    for ch in s.chars() {
        let code = ch as u32;
        if code == 0 {
            out.extend_from_slice(&[0xC0, 0x80]);
        } else if code <= 0xFFFF {
            out.extend_from_slice(ch.encode_utf8(&mut tmp).as_bytes());
        } else {
            let v = code - 0x10000;
            let high = 0xD800 + (v >> 10);
            let low = 0xDC00 + (v & 0x3FF);
            for u in [high, low] {
                out.push((0xE0 | ((u >> 12) & 0x0F)) as u8);
                out.push((0x80 | ((u >> 6) & 0x3F)) as u8);
                out.push((0x80 | (u & 0x3F)) as u8);
            }
        }
    }
    out.push(0);
    out
}

unsafe fn string_to_jstring(env: JNIEnv, s: &str) -> JString {
    if env.is_null() {
        return core::ptr::null_mut();
    }
    let table = *env;
    let new_utf: extern "C" fn(JNIEnv, *const i8) -> JString =
        core::mem::transmute(*table.add(JNI_NEW_STRING_UTF));
    let mutf8 = encode_modified_utf8(s);
    new_utf(env, mutf8.as_ptr() as *const i8)
}

#[cfg(feature = "legacy-wayland-bridge-compositor")]
fn push_input(ev: InputEvent) {
    if let Ok(guard) = HOST.lock() {
        if let Some(ref st) = *guard {
            if let Some(ref comp) = st.compositor {
                comp.push_input(ev);
            }
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn Java_dev_ubuntu_desktop_NativeBridge_nativeStartHost(
    env: JNIEnv,
    _cls: JObject,
    run_dir_j: JString,
    width: JInt,
    height: JInt,
    refresh_hz: JInt,
    seamless: JBoolean,
) -> JBoolean {
    let run_dir = jstring_to_string(env, run_dir_j);
    #[cfg(feature = "dl-compositor")]
    {
        let _ = seamless;
        return u8::from(dl_host::start(
            &run_dir,
            width.max(320) as u32,
            height.max(240) as u32,
            refresh_hz.max(30) as u32,
        ));
    }
    #[cfg(feature = "legacy-wayland-bridge-compositor")]
    {
    let cfg = DisplayConfig {
        width: width.max(320) as u32,
        height: height.max(240) as u32,
        refresh_mhz: refresh_hz.max(30) as u32 * 1000,
        scale: 1,
        seamless_mode: seamless != 0,
        enable_dmabuf: false,
    };
    let comp = match WaylandCompositor::new(&run_dir, cfg) {
        Ok(c) => Arc::new(c),
        Err(_) => return 0,
    };
    BLIT_COUNT.store(0, Ordering::Relaxed);
    BLIT_ERR_LOGGED.store(false, Ordering::Relaxed);
    DMABUF_ERR_LOGGED.store(false, Ordering::Relaxed);
    let mut host_guard = match HOST.lock() {
        Ok(g) => g,
        Err(_) => return 0,
    };
    let initial_target = PENDING_TARGET.lock().unwrap().take();
    let had_surface = initial_target.is_some();
    let target = Arc::new(Mutex::new(initial_target));
    let last_frame = Arc::new(Mutex::new(None));
    let guest_clipboard = Arc::new(Mutex::new(None));
    let cb_clip = Arc::clone(&guest_clipboard);
    comp.set_clipboard_callback(Arc::new(move |text| {
        if let Ok(mut slot) = cb_clip.lock() {
            *slot = Some(text);
        }
    }));
    let cb_target = Arc::clone(&target);
    let cb_last_frame = Arc::clone(&last_frame);
    let log_path = format!("{run_dir}/wayland.log");
    let cb_log_path = log_path.clone();
    append_diag(Some(&log_path), &format!("host.start surface_attached={had_surface}"));
    comp.set_frame_callback(Arc::new(move |frame| match frame {
        FramePayload::Shm { width, height, stride, format, pixels, .. } => {
            if let Ok(guard) = cb_target.lock() {
                if let Some(ref surf) = *guard {
                    surf.blit_shm(width, height, stride, format, &pixels, Some(&cb_log_path));
                }
            }
            if let Ok(mut lf) = cb_last_frame.lock() {
                *lf = Some(LastShmFrame { width, height, stride, format, pixels });
            }
        }
        FramePayload::DmaBuf { fd, acquire_fence_fd, .. } => {
            if let Ok(guard) = cb_target.lock() {
                if let Some(ref surf) = *guard {
                    let _ = surf.submit_dmabuf(fd, acquire_fence_fd, Some(&cb_log_path));
                }
            }
        }
    }));

    let c_run = Arc::clone(&comp);
    thread::spawn(move || {
        let _ = c_run.run();
    });
    let a_dir = run_dir.clone();
    thread::spawn(move || {
        let _ = run_audio_bridge(&a_dir);
    });
    let v_dir = run_dir.clone();
    thread::spawn(move || {
        let _ = run_vaapi_bridge(&v_dir);
    });

    *host_guard = Some(HostState {
        compositor: Some(comp),
        target,
        last_frame,
        guest_clipboard,
        log_path,
    });
    drop(host_guard);
    1
    }
}

#[no_mangle]
pub unsafe extern "C" fn Java_dev_ubuntu_desktop_NativeBridge_nativeStopHost(
    _env: JNIEnv,
    _cls: JObject,
) {
    #[cfg(feature = "dl-compositor")]
    {
        dl_host::stop();
        return;
    }
    #[cfg(feature = "legacy-wayland-bridge-compositor")]
    if let Ok(mut guard) = HOST.lock() {
        if let Some(old) = guard.take() {
            // Keep the live SurfaceView window so restarting without recreating the Activity still blits.
            let tgt = old.target.lock().unwrap().take();
            if tgt.is_some() {
                *PENDING_TARGET.lock().unwrap() = tgt;
            }
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn Java_dev_ubuntu_desktop_NativeBridge_nativeAttachSurface(
    env: JNIEnv,
    _cls: JObject,
    surface: JObject,
) {
    #[cfg(feature = "dl-compositor")]
    {
        dl_host::attach_surface(env, surface);
        return;
    }
    #[cfg(feature = "legacy-wayland-bridge-compositor")]
    if let Some(tgt) = SurfaceTarget::from_surface(env, surface) {
        let host_refs = HOST.lock().ok().and_then(|guard| {
            guard.as_ref().map(|st| {
                (Arc::clone(&st.target), Arc::clone(&st.last_frame), st.log_path.clone())
            })
        });
        if let Some((target_arc, last_arc, log_path)) = host_refs {
            // Re-blit the last committed wl_shm frame on resume so returning from background
            // shows the live desktop immediately even when the guest compositor is idle.
            let cached = last_arc.lock().ok().and_then(|lf| {
                lf.as_ref().map(|f| LastShmFrame {
                    width: f.width,
                    height: f.height,
                    stride: f.stride,
                    format: f.format,
                    pixels: f.pixels.clone(),
                })
            });
            let mut tg = target_arc.lock().unwrap();
            if let Some(ref f) = cached {
                append_diag(Some(&log_path), "surface.attach reblit=true");
                tgt.blit_shm(f.width, f.height, f.stride, f.format, &f.pixels, Some(&log_path));
            } else {
                append_diag(Some(&log_path), "surface.attach reblit=false");
            }
            *tg = Some(tgt);
        } else {
            // `surfaceCreated()` normally fires before `nativeStartHost()` is called.
            *PENDING_TARGET.lock().unwrap() = Some(tgt);
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn Java_dev_ubuntu_desktop_NativeBridge_nativeDetachSurface(
    _env: JNIEnv,
    _cls: JObject,
) {
    #[cfg(feature = "dl-compositor")]
    {
        dl_host::detach_surface();
        return;
    }
    #[cfg(feature = "legacy-wayland-bridge-compositor")]
    if let Ok(guard) = HOST.lock() {
        if let Some(ref st) = *guard {
            *st.target.lock().unwrap() = None;
        }
        *PENDING_TARGET.lock().unwrap() = None;
    }
}

#[no_mangle]
pub unsafe extern "C" fn Java_dev_ubuntu_desktop_NativeBridge_nativeUpdateOutput(
    _env: JNIEnv,
    _cls: JObject,
    width: JInt,
    height: JInt,
    refresh_hz: JInt,
) {
    #[cfg(feature = "dl-compositor")]
    {
        dl_host::update_output(width.max(320) as u32, height.max(240) as u32, refresh_hz.max(30) as u32);
        return;
    }
    #[cfg(feature = "legacy-wayland-bridge-compositor")]
    if let Ok(guard) = HOST.lock() {
        if let Some(ref st) = *guard {
            if let Some(ref comp) = st.compositor {
                comp.update_output_mode(
                    width.max(320) as u32,
                    height.max(240) as u32,
                    refresh_hz.max(30) as u32 * 1000,
                );
            }
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn Java_dev_ubuntu_desktop_NativeBridge_nativeSetSafeArea(
    _env: JNIEnv,
    _cls: JObject,
    left: JInt,
    top: JInt,
    right: JInt,
    bottom: JInt,
) {
    #[cfg(feature = "dl-compositor")]
    dl_host::set_safe_area(
        left.max(0) as u32,
        top.max(0) as u32,
        right.max(0) as u32,
        bottom.max(0) as u32,
    );
    #[cfg(feature = "legacy-wayland-bridge-compositor")]
    let _ = (left, top, right, bottom);
}

#[no_mangle]
pub unsafe extern "C" fn Java_dev_ubuntu_desktop_NativeBridge_nativeSetNotch(
    _env: JNIEnv,
    _cls: JObject,
    left: JInt,
    top: JInt,
    right: JInt,
    bottom: JInt,
) {
    #[cfg(feature = "dl-compositor")]
    dl_host::set_notch(
        left.max(0) as u32,
        top.max(0) as u32,
        right.max(0) as u32,
        bottom.max(0) as u32,
    );
    #[cfg(feature = "legacy-wayland-bridge-compositor")]
    let _ = (left, top, right, bottom);
}

#[no_mangle]
pub extern "C" fn Java_dev_ubuntu_desktop_NativeBridge_nativeVsync(
    _env: JNIEnv,
    _cls: JObject,
    frame_time_ms: i64,
) {
    #[cfg(feature = "dl-compositor")]
    dl_host::vsync(frame_time_ms.clamp(0, u32::MAX as i64) as u32);
    #[cfg(feature = "legacy-wayland-bridge-compositor")]
    let _ = frame_time_ms;
}

#[no_mangle]
pub extern "C" fn Java_dev_ubuntu_desktop_NativeBridge_nativeIsDlCompositor(
    _env: JNIEnv,
    _cls: JObject,
) -> JBoolean {
    u8::from(cfg!(feature = "dl-compositor"))
}

#[no_mangle]
pub unsafe extern "C" fn Java_dev_ubuntu_desktop_NativeBridge_nativePointerMotion(
    _env: JNIEnv,
    _cls: JObject,
    x: JDouble,
    y: JDouble,
) {
    #[cfg(feature = "dl-compositor")]
    {
        dl_host::pointer_motion(x, y);
        return;
    }
    #[cfg(feature = "legacy-wayland-bridge-compositor")]
    push_input(InputEvent::PointerMotion { x, y });
}

#[no_mangle]
pub unsafe extern "C" fn Java_dev_ubuntu_desktop_NativeBridge_nativePointerButton(
    _env: JNIEnv,
    _cls: JObject,
    button: JInt,
    pressed: JBoolean,
) {
    #[cfg(feature = "dl-compositor")]
    {
        dl_host::pointer_button(button as u32, pressed != 0);
        return;
    }
    #[cfg(feature = "legacy-wayland-bridge-compositor")]
    push_input(InputEvent::PointerButton { button: button as u32, pressed: pressed != 0 });
}

#[no_mangle]
pub unsafe extern "C" fn Java_dev_ubuntu_desktop_NativeBridge_nativePointerAxis(
    _env: JNIEnv,
    _cls: JObject,
    vertical: JDouble,
    horizontal: JDouble,
) {
    #[cfg(feature = "dl-compositor")]
    {
        dl_host::pointer_axis(vertical, horizontal, 0, 0);
        return;
    }
    #[cfg(feature = "legacy-wayland-bridge-compositor")]
    push_input(InputEvent::PointerAxis { vertical, horizontal });
}

#[no_mangle]
pub unsafe extern "C" fn Java_dev_ubuntu_desktop_NativeBridge_nativePointerAxisEx(
    _env: JNIEnv,
    _cls: JObject,
    vertical: JDouble,
    horizontal: JDouble,
    source: JInt,
    discrete_v: JInt,
    discrete_h: JInt,
) {
    #[cfg(feature = "dl-compositor")]
    {
        let _ = source;
        dl_host::pointer_axis(vertical, horizontal, discrete_v, discrete_h);
        return;
    }
    #[cfg(feature = "legacy-wayland-bridge-compositor")]
    push_input(InputEvent::PointerAxisEx {
        vertical,
        horizontal,
        source: source.max(0) as u32,
        discrete_v,
        discrete_h,
    });
}

#[no_mangle]
pub unsafe extern "C" fn Java_dev_ubuntu_desktop_NativeBridge_nativePointerAxisStop(
    _env: JNIEnv,
    _cls: JObject,
    vertical: JBoolean,
    horizontal: JBoolean,
) {
    #[cfg(feature = "dl-compositor")]
    {
        dl_host::pointer_axis_stop(vertical != 0, horizontal != 0);
        return;
    }
    #[cfg(feature = "legacy-wayland-bridge-compositor")]
    push_input(InputEvent::PointerAxisStop {
        vertical: vertical != 0,
        horizontal: horizontal != 0,
    });
}

#[no_mangle]
pub unsafe extern "C" fn Java_dev_ubuntu_desktop_NativeBridge_nativeKey(
    _env: JNIEnv,
    _cls: JObject,
    keycode: JInt,
    pressed: JBoolean,
) {
    #[cfg(feature = "dl-compositor")]
    {
        dl_host::key(keycode as u32, pressed != 0);
        return;
    }
    #[cfg(feature = "legacy-wayland-bridge-compositor")]
    push_input(InputEvent::Key { keycode: keycode as u32, pressed: pressed != 0 });
}

#[no_mangle]
pub unsafe extern "C" fn Java_dev_ubuntu_desktop_NativeBridge_nativeTouch(
    _env: JNIEnv,
    _cls: JObject,
    id: JInt,
    action: JInt,
    x: JDouble,
    y: JDouble,
) {
    #[cfg(feature = "dl-compositor")]
    {
        dl_host::touch(id, action, x, y);
        return;
    }
    #[cfg(feature = "legacy-wayland-bridge-compositor")]
    {
    let ev = match action {
        0 => InputEvent::TouchDown { id, x, y },
        1 => InputEvent::TouchUp { id },
        3 => InputEvent::TouchCancel,
        _ => InputEvent::TouchMotion { id, x, y },
    };
    push_input(ev);
    }
}

#[no_mangle]
pub unsafe extern "C" fn Java_dev_ubuntu_desktop_NativeBridge_nativeSetWallpaper(
    env: JNIEnv,
    _cls: JObject,
    dark: JBoolean,
    width: JInt,
    height: JInt,
    rgba_arr: JObject,
) {
    #[cfg(feature = "dl-compositor")]
    {
        if env.is_null() || rgba_arr.is_null() || width <= 0 || height <= 0 {
            return;
        }
        let Some(expected) = (width as usize)
            .checked_mul(height as usize)
            .and_then(|p| p.checked_mul(4))
        else {
            return;
        };
        let table = *env;
        let get_len: extern "C" fn(JNIEnv, JObject) -> JInt =
            core::mem::transmute(*table.add(JNI_GET_ARRAY_LENGTH));
        let get_elems: extern "C" fn(JNIEnv, JObject, *mut JBoolean) -> *mut i8 =
            core::mem::transmute(*table.add(JNI_GET_BYTE_ARRAY_ELEMENTS));
        let rel_elems: extern "C" fn(JNIEnv, JObject, *mut i8, JInt) =
            core::mem::transmute(*table.add(JNI_RELEASE_BYTE_ARRAY_ELEMENTS));
        let len = get_len(env, rgba_arr);
        if len < 0 || (len as usize) < expected {
            return;
        }
        let ptr = get_elems(env, rgba_arr, core::ptr::null_mut());
        if ptr.is_null() {
            return;
        }
        let slice = core::slice::from_raw_parts(ptr as *const u8, expected);
        let vec = slice.to_vec();
        // JNI_ABORT (2): read-only borrow, no write-back copy.
        rel_elems(env, rgba_arr, ptr, 2);
        dl_host::set_wallpaper(dark != 0, width as u32, height as u32, vec);
    }
    #[cfg(feature = "legacy-wayland-bridge-compositor")]
    {
        let _ = (env, dark, width, height, rgba_arr);
    }
}

#[no_mangle]
pub unsafe extern "C" fn Java_dev_ubuntu_desktop_NativeBridge_nativeSetClipboard(
    env: JNIEnv,
    _cls: JObject,
    text_j: JString,
) {
    let text = jstring_to_string(env, text_j);
    #[cfg(feature = "dl-compositor")]
    {
        dl_host::set_clipboard(text);
        return;
    }
    #[cfg(feature = "legacy-wayland-bridge-compositor")]
    push_input(InputEvent::ClipboardSet { text });
}

#[no_mangle]
pub unsafe extern "C" fn Java_dev_ubuntu_desktop_NativeBridge_nativeTakeGuestClipboard(
    env: JNIEnv,
    _cls: JObject,
) -> JString {
    #[cfg(feature = "dl-compositor")]
    let text = dl_host::take_guest_clipboard();
    #[cfg(feature = "legacy-wayland-bridge-compositor")]
    let text = HOST.lock().ok().and_then(|guard| {
        guard.as_ref().and_then(|st| st.guest_clipboard.lock().ok().and_then(|mut c| c.take()))
    });
    match text {
        Some(s) => string_to_jstring(env, &s),
        None => string_to_jstring(env, ""),
    }
}

#[no_mangle]
pub unsafe extern "C" fn Java_dev_ubuntu_desktop_NativeBridge_nativeCommitText(
    env: JNIEnv,
    _cls: JObject,
    text_j: JString,
) {
    let text = jstring_to_string(env, text_j);
    #[cfg(feature = "dl-compositor")]
    {
        dl_host::commit_text(text);
        return;
    }
    #[cfg(feature = "legacy-wayland-bridge-compositor")]
    push_input(InputEvent::TextCommit { text });
}

/// Fast `< 2s` OverlayFS profile reset: wipes `upperDir` atomically and recreates it empty.
#[no_mangle]
pub unsafe extern "C" fn Java_dev_ubuntu_desktop_NativeBridge_nativeResetOverlay(
    env: JNIEnv,
    _cls: JObject,
    upper_dir_j: JString,
) -> JBoolean {
    let upper = jstring_to_string(env, upper_dir_j);
    if upper.is_empty() {
        return 0;
    }
    let path = Path::new(&upper);
    if !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir | Component::Prefix(_)))
    {
        return 0;
    }
    let Some(base) = path.file_name().and_then(|n| n.to_str()) else {
        return 0;
    };
    if base != "lower" && base != "upper" {
        return 0;
    }
    let Some(parent) = path.parent() else {
        return 0;
    };
    // Refuse filesystem roots and direct children of `/` (e.g. `/`, `/lower`, `/upper`).
    if parent.as_os_str().is_empty() || parent.parent().is_none() {
        return 0;
    }
    match fs::symlink_metadata(parent) {
        Ok(pmeta) => {
            if pmeta.file_type().is_symlink() || !pmeta.file_type().is_dir() {
                return 0;
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return 0,
    }
    // Strip any trailing slash so `symlink_metadata` inspects the leaf itself instead of following it.
    let clean_path = parent.join(base);
    let path_exists = match fs::symlink_metadata(&clean_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return 0;
            }
            true
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(_) => return 0,
    };
    let trash_path = parent.join(format!("{base}.reset-tmp"));
    match fs::symlink_metadata(&trash_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return 0;
            }
            if fs::remove_dir_all(&trash_path).is_err() {
                return 0;
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return 0,
    }
    let renamed = if path_exists {
        if fs::rename(&clean_path, &trash_path).is_err() {
            return 0;
        }
        true
    } else {
        false
    };
    if fs::create_dir_all(&clean_path).is_err() {
        if renamed {
            let _ = fs::rename(&trash_path, &clean_path);
        }
        return 0;
    }
    if renamed {
        // Reap old upper dir asynchronously so UI reset returns immediately (< 50 ms).
        thread::spawn(move || {
            let _ = fs::remove_dir_all(&trash_path);
        });
    }
    1
}

/// Pure-Rust in-process rootfs archive extractor (`.tar`, `.tar.gz`, `.tar.xz`).
/// Returns `""` on success, or an error message on failure. Avoids toybox `tar`
/// calling `execvp("xz")` which Android `untrusted_app_34` SELinux denies.
#[no_mangle]
pub unsafe extern "C" fn Java_dev_ubuntu_desktop_NativeBridge_nativeExtractRootfs(
    env: JNIEnv,
    _cls: JObject,
    archive_path_j: JString,
    dest_dir_j: JString,
    progress_path_j: JString,
) -> JString {
    let archive_path = jstring_to_string(env, archive_path_j);
    let dest_dir = jstring_to_string(env, dest_dir_j);
    let progress_path = jstring_to_string(env, progress_path_j);
    let progress = if progress_path.is_empty() {
        None
    } else {
        Some(Path::new(progress_path.as_str()))
    };
    match rootfs_extract::extract_rootfs_archive(
        Path::new(&archive_path),
        Path::new(&dest_dir),
        progress,
    ) {
        Ok(_) => string_to_jstring(env, ""),
        Err(err) => string_to_jstring(env, &err),
    }
}

#[no_mangle]
pub extern "C" fn Java_dev_ubuntu_desktop_NativeBridge_nativeGetFrameCount(
    _env: JNIEnv,
    _cls: JObject,
) -> i64 {
    #[cfg(feature = "dl-compositor")]
    return dl_host::frame_count();
    #[cfg(feature = "legacy-wayland-bridge-compositor")]
    if let Ok(guard) = HOST.lock() {
        if let Some(ref st) = *guard {
            if let Some(ref comp) = st.compositor {
                return comp.frames_committed() as i64;
            }
        }
    }
    #[cfg(feature = "legacy-wayland-bridge-compositor")]
    0
}

#[no_mangle]
pub extern "C" fn Java_dev_ubuntu_desktop_NativeBridge_nativeGetClientCount(
    _env: JNIEnv,
    _cls: JObject,
) -> i64 {
    #[cfg(feature = "dl-compositor")]
    return dl_host::client_count();
    #[cfg(feature = "legacy-wayland-bridge-compositor")]
    if let Ok(guard) = HOST.lock() {
        if let Some(ref st) = *guard {
            if let Some(ref comp) = st.compositor {
                return comp.clients_connected() as i64;
            }
        }
    }
    #[cfg(feature = "legacy-wayland-bridge-compositor")]
    0
}

#[no_mangle]
pub extern "C" fn Java_dev_ubuntu_desktop_NativeBridge_nativeGetA11yGeneration(
    _env: JNIEnv,
    _cls: JObject,
) -> i64 {
    #[cfg(feature = "dl-compositor")]
    return dl_host::a11y_generation();
    #[cfg(feature = "legacy-wayland-bridge-compositor")]
    0
}

#[no_mangle]
pub unsafe extern "C" fn Java_dev_ubuntu_desktop_NativeBridge_nativeGetA11yNodes(
    env: JNIEnv,
    _cls: JObject,
) -> JObject {
    #[cfg(feature = "dl-compositor")]
    {
        let json = dl_host::a11y_nodes_json();
        return string_to_jstring(env, &json);
    }
    #[cfg(feature = "legacy-wayland-bridge-compositor")]
    string_to_jstring(env, "{\"gen\":0,\"nodes\":[]}")
}

#[no_mangle]
pub unsafe extern "C" fn Java_dev_ubuntu_desktop_NativeBridge_nativePerformA11yAction(
    env: JNIEnv,
    _cls: JObject,
    node_id: i64,
    action: i32,
    text_j: JString,
) -> u8 {
    #[cfg(feature = "dl-compositor")]
    {
        let text = if text_j.is_null() {
            None
        } else {
            Some(jstring_to_string(env, text_j))
        };
        if node_id >= 0 && dl_host::perform_a11y_action(node_id as u64, action, text) {
            return 1;
        }
    }
    let _ = (env, node_id, action, text_j);
    0
}

#[no_mangle]
pub extern "C" fn Java_dev_ubuntu_desktop_NativeBridge_nativeVsyncNs(
    _env: JNIEnv,
    _cls: JObject,
    frame_time_ns: i64,
) {
    #[cfg(feature = "dl-compositor")]
    {
        dl_host::vsync_ns(frame_time_ns);
    }
    #[cfg(feature = "legacy-wayland-bridge-compositor")]
    let _ = frame_time_ns;
}

#[no_mangle]
pub unsafe extern "C" fn Java_dev_ubuntu_desktop_NativeBridge_nativeGetGpuDiagnostics(
    env: JNIEnv,
    _cls: JObject,
) -> JObject {
    #[cfg(feature = "dl-compositor")]
    {
        let json = dl_host::gpu_diagnostics_json();
        return string_to_jstring(env, &json);
    }
    #[cfg(feature = "legacy-wayland-bridge-compositor")]
    string_to_jstring(env, "{}")
}
