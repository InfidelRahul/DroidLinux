//! Minimal little-endian D-Bus v1 wire protocol codec and SASL EXTERNAL auth.

#![allow(dead_code)]

use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixStream;

pub const MSG_METHOD_CALL: u8 = 1;
pub const MSG_METHOD_RETURN: u8 = 2;
pub const MSG_ERROR: u8 = 3;
pub const MSG_SIGNAL: u8 = 4;

const SOL_SOCKET: i32 = 1;
const SCM_RIGHTS: i32 = 1;
const SO_PEERCRED: i32 = 17;

pub const MAX_HEADER_FIELDS_BYTES: usize = 1024 * 1024; // 1 MiB
pub const MAX_BODY_BYTES: usize = 16 * 1024 * 1024; // 16 MiB
const MAX_AUTH_LINE_BYTES: usize = 4096;

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct UCred {
    pub pid: i32,
    pub uid: u32,
    pub gid: u32,
}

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
    fn sendmsg(fd: i32, msg: *const MsgHdr, flags: i32) -> isize;
    fn getsockopt(
        fd: i32,
        level: i32,
        optname: i32,
        optval: *mut u8,
        optlen: *mut u32,
    ) -> i32;
    fn geteuid() -> u32;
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

#[derive(Clone, Debug, Default)]
pub struct DBusMessage {
    pub msg_type: u8,
    pub flags: u8,
    pub serial: u32,
    pub path: Option<String>,
    pub interface: Option<String>,
    pub member: Option<String>,
    pub error_name: Option<String>,
    pub reply_serial: Option<u32>,
    pub destination: Option<String>,
    pub sender: Option<String>,
    pub signature: String,
    pub body: Vec<u8>,
    pub fds: Vec<i32>,
}

/// Binary writer respecting D-Bus v1 alignment rules (little-endian).
#[derive(Default)]
pub struct Writer {
    pub buf: Vec<u8>,
}

impl Writer {
    pub fn align(&mut self, n: usize) {
        let rem = self.buf.len() % n;
        if rem != 0 {
            self.buf.resize(self.buf.len() + (n - rem), 0);
        }
    }

    pub fn write_u8(&mut self, v: u8) {
        self.buf.push(v);
    }

    pub fn write_bool(&mut self, v: bool) {
        self.write_u32(u32::from(v));
    }

    pub fn write_u32(&mut self, v: u32) {
        self.align(4);
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub fn write_string(&mut self, s: &str) {
        let bytes = s.as_bytes();
        self.write_u32(bytes.len() as u32);
        self.buf.extend_from_slice(bytes);
        self.buf.push(0);
    }

    pub fn write_object_path(&mut self, p: &str) {
        self.write_string(p);
    }

    pub fn write_signature(&mut self, sig: &str) {
        let bytes = sig.as_bytes();
        self.buf.push(bytes.len() as u8);
        self.buf.extend_from_slice(bytes);
        self.buf.push(0);
    }

    pub fn write_variant_string(&mut self, s: &str) {
        self.write_signature("s");
        self.write_string(s);
    }

    pub fn write_variant_bool(&mut self, b: bool) {
        self.write_signature("b");
        self.write_bool(b);
    }

    pub fn write_variant_object_path(&mut self, p: &str) {
        self.write_signature("o");
        self.write_object_path(p);
    }

    pub fn write_variant_so(&mut self, s: &str, o: &str) {
        self.write_signature("(so)");
        self.align(8);
        self.write_string(s);
        self.write_object_path(o);
    }

    pub fn write_variant_uo(&mut self, u: u32, o: &str) {
        self.write_signature("(uo)");
        self.align(8);
        self.write_u32(u);
        self.write_object_path(o);
    }

    pub fn write_array<F>(&mut self, elem_align: usize, f: F)
    where
        F: FnOnce(&mut Writer),
    {
        self.align(4);
        let len_pos = self.buf.len();
        self.buf.extend_from_slice(&0u32.to_le_bytes());
        self.align(elem_align);
        let start = self.buf.len();
        f(self);
        let len = (self.buf.len() - start) as u32;
        self.buf[len_pos..len_pos + 4].copy_from_slice(&len.to_le_bytes());
    }

    pub fn write_dict_entry<F>(&mut self, key: &str, f: F)
    where
        F: FnOnce(&mut Writer),
    {
        self.align(8);
        self.write_string(key);
        f(self);
    }

    pub fn write_header_field_str(&mut self, code: u8, sig: &str, val: &str) {
        self.align(8);
        self.write_u8(code);
        self.write_signature(sig);
        self.write_string(val);
    }

    pub fn write_header_field_sig(&mut self, code: u8, val: &str) {
        self.align(8);
        self.write_u8(code);
        self.write_signature("g");
        self.write_signature(val);
    }

    pub fn write_header_field_u32(&mut self, code: u8, val: u32) {
        self.align(8);
        self.write_u8(code);
        self.write_signature("u");
        self.write_u32(val);
    }
}

/// Binary reader respecting D-Bus v1 alignment rules (little-endian).
pub struct Reader<'a> {
    data: &'a [u8],
    pub pos: usize,
}

impl<'a> Reader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    pub fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.pos)
    }

    pub fn align(&mut self, n: usize) {
        let rem = self.pos % n;
        if rem != 0 {
            self.pos = (self.pos + (n - rem)).min(self.data.len());
        }
    }

    pub fn read_u8(&mut self) -> io::Result<u8> {
        if self.pos >= self.data.len() {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof u8"));
        }
        let b = self.data[self.pos];
        self.pos += 1;
        Ok(b)
    }

    pub fn read_u32(&mut self) -> io::Result<u32> {
        self.align(4);
        if self.pos + 4 > self.data.len() {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof u32"));
        }
        let v = u32::from_le_bytes(self.data[self.pos..self.pos + 4].try_into().unwrap());
        self.pos += 4;
        Ok(v)
    }

    pub fn read_bool(&mut self) -> io::Result<bool> {
        Ok(self.read_u32()? != 0)
    }

    pub fn read_string(&mut self) -> io::Result<String> {
        let len = self.read_u32()? as usize;
        if self.pos + len + 1 > self.data.len() {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof str"));
        }
        let s = String::from_utf8_lossy(&self.data[self.pos..self.pos + len]).into_owned();
        self.pos += len + 1; // skip trailing NUL
        Ok(s)
    }

    pub fn read_signature(&mut self) -> io::Result<String> {
        let len = self.read_u8()? as usize;
        if self.pos + len + 1 > self.data.len() {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof sig"));
        }
        let s = String::from_utf8_lossy(&self.data[self.pos..self.pos + len]).into_owned();
        self.pos += len + 1;
        Ok(s)
    }
}

pub fn encode_message(msg: &DBusMessage) -> Vec<u8> {
    let mut w = Writer::default();
    w.write_u8(b'l');
    w.write_u8(msg.msg_type);
    w.write_u8(msg.flags);
    w.write_u8(1); // D-Bus protocol version
    w.write_u32(msg.body.len() as u32);
    w.write_u32(msg.serial);

    w.write_array(8, |hw| {
        if let Some(p) = &msg.path {
            hw.write_header_field_str(FIELD_PATH, "o", p);
        }
        if let Some(i) = &msg.interface {
            hw.write_header_field_str(FIELD_INTERFACE, "s", i);
        }
        if let Some(m) = &msg.member {
            hw.write_header_field_str(FIELD_MEMBER, "s", m);
        }
        if let Some(e) = &msg.error_name {
            hw.write_header_field_str(FIELD_ERROR_NAME, "s", e);
        }
        if let Some(rs) = msg.reply_serial {
            hw.write_header_field_u32(FIELD_REPLY_SERIAL, rs);
        }
        if let Some(d) = &msg.destination {
            hw.write_header_field_str(FIELD_DESTINATION, "s", d);
        }
        if !msg.signature.is_empty() {
            hw.write_header_field_sig(FIELD_SIGNATURE, &msg.signature);
        }
        if !msg.fds.is_empty() {
            hw.write_header_field_u32(FIELD_UNIX_FDS, msg.fds.len() as u32);
        }
    });

    w.align(8);
    w.buf.extend_from_slice(&msg.body);
    w.buf
}

/// Write an encoded D-Bus message, attaching any Unix file descriptors via `SCM_RIGHTS`.
pub fn send_message(stream: &mut UnixStream, msg: &DBusMessage) -> io::Result<()> {
    let bytes = encode_message(msg);
    if msg.fds.is_empty() {
        stream.write_all(&bytes)?;
        return stream.flush();
    }
    let fd = stream.as_raw_fd();
    let fds_bytes = msg.fds.len() * std::mem::size_of::<i32>();
    let cmsg_len = std::mem::size_of::<CmsgHdr>() + fds_bytes;
    let align = std::mem::size_of::<usize>();
    let cmsg_space = (cmsg_len + align - 1) & !(align - 1);
    let mut ctrl = vec![0u8; cmsg_space];
    let hdr = CmsgHdr {
        cmsg_len,
        cmsg_level: SOL_SOCKET,
        cmsg_type: SCM_RIGHTS,
    };
    unsafe {
        std::ptr::write_unaligned(ctrl.as_mut_ptr() as *mut CmsgHdr, hdr);
        std::ptr::copy_nonoverlapping(
            msg.fds.as_ptr() as *const u8,
            ctrl.as_mut_ptr().add(std::mem::size_of::<CmsgHdr>()),
            fds_bytes,
        );
    }
    let mut offset = 0usize;
    let mut sent_fds = false;
    while offset < bytes.len() {
        let mut iov = IoVec {
            iov_base: bytes[offset..].as_ptr() as *mut u8,
            iov_len: bytes.len() - offset,
        };
        let mh = if !sent_fds {
            MsgHdr {
                msg_name: std::ptr::null_mut(),
                msg_namelen: 0,
                msg_iov: &mut iov,
                msg_iovlen: 1,
                msg_control: ctrl.as_mut_ptr(),
                msg_controllen: ctrl.len(),
                msg_flags: 0,
            }
        } else {
            MsgHdr {
                msg_name: std::ptr::null_mut(),
                msg_namelen: 0,
                msg_iov: &mut iov,
                msg_iovlen: 1,
                msg_control: std::ptr::null_mut(),
                msg_controllen: 0,
                msg_flags: 0,
            }
        };
        let n = unsafe { sendmsg(fd, &mh, 0) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "sendmsg returned 0"));
        }
        sent_fds = true;
        offset += n as usize;
    }
    Ok(())
}

pub fn read_message<R: Read>(stream: &mut R) -> io::Result<DBusMessage> {
    let mut fixed = [0u8; 16];
    stream.read_exact(&mut fixed)?;
    if fixed[0] != b'l' {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "only little-endian D-Bus messages are supported",
        ));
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
    stream.read_exact(&mut hdr_buf)?;

    let mut body = vec![0u8; body_len];
    if body_len > 0 {
        stream.read_exact(&mut body)?;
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
        let _vsig = r.read_signature()?;
        match code {
            FIELD_PATH => msg.path = Some(r.read_string()?),
            FIELD_INTERFACE => msg.interface = Some(r.read_string()?),
            FIELD_MEMBER => msg.member = Some(r.read_string()?),
            FIELD_ERROR_NAME => msg.error_name = Some(r.read_string()?),
            FIELD_REPLY_SERIAL => msg.reply_serial = Some(r.read_u32()?),
            FIELD_DESTINATION => msg.destination = Some(r.read_string()?),
            FIELD_SENDER => msg.sender = Some(r.read_string()?),
            FIELD_SIGNATURE => msg.signature = r.read_signature()?,
            FIELD_UNIX_FDS => {
                let _ = r.read_u32()?;
            }
            _ => {
                // Skip unknown header fields cleanly by matching their variant signature.
                match _vsig.as_str() {
                    "y" => { let _ = r.read_u8()?; }
                    "u" | "h" | "i" | "b" => { let _ = r.read_u32()?; }
                    "s" | "o" => { let _ = r.read_string()?; }
                    "g" => { let _ = r.read_signature()?; }
                    _ => break,
                }
            }
        }
    }

    Ok(msg)
}

/// Perform client-side D-Bus SASL `EXTERNAL` handshake against `dbus-daemon`.
/// Returns `true` if `NEGOTIATE_UNIX_FD` succeeded (`AGREE_UNIX_FD`).
pub fn sasl_client_auth(stream: &mut UnixStream, uid: u32) -> io::Result<bool> {
    let uid_str = uid.to_string();
    let mut hex_uid = String::with_capacity(uid_str.len() * 2);
    for b in uid_str.bytes() {
        hex_uid.push_str(&format!("{b:02x}"));
    }
    let req = format!("\0AUTH EXTERNAL {hex_uid}\r\n");
    stream.write_all(req.as_bytes())?;
    stream.flush()?;

    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    if !line.starts_with("OK ") {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("SASL EXTERNAL auth rejected: {}", line.trim()),
        ));
    }
    stream.write_all(b"NEGOTIATE_UNIX_FD\r\n")?;
    stream.flush()?;
    line.clear();
    reader.read_line(&mut line)?;
    let unix_fd_ok = line.starts_with("AGREE_UNIX_FD");

    stream.write_all(b"BEGIN\r\n")?;
    stream.flush()?;
    Ok(unix_fd_ok)
}

/// Query and verify kernel-attested `SO_PEERCRED` credentials (same effective UID or root).
pub fn verify_peer_cred(stream: &UnixStream) -> io::Result<UCred> {
    let mut cred = UCred {
        pid: 0,
        uid: u32::MAX,
        gid: u32::MAX,
    };
    let mut len = std::mem::size_of::<UCred>() as u32;
    let rc = unsafe {
        getsockopt(
            stream.as_raw_fd(),
            SOL_SOCKET,
            SO_PEERCRED,
            &mut cred as *mut UCred as *mut u8,
            &mut len,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    if len as usize != std::mem::size_of::<UCred>() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unexpected SO_PEERCRED size: {len}"),
        ));
    }
    let my_uid = unsafe { geteuid() };
    if cred.uid != my_uid && cred.uid != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("SO_PEERCRED uid mismatch: peer={} server={my_uid}", cred.uid),
        ));
    }
    Ok(cred)
}

/// Decode D-Bus SASL `EXTERNAL` hex-encoded decimal UID bytes.
pub fn decode_hex_uid(hex: &str) -> io::Result<u32> {
    let hex = hex.trim();
    if hex.is_empty() || hex.len() > 64 || hex.len() % 2 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid hex-encoded SASL EXTERNAL uid",
        ));
    }
    let bytes = hex.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len() / 2);
    let mut i = 0;
    while i < bytes.len() {
        let pair = std::str::from_utf8(&bytes[i..i + 2]).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "non-utf8 hex uid")
        })?;
        let b = u8::from_str_radix(pair, 16).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "bad hex digit in uid")
        })?;
        decoded.push(b);
        i += 2;
    }
    let s = std::str::from_utf8(&decoded).map_err(|_| {
        io::Error::new(io::ErrorKind::InvalidData, "non-utf8 decoded uid")
    })?;
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "non-decimal decoded uid",
        ));
    }
    s.parse::<u32>().map_err(|_| {
        io::Error::new(io::ErrorKind::InvalidData, "uid overflow")
    })
}

/// Read a single unbuffered SASL line so pipelined bytes after `BEGIN\r\n` remain unread.
pub fn read_auth_line(stream: &mut UnixStream) -> io::Result<Option<String>> {
    let mut buf = Vec::with_capacity(64);
    let mut b = [0u8; 1];
    loop {
        match stream.read(&mut b) {
            Ok(0) => {
                if buf.is_empty() {
                    return Ok(None);
                }
                break;
            }
            Ok(_) => {
                buf.push(b[0]);
                if b[0] == b'\n' {
                    break;
                }
                if buf.len() >= MAX_AUTH_LINE_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "SASL auth line too long",
                    ));
                }
            }
            Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(Some(String::from_utf8_lossy(&buf).into_owned()))
}

/// Perform server-side D-Bus SASL `EXTERNAL` handshake for standalone `--listen` mode.
/// Verifies `SO_PEERCRED` (same effective UID or root), checks any provided `EXTERNAL`
/// hex UID against the kernel-attested peer UID, and returns `true` if `NEGOTIATE_UNIX_FD`
/// succeeded (`AGREE_UNIX_FD`).
pub fn sasl_server_auth(stream: &mut UnixStream) -> io::Result<bool> {
    let peer = verify_peer_cred(stream)?;
    let mut nul = [0u8; 1];
    stream.read_exact(&mut nul)?;
    if nul[0] != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "missing SASL NUL byte",
        ));
    }
    let mut authenticated = false;
    let mut awaiting_data = false;
    let mut unix_fd_negotiated = false;
    loop {
        let Some(line) = read_auth_line(stream)? else {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "auth closed"));
        };
        let trimmed = line.trim();
        if trimmed == "AUTH EXTERNAL" {
            awaiting_data = true;
            authenticated = false;
            unix_fd_negotiated = false;
            stream.write_all(b"DATA\r\n")?;
        } else if let Some(hex) = trimmed.strip_prefix("AUTH EXTERNAL ") {
            awaiting_data = false;
            unix_fd_negotiated = false;
            if matches!(decode_hex_uid(hex), Ok(uid) if uid == peer.uid) {
                authenticated = true;
                stream.write_all(b"OK 64726f69646c696e75786c6f67696e31\r\n")?;
            } else {
                authenticated = false;
                stream.write_all(b"REJECTED EXTERNAL\r\n")?;
            }
        } else if trimmed == "DATA" {
            if awaiting_data {
                awaiting_data = false;
                authenticated = true;
                stream.write_all(b"OK 64726f69646c696e75786c6f67696e31\r\n")?;
            } else {
                stream.write_all(b"REJECTED EXTERNAL\r\n")?;
            }
        } else if let Some(hex) = trimmed.strip_prefix("DATA ") {
            if awaiting_data && matches!(decode_hex_uid(hex), Ok(uid) if uid == peer.uid) {
                awaiting_data = false;
                authenticated = true;
                stream.write_all(b"OK 64726f69646c696e75786c6f67696e31\r\n")?;
            } else {
                awaiting_data = false;
                authenticated = false;
                stream.write_all(b"REJECTED EXTERNAL\r\n")?;
            }
        } else if trimmed == "NEGOTIATE_UNIX_FD" {
            if authenticated {
                unix_fd_negotiated = true;
                stream.write_all(b"AGREE_UNIX_FD\r\n")?;
            } else {
                stream.write_all(b"ERROR\r\n")?;
            }
        } else if trimmed == "BEGIN" {
            if authenticated {
                stream.flush()?;
                return Ok(unix_fd_negotiated);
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
