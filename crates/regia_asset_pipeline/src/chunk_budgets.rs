// SPDX-License-Identifier: MPL-2.0
//! Per-project chunk size budgets (spec 40 § 11, CT-27, ADR-8699): one policy in `Regia.toml`
//! (`[content.budgets]`) that `regia assets chunks`, the cook, the package and the editor's Content
//! Chunks panel all resolve the same way.
//!
//! - **Policy.** Optional per-project, per-target and per-chunk limits ([`BudgetPolicy`]), merged
//!   with explicit command-line overrides ([`BudgetOverrides`]) by one fixed precedence:
//!   command line, then target + chunk, then chunk, then target, then project
//!   ([`BudgetPolicy::resolve`]). Every limit carries its [`LimitSource`].
//! - **Evidence.** Disk bytes are bound to the current content manifest, build id and target
//!   ([`measure_disk`]): a pak that exists but no longer matches what the current cook would ship
//!   is [`Evidence::Stale`] and fails a strict measurement; a missing pak is [`Evidence::Missing`]
//!   and fails too. Neither is ever read as a silent zero.
//! - **Measures.** [`BudgetMeasure::Disk`] (pak bytes, what a player downloads) and
//!   [`BudgetMeasure::Cooked`] (decompressed cooked bytes). Cooked bytes are a size of data, not a
//!   resident-memory (RSS) or VRAM estimate, and are never labelled as one.
//! - **Contributors.** The per-asset size map of each chunk ([`size_map`]) diffs against an earlier
//!   report ([`contributor_diff`]); unchanged artifacts give an empty diff.

use std::collections::BTreeMap;
use std::io::Read as _;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use regia_asset::content::{
    CONTENT_MANIFEST_FILE, CONTENT_SIGNATURE_FILE, ContentError, ContentManifest, ContentTrust, Delivery,
    MAX_MANIFEST_FILE_BYTES, MAX_SIGNATURE_BYTES, MAX_TRUSTED_KEYS, SignaturePolicy,
    check_manifest_signature,
};
use regia_asset::registry::AssetRegistry;
use serde_json::{Value, json};

use crate::chunks::{AndroidPackLimits, Assignment, ChunkRules, ChunkSummary};

/// Version of the JSON budget report ([`BudgetEvaluation::to_json`]) that `--baseline` reads back.
pub const BUDGET_REPORT_VERSION: u32 = 1;

/// A chunk over its limit, or all chunks over the total.
pub const CODE_OVER: &str = "content_size_budget";
/// No measurement for a chunk (no pak written): never read as zero.
pub const CODE_UNMEASURED: &str = "content_size_unmeasured";
/// A pak exists but does not match the current manifest, build id or target.
pub const CODE_STALE: &str = "content_size_stale";
/// The evidence could not be read (an unreadable manifest or pak).
pub const CODE_UNKNOWN: &str = "content_size_unknown";
/// The sum of the chunks overflowed 64 bits; the total saturated.
pub const CODE_OVERFLOW: &str = "content_size_overflow";
/// The `[content.budgets]` table is malformed.
pub const CODE_POLICY: &str = "content_budget_policy";
/// A `--baseline` report is not comparable (other version, target or measure).
pub const CODE_BASELINE: &str = "content_budget_baseline";
/// The content manifest's detached signature is invalid or signed by an untrusted key.
pub const CODE_SIGNATURE_INVALID: &str = "content_signature_invalid";
/// The project requires signed manifests (`[content] trusted_keys`), and no signature file exists.
pub const CODE_SIGNATURE_MISSING: &str = "content_signature_missing";

/// What a budget measures.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum BudgetMeasure {
    /// Pak bytes on disk (what a player downloads).
    #[default]
    Disk,
    /// Decompressed cooked bytes. Not resident memory (RSS) and not VRAM.
    Cooked,
}

impl BudgetMeasure {
    /// `disk` or `cooked`.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Disk => "disk",
            Self::Cooked => "cooked",
        }
    }

    /// What the bytes are, for reports.
    #[must_use]
    pub fn description(self) -> &'static str {
        match self {
            Self::Disk => "pak bytes on disk (download size)",
            Self::Cooked => "decompressed cooked bytes (a data size, not a resident-memory or VRAM estimate)",
        }
    }

    /// Parses `disk` or `cooked` (`memory` is the old name of `cooked`).
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "disk" => Some(Self::Disk),
            "cooked" | "memory" => Some(Self::Cooked),
            _ => None,
        }
    }
}

/// A malformed `[content.budgets]` table ([`CODE_POLICY`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PolicyError(pub String);

impl std::fmt::Display for PolicyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{CODE_POLICY}: {}", self.0)
    }
}

impl std::error::Error for PolicyError {}

/// Limits of one scope (project or target).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScopeLimits {
    /// Size limit of each chunk.
    pub max_size: Option<u64>,
    /// Size limit of all chunks together.
    pub max_total: Option<u64>,
    /// Size limits of named chunks.
    pub chunks: BTreeMap<String, u64>,
    /// What the limits measure (unset: the outer scope's, then `disk`).
    pub measure: Option<BudgetMeasure>,
}

impl ScopeLimits {
    fn is_empty(&self) -> bool {
        self.max_size.is_none() && self.max_total.is_none() && self.chunks.is_empty()
    }
}

/// The project's `[content.budgets]` policy.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BudgetPolicy {
    /// `[content.budgets]` itself: every target.
    pub project: ScopeLimits,
    /// `[content.budgets.targets.<platform>]`.
    pub targets: BTreeMap<String, ScopeLimits>,
}

/// Explicit command-line overrides: they win over every policy layer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BudgetOverrides {
    /// `--measure`.
    pub measure: Option<BudgetMeasure>,
    /// `--max-size`: every chunk.
    pub max_size: Option<u64>,
    /// `--max-total`.
    pub max_total: Option<u64>,
}

/// Where a resolved limit came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum LimitSource {
    /// A command-line flag.
    Cli,
    /// `[content.budgets.targets.<t>] chunks.<c>`.
    TargetChunk,
    /// `[content.budgets] chunks.<c>`.
    Chunk,
    /// `[content.budgets.targets.<t>] max_size` / `max_total`.
    Target,
    /// `[content.budgets] max_size` / `max_total`.
    Project,
    /// The Android store cap of a fast-follow or on-demand pack (`[content] android_pack_max_size`),
    /// stricter than the budget.
    AndroidPackCap,
    /// No layer sets it (the default measure).
    Default,
}

impl LimitSource {
    /// The report label.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Cli => "cli",
            Self::TargetChunk => "target_chunk",
            Self::Chunk => "chunk",
            Self::Target => "target",
            Self::Project => "project",
            Self::AndroidPackCap => "android_pack_cap",
            Self::Default => "default",
        }
    }
}

/// A limit and its source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limit {
    /// Bytes allowed (inclusive: exactly this many pass).
    pub bytes: u64,
    /// Where it came from.
    pub source: LimitSource,
}

/// The policy resolved for one target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedBudget {
    /// Target platform.
    pub target: String,
    /// What is measured.
    pub measure: BudgetMeasure,
    /// Where the measure came from.
    pub measure_source: LimitSource,
    /// Per-chunk limit, by chunk name (absent: no limit).
    pub chunks: BTreeMap<String, Limit>,
    /// The total limit.
    pub total: Option<Limit>,
}

impl ResolvedBudget {
    /// Whether any limit applies.
    #[must_use]
    pub fn has_limits(&self) -> bool {
        self.total.is_some() || !self.chunks.is_empty()
    }
}

/// Whether `target` may name a `[content.budgets.targets.<target>]` table: exactly a platform tag
/// the cook accepts (`linux`, `windows`, `android`, `macos`, or the host's own OS tag). Any other
/// name could never be resolved, so the policy refuses it (ADR-8699).
#[must_use]
pub fn is_budget_target(target: &str) -> bool {
    crate::cook::COOK_PLATFORMS.contains(&target) || target == crate::host_platform()
}

/// The target names [`is_budget_target`] accepts, for error messages.
fn budget_targets() -> Vec<&'static str> {
    let mut out = crate::cook::COOK_PLATFORMS.to_vec();
    if !out.contains(&crate::host_platform()) {
        out.push(crate::host_platform());
    }
    out
}

fn size_value(value: &toml::Value, key: &str) -> Result<u64, PolicyError> {
    let bytes = match value {
        toml::Value::Integer(n) => u64::try_from(*n).ok(),
        toml::Value::String(s) => crate::cook_cache::parse_size(s).ok(),
        _ => None,
    };
    bytes.ok_or_else(|| {
        PolicyError(format!(
            "{key} must be a size in bytes or with a binary unit (e.g. \"64MiB\"), not {value}"
        ))
    })
}

fn scope(table: &toml::Table, at: &str, targets: bool) -> Result<ScopeLimits, PolicyError> {
    let mut out = ScopeLimits::default();
    for (key, value) in table {
        match key.as_str() {
            "max_size" => out.max_size = Some(size_value(value, &format!("{at} max_size"))?),
            "max_total" => out.max_total = Some(size_value(value, &format!("{at} max_total"))?),
            "measure" => {
                out.measure = Some(value.as_str().and_then(BudgetMeasure::parse).ok_or_else(|| {
                    PolicyError(format!(
                        "{at} measure must be \"disk\" or \"cooked\", not {value}"
                    ))
                })?);
            }
            "chunks" => {
                let chunks = value
                    .as_table()
                    .ok_or_else(|| PolicyError(format!("{at} chunks must be a table of chunk = size")))?;
                for (chunk, size) in chunks {
                    out.chunks
                        .insert(chunk.clone(), size_value(size, &format!("{at} chunks.{chunk}"))?);
                }
            }
            "targets" if targets => {}
            // A misspelled key would silently turn a budget off, so it is an error.
            other => return Err(PolicyError(format!("unknown key {at} {other}"))),
        }
    }
    Ok(out)
}

impl BudgetPolicy {
    /// The policy of a parsed `Regia.toml` root table (empty without `[content.budgets]`).
    ///
    /// # Errors
    /// [`PolicyError`]: a size or measure that does not parse, an unknown key, or a
    /// `targets.<name>` table whose name is not a cook platform ([`is_budget_target`]).
    pub fn from_table(root: &toml::Table) -> Result<Self, PolicyError> {
        let Some(budgets) = root
            .get("content")
            .and_then(toml::Value::as_table)
            .and_then(|c| c.get("budgets"))
        else {
            return Ok(Self::default());
        };
        let budgets = budgets
            .as_table()
            .ok_or_else(|| PolicyError("[content.budgets] must be a table".into()))?;
        let mut policy = Self {
            project: scope(budgets, "[content.budgets]", true)?,
            targets: BTreeMap::new(),
        };
        if let Some(targets) = budgets.get("targets") {
            let targets = targets
                .as_table()
                .ok_or_else(|| PolicyError("[content.budgets] targets must be a table".into()))?;
            for (target, table) in targets {
                let at = format!("[content.budgets.targets.{target}]");
                // A misspelled or miscased target (`andriod`, `Linux`) would never resolve, so the
                // real platform would silently keep the looser project limit (ADR-8699).
                if !is_budget_target(target) {
                    return Err(PolicyError(format!(
                        "{at}: {target:?} is not a cook platform (one of {}), so its limits would never apply",
                        budget_targets().join(", ")
                    )));
                }
                let table = table
                    .as_table()
                    .ok_or_else(|| PolicyError(format!("{at} must be a table")))?;
                policy.targets.insert(target.clone(), scope(table, &at, false)?);
            }
        }
        Ok(policy)
    }

    /// The policy of a whole `Regia.toml` text.
    ///
    /// # Errors
    /// The TOML does not parse, or [`Self::from_table`] fails.
    pub fn from_manifest_toml(text: &str) -> Result<Self, PolicyError> {
        let root: toml::Table = text
            .parse()
            .map_err(|e| PolicyError(format!("Regia.toml: {e}")))?;
        Self::from_table(&root)
    }

    /// Whether the project sets no budget at all.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.project.is_empty() && self.targets.values().all(ScopeLimits::is_empty)
    }

    /// Resolves the limits of `chunks` for `target`. Precedence, first set wins: the command line
    /// (`--max-size` for every chunk, `--max-total`), then `[content.budgets.targets.<t>]
    /// chunks.<c>`, then `[content.budgets] chunks.<c>`, then the target's `max_size` /
    /// `max_total`, then the project's. The measure follows the same order (command line, target,
    /// project, `disk`).
    #[must_use]
    pub fn resolve(&self, target: &str, chunks: &[String], overrides: &BudgetOverrides) -> ResolvedBudget {
        let empty = ScopeLimits::default();
        let t = self.targets.get(target).unwrap_or(&empty);
        let p = &self.project;
        let (measure, measure_source) = if let Some(m) = overrides.measure {
            (m, LimitSource::Cli)
        } else if let Some(m) = t.measure {
            (m, LimitSource::Target)
        } else if let Some(m) = p.measure {
            (m, LimitSource::Project)
        } else {
            (BudgetMeasure::Disk, LimitSource::Default)
        };
        let lim = |bytes: u64, source| Limit { bytes, source };
        let per_chunk = chunks
            .iter()
            .filter_map(|c| {
                let limit = overrides
                    .max_size
                    .map(|b| lim(b, LimitSource::Cli))
                    .or_else(|| t.chunks.get(c).map(|b| lim(*b, LimitSource::TargetChunk)))
                    .or_else(|| p.chunks.get(c).map(|b| lim(*b, LimitSource::Chunk)))
                    .or_else(|| t.max_size.map(|b| lim(b, LimitSource::Target)))
                    .or_else(|| p.max_size.map(|b| lim(b, LimitSource::Project)))?;
                Some((c.clone(), limit))
            })
            .collect();
        let total = overrides
            .max_total
            .map(|b| lim(b, LimitSource::Cli))
            .or_else(|| t.max_total.map(|b| lim(b, LimitSource::Target)))
            .or_else(|| p.max_total.map(|b| lim(b, LimitSource::Project)));
        ResolvedBudget {
            target: target.to_owned(),
            measure,
            measure_source,
            chunks: per_chunk,
            total,
        }
    }

    /// Chunk names the policy limits that `known` does not hold (a renamed or removed chunk keeps
    /// its stale budget otherwise), sorted.
    #[must_use]
    pub fn unknown_chunks(&self, known: &[String]) -> Vec<String> {
        let mut out: Vec<String> = self
            .project
            .chunks
            .keys()
            .chain(self.targets.values().flat_map(|t| t.chunks.keys()))
            .filter(|c| !known.contains(c))
            .cloned()
            .collect();
        out.sort();
        out.dedup();
        out
    }
}

/// Why a pak's bytes are not trusted for the current build.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StaleReason {
    /// The pak directory has no content manifest.
    NoManifest,
    /// The manifest was written for another target.
    Target,
    /// The manifest names another build id than the current cook's.
    BuildId,
    /// The manifest does not list the chunk.
    NotInManifest,
    /// The pak's length is not the manifest's.
    Size,
    /// The pak's BLAKE3 is not the manifest's.
    Hash,
}

impl StaleReason {
    /// The report label.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::NoManifest => "no_manifest",
            Self::Target => "target",
            Self::BuildId => "build_id",
            Self::NotInManifest => "not_in_manifest",
            Self::Size => "size",
            Self::Hash => "hash",
        }
    }
}

/// How far a measurement can be trusted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Evidence {
    /// Pak bytes matching the current manifest, build id, target and cryptographic checks; or
    /// cooked bytes from the current cooked registry.
    Fresh,
    /// No pak: nothing to measure.
    Missing,
    /// A pak exists but does not belong to the current build.
    Stale(StaleReason),
    /// Trusted signing keys are configured with a required policy and `content-manifest.ron.sig`
    /// is missing.
    SignatureMissing(String),
    /// `content-manifest.ron.sig` failed Ed25519 verification against `[content] trusted_keys`
    /// or was malformed.
    SignatureInvalid(String),
    /// The evidence could not be read.
    Unknown(String),
}

impl Evidence {
    /// `fresh`, `missing`, `stale`, `signature_missing`, `signature_invalid` or `unknown`.
    #[must_use]
    pub fn label(&self) -> &'static str {
        match self {
            Self::Fresh => "fresh",
            Self::Missing => "missing",
            Self::Stale(_) => "stale",
            Self::SignatureMissing(_) => "signature_missing",
            Self::SignatureInvalid(_) => "signature_invalid",
            Self::Unknown(_) => "unknown",
        }
    }

    /// The reason code of a non-fresh measurement.
    #[must_use]
    pub fn code(&self) -> Option<&'static str> {
        match self {
            Self::Fresh => None,
            Self::Missing => Some(CODE_UNMEASURED),
            Self::Stale(_) => Some(CODE_STALE),
            Self::SignatureMissing(_) => Some(CODE_SIGNATURE_MISSING),
            Self::SignatureInvalid(_) => Some(CODE_SIGNATURE_INVALID),
            Self::Unknown(_) => Some(CODE_UNKNOWN),
        }
    }

    /// Whether this evidence represents a cryptographic tamper or manifest signature failure.
    #[must_use]
    pub fn is_crypto_failure(&self) -> bool {
        matches!(
            self,
            Self::Stale(StaleReason::Hash | StaleReason::Size)
                | Self::SignatureMissing(_)
                | Self::SignatureInvalid(_)
        )
    }

    fn detail(&self) -> Option<String> {
        match self {
            Self::Stale(r) => Some(r.label().to_owned()),
            Self::SignatureMissing(why) | Self::SignatureInvalid(why) | Self::Unknown(why) => {
                Some(why.clone())
            }
            _ => None,
        }
    }
}

/// Parses `[content] trusted_keys` and `[content] signature_policy` from a `Regia.toml` root table
/// (`None` when no trusted keys are listed).
///
/// # Errors
///
/// [`PolicyError`] when `trusted_keys` is not a list of strings, lists more than
/// [`MAX_TRUSTED_KEYS`], holds a malformed key, or `signature_policy` is invalid.
pub fn trust_from_table(root: &toml::Table) -> Result<Option<ContentTrust>, PolicyError> {
    let Some(content) = root.get("content").and_then(toml::Value::as_table) else {
        return Ok(None);
    };
    let keys: Vec<String> = match content.get("trusted_keys") {
        None => Vec::new(),
        Some(toml::Value::Array(items)) => items
            .iter()
            .map(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| PolicyError("[content] trusted_keys must be a list of strings".into()))
            })
            .collect::<Result<_, _>>()?,
        Some(_) => {
            return Err(PolicyError(
                "[content] trusted_keys must be a list of strings".into(),
            ));
        }
    };
    let policy = match content.get("signature_policy") {
        None => SignaturePolicy::Required,
        Some(toml::Value::String(p)) => SignaturePolicy::from_label(p).ok_or_else(|| {
            PolicyError(format!(
                "[content] signature_policy `{p}` is not `required` or `optional`"
            ))
        })?,
        Some(_) => return Err(PolicyError("[content] signature_policy must be a string".into())),
    };
    if keys.is_empty() {
        return Ok(None);
    }
    if keys.len() > MAX_TRUSTED_KEYS {
        return Err(PolicyError(format!(
            "[content] trusted_keys lists {} keys; at most {MAX_TRUSTED_KEYS} (the current key and the next one)",
            keys.len()
        )));
    }
    ContentTrust::new(policy, keys)
        .map(Some)
        .map_err(|e| PolicyError(format!("[content] trusted_keys: {e}")))
}

/// [`trust_from_table`] over a whole `Regia.toml` text.
///
/// # Errors
///
/// The TOML does not parse, or [`trust_from_table`] fails.
pub fn trust_from_manifest_toml(text: &str) -> Result<Option<ContentTrust>, PolicyError> {
    let root: toml::Table = text
        .parse()
        .map_err(|e| PolicyError(format!("Regia.toml: {e}")))?;
    trust_from_table(&root)
}

/// One chunk's measurement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Measurement {
    /// Chunk name.
    pub chunk: String,
    /// Its delivery.
    pub delivery: Delivery,
    /// Verified bytes (`Some` only when [`Self::evidence`] is [`Evidence::Fresh`]; `None` when
    /// missing, stale, tampered, signature-invalid or unreadable).
    pub bytes: Option<u64>,
    /// How far they can be trusted.
    pub evidence: Evidence,
}

/// The current cook's content hash: the first 12 hex digits of the BLAKE3 of the cooked cache's
/// `asset_manifest.bin`, the last segment of every build id a pack of that cook writes
/// (`<version>-<build>-<hash>`). `None` when no cook finished, and for a file over
/// [`MAX_COOK_MANIFEST_BYTES`], which no cook writes. The file is read in pieces, never whole.
#[must_use]
pub fn cook_hash(cache_dir: &Path) -> Option<String> {
    let file = std::fs::File::open(cache_dir.join("asset_manifest.bin")).ok()?;
    if file.metadata().ok()?.len() > MAX_COOK_MANIFEST_BYTES {
        return None;
    }
    let mut hasher = blake3::Hasher::new();
    // The length can grow after the check: the reader stops one byte past the cap.
    let read = std::io::copy(&mut file.take(MAX_COOK_MANIFEST_BYTES + 1), &mut hasher).ok()?;
    (read <= MAX_COOK_MANIFEST_BYTES).then(|| hasher.finalize().to_hex()[..12].to_owned())
}

/// Largest `asset_manifest.bin` [`cook_hash`] reads: 256 MiB, over a million asset rows.
const MAX_COOK_MANIFEST_BYTES: u64 = 256 << 20;

/// What the disk measurements were bound to.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EvidenceBinding {
    /// The current cook's content hash ([`cook_hash`]; `None` when no cook finished).
    pub cook_hash: Option<String>,
    /// The pak directory manifest's build id.
    pub manifest_build_id: Option<String>,
    /// BLAKE3 of the pak directory's `content-manifest.ron`.
    pub manifest_hash: Option<String>,
}

/// Result of a cancelable budget check ([`check_budget_validated`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BudgetCheckOutcome {
    /// Validation ran to completion (inspect [`BudgetEvaluation::ok`] for pass/fail).
    Completed(Box<BudgetEvaluation>),
    /// Validation stopped early because its cancellation flag was raised.
    Canceled,
}

fn is_canceled(cancel: Option<&AtomicBool>) -> bool {
    cancel.is_some_and(|flag| flag.load(Ordering::Acquire))
}

fn read_capped_bytes(path: &Path, cap: u64) -> Result<Option<Vec<u8>>, String> {
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let meta = file.metadata().map_err(|e| format!("{}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("{}: not a regular file", path.display()));
    }
    if meta.len() > cap {
        return Err(format!(
            "{}: {} bytes exceeds the {cap}-byte limit",
            path.display(),
            meta.len()
        ));
    }
    let mut bytes = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
    let mut limited = file.by_ref().take(cap.saturating_add(1));
    limited
        .read_to_end(&mut bytes)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if (bytes.len() as u64) > cap {
        return Err(format!("{}: exceeds the {cap}-byte limit", path.display()));
    }
    Ok(Some(bytes))
}

fn hash_file_cancelable(path: &Path, cancel: Option<&AtomicBool>) -> Result<Option<String>, std::io::Error> {
    if is_canceled(cancel) {
        return Ok(None);
    }
    let mut file = std::fs::File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        if is_canceled(cancel) {
            return Ok(None);
        }
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    if is_canceled(cancel) {
        return Ok(None);
    }
    Ok(Some(hasher.finalize().to_hex().to_string()))
}

enum LoadedManifest {
    Missing,
    Valid(ContentManifest),
    SignatureMissing(String),
    SignatureInvalid(String),
    Unknown(String),
}

fn load_validated_manifest(pak_dir: &Path, trust: Option<&ContentTrust>) -> (LoadedManifest, Option<String>) {
    let manifest_path = pak_dir.join(CONTENT_MANIFEST_FILE);
    let bytes = match read_capped_bytes(&manifest_path, MAX_MANIFEST_FILE_BYTES) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return (LoadedManifest::Missing, None),
        Err(why) => return (LoadedManifest::Unknown(format!("content manifest: {why}")), None),
    };
    let manifest_hash = Some(blake3::hash(&bytes).to_hex().to_string());
    if let Some(trust) = trust {
        let sig_path = pak_dir.join(CONTENT_SIGNATURE_FILE);
        let sig_bytes = match read_capped_bytes(&sig_path, MAX_SIGNATURE_BYTES as u64) {
            Ok(sig) => sig,
            Err(why) => {
                return (
                    LoadedManifest::SignatureInvalid(format!("{CONTENT_SIGNATURE_FILE}: {why}")),
                    manifest_hash,
                );
            }
        };
        if let Err(err) = check_manifest_signature(Some(trust), &bytes, sig_bytes.as_deref()) {
            let loaded = match err {
                ContentError::SignatureMissing(msg) => LoadedManifest::SignatureMissing(msg),
                ContentError::SignatureInvalid(msg) => LoadedManifest::SignatureInvalid(msg),
                other => LoadedManifest::Unknown(format!("content manifest: {other}")),
            };
            return (loaded, manifest_hash);
        }
    }
    let text = match std::str::from_utf8(&bytes) {
        Ok(text) => text,
        Err(e) => {
            return (
                LoadedManifest::Unknown(format!("content manifest: invalid UTF-8: {e}")),
                manifest_hash,
            );
        }
    };
    match ContentManifest::from_ron_str(text) {
        Ok(manifest) => (LoadedManifest::Valid(manifest), manifest_hash),
        Err(e) => (
            LoadedManifest::Unknown(format!("content manifest: {e}")),
            manifest_hash,
        ),
    }
}

/// Measures every chunk of `summaries` by its pak in `pak_dir`, bound to `target` and the current
/// cook ([`cook_hash`]). Strict: a pak must be listed in the manifest with the same length and
/// BLAKE3, and the manifest must be the current target's, with a build id of the current cook.
/// Non-fresh measurements never publish untrusted byte sizes (`bytes` is `None`). `hash` off skips
/// the BLAKE3 pass (only for a pak just written by the same cook process).
#[must_use]
pub fn measure_disk(
    pak_dir: &Path,
    target: &str,
    cook_hash: Option<&str>,
    summaries: &[ChunkSummary],
    hash: bool,
) -> (Vec<Measurement>, EvidenceBinding) {
    measure_disk_validated(pak_dir, target, cook_hash, summaries, hash, None, None).unwrap_or_default()
}

/// Like [`measure_disk`], with optional Ed25519 manifest signature verification (`trust`) and
/// cooperative cancellation (`cancel`). Returns `None` if canceled before completion so callers
/// never publish partial measurements.
#[must_use]
pub fn measure_disk_validated(
    pak_dir: &Path,
    target: &str,
    cook_hash: Option<&str>,
    summaries: &[ChunkSummary],
    hash: bool,
    trust: Option<&ContentTrust>,
    cancel: Option<&AtomicBool>,
) -> Option<(Vec<Measurement>, EvidenceBinding)> {
    let _span = tracing::info_span!("content_budget_measure", chunks = summaries.len()).entered();
    if is_canceled(cancel) {
        return None;
    }
    let (manifest, manifest_hash) = load_validated_manifest(pak_dir, trust);
    if is_canceled(cancel) {
        return None;
    }
    let binding = EvidenceBinding {
        cook_hash: cook_hash.map(str::to_owned),
        manifest_build_id: match &manifest {
            LoadedManifest::Valid(m) => Some(m.build_id.clone()),
            _ => None,
        },
        manifest_hash,
    };
    let ctx = PakCheckContext {
        manifest: &manifest,
        target,
        cook_hash,
        hash,
        cancel,
    };
    let mut rows = Vec::with_capacity(summaries.len());
    for s in summaries {
        if is_canceled(cancel) {
            return None;
        }
        let pak = pak_dir.join(format!("{}.fpak", s.name));
        let (bytes, evidence) = match &manifest {
            LoadedManifest::SignatureMissing(msg) => (None, Evidence::SignatureMissing(msg.clone())),
            LoadedManifest::SignatureInvalid(msg) => (None, Evidence::SignatureInvalid(msg.clone())),
            _ => match std::fs::metadata(&pak) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (None, Evidence::Missing),
                Err(e) => (None, Evidence::Unknown(format!("{}: {e}", pak.display()))),
                Ok(meta) => {
                    let evidence = pak_evidence_cancelable(&ctx, s, &pak, meta.len())?;
                    // Never publish an untrusted/tampered/stale pak's length.
                    let bytes = matches!(evidence, Evidence::Fresh).then_some(meta.len());
                    (bytes, evidence)
                }
            },
        };
        rows.push(Measurement {
            chunk: s.name.clone(),
            delivery: s.delivery,
            bytes,
            evidence,
        });
    }
    Some((rows, binding))
}

struct PakCheckContext<'a> {
    manifest: &'a LoadedManifest,
    target: &'a str,
    cook_hash: Option<&'a str>,
    hash: bool,
    cancel: Option<&'a AtomicBool>,
}

fn pak_evidence_cancelable(
    ctx: &PakCheckContext<'_>,
    summary: &ChunkSummary,
    pak: &Path,
    len: u64,
) -> Option<Evidence> {
    let manifest = match ctx.manifest {
        LoadedManifest::Unknown(why) => return Some(Evidence::Unknown(why.clone())),
        LoadedManifest::Missing => return Some(Evidence::Stale(StaleReason::NoManifest)),
        LoadedManifest::SignatureMissing(msg) => return Some(Evidence::SignatureMissing(msg.clone())),
        LoadedManifest::SignatureInvalid(msg) => return Some(Evidence::SignatureInvalid(msg.clone())),
        LoadedManifest::Valid(m) => m,
    };
    if manifest.platform != ctx.target {
        return Some(Evidence::Stale(StaleReason::Target));
    }
    // No current cook hash (no finished cook in the cache) binds no pak: a leftover pak can never
    // be the current build's (ADR-8699).
    if ctx
        .cook_hash
        .is_none_or(|h| manifest.build_id.rsplit('-').next() != Some(h))
    {
        return Some(Evidence::Stale(StaleReason::BuildId));
    }
    let Some(entry) = manifest.chunk(&summary.name) else {
        return Some(Evidence::Stale(StaleReason::NotInManifest));
    };
    if entry.size != len {
        return Some(Evidence::Stale(StaleReason::Size));
    }
    if ctx.hash {
        match hash_file_cancelable(pak, ctx.cancel) {
            Ok(None) => return None,
            Ok(Some(h)) if h == entry.hash => {}
            Ok(Some(_)) => return Some(Evidence::Stale(StaleReason::Hash)),
            Err(e) => return Some(Evidence::Unknown(format!("{}: {e}", pak.display()))),
        }
    }
    Some(Evidence::Fresh)
}

/// Measures every chunk by its decompressed cooked bytes (the current cooked registry: always
/// fresh for it).
#[must_use]
pub fn measure_cooked(summaries: &[ChunkSummary]) -> Vec<Measurement> {
    summaries
        .iter()
        .map(|s| Measurement {
            chunk: s.name.clone(),
            delivery: s.delivery,
            bytes: Some(s.memory_bytes),
            evidence: Evidence::Fresh,
        })
        .collect()
}

/// One chunk against its limit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BudgetRow {
    /// The measurement.
    pub measurement: Measurement,
    /// Its limit, if any.
    pub limit: Option<Limit>,
    /// Over the limit (`bytes > limit`; exactly the limit passes).
    pub over: bool,
}

impl BudgetRow {
    /// The row's reason code: the evidence problem, else [`CODE_OVER`], else `None`.
    #[must_use]
    pub fn code(&self) -> Option<&'static str> {
        self.measurement
            .evidence
            .code()
            .or(if self.over { Some(CODE_OVER) } else { None })
    }
}

/// The sum of every chunk.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TotalRow {
    /// Sum, saturated at `u64::MAX`.
    pub bytes: u64,
    /// The sum overflowed 64 bits (or one chunk's own saturated sum did).
    pub overflow: bool,
    /// Every chunk had a measurement (a missing one makes the sum a lower bound).
    pub complete: bool,
    /// The total limit.
    pub limit: Option<Limit>,
    /// Over the total limit (an overflowed sum always is).
    pub over: bool,
}

/// One budget check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BudgetEvaluation {
    /// The resolved policy.
    pub budget: ResolvedBudget,
    /// One row per chunk, in the summaries' (mount) order.
    pub rows: Vec<BudgetRow>,
    /// The total.
    pub total: TotalRow,
    /// What disk measurements were bound to (empty for cooked).
    pub binding: EvidenceBinding,
    /// Chunks the policy names that the build does not have.
    pub unknown_chunks: Vec<String>,
}

/// Checks `measurements` against `budget`. On Android with the disk measure, a fast-follow or
/// on-demand pack's limit is the stricter of its budget and `android` (the store cap, so an
/// existing stricter cap is never loosened by a budget).
#[must_use]
pub fn evaluate(
    budget: ResolvedBudget,
    measurements: Vec<Measurement>,
    android: Option<&AndroidPackLimits>,
    binding: EvidenceBinding,
    unknown_chunks: Vec<String>,
) -> BudgetEvaluation {
    let mut sum = 0u64;
    let mut overflow = false;
    let mut complete = true;
    let rows: Vec<BudgetRow> = measurements
        .into_iter()
        .map(|m| {
            let mut limit = budget.chunks.get(&m.chunk).copied();
            if let Some(caps) = android.filter(|_| budget.measure == BudgetMeasure::Disk)
                && matches!(m.delivery, Delivery::FastFollow | Delivery::OnDemand)
                && limit.is_none_or(|l| caps.max_pack_bytes < l.bytes)
            {
                limit = Some(Limit {
                    bytes: caps.max_pack_bytes,
                    source: LimitSource::AndroidPackCap,
                });
            }
            match m.bytes {
                // A chunk measured at `u64::MAX` is a saturated sum (`summarize_chunks`): it
                // overflowed on its own (ADR-8699).
                Some(u64::MAX) => {
                    sum = u64::MAX;
                    overflow = true;
                }
                Some(b) => match sum.checked_add(b) {
                    Some(s) => sum = s,
                    None => {
                        sum = u64::MAX;
                        overflow = true;
                    }
                },
                None => complete = false,
            }
            let over = matches!((m.bytes, limit), (Some(b), Some(l)) if b > l.bytes);
            BudgetRow {
                measurement: m,
                limit,
                over,
            }
        })
        .collect();
    let limit = budget.total;
    BudgetEvaluation {
        total: TotalRow {
            bytes: sum,
            overflow,
            complete,
            limit,
            over: limit.is_some_and(|l| overflow || sum > l.bytes),
        },
        budget,
        rows,
        binding,
        unknown_chunks,
    }
}

/// What [`check_budget`] reads: the chunk summaries of the current assignment and where its paks
/// and cooked cache are.
#[derive(Clone, Copy, Debug)]
pub struct BudgetInputs<'a> {
    /// Every chunk, in mount order ([`crate::chunks::summarize_chunks`]).
    pub summaries: &'a [ChunkSummary],
    /// The chunk rules (for the Android store caps).
    pub rules: &'a ChunkRules,
    /// Target platform.
    pub target: &'a str,
    /// The target's pak directory (`build/paks/<platform>`).
    pub pak_dir: &'a Path,
    /// The target's cooked cache ([`cook_hash`]).
    pub cache_dir: &'a Path,
}

/// The budget check `regia assets chunks --budget`, the cook and the package run.
///
/// Resolves `policy` with `overrides` for the target, measures every chunk bound to the current
/// cook, applies the Android pack cap on `android`, and evaluates. Disk rows bind length, build
/// id, target and BLAKE3. This path does not verify a detached manifest signature. The editor
/// Content Chunks refresh calls [`check_budget_validated`] and passes `[content] trusted_keys`
/// when they are set.
#[must_use]
pub fn check_budget(
    policy: &BudgetPolicy,
    inputs: &BudgetInputs<'_>,
    overrides: &BudgetOverrides,
    hash: bool,
) -> BudgetEvaluation {
    match check_budget_validated(policy, inputs, overrides, hash, None, None) {
        BudgetCheckOutcome::Completed(eval) => *eval,
        BudgetCheckOutcome::Canceled => unreachable!("uncancelable budget check cannot cancel"),
    }
}

/// Like [`check_budget`], with optional Ed25519 manifest signature validation (`trust`) and
/// cooperative cancellation (`cancel`).
#[must_use]
pub fn check_budget_validated(
    policy: &BudgetPolicy,
    inputs: &BudgetInputs<'_>,
    overrides: &BudgetOverrides,
    hash: bool,
    trust: Option<&ContentTrust>,
    cancel: Option<&AtomicBool>,
) -> BudgetCheckOutcome {
    if is_canceled(cancel) {
        return BudgetCheckOutcome::Canceled;
    }
    let names: Vec<String> = inputs.summaries.iter().map(|s| s.name.clone()).collect();
    let budget = policy.resolve(inputs.target, &names, overrides);
    let cook = cook_hash(inputs.cache_dir);
    let (measurements, binding) = match budget.measure {
        BudgetMeasure::Disk => match measure_disk_validated(
            inputs.pak_dir,
            inputs.target,
            cook.as_deref(),
            inputs.summaries,
            hash,
            trust,
            cancel,
        ) {
            Some(done) => done,
            None => return BudgetCheckOutcome::Canceled,
        },
        BudgetMeasure::Cooked => (
            measure_cooked(inputs.summaries),
            EvidenceBinding {
                cook_hash: cook,
                ..EvidenceBinding::default()
            },
        ),
    };
    let android = (inputs.target == "android").then(|| inputs.rules.android_limits());
    BudgetCheckOutcome::Completed(Box::new(evaluate(
        budget,
        measurements,
        android.as_ref(),
        binding,
        policy.unknown_chunks(&names),
    )))
}

/// One failure of a check, with its reason code.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BudgetProblem {
    /// Reason code.
    pub code: &'static str,
    /// The chunk (`None` for the total).
    pub chunk: Option<String>,
    /// Human-readable message.
    pub message: String,
}

impl BudgetEvaluation {
    /// Whether any chunk failed cryptographic pak-hash or manifest-signature validation.
    #[must_use]
    pub fn has_crypto_failure(&self) -> bool {
        self.rows
            .iter()
            .any(|r| r.measurement.evidence.is_crypto_failure())
    }

    /// Every failure, in row order then the total. Non-fresh evidence fails whether or not the
    /// chunk has a limit: a strict measurement trusts no stale or missing pak.
    #[must_use]
    pub fn problems(&self) -> Vec<BudgetProblem> {
        let label = self.budget.measure.label();
        let mut out = Vec::new();
        for r in &self.rows {
            let m = &r.measurement;
            let message = match &m.evidence {
                Evidence::Missing => format!(
                    "no pak for chunk {} (cook or package first, or measure cooked)",
                    m.chunk
                ),
                Evidence::Stale(reason) => format!(
                    "chunk {} pak does not belong to the current {} build ({}): cook or package again",
                    m.chunk,
                    self.budget.target,
                    reason.label()
                ),
                Evidence::SignatureMissing(why) => format!("chunk {}: {why}", m.chunk),
                Evidence::SignatureInvalid(why) => format!("chunk {}: {why}", m.chunk),
                Evidence::Unknown(why) => format!("chunk {}: {why}", m.chunk),
                Evidence::Fresh => match (r.over, m.bytes, r.limit) {
                    (true, Some(b), Some(l)) => format!(
                        "chunk {} is {b} {label} bytes, {} over its budget of {} ({})",
                        m.chunk,
                        b - l.bytes,
                        l.bytes,
                        l.source.label()
                    ),
                    _ => continue,
                },
            };
            out.push(BudgetProblem {
                code: r.code().unwrap_or(CODE_OVER),
                chunk: Some(m.chunk.clone()),
                message,
            });
        }
        if self.total.overflow {
            out.push(BudgetProblem {
                code: CODE_OVERFLOW,
                chunk: None,
                message: "the sum of the chunks overflowed 64 bits; the total saturated".into(),
            });
        }
        if let (true, false, Some(l)) = (self.total.over, self.total.overflow, self.total.limit) {
            out.push(BudgetProblem {
                code: CODE_OVER,
                chunk: None,
                message: format!(
                    "all chunks are {} {label} bytes, {} over the total budget of {} ({})",
                    self.total.bytes,
                    self.total.bytes - l.bytes,
                    l.bytes,
                    l.source.label()
                ),
            });
        }
        out
    }

    /// Whether the check passes.
    #[must_use]
    pub fn ok(&self) -> bool {
        self.problems().is_empty()
    }

    /// The JSON report (shared by `regia assets chunks --json`, the package's budget error and
    /// `editor.content_chunks_state`).
    #[must_use]
    pub fn to_json(&self) -> Value {
        let limit = |l: Option<Limit>| l.map(|l| json!({ "bytes": l.bytes, "source": l.source.label() }));
        let problems = self.problems();
        json!({
            "report_version": BUDGET_REPORT_VERSION,
            "target": self.budget.target,
            "measure": self.budget.measure.label(),
            "measure_source": self.budget.measure_source.label(),
            "measure_description": self.budget.measure.description(),
            "evidence": {
                "cook_hash": self.binding.cook_hash,
                "manifest_build_id": self.binding.manifest_build_id,
                "manifest_hash": self.binding.manifest_hash,
            },
            "chunks": self.rows.iter().map(|r| json!({
                "name": r.measurement.chunk,
                "delivery": r.measurement.delivery.name(),
                "bytes": r.measurement.bytes,
                "evidence": r.measurement.evidence.label(),
                "evidence_detail": r.measurement.evidence.detail(),
                "limit": limit(r.limit),
                "over": r.over,
                "code": r.code(),
            })).collect::<Vec<_>>(),
            "total": {
                "bytes": self.total.bytes,
                "overflow": self.total.overflow,
                "complete": self.total.complete,
                "limit": limit(self.total.limit),
                "over": self.total.over,
            },
            "over_budget": self.rows.iter().filter(|r| r.over).map(|r| r.measurement.chunk.as_str()).collect::<Vec<_>>(),
            "unknown_chunks": self.unknown_chunks,
            "problems": problems.iter().map(|p| json!({ "code": p.code, "chunk": p.chunk, "message": p.message })).collect::<Vec<_>>(),
            "ok": problems.is_empty(),
        })
    }

    /// The text table.
    #[must_use]
    pub fn to_text(&self) -> String {
        let budget = |l: Option<Limit>| {
            l.map_or_else(
                || "-".to_owned(),
                |l| format!("{} ({})", l.bytes, l.source.label()),
            )
        };
        let bytes = |b: Option<u64>| b.map_or_else(|| "?".to_owned(), |b| b.to_string());
        let mut out = format!(
            "budget for {}: {} [{}]\n{:<24} {:>14} {:>26}  status\n",
            self.budget.target,
            self.budget.measure.description(),
            self.budget.measure.label(),
            "chunk",
            "bytes",
            "budget"
        );
        for r in &self.rows {
            let status = match (&r.measurement.evidence, r.over) {
                (Evidence::Fresh, true) => "OVER".to_owned(),
                (Evidence::Fresh, false) => "ok".to_owned(),
                (e, _) => e.label().to_uppercase(),
            };
            out.push_str(&format!(
                "{:<24} {:>14} {:>26}  {status}\n",
                r.measurement.chunk,
                bytes(r.measurement.bytes),
                budget(r.limit)
            ));
        }
        out.push_str(&format!(
            "{:<24} {:>14} {:>26}  {}\n",
            "(total)",
            if self.total.overflow {
                "overflow".to_owned()
            } else {
                self.total.bytes.to_string()
            },
            budget(self.total.limit),
            if self.total.over { "OVER" } else { "ok" }
        ));
        for c in &self.unknown_chunks {
            out.push_str(&format!(
                "warning: [content.budgets] names chunk {c}, which this build does not have\n"
            ));
        }
        for p in self.problems() {
            out.push_str(&format!("error: {}: {}\n", p.code, p.message));
        }
        out.trim_end().to_owned()
    }
}

/// Each chunk's assets and their cooked bytes (the size map of the Content Chunks panel), by chunk
/// then `assets/...` path: every member the chunk's pak stores, duplicates included, each at its
/// [`crate::chunks::cooked_bytes`], as [`crate::chunks::summarize_chunks`] counts them.
#[must_use]
pub fn size_map(
    registry: &AssetRegistry,
    assignment: &Assignment,
    cache_dir: &Path,
) -> BTreeMap<String, BTreeMap<String, u64>> {
    assignment
        .chunk_names()
        .into_iter()
        .map(|chunk| {
            let assets = assignment
                .members(&chunk)
                .iter()
                .filter_map(|id| registry.by_id(*id))
                .map(|e| (e.path.clone(), crate::chunks::cooked_bytes(e, cache_dir)))
                .collect();
            (chunk, assets)
        })
        .collect()
}

/// One asset whose cooked bytes changed between two size maps.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContributorDelta {
    /// Chunk.
    pub chunk: String,
    /// `assets/...` path.
    pub path: String,
    /// Bytes before (0: added).
    pub before: u64,
    /// Bytes after (0: removed).
    pub after: u64,
}

impl ContributorDelta {
    /// `after - before`, saturating at the `i128` range of two `u64`s (never overflows).
    #[must_use]
    pub fn delta(&self) -> i128 {
        i128::from(self.after) - i128::from(self.before)
    }
}

/// The assets whose bytes changed, were added or were removed, largest change first (ties by chunk
/// then path). Two equal maps give an empty diff.
#[must_use]
pub fn contributor_diff(
    before: &BTreeMap<String, BTreeMap<String, u64>>,
    after: &BTreeMap<String, BTreeMap<String, u64>>,
) -> Vec<ContributorDelta> {
    let empty = BTreeMap::new();
    let mut chunks: Vec<&String> = before.keys().chain(after.keys()).collect();
    chunks.sort();
    chunks.dedup();
    let mut out = Vec::new();
    for chunk in chunks {
        let b = before.get(chunk).unwrap_or(&empty);
        let a = after.get(chunk).unwrap_or(&empty);
        let mut paths: Vec<&String> = b.keys().chain(a.keys()).collect();
        paths.sort();
        paths.dedup();
        for path in paths {
            let (before, after) = (
                b.get(path).copied().unwrap_or(0),
                a.get(path).copied().unwrap_or(0),
            );
            if before != after || b.contains_key(path) != a.contains_key(path) {
                out.push(ContributorDelta {
                    chunk: chunk.clone(),
                    path: path.clone(),
                    before,
                    after,
                });
            }
        }
    }
    out.sort_by(|x, y| {
        y.delta()
            .abs()
            .cmp(&x.delta().abs())
            .then_with(|| x.chunk.cmp(&y.chunk))
            .then_with(|| x.path.cmp(&y.path))
    });
    out
}

/// Reads the size map of an earlier `--json` report (`size_map`), checking that it is comparable:
/// the same report version, target and measure.
///
/// # Errors
/// [`CODE_BASELINE`]: another version, target or measure, or no `size_map`.
pub fn baseline_size_map(
    report: &Value,
    target: &str,
    measure: BudgetMeasure,
) -> Result<BTreeMap<String, BTreeMap<String, u64>>, String> {
    let budget = report.get("budget").unwrap_or(report);
    let version = budget.get("report_version").and_then(Value::as_u64);
    if version != Some(u64::from(BUDGET_REPORT_VERSION)) {
        return Err(format!(
            "{CODE_BASELINE}: the baseline is report version {version:?}, this build writes {BUDGET_REPORT_VERSION}"
        ));
    }
    let (t, m) = (
        budget.get("target").and_then(Value::as_str),
        budget.get("measure").and_then(Value::as_str),
    );
    if t != Some(target) || m != Some(measure.label()) {
        return Err(format!(
            "{CODE_BASELINE}: the baseline is {} / {}, this check is {target} / {}: not comparable",
            t.unwrap_or("?"),
            m.unwrap_or("?"),
            measure.label()
        ));
    }
    let map = report
        .get("size_map")
        .and_then(Value::as_object)
        .ok_or_else(|| format!("{CODE_BASELINE}: the baseline has no size_map (write it with --json)"))?;
    let mut out = BTreeMap::new();
    for (chunk, assets) in map {
        let assets = assets
            .as_object()
            .ok_or_else(|| format!("{CODE_BASELINE}: size_map.{chunk} is not an object"))?;
        let mut sizes = BTreeMap::new();
        for (path, bytes) in assets {
            let bytes = bytes
                .as_u64()
                .ok_or_else(|| format!("{CODE_BASELINE}: size_map.{chunk}.{path} is not a byte count"))?;
            sizes.insert(path.clone(), bytes);
        }
        out.insert(chunk.clone(), sizes);
    }
    Ok(out)
}

/// The JSON of a contributor diff (`limit` largest changes listed; counts and sums cover all).
#[must_use]
pub fn diff_json(diff: &[ContributorDelta], limit: usize) -> Value {
    let (mut grown, mut shrunk) = (0u64, 0u64);
    for d in diff {
        grown = grown.saturating_add(d.after.saturating_sub(d.before));
        shrunk = shrunk.saturating_add(d.before.saturating_sub(d.after));
    }
    json!({
        "changed": diff.len(),
        "grown_bytes": grown,
        "shrunk_bytes": shrunk,
        "contributors": diff.iter().take(limit).map(|d| json!({
            "chunk": d.chunk,
            "path": d.path,
            "before": d.before,
            "after": d.after,
            "delta": d.delta().to_string(),
        })).collect::<Vec<_>>(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn summary(name: &str, delivery: Delivery, cooked: u64) -> ChunkSummary {
        ChunkSummary {
            name: name.into(),
            delivery,
            memory_bytes: cooked,
            ..ChunkSummary::default()
        }
    }

    /// The hash of a manifest is the same however it is read, and a file no cook writes (over the
    /// cap) is no cook.
    #[test]
    fn cook_hash_is_bounded_and_keeps_its_value() {
        let dir = regia_test_utils::TempDir::new("cook-hash-cap");
        assert_eq!(cook_hash(&dir), None, "no manifest");
        let path = dir.join("asset_manifest.bin");
        let bytes: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&path, &bytes).expect("manifest");
        let want = blake3::hash(&bytes).to_hex()[..12].to_owned();
        assert_eq!(cook_hash(&dir), Some(want));
        std::fs::File::create(&path)
            .and_then(|file| file.set_len((256 << 20) + 1))
            .expect("sparse file");
        assert_eq!(cook_hash(&dir), None, "over the cap");
    }

    #[test]
    fn policy_parses_and_rejects_typos() {
        let p = BudgetPolicy::from_manifest_toml(
            "[content.budgets]\nmax_size = \"2MiB\"\nmax_total = 100\nchunks = { arena = 10 }\n\
             [content.budgets.targets.android]\nmeasure = \"cooked\"\nmax_size = \"1K\"\n",
        )
        .unwrap_or_default();
        assert_eq!(p.project.max_size, Some(2 << 20));
        assert_eq!(p.project.chunks.get("arena"), Some(&10));
        assert_eq!(p.targets["android"].measure, Some(BudgetMeasure::Cooked));
        let typo = BudgetPolicy::from_manifest_toml("[content.budgets]\nmax_sizes = 1\n");
        assert!(typo.is_err_and(|e| e.to_string().starts_with(CODE_POLICY)));
        assert!(BudgetPolicy::from_manifest_toml("[project]\nname = \"x\"\n").is_ok_and(|p| p.is_empty()));
    }

    #[test]
    fn exact_limit_passes_and_one_byte_over_fails() {
        let p = BudgetPolicy::from_manifest_toml("[content.budgets]\nmeasure = \"cooked\"\nmax_size = 100\n")
            .unwrap_or_default();
        let names = vec!["base".to_owned()];
        let check = |bytes| {
            let b = p.resolve("linux", &names, &BudgetOverrides::default());
            evaluate(
                b,
                measure_cooked(&[summary("base", Delivery::Install, bytes)]),
                None,
                EvidenceBinding::default(),
                Vec::new(),
            )
        };
        assert!(check(100).ok());
        let over = check(101);
        assert!(!over.ok());
        assert_eq!(over.problems()[0].code, CODE_OVER);
    }

    #[test]
    fn android_cap_stays_when_stricter() {
        let p = BudgetPolicy::from_manifest_toml("[content.budgets]\nmax_size = 1000\n").unwrap_or_default();
        let names = vec!["base".to_owned(), "dlc".to_owned()];
        let b = p.resolve("android", &names, &BudgetOverrides::default());
        let caps = AndroidPackLimits {
            max_packs: 50,
            max_pack_bytes: 500,
            max_total_bytes: u64::MAX,
        };
        let m = vec![
            Measurement {
                chunk: "base".into(),
                delivery: Delivery::Install,
                bytes: Some(900),
                evidence: Evidence::Fresh,
            },
            Measurement {
                chunk: "dlc".into(),
                delivery: Delivery::OnDemand,
                bytes: Some(600),
                evidence: Evidence::Fresh,
            },
        ];
        let e = evaluate(b, m, Some(&caps), EvidenceBinding::default(), Vec::new());
        assert!(!e.rows[0].over);
        assert_eq!(
            e.rows[1].limit.map(|l| l.source),
            Some(LimitSource::AndroidPackCap)
        );
        assert!(e.rows[1].over);
    }

    #[test]
    fn diff_orders_by_change_and_is_empty_when_equal() {
        let mut a: BTreeMap<String, BTreeMap<String, u64>> = BTreeMap::new();
        a.entry("base".into()).or_default().insert("assets/a".into(), 10);
        a.entry("base".into()).or_default().insert("assets/b".into(), 5);
        assert!(contributor_diff(&a, &a).is_empty());
        let mut b = a.clone();
        b.entry("base".into()).or_default().insert("assets/a".into(), 11);
        b.entry("base".into()).or_default().remove("assets/b");
        b.entry("dlc".into()).or_default().insert("assets/c".into(), 0);
        let d = contributor_diff(&a, &b);
        assert_eq!(d.len(), 3);
        assert_eq!(d[0].path, "assets/b");
        assert_eq!(d[0].delta(), -5);
        // A zero-byte asset that appears is still a change.
        assert!(d.iter().any(|x| x.path == "assets/c"));
    }

    /// A size that does not fit in `u64`, and a
    /// byte count `f64` cannot represent, must be `content_budget_policy`. Today `parse_size`
    /// rounds them and the policy accepts the rounded value.
    #[test]
    fn a_size_past_the_u64_range_or_past_the_f64_mantissa_is_refused() {
        let over = BudgetPolicy::from_manifest_toml("[content.budgets]\nmax_total = \"16777216T\"\n");
        assert!(
            over.as_ref()
                .is_err_and(|e| e.to_string().starts_with(CODE_POLICY)),
            "2^64 bytes (16777216T) must be refused, got {over:?}"
        );
        // 2^63 + 1. `f64` rounds it to 2^63, so a limit typed as this many bytes is one short.
        let odd = 9_223_372_036_854_775_809u64;
        let parsed = BudgetPolicy::from_manifest_toml(&format!("[content.budgets]\nmax_total = \"{odd}\"\n"));
        assert_eq!(
            parsed.as_ref().ok().and_then(|p| p.project.max_total),
            Some(odd),
            "the byte count must be exact or refused, got {parsed:?}"
        );
    }

    /// A typo in `[content.budgets.targets.<platform>]` must not disappear: either
    /// the policy is `content_budget_policy`, or the android report names the unused table.
    /// Today the table is stored and the android check applies the project limit with no mention.
    #[test]
    fn a_misspelled_target_is_refused_or_named_in_the_report() {
        let text = "[content.budgets]\nmax_size = 1000\n\
                    [content.budgets.targets.andriod]\nmax_size = 10\n";
        let parsed = BudgetPolicy::from_manifest_toml(text);
        let visible = match &parsed {
            Err(e) => e.to_string().contains("andriod"),
            Ok(policy) => {
                let names = vec!["base".to_owned()];
                let budget = policy.resolve("android", &names, &BudgetOverrides::default());
                let eval = evaluate(
                    budget,
                    measure_cooked(&[summary("base", Delivery::Install, 50)]),
                    None,
                    EvidenceBinding::default(),
                    policy.unknown_chunks(&names),
                );
                format!("{} {}", eval.to_text(), eval.to_json()).contains("andriod")
            }
        };
        assert!(
            visible,
            "target 'andriod' is accepted and omitted from the android report ({parsed:?})"
        );
    }

    /// No current cook hash must not count a leftover pak as fresh.
    #[test]
    fn a_pak_with_no_current_cook_hash_is_not_fresh() {
        let dir = regia_test_utils::unique_temp_dir("budget-no-cook-hash");
        std::fs::create_dir_all(&dir).expect("mkdir");
        let bytes = b"pak-bytes";
        std::fs::write(dir.join("base.fpak"), bytes).expect("pak");
        let mut manifest = regia_asset::content::ContentManifest::new("1.0.0-1-deadbeef0000", "linux");
        manifest.chunks.push(regia_asset::content::ChunkEntry {
            name: "base".into(),
            file: "base.fpak".into(),
            size: u64::try_from(bytes.len()).expect("pak len"),
            hash: "ignored-when-hash-is-off".into(),
            delivery: Delivery::Install,
            requires: Vec::new(),
            overrides: false,
            mount_order: 0,
            assets: 0,
            blocks: Vec::new(),
        });
        manifest.write_to_dir(&dir).expect("manifest");
        let (rows, binding) = measure_disk(
            &dir,
            "linux",
            None,
            &[summary("base", Delivery::Install, 0)],
            false,
        );
        assert!(binding.cook_hash.is_none());
        assert_eq!(
            rows[0].evidence,
            Evidence::Stale(StaleReason::BuildId),
            "a pak cannot be the current cook's when no cook hash exists"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn entry(n: u128, path: &str, deps: &[u128], size: u64) -> regia_asset::registry::RegistryEntry {
        use regia_asset::AssetId;
        use regia_core::id::Guid;
        regia_asset::registry::RegistryEntry {
            id: AssetId(Guid::from_u128(n)),
            path: format!("assets/{path}"),
            type_path: "regia_asset::CookedData".into(),
            dependencies: deps
                .iter()
                .copied()
                .map(|d| AssetId(Guid::from_u128(d)))
                .collect(),
            tags: Default::default(),
            size,
        }
    }

    /// Cooked bytes are the files the pack writes. A registry `size` that disagrees
    /// with the cooked file must not win, or a cooked budget passes while the pak holds more.
    #[test]
    fn cooked_bytes_follow_the_file_the_pack_writes() {
        let root = regia_test_utils::unique_temp_dir("budget-file-bytes");
        let cache = root.join("cache");
        std::fs::create_dir_all(&cache).expect("mkdir");
        let asset = entry(1, "a.bin", &[], 100);
        let file = cache.join(regia_asset::cooked_file_name(asset.id));
        std::fs::write(&file, vec![7u8; 200]).expect("cooked file");
        let registry = regia_asset::registry::AssetRegistry::from_entries([asset]);
        let rules = crate::chunks::ChunkRules::default();
        let assignment = crate::chunks::assign(&registry, &rules, &[]).expect("assign");
        let summaries = crate::chunks::summarize_chunks(&registry, &assignment, &rules, &cache, &root)
            .expect("summarize");
        let cooked: u64 = summaries.iter().map(|s| s.memory_bytes).sum();
        assert_eq!(
            cooked, 200,
            "the pack writes the 200-byte file; the registry still says 100"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Two cooked sizes that do not fit in `u64` must saturate and report
    /// `content_size_overflow`. `summarize_chunks` adds with `+=`, which panics in debug and
    /// wraps in release, so the overflow flag never sees the true sum.
    #[test]
    fn a_chunk_sum_past_u64_max_overflows_instead_of_panicking() {
        let big = u64::MAX / 2 + 1;
        let registry = regia_asset::registry::AssetRegistry::from_entries([
            entry(1, "a.bin", &[], big),
            entry(2, "b.bin", &[], big),
        ]);
        let rules = crate::chunks::ChunkRules::default();
        let assignment = crate::chunks::assign(&registry, &rules, &[]).expect("assign");
        let cache = regia_test_utils::unique_temp_dir("budget-sum-overflow");
        let summarized = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            crate::chunks::summarize_chunks(&registry, &assignment, &rules, &cache, &cache)
        }));
        let summaries = summarized
            .expect("the cooked sum must not panic the CLI or the editor")
            .expect("summarize");
        let bytes = summaries
            .iter()
            .map(|s| s.memory_bytes)
            .fold(0u64, u64::saturating_add);
        assert_eq!(bytes, u64::MAX, "the per-chunk sum wrapped to a small value");
        let names: Vec<String> = summaries.iter().map(|s| s.name.clone()).collect();
        let policy = BudgetPolicy {
            project: ScopeLimits {
                max_total: Some(u64::MAX),
                ..ScopeLimits::default()
            },
            ..BudgetPolicy::default()
        };
        let eval = evaluate(
            policy.resolve("linux", &names, &BudgetOverrides::default()),
            measure_cooked(&summaries),
            None,
            EvidenceBinding::default(),
            Vec::new(),
        );
        assert!(
            eval.total.overflow,
            "a sum past 2^64 must be content_size_overflow, got {:?}",
            eval.problems()
        );
        let _ = std::fs::remove_dir_all(&cache);
    }

    /// Expected to hold: `shared = "base"` counts a shared dependency once;
    /// `shared = "duplicate"` counts one copy per chunk the cook writes, and not twice in one chunk.
    #[test]
    fn shared_base_counts_once_and_duplicate_counts_each_written_copy() {
        let toml = |shared: &str| {
            format!(
                "[cook.chunk_options]\nshared = \"{shared}\"\n\
                 [cook.chunks.arena]\ninclude = [\"levels/arena/**\"]\n\
                 [cook.chunks.town]\ninclude = [\"levels/town/**\"]\n"
            )
        };
        let registry = regia_asset::registry::AssetRegistry::from_entries([
            entry(1, "levels/arena/a.level.ron", &[3], 10),
            entry(2, "levels/town/b.level.ron", &[3], 10),
            entry(3, "shared/rock.mesh", &[], 1_000),
        ]);
        let cooked = |shared: &str| {
            let rules = crate::chunks::ChunkRules::from_manifest_toml(&toml(shared)).expect("rules");
            let assignment = crate::chunks::assign(&registry, &rules, &[]).expect("assign");
            let cache = regia_test_utils::unique_temp_dir("budget-shared");
            let summaries = crate::chunks::summarize_chunks(&registry, &assignment, &rules, &cache, &cache)
                .expect("summarize");
            let map = size_map(&registry, &assignment, &cache);
            let _ = std::fs::remove_dir_all(&cache);
            (summaries, map)
        };
        let (base, base_map) = cooked("base");
        let bytes = |rows: &[crate::chunks::ChunkSummary], name: &str| {
            rows.iter()
                .find(|s| s.name == name)
                .map(|s| s.memory_bytes)
                .unwrap_or(u64::MAX)
        };
        assert_eq!(bytes(&base, "base"), 1_000, "shared rock lives only in base");
        assert_eq!(
            bytes(&base, "arena"),
            10,
            "arena must not also count the shared rock"
        );
        assert_eq!(bytes(&base, "town"), 10);
        assert_eq!(
            base.iter().map(|s| s.memory_bytes).sum::<u64>(),
            1_020,
            "project total counts the shared rock once"
        );
        assert_eq!(base_map["base"]["assets/shared/rock.mesh"], 1_000);
        assert!(!base_map["arena"].contains_key("assets/shared/rock.mesh"));

        let (dup, dup_map) = cooked("duplicate");
        assert_eq!(
            bytes(&dup, "base"),
            0,
            "a chunk with no assets contributes 0 cooked bytes"
        );
        assert_eq!(bytes(&dup, "arena"), 1_010);
        assert_eq!(bytes(&dup, "town"), 1_010);
        for chunk in ["arena", "town"] {
            assert_eq!(
                dup_map[chunk]["assets/shared/rock.mesh"], 1_000,
                "{chunk} stores one copy; the CLI size map must list it once"
            );
        }
    }

    /// Verifies that a pak failing BLAKE3 tamper validation never publishes its untrusted byte
    /// size in its row or the total.
    #[test]
    fn kib_editor_asset_budget_kif0165_tampered_pak_never_publishes_bytes() {
        let dir = regia_test_utils::unique_temp_dir("kib-budget-tamper");
        std::fs::create_dir_all(&dir).expect("mkdir");
        let base_bytes = b"base-pak-valid-payload";
        let arena_bytes = b"arena-pak-valid-payload";
        let base_path = dir.join("base.fpak");
        let arena_path = dir.join("arena.fpak");
        std::fs::write(&base_path, base_bytes).expect("base pak");
        std::fs::write(&arena_path, arena_bytes).expect("arena pak");
        let cook = "aabbccddeeff";
        let mut manifest = regia_asset::content::ContentManifest::new(format!("1.0.0-1-{cook}"), "linux");
        for (name, file, path, delivery) in [
            ("base", "base.fpak", &base_path, Delivery::Install),
            ("arena", "arena.fpak", &arena_path, Delivery::OnDemand),
        ] {
            manifest.chunks.push(regia_asset::content::ChunkEntry {
                name: name.into(),
                file: file.into(),
                size: std::fs::metadata(path).expect("meta").len(),
                hash: regia_asset::content::hash_file(path).expect("hash"),
                delivery,
                requires: Vec::new(),
                overrides: false,
                mount_order: 0,
                assets: 1,
                blocks: Vec::new(),
            });
        }
        manifest.write_to_dir(&dir).expect("manifest");
        let summaries = vec![
            summary("base", Delivery::Install, 10),
            summary("arena", Delivery::OnDemand, 20),
        ];

        // Valid paks publish fresh sizes.
        let (fresh_rows, _) = measure_disk(&dir, "linux", Some(cook), &summaries, true);
        assert_eq!(fresh_rows[0].evidence, Evidence::Fresh);
        assert_eq!(fresh_rows[0].bytes, Some(base_bytes.len() as u64));
        assert_eq!(fresh_rows[1].evidence, Evidence::Fresh);
        assert_eq!(fresh_rows[1].bytes, Some(arena_bytes.len() as u64));

        // Flip one byte in arena.fpak while keeping the exact same file length.
        let mut tampered = arena_bytes.to_vec();
        tampered[0] ^= 0xff;
        std::fs::write(&arena_path, &tampered).expect("tamper");

        let (rows, binding) = measure_disk(&dir, "linux", Some(cook), &summaries, true);
        assert_eq!(rows[0].evidence, Evidence::Fresh);
        assert_eq!(rows[1].evidence, Evidence::Stale(StaleReason::Hash));
        assert_eq!(
            rows[1].bytes, None,
            "a tampered pak must never publish its byte count"
        );
        let policy =
            BudgetPolicy::from_manifest_toml("[content.budgets]\nmax_size = \"1GiB\"\n").expect("policy");
        let names = vec!["base".to_owned(), "arena".to_owned()];
        let eval = evaluate(
            policy.resolve("linux", &names, &BudgetOverrides::default()),
            rows,
            None,
            binding,
            Vec::new(),
        );
        assert!(!eval.ok());
        assert!(!eval.total.complete);
        assert_eq!(
            eval.total.bytes,
            base_bytes.len() as u64,
            "total must exclude bytes of the tampered pak"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// KIF-0165 acceptance test: Ed25519 manifest signature validation, refusal without publishing
    /// sizes on missing/invalid/untrusted signatures, and cooperative cancellation.
    #[cfg(feature = "content_signing")]
    #[test]
    fn kib_editor_asset_budget_kif0165_manifest_signature_validation_and_cancellation() {
        let dir = regia_test_utils::unique_temp_dir("kib-budget-sig");
        let cache = dir.join("cache");
        let paks = dir.join("paks");
        std::fs::create_dir_all(&cache).expect("mkdir cache");
        std::fs::create_dir_all(&paks).expect("mkdir paks");
        std::fs::write(cache.join("asset_manifest.bin"), b"cooked-v1").expect("manifest bin");
        let cook = cook_hash(&cache).expect("cook hash");

        let base_bytes = b"signed-base-pak";
        let arena_bytes = b"signed-arena-pak";
        let base_path = paks.join("base.fpak");
        let arena_path = paks.join("arena.fpak");
        std::fs::write(&base_path, base_bytes).expect("base pak");
        std::fs::write(&arena_path, arena_bytes).expect("arena pak");

        let mut manifest = ContentManifest::new(format!("1.0.0-1-{cook}"), "linux");
        for (name, file, path, delivery) in [
            ("base", "base.fpak", &base_path, Delivery::Install),
            ("arena", "arena.fpak", &arena_path, Delivery::OnDemand),
        ] {
            manifest.chunks.push(regia_asset::content::ChunkEntry {
                name: name.into(),
                file: file.into(),
                size: std::fs::metadata(path).expect("meta").len(),
                hash: regia_asset::content::hash_file(path).expect("hash"),
                delivery,
                requires: Vec::new(),
                overrides: false,
                mount_order: 0,
                assets: 1,
                blocks: Vec::new(),
            });
        }
        manifest.write_to_dir(&paks).expect("manifest");
        let manifest_bytes = std::fs::read(paks.join(CONTENT_MANIFEST_FILE)).expect("read manifest");

        let (trusted_key, _) = regia_asset::content::SigningKey::generate().expect("key");
        let (untrusted_key, _) = regia_asset::content::SigningKey::generate().expect("other key");
        let pub_text = trusted_key.public_key();

        let toml_required = format!(
            "[content]\ntrusted_keys = [\"{pub_text}\"]\nsignature_policy = \"required\"\n\n\
             [content.budgets]\nmeasure = \"disk\"\nmax_size = \"1GiB\"\n"
        );
        let policy = BudgetPolicy::from_manifest_toml(&toml_required).expect("policy");
        let trust_required = trust_from_manifest_toml(&toml_required)
            .expect("trust")
            .expect("configured");
        let rules = ChunkRules::default();
        let summaries = vec![
            summary("base", Delivery::Install, 10),
            summary("arena", Delivery::OnDemand, 20),
        ];
        let inputs = BudgetInputs {
            summaries: &summaries,
            rules: &rules,
            target: "linux",
            pak_dir: &paks,
            cache_dir: &cache,
        };

        // 1. Missing signature under required policy: refused, zero sizes published.
        let BudgetCheckOutcome::Completed(missing) = check_budget_validated(
            &policy,
            &inputs,
            &BudgetOverrides::default(),
            true,
            Some(&trust_required),
            None,
        ) else {
            panic!("expected completed outcome");
        };
        assert!(!missing.ok());
        assert!(missing.has_crypto_failure());
        assert_eq!(missing.total.bytes, 0);
        assert!(!missing.total.complete);
        assert!(
            missing
                .rows
                .iter()
                .all(|r| r.code() == Some(CODE_SIGNATURE_MISSING) && r.measurement.bytes.is_none())
        );

        // 2. Valid Ed25519 signature: accepted, verified sizes published.
        let valid_sig = trusted_key
            .sign_manifest(&manifest_bytes)
            .to_ron_string()
            .expect("sig ron");
        let sig_path = paks.join(CONTENT_SIGNATURE_FILE);
        std::fs::write(&sig_path, &valid_sig).expect("write sig");
        let BudgetCheckOutcome::Completed(valid) = check_budget_validated(
            &policy,
            &inputs,
            &BudgetOverrides::default(),
            true,
            Some(&trust_required),
            None,
        ) else {
            panic!("expected completed outcome");
        };
        assert!(valid.ok(), "{:?}", valid.problems());
        assert!(!valid.has_crypto_failure());
        assert!(valid.total.complete);
        assert_eq!(valid.total.bytes, (base_bytes.len() + arena_bytes.len()) as u64);

        // 3. Signature by untrusted key: refused, no sizes published.
        let bad_key_sig = untrusted_key
            .sign_manifest(&manifest_bytes)
            .to_ron_string()
            .expect("sig ron");
        std::fs::write(&sig_path, &bad_key_sig).expect("write bad key sig");
        let BudgetCheckOutcome::Completed(untrusted) = check_budget_validated(
            &policy,
            &inputs,
            &BudgetOverrides::default(),
            true,
            Some(&trust_required),
            None,
        ) else {
            panic!("expected completed outcome");
        };
        assert!(!untrusted.ok());
        assert!(untrusted.has_crypto_failure());
        assert_eq!(untrusted.total.bytes, 0);
        assert!(
            untrusted
                .rows
                .iter()
                .all(|r| r.code() == Some(CODE_SIGNATURE_INVALID) && r.measurement.bytes.is_none())
        );

        // 4. Optional policy: missing signature passes; corrupt signature is still refused.
        let toml_optional =
            format!("[content]\ntrusted_keys = [\"{pub_text}\"]\nsignature_policy = \"optional\"\n");
        let trust_optional = trust_from_manifest_toml(&toml_optional)
            .expect("trust")
            .expect("configured");
        std::fs::write(&sig_path, b"corrupt-signature").expect("corrupt sig");
        let BudgetCheckOutcome::Completed(opt_bad) = check_budget_validated(
            &policy,
            &inputs,
            &BudgetOverrides::default(),
            true,
            Some(&trust_optional),
            None,
        ) else {
            panic!("expected completed outcome");
        };
        assert!(!opt_bad.ok());
        assert_eq!(opt_bad.total.bytes, 0);
        assert!(
            opt_bad
                .rows
                .iter()
                .all(|r| r.code() == Some(CODE_SIGNATURE_INVALID) && r.measurement.bytes.is_none())
        );
        std::fs::remove_file(&sig_path).expect("rm sig");
        let BudgetCheckOutcome::Completed(opt_ok) = check_budget_validated(
            &policy,
            &inputs,
            &BudgetOverrides::default(),
            true,
            Some(&trust_optional),
            None,
        ) else {
            panic!("expected completed outcome");
        };
        assert!(opt_ok.ok(), "{:?}", opt_ok.problems());

        // 5. Cooperative cancellation returns Canceled without producing partial results.
        std::fs::write(&sig_path, &valid_sig).expect("restore sig");
        let cancel = AtomicBool::new(true);
        assert_eq!(
            check_budget_validated(
                &policy,
                &inputs,
                &BudgetOverrides::default(),
                true,
                Some(&trust_required),
                Some(&cancel),
            ),
            BudgetCheckOutcome::Canceled
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
