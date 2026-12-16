// SPDX-License-Identifier: MPL-2.0
//! Pipeline manifest: the list of pipelines a run created, saved so a later launch on the same
//! device and build can create them before its first frame (ADR-14654).
//!
//! Recording is process-wide, like [`crate::pipeline_cache::pipelines_created`]: every engine
//! pipeline creation site calls [`crate::pipeline_cache::cache_for`], which notes one creation
//! here while a session records. The descriptor-aware creation path (the crate's
//! `CompileDevice` trait, which [`crate::TrackedDevice`] creates through) adds the pipeline's
//! stage and a canonical description; a site that passes no pipeline cache is recorded from that
//! path alone, at its own call site. The forward pipeline set and the GPU-driven color and depth
//! variants add their typed key. A creation through a raw device call keeps its call site only
//! (kind `pipeline`).
//!
//! The manifest is not a driver cache: it names what to build, not the built blobs. The
//! driver-side blob cache stays [`crate::pipeline_cache`] (Vulkan only, wgpu's
//! `Device::create_pipeline_cache`); a manifest records on every backend.
//!
//! # File format (`.rpman`, version 1)
//!
//! | bytes | field |
//! |---|---|
//! | 4 | magic `RPMF` |
//! | 4 | format version, little endian ([`MANIFEST_VERSION`](crate::pipeline_manifest::MANIFEST_VERSION)) |
//! | 8 | body length in bytes, little endian |
//! | 32 | BLAKE3 hash of the body |
//! | n | body: RON text of [`PipelineManifest`](crate::pipeline_manifest::PipelineManifest) |
//!
//! A short file, a bad hash, a body that does not parse, a newer version or a header key that
//! differs from the running device's ([`ManifestKey`](crate::pipeline_manifest::ManifestKey)) all load as an empty manifest with a
//! [`ManifestReject`](crate::pipeline_manifest::ManifestReject) reason; nothing in a rejected file is used. Entries whose kind this build
//! does not know load as skipped and are counted ([`ManifestLoad::skipped_unknown`](crate::pipeline_manifest::ManifestLoad::skipped_unknown)).
//! RON ignores struct fields it does not know, so a later version may add entry fields without
//! breaking this reader; a change to an existing field's meaning bumps [`MANIFEST_VERSION`](crate::pipeline_manifest::MANIFEST_VERSION) and
//! ships a migrator (`docs/specs/12-assets.md` § 4a).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::ThreadId;

use serde::{Deserialize, Serialize};

/// The four bytes every manifest file starts with.
pub const MANIFEST_MAGIC: [u8; 4] = *b"RPMF";
/// The manifest format version this build writes and reads.
pub const MANIFEST_VERSION: u32 = 1;
/// The largest body a manifest may declare (a run creates a few thousand pipelines at most;
/// each entry is well under a kilobyte).
pub const MANIFEST_MAX_BYTES: u64 = 64 * 1024 * 1024;
/// The file extension of a manifest (without the dot).
pub const MANIFEST_EXTENSION: &str = "rpman";
/// The `check-formats` registry name of the manifest file (`docs/formats/pipeline-manifest.md`).
pub const MANIFEST_FORMAT: &str = "pipeline-manifest";
/// Bytes before the body: magic, version, body length and body hash.
const HEADER_LEN: usize = 4 + 4 + 8 + 32;

/// The manifest's frozen shape (`check-formats` row `pipeline-manifest`): the binary header's
/// fields, then the serde field lists of the body's structs.
#[must_use]
pub fn pipeline_manifest_schema_fingerprint() -> String {
    use regia_core::schema::{join_field_lists, serde_field_names};
    let header = ["magic=RPMF", "version:u32le", "body_len:u64le", "body_blake3:32"]
        .map(str::to_string)
        .to_vec();
    join_field_lists(&[
        header,
        serde_field_names::<PipelineManifest>(),
        serde_field_names::<ManifestKey>(),
        serde_field_names::<ManifestEntry>(),
    ])
}

/// The `from` versions with a migration step: none (v1 is the first version). A manifest is a
/// cache of what a run built, so a future version may drop older files instead of migrating them;
/// the loader already answers [`ManifestReject::UnsupportedVersion`] for them.
#[must_use]
pub fn pipeline_manifest_migration_sources() -> Vec<u32> {
    Vec::new()
}

/// Entry kinds this build writes and understands ([`ManifestEntry::kind`]).
pub mod kinds {
    /// A pipeline created through a raw device call: only its call site is known.
    pub const PIPELINE: &str = "pipeline";
    /// A render pipeline outside a typed frame key, with its canonical description.
    pub const RENDER: &str = "render";
    /// A compute pipeline outside a typed frame key, with its canonical description.
    pub const COMPUTE: &str = "compute";
    /// A pipeline of the frame's forward pipeline set; the entry key is the set's key.
    pub const FORWARD_SET: &str = "forward_set";
    /// A GPU-driven color pipeline variant; the entry key is the variant's key.
    pub const GPU_DRIVEN_COLOR: &str = "gpu_driven_color";
    /// A GPU-driven depth pipeline variant; the entry key is the variant's key.
    pub const GPU_DRIVEN_DEPTH: &str = "gpu_driven_depth";
    /// A frame configuration a renderer drew (ADR-14836): the entry key is the frame recipe
    /// replay draws again ([`crate::pipeline_replay`]); it counts no creations of its own.
    pub const FRAME: &str = "frame";
    /// Every kind above.
    pub const ALL: [&str; 7] = [
        PIPELINE,
        RENDER,
        COMPUTE,
        FORWARD_SET,
        GPU_DRIVEN_COLOR,
        GPU_DRIVEN_DEPTH,
        FRAME,
    ];
}

/// What a manifest depends on: a manifest from another device, driver, wgpu version, engine
/// build or game content loads empty ([`ManifestReject::KeyMismatch`]).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestKey {
    /// Backend name (`Vulkan`, `Metal`, `Dx12`, `Gl`).
    pub backend: String,
    /// PCI vendor id.
    pub vendor: u32,
    /// PCI device id.
    pub device: u32,
    /// Driver name.
    pub driver: String,
    /// Driver version string.
    pub driver_info: String,
    /// wgpu version of the build ([`crate::pipeline_cache::WGPU_VERSION`]).
    pub wgpu: String,
    /// Engine crate version.
    pub engine: String,
    /// Engine shader hash folded with the game's content salt
    /// ([`crate::pipeline_cache::engine_shader_hash`], [`crate::pipeline_cache::set_content_salt`]).
    pub shaders: String,
}

impl ManifestKey {
    /// The key of a run on `info` with this build and the current content salt. Unlike the
    /// driver cache's key this exists on every backend.
    #[must_use]
    pub fn for_adapter(info: &wgpu::AdapterInfo) -> Self {
        Self {
            backend: format!("{:?}", info.backend),
            vendor: info.vendor,
            device: info.device,
            driver: info.driver.clone(),
            driver_info: info.driver_info.clone(),
            wgpu: crate::pipeline_cache::WGPU_VERSION.to_string(),
            engine: env!("CARGO_PKG_VERSION").to_string(),
            shaders: crate::pipeline_cache::salted_shader_hash(),
        }
    }

    /// The first field where `self` (a file's key) and `current` differ, with both values.
    #[must_use]
    pub fn mismatch(&self, current: &Self) -> Option<ManifestReject> {
        let fields: [(&'static str, String, String); 8] = [
            ("backend", self.backend.clone(), current.backend.clone()),
            (
                "vendor",
                format!("{:#x}", self.vendor),
                format!("{:#x}", current.vendor),
            ),
            (
                "device",
                format!("{:#x}", self.device),
                format!("{:#x}", current.device),
            ),
            ("driver", self.driver.clone(), current.driver.clone()),
            (
                "driver_info",
                self.driver_info.clone(),
                current.driver_info.clone(),
            ),
            ("wgpu", self.wgpu.clone(), current.wgpu.clone()),
            ("engine", self.engine.clone(), current.engine.clone()),
            ("shaders", self.shaders.clone(), current.shaders.clone()),
        ];
        fields
            .into_iter()
            .find(|(_, recorded, now)| recorded != now)
            .map(|(field, recorded, current)| ManifestReject::KeyMismatch {
                field,
                recorded,
                current,
            })
    }
}

/// One pipeline (or one set of identical creations) a run made.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestEntry {
    /// What the entry describes ([`kinds`]); a kind this build does not know is skipped on load.
    pub kind: String,
    /// The typed frame key's canonical text (`forward_set`, `gpu_driven_color`,
    /// `gpu_driven_depth`), or the frame recipe (`frame`); empty for the generic kinds.
    pub key: String,
    /// The engine source location that created the pipeline (`file:line:column`).
    pub site: String,
    /// Canonical description of the pipeline descriptor (stage, label, entry points, targets,
    /// primitive, depth and multisample state); empty when created through a raw device call.
    pub desc: String,
    /// Usage tags active while it was created (sorted, unique).
    pub tags: Vec<String>,
    /// How many times a pipeline with this identity was created (saturating).
    pub created: u32,
    /// Frame clock of the first creation.
    pub first_frame: u64,
    /// Frame clock of the last creation.
    pub last_frame: u64,
}

impl ManifestEntry {
    /// The fields that make two entries the same pipeline (kind, key, site and description).
    fn identity(&self) -> String {
        identity(&self.kind, &self.key, &self.site, &self.desc)
    }
}

fn identity(kind: &str, key: &str, site: &str, desc: &str) -> String {
    // The unit separator never appears in Debug-formatted descriptors or source paths.
    format!("{kind}\u{1f}{key}\u{1f}{site}\u{1f}{desc}")
}

/// A recorded pipeline manifest.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PipelineManifest {
    /// The device and build the manifest belongs to.
    pub key: ManifestKey,
    /// Entries in first-creation order.
    pub entries: Vec<ManifestEntry>,
}

impl PipelineManifest {
    /// An empty manifest for `key`.
    #[must_use]
    pub fn new(key: ManifestKey) -> Self {
        Self {
            key,
            entries: Vec::new(),
        }
    }

    /// Creations the manifest counts: the sum of every entry's [`ManifestEntry::created`].
    #[must_use]
    pub fn creations(&self) -> u64 {
        self.entries.iter().map(|e| u64::from(e.created)).sum()
    }

    /// The entries carrying `tag`, under the same key.
    #[must_use]
    pub fn with_tag(&self, tag: &str) -> Self {
        Self {
            key: self.key.clone(),
            entries: self
                .entries
                .iter()
                .filter(|e| e.tags.iter().any(|t| t == tag))
                .cloned()
                .collect(),
        }
    }

    /// Adds `other`'s entries: an entry with the same identity sums its creations (saturating),
    /// widens its frame range and unions its tags; a new one is appended.
    ///
    /// # Errors
    ///
    /// [`ManifestReject::KeyMismatch`] when the two manifests belong to different devices or
    /// builds; `self` is unchanged then.
    pub fn merge(&mut self, other: &Self) -> Result<(), ManifestReject> {
        if let Some(reject) = other.key.mismatch(&self.key) {
            return Err(reject);
        }
        let mut index: HashMap<String, usize> = self
            .entries
            .iter()
            .enumerate()
            .map(|(i, e)| (e.identity(), i))
            .collect();
        for entry in &other.entries {
            match index.get(&entry.identity()) {
                Some(&i) => {
                    let mine = &mut self.entries[i];
                    mine.created = mine.created.saturating_add(entry.created);
                    mine.first_frame = mine.first_frame.min(entry.first_frame);
                    mine.last_frame = mine.last_frame.max(entry.last_frame);
                    union_tags(&mut mine.tags, &entry.tags);
                }
                None => {
                    index.insert(entry.identity(), self.entries.len());
                    self.entries.push(entry.clone());
                }
            }
        }
        Ok(())
    }

    /// Drops the entries last created before frame `frame`; returns how many were dropped.
    pub fn prune_before(&mut self, frame: u64) -> usize {
        let before = self.entries.len();
        self.entries.retain(|e| e.last_frame >= frame);
        before - self.entries.len()
    }

    /// The file bytes of this manifest (see the module docs for the layout).
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        // Plain strings and integers always serialize; an error here would be a ron bug, and an
        // empty body still decodes to a rejected (empty) manifest rather than a wrong one.
        let body = ron::ser::to_string(self).unwrap_or_default().into_bytes();
        let mut out = Vec::with_capacity(HEADER_LEN + body.len());
        out.extend_from_slice(&MANIFEST_MAGIC);
        out.extend_from_slice(&MANIFEST_VERSION.to_le_bytes());
        out.extend_from_slice(&(body.len() as u64).to_le_bytes());
        out.extend_from_slice(blake3::hash(&body).as_bytes());
        out.extend_from_slice(&body);
        out
    }

    /// Writes [`Self::encode`] to `path` atomically (a temporary file renamed over it); returns
    /// the bytes written.
    ///
    /// # Errors
    ///
    /// The file system's error.
    pub fn save(&self, path: &Path) -> std::io::Result<u64> {
        let bytes = self.encode();
        crate::pipeline_cache::write_atomic(path, &bytes)?;
        Ok(bytes.len() as u64)
    }
}

fn union_tags(into: &mut Vec<String>, from: &[String]) {
    for tag in from {
        if !into.contains(tag) {
            into.push(tag.clone());
        }
    }
    into.sort();
}

/// Why a manifest file loaded empty.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ManifestReject {
    /// Shorter than its header or than the body length the header declares.
    Truncated,
    /// Not a manifest file.
    BadMagic,
    /// A format version this build does not read.
    UnsupportedVersion(u32),
    /// The header declares a body over [`MANIFEST_MAX_BYTES`].
    TooLarge(u64),
    /// Bytes after the declared body.
    TrailingBytes,
    /// The body's hash does not match the header's.
    ChecksumMismatch,
    /// The body is not a manifest (the parser's message).
    Malformed(String),
    /// The manifest belongs to another device or build: the first differing key field.
    KeyMismatch {
        /// The [`ManifestKey`] field that differs.
        field: &'static str,
        /// The file's value.
        recorded: String,
        /// The running device's value.
        current: String,
    },
    /// The file could not be read.
    Io(String),
}

impl ManifestReject {
    /// A stable lowercase code for the reason (`truncated`, `bad_magic`, `unsupported_version`,
    /// `too_large`, `trailing_bytes`, `checksum_mismatch`, `malformed`, `key_mismatch`, `io`).
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Truncated => "truncated",
            Self::BadMagic => "bad_magic",
            Self::UnsupportedVersion(_) => "unsupported_version",
            Self::TooLarge(_) => "too_large",
            Self::TrailingBytes => "trailing_bytes",
            Self::ChecksumMismatch => "checksum_mismatch",
            Self::Malformed(_) => "malformed",
            Self::KeyMismatch { .. } => "key_mismatch",
            Self::Io(_) => "io",
        }
    }
}

impl std::fmt::Display for ManifestReject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Truncated => write!(f, "the manifest file is truncated"),
            Self::BadMagic => write!(f, "not a pipeline manifest file"),
            Self::UnsupportedVersion(v) => {
                write!(
                    f,
                    "manifest format version {v} (this build reads {MANIFEST_VERSION})"
                )
            }
            Self::TooLarge(n) => write!(
                f,
                "manifest body of {n} bytes is over the {MANIFEST_MAX_BYTES} limit"
            ),
            Self::TrailingBytes => write!(f, "bytes follow the manifest body"),
            Self::ChecksumMismatch => write!(f, "the manifest body does not match its checksum"),
            Self::Malformed(err) => write!(f, "the manifest body does not parse: {err}"),
            Self::KeyMismatch {
                field,
                recorded,
                current,
            } => write!(
                f,
                "recorded for another {field} ({recorded:?}; this run has {current:?})"
            ),
            Self::Io(err) => write!(f, "the manifest file could not be read: {err}"),
        }
    }
}

/// A loaded manifest: the entries this run may use, and why any were left out.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ManifestLoad {
    /// The usable entries: empty when `rejected` is set.
    pub manifest: PipelineManifest,
    /// Entries skipped because their kind is unknown to this build.
    pub skipped_unknown: usize,
    /// Why the whole file was rejected (`None` when it loaded).
    pub rejected: Option<ManifestReject>,
}

impl ManifestLoad {
    fn rejected(reason: ManifestReject) -> Self {
        Self {
            rejected: Some(reason),
            ..Self::default()
        }
    }
}

/// Loads manifest file bytes. `current` is the running device's key: a file recorded under a
/// different one loads empty with [`ManifestReject::KeyMismatch`]; `None` skips the check (tools
/// that read a manifest without a device).
#[must_use]
pub fn load(bytes: &[u8], current: Option<&ManifestKey>) -> ManifestLoad {
    let Some((header, rest)) = bytes.split_first_chunk::<HEADER_LEN>() else {
        return ManifestLoad::rejected(if bytes.len() >= 4 && bytes[..4] != MANIFEST_MAGIC {
            ManifestReject::BadMagic
        } else {
            ManifestReject::Truncated
        });
    };
    if header[..4] != MANIFEST_MAGIC {
        return ManifestLoad::rejected(ManifestReject::BadMagic);
    }
    let le_u32 = |b: &[u8]| b.try_into().map_or(0, u32::from_le_bytes);
    let le_u64 = |b: &[u8]| b.try_into().map_or(0, u64::from_le_bytes);
    let version = le_u32(&header[4..8]);
    if version != MANIFEST_VERSION {
        return ManifestLoad::rejected(ManifestReject::UnsupportedVersion(version));
    }
    let body_len = le_u64(&header[8..16]);
    if body_len > MANIFEST_MAX_BYTES {
        return ManifestLoad::rejected(ManifestReject::TooLarge(body_len));
    }
    // Bounded by MANIFEST_MAX_BYTES above, so the conversion holds on 32-bit targets too.
    let body_len = usize::try_from(body_len).unwrap_or(usize::MAX);
    if rest.len() < body_len {
        return ManifestLoad::rejected(ManifestReject::Truncated);
    }
    if rest.len() > body_len {
        return ManifestLoad::rejected(ManifestReject::TrailingBytes);
    }
    if blake3::hash(rest).as_bytes()[..] != header[16..48] {
        return ManifestLoad::rejected(ManifestReject::ChecksumMismatch);
    }
    let text = match std::str::from_utf8(rest) {
        Ok(text) => text,
        Err(err) => return ManifestLoad::rejected(ManifestReject::Malformed(err.to_string())),
    };
    let mut manifest: PipelineManifest = match ron::from_str(text) {
        Ok(manifest) => manifest,
        Err(err) => return ManifestLoad::rejected(ManifestReject::Malformed(err.to_string())),
    };
    if let Some(reject) = current.and_then(|current| manifest.key.mismatch(current)) {
        return ManifestLoad::rejected(reject);
    }
    let before = manifest.entries.len();
    manifest.entries.retain(|e| kinds::ALL.contains(&e.kind.as_str()));
    ManifestLoad {
        skipped_unknown: before - manifest.entries.len(),
        manifest,
        rejected: None,
    }
}

/// [`load`] on a file's contents; a read error loads empty with [`ManifestReject::Io`].
#[must_use]
pub fn load_file(path: &Path, current: Option<&ManifestKey>) -> ManifestLoad {
    match std::fs::metadata(path) {
        Ok(meta) if meta.len() > MANIFEST_MAX_BYTES + HEADER_LEN as u64 => {
            return ManifestLoad::rejected(ManifestReject::TooLarge(meta.len()));
        }
        Err(err) => return ManifestLoad::rejected(ManifestReject::Io(err.to_string())),
        Ok(_) => {}
    }
    match std::fs::read(path) {
        Ok(bytes) => load(&bytes, current),
        Err(err) => ManifestLoad::rejected(ManifestReject::Io(err.to_string())),
    }
}

// ---------------------------------------------------------------------------------------------
// Recording
// ---------------------------------------------------------------------------------------------

/// A typed frame key every pipeline created inside it is charged to ([`scope`]).
#[derive(Debug)]
pub(crate) struct ManifestScope {
    kind: &'static str,
    key: String,
}

thread_local! {
    /// The frame key scope of the pipelines this thread creates.
    // The initializer is `const`; clippy misfires on Android's emulated-TLS expansion of `thread_local!`.
    #[allow(clippy::missing_const_for_thread_local)]
    static SCOPE: std::cell::RefCell<Option<Arc<ManifestScope>>> = const { std::cell::RefCell::new(None) };
}

/// Restores the previous frame key scope when dropped ([`scope`], [`enter`]).
#[must_use = "the scope ends when dropped"]
pub(crate) struct ScopeGuard(Option<Option<Arc<ManifestScope>>>);

impl Drop for ScopeGuard {
    fn drop(&mut self) {
        if let Some(previous) = self.0.take() {
            SCOPE.with(|cell| *cell.borrow_mut() = previous);
        }
    }
}

/// Charges the pipelines this thread creates to the typed frame key `key()` of `kind` until the
/// guard drops. The key text is only built while a session records.
pub(crate) fn scope(kind: &'static str, key: impl FnOnce() -> String) -> ScopeGuard {
    if !RECORDING.load(Ordering::Relaxed) {
        return ScopeGuard(None);
    }
    enter(Some(Arc::new(ManifestScope { kind, key: key() })))
}

/// The frame key scope of this thread, for a helper thread to [`enter`] (it builds pipelines of
/// the same set).
pub(crate) fn current_scope() -> Option<Arc<ManifestScope>> {
    if !RECORDING.load(Ordering::Relaxed) {
        return None;
    }
    SCOPE.with(|cell| cell.borrow().clone())
}

/// Makes `scope` this thread's frame key scope until the guard drops (a helper thread adopting
/// its parent's [`current_scope`]). `None` leaves the thread's scope alone.
pub(crate) fn enter(scope: Option<Arc<ManifestScope>>) -> ScopeGuard {
    match scope {
        None => ScopeGuard(None),
        Some(scope) => ScopeGuard(Some(SCOPE.with(|cell| cell.borrow_mut().replace(scope)))),
    }
}

/// A creation [`crate::pipeline_cache::cache_for`] noted whose descriptor has not arrived yet.
#[derive(Debug)]
struct Pending {
    site: String,
    scope: Option<Arc<ManifestScope>>,
    frame: u64,
}

/// One recording session's state.
#[derive(Debug, Default)]
struct Recorder {
    key: Option<ManifestKey>,
    path: Option<PathBuf>,
    tags: Vec<String>,
    entries: Vec<ManifestEntry>,
    index: HashMap<String, usize>,
    pending: HashMap<ThreadId, Pending>,
}

impl Recorder {
    fn new(key: Option<ManifestKey>, path: Option<PathBuf>) -> Self {
        Self {
            key,
            path,
            ..Self::default()
        }
    }

    /// A creation on `thread`: the thread's previous creation without a descriptor becomes a
    /// site-only entry, this one waits for its descriptor.
    fn note_create(&mut self, thread: ThreadId, site: String, scope: Option<Arc<ManifestScope>>, frame: u64) {
        if let Some(previous) = self.pending.insert(thread, Pending { site, scope, frame }) {
            self.commit(previous, None);
        }
    }

    /// A descriptor compiled on `thread` at `at`'s site. It completes the thread's pending
    /// creation when both name the same source file (the cache argument and the create call sit
    /// in one descriptor literal). Otherwise the pending creation was a raw-device one and becomes
    /// a site-only entry, and the descriptor is a creation of its own at `at`: a site that passes
    /// no pipeline cache, or one whose cache was looked up before the session started.
    fn note_desc(&mut self, thread: ThreadId, stage: &'static str, desc: String, at: Pending) {
        let pending = match self.pending.remove(&thread) {
            Some(pending) if site_file(&pending.site) == site_file(&at.site) => pending,
            Some(raw) => {
                self.commit(raw, None);
                at
            }
            None => at,
        };
        self.commit(pending, Some((stage, desc)));
    }

    fn commit(&mut self, pending: Pending, desc: Option<(&'static str, String)>) {
        let (kind, key) = match (&pending.scope, &desc) {
            (Some(scope), _) => (scope.kind, scope.key.clone()),
            (None, Some((stage, _))) => (*stage, String::new()),
            (None, None) => (kinds::PIPELINE, String::new()),
        };
        let desc = desc.map(|(_, desc)| desc).unwrap_or_default();
        let id = identity(kind, &key, &pending.site, &desc);
        let i = match self.index.get(&id) {
            Some(&i) => i,
            None => {
                self.index.insert(id, self.entries.len());
                self.entries.push(ManifestEntry {
                    kind: kind.to_string(),
                    key,
                    site: pending.site,
                    desc,
                    tags: Vec::new(),
                    created: 0,
                    first_frame: pending.frame,
                    last_frame: pending.frame,
                });
                self.entries.len() - 1
            }
        };
        let tags = self.tags.clone();
        let entry = &mut self.entries[i];
        entry.created = entry.created.saturating_add(1);
        entry.first_frame = entry.first_frame.min(pending.frame);
        entry.last_frame = entry.last_frame.max(pending.frame);
        union_tags(&mut entry.tags, &tags);
    }

    /// A frame recipe drawn at `frame`: a [`kinds::FRAME`] entry with no creations, its frame
    /// stats and tags updated when the same recipe was drawn before.
    fn note_recipe(&mut self, key: String, frame: u64) {
        let id = identity(kinds::FRAME, &key, "", "");
        let i = match self.index.get(&id) {
            Some(&i) => i,
            None => {
                self.index.insert(id, self.entries.len());
                self.entries.push(ManifestEntry {
                    kind: kinds::FRAME.to_string(),
                    key,
                    first_frame: frame,
                    last_frame: frame,
                    ..ManifestEntry::default()
                });
                self.entries.len() - 1
            }
        };
        let tags = self.tags.clone();
        let entry = &mut self.entries[i];
        entry.first_frame = entry.first_frame.min(frame);
        entry.last_frame = entry.last_frame.max(frame);
        union_tags(&mut entry.tags, &tags);
    }

    fn finish(mut self) -> RecordedManifest {
        let mut pending: Vec<Pending> = self.pending.drain().map(|(_, p)| p).collect();
        pending.sort_by_key(|p| p.frame);
        for p in pending {
            self.commit(p, None);
        }
        RecordedManifest {
            manifest: PipelineManifest {
                key: self.key.unwrap_or_default(),
                entries: self.entries,
            },
            path: self.path,
        }
    }

    fn creations(&self) -> u64 {
        self.entries.iter().map(|e| u64::from(e.created)).sum::<u64>() + self.pending.len() as u64
    }
}

/// Fast check on the pipeline creation path: one relaxed load while no session records.
static RECORDING: AtomicBool = AtomicBool::new(false);
/// A recording session waits for the first frame to learn its device key.
static KEY_PENDING: AtomicBool = AtomicBool::new(false);
/// The main view's frame clock, for entry frame stats.
static FRAME: AtomicU64 = AtomicU64::new(0);
/// The recording session.
static RECORDER: Mutex<Option<Recorder>> = Mutex::new(None);

/// The file part of a `file:line:column` site.
fn site_file(site: &str) -> &str {
    site.rsplitn(3, ':').last().unwrap_or(site)
}

/// The creation state of a call at `site` on this thread now.
fn pending_at(site: &std::panic::Location<'_>) -> Pending {
    Pending {
        site: format!("{}:{}:{}", site.file(), site.line(), site.column()),
        scope: SCOPE.with(|cell| cell.borrow().clone()),
        frame: FRAME.load(Ordering::Relaxed),
    }
}

fn recorder() -> std::sync::MutexGuard<'static, Option<Recorder>> {
    RECORDER.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A finished recording session.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecordedManifest {
    /// What the session recorded.
    pub manifest: PipelineManifest,
    /// Where the session was asked to save it (`None` for an in-memory session).
    pub path: Option<PathBuf>,
}

impl RecordedManifest {
    /// Saves the manifest to [`Self::path`] when there is one; returns the bytes written
    /// (`Ok(None)` without a path).
    ///
    /// # Errors
    ///
    /// The file system's error.
    pub fn save(&self) -> std::io::Result<Option<u64>> {
        self.path
            .as_deref()
            .map(|path| self.manifest.save(path))
            .transpose()
    }
}

/// Starts a recording session; returns the session it replaces (finished, not saved).
///
/// `key` is the device key; `None` takes it from the next frame a [`crate::FrameRenderer`]
/// renders. `path` is kept for the caller to save to ([`RecordedManifest::save`]).
pub fn start(key: Option<ManifestKey>, path: Option<PathBuf>) -> Option<RecordedManifest> {
    let mut slot = recorder();
    KEY_PENDING.store(key.is_none(), Ordering::Relaxed);
    let previous = slot.replace(Recorder::new(key, path));
    RECORDING.store(true, Ordering::Release);
    previous.map(Recorder::finish)
}

/// Ends the recording session and returns what it recorded (`None` when none was recording).
/// A creation whose descriptor had not arrived yet keeps its call site only.
pub fn take() -> Option<RecordedManifest> {
    let mut slot = recorder();
    RECORDING.store(false, Ordering::Release);
    KEY_PENDING.store(false, Ordering::Relaxed);
    slot.take().map(Recorder::finish)
}

/// Sets the usage tags the session's next creations carry (a level or menu name, so a replay
/// can filter with [`PipelineManifest::with_tag`]). Tags are sorted and deduplicated.
pub fn set_tags<S: AsRef<str>>(tags: &[S]) {
    if let Some(rec) = recorder().as_mut() {
        rec.tags = tags.iter().map(|t| t.as_ref().to_string()).collect();
        rec.tags.sort();
        rec.tags.dedup();
    }
}

/// Whether a session records.
#[must_use]
pub fn recording() -> bool {
    RECORDING.load(Ordering::Acquire)
}

/// The recording session's state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ManifestStatus {
    /// A session records.
    pub recording: bool,
    /// Where the session saves (`None` for an in-memory session or none).
    pub path: Option<PathBuf>,
    /// Distinct entries so far.
    pub entries: usize,
    /// Creations so far, including ones whose descriptor has not arrived.
    pub creations: u64,
    /// The session knows its device key (it learns it at the first frame otherwise).
    pub key_known: bool,
    /// The current usage tags.
    pub tags: Vec<String>,
}

/// The recording session's state.
#[must_use]
pub fn status() -> ManifestStatus {
    recorder()
        .as_ref()
        .map_or_else(ManifestStatus::default, |rec| ManifestStatus {
            recording: true,
            path: rec.path.clone(),
            entries: rec.entries.len(),
            creations: rec.creations(),
            key_known: rec.key.is_some(),
            tags: rec.tags.clone(),
        })
}

/// The main view's frame clock advanced to `frame` on `adapter`'s device: entry frame stats
/// use it, and a session without a key takes this device's.
pub(crate) fn note_frame(frame: u64, adapter: &wgpu::Adapter) {
    FRAME.store(frame, Ordering::Relaxed);
    if KEY_PENDING.load(Ordering::Relaxed) {
        let key = ManifestKey::for_adapter(&adapter.get_info());
        if let Some(rec) = recorder().as_mut()
            && rec.key.is_none()
        {
            rec.key = Some(key);
        }
        KEY_PENDING.store(false, Ordering::Relaxed);
    }
}

/// A frame recipe (`key`, [`crate::pipeline_replay`]) the main view drew this frame.
pub(crate) fn note_recipe(key: String) {
    if !RECORDING.load(Ordering::Relaxed) {
        return;
    }
    let frame = FRAME.load(Ordering::Relaxed);
    if let Some(rec) = recorder().as_mut() {
        rec.note_recipe(key, frame);
    }
}

/// One pipeline creation at `site` ([`crate::pipeline_cache::cache_for`]).
pub(crate) fn note_create(site: &std::panic::Location<'_>) {
    if !RECORDING.load(Ordering::Relaxed) {
        return;
    }
    let Pending { site, scope, frame } = pending_at(site);
    if let Some(rec) = recorder().as_mut() {
        rec.note_create(std::thread::current().id(), site, scope, frame);
    }
}

/// The descriptor of the render pipeline this thread is creating at `site`.
pub(crate) fn note_render(desc: &wgpu::RenderPipelineDescriptor<'_>, site: &std::panic::Location<'_>) {
    if !RECORDING.load(Ordering::Relaxed) {
        return;
    }
    let text = describe_render(desc);
    let at = pending_at(site);
    if let Some(rec) = recorder().as_mut() {
        rec.note_desc(std::thread::current().id(), kinds::RENDER, text, at);
    }
}

/// The descriptor of the compute pipeline this thread is creating at `site`.
pub(crate) fn note_compute(desc: &wgpu::ComputePipelineDescriptor<'_>, site: &std::panic::Location<'_>) {
    if !RECORDING.load(Ordering::Relaxed) {
        return;
    }
    let text = describe_compute(desc);
    let at = pending_at(site);
    if let Some(rec) = recorder().as_mut() {
        rec.note_desc(std::thread::current().id(), kinds::COMPUTE, text, at);
    }
}

/// Canonical text of a render pipeline descriptor. wgpu's `Debug` output of its state types is
/// stable within one wgpu version, which is part of the [`ManifestKey`].
fn describe_render(desc: &wgpu::RenderPipelineDescriptor<'_>) -> String {
    let fragment = desc.fragment.as_ref();
    format!(
        "stage=render;label={};vs={};fs={};targets={:?};primitive={:?};depth={:?};samples={};alpha_to_coverage={};multiview={:?}",
        desc.label.unwrap_or(""),
        desc.vertex.entry_point.unwrap_or(""),
        fragment.map_or("", |f| f.entry_point.unwrap_or("")),
        fragment.map(|f| f.targets).unwrap_or(&[]),
        desc.primitive,
        desc.depth_stencil,
        desc.multisample.count,
        desc.multisample.alpha_to_coverage_enabled,
        desc.multiview_mask,
    )
}

/// Canonical text of a compute pipeline descriptor.
fn describe_compute(desc: &wgpu::ComputePipelineDescriptor<'_>) -> String {
    format!(
        "stage=compute;label={};entry={}",
        desc.label.unwrap_or(""),
        desc.entry_point.unwrap_or("")
    )
}

impl crate::FrameRenderer {
    /// Starts recording a pipeline manifest of the pipelines created from now on (process-wide),
    /// to save at `path` when [`Self::take_pipeline_manifest`] ends the session. The device key
    /// comes from the next frame this renderer draws. A session already recording is ended and
    /// saved to its own path first.
    ///
    /// # Errors
    ///
    /// Saving the replaced session failed (the new session records regardless).
    pub fn record_pipeline_manifest(&mut self, path: impl Into<PathBuf>) -> std::io::Result<()> {
        match start(None, Some(path.into())) {
            Some(previous) => previous.save().map(|_| ()),
            None => Ok(()),
        }
    }

    /// Ends the recording session, saves it to its path and returns the manifest (`None` when
    /// none was recording). A failed save is logged; the manifest is returned either way.
    pub fn take_pipeline_manifest(&mut self) -> Option<PipelineManifest> {
        let recorded = take()?;
        if let Err(err) = recorded.save() {
            tracing::warn!(path = ?recorded.path, %err, "pipeline manifest not saved");
        }
        Some(recorded.manifest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> ManifestKey {
        ManifestKey {
            backend: "Vulkan".into(),
            vendor: 0x10de,
            device: 0x2704,
            driver: "NVIDIA".into(),
            driver_info: "580.1".into(),
            wgpu: "30".into(),
            engine: "0.9.0".into(),
            shaders: "0123456789abcdef".into(),
        }
    }

    fn entry(kind: &str, site: &str) -> ManifestEntry {
        ManifestEntry {
            kind: kind.into(),
            site: site.into(),
            created: 1,
            ..ManifestEntry::default()
        }
    }

    fn sample() -> PipelineManifest {
        PipelineManifest {
            key: key(),
            entries: vec![
                ManifestEntry {
                    kind: kinds::FORWARD_SET.into(),
                    key: "format=Rgba16Float;samples=1".into(),
                    site: "src/a.rs:1:1".into(),
                    desc: "stage=render;label=forward".into(),
                    tags: vec!["level1".into()],
                    created: 2,
                    first_frame: 1,
                    last_frame: 3,
                },
                entry(kinds::COMPUTE, "src/b.rs:2:2"),
                entry(kinds::PIPELINE, "src/c.rs:3:3"),
            ],
        }
    }

    #[test]
    fn a_manifest_round_trips_through_its_file_bytes() {
        let m = sample();
        let loaded = load(&m.encode(), Some(&key()));
        assert_eq!(loaded.rejected, None);
        assert_eq!(loaded.skipped_unknown, 0);
        assert_eq!(loaded.manifest, m);
    }

    #[test]
    fn a_driver_version_mismatch_loads_empty_with_the_field_named() {
        let mut other = key();
        other.driver_info = "581.0".into();
        let loaded = load(&sample().encode(), Some(&other));
        assert!(loaded.manifest.entries.is_empty());
        let reason = loaded.rejected.expect("rejected");
        assert_eq!(reason.code(), "key_mismatch");
        assert!(matches!(
            reason,
            ManifestReject::KeyMismatch {
                field: "driver_info",
                ..
            }
        ));
        assert!(reason.to_string().contains("driver_info"));
    }

    #[test]
    fn an_unknown_kind_is_skipped_and_counted_while_the_rest_load() {
        let mut m = sample();
        m.entries.push(entry("mesh_shader_variant", "src/d.rs:4:4"));
        let loaded = load(&m.encode(), Some(&key()));
        assert_eq!(loaded.rejected, None);
        assert_eq!(loaded.skipped_unknown, 1);
        assert_eq!(loaded.manifest.entries, sample().entries);
    }

    #[test]
    fn truncated_and_corrupted_files_load_empty_with_a_reason() {
        let bytes = sample().encode();
        for cut in [0, 3, 10, HEADER_LEN - 1, HEADER_LEN, bytes.len() - 1] {
            let loaded = load(&bytes[..cut], None);
            assert!(loaded.manifest.entries.is_empty(), "cut at {cut}");
            assert_eq!(loaded.rejected, Some(ManifestReject::Truncated), "cut at {cut}");
        }
        let mut flipped = bytes.clone();
        let last = flipped.len() - 2;
        flipped[last] ^= 0x20;
        assert_eq!(
            load(&flipped, None).rejected,
            Some(ManifestReject::ChecksumMismatch)
        );
        let mut magic = bytes.clone();
        magic[0] = b'X';
        assert_eq!(load(&magic, None).rejected, Some(ManifestReject::BadMagic));
        let mut version = bytes.clone();
        version[4] = 9;
        assert_eq!(
            load(&version, None).rejected,
            Some(ManifestReject::UnsupportedVersion(9))
        );
        let mut long = bytes.clone();
        long.push(0);
        assert_eq!(load(&long, None).rejected, Some(ManifestReject::TrailingBytes));
        let mut huge = bytes;
        huge[8..16].copy_from_slice(&u64::MAX.to_le_bytes());
        assert_eq!(
            load(&huge, None).rejected,
            Some(ManifestReject::TooLarge(u64::MAX))
        );
    }

    #[test]
    fn a_body_that_is_not_a_manifest_is_malformed() {
        let body = b"(not: a manifest)";
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&MANIFEST_MAGIC);
        bytes.extend_from_slice(&MANIFEST_VERSION.to_le_bytes());
        bytes.extend_from_slice(&(body.len() as u64).to_le_bytes());
        bytes.extend_from_slice(blake3::hash(body).as_bytes());
        bytes.extend_from_slice(body);
        let loaded = load(&bytes, None);
        assert_eq!(loaded.rejected.map(|r| r.code()), Some("malformed"));
        assert!(loaded.manifest.entries.is_empty());
    }

    #[test]
    fn the_tag_filter_keeps_only_tagged_entries() {
        let m = sample();
        let level = m.with_tag("level1");
        assert_eq!(level.entries.len(), 1);
        assert_eq!(level.entries[0].kind, kinds::FORWARD_SET);
        assert!(m.with_tag("menu").entries.is_empty());
    }

    #[test]
    fn merge_sums_matching_entries_and_prune_drops_stale_ones() {
        let mut a = sample();
        let mut b = sample();
        b.entries[0].created = u32::MAX;
        b.entries[0].last_frame = 9;
        b.entries[0].tags = vec!["boss".into()];
        b.entries.push(entry(kinds::RENDER, "src/e.rs:5:5"));
        a.merge(&b).expect("same key");
        assert_eq!(a.entries.len(), 4);
        assert_eq!(a.entries[0].created, u32::MAX, "saturates");
        assert_eq!((a.entries[0].first_frame, a.entries[0].last_frame), (1, 9));
        assert_eq!(a.entries[0].tags, vec!["boss".to_string(), "level1".to_string()]);
        assert_eq!(a.prune_before(1), 3);
        assert_eq!(a.entries.len(), 1);

        let mut other = sample();
        other.key.device = 1;
        let before = sample();
        let mut mine = sample();
        assert!(matches!(
            mine.merge(&other),
            Err(ManifestReject::KeyMismatch { field: "device", .. })
        ));
        assert_eq!(mine, before);
    }

    /// A compile at `site` with no frame key scope.
    fn at(site: &str, frame: u64) -> Pending {
        Pending {
            site: site.into(),
            scope: None,
            frame,
        }
    }

    #[test]
    fn a_session_counts_every_creation_once_and_a_rerun_adds_no_entry() {
        let thread = std::thread::current().id();
        let mut rec = Recorder::new(Some(key()), None);
        let scope = Arc::new(ManifestScope {
            kind: kinds::FORWARD_SET,
            key: "format=Bgra8UnormSrgb".into(),
        });
        for frame in [1, 2] {
            rec.note_create(thread, "src/f.rs:1:1".into(), None, frame);
            rec.note_desc(
                thread,
                kinds::RENDER,
                "stage=render;label=a".into(),
                at("src/f.rs:1:0", frame),
            );
            rec.note_create(thread, "src/f.rs:2:1".into(), Some(scope.clone()), frame);
            rec.note_desc(
                thread,
                kinds::RENDER,
                "stage=render;label=b".into(),
                at("src/f.rs:2:0", frame),
            );
            // A raw-device creation: no descriptor follows.
            rec.note_create(thread, "src/f.rs:3:1".into(), None, frame);
        }
        assert_eq!(rec.creations(), 6);
        let m = rec.finish().manifest;
        assert_eq!(m.entries.len(), 3, "the second frame repeats the first");
        assert_eq!(m.creations(), 6);
        let kinds_seen: Vec<&str> = m.entries.iter().map(|e| e.kind.as_str()).collect();
        assert_eq!(kinds_seen, [kinds::RENDER, kinds::FORWARD_SET, kinds::PIPELINE]);
        assert_eq!(m.entries[1].key, "format=Bgra8UnormSrgb");
        assert!(m.entries.iter().all(|e| (e.first_frame, e.last_frame) == (1, 2)));
    }

    #[test]
    fn a_descriptor_without_a_noted_creation_is_a_creation_at_its_own_site() {
        let thread = std::thread::current().id();
        let mut rec = Recorder::new(None, None);
        rec.note_desc(
            thread,
            kinds::COMPUTE,
            "stage=compute;label=x".into(),
            at("src/u.rs:9:5", 4),
        );
        let finished = rec.finish();
        let entries = &finished.manifest.entries;
        assert_eq!(entries.len(), 1);
        assert_eq!(
            (
                entries[0].kind.as_str(),
                entries[0].site.as_str(),
                entries[0].desc.as_str()
            ),
            (kinds::COMPUTE, "src/u.rs:9:5", "stage=compute;label=x")
        );
        assert_eq!((entries[0].created, entries[0].first_frame), (1, 4));
        assert_eq!(finished.manifest.key, ManifestKey::default());
    }

    #[test]
    fn a_raw_creation_keeps_no_descriptor_from_another_file() {
        let thread = std::thread::current().id();
        let mut rec = Recorder::new(None, None);
        rec.note_create(thread, "crates/t/src/raw.rs:10:20".into(), None, 1);
        rec.note_desc(
            thread,
            kinds::RENDER,
            "stage=render;label=y".into(),
            at("src/v.rs:3:9", 1),
        );
        let m = rec.finish().manifest;
        let sites: Vec<(&str, &str, &str)> = m
            .entries
            .iter()
            .map(|e| (e.kind.as_str(), e.site.as_str(), e.desc.as_str()))
            .collect();
        assert_eq!(
            sites,
            [
                (kinds::PIPELINE, "crates/t/src/raw.rs:10:20", ""),
                (kinds::RENDER, "src/v.rs:3:9", "stage=render;label=y"),
            ]
        );
        assert_eq!(m.creations(), 2);
    }

    #[test]
    fn site_file_drops_line_and_column_only() {
        assert_eq!(site_file("src/a.rs:1:2"), "src/a.rs");
        assert_eq!(site_file(r"C:\w\src\a.rs:10:20"), r"C:\w\src\a.rs");
        assert_eq!(site_file("plain"), "plain");
    }

    #[test]
    fn every_reject_code_is_lowercase_ascii() {
        let all = [
            ManifestReject::Truncated,
            ManifestReject::BadMagic,
            ManifestReject::UnsupportedVersion(2),
            ManifestReject::TooLarge(1),
            ManifestReject::TrailingBytes,
            ManifestReject::ChecksumMismatch,
            ManifestReject::Malformed(String::new()),
            ManifestReject::KeyMismatch {
                field: "driver",
                recorded: String::new(),
                current: String::new(),
            },
            ManifestReject::Io(String::new()),
        ];
        for reason in all {
            let code = reason.code();
            assert!(
                code.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'),
                "{code}"
            );
        }
    }

    /// A body re-framed under a valid header, so the mutation reaches the RON parser past the
    /// checksum.
    fn framed(body: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(HEADER_LEN + body.len());
        out.extend_from_slice(&MANIFEST_MAGIC);
        out.extend_from_slice(&MANIFEST_VERSION.to_le_bytes());
        out.extend_from_slice(&(body.len() as u64).to_le_bytes());
        out.extend_from_slice(blake3::hash(body).as_bytes());
        out.extend_from_slice(body);
        out
    }

    /// A load that kept anything must hold the round trip: what it accepted encodes and loads back
    /// to the same manifest.
    fn holds_round_trip(loaded: &ManifestLoad) {
        if loaded.rejected.is_none() {
            let again = load(&loaded.manifest.encode(), None);
            assert_eq!(again.rejected, None);
            assert_eq!(again.manifest, loaded.manifest);
        }
    }

    #[test]
    fn every_truncation_and_bit_flip_is_a_reject_or_a_clean_load() {
        let bytes = sample().encode();
        for len in 0..bytes.len() {
            let loaded = load(&bytes[..len], None);
            assert!(loaded.rejected.is_some(), "a {len}-byte prefix loaded");
            assert!(loaded.manifest.entries.is_empty());
        }
        for at in 0..bytes.len() {
            for bit in 0..8 {
                let mut flipped = bytes.clone();
                flipped[at] ^= 1 << bit;
                // The body hash covers every body byte and the header names the rest, so no
                // single flip loads.
                assert!(
                    load(&flipped, None).rejected.is_some(),
                    "flip at {at} bit {bit} loaded"
                );
            }
        }
        // Mutated bodies under a valid frame: never a panic, and whatever loads round trips.
        let body = &bytes[HEADER_LEN..];
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for _ in 0..2000 {
            let mut mutated = body.to_vec();
            for _ in 0..=(next() % 4) {
                let at = (next() % mutated.len().max(1) as u64) as usize;
                match next() % 3 {
                    0 if !mutated.is_empty() => mutated[at] = next() as u8,
                    1 if !mutated.is_empty() => {
                        mutated.remove(at);
                    }
                    _ => mutated.insert(at.min(mutated.len()), b"(),:\"[]0x"[(next() % 9) as usize]),
                }
            }
            holds_round_trip(&load(&framed(&mutated), None));
        }
    }

    #[test]
    fn the_schema_fingerprint_names_the_header_and_every_field() {
        let fingerprint = pipeline_manifest_schema_fingerprint();
        assert_eq!(
            fingerprint,
            "magic=RPMF,version:u32le,body_len:u64le,body_blake3:32;key,entries;\
             backend,vendor,device,driver,driver_info,wgpu,engine,shaders;\
             kind,key,site,desc,tags,created,first_frame,last_frame"
        );
        // `check-formats` stores this hash in docs/formats/format-hashes.ron.
        eprintln!(
            "pipeline-manifest hash {}",
            blake3::hash(fingerprint.as_bytes()).to_hex()
        );
    }
}
