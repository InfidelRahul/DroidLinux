# DroidLinux Benchmarking & Validation Protocol

> **Policy:** Never fabricate benchmark numbers. Every result must record exact hardware, kernel, OS/distro, build profile, environment tag (`conventional-linux`, `emulator`, or `android-device`), and before/after commit SHAs.

---

## 1. Reproducible Harness

Run [`scripts/benchmark-runtime.py`](../scripts/benchmark-runtime.py):

```sh
python3 scripts/benchmark-runtime.py \
  --env android-device \
  --iterations 50 \
  --out probe-output/bench-after.json \
  --cmd /bin/true
```

Unmeasured metrics are emitted explicitly as `null`.

## 2. Required 12-Metric Matrix

| # | Metric | How to Measure | Status |
|---|---|---|---|
| 1 | Application launch | `benchmark-runtime.py --cmd <app>` (p50/p95/p99 cold/warm) | Harness ready; **device baseline pending** |
| 2 | Process creation | `fork()`/`vfork()`/`posix_spawn()`/`execve()` microbenchmark under `shim-core` | **Pending ARM64 device** |
| 3 | Memory (idle + multi-proc RSS) | `Pss`/`Shared_Clean`/`Private_Dirty` across 3 instances via `/proc/<pid>/smaps_rollup` | **Pending ARM64 device** |
| 4 | Shared memory reuse | Compare `Shared_Clean` of `MAP_PRIVATE` ELF segments + `fakeroot-shm` slot count | **Pending ARM64 device** |
| 5 | GPU throughput | Timed offscreen + swap Vulkan/GLES workload via `gpu-host` / `dl-platform-android` | **Pending ARM64 device** |
| 6 | Presentation latency | `Choreographer` `frameTimeNanos` -> `eglSwapBuffers` + `SYNC_FD` completion | **Pending ARM64 device** |
| 7 | Display pacing / missed frames | `ExtendedRenderMetrics` frame times at 60/120 Hz | **Pending ARM64 device** |
| 8 | CPU utilization | `/proc/stat` + per-thread CPU% idle vs workload | **Pending ARM64 device** |
| 9 | Audio latency & stability | `aaudio.sock` / PipeWire loopback round-trip + underrun count | **Pending ARM64 device** |
| 10 | End-to-end input latency | Touch/key timestamp -> compositor commit -> frame present | **Pending ARM64 device** |
| 11 | Long-run stability | Multi-hour desktop + app churn + rotation soak test | **Pending ARM64 device** |
| 12 | Failure recovery | Kill-9 `fakeroot-shm` holder, `EGL_CONTEXT_LOST`, HDMI unplug, `dl-session` daemon crash | **Pending ARM64 device** |

## 3. Zygote Re-Evaluation Gate

Per [`docs/process-architecture.md`](./process-architecture.md), DroidLinux stays zygote-free unless before/after ARM64 Android measurements show cold launch latency failing target budgets after Linux-native optimizations.
