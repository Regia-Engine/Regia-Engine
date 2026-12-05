// SPDX-License-Identifier: MPL-2.0
//! The visual-log recording file (`.vislog`, format `visual-log` version 1, ADR-10532).
//!
//! A saved copy of the development visual log's bounded ring (`visual_log::VisualLog`, feature
//! `visual-log`): the ring limits, the dropped-entry count, every retained frame (empty ones included) with its
//! per-entity lines and texts in recording order, and a name for each entity that had one when the file was
//! written. The in-memory ring stays the live log; this file is what `editor.visual_log { save }` writes and
//! `{ open }` reads, so a session can be scrubbed again later.
//!
//! The data types and the codec are always compiled (the format registry and the fuzz targets reach them
//! without the feature); only the conversion to and from the ring needs `visual-log`.
//!
//! Layout (all integers little-endian): magic `b"RVLG"`, `format_version` u32, payload length u64, a postcard
//! [`VisualLogRecording`], then the CRC-32 (IEEE) of the payload. A payload is canonical: frames strictly
//! ascending, names strictly ascending by entity bits and only for entities with entries, every value inside
//! the ring's own bounds. [`decode_visual_log`] refuses anything else, so decoding and encoding again gives the
//! same bytes.
//!
//! Versions go through one migrator slot (`migrate_payload`): version 1 is current, version 0 never existed
//! ([`VisualLogFileError::UnsupportedVersion`]) and a newer version is refused with
//! [`VisualLogFileError::NewerVersion`], never misread.

use std::path::Path;

use regia_app::prelude::Entity;
use serde::{Deserialize, Serialize};

/// The first four bytes of every `.vislog` recording.
pub const VISUAL_LOG_MAGIC: &[u8; 4] = b"RVLG";
/// The current `.vislog` `format_version`.
pub const VISUAL_LOG_FORMAT_VERSION: u32 = 1;
/// The file extension of a visual-log recording.
pub const VISUAL_LOG_EXTENSION: &str = "vislog";
/// Largest `.vislog` file [`load_visual_log`] reads and [`encode_visual_log`] writes (256 MiB).
pub const MAX_VISUAL_LOG_BYTES: u64 = 256 * 1024 * 1024;
/// Most UTF-8 bytes of one entity name (longer names are cut at a character boundary when recorded).
pub const MAX_NAME_BYTES: usize = 256;

/// Magic, version and payload length.
const HEAD_BYTES: usize = 16;
/// The ring's bounds, repeated here because the ring module only exists with `visual-log` (a test keeps
/// them equal to `visual_log::{MAX_FRAMES, MAX_ENTRIES_PER_FRAME, MAX_TEXT_BYTES}`).
const RING_MAX_FRAMES: u32 = 4096;
const RING_MAX_ENTRIES_PER_FRAME: u32 = 1024;
const RING_MAX_TEXT_BYTES: usize = 512;

/// A whole saved visual log: the postcard payload of a `.vislog` file.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VisualLogRecording {
    /// Retained-frame limit of the ring that was saved (1 to 4096).
    pub frame_limit: u32,
    /// Entry limit per frame of the ring that was saved (1 to 1024).
    pub entry_limit: u32,
    /// Entries the ring had refused when it was saved (full frame or non-finite coordinates).
    pub dropped: u64,
    /// Retained frames, oldest first, strictly ascending by number; empty frames included.
    pub frames: Vec<RecordedFrame>,
    /// Entity names, strictly ascending by entity bits; only entities that have entries.
    pub names: Vec<RecordedName>,
}

/// One retained frame.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RecordedFrame {
    /// The frame number the ring recorded.
    pub number: u64,
    /// Entries in recording order (at most the recording's `entry_limit`).
    pub entries: Vec<RecordedEntry>,
}

/// One entry: an entity and its shape.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RecordedEntry {
    /// Full entity bits (index and generation, `Entity::to_bits`).
    pub entity: u64,
    /// World-space payload.
    pub shape: RecordedShape,
}

/// A recorded world-space primitive.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum RecordedShape {
    /// A line segment.
    Line(RecordedLine),
    /// A message anchored in world space.
    Text(RecordedText),
}

/// A line segment in world space.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RecordedLine {
    /// Start; finite.
    pub from: [f32; 3],
    /// End; finite.
    pub to: [f32; 3],
}

/// A message anchored in world space.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RecordedText {
    /// Anchor; finite.
    pub at: [f32; 3],
    /// At most 512 UTF-8 bytes (the ring's bound).
    pub text: String,
}

/// The name an entity had when the recording was saved.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RecordedName {
    /// Full entity bits.
    pub entity: u64,
    /// Non-empty, at most [`MAX_NAME_BYTES`] UTF-8 bytes.
    pub name: String,
}

/// Why a recording could not be written or read. [`VisualLogFileError::code`] is the agent error code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VisualLogFileError {
    /// The file could not be read or written.
    Io(String),
    /// The file (or the encoding) is larger than [`MAX_VISUAL_LOG_BYTES`].
    TooLarge {
        /// Size in bytes.
        size: u64,
        /// The limit.
        max: u64,
    },
    /// The bytes end before the header or the declared payload and checksum.
    Truncated {
        /// Bytes present.
        bytes: usize,
    },
    /// Not a `.vislog` file, a checksum mismatch, trailing bytes, or a payload postcard cannot read.
    Corrupt(String),
    /// A `format_version` that never existed (0).
    UnsupportedVersion(u32),
    /// A `format_version` newer than this build reads.
    NewerVersion {
        /// The file's version.
        found: u32,
        /// The newest version this build reads.
        supported: u32,
    },
    /// A readable payload outside the format's rules (order, bounds, entity bits, coordinates).
    Invalid(String),
}

impl VisualLogFileError {
    /// The lowercase agent error code: `visual_log_io`, `visual_log_too_large`, `visual_log_truncated`,
    /// `visual_log_corrupt`, `visual_log_unsupported_version`, `visual_log_newer_version` or
    /// `visual_log_invalid`.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Io(_) => "visual_log_io",
            Self::TooLarge { .. } => "visual_log_too_large",
            Self::Truncated { .. } => "visual_log_truncated",
            Self::Corrupt(_) => "visual_log_corrupt",
            Self::UnsupportedVersion(_) => "visual_log_unsupported_version",
            Self::NewerVersion { .. } => "visual_log_newer_version",
            Self::Invalid(_) => "visual_log_invalid",
        }
    }
}

impl std::fmt::Display for VisualLogFileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "visual log recording I/O: {e}"),
            Self::TooLarge { size, max } => {
                write!(f, "visual log recording is {size} bytes; the limit is {max}")
            }
            Self::Truncated { bytes } => {
                write!(f, "visual log recording is cut off after {bytes} bytes")
            }
            Self::Corrupt(e) => write!(f, "visual log recording is corrupt: {e}"),
            Self::UnsupportedVersion(v) => {
                write!(f, "visual log recording format version {v} does not exist")
            }
            Self::NewerVersion { found, supported } => write!(
                f,
                "visual log recording format version {found} is newer than this build reads ({supported}); \
                 open it with a newer editor"
            ),
            Self::Invalid(e) => write!(f, "visual log recording is invalid: {e}"),
        }
    }
}

impl std::error::Error for VisualLogFileError {}

/// The serde field-list fingerprint of a `.vislog` payload (hashed by `cargo xtask check-formats`).
#[must_use]
pub fn visual_log_schema_fingerprint() -> String {
    use regia_core::schema::{serde_field_names, serde_variant_names};
    regia_core::schema::join_field_lists(&[
        serde_field_names::<VisualLogRecording>(),
        serde_field_names::<RecordedFrame>(),
        serde_field_names::<RecordedEntry>(),
        serde_variant_names::<RecordedShape>(),
        serde_field_names::<RecordedLine>(),
        serde_field_names::<RecordedText>(),
        serde_field_names::<RecordedName>(),
    ])
}

/// `.vislog` is at its first version: no migration steps.
#[must_use]
pub fn visual_log_migration_sources() -> Vec<u32> {
    Vec::new()
}

/// The `format_version` of `.vislog` bytes, if they start with the magic and a whole version word.
#[must_use]
pub fn visual_log_file_version(bytes: &[u8]) -> Option<u32> {
    let rest = bytes.strip_prefix(VISUAL_LOG_MAGIC)?;
    let (word, _) = rest.split_first_chunk::<4>()?;
    Some(u32::from_le_bytes(*word))
}

fn finite(v: &[f32; 3]) -> bool {
    v.iter().all(|c| c.is_finite())
}

// Round-trip through `Entity::try_from_bits`. Index 0 is valid: its low 32 bits are `u32::MAX`.
// The rejected low-32 pattern is 0, which is the invalid index.
fn entity_ok(bits: u64) -> bool {
    Entity::try_from_bits(bits).is_some_and(|e| e.to_bits() == bits)
}

impl VisualLogRecording {
    /// Checks the format's rules: limits in the ring's ranges, at most `frame_limit` frames strictly ascending,
    /// at most `entry_limit` entries per frame, valid entity bits, finite coordinates, texts within 512 bytes,
    /// names non-empty, bounded, strictly ascending and only for entities with entries.
    ///
    /// # Errors
    /// [`VisualLogFileError::Invalid`] naming the first rule broken.
    pub fn validate(&self) -> Result<(), VisualLogFileError> {
        let invalid = |m: String| Err(VisualLogFileError::Invalid(m));
        if !(1..=RING_MAX_FRAMES).contains(&self.frame_limit) {
            return invalid(format!("frame_limit {} is outside 1..=4096", self.frame_limit));
        }
        if !(1..=RING_MAX_ENTRIES_PER_FRAME).contains(&self.entry_limit) {
            return invalid(format!("entry_limit {} is outside 1..=1024", self.entry_limit));
        }
        if self.frames.len() > self.frame_limit as usize {
            return invalid(format!(
                "{} frames exceed the frame_limit {}",
                self.frames.len(),
                self.frame_limit
            ));
        }
        let mut entities = std::collections::BTreeSet::new();
        let mut previous: Option<u64> = None;
        for frame in &self.frames {
            if previous.is_some_and(|p| frame.number <= p) {
                return invalid(format!("frame {} is not after the frame before it", frame.number));
            }
            previous = Some(frame.number);
            if frame.entries.len() > self.entry_limit as usize {
                return invalid(format!(
                    "frame {} holds {} entries; the entry_limit is {}",
                    frame.number,
                    frame.entries.len(),
                    self.entry_limit
                ));
            }
            for entry in &frame.entries {
                if !entity_ok(entry.entity) {
                    return invalid(format!(
                        "frame {}: {} is not an entity id",
                        frame.number, entry.entity
                    ));
                }
                let ok = match &entry.shape {
                    RecordedShape::Line(line) => finite(&line.from) && finite(&line.to),
                    RecordedShape::Text(text) => {
                        if text.text.len() > RING_MAX_TEXT_BYTES {
                            return invalid(format!(
                                "frame {}: a text of {} bytes exceeds 512",
                                frame.number,
                                text.text.len()
                            ));
                        }
                        finite(&text.at)
                    }
                };
                if !ok {
                    return invalid(format!("frame {}: a non-finite coordinate", frame.number));
                }
                entities.insert(entry.entity);
            }
        }
        let mut previous: Option<u64> = None;
        for name in &self.names {
            if previous.is_some_and(|p| name.entity <= p) {
                return invalid(format!("name of {} is out of order or repeated", name.entity));
            }
            previous = Some(name.entity);
            if !entities.contains(&name.entity) {
                return invalid(format!("name of {} names an entity with no entries", name.entity));
            }
            if name.name.is_empty() || name.name.len() > MAX_NAME_BYTES {
                return invalid(format!(
                    "name of {} must be 1 to {MAX_NAME_BYTES} bytes",
                    name.entity
                ));
            }
        }
        Ok(())
    }

    /// The saved name of `entity`, if it had one.
    #[must_use]
    pub fn name_of(&self, entity: Entity) -> Option<&str> {
        let bits = entity.to_bits();
        self.names
            .binary_search_by_key(&bits, |n| n.entity)
            .ok()
            .map(|i| self.names[i].name.as_str())
    }
}

/// Encodes `recording` as `.vislog` bytes.
///
/// # Errors
/// The errors of [`VisualLogRecording::validate`], [`VisualLogFileError::Corrupt`] if postcard cannot write
/// it, or [`VisualLogFileError::TooLarge`] past [`MAX_VISUAL_LOG_BYTES`].
pub fn encode_visual_log(recording: &VisualLogRecording) -> Result<Vec<u8>, VisualLogFileError> {
    let _span = tracing::debug_span!("visual_log_encode").entered();
    recording.validate()?;
    let body = postcard::to_allocvec(recording).map_err(|e| VisualLogFileError::Corrupt(e.to_string()))?;
    let size = (HEAD_BYTES + body.len() + 4) as u64;
    if size > MAX_VISUAL_LOG_BYTES {
        return Err(VisualLogFileError::TooLarge {
            size,
            max: MAX_VISUAL_LOG_BYTES,
        });
    }
    let mut out = Vec::with_capacity(HEAD_BYTES + body.len() + 4);
    out.extend_from_slice(VISUAL_LOG_MAGIC);
    out.extend_from_slice(&VISUAL_LOG_FORMAT_VERSION.to_le_bytes());
    out.extend_from_slice(&(body.len() as u64).to_le_bytes());
    out.extend_from_slice(&body);
    out.extend_from_slice(&crate::save_game::crc32(&body).to_le_bytes());
    Ok(out)
}

/// The migrator slot: a version this build reads goes on to the payload decoder, every other version is
/// refused before its payload is touched. Version 1 is current and needs no step; a future version 2 adds its
/// `1 -> 2` step here and to [`visual_log_migration_sources`].
fn check_version(version: u32) -> Result<(), VisualLogFileError> {
    match version {
        VISUAL_LOG_FORMAT_VERSION => Ok(()),
        0 => Err(VisualLogFileError::UnsupportedVersion(0)),
        found if found > VISUAL_LOG_FORMAT_VERSION => Err(VisualLogFileError::NewerVersion {
            found,
            supported: VISUAL_LOG_FORMAT_VERSION,
        }),
        other => Err(VisualLogFileError::UnsupportedVersion(other)),
    }
}

/// Reads the payload of a version [`check_version`] accepted.
fn migrate_payload(version: u32, body: &[u8]) -> Result<VisualLogRecording, VisualLogFileError> {
    check_version(version)?;
    let (recording, rest) = postcard::take_from_bytes::<VisualLogRecording>(body)
        .map_err(|e| VisualLogFileError::Corrupt(e.to_string()))?;
    if !rest.is_empty() {
        return Err(VisualLogFileError::Corrupt(format!(
            "{} payload bytes after the recording",
            rest.len()
        )));
    }
    Ok(recording)
}

/// Decodes `.vislog` bytes.
///
/// # Errors
/// [`VisualLogFileError::Truncated`] for bytes shorter than the header or the declared payload,
/// [`VisualLogFileError::Corrupt`] for a bad magic, trailing bytes, a checksum mismatch or an unreadable
/// payload, [`VisualLogFileError::UnsupportedVersion`] for version 0, [`VisualLogFileError::NewerVersion`]
/// for a newer version, [`VisualLogFileError::TooLarge`] for a declared payload past the limit, and the errors
/// of [`VisualLogRecording::validate`].
pub fn decode_visual_log(bytes: &[u8]) -> Result<VisualLogRecording, VisualLogFileError> {
    let _span = tracing::debug_span!("visual_log_decode").entered();
    let truncated = || VisualLogFileError::Truncated { bytes: bytes.len() };
    let bad_magic = || VisualLogFileError::Corrupt("not a .vislog file (bad magic)".to_string());
    let Some((head, rest)) = bytes.split_first_chunk::<HEAD_BYTES>() else {
        // A prefix of the magic is a cut-off recording; anything else is not a recording at all.
        return if VISUAL_LOG_MAGIC.starts_with(&bytes[..bytes.len().min(4)]) {
            Err(truncated())
        } else {
            Err(bad_magic())
        };
    };
    let (magic, head) = head.split_at(4);
    if magic != VISUAL_LOG_MAGIC {
        return Err(bad_magic());
    }
    let (version, len) = head.split_at(4);
    let version = u32::from_le_bytes(version.try_into().map_err(|_| truncated())?);
    check_version(version)?;
    let len = u64::from_le_bytes(len.try_into().map_err(|_| truncated())?);
    if len > MAX_VISUAL_LOG_BYTES {
        return Err(VisualLogFileError::TooLarge {
            size: len,
            max: MAX_VISUAL_LOG_BYTES,
        });
    }
    let len = usize::try_from(len).map_err(|_| truncated())?;
    if rest.len() < len.saturating_add(4) {
        return Err(truncated());
    }
    if rest.len() > len + 4 {
        return Err(VisualLogFileError::Corrupt(format!(
            "{} bytes after the checksum",
            rest.len() - len - 4
        )));
    }
    let (body, crc) = rest.split_at(len);
    let stored = u32::from_le_bytes(crc.try_into().map_err(|_| truncated())?);
    let computed = crate::save_game::crc32(body);
    if stored != computed {
        return Err(VisualLogFileError::Corrupt(format!(
            "checksum mismatch: stored {stored:08x}, computed {computed:08x}"
        )));
    }
    let recording = migrate_payload(version, body)?;
    recording.validate()?;
    Ok(recording)
}

/// `bytes` with the payload length and the checksum rewritten to match the bytes present (anything shorter
/// than the header comes back unchanged), so a fuzzer's mutation reaches the version slot and the payload rules
/// instead of stopping at the checksum.
#[must_use]
pub fn resealed_visual_log(bytes: &[u8]) -> Vec<u8> {
    let mut out = bytes.to_vec();
    if out.len() < HEAD_BYTES + 4 {
        return out;
    }
    let body_len = out.len() - HEAD_BYTES - 4;
    out[8..HEAD_BYTES].copy_from_slice(&(body_len as u64).to_le_bytes());
    let crc = crate::save_game::crc32(&out[HEAD_BYTES..HEAD_BYTES + body_len]);
    out[HEAD_BYTES + body_len..].copy_from_slice(&crc.to_le_bytes());
    out
}

/// Writes `recording` to `path` through a temp file beside it and a rename.
///
/// # Errors
/// The errors of [`encode_visual_log`], or [`VisualLogFileError::Io`].
pub fn save_visual_log(recording: &VisualLogRecording, path: &Path) -> Result<(), VisualLogFileError> {
    let bytes = encode_visual_log(recording)?;
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(|e| VisualLogFileError::Io(e.to_string()))?;
    }
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{}.tmp", std::process::id()));
    let tmp = path.with_file_name(name);
    std::fs::write(&tmp, bytes).map_err(|e| VisualLogFileError::Io(e.to_string()))?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        VisualLogFileError::Io(e.to_string())
    })
}

/// Reads a `.vislog` recording (at most [`MAX_VISUAL_LOG_BYTES`]).
///
/// # Errors
/// [`VisualLogFileError::Io`] (also for a path that is not a regular file), [`VisualLogFileError::TooLarge`],
/// or any error of [`decode_visual_log`].
pub fn load_visual_log(path: &Path) -> Result<VisualLogRecording, VisualLogFileError> {
    let meta = std::fs::metadata(path).map_err(|e| VisualLogFileError::Io(e.to_string()))?;
    if !meta.is_file() {
        // A directory, FIFO or device: reading one could fail late or block forever.
        return Err(VisualLogFileError::Io(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    let size = meta.len();
    if size > MAX_VISUAL_LOG_BYTES {
        return Err(VisualLogFileError::TooLarge {
            size,
            max: MAX_VISUAL_LOG_BYTES,
        });
    }
    let bytes = std::fs::read(path).map_err(|e| VisualLogFileError::Io(e.to_string()))?;
    decode_visual_log(&bytes)
}

/// A small fixed recording (two entities, a gap, an empty frame, a name): the fuzz-target and corpus fixture.
#[must_use]
pub fn fixture_recording() -> VisualLogRecording {
    let a = (1u64 << 32) | 7;
    let b = 9u64 | (2u64 << 32);
    VisualLogRecording {
        frame_limit: 120,
        entry_limit: 128,
        dropped: 2,
        frames: vec![
            RecordedFrame {
                number: 14,
                entries: vec![RecordedEntry {
                    entity: a,
                    shape: RecordedShape::Line(RecordedLine {
                        from: [0.0, 0.0, 0.0],
                        to: [1.0, 0.0, 0.0],
                    }),
                }],
            },
            RecordedFrame {
                number: 15,
                entries: vec![
                    RecordedEntry {
                        entity: a,
                        shape: RecordedShape::Line(RecordedLine {
                            from: [0.0, 0.0, 0.0],
                            to: [1.0, 2.0, -3.5],
                        }),
                    },
                    RecordedEntry {
                        entity: b,
                        shape: RecordedShape::Text(RecordedText {
                            at: [0.5, 1.0, 0.0],
                            text: "Reached destination ✓".to_string(),
                        }),
                    },
                ],
            },
            RecordedFrame {
                number: 16,
                entries: Vec::new(),
            },
            RecordedFrame {
                number: 18,
                entries: vec![RecordedEntry {
                    entity: b,
                    shape: RecordedShape::Text(RecordedText {
                        at: [0.0, 0.0, 0.0],
                        text: String::new(),
                    }),
                }],
            },
        ],
        names: vec![RecordedName {
            entity: a,
            name: "Guard".to_string(),
        }],
    }
}

#[cfg(any(feature = "visual-log", test))]
mod ring {
    use super::{
        MAX_NAME_BYTES, RecordedEntry, RecordedFrame, RecordedLine, RecordedName, RecordedShape,
        RecordedText, VisualLogRecording,
    };
    use crate::visual_log::{VisualEntry, VisualLog, VisualShape};
    use regia_app::prelude::Entity;
    use regia_core::math::Vec3;

    fn bounded_name(name: &str) -> String {
        let mut end = name.len().min(MAX_NAME_BYTES);
        while !name.is_char_boundary(end) {
            end -= 1;
        }
        name[..end].to_owned()
    }

    impl VisualLogRecording {
        /// A recording of everything `log` retains. `name` is asked once per entity with entries (in entity
        /// bit order); `None` or an empty name stores none, and a long name is cut to 256 bytes.
        #[must_use]
        pub fn from_log(log: &VisualLog, mut name: impl FnMut(Entity) -> Option<String>) -> Self {
            let _span = tracing::debug_span!("visual_log_from_log").entered();
            let frames: Vec<RecordedFrame> = log
                .frame_entries()
                .map(|(number, entries)| RecordedFrame {
                    number,
                    entries: entries
                        .iter()
                        .map(|entry: &VisualEntry| RecordedEntry {
                            entity: entry.entity.to_bits(),
                            shape: match &entry.shape {
                                VisualShape::Line { from, to } => RecordedShape::Line(RecordedLine {
                                    from: from.to_array(),
                                    to: to.to_array(),
                                }),
                                VisualShape::Text { at, text } => RecordedShape::Text(RecordedText {
                                    at: at.to_array(),
                                    text: text.clone(),
                                }),
                            },
                        })
                        .collect(),
                })
                .collect();
            let mut bits: Vec<u64> = log.entities().iter().map(|e| e.to_bits()).collect();
            bits.sort_unstable();
            bits.dedup();
            let names = bits
                .into_iter()
                .filter_map(|b| {
                    let entity = Entity::try_from_bits(b)?;
                    let name = bounded_name(&name(entity)?);
                    (!name.is_empty()).then_some(RecordedName { entity: b, name })
                })
                .collect();
            Self {
                frame_limit: log.frame_limit() as u32,
                entry_limit: log.entry_limit() as u32,
                dropped: log.dropped(),
                frames,
                names,
            }
        }

        /// A new ring holding exactly this recording: the same limits, frames (gaps stay gaps), entries in
        /// recording order and dropped count. It has its own `recording_id`. Call on a validated recording
        /// (every decoded one is); entries a hand-built recording breaks the rules with are refused by the ring.
        #[must_use]
        pub fn to_log(&self) -> VisualLog {
            let _span = tracing::debug_span!("visual_log_to_log").entered();
            let mut log = VisualLog::new(self.frame_limit as usize, self.entry_limit as usize);
            for frame in &self.frames {
                log.begin_frame(frame.number);
                for entry in &frame.entries {
                    let Some(entity) = Entity::try_from_bits(entry.entity) else {
                        continue;
                    };
                    let shape = match &entry.shape {
                        RecordedShape::Line(line) => VisualShape::Line {
                            from: Vec3::from_array(line.from),
                            to: Vec3::from_array(line.to),
                        },
                        RecordedShape::Text(text) => VisualShape::Text {
                            at: Vec3::from_array(text.at),
                            text: text.text.clone(),
                        },
                    };
                    let _ = log.record(entity, shape);
                }
            }
            log.restore_dropped(self.dropped);
            log
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::visual_log::{MAX_ENTRIES_PER_FRAME, MAX_FRAMES, MAX_TEXT_BYTES, VisualLog, VisualShape};
    use regia_app::prelude::World;
    use regia_core::math::Vec3;

    fn reseal(bytes: Vec<u8>) -> Vec<u8> {
        resealed_visual_log(&bytes)
    }

    #[test]
    fn visual_log_file_ring_bounds_match_the_ring() {
        assert_eq!(RING_MAX_FRAMES as usize, MAX_FRAMES);
        assert_eq!(RING_MAX_ENTRIES_PER_FRAME as usize, MAX_ENTRIES_PER_FRAME);
        assert_eq!(RING_MAX_TEXT_BYTES, MAX_TEXT_BYTES);
    }

    #[test]
    fn visual_log_file_fixture_round_trips_byte_for_byte() {
        let fixture = fixture_recording();
        let bytes = encode_visual_log(&fixture).expect("encode");
        assert_eq!(&bytes[..4], VISUAL_LOG_MAGIC);
        assert_eq!(visual_log_file_version(&bytes), Some(1));
        let decoded = decode_visual_log(&bytes).expect("decode");
        assert_eq!(decoded, fixture);
        assert_eq!(encode_visual_log(&decoded).expect("again"), bytes);
        let guard = Entity::try_from_bits((1u64 << 32) | 7).expect("entity");
        assert_eq!(decoded.name_of(guard), Some("Guard"));
        // The frozen corpus file is this encoder's output, byte for byte.
        let corpus = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../regia_agent/tests/fixtures/format-corpus/visual-log/v1.vislog");
        assert_eq!(std::fs::read(&corpus).expect("corpus fixture"), bytes);
    }

    #[test]
    fn visual_log_file_ring_save_open_gives_the_same_frame() {
        let mut world = World::new();
        let a = world.spawn_empty().id();
        let b = world.spawn_empty().id();
        let mut live = VisualLog::new(16, 4);
        for frame in 0..=25 {
            live.begin_frame(frame);
            if (10..=20).contains(&frame) {
                crate::debug_log!(a, line, live, Vec3::ZERO, Vec3::new(frame as f32, 0.0, 0.0));
                crate::debug_log!(b, text, live, Vec3::Y, format!("frame {frame}"));
            }
        }
        // One refused entry so the dropped count is not zero.
        crate::debug_log!(a, line, live, Vec3::NAN, Vec3::X);
        let recording = VisualLogRecording::from_log(&live, |e| (e == a).then(|| "Guard".to_string()));
        let dir = regia_test_utils::TempDir::new("visual-log-file");
        let path = dir.path().join("session.vislog");
        save_visual_log(&recording, &path).expect("save");
        let opened = load_visual_log(&path).expect("open");
        assert!(
            matches!(load_visual_log(dir.path()), Err(VisualLogFileError::Io(_))),
            "a directory is refused"
        );
        assert_eq!(opened, recording);
        assert_eq!(opened.name_of(a), Some("Guard"));
        assert_eq!(opened.name_of(b), None);
        let ring = opened.to_log();
        assert_eq!(ring.frames(), live.frames());
        assert_eq!(ring.entities(), live.entities());
        assert_eq!(ring.entry_count(), live.entry_count());
        assert_eq!(ring.dropped(), live.dropped());
        assert_eq!(ring.frame_limit(), live.frame_limit());
        assert_eq!(ring.entry_limit(), live.entry_limit());
        assert_ne!(ring.recording_id(), live.recording_id());
        for frame in live.frames() {
            assert_eq!(
                ring.entries(frame, &[a, b]),
                live.entries(frame, &[a, b]),
                "frame {frame}"
            );
        }
        assert_eq!(
            ring.entries(15, &[a]),
            [crate::visual_log::VisualEntry {
                entity: a,
                frame: 15,
                shape: VisualShape::Line {
                    from: Vec3::ZERO,
                    to: Vec3::new(15.0, 0.0, 0.0)
                }
            }]
        );
    }

    #[test]
    fn visual_log_file_refuses_version_zero_and_two_in_the_migrator_slot() {
        let bytes = encode_visual_log(&fixture_recording()).expect("encode");
        for (version, expected) in [
            (0u32, VisualLogFileError::UnsupportedVersion(0)),
            (
                2,
                VisualLogFileError::NewerVersion {
                    found: 2,
                    supported: 1,
                },
            ),
        ] {
            let mut patched = bytes.clone();
            patched[4..8].copy_from_slice(&version.to_le_bytes());
            let err = decode_visual_log(&patched).expect_err("refused");
            assert_eq!(err, expected);
            assert!(err.to_string().contains(&format!("version {version}")), "{err}");
        }
        let newer = VisualLogFileError::NewerVersion {
            found: 2,
            supported: 1,
        };
        assert_eq!(newer.code(), "visual_log_newer_version");
        assert!(newer.to_string().contains("newer"));
        assert_eq!(
            VisualLogFileError::UnsupportedVersion(0).code(),
            "visual_log_unsupported_version"
        );
        // A version-2 header over a valid version-1 payload is still refused, never misread.
        assert!(migrate_payload(2, &bytes[HEAD_BYTES..bytes.len() - 4]).is_err());
        assert!(migrate_payload(1, &bytes[HEAD_BYTES..bytes.len() - 4]).is_ok());
    }

    #[test]
    fn visual_log_file_refuses_cut_corrupt_and_out_of_rule_bytes() {
        let bytes = encode_visual_log(&fixture_recording()).expect("encode");
        assert_eq!(
            decode_visual_log(&bytes[..3]),
            Err(VisualLogFileError::Truncated { bytes: 3 })
        );
        assert!(matches!(
            decode_visual_log(&bytes[..bytes.len() - 1]),
            Err(VisualLogFileError::Truncated { .. })
        ));
        assert!(matches!(
            decode_visual_log(b"nope"),
            Err(VisualLogFileError::Corrupt(_))
        ));
        let mut extra = bytes.clone();
        extra.push(0);
        assert!(matches!(
            decode_visual_log(&extra),
            Err(VisualLogFileError::Corrupt(_))
        ));
        let mut flipped = bytes.clone();
        flipped[HEAD_BYTES] ^= 1;
        assert!(matches!(
            decode_visual_log(&flipped),
            Err(VisualLogFileError::Corrupt(_))
        ));
        // Every rule of the payload, each through a resealed file.
        type Breaker = Box<dyn Fn(&mut VisualLogRecording)>;
        let cases: Vec<(&str, Breaker)> = vec![
            ("frame_limit 0", Box::new(|r| r.frame_limit = 0)),
            ("entry_limit 2000", Box::new(|r| r.entry_limit = 2000)),
            ("too many frames", Box::new(|r| r.frame_limit = 3)),
            ("too many entries", Box::new(|r| r.entry_limit = 1)),
            ("frames out of order", Box::new(|r| r.frames.swap(0, 1))),
            ("repeated frame", Box::new(|r| r.frames[1].number = 14)),
            ("entity bits", Box::new(|r| r.frames[0].entries[0].entity = 0)),
            (
                "non-finite",
                Box::new(|r| {
                    r.frames[0].entries[0].shape = RecordedShape::Line(RecordedLine {
                        from: [f32::NAN, 0.0, 0.0],
                        to: [0.0; 3],
                    });
                }),
            ),
            (
                "long text",
                Box::new(|r| {
                    r.frames[0].entries[0].shape = RecordedShape::Text(RecordedText {
                        at: [0.0; 3],
                        text: "x".repeat(513),
                    });
                }),
            ),
            ("empty name", Box::new(|r| r.names[0].name.clear())),
            ("long name", Box::new(|r| r.names[0].name = "n".repeat(257))),
            (
                "name without entries",
                Box::new(|r| r.names[0].entity = (5u64 << 32) | 1),
            ),
            (
                "names out of order",
                Box::new(|r| {
                    let b = 9u64 | (2u64 << 32);
                    r.names.insert(
                        0,
                        RecordedName {
                            entity: b,
                            name: "B".into(),
                        },
                    );
                }),
            ),
        ];
        for (label, break_it) in cases {
            let mut recording = fixture_recording();
            break_it(&mut recording);
            assert!(
                matches!(encode_visual_log(&recording), Err(VisualLogFileError::Invalid(_))),
                "{label}: encode"
            );
            let body = postcard::to_allocvec(&recording).expect("postcard");
            let mut file = Vec::new();
            file.extend_from_slice(VISUAL_LOG_MAGIC);
            file.extend_from_slice(&1u32.to_le_bytes());
            file.extend_from_slice(&(body.len() as u64).to_le_bytes());
            file.extend_from_slice(&body);
            file.extend_from_slice(&[0; 4]);
            let err = decode_visual_log(&reseal(file)).expect_err(label);
            assert!(matches!(err, VisualLogFileError::Invalid(_)), "{label}: {err:?}");
            assert_eq!(err.code(), "visual_log_invalid");
        }
    }

    #[test]
    fn visual_log_file_bounds_names_and_skips_empty_ones() {
        let mut world = World::new();
        let a = world.spawn_empty().id();
        let b = world.spawn_empty().id();
        let mut log = VisualLog::default();
        log.begin_frame(1);
        crate::debug_log!(a, line, log, Vec3::ZERO, Vec3::X);
        crate::debug_log!(b, line, log, Vec3::ZERO, Vec3::X);
        let recording = VisualLogRecording::from_log(&log, |e| {
            Some(if e == a { "é".repeat(200) } else { String::new() })
        });
        assert_eq!(recording.names.len(), 1);
        assert_eq!(recording.names[0].name.len(), 256);
        assert!(recording.validate().is_ok());
        let empty = VisualLogRecording::from_log(&VisualLog::default(), |_| None);
        assert!(empty.frames.is_empty());
        let bytes = encode_visual_log(&empty).expect("an empty ring saves");
        assert_eq!(decode_visual_log(&bytes).expect("and opens"), empty);
    }

    #[test]
    fn visual_log_file_accepts_entity_index_zero_and_rejects_a_zero_index_word() {
        // The first `spawn_empty` is index 1. Index 0 is still a valid id: its low 32 bits are
        // `u32::MAX`. A low-32 word of 0 is the invalid index (`u32::MAX`) and does not round-trip.
        let entity = Entity::from_raw_u32(0).expect("index 0");
        assert_eq!(entity.index_u32(), 0);
        assert_eq!(entity.to_bits() & 0xFFFF_FFFF, u64::from(u32::MAX));
        assert_eq!(
            Entity::try_from_bits(entity.to_bits()).map(|parsed| parsed.to_bits()),
            Some(entity.to_bits())
        );
        let recording = VisualLogRecording {
            frame_limit: 1,
            entry_limit: 1,
            dropped: 0,
            frames: vec![RecordedFrame {
                number: 1,
                entries: vec![RecordedEntry {
                    entity: entity.to_bits(),
                    shape: RecordedShape::Line(RecordedLine {
                        from: [0.0; 3],
                        to: [1.0, 0.0, 0.0],
                    }),
                }],
            }],
            names: Vec::new(),
        };
        let bytes = encode_visual_log(&recording).expect("index 0 encodes");
        let opened = decode_visual_log(&bytes).expect("index 0 decodes");
        assert_eq!(opened.frames[0].entries[0].entity, entity.to_bits());
        let mut rejected = recording;
        rejected.frames[0].entries[0].entity &= !0xFFFF_FFFF;
        assert!(
            matches!(encode_visual_log(&rejected), Err(VisualLogFileError::Invalid(_))),
            "a zero low-32 index word is not an entity id"
        );
    }

    #[test]
    fn visual_log_file_refuses_a_payload_or_file_over_the_byte_limit() {
        let over = MAX_VISUAL_LOG_BYTES + 1;
        let header = |len: u64| {
            let mut bytes = Vec::with_capacity(HEAD_BYTES);
            bytes.extend_from_slice(VISUAL_LOG_MAGIC);
            bytes.extend_from_slice(&VISUAL_LOG_FORMAT_VERSION.to_le_bytes());
            bytes.extend_from_slice(&len.to_le_bytes());
            bytes
        };
        let err = decode_visual_log(&header(over)).expect_err("declared length");
        assert_eq!(
            err,
            VisualLogFileError::TooLarge {
                size: over,
                max: MAX_VISUAL_LOG_BYTES,
            }
        );
        assert_eq!(err.code(), "visual_log_too_large");
        assert!(err.to_string().contains(&over.to_string()), "{err}");
        // Exactly the limit is not too large; a header with no payload is cut off instead.
        assert!(matches!(
            decode_visual_log(&header(MAX_VISUAL_LOG_BYTES)),
            Err(VisualLogFileError::Truncated { .. })
        ));

        let dir = regia_test_utils::TempDir::new("visual-log-too-large");
        let path = dir.path().join("huge.vislog");
        let file = std::fs::File::create(&path).expect("create");
        file.set_len(over).expect("sparse length");
        drop(file);
        let err = load_visual_log(&path).expect_err("file length");
        assert_eq!(
            err,
            VisualLogFileError::TooLarge {
                size: over,
                max: MAX_VISUAL_LOG_BYTES,
            }
        );
        assert_eq!(err.code(), "visual_log_too_large");
    }

    #[test]
    fn visual_log_file_fingerprint_names_every_type() {
        let fingerprint = visual_log_schema_fingerprint();
        for needle in [
            "frame_limit",
            "number",
            "entity",
            "Line",
            "Text",
            "from",
            "at",
            "name",
        ] {
            assert!(fingerprint.contains(needle), "{needle} in {fingerprint}");
        }
        assert!(visual_log_migration_sources().is_empty());
        eprintln!("visual-log fingerprint: {fingerprint}");
    }
}
