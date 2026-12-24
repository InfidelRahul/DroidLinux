//! Whitelisted arm64 `svc #0` syscall trampoline and `#![no_std]` helpers.
//!
//! Phase 0 verified on Android 15 kernel 6.6 that `seccomp_data.instruction_pointer`
//! equals `raw_host_syscall_svc + 4`.

use core::arch::global_asm;

use crate::abi::*;

/// Verified offset from `svc #0` instruction address to `seccomp_data.instruction_pointer`.
pub const WHITELIST_IP_OFFSET: usize = 4;

global_asm!(
    ".text",
    ".balign 16",
    ".global raw_host_syscall",
    ".type raw_host_syscall, %function",
    "raw_host_syscall:",
    "    mov x8, x0",
    "    mov x0, x1",
    "    mov x1, x2",
    "    mov x2, x3",
    "    mov x3, x4",
    "    mov x4, x5",
    "    mov x5, x6",
    ".global raw_host_syscall_svc",
    "raw_host_syscall_svc:",
    "    svc #0",
    "    ret",
    ".size raw_host_syscall, .-raw_host_syscall",
);

extern "C" {
    pub fn raw_host_syscall(
        nr: usize,
        a0: usize,
        a1: usize,
        a2: usize,
        a3: usize,
        a4: usize,
        a5: usize,
    ) -> isize;
    static raw_host_syscall_svc: u8;
}

/// Address of the `svc #0` instruction inside `raw_host_syscall`.
#[inline(never)]
pub fn svc_addr() -> usize {
    core::ptr::addr_of!(raw_host_syscall_svc) as usize
}

/// Exact `seccomp_data.instruction_pointer` value to whitelist in BPF.
#[inline(never)]
pub fn whitelisted_ip() -> u64 {
    (svc_addr() + WHITELIST_IP_OFFSET) as u64
}

#[inline(always)]
pub unsafe fn sc0(nr: usize) -> isize {
    raw_host_syscall(nr, 0, 0, 0, 0, 0, 0)
}
#[inline(always)]
pub unsafe fn sc1(nr: usize, a0: usize) -> isize {
    raw_host_syscall(nr, a0, 0, 0, 0, 0, 0)
}
#[inline(always)]
pub unsafe fn sc2(nr: usize, a0: usize, a1: usize) -> isize {
    raw_host_syscall(nr, a0, a1, 0, 0, 0, 0)
}
#[inline(always)]
pub unsafe fn sc3(nr: usize, a0: usize, a1: usize, a2: usize) -> isize {
    raw_host_syscall(nr, a0, a1, a2, 0, 0, 0)
}
#[inline(always)]
pub unsafe fn sc4(nr: usize, a0: usize, a1: usize, a2: usize, a3: usize) -> isize {
    raw_host_syscall(nr, a0, a1, a2, a3, 0, 0)
}
#[inline(always)]
pub unsafe fn sc5(nr: usize, a0: usize, a1: usize, a2: usize, a3: usize, a4: usize) -> isize {
    raw_host_syscall(nr, a0, a1, a2, a3, a4, 0)
}
#[inline(always)]
pub unsafe fn sc6(
    nr: usize,
    a0: usize,
    a1: usize,
    a2: usize,
    a3: usize,
    a4: usize,
    a5: usize,
) -> isize {
    raw_host_syscall(nr, a0, a1, a2, a3, a4, a5)
}

/// Flush data cache to PoU and invalidate instruction cache for `[addr, addr + len)`.
#[inline]
pub unsafe fn flush_icache(addr: usize, len: usize) {
    let end = addr.saturating_add(len);
    let mut line = addr & !63usize;
    while line < end {
        core::arch::asm!("dc cvau, {p}", p = in(reg) line, options(nostack, preserves_flags));
        line = line.saturating_add(64);
    }
    core::arch::asm!("dsb ish", options(nostack, preserves_flags));
    line = addr & !63usize;
    while line < end {
        core::arch::asm!("ic ivau, {p}", p = in(reg) line, options(nostack, preserves_flags));
        line = line.saturating_add(64);
    }
    core::arch::asm!("dsb ish", "isb", options(nostack, preserves_flags));
}

/// Signal-safe length of a NUL-terminated C string bounded by `max_len`.
/// Returns `None` if `ptr` is null or no NUL byte appears within `max_len`.
#[inline]
pub unsafe fn cstr_len(ptr: *const u8, max_len: usize) -> Option<usize> {
    if ptr.is_null() {
        return None;
    }
    let mut i = 0;
    while i < max_len {
        if *ptr.add(i) == 0 {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Copy bytes from a NUL-terminated C string into `dst` (without trailing NUL).
/// Returns copied length, or negative errno (`-EFAULT` / `-ENAMETOOLONG`).
pub unsafe fn copy_cstr(ptr: *const u8, dst: &mut [u8]) -> Result<usize, isize> {
    if ptr.is_null() {
        return Err(-EFAULT);
    }
    let mut i = 0;
    while i < dst.len() {
        let b = *ptr.add(i);
        if b == 0 {
            return Ok(i);
        }
        dst[i] = b;
        i += 1;
    }
    Err(-ENAMETOOLONG)
}

/// Signal-safe stderr write (zero allocations).
#[inline]
pub fn log_stderr(bytes: &[u8]) {
    unsafe {
        let _ = sc3(SYS_WRITE, 2, bytes.as_ptr() as usize, bytes.len());
    }
}

/// Format an unsigned integer in decimal into `buf` and return the written slice.
pub fn fmt_u64(mut v: u64, buf: &mut [u8; 20]) -> &[u8] {
    if v == 0 {
        buf[19] = b'0';
        return &buf[19..];
    }
    let mut i = 20;
    while v > 0 && i > 0 {
        i -= 1;
        buf[i] = b'0' + (v % 10) as u8;
        v /= 10;
    }
    &buf[i..]
}

/// Format an unsigned integer in lowercase hex into `buf` (with `0x` prefix).
pub fn fmt_hex64(mut v: u64, buf: &mut [u8; 18]) -> &[u8] {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut i = 18;
    if v == 0 {
        i -= 1;
        buf[i] = b'0';
    } else {
        while v > 0 && i > 2 {
            i -= 1;
            buf[i] = HEX[(v & 0xf) as usize];
            v >>= 4;
        }
    }
    buf[i - 2] = b'0';
    buf[i - 1] = b'x';
    &buf[i - 2..]
}

/// Safe fixed-size byte buffer helper (`#![no_std]`, zero heap).
pub fn copy_slice(dst: &mut [u8], pos: usize, src: &[u8]) -> Option<usize> {
    let end = pos.checked_add(src.len())?;
    if end > dst.len() {
        return None;
    }
    dst[pos..end].copy_from_slice(src);
    Some(end)
}

pub fn eq_bytes(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

pub fn starts_with(hay: &[u8], prefix: &[u8]) -> bool {
    if hay.len() < prefix.len() {
        return false;
    }
    eq_bytes(&hay[..prefix.len()], prefix)
}
