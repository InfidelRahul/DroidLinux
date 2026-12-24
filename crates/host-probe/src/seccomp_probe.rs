//! Probes `seccomp_data.instruction_pointer` semantics on aarch64 `svc #0`
//! and verifies IP-based whitelisting passes `raw_host_syscall` while trapping
//! all other `svc #0` call sites.

use core::arch::global_asm;
use core::ffi::c_void;
use core::sync::atomic::{AtomicI32, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use crate::syscall::{
    alloc_shared, decode_ret, free_shared, run_in_child, sc0, sc2, sc3, sc4, sc6,
    whitelisted_svc_addr, ChildWait, KernelSigAction, SockFilter, SockFprog, StackT,
    AUDIT_ARCH_AARCH64, MAP_ANONYMOUS, MAP_PRIVATE, PROT_READ, PROT_WRITE, PR_SET_NO_NEW_PRIVS,
    SA_NODEFER, SA_ONSTACK, SA_SIGINFO, SECCOMP_RET_ALLOW, SECCOMP_RET_TRAP,
    SECCOMP_SET_MODE_FILTER, SIGINFO_OFF_ARCH, SIGINFO_OFF_CALL_ADDR, SIGINFO_OFF_SI_CODE,
    SIGINFO_OFF_SYSCALL, SIGSYS, SYS_GETPID, SYS_MMAP, SYS_MUNMAP, SYS_PRCTL, SYS_RT_SIGACTION,
    SYS_SECCOMP, SYS_SECCOMP_CODE, SYS_SIGALTSTACK, UCONTEXT_OFF_PC, UCONTEXT_OFF_REGS,
};

// Classic BPF instruction encodings
const BPF_LD_W_ABS: u16 = 0x20;
const BPF_JMP_JEQ_K: u16 = 0x15;
const BPF_RET_K: u16 = 0x06;

// `struct seccomp_data` offsets on little-endian aarch64
const SECCOMP_OFF_NR: u32 = 0;
const SECCOMP_OFF_ARCH: u32 = 4;
const SECCOMP_OFF_IP_LO: u32 = 8;
const SECCOMP_OFF_IP_HI: u32 = 12;

const SIGALTSTACK_SIZE: usize = 64 * 1024;
const TRAP_SENTINEL: usize = 0x5EC0_0001;

// Separate non-whitelisted `svc #0` site used to confirm trapping.
global_asm!(
    ".text",
    ".balign 16",
    ".global untrusted_getpid",
    ".type untrusted_getpid, %function",
    "untrusted_getpid:",
    "    mov x8, #172", // SYS_getpid
    ".global untrusted_getpid_svc",
    "untrusted_getpid_svc:",
    "    svc #0",
    "    ret",
    ".size untrusted_getpid, .-untrusted_getpid",
);

extern "C" {
    fn untrusted_getpid() -> isize;
    static untrusted_getpid_svc: u8;
}

#[inline(never)]
fn untrusted_svc_addr() -> usize {
    core::ptr::addr_of!(untrusted_getpid_svc) as usize
}

// Signal-handler scratch slots (single-threaded isolated child only; zero heap, zero panic).
static TRAP_COUNT: AtomicU32 = AtomicU32::new(0);
static TRAP_SI_CODE: AtomicI32 = AtomicI32::new(0);
static TRAP_SI_SYSCALL: AtomicI32 = AtomicI32::new(0);
static TRAP_SI_ARCH: AtomicU32 = AtomicU32::new(0);
static TRAP_CALL_ADDR: AtomicUsize = AtomicUsize::new(0);
static TRAP_UC_PC: AtomicU64 = AtomicU64::new(0);

#[inline]
fn reset_trap_state() {
    TRAP_COUNT.store(0, Ordering::Relaxed);
    TRAP_SI_CODE.store(0, Ordering::Relaxed);
    TRAP_SI_SYSCALL.store(0, Ordering::Relaxed);
    TRAP_SI_ARCH.store(0, Ordering::Relaxed);
    TRAP_CALL_ADDR.store(0, Ordering::Relaxed);
    TRAP_UC_PC.store(0, Ordering::Relaxed);
}

extern "C" fn sigsys_handler(_sig: i32, info: *mut u8, uctx: *mut u8) {
    // Safety: kernel passes valid aarch64 siginfo_t and ucontext_t pointers;
    // offsets are verified against NDK/Linux UAPI headers. Zero allocations, zero panics.
    if info.is_null() || uctx.is_null() {
        return;
    }
    unsafe {
        let si_code = core::ptr::read_unaligned(info.add(SIGINFO_OFF_SI_CODE) as *const i32);
        let call_addr = core::ptr::read_unaligned(info.add(SIGINFO_OFF_CALL_ADDR) as *const usize);
        let syscall_nr = core::ptr::read_unaligned(info.add(SIGINFO_OFF_SYSCALL) as *const i32);
        let arch = core::ptr::read_unaligned(info.add(SIGINFO_OFF_ARCH) as *const u32);
        let uc_pc = core::ptr::read_unaligned(uctx.add(UCONTEXT_OFF_PC) as *const u64);

        TRAP_SI_CODE.store(si_code, Ordering::Relaxed);
        TRAP_CALL_ADDR.store(call_addr, Ordering::Relaxed);
        TRAP_SI_SYSCALL.store(syscall_nr, Ordering::Relaxed);
        TRAP_SI_ARCH.store(arch, Ordering::Relaxed);
        TRAP_UC_PC.store(uc_pc, Ordering::Relaxed);
        TRAP_COUNT.fetch_add(1, Ordering::Relaxed);

        // Return sentinel in x0 so caller distinguishes trapped vs host execution.
        core::ptr::write_unaligned(uctx.add(UCONTEXT_OFF_REGS) as *mut u64, TRAP_SENTINEL as u64);
    }
}

unsafe fn install_sigsys_on_altstack() -> Result<usize, i32> {
    let stack_ret = sc6(
        SYS_MMAP,
        0,
        SIGALTSTACK_SIZE,
        PROT_READ | PROT_WRITE,
        MAP_PRIVATE | MAP_ANONYMOUS,
        usize::MAX,
        0,
    );
    let alt_base = decode_ret(stack_ret)?;
    let ss = StackT {
        ss_sp: alt_base as *mut c_void,
        ss_flags: 0,
        _pad: 0,
        ss_size: SIGALTSTACK_SIZE,
    };
    decode_ret(sc2(SYS_SIGALTSTACK, &ss as *const StackT as usize, 0))?;

    let sa = KernelSigAction {
        sa_handler: sigsys_handler as *const () as usize,
        sa_flags: SA_SIGINFO | SA_ONSTACK | SA_NODEFER,
        sa_restorer: 0, // Use kernel vDSO __kernel_rt_sigreturn on aarch64
        sa_mask: 0,
    };
    decode_ret(sc4(
        SYS_RT_SIGACTION,
        SIGSYS,
        &sa as *const KernelSigAction as usize,
        0,
        core::mem::size_of::<u64>(),
    ))?;
    Ok(alt_base)
}

unsafe fn install_filter(filters: &[SockFilter]) -> Result<(), i32> {
    decode_ret(sc4(SYS_PRCTL, PR_SET_NO_NEW_PRIVS, 1, 0, 0))?;
    let prog = SockFprog {
        len: filters.len() as u16,
        filter: filters.as_ptr(),
    };
    decode_ret(sc3(
        SYS_SECCOMP,
        SECCOMP_SET_MODE_FILTER,
        0,
        &prog as *const SockFprog as usize,
    ))?;
    Ok(())
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct DiscoverShared {
    err_step: i32,
    errno: i32,
    expected_pid: isize,
    trapped_ret: isize,
    trap_count: u32,
    si_code: i32,
    si_syscall: i32,
    si_arch: u32,
    svc_addr: usize,
    call_addr: usize,
    uc_pc: u64,
}

extern "C" fn child_discover(arg: *mut u8) -> i32 {
    let out = unsafe { &mut *(arg as *mut DiscoverShared) };
    reset_trap_state();
    unsafe {
        out.expected_pid = sc0(SYS_GETPID);
        out.svc_addr = whitelisted_svc_addr();

        if let Err(e) = install_sigsys_on_altstack() {
            out.err_step = 1;
            out.errno = e;
            return 1;
        }
        let filter = [
            SockFilter { code: BPF_LD_W_ABS, jt: 0, jf: 0, k: SECCOMP_OFF_ARCH },
            SockFilter { code: BPF_JMP_JEQ_K, jt: 1, jf: 0, k: AUDIT_ARCH_AARCH64 },
            SockFilter { code: BPF_RET_K, jt: 0, jf: 0, k: SECCOMP_RET_ALLOW },
            SockFilter { code: BPF_LD_W_ABS, jt: 0, jf: 0, k: SECCOMP_OFF_NR },
            SockFilter { code: BPF_JMP_JEQ_K, jt: 0, jf: 1, k: SYS_GETPID as u32 },
            SockFilter { code: BPF_RET_K, jt: 0, jf: 0, k: SECCOMP_RET_TRAP },
            SockFilter { code: BPF_RET_K, jt: 0, jf: 0, k: SECCOMP_RET_ALLOW },
        ];
        if let Err(e) = install_filter(&filter) {
            out.err_step = 2;
            out.errno = e;
            return 2;
        }

        out.trapped_ret = sc0(SYS_GETPID);
        out.trap_count = TRAP_COUNT.load(Ordering::Relaxed);
        out.si_code = TRAP_SI_CODE.load(Ordering::Relaxed);
        out.si_syscall = TRAP_SI_SYSCALL.load(Ordering::Relaxed);
        out.si_arch = TRAP_SI_ARCH.load(Ordering::Relaxed);
        out.call_addr = TRAP_CALL_ADDR.load(Ordering::Relaxed);
        out.uc_pc = TRAP_UC_PC.load(Ordering::Relaxed);
    }
    0
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct WhitelistShared {
    whitelist_ip: usize,
    err_step: i32,
    errno: i32,
    real_pid: isize,
    allowed_ret: isize,
    allowed_traps: u32,
    blocked_ret: isize,
    blocked_traps: u32,
    blocked_svc_addr: usize,
    blocked_call_addr: usize,
    blocked_uc_pc: u64,
}

extern "C" fn child_whitelist(arg: *mut u8) -> i32 {
    let out = unsafe { &mut *(arg as *mut WhitelistShared) };
    reset_trap_state();
    unsafe {
        out.real_pid = sc0(SYS_GETPID);
        out.blocked_svc_addr = untrusted_svc_addr();
        let alt_base = match install_sigsys_on_altstack() {
            Ok(b) => b,
            Err(e) => {
                out.err_step = 1;
                out.errno = e;
                return 1;
            }
        };

        let ip = out.whitelist_ip as u64;
        let ip_lo = (ip & 0xFFFF_FFFF) as u32;
        let ip_hi = (ip >> 32) as u32;
        let filter = [
            // [0] load arch
            SockFilter { code: BPF_LD_W_ABS, jt: 0, jf: 0, k: SECCOMP_OFF_ARCH },
            // [1] if arch != aarch64 -> [9] ALLOW
            SockFilter { code: BPF_JMP_JEQ_K, jt: 0, jf: 7, k: AUDIT_ARCH_AARCH64 },
            // [2] load IP low 32
            SockFilter { code: BPF_LD_W_ABS, jt: 0, jf: 0, k: SECCOMP_OFF_IP_LO },
            // [3] if ip_lo == allow_lo -> [4], else -> [6]
            SockFilter { code: BPF_JMP_JEQ_K, jt: 0, jf: 2, k: ip_lo },
            // [4] load IP high 32
            SockFilter { code: BPF_LD_W_ABS, jt: 0, jf: 0, k: SECCOMP_OFF_IP_HI },
            // [5] if ip_hi == allow_hi -> [9] ALLOW, else -> [6]
            SockFilter { code: BPF_JMP_JEQ_K, jt: 3, jf: 0, k: ip_hi },
            // [6] load syscall nr
            SockFilter { code: BPF_LD_W_ABS, jt: 0, jf: 0, k: SECCOMP_OFF_NR },
            // [7] if nr == SYS_getpid -> [8] TRAP, else -> [9] ALLOW
            SockFilter { code: BPF_JMP_JEQ_K, jt: 0, jf: 1, k: SYS_GETPID as u32 },
            // [8] TRAP
            SockFilter { code: BPF_RET_K, jt: 0, jf: 0, k: SECCOMP_RET_TRAP },
            // [9] ALLOW
            SockFilter { code: BPF_RET_K, jt: 0, jf: 0, k: SECCOMP_RET_ALLOW },
        ];
        if let Err(e) = install_filter(&filter) {
            out.err_step = 2;
            out.errno = e;
            return 2;
        }

        // Test 1: whitelisted trampoline
        reset_trap_state();
        out.allowed_ret = sc0(SYS_GETPID);
        out.allowed_traps = TRAP_COUNT.load(Ordering::Relaxed);

        // Test 2: non-whitelisted `svc #0` site
        reset_trap_state();
        out.blocked_ret = untrusted_getpid();
        out.blocked_traps = TRAP_COUNT.load(Ordering::Relaxed);
        out.blocked_call_addr = TRAP_CALL_ADDR.load(Ordering::Relaxed);
        out.blocked_uc_pc = TRAP_UC_PC.load(Ordering::Relaxed);

        let _ = sc2(SYS_MUNMAP, alt_base, SIGALTSTACK_SIZE);
    }
    0
}

#[derive(Clone, Debug)]
pub struct SeccompReport {
    pub status: &'static str,
    pub error: Option<String>,
    pub svc_symbol_addr: usize,
    pub si_call_addr: usize,
    pub uc_mcontext_pc: u64,
    pub si_call_addr_offset: isize,
    pub uc_pc_offset: isize,
    pub si_code: i32,
    pub si_syscall: i32,
    pub si_arch: u32,
    pub discover_trapped_ok: bool,
    pub whitelist_offset_used: isize,
    pub whitelist_allowed_passthrough: bool,
    pub whitelist_other_svc_trapped: bool,
    pub other_svc_call_addr_offset: isize,
    pub wrong_offset_tested: isize,
    pub wrong_offset_was_trapped: bool,
}

pub fn run_seccomp_probe() -> SeccompReport {
    let mut report = SeccompReport {
        status: "FAIL",
        error: None,
        svc_symbol_addr: whitelisted_svc_addr(),
        si_call_addr: 0,
        uc_mcontext_pc: 0,
        si_call_addr_offset: 0,
        uc_pc_offset: 0,
        si_code: 0,
        si_syscall: 0,
        si_arch: 0,
        discover_trapped_ok: false,
        whitelist_offset_used: 0,
        whitelist_allowed_passthrough: false,
        whitelist_other_svc_trapped: false,
        other_svc_call_addr_offset: 0,
        wrong_offset_tested: 0,
        wrong_offset_was_trapped: false,
    };

    unsafe {
        // Step 1: discover exact IP offset reported by kernel
        let disc = match alloc_shared::<DiscoverShared>() {
            Ok(p) => p,
            Err(e) => {
                report.error = Some(format!("alloc_shared(discover) failed: errno={e}"));
                return report;
            }
        };
        let wait = run_in_child(child_discover, disc as *mut u8);
        let d = *disc;
        free_shared(disc);

        match wait {
            ChildWait::Exited(0) => {}
            other => {
                report.error = Some(format!(
                    "discover child failed: {other:?}, step={}, errno={}",
                    d.err_step, d.errno
                ));
                return report;
            }
        }

        report.svc_symbol_addr = d.svc_addr;
        report.si_call_addr = d.call_addr;
        report.uc_mcontext_pc = d.uc_pc;
        report.si_call_addr_offset = d.call_addr.wrapping_sub(d.svc_addr) as isize;
        report.uc_pc_offset = (d.uc_pc as usize).wrapping_sub(d.svc_addr) as isize;
        report.si_code = d.si_code;
        report.si_syscall = d.si_syscall;
        report.si_arch = d.si_arch;
        report.discover_trapped_ok = d.trap_count == 1
            && d.trapped_ret == TRAP_SENTINEL as isize
            && d.si_code == SYS_SECCOMP_CODE
            && d.si_syscall == SYS_GETPID as i32
            && d.si_arch == AUDIT_ARCH_AARCH64;

        if !report.discover_trapped_ok {
            report.error = Some(format!(
                "unexpected discover result: traps={}, ret=0x{:x}, si_code={}, nr={}, arch=0x{:x}",
                d.trap_count, d.trapped_ret, d.si_code, d.si_syscall, d.si_arch
            ));
            return report;
        }

        // Step 2: whitelist discovered PC (`call_addr`) and verify pass + trap
        report.whitelist_offset_used = report.si_call_addr_offset;
        let wl = match alloc_shared::<WhitelistShared>() {
            Ok(p) => p,
            Err(e) => {
                report.error = Some(format!("alloc_shared(whitelist) failed: errno={e}"));
                return report;
            }
        };
        (*wl).whitelist_ip = d.call_addr;
        let wait2 = run_in_child(child_whitelist, wl as *mut u8);
        let w = *wl;
        free_shared(wl);

        match wait2 {
            ChildWait::Exited(0) => {}
            other => {
                report.error = Some(format!(
                    "whitelist child failed: {other:?}, step={}, errno={}",
                    w.err_step, w.errno
                ));
                return report;
            }
        }

        report.whitelist_allowed_passthrough =
            w.allowed_traps == 0 && w.allowed_ret == w.real_pid && w.real_pid > 0;
        report.whitelist_other_svc_trapped =
            w.blocked_traps == 1 && w.blocked_ret == TRAP_SENTINEL as isize;
        report.other_svc_call_addr_offset =
            w.blocked_call_addr.wrapping_sub(w.blocked_svc_addr) as isize;

        // Step 3: sensitivity check using the alternate offset (0 vs +4)
        let alt_offset = if report.si_call_addr_offset == 4 { 0 } else { 4 };
        report.wrong_offset_tested = alt_offset;
        let wl_wrong = match alloc_shared::<WhitelistShared>() {
            Ok(p) => p,
            Err(e) => {
                report.error = Some(format!("alloc_shared(wrong_offset) failed: errno={e}"));
                return report;
            }
        };
        (*wl_wrong).whitelist_ip = d.svc_addr.wrapping_add_signed(alt_offset);
        let wait3 = run_in_child(child_whitelist, wl_wrong as *mut u8);
        let ww = *wl_wrong;
        free_shared(wl_wrong);

        if let ChildWait::Exited(0) = wait3 {
            report.wrong_offset_was_trapped =
                ww.allowed_traps == 1 && ww.allowed_ret == TRAP_SENTINEL as isize;
        }

        if report.discover_trapped_ok
            && report.whitelist_allowed_passthrough
            && report.whitelist_other_svc_trapped
            && report.wrong_offset_was_trapped
        {
            report.status = "PASS";
        } else {
            report.error = Some("IP whitelist verification did not satisfy all assertions".into());
        }
    }

    report
}
