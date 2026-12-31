// SPDX-License-Identifier: MPL-2.0
//! Web virtual-geometry page streaming, 3D Hilbert ordering, HTTP Range planning,
//! 4 KiB-granular GPU page arena bookkeeping, and cross-origin-isolation-aware decode
//! scheduling (`docs/specs/147-web-virtual-geometry.md` § 4, ADR-15788).
//!
//! # Architecture
//!
//! This module is pure Rust with no WebGPU device types, no sockets, and no wall-clock
//! reads so the same code compiles and runs identically on desktop, Android, iOS, and
//! `wasm32-unknown-unknown`:
//!
//! - [`hilbert`]: 3D Hilbert curve index (`hilbert3d`), cube-expanded mesh AABB cell
//!   mapping (`hilbert_cell`), and the canonical VGPK v1 directory sort order
//!   (`sort_webvg_pages`).
//! - [`pack`]: VGPK v1 container header, directory, and `VGPG` page-payload framing
//!   parser matching spec 147 § 3.
//! - [`range`]: Fixed-constant HTTP Range coalescing (16 384-byte gap ceiling, 1 MiB
//!   merged-span ceiling), strict RFC 9110 `206 Partial Content` + `Content-Range`
//!   validation, and an in-memory range source for deterministic testing. A `200 OK`
//!   whole-pack response is rejected with [`WEBVG_CODE_RANGE_DENIED`] and is never used
//!   as a substitute for a range request (`docs/specs/141-web-games.md` § 2.3).
//! - [`arena`]: 4 KiB-slot contiguous GPU page arena allocator with caller-supplied
//!   frame-counter LRU eviction (smallest frame, tie-broken by smallest `page_id`) and
//!   a protected set covering the current cut and its DAG ancestors.
//! - [`scheduler`]: Pure page-decode scheduler driven by `isolated: bool` (sourced from
//!   `crossOriginIsolated` by the browser binding once at startup) plus an end-to-end
//!   [`WebvgStreamPipeline`] coordinator.
//!
//! # Cross-origin isolation and static hosting headers
//!
//! Static hosts serving streamed `<id>.vgpack` assets (for example Cloudflare Workers
//! static assets, or R2 for larger packs) only need to honor RFC 9110 byte `Range`
//! requests with `206 Partial Content` and `Content-Range`.
//!
//! When threaded wasm worker decode with shared memory is desired, the hosting document
//! must be served with:
//!
//! - `Cross-Origin-Opener-Policy: same-origin` ([`WEBVG_COOP_HEADER`])
//! - `Cross-Origin-Embedder-Policy: require-corp` ([`WEBVG_COEP_HEADER`])
//!
//! `Cross-Origin-Embedder-Policy: credentialless` is **not** required. When cross-origin
//! isolation is unavailable (`isolated == false`), the scheduler does not construct a
//! `SharedArrayBuffer` (including on `wasm32`), never sets `use_shared_memory` on a
//! decode job, decodes at most one page per turn on the calling thread, and reports
//! [`WEBVG_CODE_ISOLATION_UNAVAILABLE`] as an informational mode code rather than a
//! decode failure.

pub mod arena;
pub mod hilbert;
pub mod pack;
pub mod range;
pub mod scheduler;

use thiserror::Error;

pub use arena::{
    WEBVG_ARENA_DEFAULT_LAPTOP_SLOTS, WEBVG_ARENA_DEFAULT_PHONE_SLOTS, WEBVG_ARENA_SLOT_BYTES,
    WebvgArenaAllocation, WebvgArenaInsert, WebvgArenaStats, WebvgPageArena, WebvgProtectedSet,
    slots_for_decoded_bytes,
};
pub use hilbert::{
    WEBVG_HILBERT_ORDER, WEBVG_MAX_HILBERT_BITS, WebvgBoundsAabb, WebvgOrderedPage, WebvgPageOrderInput,
    WebvgPageSortKey, hilbert_cell, hilbert_rank_for_point, hilbert3d, order_webvg_pages,
    page_centroid_from_centers, sort_webvg_pages, webvg_page_sort_cmp,
};
pub use pack::{
    WEBVG_DIRECTORY_ENTRY_BYTES, WEBVG_MAX_PACKED_PAGE_DECODED_BYTES, WEBVG_MIN_DECODED_BYTES,
    WEBVG_PACK_FLAG_STREAMING_ORDER, WEBVG_PACK_HEADER_BYTES, WEBVG_PACK_MAGIC, WEBVG_PACK_VERSION,
    WEBVG_PAGE_FLAG_ROOT, WEBVG_PAGE_HEADER_BYTES, WEBVG_PAGE_MAGIC, WEBVG_PAGE_VERSION, WEBVG_VMZ8_MAGIC,
    WebvgParsedPagePayload, WebvgStreamDirectoryEntry, WebvgStreamPackHeader, WebvgStreamPageHeader,
    parse_directory, parse_pack_header, parse_page_payload, sort_stream_directory_entries,
    verify_pack_blake3,
};
pub use range::{
    InMemoryRangeMode, InMemoryRangeSource, WEBVG_RANGE_COALESCE_GAP_BYTES, WEBVG_RANGE_MAX_SPAN_BYTES,
    WebvgByteRange, WebvgContentRange, WebvgFetchedPage, WebvgPlannedRange, WebvgRangeClient,
    WebvgRangePageRequest, WebvgRangePageSlice, WebvgRangeResponse, WebvgRangeSource, plan_page_ranges,
    validate_range_response,
};
pub use scheduler::{
    WEBVG_DEFAULT_ISOLATED_BATCH_PAGES, WebvgDecodeJob, WebvgDecodeScheduler, WebvgDecodeTurn,
    WebvgDecodedPage, WebvgPageDecoder, WebvgQueuedPage, WebvgStreamPipeline,
};

/// Required `Cross-Origin-Opener-Policy` response header for cross-origin-isolated worker decode.
pub const WEBVG_COOP_HEADER: (&str, &str) = ("Cross-Origin-Opener-Policy", "same-origin");

/// Required `Cross-Origin-Embedder-Policy` response header for cross-origin-isolated worker decode.
/// `credentialless` is intentionally not required.
pub const WEBVG_COEP_HEADER: (&str, &str) = ("Cross-Origin-Embedder-Policy", "require-corp");

/// Spec 147 § 5.3 status code: module was not built and caller queried its status.
pub const WEBVG_CODE_UNAVAILABLE: &str = "webvg_unavailable";
/// Spec 147 § 5.3 status code: WebGPU device or required core limit is absent.
pub const WEBVG_CODE_LIMITS: &str = "webvg_limits";
/// Spec 147 § 5.3 mode code: `crossOriginIsolated` is false; decoding runs single-page on the
/// calling thread without shared memory.
pub const WEBVG_CODE_ISOLATION_UNAVAILABLE: &str = "webvg_isolation_unavailable";
/// Spec 147 § 5.3 error code: Range request did not return HTTP 206 with the asked-for bytes.
pub const WEBVG_CODE_RANGE_DENIED: &str = "webvg_range_denied";
/// Spec 147 § 5.3 error code: decoder returned bytes that do not match the expected page output.
pub const WEBVG_CODE_DECODE: &str = "webvg_decode";
/// Spec 147 § 5.3 error code: VGPK header is version 0, malformed, or violates a v1 invariant.
pub const WEBVG_CODE_PACK_UNSUPPORTED_VERSION: &str = "webvg_pack_unsupported_version";
/// Spec 147 § 5.3 error code: VGPK header declares a version greater than 1.
pub const WEBVG_CODE_PACK_NEWER_VERSION: &str = "webvg_pack_newer_version";
/// Spec 147 § 5.3 error code: VGPK BLAKE3-256 content hash mismatch.
pub const WEBVG_CODE_PACK_HASH: &str = "webvg_pack_hash";
/// Spec 147 § 5.3 error code: page payload ends before the declared header or codec blob length.
pub const WEBVG_CODE_PAGE_TRUNCATED: &str = "webvg_page_truncated";
/// Spec 147 § 5.3 error code: page header or codec blob magic/symbols violate v1 rules.
pub const WEBVG_CODE_PAGE_SYMBOL: &str = "webvg_page_symbol";
/// Spec 147 § 5.3 error code: protected cut plus ancestors do not leave enough contiguous slots.
pub const WEBVG_CODE_ARENA_EXHAUSTED: &str = "webvg_arena_exhausted";

/// Structured error returned by the web virtual-geometry streaming layer (spec 147 §§ 3, 4, 5.3).
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum WebvgStreamError {
    /// Invalid bit depth passed to [`hilbert3d`] or [`hilbert_cell`] (`0` or `> 21`).
    #[error("invalid 3D Hilbert bit depth {bits} (expected 1..={WEBVG_MAX_HILBERT_BITS})")]
    InvalidHilbertBits {
        /// Requested bit depth per axis.
        bits: u32,
    },
    /// Cell coordinate outside `0..(1 << bits)`.
    #[error("3D Hilbert coordinate {axis}={value} out of range for limit {limit}")]
    InvalidHilbertCoordinate {
        /// Axis label (`"x"`, `"y"`, or `"z"`).
        axis: &'static str,
        /// Out-of-range coordinate value.
        value: u32,
        /// Exclusive upper bound `1 << bits`.
        limit: u32,
    },
    /// VGPK header or directory violates v1 framing (`webvg_pack_unsupported_version`).
    #[error("unsupported or malformed VGPK v1 pack: {detail}")]
    PackUnsupportedVersion {
        /// Specific framing violation.
        detail: String,
    },
    /// VGPK header declares a format version newer than v1 (`webvg_pack_newer_version`).
    #[error("VGPK pack version {version} is newer than supported v1")]
    PackNewerVersion {
        /// Encoded format version word.
        version: u32,
    },
    /// VGPK BLAKE3-256 digest of bytes `128..EOF` does not match header (`webvg_pack_hash`).
    #[error("VGPK pack BLAKE3-256 hash mismatch")]
    PackHashMismatch,
    /// Page payload ends before its header or codec blob completes (`webvg_page_truncated`).
    #[error("VGPK page {page_id} payload truncated: expected at least {expected} bytes, got {actual}")]
    PageTruncated {
        /// Directory page identifier.
        page_id: u32,
        /// Minimum expected byte count.
        expected: usize,
        /// Actual byte count received.
        actual: usize,
    },
    /// Page header fields or codec blob magic violate v1 (`webvg_page_symbol`).
    #[error("VGPK page {page_id} invalid symbol or header: {detail}")]
    PageSymbol {
        /// Directory page identifier.
        page_id: u32,
        /// Specific page validation failure.
        detail: String,
    },
    /// HTTP Range request was denied, answered with `200 OK`, or had an invalid `Content-Range`
    /// (`webvg_range_denied`).
    #[error("HTTP Range denied (status {status}): {detail}")]
    RangeDenied {
        /// HTTP status code returned by the source (0 if malformed request).
        status: u16,
        /// Specific validation failure.
        detail: String,
    },
    /// Arena cannot allocate contiguous slots without evicting a protected page
    /// (`webvg_arena_exhausted`).
    #[error(
        "webvg arena exhausted for page {page_id}: needed {needed_slots} contiguous slots, \
         max contiguous free after evicting all unprotected pages is {max_contiguous_free_slots} \
         of {total_slots}"
    )]
    ArenaExhausted {
        /// Page that could not be inserted.
        page_id: u32,
        /// Contiguous 4 KiB slots needed for the page.
        needed_slots: u32,
        /// Largest contiguous free run obtainable without dropping any protected page.
        max_contiguous_free_slots: u32,
        /// Total 4 KiB slots in the arena.
        total_slots: u32,
    },
    /// Decoder returned invalid output for a page (`webvg_decode`).
    #[error("webvg page {page_id} decode failed: {detail}")]
    Decode {
        /// Directory page identifier.
        page_id: u32,
        /// Specific decode error detail.
        detail: String,
    },
}

impl WebvgStreamError {
    /// Returns the spec 147 § 5.3 lowercase ASCII error code for this error.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::InvalidHilbertBits { .. }
            | Self::InvalidHilbertCoordinate { .. }
            | Self::PackUnsupportedVersion { .. } => WEBVG_CODE_PACK_UNSUPPORTED_VERSION,
            Self::PackNewerVersion { .. } => WEBVG_CODE_PACK_NEWER_VERSION,
            Self::PackHashMismatch => WEBVG_CODE_PACK_HASH,
            Self::PageTruncated { .. } => WEBVG_CODE_PAGE_TRUNCATED,
            Self::PageSymbol { .. } => WEBVG_CODE_PAGE_SYMBOL,
            Self::RangeDenied { .. } => WEBVG_CODE_RANGE_DENIED,
            Self::ArenaExhausted { .. } => WEBVG_CODE_ARENA_EXHAUSTED,
            Self::Decode { .. } => WEBVG_CODE_DECODE,
        }
    }
}

#[cfg(test)]
mod tests;
