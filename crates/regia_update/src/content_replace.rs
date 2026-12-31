// SPDX-License-Identifier: MPL-2.0
//! Transactional replacement of `Delivery::Install` chunks inside a packaged `content/` folder
//! (ADR-16592, spec 40 § 2.3 / § 11).
//!
//! A running game memory-maps its packaged `install` chunks (`base.fpak` and any other
//! `Delivery::Install` chunks), so replacing them happens outside active readers (in a launcher,
//! patcher, or before the game mounts its content directory) under an exclusive reader/writer lock.
//! Every replacement file is staged into a per-call hidden directory on the same volume, verified
//! for signature, sequence rollback, exact length, pak structure (`PakReader::open`) and full
//! BLAKE3 hash before the first live file moves, and swapped under a write-ahead swap journal. Any
//! failure rolls every moved file back and removes the staging, backup and journal artifacts.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use regia_asset::PakReader;
use regia_asset::content::{
    CHUNK_MAP_FILE, CONTENT_MANIFEST_FILE, CONTENT_SIGNATURE_FILE, CONTENT_TRUST_FILE, ChunkEntry, ChunkMap,
    ChunkSource, ContentError, ContentManifest, ContentTrust, Delivery, HttpClient, HttpSource,
    MAX_MANIFEST_FILE_BYTES, MAX_SIGNATURE_BYTES, SignatureCheck, TransferStep, check_manifest_signature,
    fetch_manifest_trusted, hash_file, validate_chunk_name,
};
use regia_asset::registry::PAK_REGISTRY_SUFFIX;

use crate::platform;

/// Lock file inside `content_dir` coordinating active readers (shared locks) and install-chunk
/// replacements (exclusive lock).
pub const CONTENT_READER_LOCK_FILE: &str = ".content-readers.lock";

/// Write-ahead swap journal inside `content_dir` while live files move.
pub const CONTENT_SWAP_JOURNAL_FILE: &str = ".install-chunk-swap.journal.json";

/// Current format version of [`CONTENT_SWAP_JOURNAL_FILE`].
pub const CONTENT_SWAP_JOURNAL_FORMAT: u64 = 1;

/// Maximum swap journal size read during recovery.
const MAX_SWAP_JOURNAL_BYTES: u64 = 64 * 1024;

/// Process-local reader/writer coordination table keyed by canonicalized `content_dir`.
///
/// Paired with the OS advisory lock on [`CONTENT_READER_LOCK_FILE`], this guarantees deterministic
/// active-reader detection across both single-process and multi-process callers on every platform.
#[derive(Default)]
struct InProcessLocks {
    readers: BTreeMap<PathBuf, usize>,
    writers: BTreeMap<PathBuf, usize>,
}

fn in_process_locks() -> &'static Mutex<InProcessLocks> {
    static LOCKS: OnceLock<Mutex<InProcessLocks>> = OnceLock::new();
    LOCKS.get_or_init(|| Mutex::new(InProcessLocks::default()))
}

fn canonical_dir_key(dir: &Path) -> PathBuf {
    fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf())
}

/// A shared active-reader lease on a package's `content_dir`.
///
/// While any [`ContentReaderGuard`] is held (in this process or another process holding a shared
/// lock on [`CONTENT_READER_LOCK_FILE`]), [`replace_install_chunks`] refuses with
/// [`ContentReplaceError::ChunkInUse`] (`chunk_in_use`) before staging or touching any file.
#[derive(Debug)]
pub struct ContentReaderGuard {
    key: PathBuf,
    _file: File,
}

impl ContentReaderGuard {
    /// Acquires a shared reader lock on `content_dir`.
    ///
    /// # Errors
    /// [`ContentReplaceError::ChunkInUse`] if an install-chunk replacement is currently running on
    /// `content_dir`, or [`ContentReplaceError::Io`] if the lock file cannot be opened.
    pub fn acquire(content_dir: &Path) -> Result<Self, ContentReplaceError> {
        let key = canonical_dir_key(content_dir);
        let lock_path = content_dir.join(CONTENT_READER_LOCK_FILE);
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .map_err(|err| ContentReplaceError::Io(format!("{}: {err}", lock_path.display())))?;
        match file.try_lock_shared() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => {
                return Err(ContentReplaceError::ChunkInUse(
                    "content directory is locked by an active replacement".to_owned(),
                ));
            }
            Err(fs::TryLockError::Error(err)) => {
                return Err(ContentReplaceError::Io(format!("{}: {err}", lock_path.display())));
            }
        }
        let mut table = in_process_locks()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if table.writers.get(&key).copied().unwrap_or(0) > 0 {
            return Err(ContentReplaceError::ChunkInUse(
                "content directory is locked by an active replacement".to_owned(),
            ));
        }
        *table.readers.entry(key.clone()).or_default() += 1;
        Ok(Self { key, _file: file })
    }

    /// Number of active in-process [`ContentReaderGuard`]s currently held on `content_dir`.
    #[must_use]
    pub fn active_readers(content_dir: &Path) -> usize {
        let key = canonical_dir_key(content_dir);
        let table = in_process_locks()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        table.readers.get(&key).copied().unwrap_or(0)
    }
}

impl Drop for ContentReaderGuard {
    fn drop(&mut self) {
        let mut table = in_process_locks()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(count) = table.readers.get_mut(&self.key) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                table.readers.remove(&self.key);
            }
        }
    }
}

/// Exclusive writer lease on `content_dir`, held for the duration of a replacement or recovery.
struct ContentWriterGuard {
    key: PathBuf,
    _file: File,
}

impl ContentWriterGuard {
    fn acquire(content_dir: &Path) -> Result<Self, ContentReplaceError> {
        let key = canonical_dir_key(content_dir);
        {
            let mut table = in_process_locks()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if table.readers.get(&key).copied().unwrap_or(0) > 0
                || table.writers.get(&key).copied().unwrap_or(0) > 0
            {
                return Err(ContentReplaceError::ChunkInUse(
                    "content directory has an active reader or writer".to_owned(),
                ));
            }
            *table.writers.entry(key.clone()).or_default() += 1;
        }
        let release_in_process = |key: &Path| {
            let mut table = in_process_locks()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(count) = table.writers.get_mut(key) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    table.writers.remove(key);
                }
            }
        };
        let lock_path = content_dir.join(CONTENT_READER_LOCK_FILE);
        let file = match OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
        {
            Ok(file) => file,
            Err(err) => {
                release_in_process(&key);
                return Err(ContentReplaceError::Io(format!("{}: {err}", lock_path.display())));
            }
        };
        match file.try_lock() {
            Ok(()) => Ok(Self { key, _file: file }),
            Err(fs::TryLockError::WouldBlock) => {
                release_in_process(&key);
                Err(ContentReplaceError::ChunkInUse(
                    "content directory has an active reader or writer".to_owned(),
                ))
            }
            Err(fs::TryLockError::Error(err)) => {
                release_in_process(&key);
                Err(ContentReplaceError::Io(format!("{}: {err}", lock_path.display())))
            }
        }
    }
}

impl Drop for ContentWriterGuard {
    fn drop(&mut self) {
        let mut table = in_process_locks()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(count) = table.writers.get_mut(&self.key) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                table.writers.remove(&self.key);
            }
        }
    }
}

/// Removes a temporary directory when dropped unless disarmed.
struct DirGuard {
    path: PathBuf,
    armed: std::cell::Cell<bool>,
}

impl DirGuard {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            armed: std::cell::Cell::new(true),
        }
    }

    fn disarm(&self) {
        self.armed.set(false);
    }
}

impl Drop for DirGuard {
    fn drop(&mut self) {
        if self.armed.get() {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

/// Where published replacement content is read from.
pub enum PublishedContent<'a> {
    /// A published build directory holding `content-manifest.ron`, optional
    /// `content-manifest.ron.sig`, `<chunk>.fpak`, and optional registry/chunk-map files.
    Directory(&'a Path),
    /// A static HTTP/HTTPS content host serving `latest.ron` and `<build_id>/...`.
    Host {
        /// HTTP client used for manifest and chunk fetches.
        client: &'a HttpClient,
        /// Base URL of the content host.
        base_url: &'a str,
    },
}

/// Options controlling [`replace_install_chunks`].
#[derive(Clone, Debug, Default)]
pub struct InstallChunkReplaceOptions<'a> {
    /// Explicit `Delivery::Install` chunk names to replace. When empty, every `Delivery::Install`
    /// chunk whose hash or file differs from the packaged manifest is replaced.
    pub chunks: &'a [&'a str],
    /// Optional user install directory holding `content-manifest.adopted.*`; stale adopted files
    /// are removed after the packaged swap commits so the updated package is authoritative.
    pub install_dir: Option<&'a Path>,
    /// Chunk names currently mounted by an active in-process reader; any overlap with target
    /// chunks is refused with [`ContentReplaceError::ChunkInUse`].
    pub mounted_chunks: &'a [&'a str],
}

/// Summary of a committed install-chunk replacement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallChunkReplaceReport {
    /// Packaged manifest build id before the swap.
    pub previous_build_id: String,
    /// Packaged manifest build id after the swap.
    pub build_id: String,
    /// Manifest sequence number after the swap.
    pub sequence: u64,
    /// Install chunk names whose pak files were replaced inside `content_dir`.
    pub replaced: Vec<String>,
    /// Result of verifying the published manifest signature.
    pub signature: SignatureCheck,
}

/// Summary of rolling back an interrupted install-chunk swap via [`recover_install_chunk_swap`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SwapRecoveryReport {
    /// Build id before the interrupted swap.
    pub from_build_id: String,
    /// Build id the interrupted swap was moving to.
    pub to_build_id: String,
    /// Live files restored from the previous backup folder.
    pub restored: Vec<String>,
    /// Newly placed files removed during rollback.
    pub removed: Vec<String>,
}

/// Why replacing an install chunk inside a package failed.
///
/// [`ContentReplaceError::reason`] returns a stable lowercase ASCII agent error code matching
/// spec 40 § 5.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ContentReplaceError {
    /// The packaged or published `content-manifest.ron` is missing.
    ManifestMissing(String),
    /// A manifest version is newer than this engine supports.
    ManifestVersion {
        /// Version found in the file.
        found: u32,
        /// Maximum supported version.
        supported: u32,
    },
    /// A verified manifest's sequence is below the packaged manifest's sequence.
    ManifestRollback {
        /// Sequence currently packaged.
        running: u64,
        /// Older sequence offered by the publisher.
        found: u64,
    },
    /// The manifest signature failed verification, or `content-trust.ron` could not be read.
    SignatureInvalid(String),
    /// The package requires signed manifests and the publisher provided no signature.
    SignatureMissing(String),
    /// A requested chunk name is not listed in the published manifest.
    ChunkNotFound(String),
    /// A requested chunk is not `Delivery::Install`.
    ChunkNotInstall(String),
    /// An active reader, mounted chunk, or writer lock prevented replacing the chunk.
    ChunkInUse(String),
    /// The published manifest is for another platform or a build id this package does not accept.
    ChunkBaseMismatch {
        /// Build id or platform offered.
        expected: String,
        /// Build id or platform currently packaged.
        running: String,
    },
    /// A staged chunk pak's length differs from its manifest entry.
    ChunkSizeMismatch {
        /// Chunk name.
        chunk: String,
        /// Byte length recorded in the manifest.
        expected: u64,
        /// Byte length found on disk.
        found: u64,
    },
    /// A staged chunk pak's BLAKE3 hash differs from its manifest entry.
    ChunkIntegrityMismatch(String),
    /// A staged chunk pak could not be opened by [`PakReader::open`].
    ChunkUnreadable(String),
    /// The published source could not deliver a manifest or chunk file.
    SourceUnreachable(String),
    /// The published source URL or scheme is refused.
    SourceNotSupported(String),
    /// Invalid option, chunk name, or manifest content.
    BadParams(String),
    /// Filesystem or swap-journal I/O error.
    Io(String),
}

impl ContentReplaceError {
    /// Stable lowercase ASCII error code for logs and the agent protocol.
    #[must_use]
    pub fn reason(&self) -> &'static str {
        match self {
            Self::ManifestMissing(_) => "manifest_missing",
            Self::ManifestVersion { .. } => "manifest_version",
            Self::ManifestRollback { .. } => "content_manifest_rollback",
            Self::SignatureInvalid(_) => "content_signature_invalid",
            Self::SignatureMissing(_) => "content_signature_missing",
            Self::ChunkNotFound(_) => "chunk_not_found",
            Self::ChunkNotInstall(_) => "chunk_not_install",
            Self::ChunkInUse(_) => "chunk_in_use",
            Self::ChunkBaseMismatch { .. } => "chunk_base_mismatch",
            Self::ChunkSizeMismatch { .. } => "chunk_size_mismatch",
            Self::ChunkIntegrityMismatch(_) => "chunk_integrity_mismatch",
            Self::ChunkUnreadable(_) => "chunk_unreadable",
            Self::SourceUnreachable(_) => "source_unreachable",
            Self::SourceNotSupported(_) => "source_not_supported",
            Self::BadParams(_) => "bad_params",
            Self::Io(_) => "io",
        }
    }
}

impl std::fmt::Display for ContentReplaceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ManifestMissing(why) => write!(f, "content manifest missing: {why}"),
            Self::ManifestVersion { found, supported } => {
                write!(
                    f,
                    "content manifest version {found} exceeds supported {supported}"
                )
            }
            Self::ManifestRollback { running, found } => {
                write!(
                    f,
                    "content manifest sequence {found} is older than packaged {running}"
                )
            }
            Self::SignatureInvalid(why) => write!(f, "content signature invalid: {why}"),
            Self::SignatureMissing(why) => write!(f, "content signature missing: {why}"),
            Self::ChunkNotFound(chunk) => write!(f, "chunk {chunk:?} not found in published manifest"),
            Self::ChunkNotInstall(chunk) => {
                write!(f, "chunk {chunk:?} is not an install chunk")
            }
            Self::ChunkInUse(why) => write!(f, "install chunk in use: {why}"),
            Self::ChunkBaseMismatch { expected, running } => {
                write!(
                    f,
                    "published build {expected:?} is incompatible with packaged {running:?}"
                )
            }
            Self::ChunkSizeMismatch {
                chunk,
                expected,
                found,
            } => write!(f, "chunk {chunk:?} is {found} bytes, manifest expects {expected}"),
            Self::ChunkIntegrityMismatch(chunk) => {
                write!(f, "chunk {chunk:?} BLAKE3 does not match its manifest entry")
            }
            Self::ChunkUnreadable(why) => write!(f, "chunk pak is unreadable: {why}"),
            Self::SourceUnreachable(why) => write!(f, "published content unreachable: {why}"),
            Self::SourceNotSupported(why) => write!(f, "published content source not supported: {why}"),
            Self::BadParams(why) => write!(f, "bad parameters: {why}"),
            Self::Io(why) => write!(f, "io: {why}"),
        }
    }
}

impl std::error::Error for ContentReplaceError {}

impl From<ContentError> for ContentReplaceError {
    fn from(err: ContentError) -> Self {
        match err {
            ContentError::ManifestMissing => Self::ManifestMissing("content-manifest.ron".to_owned()),
            ContentError::ManifestVersion { found, supported } => Self::ManifestVersion { found, supported },
            ContentError::ManifestRollback { running, found } => Self::ManifestRollback { running, found },
            ContentError::SignatureInvalid(why) => Self::SignatureInvalid(why),
            ContentError::SignatureMissing(why) => Self::SignatureMissing(why),
            ContentError::ChunkNotFound(chunk) => Self::ChunkNotFound(chunk),
            ContentError::ChunkInUse(chunk) => Self::ChunkInUse(chunk),
            ContentError::ChunkBaseMismatch {
                expected, running, ..
            } => Self::ChunkBaseMismatch { expected, running },
            ContentError::ChunkSizeMismatch {
                chunk,
                expected,
                found,
            } => Self::ChunkSizeMismatch {
                chunk,
                expected,
                found,
            },
            ContentError::ChunkIntegrityMismatch(chunk) => Self::ChunkIntegrityMismatch(chunk),
            ContentError::SourceUnreachable(why) => Self::SourceUnreachable(why),
            ContentError::SourceNotSupported(why) => Self::SourceNotSupported(why),
            ContentError::Io(why) => Self::Io(why),
            other => Self::BadParams(other.to_string()),
        }
    }
}

/// Deterministic failure-injection hooks for testing mid-swap rollbacks and crash recovery
/// (enabled under `#[cfg(any(test, feature = "test-support"))]`).
#[cfg(any(test, feature = "test-support"))]
#[derive(Clone, Debug, Default)]
pub struct InstallChunkSwapHooks {
    /// Fail on the N-th rename call (1-indexed) during the live swap.
    pub fail_on_rename: Option<u32>,
    /// Fail every rename that puts an old file back while a failed swap is undone.
    pub fail_restore: bool,
    /// When `fail_on_rename` triggers, report `ErrorKind::ResourceBusy` (active reader) instead
    /// of a generic write error.
    pub fail_as_busy: bool,
    /// Stop the swap dead after N successful renames (1-indexed), simulating a power cut with
    /// the journal, staging and backup directories left behind for [`recover_install_chunk_swap`].
    pub cut_after_renames: Option<u32>,
}

/// One entry recorded in the install-chunk swap journal.
#[derive(Clone, Debug, PartialEq, Eq)]
struct SwapEntry {
    name: String,
    had_old: bool,
    has_new: bool,
}

/// On-disk swap journal persisted before the first live rename.
#[derive(Clone, Debug, PartialEq, Eq)]
struct SwapJournal {
    staging_dir: String,
    previous_dir: String,
    from_build_id: String,
    to_build_id: String,
    entries: Vec<SwapEntry>,
}

/// Replaces `Delivery::Install` chunks inside a package's `content_dir` transactionally from
/// `published`.
///
/// The packaged `content-manifest.ron` and `content-trust.ron` are verified before staging. When
/// `content-trust.ron` is present, the published manifest signature is verified before parsing; a
/// malformed trust file fails closed. Every replacement pak is staged in a hidden sibling folder
/// inside `content_dir` and verified for exact byte length, `PakReader::open`, and full streaming
/// BLAKE3 before a swap journal is written and live files move. Any failure rolls every moved file
/// back and removes the staging, backup and journal artifacts; when a file cannot be moved back they stay for
/// [`recover_install_chunk_swap`].
///
/// # Errors
/// [`ContentReplaceError`] with a stable [`ContentReplaceError::reason`] code.
pub fn replace_install_chunks(
    content_dir: &Path,
    published: PublishedContent<'_>,
    options: &InstallChunkReplaceOptions<'_>,
) -> Result<InstallChunkReplaceReport, ContentReplaceError> {
    #[cfg(any(test, feature = "test-support"))]
    {
        replace_install_chunks_with_hooks(content_dir, published, options, &InstallChunkSwapHooks::default())
    }
    #[cfg(not(any(test, feature = "test-support")))]
    {
        replace_install_chunks_inner(content_dir, published, options)
    }
}

/// [`replace_install_chunks`] with deterministic swap failure hooks (tests and `test-support`).
///
/// # Errors
/// As [`replace_install_chunks`].
#[cfg(any(test, feature = "test-support"))]
pub fn replace_install_chunks_with_hooks(
    content_dir: &Path,
    published: PublishedContent<'_>,
    options: &InstallChunkReplaceOptions<'_>,
    hooks: &InstallChunkSwapHooks,
) -> Result<InstallChunkReplaceReport, ContentReplaceError> {
    replace_install_chunks_inner(content_dir, published, options, hooks)
}

fn replace_install_chunks_inner(
    content_dir: &Path,
    published: PublishedContent<'_>,
    options: &InstallChunkReplaceOptions<'_>,
    #[cfg(any(test, feature = "test-support"))] hooks: &InstallChunkSwapHooks,
) -> Result<InstallChunkReplaceReport, ContentReplaceError> {
    let _span = tracing::info_span!(
        target: "regia_update",
        "replace_install_chunks",
        dir = %content_dir.display()
    )
    .entered();

    if !content_dir.is_dir() {
        return Err(ContentReplaceError::ManifestMissing(format!(
            "{} is not a directory",
            content_dir.display()
        )));
    }
    // Validate requested chunk names and active mounted-chunk overlap before taking locks or
    // touching the filesystem.
    for name in options.chunks {
        if let Err(why) = validate_chunk_name(name) {
            return Err(ContentReplaceError::BadParams(format!(
                "invalid chunk name {name:?}: {why}"
            )));
        }
        if options.mounted_chunks.contains(name) {
            return Err(ContentReplaceError::ChunkInUse((*name).to_owned()));
        }
    }

    // Acquire exclusive writer lock before creating any staging directory.
    let _writer_guard = ContentWriterGuard::acquire(content_dir)?;

    // Recover any interrupted prior swap before reading the packaged manifest.
    if content_dir.join(CONTENT_SWAP_JOURNAL_FILE).exists() {
        let _ = recover_swap_locked(content_dir)?;
    }

    // Read packaged manifest and fail-closed trust record.
    let packaged_path = content_dir.join(CONTENT_MANIFEST_FILE);
    let packaged_bytes = read_capped_file(&packaged_path, MAX_MANIFEST_FILE_BYTES).map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            ContentReplaceError::ManifestMissing(packaged_path.display().to_string())
        } else {
            ContentReplaceError::Io(format!("{}: {err}", packaged_path.display()))
        }
    })?;
    let packaged_text = std::str::from_utf8(&packaged_bytes)
        .map_err(|err| ContentReplaceError::BadParams(format!("packaged manifest UTF-8: {err}")))?;
    let packaged = ContentManifest::from_ron_str(packaged_text)?;
    let trust = ContentTrust::read_from_dir(content_dir).map_err(|err| {
        ContentReplaceError::SignatureInvalid(format!(
            "{CONTENT_TRUST_FILE} did not read ({err}); install chunk replacement refused"
        ))
    })?;

    // Fetch and verify published manifest before parsing or staging any chunk file.
    let (offered_manifest, offered_bytes, signature) =
        load_published_manifest(&published, &packaged, trust.as_ref())?;

    // Select target `Delivery::Install` chunks to replace.
    let targets = select_target_install_chunks(&packaged, &offered_manifest, options)?;
    if targets.is_empty() {
        return Ok(InstallChunkReplaceReport {
            previous_build_id: packaged.build_id,
            build_id: offered_manifest.build_id,
            sequence: offered_manifest.sequence,
            replaced: Vec::new(),
            signature,
        });
    }
    for entry in &targets {
        if options.mounted_chunks.iter().any(|m| *m == entry.name) {
            return Err(ContentReplaceError::ChunkInUse(entry.name.clone()));
        }
    }

    // Allocate unique sibling staging and rollback folders with RAII cleanup guards.
    static NEXT_SWAP: AtomicU64 = AtomicU64::new(0);
    let seq = NEXT_SWAP.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let staging_name = format!(".install-chunk.{pid}-{seq}.staging");
    let previous_name = format!(".install-chunk.{pid}-{seq}.previous");
    let staging = content_dir.join(&staging_name);
    let previous = content_dir.join(&previous_name);
    let staging_guard = DirGuard::new(staging.clone());
    let previous_guard = DirGuard::new(previous.clone());

    fs::create_dir_all(&staging)
        .map_err(|err| ContentReplaceError::Io(format!("{}: {err}", staging.display())))?;

    // Stage and verify every replacement chunk file inside `staging`.
    let mut staged_names: Vec<String> = Vec::new();
    for entry in &targets {
        let staged_pak = staging.join(&entry.file);
        stage_published_chunk(&published, &offered_manifest.build_id, entry, &staged_pak)?;
        verify_staged_pak(entry, &staged_pak)?;
        staged_names.push(entry.file.clone());

        // Stage optional per-chunk registry sidecar when published in a directory.
        if let PublishedContent::Directory(dir) = published {
            let registry_name = format!("{}{PAK_REGISTRY_SUFFIX}", entry.name);
            let src_reg = dir.join(&registry_name);
            if src_reg.is_file() {
                copy_file_synced(&src_reg, &staging.join(&registry_name))?;
                staged_names.push(registry_name);
            }
        }
    }

    // Stage optional chunk-map.bin when published in a directory and valid.
    if let PublishedContent::Directory(dir) = published {
        let src_map = dir.join(CHUNK_MAP_FILE);
        if src_map.is_file() {
            let dst_map = staging.join(CHUNK_MAP_FILE);
            copy_file_synced(&src_map, &dst_map)?;
            ChunkMap::read_from_dir(&staging)?;
            staged_names.push(CHUNK_MAP_FILE.to_owned());
        }
    }

    // Build and stage the updated packaged `content-manifest.ron` last in the rename order.
    let (next_manifest, next_manifest_bytes) =
        build_updated_manifest(&packaged, &offered_manifest, &offered_bytes, &targets)?;
    let next_manifest_text = std::str::from_utf8(&next_manifest_bytes)
        .map_err(|err| ContentReplaceError::BadParams(format!("updated manifest UTF-8: {err}")))?;
    ContentManifest::from_ron_str(next_manifest_text)?;
    write_file_synced(&staging.join(CONTENT_MANIFEST_FILE), &next_manifest_bytes)?;
    staged_names.push(CONTENT_MANIFEST_FILE.to_owned());

    // Build and persist the swap journal before moving any live file.
    fs::create_dir_all(&previous)
        .map_err(|err| ContentReplaceError::Io(format!("{}: {err}", previous.display())))?;
    let mut entries = Vec::with_capacity(staged_names.len());
    for name in &staged_names {
        let live = content_dir.join(name);
        let had_old = match fs::symlink_metadata(&live) {
            Ok(meta) if meta.is_dir() => {
                return Err(ContentReplaceError::Io(format!(
                    "{}: live target path is a directory",
                    live.display()
                )));
            }
            Ok(_) => true,
            Err(err) if err.kind() == io::ErrorKind::NotFound => false,
            Err(err) => {
                return Err(ContentReplaceError::Io(format!("{}: {err}", live.display())));
            }
        };
        entries.push(SwapEntry {
            name: name.clone(),
            had_old,
            has_new: true,
        });
    }
    let journal = SwapJournal {
        staging_dir: staging_name,
        previous_dir: previous_name,
        from_build_id: packaged.build_id.clone(),
        to_build_id: next_manifest.build_id.clone(),
        entries,
    };
    write_swap_journal(content_dir, &journal)?;

    // Execute the journaled rename loop with full rollback on error.
    let mut rename_count = 0u32;
    let swap_outcome = execute_swap(
        content_dir,
        &staging,
        &previous,
        &journal,
        &mut rename_count,
        #[cfg(any(test, feature = "test-support"))]
        hooks,
    );
    match swap_outcome {
        Ok(()) => {
            platform::sync_dir(content_dir);
            let _ = fs::remove_file(content_dir.join(CONTENT_SWAP_JOURNAL_FILE));
            if let Some(install_dir) = options.install_dir {
                let _ = ContentManifest::remove_adopted(install_dir);
            }
            // `staging_guard` and `previous_guard` drop here, removing both directories.
            Ok(InstallChunkReplaceReport {
                previous_build_id: packaged.build_id,
                build_id: next_manifest.build_id,
                sequence: next_manifest.sequence,
                replaced: targets.into_iter().map(|c| c.name).collect(),
                signature,
            })
        }
        #[cfg(any(test, feature = "test-support"))]
        Err(SwapFailure::Cut) => {
            // Simulate a power cut: keep journal, staging and previous for recovery tests.
            staging_guard.disarm();
            previous_guard.disarm();
            Err(ContentReplaceError::Io(
                "install chunk swap interrupted before completion".to_owned(),
            ))
        }
        Err(SwapFailure::Io(err)) => {
            let busy = err.kind() == io::ErrorKind::ResourceBusy;
            let rollback = rollback_journal(content_dir, &previous, &journal, &|old, live| {
                #[cfg(any(test, feature = "test-support"))]
                if hooks.fail_restore {
                    return Err(io::Error::from(io::ErrorKind::PermissionDenied));
                }
                fs::rename(old, live)
            });
            if let Err(rb_err) = rollback {
                // The old files are only in `previous`: the journal and both folders stay for
                // `recover_install_chunk_swap`, which every later replacement runs first.
                staging_guard.disarm();
                previous_guard.disarm();
                return Err(ContentReplaceError::Io(format!(
                    "swap failed ({err}) and rollback failed ({rb_err}); the old files are kept in {} until the \
                     next start restores them",
                    previous.display()
                )));
            }
            let _ = fs::remove_file(content_dir.join(CONTENT_SWAP_JOURNAL_FILE));
            // `staging_guard` and `previous_guard` drop here, guaranteeing zero leaked dirs.
            drop((staging_guard, previous_guard));
            if busy {
                Err(ContentReplaceError::ChunkInUse(format!(
                    "active reader blocked swap (rolled back cleanly): {err}"
                )))
            } else {
                Err(ContentReplaceError::Io(format!(
                    "install chunk swap failed (rolled back cleanly): {err}"
                )))
            }
        }
    }
}

/// Recovers an interrupted install-chunk swap recorded in [`CONTENT_SWAP_JOURNAL_FILE`],
/// restoring every replaced file from its backup folder and removing the journal, backup and
/// staging directories.
///
/// Returns `Ok(None)` when no swap journal is present.
///
/// # Errors
/// [`ContentReplaceError::ChunkInUse`] if an active reader holds the content directory lock, or
/// [`ContentReplaceError::Io`] / [`ContentReplaceError::BadParams`] if recovery fails.
pub fn recover_install_chunk_swap(
    content_dir: &Path,
) -> Result<Option<SwapRecoveryReport>, ContentReplaceError> {
    if !content_dir.join(CONTENT_SWAP_JOURNAL_FILE).exists() {
        return Ok(None);
    }
    let _writer_guard = ContentWriterGuard::acquire(content_dir)?;
    recover_swap_locked(content_dir)
}

fn recover_swap_locked(content_dir: &Path) -> Result<Option<SwapRecoveryReport>, ContentReplaceError> {
    let journal_path = content_dir.join(CONTENT_SWAP_JOURNAL_FILE);
    if !journal_path.exists() {
        return Ok(None);
    }
    let bytes = read_capped_file(&journal_path, MAX_SWAP_JOURNAL_BYTES)
        .map_err(|err| ContentReplaceError::Io(format!("{}: {err}", journal_path.display())))?;
    let text = std::str::from_utf8(&bytes)
        .map_err(|err| ContentReplaceError::BadParams(format!("swap journal UTF-8: {err}")))?;
    let journal = parse_swap_journal(text)
        .ok_or_else(|| ContentReplaceError::BadParams("corrupt install-chunk swap journal".to_owned()))?;
    let previous = content_dir.join(&journal.previous_dir);
    let staging = content_dir.join(&journal.staging_dir);
    let (restored, removed) = rollback_journal(content_dir, &previous, &journal, &|old, live| {
        fs::rename(old, live)
    })
    .map_err(|err| ContentReplaceError::Io(format!("swap recovery failed: {err}")))?;
    let _ = fs::remove_file(&journal_path);
    let _ = fs::remove_dir_all(&previous);
    let _ = fs::remove_dir_all(&staging);
    platform::sync_dir(content_dir);
    Ok(Some(SwapRecoveryReport {
        from_build_id: journal.from_build_id,
        to_build_id: journal.to_build_id,
        restored,
        removed,
    }))
}

fn load_published_manifest(
    published: &PublishedContent<'_>,
    packaged: &ContentManifest,
    trust: Option<&ContentTrust>,
) -> Result<(ContentManifest, Vec<u8>, SignatureCheck), ContentReplaceError> {
    match published {
        PublishedContent::Directory(dir) => {
            let manifest_path = dir.join(CONTENT_MANIFEST_FILE);
            let bytes = read_capped_file(&manifest_path, MAX_MANIFEST_FILE_BYTES).map_err(|err| {
                if err.kind() == io::ErrorKind::NotFound {
                    ContentReplaceError::ManifestMissing(manifest_path.display().to_string())
                } else {
                    ContentReplaceError::SourceUnreachable(format!("{}: {err}", manifest_path.display()))
                }
            })?;
            let sig_path = dir.join(CONTENT_SIGNATURE_FILE);
            let sig_bytes = match read_capped_file(&sig_path, MAX_SIGNATURE_BYTES as u64) {
                Ok(sig) => Some(sig),
                Err(err) if err.kind() == io::ErrorKind::NotFound => None,
                Err(err) => {
                    return Err(ContentReplaceError::SignatureInvalid(format!(
                        "{}: {err}",
                        sig_path.display()
                    )));
                }
            };
            // Verify signature BEFORE parsing the manifest text.
            let check = check_manifest_signature(trust, &bytes, sig_bytes.as_deref())?;
            let text = std::str::from_utf8(&bytes)
                .map_err(|err| ContentReplaceError::BadParams(format!("published manifest UTF-8: {err}")))?;
            let manifest = ContentManifest::from_ron_str(text)?;
            if manifest.platform != packaged.platform {
                return Err(ContentReplaceError::ChunkBaseMismatch {
                    expected: manifest.platform,
                    running: packaged.platform.clone(),
                });
            }
            if !packaged.accepts_base(&manifest.build_id) {
                return Err(ContentReplaceError::ChunkBaseMismatch {
                    expected: manifest.build_id,
                    running: packaged.build_id.clone(),
                });
            }
            if matches!(check, SignatureCheck::Verified { .. }) && manifest.sequence < packaged.sequence {
                return Err(ContentReplaceError::ManifestRollback {
                    running: packaged.sequence,
                    found: manifest.sequence,
                });
            }
            Ok((manifest, bytes, check))
        }
        PublishedContent::Host { client, base_url } => {
            let fetched = fetch_manifest_trusted(client, base_url, packaged, trust)?;
            Ok((fetched.manifest, fetched.bytes, fetched.signature))
        }
    }
}

fn select_target_install_chunks(
    packaged: &ContentManifest,
    offered: &ContentManifest,
    options: &InstallChunkReplaceOptions<'_>,
) -> Result<Vec<ChunkEntry>, ContentReplaceError> {
    if !options.chunks.is_empty() {
        let mut out = Vec::with_capacity(options.chunks.len());
        for name in options.chunks {
            let entry = offered
                .chunk(name)
                .ok_or_else(|| ContentReplaceError::ChunkNotFound((*name).to_owned()))?;
            if entry.delivery != Delivery::Install {
                return Err(ContentReplaceError::ChunkNotInstall((*name).to_owned()));
            }
            if !out
                .iter()
                .any(|existing: &ChunkEntry| existing.name == entry.name)
            {
                out.push(entry.clone());
            }
        }
        return Ok(out);
    }
    Ok(offered
        .chunks
        .iter()
        .filter(|entry| entry.delivery == Delivery::Install)
        .filter(|entry| {
            packaged
                .chunk(&entry.name)
                .is_none_or(|old| old.hash != entry.hash || old.file != entry.file)
        })
        .cloned()
        .collect())
}

fn stage_published_chunk(
    published: &PublishedContent<'_>,
    build_id: &str,
    entry: &ChunkEntry,
    staged_pak: &Path,
) -> Result<(), ContentReplaceError> {
    match published {
        PublishedContent::Directory(dir) => {
            let src = dir.join(&entry.file);
            if !src.is_file() {
                return Err(ContentReplaceError::SourceUnreachable(format!(
                    "{} is missing",
                    src.display()
                )));
            }
            copy_file_synced(&src, staged_pak)
        }
        PublishedContent::Host { client, base_url } => {
            let source = HttpSource::with_client(base_url, build_id, (*client).clone())
                .map_err(ContentReplaceError::SourceNotSupported)?;
            let mut transfer = source.start(entry, staged_pak);
            transfer.wait();
            match transfer.step(0) {
                TransferStep::Done => Ok(()),
                TransferStep::Failed(why) => Err(ContentReplaceError::SourceUnreachable(why)),
                TransferStep::Progress { done, total } => {
                    Err(ContentReplaceError::SourceUnreachable(format!(
                        "transfer for {} ended incomplete ({done}/{total} bytes)",
                        entry.name
                    )))
                }
            }
        }
    }
}

fn verify_staged_pak(entry: &ChunkEntry, staged_pak: &Path) -> Result<(), ContentReplaceError> {
    let found = fs::metadata(staged_pak)
        .map_err(|err| ContentReplaceError::Io(format!("{}: {err}", staged_pak.display())))?
        .len();
    if found != entry.size {
        return Err(ContentReplaceError::ChunkSizeMismatch {
            chunk: entry.name.clone(),
            expected: entry.size,
            found,
        });
    }
    PakReader::open(staged_pak)
        .map_err(|err| ContentReplaceError::ChunkUnreadable(format!("{}: {err}", entry.name)))?;
    let actual_hash = hash_file(staged_pak)
        .map_err(|err| ContentReplaceError::Io(format!("{}: {err}", staged_pak.display())))?;
    if actual_hash != entry.hash {
        return Err(ContentReplaceError::ChunkIntegrityMismatch(entry.name.clone()));
    }
    Ok(())
}

/// Builds the updated packaged manifest: uses the published manifest directly when every changed
/// `Delivery::Install` chunk in `offered` is being replaced, or patches only the replaced install
/// chunks into `packaged` when a caller selected a subset so un-replaced packaged paks keep
/// matching their manifest entries.
fn build_updated_manifest(
    packaged: &ContentManifest,
    offered: &ContentManifest,
    offered_bytes: &[u8],
    targets: &[ChunkEntry],
) -> Result<(ContentManifest, Vec<u8>), ContentReplaceError> {
    let all_changed_install_covered = offered
        .chunks
        .iter()
        .filter(|c| c.delivery == Delivery::Install)
        .filter(|c| {
            packaged
                .chunk(&c.name)
                .is_none_or(|old| old.hash != c.hash || old.file != c.file)
        })
        .all(|c| targets.iter().any(|t| t.name == c.name));
    if all_changed_install_covered {
        return Ok((offered.clone(), offered_bytes.to_vec()));
    }
    let mut merged = packaged.clone();
    for target in targets {
        if let Some(slot) = merged.chunks.iter_mut().find(|c| c.name == target.name) {
            *slot = target.clone();
        } else {
            merged.chunks.push(target.clone());
        }
    }
    let text = merged.to_ron_string()?;
    Ok((merged, text.into_bytes()))
}

enum SwapFailure {
    Io(io::Error),
    #[cfg(any(test, feature = "test-support"))]
    Cut,
}

fn execute_swap(
    content_dir: &Path,
    staging: &Path,
    previous: &Path,
    journal: &SwapJournal,
    rename_count: &mut u32,
    #[cfg(any(test, feature = "test-support"))] hooks: &InstallChunkSwapHooks,
) -> Result<(), SwapFailure> {
    for entry in &journal.entries {
        let live = content_dir.join(&entry.name);
        if entry.had_old {
            checked_rename(
                &live,
                &previous.join(&entry.name),
                rename_count,
                #[cfg(any(test, feature = "test-support"))]
                hooks,
            )?;
        }
        if entry.has_new {
            checked_rename(
                &staging.join(&entry.name),
                &live,
                rename_count,
                #[cfg(any(test, feature = "test-support"))]
                hooks,
            )?;
        }
    }
    Ok(())
}

fn checked_rename(
    from: &Path,
    to: &Path,
    rename_count: &mut u32,
    #[cfg(any(test, feature = "test-support"))] hooks: &InstallChunkSwapHooks,
) -> Result<(), SwapFailure> {
    let next = rename_count.saturating_add(1);
    #[cfg(any(test, feature = "test-support"))]
    if hooks.fail_on_rename == Some(next) {
        let kind = if hooks.fail_as_busy {
            io::ErrorKind::ResourceBusy
        } else {
            io::ErrorKind::PermissionDenied
        };
        return Err(SwapFailure::Io(io::Error::new(
            kind,
            format!("injected rename failure at step {next}"),
        )));
    }
    fs::rename(from, to).map_err(SwapFailure::Io)?;
    *rename_count = next;
    #[cfg(any(test, feature = "test-support"))]
    if hooks.cut_after_renames == Some(*rename_count) {
        return Err(SwapFailure::Cut);
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    /// Makes [`rollback_journal`] fail on every new file it would remove, as a reader holding it open does on
    /// Windows.
    static ROLLBACK_BLOCKED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Removes the new file at `live`.
fn remove_new(live: &Path) -> io::Result<()> {
    #[cfg(test)]
    if ROLLBACK_BLOCKED.get() {
        return Err(io::Error::from(io::ErrorKind::PermissionDenied));
    }
    fs::remove_file(live)
}

fn rollback_journal(
    content_dir: &Path,
    previous: &Path,
    journal: &SwapJournal,
    restore: &dyn Fn(&Path, &Path) -> io::Result<()>,
) -> io::Result<(Vec<String>, Vec<String>)> {
    let mut restored = Vec::new();
    let mut removed = Vec::new();
    let mut first_err: Option<io::Error> = None;

    for entry in journal.entries.iter().rev() {
        let live = content_dir.join(&entry.name);
        let old = previous.join(&entry.name);
        let old_saved = fs::symlink_metadata(&old).is_ok();
        let live_is_new = entry.has_new && (!entry.had_old || old_saved);
        if live_is_new && fs::symlink_metadata(&live).is_ok() {
            if let Err(err) = remove_new(&live) {
                if first_err.is_none() {
                    first_err = Some(err);
                }
                continue;
            }
            removed.push(entry.name.clone());
        }
        if old_saved {
            if let Err(err) = restore(&old, &live) {
                if first_err.is_none() {
                    first_err = Some(err);
                }
            } else {
                restored.push(entry.name.clone());
            }
        }
    }
    platform::sync_dir(content_dir);
    if let Some(err) = first_err {
        return Err(err);
    }
    Ok((restored, removed))
}

fn write_swap_journal(content_dir: &Path, journal: &SwapJournal) -> Result<(), ContentReplaceError> {
    let entries: Vec<serde_json::Value> = journal
        .entries
        .iter()
        .map(|entry| {
            serde_json::json!({
                "name": entry.name,
                "had_old": entry.had_old,
                "has_new": entry.has_new,
            })
        })
        .collect();
    let text = serde_json::json!({
        "format": CONTENT_SWAP_JOURNAL_FORMAT,
        "phase": "swapping",
        "staging_dir": journal.staging_dir,
        "previous_dir": journal.previous_dir,
        "from_build_id": journal.from_build_id,
        "to_build_id": journal.to_build_id,
        "entries": entries,
    })
    .to_string();
    let journal_path = content_dir.join(CONTENT_SWAP_JOURNAL_FILE);
    let tmp = content_dir.join(format!("{CONTENT_SWAP_JOURNAL_FILE}.{}.tmp", std::process::id()));
    write_file_synced(&tmp, text.as_bytes())?;
    if let Err(err) = fs::rename(&tmp, &journal_path) {
        let _ = fs::remove_file(&tmp);
        return Err(ContentReplaceError::Io(format!(
            "{}: {err}",
            journal_path.display()
        )));
    }
    platform::sync_dir(content_dir);
    Ok(())
}

fn parse_swap_journal(text: &str) -> Option<SwapJournal> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    let format = value.get("format")?.as_u64()?;
    if format == 0 || format > CONTENT_SWAP_JOURNAL_FORMAT {
        return None;
    }
    if value.get("phase")?.as_str()? != "swapping" {
        return None;
    }
    let staging_dir = value.get("staging_dir")?.as_str()?;
    let previous_dir = value.get("previous_dir")?.as_str()?;
    if !safe_entry_name(staging_dir) || !safe_entry_name(previous_dir) {
        return None;
    }
    let from_build_id = value.get("from_build_id")?.as_str()?.to_owned();
    let to_build_id = value.get("to_build_id")?.as_str()?.to_owned();
    let mut entries = Vec::new();
    for item in value.get("entries")?.as_array()? {
        let name = item.get("name")?.as_str()?;
        if !safe_entry_name(name) {
            return None;
        }
        let had_old = item.get("had_old")?.as_bool()?;
        let has_new = item.get("has_new")?.as_bool()?;
        if !had_old && !has_new {
            return None;
        }
        entries.push(SwapEntry {
            name: name.to_owned(),
            had_old,
            has_new,
        });
    }
    Some(SwapJournal {
        staging_dir: staging_dir.to_owned(),
        previous_dir: previous_dir.to_owned(),
        from_build_id,
        to_build_id,
        entries,
    })
}

fn safe_entry_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains(['/', '\\', '\0'])
        && matches!(
            Path::new(name).components().collect::<Vec<_>>().as_slice(),
            [Component::Normal(_)]
        )
}

fn read_capped_file(path: &Path, cap: u64) -> io::Result<Vec<u8>> {
    let file = File::open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    if meta.len() > cap {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("file exceeds {cap} byte limit"),
        ));
    }
    let mut bytes = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
    file.take(cap.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > cap {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("file exceeds {cap} byte limit"),
        ));
    }
    Ok(bytes)
}

fn copy_file_synced(src: &Path, dst: &Path) -> Result<(), ContentReplaceError> {
    let mut input = File::open(src)
        .map_err(|err| ContentReplaceError::SourceUnreachable(format!("{}: {err}", src.display())))?;
    let mut output =
        File::create(dst).map_err(|err| ContentReplaceError::Io(format!("{}: {err}", dst.display())))?;
    io::copy(&mut input, &mut output)
        .map_err(|err| ContentReplaceError::Io(format!("{}: {err}", dst.display())))?;
    output
        .sync_all()
        .map_err(|err| ContentReplaceError::Io(format!("{}: {err}", dst.display())))?;
    Ok(())
}

fn write_file_synced(dst: &Path, bytes: &[u8]) -> Result<(), ContentReplaceError> {
    let mut file =
        File::create(dst).map_err(|err| ContentReplaceError::Io(format!("{}: {err}", dst.display())))?;
    file.write_all(bytes)
        .map_err(|err| ContentReplaceError::Io(format!("{}: {err}", dst.display())))?;
    file.sync_all()
        .map_err(|err| ContentReplaceError::Io(format!("{}: {err}", dst.display())))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicU32;

    use regia_asset::content::{
        ADOPTED_MANIFEST_FILE, ADOPTED_PACKAGED_HASH_FILE, ADOPTED_SIGNATURE_FILE, ChunkState,
        ContentManager, ContentSettings, SignaturePolicy, SigningKey, serve_dir_loopback,
    };
    use regia_asset::{AssetId, AssetServer, AssetServerSettings, PakStreamOptions, PakStreamWriter};

    use super::*;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(label: &str) -> Self {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "regia-update-content-replace-{label}-{}-{n}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("mkdir scratch");
            Self(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_pak(path: &Path, entries: &[(AssetId, &str, &[u8])]) {
        let opts = PakStreamOptions {
            compress: false,
            ..PakStreamOptions::default()
        };
        let mut writer = PakStreamWriter::create(path, opts).expect("create pak");
        for (id, asset_path, bytes) in entries {
            writer
                .add_blob(*id, "regia_asset::CookedData", Some(asset_path), bytes)
                .expect("add blob");
        }
        writer.finish().expect("finish pak");
    }

    fn chunk_entry(dir: &Path, name: &str, delivery: Delivery, mount_order: u32) -> ChunkEntry {
        let file = format!("{name}.fpak");
        let path = dir.join(&file);
        ChunkEntry {
            name: name.to_owned(),
            size: fs::metadata(&path).expect("pak meta").len(),
            hash: hash_file(&path).expect("pak hash"),
            file,
            delivery,
            requires: Vec::new(),
            overrides: false,
            mount_order,
            assets: 1,
            blocks: Vec::new(),
        }
    }

    fn leaked_artifacts(dir: &Path) -> Vec<String> {
        let Ok(entries) = fs::read_dir(dir) else {
            return Vec::new();
        };
        entries
            .filter_map(Result::ok)
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|name| {
                name.ends_with(".staging")
                    || name.ends_with(".previous")
                    || name.ends_with(".tmp")
                    || name == CONTENT_SWAP_JOURNAL_FILE
            })
            .collect()
    }

    struct PackageFixture {
        _scratch: Scratch,
        content: PathBuf,
        install: PathBuf,
        host: PathBuf,
        published: PathBuf,
        base_id: AssetId,
        core_id: AssetId,
        key: SigningKey,
    }

    impl PackageFixture {
        fn new(label: &str) -> Self {
            let scratch = Scratch::new(label);
            let content = scratch.0.join("content");
            let install = scratch.0.join("install");
            let host = scratch.0.join("host");
            let published = host.join("1.0-2-new");
            fs::create_dir_all(&content).expect("content");
            fs::create_dir_all(&install).expect("install");
            fs::create_dir_all(&published).expect("published");

            let base_id = AssetId::new_random();
            let core_id = AssetId::new_random();
            write_pak(
                &content.join("base.fpak"),
                &[(base_id, "assets/base.bin", b"base-v1")],
            );
            write_pak(
                &content.join("core.fpak"),
                &[(core_id, "assets/core.bin", b"core-v1")],
            );

            let (key, _) = SigningKey::generate().expect("keygen");
            let trust = ContentTrust::new(SignaturePolicy::Required, vec![key.public_key()]).expect("trust");
            trust.write_to_dir(&content).expect("write trust");

            let mut packaged = ContentManifest::new("1.0-1-old", "linux");
            packaged.sequence = 2;
            packaged.compatible_with.push("1.0-2-new".into());
            packaged
                .chunks
                .push(chunk_entry(&content, "base", Delivery::Install, 0));
            packaged
                .chunks
                .push(chunk_entry(&content, "core", Delivery::Install, 1));
            packaged.write_to_dir(&content).expect("write packaged");

            Self {
                _scratch: scratch,
                content,
                install,
                host,
                published,
                base_id,
                core_id,
                key,
            }
        }

        fn publish_update(&self, sequence: u64, base_payload: &[u8], core_payload: &[u8], sign: bool) {
            write_pak(
                &self.published.join("base.fpak"),
                &[(self.base_id, "assets/base.bin", base_payload)],
            );
            write_pak(
                &self.published.join("core.fpak"),
                &[(self.core_id, "assets/core.bin", core_payload)],
            );
            let mut offered = ContentManifest::new("1.0-2-new", "linux");
            offered.sequence = sequence;
            offered.compatible_with.push("1.0-1-old".into());
            offered
                .chunks
                .push(chunk_entry(&self.published, "base", Delivery::Install, 0));
            offered
                .chunks
                .push(chunk_entry(&self.published, "core", Delivery::Install, 1));
            offered.chunks.push(ChunkEntry {
                name: "arena".into(),
                file: "arena.fpak".into(),
                size: 16,
                hash: "ab".repeat(32),
                delivery: Delivery::OnDemand,
                requires: Vec::new(),
                overrides: false,
                mount_order: 2,
                assets: 1,
                blocks: Vec::new(),
            });
            offered.write_to_dir(&self.published).expect("write offered");
            let sig_path = self.published.join(CONTENT_SIGNATURE_FILE);
            if sign {
                let bytes = fs::read(self.published.join(CONTENT_MANIFEST_FILE)).expect("read offered");
                let sig = self
                    .key
                    .sign_manifest(&bytes)
                    .to_ron_string()
                    .expect("encode sig");
                fs::write(&sig_path, sig).expect("write sig");
            } else {
                let _ = fs::remove_file(&sig_path);
            }
            fs::write(self.host.join("latest.ron"), "\"1.0-2-new\"\n").expect("write latest");
        }

        fn read_pak_payload(&self, pak_name: &str, id: AssetId) -> Vec<u8> {
            let reader = PakReader::open(&self.content.join(pak_name)).expect("open pak");
            reader.read_decompressed(id).expect("read asset")
        }
    }

    #[test]
    fn kib_asset_pack_upgrade_install_chunk_replacement_updates_packaged_content() {
        let fx = PackageFixture::new("http-replace");
        fx.publish_update(3, b"base-v2-updated", b"core-v2-updated", true);
        // Seed stale adopted files to verify they are cleared on commit.
        fs::write(fx.install.join(ADOPTED_MANIFEST_FILE), b"stale").expect("stale manifest");
        fs::write(fx.install.join(ADOPTED_SIGNATURE_FILE), b"stale").expect("stale sig");
        fs::write(fx.install.join(ADOPTED_PACKAGED_HASH_FILE), b"stale").expect("stale hash");

        let (url, _) = serve_dir_loopback(fx.host.clone()).expect("loopback server");
        let client = HttpClient::new();
        let report = replace_install_chunks(
            &fx.content,
            PublishedContent::Host {
                client: &client,
                base_url: &url,
            },
            &InstallChunkReplaceOptions {
                chunks: &[],
                install_dir: Some(&fx.install),
                mounted_chunks: &[],
            },
        )
        .expect("replace install chunks over HTTP");

        assert_eq!(report.previous_build_id, "1.0-1-old");
        assert_eq!(report.build_id, "1.0-2-new");
        assert_eq!(report.sequence, 3);
        assert_eq!(report.replaced, vec!["base".to_owned(), "core".to_owned()]);
        assert_eq!(
            report.signature,
            SignatureCheck::Verified {
                key_id: fx.key.key_id()
            }
        );
        assert!(
            leaked_artifacts(&fx.content).is_empty(),
            "leaked artifacts: {:?}",
            leaked_artifacts(&fx.content)
        );
        assert!(!fx.install.join(ADOPTED_MANIFEST_FILE).exists());

        // Consumer check: fresh AssetServer and ContentManager open and mount the replaced paks.
        let server_settings = AssetServerSettings {
            project_root: fx.content.clone(),
            content_dir: Some(fx.content.clone()),
            ..AssetServerSettings::default()
        };
        let mut server = AssetServer::open(server_settings).expect("AssetServer opens replaced package");
        assert!(server.refused_chunks().is_empty());
        let content_settings = ContentSettings {
            content_dir: fx.content.clone(),
            install_dir: fx.install.clone(),
            mount_installed_at_startup: true,
            background_verify: false,
            ..ContentSettings::for_content_dir(&fx.content)
        };
        let mut manager = ContentManager::open(&content_settings).expect("ContentManager opens");
        assert_eq!(manager.manifest().build_id, "1.0-2-new");
        manager.sync_with_server(&mut server, true);
        assert_eq!(manager.state("base"), Some(ChunkState::Mounted));
        assert_eq!(manager.state("core"), Some(ChunkState::Mounted));
        assert_eq!(fx.read_pak_payload("base.fpak", fx.base_id), b"base-v2-updated");
        assert_eq!(fx.read_pak_payload("core.fpak", fx.core_id), b"core-v2-updated");
    }

    #[test]
    fn kib_asset_pack_upgrade_install_chunk_directory_subset_preserves_siblings() {
        let fx = PackageFixture::new("dir-subset");
        fx.publish_update(3, b"base-v2-ignored", b"core-v2-only", true);
        let original_base = fs::read(fx.content.join("base.fpak")).expect("read base");

        let report = replace_install_chunks(
            &fx.content,
            PublishedContent::Directory(&fx.published),
            &InstallChunkReplaceOptions {
                chunks: &["core"],
                install_dir: None,
                mounted_chunks: &[],
            },
        )
        .expect("replace subset install chunk");

        assert_eq!(report.replaced, vec!["core".to_owned()]);
        assert!(leaked_artifacts(&fx.content).is_empty());
        assert_eq!(
            fs::read(fx.content.join("base.fpak")).expect("base"),
            original_base
        );
        assert_eq!(fx.read_pak_payload("core.fpak", fx.core_id), b"core-v2-only");
        // Both untouched base and replaced core still pass AssetServer startup verification.
        let server_settings = AssetServerSettings {
            project_root: fx.content.clone(),
            content_dir: Some(fx.content.clone()),
            ..AssetServerSettings::default()
        };
        let server = AssetServer::open(server_settings).expect("server opens subset-updated package");
        assert!(server.refused_chunks().is_empty());
    }

    #[test]
    fn kib_asset_pack_upgrade_install_chunk_failed_signature_refuses_and_keeps_package() {
        let fx = PackageFixture::new("bad-sig");
        fx.publish_update(3, b"base-evil", b"core-evil", false);
        let before_manifest = fs::read(fx.content.join(CONTENT_MANIFEST_FILE)).expect("manifest");
        let before_base = fs::read(fx.content.join("base.fpak")).expect("base");

        // Missing signature under Required policy.
        let err = replace_install_chunks(
            &fx.content,
            PublishedContent::Directory(&fx.published),
            &InstallChunkReplaceOptions::default(),
        )
        .expect_err("missing sig refused");
        assert_eq!(err.reason(), "content_signature_missing");
        assert!(leaked_artifacts(&fx.content).is_empty());

        // Untrusted signing key.
        let (other_key, _) = SigningKey::generate().expect("other key");
        let bytes = fs::read(fx.published.join(CONTENT_MANIFEST_FILE)).expect("manifest bytes");
        let bad_sig = other_key.sign_manifest(&bytes).to_ron_string().expect("sig");
        fs::write(fx.published.join(CONTENT_SIGNATURE_FILE), bad_sig).expect("write sig");
        let err = replace_install_chunks(
            &fx.content,
            PublishedContent::Directory(&fx.published),
            &InstallChunkReplaceOptions::default(),
        )
        .expect_err("untrusted key refused");
        assert_eq!(err.reason(), "content_signature_invalid");
        assert!(leaked_artifacts(&fx.content).is_empty());

        // Tampered manifest bytes with valid signature from trusted key.
        fx.publish_update(3, b"base-evil", b"core-evil", true);
        let mut tampered = fs::read_to_string(fx.published.join(CONTENT_MANIFEST_FILE)).expect("text");
        tampered.push_str("\n// tampered\n");
        fs::write(fx.published.join(CONTENT_MANIFEST_FILE), tampered).expect("tamper");
        let err = replace_install_chunks(
            &fx.content,
            PublishedContent::Directory(&fx.published),
            &InstallChunkReplaceOptions::default(),
        )
        .expect_err("tampered manifest refused");
        assert_eq!(err.reason(), "content_signature_invalid");
        assert!(leaked_artifacts(&fx.content).is_empty());

        // Package stayed byte-for-byte intact and serves v1.
        assert_eq!(
            fs::read(fx.content.join(CONTENT_MANIFEST_FILE)).expect("m"),
            before_manifest
        );
        assert_eq!(fs::read(fx.content.join("base.fpak")).expect("b"), before_base);
        assert_eq!(fx.read_pak_payload("base.fpak", fx.base_id), b"base-v1");
    }

    #[test]
    fn kib_asset_pack_upgrade_install_chunk_rollback_sequence_refused() {
        let fx = PackageFixture::new("rollback-seq");
        fx.publish_update(1, b"base-older", b"core-older", true);
        let err = replace_install_chunks(
            &fx.content,
            PublishedContent::Directory(&fx.published),
            &InstallChunkReplaceOptions::default(),
        )
        .expect_err("older sequence refused");
        assert_eq!(err.reason(), "content_manifest_rollback");
        assert!(leaked_artifacts(&fx.content).is_empty());
        assert_eq!(fx.read_pak_payload("base.fpak", fx.base_id), b"base-v1");
    }

    #[test]
    fn kib_asset_pack_upgrade_install_chunk_corrupt_pak_refused_before_swap() {
        let fx = PackageFixture::new("corrupt-pak");
        fx.publish_update(3, b"base-v2", b"core-v2", true);
        let pak_path = fx.published.join("base.fpak");
        let original = fs::read(&pak_path).expect("pak");

        // Wrong size.
        fs::write(&pak_path, &original[..original.len() / 2]).expect("truncate");
        let err = replace_install_chunks(
            &fx.content,
            PublishedContent::Directory(&fx.published),
            &InstallChunkReplaceOptions::default(),
        )
        .expect_err("wrong size refused");
        assert_eq!(err.reason(), "chunk_size_mismatch");
        assert!(leaked_artifacts(&fx.content).is_empty());

        // Right size, bad magic -> unreadable pak.
        let mut unreadable = original.clone();
        unreadable[..4].copy_from_slice(b"NOPE");
        fs::write(&pak_path, &unreadable).expect("corrupt magic");
        let err = replace_install_chunks(
            &fx.content,
            PublishedContent::Directory(&fx.published),
            &InstallChunkReplaceOptions::default(),
        )
        .expect_err("unreadable pak refused");
        assert_eq!(err.reason(), "chunk_unreadable");
        assert!(leaked_artifacts(&fx.content).is_empty());

        // Valid pak of matching length with a flipped payload byte -> integrity mismatch.
        let mut tampered_body = original.clone();
        let payload_at = tampered_body
            .windows(b"base-v2".len())
            .position(|w| w == b"base-v2")
            .expect("uncompressed payload bytes present");
        tampered_body[payload_at] ^= 0xff;
        fs::write(&pak_path, &tampered_body).expect("tamper payload");
        assert_eq!(
            fs::metadata(&pak_path).expect("meta").len(),
            original.len() as u64
        );
        let err = replace_install_chunks(
            &fx.content,
            PublishedContent::Directory(&fx.published),
            &InstallChunkReplaceOptions::default(),
        )
        .expect_err("hash mismatch refused");
        assert_eq!(err.reason(), "chunk_integrity_mismatch");
        assert!(leaked_artifacts(&fx.content).is_empty());
        assert_eq!(fx.read_pak_payload("base.fpak", fx.base_id), b"base-v1");
    }

    #[test]
    fn kib_asset_pack_upgrade_install_chunk_active_reader_refused_without_leaking() {
        let fx = PackageFixture::new("active-reader");
        fx.publish_update(3, b"base-v2", b"core-v2", true);

        // Mounted chunk list refuses immediately.
        let err = replace_install_chunks(
            &fx.content,
            PublishedContent::Directory(&fx.published),
            &InstallChunkReplaceOptions {
                chunks: &[],
                install_dir: None,
                mounted_chunks: &["base"],
            },
        )
        .expect_err("mounted chunk refused");
        assert_eq!(err.reason(), "chunk_in_use");
        assert!(leaked_artifacts(&fx.content).is_empty());

        // Active ContentReaderGuard refuses before staging.
        let reader_guard = ContentReaderGuard::acquire(&fx.content).expect("acquire reader");
        assert_eq!(ContentReaderGuard::active_readers(&fx.content), 1);
        let err = replace_install_chunks(
            &fx.content,
            PublishedContent::Directory(&fx.published),
            &InstallChunkReplaceOptions::default(),
        )
        .expect_err("active reader lock refused");
        assert_eq!(err.reason(), "chunk_in_use");
        assert!(leaked_artifacts(&fx.content).is_empty());
        assert_eq!(fx.read_pak_payload("base.fpak", fx.base_id), b"base-v1");

        // Releasing the active reader allows replacement to succeed cleanly.
        drop(reader_guard);
        assert_eq!(ContentReaderGuard::active_readers(&fx.content), 0);
        let report = replace_install_chunks(
            &fx.content,
            PublishedContent::Directory(&fx.published),
            &InstallChunkReplaceOptions::default(),
        )
        .expect("replacement succeeds once reader releases");
        assert_eq!(report.replaced, vec!["base".to_owned(), "core".to_owned()]);
        assert!(leaked_artifacts(&fx.content).is_empty());
        assert_eq!(fx.read_pak_payload("base.fpak", fx.base_id), b"base-v2");
    }

    #[test]
    fn kib_asset_pack_upgrade_install_chunk_failed_write_rolls_back_and_cleans_staging() {
        let fx = PackageFixture::new("write-rollback");
        fx.publish_update(3, b"base-v2", b"core-v2", true);
        let before_manifest = fs::read(fx.content.join(CONTENT_MANIFEST_FILE)).expect("manifest");
        let before_base = fs::read(fx.content.join("base.fpak")).expect("base");
        let before_core = fs::read(fx.content.join("core.fpak")).expect("core");

        // Fail at rename step 4 (after base.fpak moved to previous + new base.fpak moved into
        // place, and core.fpak moved to previous, failing when moving new core.fpak in).
        let err = replace_install_chunks_with_hooks(
            &fx.content,
            PublishedContent::Directory(&fx.published),
            &InstallChunkReplaceOptions::default(),
            &InstallChunkSwapHooks {
                fail_on_rename: Some(4),
                fail_as_busy: false,
                ..InstallChunkSwapHooks::default()
            },
        )
        .expect_err("mid-swap rename failure must fail");
        assert_eq!(err.reason(), "io");
        assert!(
            leaked_artifacts(&fx.content).is_empty(),
            "leaked artifacts after rollback: {:?}",
            leaked_artifacts(&fx.content)
        );
        assert_eq!(
            fs::read(fx.content.join(CONTENT_MANIFEST_FILE)).expect("m"),
            before_manifest
        );
        assert_eq!(fs::read(fx.content.join("base.fpak")).expect("b"), before_base);
        assert_eq!(fs::read(fx.content.join("core.fpak")).expect("c"), before_core);

        // Active-reader sharing violation mid-swap rolls back with `chunk_in_use`.
        let err = replace_install_chunks_with_hooks(
            &fx.content,
            PublishedContent::Directory(&fx.published),
            &InstallChunkReplaceOptions::default(),
            &InstallChunkSwapHooks {
                fail_on_rename: Some(5),
                fail_as_busy: true,
                ..InstallChunkSwapHooks::default()
            },
        )
        .expect_err("mid-swap busy failure must fail");
        assert_eq!(err.reason(), "chunk_in_use");
        assert!(leaked_artifacts(&fx.content).is_empty());
        assert_eq!(fx.read_pak_payload("base.fpak", fx.base_id), b"base-v1");
        assert_eq!(fx.read_pak_payload("core.fpak", fx.core_id), b"core-v1");
    }

    /// The old paks are only in the backup folder once a rollback failed, so the folder and the journal that names
    /// it stay until a later start has put every file back.
    #[test]
    fn a_rollback_that_fails_keeps_the_backup_until_the_next_start_repairs_it() {
        let fx = PackageFixture::new("rollback-fails");
        fx.publish_update(3, b"base-v2", b"core-v2", true);
        let names = [CONTENT_MANIFEST_FILE, "base.fpak", "core.fpak"];
        let read_all = || names.map(|name| fs::read(fx.content.join(name)).ok());
        let before = read_all();
        let err = replace_install_chunks_with_hooks(
            &fx.content,
            PublishedContent::Directory(&fx.published),
            &InstallChunkReplaceOptions::default(),
            &InstallChunkSwapHooks {
                fail_on_rename: Some(4),
                fail_restore: true,
                ..InstallChunkSwapHooks::default()
            },
        )
        .expect_err("the swap and its rollback fail");
        assert_eq!(err.reason(), "io");
        assert_ne!(read_all(), before, "the rollback did not finish");
        assert!(
            fx.content.join(CONTENT_SWAP_JOURNAL_FILE).is_file(),
            "the journal stays"
        );

        let recovery = recover_install_chunk_swap(&fx.content)
            .expect("recovery succeeds")
            .expect("the journal is still there");
        assert!(recovery.restored.contains(&"base.fpak".to_owned()));
        assert_eq!(read_all(), before);
        assert!(leaked_artifacts(&fx.content).is_empty());
        assert_eq!(recover_install_chunk_swap(&fx.content).expect("done"), None);
    }

    #[test]
    fn kib_asset_pack_upgrade_install_chunk_crash_cut_recovers_cleanly() {
        let fx = PackageFixture::new("crash-cut");
        fx.publish_update(3, b"base-v2", b"core-v2", true);
        let before_manifest = fs::read(fx.content.join(CONTENT_MANIFEST_FILE)).expect("manifest");
        let before_base = fs::read(fx.content.join("base.fpak")).expect("base");
        let before_core = fs::read(fx.content.join("core.fpak")).expect("core");

        // Simulate a crash right after moving base.fpak into place (2 renames completed).
        let err = replace_install_chunks_with_hooks(
            &fx.content,
            PublishedContent::Directory(&fx.published),
            &InstallChunkReplaceOptions::default(),
            &InstallChunkSwapHooks {
                cut_after_renames: Some(2),
                ..InstallChunkSwapHooks::default()
            },
        )
        .expect_err("cut simulates crash");
        assert_eq!(err.reason(), "io");
        assert!(fx.content.join(CONTENT_SWAP_JOURNAL_FILE).is_file());

        let recovery = recover_install_chunk_swap(&fx.content)
            .expect("recovery succeeds")
            .expect("journal recovered");
        assert_eq!(recovery.from_build_id, "1.0-1-old");
        assert_eq!(recovery.to_build_id, "1.0-2-new");
        assert!(recovery.restored.contains(&"base.fpak".to_owned()));
        assert!(
            leaked_artifacts(&fx.content).is_empty(),
            "leaked artifacts after recovery: {:?}",
            leaked_artifacts(&fx.content)
        );
        assert_eq!(
            fs::read(fx.content.join(CONTENT_MANIFEST_FILE)).expect("m"),
            before_manifest
        );
        assert_eq!(fs::read(fx.content.join("base.fpak")).expect("b"), before_base);
        assert_eq!(fs::read(fx.content.join("core.fpak")).expect("c"), before_core);
        assert_eq!(recover_install_chunk_swap(&fx.content).expect("idempotent"), None);
    }

    /// A swap whose own rollback fails keeps the old files and the journal, so the next start puts the package
    /// back.
    #[test]
    fn a_failed_rollback_keeps_the_backup_and_the_journal() {
        let fx = PackageFixture::new("rollback-fails");
        fx.publish_update(3, b"base-v2", b"core-v2", true);
        let before_manifest = fs::read(fx.content.join(CONTENT_MANIFEST_FILE)).expect("manifest");
        ROLLBACK_BLOCKED.set(true);
        let err = replace_install_chunks_with_hooks(
            &fx.content,
            PublishedContent::Directory(&fx.published),
            &InstallChunkReplaceOptions::default(),
            &InstallChunkSwapHooks {
                fail_on_rename: Some(4),
                ..InstallChunkSwapHooks::default()
            },
        )
        .expect_err("the swap and its rollback fail");
        ROLLBACK_BLOCKED.set(false);
        assert_eq!(err.reason(), "io");
        assert!(err.to_string().contains("rollback failed"), "{err}");
        assert!(fx.content.join(CONTENT_SWAP_JOURNAL_FILE).is_file());

        let recovery = recover_install_chunk_swap(&fx.content)
            .expect("recovery succeeds")
            .expect("journal recovered");
        assert!(recovery.restored.contains(&"base.fpak".to_owned()));
        assert_eq!(
            fs::read(fx.content.join(CONTENT_MANIFEST_FILE)).expect("m"),
            before_manifest
        );
        assert_eq!(fx.read_pak_payload("base.fpak", fx.base_id), b"base-v1");
        assert_eq!(fx.read_pak_payload("core.fpak", fx.core_id), b"core-v1");
        assert!(leaked_artifacts(&fx.content).is_empty());
    }

    #[test]
    fn kib_asset_pack_upgrade_install_chunk_refuses_non_install_chunk() {
        let fx = PackageFixture::new("non-install");
        fx.publish_update(3, b"base-v2", b"core-v2", true);
        let err = replace_install_chunks(
            &fx.content,
            PublishedContent::Directory(&fx.published),
            &InstallChunkReplaceOptions {
                chunks: &["arena"],
                install_dir: None,
                mounted_chunks: &[],
            },
        )
        .expect_err("non-install chunk refused");
        assert_eq!(err.reason(), "chunk_not_install");
        assert!(leaked_artifacts(&fx.content).is_empty());
    }
}
