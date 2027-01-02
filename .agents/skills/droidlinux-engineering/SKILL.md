---
name: droidlinux-engineering
description: Primary engineering skill for the DroidLinux repository (Android host integration and rootless Linux runtime, consuming sibling DLDesktop one-way). Use for Rust-first systems programming, Linux runtime and compatibility layers, Android host integration, conventional Linux boundary coordination with DLDesktop's dl-platform-linux, Wayland/IPC, security, testing, performance, builds, and releases.
---

# DroidLinux Engineering

## Mission

Build and maintain DroidLinux as a portable Linux runtime and Android host for the DLDesktop platform. **Rust is the default implementation language and is expected to account for approximately 90% of the codebase.** Kotlin is a narrow Android integration layer, not the place to reimplement runtime logic. Conventional Linux host support uses its own adapter (`dl-platform-linux` in sibling `DLDesktop`) while sharing platform-independent Rust components.

The priorities, in order:

1. Soundness, security and data integrity.
2. Correct Linux and Wayland behavior.
3. Portability across supported host platforms and guest distributions.
4. Reliability under Android lifecycle and resource pressure.
5. Performance measured on representative hardware.
6. Maintainability and implementation simplicity.

## Mandatory workflow

Before changing code:

1. Inspect the current branch, working tree, recent commits and repository tree.
2. Read the root README, `Cargo.toml`, crate manifests, build scripts, CI workflows, relevant source, tests and current blueprint.
3. Trace the actual call path across Kotlin/JNI/Rust/process/IPC boundaries. Do not infer behavior from names or comments alone.
4. Identify the owning crate and public contracts. Prefer fixing a responsibility in its owning layer over adding cross-layer workarounds.
5. Determine target triples, feature flags, `no_std` constraints, Android API level, kernel assumptions and conventional Linux requirements.
6. Establish a baseline: existing tests, compiler warnings, lint state, binary size or performance metric when relevant.
7. Write a concise plan for non-trivial work. Prefer a small vertical slice over broad refactors.

After changing code:

1. Run formatting, targeted tests, relevant crate tests and workspace checks.
2. Cross-compile every affected target that can be built in the environment.
3. Inspect diffs for accidental API, ABI, protocol, file-format and dependency changes.
4. Update tests and docs with behavior, not implementation trivia.
5. Report exactly what ran and what did not run.

## Language and implementation policy

- Start in Rust unless the change is specifically Android framework UI/lifecycle/permission code or another platform API that cannot reasonably be owned in Rust.
- Keep Kotlin thin: Activity/Service lifecycle, SAF, notifications, Android permission APIs, Surface ownership, input event collection, and JNI invocation.
- Keep guest OS behavior, protocol state machines, filesystem policy, session orchestration, and shared algorithms in Rust where practical.
- Do not create a Rust abstraction merely to wrap a one-line Kotlin framework call. Keep the boundary small and explicit.
- Avoid duplicated implementations between Android and conventional Linux. Put portable logic in shared Rust crates and inject platform capabilities through traits or narrow FFI interfaces.
- Do not add dependencies without a reason. Prefer the standard library and already adopted crates where practical. Check licensing, maintenance, MSRV, feature footprint and target compatibility before adding a dependency.

## Two-repository architecture boundary

Per `docs/ANDROID_INTEGRATION.md`, `Cargo.toml`, and `.github/workflows/ci.yml`, ownership is split **one-way** across sibling checkouts (`DL/` and `dl-desktop/`, referenced via `../dl-desktop` path dependencies):

- **`DroidLinux` (this repository)** owns Android host integration and the rootless Linux runtime:
  - Android host layer: `android/`, `crates/dl-platform-android`, `crates/android-jni`
  - Rootless Linux runtime and probes: `crates/shim-core`, `crates/fakeroot-shm`, `crates/logind-shim`, `crates/host-probe`, `crates/gpu-host`, `crates/preload-fastpath`
  - Legacy `crates/wayland-bridge` (retained for `audio_bridge`, `vaapi_bridge`, and `--no-default-features` fallback)
- **Sibling `DLDesktop` (`../dl-desktop`)** owns:
  - Platform-independent desktop crates: `dl-core`, `dl-graphics`, `dl-design`, `dl-ipc`, `dl-ui`, `dl-kit`, `dl-shell`, `dl-compositor`, `dl-session`
  - Conventional Linux host adapter: `dl-platform-linux`
  - First-party apps (6): `dl-files`, `dl-terminal`, `dl-settings`, `dl-monitor`, `dl-about`, `dl-edit`

`DroidLinux` depends one-way on `DLDesktop`; `DLDesktop` must stay free of Android SDK/NDK/runtime dependencies.

## Architecture boundaries

Use these conceptual layers; map them to the actual repository before moving files:

- **Shared Rust core:** configuration, lifecycle state machines, guest/session model, filesystem policy, protocol logic, capability model, errors and telemetry.
- **Linux runtime/compatibility:** syscall mediation, signal handling, VFS, process credentials, ELF loading, guest compatibility shims and Linux-specific adapters.
- **Wayland/compositor boundary:** protocol objects, clients, surfaces, buffers, outputs, seats, input, clipboard, presentation and GPU handoff.
- **Host adapters:** Android adapter (`DroidLinux`'s `dl-platform-android` / `android-jni`) and conventional Linux adapter (sibling `DLDesktop`'s `dl-platform-linux`). Platform-specific calls stay here.
- **Guest distribution:** rootfs, packages, init/session programs and distro configuration. Never assume Ubuntu or Debian paths or package names in shared core.
- **Desktop shell:** desktop state and UI behavior. It is a real Wayland desktop client or compositor-integrated shell, not a fake window manager layered over a single guest screenshot.

Do not let `android-jni` become a dumping ground for portable runtime logic. Do not let a Linux-only crate import Android APIs. Do not make the guest distribution responsible for host policy.

## Rust quality bar

Follow [references/rust-engineering.md](./references/rust-engineering.md) for idioms, APIs, errors, modules, traits, generics, feature design and workspace hygiene.

Follow [references/unsafe-ffi.md](./references/unsafe-ffi.md) for every unsafe block, JNI/FFI boundary, raw pointer, signal handler, syscall boundary, shared memory region and manually implemented `Send`/`Sync`.

Follow [references/linux-runtime.md](./references/linux-runtime.md) for process, syscall, VFS, ELF, credentials and rootfs behavior.

Follow [references/wayland-ipc.md](./references/wayland-ipc.md) for protocol framing, object lifetimes, FD passing, peer credentials, clipboard and bridge security.

Follow [references/concurrency-performance.md](./references/concurrency-performance.md) for threading, async/blocking decisions, lock discipline, bounded resources and profiling.

Follow [references/security-filesystem.md](./references/security-filesystem.md) for hostile rootfs content, path containment, symlinks, archive extraction, SAF, IPC and trust boundaries.

Follow [references/testing-ci.md](./references/testing-ci.md) for validation, cross-compilation, fuzzing, Miri, integration tests and evidence labels.

## Android and Linux host policy

- Android is not a conventional Linux host. Respect app sandboxing, SELinux, scoped storage, foreground-service policy, Activity/Service lifecycle, Surface lifetime and vendor-specific process management.
- Conventional Linux should use native OS facilities and normal user permissions. Do not require root unless a specific optional feature genuinely requires it and is clearly isolated.
- A host adapter exposes capabilities, not platform identity. Shared code should ask for capabilities such as surface presentation, input source, file portal, audio endpoint, GPU backend or session supervisor.
- Do not spoof game identity, bypass Android security boundaries, or assume hidden vendor APIs are stable.
- Treat Android process death, surface loss, orientation change and service restart as normal state transitions.
- See [references/android-host.md](./references/android-host.md) and [references/linux-host.md](./references/linux-host.md).

## Repository orientation

- See [references/repository-map.md](./references/repository-map.md) for the current crate inventory, Android Kotlin sources, sibling `DLDesktop` layout, rootfs stages, docs, scripts, and audit habits.

## Product constraints

- Support compatible ARM64 Android devices without root as a primary use case, but do not hard-code one phone model.
- Support conventional Linux systems through a first-class adapter (`dl-platform-linux` in sibling `DLDesktop`).
- Keep the guest distro replaceable. Debian 13 (Trixie) is the current rootfs validation target (replacing the earlier Ubuntu baseline), not a dependency.
- The desktop must be touch-first and portrait-first while retaining desktop semantics and real windows.
- Preserve existing user data and on-disk layout. Any migration must be explicit, transactional and reversible.

## Design discipline

Apply KISS, DRY, SOLID and YAGNI pragmatically:

- One clear owner for each invariant.
- Prefer explicit data flow and typed states over boolean combinations and hidden globals.
- Prefer small modules with cohesive responsibilities.
- Avoid premature plugin systems, generic frameworks and speculative abstractions.
- Do not duplicate logic merely to avoid a small shared helper.
- Do not compress code at the expense of readability.
- Avoid broad rewrites when a focused correction solves the issue.

## Completion criteria

A task is complete only when:
- the implementation matches the intended behavior;
- relevant edge cases and failure paths are handled;
- security and concurrency implications are reviewed;
- tests cover the behavior at the right layer;
- all performed validation is reported honestly;
- docs are updated where architecture, behavior, configuration or user-facing operation changed.

A successful compile is not proof of runtime correctness. A test script existing is not proof it passed. A GPU proxy existing is not proof of hardware acceleration. A Wayland global being advertised is not proof that its protocol is correctly implemented.
