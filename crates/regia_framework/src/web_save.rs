// SPDX-License-Identifier: MPL-2.0
//! Browser save storage (`docs/specs/141-web-games.md` § 8, ADR-11335).
//!
//! Browsers give a page origin-scoped, quota-limited, evictable storage with asynchronous APIs
//! only: the Origin Private File System (OPFS) for blobs where it exists, and IndexedDB, whose
//! transactions are the only atomic step. This module keeps a save slot crash-safe on top of
//! them without assuming an atomic rename or a synchronous OPFS handle on the main thread:
//!
//! 1. **Blob first.** A commit writes the save's bytes (the unchanged [`SaveGame::encode`]
//!    container) to a *new* blob named by slot, generation and writing tab, waits for the
//!    write to close, and reads it back to check its length and BLAKE3 hash.
//! 2. **Pointer second.** One compare-and-swap of a small generation pointer record (an
//!    IndexedDB readwrite transaction in the browser) makes the new generation current. The
//!    pointer keeps the previous generation, so a damaged current copy loads the previous one
//!    (the browser analogue of the file storage's `.prev`, ADR-3102).
//! 3. **Readers trust only the pointer.** A blob no pointer names is never loaded, and a named
//!    blob loads only when its length and hash match the pointer.
//!
//! An interrupted write, a quota refusal or a lost race leaves the last committed generation
//! untouched. Blobs that can never become current (generation not above the slot's pointer)
//! are collected in bounded batches ([`WebSaveStore::collect_orphans`]). A tab must hold the
//! writer lease (a record swapped in the same transaction store) to commit, so two tabs of the
//! same game take turns instead of overwriting each other; the pointer swap still refuses a
//! commit based on a stale pointer even if the lease was lost while the tab was frozen.
//!
//! The backend is injected ([`WebSaveBackend`]): the browser implementation lives behind
//! `cfg(target_arch = "wasm32")`, and [`MemoryWebSaveBackend`] is a deterministic stand-in with
//! fault injection (interruption, torn write, quota, checksum damage) for tests.
//!
//! [`WebSaveStorage`] adapts the asynchronous store to the synchronous [`SaveStorage`] trait the
//! save flow uses: reads come from a mirror loaded at start-up, writes are queued for a
//! [`WebSaveDriver`] that commits them, and [`WebSaveStatus`] says honestly whether each slot is
//! committed, pending or held in memory only. With no usable storage the game stays playable
//! and every slot reports `unsaved`.
//!
//! [`SaveGame::encode`]: crate::save_game::SaveGame::encode

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use tracing::Instrument;

use crate::save_flow::{SaveStorage, header_from_bytes};
use crate::save_game::SaveError;

#[cfg(target_arch = "wasm32")]
pub mod browser;

// ---------------------------------------------------------------------------
// Identity
// ---------------------------------------------------------------------------

/// The stable identity of a game's browser saves. It names the IndexedDB database and the OPFS
/// directory and contains no build hash, so a new build of the same game finds its saves.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WebSaveNamespace {
    game_id: String,
}

/// The longest accepted game id.
pub const MAX_GAME_ID_LEN: usize = 64;

impl WebSaveNamespace {
    /// A namespace for `game_id`: 1 to [`MAX_GAME_ID_LEN`] characters of lowercase ASCII,
    /// digits, `-`, `_` and `.`.
    ///
    /// # Errors
    /// [`WebSaveError::InvalidId`] for any other id.
    pub fn new(game_id: &str) -> Result<Self, WebSaveError> {
        let ok = !game_id.is_empty()
            && game_id.len() <= MAX_GAME_ID_LEN
            && game_id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.'));
        if ok {
            Ok(Self {
                game_id: game_id.to_owned(),
            })
        } else {
            Err(WebSaveError::InvalidId(game_id.to_owned()))
        }
    }

    /// The game id.
    pub fn game_id(&self) -> &str {
        &self.game_id
    }

    /// The IndexedDB database name: `regia-save-v1.<game_id>`.
    pub fn database_name(&self) -> String {
        format!("regia-save-v1.{}", self.game_id)
    }

    /// The OPFS directory name: `regia-save-v1.<game_id>`.
    pub fn opfs_directory(&self) -> String {
        self.database_name()
    }
}

/// Whether `id` is a valid tab (writer) id: 1 to 32 ASCII letters or digits.
pub fn is_valid_tab_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 32 && id.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// Whether `slot` is a sanitized, non-empty slot name ([`crate::save_flow::sanitize_slot_name`]).
fn is_valid_slot(slot: &str) -> bool {
    !slot.is_empty()
        && slot
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// A blob name: `<slot>.<generation, 20 digits>.<tab>.save`.
pub fn blob_key(slot: &str, generation: u64, tab: &str) -> String {
    format!("{slot}.{generation:020}.{tab}.save")
}

/// The parts of a blob name made by [`blob_key`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlobName {
    /// The slot.
    pub slot: String,
    /// The generation the blob was written for.
    pub generation: u64,
    /// The writing tab.
    pub tab: String,
}

/// Parses a blob name; `None` for anything [`blob_key`] did not make.
pub fn parse_blob_key(key: &str) -> Option<BlobName> {
    let mut parts = key.split('.');
    let slot = parts.next()?;
    let generation = parts.next()?;
    let tab = parts.next()?;
    let ext = parts.next()?;
    if parts.next().is_some()
        || ext != "save"
        || generation.len() != 20
        || !is_valid_slot(slot)
        || !is_valid_tab_id(tab)
    {
        return None;
    }
    Some(BlobName {
        slot: slot.to_owned(),
        generation: generation.parse().ok()?,
        tab: tab.to_owned(),
    })
}

/// The record key of a slot's generation pointer.
fn pointer_record(slot: &str) -> String {
    format!("ptr.{slot}")
}

/// The record key of the writer lease.
const LEASE_RECORD: &str = "lease";

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// A failure of the browser storage itself.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WebStorageError {
    /// The API is absent, denied or disabled (private mode, blocked storage, sandboxed frame).
    #[error("browser storage unavailable: {0}")]
    Unavailable(String),
    /// The origin is over its storage quota.
    #[error("browser storage quota exceeded")]
    Quota,
    /// The operation stopped before completing (tab closed, transaction aborted, write lost).
    #[error("browser storage operation interrupted: {0}")]
    Interrupted(String),
    /// Any other backend failure.
    #[error("browser storage failure: {0}")]
    Backend(String),
}

impl WebStorageError {
    /// The stable error code (agent protocol style: lowercase ASCII, digits, `_`).
    pub fn code(&self) -> &'static str {
        match self {
            Self::Unavailable(_) => "web_storage_unavailable",
            Self::Quota => "web_storage_quota",
            Self::Interrupted(_) => "web_storage_interrupted",
            Self::Backend(_) => "web_storage_failed",
        }
    }
}

/// A failure of a browser save operation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WebSaveError {
    /// The storage failed.
    #[error(transparent)]
    Storage(#[from] WebStorageError),
    /// The game, tab or slot id is not valid.
    #[error("invalid browser save id: {0:?}")]
    InvalidId(String),
    /// The bytes are larger than the configured cap.
    #[error("save of {len} bytes is over the {max}-byte browser cap")]
    TooLarge {
        /// Bytes offered.
        len: u64,
        /// The cap.
        max: u64,
    },
    /// Another tab of the same game holds the writer lease.
    #[error("another tab ({holder}) is saving this game")]
    WriterBusy {
        /// The tab holding the lease.
        holder: String,
    },
    /// The pointer changed between reading it and swapping it (another tab committed).
    #[error("slot {0} was committed by another tab; nothing was overwritten")]
    Conflict(String),
    /// The written blob did not read back intact; the commit was abandoned.
    #[error("written blob {0} did not verify; the previous save was kept")]
    WriteNotVerified(String),
    /// No committed generation of the slot verifies.
    #[error("slot {0} has no intact committed generation")]
    Corrupt(String),
    /// The bytes are not a save container (import).
    #[error("bytes are not a Regia save")]
    NotASave,
    /// Another operation is already running on this store.
    #[error("another browser save operation is running")]
    Busy,
    /// Browser storage is unavailable; bytes are kept in memory only.
    #[error("browser storage unavailable ({0}); kept in memory only")]
    Unsaved(String),
}

impl WebSaveError {
    /// The stable error code (agent protocol style: lowercase ASCII, digits, `_`).
    pub fn code(&self) -> &'static str {
        match self {
            Self::Storage(e) => e.code(),
            Self::InvalidId(_) => "web_save_invalid_id",
            Self::TooLarge { .. } => "web_save_too_large",
            Self::WriterBusy { .. } => "web_save_writer_busy",
            Self::Conflict(_) => "web_save_conflict",
            Self::WriteNotVerified(_) => "web_save_write_unverified",
            Self::Corrupt(_) => "web_save_corrupt",
            Self::NotASave => "web_save_not_a_save",
            Self::Busy => "web_save_busy",
            Self::Unsaved(_) => "web_save_unsaved",
        }
    }
}

// ---------------------------------------------------------------------------
// Backend
// ---------------------------------------------------------------------------

/// Which browser storage keeps the blobs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WebSaveBackendKind {
    /// Blobs in the Origin Private File System, pointers and lease in IndexedDB.
    Opfs,
    /// Blobs, pointers and lease all in IndexedDB (no OPFS).
    IndexedDb,
    /// No durable storage: process memory only.
    Memory,
}

impl WebSaveBackendKind {
    /// The [`SaveStorage::kind`] name: `browser_opfs`, `browser_indexeddb`, `browser_memory`.
    pub fn storage_kind(self) -> &'static str {
        match self {
            Self::Opfs => "browser_opfs",
            Self::IndexedDb => "browser_indexeddb",
            Self::Memory => "browser_memory",
        }
    }
}

/// What the page offers, as probed at start-up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WebStorageCaps {
    /// `navigator.storage.getDirectory` resolved.
    pub opfs: bool,
    /// `indexedDB.open` succeeded.
    pub indexed_db: bool,
}

/// The backend for `caps`: OPFS blobs need IndexedDB for the pointer transaction, so OPFS
/// without IndexedDB is unusable; no IndexedDB means memory only.
pub fn select_backend(caps: WebStorageCaps) -> WebSaveBackendKind {
    match (caps.opfs, caps.indexed_db) {
        (true, true) => WebSaveBackendKind::Opfs,
        (false, true) => WebSaveBackendKind::IndexedDb,
        (_, false) => WebSaveBackendKind::Memory,
    }
}

/// The asynchronous browser storage a [`WebSaveStore`] runs on: blobs, plus small records whose
/// compare-and-swap is atomic (an IndexedDB readwrite transaction). All names are already
/// scoped to one [`WebSaveNamespace`].
///
/// The futures are not `Send`: browser storage lives on the page's thread.
pub trait WebSaveBackend {
    /// Which storage this is.
    fn kind(&self) -> WebSaveBackendKind;

    /// Writes a new blob and resolves once the write is closed (flushed).
    fn put_blob(&self, key: &str, bytes: &[u8]) -> impl Future<Output = Result<(), WebStorageError>>;

    /// Reads a blob; `Ok(None)` when it does not exist.
    fn get_blob(&self, key: &str) -> impl Future<Output = Result<Option<Vec<u8>>, WebStorageError>>;

    /// Deletes a blob; `Ok(false)` when it did not exist.
    fn delete_blob(&self, key: &str) -> impl Future<Output = Result<bool, WebStorageError>>;

    /// Every blob name.
    fn list_blobs(&self) -> impl Future<Output = Result<Vec<String>, WebStorageError>>;

    /// Reads a record; `Ok(None)` when it does not exist.
    fn read_record(&self, key: &str) -> impl Future<Output = Result<Option<Vec<u8>>, WebStorageError>>;

    /// In one atomic step: if the record's bytes equal `expected` (`None` = absent), replace them
    /// with `new` (`None` = delete) and resolve `true`; otherwise change nothing and resolve
    /// `false`.
    fn swap_record(
        &self,
        key: &str,
        expected: Option<&[u8]>,
        new: Option<&[u8]>,
    ) -> impl Future<Output = Result<bool, WebStorageError>>;

    /// Every record key.
    fn list_records(&self) -> impl Future<Output = Result<Vec<String>, WebStorageError>>;
}

// ---------------------------------------------------------------------------
// Records
// ---------------------------------------------------------------------------

/// A committed blob, as the pointer names it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BlobRef {
    /// The blob name ([`blob_key`]).
    pub key: String,
    /// Its length in bytes.
    pub len: u64,
    /// The BLAKE3 hash of its bytes.
    pub hash: [u8; 32],
}

impl BlobRef {
    fn of(key: String, bytes: &[u8]) -> Self {
        Self {
            key,
            len: bytes.len() as u64,
            hash: *blake3::hash(bytes).as_bytes(),
        }
    }

    fn verifies(&self, bytes: &[u8]) -> bool {
        bytes.len() as u64 == self.len && *blake3::hash(bytes).as_bytes() == self.hash
    }
}

/// A slot's generation pointer: the only record that says which blob is the save.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct GenerationPointer {
    /// Increases by at least one on every commit and delete.
    pub generation: u64,
    /// The current save; `None` after a delete (a tombstone, so stale blobs stay collectable).
    pub current: Option<BlobRef>,
    /// The previous committed save, loaded when the current one is damaged.
    pub previous: Option<BlobRef>,
    /// The tab that committed this generation.
    pub writer: String,
    /// The build that committed it (informational; loads ignore it).
    pub build_id: String,
}

/// The pointer record's magic and version: `RWSP`, version 1.
const POINTER_MAGIC: &[u8; 4] = b"RWSP";
/// The pointer record version.
pub const POINTER_VERSION: u16 = 1;

impl GenerationPointer {
    /// The record bytes: magic, little-endian version, postcard body.
    pub fn encode(&self) -> Result<Vec<u8>, WebSaveError> {
        let mut out = Vec::with_capacity(96);
        out.extend_from_slice(POINTER_MAGIC);
        out.extend_from_slice(&POINTER_VERSION.to_le_bytes());
        let body = postcard::to_allocvec(self).map_err(|e| WebStorageError::Backend(e.to_string()))?;
        out.extend_from_slice(&body);
        Ok(out)
    }

    /// Parses record bytes; `None` for a damaged or unknown record.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let rest = bytes.strip_prefix(POINTER_MAGIC)?;
        let (version, body) = rest.split_first_chunk::<2>()?;
        if u16::from_le_bytes(*version) != POINTER_VERSION {
            return None;
        }
        postcard::from_bytes(body).ok()
    }
}

/// The writer lease: which tab may commit, until when (milliseconds since the epoch: every tab
/// compares it against its own clock, so it must be one all tabs share, never `performance.now()`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Lease {
    holder: String,
    expires_ms: u64,
}

// ---------------------------------------------------------------------------
// Store
// ---------------------------------------------------------------------------

/// Limits of a [`WebSaveStore`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WebSaveLimits {
    /// The largest save accepted, in bytes (default 64 MiB).
    pub max_save_bytes: u64,
    /// The most blobs one [`WebSaveStore::collect_orphans`] pass deletes (default 16).
    pub orphan_batch: usize,
    /// How long a writer lease lasts without renewal, in milliseconds (default 15 000).
    pub lease_ms: u64,
}

impl Default for WebSaveLimits {
    fn default() -> Self {
        Self {
            max_save_bytes: 64 * 1024 * 1024,
            orphan_batch: 16,
            lease_ms: 15_000,
        }
    }
}

/// The result of a commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitReport {
    /// The committed generation.
    pub generation: u64,
    /// The new blob's name.
    pub key: String,
    /// Blobs that fell out of the pointer and were deleted.
    pub deleted: usize,
}

/// Which committed generation a load returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadedFrom {
    /// The current generation.
    Current,
    /// The previous generation (the current one was missing or damaged).
    Previous,
}

/// A loaded slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedSave {
    /// The save bytes (the [`SaveGame::encode`](crate::save_game::SaveGame::encode) container).
    pub bytes: Vec<u8>,
    /// The pointer's generation.
    pub generation: u64,
    /// Which copy this is.
    pub from: LoadedFrom,
    /// The previous committed copy's bytes when it verifies (for [`SaveStorage::read_previous`]).
    pub previous: Option<Vec<u8>>,
}

/// One orphan-collection pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OrphanReport {
    /// Blobs deleted this pass (at most [`WebSaveLimits::orphan_batch`]).
    pub deleted: usize,
    /// Collectable blobs left for a later pass.
    pub remaining: usize,
    /// Blobs kept because they may still be committed (newer than their slot's pointer, or a
    /// slot with no pointer yet) or have a name this version does not know.
    pub kept: usize,
}

/// The browser save protocol over one backend, for one game and one tab.
pub struct WebSaveStore<B> {
    backend: B,
    namespace: WebSaveNamespace,
    tab: String,
    build_id: String,
    limits: WebSaveLimits,
    busy: Cell<bool>,
}

/// Clears the store's busy flag when an operation ends, including on early return.
struct BusyGuard<'a>(&'a Cell<bool>);

impl Drop for BusyGuard<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

impl<B: WebSaveBackend> WebSaveStore<B> {
    /// A store for `namespace` as tab `tab`, written by build `build_id`.
    ///
    /// # Errors
    /// [`WebSaveError::InvalidId`] for an invalid tab id.
    pub fn new(
        backend: B,
        namespace: WebSaveNamespace,
        tab: &str,
        build_id: &str,
        limits: WebSaveLimits,
    ) -> Result<Self, WebSaveError> {
        if !is_valid_tab_id(tab) {
            return Err(WebSaveError::InvalidId(tab.to_owned()));
        }
        Ok(Self {
            backend,
            namespace,
            tab: tab.to_owned(),
            build_id: build_id.to_owned(),
            limits,
            busy: Cell::new(false),
        })
    }

    /// The backend.
    pub fn backend(&self) -> &B {
        &self.backend
    }

    /// The namespace.
    pub fn namespace(&self) -> &WebSaveNamespace {
        &self.namespace
    }

    /// This tab's id.
    pub fn tab(&self) -> &str {
        &self.tab
    }

    /// The limits.
    pub fn limits(&self) -> WebSaveLimits {
        self.limits
    }

    fn enter(&self) -> Result<BusyGuard<'_>, WebSaveError> {
        if self.busy.replace(true) {
            return Err(WebSaveError::Busy);
        }
        Ok(BusyGuard(&self.busy))
    }

    /// Takes or renews the writer lease at time `now_ms`: milliseconds since the epoch
    /// (`Date.now()`), a clock every tab shares, because the lease is compared across tabs.
    ///
    /// # Errors
    /// [`WebSaveError::WriterBusy`] when another tab's lease has not expired; storage failures.
    pub async fn acquire_lease(&self, now_ms: u64) -> Result<(), WebSaveError> {
        let old = self.backend.read_record(LEASE_RECORD).await?;
        if let Some(lease) = old.as_deref().and_then(|b| postcard::from_bytes::<Lease>(b).ok())
            && lease.holder != self.tab
            && lease.expires_ms > now_ms
        {
            return Err(WebSaveError::WriterBusy { holder: lease.holder });
        }
        let new = Lease {
            holder: self.tab.clone(),
            expires_ms: now_ms.saturating_add(self.limits.lease_ms),
        };
        let bytes = postcard::to_allocvec(&new).map_err(|e| WebStorageError::Backend(e.to_string()))?;
        if self
            .backend
            .swap_record(LEASE_RECORD, old.as_deref(), Some(&bytes))
            .await?
        {
            return Ok(());
        }
        // Another tab swapped the lease between our read and our swap.
        let holder = self
            .backend
            .read_record(LEASE_RECORD)
            .await?
            .as_deref()
            .and_then(|b| postcard::from_bytes::<Lease>(b).ok())
            .map_or_else(|| "unknown".to_owned(), |l| l.holder);
        Err(WebSaveError::WriterBusy { holder })
    }

    /// Gives the writer lease up if this tab holds it (pagehide, a quiet page).
    ///
    /// # Errors
    /// Storage failures.
    pub async fn release_lease(&self) -> Result<bool, WebSaveError> {
        let old = self.backend.read_record(LEASE_RECORD).await?;
        match old.as_deref().and_then(|b| postcard::from_bytes::<Lease>(b).ok()) {
            Some(lease) if lease.holder == self.tab => Ok(self
                .backend
                .swap_record(LEASE_RECORD, old.as_deref(), None)
                .await?),
            _ => Ok(false),
        }
    }

    async fn read_pointer(
        &self,
        slot: &str,
    ) -> Result<(Option<Vec<u8>>, Option<GenerationPointer>), WebSaveError> {
        let raw = self.backend.read_record(&pointer_record(slot)).await?;
        let parsed = raw.as_deref().and_then(GenerationPointer::decode);
        Ok((raw, parsed))
    }

    /// The highest generation among the slot's blobs (a damaged pointer must not reuse one).
    async fn highest_blob_generation(&self, slot: &str) -> Result<u64, WebSaveError> {
        Ok(self
            .backend
            .list_blobs()
            .await?
            .iter()
            .filter_map(|k| parse_blob_key(k))
            .filter(|n| n.slot == slot)
            .map(|n| n.generation)
            .max()
            .unwrap_or(0))
    }

    /// Commits `bytes` as the new generation of `slot` at epoch time `now_ms`.
    ///
    /// # Errors
    /// Invalid slot, over the size cap, writer lease held elsewhere, storage failure, a blob that
    /// does not read back intact, or a pointer another tab changed. In every error case the last
    /// committed generation is untouched and the new blob is deleted when possible.
    pub async fn commit(&self, slot: &str, bytes: &[u8], now_ms: u64) -> Result<CommitReport, WebSaveError> {
        let _busy = self.enter()?;
        if !is_valid_slot(slot) {
            return Err(WebSaveError::InvalidId(slot.to_owned()));
        }
        let len = bytes.len() as u64;
        if len > self.limits.max_save_bytes {
            return Err(WebSaveError::TooLarge {
                len,
                max: self.limits.max_save_bytes,
            });
        }
        self.acquire_lease(now_ms).await?;
        let (raw, old) = self.read_pointer(slot).await?;
        let floor = match &old {
            Some(p) => p.generation,
            // No pointer, or a damaged one: never reuse a generation a blob already has.
            None => self.highest_blob_generation(slot).await?,
        };
        let generation = floor.saturating_add(1);
        let key = blob_key(slot, generation, &self.tab);
        if let Err(e) = self.backend.put_blob(&key, bytes).await {
            // A failed write may have left part of a blob; it was never named by a pointer.
            let _ = self.backend.delete_blob(&key).await;
            return Err(e.into());
        }
        let blob = BlobRef::of(key.clone(), bytes);
        match self.backend.get_blob(&key).await {
            Ok(Some(back)) if blob.verifies(&back) => {}
            Ok(_) | Err(_) => {
                let _ = self.backend.delete_blob(&key).await;
                return Err(WebSaveError::WriteNotVerified(key));
            }
        }
        let (previous, dropped) = match self.select_previous_on_commit(old.as_ref()).await {
            Ok(pair) => pair,
            Err(e) => {
                let _ = self.backend.delete_blob(&key).await;
                return Err(e);
            }
        };
        let pointer = GenerationPointer {
            generation,
            current: Some(blob),
            previous,
            writer: self.tab.clone(),
            build_id: self.build_id.clone(),
        };
        let encoded = pointer.encode()?;
        let swapped = match self
            .backend
            .swap_record(&pointer_record(slot), raw.as_deref(), Some(&encoded))
            .await
        {
            Ok(s) => s,
            Err(e) => {
                let _ = self.backend.delete_blob(&key).await;
                return Err(e.into());
            }
        };
        if !swapped {
            let _ = self.backend.delete_blob(&key).await;
            return Err(WebSaveError::Conflict(slot.to_owned()));
        }
        let mut deleted = 0;
        for old_blob in dropped {
            if matches!(self.backend.delete_blob(&old_blob.key).await, Ok(true)) {
                deleted += 1;
            }
        }
        Ok(CommitReport {
            generation,
            key,
            deleted,
        })
    }

    /// Chooses which old blob becomes `previous` and which old blobs to delete after the pointer
    /// swap. Normally `old.current` rotates into `previous` and `old.previous` is deleted; when
    /// `old.current` no longer verifies and `old.previous` still does, keep that intact `previous`
    /// and delete the damaged `old.current` instead so a fallback load followed by a save never
    /// destroys the last intact generation.
    async fn select_previous_on_commit(
        &self,
        old: Option<&GenerationPointer>,
    ) -> Result<(Option<BlobRef>, Vec<BlobRef>), WebSaveError> {
        let Some(p) = old else {
            return Ok((None, Vec::new()));
        };
        let Some(cur) = &p.current else {
            return Ok((None, p.previous.iter().cloned().collect()));
        };
        if self.verified_blob(cur).await?.is_some() {
            return Ok((Some(cur.clone()), p.previous.iter().cloned().collect()));
        }
        if let Some(prev) = &p.previous
            && self.verified_blob(prev).await?.is_some()
        {
            return Ok((Some(prev.clone()), vec![cur.clone()]));
        }
        let mut dropped = vec![cur.clone()];
        if let Some(prev) = &p.previous {
            dropped.push(prev.clone());
        }
        Ok((None, dropped))
    }

    /// Loads `slot`'s current committed generation, or the previous one when the current blob is
    /// missing or damaged. `Ok(None)` for a slot never committed or deleted.
    ///
    /// # Errors
    /// [`WebSaveError::Corrupt`] when neither committed copy verifies; storage failures.
    pub async fn load(&self, slot: &str) -> Result<Option<LoadedSave>, WebSaveError> {
        let (raw, pointer) = self.read_pointer(slot).await?;
        let Some(pointer) = pointer else {
            return if raw.is_some() {
                Err(WebSaveError::Corrupt(slot.to_owned()))
            } else {
                Ok(None)
            };
        };
        let Some(current) = &pointer.current else {
            return Ok(None);
        };
        let previous = match &pointer.previous {
            Some(p) => self.verified_blob(p).await?,
            None => None,
        };
        if let Some(bytes) = self.verified_blob(current).await? {
            return Ok(Some(LoadedSave {
                bytes,
                generation: pointer.generation,
                from: LoadedFrom::Current,
                previous,
            }));
        }
        match previous {
            Some(bytes) => Ok(Some(LoadedSave {
                bytes,
                generation: pointer.generation,
                from: LoadedFrom::Previous,
                previous: None,
            })),
            None => Err(WebSaveError::Corrupt(slot.to_owned())),
        }
    }

    async fn verified_blob(&self, blob: &BlobRef) -> Result<Option<Vec<u8>>, WebSaveError> {
        Ok(self
            .backend
            .get_blob(&blob.key)
            .await?
            .filter(|b| blob.verifies(b)))
    }

    /// Deletes `slot` at epoch time `now_ms`: a tombstone pointer replaces it, then its blobs go.
    /// `Ok(false)` when the slot had no save.
    ///
    /// # Errors
    /// Writer lease held elsewhere, a concurrent commit, or storage failures.
    pub async fn delete(&self, slot: &str, now_ms: u64) -> Result<bool, WebSaveError> {
        let _busy = self.enter()?;
        if !is_valid_slot(slot) {
            return Err(WebSaveError::InvalidId(slot.to_owned()));
        }
        self.acquire_lease(now_ms).await?;
        let (raw, old) = self.read_pointer(slot).await?;
        let Some(old) = old.filter(|p| p.current.is_some()) else {
            return Ok(false);
        };
        let tombstone = GenerationPointer {
            generation: old.generation.saturating_add(1),
            current: None,
            previous: None,
            writer: self.tab.clone(),
            build_id: self.build_id.clone(),
        };
        let encoded = tombstone.encode()?;
        if !self
            .backend
            .swap_record(&pointer_record(slot), raw.as_deref(), Some(&encoded))
            .await?
        {
            return Err(WebSaveError::Conflict(slot.to_owned()));
        }
        for blob in old.current.iter().chain(old.previous.iter()) {
            let _ = self.backend.delete_blob(&blob.key).await;
        }
        Ok(true)
    }

    /// The slots with a committed save, sorted.
    ///
    /// # Errors
    /// Storage failures.
    pub async fn list_slots(&self) -> Result<Vec<String>, WebSaveError> {
        let mut slots = Vec::new();
        for key in self.backend.list_records().await? {
            let Some(slot) = key.strip_prefix("ptr.") else {
                continue;
            };
            let (_, pointer) = self.read_pointer(slot).await?;
            if pointer.is_some_and(|p| p.current.is_some()) {
                slots.push(slot.to_owned());
            }
        }
        slots.sort();
        Ok(slots)
    }

    /// Deletes at most [`WebSaveLimits::orphan_batch`] blobs that can never become current: not
    /// named by their slot's pointer and with a generation not above it (a commit that would
    /// name them must swap a pointer that has since changed, so it fails). Blobs newer than
    /// their pointer, or of a slot without a pointer, may belong to a commit in flight in
    /// another tab and are kept.
    ///
    /// # Errors
    /// Storage failures, or another operation running on this store.
    pub async fn collect_orphans(&self) -> Result<OrphanReport, WebSaveError> {
        let _busy = self.enter()?;
        let mut pointers: BTreeMap<String, GenerationPointer> = BTreeMap::new();
        for key in self.backend.list_records().await? {
            let Some(slot) = key.strip_prefix("ptr.") else {
                continue;
            };
            if let (_, Some(p)) = self.read_pointer(slot).await? {
                pointers.insert(slot.to_owned(), p);
            }
        }
        let referenced: BTreeSet<&str> = pointers
            .values()
            .flat_map(|p| p.current.iter().chain(p.previous.iter()))
            .map(|b| b.key.as_str())
            .collect();
        let mut report = OrphanReport::default();
        let mut blobs = self.backend.list_blobs().await?;
        blobs.sort();
        for key in blobs {
            if referenced.contains(key.as_str()) {
                continue;
            }
            let collectable = parse_blob_key(&key)
                .and_then(|n| pointers.get(&n.slot).map(|p| n.generation <= p.generation))
                .unwrap_or(false);
            if !collectable {
                report.kept += 1;
            } else if report.deleted < self.limits.orphan_batch {
                if self.backend.delete_blob(&key).await? {
                    report.deleted += 1;
                }
            } else {
                report.remaining += 1;
            }
        }
        Ok(report)
    }
}

// ---------------------------------------------------------------------------
// In-memory backend with fault injection
// ---------------------------------------------------------------------------

/// A fault the next matching [`MemoryWebSaveBackend`] operation suffers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebStorageFault {
    /// The next blob write fails with this error and stores nothing.
    FailPut(WebStorageError),
    /// The next blob write stores only its first half, then fails as interrupted.
    TornPut,
    /// The next blob write reports success but stores damaged bytes (a lying flush).
    SilentCorruptPut,
    /// The next generation-pointer swap fails with this error and changes nothing (lease swaps
    /// are not affected).
    FailSwap(WebStorageError),
}

/// The state behind a [`MemoryWebSaveBackend`]; every clone of the backend shares it, the way
/// tabs of one origin share its storage.
#[derive(Debug, Default)]
pub struct MemoryWebSaveState {
    /// Blob bytes by name.
    pub blobs: BTreeMap<String, Vec<u8>>,
    /// Record bytes by key.
    pub records: BTreeMap<String, Vec<u8>>,
    /// Faults to apply, in order.
    pub faults: VecDeque<WebStorageFault>,
    /// The origin quota in bytes over all blobs (`None` = unlimited).
    pub quota_bytes: Option<u64>,
    /// When set, every operation fails with [`WebStorageError::Unavailable`] (storage denied).
    pub denied: bool,
    /// Blob writes attempted.
    pub puts: u64,
    /// Record swaps that changed a record.
    pub swaps: u64,
}

/// A deterministic in-memory [`WebSaveBackend`] (tests, and a stand-in where a page has no
/// storage). Its futures are always ready.
#[derive(Debug, Clone)]
pub struct MemoryWebSaveBackend {
    kind: WebSaveBackendKind,
    state: Arc<Mutex<MemoryWebSaveState>>,
}

impl MemoryWebSaveBackend {
    /// A new, empty backend that reports itself as `kind`.
    pub fn new(kind: WebSaveBackendKind) -> Self {
        Self {
            kind,
            state: Arc::default(),
        }
    }

    /// The same storage, reported as `kind` (OPFS and IndexedDB variants of one origin).
    pub fn with_kind(&self, kind: WebSaveBackendKind) -> Self {
        Self {
            kind,
            state: Arc::clone(&self.state),
        }
    }

    /// Locks the shared state (tests inject faults and damage bytes through it).
    pub fn state(&self) -> MutexGuard<'_, MemoryWebSaveState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn check(&self) -> Result<MutexGuard<'_, MemoryWebSaveState>, WebStorageError> {
        let state = self.state();
        if state.denied {
            return Err(WebStorageError::Unavailable("storage denied".into()));
        }
        Ok(state)
    }
}

impl WebSaveBackend for MemoryWebSaveBackend {
    fn kind(&self) -> WebSaveBackendKind {
        self.kind
    }

    async fn put_blob(&self, key: &str, bytes: &[u8]) -> Result<(), WebStorageError> {
        let mut state = self.check()?;
        state.puts += 1;
        let used: u64 = state
            .blobs
            .iter()
            .filter(|(k, _)| k.as_str() != key)
            .map(|(_, v)| v.len() as u64)
            .sum();
        if state.quota_bytes.is_some_and(|q| used + bytes.len() as u64 > q) {
            return Err(WebStorageError::Quota);
        }
        let fault = match state.faults.front() {
            Some(
                WebStorageFault::FailPut(_) | WebStorageFault::TornPut | WebStorageFault::SilentCorruptPut,
            ) => state.faults.pop_front(),
            _ => None,
        };
        match fault {
            Some(WebStorageFault::FailPut(e)) => Err(e),
            Some(WebStorageFault::TornPut) => {
                state
                    .blobs
                    .insert(key.to_owned(), bytes[..bytes.len() / 2].to_vec());
                Err(WebStorageError::Interrupted("write stopped part way".into()))
            }
            Some(WebStorageFault::SilentCorruptPut) => {
                let mut damaged = bytes.to_vec();
                if let Some(b) = damaged.last_mut() {
                    *b ^= 0xA5;
                } else {
                    damaged.push(0xA5);
                }
                state.blobs.insert(key.to_owned(), damaged);
                Ok(())
            }
            _ => {
                state.blobs.insert(key.to_owned(), bytes.to_vec());
                Ok(())
            }
        }
    }

    async fn get_blob(&self, key: &str) -> Result<Option<Vec<u8>>, WebStorageError> {
        Ok(self.check()?.blobs.get(key).cloned())
    }

    async fn delete_blob(&self, key: &str) -> Result<bool, WebStorageError> {
        Ok(self.check()?.blobs.remove(key).is_some())
    }

    async fn list_blobs(&self) -> Result<Vec<String>, WebStorageError> {
        Ok(self.check()?.blobs.keys().cloned().collect())
    }

    async fn read_record(&self, key: &str) -> Result<Option<Vec<u8>>, WebStorageError> {
        Ok(self.check()?.records.get(key).cloned())
    }

    async fn swap_record(
        &self,
        key: &str,
        expected: Option<&[u8]>,
        new: Option<&[u8]>,
    ) -> Result<bool, WebStorageError> {
        let mut state = self.check()?;
        if key.starts_with("ptr.")
            && matches!(state.faults.front(), Some(WebStorageFault::FailSwap(_)))
            && let Some(WebStorageFault::FailSwap(e)) = state.faults.pop_front()
        {
            return Err(e);
        }
        if state.records.get(key).map(Vec::as_slice) != expected {
            return Ok(false);
        }
        match new {
            Some(bytes) => state.records.insert(key.to_owned(), bytes.to_vec()),
            None => state.records.remove(key),
        };
        state.swaps += 1;
        Ok(true)
    }

    async fn list_records(&self) -> Result<Vec<String>, WebStorageError> {
        Ok(self.check()?.records.keys().cloned().collect())
    }
}

// ---------------------------------------------------------------------------
// Synchronous adapter for the save flow
// ---------------------------------------------------------------------------

/// Whether a slot's latest bytes are safe in browser storage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlotDurability {
    /// The latest bytes are committed as this generation.
    Committed {
        /// The committed generation.
        generation: u64,
    },
    /// The latest bytes are queued or being committed.
    Pending,
    /// The latest bytes are in memory only: the commit failed or storage is unavailable.
    Unsaved {
        /// The error code ([`WebSaveError::code`]).
        code: String,
    },
}

/// What the page's save storage can promise.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebSaveAvailability {
    /// Start-up has not finished loading committed saves yet.
    Loading,
    /// Saves are committed to browser storage (which the browser may still evict).
    Durable,
    /// No usable storage: play continues, nothing is saved.
    Unsaved {
        /// The error code ([`WebStorageError::code`]).
        code: String,
    },
}

/// A snapshot of the browser save state, for a game's save UI and the agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebSaveStatus {
    /// Which storage keeps the saves.
    pub backend: WebSaveBackendKind,
    /// What the storage can promise.
    pub availability: WebSaveAvailability,
    /// Each slot's durability, by slot name.
    pub slots: BTreeMap<String, SlotDurability>,
    /// Operations queued but not finished.
    pub pending: usize,
    /// Commits that finished.
    pub commits: u64,
    /// Commits that failed (the slot kept its last committed generation).
    pub failures: u64,
    /// The browser granted persistent storage (`navigator.storage.persist`); `None` when not
    /// asked. Never assumed.
    pub persisted: Option<bool>,
}

impl WebSaveStatus {
    /// Whether every slot's latest bytes are committed.
    pub fn all_committed(&self) -> bool {
        self.availability == WebSaveAvailability::Durable
            && self.pending == 0
            && self
                .slots
                .values()
                .all(|s| matches!(s, SlotDurability::Committed { .. }))
    }
}

#[derive(Debug, Clone)]
enum Job {
    Commit { slot: String, bytes: Vec<u8> },
    Delete { slot: String },
}

#[derive(Debug)]
struct Mirror {
    /// The latest bytes per slot (committed, pending or memory-only).
    current: BTreeMap<String, Vec<u8>>,
    /// The bytes of each slot's current committed generation.
    committed: BTreeMap<String, Vec<u8>>,
    previous: BTreeMap<String, Vec<u8>>,
    jobs: VecDeque<Job>,
    status: WebSaveStatus,
    /// Called (outside the lock) whenever work is queued, so the browser driver commits it now.
    on_queue: Option<fn()>,
    /// A job taken from the queue is running.
    in_flight: bool,
}

/// The [`SaveStorage`] a browser game installs (`SaveStore::new(storage)`): reads from a mirror
/// of committed saves, queues writes for its [`WebSaveDriver`]. Cheap to clone; clones share the
/// mirror.
///
/// A write returns `Ok` when the bytes are accepted for commit; [`WebSaveStorage::status`] says
/// when they are committed. When storage is unavailable a write keeps the bytes in memory (so a
/// quickload in the same session still works) and returns an error with code
/// `web_save_unsaved`, so the game never reports an unsaved game as saved.
#[derive(Debug, Clone)]
pub struct WebSaveStorage {
    mirror: Arc<Mutex<Mirror>>,
    max_save_bytes: u64,
}

fn io_error(kind: std::io::ErrorKind, message: String) -> SaveError {
    SaveError::Io(
        std::io::Error::new(kind, message),
        PathBuf::from("browser-storage"),
    )
}

impl WebSaveStorage {
    fn with_status(
        backend: WebSaveBackendKind,
        availability: WebSaveAvailability,
        max_save_bytes: u64,
    ) -> Self {
        Self {
            mirror: Arc::new(Mutex::new(Mirror {
                current: BTreeMap::new(),
                committed: BTreeMap::new(),
                previous: BTreeMap::new(),
                jobs: VecDeque::new(),
                on_queue: None,
                in_flight: false,
                status: WebSaveStatus {
                    backend,
                    availability,
                    slots: BTreeMap::new(),
                    pending: 0,
                    commits: 0,
                    failures: 0,
                    persisted: None,
                },
            })),
            max_save_bytes,
        }
    }

    /// A storage with no usable browser storage: everything stays in memory and reports
    /// `unsaved` with `code` ([`WebStorageError::code`]).
    pub fn unsaved(code: &str) -> Self {
        Self::with_status(
            WebSaveBackendKind::Memory,
            WebSaveAvailability::Unsaved {
                code: code.to_owned(),
            },
            WebSaveLimits::default().max_save_bytes,
        )
    }

    fn lock(&self) -> MutexGuard<'_, Mirror> {
        self.mirror
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The current save state.
    pub fn status(&self) -> WebSaveStatus {
        self.lock().status.clone()
    }

    /// Sets the function called whenever work is queued (the browser driver's pump).
    pub fn set_on_queue(&self, on_queue: fn()) {
        self.lock().on_queue = Some(on_queue);
    }

    fn notify_queued(&self) {
        let on_queue = self.lock().on_queue;
        if let Some(on_queue) = on_queue {
            on_queue();
        }
    }

    /// Whether work is queued or running.
    pub fn has_queued(&self) -> bool {
        let m = self.lock();
        m.in_flight || !m.jobs.is_empty()
    }

    /// Switches to `unsaved` with `code`: storage turned out to be unusable. Queued work is
    /// dropped (its bytes stay in memory) and every slot reports `unsaved`.
    pub fn become_unsaved(&self, code: &str) {
        let mut m = self.lock();
        m.status.availability = WebSaveAvailability::Unsaved {
            code: code.to_owned(),
        };
        m.status.backend = WebSaveBackendKind::Memory;
        let slots: Vec<String> = m.current.keys().cloned().collect();
        for slot in slots {
            m.status.slots.insert(
                slot,
                SlotDurability::Unsaved {
                    code: code.to_owned(),
                },
            );
        }
        m.jobs.clear();
        m.status.pending = 0;
    }

    /// Records the browser's answer to a persistent-storage request.
    pub fn set_persisted(&self, granted: bool) {
        self.lock().status.persisted = Some(granted);
    }

    /// The bytes of `slot` for an explicit user export (a download of a normal `.save` file);
    /// `None` when the slot is empty.
    pub fn export_slot(&self, slot: &str) -> Option<Vec<u8>> {
        self.lock().current.get(slot).cloned()
    }

    /// Imports bytes the user chose (a file picker) into `slot`, after checking they are a save
    /// container and under the size cap.
    ///
    /// # Errors
    /// [`WebSaveError::TooLarge`], [`WebSaveError::NotASave`], [`WebSaveError::InvalidId`], or
    /// [`WebSaveError::Unsaved`] when no durable storage is available (the bytes are still kept in
    /// memory for the current session).
    pub fn import_slot(&self, slot: &str, bytes: &[u8]) -> Result<(), WebSaveError> {
        if !is_valid_slot(slot) {
            return Err(WebSaveError::InvalidId(slot.to_owned()));
        }
        let len = bytes.len() as u64;
        if len > self.max_save_bytes {
            return Err(WebSaveError::TooLarge {
                len,
                max: self.max_save_bytes,
            });
        }
        if header_from_bytes(bytes).is_none() {
            return Err(WebSaveError::NotASave);
        }
        if let Err(err) = self.write(slot, bytes) {
            let reason = match &self.lock().status.availability {
                WebSaveAvailability::Unsaved { code } => code.clone(),
                _ => err.to_string(),
            };
            return Err(WebSaveError::Unsaved(reason));
        }
        Ok(())
    }
}

impl SaveStorage for WebSaveStorage {
    fn kind(&self) -> &'static str {
        self.lock().status.backend.storage_kind()
    }

    fn write(&self, slot: &str, bytes: &[u8]) -> Result<(), SaveError> {
        if bytes.len() as u64 > self.max_save_bytes {
            return Err(io_error(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "web_save_too_large: {} bytes over the {}-byte cap",
                    bytes.len(),
                    self.max_save_bytes
                ),
            ));
        }
        let mut m = self.lock();
        m.current.insert(slot.to_owned(), bytes.to_vec());
        if let WebSaveAvailability::Unsaved { code } = m.status.availability.clone() {
            m.status
                .slots
                .insert(slot.to_owned(), SlotDurability::Unsaved { code: code.clone() });
            return Err(io_error(
                std::io::ErrorKind::Unsupported,
                format!("web_save_unsaved: browser storage unavailable ({code}); kept in memory only"),
            ));
        }
        // A newer write for the same slot replaces a queued one: only the latest bytes matter.
        m.jobs
            .retain(|j| !matches!(j, Job::Commit { slot: s, .. } if s == slot));
        m.jobs.push_back(Job::Commit {
            slot: slot.to_owned(),
            bytes: bytes.to_vec(),
        });
        m.status.pending = m.jobs.len() + usize::from(m.in_flight);
        m.status.slots.insert(slot.to_owned(), SlotDurability::Pending);
        drop(m);
        self.notify_queued();
        Ok(())
    }

    fn read(&self, slot: &str) -> Result<Option<Vec<u8>>, SaveError> {
        Ok(self.lock().current.get(slot).cloned())
    }

    fn delete(&self, slot: &str) -> Result<bool, SaveError> {
        let mut m = self.lock();
        let existed = m.current.remove(slot).is_some();
        m.previous.remove(slot);
        m.committed.remove(slot);
        m.status.slots.remove(slot);
        if !matches!(m.status.availability, WebSaveAvailability::Unsaved { .. }) {
            m.jobs
                .retain(|j| !matches!(j, Job::Commit { slot: s, .. } if s == slot));
            m.jobs.push_back(Job::Delete {
                slot: slot.to_owned(),
            });
            m.status.pending = m.jobs.len() + usize::from(m.in_flight);
            drop(m);
            self.notify_queued();
        }
        Ok(existed)
    }

    fn list(&self) -> Result<Vec<String>, SaveError> {
        Ok(self.lock().current.keys().cloned().collect())
    }

    fn read_previous(&self, slot: &str) -> Result<Option<Vec<u8>>, SaveError> {
        Ok(self.lock().previous.get(slot).cloned())
    }

    fn has_previous(&self, slot: &str) -> bool {
        self.lock().previous.contains_key(slot)
    }
}

/// Runs a [`WebSaveStorage`]'s queued work against a [`WebSaveStore`]. The browser runs
/// [`WebSaveDriver::start`] once and [`WebSaveDriver::pump`] whenever work is queued (and on a
/// lifecycle save checkpoint), on the page's thread.
pub struct WebSaveDriver<B> {
    store: WebSaveStore<B>,
    storage: WebSaveStorage,
}

impl<B: WebSaveBackend> WebSaveDriver<B> {
    /// A driver for `store` and the storage it fills, still `Loading`.
    pub fn new(store: WebSaveStore<B>) -> (Self, WebSaveStorage) {
        let storage = WebSaveStorage::with_status(
            store.backend.kind(),
            WebSaveAvailability::Loading,
            store.limits.max_save_bytes,
        );
        (
            Self {
                store,
                storage: storage.clone(),
            },
            storage,
        )
    }

    /// A driver for `store` that fills an existing `storage` (made before the store could be
    /// opened, so the game had a save store from its first frame).
    pub fn attach(store: WebSaveStore<B>, storage: WebSaveStorage) -> Self {
        Self { store, storage }
    }

    /// Whether the storage has work queued.
    pub fn has_queued(&self) -> bool {
        self.storage.has_queued()
    }

    /// The store.
    pub fn store(&self) -> &WebSaveStore<B> {
        &self.store
    }

    /// Loads every committed slot into the mirror and collects one batch of orphans. A storage
    /// failure here switches the storage to `unsaved` (play continues in memory).
    pub async fn start(&self) -> WebSaveStatus {
        self.start_load()
            .instrument(tracing::info_span!("web_save_start"))
            .await
    }

    async fn start_load(&self) -> WebSaveStatus {
        match self.load_all().await {
            Ok(loaded) => {
                {
                    let mut m = self.storage.lock();
                    for (slot, save) in loaded {
                        if let Some(prev) = save.previous {
                            m.previous.insert(slot.clone(), prev);
                        }
                        m.committed.insert(slot.clone(), save.bytes.clone());
                        // A write made while loading is newer than the committed copy.
                        let written_while_loading = m.jobs.iter().any(|j| match j {
                            Job::Commit { slot: s, .. } | Job::Delete { slot: s } => *s == slot,
                        });
                        if !written_while_loading {
                            m.status.slots.insert(
                                slot.clone(),
                                SlotDurability::Committed {
                                    generation: save.generation,
                                },
                            );
                            m.current.insert(slot, save.bytes);
                        }
                    }
                    m.status.availability = WebSaveAvailability::Durable;
                }
                if let Err(e) = self.store.collect_orphans().await {
                    tracing::warn!(code = e.code(), "browser save orphan collection failed: {e}");
                }
            }
            Err(e) => {
                tracing::warn!(
                    code = e.code(),
                    "browser save storage unusable, playing unsaved: {e}"
                );
                self.storage.become_unsaved(e.code());
            }
        }
        self.storage.status()
    }

    async fn load_all(&self) -> Result<Vec<(String, LoadedSave)>, WebSaveError> {
        let mut out = Vec::new();
        for slot in self.store.list_slots().await? {
            match self.store.load(&slot).await {
                Ok(Some(save)) => out.push((slot, save)),
                Ok(None) => {}
                // One damaged slot does not make the others unusable.
                Err(WebSaveError::Corrupt(s)) => {
                    tracing::warn!(slot = s, "browser save slot has no intact generation")
                }
                Err(e) => return Err(e),
            }
        }
        Ok(out)
    }

    /// Runs every queued job in order, sampling `now_ms` (epoch milliseconds, `Date.now()`) once
    /// per job so a slow blob write never renews the next job's writer lease in the past; returns
    /// how many ran. A failed commit marks the slot `unsaved` with the error code and keeps the
    /// bytes in memory.
    pub async fn pump(&self, now_ms: impl FnMut() -> u64) -> usize {
        self.pump_jobs(now_ms)
            .instrument(tracing::info_span!("web_save_pump"))
            .await
    }

    async fn pump_jobs(&self, mut now_ms: impl FnMut() -> u64) -> usize {
        let mut ran = 0;
        loop {
            // The job leaves the queue before it runs, so a write made while it awaits (which
            // replaces queued jobs of its slot) can never remove it.
            let job = {
                let mut m = self.storage.lock();
                if m.status.availability != WebSaveAvailability::Durable {
                    return ran;
                }
                let Some(job) = m.jobs.pop_front() else { return ran };
                m.in_flight = true;
                job
            };
            let ts = now_ms();
            let result = match &job {
                Job::Commit { slot, bytes } => self
                    .store
                    .commit(slot, bytes, ts)
                    .await
                    .map(|r| Some(r.generation)),
                Job::Delete { slot } => self.store.delete(slot, ts).await.map(|_| None),
            };
            ran += 1;
            let mut m = self.storage.lock();
            m.in_flight = false;
            m.status.pending = m.jobs.len();
            let slot = match &job {
                Job::Commit { slot, .. } | Job::Delete { slot } => slot.clone(),
            };
            // A write queued for the slot while this job ran keeps the slot pending.
            let newer = m.jobs.iter().any(|j| match j {
                Job::Commit { slot: s, .. } | Job::Delete { slot: s } => *s == slot,
            });
            match result {
                Ok(Some(generation)) => {
                    m.status.commits += 1;
                    if let Job::Commit { bytes, .. } = job {
                        // The pointer now keeps the generation that was current as its previous.
                        if let Some(prior) = m.committed.insert(slot.clone(), bytes) {
                            m.previous.insert(slot.clone(), prior);
                        }
                    }
                    if !newer {
                        m.status
                            .slots
                            .insert(slot, SlotDurability::Committed { generation });
                    }
                }
                Ok(None) => {
                    m.committed.remove(&slot);
                }
                Err(e) => {
                    m.status.failures += 1;
                    tracing::warn!(code = e.code(), slot = slot.as_str(), "browser save failed: {e}");
                    if !newer {
                        m.status.slots.insert(
                            slot,
                            SlotDurability::Unsaved {
                                code: e.code().to_owned(),
                            },
                        );
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
