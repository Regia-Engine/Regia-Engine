// SPDX-License-Identifier: MPL-2.0
//! Localization keys for Inspector text fields (ADR-13389). A text field holds a key as `"loc:<key>"`, the
//! form the runtime's text widgets resolve (`regia_ui` game widgets, `.ui.ron` spans).
//!
//! - **Catalog** ([`KeyCatalog`]): every key of the project with its source text and its text in the preview
//!   locale, built from the Localization panel's table. The Inspector reads a cached copy: it is rebuilt
//!   only when the panel reads the files again, or the project or the preview locale changes; never per
//!   frame.
//! - **Field tools**: a field holding a key shows the key's text in the preview locale (or
//!   a warning when the key is unknown) and a Keys button; the picker searches keys and their texts, and a
//!   pick writes `"loc:<key>"` into the field (the Inspector's own undo step). The field's context menu
//!   (right-click, or Shift+F10 while it has focus) opens the picker, or turns a plain text into a new key.
//! - **New key** ([`create_key`]): appends `key = text` to the source locale's file, one undo step; from the
//!   Inspector it joins the field edit, so one undo removes both.

use std::path::PathBuf;
use std::sync::Arc;

use regia_ecs::prelude::*;

use super::model::{self, LocTable, err};
use super::{LocPanel, with_panel};
use crate::data_panels::PanelError;

/// The prefix that marks a text field's value as a localization key.
pub const KEY_PREFIX: &str = "loc:";

/// The most keys the picker lists at once (the rest are reached by searching).
pub const PICKER_LIMIT: usize = 200;

/// One localization key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyEntry {
    /// The message id.
    pub key: String,
    /// Its text in the source locale (`None`: only other locales define it).
    pub source_text: Option<String>,
    /// Its text in the catalog's locale (`None`: that locale lacks it).
    pub text: Option<String>,
}

impl KeyEntry {
    /// The text a viewport in the catalog's locale shows: the locale's text, else the source text.
    #[must_use]
    pub fn shown(&self) -> Option<&str> {
        self.text.as_deref().or(self.source_text.as_deref())
    }
}

/// Every key of the project, sorted by key.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KeyCatalog {
    /// The source locale.
    pub source: String,
    /// The locale of [`KeyEntry::text`] (the preview locale, or the source).
    pub locale: String,
    /// The keys, sorted.
    pub entries: Vec<KeyEntry>,
}

impl KeyCatalog {
    /// The catalog of `table` with texts in `locale` (`None` or an unknown locale: the source).
    #[must_use]
    pub fn from_table(table: &LocTable, locale: Option<&str>) -> Self {
        let locale = locale
            .filter(|l| table.locales.iter().any(|t| t == l))
            .unwrap_or(&table.source)
            .to_owned();
        let mut entries: Vec<KeyEntry> = table
            .rows
            .iter()
            .map(|row| KeyEntry {
                key: row.key.clone(),
                source_text: row.cells.get(&table.source).and_then(|c| c.text.clone()),
                text: row.cells.get(&locale).and_then(|c| c.text.clone()),
            })
            .collect();
        entries.sort_by(|a, b| a.key.cmp(&b.key));
        Self {
            source: table.source.clone(),
            locale,
            entries,
        }
    }

    /// The entry of `key`.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&KeyEntry> {
        self.entries
            .binary_search_by(|e| e.key.as_str().cmp(key))
            .ok()
            .map(|i| &self.entries[i])
    }

    /// The entries whose key, source text or text contains `query` (case-insensitive; empty matches all), in
    /// key order: the first `limit` of them and how many match in total.
    #[must_use]
    pub fn search(&self, query: &str, limit: usize) -> (Vec<&KeyEntry>, usize) {
        let needle = query.trim().to_lowercase();
        let hit = |e: &&KeyEntry| {
            needle.is_empty()
                || e.key.to_lowercase().contains(&needle)
                || e.source_text
                    .as_ref()
                    .is_some_and(|t| t.to_lowercase().contains(&needle))
                || e.text
                    .as_ref()
                    .is_some_and(|t| t.to_lowercase().contains(&needle))
        };
        let mut total = 0;
        let mut out = Vec::new();
        for entry in self.entries.iter().filter(hit) {
            total += 1;
            if out.len() < limit {
                out.push(entry);
            }
        }
        (out, total)
    }
}

/// The key a field value names (`"loc:menu-start"` → `menu-start`); `None` for plain text.
#[must_use]
pub fn key_of(value: &str) -> Option<&str> {
    value
        .strip_prefix(KEY_PREFIX)
        .map(str::trim)
        .filter(|k| !k.is_empty())
}

/// The field value that names `key`.
#[must_use]
pub fn field_value(key: &str) -> String {
    format!("{KEY_PREFIX}{key}")
}

/// The cached catalog on the panel, with the root and preview locale it was built for.
pub(super) struct CachedKeys {
    root: PathBuf,
    locale: Option<String>,
    catalog: Arc<KeyCatalog>,
}

/// A fresh catalog read from the files on disk, texts in the preview locale.
///
/// # Errors
///
/// `loc_panel_no_project`, and the panel's read errors.
pub fn catalog(world: &mut World) -> Result<KeyCatalog, PanelError> {
    let locale = super::preview::current(world);
    world.get_resource_or_insert_with(LocPanel::default).reload = true;
    with_panel(world, |panel, _| {
        let table = panel
            .table
            .as_ref()
            .ok_or_else(|| err("io_failed", "the localization files were not read"))?;
        Ok(KeyCatalog::from_table(table, locale.as_deref()))
    })
}

/// The catalog the Inspector shows, from the panel's cache; read again only when the panel re-reads its files
/// or the project or preview locale changed. A project whose files cannot be read is not retried until then
/// (`None`).
pub(crate) fn cached_catalog(world: &mut World) -> Option<Arc<KeyCatalog>> {
    let root = crate::mesh_source::project_root(world)?;
    let locale = super::preview::current(world);
    if !world.contains_resource::<LocPanel>() {
        world.insert_resource(LocPanel::default());
    }
    let mut panel = world.resource_mut::<LocPanel>();
    let panel = panel.bypass_change_detection();
    let fresh = !panel.reload && panel.root.as_deref() == Some(root.as_path());
    if fresh {
        if let Some(cached) = &panel.keys
            && cached.root == root
            && cached.locale == locale
        {
            return Some(Arc::clone(&cached.catalog));
        }
        if panel.keys_failed.as_deref() == Some(root.as_path()) {
            return None;
        }
    }
    if let Err(e) = panel.refresh(Some(&root)) {
        tracing::debug!(target: "regia_editor", "localization keys: {}", e.message);
        panel.keys = None;
        panel.keys_failed = Some(root);
        // `refresh` leaves `reload` set on a failed read; the next try waits for a change.
        panel.reload = false;
        return None;
    }
    panel.keys_failed = None;
    let catalog = Arc::new(KeyCatalog::from_table(panel.table.as_ref()?, locale.as_deref()));
    panel.keys = Some(CachedKeys {
        root,
        locale,
        catalog: Arc::clone(&catalog),
    });
    Some(catalog)
}

/// What [`create_key`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyCreated {
    /// The new key.
    pub key: String,
    /// The value a text field takes to show it (`"loc:<key>"`).
    pub value: String,
    /// The source-locale file written.
    pub file: String,
    /// The source locale.
    pub locale: String,
    /// Whether the write created the file.
    pub created: bool,
    /// Whether the edit world's runtime `Localization` took the new message (the viewport shows it).
    pub viewport: bool,
}

/// How [`write_key`] puts its step on the undo stack.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Join {
    /// Its own step.
    Discrete,
    /// Grouped with the step on top (the Inspector field edit that took the key).
    Top,
}

/// Adds the message `key = text` to the source locale (see [`model::plan_new_key`]); `key` defaults to a key
/// made from `text` ([`model::suggest_key`]). Written atomically, one undo step. The edit world's runtime
/// `Localization` takes the message too, so a text showing the key resolves at once.
///
/// # Errors
///
/// [`model::plan_new_key`]'s codes, `loc_panel_no_project`, `loc_panel_io_failed`, `loc_panel_conflict`.
pub fn create_key(world: &mut World, text: &str, key: Option<&str>) -> Result<KeyCreated, PanelError> {
    write_key(world, text, key, Join::Discrete)
}

/// [`create_key`] grouped with the undo step on top (the Inspector's field edit).
pub(crate) fn create_key_joined(world: &mut World, text: &str, key: &str) -> Result<KeyCreated, PanelError> {
    write_key(world, text, Some(key), Join::Top)
}

fn write_key(world: &mut World, text: &str, key: Option<&str>, join: Join) -> Result<KeyCreated, PanelError> {
    let _span = tracing::info_span!(target: "regia_editor", "loc_key_new").entered();
    // Plan from the bytes on disk now, not from the cache.
    world.get_resource_or_insert_with(LocPanel::default).reload = true;
    let planned = with_panel(world, |panel, _| {
        let project = panel
            .project
            .as_ref()
            .ok_or_else(|| err("io_failed", "the localization files were not read"))?;
        let key = match key {
            Some(key) => key.trim().to_owned(),
            None => {
                let table = panel.table.as_ref();
                model::suggest_key(text, |k| {
                    table.is_some_and(|t| t.rows.binary_search_by(|r| r.key.as_str().cmp(k)).is_ok())
                })
            }
        };
        model::plan_new_key(project, &key, text).map(|planned| (key, planned))
    })?;
    let (key, planned) = planned;
    let change = planned.change;
    let created = change.before.is_none();
    let file = change.path.clone();
    let locale = change.locale.clone();
    let root =
        crate::mesh_source::project_root(world).ok_or_else(|| err("no_project", "no project is open"))?;
    let step = super::ops::LocFilesEdit::write(&root, vec![change], format!("new key {key}"));
    {
        let mut panel = world.get_resource_or_insert_with(LocPanel::default);
        panel.reload = true;
        panel.error = step.as_ref().err().cloned();
    }
    let step = step?;
    {
        let mut stack = world.get_resource_or_insert_with(crate::command::UndoStack::new);
        match join {
            Join::Discrete => {
                stack.seal();
                stack.push(Box::new(step));
            }
            Join::Top => stack.join_top(Box::new(step)),
        }
        stack.seal();
    }
    let viewport = add_to_viewport(world, &locale, &key, text);
    Ok(KeyCreated {
        value: field_value(&key),
        key,
        file,
        locale,
        created,
        viewport,
    })
}

/// Adds `key = text` to `locale` in the edit world's runtime `Localization` (when it has one and that locale);
/// whether it did.
fn add_to_viewport(world: &mut World, locale: &str, key: &str, text: &str) -> bool {
    let Some(mut loc) = world.get_resource_mut::<regia_ui::localization::Localization>() else {
        return false;
    };
    let Some(source) = loc.source_text(locale) else {
        return false;
    };
    let mut source = source.to_owned();
    if !source.is_empty() && !source.ends_with('\n') {
        source.push('\n');
    }
    let mut lines = text.lines();
    let first = lines.next().unwrap_or_default();
    source.push_str(&format!("{key} = {first}\n"));
    for line in lines {
        source.push_str(&format!("    {line}\n"));
    }
    match loc.add_locale(locale.to_owned(), source) {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!(target: "regia_editor", "localization: the new key {key} did not load: {e}");
            false
        }
    }
}

/// What a text field resolves to: the value itself for plain text, else the key's text in the catalog's
/// locale (`None` for an unknown key).
#[must_use]
pub fn resolve_field<'a>(catalog: &'a KeyCatalog, value: &'a str) -> Option<&'a str> {
    match key_of(value) {
        Some(key) => catalog.get(key).and_then(KeyEntry::shown),
        None => Some(value),
    }
}

/// The egui data id of the published catalog.
fn catalog_id() -> egui::Id {
    egui::Id::new("regia-loc-key-catalog")
}

/// The egui data id of the new keys the Inspector fields asked for this pass.
fn pending_id() -> egui::Id {
    egui::Id::new("regia-loc-key-pending")
}

/// Publishes the Inspector's catalog ([`cached_catalog`]) for the text fields drawn this pass.
pub(crate) fn publish(ctx: &egui::Context, world: &mut World) {
    let catalog = cached_catalog(world);
    ctx.data_mut(|d| d.insert_temp(catalog_id(), catalog));
}

/// Writes the new keys the text fields asked for this pass ([`field_tools`]), each joined to the field edit
/// that took it. Runs after the Inspector drew, when that edit is on the undo stack.
pub(crate) fn drain(ctx: &egui::Context, world: &mut World) {
    // The catalog is withdrawn too: a text field drawn outside the Inspector's pass gets no key tools, so no
    // new key can join an unrelated undo step.
    let pending: Vec<(String, String)> = ctx.data_mut(|d| {
        d.remove_temp::<Option<Arc<KeyCatalog>>>(catalog_id());
        d.remove_temp(pending_id()).unwrap_or_default()
    });
    let mut done: Vec<String> = Vec::new();
    for (key, text) in pending {
        if done.contains(&key) {
            continue;
        }
        if let Err(e) = create_key_joined(world, &text, &key) {
            tracing::warn!(target: "regia_editor", "new localization key {key}: {}", e.message);
        }
        done.push(key);
    }
}

/// The key tools of an Inspector text field (see the module docs), drawn beside it; `true` when the value
/// changed (a picked key, or a new key from the text). `response` is the field's text box.
pub(crate) fn field_tools(
    ui: &mut egui::Ui,
    value: &mut String,
    response: &egui::Response,
    id: egui::Id,
) -> bool {
    let Some(catalog) = ui
        .ctx()
        .data(|d| d.get_temp::<Option<Arc<KeyCatalog>>>(catalog_id()))
        .flatten()
    else {
        return false;
    };
    let mut picked: Option<String> = None;
    let mut make_key = false;
    let plain = key_of(value).is_none() && !value.trim().is_empty();
    // Right-click, or Shift+F10 while the text box has focus.
    crate::inspector::reflect_ui::field_context_menu(response, |ui| {
        ui.menu_button(
            tr!("ed-loc-panel-key-menu-pick", "Pick a localization key"),
            |ui| {
                if let Some(key) = picker(ui, &catalog, id) {
                    picked = Some(key);
                    ui.close();
                }
            },
        );
        if plain
            && ui
                .button(tr!(
                    "ed-loc-panel-key-menu-new",
                    "Make a localization key from this text"
                ))
                .clicked()
        {
            make_key = true;
            ui.close();
        }
    });
    if let Some(key) = key_of(value) {
        match catalog.get(key).and_then(KeyEntry::shown) {
            Some(text) => {
                let line = tr!(
                    "ed-loc-panel-key-preview",
                    "{ $locale }: { $text }",
                    locale = catalog.locale.as_str(),
                    text = text
                );
                ui.label(egui::RichText::new(line).weak());
            }
            None => {
                let warn = crate::theme::ui_tokens(ui.ctx()).accents.unsaved;
                ui.colored_label(
                    warn,
                    tr!(
                        "ed-loc-panel-key-unknown",
                        "No key { $key } in the project",
                        key = key
                    ),
                );
            }
        }
        let menu = ui.menu_button(tr!("ed-loc-panel-key-pick", "Keys…"), |ui| {
            if let Some(key) = picker(ui, &catalog, id) {
                picked = Some(key);
                ui.close();
            }
        });
        menu.response.on_hover_text(tr!(
            "ed-loc-panel-key-pick-hint",
            "Pick a localization key for this field"
        ));
    }
    if make_key {
        let key = model::suggest_key(value, |k| catalog.get(k).is_some());
        let text = std::mem::take(value);
        *value = field_value(&key);
        ui.ctx().data_mut(|d| {
            d.get_temp_mut_or_default::<Vec<(String, String)>>(pending_id())
                .push((key, text));
        });
        return true;
    }
    match picked {
        Some(key) => {
            *value = field_value(&key);
            true
        }
        None => false,
    }
}

/// The key picker (a menu): a search box and the matching keys (at most [`PICKER_LIMIT`]); the picked key.
fn picker(ui: &mut egui::Ui, catalog: &KeyCatalog, id: egui::Id) -> Option<String> {
    let _span = tracing::debug_span!(target: "regia_editor", "loc_key_picker").entered();
    let query_id = id.with("loc-key-picker-query");
    let mut query: String = ui.ctx().data(|d| d.get_temp(query_id)).unwrap_or_default();
    let mut picked = None;
    let label = ui.label(tr!("ed-loc-panel-key-search", "Search keys"));
    ui.add(crate::controls::floor_text_line(ui, &mut query))
        .labelled_by(label.id);
    let (hits, total) = catalog.search(&query, PICKER_LIMIT);
    if total > hits.len() {
        ui.label(
            egui::RichText::new(tr!(
                "ed-loc-panel-key-more",
                "{ $shown } of { $total } keys; search to narrow",
                shown = hits.len(),
                total = total
            ))
            .weak(),
        );
    } else if total == 0 {
        ui.label(egui::RichText::new(tr!("ed-loc-panel-key-none", "No key matches")).weak());
    }
    let row_height = ui.spacing().interact_size.y;
    egui::ScrollArea::vertical()
        .id_salt(id.with("loc-key-picker-rows"))
        .max_height(row_height * 10.0)
        .show_rows(ui, row_height, hits.len(), |ui, rows| {
            for entry in &hits[rows] {
                let text = tr!(
                    "ed-loc-panel-key-row",
                    "{ $key } — { $text }",
                    key = entry.key.as_str(),
                    text = entry.shown().unwrap_or_default()
                );
                if ui.selectable_label(false, text).clicked() {
                    picked = Some(entry.key.clone());
                }
            }
        });
    ui.ctx().data_mut(|d| d.insert_temp(query_id, query));
    picked
}
