# DroidLinux Process Architecture & Zygote Evaluation

> **Status:** Grounded in direct source inspection of `DroidLinux` (`crates/shim-core`, `android/.../DesktopService.kt`, `android/.../HostProbeActivity.kt`) and sibling `DLDesktop` (`crates/dl-session`). Because `rustc`, `cargo`, Android NDK/SDK, and ARM64 devices are unavailable in this container, code edits and architectural claims are **`STATIC ONLY`** until rebuilt and verified on target hardware. See [`docs/migration-status.md`](./migration-status.md) and [`docs/security-model.md`](./security-model.md).

---

## 1. End-to-End Process Execution Model

DroidLinux executes native **ARM64 Linux ELF64** binaries directly on the Android Linux kernel — without QEMU, runtime PRoot, or `ptrace`. Process creation and replacement stay inside normal Linux kernel semantics, wrapped by a narrow IP-whitelisted seccomp-BPF filter (`crates/shim-core/src/bpf.rs`) and an in-process `SIGSYS` handler (`crates/shim-core/src/handler.rs`) executing on a dedicated 512 KiB `sigaltstack`.

```text
Android zygote -> DesktopService (FGS, START_NOT_STICKY)
  ├── NativeBridge.nativeStartHost()      [in-process dl-compositor + audio/vaapi bridges]
  ├── libgpuhost.so --probe               [bounded 3s capability probe]
  ├── liblogindshim.so                    [org.freedesktop.login1 D-Bus shim, watched by bus-shim-watcher]
  └── liblinuxshim.so --clean-env         [guest root process]
        ├── seccomp-BPF + SIGSYS (512 KiB sigaltstack, SIGSYS_LOCK)
        ├── /usr/bin/dl-session (or fallback dl-session.sh)
        │     ├── dbus-daemon (system + session)
        │     ├── pipewire / wireplumber
        │     ├── optional dl-shell
        │     └── launched desktop apps (fork/execve under inherited shim-core)
        └── child processes via SYS_CLONE (non-CLONE_THREAD trapped -> COW fork) + SYS_EXECVE/EXECVEAT
```

---

## 2. `CLONE_THREAD` vs. Non-Thread `SYS_CLONE` Handling

In `crates/shim-core/src/bpf.rs`:

- **`SYS_CLONE3` -> `SECCOMP_RET_ERRNO | ENOSYS`:** forces glibc and Bionic callers to fall back to `SYS_CLONE` so the filter can inspect clone flags reliably.
- **`SYS_CLONE` with `CLONE_THREAD` -> `SECCOMP_RET_ALLOW`:** thread creation (`pthread_create`) runs natively at kernel speed without entering `SIGSYS`.
- **`SYS_CLONE` without `CLONE_THREAD` -> `SECCOMP_RET_TRAP`:** traps *all* non-thread process creations (`fork()`, `vfork()`, `posix_spawn()`, namespace clones `CLONE_NEW*`, and `clone(fn, child_stack, ...)`).

Inside `dispatch_syscall()` (`crates/shim-core/src/handler.rs`):

1. **Isolation from shared address space (`CLONE_VM | CLONE_VFORK` stripped):**
   `let safe_flags = flags & !(CLONE_VM | CLONE_VFORK);` forces every non-`CLONE_THREAD` `SYS_CLONE` into a copy-on-write (COW) fork so parent and child never share `SIGSYS_LOCK` or mutable `SHIM` state (preventing a child `execve` from unmapping parent segments under `vfork`).
2. **Safe stack transition:**
   `sc5(SYS_CLONE, safe_flags, 0, a[2], a[3], a[4])` passes `child_stack = 0` to the kernel so the child completes `rt_sigreturn` on its COW stack copy; only afterward does the handler write `child_stack` into `uctx->SP` when non-zero (supporting glibc `__clone(fn, child_stack, ...)`).
3. **Child state re-initialization (`rc == 0`):**
   - `SIGSYS_LOCK.reset_in_fork_child(ctid)` resets the child's COW copy of the per-TID re-entrant futex lock (`waiters = 0`, `depth = 1`, `owner_tid = ctid`), so returning from `sigsys_handler()` releases the lock cleanly without inheriting a permanently locked futex from another thread.
   - `publish_self_cred(state)` refreshes the child's virtual credential publication.
   - `ensure_child_sigaltstack(state, uctx)` allocates a 512 KiB `MAP_PRIVATE | MAP_ANONYMOUS` alternate stack if disabled or undersized and updates **both** `sigaltstack()` and `uctx->uc_stack` (otherwise aarch64 `rt_sigreturn` restores `SS_DISABLE`).
4. **Parent cred propagation (`rc > 0`):**
   Records the new child PID's virtual `(euid, egid)` in `fakeroot-shm` via `crate::fakeroot_bridge::set_shared_pid_cred()`.

> **Known Open Gap (`CLONE_THREAD`):** Because `CLONE_THREAD` bypasses `SYS_CLONE` trapping, newly spawned worker threads do **not** inherit a `sigaltstack` from `ensure_child_sigaltstack()`. A trapped syscall (especially `do_execve` or deep `vfs::resolve`) on a small pthread stack can still overflow the thread stack until Phase G's remaining `CLONE_THREAD` stack-safety item is closed.

> **Doc Drift Note:** An earlier snapshot in [`docs/runtime.md`](./runtime.md) describes plain `fork()` as `SECCOMP_RET_ALLOW` and `AT_SECURE = 0`. Current `bpf.rs` traps **all** non-`CLONE_THREAD` `SYS_CLONE` calls, and current `elf_loader.rs` sets `AT_SECURE = 1` and strips/suppresses `LD_PRELOAD` on virtual SUID/SGID transitions.

---

## 3. Userspace `execve` / `execveat` & File-Backed `MAP_PRIVATE` ELF Loader

### 3.1 `do_execve()` (`crates/shim-core/src/handler.rs`)
- Copies the path and `argv` into fixed stack arenas (`ARG_ARENA_SIZE = 16 KiB`, `MAX_EXEC_ARGS = 128`); exceeding limits returns `-E2BIG`.
- Copies `envp` into `ENV_ARENA_SIZE = 32 KiB`, `MAX_EXEC_ENVS = 128`. *(Known gap: the current `while env_count < MAX_EXEC_ENVS && env_pos < ENV_ARENA_SIZE` loop stops silently instead of returning `-E2BIG` when `envp` overflows.)*
- Sets `state.loader.pre_unmap_hook = Some(terminate_other_threads)` before calling `load_guest_exec()`.
- On success: updates virtual `euid`/`egid`/`suid`/`sgid` if `suid_applied`/`sgid_applied`, calls `close_cloexec_fds(state)` (preserving internal `O_PATH` dirfds), calls `reset_signals_for_exec()` (resetting caught handlers to `SIG_DFL` while preserving `SIGSYS`), refreshes `publish_self_cred(state)`, resets `sandbox_trace_count`, and rewrites `uctx` (`PC = img.entry_pc`, `SP = img.stack_sp`, `x0..x30 = 0`) so `rt_sigreturn` enters the new ELF image directly.

### 3.2 `terminate_other_threads()` (`crates/shim-core/src/handler.rs`)
Emulates Linux `de_thread()` before `loader.commit_ranges()` unmaps the previous image:
- Installs a minimal handler (`exit_sibling_thread`, calling raw `SYS_EXIT(0)`) on signal `SIG_EXEC_EXIT = 60`.
- Scans `/proc/self/task` via `getdents64` and sends `tgkill(self_pid, tid, 60)` to every TID other than `self_tid`.
- Retries up to **40 rounds × 1 ms `nanosleep` (~40 ms total)**.
- **Limitation / residual risk:** If `/proc/self/task` cannot be opened or a sibling thread ignores/delays signal delivery past ~40 ms (e.g., blocked in an uninterruptible state or deep signal mask), `terminate_other_threads()` returns without failing, and subsequent unmapping of non-overlapping previous segments can deliver `SIGSEGV` to a lingering sibling thread.

### 3.3 File-Backed `MAP_PRIVATE` ELF64 Loader (`crates/shim-core/src/elf_loader.rs`)
- Supports `aarch64` `ET_EXEC` and `ET_DYN` binaries with `PT_INTERP` dynamic linker loading, `#!` shebang recursion (`MAX_SHEBANG_DEPTH = 4`), and `EM_X86_64` dispatch to Box64 when configured.
- **Primary mapping path (zero-copy text sharing):** When `ph.p_filesz > 0` and `(p_vaddr % page_size) == (p_offset % page_size)`, each `PT_LOAD` segment is mapped via `mmap(seg_start, file_len, final_prot, MAP_PRIVATE | MAP_FIXED, fd, file_off)`.
  - Read-only code/rodata pages are **backed directly by the kernel page cache** and shared across all forked guest processes automatically.
  - Partial `.bss` tails inside the final writable file-backed page are zeroed; trailing `.bss` pages use anonymous `MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED`.
  - Preserves authentic `/proc/self/maps` entries and Linux `mremap(MREMAP_DONTUNMAP)` semantics required by Chromium/V8 `RemapPages`.
- **Fallback path:** Unaligned segments (or devices/filesystems rejecting file-backed `MAP_FIXED`) fall back to anonymous `PROT_READ | PROT_WRITE`, `read_exact_at()`, `flush_icache()` when executable, and `mprotect(final_prot)` (strict W^X).
- **Safety checks:**
  - `ET_DYN` reserves its full virtual span via kernel `mmap(PROT_NONE)` so it cannot collide with `shim-core` or `sigaltstack`.
  - `ET_EXEC` runs `check_et_exec_collisions()`, rejecting overlap with the `raw_host_syscall_svc` trampoline, `LoaderState`, active stack page, and `/proc/self/maps` entries outside `loader.prev_ranges` (allowing self-`execve`).
  - Fresh stack allocation: `GUEST_STACK_SIZE = 4 MiB` with a `PROT_NONE` guard page of `host_page_size.max(16384)` bytes below `stack_lo`.
  - Saves up to `MAX_SAVED_AUXV_BYTES = 512` bytes of guest `auxv` for `prctl(PR_GET_AUXV)` and synthetic `/proc/self/auxv`.
  - Virtual SUID/SGID transitions set `AT_SECURE = 1` and strip/suppress `LD_PRELOAD`.

---

## 4. `dl-session` Supervision & `DesktopService` Lifecycle

### 4.1 `dl-session` (`../dl-desktop/crates/dl-session/src/{main,supervisor}.rs`)
When `/usr/bin/dl-session` exists inside the guest rootfs, `DesktopService` launches it with `--run-dir /run/android-bridge --no-shell` (otherwise it falls back to the generated `dl-session.sh` script).
- Binds `<run-dir>/dl-launcher.sock` (`dl-ipc` v4, same-UID verification) and installs `SIGTERM`/`SIGINT` handlers (`SIGPIPE` ignored) backed by `AtomicBool` stop signaling.
- `Supervisor::start_session_daemons()` spawns (once, when enabled and present):
  - `dbus-daemon` (system bus at `<run-dir>/system_bus_socket`, symlinked to `/run/dbus/system_bus_socket`, plus session bus at `$XDG_RUNTIME_DIR/bus`), waiting up to 2 s per socket.
  - `pipewire` (waiting up to 1 s for `pipewire-0`) and `wireplumber`.
  - Optional `dl-shell` (disabled on Android via `--no-shell` when compositor/shell are hosted in-process).
- **App lifecycle:** Scans XDG `.desktop` entries, launches apps via `Command::spawn()` with `stdin(Stdio::null())`, tracks children in `instances`, reaps exited children on `list_instances()` / `shutdown_all()`, and terminates via `SIGTERM` (250 ms grace for single instance; 400 ms on `shutdown_all()`) followed by `kill()` + `wait()`.
- **Power transitions:** Atomically writes `<run-dir>/power_action` via `.tmp` + `rename`; rejects duplicate terminating transitions (`PowerOff`, `Reboot`, `Logout`) with HTTP-style `409`; `Lock`, `Suspend`, and `SwitchUser` leave the session running.
- **Known gap:** `dl-session::Supervisor` does **not** yet implement automatic restart or exponential backoff for crashed core daemons (`dbus-daemon`, `pipewire`, `wireplumber`, `dl-shell`).

### 4.2 `DesktopService` (`android/app/src/main/java/dev/ubuntu/desktop/DesktopService.kt`)
Declared as `android:exported="false"` with `foregroundServiceType="specialUse"`:
- **`onStartCommand()` (Phase C fix):** Explicitly stops itself when `intent == null` and returns **`START_NOT_STICKY`** (previously `START_STICKY`). After Android process death, the Activity and `Surface` context are gone, so restarting the FGS with a null intent violates Android 14+ foreground-service expectations and risks FGS restart timeouts.
- **Startup order:** Prepares runtime dirs and clears stale `/run/user-*`, `cgroup`, and `guest-run` state -> runs bounded 3 s `libgpuhost.so --probe` -> syncs DNS & registers `ConnectivityManager.NetworkCallback` -> calls `NativeBridge.nativeStartHost()` -> installs bundled `.deb` packages if stamp changed -> spawns `liblinuxshim.so` (`trackExit = true`) -> starts tracked `bus-shim-watcher` thread to wait (up to 200 × 100 ms) for `system_bus_socket` and attach `liblogindshim.so` -> polls trace logs, client/frame counters, and `power_action` marker every 500 ms.
- **`bus-shim-watcher` tracking (Phase C fix):** Stored in `@Volatile private var busShimWatcher: Thread?`; interrupted before spawning a new watcher on repeated start cycles and interrupted/cleared in `stopDesktop()`, with loop checks on `!Thread.currentThread().isInterrupted` so stale watchers never stack across stop/start cycles.
- **Child teardown in `stopDesktop()` (Phase C fix):** Snapshots and clears `childProcs` under synchronization, issues `destroy()` to all children up front, waits up to a shared **1,500 ms** grace deadline (`waitFor(remainingMs, TimeUnit.MILLISECONDS)`), and calls `destroyForcibly()` on any child still alive so orphaned guest daemons do not linger. `InterruptedException` is caught cleanly, forcing kill on live children and restoring the thread's interrupt flag.
- **`HostProbeActivity` bounded probe (Phase C fix):** Diagnostic runner in `HostProbeActivity.kt` now drains combined stdout/stderr on a daemon reader thread while waiting with `process.waitFor(5, TimeUnit.SECONDS)`, closing the stream and calling `destroyForcibly()` on timeout rather than blocking indefinitely inside `readText()`.

---

## 5. Zygote Go/No-Go Evaluation

> **Research reference only:** PocketNT (`everettjf/PocketNT`) is cited solely for architectural comparison from [`docs/architecture-elevation-audit.md`](./architecture-elevation-audit.md); zero code, branding, or design artifacts are copied.

PocketNT pre-forks a **session zygote** before threads or seccomp are active and dispatches new launches via a `BootSpec` payload plus inherited file descriptors over a socket because its guest ABI is **Windows ARM64 PE/NT**, which must bootstrap a user-mode NT kernel, session heap, and DLL environment per process. DroidLinux's guest ABI is **native ARM64 Linux ELF64** running directly on the Android Linux kernel.

| Evaluation Dimension | Pre-Forked Session Zygote (`BootSpec` + FD IPC) | Current Native `fork()` / `execve()` + File-Backed `MAP_PRIVATE` | Impact on DroidLinux |
|---|---|---|---|
| **Code/text page sharing** | Shares pre-mapped read-only libraries/DLLs from zygote parent address space | Kernel page cache already shares all aligned file-backed `MAP_PRIVATE` `PT_LOAD` segments across forked processes automatically | **No unique gain** for native Linux ELF binaries; `MAP_PRIVATE` already avoids duplicate physical text pages |
| **Foreign kernel boot cost** | Eliminates repeated user-mode NT kernel + `ntdll` bootstrap per app | No foreign kernel exists; `execve` only maps ELF + `PT_INTERP` and builds auxv/stack | **Problem does not exist** in DroidLinux |
| **Inherited FDs & stdio** | Must marshal arbitrary FDs, pipes, PTYs, and `SCM_RIGHTS` across zygote IPC; high risk of leaking host/session FDs across unrelated apps | Kernel `fork()` inherits FDs natively and `close_cloexec_fds()` enforces `FD_CLOEXEC` on `execve` | **Simpler & safer** without cross-app FD broker protocol |
| **Thread state & `SIGSYS_LOCK`** | Must fork strictly single-threaded before threads/seccomp start; still requires child runtime setup for `sigaltstack` and guest creds | Current `bpf.rs` traps non-`CLONE_THREAD` `SYS_CLONE`, forces COW fork, and calls `SIGSYS_LOCK.reset_in_fork_child()` + `ensure_child_sigaltstack()` | Native path already handles multi-threaded callers safely (remaining item: `CLONE_THREAD` `sigaltstack`) |
| **Memory mappings & ASLR** | Identical parent VA layout across all apps degrades per-process ASLR and complicates `ET_EXEC`/fixed-address isolation | Each `execve` receives fresh kernel-chosen `ET_DYN` base + 4 MiB stack with guard page; old segments unmapped on commit | **Stronger isolation & ASLR** with native `execve` |
| **Security isolation** | Introduces a privileged/shared template daemon holding rootfs/runtime FDs, widening blast radius if compromised; requires strict peer authentication, request validation, and sandbox re-application | Every process descends within the Android app UID sandbox with `PR_SET_NO_NEW_PRIVS`, active seccomp-BPF, and per-exec `AT_SECURE`/`LD_PRELOAD` suppression | **Lower attack surface** without a zygote IPC daemon |
| **Complexity & maintenance** | Adds a new IPC protocol, lifecycle daemon, FD table scrubbing, env/cwd/cgroup/umask restoration, and crash recovery | Uses standard Linux `fork()`/`execve()` semantics exercised by unmodified Debian/POSIX tooling | **Much lower complexity** |

### Decision: **NO Zygote in This Migration**

DroidLinux will **not** introduce a session zygote in this migration. File-backed `MAP_PRIVATE` ELF loading on the native Android Linux kernel already achieves text sharing without foreign-kernel boot overhead, while avoiding zygote ASLR weakening, FD-broker leaks, and IPC attack surface.

**Re-evaluation trigger:** Revisit only if **Phase K** benchmarks on representative ARM64 Android hardware demonstrate that cold app-launch latency dominated by `PT_INTERP`/dynamic-linker startup (e.g., `dl-terminal` / `dl-files` / GTK4 apps) exceeds the target budget **and** cannot be addressed by simpler Linux-native measures (`MAP_PRIVATE` tuning, `ld.so` cache, pre-warmed `dl-session` or `execve` fast paths). Any future zygote proposal must ship with a full threat model, FD-scrubbing contract, and per-process ASLR preservation plan.

---

## 6. Memory Accounting & Resource Limit Status

| Mechanism | Current Status | Detail / Source |
|---|---|---|
| `SYS_SETRLIMIT` / `SYS_PRLIMIT64` (`RLIMIT_AS`, `RLIMIT_DATA`) | **Finite caps skipped (returns `0`)** | Userland `execve` retains parent mappings until `loader.commit_ranges()`. Enforcing finite caps set in `pre_exec` (e.g., `glycin` -> `bwrap`) would fail `mmap()` with `-ENOMEM` (`handler.rs:3033-3070`). |
| `RLIMIT_MEMLOCK` (`mlock*` / `munlock*`) | **Trapped / stubbed** | Android imposes tiny `RLIMIT_MEMLOCK` on `untrusted_app`; trapped so keyring/login tools do not fail on unswapped mobile RAM (`bpf.rs:79-85`). |
| `shim-core` static arenas & limits | **Fixed compile-time bounds** | `GUEST_STACK_SIZE = 4 MiB` (+ `>= 16 KiB` `PROT_NONE` guard), `SIGALTSTACK_SIZE = 512 KiB`, `MAX_TRACKED_RANGES = 64`, `MAX_EXEC_ARGS = 128`, `MAX_EXEC_ENVS = 128`, `ARG_ARENA_SIZE = 16 KiB`, `ENV_ARENA_SIZE = 32 KiB`, `MAX_SAVED_AUXV_BYTES = 512`, `MAX_SHEBANG_DEPTH = 4`, `MAX_DIR_MERGES = 16`, `MAX_SHM_SLOTS = 32`. |
| Host cgroups / guest `memory.max` | **Not available (rootless Android)** | Unprivileged `untrusted_app` cannot create or enforce kernel memory cgroups on guest apps. |
| Android memory pressure (`onTrimMemory` / `onLowMemory`) | **Missing** | No host-to-`dl-session` pressure notification adapter yet. |
| `fakeroot-shm` arena accounting | **Fixed 4,096-entry v1 table** | Redesign (robust locking, dynamic growth/eviction, persistence) tracked under Phase D (`docs/memory-architecture.md` pending). |
| `HostProbeActivity` execution bound | **5 s timeout enforced (static)** | Concurrent reader thread + `waitFor(5, TimeUnit.SECONDS)` + stream close + `destroyForcibly()`. (`android:exported="true"` hardening remains scheduled for Phase J.) |

---

## 7. Phase K Verification Criteria

Before closing Phase C or reconsidering the zygote decision, Phase K must capture reproducible **before/after** measurements on identical ARM64 Android hardware (plus a 16 KiB page-size Android 15+ device when available):

1. **Process creation latency:** `fork()` / `vfork()` / `posix_spawn()` / `execve()` p50/p95/p99 latency for minimal static ELF, `/bin/sh -c true`, dynamically linked `dl-terminal`, and a GTK4/Electron guest binary.
2. **File-backed `MAP_PRIVATE` text sharing & RSS:** Compare `Pss` / `Shared_Clean` / `Private_Dirty` across 3 concurrent instances of the same guest binary (confirming zero duplicate clean text pages and `.bss` isolation).
3. **Multi-threaded `fork()` & `execve()` stress:** Hammer concurrent `pthread_create` + `fork()` + `execve()` + `SIGKILL` loops (verifying zero `SIGSYS_LOCK` deadlocks, zero `terminate_other_threads()` survivor crashes, and `CLONE_THREAD` stack headroom).
4. **`envp` `-E2BIG` boundary:** Verify behavior at and above `MAX_EXEC_ENVS` / `ENV_ARENA_SIZE` (after closing the silent-truncation gap).
5. **Lifecycle & orphan-reaper tests:**
   - Repeated `DesktopService` start/stop cycles (verify zero stacked `bus-shim-watcher` threads and zero surviving `liblinuxshim.so` / `liblogindshim.so` / `dbus-daemon` / `pipewire` processes after 1,500 ms teardown).
   - Process-death simulation (`am kill` / null-intent `onStartCommand`) on Android 14+ (verify clean stop with zero FGS timeout crashes).
   - `HostProbeActivity` timeout test with a hanging stub binary (verify UI reports timeout after ~5 s without blocking).
6. **Zygote decision gate:** Re-open zygote evaluation **only** if measured cold app-launch latency fails product targets on representative hardware and non-zygote optimizations cannot meet them.
