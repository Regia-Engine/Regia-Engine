// SPDX-License-Identifier: MPL-2.0
//! The viewport's preview sun and sky and its popup (`docs/specs/19-editor.md` § 10.5 and its
//! "Preview sun popup and gizmo look" section, ADR-13270).
//!
//! When the level has no visible directional light and Show ▸ Preview sun is on (`preview_light`), the
//! viewport lights the scene with a preview sun under the editor's backdrop sky. [`PreviewSun`] holds the
//! direction that sun travels; it is view state (never saved, never on the undo stack), so aiming it is not
//! an edit of the level. The popup ([`window`]) aims it with a direction disc and altitude and azimuth
//! fields, and its Add to level button turns the preview into real content in one undo step:
//!
//! - a `Sun` entity carrying a `DirectionalLight` with the preview's direction, color and
//!   illuminance, at the camera's focus point, selected;
//! - when the level's sky runs on a clock (`LevelSettings.atmosphere.time_of_day`), the clock is
//!   cleared in the same step, so the level's sky follows the new light instead of overriding its
//!   direction.
//!
//! Angles: altitude is degrees above the horizon (90 = straight down from the zenith); azimuth is
//! degrees clockwise from −Z toward +X seen from above. The light points from
//! `(sin az · cos alt, sin alt, −cos az · cos alt)` and travels the opposite way.
//!
//! The agent surface is `editor.preview_sun` and `editor.preview_sun_add`
//! (`book/agents/preview-sun.md`).

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_core::id::Guid;
use regia_ecs::prelude::*;
use regia_ecs::reflect::AppTypeRegistry;
use regia_render::DirectionalLight;
use regia_scene::components::InheritedVisibility;
use regia_scene::level::current_settings;
use regia_scene::prelude::{EntityGuid, Transform};
use serde_json::{Value, json};

use crate::command::{CommandGroup, SpawnEntities};
use crate::selection::{SelectMode, Selection};
use crate::viewport_agent::Handler;
use crate::world_settings::SetLevelSettings;

/// The direction the preview sun travels by default (down and away from the +X +Y +Z corner).
pub const DEFAULT_TRAVEL: [f32; 3] = [-0.577, -0.577, -0.577];
/// The preview sun's linear RGB color (a slightly warm white).
pub const PREVIEW_COLOR: [f32; 3] = [1.0, 0.97, 0.92];
/// The preview sun's illuminance in lux (clear-sky noon).
pub const PREVIEW_LUX: f32 = 100_000.0;
/// The lowest altitude the popup accepts, degrees (straight up from below).
pub const MIN_ALTITUDE_DEG: f32 = -90.0;
/// The highest altitude the popup accepts, degrees (straight down from the zenith).
pub const MAX_ALTITUDE_DEG: f32 = 90.0;
/// What one arrow-key press on the direction disc turns, degrees.
pub const KEY_STEP_DEG: f32 = 5.0;
/// The name the added entity gets.
pub const SUN_ENTITY_NAME: &str = "Sun";

/// The preview sun's direction (view state; absent = [`DEFAULT_TRAVEL`]).
#[derive(Resource, Debug, Clone, Copy, PartialEq)]
pub struct PreviewSun {
    /// The direction the light travels (from the sun toward the scene); need not be normalized.
    pub travel: [f32; 3],
}

impl Default for PreviewSun {
    fn default() -> Self {
        Self {
            travel: DEFAULT_TRAVEL,
        }
    }
}

impl PreviewSun {
    /// The sun at `altitude_deg` above the horizon and `azimuth_deg` clockwise from −Z. Altitude
    /// is clamped to [`MIN_ALTITUDE_DEG`]..=[`MAX_ALTITUDE_DEG`].
    #[must_use]
    pub fn from_angles(altitude_deg: f32, azimuth_deg: f32) -> Self {
        let altitude = altitude_deg
            .clamp(MIN_ALTITUDE_DEG, MAX_ALTITUDE_DEG)
            .to_radians();
        let azimuth = azimuth_deg.to_radians();
        let toward = [
            azimuth.sin() * altitude.cos(),
            altitude.sin(),
            -azimuth.cos() * altitude.cos(),
        ];
        Self {
            travel: [-toward[0], -toward[1], -toward[2]],
        }
    }

    /// The unit vector from the scene toward the sun ([`DEFAULT_TRAVEL`] negated when the stored
    /// direction has no length).
    #[must_use]
    pub fn toward_light(&self) -> [f32; 3] {
        let [x, y, z] = self.travel;
        let length = (x * x + y * y + z * z).sqrt();
        if length.is_finite() && length > f32::EPSILON {
            [-x / length, -y / length, -z / length]
        } else {
            let [x, y, z] = DEFAULT_TRAVEL;
            let length = (x * x + y * y + z * z).sqrt();
            [-x / length, -y / length, -z / length]
        }
    }

    /// Degrees above the horizon, −90..=90.
    #[must_use]
    pub fn altitude_deg(&self) -> f32 {
        self.toward_light()[1].clamp(-1.0, 1.0).asin().to_degrees()
    }

    /// Degrees clockwise from −Z toward +X seen from above, 0..360 (0 straight up or down).
    #[must_use]
    pub fn azimuth_deg(&self) -> f32 {
        let [x, _, z] = self.toward_light();
        if x.abs() <= 1e-6 && z.abs() <= 1e-6 {
            return 0.0;
        }
        x.atan2(-z).to_degrees().rem_euclid(360.0)
    }
}

/// The direction the viewport's preview sun travels this frame.
#[must_use]
pub fn travel(world: &World) -> [f32; 3] {
    world
        .get_resource::<PreviewSun>()
        .map_or(DEFAULT_TRAVEL, |sun| sun.travel)
}

/// Whether the level has a directional light the viewport draws (the preview is off then).
#[must_use]
pub fn level_has_sun(world: &mut World) -> bool {
    world
        .query::<(&DirectionalLight, Option<&InheritedVisibility>)>()
        .iter(world)
        .any(|(_, inherited)| inherited.is_none_or(|visible| visible.0))
}

/// Whether the main viewport shows the preview sun now: its Show flag is on and the level has no
/// visible directional light.
#[must_use]
pub fn preview_shown(world: &mut World) -> bool {
    let flag = world
        .get_resource::<crate::views::ViewportLayout>()
        .is_none_or(|layout| layout.effective_show().preview_light);
    flag && !level_has_sun(world)
}

/// What [`add_to_level`] made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AddedSun {
    /// The new entity.
    pub entity: Entity,
    /// Its saved identity.
    pub guid: Guid,
    /// Whether the level's sky clock was cleared in the same step.
    pub cleared_time_of_day: bool,
}

/// Why [`add_to_level`] refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AddSunError {
    /// The level already has a visible directional light, so no preview is shown.
    LevelHasSun,
    /// The entity could not be built (an unregistered type).
    Build(String),
}

impl std::fmt::Display for AddSunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LevelHasSun => f.write_str("the level already has a directional light"),
            Self::Build(problem) => write!(f, "the sun entity could not be built: {problem}"),
        }
    }
}

impl std::error::Error for AddSunError {}

/// Adds the preview sun and sky to the level as one undo step (see the module docs) and selects
/// the new sun.
///
/// # Errors
///
/// [`AddSunError::LevelHasSun`] when the level already has a visible directional light;
/// [`AddSunError::Build`] when the entity cannot be built.
pub fn add_to_level(world: &mut World) -> Result<AddedSun, AddSunError> {
    if level_has_sun(world) {
        return Err(AddSunError::LevelHasSun);
    }
    // Register on demand: an edit world built without the render plugin still saves the light.
    if let Some(registry) = world.get_resource::<AppTypeRegistry>() {
        registry.clone().write().register::<DirectionalLight>();
    }
    let sun = world.get_resource::<PreviewSun>().copied().unwrap_or_default();
    let toward = sun.toward_light();
    let light = DirectionalLight {
        direction: [-toward[0], -toward[1], -toward[2]],
        color: PREVIEW_COLOR,
        illuminance: PREVIEW_LUX,
        ..DirectionalLight::default()
    };
    let guid = Guid::new_random();
    let translation = crate::shapes::viewport_file_translation(world, None);
    let spawn = SpawnEntities::new_entity(
        world,
        guid,
        SUN_ENTITY_NAME,
        Transform {
            translation,
            ..Transform::default()
        },
    )
    .and_then(|command| command.with_component(world, &light))
    .map_err(|e| AddSunError::Build(e.to_string()))?;
    let mut group = CommandGroup::new("Add preview sun and sky");
    crate::command::apply_next(world, &mut group.commands, Box::new(spawn));
    let mut settings = current_settings(world);
    let cleared_time_of_day = settings.atmosphere.time_of_day.take().is_some();
    if cleared_time_of_day {
        let clock = SetLevelSettings::capture(world, settings, "atmosphere.time_of_day", false);
        crate::command::apply_next(world, &mut group.commands, Box::new(clock));
    }
    crate::undo_agent::push_discrete(world, Box::new(group));
    let entity = world
        .query::<(Entity, &EntityGuid)>()
        .iter(world)
        .find(|(_, g)| g.0 == guid)
        .map(|(e, _)| e)
        .ok_or_else(|| AddSunError::Build("the sun was not spawned".to_owned()))?;
    world
        .get_resource_or_insert_with::<Selection>(Selection::default)
        .select(entity, SelectMode::Replace);
    Ok(AddedSun {
        entity,
        guid,
        cleared_time_of_day,
    })
}

// ---------------------------------------------------------------------------
// The popup
// ---------------------------------------------------------------------------

/// Whether the popup is open (view state).
#[derive(Resource, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PreviewSunPopup {
    /// Drawn this frame.
    pub open: bool,
}

/// Opens or closes the popup.
pub fn toggle(world: &mut World) {
    let mut popup = world.get_resource_or_insert_with(PreviewSunPopup::default);
    popup.open = !popup.open;
}

/// A button that opens the popup (Quick settings and the viewport's Show menu).
pub fn open_button(ui: &mut egui::Ui, world: &mut World) {
    if crate::agent_parity::action_button(ui, &crate::agent_parity::PREVIEW_SUN_OPEN)
        .on_hover_text(tr!(
            "ed-preview-sun-aim-the-preview-sun-or-add-it",
            "Aim the preview sun, or add it and its sky to the level"
        ))
        .clicked()
    {
        toggle(world);
        ui.close();
    }
}

/// The point on the direction disc (center = zenith, rim = horizon, up = −Z) of `sun`, as an
/// offset in units of the disc's radius. A sun below the horizon sits on the rim.
#[must_use]
pub fn disc_point(sun: &PreviewSun) -> [f32; 2] {
    let radius = 1.0 - sun.altitude_deg().max(0.0) / 90.0;
    let azimuth = sun.azimuth_deg().to_radians();
    [radius * azimuth.sin(), -radius * azimuth.cos()]
}

/// The sun a point on the direction disc aims (the inverse of [`disc_point`]); a point past the
/// rim stays on the horizon.
#[must_use]
pub fn sun_at_disc(offset: [f32; 2]) -> PreviewSun {
    let [x, y] = offset;
    let radius = (x * x + y * y).sqrt().min(1.0);
    let azimuth = if radius <= 1e-6 {
        0.0
    } else {
        x.atan2(-y).to_degrees()
    };
    PreviewSun::from_angles(90.0 * (1.0 - radius), azimuth)
}

/// The direction disc: drag to aim; with keyboard focus, Left and Right turn the azimuth and Up and
/// Down raise and lower the sun. Returns the new sun when it changed.
fn direction_disc(ui: &mut egui::Ui, world: &World, sun: PreviewSun) -> Option<PreviewSun> {
    let tokens = crate::theme::tokens(world);
    let side = ui.spacing().interact_size.y * 6.0;
    let (rect, response) = ui.allocate_exact_size(egui::vec2(side, side), egui::Sense::click_and_drag());
    let name = tr!("ed-preview-sun-sun-direction", "Sun direction");
    crate::a11y_bridge::name_node(&response, &name);
    response
        .widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Slider, ui.is_enabled(), name.as_str()));
    let center = rect.center();
    let radius = side * 0.5 - 4.0;
    let mut next = None;
    if (response.dragged() || response.clicked())
        && let Some(pointer) = response.interact_pointer_pos()
    {
        let offset = (pointer - center) / radius.max(1.0);
        next = Some(sun_at_disc([offset.x, offset.y]));
        response.request_focus();
    }
    if response.has_focus() {
        ui.memory_mut(|m| {
            m.set_focus_lock_filter(
                response.id,
                egui::EventFilter {
                    horizontal_arrows: true,
                    vertical_arrows: true,
                    ..Default::default()
                },
            );
        });
        let (left, right, up, down) = ui.input(|i| {
            (
                i.key_pressed(egui::Key::ArrowLeft),
                i.key_pressed(egui::Key::ArrowRight),
                i.key_pressed(egui::Key::ArrowUp),
                i.key_pressed(egui::Key::ArrowDown),
            )
        });
        let turn = (f32::from(u8::from(right)) - f32::from(u8::from(left))) * KEY_STEP_DEG;
        let raise = (f32::from(u8::from(up)) - f32::from(u8::from(down))) * KEY_STEP_DEG;
        if turn != 0.0 || raise != 0.0 {
            let base = next.unwrap_or(sun);
            next = Some(PreviewSun::from_angles(
                base.altitude_deg() + raise,
                base.azimuth_deg() + turn,
            ));
        }
    }
    let shown = next.unwrap_or(sun);
    let painter = ui.painter_at(rect);
    painter.circle(center, radius, tokens.well, egui::Stroke::new(1.0, tokens.line));
    // Rings at 30 and 60 degrees of altitude, and the north-south and east-west lines.
    for altitude in [30.0_f32, 60.0] {
        painter.circle_stroke(
            center,
            radius * (1.0 - altitude / 90.0),
            egui::Stroke::new(1.0, tokens.muted),
        );
    }
    let stroke = egui::Stroke::new(1.0, tokens.muted);
    painter.line_segment(
        [center - egui::vec2(radius, 0.0), center + egui::vec2(radius, 0.0)],
        stroke,
    );
    painter.line_segment(
        [center - egui::vec2(0.0, radius), center + egui::vec2(0.0, radius)],
        stroke,
    );
    let [x, y] = disc_point(&shown);
    let at = center + egui::vec2(x, y) * radius;
    let dot = ui.spacing().interact_size.y * 0.25;
    if shown.altitude_deg() < 0.0 {
        painter.circle_stroke(at, dot, egui::Stroke::new(2.0, tokens.overlay.icon_light));
    } else {
        painter.circle_filled(at, dot, tokens.overlay.icon_light);
    }
    if response.has_focus() {
        painter.circle_stroke(center, radius + 2.0, egui::Stroke::new(2.0, tokens.signal));
    }
    next.filter(|n| *n != sun)
}

/// Draws the popup when it is open (called every editor frame; nothing runs while closed).
pub fn window(ctx: &egui::Context, world: &mut World) {
    let Some(mut popup) = world.get_resource::<PreviewSunPopup>().copied() else {
        return;
    };
    if !popup.open {
        return;
    }
    let _span = tracing::info_span!(target: "regia_editor", "preview_sun_popup").entered();
    let sun = world.get_resource::<PreviewSun>().copied().unwrap_or_default();
    let has_sun = level_has_sun(world);
    let flag = world
        .get_resource::<crate::views::ViewportLayout>()
        .is_none_or(|layout| layout.effective_show().preview_light);
    let mut next = None;
    let mut add = false;
    let mut open = popup.open;
    let title = tr!("ed-preview-sun-preview-sun-and-sky", "Preview sun and sky");
    egui::Window::new(title.as_str())
        .default_pos(crate::tool_windows::default_pos(ctx, "Preview sun and sky"))
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .show(ctx, |ui| {
            next = direction_disc(ui, world, sun);
            let current = next.unwrap_or(sun);
            let mut altitude = current.altitude_deg();
            let mut azimuth = current.azimuth_deg();
            egui::Grid::new("preview-sun-angles").num_columns(2).show(ui, |ui| {
                let label = ui.label(tr!("ed-preview-sun-altitude", "Altitude"));
                let changed = ui
                    .add(
                        egui::DragValue::new(&mut altitude)
                            .range(MIN_ALTITUDE_DEG..=MAX_ALTITUDE_DEG)
                            .speed(0.5)
                            .suffix("°"),
                    )
                    .labelled_by(label.id)
                    .changed();
                ui.end_row();
                let label = ui.label(tr!("ed-preview-sun-azimuth", "Azimuth"));
                let changed_azimuth = ui
                    .add(
                        egui::DragValue::new(&mut azimuth)
                            .range(0.0..=360.0)
                            .speed(1.0)
                            .suffix("°"),
                    )
                    .labelled_by(label.id)
                    .changed();
                ui.end_row();
                if changed || changed_azimuth {
                    next = Some(PreviewSun::from_angles(altitude, azimuth));
                }
            });
            let note = if has_sun {
                tr!(
                    "ed-preview-sun-the-level-has-its-own-sun",
                    "The level has its own sun, so the preview is off."
                )
            } else if !flag {
                tr!(
                    "ed-preview-sun-the-preview-is-turned-off",
                    "The preview is turned off (Show ▸ Preview sun)."
                )
            } else {
                tr!(
                    "ed-preview-sun-the-viewport-shows-the-preview",
                    "The viewport shows the preview sun."
                )
            };
            ui.label(egui::RichText::new(note).color(ui.visuals().weak_text_color()));
            ui.horizontal(|ui| {
                if crate::agent_parity::action_button(ui, &crate::agent_parity::PREVIEW_SUN_RESET).clicked() {
                    next = Some(PreviewSun::default());
                }
                add = crate::agent_parity::action_enabled(ui, !has_sun, &crate::agent_parity::PREVIEW_SUN_ADD, None)
                    .on_hover_text(tr!(
                        "ed-preview-sun-add-a-sun-entity-aimed-like",
                        "Add a sun entity aimed like the preview; a sky clock is cleared so the sky follows it. One undo step."
                    ))
                    .clicked();
            });
        });
    popup.open = open;
    world.insert_resource(popup);
    if let Some(next) = next {
        world.insert_resource(next);
    }
    if add && let Err(error) = add_to_level(world) {
        tracing::warn!(target: "regia_editor", "preview sun: {error}");
    }
}

// ---------------------------------------------------------------------------
// Agent surface
// ---------------------------------------------------------------------------

fn refused(reason: &str, message: impl Into<String>, hint: impl Into<String>) -> RpcError {
    RpcError::new(INVALID_PARAMS, reason, message, hint)
}

fn bad(message: impl Into<String>) -> RpcError {
    refused(
        "preview_sun_bad_params",
        message,
        "see book/agents/preview-sun.md",
    )
}

fn number(params: &Value, key: &str) -> Result<Option<f32>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_f64()
            .map(|v| v as f32)
            .filter(|v| v.is_finite())
            .map(Some)
            .ok_or_else(|| bad(format!("`{key}` must be a finite number"))),
    }
}

fn flag(params: &Value, key: &str) -> Result<Option<bool>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_bool()
            .map(Some)
            .ok_or_else(|| bad(format!("`{key}` must be a boolean"))),
    }
}

fn state_json(world: &mut World) -> Value {
    let sun = world.get_resource::<PreviewSun>().copied().unwrap_or_default();
    let open = world.get_resource::<PreviewSunPopup>().is_some_and(|p| p.open);
    json!({
        "open": open,
        "altitude_deg": sun.altitude_deg(),
        "azimuth_deg": sun.azimuth_deg(),
        "direction": sun.travel,
        "toward_light": sun.toward_light(),
        "shown": preview_shown(world),
        "level_has_sun": level_has_sun(world),
    })
}

/// `editor.preview_sun { open?, altitude_deg?, azimuth_deg?, direction?, reset? }`.
fn preview_sun_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let open = flag(params, "open")?;
    let reset = flag(params, "reset")?.unwrap_or(false);
    let altitude = number(params, "altitude_deg")?;
    let azimuth = number(params, "azimuth_deg")?;
    let direction = match params.get("direction") {
        None | Some(Value::Null) => None,
        Some(Value::Array(items)) if items.len() == 3 => {
            let values: Vec<f32> = items
                .iter()
                .filter_map(Value::as_f64)
                .map(|v| v as f32)
                .filter(|v| v.is_finite())
                .collect();
            let [x, y, z] = values[..] else {
                return Err(bad("`direction` must be three finite numbers"));
            };
            if (x * x + y * y + z * z).sqrt() <= f32::EPSILON {
                return Err(bad("`direction` must not be zero"));
            }
            Some([x, y, z])
        }
        Some(_) => return Err(bad("`direction` must be three finite numbers")),
    };
    let angles = altitude.is_some() || azimuth.is_some();
    if usize::from(reset) + usize::from(angles) + usize::from(direction.is_some()) > 1 {
        return Err(bad("give at most one of `reset`, the angles or `direction`"));
    }
    if let Some(altitude) = altitude
        && !(MIN_ALTITUDE_DEG..=MAX_ALTITUDE_DEG).contains(&altitude)
    {
        return Err(bad("`altitude_deg` must be from -90 to 90"));
    }
    let current = world.get_resource::<PreviewSun>().copied().unwrap_or_default();
    let next = if reset {
        Some(PreviewSun::default())
    } else if let Some(travel) = direction {
        Some(PreviewSun { travel })
    } else if angles {
        Some(PreviewSun::from_angles(
            altitude.unwrap_or_else(|| current.altitude_deg()),
            azimuth.unwrap_or_else(|| current.azimuth_deg()),
        ))
    } else {
        None
    };
    if let Some(next) = next {
        world.insert_resource(next);
    }
    if let Some(open) = open {
        world.get_resource_or_insert_with(PreviewSunPopup::default).open = open;
    }
    Ok(state_json(world))
}

/// `editor.preview_sun_add`.
fn preview_sun_add_method(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    let added = add_to_level(world).map_err(|error| match error {
        AddSunError::LevelHasSun => refused(
            "preview_sun_level_has_sun",
            error.to_string(),
            "the preview is off while the level has a sun; edit that light instead",
        ),
        AddSunError::Build(_) => RpcError::internal(error.to_string()),
    })?;
    let depth = world
        .get_resource::<crate::command::UndoStack>()
        .map_or(0, crate::command::UndoStack::undo_depth);
    let mut out = state_json(world);
    out["entity"] = json!(added.entity.to_bits());
    out["guid"] = json!(added.guid.to_string());
    out["cleared_time_of_day"] = json!(added.cleared_time_of_day);
    out["undo_depth"] = json!(depth);
    Ok(out)
}

/// The preview sun's agent surface.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.preview_sun",
                tool: "preview_sun",
                description: "The viewport's preview sun (view state, never saved or undone): reports and sets the \
                direction it lights the scene from when the level has no sun, and opens or closes its popup. \
                Give altitude_deg and/or azimuth_deg, or direction (the travel vector), or reset; with none it \
                only reports.",
                params: &[
                    ParamSchema {
                        name: "altitude_deg",
                        kind: "number",
                        required: false,
                        description: "Degrees above the horizon, -90 to 90 (90 = from the zenith).",
                    },
                    ParamSchema {
                        name: "azimuth_deg",
                        kind: "number",
                        required: false,
                        description: "Degrees clockwise from -Z toward +X, seen from above.",
                    },
                    ParamSchema {
                        name: "direction",
                        kind: "array",
                        required: false,
                        description: "The direction the light travels, [x, y, z] (not zero).",
                    },
                    ParamSchema {
                        name: "reset",
                        kind: "boolean",
                        required: false,
                        description: "Return to the default direction.",
                    },
                    ParamSchema {
                        name: "open",
                        kind: "boolean",
                        required: false,
                        description: "Open or close the Preview sun and sky popup.",
                    },
                ],
                result: "{ open, altitude_deg, azimuth_deg, direction, toward_light, shown, level_has_sun }",
                mutating: false,
                permission: Permission::Read,
            },
            preview_sun_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.preview_sun_add",
                tool: "preview_sun_add",
                description: "Adds the preview sun and sky to the level as one undo step: a Sun entity with a \
                DirectionalLight aimed like the preview (its color and 100000 lux) at the camera's focus point, \
                selected; a sky clock (atmosphere.time_of_day) is cleared in the same step so the sky follows \
                the new light. Refused (preview_sun_level_has_sun) when the level already has a visible \
                directional light.",
                params: &[],
                result: "{ entity, guid, cleared_time_of_day, undo_depth, open, altitude_deg, azimuth_deg, \
                direction, toward_light, shown, level_has_sun }",
                mutating: true,
                permission: Permission::EditScene,
            },
            preview_sun_add_method as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::UndoStack;
    use regia_app::App;
    use regia_scene::level::{LevelSettings, LevelTimeOfDay};

    fn app() -> App {
        let mut app = App::new();
        app.add_plugins(regia_scene::ScenePlugin);
        app
    }

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-3
    }

    fn code(error: &RpcError) -> &str {
        error
            .data
            .as_ref()
            .and_then(|data| data["code"].as_str())
            .unwrap_or_default()
    }

    fn suns(world: &mut World) -> Vec<DirectionalLight> {
        world.query::<&DirectionalLight>().iter(world).cloned().collect()
    }

    /// The default preview direction reads back as its angles, and the angles rebuild it.
    #[test]
    fn angles_round_trip_and_match_the_default_direction() {
        let sun = PreviewSun::default();
        assert!(close(sun.azimuth_deg(), 135.0), "{}", sun.azimuth_deg());
        assert!(close(sun.altitude_deg(), 35.264), "{}", sun.altitude_deg());
        let rebuilt = PreviewSun::from_angles(sun.altitude_deg(), sun.azimuth_deg());
        let (a, b) = (sun.toward_light(), rebuilt.toward_light());
        assert!((0..3).all(|i| close(a[i], b[i])), "{a:?} {b:?}");
        for (altitude, azimuth) in [(10.0, 0.0), (45.0, 90.0), (80.0, 200.0), (-30.0, 300.0)] {
            let sun = PreviewSun::from_angles(altitude, azimuth);
            assert!(close(sun.altitude_deg(), altitude), "{altitude} {azimuth}");
            assert!(close(sun.azimuth_deg(), azimuth), "{altitude} {azimuth}");
        }
        // Azimuth 0 is −Z, 90 is +X; the light travels away from where it points.
        assert!(close(PreviewSun::from_angles(0.0, 0.0).travel[2], 1.0));
        assert!(close(PreviewSun::from_angles(0.0, 90.0).travel[0], -1.0));
        assert!(close(PreviewSun::from_angles(90.0, 0.0).travel[1], -1.0));
    }

    /// The disc maps the zenith to its center, the horizon to its rim and north (−Z) to its top.
    #[test]
    fn the_direction_disc_maps_both_ways() {
        let [x, y] = disc_point(&PreviewSun::from_angles(90.0, 0.0));
        assert!(close(x, 0.0) && close(y, 0.0));
        let [x, y] = disc_point(&PreviewSun::from_angles(0.0, 0.0));
        assert!(close(x, 0.0) && close(y, -1.0));
        let [x, y] = disc_point(&PreviewSun::from_angles(0.0, 90.0));
        assert!(close(x, 1.0) && close(y, 0.0));
        let sun = sun_at_disc([0.25, 0.25]);
        let [x, y] = disc_point(&sun);
        assert!(close(x, 0.25) && close(y, 0.25), "{x} {y}");
        // Past the rim stays on the horizon.
        assert!(close(sun_at_disc([3.0, 0.0]).altitude_deg(), 0.0));
    }

    /// GIZ-18: the popup's setting is what the viewport lights the scene with (render reads
    /// [`travel`]), and the agent method edits it live, off the undo stack.
    #[test]
    fn giz18_popup_edits_the_preview_live() {
        let mut app = app();
        let world = app.world_mut();
        assert_eq!(travel(world), DEFAULT_TRAVEL);
        let out = preview_sun_method(
            world,
            &json!({ "altitude_deg": 60.0, "azimuth_deg": 90.0, "open": true }),
        )
        .expect("set");
        assert!(
            close(out["altitude_deg"].as_f64().unwrap_or(0.0) as f32, 60.0),
            "{out}"
        );
        assert_eq!(out["open"], true);
        assert_eq!(out["shown"], true);
        let expected = PreviewSun::from_angles(60.0, 90.0).travel;
        assert_eq!(travel(world), expected);
        assert!(
            world
                .get_resource::<UndoStack>()
                .is_none_or(|s| s.undo_depth() == 0)
        );
        // One angle alone keeps the other.
        let out = preview_sun_method(world, &json!({ "azimuth_deg": 180.0 })).expect("azimuth");
        assert!(
            close(out["altitude_deg"].as_f64().unwrap_or(0.0) as f32, 60.0),
            "{out}"
        );
        let out = preview_sun_method(world, &json!({ "reset": true })).expect("reset");
        assert_eq!(out["direction"], json!(DEFAULT_TRAVEL));
        for params in [
            json!({ "altitude_deg": 91.0 }),
            json!({ "direction": [0, 0, 0] }),
            json!({ "direction": [1, 2] }),
            json!({ "reset": true, "azimuth_deg": 3.0 }),
            json!({ "open": 1 }),
        ] {
            let error = preview_sun_method(world, &params).expect_err("refused");
            assert_eq!(code(&error), "preview_sun_bad_params", "{params}");
        }
    }

    /// GIZ-18: Add to level is one undo step: a Sun light aimed like the preview, the sky clock
    /// cleared; one undo takes both back, one redo restores both; a level with a sun refuses.
    #[test]
    fn giz18_add_to_level_is_one_undo_step() {
        let mut app = app();
        let world = app.world_mut();
        let mut settings = LevelSettings::default();
        settings.atmosphere.time_of_day = Some(LevelTimeOfDay::default());
        world.insert_resource(settings.clone());
        world.insert_resource(PreviewSun::from_angles(45.0, 270.0));
        let out = preview_sun_add_method(world, &json!({})).expect("added");
        assert_eq!(out["cleared_time_of_day"], true, "{out}");
        assert_eq!(out["level_has_sun"], true, "{out}");
        assert_eq!(out["shown"], false, "{out}");
        let lights = suns(world);
        assert_eq!(lights.len(), 1);
        let expected = PreviewSun::from_angles(45.0, 270.0);
        let toward = expected.toward_light();
        assert!(
            (0..3).all(|i| close(lights[0].direction[i], -toward[i])),
            "{:?}",
            lights[0].direction
        );
        assert_eq!(lights[0].illuminance, PREVIEW_LUX);
        assert!(current_settings(world).atmosphere.time_of_day.is_none());
        let mut stack = world.remove_resource::<UndoStack>().expect("stack");
        assert_eq!(stack.undo_depth(), 1);
        assert_eq!(stack.next_undo().as_deref(), Some("Add preview sun and sky"));
        assert!(stack.undo(world));
        assert!(suns(world).is_empty());
        assert_eq!(current_settings(world), settings);
        assert!(stack.redo(world));
        assert_eq!(suns(world).len(), 1);
        assert!(current_settings(world).atmosphere.time_of_day.is_none());
        world.insert_resource(stack);
        let error = preview_sun_add_method(world, &json!({})).expect_err("a sun exists");
        assert_eq!(code(&error), "preview_sun_level_has_sun");
        assert_eq!(suns(world).len(), 1);
    }

    /// A level without a sky clock adds only the light (no level-settings edit).
    #[test]
    fn add_without_a_clock_leaves_the_settings_alone() {
        let mut app = app();
        let world = app.world_mut();
        let added = add_to_level(world).expect("added");
        assert!(!added.cleared_time_of_day);
        assert_eq!(world.resource::<Selection>().primary(), Some(added.entity));
        assert!(world.get_resource::<LevelSettings>().is_none());
    }

    #[test]
    fn the_schema_rows_split_view_state_from_the_edit() {
        let rows = methods();
        assert_eq!(rows.len(), 2);
        assert!(!rows[0].0.mutating);
        assert!(rows[1].0.mutating);
        assert_eq!(rows[1].0.permission, Permission::EditScene);
    }
}
