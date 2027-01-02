//! `AAudio` 48 kHz stereo PCM audio bridge over `files/run/aaudio.sock`.
//!
//! Enforces `SO_PEERCRED` UID verification on every connecting PipeWire peer and
//! dynamically loads Android NDK `libaaudio.so` via `dlopen` with a headless null-sink
//! fallback when running outside Android's audio server.

use std::ffi::c_void;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::OnceLock;
use std::thread;

use crate::wire::verify_peer_uid;

pub const AAUDIO_MAGIC: [u8; 4] = *b"DLAA";
pub const SAMPLE_RATE: i32 = 48_000;
pub const CHANNEL_COUNT: i32 = 2;

pub const DIR_OUTPUT: u8 = 0;
pub const DIR_INPUT: u8 = 1;
pub const FMT_PCM_I16: u8 = 1;
pub const FMT_PCM_FLOAT: u8 = 2;

const RTLD_LAZY: i32 = 1;

extern "C" {
    fn dlopen(filename: *const u8, flag: i32) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const u8) -> *mut c_void;
    fn dlclose(handle: *mut c_void) -> i32;
    fn geteuid() -> u32;
}

/// Optional dynamically loaded NDK AAudio vtable.
#[derive(Clone, Copy)]
struct AAudioApi {
    create_builder: extern "C" fn(*mut *mut c_void) -> i32,
    set_direction: extern "C" fn(*mut c_void, i32),
    set_sample_rate: extern "C" fn(*mut c_void, i32),
    set_channel_count: extern "C" fn(*mut c_void, i32),
    set_format: extern "C" fn(*mut c_void, i32),
    set_perf_mode: extern "C" fn(*mut c_void, i32),
    open_stream: extern "C" fn(*mut c_void, *mut *mut c_void) -> i32,
    delete_builder: extern "C" fn(*mut c_void) -> i32,
    request_start: extern "C" fn(*mut c_void) -> i32,
    write: extern "C" fn(*mut c_void, *const c_void, i32, i64) -> i32,
    read: extern "C" fn(*mut c_void, *mut c_void, i32, i64) -> i32,
    close: extern "C" fn(*mut c_void) -> i32,
}

static AAUDIO_API: OnceLock<Option<AAudioApi>> = OnceLock::new();

impl AAudioApi {
    fn load() -> Option<&'static Self> {
        AAUDIO_API.get_or_init(Self::try_load).as_ref()
    }

    fn try_load() -> Option<Self> {
        unsafe {
            let handle = dlopen(b"libaaudio.so\0".as_ptr(), RTLD_LAZY);
            if handle.is_null() {
                return None;
            }
            macro_rules! sym {
                ($name:expr) => {{
                    let p = dlsym(handle, $name.as_ptr());
                    if p.is_null() {
                        let _ = dlclose(handle);
                        return None;
                    }
                    core::mem::transmute(p)
                }};
            }
            Some(Self {
                create_builder: sym!(b"AAudio_createStreamBuilder\0"),
                set_direction: sym!(b"AAudioStreamBuilder_setDirection\0"),
                set_sample_rate: sym!(b"AAudioStreamBuilder_setSampleRate\0"),
                set_channel_count: sym!(b"AAudioStreamBuilder_setChannelCount\0"),
                set_format: sym!(b"AAudioStreamBuilder_setFormat\0"),
                set_perf_mode: sym!(b"AAudioStreamBuilder_setPerformanceMode\0"),
                open_stream: sym!(b"AAudioStreamBuilder_openStream\0"),
                delete_builder: sym!(b"AAudioStreamBuilder_delete\0"),
                request_start: sym!(b"AAudioStream_requestStart\0"),
                write: sym!(b"AAudioStream_write\0"),
                read: sym!(b"AAudioStream_read\0"),
                close: sym!(b"AAudioStream_close\0"),
            })
        }
    }
}

enum AAudioOpenResult {
    Ready(AAudioStreamHandle),
    Unavailable,
    Failed(i32),
}

struct AAudioStreamHandle {
    api: &'static AAudioApi,
    stream: *mut c_void,
}

impl AAudioStreamHandle {
    fn open(direction: u8, sample_rate: i32, channels: i32, format: u8) -> AAudioOpenResult {
        let Some(api) = AAudioApi::load() else {
            return AAudioOpenResult::Unavailable;
        };
        let mut builder: *mut c_void = core::ptr::null_mut();
        let brc = (api.create_builder)(&mut builder);
        if brc != 0 || builder.is_null() {
            eprintln!("aaudio-bridge: AAudio_createStreamBuilder failed: rc={brc}");
            return AAudioOpenResult::Failed(brc);
        }
        (api.set_direction)(builder, direction as i32);
        (api.set_sample_rate)(builder, sample_rate);
        (api.set_channel_count)(builder, channels);
        (api.set_format)(builder, format as i32);
        (api.set_perf_mode)(builder, 12); // AAUDIO_PERFORMANCE_MODE_LOW_LATENCY

        let mut stream: *mut c_void = core::ptr::null_mut();
        let rc = (api.open_stream)(builder, &mut stream);
        let _ = (api.delete_builder)(builder);
        if rc != 0 || stream.is_null() {
            eprintln!("aaudio-bridge: AAudioStreamBuilder_openStream failed: rc={rc}");
            return AAudioOpenResult::Failed(rc);
        }
        let start_rc = (api.request_start)(stream);
        if start_rc < 0 {
            eprintln!("aaudio-bridge: AAudioStream_requestStart failed: rc={start_rc}");
            let _ = (api.close)(stream);
            return AAudioOpenResult::Failed(start_rc);
        }
        AAudioOpenResult::Ready(Self { api, stream })
    }

    fn write_frames(&self, buf: &[u8], frames: i32) -> i32 {
        (self.api.write)(self.stream, buf.as_ptr() as *const c_void, frames, 50_000_000)
    }

    fn read_frames(&self, buf: &mut [u8], frames: i32) -> i32 {
        (self.api.read)(self.stream, buf.as_mut_ptr() as *mut c_void, frames, 50_000_000)
    }
}

impl Drop for AAudioStreamHandle {
    fn drop(&mut self) {
        let _ = (self.api.close)(self.stream);
    }
}

/// Wire handshake header (16 bytes):
/// `[magic:4="DLAA"][direction:1][format:1][channels:2][sample_rate:4][reserved:4]`
fn handle_audio_client(mut stream: UnixStream) -> io::Result<()> {
    let mut hdr = [0u8; 16];
    stream.read_exact(&mut hdr)?;
    if hdr[0..4] != AAUDIO_MAGIC {
        stream.write_all(b"ERR!")?;
        return Err(io::Error::new(io::ErrorKind::InvalidData, "bad DLAA magic"));
    }
    let direction = hdr[4];
    let format = hdr[5];
    let channels = u16::from_le_bytes([hdr[6], hdr[7]]) as i32;
    let sample_rate = i32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]);
    if direction != DIR_OUTPUT && direction != DIR_INPUT {
        stream.write_all(b"ERR!")?;
        stream.flush()?;
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid audio direction: {direction}"),
        ));
    }
    if format != FMT_PCM_I16 && format != FMT_PCM_FLOAT {
        stream.write_all(b"ERR!")?;
        stream.flush()?;
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid audio format: {format}"),
        ));
    }
    if !(1..=8).contains(&channels) {
        stream.write_all(b"ERR!")?;
        stream.flush()?;
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid channel count: {channels}"),
        ));
    }
    if !(8_000..=192_000).contains(&sample_rate) {
        stream.write_all(b"ERR!")?;
        stream.flush()?;
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid sample rate: {sample_rate}"),
        ));
    }
    let bytes_per_sample = if format == FMT_PCM_FLOAT { 4 } else { 2 };
    let frame_bytes = (channels as usize) * bytes_per_sample;

    let aaudio = match AAudioStreamHandle::open(direction, sample_rate, channels, format) {
        AAudioOpenResult::Ready(handle) => Some(handle),
        AAudioOpenResult::Unavailable => {
            eprintln!("aaudio-bridge: WARNING: libaaudio.so unavailable; falling back to null-sink (OKNS)");
            None
        }
        AAudioOpenResult::Failed(rc) => {
            eprintln!("aaudio-bridge: failed to start AAudio stream (rc={rc}); rejecting client with ERR!");
            stream.write_all(b"ERR!")?;
            stream.flush()?;
            return Err(io::Error::new(
                io::ErrorKind::Other,
                format!("AAudio stream failed: rc={rc}"),
            ));
        }
    };
    let mode_tag = if aaudio.is_some() { b"OKAA" } else { b"OKNS" }; // AAudio vs NullSink
    stream.write_all(mode_tag)?;
    stream.flush()?;

    let mut chunk = vec![0u8; frame_bytes * 256];
    if direction == DIR_OUTPUT {
        loop {
            let mut len_buf = [0u8; 4];
            if stream.read_exact(&mut len_buf).is_err() {
                break;
            }
            let nbytes = u32::from_le_bytes(len_buf) as usize;
            if nbytes == 0 || nbytes > 65_536 || nbytes % frame_bytes != 0 {
                break;
            }
            if chunk.len() < nbytes {
                chunk.resize(nbytes, 0);
            }
            if stream.read_exact(&mut chunk[..nbytes]).is_err() {
                break;
            }
            let frames = (nbytes / frame_bytes) as i32;
            if let Some(ref handle) = aaudio {
                let wrote = handle.write_frames(&chunk[..nbytes], frames);
                if wrote < 0 {
                    eprintln!("aaudio-bridge: AAudioStream_write failed: rc={wrote}");
                    break;
                }
            }
        }
    } else if direction == DIR_INPUT {
        loop {
            let frames = 256i32;
            let bytes = frames as usize * frame_bytes;
            if let Some(ref handle) = aaudio {
                let got = handle.read_frames(&mut chunk[..bytes], frames);
                if got <= 0 {
                    eprintln!("aaudio-bridge: AAudioStream_read failed or EOF: rc={got}");
                    break;
                }
                let out_len = (got as usize).min(frames as usize) * frame_bytes;
                if stream.write_all(&(out_len as u32).to_le_bytes()).is_err() {
                    break;
                }
                if stream.write_all(&chunk[..out_len]).is_err() {
                    break;
                }
            } else {
                chunk[..bytes].fill(0);
                if stream.write_all(&(bytes as u32).to_le_bytes()).is_err() {
                    break;
                }
                if stream.write_all(&chunk[..bytes]).is_err() {
                    break;
                }
            }
            stream.flush()?;
        }
    }
    Ok(())
}

pub fn run_audio_bridge(run_dir: &str) -> io::Result<()> {
    fs::create_dir_all(run_dir)?;
    fs::set_permissions(run_dir, fs::Permissions::from_mode(0o700))?;
    let sock_path = format!("{run_dir}/aaudio.sock");
    let _ = fs::remove_file(&sock_path);
    let listener = UnixListener::bind(&sock_path)?;
    fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o700))?;
    let allowed_uid = unsafe { geteuid() };
    eprintln!("aaudio-bridge: listening on {sock_path} (uid={allowed_uid})");

    for conn in listener.incoming() {
        let stream = match conn {
            Ok(s) => s,
            Err(_) => continue,
        };
        if let Err(e) = verify_peer_uid(&stream, allowed_uid) {
            eprintln!("aaudio-bridge: rejected client: {e}");
            continue;
        }
        thread::spawn(move || {
            let _ = handle_audio_client(stream);
        });
    }
    Ok(())
}
