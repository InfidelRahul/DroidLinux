//! Userland aarch64 ELF64 + `PT_INTERP` loader with `#!` shebang parsing,
//! `EM_X86_64` Box64 dispatch hook, and strict W^X (`RW -> RX`) segment loading.
//!
//! Designed to execute safely inside `SIGSYS` on `execve`/`execveat` while keeping
//! `shim-core`, `sigaltstack`, and the `fakeroot-shm` arena intact.

use crate::abi::*;
use crate::syscall::*;
use crate::vfs::{copy_into_nul, ResolvedKind, VfsState};

pub const MAX_EXEC_ARGS: usize = 128;
pub const MAX_EXEC_ENVS: usize = 128;
pub const ARG_ARENA_SIZE: usize = 16 * 1024;
pub const ENV_ARENA_SIZE: usize = 32 * 1024;
pub const MAX_SAVED_AUXV_BYTES: usize = 512;
pub const MAX_SHEBANG_DEPTH: usize = 4;
pub const GUEST_STACK_SIZE: usize = 4 * 1024 * 1024;
pub const DEFAULT_PAGE_SIZE: usize = 4096;
const MAX_TRACKED_RANGES: usize = 64;

#[derive(Clone, Copy)]
struct MappedRange {
    addr: usize,
    len: usize,
}

const EMPTY_RANGE: MappedRange = MappedRange { addr: 0, len: 0 };

pub struct LoaderState {
    prev_ranges: [MappedRange; MAX_TRACKED_RANGES],
    prev_count: usize,
    next_ranges: [MappedRange; MAX_TRACKED_RANGES],
    next_count: usize,
    pub box64_path: [u8; 256],
    pub box64_len: usize,
    pub preload_path: [u8; 256],
    pub preload_len: usize,
    pub saved_auxv: [u8; MAX_SAVED_AUXV_BYTES],
    pub saved_auxv_len: usize,
    pub pre_unmap_hook: Option<unsafe fn()>,
}

impl LoaderState {
    pub const fn new() -> Self {
        Self {
            prev_ranges: [EMPTY_RANGE; MAX_TRACKED_RANGES],
            prev_count: 0,
            next_ranges: [EMPTY_RANGE; MAX_TRACKED_RANGES],
            next_count: 0,
            box64_path: [0u8; 256],
            box64_len: 0,
            preload_path: [0u8; 256],
            preload_len: 0,
            saved_auxv: [0u8; MAX_SAVED_AUXV_BYTES],
            saved_auxv_len: 0,
            pre_unmap_hook: None,
        }
    }

    pub fn auxv_bytes(&self) -> &[u8] {
        &self.saved_auxv[..self.saved_auxv_len]
    }

    pub fn set_box64(&mut self, path: &[u8]) {
        if let Ok(n) = copy_into_nul(&mut self.box64_path, path) {
            self.box64_len = n;
        }
    }

    pub fn set_preload(&mut self, path: &[u8]) {
        if let Ok(n) = copy_into_nul(&mut self.preload_path, path) {
            self.preload_len = n;
        }
    }

    fn record_next(&mut self, addr: usize, len: usize) -> bool {
        if len == 0 {
            return true;
        }
        if self.next_count < MAX_TRACKED_RANGES {
            self.next_ranges[self.next_count] = MappedRange { addr, len };
            self.next_count += 1;
            true
        } else {
            false
        }
    }

    fn commit_ranges(&mut self) {
        if let Some(hook) = self.pre_unmap_hook {
            unsafe { hook(); }
        }
        // Release previous guest image segments that do NOT overlap any newly mapped segment
        // (self-execve of an ET_EXEC binary reuses the same virtual address!).
        let mut i = 0;
        while i < self.prev_count {
            let p = self.prev_ranges[i];
            if p.len > 0 {
                let p_end = p.addr.saturating_add(p.len);
                let mut overlaps = false;
                let mut k = 0;
                while k < self.next_count {
                    let n = self.next_ranges[k];
                    let n_end = n.addr.saturating_add(n.len);
                    if n.len > 0 && p.addr < n_end && n.addr < p_end {
                        overlaps = true;
                        break;
                    }
                    k += 1;
                }
                if !overlaps {
                    unsafe { let _ = sc2(SYS_MUNMAP, p.addr, p.len); }
                }
            }
            i += 1;
        }
        let mut j = 0;
        while j < self.next_count {
            self.prev_ranges[j] = self.next_ranges[j];
            j += 1;
        }
        self.prev_count = self.next_count;
        self.next_count = 0;
    }

    fn abort_next_ranges(&mut self) {
        let mut i = 0;
        while i < self.next_count {
            let r = self.next_ranges[i];
            if r.len > 0 {
                unsafe { let _ = sc2(SYS_MUNMAP, r.addr, r.len); }
            }
            i += 1;
        }
        self.next_count = 0;
    }
}

#[derive(Clone, Copy)]
pub struct LoadedImage {
    pub entry_pc: u64,
    pub stack_sp: u64,
    pub euid: u32,
    pub egid: u32,
    pub suid_applied: bool,
    pub sgid_applied: bool,
}

#[derive(Clone, Copy)]
pub struct CredValues {
    pub uid: u32,
    pub euid: u32,
    pub gid: u32,
    pub egid: u32,
}

#[inline]
fn align_down(v: usize, page_size: usize) -> usize {
    v & !(page_size - 1)
}

#[inline]
fn align_up_checked(v: usize, page_size: usize) -> Option<usize> {
    v.checked_add(page_size - 1).map(|x| x & !(page_size - 1))
}

#[inline]
fn ranges_overlap(a_start: usize, a_end: usize, b_start: usize, b_end: usize) -> bool {
    a_start < b_end && b_start < a_end
}

fn range_covered_by_prev(start: usize, end: usize, prev: &[MappedRange]) -> bool {
    let mut cur = start;
    while cur < end {
        let mut best_end = cur;
        let mut i = 0;
        while i < prev.len() {
            let p = prev[i];
            if p.len > 0 {
                let p_end = p.addr.saturating_add(p.len);
                if p.addr <= cur && p_end > best_end {
                    best_end = p_end;
                }
            }
            i += 1;
        }
        if best_end == cur {
            return false;
        }
        cur = best_end;
    }
    true
}

#[inline]
fn hex_digit(b: u8) -> Option<usize> {
    match b {
        b'0'..=b'9' => Some((b - b'0') as usize),
        b'a'..=b'f' => Some((b - b'a' + 10) as usize),
        b'A'..=b'F' => Some((b - b'A' + 10) as usize),
        _ => None,
    }
}

/// Reject `ET_EXEC` fixed-address segments that collide with `shim-core`'s own
/// runtime mappings (while permitting self-execve over `loader.prev_ranges`).
fn check_et_exec_collisions(
    phdrs: &[Elf64Phdr],
    loader: &LoaderState,
    page_size: usize,
) -> Result<(), isize> {
    let mut segs = [EMPTY_RANGE; 64];
    let mut seg_count = 0usize;
    let mut i = 0usize;
    while i < phdrs.len() && seg_count < segs.len() {
        let ph = &phdrs[i];
        if ph.p_type == PT_LOAD && ph.p_memsz > 0 {
            let vaddr = ph.p_vaddr as usize;
            let end_raw = vaddr.checked_add(ph.p_memsz as usize).ok_or(-ENOEXEC)?;
            let start = align_down(vaddr, page_size);
            let end = align_up_checked(end_raw, page_size).ok_or(-ENOEXEC)?;
            if start == 0 || end <= start {
                return Err(-ENOMEM);
            }
            segs[seg_count] = MappedRange {
                addr: start,
                len: end - start,
            };
            seg_count += 1;
        }
        i += 1;
    }

    // Explicit guards for trampoline code, LoaderState, and active stack page
    // even if `/proc/self/maps` is unavailable.
    let svc_start = align_down(svc_addr(), page_size);
    let svc_end_raw = svc_addr().checked_add(WHITELIST_IP_OFFSET).ok_or(-ENOMEM)?;
    let svc_end = align_up_checked(svc_end_raw, page_size).ok_or(-ENOMEM)?;

    let loader_addr = loader as *const LoaderState as usize;
    let loader_start = align_down(loader_addr, page_size);
    let loader_end_raw = loader_addr
        .checked_add(core::mem::size_of::<LoaderState>())
        .ok_or(-ENOMEM)?;
    let loader_end = align_up_checked(loader_end_raw, page_size).ok_or(-ENOMEM)?;

    let stack_probe = 0u8;
    let sp_addr = core::ptr::addr_of!(stack_probe) as usize;
    let sp_start = align_down(sp_addr, page_size);
    let sp_end = align_up_checked(sp_addr.saturating_add(1), page_size).ok_or(-ENOMEM)?;

    i = 0;
    while i < seg_count {
        let s_start = segs[i].addr;
        let s_end = s_start.saturating_add(segs[i].len);
        if ranges_overlap(s_start, s_end, svc_start, svc_end)
            || ranges_overlap(s_start, s_end, loader_start, loader_end)
            || ranges_overlap(s_start, s_end, sp_start, sp_end)
        {
            return Err(-ENOMEM);
        }
        i += 1;
    }

    let fd = unsafe {
        sc4(
            SYS_OPENAT,
            AT_FDCWD as usize,
            b"/proc/self/maps\0".as_ptr() as usize,
            O_RDONLY | O_CLOEXEC,
            0,
        )
    };
    if fd < 0 {
        return Ok(());
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum MapsState {
        StartAddr,
        EndAddr,
        SkipRest,
    }

    let mut state = MapsState::StartAddr;
    let mut cur_start = 0usize;
    let mut cur_end = 0usize;
    let mut digits = 0usize;
    let mut buf = [0u8; 512];
    let prev = &loader.prev_ranges[..loader.prev_count];

    loop {
        let n = unsafe { sc3(SYS_READ, fd as usize, buf.as_mut_ptr() as usize, buf.len()) };
        if n < 0 {
            if n == -EINTR {
                continue;
            }
            break;
        }
        if n == 0 {
            break;
        }
        let mut bi = 0usize;
        while bi < n as usize {
            let b = buf[bi];
            bi += 1;
            if b == b'\n' {
                state = MapsState::StartAddr;
                cur_start = 0;
                cur_end = 0;
                digits = 0;
                continue;
            }
            match state {
                MapsState::StartAddr => {
                    if b == b'-' && digits > 0 {
                        state = MapsState::EndAddr;
                        cur_end = 0;
                        digits = 0;
                    } else if let Some(d) = hex_digit(b) {
                        match cur_start.checked_mul(16).and_then(|v| v.checked_add(d)) {
                            Some(next) => {
                                cur_start = next;
                                digits += 1;
                            }
                            None => state = MapsState::SkipRest,
                        }
                    } else {
                        state = MapsState::SkipRest;
                    }
                }
                MapsState::EndAddr => {
                    if (b == b' ' || b == b'\t') && digits > 0 {
                        if cur_end > cur_start {
                            let mut si = 0usize;
                            while si < seg_count {
                                let s_start = segs[si].addr;
                                let s_end = s_start.saturating_add(segs[si].len);
                                if ranges_overlap(s_start, s_end, cur_start, cur_end) {
                                    let ov_start = s_start.max(cur_start);
                                    let ov_end = s_end.min(cur_end);
                                    if !range_covered_by_prev(ov_start, ov_end, prev) {
                                        unsafe { let _ = sc1(SYS_CLOSE, fd as usize); }
                                        return Err(-ENOMEM);
                                    }
                                }
                                si += 1;
                            }
                        }
                        state = MapsState::SkipRest;
                    } else if let Some(d) = hex_digit(b) {
                        match cur_end.checked_mul(16).and_then(|v| v.checked_add(d)) {
                            Some(next) => {
                                cur_end = next;
                                digits += 1;
                            }
                            None => state = MapsState::SkipRest,
                        }
                    } else {
                        state = MapsState::SkipRest;
                    }
                }
                MapsState::SkipRest => {}
            }
        }
    }

    unsafe { let _ = sc1(SYS_CLOSE, fd as usize); }
    Ok(())
}

#[inline]
fn abort_exec(loader: &mut LoaderState, raw_stack_base: usize, total_stack_size: usize) {
    unsafe {
        let _ = sc2(SYS_MUNMAP, raw_stack_base, total_stack_size);
    }
    loader.abort_next_ranges();
}

#[inline]
fn prot_from_pflags(flags: u32) -> usize {
    let mut prot = 0usize;
    if (flags & PF_R) != 0 {
        prot |= PROT_READ;
    }
    if (flags & PF_W) != 0 {
        prot |= PROT_WRITE;
    }
    if (flags & PF_X) != 0 {
        prot |= PROT_EXEC;
    }
    prot
}

fn read_exact_at(fd: i32, offset: u64, dst: &mut [u8]) -> Result<(), isize> {
    let ls = unsafe { sc3(SYS_LSEEK, fd as usize, offset as usize, SEEK_SET) };
    if ls < 0 {
        return Err(ls);
    }
    let mut got = 0usize;
    while got < dst.len() {
        let n = unsafe {
            sc3(
                SYS_READ,
                fd as usize,
                dst.as_mut_ptr().add(got) as usize,
                dst.len() - got,
            )
        };
        if n < 0 {
            if n == -EINTR {
                continue;
            }
            return Err(n);
        }
        if n == 0 {
            return Err(-ENOEXEC);
        }
        got += n as usize;
    }
    Ok(())
}

/// Map an ELF64 (`ET_EXEC` or `ET_DYN`) file's `PT_LOAD` segments with strict RW->RX transitions.
/// Returns `(load_bias, phdr_vaddr, ehdr, interp_path_buf, interp_path_len)`.
fn map_elf_segments(
    fd: i32,
    loader: &mut LoaderState,
    page_size: usize,
) -> Result<(usize, u64, Elf64Ehdr, [u8; 256], usize), isize> {
    let mut ehdr_bytes = [0u8; core::mem::size_of::<Elf64Ehdr>()];
    read_exact_at(fd, 0, &mut ehdr_bytes)?;
    let ehdr: Elf64Ehdr = unsafe { core::ptr::read_unaligned(ehdr_bytes.as_ptr() as *const _) };

    if ehdr.e_ident[0..4] != ELFMAG
        || ehdr.e_ident[4] != ELFCLASS64
        || ehdr.e_ident[5] != ELFDATA2LSB
        || ehdr.e_phentsize as usize != core::mem::size_of::<Elf64Phdr>()
        || ehdr.e_phnum == 0
        || ehdr.e_phnum > 64
    {
        return Err(-ENOEXEC);
    }

    let mut phdrs = [Elf64Phdr {
        p_type: 0, p_flags: 0, p_offset: 0, p_vaddr: 0,
        p_paddr: 0, p_filesz: 0, p_memsz: 0, p_align: 0,
    }; 64];

    let phent_size = core::mem::size_of::<Elf64Phdr>();
    let mut i = 0usize;
    while i < ehdr.e_phnum as usize {
        let mut raw = [0u8; core::mem::size_of::<Elf64Phdr>()];
        read_exact_at(fd, ehdr.e_phoff + (i * phent_size) as u64, &mut raw)?;
        phdrs[i] = unsafe { core::ptr::read_unaligned(raw.as_ptr() as *const _) };
        i += 1;
    }

    let mut min_vaddr = usize::MAX;
    let mut max_vaddr = 0usize;
    let mut interp = [0u8; 256];
    let mut interp_len = 0usize;
    let mut phdr_vaddr = 0u64;

    i = 0;
    while i < ehdr.e_phnum as usize {
        let ph = &phdrs[i];
        if ph.p_type == PT_LOAD && ph.p_memsz > 0 {
            if ph.p_filesz > ph.p_memsz {
                return Err(-ENOEXEC);
            }
            let vaddr = ph.p_vaddr as usize;
            let end_raw = vaddr.checked_add(ph.p_memsz as usize).ok_or(-ENOEXEC)?;
            let _ = (ph.p_offset as usize)
                .checked_add(ph.p_filesz as usize)
                .ok_or(-ENOEXEC)?;
            let start = align_down(vaddr, page_size);
            let end = align_up_checked(end_raw, page_size).ok_or(-ENOEXEC)?;
            if end <= start {
                return Err(-ENOEXEC);
            }
            if start < min_vaddr {
                min_vaddr = start;
            }
            if end > max_vaddr {
                max_vaddr = end;
            }
        } else if ph.p_type == PT_INTERP && ph.p_filesz > 0 && ph.p_filesz < 255 {
            let n = ph.p_filesz as usize;
            read_exact_at(fd, ph.p_offset, &mut interp[..n])?;
            let actual = interp[..n].iter().position(|&b| b == 0).unwrap_or(n);
            interp[actual] = 0;
            interp_len = actual;
        }
        i += 1;
    }

    if min_vaddr == usize::MAX || max_vaddr <= min_vaddr {
        return Err(-ENOEXEC);
    }

    let total_span = max_vaddr - min_vaddr;
    // Reserve address span via kernel so ET_DYN never collides with shim-core or sigaltstack.
    let load_bias = if ehdr.e_type == ET_DYN {
        let base = unsafe {
            sc6(
                SYS_MMAP,
                0,
                total_span,
                PROT_NONE,
                MAP_PRIVATE | MAP_ANONYMOUS,
                usize::MAX,
                0,
            )
        };
        if base < 0 {
            return Err(base);
        }
        if !loader.record_next(base as usize, total_span) {
            unsafe { let _ = sc2(SYS_MUNMAP, base as usize, total_span); }
            return Err(-ENOMEM);
        }
        (base as usize).wrapping_sub(min_vaddr)
    } else if ehdr.e_type == ET_EXEC {
        check_et_exec_collisions(&phdrs[..ehdr.e_phnum as usize], loader, page_size)?;
        0
    } else {
        return Err(-ENOEXEC);
    };

    // Map each PT_LOAD segment file-backed MAP_PRIVATE when aligned (zero-copy, authentic
    // /proc/self/maps, and preserves Linux mremap(MREMAP_DONTUNMAP) semantics needed by
    // Chromium V8 RemapPages), falling back to anonymous + read_exact_at if unavailable.
    i = 0;
    while i < ehdr.e_phnum as usize {
        let ph = &phdrs[i];
        if ph.p_type == PT_LOAD && ph.p_memsz > 0 {
            let dst_addr = load_bias.wrapping_add(ph.p_vaddr as usize);
            let seg_end_raw = dst_addr.checked_add(ph.p_memsz as usize).ok_or(-ENOEXEC)?;
            let data_end = dst_addr.checked_add(ph.p_filesz as usize).ok_or(-ENOEXEC)?;
            let seg_start = align_down(dst_addr, page_size);
            let seg_end = align_up_checked(seg_end_raw, page_size).ok_or(-ENOEXEC)?;
            if seg_end <= seg_start {
                return Err(-ENOEXEC);
            }
            let seg_len = seg_end - seg_start;
            let final_prot = prot_from_pflags(ph.p_flags);

            let aligned_for_file = ph.p_filesz > 0
                && ((ph.p_vaddr as usize) & (page_size - 1))
                    == ((ph.p_offset as usize) & (page_size - 1));
            let mut file_backed_ok = false;
            if aligned_for_file {
                let file_off = align_down(ph.p_offset as usize, page_size);
                let file_end_raw = (ph.p_offset as usize)
                    .checked_add(ph.p_filesz as usize)
                    .ok_or(-ENOEXEC)?;
                let file_end = align_up_checked(file_end_raw, page_size).ok_or(-ENOEXEC)?;
                let file_len = (file_end - file_off).min(seg_len);
                let mapped = unsafe {
                    sc6(
                        SYS_MMAP,
                        seg_start,
                        file_len,
                        final_prot,
                        MAP_PRIVATE | MAP_FIXED,
                        fd as usize,
                        file_off,
                    )
                };
                if mapped >= 0 {
                    // Zero partial .bss tail inside the final file-backed writable page.
                    let mapped_end = seg_start.saturating_add(file_len);
                    if (final_prot & PROT_WRITE) != 0 && data_end < mapped_end {
                        unsafe {
                            core::ptr::write_bytes(data_end as *mut u8, 0, mapped_end - data_end);
                        }
                    }
                    if seg_len > file_len {
                        let bss = unsafe {
                            sc6(
                                SYS_MMAP,
                                mapped_end,
                                seg_len - file_len,
                                final_prot,
                                MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
                                usize::MAX,
                                0,
                            )
                        };
                        if bss < 0 {
                            if ehdr.e_type == ET_EXEC {
                                unsafe { let _ = sc2(SYS_MUNMAP, seg_start, file_len); }
                            }
                            return Err(bss);
                        }
                    }
                    file_backed_ok = true;
                }
            }

            if !file_backed_ok {
                let mapped = unsafe {
                    sc6(
                        SYS_MMAP,
                        seg_start,
                        seg_len,
                        PROT_READ | PROT_WRITE,
                        MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
                        usize::MAX,
                        0,
                    )
                };
                if mapped < 0 {
                    return Err(mapped);
                }
                if ph.p_filesz > 0 {
                    let dst = unsafe {
                        core::slice::from_raw_parts_mut(dst_addr as *mut u8, ph.p_filesz as usize)
                    };
                    if let Err(e) = read_exact_at(fd, ph.p_offset, dst) {
                        if ehdr.e_type == ET_EXEC {
                            unsafe { let _ = sc2(SYS_MUNMAP, seg_start, seg_len); }
                        }
                        return Err(e);
                    }
                }
                if (final_prot & PROT_EXEC) != 0 {
                    unsafe { flush_icache(seg_start, seg_len); }
                }
                let mp = unsafe { sc3(SYS_MPROTECT, seg_start, seg_len, final_prot) };
                if mp < 0 {
                    if ehdr.e_type == ET_EXEC {
                        unsafe { let _ = sc2(SYS_MUNMAP, seg_start, seg_len); }
                    }
                    return Err(mp);
                }
            }

            if ehdr.e_type == ET_EXEC && !loader.record_next(seg_start, seg_len) {
                unsafe { let _ = sc2(SYS_MUNMAP, seg_start, seg_len); }
                return Err(-ENOMEM);
            }

            // Track runtime PHDR address if e_phoff lies inside this load segment.
            if ph.p_offset <= ehdr.e_phoff
                && ehdr.e_phoff < ph.p_offset.saturating_add(ph.p_filesz)
            {
                phdr_vaddr = dst_addr as u64 + (ehdr.e_phoff - ph.p_offset);
            }
        }
        i += 1;
    }

    if phdr_vaddr == 0 {
        phdr_vaddr = load_bias.wrapping_add(min_vaddr) as u64 + ehdr.e_phoff;
    }

    Ok((load_bias, phdr_vaddr, ehdr, interp, interp_len))
}

/// Parse `#!interpreter [optional-arg]` line from the start of a script.
/// Returns `Some((interp_slice, opt_arg_slice))`.
pub fn parse_shebang(header: &[u8]) -> Option<(&[u8], Option<&[u8]>)> {
    if header.len() < 3 || header[0] != b'#' || header[1] != b'!' {
        return None;
    }
    let line_end = header.iter().position(|&b| b == b'\n' || b == b'\r').unwrap_or(header.len());
    let mut i = 2;
    while i < line_end && (header[i] == b' ' || header[i] == b'\t') {
        i += 1;
    }
    let interp_start = i;
    while i < line_end && header[i] != b' ' && header[i] != b'\t' {
        i += 1;
    }
    if i == interp_start {
        return None;
    }
    let interp = &header[interp_start..i];
    while i < line_end && (header[i] == b' ' || header[i] == b'\t') {
        i += 1;
    }
    let opt = if i < line_end {
        let mut end = line_end;
        while end > i && (header[end - 1] == b' ' || header[end - 1] == b'\t') {
            end -= 1;
        }
        Some(&header[i..end])
    } else {
        None
    };
    Some((interp, opt))
}

fn read_host_auxv() -> (usize, u64, u64) {
    let mut page_size = DEFAULT_PAGE_SIZE;
    let mut hwcap = 0u64;
    let mut hwcap2 = 0u64;
    let fd = unsafe {
        sc4(
            SYS_OPENAT,
            AT_FDCWD as usize,
            b"/proc/self/auxv\0".as_ptr() as usize,
            O_RDONLY | O_CLOEXEC,
            0,
        )
    };
    if fd < 0 {
        return (page_size, 0, 0);
    }
    let mut buf = [0u8; 512];
    let n = unsafe { sc3(SYS_READ, fd as usize, buf.as_mut_ptr() as usize, buf.len()) };
    unsafe { let _ = sc1(SYS_CLOSE, fd as usize); }
    if n > 0 {
        let mut off = 0usize;
        while off + 16 <= n as usize {
            let k = u64::from_le_bytes([
                buf[off], buf[off + 1], buf[off + 2], buf[off + 3],
                buf[off + 4], buf[off + 5], buf[off + 6], buf[off + 7],
            ]);
            let v = u64::from_le_bytes([
                buf[off + 8], buf[off + 9], buf[off + 10], buf[off + 11],
                buf[off + 12], buf[off + 13], buf[off + 14], buf[off + 15],
            ]);
            if k == AT_PAGESZ && (v == 4096 || v == 16384 || v == 65536) {
                page_size = v as usize;
            } else if k == AT_HWCAP {
                hwcap = v;
            } else if k == AT_HWCAP2 {
                hwcap2 = v;
            } else if k == AT_NULL {
                break;
            }
            off += 16;
        }
    }
    (page_size, hwcap, hwcap2)
}

/// Push a NUL-terminated string downward on the stack buffer and return its runtime address.
fn push_str(sp: &mut usize, base_lo: usize, s: &[u8]) -> Result<u64, isize> {
    let need = s.len().checked_add(1).ok_or(-E2BIG)?;
    let floor = base_lo.checked_add(need).ok_or(-E2BIG)?;
    if *sp < floor {
        return Err(-E2BIG);
    }
    *sp -= need;
    unsafe {
        let dst = *sp as *mut u8;
        if !s.is_empty() {
            core::ptr::copy_nonoverlapping(s.as_ptr(), dst, s.len());
        }
        *dst.add(s.len()) = 0;
    }
    Ok(*sp as u64)
}

#[inline]
fn arena_push(
    arena: &mut [u8; ARG_ARENA_SIZE],
    pos: &mut usize,
    offs: &mut [usize; MAX_EXEC_ARGS],
    lens: &mut [usize; MAX_EXEC_ARGS],
    count: &mut usize,
    src: &[u8],
) -> Result<(), isize> {
    if *count >= MAX_EXEC_ARGS {
        return Err(-E2BIG);
    }
    let end = pos.checked_add(src.len()).ok_or(-E2BIG)?;
    if end > arena.len() {
        return Err(-E2BIG);
    }
    offs[*count] = *pos;
    lens[*count] = src.len();
    if !src.is_empty() {
        arena[*pos..end].copy_from_slice(src);
    }
    *pos = end;
    *count += 1;
    Ok(())
}

/// Load a guest executable (handling `#!` shebangs and `EM_X86_64` Box64 dispatch),
/// construct a 16-byte-aligned arm64 stack with full `auxv`, update `/proc/self/exe`,
/// and unmap previous guest segments on success.
pub fn load_guest_exec(
    vfs: &mut VfsState,
    loader: &mut LoaderState,
    dirfd: i32,
    initial_path: &[u8],
    orig_argv: &[&[u8]],
    orig_envp: &[&[u8]],
    mut creds: CredValues,
    stat_hook: Option<extern "C" fn(u64, u64, *mut u32, *mut u32, *mut u32, *mut u64) -> i32>,
    allow_suid: bool,
) -> Result<LoadedImage, isize> {
    // Packed flat argv arena so long shell commands (`sh -c '...'`) never truncate at 255 bytes.
    let mut arg_arena = [0u8; ARG_ARENA_SIZE];
    let mut arg_offs = [0usize; MAX_EXEC_ARGS];
    let mut arg_lens = [0usize; MAX_EXEC_ARGS];
    let mut arg_count = 0usize;
    let mut arg_pos = 0usize;
    for &src in orig_argv {
        arena_push(&mut arg_arena, &mut arg_pos, &mut arg_offs, &mut arg_lens, &mut arg_count, src)?;
    }

    let mut target_buf = [0u8; PATH_MAX_LEN];
    let mut target_len = copy_into_nul(&mut target_buf, initial_path)?;

    let mut depth = 0usize;
    let mut guest_canon = [0u8; PATH_MAX_LEN];
    let mut guest_canon_len;

    let main_fd = loop {
        if depth > MAX_SHEBANG_DEPTH {
            return Err(-ELOOP);
        }

        let mut host_path = [0u8; PATH_MAX_LEN];
        let (kind, _hlen, glen) = {
            let r = vfs.resolve(
                dirfd,
                &target_buf[..target_len],
                true,
                false,
                &mut host_path,
                &mut guest_canon,
            )?;
            // Support execve("/proc/self/exe", ...) used by Chromium, Electron, VS Code, etc.
            if r.0 == ResolvedKind::ProcSelfExe && vfs.exe_len > 0 {
                let exe_len = vfs.exe_len;
                let mut exe_copy = [0u8; PATH_MAX_LEN];
                exe_copy[..exe_len].copy_from_slice(&vfs.exe_guest[..exe_len]);
                target_len = copy_into_nul(&mut target_buf, &exe_copy[..exe_len])?;
                vfs.resolve(
                    AT_FDCWD,
                    &exe_copy[..exe_len],
                    true,
                    false,
                    &mut host_path,
                    &mut guest_canon,
                )?
            } else {
                r
            }
        };
        if kind != ResolvedKind::HostPath && kind != ResolvedKind::RelativeDirFd {
            return Err(-ENOEXEC);
        }
        guest_canon_len = glen;

        let open_dirfd = if kind == ResolvedKind::RelativeDirFd { dirfd } else { AT_FDCWD };
        let fd = unsafe {
            sc4(
                SYS_OPENAT,
                open_dirfd as usize,
                host_path.as_ptr() as usize,
                O_RDONLY | O_CLOEXEC,
                0,
            )
        };
        if fd < 0 {
            return Err(fd);
        }
        let fd = fd as i32;

        let mut hdr = [0u8; 256];
        let n = unsafe { sc3(SYS_READ, fd as usize, hdr.as_mut_ptr() as usize, hdr.len()) };
        if n < 2 {
            unsafe { let _ = sc1(SYS_CLOSE, fd as usize); }
            return Err(-ENOEXEC);
        }
        let hdr_slice = &hdr[..n as usize];

        if let Some((interp, opt_arg)) = parse_shebang(hdr_slice) {
            unsafe { let _ = sc1(SYS_CLOSE, fd as usize); }
            // Rebuild argv: [interp, opt_arg?, script_path, orig_argv[1..]...]
            let mut new_arena = [0u8; ARG_ARENA_SIZE];
            let mut new_offs = [0usize; MAX_EXEC_ARGS];
            let mut new_lens = [0usize; MAX_EXEC_ARGS];
            let mut new_count = 0usize;
            let mut new_pos = 0usize;

            arena_push(&mut new_arena, &mut new_pos, &mut new_offs, &mut new_lens, &mut new_count, interp)?;
            if let Some(opt) = opt_arg {
                arena_push(&mut new_arena, &mut new_pos, &mut new_offs, &mut new_lens, &mut new_count, opt)?;
            }
            arena_push(&mut new_arena, &mut new_pos, &mut new_offs, &mut new_lens, &mut new_count, &target_buf[..target_len])?;
            let mut t = 1usize;
            while t < arg_count {
                let s = &arg_arena[arg_offs[t]..arg_offs[t] + arg_lens[t]];
                arena_push(&mut new_arena, &mut new_pos, &mut new_offs, &mut new_lens, &mut new_count, s)?;
                t += 1;
            }

            arg_arena = new_arena;
            arg_offs = new_offs;
            arg_lens = new_lens;
            arg_count = new_count;
            target_len = copy_into_nul(&mut target_buf, interp)?;
            depth += 1;
            continue;
        }

        // Inspect ELF64 e_machine for Box64 dispatch
        if hdr_slice.len() >= 20 && hdr_slice[0..4] == ELFMAG && hdr_slice[4] == ELFCLASS64 {
            let e_machine = u16::from_le_bytes([hdr_slice[18], hdr_slice[19]]);
            if e_machine == EM_X86_64 {
                unsafe { let _ = sc1(SYS_CLOSE, fd as usize); }
                if loader.box64_len == 0 {
                    return Err(-ENOEXEC);
                }
                // Rewrite argv -> [box64, guest_path, orig_argv[1..]...]
                let mut new_arena = [0u8; ARG_ARENA_SIZE];
                let mut new_offs = [0usize; MAX_EXEC_ARGS];
                let mut new_lens = [0usize; MAX_EXEC_ARGS];
                let mut new_count = 0usize;
                let mut new_pos = 0usize;

                arena_push(&mut new_arena, &mut new_pos, &mut new_offs, &mut new_lens, &mut new_count, &loader.box64_path[..loader.box64_len])?;
                arena_push(&mut new_arena, &mut new_pos, &mut new_offs, &mut new_lens, &mut new_count, &guest_canon[..guest_canon_len])?;
                let mut t = 1usize;
                while t < arg_count {
                    let s = &arg_arena[arg_offs[t]..arg_offs[t] + arg_lens[t]];
                    arena_push(&mut new_arena, &mut new_pos, &mut new_offs, &mut new_lens, &mut new_count, s)?;
                    t += 1;
                }
                arg_arena = new_arena;
                arg_offs = new_offs;
                arg_lens = new_lens;
                arg_count = new_count;
                let box64_copy = loader.box64_path;
                target_len = copy_into_nul(&mut target_buf, &box64_copy[..loader.box64_len])?;
                depth += 1;
                continue;
            }
            if e_machine != EM_AARCH64 {
                unsafe { let _ = sc1(SYS_CLOSE, fd as usize); }
                return Err(-ENOEXEC);
            }
        }

        break fd;
    };

    // Apply virtual S_ISUID/S_ISGID on the resolved ELF binary (never on #! scripts).
    // Unrecorded system binaries default to owner 0:0 (matching patch_stat).
    let orig_euid = creds.euid;
    let orig_egid = creds.egid;
    let mut suid_applied = false;
    let mut sgid_applied = false;
    if allow_suid {
        let mut st = Stat::default();
        if unsafe { sc2(SYS_FSTAT, main_fd as usize, &mut st as *mut Stat as usize) } == 0 {
            let mut f_uid = 0u32;
            let mut f_gid = 0u32;
            let mut f_mode = st.st_mode;
            let mut f_rdev = st.st_rdev;
            if let Some(hook) = stat_hook {
                let mut h_uid = st.st_uid;
                let mut h_gid = st.st_gid;
                if hook(st.st_dev, st.st_ino, &mut h_uid, &mut h_gid, &mut f_mode, &mut f_rdev) == 0 {
                    f_uid = h_uid;
                    f_gid = h_gid;
                    if (f_mode & S_IFMT) == 0 || (f_mode & S_IFMT) != (st.st_mode & S_IFMT) {
                        f_mode = st.st_mode;
                    }
                }
            }
            if (f_mode & S_ISUID) != 0 && (f_mode & 0o0111) != 0 {
                creds.euid = f_uid;
                suid_applied = true;
            }
            if (f_mode & S_ISGID) != 0 && (f_mode & 0o0010) != 0 {
                creds.egid = f_gid;
                sgid_applied = true;
            }
        }
    }
    let is_secure = creds.euid != creds.uid
        || creds.egid != creds.gid
        || (suid_applied && creds.euid != orig_euid)
        || (sgid_applied && creds.egid != orig_egid);

    let (host_page_size, hwcap, hwcap2) = read_host_auxv();

    // Map main ELF64 segments
    let (_main_bias, phdr_vaddr, main_ehdr, interp_buf, interp_len) =
        match map_elf_segments(main_fd, loader, host_page_size) {
            Ok(v) => {
                unsafe { let _ = sc1(SYS_CLOSE, main_fd as usize); }
                v
            }
            Err(e) => {
                unsafe { let _ = sc1(SYS_CLOSE, main_fd as usize); }
                loader.abort_next_ranges();
                return Err(e);
            }
        };

    // Optionally map PT_INTERP (e.g. /lib/ld-linux-aarch64.so.1)
    let (entry_pc, at_base) = if interp_len > 0 {
        let mut ih = [0u8; PATH_MAX_LEN];
        let mut ig = [0u8; PATH_MAX_LEN];
        let (ikind, _, _) = match vfs.resolve(
            AT_FDCWD,
            &interp_buf[..interp_len],
            true,
            false,
            &mut ih,
            &mut ig,
        ) {
            Ok(v) => v,
            Err(e) => {
                loader.abort_next_ranges();
                return Err(e);
            }
        };
        if ikind != ResolvedKind::HostPath {
            loader.abort_next_ranges();
            return Err(-ENOEXEC);
        }
        let ifd = unsafe {
            sc4(
                SYS_OPENAT,
                AT_FDCWD as usize,
                ih.as_ptr() as usize,
                O_RDONLY | O_CLOEXEC,
                0,
            )
        };
        if ifd < 0 {
            loader.abort_next_ranges();
            return Err(ifd);
        }
        let res = map_elf_segments(ifd as i32, loader, host_page_size);
        unsafe { let _ = sc1(SYS_CLOSE, ifd as usize); }
        let (ibias, _iphdr, iehdr, _, _) = match res {
            Ok(v) => v,
            Err(e) => {
                loader.abort_next_ranges();
                return Err(e);
            }
        };
        (
            ibias.wrapping_add(iehdr.e_entry as usize) as u64,
            ibias as u64,
        )
    } else {
        (_main_bias.wrapping_add(main_ehdr.e_entry as usize) as u64, 0u64)
    };

    // Allocate fresh 16-byte-aligned arm64 guest stack with a PROT_NONE guard page below it.
    // Use host page size from auxv with a 16 KiB safe minimum guard size.
    let guard_size = host_page_size.max(16384);
    let total_stack_size = match guard_size.checked_add(GUEST_STACK_SIZE) {
        Some(n) => n,
        None => {
            loader.abort_next_ranges();
            return Err(-ENOMEM);
        }
    };
    let raw_stack_base = unsafe {
        sc6(
            SYS_MMAP,
            0,
            total_stack_size,
            PROT_NONE,
            MAP_PRIVATE | MAP_ANONYMOUS,
            usize::MAX,
            0,
        )
    };
    if raw_stack_base < 0 {
        loader.abort_next_ranges();
        return Err(raw_stack_base);
    }
    let raw_stack_addr = raw_stack_base as usize;
    let stack_lo = raw_stack_addr + guard_size;
    let stack_mp = unsafe {
        sc3(SYS_MPROTECT, stack_lo, GUEST_STACK_SIZE, PROT_READ | PROT_WRITE)
    };
    if stack_mp < 0 {
        abort_exec(loader, raw_stack_addr, total_stack_size);
        return Err(stack_mp);
    }
    let mut sp = stack_lo + GUEST_STACK_SIZE;

    // Push AT_RANDOM (16 bytes)
    let mut rand_bytes = [0u8; 16];
    let rfd = unsafe {
        sc4(
            SYS_OPENAT,
            AT_FDCWD as usize,
            b"/dev/urandom\0".as_ptr() as usize,
            O_RDONLY | O_CLOEXEC,
            0,
        )
    };
    if rfd >= 0 {
        unsafe {
            let _ = sc3(SYS_READ, rfd as usize, rand_bytes.as_mut_ptr() as usize, 16);
            let _ = sc1(SYS_CLOSE, rfd as usize);
        }
    } else {
        let seed = (unsafe { sc0(SYS_GETPID) } as u64) ^ (stack_lo as u64);
        rand_bytes[0..8].copy_from_slice(&seed.to_le_bytes());
        rand_bytes[8..16].copy_from_slice(&seed.rotate_left(17).to_le_bytes());
    }
    sp -= 16;
    unsafe { core::ptr::copy_nonoverlapping(rand_bytes.as_ptr(), sp as *mut u8, 16); }
    let at_random_ptr = sp as u64;

    let platform_ptr = match push_str(&mut sp, stack_lo, b"aarch64") {
        Ok(p) => p,
        Err(e) => { abort_exec(loader, raw_stack_addr, total_stack_size); return Err(e); }
    };
    let execfn_ptr = match push_str(&mut sp, stack_lo, &guest_canon[..guest_canon_len]) {
        Ok(p) => p,
        Err(e) => { abort_exec(loader, raw_stack_addr, total_stack_size); return Err(e); }
    };

    // Push argv strings
    let mut argv_ptrs = [0u64; MAX_EXEC_ARGS];
    let mut idx = arg_count;
    while idx > 0 {
        idx -= 1;
        let s = &arg_arena[arg_offs[idx]..arg_offs[idx] + arg_lens[idx]];
        argv_ptrs[idx] = match push_str(&mut sp, stack_lo, s) {
            Ok(p) => p,
            Err(e) => { abort_exec(loader, raw_stack_addr, total_stack_size); return Err(e); }
        };
    }

    // Push envp strings (injecting LD_PRELOAD if configured and absent;
    // suppress both caller and configured LD_PRELOAD on secure/virtual-SUID exec).
    let mut has_preload = false;
    let env_count_in = orig_envp.len().min(MAX_EXEC_ENVS - 1);
    let mut envp_ptrs = [0u64; MAX_EXEC_ENVS];
    let mut env_out = 0usize;
    idx = env_count_in;
    while idx > 0 {
        idx -= 1;
        if starts_with(orig_envp[idx], b"LD_PRELOAD=") {
            if is_secure {
                continue;
            }
            has_preload = true;
        }
        envp_ptrs[env_out] = match push_str(&mut sp, stack_lo, orig_envp[idx]) {
            Ok(p) => p,
            Err(e) => { abort_exec(loader, raw_stack_addr, total_stack_size); return Err(e); }
        };
        env_out += 1;
    }
    if !is_secure && !has_preload && loader.preload_len > 0 {
        let mut line = [0u8; 280];
        let p = copy_slice(&mut line, 0, b"LD_PRELOAD=").unwrap_or(0);
        if let Some(end) = copy_slice(&mut line, p, &loader.preload_path[..loader.preload_len]) {
            envp_ptrs[env_out] = match push_str(&mut sp, stack_lo, &line[..end]) {
                Ok(p) => p,
                Err(e) => { abort_exec(loader, raw_stack_addr, total_stack_size); return Err(e); }
            };
            env_out += 1;
        }
    }

    let auxv: [(u64, u64); 18] = [
        (AT_PHDR, phdr_vaddr),
        (AT_PHENT, main_ehdr.e_phentsize as u64),
        (AT_PHNUM, main_ehdr.e_phnum as u64),
        (AT_PAGESZ, host_page_size as u64),
        (AT_BASE, at_base),
        (AT_FLAGS, 0),
        (AT_ENTRY, _main_bias.wrapping_add(main_ehdr.e_entry as usize) as u64),
        (AT_UID, creds.uid as u64),
        (AT_EUID, creds.euid as u64),
        (AT_GID, creds.gid as u64),
        (AT_EGID, creds.egid as u64),
        (AT_CLKTCK, 100),
        (AT_SECURE, if is_secure { 1 } else { 0 }),
        (AT_HWCAP, hwcap),
        (AT_HWCAP2, hwcap2),
        (AT_RANDOM, at_random_ptr),
        (AT_PLATFORM, platform_ptr),
        (AT_EXECFN, execfn_ptr),
    ];

    // Total 64-bit words: argc(1) + argv(arg_count) + NULL(1) + envp(env_out) + NULL(1) + auxv((len+1)*2)
    let words = 1 + arg_count + 1 + env_out + 1 + (auxv.len() + 1) * 2;
    sp &= !15usize;
    let frame_bytes = words * 8;
    // Ensure final sp is 16-byte aligned and stays strictly inside [stack_lo, stack_lo + GUEST_STACK_SIZE).
    let frame_pad = if (frame_bytes & 15) != 0 { 8 } else { 0 };
    let need = match frame_bytes.checked_add(frame_pad) {
        Some(n) => n,
        None => {
            abort_exec(loader, raw_stack_addr, total_stack_size);
            return Err(-E2BIG);
        }
    };
    let frame_floor = match stack_lo.checked_add(need) {
        Some(f) => f,
        None => {
            abort_exec(loader, raw_stack_addr, total_stack_size);
            return Err(-E2BIG);
        }
    };
    if sp < frame_floor {
        abort_exec(loader, raw_stack_addr, total_stack_size);
        return Err(-E2BIG);
    }
    sp -= need;

    unsafe {
        let mut cursor = sp as *mut u64;
        cursor.write(arg_count as u64);
        cursor = cursor.add(1);
        let mut k = 0;
        while k < arg_count {
            cursor.write(argv_ptrs[k]);
            cursor = cursor.add(1);
            k += 1;
        }
        cursor.write(0);
        cursor = cursor.add(1);
        // Write envp pointers in original order (we pushed backward into envp_ptrs[0..env_out])
        k = env_out;
        while k > 0 {
            k -= 1;
            cursor.write(envp_ptrs[k]);
            cursor = cursor.add(1);
        }
        cursor.write(0);
        cursor = cursor.add(1);
        for &(key, val) in &auxv {
            cursor.write(key);
            cursor.add(1).write(val);
            cursor = cursor.add(2);
        }
        cursor.write(AT_NULL);
        cursor.add(1).write(0);
    }

    // Save guest auxiliary vector so prctl(PR_GET_AUXV) and /proc/self/auxv return
    // guest AT_EXECFN/AT_PHDR/AT_ENTRY/AT_UID instead of host liblinuxshim.so metadata.
    let mut aoff = 0usize;
    for &(key, val) in &auxv {
        if aoff + 16 > MAX_SAVED_AUXV_BYTES {
            break;
        }
        loader.saved_auxv[aoff..aoff + 8].copy_from_slice(&key.to_le_bytes());
        loader.saved_auxv[aoff + 8..aoff + 16].copy_from_slice(&val.to_le_bytes());
        aoff += 16;
    }
    if aoff + 16 <= MAX_SAVED_AUXV_BYTES {
        loader.saved_auxv[aoff..aoff + 16].copy_from_slice(&[0u8; 16]);
        aoff += 16;
    }
    loader.saved_auxv_len = aoff;

    loader.commit_ranges();
    let _ = vfs.set_exe(&guest_canon[..guest_canon_len]);
    let mut cmd_refs: [&[u8]; MAX_EXEC_ARGS] = [&[]; MAX_EXEC_ARGS];
    let mut ci = 0usize;
    while ci < arg_count {
        cmd_refs[ci] = &arg_arena[arg_offs[ci]..arg_offs[ci] + arg_lens[ci]];
        ci += 1;
    }
    vfs.set_cmdline(&cmd_refs[..arg_count]);
    // Update Linux kernel task comm (PR_SET_NAME) so /proc/self/comm and multicall binaries
    // (such as Ubuntu 26.04's Rust uutils/coreutils) see the guest tool name, not liblinuxshim.
    if vfs.comm_len > 0 {
        unsafe { let _ = sc2(SYS_PRCTL, PR_SET_NAME, vfs.comm_guest.as_ptr() as usize); }
    }

    Ok(LoadedImage {
        entry_pc,
        stack_sp: sp as u64,
        euid: creds.euid,
        egid: creds.egid,
        suid_applied,
        sgid_applied,
    })
}
