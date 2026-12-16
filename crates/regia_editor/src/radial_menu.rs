// SPDX-License-Identifier: MPL-2.0
//! Transient editor radial menu using the game UI radial state machine (spec 19 § 10.23).
//!
//! Opens by holding the bound key (`HOLD_COMMAND_ID`, default `` ` ``), holding the configured
//! mouse button (`MOUSE_BUTTON_PREF`), pressing Shift+F10, or invoking `HOLD_COMMAND_ID` from
//! the Command Palette. Favorite commands are stored in `FAVORITES_PREF` (2 to 12 commands;
//! empty uses the six default actions).

use std::collections::BTreeSet;

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use regia_ui::radial::{
    MAX_SECTORS, MIN_SECTORS, RadialConfirm, RadialEventKind, RadialInput, RadialMenu, RadialOpen,
    RadialSector, RadialSelection,
};
use serde_json::{Value, json};

/// Command palette id for holding the radial menu key (rebindable via the keymap).
pub const HOLD_COMMAND_ID: &str = "view.radial_menu";

/// Preference key for the mouse button held to open the radial menu.
pub const MOUSE_BUTTON_PREF: &str = "radial_menu.mouse_button";

/// Allowed choices for [`MOUSE_BUTTON_PREF`].
pub const MOUSE_BUTTON_CHOICES: &[&str] = &["none", "middle", "extra1", "extra2", "secondary"];

/// Preference key for the comma-separated favorite command ids shown on the radial menu.
pub const FAVORITES_PREF: &str = "radial_menu.favorites";

const DEAD_ZONE: f32 = 0.35;

/// Default entries: `(command_id, english_label, menu_path)`.
const DEFAULT_ENTRIES: &[(&str, &str, &str)] = &[
    ("edit.undo", "Undo", "Edit/Undo"),
    ("edit.redo", "Redo", "Edit/Redo"),
    ("outliner.duplicate", "Duplicate", "Edit/Duplicate"),
    ("outliner.delete", "Delete", "Edit/Delete"),
    ("edit.copy", "Copy", "Edit/Copy"),
    ("view.frame_selection", "Frame selection", "View/Frame selection"),
];

#[derive(Debug, Clone)]
struct FavoriteEntry {
    command_id: String,
    path: String,
    default_index: Option<usize>,
}

impl FavoriteEntry {
    fn localized_label(&self) -> String {
        if let Some(index) = self.default_index {
            return default_label(index);
        }
        if let Some(def) = crate::command_palette::find(&self.command_id) {
            return def.title_text();
        }
        self.path.clone()
    }

    fn english_label(&self) -> String {
        if let Some(index) = self.default_index {
            return DEFAULT_ENTRIES[index].1.to_owned();
        }
        if let Some(def) = crate::command_palette::find(&self.command_id) {
            return def.title.to_owned();
        }
        self.path.clone()
    }
}

fn default_label(index: usize) -> String {
    match index {
        0 => tr!("ed-radial-menu-undo", "Undo"),
        1 => tr!("ed-radial-menu-redo", "Redo"),
        2 => tr!("ed-radial-menu-duplicate", "Duplicate"),
        3 => tr!("ed-radial-menu-delete", "Delete"),
        4 => tr!("ed-radial-menu-copy", "Copy"),
        _ => tr!("ed-radial-menu-frame", "Frame selection"),
    }
}

fn default_entries() -> Vec<FavoriteEntry> {
    DEFAULT_ENTRIES
        .iter()
        .enumerate()
        .map(|(i, (cmd, _, path))| FavoriteEntry {
            command_id: (*cmd).to_owned(),
            path: (*path).to_owned(),
            default_index: Some(i),
        })
        .collect()
}

fn resolve_favorite(raw: &str) -> Option<FavoriteEntry> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some((i, (cmd, _, path))) = DEFAULT_ENTRIES
        .iter()
        .enumerate()
        .find(|(_, (cmd, _, path))| *cmd == trimmed || *path == trimmed)
    {
        return Some(FavoriteEntry {
            command_id: (*cmd).to_owned(),
            path: (*path).to_owned(),
            default_index: Some(i),
        });
    }
    if trimmed == HOLD_COMMAND_ID || crate::command_palette::HOLD_COMMANDS.contains(&trimmed) {
        return None;
    }
    let def = crate::command_palette::find(trimmed)?;
    let path = crate::command_palette::menu_path(def.id)
        .map(|p| p.replace(" \u{25b8} ", "/"))
        .unwrap_or_else(|| def.id.to_owned());
    Some(FavoriteEntry {
        command_id: def.id.to_owned(),
        path,
        default_index: None,
    })
}

fn parse_favorites_pref(raw: &str) -> Vec<FavoriteEntry> {
    if raw.trim().is_empty() {
        return default_entries();
    }
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for item in raw.split(',') {
        if let Some(entry) = resolve_favorite(item)
            && seen.insert(entry.command_id.clone())
        {
            out.push(entry);
            if out.len() == MAX_SECTORS {
                break;
            }
        }
    }
    if out.len() < MIN_SECTORS {
        default_entries()
    } else {
        out
    }
}

fn validate_favorites(ids: &[String]) -> Result<Vec<FavoriteEntry>, RpcError> {
    if !(MIN_SECTORS..=MAX_SECTORS).contains(&ids.len()) {
        return Err(fail(
            "radial_menu_invalid",
            format!("favorites must contain {MIN_SECTORS}..={MAX_SECTORS} command ids"),
        ));
    }
    let mut seen = BTreeSet::new();
    let mut resolved = Vec::with_capacity(ids.len());
    for id in ids {
        let entry = resolve_favorite(id).ok_or_else(|| {
            fail(
                "radial_menu_invalid",
                format!("unknown or hold-only radial command: {id}"),
            )
        })?;
        if !seen.insert(entry.command_id.clone()) {
            return Err(fail(
                "radial_menu_invalid",
                format!("duplicate radial command: {}", entry.command_id),
            ));
        }
        resolved.push(entry);
    }
    Ok(resolved)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum OpenTrigger {
    #[default]
    Toggle,
    HoldKey,
    HoldMouse(egui::PointerButton),
    AgentHoldKey,
    AgentHoldMouse,
}

impl OpenTrigger {
    fn is_hold(self) -> bool {
        !matches!(self, Self::Toggle)
    }

    fn mode_name(self) -> &'static str {
        if self.is_hold() { "hold" } else { "toggle" }
    }

    fn trigger_name(self) -> &'static str {
        match self {
            Self::Toggle => "toggle",
            Self::HoldKey | Self::AgentHoldKey => "key",
            Self::HoldMouse(_) | Self::AgentHoldMouse => "mouse",
        }
    }
}

#[derive(Resource)]
struct Wheel {
    menu: RadialMenu,
    entries: Vec<FavoriteEntry>,
    favorites_pref: String,
    origin: Option<egui::Pos2>,
    trigger: OpenTrigger,
    suppressed_key: bool,
    suppressed_mouse: Option<egui::PointerButton>,
    focus_selected: bool,
}

impl Default for Wheel {
    fn default() -> Self {
        let entries = default_entries();
        let menu = build_menu(&entries);
        Self {
            menu,
            entries,
            favorites_pref: String::new(),
            origin: None,
            trigger: OpenTrigger::Toggle,
            suppressed_key: false,
            suppressed_mouse: None,
            focus_selected: false,
        }
    }
}

fn build_menu(entries: &[FavoriteEntry]) -> RadialMenu {
    let mut menu = RadialMenu::new(
        entries
            .iter()
            .map(|e| RadialSector::new(e.path.clone(), e.english_label()))
            .collect(),
    );
    menu.animation_secs = 0.0;
    menu.open_mode = RadialOpen::Toggle;
    menu.confirm_mode = RadialConfirm::Press;
    menu
}

fn sync_entries(world: &World, wheel: &mut Wheel) {
    // Runs every frame while the wheel is open: compare the borrowed preference and copy it
    // only when it changed.
    let raw = world
        .get_resource::<crate::editor_prefs::EditorPreferences>()
        .map_or("", |prefs| prefs.text_ref(FAVORITES_PREF));
    if raw == wheel.favorites_pref {
        return;
    }
    let was_open = wheel.menu.open;
    let open_mode = wheel.menu.open_mode;
    let confirm_mode = wheel.menu.confirm_mode;
    raw.clone_into(&mut wheel.favorites_pref);
    wheel.entries = parse_favorites_pref(raw);
    wheel.menu = build_menu(&wheel.entries);
    wheel.menu.open_mode = open_mode;
    wheel.menu.confirm_mode = confirm_mode;
    wheel.menu.open = was_open;
}

/// Read every editor frame, so the preference is borrowed rather than copied.
fn configured_mouse_button(world: &World) -> Option<egui::PointerButton> {
    let choice = world
        .get_resource::<crate::editor_prefs::EditorPreferences>()
        .map_or("", |prefs| prefs.text_ref(MOUSE_BUTTON_PREF));
    match choice {
        "middle" => Some(egui::PointerButton::Middle),
        "extra1" => Some(egui::PointerButton::Extra1),
        "extra2" => Some(egui::PointerButton::Extra2),
        "secondary" => Some(egui::PointerButton::Secondary),
        _ => None,
    }
}

fn fail(reason: &str, message: impl Into<String>) -> RpcError {
    let mut error = RpcError::invalid_params(message);
    if let Some(data) = error.data.as_mut().and_then(Value::as_object_mut) {
        data.insert("reason".into(), json!(reason));
        data.insert("hint".into(), json!("see book/agents/editor-nice-parity.md"));
    }
    error
}

fn entry_enabled(world: &World, entry: &FavoriteEntry) -> bool {
    use crate::agent_parity::{EDIT_COPY, EDIT_DELETE, EDIT_DUPLICATE, EDIT_REDO, EDIT_UNDO};
    let has_selection = || {
        world
            .get_resource::<crate::selection::Selection>()
            .is_some_and(|s| !s.is_empty())
    };
    match entry.command_id.as_str() {
        "edit.undo" => crate::menus::action_enabled(world, &EDIT_UNDO),
        "edit.redo" => crate::menus::action_enabled(world, &EDIT_REDO),
        "outliner.duplicate" => crate::menus::action_enabled(world, &EDIT_DUPLICATE),
        "outliner.delete" => crate::menus::action_enabled(world, &EDIT_DELETE),
        "edit.copy" => crate::menus::action_enabled(world, &EDIT_COPY),
        "view.frame_selection" => has_selection(),
        id if id.starts_with("outliner.")
            || id.starts_with("transform.reset_")
            || id.starts_with("gizmo.modal_")
            || matches!(
                id,
                "view.hide_selection" | "view.isolate" | "selection.drop_to_floor"
            ) =>
        {
            has_selection()
        }
        _ => true,
    }
}

fn refresh(world: &World, wheel: &mut Wheel) {
    sync_entries(world, wheel);
    for (sector, entry) in wheel.menu.sectors.iter_mut().zip(&wheel.entries) {
        sector.enabled = entry_enabled(world, entry);
    }
}

fn state(wheel: &Wheel) -> Value {
    let entries: Vec<Value> = wheel
        .menu
        .sectors
        .iter()
        .zip(&wheel.entries)
        .map(|(sector, entry)| {
            json!({
                "label": sector.label,
                "path": sector.id,
                "command_id": entry.command_id,
                "enabled": sector.enabled,
            })
        })
        .collect();
    let favorites: Vec<&str> = wheel.entries.iter().map(|e| e.command_id.as_str()).collect();
    json!({
        "open": wheel.menu.open,
        "selected": wheel.menu.selection.sector(),
        "mode": wheel.trigger.mode_name(),
        "trigger": wheel.trigger.trigger_name(),
        "favorites": favorites,
        "entries": entries,
    })
}

fn invoke_selected(world: &mut World, wheel: &Wheel, selected_id: &str) -> Result<Value, RpcError> {
    let entry = wheel
        .entries
        .iter()
        .find(|e| e.path == selected_id || e.command_id == selected_id);
    if let Some(entry) = entry {
        match entry.command_id.as_str() {
            "view.frame_selection" => {
                crate::command_palette::frame_selection(world);
                return Ok(json!({ "framed": true }));
            }
            "edit.undo" | "edit.redo" | "outliner.duplicate" | "outliner.delete" | "edit.copy" => {
                return crate::viewport_ops::invoke_menu(world, &entry.path)
                    .map_err(|e| fail("radial_menu_command_failed", e.to_string()));
            }
            cmd => {
                let message = crate::command_palette::run(world, cmd).ok_or_else(|| {
                    fail(
                        "radial_menu_command_failed",
                        format!("command {cmd} is unavailable"),
                    )
                })?;
                return Ok(json!({ "command": cmd, "message": message }));
            }
        }
    }
    if selected_id == "View/Frame selection" {
        crate::command_palette::frame_selection(world);
        Ok(json!({ "framed": true }))
    } else {
        crate::viewport_ops::invoke_menu(world, selected_id)
            .map_err(|e| fail("radial_menu_command_failed", e.to_string()))
    }
}

fn advance(world: &mut World, wheel: &mut Wheel, input: RadialInput) -> Result<Value, RpcError> {
    refresh(world, wheel);
    let mut events = Vec::new();
    wheel.menu.step(&input, 0.0, &mut events);
    let mut result = None;
    for event in events {
        if let RadialEventKind::Select { id, .. } = event {
            result = Some(invoke_selected(world, wheel, &id)?);
        }
    }
    if !wheel.menu.open {
        wheel.origin = None;
        wheel.focus_selected = false;
    }
    let mut out = state(wheel);
    if let Some(result) = result {
        out["result"] = result;
    }
    Ok(out)
}

fn begin_open(wheel: &mut Wheel, trigger: OpenTrigger) {
    wheel.trigger = trigger;
    wheel.origin = None;
    wheel.menu.selection = RadialSelection::None;
    if trigger.is_hold() {
        wheel.menu.open_mode = RadialOpen::Hold;
        wheel.menu.confirm_mode = RadialConfirm::Release;
        wheel.menu.set_held(true);
        wheel.focus_selected = false;
    } else {
        wheel.menu.open_mode = RadialOpen::Toggle;
        wheel.menu.confirm_mode = RadialConfirm::Press;
        wheel.menu.set_held(false);
        wheel.menu.open();
        wheel.focus_selected = true;
    }
}

/// Opens the radial menu in keyboard/toggle mode (called from the Command Palette).
pub fn open_toggle(world: &mut World) {
    let mut wheel = world.remove_resource::<Wheel>().unwrap_or_default();
    begin_open(&mut wheel, OpenTrigger::Toggle);
    let _ = advance(world, &mut wheel, RadialInput::default());
    world.insert_resource(wheel);
}

fn handle(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let mut wheel = world.remove_resource::<Wheel>().unwrap_or_default();
    let result = (|| {
        let mut input = RadialInput {
            held: wheel.trigger.is_hold() && wheel.menu.open,
            ..RadialInput::default()
        };
        let op = match params.get("op") {
            None => "state",
            Some(value) => value
                .as_str()
                .ok_or_else(|| fail("radial_menu_invalid", "op must be a string"))?,
        };
        match op {
            "state" => {}
            "open" => {
                begin_open(&mut wheel, OpenTrigger::Toggle);
                input.held = false;
            }
            "hold_start" => {
                let trigger = match params.get("trigger") {
                    None => OpenTrigger::AgentHoldKey,
                    Some(v) => match v.as_str() {
                        Some("key") => OpenTrigger::AgentHoldKey,
                        Some("mouse") => OpenTrigger::AgentHoldMouse,
                        _ => {
                            return Err(fail(
                                "radial_menu_invalid",
                                "trigger must be \"key\" or \"mouse\"",
                            ));
                        }
                    },
                };
                begin_open(&mut wheel, trigger);
                input.held = true;
            }
            "hold_release" => {
                wheel.menu.set_held(false);
                input.held = false;
            }
            "cancel" => {
                wheel.menu.set_held(false);
                input.held = false;
                input.cancel = true;
            }
            "confirm" => {
                input.confirm = true;
            }
            "step" => {
                input.step = params
                    .get("delta")
                    .and_then(Value::as_i64)
                    .and_then(|n| i32::try_from(n).ok())
                    .filter(|n| (-12..=12).contains(n))
                    .ok_or_else(|| fail("radial_menu_invalid", "delta must be an integer in -12..=12"))?;
                wheel.focus_selected = true;
            }
            "point" => {
                let x = params.get("x").and_then(Value::as_f64);
                let y = params.get("y").and_then(Value::as_f64);
                match (x, y) {
                    (Some(x), Some(y))
                        if x.is_finite() && y.is_finite() && x.abs() <= 1.0 && y.abs() <= 1.0 =>
                    {
                        input.vector = Some([x as f32, y as f32]);
                        input.dead_zone = DEAD_ZONE;
                    }
                    _ => {
                        return Err(fail(
                            "radial_menu_invalid",
                            "x and y must be finite numbers in -1..=1",
                        ));
                    }
                }
            }
            "set_favorites" => {
                let raw_list = params.get("favorites").and_then(Value::as_array).ok_or_else(|| {
                    fail("radial_menu_invalid", "favorites must be an array of command ids")
                })?;
                let mut ids = Vec::with_capacity(raw_list.len());
                for item in raw_list {
                    let s = item
                        .as_str()
                        .ok_or_else(|| fail("radial_menu_invalid", "favorites entries must be strings"))?;
                    ids.push(s.to_owned());
                }
                let resolved = validate_favorites(&ids)?;
                let joined = resolved
                    .iter()
                    .map(|e| e.command_id.as_str())
                    .collect::<Vec<_>>()
                    .join(",");
                let mut prefs =
                    world.get_resource_or_insert_with(crate::editor_prefs::EditorPreferences::default);
                prefs
                    .set(FAVORITES_PREF, &crate::editor_prefs::PrefValue::Text(joined))
                    .map_err(|e| fail("radial_menu_invalid", e.to_string()))?;
            }
            "reset_favorites" => {
                let mut prefs =
                    world.get_resource_or_insert_with(crate::editor_prefs::EditorPreferences::default);
                let _ = prefs.reset(FAVORITES_PREF);
            }
            _ => {
                return Err(fail(
                    "radial_menu_invalid",
                    "op must be state, open, hold_start, hold_release, step, point, confirm, cancel, set_favorites or reset_favorites",
                ));
            }
        }
        advance(world, &mut wheel, input)
    })();
    world.insert_resource(wheel);
    result
}

/// Draws the wheel and handles hold-key, hold-mouse-button, Shift+F10, arrows/Tab, Enter/Space,
/// Escape and pointer input.
pub fn frame(ctx: &egui::Context, world: &mut World) {
    let _span = tracing::info_span!("editor.radial_menu").entered();
    let text_focused = ctx.text_edit_focused();
    let hold_chord = crate::command_palette::hold_chord(world, HOLD_COMMAND_ID);
    let mouse_button = configured_mouse_button(world);
    let physical = crate::editor_keymap::physical_keys(world);
    let key_held = !text_focused
        && hold_chord.is_some_and(|chord| crate::editor_keymap::chord_held(ctx, chord, physical));
    // Holding the key keeps the wheel open whatever else is held, but a press with an extra Ctrl
    // or Alt belongs to another shortcut on the same key (Ctrl+` steps the gizmo reference
    // space), so it does not open the wheel.
    let key_starts = key_held
        && hold_chord.is_some_and(|chord| {
            ctx.input(|i| (chord.command || !i.modifiers.command) && (chord.alt || !i.modifiers.alt))
        });
    let mouse_held =
        !text_focused && mouse_button.is_some_and(|btn| ctx.input(|i| i.pointer.button_down(btn)));

    let is_open = world.get_resource::<Wheel>().is_some_and(|w| w.menu.open);
    if !is_open {
        // Clear Escape-while-held suppression once the trigger is released.
        if let Some(mut wheel) = world.get_resource_mut::<Wheel>() {
            if !key_held {
                wheel.suppressed_key = false;
            }
            if wheel
                .suppressed_mouse
                .is_some_and(|btn| !ctx.input(|i| i.pointer.button_down(btn)))
            {
                wheel.suppressed_mouse = None;
            }
        }
        let suppressed_key = world.get_resource::<Wheel>().is_some_and(|w| w.suppressed_key);
        let suppressed_mouse = world.get_resource::<Wheel>().and_then(|w| w.suppressed_mouse);
        let start_hold_key = key_starts && !suppressed_key;
        let start_hold_mouse = mouse_held && mouse_button.is_some() && suppressed_mouse != mouse_button;
        let shift_f10 =
            !text_focused && ctx.input_mut(|i| i.consume_key(egui::Modifiers::SHIFT, egui::Key::F10));
        if !start_hold_key && !start_hold_mouse && !shift_f10 {
            return;
        }
        let mut wheel = world.remove_resource::<Wheel>().unwrap_or_default();
        if start_hold_key {
            begin_open(&mut wheel, OpenTrigger::HoldKey);
            let _ = advance(
                world,
                &mut wheel,
                RadialInput {
                    held: true,
                    ..RadialInput::default()
                },
            );
        } else if let Some(btn) = mouse_button.filter(|_| start_hold_mouse) {
            begin_open(&mut wheel, OpenTrigger::HoldMouse(btn));
            let _ = advance(
                world,
                &mut wheel,
                RadialInput {
                    held: true,
                    ..RadialInput::default()
                },
            );
        } else {
            begin_open(&mut wheel, OpenTrigger::Toggle);
            let _ = advance(world, &mut wheel, RadialInput::default());
        }
        world.insert_resource(wheel);
    }

    if !world.get_resource::<Wheel>().is_some_and(|w| w.menu.open) {
        return;
    }
    let mut wheel = world.remove_resource::<Wheel>().unwrap_or_default();
    refresh(world, &mut wheel);

    // egui scales logical points by `appearance.ui_scale` (`zoom_factor`); adapt moderately for
    // editor density so the wheel stays proportional without overflowing narrow panes.
    let scale = (ctx.global_style().spacing.interact_size.y / 18.0).clamp(0.9, 1.5);
    let radius = 104.0 * scale;
    let dead_radius = radius * DEAD_ZONE;
    let margin = egui::vec2(radius + 68.0 * scale, radius + 28.0 * scale);
    let bounds = ctx.content_rect();
    let origin = *wheel.origin.get_or_insert_with(|| {
        let p = ctx.pointer_hover_pos().unwrap_or(bounds.center());
        egui::pos2(
            p.x.clamp(
                bounds.left() + margin.x,
                (bounds.right() - margin.x).max(bounds.left() + margin.x),
            ),
            p.y.clamp(
                bounds.top() + margin.y,
                (bounds.bottom() - margin.y).max(bounds.top() + margin.y),
            ),
        )
    });

    let mut step_delta = 0_i32;
    let mut pointer_vector: Option<[f32; 2]> = None;
    let mut cancel = false;
    let mut confirm = false;

    ctx.input_mut(|i| {
        cancel = i.consume_key(egui::Modifiers::NONE, egui::Key::Escape);
        confirm = i.consume_key(egui::Modifiers::NONE, egui::Key::Enter)
            || i.consume_key(egui::Modifiers::NONE, egui::Key::Space);
        if i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowRight)
            || i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown)
            || i.consume_key(egui::Modifiers::NONE, egui::Key::Tab)
        {
            step_delta = 1;
        }
        if i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowLeft)
            || i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp)
            || i.consume_key(egui::Modifiers::SHIFT, egui::Key::Tab)
        {
            step_delta = -1;
        }
        if wheel.trigger.is_hold() {
            if let Some(p) = i.pointer.hover_pos() {
                pointer_vector = Some([(p.x - origin.x) / radius, (origin.y - p.y) / radius]);
            }
        } else {
            if i.pointer.primary_clicked()
                && let Some(p) = i.pointer.hover_pos()
            {
                let dist = p.distance(origin);
                if dist <= dead_radius {
                    cancel = true;
                } else if dist <= radius + 68.0 * scale {
                    pointer_vector = Some([(p.x - origin.x) / radius, (origin.y - p.y) / radius]);
                    confirm = true;
                } else {
                    cancel = true;
                }
            }
            if i.pointer.delta() != egui::Vec2::ZERO
                && let Some(p) = i.pointer.hover_pos()
            {
                pointer_vector = Some([(p.x - origin.x) / radius, (origin.y - p.y) / radius]);
            }
        }
    });

    let hold_released = match wheel.trigger {
        OpenTrigger::HoldKey => !key_held,
        OpenTrigger::HoldMouse(btn) => !ctx.input(|i| i.pointer.button_down(btn)),
        OpenTrigger::Toggle | OpenTrigger::AgentHoldKey | OpenTrigger::AgentHoldMouse => false,
    };

    if cancel {
        match wheel.trigger {
            OpenTrigger::HoldKey => wheel.suppressed_key = true,
            OpenTrigger::HoldMouse(btn) => wheel.suppressed_mouse = Some(btn),
            _ => {}
        }
    }

    // Apply selection updates (stepping or pointing) before painting so highlight and keyboard
    // focus reflect this frame's input immediately.
    if !cancel && (step_delta != 0 || pointer_vector.is_some()) {
        if step_delta != 0 {
            wheel.focus_selected = true;
        }
        let mut hover_events = Vec::new();
        wheel.menu.step(
            &RadialInput {
                held: wheel.trigger.is_hold(),
                step: step_delta,
                vector: pointer_vector,
                dead_zone: DEAD_ZONE,
                ..RadialInput::default()
            },
            0.0,
            &mut hover_events,
        );
    }

    let selected = wheel.menu.selection.sector();
    // Catch pointer clicks across the frame before painting the wheel so a click inside the disc
    // or outside it to cancel never leaks through to the viewport pick underneath.
    let screen = ctx.content_rect();
    egui::Area::new(egui::Id::new("editor-radial-menu-backdrop"))
        .order(egui::Order::Foreground)
        .fixed_pos(screen.min)
        .show(ctx, |ui| {
            let _ = ui.allocate_rect(screen, egui::Sense::click());
        });

    let mut clicked_sector: Option<usize> = None;
    egui::Area::new(egui::Id::new("editor-radial-menu"))
        .order(egui::Order::Foreground)
        .fixed_pos(origin - margin)
        .show(ctx, |ui| {
            ui.set_min_size(margin * 2.0);
            let center = ui.min_rect().min + margin;
            let visuals = ui.visuals().clone();
            let painter = ui.painter();

            // Outer disc and border using active theme tokens.
            painter.circle(
                center,
                radius + 24.0 * scale,
                visuals.window_fill,
                visuals.window_stroke,
            );
            // Active sector ray from dead-zone rim to highlighted sector.
            let geom = wheel.menu.geometry(DEAD_ZONE);
            if let Some(sel) = selected {
                let angle = geom.centre_angle(sel);
                let dir = egui::vec2(angle.sin(), -angle.cos());
                painter.line_segment(
                    [center + dir * dead_radius, center + dir * (radius - 12.0 * scale)],
                    egui::Stroke::new(2.0 * scale, visuals.selection.bg_fill),
                );
            }
            // Center dead-zone circle and cancel/selected hint.
            painter.circle(
                center,
                dead_radius,
                visuals.faint_bg_color,
                visuals.widgets.inactive.bg_stroke,
            );
            let center_text = selected
                .and_then(|i| wheel.entries.get(i))
                .map(FavoriteEntry::localized_label)
                .unwrap_or_else(|| tr!("ed-radial-menu-cancel-center", "Cancel"));
            painter.text(
                center,
                egui::Align2::CENTER_CENTER,
                center_text,
                egui::FontId::proportional(crate::brand_motion::MIN_TEXT_POINTS * scale),
                visuals.weak_text_color(),
            );

            for (i, sector) in wheel.menu.sectors.iter().enumerate() {
                let angle = geom.centre_angle(i);
                let p = center + egui::vec2(angle.sin(), -angle.cos()) * radius;
                let rect = egui::Rect::from_center_size(p, egui::vec2(128.0, 30.0) * scale);
                let text = wheel
                    .entries
                    .get(i)
                    .map(FavoriteEntry::localized_label)
                    .unwrap_or_else(|| sector.label.clone());
                let spoken = if sector.enabled {
                    tr!(
                        "ed-radial-menu-sector-spoken",
                        "Radial menu: { $command }",
                        command = text
                    )
                } else {
                    tr!(
                        "ed-radial-menu-sector-disabled",
                        "Radial menu: { $command } (unavailable)",
                        command = text
                    )
                };
                let response = ui
                    .add_enabled_ui(sector.enabled, |ui| {
                        ui.put(
                            rect,
                            egui::Button::new(text)
                                .selected(selected == Some(i))
                                .sense(if sector.enabled {
                                    egui::Sense::click()
                                } else {
                                    egui::Sense::hover()
                                }),
                        )
                    })
                    .inner;
                let response = crate::a11y_audit::spoken_only(response, egui::WidgetType::Button, &spoken);
                if wheel.focus_selected && selected == Some(i) && sector.enabled {
                    response.request_focus();
                    wheel.focus_selected = false;
                }
                if response.clicked() {
                    clicked_sector = Some(i);
                }
            }
        });

    if let Some(i) = clicked_sector {
        let angle = wheel.menu.geometry(DEAD_ZONE).centre_angle(i);
        let click_input = RadialInput {
            held: wheel.trigger.is_hold(),
            vector: Some([angle.sin(), angle.cos()]),
            dead_zone: DEAD_ZONE,
            confirm: true,
            ..RadialInput::default()
        };
        if let Err(e) = advance(world, &mut wheel, click_input) {
            tracing::warn!("radial menu: {}", e.message);
        }
    } else if cancel {
        wheel.menu.set_held(false);
        let cancel_input = RadialInput {
            held: false,
            cancel: true,
            ..RadialInput::default()
        };
        if let Err(e) = advance(world, &mut wheel, cancel_input) {
            tracing::warn!("radial menu: {}", e.message);
        }
    } else if hold_released {
        wheel.menu.set_held(false);
        let release_input = RadialInput {
            held: false,
            ..RadialInput::default()
        };
        if let Err(e) = advance(world, &mut wheel, release_input) {
            tracing::warn!("radial menu: {}", e.message);
        }
    } else if confirm {
        let confirm_input = RadialInput {
            held: wheel.trigger.is_hold(),
            confirm: true,
            ..RadialInput::default()
        };
        if let Err(e) = advance(world, &mut wheel, confirm_input) {
            tracing::warn!("radial menu: {}", e.message);
        }
    }

    world.insert_resource(wheel);
}

/// Agent surface for the same wheel used by the shell.
pub fn methods() -> Vec<(MethodSchema, crate::viewport_agent::Handler)> {
    vec![(
        MethodSchema {
            name: "editor.radial_menu",
            tool: "radial_menu",
            description: "Editor radial menu for favorite commands: state, open, hold_start, hold_release, step, point, confirm, cancel, set_favorites or reset_favorites. Arrows/Tab skip disabled actions; Enter/Space or releasing a held trigger invokes the highlighted command.",
            params: &[
                ParamSchema {
                    name: "op",
                    kind: "string",
                    required: false,
                    description: "state (default), open, hold_start, hold_release, step, point, confirm, cancel, set_favorites, reset_favorites",
                },
                ParamSchema {
                    name: "delta",
                    kind: "number",
                    required: false,
                    description: "step: -12..=12 sectors",
                },
                ParamSchema {
                    name: "x",
                    kind: "number",
                    required: false,
                    description: "point: normalized horizontal vector -1..=1",
                },
                ParamSchema {
                    name: "y",
                    kind: "number",
                    required: false,
                    description: "point: normalized upward vector -1..=1",
                },
                ParamSchema {
                    name: "trigger",
                    kind: "string",
                    required: false,
                    description: "hold_start: \"key\" (default) or \"mouse\"",
                },
                ParamSchema {
                    name: "favorites",
                    kind: "array",
                    required: false,
                    description: "set_favorites: 2..=12 distinct command ids shown on the wheel",
                },
            ],
            result: "{open,selected,mode,trigger,favorites,entries:[{label,path,command_id,enabled}],result?}",
            mutating: true,
            permission: Permission::EditScene,
        },
        handle,
    )]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_closed_wheel_is_not_initialized_by_idle_frames() {
        let mut world = World::new();
        let ctx = egui::Context::default();
        for _ in 0..100 {
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| frame(ui.ctx(), &mut world));
            output.textures_delta.clear();
            assert!(!world.contains_resource::<Wheel>());
        }
    }
}
