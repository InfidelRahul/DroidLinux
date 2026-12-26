#![no_std]
#![no_main]

//! `linuxshim` (`liblinuxshim.so`) — `#![no_std]` launcher binary that initializes
//! DroidLinux's VFS, optional OverlayFS, virtual credentials, seccomp-BPF filter,
//! and `SIGSYS` handler, then boots a guest arm64 executable via the userland ELF64 loader.

use core::fmt::Write;
use core::panic::PanicInfo;

use shim_core::abi::*;
use shim_core::cgroup_vfs::{init_cgroup_root, init_guest_run_root};
use shim_core::elf_loader::{load_guest_exec, CredValues, MAX_EXEC_ARGS, MAX_EXEC_ENVS};
use shim_core::fakeroot_bridge::{init_arena, set_shared_pid1_host_pid, set_shared_pid_cred};
use shim_core::handler::{activate_runtime, state_mut};
use shim_core::proc_net::sync_dns_resolv_conf;
use shim_core::syscall::{copy_cstr, copy_slice, cstr_len, eq_bytes, fmt_hex64, fmt_u64, log_stderr, sc0, sc1, sc4};

// Link platform libc solely for CRT startup (`__libc_init`) and leaf `memcpy`/`memset`.
// All syscalls inside `shim-core` go exclusively through `raw_host_syscall`.
#[link(name = "c")]
extern "C" {}

struct PanicStderr {
    buf: [u8; 256],
    len: usize,
}

impl PanicStderr {
    fn new() -> Self {
        Self { buf: [0u8; 256], len: 0 }
    }

    fn flush(&mut self) {
        if self.len > 0 {
            log_stderr(&self.buf[..self.len]);
            self.len = 0;
        }
    }
}

impl Write for PanicStderr {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        for &b in s.as_bytes() {
            if self.len == self.buf.len() {
                self.flush();
            }
            self.buf[self.len] = b;
            self.len += 1;
        }
        Ok(())
    }
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    let mut w = PanicStderr::new();
    let pid = unsafe { shim_core::syscall::sc0(SYS_GETPID) };
    let st = unsafe { state_mut() };
    let comm_len = st.vfs.comm_len.min(15);
    let comm = &st.vfs.comm_guest[..comm_len];
    let _ = w.write_str("linuxshim: fatal panic in no_std runtime (comm=");
    w.flush();
    if !comm.is_empty() {
        log_stderr(comm);
    } else {
        log_stderr(b"?");
    }
    let _ = write!(w, ", pid={pid})");
    if let Some(loc) = info.location() {
        let _ = write!(w, " at {}:{}:{}", loc.file(), loc.line(), loc.column());
    }
    let _ = write!(w, ": {}\n", info.message());
    w.flush();
    unsafe {
        let _ = sc1(SYS_EXIT_GROUP, 127);
        loop {
            core::arch::asm!("brk #0");
        }
    }
}

fn cstr_slice<'a>(ptr: *const u8) -> &'a [u8] {
    unsafe {
        match cstr_len(ptr, PATH_MAX_LEN) {
            Some(n) => core::slice::from_raw_parts(ptr, n),
            None => b"",
        }
    }
}

fn print_usage() {
    log_stderr(
        b"Usage: linuxshim [--root] [--uid N] [--gid N] [--user NAME] [--home PATH] [--shell PATH]\n\
          \x20                 [--env KEY=VAL]... [--rootfs DIR] [--overlay-lower DIR --overlay-upper DIR]\n\
          \x20                 [--run-dir DIR] [--android-dir DIR] [--preload SO] [--box64 BIN]\n\
          \x20                 [--fakeroot-file PATH] [--fakeroot-fd FD]\n\
          \x20                 [--clean-env] [--pid1] [--trace-exec] [--no-sysv-trap] [--sync-dns] -- <guest_cmd> [args...]\n",
    );
}

fn parse_u32(bytes: &[u8]) -> Option<u32> {
    if bytes.is_empty() {
        return None;
    }
    let mut val: u32 = 0;
    for &b in bytes {
        if !b.is_ascii_digit() {
            return None;
        }
        val = val.checked_mul(10)?.checked_add((b - b'0') as u32)?;
    }
    Some(val)
}

#[no_mangle]
pub extern "C" fn main(
    argc: i32,
    argv: *const *const u8,
    envp: *const *const u8,
) -> i32 {
    if argc < 2 || argv.is_null() {
        print_usage();
        return 2;
    }

    let mut root_mode = false;
    let mut trap_sysv = true;
    let mut do_dns_sync = false;
    let mut clean_env = false;
    let mut trace_exec = false;
    let mut trace_syscalls = false;
    let mut pid1_mode = false;
    let mut rootfs_arg: Option<&[u8]> = None;
    let mut lower_arg: Option<&[u8]> = None;
    let mut upper_arg: Option<&[u8]> = None;
    let mut run_dir_arg: Option<&[u8]> = None;
    let mut android_dir_arg: Option<&[u8]> = None;
    let mut preload_arg: Option<&[u8]> = None;
    let mut box64_arg: Option<&[u8]> = None;
    let mut fakeroot_file: Option<&[u8]> = None;
    let mut fakeroot_fd: Option<i32> = None;
    let mut uid_arg: Option<u32> = None;
    let mut gid_arg: Option<u32> = None;
    let mut user_arg: Option<&[u8]> = None;
    let mut home_arg: Option<&[u8]> = None;
    let mut shell_arg: Option<&[u8]> = None;
    let mut extra_envs: [&[u8]; 32] = [&[]; 32];
    let mut extra_env_count = 0usize;
    let mut guest_idx = 0usize;

    let mut i = 1usize;
    while (i as i32) < argc {
        let arg = cstr_slice(unsafe { *argv.add(i) });
        if eq_bytes(arg, b"--") {
            guest_idx = i + 1;
            break;
        } else if eq_bytes(arg, b"--root") {
            root_mode = true;
        } else if eq_bytes(arg, b"--uid") && (i + 1) < argc as usize {
            i += 1;
            uid_arg = parse_u32(cstr_slice(unsafe { *argv.add(i) }));
        } else if eq_bytes(arg, b"--gid") && (i + 1) < argc as usize {
            i += 1;
            gid_arg = parse_u32(cstr_slice(unsafe { *argv.add(i) }));
        } else if eq_bytes(arg, b"--user") && (i + 1) < argc as usize {
            i += 1;
            user_arg = Some(cstr_slice(unsafe { *argv.add(i) }));
        } else if eq_bytes(arg, b"--home") && (i + 1) < argc as usize {
            i += 1;
            home_arg = Some(cstr_slice(unsafe { *argv.add(i) }));
        } else if eq_bytes(arg, b"--shell") && (i + 1) < argc as usize {
            i += 1;
            shell_arg = Some(cstr_slice(unsafe { *argv.add(i) }));
        } else if eq_bytes(arg, b"--env") && (i + 1) < argc as usize {
            i += 1;
            if extra_env_count < extra_envs.len() {
                extra_envs[extra_env_count] = cstr_slice(unsafe { *argv.add(i) });
                extra_env_count += 1;
            }
        } else if eq_bytes(arg, b"--no-sysv-trap") {
            trap_sysv = false;
        } else if eq_bytes(arg, b"--sync-dns") {
            do_dns_sync = true;
        } else if eq_bytes(arg, b"--clean-env") {
            clean_env = true;
        } else if eq_bytes(arg, b"--pid1") {
            pid1_mode = true;
        } else if eq_bytes(arg, b"--trace-exec") {
            trace_exec = true;
        } else if eq_bytes(arg, b"--trace-syscalls") {
            trace_syscalls = true;
        } else if eq_bytes(arg, b"--rootfs") && (i + 1) < argc as usize {
            i += 1;
            rootfs_arg = Some(cstr_slice(unsafe { *argv.add(i) }));
        } else if eq_bytes(arg, b"--overlay-lower") && (i + 1) < argc as usize {
            i += 1;
            lower_arg = Some(cstr_slice(unsafe { *argv.add(i) }));
        } else if eq_bytes(arg, b"--overlay-upper") && (i + 1) < argc as usize {
            i += 1;
            upper_arg = Some(cstr_slice(unsafe { *argv.add(i) }));
        } else if eq_bytes(arg, b"--run-dir") && (i + 1) < argc as usize {
            i += 1;
            run_dir_arg = Some(cstr_slice(unsafe { *argv.add(i) }));
        } else if eq_bytes(arg, b"--android-dir") && (i + 1) < argc as usize {
            i += 1;
            android_dir_arg = Some(cstr_slice(unsafe { *argv.add(i) }));
        } else if eq_bytes(arg, b"--preload") && (i + 1) < argc as usize {
            i += 1;
            preload_arg = Some(cstr_slice(unsafe { *argv.add(i) }));
        } else if eq_bytes(arg, b"--box64") && (i + 1) < argc as usize {
            i += 1;
            box64_arg = Some(cstr_slice(unsafe { *argv.add(i) }));
        } else if eq_bytes(arg, b"--fakeroot-file") && (i + 1) < argc as usize {
            i += 1;
            fakeroot_file = Some(cstr_slice(unsafe { *argv.add(i) }));
        } else if eq_bytes(arg, b"--fakeroot-fd") && (i + 1) < argc as usize {
            i += 1;
            let raw_fd = cstr_slice(unsafe { *argv.add(i) });
            let mut val: i32 = 0;
            for &b in raw_fd {
                if b.is_ascii_digit() {
                    val = val.saturating_mul(10).saturating_add((b - b'0') as i32);
                }
            }
            fakeroot_fd = Some(val);
        } else if eq_bytes(arg, b"-h") || eq_bytes(arg, b"--help") {
            print_usage();
            return 0;
        } else {
            guest_idx = i;
            break;
        }
        i += 1;
    }

    if guest_idx == 0 || guest_idx >= argc as usize {
        print_usage();
        return 2;
    }

    let state = unsafe { state_mut() };
    let guest_uid = uid_arg.unwrap_or(1000);
    let guest_gid = gid_arg.unwrap_or(guest_uid);
    let guest_user = if root_mode {
        b"root".as_slice()
    } else {
        user_arg.unwrap_or(b"user")
    };
    let guest_home = if root_mode {
        b"/root".as_slice()
    } else {
        home_arg.unwrap_or(b"/home/user")
    };
    let guest_shell = shell_arg.unwrap_or(b"/bin/sh");
    if root_mode {
        state.creds.set_root(true);
    } else {
        state.creds.set_ids(guest_uid, guest_gid);
    }
    state.vfs.set_guest_user_dirs(guest_uid, guest_gid, guest_home);
    state.trace_exec = trace_exec;
    state.trace_syscalls = trace_syscalls;
    if trace_exec {
        state.trace_boot_remaining = 32;
    }

    if let (Some(lower), Some(upper)) = (lower_arg, upper_arg) {
        if state.vfs.set_overlay(lower, upper).is_err() {
            log_stderr(b"linuxshim: failed to open overlay lower/upper dirs\n");
            return 3;
        }
    } else if let Some(rootfs) = rootfs_arg {
        if state.vfs.set_rootfs(rootfs).is_err() {
            log_stderr(b"linuxshim: failed to open rootfs dir\n");
            return 3;
        }
    } else {
        log_stderr(b"linuxshim: specify --rootfs or --overlay-lower/--overlay-upper\n");
        return 2;
    }

    if let Some(rd) = run_dir_arg {
        let _ = state.vfs.set_run_dir(rd);
    }
    if let Some(ad) = android_dir_arg {
        let _ = state.vfs.set_android_dir(ad);
    }
    if let Some(pl) = preload_arg {
        state.loader.set_preload(pl);
    }
    if let Some(b64) = box64_arg {
        state.loader.set_box64(b64);
    }
    if fakeroot_fd.is_some() || fakeroot_file.is_some() || pid1_mode {
        if init_arena(state, fakeroot_fd, fakeroot_file).is_err() {
            log_stderr(b"linuxshim: failed to initialize fakeroot-shm arena\n");
            return 3;
        }
    }
    let self_host_pid = unsafe { sc0(SYS_GETPID) } as u32;
    set_shared_pid_cred(self_host_pid, state.creds.euid, state.creds.egid);

    if pid1_mode {
        // Become a real child subreaper so orphaned descendants reparent to virtual PID 1.
        let _ = unsafe { sc4(SYS_PRCTL, PR_SET_CHILD_SUBREAPER, 1, 0, 0) };
        let host_pid = self_host_pid;
        state.pid_virt.enable(host_pid);
        state.vfs.pid1_mode = true;
        state.vfs.pid1_host_pid = host_pid;
        set_shared_pid1_host_pid(host_pid);
        let run_dir = &state.vfs.run_dir_host[..state.vfs.run_dir_len];
        init_cgroup_root(run_dir);
        init_guest_run_root(run_dir);
    }

    // Seed virtual hostname from guest /etc/hostname so uname()/PS1 show the OS hostname.
    if state.vfs.rootfs_host_len > 0 {
        let mut hn_path = [0u8; PATH_MAX_LEN];
        if let Some(p1) = copy_slice(&mut hn_path, 0, &state.vfs.rootfs_host[..state.vfs.rootfs_host_len]) {
            if let Some(p2) = copy_slice(&mut hn_path, p1, b"/etc/hostname") {
                if p2 < hn_path.len() {
                    hn_path[p2] = 0;
                    let fd = unsafe {
                        shim_core::syscall::sc4(
                            SYS_OPENAT,
                            AT_FDCWD as usize,
                            hn_path.as_ptr() as usize,
                            O_RDONLY | O_CLOEXEC,
                            0,
                        )
                    };
                    if fd >= 0 {
                        let mut buf = [0u8; 65];
                        let n = unsafe {
                            shim_core::syscall::sc3(SYS_READ, fd as usize, buf.as_mut_ptr() as usize, 64)
                        };
                        unsafe { let _ = sc1(SYS_CLOSE, fd as usize); }
                        if n > 0 {
                            let mut end = n as usize;
                            while end > 0 && matches!(buf[end - 1], b'\n' | b'\r' | b' ' | b'\t') {
                                end -= 1;
                            }
                            if end > 0 {
                                let _ = state.hostname.set(buf.as_ptr(), end);
                            }
                        }
                    }
                }
            }
        }
    }

    if do_dns_sync {
        sync_dns_resolv_conf(&state.vfs, b"");
    }

    // Ensure host cwd starts inside rootfs so relative host ops stay anchored.
    let _ = unsafe { sc1(SYS_CHDIR, state.vfs.rootfs_host.as_ptr() as usize) };

    let mut guest_argv: [&[u8]; MAX_EXEC_ARGS] = [&[]; MAX_EXEC_ARGS];
    let mut gargc = 0usize;
    while guest_idx + gargc < argc as usize && gargc < MAX_EXEC_ARGS {
        guest_argv[gargc] = cstr_slice(unsafe { *argv.add(guest_idx + gargc) });
        gargc += 1;
    }

    let mut env_slices: [&[u8]; MAX_EXEC_ENVS] = [&[]; MAX_EXEC_ENVS];
    let mut env_count = 0usize;
    let mut home_kv = [0u8; PATH_MAX_LEN];
    let mut user_kv = [0u8; 128];
    let mut logname_kv = [0u8; 128];
    let mut shell_kv = [0u8; PATH_MAX_LEN];
    let mut xdg_kv = [0u8; 64];
    if clean_env {
        // Minimal OS-agnostic POSIX + Android-bridge defaults only; each guest OS owns
        // its desktop, renderer, theme, and service environment via boot.conf or init scripts.
        const BASE_ENV: &[&[u8]] = &[
            b"PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
            b"TERM=xterm-256color",
            b"LANG=C.UTF-8",
            b"WAYLAND_DISPLAY=/run/android-bridge/wayland-0",
        ];
        for &e in BASE_ENV {
            if env_count < MAX_EXEC_ENVS {
                env_slices[env_count] = e;
                env_count += 1;
            }
        }
        if let Some(n) = copy_slice(&mut home_kv, 0, b"HOME=").and_then(|p| copy_slice(&mut home_kv, p, guest_home)) {
            if env_count < MAX_EXEC_ENVS { env_slices[env_count] = &home_kv[..n]; env_count += 1; }
        }
        if let Some(n) = copy_slice(&mut user_kv, 0, b"USER=").and_then(|p| copy_slice(&mut user_kv, p, guest_user)) {
            if env_count < MAX_EXEC_ENVS { env_slices[env_count] = &user_kv[..n]; env_count += 1; }
        }
        if let Some(n) = copy_slice(&mut logname_kv, 0, b"LOGNAME=").and_then(|p| copy_slice(&mut logname_kv, p, guest_user)) {
            if env_count < MAX_EXEC_ENVS { env_slices[env_count] = &logname_kv[..n]; env_count += 1; }
        }
        if let Some(n) = copy_slice(&mut shell_kv, 0, b"SHELL=").and_then(|p| copy_slice(&mut shell_kv, p, guest_shell)) {
            if env_count < MAX_EXEC_ENVS { env_slices[env_count] = &shell_kv[..n]; env_count += 1; }
        }
        let mut ubuf = [0u8; 20];
        let uid_s = fmt_u64(guest_uid as u64, &mut ubuf);
        if let Some(n) = copy_slice(&mut xdg_kv, 0, b"XDG_RUNTIME_DIR=/run/user/").and_then(|p| copy_slice(&mut xdg_kv, p, uid_s)) {
            if env_count < MAX_EXEC_ENVS { env_slices[env_count] = &xdg_kv[..n]; env_count += 1; }
        }
        let mut ei = 0usize;
        while ei < extra_env_count && env_count < MAX_EXEC_ENVS {
            env_slices[env_count] = extra_envs[ei];
            env_count += 1;
            ei += 1;
        }
        if pid1_mode && env_count < MAX_EXEC_ENVS {
            let mut has_container = false;
            let mut ci = 0usize;
            while ci < env_count {
                if env_slices[ci].starts_with(b"container=") {
                    has_container = true;
                    break;
                }
                ci += 1;
            }
            if !has_container {
                env_slices[env_count] = b"container=droidlinux";
                env_count += 1;
            }
        }
    } else if !envp.is_null() {
        let mut env_i = 0usize;
        while env_count < MAX_EXEC_ENVS {
            let p = unsafe { *envp.add(env_i) };
            if p.is_null() {
                break;
            }
            env_i += 1;
            // Skip oversized host-only env vars (e.g. Android BOOTCLASSPATH > 1 KiB).
            let s = cstr_slice(p);
            if !s.is_empty() {
                env_slices[env_count] = s;
                env_count += 1;
            }
        }
    }

    let mut entry_path = [0u8; PATH_MAX_LEN];
    let entry_len = match unsafe { copy_cstr(guest_argv[0].as_ptr(), &mut entry_path) } {
        Ok(n) => n,
        Err(_) => {
            log_stderr(b"linuxshim: invalid guest command path\n");
            return 2;
        }
    };

    // Capture host binary path (e.g. `.../liblinuxshim.so`) before seccomp intercepts readlinkat.
    state.vfs.capture_host_exe();
    if trace_exec {
        log_stderr(b"[linuxshim] host_exe=");
        log_stderr(state.vfs.host_exe());
        log_stderr(b"\n");
        if state.vfs.overlay_active {
            log_stderr(b"[linuxshim] upper_canon=");
            log_stderr(&state.vfs.upper_canon[..state.vfs.upper_canon_len]);
            log_stderr(b" lower_canon=");
            log_stderr(&state.vfs.lower_canon[..state.vfs.lower_canon_len]);
            log_stderr(b"\n");
        } else {
            log_stderr(b"[linuxshim] rootfs_canon=");
            log_stderr(&state.vfs.lower_canon[..state.vfs.lower_canon_len]);
            log_stderr(b"\n");
        }
    }

    // Install SIGSYS handler on 512 KiB sigaltstack + seccomp-BPF filter BEFORE entering guest.
    if unsafe { activate_runtime(trap_sysv, pid1_mode) }.is_err() {
        log_stderr(b"linuxshim: failed to install sigaltstack/seccomp runtime\n");
        return 4;
    }

    let creds = CredValues {
        uid: state.creds.ruid,
        euid: state.creds.euid,
        gid: state.creds.rgid,
        egid: state.creds.egid,
    };

    if trace_exec {
        log_stderr(b"[linuxshim] loading ");
        log_stderr(&entry_path[..entry_len]);
        log_stderr(b"\n");
    }

    let img = match load_guest_exec(
        &mut state.vfs,
        &mut state.loader,
        AT_FDCWD,
        &entry_path[..entry_len],
        &guest_argv[..gargc],
        &env_slices[..env_count],
        creds,
        state.stat_hook,
        true,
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
            if img.suid_applied || img.sgid_applied {
                set_shared_pid_cred(self_host_pid, state.creds.euid, state.creds.egid);
            }
            img
        }
        Err(e) => {
            let mut hbuf = [0u8; 18];
            log_stderr(b"linuxshim: failed to load guest executable (errno=");
            log_stderr(fmt_hex64((-e) as u64, &mut hbuf));
            log_stderr(b"): ");
            log_stderr(&entry_path[..entry_len]);
            log_stderr(b"\n");
            return 127;
        }
    };

    if trace_exec {
        let mut hbuf = [0u8; 18];
        log_stderr(b"[linuxshim] jumping entry=");
        log_stderr(fmt_hex64(img.entry_pc, &mut hbuf));
        log_stderr(b" sp=");
        log_stderr(fmt_hex64(img.stack_sp, &mut hbuf));
        log_stderr(b"\n");
    }

    // Transfer execution directly to loaded arm64 guest image (`_start` or `ld-linux`).
    unsafe {
        core::arch::asm!(
            "mov sp, {sp}",
            "mov x29, xzr",
            "mov x30, xzr",
            "mov x0, xzr",
            "br {entry}",
            sp = in(reg) img.stack_sp,
            entry = in(reg) img.entry_pc,
            options(noreturn)
        );
    }
}
