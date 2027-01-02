//! Minimal multi-client Wayland compositor for DroidLinux.
//!
//! Advertises `wl_compositor`, `wl_subcompositor`, `wl_shm`, `xdg_wm_base`,
//! `zwp_linux_dmabuf_v1`, `wp_linux_drm_syncobj_manager_v1`, `wl_seat`,
//! `wl_output`, `wl_data_device_manager`, and `zwp_text_input_manager_v3`.
//! Verifies `SO_PEERCRED` UID on every accepted connection.

#![allow(dead_code)]

use std::collections::{HashMap, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::{AsRawFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Instant;

use crate::wire::{close_fd, recv_with_fds, send_with_fds, verify_peer_uid, WlEvent, WlReader};

#[cfg(target_arch = "aarch64")]
const SYS_MEMFD_CREATE: usize = 279;
#[cfg(target_arch = "x86_64")]
const SYS_MEMFD_CREATE: usize = 319;
const MFD_CLOEXEC: usize = 1;
const O_CLOEXEC: i32 = 0o2000000;
const MAX_FD_QUEUE: usize = 64;

unsafe fn memfd_create_cloexec(name: *const u8) -> RawFd {
    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    {
        let raw = syscall(SYS_MEMFD_CREATE, name, MFD_CLOEXEC);
        if raw < 0 { -1 } else { raw as RawFd }
    }
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    {
        let _ = name;
        -1
    }
}
const POLLIN: i16 = 0x0001;
const POLLOUT: i16 = 0x0004;
const F_GETFL: i32 = 3;
const F_SETFL: i32 = 4;
const O_NONBLOCK: i32 = 0x800;
const MAX_CLIPBOARD_BYTES: usize = 1024 * 1024;
const MAX_ACTIVE_CLIPBOARD_TRANSFERS: usize = 4;
const CLIPBOARD_IO_TIMEOUT_MS: i32 = 2000;

static ACTIVE_CLIPBOARD_TRANSFERS: AtomicUsize = AtomicUsize::new(0);

struct TransferGuard;

impl Drop for TransferGuard {
    fn drop(&mut self) {
        ACTIVE_CLIPBOARD_TRANSFERS.fetch_sub(1, Ordering::AcqRel);
    }
}

fn try_acquire_transfer() -> Option<TransferGuard> {
    let mut cur = ACTIVE_CLIPBOARD_TRANSFERS.load(Ordering::Acquire);
    while cur < MAX_ACTIVE_CLIPBOARD_TRANSFERS {
        match ACTIVE_CLIPBOARD_TRANSFERS.compare_exchange_weak(
            cur,
            cur + 1,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => return Some(TransferGuard),
            Err(actual) => cur = actual,
        }
    }
    None
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn set_nonblocking(fd: RawFd) {
    unsafe {
        let flags = fcntl(fd, F_GETFL, 0);
        if flags >= 0 {
            let _ = fcntl(fd, F_SETFL, flags | O_NONBLOCK);
        }
    }
}

#[repr(C)]
struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

const MINIMAL_XKB_KEYMAP: &[u8] = b"\
xkb_keymap {\n\
  xkb_keycodes \"(unnamed)\" {\n\
    minimum = 8; maximum = 255;\n\
    <ESC> = 9; <AE01> = 10; <AE02> = 11; <AE03> = 12; <AE04> = 13; <AE05> = 14;\n\
    <AE06> = 15; <AE07> = 16; <AE08> = 17; <AE09> = 18; <AE10> = 19; <AE11> = 20;\n\
    <AE12> = 21; <BKSP> = 22; <TAB> = 23;\n\
    <AD01> = 24; <AD02> = 25; <AD03> = 26; <AD04> = 27; <AD05> = 28; <AD06> = 29;\n\
    <AD07> = 30; <AD08> = 31; <AD09> = 32; <AD10> = 33; <AD11> = 34; <AD12> = 35;\n\
    <RTRN> = 36; <LCTL> = 37;\n\
    <AC01> = 38; <AC02> = 39; <AC03> = 40; <AC04> = 41; <AC05> = 42; <AC06> = 43;\n\
    <AC07> = 44; <AC08> = 45; <AC09> = 46; <AC10> = 47; <AC11> = 48; <TLDE> = 49;\n\
    <LFSH> = 50; <BKSL> = 51;\n\
    <AB01> = 52; <AB02> = 53; <AB03> = 54; <AB04> = 55; <AB05> = 56; <AB06> = 57;\n\
    <AB07> = 58; <AB08> = 59; <AB09> = 60; <AB10> = 61; <RTSH> = 62;\n\
    <LALT> = 64; <SPCE> = 65; <CAPS> = 66;\n\
    <FK01> = 67; <FK02> = 68; <FK03> = 69; <FK04> = 70; <FK05> = 71; <FK06> = 72;\n\
    <FK07> = 73; <FK08> = 74; <FK09> = 75; <FK10> = 76; <FK11> = 95; <FK12> = 96;\n\
    <RCTL> = 105; <RALT> = 108; <HOME> = 110; <UP> = 111; <PGUP> = 112;\n\
    <LEFT> = 113; <RGHT> = 114; <END> = 115; <DOWN> = 116; <PGDN> = 117;\n\
    <INS> = 118; <DELE> = 119; <LWIN> = 133;\n\
  };\n\
  xkb_types \"(unnamed)\" {\n\
    type \"ONE_LEVEL\" { modifiers = none; };\n\
    type \"TWO_LEVEL\" { modifiers = Shift; map[Shift] = Level2; };\n\
    type \"ALPHABETIC\" { modifiers = Shift + Lock; map[Shift] = Level2; map[Lock] = Level2; };\n\
  };\n\
  xkb_compatibility \"(unnamed)\" {\n\
    interpret Shift_L { action = SetMods(modifiers=Shift); };\n\
    interpret Shift_R { action = SetMods(modifiers=Shift); };\n\
    interpret Control_L { action = SetMods(modifiers=Control); };\n\
    interpret Control_R { action = SetMods(modifiers=Control); };\n\
    interpret Alt_L { action = SetMods(modifiers=Mod1); };\n\
    interpret Alt_R { action = SetMods(modifiers=Mod1); };\n\
    interpret Super_L { action = SetMods(modifiers=Mod4); };\n\
    interpret Caps_Lock { action = LockMods(modifiers=Lock); };\n\
  };\n\
  xkb_symbols \"(unnamed)\" {\n\
    key <ESC> { [ Escape ] }; key <BKSP> { [ BackSpace ] }; key <TAB> { [ Tab, ISO_Left_Tab ] };\n\
    key <RTRN> { [ Return ] }; key <SPCE> { [ space ] };\n\
    key <AE01> { [ 1, exclam ] }; key <AE02> { [ 2, at ] }; key <AE03> { [ 3, numbersign ] };\n\
    key <AE04> { [ 4, dollar ] }; key <AE05> { [ 5, percent ] }; key <AE06> { [ 6, asciicircum ] };\n\
    key <AE07> { [ 7, ampersand ] }; key <AE08> { [ 8, asterisk ] }; key <AE09> { [ 9, parenleft ] };\n\
    key <AE10> { [ 0, parenright ] }; key <AE11> { [ minus, underscore ] }; key <AE12> { [ equal, plus ] };\n\
    key <AD01> { [ q, Q ] }; key <AD02> { [ w, W ] }; key <AD03> { [ e, E ] }; key <AD04> { [ r, R ] };\n\
    key <AD05> { [ t, T ] }; key <AD06> { [ y, Y ] }; key <AD07> { [ u, U ] }; key <AD08> { [ i, I ] };\n\
    key <AD09> { [ o, O ] }; key <AD10> { [ p, P ] }; key <AD11> { [ bracketleft, braceleft ] };\n\
    key <AD12> { [ bracketright, braceright ] };\n\
    key <AC01> { [ a, A ] }; key <AC02> { [ s, S ] }; key <AC03> { [ d, D ] }; key <AC04> { [ f, F ] };\n\
    key <AC05> { [ g, G ] }; key <AC06> { [ h, H ] }; key <AC07> { [ j, J ] }; key <AC08> { [ k, K ] };\n\
    key <AC09> { [ l, L ] }; key <AC10> { [ semicolon, colon ] }; key <AC11> { [ apostrophe, quotedbl ] };\n\
    key <TLDE> { [ grave, asciitilde ] }; key <BKSL> { [ backslash, bar ] };\n\
    key <AB01> { [ z, Z ] }; key <AB02> { [ x, X ] }; key <AB03> { [ c, C ] }; key <AB04> { [ v, V ] };\n\
    key <AB05> { [ b, B ] }; key <AB06> { [ n, N ] }; key <AB07> { [ m, M ] };\n\
    key <AB08> { [ comma, less ] }; key <AB09> { [ period, greater ] }; key <AB10> { [ slash, question ] };\n\
    key <FK01> { [ F1 ] }; key <FK02> { [ F2 ] }; key <FK03> { [ F3 ] }; key <FK04> { [ F4 ] };\n\
    key <FK05> { [ F5 ] }; key <FK06> { [ F6 ] }; key <FK07> { [ F7 ] }; key <FK08> { [ F8 ] };\n\
    key <FK09> { [ F9 ] }; key <FK10> { [ F10 ] }; key <FK11> { [ F11 ] }; key <FK12> { [ F12 ] };\n\
    key <HOME> { [ Home ] }; key <UP> { [ Up ] }; key <PGUP> { [ Prior ] };\n\
    key <LEFT> { [ Left ] }; key <RGHT> { [ Right ] }; key <END> { [ End ] };\n\
    key <DOWN> { [ Down ] }; key <PGDN> { [ Next ] }; key <INS> { [ Insert ] }; key <DELE> { [ Delete ] };\n\
    key <LFSH> { [ Shift_L ] }; key <RTSH> { [ Shift_R ] };\n\
    key <LCTL> { [ Control_L ] }; key <RCTL> { [ Control_R ] };\n\
    key <LALT> { [ Alt_L ] }; key <RALT> { [ Alt_R ] };\n\
    key <LWIN> { [ Super_L ] }; key <CAPS> { [ Caps_Lock ] };\n\
    modifier_map Shift { <LFSH>, <RTSH> };\n\
    modifier_map Lock { <CAPS> };\n\
    modifier_map Control { <LCTL>, <RCTL> };\n\
    modifier_map Mod1 { <LALT>, <RALT> };\n\
    modifier_map Mod4 { <LWIN> };\n\
  };\n\
};\n\0";

fn char_to_evdev(ch: char) -> Option<(u32, bool)> {
    Some(match ch {
        'a' => (30, false), 'A' => (30, true),
        'b' => (48, false), 'B' => (48, true),
        'c' => (46, false), 'C' => (46, true),
        'd' => (32, false), 'D' => (32, true),
        'e' => (18, false), 'E' => (18, true),
        'f' => (33, false), 'F' => (33, true),
        'g' => (34, false), 'G' => (34, true),
        'h' => (35, false), 'H' => (35, true),
        'i' => (23, false), 'I' => (23, true),
        'j' => (36, false), 'J' => (36, true),
        'k' => (37, false), 'K' => (37, true),
        'l' => (38, false), 'L' => (38, true),
        'm' => (50, false), 'M' => (50, true),
        'n' => (49, false), 'N' => (49, true),
        'o' => (24, false), 'O' => (24, true),
        'p' => (25, false), 'P' => (25, true),
        'q' => (16, false), 'Q' => (16, true),
        'r' => (19, false), 'R' => (19, true),
        's' => (31, false), 'S' => (31, true),
        't' => (20, false), 'T' => (20, true),
        'u' => (22, false), 'U' => (22, true),
        'v' => (47, false), 'V' => (47, true),
        'w' => (17, false), 'W' => (17, true),
        'x' => (45, false), 'X' => (45, true),
        'y' => (21, false), 'Y' => (21, true),
        'z' => (44, false), 'Z' => (44, true),
        '1' => (2, false),  '!' => (2, true),
        '2' => (3, false),  '@' => (3, true),
        '3' => (4, false),  '#' => (4, true),
        '4' => (5, false),  '$' => (5, true),
        '5' => (6, false),  '%' => (6, true),
        '6' => (7, false),  '^' => (7, true),
        '7' => (8, false),  '&' => (8, true),
        '8' => (9, false),  '*' => (9, true),
        '9' => (10, false), '(' => (10, true),
        '0' => (11, false), ')' => (11, true),
        '-' => (12, false), '_' => (12, true),
        '=' => (13, false), '+' => (13, true),
        '[' => (26, false), '{' => (26, true),
        ']' => (27, false), '}' => (27, true),
        '\\' => (43, false), '|' => (43, true),
        ';' => (39, false), ':' => (39, true),
        '\'' => (40, false), '"' => (40, true),
        '`' => (41, false), '~' => (41, true),
        ',' => (51, false), '<' => (51, true),
        '.' => (52, false), '>' => (52, true),
        '/' => (53, false), '?' => (53, true),
        ' ' => (57, false),
        '\n' | '\r' => (28, false),
        '\t' => (15, false),
        '\x08' | '\x7f' => (14, false),
        _ => return None,
    })
}

fn modifier_bit_for_evdev(keycode: u32) -> u32 {
    match keycode {
        42 | 54 => 1,  // Shift
        29 | 97 => 4,  // Control
        56 | 100 => 8, // Mod1 (Alt)
        125 => 64,     // Mod4 (Super)
        _ => 0,
    }
}

fn send_keyboard_modifiers(
    stream: &mut UnixStream,
    keyboard_id: u32,
    serial: &mut u32,
    depressed: u32,
    locked: u32,
) {
    *serial = serial.wrapping_add(1);
    let mut ev = WlEvent::new(keyboard_id, 4); // wl_keyboard.modifiers
    ev.u32(*serial).u32(depressed).u32(0).u32(locked).u32(0);
    let _ = send_event(stream, ev);
}

// Well-known object IDs & fixed global names
const WL_DISPLAY_ID: u32 = 1;
const GLOBAL_COMPOSITOR: u32 = 1;
const GLOBAL_SUBCOMPOSITOR: u32 = 2;
const GLOBAL_SHM: u32 = 3;
const GLOBAL_XDG_WM_BASE: u32 = 4;
const GLOBAL_LINUX_DMABUF: u32 = 5;
const GLOBAL_SYNC_OBJ: u32 = 6;
const GLOBAL_SEAT: u32 = 7;
const GLOBAL_OUTPUT: u32 = 8;
const GLOBAL_DATA_DEV_MGR: u32 = 9;
const GLOBAL_TEXT_INPUT_MGR: u32 = 10;

// mmap constants for reading client wl_shm_pool FDs
const PROT_READ: usize = 1;
const MAP_SHARED: usize = 1;

extern "C" {
    fn mmap(addr: *mut u8, len: usize, prot: i32, flags: i32, fd: i32, off: isize) -> *mut u8;
    fn munmap(addr: *mut u8, len: usize) -> i32;
    fn geteuid() -> u32;
    fn poll(fds: *mut PollFd, nfds: usize, timeout: i32) -> i32;
    fn syscall(nr: usize, ...) -> isize;
    fn read(fd: i32, buf: *mut core::ffi::c_void, count: usize) -> isize;
    fn write(fd: i32, buf: *const core::ffi::c_void, count: usize) -> isize;
    fn pipe2(fds: *mut i32, flags: i32) -> i32;
    fn fcntl(fd: i32, cmd: i32, ...) -> i32;
}

#[derive(Clone, Debug)]
pub enum FramePayload {
    Shm {
        surface_id: u32,
        width: u32,
        height: u32,
        stride: u32,
        format: u32,
        pixels: Vec<u8>,
    },
    DmaBuf {
        surface_id: u32,
        fd: RawFd,
        width: u32,
        height: u32,
        stride: u32,
        format: u32,
        modifier: u64,
        acquire_fence_fd: RawFd,
    },
}

#[derive(Clone, Debug)]
pub enum InputEvent {
    PointerMotion { x: f64, y: f64 },
    PointerButton { button: u32, pressed: bool },
    PointerAxis { vertical: f64, horizontal: f64 },
    PointerAxisEx {
        vertical: f64,
        horizontal: f64,
        source: u32,
        discrete_v: i32,
        discrete_h: i32,
    },
    PointerAxisStop { vertical: bool, horizontal: bool },
    Key { keycode: u32, pressed: bool },
    TouchDown { id: i32, x: f64, y: f64 },
    TouchMotion { id: i32, x: f64, y: f64 },
    TouchUp { id: i32 },
    TouchCancel,
    TextCommit { text: String },
    ClipboardSet { text: String },
}

#[derive(Clone, Debug)]
pub struct ToplevelInfo {
    pub surface_id: u32,
    pub title: String,
    pub app_id: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct DisplayConfig {
    pub width: u32,
    pub height: u32,
    pub refresh_mhz: u32,
    pub scale: u32,
    pub seamless_mode: bool,
    pub enable_dmabuf: bool,
}

impl Default for DisplayConfig {
    fn default() -> Self {
        Self {
            width: 1920,
            height: 1080,
            refresh_mhz: 60_000,
            scale: 1,
            seamless_mode: false,
            enable_dmabuf: false,
        }
    }
}

pub type FrameCallback = Arc<dyn Fn(FramePayload) + Send + Sync>;
pub type WindowCallback = Arc<dyn Fn(ToplevelInfo) + Send + Sync>;
pub type ClipboardCallback = Arc<dyn Fn(String) + Send + Sync>;

#[derive(Debug)]
struct ShmPoolData {
    fd: RawFd,
    size: AtomicUsize,
}

impl Drop for ShmPoolData {
    fn drop(&mut self) {
        if self.fd >= 0 {
            close_fd(self.fd);
        }
    }
}

#[derive(Clone, Debug)]
enum ObjectKind {
    Display,
    Registry,
    Compositor,
    Subcompositor,
    Shm,
    ShmPool(Arc<ShmPoolData>),
    BufferShm { pool: Arc<ShmPoolData>, offset: usize, width: u32, height: u32, stride: u32, format: u32 },
    BufferDma { fd: RawFd, width: u32, height: u32, stride: u32, format: u32, modifier: u64 },
    Surface { attached_buffer: u32, acquire_fence: RawFd },
    Subsurface { parent: u32 },
    Region,
    XdgWmBase,
    XdgSurface { surface_id: u32 },
    XdgToplevel { xdg_surface_id: u32, surface_id: u32, title: String, app_id: String },
    XdgPopup,
    LinuxDmabuf,
    DmabufParams { fd: RawFd, width: u32, height: u32, stride: u32, format: u32, modifier: u64 },
    SyncobjManager,
    SyncobjTimeline { fd: RawFd },
    SyncobjSurface { surface_id: u32 },
    Seat,
    Pointer,
    Keyboard,
    Touch,
    Output,
    DataDeviceManager,
    DataDevice,
    DataSource { mime_types: Vec<String> },
    DataOffer { text: String },
    TextInputManager,
    TextInput,
    Callback,
}

pub struct CompositorShared {
    pub config: DisplayConfig,
    pub config_version: u64,
    pub on_frame: Option<FrameCallback>,
    pub on_window: Option<WindowCallback>,
    pub on_clipboard: Option<ClipboardCallback>,
    pub pending_inputs: VecDeque<InputEvent>,
    pub last_clipboard: String,
    pub clipboard_seq: u64,
    pub toplevels: Vec<ToplevelInfo>,
    pub frames_committed: u64,
    pub clients_connected: u64,
    pub trace_path: Option<String>,
}

impl CompositorShared {
    pub fn new(config: DisplayConfig) -> Self {
        Self {
            config,
            config_version: 0,
            on_frame: None,
            on_window: None,
            on_clipboard: None,
            pending_inputs: VecDeque::new(),
            last_clipboard: String::new(),
            clipboard_seq: 0,
            toplevels: Vec::new(),
            frames_committed: 0,
            clients_connected: 0,
            trace_path: None,
        }
    }
}

fn wl_trace(shared: &Arc<Mutex<CompositorShared>>, count: &mut u32, msg: &str) {
    if *count >= 200 {
        return;
    }
    *count += 1;
    let path = match shared.lock().unwrap().trace_path.clone() {
        Some(p) => p,
        None => return,
    };
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{msg}");
    }
}

pub struct WaylandCompositor {
    pub shared: Arc<Mutex<CompositorShared>>,
    pub socket_path: String,
    pub allowed_uid: u32,
}

impl WaylandCompositor {
    pub fn new(run_dir: &str, config: DisplayConfig) -> io::Result<Self> {
        fs::create_dir_all(run_dir)?;
        fs::set_permissions(run_dir, fs::Permissions::from_mode(0o700))?;
        let socket_path = format!("{run_dir}/wayland-0");
        let trace_path = format!("{run_dir}/wayland.log");
        let _ = fs::write(&trace_path, "");
        let allowed_uid = unsafe { geteuid() };
        let mut sh = CompositorShared::new(config);
        sh.trace_path = Some(trace_path);
        Ok(Self {
            shared: Arc::new(Mutex::new(sh)),
            socket_path,
            allowed_uid,
        })
    }

    pub fn set_frame_callback(&self, cb: FrameCallback) {
        self.shared.lock().unwrap().on_frame = Some(cb);
    }

    pub fn set_window_callback(&self, cb: WindowCallback) {
        self.shared.lock().unwrap().on_window = Some(cb);
    }

    pub fn set_clipboard_callback(&self, cb: ClipboardCallback) {
        self.shared.lock().unwrap().on_clipboard = Some(cb);
    }

    pub fn update_output_mode(&self, width: u32, height: u32, refresh_mhz: u32) {
        let mut st = self.shared.lock().unwrap();
        if st.config.width != width
            || st.config.height != height
            || st.config.refresh_mhz != refresh_mhz
        {
            st.config.width = width;
            st.config.height = height;
            st.config.refresh_mhz = refresh_mhz;
            st.config_version = st.config_version.wrapping_add(1);
        }
    }

    pub fn push_input(&self, ev: InputEvent) {
        let mut st = self.shared.lock().unwrap();
        if let InputEvent::ClipboardSet { text } = ev {
            let capped = truncate_utf8_bytes(&text, MAX_CLIPBOARD_BYTES).to_string();
            st.last_clipboard = capped;
            st.clipboard_seq = st.clipboard_seq.wrapping_add(1);
        } else {
            st.pending_inputs.push_back(ev);
        }
    }

    pub fn frames_committed(&self) -> u64 {
        self.shared.lock().unwrap().frames_committed
    }

    pub fn clients_connected(&self) -> u64 {
        self.shared.lock().unwrap().clients_connected
    }

    pub fn run(&self) -> io::Result<()> {
        let _ = fs::remove_file(&self.socket_path);
        let listener = UnixListener::bind(&self.socket_path)?;
        fs::set_permissions(&self.socket_path, fs::Permissions::from_mode(0o700))?;
        eprintln!(
            "wayland-bridge: listening on {} (uid={})",
            self.socket_path, self.allowed_uid
        );

        for incoming in listener.incoming() {
            let stream = match incoming {
                Ok(s) => s,
                Err(_) => continue,
            };
            if let Err(e) = verify_peer_uid(&stream, self.allowed_uid) {
                eprintln!("wayland-bridge: rejected client: {e}");
                continue;
            }
            {
                let mut st = self.shared.lock().unwrap();
                st.clients_connected += 1;
            }
            let shared = Arc::clone(&self.shared);
            thread::spawn(move || {
                let mut tc = 0u32;
                wl_trace(&shared, &mut tc, "client connected");
                match handle_client(stream, Arc::clone(&shared), &mut tc) {
                    Ok(()) => wl_trace(&shared, &mut tc, "client closed cleanly"),
                    Err(e) => wl_trace(&shared, &mut tc, &format!("client error: {e}")),
                }
            });
        }
        Ok(())
    }
}

fn send_event(stream: &mut UnixStream, ev: WlEvent) -> io::Result<()> {
    stream.write_all(&ev.finish())?;
    stream.flush()
}

fn send_keyboard_keymap(stream: &mut UnixStream, keyboard_id: u32) -> io::Result<()> {
    let fd = unsafe { memfd_create_cloexec(b"dl-xkb-keymap\0".as_ptr()) };
    if fd < 0 {
        return Ok(());
    }
    unsafe {
        let _ = write(
            fd,
            MINIMAL_XKB_KEYMAP.as_ptr() as *const core::ffi::c_void,
            MINIMAL_XKB_KEYMAP.len(),
        );
    }
    // wl_keyboard.keymap (opcode 0): format = XKB_V1 (1), fd (SCM_RIGHTS), size
    let mut ev = WlEvent::new(keyboard_id, 0);
    ev.u32(1).u32(MINIMAL_XKB_KEYMAP.len() as u32);
    let data = ev.finish();
    let res = send_with_fds(stream, &data, &[fd]);
    close_fd(fd);
    let _ = res?;
    stream.flush()
}

fn send_globals(stream: &mut UnixStream, registry_id: u32, enable_dmabuf: bool) -> io::Result<()> {
    let base_globals: &[(u32, &str, u32)] = &[
        (GLOBAL_COMPOSITOR, "wl_compositor", 5),
        (GLOBAL_SUBCOMPOSITOR, "wl_subcompositor", 1),
        (GLOBAL_SHM, "wl_shm", 1),
        (GLOBAL_XDG_WM_BASE, "xdg_wm_base", 5),
        (GLOBAL_SEAT, "wl_seat", 7),
        (GLOBAL_OUTPUT, "wl_output", 4),
        (GLOBAL_DATA_DEV_MGR, "wl_data_device_manager", 3),
        (GLOBAL_TEXT_INPUT_MGR, "zwp_text_input_manager_v3", 1),
    ];
    for &(name, iface, ver) in base_globals {
        let mut ev = WlEvent::new(registry_id, 0); // wl_registry.global
        ev.u32(name).str(iface).u32(ver);
        send_event(stream, ev)?;
    }
    if enable_dmabuf {
        for &(name, iface, ver) in &[
            (GLOBAL_LINUX_DMABUF, "zwp_linux_dmabuf_v1", 4),
            (GLOBAL_SYNC_OBJ, "wp_linux_drm_syncobj_manager_v1", 1),
        ] {
            let mut ev = WlEvent::new(registry_id, 0);
            ev.u32(name).str(iface).u32(ver);
            send_event(stream, ev)?;
        }
    }
    Ok(())
}

fn emit_output_info(stream: &mut UnixStream, output_id: u32, cfg: DisplayConfig) -> io::Result<()> {
    // wl_output.geometry (opcode 0)
    let mut geo = WlEvent::new(output_id, 0);
    geo.i32(0).i32(0).i32(150).i32(84).i32(0).str("DroidLinux").str("Android Display").i32(0);
    send_event(stream, geo)?;

    // wl_output.mode (opcode 1): CURRENT | PREFERRED = 3
    let mut mode = WlEvent::new(output_id, 1);
    mode.u32(3).i32(cfg.width as i32).i32(cfg.height as i32).i32(cfg.refresh_mhz as i32);
    send_event(stream, mode)?;

    // wl_output.scale (opcode 3)
    let mut scale = WlEvent::new(output_id, 3);
    scale.i32(cfg.scale as i32);
    send_event(stream, scale)?;

    // wl_output.name (opcode 4) & description (opcode 5) for v4 clients (GTK4/Mutter)
    let mut oname = WlEvent::new(output_id, 4);
    oname.str("DroidLinux-0");
    send_event(stream, oname)?;
    let mut odesc = WlEvent::new(output_id, 5);
    odesc.str("Android Display");
    send_event(stream, odesc)?;

    // wl_output.done (opcode 2)
    send_event(stream, WlEvent::new(output_id, 2))
}

fn emit_toplevel_configure(
    stream: &mut UnixStream,
    toplevel_id: u32,
    xdg_surface_id: u32,
    width: u32,
    height: u32,
    serial: u32,
) -> io::Result<()> {
    // xdg_toplevel.configure (opcode 0): fullscreen (2) | activated (4) for borderless 1:1 output
    let mut states = [0u8; 8];
    states[0..4].copy_from_slice(&2u32.to_le_bytes());
    states[4..8].copy_from_slice(&4u32.to_le_bytes());
    let mut top = WlEvent::new(toplevel_id, 0);
    top.i32(width as i32).i32(height as i32).array(&states);
    send_event(stream, top)?;

    // xdg_surface.configure (opcode 0)
    let mut surf = WlEvent::new(xdg_surface_id, 0);
    surf.u32(serial);
    send_event(stream, surf)
}

fn read_shm_buffer(pool_fd: RawFd, pool_size: usize, offset: usize, height: u32, stride: u32) -> Option<Vec<u8>> {
    let need = offset.checked_add((stride as usize).checked_mul(height as usize)?)?;
    if pool_fd < 0 || need > pool_size {
        return None;
    }
    let mapped = unsafe { mmap(core::ptr::null_mut(), pool_size, PROT_READ as i32, MAP_SHARED as i32, pool_fd, 0) };
    if mapped as isize == -1 {
        return None;
    }
    let len = (stride as usize) * (height as usize);
    let mut pixels = vec![0u8; len];
    unsafe {
        core::ptr::copy_nonoverlapping(mapped.add(offset), pixels.as_mut_ptr(), len);
        let _ = munmap(mapped, pool_size);
    }
    Some(pixels)
}

struct InputDispatchState {
    output_id: Option<u32>,
    xdg_surface_id: Option<u32>,
    xdg_toplevel_id: Option<u32>,
    last_config_version: u64,
    pointer_id: Option<u32>,
    keyboard_id: Option<u32>,
    touch_id: Option<u32>,
    seat_version: u32,
    toplevel_surface_id: Option<u32>,
    pointer_entered: bool,
    keyboard_entered: bool,
    last_x: f64,
    last_y: f64,
    active_touch_id: Option<i32>,
    cursor_surface_id: Option<u32>,
    data_device_id: Option<u32>,
    next_offer_id: u32,
    last_clipboard_seq: u64,
    last_offered_clip: String,
    button_trace_count: u32,
    touch_trace_count: u32,
    mods_depressed: u32,
    mods_locked: u32,
    pending_frame_cbs: Vec<u32>,
    last_frame_done: Instant,
    start: Instant,
}

fn ensure_pointer_enter(
    stream: &mut UnixStream,
    inp: &mut InputDispatchState,
    serial: &mut u32,
    x: f64,
    y: f64,
) {
    if inp.pointer_entered {
        return;
    }
    if let (Some(pid), Some(sid)) = (inp.pointer_id, inp.toplevel_surface_id) {
        *serial = serial.wrapping_add(1);
        let mut enter = WlEvent::new(pid, 0); // wl_pointer.enter
        enter.u32(*serial).u32(sid).fixed(x).fixed(y);
        let _ = send_event(stream, enter);
        let _ = send_event(stream, WlEvent::new(pid, 5)); // frame
        inp.pointer_entered = true;
    }
}

fn ensure_keyboard_enter(
    stream: &mut UnixStream,
    inp: &mut InputDispatchState,
    serial: &mut u32,
) {
    if inp.keyboard_entered {
        return;
    }
    if let (Some(kid), Some(sid)) = (inp.keyboard_id, inp.toplevel_surface_id) {
        *serial = serial.wrapping_add(1);
        let mut enter = WlEvent::new(kid, 1); // wl_keyboard.enter
        enter.u32(*serial).u32(sid).array(&[]);
        let _ = send_event(stream, enter);
        inp.keyboard_entered = true;
    }
}

fn send_clipboard_offer(
    stream: &mut UnixStream,
    inp: &mut InputDispatchState,
    objects: &mut HashMap<u32, ObjectKind>,
    text: &str,
) {
    let Some(dd_id) = inp.data_device_id else {
        return;
    };
    let offer_id = inp.next_offer_id;
    inp.next_offer_id = if offer_id >= 0xFFFF_FFFE { 0xFF00_0000 } else { offer_id + 1 };
    objects.insert(offer_id, ObjectKind::DataOffer { text: text.to_string() });
    let mut ev_new = WlEvent::new(dd_id, 0); // wl_data_device.data_offer
    ev_new.u32(offer_id);
    let _ = send_event(stream, ev_new);
    for mime in ["text/plain;charset=utf-8", "text/plain", "UTF8_STRING"] {
        let mut ev_mime = WlEvent::new(offer_id, 0); // wl_data_offer.offer
        ev_mime.str(mime);
        let _ = send_event(stream, ev_mime);
    }
    let mut ev_sel = WlEvent::new(dd_id, 5); // wl_data_device.selection
    ev_sel.u32(offer_id);
    let _ = send_event(stream, ev_sel);
    inp.last_offered_clip = text.to_string();
}

fn clear_clipboard_selection(stream: &mut UnixStream, inp: &mut InputDispatchState) {
    let Some(dd_id) = inp.data_device_id else {
        return;
    };
    let mut ev_sel = WlEvent::new(dd_id, 5); // wl_data_device.selection(NULL)
    ev_sel.u32(0);
    let _ = send_event(stream, ev_sel);
    inp.last_offered_clip.clear();
}

fn flush_inputs(
    stream: &mut UnixStream,
    shared: &Arc<Mutex<CompositorShared>>,
    inp: &mut InputDispatchState,
    objects: &mut HashMap<u32, ObjectKind>,
    serial: &mut u32,
    trace_count: &mut u32,
) {
    let (cfg, cfg_ver, clip_text, clip_seq, events): (DisplayConfig, u64, String, u64, Vec<InputEvent>) = {
        let mut st = shared.lock().unwrap();
        (
            st.config,
            st.config_version,
            st.last_clipboard.clone(),
            st.clipboard_seq,
            st.pending_inputs.drain(..).collect(),
        )
    };
    if clip_seq != inp.last_clipboard_seq && inp.data_device_id.is_some() {
        inp.last_clipboard_seq = clip_seq;
        if clip_text.is_empty() {
            clear_clipboard_selection(stream, inp);
        } else {
            send_clipboard_offer(stream, inp, objects, &clip_text);
        }
    }
    if cfg_ver != inp.last_config_version {
        inp.last_config_version = cfg_ver;
        if let Some(oid) = inp.output_id {
            let _ = emit_output_info(stream, oid, cfg);
        }
        if let (Some(tid), Some(xid)) = (inp.xdg_toplevel_id, inp.xdg_surface_id) {
            *serial = serial.wrapping_add(1);
            let _ = emit_toplevel_configure(stream, tid, xid, cfg.width, cfg.height, *serial);
        }
        wl_trace(
            shared,
            trace_count,
            &format!("output.reconfigure {}x{}@{}mHz v={cfg_ver}", cfg.width, cfg.height, cfg.refresh_mhz),
        );
    }
    for ev in events {
        let t_ms = inp.start.elapsed().as_millis() as u32;
        match ev {
            InputEvent::PointerMotion { x, y } => {
                inp.last_x = x;
                inp.last_y = y;
                ensure_pointer_enter(stream, inp, serial, x, y);
                if let Some(pid) = inp.pointer_id {
                    let mut m = WlEvent::new(pid, 2); // wl_pointer.motion
                    m.u32(t_ms).fixed(x).fixed(y);
                    let _ = send_event(stream, m);
                    let _ = send_event(stream, WlEvent::new(pid, 5)); // frame
                }
            }
            InputEvent::PointerButton { button, pressed } => {
                ensure_pointer_enter(stream, inp, serial, inp.last_x, inp.last_y);
                if pressed {
                    ensure_keyboard_enter(stream, inp, serial);
                }
                if let Some(pid) = inp.pointer_id {
                    *serial = serial.wrapping_add(1);
                    if inp.button_trace_count < 20 {
                        inp.button_trace_count += 1;
                        wl_trace(
                            shared,
                            trace_count,
                            &format!(
                                "ptr.btn btn={button:#x} down={pressed} x={:.0} y={:.0}",
                                inp.last_x, inp.last_y
                            ),
                        );
                    }
                    let mut m = WlEvent::new(pid, 3); // wl_pointer.button
                    m.u32(*serial).u32(t_ms).u32(button).u32(u32::from(pressed));
                    let _ = send_event(stream, m);
                    let _ = send_event(stream, WlEvent::new(pid, 5));
                }
            }
            InputEvent::PointerAxis { vertical, horizontal } => {
                ensure_pointer_enter(stream, inp, serial, inp.last_x, inp.last_y);
                if let Some(pid) = inp.pointer_id {
                    if inp.seat_version >= 5 {
                        let mut src = WlEvent::new(pid, 6); // wl_pointer.axis_source (finger=1)
                        src.u32(1);
                        let _ = send_event(stream, src);
                    }
                    if vertical != 0.0 {
                        let mut m = WlEvent::new(pid, 4); // wl_pointer.axis vertical
                        m.u32(t_ms).u32(0).fixed(vertical);
                        let _ = send_event(stream, m);
                    }
                    if horizontal != 0.0 {
                        let mut m = WlEvent::new(pid, 4); // wl_pointer.axis horizontal
                        m.u32(t_ms).u32(1).fixed(horizontal);
                        let _ = send_event(stream, m);
                    }
                    let _ = send_event(stream, WlEvent::new(pid, 5));
                }
            }
            InputEvent::PointerAxisEx {
                vertical,
                horizontal,
                source,
                discrete_v,
                discrete_h,
            } => {
                ensure_pointer_enter(stream, inp, serial, inp.last_x, inp.last_y);
                if let Some(pid) = inp.pointer_id {
                    if inp.seat_version >= 5 {
                        let mut src = WlEvent::new(pid, 6); // wl_pointer.axis_source
                        src.u32(source);
                        let _ = send_event(stream, src);
                    }
                    if vertical != 0.0 {
                        let mut m = WlEvent::new(pid, 4); // wl_pointer.axis vertical
                        m.u32(t_ms).u32(0).fixed(vertical);
                        let _ = send_event(stream, m);
                        if inp.seat_version >= 5 && discrete_v != 0 {
                            let mut d = WlEvent::new(pid, 8); // wl_pointer.axis_discrete
                            d.u32(0).i32(discrete_v);
                            let _ = send_event(stream, d);
                        }
                    }
                    if horizontal != 0.0 {
                        let mut m = WlEvent::new(pid, 4); // wl_pointer.axis horizontal
                        m.u32(t_ms).u32(1).fixed(horizontal);
                        let _ = send_event(stream, m);
                        if inp.seat_version >= 5 && discrete_h != 0 {
                            let mut d = WlEvent::new(pid, 8); // wl_pointer.axis_discrete
                            d.u32(1).i32(discrete_h);
                            let _ = send_event(stream, d);
                        }
                    }
                    let _ = send_event(stream, WlEvent::new(pid, 5));
                }
            }
            InputEvent::PointerAxisStop { vertical, horizontal } => {
                if let Some(pid) = inp.pointer_id {
                    if inp.seat_version >= 5 && (vertical || horizontal) {
                        let mut src = WlEvent::new(pid, 6); // wl_pointer.axis_source (finger=1)
                        src.u32(1);
                        let _ = send_event(stream, src);
                        if vertical {
                            let mut s = WlEvent::new(pid, 7); // wl_pointer.axis_stop
                            s.u32(t_ms).u32(0);
                            let _ = send_event(stream, s);
                        }
                        if horizontal {
                            let mut s = WlEvent::new(pid, 7); // wl_pointer.axis_stop
                            s.u32(t_ms).u32(1);
                            let _ = send_event(stream, s);
                        }
                        let _ = send_event(stream, WlEvent::new(pid, 5));
                    }
                }
            }
            InputEvent::Key { keycode, pressed } => {
                ensure_keyboard_enter(stream, inp, serial);
                if let Some(kid) = inp.keyboard_id {
                    let bit = modifier_bit_for_evdev(keycode);
                    *serial = serial.wrapping_add(1);
                    let mut m = WlEvent::new(kid, 3); // wl_keyboard.key
                    m.u32(*serial).u32(t_ms).u32(keycode).u32(u32::from(pressed));
                    let _ = send_event(stream, m);
                    if bit != 0 {
                        if pressed {
                            inp.mods_depressed |= bit;
                        } else {
                            inp.mods_depressed &= !bit;
                        }
                        send_keyboard_modifiers(stream, kid, serial, inp.mods_depressed, inp.mods_locked);
                    } else if keycode == 58 && pressed {
                        inp.mods_locked ^= 2; // Lock (Caps)
                        send_keyboard_modifiers(stream, kid, serial, inp.mods_depressed, inp.mods_locked);
                    }
                }
            }
            InputEvent::TextCommit { text } => {
                ensure_keyboard_enter(stream, inp, serial);
                if let Some(kid) = inp.keyboard_id {
                    for ch in text.chars() {
                        if let Some((kc, shift)) = char_to_evdev(ch) {
                            let need_temp_shift = shift && (inp.mods_depressed & 1) == 0;
                            if need_temp_shift {
                                *serial = serial.wrapping_add(1);
                                let mut sd = WlEvent::new(kid, 3);
                                sd.u32(*serial).u32(t_ms).u32(42).u32(1); // LFSH down
                                let _ = send_event(stream, sd);
                                send_keyboard_modifiers(stream, kid, serial, inp.mods_depressed | 1, inp.mods_locked);
                            }
                            *serial = serial.wrapping_add(1);
                            let mut kd = WlEvent::new(kid, 3);
                            kd.u32(*serial).u32(t_ms).u32(kc).u32(1);
                            let _ = send_event(stream, kd);
                            *serial = serial.wrapping_add(1);
                            let mut ku = WlEvent::new(kid, 3);
                            ku.u32(*serial).u32(t_ms).u32(kc).u32(0);
                            let _ = send_event(stream, ku);
                            if need_temp_shift {
                                *serial = serial.wrapping_add(1);
                                let mut su = WlEvent::new(kid, 3);
                                su.u32(*serial).u32(t_ms).u32(42).u32(0); // LFSH up
                                let _ = send_event(stream, su);
                                send_keyboard_modifiers(stream, kid, serial, inp.mods_depressed, inp.mods_locked);
                            }
                        }
                    }
                }
            }
            InputEvent::TouchDown { id, x, y } => {
                if inp.touch_trace_count < 10 {
                    inp.touch_trace_count += 1;
                    wl_trace(
                        shared,
                        trace_count,
                        &format!("touch.down id={id} x={x:.0} y={y:.0} tid={:?}", inp.touch_id),
                    );
                }
                if let (Some(tid), Some(sid)) = (inp.touch_id, inp.toplevel_surface_id) {
                    ensure_keyboard_enter(stream, inp, serial);
                    *serial = serial.wrapping_add(1);
                    let mut m = WlEvent::new(tid, 0); // wl_touch.down
                    m.u32(*serial).u32(t_ms).u32(sid).i32(id).fixed(x).fixed(y);
                    let _ = send_event(stream, m);
                    let _ = send_event(stream, WlEvent::new(tid, 3)); // frame
                } else if inp.active_touch_id.is_none() {
                    inp.active_touch_id = Some(id);
                    inp.last_x = x;
                    inp.last_y = y;
                    ensure_pointer_enter(stream, inp, serial, x, y);
                    ensure_keyboard_enter(stream, inp, serial);
                    if let Some(pid) = inp.pointer_id {
                        let mut mm = WlEvent::new(pid, 2);
                        mm.u32(t_ms).fixed(x).fixed(y);
                        let _ = send_event(stream, mm);
                        *serial = serial.wrapping_add(1);
                        let mut mb = WlEvent::new(pid, 3);
                        mb.u32(*serial).u32(t_ms).u32(0x110).u32(1); // BTN_LEFT down
                        let _ = send_event(stream, mb);
                        let _ = send_event(stream, WlEvent::new(pid, 5));
                    }
                }
            }
            InputEvent::TouchMotion { id, x, y } => {
                if let Some(tid) = inp.touch_id {
                    let mut m = WlEvent::new(tid, 2); // wl_touch.motion
                    m.u32(t_ms).i32(id).fixed(x).fixed(y);
                    let _ = send_event(stream, m);
                    let _ = send_event(stream, WlEvent::new(tid, 3));
                } else if inp.active_touch_id == Some(id) {
                    inp.last_x = x;
                    inp.last_y = y;
                    ensure_pointer_enter(stream, inp, serial, x, y);
                    if let Some(pid) = inp.pointer_id {
                        let mut mm = WlEvent::new(pid, 2);
                        mm.u32(t_ms).fixed(x).fixed(y);
                        let _ = send_event(stream, mm);
                        let _ = send_event(stream, WlEvent::new(pid, 5));
                    }
                }
            }
            InputEvent::TouchUp { id } => {
                if let Some(tid) = inp.touch_id {
                    *serial = serial.wrapping_add(1);
                    let mut m = WlEvent::new(tid, 1); // wl_touch.up
                    m.u32(*serial).u32(t_ms).i32(id);
                    let _ = send_event(stream, m);
                    let _ = send_event(stream, WlEvent::new(tid, 3));
                } else if inp.active_touch_id == Some(id) {
                    inp.active_touch_id = None;
                    if let Some(pid) = inp.pointer_id {
                        *serial = serial.wrapping_add(1);
                        let mut mb = WlEvent::new(pid, 3);
                        mb.u32(*serial).u32(t_ms).u32(0x110).u32(0); // BTN_LEFT up
                        let _ = send_event(stream, mb);
                        let _ = send_event(stream, WlEvent::new(pid, 5));
                    }
                }
            }
            InputEvent::TouchCancel => {
                if let Some(tid) = inp.touch_id {
                    let _ = send_event(stream, WlEvent::new(tid, 4)); // wl_touch.cancel
                } else if inp.active_touch_id.take().is_some() {
                    if let Some(pid) = inp.pointer_id {
                        *serial = serial.wrapping_add(1);
                        let mut mb = WlEvent::new(pid, 3);
                        mb.u32(*serial).u32(t_ms).u32(0x110).u32(0); // BTN_LEFT up
                        let _ = send_event(stream, mb);
                        let _ = send_event(stream, WlEvent::new(pid, 5));
                    }
                }
            }
            InputEvent::ClipboardSet { .. } => {
                // Handled centrally in push_input() via clipboard_seq so all clients sync.
            }
        }
    }
}

fn flush_frame_callbacks(
    stream: &mut UnixStream,
    shared: &Arc<Mutex<CompositorShared>>,
    inp: &mut InputDispatchState,
    objects: &mut HashMap<u32, ObjectKind>,
    force: bool,
) {
    if inp.pending_frame_cbs.is_empty() {
        return;
    }
    let refresh_mhz = shared.lock().unwrap().config.refresh_mhz.max(30_000);
    let interval_us = 1_000_000_000u64 / refresh_mhz as u64;
    if !force && inp.last_frame_done.elapsed().as_micros() < interval_us as u128 {
        return;
    }
    inp.last_frame_done = Instant::now();
    let t_ms = inp.start.elapsed().as_millis() as u32;
    let cbs: Vec<u32> = inp.pending_frame_cbs.drain(..).collect();
    for cb_id in cbs {
        let mut done = WlEvent::new(cb_id, 0); // wl_callback.done(ms)
        done.u32(t_ms);
        let _ = send_event(stream, done);
        let mut del = WlEvent::new(WL_DISPLAY_ID, 1); // wl_display.delete_id
        del.u32(cb_id);
        let _ = send_event(stream, del);
        objects.remove(&cb_id);
    }
}

fn handle_client(
    mut stream: UnixStream,
    shared: Arc<Mutex<CompositorShared>>,
    trace_count: &mut u32,
) -> io::Result<()> {
    let mut objects: HashMap<u32, ObjectKind> = HashMap::new();
    objects.insert(WL_DISPLAY_ID, ObjectKind::Display);

    let mut rx_buf: Vec<u8> = Vec::new();
    let mut fd_queue: VecDeque<RawFd> = VecDeque::new();
    let mut tmp = [0u8; 8192];
    let mut serial: u32 = 1;
    let mut frame_trace_count: u32 = 0;
    let mut shm_trace_count: u32 = 0;
    let initial_cfg_ver = shared.lock().unwrap().config_version;
    let mut inp = InputDispatchState {
        output_id: None,
        xdg_surface_id: None,
        xdg_toplevel_id: None,
        last_config_version: initial_cfg_ver,
        pointer_id: None,
        keyboard_id: None,
        touch_id: None,
        seat_version: 1,
        toplevel_surface_id: None,
        pointer_entered: false,
        keyboard_entered: false,
        last_x: 0.0,
        last_y: 0.0,
        active_touch_id: None,
        cursor_surface_id: None,
        data_device_id: None,
        next_offer_id: 0xFF00_0000,
        last_clipboard_seq: 0,
        last_offered_clip: String::new(),
        button_trace_count: 0,
        touch_trace_count: 0,
        mods_depressed: 0,
        mods_locked: 0,
        pending_frame_cbs: Vec::new(),
        last_frame_done: Instant::now(),
        start: Instant::now(),
    };

    loop {
        // Use a short poll timeout so Android input flushes promptly and pending
        // wl_surface.frame callbacks pace to the active refresh rate (while staying
        // idle when no frame callback is queued so LTPO panels drop down to 1Hz).
        let poll_ms = if !inp.pending_frame_cbs.is_empty() {
            let refresh_mhz = shared.lock().unwrap().config.refresh_mhz.max(30_000);
            let interval_ms = (1_000_000u64 / refresh_mhz as u64).clamp(4, 33) as i32;
            let elapsed_ms = inp.last_frame_done.elapsed().as_millis() as i32;
            (interval_ms - elapsed_ms).clamp(1, 16)
        } else {
            16
        };
        let mut pfd = PollFd {
            fd: stream.as_raw_fd(),
            events: POLLIN,
            revents: 0,
        };
        let prc = unsafe { poll(&mut pfd, 1, poll_ms) };
        if prc < 0 {
            break;
        }
        flush_frame_callbacks(&mut stream, &shared, &mut inp, &mut objects, false);
        if prc == 0 {
            flush_inputs(&mut stream, &shared, &mut inp, &mut objects, &mut serial, trace_count);
            continue;
        }
        let (n, fds) = recv_with_fds(&stream, &mut tmp)?;
        if n == 0 {
            break;
        }
        rx_buf.extend_from_slice(&tmp[..n]);
        for fd in fds {
            if fd_queue.len() >= MAX_FD_QUEUE {
                close_fd(fd);
                wl_trace(
                    &shared,
                    trace_count,
                    &format!("fd_queue full ({MAX_FD_QUEUE}); dropped fd={fd}"),
                );
            } else {
                fd_queue.push_back(fd);
            }
        }

        while rx_buf.len() >= 8 {
            let obj_id = u32::from_le_bytes(rx_buf[0..4].try_into().unwrap());
            let size_op = u32::from_le_bytes(rx_buf[4..8].try_into().unwrap());
            let msg_size = (size_op >> 16) as usize;
            let opcode = (size_op & 0xFFFF) as u16;
            if msg_size < 8 {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "short wl msg"));
            }
            if rx_buf.len() < msg_size {
                break;
            }
            let payload = rx_buf[8..msg_size].to_vec();
            rx_buf.drain(..msg_size);
            let mut r = WlReader::new(&payload);

            let kind = match objects.get(&obj_id).cloned() {
                Some(k) => k,
                None => continue,
            };

            match (kind, opcode) {
                // wl_display
                (ObjectKind::Display, 0) => {
                    // sync(callback)
                    if let Some(cb_id) = r.u32() {
                        objects.insert(cb_id, ObjectKind::Callback);
                        let mut done = WlEvent::new(cb_id, 0);
                        done.u32(serial);
                        send_event(&mut stream, done)?;
                        let mut del = WlEvent::new(WL_DISPLAY_ID, 1); // delete_id
                        del.u32(cb_id);
                        send_event(&mut stream, del)?;
                        objects.remove(&cb_id);
                    }
                }
                (ObjectKind::Display, 1) => {
                    // get_registry(registry)
                    if let Some(reg_id) = r.u32() {
                        objects.insert(reg_id, ObjectKind::Registry);
                        let enable_dmabuf = shared.lock().unwrap().config.enable_dmabuf;
                        send_globals(&mut stream, reg_id, enable_dmabuf)?;
                    }
                }
                // wl_registry.bind(name, iface, version, new_id)
                (ObjectKind::Registry, 0) => {
                    let name = r.u32().unwrap_or(0);
                    let iface = r.str().unwrap_or_default();
                    let ver = r.u32().unwrap_or(1);
                    if let Some(new_id) = r.u32() {
                        wl_trace(&shared, trace_count, &format!("bind name={name} iface={iface} ver={ver} -> id={new_id}"));
                        match name {
                            GLOBAL_COMPOSITOR => { objects.insert(new_id, ObjectKind::Compositor); }
                            GLOBAL_SUBCOMPOSITOR => { objects.insert(new_id, ObjectKind::Subcompositor); }
                            GLOBAL_SHM => {
                                objects.insert(new_id, ObjectKind::Shm);
                                // Advertise ARGB8888 (0) and XRGB8888 (1)
                                for fmt in [0u32, 1u32] {
                                    let mut ev = WlEvent::new(new_id, 0);
                                    ev.u32(fmt);
                                    send_event(&mut stream, ev)?;
                                }
                            }
                            GLOBAL_XDG_WM_BASE => { objects.insert(new_id, ObjectKind::XdgWmBase); }
                            GLOBAL_LINUX_DMABUF => { objects.insert(new_id, ObjectKind::LinuxDmabuf); }
                            GLOBAL_SYNC_OBJ => { objects.insert(new_id, ObjectKind::SyncobjManager); }
                            GLOBAL_SEAT => {
                                objects.insert(new_id, ObjectKind::Seat);
                                inp.seat_version = ver.clamp(1, 7);
                                // capabilities: POINTER(1) | KEYBOARD(2) | TOUCH(4) = 7
                                let mut cap = WlEvent::new(new_id, 0);
                                cap.u32(7);
                                send_event(&mut stream, cap)?;
                                let mut sname = WlEvent::new(new_id, 1);
                                sname.str("seat0");
                                send_event(&mut stream, sname)?;
                            }
                            GLOBAL_OUTPUT => {
                                objects.insert(new_id, ObjectKind::Output);
                                inp.output_id = Some(new_id);
                                let (cfg, cfg_ver) = {
                                    let st = shared.lock().unwrap();
                                    (st.config, st.config_version)
                                };
                                inp.last_config_version = cfg_ver;
                                emit_output_info(&mut stream, new_id, cfg)?;
                            }
                            GLOBAL_DATA_DEV_MGR => { objects.insert(new_id, ObjectKind::DataDeviceManager); }
                            GLOBAL_TEXT_INPUT_MGR => { objects.insert(new_id, ObjectKind::TextInputManager); }
                            _ => {}
                        }
                    }
                }
                // wl_compositor
                (ObjectKind::Compositor, 0) => {
                    if let Some(sid) = r.u32() {
                        objects.insert(sid, ObjectKind::Surface { attached_buffer: 0, acquire_fence: -1 });
                        if let Some(oid) = inp.output_id {
                            let mut enter = WlEvent::new(sid, 0); // wl_surface.enter
                            enter.u32(oid);
                            let _ = send_event(&mut stream, enter);
                        }
                    }
                }
                (ObjectKind::Compositor, 1) => {
                    if let Some(rid) = r.u32() {
                        objects.insert(rid, ObjectKind::Region);
                    }
                }
                // wl_subcompositor.get_subsurface(id, surface, parent)
                (ObjectKind::Subcompositor, 1) => {
                    if let (Some(id), Some(_surf), Some(parent)) = (r.u32(), r.u32(), r.u32()) {
                        objects.insert(id, ObjectKind::Subsurface { parent });
                    }
                }
                // wl_shm.create_pool(id, fd, size)
                (ObjectKind::Shm, 0) => {
                    if let (Some(pid), Some(size)) = (r.u32(), r.i32()) {
                        let fd = fd_queue.pop_front().unwrap_or(-1);
                        if fd < 0 || size <= 0 {
                            wl_trace(
                                &shared,
                                trace_count,
                                &format!("shm.create_pool REJECTED id={pid} fd={fd} size={size}"),
                            );
                            if fd >= 0 {
                                close_fd(fd);
                            }
                            continue;
                        }
                        if shm_trace_count < 6 {
                            shm_trace_count += 1;
                            wl_trace(&shared, trace_count, &format!("shm.create_pool id={pid} fd={fd} size={size}"));
                        }
                        objects.insert(
                            pid,
                            ObjectKind::ShmPool(Arc::new(ShmPoolData {
                                fd,
                                size: AtomicUsize::new(size as usize),
                            })),
                        );
                    }
                }
                // wl_shm_pool.create_buffer(id, offset, width, height, stride, format)
                (ObjectKind::ShmPool(pool), 0) => {
                    if let (Some(bid), Some(off), Some(w), Some(h), Some(stride), Some(fmt)) =
                        (r.u32(), r.i32(), r.i32(), r.i32(), r.i32(), r.u32())
                    {
                        if off < 0 || w <= 0 || h <= 0 || stride <= 0 {
                            wl_trace(
                                &shared,
                                trace_count,
                                &format!("shm_pool.create_buffer REJECTED id={bid} off={off} {w}x{h} stride={stride}"),
                            );
                            continue;
                        }
                        let w_u32 = w as u32;
                        let h_u32 = h as u32;
                        let stride_u32 = stride as u32;
                        if stride_u32 < w_u32.saturating_mul(4) {
                            wl_trace(
                                &shared,
                                trace_count,
                                &format!("shm_pool.create_buffer REJECTED bad stride id={bid} {w_u32}x{h_u32} stride={stride_u32}"),
                            );
                            continue;
                        }
                        if shm_trace_count < 6 {
                            shm_trace_count += 1;
                            wl_trace(&shared, trace_count, &format!("shm_pool.create_buffer id={bid} pool={obj_id} {w}x{h} stride={stride} fmt={fmt}"));
                        }
                        objects.insert(
                            bid,
                            ObjectKind::BufferShm {
                                pool,
                                offset: off as usize,
                                width: w_u32,
                                height: h_u32,
                                stride: stride_u32,
                                format: fmt,
                            },
                        );
                    }
                }
                // wl_shm_pool.destroy(): per Wayland spec, existing wl_buffers retain the backing fd.
                (ObjectKind::ShmPool(_), 1) => {
                    objects.remove(&obj_id);
                    let mut del = WlEvent::new(WL_DISPLAY_ID, 1); // delete_id
                    del.u32(obj_id);
                    let _ = send_event(&mut stream, del);
                }
                // wl_buffer.destroy()
                (ObjectKind::BufferShm { .. }, 0) => {
                    objects.remove(&obj_id);
                    let mut del = WlEvent::new(WL_DISPLAY_ID, 1); // delete_id
                    del.u32(obj_id);
                    let _ = send_event(&mut stream, del);
                }
                (ObjectKind::BufferDma { fd, .. }, 0) => {
                    close_fd(fd);
                    objects.remove(&obj_id);
                    let mut del = WlEvent::new(WL_DISPLAY_ID, 1); // delete_id
                    del.u32(obj_id);
                    let _ = send_event(&mut stream, del);
                }
                // wl_region.{destroy,add,subtract}
                (ObjectKind::Region, 0) => {
                    objects.remove(&obj_id);
                    let mut del = WlEvent::new(WL_DISPLAY_ID, 1); // delete_id
                    del.u32(obj_id);
                    let _ = send_event(&mut stream, del);
                }
                (ObjectKind::Region, 1 | 2) => {}
                // wl_shm_pool.resize(size) — required by GTK, Mutter, and GNOME Shell
                (ObjectKind::ShmPool(pool), 2) => {
                    if let Some(new_size) = r.i32() {
                        pool.size.fetch_max(new_size.max(0) as usize, Ordering::Relaxed);
                    }
                }
                // wl_surface
                (ObjectKind::Surface { .. }, 1) => {
                    // attach(buffer, x, y)
                    let buf_id = r.u32().unwrap_or(0);
                    if let Some(ObjectKind::Surface { attached_buffer, .. }) = objects.get_mut(&obj_id) {
                        *attached_buffer = buf_id;
                    }
                }
                (ObjectKind::Surface { .. }, 2 | 4 | 5 | 8 | 9 | 10) => {
                    // damage, set_opaque_region, set_input_region, set_buffer_scale, damage_buffer, offset
                }
                (ObjectKind::Surface { .. }, 3) => {
                    // frame(callback): pace to active display refresh with monotonic ms timestamps.
                    if let Some(cb_id) = r.u32() {
                        objects.insert(cb_id, ObjectKind::Callback);
                        inp.pending_frame_cbs.push(cb_id);
                        flush_frame_callbacks(&mut stream, &shared, &mut inp, &mut objects, false);
                    }
                }
                (ObjectKind::Surface { attached_buffer, acquire_fence }, 6) => {
                    // commit()
                    let buf_obj = objects.get(&attached_buffer).cloned();
                    let payload = match buf_obj {
                        Some(ObjectKind::BufferShm { pool, offset, width, height, stride, format }) => {
                            let size = pool.size.load(Ordering::Relaxed);
                            read_shm_buffer(pool.fd, size, offset, height, stride).map(|pixels| {
                                FramePayload::Shm { surface_id: obj_id, width, height, stride, format, pixels }
                            })
                        }
                        Some(ObjectKind::BufferDma { fd, width, height, stride, format, modifier }) => {
                            Some(FramePayload::DmaBuf {
                                surface_id: obj_id,
                                fd,
                                width,
                                height,
                                stride,
                                format,
                                modifier,
                                acquire_fence_fd: acquire_fence,
                            })
                        }
                        _ => None,
                    };

                    if let Some(frame) = payload {
                        let is_cursor = inp.cursor_surface_id == Some(obj_id);
                        let is_primary = !is_cursor
                            && (inp.toplevel_surface_id.is_none()
                                || inp.toplevel_surface_id == Some(obj_id));
                        if is_primary {
                            if frame_trace_count < 3 {
                                frame_trace_count += 1;
                                wl_trace(&shared, trace_count, &format!("surface.commit surf={obj_id} buf={attached_buffer} -> FRAME"));
                            }
                            let cb_opt = {
                                let mut st = shared.lock().unwrap();
                                st.frames_committed += 1;
                                st.on_frame.clone()
                            };
                            if let Some(cb) = cb_opt {
                                cb(frame);
                            }
                        }
                        // Release buffer immediately after copy/hand-off (including cursor surfaces).
                        if attached_buffer != 0 {
                            let _ = send_event(&mut stream, WlEvent::new(attached_buffer, 0));
                        }
                    } else if attached_buffer != 0 {
                        wl_trace(&shared, trace_count, &format!("surface.commit surf={obj_id} buf={attached_buffer} -> NULL payload"));
                    } else if frame_trace_count < 1 {
                        wl_trace(&shared, trace_count, &format!("surface.commit surf={obj_id} (no buffer)"));
                    }
                }
                // xdg_wm_base
                (ObjectKind::XdgWmBase, 2) => {
                    // get_xdg_surface(id, wl_surface)
                    if let (Some(xid), Some(sid)) = (r.u32(), r.u32()) {
                        objects.insert(xid, ObjectKind::XdgSurface { surface_id: sid });
                    }
                }
                (ObjectKind::XdgWmBase, 3) => {
                    // pong(serial)
                }
                // xdg_surface
                (ObjectKind::XdgSurface { surface_id }, 1) => {
                    // get_toplevel(id)
                    if let Some(tid) = r.u32() {
                        objects.insert(
                            tid,
                            ObjectKind::XdgToplevel {
                                xdg_surface_id: obj_id,
                                surface_id,
                                title: String::new(),
                                app_id: String::new(),
                            },
                        );
                        let (cfg, cfg_ver) = {
                            let st = shared.lock().unwrap();
                            (st.config, st.config_version)
                        };
                        inp.xdg_toplevel_id = Some(tid);
                        inp.xdg_surface_id = Some(obj_id);
                        inp.last_config_version = cfg_ver;
                        inp.toplevel_surface_id = Some(surface_id);
                        inp.pointer_entered = false;
                        inp.keyboard_entered = false;
                        serial = serial.wrapping_add(1);
                        wl_trace(&shared, trace_count, &format!("xdg.get_toplevel id={tid} xdg={obj_id} surf={surface_id} configure={}x{} serial={serial}", cfg.width, cfg.height));
                        emit_toplevel_configure(&mut stream, tid, obj_id, cfg.width, cfg.height, serial)?;
                    }
                }
                (ObjectKind::XdgSurface { .. }, 2) => {
                    if let Some(pid) = r.u32() {
                        objects.insert(pid, ObjectKind::XdgPopup);
                    }
                }
                (ObjectKind::XdgSurface { .. }, 3 | 4) => {
                    // set_window_geometry, ack_configure
                }
                // xdg_toplevel
                (ObjectKind::XdgToplevel { .. }, 1 | 7 | 8) => {
                    // set_parent, set_max_size, set_min_size
                }
                (ObjectKind::XdgToplevel { surface_id, title, app_id, .. }, 2) => {
                    let new_title = r.str().unwrap_or_default();
                    let cfg = shared.lock().unwrap().config;
                    if let Some(ObjectKind::XdgToplevel { title: t, .. }) = objects.get_mut(&obj_id) {
                        *t = new_title.clone();
                    }
                    let info = ToplevelInfo {
                        surface_id,
                        title: new_title,
                        app_id,
                        width: cfg.width,
                        height: cfg.height,
                    };
                    let cb = {
                        let mut st = shared.lock().unwrap();
                        st.toplevels.retain(|w| w.surface_id != surface_id);
                        st.toplevels.push(info.clone());
                        st.on_window.clone()
                    };
                    let _ = title;
                    if let Some(cb) = cb {
                        cb(info);
                    }
                }
                (ObjectKind::XdgToplevel { surface_id, title, .. }, 3) => {
                    let new_app_id = r.str().unwrap_or_default();
                    if let Some(ObjectKind::XdgToplevel { app_id: a, .. }) = objects.get_mut(&obj_id) {
                        *a = new_app_id.clone();
                    }
                    let cfg = shared.lock().unwrap().config;
                    let info = ToplevelInfo {
                        surface_id,
                        title,
                        app_id: new_app_id,
                        width: cfg.width,
                        height: cfg.height,
                    };
                    let cb = {
                        let mut st = shared.lock().unwrap();
                        st.toplevels.retain(|w| w.surface_id != surface_id);
                        st.toplevels.push(info.clone());
                        st.on_window.clone()
                    };
                    if let Some(cb) = cb {
                        cb(info);
                    }
                }
                // zwp_linux_dmabuf_v1.create_params(params_id)
                (ObjectKind::LinuxDmabuf, 1) => {
                    if let Some(pid) = r.u32() {
                        objects.insert(
                            pid,
                            ObjectKind::DmabufParams { fd: -1, width: 0, height: 0, stride: 0, format: 0, modifier: 0 },
                        );
                    }
                }
                // zwp_linux_buffer_params_v1.add(fd, plane_idx, offset, stride, mod_hi, mod_lo)
                (ObjectKind::DmabufParams { .. }, 1) => {
                    let fd = fd_queue.pop_front().unwrap_or(-1);
                    let _plane = r.u32().unwrap_or(0);
                    let _off = r.u32().unwrap_or(0);
                    let stride = r.u32().unwrap_or(0);
                    let mod_hi = r.u32().unwrap_or(0) as u64;
                    let mod_lo = r.u32().unwrap_or(0) as u64;
                    if let Some(ObjectKind::DmabufParams { fd: f, stride: s, modifier: m, .. }) = objects.get_mut(&obj_id) {
                        if *f >= 0 {
                            close_fd(*f);
                        }
                        *f = fd;
                        *s = stride;
                        *m = (mod_hi << 32) | mod_lo;
                    } else {
                        close_fd(fd);
                    }
                }
                // zwp_linux_buffer_params_v1.create_immed(buffer_id, width, height, format, flags)
                (ObjectKind::DmabufParams { fd, stride, modifier, .. }, 3) => {
                    if let (Some(bid), Some(w), Some(h), Some(fmt)) = (r.u32(), r.i32(), r.i32(), r.u32()) {
                        if let Some(ObjectKind::DmabufParams { fd: pf, .. }) = objects.get_mut(&obj_id) {
                            *pf = -1;
                        }
                        objects.insert(
                            bid,
                            ObjectKind::BufferDma {
                                fd,
                                width: w.max(0) as u32,
                                height: h.max(0) as u32,
                                stride,
                                format: fmt,
                                modifier,
                            },
                        );
                    }
                }
                // wp_linux_drm_syncobj_manager_v1
                (ObjectKind::SyncobjManager, 1) => {
                    // get_surface(id, wl_surface)
                    if let (Some(id), Some(sid)) = (r.u32(), r.u32()) {
                        objects.insert(id, ObjectKind::SyncobjSurface { surface_id: sid });
                    }
                }
                (ObjectKind::SyncobjManager, 2) => {
                    // import_timeline(id, fd)
                    if let Some(id) = r.u32() {
                        let fd = fd_queue.pop_front().unwrap_or(-1);
                        objects.insert(id, ObjectKind::SyncobjTimeline { fd });
                    }
                }
                // wl_seat
                (ObjectKind::Seat, 0) => {
                    if let Some(pid) = r.u32() {
                        objects.insert(pid, ObjectKind::Pointer);
                        inp.pointer_id = Some(pid);
                        inp.pointer_entered = false;
                    }
                }
                (ObjectKind::Seat, 1) => {
                    if let Some(kid) = r.u32() {
                        objects.insert(kid, ObjectKind::Keyboard);
                        inp.keyboard_id = Some(kid);
                        inp.keyboard_entered = false;
                        // GTK/Mutter/GNOME Shell expect a valid XKB keymap upon binding wl_keyboard.
                        let _ = send_keyboard_keymap(&mut stream, kid);
                    }
                }
                (ObjectKind::Seat, 2) => {
                    if let Some(tid) = r.u32() {
                        objects.insert(tid, ObjectKind::Touch);
                        inp.touch_id = Some(tid);
                        wl_trace(&shared, trace_count, &format!("seat.get_touch id={tid} ver={}", inp.seat_version));
                    }
                }
                // wl_pointer.{set_cursor,release}
                (ObjectKind::Pointer, 0) => {
                    let _serial = r.u32();
                    let surf = r.u32().unwrap_or(0);
                    inp.cursor_surface_id = if surf == 0 { None } else { Some(surf) };
                }
                (ObjectKind::Pointer, 1) => {
                    if inp.pointer_id == Some(obj_id) {
                        inp.pointer_id = None;
                        inp.pointer_entered = false;
                    }
                    objects.remove(&obj_id);
                    let mut del = WlEvent::new(WL_DISPLAY_ID, 1);
                    del.u32(obj_id);
                    let _ = send_event(&mut stream, del);
                }
                // wl_keyboard.release
                (ObjectKind::Keyboard, 0) => {
                    if inp.keyboard_id == Some(obj_id) {
                        inp.keyboard_id = None;
                        inp.keyboard_entered = false;
                    }
                    objects.remove(&obj_id);
                    let mut del = WlEvent::new(WL_DISPLAY_ID, 1);
                    del.u32(obj_id);
                    let _ = send_event(&mut stream, del);
                }
                // wl_touch.release
                (ObjectKind::Touch, 0) => {
                    if inp.touch_id == Some(obj_id) {
                        inp.touch_id = None;
                    }
                    objects.remove(&obj_id);
                    let mut del = WlEvent::new(WL_DISPLAY_ID, 1);
                    del.u32(obj_id);
                    let _ = send_event(&mut stream, del);
                }
                // wl_data_device_manager
                (ObjectKind::DataDeviceManager, 0) => {
                    if let Some(id) = r.u32() {
                        objects.insert(id, ObjectKind::DataSource { mime_types: Vec::new() });
                    }
                }
                (ObjectKind::DataDeviceManager, 1) => {
                    if let Some(id) = r.u32() {
                        objects.insert(id, ObjectKind::DataDevice);
                        inp.data_device_id = Some(id);
                        let (clip, clip_seq) = {
                            let st = shared.lock().unwrap();
                            (st.last_clipboard.clone(), st.clipboard_seq)
                        };
                        inp.last_clipboard_seq = clip_seq;
                        if !clip.is_empty() {
                            send_clipboard_offer(&mut stream, &mut inp, &mut objects, &clip);
                        }
                    }
                }
                // wl_data_source
                (ObjectKind::DataSource { .. }, 0) => {
                    // offer(mime_type)
                    if let Some(mime) = r.str() {
                        if let Some(ObjectKind::DataSource { mime_types }) = objects.get_mut(&obj_id) {
                            mime_types.push(mime);
                        }
                    }
                }
                (ObjectKind::DataSource { .. }, 1) => {
                    // destroy()
                    objects.remove(&obj_id);
                    let mut del = WlEvent::new(WL_DISPLAY_ID, 1);
                    del.u32(obj_id);
                    let _ = send_event(&mut stream, del);
                }
                // wl_data_device
                (ObjectKind::DataDevice, 0) => {
                    // start_drag(source, origin, icon, serial)
                }
                (ObjectKind::DataDevice, 1) => {
                    // set_selection(source_id, serial) -> pull guest clipboard to Android or clear
                    let src_id = r.u32().unwrap_or(0);
                    if src_id == 0 {
                        let mut st = shared.lock().unwrap();
                        st.last_clipboard.clear();
                        st.clipboard_seq = st.clipboard_seq.wrapping_add(1);
                        inp.last_clipboard_seq = st.clipboard_seq;
                        inp.last_offered_clip.clear();
                    } else {
                        let chosen = objects.get(&src_id).and_then(|o| match o {
                            ObjectKind::DataSource { mime_types } => {
                                ["text/plain;charset=utf-8", "text/plain", "UTF8_STRING"]
                                    .into_iter()
                                    .find(|m| mime_types.iter().any(|x| x == m))
                                    .map(String::from)
                            }
                            _ => None,
                        });
                        if let Some(mime) = chosen {
                            if let Some(_guard) = try_acquire_transfer() {
                                let mut fds = [0i32; 2];
                                if unsafe { pipe2(fds.as_mut_ptr(), O_CLOEXEC) } == 0 {
                                    let (rfd, wfd) = (fds[0], fds[1]);
                                    set_nonblocking(rfd);
                                    let mut ev = WlEvent::new(src_id, 1); // wl_data_source.send
                                    ev.str(&mime);
                                    let wire = ev.finish();
                                    let sent = send_with_fds(&stream, &wire, &[wfd]);
                                    let _ = stream.flush();
                                    close_fd(wfd);
                                    if sent.is_err() {
                                        close_fd(rfd);
                                    } else {
                                        let sh = Arc::clone(&shared);
                                        thread::spawn(move || {
                                            let _transfer = _guard;
                                            let mut buf = Vec::new();
                                            let mut chunk = [0u8; 4096];
                                            while buf.len() < MAX_CLIPBOARD_BYTES {
                                                let mut pfd = PollFd { fd: rfd, events: POLLIN, revents: 0 };
                                                let prc = unsafe { poll(&mut pfd, 1, CLIPBOARD_IO_TIMEOUT_MS) };
                                                if prc <= 0 {
                                                    break;
                                                }
                                                let n = unsafe {
                                                    read(rfd, chunk.as_mut_ptr() as *mut core::ffi::c_void, chunk.len())
                                                };
                                                if n <= 0 {
                                                    break;
                                                }
                                                let take = (n as usize).min(MAX_CLIPBOARD_BYTES - buf.len());
                                                buf.extend_from_slice(&chunk[..take]);
                                            }
                                            close_fd(rfd);
                                            if let Ok(text) = String::from_utf8(buf) {
                                                if !text.is_empty() {
                                                    let cb = {
                                                        let mut st = sh.lock().unwrap();
                                                        st.last_clipboard = text.clone();
                                                        st.clipboard_seq = st.clipboard_seq.wrapping_add(1);
                                                        st.on_clipboard.clone()
                                                    };
                                                    if let Some(cb) = cb {
                                                        cb(text);
                                                    }
                                                }
                                            }
                                        });
                                    }
                                }
                            }
                        }
                    }
                }
                (ObjectKind::DataDevice, 2) => {
                    // release()
                    if inp.data_device_id == Some(obj_id) {
                        inp.data_device_id = None;
                    }
                    objects.remove(&obj_id);
                    let mut del = WlEvent::new(WL_DISPLAY_ID, 1);
                    del.u32(obj_id);
                    let _ = send_event(&mut stream, del);
                }
                // wl_data_offer
                (ObjectKind::DataOffer { text }, 1) => {
                    // receive(mime_type, fd) -> send Android clipboard to guest with timeout & cap
                    let _mime = r.str();
                    if let Some(fd) = fd_queue.pop_front() {
                        if let Some(_guard) = try_acquire_transfer() {
                            set_nonblocking(fd);
                            let capped = truncate_utf8_bytes(&text, MAX_CLIPBOARD_BYTES);
                            let bytes = capped.as_bytes().to_vec();
                            thread::spawn(move || {
                                let _transfer = _guard;
                                let mut off = 0usize;
                                while off < bytes.len() {
                                    let mut pfd = PollFd { fd, events: POLLOUT, revents: 0 };
                                    let prc = unsafe { poll(&mut pfd, 1, CLIPBOARD_IO_TIMEOUT_MS) };
                                    if prc <= 0 {
                                        break;
                                    }
                                    let n = unsafe {
                                        write(
                                            fd,
                                            bytes[off..].as_ptr() as *const core::ffi::c_void,
                                            bytes.len() - off,
                                        )
                                    };
                                    if n <= 0 {
                                        break;
                                    }
                                    off += n as usize;
                                }
                                close_fd(fd);
                            });
                        } else {
                            close_fd(fd);
                        }
                    }
                }
                (ObjectKind::DataOffer { .. }, 2) => {
                    // destroy()
                    objects.remove(&obj_id);
                }
                (ObjectKind::DataOffer { .. }, 0 | 3 | 4) => {
                    // accept, finish, set_actions
                }
                // zwp_text_input_manager_v3
                (ObjectKind::TextInputManager, 1) => {
                    if let Some(id) = r.u32() {
                        objects.insert(id, ObjectKind::TextInput);
                    }
                }
                (other, op) => {
                    wl_trace(&shared, trace_count, &format!("unhandled {other:?} id={obj_id} op={op}"));
                }
            }
        }

        flush_inputs(&mut stream, &shared, &mut inp, &mut objects, &mut serial, trace_count);
    }

    // Release any remaining open dmabuf/timeline FDs (ShmPoolData closes on Drop).
    for (_, obj) in objects {
        match obj {
            ObjectKind::BufferDma { fd, .. }
            | ObjectKind::DmabufParams { fd, .. }
            | ObjectKind::SyncobjTimeline { fd } => close_fd(fd),
            _ => {}
        }
    }
    while let Some(fd) = fd_queue.pop_front() {
        close_fd(fd);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    fn pack_str(s: &str) -> Vec<u8> {
        let mut raw = s.as_bytes().to_vec();
        raw.push(0);
        let len = raw.len() as u32;
        let mut out = len.to_le_bytes().to_vec();
        out.extend_from_slice(&raw);
        while out.len() % 4 != 0 {
            out.push(0);
        }
        out
    }

    fn wl_msg(oid: u32, op: u16, payload: &[u8]) -> Vec<u8> {
        let sz = (8 + payload.len()) as u32;
        let mut out = Vec::with_capacity(sz as usize);
        out.extend_from_slice(&oid.to_le_bytes());
        out.extend_from_slice(&((sz << 16) | op as u32).to_le_bytes());
        out.extend_from_slice(payload);
        out
    }

    fn read_events(stream: &mut UnixStream, timeout_ms: u64) -> Vec<(u32, u16, Vec<u8>, Vec<RawFd>)> {
        let _ = stream.set_read_timeout(Some(Duration::from_millis(timeout_ms)));
        let mut raw = Vec::new();
        let mut fds = Vec::new();
        let mut tmp = [0u8; 4096];
        loop {
            match recv_with_fds(stream, &mut tmp) {
                Ok((0, _)) => break,
                Ok((n, rfds)) => {
                    raw.extend_from_slice(&tmp[..n]);
                    fds.extend(rfds);
                }
                Err(_) => break,
            }
        }
        let mut out = Vec::new();
        let mut pos = 0usize;
        while pos + 8 <= raw.len() {
            let oid = u32::from_le_bytes(raw[pos..pos + 4].try_into().unwrap());
            let sop = u32::from_le_bytes(raw[pos + 4..pos + 8].try_into().unwrap());
            let sz = (sop >> 16) as usize;
            let op = (sop & 0xFFFF) as u16;
            if sz < 8 || pos + sz > raw.len() {
                break;
            }
            let body = raw[pos + 8..pos + sz].to_vec();
            let attached = if oid >= 1 && op == 1 && !fds.is_empty() {
                vec![fds.remove(0)]
            } else {
                Vec::new()
            };
            out.push((oid, op, body, attached));
            pos += sz;
        }
        for fd in fds {
            close_fd(fd);
        }
        out
    }

    fn start_test_comp(tag: &str) -> (String, Arc<WaylandCompositor>, mpsc::Receiver<String>) {
        let dir = std::env::temp_dir()
            .join(format!("dl_ct_{}_{}", std::process::id(), tag))
            .to_string_lossy()
            .into_owned();
        let _ = fs::remove_dir_all(&dir);
        let comp = Arc::new(WaylandCompositor::new(&dir, DisplayConfig::default()).unwrap());
        let (tx, rx) = mpsc::channel();
        comp.set_clipboard_callback(Arc::new(move |s| {
            let _ = tx.send(s);
        }));
        let c2 = Arc::clone(&comp);
        thread::spawn(move || {
            let _ = c2.run();
        });
        for _ in 0..50 {
            if fs::metadata(format!("{dir}/wayland-0")).is_ok() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        (dir, comp, rx)
    }

    fn bind_data_device(sock: &str) -> (UnixStream, u32, Vec<(u32, u16, Vec<u8>, Vec<RawFd>)>) {
        let mut s = UnixStream::connect(sock).unwrap();
        s.write_all(&wl_msg(1, 1, &2u32.to_le_bytes())).unwrap(); // get_registry(2)
        s.write_all(&wl_msg(1, 0, &3u32.to_le_bytes())).unwrap(); // sync(3)
        let evs = read_events(&mut s, 120);
        let mut ddm_name = 0u32;
        let mut seat_name = 0u32;
        for (oid, op, body, _) in evs {
            if oid == 2 && op == 0 {
                let name = u32::from_le_bytes(body[0..4].try_into().unwrap());
                let slen = u32::from_le_bytes(body[4..8].try_into().unwrap()) as usize;
                let iface = std::str::from_utf8(&body[8..8 + slen - 1]).unwrap();
                if iface == "wl_data_device_manager" { ddm_name = name; }
                if iface == "wl_seat" { seat_name = name; }
            }
        }
        assert!(ddm_name != 0 && seat_name != 0);
        let mut bind_ddm = ddm_name.to_le_bytes().to_vec();
        bind_ddm.extend_from_slice(&pack_str("wl_data_device_manager"));
        bind_ddm.extend_from_slice(&3u32.to_le_bytes());
        bind_ddm.extend_from_slice(&4u32.to_le_bytes());
        s.write_all(&wl_msg(2, 0, &bind_ddm)).unwrap();

        let mut bind_seat = seat_name.to_le_bytes().to_vec();
        bind_seat.extend_from_slice(&pack_str("wl_seat"));
        bind_seat.extend_from_slice(&7u32.to_le_bytes());
        bind_seat.extend_from_slice(&5u32.to_le_bytes());
        s.write_all(&wl_msg(2, 0, &bind_seat)).unwrap();

        let mut get_dd = 6u32.to_le_bytes().to_vec();
        get_dd.extend_from_slice(&5u32.to_le_bytes());
        s.write_all(&wl_msg(4, 1, &get_dd)).unwrap(); // get_data_device(6, seat=5)
        s.write_all(&wl_msg(1, 0, &7u32.to_le_bytes())).unwrap(); // sync(7)
        let bind_evs = read_events(&mut s, 80);
        (s, 6, bind_evs)
    }

    fn receive_offer_text(s: &mut UnixStream, offer_id: u32) -> String {
        let mut fds = [0i32; 2];
        assert_eq!(unsafe { pipe2(fds.as_mut_ptr(), O_CLOEXEC) }, 0);
        let (rfd, wfd) = (fds[0], fds[1]);
        let req = wl_msg(offer_id, 1, &pack_str("text/plain;charset=utf-8"));
        send_with_fds(s, &req, &[wfd]).unwrap();
        close_fd(wfd);
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let start = Instant::now();
        set_nonblocking(rfd);
        while start.elapsed() < Duration::from_secs(3) {
            let mut pfd = PollFd { fd: rfd, events: POLLIN, revents: 0 };
            let prc = unsafe { poll(&mut pfd, 1, 200) };
            if prc <= 0 {
                if !buf.is_empty() { break; }
                continue;
            }
            let n = unsafe { read(rfd, chunk.as_mut_ptr() as *mut core::ffi::c_void, chunk.len()) };
            if n <= 0 { break; }
            buf.extend_from_slice(&chunk[..n as usize]);
        }
        close_fd(rfd);
        String::from_utf8(buf).unwrap()
    }

    fn last_selection_offer(evs: &[(u32, u16, Vec<u8>, Vec<RawFd>)], dd_id: u32) -> Option<u32> {
        evs.iter()
            .rev()
            .find(|(oid, op, _, _)| *oid == dd_id && *op == 5)
            .map(|(_, _, body, _)| u32::from_le_bytes(body[0..4].try_into().unwrap()))
    }

    #[test]
    fn android_to_guest_and_multi_client_and_clear() {
        let (dir, comp, _rx) = start_test_comp("a2g");
        let sock = format!("{dir}/wayland-0");
        let (mut c1, dd1, _) = bind_data_device(&sock);
        let (mut c2, dd2, _) = bind_data_device(&sock);

        comp.push_input(InputEvent::ClipboardSet { text: "hello-android".into() });
        let e1 = read_events(&mut c1, 150);
        let e2 = read_events(&mut c2, 150);
        let o1 = last_selection_offer(&e1, dd1).expect("c1 missing selection");
        let o2 = last_selection_offer(&e2, dd2).expect("c2 missing selection");
        assert_eq!(receive_offer_text(&mut c1, o1), "hello-android");
        assert_eq!(receive_offer_text(&mut c2, o2), "hello-android");

        // Repeated update delivers new offer to both clients.
        comp.push_input(InputEvent::ClipboardSet { text: "second-value".into() });
        let o1b = last_selection_offer(&read_events(&mut c1, 150), dd1).unwrap();
        let o2b = last_selection_offer(&read_events(&mut c2, 150), dd2).unwrap();
        assert_eq!(receive_offer_text(&mut c1, o1b), "second-value");
        assert_eq!(receive_offer_text(&mut c2, o2b), "second-value");

        // Clearing clipboard sends selection(0).
        comp.push_input(InputEvent::ClipboardSet { text: String::new() });
        assert_eq!(last_selection_offer(&read_events(&mut c1, 150), dd1), Some(0));
        assert_eq!(last_selection_offer(&read_events(&mut c2, 150), dd2), Some(0));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn guest_to_android_clear_and_invalid_utf8_and_malformed_receive() {
        let (dir, comp, rx) = start_test_comp("g2a");
        let sock = format!("{dir}/wayland-0");
        let (mut c1, dd1, _) = bind_data_device(&sock);
        let (mut c2, dd2, _) = bind_data_device(&sock);

        // Create DataSource(10), offer text/plain;charset=utf-8, set_selection(10, 1).
        c1.write_all(&wl_msg(4, 0, &10u32.to_le_bytes())).unwrap();
        c1.write_all(&wl_msg(10, 0, &pack_str("text/plain;charset=utf-8"))).unwrap();
        let mut sel = 10u32.to_le_bytes().to_vec();
        sel.extend_from_slice(&1u32.to_le_bytes());
        c1.write_all(&wl_msg(dd1, 1, &sel)).unwrap();

        let evs = read_events(&mut c1, 150);
        let send_fd = evs.iter().find(|(oid, op, _, f)| *oid == 10 && *op == 1 && !f.is_empty()).unwrap().3[0];
        let payload = b"from-guest-linux";
        unsafe { write(send_fd, payload.as_ptr() as *const core::ffi::c_void, payload.len()); }
        close_fd(send_fd);
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), "from-guest-linux");

        // Second client receives the guest clipboard offer via clipboard_seq.
        let o2 = last_selection_offer(&read_events(&mut c2, 150), dd2).expect("c2 missing guest selection");
        assert_eq!(receive_offer_text(&mut c2, o2), "from-guest-linux");

        // Malformed receive with NO fd attached must not crash compositor.
        c2.write_all(&wl_msg(o2, 1, &pack_str("text/plain"))).unwrap();
        c2.write_all(&wl_msg(1, 0, &99u32.to_le_bytes())).unwrap(); // sync(99)
        assert!(read_events(&mut c2, 150).iter().any(|(oid, op, _, _)| *oid == 99 && *op == 0));

        // Invalid UTF-8 from guest must not trigger callback.
        c1.write_all(&wl_msg(4, 0, &11u32.to_le_bytes())).unwrap();
        c1.write_all(&wl_msg(11, 0, &pack_str("text/plain"))).unwrap();
        let mut sel2 = 11u32.to_le_bytes().to_vec();
        sel2.extend_from_slice(&2u32.to_le_bytes());
        c1.write_all(&wl_msg(dd1, 1, &sel2)).unwrap();
        let evs2 = read_events(&mut c1, 150);
        let bad_fd = evs2.iter().find(|(oid, op, _, f)| *oid == 11 && *op == 1 && !f.is_empty()).unwrap().3[0];
        let bad = [0xFFu8, 0xFEu8, 0xFDu8];
        unsafe { write(bad_fd, bad.as_ptr() as *const core::ffi::c_void, bad.len()); }
        close_fd(bad_fd);
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());

        // set_selection(0) clears clipboard and notifies other clients.
        let mut clr = 0u32.to_le_bytes().to_vec();
        clr.extend_from_slice(&3u32.to_le_bytes());
        c1.write_all(&wl_msg(dd1, 1, &clr)).unwrap();
        assert_eq!(last_selection_offer(&read_events(&mut c2, 150), dd2), Some(0));
        assert!(comp.shared.lock().unwrap().last_clipboard.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn large_payload_capped_and_compositor_restart_resyncs() {
        let (dir1, comp1, _rx1) = start_test_comp("large1");
        let big = "a".repeat(MAX_CLIPBOARD_BYTES + 2048);
        comp1.push_input(InputEvent::ClipboardSet { text: big });
        assert_eq!(comp1.shared.lock().unwrap().last_clipboard.len(), MAX_CLIPBOARD_BYTES);

        let sock1 = format!("{dir1}/wayland-0");
        let (mut c1, dd1, bind_evs1) = bind_data_device(&sock1);
        let o1 = last_selection_offer(&bind_evs1, dd1)
            .or_else(|| last_selection_offer(&read_events(&mut c1, 150), dd1))
            .expect("late-joining c1 missing capped clipboard selection");
        assert_eq!(receive_offer_text(&mut c1, o1).len(), MAX_CLIPBOARD_BYTES);
        drop(c1);
        drop(comp1);
        let _ = fs::remove_dir_all(&dir1);

        // Fresh compositor starts with empty clipboard; re-seeding delivers to new client.
        let (dir2, comp2, _rx2) = start_test_comp("large2");
        assert!(comp2.shared.lock().unwrap().last_clipboard.is_empty());
        comp2.push_input(InputEvent::ClipboardSet { text: "reseeded-after-restart".into() });
        let sock2 = format!("{dir2}/wayland-0");
        let (mut c2, dd2, bind_evs2) = bind_data_device(&sock2);
        let o2 = last_selection_offer(&bind_evs2, dd2)
            .or_else(|| last_selection_offer(&read_events(&mut c2, 150), dd2))
            .expect("restarted c2 missing re-seeded clipboard selection");
        assert_eq!(receive_offer_text(&mut c2, o2), "reseeded-after-restart");
        let _ = fs::remove_dir_all(&dir2);
    }

    #[test]
    fn bounded_clipboard_transfer_slots() {
        let mut guards = Vec::new();
        for _ in 0..MAX_ACTIVE_CLIPBOARD_TRANSFERS {
            guards.push(try_acquire_transfer().expect("should acquire slot"));
        }
        assert!(try_acquire_transfer().is_none(), "must reject past cap");
        guards.pop();
        assert!(try_acquire_transfer().is_some(), "slot must release on drop");
    }

    #[test]
    fn shm_pool_destroy_before_commit_keeps_buffer_valid() {
        let (dir, comp, _rx) = start_test_comp("shm_after_destroy");
        let (ftx, frx) = mpsc::channel();
        comp.set_frame_callback(Arc::new(move |frame| {
            if let FramePayload::Shm { width, height, pixels, .. } = frame {
                let _ = ftx.send((width, height, pixels));
            }
        }));

        let sock = format!("{dir}/wayland-0");
        let mut c = UnixStream::connect(&sock).unwrap();
        c.write_all(&wl_msg(1, 1, &2u32.to_le_bytes())).unwrap(); // get_registry(2)
        c.write_all(&wl_msg(1, 0, &3u32.to_le_bytes())).unwrap(); // sync(3)
        let _ = read_events(&mut c, 150);

        let mut bind_comp = 1u32.to_le_bytes().to_vec();
        bind_comp.extend_from_slice(&pack_str("wl_compositor"));
        bind_comp.extend_from_slice(&5u32.to_le_bytes());
        bind_comp.extend_from_slice(&4u32.to_le_bytes());
        c.write_all(&wl_msg(2, 0, &bind_comp)).unwrap();

        let mut bind_shm = 3u32.to_le_bytes().to_vec();
        bind_shm.extend_from_slice(&pack_str("wl_shm"));
        bind_shm.extend_from_slice(&1u32.to_le_bytes());
        bind_shm.extend_from_slice(&5u32.to_le_bytes());
        c.write_all(&wl_msg(2, 0, &bind_shm)).unwrap();

        c.write_all(&wl_msg(4, 0, &6u32.to_le_bytes())).unwrap(); // create_surface(6)

        // Create a 2x2 ARGB8888 memfd with a recognizable pixel pattern.
        let fd = unsafe { memfd_create_cloexec(b"dl-shm-test\0".as_ptr()) };
        assert!(fd >= 0, "memfd_create failed");
        let pixels_in: [u8; 16] = [
            0x44, 0x22, 0xFF, 0xFF, 0x44, 0x22, 0xFF, 0xFF,
            0x44, 0x22, 0xFF, 0xFF, 0x44, 0x22, 0xFF, 0xFF,
        ];
        unsafe {
            assert_eq!(write(fd, pixels_in.as_ptr() as *const core::ffi::c_void, pixels_in.len()), 16);
        }

        let mut create_pool = 7u32.to_le_bytes().to_vec();
        create_pool.extend_from_slice(&16i32.to_le_bytes());
        send_with_fds(&c, &wl_msg(5, 0, &create_pool), &[fd]).unwrap();
        close_fd(fd);

        let mut create_buf = Vec::new();
        for v in [8u32, 0, 2, 2, 8, 0] {
            create_buf.extend_from_slice(&v.to_le_bytes());
        }
        c.write_all(&wl_msg(7, 0, &create_buf)).unwrap(); // create_buffer(8)
        c.write_all(&wl_msg(7, 1, &[])).unwrap(); // wl_shm_pool.destroy() BEFORE commit

        let mut attach = Vec::new();
        for v in [8u32, 0, 0] {
            attach.extend_from_slice(&v.to_le_bytes());
        }
        c.write_all(&wl_msg(6, 1, &attach)).unwrap();
        c.write_all(&wl_msg(6, 6, &[])).unwrap(); // wl_surface.commit()
        c.flush().unwrap();

        let (w, h, px) = frx.recv_timeout(Duration::from_secs(2)).expect("frame lost after pool.destroy");
        assert_eq!((w, h), (2, 2));
        assert_eq!(px, pixels_in);
        let evs = read_events(&mut c, 150);
        assert!(evs.iter().any(|(oid, op, _, _)| *oid == 8 && *op == 0), "missing wl_buffer.release");
        drop(c);
        drop(comp);
        let _ = fs::remove_dir_all(&dir);
    }
}
