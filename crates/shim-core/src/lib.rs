#![no_std]
//! DroidLinux `shim-core`: `#![no_std]` seccomp-BPF + `SIGSYS` runtime,
//! symlink-safe VFS path walker, 2-layer OverlayFS, and arm64 ELF64 loader.

#[cfg(not(target_arch = "aarch64"))]
compile_error!("shim-core targets aarch64 Linux/Android only");

pub mod abi;
pub mod bpf;
pub mod cgroup_vfs;
pub mod elf_loader;
pub mod fakeroot_bridge;
pub mod handler;
pub mod pid_virt;
pub mod proc_net;
pub mod sandbox_stubs;
pub mod syscall;
pub mod vfs;

pub use handler::{activate_runtime, state_mut, FakerootSetHook, FakerootStatHook, ShimState};
pub use syscall::{raw_host_syscall, whitelisted_ip, WHITELIST_IP_OFFSET};
