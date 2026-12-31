// SPDX-License-Identifier: MPL-2.0
//! The Content Browser's own filter chips (`book/agents/content-chips.md`, ADR-12785): a search
//! saved under a name and a theme color. The chips sit in a row under the built-in chips; a
//! click turns a chip on or off, and a Ctrl (Cmd on macOS) click shows only that chip (every other
//! chip, built-in or own, goes off). An on chip adds its query's words to the search, like a
//! built-in chip adds `type:` or `is:` words.
//!
//! The chips are a per-user preference ([`CHIPS_PREF`], a JSON list in the preferences file), not
//! a project file; which chips are on is view state ([`crate::content_index::ContentFilter`]).

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::content_favorites::FOLDER_COLORS;
use crate::content_index::ContentFilter;
use crate::editor_prefs::{EditorPreferences, PrefValue};
use crate::viewport_agent::Handler;

/// The preference that holds the chips (a JSON list of `{ name, query, color }`).
pub const CHIPS_PREF: &str = "content.filter_chips";

/// The most chips a user keeps.
pub const MAX_CHIPS: usize = 20;

/// The longest chip name, in characters.
pub const MAX_NAME_CHARS: usize = 48;

/// The longest chip query, in characters.
pub const MAX_QUERY_CHARS: usize = 120;

/// One saved filter chip.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilterChip {
    /// The chip's text (unique among the chips).
    pub name: String,
    /// The search words the chip adds (`type:mesh tag:biome=desert rock`).
    pub query: String,
    /// A theme color token ([`FOLDER_COLORS`]).
    pub color: String,
}

/// Why a chip edit failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChipError {
    /// `chip_*` protocol code (listed on `book/agents/content-chips.md`).
    pub code: &'static str,
    /// What went wrong.
    pub message: String,
}

fn chip_error(code: &'static str, message: impl Into<String>) -> ChipError {
    ChipError {
        code,
        message: message.into(),
    }
}

/// The saved chips, in the order they were saved. A preference that does not parse reads as no
/// chips (it is replaced by the next save).
#[must_use]
pub fn chips(world: &World) -> Vec<FilterChip> {
    let text = world
        .get_resource::<EditorPreferences>()
        .map(|prefs| prefs.text(CHIPS_PREF))
        .unwrap_or_default();
    parse_chips(&text)
}

fn parse_chips(text: &str) -> Vec<FilterChip> {
    if text.trim().is_empty() {
        return Vec::new();
    }
    match serde_json::from_str::<Vec<FilterChip>>(text) {
        Ok(mut list) => {
            list.retain(|chip| check_chip(chip).is_ok());
            list.truncate(MAX_CHIPS);
            list
        }
        Err(e) => {
            tracing::warn!(target: "regia_editor", "{CHIPS_PREF} does not parse: {e}");
            Vec::new()
        }
    }
}

fn check_chip(chip: &FilterChip) -> Result<(), ChipError> {
    let name = chip.name.trim();
    if name.is_empty() || name.chars().count() > MAX_NAME_CHARS || name.chars().any(char::is_control) {
        return Err(chip_error(
            "chip_bad_name",
            format!("a chip name is 1 to {MAX_NAME_CHARS} characters, without control characters"),
        ));
    }
    let query = chip.query.trim();
    if query.is_empty() || query.chars().count() > MAX_QUERY_CHARS || query.chars().any(char::is_control) {
        return Err(chip_error(
            "chip_bad_query",
            format!("a chip query is 1 to {MAX_QUERY_CHARS} characters, without control characters"),
        ));
    }
    if !FOLDER_COLORS.contains(&chip.color.as_str()) {
        return Err(chip_error(
            "chip_bad_color",
            format!("the color token must be one of {}", FOLDER_COLORS.join(", ")),
        ));
    }
    Ok(())
}

fn write_chips(world: &mut World, list: &[FilterChip]) -> Result<(), ChipError> {
    let text = serde_json::to_string(list).map_err(|e| chip_error("chip_write_failed", e.to_string()))?;
    world
        .get_resource_or_insert_with(EditorPreferences::default)
        .set(CHIPS_PREF, &PrefValue::Text(text))
        .map(|_| ())
        .map_err(|e| chip_error("chip_write_failed", e.to_string()))
}

/// Saves a chip (a chip with the same name is replaced in place; a new one goes last). An on
/// chip of that name follows the new query.
///
/// # Errors
///
/// `chip_bad_name`, `chip_bad_query`, `chip_bad_color`, `chip_too_many` (over [`MAX_CHIPS`]) or
/// `chip_write_failed` (the preference is too long).
pub fn save_chip(world: &mut World, chip: FilterChip) -> Result<(), ChipError> {
    let chip = FilterChip {
        name: chip.name.trim().to_string(),
        query: chip.query.trim().to_string(),
        color: chip.color,
    };
    check_chip(&chip)?;
    let mut list = chips(world);
    match list.iter().position(|c| c.name == chip.name) {
        Some(at) => list[at] = chip.clone(),
        None if list.len() >= MAX_CHIPS => {
            return Err(chip_error(
                "chip_too_many",
                format!("at most {MAX_CHIPS} chips: delete one first"),
            ));
        }
        None => list.push(chip.clone()),
    }
    write_chips(world, &list)?;
    if let Some(mut filter) = world.get_resource_mut::<ContentFilter>()
        && let Some(on) = filter.custom.iter_mut().find(|c| c.name == chip.name)
    {
        *on = chip;
    }
    Ok(())
}

/// Deletes the chip called `name` (and turns it off). Returns whether it existed.
///
/// # Errors
///
/// `chip_write_failed`.
pub fn delete_chip(world: &mut World, name: &str) -> Result<bool, ChipError> {
    let mut list = chips(world);
    let before = list.len();
    list.retain(|c| c.name != name);
    if list.len() == before {
        return Ok(false);
    }
    write_chips(world, &list)?;
    if let Some(mut filter) = world.get_resource_mut::<ContentFilter>() {
        filter.custom.retain(|c| c.name != name);
    }
    Ok(true)
}

/// Turns the chip called `name` on or off. Returns whether it is on now (`None`: no such chip).
pub fn toggle_chip(world: &mut World, name: &str) -> Option<bool> {
    let chip = chips(world).into_iter().find(|c| c.name == name)?;
    let mut filter = world.get_resource_or_insert_with(ContentFilter::default);
    Some(filter.toggle_custom(chip))
}

/// Shows only the chip called `name`: every other chip (built-in or own) goes off. Returns
/// whether the chip exists.
pub fn solo_chip(world: &mut World, name: &str) -> bool {
    let Some(chip) = chips(world).into_iter().find(|c| c.name == name) else {
        return false;
    };
    world
        .get_resource_or_insert_with(ContentFilter::default)
        .solo_custom(chip);
    true
}

/// The Save-as-chip form's state (view state).
#[derive(Resource, Debug, Clone, Default, PartialEq, Eq)]
pub struct ChipForm {
    /// The name being typed.
    pub name: String,
    /// The picked color token.
    pub color: String,
    /// The last save's refusal, shown under the form.
    pub error: Option<String>,
}

/// The **Save search as chip** item of the Filter menu: a name, a color and Save. The chip takes
/// the search as it stands (the typed words plus the on chips' words).
pub fn save_form(ui: &mut egui::Ui, world: &mut World, typed: &str) {
    let query = world
        .get_resource::<ContentFilter>()
        .map_or_else(|| typed.trim().to_string(), |f| f.search_text(typed));
    let mut form = world.remove_resource::<ChipForm>().unwrap_or_default();
    if form.color.is_empty() {
        form.color = FOLDER_COLORS[0].to_string();
    }
    ui.strong(tr!("ed-content-chips-save-title", "Save search as chip"));
    if query.is_empty() {
        ui.weak(tr!(
            "ed-content-chips-save-empty",
            "Type a search or turn on a chip first"
        ));
    } else {
        ui.weak(tr!(
            "ed-content-chips-save-query",
            "Query: { $query }",
            query = query.as_str()
        ));
        let name = ui.add(
            crate::controls::floor_singleline(ui, &mut form.name)
                .hint_text(tr!("ed-content-chips-name-hint", "Chip name"))
                .char_limit(MAX_NAME_CHARS),
        );
        crate::a11y_audit::name(
            name,
            egui::WidgetType::TextEdit,
            &tr!("ed-content-chips-name", "Chip name"),
        );
        ui.horizontal_wrapped(|ui| {
            let tokens = crate::theme::tokens(world).clone();
            for token in FOLDER_COLORS {
                let color = crate::content_favorites::folder_color(&tokens, token)
                    .unwrap_or(ui.visuals().text_color());
                let text = egui::RichText::new(token).color(color);
                if ui.radio(form.color == token, text).clicked() {
                    form.color = token.to_string();
                }
            }
        });
        if ui.button(tr!("ed-content-chips-save", "Save chip")).clicked() {
            let chip = FilterChip {
                name: form.name.clone(),
                query: query.clone(),
                color: form.color.clone(),
            };
            match save_chip(world, chip) {
                Ok(()) => {
                    form.name.clear();
                    form.error = None;
                }
                Err(e) => form.error = Some(e.message),
            }
        }
        if let Some(error) = &form.error {
            ui.colored_label(crate::theme::tokens(world).error, error.as_str());
        }
    }
    world.insert_resource(form);
}

/// The Filter menu's list of own chips: a check box per chip and an **Only** button that shows
/// only that chip (the keyboard route to a Ctrl click), and a delete button.
pub fn menu_items(ui: &mut egui::Ui, world: &mut World) {
    let list = chips(world);
    if list.is_empty() {
        return;
    }
    ui.strong(tr!("ed-content-chips-title", "My chips"));
    let on: Vec<String> = world
        .get_resource::<ContentFilter>()
        .map(|f| f.custom.iter().map(|c| c.name.clone()).collect())
        .unwrap_or_default();
    for chip in list {
        ui.horizontal(|ui| {
            let mut checked = on.contains(&chip.name);
            if ui
                .checkbox(&mut checked, chip.name.as_str())
                .on_hover_text(chip.query.as_str())
                .changed()
            {
                toggle_chip(world, &chip.name);
            }
            let only = ui.add(crate::controls::floor_button(
                ui,
                tr!("ed-content-chips-only", "Only"),
            ));
            let only = crate::a11y_audit::name(
                only,
                egui::WidgetType::Button,
                &tr!(
                    "ed-content-chips-only-name",
                    "Show only { $name }",
                    name = chip.name.as_str()
                ),
            );
            if only.clicked() {
                solo_chip(world, &chip.name);
            }
            let delete = ui.add(crate::controls::floor_button(ui, "\u{1f5d1}"));
            let delete = crate::a11y_audit::name(
                delete,
                egui::WidgetType::Button,
                &tr!(
                    "ed-content-chips-delete",
                    "Delete the chip { $name }",
                    name = chip.name.as_str()
                ),
            );
            if delete.clicked()
                && let Err(e) = delete_chip(world, &chip.name)
            {
                tracing::warn!(target: "regia_editor", "delete chip {}: {}", chip.name, e.message);
            }
        });
    }
}

/// The row of own chips under the built-in chips: each chip in its color, drawn selected while
/// on. A click turns it on or off; a Ctrl (Cmd) click shows only it.
pub fn chip_row(ui: &mut egui::Ui, world: &mut World) {
    let list = chips(world);
    if list.is_empty() {
        return;
    }
    let _span = tracing::info_span!(target: "regia_editor", "content_chip_row").entered();
    let on: Vec<String> = world
        .get_resource::<ContentFilter>()
        .map(|f| f.custom.iter().map(|c| c.name.clone()).collect())
        .unwrap_or_default();
    let tokens = crate::theme::tokens(world).clone();
    let mut clicked: Option<(String, bool)> = None;
    ui.horizontal_wrapped(|ui| {
        ui.weak(tr!("ed-content-chips-row", "My chips:"));
        for chip in &list {
            let color = crate::content_favorites::folder_color(&tokens, &chip.color).unwrap_or(tokens.muted);
            let selected = on.contains(&chip.name);
            let text = egui::RichText::new(format!("\u{25cf} {}", chip.name)).color(color);
            let response = ui
                .add(egui::Button::selectable(selected, text).small())
                .on_hover_text(tr!(
                    "ed-content-chips-hover",
                    "{ $query } · click: on/off · Ctrl+click: only this",
                    query = chip.query.as_str()
                ));
            let response = crate::a11y_audit::name(
                response,
                egui::WidgetType::Button,
                &tr!(
                    "ed-content-chips-toggle-name",
                    "Filter chip { $name }",
                    name = chip.name.as_str()
                ),
            );
            if response.clicked() {
                let solo = ui.input(|i| i.modifiers.command);
                clicked = Some((chip.name.clone(), solo));
            }
        }
    });
    match clicked {
        Some((name, true)) => {
            solo_chip(world, &name);
        }
        Some((name, false)) => {
            toggle_chip(world, &name);
        }
        None => {}
    }
}

fn rpc(e: &ChipError) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        e.code,
        e.message.clone(),
        "see book/agents/content-chips.md",
    )
}

fn string_param<'a>(params: &'a Value, key: &str) -> Result<Option<&'a str>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(RpcError::invalid_params(format!("`{key}` must be a string"))),
    }
}

fn need_name(params: &Value) -> Result<&str, RpcError> {
    string_param(params, "name")?.ok_or_else(|| RpcError::invalid_params("`name` is required"))
}

fn not_found(name: &str) -> RpcError {
    RpcError::new(
        regia_agent::protocol::NOT_FOUND,
        "chip_not_found",
        format!("no chip called {name:?}"),
        "see editor.content_chips { action: \"list\" }",
    )
}

/// `editor.content_chips { action, name?, query?, color? }`.
fn content_chips_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let action = string_param(params, "action")?.unwrap_or("list");
    match action {
        "list" => {}
        "save" => {
            let chip = FilterChip {
                name: need_name(params)?.to_string(),
                query: string_param(params, "query")?
                    .ok_or_else(|| RpcError::invalid_params("`query` is required"))?
                    .to_string(),
                color: string_param(params, "color")?
                    .unwrap_or(FOLDER_COLORS[0])
                    .to_string(),
            };
            save_chip(world, chip).map_err(|e| rpc(&e))?;
        }
        "delete" => {
            let name = need_name(params)?;
            if !delete_chip(world, name).map_err(|e| rpc(&e))? {
                return Err(not_found(name));
            }
        }
        "toggle" => {
            let name = need_name(params)?;
            toggle_chip(world, name).ok_or_else(|| not_found(name))?;
        }
        "solo" => {
            let name = need_name(params)?;
            if !solo_chip(world, name) {
                return Err(not_found(name));
            }
        }
        other => {
            return Err(RpcError::invalid_params(format!(
                "unknown action {other:?}: list, save, delete, toggle or solo"
            )));
        }
    }
    let filter = world.get_resource::<ContentFilter>().cloned().unwrap_or_default();
    Ok(json!({
        "chips": chips(world).iter().map(|c| json!({
            "name": c.name,
            "query": c.query,
            "color": c.color,
            "on": filter.custom.iter().any(|on| on.name == c.name),
        })).collect::<Vec<_>>(),
        "words": filter.words(),
        "max": MAX_CHIPS,
    }))
}

/// The agent methods of this module (`book/agents/content-chips.md`).
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.content_chips",
            tool: "content_chips",
            description: "The Content Browser's own filter chips: a saved search with a name and a theme color \
                (signal, warn, error, strong, muted), kept per user in the preferences. `action`: list (the \
                default), save (name, query, color; the same name replaces), delete, toggle (on/off, like a \
                click) or solo (only this chip on, like a Ctrl click).",
            params: &[
                ParamSchema {
                    name: "action",
                    kind: "string",
                    required: false,
                    description: "list | save | delete | toggle | solo.",
                },
                ParamSchema {
                    name: "name",
                    kind: "string",
                    required: false,
                    description: "The chip (save, delete, toggle, solo).",
                },
                ParamSchema {
                    name: "query",
                    kind: "string",
                    required: false,
                    description: "The search words the chip adds (save).",
                },
                ParamSchema {
                    name: "color",
                    kind: "string",
                    required: false,
                    description: "A theme color token (save; default signal).",
                },
            ],
            result: "{ chips: [{ name, query, color, on }], words, max }",
            mutating: true,
            permission: Permission::Assets,
        },
        content_chips_method as Handler,
    )]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chip(name: &str, query: &str) -> FilterChip {
        FilterChip {
            name: name.into(),
            query: query.into(),
            color: "warn".into(),
        }
    }

    #[test]
    fn chips_round_trip_through_the_preference() {
        let mut world = World::new();
        save_chip(&mut world, chip("Rocks", "type:mesh rock")).expect("save");
        save_chip(&mut world, chip("Big", "size:>1mb")).expect("save");
        save_chip(&mut world, chip("Rocks", "type:mesh stone")).expect("replace");
        let list = chips(&world);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].query, "type:mesh stone");
        let text = world.resource::<EditorPreferences>().text(CHIPS_PREF);
        assert_eq!(parse_chips(&text), list);
        assert_eq!(
            save_chip(
                &mut world,
                FilterChip {
                    color: "pink".into(),
                    ..chip("X", "a")
                }
            )
            .map_err(|e| e.code),
            Err("chip_bad_color")
        );
        assert_eq!(
            save_chip(&mut world, chip(" ", "a")).map_err(|e| e.code),
            Err("chip_bad_name")
        );
        assert!(delete_chip(&mut world, "Big").expect("delete"));
        assert!(!delete_chip(&mut world, "Big").expect("delete"));
    }

    #[test]
    fn toggle_and_solo_drive_the_filter_words() {
        let mut world = World::new();
        save_chip(&mut world, chip("Rocks", "rock")).expect("save");
        save_chip(&mut world, chip("Big", "size:>1mb")).expect("save");
        let mut filter = ContentFilter::default();
        filter.toggle_kind("texture");
        world.insert_resource(filter);
        assert_eq!(toggle_chip(&mut world, "Rocks"), Some(true));
        assert_eq!(toggle_chip(&mut world, "Big"), Some(true));
        assert_eq!(
            world.resource::<ContentFilter>().words(),
            "type:texture rock size:>1mb"
        );
        assert_eq!(toggle_chip(&mut world, "Big"), Some(false));
        assert!(solo_chip(&mut world, "Big"));
        let filter = world.resource::<ContentFilter>();
        assert_eq!(filter.words(), "size:>1mb", "solo turns every other chip off");
        assert!(filter.kinds.is_empty());
        assert_eq!(toggle_chip(&mut world, "Nope"), None);
    }
}
