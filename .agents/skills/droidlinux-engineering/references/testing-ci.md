# Testing, CI, Cross-Compilation and Release Evidence

Testing must validate contracts at the layer where they can fail.

## Test pyramid

- **Unit tests:** parsers, state machines, path policy, config, syscall argument validation, protocol state transitions.
- **Property tests:** wire framing, path normalization, ELF parsing, archive entries, integer/offset bounds.
- **Fuzz tests:** untrusted parsers, protocol messages, archive metadata, ELF and configuration inputs.
- **Integration tests:** Unix sockets, SCM_RIGHTS, child processes, rootfs behavior, clipboard and host adapter boundaries.
- **End-to-end tests:** real Wayland clients, actual Android UI/Surface/SAF, conventional Linux desktop session.
- **Performance tests:** startup, input latency, frame pacing, memory, CPU, GPU and file-transfer throughput.

## Actual CI workflow (`.github/workflows/ci.yml`)

Workspace commands require a sibling checkout of **`dl-desktop`** (`InfidelRahul/DLDesktop`, branch `main`) alongside `DL/` (`DroidLinux`).

`host-checks` job (`ubuntu-24.04-arm`):

```bash
# Non-Android host tests (from DL/)
cargo test --workspace --exclude shim-core --exclude dl-platform-android --exclude android-jni

# Cross-check preload-fastpath for full glibc guest target (from DL/)
cargo build --release -p preload-fastpath --target aarch64-unknown-linux-gnu

# DLDesktop compliance checks and SBOM (from dl-desktop/)
cargo generate-lockfile && ./scripts/compliance-check.sh --sbom
```

`android-ndk-check` job (`ubuntu-24.04`, Android NDK required):

```bash
# Build static libxkbcommon.a for Android API 28 (from DL/)
./scripts/build-libxkbcommon-android.sh
export DL_XKBCOMMON_LIB_DIR="$PWD/../dl-desktop/target/android-deps/lib"

cargo check -p dl-platform-android --target aarch64-linux-android
cargo build --release -p android-jni --features android-jni/dl-compositor --target aarch64-linux-android
cargo build --release -p shim-core --target aarch64-linux-android

# Build debug APK via committed Gradle wrapper (from DL/android/)
./gradlew assembleDebug --no-daemon
```

Note: `android-ndk-check` also installs `target/aarch64-linux-android/release/libdesktop_host.so` into `android/app/src/main/jniLibs/arm64-v8a/libdesktop_host.so` before running Gradle.

## Rust validation (general best practices)

Recommended checks consistent with the repository toolchain and feature matrix:

```bash
cargo fmt --all -- --check
cargo check --workspace
cargo test --workspace
cargo clippy --workspace --all-targets
```

Note: `cargo fmt --check` and `cargo clippy` are recommended checks not yet enforced in `.github/workflows/ci.yml`. Respect `no_std` (`shim-core`, `fakeroot-shm`), target-specific features, and sibling `dl-desktop` requirements; do not assume every crate compiles under an unfiltered host command.

For unsafe code:
- use Miri where supported;
- add adversarial tests;
- review pointer/aliasing/lifetime invariants;
- use sanitizers where target/toolchain support exists;
- do not treat Miri as proof of all FFI or kernel behavior.

For concurrency:
- consider Loom for small synchronization models where practical;
- stress cancellation, shutdown and reconnect;
- test bounded queue exhaustion and client disconnects.

For parsers and protocol code:
- fuzz arbitrary bytes and malformed lengths;
- test truncation, overflow, duplicate IDs, invalid state transitions and resource exhaustion.

## Cross-target matrix

At minimum, plan separate validation for:
- host Linux development/test target;
- `aarch64-linux-android` native target;
- conventional Linux ARM64;
- conventional Linux x86_64 if it is a supported product target;
- `no_std` configurations and feature combinations.

Do not claim a target is supported merely because it appears in a Cargo target list.

## Evidence labels

Every report must label evidence precisely:

- **Static inspection:** source/configuration reviewed only.
- **Host test:** tests executed on the development host.
- **Cross-compiled:** target binary built, not executed on target.
- **Emulator test:** executed on a named Android emulator/API image.
- **Physical-device test:** executed on an identified device and OS/build.
- **Long-run test:** duration and workload recorded.
- **Benchmark:** workload, environment, baseline and result recorded.

Do not call a compile a test. Do not call a smoke test full conformance. Do not claim GPU acceleration without evidence of the actual rendering path.

## CI

- Run formatting, check, tests, Clippy and target builds in CI where feasible.
- Cache Cargo artifacts safely but avoid stale build output being mistaken for current output.
- Keep secrets out of logs and build artifacts.
- Pin actions and toolchains according to repository security policy.
- Publish reproducible artifacts with checksums and build metadata.
- Fail CI on formatting, tests and critical lints rather than silently skipping them.

## Release readiness

- Verify version, package identity, ABI, signing, permissions and migration behavior.
- Test upgrade from the previous release with existing rootfs and user data.
- Test fresh install, interrupted install, rollback/reset and low-storage conditions.
- Verify native libraries and executables are packaged and loadable on each target.
- Provide a concise known-limitations list.
