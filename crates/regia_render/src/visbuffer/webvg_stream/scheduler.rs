// SPDX-License-Identifier: MPL-2.0
//! Pure page-decode scheduler and end-to-end streaming coordinator
//! (`docs/specs/147-web-virtual-geometry.md` § 4.4, ADR-15788).
//!
//! The scheduler takes `isolated: bool` (supplied by the browser binding from
//! `crossOriginIsolated` once at startup):
//!
//! - When `isolated == false`, the scheduler never sets `use_shared_memory`, never constructs
//!   a `SharedArrayBuffer` (including under `wasm32`), decodes at most one page per turn on the
//!   calling thread, and reports [`WEBVG_CODE_ISOLATION_UNAVAILABLE`] as a mode code.
//! - When `isolated == true` (page served with `Cross-Origin-Opener-Policy: same-origin` and
//!   `Cross-Origin-Embedder-Policy: require-corp`), a turn may decode more than one page and
//!   marks jobs eligible for shared-memory worker execution. Both modes produce identical
//!   decoded bytes.

use std::collections::{BTreeMap, VecDeque};

use super::arena::{WebvgArenaInsert, WebvgPageArena, WebvgProtectedSet};
use super::pack::{WebvgStreamDirectoryEntry, WebvgStreamPackHeader, parse_page_payload};
use super::range::{WebvgRangeClient, WebvgRangeSource};
use super::{WEBVG_CODE_ISOLATION_UNAVAILABLE, WebvgStreamError};

/// Default maximum pages decoded per turn when `isolated == true`.
pub const WEBVG_DEFAULT_ISOLATED_BATCH_PAGES: usize = 4;

/// Pure inputs handed to a [`WebvgPageDecoder`] for one page (spec 147 § 4.4).
#[derive(Clone, Copy, Debug)]
pub struct WebvgDecodeJob<'a> {
    /// Directory page identifier.
    pub page_id: u32,
    /// Directory metadata for this page.
    pub entry: WebvgStreamDirectoryEntry,
    /// Raw `VGPG` page payload bytes (32-byte header + `VMZ8` codec blob).
    pub payload: &'a [u8],
    /// Validated `VMZ8` codec blob slice inside [`Self::payload`].
    pub codec_blob: &'a [u8],
    /// Static codebook bytes associated with the pack (empty when unused).
    pub codebook: &'a [u8],
    /// Whether the worker binding may transport buffers via `SharedArrayBuffer`.
    /// Always `false` when the scheduler was constructed with `isolated = false`.
    pub use_shared_memory: bool,
}

/// Pure page decoder consumed by [`WebvgDecodeScheduler`].
///
/// Implementations must be deterministic functions of `job.payload` / `job.codec_blob` and
/// `job.codebook`, independent of `job.use_shared_memory`.
pub trait WebvgPageDecoder: Send + Sync {
    /// Decodes a single validated VGPK v1 page into `job.entry.decoded_bytes` bytes.
    ///
    /// # Errors
    ///
    /// Returns [`WebvgStreamError::PageTruncated`], [`WebvgStreamError::PageSymbol`], or
    /// [`WebvgStreamError::Decode`] on malformed page bytes.
    fn decode_page(&self, job: &WebvgDecodeJob<'_>) -> Result<Vec<u8>, WebvgStreamError>;
}

/// Queued page awaiting decode in [`WebvgDecodeScheduler`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebvgQueuedPage {
    /// Directory entry describing the expected page counts and decoded byte size.
    pub entry: WebvgStreamDirectoryEntry,
    /// Raw `VGPG` payload bytes obtained from an HTTP 206 Range response.
    pub payload: Vec<u8>,
    /// Optional static codebook bytes passed alongside the payload.
    pub codebook: Vec<u8>,
}

/// Decoded output of one page produced by [`WebvgDecodeScheduler::step_turn`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebvgDecodedPage {
    /// Directory page identifier.
    pub page_id: u32,
    /// Directory entry for this page.
    pub entry: WebvgStreamDirectoryEntry,
    /// Reconstructed page bytes (exact length `entry.decoded_bytes`).
    pub bytes: Vec<u8>,
    /// Value of [`WebvgDecodeJob::use_shared_memory`] passed to the decoder for this page.
    pub used_shared_memory: bool,
}

/// Output of a single [`WebvgDecodeScheduler::step_turn`] call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebvgDecodeTurn {
    /// Zero-based turn index incremented on every [`WebvgDecodeScheduler::step_turn`] call.
    pub turn_index: u64,
    /// Pages decoded during this turn, in FIFO queue order.
    pub decoded: Vec<WebvgDecodedPage>,
    /// Pages still waiting in the queue after this turn.
    pub remaining_queued: usize,
    /// Whether any job in this turn had `use_shared_memory == true` (always `false` when
    /// `isolated == false`).
    pub used_shared_memory: bool,
    /// Mode status codes reported by the scheduler (contains `webvg_isolation_unavailable`
    /// when `isolated == false`).
    pub status_codes: Vec<&'static str>,
}

/// Isolation-aware pure page-decode scheduler (spec 147 § 4.4).
#[derive(Debug)]
pub struct WebvgDecodeScheduler {
    isolated: bool,
    max_pages_per_isolated_turn: usize,
    queue: VecDeque<WebvgQueuedPage>,
    total_decoded_pages: u64,
    total_turns: u64,
}

impl WebvgDecodeScheduler {
    /// Creates a new scheduler with `isolated` set from the host's `crossOriginIsolated`
    /// capability.
    #[must_use]
    pub fn new(isolated: bool) -> Self {
        Self {
            isolated,
            max_pages_per_isolated_turn: WEBVG_DEFAULT_ISOLATED_BATCH_PAGES,
            queue: VecDeque::new(),
            total_decoded_pages: 0,
            total_turns: 0,
        }
    }

    /// Configures the maximum pages decoded in one turn when `isolated == true` (clamped to
    /// at least 1). Ignored when `isolated == false`, which always decodes at most 1 page per
    /// turn.
    #[must_use]
    pub fn with_isolated_batch_size(mut self, max_pages: usize) -> Self {
        self.max_pages_per_isolated_turn = max_pages.max(1);
        self
    }

    /// Returns whether cross-origin isolation is enabled on this scheduler.
    #[must_use]
    pub const fn is_isolated(&self) -> bool {
        self.isolated
    }

    /// Maximum pages decoded per turn under the active isolation mode (`1` when non-isolated).
    #[must_use]
    pub const fn max_pages_per_turn(&self) -> usize {
        if self.isolated {
            self.max_pages_per_isolated_turn
        } else {
            1
        }
    }

    /// Returns active mode status codes. Contains [`WEBVG_CODE_ISOLATION_UNAVAILABLE`] when
    /// `isolated == false`, and is empty when `isolated == true`.
    #[must_use]
    pub fn status_codes(&self) -> Vec<&'static str> {
        if self.isolated {
            Vec::new()
        } else {
            vec![WEBVG_CODE_ISOLATION_UNAVAILABLE]
        }
    }

    /// Appends one fetched page to the FIFO decode queue.
    pub fn enqueue(&mut self, page: WebvgQueuedPage) {
        self.queue.push_back(page);
    }

    /// Appends multiple fetched pages to the FIFO decode queue in order.
    pub fn enqueue_all(&mut self, pages: impl IntoIterator<Item = WebvgQueuedPage>) {
        self.queue.extend(pages);
    }

    /// Number of pages currently waiting in the queue.
    #[must_use]
    pub fn pending_count(&self) -> usize {
        self.queue.len()
    }

    /// Total pages successfully decoded across all completed turns.
    #[must_use]
    pub const fn total_decoded_pages(&self) -> u64 {
        self.total_decoded_pages
    }

    /// Total turns executed so far.
    #[must_use]
    pub const fn total_turns(&self) -> u64 {
        self.total_turns
    }

    /// Drops all pending queued pages.
    pub fn clear_queue(&mut self) {
        self.queue.clear();
    }

    /// Runs one scheduler turn, decoding up to `1` page when `isolated == false` (without
    /// setting `use_shared_memory`) or up to `max_pages_per_turn()` pages when
    /// `isolated == true`.
    ///
    /// Validates `VGPG` framing and `VMZ8` magic before invoking `decoder`, and verifies the
    /// decoder returned exactly `entry.decoded_bytes` bytes.
    ///
    /// # Errors
    ///
    /// Propagates [`WebvgStreamError::PageTruncated`], [`WebvgStreamError::PageSymbol`], or
    /// [`WebvgStreamError::Decode`]. Any queued pages after the failing page remain queued.
    pub fn step_turn<D: WebvgPageDecoder>(
        &mut self,
        decoder: &D,
    ) -> Result<WebvgDecodeTurn, WebvgStreamError> {
        let budget = self.max_pages_per_turn();
        let _span = tracing::trace_span!(
            "webvg_decode_turn",
            isolated = self.isolated,
            budget,
            queued = self.queue.len(),
        )
        .entered();

        let turn_index = self.total_turns;
        let use_shared_memory = self.isolated;
        let mut decoded = Vec::new();

        for _ in 0..budget {
            let Some(queued) = self.queue.pop_front() else {
                break;
            };
            let parsed = parse_page_payload(&queued.entry, &queued.payload)?;
            let job = WebvgDecodeJob {
                page_id: queued.entry.page_id,
                entry: queued.entry,
                payload: &queued.payload,
                codec_blob: parsed.codec_blob,
                codebook: &queued.codebook,
                use_shared_memory,
            };
            let bytes = decoder.decode_page(&job)?;
            let expected = queued.entry.decoded_bytes as usize;
            if bytes.len() != expected {
                return Err(WebvgStreamError::Decode {
                    page_id: queued.entry.page_id,
                    detail: format!(
                        "decoder returned {} bytes, expected decoded_bytes {expected}",
                        bytes.len()
                    ),
                });
            }
            self.total_decoded_pages += 1;
            decoded.push(WebvgDecodedPage {
                page_id: queued.entry.page_id,
                entry: queued.entry,
                bytes,
                used_shared_memory: use_shared_memory,
            });
        }

        self.total_turns += 1;
        let used_shared_memory = !decoded.is_empty() && use_shared_memory;
        Ok(WebvgDecodeTurn {
            turn_index,
            decoded,
            remaining_queued: self.queue.len(),
            used_shared_memory,
            status_codes: self.status_codes(),
        })
    }
}

/// End-to-end streaming coordinator composing [`WebvgRangeClient`], [`WebvgDecodeScheduler`],
/// and [`WebvgPageArena`] over one VGPK v1 pack.
#[derive(Debug)]
pub struct WebvgStreamPipeline<S: WebvgRangeSource> {
    client: WebvgRangeClient<S>,
    scheduler: WebvgDecodeScheduler,
    arena: WebvgPageArena,
    header: WebvgStreamPackHeader,
    directory: Vec<WebvgStreamDirectoryEntry>,
    directory_by_id: BTreeMap<u32, usize>,
    total_file_bytes: u64,
}

impl<S: WebvgRangeSource> WebvgStreamPipeline<S> {
    /// Opens a VGPK v1 pack by fetching its 128-byte header and directory through HTTP 206
    /// Range requests, then initializes the decode scheduler and 4 KiB slot arena.
    ///
    /// # Errors
    ///
    /// Returns [`WebvgStreamError::RangeDenied`] if the source refuses partial requests (for
    /// example returning HTTP `200`), or VGPK framing errors if the header/directory is invalid.
    pub fn open(source: S, isolated: bool, arena_slots: u32) -> Result<Self, WebvgStreamError> {
        let mut client = WebvgRangeClient::new(source);
        let (header, directory, total_file_bytes) = client.fetch_pack_index()?;
        let directory_by_id = directory
            .iter()
            .enumerate()
            .map(|(idx, entry)| (entry.page_id, idx))
            .collect();
        Ok(Self {
            client,
            scheduler: WebvgDecodeScheduler::new(isolated),
            arena: WebvgPageArena::new(arena_slots),
            header,
            directory,
            directory_by_id,
            total_file_bytes,
        })
    }

    /// Borrows the validated VGPK v1 file header.
    #[must_use]
    pub const fn header(&self) -> &WebvgStreamPackHeader {
        &self.header
    }

    /// Borrows the pack directory in canonical streaming order.
    #[must_use]
    pub fn directory(&self) -> &[WebvgStreamDirectoryEntry] {
        &self.directory
    }

    /// Total byte length of the remote VGPK pack reported by `Content-Range`.
    #[must_use]
    pub const fn total_file_bytes(&self) -> u64 {
        self.total_file_bytes
    }

    /// Borrows the underlying Range client.
    #[must_use]
    pub const fn client(&self) -> &WebvgRangeClient<S> {
        &self.client
    }

    /// Mutably borrows the underlying Range client (for example to inspect or alter a test
    /// source).
    #[must_use]
    pub fn client_mut(&mut self) -> &mut WebvgRangeClient<S> {
        &mut self.client
    }

    /// Borrows the decode scheduler.
    #[must_use]
    pub const fn scheduler(&self) -> &WebvgDecodeScheduler {
        &self.scheduler
    }

    /// Mutably borrows the decode scheduler.
    #[must_use]
    pub fn scheduler_mut(&mut self) -> &mut WebvgDecodeScheduler {
        &mut self.scheduler
    }

    /// Borrows the 4 KiB page arena.
    #[must_use]
    pub const fn arena(&self) -> &WebvgPageArena {
        &self.arena
    }

    /// Mutably borrows the 4 KiB page arena.
    #[must_use]
    pub fn arena_mut(&mut self) -> &mut WebvgPageArena {
        &mut self.arena
    }

    /// Mode status codes reported by this pipeline's decode scheduler.
    #[must_use]
    pub fn status_codes(&self) -> Vec<&'static str> {
        self.scheduler.status_codes()
    }

    /// Fetches the requested `page_ids` (skipping pages already resident in the arena) via
    /// coalesced HTTP 206 Range requests and enqueues their payloads for decode.
    ///
    /// If the range source denies any request (such as returning HTTP `200`), returns
    /// [`WebvgStreamError::RangeDenied`] without enqueueing any page.
    ///
    /// # Errors
    ///
    /// Returns [`WebvgStreamError::PackUnsupportedVersion`] if an unknown `page_id` is
    /// requested, or [`WebvgStreamError::RangeDenied`] if any range fetch fails validation.
    pub fn request_pages(&mut self, page_ids: &[u32], codebook: &[u8]) -> Result<usize, WebvgStreamError> {
        let mut entries = Vec::new();
        for &page_id in page_ids {
            if self.arena.contains(page_id) {
                continue;
            }
            let &idx = self.directory_by_id.get(&page_id).ok_or_else(|| {
                WebvgStreamError::PackUnsupportedVersion {
                    detail: format!("requested unknown page_id {page_id}"),
                }
            })?;
            entries.push(self.directory[idx]);
        }
        if entries.is_empty() {
            return Ok(0);
        }
        let fetched = self.client.fetch_pages(&entries)?;
        let count = fetched.len();
        for page in fetched {
            if let Some(&idx) = self.directory_by_id.get(&page.page_id) {
                self.scheduler.enqueue(WebvgQueuedPage {
                    entry: self.directory[idx],
                    payload: page.payload,
                    codebook: codebook.to_vec(),
                });
            }
        }
        Ok(count)
    }

    /// Runs one scheduler decode turn and inserts every decoded page into the arena under
    /// `protected` at `frame`.
    ///
    /// # Errors
    ///
    /// Propagates decode errors or [`WebvgStreamError::ArenaExhausted`].
    pub fn step_decode_and_commit<D: WebvgPageDecoder>(
        &mut self,
        decoder: &D,
        frame: u64,
        protected: &WebvgProtectedSet,
    ) -> Result<(WebvgDecodeTurn, Vec<WebvgArenaInsert>), WebvgStreamError> {
        let turn = self.scheduler.step_turn(decoder)?;
        let pages: Vec<(u32, u32)> = turn
            .decoded
            .iter()
            .map(|page| (page.page_id, page.entry.decoded_bytes))
            .collect();
        let inserts = self.arena.reserve_cut(&pages, frame, protected)?;
        Ok((turn, inserts))
    }
}
