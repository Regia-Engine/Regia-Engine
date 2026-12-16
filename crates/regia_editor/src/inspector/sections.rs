// SPDX-License-Identifier: MPL-2.0
//! Which Inspector sections are open, per user (ADR-12781).
//!
//! A section is a component header (keyed by the component's type path) or a `@Category` sub-header
//! inside one (keyed `<type path>#<category>`). The state is per component kind, not per entity, and
//! it is kept across sessions in `inspector_sections.ron` in the user config directory. It is view
//! state: never on the undo stack, never part of a document.
//!
//! Without a stored state a component is closed (the Transform open) and a category is open.
//! **Expand all**, **Collapse all** and **Open modified** set every section of the inspected entity
//! at once; **Open modified** opens exactly the components and categories holding a field that
//! differs from its default (or from its prefab's value).
//!
//! A missing file starts empty. A malformed file, or one written by a newer editor, is never
//! overwritten: section changes still apply for the session but are not saved.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use regia_ecs::attrs::EditorAttrs;
use regia_ecs::ecs::entity::Entity;
use regia_ecs::prelude::*;
use regia_ecs::reflect::{AppTypeRegistry, PartialReflect, ReflectComponent, ReflectRef, TypeInfo};
use serde::{Deserialize, Serialize};

use crate::editor_prefs::EditorConfigPaths;

/// The section state file in the user config directory.
pub const SECTIONS_FILE: &str = "inspector_sections.ron";

/// The current `inspector_sections.ron` version (a missing field reads as 1).
pub const INSPECTOR_SECTIONS_VERSION: u32 = 1;

/// The component whose header is open without a stored state.
pub const OPEN_BY_DEFAULT: &str = "regia_scene::transform::Transform";

/// How deep the category walk goes into nested structs.
const MAX_DEPTH: usize = 8;

/// `inspector_sections.ron` on disk.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SectionsFile {
    /// [`INSPECTOR_SECTIONS_VERSION`].
    #[serde(default = "current_version")]
    pub format_version: u32,
    /// Open (`true`) or closed per section key (see the module docs).
    #[serde(default)]
    pub open: BTreeMap<String, bool>,
}

fn current_version() -> u32 {
    INSPECTOR_SECTIONS_VERSION
}

/// Parses `inspector_sections.ron`.
///
/// # Errors
/// A RON error, or a file written by a newer editor (`format_version` above
/// [`INSPECTOR_SECTIONS_VERSION`]).
pub fn parse_sections(text: &str) -> Result<SectionsFile, String> {
    /// The version alone, read leniently first, so a newer file with new fields is reported as
    /// newer rather than malformed.
    #[derive(Deserialize)]
    struct Version {
        #[serde(default = "current_version")]
        format_version: u32,
    }
    if let Ok(Version { format_version }) = ron::from_str::<Version>(text)
        && format_version > INSPECTOR_SECTIONS_VERSION
    {
        return Err(format!(
            "written by a newer editor (format_version {format_version}, this editor reads up to {INSPECTOR_SECTIONS_VERSION})"
        ));
    }
    ron::from_str(text).map_err(|e| e.to_string())
}

/// `inspector_sections.ron`'s text for `open`.
#[must_use]
pub fn sections_text(open: &BTreeMap<String, bool>) -> String {
    let file = SectionsFile {
        format_version: INSPECTOR_SECTIONS_VERSION,
        open: open.clone(),
    };
    ron::ser::to_string_pretty(&file, regia_core::ron_pretty()).unwrap_or_default()
}

/// The key of category `category` inside component `type_path`.
#[must_use]
pub fn category_key(type_path: &str, category: &str) -> String {
    format!("{type_path}#{category}")
}

/// The user's open and closed Inspector sections.
#[derive(Resource, Debug, Clone, Default, PartialEq, Eq)]
pub struct InspectorSections {
    /// Open (`true`) or closed per section key; a missing key takes the default.
    pub open: BTreeMap<String, bool>,
    /// Whether the file was read (or there is none to read) this session.
    pub loaded: bool,
    /// Why the file could not be read this session; while set, nothing is saved.
    pub unreadable: Option<String>,
    /// Files written this session.
    pub saves: u64,
    /// The egui frame of the last header clicks and the keys they toggled ([`apply_toggles`]).
    toggled: Option<(u64, Vec<String>)>,
}

impl InspectorSections {
    /// Whether component `type_path`'s header is open.
    #[must_use]
    pub fn component_open(&self, type_path: &str) -> bool {
        self.open
            .get(type_path)
            .copied()
            .unwrap_or(type_path == OPEN_BY_DEFAULT)
    }

    /// Whether category `category` of component `type_path` is open.
    #[must_use]
    pub fn category_open(&self, type_path: &str, category: &str) -> bool {
        self.open
            .get(&category_key(type_path, category))
            .copied()
            .unwrap_or(true)
    }

    /// The stored state of every category of `type_path` (`category -> open`).
    #[must_use]
    pub fn categories_of(&self, type_path: &str) -> BTreeMap<String, bool> {
        let prefix = format!("{type_path}#");
        self.open
            .range(prefix.clone()..)
            .take_while(|(key, _)| key.starts_with(&prefix))
            .map(|(key, open)| (key[prefix.len()..].to_owned(), *open))
            .collect()
    }

    /// Sets section `key`; returns whether the stored state changed.
    pub fn set(&mut self, key: &str, open: bool) -> bool {
        self.open.insert(key.to_owned(), open) != Some(open)
    }
}

/// The file path, when the editor reads user files.
fn sections_path(world: &World) -> Option<std::path::PathBuf> {
    world
        .get_resource::<EditorConfigPaths>()
        .and_then(|paths| paths.dir.as_ref().map(|dir| dir.join(SECTIONS_FILE)))
}

/// Reads the file once per session.
pub fn ensure_loaded(world: &mut World) {
    if world
        .get_resource::<InspectorSections>()
        .is_some_and(|sections| sections.loaded)
    {
        return;
    }
    let mut sections = InspectorSections {
        loaded: true,
        ..Default::default()
    };
    if let Some(path) = sections_path(world) {
        match std::fs::read_to_string(&path) {
            Ok(text) => match parse_sections(&text) {
                Ok(file) => sections.open = file.open,
                Err(err) => {
                    tracing::warn!(target: "regia_editor", "{}: {err}; left untouched", path.display());
                    sections.unreadable = Some(err);
                }
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                tracing::warn!(target: "regia_editor", "{}: {err}; left untouched", path.display());
                sections.unreadable = Some(err.to_string());
            }
        }
    }
    world.insert_resource(sections);
}

fn write_file(path: &Path, open: &BTreeMap<String, bool>) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    crate::atomic_write::write_atomic(path, sections_text(open).as_bytes())
}

/// Writes the file when it was readable and the editor has a config directory; returns whether it
/// was written. A write error is logged and the state stays for the session.
pub fn save(world: &mut World) -> bool {
    ensure_loaded(world);
    if world.resource::<InspectorSections>().unreadable.is_some() {
        return false;
    }
    let Some(path) = sections_path(world) else {
        return false;
    };
    let open = world.resource::<InspectorSections>().open.clone();
    match write_file(&path, &open) {
        Ok(()) => {
            world.resource_mut::<InspectorSections>().saves += 1;
            true
        }
        Err(err) => {
            tracing::warn!(target: "regia_editor", "{}: {err}", path.display());
            false
        }
    }
}

/// Sets section `key` and saves when it changed; returns whether it changed.
pub fn set_open(world: &mut World, key: &str, open: bool) -> bool {
    ensure_loaded(world);
    let changed = world.resource_mut::<InspectorSections>().set(key, open);
    if changed {
        save(world);
    }
    changed
}

/// Applies the header-click and category toggles a draw of egui frame `frame` recorded (`(key,
/// open)` pairs). Each key toggles once per frame: egui's second UI pass sees the same click with
/// the already flipped state and would flip it back. Returns whether a section changed.
pub fn apply_toggles(world: &mut World, toggles: &[(String, bool)], frame: u64) -> bool {
    if toggles.is_empty() {
        return false;
    }
    ensure_loaded(world);
    let mut changed = false;
    {
        let mut sections = world.resource_mut::<InspectorSections>();
        let mut done = match sections.toggled.take() {
            Some((last, keys)) if last == frame => keys,
            _ => Vec::new(),
        };
        for (key, open) in toggles {
            if done.contains(key) {
                continue;
            }
            done.push(key.clone());
            changed |= sections.set(key, *open);
        }
        sections.toggled = Some((frame, done));
    }
    if changed {
        save(world);
    }
    changed
}

/// Applies [`apply_toggles`] for a draw in `ui`; a change discards the pass so the next pass of the
/// same frame draws the sections in their new state (as a clicked header opens at once). Without
/// a pass left in the frame, the next frame draws them.
pub fn apply_ui_toggles(ui: &egui::Ui, world: &mut World, toggles: &[(String, bool)]) {
    if apply_toggles(world, toggles, ui.ctx().cumulative_frame_nr()) {
        ui.ctx()
            .request_discard("an Inspector section was opened or closed");
        ui.ctx().request_repaint();
    }
}

/// One section of an entity's Inspector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Section {
    /// The component's type path.
    pub type_path: String,
    /// The `@Category` inside it, or `None` for the component header.
    pub category: Option<String>,
    /// Whether a field in it differs from its default (or prefab value).
    pub modified: bool,
}

impl Section {
    /// The section's key in [`InspectorSections::open`].
    #[must_use]
    pub fn key(&self) -> String {
        match &self.category {
            Some(category) => category_key(&self.type_path, category),
            None => self.type_path.clone(),
        }
    }
}

/// The `(category, field path)` pairs of every categorized struct field of `value`.
fn categorized_fields(value: &dyn PartialReflect, path: &str, depth: usize, out: &mut Vec<(String, String)>) {
    if depth >= MAX_DEPTH {
        return;
    }
    let ReflectRef::Struct(value) = value.reflect_ref() else {
        return;
    };
    let info = match value.get_represented_type_info() {
        Some(TypeInfo::Struct(info)) => Some(info),
        _ => None,
    };
    for index in 0..value.field_len() {
        let (Some(name), Some(field)) = (value.name_at(index), value.field_at(index)) else {
            continue;
        };
        let attrs = info
            .and_then(|info| info.field(name))
            .map(|field| EditorAttrs::from_custom(field.custom_attributes()))
            .unwrap_or_default();
        let child = if path.is_empty() {
            name.to_owned()
        } else {
            format!("{path}.{name}")
        };
        if let Some(category) = attrs.category {
            out.push((category.to_owned(), child.clone()));
        }
        categorized_fields(field, &child, depth + 1, out);
    }
}

/// Every section the Inspector draws for `entity` (structural components excluded), with whether
/// each holds a modified field.
#[must_use]
#[tracing::instrument(target = "regia_editor", skip_all, name = "inspector_sections")]
pub fn entity_sections(world: &World, entity: Entity) -> Vec<Section> {
    let Some(registry) = world.get_resource::<AppTypeRegistry>().cloned() else {
        return Vec::new();
    };
    let registry = registry.read();
    let components = super::component_names(world, &registry, entity);
    let Ok(entity_ref) = world.get_entity(entity) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (_, full) in components {
        if super::is_structural(&full) {
            continue;
        }
        let reflect = registry
            .get_with_type_path(&full)
            .and_then(|registration| registration.data::<ReflectComponent>())
            .cloned();
        let Some(value) = reflect.as_ref().and_then(|reflect| reflect.reflect(entity_ref)) else {
            out.push(Section {
                type_path: full,
                category: None,
                modified: false,
            });
            continue;
        };
        let value = value.as_partial_reflect();
        let modified = super::defaults::baseline(world, entity, &full).map_or_else(
            || super::defaults::all_leaf_paths(value),
            |(_, base)| super::defaults::modified_paths(value, base.as_ref()),
        );
        let modified = super::search::PathSet::new(modified);
        let mut fields = Vec::new();
        categorized_fields(value, "", 0, &mut fields);
        let mut categories: BTreeMap<String, bool> = BTreeMap::new();
        for (category, path) in fields {
            *categories.entry(category).or_default() |= modified.allows(&path);
        }
        out.push(Section {
            type_path: full.clone(),
            category: None,
            modified: !modified.is_empty(),
        });
        out.extend(categories.into_iter().map(|(category, modified)| Section {
            type_path: full.clone(),
            category: Some(category),
            modified,
        }));
    }
    out
}

/// What [`set_all`] does to each section.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SectionsMode {
    /// Open every section.
    Expand,
    /// Close every section.
    Collapse,
    /// Open exactly the sections holding a modified field.
    Modified,
}

impl SectionsMode {
    /// The mode named `name` (`expand`, `collapse`, `modified`).
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "expand" => Some(Self::Expand),
            "collapse" => Some(Self::Collapse),
            "modified" => Some(Self::Modified),
            _ => None,
        }
    }

    /// The mode's name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Expand => "expand",
            Self::Collapse => "collapse",
            Self::Modified => "modified",
        }
    }
}

/// Sets every section of `entity` per `mode` and saves once. Returns how many sections changed.
pub fn set_all(world: &mut World, entity: Entity, mode: SectionsMode) -> usize {
    ensure_loaded(world);
    let sections = entity_sections(world, entity);
    let mut changed = 0;
    {
        let mut state = world.resource_mut::<InspectorSections>();
        for section in &sections {
            let open = match mode {
                SectionsMode::Expand => true,
                SectionsMode::Collapse => false,
                SectionsMode::Modified => section.modified,
            };
            if state.set(&section.key(), open) {
                changed += 1;
            }
        }
    }
    if changed > 0 {
        save(world);
    }
    changed
}

/// The sections of `entity` with whether each is open now: `(section, open)`.
#[must_use]
pub fn report(world: &World, entity: Entity) -> Vec<(Section, bool)> {
    let fallback = InspectorSections::default();
    let state = world.get_resource::<InspectorSections>().unwrap_or(&fallback);
    entity_sections(world, entity)
        .into_iter()
        .map(|section| {
            let open = match &section.category {
                Some(category) => state.category_open(&section.type_path, category),
                None => state.component_open(&section.type_path),
            };
            (section, open)
        })
        .collect()
}

/// The entity the Inspector shows: its lock, else the selection's primary entity.
#[must_use]
pub fn inspected_entity(world: &mut World) -> Option<Entity> {
    super::pinned::locked_entity(world).or_else(|| {
        world
            .get_resource_or_insert_with(crate::selection::Selection::default)
            .primary()
    })
}

/// Opens component `type_path` and its `categories` (the sections leading to one field).
pub fn open_to_field(world: &mut World, type_path: &str, categories: &[String]) {
    ensure_loaded(world);
    let mut keys: BTreeSet<String> = BTreeSet::new();
    keys.insert(type_path.to_owned());
    keys.extend(categories.iter().map(|c| category_key(type_path, c)));
    let mut changed = false;
    {
        let mut state = world.resource_mut::<InspectorSections>();
        for key in &keys {
            changed |= state.set(key, true);
        }
    }
    if changed {
        save(world);
    }
}

/// The categories on the way to field `path` of a component value (outermost first).
#[must_use]
pub fn categories_to(value: &dyn PartialReflect, path: &str) -> Vec<String> {
    let mut fields = Vec::new();
    categorized_fields(value, "", 0, &mut fields);
    fields
        .into_iter()
        .filter(|(_, field)| on_path(path, field))
        .map(|(category, _)| category)
        .collect()
}

/// Whether reflect path `path` is `field` or lies inside it (`shadow.bias` inside `shadow`).
fn on_path(path: &str, field: &str) -> bool {
    path == field
        || (path.len() > field.len()
            && path.starts_with(field)
            && matches!(path.as_bytes().get(field.len()), Some(b'.' | b'[')))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sections_round_trip_and_a_newer_file_is_refused() {
        let mut state = InspectorSections::default();
        assert!(state.component_open(OPEN_BY_DEFAULT));
        assert!(!state.component_open("a::Lamp"));
        assert!(state.category_open("a::Lamp", "Shadows"));
        assert!(state.set("a::Lamp", true));
        assert!(
            !state.set("a::Lamp", true),
            "setting the same state changes nothing"
        );
        assert!(state.set(&category_key("a::Lamp", "Shadows"), false));
        assert!(!state.category_open("a::Lamp", "Shadows"));
        assert_eq!(
            state.categories_of("a::Lamp"),
            BTreeMap::from([("Shadows".to_owned(), false)])
        );
        let back = parse_sections(&sections_text(&state.open)).expect("parse");
        assert_eq!(back.format_version, INSPECTOR_SECTIONS_VERSION);
        assert_eq!(back.open, state.open);
        assert!(
            parse_sections("(open: {})").is_ok(),
            "a missing version reads as 1"
        );
        let newer = parse_sections("(format_version: 2, open: {}, widths: {})").expect_err("newer");
        assert!(newer.contains("newer editor"), "{newer}");
    }

    #[test]
    fn an_unreadable_sections_file_is_never_overwritten() {
        let dir = regia_test_utils::unique_temp_dir("inspector-sections-unreadable");
        let file = dir.join(SECTIONS_FILE);
        std::fs::write(&file, "(format_version: 9, open: {})").expect("write");
        let mut world = World::new();
        world.insert_resource(EditorConfigPaths {
            dir: Some(dir.clone()),
        });
        assert!(
            set_open(&mut world, "a::Lamp", true),
            "the change applies for the session"
        );
        assert!(world.resource::<InspectorSections>().component_open("a::Lamp"));
        assert_eq!(world.resource::<InspectorSections>().saves, 0);
        assert_eq!(
            std::fs::read_to_string(&file).expect("read"),
            "(format_version: 9, open: {})"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_header_click_toggles_once_per_egui_frame() {
        let mut world = World::new();
        world.insert_resource(EditorConfigPaths { dir: None });
        let open = |world: &World| world.resource::<InspectorSections>().component_open("a::Lamp");
        assert!(apply_toggles(&mut world, &[("a::Lamp".to_owned(), true)], 7));
        assert!(open(&world));
        // The second UI pass of frame 7 reads the flipped state and asks to close it again.
        assert!(!apply_toggles(&mut world, &[("a::Lamp".to_owned(), false)], 7));
        assert!(open(&world), "a second pass of the same frame changes nothing");
        let other = category_key("a::Lamp", "Shadows");
        assert!(apply_toggles(&mut world, &[(other.clone(), false)], 7));
        assert!(
            !world
                .resource::<InspectorSections>()
                .category_open("a::Lamp", "Shadows"),
            "another section in the same frame still toggles"
        );
        assert!(apply_toggles(&mut world, &[("a::Lamp".to_owned(), false)], 8));
        assert!(!open(&world), "the next frame's click applies");
    }

    #[test]
    fn categories_to_a_field_follow_its_path() {
        assert!(on_path("shadow.bias", "shadow"));
        assert!(on_path("shadow", "shadow"));
        assert!(on_path("lights[2]", "lights"));
        assert!(!on_path("shadows", "shadow"));
        assert!(!on_path("range", "shadow"));
    }
}
