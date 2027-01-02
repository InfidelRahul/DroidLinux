//! Zero-allocation, zero-panic `SIGSYS` handler and syscall dispatcher.
//!
//! Runs on a dedicated 64 KiB `sigaltstack` installed before seccomp activation.

use core::cell::UnsafeCell;
use core::sync::atomic::{fence, AtomicI32, AtomicU32, Ordering};

use crate::abi::*;
use crate::bpf::{install_seccomp, SYS_CLOSE_RANGE, SYS_FCHMODAT2, SYS_RECVMMSG, SYS_SENDMMSG};
use crate::elf_loader::{
    load_guest_exec, CredValues, LoaderState, ARG_ARENA_SIZE, ENV_ARENA_SIZE, MAX_EXEC_ARGS,
    MAX_EXEC_ENVS,
};
use crate::proc_net::{
    maybe_remap_bind_port, maybe_rewrite_unix_sockaddr, open_synthetic_proc_auxv,
    open_synthetic_proc_cmdline, open_synthetic_proc_comm, open_synthetic_proc_hostname,
    open_synthetic_proc_maps, open_synthetic_proc_mounts, open_synthetic_proc_overflow_id,
    open_synthetic_proc_status, open_synthetic_proc_sys_const, CredState, SysvFallback,
};
use crate::sandbox_stubs::{dispatch_stub_syscall, HostnameState};
use crate::syscall::*;
use crate::vfs::{copy_into_nul, ResolvedKind, VfsState};

/// Optional fakeroot metadata hook plugged in by `fakeroot-shm` / launcher in Phase 2.
pub type FakerootStatHook = extern "C" fn(dev: u64, ino: u64, uid: *mut u32, gid: *mut u32, mode: *mut u32, rdev: *mut u64) -> i32;
pub type FakerootSetHook = extern "C" fn(dev: u64, ino: u64, uid: u32, gid: u32, mode: u32, rdev: u64, mask: u32) -> i32;

const MAX_DIR_MERGES: usize = 16;

#[derive(Clone, Copy)]
pub struct DirMergeEntry {
    pub active: bool,
    pub fd: i32,
    pub dev: u64,
    pub ino: u64,
    pub in_lower: bool,
    pub done: bool,
    pub lower_off: i64,
}

const EMPTY_DIR_MERGE: DirMergeEntry = DirMergeEntry {
    active: false,
    fd: -1,
    dev: 0,
    ino: 0,
    in_lower: false,
    done: false,
    lower_off: 0,
};

pub struct ShimState {
    pub vfs: VfsState,
    pub loader: LoaderState,
    pub creds: CredState,
    pub sysv: SysvFallback,
    pub dir_merges: [DirMergeEntry; MAX_DIR_MERGES],
    pub next_dir_merge: usize,
    pub stat_hook: Option<FakerootStatHook>,
    pub set_hook: Option<FakerootSetHook>,
    pub trace_exec: bool,
    pub trace_syscalls: bool,
    pub trace_boot_remaining: u32,
    pub sandbox_trace_count: u32,
    pub sandbox_child: bool,
    pub alt_stack_addr: usize,
    pub hostname: HostnameState,
    pub guest_no_new_privs: bool,
    pub initialized: bool,
}

impl ShimState {
    pub const fn new() -> Self {
        Self {
            vfs: VfsState::new(),
            loader: LoaderState::new(),
            creds: CredState::new_user(),
            sysv: SysvFallback::new(),
            dir_merges: [EMPTY_DIR_MERGE; MAX_DIR_MERGES],
            next_dir_merge: 0,
            stat_hook: None,
            set_hook: None,
            trace_exec: false,
            trace_syscalls: false,
            trace_boot_remaining: 0,
            sandbox_trace_count: 0,
            sandbox_child: false,
            alt_stack_addr: 0,
            hostname: HostnameState::new(),
            guest_no_new_privs: false,
            initialized: false,
        }
    }
}

struct SyncShim(UnsafeCell<ShimState>);
unsafe impl Sync for SyncShim {}

static SHIM: SyncShim = SyncShim(UnsafeCell::new(ShimState::new()));

/// Per-TID re-entrant futex lock serializing concurrent `CLONE_THREAD` workers
/// entering `sigsys_handler()` while allowing safe same-thread signal re-entry.
/// Runs exclusively over the whitelisted `sc6(SYS_FUTEX, ...)` instruction so
/// seccomp never recurses on lock acquisition.
struct ReentrantSigsysLock {
    owner_tid: AtomicI32,
    depth: AtomicU32,
    waiters: AtomicU32,
}

impl ReentrantSigsysLock {
    const SYS_FUTEX: usize = 98;
    const FUTEX_WAIT_PRIVATE: usize = 128;
    const FUTEX_WAKE_PRIVATE: usize = 129;

    const fn new() -> Self {
        Self {
            owner_tid: AtomicI32::new(0),
            depth: AtomicU32::new(0),
            waiters: AtomicU32::new(0),
        }
    }

    #[inline]
    unsafe fn acquire(&self, tid: i32) {
        if self.owner_tid.load(Ordering::Relaxed) == tid {
            self.depth.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let mut spins = 0u32;
        loop {
            if self
                .owner_tid
                .compare_exchange(0, tid, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                self.depth.store(1, Ordering::Relaxed);
                return;
            }
            spins += 1;
            if spins > 32 {
                self.waiters.fetch_add(1, Ordering::SeqCst);
                let cur = self.owner_tid.load(Ordering::Acquire);
                if cur != 0 && cur != tid {
                    let _ = sc6(
                        Self::SYS_FUTEX,
                        &self.owner_tid as *const AtomicI32 as usize,
                        Self::FUTEX_WAIT_PRIVATE,
                        cur as u32 as usize,
                        0,
                        0,
                        0,
                    );
                }
                self.waiters.fetch_sub(1, Ordering::Relaxed);
                spins = 0;
            } else {
                core::hint::spin_loop();
            }
        }
    }

    #[inline]
    unsafe fn release(&self) {
        let d = self.depth.load(Ordering::Relaxed);
        if d > 1 {
            self.depth.store(d - 1, Ordering::Relaxed);
            return;
        }
        self.depth.store(0, Ordering::Relaxed);
        self.owner_tid.store(0, Ordering::Release);
        fence(Ordering::SeqCst);
        if self.waiters.load(Ordering::SeqCst) > 0 {
            let _ = sc6(
                Self::SYS_FUTEX,
                &self.owner_tid as *const AtomicI32 as usize,
                Self::FUTEX_WAKE_PRIVATE,
                1,
                0,
                0,
                0,
            );
        }
    }

    /// Re-initializes the COW copy of the lock in a forked child (`!CLONE_VM`) so the
    /// child owns its own copy (which `release()` unlocks when `sigsys_handler` returns).
    #[inline]
    unsafe fn reset_in_fork_child(&self, child_tid: i32) {
        self.waiters.store(0, Ordering::Relaxed);
        self.depth.store(1, Ordering::Relaxed);
        self.owner_tid.store(child_tid, Ordering::Release);
    }
}

static SIGSYS_LOCK: ReentrantSigsysLock = ReentrantSigsysLock::new();

/// Mutable access to global shim state.
/// Safety: initialized single-threaded before seccomp activation, and serialized inside
/// `sigsys_handler` by `SIGSYS_LOCK`.
#[inline]
pub unsafe fn state_mut() -> &'static mut ShimState {
    &mut *SHIM.0.get()
}

pub unsafe fn install_sigsys_handler() -> Result<usize, isize> {
    let alt = sc6(
        SYS_MMAP,
        0,
        SIGALTSTACK_SIZE,
        PROT_READ | PROT_WRITE,
        MAP_PRIVATE | MAP_ANONYMOUS,
        usize::MAX,
        0,
    );
    if alt < 0 {
        return Err(alt);
    }
    let ss = StackT {
        ss_sp: alt as *mut u8,
        ss_flags: 0,
        _pad: 0,
        ss_size: SIGALTSTACK_SIZE,
    };
    let rc = sc2(SYS_SIGALTSTACK, &ss as *const StackT as usize, 0);
    if rc < 0 {
        return Err(rc);
    }
    let sa = KernelSigAction {
        sa_handler: sigsys_handler as *const () as usize,
        sa_flags: SA_SIGINFO | SA_ONSTACK | SA_NODEFER,
        sa_restorer: 0, // Kernel vDSO __kernel_rt_sigreturn on aarch64
        sa_mask: 0,
    };
    let rc2 = sc4(
        SYS_RT_SIGACTION,
        SIGSYS,
        &sa as *const KernelSigAction as usize,
        0,
        core::mem::size_of::<u64>(),
    );
    if rc2 < 0 {
        return Err(rc2);
    }
    Ok(alt as usize)
}

unsafe fn ensure_child_sigaltstack(state: &mut ShimState, uctx: *mut u8) {
    const SS_DISABLE: i32 = 2;
    let mut old_ss = StackT {
        ss_sp: core::ptr::null_mut(),
        ss_flags: 0,
        _pad: 0,
        ss_size: 0,
    };
    let rc = sc2(SYS_SIGALTSTACK, 0, &mut old_ss as *mut StackT as usize);
    if rc < 0 || (old_ss.ss_flags & SS_DISABLE) != 0 || old_ss.ss_size < SIGALTSTACK_SIZE {
        let alt = sc6(
            SYS_MMAP,
            0,
            SIGALTSTACK_SIZE,
            PROT_READ | PROT_WRITE,
            MAP_PRIVATE | MAP_ANONYMOUS,
            usize::MAX,
            0,
        );
        if alt >= 0 {
            let ss = StackT {
                ss_sp: alt as *mut u8,
                ss_flags: 0,
                _pad: 0,
                ss_size: SIGALTSTACK_SIZE,
            };
            // On aarch64, rt_sigreturn runs restore_altstack(&frame->uc.uc_stack), so we must
            // update uctx->uc_stack (offset 16) in addition to installing via sigaltstack();
            // otherwise rt_sigreturn resets the child's altstack back to SS_DISABLE.
            if sc2(SYS_SIGALTSTACK, &ss as *const StackT as usize, 0) >= 0 {
                core::ptr::write_unaligned(uctx.add(UCONTEXT_OFF_STACK) as *mut StackT, ss);
                state.alt_stack_addr = alt as usize;
            } else {
                let _ = sc2(SYS_MUNMAP, alt as usize, SIGALTSTACK_SIZE);
            }
        }
    }
}

pub unsafe fn activate_runtime(trap_sysv_ipc: bool) -> Result<usize, isize> {
    let alt = install_sigsys_handler()?;
    let ip = whitelisted_ip();
    let insns = install_seccomp(ip, trap_sysv_ipc)?;
    let st = state_mut();
    st.alt_stack_addr = alt;
    st.initialized = true;
    Ok(insns)
}

/// Merge a `fakeroot-shm` mode with the real kernel mode without corrupting file types
/// (e.g. a chown() entry or recycled inode must never turn S_IFDIR/S_IFLNK into S_IFREG).
#[inline]
fn merge_mode(real_mode: u32, fake_mode: u32) -> u32 {
    if fake_mode == 0 {
        return real_mode;
    }
    let real_type = real_mode & S_IFMT;
    let fake_type = fake_mode & S_IFMT;
    if real_type == fake_type {
        return real_type | (fake_mode & 0o7777);
    }
    if real_type == S_IFREG
        && matches!(fake_type, S_IFIFO | S_IFCHR | S_IFBLK | S_IFSOCK)
    {
        return fake_type | (fake_mode & 0o7777);
    }
    // Type mismatch (stale chown 0o100644 or recycled inode): keep real kernel mode & +x bits.
    real_mode
}

/// Parse decimal prefix at start of `s`, returning `(value, rest)` when followed by EOF or `/`.
#[inline]
fn parse_uid_component(s: &[u8]) -> Option<u32> {
    if s.is_empty() {
        return None;
    }
    let mut val = 0u32;
    let mut i = 0usize;
    while i < s.len() && s[i] != b'/' {
        let b = s[i];
        if !b.is_ascii_digit() {
            return None;
        }
        val = val.checked_mul(10)?.checked_add((b - b'0') as u32)?;
        i += 1;
    }
    if i == 0 { None } else { Some(val) }
}

/// Default virtual `(uid, gid)` for files absent from `fakeroot-shm`.
/// System paths (`/etc`, `/usr`, `/bin`, `/var`, ...) default to `0:0` so `sudo`, `su`,
/// and PAM accept stock Ubuntu files without leaking real Android UID or guest UID 1000.
/// `/run/user/<uid>` maps to `<uid>:<uid>`, and user home subtrees retain the active user.
#[inline]
fn default_unrecorded_owner(guest_path: Option<&[u8]>, state: &ShimState) -> (u32, u32) {
    if state.creds.euid == 0 {
        return (0, 0);
    }
    if let Some(p) = guest_path {
        if let Some(rest) = p.strip_prefix(b"/run/user/") {
            if let Some(uid) = parse_uid_component(rest) {
                return (uid, uid);
            }
        }
        if state.vfs.home_guest_len > 1 {
            let home = &state.vfs.home_guest[..state.vfs.home_guest_len];
            if p == home || (p.starts_with(home) && p.get(home.len()) == Some(&b'/')) {
                return (state.vfs.xdg_uid, state.vfs.xdg_gid);
            }
        }
        if p.starts_with(b"/home/") && p.len() > 6 && state.creds.euid >= 1000 {
            return (state.creds.euid, state.creds.egid);
        }
    }
    (0, 0)
}

/// Derive a guest path (or direct `/run/user/<uid>` match) from an open fd via `/proc/self/fd`.
#[inline]
fn fmt_proc_self_fd(fd: i32, out: &mut [u8; 48]) -> Option<usize> {
    if fd < 0 {
        return None;
    }
    let mut nbuf = [0u8; 20];
    let p1 = copy_slice(out, 0, b"/proc/self/fd/")?;
    let p2 = copy_slice(out, p1, fmt_u64(fd as u64, &mut nbuf))?;
    if p2 >= out.len() {
        return None;
    }
    out[p2] = 0;
    Some(p2)
}

#[inline]
unsafe fn readlink_proc_fd(fd: i32, target: &mut [u8]) -> isize {
    let mut link = [0u8; 48];
    if fmt_proc_self_fd(fd, &mut link).is_none() {
        return -1;
    }
    sc4(SYS_READLINKAT, AT_FDCWD as usize, link.as_ptr() as usize, target.as_mut_ptr() as usize, target.len())
}

#[inline]
unsafe fn resolve_fd_guest_owner(fd: i32, state: &ShimState) -> (u32, u32) {
    if fd < 0 || state.creds.euid == 0 {
        return (0, 0);
    }
    let mut target = [0u8; PATH_MAX_LEN];
    let n = readlink_proc_fd(fd, &mut target);
    if n <= 0 {
        return (0, 0);
    }
    let raw = &target[..n as usize];
    if state.vfs.run_dir_len > 0 {
        let rd = &state.vfs.run_dir_host[..state.vfs.run_dir_len];
        if let Some(after) = raw.strip_prefix(rd) {
            if let Some(rest) = after.strip_prefix(b"/user-") {
                if let Some(uid) = parse_uid_component(rest) {
                    return (uid, uid);
                }
            }
        }
    }
    let stripped = state.vfs.strip_host_prefix(raw);
    if !stripped.is_empty() && stripped.as_ptr() != raw.as_ptr() {
        return default_unrecorded_owner(Some(stripped), state);
    }
    (0, 0)
}

/// Patch `struct stat` fields using optional `fakeroot-shm` metadata hook.
#[inline]
fn patch_stat_inner(st: &mut Stat, state: &ShimState, fallback: (u32, u32)) {
    if let Some(hook) = state.stat_hook {
        let mut uid = st.st_uid;
        let mut gid = st.st_gid;
        let mut mode = st.st_mode;
        let mut rdev = st.st_rdev;
        if hook(st.st_dev, st.st_ino, &mut uid, &mut gid, &mut mode, &mut rdev) == 0 {
            st.st_uid = uid;
            st.st_gid = gid;
            st.st_mode = merge_mode(st.st_mode, mode);
            st.st_rdev = rdev;
            return;
        }
    }
    st.st_uid = fallback.0;
    st.st_gid = fallback.1;
}

fn shadow_lock_base(guest_path: &[u8]) -> Option<&'static [u8]> {
    const BASES: &[&[u8]] = &[
        b"/etc/passwd",
        b"/etc/group",
        b"/etc/shadow",
        b"/etc/gshadow",
    ];
    for base in BASES {
        if let Some(rest) = guest_path.strip_prefix(*base) {
            if let Some(digits) = rest.strip_prefix(b".") {
                if !digits.is_empty() && digits.iter().all(|&b| b.is_ascii_digit()) {
                    return Some(*base);
                }
            }
        }
    }
    None
}

unsafe fn files_match_small(path_a: *const u8, path_b: *const u8) -> bool {
    let fda = sc4(SYS_OPENAT, AT_FDCWD as usize, path_a as usize, O_RDONLY | O_CLOEXEC, 0);
    if fda < 0 {
        return false;
    }
    let fdb = sc4(SYS_OPENAT, AT_FDCWD as usize, path_b as usize, O_RDONLY | O_CLOEXEC, 0);
    if fdb < 0 {
        let _ = sc1(SYS_CLOSE, fda as usize);
        return false;
    }
    let mut ba = [0u8; 64];
    let mut bb = [0u8; 64];
    let na = sc3(SYS_READ, fda as usize, ba.as_mut_ptr() as usize, ba.len());
    let nb = sc3(SYS_READ, fdb as usize, bb.as_mut_ptr() as usize, bb.len());
    let _ = sc1(SYS_CLOSE, fda as usize);
    let _ = sc1(SYS_CLOSE, fdb as usize);
    na > 0 && na == nb && (na as usize) < ba.len() && eq_bytes(&ba[..na as usize], &bb[..nb as usize])
}

/// When Android SELinux forces `linkat` into copy-fallback, shadow-utils
/// (`groupadd`, `useradd`, `chpasswd`) checks `st_nlink == 2` on
/// `/etc/{passwd,group,shadow,gshadow}.<pid>` after linking to `.lock`.
/// Report `st_nlink = 2` only when the corresponding `.lock` file holds the
/// exact same short PID payload, preserving mutual exclusion.
unsafe fn maybe_patch_shadow_lock_nlink(
    st: &mut Stat,
    guest_path: &[u8],
    host_path_cstr: &[u8],
) {
    if st.st_nlink != 1 || (st.st_mode & S_IFMT) != S_IFREG || st.st_size <= 0 || st.st_size >= 64 {
        return;
    }
    let Some(_lock_guest_base) = shadow_lock_base(guest_path) else {
        return;
    };
    let hlen = host_path_cstr.iter().position(|&b| b == 0).unwrap_or(host_path_cstr.len());
    let Some(dot_pos) = host_path_cstr[..hlen].iter().rposition(|&b| b == b'.') else {
        return;
    };
    let mut lock_host = [0u8; PATH_MAX_LEN];
    if dot_pos + b".lock".len() + 1 > lock_host.len() {
        return;
    }
    lock_host[..dot_pos].copy_from_slice(&host_path_cstr[..dot_pos]);
    lock_host[dot_pos..dot_pos + b".lock".len()].copy_from_slice(b".lock");
    lock_host[dot_pos + b".lock".len()] = 0;
    if files_match_small(host_path_cstr.as_ptr(), lock_host.as_ptr()) {
        st.st_nlink = 2;
    }
}

#[inline]
fn patch_stat_path(st: &mut Stat, state: &ShimState, guest_path: &[u8]) {
    let fallback = default_unrecorded_owner(Some(guest_path), state);
    patch_stat_inner(st, state, fallback);
}

#[inline]
unsafe fn patch_stat_fd(fd: i32, st: &mut Stat, state: &ShimState) {
    if let Some(hook) = state.stat_hook {
        let mut uid = st.st_uid;
        let mut gid = st.st_gid;
        let mut mode = st.st_mode;
        let mut rdev = st.st_rdev;
        if hook(st.st_dev, st.st_ino, &mut uid, &mut gid, &mut mode, &mut rdev) == 0 {
            st.st_uid = uid;
            st.st_gid = gid;
            st.st_mode = merge_mode(st.st_mode, mode);
            st.st_rdev = rdev;
            return;
        }
    }
    let fallback = resolve_fd_guest_owner(fd, state);
    st.st_uid = fallback.0;
    st.st_gid = fallback.1;
}

/// Patch Linux aarch64 `struct statx` uid/gid/mode using verified UAPI offsets
/// (`stx_uid=20`, `stx_gid=24`, `stx_mode=28`, `stx_ino=32`).
#[inline]
unsafe fn patch_statx(ptr: usize, state: &ShimState, guest_path: Option<&[u8]>, fd: i32) {
    if ptr == 0 {
        return;
    }
    let base = ptr as *mut u8;
    let real_mode = core::ptr::read_unaligned(base.add(28) as *const u16) as u32;
    let mut mode = real_mode;
    let mut rdev = 0u64;
    if let Some(hook) = state.stat_hook {
        let ino = core::ptr::read_unaligned(base.add(32) as *const u64);
        let major = core::ptr::read_unaligned(base.add(136) as *const u32) as u64;
        let minor = core::ptr::read_unaligned(base.add(140) as *const u32) as u64;
        // Match Linux/glibc makedev(major, minor) encoding so statx keys match stat/fstat.
        let dev = (minor & 0xff)
            | ((major & 0xfff) << 8)
            | ((minor & !0xff) << 12)
            | ((major & !0xfff) << 32);
        let mut h_uid = core::ptr::read_unaligned(base.add(20) as *const u32);
        let mut h_gid = core::ptr::read_unaligned(base.add(24) as *const u32);
        if hook(dev, ino, &mut h_uid, &mut h_gid, &mut mode, &mut rdev) == 0 {
            core::ptr::write_unaligned(base.add(28) as *mut u16, merge_mode(real_mode, mode) as u16);
            core::ptr::write_unaligned(base.add(20) as *mut u32, h_uid);
            core::ptr::write_unaligned(base.add(24) as *mut u32, h_gid);
            return;
        }
    }
    let fallback = match guest_path {
        Some(p) => default_unrecorded_owner(Some(p), state),
        None => resolve_fd_guest_owner(fd, state),
    };
    core::ptr::write_unaligned(base.add(20) as *mut u32, fallback.0);
    core::ptr::write_unaligned(base.add(24) as *mut u32, fallback.1);
}

/// Map `c_cflag & CBAUD` from legacy `struct termios` to numeric speed for `struct termios2`.
#[inline]
fn decode_cbaud(c_cflag: u32) -> u32 {
    match c_cflag & 0x0000_100f {
        0o000000 => 0,
        0o000001 => 50,
        0o000002 => 75,
        0o000003 => 110,
        0o000004 => 134,
        0o000005 => 150,
        0o000006 => 200,
        0o000007 => 300,
        0o000010 => 600,
        0o000011 => 1200,
        0o000012 => 1800,
        0o000013 => 2400,
        0o000014 => 4800,
        0o000015 => 9600,
        0o000016 => 19200,
        0o000017 => 38400,
        0x1001 => 57600,
        0x1002 => 115200,
        0x1003 => 230400,
        0x1004 => 460800,
        0x1005 => 500000,
        0x1006 => 576000,
        0x1007 => 921600,
        0x1008 => 1000000,
        0x1009 => 1152000,
        0x100a => 1500000,
        0x100b => 2000000,
        0x100c => 2500000,
        0x100d => 3000000,
        0x100e => 3500000,
        0x100f => 4000000,
        _ => 38400,
    }
}

#[inline(never)]
unsafe fn append_sandbox_log(state: &ShimState, msg: &[u8]) {
    const MAX_SANDBOX_LOG_BYTES: i64 = 512 * 1024;
    if state.vfs.run_dir_len == 0 {
        log_stderr(msg);
        return;
    }
    let mut path = [0u8; PATH_MAX_LEN];
    let p1 = match copy_slice(&mut path, 0, &state.vfs.run_dir_host[..state.vfs.run_dir_len]) {
        Some(n) => n,
        None => return,
    };
    let p2 = match copy_slice(&mut path, p1, b"/sandbox.log\0") {
        Some(n) => n,
        None => return,
    };
    let _ = p2;
    let fd = sc4(
        SYS_OPENAT,
        AT_FDCWD as usize,
        path.as_ptr() as usize,
        O_WRONLY | O_CREAT | O_APPEND | O_CLOEXEC,
        0o600,
    );
    if fd < 0 {
        return;
    }
    let mut st = Stat::default();
    if sc2(SYS_FSTAT, fd as usize, &mut st as *mut Stat as usize) == 0
        && st.st_size < MAX_SANDBOX_LOG_BYTES
    {
        let _ = sc3(SYS_WRITE, fd as usize, msg.as_ptr() as usize, msg.len());
    }
    let _ = sc1(SYS_CLOSE, fd as usize);
}

#[inline(never)]
unsafe fn log_sandbox_call(state: &mut ShimState, name: &[u8], a0: usize, a1: usize, rc: isize) {
    if state.sandbox_trace_count >= 48 {
        return;
    }
    state.sandbox_trace_count += 1;
    let mut line = [0u8; 256];
    let mut hbuf = [0u8; 18];
    let mut nbuf = [0u8; 20];
    let mut pos = 0usize;
    macro_rules! push {
        ($b:expr) => {
            if let Some(np) = copy_slice(&mut line, pos, $b) {
                pos = np;
            }
        };
    }
    push!(name);
    push!(b" comm=");
    let comm = state.vfs.comm();
    push!(if comm.is_empty() { b"?" } else { comm });
    push!(b" a0=");
    push!(fmt_hex64(a0 as u64, &mut hbuf));
    push!(b" a1=");
    push!(fmt_hex64(a1 as u64, &mut hbuf));
    push!(b" rc=");
    if rc < 0 {
        push!(b"-");
        push!(fmt_u64((-rc) as u64, &mut nbuf));
    } else {
        push!(fmt_u64(rc as u64, &mut nbuf));
    }
    push!(b"\n");
    append_sandbox_log(state, &line[..pos]);
}

#[inline(never)]
unsafe fn log_syscall_to_file(state: &ShimState, nr: usize, rc: isize, path: Option<&[u8]>) {
    let mut line = [0u8; 256];
    let mut nbuf = [0u8; 20];
    let mut pos = 0usize;
    macro_rules! push {
        ($b:expr) => {
            if let Some(np) = copy_slice(&mut line, pos, $b) {
                pos = np;
            }
        };
    }
    push!(b"nr=");
    push!(fmt_u64(nr as u64, &mut nbuf));
    push!(b" rc=");
    if rc < 0 {
        push!(b"-");
        push!(fmt_u64((-rc) as u64, &mut nbuf));
    } else {
        push!(fmt_u64(rc as u64, &mut nbuf));
    }
    if let Some(p) = path {
        push!(b" path=");
        push!(p);
    }
    push!(b"\n");
    append_sandbox_log(state, &line[..pos]);
}

#[inline(never)]
unsafe fn log_sandbox_path(state: &mut ShimState, name: &[u8], path: &[u8], rc: isize) {
    if state.sandbox_trace_count >= 48 {
        return;
    }
    state.sandbox_trace_count += 1;
    let mut line = [0u8; 320];
    let mut nbuf = [0u8; 20];
    let mut pos = 0usize;
    macro_rules! push {
        ($b:expr) => {
            if let Some(np) = copy_slice(&mut line, pos, $b) {
                pos = np;
            }
        };
    }
    push!(name);
    push!(b" comm=");
    let comm = state.vfs.comm();
    push!(if comm.is_empty() { b"?" } else { comm });
    push!(b" path=");
    let plen = path.len().min(160);
    push!(&path[..plen]);
    push!(b" rc=");
    if rc < 0 {
        push!(b"-");
        push!(fmt_u64((-rc) as u64, &mut nbuf));
    } else {
        push!(fmt_u64(rc as u64, &mut nbuf));
    }
    push!(b"\n");
    append_sandbox_log(state, &line[..pos]);
}

fn do_openat(
    state: &mut ShimState,
    dirfd: i32,
    path_ptr: *const u8,
    flags: usize,
    mode: usize,
) -> isize {
    let mut raw = [0u8; PATH_MAX_LEN];
    let len = match unsafe { copy_cstr(path_ptr, &mut raw) } {
        Ok(n) => n,
        Err(e) => return e,
    };
    if state.trace_syscalls || state.trace_boot_remaining > 0 {
        log_stderr(b"  openat: ");
        log_stderr(&raw[..len]);
        log_stderr(b"\n");
    }
    let follow_last = (flags & O_NOFOLLOW) == 0;
    let for_write = (flags & (O_CREAT | O_TRUNC | O_WRONLY | O_RDWR)) != 0;

    let mut host = [0u8; PATH_MAX_LEN];
    let mut guest = [0u8; PATH_MAX_LEN];
    let (kind, _hlen, glen) = match state.vfs.resolve(
        dirfd,
        &raw[..len],
        follow_last,
        for_write,
        &mut host,
        &mut guest,
    ) {
        Ok(v) => v,
        Err(e) => return e,
    };

    let fd = match kind {
        ResolvedKind::ProcMounts => open_synthetic_proc_mounts(&state.vfs),
        ResolvedKind::ProcOverflowId => open_synthetic_proc_overflow_id(&state.vfs),
        ResolvedKind::ProcHostname => open_synthetic_proc_hostname(&state.vfs, &state.hostname.buf[..state.hostname.len]),
        ResolvedKind::ProcSysConst(id) => open_synthetic_proc_sys_const(&state.vfs, id),
        ResolvedKind::ProcStatus(pid) => open_synthetic_proc_status(
            &state.vfs,
            pid,
            &state.creds,
            state.guest_no_new_privs,
        ),
        ResolvedKind::ProcSelfCmdline => open_synthetic_proc_cmdline(&state.vfs),
        ResolvedKind::ProcSelfComm => open_synthetic_proc_comm(&state.vfs),
        ResolvedKind::ProcSelfMaps => open_synthetic_proc_maps(&state.vfs),
        ResolvedKind::ProcSelfAuxv => open_synthetic_proc_auxv(&state.vfs, state.loader.auxv_bytes()),
        ResolvedKind::ProcSelfExe => {
            // Opening /proc/self/exe resolves to the virtual guest executable path on host.
            let exe_len = state.vfs.exe_len;
            let mut exe_copy = [0u8; PATH_MAX_LEN];
            exe_copy[..exe_len].copy_from_slice(&state.vfs.exe_guest[..exe_len]);
            let mut eh = [0u8; PATH_MAX_LEN];
            let mut eg = [0u8; PATH_MAX_LEN];
            match state.vfs.resolve(AT_FDCWD, &exe_copy[..exe_len], true, false, &mut eh, &mut eg) {
                Ok((ResolvedKind::HostPath, _, _)) => unsafe {
                    sc4(SYS_OPENAT, AT_FDCWD as usize, eh.as_ptr() as usize, flags, mode)
                },
                _ => -ENOENT,
            }
        }
        ResolvedKind::RelativeDirFd => {
            // Virtualize `openat(dirfd("/proc/self"), "maps"|"auxv", ...)` so host_exe never leaks.
            let is_maps = eq_bytes(&raw[..len], b"maps") || raw[..len].ends_with(b"/maps");
            let is_auxv = eq_bytes(&raw[..len], b"auxv") || raw[..len].ends_with(b"/auxv");
            if (is_maps || is_auxv) && dirfd >= 0 {
                let mut dtarget = [0u8; PATH_MAX_LEN];
                let dn = unsafe { readlink_proc_fd(dirfd, &mut dtarget) };
                if dn > 0 && starts_with(&dtarget[..dn as usize], b"/proc/") {
                    return if is_maps {
                        open_synthetic_proc_maps(&state.vfs)
                    } else {
                        open_synthetic_proc_auxv(&state.vfs, state.loader.auxv_bytes())
                    };
                }
            }
            // Prevent opening host `liblinuxshim.so` via `openat(dirfd("/proc/self"), "exe", ...)`.
            if eq_bytes(&raw[..len], b"exe") || raw[..len].ends_with(b"/exe") {
                let mut probe = [0u8; PATH_MAX_LEN];
                let pn = unsafe {
                    sc4(
                        SYS_READLINKAT,
                        dirfd as usize,
                        host.as_ptr() as usize,
                        probe.as_mut_ptr() as usize,
                        probe.len(),
                    )
                };
                if pn > 0 && state.vfs.is_host_exe(&probe[..pn as usize]) {
                    let exe_len = state.vfs.exe_len;
                    let mut exe_copy = [0u8; PATH_MAX_LEN];
                    exe_copy[..exe_len].copy_from_slice(&state.vfs.exe_guest[..exe_len]);
                    let mut eh = [0u8; PATH_MAX_LEN];
                    let mut eg = [0u8; PATH_MAX_LEN];
                    return match state.vfs.resolve(AT_FDCWD, &exe_copy[..exe_len], true, false, &mut eh, &mut eg) {
                        Ok((ResolvedKind::HostPath, _, _)) => unsafe {
                            sc4(SYS_OPENAT, AT_FDCWD as usize, eh.as_ptr() as usize, flags, mode)
                        },
                        _ => -ENOENT,
                    };
                }
            }
            unsafe {
                sc4(SYS_OPENAT, dirfd as usize, host.as_ptr() as usize, flags, mode)
            }
        }
        ResolvedKind::HostPath => {
            if state.vfs.overlay_active && for_write {
                let (parent, _) = crate::vfs::split_parent_base(&guest[..glen]);
                let _ = state.vfs.ensure_upper_dir(parent);
                // If opening an existing lower-only file for write without O_CREAT,
                // copy it up first so O_RDWR/O_WRONLY/O_TRUNC succeed instead of -ENOENT.
                let _ = state.vfs.copy_up_if_needed(&guest[..glen]);
                if (flags & O_CREAT) != 0 {
                    state.vfs.clear_whiteout(&guest[..glen]);
                }
            }
            // Fast path: use pre-opened O_PATH prefix cache for non-overlay reads.
            if !state.vfs.overlay_active && !for_write {
                if let Some((cached_fd, off)) = state.vfs.lookup_cached_prefix(&guest[..glen]) {
                    let tail = &guest[off..glen];
                    let rel = if tail.is_empty() {
                        b".".as_slice()
                    } else if tail[0] == b'/' {
                        &tail[1..]
                    } else {
                        tail
                    };
                    let mut rel_buf = [0u8; PATH_MAX_LEN];
                    if copy_into_nul(&mut rel_buf, rel).is_ok() {
                        let fd = unsafe {
                            sc4(
                                SYS_OPENAT,
                                cached_fd as usize,
                                rel_buf.as_ptr() as usize,
                                flags,
                                mode,
                            )
                        };
                        if fd >= 0 {
                            return fd;
                        }
                    }
                }
            }
            let fd = unsafe {
                sc4(SYS_OPENAT, AT_FDCWD as usize, host.as_ptr() as usize, flags, mode)
            };
            if fd >= 0 && (flags & O_CREAT) != 0 {
                if let Some(set_hook) = state.set_hook {
                    let mut st = Stat::default();
                    if unsafe { sc2(SYS_FSTAT, fd as usize, &mut st as *mut Stat as usize) } == 0 {
                        // mask = 0b0111 (uid | gid | mode)
                        set_hook(
                            st.st_dev,
                            st.st_ino,
                            state.creds.euid,
                            state.creds.egid,
                            (st.st_mode & S_IFMT) | (mode as u32 & 0o7777),
                            0,
                            0b0111,
                        );
                    }
                }
            }
            fd
        }
    };
    if fd < 0 {
        let p = &raw[..len];
        if state.trace_syscalls {
            unsafe { log_syscall_to_file(state, SYS_OPENAT, fd, Some(p)); }
        }
        let is_id_map = eq_bytes(p, b"uid_map")
            || p.ends_with(b"/uid_map")
            || eq_bytes(p, b"gid_map")
            || p.ends_with(b"/gid_map")
            || eq_bytes(p, b"setgroups")
            || p.ends_with(b"/setgroups");
        let is_sandbox_meta = state.sandbox_child
            && (starts_with(p, b"/proc/") || starts_with(p, b"/dev/") || starts_with(p, b"/sys/"));
        if is_id_map || is_sandbox_meta {
            unsafe { log_sandbox_path(state, b"openat_err", p, fd); }
        }
    } else if state.trace_syscalls {
        unsafe { log_syscall_to_file(state, SYS_OPENAT, fd, Some(&raw[..len])); }
    }
    fd
}

unsafe fn is_shim_internal_fd(state: &ShimState, fd: i32) -> bool {
    let matches_slot = if fd == state.vfs.rootfs_fd || fd == state.vfs.lower_fd || fd == state.vfs.upper_fd {
        true
    } else {
        let mut found = false;
        let mut i = 0;
        while i < state.vfs.prefix_cache.len() {
            if state.vfs.prefix_cache[i].fd == fd {
                found = true;
                break;
            }
            i += 1;
        }
        found
    };
    if !matches_slot {
        return false;
    }
    // Verify it is still an O_PATH dirfd; if a guest overwrote the slot via dup2/dup3
    // with a pipe or socket (e.g. GLib g_spawn child_err_pipe), let close_cloexec_fds close it.
    let fl = sc3(SYS_FCNTL, fd as usize, F_GETFL, 0);
    fl >= 0 && (fl as usize & O_PATH) != 0
}

/// Collect active, verified `O_PATH` internal dirfds owned by `VfsState`, sorted ascending.
unsafe fn collect_shim_internal_fds(state: &ShimState, out: &mut [u32; 9]) -> usize {
    let mut cands = [0i32; 9];
    cands[0] = state.vfs.rootfs_fd;
    cands[1] = state.vfs.lower_fd;
    cands[2] = state.vfs.upper_fd;
    let mut i = 0usize;
    while i < state.vfs.prefix_cache.len() {
        cands[3 + i] = state.vfs.prefix_cache[i].fd;
        i += 1;
    }
    let mut n = 0usize;
    let mut ci = 0usize;
    while ci < cands.len() {
        let fd = cands[ci];
        ci += 1;
        if fd < 0 || !is_shim_internal_fd(state, fd) {
            continue;
        }
        let ufd = fd as u32;
        let mut dup = false;
        let mut j = 0usize;
        while j < n {
            if out[j] == ufd {
                dup = true;
                break;
            }
            j += 1;
        }
        if !dup {
            let mut k = n;
            while k > 0 && out[k - 1] > ufd {
                out[k] = out[k - 1];
                k -= 1;
            }
            out[k] = ufd;
            n += 1;
        }
    }
    n
}

fn deactivate_dir_merges_in_range(state: &mut ShimState, first: u32, last: u32) {
    let mut j = 0usize;
    while j < MAX_DIR_MERGES {
        let entry = &mut state.dir_merges[j];
        if entry.active && entry.fd >= 0 {
            let fd = entry.fd as u32;
            if fd >= first && fd <= last {
                entry.active = false;
            }
        }
        j += 1;
    }
}

/// Split `close_range(first, last, flags)` around active internal `O_PATH` dirfds
/// (normally relocated to `>= vfs::INTERNAL_FD_MIN`) so guest fds close or become
/// `FD_CLOEXEC` while `shim-core`'s handles remain intact.
unsafe fn do_close_range(state: &mut ShimState, first: u32, last: u32, flags: u32) -> isize {
    const CLOSE_RANGE_UNSHARE: u32 = 1 << 1;
    const CLOSE_RANGE_CLOEXEC: u32 = 1 << 2;
    if (flags & !(CLOSE_RANGE_UNSHARE | CLOSE_RANGE_CLOEXEC)) != 0 || first > last {
        return -EINVAL;
    }
    let mut protected = [0u32; 9];
    let pcount = collect_shim_internal_fds(state, &mut protected);
    let mut seg_flags = flags;
    let mut cur = first;
    let mut done = false;
    let mut i = 0usize;
    while i < pcount {
        let p = protected[i];
        i += 1;
        if p < cur {
            continue;
        }
        if p > last {
            break;
        }
        if cur < p {
            let seg_end = p - 1;
            let rc = sc3(SYS_CLOSE_RANGE, cur as usize, seg_end as usize, seg_flags as usize);
            if rc < 0 {
                return rc;
            }
            seg_flags &= !CLOSE_RANGE_UNSHARE;
            if (flags & CLOSE_RANGE_CLOEXEC) == 0 {
                deactivate_dir_merges_in_range(state, cur, seg_end);
            }
        }
        match p.checked_add(1) {
            Some(next) if next <= last => cur = next,
            _ => {
                done = true;
                break;
            }
        }
    }
    if !done && cur <= last {
        let rc = sc3(SYS_CLOSE_RANGE, cur as usize, last as usize, seg_flags as usize);
        if rc < 0 {
            return rc;
        }
        if (flags & CLOSE_RANGE_CLOEXEC) == 0 {
            deactivate_dir_merges_in_range(state, cur, last);
        }
    }
    0
}

unsafe fn do_fchmodat(
    state: &ShimState,
    dirfd: usize,
    path_ptr: *const u8,
    mode: usize,
    flags: usize,
    h1: &mut [u8; PATH_MAX_LEN],
    g1: &mut [u8; PATH_MAX_LEN],
) -> isize {
    match resolve_simple(state, dirfd as i32, path_ptr, (flags & AT_SYMLINK_NOFOLLOW) == 0, true, h1, g1) {
        Ok((ResolvedKind::HostPath, _, glen)) => {
            if state.vfs.overlay_active {
                if let Err(e) = state.vfs.copy_up_if_needed(&g1[..glen]) {
                    return e;
                }
            }
            if let Some(set_hook) = state.set_hook {
                let mut st = Stat::default();
                if sc4(SYS_NEWFSTATAT, AT_FDCWD as usize, h1.as_ptr() as usize, &mut st as *mut Stat as usize, flags) == 0 {
                    set_hook(st.st_dev, st.st_ino, 0, 0, (st.st_mode & S_IFMT) | (mode as u32 & 0o7777), 0, 0b0100);
                }
            }
            sc4(SYS_FCHMODAT, AT_FDCWD as usize, h1.as_ptr() as usize, mode & 0o0777, flags)
        }
        Ok((ResolvedKind::RelativeDirFd, _, _)) => sc4(SYS_FCHMODAT, dirfd, h1.as_ptr() as usize, mode & 0o0777, flags),
        Ok(_) => 0,
        Err(e) => e,
    }
}

fn parse_fd_name(name: &[u8]) -> Option<i32> {
    if name.is_empty() {
        return None;
    }
    let mut val: i32 = 0;
    for &b in name {
        if b < b'0' || b > b'9' {
            return None;
        }
        val = val.checked_mul(10)?.checked_add((b - b'0') as i32)?;
    }
    Some(val)
}

/// Close all guest `FD_CLOEXEC` file descriptors on successful userland `execve`,
/// preserving `shim-core`'s internal `O_PATH` directory handles.
unsafe fn close_cloexec_fds(state: &mut ShimState) {
    let mut round = 0usize;
    while round < 64 {
        round += 1;
        let dirfd = sc4(
            SYS_OPENAT,
            AT_FDCWD as usize,
            b"/proc/self/fd\0".as_ptr() as usize,
            O_RDONLY | O_DIRECTORY | O_CLOEXEC,
            0,
        );
        if dirfd < 0 {
            return;
        }
        let dirfd_i32 = dirfd as i32;
        let mut to_close = [0i32; 256];
        let mut close_n = 0usize;
        let mut overflow = false;
        let mut buf = [0u8; 4096];

        loop {
            let n = sc3(SYS_GETDENTS64, dirfd as usize, buf.as_mut_ptr() as usize, buf.len());
            if n <= 0 {
                break;
            }
            let n = n as usize;
            let mut pos = 0usize;
            while pos + 19 <= n {
                let reclen = u16::from_ne_bytes([buf[pos + 16], buf[pos + 17]]) as usize;
                if reclen < 19 || pos + reclen > n {
                    break;
                }
                let name_start = pos + 19;
                let mut name_end = name_start;
                while name_end < pos + reclen && buf[name_end] != 0 {
                    name_end += 1;
                }
                if let Some(fd) = parse_fd_name(&buf[name_start..name_end]) {
                    if fd != dirfd_i32 && !is_shim_internal_fd(state, fd) {
                        let flags = sc3(SYS_FCNTL, fd as usize, F_GETFD, 0);
                        if flags >= 0 && (flags as usize & FD_CLOEXEC) != 0 {
                            if close_n < to_close.len() {
                                to_close[close_n] = fd;
                                close_n += 1;
                            } else {
                                overflow = true;
                                break;
                            }
                        }
                    }
                }
                pos += reclen;
            }
            if overflow {
                break;
            }
        }

        let _ = sc1(SYS_CLOSE, dirfd as usize);
        if close_n == 0 {
            break;
        }
        let mut i = 0;
        while i < close_n {
            let fd = to_close[i];
            let _ = sc1(SYS_CLOSE, fd as usize);
            let mut j = 0;
            while j < MAX_DIR_MERGES {
                if state.dir_merges[j].active && state.dir_merges[j].fd == fd {
                    state.dir_merges[j].active = false;
                }
                j += 1;
            }
            i += 1;
        }
        if !overflow {
            break;
        }
    }
}

extern "C" fn exit_sibling_thread(_sig: i32) {
    unsafe {
        let _ = sc1(SYS_EXIT, 0);
    }
}

/// Emulate Linux `de_thread()` during userspace `execve(2)`: terminate all sibling
/// threads before unmapping the previous guest ELF (otherwise live GLib/dconf worker
/// threads in processes like `gnome-session` fault immediately with SIGSEGV).
unsafe fn terminate_other_threads() {
    const SIG_EXEC_EXIT: usize = 60;
    const SYS_NANOSLEEP: usize = 101;
    let self_pid = sc0(SYS_GETPID);
    let self_tid = sc0(SYS_GETTID);
    if self_pid <= 0 || self_tid <= 0 {
        return;
    }

    let mut installed = false;
    let mut round = 0usize;
    while round < 40 {
        round += 1;
        let dirfd = sc4(
            SYS_OPENAT,
            AT_FDCWD as usize,
            b"/proc/self/task\0".as_ptr() as usize,
            O_RDONLY | O_DIRECTORY | O_CLOEXEC,
            0,
        );
        if dirfd < 0 {
            return;
        }
        let mut found_other = false;
        let mut buf = [0u8; 2048];
        loop {
            let n = sc3(SYS_GETDENTS64, dirfd as usize, buf.as_mut_ptr() as usize, buf.len());
            if n <= 0 {
                break;
            }
            let n = n as usize;
            let mut pos = 0usize;
            while pos + 19 < n {
                let reclen = core::ptr::read_unaligned(buf.as_ptr().add(pos + 16) as *const u16) as usize;
                if reclen == 0 || pos + reclen > n {
                    break;
                }
                let name_ptr = buf.as_ptr().add(pos + 19);
                let max_name = reclen - 19;
                let mut name_len = 0usize;
                while name_len < max_name && *name_ptr.add(name_len) != 0 {
                    name_len += 1;
                }
                let name = core::slice::from_raw_parts(name_ptr, name_len);
                if let Some(tid) = parse_fd_name(name) {
                    if tid as isize != self_tid {
                        if !installed {
                            let act = KernelSigAction {
                                sa_handler: exit_sibling_thread as *const () as usize,
                                sa_flags: 0,
                                sa_restorer: 0,
                                sa_mask: 0,
                            };
                            let _ = sc4(
                                SYS_RT_SIGACTION,
                                SIG_EXEC_EXIT,
                                &act as *const KernelSigAction as usize,
                                0,
                                8,
                            );
                            installed = true;
                        }
                        let _ = sc3(SYS_TGKILL, self_pid as usize, tid as usize, SIG_EXEC_EXIT);
                        found_other = true;
                    }
                }
                pos += reclen;
            }
        }
        let _ = sc1(SYS_CLOSE, dirfd as usize);
        if !found_other {
            return;
        }
        let ts: [i64; 2] = [0, 1_000_000]; // 1ms
        let _ = sc2(SYS_NANOSLEEP, ts.as_ptr() as usize, 0);
    }
    // Bounded wait exhausted; log clearly so surviving-thread SIGSEGV risk is observable.
    let msg = b"[shim] WARN: terminate_other_threads timed out after 40ms with live sibling thread(s)\n";
    let _ = sc3(SYS_WRITE, 2, msg.as_ptr() as usize, msg.len());
}

/// Emulate Linux `execve(2)` signal-disposition reset: every caught handler
/// (anything other than `SIG_DFL=0` or `SIG_IGN=1`) points into the old ELF
/// image and would SIGSEGV once unmapped (e.g. parent `SIGCHLD` handlers in
/// `greetd`/`dpkg` crashing `gtkgreet`/`python3`). Preserve `SIGSYS` so
/// `shim-core` stays installed.
unsafe fn reset_signals_for_exec() {
    let dfl = KernelSigAction {
        sa_handler: 0,
        sa_flags: 0,
        sa_restorer: 0,
        sa_mask: 0,
    };
    let mut old = KernelSigAction {
        sa_handler: 0,
        sa_flags: 0,
        sa_restorer: 0,
        sa_mask: 0,
    };
    let mut sig = 1usize;
    while sig <= 64 {
        if sig != 9 && sig != 19 && sig != SIGSYS {
            let rc = sc4(
                SYS_RT_SIGACTION,
                sig,
                0,
                &mut old as *mut KernelSigAction as usize,
                8,
            );
            if rc == 0 && old.sa_handler != 0 && old.sa_handler != 1 {
                let _ = sc4(
                    SYS_RT_SIGACTION,
                    sig,
                    &dfl as *const KernelSigAction as usize,
                    0,
                    8,
                );
            }
        }
        sig += 1;
    }
}

fn do_execve(
    state: &mut ShimState,
    dirfd: i32,
    path_ptr: *const u8,
    argv_ptr: *const *const u8,
    envp_ptr: *const *const u8,
    uctx: *mut u8,
) -> isize {
    let mut path_buf = [0u8; PATH_MAX_LEN];
    let path_len = match unsafe { copy_cstr(path_ptr, &mut path_buf) } {
        Ok(n) => n,
        Err(e) => return e,
    };

    let mut arg_arena = [0u8; ARG_ARENA_SIZE];
    let mut arg_pos = 0usize;
    let mut arg_slices: [&[u8]; MAX_EXEC_ARGS] = [&[]; MAX_EXEC_ARGS];
    let mut arg_count = 0usize;
    if !argv_ptr.is_null() {
        loop {
            let p = unsafe { *argv_ptr.add(arg_count) };
            if p.is_null() {
                break;
            }
            if arg_count >= MAX_EXEC_ARGS || arg_pos >= ARG_ARENA_SIZE {
                return -E2BIG;
            }
            match unsafe { copy_cstr(p, &mut arg_arena[arg_pos..]) } {
                Ok(n) => {
                    arg_slices[arg_count] = unsafe {
                        core::slice::from_raw_parts(arg_arena.as_ptr().add(arg_pos), n)
                    };
                    arg_pos += n;
                    arg_count += 1;
                }
                Err(e) if e == -ENAMETOOLONG => return -E2BIG,
                Err(e) => return e,
            }
        }
    }

    let mut env_arena = [0u8; ENV_ARENA_SIZE];
    let mut env_pos = 0usize;
    let mut env_slices: [&[u8]; MAX_EXEC_ENVS] = [&[]; MAX_EXEC_ENVS];
    let mut env_count = 0usize;
    let mut env_i = 0usize;
    if !envp_ptr.is_null() {
        while env_count < MAX_EXEC_ENVS && env_pos < ENV_ARENA_SIZE {
            let p = unsafe { *envp_ptr.add(env_i) };
            if p.is_null() {
                break;
            }
            env_i += 1;
            match unsafe { copy_cstr(p, &mut env_arena[env_pos..]) } {
                Ok(n) => {
                    env_slices[env_count] = unsafe {
                        core::slice::from_raw_parts(env_arena.as_ptr().add(env_pos), n)
                    };
                    env_pos += n;
                    env_count += 1;
                }
                Err(e) if e == -ENAMETOOLONG => return -E2BIG,
                Err(e) => return e,
            }
        }
    }

    let creds = CredValues {
        uid: state.creds.ruid,
        euid: state.creds.euid,
        gid: state.creds.rgid,
        egid: state.creds.egid,
    };

    state.loader.pre_unmap_hook = Some(terminate_other_threads);
    match load_guest_exec(
        &mut state.vfs,
        &mut state.loader,
        dirfd,
        &path_buf[..path_len],
        &arg_slices[..arg_count],
        &env_slices[..env_count],
        creds,
        state.stat_hook,
        !state.guest_no_new_privs,
    ) {
        Ok(img) => {
            if img.suid_applied {
                state.creds.euid = img.euid;
                state.creds.suid = img.euid;
            }
            if img.sgid_applied {
                state.creds.egid = img.egid;
                state.creds.sgid = img.egid;
            }
            if state.trace_exec {
                log_stderr(b"[linuxshim exec ok] ");
                log_stderr(&path_buf[..path_len]);
                log_stderr(b" argv0=");
                if arg_count > 0 {
                    log_stderr(arg_slices[0]);
                }
                log_stderr(b" canon=");
                log_stderr(state.vfs.exe());
                log_stderr(b" comm=");
                log_stderr(state.vfs.comm());
                log_stderr(b"\n");
            }
            unsafe {
                // Emulate Linux execve close-on-exec and signal-reset semantics after load succeeds.
                close_cloexec_fds(state);
                reset_signals_for_exec();
                publish_self_cred(state);
                // Give each newly exec'd guest image a fresh sandbox trace budget.
                state.sandbox_trace_count = 0;
                if state.sandbox_child {
                    log_sandbox_path(state, b"exec_ok", &path_buf[..path_len], arg_count as isize);
                }
                // Rewrite ucontext so rt_sigreturn jumps directly into the loaded guest image.
                core::ptr::write_unaligned(uctx.add(UCONTEXT_OFF_PC) as *mut u64, img.entry_pc);
                core::ptr::write_unaligned(uctx.add(UCONTEXT_OFF_SP) as *mut u64, img.stack_sp);
                let mut r = 0usize;
                while r < 31 {
                    core::ptr::write_unaligned(
                        uctx.add(UCONTEXT_OFF_REGS + r * 8) as *mut u64,
                        0,
                    );
                    r += 1;
                }
            }
            0
        }
        Err(e) => {
            if state.sandbox_child || (e != -ENOENT && e != -ENOTDIR) {
                unsafe { log_sandbox_path(state, b"exec_err", &path_buf[..path_len], e); }
            }
            if state.trace_exec {
                let mut num = [0u8; 20];
                log_stderr(b"[linuxshim exec err=");
                log_stderr(fmt_u64((-e) as u64, &mut num));
                log_stderr(b"] ");
                log_stderr(&path_buf[..path_len]);
                log_stderr(b"\n");
            }
            e
        }
    }
}

unsafe fn link_copy_fallback(
    d1: i32,
    h1: &[u8; PATH_MAX_LEN],
    empty_src: bool,
    follow_src: bool,
    d2: i32,
    h2: &[u8; PATH_MAX_LEN],
) -> isize {
    let mut st = Stat::default();
    let src_rc = if empty_src {
        sc2(SYS_FSTAT, d1 as usize, &mut st as *mut Stat as usize)
    } else {
        // Respect AT_SYMLINK_FOLLOW so systemd's O_TMPFILE + linkat("/proc/self/fd/<fd>", ...,
        // dst, AT_SYMLINK_FOLLOW) copies the regular file instead of creating a broken symlink
        // to "#<inode> (deleted)" (which broke /run/systemd/sessions/* for logind/polkit).
        let stat_flags = if follow_src { 0 } else { AT_SYMLINK_NOFOLLOW };
        sc4(SYS_NEWFSTATAT, d1 as usize, h1.as_ptr() as usize, &mut st as *mut Stat as usize, stat_flags)
    };
    if src_rc < 0 {
        return src_rc;
    }
    let ftype = st.st_mode & S_IFMT;
    if ftype == S_IFDIR {
        return -EPERM;
    }
    if ftype == S_IFLNK && !empty_src {
        let mut target = [0u8; PATH_MAX_LEN];
        let rl = sc4(SYS_READLINKAT, d1 as usize, h1.as_ptr() as usize, target.as_mut_ptr() as usize, target.len() - 1);
        if rl < 0 {
            return rl;
        }
        target[rl as usize] = 0;
        return sc3(SYS_SYMLINKAT, target.as_ptr() as usize, d2 as usize, h2.as_ptr() as usize);
    }
    if ftype != S_IFREG {
        return -EPERM;
    }
    let src_fd = if empty_src {
        let mut fdp = [0u8; 48];
        if fmt_proc_self_fd(d1, &mut fdp).is_none() {
            return -EBADF;
        }
        sc4(SYS_OPENAT, AT_FDCWD as usize, fdp.as_ptr() as usize, O_RDONLY | O_CLOEXEC, 0)
    } else {
        sc4(SYS_OPENAT, d1 as usize, h1.as_ptr() as usize, O_RDONLY | O_CLOEXEC, 0)
    };
    if src_fd < 0 {
        return src_fd;
    }
    let mode = (st.st_mode & 0o0777) | 0o600;
    let dst_fd = sc4(
        SYS_OPENAT,
        d2 as usize,
        h2.as_ptr() as usize,
        O_CREAT | O_EXCL | O_WRONLY | O_CLOEXEC,
        mode as usize,
    );
    if dst_fd < 0 {
        let _ = sc1(SYS_CLOSE, src_fd as usize);
        return dst_fd;
    }
    let mut buf = [0u8; 4096];
    let mut err: isize = 0;
    loop {
        let n = sc3(SYS_READ, src_fd as usize, buf.as_mut_ptr() as usize, buf.len());
        if n < 0 {
            if n == -EINTR {
                continue;
            }
            err = n;
            break;
        }
        if n == 0 {
            break;
        }
        let mut off = 0usize;
        while off < n as usize {
            let w = sc3(SYS_WRITE, dst_fd as usize, buf.as_ptr().add(off) as usize, n as usize - off);
            if w < 0 {
                if w == -EINTR {
                    continue;
                }
                err = w;
                break;
            }
            off += w as usize;
        }
        if err < 0 {
            break;
        }
    }
    let _ = sc1(SYS_CLOSE, src_fd as usize);
    let _ = sc1(SYS_CLOSE, dst_fd as usize);
    if err < 0 {
        let _ = sc3(SYS_UNLINKAT, d2 as usize, h2.as_ptr() as usize, 0);
        return err;
    }
    let _ = sc4(SYS_FCHMODAT, d2 as usize, h2.as_ptr() as usize, (st.st_mode & 0o0777) as usize, 0);
    0
}

/// Rewrite a received `struct ucred` (`pid`, `uid`, `gid`) from real host uid/gid
/// to the guest's virtual uid/gid so D-Bus EXTERNAL auth and SO_PEERCRED match.
#[inline]
unsafe fn patch_ucred_recv(ucred: *mut u8, state: &ShimState) {
    let peer_pid = core::ptr::read_unaligned(ucred as *const u32);
    let real_euid = sc0(SYS_GETEUID) as u32;
    let real_egid = sc0(SYS_GETEGID) as u32;
    let uid = core::ptr::read_unaligned(ucred.add(4) as *const u32);
    let gid = core::ptr::read_unaligned(ucred.add(8) as *const u32);
    if uid == real_euid || gid == real_egid {
        let (vuid, vgid) = crate::fakeroot_bridge::get_shared_pid_cred(peer_pid)
            .unwrap_or((state.creds.euid, state.creds.egid));
        if uid == real_euid {
            core::ptr::write_unaligned(ucred.add(4) as *mut u32, vuid);
        }
        if gid == real_egid {
            core::ptr::write_unaligned(ucred.add(8) as *mut u32, vgid);
        }
    }
}

#[inline]
unsafe fn publish_self_cred(state: &ShimState) {
    let pid = sc0(SYS_GETPID) as u32;
    crate::fakeroot_bridge::set_shared_pid_cred(pid, state.creds.euid, state.creds.egid);
}

/// Rewrite outbound `SCM_CREDENTIALS` uid/gid to real host uid/gid so the kernel accepts
/// Rewrite `AF_UNIX` `msg_name` (needed for `sd_notify` / `SOCK_DGRAM` targeting `/run/...`)
/// and normalize `SCM_CREDENTIALS` to real kernel `(pid, euid, egid)` so the kernel accepts
/// GDBus/libdbus credential messages instead of rejecting virtual ids with `-EPERM`/`-EINVAL`.
unsafe fn do_sendmsg_creds(fd: usize, msg_ptr: *const u8, flags: usize, vfs: &VfsState) -> isize {
    const MSG_HDR_LEN: usize = 56;
    const MSG_OFF_NAME: usize = 0;
    const MSG_OFF_NAMELEN: usize = 8;
    const MSG_OFF_CONTROL: usize = 32;
    const MSG_OFF_CONTROLLEN: usize = 40;
    const CMSG_HDR_LEN: usize = 16;
    const UCRED_LEN: usize = 12;
    const MAX_CTRL: usize = 1024;

    let name_ptr = core::ptr::read_unaligned(msg_ptr.add(MSG_OFF_NAME) as *const usize);
    let name_len = core::ptr::read_unaligned(msg_ptr.add(MSG_OFF_NAMELEN) as *const u32) as usize;
    let mut sbuf = [0u8; 128];
    let rewritten_name_len = if name_ptr != 0 && name_len >= 3 {
        maybe_rewrite_unix_sockaddr(vfs, name_ptr as *const u8, name_len, &mut sbuf)
    } else {
        None
    };

    let ctrl_ptr = core::ptr::read_unaligned(msg_ptr.add(MSG_OFF_CONTROL) as *const usize);
    let ctrl_len = core::ptr::read_unaligned(msg_ptr.add(MSG_OFF_CONTROLLEN) as *const usize);
    let mut ctrl_aligned = [0u64; MAX_CTRL / 8];
    let mut patched = false;
    if ctrl_ptr != 0 && ctrl_len >= CMSG_HDR_LEN + UCRED_LEN && ctrl_len <= MAX_CTRL {
        let ctrl_bytes = core::slice::from_raw_parts_mut(ctrl_aligned.as_mut_ptr() as *mut u8, ctrl_len);
        core::ptr::copy_nonoverlapping(ctrl_ptr as *const u8, ctrl_bytes.as_mut_ptr(), ctrl_len);

        let real_pid = sc0(SYS_GETPID) as u32;
        let real_euid = sc0(SYS_GETEUID) as u32;
        let real_egid = sc0(SYS_GETEGID) as u32;
        let mut off = 0usize;
        while off + CMSG_HDR_LEN <= ctrl_len {
            let base = ctrl_bytes.as_mut_ptr().add(off);
            let cmsg_len = core::ptr::read_unaligned(base as *const usize);
            if cmsg_len < CMSG_HDR_LEN || off.saturating_add(cmsg_len) > ctrl_len {
                break;
            }
            let level = core::ptr::read_unaligned(base.add(8) as *const u32) as usize;
            let ctype = core::ptr::read_unaligned(base.add(12) as *const u32);
            if level == SOL_SOCKET && ctype == SCM_CREDENTIALS && cmsg_len >= CMSG_HDR_LEN + UCRED_LEN {
                let ucred = base.add(CMSG_HDR_LEN);
                let pid = core::ptr::read_unaligned(ucred as *const u32);
                let uid = core::ptr::read_unaligned(ucred.add(4) as *const u32);
                let gid = core::ptr::read_unaligned(ucred.add(8) as *const u32);
                // Kernel validates ucred.pid == current->tgid; normalize virtual PID if needed.
                if pid != real_pid {
                    core::ptr::write_unaligned(ucred as *mut u32, real_pid);
                    patched = true;
                }
                if uid != real_euid {
                    core::ptr::write_unaligned(ucred.add(4) as *mut u32, real_euid);
                    patched = true;
                }
                if gid != real_egid {
                    core::ptr::write_unaligned(ucred.add(8) as *mut u32, real_egid);
                    patched = true;
                }
            }
            let step = (cmsg_len.saturating_add(7)) & !7usize;
            if step == 0 {
                break;
            }
            off = off.saturating_add(step);
        }
    }

    if rewritten_name_len.is_none() && !patched {
        return sc3(SYS_SENDMSG, fd, msg_ptr as usize, flags);
    }

    let mut msg_copy = [0u64; MSG_HDR_LEN / 8];
    let msg_bytes = msg_copy.as_mut_ptr() as *mut u8;
    core::ptr::copy_nonoverlapping(msg_ptr, msg_bytes, MSG_HDR_LEN);
    if let Some(slen) = rewritten_name_len {
        core::ptr::write_unaligned(msg_bytes.add(MSG_OFF_NAME) as *mut usize, sbuf.as_ptr() as usize);
        core::ptr::write_unaligned(msg_bytes.add(MSG_OFF_NAMELEN) as *mut u32, slen as u32);
    }
    if patched {
        core::ptr::write_unaligned(
            msg_bytes.add(MSG_OFF_CONTROL) as *mut usize,
            ctrl_aligned.as_ptr() as usize,
        );
    }
    sc3(SYS_SENDMSG, fd, msg_bytes as usize, flags)
}

unsafe fn patch_recvmsg_creds(msg_ptr: *const u8, state: &ShimState) {
    const MSG_OFF_CONTROL: usize = 32;
    const MSG_OFF_CONTROLLEN: usize = 40;
    const CMSG_HDR_LEN: usize = 16;
    const UCRED_LEN: usize = 12;

    let ctrl_ptr = core::ptr::read_unaligned(msg_ptr.add(MSG_OFF_CONTROL) as *const usize);
    let ctrl_len = core::ptr::read_unaligned(msg_ptr.add(MSG_OFF_CONTROLLEN) as *const usize);
    if ctrl_ptr == 0 || ctrl_len < CMSG_HDR_LEN + UCRED_LEN {
        return;
    }
    let mut off = 0usize;
    while off + CMSG_HDR_LEN <= ctrl_len {
        let base = (ctrl_ptr as *mut u8).add(off);
        let cmsg_len = core::ptr::read_unaligned(base as *const usize);
        if cmsg_len < CMSG_HDR_LEN || off.saturating_add(cmsg_len) > ctrl_len {
            break;
        }
        let level = core::ptr::read_unaligned(base.add(8) as *const u32) as usize;
        let ctype = core::ptr::read_unaligned(base.add(12) as *const u32);
        if level == SOL_SOCKET && ctype == SCM_CREDENTIALS && cmsg_len >= CMSG_HDR_LEN + UCRED_LEN {
            patch_ucred_recv(base.add(CMSG_HDR_LEN), state);
        }
        let step = (cmsg_len.saturating_add(7)) & !7usize;
        if step == 0 {
            break;
        }
        off = off.saturating_add(step);
    }
}

fn resolve_simple(
    state: &ShimState,
    dirfd: i32,
    path_ptr: *const u8,
    follow_last: bool,
    for_write: bool,
    out_host: &mut [u8; PATH_MAX_LEN],
    out_guest: &mut [u8; PATH_MAX_LEN],
) -> Result<(ResolvedKind, usize, usize), isize> {
    let mut raw = [0u8; PATH_MAX_LEN];
    let len = unsafe { copy_cstr(path_ptr, &mut raw) }?;
    state
        .vfs
        .resolve(dirfd, &raw[..len], follow_last, for_write, out_host, out_guest)
}

/// Remove `.wh.*` whiteout entries in-place from a `getdents64` buffer.
unsafe fn strip_whiteouts_in_place(dirp: *mut u8, raw_n: usize) -> usize {
    let mut src = 0usize;
    let mut dst = 0usize;
    while src + 20 <= raw_n {
        let p = dirp.add(src);
        let reclen = u16::from_ne_bytes([*p.add(16), *p.add(17)]) as usize;
        if reclen < 20 || src + reclen > raw_n {
            break;
        }
        let name_max = reclen - 19;
        let name_ptr = p.add(19);
        let mut nlen = 0usize;
        while nlen < name_max && *name_ptr.add(nlen) != 0 {
            nlen += 1;
        }
        let name = core::slice::from_raw_parts(name_ptr, nlen);
        if !starts_with(name, b".wh.") {
            if dst != src {
                core::ptr::copy(p, dirp.add(dst), reclen);
            }
            dst += reclen;
        }
        src += reclen;
    }
    dst
}

/// OverlayFS-aware `getdents64`: hides `.wh.*` entries in `upper` and merges unshadowed
/// entries from the matching `lower` directory (skipping duplicates and whiteouts).
/// Fixes `glib-compile-schemas`, `update-desktop-database`, `gio-querymodules`, and any
/// directory scan when `upper` shadows a directory that also exists in `lower`.
unsafe fn do_getdents64(state: &mut ShimState, fd: i32, dirp: *mut u8, count: usize) -> isize {
    if !state.vfs.overlay_active || dirp.is_null() || count == 0 || fd < 0 {
        return sc3(SYS_GETDENTS64, fd as usize, dirp as usize, count);
    }

    let mut fd_host = [0u8; PATH_MAX_LEN];
    let hlen = readlink_proc_fd(fd, &mut fd_host[..PATH_MAX_LEN - 1]);
    if hlen <= 0 {
        return sc3(SYS_GETDENTS64, fd as usize, dirp as usize, count);
    }
    let hlen = hlen as usize;
    let upper_canon = &state.vfs.upper_canon[..state.vfs.upper_canon_len];
    let upper_host = &state.vfs.upper_host[..state.vfs.upper_host_len];
    let rel = if !upper_canon.is_empty()
        && crate::vfs::starts_with_component(&fd_host[..hlen], upper_canon)
    {
        &fd_host[upper_canon.len()..hlen]
    } else if !upper_host.is_empty()
        && crate::vfs::starts_with_component(&fd_host[..hlen], upper_host)
    {
        &fd_host[upper_host.len()..hlen]
    } else {
        return sc3(SYS_GETDENTS64, fd as usize, dirp as usize, count);
    };

    // Check whether an un-opaqued matching lower directory exists.
    let mut lower_path = [0u8; PATH_MAX_LEN];
    let mut has_lower_dir = false;
    if let Some(lp1) = copy_slice(&mut lower_path, 0, &state.vfs.lower_host[..state.vfs.lower_host_len]) {
        if let Some(lp2) = copy_slice(&mut lower_path, lp1, rel) {
            if lp2 < PATH_MAX_LEN {
                lower_path[lp2] = 0;
                let mut lst = Stat::default();
                if sc4(
                    SYS_NEWFSTATAT,
                    AT_FDCWD as usize,
                    lower_path.as_ptr() as usize,
                    &mut lst as *mut Stat as usize,
                    0,
                ) == 0
                    && (lst.st_mode & S_IFMT) == S_IFDIR
                {
                    let mut opq = [0u8; PATH_MAX_LEN];
                    let is_opaque = copy_slice(&mut opq, 0, &fd_host[..hlen])
                        .and_then(|p| copy_slice(&mut opq, p, b"/.wh..wh..opq"))
                        .map(|p| {
                            if p >= PATH_MAX_LEN {
                                false
                            } else {
                                opq[p] = 0;
                                let mut ost = Stat::default();
                                sc4(
                                    SYS_NEWFSTATAT,
                                    AT_FDCWD as usize,
                                    opq.as_ptr() as usize,
                                    &mut ost as *mut Stat as usize,
                                    AT_SYMLINK_NOFOLLOW,
                                ) == 0
                            }
                        })
                        .unwrap_or(false);
                    has_lower_dir = !is_opaque;
                }
            }
        }
    }

    if !has_lower_dir {
        loop {
            let raw_n = sc3(SYS_GETDENTS64, fd as usize, dirp as usize, count);
            if raw_n <= 0 {
                return raw_n;
            }
            let out_n = strip_whiteouts_in_place(dirp, raw_n as usize);
            if out_n > 0 {
                return out_n as isize;
            }
        }
    }

    let mut ust = Stat::default();
    if sc2(SYS_FSTAT, fd as usize, &mut ust as *mut Stat as usize) < 0 {
        return sc3(SYS_GETDENTS64, fd as usize, dirp as usize, count);
    }
    let cur_off = sc3(SYS_LSEEK, fd as usize, 0, SEEK_CUR);

    let mut slot_idx = MAX_DIR_MERGES;
    let mut i = 0usize;
    while i < MAX_DIR_MERGES {
        let s = &state.dir_merges[i];
        if s.active && s.fd == fd && s.dev == ust.st_dev && s.ino == ust.st_ino {
            slot_idx = i;
            break;
        }
        i += 1;
    }
    if slot_idx == MAX_DIR_MERGES {
        let mut free = MAX_DIR_MERGES;
        let mut j = 0usize;
        while j < MAX_DIR_MERGES {
            if !state.dir_merges[j].active {
                free = j;
                break;
            }
            j += 1;
        }
        slot_idx = if free < MAX_DIR_MERGES {
            free
        } else {
            let idx = state.next_dir_merge % MAX_DIR_MERGES;
            state.next_dir_merge = state.next_dir_merge.wrapping_add(1);
            idx
        };
        state.dir_merges[slot_idx] = DirMergeEntry {
            active: true,
            fd,
            dev: ust.st_dev,
            ino: ust.st_ino,
            in_lower: false,
            done: false,
            lower_off: 0,
        };
    } else if cur_off == 0 {
        state.dir_merges[slot_idx].in_lower = false;
        state.dir_merges[slot_idx].done = false;
        state.dir_merges[slot_idx].lower_off = 0;
    }

    // Phase 1: stream upper directory entries, hiding `.wh.*` markers.
    while !state.dir_merges[slot_idx].in_lower {
        let raw_n = sc3(SYS_GETDENTS64, fd as usize, dirp as usize, count);
        if raw_n < 0 {
            return raw_n;
        }
        if raw_n > 0 {
            let out_n = strip_whiteouts_in_place(dirp, raw_n as usize);
            if out_n > 0 {
                return out_n as isize;
            }
            continue;
        }
        state.dir_merges[slot_idx].in_lower = true;
        state.dir_merges[slot_idx].lower_off = 0;
    }

    if state.dir_merges[slot_idx].done {
        return 0;
    }

    // Phase 2: stream lower directory entries not shadowed by upper or `.wh.<name>`.
    let lower_fd = sc4(
        SYS_OPENAT,
        AT_FDCWD as usize,
        lower_path.as_ptr() as usize,
        O_RDONLY | O_DIRECTORY | O_CLOEXEC,
        0,
    );
    if lower_fd < 0 {
        state.dir_merges[slot_idx].done = true;
        return 0;
    }
    let mut saved_off = state.dir_merges[slot_idx].lower_off;
    if saved_off != 0 {
        let sk = sc3(SYS_LSEEK, lower_fd as usize, saved_off as usize, SEEK_SET);
        // ext4/f2fs directory cookies use all 64 bits (bit 63 may be set); only -4095..-1 are errnos.
        if sk < 0 && sk >= -4095 {
            let _ = sc1(SYS_CLOSE, lower_fd as usize);
            state.dir_merges[slot_idx].done = true;
            return 0;
        }
    }

    let mut tmp = [0u8; 8192];
    let mut out_pos = 0usize;
    loop {
        let raw_n = sc3(SYS_GETDENTS64, lower_fd as usize, tmp.as_mut_ptr() as usize, tmp.len());
        if raw_n < 0 {
            let _ = sc1(SYS_CLOSE, lower_fd as usize);
            state.dir_merges[slot_idx].lower_off = saved_off;
            return if out_pos > 0 { out_pos as isize } else { raw_n };
        }
        if raw_n == 0 {
            let _ = sc1(SYS_CLOSE, lower_fd as usize);
            state.dir_merges[slot_idx].done = true;
            state.dir_merges[slot_idx].lower_off = saved_off;
            return out_pos as isize;
        }
        let raw_len = raw_n as usize;
        let mut pos = 0usize;
        while pos + 20 <= raw_len {
            let reclen = u16::from_ne_bytes([tmp[pos + 16], tmp[pos + 17]]) as usize;
            if reclen < 20 || pos + reclen > raw_len {
                break;
            }
            let next_off = i64::from_ne_bytes([
                tmp[pos + 8], tmp[pos + 9], tmp[pos + 10], tmp[pos + 11],
                tmp[pos + 12], tmp[pos + 13], tmp[pos + 14], tmp[pos + 15],
            ]);
            let name_max = reclen - 19;
            let mut nlen = 0usize;
            while nlen < name_max && tmp[pos + 19 + nlen] != 0 {
                nlen += 1;
            }
            let name = &tmp[pos + 19..pos + 19 + nlen];

            let mut skip = nlen == 0
                || eq_bytes(name, b".")
                || eq_bytes(name, b"..")
                || starts_with(name, b".wh.");

            if !skip {
                let mut name_nul = [0u8; PATH_MAX_LEN];
                if copy_into_nul(&mut name_nul, name).is_ok() {
                    let mut tst = Stat::default();
                    if sc4(
                        SYS_NEWFSTATAT,
                        fd as usize,
                        name_nul.as_ptr() as usize,
                        &mut tst as *mut Stat as usize,
                        AT_SYMLINK_NOFOLLOW,
                    ) == 0
                    {
                        skip = true;
                    }
                }
            }
            if !skip {
                let mut wh_nul = [0u8; PATH_MAX_LEN];
                if let Some(p1) = copy_slice(&mut wh_nul, 0, b".wh.") {
                    if let Some(p2) = copy_slice(&mut wh_nul, p1, name) {
                        if p2 < PATH_MAX_LEN {
                            wh_nul[p2] = 0;
                            let mut wst = Stat::default();
                            if sc4(
                                SYS_NEWFSTATAT,
                                fd as usize,
                                wh_nul.as_ptr() as usize,
                                &mut wst as *mut Stat as usize,
                                AT_SYMLINK_NOFOLLOW,
                            ) == 0
                            {
                                skip = true;
                            }
                        }
                    }
                }
            }

            if skip {
                saved_off = next_off;
                pos += reclen;
                continue;
            }

            if out_pos + reclen > count {
                let _ = sc1(SYS_CLOSE, lower_fd as usize);
                state.dir_merges[slot_idx].lower_off = saved_off;
                return if out_pos == 0 { -EINVAL } else { out_pos as isize };
            }

            core::ptr::copy_nonoverlapping(tmp.as_ptr().add(pos), dirp.add(out_pos), reclen);
            out_pos += reclen;
            saved_off = next_off;
            pos += reclen;
        }

        if out_pos > 0 {
            let _ = sc1(SYS_CLOSE, lower_fd as usize);
            state.dir_merges[slot_idx].lower_off = saved_off;
            return out_pos as isize;
        }
    }
}

unsafe fn dispatch_syscall(nr: usize, a: [usize; 6], uctx: *mut u8) -> (isize, bool) {
    let state = state_mut();
    if let Some(rc) = dispatch_stub_syscall(
        &mut state.hostname,
        &state.vfs.run_dir_host[..state.vfs.run_dir_len],
        nr,
        a,
    ) {
        return (rc, false);
    }
    let mut h1 = [0u8; PATH_MAX_LEN];
    let mut g1 = [0u8; PATH_MAX_LEN];
    let mut h2 = [0u8; PATH_MAX_LEN];
    let mut g2 = [0u8; PATH_MAX_LEN];

    let ret: isize = match nr {
        SYS_OPENAT => do_openat(state, a[0] as i32, a[1] as *const u8, a[2], a[3]),
        SYS_OPENAT2 => {
            if a[2] == 0 {
                -EFAULT
            } else {
                let how = core::ptr::read_unaligned(a[2] as *const OpenHow);
                do_openat(
                    state,
                    a[0] as i32,
                    a[1] as *const u8,
                    how.flags as usize,
                    how.mode as usize,
                )
            }
        }
        SYS_FACCESSAT | SYS_FACCESSAT2 => {
            let flags = if nr == SYS_FACCESSAT2 { a[3] } else { 0 };
            let empty_path = (flags & AT_EMPTY_PATH) != 0 && a[1] != 0 && *(a[1] as *const u8) == 0;
            if empty_path {
                let rc = sc4(SYS_FACCESSAT2, a[0], a[1], a[2], flags);
                if (rc == -ENOSYS || rc == -EINVAL) && (a[0] as i32) >= 0 {
                    // Fallback for older Android kernels lacking faccessat2(AT_EMPTY_PATH).
                    let mut fdp = [0u8; 48];
                    if fmt_proc_self_fd(a[0] as i32, &mut fdp).is_some() {
                        sc3(SYS_FACCESSAT, AT_FDCWD as usize, fdp.as_ptr() as usize, a[2])
                    } else {
                        rc
                    }
                } else {
                    rc
                }
            } else {
                let follow = (flags & AT_SYMLINK_NOFOLLOW) == 0;
                match resolve_simple(state, a[0] as i32, a[1] as *const u8, follow, false, &mut h1, &mut g1) {
                    Ok((ResolvedKind::RelativeDirFd, _, _)) => {
                        if nr == SYS_FACCESSAT2 {
                            let rc = sc4(SYS_FACCESSAT2, a[0], h1.as_ptr() as usize, a[2], flags);
                            if rc == -ENOSYS { sc3(SYS_FACCESSAT, a[0], h1.as_ptr() as usize, a[2]) } else { rc }
                        } else {
                            sc3(SYS_FACCESSAT, a[0], h1.as_ptr() as usize, a[2])
                        }
                    }
                    Ok((ResolvedKind::HostPath, _, _)) => {
                        if nr == SYS_FACCESSAT2 {
                            let rc = sc4(SYS_FACCESSAT2, AT_FDCWD as usize, h1.as_ptr() as usize, a[2], flags);
                            if rc == -ENOSYS { sc3(SYS_FACCESSAT, AT_FDCWD as usize, h1.as_ptr() as usize, a[2]) } else { rc }
                        } else {
                            sc3(SYS_FACCESSAT, AT_FDCWD as usize, h1.as_ptr() as usize, a[2])
                        }
                    }
                    Ok((ResolvedKind::ProcSelfExe | ResolvedKind::ProcSelfCmdline | ResolvedKind::ProcSelfComm | ResolvedKind::ProcSelfMaps | ResolvedKind::ProcSelfAuxv | ResolvedKind::ProcMounts | ResolvedKind::ProcOverflowId | ResolvedKind::ProcHostname | ResolvedKind::ProcStatus(_) | ResolvedKind::ProcSysConst(_), _, _)) => 0,
                    Err(e) => e,
                }
            }
        }
        SYS_NEWFSTATAT => {
            let flags = a[3];
            if (flags & AT_EMPTY_PATH) != 0 {
                let rc = sc4(SYS_NEWFSTATAT, a[0], a[1], a[2], flags);
                if rc == 0 && a[2] != 0 {
                    patch_stat_fd(a[0] as i32, &mut *(a[2] as *mut Stat), state);
                }
                rc
            } else {
                let follow = (flags & AT_SYMLINK_NOFOLLOW) == 0;
                match resolve_simple(state, a[0] as i32, a[1] as *const u8, follow, false, &mut h1, &mut g1) {
                    Ok((ResolvedKind::RelativeDirFd, _, glen)) => {
                        let rc = sc4(SYS_NEWFSTATAT, a[0], h1.as_ptr() as usize, a[2], flags);
                        if rc == 0 && a[2] != 0 { patch_stat_path(&mut *(a[2] as *mut Stat), state, &g1[..glen]); }
                        rc
                    }
                    Ok((ResolvedKind::HostPath, _, glen)) => {
                        let rc = sc4(SYS_NEWFSTATAT, AT_FDCWD as usize, h1.as_ptr() as usize, a[2], flags);
                        if rc == 0 && a[2] != 0 {
                            let st_ref = &mut *(a[2] as *mut Stat);
                            patch_stat_path(st_ref, state, &g1[..glen]);
                            maybe_patch_shadow_lock_nlink(st_ref, &g1[..glen], &h1);
                        }
                        rc
                    }
                    Ok((ResolvedKind::ProcMounts | ResolvedKind::ProcOverflowId | ResolvedKind::ProcHostname | ResolvedKind::ProcStatus(_) | ResolvedKind::ProcSysConst(_) | ResolvedKind::ProcSelfCmdline | ResolvedKind::ProcSelfComm | ResolvedKind::ProcSelfMaps | ResolvedKind::ProcSelfAuxv, _, _)) => {
                        let mfd = match resolve_simple(state, a[0] as i32, a[1] as *const u8, follow, false, &mut h1, &mut g1) {
                            Ok((ResolvedKind::ProcSelfCmdline, _, _)) => open_synthetic_proc_cmdline(&state.vfs),
                            Ok((ResolvedKind::ProcSelfComm, _, _)) => open_synthetic_proc_comm(&state.vfs),
                            Ok((ResolvedKind::ProcSelfMaps, _, _)) => open_synthetic_proc_maps(&state.vfs),
                            Ok((ResolvedKind::ProcSelfAuxv, _, _)) => open_synthetic_proc_auxv(&state.vfs, state.loader.auxv_bytes()),
                            Ok((ResolvedKind::ProcOverflowId, _, _)) => open_synthetic_proc_overflow_id(&state.vfs),
                            Ok((ResolvedKind::ProcHostname, _, _)) => open_synthetic_proc_hostname(&state.vfs, &state.hostname.buf[..state.hostname.len]),
                            Ok((ResolvedKind::ProcStatus(pid), _, _)) => open_synthetic_proc_status(&state.vfs, pid, &state.creds, state.guest_no_new_privs),
                            Ok((ResolvedKind::ProcSysConst(id), _, _)) => open_synthetic_proc_sys_const(&state.vfs, id),
                            _ => open_synthetic_proc_mounts(&state.vfs),
                        };
                        if mfd < 0 { mfd } else {
                            let rc = sc2(SYS_FSTAT, mfd as usize, a[2]);
                            let _ = sc1(SYS_CLOSE, mfd as usize);
                            rc
                        }
                    }
                    Ok((ResolvedKind::ProcSelfExe, _, _)) => {
                        let rc = sc4(SYS_NEWFSTATAT, AT_FDCWD as usize, b"/proc/self/exe\0".as_ptr() as usize, a[2], flags);
                        if rc == 0 && a[2] != 0 {
                            patch_stat_inner(&mut *(a[2] as *mut Stat), state, (state.creds.euid, state.creds.egid));
                        }
                        rc
                    }
                    Err(e) => e,
                }
            }
        }
        SYS_FSTAT => {
            let rc = sc2(SYS_FSTAT, a[0], a[1]);
            if rc == 0 && a[1] != 0 {
                patch_stat_fd(a[0] as i32, &mut *(a[1] as *mut Stat), state);
            }
            rc
        }
        SYS_GETDENTS64 => do_getdents64(state, a[0] as i32, a[1] as *mut u8, a[2]),
        SYS_STATX => {
            let flags = a[2];
            let mut statx_glen: Option<usize> = None;
            let rc = if (flags & AT_EMPTY_PATH) != 0 {
                sc5(SYS_STATX, a[0], a[1], flags, a[3], a[4])
            } else {
                let follow = (flags & AT_SYMLINK_NOFOLLOW) == 0;
                match resolve_simple(state, a[0] as i32, a[1] as *const u8, follow, false, &mut h1, &mut g1) {
                    Ok((ResolvedKind::RelativeDirFd, _, glen)) => {
                        statx_glen = Some(glen);
                        sc5(SYS_STATX, a[0], h1.as_ptr() as usize, flags, a[3], a[4])
                    }
                    Ok((ResolvedKind::HostPath, _, glen)) => {
                        statx_glen = Some(glen);
                        sc5(SYS_STATX, AT_FDCWD as usize, h1.as_ptr() as usize, flags, a[3], a[4])
                    }
                    Ok((ResolvedKind::ProcSelfExe, _, _)) => sc5(SYS_STATX, AT_FDCWD as usize, b"/proc/self/exe\0".as_ptr() as usize, flags, a[3], a[4]),
                    Ok((ResolvedKind::ProcSelfCmdline | ResolvedKind::ProcSelfComm | ResolvedKind::ProcSelfMaps | ResolvedKind::ProcSelfAuxv | ResolvedKind::ProcMounts | ResolvedKind::ProcOverflowId | ResolvedKind::ProcHostname | ResolvedKind::ProcStatus(_) | ResolvedKind::ProcSysConst(_), _, _)) => sc5(SYS_STATX, AT_FDCWD as usize, b"/proc/mounts\0".as_ptr() as usize, flags, a[3], a[4]),
                    Err(e) => e,
                }
            };
            if rc == 0 {
                patch_statx(a[4], state, statx_glen.map(|n| &g1[..n]), a[0] as i32);
            }
            rc
        }
        SYS_READLINKAT => {
            let dirfd = a[0] as i32;
            let buf = a[2] as *mut u8;
            let bufsiz = a[3];
            let mut raw = [0u8; PATH_MAX_LEN];
            let raw_len = match copy_cstr(a[1] as *const u8, &mut raw) {
                Ok(n) => n,
                Err(e) => return (e, false),
            };
            let resolved = if raw_len == 0 && dirfd != AT_FDCWD {
                // Linux allows empty pathname in readlinkat(fd, "", ...) for O_PATH symlink fds.
                h1[0] = 0;
                Ok((ResolvedKind::RelativeDirFd, 0, 0))
            } else {
                state.vfs.resolve(dirfd, &raw[..raw_len], false, false, &mut h1, &mut g1)
            };
            match resolved {
                Ok((ResolvedKind::ProcSelfExe, _, _)) => {
                    let exe = state.vfs.exe();
                    let n = exe.len().min(bufsiz);
                    if !buf.is_null() && n > 0 {
                        core::ptr::copy_nonoverlapping(exe.as_ptr(), buf, n);
                    }
                    n as isize
                }
                Ok((ResolvedKind::RelativeDirFd, _, _)) => {
                    let mut tmp = [0u8; PATH_MAX_LEN];
                    let n = sc4(SYS_READLINKAT, dirfd as usize, h1.as_ptr() as usize, tmp.as_mut_ptr() as usize, tmp.len());
                    if n < 0 {
                        n
                    } else {
                        let raw_res = &tmp[..n as usize];
                        let res = if state.vfs.is_host_exe(raw_res) {
                            state.vfs.exe()
                        } else {
                            state.vfs.strip_host_prefix(raw_res)
                        };
                        let out_n = res.len().min(bufsiz);
                        if !buf.is_null() && out_n > 0 {
                            core::ptr::copy_nonoverlapping(res.as_ptr(), buf, out_n);
                        }
                        out_n as isize
                    }
                }
                Ok((ResolvedKind::HostPath, hlen, _)) => {
                    let mut tmp = [0u8; PATH_MAX_LEN];
                    let n = sc4(SYS_READLINKAT, AT_FDCWD as usize, h1.as_ptr() as usize, tmp.as_mut_ptr() as usize, tmp.len());
                    if n < 0 {
                        n
                    } else {
                        let raw_res = &tmp[..n as usize];
                        let res = if state.vfs.is_host_exe(raw_res) {
                            state.vfs.exe()
                        } else if starts_with(&h1[..hlen], b"/proc/") {
                            state.vfs.strip_host_prefix(raw_res)
                        } else {
                            raw_res
                        };
                        let out_n = res.len().min(bufsiz);
                        if !buf.is_null() && out_n > 0 {
                            core::ptr::copy_nonoverlapping(res.as_ptr(), buf, out_n);
                        }
                        out_n as isize
                    }
                }
                Ok((ResolvedKind::ProcMounts | ResolvedKind::ProcOverflowId | ResolvedKind::ProcHostname | ResolvedKind::ProcStatus(_) | ResolvedKind::ProcSysConst(_) | ResolvedKind::ProcSelfCmdline | ResolvedKind::ProcSelfComm | ResolvedKind::ProcSelfMaps | ResolvedKind::ProcSelfAuxv, _, _)) => -EINVAL,
                Err(e) => e,
            }
        }
        SYS_MKDIRAT => {
            match resolve_simple(state, a[0] as i32, a[1] as *const u8, false, true, &mut h1, &mut g1) {
                Ok((ResolvedKind::RelativeDirFd, _, _)) => sc3(SYS_MKDIRAT, a[0], h1.as_ptr() as usize, a[2]),
                Ok((ResolvedKind::HostPath, _, glen)) => {
                    let had_wh = if state.vfs.overlay_active {
                        let (parent, _) = crate::vfs::split_parent_base(&g1[..glen]);
                        let _ = state.vfs.ensure_upper_dir(parent);
                        let wh = state.vfs.is_whiteout_in_upper(&g1[..glen]);
                        state.vfs.clear_whiteout(&g1[..glen]);
                        wh
                    } else {
                        false
                    };
                    let rc = sc3(SYS_MKDIRAT, AT_FDCWD as usize, h1.as_ptr() as usize, a[2]);
                    if rc == 0 {
                        if had_wh {
                            let _ = state.vfs.create_opaque_marker(&g1[..glen]);
                        }
                        if let Some(set_hook) = state.set_hook {
                            let mut st = Stat::default();
                            if sc4(SYS_NEWFSTATAT, AT_FDCWD as usize, h1.as_ptr() as usize, &mut st as *mut Stat as usize, AT_SYMLINK_NOFOLLOW) == 0 {
                                // Overwrite any stale recycled-inode fakeroot entry with S_IFDIR.
                                set_hook(st.st_dev, st.st_ino, state.creds.euid, state.creds.egid, st.st_mode, 0, 0b0111);
                            }
                        }
                    }
                    rc
                }
                Ok(_) => -EEXIST,
                Err(e) => e,
            }
        }
        SYS_UNLINKAT => {
            match resolve_simple(state, a[0] as i32, a[1] as *const u8, false, true, &mut h1, &mut g1) {
                Ok((ResolvedKind::RelativeDirFd, _, _)) => sc3(SYS_UNLINKAT, a[0], h1.as_ptr() as usize, a[2]),
                Ok((ResolvedKind::HostPath, _, glen)) => {
                    let rc = sc3(SYS_UNLINKAT, AT_FDCWD as usize, h1.as_ptr() as usize, a[2]);
                    if state.vfs.overlay_active {
                        if (rc == 0 || rc == -ENOENT)
                            && state.vfs.exists_in_lower(&g1[..glen])
                            && !state.vfs.is_whiteout_in_upper(&g1[..glen])
                        {
                            // Hide lower entry via `.wh.<name>` without littering whiteouts
                            // for nonexistent upper temp files (e.g. dpkg tmp.i).
                            let _ = state.vfs.create_whiteout(&g1[..glen]);
                            0
                        } else {
                            rc
                        }
                    } else {
                        rc
                    }
                }
                Ok(_) => -EPERM,
                Err(e) => e,
            }
        }
        SYS_RENAMEAT | SYS_RENAMEAT2 => {
            let flags = if nr == SYS_RENAMEAT2 { a[4] } else { 0 };
            let r1 = resolve_simple(state, a[0] as i32, a[1] as *const u8, false, true, &mut h1, &mut g1);
            let r2 = resolve_simple(state, a[2] as i32, a[3] as *const u8, false, true, &mut h2, &mut g2);
            match (r1, r2) {
                (Ok((k1, _, gl1)), Ok((k2, _, gl2))) => {
                    let d1 = if k1 == ResolvedKind::RelativeDirFd { a[0] } else { AT_FDCWD as usize };
                    let d2 = if k2 == ResolvedKind::RelativeDirFd { a[2] } else { AT_FDCWD as usize };
                    if state.vfs.overlay_active && k2 == ResolvedKind::HostPath {
                        let (parent, _) = crate::vfs::split_parent_base(&g2[..gl2]);
                        let _ = state.vfs.ensure_upper_dir(parent);
                        state.vfs.clear_whiteout(&g2[..gl2]);
                    }
                    let rc = sc5(SYS_RENAMEAT2, d1, h1.as_ptr() as usize, d2, h2.as_ptr() as usize, flags);
                    if rc == 0 && state.vfs.overlay_active && k1 == ResolvedKind::HostPath && state.vfs.exists_in_lower(&g1[..gl1]) {
                        let _ = state.vfs.create_whiteout(&g1[..gl1]);
                    }
                    rc
                }
                (Err(e), _) | (_, Err(e)) => e,
            }
        }
        SYS_LINKAT => {
            let lflags = a[4];
            let r1 = if (lflags & AT_EMPTY_PATH) != 0 {
                h1[0] = 0;
                Ok((ResolvedKind::RelativeDirFd, 0, 0))
            } else {
                resolve_simple(state, a[0] as i32, a[1] as *const u8, (lflags & AT_SYMLINK_FOLLOW) != 0, false, &mut h1, &mut g1)
            };
            let r2 = resolve_simple(state, a[2] as i32, a[3] as *const u8, false, true, &mut h2, &mut g2);
            match (r1, r2) {
                (Ok((k1, _, _)), Ok((k2, _, gl2))) => {
                    let d1 = if k1 == ResolvedKind::RelativeDirFd { a[0] } else { AT_FDCWD as usize };
                    let d2 = if k2 == ResolvedKind::RelativeDirFd { a[2] } else { AT_FDCWD as usize };
                    if state.vfs.overlay_active && k2 == ResolvedKind::HostPath {
                        let (parent, _) = crate::vfs::split_parent_base(&g2[..gl2]);
                        let _ = state.vfs.ensure_upper_dir(parent);
                        state.vfs.clear_whiteout(&g2[..gl2]);
                    }
                    let rc = sc5(SYS_LINKAT, d1, h1.as_ptr() as usize, d2, h2.as_ptr() as usize, lflags);
                    // Android SELinux blocks hardlinks (`linkat`) with -EACCES/-EPERM; fall back
                    // to copying the file (or recreating symlink) so dpkg status-old & .deb hardlinks work.
                    if rc == -EACCES || rc == -EPERM || rc == -EXDEV {
                        link_copy_fallback(
                            d1 as i32,
                            &h1,
                            (lflags & AT_EMPTY_PATH) != 0,
                            (lflags & AT_SYMLINK_FOLLOW) != 0,
                            d2 as i32,
                            &h2,
                        )
                    } else {
                        rc
                    }
                }
                (Err(e), _) | (_, Err(e)) => e,
            }
        }
        SYS_SYMLINKAT => {
            // Keep symlink target verbatim (guest path); translate only linkpath.
            match resolve_simple(state, a[1] as i32, a[2] as *const u8, false, true, &mut h2, &mut g2) {
                Ok((ResolvedKind::RelativeDirFd, _, _)) => sc3(SYS_SYMLINKAT, a[0], a[1], h2.as_ptr() as usize),
                Ok((ResolvedKind::HostPath, _, gl2)) => {
                    if state.vfs.overlay_active {
                        let (parent, _) = crate::vfs::split_parent_base(&g2[..gl2]);
                        let _ = state.vfs.ensure_upper_dir(parent);
                        state.vfs.clear_whiteout(&g2[..gl2]);
                    }
                    sc3(SYS_SYMLINKAT, a[0], AT_FDCWD as usize, h2.as_ptr() as usize)
                }
                Ok(_) => -EPERM,
                Err(e) => e,
            }
        }
        SYS_MKNODAT => {
            // Unprivileged Android cannot create device nodes, but real FIFOs (S_IFIFO)
            // are permitted and required for blocking open/poll/EOF semantics (e.g.
            // gnome-session-leader-fifo). Fall back to fakeroot metadata only on -EPERM.
            match resolve_simple(state, a[0] as i32, a[1] as *const u8, false, true, &mut h1, &mut g1) {
                Ok((ResolvedKind::HostPath, _, gl1)) => {
                    if state.vfs.overlay_active {
                        let (parent, _) = crate::vfs::split_parent_base(&g1[..gl1]);
                        let _ = state.vfs.ensure_upper_dir(parent);
                        state.vfs.clear_whiteout(&g1[..gl1]);
                    }
                    let ftype = (a[2] as u32) & S_IFMT;
                    let fifo_rc = if ftype == S_IFIFO {
                        sc4(SYS_MKNODAT, AT_FDCWD as usize, h1.as_ptr() as usize, a[2] & ((S_IFMT as usize) | 0o0777), 0)
                    } else {
                        -EPERM
                    };
                    if fifo_rc == 0 {
                        if let Some(set_hook) = state.set_hook {
                            let mut st = Stat::default();
                            if sc4(SYS_NEWFSTATAT, AT_FDCWD as usize, h1.as_ptr() as usize, &mut st as *mut Stat as usize, AT_SYMLINK_NOFOLLOW) == 0 {
                                set_hook(st.st_dev, st.st_ino, state.creds.euid, state.creds.egid, (st.st_mode & S_IFMT) | (a[2] as u32 & 0o7777), 0, 0b0111);
                            }
                        }
                        0
                    } else if fifo_rc != -EPERM {
                        fifo_rc
                    } else {
                        let fd = sc4(SYS_OPENAT, AT_FDCWD as usize, h1.as_ptr() as usize, O_CREAT | O_EXCL | O_WRONLY | O_CLOEXEC, 0o600);
                        if fd >= 0 {
                            if let Some(set_hook) = state.set_hook {
                                let mut st = Stat::default();
                                if sc2(SYS_FSTAT, fd as usize, &mut st as *mut Stat as usize) == 0 {
                                    set_hook(st.st_dev, st.st_ino, state.creds.euid, state.creds.egid, a[2] as u32, a[3] as u64, 0b1111);
                                }
                            }
                            let _ = sc1(SYS_CLOSE, fd as usize);
                            0
                        } else {
                            fd
                        }
                    }
                }
                Ok(_) => -EPERM,
                Err(e) => e,
            }
        }
        SYS_FCHMOD => {
            let safe_mode = a[1] & 0o0777;
            if let Some(set_hook) = state.set_hook {
                let mut st = Stat::default();
                if sc2(SYS_FSTAT, a[0], &mut st as *mut Stat as usize) == 0 {
                    set_hook(st.st_dev, st.st_ino, 0, 0, (st.st_mode & S_IFMT) | (a[1] as u32 & 0o7777), 0, 0b0100);
                }
            }
            sc2(SYS_FCHMOD, a[0], safe_mode)
        }
        SYS_CLOSE_RANGE => do_close_range(state, a[0] as u32, a[1] as u32, a[2] as u32),
        SYS_FCHMODAT => do_fchmodat(state, a[0], a[1] as *const u8, a[2], a[3], &mut h1, &mut g1),
        SYS_FCHMODAT2 => {
            let flags = a[3];
            let safe_mode = a[2] & 0o0777;
            if (flags & !(AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH)) != 0 {
                return (-EINVAL, false);
            }
            let empty_path =
                (flags & AT_EMPTY_PATH) != 0 && a[1] != 0 && *(a[1] as *const u8) == 0;
            if empty_path {
                let mut rc = sc4(SYS_FCHMODAT2, a[0], a[1], safe_mode, flags);
                if rc == -ENOSYS {
                    rc = sc2(SYS_FCHMOD, a[0], safe_mode);
                }
                if rc == 0 {
                    if let Some(set_hook) = state.set_hook {
                        let mut st = Stat::default();
                        if sc2(SYS_FSTAT, a[0], &mut st as *mut Stat as usize) == 0 {
                            set_hook(
                                st.st_dev,
                                st.st_ino,
                                0,
                                0,
                                (st.st_mode & S_IFMT) | (a[2] as u32 & 0o7777),
                                0,
                                0b0100,
                            );
                        }
                    }
                }
                rc
            } else if flags == 0 {
                do_fchmodat(state, a[0], a[1] as *const u8, a[2], 0, &mut h1, &mut g1)
            } else {
                let nofollow = (flags & AT_SYMLINK_NOFOLLOW) != 0;
                let stat_flags = if nofollow { AT_SYMLINK_NOFOLLOW } else { 0 };
                match resolve_simple(state, a[0] as i32, a[1] as *const u8, !nofollow, true, &mut h1, &mut g1) {
                    Ok((ResolvedKind::HostPath, _, glen)) => {
                        let mut st = Stat::default();
                        let mut stat_rc = sc4(
                            SYS_NEWFSTATAT,
                            AT_FDCWD as usize,
                            h1.as_ptr() as usize,
                            &mut st as *mut Stat as usize,
                            stat_flags,
                        );
                        if stat_rc == -ENOENT && state.vfs.overlay_active {
                            if nofollow {
                                let mut lst = Stat::default();
                                if let Ok((ResolvedKind::HostPath, _, _)) =
                                    resolve_simple(state, a[0] as i32, a[1] as *const u8, false, false, &mut h2, &mut g2)
                                {
                                    if sc4(
                                        SYS_NEWFSTATAT,
                                        AT_FDCWD as usize,
                                        h2.as_ptr() as usize,
                                        &mut lst as *mut Stat as usize,
                                        AT_SYMLINK_NOFOLLOW,
                                    ) == 0
                                        && (lst.st_mode & S_IFMT) == S_IFLNK
                                    {
                                        return (-EOPNOTSUPP, false);
                                    }
                                }
                            }
                            if let Err(e) = state.vfs.copy_up_if_needed(&g1[..glen]) {
                                return (e, false);
                            }
                            stat_rc = sc4(
                                SYS_NEWFSTATAT,
                                AT_FDCWD as usize,
                                h1.as_ptr() as usize,
                                &mut st as *mut Stat as usize,
                                stat_flags,
                            );
                        }
                        if nofollow {
                            if stat_rc < 0 {
                                return (stat_rc, false);
                            }
                            if (st.st_mode & S_IFMT) == S_IFLNK {
                                return (-EOPNOTSUPP, false);
                            }
                        }
                        let mut rc = sc4(SYS_FCHMODAT2, AT_FDCWD as usize, h1.as_ptr() as usize, safe_mode, stat_flags);
                        if rc == -ENOSYS {
                            if nofollow {
                                return (-EOPNOTSUPP, false);
                            }
                            rc = sc3(SYS_FCHMODAT, AT_FDCWD as usize, h1.as_ptr() as usize, safe_mode);
                        }
                        if rc == 0 && stat_rc == 0 {
                            if let Some(set_hook) = state.set_hook {
                                set_hook(
                                    st.st_dev,
                                    st.st_ino,
                                    0,
                                    0,
                                    (st.st_mode & S_IFMT) | (a[2] as u32 & 0o7777),
                                    0,
                                    0b0100,
                                );
                            }
                        }
                        rc
                    }
                    Ok((ResolvedKind::RelativeDirFd, _, _)) => {
                        if nofollow {
                            let mut st = Stat::default();
                            let stat_rc = sc4(
                                SYS_NEWFSTATAT,
                                a[0],
                                h1.as_ptr() as usize,
                                &mut st as *mut Stat as usize,
                                AT_SYMLINK_NOFOLLOW,
                            );
                            if stat_rc < 0 {
                                return (stat_rc, false);
                            }
                            if (st.st_mode & S_IFMT) == S_IFLNK {
                                return (-EOPNOTSUPP, false);
                            }
                        }
                        let rc = sc4(SYS_FCHMODAT2, a[0], h1.as_ptr() as usize, safe_mode, stat_flags);
                        if rc == -ENOSYS {
                            if nofollow {
                                -EOPNOTSUPP
                            } else {
                                sc3(SYS_FCHMODAT, a[0], h1.as_ptr() as usize, safe_mode)
                            }
                        } else {
                            rc
                        }
                    }
                    Ok(_) => 0,
                    Err(e) => e,
                }
            }
        }
        SYS_FCHOWN => {
            if let Some(set_hook) = state.set_hook {
                let mut st = Stat::default();
                if sc2(SYS_FSTAT, a[0], &mut st as *mut Stat as usize) == 0 {
                    let mut mask = 0u32;
                    if a[1] as i32 != -1 { mask |= 0b0001; }
                    if a[2] as i32 != -1 { mask |= 0b0010; }
                    set_hook(st.st_dev, st.st_ino, a[1] as u32, a[2] as u32, 0, 0, mask);
                }
            }
            0
        }
        SYS_FCHOWNAT => {
            let empty_path =
                (a[4] & AT_EMPTY_PATH) != 0 && a[1] != 0 && *(a[1] as *const u8) == 0;
            if empty_path {
                // Match systemd's fchmod_and_chown_with_fallback() which calls
                // fchownat(o_path_fd, "", uid, gid, AT_EMPTY_PATH) in cg_set_access().
                if let Some(set_hook) = state.set_hook {
                    let mut st = Stat::default();
                    if sc2(SYS_FSTAT, a[0], &mut st as *mut Stat as usize) == 0 {
                        let mut mask = 0u32;
                        if a[2] as i32 != -1 { mask |= 0b0001; }
                        if a[3] as i32 != -1 { mask |= 0b0010; }
                        set_hook(st.st_dev, st.st_ino, a[2] as u32, a[3] as u32, 0, 0, mask);
                    }
                }
                0
            } else {
                match resolve_simple(state, a[0] as i32, a[1] as *const u8, (a[4] & AT_SYMLINK_NOFOLLOW) == 0, false, &mut h1, &mut g1) {
                    Ok((ResolvedKind::HostPath, _, glen)) => {
                        let mut host_ptr = h1.as_ptr();
                        if state.vfs.overlay_active {
                            if let Err(e) = state.vfs.copy_up_if_needed(&g1[..glen]) {
                                return (e, false);
                            }
                            if let Ok((ResolvedKind::HostPath, _, _)) =
                                state.vfs.resolve(AT_FDCWD, &g1[..glen], false, true, &mut h2, &mut g2)
                            {
                                host_ptr = h2.as_ptr();
                            }
                        }
                        if let Some(set_hook) = state.set_hook {
                            let mut st = Stat::default();
                            if sc4(SYS_NEWFSTATAT, AT_FDCWD as usize, host_ptr as usize, &mut st as *mut Stat as usize, a[4]) == 0 {
                                let mut mask = 0u32;
                                if a[2] as i32 != -1 { mask |= 0b0001; }
                                if a[3] as i32 != -1 { mask |= 0b0010; }
                                set_hook(st.st_dev, st.st_ino, a[2] as u32, a[3] as u32, 0, 0, mask);
                            }
                        }
                        0
                    }
                    Ok(_) => 0,
                    Err(e) => e,
                }
            }
        }
        SYS_UTIMENSAT => {
            if a[1] == 0 {
                sc4(SYS_UTIMENSAT, a[0], 0, a[2], a[3])
            } else {
                match resolve_simple(state, a[0] as i32, a[1] as *const u8, (a[3] & AT_SYMLINK_NOFOLLOW) == 0, true, &mut h1, &mut g1) {
                    Ok((ResolvedKind::RelativeDirFd, _, _)) => sc4(SYS_UTIMENSAT, a[0], h1.as_ptr() as usize, a[2], a[3]),
                    Ok((ResolvedKind::HostPath, _, glen)) => {
                        if state.vfs.overlay_active {
                            if let Err(e) = state.vfs.copy_up_if_needed(&g1[..glen]) {
                                return (e, false);
                            }
                        }
                        sc4(SYS_UTIMENSAT, AT_FDCWD as usize, h1.as_ptr() as usize, a[2], a[3])
                    }
                    Ok(_) => 0,
                    Err(e) => e,
                }
            }
        }
        SYS_TRUNCATE => {
            match resolve_simple(state, AT_FDCWD, a[0] as *const u8, true, true, &mut h1, &mut g1) {
                Ok((ResolvedKind::HostPath, _, glen)) => {
                    if state.vfs.overlay_active {
                        let _ = state.vfs.copy_up_if_needed(&g1[..glen]);
                    }
                    sc2(SYS_TRUNCATE, h1.as_ptr() as usize, a[1])
                }
                Ok(_) => -EPERM,
                Err(e) => e,
            }
        }
        SYS_STATFS => {
            match resolve_simple(state, AT_FDCWD, a[0] as *const u8, true, false, &mut h1, &mut g1) {
                Ok((ResolvedKind::HostPath, _, _)) => sc2(SYS_STATFS, h1.as_ptr() as usize, a[1]),
                Ok(_) => sc2(SYS_STATFS, state.vfs.rootfs_host.as_ptr() as usize, a[1]),
                Err(e) => e,
            }
        }
        SYS_FSTATFS => {
            let rc = sc2(SYS_FSTATFS, a[0], a[1]);
            // Android 15 SELinux denies fstatfs(pidfd) with -EACCES, causing systemd/pam_systemd
            // to abort session registration (PAM_SYSTEM_ERR) instead of falling back to no pidfs.
            if rc == -EACCES && (a[0] as i32) >= 0 {
                let mut dtarget = [0u8; 64];
                let dn = readlink_proc_fd(a[0] as i32, &mut dtarget);
                if dn > 0 && starts_with(&dtarget[..dn as usize], b"anon_inode:[pidfd]") {
                    return (-EOPNOTSUPP, false);
                }
            }
            rc
        }
        SYS_CHDIR => {
            match resolve_simple(state, AT_FDCWD, a[0] as *const u8, true, false, &mut h1, &mut g1) {
                Ok((ResolvedKind::HostPath, _, glen)) => {
                    let rc = sc1(SYS_CHDIR, h1.as_ptr() as usize);
                    if rc == 0 {
                        let _ = state.vfs.set_cwd(&g1[..glen]);
                    }
                    rc
                }
                Ok(_) => -ENOTDIR,
                Err(e) => e,
            }
        }
        SYS_FCHDIR => {
            let rc = sc1(SYS_FCHDIR, a[0]);
            if rc == 0 {
                let mut host_cwd = [0u8; PATH_MAX_LEN];
                let n = sc2(SYS_GETCWD, host_cwd.as_mut_ptr() as usize, host_cwd.len());
                if n > 1 {
                    let stripped = state.vfs.strip_host_prefix(&host_cwd[..(n as usize - 1)]);
                    let _ = state.vfs.set_cwd(stripped);
                }
            }
            rc
        }
        SYS_GETCWD => {
            let buf = a[0] as *mut u8;
            let size = a[1];
            let cwd = state.vfs.cwd();
            if size < cwd.len() + 1 {
                -ERANGE
            } else if buf.is_null() {
                -EFAULT
            } else {
                core::ptr::copy_nonoverlapping(cwd.as_ptr(), buf, cwd.len());
                *buf.add(cwd.len()) = 0;
                (cwd.len() + 1) as isize
            }
        }
        SYS_CHROOT | SYS_MOUNT | SYS_UMOUNT2 => 0,
        SYS_PIVOT_ROOT => {
            let rc = sc2(SYS_PIVOT_ROOT, a[0], a[1]);
            log_sandbox_call(state, b"pivot_root", a[0], a[1], rc);
            rc
        }
        SYS_UNSHARE => {
            let rc = sc1(SYS_UNSHARE, a[0]);
            log_sandbox_call(state, b"unshare", a[0], 0, rc);
            rc
        }
        SYS_SETNS => {
            let rc = sc2(SYS_SETNS, a[0], a[1]);
            log_sandbox_call(state, b"setns", a[0], a[1], rc);
            rc
        }
        SYS_SECCOMP => {
            let rc = sc3(SYS_SECCOMP, a[0], a[1], a[2]);
            log_sandbox_call(state, b"seccomp", a[0], a[1], rc);
            rc
        }

        // Virtual credentials
        SYS_GETUID => state.creds.ruid as isize,
        SYS_GETEUID => state.creds.euid as isize,
        SYS_GETGID => state.creds.rgid as isize,
        SYS_GETEGID => state.creds.egid as isize,
        SYS_GETRESUID => {
            if a[0] != 0 { *(a[0] as *mut u32) = state.creds.ruid; }
            if a[1] != 0 { *(a[1] as *mut u32) = state.creds.euid; }
            if a[2] != 0 { *(a[2] as *mut u32) = state.creds.suid; }
            0
        }
        SYS_GETRESGID => {
            if a[0] != 0 { *(a[0] as *mut u32) = state.creds.rgid; }
            if a[1] != 0 { *(a[1] as *mut u32) = state.creds.egid; }
            if a[2] != 0 { *(a[2] as *mut u32) = state.creds.sgid; }
            0
        }
        SYS_SETUID => {
            let rc = state.creds.setresuid(a[0] as u32, a[0] as u32, a[0] as u32);
            if rc == 0 { publish_self_cred(state); }
            rc
        }
        SYS_SETGID => {
            let rc = state.creds.setresgid(a[0] as u32, a[0] as u32, a[0] as u32);
            if rc == 0 { publish_self_cred(state); }
            rc
        }
        SYS_SETREUID => {
            let rc = state.creds.setresuid(a[0] as u32, a[1] as u32, u32::MAX);
            if rc == 0 { publish_self_cred(state); }
            rc
        }
        SYS_SETREGID => {
            let rc = state.creds.setresgid(a[0] as u32, a[1] as u32, u32::MAX);
            if rc == 0 { publish_self_cred(state); }
            rc
        }
        SYS_SETRESUID => {
            let rc = state.creds.setresuid(a[0] as u32, a[1] as u32, a[2] as u32);
            if rc == 0 { publish_self_cred(state); }
            rc
        }
        SYS_SETRESGID => {
            let rc = state.creds.setresgid(a[0] as u32, a[1] as u32, a[2] as u32);
            if rc == 0 { publish_self_cred(state); }
            rc
        }
        SYS_GETGROUPS => {
            let size = a[0];
            if size == 0 {
                state.creds.group_count as isize
            } else if size < state.creds.group_count {
                -EINVAL
            } else {
                let dst = a[1] as *mut u32;
                if dst.is_null() {
                    -EFAULT
                } else {
                    let mut i = 0;
                    while i < state.creds.group_count {
                        *dst.add(i) = state.creds.groups[i];
                        i += 1;
                    }
                    state.creds.group_count as isize
                }
            }
        }
        SYS_SETGROUPS => {
            let size = a[0];
            if size > state.creds.groups.len() {
                -EINVAL
            } else {
                let src = a[1] as *const u32;
                let mut i = 0;
                while i < size && !src.is_null() {
                    state.creds.groups[i] = *src.add(i);
                    i += 1;
                }
                state.creds.group_count = size;
                0
            }
        }
        SYS_CAPGET => {
            const LINUX_CAPABILITY_VERSION_1: u32 = 0x1998_0330;
            const LINUX_CAPABILITY_VERSION_2: u32 = 0x2007_1026;
            const LINUX_CAPABILITY_VERSION_3: u32 = 0x2008_0522;
            if a[0] == 0 {
                -EFAULT
            } else {
                let hdr_ptr = a[0] as *mut u32;
                let version = core::ptr::read_unaligned(hdr_ptr);
                let count = match version {
                    LINUX_CAPABILITY_VERSION_1 => 1usize,
                    LINUX_CAPABILITY_VERSION_2 | LINUX_CAPABILITY_VERSION_3 => 2usize,
                    _ => {
                        core::ptr::write_unaligned(hdr_ptr, LINUX_CAPABILITY_VERSION_3);
                        return (-EINVAL, false);
                    }
                };
                if a[1] != 0 {
                    let cap = if state.creds.euid == 0 { 0xFFFF_FFFF } else { 0 };
                    let data = CapUserData { effective: cap, permitted: cap, inheritable: 0 };
                    let dst = a[1] as *mut CapUserData;
                    core::ptr::write_unaligned(dst, data);
                    if count == 2 {
                        core::ptr::write_unaligned(dst.add(1), data);
                    }
                }
                0
            }
        }
        SYS_UNAME => {
            let rc = sc1(SYS_UNAME, a[0]);
            if rc == 0 && a[0] != 0 {
                // struct utsname.nodename lives at offset 65..130 (65 bytes, NUL-terminated).
                let node = (a[0] as *mut u8).add(65);
                let mut i = 0usize;
                let hlen = state.hostname.len.min(64);
                while i < hlen {
                    *node.add(i) = state.hostname.buf[i];
                    i += 1;
                }
                while i < 65 {
                    *node.add(i) = 0;
                    i += 1;
                }
            }
            rc
        }
        SYS_CAPSET => 0,

        // Sockets: dummy uevent socket + Unix path rewrite + non-root bind port < 1024 remap
        SYS_SOCKET => {
            if a[0] == AF_NETLINK as usize && a[2] == NETLINK_KOBJECT_UEVENT as usize {
                // Android SELinux denies NETLINK_KOBJECT_UEVENT with EACCES, which aborts
                // systemd-logind; return an idle AF_UNIX SOCK_DGRAM socket (no hotplug events).
                const SOCK_DGRAM: usize = 2;
                const SOCK_NONBLOCK: usize = 0x800;
                const SOCK_CLOEXEC: usize = 0x80000;
                let extra = a[1] & (SOCK_NONBLOCK | SOCK_CLOEXEC);
                sc3(SYS_SOCKET, AF_UNIX as usize, SOCK_DGRAM | extra, 0)
            } else {
                sc3(SYS_SOCKET, a[0], a[1], a[2])
            }
        }
        SYS_BIND => {
            let mut sbuf = [0u8; 128];
            if let Some(slen) = maybe_rewrite_unix_sockaddr(&state.vfs, a[1] as *const u8, a[2], &mut sbuf) {
                sc3(SYS_BIND, a[0], sbuf.as_ptr() as usize, slen)
            } else if maybe_remap_bind_port(a[1] as *const u8, a[2], &mut sbuf) {
                sc3(SYS_BIND, a[0], sbuf.as_ptr() as usize, a[2])
            } else {
                sc3(SYS_BIND, a[0], a[1], a[2])
            }
        }
        SYS_CONNECT => {
            let mut sbuf = [0u8; 128];
            if let Some(slen) = maybe_rewrite_unix_sockaddr(&state.vfs, a[1] as *const u8, a[2], &mut sbuf) {
                sc3(SYS_CONNECT, a[0], sbuf.as_ptr() as usize, slen)
            } else {
                sc3(SYS_CONNECT, a[0], a[1], a[2])
            }
        }
        SYS_GETSOCKOPT => {
            let rc = sc5(SYS_GETSOCKOPT, a[0], a[1], a[2], a[3], a[4]);
            if rc == 0 && a[1] == SOL_SOCKET && a[2] == SO_PEERCRED && a[3] != 0 && a[4] != 0 {
                let optlen = core::ptr::read_unaligned(a[4] as *const u32);
                if optlen >= 12 {
                    patch_ucred_recv(a[3] as *mut u8, state);
                }
            }
            rc
        }
        SYS_SENDTO => {
            let mut sbuf = [0u8; 128];
            if a[4] != 0 && a[5] >= 3 {
                if let Some(slen) = maybe_rewrite_unix_sockaddr(&state.vfs, a[4] as *const u8, a[5], &mut sbuf) {
                    sc6(SYS_SENDTO, a[0], a[1], a[2], a[3], sbuf.as_ptr() as usize, slen)
                } else {
                    sc6(SYS_SENDTO, a[0], a[1], a[2], a[3], a[4], a[5])
                }
            } else {
                sc6(SYS_SENDTO, a[0], a[1], a[2], a[3], a[4], a[5])
            }
        }
        SYS_SENDMSG => {
            if a[1] == 0 {
                sc3(SYS_SENDMSG, a[0], a[1], a[2])
            } else {
                do_sendmsg_creds(a[0], a[1] as *const u8, a[2], &state.vfs)
            }
        }
        SYS_RECVMSG => {
            let rc = sc3(SYS_RECVMSG, a[0], a[1], a[2]);
            if rc >= 0 && a[1] != 0 {
                patch_recvmsg_creds(a[1] as *const u8, state);
            }
            rc
        }
        // Return -ENOSYS so glibc/callers fall back to sendmsg/recvmsg, which are
        // trapped above to rewrite AF_UNIX paths and SCM_CREDENTIALS ucreds.
        SYS_SENDMMSG | SYS_RECVMMSG => -ENOSYS,

        // SysV IPC fallback (memfd-backed)
        SYS_SHMGET => state.sysv.shmget(a[0] as i32, a[1], a[2]),
        SYS_SHMAT => state.sysv.shmat(a[0] as i32, a[1], a[2]),
        SYS_SHMDT => state.sysv.shmdt(a[0]),
        SYS_SHMCTL => state.sysv.shmctl(a[0] as i32, a[1], a[2]),

        // Protect shim-core's SIGSYS handler and 512 KiB sigaltstack from guest overrides.
        SYS_SIGALTSTACK => {
            if a[1] != 0 {
                let old_ss = StackT {
                    ss_sp: state.alt_stack_addr as *mut u8,
                    ss_flags: 0,
                    _pad: 0,
                    ss_size: SIGALTSTACK_SIZE,
                };
                core::ptr::write_unaligned(a[1] as *mut StackT, old_ss);
            }
            0
        }
        SYS_RT_SIGACTION => {
            if a[0] == SIGSYS {
                // Keep shim-core's SIGSYS handler permanently installed.
                0
            } else {
                sc4(SYS_RT_SIGACTION, a[0], a[1], a[2], a[3])
            }
        }
        SYS_RT_SIGPROCMASK => {
            // Must update uctx->uc_sigmask (offset 40 on aarch64) instead of only calling the
            // kernel syscall, because rt_sigreturn overwrites current->blocked from uc_sigmask.
            // Also keep SIGKILL, SIGSTOP, and SIGSYS unblocked so shim-core never turns fatal.
            const SIG_BLOCK: usize = 0;
            const SIG_UNBLOCK: usize = 1;
            const SIG_SETMASK: usize = 2;
            const UNBLOCKABLE_MASK: u64 =
                (1u64 << (9 - 1)) | (1u64 << (19 - 1)) | (1u64 << (SIGSYS - 1));
            if a[3] != 8 {
                -EINVAL
            } else {
                let sigmask_ptr = uctx.add(UCONTEXT_OFF_SIGMASK) as *mut u64;
                let cur = core::ptr::read_unaligned(sigmask_ptr);
                let next = if a[1] != 0 {
                    let req = core::ptr::read_unaligned(a[1] as *const u64);
                    let raw_next = match a[0] {
                        SIG_BLOCK => cur | req,
                        SIG_UNBLOCK => cur & !req,
                        SIG_SETMASK => req,
                        _ => return (-EINVAL, false),
                    };
                    Some(raw_next & !UNBLOCKABLE_MASK)
                } else {
                    None
                };
                if a[2] != 0 {
                    core::ptr::write_unaligned(a[2] as *mut u64, cur);
                }
                if let Some(m) = next {
                    core::ptr::write_unaligned(sigmask_ptr, m);
                }
                0
            }
        }

        SYS_SETRLIMIT => {
            let resource = a[0];
            let new_ptr = a[1] as *const u64;
            if !new_ptr.is_null() && (resource == RLIMIT_AS || resource == RLIMIT_DATA) {
                let cur = core::ptr::read_unaligned(new_ptr);
                if cur < u64::MAX {
                    // Userland execve retains parent mappings (e.g. gnome-shell libraries/JS heap),
                    // so finite RLIMIT_AS/RLIMIT_DATA caps set in pre_exec (e.g. glycin) would fail
                    // execve("/usr/bin/bwrap") mmap() with -ENOMEM.
                    state.sandbox_child = true;
                    log_sandbox_call(state, b"rlimit_skip", resource, cur as usize, 0);
                    return (0, false);
                }
            }
            sc2(SYS_SETRLIMIT, a[0], a[1])
        }
        SYS_PRLIMIT64 => {
            let resource = a[1];
            let new_ptr = a[2] as *const u64;
            let old_ptr = a[3];
            if !new_ptr.is_null() && (resource == RLIMIT_AS || resource == RLIMIT_DATA) {
                let cur = core::ptr::read_unaligned(new_ptr);
                if cur < u64::MAX {
                    let old_rc = if old_ptr != 0 {
                        sc4(SYS_PRLIMIT64, a[0], resource, 0, old_ptr)
                    } else {
                        0
                    };
                    state.sandbox_child = true;
                    log_sandbox_call(state, b"prlimit_skip", resource, cur as usize, old_rc);
                    return (old_rc, false);
                }
            }
            sc4(SYS_PRLIMIT64, a[0], a[1], a[2], a[3])
        }
        SYS_IOCTL => {
            let req = a[1] & 0xFFFF_FFFF;
            if req == TCGETS2 {
                if a[2] == 0 {
                    -EFAULT
                } else {
                    let mut kbuf = [0u8; 36];
                    let rc = sc3(SYS_IOCTL, a[0], TCGETS, kbuf.as_mut_ptr() as usize);
                    if rc == 0 {
                        let dst = a[2] as *mut u8;
                        core::ptr::copy_nonoverlapping(kbuf.as_ptr(), dst, 36);
                        let c_cflag = u32::from_le_bytes([kbuf[8], kbuf[9], kbuf[10], kbuf[11]]);
                        let speed = decode_cbaud(c_cflag);
                        core::ptr::write_unaligned(dst.add(36) as *mut u32, speed);
                        core::ptr::write_unaligned(dst.add(40) as *mut u32, speed);
                    }
                    rc
                }
            } else if req == TCSETS2 || req == TCSETSW2 || req == TCSETSF2 {
                if a[2] == 0 {
                    -EFAULT
                } else {
                    let legacy = match req {
                        TCSETS2 => TCSETS,
                        TCSETSW2 => TCSETSW,
                        _ => TCSETSF,
                    };
                    let mut kbuf = [0u8; 36];
                    core::ptr::copy_nonoverlapping(a[2] as *const u8, kbuf.as_mut_ptr(), 36);
                    let rc = sc3(SYS_IOCTL, a[0], legacy, kbuf.as_ptr() as usize);
                    if legacy == TCSETSF && rc == -EACCES {
                        // Older Android SELinux policies deny TCSETSF; fall back to TCSETS.
                        sc3(SYS_IOCTL, a[0], TCSETS, kbuf.as_ptr() as usize)
                    } else {
                        rc
                    }
                }
            } else {
                sc3(SYS_IOCTL, a[0], a[1], a[2])
            }
        }
        SYS_PRCTL => {
            if a[0] == PR_SET_NO_NEW_PRIVS {
                if a[1] != 1 || a[2] != 0 || a[3] != 0 || a[4] != 0 {
                    -EINVAL
                } else {
                    state.guest_no_new_privs = true;
                    0
                }
            } else if a[0] == PR_GET_NO_NEW_PRIVS {
                if a[1] != 0 || a[2] != 0 || a[3] != 0 || a[4] != 0 {
                    -EINVAL
                } else {
                    state.guest_no_new_privs as isize
                }
            } else if a[0] == PR_GET_AUXV {
                // Linux 6.4+ prctl(PR_GET_AUXV, addr, size, 0, 0): return guest saved_auxv so
                // uutils/coreutils (via rustix) never sees host AT_EXECFN -> liblinuxshim.so.
                if a[3] != 0 || a[4] != 0 {
                    -EINVAL
                } else {
                    let auxv = state.loader.auxv_bytes();
                    if auxv.is_empty() {
                        sc5(SYS_PRCTL, a[0], a[1], a[2], a[3], a[4])
                    } else {
                        let dst = a[1] as *mut u8;
                        let copy_n = auxv.len().min(a[2]);
                        if !dst.is_null() && copy_n > 0 {
                            core::ptr::copy_nonoverlapping(auxv.as_ptr(), dst, copy_n);
                        }
                        auxv.len() as isize
                    }
                }
            } else if a[0] == PR_GET_NAME && a[1] != 0 && state.vfs.comm_len > 0 {
                let dst = a[1] as *mut u8;
                let n = state.vfs.comm_len.min(15);
                core::ptr::copy_nonoverlapping(state.vfs.comm_guest.as_ptr(), dst, n);
                *dst.add(n) = 0;
                0
            } else {
                let rc = sc5(SYS_PRCTL, a[0], a[1], a[2], a[3], a[4]);
                if state.sandbox_child && rc < 0 {
                    log_sandbox_call(state, b"prctl_err", a[0], a[1], rc);
                }
                rc
            }
        }
        SYS_EXIT_GROUP => {
            if state.trace_syscalls {
                log_syscall_to_file(state, SYS_EXIT_GROUP, a[0] as isize, None);
            }
            if state.sandbox_child {
                log_sandbox_call(state, b"exit_group", a[0], 0, 0);
            }
            sc1(SYS_EXIT_GROUP, a[0])
        }

        // Process creation & execution
        SYS_CLONE => {
            let flags = a[0];
            let child_stack = a[1];
            let is_newns = (flags & CLONE_NEW_MASK) != 0;
            if (flags & CLONE_THREAD) == 0 {
                // Force every non-CLONE_THREAD clone/fork/vfork/posix_spawn into an isolated
                // COW fork (CLONE_VM cleared) so parent/child never share SIGSYS_LOCK or SHIM
                // state, and re-init the child's COW lock copy + creds + sigaltstack cleanly.
                // Pass child_stack=0 to the kernel so the child finishes rt_sigreturn on its COW
                // stack copy, then switch ucontext SP to child_stack (when non-zero) for
                // glibc __clone(fn, child_stack, ...).
                let safe_flags = flags & !(CLONE_VM | CLONE_VFORK);
                let rc = sc5(SYS_CLONE, safe_flags, 0, a[2], a[3], a[4]);
                if is_newns && rc != 0 {
                    log_sandbox_call(state, b"clone_new", flags, child_stack, rc);
                }
                if rc == 0 {
                    let ctid = sc0(SYS_GETTID) as i32;
                    SIGSYS_LOCK.reset_in_fork_child(if ctid > 0 { ctid } else { 1 });
                    publish_self_cred(state);
                    // Worker threads created via pthread_create bypass SIGSYS (CLONE_THREAD)
                    // and therefore inherit no sigaltstack. Without one, a subsequent SYS_EXECVE
                    // trap executes do_execve (>64 KiB frame) on posix_spawn's ~32 KiB child_stack
                    // and segfaults before the target ELF loads.
                    ensure_child_sigaltstack(state, uctx);
                    if child_stack != 0 {
                        core::ptr::write_unaligned(
                            uctx.add(UCONTEXT_OFF_SP) as *mut u64,
                            child_stack as u64,
                        );
                    }
                } else if rc > 0 {
                    crate::fakeroot_bridge::set_shared_pid_cred(
                        rc as u32,
                        state.creds.euid,
                        state.creds.egid,
                    );
                }
                rc
            } else {
                let rc = sc5(SYS_CLONE, flags, child_stack, a[2], a[3], a[4]);
                if is_newns && rc != 0 {
                    log_sandbox_call(state, b"clone_new", flags, child_stack, rc);
                }
                rc
            }
        }
        SYS_EXECVE => {
            let rc = do_execve(
                state,
                AT_FDCWD,
                a[0] as *const u8,
                a[1] as *const *const u8,
                a[2] as *const *const u8,
                uctx,
            );
            return (rc, rc == 0);
        }
        SYS_EXECVEAT => {
            let rc = do_execve(
                state,
                a[0] as i32,
                a[1] as *const u8,
                a[2] as *const *const u8,
                a[3] as *const *const u8,
                uctx,
            );
            return (rc, rc == 0);
        }

        // Unknown trapped syscall (most commonly trapped by Android Zygote's seccomp filter,
        // e.g. set_robust_list=99, rseq=293, io_uring_setup=425, sem*/msg*, fanotify_*):
        // handle glibc startup syscalls cleanly and return -ENOSYS for blocked kernel APIs.
        other => sc6(other, a[0], a[1], a[2], a[3], a[4], a[5]),
    };

    (ret, false)
}

extern "C" fn sigsys_handler(_sig: i32, info: *mut u8, uctx: *mut u8) {
    if info.is_null() || uctx.is_null() {
        return;
    }
    unsafe {
        let nr = core::ptr::read_unaligned(info.add(SIGINFO_OFF_SYSCALL) as *const i32) as usize;
        let call_addr = core::ptr::read_unaligned(info.add(SIGINFO_OFF_CALL_ADDR) as *const usize);

        // Anti-recursion guard: if Android Zygote's seccomp filter trapped our OWN
        // whitelisted `raw_host_syscall_svc` instruction, NEVER recurse into dispatch_syscall.
        if call_addr as u64 == whitelisted_ip() {
            let ret: isize = if nr == SYS_SET_ROBUST_LIST { 0 } else { -ENOSYS };
            core::ptr::write_unaligned(uctx.add(UCONTEXT_OFF_REGS) as *mut u64, ret as u64);
            return;
        }

        let self_tid = sc0(SYS_GETTID) as i32;
        let lock_tid = if self_tid > 0 { self_tid } else { 1 };
        SIGSYS_LOCK.acquire(lock_tid);

        let st = state_mut();
        if st.trace_syscalls || st.trace_boot_remaining > 0 {
            if st.trace_boot_remaining > 0 {
                st.trace_boot_remaining -= 1;
            }
            let mut nbuf = [0u8; 20];
            log_stderr(b"[sys nr=");
            log_stderr(fmt_u64(nr as u64, &mut nbuf));
            log_stderr(b"]\n");
        }
        let args = [
            core::ptr::read_unaligned(uctx.add(UCONTEXT_OFF_REGS) as *const u64) as usize,
            core::ptr::read_unaligned(uctx.add(UCONTEXT_OFF_REGS + 8) as *const u64) as usize,
            core::ptr::read_unaligned(uctx.add(UCONTEXT_OFF_REGS + 16) as *const u64) as usize,
            core::ptr::read_unaligned(uctx.add(UCONTEXT_OFF_REGS + 24) as *const u64) as usize,
            core::ptr::read_unaligned(uctx.add(UCONTEXT_OFF_REGS + 32) as *const u64) as usize,
            core::ptr::read_unaligned(uctx.add(UCONTEXT_OFF_REGS + 40) as *const u64) as usize,
        ];
        let (ret, replaced_image) = dispatch_syscall(nr, args, uctx);
        if st.trace_syscalls && nr != SYS_OPENAT && (ret < 0 || nr == SYS_EXIT_GROUP || nr == SYS_REBOOT) {
            if nr == SYS_PRCTL {
                log_sandbox_call(st, b"prctl_err", args[0], args[1], ret);
            } else {
                log_syscall_to_file(st, nr, ret, None);
            }
        }
        SIGSYS_LOCK.release();
        if !replaced_image {
            core::ptr::write_unaligned(uctx.add(UCONTEXT_OFF_REGS) as *mut u64, ret as u64);
        }
    }
}
