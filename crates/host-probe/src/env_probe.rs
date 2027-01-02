//! Probes SysV IPC (`CONFIG_SYSVIPC`), GPU device node access, `O_PATH`
//! directory traversal, SELinux context, and kernel/process identity.

use crate::syscall::{
    alloc_shared, decode_ret, errno_name, free_shared, run_in_child, sc0, sc1, sc2, sc3, sc4,
    signal_name, ChildWait, Stat, AT_FDCWD, IPC_CREAT, IPC_PRIVATE, IPC_RMID, MAP_FAILED,
    O_CLOEXEC, O_DIRECTORY, O_PATH, O_RDONLY, PR_GET_NO_NEW_PRIVS, SYS_CLOSE, SYS_FSTAT,
    SYS_GETEGID, SYS_GETEUID, SYS_GETGID, SYS_GETPID, SYS_GETPPID, SYS_GETUID, SYS_OPENAT,
    SYS_PRCTL, SYS_READ, SYS_READLINKAT, SYS_SHMAT, SYS_SHMCTL, SYS_SHMDT, SYS_SHMGET, SYS_UNAME,
};

#[derive(Clone, Debug)]
pub struct SysvIpcReport {
    pub status: &'static str,
    pub available: bool,
    pub errno: Option<i32>,
    pub signal: Option<i32>,
    pub shmid: Option<isize>,
    pub roundtrip_ok: bool,
    pub detail: String,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct SysvShared {
    step: u32,
    errno: i32,
    shmid: isize,
    roundtrip_ok: u32,
}

extern "C" fn child_sysv_probe(arg: *mut u8) -> i32 {
    let out = unsafe { &mut *(arg as *mut SysvShared) };
    unsafe {
        out.step = 1; // shmget
        let shmid = match decode_ret(sc3(SYS_SHMGET, IPC_PRIVATE, 4096, IPC_CREAT | 0o600)) {
            Ok(id) => id as isize,
            Err(e) => {
                out.errno = e;
                return 1;
            }
        };
        out.shmid = shmid;

        out.step = 2; // shmat
        let addr_raw = sc3(SYS_SHMAT, shmid as usize, 0, 0);
        if addr_raw == MAP_FAILED || (addr_raw < 0 && addr_raw >= -4095) {
            out.errno = if addr_raw < 0 { (-addr_raw) as i32 } else { 22 };
            let _ = sc3(SYS_SHMCTL, shmid as usize, IPC_RMID, 0);
            return 2;
        }
        let ptr = addr_raw as *mut u32;

        // Write and read back sentinel
        core::ptr::write_volatile(ptr, 0xD101_D1AB);
        let readback = core::ptr::read_volatile(ptr);
        out.roundtrip_ok = u32::from(readback == 0xD101_D1AB);

        out.step = 3; // shmdt
        let _ = sc1(SYS_SHMDT, addr_raw as usize);
        out.step = 4; // shmctl(IPC_RMID)
        let _ = sc3(SYS_SHMCTL, shmid as usize, IPC_RMID, 0);
    }
    0
}

pub fn run_sysv_ipc_probe() -> SysvIpcReport {
    unsafe {
        let shared = match alloc_shared::<SysvShared>() {
            Ok(p) => p,
            Err(e) => {
                return SysvIpcReport {
                    status: "FAIL",
                    available: false,
                    errno: Some(e),
                    signal: None,
                    shmid: None,
                    roundtrip_ok: false,
                    detail: format!("alloc_shared failed: {} (errno={e})", errno_name(e)),
                };
            }
        };
        let wait = run_in_child(child_sysv_probe, shared as *mut u8);
        let s = *shared;
        free_shared(shared);

        match wait {
            ChildWait::Exited(0) if s.roundtrip_ok == 1 => SysvIpcReport {
                status: "AVAILABLE",
                available: true,
                errno: None,
                signal: None,
                shmid: Some(s.shmid),
                roundtrip_ok: true,
                detail: format!("shmget/shmat/shmdt/shmctl succeeded (shmid={})", s.shmid),
            },
            ChildWait::Exited(_) => {
                let status = if s.errno == 38 { "ABSENT" } else { "UNAVAILABLE" };
                let step = match s.step {
                    1 => "shmget",
                    2 => "shmat",
                    3 => "shmdt",
                    4 => "shmctl",
                    _ => "unknown",
                };
                SysvIpcReport {
                    status,
                    available: false,
                    errno: Some(s.errno),
                    signal: None,
                    shmid: (s.shmid > 0).then_some(s.shmid),
                    roundtrip_ok: s.roundtrip_ok == 1,
                    detail: format!(
                        "{step} failed: {} (errno={}) — enable fakeroot-shm SysV IPC fallback",
                        errno_name(s.errno),
                        s.errno
                    ),
                }
            }
            ChildWait::Signaled(sig) => SysvIpcReport {
                status: "SIGNALED",
                available: false,
                errno: None,
                signal: Some(sig),
                shmid: None,
                roundtrip_ok: false,
                detail: format!(
                    "killed by {} (sig={sig}) on SysV IPC — host seccomp blocks it; use fakeroot-shm fallback",
                    signal_name(sig)
                ),
            },
            other => SysvIpcReport {
                status: "FAIL",
                available: false,
                errno: None,
                signal: None,
                shmid: None,
                roundtrip_ok: false,
                detail: format!("sysv child error: {other:?}"),
            },
        }
    }
}

#[derive(Clone, Debug)]
pub struct DeviceAccessResult {
    pub path: &'static str,
    pub status: &'static str,
    pub accessible: bool,
    pub mode_octal: Option<String>,
    pub errno: Option<i32>,
    pub detail: String,
}

fn probe_device_node(path: &'static str) -> DeviceAccessResult {
    let mut cpath = [0u8; 64];
    let bytes = path.as_bytes();
    cpath[..bytes.len()].copy_from_slice(bytes);
    cpath[bytes.len()] = 0;

    unsafe {
        // Test O_RDWR (2) first since Turnip/PanVK/KGSL require read-write access.
        const O_RDWR: usize = 2;
        match decode_ret(sc4(
            SYS_OPENAT,
            AT_FDCWD as usize,
            cpath.as_ptr() as usize,
            O_RDWR | O_CLOEXEC,
            0,
        )) {
            Ok(fd) => {
                let mut st = Stat::default();
                let st_res = decode_ret(sc2(SYS_FSTAT, fd, &mut st as *mut Stat as usize));
                let _ = sc1(SYS_CLOSE, fd);
                let mode_octal = st_res.ok().map(|_| format!("{:o}", st.st_mode & 0o7777));
                DeviceAccessResult {
                    path,
                    status: "OPEN_RDWR",
                    accessible: true,
                    mode_octal,
                    errno: None,
                    detail: "opened read-write".into(),
                }
            }
            Err(e_rw) => {
                // Retry O_RDONLY for diagnostic distinction (EACCES vs ENOENT).
                let ro_res = decode_ret(sc4(
                    SYS_OPENAT,
                    AT_FDCWD as usize,
                    cpath.as_ptr() as usize,
                    O_RDONLY | O_CLOEXEC,
                    0,
                ));
                if let Ok(fd) = ro_res {
                    let mut st = Stat::default();
                    let st_res = decode_ret(sc2(SYS_FSTAT, fd, &mut st as *mut Stat as usize));
                    let _ = sc1(SYS_CLOSE, fd);
                    let mode_octal = st_res.ok().map(|_| format!("{:o}", st.st_mode & 0o7777));
                    DeviceAccessResult {
                        path,
                        status: "OPEN_RDONLY",
                        accessible: false,
                        mode_octal,
                        errno: Some(e_rw),
                        detail: format!(
                            "O_RDWR failed ({} errno={e_rw}), O_RDONLY succeeded",
                            errno_name(e_rw)
                        ),
                    }
                } else {
                    let status = match e_rw {
                        2 => "ABSENT",
                        13 | 1 => "DENIED",
                        _ => "ERROR",
                    };
                    DeviceAccessResult {
                        path,
                        status,
                        accessible: false,
                        mode_octal: None,
                        errno: Some(e_rw),
                        detail: format!("{} (errno={e_rw})", errno_name(e_rw)),
                    }
                }
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct OPathReport {
    pub status: &'static str,
    pub ok: bool,
    pub root_fd_opened: bool,
    pub relative_open_ok: bool,
    pub readlink_proc_fd: Option<String>,
    pub errno: Option<i32>,
    pub detail: String,
}

pub fn run_opath_probe() -> OPathReport {
    let dir_path = b"/system\0";
    let child_rel = b"bin\0";
    unsafe {
        let dir_fd = match decode_ret(sc4(
            SYS_OPENAT,
            AT_FDCWD as usize,
            dir_path.as_ptr() as usize,
            O_PATH | O_DIRECTORY | O_CLOEXEC,
            0,
        )) {
            Ok(fd) => fd,
            Err(e) => {
                // Fall back to /proc if /system is unexpected on a non-Android host.
                let fallback = b"/proc\0";
                match decode_ret(sc4(
                    SYS_OPENAT,
                    AT_FDCWD as usize,
                    fallback.as_ptr() as usize,
                    O_PATH | O_DIRECTORY | O_CLOEXEC,
                    0,
                )) {
                    Ok(fd) => {
                        let _ = sc1(SYS_CLOSE, fd);
                        return OPathReport {
                            status: "PARTIAL",
                            ok: true,
                            root_fd_opened: true,
                            relative_open_ok: false,
                            readlink_proc_fd: None,
                            errno: Some(e),
                            detail: format!(
                                "/system O_PATH failed ({}), /proc O_PATH succeeded",
                                errno_name(e)
                            ),
                        };
                    }
                    Err(e2) => {
                        return OPathReport {
                            status: "FAIL",
                            ok: false,
                            root_fd_opened: false,
                            relative_open_ok: false,
                            readlink_proc_fd: None,
                            errno: Some(e2),
                            detail: format!("openat(O_PATH|O_DIRECTORY) failed: {} (errno={e2})", errno_name(e2)),
                        };
                    }
                }
            }
        };

        // Test relative openat(..., O_PATH | O_DIRECTORY) anchored at dir_fd.
        let rel_res = decode_ret(sc4(
            SYS_OPENAT,
            dir_fd,
            child_rel.as_ptr() as usize,
            O_PATH | O_DIRECTORY | O_CLOEXEC,
            0,
        ));
        let (rel_ok, target_fd, rel_errno) = match rel_res {
            Ok(fd) => (true, fd, None),
            Err(e) => (false, dir_fd, Some(e)),
        };

        // Test readlinkat("/proc/self/fd/<fd>") used by shim-core path diagnostics.
        let proc_link = format!("/proc/self/fd/{target_fd}\0");
        let mut buf = [0u8; 256];
        let link_str = match decode_ret(sc4(
            SYS_READLINKAT,
            AT_FDCWD as usize,
            proc_link.as_ptr() as usize,
            buf.as_mut_ptr() as usize,
            buf.len(),
        )) {
            Ok(n) => Some(String::from_utf8_lossy(&buf[..n]).into_owned()),
            Err(_) => None,
        };

        if rel_ok {
            let _ = sc1(SYS_CLOSE, target_fd);
        }
        let _ = sc1(SYS_CLOSE, dir_fd);

        let ok = rel_ok;
        OPathReport {
            status: if ok { "PASS" } else { "PARTIAL" },
            ok,
            root_fd_opened: true,
            relative_open_ok: rel_ok,
            readlink_proc_fd: link_str.clone(),
            errno: rel_errno,
            detail: match (rel_ok, link_str) {
                (true, Some(l)) => format!("O_PATH openat + relative walk OK -> {l}"),
                (true, None) => "O_PATH openat + relative walk OK (/proc/self/fd readlink unavailable)".into(),
                (false, _) => format!(
                    "root O_PATH OK, relative child failed: {} (errno={})",
                    errno_name(rel_errno.unwrap_or(0)),
                    rel_errno.unwrap_or(0)
                ),
            },
        }
    }
}

fn read_small_file(path: &[u8]) -> Option<String> {
    unsafe {
        let fd = decode_ret(sc4(
            SYS_OPENAT,
            AT_FDCWD as usize,
            path.as_ptr() as usize,
            O_RDONLY | O_CLOEXEC,
            0,
        ))
        .ok()?;
        let mut out = Vec::new();
        let mut buf = [0u8; 1024];
        loop {
            match decode_ret(sc3(SYS_READ, fd, buf.as_mut_ptr() as usize, buf.len())) {
                Ok(0) => break,
                Ok(n) => {
                    out.extend_from_slice(&buf[..n]);
                    if out.len() >= 16384 {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        let _ = sc1(SYS_CLOSE, fd);
        Some(String::from_utf8_lossy(&out).trim_end_matches(['\0', '\n', '\r']).to_string())
    }
}

pub(crate) fn read_page_size_from_auxv() -> usize {
    const AT_PAGESZ: u64 = 6;
    const EINTR: i32 = 4;
    const ENTRY_SIZE: usize = 16;
    unsafe {
        let fd = match decode_ret(sc4(
            SYS_OPENAT,
            AT_FDCWD as usize,
            b"/proc/self/auxv\0".as_ptr() as usize,
            O_RDONLY | O_CLOEXEC,
            0,
        )) {
            Ok(fd) => fd,
            Err(_) => return 0,
        };
        let mut buf = [0u8; 1024];
        let mut filled = 0usize;
        let mut page_size = 0usize;
        'outer: loop {
            let mut eof = false;
            while filled < buf.len() {
                match decode_ret(sc3(
                    SYS_READ,
                    fd,
                    buf[filled..].as_mut_ptr() as usize,
                    buf.len() - filled,
                )) {
                    Ok(0) => {
                        eof = true;
                        break;
                    }
                    Ok(n) => filled += n,
                    Err(EINTR) => continue,
                    Err(_) => {
                        eof = true;
                        break;
                    }
                }
            }
            let complete = (filled / ENTRY_SIZE) * ENTRY_SIZE;
            for chunk in buf[..complete].chunks_exact(ENTRY_SIZE) {
                let mut key_bytes = [0u8; 8];
                let mut val_bytes = [0u8; 8];
                key_bytes.copy_from_slice(&chunk[0..8]);
                val_bytes.copy_from_slice(&chunk[8..16]);
                let key = u64::from_ne_bytes(key_bytes);
                let val = u64::from_ne_bytes(val_bytes);
                if key == AT_PAGESZ {
                    page_size = val as usize;
                    break 'outer;
                }
                if key == 0 {
                    break 'outer;
                }
            }
            if eof {
                break;
            }
            let rem = filled - complete;
            if rem > 0 {
                buf.copy_within(complete..filled, 0);
            }
            filled = rem;
        }
        let _ = sc1(SYS_CLOSE, fd);
        page_size
    }
}

#[derive(Clone, Debug)]
pub struct EnvReport {
    pub kernel_release: String,
    pub selinux_context: String,
    pub uid: isize,
    pub euid: isize,
    pub gid: isize,
    pub egid: isize,
    pub pid: isize,
    pub ppid: isize,
    pub page_size: usize,
    pub no_new_privs: isize,
    pub status_seccomp: String,
    pub status_no_new_privs: String,
    pub gpus: Vec<DeviceAccessResult>,
    pub opath: OPathReport,
    pub sysv_ipc: SysvIpcReport,
}

fn read_kernel_release() -> String {
    if let Some(s) = read_small_file(b"/proc/sys/kernel/osrelease\0") {
        if !s.is_empty() {
            return s;
        }
    }
    // SELinux often blocks /proc/sys/kernel/osrelease in untrusted_app; use uname().
    let mut uts = [0u8; 6 * 65];
    if unsafe { decode_ret(sc1(SYS_UNAME, uts.as_mut_ptr() as usize)) }.is_ok() {
        let release = &uts[2 * 65..3 * 65];
        let end = release.iter().position(|&b| b == 0).unwrap_or(release.len());
        return String::from_utf8_lossy(&release[..end]).into_owned();
    }
    "unknown".to_string()
}

pub fn run_env_probe() -> EnvReport {
    let kernel_release = read_kernel_release();
    let selinux_context =
        read_small_file(b"/proc/self/attr/current\0").unwrap_or_else(|| "unavailable".into());
    let proc_status = read_small_file(b"/proc/self/status\0").unwrap_or_default();

    let mut status_seccomp = "unknown".to_string();
    let mut status_no_new_privs = "unknown".to_string();
    for line in proc_status.lines() {
        if let Some(rest) = line.strip_prefix("Seccomp:") {
            status_seccomp = rest.trim().to_string();
        } else if let Some(rest) = line.strip_prefix("NoNewPrivs:") {
            status_no_new_privs = rest.trim().to_string();
        }
    }

    let (uid, euid, gid, egid, pid, ppid, no_new_privs) = unsafe {
        (
            sc0(SYS_GETUID),
            sc0(SYS_GETEUID),
            sc0(SYS_GETGID),
            sc0(SYS_GETEGID),
            sc0(SYS_GETPID),
            sc0(SYS_GETPPID),
            sc4(SYS_PRCTL, PR_GET_NO_NEW_PRIVS, 0, 0, 0),
        )
    };

    let gpus = vec![
        probe_device_node("/dev/kgsl-3d0"),
        probe_device_node("/dev/mali0"),
        probe_device_node("/dev/dri/renderD128"),
    ];

    EnvReport {
        kernel_release,
        selinux_context,
        uid,
        euid,
        gid,
        egid,
        pid,
        ppid,
        page_size: read_page_size_from_auxv(),
        no_new_privs,
        status_seccomp,
        status_no_new_privs,
        gpus,
        opath: run_opath_probe(),
        sysv_ipc: run_sysv_ipc_probe(),
    }
}
