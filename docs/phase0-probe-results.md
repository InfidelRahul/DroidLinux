# Phase 0 `host-probe` Capture Results

## Capture 1 — Local Termux (`untrusted_app_27`, `targetSdk=28`)

- **Date**: 2026-12-24
- **Binary**: `target/aarch64-linux-android/release/host-probe` (staged to `android/app/src/main/jniLibs/arm64-v8a/libhostprobe.so`)
- **Kernel**: `6.6.127-android15-8-g9219fdbf541a-ab16467006-4k` (`aarch64`)
- **SELinux**: `u:r:untrusted_app_27:s0:c161,c257,c512,c768`
- **Identity**: `uid=10417 euid=10417 gid=10417 egid=10417`
- **Page size**: `4096` bytes
- **Existing seccomp**: `Seccomp=2`, `NoNewPrivs=0` (stacking our filter succeeds)

| Probe | Status | Observed Result | Implication for Phase 1–2 |
| --- | --- | --- | --- |
| `seccomp` IP offset | **PASS** | `si_call_addr - svc_symbol = +4`, `uc_mcontext.pc - svc_symbol = +4` | Whitelist `raw_host_syscall_svc + 4` in BPF |
| `seccomp` whitelist | **PASS** | `pass_raw=true`, `trap_other=true`, `wrong(+0)` trapped | IP-based self-syscall bypass works reliably |
| `mmap(RW) -> mprotect(RX)` | **PASS** | Returned `42` | Userland ELF64 loader RW→RX path works |
| `memfd_create -> mmap(RX)` | **PASS** | `MAP_PRIVATE` & `MAP_SHARED` returned `42` | Synthetic `memfd` mappings supported |
| `mmap(RWX)` (info) | **PASS** | Returned `42` | Not relied on; ELF loader stays W^X (RW→RX) |
| `CONFIG_SYSVIPC` | **SIGNALED** | Killed child with `SIGSYS` (sig 31) | Host Zygote seccomp blocks SysV IPC; `fakeroot-shm` fallback **required** |
| `openat(O_PATH\|O_DIRECTORY)` | **PASS** | Opened `/system` and walked `bin` → `/system/bin` | `O_PATH` prefix cache & safe path walker viable |
| `/dev/kgsl-3d0` | **OPEN_RDWR** | `mode=666` | Direct Adreno Turnip + Zink path accessible |
| `/dev/mali0` | **ABSENT** | `ENOENT` | Not a Mali device |
| `/dev/dri/renderD128` | **DENIED** | `EACCES` | Do not depend on DRM render node |

Note: `/proc/sys/kernel/osrelease` was denied by SELinux in `untrusted_app_27`, so `host-probe` falls back to `SYS_uname` (`160`).

## Capture 2 — Standalone APK (`untrusted_app_34`, `targetSdk=35`)

- **Date**: 2026-12-24
- **Binary**: `lib/arm64-v8a/libhostprobe.so` inside `android/app/build/outputs/apk/debug/app-debug.apk`
- **Kernel**: `6.6.127-android15-8-g9219fdbf541a-ab16467006-4k` (`aarch64`)
- **SELinux**: `u:r:untrusted_app_34:s0:c47,c256,c512,c768`
- **Identity**: `uid=10047 euid=10047 gid=10047 egid=10047`
- **Page size**: `4096` bytes
- **Existing seccomp**: `Seccomp=2`, `NoNewPrivs=0` (`prctl=0`)
- **Exit code**: `0` (**Phase 1 readiness: `READY`**)

| Probe | Status | Observed Result |
| --- | --- | --- |
| `seccomp` IP offset | **PASS** | `si_call_addr - svc_symbol = +4`, `uc_mcontext.pc - svc_symbol = +4` |
| `seccomp` whitelist | **PASS** | `pass_raw=true`, `trap_other=true` (`other_delta=+4`), `wrong(+0)` trapped |
| `mmap(RW) -> mprotect(RX)` | **PASS** | Returned `42` |
| `memfd_create -> mmap(RX)` | **PASS** | `MAP_PRIVATE` & `MAP_SHARED` returned `42` |
| `mmap(RWX)` (info) | **PASS** | Returned `42` |
| `CONFIG_SYSVIPC` | **SIGNALED** | Killed child with `SIGSYS` (sig 31); `fakeroot-shm` fallback required |
| `openat(O_PATH\|O_DIRECTORY)` | **PASS** | Walked `/system/bin` |
| `/dev/kgsl-3d0` | **OPEN_RDWR** | `mode=666` (Adreno 830 direct access confirmed) |
| `/dev/mali0` | **ABSENT** | `ENOENT` |
| `/dev/dri/renderD128` | **DENIED** | `EACCES` |

## Pending External Captures

1. **`adb shell` (static musl build)**: Optional verification on a host with `aarch64-linux-musl-gcc` + `adb`.
