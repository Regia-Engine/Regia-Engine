// SPDX-License-Identifier: MPL-2.0
//! Navigation bake settings (ADR-8431).
//!
//! The panel edits the open level's `StreamNavCook` (one agent, the hull constructors, and the
//! shared voxel fields) and bakes through `nav.bake`. Undo restores the cook. The streamed cook
//! and the tile cache still build the top layer only.

use regia_ecs::prelude::*;
use regia_ecs::reflect::{AppTypeRegistry, PartialReflect, TypePath};
use regia_ecs::serialize::ReflectCodec;
use regia_nav::NavAgentParams;
use regia_scene::level::{Level, LevelLibrary, LevelManager};
use regia_scene::streaming::{LevelStreaming, StreamNavCook};
use serde_json::json;

use crate::agent_parity::{self as parity};
use crate::command::{EditorCommand, UndoStack, downcast_to};

/// A hull the panel can write onto the level's single cook.
///
/// `Custom` is the cook that matches none of the constructors. Choosing it does not write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NavHullClass {
    /// `NavAgentParams::pilot`.
    Pilot,
    /// `NavAgentParams::for_radius(1.5)`.
    Walker,
    /// `NavAgentParams::hover(2.5)`.
    Hover25,
    /// `NavAgentParams::hover(3.6)`.
    Hover36,
    /// `NavAgentParams::hover(4.5)`.
    Hover45,
    /// The cook's agent fields match no constructor.
    Custom,
}

/// Counts from one finished bake.
#[derive(Clone, Debug)]
pub struct BakeReport {
    /// The build and the requested tiles succeeded.
    pub ok: bool,
    /// Polygons in the requested scope.
    pub polys: usize,
    /// Tiles in the requested scope.
    pub tiles: usize,
    /// Source triangles the gather read.
    pub triangles: usize,
    /// Milliseconds the worker spent after any test hold. Evidence, not a test assertion.
    pub bake_ms: u64,
    /// `level` or `tiles`.
    pub scope: &'static str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EditKind {
    Drag,
    Hull,
}

struct NavCookEdit {
    had: bool,
    before: Option<LevelStreaming>,
    after: LevelStreaming,
    /// Raw library text before the edit. `None` means the key was absent.
    library_before: Option<String>,
    kind: EditKind,
}

impl EditorCommand for NavCookEdit {
    fn apply(&mut self, world: &mut World) {
        world.insert_resource(self.after.clone());
        mirror(world, &self.after);
    }

    fn revert(&mut self, world: &mut World) {
        if self.had {
            if let Some(before) = self.before.clone() {
                world.insert_resource(before);
            }
        } else {
            world.remove_resource::<LevelStreaming>();
        }
        restore_library(world, self.library_before.as_deref());
    }

    fn merge(&mut self, next: &dyn EditorCommand) -> bool {
        let Some(next) = downcast_to::<Self>(next) else {
            return false;
        };
        if self.kind != EditKind::Drag || next.kind != EditKind::Drag {
            return false;
        }
        self.after = next.after.clone();
        true
    }

    fn description(&self) -> String {
        "Navigation bake settings".to_owned()
    }
}

#[derive(Resource, Default)]
struct NavBakePanel {
    open: bool,
    handled_frame: Option<u64>,
    pending: Option<String>,
    last: Option<BakeReport>,
    error: Option<String>,
}

fn positive(name: &str, value: f32) -> Result<(), String> {
    if value.is_finite() && value > 0.0 {
        Ok(())
    } else {
        Err(format!("{name} must be finite and positive"))
    }
}

fn non_negative(name: &str, value: f32) -> Result<(), String> {
    if value.is_finite() && value >= 0.0 {
        Ok(())
    } else {
        Err(format!("{name} must be finite and at least 0"))
    }
}

fn slope_ok(value: f32) -> Result<(), String> {
    if value.is_finite() && value > 0.0 && value <= std::f32::consts::PI {
        Ok(())
    } else {
        Err("slope must be finite, greater than 0 and at most pi".to_owned())
    }
}

fn tile_ok(value: u32) -> Result<(), String> {
    if (1..=4096).contains(&value) {
        Ok(())
    } else {
        Err("tile size must be from 1 to 4096".to_owned())
    }
}

fn bits_eq(left: f32, right: f32) -> bool {
    left.to_bits() == right.to_bits()
}

fn agent_matches(cook: &StreamNavCook, agent: &NavAgentParams) -> bool {
    bits_eq(cook.agent_radius, agent.radius)
        && bits_eq(cook.agent_height, agent.height)
        && bits_eq(cook.agent_max_climb, agent.max_climb)
        && bits_eq(cook.agent_max_slope, agent.max_slope)
}

fn classify(cook: &StreamNavCook) -> NavHullClass {
    if agent_matches(cook, &NavAgentParams::hover(2.5)) {
        NavHullClass::Hover25
    } else if agent_matches(cook, &NavAgentParams::hover(3.6)) {
        NavHullClass::Hover36
    } else if agent_matches(cook, &NavAgentParams::hover(4.5)) {
        NavHullClass::Hover45
    } else if agent_matches(cook, &NavAgentParams::for_radius(1.5)) {
        NavHullClass::Walker
    } else if agent_matches(cook, &NavAgentParams::pilot()) {
        NavHullClass::Pilot
    } else {
        NavHullClass::Custom
    }
}

fn agent_of(class: NavHullClass) -> NavAgentParams {
    match class {
        NavHullClass::Pilot => NavAgentParams::pilot(),
        NavHullClass::Walker => NavAgentParams::for_radius(1.5),
        NavHullClass::Hover25 => NavAgentParams::hover(2.5),
        NavHullClass::Hover36 => NavAgentParams::hover(3.6),
        NavHullClass::Hover45 => NavAgentParams::hover(4.5),
        NavHullClass::Custom => NavAgentParams::default(),
    }
}

fn streaming_key() -> &'static str {
    LevelStreaming::type_path()
}

fn current_level(world: &World) -> Option<regia_scene::level::LevelId> {
    world
        .get_resource::<LevelManager>()
        .and_then(LevelManager::current)
}

fn library_raw(world: &World) -> Option<String> {
    let id = current_level(world)?;
    let level = world.get_resource::<LevelLibrary>()?.get(id)?;
    level
        .scene
        .resources
        .get(streaming_key())
        .map(|raw| raw.get_ron().to_owned())
}

fn ron_of(world: &World, streaming: &LevelStreaming) -> Option<String> {
    let registry = world.get_resource::<AppTypeRegistry>().cloned()?;
    let registry = registry.read();
    let mut codec = ReflectCodec::new(&registry);
    codec.to_ron_typed(streaming.as_partial_reflect()).ok()
}

fn put_library(world: &mut World, raw: Option<&str>) {
    let Some(id) = current_level(world) else {
        return;
    };
    let Some(existing) = world
        .get_resource::<LevelLibrary>()
        .and_then(|library| library.get(id).cloned())
    else {
        return;
    };
    let mut level: Level = (*existing).clone();
    let key = streaming_key();
    match raw {
        None => {
            level.scene.resources.remove(key);
        }
        Some(text) => {
            let Ok(value) = ron::value::RawValue::from_ron(text.trim_end()) else {
                return;
            };
            level.scene.resources.insert(key.to_owned(), value.to_owned());
        }
    }
    world.resource_mut::<LevelLibrary>().insert(level);
}

fn mirror(world: &mut World, streaming: &LevelStreaming) {
    let Some(text) = ron_of(world, streaming) else {
        return;
    };
    put_library(world, Some(&text));
}

fn restore_library(world: &mut World, raw: Option<&str>) {
    put_library(world, raw);
}

fn push_edit(world: &mut World, command: NavCookEdit) {
    if world.get_resource::<UndoStack>().is_none() {
        world.insert_resource(UndoStack::new());
    }
    world.resource_scope(|_world, mut stack: Mut<UndoStack>| {
        stack.push(Box::new(command));
    });
}

fn blank_streaming() -> LevelStreaming {
    LevelStreaming {
        nav: Some(StreamNavCook::default()),
        ..LevelStreaming::default()
    }
}

fn apply_cook(
    world: &mut World,
    kind: EditKind,
    edit: impl FnOnce(&mut StreamNavCook),
) -> Result<(), String> {
    let before = world.get_resource::<LevelStreaming>().cloned();
    let had = before.is_some();
    let mut after = before.clone().unwrap_or_else(blank_streaming);
    let mut cook = after.nav.unwrap_or_default();
    edit(&mut cook);
    after.nav = Some(cook);
    if before.as_ref() == Some(&after) {
        return Ok(());
    }
    let library_before = library_raw(world);
    world.insert_resource(after.clone());
    mirror(world, &after);
    push_edit(
        world,
        NavCookEdit {
            had,
            before,
            after,
            library_before,
            kind,
        },
    );
    Ok(())
}

/// Sets the agent radius on the level cook. `Err` when the value is not finite and positive.
///
/// # Errors
///
/// The radius is not finite or is not greater than zero. The cook is unchanged.
pub fn edit_agent_radius(world: &mut World, radius: f32) -> Result<(), String> {
    positive("radius", radius)?;
    apply_cook(world, EditKind::Drag, |cook| cook.agent_radius = radius)
}

fn edit_height(world: &mut World, height: f32) -> Result<(), String> {
    positive("height", height)?;
    apply_cook(world, EditKind::Drag, |cook| cook.agent_height = height)
}

fn edit_climb(world: &mut World, climb: f32) -> Result<(), String> {
    non_negative("max climb", climb)?;
    apply_cook(world, EditKind::Drag, |cook| cook.agent_max_climb = climb)
}

fn edit_slope(world: &mut World, slope: f32) -> Result<(), String> {
    slope_ok(slope)?;
    apply_cook(world, EditKind::Drag, |cook| cook.agent_max_slope = slope)
}

fn edit_cell(world: &mut World, cell: f32) -> Result<(), String> {
    positive("cell size", cell)?;
    apply_cook(world, EditKind::Drag, |cook| cook.cell_size = cell)
}

fn edit_cell_height(world: &mut World, cell_height: f32) -> Result<(), String> {
    positive("cell height", cell_height)?;
    apply_cook(world, EditKind::Drag, |cook| cook.cell_height = cell_height)
}

fn edit_border(world: &mut World, border: f32) -> Result<(), String> {
    non_negative("border", border)?;
    apply_cook(world, EditKind::Drag, |cook| cook.border_size = border)
}

fn edit_tile(world: &mut World, tile: u32) -> Result<(), String> {
    tile_ok(tile)?;
    apply_cook(world, EditKind::Drag, |cook| cook.tile_size = tile)
}

/// Writes a hull constructor onto the cook. `Custom` and the hull already selected do not write
/// and do not push undo. Voxel fields stay. `enabled` stays as it was.
pub fn select_hull(world: &mut World, class: NavHullClass) {
    if class == NavHullClass::Custom {
        return;
    }
    let cook = world
        .get_resource::<LevelStreaming>()
        .and_then(|streaming| streaming.nav)
        .unwrap_or_default();
    if classify(&cook) == class {
        return;
    }
    let agent = agent_of(class);
    let _ = apply_cook(world, EditKind::Hull, |cook| {
        cook.agent_radius = agent.radius;
        cook.agent_height = agent.height;
        cook.agent_max_climb = agent.max_climb;
        cook.agent_max_slope = agent.max_slope;
    });
}

/// Queues a bake of `scope` (`level` or `tiles`) for the next [`poll`].
pub fn request_bake(world: &mut World, scope: &str) {
    let mut panel = world.get_resource_or_insert_with(NavBakePanel::default);
    if scope == "level" || scope == "tiles" {
        panel.pending = Some(scope.to_owned());
        panel.error = None;
    } else {
        panel.error = Some("bad_params".to_owned());
    }
}

fn report_from(output: &regia_agent::nav_bake::NavBakeOutput) -> BakeReport {
    BakeReport {
        ok: output.ok,
        polys: output.polys,
        tiles: output.tiles,
        triangles: output.triangles,
        bake_ms: output.bake_ms,
        scope: output.scope,
    }
}

fn install_finished(world: &mut World, output: regia_agent::nav_bake::NavBakeOutput) -> BakeReport {
    let report = report_from(&output);
    if output.ok
        && crate::nav_preview::mesh_is_ours(world)
        && let Some(mesh) = output.mesh
    {
        let _span = tracing::info_span!(target: "regia_editor", "nav_bake_finish").entered();
        crate::nav_preview::install(
            world,
            mesh,
            (output.params, output.settings, output.triangles),
            output.level,
        );
    }
    if let Some(mut panel) = world.get_resource_mut::<NavBakePanel>() {
        panel.last = Some(report.clone());
        panel.error = if report.ok { None } else { output.reason.clone() };
    }
    report
}

/// Installs a finished bake, or starts the queued one. `None` while a bake is still running.
#[must_use]
pub fn poll(world: &mut World) -> Option<BakeReport> {
    if let Some(output) = regia_agent::nav_bake::take_finished(world) {
        return Some(install_finished(world, output));
    }
    let pending = world
        .get_resource_mut::<NavBakePanel>()
        .and_then(|mut panel| panel.pending.take());
    let scope = pending?;
    match regia_agent::nav_bake::bake(world, &json!({ "scope": scope })) {
        Ok(value) => {
            if value.get("state").and_then(|state| state.as_str()) == Some("done")
                && let Some(output) = regia_agent::nav_bake::take_finished(world)
            {
                return Some(install_finished(world, output));
            }
            None
        }
        Err(err) => {
            if let Some(mut panel) = world.get_resource_mut::<NavBakePanel>() {
                panel.error = Some(err.message);
            }
            None
        }
    }
}

/// Opens the Navigation bake window.
pub(crate) fn open(world: &mut World) {
    world.get_resource_or_insert_with(NavBakePanel::default).open = true;
}

/// Tools ▸ Navigation bake. Opens the window and returns no toast.
pub(crate) fn menu_item(ui: &mut egui::Ui, world: &mut World) -> Option<String> {
    if parity::action_menu_item(ui, &parity::TOOLS_NAV_BAKE).clicked() {
        open(world);
    }
    None
}

fn drag(ui: &mut egui::Ui, value: &mut f32, speed: f64, suffix: &str) -> bool {
    ui.add(egui::DragValue::new(value).speed(speed).suffix(suffix))
        .changed()
}

fn noted(panel: &mut NavBakePanel, result: Result<(), String>) {
    if let Err(err) = result {
        panel.error = Some(err);
    }
}

fn draw_fields(ui: &mut egui::Ui, world: &mut World, panel: &mut NavBakePanel, cook: &StreamNavCook) {
    let class = classify(cook);
    for (hull, label) in [
        (NavHullClass::Pilot, "Pilot"),
        (NavHullClass::Walker, "Walker"),
        (NavHullClass::Hover25, "Hover 2.5"),
        (NavHullClass::Hover36, "Hover 3.6"),
        (NavHullClass::Hover45, "Hover 4.5"),
        (NavHullClass::Custom, "Custom"),
    ] {
        if parity::action_selectable(ui, &parity::NAV_BAKE_HULL, label, class == hull).clicked() {
            select_hull(world, hull);
        }
    }
    ui.horizontal(|ui| {
        ui.label(tr!("ed-nav-bake-panel-radius", "Radius"));
        let mut value = cook.agent_radius;
        if drag(ui, &mut value, 0.01, " m") {
            noted(panel, edit_agent_radius(world, value));
        }
    });
    ui.horizontal(|ui| {
        ui.label(tr!("ed-nav-bake-panel-height", "Height"));
        let mut value = cook.agent_height;
        if drag(ui, &mut value, 0.01, " m") {
            noted(panel, edit_height(world, value));
        }
    });
    ui.horizontal(|ui| {
        ui.label(tr!("ed-nav-bake-panel-max-climb", "Max climb"));
        let mut value = cook.agent_max_climb;
        if drag(ui, &mut value, 0.01, " m") {
            noted(panel, edit_climb(world, value));
        }
    });
    ui.horizontal(|ui| {
        ui.label(tr!("ed-nav-bake-panel-max-slope", "Max slope"));
        let mut value = cook.agent_max_slope;
        if drag(ui, &mut value, 0.01, " rad") {
            noted(panel, edit_slope(world, value));
        }
    });
    ui.horizontal(|ui| {
        ui.label(tr!("ed-nav-bake-panel-cell-size", "Cell size"));
        let mut value = cook.cell_size;
        if drag(ui, &mut value, 0.01, " m") {
            noted(panel, edit_cell(world, value));
        }
    });
    ui.horizontal(|ui| {
        ui.label(tr!("ed-nav-bake-panel-cell-height", "Cell height"));
        let mut value = cook.cell_height;
        if drag(ui, &mut value, 0.01, " m") {
            noted(panel, edit_cell_height(world, value));
        }
    });
    ui.horizontal(|ui| {
        ui.label(tr!("ed-nav-bake-panel-border", "Border"));
        let mut value = cook.border_size;
        if drag(ui, &mut value, 0.01, " m") {
            noted(panel, edit_border(world, value));
        }
    });
    ui.horizontal(|ui| {
        ui.label(tr!("ed-nav-bake-panel-tile-size", "Tile size"));
        let mut value = cook.tile_size as f32;
        if drag(ui, &mut value, 1.0, " cells") && value.is_finite() && (1.0..=4096.0).contains(&value) {
            noted(panel, edit_tile(world, value as u32));
        }
    });
}

/// Draws the Navigation bake window. Bake clicks are one per frame.
pub(crate) fn window(ctx: &egui::Context, world: &mut World) {
    let _ = poll(world);
    let Some(mut panel) = world.remove_resource::<NavBakePanel>() else {
        return;
    };
    if !panel.open {
        world.insert_resource(panel);
        return;
    }
    let mut open = panel.open;
    let mut level_clicked = false;
    let mut tiles_clicked = false;
    let cook = world
        .get_resource::<LevelStreaming>()
        .and_then(|streaming| streaming.nav)
        .unwrap_or_default();
    egui::Window::new(tr!("ed-nav-bake-panel-navigation-bake", "Navigation bake"))
        .open(&mut open)
        .show(ctx, |ui| {
            draw_fields(ui, world, &mut panel, &cook);
            ui.label(tr!(
                "ed-nav-bake-panel-area-costs-nav-area-table",
                "Area costs: nav.area_table"
            ));
            ui.label(tr!(
                "ed-nav-bake-panel-the-streamed-cook-and-the",
                "The streamed cook and the tile cache build the top layer only."
            ));
            level_clicked = parity::action_button(ui, &parity::NAV_BAKE_LEVEL).clicked();
            tiles_clicked = parity::action_button(ui, &parity::NAV_BAKE_TILES).clicked();
            if let Some(report) = &panel.last {
                ui.label(tr!(
                    "ed-nav-bake-panel-polygons-tiles-triangles-ms",
                    "{ $polys } polygons, { $tiles } tiles, { $triangles } triangles, { $bake_ms } ms",
                    polys = report.polys,
                    tiles = report.tiles,
                    triangles = report.triangles,
                    bake_ms = report.bake_ms
                ));
            }
            if let Some(error) = &panel.error {
                ui.label(error);
            }
        });
    panel.open = open;
    let frame = ctx.cumulative_frame_nr();
    if (level_clicked || tiles_clicked) && panel.handled_frame != Some(frame) {
        panel.handled_frame = Some(frame);
        panel.pending = Some(if level_clicked { "level" } else { "tiles" }.to_owned());
        panel.error = None;
    }
    world.insert_resource(panel);
}
