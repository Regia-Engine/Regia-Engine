// SPDX-License-Identifier: MPL-2.0
//! Discovery of the ICC color profiles installed on this machine (ADR-16019).
//!
//! [`installed_icc_profiles`] reads the folders each OS keeps profiles in
//! (`platform/<os>.rs` names them). A file is listed only when its own header identifies it
//! (ICC.1:2022 § 7.2): the `acsp` signature, a size field equal to the file's length, a known
//! device class, and, when the profile carries one, a profile ID equal to the MD5 of its content.
//! Nothing here applies a profile.
//!
//! The scan is blocking file IO, bounded by [`MAX_FILES`], [`MAX_ENTRIES`], [`MAX_DEPTH`] and
//! [`MAX_PROFILE_BYTES`]. Call it from a worker when a frame hitch matters.

use std::collections::HashSet;
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use serde::Serialize;

/// Folder levels read below a profile folder.
pub const MAX_DEPTH: usize = 3;
/// Profile files read in one scan.
pub const MAX_FILES: usize = 1000;
/// Folder entries looked at in one scan.
pub const MAX_ENTRIES: usize = 100_000;
/// Largest profile read. A larger file is refused unread.
pub const MAX_PROFILE_BYTES: u64 = 32 << 20;

const HEADER_BYTES: usize = 128;
/// The header, then the tag count.
const TAG_TABLE: usize = HEADER_BYTES + 4;
const MAX_NAME_CHARS: usize = 256;

/// What a profile describes: the header's profile/device class.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum IccClass {
    /// `scnr`: a scanner or camera.
    Input,
    /// `mntr`: a display.
    Display,
    /// `prtr`: a printer.
    Output,
    /// `spac`: a conversion between color spaces.
    ColorSpace,
    /// `link`: a fixed device-to-device transform.
    DeviceLink,
    /// `abst`: an effect within the connection space.
    Abstract,
    /// `nmcl`: a table of named colors.
    NamedColor,
}

impl IccClass {
    fn from_signature(sig: [u8; 4]) -> Option<Self> {
        Some(match &sig {
            b"scnr" => Self::Input,
            b"mntr" => Self::Display,
            b"prtr" => Self::Output,
            b"spac" => Self::ColorSpace,
            b"link" => Self::DeviceLink,
            b"abst" => Self::Abstract,
            b"nmcl" => Self::NamedColor,
            _ => return None,
        })
    }

    /// The class as the agent protocol spells it.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Input => "input",
            Self::Display => "display",
            Self::Output => "output",
            Self::ColorSpace => "color_space",
            Self::DeviceLink => "device_link",
            Self::Abstract => "abstract",
            Self::NamedColor => "named_color",
        }
    }
}

/// Why a file is not listed as a profile.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum IccError {
    /// Shorter than a header and a tag count.
    #[error("{actual} bytes is shorter than an ICC header")]
    TooShort {
        /// The file's length.
        actual: u64,
    },
    /// The `acsp` file signature is missing.
    #[error("the `acsp` signature is missing")]
    BadSignature,
    /// The header's size field is not the file's length: cut off, or with bytes appended.
    #[error("the header says {header} bytes, the file has {actual}")]
    SizeMismatch {
        /// The header's size field.
        header: u32,
        /// The file's length.
        actual: u64,
    },
    /// The device class is none of the seven the standard defines.
    #[error("unknown profile class {0:02x?}")]
    UnknownClass([u8; 4]),
    /// The profile carries an ID that is not the MD5 of its content.
    #[error("the profile ID does not match the content")]
    ProfileIdMismatch,
    /// Over [`MAX_PROFILE_BYTES`].
    #[error("{0} bytes is over the profile size limit")]
    TooLarge(u64),
    /// The file could not be read.
    #[error("read failed: {0}")]
    Read(io::ErrorKind),
}

impl IccError {
    /// The stable code the agent protocol reports.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::TooShort { .. } => "too_short",
            Self::BadSignature => "bad_signature",
            Self::SizeMismatch { .. } => "size_mismatch",
            Self::UnknownClass(_) => "unknown_class",
            Self::ProfileIdMismatch => "profile_id_mismatch",
            Self::TooLarge(_) => "too_large",
            Self::Read(_) => "read_failed",
        }
    }
}

/// The header fields that identify a profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IccHeader {
    /// Profile length in bytes, equal to the file's.
    pub size: u32,
    /// Major and minor version.
    pub version: [u8; 2],
    /// What the profile describes.
    pub class: IccClass,
    /// Signature of the device color space (`RGB `, `CMYK`, `GRAY`, ...).
    pub color_space: [u8; 4],
    /// Signature of the connection space (`XYZ ` or `Lab `).
    pub pcs: [u8; 4],
    /// The stored profile ID; `None` when the field is zero ("not calculated").
    pub id: Option<[u8; 16]>,
}

impl IccHeader {
    /// Reads and checks the header of a whole profile.
    ///
    /// # Errors
    /// The first check that fails, in the order length, signature, size, class. The profile ID is
    /// read, not verified; compare it with [`profile_id`].
    pub fn parse(bytes: &[u8]) -> Result<Self, IccError> {
        let actual = bytes.len() as u64;
        let (Some(size), Some(signature), Some(class), Some(id), true) = (
            be32(bytes, 0),
            four(bytes, 36),
            four(bytes, 12),
            bytes.get(84..100).and_then(|b| <[u8; 16]>::try_from(b).ok()),
            bytes.len() >= TAG_TABLE,
        ) else {
            return Err(IccError::TooShort { actual });
        };
        if &signature != b"acsp" {
            return Err(IccError::BadSignature);
        }
        if u64::from(size) != actual {
            return Err(IccError::SizeMismatch { header: size, actual });
        }
        Ok(Self {
            size,
            version: [bytes[8], bytes[9] >> 4],
            class: IccClass::from_signature(class).ok_or(IccError::UnknownClass(class))?,
            color_space: four(bytes, 16).unwrap_or_default(),
            pcs: four(bytes, 20).unwrap_or_default(),
            id: (id != [0; 16]).then_some(id),
        })
    }
}

/// One installed profile that passed the identity check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledIccProfile {
    /// The description the profile carries, or the file stem without one.
    pub name: String,
    /// The file.
    pub path: PathBuf,
    /// Its header.
    pub header: IccHeader,
    /// The profile ID computed from the content: equal for copies of one profile.
    pub id: [u8; 16],
    /// Whether the file stores an ID and it matched. `false`: the profile stores none.
    pub id_checked: bool,
}

/// A file with a profile's extension that is not listed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RejectedIccFile {
    /// The file.
    pub path: PathBuf,
    /// Why.
    pub error: IccError,
}

/// What a scan found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IccScan {
    /// The folders asked for, whether they exist or not.
    pub folders: Vec<PathBuf>,
    /// Profiles by name, then path.
    pub profiles: Vec<InstalledIccProfile>,
    /// Files refused, in scan order.
    pub rejected: Vec<RejectedIccFile>,
    /// Files left out because a listed profile has the same content.
    pub duplicates: u32,
    /// A limit stopped the scan, so there may be more profiles.
    pub truncated: bool,
}

/// Scans this OS's profile folders. Empty on Android, iOS and the web, which have none an app can
/// read.
#[must_use]
pub fn installed_icc_profiles() -> IccScan {
    scan_icc_dirs(&crate::platform::icc_profile_dirs())
}

/// Scans `dirs` and their subfolders for `.icc` and `.icm` files. A folder that is missing or
/// unreadable counts as empty. The result does not depend on the order the OS lists files in.
#[must_use]
pub fn scan_icc_dirs(dirs: &[PathBuf]) -> IccScan {
    let _span = tracing::info_span!("scan_icc_dirs").entered();
    let mut scan = IccScan {
        folders: dirs.to_vec(),
        ..IccScan::default()
    };
    let files = profile_files(dirs, &mut scan.truncated);
    let mut seen = HashSet::new();
    for path in files {
        match read_profile(&path) {
            Ok(profile) if seen.insert(profile.id) => scan.profiles.push(profile),
            Ok(_) => scan.duplicates += 1,
            Err(error) => scan.rejected.push(RejectedIccFile { path, error }),
        }
    }
    scan.profiles
        .sort_by(|a, b| (&a.name, &a.path).cmp(&(&b.name, &b.path)));
    scan
}

/// Profile files below `dirs`, each real file once. Depth-first with sorted names, so a scan that
/// hits a limit keeps the same files every time.
fn profile_files(dirs: &[PathBuf], truncated: &mut bool) -> Vec<PathBuf> {
    let mut files = Vec::new();
    // Canonical paths: a folder named twice, or a link back up the tree, is read once.
    let mut visited = HashSet::new();
    let mut entries_left = MAX_ENTRIES;
    let mut stack: Vec<(PathBuf, usize)> = dirs.iter().rev().map(|d| (d.clone(), 0)).collect();
    while let Some((path, depth)) = stack.pop() {
        // Follows links, as distributions link profiles into these folders.
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        let wanted = meta.is_dir() || (meta.is_file() && depth > 0 && has_profile_extension(&path));
        if !wanted || !visited.insert(path.canonicalize().unwrap_or_else(|_| path.clone())) {
            continue;
        }
        if meta.is_file() {
            if files.len() == MAX_FILES {
                *truncated = true;
                break;
            }
            files.push(path);
            continue;
        }
        if depth > MAX_DEPTH {
            continue;
        }
        let Ok(dir) = std::fs::read_dir(&path) else {
            continue;
        };
        let mut children = Vec::new();
        for entry in dir.flatten() {
            if entries_left == 0 {
                *truncated = true;
                break;
            }
            entries_left -= 1;
            children.push(entry.path());
        }
        children.sort_unstable();
        stack.extend(children.into_iter().rev().map(|c| (c, depth + 1)));
    }
    files
}

fn has_profile_extension(path: &Path) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("icc") || e.eq_ignore_ascii_case("icm"))
}

fn read_profile(path: &Path) -> Result<InstalledIccProfile, IccError> {
    let read = |e: io::Error| IccError::Read(e.kind());
    let file = File::open(path).map_err(read)?;
    let length = file.metadata().map_err(read)?.len();
    if length > MAX_PROFILE_BYTES {
        return Err(IccError::TooLarge(length));
    }
    let mut bytes = Vec::with_capacity(usize::try_from(length).unwrap_or(0));
    // A file growing while it is read stays within the limit; the size check then refuses it.
    file.take(MAX_PROFILE_BYTES)
        .read_to_end(&mut bytes)
        .map_err(read)?;
    let header = IccHeader::parse(&bytes)?;
    let id = profile_id(&bytes).ok_or(IccError::TooShort {
        actual: bytes.len() as u64,
    })?;
    if header.id.is_some_and(|stored| stored != id) {
        return Err(IccError::ProfileIdMismatch);
    }
    let name = description(&bytes)
        .or_else(|| path.file_stem().map(|s| clean_name(&s.to_string_lossy())))
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "unnamed".to_owned());
    Ok(InstalledIccProfile {
        name,
        path: path.to_path_buf(),
        header,
        id,
        id_checked: header.id.is_some(),
    })
}

/// The profile ID of ICC.1:2022 § 7.2.18: the MD5 of the profile with its flags, rendering intent
/// and ID fields read as zero. `None` for less than a header.
#[must_use]
pub fn profile_id(profile: &[u8]) -> Option<[u8; 16]> {
    let mut header = <[u8; HEADER_BYTES]>::try_from(profile.get(..HEADER_BYTES)?).ok()?;
    header[44..48].fill(0);
    header[64..68].fill(0);
    header[84..100].fill(0);
    Some(md5(&header, &profile[HEADER_BYTES..]))
}

/// The text of the profile's `desc` tag, in English when it has an English record.
fn description(profile: &[u8]) -> Option<String> {
    let count = be32(profile, HEADER_BYTES)?.min(1024) as usize;
    let table = profile.get(TAG_TABLE..)?;
    let entry = table
        .as_chunks::<12>()
        .0
        .iter()
        .take(count)
        .find(|e| &e[..4] == b"desc")?;
    let at = be32(entry, 4)? as usize;
    let len = be32(entry, 8)? as usize;
    let tag = profile.get(at..at.checked_add(len)?)?;
    let text = match &four(tag, 0)? {
        // Version 4: UTF-16 records by language.
        b"mluc" => {
            let records = be32(tag, 8)?.min(1024) as usize;
            let stride = be32(tag, 12)? as usize;
            let record = |i: usize| tag.get(16 + i * stride..)?.get(..12);
            if stride < 12 || stride > tag.len() {
                return None;
            }
            let chosen = (0..records)
                .filter_map(record)
                .find(|r| &r[..2] == b"en")
                .or_else(|| record(0))?;
            let len = be32(chosen, 4)? as usize;
            let at = be32(chosen, 8)? as usize;
            let (units, _) = tag.get(at..at.checked_add(len)?)?.as_chunks::<2>();
            String::from_utf16_lossy(&units.iter().map(|u| u16::from_be_bytes(*u)).collect::<Vec<_>>())
        }
        // Version 2: a counted ASCII string.
        b"desc" => {
            let len = be32(tag, 8)? as usize;
            String::from_utf8_lossy(tag.get(12..12usize.checked_add(len)?)?).into_owned()
        }
        _ => return None,
    };
    Some(clean_name(&text)).filter(|n| !n.is_empty())
}

/// File content shown to people and agents: no control characters, and a bounded length.
fn clean_name(text: &str) -> String {
    let text: String = text
        .chars()
        .take_while(|c| *c != '\0')
        .filter(|c| !c.is_control())
        .take(MAX_NAME_CHARS)
        .collect();
    text.trim().to_owned()
}

fn four(bytes: &[u8], at: usize) -> Option<[u8; 4]> {
    bytes.get(at..at.checked_add(4)?)?.try_into().ok()
}

fn be32(bytes: &[u8], at: usize) -> Option<u32> {
    four(bytes, at).map(u32::from_be_bytes)
}

/// MD5 (RFC 1321) of a 128-byte `head` followed by `tail`. An identity check against accidental
/// damage, as the ICC standard uses it, and not a security boundary.
fn md5(head: &[u8; HEADER_BYTES], tail: &[u8]) -> [u8; 16] {
    let mut state = [0x6745_2301_u32, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476];
    let (head_blocks, _) = head.as_chunks::<64>();
    let (tail_blocks, rest) = tail.as_chunks::<64>();
    for block in head_blocks.iter().chain(tail_blocks) {
        md5_block(&mut state, block);
    }
    // Padding: a one bit, zeros, then the length in bits.
    let mut last = [0u8; 128];
    last[..rest.len()].copy_from_slice(rest);
    last[rest.len()] = 0x80;
    let end = if rest.len() < 56 { 64 } else { 128 };
    let bits = ((HEADER_BYTES + tail.len()) as u64).wrapping_mul(8);
    last[end - 8..end].copy_from_slice(&bits.to_le_bytes());
    for block in last[..end].as_chunks::<64>().0 {
        md5_block(&mut state, block);
    }
    let mut out = [0; 16];
    for (bytes, word) in out.as_chunks_mut::<4>().0.iter_mut().zip(state) {
        *bytes = word.to_le_bytes();
    }
    out
}

/// RFC 1321 § 3.4's per-step constants: the first 32 bits of the fraction of `abs(sin(i + 1))`.
#[rustfmt::skip]
const MD5_SINES: [u32; 64] = [
    0xd76a_a478, 0xe8c7_b756, 0x2420_70db, 0xc1bd_ceee, 0xf57c_0faf, 0x4787_c62a, 0xa830_4613, 0xfd46_9501,
    0x6980_98d8, 0x8b44_f7af, 0xffff_5bb1, 0x895c_d7be, 0x6b90_1122, 0xfd98_7193, 0xa679_438e, 0x49b4_0821,
    0xf61e_2562, 0xc040_b340, 0x265e_5a51, 0xe9b6_c7aa, 0xd62f_105d, 0x0244_1453, 0xd8a1_e681, 0xe7d3_fbc8,
    0x21e1_cde6, 0xc337_07d6, 0xf4d5_0d87, 0x455a_14ed, 0xa9e3_e905, 0xfcef_a3f8, 0x676f_02d9, 0x8d2a_4c8a,
    0xfffa_3942, 0x8771_f681, 0x6d9d_6122, 0xfde5_380c, 0xa4be_ea44, 0x4bde_cfa9, 0xf6bb_4b60, 0xbebf_bc70,
    0x289b_7ec6, 0xeaa1_27fa, 0xd4ef_3085, 0x0488_1d05, 0xd9d4_d039, 0xe6db_99e5, 0x1fa2_7cf8, 0xc4ac_5665,
    0xf429_2244, 0x432a_ff97, 0xab94_23a7, 0xfc93_a039, 0x655b_59c3, 0x8f0c_cc92, 0xffef_f47d, 0x8584_5dd1,
    0x6fa8_7e4f, 0xfe2c_e6e0, 0xa301_4314, 0x4e08_11a1, 0xf753_7e82, 0xbd3a_f235, 0x2ad7_d2bb, 0xeb86_d391,
];

const MD5_SHIFTS: [[u32; 4]; 4] = [[7, 12, 17, 22], [5, 9, 14, 20], [4, 11, 16, 23], [6, 10, 15, 21]];

fn md5_block(state: &mut [u32; 4], block: &[u8; 64]) {
    let mut words = [0u32; 16];
    for (word, bytes) in words.iter_mut().zip(block.as_chunks::<4>().0) {
        *word = u32::from_le_bytes(*bytes);
    }
    let [mut a, mut b, mut c, mut d] = *state;
    for (i, sine) in MD5_SINES.iter().enumerate() {
        let (mix, word) = match i / 16 {
            0 => ((b & c) | (!b & d), i),
            1 => ((d & b) | (!d & c), (5 * i + 1) % 16),
            2 => (b ^ c ^ d, (3 * i + 5) % 16),
            _ => (c ^ (b | !d), (7 * i) % 16),
        };
        let sum = a.wrapping_add(mix).wrapping_add(*sine).wrapping_add(words[word]);
        a = d;
        d = c;
        c = b;
        b = b.wrapping_add(sum.rotate_left(MD5_SHIFTS[i / 16][i % 4]));
    }
    for (s, v) in state.iter_mut().zip([a, b, c, d]) {
        *s = s.wrapping_add(v);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MD5_ZEROS: [(usize, &str); 6] = [
        (0, "f09f35a5637839458e462e6350ecbce4"),
        (55, "9e292e386b7cebd21e02ad51f7ace213"),
        (56, "0e2e640b11f60ae0769bca010bdc6ecc"),
        (63, "ab40b115ce85a866a20f7e9b7e7a7e0f"),
        (64, "b7dd5e0194ee0ac08a4b802cb73d867f"),
        (100, "f4332cb4ea9179c3b4d5f039fe518947"),
    ];

    /// Known digests of 128 zero bytes plus a tail, at the lengths where the padding changes.
    #[test]
    fn md5_pads_every_tail_length() {
        // `head -c N /dev/zero | md5sum`.
        for (tail, want) in MD5_ZEROS {
            let digest = md5(&[0; 128], &vec![0; tail]);
            let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
            assert_eq!(hex, want, "{tail} bytes after the header");
        }
    }

    /// A header with a `desc` tag of version 2, whose text has a control character.
    #[test]
    fn a_version_2_description_is_read_and_cleaned() {
        let mut p = vec![0u8; 128];
        p.extend(1u32.to_be_bytes());
        p.extend(b"desc");
        p.extend(144u32.to_be_bytes());
        p.extend(26u32.to_be_bytes());
        p.extend(b"desc\0\0\0\0");
        p.extend(14u32.to_be_bytes());
        p.extend(b"sRGB\x07 display\0");
        assert_eq!(description(&p).as_deref(), Some("sRGB display"));
        // A tag that points past the end is ignored.
        p[136..140].copy_from_slice(&u32::MAX.to_be_bytes());
        assert_eq!(description(&p), None);
    }
}
