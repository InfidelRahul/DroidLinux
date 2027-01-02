# DroidLinux Rootless Runtime Architecture

> **Status:** Grounded in direct source inspection of `DroidLinux` (`main` after Phase 0/B). Because `rustc`, `cargo`, Android NDK, and ARM64 devices are unavailable in this container, runtime behaviors and Phase 0 fixes are **`STATIC ONLY`** until rebuilt and verified on target hardware. See [`docs/migration-status.md`](./migration-status.md) and [`docs/security-model.md`](./security-model.md).

---

## 1. Execution Model

DroidLinux executes native **ARM64 Linux ELF64** binaries directly on the Android Linux kernel — **without QEMU, runtime PRoot, or `ptrace`**. Only the subset of Linux syscalls that conflict with Android's sandbox, filesystem layout, SELinux policy, or Zygote seccomp profile is trapped via an IP-whitelisted classic BPF filter and handled in-process on an alternate signal stack. All other syscalls execute natively at kernel speed.

Runtime crates covered here:
- `crates/host-probe/` — standalone capability probe (`libhostprobe.so`)
- `crates/shim-core/` — `#![no_std]` seccomp/SIGSYS runtime + ELF64 loader (`liblinuxshim.so`)
- `crates/logind-shim/` — minimal `org.freedesktop.login1` D-Bus service (`liblogindshim.so`)
- `crates/fakeroot-shm/` — shared `memfd` virtual metadata arena (`#![no_std]`)
- `crates/preload-fastpath/` — **broken/experimental** `LD_PRELOAD` prototype (unstaged)

---

## 2. `host-probe` (`crates/host-probe/`)

Zero-dependency `aarch64` raw-syscall diagnostic binary (`host-probe [--json]`) run from `adb shell` and inside an `untrusted_app` APK context to validate kernel/SELinux assumptions before booting `shim-core`:

- **`syscall.rs`:** Direct `svc #0` trampoline (`raw_host_syscall` + `raw_host_syscall_svc` label), `raw_clone_run` isolated 128 KiB-stack child runner (`wait4`), `alloc_shared`/`free_shared`, and ARM64 `dc cvau` / `ic ivau` instruction-cache flush.
- **`seccomp_probe.rs`:** Empirically determines `si_call_addr` vs. `svc` symbol offset (`+4` bytes on arm64), verifies `SECCOMP_RET_ALLOW` IP whitelisting passes `raw_host_syscall_svc` while trapping other `svc #0` sites, and confirms wrong offsets stay trapped.
- **`mem_exec_probe.rs`:** Executes an ARM64 `movz w0, #42; ret` stub inside isolated children across four cases: `mmap(RW) -> mprotect(RX)`, `memfd_create -> mmap(PROT_EXEC | MAP_PRIVATE)`, `memfd_create -> mmap(PROT_EXEC | MAP_SHARED)`, and `mmap(RWX)` (informational). Now reads the runtime page size via `env_probe::read_page_size_from_auxv()` (validated power-of-two `>= 4096`, fallback `4096`) instead of hardcoding `4096`, ensuring accurate probes on **16 KiB Android 15+** devices.
- **`env_probe.rs`:** Collects kernel release (`/proc/sys/kernel/osrelease` with `uname()` fallback), SELinux context, UID/GID/PID/PPID, `NoNewPrivs`/`Seccomp`, runtime page size (`pub(crate) read_page_size_from_auxv()` loops `read()` until buffer fill or EOF across arbitrary chunk boundaries, retrying `EINTR`, handling short reads), `O_PATH` directory traversal + `/proc/self/fd/<fd>` readlink, GPU device access (`/dev/kgsl-3d0`, `/dev/mali0`, `/dev/dri/renderD128`), and `CONFIG_SYSVIPC` (`shmget`/`shmat`/`shmdt`/`shmctl` in an isolated child).
- **Readiness gate (`main.rs`):** `phase1_ready` requires `seccomp == PASS`, `anon_rw_to_rx == PASS`, and `opath.ok`.

---

## 3. `shim-core` (`crates/shim-core/` — `liblinuxshim.so`)

Strictly `#![no_std]` `#![no_main]` (links `libc` only for CRT startup and leaf `memcpy`/`memset`; all syscalls go exclusively through `raw_host_syscall`). Zero heap allocation inside the `SIGSYS` handler.

### 3.1 `bpf.rs` — IP-Whitelisted Seccomp-BPF Filter
Generates a classic BPF program (`MAX_BPF_INSNS = 160`) installed after `PR_SET_NO_NEW_PRIVS`:

1. **Architecture check:** `arch != AUDIT_ARCH_AARCH64` -> `SECCOMP_RET_ERRNO | ENOSYS`.
2. **IP-whitelisted fast path:** `instruction_pointer == raw_host_syscall_svc + 4` -> `SECCOMP_RET_ALLOW` (prevents recursive traps from `shim-core`'s own syscalls).
3. **Clone / thread fast path:**
   - `SYS_CLONE3` -> `-ENOSYS` (forces glibc/Bionic fallback to `SYS_CLONE`).
   - `SYS_CLONE` with `CLONE_THREAD` -> `SECCOMP_RET_ALLOW` natively (`pthread_create`).
   - `SYS_CLONE` with `CLONE_VM | CLONE_VFORK | CLONE_NEW*` (without `CLONE_THREAD`) -> `SECCOMP_RET_TRAP`.
   - Plain `fork()` -> `SECCOMP_RET_ALLOW` natively.
4. **Targeted `socket` & `ioctl` filters:**
   - `SYS_SOCKET(AF_NETLINK, _, NETLINK_AUDIT)` -> `-EPROTONOSUPPORT` (avoids SELinux `EACCES` aborting `libpam`).
   - `SYS_SOCKET(AF_NETLINK, _, NETLINK_KOBJECT_UEVENT)` -> `SECCOMP_RET_TRAP` (returns idle dgram fd for `logind`).
   - `SYS_IOCTL` with `TCGETS2`/`TCSETS2`/`TCSETSW2`/`TCSETSF2` -> `SECCOMP_RET_TRAP` (Android 15 SELinux); all other `ioctl`s pass natively.
5. **Trapped syscall lists:**
   - `TRAPPED_SYSCALLS_CORE`: VFS/path calls (`openat`, `openat2`, `faccessat`, `faccessat2`, `newfstatat`, `statx`, `fstat`, `getdents64`, `readlinkat`, `mkdirat`, `unlinkat`, `renameat`, `renameat2`, `linkat`, `symlinkat`, `mknodat`, `fchmod`, `fchmodat`, `fchmodat2`, `fchown`, `fchownat`, `utimensat`, `truncate`, `statfs`, `fstatfs`, `chdir`, `fchdir`, `getcwd`, `chroot`, `close_range`), process/signal/limit calls (`execve`, `execveat`, `exit_group`, `sigaltstack`, `rt_sigaction`, `rt_sigprocmask`, `prctl`, `setrlimit`, `prlimit64`, `mlock*`/`munlock*`), virtual credentials/caps/`uname` (`get*id`, `set*id`, `*groups`, `capget`, `capset`), network/mount/namespace (`bind`, `connect`, `sendto`, `getsockopt`, `sendmsg`, `recvmsg`, `sendmmsg`, `recvmmsg`, `mount`, `umount2`, `pivot_root`, `unshare`, `setns`, `seccomp`).
   - `TRAPPED_SYSCALLS_STUBS`: `keyctl`, `add_key`, `request_key`, `fanotify_init`, `statmount`, `listmount`, `sethostname`, `setdomainname`, `bpf`, new mount API (`fsopen`/`fsmount`/`fsconfig`/`move_mount`/`open_tree`/`mount_setattr`), `name_to_handle_at`, `open_by_handle_at`, `reboot`.
   - `TRAPPED_SYSCALLS_SYSV` (when SysV IPC trap is enabled): `shmget`, `shmat`, `shmdt`, `shmctl`.
6. **Default action:** `SECCOMP_RET_ALLOW` so non-trapped Linux syscalls execute natively.

### 3.2 `handler.rs` — `SIGSYS` Dispatcher
- Executes on a dedicated `SIGALTSTACK_SIZE = 512 KiB` alternate stack (`abi.rs:299`; note a stale doc comment on `handler.rs:3` still says `64 KiB`).
- Serializes concurrent `CLONE_THREAD` entries into `sigsys_handler()` using `ReentrantSigsysLock` (per-TID re-entrant futex lock running exclusively over the whitelisted `svc #0` path).
- Protects `SIGSYS` handler and `sigaltstack` from guest `rt_sigaction` / `sigaltstack` overrides.
- Converts `CLONE_VM | CLONE_VFORK` (non-`CLONE_THREAD`) calls into isolated COW `fork()` calls so child `execve` cannot unmap parent segments or corrupt shared `SHIM` state; resets `SIGSYS_LOCK` and installs an alternate stack via `ensure_child_sigaltstack()` in the child.
- Maintains up to `MAX_DIR_MERGES = 16` `DirMergeEntry` slots for merged OverlayFS `getdents64` reads.
- Intercepts `fchmodat2`, `close_range` (preserving internal `O_PATH` dirfds `>= 900`), `sendmmsg`, and `recvmmsg` (Phase 0 `f4eda66`).

### 3.3 `vfs.rs` — Virtual Rootfs, Pass-Throughs & 2-Layer OverlayFS
- Iterative, symlink-safe path walker (`PATH_MAX_LEN = 4096`, zero heap allocation) with `..` clamping at guest `/` and absolute symlink re-anchoring inside the rootfs.
- **`O_PATH` prefix cache:** 6 pre-opened `O_PATH | O_DIRECTORY | O_CLOEXEC` handles (`/usr/lib/aarch64-linux-gnu`, `/usr/share`, `/usr/bin`, `/etc`, `/lib`, `/var/lib/dpkg`), relocated to `INTERNAL_FD_MIN = 900` and validated on lookup via `F_GETFL`/`O_PATH`. Disabled when OverlayFS is active.
- **2-layer OverlayFS:** Read-only `lower` layer + writable `upper` layer + `.wh.<name>` whiteout markers; lower stays unmodified.
- **Pass-through binds (`ResolvedKind::HostPath`, normalized via `append_normalized_rem()`):**
  - Devices: `/dev/null`, `/dev/zero`, `/dev/urandom`, `/dev/random`, `/dev/tty`, `/dev/ptmx`, `/dev/kgsl-3d0`, `/dev/mali0`, `/dev/dma_heap/system`, `/dev/pts`
  - Runtime dirs (when `run_dir` is set): `/dev/shm` → `<run_dir>/shm`, `/run/android-bridge` → `<run_dir>`, `/run/user/<uid>` → `<run_dir>/user-<uid>`
  - Scoped SAF folder (when `android_dir` is set): `<home_guest>/Android` and `/root/Android` → `<android_dir>`
- **Virtual `/proc/*` kinds:** `ProcSelfExe`, `ProcSelfCmdline`, `ProcSelfComm`, `ProcSelfMaps`, `ProcSelfAuxv`, `ProcMounts`, `ProcOverflowId`, `ProcHostname`, `ProcStatus(pid)`, and `ProcSysConst` (e.g., `/proc/sys/kernel/cap_last_cap`).

### 3.4 `elf_loader.rs` — Userland ELF64 Loader
- Loads `aarch64` `ET_EXEC` and `ET_DYN` binaries (`PT_INTERP` dynamic linker support) with strict W^X (`RW -> RX`) segment transitions and `pre_unmap_hook` overlap-safe teardown (supports self-`execve` of `ET_EXEC`).
- Supports `#!` shebang recursion (`MAX_SHEBANG_DEPTH = 4`) and an `EM_X86_64` Box64 dispatch hook.
- Static limits: `GUEST_STACK_SIZE = 4 MiB`, `DEFAULT_PAGE_SIZE = 4096`, `MAX_EXEC_ARGS = 128`, `MAX_EXEC_ENVS = 128`, `ARG_ARENA_SIZE = 16 KiB`, `ENV_ARENA_SIZE = 32 KiB`, `MAX_SAVED_AUXV_BYTES = 512`, `MAX_TRACKED_RANGES = 64`.
- Optional `LD_PRELOAD` injection; currently writes `(AT_SECURE, 0)` (open risk tracked in `docs/security-model.md`).

### 3.5 `proc_net.rs` — Virtual Credentials, Synthetic `/proc`, Network & SysV Fallback
- **`SyntheticFile`:** Creates a unique unlinked file under `run_dir` (`0600`), opens `rd_fd` with genuine kernel `O_RDONLY`, and unlinks immediately (falling back to `memfd_create` if `run_dir` is unset/unavailable). Required because Android 15 SELinux blocks reopening `memfd` via `/proc/self/fd/<fd>`, and `memfd` yields `O_RDWR` (tripping Chromium's `O_RDONLY` check on `/proc/self/status`).
- **`CredState`:** Default `uid=gid=1000` (or `0` via `--root`), up to `MAX_GROUPS = 32`.
- **Network helpers:** `bind()` port `< 1024` remapping (`LOW_PORT_OFFSET = 10000`), `AF_UNIX` sockaddr rewriting, DNS `resolv.conf` sync (`--sync-dns`).
- **SysV IPC fallback (`SysvFallback`):** `MAX_SHM_SLOTS = 32` `memfd`-backed slots inside the process (not cross-process yet; Phase D targets cross-process 16 KiB-aligned support).

### 3.6 `sandbox_stubs.rs` — Android-Restricted Kernel Stubs
- `HostnameState`: fixed 65-byte `.bss` buffer defaulting to `"droidlinux"`.
- `write_power_action()`: writes `"reboot\n"` or `"poweroff\n"` to `<run_dir>/power_action` (`0600`) for `DesktopService`, then calls `exit_group(0)`.
- `dispatch_stub_syscall()`: returns clean errnos (`-ENOSYS` for `keyctl`/`add_key`/`request_key`/`fanotify_init`/`statmount`/`listmount`/new mount API/`get_robust_list`/`rseq`; `-EOPNOTSUPP` for `*_by_handle_at`; `-EPERM` for `bpf`; `0` for `setdomainname`/`mlock*`/`munlock*`/`set_robust_list`) so tools like `systemd`/`greetd`/keyrings degrade gracefully instead of hitting Zygote `SIGSYS`.

---

## 4. `logind-shim` (`crates/logind-shim/` — `liblogindshim.so`)

Minimal multi-user `org.freedesktop.login1` D-Bus service replacing `systemd-logind` for display managers (`greetd`, etc.) and Wayland sessions:
- Custom little-endian D-Bus v1 codec (`dbus_wire.rs`) implementing `Manager`, `Session`, `Seat`, and `User` interfaces plus `Introspectable`, `Peer`, and `Properties`.
- Supports `CreateSession`/`ReleaseSession` (`pipe2(O_CLOEXEC)` + `SCM_RIGHTS`), `GetSession`, `GetSessionByPID`, `ListSessions`/`ListUsers`, `Lock`/`Unlock`/`LockedHint`, `CanPowerOff`/`CanReboot`/`CanSuspend`/`CanHibernate`, and `PowerOff` marker file output.
- Includes `systemd_scope.rs` for systemd-style user scope requests.
- Phase 0 (`42bf7c8`) added kernel-attested `SO_PEERCRED` verification (`verify_peer_cred`), unbuffered SASL `EXTERNAL` auth enforcing `peer.uid`, frame bounds (`MAX_HEADER_FIELDS_BYTES = 1 MiB`, `MAX_BODY_BYTES = 16 MiB`, `MAX_AUTH_LINE_BYTES = 4096`), and `0700`/`0600` directory/socket permissions.

---

## 5. `fakeroot-shm` (`crates/fakeroot-shm/`) — Current State

`#![no_std]` `aarch64`-only `memfd_create` + `MAP_SHARED` arena (`DLFR` v1, rounded up to 16 KiB alignment):
- Fixed open-addressing tables: `TABLE_CAPACITY = 4096` `MetaEntry` records (`(dev, ino) -> (uid, gid, mode, rdev)`) and `PID_CRED_CAPACITY = 1024` `PidCredEntry` records (mapping real host PID to virtual `(uid, gid)` for `SO_PEERCRED` lookups via `crates/shim-core/src/fakeroot_bridge.rs`).
- **Current limitations (scheduled for Phase D redesign):**
  - Protected by a plain `AtomicU32` futex spinlock (`FUTEX_WAIT`/`FUTEX_WAKE`) with **no owner PID, timeout, or robust recovery** (`SIGKILL` while locked deadlocks peers).
  - `save_arena()` in `fakeroot_bridge.rs` currently has **0 callers**, leaving `save_to_path()` inactive (no persistence across restarts).
  - `load_from_path()` inserts entries before verifying the trailing CRC32 check.
  - Fixed 4,096-entry capacity with no eviction/growth and no PID-exit cleanup for `pid_creds`.
  - Uses `&mut SharedArena` / `&SharedArena` references over `MAP_SHARED` memory (interior-mutability soundness hazard).

---

## 6. `preload-fastpath` (`crates/preload-fastpath/`) — Warning

> [!WARNING]
> **`preload-fastpath` (`libpreload_fastpath.so`) is currently `BROKEN` / `EXPERIMENTAL` and unstaged. Do NOT enable or inject it in production.**

It prototypes an `LD_PRELOAD` userspace interceptor for `getuid`, `geteuid`, `getgid`, `getegid`, `open`, `open64`, `openat`, `openat64`, `access`, and `readlink` via `dlsym(RTLD_NEXT, ...)`, but has unresolved defects:
- Double-prefixes paths if loaded alongside `shim-core`.
- Skips `..` clamping on pass-through prefixes.
- Uncached `dlsym` lookup on every intercepted call.
- `env_bytes()` returns `&'static [u8]` from `getenv()` (UB if the environment mutates).
- Non-variadic `open`/`open64`/`openat`/`openat64` signatures mismatch the C variadic ABI.

---

## 7. Current Test Coverage & Gaps

| Script | Scope | Key Assertions |
|---|---|---|
| [`tests/test_bash.sh`](../tests/test_bash.sh) | Phase 1 rootfs gate (`/bin/bash`) | `ls /`, `/etc/os-release`, pipes, subshell `cd /../../../../../../etc` clamp, `uid=1000`/`gid=1000`, `/proc/self/exe` |
| [`tests/test_phase2.sh`](../tests/test_phase2.sh) | `logind-shim` over real `dbus-daemon` | `GetSessionByPID`, `CanPowerOff='yes'`, `CanSuspend='no'`, `Session.Active`, `Seat.CanGraphical`, `Lock`/`Unlock`/`LockedHint`, `PowerOff` marker file |
| [`tests/test_shim_mini.sh`](../tests/test_shim_mini.sh) | Self-contained freestanding ARM64 ELF64 guest (no tarball needed) | Default `uid=1000`, `--root` `uid=0`, `..` clamping & absolute symlink re-anchoring, `chdir`/`getcwd`, `/proc/self/exe`, synthetic `/proc/mounts`, SysV IPC `memfd` fallback, `#!` shebang recursion, 2-layer OverlayFS write + `.wh.<name>` whiteout (lower untouched), >1500-byte path (`PATH_MAX_LEN=4096`) |

Related scripts: `tests/run_host_probe.sh` (runs `host-probe`) and `tests/test_wayland_bridge.py` (legacy bridge checks).

**Known gaps (not yet covered by automated tests):**
- 0 Rust unit tests in `host-probe`, `shim-core` (`test = false`), and `fakeroot-shm`.
- No live regression tests yet for multi-threaded `fork()`, `CLONE_THREAD` stack depth, `fchmodat2`/`close_range`/`sendmmsg`/`recvmmsg`, bad-UID `SO_PEERCRED` rejection, `fakeroot-shm` kill-9 recovery, >4,096-inode `apt` installs, or 16 KiB page-size Android 15+ devices.
- None of the shell/Python tests above were executed during this documentation pass (no `rustc`/`cargo`/`adb` ARM64 environment available).
