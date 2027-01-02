//! Low-level Wayland little-endian wire framing, `SCM_RIGHTS` FD passing,
//! and `SO_PEERCRED` UID verification over `AF_UNIX` stream sockets.

#![allow(dead_code)]

use std::io;
use std::os::unix::io::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;

const SOL_SOCKET: i32 = 1;
const SO_PEERCRED: i32 = 17;
const SCM_RIGHTS: i32 = 1;
const MSG_NOSIGNAL: i32 = 0x4000;
const MSG_CMSG_CLOEXEC: i32 = 0x4000_0000;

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
    _pad0: u32,
    msg_iov: *mut IoVec,
    msg_iovlen: usize,
    msg_control: *mut u8,
    msg_controllen: usize,
    msg_flags: i32,
    _pad1: i32,
}

#[repr(C)]
struct CMsgHdr {
    cmsg_len: usize,
    cmsg_level: i32,
    cmsg_type: i32,
}

extern "C" {
    fn getsockopt(
        fd: i32,
        level: i32,
        optname: i32,
        optval: *mut u8,
        optlen: *mut u32,
    ) -> i32;
    fn recvmsg(fd: i32, msg: *mut MsgHdr, flags: i32) -> isize;
    fn sendmsg(fd: i32, msg: *const MsgHdr, flags: i32) -> isize;
    fn close(fd: i32) -> i32;
}

/// Query kernel-verified `SO_PEERCRED` credentials for a connected `AF_UNIX` peer.
pub fn peer_cred(stream: &UnixStream) -> io::Result<UCred> {
    let mut cred = UCred { pid: 0, uid: 0, gid: 0 };
    let mut len = core::mem::size_of::<UCred>() as u32;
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
    if len as usize != core::mem::size_of::<UCred>() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "SO_PEERCRED size mismatch: len={len} expected={}",
                core::mem::size_of::<UCred>()
            ),
        ));
    }
    Ok(cred)
}

/// Verify that the connecting peer matches our allowed UID (`SO_PEERCRED`).
pub fn verify_peer_uid(stream: &UnixStream, expected_uid: u32) -> io::Result<UCred> {
    let cred = peer_cred(stream)?;
    if cred.uid != expected_uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("SO_PEERCRED uid mismatch: peer={} expected={expected_uid}", cred.uid),
        ));
    }
    Ok(cred)
}

pub fn close_fd(fd: RawFd) {
    if fd >= 0 {
        unsafe {
            let _ = close(fd);
        }
    }
}

/// Receive bytes plus up to 8 ancillary `SCM_RIGHTS` file descriptors.
pub fn recv_with_fds(stream: &UnixStream, buf: &mut [u8]) -> io::Result<(usize, Vec<RawFd>)> {
    let mut iov = IoVec {
        iov_base: buf.as_mut_ptr(),
        iov_len: buf.len(),
    };
    let mut cmsg_buf = [0u8; 128];
    let mut hdr = MsgHdr {
        msg_name: core::ptr::null_mut(),
        msg_namelen: 0,
        _pad0: 0,
        msg_iov: &mut iov,
        msg_iovlen: 1,
        msg_control: cmsg_buf.as_mut_ptr(),
        msg_controllen: cmsg_buf.len(),
        msg_flags: 0,
        _pad1: 0,
    };
    let n = unsafe { recvmsg(stream.as_raw_fd(), &mut hdr, MSG_CMSG_CLOEXEC) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut fds = Vec::new();
    let hdr_size = core::mem::size_of::<CMsgHdr>();
    let mut off = 0usize;
    while off + hdr_size <= hdr.msg_controllen {
        let ch: CMsgHdr = unsafe { core::ptr::read_unaligned(cmsg_buf.as_ptr().add(off) as *const _) };
        if ch.cmsg_len < hdr_size || off + ch.cmsg_len > hdr.msg_controllen {
            break;
        }
        if ch.cmsg_level == SOL_SOCKET && ch.cmsg_type == SCM_RIGHTS {
            let data_len = ch.cmsg_len - hdr_size;
            let count = data_len / core::mem::size_of::<RawFd>();
            for i in 0..count {
                let fd = unsafe {
                    core::ptr::read_unaligned(
                        cmsg_buf.as_ptr().add(off + hdr_size + i * 4) as *const RawFd,
                    )
                };
                fds.push(fd);
            }
        }
        // Align to 8 bytes on 64-bit Linux
        let aligned = (ch.cmsg_len + 7) & !7;
        if aligned == 0 {
            break;
        }
        off += aligned;
    }
    Ok((n as usize, fds))
}

/// Send bytes plus optional ancillary `SCM_RIGHTS` file descriptors.
pub fn send_with_fds(stream: &UnixStream, data: &[u8], fds: &[RawFd]) -> io::Result<usize> {
    let mut iov = IoVec {
        iov_base: data.as_ptr() as *mut u8,
        iov_len: data.len(),
    };
    let mut cmsg_buf = [0u8; 128];
    let (ctrl_ptr, ctrl_len) = if fds.is_empty() {
        (core::ptr::null_mut(), 0usize)
    } else {
        let hdr_size = core::mem::size_of::<CMsgHdr>();
        let fd_size = core::mem::size_of::<RawFd>();
        let max_fds = cmsg_buf.len().saturating_sub(hdr_size) / fd_size;
        if fds.len() > max_fds {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("too many SCM_RIGHTS fds: {} > {max_fds}", fds.len()),
            ));
        }
        let payload_len = fds.len() * fd_size;
        let aligned = (hdr_size + payload_len + 7) & !7;
        if aligned > cmsg_buf.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "SCM_RIGHTS control buffer overflow: {aligned} > {}",
                    cmsg_buf.len()
                ),
            ));
        }
        let ch = CMsgHdr {
            cmsg_len: hdr_size + payload_len,
            cmsg_level: SOL_SOCKET,
            cmsg_type: SCM_RIGHTS,
        };
        unsafe {
            core::ptr::write_unaligned(cmsg_buf.as_mut_ptr() as *mut CMsgHdr, ch);
            for (i, &fd) in fds.iter().enumerate() {
                core::ptr::write_unaligned(
                    cmsg_buf.as_mut_ptr().add(hdr_size + i * fd_size) as *mut RawFd,
                    fd,
                );
            }
        }
        (cmsg_buf.as_mut_ptr(), aligned)
    };

    let hdr = MsgHdr {
        msg_name: core::ptr::null_mut(),
        msg_namelen: 0,
        _pad0: 0,
        msg_iov: &mut iov,
        msg_iovlen: 1,
        msg_control: ctrl_ptr,
        msg_controllen: ctrl_len,
        msg_flags: 0,
        _pad1: 0,
    };
    let n = unsafe { sendmsg(stream.as_raw_fd(), &hdr, MSG_NOSIGNAL) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(n as usize)
}

/// Wayland wire event encoder (`object_id`, `size<<16 | opcode`, padded payload).
pub struct WlEvent {
    buf: Vec<u8>,
}

impl WlEvent {
    pub fn new(object_id: u32, opcode: u16) -> Self {
        let mut buf = Vec::with_capacity(32);
        buf.extend_from_slice(&object_id.to_le_bytes());
        buf.extend_from_slice(&(opcode as u32).to_le_bytes());
        Self { buf }
    }

    pub fn u32(&mut self, v: u32) -> &mut Self {
        self.buf.extend_from_slice(&v.to_le_bytes());
        self
    }

    pub fn i32(&mut self, v: i32) -> &mut Self {
        self.buf.extend_from_slice(&v.to_le_bytes());
        self
    }

    pub fn fixed(&mut self, v: f64) -> &mut Self {
        let raw = (v * 256.0) as i32;
        self.i32(raw)
    }

    pub fn str(&mut self, s: &str) -> &mut Self {
        let bytes = s.as_bytes();
        let len_with_nul = bytes.len() + 1;
        self.u32(len_with_nul as u32);
        self.buf.extend_from_slice(bytes);
        self.buf.push(0);
        while self.buf.len() % 4 != 0 {
            self.buf.push(0);
        }
        self
    }

    pub fn array(&mut self, data: &[u8]) -> &mut Self {
        self.u32(data.len() as u32);
        self.buf.extend_from_slice(data);
        while self.buf.len() % 4 != 0 {
            self.buf.push(0);
        }
        self
    }

    pub fn finish(mut self) -> Vec<u8> {
        let total = self.buf.len() as u32;
        let opcode = u32::from_le_bytes([self.buf[4], self.buf[5], self.buf[6], self.buf[7]]) & 0xFFFF;
        let size_op = (total << 16) | opcode;
        self.buf[4..8].copy_from_slice(&size_op.to_le_bytes());
        self.buf
    }
}

/// Wayland wire request payload decoder.
pub struct WlReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> WlReader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    pub fn u32(&mut self) -> Option<u32> {
        if self.pos + 4 > self.data.len() {
            return None;
        }
        let v = u32::from_le_bytes(self.data[self.pos..self.pos + 4].try_into().ok()?);
        self.pos += 4;
        Some(v)
    }

    pub fn i32(&mut self) -> Option<i32> {
        self.u32().map(|v| v as i32)
    }

    pub fn str(&mut self) -> Option<String> {
        let len = self.u32()? as usize;
        if len == 0 || self.pos + len > self.data.len() {
            return None;
        }
        let s = String::from_utf8_lossy(&self.data[self.pos..self.pos + len - 1]).into_owned();
        let padded = (len + 3) & !3;
        self.pos = (self.pos + padded).min(self.data.len());
        Some(s)
    }
}
