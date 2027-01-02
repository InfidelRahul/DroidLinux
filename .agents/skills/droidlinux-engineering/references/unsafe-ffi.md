# Unsafe Rust, FFI, JNI and ABI Contracts

Unsafe Rust is expected in low-level runtime work, but it must be isolated, justified and reviewable. Rust's type system does not validate raw-pointer provenance, external ABI correctness, signal-safety or kernel contracts.

## Rules for every unsafe block

- Keep unsafe blocks as small as possible.
- Put a `// SAFETY:` comment immediately before each unsafe operation or compact unsafe block.
- Explain the actual preconditions and why they hold here. "Pointer is valid" is not an explanation.
- Prefer safe wrappers that validate arguments and expose safe APIs to the rest of the crate.
- Never use unsafe to bypass borrow checking, silence Send/Sync errors or avoid a small copy without evidence.
- Do not use `transmute` for convenience.
- Do not implement `Send` or `Sync` manually without a written proof of ownership, aliasing, mutation and lifetime invariants.
- Do not return references derived from foreign pointers unless their lifetime and validity are rigorously tied to an owner.
- Avoid panics and Rust unwinding across C/JNI/extern ABI boundaries.

## Unsafe API contracts

Every `unsafe fn` and `unsafe trait` needs a `# Safety` section that states caller/implementor obligations. Prefer `unsafe_op_in_unsafe_fn` so unsafe operations remain explicitly scoped even inside unsafe functions.

For pointer APIs, specify:
- nullability;
- alignment;
- readable/writable byte length;
- initialization requirements;
- aliasing and mutation rules;
- lifetime and ownership;
- whether the callee retains the pointer;
- thread affinity and synchronization;
- valid values and termination rules.

## FFI and JNI

- Keep JNI exports in the adapter crate. Do not leak `JNIEnv`, `JObject` or Android-specific types into shared crates.
- Verify Java/Kotlin method names, signatures, ownership and nullability against Rust exports.
- Treat Java strings and arrays as foreign memory. Respect JNI lifetime rules and release acquired resources.
- Do not retain local JNI references after the native call. Use global references only with explicit lifecycle ownership and deletion.
- Do not assume JNI calls are valid from arbitrary native threads. Attach/detach threads correctly when required.
- Do not hold Rust locks while calling into Java if callbacks can re-enter native code.
- Translate Rust errors into stable, documented Java-visible results. Never expose Rust panic text as a protocol.
- Catch panics at the outermost boundary only when unwind is enabled and recovery is actually safe. Do not pretend catching a panic repairs corrupted state.
  - **Repository note:** root `Cargo.toml` sets `panic = "abort"` in both `[profile.release]` and `[profile.dev]` (for `#![no_std]` `shim-core`), so `std::panic::catch_unwind` is unreachable unless unwinding is enabled (see e.g. `crates/android-jni/src/dl_host.rs`).
- Do not unwind through `extern "C"` or JNI frames.
- Keep ABI structs versioned or size-tagged if they may evolve. Check alignment, integer widths and ownership across the boundary.

## Native handles and Android Surface

- Model `ANativeWindow`/Surface ownership explicitly: acquire, retain, release and detach exactly once.
- A surface may disappear while the service or guest continues. Make attach/detach idempotent and race-safe.
- Do not render to a stale surface pointer.
- Do not block the Android UI thread on compositor startup, extraction, socket I/O or guest process waits.
- Ensure native shutdown joins or cancels workers before freeing shared state.

## Syscalls and signal handlers

- Validate syscall arguments before pointer access or state mutation.
- Treat kernel structures as ABI data: validate size, alignment, version and flags.
- Signal handlers must obey async-signal-safety. Do not allocate, lock ordinary mutexes, log through normal logging frameworks, perform complex Rust drops or call non-async-signal-safe functions.
- Keep SIGSYS/SIGSEGV handling minimal and document exactly which signal contexts and syscalls are supported.
- Avoid invoking Rust code that may panic or allocate from signal context.
- Do not assume all libc functions are signal-safe.
- Test signal and syscall behavior on the actual target kernel; host tests are insufficient evidence for Android vendor kernels.

## Shared memory and mmap

- Check mapping length, page alignment, offsets, file descriptor validity, protections and lifetime.
- Never create Rust slices from a mapping until bounds, initialization and exclusive/shared access rules are established.
- Define synchronization for shared memory explicitly; `mmap` alone does not make concurrent access safe.
- Treat untrusted lengths and offsets as hostile. Use checked arithmetic and upper bounds.
- Ensure unmap/close order cannot invalidate live references.
- Document cache-coherency and device-buffer ownership where DMA/GPU memory is involved.

## Review checklist

- Is unsafe genuinely necessary?
- Is there a safe crate or abstraction already in use?
- Is each unsafe operation locally justified?
- Are all pointer/FD/Surface lifetimes explicit?
- Can panic or unwinding cross an ABI boundary?
- Are signal handlers async-signal-safe?
- Are manual Send/Sync impls proven?
- Are adversarial tests and target-specific tests present?
- Can the unsafe code be moved behind a smaller safe interface?

Further reading:
- https://doc.rust-lang.org/nomicon/
- https://doc.rust-lang.org/reference/behavior-considered-undefined.html
- https://doc.rust-lang.org/std/keyword.unsafe.html
- https://microsoft.github.io/rust-guidelines/guidelines/correctness/index.html
