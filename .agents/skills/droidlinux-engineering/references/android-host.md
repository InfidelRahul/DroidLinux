# Android Host Adapter

Android integration should remain a thin adapter around shared Rust runtime behavior.

## Responsibilities

Kotlin/Android owns:
- Activity and foreground Service lifecycle;
- Android permissions and scoped storage / SAF;
- notifications and user-visible session controls;
- Surface and input event acquisition;
- Android clipboard API access;
- framework audio/display APIs when needed;
- calling stable JNI interfaces and presenting errors.

Rust owns where practical:
- runtime/session state machine;
- guest process orchestration;
- protocol and clipboard state;
- path validation and guest filesystem policy;
- file transfer policy after a URI stream is supplied;
- host capability abstraction and shared desktop logic.

## Lifecycle

- Treat Activity recreation, orientation change, surface detach, app backgrounding and process death as expected.
- A running guest session must not be confused with a visible Activity.
- Keep long-lived work in the appropriate service/runtime owner, not an Activity field.
- Make start/stop requests idempotent and race-safe.
- Surface attach/detach must be explicit and synchronized with native rendering.
- Reconnect UI to an existing session rather than starting duplicate sessions.
- Persist durable configuration, not native pointers, socket objects or transient UI state.
- Do not block the main thread on archive extraction, process startup, socket I/O or waits.

## JNI contract

- Keep Kotlin declarations and Rust exports in lockstep.
- Prefer small stable calls with explicit arguments and return values.
- Avoid passing large object graphs through JNI.
- Define ownership and lifetime for every Surface, FD, byte array and callback.
- Do not call Java while holding locks that Java callbacks can re-enter.
- Convert exceptions and Rust errors into stable error results.
- Test JNI method signatures and lifecycle on-device.

## Android storage

- Use SAF for user-selected files and folders.
- Persist URI permissions only when needed and handle permission revocation.
- Do not assume `/sdcard` is freely writable.
- Stream import/export and validate all guest-relative destinations in Rust.
- Do not trust guest home-directory values or file-picker display names.
- Ensure partial files are cleaned up and collision handling never overwrites silently.

## Compatibility

- Check `minSdk`, `targetSdk`, compile SDK, NDK and ABI filters against the current build configuration.
- Keep ARM64 as the current primary ABI if that remains the product requirement; do not hard-code it into portable core logic.
- Do not depend on hidden vendor APIs without a tested fallback.
- Avoid game identity spoofing or claims that an app can force Android's resource allocator into game mode.
- Record device-specific observations separately from platform guarantees.

## Verification

Distinguish:
- Kotlin unit/local tests;
- Rust host tests;
- Android target cross-compilation;
- emulator tests;
- physical-device tests on a named OS/build/device;
- long-running thermal/memory-pressure tests.

A host test cannot establish Surface behavior, Android SELinux policy or vendor-kernel behavior.
