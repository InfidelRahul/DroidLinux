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

## Pending Captures (Before Starting Phase 1 `shim-core`)

1. **`adb shell` (static musl build)**: Run on a host with `aarch64-linux-musl-gcc` + `adb` (not runnable in arm64 Termux because `~/Android/Sdk/platform-tools/adb` is `x86_64`).
2. **Standalone APK `untrusted_app` (`targetSdk=35`)**: Build and install `android/` via Gradle and confirm `libhostprobe.so` passes `RW->RX`, `memfd RX`, and `seccomp` under the stricter `untrusted_app` SELinux domain (not just Termux's `untrusted_app_27`).
