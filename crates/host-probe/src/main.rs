//! DroidLinux Phase 0 host capability probe.
//!
//! Run from both `adb shell` and inside an `untrusted_app` APK context before
//! finalizing `shim-core` seccomp IP-whitelisting and memory-loading assumptions.

#[cfg(not(target_arch = "aarch64"))]
compile_error!("host-probe supports aarch64 Linux/Android targets only");

mod env_probe;
mod mem_exec_probe;
mod seccomp_probe;
mod syscall;

use env_probe::EnvReport;
use mem_exec_probe::{ExecTestResult, MemExecReport};
use seccomp_probe::SeccompReport;

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn opt_str_json(opt: &Option<String>) -> String {
    match opt {
        Some(s) => json_escape(s),
        None => "null".to_string(),
    }
}

fn opt_i32_json(opt: Option<i32>) -> String {
    match opt {
        Some(v) => v.to_string(),
        None => "null".to_string(),
    }
}

fn opt_isize_json(opt: Option<isize>) -> String {
    match opt {
        Some(v) => v.to_string(),
        None => "null".to_string(),
    }
}

fn opt_u32_json(opt: Option<u32>) -> String {
    match opt {
        Some(v) => v.to_string(),
        None => "null".to_string(),
    }
}

fn exec_result_json(r: &ExecTestResult) -> String {
    format!(
        "{{\"status\":{},\"step\":{},\"return_value\":{},\"errno\":{},\"signal\":{},\"detail\":{}}}",
        json_escape(r.status),
        json_escape(r.step_reached),
        opt_u32_json(r.return_value),
        opt_i32_json(r.errno),
        opt_i32_json(r.signal),
        json_escape(&r.detail),
    )
}

fn print_json(env: &EnvReport, seccomp: &SeccompReport, mem: &MemExecReport, ready: bool) {
    let gpus_json: Vec<String> = env
        .gpus
        .iter()
        .map(|g| {
            format!(
                "{{\"path\":{},\"status\":{},\"accessible\":{},\"mode\":{},\"errno\":{},\"detail\":{}}}",
                json_escape(g.path),
                json_escape(g.status),
                g.accessible,
                opt_str_json(&g.mode_octal),
                opt_i32_json(g.errno),
                json_escape(&g.detail),
            )
        })
        .collect();

    println!(
        "{{\n\
         \x20 \"project\": \"DroidLinux\",\n\
         \x20 \"phase\": 0,\n\
         \x20 \"probe_version\": {},\n\
         \x20 \"environment\": {{\n\
         \x20   \"kernel_release\": {},\n\
         \x20   \"selinux_context\": {},\n\
         \x20   \"uid\": {}, \"euid\": {}, \"gid\": {}, \"egid\": {},\n\
         \x20   \"pid\": {}, \"ppid\": {},\n\
         \x20   \"page_size\": {},\n\
         \x20   \"no_new_privs\": {},\n\
         \x20   \"proc_status_seccomp\": {},\n\
         \x20   \"proc_status_no_new_privs\": {}\n\
         \x20 }},\n\
         \x20 \"seccomp\": {{\n\
         \x20   \"status\": {},\n\
         \x20   \"error\": {},\n\
         \x20   \"svc_symbol_addr\": \"0x{:x}\",\n\
         \x20   \"si_call_addr\": \"0x{:x}\",\n\
         \x20   \"uc_mcontext_pc\": \"0x{:x}\",\n\
         \x20   \"si_call_addr_offset\": {},\n\
         \x20   \"uc_pc_offset\": {},\n\
         \x20   \"si_code\": {},\n\
         \x20   \"si_syscall\": {},\n\
         \x20   \"si_arch\": \"0x{:x}\",\n\
         \x20   \"discover_trapped_ok\": {},\n\
         \x20   \"whitelist_offset_used\": {},\n\
         \x20   \"whitelist_allowed_passthrough\": {},\n\
         \x20   \"whitelist_other_svc_trapped\": {},\n\
         \x20   \"other_svc_call_addr_offset\": {},\n\
         \x20   \"wrong_offset_tested\": {},\n\
         \x20   \"wrong_offset_was_trapped\": {}\n\
         \x20 }},\n\
         \x20 \"mem_exec\": {{\n\
         \x20   \"anon_rw_to_rx\": {},\n\
         \x20   \"memfd_exec_private\": {},\n\
         \x20   \"memfd_exec_shared\": {},\n\
         \x20   \"anon_rwx_info\": {}\n\
         \x20 }},\n\
         \x20 \"sysv_ipc\": {{\n\
         \x20   \"status\": {},\n\
         \x20   \"available\": {},\n\
         \x20   \"shmid\": {},\n\
         \x20   \"errno\": {},\n\
         \x20   \"signal\": {},\n\
         \x20   \"roundtrip_ok\": {},\n\
         \x20   \"detail\": {}\n\
         \x20 }},\n\
         \x20 \"opath\": {{\n\
         \x20   \"status\": {},\n\
         \x20   \"ok\": {},\n\
         \x20   \"root_fd_opened\": {},\n\
         \x20   \"relative_open_ok\": {},\n\
         \x20   \"readlink_proc_fd\": {},\n\
         \x20   \"errno\": {},\n\
         \x20   \"detail\": {}\n\
         \x20 }},\n\
         \x20 \"gpu_devices\": [{}],\n\
         \x20 \"phase1_ready\": {}\n\
         }}",
        json_escape(env!("CARGO_PKG_VERSION")),
        json_escape(&env.kernel_release),
        json_escape(&env.selinux_context),
        env.uid,
        env.euid,
        env.gid,
        env.egid,
        env.pid,
        env.ppid,
        env.page_size,
        env.no_new_privs,
        json_escape(&env.status_seccomp),
        json_escape(&env.status_no_new_privs),
        json_escape(seccomp.status),
        opt_str_json(&seccomp.error),
        seccomp.svc_symbol_addr,
        seccomp.si_call_addr,
        seccomp.uc_mcontext_pc,
        seccomp.si_call_addr_offset,
        seccomp.uc_pc_offset,
        seccomp.si_code,
        seccomp.si_syscall,
        seccomp.si_arch,
        seccomp.discover_trapped_ok,
        seccomp.whitelist_offset_used,
        seccomp.whitelist_allowed_passthrough,
        seccomp.whitelist_other_svc_trapped,
        seccomp.other_svc_call_addr_offset,
        seccomp.wrong_offset_tested,
        seccomp.wrong_offset_was_trapped,
        exec_result_json(&mem.anon_rw_to_rx),
        exec_result_json(&mem.memfd_exec_private),
        exec_result_json(&mem.memfd_exec_shared),
        exec_result_json(&mem.anon_rwx_info),
        json_escape(env.sysv_ipc.status),
        env.sysv_ipc.available,
        opt_isize_json(env.sysv_ipc.shmid),
        opt_i32_json(env.sysv_ipc.errno),
        opt_i32_json(env.sysv_ipc.signal),
        env.sysv_ipc.roundtrip_ok,
        json_escape(&env.sysv_ipc.detail),
        json_escape(env.opath.status),
        env.opath.ok,
        env.opath.root_fd_opened,
        env.opath.relative_open_ok,
        opt_str_json(&env.opath.readlink_proc_fd),
        opt_i32_json(env.opath.errno),
        json_escape(&env.opath.detail),
        gpus_json.join(", "),
        ready,
    );
}

fn print_text(env: &EnvReport, seccomp: &SeccompReport, mem: &MemExecReport, ready: bool) {
    println!("=== DroidLinux host-probe (Phase 0, v{}) ===", env!("CARGO_PKG_VERSION"));
    println!();
    println!("[Environment]");
    println!("  kernel:        {}", env.kernel_release);
    println!("  selinux:       {}", env.selinux_context);
    println!(
        "  identity:      uid={} euid={} gid={} egid={} pid={} ppid={}",
        env.uid, env.euid, env.gid, env.egid, env.pid, env.ppid
    );
    println!(
        "  page_size:     {} bytes",
        if env.page_size > 0 { env.page_size.to_string() } else { "unknown".into() }
    );
    println!(
        "  seccomp/nnp:   Seccomp={} NoNewPrivs={} (prctl={})",
        env.status_seccomp, env.status_no_new_privs, env.no_new_privs
    );

    println!();
    println!("[Seccomp IP Offset & Whitelisting]  {}", seccomp.status);
    println!("  svc_symbol:    0x{:x}", seccomp.svc_symbol_addr);
    println!(
        "  si_call_addr:  0x{:x} (delta = {:+} bytes)",
        seccomp.si_call_addr, seccomp.si_call_addr_offset
    );
    println!(
        "  uc_mctx.pc:    0x{:x} (delta = {:+} bytes)",
        seccomp.uc_mcontext_pc, seccomp.uc_pc_offset
    );
    println!(
        "  siginfo:       si_code={} si_syscall={} si_arch=0x{:x}",
        seccomp.si_code, seccomp.si_syscall, seccomp.si_arch
    );
    println!(
        "  discover:      {}",
        if seccomp.discover_trapped_ok { "PASS" } else { "FAIL" }
    );
    println!(
        "  whitelist(+{}): pass_raw={} trap_other={} (other_delta={:+})",
        seccomp.whitelist_offset_used,
        seccomp.whitelist_allowed_passthrough,
        seccomp.whitelist_other_svc_trapped,
        seccomp.other_svc_call_addr_offset
    );
    println!(
        "  wrong(+{}):     trapped={}",
        seccomp.wrong_offset_tested, seccomp.wrong_offset_was_trapped
    );
    if let Some(err) = &seccomp.error {
        println!("  error:         {err}");
    }

    println!();
    println!("[Executable Memory]");
    println!("  anon RW->RX:      {:<8} {}", mem.anon_rw_to_rx.status, mem.anon_rw_to_rx.detail);
    println!(
        "  memfd RX (PRIV):  {:<8} {}",
        mem.memfd_exec_private.status, mem.memfd_exec_private.detail
    );
    println!(
        "  memfd RX (SHRD):  {:<8} {}",
        mem.memfd_exec_shared.status, mem.memfd_exec_shared.detail
    );
    println!("  anon RWX (info):  {:<8} {}", mem.anon_rwx_info.status, mem.anon_rwx_info.detail);

    println!();
    println!("[SysV IPC]");
    println!("  CONFIG_SYSVIPC:   {:<11} {}", env.sysv_ipc.status, env.sysv_ipc.detail);

    println!();
    println!("[O_PATH Traversal]");
    println!("  openat(O_PATH):   {:<8} {}", env.opath.status, env.opath.detail);

    println!();
    println!("[GPU Devices]");
    for g in &env.gpus {
        let mode = g.mode_octal.as_deref().unwrap_or("-");
        println!("  {:<22} {:<11} mode={:<5} {}", g.path, g.status, mode, g.detail);
    }

    let any_gpu = env.gpus.iter().any(|g| g.accessible);
    println!();
    println!("[Summary]");
    println!(
        "  shim-core IP offset:    raw_host_syscall_svc {:+} bytes",
        seccomp.si_call_addr_offset
    );
    println!(
        "  SysV IPC fallback:      {}",
        if env.sysv_ipc.available { "not required (native)" } else { "REQUIRED (fakeroot-shm memfd)" }
    );
    println!(
        "  GPU direct access:      {}",
        if any_gpu { "YES" } else { "NO (check llvmpipe / gpu-host)" }
    );
    println!(
        "  Phase 1 readiness:      {}",
        if ready { "READY" } else { "BLOCKED (inspect FAIL/DENIED items above)" }
    );
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!("Usage: host-probe [--json]");
        return;
    }
    let json_mode = args.iter().any(|a| a == "--json");

    let env = env_probe::run_env_probe();
    let seccomp = seccomp_probe::run_seccomp_probe();
    let mem = mem_exec_probe::run_mem_exec_probe();

    let phase1_ready = seccomp.status == "PASS"
        && mem.anon_rw_to_rx.status == "PASS"
        && env.opath.ok;

    if json_mode {
        print_json(&env, &seccomp, &mem, phase1_ready);
    } else {
        print_text(&env, &seccomp, &mem, phase1_ready);
    }

    if !phase1_ready {
        std::process::exit(1);
    }
}
