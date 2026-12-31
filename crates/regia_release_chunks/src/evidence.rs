// SPDX-License-Identifier: MPL-2.0
//! Release evidence: which named scenarios were run against the exact files of a release (ADR-16774).
//!
//! A catalog (`release-scenarios.toml`, kept with the project) names the scenarios a release has to pass and
//! pins each scenario's fixtures by SHA-256. The evidence file (`release-evidence.json`, in the release
//! directory) holds one result per scenario with the digests of the files the scenario ran against.
//! [`check_evidence`] compares the two with each other, with the release manifests and `SHA256SUMS`, and with
//! the files on disk. Every digest here is [`release_checksum`], the function the manifest writer uses.
//!
//! The evidence is a record made by whoever ran the scenarios. It is not signed: it binds results to bytes,
//! and the release signature is what binds those bytes to a publisher.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::ChunkError;
use crate::hash::release_checksum;
use crate::manifest::write_atomic;
use crate::scan::check_rel;
use crate::upload_plan::is_manifest_name;

/// Registered name of the evidence format.
pub const RELEASE_EVIDENCE_FORMAT_NAME: &str = "release-evidence";
/// Version of the evidence format. A newer file is refused.
pub const RELEASE_EVIDENCE_FORMAT: u32 = 1;
/// Name of the evidence file in a release directory.
pub const EVIDENCE_FILE: &str = "release-evidence.json";
/// Default name of the scenario catalog.
pub const CATALOG_FILE: &str = "release-scenarios.toml";
/// Version of the scenario catalog (`release_scenarios = 1`).
pub const SCENARIO_CATALOG_VERSION: u32 = 1;

const SUMS_FILE: &str = "SHA256SUMS";
const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;

/// Serde field list of the evidence file for `cargo xtask check-formats`. A field added, renamed or moved
/// changes it.
#[must_use]
pub fn evidence_schema_fingerprint() -> &'static str {
    "format_version,tag,source_commit,scenarios{name,result,fixtures{path,sha256},artifacts{asset,sha256}}"
}

/// Outcome of one scenario.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScenarioResult {
    /// The scenario passed.
    Pass,
    /// The scenario failed. A release with a failed scenario is refused.
    Fail,
}

/// A pinned input of a scenario.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvidenceFixture {
    /// Path relative to the catalog's directory, with `/` separators.
    pub path: String,
    /// Lowercase hex SHA-256 of the file.
    pub sha256: String,
}

/// A release file a scenario ran against.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvidenceArtifact {
    /// File name relative to the release directory.
    pub asset: String,
    /// Lowercase hex SHA-256, equal to the release manifest's.
    pub sha256: String,
}

/// The recorded result of one scenario.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScenarioEvidence {
    /// Scenario name in the catalog.
    pub name: String,
    /// Outcome.
    pub result: ScenarioResult,
    /// Fixtures the scenario used, as pinned when it ran.
    pub fixtures: Vec<EvidenceFixture>,
    /// Release files the scenario ran against.
    pub artifacts: Vec<EvidenceArtifact>,
}

/// `release-evidence.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseEvidence {
    /// [`RELEASE_EVIDENCE_FORMAT`].
    pub format_version: u32,
    /// Release tag the evidence is about. Empty when the release names none.
    pub tag: String,
    /// Source revision the evidence is about. Empty when the release names none.
    pub source_commit: String,
    /// One entry per recorded scenario, sorted by name.
    pub scenarios: Vec<ScenarioEvidence>,
}

impl ReleaseEvidence {
    /// Parses and checks the shape of an evidence file.
    ///
    /// # Errors
    ///
    /// `release_evidence_newer` for a `format_version` above [`RELEASE_EVIDENCE_FORMAT`]; `evidence_invalid`
    /// for anything else that is not this format, including a scenario or file listed twice.
    pub fn from_json(bytes: &[u8]) -> Result<Self, ChunkError> {
        let version = peek_evidence_version(bytes)?;
        if version > RELEASE_EVIDENCE_FORMAT {
            return Err(ChunkError::new(
                "release_evidence_newer",
                format!(
                    "release-evidence format_version {version} is newer than this build \
                     (reads up to {RELEASE_EVIDENCE_FORMAT})"
                ),
            ));
        }
        let evidence: Self = serde_json::from_slice(bytes).map_err(|err| invalid(err.to_string()))?;
        if version == 0 {
            return Err(invalid("format_version 0 does not exist"));
        }
        let mut names = BTreeSet::new();
        for scenario in &evidence.scenarios {
            if !names.insert(scenario.name.as_str()) {
                return Err(invalid(format!("scenario {:?} is listed twice", scenario.name)));
            }
            check_name(&scenario.name).map_err(invalid)?;
            let fixtures = scenario.fixtures.iter().map(|f| (&f.path, &f.sha256));
            check_files(fixtures).map_err(invalid)?;
            let artifacts = scenario.artifacts.iter().map(|a| (&a.asset, &a.sha256));
            check_files(artifacts).map_err(invalid)?;
        }
        Ok(evidence)
    }

    /// Canonical JSON: pretty, struct field order, a final newline.
    ///
    /// # Errors
    ///
    /// `evidence_invalid` when serialization fails.
    pub fn to_json_bytes(&self) -> Result<Vec<u8>, ChunkError> {
        let mut out = serde_json::to_vec_pretty(self).map_err(|err| invalid(err.to_string()))?;
        out.push(b'\n');
        Ok(out)
    }
}

/// `format_version` of an evidence file, read before the typed parse.
///
/// # Errors
///
/// `evidence_invalid` when the bytes are not a JSON object with an unsigned `format_version`.
pub fn peek_evidence_version(bytes: &[u8]) -> Result<u32, ChunkError> {
    #[derive(Deserialize)]
    struct Probe {
        format_version: u32,
    }
    serde_json::from_slice::<Probe>(bytes)
        .map(|probe| probe.format_version)
        .map_err(|err| invalid(format!("not a release evidence file: {err}")))
}

/// Parses an evidence file and writes it back in canonical form.
///
/// # Errors
///
/// The codes of [`ReleaseEvidence::from_json`].
pub fn canonical_evidence_json(bytes: &[u8]) -> Result<Vec<u8>, ChunkError> {
    ReleaseEvidence::from_json(bytes)?.to_json_bytes()
}

/// One scenario of the catalog.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scenario {
    /// Lowercase ASCII letters, digits and `-`.
    pub name: String,
    /// What the scenario does, for the person who runs it.
    #[serde(default)]
    pub description: String,
    /// Pinned inputs.
    #[serde(default, rename = "fixture")]
    pub fixtures: Vec<EvidenceFixture>,
}

/// `release-scenarios.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScenarioCatalog {
    /// [`SCENARIO_CATALOG_VERSION`].
    pub release_scenarios: u32,
    /// Scenarios in file order. Never empty.
    #[serde(default, rename = "scenario")]
    pub scenarios: Vec<Scenario>,
}

impl ScenarioCatalog {
    /// Reads and checks a catalog.
    ///
    /// # Errors
    ///
    /// `evidence_no_catalog` when the file does not exist, `io_error` when it cannot be read, and
    /// `evidence_catalog_invalid` when it is not a catalog, is a newer version, names no scenario, names one
    /// twice, or has a fixture without a safe relative path and a SHA-256.
    pub fn load(path: &Path) -> Result<Self, ChunkError> {
        if !path.is_file() {
            return Err(ChunkError::new(
                "evidence_no_catalog",
                format!("no scenario catalog at {}", path.display()),
            ));
        }
        let bad = |message: String| {
            ChunkError::new(
                "evidence_catalog_invalid",
                format!("{}: {message}", path.display()),
            )
        };
        let text = String::from_utf8(read_bounded(path)?).map_err(|err| bad(err.to_string()))?;
        #[derive(Deserialize)]
        struct Probe {
            release_scenarios: u32,
        }
        let version = toml::from_str::<Probe>(&text)
            .map_err(|err| bad(err.message().to_string()))?
            .release_scenarios;
        if version > SCENARIO_CATALOG_VERSION {
            return Err(bad(format!(
                "release_scenarios = {version} is newer than this build (reads up to {SCENARIO_CATALOG_VERSION})"
            )));
        }
        if version == 0 {
            return Err(bad("release_scenarios = 0 does not exist".to_string()));
        }
        let catalog: Self = toml::from_str(&text).map_err(|err| bad(err.message().to_string()))?;
        if catalog.scenarios.is_empty() {
            return Err(bad("the catalog names no scenario".to_string()));
        }
        let mut names = BTreeSet::new();
        for scenario in &catalog.scenarios {
            check_name(&scenario.name).map_err(bad)?;
            if !names.insert(scenario.name.as_str()) {
                return Err(bad(format!("scenario {:?} is named twice", scenario.name)));
            }
            check_files(scenario.fixtures.iter().map(|f| (&f.path, &f.sha256))).map_err(bad)?;
        }
        Ok(catalog)
    }
}

/// One reason a release may not be published.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvidenceProblem {
    /// Stable code, listed in `book/agents/release-evidence.md`.
    pub code: &'static str,
    /// Scenario the problem is about, or empty.
    pub scenario: String,
    /// What is wrong.
    pub message: String,
}

/// Result of [`check_evidence`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvidenceReport {
    /// Release directory that was checked.
    pub release_dir: String,
    /// Scenario names the catalog asks for, in catalog order.
    pub scenarios: Vec<String>,
    /// Every problem found. Empty means the evidence is complete.
    pub problems: Vec<EvidenceProblem>,
}

impl EvidenceReport {
    /// True when the release has complete, current evidence.
    #[must_use]
    pub fn ok(&self) -> bool {
        self.problems.is_empty()
    }

    /// JSON body shared by the CLI and the `release.evidence` agent method.
    #[must_use]
    pub fn to_value(&self) -> Value {
        json!({
            "ok": self.ok(),
            "release_dir": self.release_dir,
            "scenarios": self.scenarios,
            "problems": self.problems.iter().map(|p| json!({
                "code": p.code,
                "scenario": p.scenario,
                "message": p.message,
            })).collect::<Vec<_>>(),
            "problem_count": self.problems.len(),
        })
    }

    /// Text for a terminal.
    #[must_use]
    pub fn render_human(&self) -> String {
        if self.ok() {
            return format!(
                "release evidence complete: {} scenario(s) passed on the files in {}",
                self.scenarios.len(),
                self.release_dir
            );
        }
        let mut out = format!("release evidence refused: {} problem(s)", self.problems.len());
        for p in &self.problems {
            let scenario = if p.scenario.is_empty() {
                String::new()
            } else {
                format!("{}: ", p.scenario)
            };
            out.push_str(&format!("\n  [{}] {scenario}{}", p.code, p.message));
        }
        out
    }

    fn push(&mut self, code: &'static str, scenario: &str, message: impl Into<String>) {
        self.problems.push(EvidenceProblem {
            code,
            scenario: scenario.to_string(),
            message: message.into(),
        });
    }
}

/// What [`record_evidence`] wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedEvidence {
    /// The evidence file.
    pub file: PathBuf,
    /// Number of release files recorded with the scenario.
    pub artifacts: usize,
    /// Scenarios removed because they were recorded for another tag or commit.
    pub dropped: Vec<String>,
}

/// Records the result of `scenario` for the release in `dir`.
///
/// The scenario's fixtures are hashed again and must match the catalog, and every artifact must match the
/// release listing, so a result can only be recorded for the files it names. An empty `artifacts` means every
/// listed release file. Results recorded for another tag or commit are dropped, not mixed in.
///
/// # Errors
///
/// The codes of [`ScenarioCatalog::load`]; `evidence_scenario_unknown`, `evidence_fixture_mismatch`,
/// `evidence_digest_mismatch`, `evidence_no_listing`, `release_manifests_disagree`, `manifest_invalid`,
/// `path_rejected`, `io_error`; and the codes of [`ReleaseEvidence::from_json`] for an existing file that
/// cannot be read. Nothing is written on an error.
pub fn record_evidence(
    dir: &Path,
    catalog: &Path,
    scenario: &str,
    result: ScenarioResult,
    artifacts: &[String],
) -> Result<RecordedEvidence, ChunkError> {
    let _span = tracing::info_span!("record_release_evidence").entered();
    let loaded = ScenarioCatalog::load(catalog)?;
    let Some(entry) = loaded.scenarios.iter().find(|s| s.name == scenario) else {
        let names: Vec<_> = loaded.scenarios.iter().map(|s| s.name.as_str()).collect();
        return Err(ChunkError::new(
            "evidence_scenario_unknown",
            format!(
                "{scenario:?} is not in the catalog; it names {}",
                names.join(", ")
            ),
        ));
    };
    let base = catalog.parent().unwrap_or(Path::new(""));
    for fixture in &entry.fixtures {
        let digest = release_checksum(&base.join(&fixture.path))?;
        if digest != fixture.sha256 {
            return Err(ChunkError::new(
                "evidence_fixture_mismatch",
                format!(
                    "fixture {} has SHA-256 {digest}, the catalog pins {}",
                    fixture.path, fixture.sha256
                ),
            ));
        }
    }
    let listing = Listing::load(dir)?;
    let names: BTreeSet<&str> = if artifacts.is_empty() {
        listing.required.iter().map(String::as_str).collect()
    } else {
        artifacts.iter().map(String::as_str).collect()
    };
    let mut recorded = Vec::with_capacity(names.len());
    for name in names {
        check_rel(name)?;
        let mismatch = |message| ChunkError::new("evidence_digest_mismatch", message);
        let Some(listed) = listing.digests.get(name) else {
            return Err(mismatch(format!(
                "{name} is not in the release manifest or {SUMS_FILE}"
            )));
        };
        let sha256 = release_checksum(&dir.join(name))?;
        if let Some(listed) = listed
            && *listed != sha256
        {
            return Err(mismatch(format!(
                "{name} has SHA-256 {sha256}, the release lists {listed}"
            )));
        }
        recorded.push(EvidenceArtifact {
            asset: name.to_string(),
            sha256,
        });
    }

    let file = dir.join(EVIDENCE_FILE);
    let mut dropped = Vec::new();
    let mut evidence = ReleaseEvidence {
        format_version: RELEASE_EVIDENCE_FORMAT,
        tag: listing.tag,
        source_commit: listing.source_commit,
        scenarios: Vec::new(),
    };
    if file.exists() {
        let old = ReleaseEvidence::from_json(&read_bounded(&file)?)?;
        if old.tag == evidence.tag && old.source_commit == evidence.source_commit {
            evidence.scenarios = old.scenarios;
        } else {
            dropped = old.scenarios.into_iter().map(|s| s.name).collect();
        }
    }
    evidence.scenarios.retain(|s| s.name != scenario);
    let count = recorded.len();
    evidence.scenarios.push(ScenarioEvidence {
        name: scenario.to_string(),
        result,
        fixtures: entry.fixtures.clone(),
        artifacts: recorded,
    });
    evidence.scenarios.sort_by(|a, b| a.name.cmp(&b.name));
    write_atomic(&file, &evidence.to_json_bytes()?)?;
    Ok(RecordedEvidence {
        file,
        artifacts: count,
        dropped,
    })
}

/// Compares the evidence in `dir` with the catalog, the release listing and the files on disk.
///
/// # Errors
///
/// The codes of [`ScenarioCatalog::load`], and `evidence_no_listing`, `release_manifests_disagree`,
/// `manifest_invalid` or `io_error` when the release itself cannot be read. Missing, stale or mismatched
/// evidence is not an error here: it is a problem in the report.
pub fn check_evidence(dir: &Path, catalog: &Path) -> Result<EvidenceReport, ChunkError> {
    let _span = tracing::info_span!("check_release_evidence").entered();
    let catalog = ScenarioCatalog::load(catalog)?;
    let mut report = EvidenceReport {
        release_dir: dir.display().to_string(),
        scenarios: catalog.scenarios.iter().map(|s| s.name.clone()).collect(),
        problems: Vec::new(),
    };
    let listing = Listing::load(dir)?;
    let file = dir.join(EVIDENCE_FILE);
    if !file.is_file() {
        report.push(
            "evidence_missing",
            "",
            format!("{} does not exist", file.display()),
        );
        return Ok(report);
    }
    let evidence = match read_bounded(&file).and_then(|bytes| ReleaseEvidence::from_json(&bytes)) {
        Ok(evidence) => evidence,
        Err(err) => {
            report.push(err.code, "", err.message);
            return Ok(report);
        }
    };
    if evidence.tag != listing.tag || evidence.source_commit != listing.source_commit {
        report.push(
            "evidence_stale",
            "",
            format!(
                "the evidence is for tag {:?} at commit {:?}, the release is tag {:?} at commit {:?}",
                evidence.tag, evidence.source_commit, listing.tag, listing.source_commit
            ),
        );
        return Ok(report);
    }

    let mut on_disk = BTreeMap::new();
    let mut covered = BTreeSet::new();
    for scenario in &catalog.scenarios {
        let name = scenario.name.as_str();
        let Some(found) = evidence.scenarios.iter().find(|s| s.name == name) else {
            report.push("evidence_scenario_missing", name, "no result is recorded");
            continue;
        };
        if found.result == ScenarioResult::Fail {
            report.push("evidence_failed", name, "the recorded result is a failure");
        }
        if !same_fixtures(&found.fixtures, &scenario.fixtures) {
            report.push(
                "evidence_stale",
                name,
                "the recorded fixtures are not the ones the catalog pins",
            );
        }
        for artifact in &found.artifacts {
            covered.insert(artifact.asset.as_str());
            let asset = artifact.asset.as_str();
            let actual = on_disk
                .entry(asset)
                .or_insert_with(|| release_checksum(&dir.join(asset)));
            if let Some(message) = artifact_problem(artifact, &listing, actual) {
                report.push("evidence_digest_mismatch", name, message);
            }
        }
    }
    for extra in &evidence.scenarios {
        if !catalog.scenarios.iter().any(|s| s.name == extra.name) {
            report.push(
                "evidence_stale",
                &extra.name,
                "the scenario is not in the catalog",
            );
        }
    }
    for asset in &listing.required {
        if !covered.contains(asset.as_str()) {
            report.push(
                "evidence_uncovered",
                "",
                format!("{asset} is in the release and no scenario ran against it"),
            );
        }
    }
    Ok(report)
}

fn artifact_problem(
    artifact: &EvidenceArtifact,
    listing: &Listing,
    actual: &Result<String, ChunkError>,
) -> Option<String> {
    let EvidenceArtifact { asset, sha256 } = artifact;
    match listing.digests.get(asset) {
        None => return Some(format!("{asset} is not in the release manifest or {SUMS_FILE}")),
        Some(Some(listed)) if listed != sha256 => {
            return Some(format!(
                "{asset} was tested as {sha256}, the release lists {listed}"
            ));
        }
        Some(_) => {}
    }
    match actual {
        Ok(actual) if actual == sha256 => None,
        Ok(actual) => Some(format!(
            "{asset} was tested as {sha256}, the file on disk is {actual}"
        )),
        Err(err) => Some(format!("{asset} cannot be hashed: {}", err.message)),
    }
}

/// The publish gate. `Ok(None)` means no catalog is configured and none was required, so nothing was checked;
/// the caller has to say so. `Ok(Some(report))` is a complete check without problems.
///
/// # Errors
///
/// `evidence_no_catalog` when `required` is set, or the release has an evidence file, and no catalog was
/// given; the code of the first problem when the evidence is refused, with every problem in the message; and
/// the errors of [`check_evidence`].
pub fn gate_evidence(
    dir: &Path,
    catalog: Option<&Path>,
    required: bool,
) -> Result<Option<EvidenceReport>, ChunkError> {
    let Some(catalog) = catalog else {
        if required || dir.join(EVIDENCE_FILE).exists() {
            return Err(ChunkError::new(
                "evidence_no_catalog",
                format!(
                    "the evidence of {} cannot be checked without a scenario catalog ({CATALOG_FILE})",
                    dir.display()
                ),
            ));
        }
        return Ok(None);
    };
    let report = check_evidence(dir, catalog)?;
    match report.problems.first() {
        Some(first) => Err(ChunkError::new(first.code, report.render_human())),
        None => Ok(Some(report)),
    }
}

/// What a release says it contains.
#[derive(Default)]
struct Listing {
    tag: String,
    source_commit: String,
    /// Asset to listed digest. `None` when a manifest lists the asset without one.
    digests: BTreeMap<String, Option<String>>,
    /// Assets that some scenario has to cover.
    required: BTreeSet<String>,
}

impl Listing {
    fn load(dir: &Path) -> Result<Self, ChunkError> {
        let mut names = Vec::new();
        for entry in std::fs::read_dir(dir).map_err(|err| ChunkError::io(dir, &err))? {
            let entry = entry.map_err(|err| ChunkError::io(dir, &err))?;
            if let Ok(name) = entry.file_name().into_string() {
                names.push(name);
            }
        }
        names.sort();
        let mut listing = Self::default();
        for name in names
            .iter()
            .filter(|n| n.ends_with(".json") && is_manifest_name(n))
        {
            listing.add_manifest(&dir.join(name))?;
        }
        let sums = dir.join(SUMS_FILE);
        if sums.is_file() {
            listing.add_sums(&sums)?;
        }
        if listing.required.is_empty() {
            return Err(ChunkError::new(
                "evidence_no_listing",
                format!(
                    "{} has no release manifest and no {SUMS_FILE} that lists a file",
                    dir.display()
                ),
            ));
        }
        Ok(listing)
    }

    fn add_manifest(&mut self, path: &Path) -> Result<(), ChunkError> {
        #[derive(Deserialize)]
        struct Manifest {
            #[serde(default)]
            tag: String,
            #[serde(default)]
            source_commit: String,
            chunks: Vec<Chunk>,
        }
        #[derive(Deserialize)]
        struct Chunk {
            asset: String,
            #[serde(default)]
            sha256: String,
        }
        let bad =
            |message: String| ChunkError::new("manifest_invalid", format!("{}: {message}", path.display()));
        let manifest: Manifest =
            serde_json::from_slice(&read_bounded(path)?).map_err(|err| bad(err.to_string()))?;
        for (have, new, what) in [
            (&mut self.tag, manifest.tag, "tag"),
            (&mut self.source_commit, manifest.source_commit, "source commit"),
        ] {
            if have.is_empty() {
                *have = new;
            } else if !new.is_empty() && *have != new {
                return Err(ChunkError::new(
                    "release_manifests_disagree",
                    format!(
                        "{} has {what} {new:?}, another manifest has {have:?}",
                        path.display()
                    ),
                ));
            }
        }
        for chunk in manifest.chunks {
            let digest = (!chunk.sha256.is_empty()).then(|| chunk.sha256.to_ascii_lowercase());
            self.add(path, chunk.asset, digest)?;
        }
        Ok(())
    }

    fn add_sums(&mut self, path: &Path) -> Result<(), ChunkError> {
        let bad =
            |message: String| ChunkError::new("manifest_invalid", format!("{}: {message}", path.display()));
        let text = String::from_utf8(read_bounded(path)?).map_err(|err| bad(err.to_string()))?;
        for line in text.lines().filter(|line| !line.trim().is_empty()) {
            let Some((digest, name)) = line.split_once(char::is_whitespace) else {
                return Err(bad(format!("line {line:?} is not a digest and a name")));
            };
            let digest = digest.to_ascii_lowercase();
            if !is_sha256(&digest) {
                return Err(bad(format!("line {line:?} has no SHA-256 digest")));
            }
            let name = name.trim();
            let name = name.strip_prefix('*').unwrap_or(name);
            let name = name.strip_prefix("./").unwrap_or(name);
            self.add(path, name.to_string(), Some(digest))?;
        }
        Ok(())
    }

    fn add(&mut self, from: &Path, asset: String, digest: Option<String>) -> Result<(), ChunkError> {
        check_rel(&asset)?;
        // Manifests, their sidecars and signatures, and the evidence itself describe the release; no
        // scenario can run against them.
        if !is_manifest_name(&asset) && !asset.ends_with(".sig") && asset != EVIDENCE_FILE {
            self.required.insert(asset.clone());
        }
        let slot = self.digests.entry(asset).or_default();
        if let (Some(have), Some(new)) = (slot.as_ref(), digest.as_ref())
            && have != new
        {
            return Err(ChunkError::new(
                "release_manifests_disagree",
                format!("{} lists {new} for a file listed as {have}", from.display()),
            ));
        }
        if digest.is_some() {
            *slot = digest;
        }
        Ok(())
    }
}

fn same_fixtures(a: &[EvidenceFixture], b: &[EvidenceFixture]) -> bool {
    let map = |list: &[EvidenceFixture]| -> BTreeMap<String, String> {
        list.iter().map(|f| (f.path.clone(), f.sha256.clone())).collect()
    };
    map(a) == map(b)
}

fn check_name(name: &str) -> Result<(), String> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if ok {
        Ok(())
    } else {
        Err(format!(
            "scenario name {name:?} is not 1 to 64 lowercase letters, digits and '-'"
        ))
    }
}

fn check_files<'a>(files: impl Iterator<Item = (&'a String, &'a String)>) -> Result<(), String> {
    let mut seen = BTreeSet::new();
    for (path, sha256) in files {
        check_rel(path).map_err(|err| err.message)?;
        if !is_sha256(sha256) {
            return Err(format!("{path}: sha256 is not 64 lowercase hex digits"));
        }
        if !seen.insert(path) {
            return Err(format!("{path} is listed twice"));
        }
    }
    Ok(())
}

fn is_sha256(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn invalid(message: impl Into<String>) -> ChunkError {
    ChunkError::new("evidence_invalid", message)
}

fn read_bounded(path: &Path) -> Result<Vec<u8>, ChunkError> {
    let len = std::fs::metadata(path)
        .map_err(|err| ChunkError::io(path, &err))?
        .len();
    if len > MAX_FILE_BYTES {
        return Err(ChunkError::new(
            "io_error",
            format!("{} is {len} bytes, more than {MAX_FILE_BYTES}", path.display()),
        ));
    }
    std::fs::read(path).map_err(|err| ChunkError::io(path, &err))
}
