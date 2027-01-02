//! Minimal per-user `org.freedesktop.systemd1` peer D-Bus listener on
//! `<run_dir>/user-<uid>/systemd/private` so `systemd-run --user --scope`
//! (used unconditionally by GNOME Ptyxis 50+, podman, etc.) succeeds on
//! hybrid-native non-systemd Linux boots without modifying the guest rootfs.

use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;

use crate::dbus_wire::{
    decode_hex_uid, read_auth_line, send_message, verify_peer_cred, DBusMessage, Reader, Writer,
    MAX_BODY_BYTES, MAX_HEADER_FIELDS_BYTES, MSG_ERROR, MSG_METHOD_CALL, MSG_METHOD_RETURN,
    MSG_SIGNAL,
};

const SOL_SOCKET: i32 = 1;
const SCM_RIGHTS: i32 = 1;
const MSG_CMSG_CLOEXEC: i32 = 0x4000_0000;

#[repr(C)]
struct IoVec {
    iov_base: *mut u8,
    iov_len: usize,
}

#[repr(C)]
struct MsgHdr {
    msg_name: *mut u8,
    msg_namelen: u32,
    msg_iov: *mut IoVec,
    msg_iovlen: usize,
    msg_control: *mut u8,
    msg_controllen: usize,
    msg_flags: i32,
}

#[repr(C)]
struct CmsgHdr {
    cmsg_len: usize,
    cmsg_level: i32,
    cmsg_type: i32,
}

extern "C" {
    fn recvmsg(fd: i32, msg: *mut MsgHdr, flags: i32) -> isize;
    fn close(fd: i32) -> i32;
}

const FIELD_PATH: u8 = 1;
const FIELD_INTERFACE: u8 = 2;
const FIELD_MEMBER: u8 = 3;
const FIELD_ERROR_NAME: u8 = 4;
const FIELD_REPLY_SERIAL: u8 = 5;
const FIELD_DESTINATION: u8 = 6;
const FIELD_SENDER: u8 = 7;
const FIELD_SIGNATURE: u8 = 8;
const FIELD_UNIX_FDS: u8 = 9;

fn recv_exact_drain_fds(stream: &UnixStream, dst: &mut [u8]) -> io::Result<()> {
    let fd = stream.as_raw_fd();
    let mut got = 0usize;
    let mut ctrl = [0u8; 256];
    while got < dst.len() {
        let mut iov = IoVec {
            iov_base: unsafe { dst.as_mut_ptr().add(got) },
            iov_len: dst.len() - got,
        };
        let mut hdr = MsgHdr {
            msg_name: std::ptr::null_mut(),
            msg_namelen: 0,
            msg_iov: &mut iov,
            msg_iovlen: 1,
            msg_control: ctrl.as_mut_ptr(),
            msg_controllen: ctrl.len(),
            msg_flags: 0,
        };
        let n = unsafe { recvmsg(fd, &mut hdr, MSG_CMSG_CLOEXEC) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof"));
        }
        // Immediately close any SCM_RIGHTS fds (e.g. systemd-run PIDFDs) so nothing leaks.
        let mut off = 0usize;
        let chdr_size = std::mem::size_of::<CmsgHdr>();
        while off + chdr_size <= hdr.msg_controllen {
            let ch = unsafe { std::ptr::read_unaligned(ctrl.as_ptr().add(off) as *const CmsgHdr) };
            if ch.cmsg_len < chdr_size || off + ch.cmsg_len > hdr.msg_controllen {
                break;
            }
            if ch.cmsg_level == SOL_SOCKET && ch.cmsg_type == SCM_RIGHTS {
                let data_len = ch.cmsg_len - chdr_size;
                let fd_count = data_len / 4;
                for i in 0..fd_count {
                    let rfd = unsafe {
                        std::ptr::read_unaligned(
                            ctrl.as_ptr().add(off + chdr_size + i * 4) as *const i32,
                        )
                    };
                    if rfd >= 0 {
                        unsafe { close(rfd) };
                    }
                }
            }
            off += (ch.cmsg_len + 7) & !7;
        }
        got += n as usize;
    }
    Ok(())
}

fn read_message_drain_fds(stream: &UnixStream) -> io::Result<DBusMessage> {
    let mut fixed = [0u8; 16];
    recv_exact_drain_fds(stream, &mut fixed)?;
    if fixed[0] != b'l' {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "non-LE dbus message"));
    }
    let msg_type = fixed[1];
    let flags = fixed[2];
    let body_len = u32::from_le_bytes([fixed[4], fixed[5], fixed[6], fixed[7]]) as usize;
    let serial = u32::from_le_bytes([fixed[8], fixed[9], fixed[10], fixed[11]]);
    let fields_len = u32::from_le_bytes([fixed[12], fixed[13], fixed[14], fixed[15]]) as usize;
    if fields_len > MAX_HEADER_FIELDS_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("D-Bus header fields length {fields_len} exceeds limit {MAX_HEADER_FIELDS_BYTES}"),
        ));
    }
    if body_len > MAX_BODY_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("D-Bus body length {body_len} exceeds limit {MAX_BODY_BYTES}"),
        ));
    }
    let pad = (8 - (fields_len % 8)) % 8;
    let mut hdr_buf = vec![0u8; fields_len + pad];
    recv_exact_drain_fds(stream, &mut hdr_buf)?;
    let mut body = vec![0u8; body_len];
    if body_len > 0 {
        recv_exact_drain_fds(stream, &mut body)?;
    }
    let mut msg = DBusMessage {
        msg_type,
        flags,
        serial,
        body,
        ..Default::default()
    };
    let mut r = Reader::new(&hdr_buf[..fields_len]);
    while r.remaining() > 0 {
        r.align(8);
        if r.remaining() < 2 {
            break;
        }
        let code = r.read_u8()?;
        let vsig = r.read_signature()?;
        match code {
            FIELD_PATH => msg.path = Some(r.read_string()?),
            FIELD_INTERFACE => msg.interface = Some(r.read_string()?),
            FIELD_MEMBER => msg.member = Some(r.read_string()?),
            FIELD_ERROR_NAME => msg.error_name = Some(r.read_string()?),
            FIELD_REPLY_SERIAL => msg.reply_serial = Some(r.read_u32()?),
            FIELD_DESTINATION => msg.destination = Some(r.read_string()?),
            FIELD_SENDER => msg.sender = Some(r.read_string()?),
            FIELD_SIGNATURE => msg.signature = r.read_signature()?,
            FIELD_UNIX_FDS => { let _ = r.read_u32()?; }
            _ => match vsig.as_str() {
                "y" => { let _ = r.read_u8()?; }
                "u" | "h" | "i" | "b" => { let _ = r.read_u32()?; }
                "s" | "o" => { let _ = r.read_string()?; }
                "g" => { let _ = r.read_signature()?; }
                _ => break,
            },
        }
    }
    Ok(msg)
}

const PATH_SYSTEMD: &str = "/org/freedesktop/systemd1";
const PATH_UNIT_SELF: &str = "/org/freedesktop/systemd1/unit/self";
const IFACE_MANAGER: &str = "org.freedesktop.systemd1.Manager";
const IFACE_UNIT: &str = "org.freedesktop.systemd1.Unit";
const IFACE_PROPS: &str = "org.freedesktop.DBus.Properties";
const IFACE_PEER: &str = "org.freedesktop.DBus.Peer";
const SERVER_GUID: &str = "64726f69646c696e757873636f706531";

static NEXT_JOB_ID: AtomicU32 = AtomicU32::new(1);

/// Unbuffered server-side SASL `EXTERNAL` handshake enforcing `SO_PEERCRED`
/// (same effective UID or root) and handling `sd-bus`'s pipelined
/// `AUTH EXTERNAL\r\nDATA\r\nNEGOTIATE_UNIX_FD\r\nBEGIN\r\n` sequence.
/// Replies `AGREE_UNIX_FD` so `systemd-run` completes negotiation; any
/// `SCM_RIGHTS` PIDFDs sent on the socket are drained and closed on receive.
fn sasl_peer_auth(stream: &mut UnixStream) -> io::Result<()> {
    let peer = verify_peer_cred(stream)?;
    let mut nul = [0u8; 1];
    stream.read_exact(&mut nul)?;
    if nul[0] != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "missing SASL NUL byte",
        ));
    }
    let mut awaiting_data = false;
    let mut authenticated = false;
    loop {
        let Some(line) = read_auth_line(stream)? else {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "auth closed"));
        };
        let trimmed = line.trim();
        if trimmed == "AUTH EXTERNAL" {
            awaiting_data = true;
            authenticated = false;
            stream.write_all(b"DATA\r\n")?;
        } else if let Some(hex) = trimmed.strip_prefix("AUTH EXTERNAL ") {
            awaiting_data = false;
            if matches!(decode_hex_uid(hex), Ok(uid) if uid == peer.uid) {
                authenticated = true;
                stream.write_all(format!("OK {SERVER_GUID}\r\n").as_bytes())?;
            } else {
                authenticated = false;
                stream.write_all(b"REJECTED EXTERNAL\r\n")?;
            }
        } else if trimmed == "DATA" {
            if awaiting_data {
                awaiting_data = false;
                authenticated = true;
                stream.write_all(format!("OK {SERVER_GUID}\r\n").as_bytes())?;
            } else {
                stream.write_all(b"REJECTED EXTERNAL\r\n")?;
            }
        } else if let Some(hex) = trimmed.strip_prefix("DATA ") {
            if awaiting_data && matches!(decode_hex_uid(hex), Ok(uid) if uid == peer.uid) {
                awaiting_data = false;
                authenticated = true;
                stream.write_all(format!("OK {SERVER_GUID}\r\n").as_bytes())?;
            } else {
                awaiting_data = false;
                authenticated = false;
                stream.write_all(b"REJECTED EXTERNAL\r\n")?;
            }
        } else if trimmed == "NEGOTIATE_UNIX_FD" {
            if authenticated {
                stream.write_all(b"AGREE_UNIX_FD\r\n")?;
            } else {
                stream.write_all(b"ERROR\r\n")?;
            }
        } else if trimmed == "BEGIN" {
            if authenticated {
                stream.flush()?;
                return Ok(());
            }
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "SASL BEGIN before successful EXTERNAL auth",
            ));
        } else {
            awaiting_data = false;
            authenticated = false;
            stream.write_all(b"REJECTED EXTERNAL\r\n")?;
        }
        stream.flush()?;
    }
}

fn reply_ok(serial: u32, req: &DBusMessage, sig: &str, body: Vec<u8>) -> DBusMessage {
    DBusMessage {
        msg_type: MSG_METHOD_RETURN,
        flags: 0,
        serial,
        reply_serial: Some(req.serial),
        destination: req.sender.clone(),
        signature: sig.to_string(),
        body,
        ..Default::default()
    }
}

fn reply_err(serial: u32, req: &DBusMessage, err_name: &str, msg: &str) -> DBusMessage {
    let mut w = Writer::default();
    w.write_string(msg);
    DBusMessage {
        msg_type: MSG_ERROR,
        flags: 0,
        serial,
        reply_serial: Some(req.serial),
        error_name: Some(err_name.to_string()),
        destination: req.sender.clone(),
        signature: "s".to_string(),
        body: w.buf,
        ..Default::default()
    }
}

fn make_invocation_id(uid: u32, job_id: u32) -> [u8; 16] {
    let pid = std::process::id();
    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&uid.to_be_bytes());
    out[4..8].copy_from_slice(&pid.to_be_bytes());
    out[8..12].copy_from_slice(&job_id.to_be_bytes());
    out[12..16].copy_from_slice(&0x444c_5343u32.to_be_bytes()); // "DLSC"
    // Set RFC 4122 version 4 and variant bits for callers validating UUID format.
    out[6] = (out[6] & 0x0f) | 0x40;
    out[8] = (out[8] & 0x3f) | 0x80;
    out
}

fn handle_client(mut stream: UnixStream, uid: u32) -> io::Result<()> {
    sasl_peer_auth(&mut stream)?;
    let serial = AtomicU32::new(1);
    let next_serial = || serial.fetch_add(1, Ordering::Relaxed);
    let mut last_unit_name = String::from("droidlinux-scope.scope");
    let mut last_job_id = 1u32;

    loop {
        let req = match read_message_drain_fds(&stream) {
            Ok(m) => m,
            Err(ref e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::UnexpectedEof
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::BrokenPipe
                ) =>
            {
                return Ok(());
            }
            Err(e) => return Err(e),
        };
        if req.msg_type != MSG_METHOD_CALL {
            continue;
        }
        let path = req.path.as_deref().unwrap_or("");
        let iface = req.interface.as_deref().unwrap_or("");
        let member = req.member.as_deref().unwrap_or("");

        match (path, iface, member) {
            (_, IFACE_PEER, "Ping") => {
                send_message(&mut stream, &reply_ok(next_serial(), &req, "", Vec::new()))?;
            }
            (_, IFACE_PEER, "GetMachineId") => {
                let mut w = Writer::default();
                w.write_string(SERVER_GUID);
                send_message(&mut stream, &reply_ok(next_serial(), &req, "s", w.buf))?;
            }
            (PATH_SYSTEMD, IFACE_MANAGER, "Subscribe")
            | (PATH_SYSTEMD, IFACE_MANAGER, "Unsubscribe") => {
                send_message(&mut stream, &reply_ok(next_serial(), &req, "", Vec::new()))?;
            }
            (PATH_SYSTEMD, IFACE_MANAGER, "StartTransientUnit") => {
                let mut r = Reader::new(&req.body);
                let unit_name = match r.read_string() {
                    Ok(s) if !s.is_empty() => s,
                    _ => "droidlinux-scope.scope".to_string(),
                };
                let job_id = NEXT_JOB_ID.fetch_add(1, Ordering::Relaxed);
                last_unit_name = unit_name.clone();
                last_job_id = job_id;
                let job_path = format!("/org/freedesktop/systemd1/job/{job_id}");

                let mut w = Writer::default();
                w.write_object_path(&job_path);
                send_message(&mut stream, &reply_ok(next_serial(), &req, "o", w.buf))?;

                // Immediately signal JobRemoved("done") so `systemd-run --scope` execs the command.
                let mut sw = Writer::default();
                sw.write_u32(job_id);
                sw.write_object_path(&job_path);
                sw.write_string(&unit_name);
                sw.write_string("done");
                let sig = DBusMessage {
                    msg_type: MSG_SIGNAL,
                    flags: 0,
                    serial: next_serial(),
                    path: Some(PATH_SYSTEMD.to_string()),
                    interface: Some(IFACE_MANAGER.to_string()),
                    member: Some("JobRemoved".to_string()),
                    signature: "uoss".to_string(),
                    body: sw.buf,
                    ..Default::default()
                };
                send_message(&mut stream, &sig)?;
            }
            (PATH_SYSTEMD, IFACE_MANAGER, "GetUnit") => {
                let mut w = Writer::default();
                w.write_object_path(PATH_UNIT_SELF);
                send_message(&mut stream, &reply_ok(next_serial(), &req, "o", w.buf))?;
            }
            (_, IFACE_PROPS, "Get") => {
                let mut r = Reader::new(&req.body);
                let target_iface = r.read_string().unwrap_or_default();
                let prop = r.read_string().unwrap_or_default();
                if target_iface == IFACE_UNIT && prop == "InvocationID" {
                    let id = make_invocation_id(uid, last_job_id);
                    let mut w = Writer::default();
                    w.write_signature("ay");
                    w.write_u32(id.len() as u32);
                    w.buf.extend_from_slice(&id);
                    send_message(&mut stream, &reply_ok(next_serial(), &req, "v", w.buf))?;
                } else if target_iface == IFACE_UNIT && prop == "Id" {
                    let mut w = Writer::default();
                    w.write_variant_string(&last_unit_name);
                    send_message(&mut stream, &reply_ok(next_serial(), &req, "v", w.buf))?;
                } else {
                    send_message(
                        &mut stream,
                        &reply_err(
                            next_serial(),
                            &req,
                            "org.freedesktop.DBus.Error.UnknownProperty",
                            &format!("Unknown property {target_iface}.{prop}"),
                        ),
                    )?;
                }
            }
            _ => {
                send_message(
                    &mut stream,
                    &reply_err(
                        next_serial(),
                        &req,
                        "org.freedesktop.DBus.Error.UnknownMethod",
                        &format!("Unsupported {iface}.{member} on {path}"),
                    ),
                )?;
            }
        }
    }
}

/// Bind `<run_dir>/user-<uid>/systemd/private` and serve `StartTransientUnit` /
/// `InvocationID` in a detached background thread.
pub fn spawn_user_scope_listener(run_dir: &str, uid: u32) {
    let sd_dir = format!("{run_dir}/user-{uid}/systemd");
    if fs::create_dir_all(&sd_dir).is_err() {
        return;
    }
    let _ = fs::set_permissions(&sd_dir, fs::Permissions::from_mode(0o700));
    let sock_path = format!("{sd_dir}/private");
    let _ = fs::remove_file(&sock_path);
    let listener = match UnixListener::bind(&sock_path) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("logind-shim: bind {sock_path} failed: {e}");
            return;
        }
    };
    let _ = fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600));
    eprintln!("logind-shim: systemd user-scope socket ready at {sock_path}");
    thread::spawn(move || {
        for conn in listener.incoming() {
            if let Ok(stream) = conn {
                thread::spawn(move || {
                    let _ = handle_client(stream, uid);
                });
            }
        }
    });
}
