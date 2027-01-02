//! Pure-Rust in-process rootfs archive extractor supporting `.tar`, `.tar.gz`,
//! and `.tar.xz` without executing external `tar`/`xz` binaries.
//!
//! Designed specifically for unrooted Android `untrusted_app_34` where toybox `tar`
//! fails with `exec xz: Permission denied`.

use std::fs::{self, File};
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use flate2::read::GzDecoder;
use lzma_rust2::XzReader;
use tar::{Archive, EntryType};

const XZ_MAGIC: [u8; 6] = [0xFD, b'7', b'z', b'X', b'Z', 0x00];
const GZ_MAGIC: [u8; 2] = [0x1F, 0x8B];
const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];
const MAX_ENTRIES: u64 = 500_000;
const MAX_SINGLE_FILE_BYTES: u64 = 4 * 1024 * 1024 * 1024; // 4 GiB
const MAX_TOTAL_BYTES: u64 = 32 * 1024 * 1024 * 1024; // 32 GiB

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ArchiveFormat {
    Xz,
    Gzip,
    Tar,
}

fn detect_format(file: &mut File) -> Result<ArchiveFormat, String> {
    let mut magic = [0u8; 6];
    let mut n = 0usize;
    while n < magic.len() {
        match file.read(&mut magic[n..]) {
            Ok(0) => break,
            Ok(read) => n += read,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("failed to read archive header: {e}")),
        }
    }
    file.seek(SeekFrom::Start(0))
        .map_err(|e| format!("failed to rewind archive: {e}"))?;

    if n >= 6 && magic[..6] == XZ_MAGIC {
        Ok(ArchiveFormat::Xz)
    } else if n >= 2 && magic[..2] == GZ_MAGIC {
        Ok(ArchiveFormat::Gzip)
    } else if n >= 4 && magic[..4] == ZSTD_MAGIC {
        Err("zstd (.tar.zst) archives are not yet supported; please supply .tar.xz, .tar.gz, or .tar".into())
    } else {
        Ok(ArchiveFormat::Tar)
    }
}

/// Convert an archive entry path to a safe relative path inside `dest`.
/// Strips leading `/` and `.`, and rejects `..` traversal.
fn clean_rel_path(path: &Path) -> Result<PathBuf, String> {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Normal(part) => out.push(part),
            Component::CurDir | Component::RootDir => {}
            Component::ParentDir => {
                return Err(format!("blocked path traversal in archive entry: {}", path.display()));
            }
            Component::Prefix(_) => {
                return Err(format!("unsupported path prefix in archive entry: {}", path.display()));
            }
        }
    }
    Ok(out)
}

/// Lexically normalize `link` relative to `base` while strictly rejecting any `..`
/// traversal that would escape `dest`.
fn normalize_inside(dest: &Path, base: &Path, link: &Path) -> Result<PathBuf, String> {
    let mut parts = Vec::new();
    let start_rel = if link.is_absolute() {
        Path::new("")
    } else {
        base.strip_prefix(dest)
            .map_err(|_| format!("blocked path outside destination root: {}", base.display()))?
    };
    for comp in start_rel.components().chain(link.components()) {
        match comp {
            Component::Normal(name) => parts.push(name),
            Component::CurDir | Component::RootDir => {}
            Component::ParentDir => {
                if parts.pop().is_none() {
                    return Err(format!("blocked symlink escape: {}", link.display()));
                }
            }
            Component::Prefix(_) => {
                return Err(format!("unsupported path prefix in symlink: {}", link.display()));
            }
        }
    }
    let mut out = dest.to_path_buf();
    for part in parts {
        out.push(part);
    }
    Ok(out)
}

/// Resolve an extraction path relative to `dest`, re-anchoring merged-`/usr`
/// symlink ancestors back inside `dest` and rejecting any relative/absolute `..`
/// escape or excessive symlink chain depth.
fn safe_target_path(dest: &Path, rel: &Path) -> Result<PathBuf, String> {
    const MAX_SYMLINK_HOPS: usize = 16;
    let mut cur = dest.to_path_buf();
    let comps: Vec<_> = rel.components().collect();
    for (idx, comp) in comps.iter().enumerate() {
        let Component::Normal(name) = comp else { continue };
        cur.push(name);
        // Only follow symlinks for ancestor directories (not the final leaf entry).
        if idx + 1 < comps.len() {
            let mut hops = 0usize;
            while hops < MAX_SYMLINK_HOPS {
                let Ok(meta) = fs::symlink_metadata(&cur) else { break };
                if !meta.file_type().is_symlink() {
                    break;
                }
                let link = fs::read_link(&cur)
                    .map_err(|e| format!("read_link {} failed: {e}", cur.display()))?;
                let parent = cur.parent().unwrap_or(dest);
                cur = normalize_inside(dest, parent, &link)?;
                hops += 1;
            }
            if hops >= MAX_SYMLINK_HOPS {
                return Err(format!("too many symlink hops resolving {}", rel.display()));
            }
        }
    }
    Ok(cur)
}

fn write_progress(progress_path: Option<&Path>, files: u64, bytes: u64) {
    if let Some(p) = progress_path {
        let mb = bytes / (1024 * 1024);
        let _ = fs::write(p, format!("{files}|{mb}"));
    }
}

fn copy_bounded<R: Read, W: Write>(
    reader: &mut R,
    writer: &mut W,
    bytes_done: u64,
    label: &str,
) -> Result<u64, String> {
    let remaining_total = MAX_TOTAL_BYTES.saturating_sub(bytes_done);
    let file_cap = MAX_SINGLE_FILE_BYTES.min(remaining_total);
    let mut written: u64 = 0;
    let mut buf = [0u8; 32 * 1024];
    loop {
        let n = match reader.read(&mut buf) {
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("read {label} failed: {e}")),
        };
        if n == 0 {
            break;
        }
        let n_u64 = n as u64;
        if n_u64 > file_cap.saturating_sub(written) {
            if written.saturating_add(n_u64) > MAX_SINGLE_FILE_BYTES {
                return Err(format!(
                    "{label} exceeds maximum single-file size ({MAX_SINGLE_FILE_BYTES} bytes)"
                ));
            }
            return Err(format!(
                "archive exceeds maximum extracted size ({MAX_TOTAL_BYTES} bytes)"
            ));
        }
        writer
            .write_all(&buf[..n])
            .map_err(|e| format!("write {label} failed: {e}"))?;
        written += n_u64;
    }
    Ok(written)
}

fn extract_tar_stream<R: Read>(
    reader: R,
    dest: &Path,
    progress_path: Option<&Path>,
) -> Result<(u64, u64), String> {
    let mut archive = Archive::new(reader);
    archive.set_preserve_permissions(false);
    archive.set_overwrite(true);

    let entries = archive
        .entries()
        .map_err(|e| format!("failed to read tar entries: {e}"))?;

    let mut entry_count: u64 = 0;
    let mut files_done: u64 = 0;
    let mut bytes_done: u64 = 0;

    for entry_res in entries {
        if entry_count >= MAX_ENTRIES {
            return Err(format!("archive exceeds maximum entry limit ({MAX_ENTRIES})"));
        }
        entry_count += 1;

        let mut entry = entry_res.map_err(|e| format!("corrupt tar entry: {e}"))?;
        let raw_path = entry
            .path()
            .map_err(|e| format!("invalid entry path: {e}"))?
            .into_owned();
        let rel = clean_rel_path(&raw_path)?;
        if rel.as_os_str().is_empty() {
            continue;
        }
        let target = safe_target_path(dest, &rel)?;
        let etype = entry.header().entry_type();
        let mode = entry.header().mode().unwrap_or(0o644) & 0o7777;

        match etype {
            EntryType::Directory => {
                fs::create_dir_all(&target)
                    .map_err(|e| format!("mkdir {} failed: {e}", target.display()))?;
                // Keep directories owner-rwx during extraction so child entries succeed.
                // Android/SELinux may strip setuid/setgid/sticky bits on app storage; tolerate chmod failure.
                let _ = fs::set_permissions(&target, fs::Permissions::from_mode(mode | 0o700));
            }
            EntryType::Regular | EntryType::Continuous => {
                if let Ok(declared_size) = entry.header().size() {
                    if declared_size > MAX_SINGLE_FILE_BYTES {
                        return Err(format!(
                            "{} exceeds maximum single-file size ({MAX_SINGLE_FILE_BYTES} bytes)",
                            target.display()
                        ));
                    }
                    if bytes_done.saturating_add(declared_size) > MAX_TOTAL_BYTES {
                        return Err(format!(
                            "archive exceeds maximum extracted size ({MAX_TOTAL_BYTES} bytes)"
                        ));
                    }
                }
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent)
                        .map_err(|e| format!("mkdir parent {} failed: {e}", parent.display()))?;
                }
                if fs::symlink_metadata(&target).is_ok() {
                    let _ = fs::remove_file(&target);
                }
                let mut out = File::create(&target)
                    .map_err(|e| format!("create {} failed: {e}", target.display()))?;
                let target_label = target.display().to_string();
                let written = match copy_bounded(&mut entry, &mut out, bytes_done, &target_label) {
                    Ok(w) => w,
                    Err(err) => {
                        let _ = fs::remove_file(&target);
                        return Err(err);
                    }
                };
                // Android/SELinux may strip setuid/setgid bits on untrusted_app storage; tolerate chmod failure.
                let _ = fs::set_permissions(&target, fs::Permissions::from_mode(mode));
                bytes_done = bytes_done
                    .checked_add(written)
                    .filter(|&total| total <= MAX_TOTAL_BYTES)
                    .ok_or_else(|| {
                        format!("archive exceeds maximum extracted size ({MAX_TOTAL_BYTES} bytes)")
                    })?;
                files_done += 1;
            }
            EntryType::Symlink => {
                let link_name = entry
                    .link_name()
                    .map_err(|e| format!("invalid symlink target for {}: {e}", target.display()))?
                    .ok_or_else(|| format!("missing symlink target for {}", target.display()))?;
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent)
                        .map_err(|e| format!("mkdir parent {} failed: {e}", parent.display()))?;
                }
                if fs::symlink_metadata(&target).is_ok() {
                    let _ = fs::remove_file(&target);
                }
                // Preserve guest symlink targets verbatim (they resolve inside shim-core VFS).
                symlink(link_name.as_ref(), &target).map_err(|e| {
                    format!(
                        "symlink {} -> {} failed: {e}",
                        target.display(),
                        link_name.display()
                    )
                })?;
                files_done += 1;
            }
            EntryType::Link => {
                let link_name = entry
                    .link_name()
                    .map_err(|e| format!("invalid hardlink target for {}: {e}", target.display()))?
                    .ok_or_else(|| format!("missing hardlink target for {}", target.display()))?;
                let link_rel = clean_rel_path(link_name.as_ref())?;
                if link_rel.as_os_str().is_empty() {
                    return Err(format!("empty hardlink target for {}", target.display()));
                }
                let src = safe_target_path(dest, &link_rel)?;
                let src_rel = src.strip_prefix(dest).map_err(|_| {
                    format!("blocked hardlink source outside destination root: {}", src.display())
                })?;
                if src_rel.as_os_str().is_empty()
                    || !src_rel.components().all(|c| matches!(c, Component::Normal(_)))
                {
                    return Err(format!("blocked invalid hardlink source: {}", src.display()));
                }
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent)
                        .map_err(|e| format!("mkdir parent {} failed: {e}", parent.display()))?;
                }
                if fs::symlink_metadata(&target).is_ok() {
                    let _ = fs::remove_file(&target);
                }
                if let Err(hl_err) = fs::hard_link(&src, &target) {
                    // Android SELinux can deny hard_link in untrusted_app; fall back to copying
                    // only regular files (inspect via symlink_metadata so a leaf symlink cannot escape).
                    let src_meta = fs::symlink_metadata(&src).map_err(|e| {
                        format!(
                            "hardlink {} -> {} failed ({hl_err}) and source metadata failed: {e}",
                            target.display(),
                            src.display()
                        )
                    })?;
                    if !src_meta.file_type().is_file() {
                        return Err(format!(
                            "hardlink copy fallback rejected non-regular source {} (hard_link error: {hl_err})",
                            src.display()
                        ));
                    }
                    if src_meta.len() > MAX_SINGLE_FILE_BYTES {
                        return Err(format!(
                            "{} exceeds maximum single-file size ({MAX_SINGLE_FILE_BYTES} bytes)",
                            src.display()
                        ));
                    }
                    if bytes_done.saturating_add(src_meta.len()) > MAX_TOTAL_BYTES {
                        return Err(format!(
                            "archive exceeds maximum extracted size ({MAX_TOTAL_BYTES} bytes)"
                        ));
                    }
                    let mut src_file = File::open(&src).map_err(|e| {
                        format!(
                            "hardlink {} -> {} failed ({hl_err}) and open source failed: {e}",
                            target.display(),
                            src.display()
                        )
                    })?;
                    let mut out = File::create(&target).map_err(|e| {
                        format!(
                            "hardlink {} -> {} failed ({hl_err}) and create target failed: {e}",
                            target.display(),
                            src.display()
                        )
                    })?;
                    let target_label = target.display().to_string();
                    let written = match copy_bounded(&mut src_file, &mut out, bytes_done, &target_label) {
                        Ok(w) => w,
                        Err(err) => {
                            let _ = fs::remove_file(&target);
                            return Err(format!("hardlink copy fallback failed ({hl_err}): {err}"));
                        }
                    };
                    // Android/SELinux may strip setuid/setgid bits on untrusted_app storage; tolerate chmod failure.
                    let _ = fs::set_permissions(
                        &target,
                        fs::Permissions::from_mode(src_meta.permissions().mode() & 0o7777),
                    );
                    bytes_done = bytes_done
                        .checked_add(written)
                        .filter(|&total| total <= MAX_TOTAL_BYTES)
                        .ok_or_else(|| {
                            format!("archive exceeds maximum extracted size ({MAX_TOTAL_BYTES} bytes)")
                        })?;
                }
                files_done += 1;
            }
            EntryType::Char | EntryType::Block | EntryType::Fifo => {
                // Unrooted Android forbids mknod; DroidLinux bind-mounts required /dev nodes.
            }
            _ => {}
        }

        if files_done % 64 == 0 {
            write_progress(progress_path, files_done, bytes_done);
        }
    }

    write_progress(progress_path, files_done, bytes_done);
    Ok((files_done, bytes_done))
}

/// Extract a `.tar`, `.tar.gz`, or `.tar.xz` rootfs tarball completely in-process.
/// Returns `Ok((files_extracted, bytes_written))` or a descriptive error string.
pub fn extract_rootfs_archive(
    archive_path: &Path,
    dest_dir: &Path,
    progress_path: Option<&Path>,
) -> Result<(u64, u64), String> {
    fs::create_dir_all(dest_dir)
        .map_err(|e| format!("failed to create {}: {e}", dest_dir.display()))?;
    let mut file = File::open(archive_path)
        .map_err(|e| format!("failed to open {}: {e}", archive_path.display()))?;
    let fmt = detect_format(&mut file)?;
    let buffered = BufReader::with_capacity(256 * 1024, file);

    match fmt {
        ArchiveFormat::Xz => {
            let xz = XzReader::new(buffered, true);
            extract_tar_stream(xz, dest_dir, progress_path)
        }
        ArchiveFormat::Gzip => {
            let gz = GzDecoder::new(buffered);
            extract_tar_stream(gz, dest_dir, progress_path)
        }
        ArchiveFormat::Tar => extract_tar_stream(buffered, dest_dir, progress_path),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn make_temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("dl-extract-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn extracts_real_tar_xz_and_tar_gz() {
        let tmp = make_temp_dir("xz");
        let src = tmp.join("src");
        let long_dir = src
            .join("usr/share")
            .join("a".repeat(60))
            .join("b".repeat(60))
            .join("c".repeat(40));
        fs::create_dir_all(src.join("usr/bin")).unwrap();
        fs::create_dir_all(&long_dir).unwrap();
        let hello = src.join("usr/bin/hello");
        fs::write(&hello, b"#!/bin/sh\necho ok\n").unwrap();
        fs::set_permissions(&hello, fs::Permissions::from_mode(0o755)).unwrap();
        symlink("usr/bin", src.join("bin")).unwrap();
        symlink("/usr/bin/hello", src.join("usr/bin/hello-abs")).unwrap();
        fs::write(long_dir.join("data.txt"), b"long-path-ok").unwrap();

        let xz_path = tmp.join("rootfs.tar.xz");
        assert!(Command::new("tar")
            .args(["-C", src.to_str().unwrap(), "-cJf", xz_path.to_str().unwrap(), "."])
            .status()
            .unwrap()
            .success());

        let dst = tmp.join("dst");
        let progress = tmp.join("progress.txt");
        let (files, bytes) = extract_rootfs_archive(&xz_path, &dst, Some(&progress)).unwrap();
        assert!(files >= 3 && bytes > 20);
        assert!(progress.exists());
        assert_eq!(
            fs::read_to_string(dst.join("usr/share").join("a".repeat(60)).join("b".repeat(60)).join("c".repeat(40)).join("data.txt")).unwrap(),
            "long-path-ok"
        );
        let mode = fs::metadata(dst.join("usr/bin/hello")).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);
        assert_eq!(fs::read_link(dst.join("bin")).unwrap(), Path::new("usr/bin"));
        assert_eq!(fs::read_link(dst.join("usr/bin/hello-abs")).unwrap(), Path::new("/usr/bin/hello"));

        let gz_path = tmp.join("rootfs.tar.gz");
        assert!(Command::new("tar")
            .args(["-C", src.to_str().unwrap(), "-czf", gz_path.to_str().unwrap(), "."])
            .status()
            .unwrap()
            .success());
        let dst_gz = tmp.join("dst_gz");
        extract_rootfs_archive(&gz_path, &dst_gz, None).unwrap();
        assert!(dst_gz.join("usr/bin/hello").exists());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn rejects_parent_traversal() {
        assert!(clean_rel_path(Path::new("../etc/passwd")).is_err());
        assert!(clean_rel_path(Path::new("usr/../../evil")).is_err());
        assert_eq!(clean_rel_path(Path::new("./usr/bin/bash")).unwrap(), PathBuf::from("usr/bin/bash"));
    }

    #[test]
    fn handles_hardlink_with_copy_fallback() {
        let tmp = make_temp_dir("hl");
        let tar_path = tmp.join("hl.tar");
        let mut builder = tar::Builder::new(File::create(&tar_path).unwrap());

        let payload = b"hardlink-data";
        let mut h1 = tar::Header::new_gnu();
        h1.set_size(payload.len() as u64);
        h1.set_mode(0o644);
        h1.set_cksum();
        builder.append_data(&mut h1, "usr/bin/orig", &payload[..]).unwrap();

        let mut h2 = tar::Header::new_gnu();
        h2.set_entry_type(EntryType::Link);
        h2.set_size(0);
        h2.set_mode(0o644);
        h2.set_cksum();
        builder.append_link(&mut h2, "usr/bin/copy", "usr/bin/orig").unwrap();
        builder.finish().unwrap();

        let dst = tmp.join("dst");
        extract_rootfs_archive(&tar_path, &dst, None).unwrap();
        assert_eq!(fs::read_to_string(dst.join("usr/bin/copy")).unwrap(), "hardlink-data");
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn preserves_setuid_and_sticky_bits() {
        let tmp = make_temp_dir("modes");
        let tar_path = tmp.join("modes.tar");
        let mut builder = tar::Builder::new(File::create(&tar_path).unwrap());

        let mut h_dir = tar::Header::new_gnu();
        h_dir.set_entry_type(EntryType::Directory);
        h_dir.set_size(0);
        h_dir.set_mode(0o1777);
        h_dir.set_cksum();
        builder.append_data(&mut h_dir, "tmp", io::empty()).unwrap();

        let payload = b"#!/bin/sh\n";
        let mut h_suid = tar::Header::new_gnu();
        h_suid.set_size(payload.len() as u64);
        h_suid.set_mode(0o4755);
        h_suid.set_cksum();
        builder.append_data(&mut h_suid, "usr/bin/sudo.ws", &payload[..]).unwrap();
        builder.finish().unwrap();

        let dst = tmp.join("dst");
        extract_rootfs_archive(&tar_path, &dst, None).unwrap();
        let tmp_mode = fs::symlink_metadata(dst.join("tmp")).unwrap().permissions().mode() & 0o7777;
        let suid_mode = fs::symlink_metadata(dst.join("usr/bin/sudo.ws")).unwrap().permissions().mode() & 0o7777;
        assert_eq!(tmp_mode, 0o1777);
        assert_eq!(suid_mode, 0o4755);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn blocks_relative_symlink_escape_and_allows_in_root_link() {
        let tmp = make_temp_dir("symesc");
        let tar_path = tmp.join("evil.tar");
        let mut builder = tar::Builder::new(File::create(&tar_path).unwrap());

        let mut h_sym = tar::Header::new_gnu();
        h_sym.set_entry_type(EntryType::Symlink);
        h_sym.set_size(0);
        h_sym.set_mode(0o777);
        h_sym.set_cksum();
        builder.append_link(&mut h_sym, "a", "../../outside").unwrap();

        let payload = b"escape!";
        let mut h_file = tar::Header::new_gnu();
        h_file.set_size(payload.len() as u64);
        h_file.set_mode(0o644);
        h_file.set_cksum();
        builder.append_data(&mut h_file, "a/pwned", &payload[..]).unwrap();
        builder.finish().unwrap();

        let dst = tmp.join("dst");
        let res = extract_rootfs_archive(&tar_path, &dst, None);
        assert!(res.is_err(), "expected relative symlink escape to be blocked");
        assert!(!tmp.join("outside/pwned").exists());

        // In-root relative symlink (e.g. a/b -> ../usr/bin) must still work cleanly.
        let safe_resolved = normalize_inside(&dst, &dst.join("a/b"), Path::new("../usr/bin")).unwrap();
        assert_eq!(safe_resolved, dst.join("a/usr/bin"));
        let _ = fs::remove_dir_all(&tmp);
    }
}
