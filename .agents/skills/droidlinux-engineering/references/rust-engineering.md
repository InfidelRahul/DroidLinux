# Rust Engineering Standard

Rust is the primary language for DroidLinux. Write idiomatic, explicit, boring Rust. Prefer compiler-checked invariants over comments and runtime convention.

## Workspace and crate design

- Keep crate responsibilities narrow and dependency direction acyclic.
- Shared crates must not depend on Android framework bindings or app-specific types.
- Separate portable protocol/state logic from OS syscalls and FFI.
- Keep `default-features = false` where it materially reduces target footprint; do not cargo-cult it.
- Declare features deliberately. Avoid features that silently change ABI, security policy or runtime behavior.
- Avoid duplicate versions of foundational crates when they increase binary size or type incompatibility.
- Set and document MSRV (`rust-version`) based on actual code and dependencies. Do not assume the newest stable compiler is available in every build environment.
- Keep workspace dependency versions centralized (`[workspace.dependencies]`) where that is already the project convention.
- Avoid cyclic crate dependencies and "utils" crates that become unowned dumping grounds.
- Current root `Cargo.toml` status: only `[workspace.package]` is configured today; `rust-version`, `[workspace.dependencies]`, and `[workspace.lints]` are recommended goals not yet configured.

## Types and APIs

- Model invalid states out of the type system where this simplifies correctness.
- Use enums for mutually exclusive states; avoid loosely related booleans.
- Use newtypes for IDs, file descriptors, byte counts, protocol serials and validated paths when they prevent accidental mixing.
- Make ownership and lifetime visible in APIs. Borrow when ownership is not needed; clone intentionally.
- Prefer `&str`, `&[u8]`, `Path` and typed slices at boundaries rather than unnecessary owned copies.
- Avoid public APIs that expose implementation-specific internals.
- Public types and functions need rustdoc that explains purpose, invariants, errors and examples where useful.
- Document behavioral guarantees, not obvious syntax.
- Avoid `unwrap()` and `expect()` in production paths. They are acceptable in tests or after a locally proven invariant, with a useful message.
- Do not use `panic!` for expected environmental failures such as missing files, unavailable sockets, unsupported syscalls or a disconnected surface.

## Errors

- Return `Result` for recoverable failures and preserve causal context.
- Use a project-consistent error strategy. Do not add `anyhow`, `thiserror` or another crate without checking existing conventions and target compatibility.
- Distinguish invalid input, unsupported capability, transient failure, permission denial, protocol violation, resource exhaustion and internal invariant failure.
- Do not silently convert errors into success-shaped defaults.
- Do not swallow errors with broad `let _ = ...` unless best-effort behavior is intentional and documented.
- Include enough context for diagnosis without leaking secrets, host paths or guest data into logs.

## Idioms and readability

- Prefer pattern matching and iterator adapters when they make control flow clearer; ordinary loops are fine.
- Avoid deeply nested `match`/`if` trees. Extract cohesive helpers.
- Avoid clever macro systems for small amounts of repeated code.
- Avoid unnecessary `Arc<Mutex<T>>`; choose ownership, channels, atomics or a single-threaded state owner based on the problem.
- Avoid `String` where a static string or borrowed string is sufficient.
- Use checked arithmetic for sizes, offsets, protocol lengths and memory mappings.
- Parse external bytes into validated typed structures before using them.
- Never use `transmute` as a convenience cast. Use explicit conversions and layout-checked representations.
- Use `#[repr(C)]` only where an ABI requires it; `repr(C)` is not a general serialization format.

## Lints and formatting

- Run `cargo fmt --all -- --check`.
- Run Clippy for relevant targets/features; fix meaningful warnings rather than blanket-allowing them.
- Consider workspace-level `[workspace.lints]` with `unsafe_op_in_unsafe_fn = "deny"` and `unused_must_use = "deny"` where compatible with the project (not yet configured in root `Cargo.toml`).
- Do not add crate-wide lint exceptions to hide local problems.
- Keep comments current and remove stale TODOs when the work is completed.

## Dependencies

Before adding a crate, evaluate:
1. Does the standard library or an existing dependency already solve it?
2. Does it compile for `aarch64-linux-android` and supported Linux targets?
3. Does it work in `no_std` crates if needed?
4. Does it pull in native libraries, build scripts, bindgen, proc macros or large transitive trees?
5. Is it actively maintained and appropriately licensed?
6. Does it materially improve correctness or maintainability?

## `no_std`

- Keep **both** `shim-core` and `fakeroot-shm`'s `#![no_std]` boundaries intentional. Do not introduce `std` types or APIs into either crate accidentally.
- Put allocation behind explicit allocator/feature boundaries where the crate requires it.
- Test `no_std` compilation independently from host test builds.
- Be explicit about panic strategy, allocator availability, atomics and target support.
- Do not assume that a host `cargo test` validates the Android target or the production `no_std` configuration.

## Rust documentation references

- Rust Reference: https://doc.rust-lang.org/reference/
- Rust API Guidelines: https://rust-lang.github.io/api-guidelines/
- Rustonomicon: https://doc.rust-lang.org/nomicon/
- Rust standard library docs: https://doc.rust-lang.org/std/
