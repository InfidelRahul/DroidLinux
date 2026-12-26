//! Virtual credentials, `/proc/mounts` synthesis, `/proc/*/fd/*` prefix stripping,
//! Android DNS sync, non-root `bind()` port `< 1024` remapping, and SysV IPC fallback.

use crate::abi::*;
use crate::syscall::*;
use crate::vfs::VfsState;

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

/// Create a synthetic `/proc/mounts` `memfd` backed by real `statfs` check on rootfs.
pub fn open_synthetic_proc_mounts(vfs: &VfsState) -> isize {
    let fd = unsafe {
        sc2(
            SYS_MEMFD_CREATE,
            b"proc-mounts\0".as_ptr() as usize,
            MFD_CLOEXEC,
        )
    };
    if fd < 0 {
        return fd;
    }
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

    let _ = unsafe { sc3(SYS_WRITE, fd as usize, line.as_ptr() as usize, pos) };
    let _ = unsafe { sc3(SYS_LSEEK, fd as usize, 0, SEEK_SET) };
    fd
}

/// Create a synthetic `/proc/sys/kernel/overflowuid` or `overflowgid` `memfd` returning
/// Linux's default `65534` (`nobody`/`nogroup`) so tools like `bwrap` do not fail with `-EACCES`.
pub fn open_synthetic_proc_overflow_id() -> isize {
    open_synthetic_bytes(b"proc-overflow-id\0", b"65534\n")
}

/// Create a synthetic `memfd` backed by arbitrary bytes (rewound to offset 0).
pub fn open_synthetic_bytes(name_nul: &[u8], content: &[u8]) -> isize {
    let fd = unsafe {
        sc2(
            SYS_MEMFD_CREATE,
            name_nul.as_ptr() as usize,
            MFD_CLOEXEC,
        )
    };
    if fd < 0 {
        return fd;
    }
    let _ = unsafe { sc3(SYS_WRITE, fd as usize, content.as_ptr() as usize, content.len()) };
    let _ = unsafe { sc3(SYS_LSEEK, fd as usize, 0, SEEK_SET) };
    fd
}

/// Create a synthetic `/proc/sys/kernel/hostname` `memfd`.
pub fn open_synthetic_proc_hostname(hostname: &[u8]) -> isize {
    let mut buf = [0u8; 66];
    let n = hostname.len().min(64);
    buf[..n].copy_from_slice(&hostname[..n]);
    buf[n] = b'\n';
    open_synthetic_bytes(b"proc-hostname\0", &buf[..n + 1])
}

/// Create a synthetic `/proc/sys/*` constant `memfd` for values Android SELinux denies.
pub fn open_synthetic_proc_sys_const(id: u8) -> isize {
    match id {
        0 => open_synthetic_bytes(b"proc-cap-last\0", b"40\n"),
        1 => open_synthetic_bytes(b"proc-ngroups\0", b"65536\n"),
        2 => open_synthetic_bytes(b"proc-pid-max\0", b"4194304\n"),
        3 => open_synthetic_bytes(b"proc-threads-max\0", b"131072\n"),
        4 => open_synthetic_bytes(b"proc-nr-open\0", b"1048576\n"),
        5 => {
            // Read real kernel release string via SYS_uname (struct utsname release offset = 130).
            let mut uts = [0u8; 390];
            if unsafe { sc1(SYS_UNAME, uts.as_mut_ptr() as usize) } == 0 {
                let rel = &uts[130..195];
                let len = rel.iter().position(|&b| b == 0).unwrap_or(rel.len());
                let mut out = [0u8; 66];
                out[..len].copy_from_slice(&rel[..len]);
                out[len] = b'\n';
                open_synthetic_bytes(b"proc-osrelease\0", &out[..len + 1])
            } else {
                open_synthetic_bytes(b"proc-osrelease\0", b"6.6.0-droidlinux\n")
            }
        }
        _ => -ENOENT,
    }
}

/// Create a synthetic `/proc/self/cmdline` `memfd` containing the guest's NUL-separated `argv`.
pub fn open_synthetic_proc_cmdline(vfs: &VfsState) -> isize {
    let fd = unsafe {
        sc2(
            SYS_MEMFD_CREATE,
            b"proc-cmdline\0".as_ptr() as usize,
            MFD_CLOEXEC,
        )
    };
    if fd < 0 {
        return fd;
    }
    let body = vfs.cmdline();
    if !body.is_empty() {
        let _ = unsafe { sc3(SYS_WRITE, fd as usize, body.as_ptr() as usize, body.len()) };
    }
    let _ = unsafe { sc3(SYS_LSEEK, fd as usize, 0, SEEK_SET) };
    fd
}

/// Create a synthetic `/proc/self/comm` `memfd` containing the guest basename + newline.
pub fn open_synthetic_proc_comm(vfs: &VfsState) -> isize {
    let fd = unsafe {
        sc2(
            SYS_MEMFD_CREATE,
            b"proc-comm\0".as_ptr() as usize,
            MFD_CLOEXEC,
        )
    };
    if fd < 0 {
        return fd;
    }
    let body = vfs.comm();
    if !body.is_empty() {
        let _ = unsafe { sc3(SYS_WRITE, fd as usize, body.as_ptr() as usize, body.len()) };
    }
    let _ = unsafe { sc3(SYS_WRITE, fd as usize, b"\n".as_ptr() as usize, 1) };
    let _ = unsafe { sc3(SYS_LSEEK, fd as usize, 0, SEEK_SET) };
    fd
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
    let dst = unsafe {
        sc2(
            SYS_MEMFD_CREATE,
            b"proc-maps\0".as_ptr() as usize,
            MFD_CLOEXEC,
        )
    };
    if dst < 0 {
        unsafe { let _ = sc1(SYS_CLOSE, src as usize); }
        return dst;
    }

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
                write_all_fd(dst as i32, &out_buf[..out_n]);
                line_len = 0;
            }
        }
    }
    if line_len > 0 {
        let out_n = rewrite_maps_line(vfs, &line_buf[..line_len], &mut out_buf);
        write_all_fd(dst as i32, &out_buf[..out_n]);
    }
    unsafe {
        let _ = sc1(SYS_CLOSE, src as usize);
        let _ = sc3(SYS_LSEEK, dst as usize, 0, SEEK_SET);
    }
    dst
}

/// Create a synthetic `/proc/self/auxv` `memfd` containing the guest auxiliary vector
/// so `AT_EXECFN` and friends never leak the host `liblinuxshim.so` executable.
pub fn open_synthetic_proc_auxv(auxv: &[u8]) -> isize {
    let fd = unsafe {
        sc2(
            SYS_MEMFD_CREATE,
            b"proc-auxv\0".as_ptr() as usize,
            MFD_CLOEXEC,
        )
    };
    if fd < 0 {
        return fd;
    }
    if !auxv.is_empty() {
        write_all_fd(fd as i32, auxv);
    }
    let _ = unsafe { sc3(SYS_LSEEK, fd as usize, 0, SEEK_SET) };
    fd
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
