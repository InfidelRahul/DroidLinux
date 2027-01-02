# DroidLinux Memory Architecture

> **Status:** Grounded in `DroidLinux` source (`fakeroot-shm`, `shim-core`, `dl-platform-android`, `wayland-bridge`). Build/cross-check evidence is tracked in [`docs/migration-status.md`](./migration-status.md).

---

## 1. Five Distinct Memory Classes

DroidLinux strictly separates memory into five ownership classes so zero-copy claims and buffer lifetimes stay explicit:

| Class | Backing Primitive | Owner / Lifetime | Cross-Process Transfer | Zero-Copy? |
|---|---|---|---|---|
| **1. CPU shared memory** | `memfd_create(MFD_CLOEXEC)` / `wl_shm` pools | Guest Wayland client / compositor (`dl-compositor`) | `SCM_RIGHTS` FD passing | **No** (compositor uploads via `glTexImage2D`; `GL_UNPACK_ROW_LENGTH` avoids extra scratch copy on aligned GLES3 strides) |
| **2. GPU shared memory** | `AHardwareBuffer` / DMA-BUF (where driver exports/imports) | Host producer (`dl-platform-android`) / GPU driver | `ahb-bridge.sock` (`DLAH` v1 + `AHardwareBuffer_sendHandleToUnixSocket` + `sync_file`) or `zwp_linux_dmabuf_v1` | **Yes on compositor texture import** (note: `AhbProducer::write_rgba_and_unlock` performs a CPU copy on software producers) |
| **3. Display buffers** | `ANativeWindow` swapchain (`EGLSurface`) / DRM `GBM` buffers (`native_linux.rs`) | Android WindowManager / DRM master | Handled by SurfaceFlinger / KMS | Hardware-dependent (`eglSwapBuffers` / page-flip) |
| **4. Application memory** | File-backed `MAP_PRIVATE` ELF segments + anonymous heap + 4 MiB stack (+ `>= 16 KiB` `PROT_NONE` guard) | Guest Linux process kernel mm | Read-only text pages shared automatically via Linux kernel page cache | Native kernel page sharing |
| **5. Runtime metadata** | `fakeroot-shm` (`DLFR` v1 `memfd` `MAP_SHARED`, 16 KiB-aligned) | `shim-core` parent + forked children | Inherited `MAP_SHARED` mapping | Shared metadata (not pixel buffers) |

> **Honesty invariant:** Pure `glibc` Linux guest apps (`dl-files`, `dl-terminal`, `dl-settings`, `dl-monitor`, `dl-about`, `dl-edit`) currently submit `wl_shm` CPU-backed pixels unless routed through a Bionic GPU companion producer. Never report `ZeroCopyPathClass::DirectZeroCopy` or `GpuImportNoCpuCopy` for `wl_shm` frames.

---

## 2. `fakeroot-shm` v2 Hardening (Phase D)

`crates/fakeroot-shm/src/lib.rs` preserves the exact `#[repr(C)]` `fakeroot.bin` layout (`ARENA_MAGIC = "DLFR"`, `ARENA_VERSION = 1`, `TABLE_CAPACITY = 4096`, `PID_CRED_CAPACITY = 1024`, 16 KiB-aligned `mmap` size):

1. **Aliasing soundness (`UnsafeCell`):** `count`, `entries`, and `pid_creds` are wrapped in `UnsafeCell` (transparent layout), with `unsafe impl Sync for SharedArena`. `set_pid_cred`, `remove_pid_cred`, `upsert`, `get`, `get_pid_cred`, and `load_from_path` take `&self`, eliminating concurrent `&mut SharedArena` / `&SharedArena` aliasing UB in `shim-core/src/fakeroot_bridge.rs`.
2. **Dead-owner futex recovery:** Replaces `_reserved_pid1` with `lock_owner_pid: AtomicU32` (same 4-byte offset/layout). `FUTEX_WAIT` uses a 200 ms timeout; on `-ETIMEDOUT`, `acquire()` probes `kill(owner_pid, 0)` and reclaims the lock **only** when the entire owning process is gone (`-ESRCH`).
3. **Atomic persistence (`save_to_path`):** Pre-seccomp only (`dl_fr_syscall` is outside `shim-core`'s whitelisted IP). Writes entries in 16-entry stack snapshots (releasing `lock` during file I/O) to `<path>.tmp` (`O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC`, `0o600`), checks all writes/seeks/`close`, and atomically publishes via `renameat` (unlinking `.tmp` on any failure).
4. **CRC-before-insert (`load_from_path`):** Zero-heap two-pass reader: Pass 1 reads all `count` entries through a full-read `EINTR`-safe loop and verifies CRC32 (returning `-EBADMSG` without touching the arena on mismatch); Pass 2 seeks to offset 16 and inserts verified entries.
5. **Lifecycle hygiene:** Added `remove_pid_cred(pid)` for exited PID cleanup; `fakeroot_bridge::init_arena` now closes the initial `memfd` after `MAP_SHARED` mapping succeeds (keeping the mapping live without leaking the FD).
6. **Shared helper:** Deduplicated CRC32 loops via `crc32_update()`.

### Open Memory Roadmap Items
- `fakeroot-shm` remains fixed at 4,096 inode entries and 1,024 PID slots (no eviction/dynamic resize yet); `save_arena()` still has zero callers post-boot (must run via pre-seccomp host helper or explicit shutdown channel).
- `shim-core/src/proc_net.rs` `SysvFallback` remains a process-local 32-slot `memfd` table (4 KiB alignment, no cross-process `key` sharing).
- `crates/preload-fastpath/` is explicitly **quarantined** (unstaged) due to double-prefixing under `shim-core`.
