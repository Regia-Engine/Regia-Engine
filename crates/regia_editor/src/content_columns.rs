// SPDX-License-Identifier: MPL-2.0
//! Content Browser list columns, sorting, per-project view persistence, CSV export, flat recursive
//! view, and multi-browser folder locking (AST-03, AST-13, AST-14; ADR-13687).
//!
//! - Columns: Name (always shown), Kind, Size, Modified, Revision, Texture size and Triangles.
//!   Users choose which columns show and sort by any of them ascending or descending in both list
//!   and grid views. Choices persist per project in `.regia/content_view.ron` (user-local view
//!   state; never on the undo stack).
//! - Row metadata: read asynchronously by a worker thread when drawn in the panel so the UI thread
//!   performs no disk I/O per frame; read synchronously by CSV export and agent queries.
//! - Flat view: lists every asset under the current folder and its subfolders with folders hidden;
//!   the toggle persists per project, and filters and search apply to the flattened subtree.
//! - Multi-browser lock: each Content Browser instance (`0..=7`) keeps its own folder, search,
//!   navigation history, view/filters, selection and lock; a locked browser ignores external
//!   sync-to-asset requests.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex};

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::content::{ContentBrowserState, rfc3339_from_unix};
use crate::content_actions::{ActionError, revision_of};
use crate::content_index::{ContentIndex, IndexedAsset};
use crate::panel_instances::{self, ContentInstancePrefs, ShellInstances};
use crate::shell::MAX_PANEL_INSTANCE;
use crate::viewport_agent::Handler;

/// Per-project user-local Content Browser view state file under the project root.
pub const VIEW_STATE_FILE: &str = ".regia/content_view.ron";

/// Maximum JSON size (bytes) read when inspecting a glTF or GLB mesh header for triangle count.
const MAX_GLTF_JSON_BYTES: usize = 16 * 1024 * 1024;

/// Batch size sent by the background metadata worker per wake-up.
const FACTS_BATCH: usize = 256;

/// Maximum rows returned by `editor.content_columns { include_rows: true }`.
const MAX_ROWS_LIMIT: usize = 5_000;

/// One column of the Content Browser list view and sort menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContentColumn {
    /// Asset file name (always shown as the lead column).
    Name,
    /// Asset kind (`mesh`, `texture`, `material`, ...).
    Kind,
    /// Source file size on disk, bytes.
    Size,
    /// Source file last-modified timestamp (UTC).
    Modified,
    /// Revision-control state (`modified`, `added`, `unchanged`, ...).
    Revision,
    /// Texture dimensions in pixels (`width × height`).
    TextureSize,
    /// Triangle count of a mesh asset.
    Triangles,
}

impl ContentColumn {
    /// All columns in display order.
    pub const ALL: [Self; 7] = [
        Self::Name,
        Self::Kind,
        Self::Size,
        Self::Modified,
        Self::Revision,
        Self::TextureSize,
        Self::Triangles,
    ];

    /// Columns the user can show or hide (`Name` stays visible).
    pub const TOGGLABLE: [Self; 6] = [
        Self::Kind,
        Self::Size,
        Self::Modified,
        Self::Revision,
        Self::TextureSize,
        Self::Triangles,
    ];

    /// Protocol wire name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::Kind => "kind",
            Self::Size => "size",
            Self::Modified => "modified",
            Self::Revision => "revision",
            Self::TextureSize => "texture_size",
            Self::Triangles => "triangles",
        }
    }

    /// CSV column header name.
    #[must_use]
    pub fn csv_header(self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::Kind => "kind",
            Self::Size => "size_bytes",
            Self::Modified => "modified",
            Self::Revision => "revision",
            Self::TextureSize => "texture_size",
            Self::Triangles => "triangles",
        }
    }

    /// English header title.
    #[must_use]
    pub fn title(self) -> &'static str {
        match self {
            Self::Name => "Name",
            Self::Kind => "Kind",
            Self::Size => "Size",
            Self::Modified => "Modified",
            Self::Revision => "Revision",
            Self::TextureSize => "Texture size",
            Self::Triangles => "Triangles",
        }
    }

    /// Localized header title.
    #[must_use]
    pub fn localized_title(self) -> String {
        match self {
            Self::Name => tr!("ed-content-columns-col-name", "Name"),
            Self::Kind => tr!("ed-content-columns-col-kind", "Kind"),
            Self::Size => tr!("ed-content-columns-col-size", "Size"),
            Self::Modified => tr!("ed-content-columns-col-modified", "Modified"),
            Self::Revision => tr!("ed-content-columns-col-revision", "Revision"),
            Self::TextureSize => tr!("ed-content-columns-col-texture-size", "Texture size"),
            Self::Triangles => tr!("ed-content-columns-col-triangles", "Triangles"),
        }
    }

    /// Parses a protocol column name.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.name() == name)
    }

    /// Whether sorting or displaying this column reads per-file disk metadata.
    #[must_use]
    pub fn needs_disk_facts(self) -> bool {
        matches!(
            self,
            Self::Size | Self::Modified | Self::TextureSize | Self::Triangles
        )
    }

    /// Default column width in points.
    #[must_use]
    pub fn default_width(self) -> f32 {
        match self {
            Self::Name => 220.0,
            Self::Kind => 82.0,
            Self::Size => 76.0,
            Self::Modified => 136.0,
            Self::Revision => 92.0,
            Self::TextureSize => 96.0,
            Self::Triangles => 82.0,
        }
    }
}

/// Sort direction for Content Browser list and grid views.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SortDirection {
    /// Lowest / A-Z first.
    #[default]
    Ascending,
    /// Highest / Z-A first.
    Descending,
}

impl SortDirection {
    /// Protocol name (`"asc"` or `"desc"`).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Ascending => "asc",
            Self::Descending => "desc",
        }
    }

    /// Parses `"asc"`, `"ascending"`, `"desc"`, or `"descending"`.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "asc" | "ascending" => Some(Self::Ascending),
            "desc" | "descending" => Some(Self::Descending),
            _ => None,
        }
    }

    /// Localized label.
    #[must_use]
    pub fn localized_label(self) -> String {
        match self {
            Self::Ascending => tr!("ed-content-columns-sort-ascending", "Ascending"),
            Self::Descending => tr!("ed-content-columns-sort-descending", "Descending"),
        }
    }

    /// The opposite direction.
    #[must_use]
    pub fn flipped(self) -> Self {
        match self {
            Self::Ascending => Self::Descending,
            Self::Descending => Self::Ascending,
        }
    }

    /// Header indicator arrow.
    #[must_use]
    pub fn arrow(self) -> &'static str {
        match self {
            Self::Ascending => "\u{25b2}",
            Self::Descending => "\u{25bc}",
        }
    }
}

/// Persisted column, sort, and flat-view preferences for a Content Browser.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContentBrowserPrefs {
    /// Visible columns in [`ContentColumn::ALL`] order (`Name` is always kept).
    #[serde(default = "default_columns")]
    pub columns: Vec<ContentColumn>,
    /// Optional column width overrides in points.
    #[serde(default)]
    pub widths: BTreeMap<ContentColumn, f32>,
    /// Active sort column.
    #[serde(default = "default_sort_by")]
    pub sort_by: ContentColumn,
    /// Active sort direction.
    #[serde(default)]
    pub sort_direction: SortDirection,
    /// Flat recursive view: show all assets under the current folder and subfolders, hiding folders.
    #[serde(default)]
    pub flat_view: bool,
}

fn default_columns() -> Vec<ContentColumn> {
    ContentColumn::ALL.to_vec()
}

fn default_sort_by() -> ContentColumn {
    ContentColumn::Name
}

impl Default for ContentBrowserPrefs {
    fn default() -> Self {
        Self {
            columns: default_columns(),
            widths: BTreeMap::new(),
            sort_by: ContentColumn::Name,
            sort_direction: SortDirection::Ascending,
            flat_view: false,
        }
    }
}

impl ContentBrowserPrefs {
    /// Whether `column` is shown.
    #[must_use]
    pub fn shows(&self, column: ContentColumn) -> bool {
        column == ContentColumn::Name || self.columns.contains(&column)
    }

    /// Shows or hides `column`. Returns `false` if `column` is `Name` and `shown` is `false`.
    pub fn set_shown(&mut self, column: ContentColumn, shown: bool) -> bool {
        if column == ContentColumn::Name && !shown {
            return false;
        }
        self.columns.retain(|c| *c != column);
        if shown {
            self.columns.push(column);
        }
        self.normalize();
        true
    }

    /// Applies a column header click: flips direction if already sorting by `column`, otherwise
    /// switches to `column` ascending.
    pub fn click_sort(&mut self, column: ContentColumn) {
        if self.sort_by == column {
            self.sort_direction = self.sort_direction.flipped();
        } else {
            self.sort_by = column;
            self.sort_direction = SortDirection::Ascending;
        }
    }

    /// Ensures `Name` is present, deduplicates, and keeps [`ContentColumn::ALL`] order.
    pub fn normalize(&mut self) {
        if !self.columns.contains(&ContentColumn::Name) {
            self.columns.push(ContentColumn::Name);
        }
        self.columns.sort();
        self.columns.dedup();
    }

    /// Effective width of `column`, in points.
    #[must_use]
    pub fn width(&self, column: ContentColumn) -> f32 {
        self.widths
            .get(&column)
            .copied()
            .unwrap_or_else(|| column.default_width())
    }

    /// Whether any visible column or the active sort needs disk metadata.
    #[must_use]
    pub fn needs_disk_facts(&self, grid: bool) -> bool {
        self.sort_by.needs_disk_facts() || (!grid && self.columns.iter().any(|c| c.needs_disk_facts()))
    }
}

/// Per-project Content Browser view settings persisted to `.regia/content_view.ron`.
///
/// View state is never pushed onto the editor's undo stack.
#[derive(Resource, Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ContentViewSettings {
    /// Persisted preferences for the primary Content Browser.
    #[serde(default)]
    pub prefs: ContentBrowserPrefs,
    /// File on disk where the settings were loaded from and saved to.
    #[serde(skip)]
    pub path: Option<PathBuf>,
    /// Project root these settings belong to.
    #[serde(skip)]
    pub root: Option<PathBuf>,
    /// Incremented on every change.
    #[serde(skip)]
    pub revision: u64,
    /// Reason saving is refused (a corrupt or unreadable file is left untouched on disk).
    #[serde(skip)]
    pub refuse_save: Option<String>,
}

impl ContentViewSettings {
    /// Loads settings from `path`. A missing file yields defaults; a file that exists but cannot
    /// be read or parsed returns defaults with [`Self::refuse_save`] set so [`Self::save`] never
    /// overwrites it.
    #[must_use]
    pub fn load(path: &Path) -> Self {
        let mut state = match regia_agent::confined_fs::read_to_string(path) {
            Ok(text) => match ron::from_str::<Self>(&text) {
                Ok(mut parsed) => {
                    parsed.prefs.normalize();
                    parsed
                }
                Err(err) => {
                    tracing::warn!(
                        target: "regia_editor",
                        "content view state {}: {err} (kept as is; fix or delete the file to save again)",
                        path.display()
                    );
                    Self {
                        refuse_save: Some(format!("{} does not parse: {err}", path.display())),
                        ..Self::default()
                    }
                }
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(err) => {
                tracing::warn!(
                    target: "regia_editor",
                    "content view state {}: {err} (kept as is)",
                    path.display()
                );
                Self {
                    refuse_save: Some(format!("cannot read {}: {err}", path.display())),
                    ..Self::default()
                }
            }
        };
        state.path = Some(path.to_path_buf());
        state
    }

    /// Saves settings atomically to [`Self::path`].
    ///
    /// # Errors
    ///
    /// Returns a reason when saving is refused because the existing file was unreadable, or when
    /// serialization or the atomic write fails.
    pub fn save(&self) -> Result<(), String> {
        if let Some(reason) = &self.refuse_save {
            return Err(reason.clone());
        }
        let Some(path) = self.path.as_deref() else {
            return Ok(());
        };
        let text = ron::ser::to_string_pretty(self, regia_core::ron_pretty())
            .map_err(|e| format!("cannot serialize content view state: {e}"))?;
        crate::atomic_write::write_atomic(path, text.as_bytes())
    }
}

/// Ensures [`ContentViewSettings`] is loaded for `root` (reloading whenever `root` changes).
pub fn ensure_settings(world: &mut World, root: Option<&Path>) {
    let want = root.map(Path::to_path_buf);
    let needs_load = match world.get_resource::<ContentViewSettings>() {
        Some(existing) => existing.root != want,
        None => true,
    };
    if !needs_load {
        return;
    }
    let mut loaded = match want.as_deref() {
        Some(root) => ContentViewSettings::load(&root.join(VIEW_STATE_FILE)),
        None => ContentViewSettings::default(),
    };
    loaded.root = want;
    world.insert_resource(loaded);
}

/// Snapshots instance 0's current preferences into [`ContentInstancePrefs`] the first time
/// instance `n` (`1..=7`) draws, so later edits on instance 0 do not mutate it.
pub fn snapshot_instance_prefs(world: &mut World, instance: u8) {
    if instance == 0 {
        return;
    }
    let already = world
        .get_resource::<ContentInstancePrefs>()
        .is_some_and(|map| map.0.contains_key(&instance));
    if already {
        return;
    }
    let base = world
        .get_resource::<ContentViewSettings>()
        .map(|s| s.prefs.clone())
        .unwrap_or_default();
    world
        .get_resource_or_insert_with(ContentInstancePrefs::default)
        .0
        .insert(instance, base);
}

/// Active preferences for Content Browser instance `n` (instance 0 reads [`ContentViewSettings`];
/// instances `1..=7` read [`ContentInstancePrefs`], snapshotted from the project's persisted
/// prefs on first draw or first edit).
#[must_use]
pub fn prefs_for(world: &World, instance: u8) -> ContentBrowserPrefs {
    let base = world
        .get_resource::<ContentViewSettings>()
        .map(|s| s.prefs.clone())
        .unwrap_or_default();
    if instance == 0 {
        return base;
    }
    world
        .get_resource::<ContentInstancePrefs>()
        .and_then(|map| map.0.get(&instance).cloned())
        .unwrap_or(base)
}

/// Edits the preferences of Content Browser instance `n`; instance 0 persists to
/// `.regia/content_view.ron` when a project is open.
///
/// # Errors
///
/// Returns an error string when persisting instance 0's `.regia/content_view.ron` fails.
pub fn edit_prefs_for(
    world: &mut World,
    root: Option<&Path>,
    instance: u8,
    edit: impl FnOnce(&mut ContentBrowserPrefs),
) -> Result<ContentBrowserPrefs, String> {
    ensure_settings(world, root);
    if instance == 0 {
        let mut settings = world.resource_mut::<ContentViewSettings>();
        edit(&mut settings.prefs);
        settings.prefs.normalize();
        settings.revision += 1;
        let snapshot = settings.prefs.clone();
        let save_result = settings.save();
        save_result?;
        return Ok(snapshot);
    }
    let base = world
        .get_resource::<ContentViewSettings>()
        .map(|s| s.prefs.clone())
        .unwrap_or_default();
    let mut map = world.get_resource_or_insert_with(ContentInstancePrefs::default);
    let entry = map.0.entry(instance).or_insert(base);
    edit(entry);
    entry.normalize();
    Ok(entry.clone())
}

/// Folder lock state for the currently drawing Content Browser (instance 0 in the world; instances
/// `1..=7` are swapped by [`panel_instances::with_instance`]).
#[derive(Resource, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ContentBrowserLock {
    /// When `true`, external sync-to-asset requests do not move this Content Browser.
    pub locked: bool,
}

// ---------------------------------------------------------------------------
// Per-row disk metadata and background worker (Rule 3: no disk I/O on UI thread)
// ---------------------------------------------------------------------------

/// Cached per-row disk metadata used by list columns, sorting, and CSV export.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RowFacts {
    /// Asset kind (`mesh`, `texture`, ...).
    pub kind: &'static str,
    /// Source file size in bytes.
    pub size_bytes: Option<u64>,
    /// Source file modification timestamp (Unix seconds).
    pub modified_unix: Option<i64>,
    /// Texture pixel dimensions `(width, height)`.
    pub texture_size: Option<(u32, u32)>,
    /// Mesh triangle count.
    pub triangles: Option<u64>,
}

impl RowFacts {
    /// Reads lightweight metadata for `rel` from disk (single `stat`, plus header-only texture
    /// dimensions or glTF/GLB JSON triangle count). Never scans referencers or decodes buffers.
    #[must_use]
    pub fn read_disk(root: &Path, rel: &str) -> Self {
        let full = root.join(rel);
        let kind = crate::asset_search::asset_type(rel);
        let metadata = std::fs::metadata(&full).ok();
        let size_bytes = metadata.as_ref().map(std::fs::Metadata::len);
        let modified_unix = metadata
            .as_ref()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX));
        let (texture_size, triangles) = match kind {
            "texture" => (image::image_dimensions(&full).ok(), None),
            "mesh" => (None, mesh_triangles(&full)),
            _ => (None, None),
        };
        Self {
            kind,
            size_bytes,
            modified_unix,
            texture_size,
            triangles,
        }
    }

    /// Formatted file size for UI display.
    #[must_use]
    pub fn size_text(&self) -> String {
        self.size_bytes
            .map_or_else(|| "\u{2013}".to_string(), crate::asset_panels::format_bytes)
    }

    /// Short UTC timestamp for list rows (`YYYY-MM-DD HH:MM`), or `"–"`.
    #[must_use]
    pub fn modified_short(&self) -> String {
        self.modified_unix.map_or_else(
            || "\u{2013}".to_string(),
            |secs| {
                let iso = rfc3339_from_unix(secs);
                if iso.len() >= 16 {
                    format!("{} {}", &iso[..10], &iso[11..16])
                } else {
                    iso
                }
            },
        )
    }

    /// Full RFC 3339 UTC timestamp for CSV/JSON, or `None`.
    #[must_use]
    pub fn modified_iso(&self) -> Option<String> {
        self.modified_unix.map(rfc3339_from_unix)
    }

    /// Texture size text for UI display (`W × H`), or `"–"`.
    #[must_use]
    pub fn texture_size_text(&self) -> String {
        self.texture_size
            .map_or_else(|| "\u{2013}".to_string(), |(w, h)| format!("{w} \u{00d7} {h}"))
    }

    /// Triangle count text for UI display, or `"–"`.
    #[must_use]
    pub fn triangles_text(&self) -> String {
        self.triangles
            .map_or_else(|| "\u{2013}".to_string(), |n| n.to_string())
    }
}

/// Counts triangles in a `.gltf` or `.glb` file by reading only its JSON header (for `.glb`, the
/// binary buffer chunk is never read).
fn mesh_triangles(full: &Path) -> Option<u64> {
    let mut file = regia_agent::confined_fs::open(full).ok()?;
    let file_len = file.metadata().ok()?.len();
    let mut head = [0u8; 20];
    let n = file.read(&mut head).ok()?;
    let json_bytes = if n >= 20 && &head[0..4] == b"glTF" && &head[16..20] == b"JSON" {
        let chunk_len = u32::from_le_bytes([head[12], head[13], head[14], head[15]]) as usize;
        if chunk_len == 0 || chunk_len > MAX_GLTF_JSON_BYTES {
            return None;
        }
        let mut buf = vec![0u8; chunk_len];
        file.read_exact(&mut buf).ok()?;
        buf
    } else {
        if file_len == 0 || file_len > MAX_GLTF_JSON_BYTES as u64 {
            return None;
        }
        let mut buf = Vec::with_capacity(file_len as usize);
        buf.extend_from_slice(&head[..n]);
        file.read_to_end(&mut buf).ok()?;
        buf
    };
    let doc = gltf::Gltf::from_slice_without_validation(&json_bytes).ok()?;
    let mut total = 0u64;
    for mesh in doc.meshes() {
        for primitive in mesh.primitives() {
            if primitive.mode() != gltf::mesh::Mode::Triangles {
                continue;
            }
            let count = match primitive.indices() {
                Some(indices) => indices.count(),
                None => primitive.get(&gltf::Semantic::Positions).map_or(0, |a| a.count()),
            };
            total = total.saturating_add(count as u64 / 3);
        }
    }
    Some(total)
}

struct FactsBatch {
    rows: Vec<(String, RowFacts)>,
    done: bool,
}

#[derive(Debug)]
struct FactsWorker {
    generation: u64,
    cancel: Arc<AtomicBool>,
    rx: Mutex<Receiver<FactsBatch>>,
}

impl Drop for FactsWorker {
    fn drop(&mut self) {
        self.cancel.store(true, AtomicOrdering::Relaxed);
    }
}

/// Per-generation cache of [`RowFacts`], reading on a worker thread while drawn in the UI.
#[derive(Resource, Debug, Default)]
pub struct RowFactsCache {
    root: Option<PathBuf>,
    generation: u64,
    entries: HashMap<String, RowFacts>,
    requested: HashMap<String, u64>,
    worker: Option<FactsWorker>,
    /// Whether missing entries are dispatched to a background worker instead of read inline.
    pub defer_reads: bool,
    /// Disk reads performed on the calling thread.
    pub ui_disk_reads: u64,
    /// Disk reads completed by the background worker.
    pub worker_reads: u64,
}

impl RowFactsCache {
    /// Resets the cache when `root` or `generation` changes and polls any finished worker batches.
    pub fn begin(&mut self, root: Option<&Path>, generation: u64) {
        let want = root.map(Path::to_path_buf);
        if self.root != want || self.generation != generation {
            self.root = want;
            self.generation = generation;
            self.entries.clear();
            self.requested.clear();
            self.worker = None;
        }
        self.poll();
    }

    /// Drains ready batches from the worker.
    pub fn poll(&mut self) -> bool {
        let Some(worker) = self.worker.take() else {
            return false;
        };
        if worker.generation != self.generation {
            return false;
        }
        let mut merged = false;
        let mut done = false;
        let Ok(rx) = worker.rx.lock() else {
            return false;
        };
        loop {
            match rx.try_recv() {
                Ok(batch) => {
                    for (rel, facts) in batch.rows {
                        self.worker_reads += 1;
                        self.entries.insert(rel, facts);
                        merged = true;
                    }
                    if batch.done {
                        done = true;
                        break;
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    done = true;
                    break;
                }
            }
        }
        drop(rx);
        if !done {
            self.worker = Some(worker);
        }
        merged
    }

    /// Ensures disk facts for `paths` are cached (queued to a worker when `defer_reads` is set,
    /// read synchronously otherwise).
    pub fn ensure_paths(&mut self, root: Option<&Path>, generation: u64, paths: &[IndexedAsset]) {
        self.begin(root, generation);
        let Some(root) = self.root.clone() else {
            return;
        };
        if !self.defer_reads {
            for (rel, _) in paths {
                if !self.entries.contains_key(rel) {
                    self.ui_disk_reads += 1;
                    let facts = RowFacts::read_disk(&root, rel);
                    self.entries.insert(rel.clone(), facts);
                }
            }
            return;
        }
        if self.worker.is_some() {
            return;
        }
        let missing: Vec<String> = paths
            .iter()
            .filter(|(rel, _)| {
                !self.entries.contains_key(rel) && self.requested.get(rel).copied() != Some(self.generation)
            })
            .map(|(rel, _)| rel.clone())
            .collect();
        if missing.is_empty() {
            return;
        }
        for rel in &missing {
            self.requested.insert(rel.clone(), self.generation);
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancel);
        let (tx, rx): (Sender<FactsBatch>, Receiver<FactsBatch>) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("content-row-facts".to_string())
            .spawn(move || {
                let _span = tracing::info_span!(target: "regia_editor", "content_row_facts_worker").entered();
                for chunk in missing.chunks(FACTS_BATCH) {
                    if flag.load(AtomicOrdering::Relaxed) {
                        return;
                    }
                    let rows = chunk
                        .iter()
                        .map(|rel| (rel.clone(), RowFacts::read_disk(&root, rel)))
                        .collect();
                    if tx.send(FactsBatch { rows, done: false }).is_err() {
                        return;
                    }
                }
                let _ = tx.send(FactsBatch {
                    rows: Vec::new(),
                    done: true,
                });
            });
        if spawned.is_ok() {
            self.worker = Some(FactsWorker {
                generation: self.generation,
                cancel,
                rx: Mutex::new(rx),
            });
        }
    }

    /// Cached facts for `rel`, if available.
    #[must_use]
    pub fn get(&self, rel: &str) -> Option<&RowFacts> {
        self.entries.get(rel)
    }

    /// Whether a background worker is still reading row metadata.
    #[must_use]
    pub fn pending(&self) -> bool {
        self.worker.is_some()
    }
}

// ---------------------------------------------------------------------------
// Sorting, flat listing, and CSV export (AST-03, AST-13)
// ---------------------------------------------------------------------------

/// File name component of a project-relative path.
fn file_name(rel: &str) -> &str {
    Path::new(rel).file_name().and_then(|n| n.to_str()).unwrap_or(rel)
}

/// Display label for `rel` inside `folder`: file name in folder view, or path relative to `folder`
/// in flat recursive view so identically named files in subfolders stay distinguishable.
#[must_use]
pub fn display_label<'a>(rel: &'a str, folder: &str, flat: bool) -> &'a str {
    if !flat {
        return file_name(rel);
    }
    let base = folder.trim().trim_end_matches('/');
    let prefix = if base.is_empty() || base == "assets" {
        "assets/"
    } else {
        base
    };
    if prefix == "assets/" {
        rel.strip_prefix("assets/").unwrap_or(rel)
    } else {
        rel.strip_prefix(prefix)
            .and_then(|rest| rest.strip_prefix('/'))
            .unwrap_or(rel)
    }
}

/// Compares two optional sort keys with `None` always placed after `Some` in both ascending and
/// descending order.
fn cmp_opt<T: Ord>(a: Option<T>, b: Option<T>, dir: SortDirection) -> Ordering {
    match (a, b) {
        (Some(a), Some(b)) => match dir {
            SortDirection::Ascending => a.cmp(&b),
            SortDirection::Descending => b.cmp(&a),
        },
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

/// Sorts `rows` according to `prefs`, `cache`, and the world's revision states.
///
/// Assets lacking an optional column value (for example, non-meshes when sorting by `Triangles`,
/// or non-textures when sorting by `TextureSize`) are always placed after assets that have one.
/// Ties break deterministically by project-relative path ascending.
#[must_use]
pub fn sort_rows(
    rows: &[IndexedAsset],
    prefs: &ContentBrowserPrefs,
    cache: &RowFactsCache,
    world: &World,
) -> Vec<IndexedAsset> {
    let _span = tracing::info_span!(
        target: "regia_editor",
        "content_columns_sort",
        count = rows.len()
    )
    .entered();
    let mut out = rows.to_vec();
    let dir = prefs.sort_direction;
    let col = prefs.sort_by;
    out.sort_by(|(a, _), (b, _)| {
        let ord = match col {
            ContentColumn::Name => {
                let na = file_name(a).to_ascii_lowercase();
                let nb = file_name(b).to_ascii_lowercase();
                match dir {
                    SortDirection::Ascending => na.cmp(&nb),
                    SortDirection::Descending => nb.cmp(&na),
                }
            }
            ContentColumn::Kind => {
                let ka = crate::asset_search::asset_type(a);
                let kb = crate::asset_search::asset_type(b);
                match dir {
                    SortDirection::Ascending => ka.cmp(kb),
                    SortDirection::Descending => kb.cmp(ka),
                }
            }
            ContentColumn::Size => cmp_opt(
                cache.get(a).and_then(|f| f.size_bytes),
                cache.get(b).and_then(|f| f.size_bytes),
                dir,
            ),
            ContentColumn::Modified => cmp_opt(
                cache.get(a).and_then(|f| f.modified_unix),
                cache.get(b).and_then(|f| f.modified_unix),
                dir,
            ),
            ContentColumn::Revision => cmp_opt(
                revision_of(world, a).map(|s| s.to_ascii_lowercase()),
                revision_of(world, b).map(|s| s.to_ascii_lowercase()),
                dir,
            ),
            ContentColumn::TextureSize => cmp_opt(
                cache
                    .get(a)
                    .and_then(|f| f.texture_size)
                    .map(|(w, h)| (u64::from(w) * u64::from(h), w)),
                cache
                    .get(b)
                    .and_then(|f| f.texture_size)
                    .map(|(w, h)| (u64::from(w) * u64::from(h), w)),
                dir,
            ),
            ContentColumn::Triangles => cmp_opt(
                cache.get(a).and_then(|f| f.triangles),
                cache.get(b).and_then(|f| f.triangles),
                dir,
            ),
        };
        ord.then_with(|| a.cmp(b))
    });
    out
}

/// Resolves visible rows for `folder` and `search`, recursively when `flat` is true.
pub fn visible_rows(
    world: &mut World,
    root: Option<&Path>,
    folder: &str,
    search: &str,
    flat: bool,
) -> Arc<[IndexedAsset]> {
    let mut index = world.get_resource_or_insert_with(ContentIndex::default);
    index.ensure(root);
    index.visible_in(folder, search, flat)
}

/// Escapes one CSV field per RFC 4180.
fn csv_escape(field: &str) -> String {
    if field.contains([',', '"', '\n', '\r']) {
        let mut out = String::with_capacity(field.len() + 2);
        out.push('"');
        for ch in field.chars() {
            if ch == '"' {
                out.push('"');
            }
            out.push(ch);
        }
        out.push('"');
        out
    } else {
        field.to_string()
    }
}

/// Builds RFC 4180 CSV text for the visible rows in their current sorted order, writing the shown
/// columns (with `path` right after `name`).
pub fn visible_csv(
    world: &mut World,
    root: &Path,
    rows: &[IndexedAsset],
    prefs: &ContentBrowserPrefs,
) -> String {
    let generation = world
        .get_resource::<ContentIndex>()
        .map_or(0, |index| index.generation);
    let mut cache = world.remove_resource::<RowFactsCache>().unwrap_or_default();
    let prev_defer = cache.defer_reads;
    cache.defer_reads = false;
    cache.ensure_paths(Some(root), generation, rows);
    cache.defer_reads = prev_defer;
    let sorted = sort_rows(rows, prefs, &cache, world);

    let mut shown = prefs.columns.clone();
    if !shown.contains(&ContentColumn::Name) {
        shown.insert(0, ContentColumn::Name);
    }

    let mut headers: Vec<&str> = Vec::with_capacity(shown.len() + 1);
    for col in &shown {
        headers.push(col.csv_header());
        if *col == ContentColumn::Name {
            headers.push("path");
        }
    }

    let mut out = String::new();
    out.push_str(&headers.join(","));
    out.push('\n');

    for (rel, _) in &sorted {
        let facts = cache.get(rel);
        let mut cells: Vec<String> = Vec::with_capacity(headers.len());
        for col in &shown {
            match col {
                ContentColumn::Name => {
                    cells.push(csv_escape(file_name(rel)));
                    cells.push(csv_escape(rel));
                }
                ContentColumn::Kind => {
                    cells.push(csv_escape(crate::asset_search::asset_type(rel)));
                }
                ContentColumn::Size => {
                    cells.push(
                        facts
                            .and_then(|f| f.size_bytes)
                            .map_or_else(String::new, |b| b.to_string()),
                    );
                }
                ContentColumn::Modified => {
                    cells.push(csv_escape(
                        facts.and_then(RowFacts::modified_iso).as_deref().unwrap_or(""),
                    ));
                }
                ContentColumn::Revision => {
                    cells.push(csv_escape(revision_of(world, rel).as_deref().unwrap_or("")));
                }
                ContentColumn::TextureSize => {
                    cells.push(
                        facts
                            .and_then(|f| f.texture_size)
                            .map_or_else(String::new, |(w, h)| format!("{w}x{h}")),
                    );
                }
                ContentColumn::Triangles => {
                    cells.push(
                        facts
                            .and_then(|f| f.triangles)
                            .map_or_else(String::new, |n| n.to_string()),
                    );
                }
            }
        }
        out.push_str(&cells.join(","));
        out.push('\n');
    }

    world.insert_resource(cache);
    out
}

/// Writes the visible sorted rows as CSV atomically to `dest`, returning the number of asset rows
/// written.
///
/// # Errors
///
/// Returns [`ActionError`] (`content_export_io`) when writing the file fails.
pub fn export_csv_file(
    world: &mut World,
    root: &Path,
    dest: &Path,
    rows: &[IndexedAsset],
    prefs: &ContentBrowserPrefs,
) -> Result<usize, ActionError> {
    let csv = visible_csv(world, root, rows, prefs);
    crate::atomic_write::write_atomic(dest, csv.as_bytes())
        .map_err(|err| ActionError::new("content_export_io", err))?;
    Ok(rows.len())
}

// ---------------------------------------------------------------------------
// Multi-browser sync-to-asset routing (AST-14)
// ---------------------------------------------------------------------------

/// Outcome of routing a sync-to-asset request across open Content Browsers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncOutcome {
    /// Instance numbers (`0..=7`) that moved to the asset.
    pub synced: Vec<u8>,
    /// Instance numbers (`0..=7`) that ignored the sync because they are locked.
    pub ignored_locked: Vec<u8>,
}

/// Parent folder of an asset path, normalized as the Content Browser stores it (`""` for `assets/`).
fn folder_of_asset(asset: &str) -> String {
    let normalized = asset.trim().replace('\\', "/");
    let rel = normalized.trim_start_matches('/');
    let rel = if rel.starts_with("assets/") {
        rel.to_string()
    } else {
        format!("assets/{rel}")
    };
    let parent = rel
        .rsplit_once('/')
        .map_or_else(String::new, |(folder, _)| folder.to_owned());
    if parent == "assets" { String::new() } else { parent }
}

/// Project-relative `assets/...` path of `asset`.
fn normalized_asset_path(asset: &str) -> String {
    let normalized = asset.trim().replace('\\', "/");
    let rel = normalized.trim_start_matches('/');
    if rel.starts_with("assets/") {
        rel.to_string()
    } else {
        format!("assets/{rel}")
    }
}

/// Routes a sync-to-asset request to every unlocked open Content Browser and skips every locked
/// one (AST-14).
pub fn apply_sync_to_asset(
    world: &mut World,
    primary: &mut ContentBrowserState,
    instances: &mut ShellInstances,
    asset: &str,
) -> SyncOutcome {
    let mut outcome = SyncOutcome::default();
    if panel_instances::content_lock(world, 0) {
        outcome.ignored_locked.push(0);
    } else {
        primary.reveal(asset);
        outcome.synced.push(0);
    }
    for (&n, browser) in &mut instances.content {
        if panel_instances::content_lock(world, n) {
            outcome.ignored_locked.push(n);
        } else {
            browser.reveal(asset);
            outcome.synced.push(n);
        }
    }
    outcome
}

/// Applies a sync-to-asset request across all tracked Content Browser instances in `world`
/// (headless / agent path), skipping locked instances and queuing the sync for a live shell.
pub fn apply_sync_to_world(world: &mut World, asset: &str) -> SyncOutcome {
    let rel = normalized_asset_path(asset);
    let folder = folder_of_asset(&rel);
    let mut outcome = SyncOutcome::default();
    for n in panel_instances::known_content_instances(world) {
        if panel_instances::content_lock(world, n) {
            outcome.ignored_locked.push(n);
        } else {
            panel_instances::set_content_nav_folder(world, n, &folder);
            panel_instances::set_content_selection(world, n, vec![rel.clone()]);
            outcome.synced.push(n);
        }
    }
    world
        .get_resource_or_insert_with(crate::asset_panels::AssetPanels::default)
        .select(rel);
    outcome
}

// ---------------------------------------------------------------------------
// UI helpers (toolbar controls, View menu extras, list column headers and cells)
// ---------------------------------------------------------------------------

/// Toolbar controls for AST-03 (Sort menu in both List and Grid views, Columns menu), AST-13
/// (Flat view toggle), and AST-14 (Lock folder toggle).
pub fn toolbar_controls(ui: &mut egui::Ui, world: &mut World, state: &mut ContentBrowserState, grid: bool) {
    let instance = panel_instances::drawing_instance(world);
    let root = state.project_root.clone();
    ensure_settings(world, root.as_deref());
    let prefs = prefs_for(world, instance);

    // Sort menu (visible in both list and grid views).
    let mut next_sort: Option<ContentColumn> = None;
    let mut next_dir: Option<SortDirection> = None;
    crate::agent_parity::menu(ui, crate::agent_parity::CONTENT_SORT.label, |ui| {
        for col in ContentColumn::ALL {
            let active = prefs.sort_by == col;
            let text = if active {
                format!("{} {}", col.localized_title(), prefs.sort_direction.arrow())
            } else {
                col.localized_title()
            };
            if crate::agent_parity::action_selectable(ui, &crate::agent_parity::CONTENT_SORT, &text, active)
                .clicked()
            {
                next_sort = Some(col);
                ui.close();
            }
        }
        ui.separator();
        for dir in [SortDirection::Ascending, SortDirection::Descending] {
            let label = format!("{} {}", dir.arrow(), dir.localized_label());
            if crate::agent_parity::action_selectable(
                ui,
                &crate::agent_parity::CONTENT_SORT_DIRECTION,
                &label,
                prefs.sort_direction == dir,
            )
            .clicked()
            {
                next_dir = Some(dir);
                ui.close();
            }
        }
    });
    if let Some(col) = next_sort
        && let Err(err) = edit_prefs_for(world, root.as_deref(), instance, |p| p.click_sort(col))
    {
        tracing::warn!(target: "regia_editor", "content sort save: {err}");
    }
    if let Some(dir) = next_dir
        && let Err(err) = edit_prefs_for(world, root.as_deref(), instance, |p| p.sort_direction = dir)
    {
        tracing::warn!(target: "regia_editor", "content sort direction save: {err}");
    }

    // Columns menu (list view column visibility).
    if !grid {
        let mut toggle_col: Option<(ContentColumn, bool)> = None;
        crate::agent_parity::menu(ui, crate::agent_parity::CONTENT_COLUMNS.label, |ui| {
            for col in ContentColumn::TOGGLABLE {
                let shown = prefs.shows(col);
                let text = if shown {
                    format!("\u{2713} {}", col.localized_title())
                } else {
                    format!("   {}", col.localized_title())
                };
                if crate::agent_parity::action_selectable(
                    ui,
                    &crate::agent_parity::CONTENT_COLUMNS,
                    &text,
                    shown,
                )
                .clicked()
                {
                    toggle_col = Some((col, !shown));
                }
            }
        });
        if let Some((col, shown)) = toggle_col
            && let Err(err) = edit_prefs_for(world, root.as_deref(), instance, |p| {
                p.set_shown(col, shown);
            })
        {
            tracing::warn!(target: "regia_editor", "content columns save: {err}");
        }
    }

    // Flat recursive view toggle (AST-13).
    let mut flat = prefs.flat_view;
    let flat_resp =
        crate::agent_parity::action_toggle(ui, &crate::agent_parity::CONTENT_FLAT_VIEW, &mut flat)
            .on_hover_ui(|ui| {
                ui.label(tr!(
            "ed-content-columns-flat-view-tip",
            "Show all assets in the current folder and its subfolders as one flat list (hides folders)"
        ));
            });
    let _ = crate::a11y_audit::name_lazy(flat_resp, egui::WidgetType::Button, || {
        tr!(
            "ed-content-columns-flat-view-a11y",
            "Toggle flat recursive asset list"
        )
    });
    if flat != prefs.flat_view
        && let Err(err) = edit_prefs_for(world, root.as_deref(), instance, |p| p.flat_view = flat)
    {
        tracing::warn!(target: "regia_editor", "content flat view save: {err}");
    }

    // Folder lock toggle (AST-14).
    let was_locked = world
        .get_resource::<ContentBrowserLock>()
        .is_some_and(|lock| lock.locked);
    let mut locked = was_locked;
    let lock_text = if locked {
        tr!("ed-content-columns-locked", "\u{1f512} Locked")
    } else {
        tr!("ed-content-columns-lock", "\u{1f513} Lock")
    };
    let lock_resp = crate::agent_parity::action_selectable(
        ui,
        &crate::agent_parity::CONTENT_LOCK_FOLDER,
        &lock_text,
        locked,
    )
    .on_hover_ui(|ui| {
        ui.label(tr!(
            "ed-content-columns-lock-folder-tip",
            "Lock this Content Browser to its current folder so selecting an asset elsewhere does not move it"
        ));
    });
    let lock_resp = crate::a11y_audit::name_lazy(lock_resp, egui::WidgetType::Button, move || {
        if locked {
            tr!(
                "ed-content-columns-unlock-folder-a11y",
                "Unlock Content Browser folder"
            )
        } else {
            tr!(
                "ed-content-columns-lock-folder-a11y",
                "Lock Content Browser to current folder"
            )
        }
    });
    if lock_resp.clicked() {
        locked = !locked;
    }
    if locked != was_locked {
        world.insert_resource(ContentBrowserLock { locked });
    }
}

/// Items added inside the Content Browser's View menu (`content_favorites::settings_menu`):
/// Export CSV… (AST-03) and New Content Browser (AST-14).
pub fn view_menu_items(ui: &mut egui::Ui, world: &mut World, state: &ContentBrowserState) {
    ui.separator();
    if crate::agent_parity::action_menu_item(ui, &crate::agent_parity::CONTENT_EXPORT_CSV).clicked() {
        if let Some(root) = state.project_root.clone() {
            let instance = panel_instances::drawing_instance(world);
            ensure_settings(world, Some(&root));
            let prefs = prefs_for(world, instance);
            let collection = world
                .get_resource::<crate::content_favorites::ContentNav>()
                .and_then(|nav| nav.collection.clone());
            let (_, visible) = match &collection {
                Some(name) => crate::content_collections::panel_view(world, state, name),
                None => crate::content_index::panel_view_with_flat(world, state, prefs.flat_view),
            };
            if let Some(dest) = crate::file_dialog::FileDialog::new()
                .set_file_name("content-view.csv")
                .add_filter("CSV", &["csv"])
                .save_file()
            {
                let msg = match export_csv_file(world, &root, &dest, &visible, &prefs) {
                    Ok(count) => tr!(
                        "ed-content-columns-csv-exported",
                        "{ $count ->\n    [one] Exported { $count } asset to { $path }\n   *[other] Exported { $count } assets to { $path }\n}",
                        count = count,
                        path = dest.display().to_string()
                    ),
                    Err(err) => err.to_string(),
                };
                let level = crate::notifications::NotificationLevel::infer(&msg);
                crate::notifications::post(world, level, "content_browser", &msg);
            }
        }
        ui.close();
    }
    if crate::agent_parity::action_menu_item(ui, &crate::agent_parity::CONTENT_NEW_BROWSER).clicked() {
        if let Some(line) = panel_instances::run_command(world, "window.new_content") {
            let level = crate::notifications::NotificationLevel::infer(&line);
            crate::notifications::post(world, level, "content_browser", &line);
        }
        ui.close();
    }
}

/// Widths for one Content Browser list row.
///
/// [`ListColumnLayout::name_w`] grows when the pane is wider than the columns and stays at the
/// Name minimum when the pane is narrower, so the row can scroll horizontally instead of clipping
/// the trailing columns.
#[derive(Clone, Copy, Debug)]
pub struct ListColumnLayout {
    /// Width of the Name column, in points.
    pub name_w: f32,
    /// Width of the whole row, including the gaps between columns, in points.
    pub content_w: f32,
}

/// Measures [`ListColumnLayout`] from the width available before the list scroll area.
///
/// A style that reserves a vertical scrollbar subtracts that width, so a header drawn beside the
/// bar and rows drawn inside it share one content width.
#[must_use]
pub fn list_column_layout(ui: &egui::Ui, prefs: &ContentBrowserPrefs) -> ListColumnLayout {
    list_column_layout_with(ui, prefs, 0.0)
}

fn column_width(ui: &egui::Ui, prefs: &ContentBrowserPrefs, col: ContentColumn) -> f32 {
    let base = prefs.width(col);
    if col == ContentColumn::Name || crate::l10n::with(|s| s.language() == "en") {
        return base;
    }
    // Size non-Name columns to at least their localized header button so wide locales keep
    // header and row cells aligned without pushing trailing headers past the clip rect.
    let title = col.localized_title();
    let sample = if prefs.sort_by == col {
        format!("{title} {}", prefs.sort_direction.arrow())
    } else {
        title
    };
    let font = egui::TextStyle::Small.resolve(ui.style());
    let text_w = ui
        .painter()
        .layout_no_wrap(sample, font, egui::Color32::WHITE)
        .size()
        .x;
    let pad = ui.spacing().button_padding.x * 2.0 + 4.0;
    base.max((text_w + pad).ceil())
}

/// [`list_column_layout`] with `extra_w` more points of trailing columns (the extension columns
/// shown, gaps included; ADR-14939).
#[must_use]
pub fn list_column_layout_with(ui: &egui::Ui, prefs: &ContentBrowserPrefs, extra_w: f32) -> ListColumnLayout {
    let gap = ui.spacing().item_spacing.x;
    let other_w: f32 = prefs
        .columns
        .iter()
        .filter(|c| **c != ContentColumn::Name)
        .map(|c| column_width(ui, prefs, *c))
        .sum::<f32>()
        + extra_w.max(0.0);
    let gaps = prefs.columns.len().saturating_sub(1) as f32 * gap;
    let min_name = if crate::l10n::with(|s| s.language() == "en") {
        ContentColumn::Name.default_width()
    } else {
        140.0
    };
    let min_content = min_name + other_w + gaps;
    let available = (ui.available_width() - ui.spacing().scroll.allocated_width()).max(0.0);
    let name_w = if available >= min_content {
        available - other_w - gaps
    } else {
        min_name
    };
    ListColumnLayout {
        name_w,
        content_w: name_w + other_w + gaps,
    }
}

/// Sticky clickable column header row for the list view (AST-03). Right-clicking the header row
/// lets the user show or hide columns.
///
/// `name_w` is the Name column width from [`list_column_layout`], measured outside the scroll so
/// the header and the rows use the same column edges.
pub fn list_header_row(ui: &mut egui::Ui, world: &mut World, root: Option<&Path>, name_w: f32) {
    list_header_row_with(
        ui,
        world,
        root,
        name_w,
        &crate::extension::browser::BrowserFrame::default(),
    );
}

/// [`list_header_row`] followed by the header cells of the extension columns `ext` shows; the
/// column menu lists every extension column under its extension's name (ADR-14939).
pub fn list_header_row_with(
    ui: &mut egui::Ui,
    world: &mut World,
    root: Option<&Path>,
    name_w: f32,
    ext: &crate::extension::browser::BrowserFrame,
) {
    let instance = panel_instances::drawing_instance(world);
    let prefs = prefs_for(world, instance);
    let mut clicked_col: Option<ContentColumn> = None;
    let mut toggle_col: Option<(ContentColumn, bool)> = None;
    let mut ext_toggle: Option<(String, bool)> = None;

    let header = ui.horizontal(|ui| {
        for &col in &prefs.columns {
            let width = if col == ContentColumn::Name {
                name_w
            } else {
                column_width(ui, &prefs, col)
            };
            let title = if prefs.sort_by == col {
                format!("{} {}", col.localized_title(), prefs.sort_direction.arrow())
            } else {
                col.localized_title()
            };
            let is_sorted = prefs.sort_by == col;
            let sort_direction = prefs.sort_direction;
            ui.allocate_ui_with_layout(
                egui::vec2(width, ui.spacing().interact_size.y),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.set_min_width(width);
                    let resp = crate::agent_parity::action_button_text(
                        ui,
                        &crate::agent_parity::CONTENT_SORT,
                        egui::RichText::new(title).small().strong(),
                    );
                    let resp = crate::a11y_audit::name_lazy(resp, egui::WidgetType::Button, move || {
                        if is_sorted {
                            tr!(
                                "ed-content-columns-header-sorted-a11y",
                                "Sort by { $col } ({ $dir })",
                                col = col.localized_title(),
                                dir = sort_direction.localized_label()
                            )
                        } else {
                            tr!(
                                "ed-content-columns-header-sort-a11y",
                                "Sort by { $col }",
                                col = col.localized_title()
                            )
                        }
                    });
                    if resp.clicked() {
                        clicked_col = Some(col);
                    }
                    resp.context_menu(|ui| {
                        for item in ContentColumn::TOGGLABLE {
                            let shown = prefs.shows(item);
                            let text = if shown {
                                format!("\u{2713} {}", item.localized_title())
                            } else {
                                format!("   {}", item.localized_title())
                            };
                            if crate::agent_parity::action_selectable(
                                ui,
                                &crate::agent_parity::CONTENT_COLUMNS,
                                &text,
                                shown,
                            )
                            .clicked()
                            {
                                toggle_col = Some((item, !shown));
                            }
                        }
                        if let Some(toggled) = crate::extension::browser::picker_entries(ui, ext) {
                            ext_toggle = Some(toggled);
                        }
                    });
                },
            );
        }
        if let Some(toggled) = crate::extension::browser::header_cells(ui, ext) {
            ext_toggle = Some(toggled);
        }
    });
    let _ = header;
    crate::extension::browser::apply_toggle(world, instance, ext_toggle);

    if let Some(col) = clicked_col
        && let Err(err) = edit_prefs_for(world, root, instance, |p| p.click_sort(col))
    {
        tracing::warn!(target: "regia_editor", "content sort header save: {err}");
    }
    if let Some((col, shown)) = toggle_col
        && let Err(err) = edit_prefs_for(world, root, instance, |p| {
            p.set_shown(col, shown);
        })
    {
        tracing::warn!(target: "regia_editor", "content column context save: {err}");
    }
}

/// Computes the lead `Name` column width that lines up with [`list_header_row`].
#[must_use]
pub fn name_column_width(ui: &egui::Ui, prefs: &ContentBrowserPrefs) -> f32 {
    list_column_layout(ui, prefs).name_w
}

/// Draws the trailing metadata cells (`Kind`, `Size`, `Modified`, `Revision`, `TextureSize`,
/// `Triangles`) of one list row after its `Name` cell.
///
/// Each cell senses click and drag across its full column width and the responses are combined.
/// The caller unions that with the Name cell so a click on Size, Kind, or any other trailing
/// column selects, drags, and opens the row menu. A hover-only label would let the click fall
/// through to the box-select background, which clears the selection.
pub fn draw_trailing_cells(
    ui: &mut egui::Ui,
    world: &World,
    rel: &str,
    prefs: &ContentBrowserPrefs,
    facts: Option<&RowFacts>,
) -> Option<egui::Response> {
    let weak = ui.visuals().weak_text_color();
    let normal = ui.visuals().text_color();
    let mut combined: Option<egui::Response> = None;
    for &col in &prefs.columns {
        if col == ContentColumn::Name {
            continue;
        }
        let width = column_width(ui, prefs, col);
        let (text, color) = match col {
            ContentColumn::Name => continue,
            ContentColumn::Kind => (crate::asset_search::asset_type(rel).to_string(), weak),
            ContentColumn::Size => (
                facts.map_or_else(|| "\u{2013}".to_string(), RowFacts::size_text),
                weak,
            ),
            ContentColumn::Modified => (
                facts.map_or_else(|| "\u{2013}".to_string(), RowFacts::modified_short),
                weak,
            ),
            ContentColumn::Revision => {
                let state = revision_of(world, rel);
                let col_color = if state.as_deref().is_some_and(|s| s != "unchanged") {
                    normal
                } else {
                    weak
                };
                (state.unwrap_or_else(|| "\u{2013}".to_string()), col_color)
            }
            ContentColumn::TextureSize => (
                facts.map_or_else(|| "\u{2013}".to_string(), RowFacts::texture_size_text),
                weak,
            ),
            ContentColumn::Triangles => (
                facts.map_or_else(|| "\u{2013}".to_string(), RowFacts::triangles_text),
                weak,
            ),
        };
        let cell = ui.allocate_ui_with_layout(
            egui::vec2(width, ui.spacing().interact_size.y),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.set_min_width(width);
                ui.add(
                    egui::Label::new(egui::RichText::new(text).small().color(color))
                        .truncate()
                        .selectable(false),
                );
            },
        );
        let response = cell.response.interact(egui::Sense::click_and_drag());
        combined = Some(match combined {
            Some(prev) => prev.union(response),
            None => response,
        });
    }
    combined
}

// ---------------------------------------------------------------------------
// Agent methods (Rule 8: editor.content_columns, editor.content_export_csv, editor.content_lock)
// ---------------------------------------------------------------------------

fn reasoned(code: &str, message: impl Into<String>) -> RpcError {
    crate::asset_ops_agent::reasoned(code, message.into())
}

fn editor_root(world: &World) -> Option<PathBuf> {
    world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|p| p.root.clone())
}

fn parse_instance(params: &Value) -> Result<u8, RpcError> {
    let Some(val) = params.get("instance") else {
        return Ok(0);
    };
    let n = val
        .as_u64()
        .and_then(|v| u8::try_from(v).ok())
        .filter(|&v| v <= MAX_PANEL_INSTANCE)
        .ok_or_else(|| {
            reasoned(
                "content_bad_instance",
                format!("`instance` must be an integer from 0 to {MAX_PANEL_INSTANCE}"),
            )
        })?;
    Ok(n)
}

fn parse_column_list(params: &Value, field: &str) -> Result<Option<Vec<ContentColumn>>, RpcError> {
    let Some(val) = params.get(field) else {
        return Ok(None);
    };
    let arr = val
        .as_array()
        .ok_or_else(|| RpcError::invalid_params(format!("`{field}` must be an array of column names")))?;
    let mut cols = Vec::with_capacity(arr.len());
    for item in arr {
        let name = item
            .as_str()
            .ok_or_else(|| RpcError::invalid_params(format!("`{field}` entries must be strings")))?;
        let col = ContentColumn::from_name(name).ok_or_else(|| {
            reasoned(
                "content_bad_column",
                format!(
                    "unknown column `{name}` (use name, kind, size, modified, revision, texture_size, triangles)"
                ),
            )
        })?;
        cols.push(col);
    }
    Ok(Some(cols))
}

/// Validates a project-relative CSV output path, refusing absolute paths, `..`, backslashes and
/// symlinks whose target leaves `root`.
fn safe_export_path(root: &Path, raw: &str) -> Result<PathBuf, RpcError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\\') || trimmed.starts_with('/') {
        return Err(reasoned(
            "content_export_bad_path",
            format!("invalid export path {raw:?}: use a project-relative .csv path"),
        ));
    }
    let rel = Path::new(trimmed);
    for comp in rel.components() {
        match comp {
            Component::Normal(_) => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(reasoned(
                    "path_outside_project",
                    format!("export path {raw:?} escapes the project directory"),
                ));
            }
            Component::CurDir => {
                return Err(reasoned(
                    "content_export_bad_path",
                    format!("export path {raw:?} must not contain `.` segments"),
                ));
            }
        }
    }
    if rel
        .extension()
        .and_then(|e| e.to_str())
        .is_none_or(|e| !e.eq_ignore_ascii_case("csv"))
    {
        return Err(reasoned(
            "content_export_bad_path",
            format!("export path {raw:?} must end with .csv"),
        ));
    }
    let canon_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let dest = root.join(rel);
    // Walk up to the deepest existing ancestor to verify no symlink escapes the project root.
    let mut check = dest.as_path();
    while !check.exists() {
        let Some(parent) = check.parent() else {
            break;
        };
        check = parent;
    }
    if let Ok(canon_ancestor) = std::fs::canonicalize(check)
        && !canon_ancestor.starts_with(&canon_root)
    {
        return Err(reasoned(
            "path_outside_project",
            format!("export path {raw:?} resolves outside the project directory"),
        ));
    }
    if let Ok(meta) = std::fs::symlink_metadata(&dest)
        && meta.file_type().is_symlink()
    {
        return Err(reasoned(
            "path_outside_project",
            format!("export path {raw:?} must not be a symlink"),
        ));
    }
    Ok(dest)
}

/// Builds the full search query for Content Browser `instance`: uses the explicit `search`
/// parameter when provided (and non-null), otherwise the instance's mirrored search box text,
/// combined with that instance's active `ContentFilter` chips.
fn instance_search_query(world: &World, instance: u8, params: &Value) -> Result<String, RpcError> {
    let typed = match params.get("search") {
        Some(val) if !val.is_null() => val
            .as_str()
            .ok_or_else(|| RpcError::invalid_params("`search` must be a string"))?
            .to_owned(),
        _ => panel_instances::content_search(world, instance),
    };
    let filter = panel_instances::content_filter(world, instance);
    Ok(filter.search_text(&typed))
}

fn content_columns_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let instance = parse_instance(params)?;
    let root = editor_root(world);
    ensure_settings(world, root.as_deref());

    let columns_arg = parse_column_list(params, "columns")?;
    let show_arg = parse_column_list(params, "show")?;
    let hide_arg = parse_column_list(params, "hide")?;
    if let Some(hide) = &hide_arg
        && hide.contains(&ContentColumn::Name)
    {
        return Err(reasoned(
            "content_column_required",
            "the `name` column is always shown and cannot be hidden",
        ));
    }
    let sort_by_arg = match params.get("sort_by") {
        Some(val) => {
            let name = val
                .as_str()
                .ok_or_else(|| RpcError::invalid_params("`sort_by` must be a string"))?;
            Some(
                ContentColumn::from_name(name)
                    .ok_or_else(|| reasoned("content_bad_column", format!("unknown sort column `{name}`")))?,
            )
        }
        None => None,
    };
    let sort_dir_arg = match params.get("sort_direction") {
        Some(val) => {
            let name = val
                .as_str()
                .ok_or_else(|| RpcError::invalid_params("`sort_direction` must be a string"))?;
            Some(SortDirection::from_name(name).ok_or_else(|| {
                reasoned(
                    "content_bad_sort_direction",
                    format!("unknown sort_direction `{name}` (use asc or desc)"),
                )
            })?)
        }
        None => None,
    };
    let click_arg = match params.get("click_header") {
        Some(val) => {
            let name = val
                .as_str()
                .ok_or_else(|| RpcError::invalid_params("`click_header` must be a string"))?;
            Some(
                ContentColumn::from_name(name)
                    .ok_or_else(|| reasoned("content_bad_column", format!("unknown column `{name}`")))?,
            )
        }
        None => None,
    };
    let flat_arg = match params.get("flat") {
        Some(val) => Some(
            val.as_bool()
                .ok_or_else(|| RpcError::invalid_params("`flat` must be a boolean"))?,
        ),
        None => None,
    };

    let mutated = columns_arg.is_some()
        || show_arg.is_some()
        || hide_arg.is_some()
        || sort_by_arg.is_some()
        || sort_dir_arg.is_some()
        || click_arg.is_some()
        || flat_arg.is_some();

    let prefs = if mutated {
        edit_prefs_for(world, root.as_deref(), instance, |p| {
            if let Some(cols) = columns_arg {
                p.columns = cols;
                p.normalize();
            }
            if let Some(show) = show_arg {
                for col in show {
                    p.set_shown(col, true);
                }
            }
            if let Some(hide) = hide_arg {
                for col in hide {
                    p.set_shown(col, false);
                }
            }
            if let Some(col) = sort_by_arg {
                p.sort_by = col;
            }
            if let Some(dir) = sort_dir_arg {
                p.sort_direction = dir;
            }
            if let Some(col) = click_arg {
                p.click_sort(col);
            }
            if let Some(flat) = flat_arg {
                p.flat_view = flat;
            }
        })
        .map_err(|err| reasoned("content_view_save_failed", err))?
    } else {
        prefs_for(world, instance)
    };

    let (file, file_error) = world
        .get_resource::<ContentViewSettings>()
        .map(|s| {
            (
                s.path.as_ref().map(|p| p.display().to_string()),
                s.refuse_save.clone(),
            )
        })
        .unwrap_or((None, None));

    let mut out = json!({
        "instance": instance,
        "columns": prefs.columns.iter().map(|c| c.name()).collect::<Vec<_>>(),
        "sort_by": prefs.sort_by.name(),
        "sort_direction": prefs.sort_direction.name(),
        "flat": prefs.flat_view,
        "file": file,
        "file_error": file_error,
    });

    if params
        .get("include_rows")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        let folder = params.get("folder").and_then(Value::as_str).map_or_else(
            || panel_instances::content_nav_folder(world, instance),
            str::to_owned,
        );
        let search = instance_search_query(world, instance, params)?;
        let limit = params
            .get("limit")
            .and_then(Value::as_u64)
            .map_or(200, |v| (v as usize).min(MAX_ROWS_LIMIT));
        let visible = visible_rows(world, root.as_deref(), &folder, &search, prefs.flat_view);
        let generation = world
            .get_resource::<ContentIndex>()
            .map_or(0, |index| index.generation);
        let mut cache = world.remove_resource::<RowFactsCache>().unwrap_or_default();
        let prev_defer = cache.defer_reads;
        cache.defer_reads = false;
        cache.ensure_paths(root.as_deref(), generation, &visible);
        cache.defer_reads = prev_defer;
        let sorted = sort_rows(&visible, &prefs, &cache, world);
        let rows_json: Vec<Value> = sorted
            .iter()
            .take(limit)
            .map(|(rel, _)| {
                let facts = cache.get(rel);
                json!({
                    "name": file_name(rel),
                    "path": rel,
                    "kind": crate::asset_search::asset_type(rel),
                    "size_bytes": facts.and_then(|f| f.size_bytes),
                    "modified": facts.and_then(RowFacts::modified_iso),
                    "revision": revision_of(world, rel),
                    "texture_size": facts.and_then(|f| f.texture_size).map(|(w, h)| [w, h]),
                    "triangles": facts.and_then(|f| f.triangles),
                })
            })
            .collect();
        world.insert_resource(cache);
        out["rows"] = json!(rows_json);
    }

    Ok(out)
}

fn content_export_csv_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let instance = parse_instance(params)?;
    let root = editor_root(world).ok_or_else(|| {
        RpcError::not_found(
            "no project is open",
            "open a project before exporting the Content Browser view",
        )
    })?;
    ensure_settings(world, Some(&root));
    let mut prefs = prefs_for(world, instance);
    if let Some(flat) = params.get("flat") {
        prefs.flat_view = flat
            .as_bool()
            .ok_or_else(|| RpcError::invalid_params("`flat` must be a boolean"))?;
    }
    let folder = params.get("folder").and_then(Value::as_str).map_or_else(
        || panel_instances::content_nav_folder(world, instance),
        str::to_owned,
    );
    let search = instance_search_query(world, instance, params)?;
    let visible = visible_rows(world, Some(&root), &folder, &search, prefs.flat_view);
    let csv = visible_csv(world, &root, &visible, &prefs);

    let written_path = if let Some(raw_path) = params.get("path") {
        let raw = raw_path
            .as_str()
            .ok_or_else(|| RpcError::invalid_params("`path` must be a string"))?;
        let dest = safe_export_path(&root, raw)?;
        crate::atomic_write::write_atomic(&dest, csv.as_bytes())
            .map_err(|err| reasoned("content_export_io", err))?;
        Some(raw.to_owned())
    } else {
        None
    };

    Ok(json!({
        "instance": instance,
        "path": written_path,
        "rows": visible.len(),
        "columns": prefs.columns.iter().map(|c| c.name()).collect::<Vec<_>>(),
        "csv": csv,
    }))
}

fn content_lock_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let instance = parse_instance(params)?;
    if let Some(val) = params.get("locked") {
        let locked = val
            .as_bool()
            .ok_or_else(|| RpcError::invalid_params("`locked` must be a boolean"))?;
        panel_instances::set_content_lock(world, instance, locked);
    }
    let sync_outcome = if let Some(val) = params.get("sync_asset") {
        let asset = val
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                reasoned(
                    "content_bad_asset_path",
                    "`sync_asset` must be a non-empty asset path",
                )
            })?;
        Some(apply_sync_to_world(world, asset))
    } else {
        None
    };

    let mut out = json!({
        "instance": instance,
        "locked": panel_instances::content_lock(world, instance),
        "folder": panel_instances::content_nav_folder(world, instance),
        "selection": panel_instances::content_selection(world, instance),
    });
    if let Some(outcome) = sync_outcome {
        out["synced_instances"] = json!(outcome.synced);
        out["ignored_locked_instances"] = json!(outcome.ignored_locked);
    }
    Ok(out)
}

/// Agent methods registered by this module: `editor.content_columns`, `editor.content_export_csv`,
/// and `editor.content_lock`.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.content_columns",
                tool: "content_columns",
                description: "Read or update Content Browser list columns (name, kind, size, modified, revision, \
                    texture_size, triangles), sort column and direction (used in both list and grid views), and \
                    flat recursive view. Persists instance 0's settings to .regia/content_view.ron (off the undo \
                    stack). With include_rows: true, returns the sorted visible rows and their metadata.",
                params: &[
                    ParamSchema {
                        name: "columns",
                        kind: "array",
                        required: false,
                        description: "Replace shown columns (name is always kept first).",
                    },
                    ParamSchema {
                        name: "show",
                        kind: "array",
                        required: false,
                        description: "Columns to show.",
                    },
                    ParamSchema {
                        name: "hide",
                        kind: "array",
                        required: false,
                        description: "Columns to hide (name cannot be hidden).",
                    },
                    ParamSchema {
                        name: "sort_by",
                        kind: "string",
                        required: false,
                        description: "name, kind, size, modified, revision, texture_size or triangles.",
                    },
                    ParamSchema {
                        name: "sort_direction",
                        kind: "string",
                        required: false,
                        description: "asc or desc.",
                    },
                    ParamSchema {
                        name: "click_header",
                        kind: "string",
                        required: false,
                        description: "Simulate clicking a column header (flips direction if active, else sorts asc).",
                    },
                    ParamSchema {
                        name: "flat",
                        kind: "boolean",
                        required: false,
                        description: "true: recursive flat asset list with folders hidden; false: folder view.",
                    },
                    ParamSchema {
                        name: "instance",
                        kind: "integer",
                        required: false,
                        description: "Content Browser instance 0..=7 (default 0).",
                    },
                    ParamSchema {
                        name: "include_rows",
                        kind: "boolean",
                        required: false,
                        description: "true: include sorted visible rows and their column metadata.",
                    },
                    ParamSchema {
                        name: "folder",
                        kind: "string",
                        required: false,
                        description: "Folder override when include_rows is true.",
                    },
                    ParamSchema {
                        name: "search",
                        kind: "string",
                        required: false,
                        description: "Search override when include_rows is true.",
                    },
                    ParamSchema {
                        name: "limit",
                        kind: "integer",
                        required: false,
                        description: "Max rows returned when include_rows is true (default 200, max 5000).",
                    },
                ],
                result: "{ instance, columns, sort_by, sort_direction, flat, file, file_error, rows? }",
                mutating: true,
                permission: Permission::Assets,
            },
            content_columns_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.content_export_csv",
                tool: "content_export_csv",
                description: "Export the currently visible Content Browser rows (in current sorted order with \
                    shown columns) to RFC 4180 CSV. Writes atomically when path is given, or returns the CSV \
                    text directly.",
                params: &[
                    ParamSchema {
                        name: "path",
                        kind: "string",
                        required: false,
                        description: "Project-relative .csv output path (optional; omit to return CSV text only).",
                    },
                    ParamSchema {
                        name: "folder",
                        kind: "string",
                        required: false,
                        description: "Folder override (defaults to the browser's current folder).",
                    },
                    ParamSchema {
                        name: "search",
                        kind: "string",
                        required: false,
                        description: "Search query combined with active filter chips.",
                    },
                    ParamSchema {
                        name: "flat",
                        kind: "boolean",
                        required: false,
                        description: "Flat recursive view override.",
                    },
                    ParamSchema {
                        name: "instance",
                        kind: "integer",
                        required: false,
                        description: "Content Browser instance 0..=7 (default 0).",
                    },
                ],
                result: "{ instance, path, rows, columns, csv }",
                mutating: true,
                permission: Permission::Assets,
            },
            content_export_csv_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.content_lock",
                tool: "content_lock",
                description: "Read or set the folder lock of a Content Browser instance (0..=7), and optionally \
                    trigger sync-to-asset across open browsers (locked browsers ignore sync-to-asset).",
                params: &[
                    ParamSchema {
                        name: "instance",
                        kind: "integer",
                        required: false,
                        description: "Content Browser instance 0..=7 (default 0).",
                    },
                    ParamSchema {
                        name: "locked",
                        kind: "boolean",
                        required: false,
                        description: "true to lock this browser to its folder; false to unlock.",
                    },
                    ParamSchema {
                        name: "sync_asset",
                        kind: "string",
                        required: false,
                        description: "Project-relative asset path to sync across all unlocked Content Browsers.",
                    },
                ],
                result: "{ instance, locked, folder, selection, synced_instances?, ignored_locked_instances? }",
                mutating: true,
                permission: Permission::EditScene,
            },
            content_lock_method as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::content_actions::ContentSelection;
    use crate::dnd::ContentKind;
    use crate::shell::{InstancedPanel, Panel};

    fn minimal_png(width: u32, height: u32) -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(width, height, image::Rgba([200, 100, 50, 255]));
        let mut out = Vec::new();
        let mut cursor = std::io::Cursor::new(&mut out);
        img.write_to(&mut cursor, image::ImageFormat::Png).unwrap();
        out
    }

    fn minimal_gltf(triangles: usize) -> Vec<u8> {
        let vertex_count = triangles * 3;
        let json = json!({
            "asset": { "version": "2.0" },
            "buffers": [{ "byteLength": vertex_count * 12 }],
            "bufferViews": [{ "buffer": 0, "byteOffset": 0, "byteLength": vertex_count * 12 }],
            "accessors": [{
                "bufferView": 0,
                "componentType": 5126,
                "count": vertex_count,
                "type": "VEC3"
            }],
            "meshes": [{
                "primitives": [{
                    "attributes": { "POSITION": 0 },
                    "mode": 4
                }]
            }]
        });
        serde_json::to_vec(&json).unwrap()
    }

    fn sample_project(tag: &str) -> PathBuf {
        let root = regia_test_utils::unique_temp_dir(tag);
        std::fs::create_dir_all(root.join("assets/props/sub")).unwrap();
        std::fs::create_dir_all(root.join("assets/textures")).unwrap();
        std::fs::write(root.join("assets/textures/small.png"), minimal_png(8, 8)).unwrap();
        std::fs::write(root.join("assets/textures/large.png"), minimal_png(64, 32)).unwrap();
        std::fs::write(root.join("assets/props/crate.gltf"), minimal_gltf(12)).unwrap();
        std::fs::write(root.join("assets/props/sub/pillar.gltf"), minimal_gltf(48)).unwrap();
        std::fs::write(
            root.join("assets/props/sub/note.material.ron"),
            b"(base_color: (1,1,1,1))",
        )
        .unwrap();
        std::fs::write(root.join("assets/root.material.ron"), b"(base_color: (0,0,0,1))").unwrap();
        root
    }

    fn reason(err: &RpcError) -> &str {
        err.data
            .as_ref()
            .and_then(|d| d.get("reason"))
            .and_then(Value::as_str)
            .unwrap_or("")
    }

    /// AST-03: clicking a column header sorts by any column ascending/descending, including
    /// kind-specific facts (texture size, triangle count) and revision state.
    #[test]
    fn clicking_column_header_sorts_all_columns_and_toggles_direction() {
        let root = sample_project("ast03_sort");
        let mut world = World::new();
        let mut rev = BTreeMap::new();
        rev.insert("assets/props/crate.gltf".to_string(), "modified".to_string());
        rev.insert("assets/textures/small.png".to_string(), "added".to_string());
        world.insert_resource(crate::content_actions::AssetRevisionStates(rev));

        let rows = vec![
            ("assets/textures/small.png".to_string(), ContentKind::Other),
            ("assets/textures/large.png".to_string(), ContentKind::Other),
            ("assets/props/crate.gltf".to_string(), ContentKind::Mesh),
            ("assets/props/sub/pillar.gltf".to_string(), ContentKind::Mesh),
        ];
        let mut cache = RowFactsCache::default();
        cache.ensure_paths(Some(&root), 1, &rows);

        let mut prefs = ContentBrowserPrefs::default();
        prefs.click_sort(ContentColumn::Triangles);
        assert_eq!(prefs.sort_by, ContentColumn::Triangles);
        assert_eq!(prefs.sort_direction, SortDirection::Ascending);
        let asc = sort_rows(&rows, &prefs, &cache, &world);
        assert_eq!(asc[0].0, "assets/props/crate.gltf");
        assert_eq!(asc[1].0, "assets/props/sub/pillar.gltf");

        prefs.click_sort(ContentColumn::Triangles);
        assert_eq!(prefs.sort_direction, SortDirection::Descending);
        let desc = sort_rows(&rows, &prefs, &cache, &world);
        assert_eq!(desc[0].0, "assets/props/sub/pillar.gltf");
        assert_eq!(desc[1].0, "assets/props/crate.gltf");

        prefs.click_sort(ContentColumn::TextureSize);
        prefs.click_sort(ContentColumn::TextureSize);
        let tex_desc = sort_rows(&rows, &prefs, &cache, &world);
        assert_eq!(tex_desc[0].0, "assets/textures/large.png");
        assert_eq!(tex_desc[1].0, "assets/textures/small.png");

        // Revision column sorts tracked entries first.
        prefs.click_sort(ContentColumn::Revision);
        let rev_asc = sort_rows(&rows, &prefs, &cache, &world);
        assert_eq!(rev_asc[0].0, "assets/textures/small.png");
        assert_eq!(rev_asc[1].0, "assets/props/crate.gltf");

        // Kind and Size columns sort deterministically too.
        prefs.click_sort(ContentColumn::Kind);
        let kind_asc = sort_rows(&rows, &prefs, &cache, &world);
        assert_eq!(kind_asc[0].0, "assets/props/crate.gltf");
        assert_eq!(kind_asc[1].0, "assets/props/sub/pillar.gltf");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// AST-03: sort order and chosen columns persist per project in `.regia/content_view.ron`,
    /// and a malformed view file is left untouched on disk.
    #[test]
    fn sort_and_columns_persist_per_project_in_content_view_ron() {
        let root = sample_project("ast03_persist");
        let file = root.join(VIEW_STATE_FILE);
        let mut settings = ContentViewSettings::load(&file);
        settings.path = Some(file.clone());
        settings.root = Some(root.clone());
        assert!(settings.prefs.set_shown(ContentColumn::Modified, false));
        assert!(!settings.prefs.set_shown(ContentColumn::Name, false));
        settings.prefs.click_sort(ContentColumn::Size);
        settings.prefs.click_sort(ContentColumn::Size);
        settings.save().expect("save");

        let loaded = ContentViewSettings::load(&file);
        assert!(!loaded.prefs.shows(ContentColumn::Modified));
        assert!(loaded.prefs.shows(ContentColumn::Size));
        assert!(loaded.prefs.shows(ContentColumn::Name));
        assert_eq!(loaded.prefs.sort_by, ContentColumn::Size);
        assert_eq!(loaded.prefs.sort_direction, SortDirection::Descending);

        // A corrupt file refuses save and is preserved byte for byte.
        let corrupt = b"not valid ron {{{";
        std::fs::write(&file, corrupt).unwrap();
        let bad = ContentViewSettings::load(&file);
        assert!(bad.refuse_save.is_some());
        assert!(bad.save().is_err());
        assert_eq!(std::fs::read(&file).unwrap(), corrupt);

        let _ = std::fs::remove_dir_all(&root);
    }

    /// AST-03: CSV export writes the currently visible rows in sorted order with shown columns.
    #[test]
    fn csv_export_writes_visible_sorted_rows_and_shown_columns() {
        let root = sample_project("ast03_csv");
        let mut world = World::new();
        let rows = vec![
            ("assets/textures/small.png".to_string(), ContentKind::Other),
            ("assets/textures/large.png".to_string(), ContentKind::Other),
        ];
        let mut prefs = ContentBrowserPrefs::default();
        prefs.set_shown(ContentColumn::Triangles, false);
        prefs.sort_by = ContentColumn::TextureSize;
        prefs.sort_direction = SortDirection::Descending;

        let csv_path = root.join("exports/view.csv");
        let count = export_csv_file(&mut world, &root, &csv_path, &rows, &prefs).expect("export");
        assert_eq!(count, 2);
        let text = std::fs::read_to_string(&csv_path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3, "{text}");
        assert!(
            !lines[0].contains("triangles"),
            "hidden column omitted: {}",
            lines[0]
        );
        assert!(
            lines[1].contains("large.png") && lines[1].contains("64x32"),
            "{}",
            lines[1]
        );
        assert!(
            lines[2].contains("small.png") && lines[2].contains("8x8"),
            "{}",
            lines[2]
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// AST-03 + AST-13 + AST-14: agent methods `editor.content_columns`,
    /// `editor.content_export_csv`, and `editor.content_lock` plus error codes and undo invariance.
    #[test]
    fn agent_methods_configure_columns_export_csv_and_lock_without_undo() {
        let root = sample_project("ast03_agent");
        let mut world = World::new();
        world.insert_resource(crate::agent_ext::EditorProject {
            root: Some(root.clone()),
        });
        world.insert_resource(crate::command::UndoStack::default());

        let out = content_columns_method(
            &mut world,
            &json!({
                "hide": ["modified"],
                "click_header": "triangles",
                "flat": true,
                "include_rows": true,
                "folder": "assets/props",
            }),
        )
        .expect("columns");
        assert_eq!(out["sort_by"], "triangles");
        assert_eq!(out["sort_direction"], "asc");
        assert_eq!(out["flat"], true);
        assert_eq!(out["rows"][0]["path"], "assets/props/crate.gltf");
        assert_eq!(out["rows"][0]["triangles"], 12);
        assert_eq!(out["rows"][1]["path"], "assets/props/sub/pillar.gltf");
        assert_eq!(out["rows"][1]["triangles"], 48);

        // Clicking header again flips to descending.
        let flipped = content_columns_method(&mut world, &json!({ "click_header": "triangles" })).unwrap();
        assert_eq!(flipped["sort_direction"], "desc");

        // Refusals.
        assert_eq!(
            reason(&content_columns_method(&mut world, &json!({ "hide": ["name"] })).unwrap_err()),
            "content_column_required"
        );
        assert_eq!(
            reason(&content_columns_method(&mut world, &json!({ "sort_by": "nope" })).unwrap_err()),
            "content_bad_column"
        );
        assert_eq!(
            reason(
                &content_columns_method(&mut world, &json!({ "sort_direction": "sideways" })).unwrap_err()
            ),
            "content_bad_sort_direction"
        );
        assert_eq!(
            reason(&content_columns_method(&mut world, &json!({ "instance": 99 })).unwrap_err()),
            "content_bad_instance"
        );

        // CSV export agent method and path refusal.
        let exported = content_export_csv_method(
            &mut world,
            &json!({ "path": "exports/props.csv", "folder": "assets/props" }),
        )
        .expect("export csv");
        assert_eq!(exported["rows"], 3);
        assert!(root.join("exports/props.csv").is_file());
        assert_eq!(
            reason(&content_export_csv_method(&mut world, &json!({ "path": "../escape.csv" })).unwrap_err()),
            "path_outside_project"
        );
        assert_eq!(
            reason(
                &content_export_csv_method(&mut world, &json!({ "path": "exports/out.txt" })).unwrap_err()
            ),
            "content_export_bad_path"
        );

        // Lock agent method across two instances.
        panel_instances::set_content_nav_folder(&mut world, 0, "assets/props");
        panel_instances::set_content_nav_folder(&mut world, 1, "assets/textures");
        let locked = content_lock_method(
            &mut world,
            &json!({ "instance": 0, "locked": true, "sync_asset": "assets/props/sub/pillar.gltf" }),
        )
        .expect("lock");
        assert_eq!(locked["locked"], true);
        assert_eq!(locked["ignored_locked_instances"], json!([0]));
        assert_eq!(locked["synced_instances"], json!([1]));
        assert_eq!(panel_instances::content_nav_folder(&world, 0), "assets/props");
        assert_eq!(panel_instances::content_nav_folder(&world, 1), "assets/props/sub");

        // View edits stay off the undo stack.
        assert_eq!(world.resource::<crate::command::UndoStack>().undo_depth(), 0);

        let _ = std::fs::remove_dir_all(&root);
    }

    /// AST-13: flat recursive view shows every asset in current folder + subfolders, persists, and
    /// applies filters and search to the flat list.
    #[test]
    fn flat_view_shows_recursive_assets_persists_and_applies_filters_and_search() {
        let root = sample_project("ast13_flat");
        let mut world = World::new();

        let direct = visible_rows(&mut world, Some(&root), "assets/props", "", false);
        assert_eq!(direct.len(), 1, "direct children only: {direct:?}");

        let flat_all = visible_rows(&mut world, Some(&root), "assets/props", "", true);
        let flat_paths: Vec<&str> = flat_all.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(
            flat_paths,
            vec![
                "assets/props/crate.gltf",
                "assets/props/sub/note.material.ron",
                "assets/props/sub/pillar.gltf",
            ]
        );

        // Filters (ContentFilter kind chip) and search apply strictly to the flat folder subtree.
        let flat_meshes = visible_rows(&mut world, Some(&root), "assets/props", "type:mesh", true);
        let mesh_paths: Vec<&str> = flat_meshes.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(
            mesh_paths,
            vec!["assets/props/crate.gltf", "assets/props/sub/pillar.gltf"]
        );

        let flat_search = visible_rows(&mut world, Some(&root), "assets/props", "pillar", true);
        assert_eq!(flat_search.len(), 1);
        assert_eq!(flat_search[0].0, "assets/props/sub/pillar.gltf");

        // Outside assets never leak into a subfolder's flat search.
        let outside = visible_rows(&mut world, Some(&root), "assets/props", "small", true);
        assert!(
            outside.is_empty(),
            "textures/small.png is outside assets/props: {outside:?}"
        );

        // Persists in `.regia/content_view.ron`.
        let file = root.join(VIEW_STATE_FILE);
        let mut settings = ContentViewSettings::load(&file);
        settings.path = Some(file.clone());
        settings.prefs.flat_view = true;
        settings.save().expect("save");
        assert!(ContentViewSettings::load(&file).prefs.flat_view);

        let _ = std::fs::remove_dir_all(&root);
    }

    /// AST-14: two Content Browsers keep independent folder, search and selection, and a locked one
    /// ignores sync-to-asset while an unlocked one follows it.
    #[test]
    fn two_content_browsers_keep_independent_state_and_lock_ignores_sync() {
        let root = sample_project("ast14_multi_lock");
        let mut world = World::new();
        world
            .get_resource_or_insert_with(ContentSelection::default)
            .set(["assets/props/crate.gltf".to_string()]);

        let second = Panel::Instance(InstancedPanel::Content, 1);
        panel_instances::with_instance(&mut world, second, |world| {
            let sel = world.get_resource_or_insert_with(ContentSelection::default);
            assert!(
                sel.paths().is_empty(),
                "instance 1 starts with its own empty selection"
            );
            world
                .resource_mut::<ContentSelection>()
                .set(["assets/textures/small.png".to_string()]);
        });
        assert_eq!(
            world.resource::<ContentSelection>().paths(),
            ["assets/props/crate.gltf"],
            "instance 0 keeps its selection"
        );
        panel_instances::with_instance(&mut world, second, |world| {
            assert_eq!(
                world.resource::<ContentSelection>().paths(),
                ["assets/textures/small.png"],
                "instance 1 keeps its own selection"
            );
        });

        let mut primary = ContentBrowserState {
            project_root: Some(root.clone()),
            folder: "assets/props".to_string(),
            search: "crate".to_string(),
            ..Default::default()
        };
        let mut instances = ShellInstances::default();
        instances.content.insert(
            1,
            ContentBrowserState {
                project_root: Some(root.clone()),
                folder: "assets/textures".to_string(),
                search: "small".to_string(),
                ..Default::default()
            },
        );

        // Lock instance 0 to assets/props; sync-to-asset moves instance 1 only.
        panel_instances::set_content_lock(&mut world, 0, true);
        let outcome = apply_sync_to_asset(
            &mut world,
            &mut primary,
            &mut instances,
            "assets/props/sub/pillar.gltf",
        );
        assert_eq!(outcome.ignored_locked, vec![0]);
        assert_eq!(outcome.synced, vec![1]);
        assert_eq!(primary.folder, "assets/props", "locked primary stayed put");
        assert_eq!(
            instances.content[&1].folder, "assets/props/sub",
            "unlocked secondary moved"
        );

        // Flip locks: unlock instance 0, lock instance 1.
        panel_instances::set_content_lock(&mut world, 0, false);
        panel_instances::set_content_lock(&mut world, 1, true);
        let outcome2 = apply_sync_to_asset(
            &mut world,
            &mut primary,
            &mut instances,
            "assets/textures/large.png",
        );
        assert_eq!(outcome2.synced, vec![0]);
        assert_eq!(outcome2.ignored_locked, vec![1]);
        assert_eq!(primary.folder, "assets/textures");
        assert_eq!(instances.content[&1].folder, "assets/props/sub");

        // Closing instance 1 drops its state cleanly.
        panel_instances::drop_world_state(&mut world, InstancedPanel::Content, 1);
        assert!(!panel_instances::content_lock(&world, 1));
        assert!(panel_instances::content_selection(&world, 1).is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }

    /// AST-03 + AST-13: rendering the Content Browser panel in list and grid modes performs zero
    /// synchronous disk metadata reads on the UI thread (worker defers them) and hides the folder
    /// tree in flat mode.
    #[test]
    fn list_and_grid_panel_render_defers_disk_reads_and_flat_hides_folders() {
        let root = sample_project("ast03_ui_headless");
        let mut world = World::new();
        let mut state = ContentBrowserState {
            project_root: Some(root.clone()),
            folder: "assets/props".to_string(),
            ..Default::default()
        };
        let mut open = crate::level_io::new_level(&mut world);
        let ctx = egui::Context::default();
        let screen = egui::vec2(1200.0, 800.0);

        // List view render: folder tree is visible and row facts do not read disk synchronously.
        let list_nodes = run_browser(&ctx, &mut world, &mut state, &mut open, screen, vec![]);
        assert!(
            list_nodes.iter().any(|n| n.text.contains("Favorites")),
            "folder pane must render when flat_view is off"
        );
        assert_eq!(
            world
                .get_resource::<RowFactsCache>()
                .map_or(0, |c| c.ui_disk_reads),
            0,
            "panel must never read row facts synchronously on the UI thread"
        );

        // Flat view + grid view render: the left folder pane is hidden.
        edit_prefs_for(&mut world, Some(&root), 0, |p| p.flat_view = true).unwrap();
        world.insert_resource(crate::content::ContentView {
            grid: true,
            tile: 96.0,
        });
        let flat_nodes = run_browser(&ctx, &mut world, &mut state, &mut open, screen, vec![]);
        assert!(
            !flat_nodes.iter().any(|n| n.text.contains("Favorites")),
            "folder pane must be hidden when flat_view is on"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// AST-03 + AST-14: `editor.content_columns { include_rows: true }` and
    /// `editor.content_export_csv` honor the panel's typed search box and each instance's own
    /// `ContentFilter` chips when `search` is omitted.
    #[test]
    fn agent_columns_and_csv_honor_panel_search_and_instance_filter() {
        let root = sample_project("ast03_search_and_instance_filter");
        let mut world = World::new();
        world.insert_resource(crate::agent_ext::EditorProject {
            root: Some(root.clone()),
        });
        let mut open = crate::level_io::new_level(&mut world);
        let ctx = egui::Context::default();

        // Failure A: instance 0 has flat view in assets/props with typed search "pillar".
        edit_prefs_for(&mut world, Some(&root), 0, |p| p.flat_view = true).unwrap();
        let mut primary = ContentBrowserState {
            project_root: Some(root.clone()),
            folder: "assets/props".to_string(),
            search: "pillar".to_string(),
            ..Default::default()
        };
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                crate::content::content_browser_panel(ui, &mut world, &mut primary, &mut open);
            });
        });
        out.textures_delta.clear();

        let cols0 = content_columns_method(&mut world, &json!({ "instance": 0, "include_rows": true }))
            .expect("columns instance 0");
        let rows0: Vec<&str> = cols0["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["path"].as_str().unwrap())
            .collect();
        assert_eq!(rows0, vec!["assets/props/sub/pillar.gltf"]);

        let csv0 = content_export_csv_method(
            &mut world,
            &json!({ "instance": 0, "path": "exports/pillar.csv" }),
        )
        .expect("csv instance 0");
        assert_eq!(csv0["rows"], 1);
        let csv0_text = std::fs::read_to_string(root.join("exports/pillar.csv")).unwrap();
        assert!(csv0_text.contains("pillar.gltf"), "{csv0_text}");
        assert!(!csv0_text.contains("crate.gltf"), "{csv0_text}");

        // Failure B: instance 0 has chip `type:mesh`; instance 2 has chip `type:texture` in flat
        // root `assets/` (first with empty typed search, then with typed search "large").
        let mut mesh_filter = crate::content_index::ContentFilter::default();
        mesh_filter.toggle_kind("mesh");
        world.insert_resource(mesh_filter);

        edit_prefs_for(&mut world, Some(&root), 2, |p| p.flat_view = true).unwrap();
        let inst2_panel = Panel::Instance(InstancedPanel::Content, 2);
        let mut secondary = ContentBrowserState {
            project_root: Some(root.clone()),
            folder: String::new(),
            search: String::new(),
            ..Default::default()
        };
        panel_instances::with_instance(&mut world, inst2_panel, |world| {
            let mut tex_filter = crate::content_index::ContentFilter::default();
            tex_filter.toggle_kind("texture");
            world.insert_resource(tex_filter);
            let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    crate::content::content_browser_panel(ui, world, &mut secondary, &mut open);
                });
            });
            out.textures_delta.clear();
        });

        let cols2_all = content_columns_method(&mut world, &json!({ "instance": 2, "include_rows": true }))
            .expect("columns instance 2");
        let rows2_all: Vec<&str> = cols2_all["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["path"].as_str().unwrap())
            .collect();
        assert_eq!(
            rows2_all,
            vec!["assets/textures/large.png", "assets/textures/small.png"]
        );

        let csv2_all =
            content_export_csv_method(&mut world, &json!({ "instance": 2 })).expect("csv instance 2");
        assert_eq!(csv2_all["rows"], 2);
        let csv2_all_text = csv2_all["csv"].as_str().unwrap();
        assert!(csv2_all_text.contains("large.png"), "{csv2_all_text}");
        assert!(csv2_all_text.contains("small.png"), "{csv2_all_text}");
        assert!(!csv2_all_text.contains("crate.gltf"), "{csv2_all_text}");

        // Now type "large" into instance 2's search box and redraw.
        secondary.search = "large".to_string();
        panel_instances::with_instance(&mut world, inst2_panel, |world| {
            let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    crate::content::content_browser_panel(ui, world, &mut secondary, &mut open);
                });
            });
            out.textures_delta.clear();
        });

        let cols2 = content_columns_method(&mut world, &json!({ "instance": 2, "include_rows": true }))
            .expect("columns instance 2 filtered");
        let rows2: Vec<&str> = cols2["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["path"].as_str().unwrap())
            .collect();
        assert_eq!(rows2, vec!["assets/textures/large.png"]);

        let csv2 = content_export_csv_method(&mut world, &json!({ "instance": 2 }))
            .expect("csv instance 2 filtered");
        assert_eq!(csv2["rows"], 1);
        let csv2_text = csv2["csv"].as_str().unwrap();
        assert!(csv2_text.contains("large.png"), "{csv2_text}");
        assert!(!csv2_text.contains("small.png"), "{csv2_text}");
        assert!(!csv2_text.contains("crate.gltf"), "{csv2_text}");

        // Explicit `search` overrides the panel's typed search while keeping instance 2's chips.
        let cols2_override = content_columns_method(
            &mut world,
            &json!({ "instance": 2, "include_rows": true, "search": "small" }),
        )
        .expect("columns instance 2 explicit search");
        let rows2_override: Vec<&str> = cols2_override["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["path"].as_str().unwrap())
            .collect();
        assert_eq!(rows2_override, vec!["assets/textures/small.png"]);

        // Clearing `state.search` and redrawing clears the stored search for instance 2.
        secondary.search.clear();
        panel_instances::with_instance(&mut world, inst2_panel, |world| {
            let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    crate::content::content_browser_panel(ui, world, &mut secondary, &mut open);
                });
            });
            out.textures_delta.clear();
        });
        let cols2_cleared =
            content_columns_method(&mut world, &json!({ "instance": 2, "include_rows": true }))
                .expect("columns instance 2 cleared");
        let rows2_cleared: Vec<&str> = cols2_cleared["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["path"].as_str().unwrap())
            .collect();
        assert_eq!(
            rows2_cleared,
            vec!["assets/textures/large.png", "assets/textures/small.png"]
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// AST-14: opening a secondary Content Browser snapshots instance 0's preferences on first
    /// draw so subsequent flat/column/sort edits on instance 0 do not mutate the secondary browser.
    #[test]
    fn secondary_instance_prefs_snapshot_on_first_draw_and_ignore_primary_edits() {
        let root = sample_project("ast14_prefs_isolation");
        let mut world = World::new();
        let mut open = crate::level_io::new_level(&mut world);
        let ctx = egui::Context::default();

        let inst1 = Panel::Instance(InstancedPanel::Content, 1);
        let mut secondary = ContentBrowserState {
            project_root: Some(root.clone()),
            folder: "assets/props".to_string(),
            ..Default::default()
        };
        panel_instances::with_instance(&mut world, inst1, |world| {
            let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    crate::content::content_browser_panel(ui, world, &mut secondary, &mut open);
                });
            });
            out.textures_delta.clear();
        });

        edit_prefs_for(&mut world, Some(&root), 0, |p| {
            p.flat_view = true;
            p.sort_by = ContentColumn::Size;
        })
        .unwrap();
        assert!(prefs_for(&world, 0).flat_view);
        assert_eq!(prefs_for(&world, 0).sort_by, ContentColumn::Size);
        assert!(
            !prefs_for(&world, 1).flat_view,
            "instance 1 must keep its snapshot when instance 0 toggles flat view"
        );
        assert_eq!(prefs_for(&world, 1).sort_by, ContentColumn::Name);

        let _ = std::fs::remove_dir_all(&root);
    }

    /// One AccessKit node a screen reader would speak, with its on-screen bounds.
    struct Spoken {
        text: String,
        rect: egui::Rect,
    }

    fn spoken_nodes(update: &egui::accesskit::TreeUpdate) -> Vec<Spoken> {
        update
            .nodes
            .iter()
            .filter_map(|(_, node)| {
                let text = if node.role() == egui::accesskit::Role::Label {
                    node.value().map(str::to_owned)
                } else {
                    node.label().map(str::to_owned)
                }?;
                let bounds = node.bounds()?;
                Some(Spoken {
                    text,
                    rect: egui::Rect::from_min_max(
                        egui::pos2(bounds.x0 as f32, bounds.y0 as f32),
                        egui::pos2(bounds.x1 as f32, bounds.y1 as f32),
                    ),
                })
            })
            .collect()
    }

    fn run_browser(
        ctx: &egui::Context,
        world: &mut World,
        state: &mut ContentBrowserState,
        open: &mut crate::level_io::OpenLevel,
        screen: egui::Vec2,
        events: Vec<egui::Event>,
    ) -> Vec<Spoken> {
        run_browser_at(ctx, world, state, open, screen, None, events)
    }

    fn run_browser_at(
        ctx: &egui::Context,
        world: &mut World,
        state: &mut ContentBrowserState,
        open: &mut crate::level_io::OpenLevel,
        screen: egui::Vec2,
        time: Option<f64>,
        events: Vec<egui::Event>,
    ) -> Vec<Spoken> {
        ctx.enable_accesskit();
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, screen)),
                time,
                events,
                ..egui::RawInput::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    crate::content::content_browser_panel(ui, world, state, open);
                });
            },
        );
        out.textures_delta.clear();
        spoken_nodes(&out.platform_output.accesskit_update.expect("accesskit is on"))
    }

    fn pointer(pos: egui::Pos2, button: egui::PointerButton, pressed: bool) -> egui::Event {
        egui::Event::PointerButton {
            pos,
            button,
            pressed,
            modifiers: egui::Modifiers::NONE,
        }
    }

    /// A click on a trailing column (Kind, Size, …) selects that row and opens its menu.
    /// The name cell is not the only hit target: the rest of the row must not fall through
    /// to the box-select background, which would clear the selection.
    #[test]
    fn trailing_column_click_selects_row_and_opens_its_menu() {
        let root = sample_project("ast03_trailing_click");
        let mut world = World::new();
        let mut open = crate::level_io::new_level(&mut world);
        edit_prefs_for(&mut world, Some(&root), 0, |p| p.flat_view = true).unwrap();
        world
            .get_resource_or_insert_with(ContentSelection::default)
            .set(["assets/props/crate.gltf".to_string()]);
        let mut state = ContentBrowserState {
            project_root: Some(root.clone()),
            folder: "assets/props".to_string(),
            ..Default::default()
        };
        let ctx = egui::Context::default();
        let screen = egui::vec2(1600.0, 900.0);
        let nodes = run_browser(&ctx, &mut world, &mut state, &mut open, screen, vec![]);
        let labels: Vec<&str> = nodes.iter().map(|n| n.text.as_str()).collect();
        let pillar = nodes
            .iter()
            .find(|n| n.text.contains("pillar"))
            .unwrap_or_else(|| panic!("pillar row missing from {labels:?}"));
        let mesh = nodes
            .iter()
            .filter(|n| n.text == "mesh")
            .min_by(|a, b| {
                let da = (a.rect.center().y - pillar.rect.center().y).abs();
                let db = (b.rect.center().y - pillar.rect.center().y).abs();
                da.total_cmp(&db)
            })
            .unwrap_or_else(|| panic!("kind cell missing from {labels:?}"));
        assert!(
            mesh.rect.center().x > pillar.rect.center().x + 40.0,
            "kind cell {:?} should sit to the right of the name {:?}",
            mesh.rect,
            pillar.rect
        );
        let at = mesh.rect.center();
        run_browser(
            &ctx,
            &mut world,
            &mut state,
            &mut open,
            screen,
            vec![egui::Event::PointerMoved(at)],
        );
        run_browser(
            &ctx,
            &mut world,
            &mut state,
            &mut open,
            screen,
            vec![pointer(at, egui::PointerButton::Primary, true)],
        );
        run_browser(
            &ctx,
            &mut world,
            &mut state,
            &mut open,
            screen,
            vec![pointer(at, egui::PointerButton::Primary, false)],
        );
        assert_eq!(
            world.resource::<ContentSelection>().paths(),
            ["assets/props/sub/pillar.gltf"],
            "a click on the Kind cell selects that asset"
        );

        run_browser(
            &ctx,
            &mut world,
            &mut state,
            &mut open,
            screen,
            vec![pointer(at, egui::PointerButton::Secondary, true)],
        );
        let menu = run_browser(
            &ctx,
            &mut world,
            &mut state,
            &mut open,
            screen,
            vec![pointer(at, egui::PointerButton::Secondary, false)],
        );
        let menu_labels: Vec<&str> = menu.iter().map(|n| n.text.as_str()).collect();
        assert!(
            menu_labels.contains(&"Copy path"),
            "right-click on the Kind cell opens the row menu, saw {menu_labels:?}"
        );

        // Close the popup with Escape, then verify drag from the Kind cell sets ContentDrag.
        run_browser(
            &ctx,
            &mut world,
            &mut state,
            &mut open,
            screen,
            vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        run_browser(
            &ctx,
            &mut world,
            &mut state,
            &mut open,
            screen,
            vec![
                egui::Event::PointerMoved(at),
                pointer(at, egui::PointerButton::Primary, true),
            ],
        );
        run_browser(
            &ctx,
            &mut world,
            &mut state,
            &mut open,
            screen,
            vec![egui::Event::PointerMoved(at + egui::vec2(24.0, 0.0))],
        );
        let payload = egui::DragAndDrop::payload::<crate::dnd::ContentDrag>(&ctx);
        assert_eq!(
            payload.as_deref().map(|p| p.path.as_str()),
            Some("assets/props/sub/pillar.gltf"),
            "dragging from the Kind cell must carry the row's ContentDrag payload"
        );
        run_browser(
            &ctx,
            &mut world,
            &mut state,
            &mut open,
            screen,
            vec![pointer(
                at + egui::vec2(24.0, 0.0),
                egui::PointerButton::Primary,
                false,
            )],
        );

        // Double-click on the Kind cell opens the asset (advance time well past prior clicks so
        // egui counts this pair as a clean double-click rather than a triple-click).
        state.view_request = None;
        run_browser_at(
            &ctx,
            &mut world,
            &mut state,
            &mut open,
            screen,
            Some(5.0),
            vec![egui::Event::PointerMoved(at)],
        );
        for (press_t, release_t) in [(5.05, 5.08), (5.12, 5.15)] {
            run_browser_at(
                &ctx,
                &mut world,
                &mut state,
                &mut open,
                screen,
                Some(press_t),
                vec![pointer(at, egui::PointerButton::Primary, true)],
            );
            run_browser_at(
                &ctx,
                &mut world,
                &mut state,
                &mut open,
                screen,
                Some(release_t),
                vec![pointer(at, egui::PointerButton::Primary, false)],
            );
        }
        assert_eq!(
            state.view_request.as_deref(),
            Some("assets/props/sub/pillar.gltf"),
            "double-clicking the Kind cell must open the asset"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A dock about 480 px wide must scroll horizontally so Kind through Triangles, and their
    /// headers, can be brought on screen together.
    #[test]
    fn narrow_list_scrolls_horizontally_and_keeps_header_aligned() {
        let root = sample_project("ast03_narrow_scroll");
        let mut world = World::new();
        let mut open = crate::level_io::new_level(&mut world);
        edit_prefs_for(&mut world, Some(&root), 0, |p| p.flat_view = true).unwrap();
        let mut state = ContentBrowserState {
            project_root: Some(root.clone()),
            folder: "assets/props".to_string(),
            ..Default::default()
        };
        let ctx = egui::Context::default();
        let screen = egui::vec2(480.0, 800.0);
        let before = run_browser(&ctx, &mut world, &mut state, &mut open, screen, vec![]);
        let before_labels: Vec<&str> = before.iter().map(|n| n.text.as_str()).collect();
        let tri_before = before
            .iter()
            .find(|n| n.text.contains("Triangles"))
            .unwrap_or_else(|| panic!("Triangles header missing from {before_labels:?}"));
        assert!(
            tri_before.rect.left() > screen.x - 8.0,
            "at 480 px the Triangles header starts off screen (x {}), got {:?}",
            tri_before.rect.left(),
            tri_before.rect
        );
        let hover = before
            .iter()
            .find(|n| n.text.contains("crate"))
            .map(|n| n.rect.center())
            .unwrap_or_else(|| panic!("name cell missing from {before_labels:?}"));
        let mut wheel = vec![egui::Event::PointerMoved(hover)];
        for _ in 0..80 {
            wheel.push(egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(-7.0, 0.0),
                phase: egui::TouchPhase::Move,
                modifiers: egui::Modifiers::NONE,
            });
        }
        run_browser(&ctx, &mut world, &mut state, &mut open, screen, wheel);
        let after = run_browser(&ctx, &mut world, &mut state, &mut open, screen, vec![]);
        let after_labels: Vec<&str> = after.iter().map(|n| n.text.as_str()).collect();
        let tri = after
            .iter()
            .find(|n| n.text.contains("Triangles"))
            .unwrap_or_else(|| panic!("Triangles header missing after scroll from {after_labels:?}"));
        assert!(
            tri.rect.left() < screen.x - 8.0,
            "horizontal scroll should bring the Triangles header into the 480 px dock, x {}",
            tri.rect.left()
        );
        let kind = after
            .iter()
            .find(|n| n.text.contains("Sort by Kind"))
            .unwrap_or_else(|| panic!("Kind header missing from {after_labels:?}"));
        let mesh = after
            .iter()
            .find(|n| n.text == "mesh")
            .unwrap_or_else(|| panic!("kind cell missing from {after_labels:?}"));
        let dx = (kind.rect.left() - mesh.rect.left()).abs();
        assert!(
            dx < 24.0,
            "Kind header and Kind cell stay in the same column after horizontal scroll (dx {dx}, header {:?}, cell {:?})",
            kind.rect,
            mesh.rect
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// With a solid (allocated) vertical scrollbar visible on a narrow dock, scrolling all the
    /// way right keeps the Triangles header on screen and aligned with the rows without snapping.
    #[test]
    fn solid_scrollbar_keeps_header_and_cells_aligned() {
        let root = sample_project("ast03_solid_scroll");
        for i in 0..30 {
            let path = root.join(format!("assets/props/item_{i:02}.gltf"));
            std::fs::write(&path, r#"{"asset":{"version":"2.0"}}"#).unwrap();
        }
        let mut world = World::new();
        let mut open = crate::level_io::new_level(&mut world);
        edit_prefs_for(&mut world, Some(&root), 0, |p| p.flat_view = true).unwrap();
        let mut state = ContentBrowserState {
            project_root: Some(root.clone()),
            folder: "assets/props".to_string(),
            ..Default::default()
        };
        let ctx = egui::Context::default();
        ctx.all_styles_mut(|s| {
            s.spacing.scroll = egui::style::ScrollStyle::solid();
        });
        let screen = egui::vec2(480.0, 260.0);
        let before = run_browser(&ctx, &mut world, &mut state, &mut open, screen, vec![]);
        let before_labels: Vec<&str> = before.iter().map(|n| n.text.as_str()).collect();
        let hover = before
            .iter()
            .find(|n| n.text.contains("crate") || n.text.contains("item_00"))
            .map(|n| n.rect.center())
            .unwrap_or_else(|| panic!("row missing from {before_labels:?}"));
        let mut wheel = vec![egui::Event::PointerMoved(hover)];
        for _ in 0..100 {
            wheel.push(egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(-8.0, 0.0),
                phase: egui::TouchPhase::Move,
                modifiers: egui::Modifiers::NONE,
            });
        }
        run_browser(&ctx, &mut world, &mut state, &mut open, screen, wheel);
        // Let smooth scroll finish before checking that the offset does not snap back.
        for _ in 0..10 {
            run_browser(&ctx, &mut world, &mut state, &mut open, screen, vec![]);
        }
        let settled = run_browser(&ctx, &mut world, &mut state, &mut open, screen, vec![]);
        let settled_next = run_browser(&ctx, &mut world, &mut state, &mut open, screen, vec![]);
        let settled_labels: Vec<&str> = settled_next.iter().map(|n| n.text.as_str()).collect();
        let tri_settled = settled
            .iter()
            .find(|n| n.text.contains("Triangles"))
            .unwrap_or_else(|| panic!("Triangles header missing after scroll"));
        let tri_next = settled_next
            .iter()
            .find(|n| n.text.contains("Triangles"))
            .unwrap_or_else(|| panic!("Triangles header missing after settle from {settled_labels:?}"));
        assert!(
            tri_next.rect.left() < screen.x - 8.0,
            "Triangles header should stay on screen with solid scrollbar, x {}",
            tri_next.rect.left()
        );
        assert!(
            (tri_settled.rect.left() - tri_next.rect.left()).abs() < 1.0,
            "horizontal scroll must not snap back when solid vertical scrollbar is visible (settled {}, next {})",
            tri_settled.rect.left(),
            tri_next.rect.left()
        );
        let kind = settled_next
            .iter()
            .find(|n| n.text.contains("Sort by Kind"))
            .unwrap_or_else(|| panic!("Kind header missing from {settled_labels:?}"));
        let mesh = settled_next
            .iter()
            .find(|n| n.text == "mesh")
            .unwrap_or_else(|| panic!("kind cell missing from {settled_labels:?}"));
        let dx = (kind.rect.left() - mesh.rect.left()).abs();
        assert!(
            dx < 24.0,
            "Kind header and cell stay aligned with solid scrollbar (dx {dx}, header {:?}, cell {:?})",
            kind.rect,
            mesh.rect
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
