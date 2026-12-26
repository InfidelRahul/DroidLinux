//! Virtual `cgroup v2` filesystem backed by `<run_dir>/cgroup/` for `systemd` PID 1.
//!
//! Unrooted Android denies access to `/sys/fs/cgroup` (`EACCES`). When `--pid1` mode
//! is active, `shim-core` redirects `/sys/fs/cgroup` to `<run_dir>/cgroup/` and seeds
//! standard cgroup v2 control files on boot and on every `mkdirat` inside it.

use crate::abi::*;
use crate::syscall::*;

fn write_file_if_missing(dir_host: &[u8], name: &[u8], contents: &[u8]) {
    let mut path = [0u8; PATH_MAX_LEN];
    let Some(p1) = copy_slice(&mut path, 0, dir_host) else {
        return;
    };
    let p2 = if p1 > 0 && path[p1 - 1] == b'/' {
        p1
    } else {
        match copy_slice(&mut path, p1, b"/") {
            Some(p) => p,
            None => return,
        }
    };
    let Some(p3) = copy_slice(&mut path, p2, name) else {
        return;
    };
    if p3 >= path.len() {
        return;
    }
    path[p3] = 0;
    let fd = unsafe {
        sc4(
            SYS_OPENAT,
            AT_FDCWD as usize,
            path.as_ptr() as usize,
            O_CREAT | O_EXCL | O_WRONLY | O_CLOEXEC,
            0o644,
        )
    };
    if fd >= 0 {
        if !contents.is_empty() {
            unsafe {
                let _ = sc3(SYS_WRITE, fd as usize, contents.as_ptr() as usize, contents.len());
            }
        }
        unsafe {
            let _ = sc1(SYS_CLOSE, fd as usize);
        }
    }
}

/// Seed minimal cgroup v2 control files inside `dir_host` (a directory under `<run_dir>/cgroup`).
pub fn seed_cgroup_dir(dir_host: &[u8], is_root: bool) {
    let _ = unsafe { sc3(SYS_MKDIRAT, AT_FDCWD as usize, dir_host.as_ptr() as usize, 0o755) };
    let dir_trimmed = match dir_host.iter().position(|&b| b == 0) {
        Some(n) => &dir_host[..n],
        None => dir_host,
    };
    write_file_if_missing(dir_trimmed, b"cgroup.controllers", b"");
    write_file_if_missing(dir_trimmed, b"cgroup.subtree_control", b"");
    write_file_if_missing(dir_trimmed, b"cgroup.procs", b"");
    write_file_if_missing(dir_trimmed, b"cgroup.threads", b"");
    write_file_if_missing(dir_trimmed, b"cgroup.events", b"populated 0\nfrozen 0\n");
    write_file_if_missing(dir_trimmed, b"cgroup.type", b"domain\n");
    write_file_if_missing(dir_trimmed, b"cgroup.kill", b"");
    if is_root {
        write_file_if_missing(dir_trimmed, b"cgroup.stat", b"nr_descendants 0\nnr_dying_descendants 0\n");
    } else {
        write_file_if_missing(dir_trimmed, b"memory.current", b"0\n");
        write_file_if_missing(dir_trimmed, b"memory.max", b"max\n");
        write_file_if_missing(dir_trimmed, b"cpu.max", b"max 100000\n");
    }
}

/// Initialize `<run_dir>/cgroup/` root directory before launching `systemd` PID 1.
pub fn init_cgroup_root(run_dir: &[u8]) {
    if run_dir.is_empty() {
        return;
    }
    let mut path = [0u8; PATH_MAX_LEN];
    let Some(p1) = copy_slice(&mut path, 0, run_dir) else {
        return;
    };
    let Some(p2) = copy_slice(&mut path, p1, b"/cgroup") else {
        return;
    };
    if p2 >= path.len() {
        return;
    }
    path[p2] = 0;
    seed_cgroup_dir(&path[..p2 + 1], true);
}

/// Initialize `<run_dir>/guest-run/` (plus `/systemd`, `/dbus`, `/lock`, `/log`, `/shm`)
/// so `systemd` PID 1 starts with a clean runtime directory without mutating rootfs `/run`.
pub fn init_guest_run_root(run_dir: &[u8]) {
    if run_dir.is_empty() {
        return;
    }
    let subdirs: [&[u8]; 7] = [
        b"/guest-run",
        b"/guest-run/systemd",
        b"/guest-run/systemd/system",
        b"/guest-run/dbus",
        b"/guest-run/lock",
        b"/guest-run/log",
        b"/guest-run/user",
    ];
    let mut path = [0u8; PATH_MAX_LEN];
    for sub in subdirs {
        if let Some(p1) = copy_slice(&mut path, 0, run_dir) {
            if let Some(p2) = copy_slice(&mut path, p1, sub) {
                if p2 < path.len() {
                    path[p2] = 0;
                    unsafe {
                        let _ = sc3(SYS_MKDIRAT, AT_FDCWD as usize, path.as_ptr() as usize, 0o755);
                    }
                }
            }
        }
    }
    if let Some(p1) = copy_slice(&mut path, 0, run_dir) {
        if let Some(p2) = copy_slice(&mut path, p1, b"/console.log") {
            if p2 < path.len() {
                path[p2] = 0;
                let fd = unsafe {
                    sc4(
                        SYS_OPENAT,
                        AT_FDCWD as usize,
                        path.as_ptr() as usize,
                        O_CREAT | O_TRUNC | O_WRONLY | O_CLOEXEC,
                        0o644,
                    )
                };
                if fd >= 0 {
                    unsafe { let _ = sc1(SYS_CLOSE, fd as usize); }
                }
            }
        }
    }
}
