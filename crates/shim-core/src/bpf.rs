//! Classic BPF seccomp filter generator for `shim-core`.
//!
//! Filter policy:
//! 1. Verify `arch == AUDIT_ARCH_AARCH64` (else return `-ENOSYS`).
//! 2. Whitelist `raw_host_syscall_svc + 4` (`SECCOMP_RET_ALLOW`).
//! 3. Trap VFS, process, credential, mount, socket bind/connect, and optional SysV IPC syscalls.
//! 4. Default `SECCOMP_RET_ALLOW` so ~95% of Linux syscalls run natively with zero trap cost.

use crate::abi::*;

const BPF_LD_W_ABS: u16 = 0x20;
const BPF_JMP_JEQ_K: u16 = 0x15;
const BPF_JMP_JSET_K: u16 = 0x45;
const BPF_RET_K: u16 = 0x06;

// `struct seccomp_data` offsets on little-endian aarch64
const OFF_NR: u32 = 0;
const OFF_ARCH: u32 = 4;
const OFF_IP_LO: u32 = 8;
const OFF_IP_HI: u32 = 12;
const OFF_ARG0_LO: u32 = 16;
const OFF_ARG1_LO: u32 = 24;
const OFF_ARG2_LO: u32 = 32;

/// Syscalls always trapped by `shim-core`.
pub const TRAPPED_SYSCALLS_CORE: &[usize] = &[
    // VFS / filesystem paths
    SYS_OPENAT,
    SYS_OPENAT2,
    SYS_FACCESSAT,
    SYS_FACCESSAT2,
    SYS_NEWFSTATAT,
    SYS_STATX,
    SYS_FSTAT,
    SYS_GETDENTS64,
    SYS_READLINKAT,
    SYS_MKDIRAT,
    SYS_UNLINKAT,
    SYS_RENAMEAT,
    SYS_RENAMEAT2,
    SYS_LINKAT,
    SYS_SYMLINKAT,
    SYS_MKNODAT,
    SYS_FCHMOD,
    SYS_FCHMODAT,
    SYS_FCHOWN,
    SYS_FCHOWNAT,
    SYS_UTIMENSAT,
    SYS_TRUNCATE,
    SYS_STATFS,
    SYS_FSTATFS,
    SYS_CHDIR,
    SYS_FCHDIR,
    SYS_GETCWD,
    SYS_CHROOT,
    // Process / execution
    SYS_EXECVE,
    SYS_EXECVEAT,
    SYS_EXIT_GROUP,
    // Leave clone/clone3 native (SECCOMP_RET_ALLOW): kernel copies seccomp filter + SIGSYS
    // handler automatically, whereas trapping clone with child_stack != 0 breaks pthread_create.
    // Protect shim-core's SIGSYS handler and 512 KiB sigaltstack from guest overrides,
    // and virtualize prctl(PR_GET_AUXV / PR_GET_NAME) so AT_EXECFN never leaks host_exe.
    SYS_SIGALTSTACK,
    SYS_RT_SIGACTION,
    SYS_RT_SIGPROCMASK,
    SYS_PRCTL,
    SYS_SETRLIMIT,
    SYS_PRLIMIT64,
    // Android enforces tiny RLIMIT_MEMLOCK for untrusted apps; trap mlock* so login/keyring
    // daemons (e.g. greetd, gnome-keyring, gpg-agent) do not fail on unswapped mobile RAM.
    SYS_MLOCK,
    SYS_MUNLOCK,
    SYS_MLOCKALL,
    SYS_MUNLOCKALL,
    SYS_MLOCK2,
    // Virtual credentials / capabilities
    SYS_GETUID,
    SYS_GETEUID,
    SYS_GETGID,
    SYS_GETEGID,
    SYS_GETRESUID,
    SYS_GETRESGID,
    SYS_SETUID,
    SYS_SETGID,
    SYS_SETREUID,
    SYS_SETREGID,
    SYS_SETRESUID,
    SYS_SETRESGID,
    SYS_SETGROUPS,
    SYS_GETGROUPS,
    SYS_CAPGET,
    SYS_CAPSET,
    SYS_UNAME,
    // Network, mount & sandbox namespace tracing
    SYS_BIND,
    SYS_CONNECT,
    SYS_SENDTO,
    SYS_GETSOCKOPT,
    SYS_SENDMSG,
    SYS_RECVMSG,
    SYS_MOUNT,
    SYS_UMOUNT2,
    SYS_PIVOT_ROOT,
    SYS_UNSHARE,
    SYS_SETNS,
    SYS_SECCOMP,
];

/// Syscalls killed by Android Zygote seccomp or unavailable without root, always trapped
/// cleanly so `systemd` and modern Linux tools receive standard errnos instead of `SIGSYS`.
pub const TRAPPED_SYSCALLS_STUBS: &[usize] = &[
    SYS_KEYCTL,
    SYS_ADD_KEY,
    SYS_REQUEST_KEY,
    SYS_FANOTIFY_INIT,
    SYS_STATMOUNT,
    SYS_LISTMOUNT,
    SYS_SETHOSTNAME,
    SYS_SETDOMAINNAME,
    SYS_BPF,
    SYS_FSOPEN,
    SYS_FSMOUNT,
    SYS_FSCONFIG,
    SYS_MOVE_MOUNT,
    SYS_OPEN_TREE,
    SYS_MOUNT_SETATTR,
    SYS_NAME_TO_HANDLE_AT,
    SYS_OPEN_BY_HANDLE_AT,
    SYS_REBOOT,
];

/// PID-translation syscalls trapped only when `--pid1` mode is enabled (zero overhead in hybrid mode).
pub const TRAPPED_SYSCALLS_PID1: &[usize] = &[
    SYS_GETPID,
    SYS_GETPPID,
    SYS_GETPGID,
    SYS_GETSID,
    SYS_KILL,
    SYS_TGKILL,
    SYS_PIDFD_OPEN,
    SYS_WAIT4,
    SYS_WAITID,
    SYS_EPOLL_CTL,
];

/// SysV IPC syscalls trapped when `CONFIG_SYSVIPC` is absent or blocked by Android Zygote seccomp.
pub const TRAPPED_SYSCALLS_SYSV: &[usize] = &[
    SYS_SHMGET,
    SYS_SHMAT,
    SYS_SHMDT,
    SYS_SHMCTL,
];

/// Maximum BPF program capacity required for `build_filter`.
pub const MAX_BPF_INSNS: usize = 160;

/// Build the seccomp-BPF instruction array into `out` and return the instruction count.
/// Returns `None` if `out` is too small.
pub fn build_filter(
    whitelist_ip: u64,
    trap_sysv_ipc: bool,
    pid1_mode: bool,
    out: &mut [SockFilter; MAX_BPF_INSNS],
) -> Option<usize> {
    let sysv_count = if trap_sysv_ipc {
        TRAPPED_SYSCALLS_SYSV.len()
    } else {
        0
    };
    let pid1_count = if pid1_mode {
        TRAPPED_SYSCALLS_PID1.len()
    } else {
        0
    };
    let nr_count = TRAPPED_SYSCALLS_CORE.len() + TRAPPED_SYSCALLS_STUBS.len() + pid1_count + sysv_count;
    // Header: 7 insns ([0..7]), clone3/clone special handling: 6 insns ([7..13]),
    // socket(AF_NETLINK, _, NETLINK_AUDIT|NETLINK_KOBJECT_UEVENT) -> EPROTONOSUPPORT: 6 insns ([13..19]),
    // ioctl(_, TC*S2, _) -> TRAP (Android SELinux denies termios2 ioctls): 6 insns ([19..25]),
    // comparisons: nr_count, trailer: ALLOW, TRAP, ENOSYS, EPROTONOSUPPORT (4 insns)
    let total = 7 + 6 + 6 + 6 + nr_count + 4;
    if total > out.len() {
        return None;
    }

    let ip_lo = (whitelist_ip & 0xFFFF_FFFF) as u32;
    let ip_hi = (whitelist_ip >> 32) as u32;
    let clone_check_idx = 7 + 1;
    let socket_check_idx = 7 + 6;
    let ioctl_check_idx = socket_check_idx + 6;
    let chain_idx = ioctl_check_idx + 6;
    // Place ALLOW immediately after the comparison chain so the final `jf=0`
    // falls through to ALLOW instead of TRAP.
    let allow_idx = chain_idx + nr_count;
    let trap_idx = allow_idx + 1;
    let enosys_idx = trap_idx + 1;
    let eprotonosupport_idx = enosys_idx + 1;

    // [0] Load arch
    out[0] = SockFilter { code: BPF_LD_W_ABS, jt: 0, jf: 0, k: OFF_ARCH };
    // [1] If arch != AUDIT_ARCH_AARCH64 -> ENOSYS
    out[1] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: 0,
        jf: (enosys_idx - 2) as u8,
        k: AUDIT_ARCH_AARCH64,
    };
    // [2] Load instruction_pointer low 32
    out[2] = SockFilter { code: BPF_LD_W_ABS, jt: 0, jf: 0, k: OFF_IP_LO };
    // [3] If ip_lo == expected -> check ip_hi ([4]), else -> load nr ([6])
    out[3] = SockFilter { code: BPF_JMP_JEQ_K, jt: 0, jf: 2, k: ip_lo };
    // [4] Load instruction_pointer high 32
    out[4] = SockFilter { code: BPF_LD_W_ABS, jt: 0, jf: 0, k: OFF_IP_HI };
    // [5] If ip_hi == expected -> ALLOW, else -> load nr ([6])
    out[5] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: (allow_idx - 6) as u8,
        jf: 0,
        k: ip_hi,
    };
    // [6] Load syscall number
    out[6] = SockFilter { code: BPF_LD_W_ABS, jt: 0, jf: 0, k: OFF_NR };
    // [7] If nr == SYS_CLONE3 -> ENOSYS so glibc/bionic fall back to SYS_CLONE.
    out[7] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: (enosys_idx - 8) as u8,
        jf: 0,
        k: SYS_CLONE3 as u32,
    };
    // [8] If nr == SYS_CLONE -> inspect flags in arg0; else jump to socket check ([13]).
    out[clone_check_idx] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: 0,
        jf: (socket_check_idx - (clone_check_idx + 1)) as u8,
        k: SYS_CLONE as u32,
    };
    // [9] Load clone flags (args[0] low 32 bits).
    out[9] = SockFilter { code: BPF_LD_W_ABS, jt: 0, jf: 0, k: OFF_ARG0_LO };
    // [10] If CLONE_THREAD is set (pthread_create) -> ALLOW natively.
    out[10] = SockFilter {
        code: BPF_JMP_JSET_K,
        jt: (allow_idx - 11) as u8,
        jf: 0,
        k: CLONE_THREAD as u32,
    };
    // [11] If CLONE_VM/CLONE_VFORK (without CLONE_THREAD) or CLONE_NEW* is set -> TRAP
    // so handler isolates vfork/posix_spawn and records namespace creation errors.
    out[11] = SockFilter {
        code: BPF_JMP_JSET_K,
        jt: (trap_idx - 12) as u8,
        jf: 0,
        k: (CLONE_VM | CLONE_VFORK | CLONE_NEW_MASK) as u32,
    };
    // [12] Plain fork() -> ALLOW natively.
    out[12] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: (allow_idx - 13) as u8,
        jf: (allow_idx - 13) as u8,
        k: 0,
    };
    // [13] If nr == SYS_SOCKET -> inspect (domain, protocol) so NETLINK_AUDIT returns
    // EPROTONOSUPPORT instead of Android SELinux EACCES (which makes libpam abort with SYSTEM_ERR).
    out[socket_check_idx] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: 0,
        jf: (ioctl_check_idx - (socket_check_idx + 1)) as u8,
        k: SYS_SOCKET as u32,
    };
    // [14] Load socket domain (args[0] low 32 bits).
    out[socket_check_idx + 1] = SockFilter { code: BPF_LD_W_ABS, jt: 0, jf: 0, k: OFF_ARG0_LO };
    // [15] If domain != AF_NETLINK -> ALLOW natively (zero overhead for TCP/UDP/Unix sockets).
    out[socket_check_idx + 2] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: 0,
        jf: (allow_idx - (socket_check_idx + 3)) as u8,
        k: AF_NETLINK as u32,
    };
    // [16] Load socket protocol (args[2] low 32 bits).
    out[socket_check_idx + 3] = SockFilter { code: BPF_LD_W_ABS, jt: 0, jf: 0, k: OFF_ARG2_LO };
    // [17] If protocol == NETLINK_AUDIT -> EPROTONOSUPPORT.
    out[socket_check_idx + 4] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: (eprotonosupport_idx - (socket_check_idx + 5)) as u8,
        jf: 0,
        k: NETLINK_AUDIT,
    };
    // [18] If protocol == NETLINK_KOBJECT_UEVENT -> TRAP (handler returns idle dgram fd for logind).
    out[socket_check_idx + 5] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: (trap_idx - (socket_check_idx + 6)) as u8,
        jf: (allow_idx - (socket_check_idx + 6)) as u8,
        k: NETLINK_KOBJECT_UEVENT,
    };
    // [19] If nr == SYS_IOCTL -> trap only termios2 ioctls blocked by Android 15 SELinux
    // (TCGETS2/TCSETS2/TCSETSW2/TCSETSF2) so all other ioctls run natively with zero trap cost.
    out[ioctl_check_idx] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: 0,
        jf: (chain_idx - (ioctl_check_idx + 1)) as u8,
        k: SYS_IOCTL as u32,
    };
    // [20] Load ioctl request code (args[1] low 32 bits).
    out[ioctl_check_idx + 1] = SockFilter { code: BPF_LD_W_ABS, jt: 0, jf: 0, k: OFF_ARG1_LO };
    // [21..25] Trap TCGETS2/TCSETS2/TCSETSW2/TCSETSF2; allow every other ioctl natively.
    out[ioctl_check_idx + 2] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: (trap_idx - (ioctl_check_idx + 3)) as u8,
        jf: 0,
        k: TCGETS2 as u32,
    };
    out[ioctl_check_idx + 3] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: (trap_idx - (ioctl_check_idx + 4)) as u8,
        jf: 0,
        k: TCSETS2 as u32,
    };
    out[ioctl_check_idx + 4] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: (trap_idx - (ioctl_check_idx + 5)) as u8,
        jf: 0,
        k: TCSETSW2 as u32,
    };
    out[ioctl_check_idx + 5] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: (trap_idx - (ioctl_check_idx + 6)) as u8,
        jf: (allow_idx - (ioctl_check_idx + 6)) as u8,
        k: TCSETSF2 as u32,
    };

    let mut idx = chain_idx;
    for &nr in TRAPPED_SYSCALLS_CORE {
        out[idx] = SockFilter {
            code: BPF_JMP_JEQ_K,
            jt: (trap_idx - (idx + 1)) as u8,
            jf: 0,
            k: nr as u32,
        };
        idx += 1;
    }
    for &nr in TRAPPED_SYSCALLS_STUBS {
        out[idx] = SockFilter {
            code: BPF_JMP_JEQ_K,
            jt: (trap_idx - (idx + 1)) as u8,
            jf: 0,
            k: nr as u32,
        };
        idx += 1;
    }
    if pid1_mode {
        for &nr in TRAPPED_SYSCALLS_PID1 {
            out[idx] = SockFilter {
                code: BPF_JMP_JEQ_K,
                jt: (trap_idx - (idx + 1)) as u8,
                jf: 0,
                k: nr as u32,
            };
            idx += 1;
        }
    }
    if trap_sysv_ipc {
        for &nr in TRAPPED_SYSCALLS_SYSV {
            out[idx] = SockFilter {
                code: BPF_JMP_JEQ_K,
                jt: (trap_idx - (idx + 1)) as u8,
                jf: 0,
                k: nr as u32,
            };
            idx += 1;
        }
    }

    out[allow_idx] = SockFilter { code: BPF_RET_K, jt: 0, jf: 0, k: SECCOMP_RET_ALLOW };
    out[trap_idx] = SockFilter { code: BPF_RET_K, jt: 0, jf: 0, k: SECCOMP_RET_TRAP };
    out[enosys_idx] = SockFilter {
        code: BPF_RET_K,
        jt: 0,
        jf: 0,
        k: SECCOMP_RET_ERRNO | (ENOSYS as u32),
    };
    out[eprotonosupport_idx] = SockFilter {
        code: BPF_RET_K,
        jt: 0,
        jf: 0,
        k: SECCOMP_RET_ERRNO | (EPROTONOSUPPORT as u32),
    };

    Some(total)
}

/// Enable `PR_SET_NO_NEW_PRIVS` and install the built seccomp-BPF filter.
pub unsafe fn install_seccomp(
    whitelist_ip: u64,
    trap_sysv_ipc: bool,
    pid1_mode: bool,
) -> Result<usize, isize> {
    let mut insns = [SockFilter { code: 0, jt: 0, jf: 0, k: 0 }; MAX_BPF_INSNS];
    let len = build_filter(whitelist_ip, trap_sysv_ipc, pid1_mode, &mut insns).ok_or(-EINVAL)?;

    let nnp = crate::syscall::sc4(SYS_PRCTL, PR_SET_NO_NEW_PRIVS, 1, 0, 0);
    if nnp < 0 {
        return Err(nnp);
    }

    let prog = SockFprog {
        len: len as u16,
        filter: insns.as_ptr(),
    };
    let ret = crate::syscall::sc3(
        SYS_SECCOMP,
        SECCOMP_SET_MODE_FILTER,
        0,
        &prog as *const SockFprog as usize,
    );
    if ret < 0 {
        return Err(ret);
    }
    Ok(len)
}
