// SPDX-License-Identifier: MPL-2.0
//! What the project browser knows about each recent project beyond its path: user-assigned tags,
//! when it was last opened, which engine version opened it, and a thumbnail
//! (`book/agents/project-browser.md`).
//!
//! `recent_projects.txt` is a plain list of paths with no room for more, so this lives in a
//! sidecar next to it: `recent_projects_meta.ron`, version 1, keyed by project path. A missing,
//! unreadable or newer-than-known sidecar reads as empty; a newer one is never overwritten. The
//! browser filters the list by a text search (`tag:name` terms match tags) and by chosen tags.
//! A project whose folder has gone stays listed and is marked missing until the user removes it;
//! a pinned project is listed above the others and is never dropped by the list's cap.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use regia_agent::protocol::{INVALID_PARAMS, NOT_FOUND, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::World;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::project::{load_recent_list, recent_file};

/// File name of the sidecar, next to `recent_projects.txt`.
pub const META_FILE: &str = "recent_projects_meta.ron";

/// Current version of the sidecar.
pub const META_VERSION: u32 = 1;

/// Most tags on one project.
pub const MAX_TAGS: usize = 16;

/// Longest tag, in characters.
pub const MAX_TAG_LEN: usize = 32;

/// What the sidecar keeps for one project.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProjectMeta {
    /// User-assigned tags: lowercase, no spaces or commas, sorted.
    pub tags: Vec<String>,
    /// When the editor last opened the project, Unix seconds (0 = unknown).
    pub last_opened: u64,
    /// The engine version of the editor that last opened it (empty = unknown).
    pub engine_version: String,
    /// Listed above the unpinned projects and kept past the recent list's cap. Written only when
    /// set, so a file without pins reads the same in an editor that predates them.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub pinned: bool,
}

/// The sidecar file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RecentMeta {
    /// Format version ([`META_VERSION`]).
    pub version: u32,
    /// Per project, keyed by the project path as written in `recent_projects.txt`.
    pub projects: BTreeMap<String, ProjectMeta>,
    /// Agents get no dates or other metadata of a project last opened at or before this time, Unix
    /// seconds: when agent access last changed. Written only when set.
    #[serde(skip_serializing_if = "is_zero")]
    pub agent_cleared_at: u64,
}

// serde calls a `skip_serializing_if` function with a reference.
#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_zero(value: &u64) -> bool {
    *value == 0
}

impl Default for RecentMeta {
    fn default() -> Self {
        Self {
            version: META_VERSION,
            projects: BTreeMap::new(),
            agent_cleared_at: 0,
        }
    }
}

/// A refused edit: a lowercase code and a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetaError {
    /// The agent error code (`recent_not_found`, `recent_tag_invalid`, ...).
    pub code: &'static str,
    /// What went wrong.
    pub message: String,
}

impl MetaError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// The agent error.
    #[must_use]
    pub fn rpc(&self) -> RpcError {
        let status = if self.code == "recent_not_found" {
            NOT_FOUND
        } else {
            INVALID_PARAMS
        };
        RpcError::new(
            status,
            self.code,
            self.message.clone(),
            "list the recent projects with editor.recent_projects",
        )
    }
}

/// Where the sidecar lives: beside the recent-projects file.
///
/// # Errors
///
/// `config_dir_unresolved` or `config_dir_remote`: there is no per-user settings directory.
pub fn meta_file() -> Result<PathBuf, MetaError> {
    recent_file()
        .map(|file| file.with_file_name(META_FILE))
        .map_err(|err| MetaError::new(err.code(), err.to_string()))
}

/// Reads the sidecar.
///
/// # Errors
///
/// `recent_meta_unsupported` when the file is a newer version than this editor knows, and
/// `recent_meta_unreadable` when it exists but cannot be read or does not parse (torn, or edited
/// by hand). Either way a writer leaves the file alone, so the tags in it are never lost. A
/// missing file is not an error: it reads as empty. Readers that only show the list use
/// `unwrap_or_default` and show no tags.
pub fn load_meta() -> Result<RecentMeta, MetaError> {
    let file = meta_file()?;
    let text = match regia_core::regular_file::read_to_string(&file) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(RecentMeta::default()),
        Err(err) => {
            tracing::warn!(target: "regia_editor", "{}: {err}", file.display());
            return Err(MetaError::new(
                "recent_meta_unreadable",
                format!("cannot read {}: {err}", file.display()),
            ));
        }
    };
    match ron::from_str::<RecentMeta>(&text) {
        Ok(meta) if meta.version > META_VERSION => Err(MetaError::new(
            "recent_meta_unsupported",
            format!(
                "{} is version {}; this editor reads up to {META_VERSION}",
                file.display(),
                meta.version
            ),
        )),
        Ok(meta) => Ok(meta),
        Err(err) => {
            tracing::warn!(target: "regia_editor", "{}: {err}", file.display());
            Err(MetaError::new(
                "recent_meta_unreadable",
                format!(
                    "{} does not parse ({err}); fix or delete it to edit tags again",
                    file.display()
                ),
            ))
        }
    }
}

fn save_meta(meta: &RecentMeta) -> Result<(), MetaError> {
    let file = meta_file()?;
    let text = ron::ser::to_string_pretty(meta, regia_core::ron_pretty())
        .map_err(|err| MetaError::new("recent_write_failed", err.to_string()))?;
    crate::guarded_save::write_user_state(&file, text.as_bytes())
        .map_err(|err| MetaError::new("recent_write_failed", format!("{}: {err}", file.display())))
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The cutoff of a clear that could not be written to the sidecar; it holds for this process.
static UNSAVED_CLEAR: AtomicU64 = AtomicU64::new(0);

/// The time up to which agents get no metadata (0 = never cleared).
fn agent_cutoff(meta: &RecentMeta) -> u64 {
    meta.agent_cleared_at.max(UNSAVED_CLEAR.load(Ordering::Relaxed))
}

/// Takes the dates, engine versions and thumbnails of every project opened so far out of what agents
/// read (ADR-16904). Called when agent access changes: what one grant let an agent learn about the
/// person's past work is not carried to the next. The project browser keeps them, and a project
/// opened later is listed with its metadata again.
pub(crate) fn clear_for_agents() {
    clear_with(save_meta);
}

/// [`clear_for_agents`], writing the sidecar with `save`.
fn clear_with(save: impl FnOnce(&RecentMeta) -> Result<(), MetaError>) {
    let mut cutoff = now_secs();
    let saved = load_meta().and_then(|mut meta| {
        // A clock that was set back leaves entries in the future: they are cleared too.
        let newest = meta.projects.values().map(|p| p.last_opened).max().unwrap_or(0);
        cutoff = cutoff.max(newest).max(meta.agent_cleared_at);
        meta.agent_cleared_at = cutoff;
        save(&meta)
    });
    if let Err(err) = saved {
        // The change of access stands; the clear then lasts as long as this editor runs.
        UNSAVED_CLEAR.fetch_max(cutoff, Ordering::Relaxed);
        tracing::warn!(target: "regia_editor", "recent projects cleared for agents until exit: {}", err.message);
    }
}

/// Records that the editor just opened `root`: the time and the engine version, tags kept. Entries
/// for projects no longer in the recent list are dropped. Best effort: a failure is logged.
pub fn touch_opened(root: &Path) {
    let mut meta = match load_meta() {
        Ok(meta) => meta,
        Err(err) => {
            tracing::warn!(target: "regia_editor", "{}", err.message);
            return;
        }
    };
    let keep: Vec<String> = load_recent_list()
        .iter()
        .map(|p| p.display().to_string())
        .collect();
    meta.projects.retain(|path, _| keep.contains(path));
    // An open in the same second as a clear comes after it.
    let after_clear = match agent_cutoff(&meta) {
        0 => 0,
        cutoff => cutoff.saturating_add(1),
    };
    let entry = meta.projects.entry(root.display().to_string()).or_default();
    entry.last_opened = now_secs().max(after_clear);
    entry.engine_version = regia_core::engine_version::CURRENT.to_string();
    if let Err(err) = save_meta(&meta) {
        tracing::warn!(target: "regia_editor", "{}", err.message);
    }
}

/// Normalizes one tag: trimmed, lowercase, runs of whitespace become `-`. `None` for an empty one.
///
/// # Errors
///
/// `recent_tag_invalid` for a tag over [`MAX_TAG_LEN`] characters or holding a comma, a colon or
/// a control character.
pub fn normalize_tag(raw: &str) -> Result<Option<String>, MetaError> {
    let joined = raw
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-")
        .to_lowercase();
    if joined.is_empty() {
        return Ok(None);
    }
    if joined.chars().count() > MAX_TAG_LEN {
        return Err(MetaError::new(
            "recent_tag_invalid",
            format!("a tag is at most {MAX_TAG_LEN} characters"),
        ));
    }
    if joined.chars().any(|c| c == ',' || c == ':' || c.is_control()) {
        return Err(MetaError::new(
            "recent_tag_invalid",
            "a tag cannot hold a comma, a colon or a control character",
        ));
    }
    Ok(Some(joined))
}

/// Normalizes a tag list: each tag through [`normalize_tag`], duplicates and empties dropped,
/// sorted.
///
/// # Errors
///
/// A bad tag, or more than [`MAX_TAGS`] of them (`recent_tag_invalid`).
pub fn normalize_tags(raw: &[String]) -> Result<Vec<String>, MetaError> {
    let mut tags = std::collections::BTreeSet::new();
    for tag in raw {
        if let Some(tag) = normalize_tag(tag)? {
            tags.insert(tag);
        }
    }
    if tags.len() > MAX_TAGS {
        return Err(MetaError::new(
            "recent_tag_invalid",
            format!("a project holds at most {MAX_TAGS} tags"),
        ));
    }
    Ok(tags.into_iter().collect())
}

/// The listed recent project at `path` (as written, or canonicalized), missing ones included.
fn find_recent(path: &Path) -> Option<PathBuf> {
    let recents = load_recent_list();
    let canonical = path.canonicalize().ok();
    recents
        .into_iter()
        .find(|recent| recent == path || canonical.as_ref().is_some_and(|c| c == recent))
}

/// Replaces the tags of the recent project `path`.
///
/// # Errors
///
/// `recent_not_found` (not in the recent list), `recent_tag_invalid`, `recent_meta_unsupported`,
/// `recent_meta_unreadable` or `recent_write_failed`.
pub fn set_tags(path: &Path, tags: &[String]) -> Result<Vec<String>, MetaError> {
    let recent = find_recent(path).ok_or_else(|| {
        MetaError::new(
            "recent_not_found",
            format!("{} is not a recent project", path.display()),
        )
    })?;
    let tags = normalize_tags(tags)?;
    let mut meta = load_meta()?;
    meta.projects
        .entry(recent.display().to_string())
        .or_default()
        .tags = tags.clone();
    save_meta(&meta)?;
    Ok(tags)
}

/// Takes `path` off the recent list (the project folder is untouched) and forgets its metadata.
/// Returns whether it was listed.
///
/// # Errors
///
/// `recent_meta_unsupported`, `recent_meta_unreadable` (the list is left as it was too) or
/// `recent_write_failed`.
pub fn remove_recent(path: &Path) -> Result<bool, MetaError> {
    let Some(recent) = find_recent(path) else {
        return Ok(false);
    };
    let mut meta = load_meta()?;
    meta.projects.remove(&recent.display().to_string());
    let list: Vec<PathBuf> = load_recent_list().into_iter().filter(|p| *p != recent).collect();
    crate::project::write_recents(&list).map_err(|err| MetaError::new("recent_write_failed", err))?;
    save_meta(&meta)?;
    Ok(true)
}

/// Pins or unpins the recent project `path`. Returns the new state.
///
/// # Errors
///
/// `recent_not_found` (not in the recent list), `recent_meta_unsupported`, `recent_meta_unreadable`
/// or `recent_write_failed`.
pub fn set_pinned(path: &Path, pinned: bool) -> Result<bool, MetaError> {
    let recent = find_recent(path).ok_or_else(|| {
        MetaError::new(
            "recent_not_found",
            format!("{} is not a recent project", path.display()),
        )
    })?;
    let mut meta = load_meta()?;
    meta.projects
        .entry(recent.display().to_string())
        .or_default()
        .pinned = pinned;
    save_meta(&meta)?;
    Ok(pinned)
}

/// The paths of the pinned projects, as written in the recent list. An unreadable sidecar has none.
#[must_use]
pub fn pinned_paths() -> Vec<String> {
    load_meta()
        .unwrap_or_default()
        .projects
        .into_iter()
        .filter(|(_, meta)| meta.pinned)
        .map(|(path, _)| path)
        .collect()
}

/// Takes every project whose folder is gone off the recent list (the browser's Remove missing
/// projects) and drops their metadata from the sidecar in the same step. Returns the removed paths.
///
/// # Errors
///
/// As [`remove_recent`]. An unreadable sidecar leaves both files as they were; a failed sidecar
/// write leaves the list pruned and the sidecar as it was.
pub fn remove_missing() -> Result<Vec<PathBuf>, MetaError> {
    let (kept, removed): (Vec<PathBuf>, Vec<PathBuf>) = load_recent_list()
        .into_iter()
        .partition(|path| regia_core::brand::is_project_root(path));
    if removed.is_empty() {
        return Ok(removed);
    }
    // Read the sidecar first: an unreadable one leaves the list as it was too.
    let mut meta = load_meta()?;
    crate::project::write_recents(&kept).map_err(|err| MetaError::new("recent_write_failed", err))?;
    // The sidecar keeps only what the list still names, so no entry of a removed project (or
    // one left by an older build) outlives it.
    let listed: std::collections::BTreeSet<String> =
        kept.iter().map(|path| path.display().to_string()).collect();
    meta.projects.retain(|key, _| listed.contains(key));
    save_meta(&meta)?;
    Ok(removed)
}

/// One row of the browser's list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecentEntry {
    /// The project root.
    pub path: PathBuf,
    /// `[project] name` from the manifest, else the folder name.
    pub name: String,
    /// The user's tags.
    pub tags: Vec<String>,
    /// Last opened, Unix seconds.
    pub last_opened: Option<u64>,
    /// The engine version that last opened it.
    pub engine_version: Option<String>,
    /// The picture the row shows ([`thumbnail_source`]).
    pub thumbnail: Option<PathBuf>,
    /// The folder is gone or holds no project manifest: the row is marked and does not open.
    pub missing: bool,
    /// Pinned: listed above the unpinned projects.
    pub pinned: bool,
}

/// `[project] name` of a project's manifest.
fn manifest_name(root: &Path) -> Option<String> {
    let text = std::fs::read_to_string(regia_core::brand::project_manifest(root)?).ok()?;
    let value: toml::Value = toml::from_str(&text).ok()?;
    value
        .get("project")?
        .get("name")?
        .as_str()
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
}

/// The recent projects with their metadata: pinned ones first, each group newest first. Projects
/// whose folder is gone are included and marked [`RecentEntry::missing`].
#[must_use]
pub fn entries() -> Vec<RecentEntry> {
    let _span = tracing::debug_span!("recent_entries").entered();
    let meta = load_meta().unwrap_or_default();
    let mut rows: Vec<RecentEntry> = load_recent_list()
        .into_iter()
        .map(|path| {
            let kept = meta.projects.get(&path.display().to_string());
            let name = manifest_name(&path).unwrap_or_else(|| {
                path.file_name().map_or_else(
                    || path.display().to_string(),
                    |n| n.to_string_lossy().into_owned(),
                )
            });
            RecentEntry {
                name,
                tags: kept.map(|m| m.tags.clone()).unwrap_or_default(),
                last_opened: kept.map(|m| m.last_opened).filter(|t| *t > 0),
                engine_version: kept.map(|m| m.engine_version.clone()).filter(|v| !v.is_empty()),
                thumbnail: thumbnail_source(&path),
                missing: !regia_core::brand::is_project_root(&path),
                pinned: kept.is_some_and(|m| m.pinned),
                path,
            }
        })
        .collect();
    // A stable sort: the pinned rows move up and both groups keep the list's newest-first order.
    rows.sort_by_key(|row| !row.pinned);
    rows
}

/// Every tag in use, sorted.
#[must_use]
pub fn all_tags(entries: &[RecentEntry]) -> Vec<String> {
    let set: std::collections::BTreeSet<&String> = entries.iter().flat_map(|e| e.tags.iter()).collect();
    set.into_iter().cloned().collect()
}

/// A parsed search: words that must appear in the name or path, and tags the project must hold.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Filter {
    /// Lowercase words; each must be a substring of the name or the path.
    pub words: Vec<String>,
    /// Lowercase tags; the project must hold every one.
    pub tags: Vec<String>,
}

impl Filter {
    /// Parses a search box: whitespace-separated terms; `tag:name` requires a tag, any other term
    /// is a word. `extra_tags` are the tags chosen by the chips.
    #[must_use]
    pub fn parse(query: &str, extra_tags: &[String]) -> Self {
        let mut filter = Self::default();
        for term in query.split_whitespace() {
            let lower = term.to_lowercase();
            if let Some(tag) = lower.strip_prefix("tag:") {
                if !tag.is_empty() {
                    filter.tags.push(tag.to_owned());
                }
            } else {
                filter.words.push(lower);
            }
        }
        filter.tags.extend(extra_tags.iter().map(|t| t.to_lowercase()));
        filter
    }

    /// Whether `entry` passes.
    #[must_use]
    pub fn matches(&self, entry: &RecentEntry) -> bool {
        let haystack = format!("{} {}", entry.name, entry.path.display()).to_lowercase();
        self.words.iter().all(|word| haystack.contains(word))
            && self.tags.iter().all(|tag| entry.tags.iter().any(|t| t == tag))
    }
}

/// The entries that pass `filter`, in order.
#[must_use]
pub fn filtered(entries: &[RecentEntry], filter: &Filter) -> Vec<RecentEntry> {
    entries.iter().filter(|e| filter.matches(e)).cloned().collect()
}

// ---------------------------------------------------------------------------------------------
// Thumbnails
// ---------------------------------------------------------------------------------------------

/// File name of the viewport capture saved when a project closes, under the project state
/// directory.
pub const VIEWPORT_THUMBNAIL: &str = "project_thumbnail.png";

/// The picture a project's row shows: the manifest's `[project] icon` (a path under the project),
/// else `icon.png` at the root, else the last viewport capture the editor saved at close
/// ([`save_viewport_thumbnail`]). `None` when none exists.
#[must_use]
pub fn thumbnail_source(root: &Path) -> Option<PathBuf> {
    let icon = regia_core::brand::project_manifest(root)
        .and_then(|manifest| std::fs::read_to_string(manifest).ok())
        .and_then(|text| toml::from_str::<toml::Value>(&text).ok())
        .and_then(|value| value.get("project")?.get("icon")?.as_str().map(str::to_owned));
    let named = icon.filter(|rel| {
        !Path::new(rel)
            .components()
            .any(|part| !matches!(part, std::path::Component::Normal(_)))
    });
    [
        named.map(|rel| root.join(rel)),
        Some(root.join("icon.png")),
        Some(regia_core::brand::project_state_dir(root).join(VIEWPORT_THUMBNAIL)),
    ]
    .into_iter()
    .flatten()
    .find(|path| path.is_file())
}

/// Side of the stored viewport capture, pixels.
pub const THUMBNAIL_PX: u32 = 128;

/// Saves a viewport capture as the project's thumbnail (a [`THUMBNAIL_PX`] square, aspect kept,
/// atomic write). The shell calls it with the last viewport frame when a project closes.
///
/// # Errors
///
/// The picture is empty or the file cannot be written.
pub fn save_viewport_thumbnail(root: &Path, width: u32, height: u32, rgba: &[u8]) -> Result<PathBuf, String> {
    use image::ImageEncoder as _;
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4));
    if width == 0 || height == 0 || expected != Some(rgba.len()) {
        return Err(format!(
            "a {width}x{height} RGBA picture needs {expected:?} bytes"
        ));
    }
    let source = image::RgbaImage::from_raw(width, height, rgba.to_vec())
        .ok_or_else(|| "the picture does not fit its size".to_owned())?;
    let (fit_w, fit_h) = crate::thumb_cache::fit_size(width, height, THUMBNAIL_PX);
    let small = image::imageops::thumbnail(&source, fit_w, fit_h);
    let mut bytes = Vec::new();
    image::codecs::png::PngEncoder::new(&mut bytes)
        .write_image(small.as_raw(), fit_w, fit_h, image::ExtendedColorType::Rgba8)
        .map_err(|err| format!("png encode: {err}"))?;
    let file = regia_core::brand::project_state_dir(root).join(VIEWPORT_THUMBNAIL);
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir).map_err(|err| format!("{}: {err}", dir.display()))?;
    }
    crate::atomic_write::write_atomic(&file, &bytes)?;
    Ok(file)
}

// ---------------------------------------------------------------------------------------------
// Dates
// ---------------------------------------------------------------------------------------------

/// `YYYY-MM-DD` (UTC) of Unix seconds. Civil-from-days conversion of the proleptic Gregorian
/// calendar (public-domain algorithm, `docs/provenance.md`).
#[must_use]
pub fn format_date(unix_secs: u64) -> String {
    let days = i64::try_from(unix_secs / 86_400).unwrap_or(0);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

// ---------------------------------------------------------------------------------------------
// Show in file manager
// ---------------------------------------------------------------------------------------------

/// The program that shows a folder in the OS file manager.
#[must_use]
pub fn file_manager_program() -> &'static str {
    if cfg!(windows) {
        "explorer"
    } else if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    }
}

/// Shows `path` in the OS file manager. Failure is logged, not an error.
pub fn show_in_file_manager(path: &Path) {
    if regia_core::program::command_at(file_manager_program())
        .arg(path)
        .spawn()
        .is_err()
    {
        tracing::warn!(target: "regia_editor", "cannot open a file manager at {}", path.display());
    }
}

// ---------------------------------------------------------------------------------------------
// Sorting, names, duplicates and folder scans
// ---------------------------------------------------------------------------------------------

/// How the browser orders the projects. Pinned projects always come first.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum SortOrder {
    /// The recent list's own order: most recently opened first.
    #[default]
    LastOpened,
    /// By project name, ignoring case.
    Name,
    /// By folder path.
    Path,
}

impl SortOrder {
    /// Every order, as the Sort menu lists them.
    pub const ALL: [Self; 3] = [Self::LastOpened, Self::Name, Self::Path];

    /// The order's name in the Sort menu.
    #[must_use]
    pub fn label(self) -> String {
        match self {
            Self::LastOpened => tr!("ed-recent-meta-sort-last-opened", "Last opened"),
            Self::Name => tr!("ed-recent-meta-sort-name", "Name"),
            Self::Path => tr!("ed-recent-meta-sort-path", "Path"),
        }
    }
}

/// Orders `rows` by `order` with the pinned projects first. The sort is stable, so rows that
/// compare equal keep the recent list's newest-first order.
pub fn sort_entries(rows: &mut [RecentEntry], order: SortOrder) {
    match order {
        SortOrder::LastOpened => rows.sort_by_key(|row| !row.pinned),
        SortOrder::Name => rows.sort_by_cached_key(|row| (!row.pinned, row.name.to_lowercase())),
        SortOrder::Path => rows.sort_by(|a, b| (!a.pinned).cmp(&!b.pinned).then_with(|| a.path.cmp(&b.path))),
    }
}

/// `text` shortened to at most `max_chars` characters by replacing its middle with `…`, so both
/// the start of a path and its last folder stay readable. The end keeps the larger half.
#[must_use]
pub fn middle_ellipsis(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_owned();
    }
    if max_chars == 0 {
        return String::new();
    }
    let keep = max_chars - 1;
    let tail = keep.div_ceil(2);
    let head = keep - tail;
    let start: String = text.chars().take(head).collect();
    let end: String = text.chars().skip(count - tail).collect();
    format!("{start}…{end}")
}

/// Longest project name the browser's Rename accepts, in characters.
pub const MAX_NAME_LEN: usize = 64;

/// `manifest` (a `Regia.toml`) with `[project] name` set to `name`: the existing `name` line is
/// replaced in place, or a new one is added at the end of the `[project]` table. Every other line,
/// comments included, is kept as written. `None` when the manifest has no `[project]` table.
#[must_use]
pub fn with_project_name(manifest: &str, name: &str) -> Option<String> {
    let quoted = toml::Value::String(name.to_owned()).to_string();
    let mut out = String::with_capacity(manifest.len() + quoted.len());
    let mut in_project = false;
    let mut seen_project = false;
    let mut done = false;
    for line in manifest.split_inclusive('\n') {
        let trimmed = line.trim_start();
        if trimmed.starts_with('[') {
            if in_project && !done {
                out.push_str(&format!("name = {quoted}\n"));
                done = true;
            }
            let header = trimmed.split('#').next().unwrap_or_default().trim();
            in_project = header == "[project]";
            seen_project |= in_project;
        } else if in_project && !done {
            let key = trimmed.split('=').next().unwrap_or_default().trim();
            if trimmed.contains('=') && (key == "name" || key == "\"name\"") {
                let ending = if line.ends_with("\r\n") {
                    "\r\n"
                } else if line.ends_with('\n') {
                    "\n"
                } else {
                    ""
                };
                let indent = &line[..line.len() - trimmed.len()];
                out.push_str(&format!("{indent}name = {quoted}{ending}"));
                done = true;
                continue;
            }
        }
        out.push_str(line);
    }
    if in_project && !done {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&format!("name = {quoted}\n"));
        done = true;
    }
    (seen_project && done).then_some(out)
}

/// Renames the project at `root`: writes `name` (trimmed) to `[project] name` in its manifest.
/// The folder keeps its name. Returns the name written.
///
/// # Errors
///
/// `recent_rename_invalid` for an empty name, one over [`MAX_NAME_LEN`] characters or one holding
/// a control character; `recent_rename_failed` when the manifest is missing, has no `[project]`
/// table, does not parse after the edit or cannot be written (it is left as it was).
pub fn rename_project(root: &Path, name: &str) -> Result<String, MetaError> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > MAX_NAME_LEN || name.chars().any(char::is_control) {
        return Err(MetaError::new(
            "recent_rename_invalid",
            format!("a project name is 1 to {MAX_NAME_LEN} characters with no control characters"),
        ));
    }
    let manifest = regia_core::brand::project_manifest(root).ok_or_else(|| {
        MetaError::new(
            "recent_rename_failed",
            format!("{} has no project manifest", root.display()),
        )
    })?;
    let failed = |message: String| MetaError::new("recent_rename_failed", message);
    let text =
        std::fs::read_to_string(&manifest).map_err(|err| failed(format!("{}: {err}", manifest.display())))?;
    let edited = with_project_name(&text, name)
        .ok_or_else(|| failed(format!("{} has no [project] table", manifest.display())))?;
    // The edit is line based, so check the result reads back with the new name before writing.
    let parsed: toml::Value = toml::from_str(&edited).map_err(|err| {
        failed(format!(
            "{} would not parse after the rename: {err}",
            manifest.display()
        ))
    })?;
    if parsed
        .get("project")
        .and_then(|p| p.get("name"))
        .and_then(toml::Value::as_str)
        != Some(name)
    {
        return Err(failed(format!(
            "{} keeps its name in a form the editor cannot change; edit it by hand",
            manifest.display()
        )));
    }
    crate::atomic_write::write_atomic(&manifest, edited.as_bytes())
        .map_err(|err| failed(format!("{}: {err}", manifest.display())))?;
    Ok(name.to_owned())
}

/// The first free sibling folder for a copy of `root`: `<folder>-copy`, then `<folder>-copy-2`
/// and up. `None` when `root` has no parent or 99 copies exist.
#[must_use]
pub fn copy_destination(root: &Path) -> Option<PathBuf> {
    let folder = root.file_name()?.to_string_lossy().into_owned();
    let parent = root.parent()?;
    (1..100)
        .map(|n| {
            if n == 1 {
                parent.join(format!("{folder}-copy"))
            } else {
                parent.join(format!("{folder}-copy-{n}"))
            }
        })
        .find(|dest| regia_templates::project_dir_is_free(dest))
}

/// The browser's Duplicate: copies the project at `root` (source files only,
/// [`crate::project::duplicate_project`]) to [`copy_destination`], names the copy `<name> copy`
/// and lists it at the top of the recent list. Returns the new project's root.
///
/// # Errors
///
/// `recent_duplicate_failed` when no free folder is left or the copy fails (no half copy is left
/// behind), or a recent-list write error (`recent_write_failed`).
pub fn duplicate_recent(root: &Path) -> Result<PathBuf, MetaError> {
    let dest = copy_destination(root).ok_or_else(|| {
        MetaError::new(
            "recent_duplicate_failed",
            format!("no free folder beside {} for a copy", root.display()),
        )
    })?;
    crate::project::duplicate_project(root, &dest)
        .map_err(|err| MetaError::new("recent_duplicate_failed", err.message))?;
    let name = manifest_name(&dest).unwrap_or_else(|| {
        dest.file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned())
    });
    let copy_name: String = format!("{name} copy").chars().take(MAX_NAME_LEN).collect();
    if let Err(err) = rename_project(&dest, &copy_name) {
        tracing::warn!(target: "regia_editor", "{}", err.message);
    }
    let mut list = load_recent_list();
    list.retain(|path| *path != dest);
    list.insert(0, dest.clone());
    list.truncate(crate::project::RECENT_LIST_MAX);
    crate::project::write_recents(&list).map_err(|err| MetaError::new("recent_write_failed", err))?;
    Ok(dest)
}

/// How many folder levels below the chosen folder Scan folder looks for projects.
pub const SCAN_DEPTH: usize = 2;

/// The project roots at `dir` and up to `depth` levels below it, sorted. Hidden folders and build
/// output (`target`, `build`, `dist`) are not entered, and neither is a project's own tree.
#[must_use]
pub fn find_projects(dir: &Path, depth: usize) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![(dir.to_path_buf(), 0usize)];
    while let Some((at, level)) = stack.pop() {
        if regia_core::brand::is_project_root(&at) {
            found.push(at);
            continue;
        }
        if level == depth {
            continue;
        }
        let Ok(read) = std::fs::read_dir(&at) else {
            continue;
        };
        for entry in read.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let skip = name.starts_with('.') || crate::project::COPY_SKIP_ROOT_DIRS.contains(&name.as_str());
            if !skip && entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                stack.push((entry.path(), level + 1));
            }
        }
    }
    found.sort();
    found
}

/// The browser's Scan folder: adds every project [`find_projects`] finds under `dir` (to
/// [`SCAN_DEPTH`]) to the end of the recent list, skipping listed ones, up to the list's
/// [`crate::project::RECENT_LIST_MAX`] entries. Returns the projects added.
///
/// # Errors
///
/// `recent_scan_failed` when `dir` is not a folder, or a recent-list write error
/// (`recent_write_failed`).
pub fn add_scanned(dir: &Path) -> Result<Vec<PathBuf>, MetaError> {
    if !dir.is_dir() {
        return Err(MetaError::new(
            "recent_scan_failed",
            format!("{} is not a folder", dir.display()),
        ));
    }
    let mut list = load_recent_list();
    let room = crate::project::RECENT_LIST_MAX.saturating_sub(list.len());
    let added: Vec<PathBuf> = find_projects(dir, SCAN_DEPTH)
        .into_iter()
        .filter(|path| !list.contains(path))
        .take(room)
        .collect();
    if added.is_empty() {
        return Ok(added);
    }
    list.extend(added.iter().cloned());
    crate::project::write_recents(&list).map_err(|err| MetaError::new("recent_write_failed", err))?;
    Ok(added)
}

// ---------------------------------------------------------------------------------------------
// Browser list UI
// ---------------------------------------------------------------------------------------------

/// What the browser's list asked for. The project browser turns it into a
/// [`crate::project::BrowserAction`] or opens one of its dialogs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecentAction {
    /// Open this project.
    Open(PathBuf),
    /// Open this project and run it as a desktop build.
    Run(PathBuf),
    /// Show the New project dialog (the empty list's button).
    NewProject,
    /// Pick a project folder to open (the empty list's button).
    Import,
}

/// The list's per-window state, kept in egui's memory so the browser's public state is unchanged.
#[derive(Debug, Clone, Default)]
struct ListUi {
    query: String,
    sort: SortOrder,
    tags: Vec<String>,
    selected: Option<PathBuf>,
    tag_input: String,
    /// The new name being typed for the selected project; `None` when not renaming.
    rename: Option<String>,
    /// The frame whose one-shot action (tag chip, pin, reveal, duplicate) already ran: egui can run
    /// the browser twice a frame, and the second pass reads the state the first one wrote.
    acted_frame: u64,
    status: Option<(crate::controls::BannerKind, String)>,
}

impl ListUi {
    /// Whether a one-shot action may run this frame; marks the frame used.
    fn once(&mut self, frame: u64) -> bool {
        let first = self.acted_frame != frame;
        self.acted_frame = frame;
        first
    }
}

fn list_id() -> egui::Id {
    egui::Id::new("project-browser-list")
}

fn search_id() -> egui::Id {
    egui::Id::new("project-browser-search")
}

fn load_list(ctx: &egui::Context) -> ListUi {
    ctx.data(|d| d.get_temp::<ListUi>(list_id())).unwrap_or_default()
}

fn store_list(ctx: &egui::Context, state: ListUi) {
    ctx.data_mut(|d| d.insert_temp(list_id(), state));
}

/// Shows `text` in the list's status banner (the browser's Scan folder and Import results).
pub(crate) fn set_list_status(ctx: &egui::Context, kind: crate::controls::BannerKind, text: String) {
    let mut state = load_list(ctx);
    state.status = (!text.is_empty()).then_some((kind, text));
    store_list(ctx, state);
    ctx.request_repaint();
}

/// Height of one project row, in points.
const ROW_HEIGHT: f32 = 52.0;

/// Edge of a row's thumbnail or monogram tile, in points.
const THUMB_POINTS: f32 = 36.0;

/// Width of the selected project's action column, in points.
const ACTION_COLUMN_WIDTH: f32 = 260.0;

/// The browser toolbar's search box and Sort menu. The search takes words matched against the
/// name and path, and `tag:name` terms; Enter in it opens the highlighted project.
pub fn search_bar(ui: &mut egui::Ui) {
    let mut state = load_list(ui.ctx());
    let tokens = crate::theme::ui_tokens(ui.ctx());
    let hint = tr!(
        "ed-recent-meta-search-projects-or-tag-name",
        "Search projects, or tag:name"
    );
    let search = ui.add(
        crate::controls::floor_singleline(ui, &mut state.query)
            .id(search_id())
            .hint_text(egui::RichText::new(hint).color(tokens.muted))
            .desired_width(240.0),
    );
    crate::a11y_audit::name(
        search,
        egui::WidgetType::TextEdit,
        &tr!("ed-recent-meta-search-recent-projects", "Search recent projects"),
    );
    let sort = egui::ComboBox::from_id_salt("project-browser-sort")
        .selected_text(state.sort.label())
        .show_ui(ui, |ui| {
            for order in SortOrder::ALL {
                ui.selectable_value(&mut state.sort, order, order.label());
            }
        });
    crate::a11y_audit::name(
        sort.response,
        egui::WidgetType::ComboBox,
        &tr!("ed-recent-meta-sort-projects", "Sort projects"),
    );
    store_list(ui.ctx(), state);
}

/// What one frame of the list asked to change; applied after drawing.
#[derive(Default)]
struct Edits {
    remove: Option<PathBuf>,
    pin: Option<(PathBuf, bool)>,
    retag: Option<(PathBuf, Vec<String>)>,
    rename: Option<(PathBuf, String)>,
    duplicate: Option<PathBuf>,
    clear_missing: bool,
}

/// The browser's project list: a missing-projects notice, tag chips, and one compact row per
/// project (favorite star, thumbnail or monogram, name, middle-shortened path, last opened and
/// engine version), with the selected project's actions in a column on the right (Open, Run,
/// Rename, Duplicate, Show in file manager, Pin, Remove from list, tags). A click selects a row,
/// a double click or Enter opens it, and its context menu repeats the common actions. A project
/// whose folder is gone is marked Missing and does not open; Remove missing projects takes all of
/// them off the list. With no projects it shows New project and Import. Keys: Up and Down move
/// the highlighted row, Enter opens it (from the search box or when nothing else has focus).
pub fn recent_section(ui: &mut egui::Ui) -> Option<RecentAction> {
    let _span = tracing::debug_span!("recent_section").entered();
    let ctx = ui.ctx().clone();
    let mut state = load_list(&ctx);
    let frame = ctx.cumulative_frame_nr();
    let tokens = crate::theme::ui_tokens(&ctx);
    let mut all = entries();
    let mut action = None;
    if all.is_empty() {
        state.selected = None;
        status_banner(ui, &state);
        action = empty_state(ui);
        store_list(&ctx, state);
        return action;
    }
    sort_entries(&mut all, state.sort);
    let tags = all_tags(&all);
    // A chosen tag whose last project lost it must not filter everything away.
    state.tags.retain(|t| tags.contains(t));
    let filter = Filter::parse(&state.query, &state.tags);
    let shown = filtered(&all, &filter);
    if state
        .selected
        .as_ref()
        .is_some_and(|sel| !all.iter().any(|entry| entry.path == *sel))
    {
        state.selected = None;
        state.rename = None;
    }

    // Keyboard: Up and Down move the highlight; Enter opens it.
    let nothing_focused = ctx.memory(|m| m.focused().is_none());
    let search_focused = ctx.memory(|m| m.has_focus(search_id()));
    let (steps, enter) = ctx.input_mut(|input| {
        (
            crate::level_templates::arrow_steps(input),
            input.key_pressed(egui::Key::Enter),
        )
    });
    let at = shown
        .iter()
        .position(|entry| state.selected.as_ref() == Some(&entry.path));
    if steps != 0 && !shown.is_empty() {
        let last = shown.len() as i64 - 1;
        let from = at.map_or(if steps > 0 { -1 } else { last + 1 }, |i| i as i64);
        let next = (from + i64::from(steps)).clamp(0, last) as usize;
        if state.selected.as_ref() != Some(&shown[next].path) {
            state.rename = None;
        }
        state.selected = Some(shown[next].path.clone());
    }
    if enter
        && (search_focused || nothing_focused)
        && let Some(entry) = shown
            .iter()
            .find(|entry| state.selected.as_ref() == Some(&entry.path))
        && !entry.missing
    {
        // The Enter is used up here: the upgrade dialog an older project opens must not see it.
        ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Enter));
        action = Some(RecentAction::Open(entry.path.clone()));
    }

    let missing = all.iter().filter(|entry| entry.missing).count();
    let mut edits = Edits::default();
    let selected_entry = state
        .selected
        .as_ref()
        .and_then(|sel| all.iter().find(|entry| entry.path == *sel))
        .cloned();
    if let Some(entry) = &selected_entry {
        egui::Panel::right("project-browser-actions")
            .resizable(false)
            .exact_size(ACTION_COLUMN_WIDTH)
            .frame(
                egui::Frame::new()
                    .fill(tokens.panel)
                    .inner_margin(egui::Margin::same(16)),
            )
            .show(ui, |ui| {
                if let Some(chosen) = action_column(ui, &mut state, entry, missing, frame, &mut edits) {
                    action = Some(chosen);
                }
            });
    }

    if missing > 0 {
        // One line above the list, so a list of nothing but gone folders is cleared in one click.
        missing_notice(ui, missing, all.len(), &mut edits);
    }
    if !tags.is_empty() {
        ui.horizontal_wrapped(|ui| {
            ui.label(egui::RichText::new(tr!("ed-recent-meta-tags", "Tags")).color(tokens.muted));
            for tag in &tags {
                let on = state.tags.contains(tag);
                let chip = ui.selectable_label(on, format!("#{tag}"));
                let chip = crate::a11y_audit::name(
                    chip,
                    egui::WidgetType::Button,
                    &tr!(
                        "ed-recent-meta-filter-by-tag",
                        "Filter by tag { $tag }",
                        tag = tag
                    ),
                );
                if chip.clicked() && state.once(frame) {
                    if on {
                        state.tags.retain(|t| t != tag);
                    } else {
                        state.tags.push(tag.clone());
                    }
                }
            }
        });
        ui.add_space(4.0);
    }
    status_banner(ui, &state);
    if shown.is_empty() {
        ui.label(
            egui::RichText::new(tr!("ed-recent-meta-no-project-matches", "No project matches."))
                .color(tokens.muted),
        );
    }
    // The rows fill the height left below the notice and chips and scroll. Rows are one height,
    // so only the rows in view are laid out.
    let row_count = shown.len();
    let mut scroll = egui::ScrollArea::vertical()
        .id_salt("project-browser-rows")
        .auto_shrink([false, false]);
    if steps != 0
        && let Some(index) = shown
            .iter()
            .position(|entry| state.selected.as_ref() == Some(&entry.path))
    {
        // A keyboard step brings the newly highlighted row into view.
        let spacing = ui.spacing().item_spacing.y;
        let top = index as f32 * (ROW_HEIGHT + spacing);
        let view = ui.available_height();
        let offset = ctx
            .data(|d| d.get_temp::<f32>(egui::Id::new("project-browser-rows-offset")))
            .unwrap_or(0.0);
        if top < offset {
            scroll = scroll.vertical_scroll_offset(top);
        } else if top + ROW_HEIGHT > offset + view {
            scroll = scroll.vertical_scroll_offset(top + ROW_HEIGHT - view);
        }
    }
    let output = scroll.show_rows(ui, ROW_HEIGHT, row_count, |ui, range| {
        for entry in &shown[range] {
            let selected = state.selected.as_ref() == Some(&entry.path);
            let row = project_row(ui, entry, selected, frame, &mut state, &mut edits);
            if let Some(chosen) = row {
                action = Some(chosen);
            }
        }
    });
    ctx.data_mut(|d| {
        d.insert_temp(
            egui::Id::new("project-browser-rows-offset"),
            output.state.offset.y,
        );
    });

    let before = state.status.clone();
    apply_edits(&mut state, edits);
    if state.status != before {
        // The status banner is drawn above the rows, before this frame's actions ran.
        ctx.request_repaint();
    }
    store_list(&ctx, state);
    action
}

/// The list's status banner (a refused edit, or a Scan folder result), when there is one.
fn status_banner(ui: &mut egui::Ui, state: &ListUi) {
    if let Some((kind, text)) = &state.status {
        crate::controls::banner(ui, *kind, text);
        ui.add_space(6.0);
    }
}

/// The empty list: an icon, one sentence, and New project and Import.
fn empty_state(ui: &mut egui::Ui) -> Option<RecentAction> {
    let tokens = crate::theme::ui_tokens(ui.ctx());
    let mut action = None;
    ui.vertical_centered(|ui| {
        ui.add_space((ui.available_height() * 0.25).max(24.0));
        crate::icons::icon_tinted(ui, crate::icons::Icon::Project, 48.0, tokens.muted);
        ui.add_space(12.0);
        ui.label(
            egui::RichText::new(tr!("ed-recent-meta-no-recent-projects", "No recent projects."))
                .text_style(egui::TextStyle::Heading)
                .color(tokens.text),
        );
        ui.add_space(12.0);
        // A horizontal row spans the whole width, so the buttons are centered by a lead space
        // from the width they took on the previous pass (stored in memory; a change redraws).
        let width_id = ui.id().with("empty-state-buttons-width");
        let known = ui.ctx().data(|d| d.get_temp::<f32>(width_id));
        ui.horizontal(|ui| {
            ui.add_space(known.map_or(0.0, |w| ((ui.available_width() - w) / 2.0).max(0.0)));
            let new = crate::icons::icon_button(
                ui,
                crate::controls::ButtonKind::Primary,
                crate::icons::Icon::Plus,
                &tr!("ed-recent-meta-empty-new-project", "New project"),
            );
            if new.clicked() {
                action = Some(RecentAction::NewProject);
            }
            let import = crate::icons::icon_button(
                ui,
                crate::controls::ButtonKind::Secondary,
                crate::icons::Icon::Import,
                &tr!("ed-recent-meta-empty-import", "Import"),
            );
            if import.clicked() {
                action = Some(RecentAction::Import);
            }
            let width = import.rect.right() - new.rect.left();
            if known.is_none_or(|w| (w - width).abs() > 0.5) {
                ui.ctx().data_mut(|d| d.insert_temp(width_id, width));
                ui.ctx().request_repaint();
            }
        });
    });
    action
}

/// The warning above the list when some projects' folders are gone, with Remove missing projects.
fn missing_notice(ui: &mut egui::Ui, missing: usize, total: usize, edits: &mut Edits) {
    let notice = if missing == total {
        tr!(
            "ed-recent-meta-all-missing-notice",
            "None of your recent projects exist anymore."
        )
    } else {
        tr!(
            "ed-recent-meta-some-missing-notice",
            "{ $missing } of { $total } recent projects no longer exist.",
            missing = missing,
            total = total
        )
    };
    crate::controls::banner(ui, crate::controls::BannerKind::Warning, &notice);
    ui.add_space(4.0);
    if remove_missing_button(ui).clicked() {
        edits.clear_missing = true;
    }
    ui.add_space(6.0);
}

fn remove_missing_button(ui: &mut egui::Ui) -> egui::Response {
    let sweep = crate::icons::icon_button(
        ui,
        crate::controls::ButtonKind::Secondary,
        crate::icons::Icon::Trash,
        &tr!(
            "ed-recent-meta-remove-missing-projects",
            "Remove missing projects"
        ),
    );
    crate::a11y_audit::name(
        sweep,
        egui::WidgetType::Button,
        &tr!(
            "ed-recent-meta-remove-missing-projects-spoken",
            "Remove every missing project from the recent list"
        ),
    )
}

/// The font of a project's name: the heading face at body size, so names read as titles without
/// growing the row.
fn name_font(ui: &egui::Ui) -> egui::FontId {
    let style = ui.style();
    let body = egui::TextStyle::Body.resolve(style);
    let family = style
        .text_styles
        .get(&egui::TextStyle::Heading)
        .map_or(body.family, |font| font.family.clone());
    egui::FontId::new(body.size, family)
}

/// One compact project row, painted (not built from labels, so a click anywhere on it selects).
/// Returns what the row asked for.
fn project_row(
    ui: &mut egui::Ui,
    entry: &RecentEntry,
    selected: bool,
    frame: u64,
    state: &mut ListUi,
    edits: &mut Edits,
) -> Option<RecentAction> {
    let tokens = crate::theme::ui_tokens(ui.ctx());
    let width = ui.available_width();
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, ROW_HEIGHT), egui::Sense::click());
    let name = entry.name.clone();
    response
        .widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::SelectableLabel, true, selected, &name));
    let mut action = None;
    if ui.is_rect_visible(rect) {
        let radius = egui::CornerRadius::same(tokens.metrics.control_radius);
        let painter = ui.painter_at(rect);
        if selected {
            painter.rect_filled(rect, radius, tokens.signal.linear_multiply(0.18));
            painter.rect_stroke(
                rect,
                radius,
                egui::Stroke::new(1.0, tokens.signal),
                egui::StrokeKind::Inside,
            );
        } else if response.hovered() {
            painter.rect_filled(rect, radius, tokens.widgets.hover);
        }
        let mid = rect.center().y;
        let mut x = rect.left() + 40.0;
        // Thumbnail, else (or while a background thread decodes it) a monogram tile.
        let thumb = egui::Rect::from_min_size(
            egui::pos2(x, mid - THUMB_POINTS / 2.0),
            egui::vec2(THUMB_POINTS, THUMB_POINTS),
        );
        match entry
            .thumbnail
            .as_deref()
            .and_then(|src| crate::picture_loader::picture(ui.ctx(), src))
        {
            Some(texture) => {
                painter.image(
                    texture.id(),
                    thumb,
                    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                    egui::Color32::WHITE,
                );
            }
            None => {
                painter.rect_filled(thumb, radius, tokens.well);
                let initial = entry
                    .name
                    .chars()
                    .next()
                    .unwrap_or('?')
                    .to_uppercase()
                    .to_string();
                let font = egui::FontId::new(THUMB_POINTS * 0.5, name_font(ui).family);
                painter.text(
                    thumb.center(),
                    egui::Align2::CENTER_CENTER,
                    initial,
                    font,
                    tokens.muted,
                );
            }
        }
        x = thumb.right() + 12.0;
        // Right side: last opened and engine version, or the Missing badge.
        let caption = egui::TextStyle::Small.resolve(ui.style());
        let mut right = rect.right() - 12.0;
        let mut facts = Vec::new();
        if let Some(when) = entry.last_opened {
            facts.push(tr!(
                "ed-recent-meta-last-opened",
                "Last opened { $date }",
                date = format_date(when)
            ));
        }
        if let Some(version) = &entry.engine_version {
            facts.push(tr!(
                "ed-recent-meta-engine-version",
                "Engine { $version }",
                version = version.as_str()
            ));
        }
        if !facts.is_empty() {
            let shown = painter.text(
                egui::pos2(right, mid),
                egui::Align2::RIGHT_CENTER,
                facts.join(" · "),
                caption.clone(),
                tokens.muted,
            );
            right = shown.left() - 16.0;
        }
        if entry.missing {
            let shown = painter.text(
                egui::pos2(right, mid),
                egui::Align2::RIGHT_CENTER,
                tr!("ed-recent-meta-missing", "Missing"),
                caption.clone(),
                tokens.warn,
            );
            let icon_size = caption.size + 2.0;
            let icon_rect = egui::Rect::from_center_size(
                egui::pos2(shown.left() - 4.0 - icon_size / 2.0, mid),
                egui::vec2(icon_size, icon_size),
            );
            if let Some(texture) =
                crate::icons::texture(ui.ctx(), crate::icons::Icon::WarningBadge, icon_size, tokens.warn)
            {
                painter.image(
                    texture.id(),
                    icon_rect,
                    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                    egui::Color32::WHITE,
                );
            }
            right = icon_rect.left() - 16.0;
        }
        // Name above, path below in the monospace face, shortened in the middle to fit.
        let name_font = name_font(ui);
        let text_color = if entry.missing { tokens.muted } else { tokens.text };
        painter.text(
            egui::pos2(x, mid - 2.0),
            egui::Align2::LEFT_BOTTOM,
            &entry.name,
            name_font,
            text_color,
        );
        let mono = egui::TextStyle::Monospace.resolve(ui.style());
        let mono = egui::FontId::new(caption.size.max(mono.size - 1.0), mono.family);
        let glyph = ui.ctx().fonts_mut(|f| f.glyph_width(&mono, '0')).max(1.0);
        let max_chars = ((right - x) / glyph).floor().max(8.0) as usize;
        painter.text(
            egui::pos2(x, mid + 2.0),
            egui::Align2::LEFT_TOP,
            middle_ellipsis(&entry.path.display().to_string(), max_chars),
            mono,
            tokens.muted,
        );
    }
    // The favorite star, over the row's left edge (added after the row, so it takes the click).
    let star_rect = egui::Rect::from_center_size(
        egui::pos2(rect.left() + 20.0, rect.center().y),
        egui::vec2(24.0, 24.0),
    );
    let (icon, spoken) = if entry.pinned {
        (
            crate::icons::Icon::StarFilled,
            tr!(
                "ed-recent-meta-unpin-spoken",
                "Unpin { $name }",
                name = entry.name
            ),
        )
    } else {
        (
            crate::icons::Icon::Star,
            tr!(
                "ed-recent-meta-pin-spoken",
                "Pin { $name } to the top",
                name = entry.name
            ),
        )
    };
    let star_color = if entry.pinned { tokens.signal } else { tokens.muted };
    let star = ui.put(star_rect, |ui: &mut egui::Ui| {
        let size = 16.0;
        match crate::icons::image(ui.ctx(), icon, size, star_color) {
            Some(image) => ui.add(egui::Button::image(image).frame_when_inactive(false)),
            None => {
                ui.add(egui::Button::new(if entry.pinned { "★" } else { "☆" }).frame_when_inactive(false))
            }
        }
    });
    let star = crate::a11y_audit::name(star, egui::WidgetType::Button, &spoken);
    if star.clicked() && state.once(frame) {
        edits.pin = Some((entry.path.clone(), !entry.pinned));
    }
    if response.clicked() {
        if state.selected.as_ref() != Some(&entry.path) {
            state.rename = None;
        }
        state.selected = Some(entry.path.clone());
    }
    if response.double_clicked() && !entry.missing {
        action = Some(RecentAction::Open(entry.path.clone()));
    }
    response.context_menu(|ui| {
        if ui
            .add_enabled(
                !entry.missing,
                egui::Button::new(tr!("ed-recent-meta-open", "Open")),
            )
            .clicked()
        {
            action = Some(RecentAction::Open(entry.path.clone()));
            ui.close();
        }
        if ui
            .button(tr!("ed-recent-meta-show-in-file-manager", "Show in file manager"))
            .clicked()
        {
            if state.once(frame) {
                show_in_file_manager(&entry.path);
            }
            ui.close();
        }
        if ui
            .add_enabled(
                !entry.missing,
                egui::Button::new(tr!("ed-recent-meta-rename", "Rename")),
            )
            .clicked()
        {
            state.selected = Some(entry.path.clone());
            state.rename = Some(entry.name.clone());
            ui.close();
        }
        if ui
            .button(tr!("ed-recent-meta-remove-from-list", "Remove from list"))
            .clicked()
        {
            edits.remove = Some(entry.path.clone());
            ui.close();
        }
    });
    action
}

/// The selected project's column: name and path, then its actions and tags.
fn action_column(
    ui: &mut egui::Ui,
    state: &mut ListUi,
    entry: &RecentEntry,
    missing: usize,
    frame: u64,
    edits: &mut Edits,
) -> Option<RecentAction> {
    use crate::controls::ButtonKind;
    use crate::icons::{Icon, icon_button};
    let tokens = crate::theme::ui_tokens(ui.ctx());
    let mut action = None;
    egui::ScrollArea::vertical()
        .id_salt("project-browser-actions-scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.with_layout(egui::Layout::top_down_justified(egui::Align::LEFT), |ui| {
                ui.label(
                    egui::RichText::new(&entry.name)
                        .text_style(egui::TextStyle::Heading)
                        .color(tokens.strong),
                );
                ui.label(
                    egui::RichText::new(entry.path.display().to_string())
                        .monospace()
                        .color(tokens.muted),
                );
                ui.add_space(12.0);
                if entry.missing {
                    crate::controls::banner(
                        ui,
                        crate::controls::BannerKind::Warning,
                        &tr!(
                            "ed-recent-meta-folder-gone",
                            "This project's folder is gone. Remove it from the list, or restore the folder."
                        ),
                    );
                    ui.add_space(8.0);
                }
                ui.add_enabled_ui(!entry.missing, |ui| {
                    if icon_button(
                        ui,
                        ButtonKind::Primary,
                        Icon::Folder,
                        &tr!("ed-recent-meta-open", "Open"),
                    )
                    .clicked()
                    {
                        action = Some(RecentAction::Open(entry.path.clone()));
                    }
                    if icon_button(
                        ui,
                        ButtonKind::Secondary,
                        Icon::Play,
                        &tr!("ed-recent-meta-run", "Run"),
                    )
                    .clicked()
                    {
                        action = Some(RecentAction::Run(entry.path.clone()));
                    }
                });
                ui.add_space(8.0);
                match state.rename.as_mut() {
                    Some(typed) => {
                        let field = crate::controls::text_field(
                            ui,
                            typed,
                            &tr!("ed-recent-meta-project-name-hint", "Project name"),
                        );
                        let field = crate::a11y_audit::name(
                            field,
                            egui::WidgetType::TextEdit,
                            &tr!(
                                "ed-recent-meta-new-name-for",
                                "New name for { $name }",
                                name = entry.name
                            ),
                        );
                        // The field takes the keyboard when it opens, and back whenever nothing
                        // else holds it, so typing goes to the name being edited.
                        if ui.ctx().memory(|m| m.focused().is_none()) {
                            field.request_focus();
                        }
                        let submitted = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        let typed = typed.clone();
                        let (save, cancel) = ui
                            .horizontal(|ui| {
                                let save = crate::controls::button(
                                    ui,
                                    ButtonKind::Primary,
                                    &tr!("ed-recent-meta-save-name", "Save name"),
                                )
                                .clicked();
                                let cancel = crate::controls::button(
                                    ui,
                                    ButtonKind::Ghost,
                                    &tr!("ed-recent-meta-cancel-rename", "Cancel"),
                                )
                                .clicked();
                                (save, cancel)
                            })
                            .inner;
                        if (save || submitted) && state.once(frame) {
                            edits.rename = Some((entry.path.clone(), typed));
                        }
                        if cancel {
                            edits.rename = None;
                            state.rename = None;
                        }
                    }
                    None => {
                        ui.add_enabled_ui(!entry.missing, |ui| {
                            if icon_button(
                                ui,
                                ButtonKind::Ghost,
                                Icon::Edit,
                                &tr!("ed-recent-meta-rename", "Rename"),
                            )
                            .clicked()
                            {
                                state.rename = Some(entry.name.clone());
                            }
                        });
                    }
                }
                ui.add_enabled_ui(!entry.missing, |ui| {
                    if icon_button(
                        ui,
                        ButtonKind::Ghost,
                        Icon::Copy,
                        &tr!("ed-recent-meta-duplicate", "Duplicate"),
                    )
                    .clicked()
                        && state.once(frame)
                    {
                        edits.duplicate = Some(entry.path.clone());
                    }
                });
                let reveal = icon_button(
                    ui,
                    ButtonKind::Ghost,
                    Icon::External,
                    &tr!("ed-recent-meta-show-in-file-manager", "Show in file manager"),
                );
                let reveal = crate::a11y_audit::name(
                    reveal,
                    egui::WidgetType::Button,
                    &tr!(
                        "ed-recent-meta-show-in-file-manager-2",
                        "Show { $name } in file manager",
                        name = entry.name
                    ),
                );
                if reveal.clicked() && state.once(frame) {
                    show_in_file_manager(&entry.path);
                }
                let (pin_icon, pin_label, pin_spoken) = if entry.pinned {
                    (
                        Icon::StarFilled,
                        tr!("ed-recent-meta-unpin", "Unpin"),
                        tr!(
                            "ed-recent-meta-unpin-spoken",
                            "Unpin { $name }",
                            name = entry.name
                        ),
                    )
                } else {
                    (
                        Icon::Star,
                        tr!("ed-recent-meta-pin", "Pin"),
                        tr!(
                            "ed-recent-meta-pin-spoken",
                            "Pin { $name } to the top",
                            name = entry.name
                        ),
                    )
                };
                let pin = icon_button(ui, ButtonKind::Ghost, pin_icon, &pin_label);
                let pin = crate::a11y_audit::name(pin, egui::WidgetType::Button, &pin_spoken);
                if pin.clicked() && state.once(frame) {
                    edits.pin = Some((entry.path.clone(), !entry.pinned));
                }
                let gone = icon_button(
                    ui,
                    ButtonKind::Danger,
                    Icon::Trash,
                    &tr!("ed-recent-meta-remove-from-list", "Remove from list"),
                );
                let gone = crate::a11y_audit::name(
                    gone,
                    egui::WidgetType::Button,
                    &tr!(
                        "ed-recent-meta-remove-from-the-recent-list",
                        "Remove { $name } from the recent list",
                        name = entry.name
                    ),
                );
                if gone.clicked() {
                    edits.remove = Some(entry.path.clone());
                }
                if missing > 0 && remove_missing_button(ui).clicked() {
                    edits.clear_missing = true;
                }
                ui.add_space(16.0);
                tag_editor(ui, state, entry, edits);
            });
        });
    action
}

/// The selected project's Manage tags block: its tags with a remove button each, and a field to
/// add one.
fn tag_editor(ui: &mut egui::Ui, state: &mut ListUi, entry: &RecentEntry, edits: &mut Edits) {
    let tokens = crate::theme::ui_tokens(ui.ctx());
    ui.label(egui::RichText::new(tr!("ed-recent-meta-manage-tags", "Manage tags")).color(tokens.strong));
    ui.horizontal_wrapped(|ui| {
        for tag in &entry.tags {
            ui.label(egui::RichText::new(format!("#{tag}")).color(tokens.text));
            let drop = crate::icons::icon_only_button(
                ui,
                crate::controls::ButtonKind::Ghost,
                crate::icons::Icon::Close,
                &tr!(
                    "ed-recent-meta-remove-tag-from",
                    "Remove tag { $tag } from { $name }",
                    tag = tag,
                    name = entry.name
                ),
            );
            if drop.clicked() {
                let rest = entry.tags.iter().filter(|t| *t != tag).cloned().collect();
                edits.retag = Some((entry.path.clone(), rest));
            }
        }
    });
    let field = crate::controls::text_field(
        ui,
        &mut state.tag_input,
        &tr!("ed-recent-meta-add-a-tag", "Add a tag"),
    );
    let field = crate::a11y_audit::name(
        field,
        egui::WidgetType::TextEdit,
        &tr!(
            "ed-recent-meta-new-tag-for",
            "New tag for { $name }",
            name = entry.name
        ),
    );
    let add = crate::controls::button(
        ui,
        crate::controls::ButtonKind::Secondary,
        &tr!("ed-recent-meta-add-tag", "Add tag"),
    )
    .clicked()
        || (field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)));
    if add && !state.tag_input.trim().is_empty() {
        let mut next = entry.tags.clone();
        next.push(std::mem::take(&mut state.tag_input));
        edits.retag = Some((entry.path.clone(), next));
    }
}

/// Applies one frame's edits and records the outcome in the status banner.
fn apply_edits(state: &mut ListUi, edits: Edits) {
    use crate::controls::BannerKind;
    let fail = |state: &mut ListUi, err: MetaError| state.status = Some((BannerKind::Error, err.message));
    if let Some((path, tags)) = edits.retag {
        match set_tags(&path, &tags) {
            Ok(_) => state.status = None,
            Err(err) => fail(state, err),
        }
    }
    if let Some((path, on)) = edits.pin {
        match set_pinned(&path, on) {
            Ok(_) => state.status = None,
            Err(err) => fail(state, err),
        }
    }
    if let Some((path, name)) = edits.rename {
        match rename_project(&path, &name) {
            Ok(_) => {
                state.rename = None;
                state.status = None;
            }
            Err(err) => fail(state, err),
        }
    }
    if let Some(path) = edits.duplicate {
        match duplicate_recent(&path) {
            Ok(copy) => {
                state.status = Some((
                    BannerKind::Success,
                    tr!(
                        "ed-recent-meta-duplicated",
                        "Copied to { $path }",
                        path = copy.display().to_string()
                    ),
                ));
                state.selected = Some(copy);
            }
            Err(err) => fail(state, err),
        }
    }
    if edits.clear_missing {
        match remove_missing() {
            Ok(removed) => {
                if state.selected.as_ref().is_some_and(|sel| removed.contains(sel)) {
                    state.selected = None;
                }
                state.status = None;
            }
            Err(err) => fail(state, err),
        }
    }
    if let Some(path) = edits.remove {
        match remove_recent(&path) {
            Ok(_) => {
                if state.selected.as_ref() == Some(&path) {
                    state.selected = None;
                    state.rename = None;
                }
                state.status = None;
            }
            Err(err) => fail(state, err),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Agent protocol
// ---------------------------------------------------------------------------------------------

type Handler = fn(&mut World, &Value) -> Result<Value, RpcError>;

/// One project as an agent reads it: without its dates and metadata when it was last opened at or
/// before `cutoff` ([`clear_for_agents`]).
fn entry_json(entry: &RecentEntry, cutoff: u64) -> Value {
    let cleared = cutoff > 0 && entry.last_opened.unwrap_or(0) <= cutoff;
    let shown = !cleared;
    json!({
        "path": entry.path.display().to_string(),
        "name": entry.name,
        "tags": entry.tags,
        "last_opened": entry.last_opened.filter(|_| shown),
        "engine_version": entry.engine_version.as_ref().filter(|_| shown),
        "thumbnail": entry.thumbnail.as_ref().filter(|_| shown).map(|p| p.display().to_string()),
        "missing": entry.missing,
        "pinned": entry.pinned,
    })
}

/// `editor.recent_projects { query?, tag? }`: the recent projects, filtered like the browser.
///
/// # Errors
///
/// `query` or `tag` that is not a string.
pub fn recent_projects_json(params: &Value) -> Result<Value, RpcError> {
    let text = |key: &str| -> Result<Option<String>, RpcError> {
        match params.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(text)) => Ok(Some(text.clone())),
            Some(_) => Err(RpcError::invalid_params(format!("`{key}` must be a string"))),
        }
    };
    let query = text("query")?.unwrap_or_default();
    let tags: Vec<String> = text("tag")?.into_iter().collect();
    let all = entries();
    let shown = filtered(&all, &Filter::parse(&query, &tags));
    let cutoff = agent_cutoff(&load_meta().unwrap_or_default());
    Ok(json!({
        "projects": shown.iter().map(|e| e.path.display().to_string()).collect::<Vec<_>>(),
        "entries": shown.iter().map(|e| entry_json(e, cutoff)).collect::<Vec<_>>(),
        "tags": all_tags(&all),
    }))
}

/// `editor.recent_projects_edit { path, tags?, remove?, pinned?, rename?, duplicate?, scan? }`.
fn editor_recent_projects_edit(_world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let path = params
        .get("path")
        .and_then(Value::as_str)
        .filter(|p| !p.is_empty())
        .ok_or_else(|| RpcError::invalid_params("`path` (a recent project) is required"))?;
    let remove = match params.get("remove") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return Err(RpcError::invalid_params("`remove` must be a boolean")),
    };
    let tags = match params.get("tags") {
        None | Some(Value::Null) => None,
        Some(Value::Array(items)) => Some(
            items
                .iter()
                .map(|item| {
                    item.as_str()
                        .map(str::to_owned)
                        .ok_or_else(|| RpcError::invalid_params("`tags` holds strings"))
                })
                .collect::<Result<Vec<_>, _>>()?,
        ),
        Some(_) => return Err(RpcError::invalid_params("`tags` must be an array of strings")),
    };
    let pinned = match params.get("pinned") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(flag)) => Some(*flag),
        Some(_) => return Err(RpcError::invalid_params("`pinned` must be a boolean")),
    };
    let flag = |key: &str| -> Result<bool, RpcError> {
        match params.get(key) {
            None | Some(Value::Null) => Ok(false),
            Some(Value::Bool(flag)) => Ok(*flag),
            Some(_) => Err(RpcError::invalid_params(format!("`{key}` must be a boolean"))),
        }
    };
    let duplicate = flag("duplicate")?;
    let scan = flag("scan")?;
    let rename = match params.get("rename") {
        None | Some(Value::Null) => None,
        Some(Value::String(name)) => Some(name.clone()),
        Some(_) => return Err(RpcError::invalid_params("`rename` must be a string")),
    };
    if [
        remove,
        tags.is_some(),
        pinned.is_some(),
        rename.is_some(),
        duplicate,
        scan,
    ]
    .iter()
    .filter(|set| **set)
    .count()
        > 1
    {
        return Err(RpcError::invalid_params(
            "pass one of `tags`, `remove`, `pinned`, `rename`, `duplicate` or `scan`",
        ));
    }
    let path = Path::new(path);
    if scan {
        let added = add_scanned(path).map_err(|e| e.rpc())?;
        let added: Vec<String> = added.iter().map(|p| p.display().to_string()).collect();
        return Ok(json!({ "added": added }));
    }
    if (rename.is_some() || duplicate) && find_recent(path).is_none() {
        return Err(MetaError::new(
            "recent_not_found",
            format!("{} is not a recent project", path.display()),
        )
        .rpc());
    }
    if let Some(name) = rename {
        let name = rename_project(path, &name).map_err(|e| e.rpc())?;
        return Ok(json!({ "name": name }));
    }
    if duplicate {
        let copy = duplicate_recent(path).map_err(|e| e.rpc())?;
        return Ok(json!({ "copy": copy.display().to_string() }));
    }
    if let Some(pinned) = pinned {
        let pinned = set_pinned(path, pinned).map_err(|e| e.rpc())?;
        return Ok(json!({ "pinned": pinned }));
    }
    if remove {
        let removed = remove_recent(path).map_err(|e| e.rpc())?;
        if !removed {
            return Err(MetaError::new(
                "recent_not_found",
                format!("{} is not a recent project", path.display()),
            )
            .rpc());
        }
        return Ok(json!({ "removed": true }));
    }
    let tags = tags.ok_or_else(|| {
        RpcError::invalid_params(
            "pass `tags`, `remove: true`, `pinned`, `rename`, `duplicate: true` or `scan: true`",
        )
    })?;
    let tags = set_tags(path, &tags).map_err(|e| e.rpc())?;
    Ok(json!({ "tags": tags }))
}

/// The recent-project agent methods other than `editor.recent_projects` (which is in
/// `agent_ext`).
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.recent_projects_edit",
            tool: "recent_projects_edit",
            description: "Set the tags of a recent project, pin or unpin it, rename it, duplicate it, take it off the recent list (the folder is untouched), or add the projects found in a folder, as the project browser does.",
            params: &[
                ParamSchema {
                    name: "path",
                    kind: "string",
                    required: true,
                    description: "A project directory from editor.recent_projects.",
                },
                ParamSchema {
                    name: "tags",
                    kind: "array",
                    required: false,
                    description: "The project's whole tag list (lowercase, at most 16 tags of 32 characters); replaces the old list.",
                },
                ParamSchema {
                    name: "remove",
                    kind: "boolean",
                    required: false,
                    description: "true takes the project off the list (not with tags or pinned).",
                },
                ParamSchema {
                    name: "pinned",
                    kind: "boolean",
                    required: false,
                    description: "true lists the project above the unpinned ones and keeps it past the list's cap; false unpins it (not with tags or remove).",
                },
                ParamSchema {
                    name: "rename",
                    kind: "string",
                    required: false,
                    description: "New project name (1 to 64 characters) written to the manifest's [project] name; the folder keeps its name.",
                },
                ParamSchema {
                    name: "duplicate",
                    kind: "boolean",
                    required: false,
                    description: "true copies the project's source files to a free <folder>-copy folder beside it, names the copy \"<name> copy\" and lists it first.",
                },
                ParamSchema {
                    name: "scan",
                    kind: "boolean",
                    required: false,
                    description: "true treats path as a folder and adds the projects in it and up to two levels below to the end of the list.",
                },
            ],
            result: "{ tags }, { removed }, { pinned }, { name }, { copy } or { added }",
            mutating: true,
            permission: Permission::EditScene,
        },
        editor_recent_projects_edit as Handler,
    )]
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_core::brand::MANIFEST_FILE;

    fn entry(name: &str, path: &str, pinned: bool) -> RecentEntry {
        RecentEntry {
            path: PathBuf::from(path),
            name: name.to_owned(),
            tags: Vec::new(),
            last_opened: None,
            engine_version: None,
            thumbnail: None,
            missing: false,
            pinned,
        }
    }

    /// A clear hides what was opened before it from agents and leaves it to the person; a later open
    /// is listed whole again.
    #[test]
    fn a_clear_hides_dates_from_agents_until_the_next_open() {
        let dir = regia_test_utils::unique_temp_dir("recent-agent-clear");
        crate::project::set_recent_file_for_tests(dir.join("config/recent_projects.txt"));
        let root = dir.join("alpha");
        project_at(&root, "[project]\nname = \"alpha\"\n");
        crate::project::remember_recent(&root);
        let read = || recent_projects_json(&json!({})).expect("list")["entries"][0].clone();
        assert!(read()["last_opened"].is_u64(), "{}", read());

        clear_for_agents();
        let cleared = read();
        assert_eq!(cleared["name"], "alpha");
        for key in ["last_opened", "engine_version", "thumbnail"] {
            assert_eq!(cleared[key], Value::Null, "{key}");
        }
        assert!(entries()[0].last_opened.is_some(), "the person keeps the date");

        crate::project::remember_recent(&root);
        assert!(read()["last_opened"].is_u64(), "opened after the clear");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A clear that cannot be written hides an entry whose date is in the future as well (the clock
    /// was set back since), as a written clear does.
    #[test]
    fn a_clear_that_is_not_saved_hides_future_dates_too() {
        struct Reset(u64);
        impl Drop for Reset {
            fn drop(&mut self) {
                UNSAVED_CLEAR.store(self.0, Ordering::Relaxed);
            }
        }
        let dir = regia_test_utils::unique_temp_dir("recent-agent-unsaved-clear");
        crate::project::set_recent_file_for_tests(dir.join("config/recent_projects.txt"));
        let root = dir.join("alpha");
        project_at(&root, "[project]\nname = \"alpha\"\n");
        crate::project::remember_recent(&root);
        let mut meta = load_meta().expect("sidecar");
        for project in meta.projects.values_mut() {
            project.last_opened = now_secs() + 1_000_000;
        }
        save_meta(&meta).expect("future date");

        let _reset = Reset(UNSAVED_CLEAR.load(Ordering::Relaxed));
        clear_with(|_| Err(MetaError::new("recent_write_failed", "disk full")));
        assert_eq!(load_meta().expect("sidecar").agent_cleared_at, 0, "not saved");
        let entry = recent_projects_json(&json!({})).expect("list")["entries"][0].clone();
        for key in ["last_opened", "engine_version", "thumbnail"] {
            assert_eq!(entry[key], Value::Null, "{key}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn project_at(dir: &Path, manifest: &str) {
        std::fs::create_dir_all(dir).expect("write the fixture");
        std::fs::write(dir.join(MANIFEST_FILE), manifest).expect("write the fixture");
    }

    #[test]
    fn middle_ellipsis_keeps_both_ends() {
        assert_eq!(middle_ellipsis("short", 10), "short");
        assert_eq!(middle_ellipsis("abcdefghij", 10), "abcdefghij");
        assert_eq!(middle_ellipsis("abcdefghijk", 6), "ab…ijk");
        assert_eq!(middle_ellipsis("abcdefghijk", 5), "ab…jk");
        assert_eq!(middle_ellipsis("abcdef", 1), "…");
        assert_eq!(middle_ellipsis("abcdef", 0), "");
        assert_eq!(middle_ellipsis("/home/ü/projects/a/b/c", 10).chars().count(), 10);
    }

    #[test]
    fn with_project_name_replaces_the_name_line_only() {
        let manifest =
            "# keep me\n[project]\n  name = \"Old\" # trailing\nversion = \"1\"\n\n[deps]\nname = \"x\"\n";
        let out = with_project_name(manifest, "New").expect("a [project] table");
        assert_eq!(
            out,
            "# keep me\n[project]\n  name = \"New\"\nversion = \"1\"\n\n[deps]\nname = \"x\"\n"
        );
        let out = with_project_name(manifest, "New \"one\"").expect("a [project] table");
        let parsed: toml::Value = toml::from_str(&out).expect("the manifest parses");
        assert_eq!(parsed["project"]["name"].as_str(), Some("New \"one\""));
        assert_eq!(parsed["deps"]["name"].as_str(), Some("x"));
    }

    #[test]
    fn with_project_name_adds_a_missing_name_and_keeps_crlf() {
        let out = with_project_name("[project]\r\nversion = \"1\"\r\n[other]\r\n", "Game")
            .expect("a [project] table");
        let parsed: toml::Value = toml::from_str(&out).expect("the manifest parses");
        assert_eq!(parsed["project"]["name"].as_str(), Some("Game"));
        let out = with_project_name("[project]\r\nname = \"A\"\r\n", "B").expect("a [project] table");
        assert_eq!(out, "[project]\r\nname = \"B\"\r\n");
        let out = with_project_name("[project]\nversion = \"1\"", "End").expect("a [project] table");
        assert_eq!(out, "[project]\nversion = \"1\"\nname = \"End\"\n");
        assert_eq!(with_project_name("[other]\nname = \"A\"\n", "B"), None);
        assert_eq!(with_project_name("", "B"), None);
    }

    #[test]
    fn sort_entries_puts_pinned_first_and_is_stable() {
        let base = vec![
            entry("beta", "/z/beta", false),
            entry("Alpha", "/y/alpha", false),
            entry("gamma", "/x/gamma", true),
            entry("alpha", "/w/alpha2", false),
        ];
        let names = |rows: &[RecentEntry]| rows.iter().map(|r| r.name.clone()).collect::<Vec<_>>();
        let mut rows = base.clone();
        sort_entries(&mut rows, SortOrder::LastOpened);
        assert_eq!(names(&rows), ["gamma", "beta", "Alpha", "alpha"]);
        let mut rows = base.clone();
        sort_entries(&mut rows, SortOrder::Name);
        assert_eq!(names(&rows), ["gamma", "Alpha", "alpha", "beta"]);
        let mut rows = base;
        sort_entries(&mut rows, SortOrder::Path);
        assert_eq!(names(&rows), ["gamma", "alpha", "Alpha", "beta"]);
    }

    #[test]
    fn find_projects_skips_hidden_build_and_nested_folders() {
        let root = regia_test_utils::unique_temp_dir("recent-scan");
        project_at(&root.join("one"), "[project]\nname = \"One\"\n");
        project_at(&root.join("group/two"), "[project]\nname = \"Two\"\n");
        project_at(&root.join("one/inner"), "[project]\nname = \"Inner\"\n");
        project_at(&root.join(".hidden/three"), "[project]\n");
        project_at(&root.join("target/four"), "[project]\n");
        project_at(&root.join("a/b/too-deep"), "[project]\n");
        std::fs::write(root.join("loose.txt"), "x").expect("write the fixture");
        assert_eq!(
            find_projects(&root, SCAN_DEPTH),
            vec![root.join("group/two"), root.join("one")]
        );
        assert_eq!(find_projects(&root, 1), vec![root.join("one")]);
        assert_eq!(find_projects(&root.join("one"), 0), vec![root.join("one")]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn copy_destination_takes_the_first_free_sibling() {
        let root = regia_test_utils::unique_temp_dir("recent-copy");
        let game = root.join("game");
        project_at(&game, "[project]\n");
        assert_eq!(copy_destination(&game), Some(root.join("game-copy")));
        std::fs::create_dir_all(root.join("game-copy")).expect("write the fixture");
        assert_eq!(copy_destination(&game), Some(root.join("game-copy")));
        std::fs::write(root.join("game-copy/file"), "x").expect("write the fixture");
        std::fs::write(root.join("game-copy-2"), "a file").expect("write the fixture");
        assert_eq!(copy_destination(&game), Some(root.join("game-copy-3")));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rename_project_validates_and_writes_the_manifest() {
        let root = regia_test_utils::unique_temp_dir("recent-rename");
        let game = root.join("game");
        project_at(&game, "# header\n[project]\nname = \"Old\"\n");
        let long = "x".repeat(MAX_NAME_LEN + 1);
        for bad in ["", "   ", "tab\there", long.as_str()] {
            assert_eq!(
                rename_project(&game, bad).expect_err("an error").code,
                "recent_rename_invalid",
                "{bad:?}"
            );
        }
        assert_eq!(
            rename_project(&game, "  Shiny Name  ").expect("the rename succeeds"),
            "Shiny Name"
        );
        assert_eq!(manifest_name(&game).as_deref(), Some("Shiny Name"));
        let text = std::fs::read_to_string(game.join(MANIFEST_FILE)).expect("read the manifest");
        assert!(text.starts_with("# header\n"), "{text}");
        assert_eq!(
            rename_project(&root.join("absent"), "Name")
                .expect_err("an error")
                .code,
            "recent_rename_failed"
        );
        let tableless = root.join("tableless");
        project_at(&tableless, "[package]\nname = \"x\"\n");
        assert_eq!(
            rename_project(&tableless, "Name").expect_err("an error").code,
            "recent_rename_failed"
        );
        assert_eq!(
            std::fs::read_to_string(tableless.join(MANIFEST_FILE)).expect("read the manifest"),
            "[package]\nname = \"x\"\n"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
