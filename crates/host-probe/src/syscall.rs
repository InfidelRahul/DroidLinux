//! Zero-dependency aarch64 Linux raw syscall trampoline, UAPI constants,
//! and isolated child-process runner used by `host-probe`.

#![allow(dead_code)]

use core::arch::global_asm;
use core::ffi::c_void;

// aarch64 asm-generic/unistd.h syscall numbers
pub const SYS_FTRUNCATE: usize = 46;
pub const SYS_OPENAT: usize = 56;
pub const SYS_CLOSE: usize = 57;
pub const SYS_READ: usize = 63;
pub const SYS_WRITE: usize = 64;
pub const SYS_READLINKAT: usize = 78;
pub const SYS_FSTAT: usize = 80;
pub const SYS_EXIT_GROUP: usize = 94;
pub const SYS_SIGALTSTACK: usize = 132;
pub const SYS_RT_SIGACTION: usize = 134;
pub const SYS_UNAME: usize = 160;
pub const SYS_PRCTL: usize = 167;
pub const SYS_GETPID: usize = 172;
pub const SYS_GETPPID: usize = 173;
pub const SYS_GETUID: usize = 174;
pub const SYS_GETEUID: usize = 175;
pub const SYS_GETGID: usize = 176;
pub const SYS_GETEGID: usize = 177;
pub const SYS_SHMGET: usize = 194;
pub const SYS_SHMCTL: usize = 195;
pub const SYS_SHMAT: usize = 196;
pub const SYS_SHMDT: usize = 197;
pub const SYS_MUNMAP: usize = 215;
pub const SYS_CLONE: usize = 220;
pub const SYS_MMAP: usize = 222;
pub const SYS_MPROTECT: usize = 226;
pub const SYS_WAIT4: usize = 260;
pub const SYS_SECCOMP: usize = 277;
pub const SYS_MEMFD_CREATE: usize = 279;

// File / fd flags
pub const AT_FDCWD: isize = -100;
pub const O_RDONLY: usize = 0;
pub const O_DIRECTORY: usize = 0x4000;
pub const O_CLOEXEC: usize = 0x80000;
pub const O_PATH: usize = 0x200000;
pub const MFD_CLOEXEC: usize = 0x1;

// mmap / mprotect flags
pub const PROT_READ: usize = 0x1;
pub const PROT_WRITE: usize = 0x2;
pub const PROT_EXEC: usize = 0x4;
pub const MAP_SHARED: usize = 0x1;
pub const MAP_PRIVATE: usize = 0x2;
pub const MAP_ANONYMOUS: usize = 0x20;
pub const MAP_FAILED: isize = -1;

// Signals
pub const SIGCHLD: usize = 17;
pub const SIGSEGV: usize = 11;
pub const SIGILL: usize = 4;
pub const SIGBUS: usize = 7;
pub const SIGSYS: usize = 31;
pub const SA_SIGINFO: usize = 0x0000_0004;
pub const SA_ONSTACK: usize = 0x0800_0000;
pub const SA_NODEFER: usize = 0x4000_0000;
pub const SYS_SECCOMP_CODE: i32 = 1;

// prctl / seccomp
pub const PR_SET_NO_NEW_PRIVS: usize = 38;
pub const PR_GET_NO_NEW_PRIVS: usize = 39;
pub const SECCOMP_SET_MODE_FILTER: usize = 1;
pub const AUDIT_ARCH_AARCH64: u32 = 0xC000_00B7;
pub const SECCOMP_RET_ALLOW: u32 = 0x7FFF_0000;
pub const SECCOMP_RET_TRAP: u32 = 0x0003_0000;

// SysV IPC
pub const IPC_PRIVATE: usize = 0;
pub const IPC_CREAT: usize = 0o1000;
pub const IPC_RMID: usize = 0;

// aarch64 ucontext / siginfo verified offsets
pub const SIGINFO_OFF_SI_CODE: usize = 8;
pub const SIGINFO_OFF_CALL_ADDR: usize = 16;
pub const SIGINFO_OFF_SYSCALL: usize = 24;
pub const SIGINFO_OFF_ARCH: usize = 28;
pub const UCONTEXT_OFF_REGS: usize = 184;
pub const UCONTEXT_OFF_PC: usize = 440;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct KernelSigAction {
    pub sa_handler: usize,
    pub sa_flags: usize,
    pub sa_restorer: usize,
    pub sa_mask: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct StackT {
    pub ss_sp: *mut c_void,
    pub ss_flags: i32,
    pub _pad: i32,
    pub ss_size: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct SockFilter {
    pub code: u16,
    pub jt: u8,
    pub jf: u8,
    pub k: u32,
}

#[repr(C)]
pub struct SockFprog {
    pub len: u16,
    pub filter: *const SockFilter,
}

// Kernel `struct stat` layout on aarch64 Linux (128 bytes).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Stat {
    pub st_dev: u64,
    pub st_ino: u64,
    pub st_mode: u32,
    pub st_nlink: u32,
    pub st_uid: u32,
    pub st_gid: u32,
    pub st_rdev: u64,
    pub __pad1: u64,
    pub st_size: i64,
    pub st_blksize: i32,
    pub __pad2: i32,
    pub st_blocks: i64,
    pub st_atime: i64,
    pub st_atime_nsec: i64,
    pub st_mtime: i64,
    pub st_mtime_nsec: i64,
    pub st_ctime: i64,
    pub st_ctime_nsec: i64,
    pub __unused: [i32; 2],
}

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
    // Clone a child onto a dedicated 16-byte-aligned stack and invoke `entry(arg)`.
    // Prototype: fn raw_clone_run(stack_top: *mut u8, entry: extern "C" fn(*mut u8) -> i32, arg: *mut u8) -> isize
    ".balign 16",
    ".global raw_clone_run",
    ".type raw_clone_run, %function",
    "raw_clone_run:",
    "    and x0, x0, #-16",
    "    stp x1, x2, [x0, #-16]!",
    "    mov x1, x0",
    "    mov x0, #17", // SIGCHLD
    "    mov x2, #0",
    "    mov x3, #0",
    "    mov x4, #0",
    "    mov x8, #220", // SYS_clone
    "    svc #0",
    "    cbz x0, 1f",
    "    ret",
    "1:",
    "    mov x29, #0",
    "    mov x30, #0",
    "    ldp x9, x0, [sp], #16",
    "    blr x9",
    "    mov x8, #94", // SYS_exit_group
    "    svc #0",
    "    brk #0",
    ".size raw_clone_run, .-raw_clone_run",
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
    fn raw_clone_run(
        stack_top: *mut u8,
        entry: extern "C" fn(*mut u8) -> i32,
        arg: *mut u8,
    ) -> isize;
}

/// Exact runtime address of the `svc #0` instruction inside `raw_host_syscall`.
#[inline(never)]
pub fn whitelisted_svc_addr() -> usize {
    core::ptr::addr_of!(raw_host_syscall_svc) as usize
}

/// Convert a raw Linux syscall return value into `Ok(val)` or `Err(positive_errno)`.
#[inline]
pub fn decode_ret(ret: isize) -> Result<usize, i32> {
    if ret < 0 && ret >= -4095 {
        Err((-ret) as i32)
    } else {
        Ok(ret as usize)
    }
}

#[inline]
pub unsafe fn sc0(nr: usize) -> isize {
    raw_host_syscall(nr, 0, 0, 0, 0, 0, 0)
}

#[inline]
pub unsafe fn sc1(nr: usize, a0: usize) -> isize {
    raw_host_syscall(nr, a0, 0, 0, 0, 0, 0)
}

#[inline]
pub unsafe fn sc2(nr: usize, a0: usize, a1: usize) -> isize {
    raw_host_syscall(nr, a0, a1, 0, 0, 0, 0)
}

#[inline]
pub unsafe fn sc3(nr: usize, a0: usize, a1: usize, a2: usize) -> isize {
    raw_host_syscall(nr, a0, a1, a2, 0, 0, 0)
}

#[inline]
pub unsafe fn sc4(nr: usize, a0: usize, a1: usize, a2: usize, a3: usize) -> isize {
    raw_host_syscall(nr, a0, a1, a2, a3, 0, 0)
}

#[inline]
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

/// Outcome of running a probe function in an isolated child process.
#[derive(Clone, Copy, Debug)]
pub enum ChildWait {
    Exited(i32),
    Signaled(i32),
    SpawnFailed(i32),
    WaitFailed(i32),
}

/// Map a `MAP_SHARED | MAP_ANONYMOUS` buffer large enough for `T`, zero-initialized.
pub unsafe fn alloc_shared<T: Copy + Default>() -> Result<*mut T, i32> {
    let size = core::mem::size_of::<T>().max(4096);
    let ret = sc6(
        SYS_MMAP,
        0,
        size,
        PROT_READ | PROT_WRITE,
        MAP_SHARED | MAP_ANONYMOUS,
        usize::MAX,
        0,
    );
    let addr = decode_ret(ret)?;
    let ptr = addr as *mut T;
    core::ptr::write_bytes(ptr as *mut u8, 0, size);
    Ok(ptr)
}

pub unsafe fn free_shared<T>(ptr: *mut T) {
    let size = core::mem::size_of::<T>().max(4096);
    let _ = sc2(SYS_MUNMAP, ptr as usize, size);
}

/// Execute `entry(arg)` inside a forked child process with an isolated 128 KiB stack
/// and reap it via `wait4`. Keeps the parent immune to seccomp filters, SELinux kills,
/// and faulting executable-memory tests.
pub unsafe fn run_in_child(entry: extern "C" fn(*mut u8) -> i32, arg: *mut u8) -> ChildWait {
    const CHILD_STACK_SIZE: usize = 128 * 1024;
    let stack_ret = sc6(
        SYS_MMAP,
        0,
        CHILD_STACK_SIZE,
        PROT_READ | PROT_WRITE,
        MAP_PRIVATE | MAP_ANONYMOUS,
        usize::MAX,
        0,
    );
    let stack_base = match decode_ret(stack_ret) {
        Ok(addr) => addr,
        Err(errno) => return ChildWait::SpawnFailed(errno),
    };
    let stack_top = (stack_base + CHILD_STACK_SIZE) as *mut u8;
    let pid_ret = raw_clone_run(stack_top, entry, arg);
    let pid = match decode_ret(pid_ret) {
        Ok(p) => p,
        Err(errno) => {
            let _ = sc2(SYS_MUNMAP, stack_base, CHILD_STACK_SIZE);
            return ChildWait::SpawnFailed(errno);
        }
    };

    let mut status: i32 = 0;
    let wait_ret = loop {
        let r = sc4(
            SYS_WAIT4,
            pid,
            &mut status as *mut i32 as usize,
            0,
            0,
        );
        // Retry on EINTR (4)
        if r == -4 {
            continue;
        }
        break r;
    };
    let _ = sc2(SYS_MUNMAP, stack_base, CHILD_STACK_SIZE);

    if let Err(errno) = decode_ret(wait_ret) {
        return ChildWait::WaitFailed(errno);
    }
    if (status & 0x7f) == 0 {
        ChildWait::Exited((status >> 8) & 0xff)
    } else {
        ChildWait::Signaled(status & 0x7f)
    }
}

/// Flush arm64 data cache to PoU and invalidate instruction cache for `[addr, addr + len)`.
pub unsafe fn flush_icache(addr: usize, len: usize) {
    let end = addr + len;
    let mut line = addr & !63usize;
    while line < end {
        core::arch::asm!("dc cvau, {p}", p = in(reg) line, options(nostack, preserves_flags));
        line += 64;
    }
    core::arch::asm!("dsb ish", options(nostack, preserves_flags));
    line = addr & !63usize;
    while line < end {
        core::arch::asm!("ic ivau, {p}", p = in(reg) line, options(nostack, preserves_flags));
        line += 64;
    }
    core::arch::asm!("dsb ish", "isb", options(nostack, preserves_flags));
}

pub fn errno_name(errno: i32) -> &'static str {
    match errno {
        0 => "OK",
        1 => "EPERM",
        2 => "ENOENT",
        4 => "EINTR",
        5 => "EIO",
        9 => "EBADF",
        12 => "ENOMEM",
        13 => "EACCES",
        14 => "EFAULT",
        19 => "ENODEV",
        20 => "ENOTDIR",
        22 => "EINVAL",
        38 => "ENOSYS",
        _ => "ERRNO",
    }
}

pub fn signal_name(sig: i32) -> &'static str {
    match sig {
        4 => "SIGILL",
        6 => "SIGABRT",
        7 => "SIGBUS",
        9 => "SIGKILL",
        11 => "SIGSEGV",
        31 => "SIGSYS",
        _ => "SIGNAL",
    }
}
