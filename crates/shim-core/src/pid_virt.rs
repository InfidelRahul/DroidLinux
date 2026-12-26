//! Virtual PID 1 mapping for running unmodified `systemd --system` on unrooted Android.
//!
//! Uses real kernel `PR_SET_CHILD_SUBREAPER` so orphaned descendants are reparented to
//! the `linuxshim` init process, while translating `pid1_host_pid <-> 1` across
//! `getpid`/`getppid`/`getpgid`/`getsid`/`kill`/`tgkill`/`pidfd_open`/`wait4`/`waitid`
//! and `/proc/1/*` lookups. Zero heap allocations; safe inside `SIGSYS`.

use crate::abi::*;
use crate::fakeroot_bridge::get_shared_pid1_host_pid;
use crate::syscall::*;

/// Per-process PID 1 virtualization state (inherited across COW `fork()` and `execve()`).
pub struct PidVirtState {
    pub enabled: bool,
    pub pid1_host_pid: u32,
}

impl PidVirtState {
    pub const fn new() -> Self {
        Self {
            enabled: false,
            pid1_host_pid: 0,
        }
    }

    pub fn enable(&mut self, host_pid: u32) {
        self.enabled = true;
        self.pid1_host_pid = host_pid;
    }

    #[inline]
    pub fn host_pid1(&self) -> u32 {
        let shared = get_shared_pid1_host_pid();
        if shared != 0 {
            shared
        } else {
            self.pid1_host_pid
        }
    }

    #[inline]
    pub fn real_to_virt(&self, real: isize) -> isize {
        if !self.enabled || real <= 0 {
            return real;
        }
        let p1 = self.host_pid1() as isize;
        if p1 > 0 && real == p1 {
            1
        } else {
            real
        }
    }

    #[inline]
    pub fn virt_to_real(&self, virt: isize) -> isize {
        if !self.enabled || virt <= 0 {
            return virt;
        }
        let p1 = self.host_pid1() as isize;
        if p1 > 0 && virt == 1 {
            p1
        } else {
            virt
        }
    }

    /// Rewrite `/proc/1` or `/proc/1/...` to `/proc/<pid1_host_pid>...` when `pid1` mode is active.
    pub fn rewrite_proc_pid1<'a>(
        &self,
        norm: &[u8],
        out: &'a mut [u8; PATH_MAX_LEN],
    ) -> Option<&'a [u8]> {
        if !self.enabled {
            return None;
        }
        let p1 = self.host_pid1();
        if p1 == 0 || p1 == 1 {
            return None;
        }
        if !eq_bytes(norm, b"/proc/1") && !starts_with(norm, b"/proc/1/") {
            return None;
        }
        let suffix = &norm[b"/proc/1".len()..];
        let mut nbuf = [0u8; 20];
        let pid_s = fmt_u64(p1 as u64, &mut nbuf);
        let p = copy_slice(out, 0, b"/proc/")?;
        let p = copy_slice(out, p, pid_s)?;
        let p = copy_slice(out, p, suffix)?;
        Some(&out[..p])
    }
}

/// Dispatch PID-related syscalls when `pid1_mode` is enabled.
/// Returns `Some(ret)` if handled, `None` for unrelated syscalls.
pub unsafe fn dispatch_pid_syscall(pv: &PidVirtState, nr: usize, a: [usize; 6]) -> Option<isize> {
    if !pv.enabled {
        return None;
    }
    let ret = match nr {
        SYS_GETPID => {
            let real = sc0(SYS_GETPID);
            pv.real_to_virt(real)
        }
        SYS_GETPPID => {
            let me = sc0(SYS_GETPID);
            let p1 = pv.host_pid1() as isize;
            if p1 > 0 && me == p1 {
                0
            } else {
                let real_ppid = sc0(SYS_GETPPID);
                pv.real_to_virt(real_ppid)
            }
        }
        SYS_GETPGID => {
            let target = pv.virt_to_real(a[0] as isize);
            let rc = sc1(SYS_GETPGID, target as usize);
            if rc > 0 { pv.real_to_virt(rc) } else { rc }
        }
        SYS_GETSID => {
            let target = pv.virt_to_real(a[0] as isize);
            let rc = sc1(SYS_GETSID, target as usize);
            if rc > 0 { pv.real_to_virt(rc) } else { rc }
        }
        SYS_KILL => {
            let raw_pid = a[0] as i32 as isize;
            if raw_pid == -1 {
                // Never broadcast signals across Android host PIDs.
                0
            } else {
                let target = if raw_pid > 0 { pv.virt_to_real(raw_pid) } else { raw_pid };
                sc2(SYS_KILL, target as usize, a[1])
            }
        }
        SYS_TGKILL => {
            let tgid = pv.virt_to_real(a[0] as i32 as isize);
            let tid = pv.virt_to_real(a[1] as i32 as isize);
            sc3(SYS_TGKILL, tgid as usize, tid as usize, a[2])
        }
        SYS_PIDFD_OPEN => {
            let target = pv.virt_to_real(a[0] as i32 as isize);
            sc2(SYS_PIDFD_OPEN, target as usize, a[1])
        }
        SYS_WAIT4 => {
            let req_pid = a[0] as i32 as isize;
            let real_pid = if req_pid > 0 { pv.virt_to_real(req_pid) } else { req_pid };
            let rc = sc4(SYS_WAIT4, real_pid as usize, a[1], a[2], a[3]);
            if rc > 0 { pv.real_to_virt(rc) } else { rc }
        }
        SYS_WAITID => {
            let idtype = a[0];
            let real_id = if idtype == P_PID || idtype == P_PGID {
                pv.virt_to_real(a[1] as isize) as usize
            } else {
                a[1]
            };
            let rc = sc5(SYS_WAITID, idtype, real_id, a[2], a[3], a[4]);
            if rc == 0 && a[2] != 0 {
                // Linux aarch64 siginfo_t: _sifields._sigchld.si_pid is at byte offset 16.
                let si_pid_ptr = (a[2] as *mut u8).add(16) as *mut i32;
                let si_pid = core::ptr::read_unaligned(si_pid_ptr) as isize;
                if si_pid > 0 {
                    core::ptr::write_unaligned(si_pid_ptr, pv.real_to_virt(si_pid) as i32);
                }
            }
            rc
        }
        _ => return None,
    };
    Some(ret)
}
