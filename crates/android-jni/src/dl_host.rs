//! Android host adapter for the standalone `dl-compositor` (`../dl-desktop/`).
//!
//! Enabled via `--features android-jni/dl-compositor`. Keeps `ANativeWindow`
//! ownership strictly ordered so `detach_native_window()` completes synchronously
//! on the compositor thread before `ANativeWindow_release()` runs.

use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use dl_compositor::{CompositorHandle, DlCompositorServer, HostCommand, HostEvent};
use dl_core::{
    AccentColor, DisplayCapabilities, DisplayPreset, DisplayScaleOverride, GraphicsCapabilities,
    InputCapabilities, Insets, IntegrationCapabilities, OutputInfo, PlatformCapabilities, Rotation,
    SystemCapabilities, ThemeMode, UiStyle,
};
#[cfg(test)]
use dl_core::Size;
use dl_shell::{AppearanceSnapshot, SessionClient};
use wayland_bridge::audio_bridge::run_audio_bridge;
use wayland_bridge::vaapi_bridge::run_vaapi_bridge;

use crate::{append_diag, AndroidGfxApi, JNIEnv, JObject};

struct RawWindowOwner {
    api: AndroidGfxApi,
    window: *mut c_void,
}

// SAFETY: `window` is released solely via `Drop` after `HostCommand::DetachNativeWindow`
// has been explicitly acknowledged (otherwise parked in `DL_LEAKED_WINDOWS`),
// guaranteeing no concurrent EGL/window access.
unsafe impl Send for RawWindowOwner {}

impl Drop for RawWindowOwner {
    fn drop(&mut self) {
        if !self.window.is_null() {
            (self.api.release_window)(self.window);
        }
    }
}

struct DlHostState {
    handle: CompositorHandle,
    active_window: Option<RawWindowOwner>,
    output: OutputInfo,
    phys_size: (u32, u32),
    resolution_preset: u8,
    scale_override: u8,
    guest_clipboard: Arc<Mutex<Option<String>>>,
    shared_a11y: Arc<Mutex<Vec<dl_shell::kit_view::ShellA11yNode>>>,
    shared_a11y_gen: Arc<AtomicU64>,
    gpu_diag_json: Arc<Mutex<String>>,
    frames: Arc<AtomicU64>,
    clients: Arc<AtomicU64>,
    sync_stop: Arc<AtomicBool>,
    start: Instant,
    log_path: String,
}

static DL_HOST: Mutex<Option<DlHostState>> = Mutex::new(None);
static DL_PENDING_WINDOW: Mutex<Option<RawWindowOwner>> = Mutex::new(None);
static DL_PENDING_SAFE_AREA: Mutex<(u32, u32, u32, u32)> = Mutex::new((0, 0, 0, 0));
static DL_PENDING_NOTCH: Mutex<Option<(u32, u32, u32, u32)>> = Mutex::new(None);
static DL_PENDING_WP_DARK: Mutex<Option<(u32, u32, Vec<u8>)>> = Mutex::new(None);
static DL_PENDING_WP_LIGHT: Mutex<Option<(u32, u32, Vec<u8>)>> = Mutex::new(None);
static DL_LEAKED_WINDOWS: Mutex<Vec<RawWindowOwner>> = Mutex::new(Vec::new());
static AUDIO_BRIDGE_RUNNING: AtomicBool = AtomicBool::new(false);
static VAAPI_BRIDGE_RUNNING: AtomicBool = AtomicBool::new(false);

fn ensure_aux_bridges(run_dir: &str, log_path: &str) -> bool {
    let aaudio_sock = PathBuf::from(format!("{run_dir}/aaudio.sock"));
    if AUDIO_BRIDGE_RUNNING
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
    {
        // Only removing stale socket on first/respawn transition when no in-process bridge runs.
        let _ = std::fs::remove_file(&aaudio_sock);
        let a_dir = run_dir.to_owned();
        let a_log = log_path.to_owned();
        thread::spawn(move || {
            if let Err(err) = run_audio_bridge(&a_dir) {
                append_diag(Some(&a_log), &format!("dl.ERROR audio_bridge exited: {err}"));
            }
            AUDIO_BRIDGE_RUNNING.store(false, Ordering::Release);
        });
    }
    if VAAPI_BRIDGE_RUNNING
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
    {
        let v_dir = run_dir.to_owned();
        let v_log = log_path.to_owned();
        thread::spawn(move || {
            if let Err(err) = run_vaapi_bridge(&v_dir) {
                append_diag(Some(&v_log), &format!("dl.ERROR vaapi_bridge exited: {err}"));
            }
            VAAPI_BRIDGE_RUNNING.store(false, Ordering::Release);
        });
    }

    // Wait briefly for `run_audio_bridge` to bind `aaudio.sock` (or exit on error) before
    // advertising `caps.system.audio` to the compositor.
    let deadline = Instant::now() + Duration::from_millis(250);
    while Instant::now() < deadline {
        if aaudio_sock.exists() && AUDIO_BRIDGE_RUNNING.load(Ordering::Acquire) {
            return true;
        }
        if !AUDIO_BRIDGE_RUNNING.load(Ordering::Acquire) {
            return false;
        }
        thread::sleep(Duration::from_millis(5));
    }
    aaudio_sock.exists() && AUDIO_BRIDGE_RUNNING.load(Ordering::Acquire)
}

fn detach_native_window_ack(handle: &CompositorHandle) -> Result<(), &'static str> {
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    handle
        .send(HostCommand::DetachNativeWindow { ack: tx })
        .map_err(|_| "compositor command channel closed before detach ack")?;
    match rx.recv_timeout(Duration::from_secs(2)) {
        Ok(()) => Ok(()),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            Err("detach_native_window timed out after 2s")
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            Err("detach_native_window ack channel disconnected without ack")
        }
    }
}

fn park_leaked_window(owner: RawWindowOwner, log_path: Option<&str>, reason: &str) {
    let ptr = owner.window as usize;
    append_diag(
        log_path,
        &format!("dl.ERROR ANativeWindow leak-parked ptr=0x{ptr:x} to prevent UAF: {reason}"),
    );
    eprintln!(
        "dl_host: ERROR ANativeWindow 0x{ptr:x} parked without release to prevent UAF: {reason}"
    );
    DL_LEAKED_WINDOWS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(owner);
}

fn elapsed_ms(start: Instant) -> u32 {
    start.elapsed().as_millis() as u32
}

#[repr(C)]
struct Tm {
    tm_sec: i32,
    tm_min: i32,
    tm_hour: i32,
    tm_mday: i32,
    tm_mon: i32,
    tm_year: i32,
    tm_wday: i32,
    tm_yday: i32,
    tm_isdst: i32,
    tm_gmtoff: isize,
    tm_zone: *const core::ffi::c_char,
}

extern "C" {
    fn time(tloc: *mut i64) -> i64;
    fn localtime_r(timep: *const i64, result: *mut Tm) -> *mut Tm;
}

fn format_local_clock_and_date() -> (String, String) {
    const WDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    // SAFETY: `time` and `localtime_r` write only to valid stack structs.
    unsafe {
        let now = time(core::ptr::null_mut());
        let mut tm = core::mem::zeroed::<Tm>();
        if !localtime_r(&now, &mut tm).is_null() {
            let clock = format!("{:02}:{:02}", tm.tm_hour.rem_euclid(24), tm.tm_min.rem_euclid(60));
            let wd = WDAYS[tm.tm_wday.rem_euclid(7) as usize];
            let mo = MONTHS[tm.tm_mon.rem_euclid(12) as usize];
            let date = format!("{wd}, {mo} {}", tm.tm_mday.max(1));
            return (clock, date);
        }
        let secs = now.max(0) as u64;
        (format!("{:02}:{:02}", (secs / 3600) % 24, (secs / 60) % 60), String::new())
    }
}

#[cfg(test)]
fn compute_output_geometry_for_preset(phys_w: u32, phys_h: u32, preset: u8) -> (Size, u32) {
    DisplayPreset::from_id(preset).output_geometry(phys_w, phys_h)
}

#[cfg(test)]
fn compute_output_geometry(phys_w: u32, phys_h: u32) -> (Size, u32) {
    compute_output_geometry_for_preset(phys_w, phys_h, DisplayPreset::Standard720.id())
}

fn phys_insets_to_logical(phys: (u32, u32, u32, u32), scale_120: u32) -> Insets {
    let inv = 120.0 / scale_120.max(60) as f32;
    let (l, t, r, b) = phys;
    Insets::new(
        (t as f32 * inv).round() as u32,
        (r as f32 * inv).round() as u32,
        (b as f32 * inv).round() as u32,
        (l as f32 * inv).round() as u32,
    )
}

fn phys_notch_to_logical(phys: Option<(u32, u32, u32, u32)>, scale_120: u32) -> Option<dl_core::Rect> {
    let (l, t, r, b) = phys?;
    if r <= l || b <= t {
        return None;
    }
    let inv = 120.0 / scale_120.max(60) as f32;
    let x = (l as f32 * inv).floor() as i32;
    let y = (t as f32 * inv).floor() as i32;
    let right = (r as f32 * inv).ceil() as i32;
    let bottom = (b as f32 * inv).ceil() as i32;
    Some(dl_core::Rect::new(x, y, (right - x).max(1) as u32, (bottom - y).max(1) as u32))
}

fn probe_android_host_capabilities(run_dir: &str) -> PlatformCapabilities {
    let has_audio_bridge = std::path::Path::new(&format!("{run_dir}/aaudio.sock")).exists();
    let has_network = std::fs::read_to_string("/proc/net/dev")
        .map(|s| {
            s.lines().skip(2).any(|l| {
                l.split_once(':')
                    .map(|(iface, _)| {
                        let i = iface.trim();
                        !i.is_empty() && i != "lo"
                    })
                    .unwrap_or(false)
            })
        })
        .unwrap_or(false);
    let has_battery = std::fs::read_dir("/sys/class/power_supply")
        .map(|rd| {
            rd.flatten().any(|e| {
                std::fs::read_to_string(e.path().join("type"))
                    .map(|t| t.trim().eq_ignore_ascii_case("Battery"))
                    .unwrap_or(false)
            })
        })
        .unwrap_or(false);
    let has_multiple_displays = std::fs::read_to_string(format!("{run_dir}/display-count.txt"))
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .map(|n| n >= 2)
        .unwrap_or(false);

    // Graphics flags start false and are promoted solely by `AndroidEglPresenter`
    // after live EGL context initialization and extension negotiation succeed.
    PlatformCapabilities {
        graphics: GraphicsCapabilities {
            hardware_acceleration: false,
            dmabuf_import: false,
            explicit_sync: false,
            blur_supported: false,
        },
        display: DisplayCapabilities {
            rotation: true,
            multiple_outputs: has_multiple_displays,
            refresh_rate_control: true,
            safe_area_insets: true,
        },
        input: InputCapabilities {
            touch: true,
            pointer: true,
            keyboard: true,
            stylus: false,
        },
        system: SystemCapabilities {
            audio: has_audio_bridge,
            networking: has_network,
            battery: has_battery,
            notifications: false,
        },
        integration: IntegrationCapabilities {
            clipboard: true,
            ime: true,
            file_portal: false,
        },
    }
}

pub fn start(run_dir: &str, width: u32, height: u32, refresh_hz: u32) -> bool {
    let phys_safe = *DL_PENDING_SAFE_AREA.lock().unwrap_or_else(|e| e.into_inner());
    let (sl, st, sr, sb) = phys_safe;
    let output = DisplayPreset::Standard720.output_info(
        1,
        width,
        height,
        DisplayScaleOverride::Auto,
        refresh_hz.max(30) * 1000,
        Rotation::Normal,
        Insets::new(st, sr, sb, sl),
    );
    let scale_120 = output.scale_120;
    let log_path = format!("{run_dir}/wayland.log");
    let audio_ready = ensure_aux_bridges(run_dir, &log_path);
    let mut caps = probe_android_host_capabilities(run_dir);
    caps.system.audio = audio_ready;

    let frames = Arc::new(AtomicU64::new(0));
    let clients = Arc::new(AtomicU64::new(0));
    let guest_clipboard = Arc::new(Mutex::new(None));
    let gpu_diag_json = Arc::new(Mutex::new(String::from("{}")));

    let ev_frames = Arc::clone(&frames);
    let ev_clients = Arc::clone(&clients);
    let ev_clip = Arc::clone(&guest_clipboard);
    let ev_diag = Arc::clone(&gpu_diag_json);
    let ev_log = log_path.clone();
    let ev_sock = PathBuf::from(format!("{run_dir}/dl-launcher.sock"));
    let on_event = Arc::new(move |ev: HostEvent| match ev {
        HostEvent::ClientConnected { total } => {
            ev_clients.store(total, Ordering::Relaxed);
            append_diag(Some(&ev_log), &format!("dl.client connected total={total}"));
        }
        HostEvent::WindowMapped(w) => {
            append_diag(
                Some(&ev_log),
                &format!("dl.window mapped id={} {}x{} @({},{})", w.id.0, w.geometry.width, w.geometry.height, w.geometry.x, w.geometry.y),
            );
        }
        HostEvent::WindowClosed(id) => {
            append_diag(Some(&ev_log), &format!("dl.window closed id={}", id.0));
        }
        HostEvent::ClipboardUpdated(text) => {
            if let Ok(mut slot) = ev_clip.lock() {
                *slot = Some(text);
            }
        }
        HostEvent::LaunchAppRequested { desktop_id } => {
            let sock = ev_sock.clone();
            let log = ev_log.clone();
            thread::spawn(move || {
                let res = SessionClient::new(sock).launch_app(&desktop_id, Vec::new());
                if let Err(err) = res {
                    append_diag(Some(&log), &format!("dl.ERROR launch {desktop_id}: {err}"));
                }
            });
        }
        HostEvent::PowerRequested(action) => {
            let sock = ev_sock.clone();
            let log = ev_log.clone();
            thread::spawn(move || {
                let res = SessionClient::new(sock).request_power(action);
                if let Err(err) = res {
                    append_diag(Some(&log), &format!("dl.ERROR power {action:?}: {err}"));
                }
            });
        }
        HostEvent::FrameCommitted { count } => {
            ev_frames.store(count, Ordering::Relaxed);
        }
        HostEvent::GpuCapsReported {
            dmabuf_import,
            dmabuf_modifiers,
            external_gpu_interop,
            explicit_sync,
            format_count,
        } => {
            let path_class = if external_gpu_interop || dmabuf_import {
                "gpu-import-available(wl_shm-for-glibc-2d)"
            } else {
                "cpu-copy-shm-only"
            };
            append_diag(
                Some(&ev_log),
                &format!(
                    "dl.gpu dmabuf_import={dmabuf_import} modifiers={dmabuf_modifiers} ahb_interop={external_gpu_interop} explicit_sync={explicit_sync} formats={format_count} path_class={path_class}"
                ),
            );
        }
        HostEvent::GpuDiagnosticsUpdated(json) => {
            if let Ok(mut slot) = ev_diag.lock() {
                *slot = json;
            }
        }
        HostEvent::Error(err) => {
            append_diag(Some(&ev_log), &format!("dl.ERROR {err}"));
        }
        HostEvent::Stopped => {
            append_diag(Some(&ev_log), "dl.compositor stopped");
        }
        HostEvent::WindowUpdated(_) => {}
    });

    let server = match DlCompositorServer::new(run_dir, "wayland-0", output, caps, Some(on_event)) {
        Ok(s) => s
            .with_presenter_factory(dl_platform_android::android_presenter_factory())
            .with_aux_hook(dl_platform_android::make_ahb_aux_hook()),
        Err(err) => {
            append_diag(Some(&log_path), &format!("dl.ERROR init failed: {err}"));
            return false;
        }
    };
    let handle = server.handle();
    let shared_a11y = server.shell_a11y_handle();
    let shared_a11y_gen = server.shell_a11y_gen_handle();

    let run_log = log_path.clone();
    thread::spawn(move || {
        // Workspace compiles with `panic = "abort"` (for `#![no_std]` shim-core), so
        // `catch_unwind` is unreachable here; run directly without a misleading catch.
        if let Err(err) = server.run() {
            append_diag(Some(&run_log), &format!("dl.ERROR loop exited: {err}"));
        }
    });

    let sync_stop = Arc::new(AtomicBool::new(false));
    let sync_flag = Arc::clone(&sync_stop);
    let sync_handle = handle.clone();
    if let Some((w, h, rgba)) = DL_PENDING_WP_DARK.lock().unwrap_or_else(|e| e.into_inner()).clone() {
        let _ = handle.send(HostCommand::SetWallpaper { dark: true, width: w, height: h, rgba });
    }
    if let Some((w, h, rgba)) = DL_PENDING_WP_LIGHT.lock().unwrap_or_else(|e| e.into_inner()).clone() {
        let _ = handle.send(HostCommand::SetWallpaper { dark: false, width: w, height: h, rgba });
    }
    let init_notch = phys_notch_to_logical(*DL_PENDING_NOTCH.lock().unwrap_or_else(|e| e.into_inner()), scale_120);
    let _ = handle.send(HostCommand::SetNotchRect(init_notch));
    let sync_sock = PathBuf::from(format!("{run_dir}/dl-launcher.sock"));
    let sync_log = log_path.clone();
    thread::spawn(move || {
        let mut last_apps = None;
        let mut ticks_since_apps: u32 = 10;
        let mut last_clock = String::new();
        let mut last_date = String::new();
        let mut last_appearance: Option<AppearanceSnapshot> = None;
        while !sync_flag.load(Ordering::Acquire) {
            let (clock, date) = format_local_clock_and_date();
            if clock != last_clock {
                last_clock = clock.clone();
                let _ = sync_handle.send(HostCommand::SetClock(clock));
            }
            if !date.is_empty() && date != last_date {
                last_date = date.clone();
                let _ = sync_handle.send(HostCommand::SetDate(date));
            }
            if sync_sock.exists() {
                ticks_since_apps = ticks_since_apps.saturating_add(1);
                if last_apps.is_none() || ticks_since_apps >= 10 {
                    ticks_since_apps = 0;
                    match SessionClient::new(&sync_sock).list_apps() {
                        Ok(apps) => {
                            if last_apps.as_ref() != Some(&apps) {
                                let count = apps.len();
                                let _ = sync_handle.send(HostCommand::SetApps(apps.clone()));
                                append_diag(Some(&sync_log), &format!("dl.apps synced count={count}"));
                                last_apps = Some(apps);
                            }
                        }
                        Err(err) => {
                            append_diag(Some(&sync_log), &format!("dl.WARN list_apps: {err}"));
                        }
                    }
                }
            } else {
                last_apps = None;
                ticks_since_apps = 10;
                last_appearance = None;
            }
            if sync_sock.exists() {
                if let Ok(app) = SessionClient::new(&sync_sock).get_appearance() {
                    if last_appearance != Some(app) {
                        let _ = sync_handle.send(HostCommand::SetThemeMode(if app.theme_dark {
                            ThemeMode::Dark
                        } else {
                            ThemeMode::Light
                        }));
                        let _ = sync_handle.send(HostCommand::SetAccentColor(AccentColor::from_id(app.accent)));
                        let _ = sync_handle.send(HostCommand::SetUiStyle(if app.ui_style_mobile {
                            UiStyle::Mobile
                        } else {
                            UiStyle::Desktop
                        }));
                        let _ = sync_handle.send(HostCommand::SetBlurEnabled(app.blur_enabled));
                        let _ = sync_handle.send(HostCommand::SetGlassOpacity(app.glass_opacity_pct));
                        let _ = sync_handle.send(HostCommand::SetWallpaperVariant(app.wallpaper_id));
                        let _ = sync_handle.send(HostCommand::SetReducedMotion(app.reduced_motion));
                        let _ = sync_handle.send(HostCommand::SetHighContrast(app.high_contrast));
                        let preset = app.resolution_preset.min(DisplayPreset::MAX_ID);
                        let scale_ov = app.scale_override.min(DisplayScaleOverride::MAX_ID);
                        set_display_profile(preset, scale_ov);
                        append_diag(
                            Some(&sync_log),
                            &format!(
                                "dl.appearance ui_style={} theme={} accent={} blur={} opacity={} wp={} res_preset={} scale_ov={}",
                                if app.ui_style_mobile { "mobile" } else { "desktop" },
                                if app.theme_dark { "dark" } else { "light" },
                                AccentColor::from_id(app.accent).as_str(),
                                app.blur_enabled,
                                app.glass_opacity_pct,
                                app.wallpaper_id,
                                preset,
                                scale_ov
                            ),
                        );
                        last_appearance = Some(app);
                    }
                }
            }
            thread::sleep(Duration::from_secs(1));
        }
    });

    // Hold `DL_HOST` lock across taking `DL_PENDING_WINDOW` and installing host state so a
    // concurrent `attach_surface()` cannot orphan a surface in the gap (lock order: DL_HOST -> DL_PENDING_WINDOW).
    let mut host_guard = DL_HOST.lock().unwrap_or_else(|e| e.into_inner());
    let pending = DL_PENDING_WINDOW.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(ref owner) = pending {
        // SAFETY: `owner` stays stored inside `DlHostState.active_window` until detached.
        match unsafe { handle.attach_native_window(owner.window) } {
            Ok(()) => append_diag(Some(&log_path), "dl.start surface_attached=true"),
            Err(err) => {
                append_diag(Some(&log_path), &format!("dl.ERROR start attach_surface: {err}"));
            }
        }
    } else {
        append_diag(Some(&log_path), "dl.start surface_attached=false");
    }
    *host_guard = Some(DlHostState {
        handle,
        active_window: pending,
        output,
        phys_size: (width.max(320), height.max(240)),
        resolution_preset: 0,
        scale_override: 0,
        guest_clipboard,
        shared_a11y,
        shared_a11y_gen,
        gpu_diag_json,
        frames,
        clients,
        sync_stop,
        start: Instant::now(),
        log_path,
    });
    true
}

pub fn stop() {
    let old = DL_HOST.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(mut st) = old {
        st.sync_stop.store(true, Ordering::Release);
        // Detach EGLSurface synchronously before shutdown or transferring ownership.
        let detach_res = detach_native_window_ack(&st.handle);
        st.handle.shutdown();
        if let Some(owner) = st.active_window.take() {
            match detach_res {
                Ok(()) => {
                    *DL_PENDING_WINDOW.lock().unwrap_or_else(|e| e.into_inner()) = Some(owner);
                }
                Err(reason) => {
                    park_leaked_window(owner, Some(&st.log_path), reason);
                }
            }
        }
    }
}

pub unsafe fn attach_surface(env: JNIEnv, surface: JObject) {
    let Some(api) = AndroidGfxApi::load() else { return };
    let window = (api.from_surface)(env, surface);
    if window.is_null() {
        return;
    }
    let owner = RawWindowOwner { api, window };
    let mut guard = DL_HOST.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(ref mut st) = *guard {
        if let Some(prev) = st.active_window.take() {
            if let Err(reason) = detach_native_window_ack(&st.handle) {
                park_leaked_window(prev, Some(&st.log_path), reason);
                park_leaked_window(owner, Some(&st.log_path), "previous detach timed out");
                return;
            }
            drop(prev);
        }
        let res = st.handle.attach_native_window(owner.window);
        if let Err(err) = res {
            append_diag(Some(&st.log_path), &format!("dl.ERROR attach_surface: {err}"));
        } else {
            append_diag(Some(&st.log_path), "dl.surface attached");
        }
        st.active_window = Some(owner);
    } else {
        *DL_PENDING_WINDOW.lock().unwrap_or_else(|e| e.into_inner()) = Some(owner);
    }
}

pub fn detach_surface() {
    let mut guard = DL_HOST.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(ref mut st) = *guard {
        let detach_res = detach_native_window_ack(&st.handle);
        if let Some(owner) = st.active_window.take() {
            match detach_res {
                Ok(()) => {
                    drop(owner);
                    append_diag(Some(&st.log_path), "dl.surface detached");
                }
                Err(reason) => {
                    park_leaked_window(owner, Some(&st.log_path), reason);
                }
            }
        } else if let Err(reason) = detach_res {
            append_diag(
                Some(&st.log_path),
                &format!("dl.ERROR detach_surface without active_window: {reason}"),
            );
        } else {
            append_diag(Some(&st.log_path), "dl.surface detached");
        }
    }
    *DL_PENDING_WINDOW.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

pub fn update_output(width: u32, height: u32, refresh_hz: u32) {
    if let Ok(mut guard) = DL_HOST.lock() {
        if let Some(ref mut st) = *guard {
            st.phys_size = (width.max(320), height.max(240));
            let (sl, top, sr, sb) = *DL_PENDING_SAFE_AREA.lock().unwrap_or_else(|e| e.into_inner());
            let next = DisplayPreset::from_id(st.resolution_preset).output_info(
                st.output.id,
                st.phys_size.0,
                st.phys_size.1,
                DisplayScaleOverride::from_id(st.scale_override),
                refresh_hz.max(30) * 1000,
                st.output.rotation,
                Insets::new(top, sr, sb, sl),
            );
            st.output = next;
            let _ = st.handle.send(HostCommand::SetTargetShortEdge(
                DisplayPreset::from_id(st.resolution_preset).target_short_edge(),
            ));
            let _ = st.handle.send(HostCommand::UpdateOutput {
                physical_size: next.physical_size,
                size: next.logical_size,
                scale_120: next.scale_120,
                refresh_mhz: next.refresh_mhz,
                rotation: next.rotation,
                safe_area: next.safe_area,
            });
            let notch = phys_notch_to_logical(*DL_PENDING_NOTCH.lock().unwrap_or_else(|e| e.into_inner()), next.scale_120);
            let _ = st.handle.send(HostCommand::SetNotchRect(notch));
            append_diag(
                Some(&st.log_path),
                &format!(
                    "dl.output phys={}x{} logical={}x{} scale_120={} preset={} scale_ov={}",
                    next.physical_size.width, next.physical_size.height, next.logical_size.width, next.logical_size.height, next.scale_120, st.resolution_preset, st.scale_override
                ),
            );
        }
    }
}

pub fn set_display_profile(preset: u8, scale_override: u8) {
    let preset = preset.min(DisplayPreset::MAX_ID);
    let scale_override = scale_override.min(DisplayScaleOverride::MAX_ID);
    if let Ok(mut guard) = DL_HOST.lock() {
        if let Some(ref mut st) = *guard {
            if st.resolution_preset == preset && st.scale_override == scale_override {
                return;
            }
            st.resolution_preset = preset;
            st.scale_override = scale_override;
            let (sl, top, sr, sb) = *DL_PENDING_SAFE_AREA.lock().unwrap_or_else(|e| e.into_inner());
            let next = DisplayPreset::from_id(preset).output_info(
                st.output.id,
                st.phys_size.0,
                st.phys_size.1,
                DisplayScaleOverride::from_id(scale_override),
                st.output.refresh_mhz,
                st.output.rotation,
                Insets::new(top, sr, sb, sl),
            );
            st.output = next;
            let _ = st.handle.send(HostCommand::SetDisplayProfile { preset, scale_override });
            let _ = st.handle.send(HostCommand::UpdateOutput {
                physical_size: next.physical_size,
                size: next.logical_size,
                scale_120: next.scale_120,
                refresh_mhz: next.refresh_mhz,
                rotation: next.rotation,
                safe_area: next.safe_area,
            });
            let notch = phys_notch_to_logical(*DL_PENDING_NOTCH.lock().unwrap_or_else(|e| e.into_inner()), next.scale_120);
            let _ = st.handle.send(HostCommand::SetNotchRect(notch));
            append_diag(
                Some(&st.log_path),
                &format!(
                    "dl.output preset={preset} scale_ov={scale_override} phys={}x{} logical={}x{} scale_120={}",
                    next.physical_size.width, next.physical_size.height, next.logical_size.width, next.logical_size.height, next.scale_120
                ),
            );
        }
    }
}

pub fn set_notch(left: u32, top: u32, right: u32, bottom: u32) {
    let val = (right > left && bottom > top).then_some((left, top, right, bottom));
    *DL_PENDING_NOTCH.lock().unwrap_or_else(|e| e.into_inner()) = val;
    if let Ok(guard) = DL_HOST.lock() {
        if let Some(ref st) = *guard {
            let notch = phys_notch_to_logical(val, st.output.scale_120);
            let _ = st.handle.send(HostCommand::SetNotchRect(notch));
        }
    }
}

pub fn set_safe_area(left: u32, top: u32, right: u32, bottom: u32) {
    *DL_PENDING_SAFE_AREA.lock().unwrap_or_else(|e| e.into_inner()) = (left, top, right, bottom);
    if let Ok(mut guard) = DL_HOST.lock() {
        if let Some(ref mut st) = *guard {
            let safe = phys_insets_to_logical((left, top, right, bottom), st.output.scale_120);
            if st.output.safe_area != safe {
                st.output.safe_area = safe;
                let _ = st.handle.send(HostCommand::UpdateOutput {
                    physical_size: st.output.physical_size,
                    size: st.output.logical_size,
                    scale_120: st.output.scale_120,
                    refresh_mhz: st.output.refresh_mhz,
                    rotation: st.output.rotation,
                    safe_area: st.output.safe_area,
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn responsive_720_baseline_and_distinct_presets_match_all_ratios() {
        let cases = [
            (3168, 1440, Size::new(1584, 720), 240),
            (2376, 1080, Size::new(1584, 720), 180),
            (1584, 720, Size::new(1584, 720), 120),
            (1440, 3168, Size::new(720, 1584), 240),
            (1080, 2376, Size::new(720, 1584), 180),
            (720, 1584, Size::new(720, 1584), 120),
            (1920, 1080, Size::new(1280, 720), 180),
            (2560, 1440, Size::new(1280, 720), 240),
            (2048, 1536, Size::new(960, 720), 256),
            (1800, 1800, Size::new(720, 720), 300),
            (3440, 1440, Size::new(1720, 720), 240),
        ];
        for (pw, ph, exp_size, exp_scale) in cases {
            let (sz, sc) = compute_output_geometry(pw, ph);
            assert_eq!((sz, sc), (exp_size, exp_scale), "{pw}x{ph}");
        }
        // Real distinct preset progression on 1440x3168 (not constant).
        assert_eq!(compute_output_geometry_for_preset(1440, 3168, DisplayPreset::Compact540.id()), (Size::new(540, 1188), 320));
        assert_eq!(compute_output_geometry_for_preset(1440, 3168, DisplayPreset::Fhd1080.id()), (Size::new(1080, 2376), 160));
        assert_eq!(compute_output_geometry_for_preset(1440, 3168, DisplayPreset::Res2K.id()), (Size::new(1440, 3168), 120));
        assert_eq!(compute_output_geometry_for_preset(1440, 3168, DisplayPreset::Res4K.id()), (Size::new(2160, 4752), 80));
        assert_eq!(compute_output_geometry_for_preset(1440, 3168, DisplayPreset::Native.id()), (Size::new(1440, 3168), 120));

        assert_eq!(phys_insets_to_logical((150, 0, 100, 0), 240), Insets::new(0, 50, 0, 75));
        let (lsz, sc) = compute_output_geometry(1440, 3168);
        let inv = 120.0 / sc as f64;
        assert_eq!((720.0 * inv, 3080.0 * inv), (360.0, 1540.0));
        assert!(3080.0 * inv < lsz.height as f64);
    }
}

pub fn vsync(frame_time_ms: u32) {
    if let Ok(guard) = DL_HOST.lock() {
        if let Some(ref st) = *guard {
            st.handle.notify_vsync(frame_time_ms);
        }
    }
}

pub fn vsync_ns(frame_time_ns: i64) {
    if let Ok(guard) = DL_HOST.lock() {
        if let Some(ref st) = *guard {
            st.handle.notify_vsync_ns(frame_time_ns);
        }
    }
}

pub fn gpu_diagnostics_json() -> String {
    DL_HOST
        .lock()
        .ok()
        .and_then(|g| g.as_ref().and_then(|st| st.gpu_diag_json.lock().ok().map(|s| s.clone())))
        .unwrap_or_else(|| "{}".to_string())
}

pub fn pointer_motion(x: f64, y: f64) {
    if let Ok(guard) = DL_HOST.lock() {
        if let Some(ref st) = *guard {
            let inv = 120.0 / st.output.scale_120.max(60) as f64;
            let _ = st.handle.send(HostCommand::PointerMotion {
                x: x * inv,
                y: y * inv,
                time_ms: elapsed_ms(st.start),
            });
        }
    }
}

pub fn pointer_button(button: u32, pressed: bool) {
    if let Ok(guard) = DL_HOST.lock() {
        if let Some(ref st) = *guard {
            let _ = st.handle.send(HostCommand::PointerButton { button, pressed, time_ms: elapsed_ms(st.start) });
        }
    }
}

pub fn pointer_axis(vertical: f64, horizontal: f64, discrete_v: i32, discrete_h: i32) {
    if let Ok(guard) = DL_HOST.lock() {
        if let Some(ref st) = *guard {
            let _ = st.handle.send(HostCommand::PointerAxis {
                horizontal,
                vertical,
                discrete_h,
                discrete_v,
                time_ms: elapsed_ms(st.start),
            });
        }
    }
}

pub fn pointer_axis_stop(vertical: bool, horizontal: bool) {
    if let Ok(guard) = DL_HOST.lock() {
        if let Some(ref st) = *guard {
            let _ = st.handle.send(HostCommand::PointerAxisStop {
                horizontal,
                vertical,
                time_ms: elapsed_ms(st.start),
            });
        }
    }
}

pub fn key(keycode: u32, pressed: bool) {
    if let Ok(guard) = DL_HOST.lock() {
        if let Some(ref st) = *guard {
            let _ = st.handle.send(HostCommand::Key { evdev_keycode: keycode, pressed, time_ms: elapsed_ms(st.start) });
        }
    }
}

pub fn touch(id: i32, action: i32, x: f64, y: f64) {
    static TOUCH_LOG_COUNT: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
    if let Ok(guard) = DL_HOST.lock() {
        if let Some(ref st) = *guard {
            let time_ms = elapsed_ms(st.start);
            let inv = 120.0 / st.output.scale_120.max(60) as f64;
            let lx = x * inv;
            let ly = y * inv;
            if action == 0 && TOUCH_LOG_COUNT.fetch_add(1, Ordering::Relaxed) < 5 {
                append_diag(
                    Some(&st.log_path),
                    &format!(
                        "dl.touch down slot={id} raw=({x:.0},{y:.0}) logical=({lx:.0},{ly:.0}) scale_120={}",
                        st.output.scale_120
                    ),
                );
            }
            let cmd = match action {
                0 => HostCommand::TouchDown { slot: id, x: lx, y: ly, time_ms },
                1 => HostCommand::TouchUp { slot: id, time_ms },
                3 => HostCommand::TouchCancel,
                _ => HostCommand::TouchMotion { slot: id, x: lx, y: ly, time_ms },
            };
            let _ = st.handle.send(cmd);
        }
    }
}

pub fn commit_text(text: String) {
    if let Ok(guard) = DL_HOST.lock() {
        if let Some(ref st) = *guard {
            let _ = st.handle.send(HostCommand::TextCommit { text });
        }
    }
}

pub fn set_clipboard(text: String) {
    if let Ok(guard) = DL_HOST.lock() {
        if let Some(ref st) = *guard {
            let _ = st.handle.send(HostCommand::SetClipboard { text });
        }
    }
}

pub fn set_wallpaper(dark: bool, width: u32, height: u32, rgba: Vec<u8>) {
    let slot = if dark { &DL_PENDING_WP_DARK } else { &DL_PENDING_WP_LIGHT };
    *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some((width, height, rgba.clone()));
    if let Ok(guard) = DL_HOST.lock() {
        if let Some(ref st) = *guard {
            let _ = st.handle.send(HostCommand::SetWallpaper { dark, width, height, rgba });
        }
    }
}

pub fn take_guest_clipboard() -> Option<String> {
    DL_HOST.lock().ok().and_then(|g| {
        g.as_ref().and_then(|st| st.guest_clipboard.lock().ok().and_then(|mut c| c.take()))
    })
}

pub fn frame_count() -> i64 {
    DL_HOST.lock().ok().and_then(|g| g.as_ref().map(|st| st.frames.load(Ordering::Relaxed) as i64)).unwrap_or(0)
}

pub fn client_count() -> i64 {
    DL_HOST.lock().ok().and_then(|g| g.as_ref().map(|st| st.clients.load(Ordering::Relaxed) as i64)).unwrap_or(0)
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {}
            c => out.push(c),
        }
    }
    out
}

/// Returns the O(1) atomic generation counter of the live DLKit shell
/// accessibility tree so Android TalkBack skips unchanged snapshots.
pub fn a11y_generation() -> i64 {
    DL_HOST
        .lock()
        .ok()
        .and_then(|g| g.as_ref().map(|st| st.shared_a11y_gen.load(Ordering::Relaxed) as i64))
        .unwrap_or(0)
}

/// Serializes live hierarchical DLKit shell `ShellA11yNode`s into JSON scaled
/// to Android display pixels for `AccessibilityNodeProvider` / TalkBack.
pub fn a11y_nodes_json() -> String {
    let Ok(guard) = DL_HOST.lock() else {
        return "{\"gen\":0,\"nodes\":[]}".into();
    };
    let Some(ref st) = *guard else {
        return "{\"gen\":0,\"nodes\":[]}".into();
    };
    let gen = st.shared_a11y_gen.load(Ordering::Relaxed);
    let scale = st.output.scale_120.max(60) as f32 / 120.0;
    let Ok(nodes) = st.shared_a11y.lock() else {
        return format!("{{\"gen\":{gen},\"nodes\":[]}}");
    };
    let mut out = format!("{{\"gen\":{gen},\"nodes\":[");
    for (i, n) in nodes.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let px = (n.bounds.x as f32 * scale).round() as i32;
        let py = (n.bounds.y as f32 * scale).round() as i32;
        let pw = (n.bounds.width as f32 * scale).round() as u32;
        let ph = (n.bounds.height as f32 * scale).round() as u32;
        let parent = match n.parent_id {
            Some(pid) => pid.to_string(),
            None => "null".into(),
        };
        let mut children = String::from("[");
        for (ci, cid) in n.child_ids.iter().enumerate() {
            if ci > 0 {
                children.push(',');
            }
            children.push_str(&cid.to_string());
        }
        children.push(']');
        let checked = match n.checked {
            Some(true) => "true",
            Some(false) => "false",
            None => "null",
        };
        let desc = n.description.as_deref().unwrap_or("");
        let value = n.value_text.as_deref().unwrap_or("");
        let actionable = n.command.is_some() && !n.disabled;
        out.push_str(&format!(
            "{{\"id\":{},\"parent\":{parent},\"children\":{children},\"role\":\"{}\",\"label\":\"{}\",\"desc\":\"{}\",\"value\":\"{}\",\"x\":{px},\"y\":{py},\"w\":{pw},\"h\":{ph},\"focused\":{},\"disabled\":{},\"checked\":{checked},\"editable\":{},\"scrollable\":{},\"actionable\":{actionable}}}",
            n.id,
            json_escape(&n.role),
            json_escape(&n.label),
            json_escape(desc),
            json_escape(value),
            n.focused,
            n.disabled,
            n.editable,
            n.scrollable,
        ));
    }
    out.push_str("]}");
    out
}

/// Routes a TalkBack accessibility action (`ACTION_CLICK`, `ACTION_LONG_CLICK`,
/// `ACTION_SET_TEXT`, `ACTION_SCROLL_*`) directly to the DLKit shell compositor.
pub fn perform_a11y_action(node_id: u64, action: i32, text: Option<String>) -> bool {
    let Ok(guard) = DL_HOST.lock() else { return false };
    let Some(ref st) = *guard else { return false };
    st.handle
        .send(HostCommand::PerformShellA11yAction { node_id, action, text })
        .is_ok()
}

#[cfg(test)]
mod cap_tests {
    use super::*;

    #[test]
    fn android_probe_does_not_hardcode_unverified_gpu_or_host_flags() {
        let missing = "/tmp/dl_nonexistent_run_dir_for_cap_probe";
        let caps = probe_android_host_capabilities(missing);
        assert!(!caps.graphics.hardware_acceleration);
        assert!(!caps.graphics.dmabuf_import);
        assert!(!caps.graphics.explicit_sync);
        assert!(!caps.graphics.blur_supported);
        assert!(!caps.display.multiple_outputs);
        assert!(!caps.system.audio);
        assert!(!caps.system.notifications);
        assert!(!caps.integration.file_portal);
        assert!(!caps.input.stylus);
    }
}
