//! Connects `fakeroot-shm`'s shared `memfd` metadata arena to `shim-core`'s
//! `SIGSYS` `stat`/`chown`/`chmod`/`mknod` hooks.

use core::sync::atomic::{AtomicPtr, Ordering};

use fakeroot_shm::{create_memfd_arena, map_existing_arena, SharedArena};

use crate::abi::PATH_MAX_LEN;
use crate::handler::ShimState;

static ARENA_PTR: AtomicPtr<SharedArena> = AtomicPtr::new(core::ptr::null_mut());

extern "C" fn hook_stat(
    dev: u64,
    ino: u64,
    uid: *mut u32,
    gid: *mut u32,
    mode: *mut u32,
    rdev: *mut u64,
) -> i32 {
    let ptr = ARENA_PTR.load(Ordering::Acquire);
    if ptr.is_null() {
        return -1;
    }
    let arena = unsafe { &*ptr };
    if let Some(entry) = arena.get(dev, ino) {
        unsafe {
            if !uid.is_null() {
                *uid = entry.uid;
            }
            if !gid.is_null() {
                *gid = entry.gid;
            }
            if !mode.is_null() {
                *mode = entry.mode;
            }
            if !rdev.is_null() {
                *rdev = entry.rdev;
            }
        }
        0
    } else {
        -1
    }
}

extern "C" fn hook_set(
    dev: u64,
    ino: u64,
    uid: u32,
    gid: u32,
    mode: u32,
    rdev: u64,
    mask: u32,
) -> i32 {
    let ptr = ARENA_PTR.load(Ordering::Acquire);
    if ptr.is_null() {
        return -1;
    }
    let arena = unsafe { &mut *ptr };
    if arena.upsert(dev, ino, uid, gid, mode, rdev, mask) {
        0
    } else {
        -1
    }
}

/// Attach a fresh `memfd` arena (optionally preloaded from `fakeroot.bin`) to `state`.
pub fn init_arena(
    state: &mut ShimState,
    existing_fd: Option<i32>,
    persist_path: Option<&[u8]>,
) -> Result<(), isize> {
    let ptr = match existing_fd {
        Some(fd) => map_existing_arena(fd)?,
        None => {
            let (_fd, p) = create_memfd_arena(state.creds.euid, state.creds.egid)?;
            p
        }
    };
    if let Some(path) = persist_path {
        if !path.is_empty() && path.len() < PATH_MAX_LEN {
            let mut cbuf = [0u8; PATH_MAX_LEN];
            cbuf[..path.len()].copy_from_slice(path);
            cbuf[path.len()] = 0;
            // Missing file on first boot is expected; ignore load error.
            let _ = unsafe { (*ptr).load_from_path(&cbuf[..path.len() + 1]) };
        }
    }
    ARENA_PTR.store(ptr, Ordering::Release);
    state.stat_hook = Some(hook_stat);
    state.set_hook = Some(hook_set);
    Ok(())
}

/// Store the host PID mapped to virtual guest PID 1 in the shared arena.
pub fn set_shared_pid1_host_pid(pid: u32) {
    let ptr = ARENA_PTR.load(Ordering::Acquire);
    if !ptr.is_null() {
        unsafe { (*ptr).set_pid1_host_pid(pid) };
    }
}

/// Read the host PID mapped to virtual guest PID 1 from the shared arena.
pub fn get_shared_pid1_host_pid() -> u32 {
    let ptr = ARENA_PTR.load(Ordering::Acquire);
    if ptr.is_null() {
        0
    } else {
        unsafe { (*ptr).pid1_host_pid() }
    }
}

/// Publish `(host_pid -> virt_uid, virt_gid)` into the shared arena for authentic `SO_PEERCRED`.
pub fn set_shared_pid_cred(pid: u32, uid: u32, gid: u32) {
    let ptr = ARENA_PTR.load(Ordering::Acquire);
    if !ptr.is_null() {
        unsafe { (*ptr).set_pid_cred(pid, uid, gid) };
    }
}

/// Look up a peer process's virtual `(uid, gid)` by real host PID.
pub fn get_shared_pid_cred(pid: u32) -> Option<(u32, u32)> {
    let ptr = ARENA_PTR.load(Ordering::Acquire);
    if ptr.is_null() {
        None
    } else {
        unsafe { (*ptr).get_pid_cred(pid) }
    }
}

/// Flush the currently attached `fakeroot-shm` arena to `path` (best effort).
pub fn save_arena(path: &[u8]) -> Result<u32, isize> {
    let ptr = ARENA_PTR.load(Ordering::Acquire);
    if ptr.is_null() || path.is_empty() || path.len() >= PATH_MAX_LEN {
        return Err(-22);
    }
    let mut cbuf = [0u8; PATH_MAX_LEN];
    cbuf[..path.len()].copy_from_slice(path);
    cbuf[path.len()] = 0;
    unsafe { (*ptr).save_to_path(&cbuf[..path.len() + 1]) }
}
