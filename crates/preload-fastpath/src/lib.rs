//! **QUARANTINED / EXPERIMENTAL (`preload-fastpath`).**
//!
//! Do **NOT** pair `libpreload_fastpath.so` with `shim-core`: it translates paths to
//! `<rootfs>/...` before calling `RTLD_NEXT`, which still traps into `shim-core` and
//! causes double-prefixing (`<rootfs>/<rootfs>/...`). It also skips `.`/`..` clamping on
//! pass-through prefixes, omits OverlayFS/symlink/`/proc/self/*` handling, calls `dlsym`
//! uncached, and has a non-variadic `open`/`openat` ABI mismatch. Kept unstaged for
//! reference until either removed or redesigned alongside `shim-core`.

use std::ffi::{c_char, c_int, c_void, CStr};

const RTLD_NEXT: *mut c_void = (-1isize) as *mut c_void;
const AT_FDCWD: c_int = -100;
const PATH_MAX: usize = 1024;

extern "C" {
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn getenv(name: *const c_char) -> *const c_char;
}

fn env_u32(key: &[u8], default: u32) -> u32 {
    unsafe {
        let p = getenv(key.as_ptr() as *const c_char);
        if p.is_null() {
            return default;
        }
        CStr::from_ptr(p)
            .to_str()
            .ok()
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(default)
    }
}

fn env_bytes(key: &[u8]) -> Option<&'static [u8]> {
    unsafe {
        let p = getenv(key.as_ptr() as *const c_char);
        if p.is_null() {
            return None;
        }
        let b = CStr::from_ptr(p).to_bytes();
        (!b.is_empty()).then_some(b)
    }
}

fn has_path_prefix(bytes: &[u8], prefix: &[u8]) -> bool {
    let trimmed = if prefix.len() > 1 && prefix.ends_with(b"/") {
        &prefix[..prefix.len() - 1]
    } else {
        prefix
    };
    bytes == trimmed || (bytes.starts_with(trimmed) && bytes.get(trimmed.len()) == Some(&b'/'))
}

fn translate_path_with_env(
    bytes: &[u8],
    rootfs: &[u8],
    run_dir: Option<&[u8]>,
    uid_bytes: &[u8],
    out: &mut [u8; PATH_MAX],
) -> Option<usize> {
    if bytes.is_empty() || bytes[0] != b'/' {
        return None;
    }

    // Already translated host path? Check strict component boundary so
    // `/data/rootfs2/foo` is NOT mistaken for `/data/rootfs/foo`.
    if has_path_prefix(bytes, rootfs) {
        return None;
    }

    // Pass-through device / kernel pseudo-filesystems.
    const PASS: &[&[u8]] = &[
        b"/dev/null",
        b"/dev/zero",
        b"/dev/urandom",
        b"/dev/random",
        b"/dev/ptmx",
        b"/dev/kgsl-3d0",
        b"/dev/mali0",
        b"/dev/dma_heap/system",
        b"/proc",
        b"/sys",
    ];
    for p in PASS {
        if has_path_prefix(bytes, p) {
            return None;
        }
    }

    // Virtual /dev/shm, /run/android-bridge, /run/user/<uid> when DROIDLINUX_RUN_DIR is set.
    let (base, suffix) = if let Some(run_dir) = run_dir {
        if has_path_prefix(bytes, b"/dev/shm") {
            let mut b = [0u8; PATH_MAX];
            let s = &bytes[b"/dev/shm".len()..];
            let n = join3(&mut b, run_dir, b"/shm", s)?;
            out[..n].copy_from_slice(&b[..n]);
            out[n] = 0;
            return Some(n);
        } else if has_path_prefix(bytes, b"/run/android-bridge") {
            let s = &bytes[b"/run/android-bridge".len()..];
            let n = join3(out, run_dir, b"", s)?;
            out[n] = 0;
            return Some(n);
        } else if bytes.starts_with(b"/run/user/") {
            let after_user = &bytes[b"/run/user/".len()..];
            if has_path_prefix(after_user, uid_bytes) {
                let s = &after_user[uid_bytes.len()..];
                let mut prefix = [0u8; 32];
                let plen = b"/user-".len();
                if plen + uid_bytes.len() > prefix.len() {
                    return None;
                }
                prefix[..plen].copy_from_slice(b"/user-");
                prefix[plen..plen + uid_bytes.len()].copy_from_slice(uid_bytes);
                let n = join3(out, run_dir, &prefix[..plen + uid_bytes.len()], s)?;
                out[n] = 0;
                return Some(n);
            }
            (rootfs, bytes)
        } else {
            (rootfs, bytes)
        }
    } else {
        (rootfs, bytes)
    };

    // Collapse `.` and clamp `..` at guest root `/`.
    let mut norm = [0u8; PATH_MAX];
    let mut nlen = 0usize;
    for comp in suffix.split(|&c| c == b'/') {
        if comp.is_empty() || comp == b"." {
            continue;
        }
        if comp == b".." {
            while nlen > 0 && norm[nlen - 1] != b'/' {
                nlen -= 1;
            }
            if nlen > 0 {
                nlen -= 1;
            }
            continue;
        }
        if nlen + 1 + comp.len() >= PATH_MAX {
            return None;
        }
        norm[nlen] = b'/';
        nlen += 1;
        norm[nlen..nlen + comp.len()].copy_from_slice(comp);
        nlen += comp.len();
    }

    let n = join3(out, base, b"", &norm[..nlen])?;
    out[n] = 0;
    Some(n)
}

/// Normalize a guest path, clamping `..` at `/` and mapping pass-through prefixes.
fn translate_path(raw: *const c_char, out: &mut [u8; PATH_MAX]) -> Option<*const c_char> {
    if raw.is_null() {
        return None;
    }
    let rootfs = env_bytes(b"DROIDLINUX_ROOTFS\0")?;
    let run_dir = env_bytes(b"DROIDLINUX_RUN_DIR\0");
    let uid_bytes = env_bytes(b"DROIDLINUX_UID\0").unwrap_or(b"1000");
    let bytes = unsafe { CStr::from_ptr(raw).to_bytes() };
    let _ = translate_path_with_env(bytes, rootfs, run_dir, uid_bytes, out)?;
    Some(out.as_ptr() as *const c_char)
}

fn join3(out: &mut [u8; PATH_MAX], a: &[u8], b: &[u8], c: &[u8]) -> Option<usize> {
    let mut pos = 0usize;
    let a_trim = if a.len() > 1 && a.ends_with(b"/") { &a[..a.len() - 1] } else { a };
    for part in [a_trim, b, c] {
        if pos + part.len() >= PATH_MAX {
            return None;
        }
        out[pos..pos + part.len()].copy_from_slice(part);
        pos += part.len();
    }
    Some(pos)
}

unsafe fn next_sym(name: &[u8]) -> *mut c_void {
    dlsym(RTLD_NEXT, name.as_ptr() as *const c_char)
}

#[no_mangle]
pub extern "C" fn getuid() -> u32 {
    env_u32(b"DROIDLINUX_UID\0", 1000)
}

#[no_mangle]
pub extern "C" fn geteuid() -> u32 {
    env_u32(b"DROIDLINUX_UID\0", 1000)
}

#[no_mangle]
pub extern "C" fn getgid() -> u32 {
    env_u32(b"DROIDLINUX_GID\0", 1000)
}

#[no_mangle]
pub extern "C" fn getegid() -> u32 {
    env_u32(b"DROIDLINUX_GID\0", 1000)
}

#[allow(invalid_runtime_symbol_definitions)]
#[no_mangle]
pub unsafe extern "C" fn openat(dirfd: c_int, pathname: *const c_char, flags: c_int, mode: u32) -> c_int {
    let p = next_sym(b"openat\0");
    if p.is_null() {
        return -1;
    }
    let real: extern "C" fn(c_int, *const c_char, c_int, u32) -> c_int = core::mem::transmute(p);
    let mut buf = [0u8; PATH_MAX];
    let target = if dirfd == AT_FDCWD || (!pathname.is_null() && *pathname as u8 == b'/') {
        translate_path(pathname, &mut buf).unwrap_or(pathname)
    } else {
        pathname
    };
    real(dirfd, target, flags, mode)
}

#[allow(invalid_runtime_symbol_definitions)]
#[no_mangle]
pub unsafe extern "C" fn open(pathname: *const c_char, flags: c_int, mode: u32) -> c_int {
    openat(AT_FDCWD, pathname, flags, mode)
}

#[allow(invalid_runtime_symbol_definitions)]
#[no_mangle]
pub unsafe extern "C" fn open64(pathname: *const c_char, flags: c_int, mode: u32) -> c_int {
    openat(AT_FDCWD, pathname, flags, mode)
}

#[allow(invalid_runtime_symbol_definitions)]
#[no_mangle]
pub unsafe extern "C" fn openat64(dirfd: c_int, pathname: *const c_char, flags: c_int, mode: u32) -> c_int {
    openat(dirfd, pathname, flags, mode)
}

#[no_mangle]
pub unsafe extern "C" fn access(pathname: *const c_char, mode: c_int) -> c_int {
    let p = next_sym(b"access\0");
    if p.is_null() {
        return -1;
    }
    let real: extern "C" fn(*const c_char, c_int) -> c_int = core::mem::transmute(p);
    let mut buf = [0u8; PATH_MAX];
    let target = translate_path(pathname, &mut buf).unwrap_or(pathname);
    real(target, mode)
}

#[no_mangle]
pub unsafe extern "C" fn readlink(pathname: *const c_char, out_buf: *mut c_char, bufsiz: usize) -> isize {
    let p = next_sym(b"readlink\0");
    if p.is_null() {
        return -1;
    }
    let real: extern "C" fn(*const c_char, *mut c_char, usize) -> isize = core::mem::transmute(p);
    let mut buf = [0u8; PATH_MAX];
    let target = translate_path(pathname, &mut buf).unwrap_or(pathname);
    real(target, out_buf, bufsiz)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_rootfs_component_boundary_and_dynamic_uid() {
        let mut out = [0u8; PATH_MAX];
        // Exact rootfs or child path stays untranslated.
        assert!(translate_path_with_env(b"/data/rootfs", b"/data/rootfs", None, b"1000", &mut out).is_none());
        assert!(translate_path_with_env(b"/data/rootfs/etc/passwd", b"/data/rootfs/", None, b"1000", &mut out).is_none());

        // Sibling prefix collision MUST be translated into rootfs, not skipped!
        let n = translate_path_with_env(b"/data/rootfs2/etc/passwd", b"/data/rootfs", None, b"1000", &mut out).unwrap();
        assert_eq!(&out[..n], b"/data/rootfs/data/rootfs2/etc/passwd");

        // Dynamic UID runtime dir mapping.
        let n2 = translate_path_with_env(b"/run/user/1001/bus", b"/data/rootfs", Some(b"/data/run"), b"1001", &mut out).unwrap();
        assert_eq!(&out[..n2], b"/data/run/user-1001/bus");

        // Non-matching user path translates inside guest rootfs.
        let n3 = translate_path_with_env(b"/run/user/1002/bus", b"/data/rootfs", Some(b"/data/run"), b"1001", &mut out).unwrap();
        assert_eq!(&out[..n3], b"/data/rootfs/run/user/1002/bus");

        // Pass-through kernel pseudo-filesystems stay untouched.
        assert!(translate_path_with_env(b"/proc/self/maps", b"/data/rootfs", None, b"1000", &mut out).is_none());
    }
}
