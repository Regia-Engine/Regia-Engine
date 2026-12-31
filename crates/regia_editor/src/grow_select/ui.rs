// SPDX-License-Identifier: MPL-2.0
//! The viewport's grow select tool: a click grows a region, a drag moves, turns or scales it.
//!
//! The tool owns the primary button of the perspective panes while it is on. Its window holds the
//! rules of each kind and the numeric transform; `editor.select_grow` and `editor.grow_transform`
//! do the same without a pointer.

use std::collections::HashSet;

use regia_core::math::{Vec2, Vec3};
use regia_ecs::prelude::*;

use super::agent::cell_at;
use super::sources::{group_offset, visit_positions};
use super::{
    GroupGesture, GroupTransform, GrowError, GrowKind, GrowRules, GrowSeed, GrownGroup, LiveGesture,
    cancel_live, current_group, grow_from, origin_offset, set_group, transform_group,
};
use crate::viewport::{EditorCamera, pick_ray, project_to_screen};

/// Degrees a rotate drag turns per point of horizontal movement.
const TURN_PER_POINT: f32 = 0.5;
/// Rotation step while Ctrl is held, degrees.
const TURN_SNAP: f32 = 15.0;
/// Natural logarithm of the scale per point of horizontal movement.
const SCALE_PER_POINT: f32 = 0.005;
/// Most member marks one pane draws.
const MAX_MARKS: usize = 4096;
/// How far a painted instance may stand from the clicked ground, meters.
const PAINTED_REACH: f32 = 2.0;
/// Half-angle of the cone a splat click searches, as a tangent.
const SPLAT_CONE: f32 = 0.01;

/// What a drag in the viewport does to the group.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DragMode {
    /// Slide over the ground plane; with Shift, up and down.
    #[default]
    Move,
    /// Turn about the vertical.
    Rotate,
    /// Scale about the pivot.
    Scale,
}

#[derive(Debug, Clone, Copy)]
struct Drag {
    pane: egui::Id,
    window: egui::ViewportId,
    /// Last frame its pane was drawn.
    seen_frame: u64,
    mode: DragMode,
    vertical: bool,
    /// Pointer at the start, relative to the pane.
    from: Vec2,
    last: GroupTransform,
}

/// The tool's state.
#[derive(Resource, Debug, Clone)]
pub struct GrowTool {
    /// Whether the tool owns the viewport's primary button.
    pub active: bool,
    /// What a click grows over.
    pub kind: GrowKind,
    /// The rules of each kind, in [`GrowKind::ALL`] order.
    pub rules: [GrowRules; 4],
    /// What a drag does.
    pub mode: DragMode,
    /// Whether a drag places a copy.
    pub copy: bool,
    /// The transform of the window's Move and Copy buttons.
    pub numeric: GroupTransform,
    /// Result of the last action.
    pub message: String,
    drag: Option<Drag>,
    input_frame: Option<u64>,
    input_panes: HashSet<egui::Id>,
    action_frame: Option<u64>,
    mode_frame: Option<u64>,
}

impl Default for GrowTool {
    fn default() -> Self {
        Self {
            active: false,
            kind: GrowKind::default(),
            rules: GrowKind::ALL.map(GrowKind::default_rules),
            mode: DragMode::default(),
            copy: false,
            numeric: GroupTransform::default(),
            message: String::new(),
            drag: None,
            input_frame: None,
            input_panes: HashSet::new(),
            action_frame: None,
            mode_frame: None,
        }
    }
}

impl GrowTool {
    /// Whether the tool is on in `world`.
    #[must_use]
    pub fn is_active(world: &World) -> bool {
        world.get_resource::<Self>().is_some_and(|tool| tool.active)
    }

    fn rules_of(&self, kind: GrowKind) -> GrowRules {
        GrowKind::ALL
            .into_iter()
            .position(|k| k == kind)
            .map_or_else(|| kind.default_rules(), |i| self.rules[i])
    }
}

/// Turns the tool on or off. On turns the terrain and kit painting tools off; off cancels a drag.
pub fn set_active(world: &mut World, on: bool) {
    if on {
        world
            .get_resource_or_insert_with(crate::terrain_tool::TerrainTool::default)
            .active = false;
        if let Some(mut region) = world.get_resource_mut::<crate::terrain_region::TerrainRegion>() {
            region.active = false;
            region.cancel_drag();
        }
        if let Some(mut kit) = world.get_resource_mut::<crate::kit_paint::KitPaint>() {
            kit.active = false;
            kit.cancel_drag();
        }
    } else {
        cancel_live(world);
    }
    let mut tool = world.get_resource_or_insert_with(GrowTool::default);
    tool.active = on;
    tool.drag = None;
}

/// Whether a tool that owns the same button was turned on after this one.
fn displaced(world: &World) -> bool {
    world
        .get_resource::<crate::terrain_tool::TerrainTool>()
        .is_some_and(|t| t.active)
        || world
            .get_resource::<crate::terrain_region::TerrainRegion>()
            .is_some_and(|t| t.active)
        || world
            .get_resource::<crate::kit_paint::KitPaint>()
            .is_some_and(|t| t.active)
}

/// Cancels a drag whose pane is no longer drawn in the window of `ctx`.
pub(crate) fn cancel_hidden(ctx: &egui::Context, world: &mut World) {
    let hidden = world
        .get_resource::<GrowTool>()
        .and_then(|tool| tool.drag)
        .is_some_and(|drag| drag.window == ctx.viewport_id() && drag.seen_frame != ctx.cumulative_frame_nr());
    if hidden {
        cancel_live(world);
        if let Some(mut tool) = world.get_resource_mut::<GrowTool>() {
            tool.drag = None;
        }
        ctx.request_repaint();
    }
}

/// The toolbar switch and, while it is on, the tool's window.
pub fn toolbar(ui: &mut egui::Ui, world: &mut World) {
    let mut active = GrowTool::is_active(world);
    if crate::agent_parity::action_toggle(ui, &crate::agent_parity::GROW_MODE, &mut active).changed() {
        // egui may run a frame's UI twice; only the first pass may flip the switch.
        let frame = ui.ctx().cumulative_frame_nr();
        let mut tool = world.get_resource_or_insert_with(GrowTool::default);
        if tool.mode_frame == Some(frame) {
            active = tool.active;
        } else {
            tool.mode_frame = Some(frame);
            set_active(world, active);
        }
    }
    if active {
        egui::Window::new(tr!("ed-grow-select-title", "Grow select"))
            .vscroll(true)
            .show(ui.ctx(), |ui| panel(ui, world));
    }
}

fn kind_label(kind: GrowKind) -> String {
    match kind {
        GrowKind::Terrain => tr!("ed-grow-select-kind-terrain", "Terrain"),
        GrowKind::Scatter => tr!("ed-grow-select-kind-scatter", "Scatter"),
        GrowKind::Voxel => tr!("ed-grow-select-kind-voxel", "Voxels"),
        GrowKind::Splat => tr!("ed-grow-select-kind-splat", "Splats"),
    }
}

fn mode_label(mode: DragMode) -> String {
    match mode {
        DragMode::Move => tr!("ed-grow-select-drag-move", "Move"),
        DragMode::Rotate => tr!("ed-grow-select-drag-rotate", "Rotate"),
        DragMode::Scale => tr!("ed-grow-select-drag-scale", "Scale"),
    }
}

/// One choice of a row of alternatives.
fn choice<T: PartialEq>(ui: &mut egui::Ui, current: &mut T, value: T, label: String) {
    ui.selectable_value(current, value, label);
}

fn field(ui: &mut egui::Ui, value: &mut f32, range: std::ops::RangeInclusive<f32>, speed: f32, name: &str) {
    let response = ui.add(egui::DragValue::new(value).range(range).speed(speed));
    crate::a11y_audit::named_drag_value(response, name, f64::from(*value));
}

/// A rule's switch and limit. `default` is what switching it back on starts from.
fn rule_row(
    ui: &mut egui::Ui,
    name: &str,
    limit: &mut Option<f32>,
    default: f32,
    range: std::ops::RangeInclusive<f32>,
    speed: f32,
) {
    ui.horizontal(|ui| {
        let mut on = limit.is_some();
        if ui.checkbox(&mut on, name).changed() {
            *limit = on.then_some(default);
        }
        if let Some(value) = limit {
            field(ui, value, range, speed, name);
        }
    });
}

fn rules_ui(ui: &mut egui::Ui, kind: GrowKind, rules: &mut GrowRules) {
    let label = match kind {
        GrowKind::Terrain | GrowKind::Voxel => {
            tr!("ed-grow-select-rule-material", "Stop at another material")
        }
        GrowKind::Scatter => tr!("ed-grow-select-rule-mesh", "Stop at another mesh"),
        GrowKind::Splat => tr!("ed-grow-select-rule-label", "Stop at another label"),
    };
    ui.checkbox(&mut rules.label, label);
    rule_row(
        ui,
        &tr!("ed-grow-select-rule-height", "Height step (m)"),
        &mut rules.height_step,
        1.0,
        0.0..=1000.0,
        0.05,
    );
    rule_row(
        ui,
        &tr!("ed-grow-select-rule-angle", "Normal angle (degrees)"),
        &mut rules.normal_angle,
        30.0,
        0.0..=180.0,
        0.5,
    );
    rule_row(
        ui,
        &tr!("ed-grow-select-rule-distance", "Distance from seed (m)"),
        &mut rules.max_distance,
        50.0,
        0.0..=100_000.0,
        0.5,
    );
    if matches!(kind, GrowKind::Scatter | GrowKind::Splat) {
        ui.horizontal(|ui| {
            let name = tr!("ed-grow-select-link", "Neighbor distance (m)");
            ui.label(&name);
            field(ui, &mut rules.link_distance, 0.001..=10_000.0, 0.05, &name);
        });
    }
}

fn transform_ui(ui: &mut egui::Ui, transform: &mut GroupTransform) {
    ui.horizontal(|ui| {
        ui.label(tr!("ed-grow-select-move-by", "Move by (m)"));
        for (value, name) in [
            (&mut transform.translate.x, "X"),
            (&mut transform.translate.y, "Y"),
            (&mut transform.translate.z, "Z"),
        ] {
            field(ui, value, -100_000.0..=100_000.0, 0.1, name);
        }
    });
    ui.horizontal(|ui| {
        let name = tr!("ed-grow-select-turn-by", "Turn by (degrees)");
        ui.label(&name);
        field(ui, &mut transform.degrees, -360.0..=360.0, 1.0, &name);
    });
    ui.horizontal(|ui| {
        let name = tr!("ed-grow-select-scale-by", "Scale by");
        ui.label(&name);
        field(ui, &mut transform.scale, 0.01..=100.0, 0.01, &name);
    });
}

/// The tool's window.
pub fn panel(ui: &mut egui::Ui, world: &mut World) {
    use crate::agent_parity::{self as parity, action_button};
    let _span = tracing::trace_span!("grow_select.panel").entered();
    let mut tool = world.get_resource_or_insert_with(GrowTool::default).clone();
    ui.horizontal(|ui| {
        for kind in GrowKind::ALL {
            choice(ui, &mut tool.kind, kind, kind_label(kind));
        }
    });
    let kind = tool.kind;
    for (each, rules) in GrowKind::ALL.into_iter().zip(&mut tool.rules) {
        if each == kind {
            rules_ui(ui, kind, rules);
        }
    }
    ui.separator();
    ui.horizontal(|ui| {
        ui.label(tr!("ed-grow-select-drag", "Drag"));
        for mode in [DragMode::Move, DragMode::Rotate, DragMode::Scale] {
            choice(ui, &mut tool.mode, mode, mode_label(mode));
        }
        ui.checkbox(&mut tool.copy, tr!("ed-grow-select-copy", "Copy"));
    });
    transform_ui(ui, &mut tool.numeric);
    let mut run = None;
    ui.horizontal(|ui| {
        if action_button(ui, &parity::GROW_MOVE).clicked() {
            run = Some(Act::Transform { copy: false });
        }
        if action_button(ui, &parity::GROW_COPY).clicked() {
            run = Some(Act::Transform { copy: true });
        }
        if action_button(ui, &parity::GROW_CLEAR).clicked() {
            run = Some(Act::Clear);
        }
    });
    ui.label(tr!(
        "ed-grow-select-hint",
        "Click: grow. Drag: edit the group (Shift: up and down, Ctrl: 15 degree steps). Escape: cancel."
    ));
    ui.label(&tool.message);
    let frame = ui.ctx().cumulative_frame_nr();
    let act = run.filter(|_| tool.action_frame != Some(frame));
    if act.is_some() {
        tool.action_frame = Some(frame);
        tool.drag = None;
    }
    let numeric = tool.numeric;
    world.insert_resource(tool);
    if let Some(act) = act {
        cancel_live(world);
        let message = match act {
            Act::Clear => {
                set_group(world, None);
                String::new()
            }
            Act::Transform { copy } => match transform_group(world, copy, None, &numeric) {
                Ok(_) => count_message(world),
                Err(err) => err.to_string(),
            },
        };
        say(world, message);
    }
}

#[derive(Clone, Copy)]
enum Act {
    Transform { copy: bool },
    Clear,
}

fn say(world: &mut World, message: String) {
    if let Some(mut tool) = world.get_resource_mut::<GrowTool>() {
        tool.message = message;
    }
}

fn count_message(world: &World) -> String {
    let count = current_group(world).map_or(0, |g| g.len());
    tr!("ed-grow-select-count", "{ $count } in the group", count = count)
}

/// The seed of `kind` under a viewport ray in scene coordinates.
pub fn seed_under(
    world: &mut World,
    kind: GrowKind,
    origin: Vec3,
    direction: Vec3,
) -> Result<GrowSeed, GrowError> {
    let miss = || GrowError::Seed(tr!("ed-grow-select-miss", "Nothing to grow under the pointer"));
    let mesh = |world: &World| {
        crate::picking::raycast_world(world, origin, direction, crate::picking::FaceCull::None, &|e| {
            crate::viewport_ops::pickable(world, e)
        })
    };
    match kind {
        GrowKind::Terrain => {
            let (terrain, at) =
                crate::terrain_tool::pick_terrain(world, origin, direction).ok_or_else(miss)?;
            let cell = cell_at(world, terrain, at.x, at.z)?;
            Ok(GrowSeed::Terrain { terrain, cell })
        }
        GrowKind::Voxel => mesh(world)
            .map(|hit| GrowSeed::Voxel { entity: hit.owner })
            .ok_or_else(miss),
        GrowKind::Scatter => {
            let ground = crate::terrain_tool::pick_terrain(world, origin, direction);
            let offset = origin_offset(world);
            let reach = ground.map_or(f32::INFINITY, |(_, at)| (at - offset).distance(origin));
            if let Some(hit) = mesh(world).filter(|hit| hit.distance <= reach) {
                return Ok(GrowSeed::Instance { entity: hit.owner });
            }
            let (terrain, at) = ground.ok_or_else(miss)?;
            painted_near(world, terrain, at).ok_or_else(miss)
        }
        GrowKind::Splat => {
            let points = super::sources::points(world)?;
            let mut best: Option<(f32, u32)> = None;
            for (index, point) in points.positions().iter().enumerate() {
                let along = (*point - origin).dot(direction);
                if along > 0.0
                    && best.is_none_or(|b| along < b.0)
                    && point.distance(origin + direction * along) <= along * SPLAT_CONE
                {
                    best = Some((along, index as u32));
                }
            }
            best.map(|(_, index)| GrowSeed::Splat { index }).ok_or_else(miss)
        }
    }
}

/// The painted instance nearest to map position `at`.
fn painted_near(world: &World, terrain: Entity, at: Vec3) -> Option<GrowSeed> {
    let store = &world.get::<regia_terrain::TerrainScatterPaint>(terrain)?.0;
    let mut best: Option<(f32, &str, u64)> = None;
    let classes = store.report();
    for class in &classes {
        for instance in store.instances(&class.name) {
            let distance = Vec3::from_array(instance.position).distance(at);
            if distance <= PAINTED_REACH && best.is_none_or(|b| distance < b.0) {
                best = Some((distance, &class.name, instance.id));
            }
        }
    }
    best.map(|(_, class, id)| GrowSeed::Painted {
        terrain,
        class: class.to_owned(),
        id,
    })
}

/// Where a ray crosses the plane through `point` with `normal`.
fn on_plane(ray: (Vec3, Vec3), point: Vec3, normal: Vec3) -> Option<Vec3> {
    let slope = ray.1.dot(normal);
    let t = (point - ray.0).dot(normal) / slope;
    (slope.abs() > 1e-4 && t.is_finite() && t > 0.0).then(|| ray.0 + ray.1 * t)
}

/// The transform of a drag from `drag.from` to `to`; `None` while a move points past the horizon.
fn drag_transform(
    camera: &EditorCamera,
    size: Vec2,
    pivot: Vec3,
    drag: &Drag,
    to: Vec2,
    snap: bool,
) -> Option<GroupTransform> {
    let moved = to - drag.from;
    let mut transform = GroupTransform::default();
    match drag.mode {
        DragMode::Move => {
            let from = pick_ray(camera, drag.from, size);
            let to = pick_ray(camera, to, size);
            if drag.vertical {
                let normal = Vec3::new(from.1.x, 0.0, from.1.z).try_normalize()?;
                let rise = on_plane(to, pivot, normal)? - on_plane(from, pivot, normal)?;
                transform.translate.y = rise.y;
            } else {
                transform.translate = on_plane(to, pivot, Vec3::Y)? - on_plane(from, pivot, Vec3::Y)?;
                transform.translate.y = 0.0;
            }
        }
        DragMode::Rotate => {
            let degrees = moved.x * TURN_PER_POINT;
            transform.degrees = if snap {
                (degrees / TURN_SNAP).round() * TURN_SNAP
            } else {
                degrees
            };
        }
        DragMode::Scale => transform.scale = (moved.x * SCALE_PER_POINT).exp().clamp(0.01, 100.0),
    }
    Some(transform)
}

/// Runs the tool in one perspective pane. Returns whether it owns the pane's pointer.
pub fn viewport_input(
    ui: &egui::Ui,
    world: &mut World,
    response: &egui::Response,
    camera: &EditorCamera,
    size: Vec2,
) -> bool {
    if !GrowTool::is_active(world) {
        return false;
    }
    if displaced(world) {
        set_active(world, false);
        return false;
    }
    let frame = ui.ctx().cumulative_frame_nr();
    {
        let mut tool = world.get_resource_or_insert_with(GrowTool::default);
        if let Some(drag) = tool.drag.as_mut().filter(|d| d.pane == response.id) {
            drag.seen_frame = frame;
        }
        if tool.input_frame != Some(frame) {
            tool.input_panes.clear();
            tool.input_frame = Some(frame);
        }
        if !tool.input_panes.insert(response.id) {
            return true;
        }
    }
    let Some(tool) = world.get_resource::<GrowTool>().cloned() else {
        return false;
    };
    let keys = response.has_focus() || (response.hovered() && !ui.ctx().egui_wants_keyboard_input());
    if keys && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
        if cancel_live(world) {
            if let Some(mut tool) = world.get_resource_mut::<GrowTool>() {
                tool.drag = None;
            }
        } else {
            set_active(world, false);
        }
        return true;
    }
    let local = |p: egui::Pos2| {
        let d = p - response.rect.left_top();
        Vec2::new(d.x, d.y)
    };
    let modifiers = ui.input(|i| i.modifiers);
    if let Some(drag) = tool.drag.filter(|d| d.pane == response.id) {
        let pointer = ui.input(|i| i.pointer.latest_pos()).map(local);
        drag_step(world, camera, size, drag, pointer, modifiers.ctrl);
        if !ui.input(|i| i.pointer.primary_down()) {
            finish_drag(world);
        }
        return true;
    }
    // Alt with the primary button orbits the camera.
    if tool.drag.is_some() || modifiers.alt {
        return true;
    }
    if response.drag_started_by(egui::PointerButton::Primary) {
        response.request_focus();
        if let Some(from) = ui.input(|i| i.pointer.press_origin()).map(local) {
            let drag = Drag {
                pane: response.id,
                window: ui.ctx().viewport_id(),
                seen_frame: frame,
                mode: tool.mode,
                vertical: modifiers.shift,
                from,
                last: GroupTransform::default(),
            };
            begin_drag(world, drag, tool.copy);
        }
    } else if response.clicked()
        && let Some(at) = response.interact_pointer_pos().map(local)
    {
        response.request_focus();
        let (origin, direction) = pick_ray(camera, at, size);
        grow_at(world, origin, direction);
    }
    true
}

/// Grows from what a ray hits, with the tool's kind and rules.
pub fn grow_at(world: &mut World, origin: Vec3, direction: Vec3) {
    let tool = world.get_resource_or_insert_with(GrowTool::default).clone();
    let grown = seed_under(world, tool.kind, origin, direction)
        .and_then(|seed| grow_from(world, &seed, &tool.rules_of(tool.kind)));
    let message = match grown {
        Ok(group) => {
            set_group(world, Some(group));
            count_message(world)
        }
        Err(err) => err.to_string(),
    };
    say(world, message);
}

fn begin_drag(world: &mut World, drag: Drag, copy: bool) {
    match GroupGesture::begin(world, copy, None) {
        Ok(gesture) => {
            world.insert_resource(LiveGesture(Some(gesture)));
            let mut tool = world.get_resource_or_insert_with(GrowTool::default);
            tool.drag = Some(drag);
            tool.message.clear();
        }
        Err(err) => say(world, err.to_string()),
    }
}

fn drag_step(
    world: &mut World,
    camera: &EditorCamera,
    size: Vec2,
    drag: Drag,
    pointer: Option<Vec2>,
    snap: bool,
) {
    // Something else (a save, an agent call) may have cancelled the gesture.
    let Some(mut gesture) = world
        .get_resource_mut::<LiveGesture>()
        .and_then(|mut slot| slot.0.take())
    else {
        return;
    };
    let pivot = gesture.pivot() - group_offset(world, gesture.group());
    let next = pointer.and_then(|to| drag_transform(camera, size, pivot, &drag, to, snap));
    if let Some(next) = next.filter(|next| *next != drag.last) {
        let message = match gesture.preview(world, &next) {
            Ok(()) => String::new(),
            Err(err) => err.to_string(),
        };
        if let Some(mut tool) = world.get_resource_mut::<GrowTool>() {
            tool.message = message;
            if let Some(drag) = &mut tool.drag {
                drag.last = next;
            }
        }
    }
    world.insert_resource(LiveGesture(Some(gesture)));
}

fn finish_drag(world: &mut World) {
    let gesture = world
        .get_resource_mut::<LiveGesture>()
        .and_then(|mut slot| slot.0.take());
    if let Some(mut tool) = world.get_resource_mut::<GrowTool>() {
        tool.drag = None;
    }
    if let Some(gesture) = gesture {
        match gesture.commit(world) {
            Ok(true) => {
                let message = count_message(world);
                say(world, message);
            }
            Ok(false) => {}
            Err(err) => say(world, err.to_string()),
        }
    }
}

/// What the overlay last drew, so a still group is not walked every frame. It holds the group, so
/// the shared id list cannot be freed and another one take its address.
#[derive(Resource)]
struct GrowMarks {
    group: GrownGroup,
    /// Map or scene positions of the marks.
    points: Vec<Vec3>,
}

/// Whether both groups share one id list.
fn same_list(a: &GrownGroup, b: &GrownGroup) -> bool {
    use std::sync::Arc;
    match (a, b) {
        (
            GrownGroup::Terrain { terrain, cells },
            GrownGroup::Terrain {
                terrain: other,
                cells: others,
            },
        ) => terrain == other && Arc::ptr_eq(cells, others),
        (GrownGroup::Painted { ids, .. }, GrownGroup::Painted { ids: others, .. }) => {
            Arc::ptr_eq(ids, others)
        }
        (GrownGroup::Splats(ids), GrownGroup::Splats(others)) => Arc::ptr_eq(ids, others),
        // Entities move without a new list.
        _ => false,
    }
}

/// Every `stride`-th item so that at most [`MAX_MARKS`] remain.
fn thinned<T: Copy>(items: &[T]) -> Vec<T> {
    let stride = items.len().div_ceil(MAX_MARKS).max(1);
    items.iter().step_by(stride).copied().collect()
}

/// The part of `group` worth a mark: a terrain region's border, or its members, thinned.
fn marked(world: &World, group: &GrownGroup) -> GrownGroup {
    use std::sync::Arc;
    match group {
        GrownGroup::Terrain { terrain, cells } => {
            let width = crate::command::resolve_entity(world, *terrain)
                .and_then(|e| world.get::<regia_terrain::Terrain>(e))
                .map_or(1, |t| t.map.width());
            let member = |cell: Option<u32>| cell.is_some_and(|c| cells.binary_search(&c).is_ok());
            let border: Vec<u32> = cells
                .iter()
                .copied()
                .filter(|&cell| {
                    let col = cell % width;
                    !(member(cell.checked_sub(width))
                        && member(cell.checked_add(width))
                        && col > 0
                        && member(cell.checked_sub(1))
                        && col + 1 < width
                        && member(cell.checked_add(1)))
                })
                .collect();
            GrownGroup::Terrain {
                terrain: *terrain,
                cells: Arc::new(thinned(&border)),
            }
        }
        GrownGroup::Painted { terrain, class, ids } => GrownGroup::Painted {
            terrain: *terrain,
            class: class.clone(),
            ids: Arc::new(thinned(ids)),
        },
        GrownGroup::Instances(ids) => GrownGroup::Instances(Arc::new(thinned(ids))),
        GrownGroup::Voxels(ids) => GrownGroup::Voxels(Arc::new(thinned(ids))),
        GrownGroup::Splats(ids) => GrownGroup::Splats(Arc::new(thinned(ids))),
    }
}

/// Marks the group in one pane.
pub fn paint_overlay(ui: &egui::Ui, world: &mut World, camera: &EditorCamera, rect: egui::Rect) {
    let live = world
        .get_resource::<LiveGesture>()
        .and_then(|live| live.0.as_ref())
        .map(|gesture| gesture.group().clone());
    let Some(group) = live.or_else(|| current_group(world)) else {
        return;
    };
    let _span = tracing::trace_span!("grow_select.overlay").entered();
    let cached = world
        .get_resource::<GrowMarks>()
        .is_some_and(|marks| same_list(&marks.group, &group));
    if !cached {
        let mut points = Vec::new();
        // A group whose members are gone draws nothing; the next gesture reports it.
        if visit_positions(world, &marked(world, &group), |p| points.push(p)).is_err() {
            points.clear();
        }
        world.insert_resource(GrowMarks {
            group: group.clone(),
            points,
        });
    }
    let offset = group_offset(world, &group);
    let color = crate::theme::tokens(world).overlay.selection_outline;
    let painter = ui.painter_at(rect);
    let size = Vec2::new(rect.width(), rect.height());
    let Some(marks) = world.get_resource::<GrowMarks>() else {
        return;
    };
    for point in &marks.points {
        if let Some(p) = project_to_screen(camera, *point - offset, size) {
            painter.circle_filled(rect.left_top() + egui::vec2(p.x, p.y), 2.0, color);
        }
    }
}
