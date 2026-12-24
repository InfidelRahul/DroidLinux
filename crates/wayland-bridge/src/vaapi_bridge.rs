//! Phase 5 `VA-API` -> Android NDK `AMediaCodec` hardware video decode bridge.
//!
//! Listens on `files/run/vaapi.sock` (`0700`, `SO_PEERCRED` UID verified) and accepts
//! framed codec init + bitstream packets (`H.264`, `HEVC`, `VP9`, `AV1`).

use std::ffi::c_void;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::thread;

use crate::wire::verify_peer_uid;

pub const VAAPI_MAGIC: [u8; 4] = *b"DLVA";
pub const CODEC_H264: u8 = 1;
pub const CODEC_HEVC: u8 = 2;
pub const CODEC_VP9: u8 = 3;
pub const CODEC_AV1: u8 = 4;

const RTLD_LAZY: i32 = 1;

extern "C" {
    fn dlopen(filename: *const u8, flag: i32) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const u8) -> *mut c_void;
    fn geteuid() -> u32;
}

struct MediaCodecApi {
    create_decoder: extern "C" fn(*const u8) -> *mut c_void,
    delete_codec: extern "C" fn(*mut c_void) -> i32,
    start: extern "C" fn(*mut c_void) -> i32,
    dequeue_input: extern "C" fn(*mut c_void, i64) -> isize,
    get_input_buf: extern "C" fn(*mut c_void, usize, *mut usize) -> *mut u8,
    queue_input: extern "C" fn(*mut c_void, usize, usize, usize, u64, u32) -> i32,
    dequeue_output: extern "C" fn(*mut c_void, *mut BufferInfo, i64) -> isize,
    release_output: extern "C" fn(*mut c_void, usize, bool) -> i32,
}

#[repr(C)]
#[derive(Default)]
struct BufferInfo {
    offset: i32,
    size: i32,
    presentation_time_us: i64,
    flags: u32,
}

impl MediaCodecApi {
    fn try_load() -> Option<Self> {
        unsafe {
            let handle = dlopen(b"libmediandk.so\0".as_ptr(), RTLD_LAZY);
            if handle.is_null() {
                return None;
            }
            macro_rules! sym {
                ($name:expr) => {{
                    let p = dlsym(handle, $name.as_ptr());
                    if p.is_null() {
                        return None;
                    }
                    core::mem::transmute(p)
                }};
            }
            Some(Self {
                create_decoder: sym!(b"AMediaCodec_createDecoderByType\0"),
                delete_codec: sym!(b"AMediaCodec_delete\0"),
                start: sym!(b"AMediaCodec_start\0"),
                dequeue_input: sym!(b"AMediaCodec_dequeueInputBuffer\0"),
                get_input_buf: sym!(b"AMediaCodec_getInputBuffer\0"),
                queue_input: sym!(b"AMediaCodec_queueInputBuffer\0"),
                dequeue_output: sym!(b"AMediaCodec_dequeueOutputBuffer\0"),
                release_output: sym!(b"AMediaCodec_releaseOutputBuffer\0"),
            })
        }
    }
}

fn codec_mime(codec: u8) -> Option<&'static [u8]> {
    match codec {
        CODEC_H264 => Some(b"video/avc\0"),
        CODEC_HEVC => Some(b"video/hevc\0"),
        CODEC_VP9 => Some(b"video/x-vnd.on2.vp9\0"),
        CODEC_AV1 => Some(b"video/av01\0"),
        _ => None,
    }
}

/// Handshake (16 bytes):
/// `[magic:4="DLVA"][codec:1][reserved:3][width:4][height:4]`
/// Reply (4 bytes): `OKMC` (AMediaCodec ready) or `OKSW` (software fallback mode).
fn handle_vaapi_client(mut stream: UnixStream) -> io::Result<()> {
    let mut hdr = [0u8; 16];
    stream.read_exact(&mut hdr)?;
    if hdr[0..4] != VAAPI_MAGIC {
        stream.write_all(b"ERR!")?;
        return Err(io::Error::new(io::ErrorKind::InvalidData, "bad DLVA magic"));
    }
    let mime = match codec_mime(hdr[4]) {
        Some(m) => m,
        None => {
            stream.write_all(b"ERRC")?;
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "unsupported codec"));
        }
    };
    let width = u32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]);
    let height = u32::from_le_bytes([hdr[12], hdr[13], hdr[14], hdr[15]]);

    let api = MediaCodecApi::try_load();
    let codec_ptr = api.as_ref().and_then(|a| {
        let ptr = (a.create_decoder)(mime.as_ptr());
        if ptr.is_null() {
            None
        } else {
            let _ = (a.start)(ptr);
            Some(ptr)
        }
    });

    stream.write_all(if codec_ptr.is_some() { b"OKMC" } else { b"OKSW" })?;
    stream.flush()?;

    // Framed decode loop: `[pts_us:8][pkt_len:4][bitstream:pkt_len]`
    // Reply: `[status:4 (0=ok, 1=need_more)][width:4][height:4][pts_us:8]`
    let mut meta = [0u8; 12];
    let mut pkt = Vec::new();
    while stream.read_exact(&mut meta).is_ok() {
        let pts = u64::from_le_bytes(meta[0..8].try_into().unwrap());
        let len = u32::from_le_bytes(meta[8..12].try_into().unwrap()) as usize;
        if len > 16 * 1024 * 1024 {
            break;
        }
        pkt.resize(len, 0);
        if len > 0 && stream.read_exact(&mut pkt).is_err() {
            break;
        }

        let mut status = 1u32;
        if let (Some(ref a), Some(cp)) = (&api, codec_ptr) {
            let in_idx = (a.dequeue_input)(cp, 5_000);
            if in_idx >= 0 {
                let mut cap = 0usize;
                let dst = (a.get_input_buf)(cp, in_idx as usize, &mut cap);
                if !dst.is_null() && cap >= len {
                    unsafe { core::ptr::copy_nonoverlapping(pkt.as_ptr(), dst, len); }
                    let _ = (a.queue_input)(cp, in_idx as usize, 0, len, pts, 0);
                }
            }
            let mut info = BufferInfo::default();
            let out_idx = (a.dequeue_output)(cp, &mut info, 2_000);
            if out_idx >= 0 {
                let _ = (a.release_output)(cp, out_idx as usize, false);
                status = 0;
            }
        }

        let mut resp = [0u8; 20];
        resp[0..4].copy_from_slice(&status.to_le_bytes());
        resp[4..8].copy_from_slice(&width.to_le_bytes());
        resp[8..12].copy_from_slice(&height.to_le_bytes());
        resp[12..20].copy_from_slice(&pts.to_le_bytes());
        if stream.write_all(&resp).is_err() {
            break;
        }
        stream.flush()?;
    }

    if let (Some(a), Some(cp)) = (api, codec_ptr) {
        let _ = (a.delete_codec)(cp);
    }
    Ok(())
}

pub fn run_vaapi_bridge(run_dir: &str) -> io::Result<()> {
    fs::create_dir_all(run_dir)?;
    fs::set_permissions(run_dir, fs::Permissions::from_mode(0o700))?;
    let sock_path = format!("{run_dir}/vaapi.sock");
    let _ = fs::remove_file(&sock_path);
    let listener = UnixListener::bind(&sock_path)?;
    fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o700))?;
    let allowed_uid = unsafe { geteuid() };
    eprintln!("vaapi-bridge: listening on {sock_path} (uid={allowed_uid})");

    for conn in listener.incoming() {
        let stream = match conn {
            Ok(s) => s,
            Err(_) => continue,
        };
        if let Err(e) = verify_peer_uid(&stream, allowed_uid) {
            eprintln!("vaapi-bridge: rejected client: {e}");
            continue;
        }
        thread::spawn(move || {
            let _ = handle_vaapi_client(stream);
        });
    }
    Ok(())
}
