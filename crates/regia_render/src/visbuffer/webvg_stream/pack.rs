// SPDX-License-Identifier: MPL-2.0
//! Pure VGPK v1 container header, directory, and `VGPG` page-payload framing parser for
//! streaming clients (`docs/specs/147-web-virtual-geometry.md` § 3, ADR-15788).
//!
//! This module reads and validates the exact byte layout of spec 147 § 3 so the Range client
//! and decode scheduler can parse pack indices and individual page slices without reading a
//! whole file into memory.

use std::collections::BTreeSet;

use super::WebvgStreamError;
use super::hilbert::{WEBVG_HILBERT_ORDER, WebvgPageSortKey, sort_webvg_pages, webvg_page_sort_cmp};
use super::range::WebvgByteRange;

/// Four-byte file magic at offset 0 of a `<id>.vgpack` file (`VGPK`).
pub const WEBVG_PACK_MAGIC: [u8; 4] = *b"VGPK";
/// Container format version supported by this parser.
pub const WEBVG_PACK_VERSION: u32 = 1;
/// Header flags bit 0: directory entries are stored in spec 147 § 4.1 streaming order.
pub const WEBVG_PACK_FLAG_STREAMING_ORDER: u32 = 1;
/// Byte length of the VGPK v1 file header.
pub const WEBVG_PACK_HEADER_BYTES: usize = 128;
/// Byte length of one VGPK v1 directory entry.
pub const WEBVG_DIRECTORY_ENTRY_BYTES: usize = 48;

/// Four-byte page header magic at the start of every page payload (`VGPG`).
pub const WEBVG_PAGE_MAGIC: [u8; 4] = *b"VGPG";
/// Page payload header version supported by this parser.
pub const WEBVG_PAGE_VERSION: u32 = 1;
/// Directory and page flag bit 0: every cluster in the page is a root cluster.
pub const WEBVG_PAGE_FLAG_ROOT: u32 = 1;
/// Byte length of the `VGPG` page header preceding the codec blob.
pub const WEBVG_PAGE_HEADER_BYTES: usize = 32;
/// Minimum `decoded_bytes` of any valid page (one 96-byte `Meshlet` record).
pub const WEBVG_MIN_DECODED_BYTES: u32 = 96;
/// Soft upper bound on multi-cluster page `decoded_bytes` (64 KiB, spec 147 § 3.3).
pub const WEBVG_MAX_PACKED_PAGE_DECODED_BYTES: u32 = 65_536;
/// Little-endian magic at offset 0 of every v1 codec blob (`"VMZ8"`).
pub const WEBVG_VMZ8_MAGIC: u32 = 0x385A_4D56;

/// Parsed 128-byte VGPK v1 file header (spec 147 § 3.1).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WebvgStreamPackHeader {
    /// Format version (`1` in v1).
    pub version: u32,
    /// Header flags (`1` in v1: streaming-order directory).
    pub flags: u32,
    /// Number of pages in the directory (at least 1).
    pub page_count: u32,
    /// Total clusters across all pages (at least 1).
    pub cluster_count: u32,
    /// Source mesh vertex count.
    pub source_vertex_count: u32,
    /// Source mesh index count.
    pub source_index_count: u32,
    /// Number of LOD bands (at least 1).
    pub lod_band_count: u32,
    /// 3D Hilbert order (`8` in v1).
    pub hilbert_order: u32,
    /// Leading directory entries forming the coarse first-view cut (`1..=page_count`).
    pub first_view_pages: u32,
    /// Object-space bounding sphere: center `(x, y, z)` and radius `w`.
    pub bounds: [f32; 4],
    /// Byte offset of the packed directory (`128` in v1).
    pub directory_offset: u64,
    /// Byte offset of the first 4-byte-aligned page payload.
    pub payload_offset: u64,
    /// BLAKE3-256 hash of every byte from offset 128 through EOF.
    pub content_blake3: [u8; 32],
}

impl WebvgStreamPackHeader {
    /// Returns the inclusive byte range of the packed directory for an HTTP Range fetch.
    ///
    /// # Errors
    ///
    /// Returns [`WebvgStreamError::PackUnsupportedVersion`] if `page_count` is 0 or the
    /// range arithmetic overflows.
    pub fn directory_byte_range(&self) -> Result<WebvgByteRange, WebvgStreamError> {
        let len = u64::from(self.page_count)
            .checked_mul(WEBVG_DIRECTORY_ENTRY_BYTES as u64)
            .ok_or_else(|| WebvgStreamError::PackUnsupportedVersion {
                detail: "directory byte length overflow".to_owned(),
            })?;
        WebvgByteRange::from_offset_len(self.directory_offset, len).map_err(|_| {
            WebvgStreamError::PackUnsupportedVersion {
                detail: "directory byte range is empty or overflows".to_owned(),
            }
        })
    }

    /// Serializes the header into its 128-byte little-endian VGPK v1 representation.
    #[must_use]
    pub fn to_bytes(&self) -> [u8; WEBVG_PACK_HEADER_BYTES] {
        let mut out = [0u8; WEBVG_PACK_HEADER_BYTES];
        out[0..4].copy_from_slice(&WEBVG_PACK_MAGIC);
        out[4..8].copy_from_slice(&self.version.to_le_bytes());
        out[8..12].copy_from_slice(&self.flags.to_le_bytes());
        out[12..16].copy_from_slice(&self.page_count.to_le_bytes());
        out[16..20].copy_from_slice(&self.cluster_count.to_le_bytes());
        out[20..24].copy_from_slice(&self.source_vertex_count.to_le_bytes());
        out[24..28].copy_from_slice(&self.source_index_count.to_le_bytes());
        out[28..32].copy_from_slice(&self.lod_band_count.to_le_bytes());
        out[32..36].copy_from_slice(&self.hilbert_order.to_le_bytes());
        out[36..40].copy_from_slice(&self.first_view_pages.to_le_bytes());
        out[40..44].copy_from_slice(&self.bounds[0].to_le_bytes());
        out[44..48].copy_from_slice(&self.bounds[1].to_le_bytes());
        out[48..52].copy_from_slice(&self.bounds[2].to_le_bytes());
        out[52..56].copy_from_slice(&self.bounds[3].to_le_bytes());
        out[56..64].copy_from_slice(&self.directory_offset.to_le_bytes());
        out[64..72].copy_from_slice(&self.payload_offset.to_le_bytes());
        out[72..104].copy_from_slice(&self.content_blake3);
        // Bytes 104..128 remain zeroed.
        out
    }
}

/// Parsed 48-byte VGPK v1 directory entry (spec 147 § 3.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WebvgStreamDirectoryEntry {
    /// Unique page identifier within the pack.
    pub page_id: u32,
    /// LOD band (`0` = finest, equal to maximum `Meshlet.level` in the page).
    pub lod_band: u32,
    /// 3D Hilbert rank (`0` for root pages).
    pub hilbert_rank: u64,
    /// Page flags (`bit 0` = root page; all other bits 0).
    pub flags: u32,
    /// Payload length in bytes including the 32-byte `VGPG` header (at least 32).
    pub payload_length: u32,
    /// Reconstructed cluster bytes before 4 KiB arena rounding (at least 96).
    pub decoded_bytes: u32,
    /// Index of this page's first cluster in the mesh's cluster list.
    pub cluster_begin: u32,
    /// Number of clusters stored in this page (at least 1).
    pub cluster_count: u32,
    /// Absolute 4-byte-aligned byte offset of the `VGPG` payload in the pack file.
    pub payload_file_offset: u64,
}

impl WebvgStreamDirectoryEntry {
    /// Returns `true` when bit 0 (`WEBVG_PAGE_FLAG_ROOT`) is set.
    #[must_use]
    pub const fn is_root(&self) -> bool {
        (self.flags & WEBVG_PAGE_FLAG_ROOT) != 0
    }

    /// Returns the canonical streaming sort key for this entry (spec 147 § 4.1).
    #[must_use]
    pub const fn sort_key(&self) -> WebvgPageSortKey {
        WebvgPageSortKey {
            page_id: self.page_id,
            lod_band: self.lod_band,
            hilbert_rank: self.hilbert_rank,
            is_root: self.is_root(),
        }
    }

    /// Returns the inclusive file byte range of this page's `VGPG` payload.
    ///
    /// # Errors
    ///
    /// Returns [`WebvgStreamError::PackUnsupportedVersion`] if `payload_length` is 0 or
    /// `payload_file_offset + payload_length` overflows.
    pub fn byte_range(&self) -> Result<WebvgByteRange, WebvgStreamError> {
        WebvgByteRange::from_offset_len(self.payload_file_offset, u64::from(self.payload_length)).map_err(
            |_| WebvgStreamError::PackUnsupportedVersion {
                detail: format!("page {} payload byte range overflows", self.page_id),
            },
        )
    }

    /// Serializes the directory entry into its 48-byte little-endian representation.
    #[must_use]
    pub fn to_bytes(&self) -> [u8; WEBVG_DIRECTORY_ENTRY_BYTES] {
        let mut out = [0u8; WEBVG_DIRECTORY_ENTRY_BYTES];
        out[0..4].copy_from_slice(&self.page_id.to_le_bytes());
        out[4..8].copy_from_slice(&self.lod_band.to_le_bytes());
        out[8..16].copy_from_slice(&self.hilbert_rank.to_le_bytes());
        out[16..20].copy_from_slice(&self.flags.to_le_bytes());
        out[20..24].copy_from_slice(&self.payload_length.to_le_bytes());
        out[24..28].copy_from_slice(&self.decoded_bytes.to_le_bytes());
        out[28..32].copy_from_slice(&self.cluster_begin.to_le_bytes());
        out[32..36].copy_from_slice(&self.cluster_count.to_le_bytes());
        // Bytes 36..40 reserved 0.
        out[40..48].copy_from_slice(&self.payload_file_offset.to_le_bytes());
        out
    }
}

/// Parsed 32-byte `VGPG` page payload header (spec 147 § 3.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WebvgStreamPageHeader {
    /// Page payload version (`1` in v1).
    pub version: u32,
    /// Page flags (`bit 0` matches the directory root bit; other bits 0).
    pub flags: u32,
    /// Cluster count (matches directory entry).
    pub cluster_count: u32,
    /// Triangle count across clusters in this page.
    pub triangle_count: u32,
    /// Decoded cluster bytes (matches directory entry).
    pub decoded_bytes: u32,
    /// Byte length of the codec blob immediately following this 32-byte header.
    pub codec_bytes: u32,
}

impl WebvgStreamPageHeader {
    /// Returns `true` when bit 0 (`WEBVG_PAGE_FLAG_ROOT`) is set.
    #[must_use]
    pub const fn is_root(&self) -> bool {
        (self.flags & WEBVG_PAGE_FLAG_ROOT) != 0
    }

    /// Serializes the page header into its 32-byte little-endian representation.
    #[must_use]
    pub fn to_bytes(&self) -> [u8; WEBVG_PAGE_HEADER_BYTES] {
        let mut out = [0u8; WEBVG_PAGE_HEADER_BYTES];
        out[0..4].copy_from_slice(&WEBVG_PAGE_MAGIC);
        out[4..8].copy_from_slice(&self.version.to_le_bytes());
        out[8..12].copy_from_slice(&self.flags.to_le_bytes());
        out[12..16].copy_from_slice(&self.cluster_count.to_le_bytes());
        out[16..20].copy_from_slice(&self.triangle_count.to_le_bytes());
        out[20..24].copy_from_slice(&self.decoded_bytes.to_le_bytes());
        out[24..28].copy_from_slice(&self.codec_bytes.to_le_bytes());
        // Bytes 28..32 reserved 0.
        out
    }
}

/// Validated `VGPG` page payload header paired with its `VMZ8` codec blob slice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WebvgParsedPagePayload<'a> {
    /// Parsed 32-byte `VGPG` header.
    pub header: WebvgStreamPageHeader,
    /// Raw codec blob starting with little-endian [`WEBVG_VMZ8_MAGIC`].
    pub codec_blob: &'a [u8],
}

fn read_u32_le(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice: [u8; 4] = bytes.get(offset..offset + 4)?.try_into().ok()?;
    Some(u32::from_le_bytes(slice))
}

fn read_u64_le(bytes: &[u8], offset: usize) -> Option<u64> {
    let slice: [u8; 8] = bytes.get(offset..offset + 8)?.try_into().ok()?;
    Some(u64::from_le_bytes(slice))
}

fn read_f32_le(bytes: &[u8], offset: usize) -> Option<f32> {
    read_u32_le(bytes, offset).map(f32::from_bits)
}

/// Parses and validates a 128-byte VGPK v1 header (spec 147 § 3.1).
///
/// # Errors
///
/// - [`WebvgStreamError::PackNewerVersion`] when `version > 1`.
/// - [`WebvgStreamError::PackUnsupportedVersion`] when truncated, wrong magic, `version == 0`,
///   non-zero reserved bytes, `flags != 1`, `hilbert_order != 8`, or invalid counts/offsets.
pub fn parse_pack_header(bytes: &[u8]) -> Result<WebvgStreamPackHeader, WebvgStreamError> {
    if bytes.len() < WEBVG_PACK_HEADER_BYTES {
        return Err(WebvgStreamError::PackUnsupportedVersion {
            detail: format!(
                "header truncated: need {WEBVG_PACK_HEADER_BYTES} bytes, got {}",
                bytes.len()
            ),
        });
    }
    if bytes[0..4] != WEBVG_PACK_MAGIC {
        return Err(WebvgStreamError::PackUnsupportedVersion {
            detail: "bad VGPK magic".to_owned(),
        });
    }
    let version = read_u32_le(bytes, 4).ok_or_else(|| WebvgStreamError::PackUnsupportedVersion {
        detail: "missing version field".to_owned(),
    })?;
    if version > WEBVG_PACK_VERSION {
        return Err(WebvgStreamError::PackNewerVersion { version });
    }
    if version != WEBVG_PACK_VERSION {
        return Err(WebvgStreamError::PackUnsupportedVersion {
            detail: format!("unsupported version {version}"),
        });
    }

    let flags = read_u32_le(bytes, 8).ok_or_else(|| WebvgStreamError::PackUnsupportedVersion {
        detail: "missing flags field".to_owned(),
    })?;
    if flags != WEBVG_PACK_FLAG_STREAMING_ORDER {
        return Err(WebvgStreamError::PackUnsupportedVersion {
            detail: format!("invalid header flags {flags:#x}; expected 0x1"),
        });
    }
    let page_count = read_u32_le(bytes, 12).ok_or_else(|| WebvgStreamError::PackUnsupportedVersion {
        detail: "missing page_count".to_owned(),
    })?;
    let cluster_count = read_u32_le(bytes, 16).ok_or_else(|| WebvgStreamError::PackUnsupportedVersion {
        detail: "missing cluster_count".to_owned(),
    })?;
    let source_vertex_count =
        read_u32_le(bytes, 20).ok_or_else(|| WebvgStreamError::PackUnsupportedVersion {
            detail: "missing source_vertex_count".to_owned(),
        })?;
    let source_index_count =
        read_u32_le(bytes, 24).ok_or_else(|| WebvgStreamError::PackUnsupportedVersion {
            detail: "missing source_index_count".to_owned(),
        })?;
    let lod_band_count = read_u32_le(bytes, 28).ok_or_else(|| WebvgStreamError::PackUnsupportedVersion {
        detail: "missing lod_band_count".to_owned(),
    })?;
    let hilbert_order = read_u32_le(bytes, 32).ok_or_else(|| WebvgStreamError::PackUnsupportedVersion {
        detail: "missing hilbert_order".to_owned(),
    })?;
    let first_view_pages =
        read_u32_le(bytes, 36).ok_or_else(|| WebvgStreamError::PackUnsupportedVersion {
            detail: "missing first_view_pages".to_owned(),
        })?;

    if page_count == 0 {
        return Err(WebvgStreamError::PackUnsupportedVersion {
            detail: "page_count must be at least 1".to_owned(),
        });
    }
    if cluster_count == 0 {
        return Err(WebvgStreamError::PackUnsupportedVersion {
            detail: "cluster_count must be at least 1".to_owned(),
        });
    }
    if lod_band_count == 0 {
        return Err(WebvgStreamError::PackUnsupportedVersion {
            detail: "lod_band_count must be at least 1".to_owned(),
        });
    }
    if hilbert_order != WEBVG_HILBERT_ORDER {
        return Err(WebvgStreamError::PackUnsupportedVersion {
            detail: format!("hilbert_order {hilbert_order} unsupported; v1 requires {WEBVG_HILBERT_ORDER}"),
        });
    }
    if first_view_pages == 0 || first_view_pages > page_count {
        return Err(WebvgStreamError::PackUnsupportedVersion {
            detail: format!("first_view_pages {first_view_pages} not in 1..={page_count}"),
        });
    }

    let bounds = [
        read_f32_le(bytes, 40).ok_or_else(|| WebvgStreamError::PackUnsupportedVersion {
            detail: "missing bounds.x".to_owned(),
        })?,
        read_f32_le(bytes, 44).ok_or_else(|| WebvgStreamError::PackUnsupportedVersion {
            detail: "missing bounds.y".to_owned(),
        })?,
        read_f32_le(bytes, 48).ok_or_else(|| WebvgStreamError::PackUnsupportedVersion {
            detail: "missing bounds.z".to_owned(),
        })?,
        read_f32_le(bytes, 52).ok_or_else(|| WebvgStreamError::PackUnsupportedVersion {
            detail: "missing bounds.w".to_owned(),
        })?,
    ];
    if !bounds.iter().all(|v| v.is_finite()) || bounds[3] < 0.0 {
        return Err(WebvgStreamError::PackUnsupportedVersion {
            detail: "non-finite or negative bounding sphere".to_owned(),
        });
    }

    let directory_offset =
        read_u64_le(bytes, 56).ok_or_else(|| WebvgStreamError::PackUnsupportedVersion {
            detail: "missing directory_offset".to_owned(),
        })?;
    let payload_offset = read_u64_le(bytes, 64).ok_or_else(|| WebvgStreamError::PackUnsupportedVersion {
        detail: "missing payload_offset".to_owned(),
    })?;

    if directory_offset != WEBVG_PACK_HEADER_BYTES as u64 {
        return Err(WebvgStreamError::PackUnsupportedVersion {
            detail: format!("directory_offset {directory_offset} must equal {WEBVG_PACK_HEADER_BYTES}"),
        });
    }
    let dir_bytes = u64::from(page_count)
        .checked_mul(WEBVG_DIRECTORY_ENTRY_BYTES as u64)
        .ok_or_else(|| WebvgStreamError::PackUnsupportedVersion {
            detail: "directory byte size overflow".to_owned(),
        })?;
    let min_payload_offset =
        directory_offset
            .checked_add(dir_bytes)
            .ok_or_else(|| WebvgStreamError::PackUnsupportedVersion {
                detail: "payload offset arithmetic overflow".to_owned(),
            })?;
    if !payload_offset.is_multiple_of(4) || payload_offset < min_payload_offset {
        return Err(WebvgStreamError::PackUnsupportedVersion {
            detail: format!(
                "payload_offset {payload_offset} must be a 4-byte multiple >= {min_payload_offset}"
            ),
        });
    }

    let mut content_blake3 = [0u8; 32];
    content_blake3.copy_from_slice(&bytes[72..104]);

    if bytes[104..128].iter().any(|&b| b != 0) {
        return Err(WebvgStreamError::PackUnsupportedVersion {
            detail: "non-zero reserved bytes in VGPK header".to_owned(),
        });
    }

    Ok(WebvgStreamPackHeader {
        version,
        flags,
        page_count,
        cluster_count,
        source_vertex_count,
        source_index_count,
        lod_band_count,
        hilbert_order,
        first_view_pages,
        bounds,
        directory_offset,
        payload_offset,
        content_blake3,
    })
}

/// Parses and validates a packed VGPK v1 directory slice (`48 * header.page_count` bytes,
/// spec 147 § 3.2).
///
/// When `file_len` is `Some(total)`, also verifies every payload range lies within `0..total`.
///
/// # Errors
///
/// Returns [`WebvgStreamError::PackUnsupportedVersion`] on length mismatch, duplicate
/// `page_id`, invalid flags/reserved words, non-4-byte-aligned payload offsets, directory
/// order violations, or cluster ranges that overlap or fail to cover `0..header.cluster_count`.
pub fn parse_directory(
    header: &WebvgStreamPackHeader,
    bytes: &[u8],
    file_len: Option<u64>,
) -> Result<Vec<WebvgStreamDirectoryEntry>, WebvgStreamError> {
    let expected_len = usize::try_from(header.page_count)
        .ok()
        .and_then(|n| n.checked_mul(WEBVG_DIRECTORY_ENTRY_BYTES))
        .ok_or_else(|| WebvgStreamError::PackUnsupportedVersion {
            detail: "directory size overflows usize".to_owned(),
        })?;
    if bytes.len() != expected_len {
        return Err(WebvgStreamError::PackUnsupportedVersion {
            detail: format!(
                "directory byte length {} does not match expected {expected_len}",
                bytes.len()
            ),
        });
    }

    let mut entries = Vec::with_capacity(header.page_count as usize);
    let mut seen_ids = BTreeSet::new();
    let mut cluster_spans: Vec<(u32, u32)> = Vec::with_capacity(header.page_count as usize);
    let mut prev_payload_end = header.payload_offset;
    let mut prev_key: Option<WebvgPageSortKey> = None;

    let (chunks, remainder) = bytes.as_chunks::<WEBVG_DIRECTORY_ENTRY_BYTES>();
    if !remainder.is_empty() {
        return Err(WebvgStreamError::PackUnsupportedVersion {
            detail: "directory contains trailing bytes".to_owned(),
        });
    }

    for (idx, chunk) in chunks.iter().enumerate() {
        let page_id = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        let lod_band = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
        let hilbert_rank = u64::from_le_bytes([
            chunk[8], chunk[9], chunk[10], chunk[11], chunk[12], chunk[13], chunk[14], chunk[15],
        ]);
        let flags = u32::from_le_bytes([chunk[16], chunk[17], chunk[18], chunk[19]]);
        let payload_length = u32::from_le_bytes([chunk[20], chunk[21], chunk[22], chunk[23]]);
        let decoded_bytes = u32::from_le_bytes([chunk[24], chunk[25], chunk[26], chunk[27]]);
        let cluster_begin = u32::from_le_bytes([chunk[28], chunk[29], chunk[30], chunk[31]]);
        let cluster_count = u32::from_le_bytes([chunk[32], chunk[33], chunk[34], chunk[35]]);
        let reserved = u32::from_le_bytes([chunk[36], chunk[37], chunk[38], chunk[39]]);
        let payload_file_offset = u64::from_le_bytes([
            chunk[40], chunk[41], chunk[42], chunk[43], chunk[44], chunk[45], chunk[46], chunk[47],
        ]);

        if !seen_ids.insert(page_id) {
            return Err(WebvgStreamError::PackUnsupportedVersion {
                detail: format!("duplicate page_id {page_id} in directory"),
            });
        }
        if (flags & !WEBVG_PAGE_FLAG_ROOT) != 0 {
            return Err(WebvgStreamError::PackUnsupportedVersion {
                detail: format!("page {page_id} has unknown directory flags {flags:#x}"),
            });
        }
        let is_root = (flags & WEBVG_PAGE_FLAG_ROOT) != 0;
        if is_root && hilbert_rank != 0 {
            return Err(WebvgStreamError::PackUnsupportedVersion {
                detail: format!("root page {page_id} must store hilbert_rank 0"),
            });
        }
        if is_root && idx >= header.first_view_pages as usize {
            return Err(WebvgStreamError::PackUnsupportedVersion {
                detail: format!(
                    "root page {page_id} at index {idx} lies outside first_view_pages ({})",
                    header.first_view_pages
                ),
            });
        }
        if payload_length < WEBVG_PAGE_HEADER_BYTES as u32 {
            return Err(WebvgStreamError::PackUnsupportedVersion {
                detail: format!("page {page_id} payload_length {payload_length} < {WEBVG_PAGE_HEADER_BYTES}"),
            });
        }
        if decoded_bytes < WEBVG_MIN_DECODED_BYTES {
            return Err(WebvgStreamError::PackUnsupportedVersion {
                detail: format!("page {page_id} decoded_bytes {decoded_bytes} < {WEBVG_MIN_DECODED_BYTES}"),
            });
        }
        if cluster_count == 0 {
            return Err(WebvgStreamError::PackUnsupportedVersion {
                detail: format!("page {page_id} cluster_count must be at least 1"),
            });
        }
        if reserved != 0 {
            return Err(WebvgStreamError::PackUnsupportedVersion {
                detail: format!("page {page_id} directory reserved field is non-zero"),
            });
        }
        if !payload_file_offset.is_multiple_of(4) {
            return Err(WebvgStreamError::PackUnsupportedVersion {
                detail: format!(
                    "page {page_id} payload_file_offset {payload_file_offset} is not 4-byte aligned"
                ),
            });
        }
        if idx == 0 && payload_file_offset != header.payload_offset {
            return Err(WebvgStreamError::PackUnsupportedVersion {
                detail: format!(
                    "first page payload_file_offset {payload_file_offset} != header payload_offset {}",
                    header.payload_offset
                ),
            });
        }
        let expected_min_offset = prev_payload_end.checked_next_multiple_of(4).ok_or_else(|| {
            WebvgStreamError::PackUnsupportedVersion {
                detail: format!("page {page_id} aligned offset overflows u64"),
            }
        })?;
        if payload_file_offset < expected_min_offset {
            return Err(WebvgStreamError::PackUnsupportedVersion {
                detail: format!(
                    "page {page_id} payload_file_offset {payload_file_offset} overlaps or precedes previous payload end {prev_payload_end}"
                ),
            });
        }
        let payload_end = payload_file_offset
            .checked_add(u64::from(payload_length))
            .ok_or_else(|| WebvgStreamError::PackUnsupportedVersion {
                detail: format!("page {page_id} payload end overflows"),
            })?;
        if let Some(total) = file_len
            && payload_end > total
        {
            return Err(WebvgStreamError::PackUnsupportedVersion {
                detail: format!("page {page_id} payload end {payload_end} passes EOF {total}"),
            });
        }
        prev_payload_end = payload_end;

        let entry = WebvgStreamDirectoryEntry {
            page_id,
            lod_band,
            hilbert_rank,
            flags,
            payload_length,
            decoded_bytes,
            cluster_begin,
            cluster_count,
            payload_file_offset,
        };
        let key = entry.sort_key();
        if let Some(prev) = prev_key
            && webvg_page_sort_cmp(&prev, &key).is_gt()
        {
            return Err(WebvgStreamError::PackUnsupportedVersion {
                detail: format!("directory entry {page_id} violates spec 147 § 4.1 streaming order"),
            });
        }
        prev_key = Some(key);

        let cluster_end = cluster_begin.checked_add(cluster_count).ok_or_else(|| {
            WebvgStreamError::PackUnsupportedVersion {
                detail: format!("page {page_id} cluster range overflows"),
            }
        })?;
        cluster_spans.push((cluster_begin, cluster_end));
        entries.push(entry);
    }

    // Verify cluster ranges cover 0..header.cluster_count with no overlap and no gap.
    cluster_spans.sort_unstable();
    let mut cursor = 0u32;
    for (begin, end) in cluster_spans {
        if begin != cursor {
            return Err(WebvgStreamError::PackUnsupportedVersion {
                detail: format!("cluster range gap or overlap at {cursor} (found {begin}..{end})"),
            });
        }
        cursor = end;
    }
    if cursor != header.cluster_count {
        return Err(WebvgStreamError::PackUnsupportedVersion {
            detail: format!(
                "cluster ranges cover 0..{cursor}, expected 0..{}",
                header.cluster_count
            ),
        });
    }

    Ok(entries)
}

/// Verifies the header and full-file BLAKE3-256 hash (`bytes[128..]`) of a complete VGPK v1
/// pack (spec 147 § 3.1).
///
/// # Errors
///
/// Returns version/framing errors before checking the hash, then
/// [`WebvgStreamError::PackHashMismatch`] if the digest differs.
pub fn verify_pack_blake3(pack_bytes: &[u8]) -> Result<WebvgStreamPackHeader, WebvgStreamError> {
    let header = parse_pack_header(pack_bytes)?;
    let digest = blake3::hash(&pack_bytes[WEBVG_PACK_HEADER_BYTES..]);
    if digest.as_bytes() != &header.content_blake3 {
        return Err(WebvgStreamError::PackHashMismatch);
    }
    Ok(header)
}

/// Parses and validates a single `VGPG` page payload against its directory entry (spec 147 § 3.3).
///
/// # Errors
///
/// - [`WebvgStreamError::PageTruncated`] when the slice is shorter than 32 bytes, shorter than
///   `32 + codec_bytes`, or the codec blob has fewer than 4 bytes for the `VMZ8` magic.
/// - [`WebvgStreamError::PageSymbol`] when the magic, version, flags, cluster count, decoded
///   size, reserved word, trailing length, or `VMZ8` codec magic fails v1 validation.
pub fn parse_page_payload<'a>(
    entry: &WebvgStreamDirectoryEntry,
    payload: &'a [u8],
) -> Result<WebvgParsedPagePayload<'a>, WebvgStreamError> {
    let page_id = entry.page_id;
    if payload.len() < WEBVG_PAGE_HEADER_BYTES {
        return Err(WebvgStreamError::PageTruncated {
            page_id,
            expected: WEBVG_PAGE_HEADER_BYTES,
            actual: payload.len(),
        });
    }
    if payload[0..4] != WEBVG_PAGE_MAGIC {
        return Err(WebvgStreamError::PageSymbol {
            page_id,
            detail: "bad VGPG page magic".to_owned(),
        });
    }
    let version = read_u32_le(payload, 4).ok_or(WebvgStreamError::PageTruncated {
        page_id,
        expected: WEBVG_PAGE_HEADER_BYTES,
        actual: payload.len(),
    })?;
    if version != WEBVG_PAGE_VERSION {
        return Err(WebvgStreamError::PageSymbol {
            page_id,
            detail: format!("unsupported VGPG version {version}"),
        });
    }
    let flags = read_u32_le(payload, 8).ok_or(WebvgStreamError::PageTruncated {
        page_id,
        expected: WEBVG_PAGE_HEADER_BYTES,
        actual: payload.len(),
    })?;
    if flags != entry.flags || (flags & !WEBVG_PAGE_FLAG_ROOT) != 0 {
        return Err(WebvgStreamError::PageSymbol {
            page_id,
            detail: format!("page flags {flags:#x} do not match directory {:#x}", entry.flags),
        });
    }
    let cluster_count = read_u32_le(payload, 12).ok_or(WebvgStreamError::PageTruncated {
        page_id,
        expected: WEBVG_PAGE_HEADER_BYTES,
        actual: payload.len(),
    })?;
    if cluster_count != entry.cluster_count {
        return Err(WebvgStreamError::PageSymbol {
            page_id,
            detail: format!(
                "page cluster_count {cluster_count} != directory {}",
                entry.cluster_count
            ),
        });
    }
    let triangle_count = read_u32_le(payload, 16).ok_or(WebvgStreamError::PageTruncated {
        page_id,
        expected: WEBVG_PAGE_HEADER_BYTES,
        actual: payload.len(),
    })?;
    let decoded_bytes = read_u32_le(payload, 20).ok_or(WebvgStreamError::PageTruncated {
        page_id,
        expected: WEBVG_PAGE_HEADER_BYTES,
        actual: payload.len(),
    })?;
    if decoded_bytes != entry.decoded_bytes {
        return Err(WebvgStreamError::PageSymbol {
            page_id,
            detail: format!(
                "page decoded_bytes {decoded_bytes} != directory {}",
                entry.decoded_bytes
            ),
        });
    }
    let codec_bytes = read_u32_le(payload, 24).ok_or(WebvgStreamError::PageTruncated {
        page_id,
        expected: WEBVG_PAGE_HEADER_BYTES,
        actual: payload.len(),
    })?;
    let reserved = read_u32_le(payload, 28).ok_or(WebvgStreamError::PageTruncated {
        page_id,
        expected: WEBVG_PAGE_HEADER_BYTES,
        actual: payload.len(),
    })?;
    if reserved != 0 {
        return Err(WebvgStreamError::PageSymbol {
            page_id,
            detail: "non-zero reserved word in VGPG header".to_owned(),
        });
    }

    let expected_total = WEBVG_PAGE_HEADER_BYTES
        .checked_add(codec_bytes as usize)
        .ok_or_else(|| WebvgStreamError::PageSymbol {
            page_id,
            detail: "codec_bytes overflows usize".to_owned(),
        })?;
    if payload.len() < expected_total {
        return Err(WebvgStreamError::PageTruncated {
            page_id,
            expected: expected_total,
            actual: payload.len(),
        });
    }
    if payload.len() > expected_total {
        return Err(WebvgStreamError::PageSymbol {
            page_id,
            detail: format!(
                "trailing bytes after codec blob: expected {expected_total}, got {}",
                payload.len()
            ),
        });
    }

    let codec_blob = &payload[WEBVG_PAGE_HEADER_BYTES..];
    if codec_blob.len() < 4 {
        return Err(WebvgStreamError::PageTruncated {
            page_id,
            expected: WEBVG_PAGE_HEADER_BYTES + 4,
            actual: payload.len(),
        });
    }
    let vmz8_magic = read_u32_le(codec_blob, 0).ok_or(WebvgStreamError::PageTruncated {
        page_id,
        expected: WEBVG_PAGE_HEADER_BYTES + 4,
        actual: payload.len(),
    })?;
    if vmz8_magic != WEBVG_VMZ8_MAGIC {
        return Err(WebvgStreamError::PageSymbol {
            page_id,
            detail: format!("bad codec magic {vmz8_magic:#010x}; expected VMZ8 ({WEBVG_VMZ8_MAGIC:#010x})"),
        });
    }

    Ok(WebvgParsedPagePayload {
        header: WebvgStreamPageHeader {
            version,
            flags,
            cluster_count,
            triangle_count,
            decoded_bytes,
            codec_bytes,
        },
        codec_blob,
    })
}

/// Sorts [`WebvgStreamDirectoryEntry`] records in place using the canonical spec 147 § 4.1
/// streaming order.
pub fn sort_stream_directory_entries(entries: &mut [WebvgStreamDirectoryEntry]) {
    sort_webvg_pages(entries, WebvgStreamDirectoryEntry::sort_key);
}
