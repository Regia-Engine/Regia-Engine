// SPDX-License-Identifier: MPL-2.0
//! The missing-references dialog (`docs/specs/19-editor.md` § 2, ADR-13301): opening a level or a
//! prefab whose references name files that are not in the project lists each missing reference
//! with the entities that hold it, and offers per row **Fix** (pick a replacement asset), **Fix
//! all of this kind** (the same pick for every row of the row's kind) and **Open anyway**.
//!
//! - [`scan_file`] reads the document once (the single file, or the `.level.d` directory
//!   assembled) as a RON value tree and collects two kinds of reference: an asset id reference
//!   `asset:<id>` that no `.meta` under `assets/` carries, and a path string naming an asset type
//!   (or a `.ron` document) that is neither under the project root nor under `assets/`. The owner
//!   of a reference is the name of the entity whose fields hold it, or the document itself for a
//!   level setting.
//! - [`fix`] goes through the Content Browser's retarget step
//!   ([`crate::content_actions::retarget`] for one path reference,
//!   [`crate::content_actions::retarget_many`] for an id reference or Fix all): the references are
//!   rewritten in every project text asset that names them, as **one** undo step, and the open
//!   level or prefab reloads from the rewritten file.
//! - [`open_anyway`] closes the dialog and logs the list; the document stays open with its
//!   missing assets drawn as the loader's placeholders.
//!
//! The dialog opens from the user-facing open paths only ([`check_after_open`]), never from a
//! reload after a file change, so a rewrite or an undo does not bring it back.
//!
//! Agent methods: `editor.missing_references`, `editor.missing_references_fix` and
//! `editor.missing_references_open_anyway` (`book/agents/missing-references.md`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_core::id::Guid;
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::content_actions::{ActionError, RetargetPair};
use crate::viewport_agent::Handler;

/// Fields whose strings are identities, not references.
const IDENTITY_FIELDS: [&str; 3] = ["guid", "parent", "name"];

/// The most choices the picker draws at once (the filter narrows the rest).
const MAX_SHOWN_CHOICES: usize = 400;

/// The longest string considered as a path reference.
const MAX_PATH_LEN: usize = 512;

/// One missing reference of a document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingRef {
    /// The reference: a project-relative path (`assets/...`; a bare `x` in the document is listed
    /// as `assets/x`) or `asset:<id>`.
    pub reference: String,
    /// The reference's kind: the asset search type or compound suffix of a path
    /// ([`crate::content_actions::kind_key`]); `prefab` for a prefab instance's id, `asset` for
    /// another id reference.
    pub kind: String,
    /// The entities holding the reference (their names, or the document for a level setting),
    /// sorted.
    pub owners: Vec<String>,
}

impl MissingRef {
    /// Whether the reference is an asset id reference (`asset:<id>`).
    #[must_use]
    pub fn is_id(&self) -> bool {
        self.reference.starts_with("asset:")
    }

    /// The agent's form.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({ "reference": self.reference, "kind": self.kind, "owners": self.owners })
    }
}

/// Whether `rel` names a prefab or a prefab variant.
fn is_prefab_name(rel: &str) -> bool {
    let lower = rel.to_ascii_lowercase();
    lower.ends_with(".prefab.ron") || lower.ends_with(".variant.ron")
}

/// Whether `to` (project-relative) can replace `row`: a path reference takes an asset of its own
/// kind, a prefab instance's id a prefab or variant, another id reference any asset.
#[must_use]
pub fn accepts(row: &MissingRef, to: &str) -> bool {
    if row.is_id() {
        return row.kind != "prefab" || is_prefab_name(to);
    }
    crate::content_actions::kind_key(&with_assets_prefix(to)) == row.kind
}

/// `rel` with the `assets/` prefix.
fn with_assets_prefix(rel: &str) -> String {
    let rel = rel.trim().replace('\\', "/");
    if rel.starts_with("assets/") {
        rel
    } else {
        format!("assets/{rel}")
    }
}

/// A string found in the document, with the field that holds it and its owner.
struct Found {
    text: String,
    field: Option<String>,
    owner: String,
}

/// Collects every string value under `value` (map keys and identity fields skipped). A map with
/// a `guid` and a `name` is an entity: the strings under it belong to that name.
fn walk(value: &ron::Value, field: Option<&str>, owner: &str, out: &mut Vec<Found>) {
    match value {
        ron::Value::Map(map) => {
            let text_of = |key: &str| {
                map.iter().find_map(|(k, v)| match (k, v) {
                    (ron::Value::String(k), ron::Value::String(v)) if k == key => Some(v.clone()),
                    _ => None,
                })
            };
            let entity =
                text_of("guid").map(|guid| text_of("name").filter(|n| !n.is_empty()).unwrap_or(guid));
            let owner = entity.as_deref().unwrap_or(owner);
            for (key, value) in map.iter() {
                let key = match key {
                    ron::Value::String(key) => Some(key.as_str()),
                    _ => None,
                };
                if key.is_some_and(|key| IDENTITY_FIELDS.contains(&key)) {
                    continue;
                }
                walk(value, key.or(field), owner, out);
            }
        }
        ron::Value::Seq(items) => {
            for item in items {
                walk(item, field, owner, out);
            }
        }
        ron::Value::Option(Some(inner)) => walk(inner, field, owner, out),
        ron::Value::String(text) => out.push(Found {
            text: text.clone(),
            field: field.map(str::to_string),
            owner: owner.to_string(),
        }),
        _ => {}
    }
}

/// Whether `text` reads as a project path naming an asset: relative, no scheme or drive, an asset
/// type the search knows (or a `.ron` document), and inside the project by the path rule.
fn is_path_candidate(text: &str) -> bool {
    if text.is_empty()
        || text.len() > MAX_PATH_LEN
        || text.starts_with('/')
        || text.contains([':', '\\', '*', '?', '\n', '\r', '\t'])
    {
        return false;
    }
    let lower = text.to_ascii_lowercase();
    if crate::asset_search::asset_type(&lower) == "other" && !lower.ends_with(".ron") {
        return false;
    }
    regia_core::project_path::check_relative(text.strip_prefix("assets/").unwrap_or(text)).is_ok()
}

/// Every asset id a `.meta` under `assets/` carries (hidden entries and symlinks skipped).
fn project_asset_ids(root: &Path) -> BTreeSet<Guid> {
    let mut ids = BTreeSet::new();
    let mut stack = vec![root.join("assets")];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.filter_map(Result::ok) {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                stack.push(entry.path());
            } else if kind.is_file()
                && name.ends_with(".meta")
                && let Ok(bytes) = regia_agent::confined_fs::read(entry.path())
                && let Ok(meta) = regia_asset::MetaSidecar::from_ron(&bytes)
            {
                ids.insert(meta.id.0);
            }
        }
    }
    ids
}

/// The document text at `full`: a `.level.d` directory is assembled into one scene first.
fn document_text(full: &Path) -> Result<String, String> {
    let name = full.to_string_lossy();
    let is_level = name
        .trim_end_matches(['/', '\\'])
        .ends_with(regia_scene::level_dir::LEVEL_DIR_SUFFIX)
        || name.ends_with(regia_scene::level_dir::LEVEL_FILE_SUFFIX);
    if is_level
        && matches!(
            regia_scene::level_dir::level_form(full),
            Ok(regia_scene::level_dir::LevelForm::Dir)
        )
    {
        let scene = regia_scene::level_dir::read_level_as_stored(full).map_err(|e| e.to_string())?;
        return ron::ser::to_string(&scene).map_err(|e| e.to_string());
    }
    regia_agent::confined_fs::read_to_string(full).map_err(|e| format!("cannot read {}: {e}", full.display()))
}

/// Every string of the document `text` (see [`walk`]), owned by `document` outside entities.
///
/// The text is parsed split ([`regia_scene::format::scene_values_from_ron_str`]): one
/// whole-document `ron::Value` parse is quadratic in the file size and took about 20 s on a
/// 10,000-entity level in a debug build.
fn collect_strings(text: &str, document: &str) -> Result<Vec<Found>, ron::error::SpannedError> {
    let values = regia_scene::format::scene_values_from_ron_str(text)?;
    let mut found = Vec::new();
    walk(&values.header, None, document, &mut found);
    // Records walk as they would inside the header's `entities` list.
    for entity in &values.entities {
        walk(entity, Some("entities"), document, &mut found);
    }
    Ok(found)
}

/// The missing references of the level or prefab at `full` (under `root`), sorted by reference.
///
/// # Errors
/// The document cannot be read or is not RON.
pub fn scan_file(root: &Path, full: &Path) -> Result<Vec<MissingRef>, String> {
    let _span = tracing::info_span!(target: "regia_editor", "missing_refs_scan").entered();
    let text = document_text(full)?;
    let document = crate::content::slash_path(full.strip_prefix(root).unwrap_or(full));
    let found = collect_strings(&text, &document).map_err(|e| format!("{}: {e}", full.display()))?;
    let mut ids: Option<BTreeSet<Guid>> = None;
    let mut rows: BTreeMap<String, (String, BTreeSet<String>)> = BTreeMap::new();
    for item in found {
        let (reference, kind) = if let Some(id) = item.text.strip_prefix("asset:") {
            let Ok(guid) = id.trim().parse::<Guid>() else {
                continue;
            };
            if ids.get_or_insert_with(|| project_asset_ids(root)).contains(&guid) {
                continue;
            }
            let kind = if item.field.as_deref() == Some("prefab") {
                "prefab"
            } else {
                "asset"
            };
            (format!("asset:{}", id.trim()), kind.to_string())
        } else {
            if !is_path_candidate(&item.text)
                || root.join(&item.text).exists()
                || root.join(with_assets_prefix(&item.text)).exists()
            {
                continue;
            }
            // Both spellings of one file (`assets/x` and `x`) are one row: the retarget step
            // rewrites both.
            let reference = with_assets_prefix(&item.text);
            let kind = crate::content_actions::kind_key(&reference);
            (reference, kind)
        };
        let is_prefab = kind == "prefab";
        let row = rows.entry(reference).or_insert_with(|| (kind, BTreeSet::new()));
        // An id held by a `prefab` field is a prefab row wherever its first occurrence sits: the
        // header (resources, settings) is walked before the entity records.
        if is_prefab {
            row.0 = "prefab".to_string();
        }
        row.1.insert(item.owner);
    }
    Ok(rows
        .into_iter()
        .map(|(reference, (kind, owners))| MissingRef {
            reference,
            kind,
            owners: owners.into_iter().collect(),
        })
        .collect())
}

/// The open dialog: the document, its missing references, and the picker over the selected row.
#[derive(Resource, Debug, Clone, Default)]
pub struct MissingRefsDialog {
    /// The document (project-relative).
    pub file: String,
    /// The document's full path.
    pub full: PathBuf,
    /// Whether the document is a prefab (opened in prefab edit mode).
    pub prefab: bool,
    /// The missing references, sorted.
    pub rows: Vec<MissingRef>,
    /// The row the picker serves.
    pub selected: usize,
    /// Assets that can replace the selected row (same file name first), cached when the selection
    /// changes so a frame only filters them.
    pub choices: Vec<String>,
    /// The filter text over `choices`.
    pub filter: String,
    /// The chosen replacement.
    pub chosen: Option<String>,
    /// The last refusal.
    pub error: Option<String>,
    focus_asked: bool,
    row_keys: crate::canvas_keys::ListKeys,
}

impl MissingRefsDialog {
    /// The agent's form.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "dialog": true,
            "file": self.file,
            "prefab": self.prefab,
            "missing": self.rows.iter().map(MissingRef::to_json).collect::<Vec<_>>(),
        })
    }
}

/// The replacements offered for `row`: for a path, the same-name assets first, then every asset of
/// its kind; for an id reference, the prefabs (a prefab instance) or every asset with a `.meta`.
fn choices_for(world: &mut World, root: &Path, row: &MissingRef) -> Vec<String> {
    let mut choices = if row.is_id() {
        Vec::new()
    } else {
        crate::content_actions::find_similar(root, &row.reference)
    };
    let mut index = world.get_resource_or_insert_with(crate::content_index::ContentIndex::default);
    index.ensure(Some(root));
    for (path, _) in index.assets().iter() {
        let fits = if row.is_id() {
            accepts(row, path) && regia_asset::meta_path_for(&root.join(path)).is_file()
        } else {
            accepts(row, path)
        };
        if fits && !choices.contains(path) {
            choices.push(path.clone());
        }
    }
    choices
}

/// Points the picker at row `at`: its choices, and the first similar one chosen.
fn select_row(world: &mut World, root: &Path, dialog: &mut MissingRefsDialog, at: usize) {
    dialog.selected = at.min(dialog.rows.len().saturating_sub(1));
    dialog.filter.clear();
    dialog.error = None;
    dialog.choices = match dialog.rows.get(dialog.selected) {
        Some(row) => choices_for(world, root, row),
        None => Vec::new(),
    };
    let similar_first = dialog.rows.get(dialog.selected).is_some_and(|row| !row.is_id());
    dialog.chosen = if similar_first {
        dialog.choices.first().cloned()
    } else {
        None
    };
}

/// Scans the document just opened at `full` and opens the dialog when it has missing references
/// (an earlier dialog closes either way). Answers how many references are missing. Called by the
/// open paths a person or an agent takes, not by reloads.
pub fn check_after_open(world: &mut World, full: &Path) -> usize {
    world.remove_resource::<MissingRefsDialog>();
    let Some(root) = crate::mesh_source::project_root(world) else {
        return 0;
    };
    let rows = match scan_file(&root, full) {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(target: "regia_editor", "missing-reference check skipped: {error}");
            return 0;
        }
    };
    if rows.is_empty() {
        return 0;
    }
    let file = crate::content::slash_path(full.strip_prefix(&root).unwrap_or(full));
    tracing::info!(target: "regia_editor", "{file} references {} missing file(s)", rows.len());
    let count = rows.len();
    let mut dialog = MissingRefsDialog {
        prefab: is_prefab_name(&file),
        file,
        full: full.to_path_buf(),
        rows,
        ..MissingRefsDialog::default()
    };
    select_row(world, &root, &mut dialog, 0);
    world.insert_resource(dialog);
    count
}

/// What a [`fix`] changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FixOutcome {
    /// The references pointed elsewhere.
    pub fixed: Vec<String>,
    /// The rewritten files (project-relative), sorted.
    pub rewritten: Vec<String>,
    /// Missing references left in the document.
    pub remaining: usize,
    /// Whether the dialog closed (nothing is missing any more).
    pub closed: bool,
}

impl FixOutcome {
    /// The agent's answer.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "fixed": self.fixed,
            "rewritten": self.rewritten,
            "remaining": self.remaining,
            "closed": self.closed,
        })
    }
}

/// Refuses a fix while the document has unsaved edits (they would overwrite the rewrite on save)
/// or is a prefab opened in place (its session does not follow a rewrite).
fn check_document_follows(world: &World, dialog: &MissingRefsDialog) -> Result<(), ActionError> {
    if let Some(mode) = world.get_resource::<crate::prefab_edit::PrefabEditMode>()
        && mode.editing() == Some(dialog.full.as_path())
    {
        if mode.in_context() {
            return Err(ActionError::new(
                "missing_refs_prefab_in_place",
                format!(
                    "{} is open in place: exit prefab edit mode and open it on its own to fix it",
                    dialog.file
                ),
            ));
        }
        if crate::prefab_edit::is_dirty(world) {
            return Err(ActionError::new(
                "missing_refs_unsaved",
                format!("{} has unsaved edits: save or undo them first", dialog.file),
            ));
        }
        return Ok(());
    }
    let open_here = world
        .get_resource::<crate::level_io::OpenLevel>()
        .and_then(|open| open.path.clone())
        .is_some_and(|open| open == dialog.full);
    if open_here
        && world
            .get_resource::<crate::command::UndoStack>()
            .is_some_and(crate::command::UndoStack::is_dirty)
    {
        return Err(ActionError::new(
            "missing_refs_unsaved",
            format!("{} has unsaved edits: save or undo them first", dialog.file),
        ));
    }
    Ok(())
}

/// Points the missing reference `from` (a row of the open dialog) at `to`, an existing asset, or
/// with `all` every row of `from`'s kind at `to`, through the retarget step as one undo step. The
/// document is scanned again; the dialog closes when nothing is missing.
///
/// # Errors
/// `missing_refs_no_dialog`, `missing_refs_unknown_reference` (`from` is not a row),
/// `missing_refs_kind_mismatch`, `missing_refs_unsaved`, `missing_refs_prefab_in_place`, or a
/// refusal of [`crate::content_actions::retarget`] / [`crate::content_actions::retarget_many`].
pub fn fix(world: &mut World, from: &str, to: &str, all: bool) -> Result<FixOutcome, ActionError> {
    let Some(mut dialog) = world.get_resource::<MissingRefsDialog>().cloned() else {
        return Err(ActionError::new(
            "missing_refs_no_dialog",
            "no missing-references dialog is open",
        ));
    };
    let Some(root) = crate::mesh_source::project_root(world) else {
        return Err(ActionError::new("missing_refs_no_dialog", "no project is open"));
    };
    let wanted = if from.trim().starts_with("asset:") {
        from.trim().to_string()
    } else {
        with_assets_prefix(from)
    };
    let Some(row) = dialog.rows.iter().find(|row| row.reference == wanted).cloned() else {
        return Err(ActionError::new(
            "missing_refs_unknown_reference",
            format!("{from:?} is not a missing reference of {}", dialog.file),
        ));
    };
    if !accepts(&row, to) {
        return Err(ActionError::new(
            "missing_refs_kind_mismatch",
            format!("{to} cannot replace {from} (a {} reference)", row.kind),
        ));
    }
    check_document_follows(world, &dialog)?;
    let targets: Vec<&MissingRef> = if all {
        dialog
            .rows
            .iter()
            .filter(|other| other.kind == row.kind && other.is_id() == row.is_id())
            .collect()
    } else {
        vec![&row]
    };
    let (fixed, rewritten) = if let [only] = targets.as_slice()
        && !only.is_id()
    {
        let outcome = crate::content_actions::retarget(world, &root, &only.reference, to)?;
        (vec![only.reference.clone()], outcome.rewritten)
    } else {
        let pairs: Vec<RetargetPair> = targets
            .iter()
            .map(|target| RetargetPair {
                from: target.reference.clone(),
                to: to.to_string(),
            })
            .collect();
        let outcome = crate::content_actions::retarget_many(world, &root, &pairs)?;
        (
            targets.iter().map(|t| t.reference.clone()).collect(),
            outcome.rewritten,
        )
    };
    let rows = scan_file(&root, &dialog.full).unwrap_or_default();
    let remaining = rows.len();
    if rows.is_empty() {
        world.remove_resource::<MissingRefsDialog>();
    } else {
        let keep = dialog.rows.get(dialog.selected).map(|r| r.reference.clone());
        dialog.rows = rows;
        let at = keep
            .and_then(|keep| dialog.rows.iter().position(|r| r.reference == keep))
            .unwrap_or(0);
        select_row(world, &root, &mut dialog, at);
        dialog.focus_asked = false;
        world.insert_resource(dialog);
    }
    Ok(FixOutcome {
        fixed,
        rewritten,
        remaining,
        closed: remaining == 0,
    })
}

/// Closes the dialog and keeps the document open as loaded: a missing asset draws as the loader's
/// placeholder. The list goes to the log (one warning line per reference). Answers the document
/// and its missing references.
///
/// # Errors
/// `missing_refs_no_dialog`.
pub fn open_anyway(world: &mut World) -> Result<MissingRefsDialog, ActionError> {
    let Some(dialog) = world.remove_resource::<MissingRefsDialog>() else {
        return Err(ActionError::new(
            "missing_refs_no_dialog",
            "no missing-references dialog is open",
        ));
    };
    tracing::warn!(
        target: "regia_editor",
        "{} opened with {} missing reference(s); they load as placeholders",
        dialog.file,
        dialog.rows.len()
    );
    for row in &dialog.rows {
        tracing::warn!(
            target: "regia_editor",
            "{}: missing {} {} (held by {})",
            dialog.file,
            row.kind,
            row.reference,
            row.owners.join(", ")
        );
    }
    Ok(dialog)
}

/// The owners of a row as one short line: the first three names and a count of the rest.
fn owners_line(owners: &[String]) -> String {
    match owners.len() {
        0..=3 => owners.join(", "),
        n => format!("{} +{}", owners[..3].join(", "), n - 3),
    }
}

/// What the dialog's controls asked for this frame.
enum Choice {
    Select(usize),
    Fix { all: bool },
    OpenAnyway,
}

/// Draws the dialog while one is open; answers a status line for the shell's toast. Every
/// control is a focusable widget with a label: Tab reaches the rows, the filter, the choices and
/// the buttons. Focused reference rows use Up/Down and Enter/Space to select a reference;
/// elsewhere Up/Down move the replacement choice and Enter fixes it. Escape opens anyway.
pub fn dialog_window(ctx: &egui::Context, world: &mut World) -> Option<String> {
    let mut dialog = world.remove_resource::<MissingRefsDialog>()?;
    let _span = tracing::info_span!(target: "regia_editor", "missing_refs_dialog").entered();
    let mut choice = None;
    egui::Window::new(tr!("ed-missing-refs-title", "Missing references"))
        .collapsible(false)
        .resizable(true)
        .default_width(560.0)
        .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
        .show(ctx, |ui| {
            if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
                choice = Some(Choice::OpenAnyway);
            }
            ui.label(tr!(
                "ed-missing-refs-intro",
                "{ $file } references { $count ->\n    [one] 1 file that is\n   *[other] { $count } files that are\n} not in the project. Pick a replacement, or open it anyway with placeholders.",
                file = dialog.file,
                count = dialog.rows.len()
            ));
            ui.separator();
            ui.label(tr!("ed-missing-refs-missing-files", "Missing files"));
            dialog.row_keys.retarget(Some(dialog.selected));
            let row_events = crate::canvas_keys::list_rows(
                ui,
                "missing_refs_rows",
                &mut dialog.row_keys,
                dialog.rows.len(),
                160.0,
                Some(dialog.selected),
                &|at| {
                    let row = &dialog.rows[at];
                    tr!(
                        "ed-missing-refs-row",
                        "{ $reference } ({ $kind }), used by { $owners }",
                        reference = row.reference,
                        kind = row.kind,
                        owners = owners_line(&row.owners)
                    )
                },
            );
            for event in row_events {
                if let crate::canvas_keys::RowKey::Activate(at) = event {
                    choice = Some(Choice::Select(at));
                }
            }
            if !dialog.row_keys.row_focused
                && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter))
            {
                choice = Some(Choice::Fix { all: false });
            }
            ui.separator();
            let reference = dialog
                .rows
                .get(dialog.selected)
                .map(|row| row.reference.clone())
                .unwrap_or_default();
            ui.label(tr!(
                "ed-missing-refs-replacement-for",
                "Replacement for { $reference }:",
                reference = reference
            ));
            let label = ui.label(tr!("ed-missing-refs-filter", "Filter"));
            let field = ui.add(crate::controls::floor_text_line(ui, &mut dialog.filter)).labelled_by(label.id);
            if !dialog.focus_asked {
                field.request_focus();
                dialog.focus_asked = true;
            }
            let needle = dialog.filter.to_lowercase();
            let shown: Vec<&String> = dialog
                .choices
                .iter()
                .filter(|path| needle.is_empty() || path.to_lowercase().contains(&needle))
                .take(MAX_SHOWN_CHOICES)
                .collect();
            let step = ui.input_mut(|i| {
                if i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown) {
                    1
                } else if i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp) {
                    -1
                } else {
                    0
                }
            });
            let mut picked = None;
            if step != 0 && !shown.is_empty() {
                field.request_focus();
                let at = shown
                    .iter()
                    .position(|p| dialog.chosen.as_deref() == Some(p.as_str()));
                let next = match at {
                    Some(at) => at.saturating_add_signed(step).min(shown.len() - 1),
                    None => 0,
                };
                picked = Some(shown[next].clone());
            }
            egui::ScrollArea::vertical()
                .id_salt("missing_refs_choices")
                .max_height(200.0)
                .show(ui, |ui| {
                    if shown.is_empty() {
                        ui.weak(tr!(
                            "ed-missing-refs-no-asset-of-this-kind",
                            "No asset of this kind matches"
                        ));
                    }
                    for path in &shown {
                        let on = dialog.chosen.as_deref() == Some(path.as_str());
                        let response = ui.selectable_label(on, path.as_str());
                        if on && step != 0 {
                            response.scroll_to_me(None);
                        }
                        if response.clicked() {
                            picked = Some((*path).clone());
                        }
                    }
                });
            if picked.is_some() {
                dialog.chosen = picked;
            }
            if let Some(error) = &dialog.error {
                ui.colored_label(ui.visuals().error_fg_color, error);
            }
            ui.horizontal(|ui| {
                let ready = dialog.chosen.is_some();
                if crate::agent_parity::action_enabled(ui, ready, &crate::agent_parity::MISSING_REFS_FIX, None)
                    .clicked()
                {
                    choice = Some(Choice::Fix { all: false });
                }
                if crate::agent_parity::action_enabled(ui, ready, &crate::agent_parity::MISSING_REFS_FIX_ALL, None)
                    .clicked()
                {
                    choice = Some(Choice::Fix { all: true });
                }
                if crate::agent_parity::action_button(ui, &crate::agent_parity::MISSING_REFS_OPEN_ANYWAY).clicked() {
                    choice = Some(Choice::OpenAnyway);
                }
            });
        });
    match choice {
        None => {
            world.insert_resource(dialog);
            None
        }
        Some(Choice::Select(at)) => {
            if let Some(root) = crate::mesh_source::project_root(world) {
                select_row(world, &root, &mut dialog, at);
            }
            world.insert_resource(dialog);
            None
        }
        Some(Choice::OpenAnyway) => {
            world.insert_resource(dialog);
            open_anyway(world).ok().map(|dialog| {
                tr!(
                    "ed-missing-refs-opened-anyway",
                    "Opened { $file } with { $count ->\n    [one] 1 missing reference\n   *[other] { $count } missing references\n}; the list is in the log",
                    file = dialog.file,
                    count = dialog.rows.len()
                )
            })
        }
        Some(Choice::Fix { all }) => {
            let from = dialog.rows.get(dialog.selected).map(|row| row.reference.clone());
            let to = dialog.chosen.clone();
            world.insert_resource(dialog);
            let (Some(from), Some(to)) = (from, to) else {
                return None;
            };
            match fix(world, &from, &to, all) {
                Ok(outcome) => Some(tr!(
                    "ed-missing-refs-fixed",
                    "Pointed { $count ->\n    [one] 1 missing reference\n   *[other] { $count } missing references\n} at { $to } ({ $files ->\n    [one] 1 file\n   *[other] { $files } files\n} rewritten)",
                    count = outcome.fixed.len(),
                    to = to,
                    files = outcome.rewritten.len()
                )),
                Err(error) => {
                    if let Some(mut dialog) = world.get_resource_mut::<MissingRefsDialog>() {
                        dialog.error = Some(error.to_string());
                    }
                    None
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Agent methods
// ---------------------------------------------------------------------------

/// The project root, or `project_not_open`.
fn project_root(world: &World) -> Result<PathBuf, RpcError> {
    crate::mesh_source::project_root(world).ok_or_else(|| {
        crate::asset_ops_agent::reasoned("project_not_open", "no project is open (editor.open_project)")
    })
}

fn missing_references(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let path = match params.get("path") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.is_empty() => None,
        Some(Value::String(s)) => Some(s.as_str()),
        Some(_) => return Err(RpcError::invalid_params("`path` must be a string")),
    };
    let Some(path) = path else {
        return Ok(match world.get_resource::<MissingRefsDialog>() {
            Some(dialog) => dialog.to_json(),
            None => json!({ "dialog": false, "file": null, "prefab": false, "missing": [] }),
        });
    };
    let root = project_root(world)?;
    let full = crate::asset_ops_agent::assets_request_path(&root, "path", path)?;
    let file = crate::content::slash_path(full.strip_prefix(&root).unwrap_or(&full));
    if !full.exists() {
        return Err(RpcError::not_found(
            format!("{file} does not exist"),
            "editor.list_assets shows the project's files",
        ));
    }
    let rows = scan_file(&root, &full)
        .map_err(|e| crate::asset_ops_agent::reasoned("missing_refs_unreadable", e))?;
    Ok(json!({
        "dialog": false,
        "file": file,
        "prefab": is_prefab_name(&file),
        "missing": rows.iter().map(MissingRef::to_json).collect::<Vec<_>>(),
    }))
}

fn missing_references_fix(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let root = project_root(world)?;
    let from = params
        .get("from")
        .and_then(Value::as_str)
        .filter(|p| !p.is_empty())
        .ok_or_else(|| RpcError::invalid_params("`from` (a missing reference of the dialog) is required"))?;
    let to = params
        .get("to")
        .and_then(Value::as_str)
        .filter(|p| !p.is_empty())
        .ok_or_else(|| RpcError::invalid_params("`to` (the asset to point at) is required"))?;
    let all = match params.get("all") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(all)) => *all,
        Some(_) => return Err(RpcError::invalid_params("`all` must be a boolean")),
    };
    crate::asset_ops_agent::assets_request_path(&root, "to", to)?;
    fix(world, from, to, all)
        .map(|outcome| outcome.to_json())
        .map_err(|e| e.to_rpc())
}

fn missing_references_open_anyway(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    let dialog = open_anyway(world).map_err(|e| e.to_rpc())?;
    Ok(json!({
        "file": dialog.file,
        "logged": dialog.rows.iter().map(|row| row.reference.clone()).collect::<Vec<_>>(),
    }))
}

/// The missing-references agent methods (`book/agents/missing-references.md`).
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.missing_references",
                tool: "missing_references",
                description: "The missing-references dialog that opening a level or prefab with references to \
                    files not in the project shows: the document and each missing reference (a path or \
                    asset:<id>) with its kind and the entities that hold it. With `path`, scans that level or \
                    prefab without opening it (`dialog: false`).",
                params: &[ParamSchema {
                    name: "path",
                    kind: "string",
                    required: false,
                    description: "A level or prefab to scan (project-relative); omitted, the open dialog.",
                }],
                result: "{ dialog, file, prefab, missing: [{ reference, kind, owners }] }",
                mutating: false,
                permission: Permission::Read,
            },
            missing_references as Handler,
        ),
        (
            MethodSchema {
                name: "editor.missing_references_fix",
                tool: "missing_references_fix",
                description: "The dialog's Fix: points the missing reference `from` at `to`, an existing asset of \
                    its kind, through the retarget step (every project text asset naming it is rewritten) as \
                    one undo step. `all: true` is Fix all of this kind: every row of `from`'s kind gets the same \
                    pick, still one undo step. The document reloads; the dialog closes when nothing is missing.",
                params: &[
                    ParamSchema {
                        name: "from",
                        kind: "string",
                        required: true,
                        description: "A missing reference of the open dialog, as listed.",
                    },
                    ParamSchema {
                        name: "to",
                        kind: "string",
                        required: true,
                        description: "The replacement asset (project-relative, under assets/).",
                    },
                    ParamSchema {
                        name: "all",
                        kind: "boolean",
                        required: false,
                        description: "Apply the pick to every missing reference of the same kind.",
                    },
                ],
                result: "{ fixed: [reference], rewritten: [path], remaining, closed }",
                mutating: true,
                permission: Permission::Assets,
            },
            missing_references_fix as Handler,
        ),
        (
            MethodSchema {
                name: "editor.missing_references_open_anyway",
                tool: "missing_references_open_anyway",
                description: "The dialog's Open anyway: closes it and keeps the document as loaded, the missing \
                    assets drawn as placeholders; the list is written to the log.",
                params: &[],
                result: "{ file, logged: [reference] }",
                mutating: true,
                permission: Permission::EditScene,
            },
            missing_references_open_anyway as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::UndoStack;

    /// A scratch project (pid + counter, never the source tree) with the editor resources.
    fn project(label: &str) -> (World, PathBuf) {
        let root = regia_test_utils::unique_temp_dir(label);
        std::fs::create_dir_all(root.join("assets/levels")).expect("assets");
        let mut world = World::new();
        world.insert_resource(crate::agent_ext::EditorProject {
            root: Some(root.clone()),
        });
        (world, root)
    }

    /// Writes `rel` with `bytes` and a `.meta` with a fresh id; answers the id text.
    fn asset(root: &Path, rel: &str, bytes: &[u8]) -> String {
        let full = root.join(rel);
        std::fs::create_dir_all(full.parent().expect("parent")).expect("dir");
        std::fs::write(&full, bytes).expect("asset");
        let id = regia_asset::AssetId::new_random();
        let meta = regia_asset::MetaSidecar::new("ron", id)
            .to_ron_string()
            .expect("meta");
        std::fs::write(regia_asset::meta_path_for(&full), meta).expect("meta file");
        id.to_string()
    }

    fn call(world: &mut World, method: &str, params: Value) -> Result<Value, RpcError> {
        let mut extension = regia_agent::extension::AgentExtension::default();
        for (schema, handler) in methods() {
            extension.register(schema, handler);
        }
        let (_, handler) = extension
            .method(method)
            .unwrap_or_else(|| panic!("{method} is not registered"));
        handler(world, &params)
    }

    fn reason(result: Result<Value, RpcError>) -> String {
        match result {
            Ok(value) => panic!("expected an error, got {value}"),
            Err(error) => error
                .data
                .as_ref()
                .and_then(|data| data.get("reason"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        }
    }

    const GONE_PREFAB: &str = "asset:0b9e2f6a-1e42-4c11-8d5a-3c2f7e10d0aa";

    /// A level with two entities naming one missing mesh (in both spellings), one a second
    /// missing mesh and a missing texture, one a missing prefab, and one a present mesh.
    fn level_text() -> String {
        format!(
            r#"SceneFile(
    format_version: 1,
    entities: [
        (
            guid: "3f7a1c2e-8b64-4a35-9d20-6f1e2b3c4d5a",
            name: "Crate A",
            components: {{
                "regia_render::MeshRef": (path: "meshes/gone.gltf"),
                "regia_render::Material": (albedo: "textures/gone.png"),
            }},
        ),
        (
            guid: "9b2e6f0a-1e42-4c11-8d5a-3c2f7e10d0aa",
            name: "Crate B",
            components: {{
                "regia_render::MeshRef": (path: "assets/meshes/gone.gltf"),
            }},
        ),
        (
            guid: "5a6b7c8d-9e0f-4a1b-8c2d-3e4f5a6b7c8d",
            name: "Barrel",
            components: {{
                "regia_render::MeshRef": (path: "meshes/lost.gltf"),
            }},
        ),
        (
            guid: "c7d4e2f8-93b1-4a67-8e0c-5d6f7a8b9c0d",
            name: "Wall",
            components: {{
                "regia_render::MeshRef": (path: "meshes/here.gltf"),
                "regia_scene::components::Tags": (["ground", "walkable"]),
            }},
        ),
        (
            guid: "d1e2f3a4-b5c6-4d7e-8f90-a1b2c3d4e5f6",
            name: "Lamp",
            prefab_instance: (prefab: "{GONE_PREFAB}"),
        ),
    ],
)"#
        )
    }

    /// The split parse finds the same strings, fields and owners as one whole-document walk.
    #[test]
    fn split_collection_matches_the_whole_document_walk() {
        let key = |found: Vec<Found>| {
            let mut rows: Vec<_> = found
                .into_iter()
                .map(|item| (item.text, item.field, item.owner))
                .collect();
            rows.sort();
            rows
        };
        let text = level_text().replace(
            "    entities: [",
            "    settings: (sky: \"textures/sky.png\"),\n    entities: [",
        );
        let whole: ron::Value = ron::from_str(&text).expect("whole parse");
        let mut expected = Vec::new();
        walk(&whole, None, "doc", &mut expected);
        let split = collect_strings(&text, "doc").expect("split parse");
        // Sorted: the split walk visits the header before the records, the whole walk the map's
        // key order. Row kinds do not depend on that order (see the prefab-kind test below).
        let (split, expected) = (key(split), key(expected));
        assert!(
            split.contains(&("textures/sky.png".into(), Some("sky".into()), "doc".into())),
            "{split:?}"
        );
        assert!(split.iter().any(|row| row.2 == "Lamp"), "{split:?}");
        assert_eq!(split, expected);
    }

    /// A missing prefab id that a resource also names is a prefab row. The header (with its
    /// resources) is walked before the entity records, so the first occurrence is not the
    /// `prefab` field; the kind must not depend on that order.
    #[test]
    fn a_prefab_id_a_resource_also_names_keeps_the_prefab_kind() {
        let (_world, root) = project("missing_refs_prefab_kind");
        let text = level_text().replace(
            "    ],\n)",
            &format!("    ],\n    resources: {{\"game::Spawner\": (player: \"{GONE_PREFAB}\")}},\n)"),
        );
        assert!(text.contains("game::Spawner"), "{text}");
        let level = root.join("assets/levels/yard.level.ron");
        std::fs::write(&level, &text).expect("level");
        let rows = scan_file(&root, &level).expect("scan");
        let row = rows
            .iter()
            .find(|row| row.reference == GONE_PREFAB)
            .unwrap_or_else(|| panic!("{GONE_PREFAB} is listed: {rows:?}"));
        assert_eq!(row.kind, "prefab", "{rows:?}");
        assert!(row.owners.iter().any(|owner| owner == "Lamp"), "{rows:?}");
    }

    #[test]
    fn ast05_missing_refs_dialog_fix_and_open_anyway() {
        let (mut world, root) = project("missing_refs_ast05");
        asset(&root, "assets/meshes/here.gltf", b"mesh");
        asset(&root, "assets/meshes/crate.gltf", b"mesh");
        asset(&root, "assets/textures/crate.png", b"png");
        asset(
            &root,
            "assets/prefabs/lamp.prefab.ron",
            b"SceneFile(format_version: 1, entities: [])",
        );
        let level = root.join("assets/levels/yard.level.ron");
        std::fs::write(&level, level_text()).expect("level");

        // Opening lists each missing reference once, with its kind and owners; the present mesh,
        // tags, guids and component names are not references.
        assert_eq!(check_after_open(&mut world, &level), 4);
        let listed = call(&mut world, "editor.missing_references", json!({})).expect("dialog");
        assert_eq!(listed["dialog"], true);
        assert_eq!(listed["file"], "assets/levels/yard.level.ron");
        let missing = listed["missing"].as_array().expect("rows");
        let row = |reference: &str| {
            missing
                .iter()
                .find(|row| row["reference"] == reference)
                .unwrap_or_else(|| panic!("{reference} is listed: {listed}"))
                .clone()
        };
        assert_eq!(
            row("assets/meshes/gone.gltf")["owners"],
            json!(["Crate A", "Crate B"])
        );
        assert_eq!(row("assets/meshes/gone.gltf")["kind"], "mesh");
        assert_eq!(row("assets/meshes/lost.gltf")["owners"], json!(["Barrel"]));
        assert_eq!(row("assets/textures/gone.png")["kind"], "texture");
        assert_eq!(row(GONE_PREFAB)["kind"], "prefab");
        assert_eq!(row(GONE_PREFAB)["owners"], json!(["Lamp"]));

        // A pick of another kind is refused before anything is written.
        assert_eq!(
            reason(call(
                &mut world,
                "editor.missing_references_fix",
                json!({ "from": "textures/gone.png", "to": "assets/meshes/crate.gltf" }),
            )),
            "missing_refs_kind_mismatch"
        );
        assert_eq!(std::fs::read_to_string(&level).expect("level"), level_text());

        // Fix one row: the existing retarget step, one undo step.
        let fixed = call(
            &mut world,
            "editor.missing_references_fix",
            json!({ "from": "textures/gone.png", "to": "assets/textures/crate.png" }),
        )
        .expect("fix");
        assert_eq!(fixed["fixed"], json!(["assets/textures/gone.png"]));
        assert_eq!(fixed["remaining"], 3);
        let text = std::fs::read_to_string(&level).expect("level");
        assert!(text.contains("\"textures/crate.png\""), "{text}");
        let stack = world.get_resource::<UndoStack>().expect("undo stack");
        assert_eq!(stack.undo_depth(), 1, "one fix is one undo step");

        // Fix all of this kind: both missing meshes (three references), one more undo step.
        let fixed = call(
            &mut world,
            "editor.missing_references_fix",
            json!({ "from": "assets/meshes/gone.gltf", "to": "assets/meshes/crate.gltf", "all": true }),
        )
        .expect("fix all");
        assert_eq!(
            fixed["fixed"],
            json!(["assets/meshes/gone.gltf", "assets/meshes/lost.gltf"])
        );
        assert_eq!(fixed["remaining"], 1);
        let text = std::fs::read_to_string(&level).expect("level");
        assert!(
            !text.contains("gone.gltf") && !text.contains("lost.gltf"),
            "{text}"
        );
        assert_eq!(
            world
                .get_resource::<UndoStack>()
                .expect("undo stack")
                .undo_depth(),
            2,
            "Fix all is one undo step"
        );

        // Undo puts the mesh references back as one step.
        let mut stack = world.remove_resource::<UndoStack>().expect("undo stack");
        assert!(stack.undo(&mut world));
        let text = std::fs::read_to_string(&level).expect("level");
        assert!(
            text.contains("\"meshes/gone.gltf\"")
                && text.contains("\"assets/meshes/gone.gltf\"")
                && text.contains("\"meshes/lost.gltf\""),
            "{text}"
        );
        assert!(stack.redo(&mut world));
        world.insert_resource(stack);

        // Open anyway logs the rest and closes the dialog; the file is left as it is.
        let before = std::fs::read_to_string(&level).expect("level");
        let opened =
            call(&mut world, "editor.missing_references_open_anyway", json!({})).expect("open anyway");
        assert_eq!(opened["logged"], json!([GONE_PREFAB]));
        assert!(world.get_resource::<MissingRefsDialog>().is_none());
        assert_eq!(std::fs::read_to_string(&level).expect("level"), before);
        assert_eq!(
            reason(call(
                &mut world,
                "editor.missing_references_open_anyway",
                json!({})
            )),
            "missing_refs_no_dialog"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_missing_prefab_id_takes_a_prefab_and_closes_the_dialog() {
        let (mut world, root) = project("missing_refs_prefab_id");
        let lamp = asset(
            &root,
            "assets/prefabs/lamp.prefab.ron",
            b"SceneFile(format_version: 1, entities: [])",
        );
        asset(&root, "assets/meshes/here.gltf", b"mesh");
        let level = root.join("assets/levels/l.level.ron");
        let text = format!(
            "SceneFile(format_version: 1, entities: [(guid: \"d1e2f3a4-b5c6-4d7e-8f90-a1b2c3d4e5f6\", name: \"Lamp\", prefab_instance: (prefab: \"{GONE_PREFAB}\"))])"
        );
        std::fs::write(&level, &text).expect("level");
        assert_eq!(check_after_open(&mut world, &level), 1);
        assert_eq!(
            reason(call(
                &mut world,
                "editor.missing_references_fix",
                json!({ "from": GONE_PREFAB, "to": "assets/meshes/here.gltf" }),
            )),
            "missing_refs_kind_mismatch"
        );
        let fixed = call(
            &mut world,
            "editor.missing_references_fix",
            json!({ "from": GONE_PREFAB, "to": "assets/prefabs/lamp.prefab.ron" }),
        )
        .expect("fix");
        assert_eq!(fixed["closed"], true);
        assert!(world.get_resource::<MissingRefsDialog>().is_none());
        let after = std::fs::read_to_string(&level).expect("level");
        assert!(after.contains(&format!("asset:{lamp}")), "{after}");
        // A clean document opens no dialog; scanning by path answers without one.
        assert_eq!(check_after_open(&mut world, &level), 0);
        let scanned = call(
            &mut world,
            "editor.missing_references",
            json!({ "path": "assets/levels/l.level.ron" }),
        )
        .expect("scan");
        assert_eq!(scanned["dialog"], false);
        assert_eq!(scanned["missing"], json!([]));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn refusals_name_their_reason() {
        let (mut world, root) = project("missing_refs_refusals");
        assert_eq!(
            reason(call(
                &mut world,
                "editor.missing_references_fix",
                json!({ "from": "meshes/gone.gltf", "to": "assets/meshes/here.gltf" }),
            )),
            "missing_refs_no_dialog"
        );
        asset(&root, "assets/meshes/here.gltf", b"mesh");
        let level = root.join("assets/levels/l.level.ron");
        std::fs::write(
            &level,
            "(entities: [(guid: \"g\", name: \"A\", mesh: \"meshes/gone.gltf\")])",
        )
        .expect("level");
        assert_eq!(check_after_open(&mut world, &level), 1);
        assert_eq!(
            reason(call(
                &mut world,
                "editor.missing_references_fix",
                json!({ "from": "meshes/other.gltf", "to": "assets/meshes/here.gltf" }),
            )),
            "missing_refs_unknown_reference"
        );
        assert!(
            call(
                &mut world,
                "editor.missing_references_fix",
                json!({ "from": "meshes/gone.gltf", "to": "../outside.gltf" }),
            )
            .is_err()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_dialog_draws_and_escape_opens_anyway() {
        let (mut world, root) = project("missing_refs_ui");
        asset(&root, "assets/meshes/crate.gltf", b"mesh");
        let level = root.join("assets/levels/l.level.ron");
        std::fs::write(
            &level,
            "(entities: [(guid: \"g\", name: \"A\", mesh: \"meshes/gone.gltf\")])",
        )
        .expect("level");
        assert_eq!(check_after_open(&mut world, &level), 1);
        let dialog = world.get_resource::<MissingRefsDialog>().expect("dialog");
        assert_eq!(
            dialog.chosen.as_deref(),
            Some("assets/meshes/crate.gltf"),
            "the same-kind asset is offered"
        );
        let ctx = egui::Context::default();
        let mut toast = None;
        crate::canvas_keys::test_input::frame(&ctx, [800.0, 600.0], vec![], |ui| {
            toast = dialog_window(ui.ctx(), &mut world);
        });
        assert!(toast.is_none() && world.get_resource::<MissingRefsDialog>().is_some());
        crate::canvas_keys::test_input::frame(
            &ctx,
            [800.0, 600.0],
            vec![crate::canvas_keys::test_input::key(
                egui::Key::Escape,
                egui::Modifiers::NONE,
            )],
            |ui| {
                toast = dialog_window(ui.ctx(), &mut world);
            },
        );
        assert!(toast.is_some(), "Escape is Open anyway");
        assert!(world.get_resource::<MissingRefsDialog>().is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_long_missing_reference_list_keeps_keyboard_navigation_bounded() {
        let (mut world, root) = project("missing_refs_long_list");
        let count = 50_000;
        let mut dialog = MissingRefsDialog {
            file: "assets/levels/large.level.ron".to_string(),
            full: root.join("assets/levels/large.level.ron"),
            rows: (0..count)
                .map(|index| MissingRef {
                    reference: format!("assets/meshes/missing_{index}.gltf"),
                    kind: "mesh".to_string(),
                    owners: vec![format!("Entity {index}")],
                })
                .collect(),
            selected: count - 1,
            focus_asked: true,
            ..MissingRefsDialog::default()
        };
        dialog.row_keys.focus(count - 1);
        world.insert_resource(dialog);
        let ctx = egui::Context::default();
        let draw = |world: &mut World, events| {
            crate::canvas_keys::test_input::frame(&ctx, [800.0, 600.0], events, |ui| {
                let _ = dialog_window(ui.ctx(), world);
            });
        };
        for _ in 0..3 {
            draw(&mut world, vec![]);
        }
        let dialog = world.resource::<MissingRefsDialog>();
        assert_eq!(dialog.row_keys.total, count);
        assert!(dialog.row_keys.drawn > 0 && dialog.row_keys.drawn < 40);
        assert_eq!(dialog.row_keys.focused(), Some(count - 1));

        draw(
            &mut world,
            vec![crate::canvas_keys::test_input::key(
                egui::Key::ArrowUp,
                egui::Modifiers::NONE,
            )],
        );
        draw(&mut world, vec![]);
        draw(
            &mut world,
            vec![crate::canvas_keys::test_input::key(
                egui::Key::Enter,
                egui::Modifiers::NONE,
            )],
        );
        let dialog = world.resource::<MissingRefsDialog>();
        assert_eq!(dialog.selected, count - 2, "Enter selects the focused reference");
        assert!(dialog.row_keys.drawn < 40);
        let _ = std::fs::remove_dir_all(&root);
    }
}
