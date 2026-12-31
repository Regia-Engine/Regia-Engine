// SPDX-License-Identifier: MPL-2.0
//! The decoded form of one `VGPG` page as it sits in the page arena, and the decoder that
//! produces it (spec 147 §§ 3.2, 4.2).
//!
//! A decoded page is `decoded_bytes` long, the sum of `96 + 20 * vertices + 4 * triangles` over
//! its clusters, as little-endian `u32` words in four runs:
//!
//! | Run | Words | Content |
//! |-----|-------|---------|
//! | cluster records | 24 per cluster | [`Meshlet`], offsets counted from the page's first word |
//! | vertex lists | 1 per vertex | word offset of the vertex's record, from the page's first word |
//! | vertex records | 4 per vertex | position x, y, z as `f32` bits; octahedral normal x, y in bits 0-7 and 8-15, cavity in bits 16-21 |
//! | triangles | 1 per triangle | `v0 \| v1 << 8 \| v2 << 16`, cluster-local |
//!
//! The arena buffer is the `geo` array of `vis_software.wgsl` and `vis_raster.wgsl`: both read
//! `geo[cluster.vertex_offset + local]` for a vertex record's word offset and the position from
//! its first three words. [`relocate_arena_page`] adds the page's first arena word to every
//! offset once the arena has placed the page, so the shaders index the arena directly.

use super::super::meshlet::Meshlet;
use super::super::webvg_pack::{DecodedWebvgPage, WebvgError, decode_webvg_page};
use super::super::webvg_stream::{WebvgDecodeJob, WebvgPageDecoder, WebvgStreamError};

/// Words of one cluster record in an arena page.
pub const WEBVG_CLUSTER_WORDS: usize = std::mem::size_of::<Meshlet>() / 4;
/// Words of one vertex record in an arena page.
pub const WEBVG_VERTEX_WORDS: usize = 4;

/// The attribute word of a vertex record: octahedral normal and cavity.
#[must_use]
pub const fn vertex_attribute_word(oct_normal: [u8; 2], cavity: u8) -> u32 {
    oct_normal[0] as u32 | ((oct_normal[1] as u32) << 8) | (((cavity & 0x3f) as u32) << 16)
}

/// Lays `page` out as arena words with page-relative offsets (the module docs give the layout).
///
/// # Errors
///
/// Returns a description when the page's arrays disagree: a per-vertex array shorter than the
/// vertex lists, or a cluster whose vertex or triangle range leaves its array.
pub fn arena_page_words(page: &DecodedWebvgPage) -> Result<Vec<u32>, String> {
    let clusters = page.meshlets.len();
    let vertices = page.vertices.len();
    let triangles = page.triangles.len();
    if page.positions.len() != vertices || page.oct_normals.len() != vertices {
        return Err(format!(
            "page has {vertices} vertex list entries, {} positions and {} normals",
            page.positions.len(),
            page.oct_normals.len()
        ));
    }
    if page
        .cavity
        .as_ref()
        .is_some_and(|cavity| cavity.len() != vertices)
    {
        return Err("page cavity array does not match its vertex lists".to_string());
    }
    let list_base = clusters * WEBVG_CLUSTER_WORDS;
    let record_base = list_base + vertices;
    let triangle_base = record_base + vertices * WEBVG_VERTEX_WORDS;
    let total = triangle_base + triangles;
    if u32::try_from(total).is_err() {
        return Err(format!("page of {total} words does not fit 32-bit word offsets"));
    }
    let mut words = Vec::with_capacity(total);
    for (index, meshlet) in page.meshlets.iter().enumerate() {
        let vertex_end = u64::from(meshlet.vertex_offset) + u64::from(meshlet.vertex_count);
        let triangle_end = u64::from(meshlet.triangle_offset) + u64::from(meshlet.triangle_count);
        if vertex_end > vertices as u64 || triangle_end > triangles as u64 {
            return Err(format!(
                "cluster {index} names vertices or triangles outside its page"
            ));
        }
        let mut record = *meshlet;
        // The sums fit `u32`: both are below `total`.
        record.vertex_offset = list_base as u32 + meshlet.vertex_offset;
        record.triangle_offset = triangle_base as u32 + meshlet.triangle_offset;
        words.extend_from_slice(bytemuck::cast_slice::<Meshlet, u32>(std::slice::from_ref(
            &record,
        )));
    }
    words.extend((0..vertices).map(|vertex| (record_base + vertex * WEBVG_VERTEX_WORDS) as u32));
    for (vertex, position) in page.positions.iter().enumerate() {
        let cavity = page
            .cavity
            .as_ref()
            .and_then(|cavity| cavity.get(vertex))
            .copied()
            .unwrap_or(0);
        words.extend(position.iter().map(|axis| axis.to_bits()));
        words.push(vertex_attribute_word(page.oct_normals[vertex], cavity));
    }
    words.extend_from_slice(&page.triangles);
    Ok(words)
}

/// Rebases an arena page from page-relative offsets to arena word offsets: adds `base_word` (the
/// page's first word in the arena) to each cluster's `vertex_offset` and `triangle_offset` and to
/// every vertex list entry. Returns the rebased cluster records, which the cluster table and the
/// CPU selection read.
///
/// # Errors
///
/// Returns a description when `words` is shorter than its cluster records and vertex lists, or an
/// offset leaves the 32-bit word range.
pub fn relocate_arena_page(
    words: &mut [u32],
    cluster_count: u32,
    base_word: u32,
) -> Result<Vec<Meshlet>, String> {
    let clusters = cluster_count as usize;
    let list_base = clusters
        .checked_mul(WEBVG_CLUSTER_WORDS)
        .filter(|&end| end <= words.len())
        .ok_or_else(|| {
            format!(
                "page of {} words is shorter than {clusters} cluster records",
                words.len()
            )
        })?;
    let overflow = || "page offsets leave the 32-bit word range".to_string();
    let mut records = Vec::with_capacity(clusters);
    let mut vertices = 0usize;
    let (record_chunks, _) = words[..list_base].as_chunks_mut::<WEBVG_CLUSTER_WORDS>();
    for record_words in record_chunks {
        let record: &mut Meshlet =
            bytemuck::from_bytes_mut(bytemuck::cast_slice_mut(record_words.as_mut_slice()));
        record.vertex_offset = record.vertex_offset.checked_add(base_word).ok_or_else(overflow)?;
        record.triangle_offset = record
            .triangle_offset
            .checked_add(base_word)
            .ok_or_else(overflow)?;
        vertices += record.vertex_count as usize;
        records.push(*record);
    }
    let list = words
        .get_mut(list_base..list_base + vertices)
        .ok_or_else(|| format!("page is shorter than its {vertices} vertex list entries"))?;
    for entry in list {
        *entry = entry.checked_add(base_word).ok_or_else(overflow)?;
    }
    Ok(records)
}

/// The stream error with the same spec 147 § 5.3 code as `error`, for page `page_id` whose payload
/// was `payload_bytes` long.
#[must_use]
pub fn stream_error_of(error: WebvgError, page_id: u32, payload_bytes: usize) -> WebvgStreamError {
    match error {
        WebvgError::PackUnsupportedVersion { reason } => {
            WebvgStreamError::PackUnsupportedVersion { detail: reason }
        }
        WebvgError::PackNewerVersion { found } => WebvgStreamError::PackNewerVersion { version: found },
        WebvgError::PackHashMismatch => WebvgStreamError::PackHashMismatch,
        // The codec names the section that ended early, not a byte count: one more byte than
        // arrived is the least the page needed.
        WebvgError::PageTruncated { .. } => WebvgStreamError::PageTruncated {
            page_id,
            expected: payload_bytes.saturating_add(1),
            actual: payload_bytes,
        },
        WebvgError::PageSymbol { reason } => WebvgStreamError::PageSymbol {
            page_id,
            detail: reason.to_string(),
        },
        WebvgError::EncodeInvalid { reason } => WebvgStreamError::Decode {
            page_id,
            detail: reason,
        },
    }
}

/// Decodes a `VGPG` page payload into its arena bytes (the module docs give the layout).
#[derive(Clone, Copy, Debug, Default)]
pub struct WebvgArenaPageDecoder;

impl WebvgPageDecoder for WebvgArenaPageDecoder {
    fn decode_page(&self, job: &WebvgDecodeJob<'_>) -> Result<Vec<u8>, WebvgStreamError> {
        let _span = tracing::trace_span!("webvg_decode_page", page = job.page_id).entered();
        let page = decode_webvg_page(job.payload)
            .map_err(|error| stream_error_of(error, job.page_id, job.payload.len()))?;
        let words = arena_page_words(&page).map_err(|detail| WebvgStreamError::Decode {
            page_id: job.page_id,
            detail,
        })?;
        let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
        if bytes.len() != job.entry.decoded_bytes as usize
            || page.meshlets.len() != job.entry.cluster_count as usize
        {
            return Err(WebvgStreamError::Decode {
                page_id: job.page_id,
                detail: format!(
                    "decoded {} bytes and {} clusters, the directory says {} and {}",
                    bytes.len(),
                    page.meshlets.len(),
                    job.entry.decoded_bytes,
                    job.entry.cluster_count
                ),
            });
        }
        Ok(bytes)
    }
}
