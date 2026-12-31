// SPDX-License-Identifier: MPL-2.0
//! Safe unpacking of a downloaded update archive (`.tar.gz` or `.zip`) into a new folder.
//!
//! Unpacking runs in two passes. The first pass reads every entry header and refuses the archive (before any
//! folder is created or byte written) for: an unsafe name ([`check_name`]), a link or special file, a name given
//! twice (compared without case, as Windows and macOS file systems do), a file that is also a folder, more than
//! [`MAX_ENTRIES`] entries, a declared unpacked total over [`MAX_UNPACKED`], or, in a tar, more than 1 MiB plus
//! 4 KiB for each entry outside file data. The second pass writes into a
//! scratch folder next to the destination, checks each file's exact size (and CRC-32 for zip), and renames the
//! scratch folder to the destination only when everything matched; on any error the scratch folder is removed.
//!
//! A single top-level folder shared by every entry (`game-1.4.0/...`) is dropped, so the destination holds the
//! release's files directly.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::crc32::Crc32;
use crate::manifest::ArchiveKind;

/// Most entries (files and folders) an archive may hold.
pub const MAX_ENTRIES: usize = 20_000;

/// Largest declared unpacked total, in bytes (8 GiB).
pub const MAX_UNPACKED: u64 = 8 * 1024 * 1024 * 1024;

/// Longest name component, in bytes: the common file-system limit.
const MAX_COMPONENT: usize = 255;

/// Largest zip central directory read into memory (64 MiB); [`MAX_ENTRIES`] real entries need far less.
const MAX_CENTRAL_DIRECTORY: u64 = 64 * 1024 * 1024;

/// Why an archive was refused or could not be unpacked. Display gives a player-facing next step without
/// file names; Debug retains the diagnostic detail.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ArchiveError {
    /// The archive structure is broken or truncated.
    Damaged(&'static str),
    /// An entry name escapes the folder or cannot be created on every supported file system.
    UnsafeName(String),
    /// An entry name is not UTF-8.
    UnreadableName,
    /// Two entries name the same path (ignoring case), or a file is also a folder.
    Duplicate(String),
    /// A zip entry is encrypted.
    Encrypted,
    /// A zip compression method or layout this crate does not read.
    Unsupported(&'static str),
    /// A zip64 archive.
    Zip64,
    /// A symbolic link, hard link, device, pipe or other special entry.
    Link(String),
    /// More than [`MAX_ENTRIES`] entries.
    TooManyEntries,
    /// The declared unpacked total exceeds [`MAX_UNPACKED`].
    TooLarge,
    /// A file's data does not match its declared size or checksum.
    EntryDamaged(String),
    /// The destination or its scratch folder already exists.
    Exists,
    /// The archive file could not be read.
    Read(String),
    /// The scratch folder could not be created.
    Create(String),
    /// A file could not be written.
    Write(String),
    /// The finished scratch folder could not be moved into place.
    Finish(String),
}

impl std::fmt::Display for ArchiveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Damaged(_) => f.write_str("the update archive is damaged or incomplete; download a fresh release"),
            Self::UnsafeName(_) => {
                f.write_str("the update archive has an unsafe file name; report it and download a fresh release")
            }
            Self::UnreadableName => {
                f.write_str("the update archive has an unreadable file name; report it and download a fresh release")
            }
            Self::Duplicate(_) => {
                f.write_str("the update archive names a file twice; report it and download a fresh release")
            }
            Self::Encrypted => {
                f.write_str("the update archive is password-protected; report it and download a fresh release")
            }
            Self::Unsupported(_) => f.write_str(
                "this launcher cannot unpack this update archive; download and install a fresh release",
            ),
            Self::Zip64 => f.write_str(
                "this launcher cannot open this large update archive; download and install a fresh release",
            ),
            Self::Link(_) => f.write_str(
                "the update archive contains a link or an unsupported file type; report it and download a fresh release",
            ),
            Self::TooManyEntries => {
                f.write_str("the update archive has too many files; report it and download a fresh release")
            }
            Self::TooLarge => f.write_str(
                "the update archive exceeds the unpacked size limit; report it and download a fresh release",
            ),
            Self::EntryDamaged(_) => f.write_str("a file in the update archive is damaged; download a fresh release"),
            Self::Exists => f.write_str(
                "the temporary update folder already exists; close other launchers and start again",
            ),
            Self::Read(err) => write!(
                f,
                "cannot read the downloaded update; check folder permissions and start again ({err})"
            ),
            Self::Create(err) => write!(
                f,
                "cannot create temporary update files; check free disk space and folder permissions, then start \
                 again ({err})"
            ),
            Self::Write(err) => write!(
                f,
                "cannot unpack the update; check free disk space and folder permissions, then start again ({err})"
            ),
            Self::Finish(err) => write!(
                f,
                "cannot finish unpacking the update; check folder permissions and start again ({err})"
            ),
        }
    }
}

impl std::error::Error for ArchiveError {}

/// Device names Windows reserves in every folder, compared without case against the part of a name component
/// before its first `.` (trailing spaces ignored). `COM` and `LPT` take a digit or a superscript one to three.
const RESERVED: [&str; 6] = ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"];

fn is_reserved(component: &str) -> bool {
    let base = component
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    if RESERVED.contains(&base.as_str()) {
        return true;
    }
    let Some(rest) = base.strip_prefix("COM").or_else(|| base.strip_prefix("LPT")) else {
        return false;
    };
    let mut chars = rest.chars();
    matches!(
        (chars.next(), chars.next()),
        (Some('0'..='9' | '¹' | '²' | '³'), None)
    )
}

/// Checks one entry name and splits it into path components (`/` separated; empty and `.` components dropped).
///
/// The same rules apply on every host, so an archive that unpacks on Linux also unpacks on Windows and macOS.
/// Refused: an absolute name, a `..` component, `\`, `:` (drive letters and NTFS streams), `<>"|?*`, NUL and
/// other control characters, a component ending in `.` or a space, a component longer than 255 bytes, and the
/// Windows device names (`CON`, `PRN`, `AUX`, `NUL`, `CONIN$`, `CONOUT$`, `COM0`-`COM9`, `LPT0`-`LPT9` and their
/// superscript `¹²³` forms) with or without an extension. An empty result means the archive root (`./`).
///
/// # Errors
/// [`ArchiveError::UnsafeName`] with the name.
pub fn check_name(name: &str) -> Result<Vec<String>, ArchiveError> {
    let unsafe_name = || ArchiveError::UnsafeName(name.to_owned());
    if name.starts_with('/')
        || name
            .chars()
            .any(|c| c.is_control() || matches!(c, '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*'))
    {
        return Err(unsafe_name());
    }
    let mut parts = Vec::new();
    for part in name.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".."
            || part.len() > MAX_COMPONENT
            || part.ends_with('.')
            || part.ends_with(' ')
            || is_reserved(part)
        {
            return Err(unsafe_name());
        }
        parts.push(part.to_owned());
    }
    Ok(parts)
}

/// Where a zip entry's data lies and how it is stored.
#[derive(Clone, Copy, Debug)]
struct ZipData {
    start: u64,
    compressed: u64,
    deflated: bool,
    crc: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Dir,
    File { size: u64, exec: bool },
}

/// One listed entry from the first pass.
#[derive(Clone, Debug)]
struct Entry {
    name: String,
    parts: Vec<String>,
    kind: Kind,
    zip: Option<ZipData>,
    /// Nothing to create: the archive root (`./`) or the dropped shared top folder.
    skip: bool,
}

/// Checks the listing as a whole: duplicates (ignoring case), file/folder conflicts, then drops a shared top
/// folder. Entries stay in archive order, one per listed entry, so the tar second pass can match them up.
fn finish_listing(mut entries: Vec<Entry>) -> Result<Vec<Entry>, ArchiveError> {
    let mut seen: BTreeMap<String, bool> = BTreeMap::new();
    for entry in &mut entries {
        if entry.parts.is_empty() {
            if entry.kind != Kind::Dir {
                return Err(ArchiveError::UnsafeName(entry.name.clone()));
            }
            entry.skip = true;
            continue;
        }
        let lower: Vec<String> = entry.parts.iter().map(|part| part.to_lowercase()).collect();
        for depth in 1..lower.len() {
            let key = lower[..depth].join("/");
            if seen.insert(key, true) == Some(false) {
                return Err(ArchiveError::Duplicate(entry.name.clone()));
            }
        }
        let is_dir = entry.kind == Kind::Dir;
        match seen.insert(lower.join("/"), is_dir) {
            None => {}
            Some(true) if is_dir => {}
            Some(_) => return Err(ArchiveError::Duplicate(entry.name.clone())),
        }
    }
    let live = || entries.iter().filter(|entry| !entry.skip);
    let tops: BTreeSet<&str> = live().map(|entry| entry.parts[0].as_str()).collect();
    let shared_top = tops.len() == 1 && live().all(|entry| entry.parts.len() > 1 || entry.kind == Kind::Dir);
    if shared_top {
        for entry in entries.iter_mut().filter(|entry| !entry.skip) {
            entry.parts.remove(0);
            entry.skip = entry.parts.is_empty();
        }
    }
    Ok(entries)
}

/// Unpacks `archive` (of `kind`) into the new folder `dest`, which must not exist yet. Its parent must exist.
///
/// # Errors
/// [`ArchiveError`]: every refusal happens before anything is written; a write or check failure in the second
/// pass removes the scratch folder.
pub fn unpack(kind: ArchiveKind, archive: &Path, dest: &Path) -> Result<(), ArchiveError> {
    let listing = match kind {
        ArchiveKind::TarGz => list_tar(archive)?,
        ArchiveKind::Zip => list_zip(archive)?,
    };
    let entries = finish_listing(listing)?;

    let mut scratch: OsString = dest.as_os_str().to_owned();
    scratch.push(".unpacking");
    let scratch = PathBuf::from(scratch);
    if fs::symlink_metadata(dest).is_ok() || fs::symlink_metadata(&scratch).is_ok() {
        return Err(ArchiveError::Exists);
    }
    fs::create_dir(&scratch).map_err(|err| match err.kind() {
        io::ErrorKind::AlreadyExists => ArchiveError::Exists,
        _ => ArchiveError::Create(err.to_string()),
    })?;
    let written = match kind {
        ArchiveKind::TarGz => write_tar(archive, &entries, &scratch),
        ArchiveKind::Zip => write_zip(archive, &entries, &scratch),
    };
    let result = written
        .and_then(|()| fs::rename(&scratch, dest).map_err(|err| ArchiveError::Finish(err.to_string())));
    if result.is_err() {
        let _ = fs::remove_dir_all(&scratch);
    }
    result
}

fn open(archive: &Path) -> Result<BufReader<File>, ArchiveError> {
    regia_core::regular_file::open(archive)
        .map(BufReader::new)
        .map_err(|err| ArchiveError::Read(err.to_string()))
}

/// A decoding error in compressed or tar data means a damaged archive; anything else is a read failure.
fn read_error(err: &io::Error) -> ArchiveError {
    match err.kind() {
        io::ErrorKind::FileTooLarge => ArchiveError::TooLarge,
        io::ErrorKind::InvalidData
        | io::ErrorKind::InvalidInput
        | io::ErrorKind::UnexpectedEof
        | io::ErrorKind::Other => ArchiveError::Damaged("archive data"),
        _ => ArchiveError::Read(err.to_string()),
    }
}

fn add_size(total: &mut u64, size: u64) -> Result<(), ArchiveError> {
    *total = total
        .checked_add(size)
        .filter(|total| *total <= MAX_UNPACKED)
        .ok_or(ArchiveError::TooLarge)?;
    Ok(())
}

/// Bytes a tar may hold outside file data: 1 MiB, and 4 KiB more for each entry. An entry's header takes 512 bytes,
/// or 1.5 KiB with a long name or a pax header.
const MAX_TAR_HEADERS: u64 = 1024 * 1024;
const MAX_TAR_ENTRY_HEADERS: u64 = 4 * 1024;

/// How many more bytes of a tar may be read, shared between the reader and the loop over the entries.
///
/// The `tar` crate reads extension headers into memory and skips data by decompressing it, both before it returns
/// the entry, so a size can only be refused in time by the reader below it.
#[derive(Clone)]
struct TarBudget(std::rc::Rc<TarLeft>);

struct TarLeft {
    /// Data of the file entry last allowed.
    data: std::cell::Cell<u64>,
    /// Everything else: headers, extension headers and the end blocks.
    headers: std::cell::Cell<u64>,
}

impl TarBudget {
    fn new() -> Self {
        Self(std::rc::Rc::new(TarLeft {
            data: std::cell::Cell::new(0),
            headers: std::cell::Cell::new(MAX_TAR_HEADERS),
        }))
    }

    /// Lets the reader pass `entry`: its data (none for a folder) and the headers of the next one. The data of the
    /// entry before it has been read or skipped by now.
    fn allow(&self, entry: Option<&Entry>) {
        let size = match entry.map(|entry| entry.kind) {
            Some(Kind::File { size, .. }) => size,
            _ => 0,
        };
        self.0.data.set(size.div_ceil(512).saturating_mul(512));
        self.0
            .headers
            .set(self.0.headers.get().saturating_add(MAX_TAR_ENTRY_HEADERS));
    }

    fn take(&self, bytes: u64) -> io::Result<()> {
        let from_data = bytes.min(self.0.data.get());
        self.0.data.set(self.0.data.get() - from_data);
        let left = self.0.headers.get().checked_sub(bytes - from_data);
        self.0.headers.set(left.unwrap_or(0));
        left.map(|_| ())
            .ok_or_else(|| io::Error::new(io::ErrorKind::FileTooLarge, "tar headers over the limit"))
    }
}

/// A reader that fails with `FileTooLarge` once it has passed more than its [`TarBudget`].
struct Budgeted<R> {
    inner: R,
    budget: TarBudget,
}

impl<R: Read> Read for Budgeted<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.budget.take(n as u64)?;
        Ok(n)
    }
}

type TarGz = tar::Archive<Budgeted<flate2::read::GzDecoder<BufReader<File>>>>;

fn tar_archive(archive: &Path) -> Result<(TarGz, TarBudget), ArchiveError> {
    let budget = TarBudget::new();
    let inner = flate2::read::GzDecoder::new(open(archive)?);
    let reader = Budgeted {
        inner,
        budget: budget.clone(),
    };
    Ok((tar::Archive::new(reader), budget))
}

/// What a tar entry is, or `None` for a pax global header (metadata only).
fn tar_entry<R: Read>(entry: &tar::Entry<'_, R>) -> Result<Option<Entry>, ArchiveError> {
    let name = std::str::from_utf8(&entry.path_bytes())
        .map_err(|_| ArchiveError::UnreadableName)?
        .to_owned();
    let header = entry.header();
    let kind = match header.entry_type() {
        tar::EntryType::Regular | tar::EntryType::Continuous => {
            let mode = header.mode().map_err(|err| read_error(&err))?;
            Kind::File {
                size: entry.size(),
                exec: mode & 0o111 != 0,
            }
        }
        // A folder has no data. Bytes behind one would count towards no limit.
        tar::EntryType::Directory if entry.size() != 0 => {
            return Err(ArchiveError::Damaged("a folder with data"));
        }
        tar::EntryType::Directory => Kind::Dir,
        tar::EntryType::XGlobalHeader => return Ok(None),
        _ => return Err(ArchiveError::Link(name)),
    };
    let parts = check_name(&name)?;
    Ok(Some(Entry {
        name,
        parts,
        kind,
        zip: None,
        skip: false,
    }))
}

fn list_tar(archive: &Path) -> Result<Vec<Entry>, ArchiveError> {
    let (mut tar, budget) = tar_archive(archive)?;
    let mut entries = Vec::new();
    let mut total = 0u64;
    let mut count = 0usize;
    for entry in tar.entries().map_err(|err| read_error(&err))? {
        let entry = entry.map_err(|err| read_error(&err))?;
        count += 1;
        if count > MAX_ENTRIES {
            return Err(ArchiveError::TooManyEntries);
        }
        let listed = tar_entry(&entry)?;
        budget.allow(listed.as_ref());
        if let Some(listed) = listed {
            if let Kind::File { size, .. } = listed.kind {
                add_size(&mut total, size)?;
            }
            entries.push(listed);
        }
    }
    Ok(entries)
}

/// Copies exactly `size` bytes from `reader` into a new file at `path`, returning the CRC-32 of what was copied.
fn copy_exact(reader: impl Read, size: u64, path: &Path, name: &str) -> Result<u32, ArchiveError> {
    let mut out = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|err| ArchiveError::Write(err.to_string()))?;
    let mut reader = reader.take(size.saturating_add(1));
    let mut crc = Crc32::new();
    let mut copied = 0u64;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => {
                return Err(match read_error(&err) {
                    ArchiveError::Damaged(_) => ArchiveError::EntryDamaged(name.to_owned()),
                    other => other,
                });
            }
        };
        copied += n as u64;
        if copied > size {
            return Err(ArchiveError::EntryDamaged(name.to_owned()));
        }
        crc.update(&buf[..n]);
        out.write_all(&buf[..n])
            .map_err(|err| ArchiveError::Write(err.to_string()))?;
    }
    if copied != size {
        return Err(ArchiveError::EntryDamaged(name.to_owned()));
    }
    out.flush().map_err(|err| ArchiveError::Write(err.to_string()))?;
    Ok(crc.finish())
}

fn target(scratch: &Path, parts: &[String]) -> PathBuf {
    let mut path = scratch.to_path_buf();
    path.extend(parts);
    path
}

/// Creates the folder for `entry` or its parent folder.
fn make_dirs(scratch: &Path, entry: &Entry) -> Result<PathBuf, ArchiveError> {
    let path = target(scratch, &entry.parts);
    let dir = if entry.kind == Kind::Dir {
        path.as_path()
    } else {
        path.parent().unwrap_or(scratch)
    };
    fs::create_dir_all(dir).map_err(|err| ArchiveError::Write(err.to_string()))?;
    Ok(path)
}

fn write_file(reader: impl Read, entry: &Entry, path: &Path) -> Result<u32, ArchiveError> {
    let Kind::File { size, exec } = entry.kind else {
        return Ok(0);
    };
    let crc = copy_exact(reader, size, path, &entry.name)?;
    crate::platform::set_exec(path, exec).map_err(|err| ArchiveError::Write(err.to_string()))?;
    Ok(crc)
}

fn write_tar(archive: &Path, entries: &[Entry], scratch: &Path) -> Result<(), ArchiveError> {
    let (mut tar, budget) = tar_archive(archive)?;
    let changed = || ArchiveError::Damaged("tar changed between passes");
    let mut listed = entries.iter();
    for entry in tar.entries().map_err(|err| read_error(&err))? {
        let entry = entry.map_err(|err| read_error(&err))?;
        let now = tar_entry(&entry)?;
        budget.allow(now.as_ref());
        let Some(now) = now else {
            continue;
        };
        let want = listed.next().ok_or_else(changed)?;
        if want.name != now.name || want.kind != now.kind {
            return Err(changed());
        }
        if want.skip {
            continue;
        }
        let path = make_dirs(scratch, want)?;
        write_file(entry, want, &path)?;
    }
    if listed.next().is_some() {
        return Err(ArchiveError::Damaged("tar changed between passes"));
    }
    Ok(())
}

fn u16_at(bytes: &[u8], at: usize) -> Option<u16> {
    bytes.get(at..at + 2).map(|b| u16::from_le_bytes([b[0], b[1]]))
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    bytes
        .get(at..at + 4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

const EOCD_SIG: u32 = 0x0605_4b50;
const CEN_SIG: u32 = 0x0201_4b50;
const LOC_SIG: u32 = 0x0403_4b50;
const EOCD_LEN: usize = 22;
const CEN_LEN: usize = 46;
const LOC_LEN: usize = 30;

fn read_at(file: &mut BufReader<File>, at: u64, buf: &mut [u8]) -> Result<(), ArchiveError> {
    file.seek(SeekFrom::Start(at))
        .map_err(|err| ArchiveError::Read(err.to_string()))?;
    file.read_exact(buf).map_err(|err| read_error(&err))
}

/// Unix file-type bits of a zip entry's external attributes, when it was made on Unix.
fn zip_unix_mode(made_by: u16, external: u32) -> Option<u32> {
    (made_by >> 8 == 3)
        .then_some(external >> 16)
        .filter(|mode| *mode != 0)
}

/// Zips made on Windows carry no exec bit: treat `.exe` files and files in a `bin` folder as programs.
fn zip_exec_guess(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".exe") || lower.starts_with("bin/") || lower.contains("/bin/")
}

fn list_zip(archive: &Path) -> Result<Vec<Entry>, ArchiveError> {
    let mut file = open(archive)?;
    let len = file
        .seek(SeekFrom::End(0))
        .map_err(|err| ArchiveError::Read(err.to_string()))?;
    if len < EOCD_LEN as u64 {
        return Err(ArchiveError::Damaged("shorter than an end record"));
    }
    let tail_len = len.min(EOCD_LEN as u64 + u64::from(u16::MAX));
    let tail_start = len - tail_len;
    let mut tail = vec![0u8; usize::try_from(tail_len).map_err(|_| ArchiveError::Zip64)?];
    read_at(&mut file, tail_start, &mut tail)?;
    let eocd = (0..=tail.len() - EOCD_LEN)
        .rev()
        .find(|at| u32_at(&tail, *at) == Some(EOCD_SIG))
        .ok_or(ArchiveError::Damaged("no end record"))?;
    let end = &tail[eocd..];
    let field16 = |at| u16_at(end, at).ok_or(ArchiveError::Damaged("end record"));
    let field32 = |at| u32_at(end, at).ok_or(ArchiveError::Damaged("end record"));
    let (disk, cen_disk, on_disk, count) = (field16(4)?, field16(6)?, field16(8)?, field16(10)?);
    let (cen_size, cen_off) = (field32(12)?, field32(16)?);
    if count == u16::MAX || cen_size == u32::MAX || cen_off == u32::MAX {
        return Err(ArchiveError::Zip64);
    }
    if disk != 0 || cen_disk != 0 {
        return Err(ArchiveError::Unsupported("multi-disk zip"));
    }
    if on_disk != count {
        return Err(ArchiveError::Damaged("entry counts disagree"));
    }
    if usize::from(count) > MAX_ENTRIES {
        return Err(ArchiveError::TooManyEntries);
    }
    let eocd_at = tail_start + eocd as u64;
    let (cen_off, cen_size) = (u64::from(cen_off), u64::from(cen_size));
    if cen_off + cen_size > eocd_at {
        return Err(ArchiveError::Damaged("central directory out of range"));
    }
    if cen_size > MAX_CENTRAL_DIRECTORY {
        return Err(ArchiveError::Unsupported("central directory too large"));
    }
    let mut cen = vec![0u8; usize::try_from(cen_size).map_err(|_| ArchiveError::Zip64)?];
    read_at(&mut file, cen_off, &mut cen)?;

    let mut entries = Vec::with_capacity(usize::from(count));
    let mut ranges = Vec::with_capacity(usize::from(count));
    let mut total = 0u64;
    let mut at = 0usize;
    for _ in 0..count {
        let header = cen
            .get(at..at + CEN_LEN)
            .ok_or(ArchiveError::Damaged("central directory"))?;
        let f16 = |off| u16_at(header, off).unwrap_or(0);
        let f32 = |off| u32_at(header, off).unwrap_or(0);
        if f32(0) != CEN_SIG {
            return Err(ArchiveError::Damaged("central directory"));
        }
        let (made_by, flags, method) = (f16(4), f16(8), f16(10));
        let (crc, compressed, size) = (f32(16), f32(20), f32(24));
        let (name_len, extra_len, comment_len) =
            (usize::from(f16(28)), usize::from(f16(30)), usize::from(f16(32)));
        let (external, local) = (f32(38), f32(42));
        let name_bytes = cen
            .get(at + CEN_LEN..at + CEN_LEN + name_len)
            .ok_or(ArchiveError::Damaged("central directory"))?;
        let name = std::str::from_utf8(name_bytes)
            .map_err(|_| ArchiveError::UnreadableName)?
            .to_owned();
        at += CEN_LEN + name_len + extra_len + comment_len;

        if compressed == u32::MAX || size == u32::MAX || local == u32::MAX {
            return Err(ArchiveError::Zip64);
        }
        if flags & 1 != 0 {
            return Err(ArchiveError::Encrypted);
        }
        let mode = zip_unix_mode(made_by, external);
        let file_type = mode.map(|mode| mode & 0o170_000);
        let is_dir = name.ends_with('/') || file_type == Some(0o040_000);
        if !matches!(file_type, None | Some(0o040_000 | 0o100_000)) {
            return Err(ArchiveError::Link(name));
        }
        let parts = check_name(&name)?;
        let deflated = match method {
            0 => false,
            8 => true,
            _ => return Err(ArchiveError::Unsupported("compression method")),
        };
        let (size, compressed) = (u64::from(size), u64::from(compressed));
        let kind = if is_dir {
            if size != 0 {
                return Err(ArchiveError::Damaged("folder with data"));
            }
            Kind::Dir
        } else {
            add_size(&mut total, size)?;
            let exec = match mode {
                Some(mode) => mode & 0o111 != 0,
                None => zip_exec_guess(&name),
            };
            Kind::File { size, exec }
        };
        if !deflated && compressed != size {
            return Err(ArchiveError::Damaged("stored sizes disagree"));
        }

        let mut loc = [0u8; LOC_LEN];
        let local = u64::from(local);
        read_at(&mut file, local, &mut loc)?;
        if u32_at(&loc, 0) != Some(LOC_SIG) {
            return Err(ArchiveError::Damaged("local header"));
        }
        let loc_name_len = usize::from(u16_at(&loc, 26).unwrap_or(0));
        let loc_extra_len = u64::from(u16_at(&loc, 28).unwrap_or(0));
        if loc_name_len != name_len {
            return Err(ArchiveError::Damaged("local name"));
        }
        let mut loc_name = vec![0u8; loc_name_len];
        read_at(&mut file, local + LOC_LEN as u64, &mut loc_name)?;
        if loc_name != name_bytes {
            return Err(ArchiveError::Damaged("local name"));
        }
        let start = local + LOC_LEN as u64 + loc_name_len as u64 + loc_extra_len;
        if start + compressed > cen_off {
            return Err(ArchiveError::Damaged("entry data out of range"));
        }
        ranges.push((local, start + compressed));
        entries.push(Entry {
            name,
            parts,
            kind,
            zip: Some(ZipData {
                start,
                compressed,
                deflated,
                crc,
            }),
            skip: false,
        });
    }
    // Entries whose data overlap would let a small archive declare the same bytes many times.
    ranges.sort_unstable();
    if ranges.windows(2).any(|pair| pair[1].0 < pair[0].1) {
        return Err(ArchiveError::Damaged("entries overlap"));
    }
    Ok(entries)
}

fn write_zip(archive: &Path, entries: &[Entry], scratch: &Path) -> Result<(), ArchiveError> {
    let mut file = open(archive)?;
    for entry in entries.iter().filter(|entry| !entry.skip) {
        let path = make_dirs(scratch, entry)?;
        let (Kind::File { .. }, Some(data)) = (entry.kind, entry.zip) else {
            continue;
        };
        file.seek(SeekFrom::Start(data.start))
            .map_err(|err| ArchiveError::Read(err.to_string()))?;
        let raw = (&mut file).take(data.compressed);
        let crc = if data.deflated {
            write_file(flate2::read::DeflateDecoder::new(raw), entry, &path)?
        } else {
            write_file(raw, entry, &path)?
        };
        if crc != data.crc {
            return Err(ArchiveError::EntryDamaged(entry.name.clone()));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// A temporary folder removed on drop.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(label: &str) -> Self {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("regia-update-{label}-{}-{n}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap_or_else(|err| panic!("{err}"));
            Self(dir)
        }

        fn write(&self, name: &str, bytes: &[u8]) -> PathBuf {
            let path = self.0.join(name);
            fs::write(&path, bytes).unwrap_or_else(|err| panic!("{err}"));
            path
        }

        /// Names in the folder other than the archive files.
        fn others(&self) -> Vec<String> {
            let mut names: Vec<String> = fs::read_dir(&self.0)
                .unwrap_or_else(|err| panic!("{err}"))
                .filter_map(Result::ok)
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .filter(|name| !name.starts_with("archive"))
                .collect();
            names.sort();
            names
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// A tar header with the name written as raw bytes, so names the tar builder refuses can be tested.
    fn tar_header(name: &str, kind: tar::EntryType, size: u64, mode: u32) -> tar::Header {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(kind);
        header.set_size(size);
        header.set_mode(mode);
        header.set_mtime(0);
        let bytes = name.as_bytes();
        header.as_old_mut().name[..bytes.len()].copy_from_slice(bytes);
        header.set_cksum();
        header
    }

    /// `(name, data, mode)`: `None` data is a folder.
    fn tar_gz(entries: &[(&str, Option<&[u8]>, u32)]) -> Vec<u8> {
        let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let mut builder = tar::Builder::new(gz);
        for (name, data, mode) in entries {
            let (kind, bytes) = match data {
                Some(bytes) => (tar::EntryType::Regular, *bytes),
                None => (tar::EntryType::Directory, &[][..]),
            };
            let header = tar_header(name, kind, bytes.len() as u64, *mode);
            builder
                .append(&header, bytes)
                .unwrap_or_else(|err| panic!("{err}"));
        }
        let gz = builder.into_inner().unwrap_or_else(|err| panic!("{err}"));
        gz.finish().unwrap_or_else(|err| panic!("{err}"))
    }

    struct ZipIn<'a> {
        name: &'a str,
        data: &'a [u8],
        deflate: bool,
        unix_mode: Option<u32>,
    }

    fn zin<'a>(name: &'a str, data: &'a [u8], deflate: bool) -> ZipIn<'a> {
        ZipIn {
            name,
            data,
            deflate,
            unix_mode: None,
        }
    }

    fn zip(entries: &[ZipIn<'_>]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut cen = Vec::new();
        for entry in entries {
            let stored = if entry.deflate {
                let mut enc = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
                enc.write_all(entry.data).unwrap_or_else(|err| panic!("{err}"));
                enc.finish().unwrap_or_else(|err| panic!("{err}"))
            } else {
                entry.data.to_vec()
            };
            let method: u16 = if entry.deflate { 8 } else { 0 };
            let crc = crate::crc32::checksum(entry.data);
            let local = out.len() as u32;
            let name = entry.name.as_bytes();
            out.extend_from_slice(&LOC_SIG.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&method.to_le_bytes());
            out.extend_from_slice(&[0; 4]);
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&(stored.len() as u32).to_le_bytes());
            out.extend_from_slice(&(entry.data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name);
            out.extend_from_slice(&stored);

            let (made_by, external) = match entry.unix_mode {
                Some(mode) => (0x0314u16, mode << 16),
                None => (20u16, 0u32),
            };
            cen.extend_from_slice(&CEN_SIG.to_le_bytes());
            cen.extend_from_slice(&made_by.to_le_bytes());
            cen.extend_from_slice(&20u16.to_le_bytes());
            cen.extend_from_slice(&0u16.to_le_bytes());
            cen.extend_from_slice(&method.to_le_bytes());
            cen.extend_from_slice(&[0; 4]);
            cen.extend_from_slice(&crc.to_le_bytes());
            cen.extend_from_slice(&(stored.len() as u32).to_le_bytes());
            cen.extend_from_slice(&(entry.data.len() as u32).to_le_bytes());
            cen.extend_from_slice(&(name.len() as u16).to_le_bytes());
            cen.extend_from_slice(&[0; 8]);
            cen.extend_from_slice(&external.to_le_bytes());
            cen.extend_from_slice(&local.to_le_bytes());
            cen.extend_from_slice(name);
        }
        let cen_off = out.len() as u32;
        out.extend_from_slice(&cen);
        out.extend_from_slice(&EOCD_SIG.to_le_bytes());
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(cen.len() as u32).to_le_bytes());
        out.extend_from_slice(&cen_off.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    /// Byte offset of the `index`th central-directory header.
    fn cen_at(bytes: &[u8], index: usize) -> usize {
        let eocd = bytes.len() - EOCD_LEN;
        let mut at = u32_at(bytes, eocd + 16).unwrap_or(0) as usize;
        for _ in 0..index {
            let len = |off| usize::from(u16_at(bytes, at + off).unwrap_or(0));
            at += CEN_LEN + len(28) + len(30) + len(32);
        }
        at
    }

    fn patch32(bytes: &mut [u8], at: usize, value: u32) {
        bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn unpack_bytes(scratch: &Scratch, kind: ArchiveKind, bytes: &[u8]) -> Result<PathBuf, ArchiveError> {
        let name = match kind {
            ArchiveKind::TarGz => "archive.tar.gz",
            ArchiveKind::Zip => "archive.zip",
        };
        let archive = scratch.write(name, bytes);
        let dest = scratch.0.join("game");
        unpack(kind, &archive, &dest).map(|()| dest)
    }

    fn refused(kind: ArchiveKind, bytes: &[u8]) -> ArchiveError {
        let scratch = Scratch::new("refused");
        let Err(err) = unpack_bytes(&scratch, kind, bytes) else {
            panic!("the archive was accepted");
        };
        assert_eq!(
            scratch.others(),
            Vec::<String>::new(),
            "a refused archive leaves nothing behind ({err:?})"
        );
        err
    }

    #[test]
    fn rejected_archives_explain_the_problem_and_the_next_step() {
        let mut damaged = zip(&[zin("a", b"hello world", false)]);
        damaged[LOC_LEN + 1 + 2] ^= 0xff;
        let mut encrypted = zip(&[zin("a", b"x", false)]);
        let at = cen_at(&encrypted, 0);
        encrypted[at + 8] = 1;
        let mut method = zip(&[zin("a", b"x", false)]);
        let at = cen_at(&method, 0);
        method[at + 10] = 99;
        let mut large = zip(&[zin("a", b"x", false)]);
        let eocd = large.len() - EOCD_LEN;
        large[eocd + 8..eocd + 12].copy_from_slice(&[0xff; 4]);
        let cases: [(&[u8], &str); 7] = [
            (
                b"not an archive at all, just some bytes",
                "the update archive is damaged or incomplete; download a fresh release",
            ),
            (
                &zip(&[zin("../escape", b"x", false)]),
                "the update archive has an unsafe file name; report it and download a fresh release",
            ),
            (
                &zip(&[zin("a", b"x", false), zin("a", b"y", false)]),
                "the update archive names a file twice; report it and download a fresh release",
            ),
            (
                &encrypted,
                "the update archive is password-protected; report it and download a fresh release",
            ),
            (
                &method,
                "this launcher cannot unpack this update archive; download and install a fresh release",
            ),
            (
                &large,
                "this launcher cannot open this large update archive; download and install a fresh release",
            ),
            (
                &damaged,
                "a file in the update archive is damaged; download a fresh release",
            ),
        ];
        for (bytes, want) in cases {
            let scratch = Scratch::new("explain");
            let err = unpack_bytes(&scratch, ArchiveKind::Zip, bytes)
                .err()
                .unwrap_or_else(|| panic!("accepted: {want}"));
            assert_eq!(err.to_string(), want, "{err:?}");
            assert!(!scratch.0.join("game").exists() && !scratch.0.join("game.unpacking").exists());
        }

        let scratch = Scratch::new("exists");
        fs::create_dir(scratch.0.join("game")).unwrap_or_else(|err| panic!("{err}"));
        let err = unpack_bytes(&scratch, ArchiveKind::Zip, &zip(&[zin("a", b"x", false)]))
            .err()
            .unwrap_or_else(|| panic!("unpacked over an existing folder"));
        assert_eq!(
            err.to_string(),
            "the temporary update folder already exists; close other launchers and start again"
        );
    }

    #[test]
    fn a_tarball_unpacks_without_its_top_folder_and_keeps_the_exec_bit() {
        let scratch = Scratch::new("tar");
        let bytes = tar_gz(&[
            ("partner-game-v1-linux/", None, 0o755),
            ("partner-game-v1-linux/bin/", None, 0o755),
            (
                "partner-game-v1-linux/bin/partner-game",
                Some(b"#!/bin/sh\n"),
                0o755,
            ),
            ("partner-game-v1-linux/data/readme.txt", Some(b"hello"), 0o644),
            ("partner-game-v1-linux/empty/", None, 0o755),
        ]);
        let dest = unpack_bytes(&scratch, ArchiveKind::TarGz, &bytes).unwrap_or_else(|err| panic!("{err:?}"));
        assert_eq!(
            fs::read(dest.join("bin/partner-game")).unwrap_or_default(),
            b"#!/bin/sh\n"
        );
        assert_eq!(
            fs::read(dest.join("data/readme.txt")).unwrap_or_default(),
            b"hello"
        );
        assert!(dest.join("empty").is_dir());
        assert!(!scratch.0.join("game.unpacking").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |path: &Path| {
                fs::metadata(path)
                    .map(|meta| meta.permissions().mode())
                    .unwrap_or(0)
            };
            assert_eq!(mode(&dest.join("bin/partner-game")) & 0o111, 0o111);
            assert_eq!(mode(&dest.join("data/readme.txt")) & 0o111, 0);
        }
    }

    #[test]
    fn unsafe_tar_entries_are_refused() {
        let escape = tar_gz(&[("top/", None, 0o755), ("top/../../evil", Some(b"x"), 0o644)]);
        assert!(matches!(
            refused(ArchiveKind::TarGz, &escape),
            ArchiveError::UnsafeName(_)
        ));

        let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let mut builder = tar::Builder::new(gz);
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_size(0);
        builder
            .append_link(&mut header, "top/link", "/etc/passwd")
            .unwrap_or_else(|err| panic!("{err}"));
        let link = builder
            .into_inner()
            .and_then(flate2::write::GzEncoder::finish)
            .unwrap_or_else(|err| panic!("{err}"));
        let err = refused(ArchiveKind::TarGz, &link);
        assert!(err.to_string().contains("link"), "{err}");

        let err = refused(ArchiveKind::TarGz, b"this is not gzip");
        assert!(matches!(err, ArchiveError::Damaged(_)), "{err:?}");
    }

    /// A tarball of raw (type, name, data) members, with whatever sizes the data has.
    fn tar_gz_of(members: &[(tar::EntryType, &str, &[u8])]) -> Vec<u8> {
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        for (kind, name, data) in members {
            let header = tar_header(name, *kind, data.len() as u64, 0o755);
            gz.write_all(header.as_bytes())
                .unwrap_or_else(|err| panic!("{err}"));
            gz.write_all(data).unwrap_or_else(|err| panic!("{err}"));
            gz.write_all(&vec![0u8; data.len().next_multiple_of(512) - data.len()])
                .unwrap_or_else(|err| panic!("{err}"));
        }
        gz.write_all(&[0u8; 1024]).unwrap_or_else(|err| panic!("{err}"));
        gz.finish().unwrap_or_else(|err| panic!("{err}"))
    }

    /// The unpacked limit counts file sizes; bytes no file owns are limited too, before they are decompressed or
    /// read into memory.
    #[test]
    fn tar_bytes_outside_files_are_limited() {
        let data = vec![0u8; 1024];
        assert!(matches!(
            refused(
                ArchiveKind::TarGz,
                &tar_gz_of(&[
                    (tar::EntryType::Directory, "game", &data),
                    (tar::EntryType::Regular, "game/a", b"a"),
                ])
            ),
            ArchiveError::Damaged(_)
        ));
        let long = vec![b'n'; 3 * 1024 * 1024];
        for kind in [
            tar::EntryType::XGlobalHeader,
            tar::EntryType::XHeader,
            tar::EntryType::GNULongName,
            tar::EntryType::GNULongLink,
        ] {
            let bytes = tar_gz_of(&[(kind, "header", &long), (tar::EntryType::Regular, "a", b"a")]);
            let err = refused(ArchiveKind::TarGz, &bytes);
            assert!(matches!(err, ArchiveError::TooLarge), "{kind:?}: {err:?}");
        }
        // Ordinary global and long-name headers stay fine.
        let scratch = Scratch::new("headers");
        let name = format!("game/{}/a", "n".repeat(200));
        let bytes = tar_gz_of(&[
            (tar::EntryType::XGlobalHeader, "pax", b"19 comment=release\n"),
            (tar::EntryType::GNULongName, "long", name.as_bytes()),
            (tar::EntryType::Regular, "short", &data),
            (tar::EntryType::Regular, "game/b", b"b"),
        ]);
        let dest = unpack_bytes(&scratch, ArchiveKind::TarGz, &bytes).unwrap_or_else(|err| panic!("{err:?}"));
        assert_eq!(fs::read(dest.join("n".repeat(200)).join("a")).ok(), Some(data));
        assert_eq!(fs::read(dest.join("b")).ok().as_deref(), Some(b"b".as_slice()));
    }

    #[test]
    fn a_zip_unpacks_stored_and_deflated_and_checks_crc() {
        let scratch = Scratch::new("zip");
        let big = b"partner game data ".repeat(500);
        let bytes = zip(&[
            zin("partner-game-v1-windows/", b"", false),
            zin("partner-game-v1-windows/partner-game.exe", b"MZ program", false),
            zin("partner-game-v1-windows/data/big.bin", &big, true),
        ]);
        let dest = unpack_bytes(&scratch, ArchiveKind::Zip, &bytes).unwrap_or_else(|err| panic!("{err:?}"));
        assert_eq!(
            fs::read(dest.join("partner-game.exe")).unwrap_or_default(),
            b"MZ program"
        );
        assert_eq!(fs::read(dest.join("data/big.bin")).unwrap_or_default(), big);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |path: &Path| {
                fs::metadata(path)
                    .map(|meta| meta.permissions().mode())
                    .unwrap_or(0)
            };
            assert_eq!(
                mode(&dest.join("partner-game.exe")) & 0o111,
                0o111,
                ".exe files are programs"
            );
            assert_eq!(mode(&dest.join("data/big.bin")) & 0o111, 0);
        }

        let mut bad_crc = zip(&[zin("a.bin", &big, true)]);
        let at = cen_at(&bad_crc, 0);
        bad_crc[at + 16] ^= 1;
        assert!(matches!(
            refused(ArchiveKind::Zip, &bad_crc),
            ArchiveError::EntryDamaged(_)
        ));
        for name in ["..\\evil.exe", "C:/evil.exe", "/abs"] {
            let err = refused(ArchiveKind::Zip, &zip(&[zin(name, b"x", false)]));
            assert!(matches!(err, ArchiveError::UnsafeName(_)), "{name}: {err:?}");
        }
        let mut link = zip(&[ZipIn {
            name: "link",
            data: b"/etc/passwd",
            deflate: false,
            unix_mode: Some(0o120_777),
        }]);
        assert!(matches!(refused(ArchiveKind::Zip, &link), ArchiveError::Link(_)));
        let at = cen_at(&link, 0);
        patch32(&mut link, at + 38, 0o100_755 << 16);
        let dest = unpack_bytes(&Scratch::new("zip-mode"), ArchiveKind::Zip, &link);
        assert!(dest.is_ok(), "a regular unix file unpacks: {dest:?}");
    }

    #[test]
    fn windows_unsafe_names_are_refused_on_every_host_before_anything_is_written() {
        for name in ["CON.txt", "a/b./c", "x:stream", "../e"] {
            let err = refused(
                ArchiveKind::Zip,
                &zip(&[zin("ok.txt", b"fine", false), zin(name, b"x", false)]),
            );
            assert!(matches!(err, ArchiveError::UnsafeName(_)), "zip {name}: {err:?}");
            let err = refused(
                ArchiveKind::TarGz,
                &tar_gz(&[("ok.txt", Some(b"fine"), 0o644), (name, Some(b"x"), 0o644)]),
            );
            assert!(matches!(err, ArchiveError::UnsafeName(_)), "tar {name}: {err:?}");
        }
    }

    #[test]
    fn name_rules() {
        assert_eq!(
            check_name("./a//b/./c.txt"),
            Ok(vec!["a".to_owned(), "b".to_owned(), "c.txt".to_owned()])
        );
        assert_eq!(check_name("./"), Ok(Vec::new()));
        assert!(
            check_name("CONSOLE.txt").is_ok() && check_name("com10").is_ok() && check_name("lpt").is_ok()
        );
        assert!(check_name("a/..b/c").is_ok() && check_name("nul-ish").is_ok());
        let refused = [
            "con",
            "Con.tar.gz",
            "dir/PRN",
            "aux.",
            "NUL .txt",
            "com0",
            "COM9.log",
            "lpt1",
            "LPT¹",
            "com³.x",
            "CONIN$",
            "conout$.txt",
            "a/b ",
            "trailing.",
            "x:y",
            "a\\b",
            "a<b",
            "a>b",
            "a\"b",
            "a|b",
            "a?b",
            "a*b",
            "a\0b",
            "a\u{1}b",
            "a\u{7f}b",
            "/abs",
            "..",
            "a/../b",
        ];
        for name in refused {
            assert!(
                matches!(check_name(name), Err(ArchiveError::UnsafeName(_))),
                "{name:?} was accepted"
            );
        }
        assert!(check_name(&"a".repeat(255)).is_ok());
        assert!(check_name(&"a".repeat(256)).is_err());
    }

    #[test]
    fn names_that_differ_only_in_case_or_clash_with_a_folder_are_refused() {
        let cases: [&[ZipIn<'_>]; 3] = [
            &[zin("Readme.txt", b"a", false), zin("README.TXT", b"b", false)],
            &[zin("data", b"a", false), zin("data/inner", b"b", false)],
            &[zin("Data/inner", b"a", false), zin("data", b"b", false)],
        ];
        for entries in cases {
            assert!(matches!(
                refused(ArchiveKind::Zip, &zip(entries)),
                ArchiveError::Duplicate(_)
            ));
        }
        let tar = tar_gz(&[("top/a.txt", Some(b"a"), 0o644), ("top/A.TXT", Some(b"b"), 0o644)]);
        assert!(matches!(
            refused(ArchiveKind::TarGz, &tar),
            ArchiveError::Duplicate(_)
        ));
    }

    #[test]
    fn a_zip_whose_central_directory_lies_about_sizes_is_refused() {
        let data = b"partner game data ".repeat(100);
        let honest = zip(&[zin("a.bin", &data, true)]);
        let at = cen_at(&honest, 0);

        for lie in [data.len() as u32 - 1, data.len() as u32 + 1] {
            let mut bytes = honest.clone();
            patch32(&mut bytes, at + 24, lie);
            assert!(
                matches!(refused(ArchiveKind::Zip, &bytes), ArchiveError::EntryDamaged(_)),
                "size {lie}"
            );
        }
        let mut short = honest.clone();
        let csize = u32_at(&short, at + 20).unwrap_or(0);
        patch32(&mut short, at + 20, csize / 2);
        assert!(matches!(
            refused(ArchiveKind::Zip, &short),
            ArchiveError::EntryDamaged(_)
        ));
        let mut long = honest.clone();
        patch32(&mut long, at + 20, csize + 1_000_000);
        assert!(matches!(
            refused(ArchiveKind::Zip, &long),
            ArchiveError::Damaged(_)
        ));

        let mut stored = zip(&[zin("a.bin", b"stored data", false)]);
        let at = cen_at(&stored, 0);
        patch32(&mut stored, at + 24, 100);
        assert!(matches!(
            refused(ArchiveKind::Zip, &stored),
            ArchiveError::Damaged(_)
        ));

        let mut bomb = zip(&[
            zin("a.bin", b"x", true),
            zin("b.bin", b"x", true),
            zin("c.bin", b"x", true),
        ]);
        for index in 0..3 {
            let at = cen_at(&bomb, index);
            patch32(&mut bomb, at + 24, 0xffff_fff0);
        }
        assert_eq!(refused(ArchiveKind::Zip, &bomb), ArchiveError::TooLarge);

        let mut overlap = zip(&[zin("a.bin", b"aaaa", false), zin("b.bin", b"bbbb", false)]);
        let first = u32_at(&overlap, cen_at(&overlap, 0) + 42).unwrap_or(0);
        let at = cen_at(&overlap, 1);
        patch32(&mut overlap, at + 42, first);
        assert!(matches!(
            refused(ArchiveKind::Zip, &overlap),
            ArchiveError::Damaged(_)
        ));
    }

    #[test]
    fn an_archive_over_the_entry_budget_is_refused() {
        let names: Vec<String> = (0..=MAX_ENTRIES).map(|i| format!("d{i}/")).collect();
        let entries: Vec<ZipIn<'_>> = names.iter().map(|name| zin(name, b"", false)).collect();
        assert_eq!(
            refused(ArchiveKind::Zip, &zip(&entries)),
            ArchiveError::TooManyEntries
        );
        let tar_entries: Vec<(&str, Option<&[u8]>, u32)> =
            names.iter().map(|name| (name.as_str(), None, 0o755)).collect();
        assert_eq!(
            refused(ArchiveKind::TarGz, &tar_gz(&tar_entries)),
            ArchiveError::TooManyEntries
        );

        let scratch = Scratch::new("budget");
        assert!(unpack_bytes(&scratch, ArchiveKind::Zip, &zip(&entries[..MAX_ENTRIES])).is_ok());
    }

    /// xorshift64*: fixed seeds, so a failing mutation repeats.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
        }

        fn below(&mut self, n: usize) -> usize {
            (self.next() % n.max(1) as u64) as usize
        }
    }

    /// One to four byte-level edits: bit flips, header-shaped words, truncation, cut and repeated ranges.
    fn mutate(bytes: &mut Vec<u8>, rng: &mut Rng) {
        const WORDS: [u32; 7] = [0, 1, 0xffff, 0xffff_ffff, 0x7fff_ffff, LOC_SIG, CEN_SIG];
        const BYTES: [u8; 7] = [0, 0xff, b'/', b'.', b'\\', b':', b'5'];
        for _ in 0..=rng.below(4) {
            if bytes.is_empty() {
                return;
            }
            let at = rng.below(bytes.len());
            match rng.below(6) {
                0 => bytes[at] ^= 1 << rng.below(8),
                1 => bytes[at] = BYTES[rng.below(BYTES.len())],
                2 if at + 4 <= bytes.len() => {
                    let word = WORDS[rng.below(WORDS.len())];
                    bytes[at..at + 4].copy_from_slice(&word.to_le_bytes());
                }
                3 => bytes.truncate(at),
                4 => {
                    let len = rng.below((bytes.len() - at).min(512) + 1);
                    bytes.drain(at..at + len);
                }
                _ => {
                    let len = rng.below((bytes.len() - at).min(512) + 1);
                    let piece = bytes[at..at + len].to_vec();
                    let to = rng.below(bytes.len() + 1);
                    bytes.splice(to..to, piece);
                }
            }
        }
    }

    /// Whatever a mutated archive holds, unpacking never panics; a refusal leaves nothing next to the archive,
    /// and an accepted archive leaves only the destination, holding plain files and folders.
    fn check_mutation(kind: ArchiveKind, bytes: &[u8], case: usize) {
        let scratch = Scratch::new("mutated");
        match unpack_bytes(&scratch, kind, bytes) {
            Err(err) => assert_eq!(scratch.others(), Vec::<String>::new(), "case {case}: {err:?}"),
            Ok(dest) => {
                assert_eq!(scratch.others(), vec!["game".to_owned()], "case {case}");
                let mut stack = vec![dest];
                while let Some(dir) = stack.pop() {
                    for entry in fs::read_dir(&dir).unwrap_or_else(|err| panic!("{err}")) {
                        let entry = entry.unwrap_or_else(|err| panic!("{err}"));
                        let kind = entry.file_type().unwrap_or_else(|err| panic!("{err}"));
                        assert!(kind.is_dir() || kind.is_file(), "case {case}: {:?}", entry.path());
                        if kind.is_dir() {
                            stack.push(entry.path());
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn mutated_archives_never_panic_and_never_write_outside_the_destination() {
        let mut run = zin("top/bin/run", b"#!/bin/sh\necho partner\n", false);
        run.unix_mode = Some(0o100_755);
        let text = b"partner game data ".repeat(40);
        let zip_fixture = zip(&[
            zin("top/", b"", false),
            run,
            zin("top/data/a.txt", &text, true),
            zin("top/b.txt", b"stored", false),
        ]);
        let mut builder = tar::Builder::new(Vec::new());
        for (name, data, mode) in [
            ("top/", None, 0o755),
            ("top/bin/run", Some(&b"#!/bin/sh\necho partner\n"[..]), 0o755),
            ("top/data/a.txt", Some(&text[..]), 0o644),
        ] {
            let (kind, bytes) = match data {
                Some(bytes) => (tar::EntryType::Regular, bytes),
                None => (tar::EntryType::Directory, &[][..]),
            };
            builder
                .append(&tar_header(name, kind, bytes.len() as u64, mode), bytes)
                .unwrap_or_else(|err| panic!("{err}"));
        }
        let tar_fixture = builder.into_inner().unwrap_or_else(|err| panic!("{err}"));
        let gzip = |bytes: &[u8]| {
            let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            gz.write_all(bytes).unwrap_or_else(|err| panic!("{err}"));
            gz.finish().unwrap_or_else(|err| panic!("{err}"))
        };
        for (kind, bytes) in [
            (ArchiveKind::Zip, zip_fixture.clone()),
            (ArchiveKind::TarGz, gzip(&tar_fixture)),
        ] {
            let scratch = Scratch::new("fixture");
            let dest = unpack_bytes(&scratch, kind, &bytes).unwrap_or_else(|err| panic!("{kind:?}: {err:?}"));
            assert!(dest.join("bin/run").is_file() && dest.join("data/a.txt").is_file());
        }

        let mut rng = Rng(0x5550_4441_5445_5a31);
        for case in 0..1500 {
            let mut bytes = zip_fixture.clone();
            mutate(&mut bytes, &mut rng);
            check_mutation(ArchiveKind::Zip, &bytes, case);
            // The tar is mutated before compression, so the edits reach the tar headers, not the gzip check.
            let mut bytes = tar_fixture.clone();
            mutate(&mut bytes, &mut rng);
            check_mutation(ArchiveKind::TarGz, &gzip(&bytes), case);
        }
    }
}
