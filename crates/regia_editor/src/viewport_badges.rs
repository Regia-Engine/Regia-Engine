// SPDX-License-Identifier: MPL-2.0
//! Viewport pane badges (ADR-7770, parity rows P-078 and P-081): a "Realtime" badge while the
//! viewport renders every frame, which turns it back to rendering on change (the default since
//! ADR-10809; before, the default was realtime and a "Realtime off" badge turned it back on), and a
//! warning badge that lists every pane setting that differs from
//! its default (view mode, quality, exposure, screen percentage, show flags, icons, level of
//! detail) with a reset per setting and "Reset all". A pane that forces one level of detail also
//! shows a badge naming the level (its click returns the pane to automatic). The same model
//! answers `editor.viewport_badges`, and the `editor.set_viewport` pane-display parameters are
//! parsed here. The pane's camera modes (ADR-14911) badge here too: "Following" while the camera
//! follows the selection, a "Rotation locked" warning while orbit and look are off, and the field
//! of view while it differs from the default.

use regia_agent::protocol::RpcError;
use regia_ecs::prelude::World;
use serde_json::{Value, json};

use crate::viewport::ViewportSettings;
use crate::views::{
    IconFilters, IconState, PaneDisplay, PaneLod, ShowFlags, ViewMode, ViewportExposure, ViewportLayout,
    ViewportQuality,
};

/// Every pane setting a badge can list, by stable name and label, in badge order.
pub const SETTINGS: [(&str, &str); 7] = [
    ("view_mode", "View mode"),
    ("quality", "Quality"),
    ("exposure", "Exposure"),
    ("screen_percentage", "Screen percentage"),
    ("show_flags", "Show flags"),
    ("icons", "Icons"),
    ("lod", "Level of detail"),
];

/// The settings of pane `pane` that differ from their defaults, by [`SETTINGS`] name, in
/// [`SETTINGS`] order.
#[must_use]
pub fn changed_settings(layout: &ViewportLayout, pane: usize) -> Vec<&'static str> {
    let display = layout.display(pane);
    let defaults = PaneDisplay::default();
    let show = display.show.without_icon_filter();
    SETTINGS
        .iter()
        .map(|(name, _)| *name)
        .filter(|name| match *name {
            "view_mode" => display.view_mode != defaults.view_mode,
            "quality" => display.quality != ViewportQuality::default(),
            "exposure" => display.exposure != defaults.exposure,
            "screen_percentage" => display.screen_percentage() != defaults.screen_percentage,
            "show_flags" => show != ShowFlags::default(),
            "icons" => display.icons != defaults.icons,
            "lod" => display.lod != defaults.lod,
            _ => false,
        })
        .collect()
}

/// The label of setting `name` ([`SETTINGS`]).
#[must_use]
pub fn label(name: &str) -> &'static str {
    SETTINGS
        .iter()
        .find(|(n, _)| *n == name)
        .map_or("Setting", |(_, label)| label)
}

/// Resets setting `name` of pane `pane` to its default. Returns false for an unknown name.
/// Every setting belongs to the pane (ADR-14089), so other panes keep theirs.
pub fn reset_setting(layout: &mut ViewportLayout, pane: usize, name: &str) -> bool {
    let defaults = PaneDisplay::default();
    let display = layout.display_mut(pane);
    match name {
        "view_mode" => display.view_mode = defaults.view_mode,
        "exposure" => display.exposure = defaults.exposure,
        "screen_percentage" => display.screen_percentage = defaults.screen_percentage,
        "icons" => display.icons = defaults.icons,
        "quality" => display.quality = ViewportQuality::default(),
        "show_flags" => display.show = ShowFlags::default(),
        "lod" => display.lod = defaults.lod,
        _ => return false,
    }
    true
}

/// Resets every changed setting of pane `pane` ("Reset all"). Returns how many were reset.
pub fn reset_all(layout: &mut ViewportLayout, pane: usize) -> usize {
    let changed = changed_settings(layout, pane);
    for name in &changed {
        reset_setting(layout, pane, name);
    }
    changed.len()
}

/// The icon filters as a JSON object of kind switches.
#[must_use]
pub fn icon_filters_json(icons: &IconFilters) -> Value {
    let map: serde_json::Map<String, Value> = IconFilters::KINDS
        .iter()
        .map(|(name, _)| ((*name).to_string(), Value::Bool(icons.kind(name))))
        .collect();
    Value::Object(map)
}

/// The icon filters as a JSON object of kind states (`"shown"`, `"xray"` or `"hidden"`).
#[must_use]
pub fn icon_states_json(icons: &IconFilters) -> Value {
    let map: serde_json::Map<String, Value> = IconFilters::KINDS
        .iter()
        .filter_map(|(name, _)| {
            icons
                .state(name)
                .map(|state| ((*name).to_string(), Value::String(state.name().to_string())))
        })
        .collect();
    Value::Object(map)
}

/// The error for an icon kind name that is not in [`IconFilters::KINDS`].
fn unknown_icon_kind(kind: &str) -> RpcError {
    let names: Vec<&str> = IconFilters::KINDS.iter().map(|(name, _)| *name).collect();
    RpcError::invalid_params(format!("unknown icon kind `{kind}` ({})", names.join(", ")))
}

/// Applies the `editor.set_viewport` pane-display parameters (`view_mode`, `icon_filters`,
/// `icon_states`, `icon_size`, `icon_opacity`, `exposure`, `exposure_ev`, `screen_percentage`, `level_audio`,
/// `level_doppler`, `gizmo_hidden`, `lod`) to pane `pane`. `lod` is `"auto"` or a level index
/// (an integer, or its decimal string) in `0..=`[`PaneLod::MAX_LEVEL`].
///
/// # Errors
///
/// Invalid params for an unknown name or an out-of-range value; nothing changes then.
pub fn apply_display_params(
    layout: &mut ViewportLayout,
    pane: usize,
    params: &Value,
) -> Result<(), RpcError> {
    let mut display = *layout.display(pane);
    if let Some(value) = params.get("view_mode") {
        let name = value
            .as_str()
            .ok_or_else(|| RpcError::invalid_params("`view_mode` must be a string"))?;
        display.view_mode = ViewMode::from_name(name).ok_or_else(|| {
            RpcError::invalid_params(format!(
                "unknown view_mode `{name}` (lit, unlit, wireframe_only, lit_wireframe, lighting_only, \
                 light_complexity, overdraw, matcap, scatter_lod, or a buffer view such as base_color)"
            ))
        })?;
    }
    if let Some(value) = params.get("icon_filters") {
        let object = value
            .as_object()
            .ok_or_else(|| RpcError::invalid_params("`icon_filters` must be an object of kind: bool"))?;
        for (kind, on) in object {
            let on = on
                .as_bool()
                .ok_or_else(|| RpcError::invalid_params(format!("icon_filters.{kind} must be a bool")))?;
            *display
                .icons
                .kind_mut(kind)
                .ok_or_else(|| unknown_icon_kind(kind))? = on;
        }
    }
    if let Some(value) = params.get("icon_states") {
        let object = value.as_object().ok_or_else(|| {
            RpcError::invalid_params(
                "`icon_states` must be an object of kind: \"shown\" | \"xray\" | \"hidden\"",
            )
        })?;
        for (kind, state) in object {
            let state = state.as_str().and_then(IconState::from_name).ok_or_else(|| {
                RpcError::invalid_params(format!(
                    "icon_states.{kind} must be \"shown\", \"xray\" or \"hidden\""
                ))
            })?;
            if !display.icons.set_state(kind, state) {
                return Err(unknown_icon_kind(kind));
            }
        }
    }
    let percent = |name: &str, range: std::ops::RangeInclusive<f64>| -> Result<Option<f64>, RpcError> {
        match params.get(name) {
            None | Some(Value::Null) => Ok(None),
            Some(value) => value
                .as_f64()
                .filter(|v| range.contains(v))
                .map(|v| Some(v.round()))
                .ok_or_else(|| {
                    RpcError::invalid_params(format!(
                        "`{name}` must be a number in {}..={}",
                        range.start(),
                        range.end()
                    ))
                }),
        }
    };
    if let Some(size) = percent("icon_size", 50.0..=200.0)? {
        display.icons.size_percent = size as u16;
    }
    if let Some(opacity) = percent("icon_opacity", 10.0..=100.0)? {
        display.icons.opacity_percent = opacity as u8;
    }
    if let Some(scale) = percent("screen_percentage", 25.0..=200.0)? {
        display.screen_percentage = scale as u16;
    }
    match params.get("lod") {
        None | Some(Value::Null) => {}
        Some(value) => display.lod = lod_param(value)?,
    }
    for (name, field) in [
        ("level_audio", &mut display.level_audio),
        ("level_doppler", &mut display.level_doppler),
        ("gizmo_hidden", &mut display.gizmo_hidden),
    ] {
        match params.get(name) {
            None | Some(Value::Null) => {}
            Some(Value::Bool(on)) => *field = *on,
            Some(_) => return Err(RpcError::invalid_params(format!("`{name}` must be a bool"))),
        }
    }
    let ev = match params.get("exposure_ev") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_f64()
                .filter(|v| ViewportExposure::EV_RANGE.contains(&(*v as f32)))
                .ok_or_else(|| RpcError::invalid_params("`exposure_ev` must be a number in -4..=20"))?
                as f32,
        ),
    };
    match (params.get("exposure").and_then(Value::as_str), ev) {
        (Some("auto"), _) => display.exposure = ViewportExposure::Auto,
        (Some("level_band"), _) => display.exposure = ViewportExposure::LevelBand,
        (Some("fixed") | None, Some(ev)) => display.exposure = ViewportExposure::Fixed(ev),
        (Some("fixed"), None) => {
            let current = display
                .exposure
                .fixed_ev()
                .unwrap_or(crate::render::VIEWPORT_EXPOSURE_EV);
            display.exposure = ViewportExposure::Fixed(current);
        }
        (Some(other), _) => {
            return Err(RpcError::invalid_params(format!(
                "unknown exposure `{other}` (auto, fixed, level_band)"
            )));
        }
        (None, None) => {
            if params.get("exposure").is_some_and(|v| !v.is_null()) {
                return Err(RpcError::invalid_params("`exposure` must be a string"));
            }
        }
    }
    *layout.display_mut(pane) = display;
    Ok(())
}

/// Parses the `lod` parameter: `"auto"`, or a level index as an integer or a decimal string.
fn lod_param(value: &Value) -> Result<PaneLod, RpcError> {
    let parsed = match value {
        Value::String(name) => PaneLod::from_name(name),
        Value::Number(n) => n
            .as_u64()
            .and_then(|level| u8::try_from(level).ok().filter(|l| *l <= PaneLod::MAX_LEVEL))
            .map(PaneLod::Fixed),
        _ => None,
    };
    parsed.ok_or_else(|| {
        RpcError::invalid_params(format!(
            "`lod` must be \"auto\" or a level index 0..={}",
            PaneLod::MAX_LEVEL
        ))
    })
}

/// The badges of pane `pane` as JSON.
#[must_use]
pub fn badges_json(layout: &ViewportLayout, settings: &ViewportSettings, pane: usize) -> Value {
    let nav = layout.display(pane).nav;
    json!({
        "pane": pane,
        "realtime_off": !settings.realtime,
        "gizmo_hidden": layout.display(pane).gizmo_hidden,
        "follow_selection": nav.follow_selection,
        "rotation_locked": nav.rotation_locked,
        "lod": layout.display(pane).lod.name(),
        "changed": changed_settings(layout, pane)
            .iter()
            .map(|name| json!({ "setting": name, "label": label(name) }))
            .collect::<Vec<_>>(),
    })
}

/// `editor.viewport_badges`.
fn viewport_badges(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let mut layout = world.get_resource_or_insert_with(ViewportLayout::default).clone();
    let mut settings = world
        .get_resource_or_insert_with(ViewportSettings::default)
        .clone();
    let pane = match params.get("pane") {
        None | Some(Value::Null) => layout.active.min(3),
        Some(value) => value
            .as_u64()
            .filter(|p| *p < 4)
            .ok_or_else(|| RpcError::invalid_params("`pane` must be 0..=3"))? as usize,
    };
    if params.get("restore_realtime").and_then(Value::as_bool) == Some(true) {
        settings.realtime = true;
    }
    if params.get("show_gizmo").and_then(Value::as_bool) == Some(true) {
        layout.display_mut(pane).gizmo_hidden = false;
    }
    if params.get("stop_follow").and_then(Value::as_bool) == Some(true) {
        crate::pane_nav_modes::set_follow(&mut layout, pane, false);
    }
    if params.get("unlock_rotation").and_then(Value::as_bool) == Some(true) {
        layout.display_mut(pane).nav.rotation_locked = false;
    }
    let (kind, mut camera) = layout.pane_camera(world, pane);
    if params.get("reset_fov").and_then(Value::as_bool) == Some(true) && !kind.is_ortho() {
        camera.fov_deg = crate::pane_nav_modes::default_fov();
        layout.set_pane_camera(world, pane, camera.clone());
    }
    match params.get("reset") {
        None | Some(Value::Null) => {}
        Some(Value::String(name)) if name == "all" => {
            reset_all(&mut layout, pane);
        }
        Some(Value::String(name)) => {
            if !reset_setting(&mut layout, pane, name) {
                return Err(RpcError::new(
                    regia_agent::protocol::INVALID_PARAMS,
                    "viewport_badge_unknown_setting",
                    format!("unknown setting `{name}`"),
                    "one of all, view_mode, quality, exposure, screen_percentage, show_flags, icons, lod",
                ));
            }
        }
        Some(_) => return Err(RpcError::invalid_params("`reset` must be a string")),
    }
    let mut out = badges_json(&layout, &settings, pane);
    out["fov_deg"] = json!(fov_badge(kind, camera.fov_deg));
    world.insert_resource(layout);
    world.insert_resource(settings);
    Ok(out)
}

/// The methods of this module (`editor.viewport_badges`).
#[must_use]
pub fn methods() -> Vec<(regia_agent::schema::MethodSchema, crate::viewport_agent::Handler)> {
    use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
    vec![(
        MethodSchema {
            name: "editor.viewport_badges",
            tool: "viewport_badges",
            description: "The badges of a viewport pane (ADR-7770): realtime_off when the viewport renders only on \
                change (the default, ADR-10809; the pane then shows no realtime badge, and a Realtime badge while it \
                renders every frame), and every pane setting that differs from its default (view_mode, quality, exposure, \
                screen_percentage, show_flags, icons, lod). gizmo_hidden while the pane hides its transform gizmo \
                (gizmo.toggle_pane); show_gizmo shows it again (that badge's click). lod is the pane's level of \
                detail (auto, or the forced level as a decimal string; a warning badge names a forced level and \
                reset lod returns it to auto). reset resets one setting or all; \
                restore_realtime turns realtime back on (the badge's click). follow_selection and rotation_locked \
                while the pane follows the selection or has its rotation locked (editor.pane_camera_mode); \
                stop_follow and unlock_rotation are those badges' clicks. fov_deg is the perspective field of view \
                while it differs from the default (null otherwise); reset_fov is that badge's click. Error \
                viewport_badge_unknown_setting.",
            params: &[
                ParamSchema {
                    name: "pane",
                    kind: "integer",
                    required: false,
                    description: "The pane (0-3); default the active pane.",
                },
                ParamSchema {
                    name: "reset",
                    kind: "string",
                    required: false,
                    description: "all, or one setting name to reset to its default.",
                },
                ParamSchema {
                    name: "restore_realtime",
                    kind: "boolean",
                    required: false,
                    description: "Turn realtime rendering back on.",
                },
                ParamSchema {
                    name: "show_gizmo",
                    kind: "boolean",
                    required: false,
                    description: "Show the pane's hidden transform gizmo again (the Gizmo hidden badge's click).",
                },
                ParamSchema {
                    name: "stop_follow",
                    kind: "boolean",
                    required: false,
                    description: "Stop following the selection (the Following badge's click).",
                },
                ParamSchema {
                    name: "unlock_rotation",
                    kind: "boolean",
                    required: false,
                    description: "Unlock the view rotation (the Rotation locked badge's click).",
                },
                ParamSchema {
                    name: "reset_fov",
                    kind: "boolean",
                    required: false,
                    description: "Reset a perspective pane's field of view (the field-of-view badge's click).",
                },
            ],
            result: "{ pane, realtime_off, gizmo_hidden, follow_selection, rotation_locked, lod, fov_deg, \
                     changed: [{ setting, label }] }",
            mutating: false,
            permission: Permission::Read,
        },
        viewport_badges as crate::viewport_agent::Handler,
    )]
}

/// What a click in the badge strip asked for.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BadgeActions {
    /// Turn realtime rendering back on (`editor.viewport_badges { restore_realtime }`).
    pub restore_realtime: bool,
    /// The "Realtime" badge was clicked: render on change again, the default (ADR-10809).
    pub stop_realtime: bool,
    /// Settings to reset (`all` for Reset all).
    pub reset: Vec<&'static str>,
    /// The "Gizmo hidden" badge was clicked: show the pane's transform gizmo again
    /// (`editor.viewport_badges { show_gizmo }`).
    pub show_gizmo: bool,
    /// The "Following" badge was clicked: stop following the selection
    /// (`editor.viewport_badges { stop_follow }`).
    pub stop_follow: bool,
    /// The "Rotation locked" badge was clicked: unlock the view rotation
    /// (`editor.viewport_badges { unlock_rotation }`).
    pub unlock_rotation: bool,
    /// The field-of-view badge was clicked: reset the pane's field of view; the caller owns the
    /// camera (`editor.viewport_badges { reset_fov }`).
    pub reset_fov: bool,
}

/// The field of view a pane's badge shows: a perspective pane's, while it differs from the default.
#[must_use]
pub fn fov_badge(kind: crate::views::ViewKind, fov_deg: f32) -> Option<f32> {
    (!kind.is_ortho() && (fov_deg - crate::pane_nav_modes::default_fov()).abs() > 1e-3).then_some(fov_deg)
}

/// Draws pane `pane`'s badges at the bottom left of `rect` and returns what was clicked. Buttons
/// carry their text (named for screen readers), are keyboard focusable, take their colors from
/// the theme's `warn` token and scale with the UI scale like every egui widget. `fov_badge` is
/// the field of view to badge ([`fov_badge`]).
pub fn draw_badges(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    layout: &ViewportLayout,
    realtime: bool,
    pane: usize,
    warn: egui::Color32,
    fov_badge: Option<f32>,
) -> BadgeActions {
    let mut actions = BadgeActions::default();
    let changed = changed_settings(layout, pane);
    let gizmo_hidden = layout.display(pane).gizmo_hidden;
    let nav = layout.display(pane).nav;
    let forced_lod = match layout.display(pane).lod {
        PaneLod::Fixed(level) => Some(level),
        PaneLod::Auto => None,
    };
    if !realtime
        && changed.is_empty()
        && !gizmo_hidden
        && !nav.follow_selection
        && !nav.rotation_locked
        && fov_badge.is_none()
        && forced_lod.is_none()
    {
        return actions;
    }
    let area = egui::Rect::from_min_max(
        egui::pos2(rect.left() + 4.0, rect.bottom() - 26.0),
        egui::pos2(rect.right() - 4.0, rect.bottom() - 2.0),
    );
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(area)
            .id_salt(("viewport-badges", pane))
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    // Rendering on change is the default (ADR-10809): only the costly every-frame mode is badged.
    if realtime
        && child
            .button(egui::RichText::new(tr!("ed-viewport-badges-realtime", "Realtime")).color(warn))
            .on_hover_text(tr!(
                "ed-viewport-badges-the-viewport-renders-every-frame",
                "The viewport renders every frame; click to render only on change"
            ))
            .clicked()
    {
        actions.stop_realtime = true;
    }
    if gizmo_hidden
        && child
            .button(egui::RichText::new(tr!("ed-viewport-badges-gizmo-hidden", "Gizmo hidden")).color(warn))
            .on_hover_text(tr!(
                "ed-viewport-badges-gizmo-hidden-hint",
                "This pane hides the transform gizmo; click to show it"
            ))
            .clicked()
    {
        actions.show_gizmo = true;
    }
    if nav.follow_selection
        && child
            .button(tr!("ed-viewport-badges-following", "Following"))
            .on_hover_text(tr!(
                "ed-viewport-badges-following-hint",
                "The camera follows the selection; any camera input or a click stops it"
            ))
            .clicked()
    {
        actions.stop_follow = true;
    }
    if nav.rotation_locked
        && child
            .button(
                egui::RichText::new(tr!("ed-viewport-badges-rotation-locked", "Rotation locked")).color(warn),
            )
            .on_hover_text(tr!(
                "ed-viewport-badges-rotation-locked-hint",
                "Orbit and look are off in this pane; pan, zoom and framing still work. Click to unlock"
            ))
            .clicked()
    {
        actions.unlock_rotation = true;
    }
    if let Some(fov) = fov_badge
        && child
            .button(tr!(
                "ed-viewport-badges-fov",
                "FOV { $degrees }°",
                degrees = format!("{fov:.0}")
            ))
            .on_hover_text(tr!(
                "ed-viewport-badges-fov-hint",
                "This pane's field of view differs from the default; click to reset it"
            ))
            .clicked()
    {
        actions.reset_fov = true;
    }
    if let Some(level) = forced_lod
        && child
            .button(
                egui::RichText::new(tr!(
                    "ed-viewport-badges-forced-lod",
                    "LOD { $level } forced",
                    level = level
                ))
                .color(warn),
            )
            .on_hover_text(tr!(
                "ed-viewport-badges-forced-lod-hint",
                "Every mesh with levels of detail draws at this level here; click to return to automatic"
            ))
            .clicked()
    {
        actions.reset.push("lod");
    }
    if !changed.is_empty() {
        let title = format!("⚠ {} changed", changed.len());
        child
            .menu_button(egui::RichText::new(title).color(warn), |ui| {
                for name in &changed {
                    ui.horizontal(|ui| {
                        ui.label(label(name));
                        if ui
                            .button(tr!("ed-viewport-badges-reset", "Reset"))
                            .on_hover_text(tr!(
                                "ed-viewport-badges-reset-to-its-default",
                                "Reset { $to_lowercase } to its default",
                                to_lowercase = label(name).to_lowercase()
                            ))
                            .clicked()
                        {
                            actions.reset.push(*name);
                            ui.close();
                        }
                    });
                }
                ui.separator();
                if ui
                    .button(tr!("ed-viewport-badges-reset-all", "Reset all"))
                    .clicked()
                {
                    actions.reset.push("all");
                    ui.close();
                }
            })
            .response
            .on_hover_text(tr!(
                "ed-viewport-badges-pane-settings-that-differ-from",
                "Pane settings that differ from their defaults"
            ));
    }
    actions
}

/// Applies `actions` to the pane and the viewport settings. Returns true when something changed.
pub fn apply_actions(
    actions: &BadgeActions,
    layout: &mut ViewportLayout,
    settings: &mut ViewportSettings,
    pane: usize,
) -> bool {
    let mut changed = false;
    if actions.restore_realtime && !settings.realtime {
        settings.realtime = true;
        changed = true;
    }
    if actions.stop_realtime && settings.realtime {
        settings.realtime = false;
        changed = true;
    }
    if actions.show_gizmo && layout.display(pane).gizmo_hidden {
        layout.display_mut(pane).gizmo_hidden = false;
        changed = true;
    }
    if actions.stop_follow && layout.display(pane).nav.follow_selection {
        crate::pane_nav_modes::set_follow(layout, pane, false);
        changed = true;
    }
    if actions.unlock_rotation && layout.display(pane).nav.rotation_locked {
        layout.display_mut(pane).nav.rotation_locked = false;
        changed = true;
    }
    for name in &actions.reset {
        changed |= if *name == "all" {
            reset_all(layout, pane) > 0
        } else {
            reset_setting(layout, pane, name)
        };
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    /// P-081, VPD-02: a default pane has no badge; each changed setting is listed per pane, its
    /// reset clears only that pane's setting, and Reset all clears the rest without touching other
    /// panes.
    #[test]
    fn changed_settings_list_and_reset() {
        let mut layout = ViewportLayout::default();
        assert!(changed_settings(&layout, 0).is_empty());
        layout.display_mut(0).view_mode = ViewMode::Unlit;
        layout.display_mut(0).exposure = ViewportExposure::Fixed(10.0);
        layout.display_mut(0).screen_percentage = 50;
        layout.display_mut(0).show.grid = false;
        layout.display_mut(0).quality = ViewportQuality::Game;
        layout.display_mut(0).icons.cameras = false;
        assert_eq!(
            changed_settings(&layout, 0),
            vec![
                "view_mode",
                "quality",
                "exposure",
                "screen_percentage",
                "show_flags",
                "icons"
            ]
        );
        // Pane 1 is completely independent of pane 0's quality and show flags (VPD-02).
        assert!(changed_settings(&layout, 1).is_empty());
        layout.display_mut(1).quality =
            ViewportQuality::Profile(regia_render::RenderProfilePreset::DesktopLow);
        layout.display_mut(1).show.colliders = true;
        assert_eq!(changed_settings(&layout, 1), vec!["quality", "show_flags"]);
        assert!(reset_setting(&mut layout, 0, "exposure"));
        assert!(!changed_settings(&layout, 0).contains(&"exposure"));
        assert!(!reset_setting(&mut layout, 0, "nope"));
        assert_eq!(reset_all(&mut layout, 0), 5);
        assert!(changed_settings(&layout, 0).is_empty());
        // Resetting pane 0 leaves pane 1's quality and show flags untouched.
        assert_eq!(changed_settings(&layout, 1), vec!["quality", "show_flags"]);
    }

    /// The `editor.set_viewport` pane-display parameters, and their range checks.
    #[test]
    fn display_params_apply_and_reject_bad_values() {
        let mut layout = ViewportLayout::default();
        let params = json!({
            "view_mode": "lighting_only",
            "icon_filters": { "lights": false, "nav": false },
            "icon_size": 150,
            "icon_opacity": 40,
            "exposure_ev": 9.5,
            "screen_percentage": 50,
        });
        apply_display_params(&mut layout, 2, &params).expect("valid");
        let display = layout.display(2);
        assert_eq!(display.view_mode, ViewMode::LightingOnly);
        assert!(!display.icons.lights && !display.icons.nav && display.icons.cameras);
        assert_eq!(
            (display.icons.size_percent, display.icons.opacity_percent),
            (150, 40)
        );
        assert_eq!(display.exposure, ViewportExposure::Fixed(9.5));
        assert_eq!(display.screen_percentage, 50);
        assert_eq!(
            *layout.display(0),
            PaneDisplay::default(),
            "other panes keep theirs"
        );
        for bad in [
            json!({ "view_mode": "nope" }),
            json!({ "icon_filters": { "rivers": true } }),
            json!({ "icon_states": { "lights": "through" } }),
            json!({ "icon_states": { "rivers": "shown" } }),
            json!({ "icon_states": { "lights": "xray", "cameras": 3 } }),
            json!({ "icon_size": 400 }),
            json!({ "screen_percentage": 10 }),
            json!({ "exposure": "manual" }),
            json!({ "exposure_ev": 40 }),
        ] {
            let before = *layout.display(2);
            assert!(apply_display_params(&mut layout, 2, &bad).is_err(), "{bad}");
            assert_eq!(*layout.display(2), before, "{bad} changed nothing");
        }
        apply_display_params(&mut layout, 2, &json!({ "exposure": "level_band" })).expect("valid");
        assert_eq!(layout.display(2).exposure, ViewportExposure::LevelBand);
    }

    /// VPD-05: `icon_states` sets each kind to shown, x-ray or hidden, and reads back.
    #[test]
    fn vpd_05_icon_states_param_round_trips() {
        let mut layout = ViewportLayout::default();
        let params = json!({ "icon_states": { "lights": "shown", "decals": "hidden", "splines": "xray" } });
        apply_display_params(&mut layout, 1, &params).expect("valid");
        let states = icon_states_json(&layout.display(1).icons);
        assert_eq!(states["lights"], "shown");
        assert_eq!(states["decals"], "hidden");
        assert_eq!(states["splines"], "xray");
        assert_eq!(states["cameras"], "xray");
        assert_eq!(icon_filters_json(&layout.display(1).icons)["decals"], false);
        assert_eq!(icon_states_json(&layout.display(0).icons)["splines"], "shown");
    }

    /// P-078: the badge actions turn realtime back on and reset settings.
    #[test]
    fn badge_actions_restore_realtime_and_reset() {
        let mut layout = ViewportLayout::default();
        layout.display_mut(0).view_mode = ViewMode::Overdraw;
        let mut settings = ViewportSettings {
            realtime: false,
            ..ViewportSettings::default()
        };
        let actions = BadgeActions {
            restore_realtime: true,
            reset: vec!["all"],
            ..BadgeActions::default()
        };
        assert!(apply_actions(&actions, &mut layout, &mut settings, 0));
        assert!(settings.realtime);
        assert!(changed_settings(&layout, 0).is_empty());
        assert!(
            !apply_actions(&actions, &mut layout, &mut settings, 0),
            "nothing left"
        );
    }

    /// ADR-10809: the Realtime badge's click returns the pane to rendering on change, the default.
    #[test]
    fn realtime_badge_click_returns_to_on_change_rendering() {
        let mut layout = ViewportLayout::default();
        let mut settings = ViewportSettings {
            realtime: true,
            ..ViewportSettings::default()
        };
        assert!(
            !ViewportSettings::default().realtime,
            "rendering on change is the default"
        );
        let actions = BadgeActions {
            stop_realtime: true,
            ..BadgeActions::default()
        };
        assert!(apply_actions(&actions, &mut layout, &mut settings, 0));
        assert!(!settings.realtime);
        assert!(
            !apply_actions(&actions, &mut layout, &mut settings, 0),
            "already on change"
        );
    }

    /// VPD-10: a forced level of detail is a changed pane setting (the warning badge lists it and
    /// the badge JSON names the level), the agent parameter accepts `auto` or a level index, and
    /// its reset returns the pane to automatic without touching other panes.
    #[test]
    fn forced_lod_badge_param_and_reset() {
        let mut layout = ViewportLayout::default();
        let settings = ViewportSettings::default();
        assert_eq!(badges_json(&layout, &settings, 1)["lod"], "auto");
        apply_display_params(&mut layout, 1, &json!({ "lod": 2 })).expect("valid");
        assert_eq!(layout.display(1).lod, PaneLod::Fixed(2));
        assert_eq!(changed_settings(&layout, 1), vec!["lod"]);
        let badges = badges_json(&layout, &settings, 1);
        assert_eq!(badges["lod"], "2");
        assert_eq!(badges["changed"][0]["label"], "Level of detail");
        assert!(
            changed_settings(&layout, 0).is_empty(),
            "other panes stay automatic"
        );
        apply_display_params(&mut layout, 1, &json!({ "lod": "1" })).expect("a decimal string");
        assert_eq!(layout.display(1).lod, PaneLod::Fixed(1));
        for bad in [
            json!({ "lod": 8 }),
            json!({ "lod": -1 }),
            json!({ "lod": "max" }),
            json!({ "lod": true }),
        ] {
            assert!(apply_display_params(&mut layout, 1, &bad).is_err(), "{bad}");
            assert_eq!(layout.display(1).lod, PaneLod::Fixed(1), "{bad} changed nothing");
        }
        let mut settings = settings;
        let click = BadgeActions {
            reset: vec!["lod"],
            ..BadgeActions::default()
        };
        assert!(apply_actions(&click, &mut layout, &mut settings, 1));
        assert_eq!(layout.display(1).lod, PaneLod::Auto);
        apply_display_params(&mut layout, 1, &json!({ "lod": 3 })).expect("valid");
        apply_display_params(&mut layout, 1, &json!({ "lod": "auto" })).expect("valid");
        assert!(changed_settings(&layout, 1).is_empty());
    }

    /// VPD-09, VPD-10: setting mesh-data show flags and a forced pane LOD through the agent RPCs
    /// and resetting them through `editor.viewport_badges` stays per-pane and never pushes onto
    /// the undo stack.
    #[test]
    fn set_viewport_and_badges_for_mesh_flags_and_lod_keep_undo_empty() {
        let mut world = World::new();
        world.insert_resource(crate::command::UndoStack::new());
        let set = crate::viewport_agent::set_viewport(
            &mut world,
            &json!({
                "pane": 1,
                "mesh_normals": true,
                "mesh_tangents": true,
                "mesh_vertices": true,
                "mesh_pivots": true,
                "lod": 2,
            }),
        )
        .expect("set_viewport succeeds");
        assert_eq!(set["pane"], 1);
        assert_eq!(set["mesh_normals"], true);
        assert_eq!(set["mesh_tangents"], true);
        assert_eq!(set["mesh_vertices"], true);
        assert_eq!(set["mesh_pivots"], true);
        assert_eq!(set["lod"], "2");
        assert_eq!(world.resource::<crate::command::UndoStack>().undo_depth(), 0);

        let b1 = viewport_badges(&mut world, &json!({ "pane": 1 })).expect("pane 1 badges");
        assert_eq!(b1["lod"], "2");
        let changed_names: Vec<&str> = b1["changed"]
            .as_array()
            .expect("changed array")
            .iter()
            .filter_map(|row| row["setting"].as_str())
            .collect();
        assert_eq!(changed_names, vec!["show_flags", "lod"]);

        let b0 = viewport_badges(&mut world, &json!({ "pane": 0 })).expect("pane 0 badges");
        assert_eq!(b0["lod"], "auto");
        assert!(b0["changed"].as_array().expect("array").is_empty());

        let after_lod =
            viewport_badges(&mut world, &json!({ "pane": 1, "reset": "lod" })).expect("reset lod");
        assert_eq!(after_lod["lod"], "auto");
        let remaining: Vec<&str> = after_lod["changed"]
            .as_array()
            .expect("array")
            .iter()
            .filter_map(|row| row["setting"].as_str())
            .collect();
        assert_eq!(remaining, vec!["show_flags"]);

        let after_all =
            viewport_badges(&mut world, &json!({ "pane": 1, "reset": "all" })).expect("reset all");
        assert!(after_all["changed"].as_array().expect("array").is_empty());
        assert_eq!(world.resource::<crate::command::UndoStack>().undo_depth(), 0);
    }
}
