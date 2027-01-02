# Linux Runtime and Compatibility Engineering

This reference covers the Linux-facing Rust runtime: syscall mediation, process creation, credentials, VFS behavior, ELF loading, pseudo-filesystems and guest compatibility.

## General model

- The guest rootfs is data and executable content, not a trusted host authority.
- Separate guest-visible identity from host process identity. A guest `root` identity does not imply Android or host root privileges.
- Document which Linux kernel facilities are provided directly, emulated, shimmed or unsupported.
- Keep the compatibility contract explicit. Do not imply full Linux kernel semantics when only a subset is implemented.
- Prefer kernel facilities when available and safe; emulate only what the architecture genuinely needs.

## Syscall mediation

- Maintain an explicit syscall support table by architecture and target.
- Validate syscall number, argument widths, pointer ranges, flags and structure versions.
- Preserve errno semantics where guest programs depend on them.
- Distinguish unsupported syscall from invalid syscall and transient host failure.
- Avoid forwarding guest pointers directly to host syscalls without validating address space and access.
- Check integer conversion and overflow at every ABI boundary.
- Never assume syscall numbers or structure layouts are identical across architectures.
- Document kernel-version dependencies and vendor-kernel deviations.

## Process and thread model

- Make process/thread ownership, parentage, exit status and signal behavior explicit.
- Handle cancellation and child reaping deterministically.
- Avoid orphaned child processes and zombie accumulation.
- Treat process creation, exec and exit as state transitions with rollback on partial failure.
- Do not hold global runtime locks while waiting for child processes or external I/O.
- Define what happens when Android kills the app process or a conventional Linux user logs out.

## Credentials and permissions

- Keep guest UID/GID mapping explicit.
- Never claim guest root equals host root.
- Validate supplementary groups, capabilities, umask and permission checks.
- Be careful with setuid/setgid bits, file ownership emulation and privileged guest binaries.
- Ensure path and metadata operations use a consistent credential view.
- Log permission failures without exposing private file contents.

## VFS and rootfs

- Define mount points, overlay semantics, whiteouts, symlink behavior, device nodes and pseudo-filesystem behavior.
- Avoid host path concatenation from guest-controlled strings.
- Resolve paths relative to a trusted root directory handle where possible.
- Prevent `..`, absolute-path escape, symlink escape, hardlink abuse and race conditions.
- Do not trust a prior canonical-path check if the path can change before open. Prefer descriptor-relative operations and no-follow flags; use `openat2` where available with a documented fallback.
- Distinguish regular files, directories, symlinks, sockets, FIFOs, block/character devices and proc/sys pseudo-files.
- Never expose arbitrary host `/proc`, `/sys`, `/dev` or app-private directories by accident.
- Rootfs extraction must reject traversal, unsafe links, device nodes unless deliberately supported, duplicate path tricks and resource exhaustion archives.
- Extraction should be transactional: stage, validate, then commit; clean partial state on failure.

## ELF and loader behavior

- Validate ELF magic, class, endianness, machine, type, program-header bounds, alignment and segment sizes.
- Use checked arithmetic for all offsets and lengths.
- Enforce W^X unless a documented ABI/runtime requirement proves otherwise.
- Validate interpreter and shared-library resolution inside the guest namespace.
- Do not trust `PT_LOAD` offsets or sizes from untrusted binaries.
- Handle stack, auxv, environment and argv limits deliberately.
- Make unsupported relocations and ABI variants explicit errors.
- Test malformed and truncated ELF inputs.

## Distro independence

- Discover OS metadata from `/etc/os-release` and explicit configuration, but do not branch shared runtime behavior on Ubuntu names.
- Treat `/etc/passwd`, shell paths, init systems and session commands as guest data.
- Do not assume `/home/ubuntu`, `apt`, GNOME or systemd.
- Provide explicit override configuration with validation and clear precedence.
- Test at least one Debian-family image and one materially different distribution when feasible.

## Observability

- Record process exit status, runtime phase and useful errno/context.
- Keep logs bounded and avoid logging secrets, clipboard contents or full environment variables.
- Make diagnostics available without requiring root.
- Do not turn every unsupported feature into an unstructured warning loop.
