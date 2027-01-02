//! Probes executable memory transitions (`mmap(RW) -> mprotect(RX)` and
//! `memfd_create -> mmap(PROT_EXEC)`) inside isolated child processes so
//! SELinux denials or faults report cleanly without crashing the probe.

use crate::syscall::{
    alloc_shared, decode_ret, errno_name, flush_icache, free_shared, run_in_child, sc1, sc2, sc3,
    sc6, signal_name, ChildWait, MAP_ANONYMOUS, MAP_PRIVATE, MAP_SHARED, MFD_CLOEXEC, PROT_EXEC,
    PROT_READ, PROT_WRITE, SYS_CLOSE, SYS_FTRUNCATE, SYS_MEMFD_CREATE, SYS_MMAP, SYS_MPROTECT,
    SYS_MUNMAP, SYS_WRITE,
};

// aarch64:
//   movz w0, #42    -> 0x5280_0540
//   ret  (x30)      -> 0xD65F_03C0
const STUB_CODE: [u32; 2] = [0x5280_0540, 0xD65F_03C0];
const EXPECTED_RET: u32 = 42;
const DEFAULT_PAGE_SIZE: usize = 4096;

#[inline]
fn validated_page_size(ps: usize) -> usize {
    if ps >= DEFAULT_PAGE_SIZE && ps.is_power_of_two() {
        ps
    } else {
        DEFAULT_PAGE_SIZE
    }
}

fn detect_page_size() -> usize {
    validated_page_size(crate::env_probe::read_page_size_from_auxv())
}

#[derive(Clone, Debug)]
pub struct ExecTestResult {
    pub status: &'static str,
    pub step_reached: &'static str,
    pub return_value: Option<u32>,
    pub errno: Option<i32>,
    pub signal: Option<i32>,
    pub detail: String,
}

impl ExecTestResult {
    fn from_shared(s: &ExecShared, wait: ChildWait) -> Self {
        let step_name = match s.step {
            0 => "init",
            1 => "mmap_rw",
            2 => "memfd_create",
            3 => "ftruncate",
            4 => "write_stub",
            5 => "mprotect_rx",
            6 => "mmap_rx",
            7 => "call_stub",
            8 => "done",
            _ => "unknown",
        };
        match wait {
            ChildWait::Exited(0) if s.errno == 0 && s.ret_val == EXPECTED_RET => Self {
                status: "PASS",
                step_reached: step_name,
                return_value: Some(s.ret_val),
                errno: None,
                signal: None,
                detail: format!("executed arm64 stub, returned {}", s.ret_val),
            },
            ChildWait::Exited(_) if s.errno != 0 => Self {
                status: "DENIED",
                step_reached: step_name,
                return_value: None,
                errno: Some(s.errno),
                signal: None,
                detail: format!(
                    "{} failed: {} (errno={})",
                    step_name,
                    errno_name(s.errno),
                    s.errno
                ),
            },
            ChildWait::Exited(code) => Self {
                status: "FAIL",
                step_reached: step_name,
                return_value: Some(s.ret_val),
                errno: None,
                signal: None,
                detail: format!(
                    "unexpected exit code={code} at {step_name}, stub_ret={}",
                    s.ret_val
                ),
            },
            ChildWait::Signaled(sig) => Self {
                status: "SIGNALED",
                step_reached: step_name,
                return_value: None,
                errno: None,
                signal: Some(sig),
                detail: format!(
                    "killed by {} (sig={sig}) during {}",
                    signal_name(sig),
                    step_name
                ),
            },
            ChildWait::SpawnFailed(e) => Self {
                status: "FAIL",
                step_reached: "spawn",
                return_value: None,
                errno: Some(e),
                signal: None,
                detail: format!("clone failed: {} (errno={e})", errno_name(e)),
            },
            ChildWait::WaitFailed(e) => Self {
                status: "FAIL",
                step_reached: "wait4",
                return_value: None,
                errno: Some(e),
                signal: None,
                detail: format!("wait4 failed: {} (errno={e})", errno_name(e)),
            },
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ExecShared {
    step: u32,
    errno: i32,
    ret_val: u32,
    map_flags: usize,
    page_size: usize,
}

unsafe fn write_stub(dst: *mut u8) {
    let bytes = core::slice::from_raw_parts(STUB_CODE.as_ptr() as *const u8, STUB_CODE.len() * 4);
    core::ptr::copy_nonoverlapping(bytes.as_ptr(), dst, bytes.len());
    flush_icache(dst as usize, bytes.len());
}

extern "C" fn child_anon_rw_to_rx(arg: *mut u8) -> i32 {
    let out = unsafe { &mut *(arg as *mut ExecShared) };
    let page_size = validated_page_size(out.page_size);
    unsafe {
        out.step = 1; // mmap_rw
        let addr = match decode_ret(sc6(
            SYS_MMAP,
            0,
            page_size,
            PROT_READ | PROT_WRITE,
            MAP_PRIVATE | MAP_ANONYMOUS,
            usize::MAX,
            0,
        )) {
            Ok(a) => a,
            Err(e) => {
                out.errno = e;
                return 1;
            }
        };

        out.step = 4; // write_stub
        write_stub(addr as *mut u8);

        out.step = 5; // mprotect_rx
        if let Err(e) = decode_ret(sc3(SYS_MPROTECT, addr, page_size, PROT_READ | PROT_EXEC)) {
            out.errno = e;
            let _ = sc2(SYS_MUNMAP, addr, page_size);
            return 2;
        }

        out.step = 7; // call_stub
        let f: extern "C" fn() -> u32 = core::mem::transmute(addr);
        out.ret_val = f();
        out.step = 8;
        let _ = sc2(SYS_MUNMAP, addr, page_size);
    }
    0
}

extern "C" fn child_memfd_exec(arg: *mut u8) -> i32 {
    let out = unsafe { &mut *(arg as *mut ExecShared) };
    let page_size = validated_page_size(out.page_size);
    let name = b"droidlinux-probe\0";
    unsafe {
        out.step = 2; // memfd_create
        let fd = match decode_ret(sc2(SYS_MEMFD_CREATE, name.as_ptr() as usize, MFD_CLOEXEC)) {
            Ok(fd) => fd,
            Err(e) => {
                out.errno = e;
                return 1;
            }
        };

        out.step = 3; // ftruncate
        if let Err(e) = decode_ret(sc2(SYS_FTRUNCATE, fd, page_size)) {
            out.errno = e;
            let _ = sc1(SYS_CLOSE, fd);
            return 2;
        }

        out.step = 4; // write_stub
        let raw_bytes = STUB_CODE.as_ptr() as usize;
        let byte_len = STUB_CODE.len() * 4;
        match decode_ret(sc3(SYS_WRITE, fd, raw_bytes, byte_len)) {
            Ok(n) if n == byte_len => {}
            Ok(_) => {
                out.errno = 5; // EIO
                let _ = sc1(SYS_CLOSE, fd);
                return 3;
            }
            Err(e) => {
                out.errno = e;
                let _ = sc1(SYS_CLOSE, fd);
                return 3;
            }
        }

        out.step = 6; // mmap_rx
        let addr = match decode_ret(sc6(
            SYS_MMAP,
            0,
            page_size,
            PROT_READ | PROT_EXEC,
            out.map_flags,
            fd,
            0,
        )) {
            Ok(a) => a,
            Err(e) => {
                out.errno = e;
                let _ = sc1(SYS_CLOSE, fd);
                return 4;
            }
        };
        flush_icache(addr, byte_len);

        out.step = 7; // call_stub
        let f: extern "C" fn() -> u32 = core::mem::transmute(addr);
        out.ret_val = f();
        out.step = 8;

        let _ = sc2(SYS_MUNMAP, addr, page_size);
        let _ = sc1(SYS_CLOSE, fd);
    }
    0
}

extern "C" fn child_anon_rwx(arg: *mut u8) -> i32 {
    let out = unsafe { &mut *(arg as *mut ExecShared) };
    let page_size = validated_page_size(out.page_size);
    unsafe {
        out.step = 6; // mmap_rx (actually RWX)
        let addr = match decode_ret(sc6(
            SYS_MMAP,
            0,
            page_size,
            PROT_READ | PROT_WRITE | PROT_EXEC,
            MAP_PRIVATE | MAP_ANONYMOUS,
            usize::MAX,
            0,
        )) {
            Ok(a) => a,
            Err(e) => {
                out.errno = e;
                return 1;
            }
        };
        out.step = 4;
        write_stub(addr as *mut u8);
        out.step = 7;
        let f: extern "C" fn() -> u32 = core::mem::transmute(addr);
        out.ret_val = f();
        out.step = 8;
        let _ = sc2(SYS_MUNMAP, addr, page_size);
    }
    0
}

#[derive(Clone, Debug)]
pub struct MemExecReport {
    pub anon_rw_to_rx: ExecTestResult,
    pub memfd_exec_private: ExecTestResult,
    pub memfd_exec_shared: ExecTestResult,
    pub anon_rwx_info: ExecTestResult,
}

fn run_exec_child(
    entry: extern "C" fn(*mut u8) -> i32,
    map_flags: usize,
    page_size: usize,
) -> ExecTestResult {
    unsafe {
        let shared = match alloc_shared::<ExecShared>() {
            Ok(p) => p,
            Err(e) => {
                return ExecTestResult {
                    status: "FAIL",
                    step_reached: "alloc_shared",
                    return_value: None,
                    errno: Some(e),
                    signal: None,
                    detail: format!("alloc_shared failed: {} (errno={e})", errno_name(e)),
                };
            }
        };
        (*shared).map_flags = map_flags;
        (*shared).page_size = page_size;
        let wait = run_in_child(entry, shared as *mut u8);
        let snap = *shared;
        free_shared(shared);
        ExecTestResult::from_shared(&snap, wait)
    }
}

pub fn run_mem_exec_probe() -> MemExecReport {
    let page_size = detect_page_size();
    MemExecReport {
        anon_rw_to_rx: run_exec_child(child_anon_rw_to_rx, MAP_PRIVATE | MAP_ANONYMOUS, page_size),
        memfd_exec_private: run_exec_child(child_memfd_exec, MAP_PRIVATE, page_size),
        memfd_exec_shared: run_exec_child(child_memfd_exec, MAP_SHARED, page_size),
        anon_rwx_info: run_exec_child(child_anon_rwx, MAP_PRIVATE | MAP_ANONYMOUS, page_size),
    }
}
