// SPDX-License-Identifier: MPL-2.0
//! Movable viewport control groups and per-user layouts (ADR-8199).
//!
//! Areas never allocate space in the pane's parent UI. Layouts and named presets live
//! in the existing extensible preferences map, separate from frozen project state.

use std::collections::BTreeMap;
use std::sync::Arc;

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_ecs::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::editor_prefs::{EditorPreferences, PrefValue, PrefsStore};
use crate::viewport_agent::Handler;
use crate::views::ViewKind;

const PREF_KEY: &str = "viewport.overlays";
const MAX_PRESETS: usize = 32;
const MAX_SAVED_BYTES: usize = 256 * 1024;
/// Collapsed overlay header width, logical points. The window's minimum inner width uses the same 72.
pub(crate) const HEADER_WIDTH: f32 = 72.0;

/// A toolbar control group; widget identities use its stable key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Group {
    View,
    Transform,
    Snap,
    Camera,
    Tools,
    Select,
}

impl Group {
    const ALL: [Self; 6] = [
        Self::View,
        Self::Transform,
        Self::Snap,
        Self::Camera,
        Self::Tools,
        Self::Select,
    ];

    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::View => "view_show",
            Self::Transform => "transform",
            Self::Snap => "snap",
            Self::Camera => "camera",
            Self::Tools => "tools",
            Self::Select => "select",
        }
    }

    fn label(self) -> String {
        match self {
            Self::View => tr!("ed-viewport-overlays-group-view", "View / Show"),
            Self::Transform => tr!("ed-viewport-overlays-group-transform", "Transform"),
            Self::Snap => tr!("ed-viewport-overlays-group-snap", "Snap"),
            Self::Camera => tr!("ed-viewport-overlays-group-camera", "Camera"),
            Self::Tools => tr!("ed-viewport-overlays-group-tools", "Tools"),
            Self::Select => tr!("ed-viewport-overlays-group-select", "Select"),
        }
    }

    fn glyph(self) -> &'static str {
        match self {
            Self::View => "V",      // l10n: verbatim
            Self::Transform => "T", // l10n: verbatim
            Self::Snap => "#",
            Self::Camera => "C", // l10n: verbatim
            Self::Tools => "+",
            Self::Select => "S", // l10n: verbatim
        }
    }

    fn width(self) -> f32 {
        match self {
            Self::View => 1000.0,
            Self::Transform => 300.0,
            Self::Snap => 420.0,
            Self::Camera => 760.0,
            Self::Tools => 120.0,
            Self::Select => 140.0,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Dock {
    #[default]
    Top,
    Bottom,
    Left,
    Right,
    Floating,
}

impl Dock {
    const ALL: [Self; 5] = [Self::Top, Self::Bottom, Self::Left, Self::Right, Self::Floating];
    fn name(self) -> &'static str {
        match self {
            Self::Top => "top",
            Self::Bottom => "bottom",
            Self::Left => "left",
            Self::Right => "right",
            Self::Floating => "floating",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Overlay {
    dock: Dock,
    position: [f32; 2],
    collapsed: bool,
    vertical: bool,
}

type Layout = BTreeMap<String, Overlay>;

fn default_layout() -> Layout {
    Group::ALL
        .into_iter()
        .map(|g| (g.key().to_owned(), Overlay::default()))
        .collect()
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Saved {
    panes: BTreeMap<String, Layout>,
    presets: BTreeMap<String, BTreeMap<String, Layout>>,
}

fn error(code: &str, message: impl Into<String>) -> RpcError {
    RpcError {
        code: INVALID_PARAMS,
        message: message.into(),
        data: Some(json!({"code":code})),
    }
}

fn invalid(message: impl Into<String>) -> RpcError {
    error("viewport_overlay_invalid", message)
}

fn valid_layout(layout: &Layout) -> bool {
    layout.len() == Group::ALL.len()
        && Group::ALL.iter().all(|g| {
            layout.get(g.key()).is_some_and(|s| {
                s.position
                    .iter()
                    .all(|v| v.is_finite() && (0.0..=1.0).contains(v))
            })
        })
}

fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 64 && name.trim() == name && !name.chars().any(char::is_control)
}

#[derive(Resource)]
struct Cache {
    generation: u64,
    saved: Result<Arc<Saved>, RpcError>,
}

/// Last preference generations synced between edit and play worlds (ADR-13681).
#[derive(Resource, Default)]
struct PlayOverlaySync {
    edit_gen: u64,
    play_gen: u64,
}

/// Keeps viewport overlay preferences in sync between the edit world and an active play world
/// (ADR-13681): agent edits on the edit world reach the play viewport, and UI edits in the play
/// viewport carry back to the edit world.
pub(crate) fn sync_play(edit: &mut World, play: Option<&mut World>) {
    let Some(play) = play else {
        return;
    };
    crate::editor_prefs::load_prefs(edit);
    crate::editor_prefs::load_prefs(play);
    let edit_gen = edit.resource::<EditorPreferences>().generation();
    let play_gen = play.resource::<EditorPreferences>().generation();
    let sync = play
        .get_resource::<PlayOverlaySync>()
        .map(|s| (s.edit_gen, s.play_gen));
    let edit_changed = sync.is_none_or(|(last_edit, _)| last_edit != edit_gen);
    let play_changed = sync.is_some_and(|(_, last_play)| last_play != play_gen);
    if edit_changed {
        let value = edit.resource::<EditorPreferences>().extra(PREF_KEY).cloned();
        let mut play_prefs = play.resource_mut::<EditorPreferences>();
        if play_prefs.extra(PREF_KEY) != value.as_ref() {
            play_prefs.set_extra(PREF_KEY, value);
        }
    } else if play_changed {
        let value = play.resource::<EditorPreferences>().extra(PREF_KEY).cloned();
        let mut edit_prefs = edit.resource_mut::<EditorPreferences>();
        if edit_prefs.extra(PREF_KEY) != value.as_ref() {
            edit_prefs.set_extra(PREF_KEY, value);
        }
    }
    let next_edit = edit.resource::<EditorPreferences>().generation();
    let next_play = play.resource::<EditorPreferences>().generation();
    play.insert_resource(PlayOverlaySync {
        edit_gen: next_edit,
        play_gen: next_play,
    });
}

fn read(world: &mut World) -> Result<Arc<Saved>, RpcError> {
    crate::editor_prefs::load_prefs(world);
    let prefs = world.resource::<EditorPreferences>();
    let generation = prefs.generation();
    if let Some(cache) = world.get_resource::<Cache>()
        && cache.generation == generation
    {
        return cache.saved.clone();
    }
    let saved = parse(prefs.extra(PREF_KEY)).map(Arc::new);
    world.insert_resource(Cache {
        generation,
        saved: saved.clone(),
    });
    saved
}

fn parse(value: Option<&PrefValue>) -> Result<Saved, RpcError> {
    let Some(value) = value else {
        return Ok(Saved::default());
    };
    let PrefValue::Text(text) = value else {
        return Err(error(
            "viewport_overlay_saved_invalid",
            "Saved overlay preferences are not a string; reset to recover",
        ));
    };
    let saved: Saved = if text.len() <= MAX_SAVED_BYTES {
        serde_json::from_str(text).map_err(|_| {
            error(
                "viewport_overlay_saved_invalid",
                "Saved overlay preferences cannot be read; reset to recover",
            )
        })?
    } else {
        return Err(error(
            "viewport_overlay_saved_invalid",
            "Saved overlay preferences exceed the size limit; reset to recover",
        ));
    };
    let valid = saved
        .panes
        .iter()
        .all(|(pane, layout)| ViewKind::from_name(pane).is_some() && valid_layout(layout))
        && saved.presets.iter().all(|(pane, presets)| {
            ViewKind::from_name(pane).is_some()
                && presets.len() <= MAX_PRESETS
                && presets
                    .iter()
                    .all(|(name, layout)| valid_name(name) && valid_layout(layout))
        });
    if !valid {
        return Err(error(
            "viewport_overlay_saved_invalid",
            "Saved overlay preferences are invalid; reset to recover",
        ));
    }
    Ok(saved)
}

fn write(world: &mut World, saved: &Saved) -> Result<(), RpcError> {
    if world
        .get_resource::<PrefsStore>()
        .is_some_and(|p| p.read_only.is_some())
    {
        return Err(error(
            "viewport_overlay_read_only",
            "The preferences file is from a newer editor and cannot be changed",
        ));
    }
    let text = serde_json::to_string(saved).map_err(|e| invalid(e.to_string()))?;
    if text.len() > MAX_SAVED_BYTES {
        return Err(invalid("Overlay preferences exceed the size limit"));
    }
    world
        .get_resource_or_insert_with(EditorPreferences::default)
        .set_extra(PREF_KEY, Some(PrefValue::Text(text)));
    Ok(())
}

fn string<'a>(params: &'a Value, key: &str, default: &'a str) -> Result<&'a str, RpcError> {
    match params.get(key) {
        None => Ok(default),
        Some(Value::String(s)) => Ok(s),
        _ => Err(invalid(format!("{key} must be a string"))),
    }
}

fn apply(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let object = params.as_object().ok_or_else(|| invalid("Expected an object"))?;
    const KEYS: &[&str] = &[
        "action",
        "pane",
        "group",
        "dock",
        "position",
        "collapsed",
        "vertical",
        "name",
        "selection",
    ];
    if let Some(key) = object.keys().find(|key| !KEYS.contains(&key.as_str())) {
        return Err(invalid(format!("Unknown overlay parameter {key}")));
    }
    let action = string(params, "action", "get")?;
    let pane = string(params, "pane", "perspective")?;
    if ViewKind::from_name(pane).is_none() {
        return Err(invalid("Unknown pane kind"));
    }
    let mut saved = match read(world) {
        Ok(saved) => (*saved).clone(),
        Err(_) if action == "reset" => Saved::default(),
        Err(error) => return Err(error),
    };
    let before = saved.clone();
    let mut layout = saved.panes.get(pane).cloned().unwrap_or_else(default_layout);
    let mut selection = None;
    match action {
        "get" => {
            if object
                .keys()
                .any(|key| !["action", "pane"].contains(&key.as_str()))
            {
                return Err(invalid("get accepts only pane"));
            }
        }
        "set" => {
            if params.get("name").is_some() {
                return Err(invalid("set does not accept name"));
            }
            let has_layout = ["dock", "position", "collapsed", "vertical"]
                .iter()
                .any(|k| params.get(k).is_some());
            if has_layout || params.get("group").is_some() {
                let group = string(params, "group", "")?;
                let overlay = layout
                    .get_mut(group)
                    .ok_or_else(|| invalid("Unknown or missing overlay group"))?;
                if let Some(dock) = params.get("dock") {
                    overlay.dock = Dock::ALL
                        .into_iter()
                        .find(|d| Some(d.name()) == dock.as_str())
                        .ok_or_else(|| invalid("dock must be top, bottom, left, right or floating"))?;
                }
                if let Some(position) = params.get("position") {
                    let position: [f32; 2] = serde_json::from_value(position.clone())
                        .map_err(|_| invalid("position must be [x, y] in 0..1"))?;
                    if !position.iter().all(|v| v.is_finite() && (0.0..=1.0).contains(v)) {
                        return Err(invalid("position must be finite and in 0..1"));
                    }
                    overlay.position = position;
                }
                for (key, value) in [
                    ("collapsed", &mut overlay.collapsed),
                    ("vertical", &mut overlay.vertical),
                ] {
                    if let Some(raw) = params.get(key) {
                        *value = raw
                            .as_bool()
                            .ok_or_else(|| invalid(format!("{key} must be a boolean")))?;
                    }
                }
            }
            if let Some(shape) = params.get("selection") {
                selection = Some(match shape.as_str() {
                    Some("box") => false,
                    Some("lasso") => true,
                    _ => return Err(invalid("selection must be box or lasso")),
                });
            }
            saved.panes.insert(pane.to_owned(), layout.clone());
        }
        "reset" => {
            if object
                .keys()
                .any(|key| !["action", "pane", "group"].contains(&key.as_str()))
            {
                return Err(invalid("reset accepts pane and optional group"));
            }
            if params.get("group").is_some() {
                let group = string(params, "group", "")?;
                *layout
                    .get_mut(group)
                    .ok_or_else(|| invalid("Unknown overlay group"))? = Overlay::default();
            } else {
                layout = default_layout();
            }
            saved.panes.insert(pane.to_owned(), layout.clone());
        }
        "preset_save" | "preset_apply" | "preset_delete" => {
            if object
                .keys()
                .any(|key| !["action", "pane", "name"].contains(&key.as_str()))
            {
                return Err(invalid("Preset actions accept pane and name"));
            }
            let name = string(params, "name", "")?;
            if !valid_name(name) {
                return Err(invalid(
                    "Preset names must be 1..64 bytes, trimmed, with no control characters",
                ));
            }
            let presets = saved.presets.entry(pane.to_owned()).or_default();
            match action {
                "preset_save" => {
                    if presets.len() >= MAX_PRESETS && !presets.contains_key(name) {
                        return Err(invalid("At most 32 presets per pane kind"));
                    }
                    presets.insert(name.to_owned(), layout.clone());
                }
                "preset_apply" => {
                    layout = presets.get(name).cloned().ok_or_else(|| {
                        error(
                            "viewport_overlay_preset_missing",
                            "No overlay preset has that name",
                        )
                    })?;
                    saved.panes.insert(pane.to_owned(), layout.clone());
                }
                _ => {
                    if presets.remove(name).is_none() {
                        return Err(error(
                            "viewport_overlay_preset_missing",
                            "No overlay preset has that name",
                        ));
                    }
                }
            }
        }
        _ => return Err(invalid("Unknown overlay action")),
    }
    if saved != before || action == "reset" {
        write(world, &saved)?;
    }
    if let Some(lasso) = selection {
        world.insert_resource(crate::selection::SelectionShape { lasso });
    }
    let presets: Vec<&str> = saved
        .presets
        .get(pane)
        .map(|p| p.keys().map(String::as_str).collect())
        .unwrap_or_default();
    Ok(json!({"pane":pane, "groups":layout, "presets":presets,
        "selection":if crate::selection::SelectionShape::lasso_on(world) { "lasso" } else { "box" }}))
}

/// The overlay agent surface, with the same operations as its keyboard menu.
pub fn methods() -> Vec<(regia_agent::schema::MethodSchema, Handler)> {
    vec![(regia_agent::schema::VIEWPORT_OVERLAYS, apply as Handler)]
}

fn group_controls(
    ui: &mut egui::Ui,
    world: &mut World,
    group: Group,
    pane: &str,
    pending: &mut Vec<Value>,
    controls: &mut impl FnMut(&mut egui::Ui, &mut World, Group),
) {
    if group == Group::Select {
        let mut lasso = crate::selection::SelectionShape::lasso_on(world);
        let before = lasso;
        ui.selectable_value(&mut lasso, false, tr!("ed-viewport-overlays-box", "Box"));
        ui.selectable_value(&mut lasso, true, tr!("ed-viewport-overlays-lasso", "Lasso"));
        if lasso != before {
            pending.push(json!({"action":"set", "pane":pane, "selection":if lasso {"lasso"} else {"box"}}));
        }
    } else {
        controls(ui, world, group);
    }
}

fn layout_controls(ui: &mut egui::Ui, pane: &str, group: Group, state: &Overlay, pending: &mut Vec<Value>) {
    let mut next = state.clone();
    ui.checkbox(
        &mut next.collapsed,
        tr!("ed-viewport-overlays-collapse-to-icons", "Collapse to icons"),
    );
    ui.checkbox(
        &mut next.vertical,
        tr!("ed-viewport-overlays-vertical", "Vertical"),
    );
    egui::ComboBox::from_id_salt("overlay-edge")
        .selected_text(tr!(
            "ed-viewport-overlays-dock",
            "Dock: { $name }",
            name = next.dock.name()
        ))
        .show_ui(ui, |ui| {
            for edge in Dock::ALL {
                ui.selectable_value(&mut next.dock, edge, edge.name());
            }
        });
    for (axis, label) in [
        (0, "Overlay horizontal position"),
        (1, "Overlay vertical position"),
    ] {
        ui.add(egui::Slider::new(&mut next.position[axis], 0.0..=1.0).text(label));
    }
    if &next != state {
        pending.push(
            json!({"action":"set", "pane":pane, "group":group.key(), "dock":next.dock,
            "position":next.position, "collapsed":next.collapsed, "vertical":next.vertical}),
        );
    }
    if ui
        .button(tr!("ed-viewport-overlays-reset-overlay", "Reset overlay"))
        .clicked()
    {
        pending.push(json!({"action":"reset", "pane":pane, "group":group.key()}));
    }
}

// Keep the parent open independently of the combo-box popup inside it. A root menu
// backed by egui's single popup-memory slot would disappear when a combo opens.
fn overlay_menu(ui: &mut egui::Ui, label: &str, contents: impl FnOnce(&mut egui::Ui)) -> egui::Response {
    // One line: a label never breaks inside its own button (the brand's wider font broke
    // "Overlays" in two at the pane's corner, ADR-8679).
    let response = ui.add(egui::Button::new(label).wrap_mode(egui::TextWrapMode::Extend));
    let open_id = response.id.with("overlay-menu-open");
    let frame_id = response.id.with("overlay-menu-frame");
    let frame = ui.ctx().cumulative_frame_nr();
    let mut open = ui.ctx().data(|d| d.get_temp::<bool>(open_id)).unwrap_or(false);
    if response.clicked() && ui.ctx().data(|d| d.get_temp::<u64>(frame_id)) != Some(frame) {
        open = !open;
        ui.ctx().data_mut(|d| d.insert_temp(frame_id, frame));
    }
    egui::Popup::menu(&response)
        .open_bool(&mut open)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .show(contents);
    ui.ctx().data_mut(|d| d.insert_temp(open_id, open));
    response
}

fn normalized_position(rect: egui::Rect, size: egui::Vec2, pos: egui::Pos2) -> [f32; 2] {
    let free = (rect.size() - size).max(egui::Vec2::splat(1.0));
    let relative = (pos - rect.min) / free;
    [relative.x.clamp(0.0, 1.0), relative.y.clamp(0.0, 1.0)]
}

fn position(rect: egui::Rect, size: egui::Vec2, state: &Overlay) -> egui::Pos2 {
    let free = (rect.size() - size).max(egui::Vec2::ZERO);
    let mut pos = rect.min + free * egui::vec2(state.position[0], state.position[1]);
    match state.dock {
        Dock::Top => pos.y = rect.min.y,
        Dock::Bottom => pos.y = rect.min.y + free.y,
        Dock::Left => pos.x = rect.min.x,
        Dock::Right => pos.x = rect.min.x + free.x,
        Dock::Floating => {}
    }
    pos
}

/// The egui temp-data key of the origin of a secondary or middle press that landed on an
/// overlay group.
fn camera_press_id() -> egui::Id {
    egui::Id::new("viewport-overlays-camera-press")
}

/// Whether a secondary or middle drag that began on an overlay group inside `pane_rect` is
/// held. The press went to the group's area (egui hit-tests it against the previous pass, where
/// the group was drawn), so the pane's own response never reports the drag; the pane camera
/// then reads the buttons and the pointer motion from the input. Forgets the press once both
/// buttons are up.
pub(crate) fn camera_drag_through(ctx: &egui::Context, pane_rect: egui::Rect) -> bool {
    let held = ctx.input(|input| {
        input.pointer.button_down(egui::PointerButton::Secondary)
            || input.pointer.button_down(egui::PointerButton::Middle)
    });
    let origin = ctx.data(|d| d.get_temp::<egui::Pos2>(camera_press_id()));
    if !held {
        if origin.is_some() {
            ctx.data_mut(|d| d.remove::<egui::Pos2>(camera_press_id()));
        }
        return false;
    }
    origin.is_some_and(|origin| pane_rect.contains(origin))
}

/// Group widths are points at egui's stock text size; larger text widens them so a control still
/// fits its group (text scale 2: "Pivot: Median point" in Transform, ADR-8679).
fn text_scale(style: &egui::Style) -> f32 {
    let body = |styles: &std::collections::BTreeMap<egui::TextStyle, egui::FontId>| {
        styles.get(&egui::TextStyle::Body).map_or(0.0, |font| font.size)
    };
    let stock = body(&egui::style::default_text_styles());
    if stock > 0.0 {
        (body(&style.text_styles) / stock).max(1.0)
    } else {
        1.0
    }
}

/// The most button padding and row gap (points) a floating toolbar uses.
const OVERLAY_BUTTON_PADDING: egui::Vec2 = egui::vec2(4.0, 1.0);
const OVERLAY_ROW_GAP: f32 = 3.0;

/// `style` with the spacing of the floating toolbars. They lie over the scene, so they are denser
/// than a panel: roomier buttons wrap into more rows and hide more of the picture.
fn overlay_style(style: &egui::Style) -> egui::Style {
    let mut style = style.clone();
    let spacing = &mut style.spacing;
    spacing.button_padding = spacing.button_padding.min(OVERLAY_BUTTON_PADDING);
    spacing.item_spacing.y = spacing.item_spacing.y.min(OVERLAY_ROW_GAP);
    style
}

/// The width an expanded horizontal `group` gives its controls under `style`: the group's width
/// at that text size less the 16 points of its frame.
#[cfg(test)]
pub(crate) fn row_width(group: Group, style: &egui::Style) -> f32 {
    (text_scale(style) * group.width() - 16.0).max(4.0)
}

/// What an overlay drawn over a pane belongs to, back to front.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PaneStack {
    /// Overlays extensions add.
    Extensions,
    /// The editor's own groups and the Overlays menu.
    Groups,
}

impl PaneStack {
    const ALL: [Self; 2] = [Self::Extensions, Self::Groups];

    /// The empty layer the docked panes' overlays of this stack sit on.
    fn base(self) -> egui::LayerId {
        let key = match self {
            Self::Extensions => "regia_editor::viewport_overlays::extensions",
            Self::Groups => "regia_editor::viewport_overlays::groups",
        };
        egui::LayerId::new(egui::Order::Middle, egui::Id::new(key))
    }
}

/// Puts the [`PaneStack`] base layers under every window. egui keeps layers of one order in the
/// order they were first seen and only raises areas that open or are pressed, so the bases, which
/// do neither, stay lowest when this runs before the first window of a context is drawn.
pub(crate) fn reserve_layers(ctx: &egui::Context) {
    ctx.memory_mut(|memory| {
        for base in PaneStack::ALL.map(PaneStack::base) {
            if !memory.layer_ids().any(|layer| layer == base) {
                memory.areas_mut().move_to_top(base);
            }
        }
    });
}

/// An area drawn over the viewport pane of `ui`: above the pane, below every dialog and floating
/// window, and still there after a click on it, which would raise a plain area over an open
/// dialog. egui draws a sublayer right above its parent, so the parent is a [`reserve_layers`]
/// base for a docked pane and the pane's own window for a floating one. Call once per pass.
pub(crate) fn pane_area(ui: &egui::Ui, stack: PaneStack, id: egui::Id) -> egui::Area {
    let ctx = ui.ctx();
    let host = ui.layer_id();
    let parent = if host.order < egui::Order::Middle {
        reserve_layers(ctx);
        stack.base()
    } else {
        host
    };
    ctx.set_sublayer(parent, egui::LayerId::new(parent.order, id));
    egui::Area::new(id).order(parent.order)
}

/// Whether `layer` was placed by [`pane_area`] this pass: a toolbar over a pane, not a window.
pub(crate) fn is_pane_layer(ctx: &egui::Context, layer: egui::LayerId) -> bool {
    ctx.memory(|memory| memory.areas().parent_layer(layer).is_some())
}

/// Whether an expanded `group` is wider than the pane and folds into its header menu.
fn too_wide(group: Group, state: &Overlay, text_scale: f32, rect: egui::Rect) -> bool {
    let authored = if state.vertical { 240.0 } else { group.width() };
    !state.collapsed && authored * text_scale > rect.width()
}

/// One default top-edge group after [`pack_top_groups`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct PackedGroup {
    /// Top-left inside the pane.
    pub pos: egui::Pos2,
    /// Size the group is drawn at.
    pub size: egui::Vec2,
    /// Draw the header only. The saved collapsed flag is left unchanged.
    pub header_only: bool,
}

/// One slot per overlay group, in the order the sizes were given to [`pack_top_groups`].
pub(crate) type PackedGroups = [Option<PackedGroup>; Group::ALL.len()];

/// Packs default top-edge groups into rows that do not overlap each other or `reserved`.
///
/// Expanded sizes are used when every one fits inside `rect` without crossing `reserved`.
/// Otherwise the header sizes are used. A group that still does not fit is `None` and is not
/// drawn this pass.
///
/// Slot `i` of the result belongs to size `i`; slots past the sizes given are `None`. Every pane
/// packs on every egui pass, so the result is a fixed array and nothing here allocates.
pub(crate) fn pack_top_groups(
    rect: egui::Rect,
    margin: f32,
    expanded: &[egui::Vec2],
    header: &[egui::Vec2],
    reserved: egui::Rect,
) -> PackedGroups {
    let count = expanded.len().min(header.len()).min(Group::ALL.len());
    let expanded = &expanded[..count];
    let header = &header[..count];
    if let Some(placed) = try_pack(rect, margin, expanded, reserved, false) {
        return placed;
    }
    if let Some(placed) = try_pack(rect, margin, header, reserved, true) {
        return placed;
    }
    let above = egui::Rect::from_min_max(rect.min, egui::pos2(rect.max.x, reserved.min.y - margin));
    if above.height() > 8.0
        && let Some(placed) = try_pack(above, margin, header, egui::Rect::NOTHING, true)
    {
        return placed;
    }
    let beside = egui::Rect::from_min_max(
        rect.min,
        egui::pos2((reserved.min.x - margin).max(rect.min.x), rect.max.y),
    );
    if beside.width() > 8.0
        && let Some(placed) = try_pack(beside, margin, header, egui::Rect::NOTHING, true)
    {
        return placed;
    }
    greedy_partial(rect, margin, header, reserved)
}

fn try_pack(
    rect: egui::Rect,
    margin: f32,
    sizes: &[egui::Vec2],
    reserved: egui::Rect,
    header_only: bool,
) -> Option<PackedGroups> {
    let mut out: PackedGroups = [None; Group::ALL.len()];
    let mut flow = rect.min;
    let mut row_height = 0.0_f32;
    for (index, size) in sizes.iter().enumerate() {
        if size.x > rect.width() + 0.5 || size.y > rect.height() + 0.5 {
            return None;
        }
        if flow.x > rect.min.x + 0.5 && flow.x + size.x > rect.max.x + 0.5 {
            flow.x = rect.min.x;
            flow.y += row_height + margin;
            row_height = 0.0;
        }
        if flow.y + size.y > rect.max.y + 0.5 {
            return None;
        }
        let candidate = egui::Rect::from_min_size(flow, *size);
        if !fits_pack(rect, reserved, &out, candidate) {
            return None;
        }
        out[index] = Some(PackedGroup {
            pos: flow,
            size: *size,
            header_only,
        });
        flow.x += size.x + margin;
        row_height = row_height.max(size.y);
    }
    Some(out)
}

fn greedy_partial(rect: egui::Rect, margin: f32, sizes: &[egui::Vec2], reserved: egui::Rect) -> PackedGroups {
    let mut out: PackedGroups = [None; Group::ALL.len()];
    let mut flow = rect.min;
    let mut row_height = 0.0_f32;
    for (index, size) in sizes.iter().enumerate() {
        let mut at = flow;
        let wrapped = at.x > rect.min.x + 0.5 && at.x + size.x > rect.max.x + 0.5;
        if wrapped {
            at.x = rect.min.x;
            at.y += row_height + margin;
        }
        let candidate = egui::Rect::from_min_size(at, *size);
        if fits_pack(rect, reserved, &out, candidate) {
            out[index] = Some(PackedGroup {
                pos: at,
                size: *size,
                header_only: true,
            });
            flow = egui::pos2(at.x + size.x + margin, at.y);
            row_height = if wrapped { size.y } else { row_height.max(size.y) };
        }
    }
    out
}

fn fits_pack(rect: egui::Rect, reserved: egui::Rect, placed: &PackedGroups, candidate: egui::Rect) -> bool {
    candidate.min.x >= rect.min.x - 0.5
        && candidate.min.y >= rect.min.y - 0.5
        && candidate.max.x <= rect.max.x + 0.5
        && candidate.max.y <= rect.max.y + 0.5
        && !rects_overlap(candidate, reserved)
        && placed
            .iter()
            .flatten()
            .all(|prev| !rects_overlap(candidate, egui::Rect::from_min_size(prev.pos, prev.size)))
}

fn rects_overlap(a: egui::Rect, b: egui::Rect) -> bool {
    let hit = a.intersect(b);
    hit.width() > 1.0 && hit.height() > 1.0
}

/// Draws independent groups over `pane_rect`; never advances `ui`'s cursor. When `game_view` is
/// set, the six floating/docked overlay groups stay hidden while the corner Overlays recovery menu
/// remains reachable (ADR-13681).
#[tracing::instrument(skip_all, name = "viewport_overlays")]
pub(crate) fn show(
    ui: &mut egui::Ui,
    world: &mut World,
    instance: Option<u64>,
    kind: ViewKind,
    pane_rect: egui::Rect,
    game_view: bool,
    mut controls: impl FnMut(&mut egui::Ui, &mut World, Group),
) {
    let pane = kind.name();
    let id = ui.id().with(("viewport-overlays", instance, pane));
    let ctx = ui.ctx().clone();
    let frame = ctx.cumulative_frame_nr();
    let frame_id = id.with("applied-frame");
    let first_pass = ctx.data(|d| d.get_temp::<u64>(frame_id)) != Some(frame);
    let saved = read(world);
    let saved_error = saved.as_ref().err().map(|e| e.message.clone());
    let saved = saved.unwrap_or_default();
    // The draw only reads the layout: borrow the saved one, or one shared default, instead of
    // copying a map of owned keys for every pane every frame.
    static DEFAULT_LAYOUT: std::sync::LazyLock<Layout> = std::sync::LazyLock::new(default_layout);
    let layout: &Layout = saved.panes.get(pane).unwrap_or(&DEFAULT_LAYOUT);
    let mut pending = Vec::new();
    let margin = ui.spacing().item_spacing.x;
    let rect = pane_rect.shrink(margin);
    if rect.width() < 20.0 || rect.height() < 20.0 {
        return;
    }
    // Orbit and pan are secondary and middle drags on the pane image, which is
    // already drawn under these areas. While either button is down the
    // chrome stays out of the hit test so the drag reaches the camera (a small
    // instance pane is otherwise covered by the expanded groups).
    //
    // egui hit-tests a press against the previous pass's widgets, where a group still
    // covered the pane, so the pane never becomes the drag's widget. A press that lands
    // on a group is recorded here and the pane camera takes the pointer motion itself
    // ([`camera_drag_through`]).
    let press_on_group = ctx
        .input(|input| {
            let pointer = &input.pointer;
            (pointer.button_pressed(egui::PointerButton::Secondary)
                || pointer.button_pressed(egui::PointerButton::Middle))
            .then(|| pointer.press_origin())
            .flatten()
        })
        .filter(|origin| {
            pane_rect.contains(*origin)
                && ctx
                    .layer_id_at(*origin)
                    .is_some_and(|layer| Group::ALL.iter().any(|group| layer.id == id.with(group.key())))
        });
    if let Some(origin) = press_on_group {
        ctx.data_mut(|d| d.insert_temp(camera_press_id(), origin));
    }
    let camera_gesture = ctx.input(|input| {
        let pointer = &input.pointer;
        pointer.button_down(egui::PointerButton::Secondary)
            || pointer.button_released(egui::PointerButton::Secondary)
            || pointer.button_down(egui::PointerButton::Middle)
            || pointer.button_released(egui::PointerButton::Middle)
    });
    if camera_gesture {
        return;
    }
    let text_scale = text_scale(ui.style());
    let overlay_style = std::sync::Arc::new(overlay_style(ui.style()));
    let header_h = ui.spacing().interact_size.y + 16.0;
    let menu_size_id = id.with("menu-size");
    let menu_size = ctx
        .data(|d| d.get_temp::<egui::Vec2>(menu_size_id))
        .unwrap_or(egui::vec2(90.0, 30.0))
        .min(rect.size());
    let reserved = egui::Rect::from_min_size(rect.max - menu_size, menu_size);
    // The groups sharing the top row, packed at the front of fixed arrays. `flow_slot[i]` is
    // where `Group::ALL[i]` sits in them.
    let mut flow_slot = [None; Group::ALL.len()];
    let mut flow_expanded = [egui::Vec2::ZERO; Group::ALL.len()];
    let mut flow_header = [egui::Vec2::ZERO; Group::ALL.len()];
    let mut flow_count = 0;
    if !game_view {
        for (index, group) in Group::ALL.into_iter().enumerate() {
            let Some(state) = layout.get(group.key()) else {
                continue;
            };
            // Only the untouched top edge shares a row. A dragged or docked group keeps its own place.
            if state.dock != Dock::Top || state.position != [0.0, 0.0] {
                continue;
            }
            let header = egui::vec2(
                (HEADER_WIDTH * text_scale).clamp(20.0, rect.width().max(20.0)),
                header_h.clamp(1.0, rect.height().max(1.0)),
            );
            let expanded = if state.collapsed || too_wide(group, state, text_scale, rect) {
                header
            } else {
                let authored = text_scale * if state.vertical { 240.0 } else { group.width() };
                let estimate = egui::vec2(
                    authored.clamp(20.0, rect.width().max(20.0)),
                    header_h.clamp(1.0, rect.height().max(1.0)),
                );
                ctx.data(|d| d.get_temp::<egui::Vec2>(id.with(group.key()).with("expanded-size")))
                    .unwrap_or(estimate)
                    .min(rect.size())
                    .max(egui::vec2(20.0, 1.0))
            };
            flow_slot[index] = Some(flow_count);
            flow_expanded[flow_count] = expanded.min(rect.size());
            flow_header[flow_count] = header;
            flow_count += 1;
        }
    }
    let packed = pack_top_groups(
        rect,
        margin,
        &flow_expanded[..flow_count],
        &flow_header[..flow_count],
        reserved,
    );
    if !game_view {
        for (index, group) in Group::ALL.into_iter().enumerate() {
            let Some(state) = layout.get(group.key()) else {
                continue;
            };
            let area_id = id.with(group.key());
            let default_top = state.dock == Dock::Top && state.position == [0.0, 0.0];
            let pack = flow_slot[index].and_then(|slot: usize| packed[slot]);
            // No free rectangle left: skip the group this pass rather than stack it on another.
            if default_top && pack.is_none() {
                continue;
            }
            let folds = too_wide(group, state, text_scale, rect);
            let size_id = area_id.with("measured-size");
            let presentation_id = area_id.with("presentation");
            let presentation = (folds, state.collapsed, state.vertical);
            if ctx.data(|d| d.get_temp::<(bool, bool, bool)>(presentation_id)) != Some(presentation) {
                ctx.data_mut(|d| {
                    d.remove::<egui::Vec2>(size_id);
                    d.insert_temp(presentation_id, presentation);
                });
            }
            let measured = ctx.data(|d| d.get_temp::<egui::Vec2>(size_id));
            let (pos, width, draw_collapsed, drawn) = if let Some(pack) = pack {
                (
                    pack.pos,
                    pack.size.x.max(20.0),
                    state.collapsed || folds || pack.header_only,
                    pack.size,
                )
            } else {
                let width = text_scale
                    * if state.collapsed || folds {
                        HEADER_WIDTH
                    } else if state.vertical {
                        240.0
                    } else {
                        group.width()
                    };
                let width = width.min(rect.width()).max(20.0);
                let size = measured.unwrap_or(egui::vec2(width, header_h)).min(rect.size());
                let mut pos = position(rect, size, state);
                let free = (rect.size() - size).max(egui::Vec2::ZERO);
                pos.x = pos.x.clamp(rect.min.x, rect.min.x + free.x);
                pos.y = pos.y.clamp(rect.min.y, rect.min.y + free.y);
                (pos, width, state.collapsed || folds, size)
            };
            // Header-only for lack of room: the saved layout stays expanded, and the glyph menu
            // holds every control.
            let overflow = draw_collapsed && !state.collapsed;
            let shown = pane_area(ui, PaneStack::Groups, area_id)
                .fixed_pos(pos)
                .default_size(egui::vec2(width, 32.0))
                .constrain_to(rect)
                .movable(false)
                .fade_in(false)
                .show(&ctx, |ui| {
                    ui.set_style(std::sync::Arc::clone(&overlay_style));
                    ui.set_width(width);
                    ui.set_clip_rect(rect);
                    // A named toolbar for screen readers: a reader announces the group as focus enters
                    // it, and its controls are told apart from same-named ones elsewhere (the Tools
                    // group's button and the Tools menu; ADR-13109).
                    crate::a11y_bridge::region_lazy(ui, egui::accesskit::Role::Toolbar, || {
                        tr!(
                            "ed-viewport-overlays-overlay",
                            "{ $label } overlay",
                            label = group.label()
                        )
                    });
                    egui::Frame::popup(ui.style()).show(ui, |ui| {
                        ui.set_width((width - 16.0).max(4.0));
                        ui.horizontal(|ui| {
                            // The grip is outside the scroll area: dragging it must move the group,
                            // never scroll the group's content. It senses drags but takes no keyboard
                            // focus: Tab would stop on a control the keyboard cannot operate, and the
                            // keyboard moves the group through the Layout menu (ADR-13109).
                            let drag = ui
                                .add(egui::Label::new("::").sense(egui::Sense::DRAG))
                                .on_hover_ui(|ui| {
                                    ui.label(tr!(
                                        "ed-viewport-overlays-drag-overlay-keyboard-overlays-layout",
                                        "Drag { $label } overlay; keyboard: Overlays → { $label } → Layout",
                                        label = group.label()
                                    ));
                                });
                            crate::a11y_bridge::name_node_lazy(&drag, || {
                                tr!(
                                    "ed-viewport-overlays-drag-name",
                                    "Drag { $label } overlay",
                                    label = group.label()
                                )
                            });
                            if drag.dragged() && first_pass {
                                pending.push(
                                json!({"action":"set", "pane":pane, "group":group.key(), "dock":"floating",
                                "position":normalized_position(rect, drawn, pos + drag.drag_delta())}),
                            );
                            }
                            let button_label = if overflow {
                                tr!(
                                    "ed-viewport-overlays-overflow-button",
                                    "{ $glyph } …",
                                    glyph = group.glyph()
                                )
                            } else {
                                group.glyph().to_owned()
                            };
                            let menu = overlay_menu(ui, &button_label, |ui| {
                                ui.menu_button(tr!("ed-viewport-overlays-layout", "Layout"), |ui| {
                                    layout_controls(ui, pane, group, state, &mut pending)
                                });
                                ui.separator();
                                egui::ScrollArea::both()
                                    .max_height(rect.height() * 0.7)
                                    .show(ui, |ui| {
                                        ui.vertical(|ui| {
                                            group_controls(
                                                ui,
                                                world,
                                                group,
                                                pane,
                                                &mut pending,
                                                &mut controls,
                                            );
                                        });
                                    });
                            });
                            crate::a11y_bridge::name_node_lazy(&menu, || {
                                if overflow {
                                    tr!(
                                        "ed-viewport-overlays-overflow-name",
                                        "{ $label } overflow",
                                        label = group.label()
                                    )
                                } else {
                                    tr!(
                                        "ed-viewport-overlays-group-name",
                                        "{ $label } overlay",
                                        label = group.label()
                                    )
                                }
                            });
                            menu.on_hover_ui(|ui| {
                                ui.label(tr!(
                                    "ed-viewport-overlays-overlay",
                                    "{ $label } overlay",
                                    label = group.label()
                                ));
                            });
                        });
                        // A scroll area must be a separate vertical child: inside a wrapped
                        // header row its painted controls can extend beyond the frame response.
                        if !draw_collapsed {
                            // The area's content is laid out in last frame's size, so the scroll area
                            // would never grow past it (egui falls back to its 64-point minimum): it
                            // grows to its content up to the cap instead, and wrapped rows of larger
                            // or wider text are not cut off (ADR-8679).
                            let max_height = (rect.height() - 72.0).max(16.0);
                            egui::ScrollArea::both()
                                .id_salt("overlay-content")
                                .max_width(ui.available_width().max(20.0))
                                .max_height(max_height)
                                .min_scrolled_height(max_height)
                                .show(ui, |ui| {
                                    let draw = |ui: &mut egui::Ui| {
                                        group_controls(ui, world, group, pane, &mut pending, &mut controls)
                                    };
                                    if state.vertical {
                                        ui.vertical(draw);
                                    } else {
                                        ui.horizontal_wrapped(draw);
                                    }
                                });
                        }
                    });
                });
            if measured.is_none() {
                // Areas measure invisibly on their first pass. Redraw in this frame so the
                // toolbar is visible and usable immediately, including after a view-kind switch.
                ctx.request_discard("Measure viewport overlays");
            }
            // A header-only pass must not replace the expanded measurement, or the next frame
            // would think the expanded group fits and the two modes would alternate.
            if !draw_collapsed {
                ctx.data_mut(|d| d.insert_temp(area_id.with("expanded-size"), shown.response.rect.size()));
            }
            ctx.data_mut(|d| d.insert_temp(size_id, shown.response.rect.size()));
        }
    }
    // Always present, including collapsed and off-edge layouts. It is on a separate layer
    // drawn last so other groups cannot cover the keyboard recovery menu.
    // In the pane's bottom-right corner by its measured size (90 x 30 points until measured),
    // so a wider font or a larger text scale keeps it whole inside the pane (ADR-8679).
    let menu = pane_area(ui, PaneStack::Groups, id.with("menu"))
        .fixed_pos(rect.max - menu_size)
        .constrain_to(rect)
        .movable(false)
        .fade_in(false)
        .show(&ctx, |ui| {
            egui::Frame::popup(ui.style()).show(ui, |ui| {
                overlay_menu(ui, &tr!("ed-viewport-overlays-overlays", "Overlays"), |ui| {
                    egui::ScrollArea::both()
                        .max_height((rect.height() - 20.0).max(100.0))
                        .max_width(rect.width().max(160.0))
                        .show(ui, |ui| {
                            if let Some(error) = &saved_error {
                                ui.label(error);
                            }
                            for group in Group::ALL {
                                ui.menu_button(group.label(), |ui| {
                                    if let Some(state) = layout.get(group.key()) {
                                        ui.menu_button(tr!("ed-viewport-overlays-layout", "Layout"), |ui| {
                                            layout_controls(ui, pane, group, state, &mut pending)
                                        });
                                    }
                                    ui.separator();
                                    egui::ScrollArea::both()
                                        .max_height(rect.height() * 0.7)
                                        .show(ui, |ui| {
                                            group_controls(
                                                ui,
                                                world,
                                                group,
                                                pane,
                                                &mut pending,
                                                &mut controls,
                                            );
                                        });
                                });
                            }
                            ui.separator();
                            let name_id = id.with("preset-name");
                            let mut name = ctx.data(|d| d.get_temp::<String>(name_id)).unwrap_or_default();
                            let response = ui.add(crate::controls::floor_text_line(ui, &mut name));
                            crate::a11y_bridge::name_node(&response, "Overlay preset name");
                            ctx.data_mut(|d| d.insert_temp(name_id, name.clone()));
                            if ui
                                .add_enabled(
                                    valid_name(&name),
                                    egui::Button::new(tr!(
                                        "ed-viewport-overlays-save-overlay-preset",
                                        "Save overlay preset"
                                    )),
                                )
                                .clicked()
                            {
                                pending.push(json!({"action":"preset_save", "pane":pane, "name":name}));
                            }
                            if let Some(presets) = saved.presets.get(pane) {
                                for name in presets.keys() {
                                    ui.menu_button(name, |ui| {
                                        if ui
                                            .button(tr!(
                                                "ed-viewport-overlays-apply-overlay-preset",
                                                "Apply overlay preset"
                                            ))
                                            .clicked()
                                        {
                                            pending.push(
                                                json!({"action":"preset_apply", "pane":pane, "name":name}),
                                            );
                                        }
                                        if ui
                                            .button(tr!(
                                                "ed-viewport-overlays-delete-overlay-preset",
                                                "Delete overlay preset"
                                            ))
                                            .clicked()
                                        {
                                            pending.push(
                                                json!({"action":"preset_delete", "pane":pane, "name":name}),
                                            );
                                        }
                                    });
                                }
                            }
                            if ui
                                .button(tr!(
                                    "ed-viewport-overlays-reset-overlay-layout",
                                    "Reset overlay layout"
                                ))
                                .clicked()
                            {
                                pending.push(json!({"action":"reset", "pane":pane}));
                            }
                            if let Some(message) = ctx.data(|d| d.get_temp::<String>(id.with("error"))) {
                                ui.label(message);
                            }
                        });
                });
            });
        });
    // Keep the recovery menu above sibling groups while its pane's parent layer
    // still determines the relationship to floating editor windows.
    ctx.move_to_top(menu.response.layer_id);
    let measured_menu = menu.response.rect.size();
    let stored_menu = ctx.data(|d| d.get_temp::<egui::Vec2>(menu_size_id));
    if stored_menu != Some(measured_menu) {
        ctx.data_mut(|d| d.insert_temp(menu_size_id, measured_menu));
    }
    // Only a missing or moved size costs a second pass: a size that wobbles by a fraction of a
    // point between passes would otherwise discard every frame and keep the editor drawing at
    // full rate (ADR-10809).
    if needs_remeasure(stored_menu, measured_menu) {
        ctx.request_discard("Measure the viewport overlays menu");
    }
    if first_pass && !pending.is_empty() {
        for params in pending {
            match apply(world, &params) {
                Ok(_) => {
                    ctx.data_mut(|d| d.remove::<String>(id.with("error")));
                }
                Err(error) => {
                    tracing::warn!(target: "regia_editor", "overlay operation: {}", error.message);
                    ctx.data_mut(|d| d.insert_temp(id.with("error"), error.message));
                }
            }
        }
        ctx.data_mut(|d| d.insert_temp(frame_id, frame));
        ctx.request_repaint();
    }
}

/// Whether a measured overlay size needs another layout pass: nothing is stored yet, or it moved
/// by more than a point on either axis from the stored size (ADR-10809).
fn needs_remeasure(stored: Option<egui::Vec2>, measured: egui::Vec2) -> bool {
    stored.is_none_or(|stored| {
        let delta = (stored - measured).abs();
        delta.x > 1.0 || delta.y > 1.0
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The floating toolbars are denser than a panel, and a preference that is denser still stays.
    #[test]
    fn overlay_style_caps_the_spacing() {
        let mut style = egui::Style::default();
        style.spacing.button_padding = egui::vec2(8.0, 3.0);
        style.spacing.item_spacing = egui::vec2(8.0, 5.0);
        let capped = overlay_style(&style);
        assert_eq!(capped.spacing.button_padding, egui::vec2(4.0, 1.0));
        assert_eq!(capped.spacing.item_spacing, egui::vec2(8.0, 3.0));
        style.spacing.button_padding = egui::vec2(2.0, 0.0);
        style.spacing.item_spacing.y = 1.0;
        assert_eq!(overlay_style(&style).spacing, style.spacing);
    }

    /// ADR-10809: the overlays menu asks egui for a second pass only while its size is unknown or
    /// has moved by more than a point; sub-point wobble never discards.
    #[test]
    fn menu_remeasures_only_a_missing_or_moved_size() {
        let size = egui::vec2(90.0, 30.0);
        assert!(needs_remeasure(None, size), "first measure");
        assert!(!needs_remeasure(Some(size), size), "same size");
        assert!(
            !needs_remeasure(Some(size), size + egui::vec2(0.6, -0.4)),
            "sub-point wobble"
        );
        assert!(needs_remeasure(Some(size), size + egui::vec2(1.5, 0.0)), "wider");
        assert!(
            needs_remeasure(Some(size), size - egui::vec2(0.0, 4.0)),
            "shorter"
        );
    }

    #[test]
    fn unchanged_preferences_reuse_the_parsed_layout() {
        let root = regia_test_utils::unique_temp_dir("overlay-cache");
        let mut world = World::new();
        world.insert_resource(crate::editor_prefs::EditorConfigPaths::at(&root));
        let first = read(&mut world).expect("defaults");
        let second = read(&mut world).expect("cached defaults");
        assert!(Arc::ptr_eq(&first, &second));
        apply(
            &mut world,
            &json!({"action":"set", "group":"snap", "collapsed":true}),
        )
        .expect("set");
        let changed = read(&mut world).expect("changed");
        assert!(!Arc::ptr_eq(&first, &changed));
        assert!(changed.panes["perspective"]["snap"].collapsed);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn edge_positions_and_normalized_drags_remain_inside_the_pane() {
        let rect = egui::Rect::from_min_size(egui::pos2(40.0, 70.0), egui::vec2(300.0, 200.0));
        for size in [egui::vec2(100.0, 50.0), rect.size()] {
            for dock in Dock::ALL {
                for fraction in [0.0, 0.3, 1.0] {
                    let state = Overlay {
                        dock,
                        position: [fraction, fraction],
                        ..Default::default()
                    };
                    let pos = position(rect, size, &state);
                    assert!(rect.contains_rect(egui::Rect::from_min_size(pos, size)));
                    let normalized = normalized_position(rect, size, pos);
                    assert!(
                        normalized
                            .iter()
                            .all(|v| v.is_finite() && (0.0..=1.0).contains(v))
                    );
                    let floating = Overlay {
                        dock: Dock::Floating,
                        position: normalized,
                        ..Default::default()
                    };
                    assert!(position(rect, size, &floating).distance(pos) < 0.001);
                }
            }
        }
        assert_eq!(
            normalized_position(rect, rect.size(), rect.min - egui::vec2(10.0, 10.0)),
            [0.0, 0.0]
        );
    }

    fn rects_of(packed: &[Option<PackedGroup>]) -> Vec<egui::Rect> {
        packed
            .iter()
            .flatten()
            .map(|group| egui::Rect::from_min_size(group.pos, group.size))
            .collect()
    }

    fn assert_separated(rects: &[egui::Rect]) {
        for (i, a) in rects.iter().enumerate() {
            for b in &rects[i + 1..] {
                let hit = a.intersect(*b);
                assert!(hit.width() <= 1.0 || hit.height() <= 1.0, "{a:?} overlaps {b:?}");
            }
        }
    }

    #[test]
    fn default_top_groups_fall_back_to_headers_instead_of_overlapping() {
        assert_eq!(HEADER_WIDTH, 72.0);
        assert_eq!(crate::window_state::min_inner_logical(), (904, 240));
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(570.0, 100.0));
        let menu = egui::Rect::from_min_size(egui::pos2(480.0, 70.0), egui::vec2(90.0, 30.0));
        let expanded = vec![egui::vec2(400.0, 80.0); 6];
        let header = vec![egui::vec2(HEADER_WIDTH, 40.0); 6];
        let packed = pack_top_groups(rect, 8.0, &expanded, &header, menu);
        assert!(
            packed
                .iter()
                .all(|group| group.is_some_and(|group| group.header_only))
        );
        let mut rects = rects_of(&packed);
        rects.push(menu);
        assert_separated(&rects);

        let wide = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1600.0, 900.0));
        let small = vec![egui::vec2(120.0, 32.0); 6];
        let open = pack_top_groups(wide, 8.0, &small, &header, egui::Rect::NOTHING);
        assert!(
            open.iter()
                .all(|group| group.is_some_and(|group| !group.header_only))
        );
        assert_separated(&rects_of(&open));
    }
}
