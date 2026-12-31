// SPDX-License-Identifier: MPL-2.0
//! Content-addressed, chunked asset replication and path claims (spec 127 § 9).
//!
//! Source assets under `assets/` (plus their `.meta` sidecars) and project config documents under
//! `config/` replicate in 512 KiB chunks verified by BLAKE3. Pushes require an active path claim
//! in the shared [`LeaseTable`] (`LeaseKey::Path`), stage to `.regia/collab/staging/`, verify the
//! hash, and publish via atomic rename so the live cooker never observes a partial file.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::Refusal;
use super::files;
use super::leases::{LeaseKey, LeaseTable};

/// Payload bytes per `asset_chunk` frame (512 KiB; base64-wrapped fits inside `MAX_FRAME`).
pub const ASSET_CHUNK_BYTES: usize = 512 * 1024;
/// Maximum size of a single replicated asset file (2 GiB, spec 127 § 9.4).
pub const MAX_ASSET_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Maximum bytes a participant may hold in staged transfers other than the one a chunk extends
/// (64 MiB = 128 chunks, spec 127 § 9.4). The transfer being extended is bounded by
/// [`MAX_ASSET_BYTES`] instead, so one file can grow past 64 MiB while parallel partial pushes
/// cannot fill the staging directory.
pub const MAX_IN_FLIGHT_BYTES: usize = 64 * 1024 * 1024;
/// Most pull digests the replicator caches between chunks of the same file.
const PULL_DIGEST_CACHE: usize = 64;
/// Maximum rows in a session's asset manifest (spec 127 § 9.4).
pub const MAX_MANIFEST_ROWS: usize = 65_536;
/// Maximum asset chunks processed per participant per pump step (4 MiB/tick, spec 127 § 4.3).
pub const MAX_ASSET_CHUNKS_PER_STEP: usize = 8;

/// Asset-replication error codes (spec 127 § 9.6).
pub mod asset_codes {
    /// File exceeds [`super::MAX_ASSET_BYTES`] or the participant's other partial transfers
    /// already hold [`super::MAX_IN_FLIGHT_BYTES`].
    pub const TOO_LARGE: &str = "collab_asset_too_large";
    /// Assembled file failed BLAKE3 verification after retry (pull) or on commit (push).
    pub const CORRUPT: &str = "collab_asset_corrupt";
    /// Push named an older manifest counter than the host's current counter.
    pub const STALE: &str = "collab_asset_stale";
    /// Another participant holds the claim on this asset path.
    pub const LOCKED: &str = "collab_asset_locked";
    /// Push or release attempted without holding a claim on the asset path.
    pub const NOT_CLAIMED: &str = "collab_asset_not_claimed";
    /// Path is absolute, contains `..`, escapes the project root, or sits outside `assets/` and `config/`.
    pub const OUT_OF_ROOT: &str = "collab_asset_out_of_root";
    /// Session asset manifest reached [`super::MAX_MANIFEST_ROWS`].
    pub const MANIFEST_FULL: &str = "collab_asset_manifest_full";
    /// Malformed asset-replication parameters or base64 payload.
    pub const BAD_PARAMS: &str = "collab_asset_bad_params";
}

/// One row of the session's asset manifest (§ 9.2).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssetManifestRow {
    /// Forward-slash project-relative path under `assets/` or `config/`.
    pub path: String,
    /// Lowercase 64-hex BLAKE3 digest of the file.
    pub blake3: String,
    /// File size in bytes.
    pub size: u64,
    /// Optional `.meta` sidecar BLAKE3 digest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta_blake3: Option<String>,
    /// Optional `.meta` sidecar size in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta_size: Option<u64>,
}

/// In-memory session asset manifest with a monotonic version counter.
#[derive(Clone, Debug, Default)]
pub struct AssetManifest {
    counter: u64,
    rows: BTreeMap<String, AssetManifestRow>,
}

impl AssetManifest {
    /// Current manifest counter (incremented on every committed asset write).
    #[must_use]
    pub fn counter(&self) -> u64 {
        self.counter
    }

    /// Number of tracked rows.
    #[must_use]
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    /// Whether the manifest has no rows.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// Looks up one row by normalized project-relative path.
    #[must_use]
    pub fn get(&self, path: &str) -> Option<&AssetManifestRow> {
        self.rows.get(path)
    }

    /// All rows in sorted path order.
    pub fn rows(&self) -> impl Iterator<Item = &AssetManifestRow> {
        self.rows.values()
    }

    /// BLAKE3 digest of the whole manifest (for `welcome` and snapshot consistency checks).
    #[must_use]
    pub fn digest(&self) -> String {
        let mut hasher = blake3::Hasher::new();
        hasher.update(&self.counter.to_le_bytes());
        for row in self.rows.values() {
            hasher.update(&(row.path.len() as u64).to_le_bytes());
            hasher.update(row.path.as_bytes());
            hasher.update(row.blake3.as_bytes());
            hasher.update(&row.size.to_le_bytes());
            if let Some(meta) = &row.meta_blake3 {
                hasher.update(meta.as_bytes());
            }
        }
        hasher.finalize().to_hex().to_string()
    }

    /// Scans `assets/` and `config/` under `project` to build the manifest.
    ///
    /// # Errors
    /// `collab_asset_manifest_full` if more than [`MAX_MANIFEST_ROWS`] files exist, or
    /// `collab_io` on filesystem failure.
    pub fn scan(project: &Path) -> Result<Self, Refusal> {
        let mut manifest = Self::default();
        manifest.refresh(project)?;
        Ok(manifest)
    }

    /// Refreshes the manifest rows from `assets/` and `config/` under `project`.
    ///
    /// # Errors
    /// `collab_asset_manifest_full` or `collab_io`.
    pub fn refresh(&mut self, project: &Path) -> Result<(), Refusal> {
        let mut files_found: BTreeMap<String, (String, u64)> = BTreeMap::new();
        let mut metas_found: BTreeMap<String, (String, u64)> = BTreeMap::new();
        for root_name in ["assets", "config"] {
            let root = project.join(root_name);
            if !root.is_dir() {
                continue;
            }
            walk_dir(project, &root, &mut files_found, &mut metas_found)?;
        }
        if files_found.len() > MAX_MANIFEST_ROWS {
            return Err(Refusal::new(
                asset_codes::MANIFEST_FULL,
                format!("Asset manifest exceeds {MAX_MANIFEST_ROWS} rows."),
            ));
        }
        let mut rows = BTreeMap::new();
        for (path, (blake3, size)) in files_found {
            let meta_key = format!("{path}.meta");
            let (meta_blake3, meta_size) = metas_found
                .remove(&meta_key)
                .map_or((None, None), |(h, s)| (Some(h), Some(s)));
            rows.insert(
                path.clone(),
                AssetManifestRow {
                    path,
                    blake3,
                    size,
                    meta_blake3,
                    meta_size,
                },
            );
        }
        // Any orphan `.meta` files still count within the bound.
        for (meta_path, (blake3, size)) in metas_found {
            if rows.len() >= MAX_MANIFEST_ROWS {
                return Err(Refusal::new(
                    asset_codes::MANIFEST_FULL,
                    format!("Asset manifest exceeds {MAX_MANIFEST_ROWS} rows."),
                ));
            }
            rows.insert(
                meta_path.clone(),
                AssetManifestRow {
                    path: meta_path,
                    blake3,
                    size,
                    meta_blake3: None,
                    meta_size: None,
                },
            );
        }
        self.rows = rows;
        Ok(())
    }

    /// Inserts or updates a row directly (also used when a guest mirrors a manifest frame).
    ///
    /// # Errors
    /// `collab_asset_manifest_full` when inserting a new row past [`MAX_MANIFEST_ROWS`].
    pub fn upsert(&mut self, row: AssetManifestRow) -> Result<(), Refusal> {
        if !self.rows.contains_key(&row.path) && self.rows.len() >= MAX_MANIFEST_ROWS {
            return Err(Refusal::new(
                asset_codes::MANIFEST_FULL,
                format!("Asset manifest exceeds {MAX_MANIFEST_ROWS} rows."),
            ));
        }
        self.rows.insert(row.path.clone(), row);
        Ok(())
    }

    /// Replaces the mirrored manifest on a guest from host-sent rows and counter.
    pub fn replace_mirror(&mut self, counter: u64, rows: Vec<AssetManifestRow>) {
        self.counter = counter;
        self.rows.clear();
        for row in rows.into_iter().take(MAX_MANIFEST_ROWS) {
            self.rows.insert(row.path.clone(), row);
        }
    }

    /// Advances the manifest counter by 1 and returns the new value.
    pub fn bump_counter(&mut self) -> u64 {
        self.counter += 1;
        self.counter
    }
}

fn walk_dir(
    project: &Path,
    dir: &Path,
    files_found: &mut BTreeMap<String, (String, u64)>,
    metas_found: &mut BTreeMap<String, (String, u64)>,
) -> Result<(), Refusal> {
    let entries =
        std::fs::read_dir(dir).map_err(|e| Refusal::new(files::IO, format!("{}: {e}", dir.display())))?;
    for entry in entries {
        let entry = entry.map_err(|e| Refusal::new(files::IO, e.to_string()))?;
        let path = entry.path();
        let meta = entry
            .metadata()
            .map_err(|e| Refusal::new(files::IO, format!("{}: {e}", path.display())))?;
        if meta.is_dir() {
            walk_dir(project, &path, files_found, metas_found)?;
        } else if meta.is_file() {
            let rel = path
                .strip_prefix(project)
                .map_err(|_| Refusal::new(asset_codes::OUT_OF_ROOT, "Path escaped project root."))?;
            let normalized = rel.to_string_lossy().replace('\\', "/");
            let hash = hash_file(&path)?;
            if normalized.ends_with(".meta") {
                metas_found.insert(normalized, (hash, meta.len()));
            } else {
                if files_found.len() >= MAX_MANIFEST_ROWS {
                    return Err(Refusal::new(
                        asset_codes::MANIFEST_FULL,
                        format!("Asset manifest exceeds {MAX_MANIFEST_ROWS} rows."),
                    ));
                }
                files_found.insert(normalized, (hash, meta.len()));
            }
        }
    }
    Ok(())
}

/// Validates and normalizes an asset path: must sit strictly inside `assets/` or `config/`,
/// have no `..`, no absolute prefix, and no control characters.
///
/// # Errors
/// `collab_asset_out_of_root` or `collab_asset_bad_params`.
pub fn normalize_asset_path(raw: &str) -> Result<String, Refusal> {
    if raw.is_empty() || raw.contains('\0') || raw.chars().any(char::is_control) {
        return Err(Refusal::new(
            asset_codes::BAD_PARAMS,
            "Asset path must be a non-empty relative path without control characters.",
        ));
    }
    if raw.starts_with('/') || raw.starts_with('\\') || raw.contains(':') {
        return Err(Refusal::new(
            asset_codes::OUT_OF_ROOT,
            "Asset path must be project-relative under assets/ or config/.",
        ));
    }
    let replaced = raw.replace('\\', "/");
    let mut parts = Vec::new();
    for component in Path::new(&replaced).components() {
        match component {
            Component::Normal(seg) => {
                let s = seg.to_string_lossy();
                if s.is_empty() {
                    continue;
                }
                parts.push(s.into_owned());
            }
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(Refusal::new(
                    asset_codes::OUT_OF_ROOT,
                    "Asset path must not traverse outside assets/ or config/.",
                ));
            }
            Component::CurDir => {}
        }
    }
    let Some(first) = parts.first() else {
        return Err(Refusal::new(
            asset_codes::OUT_OF_ROOT,
            "Asset path must sit under assets/ or config/.",
        ));
    };
    if (first != "assets" && first != "config") || parts.len() < 2 {
        return Err(Refusal::new(
            asset_codes::OUT_OF_ROOT,
            "Asset path must name a file under assets/ or config/.",
        ));
    }
    Ok(parts.join("/"))
}

/// Resolves `normalized` under `project` and verifies no existing ancestor symlink escapes
/// `project`.
///
/// # Errors
/// `collab_asset_out_of_root` or `collab_io`.
pub fn resolve_under_project(project: &Path, normalized: &str) -> Result<PathBuf, Refusal> {
    let clean = normalize_asset_path(normalized)?;
    let canonical_root = std::fs::canonicalize(project).unwrap_or_else(|_| project.to_path_buf());
    let target = project.join(&clean);
    let mut probe = target.as_path();
    while !probe.exists() {
        let Some(parent) = probe.parent() else {
            break;
        };
        probe = parent;
    }
    if probe.exists() {
        let canonical_probe =
            std::fs::canonicalize(probe).map_err(|e| Refusal::new(files::IO, e.to_string()))?;
        if !canonical_probe.starts_with(&canonical_root) {
            return Err(Refusal::new(
                asset_codes::OUT_OF_ROOT,
                "Resolved asset path escapes the project root.",
            ));
        }
    }
    Ok(target)
}

/// Computes the lowercase 64-hex BLAKE3 digest of a file on disk.
///
/// # Errors
/// `collab_io` on read failure.
pub fn hash_file(path: &Path) -> Result<String, Refusal> {
    let mut file =
        File::open(path).map_err(|e| Refusal::new(files::IO, format!("{}: {e}", path.display())))?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| Refusal::new(files::IO, format!("{}: {e}", path.display())))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().to_hex().to_string())
}

/// Computes the lowercase 64-hex BLAKE3 digest of bytes in memory.
#[must_use]
pub fn hash_bytes(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

/// One in-flight staged asset push under `.regia/collab/staging/`.
#[derive(Debug)]
struct StagedPush {
    participant: u64,
    path: String,
    is_meta: bool,
    staging_path: PathBuf,
    total_size: u64,
    expected_blake3: String,
    written_bytes: u64,
}

/// One active transfer summary for status/UI reporting.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TransferSummary {
    /// Transfer key (`path` or `path.meta`).
    pub path: String,
    /// Owning participant id.
    pub participant: u64,
    /// Bytes staged so far.
    pub written_bytes: u64,
    /// Declared total bytes.
    pub total_size: u64,
}

/// Host-side asset replication coordinator (spec 127 § 9): manifest, staging area, bounds,
/// atomic publish, and claims in the shared [`LeaseTable`].
#[derive(Debug, Default)]
pub struct AssetReplicator {
    manifest: AssetManifest,
    staged: HashMap<(u64, String), StagedPush>,
    pull_digests: HashMap<String, PullDigest>,
    next_temp: u64,
}

/// The digest of one pulled file, reused by later chunks while its length and modification time
/// are unchanged, so a pull hashes the file once instead of once per chunk.
#[derive(Debug)]
struct PullDigest {
    size: u64,
    modified: Option<std::time::SystemTime>,
    blake3: String,
}

/// One committed asset push result (for session log and `asset_ack`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AssetCommit {
    /// Normalized asset path (or `.meta` path).
    pub path: String,
    /// Verified BLAKE3 hash of the committed file.
    pub blake3: String,
    /// Committed file size in bytes.
    pub size: u64,
    /// New manifest counter after commit.
    pub manifest_counter: u64,
}

/// Parameters for one pushed asset chunk.
#[derive(Clone, Debug)]
pub struct PushChunk {
    /// Normalized project-relative asset path (base asset path even when `is_meta` is true).
    pub path: String,
    /// Whether this chunk writes the `.meta` sidecar instead of the asset file itself.
    pub is_meta: bool,
    /// Byte offset inside the target file.
    pub offset: u64,
    /// Declared total file size in bytes.
    pub total_size: u64,
    /// Declared 64-hex BLAKE3 digest of the full file.
    pub blake3: String,
    /// Optional manifest counter precondition (`collab_asset_stale` on mismatch).
    pub base_counter: Option<u64>,
    /// Base64-encoded chunk payload (at most [`ASSET_CHUNK_BYTES`] decoded bytes).
    pub bytes_b64: String,
    /// Whether this chunk completes the transfer and triggers verification + atomic rename.
    pub done: bool,
}

impl AssetReplicator {
    /// Creates an empty replicator and scans `project` when `Some`.
    #[must_use]
    pub fn for_project(project: Option<&Path>) -> Self {
        let mut replicator = Self::default();
        if let Some(root) = project {
            let _ = replicator.manifest.refresh(root);
        }
        replicator
    }

    /// Current asset manifest.
    #[must_use]
    pub fn manifest(&self) -> &AssetManifest {
        &self.manifest
    }

    /// Mutable asset manifest (for host refresh or guest mirror updates).
    pub fn manifest_mut(&mut self) -> &mut AssetManifest {
        &mut self.manifest
    }

    /// Active staged push transfers for UI / `editor.collab_assets { action: "status" }`.
    #[must_use]
    pub fn transfers(&self) -> Vec<TransferSummary> {
        let mut out: Vec<_> = self
            .staged
            .values()
            .map(|s| TransferSummary {
                path: if s.is_meta {
                    format!("{}.meta", s.path)
                } else {
                    s.path.clone()
                },
                participant: s.participant,
                written_bytes: s.written_bytes,
                total_size: s.total_size,
            })
            .collect();
        out.sort_by(|a, b| a.path.cmp(&b.path).then(a.participant.cmp(&b.participant)));
        out
    }

    /// Claims an asset path in the shared `leases` table (§ 9.3).
    ///
    /// # Errors
    /// `collab_asset_out_of_root`, `collab_asset_bad_params`, `collab_asset_locked`, or
    /// `collab_too_many_locks`.
    pub fn claim(
        &self,
        leases: &mut LeaseTable,
        participant: u64,
        raw_path: &str,
        step: u64,
    ) -> Result<String, Refusal> {
        let path = normalize_asset_path(raw_path)?;
        refuse_sidecar_base(&path)?;
        let mut keys = BTreeSet::new();
        keys.insert(LeaseKey::Path(path.clone()));
        leases.acquire(participant, &keys, step, false).map_err(|err| {
            if err.code == "collab_locked" {
                Refusal::new(
                    asset_codes::LOCKED,
                    "Another participant holds a claim on this asset.",
                )
                .with(err.data)
            } else {
                err
            }
        })?;
        Ok(path)
    }

    /// Releases an asset path claim in the shared `leases` table (§ 9.3).
    ///
    /// # Errors
    /// `collab_asset_out_of_root`, `collab_asset_bad_params`, or `collab_asset_not_claimed`.
    pub fn release(
        &mut self,
        leases: &mut LeaseTable,
        participant: u64,
        raw_path: &str,
    ) -> Result<String, Refusal> {
        let path = normalize_asset_path(raw_path)?;
        let mut keys = BTreeSet::new();
        keys.insert(LeaseKey::Path(path.clone()));
        leases.release(participant, &keys).map_err(|err| {
            if err.code == "collab_not_held" {
                Refusal::new(
                    asset_codes::NOT_CLAIMED,
                    "This participant does not hold a claim on that asset.",
                )
                .with(err.data)
            } else {
                err
            }
        })?;
        self.abort_staged(participant, &path);
        Ok(path)
    }

    /// Reads one 512 KiB chunk of `raw_path` (or its `.meta` sidecar) from `project` for a pull.
    ///
    /// The whole-file digest is computed at offset 0 and reused by later chunks while the file's
    /// length and modification time are unchanged, so a pull hashes the file once. A file
    /// rewritten mid-pull reports the digest of the version the pull started on, which the
    /// receiver's final verification then refuses and retries (§ 9.2).
    ///
    /// # Errors
    /// `collab_asset_out_of_root`, `collab_asset_bad_params`, `collab_asset_too_large`, or `collab_io`.
    pub fn pull_chunk(
        &mut self,
        project: &Path,
        raw_path: &str,
        is_meta: bool,
        offset: u64,
    ) -> Result<Value, Refusal> {
        let base_path = normalize_asset_path(raw_path)?;
        let disk_rel = if is_meta {
            format!("{base_path}.meta")
        } else {
            base_path.clone()
        };
        let full_path = resolve_under_project(project, &disk_rel)?;
        let meta = std::fs::metadata(&full_path)
            .map_err(|e| Refusal::new(files::IO, format!("{}: {e}", full_path.display())))?;
        let total_size = meta.len();
        if total_size > MAX_ASSET_BYTES {
            return Err(Refusal::new(
                asset_codes::TOO_LARGE,
                "Asset exceeds the 2 GiB replication cap.",
            ));
        }
        if offset > total_size {
            return Err(Refusal::new(
                asset_codes::BAD_PARAMS,
                "Pull offset exceeds asset file length.",
            ));
        }
        let mut file = File::open(&full_path)
            .map_err(|e| Refusal::new(files::IO, format!("{}: {e}", full_path.display())))?;
        file.seek(SeekFrom::Start(offset))
            .map_err(|e| Refusal::new(files::IO, e.to_string()))?;
        let to_read = (total_size - offset).min(ASSET_CHUNK_BYTES as u64) as usize;
        let mut buf = vec![0u8; to_read];
        file.read_exact(&mut buf)
            .map_err(|e| Refusal::new(files::IO, e.to_string()))?;
        let modified = meta.modified().ok();
        let blake3 = match self.pull_digests.get(&disk_rel) {
            Some(cached) if offset > 0 && cached.size == total_size && cached.modified == modified => {
                cached.blake3.clone()
            }
            _ => {
                let blake3 = hash_file(&full_path)?;
                if self.pull_digests.len() >= PULL_DIGEST_CACHE && !self.pull_digests.contains_key(&disk_rel)
                {
                    self.pull_digests.clear();
                }
                self.pull_digests.insert(
                    disk_rel,
                    PullDigest {
                        size: total_size,
                        modified,
                        blake3: blake3.clone(),
                    },
                );
                blake3
            }
        };
        let next_offset = offset + to_read as u64;
        Ok(json!({
            "path": base_path,
            "is_meta": is_meta,
            "offset": offset,
            "next_offset": next_offset,
            "total_size": total_size,
            "blake3": blake3,
            "manifest_counter": self.manifest.counter(),
            "bytes_b64": base64_encode(&buf),
            "done": next_offset >= total_size,
        }))
    }

    /// Receives one pushed chunk under a claim, stages it outside the asset root, verifies BLAKE3
    /// on completion, and atomically renames it into the primary asset root (§ 9.2).
    ///
    /// Returns `Ok(Some(commit))` when the final chunk verified and published, or `Ok(None)`
    /// while more chunks remain.
    ///
    /// # Errors
    /// Any of [`asset_codes`] or `collab_io`.
    pub fn push_chunk(
        &mut self,
        project: &Path,
        leases: &LeaseTable,
        participant: u64,
        chunk: &PushChunk,
    ) -> Result<Option<AssetCommit>, Refusal> {
        let base_path = normalize_asset_path(&chunk.path)?;
        refuse_sidecar_base(&base_path)?;
        let claim_key = LeaseKey::Path(base_path.clone());
        match leases.holder(&claim_key) {
            Some(holder) if holder == participant => {}
            Some(holder) => {
                return Err(Refusal::new(
                    asset_codes::LOCKED,
                    "Another participant holds a claim on this asset.",
                )
                .with(json!({ "path": base_path, "holder": holder })));
            }
            None => {
                return Err(
                    Refusal::new(asset_codes::NOT_CLAIMED, "Claim the asset before pushing it.")
                        .with(json!({ "path": base_path })),
                );
            }
        }
        if let Some(base) = chunk.base_counter
            && base != self.manifest.counter()
        {
            return Err(Refusal::new(
                asset_codes::STALE,
                "Asset push was built against an older manifest counter; refresh and re-push.",
            )
            .with(json!({ "manifest_counter": self.manifest.counter() })));
        }
        if chunk.total_size > MAX_ASSET_BYTES {
            return Err(Refusal::new(
                asset_codes::TOO_LARGE,
                "Asset exceeds the 2 GiB replication cap.",
            ));
        }
        if !valid_blake3_hex(&chunk.blake3) {
            return Err(Refusal::new(
                asset_codes::BAD_PARAMS,
                "blake3 must be 64 lowercase hex characters.",
            ));
        }
        let decoded = base64_decode(&chunk.bytes_b64)?;
        if decoded.len() > ASSET_CHUNK_BYTES {
            return Err(Refusal::new(
                asset_codes::TOO_LARGE,
                "Single asset chunk exceeds 512 KiB.",
            ));
        }
        let end = chunk
            .offset
            .checked_add(decoded.len() as u64)
            .ok_or_else(|| Refusal::new(asset_codes::BAD_PARAMS, "Chunk offset overflow."))?;
        if end > chunk.total_size {
            return Err(Refusal::new(
                asset_codes::BAD_PARAMS,
                "Chunk extends past declared total_size.",
            ));
        }
        let target_rel = if chunk.is_meta {
            format!("{base_path}.meta")
        } else {
            base_path.clone()
        };
        let target_path = resolve_under_project(project, &target_rel)?;
        if !chunk.is_meta
            && !self.manifest.rows.contains_key(&base_path)
            && self.manifest.rows.len() >= MAX_MANIFEST_ROWS
        {
            return Err(Refusal::new(
                asset_codes::MANIFEST_FULL,
                format!("Asset manifest exceeds {MAX_MANIFEST_ROWS} rows."),
            ));
        }

        let key = (participant, target_rel.clone());
        let others: u64 = self
            .staged
            .iter()
            .filter(|(k, _)| k.0 == participant && **k != key)
            .map(|(_, stage)| stage.written_bytes)
            .sum();
        if others.saturating_add(decoded.len() as u64) > MAX_IN_FLIGHT_BYTES as u64 {
            return Err(Refusal::new(
                asset_codes::TOO_LARGE,
                "This participant's other partial asset pushes already hold 64 MiB; finish or release them first.",
            ));
        }

        let staging_dir = files::collab_dir(project).join("staging");
        std::fs::create_dir_all(&staging_dir)
            .map_err(|e| Refusal::new(files::IO, format!("{}: {e}", staging_dir.display())))?;

        let staging_path = if let Some(existing) = self.staged.get(&key) {
            if existing.total_size != chunk.total_size || existing.expected_blake3 != chunk.blake3 {
                self.abort_key(&key);
                self.create_stage_entry(key.clone(), participant, &base_path, chunk, &staging_dir)
            } else {
                existing.staging_path.clone()
            }
        } else {
            self.create_stage_entry(key.clone(), participant, &base_path, chunk, &staging_dir)
        };

        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .read(true)
            .truncate(false)
            .open(&staging_path)
            .map_err(|e| Refusal::new(files::IO, format!("{}: {e}", staging_path.display())))?;
        file.seek(SeekFrom::Start(chunk.offset))
            .map_err(|e| Refusal::new(files::IO, e.to_string()))?;
        file.write_all(&decoded)
            .map_err(|e| Refusal::new(files::IO, e.to_string()))?;
        file.sync_all()
            .map_err(|e| Refusal::new(files::IO, e.to_string()))?;
        drop(file);

        if let Some(stage) = self.staged.get_mut(&key) {
            stage.written_bytes = stage.written_bytes.max(end);
        }

        if !chunk.done {
            return Ok(None);
        }

        let actual_meta =
            std::fs::metadata(&staging_path).map_err(|e| Refusal::new(files::IO, e.to_string()))?;
        let actual_hash = hash_file(&staging_path)?;
        if actual_meta.len() != chunk.total_size || actual_hash != chunk.blake3 {
            self.abort_key(&key);
            return Err(Refusal::new(
                asset_codes::CORRUPT,
                "Uploaded asset failed BLAKE3 or size verification; staging file discarded.",
            )
            .with(json!({
                "path": target_rel,
                "expected": chunk.blake3,
                "actual": actual_hash,
            })));
        }

        if let Some(parent) = target_path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| Refusal::new(files::IO, format!("{}: {e}", parent.display())))?;
        }
        // Atomic rename into the primary asset root so the live cooker never sees a partial file;
        // a staging area on another device is streamed to a sibling temp and renamed from there.
        if let Err(err) = crate::atomic_write::publish_file(&staging_path, &target_path) {
            self.abort_key(&key);
            return Err(Refusal::new(files::IO, err));
        }
        self.staged.remove(&key);

        let counter = self.manifest.bump_counter();
        if chunk.is_meta {
            if let Some(row) = self.manifest.rows.get_mut(&base_path) {
                row.meta_blake3 = Some(actual_hash.clone());
                row.meta_size = Some(chunk.total_size);
            } else {
                self.manifest.upsert(AssetManifestRow {
                    path: target_rel.clone(),
                    blake3: actual_hash.clone(),
                    size: chunk.total_size,
                    meta_blake3: None,
                    meta_size: None,
                })?;
            }
        } else {
            let (meta_blake3, meta_size) = self
                .manifest
                .rows
                .get(&base_path)
                .map_or((None, None), |r| (r.meta_blake3.clone(), r.meta_size));
            self.manifest.upsert(AssetManifestRow {
                path: base_path,
                blake3: actual_hash.clone(),
                size: chunk.total_size,
                meta_blake3,
                meta_size,
            })?;
        }

        Ok(Some(AssetCommit {
            path: target_rel,
            blake3: actual_hash,
            size: chunk.total_size,
            manifest_counter: counter,
        }))
    }

    fn create_stage_entry(
        &mut self,
        key: (u64, String),
        participant: u64,
        base_path: &str,
        chunk: &PushChunk,
        staging_dir: &Path,
    ) -> PathBuf {
        self.next_temp += 1;
        let staging_path = staging_dir.join(format!(
            "p{participant}_{}_{}.part",
            std::process::id(),
            self.next_temp
        ));
        self.staged.insert(
            key,
            StagedPush {
                participant,
                path: base_path.to_owned(),
                is_meta: chunk.is_meta,
                staging_path: staging_path.clone(),
                total_size: chunk.total_size,
                expected_blake3: chunk.blake3.clone(),
                written_bytes: 0,
            },
        );
        staging_path
    }

    fn abort_staged(&mut self, participant: u64, base_path: &str) {
        let keys: Vec<_> = self
            .staged
            .iter()
            .filter(|((p, _), s)| *p == participant && s.path == base_path)
            .map(|(k, _)| k.clone())
            .collect();
        for key in keys {
            self.abort_key(&key);
        }
    }

    fn abort_key(&mut self, key: &(u64, String)) {
        if let Some(stage) = self.staged.remove(key) {
            let _ = std::fs::remove_file(&stage.staging_path);
        }
    }
}

/// Refuses a base path that names a `.meta` sidecar: the sidecar is written with `is_meta` under
/// its base asset's claim, so claiming or pushing `x.meta` directly would let a second
/// participant write a file another participant's claim on `x` covers.
fn refuse_sidecar_base(path: &str) -> Result<(), Refusal> {
    if path.ends_with(".meta") {
        return Err(Refusal::new(
            asset_codes::BAD_PARAMS,
            "Name the base asset and set is_meta to claim or push its .meta sidecar.",
        )
        .with(json!({ "path": path })));
    }
    Ok(())
}

/// Client-side pull assembler with single retry on hash mismatch (spec 127 § 9.2).
#[derive(Debug)]
pub struct AssetPullAssembler {
    path: String,
    expected_blake3: String,
    total_size: u64,
    buffer: Vec<u8>,
    retries: u8,
}

/// Outcome of feeding a pulled chunk into [`AssetPullAssembler`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PullStep {
    /// More chunks are needed starting at the returned byte offset.
    NeedMore(u64),
    /// Hash mismatched on the first attempt; discard and retry once from offset 0.
    RetryFromStart,
    /// Verified byte-identical against BLAKE3 and atomically written to disk.
    Verified(PathBuf),
}

impl AssetPullAssembler {
    /// Starts assembling a pulled asset.
    #[must_use]
    pub fn new(path: String, expected_blake3: String, total_size: u64) -> Self {
        Self {
            path,
            expected_blake3,
            total_size,
            buffer: Vec::new(),
            retries: 0,
        }
    }

    /// Feeds one chunk at `offset`. On `done`, verifies BLAKE3: the first mismatch discards the
    /// buffer and returns [`PullStep::RetryFromStart`]; a second mismatch returns
    /// `Err(collab_asset_corrupt)`. On match, publishes atomically under `project`.
    ///
    /// # Errors
    /// `collab_asset_corrupt`, `collab_asset_bad_params`, `collab_asset_out_of_root`, or `collab_io`.
    pub fn push(
        &mut self,
        project: &Path,
        offset: u64,
        bytes: &[u8],
        done: bool,
    ) -> Result<PullStep, Refusal> {
        if offset as usize != self.buffer.len() {
            return Err(Refusal::new(
                asset_codes::BAD_PARAMS,
                "Pulled asset chunks arrived out of offset order.",
            ));
        }
        if self.buffer.len() as u64 + bytes.len() as u64 > MAX_ASSET_BYTES {
            return Err(Refusal::new(
                asset_codes::TOO_LARGE,
                "Pulled asset exceeds the 2 GiB limit.",
            ));
        }
        self.buffer.extend_from_slice(bytes);
        if !done {
            return Ok(PullStep::NeedMore(self.buffer.len() as u64));
        }
        let actual = hash_bytes(&self.buffer);
        if self.buffer.len() as u64 != self.total_size || actual != self.expected_blake3 {
            self.buffer.clear();
            if self.retries == 0 {
                self.retries = 1;
                return Ok(PullStep::RetryFromStart);
            }
            return Err(Refusal::new(
                asset_codes::CORRUPT,
                "Pulled asset failed BLAKE3 verification after retry.",
            )
            .with(json!({
                "path": self.path,
                "expected": self.expected_blake3,
                "actual": actual,
            })));
        }
        let target = resolve_under_project(project, &self.path)?;
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| Refusal::new(files::IO, format!("{}: {e}", parent.display())))?;
        }
        crate::atomic_write::write_atomic(&target, &self.buffer).map_err(|e| Refusal::new(files::IO, e))?;
        Ok(PullStep::Verified(target))
    }
}

fn valid_blake3_hex(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Standard RFC 4648 base64 encoder.
#[must_use]
pub fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let (chunks, rem) = input.as_chunks::<3>();
    for &[a, b, c] in chunks {
        let n = (u32::from(a) << 16) | (u32::from(b) << 8) | u32::from(c);
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(TABLE[((n >> 6) & 63) as usize] as char);
        out.push(TABLE[(n & 63) as usize] as char);
    }
    match rem {
        [a] => {
            let n = u32::from(*a) << 16;
            out.push(TABLE[((n >> 18) & 63) as usize] as char);
            out.push(TABLE[((n >> 12) & 63) as usize] as char);
            out.push('=');
            out.push('=');
        }
        [a, b] => {
            let n = (u32::from(*a) << 16) | (u32::from(*b) << 8);
            out.push(TABLE[((n >> 18) & 63) as usize] as char);
            out.push(TABLE[((n >> 12) & 63) as usize] as char);
            out.push(TABLE[((n >> 6) & 63) as usize] as char);
            out.push('=');
        }
        _ => {}
    }
    out
}

/// Standard RFC 4648 base64 decoder.
///
/// # Errors
/// `collab_asset_bad_params` on malformed base64 input.
pub fn base64_decode(input: &str) -> Result<Vec<u8>, Refusal> {
    let bytes = input.as_bytes();
    if !bytes.len().is_multiple_of(4) {
        return Err(Refusal::new(
            asset_codes::BAD_PARAMS,
            "bytes_b64 length must be a multiple of 4.",
        ));
    }
    let val = |b: u8| -> Option<u32> {
        match b {
            b'A'..=b'Z' => Some(u32::from(b - b'A')),
            b'a'..=b'z' => Some(u32::from(b - b'a' + 26)),
            b'0'..=b'9' => Some(u32::from(b - b'0' + 52)),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    let (quads, _) = bytes.as_chunks::<4>();
    for (idx, &[a, b, c, d]) in quads.iter().enumerate() {
        let is_last = idx + 1 == quads.len();
        let (Some(va), Some(vb)) = (val(a), val(b)) else {
            return Err(Refusal::new(asset_codes::BAD_PARAMS, "Invalid base64 character."));
        };
        if c == b'=' && d == b'=' && is_last {
            out.push(((va << 2) | (vb >> 4)) as u8);
        } else if d == b'=' && is_last {
            let Some(vc) = val(c) else {
                return Err(Refusal::new(asset_codes::BAD_PARAMS, "Invalid base64 character."));
            };
            out.push(((va << 2) | (vb >> 4)) as u8);
            out.push((((vb & 0x0F) << 4) | (vc >> 2)) as u8);
        } else {
            let (Some(vc), Some(vd)) = (val(c), val(d)) else {
                return Err(Refusal::new(asset_codes::BAD_PARAMS, "Invalid base64 character."));
            };
            let n = (va << 18) | (vb << 12) | (vc << 6) | vd;
            out.push(((n >> 16) & 0xFF) as u8);
            out.push(((n >> 8) & 0xFF) as u8);
            out.push((n & 0xFF) as u8);
        }
    }
    Ok(out)
}
