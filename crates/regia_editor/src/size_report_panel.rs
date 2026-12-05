// SPDX-License-Identifier: MPL-2.0
//! Package byte accounting for desktop bundles and Android archives (P-344, ADR-7843).
//!
//! Counts actual package files, never source estimates. Pak payloads use their stored sizes and
//! retain a separate overhead row. A feature review row is static manifest evidence only
//! (ADR-10511): play-session telemetry stays unavailable and is never treated as a result.

use crate::editor_jobs::{WorkerContext, WorkerJob};
use crate::viewport_agent::Handler;
use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::path::{Path, PathBuf};

/// Maximum number of package files or archive entries accepted by one report.
pub const MAX_ENTRIES: usize = 100_000;

/// One physical file or payload within a pak.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SizeEntry {
    /// Package-relative path; pak payload paths use `pak-path::asset-path`.
    pub path: String,
    /// Category compatible with apk-size, with finer desktop asset kinds.
    pub category: String,
    /// Stored bytes; archive and pak overhead is listed separately.
    pub bytes: u64,
}

/// A completed size report; categories sum to `content_bytes`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SizeReport {
    /// Input package or directory.
    pub path: PathBuf,
    /// `installed_contents` for directories, `archive_entries` for APK/AAB/ZIP.
    pub measurement: String,
    /// Actual sum of counted files, or archive size including overhead.
    pub content_bytes: u64,
    /// Total stored bytes per category.
    pub categories: BTreeMap<String, u64>,
    /// Largest physical files, ordered by bytes descending then path.
    pub largest: Vec<SizeEntry>,
    /// Largest individual asset payloads, separate from their containing pak files.
    pub largest_assets: Vec<SizeEntry>,
    /// Caveats and existing apk-size packaging warnings.
    pub warnings: Vec<String>,
}

/// Directory entries one feature-review walk will visit.
pub const MAX_REVIEW_VISITS: usize = 100_000;

/// Rust sources one feature review will read.
///
/// A project with more leaves the walk unfinished and lists no row.
pub const MAX_REVIEW_SOURCES: usize = 4_000;

/// Bytes read from one manifest or source during a feature review.
pub const MAX_REVIEW_FILE_BYTES: u64 = 8 * 1024 * 1024;

/// Project-relative paths listed on one [`FeatureReview`].
///
/// [`FeatureReview::searched_count`] is the full total.
pub const MAX_REVIEW_LISTED_PATHS: usize = 64;

/// One static review row: a manifest enables a module feature and no source names that module.
///
/// `editor.package_size_report` returns these in the field `unused_features` (ADR-10177 keeps
/// that name). The panel and [`FeatureReview::review`] say "review".
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct FeatureReview {
    /// Cargo feature: `steam`, `lua`, `quick`, `logic` or `media`.
    pub feature: String,
    /// Sentence shown in Size Report.
    pub review: String,
    /// Project-relative manifests that enable `feature`, sorted.
    pub manifests: Vec<String>,
    /// Project-relative sources that were read and did not name the module, up to
    /// [`MAX_REVIEW_LISTED_PATHS`], sorted.
    pub searched: Vec<String>,
    /// How many sources were read. May be larger than `searched.len()`.
    pub searched_count: u64,
}

/// The result of [`feature_reviews`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FeatureReviewScan {
    /// Rows to show. Empty when nothing qualifies or the walk did not finish.
    pub rows: Vec<FeatureReview>,
    /// Set when the walk did not finish. `rows` is empty in that case.
    pub note: Option<String>,
}

/// Size Report window and its background work.
#[derive(Resource, Default)]
pub struct SizeReportPanel {
    /// Whether the window is visible.
    pub open: bool,
    /// Latest completed report.
    pub report: Option<SizeReport>,
    job: Option<WorkerJob<Result<SizeReport, String>>>,
    path: Option<PathBuf>,
    project: Option<PathBuf>,
    seen_package: Option<String>,
    seen_launch: Option<u32>,
    error: Option<String>,
    handled_frame: Option<u64>,
    reviews: Vec<FeatureReview>,
    review_note: Option<String>,
    reviews_ready: bool,
}

impl Drop for SizeReportPanel {
    fn drop(&mut self) {
        if let Some(job) = &mut self.job {
            job.cancel();
            job.wait();
        }
    }
}

impl SizeReportPanel {
    /// Waits for the current worker to return, for headless callers and deterministic tests.
    /// Poll the panel's agent method afterwards to publish the result to the world.
    pub fn wait(&mut self) {
        if let Some(job) = &mut self.job {
            job.wait();
        }
    }
}

/// Module features that only gate a re-exported module (ADR-10177, ADR-10511).
struct ReviewGate {
    feature: &'static str,
    /// Byte strings a source must contain, on an identifier boundary, to name the module.
    needles: &'static [&'static str],
}

const REVIEW_GATES: &[ReviewGate] = &[
    ReviewGate {
        feature: "steam",
        needles: &["regia::steam", "regia_steam"],
    },
    ReviewGate {
        feature: "lua",
        needles: &["regia::lua", "regia_script_lua"],
    },
    ReviewGate {
        feature: "quick",
        needles: &["regia::quick", "regia_quick"],
    },
    ReviewGate {
        feature: "logic",
        needles: &["regia::logic_bridge", "regia::logic", "regia_ai"],
    },
    ReviewGate {
        feature: "media",
        needles: &["regia::media", "regia_media"],
    },
];

const REVIEW_INCOMPLETE: &str =
    "Review stopped before every manifest and source file was read, so no feature row is listed.";

const SKIP_REVIEW_DIRS: &[&str] = &["target", "dist", ".git", "build"];

/// Lists module features the project manifest enables when no project source names the module.
///
/// Evidence is the project's `Cargo.toml` files and `Regia.toml` / `Ferrite.toml` profile
/// feature lists, plus `.rs` sources. Symlinks are not followed. An unfinished walk returns
/// no rows and sets [`FeatureReviewScan::note`]. This does not read play-session telemetry
/// and does not change Cargo flags.
#[must_use]
pub fn feature_reviews(root: &Path) -> FeatureReviewScan {
    let meta = match std::fs::symlink_metadata(root) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return FeatureReviewScan::default(),
        Err(_) => {
            return FeatureReviewScan {
                note: Some(REVIEW_INCOMPLETE.to_owned()),
                ..FeatureReviewScan::default()
            };
        }
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return FeatureReviewScan {
            note: Some("Review did not read a project directory.".to_owned()),
            ..FeatureReviewScan::default()
        };
    }
    let mut walk = ReviewWalk::default();
    walk.named.resize(REVIEW_GATES.len(), false);
    walk.visit(root);
    if walk.incomplete {
        return FeatureReviewScan {
            note: Some(REVIEW_INCOMPLETE.to_owned()),
            ..FeatureReviewScan::default()
        };
    }
    let mut rows = Vec::new();
    for (index, gate) in REVIEW_GATES.iter().enumerate() {
        if walk.named[index] {
            continue;
        }
        let mut manifests = Vec::new();
        for (path, text) in &walk.cargo {
            let Ok(doc) = toml::from_str::<toml::Value>(text) else {
                continue;
            };
            if manifest_enables(&doc, gate, &walk.profile_features) {
                manifests.push(path.clone());
            }
        }
        if manifests.is_empty() {
            continue;
        }
        manifests.sort();
        manifests.dedup();
        let review = format!(
            "Review {}: {} enables it and no searched source names the module ({}).",
            gate.feature,
            manifests.join(", "),
            gate.needles.join(", ")
        );
        let searched_count = u64::try_from(walk.searched.len()).unwrap_or(u64::MAX);
        let searched = walk
            .searched
            .iter()
            .take(MAX_REVIEW_LISTED_PATHS)
            .cloned()
            .collect();
        rows.push(FeatureReview {
            feature: gate.feature.to_owned(),
            review,
            manifests,
            searched,
            searched_count,
        });
    }
    FeatureReviewScan { rows, note: None }
}

#[derive(Default)]
struct ReviewWalk {
    incomplete: bool,
    visits: usize,
    cargo: Vec<(String, String)>,
    profile_features: BTreeSet<String>,
    searched: Vec<String>,
    named: Vec<bool>,
}

impl ReviewWalk {
    fn visit(&mut self, root: &Path) {
        let mut stack = vec![root.to_owned()];
        while let Some(dir) = stack.pop() {
            let entries = match std::fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(_) => {
                    self.incomplete = true;
                    return;
                }
            };
            for entry in entries {
                self.visits += 1;
                if self.visits > MAX_REVIEW_VISITS {
                    self.incomplete = true;
                    return;
                }
                let Ok(entry) = entry else {
                    self.incomplete = true;
                    return;
                };
                let Ok(file_type) = entry.file_type() else {
                    self.incomplete = true;
                    return;
                };
                if file_type.is_symlink() {
                    continue;
                }
                if file_type.is_dir() {
                    if entry
                        .file_name()
                        .to_str()
                        .is_some_and(|name| SKIP_REVIEW_DIRS.contains(&name))
                    {
                        continue;
                    }
                    stack.push(entry.path());
                    continue;
                }
                if !file_type.is_file() {
                    continue;
                }
                self.consider_file(root, &entry.path());
                if self.incomplete {
                    return;
                }
            }
        }
        self.searched.sort();
    }

    fn consider_file(&mut self, root: &Path, path: &Path) {
        let name = path.file_name().and_then(|n| n.to_str());
        let is_cargo = name == Some("Cargo.toml");
        let is_profile = name == Some("Regia.toml") || name == Some("Ferrite.toml");
        let is_rust = path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("rs"));
        if !is_cargo && !is_profile && !is_rust {
            return;
        }
        let Ok(meta) = std::fs::symlink_metadata(path) else {
            self.incomplete = true;
            return;
        };
        if meta.file_type().is_symlink() {
            return;
        }
        if meta.len() > MAX_REVIEW_FILE_BYTES {
            self.incomplete = true;
            return;
        }
        let Ok(bytes) = std::fs::read(path) else {
            self.incomplete = true;
            return;
        };
        let rel = relative_path(root, path);
        if rel.is_empty() {
            self.incomplete = true;
            return;
        }
        if is_cargo {
            let Ok(text) = String::from_utf8(bytes) else {
                return;
            };
            self.cargo.push((rel, text));
            return;
        }
        if is_profile {
            let Ok(text) = String::from_utf8(bytes) else {
                self.incomplete = true;
                return;
            };
            if let Ok(doc) = toml::from_str::<toml::Value>(&text) {
                collect_profile_features(&doc, &mut self.profile_features);
            }
            return;
        }
        if self.searched.len() == MAX_REVIEW_SOURCES {
            self.incomplete = true;
            return;
        }
        for (index, gate) in REVIEW_GATES.iter().enumerate() {
            if gate
                .needles
                .iter()
                .any(|needle| contains_needle(&bytes, needle.as_bytes()))
            {
                self.named[index] = true;
            }
        }
        self.searched.push(rel);
    }
}

fn relative_path(root: &Path, path: &Path) -> String {
    path.strip_prefix(root).map_or_else(
        |_| String::new(),
        |suffix| suffix.to_string_lossy().replace('\\', "/"),
    )
}

fn contains_needle(hay: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || hay.len() < needle.len() {
        return false;
    }
    let mut from = 0;
    while hay.len().saturating_sub(from) >= needle.len() {
        let Some(rel) = hay[from..]
            .windows(needle.len())
            .position(|window| window == needle)
        else {
            return false;
        };
        let at = from + rel;
        let before_ok = at == 0 || !is_ident_byte(hay[at - 1]);
        let after = at + needle.len();
        let after_ok = after >= hay.len() || !is_ident_byte(hay[after]);
        if before_ok && after_ok {
            return true;
        }
        from = at + 1;
    }
    false
}

fn is_ident_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn collect_profile_features(doc: &toml::Value, into: &mut BTreeSet<String>) {
    let Some(profiles) = doc.get("profiles").and_then(toml::Value::as_table) else {
        return;
    };
    for profile in profiles.values() {
        for name in string_list(profile.get("features")) {
            into.insert(name);
        }
    }
}

fn manifest_enables(doc: &toml::Value, gate: &ReviewGate, profile_features: &BTreeSet<String>) -> bool {
    let declared = feature_table(doc);
    let mut seeds = declared.get("default").cloned().unwrap_or_default();
    seeds.extend(profile_features.iter().cloned());
    let enabled = expand_features(&declared, seeds);
    if engine_dep_enables(doc, gate, &enabled, &declared) {
        return true;
    }
    enabled.iter().any(|name| {
        declared.get(name).is_some_and(|items| {
            items.iter().any(|item| {
                item == &format!("regia/{}", gate.feature) || item == &format!("regia_dylib/{}", gate.feature)
            })
        })
    })
}

fn feature_table(doc: &toml::Value) -> BTreeMap<String, Vec<String>> {
    let Some(table) = doc.get("features").and_then(toml::Value::as_table) else {
        return BTreeMap::new();
    };
    table
        .iter()
        .map(|(name, value)| (name.clone(), string_list(Some(value))))
        .collect()
}

fn expand_features(declared: &BTreeMap<String, Vec<String>>, seeds: Vec<String>) -> BTreeSet<String> {
    let mut enabled: BTreeSet<String> = seeds.into_iter().collect();
    loop {
        let snapshot: Vec<String> = enabled.iter().cloned().collect();
        let mut grew = false;
        for name in snapshot {
            let Some(items) = declared.get(&name) else {
                continue;
            };
            for item in items {
                if item.starts_with("dep:") || item.contains('/') {
                    continue;
                }
                if declared.contains_key(item) && enabled.insert(item.clone()) {
                    grew = true;
                }
            }
        }
        if !grew {
            break;
        }
    }
    enabled
}

fn engine_dep_enables(
    doc: &toml::Value,
    gate: &ReviewGate,
    enabled: &BTreeSet<String>,
    declared: &BTreeMap<String, Vec<String>>,
) -> bool {
    for table in dependency_tables(doc) {
        for (key, dep) in table {
            let package = dep
                .get("package")
                .and_then(toml::Value::as_str)
                .unwrap_or(key.as_str());
            if package != "regia" && package != "regia_dylib" {
                continue;
            }
            let optional = dep
                .get("optional")
                .and_then(toml::Value::as_bool)
                .unwrap_or(false);
            if optional && !optional_dep_is_on(key, enabled, declared) {
                continue;
            }
            if string_list(dep.get("features"))
                .iter()
                .any(|name| name == gate.feature)
            {
                return true;
            }
        }
    }
    false
}

fn optional_dep_is_on(
    key: &str,
    enabled: &BTreeSet<String>,
    declared: &BTreeMap<String, Vec<String>>,
) -> bool {
    if enabled.contains(key) {
        return true;
    }
    let dep_key = format!("dep:{key}");
    if enabled.contains(&dep_key) {
        return true;
    }
    enabled.iter().any(|name| {
        declared
            .get(name)
            .is_some_and(|items| items.iter().any(|item| item == &dep_key || item == key))
    })
}

fn dependency_tables(doc: &toml::Value) -> Vec<&toml::Table> {
    let mut out = Vec::new();
    push_dep_table(&mut out, doc.get("dependencies"));
    if let Some(workspace) = doc.get("workspace") {
        push_dep_table(&mut out, workspace.get("dependencies"));
    }
    if let Some(targets) = doc.get("target").and_then(toml::Value::as_table) {
        for spec in targets.values() {
            push_dep_table(&mut out, spec.get("dependencies"));
        }
    }
    out
}

fn push_dep_table<'a>(out: &mut Vec<&'a toml::Table>, value: Option<&'a toml::Value>) {
    if let Some(table) = value.and_then(toml::Value::as_table) {
        out.push(table);
    }
}

fn string_list(value: Option<&toml::Value>) -> Vec<String> {
    value
        .and_then(toml::Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(toml::Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn apply_reviews(panel: &mut SizeReportPanel) {
    let Some(root) = panel.project.clone() else {
        panel.reviews.clear();
        panel.review_note = None;
        panel.reviews_ready = true;
        return;
    };
    let scan = feature_reviews(&root);
    panel.reviews = scan.rows;
    panel.review_note = scan.note;
    panel.reviews_ready = true;
}

fn err(code: &'static str, message: impl Into<String>) -> RpcError {
    crate::platforms_panel::error(code, message)
}

fn kind(path: &str, type_path: &str) -> String {
    let lower = path.to_ascii_lowercase();
    let ty = type_path.to_ascii_lowercase();
    let ext = lower.rsplit('.').next().unwrap_or("");
    if ty.contains("audio") || matches!(ext, "wav" | "ogg" | "opus" | "mp3" | "flac") {
        "audio".into()
    } else if ty.contains("shader") || matches!(ext, "wgsl" | "spv" | "pipeline_cache" | "fpc") {
        "shaders".into()
    } else if ty.contains("texture") || matches!(ext, "png" | "jpg" | "jpeg" | "ktx2" | "dds") {
        "textures".into()
    } else if ty.contains("mesh") || matches!(ext, "gltf" | "glb") {
        "meshes".into()
    } else if ty.contains("animation") {
        "animations".into()
    } else if lower.ends_with(".level.ron") || lower.ends_with(".prefab.ron") {
        "levels_and_prefabs".into()
    } else if lower.ends_with(".fpak") {
        "paks".into()
    } else if matches!(ext, "exe" | "dll" | "so" | "dylib") {
        "engine_binary".into()
    } else if lower.starts_with("assets/") || !type_path.is_empty() {
        "raw_assets".into()
    } else {
        "other".into()
    }
}

fn add(totals: &mut BTreeMap<String, u64>, category: String, bytes: u64) -> Result<(), String> {
    let total = totals.entry(category).or_default();
    *total = total.checked_add(bytes).ok_or("Package size overflow")?;
    Ok(())
}

fn top(entries: &mut Vec<SizeEntry>) {
    entries.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.path.cmp(&b.path)));
    entries.truncate(20);
}

/// Measures a desktop package directory without following symlinks or decompressing pak payloads.
///
/// # Errors
/// Unreadable files/paks, symlinks, cancellation, excessive entry count or size overflow.
pub fn directory_report(root: &Path, cancelled: impl Fn() -> bool) -> Result<SizeReport, String> {
    if std::fs::symlink_metadata(root)
        .map_err(|e| e.to_string())?
        .file_type()
        .is_symlink()
    {
        return Err("Package directory is a symlink".into());
    }
    let mut stack = vec![root.to_owned()];
    let mut files = Vec::new();
    let mut assets = Vec::new();
    let mut categories = BTreeMap::new();
    let mut content_bytes = 0u64;
    let mut visited = 0usize;
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).map_err(|e| e.to_string())? {
            if cancelled() {
                return Err("Cancelled".into());
            }
            visited += 1;
            if visited > MAX_ENTRIES {
                return Err("Package exceeds 100000 entries".into());
            }
            let entry = entry.map_err(|e| e.to_string())?;
            let file_type = entry.file_type().map_err(|e| e.to_string())?;
            if file_type.is_symlink() {
                return Err(format!(
                    "Package symlink is not followed: {}",
                    entry.path().display()
                ));
            }
            if file_type.is_dir() {
                stack.push(entry.path());
                continue;
            }
            if !file_type.is_file() {
                return Err(format!("Not a regular package file: {}", entry.path().display()));
            }
            let path = entry.path();
            let name = path
                .strip_prefix(root)
                .map_err(|e| e.to_string())?
                .to_string_lossy()
                .replace('\\', "/");
            let bytes = entry.metadata().map_err(|e| e.to_string())?.len();
            content_bytes = content_bytes.checked_add(bytes).ok_or("Package size overflow")?;
            let mut category = kind(&name, "");
            if category == "other" {
                let mut magic = [0; 4];
                let count = std::fs::File::open(&path)
                    .and_then(|mut f| f.read(&mut magic))
                    .map_err(|e| e.to_string())?;
                if (count >= 4 && magic == *b"\x7fELF") || (count >= 2 && magic[..2] == *b"MZ") {
                    category = "engine_binary".into();
                }
            }
            files.push(SizeEntry {
                path: name.clone(),
                category: category.clone(),
                bytes,
            });
            if category != "paks" {
                add(&mut categories, category, bytes)?;
                continue;
            }
            let pak = regia_asset::PakReader::open(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            let mut payload_bytes = 0u64;
            let mut seen = BTreeSet::new();
            for asset in pak.manifest() {
                if cancelled() {
                    return Err("Cancelled".into());
                }
                if !seen.insert(asset.id) {
                    continue;
                }
                visited += 1;
                if visited > MAX_ENTRIES {
                    return Err("Package exceeds 100000 entries".into());
                }
                let entry = pak
                    .entry(asset.id)
                    .ok_or_else(|| format!("Missing pak entry for {}", asset.path))?;
                let category = kind(&asset.path, &asset.type_path);
                payload_bytes = payload_bytes
                    .checked_add(entry.compressed_size)
                    .ok_or("Pak size overflow")?;
                add(&mut categories, category.clone(), entry.compressed_size)?;
                assets.push(SizeEntry {
                    path: format!("{name}::{}", asset.path),
                    category,
                    bytes: entry.compressed_size,
                });
            }
            let overhead = bytes
                .checked_sub(payload_bytes)
                .ok_or("Pak payloads exceed the physical file size")?;
            add(&mut categories, "pak_overhead".into(), overhead)?;
        }
    }
    top(&mut files);
    top(&mut assets);
    Ok(SizeReport {
        path: root.into(),
        measurement: "installed_contents".into(),
        content_bytes,
        categories,
        largest: files,
        largest_assets: assets,
        warnings: Vec::new(),
    })
}

fn archive_report(
    path: &Path,
    program: &Path,
    root: &Path,
    context: &WorkerContext,
) -> Result<SizeReport, String> {
    let args = vec![
        "apk-size".into(),
        path.display().to_string(),
        "--json".into(),
        "--top".into(),
        MAX_ENTRIES.to_string(),
    ];
    let value = crate::platforms_panel::run_cli(program, root, &args, context)?;
    let entries = value["largest"]
        .as_array()
        .ok_or("apk-size returned no entries")?;
    let count = value["entries"]
        .as_u64()
        .ok_or("apk-size returned no entry count")?;
    if count > MAX_ENTRIES as u64 {
        return Err("Archive exceeds 100000 entries".into());
    }
    let content_bytes = value["file_bytes"]
        .as_u64()
        .ok_or("apk-size returned no archive size")?;
    let mut categories = BTreeMap::new();
    let mut files = Vec::new();
    let mut payload = 0u64;
    for entry in entries {
        let name = entry["name"].as_str().ok_or("Invalid archive entry name")?;
        let bytes = entry["compressed"].as_u64().ok_or("Invalid archive entry size")?;
        // Preserve apk-size's container categories; refine only raw assets and desktop binaries.
        let archive_roots = ["lib/", "assets/", "res/", "dex/", "manifest/"];
        let bare = if archive_roots.iter().any(|prefix| name.starts_with(prefix)) {
            name
        } else {
            name.split_once('/')
                .map(|(_, rest)| rest)
                .filter(|rest| {
                    archive_roots.iter().any(|prefix| rest.starts_with(prefix)) || *rest == "resources.pb"
                })
                .unwrap_or(name)
        };
        let category = if bare.starts_with("lib/") {
            "engine_binary".into()
        } else if bare.starts_with("META-INF/") {
            "signature".into()
        } else if bare.ends_with(".dex") {
            "dex".into()
        } else if bare.starts_with("res/")
            || bare.ends_with("resources.arsc")
            || bare.ends_with("resources.pb")
        {
            "resources".into()
        } else if bare.ends_with("AndroidManifest.xml") {
            "manifest".into()
        } else {
            kind(bare, "")
        };
        add(&mut categories, category.clone(), bytes)?;
        payload = payload.checked_add(bytes).ok_or("Archive size overflow")?;
        files.push(SizeEntry {
            path: name.into(),
            category,
            bytes,
        });
    }
    add(
        &mut categories,
        "archive_overhead".into(),
        content_bytes
            .checked_sub(payload)
            .ok_or("Archive entries exceed file size")?,
    )?;
    top(&mut files);
    let mut warnings: Vec<String> = value["warnings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    warnings.push("Archive pak payloads are grouped as paks; per-kind payload sizes require a desktop package directory.".into());
    Ok(SizeReport {
        path: path.into(),
        measurement: "archive_entries".into(),
        content_bytes,
        categories,
        largest: files,
        largest_assets: Vec::new(),
        warnings,
    })
}

fn start(world: &mut World, path: PathBuf) -> Result<String, RpcError> {
    let root = crate::mesh_source::project_root(world)
        .ok_or_else(|| err("package_size_no_project", "Open a project first"))?;
    if world
        .get_resource::<SizeReportPanel>()
        .is_some_and(|p| p.job.is_some())
    {
        return Err(err("package_size_busy", "A size report is running"));
    }
    let program = crate::package_job::program(world);
    let input = path.clone();
    let job = WorkerJob::spawn(
        world,
        "package_size_report",
        "package_size_report",
        "Reading package sizes".into(),
        "package-size",
        move |context| {
            if input.is_dir() {
                directory_report(&input, || context.cancelled())
            } else if input
                .extension()
                .is_some_and(|e| matches!(e.to_str(), Some("apk" | "aab" | "zip")))
            {
                archive_report(&input, &program, &root, &context)
            } else {
                Err("Choose the published desktop package directory, an APK, AAB or ZIP".into())
            }
        },
    )
    .map_err(|e| err("package_size_failed", e))?;
    let id = job.id.clone();
    let mut panel = world.get_resource_or_insert_with(SizeReportPanel::default);
    panel.job = Some(job);
    panel.path = Some(path);
    panel.error = None;
    panel.report = None;
    Ok(id)
}

fn published_input(value: &Value) -> Option<PathBuf> {
    if value["ok"] != true || value["report"]["dry_run"] == true {
        return None;
    }
    let artifact = value["artifact"].as_str().map(PathBuf::from)?;
    if artifact.is_dir()
        || artifact
            .extension()
            .is_some_and(|e| matches!(e.to_str(), Some("apk" | "aab" | "zip")))
    {
        return Some(artifact);
    }
    // The CLI retains the desktop directory beside its tar/AppImage. Use only a directory
    // published by this package job; never scan a project's unrelated dist folders.
    value["published"]
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .map(PathBuf::from)
        .find_map(|p| {
            if p.is_dir() && p.join("build_info.json").is_file() {
                Some(p)
            } else if p.file_name().is_some_and(|n| n == "build_info.json") {
                p.parent().map(Path::to_owned)
            } else {
                None
            }
        })
}

/// Applies completed reports and starts one after each successful editor package job.
#[tracing::instrument(skip_all)]
pub fn tick(world: &mut World) {
    let root = crate::mesh_source::project_root(world);
    let mut panel = world.remove_resource::<SizeReportPanel>().unwrap_or_default();
    if panel.project != root {
        if let Some(job) = &panel.job {
            job.cancel();
        }
        let replacing_project = panel.project.is_some();
        panel.project = root;
        panel.report = None;
        panel.path = None;
        panel.error = None;
        panel.seen_package = replacing_project
            .then(|| {
                world
                    .get_resource::<crate::package_job::CliJobs>()
                    .and_then(|jobs| jobs.package.as_ref())
                    .map(|job| job.id.clone())
            })
            .flatten();
        panel.seen_launch = replacing_project
            .then(|| {
                world
                    .get_resource::<crate::launch::Launcher>()
                    .and_then(|l| l.status())
                    .map(|s| s.id)
            })
            .flatten();
        panel.reviews_ready = false;
        panel.reviews.clear();
        panel.review_note = None;
    }
    if let Some(mut job) = panel.job.take() {
        if let Some(outcome) = job.take() {
            let cancelled = job.context().cancelled();
            match outcome.and_then(|r| r) {
                Ok(report) if !cancelled => {
                    job.end(world, Ok((json!(&report), false)));
                    panel.report = Some(report);
                    panel.reviews_ready = false;
                }
                other => {
                    let message = other.err().unwrap_or_else(|| "Cancelled".into());
                    if cancelled {
                        job.end(world, Ok((json!({"cancelled":true}), true)));
                    } else {
                        job.end(world, Err(("package_size_failed", message.clone())));
                    }
                    panel.error = Some(message);
                }
            }
        } else {
            job.sync_row(world, "Reading package sizes", None);
            panel.job = Some(job);
        }
    }
    let next = world
        .get_resource::<crate::package_job::CliJobs>()
        .and_then(|jobs| jobs.package.as_ref())
        .filter(|job| !job.running() && panel.job.is_none() && panel.seen_package.as_deref() != Some(&job.id))
        .and_then(|job| job.outcome().map(|value| (job.id.clone(), value)));
    let mut request = None;
    if let Some((id, outcome)) = next {
        panel.seen_package = Some(id);
        request = published_input(&outcome);
        if request.is_some() {
            panel.open = true;
        }
    }
    if request.is_none()
        && panel.job.is_none()
        && let Some(status) = world
            .get_resource::<crate::launch::Launcher>()
            .and_then(|l| l.status())
        && panel.seen_launch != Some(status.id)
        && let Some(path) = status.artifact
        && (path.is_dir() || path.extension().is_some_and(|e| e == "apk" || e == "aab"))
    {
        panel.seen_launch = Some(status.id);
        panel.open = true;
        request = Some(path);
    }
    if !panel.reviews_ready {
        apply_reviews(&mut panel);
    }
    world.insert_resource(panel);
    if let Some(path) = request
        && let Err(e) = start(world, path)
    {
        world.resource_mut::<SizeReportPanel>().error = Some(e.message);
    }
}

fn controls(ui: &mut egui::Ui, panel: &SizeReportPanel) -> egui::Response {
    let refresh = crate::agent_parity::action_enabled(
        ui,
        panel.path.is_some() && panel.job.is_none(),
        &crate::agent_parity::SIZE_REPORT_REFRESH,
        None,
    );
    if panel.job.is_some() {
        crate::brand_motion::working(ui, "size_report", None);
    }
    if let Some(error) = &panel.error {
        ui.colored_label(ui.visuals().error_fg_color, error);
    }
    if let Some(report) = &panel.report {
        ui.label(report.path.display().to_string());
        ui.label(tr!(
            "ed-size-report-panel-bytes",
            "{ $content_bytes } bytes ({ $n })",
            content_bytes = report.content_bytes,
            n = report.measurement.replace('_', " ")
        ));
        egui::ScrollArea::vertical().show(ui, |ui| {
            egui::Grid::new("size-categories").striped(true).show(ui, |ui| {
                for (category, bytes) in &report.categories {
                    ui.label(category.replace('_', " "));
                    ui.label(tr!(
                        "ed-size-report-panel-bytes-2",
                        "{ $bytes } bytes",
                        bytes = bytes
                    ));
                    ui.end_row();
                }
            });
            ui.heading(tr!("ed-size-report-panel-largest-files", "Largest files"));
            for entry in &report.largest {
                ui.label(tr!(
                    "ed-size-report-panel-bytes-3",
                    "{ $path } — { $bytes } bytes",
                    path = entry.path,
                    bytes = entry.bytes
                ));
            }
            if !report.largest_assets.is_empty() {
                ui.heading(tr!(
                    "ed-size-report-panel-largest-asset-payloads",
                    "Largest asset payloads"
                ));
            }
            for entry in &report.largest_assets {
                ui.label(tr!(
                    "ed-size-report-panel-bytes-3",
                    "{ $path } — { $bytes } bytes",
                    path = entry.path,
                    bytes = entry.bytes
                ));
            }
            for warning in &report.warnings {
                ui.weak(warning);
            }
        });
    } else {
        ui.label(tr!(
            "ed-size-report-panel-package-the-project-to-see",
            "Package the project to see its size report."
        ));
    }
    ui.heading(tr!("ed-size-report-panel-feature-review", "Feature review"));
    ui.weak(tr!(
        "ed-size-report-panel-play-session-telemetry-is-unavailable",
        "Play-session telemetry is unavailable. A row is a static manifest check, not a record of what ran."
    ));
    if let Some(note) = &panel.review_note {
        ui.weak(note);
    }
    if panel.reviews.is_empty() {
        ui.label(tr!(
            "ed-size-report-panel-nothing-to-review",
            "Nothing to review."
        ));
    }
    for row in &panel.reviews {
        ui.label(&row.review);
        if !row.manifests.is_empty() {
            ui.weak(tr!(
                "ed-size-report-panel-manifests",
                "Manifests: { $n }",
                n = row.manifests.join(", ")
            ));
        }
        if !row.searched.is_empty() {
            ui.weak(tr!(
                "ed-size-report-panel-searched",
                "Searched: { $n }",
                n = row.searched.join(", ")
            ));
        }
    }
    refresh
}

/// Draws Size Report with keyboard-operable refresh and inherited appearance tokens/scale.
#[tracing::instrument(skip_all)]
pub fn show(ctx: &egui::Context, world: &mut World) {
    tick(world);
    let mut panel = world.remove_resource::<SizeReportPanel>().unwrap_or_default();
    let mut open = panel.open;
    let mut refresh = false;
    egui::Window::new(tr!("ed-size-report-panel-size-report", "Size Report"))
        .open(&mut open)
        .show(ctx, |ui| {
            refresh = controls(ui, &panel).clicked();
        });
    panel.open = open;
    let frame = ctx.cumulative_frame_nr();
    let request = if refresh && panel.handled_frame != Some(frame) {
        panel.handled_frame = Some(frame);
        panel.path.clone()
    } else {
        None
    };
    world.insert_resource(panel);
    if let Some(path) = request
        && let Err(e) = start(world, path)
    {
        world.resource_mut::<SizeReportPanel>().error = Some(e.message);
    }
}

fn package_size_report(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    if let Some(mut panel) = world.get_resource_mut::<SizeReportPanel>() {
        panel.reviews_ready = false;
    }
    tick(world);
    if let Some(open) = params.get("open") {
        world.resource_mut::<SizeReportPanel>().open = open
            .as_bool()
            .ok_or_else(|| err("package_size_bad_params", "open must be boolean"))?;
    }
    let op = match params.get("op") {
        None => "status",
        Some(Value::String(op)) => op,
        _ => return Err(err("package_size_bad_params", "op must be a string")),
    };
    match op {
        "status" => {}
        "refresh" => {
            let path = match params.get("path") {
                Some(Value::String(path)) => crate::agent_ext::allowed_request_path(world, "path", path)?,
                None => world
                    .resource::<SizeReportPanel>()
                    .path
                    .clone()
                    .ok_or_else(|| err("package_size_no_package", "No package has been reported"))?,
                _ => return Err(err("package_size_bad_params", "path must be a string")),
            };
            start(world, path)?;
        }
        _ => return Err(err("package_size_bad_params", "op is status or refresh")),
    }
    let panel = world.resource::<SizeReportPanel>();
    Ok(
        json!({"state":if panel.job.is_some(){"running"}else if panel.error.is_some(){"failed"}else if panel.report.is_some(){"done"}else{"idle"},
        "job":panel.job.as_ref().map(|j| &j.id),"report":panel.report,"error":panel.error,"open":panel.open,
        "unused_features": panel.reviews,
        "feature_telemetry": "unavailable",
        "feature_review_note": panel.review_note}),
    )
}

/// Package size route and schema.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.package_size_report",
            tool: "package_size_report",
            description: "Read or refresh measured package contents by category and largest file. Desktop directories include pak asset kinds; archives reuse apk-size. No feature stripping is applied. unused_features lists static review rows when a manifest enables steam, lua, quick, logic or media and no project source names that module. feature_telemetry stays unavailable. Errors: package_size_no_project, package_size_busy, package_size_failed, package_size_bad_params, package_size_no_package.",
            params: &[
                ParamSchema {
                    name: "op",
                    kind: "string",
                    required: false,
                    description: "status (default) or refresh.",
                },
                ParamSchema {
                    name: "path",
                    kind: "string",
                    required: false,
                    description: "For refresh: a package directory, APK, AAB or ZIP. Defaults to the last report input.",
                },
                ParamSchema {
                    name: "open",
                    kind: "boolean",
                    required: false,
                    description: "Show or hide Size Report.",
                },
            ],
            result: "{ state, job, report, error, open, unused_features, feature_telemetry, feature_review_note }",
            mutating: true,
            permission: Permission::Read,
        },
        package_size_report as Handler,
    )]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_report_panel_counts_desktop_categories_and_largest_files() {
        let root = regia_test_utils::unique_temp_dir("desktop-size");
        std::fs::create_dir_all(root.join("assets")).expect("assets");
        for (name, bytes) in [
            ("game", b"\x7fELF123456".as_slice()),
            ("assets/music.ogg", b"12345".as_slice()),
            ("assets/shader.wgsl", b"123".as_slice()),
        ] {
            std::fs::write(root.join(name), bytes).expect("file");
        }
        let report = directory_report(&root, || false).expect("report");
        assert_eq!(report.content_bytes, 18);
        assert_eq!(report.categories.values().sum::<u64>(), 18);
        assert_eq!(report.categories["engine_binary"], 10);
        assert_eq!(report.categories["audio"], 5);
        assert_eq!(report.categories["shaders"], 3);
        assert_eq!(report.largest[0].path, "game");
        assert!(directory_report(&root, || true).is_err());
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[test]
    fn size_report_panel_refresh_is_keyboard_operable() {
        use crate::canvas_keys::test_input::{frame, key, tab_to};
        for scale in [1.0, 1.5] {
            let ctx = egui::Context::default();
            ctx.set_zoom_factor(scale);
            let panel = SizeReportPanel {
                path: Some("bundle".into()),
                open: false,
                report: None,
                job: None,
                project: None,
                seen_package: None,
                seen_launch: None,
                error: None,
                handled_frame: None,
                reviews: Vec::new(),
                review_note: None,
                reviews_ready: false,
            };
            let mut activated = false;
            let mut draw = |ui: &mut egui::Ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    activated |= controls(ui, &panel).clicked();
                });
            };
            frame(&ctx, [1000.0, 1200.0], vec![], &mut draw);
            tab_to(&ctx, [1000.0, 1200.0], "Refresh report", false, 60, &mut draw);
            frame(
                &ctx,
                [1000.0, 1200.0],
                vec![key(egui::Key::Enter, egui::Modifiers::NONE)],
                &mut draw,
            );
            assert!(
                activated,
                "Tab reaches and Enter activates Refresh report at scale {scale}"
            );
        }
    }

    fn project_with(cargo: &str, source: &str) -> std::path::PathBuf {
        let root = regia_test_utils::unique_temp_dir("feature-review");
        std::fs::create_dir_all(root.join("src")).expect("src");
        regia_test_utils::write_atomic(&root.join("Cargo.toml"), cargo.as_bytes()).expect("manifest");
        regia_test_utils::write_atomic(&root.join("src/lib.rs"), source.as_bytes()).expect("source");
        root
    }

    fn feature_names(root: &std::path::Path) -> Vec<String> {
        feature_reviews(root)
            .rows
            .into_iter()
            .map(|row| row.feature)
            .collect()
    }

    #[test]
    fn enabled_lua_without_a_module_name_is_a_review_row() {
        let cargo = "[dependencies]\nregia = { path = \"engine\", features = [\"lua\"] }\n";
        let root = project_with(cargo, "pub fn game() {}\n");
        let scan = feature_reviews(&root);
        assert!(scan.note.is_none(), "{:?}", scan.note);
        assert_eq!(feature_names(&root), vec!["lua".to_owned()]);
        let row = &scan.rows[0];
        assert!(row.review.starts_with("Review lua:"));
        assert!(!row.review.to_ascii_lowercase().contains("unused"));
        assert_eq!(row.manifests, vec!["Cargo.toml".to_owned()]);
        assert_eq!(row.searched, vec!["src/lib.rs".to_owned()]);
        assert_eq!(row.searched_count, 1);
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[test]
    fn a_source_that_names_lua_or_its_crate_has_no_lua_row() {
        let cargo = "[dependencies]\nregia = { path = \"engine\", features = [\"lua\", \"steam\"] }\n";
        for source in [
            "use regia::lua::LuaModsPlugin;\n",
            "use regia_script_lua::LuaModsPlugin;\n",
        ] {
            let root = project_with(cargo, source);
            assert_eq!(feature_names(&root), vec!["steam".to_owned()], "{source}");
            std::fs::remove_dir_all(root).expect("cleanup");
        }
    }

    #[test]
    fn a_comment_or_longer_identifier_does_not_name_the_module() {
        let cargo = "[dependencies]\nregia = { path = \"engine\", features = [\"lua\", \"logic\"] }\n";
        let root = project_with(
            cargo,
            "// lua scripting\nlet regia_script_lua_extra = 1;\nlet regia_aim = 1;\n",
        );
        assert_eq!(feature_names(&root), vec!["lua".to_owned(), "logic".to_owned()]);
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[test]
    fn workspace_and_target_dependency_features_enable_a_row() {
        let workspace = "\
[workspace.dependencies]
regia = { path = \"engine\", features = [\"media\"] }
";
        let root = project_with(workspace, "pub fn game() {}\n");
        assert_eq!(feature_names(&root), vec!["media".to_owned()]);
        std::fs::remove_dir_all(root).expect("cleanup");

        let target = "\
[target.'cfg(target_os = \"linux\")'.dependencies]
regia = { path = \"engine\", features = [\"quick\"] }
";
        let root = project_with(target, "pub fn game() {}\n");
        assert_eq!(feature_names(&root), vec!["quick".to_owned()]);
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[cfg(unix)]
    #[test]
    fn feature_review_does_not_follow_a_symlink_that_names_the_module() {
        let root = regia_test_utils::unique_temp_dir("feature-review-link");
        let outside = regia_test_utils::unique_temp_dir("feature-review-link-out");
        std::fs::create_dir_all(root.join("src")).expect("src");
        regia_test_utils::write_atomic(
            &root.join("Cargo.toml"),
            b"[dependencies]\nregia = { path = \"engine\", features = [\"lua\"] }\n",
        )
        .expect("manifest");
        regia_test_utils::write_atomic(&outside.join("named.rs"), b"use regia::lua::LuaModsPlugin;\n")
            .expect("named");
        std::os::unix::fs::symlink(outside.join("named.rs"), root.join("src/lib.rs")).expect("link");
        assert_eq!(feature_names(&root), vec!["lua".to_owned()]);
        std::fs::remove_dir_all(root).expect("cleanup root");
        std::fs::remove_dir_all(outside).expect("cleanup outside");
    }

    #[test]
    fn default_and_profile_forwarding_enable_a_row_and_a_side_table_does_not() {
        let forwarded = "\
[features]
default = [\"scripting\"]
scripting = [\"lua\"]
lua = [\"regia/lua\"]
[dependencies]
regia = { path = \"engine\" }
";
        let root = project_with(forwarded, "pub fn game() {}\n");
        assert_eq!(feature_names(&root), vec!["lua".to_owned()]);
        std::fs::remove_dir_all(root).expect("cleanup");

        let declared = "\
[features]
lua = [\"regia/lua\"]
[dependencies]
regia = { path = \"engine\" }
";
        let root = project_with(declared, "pub fn game() {}\n");
        assert!(feature_names(&root).is_empty());
        regia_test_utils::write_atomic(
            &root.join("Regia.toml"),
            b"[profiles.demo]\nfeatures = [\"lua\"]\n",
        )
        .expect("profile");
        assert_eq!(feature_names(&root), vec!["lua".to_owned()]);
        std::fs::remove_dir_all(root).expect("cleanup");

        let dev = "\
[dev-dependencies]
regia = { path = \"engine\", features = [\"lua\"] }
";
        let root = project_with(dev, "pub fn game() {}\n");
        assert!(feature_names(&root).is_empty());
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[test]
    fn optional_renamed_and_dylib_forwarding_follow_the_same_gate() {
        let off = "\
[dependencies]
scripting = { package = \"regia\", optional = true, features = [\"lua\"] }
";
        let root = project_with(off, "pub fn game() {}\n");
        assert!(feature_names(&root).is_empty());
        std::fs::remove_dir_all(root).expect("cleanup");

        let on = "\
[features]
default = [\"scripting\"]
[dependencies]
scripting = { package = \"regia\", optional = true, features = [\"lua\"] }
";
        let root = project_with(on, "pub fn game() {}\n");
        assert_eq!(feature_names(&root), vec!["lua".to_owned()]);
        std::fs::remove_dir_all(root).expect("cleanup");

        let dylib = "\
[features]
default = [\"mods\"]
mods = [\"regia_dylib/lua\"]
[dependencies]
regia_dylib = { path = \"engine\" }
";
        let root = project_with(dylib, "pub fn game() {}\n");
        assert_eq!(feature_names(&root), vec!["lua".to_owned()]);
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[test]
    fn server_media_codecs_and_the_logic_bridge_stay_on_their_own_names() {
        let server = "\
[features]
default = [\"server\"]
server = [\"regia/server\"]
[dependencies]
regia = { path = \"engine\" }
";
        let root = project_with(server, "pub fn game() {}\n");
        assert!(feature_names(&root).is_empty());
        std::fs::remove_dir_all(root).expect("cleanup");

        let media = "[dependencies]\nregia = { path = \"engine\", features = [\"media\"] }\n";
        let root = project_with(media, "use regia::media_codecs::Audio;\n");
        assert_eq!(feature_names(&root), vec!["media".to_owned()]);
        std::fs::remove_dir_all(root).expect("cleanup");

        let logic = "[dependencies]\nregia = { path = \"engine\", features = [\"logic\"] }\n";
        let root = project_with(logic, "use regia::logic_bridge::Graph;\n");
        assert!(feature_names(&root).is_empty());
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[test]
    fn a_missing_or_non_directory_root_and_an_oversized_source_list_no_row() {
        let missing = regia_test_utils::unique_temp_dir("feature-review-missing");
        std::fs::remove_dir_all(&missing).expect("remove");
        let scan = feature_reviews(&missing);
        assert!(scan.rows.is_empty());
        assert!(scan.note.is_none());

        let root = regia_test_utils::unique_temp_dir("feature-review-file");
        let file = root.join("not-a-dir");
        regia_test_utils::write_atomic(&file, b"x").expect("file");
        let scan = feature_reviews(&file);
        assert!(scan.rows.is_empty());
        assert_eq!(
            scan.note.as_deref(),
            Some("Review did not read a project directory.")
        );
        std::fs::remove_dir_all(root).expect("cleanup");

        let root = regia_test_utils::unique_temp_dir("feature-review-cap");
        std::fs::create_dir_all(root.join("src")).expect("src");
        regia_test_utils::write_atomic(
            &root.join("Cargo.toml"),
            b"[dependencies]\nregia = { path = \"engine\", features = [\"lua\"] }\n",
        )
        .expect("manifest");
        let big = vec![b'a'; (MAX_REVIEW_FILE_BYTES as usize) + 1];
        regia_test_utils::write_atomic(&root.join("src/lib.rs"), &big).expect("big");
        let scan = feature_reviews(&root);
        assert!(scan.rows.is_empty());
        let note = scan.note.expect("note");
        assert!(note.contains("Review stopped"));
        assert!(!note.to_ascii_lowercase().contains("unused"));
        std::fs::remove_dir_all(root).expect("cleanup");
    }
}
