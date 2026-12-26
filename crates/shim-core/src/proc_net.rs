//! Virtual credentials, `/proc/mounts` synthesis, `/proc/*/fd/*` prefix stripping,
//! Android DNS sync, non-root `bind()` port `< 1024` remapping, and SysV IPC fallback.

use crate::abi::*;
use crate::syscall::*;
use crate::vfs::VfsState;
use core::sync::atomic::{AtomicU64, Ordering};

static SYNTHETIC_SEQ: AtomicU64 = AtomicU64::new(1);

/// Unlinked read-only backing file pair for synthetic `/proc/*` files.
/// Android 15 SELinux blocks reopening `memfd` via `/proc/self/fd/<fd>`, and `memfd_create()`
/// always yields `O_RDWR`, causing Chromium to trap (`SIGTRAP`, Error code: 5) when asserting
/// `(fcntl(fd, F_GETFL) & O_ACCMODE) == O_RDONLY` on `/proc/self/status`.
/// Opening a unique `run_dir` file `O_RDONLY`, unlinking it immediately, writing via `wr_fd`,
/// and returning `rd_fd` gives authentic kernel `O_RDONLY` + `pread`/`lseek` with zero leaks.
struct SyntheticFile {
    wr_fd: i32,
    rd_fd: i32,
    is_memfd: bool,
}

impl SyntheticFile {
    fn open(run_dir: &[u8], name_nul: &[u8]) -> Result<Self, isize> {
        if !run_dir.is_empty() && run_dir.len() + 48 < PATH_MAX_LEN {
            let pid = unsafe { sc0(SYS_GETPID) } as u64;
            let tid = unsafe { sc0(SYS_GETTID) } as u64;
            let mut pbuf = [0u8; 20];
            let mut tbuf = [0u8; 20];
            let mut sbuf = [0u8; 20];
            let mut path = [0u8; PATH_MAX_LEN];
            let mut attempt = 0u32;
            while attempt < 8 {
                let seq = SYNTHETIC_SEQ.fetch_add(1, Ordering::Relaxed);
                let Some(_end) = copy_slice(&mut path, 0, run_dir)
                    .and_then(|p| copy_slice(&mut path, p, b"/.syn-"))
                    .and_then(|p| copy_slice(&mut path, p, fmt_u64(pid, &mut pbuf)))
                    .and_then(|p| copy_slice(&mut path, p, b"-"))
                    .and_then(|p| copy_slice(&mut path, p, fmt_u64(tid, &mut tbuf)))
                    .and_then(|p| copy_slice(&mut path, p, b"-"))
                    .and_then(|p| copy_slice(&mut path, p, fmt_u64(seq, &mut sbuf)))
                    .and_then(|p| copy_slice(&mut path, p, b"\0"))
                else {
                    break;
                };
                let wr = unsafe {
                    sc4(
                        SYS_OPENAT,
                        AT_FDCWD as usize,
                        path.as_ptr() as usize,
                        O_CREAT | O_EXCL | O_WRONLY | O_CLOEXEC,
                        0o600,
                    )
                };
                if wr == -EEXIST {
                    attempt += 1;
                    continue;
                }
                if wr < 0 {
                    break;
                }
                let rd = unsafe {
                    sc4(
                        SYS_OPENAT,
                        AT_FDCWD as usize,
                        path.as_ptr() as usize,
                        O_RDONLY | O_CLOEXEC,
                        0,
                    )
                };
                unsafe {
                    let _ = sc3(SYS_UNLINKAT, AT_FDCWD as usize, path.as_ptr() as usize, 0);
                }
                if rd >= 0 {
                    return Ok(Self {
                        wr_fd: wr as i32,
                        rd_fd: rd as i32,
                        is_memfd: false,
                    });
                }
                unsafe { let _ = sc1(SYS_CLOSE, wr as usize); }
                break;
            }
        }
        let fd = unsafe {
            sc2(
                SYS_MEMFD_CREATE,
                name_nul.as_ptr() as usize,
                MFD_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(fd);
        }
        Ok(Self {
            wr_fd: fd as i32,
            rd_fd: fd as i32,
            is_memfd: true,
        })
    }

    fn write_all(&self, data: &[u8]) {
        write_all_fd(self.wr_fd, data);
    }

    fn finish(self) -> isize {
        if self.is_memfd {
            let _ = unsafe { sc3(SYS_LSEEK, self.wr_fd as usize, 0, SEEK_SET) };
        } else {
            let _ = unsafe { sc1(SYS_CLOSE, self.wr_fd as usize) };
        }
        self.rd_fd as isize
    }
}

pub const DEFAULT_UID: u32 = 1000;
pub const DEFAULT_GID: u32 = 1000;
pub const LOW_PORT_OFFSET: u16 = 10000;
const MAX_GROUPS: usize = 32;
const MAX_SHM_SLOTS: usize = 32;

/// Virtual process credential state (`uid=1000` default for GNOME, `uid=0` via `--root` / `sudo`).
pub struct CredState {
    pub ruid: u32,
    pub euid: u32,
    pub suid: u32,
    pub rgid: u32,
    pub egid: u32,
    pub sgid: u32,
    pub groups: [u32; MAX_GROUPS],
    pub group_count: usize,
}

impl CredState {
    pub const fn new_user() -> Self {
        let mut groups = [0u32; MAX_GROUPS];
        groups[0] = DEFAULT_GID;
        Self {
            ruid: DEFAULT_UID,
            euid: DEFAULT_UID,
            suid: DEFAULT_UID,
            rgid: DEFAULT_GID,
            egid: DEFAULT_GID,
            sgid: DEFAULT_GID,
            groups,
            group_count: 1,
        }
    }

    pub const fn new_root() -> Self {
        Self {
            ruid: 0,
            euid: 0,
            suid: 0,
            rgid: 0,
            egid: 0,
            sgid: 0,
            groups: [0u32; MAX_GROUPS],
            group_count: 1,
        }
    }

    pub fn set_root(&mut self, root: bool) {
        if root {
            *self = Self::new_root();
        } else {
            *self = Self::new_user();
        }
    }

    pub fn set_ids(&mut self, uid: u32, gid: u32) {
        self.ruid = uid;
        self.euid = uid;
        self.suid = uid;
        self.rgid = gid;
        self.egid = gid;
        self.sgid = gid;
        self.groups = [0u32; MAX_GROUPS];
        self.groups[0] = gid;
        self.group_count = 1;
    }

    pub fn setresuid(&mut self, r: u32, e: u32, s: u32) -> isize {
        if r != u32::MAX {
            self.ruid = r;
        }
        if e != u32::MAX {
            self.euid = e;
        }
        if s != u32::MAX {
            self.suid = s;
        }
        0
    }

    pub fn setresgid(&mut self, r: u32, e: u32, s: u32) -> isize {
        if r != u32::MAX {
            self.rgid = r;
        }
        if e != u32::MAX {
            self.egid = e;
        }
        if s != u32::MAX {
            self.sgid = s;
        }
        0
    }
}

/// Optional `memfd`-backed SysV SHM fallback slot table (needed on Android 15 where
/// Zygote seccomp kills `shmget`/`shmat`/`shmdt`/`shmctl` with `SIGSYS`).
#[derive(Clone, Copy)]
struct ShmSlot {
    in_use: bool,
    key: i32,
    shmid: i32,
    fd: i32,
    size: usize,
    addr: usize,
    rmid_pending: bool,
}

const EMPTY_SHM: ShmSlot = ShmSlot {
    in_use: false,
    key: 0,
    shmid: 0,
    fd: -1,
    size: 0,
    addr: 0,
    rmid_pending: false,
};

pub struct SysvFallback {
    slots: [ShmSlot; MAX_SHM_SLOTS],
    next_id: i32,
}

impl SysvFallback {
    pub const fn new() -> Self {
        Self {
            slots: [EMPTY_SHM; MAX_SHM_SLOTS],
            next_id: 1,
        }
    }

    pub fn shmget(&mut self, key: i32, size: usize, flags: usize) -> isize {
        if key != IPC_PRIVATE {
            let mut i = 0;
            while i < MAX_SHM_SLOTS {
                let s = &self.slots[i];
                if s.in_use && s.key == key {
                    if (flags & IPC_CREAT) != 0 && (flags & IPC_EXCL) != 0 {
                        return -EEXIST;
                    }
                    return s.shmid as isize;
                }
                i += 1;
            }
            if (flags & IPC_CREAT) == 0 {
                return -ENOENT;
            }
        }
        let aligned = (size.saturating_add(4095)) & !4095usize;
        if aligned == 0 {
            return -EINVAL;
        }
        let mut free_idx = None;
        let mut i = 0;
        while i < MAX_SHM_SLOTS {
            if !self.slots[i].in_use {
                free_idx = Some(i);
                break;
            }
            i += 1;
        }
        let idx = match free_idx {
            Some(i) => i,
            None => return -ENOMEM,
        };
        let fd = unsafe {
            sc2(
                SYS_MEMFD_CREATE,
                b"droidlinux-sysv\0".as_ptr() as usize,
                MFD_CLOEXEC,
            )
        };
        if fd < 0 {
            return fd;
        }
        let ft = unsafe { sc2(SYS_FTRUNCATE, fd as usize, aligned) };
        if ft < 0 {
            unsafe { let _ = sc1(SYS_CLOSE, fd as usize); }
            return ft;
        }
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        self.slots[idx] = ShmSlot {
            in_use: true,
            key,
            shmid: id,
            fd: fd as i32,
            size: aligned,
            addr: 0,
            rmid_pending: false,
        };
        id as isize
    }

    pub fn shmat(&mut self, shmid: i32, shmaddr: usize, _flags: usize) -> isize {
        let mut i = 0;
        while i < MAX_SHM_SLOTS {
            if self.slots[i].in_use && self.slots[i].shmid == shmid {
                let s = &mut self.slots[i];
                let mut mflags = MAP_SHARED;
                if shmaddr != 0 {
                    mflags |= MAP_FIXED;
                }
                let mapped = unsafe {
                    sc6(
                        SYS_MMAP,
                        shmaddr,
                        s.size,
                        PROT_READ | PROT_WRITE,
                        mflags,
                        s.fd as usize,
                        0,
                    )
                };
                if mapped >= 0 {
                    s.addr = mapped as usize;
                }
                return mapped;
            }
            i += 1;
        }
        -EINVAL
    }

    pub fn shmdt(&mut self, addr: usize) -> isize {
        let mut i = 0;
        while i < MAX_SHM_SLOTS {
            if self.slots[i].in_use && self.slots[i].addr == addr && addr != 0 {
                let s = &mut self.slots[i];
                let rc = unsafe { sc2(SYS_MUNMAP, addr, s.size) };
                s.addr = 0;
                if s.rmid_pending {
                    unsafe { let _ = sc1(SYS_CLOSE, s.fd as usize); }
                    *s = EMPTY_SHM;
                }
                return rc;
            }
            i += 1;
        }
        -EINVAL
    }

    pub fn shmctl(&mut self, shmid: i32, cmd: usize, _buf: usize) -> isize {
        let mut i = 0;
        while i < MAX_SHM_SLOTS {
            if self.slots[i].in_use && self.slots[i].shmid == shmid {
                let s = &mut self.slots[i];
                if cmd == IPC_RMID {
                    if s.addr == 0 {
                        unsafe { let _ = sc1(SYS_CLOSE, s.fd as usize); }
                        *s = EMPTY_SHM;
                    } else {
                        s.rmid_pending = true;
                    }
                    return 0;
                }
                return 0;
            }
            i += 1;
        }
        -EINVAL
    }
}

/// Create a synthetic `/proc/mounts` read-only fd backed by real `statfs` check on rootfs.
pub fn open_synthetic_proc_mounts(vfs: &VfsState) -> isize {
    let mut sfs = StatFs::default();
    let _ = unsafe {
        sc2(
            SYS_STATFS,
            vfs.rootfs_host.as_ptr() as usize,
            &mut sfs as *mut StatFs as usize,
        )
    };

    const HEAD: &[u8] = b"\
rootfs / ext4 rw,relatime 0 0\n\
proc /proc proc rw,nosuid,nodev,noexec,relatime 0 0\n\
sysfs /sys sysfs ro,nosuid,nodev,noexec,relatime 0 0\n\
tmpfs /dev/shm tmpfs rw,nosuid,nodev,mode=1777 0 0\n\
tmpfs /run/user/";
    const TAIL: &[u8] = b"\n\
tmpfs /run/android-bridge tmpfs rw,nosuid,nodev,mode=0700 0 0\n";
    let mut line = [0u8; 512];
    let mut ubuf = [0u8; 20];
    let mut gbuf = [0u8; 20];
    let uid_s = fmt_u64(vfs.xdg_uid as u64, &mut ubuf);
    let gid_s = fmt_u64(vfs.xdg_gid as u64, &mut gbuf);
    let mut pos = 0usize;
    macro_rules! push {
        ($b:expr) => {
            if let Some(np) = copy_slice(&mut line, pos, $b) {
                pos = np;
            }
        };
    }
    push!(HEAD);
    push!(uid_s);
    push!(b" tmpfs rw,nosuid,nodev,mode=0700,uid=");
    push!(uid_s);
    push!(b",gid=");
    push!(gid_s);
    push!(b" 0 0");
    push!(TAIL);
    if vfs.pid1_mode {
        push!(b"tmpfs /run tmpfs rw,nosuid,nodev,mode=0755 0 0\n");
        push!(b"cgroup2 /sys/fs/cgroup cgroup2 rw,nosuid,nodev,noexec,relatime,nsdelegate 0 0\n");
    }

    open_synthetic_bytes(&vfs.run_dir_host[..vfs.run_dir_len], b"proc-mounts\0", &line[..pos])
}

/// Create a synthetic `/proc/sys/kernel/overflowuid` or `overflowgid` read-only fd returning
/// Linux's default `65534` (`nobody`/`nogroup`) so tools like `bwrap` do not fail with `-EACCES`.
pub fn open_synthetic_proc_overflow_id(vfs: &VfsState) -> isize {
    open_synthetic_bytes(&vfs.run_dir_host[..vfs.run_dir_len], b"proc-overflow-id\0", b"65534\n")
}

/// Create a synthetic read-only file backed by arbitrary bytes (positioned at offset 0).
pub fn open_synthetic_bytes(run_dir: &[u8], name_nul: &[u8], content: &[u8]) -> isize {
    let sf = match SyntheticFile::open(run_dir, name_nul) {
        Ok(sf) => sf,
        Err(e) => return e,
    };
    if !content.is_empty() {
        sf.write_all(content);
    }
    sf.finish()
}

/// Create a synthetic `/proc/sys/kernel/hostname` read-only fd.
pub fn open_synthetic_proc_hostname(vfs: &VfsState, hostname: &[u8]) -> isize {
    let mut buf = [0u8; 66];
    let n = hostname.len().min(64);
    buf[..n].copy_from_slice(&hostname[..n]);
    buf[n] = b'\n';
    open_synthetic_bytes(&vfs.run_dir_host[..vfs.run_dir_len], b"proc-hostname\0", &buf[..n + 1])
}

/// Create a synthetic `/proc/sys/*` constant read-only fd for values Android SELinux denies.
pub fn open_synthetic_proc_sys_const(vfs: &VfsState, id: u8) -> isize {
    let rd = &vfs.run_dir_host[..vfs.run_dir_len];
    match id {
        0 => open_synthetic_bytes(rd, b"proc-cap-last\0", b"40\n"),
        1 => open_synthetic_bytes(rd, b"proc-ngroups\0", b"65536\n"),
        2 => open_synthetic_bytes(rd, b"proc-pid-max\0", b"4194304\n"),
        3 => open_synthetic_bytes(rd, b"proc-threads-max\0", b"131072\n"),
        4 => open_synthetic_bytes(rd, b"proc-nr-open\0", b"1048576\n"),
        5 => {
            // Read real kernel release string via SYS_uname (struct utsname release offset = 130).
            let mut uts = [0u8; 390];
            if unsafe { sc1(SYS_UNAME, uts.as_mut_ptr() as usize) } == 0 {
                let rel = &uts[130..195];
                let len = rel.iter().position(|&b| b == 0).unwrap_or(rel.len());
                let mut out = [0u8; 66];
                out[..len].copy_from_slice(&rel[..len]);
                out[len] = b'\n';
                open_synthetic_bytes(rd, b"proc-osrelease\0", &out[..len + 1])
            } else {
                open_synthetic_bytes(rd, b"proc-osrelease\0", b"6.6.0-droidlinux\n")
            }
        }
        6 => open_synthetic_proc_stat(rd),
        7 => open_synthetic_proc_uptime(rd),
        8 => open_synthetic_bytes(rd, b"proc-loadavg\0", b"0.10 0.10 0.10 1/1 1\n"),
        9 => open_synthetic_proc_version(rd),
        10 => open_synthetic_bytes(
            rd,
            b"proc-filesystems\0",
            b"nodev\ttmpfs\nnodev\tproc\nnodev\tsysfs\nnodev\tdevpts\n\text4\n\tf2fs\n",
        ),
        11 => open_synthetic_bytes(
            rd,
            b"proc-swaps\0",
            b"Filename\t\t\t\tType\t\tSize\t\tUsed\t\tPriority\n",
        ),
        12 => open_synthetic_bytes(
            rd,
            b"proc-net-dev\0",
            b"Inter-|   Receive                                                |  Transmit\n \
face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed\n    \
lo:       0       0    0    0    0     0          0         0        0       0    0    0    0     0       0          0\n",
        ),
        13 => open_synthetic_bytes(rd, b"proc-diskstats\0", b""),
        14 => open_synthetic_bytes(
            rd,
            b"proc-vmstat\0",
            b"nr_free_pages 0\npswpin 0\npswpout 0\npgfault 0\npgmajfault 0\n",
        ),
        15 => open_synthetic_bytes(rd, b"proc-pci-devices\0", b""),
        _ => -ENOENT,
    }
}

/// Count CPUs from `/proc/cpuinfo` (readable on Android) without heap allocation.
fn count_cpuinfo_cores() -> usize {
    let fd = unsafe {
        sc4(
            SYS_OPENAT,
            AT_FDCWD as usize,
            b"/proc/cpuinfo\0".as_ptr() as usize,
            O_RDONLY | O_CLOEXEC,
            0,
        )
    };
    if fd < 0 {
        return 1;
    }
    let mut count = 0usize;
    let mut buf = [0u8; 512];
    let mut line_start = true;
    let mut matched = 0usize;
    const NEEDLE: &[u8] = b"processor";
    loop {
        let n = unsafe { sc3(SYS_READ, fd as usize, buf.as_mut_ptr() as usize, buf.len()) };
        if n <= 0 {
            break;
        }
        for &b in &buf[..n as usize] {
            if b == b'\n' {
                line_start = true;
                matched = 0;
            } else if line_start {
                if matched < NEEDLE.len() {
                    if b == NEEDLE[matched] {
                        matched += 1;
                    } else {
                        line_start = false;
                        matched = 0;
                    }
                } else if b == b':' || b == b'\t' || b == b' ' {
                    count += 1;
                    line_start = false;
                    matched = 0;
                } else {
                    line_start = false;
                    matched = 0;
                }
            }
        }
    }
    unsafe { let _ = sc1(SYS_CLOSE, fd as usize); }
    count.clamp(1, 16)
}

/// Synthetic `/proc/stat` for `libgtop2` (GNOME Settings -> System -> About crashes with
/// `SIGABRT` when Android 15 SELinux denies `/proc/stat` with `EACCES`).
fn open_synthetic_proc_stat(run_dir: &[u8]) -> isize {
    let cores = count_cpuinfo_cores();
    let mut out = [0u8; 1024];
    let mut pos = 0usize;
    let header = b"cpu  0 0 0 0 0 0 0 0 0 0\n";
    if let Some(p) = copy_slice(&mut out, pos, header) { pos = p; }
    let mut nbuf = [0u8; 20];
    let mut i = 0usize;
    while i < cores {
        let idx = fmt_u64(i as u64, &mut nbuf);
        if let Some(p) = copy_slice(&mut out, pos, b"cpu")
            .and_then(|p| copy_slice(&mut out, p, idx))
            .and_then(|p| copy_slice(&mut out, p, b" 0 0 0 0 0 0 0 0 0 0\n"))
        {
            pos = p;
        }
        i += 1;
    }
    let footer = b"intr 0\nctxt 0\nbtime 1700000000\nprocesses 1\nprocs_running 1\nprocs_blocked 0\nsoftirq 0 0 0 0 0 0 0 0 0 0 0\n";
    if let Some(p) = copy_slice(&mut out, pos, footer) { pos = p; }
    open_synthetic_bytes(run_dir, b"proc-stat\0", &out[..pos])
}

/// Synthetic `/proc/uptime` backed by `CLOCK_BOOTTIME` (readable unprivileged on Android).
fn open_synthetic_proc_uptime(run_dir: &[u8]) -> isize {
    #[repr(C)]
    struct Timespec { tv_sec: i64, tv_nsec: i64 }
    let mut ts = Timespec { tv_sec: 1, tv_nsec: 0 };
    let _ = unsafe { sc2(SYS_CLOCK_GETTIME, CLOCK_BOOTTIME, &mut ts as *mut Timespec as usize) };
    let secs = if ts.tv_sec >= 0 { ts.tv_sec as u64 } else { 1 };
    let centis = ((ts.tv_nsec.clamp(0, 999_999_999)) / 10_000_000) as u64;
    let mut sbuf = [0u8; 20];
    let mut cbuf = [0u8; 20];
    let ss = fmt_u64(secs, &mut sbuf);
    let cs = fmt_u64(centis, &mut cbuf);
    let mut out = [0u8; 64];
    let mut pos = 0usize;
    if let Some(p) = copy_slice(&mut out, pos, ss)
        .and_then(|p| copy_slice(&mut out, p, b"."))
        .and_then(|p| if centis < 10 { copy_slice(&mut out, p, b"0") } else { Some(p) })
        .and_then(|p| copy_slice(&mut out, p, cs))
        .and_then(|p| copy_slice(&mut out, p, b" "))
        .and_then(|p| copy_slice(&mut out, p, ss))
        .and_then(|p| copy_slice(&mut out, p, b".00\n"))
    {
        pos = p;
    }
    open_synthetic_bytes(run_dir, b"proc-uptime\0", &out[..pos])
}

/// Synthetic `/proc/version` derived from `uname().release`.
fn open_synthetic_proc_version(run_dir: &[u8]) -> isize {
    let mut uts = [0u8; 390];
    let mut rel_buf = [0u8; 65];
    let rel_len = if unsafe { sc1(SYS_UNAME, uts.as_mut_ptr() as usize) } == 0 {
        let rel = &uts[130..195];
        let len = rel.iter().position(|&b| b == 0).unwrap_or(rel.len());
        rel_buf[..len].copy_from_slice(&rel[..len]);
        len
    } else {
        rel_buf[..16].copy_from_slice(b"6.6.0-droidlinux");
        16
    };
    let mut out = [0u8; 160];
    let mut pos = 0usize;
    if let Some(p) = copy_slice(&mut out, pos, b"Linux version ")
        .and_then(|p| copy_slice(&mut out, p, &rel_buf[..rel_len]))
        .and_then(|p| copy_slice(&mut out, p, b" (droidlinux@android) #1 SMP PREEMPT\n"))
    {
        pos = p;
    }
    open_synthetic_bytes(run_dir, b"proc-version\0", &out[..pos])
}

/// Create a synthetic `/proc/self/status` or `/proc/<pid>/status` read-only fd rewriting
/// `Uid:`, `Gid:`, and `NoNewPrivs:` so `polkitd`, `accounts-daemon`, and `sudo` see
/// authentic guest credentials instead of the Android app UID.
pub fn open_synthetic_proc_status(
    vfs: &VfsState,
    target_pid: u32,
    self_creds: &CredState,
    guest_no_new_privs: bool,
    pid1_mode: bool,
) -> isize {
    let self_pid = unsafe { sc0(SYS_GETPID) } as u32;
    let is_self = target_pid == 0 || target_pid == self_pid;
    let mut path = [0u8; 48];
    let mut pnb = [0u8; 20];
    let plen = if target_pid == 0 {
        copy_slice(&mut path, 0, b"/proc/self/status\0").unwrap_or(0)
    } else {
        copy_slice(&mut path, 0, b"/proc/")
            .and_then(|p| copy_slice(&mut path, p, fmt_u64(target_pid as u64, &mut pnb)))
            .and_then(|p| copy_slice(&mut path, p, b"/status\0"))
            .unwrap_or(0)
    };
    if plen == 0 {
        return -ENOENT;
    }
    let src_fd = unsafe { sc4(SYS_OPENAT, AT_FDCWD as usize, path.as_ptr() as usize, O_RDONLY | O_CLOEXEC, 0) };
    if src_fd < 0 {
        return src_fd;
    }
    let mut raw = [0u8; 4096];
    let mut rlen = 0usize;
    while rlen < raw.len() {
        let n = unsafe { sc3(SYS_READ, src_fd as usize, raw.as_mut_ptr().add(rlen) as usize, raw.len() - rlen) };
        if n <= 0 {
            break;
        }
        rlen += n as usize;
    }
    unsafe { let _ = sc1(SYS_CLOSE, src_fd as usize); }

    let (ruid, euid, suid, rgid, egid, sgid) = if is_self {
        (
            self_creds.ruid,
            self_creds.euid,
            self_creds.suid,
            self_creds.rgid,
            self_creds.egid,
            self_creds.sgid,
        )
    } else {
        let (vuid, vgid) = crate::fakeroot_bridge::get_shared_pid_cred(target_pid)
            .unwrap_or(if pid1_mode { (0, 0) } else { (self_creds.euid, self_creds.egid) });
        (vuid, vuid, vuid, vgid, vgid, vgid)
    };

    let sf = match SyntheticFile::open(&vfs.run_dir_host[..vfs.run_dir_len], b"proc-status\0") {
        Ok(sf) => sf,
        Err(e) => return e,
    };
    let mut out = [0u8; 4096];
    let mut opos = 0usize;
    let mut line_start = 0usize;
    let mut b1 = [0u8; 20];
    let mut b2 = [0u8; 20];
    let mut b3 = [0u8; 20];
    let mut b4 = [0u8; 20];
    while line_start < rlen {
        let mut line_end = line_start;
        while line_end < rlen && raw[line_end] != b'\n' {
            line_end += 1;
        }
        let line = &raw[line_start..line_end];
        if line.starts_with(b"Uid:\t") {
            let mut lbuf = [0u8; 96];
            if let Some(n) = copy_slice(&mut lbuf, 0, b"Uid:\t")
                .and_then(|p| copy_slice(&mut lbuf, p, fmt_u64(ruid as u64, &mut b1)))
                .and_then(|p| copy_slice(&mut lbuf, p, b"\t"))
                .and_then(|p| copy_slice(&mut lbuf, p, fmt_u64(euid as u64, &mut b2)))
                .and_then(|p| copy_slice(&mut lbuf, p, b"\t"))
                .and_then(|p| copy_slice(&mut lbuf, p, fmt_u64(suid as u64, &mut b3)))
                .and_then(|p| copy_slice(&mut lbuf, p, b"\t"))
                .and_then(|p| copy_slice(&mut lbuf, p, fmt_u64(euid as u64, &mut b4)))
                .and_then(|p| copy_slice(&mut lbuf, p, b"\n"))
            {
                if opos + n <= out.len() { out[opos..opos + n].copy_from_slice(&lbuf[..n]); opos += n; }
            }
        } else if line.starts_with(b"Gid:\t") {
            let mut lbuf = [0u8; 96];
            if let Some(n) = copy_slice(&mut lbuf, 0, b"Gid:\t")
                .and_then(|p| copy_slice(&mut lbuf, p, fmt_u64(rgid as u64, &mut b1)))
                .and_then(|p| copy_slice(&mut lbuf, p, b"\t"))
                .and_then(|p| copy_slice(&mut lbuf, p, fmt_u64(egid as u64, &mut b2)))
                .and_then(|p| copy_slice(&mut lbuf, p, b"\t"))
                .and_then(|p| copy_slice(&mut lbuf, p, fmt_u64(sgid as u64, &mut b3)))
                .and_then(|p| copy_slice(&mut lbuf, p, b"\t"))
                .and_then(|p| copy_slice(&mut lbuf, p, fmt_u64(egid as u64, &mut b4)))
                .and_then(|p| copy_slice(&mut lbuf, p, b"\n"))
            {
                if opos + n <= out.len() { out[opos..opos + n].copy_from_slice(&lbuf[..n]); opos += n; }
            }
        } else if line.starts_with(b"NoNewPrivs:\t") {
            let nnp: &[u8] = if is_self && guest_no_new_privs {
                b"NoNewPrivs:\t1\n"
            } else {
                b"NoNewPrivs:\t0\n"
            };
            if opos + nnp.len() <= out.len() { out[opos..opos + nnp.len()].copy_from_slice(nnp); opos += nnp.len(); }
        } else {
            let copy_len = line.len();
            if opos + copy_len + 1 <= out.len() {
                out[opos..opos + copy_len].copy_from_slice(line);
                opos += copy_len;
                if line_end < rlen {
                    out[opos] = b'\n';
                    opos += 1;
                }
            }
        }
        line_start = if line_end < rlen { line_end + 1 } else { rlen };
    }
    sf.write_all(&out[..opos]);
    sf.finish()
}

fn cgroup_procs_contains(dir_host: &[u8], target_a: &[u8], target_b: &[u8]) -> bool {
    let mut path = [0u8; PATH_MAX_LEN];
    let Some(_end) = copy_slice(&mut path, 0, dir_host)
        .and_then(|p| copy_slice(&mut path, p, b"/cgroup.procs\0"))
    else {
        return false;
    };
    let fd = unsafe {
        sc4(
            SYS_OPENAT,
            AT_FDCWD as usize,
            path.as_ptr() as usize,
            O_RDONLY | O_CLOEXEC,
            0,
        )
    };
    if fd < 0 {
        return false;
    }
    let mut buf = [0u8; 4096];
    let n = unsafe { sc3(SYS_READ, fd as usize, buf.as_mut_ptr() as usize, buf.len()) };
    unsafe { let _ = sc1(SYS_CLOSE, fd as usize); }
    if n <= 0 {
        return false;
    }
    let data = &buf[..n as usize];
    let mut start = 0usize;
    while start < data.len() {
        let mut end = start;
        while end < data.len() && data[end] != b'\n' && data[end] != b' ' && data[end] != b'\t' {
            end += 1;
        }
        let tok = &data[start..end];
        if !tok.is_empty() && (eq_bytes(tok, target_a) || (!target_b.is_empty() && eq_bytes(tok, target_b))) {
            return true;
        }
        start = end + 1;
    }
    false
}

fn is_session_scope_rel(rel: &[u8]) -> bool {
    let base = match rel.iter().rposition(|&b| b == b'/') {
        Some(i) => &rel[i + 1..],
        None => rel,
    };
    base.starts_with(b"session-") && base.ends_with(b".scope")
}

fn find_pid_cgroup_rel(
    root_len: usize,
    cur_host: &[u8],
    target_a: &[u8],
    target_b: &[u8],
    depth: u8,
    out_rel: &mut [u8; PATH_MAX_LEN],
    out_len: &mut usize,
) -> bool {
    if depth > 7 {
        return false;
    }
    let mut dir_nul = [0u8; 512];
    if copy_slice(&mut dir_nul, 0, cur_host).and_then(|p| copy_slice(&mut dir_nul, p, b"\0")).is_none() {
        return false;
    }
    let dfd = unsafe {
        sc4(
            SYS_OPENAT,
            AT_FDCWD as usize,
            dir_nul.as_ptr() as usize,
            O_RDONLY | O_DIRECTORY | O_CLOEXEC,
            0,
        )
    };
    if dfd < 0 {
        return false;
    }
    let mut dbuf = [0u8; 1024];
    let mut found_session = false;
    loop {
        let n = unsafe { sc3(SYS_GETDENTS64, dfd as usize, dbuf.as_mut_ptr() as usize, dbuf.len()) };
        if n <= 0 {
            break;
        }
        let mut off = 0usize;
        while off + 19 <= n as usize {
            let reclen = u16::from_ne_bytes([dbuf[off + 16], dbuf[off + 17]]) as usize;
            if reclen < 19 || off + reclen > n as usize {
                break;
            }
            let d_type = dbuf[off + 18];
            let name_start = off + 19;
            let name_end = dbuf[name_start..off + reclen]
                .iter()
                .position(|&b| b == 0)
                .map(|i| name_start + i)
                .unwrap_or(off + reclen);
            let name = &dbuf[name_start..name_end];
            off += reclen;
            if name.is_empty() || eq_bytes(name, b".") || eq_bytes(name, b"..") {
                continue;
            }
            // d_type == 4 (DT_DIR) or 0 (DT_UNKNOWN)
            if d_type != 4 && d_type != 0 {
                continue;
            }
            let mut child = [0u8; 512];
            let Some(clen) = copy_slice(&mut child, 0, cur_host)
                .and_then(|p| copy_slice(&mut child, p, b"/"))
                .and_then(|p| copy_slice(&mut child, p, name))
            else {
                continue;
            };
            if find_pid_cgroup_rel(root_len, &child[..clen], target_a, target_b, depth + 1, out_rel, out_len) {
                found_session = true;
                break;
            }
        }
        if found_session {
            break;
        }
    }
    unsafe { let _ = sc1(SYS_CLOSE, dfd as usize); }
    if found_session {
        return true;
    }
    // Check this directory after children so the deepest scope/service wins, and prefer
    // `session-*.scope` over service units (virtual cgroup writes don't remove old entries).
    if depth > 0 && cgroup_procs_contains(cur_host, target_a, target_b) {
        let rel = &cur_host[root_len..];
        if !rel.is_empty() {
            let is_sess = is_session_scope_rel(rel);
            if is_sess || *out_len == 0 {
                if let Some(rl) = copy_slice(out_rel, 0, rel) {
                    *out_len = rl;
                    return is_sess;
                }
            }
        }
    }
    false
}

fn read_proc_ppid(pid: u32) -> u32 {
    let mut path = [0u8; 48];
    let mut pnb = [0u8; 20];
    if copy_slice(&mut path, 0, b"/proc/")
        .and_then(|p| copy_slice(&mut path, p, fmt_u64(pid as u64, &mut pnb)))
        .and_then(|p| copy_slice(&mut path, p, b"/status\0"))
        .is_none()
    {
        return 0;
    }
    let fd = unsafe { sc4(SYS_OPENAT, AT_FDCWD as usize, path.as_ptr() as usize, O_RDONLY | O_CLOEXEC, 0) };
    if fd < 0 {
        return 0;
    }
    let mut buf = [0u8; 2048];
    let n = unsafe { sc3(SYS_READ, fd as usize, buf.as_mut_ptr() as usize, buf.len()) };
    unsafe { let _ = sc1(SYS_CLOSE, fd as usize); }
    if n <= 0 {
        return 0;
    }
    let data = &buf[..n as usize];
    let mut start = 0usize;
    while start < data.len() {
        let mut end = start;
        while end < data.len() && data[end] != b'\n' {
            end += 1;
        }
        let line = &data[start..end];
        if let Some(rest) = line.strip_prefix(b"PPid:\t") {
            let mut val = 0u32;
            for &b in rest {
                if !b.is_ascii_digit() {
                    break;
                }
                val = val.saturating_mul(10).saturating_add((b - b'0') as u32);
            }
            return val;
        }
        start = end + 1;
    }
    0
}

/// Create a synthetic `/proc/self/cgroup` or `/proc/<pid>/cgroup` read-only fd in `--pid1`
/// mode so `sd_pid_get_session()` (used by GNOME Shell and `polkitd`) sees the virtual
/// `session-*.scope` / unit cgroup written by `systemd` under `<run_dir>/cgroup/`.
pub fn open_synthetic_proc_cgroup(vfs: &VfsState, target_pid: u32) -> isize {
    let self_pid = unsafe { sc0(SYS_GETPID) } as u32;
    let start_pid = if target_pid == 0 { self_pid } else { target_pid };
    let pid1_host = {
        let shared = crate::fakeroot_bridge::get_shared_pid1_host_pid();
        if shared > 0 { shared } else { vfs.pid1_host_pid }
    };
    let rd = &vfs.run_dir_host[..vfs.run_dir_len];
    if !rd.is_empty() {
        let mut cg_root = [0u8; PATH_MAX_LEN];
        if let Some(root_len) = copy_slice(&mut cg_root, 0, rd)
            .and_then(|p| copy_slice(&mut cg_root, p, b"/cgroup"))
        {
            let mut cur_pid = start_pid;
            let mut hops = 0u32;
            let mut a_buf = [0u8; 20];
            let mut rel_buf = [0u8; PATH_MAX_LEN];
            while cur_pid > 0 && hops < 16 {
                let ta = fmt_u64(cur_pid as u64, &mut a_buf);
                let tb: &[u8] = if hops == 0 && pid1_host > 0 && cur_pid == pid1_host {
                    b"1"
                } else {
                    b""
                };
                let mut rlen = 0usize;
                let _ = find_pid_cgroup_rel(root_len, &cg_root[..root_len], ta, tb, 0, &mut rel_buf, &mut rlen);
                if rlen > 0 {
                    let mut out = [0u8; PATH_MAX_LEN + 8];
                    if let Some(olen) = copy_slice(&mut out, 0, b"0::")
                        .and_then(|p| copy_slice(&mut out, p, &rel_buf[..rlen]))
                        .and_then(|p| copy_slice(&mut out, p, b"\n"))
                    {
                        return open_synthetic_bytes(rd, b"proc-cgroup\0", &out[..olen]);
                    }
                }
                if cur_pid <= 1 || (pid1_host > 0 && cur_pid == pid1_host) {
                    break;
                }
                let parent = read_proc_ppid(cur_pid);
                if parent == 0 || parent == cur_pid || parent <= 1 || (pid1_host > 0 && parent == pid1_host) {
                    break;
                }
                cur_pid = parent;
                hops += 1;
            }
        }
    }
    // Fallback: pass through real kernel /proc/<pid>/cgroup.
    let mut path = [0u8; 48];
    let mut pnb = [0u8; 20];
    let ok = if target_pid == 0 {
        copy_slice(&mut path, 0, b"/proc/self/cgroup\0").is_some()
    } else {
        copy_slice(&mut path, 0, b"/proc/")
            .and_then(|p| copy_slice(&mut path, p, fmt_u64(target_pid as u64, &mut pnb)))
            .and_then(|p| copy_slice(&mut path, p, b"/cgroup\0"))
            .is_some()
    };
    if !ok {
        return -ENOENT;
    }
    unsafe { sc4(SYS_OPENAT, AT_FDCWD as usize, path.as_ptr() as usize, O_RDONLY | O_CLOEXEC, 0) }
}

/// Create a synthetic `/proc/self/cmdline` read-only fd containing the guest's NUL-separated `argv`.
pub fn open_synthetic_proc_cmdline(vfs: &VfsState) -> isize {
    open_synthetic_bytes(&vfs.run_dir_host[..vfs.run_dir_len], b"proc-cmdline\0", vfs.cmdline())
}

/// Create a synthetic `/proc/self/comm` read-only fd containing the guest basename + newline.
pub fn open_synthetic_proc_comm(vfs: &VfsState) -> isize {
    let sf = match SyntheticFile::open(&vfs.run_dir_host[..vfs.run_dir_len], b"proc-comm\0") {
        Ok(sf) => sf,
        Err(e) => return e,
    };
    let body = vfs.comm();
    if !body.is_empty() {
        sf.write_all(body);
    }
    sf.write_all(b"\n");
    sf.finish()
}

fn write_all_fd(fd: i32, data: &[u8]) {
    let mut off = 0usize;
    while off < data.len() {
        let w = unsafe {
            sc3(
                SYS_WRITE,
                fd as usize,
                data.as_ptr().add(off) as usize,
                data.len() - off,
            )
        };
        if w < 0 {
            if w == -EINTR {
                continue;
            }
            return;
        }
        if w == 0 {
            return;
        }
        off += w as usize;
    }
}

fn rewrite_maps_line(vfs: &VfsState, line: &[u8], out: &mut [u8; 4096]) -> usize {
    let host_exe = vfs.host_exe();
    let guest_exe = vfs.exe();
    let mut i = 0usize;
    let mut o = 0usize;
    while i < line.len() && o < out.len() {
        if !host_exe.is_empty()
            && i + host_exe.len() <= line.len()
            && eq_bytes(&line[i..i + host_exe.len()], host_exe)
        {
            if o + guest_exe.len() > out.len() {
                break;
            }
            out[o..o + guest_exe.len()].copy_from_slice(guest_exe);
            o += guest_exe.len();
            i += host_exe.len();
            const DELETED: &[u8] = b" (deleted)";
            if i + DELETED.len() <= line.len()
                && eq_bytes(&line[i..i + DELETED.len()], DELETED)
            {
                i += DELETED.len();
            }
            continue;
        }
        out[o] = line[i];
        o += 1;
        i += 1;
    }
    o
}

/// Create a synthetic `/proc/self/maps` `memfd` rewriting the host shim binary path
/// (e.g. `.../liblinuxshim.so`) to the virtual guest executable path so Ubuntu 26.04's
/// Rust `uutils/coreutils` resolves its applet name properly instead of `liblinuxshim`.
pub fn open_synthetic_proc_maps(vfs: &VfsState) -> isize {
    let src = unsafe {
        sc4(
            SYS_OPENAT,
            AT_FDCWD as usize,
            b"/proc/self/maps\0".as_ptr() as usize,
            O_RDONLY | O_CLOEXEC,
            0,
        )
    };
    if src < 0 {
        return src;
    }
    let sf = match SyntheticFile::open(&vfs.run_dir_host[..vfs.run_dir_len], b"proc-maps\0") {
        Ok(sf) => sf,
        Err(e) => {
            unsafe { let _ = sc1(SYS_CLOSE, src as usize); }
            return e;
        }
    };

    let mut in_buf = [0u8; 4096];
    let mut line_buf = [0u8; 4096];
    let mut out_buf = [0u8; 4096];
    let mut line_len = 0usize;

    loop {
        let n = unsafe { sc3(SYS_READ, src as usize, in_buf.as_mut_ptr() as usize, in_buf.len()) };
        if n < 0 {
            if n == -EINTR {
                continue;
            }
            break;
        }
        if n == 0 {
            break;
        }
        let mut i = 0usize;
        while i < n as usize {
            let b = in_buf[i];
            i += 1;
            if line_len < line_buf.len() {
                line_buf[line_len] = b;
                line_len += 1;
            }
            if b == b'\n' || line_len == line_buf.len() {
                let out_n = rewrite_maps_line(vfs, &line_buf[..line_len], &mut out_buf);
                sf.write_all(&out_buf[..out_n]);
                line_len = 0;
            }
        }
    }
    if line_len > 0 {
        let out_n = rewrite_maps_line(vfs, &line_buf[..line_len], &mut out_buf);
        sf.write_all(&out_buf[..out_n]);
    }
    unsafe {
        let _ = sc1(SYS_CLOSE, src as usize);
    }
    sf.finish()
}

/// Create a synthetic `/proc/self/auxv` read-only fd containing the guest auxiliary vector
/// so `AT_EXECFN` and friends never leak the host `liblinuxshim.so` executable.
pub fn open_synthetic_proc_auxv(vfs: &VfsState, auxv: &[u8]) -> isize {
    open_synthetic_bytes(&vfs.run_dir_host[..vfs.run_dir_len], b"proc-auxv\0", auxv)
}

/// Sync Android DNS servers into `<rootfs>/etc/resolv.conf` if writable (best effort).
pub fn sync_dns_resolv_conf(vfs: &VfsState, nameservers: &[u8]) {
    if vfs.overlay_active {
        let _ = vfs.ensure_upper_dir(b"/etc");
    }
    let mut host = [0u8; PATH_MAX_LEN];
    let mut guest = [0u8; PATH_MAX_LEN];
    let (_, _, glen) = match vfs.resolve(AT_FDCWD, b"/etc/resolv.conf", false, true, &mut host, &mut guest) {
        Ok(v) => v,
        Err(_) => return,
    };
    if vfs.overlay_active {
        let (parent, _) = crate::vfs::split_parent_base(&guest[..glen]);
        let _ = vfs.ensure_upper_dir(parent);
        vfs.clear_whiteout(&guest[..glen]);
    }
    // Unlink any dangling symlink (e.g. systemd-resolved stub) before writing a regular file.
    unsafe {
        let _ = sc3(SYS_UNLINKAT, AT_FDCWD as usize, host.as_ptr() as usize, 0);
    }
    let fd = unsafe {
        sc4(
            SYS_OPENAT,
            AT_FDCWD as usize,
            host.as_ptr() as usize,
            O_CREAT | O_WRONLY | O_TRUNC | O_CLOEXEC,
            0o644,
        )
    };
    if fd < 0 {
        return;
    }
    let body = if nameservers.is_empty() {
        b"# Generated by DroidLinux\nnameserver 8.8.8.8\nnameserver 1.1.1.1\n".as_slice()
    } else {
        nameservers
    };
    unsafe {
        let _ = sc3(SYS_WRITE, fd as usize, body.as_ptr() as usize, body.len());
        let _ = sc1(SYS_CLOSE, fd as usize);
    }
}

/// Remap non-root `bind()` calls targeting IPv4/IPv6 ports `< 1024` to `port + 10000`.
/// Returns `Ok(Some(remapped_buf))` if rewritten, or `Ok(None)` if unchanged.
pub unsafe fn maybe_remap_bind_port(
    addr_ptr: *const u8,
    addr_len: usize,
    out_buf: &mut [u8; 128],
) -> bool {
    if addr_ptr.is_null() || addr_len < 4 || addr_len > out_buf.len() {
        return false;
    }
    core::ptr::copy_nonoverlapping(addr_ptr, out_buf.as_mut_ptr(), addr_len);
    let family = u16::from_ne_bytes([out_buf[0], out_buf[1]]);
    if family == AF_INET && addr_len >= core::mem::size_of::<SockAddrIn>() {
        let port = u16::from_be_bytes([out_buf[2], out_buf[3]]);
        if port > 0 && port < 1024 {
            let new_port = (port + LOW_PORT_OFFSET).to_be_bytes();
            out_buf[2] = new_port[0];
            out_buf[3] = new_port[1];
            return true;
        }
    } else if family == AF_INET6 && addr_len >= core::mem::size_of::<SockAddrIn6>() {
        let port = u16::from_be_bytes([out_buf[2], out_buf[3]]);
        if port > 0 && port < 1024 {
            let new_port = (port + LOW_PORT_OFFSET).to_be_bytes();
            out_buf[2] = new_port[0];
            out_buf[3] = new_port[1];
            return true;
        }
    }
    false
}

/// Rewrite `AF_UNIX` `sun_path` inside `bind`/`connect` through the VFS path walker.
pub unsafe fn maybe_rewrite_unix_sockaddr(
    vfs: &VfsState,
    addr_ptr: *const u8,
    addr_len: usize,
    out_buf: &mut [u8; 128],
) -> Option<usize> {
    if addr_ptr.is_null() || addr_len < 3 || addr_len > 110 {
        return None;
    }
    let family = u16::from_ne_bytes([*addr_ptr, *addr_ptr.add(1)]);
    if family != AF_UNIX {
        return None;
    }
    // Skip abstract namespace sockets (`sun_path[0] == '\0'`).
    if *addr_ptr.add(2) == 0 {
        return None;
    }
    let path_slice = core::slice::from_raw_parts(addr_ptr.add(2), addr_len - 2);
    let len = path_slice.iter().position(|&b| b == 0).unwrap_or(path_slice.len());
    if len == 0 || path_slice[0] != b'/' {
        return None;
    }
    let mut host = [0u8; PATH_MAX_LEN];
    let mut guest = [0u8; PATH_MAX_LEN];
    let (kind, hlen, glen) = vfs
        .resolve(AT_FDCWD, &path_slice[..len], true, true, &mut host, &mut guest)
        .ok()?;
    if kind != ResolvedKind::HostPath || hlen >= 108 {
        return None;
    }
    // Ensure OverlayFS upper parent directory exists before AF_UNIX bind (e.g. /tmp/dbus-*).
    if vfs.overlay_active {
        let (parent, _) = crate::vfs::split_parent_base(&guest[..glen]);
        let _ = vfs.ensure_upper_dir(parent);
    }
    out_buf[0] = family.to_ne_bytes()[0];
    out_buf[1] = family.to_ne_bytes()[1];
    out_buf[2..2 + hlen].copy_from_slice(&host[..hlen]);
    out_buf[2 + hlen] = 0;
    Some(2 + hlen + 1)
}

use crate::vfs::ResolvedKind;
