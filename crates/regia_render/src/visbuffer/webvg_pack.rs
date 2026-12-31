// SPDX-License-Identifier: MPL-2.0
//! Cooked web virtual-geometry pack (`webvg-pack`, `<id>.vgpack`, magic `VGPK`, version 1;
//! `docs/specs/147-web-virtual-geometry.md` § 3, ADR-15788).
//!
//! Pure CPU encode and decode of streamed meshlet pages with no GPU types, safe to call from
//! native cookers and wasm decode workers. `.fmlt` ([`super::MeshletMesh::to_bytes`]) stays
//! unchanged; a `.vgpack` file encodes the same 96-byte [`super::Meshlet`] records plus
//! quantized vertex attributes and Edgebreaker triangle connectivity in Hilbert streaming order.

use std::collections::{BTreeMap, HashSet};

use thiserror::Error;

use super::meshlet::{MAX_MESHLET_TRIANGLES, MAX_MESHLET_VERTICES, Meshlet, MeshletMesh, ROOT_ERROR};
use super::webvg_codec::{
    DecodedVmz8Page, QuantGrid, VMZ8_FLAG_BITPACKED, VMZ8_FLAG_HAS_UVS, VMZ8_FLAG_POS15,
    VMZ8_FLAG_RANS_REGIA, VMZ8_MAGIC, VgsCodebook, Vmz8ClusterInput, decode_vgs_page_streams,
    decode_vmz8_from_chunks, encode_edgebreaker, encode_vgs_page_streams, encode_vmz8_streams,
    pack_oct_deterministic, quantize_uv_linear, rans4_decode_single, rans4_encode_single, read_uvarint,
    write_uvarint,
};
use super::webvg_stream::{self, WebvgBoundsAabb, WebvgPageSortKey};

/// Registry name of the cooked web virtual-geometry pack (`check-formats`, `regia upgrade-project`).
pub const WEBVG_PACK_FORMAT_NAME: &str = "webvg-pack";
/// File extension for cooked web virtual-geometry packs (`<id>.vgpack`).
pub const WEBVG_PACK_EXTENSION: &str = "vgpack";
/// Four-byte file header magic (`VGPK`).
pub const WEBVG_PACK_MAGIC: [u8; 4] = *b"VGPK";
/// Four-byte page payload header magic (`VGPG`).
pub const WEBVG_PAGE_MAGIC: [u8; 4] = *b"VGPG";
/// Current cooked pack format version.
pub const WEBVG_PACK_FORMAT_VERSION: u32 = 1;
/// Header flag bit 0: directory entries are stored in streaming order (spec 147 § 4.1).
pub const WEBVG_PACK_FLAG_STREAMING_ORDER: u32 = 1;
/// Directory and page flag bit 0: root page (every cluster has `parent_error == ROOT_ERROR`).
pub const WEBVG_PAGE_FLAG_ROOT: u32 = 1;
/// Fixed 3D Hilbert curve order for v1 packs (`256^3` cells).
pub const WEBVG_PACK_HILBERT_ORDER: u32 = webvg_stream::WEBVG_HILBERT_ORDER;
/// Byte size of the v1 file header (`128` bytes).
pub const WEBVG_PACK_HEADER_BYTES: usize = 128;
/// Byte size of one v1 directory entry (`48` bytes).
pub const WEBVG_PACK_DIR_ENTRY_BYTES: usize = 48;
/// Byte size of one v1 page payload header (`32` bytes).
pub const WEBVG_PAGE_HEADER_BYTES: usize = 32;
/// Maximum decoded byte size for any multi-cluster page (`65536` bytes; spec 147 § 3.3).
pub const WEBVG_MAX_PAGE_DECODED_BYTES: usize = 65_536;
/// Minimum decoded byte size of a valid page (one 96-byte `Meshlet` record).
pub const WEBVG_MIN_PAGE_DECODED_BYTES: usize = 96;

/// Hard cap on directory pages to prevent OOM on hostile fuzz inputs.
const MAX_PACK_PAGES: usize = 1_048_576;
/// Hard cap on cluster count to prevent OOM on hostile fuzz inputs.
const MAX_PACK_CLUSTERS: usize = 4_194_304;
/// Hard cap on decoded metadata blob per page.
const MAX_META_BYTES: usize = 2 * 1024 * 1024;

/// Stable schema layout descriptor fingerprinted by `cargo xtask check-formats`.
const WEBVG_PACK_V1_LAYOUT: &str = "\
webvg-pack:v1\n\
header(128):magic=VGPK,version:u32,flags:u32,page_count:u32,cluster_count:u32,\
source_vertex_count:u32,source_index_count:u32,lod_band_count:u32,hilbert_order:u32,\
first_view_pages:u32,bounds:[f32;4],directory_offset:u64,payload_offset:u64,\
blake3:[u8;32],reserved:[u8;24]\n\
dir_entry(48):page_id:u32,lod_band:u32,hilbert_rank:u64,flags:u32,payload_length:u32,\
decoded_bytes:u32,cluster_begin:u32,cluster_count:u32,reserved:u32,payload_file_offset:u64\n\
page_header(32):magic=VGPG,version:u32,flags:u32,cluster_count:u32,triangle_count:u32,\
decoded_bytes:u32,codec_bytes:u32,reserved:u32\n\
codec_blob:magic=VMZ8,vmz_decoded_bytes:u32,cluster_count:u32,vmz_flags:u32,\
aabb_min:[f32;3],aabb_extent:[f32;3],codebook_len:u32,codebook:vgs_rans4_11b_rans1_8b,\
vgs_len:u32,vgs:vgs1_streams,meta_len:u32,meta:mode_u8_lod_pool_parent_pool_meshlets_vdeltas\n";

/// Returns the deterministic layout fingerprint of `webvg-pack` for `cargo xtask check-formats`.
#[must_use]
pub fn webvg_pack_schema_fingerprint() -> String {
    WEBVG_PACK_V1_LAYOUT.to_string()
}

/// Source versions that migrate to [`WEBVG_PACK_FORMAT_VERSION`] (empty at v1).
#[must_use]
pub fn webvg_pack_migration_sources() -> Vec<u32> {
    Vec::new()
}

/// Errors returned while encoding, validating, or decoding a `webvg-pack` container or page.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum WebvgError {
    /// Header is not a valid v1 pack (bad magic, version 0, non-zero reserved bytes, bad flags,
    /// `hilbert_order != 8`, directory invariant violation, or trailing bytes).
    #[error(
        "webvg-pack unsupported version or invalid v1 container: {reason} [webvg_pack_unsupported_version]"
    )]
    PackUnsupportedVersion {
        /// Human-readable cause.
        reason: String,
    },
    /// Pack file version is newer than [`WEBVG_PACK_FORMAT_VERSION`].
    #[error(
        "webvg-pack version {found} is newer than supported version {WEBVG_PACK_FORMAT_VERSION}; \
         upgrade the engine [webvg_pack_newer_version]"
    )]
    PackNewerVersion {
        /// Version stored in the file header.
        found: u32,
    },
    /// BLAKE3-256 over bytes `128..EOF` does not match the header hash.
    #[error("webvg-pack BLAKE3 checksum mismatch [webvg_pack_hash]")]
    PackHashMismatch,
    /// A page payload or codec stream ended prematurely.
    #[error("webvg page truncated: {reason} [webvg_page_truncated]")]
    PageTruncated {
        /// Which section ended early.
        reason: &'static str,
    },
    /// A page codec blob failed magic, symbol (`0..=5`), rANS state, or exact consumption checks.
    #[error("webvg page invalid codec symbol or stream: {reason} [webvg_page_symbol]")]
    PageSymbol {
        /// What failed validation.
        reason: &'static str,
    },
    /// Input mesh or options cannot be encoded as a valid v1 pack.
    #[error("webvg encode error: {reason} [webvg_decode]")]
    EncodeInvalid {
        /// Validation failure description.
        reason: String,
    },
}

impl WebvgError {
    /// Stable lowercase ASCII error code matching `docs/specs/147-web-virtual-geometry.md` § 5.3.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::PackUnsupportedVersion { .. } => "webvg_pack_unsupported_version",
            Self::PackNewerVersion { .. } => "webvg_pack_newer_version",
            Self::PackHashMismatch => "webvg_pack_hash",
            Self::PageTruncated { .. } => "webvg_page_truncated",
            Self::PageSymbol { .. } => "webvg_page_symbol",
            Self::EncodeInvalid { .. } => "webvg_decode",
        }
    }
}

/// Computes the 3D Hilbert curve index of cell `(x, y, z)` at `bits` precision (Skilling 2004;
/// spec 147 § 4.1).
///
/// # Errors
///
/// Returns [`WebvgError::PackUnsupportedVersion`] for a bit depth outside `1..=21` or a
/// coordinate outside the grid.
pub fn hilbert3d(x: u32, y: u32, z: u32, bits: u32) -> Result<u64, WebvgError> {
    webvg_stream::hilbert3d(x, y, z, bits).map_err(hilbert_error)
}

fn hilbert_error(error: webvg_stream::WebvgStreamError) -> WebvgError {
    WebvgError::PackUnsupportedVersion {
        reason: error.to_string(),
    }
}

/// Maps an object-space point `p` into a `[0..=255]^3` cell inside the expanded cube AABB
/// (`origin`, `side`; a zero side becomes `1.0`), per spec 147 § 4.1.
#[must_use]
pub fn hilbert_cell(p: [f32; 3], origin: [f32; 3], side: f32) -> [u32; 3] {
    webvg_stream::hilbert::cell_in_cube(p, origin, f64::from(side), WEBVG_PACK_HILBERT_ORDER)
}

/// Decoded byte footprint of one cluster before 4 KB arena rounding:
/// 96-byte [`Meshlet`] + `4 * nv` vertex indices + `16 * nv` decoded vertex attributes
/// (`[f32; 3]` position + 4-byte normal/attr) + `4 * nt` packed triangles.
#[must_use]
pub fn cluster_decoded_bytes(vertex_count: u32, triangle_count: u32) -> usize {
    std::mem::size_of::<Meshlet>() + 20 * (vertex_count as usize) + 4 * (triangle_count as usize)
}

/// Partitions an ordered slice of `(cluster_index, decoded_bytes)` items from one `lod_band` into
/// pages so no multi-cluster page exceeds `max_page_decoded_bytes` (spec 147 § 3.3, C6).
///
/// A single cluster whose `decoded_bytes` already exceeds `max_page_decoded_bytes` becomes its
/// own single-cluster page and never shares a page with another cluster.
#[must_use]
pub fn partition_band_clusters_into_pages(
    items: &[(usize, usize)],
    max_page_decoded_bytes: usize,
) -> Vec<Vec<usize>> {
    let mut pages: Vec<Vec<usize>> = Vec::new();
    let mut current: Vec<usize> = Vec::new();
    let mut current_bytes: usize = 0;

    for &(cluster_idx, bytes) in items {
        if bytes > max_page_decoded_bytes {
            if !current.is_empty() {
                pages.push(std::mem::take(&mut current));
                current_bytes = 0;
            }
            pages.push(vec![cluster_idx]);
            continue;
        }
        if !current.is_empty() && current_bytes.saturating_add(bytes) > max_page_decoded_bytes {
            pages.push(std::mem::take(&mut current));
            current_bytes = 0;
        }
        current.push(cluster_idx);
        current_bytes = current_bytes.saturating_add(bytes);
    }
    if !current.is_empty() {
        pages.push(current);
    }
    pages
}

/// Parsed 128-byte `VGPK` v1 file header (spec 147 § 3.1).
#[derive(Clone, Debug, PartialEq)]
pub struct WebvgPackHeader {
    /// Format version (`1` for v1).
    pub version: u32,
    /// Header flags (`1` = streaming order).
    pub flags: u32,
    /// Total streaming pages (`>= 1`).
    pub page_count: u32,
    /// Total clusters across all pages (`>= 1`).
    pub cluster_count: u32,
    /// Length of the source mesh vertex buffer.
    pub source_vertex_count: u32,
    /// Index count of the source mesh.
    pub source_index_count: u32,
    /// Number of LOD bands (`>= 1`).
    pub lod_band_count: u32,
    /// 3D Hilbert curve bit depth (`8` for v1).
    pub hilbert_order: u32,
    /// Number of leading directory pages needed for the first drawn coarse cut (`1..=page_count`).
    pub first_view_pages: u32,
    /// Object-space bounding sphere (`[cx, cy, cz, radius]`).
    pub bounds: [f32; 4],
    /// Byte offset of the directory table (`128` for v1).
    pub directory_offset: u64,
    /// Byte offset of the first page payload (multiple of 4, `>= 128 + 48 * page_count`).
    pub payload_offset: u64,
    /// BLAKE3-256 digest of bytes `128..EOF`.
    pub blake3: [u8; 32],
}

/// Parsed 48-byte directory entry (spec 147 § 3.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WebvgDirectoryEntry {
    /// Unique page identifier (directory order is streaming order, not id order).
    pub page_id: u32,
    /// LOD band (`0` = finest, equal to max `Meshlet.level` in the page).
    pub lod_band: u32,
    /// 3D Hilbert curve rank (`0` for root pages).
    pub hilbert_rank: u64,
    /// Page flags (`bit 0` = root page).
    pub flags: u32,
    /// Payload length in bytes, including the 32-byte `VGPG` header (`>= 32`).
    pub payload_length: u32,
    /// Reconstructed decoded cluster byte count before arena rounding (`>= 96`).
    pub decoded_bytes: u32,
    /// First cluster index of this page in the pack's cluster array.
    pub cluster_begin: u32,
    /// Number of clusters in this page (`>= 1`).
    pub cluster_count: u32,
    /// Absolute 4-byte-aligned byte offset of the `VGPG` payload in the `.vgpack` file.
    pub payload_file_offset: u64,
}

impl WebvgDirectoryEntry {
    /// True when bit 0 (`WEBVG_PAGE_FLAG_ROOT`) is set.
    #[must_use]
    pub const fn is_root(self) -> bool {
        (self.flags & WEBVG_PAGE_FLAG_ROOT) != 0
    }

    fn sort_key(&self) -> WebvgPageSortKey {
        WebvgPageSortKey {
            page_id: self.page_id,
            lod_band: self.lod_band,
            hilbert_rank: self.hilbert_rank,
            is_root: self.is_root(),
        }
    }
}

/// Sorts directory entries into the canonical streaming order of spec 147 § 4.1:
/// root pages first (`page_id` ascending), then non-root pages (`lod_band` descending,
/// `hilbert_rank` ascending, `page_id` ascending).
pub fn sort_directory_streaming_order(entries: &mut [WebvgDirectoryEntry]) {
    webvg_stream::sort_webvg_pages(entries, WebvgDirectoryEntry::sort_key);
}

/// Parsed 32-byte `VGPG` page header (spec 147 § 3.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WebvgPageHeader {
    /// Page format version (`1`).
    pub version: u32,
    /// Page flags (`bit 0` = root page).
    pub flags: u32,
    /// Number of clusters in this page.
    pub cluster_count: u32,
    /// Total triangles across all clusters in this page.
    pub triangle_count: u32,
    /// Reconstructed byte footprint matching the directory entry.
    pub decoded_bytes: u32,
    /// Length of the `VMZ8` codec blob immediately following this header.
    pub codec_bytes: u32,
}

/// Optional per-vertex attributes supplied alongside positions when encoding a `.vgpack`.
#[derive(Clone, Copy, Debug, Default)]
pub struct WebvgPackAttributes<'a> {
    /// Optional per-vertex unit normals (parallel to source positions).
    pub normals: Option<&'a [[f32; 3]]>,
    /// Optional per-vertex UVs (parallel to source positions).
    pub uvs: Option<&'a [[f32; 2]]>,
    /// Optional per-vertex cavity/AO values in `[0.0, 1.0]` when UVs are absent.
    pub cavity: Option<&'a [f32]>,
}

/// Encoding options for [`encode_webvg_pack_with_options`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WebvgEncodeOptions {
    /// Position quantization bit depth (`14` or `15`; defaults to `15`).
    pub pos_bits: u32,
    /// Maximum decoded bytes allowed for any multi-cluster page (defaults to
    /// [`WEBVG_MAX_PAGE_DECODED_BYTES`]).
    pub max_page_decoded_bytes: usize,
}

impl Default for WebvgEncodeOptions {
    fn default() -> Self {
        Self {
            pos_bits: 15,
            max_page_decoded_bytes: WEBVG_MAX_PAGE_DECODED_BYTES,
        }
    }
}

/// Decoded geometry and cluster records for one `VGPG` streaming page.
#[derive(Clone, Debug, PartialEq)]
pub struct DecodedWebvgPage {
    /// Page header fields.
    pub header: WebvgPageHeader,
    /// Quantization grid used to dequantize `positions`.
    pub quant_grid: QuantGrid,
    /// Whether this page carries UVs (`true`) or 6-bit cavity (`false`).
    pub has_uvs: bool,
    /// Reconstructed 96-byte [`Meshlet`] records with `vertex_offset` / `triangle_offset`
    /// indexing into this page's `vertices` and `triangles` arrays.
    pub meshlets: Vec<Meshlet>,
    /// Source mesh vertex indices referenced by `meshlets`.
    pub vertices: Vec<u32>,
    /// Packed cluster-local triangles (`v0 | (v1 << 8) | (v2 << 16)`).
    pub triangles: Vec<u32>,
    /// Quantized integer grid coordinates parallel to `vertices`.
    pub grid_positions: Vec<[u32; 3]>,
    /// Dequantized object-space `f32` positions parallel to `vertices`.
    pub positions: Vec<[f32; 3]>,
    /// Octahedral 8-bit normals `[nx, ny]` parallel to `vertices`.
    pub oct_normals: Vec<[u8; 2]>,
    /// 6-bit cavity values parallel to `vertices` when `!has_uvs`.
    pub cavity: Option<Vec<u8>>,
    /// 16-bit linear quantized UVs parallel to `vertices` when `has_uvs`.
    pub uvs: Option<Vec<[u16; 2]>>,
    /// VMZ8 GPU bit-packed payload bytes for this page.
    pub gpu_bitpack: Vec<u8>,
}

/// Full decoded `VGPK` v1 pack.
#[derive(Clone, Debug, PartialEq)]
pub struct DecodedWebvgPack {
    /// Validated 128-byte file header.
    pub header: WebvgPackHeader,
    /// Validated directory entries in streaming order.
    pub directory: Vec<WebvgDirectoryEntry>,
    /// Decoded pages in directory order.
    pub pages: Vec<DecodedWebvgPage>,
}

impl DecodedWebvgPack {
    /// Reconstructs a validated [`MeshletMesh`] containing all clusters from every page,
    /// ordered by `level` ascending to match `.fmlt` conventions.
    ///
    /// # Errors
    ///
    /// Returns [`WebvgError::PageSymbol`] if the reconstructed hierarchy fails
    /// [`MeshletMesh::validate`].
    pub fn to_meshlet_mesh(&self) -> Result<MeshletMesh, WebvgError> {
        let mut pairs: Vec<(usize, usize)> = Vec::with_capacity(self.header.cluster_count as usize);
        for (p_idx, page) in self.pages.iter().enumerate() {
            for c_idx in 0..page.meshlets.len() {
                pairs.push((p_idx, c_idx));
            }
        }
        pairs.sort_by_key(|&(p_idx, c_idx)| self.pages[p_idx].meshlets[c_idx].level);

        let mut meshlets = Vec::with_capacity(pairs.len());
        let mut vertices = Vec::new();
        let mut triangles = Vec::new();
        for (p_idx, c_idx) in pairs {
            let page = &self.pages[p_idx];
            let mut m = page.meshlets[c_idx];
            let v_start = m.vertex_offset as usize;
            let v_end = v_start + m.vertex_count as usize;
            let t_start = m.triangle_offset as usize;
            let t_end = t_start + m.triangle_count as usize;
            m.vertex_offset = vertices.len() as u32;
            m.triangle_offset = triangles.len() as u32;
            vertices.extend_from_slice(&page.vertices[v_start..v_end]);
            triangles.extend_from_slice(&page.triangles[t_start..t_end]);
            meshlets.push(m);
        }

        let mesh = MeshletMesh {
            source_vertex_count: self.header.source_vertex_count,
            source_index_count: self.header.source_index_count,
            bounds: self.header.bounds,
            meshlets,
            vertices,
            triangles,
            ..MeshletMesh::default()
        };
        mesh.validate().map_err(|_| WebvgError::PageSymbol {
            reason: "reconstructed MeshletMesh failed validation",
        })?;
        Ok(mesh)
    }
}

/// Computes the mesh AABB `(min, max)` over `positions`.
fn compute_aabb(positions: &[[f32; 3]]) -> ([f32; 3], [f32; 3]) {
    let mut lo = [f32::MAX; 3];
    let mut hi = [f32::MIN; 3];
    for p in positions {
        for k in 0..3 {
            if p[k].is_finite() {
                lo[k] = lo[k].min(p[k]);
                hi[k] = hi[k].max(p[k]);
            }
        }
    }
    if lo[0] > hi[0] {
        ([0.0; 3], [0.0; 3])
    } else {
        (lo, hi)
    }
}

/// Encodes Regia per-cluster `Meshlet` fields (exact `f32::to_bits`) and delta-varint source
/// vertex indices for one page, compressing with 4-way 11-bit rANS4 when smaller.
fn encode_page_metadata(meshlets: &[Meshlet], source_vertices: &[u32]) -> Vec<u8> {
    // Deduplicate (lod, lod_error) and (parent, parent_error) pairs shared across sibling clusters.
    let mut lod_pool: Vec<([u32; 4], u32)> = Vec::new();
    let mut parent_pool: Vec<([u32; 4], u32)> = Vec::new();
    let mut lod_map: BTreeMap<([u32; 4], u32), u32> = BTreeMap::new();
    let mut parent_map: BTreeMap<([u32; 4], u32), u32> = BTreeMap::new();

    let mut lod_indices = Vec::with_capacity(meshlets.len());
    let mut parent_indices = Vec::with_capacity(meshlets.len());
    for m in meshlets {
        let lod_key = (m.lod.map(f32::to_bits), m.lod_error.to_bits());
        let l_idx = *lod_map.entry(lod_key).or_insert_with(|| {
            let idx = lod_pool.len() as u32;
            lod_pool.push(lod_key);
            idx
        });
        lod_indices.push(l_idx);

        let par_key = (m.parent.map(f32::to_bits), m.parent_error.to_bits());
        let p_idx = *parent_map.entry(par_key).or_insert_with(|| {
            let idx = parent_pool.len() as u32;
            parent_pool.push(par_key);
            idx
        });
        parent_indices.push(p_idx);
    }

    let mut raw = Vec::with_capacity(
        16 + (lod_pool.len() + parent_pool.len()) * 20 + meshlets.len() * 40 + source_vertices.len() * 2,
    );
    write_uvarint(&mut raw, lod_pool.len() as u32);
    for (sph, err) in &lod_pool {
        for w in sph {
            raw.extend_from_slice(&w.to_le_bytes());
        }
        raw.extend_from_slice(&err.to_le_bytes());
    }
    write_uvarint(&mut raw, parent_pool.len() as u32);
    for (sph, err) in &parent_pool {
        for w in sph {
            raw.extend_from_slice(&w.to_le_bytes());
        }
        raw.extend_from_slice(&err.to_le_bytes());
    }
    for (i, m) in meshlets.iter().enumerate() {
        for f in m.bounds {
            raw.extend_from_slice(&f.to_bits().to_le_bytes());
        }
        for f in m.cone {
            raw.extend_from_slice(&f.to_bits().to_le_bytes());
        }
        write_uvarint(&mut raw, lod_indices[i]);
        write_uvarint(&mut raw, parent_indices[i]);
        write_uvarint(&mut raw, m.level);
        write_uvarint(&mut raw, m.pad);
    }

    // Zigzag-varint delta coding of source vertex indices per cluster.
    let mut v_cursor = 0usize;
    for m in meshlets {
        let mut prev = 0i64;
        for _ in 0..(m.vertex_count as usize) {
            let cur = i64::from(source_vertices[v_cursor]);
            v_cursor += 1;
            let delta = cur - prev;
            prev = cur;
            let zz = ((delta << 1) ^ (delta >> 63)) as u64;
            let mut v = zz;
            while v >= 0x80 {
                raw.push(((v & 0x7f) | 0x80) as u8);
                v >>= 7;
            }
            raw.push((v & 0x7f) as u8);
        }
    }

    let compressed = rans4_encode_single(&raw);
    if !compressed.is_empty() && compressed.len() < raw.len() {
        let mut out = Vec::with_capacity(1 + compressed.len());
        out.push(1);
        out.extend_from_slice(&compressed);
        out
    } else {
        let mut out = Vec::with_capacity(1 + raw.len());
        out.push(0);
        out.extend_from_slice(&raw);
        out
    }
}

fn read_u64_varint(bytes: &[u8], pos: &mut usize) -> Result<u64, WebvgError> {
    let mut v = 0u64;
    let mut shift = 0u32;
    loop {
        if shift >= 70 {
            return Err(WebvgError::PageSymbol {
                reason: "u64 varint exceeds 64 bits",
            });
        }
        let b = *bytes.get(*pos).ok_or(WebvgError::PageTruncated {
            reason: "truncated u64 varint in page metadata",
        })?;
        *pos += 1;
        if shift == 63 && b > 1 {
            return Err(WebvgError::PageSymbol {
                reason: "u64 varint overflow",
            });
        }
        v |= u64::from(b & 0x7f) << shift;
        if (b & 0x80) == 0 {
            return Ok(v);
        }
        shift += 7;
    }
}

fn decode_page_metadata(bytes: &[u8], vmz: &DecodedVmz8Page) -> Result<(Vec<Meshlet>, Vec<u32>), WebvgError> {
    let mode = *bytes.first().ok_or(WebvgError::PageTruncated {
        reason: "empty page metadata block",
    })?;
    let owned_raw;
    let raw: &[u8] = match mode {
        0 => &bytes[1..],
        1 => {
            owned_raw = rans4_decode_single(&bytes[1..])?;
            &owned_raw
        }
        _ => {
            return Err(WebvgError::PageSymbol {
                reason: "unknown page metadata compression mode",
            });
        }
    };
    if raw.len() > MAX_META_BYTES {
        return Err(WebvgError::PageSymbol {
            reason: "page metadata exceeds size limit",
        });
    }

    let mut pos = 0usize;
    let read_f32_4 = |pos: &mut usize| -> Result<[f32; 4], WebvgError> {
        let sl = raw.get(*pos..*pos + 16).ok_or(WebvgError::PageTruncated {
            reason: "truncated vec4 in page metadata",
        })?;
        *pos += 16;
        Ok([
            f32::from_bits(u32::from_le_bytes([sl[0], sl[1], sl[2], sl[3]])),
            f32::from_bits(u32::from_le_bytes([sl[4], sl[5], sl[6], sl[7]])),
            f32::from_bits(u32::from_le_bytes([sl[8], sl[9], sl[10], sl[11]])),
            f32::from_bits(u32::from_le_bytes([sl[12], sl[13], sl[14], sl[15]])),
        ])
    };
    let read_f32_1 = |pos: &mut usize| -> Result<f32, WebvgError> {
        let sl = raw.get(*pos..*pos + 4).ok_or(WebvgError::PageTruncated {
            reason: "truncated f32 in page metadata",
        })?;
        *pos += 4;
        Ok(f32::from_bits(u32::from_le_bytes([sl[0], sl[1], sl[2], sl[3]])))
    };

    let cl_count = vmz.clusters.len();
    let lod_pool_len = read_uvarint(raw, &mut pos)? as usize;
    if lod_pool_len == 0 || lod_pool_len > cl_count {
        return Err(WebvgError::PageSymbol {
            reason: "invalid lod pool count in page metadata",
        });
    }
    let mut lod_pool = Vec::with_capacity(lod_pool_len);
    for _ in 0..lod_pool_len {
        let sph = read_f32_4(&mut pos)?;
        let err = read_f32_1(&mut pos)?;
        lod_pool.push((sph, err));
    }

    let parent_pool_len = read_uvarint(raw, &mut pos)? as usize;
    if parent_pool_len == 0 || parent_pool_len > cl_count {
        return Err(WebvgError::PageSymbol {
            reason: "invalid parent pool count in page metadata",
        });
    }
    let mut parent_pool = Vec::with_capacity(parent_pool_len);
    for _ in 0..parent_pool_len {
        let sph = read_f32_4(&mut pos)?;
        let err = read_f32_1(&mut pos)?;
        parent_pool.push((sph, err));
    }

    let mut meshlets = Vec::with_capacity(cl_count);
    let mut v_off = 0u32;
    let mut t_off = 0u32;
    for cl in &vmz.clusters {
        let bounds = read_f32_4(&mut pos)?;
        let cone = read_f32_4(&mut pos)?;
        let lod_idx = read_uvarint(raw, &mut pos)? as usize;
        let parent_idx = read_uvarint(raw, &mut pos)? as usize;
        let level = read_uvarint(raw, &mut pos)?;
        let pad = read_uvarint(raw, &mut pos)?;
        let &(lod, lod_error) = lod_pool.get(lod_idx).ok_or(WebvgError::PageSymbol {
            reason: "lod pool index out of range",
        })?;
        let &(parent, parent_error) = parent_pool.get(parent_idx).ok_or(WebvgError::PageSymbol {
            reason: "parent pool index out of range",
        })?;
        if parent_error < lod_error {
            return Err(WebvgError::PageSymbol {
                reason: "meshlet parent_error below lod_error",
            });
        }
        let nv = cl.grid_pos.len();
        let nt = cl.triangles.len();
        if nv > MAX_MESHLET_VERTICES || nt == 0 || nt > MAX_MESHLET_TRIANGLES {
            return Err(WebvgError::PageSymbol {
                reason: "meshlet vertex or triangle count exceeds limits",
            });
        }
        meshlets.push(Meshlet {
            bounds,
            cone,
            lod,
            parent,
            lod_error,
            parent_error,
            vertex_offset: v_off,
            triangle_offset: t_off,
            vertex_count: nv as u32,
            triangle_count: nt as u32,
            level,
            pad,
        });
        v_off = v_off.saturating_add(nv as u32);
        t_off = t_off.saturating_add(nt as u32);
    }

    let mut source_vertices = Vec::with_capacity(v_off as usize);
    for m in &meshlets {
        let mut prev = 0i64;
        for _ in 0..(m.vertex_count as usize) {
            let zz = read_u64_varint(raw, &mut pos)?;
            let delta = ((zz >> 1) as i64) ^ -((zz & 1) as i64);
            let cur = prev.checked_add(delta).ok_or(WebvgError::PageSymbol {
                reason: "source vertex index delta overflow",
            })?;
            let cur_u32 = u32::try_from(cur).map_err(|_| WebvgError::PageSymbol {
                reason: "decoded source vertex index out of u32 range",
            })?;
            prev = cur;
            source_vertices.push(cur_u32);
        }
    }

    if pos != raw.len() {
        return Err(WebvgError::PageSymbol {
            reason: "trailing unconsumed bytes in page metadata",
        });
    }

    Ok((meshlets, source_vertices))
}

/// Encodes one page's `VGPG` payload bytes (`32`-byte header + `VMZ8` rANS codec blob).
fn encode_page_payload(
    is_root: bool,
    decoded_bytes: u32,
    grid: &QuantGrid,
    has_uvs: bool,
    vmz_inputs: &[Vmz8ClusterInput],
    meshlets: &[Meshlet],
    source_vertices: &[u32],
) -> Result<Vec<u8>, WebvgError> {
    let encoded_streams = encode_vmz8_streams(vmz_inputs, grid, has_uvs)?;
    let codebook = VgsCodebook::from_chunks(&encoded_streams.chunks)?;
    let codebook_bytes = codebook.to_bytes();
    let vgs_bytes = encode_vgs_page_streams(&encoded_streams.chunks, &codebook)?;
    let meta_bytes = encode_page_metadata(meshlets, source_vertices);

    let vmz_flags = encoded_streams.vmz_flags | VMZ8_FLAG_RANS_REGIA;
    let codec_len = 16 + 24 + 4 + codebook_bytes.len() + 4 + vgs_bytes.len() + 4 + meta_bytes.len();
    let total_tris: u32 = meshlets.iter().map(|m| m.triangle_count).sum();
    let page_flags = if is_root { WEBVG_PAGE_FLAG_ROOT } else { 0 };

    let mut out = Vec::with_capacity(WEBVG_PAGE_HEADER_BYTES + codec_len);
    // 32-byte VGPG page header.
    out.extend_from_slice(&WEBVG_PAGE_MAGIC);
    out.extend_from_slice(&WEBVG_PACK_FORMAT_VERSION.to_le_bytes());
    out.extend_from_slice(&page_flags.to_le_bytes());
    out.extend_from_slice(&(meshlets.len() as u32).to_le_bytes());
    out.extend_from_slice(&total_tris.to_le_bytes());
    out.extend_from_slice(&decoded_bytes.to_le_bytes());
    out.extend_from_slice(&(codec_len as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // reserved

    // Codec blob starting with 0x385A4D56 ("VMZ8").
    out.extend_from_slice(&VMZ8_MAGIC.to_le_bytes());
    out.extend_from_slice(&encoded_streams.decoded_gpu_bytes.to_le_bytes());
    out.extend_from_slice(&encoded_streams.cluster_count.to_le_bytes());
    out.extend_from_slice(&vmz_flags.to_le_bytes());
    for f in grid.min_b {
        out.extend_from_slice(&f.to_bits().to_le_bytes());
    }
    for f in grid.extent {
        out.extend_from_slice(&f.to_bits().to_le_bytes());
    }
    out.extend_from_slice(&(codebook_bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(&codebook_bytes);
    out.extend_from_slice(&(vgs_bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(&vgs_bytes);
    out.extend_from_slice(&(meta_bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(&meta_bytes);

    Ok(out)
}

/// Encodes a [`MeshletMesh`] and its source vertex positions (and optional attributes) into a
/// complete `VGPK` v1 `.vgpack` byte buffer using [`WebvgEncodeOptions::default`].
///
/// # Errors
///
/// Returns [`WebvgError::EncodeInvalid`] if the mesh fails validation or attribute lengths mismatch.
pub fn encode_webvg_pack(
    mesh: &MeshletMesh,
    positions: &[[f32; 3]],
    attributes: WebvgPackAttributes<'_>,
) -> Result<Vec<u8>, WebvgError> {
    encode_webvg_pack_with_options(mesh, positions, attributes, WebvgEncodeOptions::default())
}

/// Encodes a [`MeshletMesh`] into a `VGPK` v1 `.vgpack` buffer with explicit encoding options.
///
/// # Errors
///
/// Returns [`WebvgError::EncodeInvalid`] on empty or invalid meshlets or mismatched attribute arrays.
pub fn encode_webvg_pack_with_options(
    mesh: &MeshletMesh,
    positions: &[[f32; 3]],
    attributes: WebvgPackAttributes<'_>,
    options: WebvgEncodeOptions,
) -> Result<Vec<u8>, WebvgError> {
    mesh.validate().map_err(|e| WebvgError::EncodeInvalid {
        reason: format!("invalid MeshletMesh: {e}"),
    })?;
    if mesh.meshlets.is_empty() {
        return Err(WebvgError::EncodeInvalid {
            reason: "mesh has no clusters".to_string(),
        });
    }
    if positions.len() < mesh.source_vertex_count as usize {
        return Err(WebvgError::EncodeInvalid {
            reason: format!(
                "position buffer length {} < source_vertex_count {}",
                positions.len(),
                mesh.source_vertex_count
            ),
        });
    }
    if let Some(normals) = attributes.normals
        && normals.len() < mesh.source_vertex_count as usize
    {
        return Err(WebvgError::EncodeInvalid {
            reason: "normals length shorter than source_vertex_count".to_string(),
        });
    }
    if let Some(uvs) = attributes.uvs
        && uvs.len() < mesh.source_vertex_count as usize
    {
        return Err(WebvgError::EncodeInvalid {
            reason: "uvs length shorter than source_vertex_count".to_string(),
        });
    }
    if let Some(cav) = attributes.cavity
        && cav.len() < mesh.source_vertex_count as usize
    {
        return Err(WebvgError::EncodeInvalid {
            reason: "cavity length shorter than source_vertex_count".to_string(),
        });
    }

    let has_uvs = attributes.uvs.is_some();
    let (aabb_min, aabb_max) = compute_aabb(&positions[..mesh.source_vertex_count as usize]);
    let grid = QuantGrid::from_aabb(aabb_min, aabb_max, options.pos_bits);
    let mesh_bounds = WebvgBoundsAabb::new(aabb_min, aabb_max);
    let rank_for_point = |point| {
        webvg_stream::hilbert_rank_for_point(point, mesh_bounds, WEBVG_PACK_HILBERT_ORDER)
            .map_err(hilbert_error)
    };

    // Group clusters by (is_root, level) so root pages hold only root clusters and every page
    // holds clusters of a single lod_band.
    let mut buckets: BTreeMap<(bool, u32), Vec<(u64, usize)>> = BTreeMap::new();
    for (ci, m) in mesh.meshlets.iter().enumerate() {
        let is_root = m.parent_error >= ROOT_ERROR;
        let rank = if is_root {
            0
        } else {
            rank_for_point([m.bounds[0], m.bounds[1], m.bounds[2]])?
        };
        buckets.entry((is_root, m.level)).or_default().push((rank, ci));
    }

    struct BuiltPage {
        entry: WebvgDirectoryEntry,
        payload: Vec<u8>,
    }

    let mut built_pages: Vec<BuiltPage> = Vec::new();
    let mut next_page_id = 0u32;

    for ((is_root, lod_band), mut list) in buckets {
        list.sort_by_key(|&(rank, ci)| (rank, ci));
        let sized: Vec<(usize, usize)> = list
            .iter()
            .map(|&(_, ci)| {
                let m = &mesh.meshlets[ci];
                (ci, cluster_decoded_bytes(m.vertex_count, m.triangle_count))
            })
            .collect();
        let groups = partition_band_clusters_into_pages(&sized, options.max_page_decoded_bytes);

        for cluster_ids in groups {
            let mut vmz_inputs = Vec::with_capacity(cluster_ids.len());
            let mut page_meshlets = Vec::with_capacity(cluster_ids.len());
            let mut page_source_verts = Vec::new();
            let mut decoded_bytes = 0usize;
            let mut c_lo = [f32::MAX; 3];
            let mut c_hi = [f32::MIN; 3];

            for &ci in &cluster_ids {
                let m = mesh.meshlets[ci];
                decoded_bytes += cluster_decoded_bytes(m.vertex_count, m.triangle_count);
                for k in 0..3 {
                    c_lo[k] = c_lo[k].min(m.bounds[k]);
                    c_hi[k] = c_hi[k].max(m.bounds[k]);
                }

                let nv = m.vertex_count as usize;
                let nt = m.triangle_count as usize;
                let v_slice = &mesh.vertices[m.vertex_offset as usize..m.vertex_offset as usize + nv];
                let t_slice = &mesh.triangles[m.triangle_offset as usize..m.triangle_offset as usize + nt];
                let local_tris: Vec<[u8; 3]> = t_slice
                    .iter()
                    .map(|&packed| {
                        [
                            (packed & 0xff) as u8,
                            ((packed >> 8) & 0xff) as u8,
                            ((packed >> 16) & 0xff) as u8,
                        ]
                    })
                    .collect();

                let eb = encode_edgebreaker(nv, &local_tris)?;
                let mut grid_pos = Vec::with_capacity(nv);
                let mut oct_normals = Vec::with_capacity(nv);
                let mut cavity = if has_uvs {
                    Vec::new()
                } else {
                    Vec::with_capacity(nv)
                };
                let mut uvs = if has_uvs {
                    Vec::with_capacity(nv)
                } else {
                    Vec::new()
                };

                // Compute smooth geometric normals as fallback when caller passed no normals.
                let fallback_normals = if attributes.normals.is_none() {
                    let mut acc = vec![[0.0f64; 3]; nv];
                    for &[a, b, c] in &eb.triangles {
                        let p0 = positions[v_slice[usize::from(eb.new_to_old[usize::from(a)])] as usize];
                        let p1 = positions[v_slice[usize::from(eb.new_to_old[usize::from(b)])] as usize];
                        let p2 = positions[v_slice[usize::from(eb.new_to_old[usize::from(c)])] as usize];
                        let e1 = [
                            f64::from(p1[0] - p0[0]),
                            f64::from(p1[1] - p0[1]),
                            f64::from(p1[2] - p0[2]),
                        ];
                        let e2 = [
                            f64::from(p2[0] - p0[0]),
                            f64::from(p2[1] - p0[1]),
                            f64::from(p2[2] - p0[2]),
                        ];
                        let cx = e1[1] * e2[2] - e1[2] * e2[1];
                        let cy = e1[2] * e2[0] - e1[0] * e2[2];
                        let cz = e1[0] * e2[1] - e1[1] * e2[0];
                        for idx in [usize::from(a), usize::from(b), usize::from(c)] {
                            acc[idx][0] += cx;
                            acc[idx][1] += cy;
                            acc[idx][2] += cz;
                        }
                    }
                    Some(acc)
                } else {
                    None
                };

                for (new_idx, &old_idx) in eb.new_to_old.iter().enumerate() {
                    let gv = v_slice[usize::from(old_idx)];
                    page_source_verts.push(gv);
                    let gvu = gv as usize;
                    grid_pos.push(grid.quantize(positions[gvu]));
                    let oct = if let Some(normals) = attributes.normals {
                        let n = normals[gvu];
                        pack_oct_deterministic(f64::from(n[0]), f64::from(n[1]), f64::from(n[2]))
                    } else if let Some(ref fb) = fallback_normals {
                        let n = fb[new_idx];
                        pack_oct_deterministic(n[0], n[1], n[2])
                    } else {
                        [128, 128]
                    };
                    oct_normals.push(oct);
                    if let Some(uv_arr) = attributes.uvs {
                        let uv = uv_arr[gvu];
                        uvs.push([quantize_uv_linear(uv[0]), quantize_uv_linear(uv[1])]);
                    } else {
                        let c_val = attributes.cavity.map_or(32u8, |arr| {
                            ((arr[gvu] * 63.0 + 0.5).floor() as i32).clamp(0, 63) as u8
                        });
                        cavity.push(c_val);
                    }
                }

                vmz_inputs.push(Vmz8ClusterInput {
                    grid_pos,
                    oct_normals,
                    cavity,
                    uvs,
                    triangles: eb.triangles,
                    eb_codes: eb.eb_codes,
                    eb_extra: eb.eb_extra,
                    max_tri_delta: eb.max_tri_delta,
                });
                page_meshlets.push(m);
            }

            let hilbert_rank = if is_root {
                0
            } else {
                rank_for_point(WebvgBoundsAabb::new(c_lo, c_hi).center())?
            };

            let payload = encode_page_payload(
                is_root,
                decoded_bytes as u32,
                &grid,
                has_uvs,
                &vmz_inputs,
                &page_meshlets,
                &page_source_verts,
            )?;

            let page_id = next_page_id;
            next_page_id += 1;
            built_pages.push(BuiltPage {
                entry: WebvgDirectoryEntry {
                    page_id,
                    lod_band,
                    hilbert_rank,
                    flags: if is_root { WEBVG_PAGE_FLAG_ROOT } else { 0 },
                    payload_length: payload.len() as u32,
                    decoded_bytes: decoded_bytes as u32,
                    cluster_begin: 0,
                    cluster_count: page_meshlets.len() as u32,
                    payload_file_offset: 0,
                },
                payload,
            });
        }
    }

    // Sort pages into streaming order (spec 147 § 4.1).
    webvg_stream::sort_webvg_pages(&mut built_pages, |page| page.entry.sort_key());

    let page_count = built_pages.len() as u32;
    let root_pages = built_pages.iter().filter(|p| p.entry.is_root()).count() as u32;
    let first_view_pages = root_pages.max(1).min(page_count);
    let lod_band_count = mesh.level_count().max(1);

    let dir_bytes = (page_count as usize) * WEBVG_PACK_DIR_ENTRY_BYTES;
    let payload_offset = (WEBVG_PACK_HEADER_BYTES + dir_bytes) as u64;
    let mut cur_cluster = 0u32;
    let mut cur_offset = payload_offset;
    for bp in &mut built_pages {
        bp.entry.cluster_begin = cur_cluster;
        cur_cluster += bp.entry.cluster_count;
        bp.entry.payload_file_offset = cur_offset;
        cur_offset += u64::from(bp.entry.payload_length);
        let rem = (cur_offset % 4) as usize;
        if rem != 0 {
            cur_offset += (4 - rem) as u64;
        }
    }

    // Write bytes 128..EOF first so we can compute BLAKE3 cleanly.
    let mut body =
        Vec::with_capacity(dir_bytes + built_pages.iter().map(|p| p.payload.len() + 3).sum::<usize>());
    for bp in &built_pages {
        write_dir_entry(&mut body, bp.entry);
    }
    for (idx, bp) in built_pages.iter().enumerate() {
        body.extend_from_slice(&bp.payload);
        if idx + 1 < built_pages.len() {
            let pad = (4 - (bp.payload.len() % 4)) % 4;
            body.resize(body.len() + pad, 0);
        }
    }

    let hash = *blake3::hash(&body).as_bytes();
    let header = WebvgPackHeader {
        version: WEBVG_PACK_FORMAT_VERSION,
        flags: WEBVG_PACK_FLAG_STREAMING_ORDER,
        page_count,
        cluster_count: cur_cluster,
        source_vertex_count: mesh.source_vertex_count,
        source_index_count: mesh.source_index_count,
        lod_band_count,
        hilbert_order: WEBVG_PACK_HILBERT_ORDER,
        first_view_pages,
        bounds: mesh.bounds,
        directory_offset: WEBVG_PACK_HEADER_BYTES as u64,
        payload_offset,
        blake3: hash,
    };

    let mut out = Vec::with_capacity(WEBVG_PACK_HEADER_BYTES + body.len());
    write_pack_header(&mut out, &header);
    out.extend_from_slice(&body);
    Ok(out)
}

/// Re-encodes an already-decoded [`DecodedWebvgPack`] deterministically using its exact integer
/// quantized coordinates, normals, and cluster metadata (used for round-trip verification and
/// corpus idempotence without float re-quantization drift).
///
/// # Errors
///
/// Returns [`WebvgError::EncodeInvalid`] if any page fails encoding.
pub fn encode_decoded_webvg_pack(pack: &DecodedWebvgPack) -> Result<Vec<u8>, WebvgError> {
    if pack.directory.len() != pack.pages.len() || pack.pages.is_empty() {
        return Err(WebvgError::EncodeInvalid {
            reason: "decoded pack has empty or mismatched directory/pages".to_string(),
        });
    }

    let mut entries = pack.directory.clone();
    let mut payloads = Vec::with_capacity(pack.pages.len());

    for (entry, page) in entries.iter_mut().zip(&pack.pages) {
        let mut vmz_inputs = Vec::with_capacity(page.meshlets.len());
        let mut reordered_source_verts = Vec::with_capacity(page.vertices.len());

        for m in &page.meshlets {
            let nv = m.vertex_count as usize;
            let nt = m.triangle_count as usize;
            let v0 = m.vertex_offset as usize;
            let t0 = m.triangle_offset as usize;
            let local_tris: Vec<[u8; 3]> = page.triangles[t0..t0 + nt]
                .iter()
                .map(|&packed| {
                    [
                        (packed & 0xff) as u8,
                        ((packed >> 8) & 0xff) as u8,
                        ((packed >> 16) & 0xff) as u8,
                    ]
                })
                .collect();
            let eb = encode_edgebreaker(nv, &local_tris)?;
            let mut grid_pos = Vec::with_capacity(nv);
            let mut oct_normals = Vec::with_capacity(nv);
            let mut cavity = if page.has_uvs {
                Vec::new()
            } else {
                Vec::with_capacity(nv)
            };
            let mut uvs = if page.has_uvs {
                Vec::with_capacity(nv)
            } else {
                Vec::new()
            };
            for &old_i in &eb.new_to_old {
                let idx = v0 + usize::from(old_i);
                reordered_source_verts.push(page.vertices[idx]);
                grid_pos.push(page.grid_positions[idx]);
                oct_normals.push(page.oct_normals[idx]);
                if let Some(ref uv_arr) = page.uvs {
                    uvs.push(uv_arr[idx]);
                } else if let Some(ref cav_arr) = page.cavity {
                    cavity.push(cav_arr[idx]);
                }
            }
            vmz_inputs.push(Vmz8ClusterInput {
                grid_pos,
                oct_normals,
                cavity,
                uvs,
                triangles: eb.triangles,
                eb_codes: eb.eb_codes,
                eb_extra: eb.eb_extra,
                max_tri_delta: eb.max_tri_delta,
            });
        }

        let payload = encode_page_payload(
            entry.is_root(),
            entry.decoded_bytes,
            &page.quant_grid,
            page.has_uvs,
            &vmz_inputs,
            &page.meshlets,
            &reordered_source_verts,
        )?;
        entry.payload_length = payload.len() as u32;
        payloads.push(payload);
    }

    let dir_bytes = entries.len() * WEBVG_PACK_DIR_ENTRY_BYTES;
    let payload_offset = (WEBVG_PACK_HEADER_BYTES + dir_bytes) as u64;
    let mut cur_offset = payload_offset;
    for (entry, payload) in entries.iter_mut().zip(&payloads) {
        entry.payload_file_offset = cur_offset;
        cur_offset += payload.len() as u64;
        let rem = (cur_offset % 4) as usize;
        if rem != 0 {
            cur_offset += (4 - rem) as u64;
        }
    }

    let mut body = Vec::with_capacity(dir_bytes + payloads.iter().map(|p| p.len() + 3).sum::<usize>());
    for &entry in &entries {
        write_dir_entry(&mut body, entry);
    }
    for (idx, payload) in payloads.iter().enumerate() {
        body.extend_from_slice(payload);
        if idx + 1 < payloads.len() {
            let pad = (4 - (payload.len() % 4)) % 4;
            body.resize(body.len() + pad, 0);
        }
    }

    let mut header = pack.header.clone();
    header.directory_offset = WEBVG_PACK_HEADER_BYTES as u64;
    header.payload_offset = payload_offset;
    header.blake3 = *blake3::hash(&body).as_bytes();

    let mut out = Vec::with_capacity(WEBVG_PACK_HEADER_BYTES + body.len());
    write_pack_header(&mut out, &header);
    out.extend_from_slice(&body);
    Ok(out)
}

fn write_pack_header(out: &mut Vec<u8>, h: &WebvgPackHeader) {
    out.extend_from_slice(&WEBVG_PACK_MAGIC);
    out.extend_from_slice(&h.version.to_le_bytes());
    out.extend_from_slice(&h.flags.to_le_bytes());
    out.extend_from_slice(&h.page_count.to_le_bytes());
    out.extend_from_slice(&h.cluster_count.to_le_bytes());
    out.extend_from_slice(&h.source_vertex_count.to_le_bytes());
    out.extend_from_slice(&h.source_index_count.to_le_bytes());
    out.extend_from_slice(&h.lod_band_count.to_le_bytes());
    out.extend_from_slice(&h.hilbert_order.to_le_bytes());
    out.extend_from_slice(&h.first_view_pages.to_le_bytes());
    for f in h.bounds {
        out.extend_from_slice(&f.to_bits().to_le_bytes());
    }
    out.extend_from_slice(&h.directory_offset.to_le_bytes());
    out.extend_from_slice(&h.payload_offset.to_le_bytes());
    out.extend_from_slice(&h.blake3);
    out.extend_from_slice(&[0u8; 24]);
}

fn write_dir_entry(out: &mut Vec<u8>, e: WebvgDirectoryEntry) {
    out.extend_from_slice(&e.page_id.to_le_bytes());
    out.extend_from_slice(&e.lod_band.to_le_bytes());
    out.extend_from_slice(&e.hilbert_rank.to_le_bytes());
    out.extend_from_slice(&e.flags.to_le_bytes());
    out.extend_from_slice(&e.payload_length.to_le_bytes());
    out.extend_from_slice(&e.decoded_bytes.to_le_bytes());
    out.extend_from_slice(&e.cluster_begin.to_le_bytes());
    out.extend_from_slice(&e.cluster_count.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // reserved
    out.extend_from_slice(&e.payload_file_offset.to_le_bytes());
}

fn read_u32_le(bytes: &[u8], off: usize) -> Option<u32> {
    let sl = bytes.get(off..off + 4)?;
    Some(u32::from_le_bytes([sl[0], sl[1], sl[2], sl[3]]))
}

fn read_u64_le(bytes: &[u8], off: usize) -> Option<u64> {
    let sl = bytes.get(off..off + 8)?;
    Some(u64::from_le_bytes([
        sl[0], sl[1], sl[2], sl[3], sl[4], sl[5], sl[6], sl[7],
    ]))
}

/// Peeks the version word of a `.vgpack` file for `regia upgrade-project`.
///
/// # Errors
///
/// Returns an error naming `webvg_pack_unsupported_version` when the file is shorter than 8 bytes
/// or lacks the `VGPK` magic.
pub fn webvg_pack_file_version(bytes: &[u8]) -> Result<u32, WebvgError> {
    if bytes.get(0..4) != Some(&WEBVG_PACK_MAGIC[..]) {
        return Err(WebvgError::PackUnsupportedVersion {
            reason: "bad VGPK magic".to_string(),
        });
    }
    let version = read_u32_le(bytes, 4).ok_or_else(|| WebvgError::PackUnsupportedVersion {
        reason: "header shorter than 8 bytes".to_string(),
    })?;
    Ok(version)
}

/// Parses and validates the 128-byte `VGPK` v1 header (spec 147 § 3.1).
///
/// # Errors
///
/// - [`WebvgError::PackNewerVersion`] when `version > 1`.
/// - [`WebvgError::PackUnsupportedVersion`] when magic, version 0, header length, flags,
///   `hilbert_order`, bounds, offsets, or reserved bytes fail v1 rules.
pub fn read_webvg_pack_header(bytes: &[u8]) -> Result<WebvgPackHeader, WebvgError> {
    let version = webvg_pack_file_version(bytes)?;
    if version == 0 {
        return Err(WebvgError::PackUnsupportedVersion {
            reason: "version 0 is unsupported".to_string(),
        });
    }
    if version > WEBVG_PACK_FORMAT_VERSION {
        return Err(WebvgError::PackNewerVersion { found: version });
    }
    if bytes.len() < WEBVG_PACK_HEADER_BYTES {
        return Err(WebvgError::PackUnsupportedVersion {
            reason: "file shorter than 128-byte VGPK header".to_string(),
        });
    }

    let flags = read_u32_le(bytes, 8).unwrap_or(0);
    let page_count = read_u32_le(bytes, 12).unwrap_or(0);
    let cluster_count = read_u32_le(bytes, 16).unwrap_or(0);
    let source_vertex_count = read_u32_le(bytes, 20).unwrap_or(0);
    let source_index_count = read_u32_le(bytes, 24).unwrap_or(0);
    let lod_band_count = read_u32_le(bytes, 28).unwrap_or(0);
    let hilbert_order = read_u32_le(bytes, 32).unwrap_or(0);
    let first_view_pages = read_u32_le(bytes, 36).unwrap_or(0);
    let bounds = [
        f32::from_bits(read_u32_le(bytes, 40).unwrap_or(0)),
        f32::from_bits(read_u32_le(bytes, 44).unwrap_or(0)),
        f32::from_bits(read_u32_le(bytes, 48).unwrap_or(0)),
        f32::from_bits(read_u32_le(bytes, 52).unwrap_or(0)),
    ];
    let directory_offset = read_u64_le(bytes, 56).unwrap_or(0);
    let payload_offset = read_u64_le(bytes, 64).unwrap_or(0);
    let mut blake3 = [0u8; 32];
    blake3.copy_from_slice(&bytes[72..104]);
    let reserved = &bytes[104..128];

    let bad = |reason: &str| {
        Err(WebvgError::PackUnsupportedVersion {
            reason: reason.to_string(),
        })
    };

    if reserved.iter().any(|&b| b != 0) {
        return bad("header reserved bytes must be zero");
    }
    if flags != WEBVG_PACK_FLAG_STREAMING_ORDER {
        return bad("header flags must equal 1");
    }
    if hilbert_order != WEBVG_PACK_HILBERT_ORDER {
        return bad("hilbert_order must equal 8");
    }
    if page_count == 0 || page_count as usize > MAX_PACK_PAGES {
        return bad("page_count out of range");
    }
    if cluster_count == 0 || cluster_count as usize > MAX_PACK_CLUSTERS {
        return bad("cluster_count out of range");
    }
    if lod_band_count == 0 {
        return bad("lod_band_count must be at least 1");
    }
    if first_view_pages == 0 || first_view_pages > page_count {
        return bad("first_view_pages must be in 1..=page_count");
    }
    if !bounds.iter().all(|v| v.is_finite()) || bounds[3] < 0.0 {
        return bad("bounding sphere is non-finite or has negative radius");
    }
    if directory_offset != WEBVG_PACK_HEADER_BYTES as u64 {
        return bad("directory_offset must equal 128");
    }
    let min_payload_offset = (WEBVG_PACK_HEADER_BYTES as u64)
        .checked_add(u64::from(page_count) * (WEBVG_PACK_DIR_ENTRY_BYTES as u64))
        .ok_or_else(|| WebvgError::PackUnsupportedVersion {
            reason: "directory size overflow".to_string(),
        })?;
    if !payload_offset.is_multiple_of(4) || payload_offset < min_payload_offset {
        return bad("payload_offset invalid or unaligned");
    }

    Ok(WebvgPackHeader {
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
        blake3,
    })
}

/// Parses and validates the directory table immediately following `header` (spec 147 § 3.2).
///
/// # Errors
///
/// Returns [`WebvgError::PackUnsupportedVersion`] on duplicate `page_id`, bad flags, non-zero
/// reserved fields, invalid streaming order, overlapping/incomplete cluster ranges, or bad
/// directory alignment. Returns [`WebvgError::PageTruncated`] if a page payload extends past EOF.
pub fn read_webvg_pack_directory(
    bytes: &[u8],
    header: &WebvgPackHeader,
) -> Result<Vec<WebvgDirectoryEntry>, WebvgError> {
    let page_count = header.page_count as usize;
    let dir_start = header.directory_offset as usize;
    let dir_len = page_count
        .checked_mul(WEBVG_PACK_DIR_ENTRY_BYTES)
        .ok_or_else(|| WebvgError::PackUnsupportedVersion {
            reason: "directory length overflow".to_string(),
        })?;
    let dir_end = dir_start
        .checked_add(dir_len)
        .ok_or_else(|| WebvgError::PackUnsupportedVersion {
            reason: "directory end overflow".to_string(),
        })?;
    let payload_offset =
        usize::try_from(header.payload_offset).map_err(|_| WebvgError::PackUnsupportedVersion {
            reason: "payload_offset exceeds usize".to_string(),
        })?;
    if bytes.len() < dir_end || bytes.len() < payload_offset {
        return Err(WebvgError::PackUnsupportedVersion {
            reason: "file truncated before directory or payload_offset".to_string(),
        });
    }
    if bytes[dir_end..payload_offset].iter().any(|&b| b != 0) {
        return Err(WebvgError::PackUnsupportedVersion {
            reason: "non-zero padding between directory and payload_offset".to_string(),
        });
    }

    let bad = |reason: &str| {
        Err(WebvgError::PackUnsupportedVersion {
            reason: reason.to_string(),
        })
    };

    let mut entries = Vec::with_capacity(page_count);
    let mut seen_ids = HashSet::with_capacity(page_count);
    let mut ranges: Vec<(u32, u32)> = Vec::with_capacity(page_count);
    let mut expected_offset = header.payload_offset;

    for i in 0..page_count {
        let off = dir_start + i * WEBVG_PACK_DIR_ENTRY_BYTES;
        let page_id = read_u32_le(bytes, off).unwrap_or(0);
        let lod_band = read_u32_le(bytes, off + 4).unwrap_or(0);
        let hilbert_rank = read_u64_le(bytes, off + 8).unwrap_or(0);
        let flags = read_u32_le(bytes, off + 16).unwrap_or(0);
        let payload_length = read_u32_le(bytes, off + 20).unwrap_or(0);
        let decoded_bytes = read_u32_le(bytes, off + 24).unwrap_or(0);
        let cluster_begin = read_u32_le(bytes, off + 28).unwrap_or(0);
        let cluster_count = read_u32_le(bytes, off + 32).unwrap_or(0);
        let reserved = read_u32_le(bytes, off + 36).unwrap_or(0);
        let payload_file_offset = read_u64_le(bytes, off + 40).unwrap_or(0);

        if !seen_ids.insert(page_id) {
            return bad("duplicate directory page_id");
        }
        if reserved != 0 {
            return bad("directory reserved word must be zero");
        }
        if (flags & !WEBVG_PAGE_FLAG_ROOT) != 0 {
            return bad("directory flags set unsupported bits");
        }
        let is_root = (flags & WEBVG_PAGE_FLAG_ROOT) != 0;
        if is_root && hilbert_rank != 0 {
            return bad("root page hilbert_rank must be 0");
        }
        if payload_length < WEBVG_PAGE_HEADER_BYTES as u32 {
            return bad("directory payload_length < 32");
        }
        if decoded_bytes < WEBVG_MIN_PAGE_DECODED_BYTES as u32 {
            return bad("directory decoded_bytes < 96");
        }
        if cluster_count == 0 {
            return bad("directory cluster_count must be >= 1");
        }
        if cluster_count > 1 && decoded_bytes as usize > WEBVG_MAX_PAGE_DECODED_BYTES {
            return bad("multi-cluster page decoded_bytes exceeds 65536");
        }
        let cluster_end =
            cluster_begin
                .checked_add(cluster_count)
                .ok_or_else(|| WebvgError::PackUnsupportedVersion {
                    reason: "directory cluster range overflow".to_string(),
                })?;
        if cluster_end > header.cluster_count {
            return bad("directory cluster range exceeds header cluster_count");
        }
        ranges.push((cluster_begin, cluster_end));

        if !payload_file_offset.is_multiple_of(4) {
            return bad("directory payload_file_offset is not 4-byte aligned");
        }
        if payload_file_offset != expected_offset {
            return bad("pages are not stored contiguously in directory order");
        }
        let payload_end =
            payload_file_offset
                .checked_add(u64::from(payload_length))
                .ok_or(WebvgError::PageTruncated {
                    reason: "page payload end overflow",
                })?;
        if payload_end > bytes.len() as u64 {
            return Err(WebvgError::PageTruncated {
                reason: "file truncated inside page payload",
            });
        }
        if i + 1 < page_count {
            let rem = (payload_end % 4) as usize;
            let pad = if rem == 0 { 0 } else { 4 - rem };
            let next_off = payload_end + pad as u64;
            if next_off > bytes.len() as u64 {
                return Err(WebvgError::PageTruncated {
                    reason: "file truncated inside inter-page alignment padding",
                });
            }
            if bytes[payload_end as usize..next_off as usize]
                .iter()
                .any(|&b| b != 0)
            {
                return bad("non-zero padding byte between page payloads");
            }
            expected_offset = next_off;
        } else {
            expected_offset = payload_end;
        }

        entries.push(WebvgDirectoryEntry {
            page_id,
            lod_band,
            hilbert_rank,
            flags,
            payload_length,
            decoded_bytes,
            cluster_begin,
            cluster_count,
            payload_file_offset,
        });
    }

    if expected_offset != bytes.len() as u64 {
        return bad("trailing bytes past final page payload");
    }

    // Verify cluster ranges partition 0..header.cluster_count without overlap or gap.
    ranges.sort_unstable();
    let mut covered = 0u32;
    for (begin, end) in ranges {
        if begin != covered {
            return bad("directory cluster ranges do not cover 0..cluster_count without overlap");
        }
        covered = end;
    }
    if covered != header.cluster_count {
        return bad("directory cluster ranges do not reach header cluster_count");
    }

    // Verify streaming order and that all root pages lie inside first_view_pages.
    if !entries.is_sorted_by_key(WebvgDirectoryEntry::sort_key) {
        return bad("directory entries are not in streaming order");
    }
    let root_count = entries.iter().filter(|e| e.is_root()).count() as u32;
    if root_count > header.first_view_pages {
        return bad("first_view_pages does not cover all root pages");
    }

    Ok(entries)
}

/// Decodes one `VGPG` page payload slice (`payload_length` bytes) into its clusters and attributes.
///
/// Pure function usable directly by wasm decode workers on HTTP Range slices without reading the
/// full pack file.
///
/// # Errors
///
/// Returns [`WebvgError::PageTruncated`] on short payloads and [`WebvgError::PageSymbol`] on bad
/// `VGPG`/`VMZ8` magic, invalid flags, Edgebreaker symbols outside `0..=5`, rANS corruption, or
/// unconsumed trailing bytes.
pub fn decode_webvg_page(payload: &[u8]) -> Result<DecodedWebvgPage, WebvgError> {
    if payload.len() < WEBVG_PAGE_HEADER_BYTES {
        return Err(WebvgError::PageTruncated {
            reason: "VGPG page payload shorter than 32 bytes",
        });
    }
    if payload.get(0..4) != Some(&WEBVG_PAGE_MAGIC[..]) {
        return Err(WebvgError::PageSymbol {
            reason: "bad VGPG page magic",
        });
    }
    let version = read_u32_le(payload, 4).unwrap_or(0);
    let flags = read_u32_le(payload, 8).unwrap_or(0);
    let cluster_count = read_u32_le(payload, 12).unwrap_or(0);
    let triangle_count = read_u32_le(payload, 16).unwrap_or(0);
    let decoded_bytes = read_u32_le(payload, 20).unwrap_or(0);
    let codec_bytes = read_u32_le(payload, 24).unwrap_or(0);
    let reserved = read_u32_le(payload, 28).unwrap_or(0);

    if version != WEBVG_PACK_FORMAT_VERSION {
        return Err(WebvgError::PageSymbol {
            reason: "unsupported VGPG page version",
        });
    }
    if (flags & !WEBVG_PAGE_FLAG_ROOT) != 0 || reserved != 0 {
        return Err(WebvgError::PageSymbol {
            reason: "invalid VGPG page flags or non-zero reserved word",
        });
    }
    if cluster_count == 0 || decoded_bytes < WEBVG_MIN_PAGE_DECODED_BYTES as u32 {
        return Err(WebvgError::PageSymbol {
            reason: "invalid VGPG cluster_count or decoded_bytes",
        });
    }
    if cluster_count > 1 && decoded_bytes as usize > WEBVG_MAX_PAGE_DECODED_BYTES {
        return Err(WebvgError::PageSymbol {
            reason: "VGPG multi-cluster page decoded_bytes exceeds 65536",
        });
    }

    let codec_end =
        WEBVG_PAGE_HEADER_BYTES
            .checked_add(codec_bytes as usize)
            .ok_or(WebvgError::PageTruncated {
                reason: "VGPG codec_bytes overflow",
            })?;
    if codec_end > payload.len() {
        return Err(WebvgError::PageTruncated {
            reason: "VGPG payload truncated inside codec blob",
        });
    }
    if codec_end != payload.len() {
        return Err(WebvgError::PageSymbol {
            reason: "trailing bytes past VGPG codec_bytes",
        });
    }

    let blob = &payload[WEBVG_PAGE_HEADER_BYTES..codec_end];
    if blob.len() < 40 {
        return Err(WebvgError::PageTruncated {
            reason: "VMZ8 codec blob shorter than 40-byte header",
        });
    }
    let magic = read_u32_le(blob, 0).unwrap_or(0);
    if magic != VMZ8_MAGIC {
        return Err(WebvgError::PageSymbol {
            reason: "bad VMZ8 codec magic",
        });
    }
    let vmz_decoded_bytes = read_u32_le(blob, 4).unwrap_or(0);
    let vmz_cluster_count = read_u32_le(blob, 8).unwrap_or(0);
    let vmz_flags = read_u32_le(blob, 12).unwrap_or(0);
    if vmz_cluster_count != cluster_count {
        return Err(WebvgError::PageSymbol {
            reason: "VMZ8 cluster_count disagrees with VGPG header",
        });
    }
    let allowed = VMZ8_FLAG_HAS_UVS | VMZ8_FLAG_POS15 | VMZ8_FLAG_BITPACKED | VMZ8_FLAG_RANS_REGIA;
    if (vmz_flags & !allowed) != 0 || (vmz_flags & VMZ8_FLAG_RANS_REGIA) == 0 {
        return Err(WebvgError::PageSymbol {
            reason: "unsupported VMZ8 flags in VGPG blob",
        });
    }

    let aabb_min = [
        f32::from_bits(read_u32_le(blob, 16).unwrap_or(0)),
        f32::from_bits(read_u32_le(blob, 20).unwrap_or(0)),
        f32::from_bits(read_u32_le(blob, 24).unwrap_or(0)),
    ];
    let aabb_extent = [
        f32::from_bits(read_u32_le(blob, 28).unwrap_or(0)),
        f32::from_bits(read_u32_le(blob, 32).unwrap_or(0)),
        f32::from_bits(read_u32_le(blob, 36).unwrap_or(0)),
    ];
    if !aabb_min.iter().all(|v| v.is_finite()) || !aabb_extent.iter().all(|v| v.is_finite() && *v > 0.0) {
        return Err(WebvgError::PageSymbol {
            reason: "non-finite quantization bounds in VMZ8 blob",
        });
    }

    let mut pos = 40usize;
    let take_section = |pos: &mut usize, what: &'static str| -> Result<&[u8], WebvgError> {
        let len = read_u32_le(blob, *pos).ok_or(WebvgError::PageTruncated { reason: what })? as usize;
        *pos += 4;
        let end = pos
            .checked_add(len)
            .ok_or(WebvgError::PageTruncated { reason: what })?;
        let sl = blob
            .get(*pos..end)
            .ok_or(WebvgError::PageTruncated { reason: what })?;
        *pos = end;
        Ok(sl)
    };

    let cb_bytes = take_section(&mut pos, "truncated VMZ8 rANS codebook")?;
    let vgs_bytes = take_section(&mut pos, "truncated VMZ8 VGS stream")?;
    let meta_bytes = take_section(&mut pos, "truncated VMZ8 cluster metadata")?;
    if pos != blob.len() {
        return Err(WebvgError::PageSymbol {
            reason: "trailing unconsumed bytes in VMZ8 codec blob",
        });
    }

    let luts = VgsCodebook::parse_luts(cb_bytes)?;
    let owned_chunks = decode_vgs_page_streams(vgs_bytes, &luts)?;
    let chunk_refs: [&[u8]; 20] = std::array::from_fn(|i| owned_chunks[i].as_slice());

    let vmz = decode_vmz8_from_chunks(
        &chunk_refs,
        cluster_count as usize,
        vmz_decoded_bytes,
        vmz_flags & !VMZ8_FLAG_RANS_REGIA,
        aabb_min,
        aabb_extent,
    )?;

    let (meshlets, vertices) = decode_page_metadata(meta_bytes, &vmz)?;

    let actual_tris: u32 = meshlets.iter().map(|m| m.triangle_count).sum();
    if actual_tris != triangle_count {
        return Err(WebvgError::PageSymbol {
            reason: "decoded triangle count disagrees with VGPG header",
        });
    }
    let is_root = (flags & WEBVG_PAGE_FLAG_ROOT) != 0;
    if is_root && meshlets.iter().any(|m| m.parent_error < ROOT_ERROR) {
        return Err(WebvgError::PageSymbol {
            reason: "root page contains non-root cluster",
        });
    }

    let has_uvs = (vmz_flags & VMZ8_FLAG_HAS_UVS) != 0;
    let pos_bits = if (vmz_flags & VMZ8_FLAG_POS15) != 0 {
        15
    } else {
        14
    };
    let quant_grid = QuantGrid::from_min_extent(aabb_min, aabb_extent, pos_bits);

    let total_v = vertices.len();
    let mut triangles = Vec::with_capacity(actual_tris as usize);
    let mut grid_positions = Vec::with_capacity(total_v);
    let mut positions = Vec::with_capacity(total_v);
    let mut oct_normals = Vec::with_capacity(total_v);
    let mut cavity = if has_uvs {
        None
    } else {
        Some(Vec::with_capacity(total_v))
    };
    let mut uvs = if has_uvs {
        Some(Vec::with_capacity(total_v))
    } else {
        None
    };

    for cl in &vmz.clusters {
        grid_positions.extend_from_slice(&cl.grid_pos);
        positions.extend_from_slice(&cl.positions);
        oct_normals.extend_from_slice(&cl.oct_normals);
        if let Some(ref mut cav_out) = cavity {
            cav_out.extend_from_slice(&cl.cavity);
        }
        if let Some(ref mut uv_out) = uvs {
            uv_out.extend_from_slice(&cl.uvs);
        }
        for &[a, b, c] in &cl.triangles {
            triangles.push(u32::from(a) | (u32::from(b) << 8) | (u32::from(c) << 16));
        }
    }

    Ok(DecodedWebvgPage {
        header: WebvgPageHeader {
            version,
            flags,
            cluster_count,
            triangle_count,
            decoded_bytes,
            codec_bytes,
        },
        quant_grid,
        has_uvs,
        meshlets,
        vertices,
        triangles,
        grid_positions,
        positions,
        oct_normals,
        cavity,
        uvs,
        gpu_bitpack: vmz.gpu_payload,
    })
}

/// Parses, validates, and decodes a complete `VGPK` v1 `.vgpack` file.
///
/// Validation order ensures exact spec 147 § 3.1 error classification:
/// 1. Header magic, version (`0` -> `webvg_pack_unsupported_version`, `> 1` -> `webvg_pack_newer_version`),
///    and v1 header invariants.
/// 2. Directory invariants and payload bounds (`webvg_page_truncated` when truncated inside a payload).
/// 3. Per-page codec decoding (`webvg_page_symbol` / `webvg_page_truncated` on corrupted page streams).
/// 4. Whole-body BLAKE3-256 checksum (`webvg_pack_hash` when the only fault is the BLAKE3).
///
/// # Errors
///
/// Any [`WebvgError`] matching spec 147 §§ 3.1, 3.3, and 5.3.
pub fn decode_webvg_pack(bytes: &[u8]) -> Result<DecodedWebvgPack, WebvgError> {
    let header = read_webvg_pack_header(bytes)?;
    let directory = read_webvg_pack_directory(bytes, &header)?;

    let mut pages = Vec::with_capacity(directory.len());
    for entry in &directory {
        let start = entry.payload_file_offset as usize;
        let end = start + entry.payload_length as usize;
        let page = decode_webvg_page(&bytes[start..end])?;

        if page.header.flags != entry.flags {
            return Err(WebvgError::PageSymbol {
                reason: "VGPG flags do not match directory entry",
            });
        }
        if page.header.cluster_count != entry.cluster_count {
            return Err(WebvgError::PageSymbol {
                reason: "VGPG cluster_count does not match directory entry",
            });
        }
        if page.header.decoded_bytes != entry.decoded_bytes {
            return Err(WebvgError::PageSymbol {
                reason: "VGPG decoded_bytes does not match directory entry",
            });
        }
        let max_level = page.meshlets.iter().map(|m| m.level).max().unwrap_or(0);
        if max_level != entry.lod_band {
            return Err(WebvgError::PageSymbol {
                reason: "page max Meshlet.level does not match directory lod_band",
            });
        }
        if page.meshlets.iter().any(|m| m.level != entry.lod_band) {
            return Err(WebvgError::PageSymbol {
                reason: "page mixes clusters from multiple lod_bands",
            });
        }
        if page.vertices.iter().any(|&v| v >= header.source_vertex_count) {
            return Err(WebvgError::PageSymbol {
                reason: "page source vertex index exceeds source_vertex_count",
            });
        }
        pages.push(page);
    }

    let computed = *blake3::hash(&bytes[WEBVG_PACK_HEADER_BYTES..]).as_bytes();
    if computed != header.blake3 {
        return Err(WebvgError::PackHashMismatch);
    }

    Ok(DecodedWebvgPack {
        header,
        directory,
        pages,
    })
}

/// Canonical small v1 `.vgpack` fixture used by the fuzz-target registry and format corpus.
#[must_use]
pub fn canonical_webvg_pack_fixture() -> Vec<u8> {
    let positions = [
        [0.0f32, 0.0, 0.0],
        [1.0, 0.0, 0.0],
        [1.0, 0.0, 1.0],
        [0.0, 0.0, 1.0],
    ];
    let indices = [0u32, 1, 2, 0, 2, 3];
    let mesh = MeshletMesh::single_level(&positions, &indices);
    encode_webvg_pack(&mesh, &positions, WebvgPackAttributes::default()).unwrap_or_else(|_| Vec::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::visbuffer::webvg_codec::{decode_edgebreaker, decode_vmz8_raw_page};

    fn bumpy_grid(n: u32) -> (Vec<[f32; 3]>, Vec<u32>) {
        let mut p = Vec::new();
        for z in 0..=n {
            for x in 0..=n {
                let (fx, fz) = (x as f32 * 0.1, z as f32 * 0.1);
                p.push([
                    fx,
                    0.3 * (fx * 0.7).sin() * (fz * 0.5).cos() + 0.05 * (fx * 3.1 + fz * 2.3).sin(),
                    fz,
                ]);
            }
        }
        let mut i = Vec::new();
        for z in 0..n {
            for x in 0..n {
                let a = z * (n + 1) + x;
                i.extend_from_slice(&[a, a + n + 1, a + 1, a + 1, a + n + 1, a + n + 2]);
            }
        }
        (p, i)
    }

    /// Canonicalizes a triangle by rotating its smallest vertex index to slot 0 (preserving winding).
    fn canon_tri(t: [u32; 3]) -> [u32; 3] {
        let [a, b, c] = t;
        if b < a && b <= c {
            [b, c, a]
        } else if c < a && c < b {
            [c, a, b]
        } else {
            [a, b, c]
        }
    }

    fn verify_round_trip(
        label: &str,
        positions: &[[f32; 3]],
        indices: &[u32],
        fmlt: &MeshletMesh,
        attrs: WebvgPackAttributes<'_>,
    ) -> Vec<u8> {
        let pack_bytes = encode_webvg_pack(fmlt, positions, attrs).expect("encode vgpack");
        let decoded = decode_webvg_pack(&pack_bytes).expect("decode vgpack");

        // Re-encoding a decoded pack must be byte-for-byte idempotent.
        let reencoded = encode_decoded_webvg_pack(&decoded).expect("reencode decoded pack");
        assert_eq!(reencoded, pack_bytes, "{label}: re-encode not byte-identical");

        let (aabb_min, aabb_max) = compute_aabb(positions);
        let grid = QuantGrid::from_aabb(aabb_min, aabb_max, 15);

        // Verify dequantized positions match QuantGrid::snap bit-for-bit (`to_bits`).
        for page in &decoded.pages {
            assert_eq!(page.positions.len(), page.vertices.len());
            for (&gv, &pos) in page.vertices.iter().zip(&page.positions) {
                let expected = grid.snap(positions[gv as usize]);
                assert_eq!(
                    pos.map(f32::to_bits),
                    expected.map(f32::to_bits),
                    "{label}: dequantized position bit mismatch for vertex {gv}"
                );
            }
        }

        // Reconstruct MeshletMesh and compare every Meshlet record and triangle against .fmlt.
        let rebuilt = decoded.to_meshlet_mesh().expect("to_meshlet_mesh");
        rebuilt.validate().expect("rebuilt valid");
        assert_eq!(rebuilt.source_vertex_count, fmlt.source_vertex_count);
        assert_eq!(rebuilt.source_index_count, fmlt.source_index_count);
        assert_eq!(rebuilt.bounds.map(f32::to_bits), fmlt.bounds.map(f32::to_bits));
        assert_eq!(rebuilt.meshlets.len(), fmlt.meshlets.len());
        assert_eq!(rebuilt.base_triangle_count(), indices.len() / 3);

        // Build per-cluster signature tuples (exact Meshlet metadata + sorted canonical triangles)
        // so we assert a 1-to-1 bijection regardless of streaming page ordering.
        let sigs = |m: &MeshletMesh| {
            let mut out: Vec<_> = (0..m.meshlets.len())
                .map(|ci| {
                    let rec = m.meshlets[ci];
                    assert!(
                        rec.parent_error >= rec.lod_error,
                        "{label}: parent_error < lod_error"
                    );
                    let mut tris: Vec<[u32; 3]> = m.cluster_indices(ci).into_iter().map(canon_tri).collect();
                    tris.sort_unstable();
                    (
                        rec.level,
                        rec.bounds.map(f32::to_bits),
                        rec.cone.map(f32::to_bits),
                        rec.lod.map(f32::to_bits),
                        rec.parent.map(f32::to_bits),
                        rec.lod_error.to_bits(),
                        rec.parent_error.to_bits(),
                        rec.vertex_count,
                        rec.triangle_count,
                        tris,
                    )
                })
                .collect();
            out.sort_unstable();
            out
        };
        assert_eq!(
            sigs(&rebuilt),
            sigs(fmlt),
            "{label}: clusters or triangles differ from .fmlt"
        );

        // Verify level-0 triangles equal the source mesh triangles exactly.
        let mut src_tris: Vec<[u32; 3]> = indices
            .as_chunks::<3>()
            .0
            .iter()
            .copied()
            .map(canon_tri)
            .collect();
        src_tris.sort_unstable();
        let mut dec_l0: Vec<[u32; 3]> = (0..rebuilt.meshlets.len())
            .filter(|&ci| rebuilt.meshlets[ci].level == 0)
            .flat_map(|ci| rebuilt.cluster_indices(ci))
            .map(canon_tri)
            .collect();
        dec_l0.sort_unstable();
        assert_eq!(dec_l0, src_tris, "{label}: level-0 triangles differ from source");

        pack_bytes
    }

    #[test]
    fn c1_triangle_quad_and_bumpy_grid_round_trip_bit_exact() {
        // 1. Single triangle.
        let tri_pos = [[0.0f32, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]];
        let tri_idx = [0u32, 1, 2];
        let tri_fmlt = regia_asset_pipeline::build_meshlet_mesh(
            &tri_pos,
            &tri_idx,
            &regia_asset_pipeline::MeshletSettings::default(),
        )
        .expect("cook triangle");
        // The cooker links its own copy of this crate (a dev-dependency): cross by the format.
        let tri_fmlt = MeshletMesh::from_bytes(&tri_fmlt.to_bytes()).expect("round trip");
        verify_round_trip(
            "triangle",
            &tri_pos,
            &tri_idx,
            &tri_fmlt,
            WebvgPackAttributes::default(),
        );

        // 2. Two-triangle quad (with UVs and normals to exercise both UV and NoUV VMZ8 paths).
        let quad_pos = [
            [0.0f32, 0.0, 0.0],
            [2.0, 0.0, 0.0],
            [2.0, 0.0, 2.0],
            [0.0, 0.0, 2.0],
        ];
        let quad_nor = [[0.0f32, 1.0, 0.0]; 4];
        let quad_uv = [[0.0f32, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]];
        let quad_idx = [0u32, 1, 2, 0, 2, 3];
        let quad_fmlt = regia_asset_pipeline::build_meshlet_mesh(
            &quad_pos,
            &quad_idx,
            &regia_asset_pipeline::MeshletSettings::default(),
        )
        .expect("cook quad");
        // The cooker links its own copy of this crate (a dev-dependency): cross by the format.
        let quad_fmlt = MeshletMesh::from_bytes(&quad_fmlt.to_bytes()).expect("round trip");
        verify_round_trip(
            "quad_nouv",
            &quad_pos,
            &quad_idx,
            &quad_fmlt,
            WebvgPackAttributes::default(),
        );
        verify_round_trip(
            "quad_uv",
            &quad_pos,
            &quad_idx,
            &quad_fmlt,
            WebvgPackAttributes {
                normals: Some(&quad_nor),
                uvs: Some(&quad_uv),
                cavity: None,
            },
        );

        // 3. Cooker's bumpy grid (64x64 and 160x160 multi-level DAGs).
        for grid_n in [64u32, 160u32] {
            let (grid_pos, grid_idx) = bumpy_grid(grid_n);
            let grid_fmlt = regia_asset_pipeline::build_meshlet_mesh(
                &grid_pos,
                &grid_idx,
                &regia_asset_pipeline::MeshletSettings::default(),
            )
            .expect("cook bumpy grid");
            // The cooker links its own copy of this crate (a dev-dependency): cross by the format.
            let grid_fmlt = MeshletMesh::from_bytes(&grid_fmlt.to_bytes()).expect("round trip");
            let fmlt_bytes = grid_fmlt.to_bytes();
            let pack_bytes = verify_round_trip(
                &format!("bumpy_grid_{grid_n}"),
                &grid_pos,
                &grid_idx,
                &grid_fmlt,
                WebvgPackAttributes::default(),
            );
            eprintln!(
                "C1 bumpy_grid({grid_n}): clusters={}, pages={}, .fmlt={} bytes, .vgpack={} bytes, ratio={:.2}x",
                grid_fmlt.meshlets.len(),
                read_webvg_pack_header(&pack_bytes).expect("hdr").page_count,
                fmlt_bytes.len(),
                pack_bytes.len(),
                fmlt_bytes.len() as f64 / pack_bytes.len() as f64
            );
            assert!(
                pack_bytes.len() < fmlt_bytes.len(),
                "vgpack ({}) should compress smaller than .fmlt ({})",
                pack_bytes.len(),
                fmlt_bytes.len()
            );
        }
    }

    #[test]
    fn c2_reference_vmz8_capture_decodes_bit_exact() {
        let blob = include_bytes!("../../tests/fixtures/webvg/ref_vmz8_page.bin");
        let expected_gpu = include_bytes!("../../tests/fixtures/webvg/ref_vmz8_decoded_gpu.bin");
        let meta_text = include_str!("../../tests/fixtures/webvg/ref_vmz8_expected.json");
        let meta: serde_json::Value = serde_json::from_str(meta_text).expect("parse capture metadata");

        let min_bits = meta["aabb_min_bits"].as_array().expect("aabb_min_bits");
        let ext_bits = meta["aabb_extent_bits"].as_array().expect("aabb_extent_bits");
        let aabb_min = [
            f32::from_bits(min_bits[0].as_u64().expect("min0") as u32),
            f32::from_bits(min_bits[1].as_u64().expect("min1") as u32),
            f32::from_bits(min_bits[2].as_u64().expect("min2") as u32),
        ];
        let aabb_extent = [
            f32::from_bits(ext_bits[0].as_u64().expect("ext0") as u32),
            f32::from_bits(ext_bits[1].as_u64().expect("ext1") as u32),
            f32::from_bits(ext_bits[2].as_u64().expect("ext2") as u32),
        ];

        let decoded = decode_vmz8_raw_page(blob, aabb_min, aabb_extent).expect("decode ref VMZ8 blob");

        // 1. Exact byte-for-byte match against reference `decodeVmz8SinglePage` GPU payload!
        assert_eq!(
            decoded.gpu_payload.as_slice(),
            expected_gpu.as_slice(),
            "decoded GPU payload differs from reference meshlet-decoder.ts output"
        );

        // 2. Exact match of every cluster's indices and dequantized positions (`f32::to_bits`).
        let exp_clusters = meta["clusters"].as_array().expect("clusters");
        assert_eq!(decoded.clusters.len(), exp_clusters.len());
        let is_pos15 = (decoded.vmz_flags & VMZ8_FLAG_POS15) != 0;
        let grid = QuantGrid::from_min_extent(aabb_min, aabb_extent, if is_pos15 { 15 } else { 14 });
        for (ci, (got, exp)) in decoded.clusters.iter().zip(exp_clusters).enumerate() {
            let exp_gp = exp["gridPos"].as_array().expect("gridPos");
            let exp_tris = exp["rotTris"].as_array().expect("rotTris");
            assert_eq!(got.grid_pos.len(), exp_gp.len(), "cluster {ci} vertex count");
            assert_eq!(got.rot_triangles.len(), exp_tris.len(), "cluster {ci} tri count");
            for (vi, (gp, egp)) in got.grid_pos.iter().zip(exp_gp).enumerate() {
                let want_gp = [
                    egp[0].as_u64().expect("gx") as u32,
                    egp[1].as_u64().expect("gy") as u32,
                    egp[2].as_u64().expect("gz") as u32,
                ];
                assert_eq!(*gp, want_gp, "cluster {ci} vert {vi} grid_pos");
                let want_pos = grid.dequantize(want_gp);
                assert_eq!(
                    got.positions[vi].map(f32::to_bits),
                    want_pos.map(f32::to_bits),
                    "cluster {ci} vert {vi} dequantized position bits"
                );
            }
            for (ti, (tri, etri)) in got.rot_triangles.iter().zip(exp_tris).enumerate() {
                let want_tri = [
                    etri[0].as_u64().expect("v0") as u8,
                    etri[1].as_u64().expect("v1") as u8,
                    etri[2].as_u64().expect("v2") as u8,
                ];
                assert_eq!(*tri, want_tri, "cluster {ci} tri {ti} indices");
            }
        }
    }

    #[test]
    fn c3_corrupt_payload_truncation_bad_versions_and_bad_hash_return_exact_codes() {
        let good = canonical_webvg_pack_fixture();
        let hdr = read_webvg_pack_header(&good).expect("header");
        let dir = read_webvg_pack_directory(&good, &hdr).expect("dir");
        let p_off = dir[0].payload_file_offset as usize;
        let p_len = dir[0].payload_length as usize;

        // 1. Flip one payload byte (inside the VMZ8 magic / codec stream).
        let mut flipped = good.clone();
        flipped[p_off + WEBVG_PAGE_HEADER_BYTES] ^= 0x01;
        let err_flip = decode_webvg_pack(&flipped).expect_err("flipped payload byte");
        assert!(
            matches!(err_flip.code(), "webvg_page_symbol" | "webvg_page_truncated"),
            "unexpected code for flipped payload byte: {}",
            err_flip.code()
        );
        // Also flip an Edgebreaker symbol > 5 directly in `decode_edgebreaker`.
        let mut eb_pos = 0;
        let mut ex_pos = 0;
        let bad_sym =
            decode_edgebreaker(&[6], &mut eb_pos, &[], &mut ex_pos, 4, 2).expect_err("symbol 6 refused");
        assert_eq!(bad_sym.code(), "webvg_page_symbol");

        // 2. Truncate the file inside a payload.
        let truncated = &good[..p_off + p_len - 5];
        let err_trunc = decode_webvg_pack(truncated).expect_err("truncated payload");
        assert_eq!(err_trunc.code(), "webvg_page_truncated");

        // 3. Version 0 -> webvg_pack_unsupported_version.
        let mut v0 = good.clone();
        v0[4..8].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(
            decode_webvg_pack(&v0).expect_err("v0").code(),
            "webvg_pack_unsupported_version"
        );

        // 4. Version 2 -> webvg_pack_newer_version (and mentions version 2).
        let mut v2 = good.clone();
        v2[4..8].copy_from_slice(&2u32.to_le_bytes());
        let err_v2 = decode_webvg_pack(&v2).expect_err("v2");
        assert_eq!(err_v2.code(), "webvg_pack_newer_version");
        assert!(
            err_v2.to_string().contains('2'),
            "error must name version 2: {err_v2}"
        );

        // 5. Corrupt BLAKE3 only -> webvg_pack_hash.
        let mut bad_hash = good.clone();
        bad_hash[72] ^= 0xff;
        assert_eq!(
            decode_webvg_pack(&bad_hash).expect_err("bad hash").code(),
            "webvg_pack_hash"
        );
    }

    #[test]
    fn c6_page_splitting_at_65536_and_single_oversized_cluster() {
        // Two clusters whose combined decoded size passes 65536 must split into 2 pages.
        let split =
            partition_band_clusters_into_pages(&[(0, 40_000), (1, 40_000)], WEBVG_MAX_PAGE_DECODED_BYTES);
        assert_eq!(split, vec![vec![0], vec![1]]);

        // A single oversized cluster (> 65536) becomes its own 1-cluster page and never shares.
        let single_big = partition_band_clusters_into_pages(&[(0, 70_000)], WEBVG_MAX_PAGE_DECODED_BYTES);
        assert_eq!(single_big, vec![vec![0]]);

        let big_plus_small =
            partition_band_clusters_into_pages(&[(0, 70_000), (1, 1_000)], WEBVG_MAX_PAGE_DECODED_BYTES);
        assert_eq!(big_plus_small, vec![vec![0], vec![1]]);

        // End-to-end: encode a multi-cluster mesh with a tight limit so two clusters split,
        // and verify single-cluster oversized page stays one page.
        let (pos, idx) = bumpy_grid(12);
        let mesh = MeshletMesh::single_level(&pos, &idx);
        assert!(mesh.meshlets.len() >= 2, "need at least 2 clusters");
        let one_size = cluster_decoded_bytes(mesh.meshlets[0].vertex_count, mesh.meshlets[0].triangle_count);

        // Two clusters whose combined size passes max_page_decoded_bytes split into separate pages.
        let split_pack = encode_webvg_pack_with_options(
            &mesh,
            &pos,
            WebvgPackAttributes::default(),
            WebvgEncodeOptions {
                pos_bits: 15,
                max_page_decoded_bytes: one_size + 1,
            },
        )
        .expect("encode split");
        let dec_split = decode_webvg_pack(&split_pack).expect("decode split");
        assert!(
            dec_split.directory.len() >= 2,
            "expected split into >= 2 pages, got {}",
            dec_split.directory.len()
        );
        for d in &dec_split.directory {
            assert_eq!(d.cluster_count, 1);
        }

        // Single cluster larger than the threshold stays one page.
        let tri_pos = [[0.0f32, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]];
        let tri_idx = [0u32, 1, 2];
        let tri_mesh = MeshletMesh::single_level(&tri_pos, &tri_idx);
        let single_pack = encode_webvg_pack_with_options(
            &tri_mesh,
            &tri_pos,
            WebvgPackAttributes::default(),
            WebvgEncodeOptions {
                pos_bits: 15,
                max_page_decoded_bytes: 96, // smaller than cluster_decoded_bytes(3, 1) = 160
            },
        )
        .expect("encode single oversized");
        let dec_single = decode_webvg_pack(&single_pack).expect("decode single oversized");
        assert_eq!(dec_single.directory.len(), 1);
        assert_eq!(dec_single.directory[0].cluster_count, 1);

        // Decoder rejects a hand-tampered multi-cluster page whose decoded_bytes > 65536.
        let mut big_multi = encode_webvg_pack(&mesh, &pos, WebvgPackAttributes::default()).expect("encode");
        let hdr = read_webvg_pack_header(&big_multi).expect("hdr");
        let dir = read_webvg_pack_directory(&big_multi, &hdr).expect("dir");
        if dir[0].cluster_count > 1 {
            big_multi[128 + 24..128 + 28].copy_from_slice(&65_537u32.to_le_bytes());
            assert_eq!(
                decode_webvg_pack(&big_multi)
                    .expect_err("multi-cluster > 65536")
                    .code(),
                "webvg_pack_unsupported_version"
            );
        }
    }

    #[test]
    fn c7_header_reserved_hilbert_order_unique_page_ids_and_cluster_ranges() {
        let (pos, idx) = bumpy_grid(12);
        let mesh = MeshletMesh::single_level(&pos, &idx);
        let one_size = cluster_decoded_bytes(mesh.meshlets[0].vertex_count, mesh.meshlets[0].triangle_count);
        let two_page_pack = encode_webvg_pack_with_options(
            &mesh,
            &pos,
            WebvgPackAttributes::default(),
            WebvgEncodeOptions {
                pos_bits: 15,
                max_page_decoded_bytes: one_size + 1,
            },
        )
        .expect("encode multi-page");
        let hdr = read_webvg_pack_header(&two_page_pack).expect("hdr");
        let dir = read_webvg_pack_directory(&two_page_pack, &hdr).expect("dir");
        assert!(dir.len() >= 2);

        // 1. Header reserved byte non-zero -> webvg_pack_unsupported_version.
        let mut bad_res = two_page_pack.clone();
        bad_res[104] = 1;
        assert_eq!(
            decode_webvg_pack(&bad_res).expect_err("reserved").code(),
            "webvg_pack_unsupported_version"
        );

        // 2. hilbert_order != 8 -> webvg_pack_unsupported_version.
        let mut bad_hilb = two_page_pack.clone();
        bad_hilb[32..36].copy_from_slice(&7u32.to_le_bytes());
        assert_eq!(
            decode_webvg_pack(&bad_hilb).expect_err("hilbert_order").code(),
            "webvg_pack_unsupported_version"
        );

        // 3. Duplicate page_id -> webvg_pack_unsupported_version.
        let mut dup_id = two_page_pack.clone();
        let first_id = dir[0].page_id;
        dup_id[128 + WEBVG_PACK_DIR_ENTRY_BYTES..128 + WEBVG_PACK_DIR_ENTRY_BYTES + 4]
            .copy_from_slice(&first_id.to_le_bytes());
        assert_eq!(
            decode_webvg_pack(&dup_id).expect_err("duplicate page_id").code(),
            "webvg_pack_unsupported_version"
        );

        // 4. Overlapping cluster ranges -> webvg_pack_unsupported_version.
        let mut overlap = two_page_pack.clone();
        overlap[128 + WEBVG_PACK_DIR_ENTRY_BYTES + 28..128 + WEBVG_PACK_DIR_ENTRY_BYTES + 32]
            .copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(
            decode_webvg_pack(&overlap)
                .expect_err("overlapping ranges")
                .code(),
            "webvg_pack_unsupported_version"
        );

        // 5. Gap in cluster ranges -> webvg_pack_unsupported_version.
        let mut gap = two_page_pack.clone();
        gap[128 + 28..128 + 32].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(
            decode_webvg_pack(&gap).expect_err("cluster gap").code(),
            "webvg_pack_unsupported_version"
        );
    }

    #[test]
    fn cook_and_stream_agree_at_hilbert_cell_boundaries() {
        use crate::visbuffer::webvg_stream as stream;

        let bounds = stream::WebvgBoundsAabb::new([-1.0; 3], [1.0; 3]);
        let (origin, side) = bounds.cube_origin_and_side();
        let point = [-f32::EPSILON / 8.0, 0.0, 1.0];
        let cell = stream::hilbert_cell(point, bounds, WEBVG_PACK_HILBERT_ORDER).expect("valid grid");
        assert_eq!(cell, [127, 128, 255]);
        assert_eq!(hilbert_cell(point, origin, side), cell);
        assert!(hilbert3d(256, 0, 0, WEBVG_PACK_HILBERT_ORDER).is_err());
        assert!(stream::hilbert3d(256, 0, 0, WEBVG_PACK_HILBERT_ORDER).is_err());
    }

    #[test]
    fn hilbert3d_matches_spec_tables() {
        let expected_1 = [
            ((0, 0, 0), 0),
            ((0, 0, 1), 1),
            ((0, 1, 1), 2),
            ((0, 1, 0), 3),
            ((1, 1, 0), 4),
            ((1, 1, 1), 5),
            ((1, 0, 1), 6),
            ((1, 0, 0), 7),
        ];
        for ((x, y, z), rank) in expected_1 {
            assert_eq!(hilbert3d(x, y, z, 1).expect("bits=1"), rank);
        }
        assert_eq!(hilbert3d(0, 0, 0, 2).expect("bits=2"), 0);
        assert_eq!(hilbert3d(0, 0, 0, 8).expect("bits=8"), 0);
        assert_eq!(hilbert3d(1, 0, 0, 2).expect("1,0,0,2"), 3);
        assert!(hilbert3d(0, 0, 0, 0).is_err());
    }
}
