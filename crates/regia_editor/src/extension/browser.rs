// SPDX-License-Identifier: MPL-2.0
//! Content Browser extension points (ADR-14939): list columns, tile badges, drop handlers for file
//! kinds the editor does not import, and read-only source roots.
//!
//! - A [`BrowserColumnDesc`] adds a list-view column. Its value function runs only for the rows on
//!   screen and its answer is kept until the content index changes (an asset was added, removed or
//!   edited) or the set of live columns changes. The header's column menu lists it under the
//!   extension's name; hiding it is per Content Browser instance and lasts for the session.
//! - A [`BrowserBadgeDesc`] adds a small mark to grid tiles (bottom-left corner, where no built-in
//!   state draws) and to the end of the list row's name cell, at most [`MAX_TILE_BADGES`] per
//!   asset. Its tooltip joins the row's hover text.
//! - A [`BrowserDropHandlerDesc`] takes files of the OS file extensions it names when they are
//!   dropped on the browser (or imported): the built-in importers and the extension importers
//!   take theirs first. Two handlers naming one file extension log a warning when the second
//!   registers; the first registered keeps it.
//! - A [`BrowserSourceRootDesc`] lists a folder outside the project read-only.
//!
//! Every extension callback runs under `catch_unwind`: a panic shows `!` in the cell (with the
//! panic text in its tooltip), and after [`FAILURE_LIMIT`] failures the callback is not called
//! again this session.
//!
//! The agent surface is `editor.content_extensions` and `editor.content_extension_columns`
//! (`book/agents/editor-extensions.md`).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use regia_framework::extension::ExtensionRegistry;
use regia_framework::extension::registry::RegistrationKind;
use serde_json::{Value, json};

use super::context::EditorExtensions;

/// Failures after which a column, badge or drop handler is not called again this session.
pub const FAILURE_LIMIT: u32 = 3;

/// Extension badges drawn per asset at most.
pub const MAX_TILE_BADGES: usize = 2;

/// Cached values kept at most; past this the cache starts over (it refills for the rows on screen).
const CACHE_LIMIT: usize = 20_000;

/// The width a column gets when its description leaves it at zero, in points.
pub const DEFAULT_COLUMN_WIDTH: f32 = 90.0;

// ---------------------------------------------------------------------------------------------
// Descriptions

/// One cell of an extension column.
#[derive(Debug, Clone, PartialEq)]
pub enum BrowserCell {
    /// Text, shown as is.
    Text(String),
    /// A number, shown with up to three decimals.
    Number(f64),
    /// A short glyph (one or two characters).
    Icon(String),
}

impl BrowserCell {
    /// The text the cell shows.
    #[must_use]
    pub fn display(&self) -> String {
        match self {
            Self::Text(text) | Self::Icon(text) => text.clone(),
            Self::Number(n) if n.fract() == 0.0 && n.abs() < 1e15 => format!("{n:.0}"),
            Self::Number(n) => {
                let text = format!("{n:.3}");
                text.trim_end_matches('0').trim_end_matches('.').to_owned()
            }
        }
    }

    /// `text`, `number` or `icon`.
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Text(_) => "text",
            Self::Number(_) => "number",
            Self::Icon(_) => "icon",
        }
    }

    fn to_json(&self) -> Value {
        match self {
            Self::Number(n) => json!({ "kind": "number", "value": n, "text": self.display() }),
            other => json!({ "kind": other.kind(), "text": other.display() }),
        }
    }
}

/// A column's value function: the asset's project-relative path (`assets/...`) in, the cell out.
pub type BrowserColumnValue = Arc<dyn Fn(&str) -> BrowserCell + Send + Sync>;

/// A list-view column an extension registers.
#[derive(Clone)]
pub struct BrowserColumnDesc {
    /// `<ext>.<name>`.
    pub id: String,
    /// The header text.
    pub title: String,
    /// The column width in points (0 picks [`DEFAULT_COLUMN_WIDTH`]; clamped to 40..=400).
    pub width: f32,
    /// The value function.
    pub value: BrowserColumnValue,
}

impl std::fmt::Debug for BrowserColumnDesc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrowserColumnDesc")
            .field("id", &self.id)
            .field("title", &self.title)
            .field("width", &self.width)
            .finish_non_exhaustive()
    }
}

impl BrowserColumnDesc {
    /// The width the list gives the column.
    #[must_use]
    pub fn shown_width(&self) -> f32 {
        if self.width > 0.0 {
            self.width.clamp(40.0, 400.0)
        } else {
            DEFAULT_COLUMN_WIDTH
        }
    }
}

/// The theme color a badge is drawn in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BadgeTint {
    /// The muted text color.
    #[default]
    Neutral,
    /// The theme's signal (accent) color.
    Accent,
    /// The passing-state accent.
    Ok,
    /// The warning color.
    Warn,
    /// The error color.
    Error,
}

impl BadgeTint {
    /// `neutral`, `accent`, `ok`, `warn` or `error`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Neutral => "neutral",
            Self::Accent => "accent",
            Self::Ok => "ok",
            Self::Warn => "warn",
            Self::Error => "error",
        }
    }

    /// The color under `ctx`'s theme.
    #[must_use]
    pub fn color(self, ctx: &egui::Context) -> egui::Color32 {
        let tokens = crate::theme::ui_tokens(ctx);
        match self {
            Self::Neutral => tokens.muted,
            Self::Accent => tokens.signal,
            Self::Ok => tokens.accents.ok,
            Self::Warn => tokens.warn,
            Self::Error => tokens.error,
        }
    }
}

/// One badge on one asset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserBadge {
    /// A short glyph (one or two characters).
    pub icon: String,
    /// The color.
    pub tint: BadgeTint,
    /// The hover text (and the badge's spoken name).
    pub tooltip: String,
}

/// A badge function: the asset's project-relative path in, its badge (if any) out.
pub type BrowserBadgeFn = Arc<dyn Fn(&str) -> Option<BrowserBadge> + Send + Sync>;

/// A tile badge an extension registers.
#[derive(Clone)]
pub struct BrowserBadgeDesc {
    /// `<ext>.<name>`.
    pub id: String,
    /// What the badge means, as the agent surface lists it.
    pub title: String,
    /// The badge function.
    pub badge: BrowserBadgeFn,
}

impl std::fmt::Debug for BrowserBadgeDesc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrowserBadgeDesc")
            .field("id", &self.id)
            .field("title", &self.title)
            .finish_non_exhaustive()
    }
}

/// A drop handler: the dropped files (absolute paths) and the target folder (absolute, under the
/// project's `assets/`) in; the project-relative paths of the assets it created out, or why it
/// failed.
pub type BrowserDropFn = Arc<dyn Fn(&[PathBuf], &Path) -> Result<Vec<String>, String> + Send + Sync>;

/// A drop handler an extension registers for file kinds the editor does not import.
#[derive(Clone)]
pub struct BrowserDropHandlerDesc {
    /// `<ext>.<name>`.
    pub id: String,
    /// What it makes, as the agent surface lists it.
    pub title: String,
    /// OS file extensions without the dot (`dlg`), 1 to 16 ASCII letters, digits, `_` or `-`.
    pub suffixes: Vec<String>,
    /// The handler.
    pub drop: BrowserDropFn,
}

impl std::fmt::Debug for BrowserDropHandlerDesc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrowserDropHandlerDesc")
            .field("id", &self.id)
            .field("title", &self.title)
            .field("suffixes", &self.suffixes)
            .finish_non_exhaustive()
    }
}

/// A read-only folder an extension lists in the Content Browser.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserSourceRootDesc {
    /// `<ext>.<name>`.
    pub id: String,
    /// The label the folder tree shows.
    pub title: String,
    /// The folder, absolute.
    pub path: PathBuf,
}

/// `suffix` lowercased without its dot when it is a valid drop-handler file extension.
///
/// # Errors
///
/// Why the suffix is refused: empty, too long, a character outside ASCII letters, digits, `_`
/// and `-`, or a file extension the editor imports itself.
pub fn check_drop_suffix(suffix: &str) -> Result<String, String> {
    let suffix = suffix.trim().trim_start_matches('.').to_ascii_lowercase();
    if !(1..=16).contains(&suffix.len()) {
        return Err(format!("`{suffix}`: a file extension is 1 to 16 characters"));
    }
    if !suffix
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err(format!(
            "`{suffix}`: a file extension is ASCII letters, digits, `_` and `-`"
        ));
    }
    if crate::content::importable_extensions().contains(&suffix.as_str()) {
        return Err(format!("`{suffix}`: the editor imports `.{suffix}` files itself"));
    }
    Ok(suffix)
}

// ---------------------------------------------------------------------------------------------
// The registrations

/// The Content Browser registrations of every extension, `id -> (owner, desc)`, with the
/// registration order drop handlers resolve shared file extensions by.
#[derive(Clone, Default)]
pub struct BrowserRegistrations {
    pub(crate) columns: BTreeMap<String, (String, BrowserColumnDesc)>,
    pub(crate) badges: BTreeMap<String, (String, BrowserBadgeDesc)>,
    pub(crate) drop_handlers: BTreeMap<String, (String, BrowserDropHandlerDesc)>,
    pub(crate) source_roots: BTreeMap<String, (String, BrowserSourceRootDesc)>,
    order: BTreeMap<String, u64>,
    next: u64,
    /// Drop handler failures this session, `id -> (count, last error)`. Imports run with a shared
    /// world, so the count lives behind a lock here instead of in [`BrowserExtensionState`].
    drop_failures: Arc<Mutex<BTreeMap<String, (u32, String)>>>,
}

fn take_from<T>(map: &mut BTreeMap<String, (String, T)>, owner: &str) -> BTreeMap<String, (String, T)> {
    let (taken, rest) = std::mem::take(map)
        .into_iter()
        .partition(|(_, (o, _))| o == owner);
    *map = rest;
    taken
}

impl BrowserRegistrations {
    /// Records that `id` registered now (a re-registration keeps its first place).
    pub(crate) fn note_order(&mut self, id: &str) {
        if !self.order.contains_key(id) {
            self.order.insert(id.to_owned(), self.next);
            self.next += 1;
        }
    }

    /// Moves `owner`'s entries out (for a reload).
    pub(crate) fn take_owner(&mut self, owner: &str) -> Self {
        Self {
            columns: take_from(&mut self.columns, owner),
            badges: take_from(&mut self.badges, owner),
            drop_handlers: take_from(&mut self.drop_handlers, owner),
            source_roots: take_from(&mut self.source_roots, owner),
            order: self.order.clone(),
            next: self.next,
            drop_failures: Arc::clone(&self.drop_failures),
        }
    }

    /// Puts back what [`Self::take_owner`] took, over anything a failed copy registered.
    pub(crate) fn restore(&mut self, owner: &str, snapshot: Self) {
        self.columns.retain(|_, (o, _)| o != owner);
        self.badges.retain(|_, (o, _)| o != owner);
        self.drop_handlers.retain(|_, (o, _)| o != owner);
        self.source_roots.retain(|_, (o, _)| o != owner);
        self.columns.extend(snapshot.columns);
        self.badges.extend(snapshot.badges);
        self.drop_handlers.extend(snapshot.drop_handlers);
        self.source_roots.extend(snapshot.source_roots);
        for (id, order) in snapshot.order {
            self.order.entry(id).or_insert(order);
        }
        self.next = self.next.max(snapshot.next);
    }

    fn order_of(&self, id: &str) -> u64 {
        self.order.get(id).copied().unwrap_or(u64::MAX)
    }

    /// `(failures, last error)` of the drop handler `id`.
    #[must_use]
    pub fn drop_failures(&self, id: &str) -> Option<(u32, String)> {
        self.drop_failures
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(id)
            .cloned()
    }

    fn fail_drop(&self, id: &str, error: &str) {
        let mut failures = self.drop_failures.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = failures.entry(id.to_owned()).or_insert((0, String::new()));
        entry.0 += 1;
        entry.1 = error.to_owned();
        if entry.0 == FAILURE_LIMIT {
            tracing::warn!(target: "regia_editor", "Content Browser drop handler {id} failed {FAILURE_LIMIT} times; it is off for this session: {error}");
        }
    }
}

fn live<'a, T: Clone>(
    map: &'a BTreeMap<String, (String, T)>,
    registry: &'a ExtensionRegistry,
    kind: RegistrationKind,
) -> impl Iterator<Item = (String, T)> + 'a {
    map.iter()
        .filter(move |(id, (owner, _))| registry.owner_of(kind, id) == Some(owner.as_str()))
        .map(|(_, (owner, desc))| (owner.clone(), desc.clone()))
}

fn with_registrations<R: Default>(
    world: &World,
    f: impl FnOnce(&BrowserRegistrations, &ExtensionRegistry) -> R,
) -> R {
    match (
        world.get_resource::<EditorExtensions>(),
        world.get_resource::<ExtensionRegistry>(),
    ) {
        (Some(editor), Some(registry)) => f(&editor.browser, registry),
        _ => R::default(),
    }
}

/// Every live column, `(owner, column)`, in registration order (the order the list shows them).
#[must_use]
pub fn columns(world: &World) -> Vec<(String, BrowserColumnDesc)> {
    with_registrations(world, |b, r| {
        let mut out: Vec<(String, BrowserColumnDesc)> =
            live(&b.columns, r, RegistrationKind::BrowserColumn).collect();
        out.sort_by_key(|(_, desc)| b.order_of(&desc.id));
        out
    })
}

/// Every live badge, `(owner, badge)`, in registration order (the order a tile shows them).
#[must_use]
pub fn badges(world: &World) -> Vec<(String, BrowserBadgeDesc)> {
    with_registrations(world, |b, r| {
        let mut out: Vec<(String, BrowserBadgeDesc)> =
            live(&b.badges, r, RegistrationKind::BrowserBadge).collect();
        out.sort_by_key(|(_, desc)| b.order_of(&desc.id));
        out
    })
}

/// Every live drop handler, `(owner, handler)`, in registration order.
#[must_use]
pub fn drop_handlers(world: &World) -> Vec<(String, BrowserDropHandlerDesc)> {
    with_registrations(world, |b, r| {
        let mut out: Vec<(String, BrowserDropHandlerDesc)> =
            live(&b.drop_handlers, r, RegistrationKind::BrowserDropHandler).collect();
        out.sort_by_key(|(_, desc)| b.order_of(&desc.id));
        out
    })
}

/// Every live source root, `(owner, root)`, in id order.
#[must_use]
pub fn source_roots(world: &World) -> Vec<(String, BrowserSourceRootDesc)> {
    with_registrations(world, |b, r| {
        live(&b.source_roots, r, RegistrationKind::BrowserSourceRoot).collect()
    })
}

/// The live drop handler that takes `suffix` (lowercase, no dot): the first registered.
#[must_use]
pub fn drop_handler_for(world: &World, suffix: &str) -> Option<(String, BrowserDropHandlerDesc)> {
    drop_handlers(world)
        .into_iter()
        .find(|(_, desc)| desc.suffixes.iter().any(|s| s == suffix))
}

/// The id of a live handler other than `id` that already names `suffix`.
pub(crate) fn suffix_holder(world: &World, id: &str, suffix: &str) -> Option<String> {
    drop_handlers(world)
        .into_iter()
        .find(|(_, desc)| desc.id != id && desc.suffixes.iter().any(|s| s == suffix))
        .map(|(_, desc)| desc.id)
}

// ---------------------------------------------------------------------------------------------
// Session state: cached values, failures, hidden columns

/// What one extension cell shows.
#[derive(Debug, Clone, PartialEq)]
pub enum CellValue {
    /// The callback's answer.
    Ready(BrowserCell),
    /// The callback panicked for this asset (the panic text).
    Failed(String),
    /// The callback failed [`FAILURE_LIMIT`] times and is not called this session (the last
    /// panic text).
    Disabled(String),
}

impl CellValue {
    fn to_json(&self) -> Value {
        match self {
            Self::Ready(cell) => cell.to_json(),
            Self::Failed(error) => json!({ "kind": "error", "text": "!", "error": error }),
            Self::Disabled(error) => {
                json!({ "kind": "disabled", "text": "!", "error": error })
            }
        }
    }
}

/// The badge answer for one asset, or why there is none.
#[derive(Debug, Clone, PartialEq)]
pub enum BadgeValue {
    /// The callback's answer.
    Ready(Option<BrowserBadge>),
    /// The callback panicked (or is disabled after failing): the panic text.
    Failed(String),
}

/// The Content Browser's per-session extension state (an edit-world resource): the cached cell
/// and badge answers, each callback's failures, and the extension columns hidden per instance.
/// None of it is saved.
#[derive(Resource, Default, Debug)]
pub struct BrowserExtensionState {
    key: Option<(u64, Vec<String>)>,
    cells: HashMap<(String, String), CellValue>,
    badges: HashMap<(String, String), BadgeValue>,
    failures: BTreeMap<String, (u32, String)>,
    hidden: BTreeSet<(u8, String)>,
    /// Column and badge callbacks run so far (a cached answer does not run one).
    pub calls: u64,
}

impl BrowserExtensionState {
    /// `(failures, last panic text)` of the callback `id`.
    #[must_use]
    pub fn failures(&self, id: &str) -> Option<&(u32, String)> {
        self.failures.get(id)
    }

    /// Whether `id` failed [`FAILURE_LIMIT`] times.
    #[must_use]
    pub fn disabled(&self, id: &str) -> bool {
        self.failures.get(id).is_some_and(|(n, _)| *n >= FAILURE_LIMIT)
    }

    /// Whether instance `instance` shows column `id`.
    #[must_use]
    pub fn shows(&self, instance: u8, id: &str) -> bool {
        !self.hidden.contains(&(instance, id.to_owned()))
    }

    /// Shows or hides column `id` in instance `instance`.
    pub fn set_shown(&mut self, instance: u8, id: &str, shown: bool) {
        if shown {
            self.hidden.remove(&(instance, id.to_owned()));
        } else {
            self.hidden.insert((instance, id.to_owned()));
        }
    }

    /// Cached cells and badges.
    #[must_use]
    pub fn cached(&self) -> usize {
        self.cells.len() + self.badges.len()
    }

    /// Drops the cache when the index generation or the live set changed.
    fn sync(&mut self, generation: u64, live: Vec<String>) {
        let key = (generation, live);
        if self.key.as_ref() != Some(&key) || self.cached() > CACHE_LIMIT {
            self.cells.clear();
            self.badges.clear();
            self.key = Some(key);
        }
    }

    fn fail(&mut self, id: &str, error: &str) {
        let entry = self.failures.entry(id.to_owned()).or_insert((0, String::new()));
        entry.0 += 1;
        entry.1 = error.to_owned();
        if entry.0 == FAILURE_LIMIT {
            tracing::warn!(target: "regia_editor", "Content Browser extension callback {id} failed {FAILURE_LIMIT} times; it is off for this session: {error}");
        }
    }

    /// The cell of `column` for `rel`, computed on first ask.
    pub fn cell(&mut self, column: &BrowserColumnDesc, rel: &str) -> CellValue {
        let key = (column.id.clone(), rel.to_owned());
        if let Some(value) = self.cells.get(&key) {
            return value.clone();
        }
        if let Some((_, error)) = self.failures.get(&column.id).filter(|(n, _)| *n >= FAILURE_LIMIT) {
            return CellValue::Disabled(error.clone());
        }
        self.calls += 1;
        let value = match guarded(|| (column.value)(rel)) {
            Ok(cell) => CellValue::Ready(cell),
            Err(error) => {
                self.fail(&column.id, &error);
                CellValue::Failed(error)
            }
        };
        self.cells.insert(key, value.clone());
        value
    }

    /// The badge of `badge` for `rel`, computed on first ask.
    pub fn badge(&mut self, badge: &BrowserBadgeDesc, rel: &str) -> BadgeValue {
        let key = (badge.id.clone(), rel.to_owned());
        if let Some(value) = self.badges.get(&key) {
            return value.clone();
        }
        if let Some((_, error)) = self.failures.get(&badge.id).filter(|(n, _)| *n >= FAILURE_LIMIT) {
            return BadgeValue::Failed(error.clone());
        }
        self.calls += 1;
        let value = match guarded(|| (badge.badge)(rel)) {
            Ok(found) => BadgeValue::Ready(found),
            Err(error) => {
                self.fail(&badge.id, &error);
                BadgeValue::Failed(error)
            }
        };
        self.badges.insert(key, value.clone());
        value
    }
}

/// Runs an extension callback, turning a panic into its message.
pub(crate) fn guarded<R>(f: impl FnOnce() -> R) -> Result<R, String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).map_err(|payload| {
        payload
            .downcast_ref::<&str>()
            .map(|s| (*s).to_owned())
            .or_else(|| payload.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "the callback panicked".to_owned())
    })
}

// ---------------------------------------------------------------------------------------------
// One frame of the browser

/// A live column as one frame of the browser draws it.
#[derive(Debug, Clone)]
pub struct FrameColumn {
    /// The owning extension's id.
    pub owner: String,
    /// The owning extension's display name.
    pub extension: String,
    /// The column.
    pub desc: BrowserColumnDesc,
    /// Whether this instance shows it.
    pub shown: bool,
}

/// The live extension columns and badges of one frame of one Content Browser instance.
#[derive(Debug, Clone, Default)]
pub struct BrowserFrame {
    /// The instance drawn.
    pub instance: u8,
    /// Every live column, shown or not.
    pub columns: Vec<FrameColumn>,
    /// Every live badge, `(owner, badge)`.
    pub badges: Vec<(String, BrowserBadgeDesc)>,
}

impl BrowserFrame {
    /// Collects the live registrations for `instance`, and drops the cached answers when the
    /// content index or the live set changed since the last frame.
    pub fn begin(world: &mut World, instance: u8) -> Self {
        let columns = columns(world);
        let badges = badges(world);
        if columns.is_empty() && badges.is_empty() && !world.contains_resource::<BrowserExtensionState>() {
            return Self {
                instance,
                ..Self::default()
            };
        }
        let generation = world
            .get_resource::<crate::content_index::ContentIndex>()
            .map_or(0, |index| index.generation);
        let live: Vec<String> = columns
            .iter()
            .map(|(_, c)| c.id.clone())
            .chain(badges.iter().map(|(_, b)| b.id.clone()))
            .collect();
        let names: Vec<String> = columns
            .iter()
            .map(|(owner, _)| super::actions::display_name(world, owner))
            .collect();
        let mut state = world.get_resource_or_insert_with(BrowserExtensionState::default);
        state.sync(generation, live);
        let columns = columns
            .into_iter()
            .zip(names)
            .map(|((owner, desc), extension)| FrameColumn {
                shown: state.shows(instance, &desc.id),
                owner,
                extension,
                desc,
            })
            .collect();
        Self {
            instance,
            columns,
            badges,
        }
    }

    /// Nothing to draw.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.columns.is_empty() && self.badges.is_empty()
    }

    /// The shown columns.
    pub fn shown(&self) -> impl Iterator<Item = &FrameColumn> {
        self.columns.iter().filter(|c| c.shown)
    }

    /// The width the shown columns add to a list row, with one gap before each.
    #[must_use]
    pub fn shown_width(&self, gap: f32) -> f32 {
        self.shown().map(|c| c.desc.shown_width() + gap).sum()
    }

    /// The badges of `rel`, at most [`MAX_TILE_BADGES`], with the text of failed ones.
    pub fn badges_of(&self, world: &mut World, rel: &str) -> (Vec<BrowserBadge>, Vec<String>) {
        if self.badges.is_empty() {
            return (Vec::new(), Vec::new());
        }
        let mut state = world.get_resource_or_insert_with(BrowserExtensionState::default);
        let mut shown = Vec::new();
        let mut failed = Vec::new();
        for (_, desc) in &self.badges {
            if shown.len() >= MAX_TILE_BADGES {
                break;
            }
            match state.badge(desc, rel) {
                BadgeValue::Ready(Some(badge)) => shown.push(badge),
                BadgeValue::Ready(None) => {}
                BadgeValue::Failed(error) => failed.push(format!("{}: {error}", desc.id)),
            }
        }
        (shown, failed)
    }
}

// ---------------------------------------------------------------------------------------------
// Drawing

/// Draws the header cells of the shown extension columns after the built-in headers; right-click
/// opens the column menu's extension entries. Returns a column the user toggled there.
pub fn header_cells(ui: &mut egui::Ui, frame: &BrowserFrame) -> Option<(String, bool)> {
    let mut toggled = None;
    for column in frame.shown() {
        let width = column.desc.shown_width();
        ui.allocate_ui_with_layout(
            egui::vec2(width, ui.spacing().interact_size.y),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.set_min_width(width);
                let resp = ui.add(
                    egui::Label::new(egui::RichText::new(&column.desc.title).small().strong())
                        .truncate()
                        .selectable(false)
                        .sense(egui::Sense::click()),
                );
                let spoken = tr!(
                    "ed-extension-browser-column-header-a11y",
                    "{ $col } (from { $ext })",
                    col = column.desc.title.as_str(),
                    ext = column.extension.as_str()
                );
                let resp = crate::a11y_audit::name(resp, egui::WidgetType::Label, &spoken);
                resp.context_menu(|ui| {
                    if let Some(found) = picker_entries(ui, frame) {
                        toggled = Some(found);
                    }
                });
            },
        );
    }
    toggled
}

/// Draws the extension columns in the header's column menu, grouped under each extension's
/// name. Returns the column the user toggled and its new state.
pub fn picker_entries(ui: &mut egui::Ui, frame: &BrowserFrame) -> Option<(String, bool)> {
    if frame.columns.is_empty() {
        return None;
    }
    let mut toggled = None;
    let mut last_owner: Option<&str> = None;
    for column in &frame.columns {
        if last_owner != Some(column.owner.as_str()) {
            ui.separator();
            ui.label(egui::RichText::new(&column.extension).small().weak());
            last_owner = Some(column.owner.as_str());
        }
        let text = if column.shown {
            format!("\u{2713} {}", column.desc.title)
        } else {
            format!("   {}", column.desc.title)
        };
        if crate::agent_parity::action_selectable(
            ui,
            &crate::agent_parity::CONTENT_EXTENSION_COLUMNS,
            &text,
            column.shown,
        )
        .clicked()
        {
            toggled = Some((column.desc.id.clone(), !column.shown));
        }
    }
    toggled
}

/// Applies a toggle from [`picker_entries`].
pub fn apply_toggle(world: &mut World, instance: u8, toggled: Option<(String, bool)>) {
    if let Some((id, shown)) = toggled {
        world
            .get_resource_or_insert_with(BrowserExtensionState::default)
            .set_shown(instance, &id, shown);
    }
}

/// Draws the shown extension cells of one list row; each cell senses click and drag across its
/// width, like the built-in trailing cells, and the responses are combined.
pub fn list_cells(
    ui: &mut egui::Ui,
    world: &mut World,
    frame: &BrowserFrame,
    rel: &str,
) -> Option<egui::Response> {
    let mut combined: Option<egui::Response> = None;
    frame.shown().next()?;
    let weak = ui.visuals().weak_text_color();
    let error = crate::theme::ui_tokens(ui.ctx()).error;
    for column in frame.shown() {
        let value = world
            .get_resource_or_insert_with(BrowserExtensionState::default)
            .cell(&column.desc, rel);
        let width = column.desc.shown_width();
        let (text, color, tip) = match &value {
            CellValue::Ready(cell) => (cell.display(), weak, None),
            CellValue::Failed(e) => ("!".to_owned(), error, Some(e.clone())),
            CellValue::Disabled(e) => (
                "!".to_owned(),
                error,
                Some(tr!(
                    "ed-extension-browser-cell-disabled",
                    "This column failed { $n } times and is off for this session: { $error }",
                    n = FAILURE_LIMIT,
                    error = e.as_str()
                )),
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
        let mut response = cell.response.interact(egui::Sense::click_and_drag());
        if let Some(tip) = tip {
            response = response.on_hover_text(tip);
        }
        combined = Some(match combined {
            Some(prev) => prev.union(response),
            None => response,
        });
    }
    combined
}

/// Paints `badges` in a row from `anchor` (the corner the first badge sits in) toward `grow`
/// (+1 rightward, -1 leftward), in `font`.
pub fn paint_badges(
    ui: &egui::Ui,
    badges: &[BrowserBadge],
    anchor: egui::Pos2,
    align: egui::Align2,
    grow: f32,
    font: &egui::FontId,
) {
    let mut at = anchor;
    for badge in badges {
        let rect = ui
            .painter()
            .text(at, align, &badge.icon, font.clone(), badge.tint.color(ui.ctx()));
        at.x += grow * (rect.width() + 2.0);
    }
}

/// The hover lines of `badges` and of failed badge callbacks.
#[must_use]
pub fn badge_tooltip(badges: &[BrowserBadge], failed: &[String]) -> Option<String> {
    let lines: Vec<String> = badges
        .iter()
        .map(|b| format!("{} {}", b.icon, b.tooltip))
        .chain(failed.iter().map(|f| format!("! {f}")))
        .collect();
    (!lines.is_empty()).then(|| lines.join("\n"))
}

// ---------------------------------------------------------------------------------------------
// Drops

/// The drop handlers' share of an import: the files they took and what they made.
#[derive(Debug, Default)]
pub struct DropOutcome {
    /// Files no handler took.
    pub rest: Vec<PathBuf>,
    /// Project-relative paths the handlers created.
    pub created: Vec<String>,
    /// Failures: (file or handler, message).
    pub errors: Vec<(String, String)>,
}

/// Gives each file whose extension a live drop handler names to that handler (the first
/// registered), one call per handler with every file it takes, the target `assets/<folder>`
/// folder created first. The caller passes only the files the built-in and extension importers
/// did not take. A panicking handler counts as a failure; after [`FAILURE_LIMIT`] it gets no more
/// files this session.
pub fn run_drop_handlers(world: &World, project: &Path, folder: &str, files: &[PathBuf]) -> DropOutcome {
    let mut out = DropOutcome::default();
    let handlers = drop_handlers(world);
    let Some(editor) = world
        .get_resource::<EditorExtensions>()
        .filter(|_| !handlers.is_empty())
    else {
        out.rest = files.to_vec();
        return out;
    };
    let registrations = &editor.browser;
    let mut by_handler: Vec<(BrowserDropHandlerDesc, Vec<PathBuf>)> = Vec::new();
    for file in files {
        let suffix = file
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        let found = handlers
            .iter()
            .find(|(_, desc)| desc.suffixes.contains(&suffix))
            .filter(|(_, desc)| {
                registrations
                    .drop_failures(&desc.id)
                    .is_none_or(|(n, _)| n < FAILURE_LIMIT)
            });
        match found {
            Some((_, desc)) => match by_handler.iter_mut().find(|(d, _)| d.id == desc.id) {
                Some((_, list)) => list.push(file.clone()),
                None => by_handler.push((desc.clone(), vec![file.clone()])),
            },
            None => out.rest.push(file.clone()),
        }
    }
    let dir = project.join("assets").join(folder.trim_matches('/'));
    for (desc, list) in by_handler {
        let _span =
            tracing::info_span!(target: "regia_editor", "extension_drop_handler", id = %desc.id).entered();
        if let Err(error) = std::fs::create_dir_all(&dir) {
            out.errors.push((desc.id.clone(), error.to_string()));
            continue;
        }
        match guarded(|| (desc.drop)(&list, &dir)) {
            Ok(Ok(created)) => out.created.extend(created),
            Ok(Err(error)) => out.errors.push((desc.id.clone(), error)),
            Err(panic) => {
                registrations.fail_drop(&desc.id, &panic);
                out.errors.push((desc.id.clone(), panic));
            }
        }
    }
    out
}

/// The file extensions live drop handlers take, for the import and drop filters.
#[must_use]
pub fn drop_file_types(world: &World) -> Vec<String> {
    let mut types: Vec<String> = drop_handlers(world)
        .into_iter()
        .flat_map(|(_, desc)| desc.suffixes)
        .collect();
    types.sort();
    types.dedup();
    types
}

// ---------------------------------------------------------------------------------------------
// Agent protocol

type Handler = fn(&mut World, &Value) -> Result<Value, RpcError>;

fn bad(code: &str, message: impl Into<String>) -> RpcError {
    crate::asset_ops_agent::reasoned(code, message)
}

fn instance_param(params: &Value) -> Result<u8, RpcError> {
    match params.get("instance") {
        None | Some(Value::Null) => Ok(0),
        Some(v) => v
            .as_u64()
            .and_then(|n| u8::try_from(n).ok())
            .filter(|n| *n <= crate::shell::MAX_PANEL_INSTANCE)
            .ok_or_else(|| {
                bad(
                    "content_extension_bad_params",
                    format!("`instance` must be 0..={}", crate::shell::MAX_PANEL_INSTANCE),
                )
            }),
    }
}

fn failure_json(world: &World, id: &str) -> (u32, bool, Option<String>) {
    world
        .get_resource::<BrowserExtensionState>()
        .and_then(|s| s.failures(id).cloned())
        .map_or((0, false, None), |(n, e)| (n, n >= FAILURE_LIMIT, Some(e)))
}

fn content_extensions(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let _span = tracing::info_span!(target: "regia_editor", "agent_content_extensions").entered();
    let instance = instance_param(params)?;
    let paths: Vec<String> = match params.get("paths") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|v| {
                v.as_str().map(str::to_owned).ok_or_else(|| {
                    bad(
                        "content_extension_bad_params",
                        "`paths` is an array of project-relative asset paths",
                    )
                })
            })
            .collect::<Result<_, _>>()?,
        Some(_) => {
            return Err(bad(
                "content_extension_bad_params",
                "`paths` is an array of project-relative asset paths",
            ));
        }
    };
    if paths.len() > 500 {
        return Err(bad(
            "content_extension_bad_params",
            "`paths` names at most 500 assets",
        ));
    }
    let frame = BrowserFrame::begin(world, instance);
    let mut rows = Vec::with_capacity(paths.len());
    for rel in &paths {
        let mut cells = serde_json::Map::new();
        for column in &frame.columns {
            let value = world
                .get_resource_or_insert_with(BrowserExtensionState::default)
                .cell(&column.desc, rel);
            cells.insert(column.desc.id.clone(), value.to_json());
        }
        let (shown, failed) = frame.badges_of(world, rel);
        rows.push(json!({
            "path": rel,
            "cells": cells,
            "badges": shown.iter().map(|b| json!({ "icon": b.icon, "tint": b.tint.name(), "tooltip": b.tooltip })).collect::<Vec<_>>(),
            "badge_errors": failed,
        }));
    }
    let columns: Vec<Value> = frame
        .columns
        .iter()
        .map(|c| {
            let (failures, disabled, last_error) = failure_json(world, &c.desc.id);
            json!({
                "id": c.desc.id, "title": c.desc.title, "width": c.desc.shown_width(),
                "owner": c.owner, "extension": c.extension, "shown": c.shown,
                "failures": failures, "disabled": disabled, "last_error": last_error,
            })
        })
        .collect();
    let badges: Vec<Value> = frame
        .badges
        .iter()
        .map(|(owner, b)| {
            let (failures, disabled, last_error) = failure_json(world, &b.id);
            json!({
                "id": b.id, "title": b.title, "owner": owner,
                "extension": super::actions::display_name(world, owner),
                "failures": failures, "disabled": disabled, "last_error": last_error,
            })
        })
        .collect();
    let handlers = drop_handlers(world);
    let drops: Vec<Value> = handlers
        .iter()
        .map(|(owner, d)| {
            // A file extension an earlier handler holds does not reach this one.
            let shadowed: Vec<&String> = d
                .suffixes
                .iter()
                .filter(|s| {
                    handlers
                        .iter()
                        .find(|(_, h)| h.suffixes.contains(s))
                        .is_some_and(|(_, h)| h.id != d.id)
                })
                .collect();
            let (failures, last_error) = world
                .get_resource::<EditorExtensions>()
                .and_then(|e| e.browser.drop_failures(&d.id))
                .map_or((0, None), |(n, e)| (n, Some(e)));
            let disabled = failures >= FAILURE_LIMIT;
            json!({
                "id": d.id, "title": d.title, "suffixes": d.suffixes, "shadowed": shadowed,
                "owner": owner, "extension": super::actions::display_name(world, owner),
                "failures": failures, "disabled": disabled, "last_error": last_error,
            })
        })
        .collect();
    let roots: Vec<Value> = source_roots(world)
        .iter()
        .map(|(owner, r)| {
            json!({
                "id": r.id, "title": r.title, "path": r.path.display().to_string(),
                "owner": owner, "extension": super::actions::display_name(world, owner),
                "read_only": true,
            })
        })
        .collect();
    Ok(json!({
        "instance": instance,
        "columns": columns,
        "badges": badges,
        "drop_handlers": drops,
        "source_roots": roots,
        "rows": rows,
    }))
}

fn content_extension_columns(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let instance = instance_param(params)?;
    let live: Vec<String> = columns(world).into_iter().map(|(_, c)| c.id).collect();
    let ids = |key: &str| -> Result<Vec<String>, RpcError> {
        match params.get(key) {
            None | Some(Value::Null) => Ok(Vec::new()),
            Some(Value::Array(items)) => items
                .iter()
                .map(|v| {
                    let id = v.as_str().ok_or_else(|| {
                        bad(
                            "content_extension_bad_params",
                            format!("`{key}` is an array of column ids"),
                        )
                    })?;
                    if live.iter().any(|l| l == id) {
                        Ok(id.to_owned())
                    } else {
                        Err(bad(
                            "content_extension_unknown_column",
                            format!("no loaded extension registers the column `{id}`"),
                        ))
                    }
                })
                .collect(),
            Some(_) => Err(bad(
                "content_extension_bad_params",
                format!("`{key}` is an array of column ids"),
            )),
        }
    };
    let show = ids("show")?;
    let hide = ids("hide")?;
    let mut state = world.get_resource_or_insert_with(BrowserExtensionState::default);
    for id in &show {
        state.set_shown(instance, id, true);
    }
    for id in &hide {
        state.set_shown(instance, id, false);
    }
    let shown: Vec<&String> = live.iter().filter(|id| state.shows(instance, id)).collect();
    Ok(json!({ "instance": instance, "columns": live, "shown": shown }))
}

/// The agent methods of the Content Browser extension points.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.content_extensions",
                tool: "content_extensions",
                description: "Lists the Content Browser extension points loaded extensions register: list columns \
                    (with whether the instance shows them and each one's failure count), tile badges, drop handlers \
                    for file kinds the editor does not import (with any file extension an earlier handler holds), \
                    and read-only source roots. With paths, also each asset's column cells and badges as the \
                    browser shows them (a failed callback reads `!` with its error).",
                params: &[
                    ParamSchema {
                        name: "paths",
                        kind: "array",
                        required: false,
                        description: "Project-relative asset paths (`assets/...`, at most 500) to read cells and badges for.",
                    },
                    ParamSchema {
                        name: "instance",
                        kind: "integer",
                        required: false,
                        description: "Content Browser instance 0..=7 (default 0); decides `shown`.",
                    },
                ],
                result: "{ instance, columns: [{ id, title, width, owner, extension, shown, failures, disabled, last_error }], \
                    badges: [{ id, title, owner, extension, failures, disabled, last_error }], drop_handlers: [{ id, title, \
                    suffixes, shadowed, owner, extension, failures, disabled, last_error }], source_roots: [{ id, title, path, \
                    owner, extension, read_only }], rows: [{ path, cells: { <column id>: { kind, text, value?, error? } }, \
                    badges: [{ icon, tint, tooltip }], badge_errors }] }",
                mutating: false,
                permission: Permission::Read,
            },
            content_extensions as Handler,
        ),
        (
            MethodSchema {
                name: "editor.content_extension_columns",
                tool: "content_extension_columns",
                description: "Shows or hides extension columns in a Content Browser instance's list view (the header's \
                    column menu lists them under the extension's name). View state for this session: off the undo \
                    stack and not saved.",
                params: &[
                    ParamSchema {
                        name: "show",
                        kind: "array",
                        required: false,
                        description: "Column ids to show.",
                    },
                    ParamSchema {
                        name: "hide",
                        kind: "array",
                        required: false,
                        description: "Column ids to hide.",
                    },
                    ParamSchema {
                        name: "instance",
                        kind: "integer",
                        required: false,
                        description: "Content Browser instance 0..=7 (default 0).",
                    },
                ],
                result: "{ instance, columns, shown }",
                mutating: true,
                permission: Permission::Assets,
            },
            content_extension_columns as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(id: &str, value: impl Fn(&str) -> BrowserCell + Send + Sync + 'static) -> BrowserColumnDesc {
        BrowserColumnDesc {
            id: id.into(),
            title: "T".into(),
            width: 0.0,
            value: Arc::new(value),
        }
    }

    #[test]
    fn numbers_display_without_trailing_zeros() {
        assert_eq!(BrowserCell::Number(3.0).display(), "3");
        assert_eq!(BrowserCell::Number(2.5).display(), "2.5");
        assert_eq!(BrowserCell::Number(1.0 / 3.0).display(), "0.333");
        assert_eq!(BrowserCell::Icon("◆".into()).display(), "◆");
    }

    #[test]
    fn drop_suffixes_are_checked() {
        assert_eq!(check_drop_suffix(".Dlg").as_deref(), Ok("dlg"));
        for bad in ["", ".", "png", "a b", "x/y", &"x".repeat(17)] {
            assert!(check_drop_suffix(bad).is_err(), "{bad} should be refused");
        }
    }

    #[test]
    fn cells_are_cached_until_the_generation_changes() {
        let mut state = BrowserExtensionState::default();
        let col = column("e.c", |rel| BrowserCell::Text(rel.len().to_string()));
        state.sync(1, vec!["e.c".into()]);
        assert_eq!(
            state.cell(&col, "assets/a"),
            CellValue::Ready(BrowserCell::Text("8".into()))
        );
        assert_eq!(
            state.cell(&col, "assets/a"),
            CellValue::Ready(BrowserCell::Text("8".into()))
        );
        assert_eq!(state.calls, 1, "a cached answer runs no callback");
        state.sync(1, vec!["e.c".into()]);
        let _ = state.cell(&col, "assets/a");
        assert_eq!(state.calls, 1, "same generation, same live set: still cached");
        state.sync(2, vec!["e.c".into()]);
        let _ = state.cell(&col, "assets/a");
        assert_eq!(state.calls, 2, "a new index generation asks again");
        state.sync(2, Vec::new());
        assert_eq!(state.cached(), 0, "a changed live set drops the cache");
    }

    #[test]
    fn a_panicking_column_is_disabled_after_three_failures() {
        let mut state = BrowserExtensionState::default();
        let col = column("e.boom", |_| panic!("no value here"));
        for (i, rel) in ["a", "b", "c"].iter().enumerate() {
            match state.cell(&col, rel) {
                CellValue::Failed(e) => assert_eq!(e, "no value here"),
                other => panic!("call {i}: {other:?}"),
            }
        }
        assert!(state.disabled("e.boom"));
        let calls = state.calls;
        assert!(matches!(state.cell(&col, "d"), CellValue::Disabled(_)));
        assert_eq!(state.calls, calls, "a disabled column is not called");
    }
}
