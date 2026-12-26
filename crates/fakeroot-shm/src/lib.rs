#![no_std]
//! Shared `memfd_create` metadata arena for DroidLinux virtual ownership/mode/rdev.
//!
//! Stores `(st_dev, st_ino) -> (uid, gid, mode, rdev)` in a fixed open-addressing
//! hash table protected by an atomic futex spinlock so concurrent child processes
//! share coherent `fakeroot` state across `fork()`/`execve()`. Zero heap allocations.

#[cfg(not(target_arch = "aarch64"))]
compile_error!("fakeroot-shm targets aarch64 Linux/Android only");

use core::arch::global_asm;
use core::sync::atomic::{AtomicU32, Ordering};

const SYS_OPENAT: usize = 56;
const SYS_CLOSE: usize = 57;
const SYS_READ: usize = 63;
const SYS_WRITE: usize = 64;
const SYS_FTRUNCATE: usize = 46;
const SYS_FUTEX: usize = 98;
const SYS_MUNMAP: usize = 215;
const SYS_MMAP: usize = 222;
const SYS_MEMFD_CREATE: usize = 279;

const AT_FDCWD: usize = (-100isize) as usize;
const O_RDONLY: usize = 0;
const O_WRONLY: usize = 1;
const O_CREAT: usize = 0o100;
const O_TRUNC: usize = 0o1000;
const O_CLOEXEC: usize = 0x80000;
const MFD_CLOEXEC: usize = 0x1;
const PROT_READ: usize = 0x1;
const PROT_WRITE: usize = 0x2;
const MAP_SHARED: usize = 0x1;

// Use non-private futex ops because SharedArena is MAP_SHARED across forked processes.
const FUTEX_WAIT: usize = 0;
const FUTEX_WAKE: usize = 1;

pub const ARENA_MAGIC: [u8; 4] = *b"DLFR";
pub const ARENA_VERSION: u32 = 1;
pub const TABLE_CAPACITY: usize = 4096; // power of two
pub const PID_CRED_CAPACITY: usize = 1024; // power of two
pub const MASK_UID: u32 = 0b0001;
pub const MASK_GID: u32 = 0b0010;
pub const MASK_MODE: u32 = 0b0100;
pub const MASK_RDEV: u32 = 0b1000;

global_asm!(
    ".text",
    ".balign 16",
    ".global dl_fr_syscall",
    ".type dl_fr_syscall, %function",
    "dl_fr_syscall:",
    "    mov x8, x0",
    "    mov x0, x1",
    "    mov x1, x2",
    "    mov x2, x3",
    "    mov x3, x4",
    "    mov x4, x5",
    "    mov x5, x6",
    "    svc #0",
    "    ret",
    ".size dl_fr_syscall, .-dl_fr_syscall",
);

extern "C" {
    fn dl_fr_syscall(
        nr: usize,
        a0: usize,
        a1: usize,
        a2: usize,
        a3: usize,
        a4: usize,
        a5: usize,
    ) -> isize;
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct MetaEntry {
    pub state: u32, // 0 = empty, 1 = occupied
    pub uid: u32,
    pub gid: u32,
    pub mode: u32,
    pub dev: u64,
    pub ino: u64,
    pub rdev: u64,
}

pub const EMPTY_ENTRY: MetaEntry = MetaEntry {
    state: 0,
    uid: 0,
    gid: 0,
    mode: 0,
    dev: 0,
    ino: 0,
    rdev: 0,
};

#[repr(C)]
#[derive(Clone, Copy)]
pub struct PidCredEntry {
    pub pid: u32, // 0 = empty
    pub uid: u32,
    pub gid: u32,
}

pub const EMPTY_PID_CRED: PidCredEntry = PidCredEntry { pid: 0, uid: 0, gid: 0 };

#[repr(C)]
pub struct SharedArena {
    pub magic: [u8; 4],
    pub version: u32,
    pub lock: AtomicU32, // 0 = unlocked, 1 = locked, 2 = contended
    pub count: u32,
    pub capacity: u32,
    pub default_uid: u32,
    pub default_gid: u32,
    pub pid1_host_pid: AtomicU32,
    pub entries: [MetaEntry; TABLE_CAPACITY],
    pub pid_creds: [PidCredEntry; PID_CRED_CAPACITY],
}

pub const ARENA_BYTES: usize = core::mem::size_of::<SharedArena>();

#[inline]
fn hash_dev_ino(dev: u64, ino: u64) -> usize {
    let mut h = dev.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ ino.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    h ^= h >> 30;
    h = h.wrapping_mul(0x94D0_49BB_1331_11EB);
    h ^= h >> 31;
    (h as usize) & (TABLE_CAPACITY - 1)
}

#[inline]
fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    let mut i = 0;
    while i < data.len() {
        crc ^= data[i] as u32;
        let mut b = 0;
        while b < 8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            b += 1;
        }
        i += 1;
    }
    !crc
}

impl SharedArena {
    pub fn init_in_place(&mut self, default_uid: u32, default_gid: u32) {
        self.magic = ARENA_MAGIC;
        self.version = ARENA_VERSION;
        self.lock = AtomicU32::new(0);
        self.count = 0;
        self.capacity = TABLE_CAPACITY as u32;
        self.default_uid = default_uid;
        self.default_gid = default_gid;
        self.pid1_host_pid = AtomicU32::new(0);
        let mut i = 0;
        while i < TABLE_CAPACITY {
            self.entries[i] = EMPTY_ENTRY;
            i += 1;
        }
        let mut k = 0;
        while k < PID_CRED_CAPACITY {
            self.pid_creds[k] = EMPTY_PID_CRED;
            k += 1;
        }
    }

    #[inline]
    fn acquire(&self) {
        if self
            .lock
            .compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            return;
        }
        let mut spins = 0u32;
        loop {
            if self.lock.swap(2, Ordering::Acquire) == 0 {
                return;
            }
            spins += 1;
            if spins > 64 {
                unsafe {
                    let _ = dl_fr_syscall(
                        SYS_FUTEX,
                        &self.lock as *const AtomicU32 as usize,
                        FUTEX_WAIT,
                        2,
                        0,
                        0,
                        0,
                    );
                }
                spins = 0;
            } else {
                core::hint::spin_loop();
            }
        }
    }

    #[inline]
    fn release(&self) {
        if self.lock.swap(0, Ordering::Release) == 2 {
            unsafe {
                let _ = dl_fr_syscall(
                    SYS_FUTEX,
                    &self.lock as *const AtomicU32 as usize,
                    FUTEX_WAKE,
                    1,
                    0,
                    0,
                    0,
                );
            }
        }
    }

    #[inline]
    pub fn set_pid1_host_pid(&self, pid: u32) {
        self.pid1_host_pid.store(pid, Ordering::Release);
    }

    #[inline]
    pub fn pid1_host_pid(&self) -> u32 {
        self.pid1_host_pid.load(Ordering::Acquire)
    }

    pub fn set_pid_cred(&mut self, pid: u32, uid: u32, gid: u32) {
        if pid == 0 {
            return;
        }
        self.acquire();
        let start = (pid.wrapping_mul(0x9E37_79B1) as usize) & (PID_CRED_CAPACITY - 1);
        let mut i = 0;
        let mut empty_slot = None;
        while i < PID_CRED_CAPACITY {
            let idx = (start + i) & (PID_CRED_CAPACITY - 1);
            if self.pid_creds[idx].pid == pid {
                self.pid_creds[idx].uid = uid;
                self.pid_creds[idx].gid = gid;
                self.release();
                return;
            }
            if self.pid_creds[idx].pid == 0 && empty_slot.is_none() {
                empty_slot = Some(idx);
            }
            i += 1;
        }
        let slot = empty_slot.unwrap_or(start);
        self.pid_creds[slot] = PidCredEntry { pid, uid, gid };
        self.release();
    }

    pub fn get_pid_cred(&self, pid: u32) -> Option<(u32, u32)> {
        if pid == 0 {
            return None;
        }
        self.acquire();
        let start = (pid.wrapping_mul(0x9E37_79B1) as usize) & (PID_CRED_CAPACITY - 1);
        let mut i = 0;
        let mut res = None;
        while i < PID_CRED_CAPACITY {
            let idx = (start + i) & (PID_CRED_CAPACITY - 1);
            let e = self.pid_creds[idx];
            if e.pid == pid {
                res = Some((e.uid, e.gid));
                break;
            }
            i += 1;
        }
        self.release();
        res
    }

    /// Look up stored virtual metadata for `(dev, ino)`.
    pub fn get(&self, dev: u64, ino: u64) -> Option<MetaEntry> {
        self.acquire();
        let mut idx = hash_dev_ino(dev, ino);
        let mut found = None;
        let mut probes = 0usize;
        while probes < TABLE_CAPACITY {
            let e = self.entries[idx];
            if e.state == 0 {
                break;
            }
            if e.dev == dev && e.ino == ino {
                found = Some(e);
                break;
            }
            idx = (idx + 1) & (TABLE_CAPACITY - 1);
            probes += 1;
        }
        self.release();
        found
    }

    /// Insert or update virtual metadata fields selected by `mask` (`MASK_*`).
    pub fn upsert(
        &mut self,
        dev: u64,
        ino: u64,
        uid: u32,
        gid: u32,
        mode: u32,
        rdev: u64,
        mask: u32,
    ) -> bool {
        self.acquire();
        let mut idx = hash_dev_ino(dev, ino);
        let mut ok = false;
        let mut probes = 0usize;
        while probes < TABLE_CAPACITY {
            let e = &mut self.entries[idx];
            if e.state == 0 {
                e.state = 1;
                e.dev = dev;
                e.ino = ino;
                e.uid = if (mask & MASK_UID) != 0 { uid } else { self.default_uid };
                e.gid = if (mask & MASK_GID) != 0 { gid } else { self.default_gid };
                // Leave mode as 0 when MASK_MODE is unset so chown() never overwrites
                // a directory or symlink's real kernel S_IFMT with S_IFREG (0o100644).
                e.mode = if (mask & MASK_MODE) != 0 { mode } else { 0 };
                e.rdev = if (mask & MASK_RDEV) != 0 { rdev } else { 0 };
                self.count = self.count.saturating_add(1);
                ok = true;
                break;
            }
            if e.dev == dev && e.ino == ino {
                if (mask & MASK_UID) != 0 {
                    e.uid = uid;
                }
                if (mask & MASK_GID) != 0 {
                    e.gid = gid;
                }
                if (mask & MASK_MODE) != 0 {
                    e.mode = mode;
                }
                if (mask & MASK_RDEV) != 0 {
                    e.rdev = rdev;
                }
                ok = true;
                break;
            }
            idx = (idx + 1) & (TABLE_CAPACITY - 1);
            probes += 1;
        }
        self.release();
        ok
    }

    /// Persist occupied entries to a NUL-terminated path (`files/fakeroot.bin`).
    /// File format: `[magic:4][version:4][count:4][crc32:4][entries: count * sizeof(MetaEntry)]`.
    pub fn save_to_path(&self, path_nul: &[u8]) -> Result<u32, isize> {
        let fd = unsafe {
            dl_fr_syscall(
                SYS_OPENAT,
                AT_FDCWD,
                path_nul.as_ptr() as usize,
                O_CREAT | O_WRONLY | O_TRUNC | O_CLOEXEC,
                0o600,
                0,
                0,
            )
        };
        if fd < 0 {
            return Err(fd);
        }
        self.acquire();
        let entry_size = core::mem::size_of::<MetaEntry>();
        let mut header = [0u8; 16];
        header[0..4].copy_from_slice(&ARENA_MAGIC);
        header[4..8].copy_from_slice(&ARENA_VERSION.to_le_bytes());

        // Write placeholder header first, then stream occupied entries while computing CRC32.
        let mut crc = 0xFFFF_FFFFu32;
        let mut written_count = 0u32;
        unsafe {
            let _ = dl_fr_syscall(SYS_WRITE, fd as usize, header.as_ptr() as usize, 16, 0, 0, 0);
        }
        let mut i = 0;
        while i < TABLE_CAPACITY {
            let e = &self.entries[i];
            if e.state == 1 {
                let raw = unsafe {
                    core::slice::from_raw_parts(e as *const MetaEntry as *const u8, entry_size)
                };
                // Fold into running CRC32
                let mut j = 0;
                while j < raw.len() {
                    crc ^= raw[j] as u32;
                    let mut b = 0;
                    while b < 8 {
                        let m = (crc & 1).wrapping_neg();
                        crc = (crc >> 1) ^ (0xEDB8_8320 & m);
                        b += 1;
                    }
                    j += 1;
                }
                let w = unsafe {
                    dl_fr_syscall(SYS_WRITE, fd as usize, raw.as_ptr() as usize, raw.len(), 0, 0, 0)
                };
                if w != raw.len() as isize {
                    self.release();
                    unsafe { let _ = dl_fr_syscall(SYS_CLOSE, fd as usize, 0, 0, 0, 0, 0); }
                    return Err(if w < 0 { w } else { -5 });
                }
                written_count += 1;
            }
            i += 1;
        }
        self.release();

        // Seek back to 0 and patch count + CRC32 (via lseek=62).
        header[8..12].copy_from_slice(&written_count.to_le_bytes());
        header[12..16].copy_from_slice(&(!crc).to_le_bytes());
        unsafe {
            let _ = dl_fr_syscall(62, fd as usize, 0, 0, 0, 0, 0); // SYS_lseek SEEK_SET
            let _ = dl_fr_syscall(SYS_WRITE, fd as usize, header.as_ptr() as usize, 16, 0, 0, 0);
            let _ = dl_fr_syscall(SYS_CLOSE, fd as usize, 0, 0, 0, 0, 0);
        }
        Ok(written_count)
    }

    /// Load entries from `files/fakeroot.bin`, validating magic, version, and CRC32.
    pub fn load_from_path(&mut self, path_nul: &[u8]) -> Result<u32, isize> {
        let fd = unsafe {
            dl_fr_syscall(
                SYS_OPENAT,
                AT_FDCWD,
                path_nul.as_ptr() as usize,
                O_RDONLY | O_CLOEXEC,
                0,
                0,
                0,
            )
        };
        if fd < 0 {
            return Err(fd);
        }
        let mut header = [0u8; 16];
        let hn = unsafe { dl_fr_syscall(SYS_READ, fd as usize, header.as_mut_ptr() as usize, 16, 0, 0, 0) };
        if hn != 16 {
            unsafe { let _ = dl_fr_syscall(SYS_CLOSE, fd as usize, 0, 0, 0, 0, 0); }
            return Err(-22);
        }
        if header[0..4] != ARENA_MAGIC
            || u32::from_le_bytes([header[4], header[5], header[6], header[7]]) != ARENA_VERSION
        {
            unsafe { let _ = dl_fr_syscall(SYS_CLOSE, fd as usize, 0, 0, 0, 0, 0); }
            return Err(-22);
        }
        let count = u32::from_le_bytes([header[8], header[9], header[10], header[11]]);
        let expected_crc = u32::from_le_bytes([header[12], header[13], header[14], header[15]]);
        if count as usize > TABLE_CAPACITY {
            unsafe { let _ = dl_fr_syscall(SYS_CLOSE, fd as usize, 0, 0, 0, 0, 0); }
            return Err(-22);
        }

        let entry_size = core::mem::size_of::<MetaEntry>();
        let mut crc = 0xFFFF_FFFFu32;
        let mut loaded = 0u32;
        let mut buf = [0u8; core::mem::size_of::<MetaEntry>()];
        let mut i = 0u32;
        while i < count {
            let rn = unsafe {
                dl_fr_syscall(SYS_READ, fd as usize, buf.as_mut_ptr() as usize, entry_size, 0, 0, 0)
            };
            if rn != entry_size as isize {
                unsafe { let _ = dl_fr_syscall(SYS_CLOSE, fd as usize, 0, 0, 0, 0, 0); }
                return Err(-5);
            }
            let mut j = 0;
            while j < buf.len() {
                crc ^= buf[j] as u32;
                let mut b = 0;
                while b < 8 {
                    let m = (crc & 1).wrapping_neg();
                    crc = (crc >> 1) ^ (0xEDB8_8320 & m);
                    b += 1;
                }
                j += 1;
            }
            let e: MetaEntry = unsafe { core::ptr::read_unaligned(buf.as_ptr() as *const MetaEntry) };
            if e.state == 1 {
                self.upsert(e.dev, e.ino, e.uid, e.gid, e.mode, e.rdev, 0b1111);
                loaded += 1;
            }
            i += 1;
        }
        unsafe { let _ = dl_fr_syscall(SYS_CLOSE, fd as usize, 0, 0, 0, 0, 0); }
        let _ = crc32; // reserved for standalone buffer verification helper
        if (!crc) != expected_crc {
            return Err(-74); // EBADMSG
        }
        Ok(loaded)
    }
}

/// Allocate and initialize a new `memfd_create`-backed shared metadata arena.
/// Returns `(memfd, arena_ptr)`.
pub fn create_memfd_arena(default_uid: u32, default_gid: u32) -> Result<(i32, *mut SharedArena), isize> {
    let name = b"droidlinux-fakeroot\0";
    let fd = unsafe {
        dl_fr_syscall(SYS_MEMFD_CREATE, name.as_ptr() as usize, MFD_CLOEXEC, 0, 0, 0, 0)
    };
    if fd < 0 {
        return Err(fd);
    }
    let aligned_size = (ARENA_BYTES + 16383) & !16383;
    let ft = unsafe { dl_fr_syscall(SYS_FTRUNCATE, fd as usize, aligned_size, 0, 0, 0, 0) };
    if ft < 0 {
        unsafe { let _ = dl_fr_syscall(SYS_CLOSE, fd as usize, 0, 0, 0, 0, 0); }
        return Err(ft);
    }
    let addr = unsafe {
        dl_fr_syscall(
            SYS_MMAP,
            0,
            aligned_size,
            PROT_READ | PROT_WRITE,
            MAP_SHARED,
            fd as usize,
            0,
        )
    };
    if addr < 0 {
        unsafe { let _ = dl_fr_syscall(SYS_CLOSE, fd as usize, 0, 0, 0, 0, 0); }
        return Err(addr);
    }
    let ptr = addr as *mut SharedArena;
    unsafe { (*ptr).init_in_place(default_uid, default_gid); }
    Ok((fd as i32, ptr))
}

/// Map an existing inherited `fakeroot-shm` memfd.
pub fn map_existing_arena(fd: i32) -> Result<*mut SharedArena, isize> {
    let aligned_size = (ARENA_BYTES + 16383) & !16383;
    let addr = unsafe {
        dl_fr_syscall(
            SYS_MMAP,
            0,
            aligned_size,
            PROT_READ | PROT_WRITE,
            MAP_SHARED,
            fd as usize,
            0,
        )
    };
    if addr < 0 {
        return Err(addr);
    }
    let ptr = addr as *mut SharedArena;
    unsafe {
        if (*ptr).magic != ARENA_MAGIC || (*ptr).version != ARENA_VERSION {
            let _ = dl_fr_syscall(SYS_MUNMAP, addr as usize, aligned_size, 0, 0, 0, 0);
            return Err(-22);
        }
    }
    Ok(ptr)
}

pub fn unmap_arena(ptr: *mut SharedArena) {
    let aligned_size = (ARENA_BYTES + 16383) & !16383;
    unsafe {
        let _ = dl_fr_syscall(SYS_MUNMAP, ptr as usize, aligned_size, 0, 0, 0, 0);
    }
}

/// Verify checksum helper for persisted files.
pub fn compute_crc32(data: &[u8]) -> u32 {
    crc32(data)
}
