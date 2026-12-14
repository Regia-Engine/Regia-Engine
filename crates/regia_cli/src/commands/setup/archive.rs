// SPDX-License-Identifier: MPL-2.0
//! Safe archive extraction (`.tar.gz` and `.zip`) for `regia setup` (`engine_archive`, ADR-13679).
//!
//! Uses only the workspace `flate2` crate (no new dependency). Every entry path is validated
//! before writing: absolute paths, Windows drive prefixes, `..` traversal components, and
//! symlinks or hard links are rejected so an archive cannot write outside its destination folder.

use std::fs::File;
use std::io::{BufReader, Read};
use std::path::{Component, Path, PathBuf};

use flate2::Crc;
use flate2::read::{DeflateDecoder, GzDecoder};

use super::SetupError;

/// Maximum uncompressed size of a single archive entry (512 MiB).
const MAX_ENTRY_BYTES: u64 = 512 * 1024 * 1024;
/// Maximum total uncompressed bytes unpacked from one archive (2 GiB).
const MAX_TOTAL_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Unpacks a `.tar.gz` or `.zip` archive into `dest`, optionally stripping a single leading
/// directory prefix when `strip_prefix` is `Some(prefix)` or stripping a single common top-level
/// directory when `strip_common_root` is true.
///
/// # Errors
///
/// `setup_step_failed` on IO, format, CRC, or path-traversal errors.
pub fn unpack_archive(
    archive: &Path,
    dest: &Path,
    strip_common_root: bool,
    strip_prefix: Option<&str>,
) -> Result<Vec<PathBuf>, SetupError> {
    let name = archive
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if name.ends_with(".zip") {
        unpack_zip(archive, dest, strip_common_root, strip_prefix)
    } else if name.ends_with(".tar.gz") || name.ends_with(".tgz") {
        unpack_tar_gz(archive, dest, strip_common_root, strip_prefix)
    } else {
        Err(SetupError::new(
            "setup_step_failed",
            format!("unsupported archive format: {}", archive.display()),
            "provide a .tar.gz or .zip release archive",
        ))
    }
}

fn archive_err(archive: &Path, detail: impl std::fmt::Display) -> SetupError {
    SetupError::new(
        "setup_step_failed",
        format!("cannot unpack {}: {detail}", archive.display()),
        "download the archive again and retry",
    )
}

/// Validates and normalizes an archive-relative entry path, rejecting traversal or absolute paths.
fn sanitize_rel_path(raw: &str) -> Result<Option<PathBuf>, String> {
    let trimmed = raw.trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "." {
        return Ok(None);
    }
    if raw.starts_with('/') || raw.starts_with('\\') || raw.contains('\0') {
        return Err(format!("unsafe archive path `{raw}`"));
    }
    let normalized = trimmed.replace('\\', "/");
    let mut out = PathBuf::new();
    for part in normalized.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." || part.contains(':') {
            return Err(format!("unsafe archive path `{raw}`"));
        }
        out.push(part);
    }
    if out.as_os_str().is_empty() {
        return Ok(None);
    }
    // Double-check through std::path::Path components.
    for comp in out.components() {
        if !matches!(comp, Component::Normal(_)) {
            return Err(format!("unsafe archive path `{raw}`"));
        }
    }
    Ok(Some(out))
}

fn strip_entry_root(rel: &Path, common: Option<&str>, prefix: Option<&str>) -> Option<PathBuf> {
    let mut comps = rel.components();
    let first = comps.next()?;
    let first_str = first.as_os_str().to_str();
    let after_common = if common.is_some() && first_str == common {
        comps.as_path()
    } else {
        rel
    };
    let after_prefix = if let Some(p) = prefix {
        after_common.strip_prefix(p).unwrap_or(after_common)
    } else {
        after_common
    };
    if after_prefix.as_os_str().is_empty() {
        None
    } else {
        Some(after_prefix.to_path_buf())
    }
}

fn find_common_root(paths: &[PathBuf]) -> Option<String> {
    let mut root: Option<String> = None;
    for p in paths {
        let first = p.components().next()?.as_os_str().to_str()?.to_string();
        if p.components().count() < 2 {
            // A top-level file sits directly at the archive root; do not strip.
            return None;
        }
        match &root {
            None => root = Some(first),
            Some(existing) if existing != &first => return None,
            Some(_) => {}
        }
    }
    root
}

struct TarEntry {
    path: PathBuf,
    is_dir: bool,
    mode: u32,
    bytes: Vec<u8>,
}

fn parse_octal(field: &[u8]) -> Result<u64, String> {
    let text = std::str::from_utf8(field)
        .map_err(|_| "non-UTF-8 tar header field".to_string())?
        .trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace());
    if text.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(text, 8).map_err(|err| format!("bad tar octal `{text}`: {err}"))
}

fn header_str(field: &[u8]) -> Result<&str, String> {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    std::str::from_utf8(&field[..end]).map_err(|_| "non-UTF-8 tar path".to_string())
}

fn parse_pax_path(data: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(data).ok()?;
    let mut rest = text;
    while !rest.is_empty() {
        let space = rest.find(' ')?;
        let len: usize = rest[..space].parse().ok()?;
        if len == 0 || len > rest.len() {
            break;
        }
        let record = &rest[space + 1..len];
        let record = record.strip_suffix('\n').unwrap_or(record);
        if let Some(val) = record.strip_prefix("path=") {
            return Some(val.to_string());
        }
        rest = &rest[len..];
    }
    None
}

fn read_exact_or_eof(r: &mut impl Read, buf: &mut [u8]) -> std::io::Result<bool> {
    let mut filled = 0;
    while filled < buf.len() {
        let n = r.read(&mut buf[filled..])?;
        if n == 0 {
            if filled == 0 {
                return Ok(false);
            }
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "truncated tar block",
            ));
        }
        filled += n;
    }
    Ok(true)
}

fn unpack_tar_gz(
    archive: &Path,
    dest: &Path,
    strip_common_root: bool,
    strip_prefix: Option<&str>,
) -> Result<Vec<PathBuf>, SetupError> {
    let file = File::open(archive).map_err(|err| archive_err(archive, err))?;
    let mut gz = GzDecoder::new(BufReader::new(file));
    let mut entries = Vec::new();
    let mut total_bytes: u64 = 0;
    let mut next_long_name: Option<String> = None;
    let mut header = [0u8; 512];

    while read_exact_or_eof(&mut gz, &mut header).map_err(|err| archive_err(archive, err))? {
        if header.iter().all(|&b| b == 0) {
            break;
        }
        let typeflag = header[156];
        let size = parse_octal(&header[124..136]).map_err(|err| archive_err(archive, err))?;
        if size > MAX_ENTRY_BYTES {
            return Err(archive_err(archive, format!("entry too large ({size} bytes)")));
        }
        total_bytes = total_bytes.saturating_add(size);
        if total_bytes > MAX_TOTAL_BYTES {
            return Err(archive_err(archive, "unpacked archive exceeds size limit"));
        }
        let mode = parse_octal(&header[100..108]).map_err(|err| archive_err(archive, err))? as u32;
        let name = header_str(&header[0..100]).map_err(|err| archive_err(archive, err))?;
        let prefix = header_str(&header[345..500]).map_err(|err| archive_err(archive, err))?;
        let full_raw = if let Some(long) = next_long_name.take() {
            long
        } else if prefix.is_empty() {
            name.to_string()
        } else {
            format!("{prefix}/{name}")
        };

        let size_usize = usize::try_from(size).map_err(|err| archive_err(archive, err))?;
        let mut data = vec![0u8; size_usize];
        if size_usize > 0 {
            gz.read_exact(&mut data)
                .map_err(|err| archive_err(archive, err))?;
        }
        if !size_usize.is_multiple_of(512) {
            let pad_len = 512 - (size_usize % 512);
            let mut pad = [0u8; 512];
            gz.read_exact(&mut pad[..pad_len])
                .map_err(|err| archive_err(archive, err))?;
        }

        match typeflag {
            b'L' => {
                let end = data.iter().position(|&b| b == 0).unwrap_or(data.len());
                let long = std::str::from_utf8(&data[..end])
                    .map_err(|_| archive_err(archive, "non-UTF-8 GNU long name"))?;
                next_long_name = Some(long.to_string());
            }
            b'x' => {
                if let Some(p) = parse_pax_path(&data) {
                    next_long_name = Some(p);
                }
            }
            b'g' => {}
            b'5' => {
                if let Some(rel) = sanitize_rel_path(&full_raw).map_err(|e| archive_err(archive, e))? {
                    entries.push(TarEntry {
                        path: rel,
                        is_dir: true,
                        mode,
                        bytes: Vec::new(),
                    });
                }
            }
            0 | b'0' => {
                if let Some(rel) = sanitize_rel_path(&full_raw).map_err(|e| archive_err(archive, e))? {
                    entries.push(TarEntry {
                        path: rel,
                        is_dir: false,
                        mode,
                        bytes: data,
                    });
                }
            }
            other => {
                return Err(archive_err(
                    archive,
                    format!("unsupported tar entry type `{}` for `{full_raw}`", other as char),
                ));
            }
        }
    }

    let file_paths: Vec<PathBuf> = entries
        .iter()
        .filter(|e| !e.is_dir)
        .map(|e| e.path.clone())
        .collect();
    let common = if strip_common_root {
        find_common_root(&file_paths)
    } else {
        None
    };

    std::fs::create_dir_all(dest).map_err(|err| archive_err(archive, err))?;
    let mut written = Vec::new();
    for entry in entries {
        let Some(rel) = strip_entry_root(&entry.path, common.as_deref(), strip_prefix) else {
            continue;
        };
        let target = dest.join(&rel);
        if entry.is_dir {
            std::fs::create_dir_all(&target).map_err(|err| archive_err(archive, err))?;
            continue;
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(|err| archive_err(archive, err))?;
        }
        std::fs::write(&target, &entry.bytes).map_err(|err| archive_err(archive, err))?;
        set_exec_if_needed(&target, entry.mode);
        written.push(target);
    }
    Ok(written)
}

fn le_u16(bytes: &[u8], off: usize) -> Result<u16, String> {
    let slice: [u8; 2] = bytes
        .get(off..off + 2)
        .ok_or_else(|| "truncated zip header".to_string())?
        .try_into()
        .map_err(|_| "truncated zip header".to_string())?;
    Ok(u16::from_le_bytes(slice))
}

fn le_u32(bytes: &[u8], off: usize) -> Result<u32, String> {
    let slice: [u8; 4] = bytes
        .get(off..off + 4)
        .ok_or_else(|| "truncated zip header".to_string())?
        .try_into()
        .map_err(|_| "truncated zip header".to_string())?;
    Ok(u32::from_le_bytes(slice))
}

struct ZipEntry {
    path: PathBuf,
    is_dir: bool,
    mode: u32,
    bytes: Vec<u8>,
}

fn unpack_zip(
    archive: &Path,
    dest: &Path,
    strip_common_root: bool,
    strip_prefix: Option<&str>,
) -> Result<Vec<PathBuf>, SetupError> {
    let raw = std::fs::read(archive).map_err(|err| archive_err(archive, err))?;
    // Locate the End of Central Directory record (0x06054b50).
    let min_eocd = 22;
    if raw.len() < min_eocd {
        return Err(archive_err(archive, "file too small to be a zip archive"));
    }
    let search_start = raw.len().saturating_sub(22 + 65_535);
    let mut eocd_pos = None;
    for i in (search_start..=raw.len() - min_eocd).rev() {
        if raw[i..i + 4] == [0x50, 0x4b, 0x05, 0x06] {
            let comment_len = usize::from(le_u16(&raw, i + 20).map_err(|e| archive_err(archive, e))?);
            if i + min_eocd + comment_len == raw.len() {
                eocd_pos = Some(i);
                break;
            }
        }
    }
    let eocd = eocd_pos.ok_or_else(|| archive_err(archive, "missing zip end-of-central-directory"))?;
    let entry_count = usize::from(le_u16(&raw, eocd + 10).map_err(|e| archive_err(archive, e))?);
    let cd_size = le_u32(&raw, eocd + 12).map_err(|e| archive_err(archive, e))? as usize;
    let cd_offset = le_u32(&raw, eocd + 16).map_err(|e| archive_err(archive, e))? as usize;
    let cd_end = cd_offset
        .checked_add(cd_size)
        .filter(|&end| end <= raw.len())
        .ok_or_else(|| archive_err(archive, "zip central directory out of bounds"))?;

    let mut entries = Vec::with_capacity(entry_count);
    let mut total_bytes: u64 = 0;
    let mut pos = cd_offset;
    for _ in 0..entry_count {
        if pos + 46 > cd_end || raw[pos..pos + 4] != [0x50, 0x4b, 0x01, 0x02] {
            return Err(archive_err(archive, "invalid zip central directory header"));
        }
        let method = le_u16(&raw, pos + 10).map_err(|e| archive_err(archive, e))?;
        let expect_crc = le_u32(&raw, pos + 16).map_err(|e| archive_err(archive, e))?;
        let comp_size = le_u32(&raw, pos + 20).map_err(|e| archive_err(archive, e))? as usize;
        let uncomp_size = u64::from(le_u32(&raw, pos + 24).map_err(|e| archive_err(archive, e))?);
        let name_len = usize::from(le_u16(&raw, pos + 28).map_err(|e| archive_err(archive, e))?);
        let extra_len = usize::from(le_u16(&raw, pos + 30).map_err(|e| archive_err(archive, e))?);
        let comment_len = usize::from(le_u16(&raw, pos + 32).map_err(|e| archive_err(archive, e))?);
        let ext_attr = le_u32(&raw, pos + 38).map_err(|e| archive_err(archive, e))?;
        let local_off = le_u32(&raw, pos + 42).map_err(|e| archive_err(archive, e))? as usize;
        let name_end = pos + 46 + name_len;
        let name_bytes = raw
            .get(pos + 46..name_end)
            .ok_or_else(|| archive_err(archive, "truncated zip entry name"))?;
        let name =
            std::str::from_utf8(name_bytes).map_err(|_| archive_err(archive, "non-UTF-8 zip entry name"))?;
        pos = name_end + extra_len + comment_len;

        if uncomp_size > MAX_ENTRY_BYTES {
            return Err(archive_err(archive, format!("entry `{name}` too large")));
        }
        total_bytes = total_bytes.saturating_add(uncomp_size);
        if total_bytes > MAX_TOTAL_BYTES {
            return Err(archive_err(archive, "unpacked archive exceeds size limit"));
        }

        let is_dir = name.ends_with('/');
        let unix_mode = (ext_attr >> 16) & 0o177_777;
        // Reject Unix symlinks (S_IFLNK = 0o120000).
        if (unix_mode & 0o170_000) == 0o120_000 {
            return Err(archive_err(archive, format!("symlink `{name}` refused")));
        }
        let Some(rel) = sanitize_rel_path(name).map_err(|e| archive_err(archive, e))? else {
            continue;
        };
        if is_dir {
            entries.push(ZipEntry {
                path: rel,
                is_dir: true,
                mode: unix_mode,
                bytes: Vec::new(),
            });
            continue;
        }

        if local_off + 30 > raw.len() || raw[local_off..local_off + 4] != [0x50, 0x4b, 0x03, 0x04] {
            return Err(archive_err(archive, format!("bad local header for `{name}`")));
        }
        let l_name_len = usize::from(le_u16(&raw, local_off + 26).map_err(|e| archive_err(archive, e))?);
        let l_extra_len = usize::from(le_u16(&raw, local_off + 28).map_err(|e| archive_err(archive, e))?);
        let data_start = local_off + 30 + l_name_len + l_extra_len;
        let data_end = data_start
            .checked_add(comp_size)
            .filter(|&end| end <= raw.len())
            .ok_or_else(|| archive_err(archive, format!("truncated data for `{name}`")))?;
        let comp = &raw[data_start..data_end];
        let data = match method {
            0 => comp.to_vec(),
            8 => {
                let mut dec = DeflateDecoder::new(comp).take(MAX_ENTRY_BYTES + 1);
                let mut out = Vec::new();
                dec.read_to_end(&mut out)
                    .map_err(|err| archive_err(archive, err))?;
                if out.len() as u64 != uncomp_size {
                    return Err(archive_err(archive, format!("size mismatch for `{name}`")));
                }
                out
            }
            other => {
                return Err(archive_err(
                    archive,
                    format!("unsupported zip compression method {other} for `{name}`"),
                ));
            }
        };
        let mut crc = Crc::new();
        crc.update(&data);
        if crc.sum() != expect_crc {
            return Err(archive_err(archive, format!("CRC mismatch for `{name}`")));
        }
        entries.push(ZipEntry {
            path: rel,
            is_dir: false,
            mode: unix_mode,
            bytes: data,
        });
    }

    let file_paths: Vec<PathBuf> = entries
        .iter()
        .filter(|e| !e.is_dir)
        .map(|e| e.path.clone())
        .collect();
    let common = if strip_common_root {
        find_common_root(&file_paths)
    } else {
        None
    };

    std::fs::create_dir_all(dest).map_err(|err| archive_err(archive, err))?;
    let mut written = Vec::new();
    for entry in entries {
        let Some(rel) = strip_entry_root(&entry.path, common.as_deref(), strip_prefix) else {
            continue;
        };
        let target = dest.join(&rel);
        if entry.is_dir {
            std::fs::create_dir_all(&target).map_err(|err| archive_err(archive, err))?;
            continue;
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(|err| archive_err(archive, err))?;
        }
        std::fs::write(&target, &entry.bytes).map_err(|err| archive_err(archive, err))?;
        set_exec_if_needed(&target, entry.mode);
        written.push(target);
    }
    Ok(written)
}

#[cfg(unix)]
fn set_exec_if_needed(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    if mode & 0o111 != 0 {
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode & 0o777));
    }
}

#[cfg(not(unix))]
fn set_exec_if_needed(_path: &Path, _mode: u32) {}
