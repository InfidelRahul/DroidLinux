# Conventional Linux Host Adapter

Conventional Linux is a first-class host target, not an Android compatibility mode.

> **Repository ownership:** Per `docs/ANDROID_INTEGRATION.md`, conventional Linux desktop integration lives in sibling **`DLDesktop`** (`../dl-desktop/crates/dl-platform-linux`), not inside `DroidLinux`. `DroidLinux` owns Android host integration (`dl-platform-android`, `android-jni`, `android/`) and the rootless Linux runtime, and depends one-way on `DLDesktop`. Keep Android-only APIs out of `DLDesktop` and `dl-platform-linux`.

## Design

- Implement a dedicated Linux host adapter (`dl-platform-linux` in sibling `DLDesktop`) using native Linux APIs.
- Reuse shared Rust runtime, session, protocol and desktop logic (`dl-core`, `dl-graphics`, `dl-design`, `dl-ipc`, `dl-ui`, `dl-kit`, `dl-shell`, `dl-compositor`, `dl-session`).
- Keep Linux-specific syscalls and device integration behind explicit modules.
- Do not require root for normal desktop operation. Isolate optional privileged functionality.
- Use XDG base directories and runtime directory conventions where appropriate.
- Respect the logged-in user's permissions and session environment.
- Integrate with the host compositor/session intentionally; do not assume a single display server or desktop environment.

## Capabilities

Represent host features as capabilities:
- display/output and presentation backend;
- input devices and seat;
- GPU/render backend;
- audio backend;
- file portal / host file access;
- process/session supervisor;
- clipboard integration;
- power and thermal hints where available.

Probe capabilities at runtime and provide explicit unsupported/degraded states. Avoid distro-name checks as capability detection.

## Process and security

- Run as the ordinary user.
- Do not change ownership or permissions outside app-managed directories.
- Avoid broad access to `/dev`, `/proc`, `/sys` and host home directories.
- Use portal APIs or explicit user selection for host file access where practical.
- Handle logout, compositor restart, device removal and user-session shutdown.

## Packaging

- Separate portable Rust binaries/libraries from distro-specific packaging.
- Document required shared libraries, protocols, kernel features and optional acceleration.
- Test at least one mainstream Linux distribution and one alternative distribution where feasible.
- Do not assume systemd is present. Support or explicitly document the chosen session supervisor.
