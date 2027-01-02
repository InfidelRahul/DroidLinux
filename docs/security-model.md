# DroidLinux Security Model

> **Status:** Grounded in static inspection of `DroidLinux` (`main` after Phase 0/B) and sibling `DLDesktop` (`main` after Phase 0), plus [`docs/architecture-elevation-audit.md`](./architecture-elevation-audit.md). Because `rustc`, `cargo`, Android NDK, and ARM64 devices are unavailable in the audit container, all Phase 0 protections listed below carry **`IMPLEMENTED (STATIC ONLY)`** status until built and exercised on target hardware.

---

## 1. Honest Core Invariants

1. **Virtual (`fakeroot`) credentials are NOT kernel privilege.**
   Default guest `uid=1000` and `--root` / `sudo` `uid=0` exist purely inside `shim-core`'s `CredState` and `fakeroot-shm` metadata table. Every real kernel operation still runs under the unprivileged Android app UID, SELinux `untrusted_app` domain, and Zygote seccomp profile.
2. **`shim-core` is an in-process compatibility layer — NOT VM-level isolation.**
   The guest ARM64 ELF shares the exact virtual address space of `liblinuxshim.so`, including the global `SHIM` state in `.bss`, `SIGSYS_LOCK`, and the `raw_host_syscall_svc` trampoline. Because `bpf.rs` whitelists `raw_host_syscall_svc + 4` (the return IP of `svc #0`), a hostile or memory-corrupting guest binary can:
   - corrupt `SHIM` / VFS / credential state directly in memory, or
   - jump straight to `raw_host_syscall` to issue arbitrary host syscalls without triggering `SIGSYS`.
   
   **Do not treat `shim-core` as a sandbox against malicious guest code.** Hard OS-level containment comes strictly from the outer **host Linux kernel, Android app sandbox, SELinux policy, and Zygote seccomp filter**.

---

## 2. Threat Model & Trust Boundaries

```text
+-----------------------------------------------------------------------+
| Outer Host Security Boundary (REAL KERNEL ENFORCEMENT)                |
|  Host Linux kernel + Android UID sandbox + SELinux + Zygote seccomp   |
|  App-private dirs (0700) · Unix sockets & synthetic files (0600)      |
|  Kernel-attested SO_PEERCRED (same effective UID or root)             |
|                                                                       |
|  +---------------------------+   Unix sockets    +-----------------+  |
|  | Android host process      |◄─── SO_PEERCRED ─►| logind-shim     |  |
|  |  libdesktop_host.so (JNI) |   (0600 sockets)  | dl-platform-    |  |
|  |  rootfs_extract.rs        |                   |   android       |  |
|  |  nativeResetOverlay       |                   | (ahb-bridge)    |  |
|  +---------------------------+                   +-----------------+  |
|                                                                       |
|  +-----------------------------------------------------------------+  |
|  | In-Process Guest Runtime (COMPATIBILITY ONLY, NOT A VM)         |  |
|  |  liblinuxshim.so (SHIM, VFS, ELF loader, SIGSYS handler)        |  |
|  |  Guest ARM64 ELF64 binary (shared VA space with shim-core)      |  |
|  +-----------------------------------------------------------------+  |
+-----------------------------------------------------------------------+
```

### Trusted Components
- **Host Linux kernel** enforcing UID/GID checks, page permissions, `PR_SET_NO_NEW_PRIVS`, seccomp-BPF, `O_PATH`, and `SO_PEERCRED`.
- **Android application sandbox & SELinux** isolating app-private storage and denying privileged kernel nodes/syscalls.
- **Filesystem mode boundaries**: runtime directories created `0700` (e.g., `<run_dir>/user-<uid>`, `logind-shim` runtime/systemd-scope dirs) and Unix sockets / synthetic or marker files created `0600` (`ahb-bridge.sock`, `systemd_scope` socket, `power_action`, synthetic `/proc/*` temp files in `proc_net.rs`, `fakeroot.bin` write mode).
- **Kernel-attested peer identity** (`SO_PEERCRED`) on local IPC endpoints (`logind-shim`, `ahb-bridge.sock`, and `DLDesktop`'s `dl-session` IPC server).

### Untrusted / Adversarial Inputs
- **Guest binaries and scripts** (including ELF headers, `PT_INTERP`, `#!` lines, syscall arguments, user-space pointers, and environment variables).
- **Downloaded rootfs tarballs and packages** extracted by `rootfs_extract.rs` or installed by guest `dpkg`/`apt`.
- **IPC payloads and FDs** sent over local Unix sockets (`D-Bus` headers/bodies, SASL auth lines, `SCM_RIGHTS` descriptors, bridge frames).
- **Overlay paths and JNI string arguments** crossing Kotlin → Rust boundaries (`nativeResetOverlay`, rootfs paths).

---

## 3. Protections Currently in Place

All items below are verified in source; Phase 0 fixes are **static only** until ARM64 build and runtime verification complete.

### 3.1 `shim-core` Path & Syscall Hardening (`f4eda66`)
- **Pass-through path normalization (`crates/shim-core/src/vfs.rs`):** `append_normalized_rem()` normalizes remaining suffixes appended to `ResolvedKind::HostPath` binds component-by-component, collapsing `.` and clamping `..` at the pass-through base so guest paths cannot escape via pass-through traversal.
- **`O_PATH` prefix cache integrity (`vfs.rs`):** Internal cached dirfds are relocated out of guest fd space (`INTERNAL_FD_MIN = 900`), and `lookup_cached_prefix()` checks `fcntl(fd, F_GETFL)` still carries `O_PATH` (invalidating the slot if closed or replaced).
- **Previously untrapped bypass syscalls (`crates/shim-core/src/bpf.rs`, `handler.rs`):** Added `SYS_FCHMODAT2` (452), `SYS_CLOSE_RANGE` (436), `SYS_SENDMMSG` (269), and `SYS_RECVMMSG` (243) to `TRAPPED_SYSCALLS_CORE` so guests cannot bypass VFS mode hooks, internal `O_PATH` fd protection, or `SCM_CREDENTIALS` socket handling.

### 3.2 `android-jni` Extraction & Destructive Path Hardening (`191195f`)
- **Archive extraction caps (`crates/android-jni/src/rootfs_extract.rs`):** Enforces `MAX_ENTRIES = 500_000`, `MAX_SINGLE_FILE_BYTES = 4 GiB`, `MAX_TOTAL_BYTES = 32 GiB`, and `MAX_SYMLINK_HOPS = 16` against archive bombs and symlink loops.
- **Hardlink containment (`rootfs_extract.rs`):** Validates hardlink sources stay inside the destination root and checks targets/sources via `symlink_metadata` so copy-fallback paths cannot follow a leaf symlink out of the rootfs.
- **`nativeResetOverlay` containment (`crates/android-jni/src/lib.rs`):** Rejects empty/relative paths, any `..`, `.`, or prefix components, any basename other than `"lower"` or `"upper"`, filesystem roots or direct children of `/`, and uses `symlink_metadata` on both parent and target (plus `{base}.reset-tmp`) to refuse symlinks or non-directories.

### 3.3 `logind-shim` IPC Auth & Bounds (`42bf7c8`)
- **`SO_PEERCRED` enforcement (`crates/logind-shim/src/dbus_wire.rs`, `systemd_scope.rs`):** `verify_peer_cred()` queries `SO_PEERCRED`, checks the returned `socklen_t` length, and accepts only peers whose kernel-attested UID equals the server's effective UID or root (`0`).
- **SASL `EXTERNAL` handshake (`systemd_scope.rs`):** Unbuffered server-side handshake checks that decoded hex UIDs match `peer.uid` and rejects `BEGIN` before successful authentication.
- **Message size bounds (`dbus_wire.rs`, `systemd_scope.rs`):** Caps `MAX_HEADER_FIELDS_BYTES = 1 MiB`, `MAX_BODY_BYTES = 16 MiB`, and `MAX_AUTH_LINE_BYTES = 4096` to mitigate unbounded allocation DoS.
- **Mode enforcement:** `0700` runtime/scope directories and `0600` Unix sockets.

### 3.4 Bridge & Session Boundary Hardening (Cross-Repo)
- **`ahb-bridge.sock` (`crates/dl-platform-android/src/ahb_bridge.rs`, `dd36e2b`):** `0600` socket mode with `SO_PEERCRED` and nonblocking I/O on the compositor `calloop` loop.
- **`wayland-bridge` (`4c011a4`):** Bounded FD/audio buffers and honest VA-API status reporting (stops claiming `OKMC` without configuring `AMediaCodec`).
- **`GreetdClient` secret zeroization (`DLDesktop/crates/dl-platform-linux/src/auth.rs`, `cdddc3a`):** Wraps secrets and serialized JSON credential frames in `SecretBytes` and explicitly calls `zeroize()` immediately after writing to the IPC socket (and on `Drop`).
- **Polkit subject `start-time` (`DLDesktop/crates/dl-platform-linux/src/logind_dbus.rs`, `cdddc3a`):** `LinuxPolkitAuthorizationBackend` reads `/proc/<pid>/stat` field 22 via `parse_proc_stat_start_time()` and includes both `"pid"` and `"start-time"` in the `unix-process` subject details dictionary, closing PID-reuse confusion.
- **DRM lock enforcement (`DLDesktop/crates/dl-compositor/src/native_linux.rs`, `31fa1b1`):** Enforces `is_session_locked()` on the native Linux DRM path.

---

## 4. Remaining Open Risks

| Risk | Severity | Location | Impact & Planned Mitigation |
|---|---|---|---|
| **`CLONE_THREAD` missing `sigaltstack` / stack overflow** | **High** | `crates/shim-core/src/bpf.rs`, `crates/shim-core/src/handler.rs:3115` | `CLONE_THREAD` (`pthread_create`) runs natively without trapping, so worker threads do not inherit a `sigaltstack`. Only non-`CLONE_THREAD` `CLONE_VM \| CLONE_VFORK` children call `ensure_child_sigaltstack()`. A trapped syscall (especially `do_execve` or deep `vfs::resolve`) on a small thread stack can overflow and fault. **Mitigation:** Phase G. |
| **Unchecked user pointers in `sigsys_handler()`** | **High** | `crates/shim-core/src/handler.rs`, `crates/shim-core/src/sandbox_stubs.rs` | Guest-supplied pointers (e.g., `HostnameState::set`, path/buffer args) are dereferenced directly inside the handler without safe fault-returning copy helpers, allowing guest bugs or hostile pointers to crash the runtime instead of returning `-EFAULT`. **Mitigation:** Phase G. |
| **Multi-threaded `fork()` deadlock** | **Critical** | `crates/shim-core/src/handler.rs` (`SIGSYS_LOCK`) | Plain `fork()` runs natively; if another thread holds `SIGSYS_LOCK` at `fork()` time, the child inherits a locked futex with no owner thread and deadlocks permanently on its next trapped syscall. **Mitigation:** Phase G. |
| **`fakeroot-shm` non-robust lock & design hazards** | **Critical** | `crates/fakeroot-shm/src/lib.rs`, `crates/shim-core/src/fakeroot_bridge.rs` | Plain `AtomicU32` + `FUTEX_WAIT`/`FUTEX_WAKE` has no owner PID, timeout, or robust recovery: `SIGKILL` of a lock holder permanently deadlocks all arena peers. Also: `save_arena()` has 0 callers (no persistence), 4,096-entry fixed cap risks silent failure/stale SUID on inode reuse, non-atomic save, CRC checked after insert, and `&mut`/`&` aliasing UB on shared memory. **Mitigation:** Phase D (`fakeroot-shm` v2). |
| **`AT_SECURE = 0` & `LD_PRELOAD` on virtual SUID** | **Medium** | `crates/shim-core/src/elf_loader.rs:876,910` | Virtual SUID/SGID transitions do not set `AT_SECURE = 1` or strip `LD_PRELOAD` (low real-privilege impact due to invariant #1, but breaks guest SUID security expectations and `glibc` hardening). **Mitigation:** Phase G. |
| **Rootfs supply-chain pinning** | **High** | `packaging/rootfs/`, `scripts/build-libxkbcommon-android.sh` | Several downloads lack HTTPS/SHA-256/GPG pinning (e.g., `rustup`, Chrome, Microsoft key, NerdFont, Starship, `http://` Debian mirrors, `libxkbcommon` tarball). Compromised mirrors can inject malicious code into the rootfs or native libs. **Mitigation:** Phase J. |
| **`HostProbeActivity` exported** | **Medium** | `android/app/src/main/AndroidManifest.xml:29-32` | `android:exported="true"` allows external apps/intents on the device to launch the diagnostic probe activity. Should be restricted (`exported="false"` or debug-only manifest). **Mitigation:** Phase J. |
| **`panic = "abort"` process-wide teardown** | **High** | `Cargo.toml` | Enabled in both `dev` and `release` profiles; any Rust panic on untrusted input aborts the host process. **Mitigation:** eliminate `.unwrap()`/`.expect()` on untrusted inputs across phases. |
| **`preload-fastpath` unsafe if enabled** | **High (dormant)** | `crates/preload-fastpath/src/lib.rs` | Currently unstaged and broken: skips `..` clamping on pass-throughs, UB `&'static [u8]` slice from `getenv`, non-variadic `open`/`openat` ABI mismatch, double-prefixes under `shim-core`. Do not inject. **Mitigation:** quarantine/remove in Phase D. |

---

## 5. Verification Honesty

- All Phase 0 protections cited above are currently **`IMPLEMENTED (STATIC ONLY)`**.
- Security regression tests covering pass-through traversal, `fchmodat2`/`close_range`/`sendmmsg`/`recvmmsg`, archive-bomb/hardlink extraction, `logind-shim` bad-UID `SO_PEERCRED`, `fakeroot-shm` kill-9 recovery, `CLONE_THREAD` stack depth, and `ET_EXEC` collisions remain **pending** on an ARM64 Android/Rust toolchain environment (tracked in [`docs/migration-status.md`](./migration-status.md)).
