//! Android zero-copy DMA-BUF, `AHardwareBuffer`, and native fence explicit-sync loader.
//!
//! Dynamically probes `libEGL.so`, `libGLESv2.so`, and `libandroid.so` for:
//! - `EGL_KHR_image_base` + `GL_OES_EGL_image`
//! - `EGL_EXT_image_dma_buf_import` (+ `EGL_EXT_image_dma_buf_import_modifiers`)
//! - `EGL_ANDROID_image_native_buffer` + `EGL_ANDROID_get_native_client_buffer`
//! - `EGL_KHR_fence_sync` + `EGL_ANDROID_native_fence_sync`
//!
//! Capabilities are reported honestly from the live driver extension strings;
//! unsupported devices automatically stay on the `wl_shm` path without panicking.

use std::ffi::{c_char, c_int, c_uint, c_void, CStr};
use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd, RawFd};

use smithay::backend::allocator::dmabuf::Dmabuf;
use smithay::backend::allocator::{Buffer, Format, Fourcc, Modifier};

const RTLD_LAZY: c_int = 1;
const GL_TEXTURE_2D: c_uint = 0x0DE1;
const GL_EXTENSIONS: c_uint = 0x1F03;
const EGL_EXTENSIONS: c_int = 0x3055;
const EGL_NO_CONTEXT: *mut c_void = core::ptr::null_mut();
const EGL_NO_IMAGE_KHR: *mut c_void = core::ptr::null_mut();
const EGL_NO_SYNC_KHR: *mut c_void = core::ptr::null_mut();
const EGL_NONE: c_int = 0x3038;
const EGL_TRUE: c_uint = 1;

const EGL_LINUX_DMA_BUF_EXT: c_uint = 0x3270;
const EGL_NATIVE_BUFFER_ANDROID: c_uint = 0x3140;
const EGL_WIDTH: c_int = 0x3057;
const EGL_HEIGHT: c_int = 0x3056;
const EGL_LINUX_DRM_FOURCC_EXT: c_int = 0x3271;
const EGL_IMAGE_PRESERVED_KHR: c_int = 0x30D2;

const EGL_DMA_BUF_PLANE0_FD_EXT: c_int = 0x3272;
const EGL_DMA_BUF_PLANE0_OFFSET_EXT: c_int = 0x3273;
const EGL_DMA_BUF_PLANE0_PITCH_EXT: c_int = 0x3274;
const EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT: c_int = 0x3443;
const EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT: c_int = 0x3444;

const EGL_DMA_BUF_PLANE1_FD_EXT: c_int = 0x3275;
const EGL_DMA_BUF_PLANE1_OFFSET_EXT: c_int = 0x3276;
const EGL_DMA_BUF_PLANE1_PITCH_EXT: c_int = 0x3277;
const EGL_DMA_BUF_PLANE1_MODIFIER_LO_EXT: c_int = 0x3445;
const EGL_DMA_BUF_PLANE1_MODIFIER_HI_EXT: c_int = 0x3446;

const EGL_DMA_BUF_PLANE2_FD_EXT: c_int = 0x3278;
const EGL_DMA_BUF_PLANE2_OFFSET_EXT: c_int = 0x3279;
const EGL_DMA_BUF_PLANE2_PITCH_EXT: c_int = 0x327A;
const EGL_DMA_BUF_PLANE2_MODIFIER_LO_EXT: c_int = 0x3447;
const EGL_DMA_BUF_PLANE2_MODIFIER_HI_EXT: c_int = 0x3448;

const EGL_DMA_BUF_PLANE3_FD_EXT: c_int = 0x3440;
const EGL_DMA_BUF_PLANE3_OFFSET_EXT: c_int = 0x3441;
const EGL_DMA_BUF_PLANE3_PITCH_EXT: c_int = 0x3442;
const EGL_DMA_BUF_PLANE3_MODIFIER_LO_EXT: c_int = 0x3449;
const EGL_DMA_BUF_PLANE3_MODIFIER_HI_EXT: c_int = 0x344A;

const EGL_SYNC_NATIVE_FENCE_ANDROID: c_uint = 0x3144;
const EGL_SYNC_NATIVE_FENCE_FD_ANDROID: c_int = 0x3145;
const EGL_NO_NATIVE_FENCE_FD_ANDROID: c_int = -1;

pub const AHB_BRIDGE_SOCKET: &str = "ahb-bridge.sock";
pub const AHB_MAGIC: [u8; 4] = *b"DLAH";
pub const AHB_VERSION: u16 = 1;
pub const AHB_FLAG_ACQUIRE_FENCE: u16 = 1;
pub const AHB_HEADER_BYTES: usize = 24;
pub const AHARDWAREBUFFER_FORMAT_R8G8B8A8_UNORM: u32 = 1;
pub const AHARDWAREBUFFER_FORMAT_R8G8B8X8_UNORM: u32 = 2;
pub const AHARDWAREBUFFER_USAGE_CPU_WRITE_OFTEN: u64 = 0x30;
pub const AHARDWAREBUFFER_USAGE_GPU_SAMPLED_IMAGE: u64 = 0x100;

const SOL_SOCKET: c_int = 1;
const SCM_RIGHTS: c_int = 1;
const MSG_NOSIGNAL: c_int = 0x4000;
const MSG_CMSG_CLOEXEC: c_int = 0x4000_0000;
const POLLIN: i16 = 0x0001;

const PLANE_ATTRS: [[c_int; 5]; 4] = [
    [
        EGL_DMA_BUF_PLANE0_FD_EXT,
        EGL_DMA_BUF_PLANE0_OFFSET_EXT,
        EGL_DMA_BUF_PLANE0_PITCH_EXT,
        EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT,
        EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT,
    ],
    [
        EGL_DMA_BUF_PLANE1_FD_EXT,
        EGL_DMA_BUF_PLANE1_OFFSET_EXT,
        EGL_DMA_BUF_PLANE1_PITCH_EXT,
        EGL_DMA_BUF_PLANE1_MODIFIER_LO_EXT,
        EGL_DMA_BUF_PLANE1_MODIFIER_HI_EXT,
    ],
    [
        EGL_DMA_BUF_PLANE2_FD_EXT,
        EGL_DMA_BUF_PLANE2_OFFSET_EXT,
        EGL_DMA_BUF_PLANE2_PITCH_EXT,
        EGL_DMA_BUF_PLANE2_MODIFIER_LO_EXT,
        EGL_DMA_BUF_PLANE2_MODIFIER_HI_EXT,
    ],
    [
        EGL_DMA_BUF_PLANE3_FD_EXT,
        EGL_DMA_BUF_PLANE3_OFFSET_EXT,
        EGL_DMA_BUF_PLANE3_PITCH_EXT,
        EGL_DMA_BUF_PLANE3_MODIFIER_LO_EXT,
        EGL_DMA_BUF_PLANE3_MODIFIER_HI_EXT,
    ],
];

const FALLBACK_DRM_FOURCCS: [u32; 5] = [
    Fourcc::Argb8888 as u32,
    Fourcc::Xrgb8888 as u32,
    Fourcc::Abgr8888 as u32,
    Fourcc::Xbgr8888 as u32,
    Fourcc::Nv12 as u32,
];

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct AHardwareBufferDesc {
    pub width: u32,
    pub height: u32,
    pub layers: u32,
    pub format: u32,
    pub usage: u64,
    pub stride: u32,
    pub rfu0: u32,
    pub rfu1: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AndroidZeroCopyCaps {
    pub dmabuf_import: bool,
    pub dmabuf_modifiers: bool,
    pub ahb_interop: bool,
    /// Reports `EGL_KHR_fence_sync` + `EGL_ANDROID_native_fence_sync`, enabling explicit
    /// native `sync_file` fences on the `AHardwareBuffer` path. Wayland `Dmabuf` imports via
    /// Smithay 0.7 do not carry an acquire fence FD and rely on implicit sync.
    pub explicit_sync: bool,
}

type EglGetProcAddressFn = unsafe extern "C" fn(*const c_char) -> *mut c_void;
type EglQueryStringFn = unsafe extern "C" fn(*mut c_void, c_int) -> *const c_char;
type GlGetStringFn = unsafe extern "C" fn(c_uint) -> *const c_char;
type EglCreateImageKhrFn =
    unsafe extern "C" fn(*mut c_void, *mut c_void, c_uint, *mut c_void, *const c_int) -> *mut c_void;
type EglDestroyImageKhrFn = unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_uint;
type GlEglImageTargetTex2DFn = unsafe extern "C" fn(c_uint, *mut c_void);
type EglQueryDmaBufFormatsFn =
    unsafe extern "C" fn(*mut c_void, c_int, *mut c_int, *mut c_int) -> c_uint;
type EglQueryDmaBufModifiersFn =
    unsafe extern "C" fn(*mut c_void, c_int, c_int, *mut u64, *mut c_uint, *mut c_int) -> c_uint;
type EglCreateSyncKhrFn = unsafe extern "C" fn(*mut c_void, c_uint, *const c_int) -> *mut c_void;
type EglDestroySyncKhrFn = unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_uint;
type EglWaitSyncKhrFn = unsafe extern "C" fn(*mut c_void, *mut c_void, c_int) -> c_int;
type EglDupNativeFenceFdFn = unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int;
type EglGetNativeClientBufferFn = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
type AhbRecvFn = unsafe extern "C" fn(c_int, *mut *mut c_void) -> c_int;
type AhbSendFn = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
type AhbAllocFn = unsafe extern "C" fn(*const AHardwareBufferDesc, *mut *mut c_void) -> c_int;
type AhbLockFn = unsafe extern "C" fn(*mut c_void, u64, c_int, *const c_void, *mut *mut c_void) -> c_int;
type AhbUnlockFn = unsafe extern "C" fn(*mut c_void, *mut c_int) -> c_int;
type AhbReleaseFn = unsafe extern "C" fn(*mut c_void);
type AhbDescribeFn = unsafe extern "C" fn(*mut c_void, *mut AHardwareBufferDesc);

#[repr(C)]
struct IoVec {
    iov_base: *mut c_void,
    iov_len: usize,
}

#[repr(C)]
struct MsgHdr {
    msg_name: *mut c_void,
    msg_namelen: u32,
    msg_iov: *mut IoVec,
    msg_iovlen: usize,
    msg_control: *mut c_void,
    msg_controllen: usize,
    msg_flags: c_int,
}

#[repr(C)]
struct CMsgHdr {
    cmsg_len: usize,
    cmsg_level: c_int,
    cmsg_type: c_int,
}

#[repr(C)]
struct PollFd {
    fd: c_int,
    events: i16,
    revents: i16,
}

extern "C" {
    fn dlopen(filename: *const c_char, flag: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn close(fd: c_int) -> c_int;
    fn sendmsg(fd: c_int, msg: *const MsgHdr, flags: c_int) -> isize;
    fn recvmsg(fd: c_int, msg: *mut MsgHdr, flags: c_int) -> isize;
    fn poll(fds: *mut PollFd, nfds: usize, timeout: c_int) -> c_int;
}

const fn cmsg_align(len: usize) -> usize {
    (len + core::mem::size_of::<usize>() - 1) & !(core::mem::size_of::<usize>() - 1)
}

/// Sends a 1-byte tag paired with a single `SCM_RIGHTS` FD (e.g. native sync_file fence).
pub fn send_fd_with_tag(sock_fd: RawFd, tag: u8, fd: RawFd) -> Result<(), String> {
    let mut byte = [tag];
    let mut iov = IoVec {
        iov_base: byte.as_mut_ptr() as *mut c_void,
        iov_len: 1,
    };
    let cmsg_hdr_sz = cmsg_align(core::mem::size_of::<CMsgHdr>());
    let cmsg_space = cmsg_align(cmsg_hdr_sz + core::mem::size_of::<c_int>());
    let mut ctrl = vec![0u64; (cmsg_space + 7) / 8];
    let cmsg_len = cmsg_hdr_sz + core::mem::size_of::<c_int>();
    unsafe {
        let hdr = ctrl.as_mut_ptr() as *mut CMsgHdr;
        (*hdr).cmsg_len = cmsg_len;
        (*hdr).cmsg_level = SOL_SOCKET;
        (*hdr).cmsg_type = SCM_RIGHTS;
        let data_ptr = (hdr as *mut u8).add(cmsg_hdr_sz) as *mut c_int;
        *data_ptr = fd;
        let msg = MsgHdr {
            msg_name: core::ptr::null_mut(),
            msg_namelen: 0,
            msg_iov: &mut iov,
            msg_iovlen: 1,
            msg_control: ctrl.as_mut_ptr() as *mut c_void,
            msg_controllen: cmsg_space,
            msg_flags: 0,
        };
        let n = sendmsg(sock_fd, &msg, MSG_NOSIGNAL);
        if n != 1 {
            return Err(format!("sendmsg(SCM_RIGHTS) failed: {n}"));
        }
    }
    Ok(())
}

/// Receives a 1-byte tag and optional `SCM_RIGHTS` FD on a Unix socket.
/// Sets `MSG_CMSG_CLOEXEC` and immediately closes any extra FDs beyond the first.
pub fn recv_fd_with_tag(sock_fd: RawFd) -> Result<(u8, Option<OwnedFd>), String> {
    let mut byte = [0u8];
    let mut iov = IoVec {
        iov_base: byte.as_mut_ptr() as *mut c_void,
        iov_len: 1,
    };
    let cmsg_hdr_sz = cmsg_align(core::mem::size_of::<CMsgHdr>());
    let mut ctrl = [0u64; 32]; // 256 bytes, 8-byte aligned to inspect and close extra FDs
    let ctrl_cap = ctrl.len() * core::mem::size_of::<u64>();
    let mut msg = MsgHdr {
        msg_name: core::ptr::null_mut(),
        msg_namelen: 0,
        msg_iov: &mut iov,
        msg_iovlen: 1,
        msg_control: ctrl.as_mut_ptr() as *mut c_void,
        msg_controllen: ctrl_cap,
        msg_flags: 0,
    };
    unsafe {
        let n = recvmsg(sock_fd, &mut msg, MSG_CMSG_CLOEXEC);
        let mut received: Option<OwnedFd> = None;
        if n >= 0 {
            let ctrl_ptr = ctrl.as_ptr() as *const u8;
            let ctrl_len = msg.msg_controllen.min(ctrl_cap);
            let mut offset = 0usize;
            while offset + core::mem::size_of::<CMsgHdr>() <= ctrl_len {
                let hdr = core::ptr::read_unaligned(ctrl_ptr.add(offset) as *const CMsgHdr);
                if hdr.cmsg_len < cmsg_hdr_sz || offset.saturating_add(hdr.cmsg_len) > ctrl_len {
                    break;
                }
                if hdr.cmsg_level == SOL_SOCKET && hdr.cmsg_type == SCM_RIGHTS {
                    let fd_count = (hdr.cmsg_len - cmsg_hdr_sz) / core::mem::size_of::<c_int>();
                    let data_ptr = ctrl_ptr.add(offset + cmsg_hdr_sz);
                    for i in 0..fd_count {
                        let fd = core::ptr::read_unaligned(
                            data_ptr.add(i * core::mem::size_of::<c_int>()) as *const c_int,
                        );
                        if fd >= 0 {
                            if n == 1 && received.is_none() {
                                received = Some(OwnedFd::from_raw_fd(fd));
                            } else {
                                let _ = close(fd);
                            }
                        }
                    }
                }
                let step = cmsg_align(hdr.cmsg_len);
                if step == 0 {
                    break;
                }
                offset = offset.saturating_add(step);
            }
        }
        if n != 1 {
            return Err(format!("recvmsg(SCM_RIGHTS) failed: {n}"));
        }
        Ok((byte[0], received))
    }
}

/// Waits up to `timeout_ms` for a native `sync_file` fence FD to signal without busy-looping.
pub fn wait_fence_fd(fd: RawFd, timeout_ms: i32) -> bool {
    if fd < 0 {
        return true;
    }
    let mut pfd = PollFd { fd, events: POLLIN, revents: 0 };
    unsafe { poll(&mut pfd, 1, timeout_ms) > 0 }
}

/// Parsed `DLAH` frame header sent over `ahb-bridge.sock`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AhbFrameHeader {
    pub window_id: u64,
    pub width: u32,
    pub height: u32,
    pub has_acquire_fence: bool,
}

impl AhbFrameHeader {
    pub fn encode(self) -> [u8; AHB_HEADER_BYTES] {
        let mut buf = [0u8; AHB_HEADER_BYTES];
        buf[0..4].copy_from_slice(&AHB_MAGIC);
        buf[4..6].copy_from_slice(&AHB_VERSION.to_le_bytes());
        let flags = if self.has_acquire_fence { AHB_FLAG_ACQUIRE_FENCE } else { 0 };
        buf[6..8].copy_from_slice(&flags.to_le_bytes());
        buf[8..16].copy_from_slice(&self.window_id.to_le_bytes());
        buf[16..20].copy_from_slice(&self.width.to_le_bytes());
        buf[20..24].copy_from_slice(&self.height.to_le_bytes());
        buf
    }

    pub fn decode(buf: &[u8; AHB_HEADER_BYTES]) -> Result<Self, String> {
        if buf[0..4] != AHB_MAGIC {
            return Err("invalid AHB magic".into());
        }
        let ver = u16::from_le_bytes([buf[4], buf[5]]);
        if ver != AHB_VERSION {
            return Err(format!("unsupported AHB version {ver}"));
        }
        let flags = u16::from_le_bytes([buf[6], buf[7]]);
        let window_id = u64::from_le_bytes(buf[8..16].try_into().unwrap());
        let width = u32::from_le_bytes(buf[16..20].try_into().unwrap());
        let height = u32::from_le_bytes(buf[20..24].try_into().unwrap());
        if width == 0 || height == 0 || width > 16384 || height > 16384 {
            return Err(format!("invalid AHB dimensions {width}x{height}"));
        }
        Ok(Self {
            window_id,
            width,
            height,
            has_acquire_fence: (flags & AHB_FLAG_ACQUIRE_FENCE) != 0,
        })
    }
}

/// Owned `AHardwareBuffer` producer handle for zero-copy Android/companion rendering.
pub struct AhbProducer {
    lock: AhbLockFn,
    unlock: AhbUnlockFn,
    send: AhbSendFn,
    release: AhbReleaseFn,
    ahb: *mut c_void,
    pub desc: AHardwareBufferDesc,
}

impl AhbProducer {
    pub fn allocate(width: u32, height: u32, format: u32, usage: u64) -> Result<Self, String> {
        unsafe {
            let ndk = dlopen(b"libandroid.so\0".as_ptr() as *const c_char, RTLD_LAZY);
            if ndk.is_null() {
                return Err("libandroid.so unavailable".into());
            }
            macro_rules! sym_req {
                ($s:expr) => {{
                    let p = dlsym(ndk, $s.as_ptr() as *const c_char);
                    if p.is_null() {
                        return Err(format!("missing NDK symbol {}", core::str::from_utf8(&$s[..$s.len() - 1]).unwrap_or("?")));
                    }
                    core::mem::transmute_copy(&p)
                }};
            }
            let alloc: AhbAllocFn = sym_req!(b"AHardwareBuffer_allocate\0");
            let lock: AhbLockFn = sym_req!(b"AHardwareBuffer_lock\0");
            let unlock: AhbUnlockFn = sym_req!(b"AHardwareBuffer_unlock\0");
            let send: AhbSendFn = sym_req!(b"AHardwareBuffer_sendHandleToUnixSocket\0");
            let describe: AhbDescribeFn = sym_req!(b"AHardwareBuffer_describe\0");
            let release: AhbReleaseFn = sym_req!(b"AHardwareBuffer_release\0");

            let req = AHardwareBufferDesc {
                width,
                height,
                layers: 1,
                format,
                usage,
                stride: 0,
                rfu0: 0,
                rfu1: 0,
            };
            let mut ahb: *mut c_void = core::ptr::null_mut();
            let rc = alloc(&req, &mut ahb);
            if rc != 0 || ahb.is_null() {
                return Err(format!("AHardwareBuffer_allocate failed (rc={rc})"));
            }
            let mut actual = AHardwareBufferDesc::default();
            describe(ahb, &mut actual);
            Ok(Self { lock, unlock, send, release, ahb, desc: actual })
        }
    }

    /// Writes RGBA pixels directly into the shared `AHardwareBuffer` backing memory and
    /// returns any native acquire fence FD produced by `AHardwareBuffer_unlock`.
    pub fn write_rgba_and_unlock(&self, rgba: &[u8]) -> Result<Option<OwnedFd>, String> {
        let mut ptr: *mut c_void = core::ptr::null_mut();
        unsafe {
            let rc = (self.lock)(
                self.ahb,
                AHARDWAREBUFFER_USAGE_CPU_WRITE_OFTEN,
                -1,
                core::ptr::null(),
                &mut ptr,
            );
            if rc != 0 || ptr.is_null() {
                return Err(format!("AHardwareBuffer_lock failed (rc={rc})"));
            }
            let dst_stride_bytes = self.desc.stride.max(self.desc.width) as usize * 4;
            let row_bytes = self.desc.width as usize * 4;
            let rows = self.desc.height as usize;
            if rgba.len() < row_bytes * rows {
                let mut dummy: c_int = -1;
                let _ = (self.unlock)(self.ahb, &mut dummy);
                return Err("source RGBA buffer too small".into());
            }
            for y in 0..rows {
                let src = rgba.as_ptr().add(y * row_bytes);
                let dst = (ptr as *mut u8).add(y * dst_stride_bytes);
                core::ptr::copy_nonoverlapping(src, dst, row_bytes);
            }
            let mut fence_out: c_int = -1;
            let urc = (self.unlock)(self.ahb, &mut fence_out);
            if urc != 0 {
                if fence_out >= 0 {
                    let _ = close(fence_out);
                }
                return Err(format!("AHardwareBuffer_unlock failed (rc={urc})"));
            }
            Ok((fence_out >= 0).then(|| OwnedFd::from_raw_fd(fence_out)))
        }
    }

    /// Sends this `AHardwareBuffer` and optional acquire fence FD to `dl-compositor` over
    /// `ahb-bridge.sock`, returning any exported GPU release fence FD.
    pub fn send_frame(
        &self,
        stream: &mut std::os::unix::net::UnixStream,
        window_id: u64,
        acquire_fence: Option<OwnedFd>,
    ) -> Result<Option<OwnedFd>, String> {
        use std::io::{Read, Write};
        let hdr = AhbFrameHeader {
            window_id,
            width: self.desc.width,
            height: self.desc.height,
            has_acquire_fence: acquire_fence.is_some(),
        };
        stream.write_all(&hdr.encode()).map_err(|e| format!("write AHB hdr: {e}"))?;
        let sock_fd = stream.as_raw_fd();
        let rc = unsafe { (self.send)(self.ahb, sock_fd) };
        if rc != 0 {
            return Err(format!("AHardwareBuffer_sendHandleToUnixSocket failed (rc={rc})"));
        }
        if let Some(fence) = acquire_fence {
            send_fd_with_tag(sock_fd, 1, fence.as_raw_fd())?;
        }
        let mut reply = [0u8; 4];
        stream.read_exact(&mut reply).map_err(|e| format!("read AHB reply: {e}"))?;
        if reply[0] != 1 {
            return Err("compositor rejected AHB frame".into());
        }
        if reply[1] == 1 {
            let (_, rel_fd) = recv_fd_with_tag(sock_fd)?;
            Ok(rel_fd)
        } else {
            Ok(None)
        }
    }
}

impl Drop for AhbProducer {
    fn drop(&mut self) {
        if !self.ahb.is_null() {
            unsafe { (self.release)(self.ahb) };
        }
    }
}

/// Owned compositor-side zero-copy `AHardwareBuffer` texture released cleanly via `destroy_ahb`.
pub struct RawAhbTex {
    pub desc: AHardwareBufferDesc,
    pub image: *mut c_void,
    pub tex_id: c_uint,
    pub ahb: *mut c_void,
    pub opaque: bool,
}

unsafe fn load_ext<T>(
    egl_lib: *mut c_void,
    gl_lib: *mut c_void,
    get_proc: Option<EglGetProcAddressFn>,
    name: &[u8],
) -> Option<T> {
    let p = get_proc
        .and_then(|gp| {
            let addr = gp(name.as_ptr() as *const c_char);
            (!addr.is_null()).then_some(addr)
        })
        .or_else(|| {
            let addr = dlsym(egl_lib, name.as_ptr() as *const c_char);
            (!addr.is_null()).then_some(addr)
        })
        .or_else(|| {
            if gl_lib.is_null() {
                None
            } else {
                let addr = dlsym(gl_lib, name.as_ptr() as *const c_char);
                (!addr.is_null()).then_some(addr)
            }
        })?;
    Some(core::mem::transmute_copy(&p))
}

fn has_extension(exts: &str, needle: &str) -> bool {
    exts.split_whitespace().any(|e| e == needle)
}

pub struct DmabufAndroidApi {
    pub caps: AndroidZeroCopyCaps,
    pub create_image_khr: Option<EglCreateImageKhrFn>,
    pub destroy_image_khr: Option<EglDestroyImageKhrFn>,
    pub image_target_tex_2d: Option<GlEglImageTargetTex2DFn>,
    query_formats: Option<EglQueryDmaBufFormatsFn>,
    query_modifiers: Option<EglQueryDmaBufModifiersFn>,
    create_sync_khr: Option<EglCreateSyncKhrFn>,
    destroy_sync_khr: Option<EglDestroySyncKhrFn>,
    wait_sync_khr: Option<EglWaitSyncKhrFn>,
    dup_native_fence_fd: Option<EglDupNativeFenceFdFn>,
    get_native_client_buffer: Option<EglGetNativeClientBufferFn>,
    ahb_recv: Option<AhbRecvFn>,
    ahb_release: Option<AhbReleaseFn>,
    ahb_describe: Option<AhbDescribeFn>,
}

/// Zero-copy imported `AHardwareBuffer` texture whose GPU resources release on `Drop`.
pub struct ImportedAhb<'a> {
    api: &'a DmabufAndroidApi,
    display: *mut c_void,
    pub desc: AHardwareBufferDesc,
    pub image: *mut c_void,
    pub tex_id: c_uint,
    ahb: *mut c_void,
    delete_tex: unsafe extern "C" fn(c_int, *const c_uint),
}

impl Drop for ImportedAhb<'_> {
    fn drop(&mut self) {
        unsafe {
            if self.tex_id != 0 {
                (self.delete_tex)(1, &self.tex_id);
            }
            if !self.image.is_null() {
                if let Some(destroy) = self.api.destroy_image_khr {
                    let _ = destroy(self.display, self.image);
                }
            }
            if !self.ahb.is_null() {
                if let Some(rel) = self.api.ahb_release {
                    rel(self.ahb);
                }
            }
        }
    }
}

impl DmabufAndroidApi {
    /// Probes live EGL/GLES/NDK symbols and extensions for the active display + current context.
    ///
    /// # Safety
    ///
    /// `display` must be an initialized `EGLDisplay` with a current GLES context so `glGetString`
    /// returns the real `GL_OES_EGL_image` capability.
    pub unsafe fn probe(display: *mut c_void) -> Self {
        let egl_lib = dlopen(b"libEGL.so\0".as_ptr() as *const c_char, RTLD_LAZY);
        let gl_lib = dlopen(b"libGLESv2.so\0".as_ptr() as *const c_char, RTLD_LAZY);
        let ndk_lib = dlopen(b"libandroid.so\0".as_ptr() as *const c_char, RTLD_LAZY);

        let get_proc: Option<EglGetProcAddressFn> = if egl_lib.is_null() {
            None
        } else {
            let p = dlsym(egl_lib, b"eglGetProcAddress\0".as_ptr() as *const c_char);
            (!p.is_null()).then(|| core::mem::transmute_copy(&p))
        };
        let query_string: Option<EglQueryStringFn> = if egl_lib.is_null() {
            None
        } else {
            load_ext(egl_lib, gl_lib, get_proc, b"eglQueryString\0")
        };
        let gl_get_string: Option<GlGetStringFn> = if gl_lib.is_null() {
            None
        } else {
            let p = dlsym(gl_lib, b"glGetString\0".as_ptr() as *const c_char);
            (!p.is_null()).then(|| core::mem::transmute_copy(&p))
        };

        let egl_exts = query_string
            .filter(|_| !display.is_null())
            .and_then(|qs| {
                let p = qs(display, EGL_EXTENSIONS);
                (!p.is_null()).then(|| CStr::from_ptr(p).to_string_lossy().into_owned())
            })
            .unwrap_or_default();
        let gl_exts = gl_get_string
            .and_then(|gs| {
                let p = gs(GL_EXTENSIONS);
                (!p.is_null()).then(|| CStr::from_ptr(p).to_string_lossy().into_owned())
            })
            .unwrap_or_default();

        let create_image_khr = if egl_lib.is_null() {
            None
        } else {
            load_ext(egl_lib, gl_lib, get_proc, b"eglCreateImageKHR\0")
        };
        let destroy_image_khr = if egl_lib.is_null() {
            None
        } else {
            load_ext(egl_lib, gl_lib, get_proc, b"eglDestroyImageKHR\0")
        };
        let image_target_tex_2d = if egl_lib.is_null() && gl_lib.is_null() {
            None
        } else {
            load_ext(egl_lib, gl_lib, get_proc, b"glEGLImageTargetTexture2DOES\0")
        };
        let query_formats = if egl_lib.is_null() {
            None
        } else {
            load_ext(egl_lib, gl_lib, get_proc, b"eglQueryDmaBufFormatsEXT\0")
        };
        let query_modifiers = if egl_lib.is_null() {
            None
        } else {
            load_ext(egl_lib, gl_lib, get_proc, b"eglQueryDmaBufModifiersEXT\0")
        };
        let create_sync_khr = if egl_lib.is_null() {
            None
        } else {
            load_ext(egl_lib, gl_lib, get_proc, b"eglCreateSyncKHR\0")
        };
        let destroy_sync_khr = if egl_lib.is_null() {
            None
        } else {
            load_ext(egl_lib, gl_lib, get_proc, b"eglDestroySyncKHR\0")
        };
        let wait_sync_khr = if egl_lib.is_null() {
            None
        } else {
            load_ext(egl_lib, gl_lib, get_proc, b"eglWaitSyncKHR\0")
        };
        let dup_native_fence_fd = if egl_lib.is_null() {
            None
        } else {
            load_ext(egl_lib, gl_lib, get_proc, b"eglDupNativeFenceFDANDROID\0")
        };
        let get_native_client_buffer = if egl_lib.is_null() {
            None
        } else {
            load_ext(egl_lib, gl_lib, get_proc, b"eglGetNativeClientBufferANDROID\0")
        };
        let (ahb_recv, ahb_release, ahb_describe) = if ndk_lib.is_null() {
            (None, None, None)
        } else {
            let r = dlsym(ndk_lib, b"AHardwareBuffer_recvHandleFromUnixSocket\0".as_ptr() as *const c_char);
            let rel = dlsym(ndk_lib, b"AHardwareBuffer_release\0".as_ptr() as *const c_char);
            let desc = dlsym(ndk_lib, b"AHardwareBuffer_describe\0".as_ptr() as *const c_char);
            (
                (!r.is_null()).then(|| core::mem::transmute_copy(&r)),
                (!rel.is_null()).then(|| core::mem::transmute_copy(&rel)),
                (!desc.is_null()).then(|| core::mem::transmute_copy(&desc)),
            )
        };

        let has_image = create_image_khr.is_some()
            && destroy_image_khr.is_some()
            && image_target_tex_2d.is_some()
            && has_extension(&egl_exts, "EGL_KHR_image_base")
            && has_extension(&gl_exts, "GL_OES_EGL_image");

        let dmabuf_import = has_image && has_extension(&egl_exts, "EGL_EXT_image_dma_buf_import");
        let dmabuf_modifiers = dmabuf_import
            && has_extension(&egl_exts, "EGL_EXT_image_dma_buf_import_modifiers")
            && query_formats.is_some()
            && query_modifiers.is_some();
        let ahb_interop = has_image
            && has_extension(&egl_exts, "EGL_ANDROID_image_native_buffer")
            && has_extension(&egl_exts, "EGL_ANDROID_get_native_client_buffer")
            && get_native_client_buffer.is_some()
            && ahb_recv.is_some()
            && ahb_release.is_some()
            && ahb_describe.is_some();
        let explicit_sync = has_extension(&egl_exts, "EGL_KHR_fence_sync")
            && has_extension(&egl_exts, "EGL_ANDROID_native_fence_sync")
            && create_sync_khr.is_some()
            && destroy_sync_khr.is_some()
            && wait_sync_khr.is_some()
            && dup_native_fence_fd.is_some();

        Self {
            caps: AndroidZeroCopyCaps {
                dmabuf_import,
                dmabuf_modifiers,
                ahb_interop,
                explicit_sync,
            },
            create_image_khr,
            destroy_image_khr,
            image_target_tex_2d,
            query_formats,
            query_modifiers,
            create_sync_khr,
            destroy_sync_khr,
            wait_sync_khr,
            dup_native_fence_fd,
            get_native_client_buffer,
            ahb_recv,
            ahb_release,
            ahb_describe,
        }
    }

    /// Queries real `(fourcc, modifier)` pairs advertised by the active EGL driver.
    /// Returns an empty vector when `dmabuf_import` is unsupported.
    pub unsafe fn query_dmabuf_formats(&self, display: *mut c_void) -> Vec<Format> {
        if !self.caps.dmabuf_import || display.is_null() {
            return Vec::new();
        }
        let mut raw_fourccs = Vec::new();
        if let Some(qf) = self.query_formats {
            let mut count: c_int = 0;
            if qf(display, 0, core::ptr::null_mut(), &mut count) == EGL_TRUE && count > 0 {
                raw_fourccs.resize(count as usize, 0);
                let mut written: c_int = 0;
                if qf(display, count, raw_fourccs.as_mut_ptr(), &mut written) == EGL_TRUE && written > 0 {
                    raw_fourccs.truncate(written as usize);
                } else {
                    raw_fourccs.clear();
                }
            }
        }
        if raw_fourccs.is_empty() {
            raw_fourccs.extend(FALLBACK_DRM_FOURCCS.iter().map(|&c| c as c_int));
        }

        let mut out = Vec::new();
        for code_i in raw_fourccs {
            let Ok(fourcc) = Fourcc::try_from(code_i as u32) else {
                continue;
            };
            if let Some(qm) = self.query_modifiers.filter(|_| self.caps.dmabuf_modifiers) {
                let mut mod_count: c_int = 0;
                if qm(display, code_i, 0, core::ptr::null_mut(), core::ptr::null_mut(), &mut mod_count) == EGL_TRUE
                    && mod_count > 0
                {
                    let mut mods = vec![0u64; mod_count as usize];
                    let mut ext_only = vec![0 as c_uint; mod_count as usize];
                    let mut written: c_int = 0;
                    if qm(
                        display,
                        code_i,
                        mod_count,
                        mods.as_mut_ptr(),
                        ext_only.as_mut_ptr(),
                        &mut written,
                    ) == EGL_TRUE
                        && written > 0
                    {
                        for i in 0..(written as usize) {
                            // Skip external-only formats incompatible with GL_TEXTURE_2D sampling.
                            if ext_only[i] == 0 {
                                out.push(Format { code: fourcc, modifier: Modifier::from(mods[i]) });
                            }
                        }
                        continue;
                    }
                }
            }
            out.push(Format { code: fourcc, modifier: Modifier::Linear });
        }
        out
    }

    /// Inserts a GPU-side acquire fence wait without stalling the CPU.
    /// Ownership of `fence_fd` is transferred to EGL on success, or closed on failure.
    pub unsafe fn wait_acquire_fence(&self, display: *mut c_void, fence_fd: RawFd) -> bool {
        if fence_fd < 0 {
            return true;
        }
        let (Some(create), Some(wait), Some(destroy)) = (
            self.create_sync_khr,
            self.wait_sync_khr,
            self.destroy_sync_khr,
        ) else {
            let _ = close(fence_fd);
            return false;
        };
        if !self.caps.explicit_sync {
            let _ = close(fence_fd);
            return false;
        }
        let attrs = [EGL_SYNC_NATIVE_FENCE_FD_ANDROID, fence_fd, EGL_NONE];
        let sync = create(display, EGL_SYNC_NATIVE_FENCE_ANDROID, attrs.as_ptr());
        if sync == EGL_NO_SYNC_KHR {
            let _ = close(fence_fd);
            return false;
        }
        let ok = wait(display, sync, 0) == EGL_TRUE as c_int;
        let _ = destroy(display, sync);
        ok
    }

    /// Exports a native release fence FD signaled when prior GL commands complete.
    pub unsafe fn export_release_fence(&self, display: *mut c_void) -> Option<OwnedFd> {
        if !self.caps.explicit_sync {
            return None;
        }
        let (Some(create), Some(dup_fd), Some(destroy)) = (
            self.create_sync_khr,
            self.dup_native_fence_fd,
            self.destroy_sync_khr,
        ) else {
            return None;
        };
        let attrs = [EGL_NONE];
        let sync = create(display, EGL_SYNC_NATIVE_FENCE_ANDROID, attrs.as_ptr());
        if sync == EGL_NO_SYNC_KHR {
            return None;
        }
        let fd = dup_fd(display, sync);
        let _ = destroy(display, sync);
        if fd != EGL_NO_NATIVE_FENCE_FD_ANDROID && fd >= 0 {
            Some(OwnedFd::from_raw_fd(fd))
        } else {
            None
        }
    }

    /// Imports a Wayland `Dmabuf` directly into an `EGLImageKHR` bound to `tex_id` (zero-copy).
    ///
    /// Smithay 0.7's `Dmabuf` does not expose an explicit acquire fence FD (only implicit
    /// reservation fences via `DmabufSource`), so Wayland DMA-BUF callers pass `None` and rely
    /// on implicit sync. Explicit native `sync_file` fences are used on the `AHardwareBuffer`
    /// path (`import_ahb_raw_checked` / `import_ahb_from_socket`).
    pub unsafe fn import_dmabuf_into_texture(
        &self,
        display: *mut c_void,
        dmabuf: &Dmabuf,
        tex_id: c_uint,
        bind_texture: unsafe extern "C" fn(c_uint, c_uint),
        acquire_fence_fd: Option<RawFd>,
    ) -> Result<*mut c_void, String> {
        if !self.caps.dmabuf_import {
            if let Some(fd) = acquire_fence_fd {
                let _ = close(fd);
            }
            return Err("EGL_EXT_image_dma_buf_import unavailable".into());
        }
        let (Some(create_img), Some(bind_img)) = (self.create_image_khr, self.image_target_tex_2d) else {
            if let Some(fd) = acquire_fence_fd {
                let _ = close(fd);
            }
            return Err("EGLImageKHR functions missing".into());
        };
        if let Some(fd) = acquire_fence_fd {
            let _ = self.wait_acquire_fence(display, fd);
        }

        let size = dmabuf.size();
        let format = dmabuf.format();
        let num_planes = dmabuf.num_planes();
        if size.w <= 0 || size.h <= 0 || num_planes == 0 || num_planes > 4 {
            return Err(format!("invalid dmabuf geometry {}x{} planes={num_planes}", size.w, size.h));
        }

        let offsets: Vec<u32> = dmabuf.offsets().collect();
        let strides: Vec<u32> = dmabuf.strides().collect();
        let fds: Vec<RawFd> = dmabuf.handles().map(|h| h.as_raw_fd()).collect();
        if fds.len() < num_planes || offsets.len() < num_planes || strides.len() < num_planes {
            return Err("incomplete dmabuf plane metadata".into());
        }

        let mod_raw = u64::from(format.modifier);
        let use_mod = self.caps.dmabuf_modifiers && format.modifier != Modifier::Invalid;

        let mut attrs = Vec::with_capacity(8 + num_planes * 10);
        attrs.extend_from_slice(&[
            EGL_WIDTH, size.w,
            EGL_HEIGHT, size.h,
            EGL_LINUX_DRM_FOURCC_EXT, format.code as c_int,
            EGL_IMAGE_PRESERVED_KHR, EGL_TRUE as c_int,
        ]);
        for i in 0..num_planes {
            attrs.extend_from_slice(&[
                PLANE_ATTRS[i][0], fds[i],
                PLANE_ATTRS[i][1], offsets[i] as c_int,
                PLANE_ATTRS[i][2], strides[i] as c_int,
            ]);
            if use_mod {
                attrs.extend_from_slice(&[
                    PLANE_ATTRS[i][3], (mod_raw & 0xFFFF_FFFF) as c_int,
                    PLANE_ATTRS[i][4], (mod_raw >> 32) as c_int,
                ]);
            }
        }
        attrs.push(EGL_NONE);

        let image = create_img(
            display,
            EGL_NO_CONTEXT,
            EGL_LINUX_DMA_BUF_EXT,
            core::ptr::null_mut(),
            attrs.as_ptr(),
        );
        if image == EGL_NO_IMAGE_KHR {
            return Err(format!("eglCreateImageKHR(DMA_BUF) failed for fourcc={:?}", format.code));
        }
        bind_texture(GL_TEXTURE_2D, tex_id);
        bind_img(GL_TEXTURE_2D, image);
        Ok(image)
    }

    /// Receives an `AHardwareBuffer` over a Unix socket and binds it zero-copy to a GL texture.
    pub unsafe fn import_ahb_from_socket<'a>(
        &'a self,
        display: *mut c_void,
        sock_fd: RawFd,
        acquire_fence_fd: Option<RawFd>,
        gen_textures: unsafe extern "C" fn(c_int, *mut c_uint),
        delete_textures: unsafe extern "C" fn(c_int, *const c_uint),
        bind_texture: unsafe extern "C" fn(c_uint, c_uint),
    ) -> Result<ImportedAhb<'a>, String> {
        if !self.caps.ahb_interop {
            if let Some(fd) = acquire_fence_fd {
                let _ = close(fd);
            }
            return Err("AHardwareBuffer EGL interop unavailable".into());
        }
        let (Some(recv), Some(rel), Some(desc_fn), Some(get_buf), Some(create_img), Some(bind_img)) = (
            self.ahb_recv,
            self.ahb_release,
            self.ahb_describe,
            self.get_native_client_buffer,
            self.create_image_khr,
            self.image_target_tex_2d,
        ) else {
            if let Some(fd) = acquire_fence_fd {
                let _ = close(fd);
            }
            return Err("AHardwareBuffer symbols missing".into());
        };
        if let Some(fd) = acquire_fence_fd {
            let _ = self.wait_acquire_fence(display, fd);
        }
        let mut ahb: *mut c_void = core::ptr::null_mut();
        let rc = recv(sock_fd, &mut ahb);
        if rc != 0 || ahb.is_null() {
            return Err(format!("AHardwareBuffer_recvHandleFromUnixSocket failed (rc={rc})"));
        }
        let mut desc = AHardwareBufferDesc::default();
        desc_fn(ahb, &mut desc);
        let client_buf = get_buf(ahb);
        if client_buf.is_null() {
            rel(ahb);
            return Err("eglGetNativeClientBufferANDROID returned null".into());
        }
        let attrs = [EGL_IMAGE_PRESERVED_KHR, EGL_TRUE as c_int, EGL_NONE];
        let image = create_img(
            display,
            EGL_NO_CONTEXT,
            EGL_NATIVE_BUFFER_ANDROID,
            client_buf,
            attrs.as_ptr(),
        );
        if image == EGL_NO_IMAGE_KHR {
            rel(ahb);
            return Err("eglCreateImageKHR(NATIVE_BUFFER_ANDROID) failed".into());
        }
        let mut tex_id: c_uint = 0;
        gen_textures(1, &mut tex_id);
        bind_texture(GL_TEXTURE_2D, tex_id);
        bind_img(GL_TEXTURE_2D, image);
        Ok(ImportedAhb {
            api: self,
            display,
            desc,
            image,
            tex_id,
            ahb,
            delete_tex: delete_textures,
        })
    }

    /// Receives an `AHardwareBuffer` handle and optional trailing acquire fence FD (matching
    /// `AhbProducer::send_frame` wire order), waits on the GPU acquire fence if present, and
    /// binds the buffer zero-copy to a newly generated GL texture.
    pub unsafe fn import_ahb_raw(
        &self,
        display: *mut c_void,
        sock_fd: RawFd,
        has_acquire_fence: bool,
        gen_textures: unsafe extern "C" fn(c_int, *mut c_uint),
        bind_texture: unsafe extern "C" fn(c_uint, c_uint),
    ) -> Result<(RawAhbTex, bool), String> {
        self.import_ahb_raw_checked(
            display,
            sock_fd,
            has_acquire_fence,
            None,
            gen_textures,
            bind_texture,
        )
    }

    /// Variant of [`Self::import_ahb_raw`] that validates `desc.width`/`desc.height` are non-zero
    /// and match `expected_size` (when provided) before creating an `EGLImageKHR` or waiting on
    /// the acquire fence. Any received acquire fence FD is closed cleanly on rejection.
    pub unsafe fn import_ahb_raw_checked(
        &self,
        display: *mut c_void,
        sock_fd: RawFd,
        has_acquire_fence: bool,
        expected_size: Option<(u32, u32)>,
        gen_textures: unsafe extern "C" fn(c_int, *mut c_uint),
        bind_texture: unsafe extern "C" fn(c_uint, c_uint),
    ) -> Result<(RawAhbTex, bool), String> {
        if !self.caps.ahb_interop {
            return Err("AHardwareBuffer EGL interop unavailable".into());
        }
        let (Some(recv), Some(rel), Some(desc_fn), Some(get_buf), Some(create_img), Some(bind_img)) = (
            self.ahb_recv,
            self.ahb_release,
            self.ahb_describe,
            self.get_native_client_buffer,
            self.create_image_khr,
            self.image_target_tex_2d,
        ) else {
            return Err("AHardwareBuffer symbols missing".into());
        };
        let mut ahb: *mut c_void = core::ptr::null_mut();
        let rc = recv(sock_fd, &mut ahb);
        if rc != 0 || ahb.is_null() {
            return Err(format!("AHardwareBuffer_recvHandleFromUnixSocket failed (rc={rc})"));
        }
        let acq_fd = if has_acquire_fence {
            match recv_fd_with_tag(sock_fd) {
                Ok((_, fd)) => fd,
                Err(e) => {
                    rel(ahb);
                    return Err(format!("recv AHB acquire fence: {e}"));
                }
            }
        } else {
            None
        };
        let mut desc = AHardwareBufferDesc::default();
        desc_fn(ahb, &mut desc);
        if desc.width == 0 || desc.height == 0 {
            rel(ahb);
            return Err(format!("invalid AHB buffer dimensions {}x{}", desc.width, desc.height));
        }
        if let Some((ew, eh)) = expected_size {
            if ew == 0 || eh == 0 || desc.width != ew || desc.height != eh {
                rel(ahb);
                return Err(format!(
                    "AHB dimension mismatch: header={ew}x{eh} buffer={}x{}",
                    desc.width, desc.height
                ));
            }
        }
        let client_buf = get_buf(ahb);
        if client_buf.is_null() {
            rel(ahb);
            return Err("eglGetNativeClientBufferANDROID returned null".into());
        }
        let attrs = [EGL_IMAGE_PRESERVED_KHR, EGL_TRUE as c_int, EGL_NONE];
        let image = create_img(
            display,
            EGL_NO_CONTEXT,
            EGL_NATIVE_BUFFER_ANDROID,
            client_buf,
            attrs.as_ptr(),
        );
        if image == EGL_NO_IMAGE_KHR {
            rel(ahb);
            return Err("eglCreateImageKHR(NATIVE_BUFFER_ANDROID) failed".into());
        }
        let acquire_waited = if let Some(fd) = acq_fd {
            use std::os::unix::io::IntoRawFd;
            self.wait_acquire_fence(display, fd.into_raw_fd())
        } else {
            false
        };
        let mut tex_id: c_uint = 0;
        gen_textures(1, &mut tex_id);
        bind_texture(GL_TEXTURE_2D, tex_id);
        bind_img(GL_TEXTURE_2D, image);
        Ok((
            RawAhbTex {
                desc,
                image,
                tex_id,
                ahb,
                opaque: desc.format == AHARDWAREBUFFER_FORMAT_R8G8B8X8_UNORM,
            },
            acquire_waited,
        ))
    }

    pub unsafe fn destroy_ahb_raw(
        &self,
        display: *mut c_void,
        tex: RawAhbTex,
        delete_textures: unsafe extern "C" fn(c_int, *const c_uint),
    ) {
        if tex.tex_id != 0 {
            delete_textures(1, &tex.tex_id);
        }
        if !tex.image.is_null() {
            self.destroy_image(display, tex.image);
        }
        if !tex.ahb.is_null() {
            if let Some(rel) = self.ahb_release {
                rel(tex.ahb);
            }
        }
    }

    pub unsafe fn destroy_image(&self, display: *mut c_void, image: *mut c_void) {
        if !image.is_null() {
            if let Some(destroy) = self.destroy_image_khr {
                let _ = destroy(display, image);
            }
        }
    }
}
