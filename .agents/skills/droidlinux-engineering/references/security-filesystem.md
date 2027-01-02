# Security, Filesystem Boundaries and Untrusted Inputs

Assume guest images, guest processes, Wayland clients, imported archives, filenames and IPC payloads can be malformed or hostile.

## Trust boundaries

Mark each boundary explicitly:
- Android app ↔ JNI ↔ Rust;
- conventional Linux host ↔ shared runtime;
- host ↔ guest rootfs;
- guest process ↔ syscall shim;
- Wayland client ↔ compositor/bridge;
- host file picker ↔ guest file operations;
- GPU/audio/video client ↔ host device interface.

Validate at the boundary. Do not repeat ad hoc checks in every caller; provide a small, audited validation API.

## Path containment

- Never rely on string-prefix checks for filesystem containment.
- Canonicalize existing paths only as one part of validation; canonicalization alone does not eliminate TOCTOU races.
- Ensure a child path is truly beneath the trusted root with component-aware comparison.
- Reject `..` traversal and unexpected absolute paths.
- Decide explicitly whether symlinks are allowed. For writes into guest-controlled trees, reject symlink traversal unless the operation safely resolves relative to a trusted directory FD.
- Prefer descriptor-relative open/create/rename operations with no-follow semantics.
- Use `openat2` resolution flags where available; document a secure fallback for kernels without it.
- Validate the final destination at the time of opening, not only when showing a file browser.
- Do not trust `/etc/passwd` home paths, archive entry names or guest-generated filenames.

## Android SAF and import/export

- Treat SAF URIs as capabilities granted by Android; persist permissions only when required and handle revocation.
- Stream files with bounded buffers. Do not load arbitrary files fully into memory.
- Enforce maximum size where the product needs a limit; handle unknown content length.
- Create destination files exclusively or through a temporary file followed by atomic rename.
- Remove partial output after failure.
- Handle name collisions without eventually overwriting an existing file.
- Do not assume display names are safe filesystem names.
- Do not expose arbitrary app-private paths through the picker.
- Keep host-to-guest path translation deterministic and validated.

## Archive extraction

- Reject absolute paths, `..`, NUL bytes, path traversal after normalization and malicious link targets.
- Define handling for symlinks, hardlinks, device nodes, FIFOs and sparse files.
- Bound total expanded bytes, file count, per-file size, path length and nesting.
- Detect duplicate paths and conflicting file/directory entries.
- Avoid following pre-existing symlinks in the destination.
- Stage extraction in a private directory and commit only after successful validation.
- Clean up staging directories on cancellation, error and process death.

## Secrets and privacy

- Never log passwords, auth tokens, clipboard contents, full environment variables or private file contents.
- Avoid storing secrets in plain SharedPreferences or world-readable files.
- Keep runtime sockets, shared memory and session state in private directories.
- Do not make network services listen on all interfaces unless explicitly required and secured.
- Minimize permissions and exported Android components.
- Document what data persists after uninstall and what is removed on reset.

## Failure behavior

Security checks must fail closed. If containment, ownership, protocol state or descriptor validation cannot be established, reject the operation rather than guessing.
