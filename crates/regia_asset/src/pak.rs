// SPDX-License-Identifier: MPL-2.0
//! Pak file reader: FPAK archive format for shipping cooked assets
//! (`docs/specs/12-assets.md` § 5).
//!
//! # Format
//!
//! ```text
//! FPAK header: magic b"FPAK", version u32, flags u32, toc_offset u64, toc_len u64,
//!              content_hash [u8; 32]
//! data: per-asset blobs, each aligned to 4096, optionally compressed with lz4_flex
//!       in 256 KiB blocks
//! TOC (postcard): table-of-contents + asset manifest + pak dependency list
//! ```
//!
//! # Entry hashes (v2)
//!
//! Since v2 (ADR-10539) each TOC entry records [`PakEntry::hash`], a blake3 prefix of its stored
//! bytes. [`PakReader`] checks it the first time the entry is read and remembers the match in a
//! per-reader bitset, so a later read does not hash again; a mismatch is a [`PakError::Corrupt`]
//! whose reason starts with [`PAK_ENTRY_CORRUPT`]. v1 paks still read (every entry `hash == 0`,
//! "not recorded", never checked); [`upgrade_pak_bytes`] rewrites one as v2 without a re-cook.
//!
//! # Platform backends
//!
//! - Desktop: `memmap2` the whole file (never copied: asset pages fault in on first read),
//!   decompress on demand via the IoPool.
//! - Android: `AAsset` streaming reads through `regia_platform`.
//!
//! # Zero-copy gate
//!
//! A mapped pak serves an entry stored raw as a view of the mapping ([`PakReader::read_shared`]),
//! which lives as long as the asset. A file truncated in place under such a view raises `SIGBUS`
//! on the next access. [`ZeroCopyGate`] closes that window on the first launch after an update:
//! the asset server closes the gate of a pak that has not passed the whole-file check
//! (`pak_verify`) with this build, and while it is closed every read goes through the file handle
//! (`pread`), never the mapping, so a truncated file is an `Err`, not a signal. The check opens
//! the gate when the hash matches. A pak opened by [`PakReader::open`] starts with the gate open.
//!
//! Independently of the gate, every read `fstat`s the open handle (about 1 µs): a file seen shorter
//! or re-stamped since `open` logs one warning and is read through the handle from then on, even
//! with the gate open, so a pak cut in place under a running game is an `Err` on the cut entry,
//! not a `SIGBUS`. Views already served stay exposed.
//!
//! What the gate cannot cover: a view served while the gate was open reads the mapping directly
//! for as long as the asset lives, so a pak truncated or rewritten in place *after* that (by
//! another process: the engine itself only ever replaces a pak by rename) can still fault
//! (`SIGBUS`) or change bytes under a live `&[u8]`. On Windows [`PakReader::open`] denies other
//! writers while the pak is open (and the OS refuses to truncate a mapped file), so only POSIX
//! hosts carry this residue; it is the documented trade-off of zero-copy loading
//! (`docs/specs/12-assets.md` § 5). Android reads paks into owned buffers and never maps.
//!
//! Compressed entries of [`PARALLEL_LZ4_MIN_BLOCKS`] blocks or more decompress their blocks in
//! parallel on the compute pool (`regia_core::tasks`), straight into the output buffer.

use std::borrow::Cow;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use postcard;
use serde::{Deserialize, Serialize};

use crate::id::AssetId;
use crate::manifest::ManifestEntry;
use regia_core::id::TypePathHash;

/// Magic bytes at the start of every `.fpak` file.
pub const FPAK_MAGIC: [u8; 4] = *b"FPAK";

/// Current pak format version.
///
/// v2 (ADR-10539) adds [`PakEntry::hash`], a per-entry hash checked the first time the entry is
/// read. v1 paks still read: their entries decode with `hash == 0` ("not recorded").
pub const FPAK_VERSION: u32 = 2;

/// Oldest pak version this runtime reads ([`FPAK_VERSION`] is the newest).
pub const FPAK_MIN_VERSION: u32 = 1;

/// Error code (the start of a [`PakError::Corrupt`] reason) of an entry whose stored bytes do not
/// match the [`PakEntry::hash`] its table of contents records.
pub const PAK_ENTRY_CORRUPT: &str = "pak_entry_corrupt";

/// Asset data alignment inside a pak file.
pub const FPAK_BLOB_ALIGNMENT: u64 = 4096;

/// Block size for lz4_flex compression of individual asset blobs.
pub const FPAK_COMPRESS_BLOCK_SIZE: usize = 256 * 1024; // 256 KiB

/// Maximum ratio of an entry's declared (uncompressed) size to its stored compressed bytes.
///
/// Each block is individually capped at [`FPAK_COMPRESS_BLOCK_SIZE`] when it is decompressed, but
/// a chain of tiny, maximally-compressible blocks — a 256 KiB run of zeros stores in ~1043 bytes,
/// ~251:1 — would otherwise inflate to `N × 256 KiB` of memory from a few kilobytes on disk. Real
/// lz4-compressed game data sits below ~10:1, so this bounds the worst-case amplification to a
/// small, fixed multiple and turns a decompression bomb into an `Err`.
pub const FPAK_MAX_BLOCK_RATIO: usize = 64;

/// Largest output one compressed entry may declare. [`FPAK_MAX_BLOCK_RATIO`] bounds the output by the
/// stored bytes, which still lets a 256 MiB file ask for 16 GiB in one allocation. A game with larger
/// entries raises it with [`PakReader::set_max_entry_bytes`]; a reader of mods lowers it.
pub const FPAK_MAX_ENTRY_BYTES: u64 = 8 * 1024 * 1024 * 1024;

/// A compressed entry of at least this many blocks (2 MiB of output) decompresses its blocks in
/// parallel on the compute pool; a smaller one on the calling thread.
pub const PARALLEL_LZ4_MIN_BLOCKS: usize = 8;

/// Blocks per parallel decompression task (1 MiB of output).
const LZ4_BLOCKS_PER_TASK: usize = 4;

/// Flags field bits.
pub mod flags {
    /// Assets in this pak use lz4 block compression.
    pub const COMPRESSED: u32 = 1 << 0;
    /// The TOC itself is stored compressed (future-proof; not used in v1).
    pub const TOC_COMPRESSED: u32 = 1 << 1;
}

/// A single entry in the pak table of contents.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PakEntry {
    /// Asset id.
    pub id: AssetId,
    /// Reflect path hash of the cooked payload type.
    pub type_tag: TypePathHash,
    /// Byte offset from the start of the file to the asset data block.
    pub offset: u64,
    /// Uncompressed byte length of the asset payload.
    pub size: u64,
    /// Compressed byte length on disk (equal to `size` when stored uncompressed).
    pub compressed_size: u64,
    /// When compressed, the byte offset in the file of the block-offset table
    /// (packed u32 LE, one entry per 256 KiB block).  0 when stored uncompressed.
    pub block_table_offset: u64,
    /// [`pak_entry_hash`] of the entry's stored bytes (`offset..offset + compressed_size`: the
    /// payload of a raw entry, the block table and lz4 blocks of a compressed one), or 0 when not
    /// recorded (every v1 entry, and hand-built paks). [`PakReader`] checks a recorded hash the
    /// first time the entry is read and fails the read with [`PakError::Corrupt`]
    /// ([`PAK_ENTRY_CORRUPT`]) on a mismatch. Since v2 (ADR-10539).
    pub hash: u64,
}

/// The v1 table-of-contents entry: [`PakEntry`] without `hash` (postcard is positional, so a
/// v1 TOC decodes only through this shape).
#[derive(Serialize, Deserialize)]
struct PakEntryV1 {
    id: AssetId,
    type_tag: TypePathHash,
    offset: u64,
    size: u64,
    compressed_size: u64,
    block_table_offset: u64,
}

/// The v1 table of contents (entries without a hash).
#[derive(Serialize, Deserialize)]
struct PakTocV1 {
    entries: Vec<PakEntryV1>,
    manifest: Vec<ManifestEntry>,
    #[serde(default)]
    dependencies: Vec<String>,
}

impl From<PakTocV1> for PakToc {
    fn from(v1: PakTocV1) -> Self {
        Self {
            entries: v1
                .entries
                .into_iter()
                .map(|e| PakEntry {
                    id: e.id,
                    type_tag: e.type_tag,
                    offset: e.offset,
                    size: e.size,
                    compressed_size: e.compressed_size,
                    block_table_offset: e.block_table_offset,
                    hash: 0,
                })
                .collect(),
            manifest: v1.manifest,
            dependencies: v1.dependencies,
        }
    }
}

/// Decodes a table of contents written at pak `version` (already validated by
/// [`PakHeader::from_bytes`]): a v1 TOC gets `hash == 0` on every entry.
fn decode_toc(version: u32, bytes: &[u8]) -> Result<PakToc, PakError> {
    if version == 1 {
        postcard::from_bytes::<PakTocV1>(bytes)
            .map(PakToc::from)
            .map_err(PakError::TocDecode)
    } else {
        postcard::from_bytes(bytes).map_err(PakError::TocDecode)
    }
}

/// The per-entry hash a v2 pak records in [`PakEntry::hash`]: the first 8 bytes (little-endian)
/// of the blake3 hash of the entry's stored bytes.
///
/// 0 means "not recorded", so the one stored-bytes value in 2^64 whose hash prefix is 0 is simply
/// not checked.
#[must_use]
pub fn pak_entry_hash(stored: &[u8]) -> u64 {
    let digest = blake3::hash(stored);
    let mut prefix = [0u8; 8];
    prefix.copy_from_slice(&digest.as_bytes()[..8]);
    u64::from_le_bytes(prefix)
}

/// The table of contents stored at the end of a pak file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PakToc {
    /// Every asset stored in this pak.
    pub entries: Vec<PakEntry>,
    /// Path ↔ id manifest so `load_path` works from a pak.
    pub manifest: Vec<ManifestEntry>,
    /// List of pak file names this pak depends on. Mounting orders by it: every listed
    /// dependency mounts before this pak (matched by case-folded file name or stem; unmatched
    /// entries are ignored; the paks of a cycle keep the file-name order among themselves). Runtime
    /// chunk mounts keep the order too. spec 12 § 5.
    #[serde(default)]
    pub dependencies: Vec<String>,
}

/// The serde field-list fingerprint of the `.fpak` format (hashed by `cargo xtask check-formats`).
///
/// The header field list is derived from [`PakHeader`] itself — the one struct
/// [`PakHeader::from_bytes`] reads and [`encode_pak_header`] writes — not a handwritten list or a
/// second mirror struct. Adding a header field to the parser therefore changes this fingerprint
/// without touching a separate type. The table of contents is captured from [`PakToc`],
/// [`PakEntry`] and the manifest entry. `magic` and `version` are deliberately absent: they are
/// fixed identifiers validated against [`FPAK_MAGIC`] / [`FPAK_VERSION`], and the version is
/// tracked separately by `check-formats`.
pub fn pak_schema_fingerprint() -> String {
    regia_core::schema::join_field_lists(&[
        regia_core::schema::serde_field_names::<PakHeader>(),
        regia_core::schema::serde_field_names::<PakToc>(),
        regia_core::schema::serde_field_names::<PakEntry>(),
        regia_core::schema::serde_field_names::<crate::manifest::ManifestEntry>(),
    ])
}

/// The pak versions the reader migrates on load: v1 (its TOC decodes with `hash == 0`, "not
/// recorded"). [`upgrade_pak_bytes`] rewrites a v1 file as v2 without a re-cook; `regia cook`
/// writes v2.
pub fn pak_migration_sources() -> Vec<u32> {
    vec![1]
}

/// Rewrites the bytes of a pak of any readable version as the current version ([`FPAK_VERSION`]),
/// returning them unchanged when they are current already.
///
/// The data area (and so the header's content hash) is kept byte for byte; only the table of
/// contents is re-encoded, with [`PakEntry::hash`] computed for every entry from its stored bytes,
/// and the header's version and TOC length are rewritten. An entry whose range lies outside the
/// data area is an error, as when reading.
///
/// # Errors
///
/// What [`PakReader::from_bytes`] refuses (bad magic, an unreadable version, a corrupt TOC, an
/// out-of-bounds entry), or [`PakError::TocDecode`] when the new TOC cannot be encoded.
pub fn upgrade_pak_bytes(bytes: &[u8]) -> Result<Vec<u8>, PakError> {
    let header = PakHeader::from_bytes(bytes)?;
    let version = header_version(bytes);
    if version == FPAK_VERSION {
        return Ok(bytes.to_vec());
    }
    let mut toc = decode_toc(version, toc_slice(&header, bytes)?)?;
    // `toc_slice` succeeded, so the TOC offset is an in-bounds `usize`: the data area ends there.
    let toc_start = header.toc_offset as usize;
    for entry in &mut toc.entries {
        let range = entry_range(entry, toc_start)?;
        entry.hash = pak_entry_hash(&bytes[range]);
    }
    let toc_bytes = postcard::to_allocvec(&toc).map_err(PakError::TocDecode)?;
    let mut out = Vec::with_capacity(toc_start + toc_bytes.len());
    out.extend_from_slice(&bytes[..toc_start]);
    out.extend_from_slice(&toc_bytes);
    let encoded = PakHeader {
        toc_len: toc_bytes.len() as u64,
        ..header
    }
    .encode(FPAK_VERSION);
    out[..encoded.len()].copy_from_slice(&encoded);
    Ok(out)
}

/// The version word of a header [`PakHeader::from_bytes`] accepted (so at least 8 bytes long).
fn header_version(bytes: &[u8]) -> u32 {
    u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]])
}

/// The TOC bytes the header names, bounds-checked.
fn toc_slice<'a>(header: &PakHeader, bytes: &'a [u8]) -> Result<&'a [u8], PakError> {
    let oob = || PakError::TocOutOfBounds {
        toc_offset: header.toc_offset,
        toc_len: header.toc_len,
        file_len: bytes.len() as u64,
    };
    let start = usize::try_from(header.toc_offset).map_err(|_| oob())?;
    let len = usize::try_from(header.toc_len).map_err(|_| oob())?;
    let end = start.checked_add(len).ok_or_else(oob)?;
    bytes.get(start..end).ok_or_else(oob)
}

/// Errors that can occur reading a pak file.
#[derive(Debug, thiserror::Error)]
pub enum PakError {
    /// The file does not start with `FPAK` magic.
    #[error("not a regia pak file (bad magic)")]
    BadMagic,

    /// The pak version is not one this runtime reads ([`FPAK_MIN_VERSION`] to [`FPAK_VERSION`]):
    /// a newer file needs a newer engine.
    #[error("unsupported pak version {found} (supported: {supported})")]
    UnsupportedVersion {
        /// Version in the file.
        found: u32,
        /// Newest version this runtime reads ([`FPAK_VERSION`]).
        supported: u32,
    },

    /// The header sets a flag bit this runtime does not read (`TOC_COMPRESSED`, reserved for a
    /// later version, or an unknown bit): the file is not decoded under the wrong assumptions.
    #[error("unsupported pak flags {flags:#x} (this runtime reads: {supported:#x})")]
    UnsupportedFlags {
        /// Flags in the file.
        flags: u32,
        /// Flag bits this runtime reads.
        supported: u32,
    },

    /// The TOC could not be decoded from postcard.
    #[error("pak TOC decode error: {0}")]
    TocDecode(postcard::Error),

    /// Requested asset id is not in this pak.
    #[error("asset {0} not found in pak")]
    NotFound(AssetId),

    /// The content hash does not match (file may be corrupted). `PakReader::open` does not check
    /// the content hash today, so this is not produced by it; use `pak_verify` and `PakIntegrity`
    /// to detect a corrupted pak.
    #[error("pak content hash mismatch: expected {expected}, got {actual}")]
    HashMismatch {
        /// Expected hash from the header.
        expected: String,
        /// Computed hash.
        actual: String,
    },

    /// IO error.
    #[error("io error: {0}")]
    Io(#[from] io::Error),

    /// An entry's stored bytes are corrupt: a bad block table or lz4 block, a stored length that
    /// disagrees with the entry's layout, decompressed output of the wrong length, or (v2) stored
    /// bytes that do not match the entry's recorded [`PakEntry::hash`], whose `reason` starts with
    /// [`PAK_ENTRY_CORRUPT`].
    #[error("corrupt pak entry {id} in {path} at offset {offset}: {reason}")]
    Corrupt {
        /// Pak file (diagnostics).
        path: String,
        /// Asset id of the entry.
        id: AssetId,
        /// Byte offset of the entry's stored data in the file.
        offset: u64,
        /// What is wrong.
        reason: String,
    },

    /// The header's TOC range does not fit in the file (truncated or still being written), or starts
    /// inside the header.
    #[error("pak TOC [{toc_offset}..+{toc_len}) lies outside the {file_len}-byte file (truncated?)")]
    TocOutOfBounds {
        /// TOC offset from the header.
        toc_offset: u64,
        /// TOC length from the header.
        toc_len: u64,
        /// File length.
        file_len: u64,
    },

    /// Asset offset/size out of bounds.
    #[error("pak entry {id} has out-of-bounds range: offset={offset} size={size} file_len={file_len}")]
    OutOfBounds {
        /// Asset id.
        id: AssetId,
        /// Byte offset in the file.
        offset: u64,
        /// Byte length.
        size: u64,
        /// Total file length.
        file_len: u64,
    },

    /// The pak is sealed (encrypted, [`crate::pak_seal`]) and could not be unsealed: no content
    /// key, another project's key, or a corrupt or modified file.
    #[error("sealed pak: {0}")]
    Sealed(#[from] crate::pak_seal::SealError),
}

/// Parsed header of a pak file (memory-mapped or read from an Android asset).
///
/// This is the single source of truth for the pak header's *shape*: [`PakHeader::from_bytes`] reads
/// these fields and [`encode_pak_header`] writes them, and [`pak_schema_fingerprint`] derives its
/// field list from this struct, so a header-layout change (adding a field) changes the fingerprint
/// without editing a second type. The header's fixed `magic` and `version` words are validated by
/// [`PakHeader::from_bytes`] but are not shape fields (see [`pak_schema_fingerprint`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PakHeader {
    /// Raw flags from the header.
    pub flags: u32,
    /// Offset of the TOC section from the start of the file.
    pub toc_offset: u64,
    /// Byte length of the TOC section.
    pub toc_len: u64,
    /// blake3 hash of the content (everything before the TOC).
    pub content_hash: [u8; 32],
}

impl PakHeader {
    /// Parse a header from the first 60 bytes of a pak file.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, PakError> {
        if bytes.len() < 60 || bytes[..4] != FPAK_MAGIC {
            return Err(PakError::BadMagic);
        }
        let version = header_version(bytes);
        // A newer file needs a newer engine; v1 (no entry hashes) still reads, migrated on load
        // (`decode_toc`). Nothing older than v1 exists.
        if !(FPAK_MIN_VERSION..=FPAK_VERSION).contains(&version) {
            return Err(PakError::UnsupportedVersion {
                found: version,
                supported: FPAK_VERSION,
            });
        }
        let flags = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
        // v1 readers know one flag: a compressed TOC or an unknown bit
        // is refused here, not misread as a corrupt TOC or served under wrong assumptions.
        if flags & !flags::COMPRESSED != 0 {
            return Err(PakError::UnsupportedFlags {
                flags,
                supported: flags::COMPRESSED,
            });
        }
        let toc_offset = u64::from_le_bytes([
            bytes[12], bytes[13], bytes[14], bytes[15], bytes[16], bytes[17], bytes[18], bytes[19],
        ]);
        let toc_len = u64::from_le_bytes([
            bytes[20], bytes[21], bytes[22], bytes[23], bytes[24], bytes[25], bytes[26], bytes[27],
        ]);
        // Every reader comes through here, so a table that would overlap the header is refused in
        // this one place: the code behind it takes the header and the table as separate ranges.
        if toc_offset < 60 {
            return Err(PakError::TocOutOfBounds {
                toc_offset,
                toc_len,
                file_len: bytes.len() as u64,
            });
        }
        let content_hash = bytes[28..60].try_into().expect("slice is exactly 32 bytes"); // invariant: fixed-width slice
        Ok(Self {
            flags,
            // Already host order: `from_le_bytes` converted them (a second `from_le` swapped them
            // back on a big-endian host).
            toc_offset,
            toc_len,
            content_hash,
        })
    }

    /// Whether assets are lz4 block-compressed.
    pub fn is_compressed(&self) -> bool {
        self.flags & flags::COMPRESSED != 0
    }

    /// Encode this header (and the fixed magic/version words) into the 60-byte on-disk layout.
    ///
    /// The inverse of [`PakHeader::from_bytes`]. Both read and write the *same* [`PakHeader`]
    /// shape fields, so a field added to the struct forces both paths (and the fingerprint) to
    /// change together.
    pub fn encode(&self, version: u32) -> [u8; 60] {
        let mut out = [0u8; 60];
        out[..4].copy_from_slice(&FPAK_MAGIC);
        out[4..8].copy_from_slice(&version.to_le_bytes());
        out[8..12].copy_from_slice(&self.flags.to_le_bytes());
        out[12..20].copy_from_slice(&self.toc_offset.to_le_bytes());
        out[20..28].copy_from_slice(&self.toc_len.to_le_bytes());
        out[28..60].copy_from_slice(&self.content_hash);
        out
    }
}

/// The bytes behind a [`PakReader`]: a read-only file mapping (desktop) or an owned buffer
/// (Android `AAsset` reads, tests).
///
/// A mapped pak is never copied: an asset read touches only that asset's pages, so opening a
/// multi-gigabyte pak costs a TOC parse, not a full read (`docs/specs/12-assets.md` § 5).
enum PakBytes {
    /// `mmap` of the whole file. Paks are shipping files replaced by rename (a new inode), so a
    /// live mapping keeps the old file. A pak truncated in place is not prevented: see the
    /// module docs (zero-copy gate) and ADR-177 / ADR-285 for what is caught and what is not.
    Mapped(memmap2::Mmap),
    /// Bytes the caller already holds.
    Owned(Vec<u8>),
}

impl std::ops::Deref for PakBytes {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match self {
            Self::Mapped(map) => map,
            Self::Owned(bytes) => bytes,
        }
    }
}

/// Whether a [`PakReader`] may serve payloads as views of its file mapping (see the module docs).
///
/// A cheap clonable handle: the asset server hands a clone to the background integrity check,
/// which opens it once the pak's hash matches.
#[derive(Clone, Debug)]
pub struct ZeroCopyGate(Arc<AtomicBool>);

impl ZeroCopyGate {
    /// A gate in the given state.
    #[must_use]
    pub fn new(open: bool) -> Self {
        Self(Arc::new(AtomicBool::new(open)))
    }

    /// Whether views of the mapping may be served.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }

    /// Allows views of the mapping (the pak passed its whole-file check).
    pub fn open(&self) {
        self.0.store(true, Ordering::Release);
    }

    /// Serves copies read through the file handle from now on (already served views stay valid).
    pub fn close(&self) {
        self.0.store(false, Ordering::Release);
    }
}

/// An open pak file on desktop (memory-mapped) or Android (AAsset reference).
///
/// On desktop this holds an `mmap` of the file; on Android it wraps an
/// `AAsset` that `regia_platform` opens.
pub struct PakReader {
    /// The raw file bytes (mapped on desktop, read into memory from AAsset on Android).
    data: PakBytes,
    /// The file behind a mapped pak: reads go through it while [`Self::zero_copy`] is closed.
    file: Option<std::fs::File>,
    /// Whether payloads may be views of the mapping.
    zero_copy: ZeroCopyGate,
    /// The file's length and modification time when it was opened (`None` for owned bytes).
    opened: Option<(u64, Option<std::time::SystemTime>)>,
    /// Set (and never cleared) once the file is seen shorter or re-stamped: from then on every
    /// read goes through the file handle, whatever the gate says. Separate from the gate so the
    /// verify thread cannot reopen it.
    changed: std::sync::atomic::AtomicBool,
    /// Entry index by asset id (the TOC is a list; lookups are per asset read).
    index: std::collections::HashMap<AssetId, usize>,
    /// Largest declared output of one compressed entry ([`FPAK_MAX_ENTRY_BYTES`] by default).
    max_entry_bytes: u64,
    /// The file's format version (`FPAK_MIN_VERSION..=FPAK_VERSION`).
    version: u32,
    /// One bit per TOC entry: set once the entry's stored bytes matched its recorded hash, so a
    /// later read does not hash again (ADR-10539). Cleared when the file is seen changed on disk.
    verified: Box<[std::sync::atomic::AtomicU64]>,
    /// How many entry hashes this reader has computed (diagnostics and tests).
    entry_hashes: std::sync::atomic::AtomicU64,
    /// Parsed table of contents.
    pub toc: PakToc,
    /// Header fields.
    pub header: PakHeader,
    /// File path for diagnostics.
    pub path: String,
}

impl PakReader {
    /// Open a `.fpak` file from a path (desktop: `memmap2`, no copy).
    ///
    /// Only the header and the TOC are read here; asset bytes are paged in on first access.
    ///
    /// # Note
    ///
    /// On Android, prefer [`PakReader::from_bytes`] which is fed by
    /// `regia_platform` AAsset reads.
    ///
    /// A sealed pak ([`crate::pak_seal`]) is read whole and unsealed in memory with the active
    /// content key ([`crate::pak_seal::active_content_key`]); it is then served from owned bytes,
    /// not a mapping.
    pub fn open(path: &Path) -> Result<Self, PakError> {
        Self::open_keyed(path, None)
    }

    /// [`Self::open`] with an explicit content key for a sealed pak (`None`: a sealed pak fails
    /// with [`crate::pak_seal::SealError::NoKey`]). A plain pak opens as with [`Self::open`].
    ///
    /// # Errors
    ///
    /// As [`Self::open`].
    pub fn open_with_key(path: &Path, key: Option<&crate::pak_seal::ContentKey>) -> Result<Self, PakError> {
        Self::open_keyed(path, Some(key))
    }

    /// `key`: `None` uses the active key, `Some(k)` uses `k` (which may be none).
    fn open_keyed(path: &Path, key: Option<Option<&crate::pak_seal::ContentKey>>) -> Result<Self, PakError> {
        let _span = tracing::info_span!("pak_open").entered();
        let opened = open_for_mapping(path);
        crate::access_trace::note_io(path, &opened);
        let file = opened?;
        let file_len = file.metadata()?.len();
        if file_len < 60 {
            return Err(PakError::BadMagic);
        }
        if crate::pak_seal::is_sealed(&read_file_at(&file, 0, 8)?) {
            let len = usize::try_from(file_len).map_err(|_| crate::pak_seal::SealError::TooLarge)?;
            let sealed = read_file_at(&file, 0, len)?;
            let plain = match key {
                None => unseal_active(&sealed)?,
                Some(Some(k)) => crate::pak_seal::unseal(&sealed, k)?,
                Some(None) => return Err(crate::pak_seal::SealError::NoKey.into()),
            };
            return Self::parse(PakBytes::Owned(plain), &path.display().to_string());
        }

        // SAFETY: `memmap2::Mmap::map` is sound as long as nothing modifies or truncates the file
        // while the mapping (or a `&[u8]` borrowed from it) is alive. The mapping is read-only and
        // lives exactly as long as this reader; every slice taken from it is bounds-checked
        // against the length seen here. The engine never writes a pak in place: the writer and
        // reloads replace a pak by rename, which leaves this mapping on the old inode. Against
        // another process: on Windows the handle denies other writers (`open_for_mapping`) and
        // the OS refuses to truncate a mapped file; on POSIX nothing can enforce it, so every read
        // `fstat`s the handle and copies through it once the file changed or while the zero-copy
        // gate is closed (`stored`). The residue — a view served earlier, then the file cut or
        // rewritten in place by another process — is the trade-off of zero-copy loading, stated
        // in the module docs (ADR-177 / ADR-285 accept it; never cut or overwrite a mounted pak).
        #[allow(unsafe_code)]
        let mmap = unsafe { memmap2::Mmap::map(&file)? };
        let opened = file.metadata()?.modified().ok();
        let mut reader = Self::parse(PakBytes::Mapped(mmap), &path.display().to_string())?;
        reader.opened = Some((file_len, opened));
        reader.file = Some(file);
        Ok(reader)
    }

    /// Whether payloads are served as views of the mapping now: always for owned bytes; for a
    /// mapped pak, while its [`ZeroCopyGate`] is open.
    ///
    /// A mapped pak whose file changed on disk since it was opened (a different length, or a new
    /// modification time) is detected here by an `fstat` of the open handle (about 1 µs); it
    /// warns once and from then on never serves views, so a truncated entry is a
    /// [`PakError::Corrupt`] instead of a `SIGBUS`. Views served earlier stay exposed.
    #[must_use]
    pub fn zero_copy(&self) -> bool {
        self.file_for_reads().is_none()
    }

    /// The file handle to read through, or `None` to borrow the mapping: the handle while the
    /// gate is closed or the file changed on disk.
    fn file_for_reads(&self) -> Option<&std::fs::File> {
        use std::sync::atomic::Ordering;
        let file = self.file.as_ref()?;
        if !self.changed.load(Ordering::Acquire)
            && let (Some((len, mtime)), Ok(now)) = (self.opened, file.metadata())
        {
            let moved = now.len() != len || now.modified().ok() != mtime;
            if moved && !self.changed.swap(true, Ordering::AcqRel) {
                // Bytes checked before the change prove nothing about the file now: every entry
                // with a recorded hash is checked again on its next read.
                for word in &*self.verified {
                    word.store(0, Ordering::Release);
                }
                tracing::warn!(
                    target: "regia_asset",
                    path = %self.path,
                    "pak changed on disk while open: reading through the file instead of the mapping"
                );
            }
        }
        (self.changed.load(Ordering::Acquire) || !self.zero_copy.is_open()).then_some(file)
    }

    /// Opens or closes this pak's [`ZeroCopyGate`].
    pub fn set_zero_copy(&self, on: bool) {
        if on {
            self.zero_copy.open();
        } else {
            self.zero_copy.close();
        }
    }

    /// A handle to this pak's [`ZeroCopyGate`] (for the integrity check that opens it).
    #[must_use]
    pub fn zero_copy_gate(&self) -> ZeroCopyGate {
        self.zero_copy.clone()
    }

    /// Parse a pak from in-memory bytes (used on Android where the asset is
    /// read into memory by `regia_platform`).
    ///
    /// Sealed bytes ([`crate::pak_seal`]) are unsealed first with the active content key.
    pub fn from_bytes(data: Vec<u8>, path: &str, _file_len: u64) -> Result<Self, PakError> {
        if crate::pak_seal::is_sealed(&data) {
            let plain = unseal_active(&data)?;
            return Self::parse(PakBytes::Owned(plain), path);
        }
        Self::parse(PakBytes::Owned(data), path)
    }

    /// Whether the pak is served from a file mapping (no resident copy of the file).
    #[must_use]
    pub fn is_mapped(&self) -> bool {
        matches!(self.data, PakBytes::Mapped(_))
    }

    /// Size of the pak in bytes.
    #[must_use]
    pub fn len_bytes(&self) -> u64 {
        self.data.len() as u64
    }

    /// The TOC entry of `id`.
    #[must_use]
    pub fn entry(&self, id: AssetId) -> Option<&PakEntry> {
        self.index.get(&id).map(|&i| &self.toc.entries[i])
    }

    /// The pak's format version ([`FPAK_MIN_VERSION`] to [`FPAK_VERSION`]).
    #[must_use]
    pub fn version(&self) -> u32 {
        self.version
    }

    /// How many entry hashes ([`PakEntry::hash`]) this reader has computed. An entry with a
    /// recorded hash is hashed on its first read only; a v1 entry (hash 0) never is.
    #[must_use]
    pub fn entry_hashes_computed(&self) -> u64 {
        self.entry_hashes.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Whether `id`'s stored bytes have matched its recorded hash on an earlier read (false for an
    /// entry without a recorded hash, an unread entry, and an id not in this pak).
    #[must_use]
    pub fn entry_verified(&self, id: AssetId) -> bool {
        self.index.get(&id).is_some_and(|&slot| self.is_verified(slot))
    }

    fn is_verified(&self, slot: usize) -> bool {
        // Once the file has been seen changing in place on disk, never trust a cached bit: every
        // subsequent read must re-hash the bytes read from the file handle (ADR-16585).
        if self.changed.load(Ordering::Acquire) {
            return false;
        }
        self.verified
            .get(slot / 64)
            .is_some_and(|word| word.load(Ordering::Acquire) & (1 << (slot % 64)) != 0)
    }

    /// The TOC slot and entry of `id`.
    fn slot(&self, id: AssetId) -> Result<(usize, &PakEntry), PakError> {
        let &slot = self.index.get(&id).ok_or(PakError::NotFound(id))?;
        Ok((slot, &self.toc.entries[slot]))
    }

    /// Checks `stored` (the bytes of the entry at `slot`) against its recorded hash on the entry's
    /// first read, and records a match in the bitset so later reads skip the hash (ADR-10539).
    /// An entry without a recorded hash (every v1 entry) is not checked. Once the backing file has
    /// been observed changing in place (`changed`), the bitset is never trusted or updated so
    /// repeated in-place edits remain checked on every read (ADR-16585).
    fn check_entry(&self, slot: usize, entry: &PakEntry, stored: &[u8]) -> Result<(), PakError> {
        if entry.hash == 0 || self.is_verified(slot) {
            return Ok(());
        }
        let _span = tracing::trace_span!("pak_entry_hash", bytes = stored.len()).entered();
        self.entry_hashes.fetch_add(1, Ordering::Relaxed);
        let actual = pak_entry_hash(stored);
        if actual != entry.hash {
            return Err(PakError::Corrupt {
                path: self.path.clone(),
                id: entry.id,
                offset: entry.offset,
                reason: format!(
                    "{PAK_ENTRY_CORRUPT}: the {} stored bytes hash to {actual:016x}, the table of contents records {:016x}",
                    stored.len(),
                    entry.hash
                ),
            });
        }
        if !self.changed.load(Ordering::Acquire)
            && let Some(word) = self.verified.get(slot / 64)
        {
            word.fetch_or(1 << (slot % 64), Ordering::AcqRel);
        }
        Ok(())
    }

    /// Hint the OS to start reading `id`'s stored bytes (`madvise(WILLNEED)` on a mapped pak).
    ///
    /// Streaming calls this for the next assets of a load set so the page cache fills while the
    /// current asset decodes. A no-op for owned bytes and on non-Unix platforms. Returns the
    /// number of stored bytes the hint covers.
    pub fn prefetch(&self, id: AssetId) -> Result<u64, PakError> {
        let entry = self.entry(id).ok_or(PakError::NotFound(id))?;
        let range = entry_range(entry, self.data.len())?;
        #[cfg(unix)]
        if let PakBytes::Mapped(map) = &self.data
            && !range.is_empty()
        {
            // Advice only: a failure leaves the read path unchanged.
            let _ = map.advise_range(memmap2::Advice::WillNeed, range.start, range.len());
        }
        Ok(range.len() as u64)
    }

    fn parse(data: PakBytes, path: &str) -> Result<Self, PakError> {
        if data.len() < 60 {
            return Err(PakError::BadMagic);
        }
        let header = PakHeader::from_bytes(&data)?;
        let version = header_version(&data);

        // The whole-file content hash is checked in the background (`pak_verify`, ADR-8810); a v2
        // entry's own hash is checked on its first read (`check_entry`, ADR-10539).

        // Read TOC (checked arithmetic: a hostile header must not overflow or overrun the file).
        let toc_oob = || PakError::TocOutOfBounds {
            toc_offset: header.toc_offset,
            toc_len: header.toc_len,
            file_len: data.len() as u64,
        };
        let toc_start = usize::try_from(header.toc_offset).map_err(|_| toc_oob())?;
        let toc_len = usize::try_from(header.toc_len).map_err(|_| toc_oob())?;
        let toc_end = toc_start.checked_add(toc_len).ok_or_else(toc_oob)?;
        if toc_end > data.len() {
            return Err(toc_oob());
        }
        let mut toc = decode_toc(version, &data[toc_start..toc_end])?;
        crate::manifest::rebrand_type_paths(&mut toc.manifest);

        // Validate all entries are in bounds (offset + size arithmetic is checked so a hostile
        // TOC cannot overflow or reach past the end of the file).
        for entry in &toc.entries {
            let end = entry
                .offset
                .checked_add(entry.compressed_size)
                .ok_or(PakError::OutOfBounds {
                    id: entry.id,
                    offset: entry.offset,
                    size: entry.compressed_size,
                    file_len: header.toc_offset,
                })?;
            if end > header.toc_offset || entry.offset > header.toc_offset {
                return Err(PakError::OutOfBounds {
                    id: entry.id,
                    offset: entry.offset,
                    size: entry.compressed_size,
                    file_len: header.toc_offset,
                });
            }
        }
        // First entry wins on a duplicated id, matching the linear search this index replaced.
        let mut index = std::collections::HashMap::with_capacity(toc.entries.len());
        for (i, entry) in toc.entries.iter().enumerate() {
            index.entry(entry.id).or_insert(i);
        }
        let verified = (0..toc.entries.len().div_ceil(64))
            .map(|_| std::sync::atomic::AtomicU64::new(0))
            .collect();

        Ok(Self {
            data,
            file: None,
            zero_copy: ZeroCopyGate::new(true),
            opened: None,
            changed: std::sync::atomic::AtomicBool::new(false),
            index,
            max_entry_bytes: FPAK_MAX_ENTRY_BYTES,
            version,
            verified,
            entry_hashes: std::sync::atomic::AtomicU64::new(0),
            toc,
            header,
            path: path.to_string(),
        })
    }

    /// The stored bytes of `entry` (`range`, validated): borrowed from the pak's bytes, or read
    /// through the file handle while the zero-copy gate is closed, so a file truncated under
    /// the game is an error here instead of a `SIGBUS` on the mapping.
    fn stored(&self, entry: &PakEntry, range: std::ops::Range<usize>) -> Result<Cow<'_, [u8]>, PakError> {
        match self.file_for_reads() {
            Some(file) => read_file_at(file, range.start as u64, range.len())
                .map(Cow::Owned)
                .map_err(|e| PakError::Corrupt {
                    path: self.path.clone(),
                    id: entry.id,
                    offset: entry.offset,
                    reason: format!("stored bytes unreadable ({e}): the file was truncated or changed"),
                }),
            _ => Ok(Cow::Borrowed(&self.data[range])),
        }
    }

    /// Sets the largest output one compressed entry may declare ([`FPAK_MAX_ENTRY_BYTES`] by default).
    /// Past it [`Self::read_decompressed`] answers [`PakError::Corrupt`] before allocating anything.
    pub fn set_max_entry_bytes(&mut self, max: u64) {
        self.max_entry_bytes = max;
    }

    /// Read the raw (possibly compressed) stored bytes for an asset.
    ///
    /// Goes through the same check as every other read: a borrow of the mapping while the
    /// [`ZeroCopyGate`] is open and the file is unchanged on disk, otherwise a copy read through
    /// the file handle, so a pak truncated under the reader is a [`PakError::Corrupt`], never a
    /// `SIGBUS`.
    pub fn read_raw(&self, id: AssetId) -> Result<Cow<'_, [u8]>, PakError> {
        let result = self.read_raw_inner(id);
        crate::access_trace::note_pak(&self.path, id, &result);
        result
    }

    fn read_raw_inner(&self, id: AssetId) -> Result<Cow<'_, [u8]>, PakError> {
        let (slot, entry) = self.slot(id)?;
        let range = entry_range(entry, self.data.len())?;
        let stored = self.stored(entry, range)?;
        self.check_entry(slot, entry, &stored)?;
        Ok(stored)
    }

    /// Read and decompress an asset's payload (if compressed).
    ///
    /// An entry is compressed exactly when it has a block table (`block_table_offset != 0`; the
    /// writer puts the table at the entry's offset). `size == compressed_size` is *not* a marker:
    /// a compressed entry's block table plus lz4 blocks can store exactly as many bytes as it
    /// decompresses to, and reading that as raw returned the block table instead of the asset
    /// (a `Cooked(BadMagic)` on the terrain index). Corrupt data is a [`PakError::Corrupt`] naming
    /// the entry and its offset, and the output is always exactly `size` bytes.
    ///
    /// An entry of many lz4 blocks decompresses on the compute pool: do not call this (or
    /// [`Self::read_shared`]) while holding a lock that another compute task may take (ADR-303).
    pub fn read_decompressed(&self, id: AssetId) -> Result<Vec<u8>, PakError> {
        let result = self.read_decompressed_inner(id);
        crate::access_trace::note_pak(&self.path, id, &result);
        result
    }

    fn read_decompressed_inner(&self, id: AssetId) -> Result<Vec<u8>, PakError> {
        let (slot, entry) = self.slot(id)?;
        if let Some(range) = self.uncompressed_range(id)? {
            let stored = self.stored(entry, range)?;
            self.check_entry(slot, entry, &stored)?;
            return Ok(stored.into_owned());
        }
        let raw = self.stored(entry, entry_range(entry, self.data.len())?)?;
        // The hash covers the stored bytes (block table and blocks), so a corrupt entry fails
        // here, before any block is decoded.
        self.check_entry(slot, entry, &raw)?;
        let corrupt = |reason: String| PakError::Corrupt {
            path: self.path.clone(),
            id,
            offset: entry.offset,
            reason,
        };
        if entry.block_table_offset != entry.offset {
            return Err(corrupt(format!(
                "block table at {} is not at the entry start",
                entry.block_table_offset
            )));
        }
        if entry.size > self.max_entry_bytes {
            return Err(corrupt(format!(
                "declares {} bytes of output, over this reader's limit of {}",
                entry.size, self.max_entry_bytes
            )));
        }
        let size = usize::try_from(entry.size).map_err(|_| out_of_bounds(entry, self.data.len()))?;
        let num_blocks = size.div_ceil(FPAK_COMPRESS_BLOCK_SIZE);
        // The block-offset table (one u32 per block) must fit in the stored bytes, so the number
        // of blocks — and therefore the total output — is bounded by the stored data, never by the
        // attacker-declared `size` alone.
        let table_len = num_blocks
            .checked_mul(4)
            .ok_or_else(|| out_of_bounds(entry, self.data.len()))?;
        if table_len > raw.len() {
            return Err(corrupt(format!(
                "block offset table ({num_blocks} blocks) overruns the {} stored bytes",
                raw.len()
            )));
        }
        let table_bytes = &raw[..table_len];
        let compressed_area = &raw[table_len..];

        // Reject a decompression bomb before allocating any output beyond one block: the summed
        // declared (prepended) uncompressed length of every block must not exceed
        // [`FPAK_MAX_BLOCK_RATIO`] × the stored compressed bytes. Each block is individually capped
        // (see [`decompress_block_into`]), but `N` such blocks would still inflate to `N ×
        // [`FPAK_COMPRESS_BLOCK_SIZE`]`. This pre-pass also validates every block range up front,
        // so a hostile offset table is rejected before any decompression runs.
        let mut declared_total = 0usize;
        for i in 0..num_blocks {
            let compressed = block_slice(table_bytes, compressed_area, i, num_blocks).map_err(corrupt)?;
            let declared = prepended_len(compressed, i).map_err(corrupt)?;
            declared_total = declared_total.saturating_add(declared);
        }
        if declared_total > compressed_area.len().saturating_mul(FPAK_MAX_BLOCK_RATIO) {
            return Err(corrupt(format!(
                "declared output {declared_total} bytes exceeds {FPAK_MAX_BLOCK_RATIO}x the {} stored compressed bytes",
                compressed_area.len()
            )));
        }
        if declared_total != size {
            return Err(corrupt(format!(
                "blocks declare {declared_total} bytes, the entry {size}"
            )));
        }

        // `declared_total == size` and the ratio cap above bound the allocation by the stored data.
        // Every block but the last holds exactly one full block of output, so block `i`
        // decompresses straight into `out[i * BLOCK..]`. A zeroed allocation this large is fresh
        // zero pages from the OS (no memset); the decompressing threads fault them in.
        let mut out = vec![0u8; size];
        let decode = |first: usize, chunk: &mut [u8]| -> Result<(), String> {
            for (j, dst) in chunk.chunks_mut(FPAK_COMPRESS_BLOCK_SIZE).enumerate() {
                let i = first + j;
                let compressed = block_slice(table_bytes, compressed_area, i, num_blocks)?;
                decompress_block_into(compressed, i, dst)?;
            }
            Ok(())
        };
        if num_blocks >= PARALLEL_LZ4_MIN_BLOCKS {
            let _span = tracing::info_span!("pak_lz4_parallel", blocks = num_blocks).entered();
            regia_core::tasks::par_chunks_mut(
                &mut out,
                FPAK_COMPRESS_BLOCK_SIZE * LZ4_BLOCKS_PER_TASK,
                |task, chunk| decode(task * LZ4_BLOCKS_PER_TASK, chunk),
            )
            .into_iter()
            .collect::<Result<(), String>>()
            .map_err(corrupt)?;
        } else {
            decode(0, &mut out).map_err(corrupt)?;
        }
        Ok(out)
    }

    /// [`Self::read_decompressed`] without copying an entry stored uncompressed.
    ///
    /// An uncompressed entry (BC7/KTX2 texture payloads, which lz4 cannot shrink) is served as a
    /// mapped [`PakPayload`] (a range of this pak's bytes): the payload holds an `Arc` to the
    /// reader, so the mapping outlives every borrow even when the caller drops its own handle or a
    /// reload mounts a replacement pak. A compressed entry decompresses into an owned buffer
    /// exactly as [`Self::read_decompressed`] does.
    ///
    /// # Errors
    ///
    /// The same as [`Self::read_decompressed`].
    ///
    /// While the pak's [`ZeroCopyGate`] is closed, an uncompressed entry is copied through the
    /// file handle instead (an owned payload; see the module docs).
    pub fn read_shared(self: &Arc<Self>, id: AssetId) -> Result<PakPayload, PakError> {
        let result = self.read_shared_inner(id);
        crate::access_trace::note_pak(&self.path, id, &result);
        result
    }

    fn read_shared_inner(self: &Arc<Self>, id: AssetId) -> Result<PakPayload, PakError> {
        match self.uncompressed_range(id)? {
            Some(range) if self.zero_copy() => {
                let (slot, entry) = self.slot(id)?;
                self.check_entry(slot, entry, &self.data[range.clone()])?;
                Ok(PakPayload {
                    owner: PayloadOwner::Mapped(Arc::clone(self)),
                    range,
                })
            }
            Some(_) | None => self.read_decompressed_inner(id).map(PakPayload::from),
        }
    }

    /// The validated stored range of `id` when it is stored uncompressed (no block table), or
    /// `None` for a compressed entry.
    fn uncompressed_range(&self, id: AssetId) -> Result<Option<std::ops::Range<usize>>, PakError> {
        let entry = self.entry(id).ok_or(PakError::NotFound(id))?;
        if entry.block_table_offset != 0 {
            return Ok(None);
        }
        if entry.compressed_size != entry.size {
            return Err(PakError::Corrupt {
                path: self.path.clone(),
                id,
                offset: entry.offset,
                reason: format!(
                    "stored uncompressed but declares {} bytes over {} stored",
                    entry.size, entry.compressed_size
                ),
            });
        }
        entry_range(entry, self.data.len()).map(Some)
    }

    /// Load the path ↔ id manifest from this pak's TOC.
    pub fn manifest(&self) -> &[ManifestEntry] {
        &self.toc.manifest
    }

    /// Check whether an asset id exists in this pak.
    pub fn contains(&self, id: AssetId) -> bool {
        self.index.contains_key(&id)
    }
}

/// Shared, immutable bytes: a range of a pak's own bytes (an entry stored uncompressed, read by
/// [`PakReader::read_shared`] without a copy) or of an owned buffer (a decompressed entry, a
/// cooked-cache file).
///
/// Dereferences to the bytes. Cloning and [`Self::slice`] / [`Self::subslice`] share the owner
/// (an `Arc` bump, never a copy), so a cooked texture and every mip level cut from it point into
/// the same mapping. A mapped payload keeps its [`PakReader`] — and so the file mapping — alive
/// until the last view of it drops. Serializes exactly like a `Vec<u8>`.
#[derive(Clone)]
pub struct PakPayload {
    owner: PayloadOwner,
    range: std::ops::Range<usize>,
}

#[derive(Clone)]
enum PayloadOwner {
    /// An owned buffer.
    Owned(Arc<Vec<u8>>),
    /// The pak the bytes live in (the mapped file on desktop).
    Mapped(Arc<PakReader>),
}

impl PakPayload {
    /// No bytes. Assigning it over a view drops that view's share of its owner, the way
    /// `*level = Vec::new()` freed an owned level: `*level = PakPayload::empty()` (or
    /// `PakPayload::default()`).
    #[must_use]
    pub fn empty() -> Self {
        Self::from(Vec::new())
    }

    /// Whether the bytes are served from a pak itself (no copy).
    #[must_use]
    pub fn is_mapped(&self) -> bool {
        matches!(self.owner, PayloadOwner::Mapped(_))
    }

    /// The bytes as an owned buffer: moved out when this is the only view of a whole owned
    /// buffer, copied otherwise.
    #[must_use]
    pub fn into_vec(self) -> Vec<u8> {
        match self.owner {
            PayloadOwner::Owned(buffer) if self.range == (0..buffer.len()) => {
                Arc::try_unwrap(buffer).unwrap_or_else(|shared| shared[self.range.clone()].to_vec())
            }
            PayloadOwner::Owned(buffer) => buffer[self.range].to_vec(),
            PayloadOwner::Mapped(pak) => pak.data[self.range].to_vec(),
        }
    }

    /// `range` of these bytes (relative to them) as a view sharing the same owner, or `None`
    /// when it is out of bounds.
    #[must_use]
    pub fn slice(&self, range: std::ops::Range<usize>) -> Option<Self> {
        if range.start > range.end || range.end > self.range.len() {
            return None;
        }
        Some(Self {
            owner: self.owner.clone(),
            range: self.range.start + range.start..self.range.start + range.end,
        })
    }

    /// The view of `inner` — a slice borrowed from these very bytes (a field a decoder borrowed
    /// out of them) — sharing the same owner, or `None` when `inner` does not lie inside them.
    #[must_use]
    pub fn subslice(&self, inner: &[u8]) -> Option<Self> {
        let outer = self.as_ptr() as usize;
        let at = (inner.as_ptr() as usize).checked_sub(outer)?;
        self.slice(at..at.checked_add(inner.len())?)
    }
}

impl Default for PakPayload {
    fn default() -> Self {
        Self::empty()
    }
}

impl From<Vec<u8>> for PakPayload {
    fn from(bytes: Vec<u8>) -> Self {
        let range = 0..bytes.len();
        Self {
            owner: PayloadOwner::Owned(Arc::new(bytes)),
            range,
        }
    }
}

impl From<&[u8]> for PakPayload {
    fn from(bytes: &[u8]) -> Self {
        Self::from(bytes.to_vec())
    }
}

impl std::ops::Deref for PakPayload {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match &self.owner {
            PayloadOwner::Owned(buffer) => &buffer[self.range.clone()],
            PayloadOwner::Mapped(pak) => &pak.data[self.range.clone()],
        }
    }
}

impl AsRef<[u8]> for PakPayload {
    fn as_ref(&self) -> &[u8] {
        self
    }
}

impl std::borrow::Borrow<[u8]> for PakPayload {
    fn borrow(&self) -> &[u8] {
        self
    }
}

impl std::fmt::Debug for PakPayload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.owner {
            PayloadOwner::Owned(_) => f.debug_struct("Owned").field("len", &self.range.len()).finish(),
            PayloadOwner::Mapped(pak) => f
                .debug_struct("Mapped")
                .field("pak", &pak.path)
                .field("range", &self.range)
                .finish(),
        }
    }
}

impl PartialEq for PakPayload {
    fn eq(&self, other: &Self) -> bool {
        **self == **other
    }
}

impl Eq for PakPayload {}

impl std::hash::Hash for PakPayload {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        (**self).hash(state);
    }
}

impl PartialEq<[u8]> for PakPayload {
    fn eq(&self, other: &[u8]) -> bool {
        **self == *other
    }
}

impl PartialEq<&[u8]> for PakPayload {
    fn eq(&self, other: &&[u8]) -> bool {
        **self == **other
    }
}

impl PartialEq<Vec<u8>> for PakPayload {
    fn eq(&self, other: &Vec<u8>) -> bool {
        **self == **other
    }
}

impl PartialEq<PakPayload> for Vec<u8> {
    fn eq(&self, other: &PakPayload) -> bool {
        **self == **other
    }
}

impl PartialEq<PakPayload> for [u8] {
    fn eq(&self, other: &PakPayload) -> bool {
        *self == **other
    }
}

impl Serialize for PakPayload {
    /// The same encoding as the `Vec<u8>` it replaces (a sequence of bytes), so cooked files
    /// written before and after are identical.
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        (**self).serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for PakPayload {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Vec::<u8>::deserialize(deserializer).map(Self::from)
    }
}

/// Decompress one size-prepended lz4 block into `dst`, which must be exactly the block's output.
///
/// [`prepended_len`] rejects a prepended (little-endian `u32`) uncompressed length above
/// [`FPAK_COMPRESS_BLOCK_SIZE`], and a length other than `dst.len()` is an error before any
/// decoding: the output buffer was sized from the entry, never from a block's own claim, so a
/// hostile block cannot make the reader allocate. The writer never emits a block larger than one
/// [`FPAK_COMPRESS_BLOCK_SIZE`] chunk.
fn decompress_block_into(compressed: &[u8], block_index: usize, dst: &mut [u8]) -> Result<(), String> {
    let declared = prepended_len(compressed, block_index)?;
    if declared != dst.len() {
        return Err(format!(
            "block {block_index} decompressed to {declared} bytes, expected {}",
            dst.len()
        ));
    }
    let written = lz4_flex::block::decompress_into(&compressed[4..], dst).map_err(|e| e.to_string())?;
    if written != dst.len() {
        return Err(format!(
            "block {block_index} decompressed to {written} bytes, expected {}",
            dst.len()
        ));
    }
    Ok(())
}

/// `FILE_SHARE_READ | FILE_SHARE_DELETE` (Win32 `CreateFileW` share flags): others may read,
/// rename or delete a mapped pak, but not open it for writing.
#[cfg(windows)]
const PAK_SHARE_MODE: u32 = 0x1 | 0x4;

/// Unseals with [`crate::pak_seal::active_content_key`].
fn unseal_active(sealed: &[u8]) -> Result<Vec<u8>, PakError> {
    let key = crate::pak_seal::active_content_key().ok_or(crate::pak_seal::SealError::NoKey)?;
    Ok(crate::pak_seal::unseal(sealed, &key)?)
}

/// Opens a pak read-only for [`PakReader::open`]. On Windows the handle withholds
/// `FILE_SHARE_WRITE`, so no other process can open the file for writing while it is mapped (the
/// share mode still allows reading, renaming and deleting it, as the default one did); POSIX has
/// no mandatory write lock, so elsewhere this is a plain read-only open.
fn open_for_mapping(path: &Path) -> io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        options.share_mode(PAK_SHARE_MODE);
    }
    options.open(path)
}

/// Reads exactly `len` bytes at `offset` through `file` (no mapping): a short file is an
/// `UnexpectedEof` error.
fn read_file_at(file: &std::fs::File, offset: u64, len: usize) -> io::Result<Vec<u8>> {
    // The table-of-contents length is not trusted: a file truncated under us must fail here,
    // before an allocation sized by an entry that is no longer on disk.
    let on_disk = file.metadata()?.len();
    let end = offset
        .checked_add(len as u64)
        .ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof))?;
    if end > on_disk {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    let mut buf = vec![0u8; len];
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt as _;
        file.read_exact_at(&mut buf, offset)?;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt as _;
        let mut done = 0;
        while done < len {
            match file.seek_read(&mut buf[done..], offset + done as u64) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(n) => done += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (file, offset, &mut buf);
        Err(io::ErrorKind::Unsupported.into())
    }
    #[cfg(any(unix, windows))]
    Ok(buf)
}

/// Read a block's prepended (little-endian `u32`) uncompressed length and enforce the per-block
/// cap. Shared by [`read_decompressed`]'s pre-pass and [`decompress_block_into`] so both reject a
/// hostile length with the same message, before any allocation.
fn prepended_len(compressed: &[u8], block_index: usize) -> Result<usize, String> {
    let declared = match compressed.get(..4) {
        Some(b) => u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize,
        None => {
            return Err(format!(
                "block {block_index} is too short to hold a prepended length"
            ));
        }
    };
    if declared > FPAK_COMPRESS_BLOCK_SIZE {
        return Err(format!(
            "block {block_index} declares {declared} bytes, exceeding the {FPAK_COMPRESS_BLOCK_SIZE}-byte block cap"
        ));
    }
    Ok(declared)
}

/// The in-bounds byte range of block `i` within `compressed_area`, read from the block-offset
/// table. Returns an error (rather than panicking) when the offsets point outside the stored data.
fn block_slice<'a>(
    table_bytes: &[u8],
    compressed_area: &'a [u8],
    i: usize,
    num_blocks: usize,
) -> Result<&'a [u8], String> {
    let read = |idx: usize| {
        let base = idx * 4;
        u32::from_le_bytes([
            table_bytes[base],
            table_bytes[base + 1],
            table_bytes[base + 2],
            table_bytes[base + 3],
        ]) as usize
    };
    let block_start = read(i);
    let next_start = if i + 1 < num_blocks {
        read(i + 1)
    } else {
        compressed_area.len()
    };
    compressed_area
        .get(block_start..next_start)
        .ok_or_else(|| format!("block {i} range [{block_start}..{next_start}) overruns the stored data"))
}

/// The in-bounds byte range of an entry within the mapped file, or an [`PakError::OutOfBounds`].
fn entry_range(entry: &PakEntry, data_len: usize) -> Result<std::ops::Range<usize>, PakError> {
    let start = usize::try_from(entry.offset).map_err(|_| out_of_bounds(entry, data_len))?;
    let len = usize::try_from(entry.compressed_size).map_err(|_| out_of_bounds(entry, data_len))?;
    let end = start
        .checked_add(len)
        .ok_or_else(|| out_of_bounds(entry, data_len))?;
    if end > data_len {
        return Err(out_of_bounds(entry, data_len));
    }
    Ok(start..end)
}

/// A [`PakError::OutOfBounds`] for a corrupt or hostile entry.
fn out_of_bounds(entry: &PakEntry, data_len: usize) -> PakError {
    PakError::OutOfBounds {
        id: entry.id,
        offset: entry.offset,
        size: entry.compressed_size,
        file_len: data_len as u64,
    }
}

/// Build the 60-byte pak header for writing.
///
/// A thin wrapper over [`PakHeader::encode`]: it assembles a [`PakHeader`] from the individual
/// fields and writes it, so the write path shares the parser's single header struct (and its
/// fingerprint) rather than duplicating the layout.
pub fn encode_pak_header(
    version: u32,
    flags: u32,
    toc_offset: u64,
    toc_len: u64,
    content_hash: &[u8; 32],
) -> [u8; 60] {
    PakHeader {
        flags,
        toc_offset,
        toc_len,
        content_hash: *content_hash,
    }
    .encode(version)
}

/// Rebuild a pak file's bytes with a replacement TOC (the content hash is not verified in v1).
#[cfg(test)]
fn rebuild_with_toc(original: &[u8], toc: &PakToc) -> Vec<u8> {
    let header = PakHeader::from_bytes(original).expect("header");
    let mut out = original[..header.toc_offset as usize].to_vec();
    out.extend_from_slice(&postcard::to_allocvec(toc).expect("toc"));
    let header = encode_pak_header(
        FPAK_VERSION,
        header.flags,
        header.toc_offset,
        (out.len() - header.toc_offset as usize) as u64,
        &header.content_hash,
    );
    out[..60].copy_from_slice(&header);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Header flag bits were never validated, so a v1 pak with
    /// `TOC_COMPRESSED` (or an unknown bit) was decoded as if the TOC were plain postcard.
    #[test]
    fn a_header_with_flag_bits_this_runtime_does_not_read_is_refused() {
        let header = |flags: u32| encode_pak_header(FPAK_VERSION, flags, 60, 0, &[0u8; 32]);
        assert!(PakHeader::from_bytes(&header(0)).is_ok());
        assert!(PakHeader::from_bytes(&header(flags::COMPRESSED)).is_ok());
        for bad in [
            flags::TOC_COMPRESSED,
            flags::COMPRESSED | flags::TOC_COMPRESSED,
            1 << 7,
        ] {
            let err = PakHeader::from_bytes(&header(bad)).expect_err("an unread flag is refused");
            assert!(err.to_string().contains("flags"), "{bad:#x}: {err}");
        }
    }

    /// A table of contents inside the 60-byte header is refused by every reader. The upgrade of a v1
    /// pak wrote its header over the start of such a table, or past the end of the output.
    #[test]
    fn a_table_of_contents_inside_the_header_is_refused() {
        for toc_offset in [0, 28, 58, 59] {
            for version in [FPAK_MIN_VERSION, FPAK_VERSION] {
                // Zeros decode as an empty table.
                let mut bytes = encode_pak_header(version, 0, toc_offset, 3, &[0u8; 32]).to_vec();
                bytes.resize(64, 0);
                let refused = |result: Result<(), PakError>| {
                    assert!(
                        matches!(result, Err(PakError::TocOutOfBounds { toc_offset: at, .. }) if at == toc_offset),
                        "v{version} at {toc_offset}: {result:?}"
                    );
                };
                refused(PakReader::from_bytes(bytes.clone(), "overlap.fpak", 64).map(|_| ()));
                refused(PakHeader::from_bytes(&bytes).map(|_| ()));
                refused(upgrade_pak_bytes(&bytes).map(|_| ()));
            }
        }
    }

    /// A v2 test pak whose entries record no hash (`hash == 0`, never checked).
    fn make_test_pak(entries: Vec<(AssetId, Vec<u8>)>, compressed: bool) -> Vec<u8> {
        build_test_pak(entries, compressed, false)
    }

    /// A v2 test pak whose entries record their [`pak_entry_hash`], as `pak_writer` writes them.
    fn make_hashed_test_pak(entries: Vec<(AssetId, Vec<u8>)>, compressed: bool) -> Vec<u8> {
        build_test_pak(entries, compressed, true)
    }

    fn build_test_pak(entries: Vec<(AssetId, Vec<u8>)>, compressed: bool, record_hashes: bool) -> Vec<u8> {
        let mut data = Vec::new();
        let mut toc_entries = Vec::new();

        // Write header placeholder (60 bytes).
        let header_pos = data.len();
        data.extend_from_slice(&[0u8; 60]);

        for (id, payload) in &entries {
            // Align to 4096.
            let rem = data.len() % FPAK_BLOB_ALIGNMENT as usize;
            if rem != 0 {
                data.resize(data.len() + (FPAK_BLOB_ALIGNMENT as usize - rem), 0);
            }
            let offset = data.len() as u64;
            let size = payload.len() as u64;

            if compressed && !payload.is_empty() {
                // Compress in blocks.
                let mut compressed_blocks = Vec::new();
                let mut block_offsets = Vec::new();
                let mut raw_offset = 0u32;

                for chunk in payload.chunks(FPAK_COMPRESS_BLOCK_SIZE) {
                    block_offsets.push(raw_offset);
                    let compressed_block = lz4_flex::compress_prepend_size(chunk);
                    raw_offset += compressed_block.len() as u32;
                    compressed_blocks.extend_from_slice(&compressed_block);
                }
                // Write block offset table right before the compressed data.
                let block_table_offset = data.len() as u64;
                for off in &block_offsets {
                    data.extend_from_slice(&off.to_le_bytes());
                }
                let data_start = data.len();
                data.extend_from_slice(&compressed_blocks);

                toc_entries.push(PakEntry {
                    id: *id,
                    type_tag: TypePathHash(0),
                    offset,
                    size,
                    compressed_size: (data_start - offset as usize + compressed_blocks.len()) as u64,
                    block_table_offset,
                    hash: 0,
                });
            } else {
                data.extend_from_slice(payload);
                toc_entries.push(PakEntry {
                    id: *id,
                    type_tag: TypePathHash(0),
                    offset,
                    size,
                    compressed_size: size,
                    block_table_offset: 0,
                    hash: 0,
                });
            }
            if record_hashes && let Some(last) = toc_entries.last_mut() {
                last.hash = pak_entry_hash(&data[offset as usize..]);
            }
        }

        let toc_offset = data.len() as u64;
        let toc = PakToc {
            entries: toc_entries,
            manifest: Vec::new(),
            dependencies: Vec::new(),
        };
        let toc_bytes = postcard::to_allocvec(&toc).expect("toc encode");
        let toc_len = toc_bytes.len() as u64;
        data.extend_from_slice(&toc_bytes);

        // Hash the content (everything before TOC).
        let content_hash = *blake3::hash(&data[..toc_offset as usize]).as_bytes();

        let flags = if compressed { flags::COMPRESSED } else { 0 };
        let header = encode_pak_header(FPAK_VERSION, flags, toc_offset, toc_len, &content_hash);
        data[header_pos..header_pos + 60].copy_from_slice(&header);

        data
    }

    /// Deterministic pseudo-random bytes (a 64-bit truncated LCG): incompressible enough that the
    /// round-trip fixtures stay below [`FPAK_MAX_BLOCK_RATIO`] and exercise the real decompression
    /// path, unlike a repetitive pattern (which lz4 collapses to ~250:1 and the ratio cap rejects).
    fn randomish_bytes(len: usize) -> Vec<u8> {
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            out.push((state >> 33) as u8);
        }
        out
    }

    #[test]
    fn round_trip_uncompressed() {
        let id = AssetId::new_random();
        let payload = b"hello regia pak".to_vec();
        let bytes = make_test_pak(vec![(id, payload.clone())], false);
        let len = bytes.len() as u64;

        let reader = PakReader::from_bytes(bytes, "test.fpak", len).expect("open");
        assert_eq!(reader.toc.entries.len(), 1);
        assert_eq!(reader.toc.entries[0].id, id);
        assert!(!reader.header.is_compressed());

        let read = reader.read_decompressed(id).expect("read");
        assert_eq!(read, payload);
    }

    #[test]
    fn open_maps_the_file_without_copying_it() {
        let a = AssetId::new_random();
        let b = AssetId::new_random();
        let payload_a = randomish_bytes(300_000);
        let payload_b = b"second".to_vec();
        let bytes = make_test_pak(vec![(a, payload_a.clone()), (b, payload_b.clone())], true);
        let dir = std::env::temp_dir().join(format!("regia-pak-mmap-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("mapped.fpak");
        std::fs::write(&path, &bytes).expect("write pak");

        let reader = PakReader::open(&path).expect("open");
        assert!(reader.is_mapped(), "desktop paks are served from the mapping");
        assert_eq!(reader.len_bytes(), bytes.len() as u64);
        assert_eq!(reader.read_decompressed(a).expect("read a"), payload_a);
        assert_eq!(reader.read_decompressed(b).expect("read b"), payload_b);
        assert_eq!(reader.entry(b).map(|e| e.size), Some(payload_b.len() as u64));
        assert!(reader.prefetch(a).expect("prefetch") > 0);
        assert!(matches!(
            reader.prefetch(AssetId::new_random()),
            Err(PakError::NotFound(_))
        ));
        // Owned bytes (Android) take the same read path.
        let owned = PakReader::from_bytes(bytes.clone(), "owned.fpak", bytes.len() as u64).expect("owned");
        assert!(!owned.is_mapped());
        assert_eq!(owned.read_decompressed(a).expect("owned read"), payload_a);
        drop(reader);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn round_trip_compressed() {
        let id = AssetId::new_random();
        // Payload large enough to need compression blocks, but incompressible enough to stay
        // under the decompression-bomb ratio cap.
        let payload: Vec<u8> = randomish_bytes(100_000);
        let pak_bytes = make_test_pak(vec![(id, payload.clone())], true);

        let reader =
            PakReader::from_bytes(pak_bytes.clone(), "test.fpak", pak_bytes.len() as u64).expect("open");
        assert!(reader.header.is_compressed());

        let read = reader.read_decompressed(id).expect("read");
        assert_eq!(read, payload);
    }

    #[test]
    fn multiple_entries() {
        let id1 = AssetId::new_random();
        let id2 = AssetId::new_random();
        let id3 = AssetId::new_random();
        let payloads = [
            (id1, b"asset one".to_vec()),
            (id2, b"asset two is longer".to_vec()),
            (id3, b"three".to_vec()),
        ];
        let pak_bytes = make_test_pak(payloads.to_vec(), false);

        let reader =
            PakReader::from_bytes(pak_bytes.clone(), "test.fpak", pak_bytes.len() as u64).expect("open");
        assert_eq!(reader.toc.entries.len(), 3);
        assert!(reader.contains(id1));
        assert!(reader.contains(id2));
        assert!(reader.contains(id3));
        assert!(!reader.contains(AssetId::new_random()));

        assert_eq!(reader.read_decompressed(id1).expect("read"), b"asset one");
        assert_eq!(
            reader.read_decompressed(id2).expect("read"),
            b"asset two is longer"
        );
        assert_eq!(reader.read_decompressed(id3).expect("read"), b"three");
    }

    #[test]
    fn bad_magic_rejected() {
        let bytes = vec![0u8; 100];
        let result = PakReader::from_bytes(bytes, "bad.fpak", 100);
        assert!(matches!(result, Err(PakError::BadMagic)));
    }

    #[test]
    fn unknown_version_rejected() {
        let header = encode_pak_header(999, 0, 60, 10, &[0u8; 32]);
        let mut bytes = vec![0u8; 100];
        bytes[..60].copy_from_slice(&header);
        let result = PakReader::from_bytes(bytes, "future.fpak", 100);
        assert!(matches!(result, Err(PakError::UnsupportedVersion { .. })));
    }

    #[test]
    fn older_version_rejected() {
        // A version below the oldest readable one (v1) is rejected rather than parsed as v1.
        let header = encode_pak_header(0, 0, 60, 10, &[0u8; 32]);
        let mut bytes = vec![0u8; 100];
        bytes[..60].copy_from_slice(&header);
        let result = PakReader::from_bytes(bytes, "old.fpak", 100);
        assert!(
            matches!(
                result,
                Err(PakError::UnsupportedVersion {
                    found: 0,
                    supported: FPAK_VERSION
                })
            ),
            "older pak version must be rejected with UnsupportedVersion"
        );
    }

    #[test]
    fn not_found_error() {
        let id = AssetId::new_random();
        let pak_bytes = make_test_pak(vec![(id, vec![1, 2, 3])], false);
        let reader =
            PakReader::from_bytes(pak_bytes.clone(), "test.fpak", pak_bytes.len() as u64).expect("open");
        let result = reader.read_decompressed(AssetId::new_random());
        assert!(matches!(result, Err(PakError::NotFound(_))));
    }

    #[test]
    fn manifest_is_read() {
        let id = AssetId::new_random();
        let pak_bytes = make_test_pak(vec![(id, vec![1, 2, 3])], false);
        // Rebuild with manifest by manually creating the pak.
        // For simplicity, test via from_bytes directly.
        let reader =
            PakReader::from_bytes(pak_bytes.clone(), "test.fpak", pak_bytes.len() as u64).expect("open");
        assert_eq!(reader.manifest().len(), 0);
    }

    #[test]
    fn large_asset_compressed() {
        let id = AssetId::new_random();
        // 512 KiB payload to exercise multiple compression blocks (incompressible so it stays
        // under the decompression-bomb ratio cap).
        let payload: Vec<u8> = randomish_bytes(512 * 1024);
        let pak_bytes = make_test_pak(vec![(id, payload.clone())], true);

        let reader =
            PakReader::from_bytes(pak_bytes.clone(), "test.fpak", pak_bytes.len() as u64).expect("open");
        let read = reader.read_decompressed(id).expect("read");
        assert_eq!(read.len(), payload.len());
        assert_eq!(read, payload);
    }

    #[test]
    fn empty_payload() {
        let id = AssetId::new_random();
        let payload = Vec::new();
        let pak_bytes = make_test_pak(vec![(id, payload.clone())], false);
        let reader =
            PakReader::from_bytes(pak_bytes.clone(), "test.fpak", pak_bytes.len() as u64).expect("open");
        let read = reader.read_decompressed(id).expect("read");
        assert!(read.is_empty());
    }

    #[test]
    fn pak_header_round_trip() {
        let header = encode_pak_header(1, flags::COMPRESSED, 4096, 128, &[0xAB; 32]);
        let parsed = PakHeader::from_bytes(&header).expect("parse");
        assert_eq!(parsed.flags, flags::COMPRESSED);
        assert_eq!(parsed.toc_offset, 4096);
        assert_eq!(parsed.toc_len, 128);
        assert_eq!(parsed.content_hash, [0xAB; 32]);
        assert!(parsed.is_compressed());
    }

    #[test]
    fn schema_fingerprint_derives_header_and_toc() {
        // The fingerprint must be derived from the actual structs the parser reads/writes — not a
        // handwritten list (round-1's `"magic,version,flags,toc_offset,toc_len,content_hash"`) nor a
        // second mirror struct kept in sync by hand. Re-derive it from the same types and require
        // exact equality: adding a field to `PakHeader` then changes the hash without editing a
        // second struct, and restoring the round-1 handwritten header (which lists `magic` and
        // `version` and omits `PakEntry`/`ManifestEntry`) no longer matches.
        let expected = regia_core::schema::join_field_lists(&[
            regia_core::schema::serde_field_names::<PakHeader>(),
            regia_core::schema::serde_field_names::<PakToc>(),
            regia_core::schema::serde_field_names::<PakEntry>(),
            regia_core::schema::serde_field_names::<crate::manifest::ManifestEntry>(),
        ]);
        assert_eq!(pak_schema_fingerprint(), expected);
        // `PakHeader`'s shape fields, in declaration order. `magic`/`version` are absent (they are
        // validated constants, not shape), so a revert to the round-1 handwritten header fails.
        assert!(
            expected.starts_with("flags,toc_offset,toc_len,content_hash"),
            "header fingerprint is not derived from PakHeader: {expected}"
        );
        assert!(
            expected.contains("entries"),
            "PakToc not in fingerprint: {expected}"
        );
        assert!(
            expected.contains("compressed_size"),
            "PakEntry not in fingerprint: {expected}"
        );
    }

    /// A compressed pak whose entry declares a `size` larger than its block table can describe
    /// (a decompression bomb / corrupt length field) returns an error instead of allocating.
    #[test]
    fn hostile_size_field_does_not_panic() {
        let id = AssetId::new_random();
        let bytes = make_test_pak(vec![(id, b"payload".to_vec())], true);
        let reader = PakReader::from_bytes(bytes.clone(), "x.fpak", bytes.len() as u64).expect("open");
        let mut toc = reader.toc.clone();
        toc.entries[0].size = 1 << 40; // 1 TiB of claimed output, a few blocks stored
        let bytes = rebuild_with_toc(&bytes, &toc);
        let reader = PakReader::from_bytes(bytes.clone(), "x.fpak", bytes.len() as u64).expect("open");
        assert!(
            reader.read_decompressed(id).is_err(),
            "must reject the hostile size"
        );
    }

    /// `read_decompressed` rejects a block-offset table whose offsets point outside the stored data.
    #[test]
    fn hostile_block_offsets_do_not_panic() {
        let id = AssetId::new_random();
        let bytes = make_test_pak(vec![(id, (0..70_000).map(|i| (i % 251) as u8).collect())], true);
        let reader = PakReader::from_bytes(bytes.clone(), "x.fpak", bytes.len() as u64).expect("open");
        // Corrupt the stored block-offset table in place: it sits at the entry's raw start.
        let entry = reader.toc.entries[0].clone();
        let table_off = entry.offset as usize;
        let mut corrupt = bytes;
        // First block offset (u32 LE) is set far past the end of the compressed area.
        corrupt[table_off..table_off + 4].copy_from_slice(&(u32::MAX).to_le_bytes());
        let reader = PakReader::from_bytes(corrupt.clone(), "x.fpak", corrupt.len() as u64).expect("open");
        assert!(
            reader.read_decompressed(id).is_err(),
            "out-of-range offset must be an error"
        );
    }

    /// A block whose prepended uncompressed length is `u32::MAX` (≈4 GiB) must be rejected before
    /// `lz4_flex::decompress_size_prepended` allocates a buffer that size — the per-block cap at
    /// [`FPAK_COMPRESS_BLOCK_SIZE`] turns it into an error, not an OOM. The error must be the
    /// per-block cap rejection (not a generic lz4 message like "0 is not a valid match offset").
    #[test]
    fn hostile_prepended_block_size_is_rejected() {
        let id = AssetId::new_random();
        let payload: Vec<u8> = randomish_bytes(70_000);
        let mut bytes = make_test_pak(vec![(id, payload)], true);
        let reader = PakReader::from_bytes(bytes.clone(), "x.fpak", bytes.len() as u64).expect("open");
        let entry = reader.toc.entries[0].clone();
        // The compressed block (with its prepended u32) follows the one-entry block-offset table.
        let num_blocks = (entry.size as usize).div_ceil(FPAK_COMPRESS_BLOCK_SIZE);
        let block_off = entry.offset as usize + num_blocks * 4;
        bytes[block_off..block_off + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        let reader = PakReader::from_bytes(bytes.clone(), "x.fpak", bytes.len() as u64).expect("open");
        let err = reader
            .read_decompressed(id)
            .expect_err("a hostile prepended block size must be rejected");
        let msg = err.to_string();
        assert!(
            msg.contains("exceeding") && msg.contains(&FPAK_COMPRESS_BLOCK_SIZE.to_string()),
            "the rejection must be the per-block cap, got: {msg}"
        );
    }

    /// A pak of several valid, highly-compressible 256 KiB blocks (a run of zeros stores in ~1043
    /// bytes, ~251:1) must be rejected as a decompression bomb before the output grows to
    /// `N × 256 KiB`: the summed declared size exceeds [`FPAK_MAX_BLOCK_RATIO`] × the stored
    /// compressed bytes.
    #[test]
    fn decompression_bomb_ratio_is_rejected() {
        let id = AssetId::new_random();
        // 4 × 256 KiB of zeros: each block compresses to ~1043 bytes (~251:1), so the summed
        // declared size (~1 MiB) is ~251× the stored compressed bytes — far over the ratio cap.
        let payload: Vec<u8> = vec![0u8; FPAK_COMPRESS_BLOCK_SIZE].repeat(4);
        let pak_bytes = make_test_pak(vec![(id, payload)], true);
        let reader =
            PakReader::from_bytes(pak_bytes.clone(), "x.fpak", pak_bytes.len() as u64).expect("open");
        let err = reader
            .read_decompressed(id)
            .expect_err("a zero-block decompression bomb must be rejected");
        let msg = err.to_string();
        assert!(
            msg.contains("exceeds") && msg.contains(&FPAK_MAX_BLOCK_RATIO.to_string()),
            "the rejection must be the ratio cap, got: {msg}"
        );
    }

    /// ADR-3206: the ratio cap alone lets a 256 MiB pak ask for 16 GiB at once.
    /// A real, intact entry is refused at the limit and read one byte above it.
    #[test]
    fn an_entry_over_the_output_limit_is_refused_before_it_is_decompressed() {
        let id = AssetId::new_random();
        let payload = randomish_bytes(FPAK_COMPRESS_BLOCK_SIZE + 17);
        let pak_bytes = make_test_pak(vec![(id, payload.clone())], true);
        let mut reader =
            PakReader::from_bytes(pak_bytes.clone(), "x.fpak", pak_bytes.len() as u64).expect("open");
        assert_eq!(
            reader.read_decompressed(id).expect("under the default limit"),
            payload
        );
        reader.set_max_entry_bytes(payload.len() as u64 - 1);
        let message = reader
            .read_decompressed(id)
            .expect_err("over the limit")
            .to_string();
        assert!(message.contains("over this reader's limit"), "{message}");
        reader.set_max_entry_bytes(payload.len() as u64);
        assert_eq!(reader.read_decompressed(id).expect("at the limit"), payload);
    }

    /// A payload whose compressed entry (block table + lz4 blocks, the older writer's
    /// layout) stores exactly `size` bytes: noise then a zero run, the run length swept until the
    /// stored length lands on the payload length.
    fn payload_storing_exactly_its_size(len: usize) -> Vec<u8> {
        (16..len.min(4096))
            .map(|zeros| {
                let mut p = randomish_bytes(len);
                p[len - zeros..].fill(0);
                p
            })
            .find(|p| 4 + lz4_flex::compress_prepend_size(p).len() == p.len())
            .expect("a zero-run length lands the stored size on the payload size")
    }

    /// Regression (`terrain index from the pak: Cooked(BadMagic)`): a compressed
    /// entry whose stored bytes happen to equal its uncompressed size was returned raw — block
    /// table first — because the reader used `size == compressed_size` as the "stored raw" marker.
    #[test]
    fn compressed_entry_storing_exactly_its_size_is_decompressed() {
        for len in [300, 777, 2_048, 20_000] {
            let id = AssetId::new_random();
            let payload = payload_storing_exactly_its_size(len);
            let bytes = make_test_pak(vec![(id, payload.clone())], true);
            let reader = PakReader::from_bytes(bytes.clone(), "x.fpak", bytes.len() as u64).expect("open");
            let entry = reader.entry(id).expect("entry");
            assert_eq!(entry.compressed_size, entry.size, "len {len} hits the boundary");
            assert_eq!(reader.read_decompressed(id).expect("read"), payload, "len {len}");
        }
    }

    /// Corrupt stored data is a [`PakError::Corrupt`] naming the pak, the entry id and its offset —
    /// not bytes that fail later as a bad cooked magic.
    #[test]
    fn corrupt_entries_name_the_entry_and_offset() {
        let id = AssetId::new_random();
        let payload = randomish_bytes(300_000);
        let bytes = make_test_pak(vec![(id, payload)], true);
        let reader = PakReader::from_bytes(bytes.clone(), "c.fpak", bytes.len() as u64).expect("open");
        let entry = reader.entry(id).expect("entry").clone();
        let original_toc = reader.toc.clone();

        // A block that decompresses short of a full block (declared size shrunk by one).
        let mut toc = original_toc.clone();
        toc.entries[0].size -= 1;
        let short = rebuild_with_toc(&bytes, &toc);
        let reader = PakReader::from_bytes(short.clone(), "c.fpak", short.len() as u64).expect("open");
        let err = reader
            .read_decompressed(id)
            .expect_err("size disagrees with the blocks");
        assert!(
            matches!(&err, PakError::Corrupt { id: e, offset, path, .. } if *e == id && *offset == entry.offset && path == "c.fpak"),
            "{err:?}"
        );
        let msg = err.to_string();
        assert!(
            msg.contains(&id.to_string()) && msg.contains(&entry.offset.to_string()),
            "{msg}"
        );

        // A block whose prepended length is one short of a full block, and a block cut short by
        // moving the next block's start (the lz4 format has no checksum, so these are the
        // corruptions the layout itself can catch).
        let table = entry.offset as usize;
        let block0 = table + 2 * 4;
        let mut short_len = bytes.clone();
        short_len[block0..block0 + 4].copy_from_slice(&(FPAK_COMPRESS_BLOCK_SIZE as u32 - 1).to_le_bytes());
        let mut cut_block = bytes.clone();
        let next = u32::from_le_bytes(cut_block[table + 4..table + 8].try_into().expect("u32"));
        cut_block[table + 4..table + 8].copy_from_slice(&(next - 100).to_le_bytes());
        for corrupt in [short_len, cut_block] {
            let reader =
                PakReader::from_bytes(corrupt.clone(), "c.fpak", corrupt.len() as u64).expect("open");
            let result = reader.read_decompressed(id);
            assert!(
                matches!(&result, Err(PakError::Corrupt { id: e, .. }) if *e == id),
                "{:?}",
                result.err()
            );
        }

        // An uncompressed entry whose stored length disagrees with its size.
        let mut toc = original_toc.clone();
        toc.entries[0].block_table_offset = 0;
        let raw_mismatch = rebuild_with_toc(&bytes, &toc);
        let reader =
            PakReader::from_bytes(raw_mismatch.clone(), "c.fpak", raw_mismatch.len() as u64).expect("open");
        assert!(matches!(
            reader.read_decompressed(id),
            Err(PakError::Corrupt { .. })
        ));

        // A block table that is not at the entry start.
        let mut toc = original_toc.clone();
        toc.entries[0].block_table_offset = entry.offset + 4;
        let moved = rebuild_with_toc(&bytes, &toc);
        let reader = PakReader::from_bytes(moved.clone(), "c.fpak", moved.len() as u64).expect("open");
        assert!(matches!(
            reader.read_decompressed(id),
            Err(PakError::Corrupt { .. })
        ));
    }

    /// A pak cut short (still being written, or truncated) names the TOC range and the file length.
    #[test]
    fn truncated_pak_reports_the_toc_range() {
        let id = AssetId::new_random();
        let bytes = make_test_pak(vec![(id, randomish_bytes(10_000))], true);
        let cut = bytes[..bytes.len() - 3].to_vec();
        let len = cut.len() as u64;
        match PakReader::from_bytes(cut, "t.fpak", len) {
            Err(PakError::TocOutOfBounds { file_len, .. }) => assert_eq!(file_len, len),
            other => panic!("expected TocOutOfBounds, got {:?}", other.err()),
        }
    }

    /// The decompression path (`read_decompressed`) is fuzzed over deterministic corruptions of a
    /// valid compressed pak — not just `PakReader::from_bytes` — so a hostile TOC or block that
    /// only manifests during decompression is still caught.
    #[test]
    fn read_decompressed_never_panics() {
        use regia_test_utils::fuzz::fuzz_loader;
        let id = AssetId::new_random();
        let payload: Vec<u8> = randomish_bytes(200_000);
        let pak_bytes = make_test_pak(vec![(id, payload)], true);
        let len = pak_bytes.len() as u64;
        fuzz_loader(&pak_bytes, 0xA4, 3_000, move |bytes| {
            let reader = PakReader::from_bytes(bytes.to_vec(), "fuzz.fpak", len)?;
            for entry in reader.toc.entries.iter() {
                let _ = reader.read_decompressed(entry.id)?;
            }
            Ok::<(), PakError>(())
        });
    }

    /// A unique temp directory for one test (removed by the caller).
    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("regia-pak-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn read_shared_serves_a_raw_entry_from_the_mapping_without_copying() {
        let id = AssetId::new_random();
        let payload = randomish_bytes(3 * 4096 + 17);
        let bytes = make_test_pak(vec![(id, payload.clone())], false);
        let dir = temp_dir("shared-raw");
        let path = dir.join("raw.fpak");
        std::fs::write(&path, &bytes).expect("write pak");
        let reader = Arc::new(PakReader::open(&path).expect("open"));
        assert!(reader.is_mapped());

        let shared = reader.read_shared(id).expect("read");
        assert!(shared.is_mapped());
        assert_eq!(shared, payload);
        // Pointer-in-mapping: the payload is the pak's own bytes, not a heap copy.
        let raw = reader.read_raw(id).expect("raw");
        assert_eq!(shared.as_ptr(), raw.as_ptr());
        let map = reader.data.as_ptr_range();
        assert!(map.contains(&shared.as_ptr()));
        // The copying path still copies.
        let copied = reader.read_decompressed(id).expect("read");
        assert_ne!(copied.as_ptr(), raw.as_ptr());
        drop(shared);
        drop(reader);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_raw_shared_payload_from_owned_bytes_outlives_its_reader() {
        let id = AssetId::new_random();
        let payload = randomish_bytes(257);
        let bytes = make_test_pak(vec![(id, payload.clone())], false);
        let reader = Arc::new(PakReader::from_bytes(bytes, "owned.fpak", 0).expect("open"));
        let shared = reader.read_shared(id).expect("shared read");
        assert_eq!(shared, payload);
        drop(reader);
        assert_eq!(shared, payload, "the payload retains its source bytes");
    }

    #[test]
    fn read_shared_decompresses_a_compressed_entry_like_read_decompressed() {
        let id = AssetId::new_random();
        let payload = randomish_bytes(3 * FPAK_COMPRESS_BLOCK_SIZE + 5);
        let bytes = make_test_pak(vec![(id, payload.clone())], true);
        let len = bytes.len() as u64;
        let reader = Arc::new(PakReader::from_bytes(bytes, "c.fpak", len).expect("open"));
        let shared = reader.read_shared(id).expect("read");
        assert!(!shared.is_mapped());
        assert_eq!(shared, payload);
        assert_eq!(shared, reader.read_decompressed(id).expect("read"));
        assert_eq!(shared.into_vec(), payload);
    }

    #[test]
    fn read_shared_rejects_what_read_decompressed_rejects() {
        let id = AssetId::new_random();
        let bytes = make_test_pak(vec![(id, b"payload".to_vec())], false);
        let mut toc = PakReader::from_bytes(bytes.clone(), "t.fpak", 0)
            .expect("open")
            .toc;
        toc.entries[0].size += 1;
        let corrupt = rebuild_with_toc(&bytes, &toc);
        let reader = Arc::new(PakReader::from_bytes(corrupt, "t.fpak", 0).expect("open"));
        assert!(matches!(reader.read_shared(id), Err(PakError::Corrupt { .. })));
        assert!(matches!(
            reader.read_decompressed(id),
            Err(PakError::Corrupt { .. })
        ));
        let missing = AssetId::new_random();
        assert!(matches!(reader.read_shared(missing), Err(PakError::NotFound(_))));
    }

    // Unix only: Windows may refuse to rename over, or delete, a file with a live mapped view
    // (`ERROR_USER_MAPPED_FILE`), which is a property of the OS, not of the payload.
    #[cfg(unix)]
    #[test]
    fn a_mapped_payload_outlives_its_reader_and_a_replaced_file() {
        let id = AssetId::new_random();
        let payload = randomish_bytes(2 * 4096 + 3);
        let dir = temp_dir("shared-outlive");
        let path = dir.join("live.fpak");
        std::fs::write(&path, make_test_pak(vec![(id, payload.clone())], false)).expect("write pak");
        let reader = Arc::new(PakReader::open(&path).expect("open"));
        let shared = reader.read_shared(id).expect("read");
        // The caller drops its handle (an unmount) and a re-cook replaces the file by rename, as
        // the writer and asset reload do: the payload keeps the old mapping and its bytes.
        drop(reader);
        let next = dir.join("live.fpak.tmp");
        std::fs::write(&next, make_test_pak(vec![(id, vec![0u8; 9000])], false)).expect("write pak");
        std::fs::rename(&next, &path).expect("rename");
        assert!(shared.is_mapped());
        assert_eq!(shared, payload);
        let reopened = Arc::new(PakReader::open(&path).expect("reopen"));
        assert_eq!(reopened.read_shared(id).expect("read"), vec![0u8; 9000]);
        // Even with the path gone, the mapping stays valid until the last payload drops.
        std::fs::remove_file(&path).expect("remove");
        assert_eq!(shared, payload);
        drop(shared);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn payload_slices_share_the_owner_and_check_bounds() {
        let id = AssetId::new_random();
        let payload = randomish_bytes(4096 + 100);
        let bytes = make_test_pak(vec![(id, payload.clone())], false);
        let len = bytes.len() as u64;
        let reader = Arc::new(PakReader::from_bytes(bytes, "s.fpak", len).expect("open"));
        let shared = reader.read_shared(id).expect("read");
        let part = shared.slice(10..4000).expect("in bounds");
        assert_eq!(part, payload[10..4000].to_vec());
        assert_eq!(
            part.as_ptr(),
            shared[10..].as_ptr(),
            "a slice is a view, not a copy"
        );
        assert!(part.is_mapped());
        let inner = part.slice(5..6).expect("nested");
        assert_eq!(inner.as_ptr(), shared[15..].as_ptr());
        assert!(shared.slice(0..shared.len() + 1).is_none());
        // A start past the end (computed, so the range is not a constant).
        let start = shared.len().min(9);
        let reversed = shared.slice(start..3);
        assert!(reversed.is_none());
        // `subslice` finds a borrowed field inside the payload and refuses foreign bytes.
        let borrowed = &shared[100..200];
        let view = shared.subslice(borrowed).expect("inside");
        assert_eq!(view.as_ptr(), borrowed.as_ptr());
        assert_eq!(view.len(), 100);
        let foreign = vec![0u8; 10];
        assert!(shared.subslice(&foreign).is_none());
        // Every view keeps the reader alive.
        drop(shared);
        drop(reader);
        assert_eq!(view, payload[100..200].to_vec());
    }

    #[test]
    fn owned_payload_round_trips_without_copying_when_unique() {
        let bytes = randomish_bytes(5000);
        let payload = PakPayload::from(bytes.clone());
        assert!(!payload.is_mapped());
        let moved = payload.into_vec();
        assert_eq!(moved, bytes);
        let payload = PakPayload::from(moved);
        let clone = payload.clone();
        assert_eq!(clone.as_ptr(), payload.as_ptr(), "a clone shares the buffer");
        // Shared or partial views copy out; the original stays intact.
        assert_eq!(clone.into_vec(), bytes);
        assert_eq!(
            payload.slice(1..3).expect("slice").into_vec(),
            bytes[1..3].to_vec()
        );
        assert_eq!(PakPayload::default().len(), 0);
    }

    #[test]
    fn payload_serializes_like_the_vec_it_replaces() {
        let bytes = randomish_bytes(300);
        let as_vec = postcard::to_allocvec(&bytes).expect("vec");
        let payload = PakPayload::from(bytes.clone());
        let as_payload = postcard::to_allocvec(&payload).expect("payload");
        assert_eq!(as_vec, as_payload);
        let back: PakPayload = postcard::from_bytes(&as_vec).expect("decode");
        assert_eq!(back, bytes);
        // A borrowed decode of the same wire bytes points into the input (zero-copy decoders).
        let borrowed: &[u8] = postcard::from_bytes(&as_vec).expect("borrow");
        assert_eq!(borrowed, &bytes[..]);
        assert!(as_vec.as_ptr_range().contains(&borrowed.as_ptr()));
    }

    /// The host migration for code that mutated owned levels in place: clearing a view drops its
    /// share of the owner (the last view frees it), and a `Vec<u8>` assigns with `.into()`.
    #[test]
    fn clearing_and_refilling_a_view_frees_and_moves_like_a_vec() {
        let buffer = PakPayload::from(randomish_bytes(4096));
        let mut levels = vec![
            buffer.slice(0..1024).expect("level 0"),
            buffer.slice(1024..1280).expect("level 1"),
        ];
        let owner = match &buffer.owner {
            PayloadOwner::Owned(arc) => Arc::downgrade(arc),
            PayloadOwner::Mapped(_) => unreachable!("an owned buffer"),
        };
        drop(buffer);
        assert!(owner.upgrade().is_some(), "the levels keep the buffer");
        for level in &mut levels {
            *level = PakPayload::empty();
        }
        assert!(owner.upgrade().is_none(), "clearing every level frees the buffer");
        assert!(levels.iter().all(|l| l.is_empty()));
        let refill = randomish_bytes(64);
        let ptr = refill.as_ptr();
        levels[0] = refill.into();
        assert_eq!(levels[0].as_ptr(), ptr, "a Vec assigns without a copy");
        assert_eq!(PakPayload::default(), PakPayload::empty());
    }

    #[test]
    fn a_large_compressed_entry_decompresses_its_blocks_in_parallel_identically() {
        let id = AssetId::new_random();
        // Above PARALLEL_LZ4_MIN_BLOCKS, with a short last block.
        let payload = randomish_bytes((PARALLEL_LZ4_MIN_BLOCKS + 5) * FPAK_COMPRESS_BLOCK_SIZE + 4321);
        let bytes = make_test_pak(vec![(id, payload.clone())], true);
        let len = bytes.len() as u64;
        let reader = Arc::new(PakReader::from_bytes(bytes, "p.fpak", len).expect("open"));
        assert_eq!(reader.read_decompressed(id).expect("read"), payload);
        assert_eq!(reader.read_shared(id).expect("read"), payload);
    }

    fn error_category(result: &Result<Vec<u8>, PakError>) -> Option<&'static str> {
        result.as_ref().err().map(|error| match error {
            PakError::BadMagic => "bad_magic",
            PakError::UnsupportedVersion { .. } => "unsupported_version",
            PakError::UnsupportedFlags { .. } => "unsupported_flags",
            PakError::TocDecode(_) => "toc_decode",
            PakError::NotFound(_) => "not_found",
            PakError::HashMismatch { .. } => "hash_mismatch",
            PakError::Io(_) => "io",
            PakError::Corrupt { .. } => "corrupt",
            PakError::TocOutOfBounds { .. } => "toc_bounds",
            PakError::OutOfBounds { .. } => "entry_bounds",
            PakError::Sealed(_) => "sealed",
        })
    }

    fn assert_owned_and_mapped_parity(bytes: &[u8], ids: &[AssetId]) {
        let owned = PakReader::from_bytes(bytes.to_vec(), "parity.fpak", bytes.len() as u64);
        let dir = regia_test_utils::unique_temp_dir("pak-reader-parity");
        let path = dir.join("parity.fpak");
        std::fs::write(&path, bytes).expect("write fixture");
        let mapped = PakReader::open(&path);
        assert_eq!(owned.is_ok(), mapped.is_ok(), "open acceptance differs");
        match (owned, mapped) {
            (Ok(owned), Ok(mapped)) => {
                let owned = Arc::new(owned);
                let mapped = Arc::new(mapped);
                for id in ids {
                    let owned_read = owned.read_decompressed(*id);
                    let mapped_read = mapped.read_decompressed(*id);
                    assert_eq!(error_category(&owned_read), error_category(&mapped_read));
                    match (&owned_read, &mapped_read) {
                        (Ok(left), Ok(right)) => assert_eq!(left, right),
                        (Err(left), Err(right)) => {
                            assert_eq!(std::mem::discriminant(left), std::mem::discriminant(right));
                        }
                        _ => unreachable!("read acceptance checked above"),
                    }
                    let owned_shared = owned.read_shared(*id);
                    let mapped_shared = mapped.read_shared(*id);
                    assert_eq!(owned_shared.is_ok(), mapped_shared.is_ok());
                    if let (Err(left), Err(right)) = (&owned_shared, &mapped_shared) {
                        assert_eq!(std::mem::discriminant(left), std::mem::discriminant(right));
                    }
                    match (&owned_shared, &mapped_shared) {
                        (Ok(left), Ok(right)) => {
                            assert_eq!(left, right);
                            if let (Ok(decoded), Ok(mapped_decoded)) = (&owned_read, &mapped_read) {
                                assert_eq!(&**left, decoded);
                                assert_eq!(&**right, mapped_decoded);
                            }
                        }
                        (Err(left), Err(right)) => {
                            assert_eq!(std::mem::discriminant(left), std::mem::discriminant(right));
                        }
                        _ => unreachable!("shared read acceptance checked above"),
                    }
                }
            }
            (Err(left), Err(right)) => {
                assert_eq!(std::mem::discriminant(&left), std::mem::discriminant(&right))
            }
            _ => unreachable!("acceptance checked above"),
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn owned_and_mapped_entry_paths_have_security_parity() {
        let raw_id = AssetId::new_random();
        let packed_id = AssetId::new_random();
        let raw = randomish_bytes(97);
        let packed = randomish_bytes(PARALLEL_LZ4_MIN_BLOCKS * FPAK_COMPRESS_BLOCK_SIZE + 31);
        let raw_fixture = make_test_pak(vec![(raw_id, raw.clone())], false);
        assert_owned_and_mapped_parity(&raw_fixture, &[raw_id]);
        let packed_fixture = make_test_pak(vec![(packed_id, packed.clone())], true);
        assert_owned_and_mapped_parity(&packed_fixture, &[packed_id]);
        let fixture_reader = PakReader::from_bytes(packed_fixture.clone(), "p.fpak", 0).expect("fixture");
        assert_eq!(
            fixture_reader.read_decompressed(packed_id).expect("decode"),
            packed
        );

        let base = PakReader::from_bytes(packed_fixture.clone(), "p.fpak", 0).expect("fixture");
        let entry = base.entry(packed_id).expect("entry").clone();
        let mut cases = Vec::new();

        let mut toc = base.toc.clone();
        toc.entries[0].offset = u64::MAX;
        cases.push(rebuild_with_toc(&packed_fixture, &toc));
        let mut toc = base.toc.clone();
        toc.entries[0].offset += 1;
        cases.push(rebuild_with_toc(&packed_fixture, &toc));
        let mut toc = base.toc.clone();
        toc.entries[0].block_table_offset += 4;
        cases.push(rebuild_with_toc(&packed_fixture, &toc));
        let mut toc = base.toc.clone();
        toc.entries[0].size -= 1;
        cases.push(rebuild_with_toc(&packed_fixture, &toc));
        let mut toc = base.toc.clone();
        let mut duplicate = toc.entries[0].clone();
        duplicate.offset = entry.offset;
        toc.entries.push(duplicate);
        cases.push(rebuild_with_toc(&packed_fixture, &toc));

        for (toc_offset, toc_len) in [(u64::MAX, 10), (packed_fixture.len() as u64, u64::MAX)] {
            let mut bad_range = packed_fixture.clone();
            bad_range[..60].copy_from_slice(&encode_pak_header(
                FPAK_VERSION,
                flags::COMPRESSED,
                toc_offset,
                toc_len,
                &[0; 32],
            ));
            cases.push(bad_range);
        }

        let mut corrupt_payload = packed_fixture.clone();
        let first_block = entry.offset as usize + PARALLEL_LZ4_MIN_BLOCKS * 4;
        corrupt_payload[first_block..first_block + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        cases.push(corrupt_payload);

        for bytes in cases {
            assert_owned_and_mapped_parity(&bytes, &[packed_id]);
        }

        // One bad compressed entry is isolated from an unrelated raw entry.
        let other_id = AssetId::new_random();
        let other = randomish_bytes(113);
        let mut mixed = make_test_pak(vec![(packed_id, packed), (other_id, other.clone())], true);
        let mixed_reader = PakReader::from_bytes(mixed.clone(), "mixed.fpak", 0).expect("mixed fixture");
        let first = mixed_reader.entry(packed_id).expect("first entry");
        let first_block = first.offset as usize + PARALLEL_LZ4_MIN_BLOCKS * 4;
        mixed[first_block..first_block + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        let reader = Arc::new(PakReader::from_bytes(mixed, "mixed.fpak", 0).expect("mixed fixture"));
        assert!(reader.read_decompressed(packed_id).is_err());
        assert_eq!(
            reader.read_decompressed(other_id).expect("unaffected entry"),
            other
        );
    }

    #[test]
    fn lz4_sequential_parallel_threshold_boundary_round_trips() {
        for blocks in [PARALLEL_LZ4_MIN_BLOCKS - 1, PARALLEL_LZ4_MIN_BLOCKS] {
            let id = AssetId::new_random();
            let payload = randomish_bytes(blocks * FPAK_COMPRESS_BLOCK_SIZE - 7);
            let bytes = make_test_pak(vec![(id, payload.clone())], true);
            assert_owned_and_mapped_parity(&bytes, &[id]);
            let reader = PakReader::from_bytes(bytes, "threshold.fpak", 0).expect("open");
            assert_eq!(reader.read_decompressed(id).expect("decode"), payload);
        }
    }

    #[test]
    fn a_bad_block_in_a_parallel_entry_names_the_entry() {
        let id = AssetId::new_random();
        let blocks = PARALLEL_LZ4_MIN_BLOCKS + 3;
        let payload = randomish_bytes((blocks - 1) * FPAK_COMPRESS_BLOCK_SIZE + 5000);
        let mut bytes = make_test_pak(vec![(id, payload)], true);
        let (offset, table) = {
            let reader = PakReader::from_bytes(bytes.clone(), "c.fpak", 0).expect("open");
            let raw = reader.read_raw(id).expect("raw");
            let table: Vec<usize> = (0..blocks)
                .map(|i| u32::from_le_bytes(raw[i * 4..i * 4 + 4].try_into().expect("4")) as usize)
                .collect();
            (reader.entry(id).expect("entry").offset as usize, table)
        };
        // Block 5 claims 1000 bytes less and the last block 1000 more: the declared total still
        // matches, so the error comes from the (parallel) decode of block 5.
        let field = |i: usize| offset + blocks * 4 + table[i];
        let five = field(5);
        bytes[five..five + 4].copy_from_slice(&((FPAK_COMPRESS_BLOCK_SIZE - 1000) as u32).to_le_bytes());
        let last = field(blocks - 1);
        bytes[last..last + 4].copy_from_slice(&6000u32.to_le_bytes());
        let reader = PakReader::from_bytes(bytes, "c.fpak", 0).expect("open");
        let err = reader.read_decompressed(id).expect_err("corrupt");
        let msg = err.to_string();
        assert!(matches!(err, PakError::Corrupt { .. }), "{msg}");
        assert!(msg.contains(&id.to_string()) && msg.contains("block 5"), "{msg}");
    }

    /// The SIGBUS window of zero-copy loads: a pak truncated in place under a running game. With
    /// the gate closed (the first launch after an update, until `pak_verify` passes), every read
    /// goes through the file handle, so the cut entry is an error and nothing maps it.
    #[cfg(unix)]
    #[test]
    fn a_closed_gate_copies_through_the_file_and_a_truncated_pak_is_an_error_not_a_sigbus() {
        let (a, b, c) = (
            AssetId::new_random(),
            AssetId::new_random(),
            AssetId::new_random(),
        );
        let first = randomish_bytes(5000);
        let second = randomish_bytes(9000);
        let third = randomish_bytes((PARALLEL_LZ4_MIN_BLOCKS + 1) * FPAK_COMPRESS_BLOCK_SIZE);
        let dir = temp_dir("gate");
        let raw_path = dir.join("raw.fpak");
        std::fs::write(
            &raw_path,
            make_test_pak(vec![(a, first.clone()), (b, second.clone())], false),
        )
        .expect("write");
        let packed_path = dir.join("packed.fpak");
        std::fs::write(&packed_path, make_test_pak(vec![(c, third.clone())], true)).expect("write");

        let reader = Arc::new(PakReader::open(&raw_path).expect("open"));
        assert!(reader.zero_copy(), "a pak opened directly serves views");
        reader.set_zero_copy(false);
        let copy = reader.read_shared(a).expect("read");
        assert!(!copy.is_mapped(), "a closed gate copies");
        assert_eq!(copy, first);

        // Cut the pak in the middle of entry `b`, under the open reader.
        let cut = reader.entry(b).expect("b").offset + 10;
        std::fs::OpenOptions::new()
            .write(true)
            .open(&raw_path)
            .and_then(|f| f.set_len(cut))
            .expect("truncate");
        let err = reader.read_shared(b).expect_err("the cut entry is an error");
        assert!(matches!(err, PakError::Corrupt { .. }), "{err}");
        assert!(err.to_string().contains("truncated"), "{err}");
        assert!(reader.read_decompressed(b).is_err());
        assert_eq!(copy, first, "a served copy does not depend on the file");

        // Opening the gate does not bring views back for a file seen changed on disk.
        reader.zero_copy_gate().open();
        let view = reader.read_shared(a).expect("read");
        assert!(!view.is_mapped(), "a changed file is read as copies");
        assert_eq!(view, first);

        // A compressed entry decompresses from the file the same way, and fails cleanly when cut.
        let packed = Arc::new(PakReader::open(&packed_path).expect("open"));
        packed.set_zero_copy(false);
        assert_eq!(packed.read_shared(c).expect("read"), third);
        let cut = packed.entry(c).expect("c").offset + 4096;
        std::fs::OpenOptions::new()
            .write(true)
            .open(&packed_path)
            .and_then(|f| f.set_len(cut))
            .expect("truncate");
        assert!(packed.read_shared(c).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// F2 (r2): the gate is open (the normal state after `pak_verify`) and the pak is cut in place
    /// under the running game. The next read notices (`fstat`), and the cut entry is an error,
    /// not a `SIGBUS`; entries before the cut still read, as copies.
    #[cfg(unix)]
    #[test]
    fn a_pak_truncated_while_the_gate_is_open_is_an_error_not_a_sigbus() {
        let (a, b) = (AssetId::new_random(), AssetId::new_random());
        let first = randomish_bytes(5000);
        let second = randomish_bytes(9000);
        let dir = temp_dir("changed");
        let path = dir.join("raw.fpak");
        std::fs::write(&path, make_test_pak(vec![(a, first.clone()), (b, second)], false)).expect("write");
        let reader = Arc::new(PakReader::open(&path).expect("open"));
        assert!(
            reader.read_shared(a).expect("read").is_mapped(),
            "open gate serves views"
        );

        let cut = reader.entry(b).expect("b").offset + 10;
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .and_then(|f| f.set_len(cut))
            .expect("truncate");
        let err = reader.read_shared(b).expect_err("the cut entry is an error");
        assert!(matches!(err, PakError::Corrupt { .. }), "{err}");
        assert!(reader.read_decompressed(b).is_err());
        let before = reader.read_shared(a).expect("entries before the cut still read");
        assert!(!before.is_mapped());
        assert_eq!(before, first);
        assert!(!reader.zero_copy());
        reader.zero_copy_gate().open();
        assert!(!reader.zero_copy(), "the verify gate cannot reopen a changed pak");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression: `read_raw` borrowed the mapping unconditionally, so a
    /// pak cut in place under the reader raised `SIGBUS` there (the process dies; this test would
    /// not return). It now goes through the gate and the changed-file check like every other read.
    #[cfg(unix)]
    #[test]
    fn read_raw_follows_the_gate_and_a_truncated_pak_is_an_error_not_a_sigbus() {
        let (a, b) = (AssetId::new_random(), AssetId::new_random());
        let first = randomish_bytes(5000);
        let second = randomish_bytes(9000);
        let dir = regia_test_utils::unique_temp_dir("pak-read-raw-gate");
        let path = dir.join("raw.fpak");
        std::fs::write(
            &path,
            make_test_pak(vec![(a, first.clone()), (b, second.clone())], false),
        )
        .expect("write");
        let reader = PakReader::open(&path).expect("open");

        let view = reader.read_raw(a).expect("raw");
        assert!(
            matches!(view, Cow::Borrowed(_)),
            "an open gate borrows the mapping"
        );
        assert_eq!(&*view, &first[..]);

        reader.set_zero_copy(false);
        let copy = reader.read_raw(b).expect("raw");
        assert!(
            matches!(copy, Cow::Owned(_)),
            "a closed gate copies through the file"
        );
        assert_eq!(&*copy, &second[..]);
        reader.set_zero_copy(true);

        let cut = reader.entry(b).expect("b").offset + 10;
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .and_then(|f| f.set_len(cut))
            .expect("truncate");
        let err = reader.read_raw(b).expect_err("the cut entry is an error");
        assert!(matches!(err, PakError::Corrupt { .. }), "{err}");
        let before = reader.read_raw(a).expect("entries before the cut still read");
        assert!(
            matches!(before, Cow::Owned(_)),
            "a changed file is read as copies"
        );
        assert_eq!(&*before, &first[..]);
        assert_eq!(&*copy, &second[..], "a copy does not depend on the file");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Windows half of the fix: while a pak is open (and mapped), no other handle may open
    /// it for writing, so nothing rewrites bytes under a live view; reading it stays allowed.
    #[cfg(windows)]
    #[test]
    fn a_mapped_pak_refuses_other_writers() {
        let id = AssetId::new_random();
        let dir = regia_test_utils::unique_temp_dir("pak-share-mode");
        let path = dir.join("shared.fpak");
        std::fs::write(&path, make_test_pak(vec![(id, randomish_bytes(5000))], false)).expect("write");
        let reader = PakReader::open(&path).expect("open");
        assert!(reader.is_mapped());
        assert!(
            std::fs::OpenOptions::new().write(true).open(&path).is_err(),
            "a writer is refused while the pak is mapped"
        );
        assert!(
            std::fs::File::open(&path).is_ok(),
            "readers (pak_verify) still open it"
        );
        drop(reader);
        assert!(
            std::fs::OpenOptions::new().write(true).open(&path).is_ok(),
            "the lock ends with the reader"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Short inputs: every prefix of a valid pak (raw and compressed) either fails to open or
    /// serves every entry through every read path as a value or an error, never a panic.
    #[test]
    fn every_prefix_of_a_pak_is_an_error_or_a_valid_read_never_a_panic() {
        let id = AssetId::new_random();
        let payload = randomish_bytes(700);
        for compressed in [false, true] {
            let bytes = make_test_pak(vec![(id, payload.clone())], compressed);
            let mut opened = 0usize;
            for len in 0..=bytes.len() {
                let prefix = bytes[..len].to_vec();
                let Ok(reader) = PakReader::from_bytes(prefix, "prefix.fpak", len as u64) else {
                    continue;
                };
                opened += 1;
                let reader = Arc::new(reader);
                for entry in &reader.toc.entries {
                    let _ = reader.read_raw(entry.id);
                    let _ = reader.prefetch(entry.id);
                    if let Ok(decoded) = reader.read_decompressed(entry.id) {
                        assert_eq!(decoded, payload, "a prefix that reads reads the whole entry");
                    }
                    if let Ok(shared) = reader.read_shared(entry.id) {
                        assert_eq!(shared, payload);
                    }
                }
            }
            assert_eq!(
                opened, 1,
                "only the whole file has its TOC (compressed: {compressed})"
            );
        }
    }

    /// Unaligned inputs: the header parser reads little-endian fields byte by byte, so a header at
    /// an odd address parses the same as an aligned one, and a buffer one byte short is refused.
    #[test]
    fn header_parses_at_any_alignment_and_refuses_a_short_buffer() {
        let encoded = encode_pak_header(FPAK_VERSION, flags::COMPRESSED, 4096, 77, &[7u8; 32]);
        let aligned = PakHeader::from_bytes(&encoded).expect("aligned");
        for shift in 1..8 {
            let mut buffer = vec![0u8; shift];
            buffer.extend_from_slice(&encoded);
            assert_eq!(
                PakHeader::from_bytes(&buffer[shift..]).expect("unaligned"),
                aligned
            );
            assert!(matches!(
                PakHeader::from_bytes(&buffer[shift..shift + 59]),
                Err(PakError::BadMagic)
            ));
        }
    }

    /// A pak that grew in place keeps its old length in the opened snapshot, so the length
    /// check alone (no mtime change needed) must close the mapping.
    #[cfg(unix)]
    #[test]
    fn a_pak_extended_in_place_stops_serving_views() {
        let a = AssetId::new_random();
        let dir = temp_dir("grown");
        let path = dir.join("raw.fpak");
        std::fs::write(&path, make_test_pak(vec![(a, randomish_bytes(5000))], false)).expect("write");
        let reader = Arc::new(PakReader::open(&path).expect("open"));
        assert!(reader.zero_copy());
        let len = std::fs::metadata(&path).expect("meta").len();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .and_then(|f| f.set_len(len + 4096))
            .expect("extend");
        assert!(!reader.zero_copy(), "a longer file is a changed file");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_file_at_rejects_a_length_past_the_end_before_allocating() {
        let dir = regia_test_utils::unique_temp_dir("pak-read-at-short");
        let path = dir.join("short.bin");
        std::fs::write(&path, [7u8; 10]).expect("write fixture");
        let file = std::fs::File::open(&path).expect("open fixture");
        // A table-of-contents length of 32 TiB would abort the process if it were allocated.
        let err = read_file_at(&file, 4, 1usize << 45).expect_err("past the end");
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        let err = read_file_at(&file, u64::MAX, 8).expect_err("offset overflow");
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        assert_eq!(read_file_at(&file, 4, 6).expect("in range"), vec![7u8; 6]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- FPAK v2 per-entry hashes (ADR-10539, KI-WD-049) ----

    /// `bytes` (a v2 pak) re-encoded as the v1 layout: the same data area, a TOC without hashes.
    fn as_v1(bytes: &[u8]) -> Vec<u8> {
        let header = PakHeader::from_bytes(bytes).expect("header");
        let toc = decode_toc(2, toc_slice(&header, bytes).expect("toc range")).expect("toc");
        let v1 = PakTocV1 {
            entries: toc
                .entries
                .into_iter()
                .map(|e| PakEntryV1 {
                    id: e.id,
                    type_tag: e.type_tag,
                    offset: e.offset,
                    size: e.size,
                    compressed_size: e.compressed_size,
                    block_table_offset: e.block_table_offset,
                })
                .collect(),
            manifest: toc.manifest,
            dependencies: toc.dependencies,
        };
        let toc_bytes = postcard::to_allocvec(&v1).expect("encode v1 toc");
        let mut out = bytes[..header.toc_offset as usize].to_vec();
        out.extend_from_slice(&toc_bytes);
        let encoded = PakHeader {
            toc_len: toc_bytes.len() as u64,
            ..header
        }
        .encode(1);
        out[..60].copy_from_slice(&encoded);
        out
    }

    /// Whether `err` is the per-entry hash failure.
    fn is_entry_corrupt<T: std::fmt::Debug>(result: &Result<T, PakError>) -> bool {
        matches!(result, Err(PakError::Corrupt { reason, .. }) if reason.starts_with(PAK_ENTRY_CORRUPT))
    }

    /// KI-WD-049: a byte flipped inside an uncompressed entry keeps every length and offset valid,
    /// so before v2 the first read returned the wrong bytes (only the background whole-file check
    /// could see it). With a recorded entry hash the first read fails, on every read path.
    #[test]
    fn a_same_length_corruption_in_an_uncompressed_entry_fails_at_first_read() {
        let a = AssetId::new_random();
        let b = AssetId::new_random();
        let payload_a = randomish_bytes(6000);
        let payload_b = b"the neighbour stays readable".to_vec();
        let bytes = make_hashed_test_pak(vec![(a, payload_a.clone()), (b, payload_b.clone())], false);
        let dir = regia_test_utils::unique_temp_dir("pak-entry-hash-flip");
        let path = dir.join("flipped.fpak");
        std::fs::write(&path, &bytes).expect("write pak");

        // Flip one byte of entry `a` in the file, then reopen it.
        let entry = PakReader::from_bytes(bytes.clone(), "x.fpak", bytes.len() as u64)
            .expect("open")
            .entry(a)
            .cloned()
            .expect("entry a");
        assert_ne!(entry.hash, 0, "the writer records the entry hash");
        assert_eq!(entry.block_table_offset, 0, "stored uncompressed");
        let mut flipped = bytes.clone();
        flipped[entry.offset as usize + 1234] ^= 0x01;
        std::fs::write(&path, &flipped).expect("rewrite pak");

        let reader = Arc::new(PakReader::open(&path).expect("open the mapped pak"));
        assert_eq!(reader.version(), FPAK_VERSION);
        let first = reader.read_decompressed(a);
        assert!(is_entry_corrupt(&first), "first read: {first:?}");
        assert!(!reader.entry_verified(a), "a failed check records nothing");
        // A failed entry is checked (and fails) again on every path, mapped view included.
        assert!(is_entry_corrupt(&reader.read_raw(a)), "read_raw");
        assert!(reader.zero_copy(), "the view path is the one under test");
        assert!(is_entry_corrupt(&reader.read_shared(a)), "read_shared");
        if let Err(err) = &first {
            assert!(err.to_string().contains(PAK_ENTRY_CORRUPT), "{err}");
        }
        // The neighbour's bytes are intact and read.
        assert_eq!(reader.read_decompressed(b).expect("entry b"), payload_b);

        // Owned bytes (Android) take the same check.
        let owned = Arc::new(
            PakReader::from_bytes(flipped.clone(), "owned.fpak", flipped.len() as u64).expect("owned"),
        );
        assert!(is_entry_corrupt(&owned.read_shared(a)), "owned read_shared");
        drop(reader);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The bitset: an entry is hashed on its first read only, whichever read path comes later.
    #[test]
    fn a_checked_entry_is_not_hashed_again() {
        let a = AssetId::new_random();
        let b = AssetId::new_random();
        let payload_a = randomish_bytes(9000);
        let payload_b = randomish_bytes(300_000);
        let bytes = make_hashed_test_pak(vec![(a, payload_a.clone()), (b, payload_b.clone())], true);
        let reader =
            Arc::new(PakReader::from_bytes(bytes.clone(), "x.fpak", bytes.len() as u64).expect("open"));
        assert_eq!(reader.entry_hashes_computed(), 0, "opening hashes nothing");
        assert!(!reader.entry_verified(a));

        assert_eq!(reader.read_decompressed(a).expect("a"), payload_a);
        assert_eq!(reader.entry_hashes_computed(), 1);
        assert!(reader.entry_verified(a));
        assert!(!reader.entry_verified(b), "only the read entry is recorded");
        assert_eq!(reader.read_decompressed(a).expect("a again"), payload_a);
        let _ = reader.read_raw(a).expect("raw a");
        assert_eq!(&*reader.read_shared(a).expect("shared a"), payload_a.as_slice());
        assert_eq!(
            reader.entry_hashes_computed(),
            1,
            "a checked entry is not hashed again"
        );

        assert_eq!(&*reader.read_shared(b).expect("shared b"), payload_b.as_slice());
        assert_eq!(reader.entry_hashes_computed(), 2);
        assert_eq!(reader.read_decompressed(b).expect("b again"), payload_b);
        assert_eq!(reader.entry_hashes_computed(), 2);
        assert!(!reader.entry_verified(AssetId::new_random()), "unknown id");
    }

    /// More entries than one bitset word: each slot has its own bit.
    #[test]
    fn the_bitset_spans_more_than_one_word() {
        let ids: Vec<AssetId> = (0..130).map(|_| AssetId::new_random()).collect();
        let entries = ids
            .iter()
            .enumerate()
            .map(|(i, id)| (*id, vec![i as u8; 1 + i]))
            .collect();
        let bytes = make_hashed_test_pak(entries, false);
        let reader = PakReader::from_bytes(bytes.clone(), "x.fpak", bytes.len() as u64).expect("open");
        for (n, id) in ids.iter().enumerate().rev() {
            assert_eq!(reader.read_decompressed(*id).expect("read"), vec![n as u8; 1 + n]);
            assert_eq!(reader.read_decompressed(*id).expect("read again").len(), 1 + n);
        }
        assert_eq!(reader.entry_hashes_computed(), ids.len() as u64);
        assert!(ids.iter().all(|id| reader.entry_verified(*id)));
    }

    /// A compressed entry is checked over its stored bytes before any lz4 block is decoded: a
    /// flipped byte inside a block is the hash failure, not an lz4 error or wrong output.
    #[test]
    fn a_corrupt_compressed_entry_fails_its_hash_before_decoding() {
        let a = AssetId::new_random();
        let bytes = make_hashed_test_pak(vec![(a, randomish_bytes(100_000))], true);
        let entry = PakReader::from_bytes(bytes.clone(), "x.fpak", bytes.len() as u64)
            .expect("open")
            .entry(a)
            .cloned()
            .expect("entry");
        assert_ne!(entry.block_table_offset, 0, "stored compressed");
        let mut flipped = bytes;
        flipped[(entry.offset + entry.compressed_size / 2) as usize] ^= 0x80;
        let reader = PakReader::from_bytes(flipped.clone(), "x.fpak", flipped.len() as u64).expect("open");
        assert!(is_entry_corrupt(&reader.read_decompressed(a)));
        assert!(is_entry_corrupt(&reader.read_raw(a)));
    }

    /// A v1 pak (no entry hashes) still reads; its entries carry `hash == 0` and are never hashed
    /// or failed for it, even when a byte is flipped (the v1 gap, unchanged for v1 files).
    #[test]
    fn a_v1_pak_still_reads_and_its_entries_are_not_failed_for_hash_zero() {
        let a = AssetId::new_random();
        let b = AssetId::new_random();
        let payload_a = randomish_bytes(5000);
        let payload_b = randomish_bytes(300_000);
        let v1 = as_v1(&make_hashed_test_pak(
            vec![(a, payload_a.clone()), (b, payload_b.clone())],
            true,
        ));
        assert_eq!(header_version(&v1), 1);
        let reader =
            Arc::new(PakReader::from_bytes(v1.clone(), "v1.fpak", v1.len() as u64).expect("a v1 pak opens"));
        assert_eq!(reader.version(), 1);
        assert!(
            reader.toc.entries.iter().all(|e| e.hash == 0),
            "v1 entries record no hash"
        );
        assert_eq!(reader.read_decompressed(a).expect("a"), payload_a);
        assert_eq!(&*reader.read_shared(b).expect("b"), payload_b.as_slice());
        assert_eq!(reader.entry_hashes_computed(), 0, "a v1 entry is never hashed");
        assert!(!reader.entry_verified(a));

        // The same-length flip in a raw v1 entry is not caught here (the whole-file `pak_verify`
        // is v1's only check): the read succeeds with the flipped byte. (A raw entry: a flip inside
        // lz4 blocks is usually an lz4 error rather than wrong bytes.)
        let v1 = as_v1(&make_hashed_test_pak(vec![(a, payload_a.clone())], false));
        let reader = PakReader::from_bytes(v1.clone(), "v1.fpak", v1.len() as u64).expect("raw v1");
        assert_eq!(reader.read_decompressed(a).expect("raw v1 entry"), payload_a);
        let offset = reader.entry(a).expect("a").offset as usize;
        let mut flipped = v1.clone();
        flipped[offset + 7] ^= 0x01;
        let reader = PakReader::from_bytes(flipped.clone(), "v1.fpak", flipped.len() as u64).expect("open");
        let read = reader
            .read_decompressed(a)
            .expect("a v1 entry is not failed for hash 0");
        assert_ne!(read, payload_a);
    }

    /// A v2 entry written without a hash (`hash == 0`, a hand-built pak) is not checked either.
    #[test]
    fn a_v2_entry_without_a_recorded_hash_is_not_checked() {
        let a = AssetId::new_random();
        let bytes = make_test_pak(vec![(a, randomish_bytes(4000))], false);
        let reader = PakReader::from_bytes(bytes.clone(), "x.fpak", bytes.len() as u64).expect("open");
        assert_eq!(reader.version(), FPAK_VERSION);
        reader.read_decompressed(a).expect("read");
        assert_eq!(reader.entry_hashes_computed(), 0);
    }

    #[test]
    fn version_3_is_rejected() {
        let header = encode_pak_header(FPAK_VERSION + 1, 0, 60, 10, &[0u8; 32]);
        assert_eq!(FPAK_VERSION + 1, 3);
        let mut bytes = vec![0u8; 100];
        bytes[..60].copy_from_slice(&header);
        let result = PakReader::from_bytes(bytes, "future.fpak", 100);
        assert!(
            matches!(
                result,
                Err(PakError::UnsupportedVersion {
                    found: 3,
                    supported: 2
                })
            ),
            "{:?}",
            result.err()
        );
        for version in [FPAK_MIN_VERSION, FPAK_VERSION] {
            let header = encode_pak_header(version, 0, 60, 0, &[0u8; 32]);
            assert!(PakHeader::from_bytes(&header).is_ok(), "v{version} reads");
        }
    }

    /// `upgrade_pak_bytes` rewrites a v1 pak as v2 without a re-cook: the data area and the content
    /// hash stay byte for byte, every entry gains its hash, and the result catches a flip.
    #[test]
    fn a_v1_pak_upgrades_in_place_to_v2_with_entry_hashes() {
        let a = AssetId::new_random();
        let b = AssetId::new_random();
        let payload_a = randomish_bytes(7000);
        let payload_b = randomish_bytes(300_000);
        let v2_written = make_hashed_test_pak(vec![(a, payload_a.clone()), (b, payload_b.clone())], true);
        let v1 = as_v1(&v2_written);
        let upgraded = upgrade_pak_bytes(&v1).expect("upgrade");
        assert_eq!(
            upgraded, v2_written,
            "the upgrade writes what the v2 writer writes"
        );
        assert_eq!(
            upgrade_pak_bytes(&upgraded).expect("current"),
            upgraded,
            "a v2 pak is unchanged"
        );

        let header = PakHeader::from_bytes(&upgraded).expect("header");
        let old = PakHeader::from_bytes(&v1).expect("old header");
        assert_eq!(header.content_hash, old.content_hash);
        assert_eq!(
            upgraded[60..header.toc_offset as usize],
            v1[60..old.toc_offset as usize]
        );
        let mut content = upgraded[..header.toc_offset as usize].to_vec();
        content[..60].fill(0);
        assert_eq!(
            *blake3::hash(&content).as_bytes(),
            header.content_hash,
            "pak_verify still matches"
        );

        let reader = PakReader::from_bytes(upgraded.clone(), "up.fpak", upgraded.len() as u64).expect("open");
        assert_eq!(reader.version(), FPAK_VERSION);
        assert_eq!(reader.read_decompressed(a).expect("a"), payload_a);
        assert_eq!(reader.read_decompressed(b).expect("b"), payload_b);
        assert_eq!(reader.entry_hashes_computed(), 2);

        let mut flipped = upgraded.clone();
        flipped[reader.entry(a).expect("a").offset as usize] ^= 0x01;
        let reader = PakReader::from_bytes(flipped.clone(), "up.fpak", flipped.len() as u64).expect("open");
        assert!(is_entry_corrupt(&reader.read_decompressed(a)));

        // What the reader refuses, the upgrade refuses.
        assert!(matches!(upgrade_pak_bytes(&[0u8; 100]), Err(PakError::BadMagic)));
        let mut future = v1.clone();
        future[4..8].copy_from_slice(&3u32.to_le_bytes());
        assert!(matches!(
            upgrade_pak_bytes(&future),
            Err(PakError::UnsupportedVersion { found: 3, .. })
        ));
        let mut cut = v1.clone();
        cut.truncate(old.toc_offset as usize + 2);
        assert!(
            upgrade_pak_bytes(&cut).is_err(),
            "a cut TOC is an error, not a panic"
        );
    }

    /// A verified entry is checked again after the mapped file is rewritten in place (same length,
    /// new modification time): the bitset is cleared when the change is seen.
    #[cfg(unix)]
    #[test]
    fn an_entry_rewritten_in_place_after_its_check_is_checked_again() {
        use std::os::unix::fs::FileExt as _;
        let a = AssetId::new_random();
        let payload = randomish_bytes(5000);
        let bytes = make_hashed_test_pak(vec![(a, payload.clone())], false);
        let dir = regia_test_utils::unique_temp_dir("pak-entry-hash-rewrite");
        let path = dir.join("rewritten.fpak");
        std::fs::write(&path, &bytes).expect("write pak");
        let reader = PakReader::open(&path).expect("open");
        assert_eq!(reader.read_decompressed(a).expect("first read"), payload);
        assert!(reader.entry_verified(a));

        let offset = reader.entry(a).expect("a").offset;
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .expect("open for writing");
        file.write_all_at(&[payload[3] ^ 0x01], offset + 3)
            .expect("flip in place");
        let stamped = std::fs::metadata(&path)
            .and_then(|m| m.modified())
            .expect("mtime")
            + std::time::Duration::from_secs(5);
        file.set_modified(stamped).expect("re-stamp");
        drop(file);

        assert!(
            is_entry_corrupt(&reader.read_decompressed(a)),
            "checked again after the change"
        );
        assert!(!reader.entry_verified(a));
        drop(reader);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Every single-bit flip of every stored byte of a hashed entry, raw or compressed, fails that
    /// entry's first read with `pak_entry_corrupt` (never a panic, never wrong bytes), and leaves
    /// the other entry readable.
    #[test]
    fn no_flipped_byte_of_a_hashed_entry_ever_decodes() {
        let raw_id = AssetId::new_random();
        let lz4_id = AssetId::new_random();
        let raw = randomish_bytes(97);
        let packed = randomish_bytes(700);
        for compressed in [false, true] {
            let bytes =
                make_hashed_test_pak(vec![(raw_id, raw.clone()), (lz4_id, packed.clone())], compressed);
            let clean = PakReader::from_bytes(bytes.clone(), "x.fpak", bytes.len() as u64).expect("open");
            for (id, other, other_payload) in [(raw_id, lz4_id, &packed), (lz4_id, raw_id, &raw)] {
                let entry = clean.entry(id).cloned().expect("entry");
                for at in entry.offset..entry.offset + entry.compressed_size {
                    for bit in [0x01u8, 0x80] {
                        let mut flipped = bytes.clone();
                        flipped[at as usize] ^= bit;
                        let reader = PakReader::from_bytes(flipped, "x.fpak", bytes.len() as u64)
                            .expect("the TOC is intact");
                        let read = reader.read_decompressed(id);
                        assert!(
                            is_entry_corrupt(&read),
                            "compressed={compressed} byte {at} bit {bit:#x}: {read:?}"
                        );
                        assert_eq!(
                            &reader.read_decompressed(other).expect("other entry"),
                            other_payload
                        );
                    }
                }
            }
        }
    }

    /// The writer's hash definition: the first 8 bytes of blake3, little-endian.
    #[test]
    fn the_entry_hash_is_the_blake3_prefix() {
        let digest = blake3::hash(b"regia");
        let mut prefix = [0u8; 8];
        prefix.copy_from_slice(&digest.as_bytes()[..8]);
        assert_eq!(pak_entry_hash(b"regia"), u64::from_le_bytes(prefix));
        assert_ne!(pak_entry_hash(&[]), 0, "an empty entry still records a hash");
    }

    /// A sealed pak (ADR-13430) opens with its key, serves the same entries as the plain pak, and
    /// is refused without a key or with another project's key.
    #[test]
    fn sealed_pak_opens_with_its_key_and_refuses_others() {
        use crate::pak_seal::{ContentKey, SealError, seal};
        let id = AssetId::new_random();
        let payload = randomish_bytes(150_000);
        let plain = make_hashed_test_pak(vec![(id, payload.clone())], true);
        let key = ContentKey::from_bytes([0x11; 32]);
        let dir = regia_test_utils::unique_temp_dir("pak-sealed-open");
        let path = dir.join("base.fpak");
        std::fs::write(&path, seal(&plain, &key).expect("seal")).expect("write");

        let reader = PakReader::open_with_key(&path, Some(&key)).expect("open sealed");
        assert!(!reader.is_mapped(), "a sealed pak is served from owned bytes");
        assert_eq!(reader.read_decompressed(id).expect("entry"), payload);
        assert_eq!(reader.len_bytes(), plain.len() as u64);

        let none = PakReader::open_with_key(&path, None).err().expect("no key");
        assert!(matches!(none, PakError::Sealed(SealError::NoKey)), "{none}");
        let other = ContentKey::from_bytes([0x22; 32]);
        let wrong = PakReader::open_with_key(&path, Some(&other))
            .err()
            .expect("wrong key");
        assert!(
            matches!(wrong, PakError::Sealed(SealError::WrongKey { .. })),
            "{wrong}"
        );

        let mut bytes = std::fs::read(&path).expect("read");
        let last = bytes.len() - 1;
        bytes[last] ^= 1;
        std::fs::write(&path, &bytes).expect("write");
        let tampered = PakReader::open_with_key(&path, Some(&key))
            .err()
            .expect("tampered");
        assert!(
            matches!(tampered, PakError::Sealed(SealError::Tampered { .. })),
            "{tampered}"
        );

        // A plain pak still opens (mapped) whatever key is given.
        let plain_path = dir.join("plain.fpak");
        std::fs::write(&plain_path, &plain).expect("write");
        assert!(
            PakReader::open_with_key(&plain_path, Some(&key))
                .expect("plain")
                .is_mapped()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `PakReader::open` and `from_bytes` (the Android path) unseal with the installed key. Every
    /// test that installs a key installs this same one, so parallel tests never race on it.
    #[test]
    fn sealed_pak_opens_with_the_installed_key() {
        use crate::pak_seal::{ContentKey, install_content_key, seal};
        let key = ContentKey::from_bytes(crate::pak_seal::tests_shared_key());
        install_content_key(key.clone());
        let id = AssetId::new_random();
        let payload = randomish_bytes(5_000);
        let sealed = seal(&make_test_pak(vec![(id, payload.clone())], false), &key).expect("seal");
        let dir = regia_test_utils::unique_temp_dir("pak-sealed-installed");
        let path = dir.join("base.fpak");
        std::fs::write(&path, &sealed).expect("write");
        let reader = PakReader::open(&path).expect("open with the installed key");
        assert_eq!(reader.read_decompressed(id).expect("entry"), payload);
        let len = sealed.len() as u64;
        let reader = PakReader::from_bytes(sealed, "base.fpak", len).expect("from_bytes");
        assert_eq!(reader.read_decompressed(id).expect("entry"), payload);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A mapped v2 pak rewritten in place a second time after an earlier rewrite already tripped
    /// the changed-file guard must still catch same-length corruption on the next read rather than
    /// trusting a verified bit cached between the two rewrites.
    #[cfg(unix)]
    #[test]
    fn kib_stream_upgrade_concurrency_repeated_in_place_rewrite_retains_first_read_integrity() {
        use std::os::unix::fs::FileExt as _;
        let a = AssetId::new_random();
        let b = AssetId::new_random();
        let payload_a = randomish_bytes(5000);
        let payload_b = randomish_bytes(6000);
        let bytes = make_hashed_test_pak(vec![(a, payload_a.clone()), (b, payload_b.clone())], false);
        let dir = regia_test_utils::unique_temp_dir("kib-pak-repeated-rewrite");
        let path = dir.join("mutated.fpak");
        std::fs::write(&path, &bytes).expect("write pak");

        let reader = PakReader::open(&path).expect("open");
        assert_eq!(reader.read_decompressed(a).expect("first read a"), payload_a);
        assert!(reader.entry_verified(a));

        // Rewrite #1: corrupt entry A in place and bump mtime so the reader switches off zero-copy.
        let off_a = reader.entry(a).expect("a").offset;
        let off_b = reader.entry(b).expect("b").offset;
        {
            let file = std::fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .expect("open rw1");
            file.write_all_at(&[payload_a[5] ^ 0x01], off_a + 5)
                .expect("flip a");
            let stamped = std::fs::metadata(&path)
                .and_then(|m| m.modified())
                .expect("mtime")
                + std::time::Duration::from_secs(5);
            file.set_modified(stamped).expect("stamp 1");
        }
        assert!(is_entry_corrupt(&reader.read_decompressed(a)));
        assert_eq!(
            reader
                .read_decompressed(b)
                .expect("entry b still intact after rewrite 1"),
            payload_b
        );

        // Rewrite #2: now corrupt entry B in place at the same length.
        {
            let file = std::fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .expect("open rw2");
            file.write_all_at(&[payload_b[7] ^ 0x80], off_b + 7)
                .expect("flip b");
            let stamped = std::fs::metadata(&path)
                .and_then(|m| m.modified())
                .expect("mtime")
                + std::time::Duration::from_secs(10);
            file.set_modified(stamped).expect("stamp 2");
        }
        assert!(
            is_entry_corrupt(&reader.read_decompressed(b)),
            "a second in-place rewrite after `changed` was already set must still fail with pak_entry_corrupt"
        );
        drop(reader);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Two concurrent threads reading an unverified v2 pak (intact and corrupt entries) plus
    /// concurrent atomic publication (tmp + rename) over the pak path retain first-read integrity.
    #[test]
    fn kib_stream_upgrade_concurrency_two_concurrent_loads_and_atomic_publication() {
        let ok_id = AssetId::new_random();
        let bad_id = AssetId::new_random();
        let ok_payload = randomish_bytes(9000);
        let bad_payload = randomish_bytes(8000);
        let clean = make_hashed_test_pak(
            vec![(ok_id, ok_payload.clone()), (bad_id, bad_payload.clone())],
            false,
        );
        let bad_off = PakReader::from_bytes(clean.clone(), "clean.fpak", clean.len() as u64)
            .expect("clean")
            .entry(bad_id)
            .expect("bad")
            .offset as usize;
        let mut damaged = clean.clone();
        damaged[bad_off + 11] ^= 0x04;

        let shared =
            Arc::new(PakReader::from_bytes(damaged, "shared.fpak", clean.len() as u64).expect("damaged"));
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let mut handles = Vec::new();
        for _ in 0..2 {
            let reader = Arc::clone(&shared);
            let gate = Arc::clone(&barrier);
            let expected_ok = ok_payload.clone();
            handles.push(std::thread::spawn(move || {
                gate.wait();
                let bad_res = reader.read_decompressed(bad_id);
                assert!(is_entry_corrupt(&bad_res), "concurrent corrupt read: {bad_res:?}");
                let ok_res = reader.read_shared(ok_id).expect("concurrent intact read");
                assert_eq!(&*ok_res, expected_ok.as_slice());
            }));
        }
        for handle in handles {
            handle.join().expect("worker");
        }
        assert!(shared.entry_verified(ok_id));
        assert!(!shared.entry_verified(bad_id));

        // Atomic publication: upgrade v1 -> v2 via tmp + rename while an earlier reader stays open.
        let dir = regia_test_utils::unique_temp_dir("kib-pak-atomic-publish");
        let path = dir.join("content.fpak");
        let v1 = as_v1(&clean);
        std::fs::write(&path, &v1).expect("write v1");
        let old_reader = PakReader::open(&path).expect("open v1");
        let upgraded = upgrade_pak_bytes(&v1).expect("upgrade");
        let tmp = dir.join("content.fpak.tmp");
        std::fs::write(&tmp, &upgraded).expect("write tmp");
        std::fs::rename(&tmp, &path).expect("atomic rename");

        assert_eq!(
            old_reader.read_decompressed(ok_id).expect("old reader"),
            ok_payload
        );
        let new_reader = PakReader::open(&path).expect("open published v2");
        assert_eq!(new_reader.version(), FPAK_VERSION);
        assert_eq!(
            new_reader.read_decompressed(ok_id).expect("new reader ok"),
            ok_payload
        );
        assert_eq!(
            new_reader.read_decompressed(bad_id).expect("new reader bad"),
            bad_payload
        );
        assert_eq!(new_reader.entry_hashes_computed(), 2);
        drop(new_reader);
        drop(old_reader);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
