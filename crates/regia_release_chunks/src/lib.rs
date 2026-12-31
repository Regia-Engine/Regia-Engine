// SPDX-License-Identifier: MPL-2.0
//! Release chunks under a byte cap (`release-chunks` format version 1, ADR-8404).
//!
//! Group names, size caps and directory prefixes are settings.
//!
//! Public algorithms: POSIX ustar (IEEE Std 1003.1 `pax`), SHA-256 and SHA-1 (FIPS 180-4),
//! FNV-1a 64, and zstd frames (RFC 8878) via the `zstd` program. Release signatures use the
//! workspace crates `ring` (Ed25519) and `blake3` (key id). SHA-256 and SHA-1 stay in this crate.
//!
//! `CliBackend` uploads through a hosting CLI run as a child process with arguments from an
//! `upload_cli = 1` config (ADR-8846).
//!
//! Every written chunk is at most [`ChunkSettings::max_chunk_bytes`], and that cap is always
//! below [`TWO_GIB`]. A group that does not fit is split until each piece fits, or refused
//! with `chunk_over_cap` when one file cannot be split. Nothing over the cap is left behind.

mod codec;
mod cut;
mod diff;
mod evidence;
mod glob;
mod hash;
mod manifest;
mod names;
mod scan;
mod sign;
mod tar;
mod upload;
mod upload_cli;
mod upload_plan;
mod verify;

pub use codec::{ChunkCodec, Identity, ZstdCli};
pub use cut::{
    CutRequest, PackRequest, PlannedGroup, ReleasePlan, VerifyReport, audit_tree, cut_tree, pack_release,
    plan_tree, plan_tree_compressed, verify_tree, write_dir_prints,
};
pub use diff::{
    ChangedChunk, ChunkDiff, ChunkView, DiffOptions, DiffReport, FileDiff, FileEntry, GroupDiff, MovedFile,
    PairDiff, diff_release, directory_group, format_markdown, format_size, format_size_detailed, format_text,
};
pub use evidence::{
    CATALOG_FILE, EVIDENCE_FILE, EvidenceArtifact, EvidenceFixture, EvidenceProblem, EvidenceReport,
    RELEASE_EVIDENCE_FORMAT, RELEASE_EVIDENCE_FORMAT_NAME, RecordedEvidence, ReleaseEvidence,
    SCENARIO_CATALOG_VERSION, Scenario, ScenarioCatalog, ScenarioEvidence, ScenarioResult,
    canonical_evidence_json, check_evidence, evidence_schema_fingerprint, gate_evidence,
    peek_evidence_version, record_evidence,
};
pub use hash::{bucket_index, content_hash, fnv1a64, mesh_id, release_checksum, sha1, sha256, sha256_hex};
pub use manifest::{
    AuditSettings, ChunkLink, ChunkManifest, ChunkRecord, DirPrint, FORMAT_NAME, canonical_example,
    migrate_json, peek_version, read_manifest, schema_fingerprint,
};
pub use scan::{ChunkSettings, GroupRule, GroupRules, load_rules_str, parse_byte_size};
pub use sign::{
    ManifestSignStatus, RELEASE_SIGNATURE_FORMAT, RELEASE_SIGNATURE_FORMAT_NAME, RELEASE_SIGNATURE_SUFFIX,
    SignReport, SignStatusReport, canonical_signature_json, generate_throwaway_signing_key,
    peek_signature_version, sign_release, sign_status, signature_schema_fingerprint,
};
pub use upload::{
    BackendSpec, FakeBackend, FsBackend, RemoteFile, UploadBackend, UploadReceipt, parse_backend,
    parse_fs_backend, upload_with_backend,
};
pub use upload_cli::{
    CliBackend, CliCall, CliDryRun, MIN_SECRET_LEN, UPLOAD_CLI_FORMAT, UploadCliConfig, cli_dry_run,
    parse_listing, redact, resolve_secrets,
};
pub use upload_plan::{
    AttemptCount, GateGroup, GateOutcome, LoadedPlan, PlanGroup, UPLOAD_PLAN_SCHEMA, UploadGroup, UploadPlan,
    UploadPlanOptions, attempts_until_success, expand_patterns, gated_uploads, is_manifest_name,
    load_manifest_assets, load_plan_str, publish_gate_ok, repo_ok, size_mismatch_message, skip_same_size,
    stable_size, tag_ok, upload_plan, upload_plan_with,
};
pub use verify::{CheckedManifest, ReleaseVerifyReport, VerifyOptions, VerifyProblem, verify_release};

/// Format version of `release-chunks` JSON. The first version; a newer file is refused.
pub const FORMAT_VERSION: u32 = 1;

/// Absolute ceiling. A configured cap at or above this is `chunk_cap_invalid`.
pub const TWO_GIB: u64 = 1024u64 * 1024 * 1024 * 2;

/// Default compressed-chunk cap: 1.9 GiB, under [`TWO_GIB`].
pub const DEFAULT_MAX_CHUNK_BYTES: u64 = 1024u64 * 1024 * 1024 * 19 / 10;

/// Default raw-byte target for one release bucket: 1.6 GiB.
pub const DEFAULT_BUCKET_RAW_BYTES: u64 = 1024u64 * 1024 * 1024 * 8 / 5;

/// A failure of planning, packing or verification.
///
/// `code` is lowercase ASCII, digits and `_`, and is part of the agent surface
/// (`book/agents/release-chunks.md`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkError {
    /// Stable error code.
    pub code: &'static str,
    /// What failed, and the path or size when that helps.
    pub message: String,
}

impl ChunkError {
    /// An error with `code`.
    #[must_use]
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// An IO failure on `path` (`io_error`).
    #[must_use]
    pub fn io(path: &std::path::Path, err: &std::io::Error) -> Self {
        Self::new("io_error", format!("{}: {err}", path.display()))
    }
}

impl std::fmt::Display for ChunkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.message, self.code)
    }
}

impl std::error::Error for ChunkError {}

#[cfg(test)]
// A `tests.rs` file for the same reason as `sign_tests`.
#[path = "evidence_tests/tests.rs"]
mod evidence_tests;
#[cfg(test)]
mod release_ops_tests;
#[cfg(test)]
// A `tests.rs` file, so `cargo xtask check-packaging` treats its repo-level fixture reads as test code
// (ADR-1485).
#[path = "sign_tests/tests.rs"]
mod sign_tests;
#[cfg(test)]
mod tests;

/// Writes the listed regular source files to a streaming POSIX tar archive.
///
/// Paths are relative to `root`; symlinks and special files are refused. The caller owns
/// `output` and should publish it by renaming or linking a completed staging file.
/// File permissions retain the execute bit; archive timestamps and ownership are normalized.
///
/// # Errors
///
/// Returns `path_rejected` for an unsafe relative name, or an IO/archive error when a source
/// is not a regular file, cannot be read, or the archive cannot be written.
pub fn write_source_archive(
    root: &std::path::Path,
    paths: &[String],
    output: &std::path::Path,
) -> Result<(), ChunkError> {
    let _span = tracing::info_span!("write_source_archive").entered();
    let mut names = paths.to_vec();
    names.sort();
    names.dedup();
    let mut units = Vec::with_capacity(names.len());
    for rel in names {
        scan::check_rel(&rel)?;
        if rel.contains(':')
            || rel.split('/').any(|part| part.ends_with([' ', '.']))
            || std::path::Path::new(&rel)
                .components()
                .any(|part| !matches!(part, std::path::Component::Normal(_)))
        {
            return Err(ChunkError::new(
                "path_rejected",
                format!("{rel:?} is not a portable relative source path"),
            ));
        }
        let abs = root.join(&rel);
        let mut ancestor = root.to_path_buf();
        for component in std::path::Path::new(&rel).components() {
            ancestor.push(component);
            let meta = std::fs::symlink_metadata(&ancestor).map_err(|err| ChunkError::io(&ancestor, &err))?;
            if meta.file_type().is_symlink() {
                return Err(ChunkError::new(
                    "path_rejected",
                    format!("{} is a symbolic link", ancestor.display()),
                ));
            }
        }
        let metadata = std::fs::symlink_metadata(&abs).map_err(|err| ChunkError::io(&abs, &err))?;
        if !metadata.is_file() {
            return Err(ChunkError::new(
                "path_rejected",
                format!("{} is not a regular source file", abs.display()),
            ));
        }
        if metadata.len() >= tar::SIZE_LIMIT {
            return Err(ChunkError::new(
                "tar_invalid",
                format!(
                    "{} exceeds the tar writer's single-file size limit",
                    abs.display()
                ),
            ));
        }
        units.push(scan::Unit {
            stored: scan::Node {
                rel,
                abs,
                size: metadata.len(),
                mode: scan::file_mode(&metadata, true),
                kind: scan::NodeKind::File,
                link_target: None,
            },
            links: Vec::new(),
        });
    }
    tar::write_units(output, &units)
}

#[cfg(test)]
mod source_archive_tests {
    use super::*;

    #[test]
    fn oversized_source_is_refused_before_output_is_created() {
        let dir = regia_test_utils::unique_temp_dir("source-archive-oversized");
        let source = std::fs::File::create(dir.join("large.bin")).expect("sparse source");
        source.set_len(1u64 << 33).expect("sparse length");
        let output = dir.join("backup.tar");
        let error =
            write_source_archive(&dir, &["large.bin".into()], &output).expect_err("ustar size ceiling");
        assert_eq!(error.code, "tar_invalid");
        assert!(!output.exists(), "validation precedes archive creation");
        drop(source);
        std::fs::remove_dir_all(dir).expect("cleanup");
    }

    #[cfg(unix)]
    #[test]
    fn source_symlink_and_symlink_ancestor_are_refused() {
        let dir = regia_test_utils::unique_temp_dir("source-archive-symlinks");
        std::fs::create_dir(dir.join("data")).expect("source directory");
        std::fs::write(dir.join("data/source.txt"), b"source").expect("source");
        std::os::unix::fs::symlink("data/source.txt", dir.join("link.txt")).expect("file link");
        std::os::unix::fs::symlink("data", dir.join("alias")).expect("directory link");
        for name in ["link.txt", "alias/source.txt"] {
            let output = dir.join("backup.tar");
            let error = write_source_archive(&dir, &[name.into()], &output)
                .expect_err("do not traverse symbolic links");
            assert_eq!(error.code, "path_rejected");
            assert!(!output.exists());
        }
        std::fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn source_archive_preserves_bytes_and_rejects_parent_paths() {
        let dir = regia_test_utils::unique_temp_dir("source-archive");
        std::fs::create_dir_all(dir.join("source/assets")).expect("source");
        std::fs::write(dir.join("source/Regia.toml"), "original manifest").expect("manifest");
        std::fs::write(dir.join("source/assets/data.bin"), [0, 1, 255]).expect("bytes");
        let path = dir.join("sources.tar");
        write_source_archive(
            &dir.join("source"),
            &["assets/data.bin".into(), "Regia.toml".into()],
            &path,
        )
        .expect("archive");
        let members = tar::read_members(&path).expect("valid archive");
        assert_eq!(
            members.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(),
            ["Regia.toml", "assets/data.bin"]
        );
        assert_eq!(
            members[0].file_sha256.as_deref(),
            Some(hash::sha256_hex(b"original manifest").as_str())
        );
        assert_eq!(
            members[1].file_sha256.as_deref(),
            Some(hash::sha256_hex(&[0, 1, 255]).as_str())
        );
        for path in ["../escape", "/absolute", "C:/escape", ".. /escape", "file:stream"] {
            assert!(
                write_source_archive(&dir.join("source"), &[path.into()], &dir.join("bad.tar")).is_err(),
                "{path}"
            );
        }
        assert!(!dir.join("bad.tar").exists());
        std::fs::remove_dir_all(dir).expect("cleanup");
    }
}
