//! Symlink-safe virtual rootfs path walker with `O_PATH` prefix cache,
//! pass-through Android device/bridge binds, and 2-layer OverlayFS support.
//!
//! Strictly `#![no_std]` with zero heap allocation so it is safe inside `SIGSYS`.

use crate::abi::*;
use crate::syscall::*;

pub const PREFIX_CACHE_PATHS: [&[u8]; 6] = [
    b"/usr/lib/aarch64-linux-gnu",
    b"/usr/share",
    b"/usr/bin",
    b"/etc",
    b"/lib",
    b"/var/lib/dpkg",
];

#[derive(Clone, Copy)]
pub struct PrefixEntry {
    pub guest_prefix: &'static [u8],
    pub fd: i32,
}

pub const fn empty_prefix_cache() -> [PrefixEntry; 6] {
    [
        PrefixEntry { guest_prefix: PREFIX_CACHE_PATHS[0], fd: -1 },
        PrefixEntry { guest_prefix: PREFIX_CACHE_PATHS[1], fd: -1 },
        PrefixEntry { guest_prefix: PREFIX_CACHE_PATHS[2], fd: -1 },
        PrefixEntry { guest_prefix: PREFIX_CACHE_PATHS[3], fd: -1 },
        PrefixEntry { guest_prefix: PREFIX_CACHE_PATHS[4], fd: -1 },
        PrefixEntry { guest_prefix: PREFIX_CACHE_PATHS[5], fd: -1 },
    ]
}

/// Resolution result for a guest path.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ResolvedKind {
    /// Normal host path (absolute) stored in `buf[..len]`.
    HostPath,
    /// Virtual `/proc/self/exe` (handled by returning virtual `exe_guest`).
    ProcSelfExe,
    /// Virtual `/proc/self/cmdline` (synthetic `memfd` with guest `argv`).
    ProcSelfCmdline,
    /// Virtual `/proc/self/comm` (synthetic `memfd` with guest basename).
    ProcSelfComm,
    /// Virtual `/proc/self/maps` (synthetic `memfd` rewriting host_exe to guest exe).
    ProcSelfMaps,
    /// Virtual `/proc/self/auxv` (synthetic `memfd` with guest auxiliary vector).
    ProcSelfAuxv,
    /// Virtual `/proc/mounts` or `/proc/self/mounts` (backed by synthetic `memfd`).
    ProcMounts,
    /// Virtual `/proc/sys/kernel/overflowuid` and `overflowgid` (Android SELinux denies reads).
    ProcOverflowId,
    /// Virtual `/proc/sys/kernel/hostname` (reads `HostnameState`).
    ProcHostname,
    /// Virtual `/proc/self/status` or `/proc/<pid>/status` rewriting `Uid:`, `Gid:`, and `NoNewPrivs:`.
    ProcStatus(u32),
    /// Virtual `/proc/sys/*` kernel limits denied by Android SELinux (`cap_last_cap`, etc.).
    ProcSysConst(u8),
    /// Pass-through relative path anchored at non-`AT_FDCWD` `dirfd`.
    RelativeDirFd,
}

/// Global VFS configuration stored in `.bss` (initialized before seccomp installs).
pub struct VfsState {
    pub rootfs_fd: i32,
    pub rootfs_host: [u8; PATH_MAX_LEN],
    pub rootfs_host_len: usize,

    // Phase 4 2-layer OverlayFS (`lower` read-only base + `upper` writable diff + `.wh.<name>`).
    pub overlay_active: bool,
    pub lower_fd: i32,
    pub lower_host: [u8; PATH_MAX_LEN],
    pub lower_host_len: usize,
    pub lower_canon: [u8; PATH_MAX_LEN],
    pub lower_canon_len: usize,
    pub upper_fd: i32,
    pub upper_host: [u8; PATH_MAX_LEN],
    pub upper_host_len: usize,
    pub upper_canon: [u8; PATH_MAX_LEN],
    pub upper_canon_len: usize,

    // Runtime bridge/shm/user directories on Android app storage.
    pub run_dir_host: [u8; PATH_MAX_LEN],
    pub run_dir_len: usize,

    // Scoped SAF folder bound to `~/Android`.
    pub android_dir_host: [u8; PATH_MAX_LEN],
    pub android_dir_len: usize,

    // Configured guest user identity & home directory (distro-agnostic).
    pub xdg_uid: u32,
    pub xdg_gid: u32,
    pub home_guest: [u8; PATH_MAX_LEN],
    pub home_guest_len: usize,

    // Pre-opened `O_PATH | O_DIRECTORY | O_CLOEXEC` prefix cache.
    pub prefix_cache: [PrefixEntry; 6],

    // Current virtual working directory inside guest (always starts with `/`).
    pub cwd_guest: [u8; PATH_MAX_LEN],
    pub cwd_len: usize,

    // Virtual `/proc/self/exe` path inside guest.
    pub exe_guest: [u8; PATH_MAX_LEN],
    pub exe_len: usize,

    // Virtual `/proc/self/cmdline` (NUL-separated guest argv).
    pub cmdline_guest: [u8; PATH_MAX_LEN],
    pub cmdline_len: usize,

    // Virtual `/proc/self/comm` (guest basename).
    pub comm_guest: [u8; 64],
    pub comm_len: usize,

    // Real host executable path (e.g. `.../liblinuxshim.so`), captured before seccomp.
    pub host_exe: [u8; PATH_MAX_LEN],
    pub host_exe_len: usize,
}

impl VfsState {
    pub const fn new() -> Self {
        let mut cwd_guest = [0u8; PATH_MAX_LEN];
        cwd_guest[0] = b'/';
        let mut exe_guest = [0u8; PATH_MAX_LEN];
        exe_guest[0] = b'/';
        Self {
            rootfs_fd: -1,
            rootfs_host: [0u8; PATH_MAX_LEN],
            rootfs_host_len: 0,
            overlay_active: false,
            lower_fd: -1,
            lower_host: [0u8; PATH_MAX_LEN],
            lower_host_len: 0,
            lower_canon: [0u8; PATH_MAX_LEN],
            lower_canon_len: 0,
            upper_fd: -1,
            upper_host: [0u8; PATH_MAX_LEN],
            upper_host_len: 0,
            upper_canon: [0u8; PATH_MAX_LEN],
            upper_canon_len: 0,
            run_dir_host: [0u8; PATH_MAX_LEN],
            run_dir_len: 0,
            android_dir_host: [0u8; PATH_MAX_LEN],
            android_dir_len: 0,
            xdg_uid: 1000,
            xdg_gid: 1000,
            home_guest: [0u8; PATH_MAX_LEN],
            home_guest_len: 0,
            prefix_cache: empty_prefix_cache(),
            cwd_guest,
            cwd_len: 1,
            exe_guest,
            exe_len: 1,
            cmdline_guest: [0u8; PATH_MAX_LEN],
            cmdline_len: 0,
            comm_guest: [0u8; 64],
            comm_len: 0,
            host_exe: [0u8; PATH_MAX_LEN],
            host_exe_len: 0,
        }
    }

    pub fn set_rootfs(&mut self, host_path: &[u8]) -> Result<(), isize> {
        let fd = open_dir_opath(host_path)?;
        self.rootfs_fd = fd;
        self.rootfs_host_len = copy_into_nul(&mut self.rootfs_host, host_path)?;
        self.lower_canon_len = readlink_dirfd(fd, &mut self.lower_canon);
        if self.lower_canon_len == 0 {
            self.lower_canon_len = copy_into_nul(&mut self.lower_canon, host_path)?;
        }
        self.populate_prefix_cache();
        Ok(())
    }

    pub fn set_overlay(&mut self, lower: &[u8], upper: &[u8]) -> Result<(), isize> {
        let lfd = open_dir_opath(lower)?;
        let ufd = open_dir_opath(upper)?;
        self.lower_fd = lfd;
        self.lower_host_len = copy_into_nul(&mut self.lower_host, lower)?;
        self.lower_canon_len = readlink_dirfd(lfd, &mut self.lower_canon);
        if self.lower_canon_len == 0 {
            self.lower_canon_len = copy_into_nul(&mut self.lower_canon, lower)?;
        }
        self.upper_fd = ufd;
        self.upper_host_len = copy_into_nul(&mut self.upper_host, upper)?;
        self.upper_canon_len = readlink_dirfd(ufd, &mut self.upper_canon);
        if self.upper_canon_len == 0 {
            self.upper_canon_len = copy_into_nul(&mut self.upper_canon, upper)?;
        }
        self.overlay_active = true;
        // Rootfs points at upper for default writes; reads check upper then lower.
        self.rootfs_fd = lfd;
        self.rootfs_host_len = copy_into_nul(&mut self.rootfs_host, lower)?;
        self.populate_prefix_cache();
        Ok(())
    }

    pub fn set_run_dir(&mut self, host_path: &[u8]) -> Result<(), isize> {
        self.run_dir_len = copy_into_nul(&mut self.run_dir_host, host_path)?;
        Ok(())
    }

    pub fn set_android_dir(&mut self, host_path: &[u8]) -> Result<(), isize> {
        self.android_dir_len = copy_into_nul(&mut self.android_dir_host, host_path)?;
        Ok(())
    }

    pub fn set_guest_user_dirs(&mut self, uid: u32, gid: u32, home: &[u8]) {
        self.xdg_uid = uid;
        self.xdg_gid = gid;
        if !home.is_empty() && home[0] == b'/' {
            if let Ok(n) = copy_into_nul(&mut self.home_guest, home) {
                self.home_guest_len = n;
            }
        }
    }

    pub fn set_cwd(&mut self, guest_path: &[u8]) -> Result<(), isize> {
        self.cwd_len = copy_into_nul(&mut self.cwd_guest, guest_path)?;
        Ok(())
    }

    pub fn set_exe(&mut self, guest_path: &[u8]) -> Result<(), isize> {
        self.exe_len = copy_into_nul(&mut self.exe_guest, guest_path)?;
        Ok(())
    }

    pub fn cwd(&self) -> &[u8] {
        &self.cwd_guest[..self.cwd_len]
    }

    pub fn exe(&self) -> &[u8] {
        &self.exe_guest[..self.exe_len]
    }

    pub fn set_cmdline(&mut self, argv: &[&[u8]]) {
        let mut pos = 0usize;
        for arg in argv {
            if pos + arg.len() + 1 > self.cmdline_guest.len() {
                break;
            }
            self.cmdline_guest[pos..pos + arg.len()].copy_from_slice(arg);
            pos += arg.len();
            self.cmdline_guest[pos] = 0;
            pos += 1;
        }
        self.cmdline_len = pos;
        if let Some(first) = argv.first() {
            let (_, base) = split_parent_base(first);
            let n = base.len().min(15);
            self.comm_guest[..n].copy_from_slice(&base[..n]);
            self.comm_guest[n] = 0;
            self.comm_len = n;
        }
    }

    pub fn cmdline(&self) -> &[u8] {
        &self.cmdline_guest[..self.cmdline_len]
    }

    pub fn comm(&self) -> &[u8] {
        &self.comm_guest[..self.comm_len]
    }

    pub fn capture_host_exe(&mut self) {
        let mut buf = [0u8; PATH_MAX_LEN];
        let n = unsafe {
            sc4(
                SYS_READLINKAT,
                AT_FDCWD as usize,
                b"/proc/self/exe\0".as_ptr() as usize,
                buf.as_mut_ptr() as usize,
                buf.len() - 1,
            )
        };
        if n > 0 {
            if let Ok(len) = copy_into_nul(&mut self.host_exe, &buf[..n as usize]) {
                self.host_exe_len = len;
            }
        }
    }

    pub fn host_exe(&self) -> &[u8] {
        &self.host_exe[..self.host_exe_len]
    }

    pub fn is_host_exe(&self, path: &[u8]) -> bool {
        if self.host_exe_len == 0 {
            return false;
        }
        let he = &self.host_exe[..self.host_exe_len];
        if eq_bytes(path, he) {
            return true;
        }
        const DELETED: &[u8] = b" (deleted)";
        path.len() == he.len() + DELETED.len()
            && starts_with(path, he)
            && path.ends_with(DELETED)
    }

    pub fn populate_prefix_cache(&mut self) {
        if self.rootfs_fd < 0 || self.overlay_active {
            // Skip lower-only cache in overlay mode so upper overrides/whiteouts always take effect.
            for entry in &mut self.prefix_cache {
                if entry.fd >= 0 {
                    unsafe { let _ = sc1(SYS_CLOSE, entry.fd as usize); }
                    entry.fd = -1;
                }
            }
            return;
        }
        for entry in &mut self.prefix_cache {
            if entry.fd >= 0 {
                unsafe { let _ = sc1(SYS_CLOSE, entry.fd as usize); }
                entry.fd = -1;
            }
            let rel = &entry.guest_prefix[1..]; // strip leading '/'
            let mut cbuf = [0u8; 128];
            if copy_into_nul(&mut cbuf, rel).is_ok() {
                let fd = unsafe {
                    sc4(
                        SYS_OPENAT,
                        self.rootfs_fd as usize,
                        cbuf.as_ptr() as usize,
                        O_PATH | O_DIRECTORY | O_CLOEXEC,
                        0,
                    )
                };
                if fd >= 0 {
                    entry.fd = relocate_internal_fd(fd as i32);
                }
            }
        }
    }

    /// Look up a pre-opened `O_PATH` dirfd for a normalized absolute guest path.
    /// Validates the cached fd is still an `O_PATH` handle (invalidating the slot if not)
    /// so guest fd closure or reuse cannot redirect lookups.
    pub fn lookup_cached_prefix(&mut self, norm_guest: &[u8]) -> Option<(i32, usize)> {
        if self.overlay_active {
            return None;
        }
        for entry in &mut self.prefix_cache {
            if entry.fd >= 0 && starts_with_component(norm_guest, entry.guest_prefix) {
                let fl = unsafe { sc3(SYS_FCNTL, entry.fd as usize, F_GETFL, 0) };
                if fl < 0 || (fl as usize & O_PATH) == 0 {
                    entry.fd = -1;
                    return None;
                }
                let rest = entry.guest_prefix.len();
                return Some((entry.fd, rest));
            }
        }
        None
    }

    /// Check pass-through bind mounts (`/dev/*`, `/run/android-bridge`, `/run/user/1000`,
    /// `/dev/shm`, `~/Android`, `/proc/*`, `/sys/*`).
    fn match_passthrough(
        &self,
        norm: &[u8],
        out: &mut [u8; PATH_MAX_LEN],
    ) -> Result<Option<(ResolvedKind, usize)>, isize> {
        // Direct device nodes required for POSIX & Adreno/Mali graphics
        const DIRECT_DEVS: [&[u8]; 9] = [
            b"/dev/null",
            b"/dev/zero",
            b"/dev/urandom",
            b"/dev/random",
            b"/dev/tty",
            b"/dev/ptmx",
            b"/dev/kgsl-3d0",
            b"/dev/mali0",
            b"/dev/dma_heap/system",
        ];
        for dev in DIRECT_DEVS {
            if eq_bytes(norm, dev) {
                let n = copy_into_nul(out, dev)?;
                return Ok(Some((ResolvedKind::HostPath, n)));
            }
        }

        // Pass-through /dev/pts -> real host /dev/pts (paired with /dev/ptmx above).
        if starts_with_component(norm, b"/dev/pts") {
            let n = copy_into_nul(out, norm)?;
            return Ok(Some((ResolvedKind::HostPath, n)));
        }

        // Virtual /dev/shm -> <run_dir>/shm
        if self.run_dir_len > 0 && starts_with_component(norm, b"/dev/shm") {
            let suffix = &norm[b"/dev/shm".len()..];
            let n = join_host_path(out, &self.run_dir_host[..self.run_dir_len], b"/shm", suffix)?;
            return Ok(Some((ResolvedKind::HostPath, n)));
        }

        // /run/android-bridge -> <run_dir>
        if self.run_dir_len > 0 && starts_with_component(norm, b"/run/android-bridge") {
            let suffix = &norm[b"/run/android-bridge".len()..];
            let n = join_host_path(out, &self.run_dir_host[..self.run_dir_len], b"", suffix)?;
            return Ok(Some((ResolvedKind::HostPath, n)));
        }

        // /run/user/<uid> -> <run_dir>/user-<uid> (XDG_RUNTIME_DIR)
        if self.run_dir_len > 0 {
            let mut nbuf = [0u8; 20];
            let uid_s = fmt_u64(self.xdg_uid as u64, &mut nbuf);
            let mut gprefix = [0u8; 48];
            let mut hsub = [0u8; 48];
            if let (Some(gp1), Some(hs1)) = (
                copy_slice(&mut gprefix, 0, b"/run/user/"),
                copy_slice(&mut hsub, 0, b"/user-"),
            ) {
                if let (Some(gp2), Some(hs2)) = (
                    copy_slice(&mut gprefix, gp1, uid_s),
                    copy_slice(&mut hsub, hs1, uid_s),
                ) {
                    if starts_with_component(norm, &gprefix[..gp2]) {
                        let suffix = &norm[gp2..];
                        let n = join_host_path(
                            out,
                            &self.run_dir_host[..self.run_dir_len],
                            &hsub[..hs2],
                            suffix,
                        )?;
                        return Ok(Some((ResolvedKind::HostPath, n)));
                    }
                }
            }
        }

        // Scoped SAF folder ~/Android (<home_guest>/Android or /root/Android)
        if self.android_dir_len > 0 {
            let mut home_android = [0u8; PATH_MAX_LEN];
            let home_android_len = if self.home_guest_len > 1 {
                copy_slice(&mut home_android, 0, &self.home_guest[..self.home_guest_len])
                    .and_then(|p| copy_slice(&mut home_android, p, b"/Android"))
                    .unwrap_or(0)
            } else {
                0
            };
            if home_android_len > 0 && starts_with_component(norm, &home_android[..home_android_len]) {
                let suffix = &norm[home_android_len..];
                let n = join_host_path(
                    out,
                    &self.android_dir_host[..self.android_dir_len],
                    b"",
                    suffix,
                )?;
                return Ok(Some((ResolvedKind::HostPath, n)));
            }
            if starts_with_component(norm, b"/root/Android") {
                let suffix = &norm[b"/root/Android".len()..];
                let n = join_host_path(
                    out,
                    &self.android_dir_host[..self.android_dir_len],
                    b"",
                    suffix,
                )?;
                return Ok(Some((ResolvedKind::HostPath, n)));
            }
        }

        // Virtual /proc special files (including /proc/<pid|self|thread-self>/task/<tid>/*).
        if eq_bytes(norm, b"/proc/self/exe")
            || eq_bytes(norm, b"/proc/thread-self/exe")
            || is_proc_self_suffix(norm, b"/exe", true)
        {
            return Ok(Some((ResolvedKind::ProcSelfExe, 0)));
        }
        if eq_bytes(norm, b"/proc/self/cmdline")
            || eq_bytes(norm, b"/proc/thread-self/cmdline")
            || is_proc_self_suffix(norm, b"/cmdline", true)
        {
            return Ok(Some((ResolvedKind::ProcSelfCmdline, 0)));
        }
        if eq_bytes(norm, b"/proc/self/comm")
            || eq_bytes(norm, b"/proc/thread-self/comm")
            || is_proc_self_suffix(norm, b"/comm", false)
        {
            return Ok(Some((ResolvedKind::ProcSelfComm, 0)));
        }
        if eq_bytes(norm, b"/proc/self/maps")
            || eq_bytes(norm, b"/proc/thread-self/maps")
            || is_proc_self_suffix(norm, b"/maps", true)
        {
            return Ok(Some((ResolvedKind::ProcSelfMaps, 0)));
        }
        if eq_bytes(norm, b"/proc/self/auxv")
            || eq_bytes(norm, b"/proc/thread-self/auxv")
            || is_proc_self_suffix(norm, b"/auxv", true)
        {
            return Ok(Some((ResolvedKind::ProcSelfAuxv, 0)));
        }
        if eq_bytes(norm, b"/proc/self/status") || eq_bytes(norm, b"/proc/thread-self/status") {
            return Ok(Some((ResolvedKind::ProcStatus(0), 0)));
        }
        if let Some(rest) = norm.strip_prefix(b"/proc/") {
            if let Some(pid_s) = rest.strip_suffix(b"/status") {
                if !pid_s.is_empty() && pid_s.iter().all(|b| b.is_ascii_digit()) {
                    let mut vpid = 0u32;
                    for &b in pid_s {
                        vpid = vpid.saturating_mul(10).saturating_add((b - b'0') as u32);
                    }
                    if vpid > 0 {
                        return Ok(Some((ResolvedKind::ProcStatus(vpid), 0)));
                    }
                }
            }
        }
        if eq_bytes(norm, b"/proc/mounts") || eq_bytes(norm, b"/proc/self/mounts") {
            return Ok(Some((ResolvedKind::ProcMounts, 0)));
        }
        if eq_bytes(norm, b"/proc/sys/kernel/overflowuid")
            || eq_bytes(norm, b"/proc/sys/kernel/overflowgid")
        {
            return Ok(Some((ResolvedKind::ProcOverflowId, 0)));
        }
        if eq_bytes(norm, b"/proc/sys/kernel/hostname") {
            return Ok(Some((ResolvedKind::ProcHostname, 0)));
        }
        if eq_bytes(norm, b"/proc/sys/kernel/cap_last_cap") {
            return Ok(Some((ResolvedKind::ProcSysConst(0), 0)));
        }
        if eq_bytes(norm, b"/proc/sys/kernel/ngroups_max") {
            return Ok(Some((ResolvedKind::ProcSysConst(1), 0)));
        }
        if eq_bytes(norm, b"/proc/sys/kernel/pid_max") {
            return Ok(Some((ResolvedKind::ProcSysConst(2), 0)));
        }
        if eq_bytes(norm, b"/proc/sys/kernel/threads-max") {
            return Ok(Some((ResolvedKind::ProcSysConst(3), 0)));
        }
        if eq_bytes(norm, b"/proc/sys/fs/nr_open") {
            return Ok(Some((ResolvedKind::ProcSysConst(4), 0)));
        }
        if eq_bytes(norm, b"/proc/sys/kernel/osrelease") {
            return Ok(Some((ResolvedKind::ProcSysConst(5), 0)));
        }
        if eq_bytes(norm, b"/proc/stat") {
            return Ok(Some((ResolvedKind::ProcSysConst(6), 0)));
        }
        if eq_bytes(norm, b"/proc/uptime") {
            return Ok(Some((ResolvedKind::ProcSysConst(7), 0)));
        }
        if eq_bytes(norm, b"/proc/loadavg") {
            return Ok(Some((ResolvedKind::ProcSysConst(8), 0)));
        }
        if eq_bytes(norm, b"/proc/version") {
            return Ok(Some((ResolvedKind::ProcSysConst(9), 0)));
        }
        if eq_bytes(norm, b"/proc/filesystems") {
            return Ok(Some((ResolvedKind::ProcSysConst(10), 0)));
        }
        if eq_bytes(norm, b"/proc/swaps") {
            return Ok(Some((ResolvedKind::ProcSysConst(11), 0)));
        }
        if eq_bytes(norm, b"/proc/net/dev") {
            return Ok(Some((ResolvedKind::ProcSysConst(12), 0)));
        }
        if eq_bytes(norm, b"/proc/diskstats") {
            return Ok(Some((ResolvedKind::ProcSysConst(13), 0)));
        }
        if eq_bytes(norm, b"/proc/vmstat") {
            return Ok(Some((ResolvedKind::ProcSysConst(14), 0)));
        }
        // Empty PCI device table prevents libpci3 (used by Chromium's GPU process) from
        // exiting with code 1 when Android SELinux denies /proc/bus/pci/devices.
        if eq_bytes(norm, b"/proc/bus/pci/devices") {
            return Ok(Some((ResolvedKind::ProcSysConst(15), 0)));
        }
        // Only short-circuit `/proc` and `/sys` when the full path is finalized so
        // `/proc/self/exe`, `/proc/mounts`, and virtual `/proc/sys/*` handlers match first.
        if starts_with_component(norm, b"/proc") || starts_with_component(norm, b"/sys") {
            let n = copy_into_nul(out, norm)?;
            return Ok(Some((ResolvedKind::HostPath, n)));
        }

        Ok(None)
    }

    /// Resolve a guest path into a host path (NUL-terminated in `out_host`) and
    /// optionally its canonical normalized guest path (in `out_guest`).
    ///
    /// - Never prepends rootfs to relative paths when `dirfd != AT_FDCWD`.
    /// - Clamps `..` at guest root (`/`).
    /// - Re-anchors absolute symlinks to guest root (`rootfs_fd`).
    /// - Enforces `MAX_SYMLINKS = 40` to stop symlink loops with `-ELOOP`.
    /// - Honors 2-layer OverlayFS whiteouts (`.wh.<name>`) when `overlay_active`.
    pub fn resolve(
        &self,
        dirfd: i32,
        raw_path: &[u8],
        follow_last: bool,
        for_write: bool,
        out_host: &mut [u8; PATH_MAX_LEN],
        out_guest: &mut [u8; PATH_MAX_LEN],
    ) -> Result<(ResolvedKind, usize, usize), isize> {
        if raw_path.is_empty() {
            return Err(-ENOENT);
        }

        // Non-AT_FDCWD relative paths must NOT have rootfs prepended.
        if dirfd != AT_FDCWD && raw_path[0] != b'/' {
            let n = copy_into_nul(out_host, raw_path)?;
            let g = copy_into_nul(out_guest, raw_path)?;
            return Ok((ResolvedKind::RelativeDirFd, n, g));
        }

        // Working guest path buffer (absolute, starts with '/')
        let mut cur = [0u8; PATH_MAX_LEN];
        let mut cur_len = if raw_path[0] == b'/' {
            copy_into(&mut cur, raw_path)?
        } else {
            let mut p = copy_into(&mut cur, self.cwd())?;
            if p > 1 {
                p = copy_slice(&mut cur, p, b"/").ok_or(-ENAMETOOLONG)?;
            }
            copy_slice(&mut cur, p, raw_path).ok_or(-ENAMETOOLONG)?
        };

        // Normalized resolved guest path built component-by-component.
        let mut norm = [0u8; PATH_MAX_LEN];
        norm[0] = b'/';
        let mut norm_len = 1usize;

        let mut links_followed = 0usize;
        let mut rest_idx = 0usize;

        loop {
            // Skip duplicate slashes
            while rest_idx < cur_len && cur[rest_idx] == b'/' {
                rest_idx += 1;
            }
            if rest_idx >= cur_len {
                break;
            }

            // Extract next path component
            let comp_start = rest_idx;
            while rest_idx < cur_len && cur[rest_idx] != b'/' {
                rest_idx += 1;
            }
            let comp = &cur[comp_start..rest_idx];
            let has_more = has_remaining_components(&cur[rest_idx..cur_len]);

            if eq_bytes(comp, b".") {
                continue;
            }
            if eq_bytes(comp, b"..") {
                // Clamp at guest root `/` so traversal can never escape rootfs.
                if norm_len > 1 {
                    while norm_len > 1 && norm[norm_len - 1] != b'/' {
                        norm_len -= 1;
                    }
                    if norm_len > 1 {
                        norm_len -= 1;
                    }
                }
                continue;
            }

            // Tentatively append component to `norm`
            let saved_norm_len = norm_len;
            if norm_len > 1 {
                norm_len = copy_slice(&mut norm, norm_len, b"/").ok_or(-ENAMETOOLONG)?;
            }
            norm_len = copy_slice(&mut norm, norm_len, comp).ok_or(-ENAMETOOLONG)?;

            // Short-circuit virtual / pass-through mounts once reached.
            if let Some((kind, host_len)) = self.match_passthrough(&norm[..norm_len], out_host)? {
                let is_proc_or_sys = starts_with_component(&norm[..norm_len], b"/proc")
                    || starts_with_component(&norm[..norm_len], b"/sys");
                if has_more && is_proc_or_sys {
                    // Keep walking components so /proc/self/exe, /proc/mounts, and /proc/sys/* match.
                } else if !has_more || kind == ResolvedKind::HostPath {
                    // Normalize any remaining suffix component-by-component onto HostPath binds
                    // so `.` collapses and `..` stays clamped at the pass-through base.
                    if has_more && kind == ResolvedKind::HostPath {
                        let rem = &cur[rest_idx..cur_len];
                        let (total, gn) = append_normalized_rem(
                            out_host,
                            host_len,
                            &mut norm,
                            norm_len,
                            rem,
                        )?;
                        let g_out = copy_into_nul(out_guest, &norm[..gn])?;
                        return Ok((kind, total, g_out));
                    }
                    let g_out = copy_into_nul(out_guest, &norm[..norm_len])?;
                    return Ok((kind, host_len, g_out));
                }
            }

            // Check symlink on host only if we need to traverse further or follow_last is true.
            if has_more || follow_last {
                let mut probe_host = [0u8; PATH_MAX_LEN];
                // When resolving the final component for write (e.g. O_CREAT after unlink left
                // a `.wh.<name>` whiteout), tolerate -ENOENT so creation can clear the whiteout.
                let probe_res = if !has_more && for_write {
                    self.map_guest_to_host_layer(&norm[..norm_len], false, &mut probe_host).ok()
                } else {
                    Some(self.map_guest_to_host_layer(&norm[..norm_len], false, &mut probe_host)?)
                };
                if let Some(probe_len) = probe_res {
                    let mut target = [0u8; PATH_MAX_LEN];
                    let rl = unsafe {
                        sc4(
                            SYS_READLINKAT,
                            AT_FDCWD as usize,
                            probe_host.as_ptr() as usize,
                            target.as_mut_ptr() as usize,
                            target.len() - 1,
                        )
                    };
                    if rl >= 0 && probe_len > 0 {
                        links_followed += 1;
                        if links_followed > MAX_SYMLINKS {
                            return Err(-ELOOP);
                        }
                        let tlen = rl as usize;
                        let rem_start = rest_idx;
                        let rem_len = cur_len - rem_start;
                        let mut next = [0u8; PATH_MAX_LEN];
                        let mut pos = 0usize;
                        if tlen > 0 && target[0] == b'/' {
                            // Absolute symlink: re-anchor to guest root (`/`).
                            norm_len = 1;
                            norm[0] = b'/';
                            pos = copy_slice(&mut next, pos, &target[..tlen]).ok_or(-ENAMETOOLONG)?;
                        } else {
                            // Relative symlink: keep parent directory (`saved_norm_len`).
                            norm_len = saved_norm_len;
                            pos = copy_slice(&mut next, pos, &target[..tlen]).ok_or(-ENAMETOOLONG)?;
                        }
                        if rem_len > 0 {
                            pos = copy_slice(&mut next, pos, &cur[rem_start..cur_len])
                                .ok_or(-ENAMETOOLONG)?;
                        }
                        cur[..pos].copy_from_slice(&next[..pos]);
                        cur_len = pos;
                        rest_idx = 0;
                        continue;
                    }
                }
            }
        }

        // Check final pass-through match (e.g. exact `/dev/null` or `/proc/self/exe`).
        if let Some((kind, host_len)) = self.match_passthrough(&norm[..norm_len], out_host)? {
            let g_out = copy_into_nul(out_guest, &norm[..norm_len])?;
            return Ok((kind, host_len, g_out));
        }

        let host_len = self.map_guest_to_host_layer(&norm[..norm_len], for_write, out_host)?;
        let g_out = copy_into_nul(out_guest, &norm[..norm_len])?;
        Ok((ResolvedKind::HostPath, host_len, g_out))
    }

    /// Map a normalized absolute guest path to either `upper` or `lower` (OverlayFS),
    /// or `rootfs_host` when running in single-layer mode.
    fn map_guest_to_host_layer(
        &self,
        norm_guest: &[u8],
        for_write: bool,
        out: &mut [u8; PATH_MAX_LEN],
    ) -> Result<usize, isize> {
        if !self.overlay_active {
            let rel = if eq_bytes(norm_guest, b"/") {
                b"".as_slice()
            } else {
                norm_guest
            };
            return join_host_path(out, &self.rootfs_host[..self.rootfs_host_len], b"", rel);
        }

        let rel = if eq_bytes(norm_guest, b"/") {
            b"".as_slice()
        } else {
            norm_guest
        };

        // Check upper whiteout marker (`.wh.<basename>`) hiding a lower entry.
        if !rel.is_empty() && self.is_whiteout_in_upper(rel) {
            if for_write {
                return join_host_path(out, &self.upper_host[..self.upper_host_len], b"", rel);
            }
            return Err(-ENOENT);
        }

        if for_write {
            return join_host_path(out, &self.upper_host[..self.upper_host_len], b"", rel);
        }

        // Prefer upper layer when entry exists there.
        let mut upper_cand = [0u8; PATH_MAX_LEN];
        let ulen = join_host_path(
            &mut upper_cand,
            &self.upper_host[..self.upper_host_len],
            b"",
            rel,
        )?;
        let mut st = Stat::default();
        let rc = unsafe {
            sc4(
                SYS_NEWFSTATAT,
                AT_FDCWD as usize,
                upper_cand.as_ptr() as usize,
                &mut st as *mut Stat as usize,
                AT_SYMLINK_NOFOLLOW,
            )
        };
        if rc == 0 {
            out[..ulen].copy_from_slice(&upper_cand[..ulen]);
            out[ulen] = 0;
            return Ok(ulen);
        }

        // Check if parent directory in upper is opaque (`.wh..wh..opq`).
        if !rel.is_empty() && self.is_parent_opaque_in_upper(rel) {
            return Err(-ENOENT);
        }

        join_host_path(out, &self.lower_host[..self.lower_host_len], b"", rel)
    }

    /// Returns true if `<upper>/<parent>/.wh.<basename>` exists.
    pub fn is_whiteout_in_upper(&self, rel: &[u8]) -> bool {
        let (parent, base) = split_parent_base(rel);
        if base.is_empty() || eq_bytes(base, b".") || eq_bytes(base, b"..") {
            return false;
        }
        let mut wh = [0u8; PATH_MAX_LEN];
        let mut pos = match copy_slice(&mut wh, 0, &self.upper_host[..self.upper_host_len]) {
            Some(p) => p,
            None => return false,
        };
        pos = match copy_slice(&mut wh, pos, parent) {
            Some(p) => p,
            None => return false,
        };
        pos = match copy_slice(&mut wh, pos, b"/.wh.") {
            Some(p) => p,
            None => return false,
        };
        pos = match copy_slice(&mut wh, pos, base) {
            Some(p) => p,
            None => return false,
        };
        if pos >= PATH_MAX_LEN {
            return false;
        }
        wh[pos] = 0;
        let mut st = Stat::default();
        unsafe {
            sc4(
                SYS_NEWFSTATAT,
                AT_FDCWD as usize,
                wh.as_ptr() as usize,
                &mut st as *mut Stat as usize,
                AT_SYMLINK_NOFOLLOW,
            ) == 0
        }
    }

    fn is_parent_opaque_in_upper(&self, rel: &[u8]) -> bool {
        let (parent, _) = split_parent_base(rel);
        let mut opq = [0u8; PATH_MAX_LEN];
        let mut pos = match copy_slice(&mut opq, 0, &self.upper_host[..self.upper_host_len]) {
            Some(p) => p,
            None => return false,
        };
        pos = match copy_slice(&mut opq, pos, parent) {
            Some(p) => p,
            None => return false,
        };
        pos = match copy_slice(&mut opq, pos, b"/.wh..wh..opq") {
            Some(p) => p,
            None => return false,
        };
        if pos >= PATH_MAX_LEN {
            return false;
        }
        opq[pos] = 0;
        let mut st = Stat::default();
        unsafe {
            sc4(
                SYS_NEWFSTATAT,
                AT_FDCWD as usize,
                opq.as_ptr() as usize,
                &mut st as *mut Stat as usize,
                AT_SYMLINK_NOFOLLOW,
            ) == 0
        }
    }

    /// Copy a lower-layer file or symlink up into `upper` before opening it for write
    /// (`O_WRONLY`/`O_RDWR`/`O_TRUNC`) or mutating its metadata in OverlayFS mode.
    pub fn copy_up_if_needed(&self, norm_guest: &[u8]) -> Result<(), isize> {
        if !self.overlay_active || eq_bytes(norm_guest, b"/") {
            return Ok(());
        }
        if self.is_whiteout_in_upper(norm_guest) {
            return Ok(());
        }
        let mut upper_path = [0u8; PATH_MAX_LEN];
        let ulen = join_host_path(
            &mut upper_path,
            &self.upper_host[..self.upper_host_len],
            b"",
            norm_guest,
        )?;
        let mut ust = Stat::default();
        if unsafe {
            sc4(
                SYS_NEWFSTATAT,
                AT_FDCWD as usize,
                upper_path.as_ptr() as usize,
                &mut ust as *mut Stat as usize,
                AT_SYMLINK_NOFOLLOW,
            )
        } == 0
        {
            return Ok(());
        }
        if self.is_parent_opaque_in_upper(norm_guest) {
            return Ok(());
        }

        let mut lower_path = [0u8; PATH_MAX_LEN];
        let _ = join_host_path(
            &mut lower_path,
            &self.lower_host[..self.lower_host_len],
            b"",
            norm_guest,
        )?;
        let mut lst = Stat::default();
        if unsafe {
            sc4(
                SYS_NEWFSTATAT,
                AT_FDCWD as usize,
                lower_path.as_ptr() as usize,
                &mut lst as *mut Stat as usize,
                AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        {
            return Ok(());
        }

        let (parent, _) = split_parent_base(norm_guest);
        self.ensure_upper_dir(parent)?;

        let ftype = lst.st_mode & S_IFMT;
        if ftype == S_IFDIR {
            let rc = unsafe {
                sc3(
                    SYS_MKDIRAT,
                    AT_FDCWD as usize,
                    upper_path.as_ptr() as usize,
                    ((lst.st_mode & 0o0777) | 0o700) as usize,
                )
            };
            if rc < 0 && rc != -EEXIST {
                return Err(rc);
            }
            return Ok(());
        }
        if ftype == S_IFLNK {
            let mut target = [0u8; PATH_MAX_LEN];
            let rl = unsafe {
                sc4(
                    SYS_READLINKAT,
                    AT_FDCWD as usize,
                    lower_path.as_ptr() as usize,
                    target.as_mut_ptr() as usize,
                    target.len() - 1,
                )
            };
            if rl < 0 {
                return Err(rl);
            }
            target[rl as usize] = 0;
            let rc = unsafe {
                sc3(
                    SYS_SYMLINKAT,
                    target.as_ptr() as usize,
                    AT_FDCWD as usize,
                    upper_path.as_ptr() as usize,
                )
            };
            return if rc < 0 && rc != -EEXIST { Err(rc) } else { Ok(()) };
        }
        if ftype != S_IFREG {
            return Ok(());
        }

        let src_fd = unsafe {
            sc4(
                SYS_OPENAT,
                AT_FDCWD as usize,
                lower_path.as_ptr() as usize,
                O_RDONLY | O_NOFOLLOW | O_CLOEXEC,
                0,
            )
        };
        if src_fd < 0 {
            return Err(src_fd);
        }
        if lst.st_size < 0 {
            unsafe { let _ = sc1(SYS_CLOSE, src_fd as usize); }
            return Err(-EIO);
        }
        let expected_size = lst.st_size as u64;
        let mode = (lst.st_mode & 0o0777) | 0o600;
        let pid = unsafe { sc0(SYS_GETPID) };
        let tid = unsafe { sc0(SYS_GETTID) };
        let pid_u = if pid > 0 { pid as u64 } else { 0 };
        let tid_u = if tid > 0 { tid as u64 } else { 0 };

        // Write into a unique sibling temp file and atomically publish via RENAME_NOREPLACE
        // so concurrent readers or errors never expose a partial copy-up.
        let mut tmp_path = [0u8; PATH_MAX_LEN];
        let mut dst_fd: isize = -EEXIST;
        let mut attempt: u64 = 0;
        while attempt < 16 {
            let mut suffix = [0u8; 96];
            let mut nbuf = [0u8; 20];
            let mut spos = match copy_slice(&mut suffix, 0, b"/.dl_cu.") {
                Some(p) => p,
                None => {
                    unsafe { let _ = sc1(SYS_CLOSE, src_fd as usize); }
                    return Err(-ENAMETOOLONG);
                }
            };
            spos = match copy_slice(&mut suffix, spos, fmt_u64(pid_u, &mut nbuf)) {
                Some(p) => p,
                None => {
                    unsafe { let _ = sc1(SYS_CLOSE, src_fd as usize); }
                    return Err(-ENAMETOOLONG);
                }
            };
            spos = match copy_slice(&mut suffix, spos, b".") {
                Some(p) => p,
                None => {
                    unsafe { let _ = sc1(SYS_CLOSE, src_fd as usize); }
                    return Err(-ENAMETOOLONG);
                }
            };
            spos = match copy_slice(&mut suffix, spos, fmt_u64(tid_u, &mut nbuf)) {
                Some(p) => p,
                None => {
                    unsafe { let _ = sc1(SYS_CLOSE, src_fd as usize); }
                    return Err(-ENAMETOOLONG);
                }
            };
            spos = match copy_slice(&mut suffix, spos, b".") {
                Some(p) => p,
                None => {
                    unsafe { let _ = sc1(SYS_CLOSE, src_fd as usize); }
                    return Err(-ENAMETOOLONG);
                }
            };
            spos = match copy_slice(&mut suffix, spos, fmt_u64(attempt, &mut nbuf)) {
                Some(p) => p,
                None => {
                    unsafe { let _ = sc1(SYS_CLOSE, src_fd as usize); }
                    return Err(-ENAMETOOLONG);
                }
            };
            if let Err(e) = join_host_path(
                &mut tmp_path,
                &self.upper_host[..self.upper_host_len],
                parent,
                &suffix[..spos],
            ) {
                unsafe { let _ = sc1(SYS_CLOSE, src_fd as usize); }
                return Err(e);
            }
            let fd = unsafe {
                sc4(
                    SYS_OPENAT,
                    AT_FDCWD as usize,
                    tmp_path.as_ptr() as usize,
                    O_CREAT | O_EXCL | O_WRONLY | O_NOFOLLOW | O_CLOEXEC,
                    mode as usize,
                )
            };
            if fd >= 0 {
                dst_fd = fd;
                break;
            }
            if fd != -EEXIST {
                unsafe { let _ = sc1(SYS_CLOSE, src_fd as usize); }
                return Err(fd);
            }
            attempt += 1;
        }
        if dst_fd < 0 {
            unsafe { let _ = sc1(SYS_CLOSE, src_fd as usize); }
            return Err(dst_fd);
        }

        let mut buf = [0u8; 4096];
        let mut copied: u64 = 0;
        loop {
            let n = unsafe { sc3(SYS_READ, src_fd as usize, buf.as_mut_ptr() as usize, buf.len()) };
            if n < 0 {
                if n == -EINTR {
                    continue;
                }
                unsafe {
                    let _ = sc1(SYS_CLOSE, src_fd as usize);
                    let _ = sc1(SYS_CLOSE, dst_fd as usize);
                    let _ = sc3(SYS_UNLINKAT, AT_FDCWD as usize, tmp_path.as_ptr() as usize, 0);
                }
                return Err(n);
            }
            if n == 0 {
                break;
            }
            let n_usize = n as usize;
            let mut off = 0usize;
            while off < n_usize {
                let w = unsafe {
                    sc3(
                        SYS_WRITE,
                        dst_fd as usize,
                        buf.as_ptr().add(off) as usize,
                        n_usize - off,
                    )
                };
                if w < 0 {
                    if w == -EINTR {
                        continue;
                    }
                    unsafe {
                        let _ = sc1(SYS_CLOSE, src_fd as usize);
                        let _ = sc1(SYS_CLOSE, dst_fd as usize);
                        let _ = sc3(SYS_UNLINKAT, AT_FDCWD as usize, tmp_path.as_ptr() as usize, 0);
                    }
                    return Err(w);
                }
                if w == 0 {
                    unsafe {
                        let _ = sc1(SYS_CLOSE, src_fd as usize);
                        let _ = sc1(SYS_CLOSE, dst_fd as usize);
                        let _ = sc3(SYS_UNLINKAT, AT_FDCWD as usize, tmp_path.as_ptr() as usize, 0);
                    }
                    return Err(-EIO);
                }
                off += w as usize;
            }
            copied = match copied.checked_add(n_usize as u64) {
                Some(v) => v,
                None => {
                    unsafe {
                        let _ = sc1(SYS_CLOSE, src_fd as usize);
                        let _ = sc1(SYS_CLOSE, dst_fd as usize);
                        let _ = sc3(SYS_UNLINKAT, AT_FDCWD as usize, tmp_path.as_ptr() as usize, 0);
                    }
                    return Err(-EIO);
                }
            };
        }
        unsafe { let _ = sc1(SYS_CLOSE, src_fd as usize); }
        if copied != expected_size {
            unsafe {
                let _ = sc1(SYS_CLOSE, dst_fd as usize);
                let _ = sc3(SYS_UNLINKAT, AT_FDCWD as usize, tmp_path.as_ptr() as usize, 0);
            }
            return Err(-EIO);
        }
        unsafe {
            let _ = sc2(SYS_FCHMOD, dst_fd as usize, (lst.st_mode & 0o0777) as usize);
        }
        let close_dst = unsafe { sc1(SYS_CLOSE, dst_fd as usize) };
        if close_dst < 0 {
            unsafe {
                let _ = sc3(SYS_UNLINKAT, AT_FDCWD as usize, tmp_path.as_ptr() as usize, 0);
            }
            return Err(close_dst);
        }
        const RENAME_NOREPLACE: usize = 1;
        let rn = unsafe {
            sc5(
                SYS_RENAMEAT2,
                AT_FDCWD as usize,
                tmp_path.as_ptr() as usize,
                AT_FDCWD as usize,
                upper_path.as_ptr() as usize,
                RENAME_NOREPLACE,
            )
        };
        if rn < 0 {
            unsafe {
                let _ = sc3(SYS_UNLINKAT, AT_FDCWD as usize, tmp_path.as_ptr() as usize, 0);
            }
            if rn == -EEXIST {
                return Ok(());
            }
            return Err(rn);
        }
        let _ = ulen;
        Ok(())
    }

    /// Returns true if `norm_guest` exists in the read-only `lower` layer.
    pub fn exists_in_lower(&self, norm_guest: &[u8]) -> bool {
        if !self.overlay_active || eq_bytes(norm_guest, b"/") {
            return false;
        }
        let mut lower_path = [0u8; PATH_MAX_LEN];
        if join_host_path(
            &mut lower_path,
            &self.lower_host[..self.lower_host_len],
            b"",
            norm_guest,
        )
        .is_err()
        {
            return false;
        }
        let mut st = Stat::default();
        unsafe {
            sc4(
                SYS_NEWFSTATAT,
                AT_FDCWD as usize,
                lower_path.as_ptr() as usize,
                &mut st as *mut Stat as usize,
                AT_SYMLINK_NOFOLLOW,
            ) == 0
        }
    }

    /// Create `.wh..wh..opq` inside `upper/<norm_dir>` so lower entries in that directory
    /// are hidden (e.g. after `rmdir` + `mkdir` or directory `rename` over a lower dir).
    pub fn create_opaque_marker(&self, norm_dir: &[u8]) -> Result<(), isize> {
        if !self.overlay_active {
            return Ok(());
        }
        let mut end = norm_dir.len();
        while end > 0 && norm_dir[end - 1] == b'/' {
            end -= 1;
        }
        let rel = &norm_dir[..end];
        self.ensure_upper_dir(rel)?;
        let mut opq = [0u8; PATH_MAX_LEN];
        let _ = join_host_path(
            &mut opq,
            &self.upper_host[..self.upper_host_len],
            rel,
            b"/.wh..wh..opq",
        )?;
        let fd = unsafe {
            sc4(
                SYS_OPENAT,
                AT_FDCWD as usize,
                opq.as_ptr() as usize,
                O_CREAT | O_WRONLY | O_NOFOLLOW | O_CLOEXEC,
                0o600,
            )
        };
        if fd < 0 {
            return Err(fd);
        }
        let close_rc = unsafe { sc1(SYS_CLOSE, fd as usize) };
        if close_rc < 0 {
            return Err(close_rc);
        }
        Ok(())
    }

    /// Create `.wh.<basename>` whiteout in `upper` (OverlayFS unlink of a lower-only file).
    pub fn create_whiteout(&self, norm_guest: &[u8]) -> Result<(), isize> {
        if !self.overlay_active || eq_bytes(norm_guest, b"/") {
            return Ok(());
        }
        let (parent, base) = split_parent_base(norm_guest);
        self.ensure_upper_dir(parent)?;
        let mut wh = [0u8; PATH_MAX_LEN];
        let mut pos = copy_slice(&mut wh, 0, &self.upper_host[..self.upper_host_len])
            .ok_or(-ENAMETOOLONG)?;
        pos = copy_slice(&mut wh, pos, parent).ok_or(-ENAMETOOLONG)?;
        pos = copy_slice(&mut wh, pos, b"/.wh.").ok_or(-ENAMETOOLONG)?;
        pos = copy_slice(&mut wh, pos, base).ok_or(-ENAMETOOLONG)?;
        if pos >= PATH_MAX_LEN {
            return Err(-ENAMETOOLONG);
        }
        wh[pos] = 0;
        let fd = unsafe {
            sc4(
                SYS_OPENAT,
                AT_FDCWD as usize,
                wh.as_ptr() as usize,
                O_CREAT | O_WRONLY | O_CLOEXEC,
                0o600,
            )
        };
        if fd < 0 {
            return Err(fd);
        }
        unsafe { let _ = sc1(SYS_CLOSE, fd as usize); }
        Ok(())
    }

    /// Remove `.wh.<basename>` in `upper` when creating/renaming over a previously deleted file.
    pub fn clear_whiteout(&self, norm_guest: &[u8]) {
        if !self.overlay_active || eq_bytes(norm_guest, b"/") {
            return;
        }
        let (parent, base) = split_parent_base(norm_guest);
        let mut wh = [0u8; PATH_MAX_LEN];
        let mut pos = match copy_slice(&mut wh, 0, &self.upper_host[..self.upper_host_len]) {
            Some(p) => p,
            None => return,
        };
        pos = match copy_slice(&mut wh, pos, parent) {
            Some(p) => p,
            None => return,
        };
        pos = match copy_slice(&mut wh, pos, b"/.wh.") {
            Some(p) => p,
            None => return,
        };
        pos = match copy_slice(&mut wh, pos, base) {
            Some(p) => p,
            None => return,
        };
        if pos < PATH_MAX_LEN {
            wh[pos] = 0;
            unsafe { let _ = sc3(SYS_UNLINKAT, AT_FDCWD as usize, wh.as_ptr() as usize, 0); }
        }
    }

    /// Create missing parent directories inside `upper` for copy-up / whiteout placement.
    pub fn ensure_upper_dir(&self, rel_dir: &[u8]) -> Result<(), isize> {
        if !self.overlay_active || rel_dir.is_empty() {
            return Ok(());
        }
        let mut path = [0u8; PATH_MAX_LEN];
        let mut pos = copy_slice(&mut path, 0, &self.upper_host[..self.upper_host_len])
            .ok_or(-ENAMETOOLONG)?;
        let mut i = 0;
        while i < rel_dir.len() {
            while i < rel_dir.len() && rel_dir[i] == b'/' {
                i += 1;
            }
            if i >= rel_dir.len() {
                break;
            }
            let start = i;
            while i < rel_dir.len() && rel_dir[i] != b'/' {
                i += 1;
            }
            pos = copy_slice(&mut path, pos, b"/").ok_or(-ENAMETOOLONG)?;
            pos = copy_slice(&mut path, pos, &rel_dir[start..i]).ok_or(-ENAMETOOLONG)?;
            if pos >= PATH_MAX_LEN {
                return Err(-ENAMETOOLONG);
            }
            path[pos] = 0;
            let rc = unsafe { sc3(SYS_MKDIRAT, AT_FDCWD as usize, path.as_ptr() as usize, 0o755) };
            if rc < 0 && rc != -EEXIST {
                return Err(rc);
            }
        }
        Ok(())
    }

    /// Strip the host rootfs (or overlay lower/upper) prefix from a host path returned
    /// by `readlinkat("/proc/*/fd/*")` so the guest sees virtual paths.
    pub fn strip_host_prefix<'a>(&self, host_path: &'a [u8]) -> &'a [u8] {
        for (prefix, len) in [
            (&self.upper_canon, self.upper_canon_len),
            (&self.upper_host, self.upper_host_len),
            (&self.lower_canon, self.lower_canon_len),
            (&self.lower_host, self.lower_host_len),
            (&self.rootfs_host, self.rootfs_host_len),
        ] {
            if len > 0 && starts_with_component(host_path, &prefix[..len]) {
                let rest = &host_path[len..];
                return if rest.is_empty() { b"/" } else { rest };
            }
        }
        host_path
    }
}

/// Resolve the kernel-canonical path of an open directory fd (e.g. Android
/// `/data/user/0/...` -> `/data/data/...`) so `/proc/self/fd/<fd>` comparisons match.
fn readlink_dirfd(fd: i32, out: &mut [u8; PATH_MAX_LEN]) -> usize {
    if fd < 0 {
        return 0;
    }
    let mut fdp = [0u8; 64];
    let mut nbuf = [0u8; 20];
    let ds = fmt_u64(fd as u64, &mut nbuf);
    let prefix = b"/proc/self/fd/";
    let mut pos = 0usize;
    fdp[..prefix.len()].copy_from_slice(prefix);
    pos += prefix.len();
    fdp[pos..pos + ds.len()].copy_from_slice(ds);
    pos += ds.len();
    fdp[pos] = 0;
    let mut tmp = [0u8; PATH_MAX_LEN];
    let n = unsafe {
        sc4(
            SYS_READLINKAT,
            AT_FDCWD as usize,
            fdp.as_ptr() as usize,
            tmp.as_mut_ptr() as usize,
            tmp.len() - 1,
        )
    };
    if n > 0 {
        copy_into_nul(out, &tmp[..n as usize]).unwrap_or(0)
    } else {
        0
    }
}

/// Minimum fd number reserved for relocated internal `O_PATH` dirfds.
pub(crate) const INTERNAL_FD_MIN: i32 = 900;

/// Move `shim-core`'s internal `O_PATH` directory handles out of low fd numbers
/// (`3..899`) so guest `g_spawn`/`dup2` child pipes never collide with them.
fn relocate_internal_fd(fd: i32) -> i32 {
    if fd < 0 {
        return fd;
    }
    let hi = unsafe { sc3(SYS_FCNTL, fd as usize, F_DUPFD_CLOEXEC, INTERNAL_FD_MIN as usize) };
    if hi >= 0 {
        unsafe { let _ = sc1(SYS_CLOSE, fd as usize); }
        hi as i32
    } else {
        fd
    }
}

fn open_dir_opath(path: &[u8]) -> Result<i32, isize> {
    let mut cbuf = [0u8; PATH_MAX_LEN];
    let _ = copy_into_nul(&mut cbuf, path)?;
    let fd = unsafe {
        sc4(
            SYS_OPENAT,
            AT_FDCWD as usize,
            cbuf.as_ptr() as usize,
            O_PATH | O_DIRECTORY | O_CLOEXEC,
            0,
        )
    };
    if fd < 0 {
        Err(fd)
    } else {
        Ok(relocate_internal_fd(fd as i32))
    }
}

pub fn copy_into(dst: &mut [u8; PATH_MAX_LEN], src: &[u8]) -> Result<usize, isize> {
    if src.len() >= PATH_MAX_LEN {
        return Err(-ENAMETOOLONG);
    }
    dst[..src.len()].copy_from_slice(src);
    Ok(src.len())
}

pub fn copy_into_nul<const N: usize>(dst: &mut [u8; N], src: &[u8]) -> Result<usize, isize> {
    if src.len() >= N {
        return Err(-ENAMETOOLONG);
    }
    dst[..src.len()].copy_from_slice(src);
    dst[src.len()] = 0;
    Ok(src.len())
}

fn join_host_path(
    out: &mut [u8; PATH_MAX_LEN],
    base: &[u8],
    mid: &[u8],
    suffix: &[u8],
) -> Result<usize, isize> {
    let mut pos = copy_slice(out, 0, base).ok_or(-ENAMETOOLONG)?;
    // Avoid trailing double slash when joining base + mid + suffix
    while pos > 1 && out[pos - 1] == b'/' {
        pos -= 1;
    }
    pos = copy_slice(out, pos, mid).ok_or(-ENAMETOOLONG)?;
    pos = copy_slice(out, pos, suffix).ok_or(-ENAMETOOLONG)?;
    if pos == 0 {
        out[0] = b'/';
        pos = 1;
    }
    if pos >= PATH_MAX_LEN {
        return Err(-ENAMETOOLONG);
    }
    out[pos] = 0;
    Ok(pos)
}

pub fn starts_with_component(path: &[u8], prefix: &[u8]) -> bool {
    if !starts_with(path, prefix) {
        return false;
    }
    path.len() == prefix.len() || path[prefix.len()] == b'/'
}

/// Normalize `rem` component-by-component onto `out_host[..host_base_len]` and
/// `norm[..norm_base_len]`, collapsing `.` and clamping `..` strictly at the
/// pass-through base so traversal can never pop above `host_base_len`.
fn append_normalized_rem(
    out_host: &mut [u8; PATH_MAX_LEN],
    host_base_len: usize,
    norm: &mut [u8; PATH_MAX_LEN],
    norm_base_len: usize,
    rem: &[u8],
) -> Result<(usize, usize), isize> {
    let mut h_len = host_base_len;
    let mut n_len = norm_base_len;
    let mut i = 0usize;
    while i < rem.len() {
        while i < rem.len() && rem[i] == b'/' {
            i += 1;
        }
        if i >= rem.len() {
            break;
        }
        let start = i;
        while i < rem.len() && rem[i] != b'/' {
            i += 1;
        }
        let comp = &rem[start..i];
        if eq_bytes(comp, b".") {
            continue;
        }
        if eq_bytes(comp, b"..") {
            if h_len > host_base_len {
                while h_len > host_base_len && out_host[h_len - 1] != b'/' {
                    h_len -= 1;
                }
                if h_len > host_base_len {
                    h_len -= 1;
                }
            }
            if n_len > norm_base_len {
                while n_len > norm_base_len && norm[n_len - 1] != b'/' {
                    n_len -= 1;
                }
                if n_len > norm_base_len {
                    n_len -= 1;
                }
            }
            continue;
        }
        if h_len > 0 && out_host[h_len - 1] != b'/' {
            h_len = copy_slice(out_host, h_len, b"/").ok_or(-ENAMETOOLONG)?;
        }
        h_len = copy_slice(out_host, h_len, comp).ok_or(-ENAMETOOLONG)?;
        if n_len > 0 && norm[n_len - 1] != b'/' {
            n_len = copy_slice(norm, n_len, b"/").ok_or(-ENAMETOOLONG)?;
        }
        n_len = copy_slice(norm, n_len, comp).ok_or(-ENAMETOOLONG)?;
    }
    if h_len >= PATH_MAX_LEN || n_len >= PATH_MAX_LEN {
        return Err(-ENAMETOOLONG);
    }
    out_host[h_len] = 0;
    Ok((h_len, n_len))
}

fn has_remaining_components(rem: &[u8]) -> bool {
    let mut i = 0;
    while i < rem.len() {
        if rem[i] != b'/' {
            return true;
        }
        i += 1;
    }
    false
}

fn is_all_digits(bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return false;
    }
    for &b in bytes {
        if !b.is_ascii_digit() {
            return false;
        }
    }
    true
}

fn is_self_pid_or_tid(bytes: &[u8]) -> bool {
    if !is_all_digits(bytes) {
        return false;
    }
    let mut pid = 0u64;
    for &b in bytes {
        pid = pid.saturating_mul(10).saturating_add((b - b'0') as u64);
    }
    let self_pid = unsafe { sc0(SYS_GETPID) };
    let self_tid = unsafe { sc0(SYS_GETTID) };
    (self_pid > 0 && pid == self_pid as u64) || (self_tid > 0 && pid == self_tid as u64)
}

fn is_proc_self_suffix(norm: &[u8], suffix: &[u8], allow_sibling_tid: bool) -> bool {
    if norm.len() <= 6 + suffix.len() || !starts_with(norm, b"/proc/") || !norm.ends_with(suffix) {
        return false;
    }
    let mid = &norm[6..norm.len() - suffix.len()];
    if mid.is_empty() {
        return false;
    }
    if is_self_pid_or_tid(mid) {
        return true;
    }
    // Match `/proc/<self|thread-self|pid|tid>/task/<tid>/<suffix>`.
    const TASK_SEP: &[u8] = b"/task/";
    let mut i = 0usize;
    while i + TASK_SEP.len() < mid.len() {
        if eq_bytes(&mid[i..i + TASK_SEP.len()], TASK_SEP) {
            let owner = &mid[..i];
            let tid_part = &mid[i + TASK_SEP.len()..];
            let owner_ok = eq_bytes(owner, b"self")
                || eq_bytes(owner, b"thread-self")
                || is_self_pid_or_tid(owner);
            let tid_ok = if allow_sibling_tid {
                is_all_digits(tid_part)
            } else {
                is_self_pid_or_tid(tid_part)
            };
            return owner_ok && tid_ok;
        }
        i += 1;
    }
    false
}

pub fn split_parent_base(path: &[u8]) -> (&[u8], &[u8]) {
    let mut end = path.len();
    while end > 1 && path[end - 1] == b'/' {
        end -= 1;
    }
    let trimmed = &path[..end];
    let mut i = trimmed.len();
    while i > 0 {
        i -= 1;
        if trimmed[i] == b'/' {
            return (&trimmed[..i], &trimmed[i + 1..]);
        }
    }
    (b"", trimmed)
}
