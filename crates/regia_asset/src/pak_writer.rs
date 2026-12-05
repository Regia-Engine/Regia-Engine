// SPDX-License-Identifier: MPL-2.0
//! Streaming `.fpak` writer (`docs/specs/12-assets.md` § 5, ADR-13215): writes a pak entry by
//! entry to disk, so a pak of tens of gigabytes is written in a few megabytes of memory.
//!
//! [`PakStreamWriter`] lays entries out exactly as the cook's in-memory writer
//! (`regia_asset_pipeline::pak_writer::write_pak`) does: 4096-aligned blobs, lz4 in 256 KiB blocks
//! behind a `u32` block-start table, an entry stored raw when lz4 does not save enough (or would
//! trip the reader's [`FPAK_MAX_BLOCK_RATIO`] cap, or a block start would pass 4 GiB), entries
//! with identical payload bytes sharing one blob, the v2 per-entry hash, a postcard table of
//! contents, and the blake3 content hash of every byte before the TOC with the header slot zeroed.
//! Entries added in ascending id order give the same file, byte for byte, as `write_pak` with the
//! same entries, manifest and options (tested in `regia_asset_pipeline`'s `pak_stream_writer`).
//!
//! # Memory
//!
//! The writer holds one 256 KiB source block, its lz4 form, a 256 KiB read-back buffer, the block
//! table of the current entry (4 bytes per block) and, per entry, its TOC row, manifest row and a
//! 32-byte dedupe key. Payload bytes never accumulate: blocks go to the file as they compress.
//!
//! # Write order
//!
//! A compressed entry's block table precedes its blocks but depends on their lengths, so the
//! table slot is written as zeros, the blocks follow, and the table is written into its slot when
//! the entry ends; the entry's stored bytes are then read back once to hash them in file order
//! (the entry hash and the content hash both cover the table first). An entry lz4 does not shrink
//! enough is cut back to its aligned offset and copied again raw from the source, which is why a
//! source must seek. A duplicate payload is cut back to where the entry began.
//!
//! The pak is written to a hidden temporary file beside the destination, synced, reopened with
//! [`PakReader`] to check the header and TOC, and renamed over the destination by
//! [`PakStreamWriter::finish`]: a reader never maps a half-written pak. A writer dropped without
//! `finish` deletes its temporary file.
//!
//! # Shards
//!
//! [`PakShardWriter`] spreads entries over numbered paks that each stay at or under a byte cap
//! (a store's per-file limit), rolling to the next pak before an entry that could cross it.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use regia_core::id::TypePathHash;

use crate::id::AssetId;
use crate::manifest::ManifestEntry;
use crate::pak::{
    FPAK_BLOB_ALIGNMENT, FPAK_COMPRESS_BLOCK_SIZE, FPAK_MAX_BLOCK_RATIO, FPAK_VERSION, PakEntry, PakError,
    PakReader, PakToc, encode_pak_header, flags,
};

/// Bytes of the fixed pak header at the start of every file.
const HEADER_LEN: u64 = 60;

/// Largest postcard length prefix of a sequence (a `u64` varint).
const MAX_VARINT_LEN: u64 = 10;

/// Error code: the destination, its temporary file or a source file could not be read or written.
pub const PAK_WRITE_IO: &str = "pak_write_io";
/// Error code: an asset id was added twice to one pak.
pub const PAK_WRITE_DUPLICATE_ID: &str = "pak_write_duplicate_id";
/// Error code: a source's length changed while it was being written into the pak.
pub const PAK_WRITE_SOURCE_CHANGED: &str = "pak_write_source_changed";
/// Error code: the table of contents could not be encoded.
pub const PAK_WRITE_TOC_ENCODE: &str = "pak_write_toc_encode";
/// Error code: the finished pak did not reopen with [`PakReader`] as written.
pub const PAK_WRITE_VERIFY: &str = "pak_write_verify";
/// Error code: one entry alone could exceed a [`PakShardWriter`]'s byte cap.
pub const PAK_SHARD_ENTRY_TOO_LARGE: &str = "pak_shard_entry_too_large";

/// Options of a [`PakStreamWriter`]; the defaults match `regia_asset_pipeline`'s
/// `PakWriteOptions::default()`.
#[derive(Clone, Debug, PartialEq)]
pub struct PakStreamOptions {
    /// lz4 block-compress entries (sets the header's [`flags::COMPRESSED`] bit). Default `true`.
    pub compress: bool,
    /// With `compress`: the smallest fraction of an entry's bytes lz4 must save for the entry to be
    /// stored compressed (block table counted as stored bytes); clamped to `0.0..=1.0`, NaN reads
    /// as `0.0`. Default `0.0`: every entry lz4 shrinks at all stays compressed (ADR-7971).
    pub min_ratio: f32,
    /// File names of paks this one depends on, stored in the TOC (mount order, spec 12 § 5).
    pub dependencies: Vec<String>,
}

impl Default for PakStreamOptions {
    fn default() -> Self {
        Self {
            compress: true,
            min_ratio: 0.0,
            dependencies: Vec::new(),
        }
    }
}

/// Errors of [`PakStreamWriter`] and [`PakShardWriter`]. [`PakStreamError::code`] is the stable
/// error code.
#[derive(Debug, thiserror::Error)]
pub enum PakStreamError {
    /// A file could not be read or written.
    #[error("{PAK_WRITE_IO}: {path}: {source}")]
    Io {
        /// The file (the pak's temporary file, the destination, or a source).
        path: PathBuf,
        /// The IO error.
        source: io::Error,
    },
    /// The asset id is already in this pak.
    #[error("{PAK_WRITE_DUPLICATE_ID}: asset {0} was already added to this pak")]
    DuplicateId(AssetId),
    /// A source held a different number of bytes than declared (a file changed while it was read).
    #[error(
        "{PAK_WRITE_SOURCE_CHANGED}: asset {id}: expected {expected} bytes from the source, it changed while read"
    )]
    SourceChanged {
        /// The entry being written.
        id: AssetId,
        /// The declared length.
        expected: u64,
    },
    /// The table of contents did not encode.
    #[error("{PAK_WRITE_TOC_ENCODE}: {0}")]
    TocEncode(postcard::Error),
    /// The finished pak did not reopen as written.
    #[error("{PAK_WRITE_VERIFY}: {path}: {reason}")]
    Verify {
        /// The temporary file that was checked (deleted afterwards).
        path: PathBuf,
        /// What the reader reported.
        reason: String,
    },
    /// An entry could exceed the shard byte cap even alone in a fresh shard.
    #[error(
        "{PAK_SHARD_ENTRY_TOO_LARGE}: asset {id} ({size} bytes) could make a pak of {bound} bytes, over the {cap}-byte shard cap"
    )]
    EntryTooLarge {
        /// The entry.
        id: AssetId,
        /// Its payload bytes.
        size: u64,
        /// The largest pak it could produce alone.
        bound: u64,
        /// The cap.
        cap: u64,
    },
}

impl PakStreamError {
    /// The stable error code (lowercase ascii): one of the `PAK_WRITE_*` / `PAK_SHARD_*` constants.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Io { .. } => PAK_WRITE_IO,
            Self::DuplicateId(_) => PAK_WRITE_DUPLICATE_ID,
            Self::SourceChanged { .. } => PAK_WRITE_SOURCE_CHANGED,
            Self::TocEncode(_) => PAK_WRITE_TOC_ENCODE,
            Self::Verify { .. } => PAK_WRITE_VERIFY,
            Self::EntryTooLarge { .. } => PAK_SHARD_ENTRY_TOO_LARGE,
        }
    }
}

/// Whether an entry whose lz4 form (block table plus blocks) is `stored` bytes stays compressed
/// for a `raw`-byte payload: it must be smaller and save at least `min_ratio` of `raw`. Exact
/// integer compare at parts-per-million precision, so 15 % of 100 bytes is 15 bytes. Decreasing in
/// `stored`: once false while blocks are still being added, it stays false.
#[must_use]
pub fn pak_keeps_compressed(stored: u64, raw: u64, min_ratio: f32) -> bool {
    if stored >= raw {
        return false;
    }
    let ratio = if min_ratio.is_nan() {
        0.0
    } else {
        f64::from(min_ratio.clamp(0.0, 1.0))
    };
    let ppm = (ratio * 1_000_000.0).round() as u128;
    u128::from(raw - stored) * 1_000_000 >= ppm * u128::from(raw)
}

/// `n` rounded up to the next multiple of [`FPAK_BLOB_ALIGNMENT`].
fn align_up(n: u64) -> u64 {
    n.div_ceil(FPAK_BLOB_ALIGNMENT) * FPAK_BLOB_ALIGNMENT
}

/// The first 8 bytes (little-endian) of a blake3 digest: [`crate::pak_entry_hash`]'s value for the
/// hashed bytes.
fn hash_prefix(digest: &blake3::Hash) -> u64 {
    let mut prefix = [0u8; 8];
    prefix.copy_from_slice(&digest.as_bytes()[..8]);
    u64::from_le_bytes(prefix)
}

/// Payload bytes the writer pulls from: a seekable reader of a declared length.
trait Source: Read + Seek {}
impl<T: Read + Seek> Source for T {}

/// What the compressed attempt at an entry ended in.
enum Compressed {
    /// Written and committed.
    Done,
    /// The payload equals an earlier entry's (`at` in the TOC); the file was cut back.
    Duplicate(usize),
    /// lz4 did not pay: the file was cut back to the entry's offset, store it raw.
    Raw,
}

/// Writes one `.fpak` entry by entry with bounded memory (see the module docs).
///
/// ```no_run
/// # fn main() -> Result<(), regia_asset::PakStreamError> {
/// use regia_asset::{AssetId, PakStreamOptions, PakStreamWriter};
/// let mut pak = PakStreamWriter::create("out/world.fpak".as_ref(), PakStreamOptions::default())?;
/// pak.add_blob(AssetId(regia_core::id::Guid::from_u128(1)), "my_game::Level", Some("levels/a.level"), b"bytes")?;
/// pak.add_file(AssetId(regia_core::id::Guid::from_u128(2)), "my_game::Terrain", Some("terrain/a.bin"), "cooked/a.bin".as_ref())?;
/// let toc = pak.finish()?;
/// assert_eq!(toc.entries.len(), 2);
/// # Ok(()) }
/// ```
pub struct PakStreamWriter {
    path: PathBuf,
    tmp: PathBuf,
    file: Option<File>,
    options: PakStreamOptions,
    /// End of the committed bytes (the file length between entries).
    pos: u64,
    /// blake3 of every committed byte, starting with the zeroed header slot.
    content: blake3::Hasher,
    entries: Vec<PakEntry>,
    manifest: Vec<ManifestEntry>,
    ids: HashSet<AssetId>,
    /// TOC row of the first entry stored with each payload hash.
    blobs: HashMap<[u8; 32], usize>,
    /// Upper bound of the encoded TOC length (sequence prefixes at their widest, entry rows with
    /// widest varints, exact manifest rows and dependencies).
    toc_bound: u64,
    block: Vec<u8>,
    readback: Vec<u8>,
}

impl PakStreamWriter {
    /// Starts a pak that [`PakStreamWriter::finish`] moves to `path` (created with its parent
    /// directories; an existing file is replaced only at `finish`).
    ///
    /// # Errors
    ///
    /// [`PakStreamError::Io`] when the directory or the temporary file cannot be created.
    pub fn create(path: &Path, options: PakStreamOptions) -> Result<Self, PakStreamError> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let io_at = |p: &Path| {
            let p = p.to_path_buf();
            move |source| PakStreamError::Io { path: p, source }
        };
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(io_at(parent))?;
        }
        let name = path
            .file_name()
            .map_or_else(|| "pak".into(), |n| n.to_string_lossy());
        let tmp = path.with_file_name(format!(
            ".{name}.{}-{}.stream.tmp",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(io_at(&tmp))?;
        let header_slot = [0u8; HEADER_LEN as usize];
        if let Err(source) = file.write_all(&header_slot) {
            drop(file);
            let _ = std::fs::remove_file(&tmp);
            return Err(PakStreamError::Io { path: tmp, source });
        }
        let mut content = blake3::Hasher::new();
        content.update(&header_slot);
        let deps_len = postcard::to_allocvec(&options.dependencies)
            .map_err(PakStreamError::TocEncode)?
            .len() as u64;
        Ok(Self {
            path: path.to_path_buf(),
            tmp,
            file: Some(file),
            options,
            pos: HEADER_LEN,
            content,
            entries: Vec::new(),
            manifest: Vec::new(),
            ids: HashSet::new(),
            blobs: HashMap::new(),
            toc_bound: 2 * MAX_VARINT_LEN + deps_len,
            block: vec![0; FPAK_COMPRESS_BLOCK_SIZE],
            readback: vec![0; FPAK_COMPRESS_BLOCK_SIZE],
        })
    }

    /// The destination path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Entries added so far.
    #[must_use]
    pub fn entry_count(&self) -> usize {
        self.entries.len()
    }

    /// Bytes written so far (header slot, blobs and padding; the TOC comes at `finish`).
    #[must_use]
    pub fn data_len(&self) -> u64 {
        self.pos
    }

    /// The largest the finished pak could be if a `size`-byte entry with `manifest` were added now
    /// (alignment, the payload stored raw, and the TOC at its widest). [`PakShardWriter`] rolls
    /// to a new pak when this passes its cap.
    #[must_use]
    pub fn len_bound_with(&self, id: AssetId, size: u64, manifest: Option<&ManifestEntry>) -> u64 {
        align_up(self.pos)
            .saturating_add(size)
            .saturating_add(self.toc_bound)
            .saturating_add(widest_entry_len(id))
            .saturating_add(manifest.map_or(0, manifest_len))
    }

    /// Adds an entry from bytes in memory. `type_path` is the reflect path of the cooked type (the
    /// TOC stores its [`TypePathHash`]); `manifest_path`, when given, adds a manifest row so
    /// `load_path` finds the entry.
    ///
    /// # Errors
    ///
    /// [`PakStreamError::DuplicateId`] for an id already added; [`PakStreamError::Io`] when the
    /// temporary file cannot be written.
    pub fn add_blob(
        &mut self,
        id: AssetId,
        type_path: &str,
        manifest_path: Option<&str>,
        bytes: &[u8],
    ) -> Result<(), PakStreamError> {
        let row = manifest_row(id, type_path, manifest_path);
        self.add_entry(
            id,
            TypePathHash::of(type_path),
            row,
            &mut io::Cursor::new(bytes),
            bytes.len() as u64,
            None,
        )
    }

    /// Adds an entry streamed from the file at `source` (read in 256 KiB blocks, twice when lz4
    /// does not pay and the entry is stored raw). See [`PakStreamWriter::add_blob`].
    ///
    /// # Errors
    ///
    /// [`PakStreamError::Io`] when `source` cannot be read; [`PakStreamError::SourceChanged`] when
    /// its length changes while it is read; as [`PakStreamWriter::add_blob`].
    pub fn add_file(
        &mut self,
        id: AssetId,
        type_path: &str,
        manifest_path: Option<&str>,
        source: &Path,
    ) -> Result<(), PakStreamError> {
        let io_err = |source_err| PakStreamError::Io {
            path: source.to_path_buf(),
            source: source_err,
        };
        let mut file = File::open(source).map_err(io_err)?;
        let len = file.metadata().map_err(io_err)?.len();
        let row = manifest_row(id, type_path, manifest_path);
        self.add_entry(id, TypePathHash::of(type_path), row, &mut file, len, Some(source))
    }

    /// Adds an entry of exactly `len` bytes read from `reader` from its current position, with a
    /// type tag already hashed and an optional manifest row (the lower-level form of
    /// [`PakStreamWriter::add_blob`]).
    ///
    /// # Errors
    ///
    /// As [`PakStreamWriter::add_file`].
    pub fn add_reader<R: Read + Seek>(
        &mut self,
        id: AssetId,
        type_tag: TypePathHash,
        manifest: Option<ManifestEntry>,
        reader: &mut R,
        len: u64,
    ) -> Result<(), PakStreamError> {
        self.add_entry(id, type_tag, manifest, reader, len, None)
    }

    /// Adds a manifest row on its own: a path for an entry added without one, or a path whose
    /// asset lives in another pak (a cook manifest lists every cooked asset). Rows keep the order
    /// they are added in.
    pub fn add_manifest_entry(&mut self, entry: ManifestEntry) {
        self.toc_bound = self.toc_bound.saturating_add(manifest_len(&entry));
        self.manifest.push(entry);
    }

    fn add_entry(
        &mut self,
        id: AssetId,
        type_tag: TypePathHash,
        manifest: Option<ManifestEntry>,
        src: &mut dyn Source,
        len: u64,
        src_path: Option<&Path>,
    ) -> Result<(), PakStreamError> {
        if self.ids.contains(&id) {
            return Err(PakStreamError::DuplicateId(id));
        }
        let entry_start = self.pos;
        let offset = align_up(entry_start);
        let src_path = src_path.unwrap_or(Path::new("<source>"));
        let start = src
            .stream_position()
            .map_err(|source| io_error(src_path, source))?;
        let mut result = self.write_padding(entry_start, offset);
        if result.is_ok() && self.options.compress && len > 0 {
            result = match self.try_compressed(id, type_tag, src, len, src_path, offset) {
                Ok(Compressed::Done) => Ok(None),
                Ok(Compressed::Duplicate(at)) => self.cut_to(entry_start).map(|()| Some(at)),
                Ok(Compressed::Raw) => src
                    .seek(SeekFrom::Start(start))
                    .map_err(|source| io_error(src_path, source))
                    .and_then(|_| self.write_raw(id, type_tag, src, len, src_path, entry_start, offset)),
                Err(e) => Err(e),
            }
            .map(|dup| {
                if let Some(at) = dup {
                    self.push_alias(id, type_tag, at);
                }
            });
        } else if result.is_ok() {
            result = self
                .write_raw(id, type_tag, src, len, src_path, entry_start, offset)
                .map(|dup| {
                    if let Some(at) = dup {
                        self.push_alias(id, type_tag, at);
                    }
                });
        }
        if let Err(e) = result {
            // Leave the file as it was before this entry so the writer stays usable.
            let _ = self.cut_to(entry_start);
            return Err(e);
        }
        self.ids.insert(id);
        self.toc_bound = self.toc_bound.saturating_add(widest_entry_len(id));
        if let Some(row) = manifest {
            self.toc_bound = self.toc_bound.saturating_add(manifest_len(&row));
            self.manifest.push(row);
        }
        Ok(())
    }

    fn push_alias(&mut self, id: AssetId, type_tag: TypePathHash, at: usize) {
        if let Some(shared) = self.entries.get(at).cloned() {
            self.entries.push(PakEntry {
                id,
                type_tag,
                ..shared
            });
        }
    }

    /// The open temporary file (`None` only once `finish` has taken it).
    fn file(&mut self) -> io::Result<&mut File> {
        self.file
            .as_mut()
            .ok_or_else(|| io::Error::other("the pak file is already closed"))
    }

    fn tmp_err(&self) -> impl Fn(io::Error) -> PakStreamError + '_ {
        |source| PakStreamError::Io {
            path: self.tmp.clone(),
            source,
        }
    }

    /// Writes the zero padding from `from` to the aligned `offset`.
    fn write_padding(&mut self, from: u64, offset: u64) -> Result<(), PakStreamError> {
        let pad = [0u8; FPAK_BLOB_ALIGNMENT as usize];
        let n = (offset - from) as usize;
        let tmp = self.tmp.clone();
        self.file()
            .and_then(|file| {
                file.seek(SeekFrom::Start(from))?;
                file.write_all(&pad[..n])
            })
            .map_err(|source| PakStreamError::Io { path: tmp, source })
    }

    /// Truncates the temporary file to `len` and positions at its end.
    fn cut_to(&mut self, len: u64) -> Result<(), PakStreamError> {
        let tmp = self.tmp.clone();
        self.file()
            .and_then(|file| {
                file.set_len(len)?;
                file.seek(SeekFrom::Start(len)).map(|_| ())
            })
            .map_err(|source| PakStreamError::Io { path: tmp, source })
    }

    /// Fills `block` with the next source bytes; a source that ends early changed after its length
    /// was taken.
    fn read_block(
        src: &mut dyn Source,
        block: &mut [u8],
        id: AssetId,
        len: u64,
        src_path: &Path,
    ) -> Result<(), PakStreamError> {
        src.read_exact(block).map_err(|source| {
            if source.kind() == io::ErrorKind::UnexpectedEof {
                PakStreamError::SourceChanged { id, expected: len }
            } else {
                io_error(src_path, source)
            }
        })
    }

    /// Fails with [`PakStreamError::SourceChanged`] when the source has bytes past `len`.
    fn expect_end(
        src: &mut dyn Source,
        id: AssetId,
        len: u64,
        src_path: &Path,
    ) -> Result<(), PakStreamError> {
        let mut probe = [0u8; 1];
        match src.read(&mut probe) {
            Ok(0) => Ok(()),
            Ok(_) => Err(PakStreamError::SourceChanged { id, expected: len }),
            Err(source) => Err(io_error(src_path, source)),
        }
    }

    /// Writes the entry lz4-compressed at `offset` (padding already written), deciding at the end
    /// (or as soon as lz4 can no longer pay) whether it stays compressed.
    fn try_compressed(
        &mut self,
        id: AssetId,
        type_tag: TypePathHash,
        src: &mut dyn Source,
        len: u64,
        src_path: &Path,
        offset: u64,
    ) -> Result<Compressed, PakStreamError> {
        let block_size = FPAK_COMPRESS_BLOCK_SIZE as u64;
        let blocks = len.div_ceil(block_size);
        let table_len = blocks * 4;
        let mut starts: Vec<u32> = Vec::with_capacity(blocks as usize);
        let mut blocks_len: u64 = 0;
        let mut key = blake3::Hasher::new();
        let mut block = std::mem::take(&mut self.block);
        let written = (|| -> Result<bool, PakStreamError> {
            let table = vec![0u8; table_len as usize];
            let tmp = self.tmp.clone();
            self.file()
                .and_then(|file| file.write_all(&table))
                .map_err(|source| PakStreamError::Io {
                    path: tmp.clone(),
                    source,
                })?;
            let mut left = len;
            while left > 0 {
                let n = left.min(block_size) as usize;
                Self::read_block(src, &mut block[..n], id, len, src_path)?;
                left -= n as u64;
                // A block start past `u32::MAX` cannot go in the table: the entry is stored raw.
                let Ok(start) = u32::try_from(blocks_len) else {
                    return Ok(false);
                };
                key.update(&block[..n]);
                let lz4 = lz4_flex::compress_prepend_size(&block[..n]);
                self.file()
                    .and_then(|file| file.write_all(&lz4))
                    .map_err(|source| PakStreamError::Io {
                        path: tmp.clone(),
                        source,
                    })?;
                starts.push(start);
                blocks_len += lz4.len() as u64;
                // Stored bytes only grow: once lz4 cannot save `min_ratio`, it never will.
                if !pak_keeps_compressed(table_len + blocks_len, len, self.options.min_ratio) {
                    return Ok(false);
                }
            }
            Self::expect_end(src, id, len, src_path)?;
            // The reader refuses an entry that inflates more than `FPAK_MAX_BLOCK_RATIO` times its
            // stored lz4 bytes (a decompression-bomb guard): such a payload is stored raw.
            Ok(u128::from(len) <= u128::from(blocks_len) * FPAK_MAX_BLOCK_RATIO as u128)
        })();
        self.block = block;
        if !written? {
            self.cut_to(offset)?;
            return Ok(Compressed::Raw);
        }
        let key = *key.finalize().as_bytes();
        if let Some(&at) = self.blobs.get(&key)
            && self.entries.get(at).is_some_and(|e| e.size == len)
        {
            return Ok(Compressed::Duplicate(at));
        }
        let entry_start = self.pos;
        // The table goes into its slot; then the stored bytes are hashed in file order.
        let mut table = Vec::with_capacity(table_len as usize);
        for start in &starts {
            table.extend_from_slice(&start.to_le_bytes());
        }
        let stored = table_len + blocks_len;
        let tmp = self.tmp.clone();
        let mut readback = std::mem::take(&mut self.readback);
        let mut tentative = self.content.clone();
        tentative.update(&[0u8; FPAK_BLOB_ALIGNMENT as usize][..(offset - entry_start) as usize]);
        let hashed = (|| -> io::Result<blake3::Hash> {
            let file = self.file()?;
            file.seek(SeekFrom::Start(offset))?;
            file.write_all(&table)?;
            file.seek(SeekFrom::Start(offset))?;
            let mut entry_hash = blake3::Hasher::new();
            let mut left = stored;
            while left > 0 {
                let n = left.min(readback.len() as u64) as usize;
                file.read_exact(&mut readback[..n])?;
                entry_hash.update(&readback[..n]);
                tentative.update(&readback[..n]);
                left -= n as u64;
            }
            Ok(entry_hash.finalize())
        })();
        self.readback = readback;
        let digest = hashed.map_err(|source| PakStreamError::Io { path: tmp, source })?;
        self.content = tentative;
        self.blobs.insert(key, self.entries.len());
        self.entries.push(PakEntry {
            id,
            type_tag,
            offset,
            size: len,
            compressed_size: stored,
            block_table_offset: offset,
            hash: hash_prefix(&digest),
        });
        self.pos = offset + stored;
        Ok(Compressed::Done)
    }

    /// Copies the entry raw at `offset` (padding already written). Returns the TOC row of an
    /// earlier entry with the same payload instead, after cutting the file back to `entry_start`.
    #[allow(clippy::too_many_arguments)] // see ADR-13215: the entry's identity, source and placement
    fn write_raw(
        &mut self,
        id: AssetId,
        type_tag: TypePathHash,
        src: &mut dyn Source,
        len: u64,
        src_path: &Path,
        entry_start: u64,
        offset: u64,
    ) -> Result<Option<usize>, PakStreamError> {
        let mut tentative = self.content.clone();
        tentative.update(&[0u8; FPAK_BLOB_ALIGNMENT as usize][..(offset - entry_start) as usize]);
        let mut key = blake3::Hasher::new();
        let mut block = std::mem::take(&mut self.block);
        let copied = (|| -> Result<(), PakStreamError> {
            let mut left = len;
            while left > 0 {
                let n = left.min(block.len() as u64) as usize;
                Self::read_block(src, &mut block[..n], id, len, src_path)?;
                key.update(&block[..n]);
                tentative.update(&block[..n]);
                let tmp = self.tmp.clone();
                self.file()
                    .and_then(|file| file.write_all(&block[..n]))
                    .map_err(|source| PakStreamError::Io { path: tmp, source })?;
                left -= n as u64;
            }
            Self::expect_end(src, id, len, src_path)
        })();
        self.block = block;
        copied?;
        // Raw stored bytes are the payload: its blake3 is both the dedupe key and the entry hash.
        let digest = key.finalize();
        let key = *digest.as_bytes();
        if let Some(&at) = self.blobs.get(&key)
            && self.entries.get(at).is_some_and(|e| e.size == len)
        {
            self.cut_to(entry_start)?;
            return Ok(Some(at));
        }
        self.content = tentative;
        self.blobs.insert(key, self.entries.len());
        self.entries.push(PakEntry {
            id,
            type_tag,
            offset,
            size: len,
            compressed_size: len,
            block_table_offset: 0,
            hash: hash_prefix(&digest),
        });
        self.pos = offset + len;
        Ok(None)
    }

    /// Writes the TOC and the header, syncs, checks the file reopens with [`PakReader`] and renames
    /// it over the destination. TOC entries and manifest rows keep the order they were added in.
    /// Returns the table of contents written.
    ///
    /// # Errors
    ///
    /// [`PakStreamError::Io`], [`PakStreamError::TocEncode`], or [`PakStreamError::Verify`] when
    /// the written file does not reopen as written; the temporary file is deleted on every error.
    pub fn finish(mut self) -> Result<PakToc, PakStreamError> {
        let toc = PakToc {
            entries: std::mem::take(&mut self.entries),
            manifest: std::mem::take(&mut self.manifest),
            dependencies: std::mem::take(&mut self.options.dependencies),
        };
        let toc_bytes = postcard::to_allocvec(&toc).map_err(PakStreamError::TocEncode)?;
        let toc_offset = self.pos;
        let content_hash = *self.content.finalize().as_bytes();
        let pak_flags = if self.options.compress {
            flags::COMPRESSED
        } else {
            0
        };
        let header = encode_pak_header(
            FPAK_VERSION,
            pak_flags,
            toc_offset,
            toc_bytes.len() as u64,
            &content_hash,
        );
        let Some(mut file) = self.file.take() else {
            return Err(PakStreamError::Io {
                path: self.tmp.clone(),
                source: io::Error::other("the pak file is already closed"),
            });
        };
        let written = (|| -> io::Result<()> {
            file.seek(SeekFrom::Start(toc_offset))?;
            file.write_all(&toc_bytes)?;
            file.set_len(toc_offset + toc_bytes.len() as u64)?;
            file.seek(SeekFrom::Start(0))?;
            file.write_all(&header)?;
            file.sync_all()
        })();
        // Closed before the reopen and the rename: on Windows a reader opens a pak without write
        // sharing, and a pak renamed into place under an open write handle refuses every reader.
        drop(file);
        written.map_err(self.tmp_err())?;
        let reopened = PakReader::open(&self.tmp).map_err(|e: PakError| PakStreamError::Verify {
            path: self.tmp.clone(),
            reason: e.to_string(),
        })?;
        // The reader maps legacy type paths in the manifest to current ones, so rows compare by
        // path and id; entries and dependencies compare whole.
        let same_manifest = reopened.toc.manifest.len() == toc.manifest.len()
            && reopened
                .toc
                .manifest
                .iter()
                .zip(&toc.manifest)
                .all(|(a, b)| a.path == b.path && a.id == b.id);
        if reopened.toc.entries != toc.entries
            || reopened.toc.dependencies != toc.dependencies
            || !same_manifest
        {
            return Err(PakStreamError::Verify {
                path: self.tmp.clone(),
                reason: "the table of contents read back differs from the one written".into(),
            });
        }
        drop(reopened);
        std::fs::rename(&self.tmp, &self.path).map_err(|source| PakStreamError::Io {
            path: self.path.clone(),
            source,
        })?;
        // Renamed: nothing left for `Drop` to delete.
        self.tmp = PathBuf::new();
        Ok(toc)
    }
}

impl Drop for PakStreamWriter {
    fn drop(&mut self) {
        drop(self.file.take());
        if !self.tmp.as_os_str().is_empty() {
            let _ = std::fs::remove_file(&self.tmp);
        }
    }
}

fn io_error(path: &Path, source: io::Error) -> PakStreamError {
    PakStreamError::Io {
        path: path.to_path_buf(),
        source,
    }
}

fn manifest_row(id: AssetId, type_path: &str, path: Option<&str>) -> Option<ManifestEntry> {
    path.map(|path| ManifestEntry {
        path: path.to_string(),
        id,
        type_path: type_path.to_string(),
    })
}

/// Encoded length of a TOC entry row for `id` with every varint at its widest.
fn widest_entry_len(id: AssetId) -> u64 {
    let widest = PakEntry {
        id,
        type_tag: TypePathHash(u64::MAX),
        offset: u64::MAX,
        size: u64::MAX,
        compressed_size: u64::MAX,
        block_table_offset: u64::MAX,
        hash: u64::MAX,
    };
    // A row of fixed-size fields always encodes; the fallback is a generous constant bound.
    postcard::to_allocvec(&widest).map_or(128, |v| v.len() as u64)
}

/// Encoded length of a manifest row.
fn manifest_len(row: &ManifestEntry) -> u64 {
    postcard::to_allocvec(row).map_or_else(
        |_| (row.path.len() + row.type_path.len()) as u64 + 64,
        |v| v.len() as u64,
    )
}

/// One pak a [`PakShardWriter`] wrote.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PakShard {
    /// The pak file.
    pub path: PathBuf,
    /// Its table of contents.
    pub toc: PakToc,
    /// Its length in bytes (at most the writer's cap).
    pub len: u64,
}

/// Writes entries into numbered paks `<stem>_000.fpak`, `<stem>_001.fpak`, … in `dir`, each at most
/// `max_pak_bytes` long: before an entry that could push the open pak past the cap (counting its
/// payload stored raw, alignment and the widest TOC), the open pak is finished and the next one
/// started. The split depends only on the entries' order and sizes, so the same inputs give the
/// same shards. Payload dedupe works within one shard.
pub struct PakShardWriter {
    dir: PathBuf,
    stem: String,
    options: PakStreamOptions,
    cap: u64,
    current: Option<PakStreamWriter>,
    next_index: usize,
    done: Vec<PakShard>,
}

impl PakShardWriter {
    /// A sharded writer into `dir` (created when the first pak starts).
    #[must_use]
    pub fn new(dir: &Path, stem: &str, options: PakStreamOptions, max_pak_bytes: u64) -> Self {
        Self {
            dir: dir.to_path_buf(),
            stem: stem.to_string(),
            options,
            cap: max_pak_bytes,
            current: None,
            next_index: 0,
            done: Vec::new(),
        }
    }

    /// The paks finished so far (the open one is not listed until [`PakShardWriter::finish`]).
    #[must_use]
    pub fn finished(&self) -> &[PakShard] {
        &self.done
    }

    /// The writer of the pak the next `size`-byte entry goes into, rolling to a new pak first when
    /// the open one could pass the cap with it.
    fn writer_for(
        &mut self,
        id: AssetId,
        size: u64,
        manifest: Option<&ManifestEntry>,
    ) -> Result<&mut PakStreamWriter, PakStreamError> {
        let cap = self.cap;
        let fits = |w: &PakStreamWriter| w.len_bound_with(id, size, manifest) <= cap;
        if let Some(open) = self.current.take() {
            if fits(&open) {
                return Ok(self.current.insert(open));
            }
            self.finish_open(open)?;
        }
        let path = self
            .dir
            .join(format!("{}_{:03}.fpak", self.stem, self.next_index));
        let fresh = PakStreamWriter::create(&path, self.options.clone())?;
        if !fits(&fresh) {
            return Err(PakStreamError::EntryTooLarge {
                id,
                size,
                bound: fresh.len_bound_with(id, size, manifest),
                cap,
            });
        }
        self.next_index += 1;
        Ok(self.current.insert(fresh))
    }

    fn finish_open(&mut self, open: PakStreamWriter) -> Result<(), PakStreamError> {
        let path = open.path().to_path_buf();
        let toc = open.finish()?;
        let len = std::fs::metadata(&path).map_err(|e| io_error(&path, e))?.len();
        self.done.push(PakShard { path, toc, len });
        Ok(())
    }

    /// [`PakStreamWriter::add_blob`] into the pak the entry fits in.
    ///
    /// # Errors
    ///
    /// [`PakStreamError::EntryTooLarge`] when the entry could not fit even alone; as
    /// [`PakStreamWriter::add_blob`] and [`PakStreamWriter::finish`] (a full pak is finished here).
    pub fn add_blob(
        &mut self,
        id: AssetId,
        type_path: &str,
        manifest_path: Option<&str>,
        bytes: &[u8],
    ) -> Result<(), PakStreamError> {
        let row = manifest_row(id, type_path, manifest_path);
        self.writer_for(id, bytes.len() as u64, row.as_ref())?
            .add_blob(id, type_path, manifest_path, bytes)
    }

    /// [`PakStreamWriter::add_file`] into the pak the entry fits in.
    ///
    /// # Errors
    ///
    /// As [`PakShardWriter::add_blob`]; [`PakStreamError::Io`] when `source` has no metadata.
    pub fn add_file(
        &mut self,
        id: AssetId,
        type_path: &str,
        manifest_path: Option<&str>,
        source: &Path,
    ) -> Result<(), PakStreamError> {
        let size = std::fs::metadata(source).map_err(|e| io_error(source, e))?.len();
        let row = manifest_row(id, type_path, manifest_path);
        self.writer_for(id, size, row.as_ref())?
            .add_file(id, type_path, manifest_path, source)
    }

    /// Finishes the open pak and returns every pak written, in order. No entries: no paks.
    ///
    /// # Errors
    ///
    /// As [`PakStreamWriter::finish`].
    pub fn finish(mut self) -> Result<Vec<PakShard>, PakStreamError> {
        if let Some(open) = self.current.take() {
            self.finish_open(open)?;
        }
        Ok(std::mem::take(&mut self.done))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: u128) -> AssetId {
        AssetId(regia_core::id::Guid::from_u128(n))
    }

    /// Deterministic bytes: `compressible` strings words picked by xorshift (lz4 shrinks it a few
    /// times, well inside the reader's inflate cap); otherwise xorshift noise.
    fn payload(len: usize, seed: u64, compressible: bool) -> Vec<u8> {
        const WORDS: [&[u8]; 6] = [b"terrain ", b"tile ", b"lod ", b"mesh ", b"chunk ", b"regia "];
        let mut x = seed | 1;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let mut out = Vec::with_capacity(len + 8);
        while out.len() < len {
            let r = next();
            if compressible {
                out.extend_from_slice(WORDS[(r % WORDS.len() as u64) as usize]);
            } else {
                out.push(r as u8);
            }
        }
        out.truncate(len);
        out
    }

    fn dir(tag: &str) -> PathBuf {
        regia_test_utils::unique_temp_dir(tag)
    }

    #[test]
    fn written_entries_read_back_through_the_pak_reader() {
        let d = dir("pak-stream-roundtrip");
        let path = d.join("a.fpak");
        let small = payload(1000, 3, true);
        let big = payload(3 * FPAK_COMPRESS_BLOCK_SIZE + 17, 5, true);
        let noise = payload(70_000, 9, false);
        let mut w = PakStreamWriter::create(&path, PakStreamOptions::default()).expect("create");
        w.add_blob(id(1), "t::Small", Some("s.bin"), &small)
            .expect("small");
        w.add_blob(id(2), "t::Big", Some("b.bin"), &big).expect("big");
        w.add_blob(id(3), "t::Noise", None, &noise).expect("noise");
        w.add_blob(id(4), "t::Empty", None, &[]).expect("empty");
        let toc = w.finish().expect("finish");
        let reader = PakReader::open(&path).expect("open");
        assert_eq!(reader.toc, toc);
        assert_eq!(reader.read_decompressed(id(1)).expect("1"), small);
        assert_eq!(reader.read_decompressed(id(2)).expect("2"), big);
        assert_eq!(reader.read_decompressed(id(3)).expect("3"), noise);
        assert!(reader.read_decompressed(id(4)).expect("4").is_empty());
        let e = |n| toc.entries.iter().find(|e| e.id == id(n)).expect("entry");
        assert!(e(2).compressed_size < e(2).size, "a compressible blob stays lz4");
        assert_eq!(
            e(3).compressed_size,
            e(3).size,
            "noise lz4 cannot shrink is stored raw"
        );
        assert!(
            toc.entries
                .iter()
                .all(|e| e.offset.is_multiple_of(FPAK_BLOB_ALIGNMENT))
        );
        assert_eq!(toc.manifest.len(), 2);
        assert_eq!(toc.manifest[0].path, "s.bin", "manifest rows keep the add order");
        let outcome = crate::verify_pak_file(&path).expect("verify");
        assert_eq!(outcome, crate::PakIntegrity::Ok, "content hash matches");
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn identical_payloads_share_one_blob() {
        let d = dir("pak-stream-dedupe");
        let path = d.join("a.fpak");
        let bytes = payload(9000, 1, true);
        let mut w = PakStreamWriter::create(&path, PakStreamOptions::default()).expect("create");
        w.add_blob(id(1), "t::A", None, &bytes).expect("1");
        let after_first = w.data_len();
        w.add_blob(id(2), "t::B", None, &bytes).expect("2");
        assert_eq!(w.data_len(), after_first, "the duplicate wrote nothing");
        let toc = w.finish().expect("finish");
        assert_eq!(toc.entries[0].offset, toc.entries[1].offset);
        assert_eq!(toc.entries[1].type_tag, TypePathHash::of("t::B"));
        let reader = PakReader::open(&path).expect("open");
        assert_eq!(reader.read_decompressed(id(2)).expect("2"), bytes);
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn a_duplicate_id_is_refused_and_the_writer_stays_usable() {
        let d = dir("pak-stream-dup-id");
        let path = d.join("a.fpak");
        let mut w = PakStreamWriter::create(&path, PakStreamOptions::default()).expect("create");
        w.add_blob(id(1), "t::A", None, b"one").expect("1");
        let err = w.add_blob(id(1), "t::A", None, b"two").expect_err("duplicate");
        assert_eq!(err.code(), PAK_WRITE_DUPLICATE_ID);
        w.add_blob(id(2), "t::A", None, b"two").expect("2");
        let toc = w.finish().expect("finish");
        assert_eq!(toc.entries.len(), 2);
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn a_source_longer_than_declared_is_refused() {
        let d = dir("pak-stream-source-changed");
        let mut w = PakStreamWriter::create(&d.join("a.fpak"), PakStreamOptions::default()).expect("create");
        let before = w.data_len();
        let bytes = payload(5000, 2, true);
        let err = w
            .add_reader(
                id(1),
                TypePathHash::of("t"),
                None,
                &mut io::Cursor::new(&bytes),
                4000,
            )
            .expect_err("longer source");
        assert_eq!(err.code(), PAK_WRITE_SOURCE_CHANGED);
        assert_eq!(w.data_len(), before);
        let err = w
            .add_reader(
                id(1),
                TypePathHash::of("t"),
                None,
                &mut io::Cursor::new(&bytes),
                6000,
            )
            .expect_err("shorter source");
        assert_eq!(err.code(), PAK_WRITE_SOURCE_CHANGED);
        assert_eq!(w.entry_count(), 0);
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn a_dropped_writer_leaves_no_file() {
        let d = dir("pak-stream-drop");
        let path = d.join("a.fpak");
        {
            let mut w = PakStreamWriter::create(&path, PakStreamOptions::default()).expect("create");
            w.add_blob(id(1), "t", None, b"x").expect("1");
        }
        let left: Vec<_> = std::fs::read_dir(&d).expect("dir").collect();
        assert!(left.is_empty(), "temporary file removed: {left:?}");
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn keeps_compressed_matches_the_ratio_rule() {
        assert!(!pak_keeps_compressed(100, 100, 0.0));
        assert!(pak_keeps_compressed(99, 100, 0.0));
        assert!(pak_keeps_compressed(85, 100, 0.15));
        assert!(!pak_keeps_compressed(86, 100, 0.15));
        assert!(pak_keeps_compressed(50, 100, f32::NAN));
    }

    #[test]
    fn shards_stay_under_the_cap_and_split_deterministically() {
        let run = |tag: &str| {
            let d = dir(tag);
            let mut w = PakShardWriter::new(&d, "world", PakStreamOptions::default(), 64 * 1024);
            for n in 0..12u128 {
                let bytes = payload(10_000 + n as usize * 1000, n as u64 + 1, false);
                w.add_blob(id(n + 1), "t::Chunk", Some(&format!("c/{n}.bin")), &bytes)
                    .expect("add");
            }
            let shards = w.finish().expect("finish");
            for s in &shards {
                assert!(s.len <= 64 * 1024, "{} is {} bytes", s.path.display(), s.len);
                let reader = PakReader::open(&s.path).expect("open shard");
                for e in &s.toc.entries {
                    reader.read_decompressed(e.id).expect("entry reads");
                }
            }
            let split: Vec<Vec<AssetId>> = shards
                .iter()
                .map(|s| s.toc.entries.iter().map(|e| e.id).collect())
                .collect();
            let names: Vec<String> = shards
                .iter()
                .map(|s| {
                    s.path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default()
                })
                .collect();
            let _ = std::fs::remove_dir_all(d);
            (split, names)
        };
        let (a, names) = run("pak-shard-a");
        let (b, _) = run("pak-shard-b");
        assert!(a.len() > 1, "the cap forces several shards");
        assert_eq!(a, b);
        assert_eq!(a.iter().map(Vec::len).sum::<usize>(), 12);
        assert_eq!(names[0], "world_000.fpak");
    }

    #[test]
    fn an_entry_over_the_shard_cap_is_refused() {
        let d = dir("pak-shard-too-large");
        let mut w = PakShardWriter::new(&d, "s", PakStreamOptions::default(), 8 * 1024);
        let err = w
            .add_blob(id(1), "t", None, &payload(9 * 1024, 1, false))
            .expect_err("too large");
        assert_eq!(err.code(), PAK_SHARD_ENTRY_TOO_LARGE);
        let _ = std::fs::remove_dir_all(d);
    }
}
