// SPDX-License-Identifier: MPL-2.0
//! Browser game content: verified progressive chunk fetch, Cache API generations and web texture
//! variant selection (`docs/specs/141-web-games.md` § 5, ADR-11329).
//!
//! Nothing here changes a frozen native format. A cooked pack (`.fpak`) is shipped byte for byte;
//! the web envelope adds a [`WebChunkIndex`]: the pack split into fixed-size chunks, each with a
//! full 32-byte BLAKE3 hash, so a browser can fetch any byte range of the pack and verify every
//! chunk **before** a decoder or the GPU sees a byte. (The pack's own v2 entry hashes are 64-bit
//! prefixes for corruption detection; they are not an authentication of fetched bytes.)
//!
//! # Pieces
//!
//! - [`WebChunkIndex`]: the per-pack hash index and its range arithmetic.
//! - [`WebPageScene`]: the scene index a web page pack ships (`regia-web-scene.json`, ADR-17446),
//!   which gives the loader its [`WebContentPlan`].
//! - [`WebIo`]: the injected browser seam. Every operation (HTTP fetch, Cache API get/put/delete,
//!   the generation pointer read and compare-and-swap) is started, then polled, because every
//!   browser API behind it is asynchronous. The browser host implements it over `fetch`,
//!   `AbortController` and `caches`; [`testing::MemoryWebIo`] is the deterministic in-memory
//!   double used by the tests (range server, no-range server, offline, corrupt cache, quota).
//! - `BrowserWebIo` and `WebPagePack` (wasm32 only, ADR-17446): that host, and the open, install and
//!   read calls a page pack's game makes. [`WebIoTable`] is the part of the host that runs anywhere.
//! - [`WebAssetLoader`]: installs one content generation transactionally (its startup closure
//!   must verify and be cached before the generation pointer moves), then streams later assets by
//!   priority with bounded concurrency and cancellation. It hands out [`VerifiedAsset`]s only:
//!   the type has no public constructor, so decoders that take one never see unverified bytes.
//! - [`WebResidency`]: keeps the visible resource until its replacement is verified and uploaded.
//! - [`plan_web_texture`]: picks a texture variant and GPU target from the advertised formats,
//!   keeping sRGB/linear, normal-map and mip-chain semantics, charging RGBA expansion and staging
//!   against the budget and refusing before any allocation.
//!
//! Every transition is driven by [`WebAssetLoader::step`], so tests run fixed step sequences with
//! no clock or sleep, and the [`WebLoadCounters`] of two identical runs are equal.

#[cfg(target_arch = "wasm32")]
mod browser;
mod chunk_index;
mod io;
mod loader;
mod page_scene;
mod pak_bridge;
pub mod testing;
mod texture;

#[cfg(target_arch = "wasm32")]
pub use browser::{BrowserWebIo, WebPagePack};
pub use chunk_index::{
    WEB_CHUNK_INDEX_VERSION, WEB_CHUNK_SIZE_DEFAULT, WEB_CHUNK_SIZE_MAX, WEB_CHUNK_SIZE_MIN, WebChunkIndex,
};
pub use io::{WebCacheKey, WebIo, WebIoEvent, WebIoId, WebIoOp, WebIoTable, WebPointer, parse_content_range};
pub use loader::{
    VerifiedAsset, WEB_MAX_IN_FLIGHT_DEFAULT, WEB_STARTUP_PRIORITY, WebAssetEntry, WebAssetLoader,
    WebAssetRole, WebAssetState, WebAssetStatus, WebCellEntry, WebContentPlan, WebLoadCounters,
    WebLoaderPhase, WebRangeMode, WebRequestHandle, WebResidency,
};
pub use page_scene::{
    WEB_PACKAGE_MANIFEST_FILE, WEB_SCENE_FILE, WEB_SCENE_FORMAT, WEB_SCENE_FORMAT_VERSION,
    WEB_SCENE_GEOMETRY_TYPE, WEB_SCENE_PACK_DIR, WEB_SCENE_SCHEMA, WebPageScene, WebSceneAsset,
    WebSceneError, WebSceneSource, web_asset_role, web_scene_migration_sources, web_scene_schema_fingerprint,
    web_scene_version,
};
pub use pak_bridge::{WebPakEntryInfo, WebPakIndex, decode_verified_pak_entry};
pub use texture::{
    BASIS_TRANSCODER_AVAILABLE, WebGpuTextureCaps, WebTextureDecode, WebTextureEncoding, WebTextureInfo,
    WebTexturePlan, WebTextureTarget, WebTextureUsage, decode_level_to_rgba8, decode_verified_ktx2_level,
    inspect_ktx2, pack_rgba8_to_rg8, plan_web_texture,
};

/// Why a web content operation failed. [`WebAssetError::code`] is the stable protocol code
/// (lowercase ascii, digits and `_`) the browser host and agent status report.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum WebAssetError {
    /// The content plan or a chunk index is malformed (`web_plan_invalid`).
    #[error("web_plan_invalid: {0}")]
    PlanInvalid(String),
    /// A chunk's bytes do not hash to the index entry (`web_chunk_hash_mismatch`).
    #[error("web_chunk_hash_mismatch: {file} chunk {chunk}")]
    HashMismatch {
        /// Pack file name.
        file: String,
        /// Chunk number.
        chunk: u32,
    },
    /// A chunk arrived with the wrong length (`web_chunk_size_mismatch`).
    #[error("web_chunk_size_mismatch: {file} chunk {chunk}: expected {expected} bytes, got {got}")]
    SizeMismatch {
        /// Pack file name.
        file: String,
        /// Chunk number.
        chunk: u32,
        /// Bytes the index records.
        expected: u64,
        /// Bytes received.
        got: u64,
    },
    /// A response announced or delivered more bytes than its cap; the transfer was aborted
    /// at the cap (`web_response_too_large`).
    #[error("web_response_too_large: {url}: more than {cap} bytes")]
    TooLarge {
        /// Request URL or cache key.
        url: String,
        /// The cap in bytes.
        cap: u64,
    },
    /// The HTTP response status was not the expected one (`web_fetch_status`).
    #[error("web_fetch_status: {url}: HTTP {status}")]
    FetchStatus {
        /// Request URL.
        url: String,
        /// HTTP status.
        status: u16,
    },
    /// The network failed twice for one chunk (`web_fetch_failed`).
    #[error("web_fetch_failed: {url}: {reason}")]
    FetchFailed {
        /// Request URL.
        url: String,
        /// The browser's reason text.
        reason: String,
    },
    /// The browser is offline and the chunk is not in the cache (`web_offline_miss`).
    #[error("web_offline_miss: {file} chunk {chunk} is not cached and the browser is offline")]
    OfflineMiss {
        /// Pack file name.
        file: String,
        /// Chunk number.
        chunk: u32,
    },
    /// The Cache API refused a write or read (`web_storage_failed`).
    #[error("web_storage_failed: {0}")]
    StorageFailed(String),
    /// Another tab or an earlier install already moved the generation pointer past this plan
    /// (`web_generation_stale`). The installed generation stays as it is.
    #[error("web_generation_stale: plan generation {plan} ({build}) is not newer than the installed one")]
    GenerationStale {
        /// This plan's generation number.
        plan: u64,
        /// This plan's build hash.
        build: String,
    },
    /// The asset id is not in the plan (`web_asset_unknown`).
    #[error("web_asset_unknown: {0}")]
    UnknownAsset(String),
    /// A cell cannot be entered: gameplay or collision data in its closure is missing or not yet
    /// verified (`web_cell_blocked`). Incomplete terrain is never simulated as empty space.
    #[error("web_cell_blocked: {cell}: waiting for {missing:?}")]
    CellBlocked {
        /// Cell name.
        cell: String,
        /// The blocking gameplay/collision asset ids.
        missing: Vec<String>,
    },
    /// No texture variant can be shown on this device (`web_texture_unsupported`).
    #[error("web_texture_unsupported: {0}")]
    TextureUnsupported(String),
    /// Every usable texture variant exceeds the memory budget even with top mips dropped; nothing
    /// was allocated (`web_texture_over_budget`).
    #[error("web_texture_over_budget: needs {need} bytes, budget {budget}")]
    TextureOverBudget {
        /// Smallest GPU + staging bytes of a usable variant.
        need: u64,
        /// The budget.
        budget: u64,
    },
    /// Only Basis Universal (ETC1S/UASTC) variants exist and this build has no licensed Rust
    /// transcoder (`web_basis_unavailable`); ship a pre-cooked or RGBA8 variant too.
    #[error("web_basis_unavailable: {0}")]
    BasisUnavailable(String),
}

impl WebAssetError {
    /// The stable protocol code of this error.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::PlanInvalid(_) => "web_plan_invalid",
            Self::HashMismatch { .. } => "web_chunk_hash_mismatch",
            Self::SizeMismatch { .. } => "web_chunk_size_mismatch",
            Self::TooLarge { .. } => "web_response_too_large",
            Self::FetchStatus { .. } => "web_fetch_status",
            Self::FetchFailed { .. } => "web_fetch_failed",
            Self::OfflineMiss { .. } => "web_offline_miss",
            Self::StorageFailed(_) => "web_storage_failed",
            Self::GenerationStale { .. } => "web_generation_stale",
            Self::UnknownAsset(_) => "web_asset_unknown",
            Self::CellBlocked { .. } => "web_cell_blocked",
            Self::TextureUnsupported(_) => "web_texture_unsupported",
            Self::TextureOverBudget { .. } => "web_texture_over_budget",
            Self::BasisUnavailable(_) => "web_basis_unavailable",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_error_code_is_protocol_shaped() {
        let all = [
            WebAssetError::PlanInvalid(String::new()),
            WebAssetError::HashMismatch {
                file: String::new(),
                chunk: 0,
            },
            WebAssetError::SizeMismatch {
                file: String::new(),
                chunk: 0,
                expected: 0,
                got: 0,
            },
            WebAssetError::TooLarge {
                url: String::new(),
                cap: 0,
            },
            WebAssetError::FetchStatus {
                url: String::new(),
                status: 0,
            },
            WebAssetError::FetchFailed {
                url: String::new(),
                reason: String::new(),
            },
            WebAssetError::OfflineMiss {
                file: String::new(),
                chunk: 0,
            },
            WebAssetError::StorageFailed(String::new()),
            WebAssetError::GenerationStale {
                plan: 0,
                build: String::new(),
            },
            WebAssetError::UnknownAsset(String::new()),
            WebAssetError::CellBlocked {
                cell: String::new(),
                missing: Vec::new(),
            },
            WebAssetError::TextureUnsupported(String::new()),
            WebAssetError::TextureOverBudget { need: 0, budget: 0 },
            WebAssetError::BasisUnavailable(String::new()),
        ];
        let mut seen = std::collections::BTreeSet::new();
        for e in &all {
            let code = e.code();
            assert!(
                code.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
            );
            assert!(e.to_string().starts_with(code), "{e}");
            assert!(seen.insert(code), "duplicate code {code}");
        }
    }
}
