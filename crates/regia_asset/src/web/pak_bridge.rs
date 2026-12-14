// SPDX-License-Identifier: MPL-2.0
//! Bridge between unchanged native `.fpak` archives and [`super::WebAssetLoader`] (spec 141 § 5,
//! ADR-11329).
//!
//! A cooked `.fpak` (v1 or v2) ships byte for byte. [`WebPakIndex::from_pak_bytes`] reads its
//! existing table of contents at cook/package time and produces the pack's [`WebChunkIndex`] plus
//! the per-entry byte ranges and compression metadata. At runtime, the browser fetches and
//! verifies only the chunks covering a requested entry, and [`decode_verified_pak_entry`] checks
//! the v2 entry hash and decompresses LZ4 blocks from a [`VerifiedAsset`] without ever loading the
//! full `.fpak` into memory.

use serde::{Deserialize, Serialize};

use super::WebAssetError;
use super::chunk_index::WebChunkIndex;
use super::loader::{VerifiedAsset, WebAssetEntry, WebAssetRole};
use crate::id::AssetId;
use crate::pak::{
    FPAK_COMPRESS_BLOCK_SIZE, FPAK_MAX_BLOCK_RATIO, FPAK_MAX_ENTRY_BYTES, PakReader, pak_entry_hash,
};

/// Metadata for one entry inside an unchanged `.fpak`, sufficient to fetch its byte range through
/// [`super::WebAssetLoader`] and decompress its [`VerifiedAsset`] progressively.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebPakEntryInfo {
    /// Stable asset id.
    pub id: AssetId,
    /// Project-relative asset path from the pak manifest.
    pub path: String,
    /// Reflect type path from the pak manifest.
    pub type_path: String,
    /// Byte offset of the stored entry bytes in the `.fpak`.
    pub offset: u64,
    /// Length of the stored entry bytes in the `.fpak`.
    pub compressed_size: u64,
    /// Uncompressed payload length.
    pub uncompressed_size: u64,
    /// True when the stored bytes are LZ4 block-compressed (block table + size-prepended blocks).
    pub compressed: bool,
    /// Recorded v2 `PakEntry::hash` (0 when unrecorded, e.g. v1 paks).
    pub entry_hash: u64,
}

impl WebPakEntryInfo {
    /// Builds a [`WebAssetEntry`] addressing this pak entry inside `pack_file`.
    #[must_use]
    pub fn to_asset_entry(
        &self,
        pack_file: &str,
        role: WebAssetRole,
        deps: Vec<String>,
        low_variant: Option<String>,
    ) -> WebAssetEntry {
        WebAssetEntry {
            id: self.path.clone(),
            pack: pack_file.to_owned(),
            offset: self.offset,
            len: self.compressed_size,
            role,
            deps,
            low_variant,
        }
    }
}

/// Chunk hash index and entry layout built from an unchanged `.fpak`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebPakIndex {
    /// Per-chunk BLAKE3 hashes over the unchanged `.fpak` bytes.
    pub chunks: WebChunkIndex,
    /// Entries extracted from the `.fpak` table of contents.
    pub entries: Vec<WebPakEntryInfo>,
}

impl WebPakIndex {
    /// Parses an unchanged `.fpak` and builds its [`WebChunkIndex`] and entry metadata.
    ///
    /// # Errors
    ///
    /// [`WebAssetError::PlanInvalid`] when `pak_bytes` is not a valid `.fpak`, `file`/`chunk_size`
    /// are invalid, or an entry's offsets/block table leave the pak.
    pub fn from_pak_bytes(file: &str, pak_bytes: &[u8], chunk_size: u32) -> Result<Self, WebAssetError> {
        let chunks = WebChunkIndex::build(file, pak_bytes, chunk_size)?;
        let reader = PakReader::from_bytes(pak_bytes.to_vec(), file, pak_bytes.len() as u64)
            .map_err(|e| WebAssetError::PlanInvalid(format!("{file}: pak parse failed: {e}")))?;
        let pak_len = pak_bytes.len() as u64;
        let mut entries = Vec::with_capacity(reader.manifest().len());
        for m in reader.manifest() {
            let Some(pe) = reader.entry(m.id) else {
                return Err(WebAssetError::PlanInvalid(format!(
                    "{file}: manifest entry {} ({}) missing from pak TOC",
                    m.path, m.id
                )));
            };
            if pe
                .offset
                .checked_add(pe.compressed_size)
                .is_none_or(|end| end > pak_len)
            {
                return Err(WebAssetError::PlanInvalid(format!(
                    "{file}: entry {} leaves pak bounds",
                    m.path
                )));
            }
            let compressed = pe.block_table_offset != 0;
            if compressed && pe.block_table_offset != pe.offset {
                return Err(WebAssetError::PlanInvalid(format!(
                    "{file}: entry {} block table offset {} != entry offset {}",
                    m.path, pe.block_table_offset, pe.offset
                )));
            }
            entries.push(WebPakEntryInfo {
                id: m.id,
                path: m.path.clone(),
                type_path: m.type_path.clone(),
                offset: pe.offset,
                compressed_size: pe.compressed_size,
                uncompressed_size: pe.size,
                compressed,
                entry_hash: pe.hash,
            });
        }
        Ok(Self { chunks, entries })
    }

    /// Looks up an entry by project-relative path.
    #[must_use]
    pub fn entry_by_path(&self, path: &str) -> Option<&WebPakEntryInfo> {
        self.entries.iter().find(|e| e.path == path)
    }

    /// Looks up an entry by [`AssetId`].
    #[must_use]
    pub fn entry_by_id(&self, id: AssetId) -> Option<&WebPakEntryInfo> {
        self.entries.iter().find(|e| e.id == id)
    }
}

/// Decodes a [`VerifiedAsset`] fetched from an unchanged `.fpak` using `entry`'s layout,
/// enforcing `entry_hash` (when non-zero), `max_bytes` and [`FPAK_MAX_BLOCK_RATIO`] before
/// allocating the output buffer.
///
/// # Errors
///
/// [`WebAssetError::SizeMismatch`] when `asset.bytes().len()` does not match `entry.compressed_size`;
/// [`WebAssetError::HashMismatch`] when a recorded v2 `entry_hash` does not match;
/// [`WebAssetError::TooLarge`] when `uncompressed_size` exceeds `max_bytes` or the block ratio cap;
/// [`WebAssetError::PlanInvalid`] for a corrupt block table or LZ4 stream.
pub fn decode_verified_pak_entry(
    asset: &VerifiedAsset,
    entry: &WebPakEntryInfo,
    max_bytes: u64,
) -> Result<Vec<u8>, WebAssetError> {
    let raw = asset.bytes();
    if raw.len() as u64 != entry.compressed_size {
        return Err(WebAssetError::SizeMismatch {
            file: entry.path.clone(),
            chunk: 0,
            expected: entry.compressed_size,
            got: raw.len() as u64,
        });
    }
    if entry.entry_hash != 0 && pak_entry_hash(raw) != entry.entry_hash {
        return Err(WebAssetError::HashMismatch {
            file: entry.path.clone(),
            chunk: 0,
        });
    }
    let cap = max_bytes.min(FPAK_MAX_ENTRY_BYTES);
    if entry.uncompressed_size > cap {
        return Err(WebAssetError::TooLarge {
            url: entry.path.clone(),
            cap,
        });
    }
    if !entry.compressed {
        if entry.uncompressed_size != entry.compressed_size {
            return Err(WebAssetError::PlanInvalid(format!(
                "{}: raw entry uncompressed_size {} != compressed_size {}",
                entry.path, entry.uncompressed_size, entry.compressed_size
            )));
        }
        return Ok(raw.to_vec());
    }

    let size = usize::try_from(entry.uncompressed_size).map_err(|_| WebAssetError::TooLarge {
        url: entry.path.clone(),
        cap,
    })?;
    if size == 0 {
        return Ok(Vec::new());
    }
    let num_blocks = size.div_ceil(FPAK_COMPRESS_BLOCK_SIZE);
    let table_len = num_blocks
        .checked_mul(4)
        .ok_or_else(|| WebAssetError::PlanInvalid(format!("{}: block table size overflow", entry.path)))?;
    if table_len > raw.len() {
        return Err(WebAssetError::PlanInvalid(format!(
            "{}: block table ({num_blocks} blocks) overruns {} stored bytes",
            entry.path,
            raw.len()
        )));
    }
    let table_bytes = &raw[..table_len];
    let compressed_area = &raw[table_len..];

    // Pre-pass: validate every block range and total declared size before allocating `out`.
    let mut declared_total = 0usize;
    for i in 0..num_blocks {
        let compressed = pak_block_slice(table_bytes, compressed_area, i, num_blocks)
            .map_err(|m| WebAssetError::PlanInvalid(format!("{}: {m}", entry.path)))?;
        let declared = pak_prepended_len(compressed, i)
            .map_err(|m| WebAssetError::PlanInvalid(format!("{}: {m}", entry.path)))?;
        declared_total = declared_total.saturating_add(declared);
    }
    let ratio_cap = compressed_area.len().saturating_mul(FPAK_MAX_BLOCK_RATIO);
    if declared_total > ratio_cap {
        return Err(WebAssetError::TooLarge {
            url: entry.path.clone(),
            cap: ratio_cap as u64,
        });
    }
    if declared_total != size {
        return Err(WebAssetError::PlanInvalid(format!(
            "{}: blocks declare {declared_total} bytes, entry declares {size}",
            entry.path
        )));
    }

    let mut out = vec![0u8; size];
    for (i, dst) in out.chunks_mut(FPAK_COMPRESS_BLOCK_SIZE).enumerate() {
        let compressed = pak_block_slice(table_bytes, compressed_area, i, num_blocks)
            .map_err(|m| WebAssetError::PlanInvalid(format!("{}: {m}", entry.path)))?;
        let declared = pak_prepended_len(compressed, i)
            .map_err(|m| WebAssetError::PlanInvalid(format!("{}: {m}", entry.path)))?;
        if declared != dst.len() {
            return Err(WebAssetError::PlanInvalid(format!(
                "{}: block {i} declares {declared} bytes, expected {}",
                entry.path,
                dst.len()
            )));
        }
        let written = lz4_flex::block::decompress_into(&compressed[4..], dst)
            .map_err(|e| WebAssetError::PlanInvalid(format!("{}: block {i} lz4: {e}", entry.path)))?;
        if written != dst.len() {
            return Err(WebAssetError::PlanInvalid(format!(
                "{}: block {i} decompressed to {written} bytes, expected {}",
                entry.path,
                dst.len()
            )));
        }
    }
    Ok(out)
}

fn pak_prepended_len(compressed: &[u8], block_index: usize) -> Result<usize, String> {
    let Some(b) = compressed.get(..4) else {
        return Err(format!("block {block_index} too short for prepended length"));
    };
    let declared = u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize;
    if declared > FPAK_COMPRESS_BLOCK_SIZE {
        return Err(format!(
            "block {block_index} declares {declared} bytes > {FPAK_COMPRESS_BLOCK_SIZE}"
        ));
    }
    Ok(declared)
}

fn pak_block_slice<'a>(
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
    let start = read(i);
    let end = if i + 1 < num_blocks {
        read(i + 1)
    } else {
        compressed_area.len()
    };
    compressed_area
        .get(start..end)
        .ok_or_else(|| format!("block {i} range [{start}..{end}) out of bounds"))
}
