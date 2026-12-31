// SPDX-License-Identifier: MPL-2.0
//! The web content loader: transactional generation install and verified progressive streaming
//! (`docs/specs/141-web-games.md` § 5, ADR-11329).

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::WebAssetError;
use super::chunk_index::{WebChunkIndex, check_file_name};
use super::io::{WebCacheKey, WebIo, WebIoEvent, WebIoId, WebIoOp, WebPointer};

/// Default number of concurrent browser operations (HTTP requests and cache reads/writes).
pub const WEB_MAX_IN_FLIGHT_DEFAULT: u8 = 4;
/// Priority of the startup closure: above every streaming request.
pub const WEB_STARTUP_PRIORITY: u8 = u8::MAX;
/// Events drained from one operation per step, so one step's work stays bounded.
const MAX_EVENTS_PER_OP: usize = 4096;
/// The internal request handle of the startup closure (never cancelled).
const STARTUP_HANDLE: u64 = 0;

/// What an asset is for. Gameplay and collision data gate entering a cell; visual assets fall back
/// to their declared low variant.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebAssetRole {
    /// Scene, gameplay data, scripts.
    Gameplay,
    /// Collision shapes and terrain heights.
    Collision,
    /// Meshes, textures, mips and LODs.
    Visual,
    /// Sounds.
    Audio,
    /// Fonts and interface.
    Ui,
}

impl WebAssetRole {
    /// True for roles whose absence blocks entering a cell.
    #[must_use]
    pub const fn gates_cell(self) -> bool {
        matches!(self, Self::Gameplay | Self::Collision)
    }
}

/// One cooked asset as stored bytes inside a pack, with its dependencies.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebAssetEntry {
    /// Asset id (its stable text form).
    pub id: String,
    /// Pack file name ([`WebChunkIndex::file`]).
    pub pack: String,
    /// Offset of the stored bytes in the pack.
    pub offset: u64,
    /// Length of the stored bytes.
    pub len: u64,
    /// What the asset is for.
    pub role: WebAssetRole,
    /// Assets this one needs before it is usable.
    #[serde(default)]
    pub deps: Vec<String>,
    /// The lower-detail asset shown when this one cannot be fetched (visual assets).
    #[serde(default)]
    pub low_variant: Option<String>,
}

/// A streamed world cell and the assets entering it needs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebCellEntry {
    /// Cell name.
    pub name: String,
    /// Root assets of the cell (their dependency closure is the cell's).
    pub assets: Vec<String>,
}

/// How chunks are requested.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebRangeMode {
    /// HTTP `Range` requests against the pack file.
    #[default]
    Range,
    /// One request per independently fetchable chunk file (hosts without range support).
    ChunkFiles,
}

/// One content generation of a browser game: the packs, their chunk indexes, the assets, the
/// startup closure roots and the cells. The package manifest carries it (`regia.web_package/1`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebContentPlan {
    /// Game id.
    pub game_id: String,
    /// Page origin the cache is keyed by.
    pub origin: String,
    /// Build hash of this generation.
    pub build: String,
    /// Monotonic generation number.
    pub generation: u64,
    /// URL prefix of the pack directory (same origin: relative or `/`-rooted).
    pub base_url: String,
    /// How chunks are requested at start (a server that ignores `Range` switches the loader to
    /// [`WebRangeMode::ChunkFiles`]).
    pub range_mode: WebRangeMode,
    /// Concurrent operations ([`WEB_MAX_IN_FLIGHT_DEFAULT`]).
    pub max_in_flight: u8,
    /// Pack chunk indexes.
    pub packs: Vec<WebChunkIndex>,
    /// Assets.
    pub assets: Vec<WebAssetEntry>,
    /// Roots of the startup closure: first scene, its collision, minimum mips, UI, sounds.
    pub startup: Vec<String>,
    /// Streamed cells.
    pub cells: Vec<WebCellEntry>,
}

impl WebContentPlan {
    /// Checks names, ranges and references.
    ///
    /// # Errors
    ///
    /// [`WebAssetError::PlanInvalid`] naming the first problem.
    pub fn validate(&self) -> Result<(), WebAssetError> {
        let bad = |m: String| Err(WebAssetError::PlanInvalid(m));
        check_file_name(&self.game_id)?;
        check_file_name(&self.build)?;
        // A serialized origin: `scheme://host[:port]`, nothing after the authority. A path,
        // userinfo or escape in it would carry a walk out of the pack directory past the
        // base url check below, which only looks at what follows the origin.
        let origin_ok = self.origin.split_once("://").is_some_and(|(scheme, authority)| {
            !scheme.is_empty()
                && scheme
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
                && !authority.is_empty()
                && !authority.bytes().any(|b| {
                    b.is_ascii_control()
                        || b.is_ascii_whitespace()
                        || matches!(b, b'/' | b'\\' | b'?' | b'#' | b'@' | b'%')
                })
        });
        if !origin_ok {
            return bad(format!("origin {:?} is not scheme://host[:port]", self.origin));
        }
        let rel = if let Some(rest) = self.base_url.strip_prefix(&self.origin) {
            if !rest.is_empty() && !rest.starts_with('/') {
                return bad(format!("base url {:?} is not a same-origin path", self.base_url));
            }
            rest
        } else {
            self.base_url.as_str()
        };
        let bad_rel = rel.contains("://")
            || rel.starts_with("//")
            || rel.contains(':')
            || rel.contains('\\')
            || rel.contains('?')
            || rel.contains('#')
            // Fetch decodes `%2e%2e`, `.%2e` and `%2E%2E` as `..`; pack paths never need escapes.
            || rel.contains('%')
            || rel
                .bytes()
                .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
            || rel.split('/').any(|s| s == "..");
        if bad_rel {
            return bad(format!("base url {:?} is not a same-origin path", self.base_url));
        }
        if self.max_in_flight == 0 {
            return bad("max_in_flight is 0".to_owned());
        }
        let mut packs = BTreeMap::new();
        for p in &self.packs {
            p.validate()?;
            if packs.insert(p.file.as_str(), p).is_some() {
                return bad(format!("pack {} listed twice", p.file));
            }
        }
        let mut ids = BTreeSet::new();
        for a in &self.assets {
            if !ids.insert(a.id.as_str()) {
                return bad(format!("asset {} listed twice", a.id));
            }
            let Some(p) = packs.get(a.pack.as_str()) else {
                return bad(format!("asset {} names unknown pack {}", a.id, a.pack));
            };
            if a.offset.checked_add(a.len).is_none_or(|end| end > p.size) {
                return bad(format!("asset {} range leaves pack {}", a.id, a.pack));
            }
        }
        let known = |id: &str| ids.contains(id);
        for a in &self.assets {
            if a.low_variant.as_deref() == Some(a.id.as_str()) {
                return bad(format!("asset {} lists itself as low_variant", a.id));
            }
            if let Some(d) = a.deps.iter().chain(&a.low_variant).find(|d| !known(d)) {
                return bad(format!("asset {} references unknown asset {d}", a.id));
            }
        }
        if let Some(s) = self.startup.iter().find(|s| !known(s)) {
            return bad(format!("startup names unknown asset {s}"));
        }
        // The startup closure must cover at least one byte: an install with nothing to verify
        // and cache would commit the pointer at once and retire the previous generation, the
        // offline fallback, with nothing of the new one cached.
        let by_id: BTreeMap<&str, &WebAssetEntry> = self.assets.iter().map(|a| (a.id.as_str(), a)).collect();
        let mut seen = BTreeSet::new();
        let mut stack: Vec<&str> = self.startup.iter().map(String::as_str).collect();
        let mut startup_bytes = 0u64;
        while let Some(id) = stack.pop() {
            if !seen.insert(id) {
                continue;
            }
            if let Some(a) = by_id.get(id) {
                startup_bytes = startup_bytes.saturating_add(a.len);
                stack.extend(a.deps.iter().map(String::as_str));
            }
        }
        if startup_bytes == 0 {
            return bad("the startup closure covers no chunk".to_owned());
        }
        let mut cells = BTreeSet::new();
        for c in &self.cells {
            if !cells.insert(c.name.as_str()) {
                return bad(format!("cell {} listed twice", c.name));
            }
            if let Some(s) = c.assets.iter().find(|s| !known(s)) {
                return bad(format!("cell {} names unknown asset {s}", c.name));
            }
        }
        Ok(())
    }
}

/// Bytes of an asset, or of a whole cooked file, whose every chunk passed its size and BLAKE3 check. There is no public
/// constructor: a decoder or uploader that takes a `VerifiedAsset` cannot be handed unverified
/// network or cache bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedAsset {
    id: String,
    bytes: Vec<u8>,
}

impl VerifiedAsset {
    /// Asset id, or the file name of a whole cooked file.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The verified stored bytes.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Takes the bytes.
    #[must_use]
    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }
}

/// Load state of one asset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WebAssetState {
    /// Not in the plan.
    Unknown,
    /// Not requested, or requested and released.
    Idle,
    /// Requested; this many of its chunks are not verified yet.
    Pending(u32),
    /// Every chunk verified.
    Ready,
    /// A chunk failed for good.
    Failed(WebAssetError),
}

/// Loader phase.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WebLoaderPhase {
    /// Reading the installed generation pointer.
    ReadingPointer,
    /// Fetching, verifying and caching the startup closure.
    Installing,
    /// Moving the generation pointer.
    Committing,
    /// The startup closure is verified and the generation is installed; streaming continues.
    Playable,
    /// The install failed; the previously installed generation is untouched.
    Failed(WebAssetError),
}

impl WebLoaderPhase {
    /// Stable snake-case name.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ReadingPointer => "reading_pointer",
            Self::Installing => "installing",
            Self::Committing => "committing",
            Self::Playable => "playable",
            Self::Failed(_) => "failed",
        }
    }
}

/// Deterministic counters of one loader. Two runs with the same plan, IO behavior and step and
/// request sequence produce equal counters.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebLoadCounters {
    /// `request` calls (the startup closure counts as one).
    pub requests: u64,
    /// Cache reads started.
    pub cache_gets: u64,
    /// Chunks served from the cache after verification.
    pub cache_hits: u64,
    /// Cache misses.
    pub cache_misses: u64,
    /// Damaged cache entries deleted (then fetched again once).
    pub cache_evictions: u64,
    /// Cache writes that failed (quota); the chunk stays usable in memory.
    pub cache_put_failures: u64,
    /// HTTP requests started.
    pub fetches_started: u64,
    /// HTTP requests repeated after a bad body or a network error.
    pub fetch_retries: u64,
    /// Bodies refused by hash.
    pub hash_mismatches: u64,
    /// Bodies refused by length.
    pub size_mismatches: u64,
    /// Transfers aborted at their size cap.
    pub oversize_aborts: u64,
    /// Switches to chunk files because the server answered a range request with the whole file.
    pub range_ignored: u64,
    /// Chunks that were neither cached nor fetchable because the browser is offline.
    pub offline_misses: u64,
    /// Queued chunks dropped by `cancel`.
    pub cancelled_queued: u64,
    /// In-flight transfers aborted by `cancel`.
    pub cancelled_in_flight: u64,
    /// Chunks verified (from either source).
    pub chunks_verified: u64,
    /// Chunks failed for good.
    pub chunks_failed: u64,
    /// Verified bytes (progress counts these only).
    pub verified_bytes: u64,
    /// Verified bytes fetched over the network.
    pub bytes_fetched: u64,
    /// Verified bytes read from the cache.
    pub bytes_from_cache: u64,
    /// Verified chunk bytes held in memory now.
    pub resident_bytes: u64,
    /// Peak of `resident_bytes`.
    pub peak_resident_bytes: u64,
    /// Peak number of concurrent operations.
    pub peak_in_flight: u64,
    /// Generation pointer moves.
    pub commits: u64,
}

/// The loader's report for the browser agent bridge and diagnostics (`web.content_status`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebAssetStatus {
    /// [`WebLoaderPhase::as_str`].
    pub phase: String,
    /// Error code when the phase is `failed`.
    pub error: Option<String>,
    /// Build hash of this plan.
    pub build: String,
    /// Generation number of this plan.
    pub generation: u64,
    /// The generation installed before this loader started (still playable after a failure).
    pub previous: Option<WebPointer>,
    /// Startup closure bytes.
    pub startup_bytes: u64,
    /// Startup closure chunks not verified and cached yet.
    pub startup_chunks_pending: u32,
    /// Current chunk request mode.
    pub range_mode: WebRangeMode,
    /// Failed chunks as `(pack, chunk, code)`.
    pub failed: Vec<(String, u32, String)>,
    /// Counters.
    pub counters: WebLoadCounters,
}

/// A streaming request; pass it to [`WebAssetLoader::cancel`] to release it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WebRequestHandle(u64);

type ChunkKey = (u32, u32);

#[derive(Debug, Default)]
enum Stage {
    #[default]
    Idle,
    Queued,
    Busy,
    Verified,
    Failed(WebAssetError),
}

#[derive(Debug, Default)]
struct ChunkSlot {
    stage: Stage,
    interest: u32,
    priority: u8,
    seq: u64,
    net_retry_used: bool,
    cached: bool,
    put_failed: bool,
    put_pending: bool,
    bytes: Option<Arc<[u8]>>,
}

#[derive(Debug)]
enum Op {
    Get {
        key: ChunkKey,
        acc: Vec<u8>,
    },
    Fetch {
        key: ChunkKey,
        acc: Vec<u8>,
        url: String,
        ranged: bool,
    },
    Put {
        key: ChunkKey,
    },
}

#[derive(Debug)]
enum Control {
    Read,
    Swap,
}

/// Installs one content generation transactionally, then streams its assets. Drive it with
/// [`Self::step`] once per frame.
#[derive(Debug)]
pub struct WebAssetLoader {
    plan: WebContentPlan,
    asset_index: BTreeMap<String, usize>,
    range_mode: WebRangeMode,
    phase: WebLoaderPhase,
    previous: Option<WebPointer>,
    already_installed: bool,
    control: Option<(WebIoId, Control)>,
    slots: BTreeMap<ChunkKey, ChunkSlot>,
    queue: BTreeSet<(Reverse<u8>, u64, ChunkKey)>,
    ops: BTreeMap<WebIoId, Op>,
    background: BTreeSet<WebIoId>,
    handles: BTreeMap<u64, Vec<ChunkKey>>,
    next_handle: u64,
    next_seq: u64,
    startup_bytes: u64,
    counters: WebLoadCounters,
}

impl WebAssetLoader {
    /// Validates `plan`, reads the installed generation pointer and queues the startup closure.
    ///
    /// # Errors
    ///
    /// [`WebAssetError::PlanInvalid`] for a malformed plan.
    pub fn new(plan: WebContentPlan, io: &mut dyn WebIo) -> Result<Self, WebAssetError> {
        plan.validate()?;
        let asset_index = plan
            .assets
            .iter()
            .enumerate()
            .map(|(i, a)| (a.id.clone(), i))
            .collect();
        let mut loader = Self {
            range_mode: plan.range_mode,
            plan,
            asset_index,
            phase: WebLoaderPhase::ReadingPointer,
            previous: None,
            already_installed: false,
            control: None,
            slots: BTreeMap::new(),
            queue: BTreeSet::new(),
            ops: BTreeMap::new(),
            background: BTreeSet::new(),
            handles: BTreeMap::new(),
            next_handle: STARTUP_HANDLE + 1,
            next_seq: 0,
            startup_bytes: 0,
            counters: WebLoadCounters::default(),
        };
        let roots = loader.plan.startup.clone();
        let chunks = loader.closure_chunks(&roots)?;
        if chunks.is_empty() {
            return Err(WebAssetError::PlanInvalid(
                "the startup closure covers no chunk".to_owned(),
            ));
        }
        loader.startup_bytes = chunks.iter().map(|k| loader.chunk_len(*k)).sum();
        loader.add_interest(STARTUP_HANDLE, chunks, WEB_STARTUP_PRIORITY);
        let id = io.start(WebIoOp::ReadPointer {
            game_id: loader.plan.game_id.clone(),
            origin: loader.plan.origin.clone(),
        });
        loader.control = Some((id, Control::Read));
        Ok(loader)
    }

    /// The plan.
    #[must_use]
    pub fn plan(&self) -> &WebContentPlan {
        &self.plan
    }

    /// Current phase.
    #[must_use]
    pub fn phase(&self) -> &WebLoaderPhase {
        &self.phase
    }

    /// True once the startup closure is verified and cached and the generation pointer moved.
    #[must_use]
    pub fn is_playable(&self) -> bool {
        self.phase == WebLoaderPhase::Playable
    }

    /// The generation installed before this loader started. After a failed install the host keeps
    /// (or restarts) that generation: its cache entries were never touched.
    #[must_use]
    pub fn previous_generation(&self) -> Option<&WebPointer> {
        self.previous.as_ref()
    }

    /// Current chunk request mode.
    #[must_use]
    pub fn range_mode(&self) -> WebRangeMode {
        self.range_mode
    }

    /// Counters.
    #[must_use]
    pub fn counters(&self) -> &WebLoadCounters {
        &self.counters
    }

    /// Requests the dependency closure of `ids` at `priority` (higher first; ties in request
    /// order). Requests made before the generation is playable wait behind the startup closure.
    ///
    /// # Errors
    ///
    /// [`WebAssetError::UnknownAsset`] for an id not in the plan.
    pub fn request(&mut self, ids: &[&str], priority: u8) -> Result<WebRequestHandle, WebAssetError> {
        let roots: Vec<String> = ids.iter().map(|s| (*s).to_owned()).collect();
        let chunks = self.closure_chunks(&roots)?;
        let handle = self.next_handle;
        self.next_handle += 1;
        self.add_interest(handle, chunks, priority.min(WEB_STARTUP_PRIORITY - 1));
        Ok(WebRequestHandle(handle))
    }

    /// Requests every chunk of the shipped cooked file `file` at `priority`, for
    /// [`Self::take_verified_pack`].
    ///
    /// # Errors
    ///
    /// [`WebAssetError::UnknownAsset`] for a file not in the plan.
    pub fn request_pack(&mut self, file: &str, priority: u8) -> Result<WebRequestHandle, WebAssetError> {
        let chunks = self.pack_chunks(file)?;
        let handle = self.next_handle;
        self.next_handle += 1;
        self.add_interest(handle, chunks, priority.min(WEB_STARTUP_PRIORITY - 1));
        Ok(WebRequestHandle(handle))
    }

    /// Releases a request: chunks no other request wants are dropped from the queue, aborted in
    /// flight, or (verified) released from memory. Unknown handles are ignored.
    pub fn cancel(&mut self, handle: WebRequestHandle, io: &mut dyn WebIo) {
        let Some(chunks) = self.handles.remove(&handle.0) else {
            return;
        };
        for key in chunks {
            let Some(slot) = self.slots.get_mut(&key) else {
                continue;
            };
            slot.interest = slot.interest.saturating_sub(1);
            if slot.interest > 0 {
                continue;
            }
            match slot.stage {
                Stage::Queued => {
                    self.queue.remove(&(Reverse(slot.priority), slot.seq, key));
                    slot.stage = Stage::Idle;
                    self.counters.cancelled_queued += 1;
                }
                Stage::Busy => {
                    let found = self
                        .ops
                        .iter()
                        .find(|(_, op)| matches!(op, Op::Get { key: k, .. } | Op::Fetch { key: k, .. } if *k == key))
                        .map(|(id, _)| *id);
                    if let Some(id) = found {
                        io.abort(id);
                        self.ops.remove(&id);
                    }
                    slot.stage = Stage::Idle;
                    slot.net_retry_used = false;
                    self.counters.cancelled_in_flight += 1;
                }
                Stage::Verified if !slot.put_pending => {
                    if let Some(b) = slot.bytes.take() {
                        self.counters.resident_bytes -= b.len() as u64;
                    }
                    slot.put_failed = false;
                    slot.stage = Stage::Idle;
                }
                _ => {}
            }
        }
    }

    /// Load state of one asset.
    #[must_use]
    pub fn asset_state(&self, id: &str) -> WebAssetState {
        match self.asset_index.get(id) {
            Some(&i) => self.chunks_state(self.asset_chunks(i)),
            None => WebAssetState::Unknown,
        }
    }

    /// Load state of a whole cooked file.
    #[must_use]
    pub fn pack_state(&self, file: &str) -> WebAssetState {
        self.pack_chunks(file)
            .map_or(WebAssetState::Unknown, |chunks| self.chunks_state(chunks))
    }

    fn chunks_state(&self, chunks: Vec<ChunkKey>) -> WebAssetState {
        let mut pending = 0u32;
        let mut requested = false;
        for key in chunks {
            match self.slots.get(&key).map(|s| &s.stage) {
                Some(Stage::Failed(e)) => return WebAssetState::Failed(e.clone()),
                Some(Stage::Verified) => requested = true,
                Some(Stage::Queued | Stage::Busy) => {
                    requested = true;
                    pending += 1;
                }
                Some(Stage::Idle) | None => pending += 1,
            }
        }
        match (requested, pending) {
            (_, 0) => WebAssetState::Ready,
            (false, _) => WebAssetState::Idle,
            (true, n) => WebAssetState::Pending(n),
        }
    }

    /// The verified bytes of a ready asset, assembled from its verified chunks.
    ///
    /// # Errors
    ///
    /// [`WebAssetError::UnknownAsset`], the chunk failure of a failed asset, or
    /// [`WebAssetError::PlanInvalid`] when the asset is not ready yet.
    pub fn take_verified(&self, id: &str) -> Result<VerifiedAsset, WebAssetError> {
        let Some(&i) = self.asset_index.get(id) else {
            return Err(WebAssetError::UnknownAsset(id.to_owned()));
        };
        match self.asset_state(id) {
            WebAssetState::Ready => {}
            WebAssetState::Failed(e) => return Err(e),
            _ => return Err(WebAssetError::PlanInvalid(format!("{id} is not verified yet"))),
        }
        let a = &self.plan.assets[i];
        let want = a.offset..a.offset + a.len;
        let mut bytes = Vec::with_capacity(usize::try_from(a.len).unwrap_or(0));
        for key in self.asset_chunks(i) {
            let range = self.chunk_range(key);
            let Some(chunk) = self.slots.get(&key).and_then(|s| s.bytes.as_ref()) else {
                return Err(WebAssetError::PlanInvalid(format!(
                    "{id}: chunk {} was released",
                    key.1
                )));
            };
            let start = want.start.max(range.start) - range.start;
            let end = want.end.min(range.end) - range.start;
            bytes.extend_from_slice(&chunk[start as usize..end as usize]);
        }
        Ok(VerifiedAsset {
            id: id.to_owned(),
            bytes,
        })
    }

    /// The cooked file `file`, joined from its verified chunks and checked against its whole-file
    /// hash. A `.fpak` opens with [`crate::pak::PakReader::from_bytes`], as a native one does. Cancel
    /// the request afterwards to release the chunks.
    ///
    /// # Errors
    ///
    /// [`WebAssetError::UnknownAsset`], the chunk failure of a failed file, or
    /// [`WebAssetError::PlanInvalid`] when the file is not ready yet.
    pub fn take_verified_pack(&self, file: &str) -> Result<VerifiedAsset, WebAssetError> {
        let chunks = self.pack_chunks(file)?;
        match self.chunks_state(chunks.clone()) {
            WebAssetState::Ready => {}
            WebAssetState::Failed(e) => return Err(e),
            _ => return Err(WebAssetError::PlanInvalid(format!("{file} is not verified yet"))),
        }
        let held: Vec<&[u8]> = chunks
            .iter()
            .filter_map(|key| self.slots.get(key)?.bytes.as_deref())
            .collect();
        let bytes = self.plan.packs[self.pack_index(file) as usize].join_chunks(held)?;
        Ok(VerifiedAsset {
            id: file.to_owned(),
            bytes,
        })
    }

    /// Whether a cell can be entered: every gameplay and collision asset of its closure verified.
    ///
    /// # Errors
    ///
    /// [`WebAssetError::CellBlocked`] listing the missing ones (pending or failed);
    /// [`WebAssetError::PlanInvalid`] for an unknown cell.
    pub fn cell_entry(&self, cell: &str) -> Result<(), WebAssetError> {
        let Some(c) = self.plan.cells.iter().find(|c| c.name == cell) else {
            return Err(WebAssetError::PlanInvalid(format!("no cell {cell}")));
        };
        let closure = self.closure(&c.assets)?;
        let missing: Vec<String> = closure
            .into_iter()
            .map(|i| &self.plan.assets[i])
            .filter(|a| a.role.gates_cell() && self.asset_state(&a.id) != WebAssetState::Ready)
            .map(|a| a.id.clone())
            .collect();
        if missing.is_empty() {
            Ok(())
        } else {
            Err(WebAssetError::CellBlocked {
                cell: cell.to_owned(),
                missing,
            })
        }
    }

    /// The asset to show for visual asset `id`: itself when ready, its declared low variant when
    /// `id` failed and the low variant is ready, otherwise none (keep what is visible).
    #[must_use]
    pub fn resolve_visual(&self, id: &str) -> Option<String> {
        match self.asset_state(id) {
            WebAssetState::Ready => Some(id.to_owned()),
            WebAssetState::Failed(_) => {
                let low = self
                    .asset_index
                    .get(id)
                    .and_then(|&i| self.plan.assets[i].low_variant.clone())?;
                (self.asset_state(&low) == WebAssetState::Ready).then_some(low)
            }
            _ => None,
        }
    }

    /// Status report.
    #[must_use]
    pub fn status(&self) -> WebAssetStatus {
        let failed = self
            .slots
            .iter()
            .filter_map(|(k, s)| match &s.stage {
                Stage::Failed(e) => Some((
                    self.plan.packs[k.0 as usize].file.clone(),
                    k.1,
                    e.code().to_owned(),
                )),
                _ => None,
            })
            .collect();
        WebAssetStatus {
            phase: self.phase.as_str().to_owned(),
            error: match &self.phase {
                WebLoaderPhase::Failed(e) => Some(e.code().to_owned()),
                _ => None,
            },
            build: self.plan.build.clone(),
            generation: self.plan.generation,
            previous: self.previous.clone(),
            startup_bytes: self.startup_bytes,
            startup_chunks_pending: self.startup_pending(),
            range_mode: self.range_mode,
            failed,
            counters: self.counters.clone(),
        }
    }

    /// Advances every operation: drains finished events, verifies bodies, moves the phase and
    /// starts queued chunks up to the concurrency limit. Call once per frame.
    pub fn step(&mut self, io: &mut dyn WebIo) {
        let _span = tracing::trace_span!(target: "regia_asset", "web_asset_step").entered();
        self.drive_control(io);
        let ids: Vec<WebIoId> = self.ops.keys().copied().collect();
        for id in ids {
            self.drive_op(io, id);
        }
        let bg: Vec<WebIoId> = self.background.iter().copied().collect();
        for id in bg {
            if !matches!(io.poll(id), WebIoEvent::Pending) {
                self.background.remove(&id);
            }
        }
        self.advance_phase(io);
        if matches!(
            self.phase,
            WebLoaderPhase::Installing | WebLoaderPhase::Committing | WebLoaderPhase::Playable
        ) {
            while self.ops.len() < usize::from(self.plan.max_in_flight) {
                let Some(entry) = self.queue.pop_first() else {
                    break;
                };
                self.start_get(io, entry.2);
            }
        }
    }

    // ---- internals ----

    fn closure(&self, roots: &[String]) -> Result<Vec<usize>, WebAssetError> {
        let mut seen = BTreeSet::new();
        let mut stack = Vec::new();
        for r in roots {
            let Some(&i) = self.asset_index.get(r) else {
                return Err(WebAssetError::UnknownAsset(r.clone()));
            };
            stack.push(i);
        }
        while let Some(i) = stack.pop() {
            if !seen.insert(i) {
                continue;
            }
            for d in &self.plan.assets[i].deps {
                if let Some(&j) = self.asset_index.get(d) {
                    stack.push(j);
                }
            }
        }
        Ok(seen.into_iter().collect())
    }

    fn pack_index(&self, file: &str) -> u32 {
        self.plan
            .packs
            .iter()
            .position(|p| p.file == file)
            .and_then(|i| u32::try_from(i).ok())
            .unwrap_or(0)
    }

    fn asset_chunks(&self, i: usize) -> Vec<ChunkKey> {
        let a = &self.plan.assets[i];
        let p = self.pack_index(&a.pack);
        let range = a.offset..a.offset + a.len;
        self.plan.packs[p as usize]
            .chunks_covering(&range)
            .map(|r| r.map(|c| (p, c)).collect())
            .unwrap_or_default()
    }

    fn pack_chunks(&self, file: &str) -> Result<Vec<ChunkKey>, WebAssetError> {
        let Some(pack) = self.plan.packs.iter().find(|p| p.file == file) else {
            return Err(WebAssetError::UnknownAsset(file.to_owned()));
        };
        let p = self.pack_index(file);
        Ok((0..pack.chunk_count()).map(|c| (p, c)).collect())
    }

    fn closure_chunks(&self, roots: &[String]) -> Result<Vec<ChunkKey>, WebAssetError> {
        let mut set = BTreeSet::new();
        for i in self.closure(roots)? {
            set.extend(self.asset_chunks(i));
        }
        Ok(set.into_iter().collect())
    }

    fn chunk_range(&self, key: ChunkKey) -> Range<u64> {
        self.plan.packs[key.0 as usize].chunk_range(key.1).unwrap_or(0..0)
    }

    fn chunk_len(&self, key: ChunkKey) -> u64 {
        self.plan.packs[key.0 as usize].chunk_len(key.1)
    }

    fn add_interest(&mut self, handle: u64, chunks: Vec<ChunkKey>, priority: u8) {
        self.counters.requests += 1;
        let seq = self.next_seq;
        self.next_seq += 1;
        for &key in &chunks {
            let slot = self.slots.entry(key).or_default();
            slot.interest += 1;
            // A transient failure (offline, network error) is retried by a later request; hash,
            // size, status and cap failures stay failed for this generation.
            if let Stage::Failed(WebAssetError::OfflineMiss { .. } | WebAssetError::FetchFailed { .. }) =
                slot.stage
            {
                slot.stage = Stage::Idle;
                slot.net_retry_used = false;
            }
            match slot.stage {
                Stage::Idle => {
                    slot.stage = Stage::Queued;
                    slot.priority = priority;
                    slot.seq = seq;
                    self.queue.insert((Reverse(priority), seq, key));
                }
                Stage::Queued if priority > slot.priority => {
                    self.queue.remove(&(Reverse(slot.priority), slot.seq, key));
                    slot.priority = priority;
                    slot.seq = seq;
                    self.queue.insert((Reverse(priority), seq, key));
                }
                _ => {}
            }
        }
        self.handles.insert(handle, chunks);
    }

    fn cache_key(&self, key: ChunkKey) -> WebCacheKey {
        WebCacheKey {
            game_id: self.plan.game_id.clone(),
            origin: self.plan.origin.clone(),
            generation: self.plan.generation,
            build: self.plan.build.clone(),
            path: self.plan.packs[key.0 as usize].chunk_file_name(key.1),
        }
    }

    fn note_in_flight(&mut self) {
        self.counters.peak_in_flight = self.counters.peak_in_flight.max(self.ops.len() as u64);
    }

    fn start_get(&mut self, io: &mut dyn WebIo, key: ChunkKey) {
        let id = io.start(WebIoOp::CacheGet {
            key: self.cache_key(key),
        });
        self.counters.cache_gets += 1;
        self.ops.insert(id, Op::Get { key, acc: Vec::new() });
        if let Some(s) = self.slots.get_mut(&key) {
            s.stage = Stage::Busy;
        }
        self.note_in_flight();
    }

    fn start_fetch(&mut self, io: &mut dyn WebIo, key: ChunkKey) {
        let pack = &self.plan.packs[key.0 as usize];
        let base = &self.plan.base_url;
        let sep = if base.is_empty() || base.ends_with('/') {
            ""
        } else {
            "/"
        };
        let (url, range) = match self.range_mode {
            WebRangeMode::Range => (format!("{base}{sep}{}", pack.file), pack.chunk_range(key.1)),
            WebRangeMode::ChunkFiles => (format!("{base}{sep}{}", pack.chunk_file_name(key.1)), None),
        };
        let ranged = range.is_some();
        let id = io.start(WebIoOp::Fetch {
            url: url.clone(),
            range,
            max_bytes: pack.chunk_len(key.1),
        });
        self.counters.fetches_started += 1;
        self.ops.insert(
            id,
            Op::Fetch {
                key,
                acc: Vec::new(),
                url,
                ranged,
            },
        );
        if let Some(s) = self.slots.get_mut(&key) {
            s.stage = Stage::Busy;
        }
        self.note_in_flight();
    }

    fn fail(&mut self, key: ChunkKey, err: WebAssetError) {
        if let Some(s) = self.slots.get_mut(&key) {
            s.stage = Stage::Failed(err);
            self.counters.chunks_failed += 1;
        }
    }

    /// A body failed verification or the network failed: fetch once more, then fail for good.
    fn retry_or_fail(&mut self, io: &mut dyn WebIo, key: ChunkKey, err: WebAssetError) {
        let retry = self
            .slots
            .get_mut(&key)
            .is_some_and(|s| !std::mem::replace(&mut s.net_retry_used, true));
        if retry {
            self.counters.fetch_retries += 1;
            self.start_fetch(io, key);
        } else {
            self.fail(key, err);
        }
    }

    fn verified(&mut self, io: &mut dyn WebIo, key: ChunkKey, bytes: Vec<u8>, from_cache: bool) {
        let len = bytes.len() as u64;
        let ck = (!from_cache).then(|| self.cache_key(key));
        let Some(s) = self.slots.get_mut(&key) else { return };
        s.stage = Stage::Verified;
        s.net_retry_used = false;
        self.counters.chunks_verified += 1;
        self.counters.verified_bytes += len;
        self.counters.resident_bytes += len;
        self.counters.peak_resident_bytes = self
            .counters
            .peak_resident_bytes
            .max(self.counters.resident_bytes);
        if from_cache {
            s.cached = true;
            self.counters.cache_hits += 1;
            self.counters.bytes_from_cache += len;
            s.bytes = Some(bytes.into());
        } else {
            self.counters.bytes_fetched += len;
            let shared: Arc<[u8]> = bytes.into();
            s.bytes = Some(shared.clone());
            s.put_pending = true;
            if let Some(ck) = ck {
                let id = io.start(WebIoOp::CachePut {
                    key: ck,
                    bytes: shared.to_vec(),
                });
                self.ops.insert(id, Op::Put { key });
                self.note_in_flight();
            }
        }
    }

    fn drive_control(&mut self, io: &mut dyn WebIo) {
        let Some((id, kind)) = self.control.take() else {
            return;
        };
        let event = io.poll(id);
        match (kind, event) {
            (kind, WebIoEvent::Pending) => self.control = Some((id, kind)),
            (Control::Read, WebIoEvent::Pointer(p)) => {
                let plan = (self.plan.generation, self.plan.build.as_str());
                let stale = match &p {
                    Some(cur) if cur.generation == plan.0 && cur.build == plan.1 => {
                        self.already_installed = true;
                        self.phase = WebLoaderPhase::Installing;
                        false
                    }
                    Some(cur) if cur.generation >= plan.0 => true,
                    _ => {
                        self.phase = WebLoaderPhase::Installing;
                        false
                    }
                };
                self.previous = p;
                if stale {
                    let err = self.stale();
                    self.fail_phase(io, err);
                }
            }
            (Control::Swap, WebIoEvent::Done) => {
                self.counters.commits += 1;
                self.phase = WebLoaderPhase::Playable;
            }
            (Control::Swap, WebIoEvent::Conflict(cur)) => {
                // Another tab moved the pointer since it was read. Its move decides what this one does.
                let moved = cur != self.previous;
                let plan = (self.plan.generation, self.plan.build.as_str());
                let installed = cur
                    .as_ref()
                    .is_some_and(|c| (c.generation, c.build.as_str()) == plan);
                let newer_plan = cur.as_ref().is_none_or(|c| c.generation < plan.0);
                self.previous = cur;
                if installed {
                    self.already_installed = true;
                    self.phase = WebLoaderPhase::Playable;
                } else if newer_plan && moved {
                    self.start_swap(io);
                } else {
                    let err = self.stale();
                    self.fail_phase(io, err);
                }
            }
            (_, WebIoEvent::Failed { reason, .. }) => {
                self.fail_phase(
                    io,
                    WebAssetError::StorageFailed(format!("generation pointer: {reason}")),
                );
            }
            (_, other) => {
                self.fail_phase(
                    io,
                    WebAssetError::StorageFailed(format!("generation pointer: unexpected {other:?}")),
                );
            }
        }
    }

    fn fail_phase(&mut self, io: &mut dyn WebIo, err: WebAssetError) {
        self.phase = WebLoaderPhase::Failed(err);
        let active: Vec<WebIoId> = self.ops.keys().copied().collect();
        for id in active {
            io.abort(id);
        }
        self.ops.clear();
        self.queue.clear();
        for slot in self.slots.values_mut() {
            slot.put_pending = false;
            if matches!(slot.stage, Stage::Busy | Stage::Queued) {
                slot.stage = Stage::Idle;
                slot.net_retry_used = false;
            }
        }
    }

    fn stale(&self) -> WebAssetError {
        WebAssetError::GenerationStale {
            plan: self.plan.generation,
            build: self.plan.build.clone(),
        }
    }

    fn startup_pending(&self) -> u32 {
        let Some(chunks) = self.handles.get(&STARTUP_HANDLE) else {
            return 0;
        };
        let n = chunks
            .iter()
            .filter(|k| {
                self.slots
                    .get(k)
                    .is_none_or(|s| !matches!(s.stage, Stage::Verified) || !s.cached)
            })
            .count();
        u32::try_from(n).unwrap_or(u32::MAX)
    }

    fn advance_phase(&mut self, io: &mut dyn WebIo) {
        if self.phase != WebLoaderPhase::Installing {
            return;
        }
        let Some(chunks) = self.handles.get(&STARTUP_HANDLE) else {
            return;
        };
        let mut all_done = true;
        let mut failure = None;
        for k in chunks {
            let Some(s) = self.slots.get(k) else {
                all_done = false;
                continue;
            };
            match &s.stage {
                Stage::Failed(e) => {
                    failure = Some(e.clone());
                    break;
                }
                Stage::Verified if s.put_failed => {
                    let file = &self.plan.packs[k.0 as usize].file;
                    failure = Some(WebAssetError::StorageFailed(format!(
                        "{file} chunk {} could not be cached; the startup closure must be cached before the generation installs",
                        k.1
                    )));
                    break;
                }
                Stage::Verified if s.cached => {}
                _ => all_done = false,
            }
        }
        if let Some(err) = failure {
            self.fail_phase(io, err);
            return;
        }
        if !all_done {
            return;
        }
        if self.already_installed {
            self.phase = WebLoaderPhase::Playable;
            return;
        }
        self.start_swap(io);
    }

    /// Asks for the pointer to move from the generation last seen to the planned one.
    fn start_swap(&mut self, io: &mut dyn WebIo) {
        let id = io.start(WebIoOp::SwapPointer {
            game_id: self.plan.game_id.clone(),
            origin: self.plan.origin.clone(),
            expected: self.previous.clone(),
            new: WebPointer {
                generation: self.plan.generation,
                build: self.plan.build.clone(),
            },
        });
        self.control = Some((id, Control::Swap));
        self.phase = WebLoaderPhase::Committing;
    }

    fn drive_op(&mut self, io: &mut dyn WebIo, id: WebIoId) {
        for _ in 0..MAX_EVENTS_PER_OP {
            let Some(op) = self.ops.remove(&id) else { return };
            let event = io.poll(id);
            if matches!(event, WebIoEvent::Pending) {
                self.ops.insert(id, op);
                return;
            }
            if let Some(op) = self.handle(io, id, op, event) {
                self.ops.insert(id, op);
            } else {
                return;
            }
        }
    }

    /// Handles one event; returns the op when it continues.
    fn handle(&mut self, io: &mut dyn WebIo, id: WebIoId, op: Op, event: WebIoEvent) -> Option<Op> {
        match op {
            Op::Get { key, mut acc } => {
                let cap = self.chunk_len(key);
                match event {
                    WebIoEvent::Data(d) => {
                        if acc.len() as u64 + d.len() as u64 > cap {
                            io.abort(id);
                            self.damaged_cache(io, key);
                            return None;
                        }
                        acc.extend_from_slice(&d);
                        Some(Op::Get { key, acc })
                    }
                    WebIoEvent::Done => {
                        match self.plan.packs[key.0 as usize].verify_chunk(key.1, &acc) {
                            Ok(()) => self.verified(io, key, acc, true),
                            Err(_) => self.damaged_cache(io, key),
                        }
                        None
                    }
                    // A host that forwards the cached Response's status: a 2xx head is followed by
                    // the body (unless Content-Length already exceeds the chunk cap); anything else
                    // is a miss.
                    WebIoEvent::Head {
                        status,
                        content_length,
                        ..
                    } if (200..300).contains(&status) => {
                        if content_length.is_some_and(|n| n > cap) {
                            io.abort(id);
                            self.damaged_cache(io, key);
                            return None;
                        }
                        Some(Op::Get { key, acc })
                    }
                    other => {
                        // A miss, or a storage read error: the network is the source of truth. An
                        // event that does not end the operation (a non-2xx head, or a stray
                        // pointer/conflict event) also aborts it, so the host never keeps it open.
                        if !matches!(other, WebIoEvent::Miss | WebIoEvent::Failed { .. }) {
                            io.abort(id);
                        }
                        self.counters.cache_misses += 1;
                        self.start_fetch(io, key);
                        None
                    }
                }
            }
            Op::Fetch {
                key,
                mut acc,
                url,
                ranged,
            } => {
                let cap = self.chunk_len(key);
                match event {
                    WebIoEvent::Head {
                        status,
                        content_length,
                        content_range,
                    } => {
                        if ranged && status == 200 {
                            // The server ignored `Range`: never download the whole pack as a
                            // substitute. Switch to independently fetchable chunk files.
                            io.abort(id);
                            if self.range_mode == WebRangeMode::Range {
                                self.counters.range_ignored += 1;
                                self.range_mode = WebRangeMode::ChunkFiles;
                            }
                            self.start_fetch(io, key);
                            return None;
                        }
                        let want = if ranged { 206 } else { 200 };
                        if status != want {
                            io.abort(id);
                            let err = WebAssetError::FetchStatus { url, status };
                            if status >= 500 {
                                self.retry_or_fail(io, key, err);
                            } else {
                                self.fail(key, err);
                            }
                            return None;
                        }
                        if ranged {
                            let r = self.chunk_range(key);
                            let pack_size = self.plan.packs[key.0 as usize].size;
                            if content_range.is_none_or(|(s, e, total)| {
                                s != r.start || e != r.end || (total != 0 && total != pack_size)
                            }) {
                                io.abort(id);
                                self.fail(key, WebAssetError::FetchStatus { url, status });
                                return None;
                            }
                        }
                        if content_length.is_some_and(|n| n > cap) {
                            io.abort(id);
                            self.counters.oversize_aborts += 1;
                            self.fail(key, WebAssetError::TooLarge { url, cap });
                            return None;
                        }
                        Some(Op::Fetch {
                            key,
                            acc,
                            url,
                            ranged,
                        })
                    }
                    WebIoEvent::Data(d) => {
                        if acc.len() as u64 + d.len() as u64 > cap {
                            io.abort(id);
                            self.counters.oversize_aborts += 1;
                            self.fail(key, WebAssetError::TooLarge { url, cap });
                            return None;
                        }
                        acc.extend_from_slice(&d);
                        Some(Op::Fetch {
                            key,
                            acc,
                            url,
                            ranged,
                        })
                    }
                    WebIoEvent::Done => {
                        match self.plan.packs[key.0 as usize].verify_chunk(key.1, &acc) {
                            Ok(()) => self.verified(io, key, acc, false),
                            Err(e) => {
                                if matches!(e, WebAssetError::SizeMismatch { .. }) {
                                    self.counters.size_mismatches += 1;
                                } else {
                                    self.counters.hash_mismatches += 1;
                                }
                                self.retry_or_fail(io, key, e);
                            }
                        }
                        None
                    }
                    WebIoEvent::Failed { offline: true, .. } => {
                        self.counters.offline_misses += 1;
                        let file = self.plan.packs[key.0 as usize].file.clone();
                        self.fail(key, WebAssetError::OfflineMiss { file, chunk: key.1 });
                        None
                    }
                    WebIoEvent::Failed { reason, .. } => {
                        self.retry_or_fail(io, key, WebAssetError::FetchFailed { url, reason });
                        None
                    }
                    other => {
                        io.abort(id);
                        let reason = format!("unexpected {other:?}");
                        self.retry_or_fail(io, key, WebAssetError::FetchFailed { url, reason });
                        None
                    }
                }
            }
            Op::Put { key } => {
                if let Some(s) = self.slots.get_mut(&key) {
                    s.put_pending = false;
                    if matches!(event, WebIoEvent::Done) {
                        s.cached = true;
                    } else {
                        s.put_failed = true;
                        self.counters.cache_put_failures += 1;
                    }
                    // Released while its cache write was in flight: drop it from memory now.
                    if s.interest == 0
                        && matches!(s.stage, Stage::Verified)
                        && let Some(b) = s.bytes.take()
                    {
                        self.counters.resident_bytes -= b.len() as u64;
                        s.put_failed = false;
                        s.stage = Stage::Idle;
                    }
                }
                None
            }
        }
    }

    /// A cached entry failed its size/hash check: delete it and fetch the chunk once from the
    /// network (offline, that is an explicit offline miss).
    fn damaged_cache(&mut self, io: &mut dyn WebIo, key: ChunkKey) {
        self.counters.cache_evictions += 1;
        let del = io.start(WebIoOp::CacheDelete {
            key: self.cache_key(key),
        });
        self.background.insert(del);
        self.start_fetch(io, key);
    }
}

/// Keeps the visible resource of each slot (a mesh LOD, a texture) until its replacement is
/// verified **and** uploaded; a failed replacement leaves the visible one in place.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WebResidency {
    visible: BTreeMap<String, String>,
    pending: BTreeMap<String, String>,
}

impl WebResidency {
    /// Starts replacing `slot` with `asset`. The visible asset stays.
    pub fn propose(&mut self, slot: &str, asset: &str) {
        self.pending.insert(slot.to_owned(), asset.to_owned());
    }

    /// The host uploaded `asset` (verified bytes) to the GPU: it becomes visible if it is still the
    /// pending replacement of `slot`. Returns whether the slot switched.
    pub fn confirm_upload(&mut self, slot: &str, asset: &VerifiedAsset) -> bool {
        if self.pending.get(slot).is_some_and(|p| p == asset.id()) {
            self.pending.remove(slot);
            self.visible.insert(slot.to_owned(), asset.id().to_owned());
            true
        } else {
            false
        }
    }

    /// The replacement failed (fetch, verification or upload): keep the visible asset.
    pub fn abandon(&mut self, slot: &str) {
        self.pending.remove(slot);
    }

    /// The visible asset of `slot`.
    #[must_use]
    pub fn visible(&self, slot: &str) -> Option<&str> {
        self.visible.get(slot).map(String::as_str)
    }

    /// The pending replacement of `slot`.
    #[must_use]
    pub fn pending(&self, slot: &str) -> Option<&str> {
        self.pending.get(slot).map(String::as_str)
    }
}
