//! `#![no_std]` stubs and compat handlers for Android-restricted kernel APIs
//! (seccomp-killed syscalls, sandbox namespace calls, rlimits, mlock, hostname, reboot).

use crate::abi::*;
use crate::syscall::*;

/// Fixed-size virtual hostname stored in `.bss` (inherited across COW `fork()`/`execve()`).
pub struct HostnameState {
    pub buf: [u8; 65],
    pub len: usize,
}

impl HostnameState {
    pub const fn new() -> Self {
        let mut buf = [0u8; 65];
        buf[0] = b'd';
        buf[1] = b'r';
        buf[2] = b'o';
        buf[3] = b'i';
        buf[4] = b'd';
        buf[5] = b'l';
        buf[6] = b'i';
        buf[7] = b'n';
        buf[8] = b'u';
        buf[9] = b'x';
        Self { buf, len: 10 }
    }

    pub fn set(&mut self, src: *const u8, len: usize) -> isize {
        if src.is_null() {
            return -EFAULT;
        }
        if len >= self.buf.len() {
            return -EINVAL;
        }
        let mut i = 0usize;
        while i < len {
            self.buf[i] = unsafe { *src.add(i) };
            i += 1;
        }
        self.buf[len] = 0;
        self.len = len;
        0
    }
}

/// Write a requested reboot/poweroff action into `<run_dir>/power_action` so
/// the Android `DesktopService` shuts down or restarts cleanly.
pub fn write_power_action(run_dir: &[u8], cmd: usize) -> isize {
    let action: &[u8] = match cmd {
        LINUX_REBOOT_CMD_RESTART | LINUX_REBOOT_CMD_RESTART2 => b"reboot\n",
        LINUX_REBOOT_CMD_HALT | LINUX_REBOOT_CMD_POWER_OFF => b"poweroff\n",
        _ => return -EINVAL,
    };
    if !run_dir.is_empty() {
        let mut path = [0u8; PATH_MAX_LEN];
        if let Some(p1) = copy_slice(&mut path, 0, run_dir) {
            if let Some(p2) = copy_slice(&mut path, p1, b"/power_action") {
                if p2 < path.len() {
                    path[p2] = 0;
                    let fd = unsafe {
                        sc4(
                            SYS_OPENAT,
                            AT_FDCWD as usize,
                            path.as_ptr() as usize,
                            O_CREAT | O_WRONLY | O_TRUNC | O_CLOEXEC,
                            0o600,
                        )
                    };
                    if fd >= 0 {
                        unsafe {
                            let _ = sc3(SYS_WRITE, fd as usize, action.as_ptr() as usize, action.len());
                            let _ = sc1(SYS_CLOSE, fd as usize);
                        }
                    }
                }
            }
        }
    }
    unsafe { sc1(SYS_EXIT_GROUP, 0) }
}

/// Handle syscalls blocked by Android Zygote seccomp or unprivileged app SELinux.
/// Returns `Some(ret)` if handled.
pub unsafe fn dispatch_stub_syscall(
    hostname: &mut HostnameState,
    run_dir: &[u8],
    nr: usize,
    a: [usize; 6],
) -> Option<isize> {
    let ret = match nr {
        // Android Zygote seccomp kills these with SIGSYS (sig 31); return clean errno.
        SYS_KEYCTL | SYS_ADD_KEY | SYS_REQUEST_KEY => -ENOSYS,
        SYS_FANOTIFY_INIT => -ENOSYS,
        // Force systemd to fall back to /proc/self/mountinfo instead of statmount/listmount.
        SYS_STATMOUNT | SYS_LISTMOUNT => -ENOSYS,
        // New mount API: force fallback to legacy mount() (already stubbed as 0).
        SYS_FSOPEN | SYS_FSMOUNT | SYS_FSCONFIG | SYS_MOVE_MOUNT | SYS_OPEN_TREE
        | SYS_MOUNT_SETATTR => -ENOSYS,
        SYS_NAME_TO_HANDLE_AT | SYS_OPEN_BY_HANDLE_AT => -EOPNOTSUPP,
        // BPF firewall/cgroup attachment is unavailable without root.
        SYS_BPF => -EPERM,
        SYS_SETHOSTNAME => hostname.set(a[0] as *const u8, a[1]),
        SYS_SETDOMAINNAME => 0,
        SYS_REBOOT => {
            // reboot(magic1, magic2, cmd, arg)
            write_power_action(run_dir, a[2])
        }
        // Android enforces tiny RLIMIT_MEMLOCK for untrusted apps.
        SYS_MLOCK | SYS_MUNLOCK | SYS_MLOCKALL | SYS_MUNLOCKALL | SYS_MLOCK2 => 0,
        SYS_SET_ROBUST_LIST => 0,
        SYS_GET_ROBUST_LIST | SYS_RSEQ => -ENOSYS,
        _ => return None,
    };
    Some(ret)
}
