// SPDX-License-Identifier: MPL-2.0
//! Grid-block blockout (ADR-15105). Cubes are pushed and pulled face by face on a movable
//! construction plane. Each cube is an ordinary blockout box brush, so the existing blockout
//! bake turns a group into a mesh. The cursor is view state and stays off the undo stack.

use crate::blockout::{BlockoutBrush, BrushOp, BrushShape};
use crate::command::{CommandGroup, DespawnEntities, EditorCommand, SpawnEntities};
use crate::grid_display::{GridDisplay, GridPlane};
use crate::selection::{SelectMode, Selection};
use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_core::id::Guid;
use regia_core::math::{Affine3A, Vec3, Vec3A};
use regia_ecs::prelude::*;
use regia_scene::prelude::Transform;
use serde_json::{Value, json};

const CELL_LIMIT: i32 = 1_000_000;
const STEP_MIN: f32 = 1e-5;
const STEP_MAX: f32 = 10_000.0;
pub(crate) const GROUP_CAP: usize = 128;
const HINT: &str = "See book/agents/grid-block.md";

/// One step along a grid axis: `i` and `j` lie on the plane, `k` follows its normal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
enum Dir {
    PosI,
    NegI,
    PosJ,
    NegJ,
    #[default]
    PosK,
    NegK,
}

impl Dir {
    fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "+i" => Self::PosI,
            "-i" => Self::NegI,
            "+j" => Self::PosJ,
            "-j" => Self::NegJ,
            "+k" => Self::PosK,
            "-k" => Self::NegK,
            _ => return None,
        })
    }

    fn name(self) -> &'static str {
        match self {
            Self::PosI => "+i",
            Self::NegI => "-i",
            Self::PosJ => "+j",
            Self::NegJ => "-j",
            Self::PosK => "+k",
            Self::NegK => "-k",
        }
    }

    fn delta(self) -> [i32; 3] {
        match self {
            Self::PosI => [1, 0, 0],
            Self::NegI => [-1, 0, 0],
            Self::PosJ => [0, 1, 0],
            Self::NegJ => [0, -1, 0],
            Self::PosK => [0, 0, 1],
            Self::NegK => [0, 0, -1],
        }
    }

    fn opposite(self) -> Self {
        match self {
            Self::PosI => Self::NegI,
            Self::NegI => Self::PosI,
            Self::PosJ => Self::NegJ,
            Self::NegJ => Self::PosJ,
            Self::PosK => Self::NegK,
            Self::NegK => Self::PosK,
        }
    }
}

/// Cursor of the grid tool. View state: not saved and not on the undo stack.
#[derive(Resource, Clone, Debug, PartialEq)]
struct GridBlockCursor {
    cell: [i32; 3],
    dir: Dir,
    count: i32,
    step: f32,
    offset: i32,
    group: String,
    material: u32,
}

impl Default for GridBlockCursor {
    fn default() -> Self {
        Self {
            cell: [0, 0, 0],
            dir: Dir::PosK,
            count: 1,
            step: 1.0,
            offset: 0,
            group: "Grid".into(),
            material: 0,
        }
    }
}

#[derive(Resource, Default)]
struct GridUiLatch {
    frame: Option<u64>,
}

pub(crate) struct Placed {
    pub(crate) entity: Entity,
    pub(crate) brush: BlockoutBrush,
    pub(crate) translation: Vec3,
    pub(crate) identity: bool,
}

struct Overlay {
    cursor: GridBlockCursor,
    plane: GridPlane,
    plane_set: bool,
    ray: Option<(Vec3, Vec3)>,
}

enum Click {
    Plane(&'static str),
    Offset(i32),
    Step(f32),
    Cell([i32; 3]),
    Face(&'static str),
    Count(i32),
    Push,
    Pull,
}

struct Control {
    action: &'static crate::agent_parity::EditorAction,
    kind: Click,
}

fn refused(reason: &str, message: impl Into<String>) -> RpcError {
    RpcError::new(regia_agent::protocol::INVALID_PARAMS, reason, message, HINT)
}

fn depth_of(world: &World) -> usize {
    world
        .get_resource::<crate::command::UndoStack>()
        .map_or(0, |stack| stack.undo_depth())
}

fn view_of(world: &World) -> (GridBlockCursor, GridPlane) {
    let cursor = world
        .get_resource::<GridBlockCursor>()
        .cloned()
        .unwrap_or_default();
    let plane = world
        .get_resource::<GridDisplay>()
        .map(|grid| grid.plane)
        .unwrap_or_default();
    (cursor, plane)
}

fn store_view(world: &mut World, cursor: GridBlockCursor, plane: GridPlane) {
    {
        let mut display = world.get_resource_or_insert_with(GridDisplay::default);
        display.plane = plane;
    }
    world.insert_resource(cursor);
}

fn present(params: &Value, name: &str) -> bool {
    params.get(name).is_some_and(|value| !value.is_null())
}

fn center_ok(point: Vec3) -> bool {
    point.is_finite() && point.abs().max_element() <= 1e6
}

fn cell_center(plane: GridPlane, offset: i32, step: f32, cell: [i32; 3]) -> Option<Vec3> {
    if !step.is_finite() || step <= STEP_MIN || step > STEP_MAX {
        return None;
    }
    if cell.iter().any(|index| index.saturating_abs() > CELL_LIMIT) {
        return None;
    }
    let (u_axis, v_axis) = plane.axes();
    let normal = plane.normal();
    let origin = normal * (offset as f32 * step);
    let center = origin
        + u_axis * ((cell[0] as f32 + 0.5) * step)
        + v_axis * ((cell[1] as f32 + 0.5) * step)
        + normal * ((cell[2] as f32 + 0.5) * step);
    center_ok(center).then_some(center)
}

fn add_dir(cell: [i32; 3], dir: Dir, scale: i32) -> Option<[i32; 3]> {
    let mut out = [0; 3];
    for ((src, delta), slot) in cell.into_iter().zip(dir.delta()).zip(out.iter_mut()) {
        let value = i64::from(src) + i64::from(delta) * i64::from(scale);
        if !(-i64::from(CELL_LIMIT)..=i64::from(CELL_LIMIT)).contains(&value) {
            return None;
        }
        *slot = value as i32;
    }
    Some(out)
}

fn cells_along(start: [i32; 3], dir: Dir, count: i32) -> Option<Vec<[i32; 3]>> {
    if count < 1 {
        return None;
    }
    let mut cells = Vec::with_capacity(count as usize);
    let mut cursor = start;
    cells.push(cursor);
    while cells.len() < count as usize {
        cursor = add_dir(cursor, dir, 1)?;
        cells.push(cursor);
    }
    Some(cells)
}

fn scale_step(step: f32, factor: f32) -> f32 {
    let next = step * factor;
    if !next.is_finite() || next <= STEP_MIN {
        step
    } else if next > STEP_MAX {
        STEP_MAX
    } else {
        next
    }
}

fn shift_cell(cell: [i32; 3], delta: [i32; 3]) -> [i32; 3] {
    let mut out = [0; 3];
    for (slot, (value, delta)) in out.iter_mut().zip(cell.into_iter().zip(delta)) {
        *slot = value.saturating_add(delta).clamp(-CELL_LIMIT, CELL_LIMIT);
    }
    out
}

fn near_identity(affine: Affine3A) -> bool {
    let matrix = affine.matrix3;
    let columns = [
        (matrix.x_axis, Vec3A::X),
        (matrix.y_axis, Vec3A::Y),
        (matrix.z_axis, Vec3A::Z),
    ];
    columns
        .into_iter()
        .all(|(column, axis)| (column - axis).abs().max_element() <= 1e-3)
}

pub(crate) fn placed(world: &mut World) -> Vec<Placed> {
    let rows: Vec<(Entity, BlockoutBrush)> = world
        .query::<(Entity, &BlockoutBrush)>()
        .iter(world)
        .map(|(entity, brush)| (entity, brush.clone()))
        .collect();
    rows.into_iter()
        .map(|(entity, brush)| {
            let affine = crate::hierarchy_ops::world_affine(world, entity);
            Placed {
                entity,
                brush,
                translation: Vec3::from(affine.translation),
                identity: near_identity(affine),
            }
        })
        .collect()
}

pub(crate) fn is_cell(placed: &Placed, group: &str, step: f32, center: Vec3) -> bool {
    let eps = step * 1e-3 + 1e-4;
    placed.brush.shape == BrushShape::Box
        && placed.brush.op == BrushOp::Add
        && placed.brush.group == group
        && placed.identity
        && (placed.brush.size - Vec3::splat(step)).abs().max_element() <= eps
        && (placed.translation - center).abs().max_element() <= eps
}

fn snap_index(coord: f32) -> Option<i32> {
    if !coord.is_finite() {
        return None;
    }
    let rounded = coord.round();
    if (coord - rounded).abs() > 1e-3 {
        return None;
    }
    let index = rounded as i64;
    if !(-i64::from(CELL_LIMIT)..=i64::from(CELL_LIMIT)).contains(&index) {
        return None;
    }
    i32::try_from(index).ok()
}

fn cell_of(plane: GridPlane, offset: i32, step: f32, point: Vec3) -> Option<[i32; 3]> {
    if !step.is_finite() || step <= STEP_MIN {
        return None;
    }
    let (u_axis, v_axis) = plane.axes();
    let normal = plane.normal();
    let local = point - normal * (offset as f32 * step);
    Some([
        snap_index(local.dot(u_axis) / step - 0.5)?,
        snap_index(local.dot(v_axis) / step - 0.5)?,
        snap_index(local.dot(normal) / step - 0.5)?,
    ])
}

fn floor_index(coord: f32) -> Option<i32> {
    if !coord.is_finite() {
        return None;
    }
    let index = coord.floor() as i64;
    if !(-i64::from(CELL_LIMIT)..i64::from(CELL_LIMIT)).contains(&index) {
        return None;
    }
    i32::try_from(index).ok()
}

/// Slab test. Returns the entry distance and the outward normal of the entered face.
/// A ray that starts inside the box (entry at or behind `1e-4`) is not a hit.
pub(crate) fn ray_aabb(origin: Vec3, dir: Vec3, min: Vec3, max: Vec3) -> Option<(f32, Vec3)> {
    let axes = [Vec3::X, Vec3::Y, Vec3::Z];
    let mut t_enter = f32::NEG_INFINITY;
    let mut t_exit = f32::INFINITY;
    let mut enter_normal = Vec3::ZERO;
    for axis in axes {
        let origin_axis = origin.dot(axis);
        let dir_axis = dir.dot(axis);
        let min_axis = min.dot(axis);
        let max_axis = max.dot(axis);
        if dir_axis.abs() <= 1e-8 {
            if origin_axis < min_axis || origin_axis > max_axis {
                return None;
            }
            continue;
        }
        let mut t_min = (min_axis - origin_axis) / dir_axis;
        let mut t_max = (max_axis - origin_axis) / dir_axis;
        let mut normal_min = -axis;
        let mut normal_max = axis;
        if t_min > t_max {
            std::mem::swap(&mut t_min, &mut t_max);
            std::mem::swap(&mut normal_min, &mut normal_max);
        }
        if t_min > t_enter {
            t_enter = t_min;
            enter_normal = normal_min;
        }
        if t_max < t_exit {
            t_exit = t_max;
        }
        if t_enter > t_exit {
            return None;
        }
    }
    if t_enter <= 1e-4 || t_exit < 0.0 {
        return None;
    }
    Some((t_enter, enter_normal))
}

fn normal_to_dir(normal: Vec3, plane: GridPlane) -> Dir {
    let (u_axis, v_axis) = plane.axes();
    let w_axis = plane.normal();
    let choices = [
        (normal.dot(u_axis), Dir::PosI),
        (normal.dot(-u_axis), Dir::NegI),
        (normal.dot(v_axis), Dir::PosJ),
        (normal.dot(-v_axis), Dir::NegJ),
        (normal.dot(w_axis), Dir::PosK),
        (normal.dot(-w_axis), Dir::NegK),
    ];
    let mut best = (f32::NEG_INFINITY, Dir::PosK);
    for (dot, dir) in choices {
        if dot > best.0 {
            best = (dot, dir);
        }
    }
    best.1
}

struct RayPick {
    t: f32,
    cell: [i32; 3],
    outward: Dir,
}

fn closest_cube(rows: &[Placed], over: &Overlay, origin: Vec3, dir: Vec3) -> Option<RayPick> {
    let step = over.cursor.step;
    let half = step * 0.5;
    let mut best: Option<RayPick> = None;
    for row in rows {
        let Some(center) = cell_of(over.plane, over.cursor.offset, step, row.translation) else {
            continue;
        };
        let Some(expected) = cell_center(over.plane, over.cursor.offset, step, center) else {
            continue;
        };
        if !is_cell(row, &over.cursor.group, step, expected) {
            continue;
        }
        let Some((t, normal)) = ray_aabb(
            origin,
            dir,
            row.translation - Vec3::splat(half),
            row.translation + Vec3::splat(half),
        ) else {
            continue;
        };
        let outward = normal_to_dir(normal, over.plane);
        let replace = match &best {
            None => true,
            Some(pick) => t < pick.t - 1e-4 || ((t - pick.t).abs() <= 1e-4 && center < pick.cell),
        };
        if replace {
            best = Some(RayPick {
                t,
                cell: center,
                outward,
            });
        }
    }
    best
}

fn plane_pick(over: &Overlay, origin: Vec3, dir: Vec3) -> Option<RayPick> {
    let normal = over.plane.normal();
    let denom = dir.dot(normal);
    if denom.abs() <= 1e-8 {
        return None;
    }
    let point = normal * (over.cursor.offset as f32 * over.cursor.step);
    let t = (point - origin).dot(normal) / denom;
    if !t.is_finite() || t <= 1e-4 {
        return None;
    }
    let hit = origin + dir * t;
    if !hit.is_finite() {
        return None;
    }
    let (u_axis, v_axis) = over.plane.axes();
    let local = hit - point;
    let i = floor_index(local.dot(u_axis) / over.cursor.step)?;
    let j = floor_index(local.dot(v_axis) / over.cursor.step)?;
    let (outward, k) = if dir.dot(normal) < 0.0 {
        (Dir::PosK, 0)
    } else {
        (Dir::NegK, -1)
    };
    Some(RayPick {
        t,
        cell: [i, j, k],
        outward,
    })
}

fn ray_cells(
    rows: &[Placed],
    over: &Overlay,
    origin: Vec3,
    dir: Vec3,
    push: bool,
) -> Result<Vec<[i32; 3]>, RpcError> {
    let cube = closest_cube(rows, over, origin, dir);
    let plane = plane_pick(over, origin, dir);
    let limit = || refused("grid_block_limit", "Grid block is outside the allowed range");
    let cube_closer = cube
        .as_ref()
        .filter(|cube| plane.as_ref().is_none_or(|plane| cube.t < plane.t));
    if let Some(cube) = cube_closer {
        let (start, step_dir) = if push {
            let start = add_dir(cube.cell, cube.outward, 1).ok_or_else(limit)?;
            (start, cube.outward)
        } else {
            (cube.cell, cube.outward.opposite())
        };
        return cells_along(start, step_dir, over.cursor.count).ok_or_else(limit);
    }
    if let Some(plane) = plane {
        if !push {
            return Err(refused("grid_block_empty", "That grid cell is empty"));
        }
        return cells_along(plane.cell, plane.outward, over.cursor.count).ok_or_else(limit);
    }
    Err(refused("grid_block_miss", "The ray missed the grid"))
}

fn parse_i32(value: &Value, what: &str) -> Result<i64, RpcError> {
    value
        .as_i64()
        .ok_or_else(|| refused("grid_block_params", format!("{what} must be an integer")))
}

fn overlay(cursor: GridBlockCursor, mut plane: GridPlane, params: &Value) -> Result<Overlay, RpcError> {
    let mut cursor = cursor;
    let mut plane_set = false;
    if present(params, "plane") {
        let name = params["plane"]
            .as_str()
            .ok_or_else(|| refused("grid_block_params", "plane must be xz, xy or yz"))?;
        plane = GridPlane::from_name(name)
            .ok_or_else(|| refused("grid_block_params", "plane must be xz, xy or yz"))?;
        plane_set = true;
    }
    if present(params, "offset") {
        let offset = parse_i32(&params["offset"], "offset")?;
        let offset = i32::try_from(offset)
            .map_err(|_| refused("grid_block_limit", "offset is outside the allowed range"))?;
        if offset.saturating_abs() > CELL_LIMIT {
            return Err(refused("grid_block_limit", "offset is outside the allowed range"));
        }
        cursor.offset = offset;
    }
    if present(params, "step") {
        let step = params["step"]
            .as_f64()
            .filter(|step| step.is_finite())
            .ok_or_else(|| refused("grid_block_params", "step must be a number"))?;
        let step = step as f32;
        if !step.is_finite() {
            return Err(refused("grid_block_params", "step must be a number"));
        }
        if step <= STEP_MIN || step > STEP_MAX {
            return Err(refused("grid_block_limit", "step is outside the allowed range"));
        }
        cursor.step = step;
    }
    if present(params, "group") {
        let group = params["group"]
            .as_str()
            .ok_or_else(|| refused("grid_block_params", "group must be a string"))?;
        if group.trim().is_empty() || group.len() > GROUP_CAP {
            return Err(refused(
                "grid_block_invalid",
                "Group name must be nonempty and at most 128 bytes",
            ));
        }
        cursor.group = group.to_string();
    }
    if present(params, "cell") {
        let items = params["cell"]
            .as_array()
            .filter(|items| items.len() == 3)
            .ok_or_else(|| refused("grid_block_params", "cell must be three integers"))?;
        let mut cell = [0; 3];
        for (slot, item) in cell.iter_mut().zip(items) {
            let index = parse_i32(item, "cell")?;
            let index = i32::try_from(index)
                .map_err(|_| refused("grid_block_limit", "cell is outside the allowed range"))?;
            if index.saturating_abs() > CELL_LIMIT {
                return Err(refused("grid_block_limit", "cell is outside the allowed range"));
            }
            *slot = index;
        }
        cursor.cell = cell;
    }
    if present(params, "dir") {
        let name = params["dir"]
            .as_str()
            .ok_or_else(|| refused("grid_block_params", "dir must be a string"))?;
        cursor.dir = Dir::parse(name)
            .ok_or_else(|| refused("grid_block_params", "dir must be +i, -i, +j, -j, +k or -k"))?;
    }
    if present(params, "count") {
        let count = parse_i32(&params["count"], "count")?;
        let count = i32::try_from(count)
            .map_err(|_| refused("grid_block_limit", "count is outside the allowed range"))?;
        if !(1..=64).contains(&count) {
            return Err(refused("grid_block_limit", "count is outside the allowed range"));
        }
        cursor.count = count;
    }
    if present(params, "material") {
        let material = params["material"]
            .as_u64()
            .ok_or_else(|| refused("grid_block_params", "material must be an integer from 0 to 255"))?;
        let material = u32::try_from(material)
            .map_err(|_| refused("grid_block_limit", "material is outside the allowed range"))?;
        if material > 255 {
            return Err(refused(
                "grid_block_limit",
                "material is outside the allowed range",
            ));
        }
        cursor.material = material;
    }
    let ray = if present(params, "ray_origin") && present(params, "ray_dir") {
        let origin = parse_vec3(&params["ray_origin"], "ray_origin must be three finite numbers")?;
        let dir = parse_vec3(&params["ray_dir"], "ray_dir must be three finite numbers")?;
        let length = dir.length();
        if length <= 1e-8 {
            return Err(refused("grid_block_params", "ray_dir must not be zero"));
        }
        Some((origin, dir / length))
    } else {
        None
    };
    Ok(Overlay {
        cursor,
        plane,
        plane_set,
        ray,
    })
}

fn parse_vec3(value: &Value, message: &str) -> Result<Vec3, RpcError> {
    let items = value
        .as_array()
        .filter(|items| items.len() == 3)
        .ok_or_else(|| refused("grid_block_params", message))?;
    let mut xyz = [0.0; 3];
    for (slot, item) in xyz.iter_mut().zip(items) {
        let number = item
            .as_f64()
            .filter(|number| number.is_finite())
            .ok_or_else(|| refused("grid_block_params", message))?;
        let number = number as f32;
        if !number.is_finite() {
            return Err(refused("grid_block_params", message));
        }
        *slot = number;
    }
    Ok(Vec3::from(xyz))
}

fn target_cells(rows: &[Placed], over: &Overlay, push: bool) -> Result<Vec<[i32; 3]>, RpcError> {
    if let Some((origin, dir)) = over.ray {
        ray_cells(rows, over, origin, dir, push)
    } else {
        cells_along(over.cursor.cell, over.cursor.dir, over.cursor.count)
            .ok_or_else(|| refused("grid_block_limit", "Grid block is outside the allowed range"))
    }
}

fn centers_of(over: &Overlay, cells: &[[i32; 3]]) -> Result<Vec<Vec3>, RpcError> {
    let mut centers = Vec::with_capacity(cells.len());
    for cell in cells {
        let center = cell_center(over.plane, over.cursor.offset, over.cursor.step, *cell)
            .ok_or_else(|| refused("grid_block_limit", "Grid block is outside the allowed range"))?;
        centers.push(center);
    }
    Ok(centers)
}

fn view_json(op: &str, cursor: &GridBlockCursor, plane: GridPlane, depth: usize) -> Value {
    json!({
        "op": op,
        "plane": plane.name(),
        "offset": cursor.offset,
        "step": cursor.step,
        "group": cursor.group,
        "cell": cursor.cell,
        "dir": cursor.dir.name(),
        "count": cursor.count,
        "material": cursor.material,
        "undo_depth": depth,
    })
}

fn edit(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let op = params
        .get("op")
        .and_then(Value::as_str)
        .ok_or_else(|| refused("grid_block_params", "op is required"))?;
    if !matches!(op, "status" | "plane" | "cursor" | "push" | "pull") {
        return Err(refused(
            "grid_block_params",
            "op must be status, plane, cursor, push or pull",
        ));
    }
    let ray_bits = (present(params, "ray_origin"), present(params, "ray_dir"));
    if ray_bits != (false, false) && !matches!(op, "push" | "pull") {
        return Err(refused(
            "grid_block_params",
            "ray_origin and ray_dir are only valid for push and pull",
        ));
    }
    if matches!(op, "push" | "pull") && ray_bits.0 != ray_bits.1 {
        return Err(refused(
            "grid_block_params",
            "ray_origin and ray_dir are required together",
        ));
    }
    let (cursor, plane) = view_of(world);
    let over = overlay(cursor, plane, params)?;
    if op == "plane" && !over.plane_set {
        return Err(refused("grid_block_params", "plane is required"));
    }
    match op {
        "status" | "plane" | "cursor" => {
            let depth = depth_of(world);
            store_view(world, over.cursor.clone(), over.plane);
            Ok(view_json(op, &over.cursor, over.plane, depth))
        }
        "push" => push_cells(world, over),
        "pull" => pull_cells(world, over),
        _ => Err(refused("grid_block_params", "op is required")),
    }
}

fn push_cells(world: &mut World, over: Overlay) -> Result<Value, RpcError> {
    let rows = placed(world);
    let cells = target_cells(&rows, &over, true)?;
    let centers = centers_of(&over, &cells)?;
    if cells.iter().zip(&centers).any(|(_, center)| {
        rows.iter()
            .any(|row| is_cell(row, &over.cursor.group, over.cursor.step, *center))
    }) {
        return Err(refused(
            "grid_block_occupied",
            "That grid cell is already occupied",
        ));
    }
    let group_rows: Vec<&Placed> = rows
        .iter()
        .filter(|row| row.brush.group == over.cursor.group)
        .collect();
    if group_rows.len() + cells.len() > GROUP_CAP {
        return Err(refused("grid_block_limit", "A group holds at most 128 brushes"));
    }
    let mut order = match group_rows.iter().map(|row| row.brush.order).max() {
        None => 0,
        Some(i32::MAX) => {
            return Err(refused("grid_block_limit", "Brush order is out of range"));
        }
        Some(max) => max + 1,
    };
    let mut orders = Vec::with_capacity(cells.len());
    for _ in &cells {
        orders.push(order);
        if orders.len() < cells.len() {
            order = order
                .checked_add(1)
                .ok_or_else(|| refused("grid_block_limit", "Brush order is out of range"))?;
        }
    }
    crate::blockout::register(world);
    let mut built: Vec<SpawnEntities> = Vec::with_capacity(cells.len());
    for (center, order) in centers.iter().zip(&orders) {
        let brush = BlockoutBrush {
            shape: BrushShape::Box,
            op: BrushOp::Add,
            order: *order,
            group: over.cursor.group.clone(),
            size: Vec3::splat(over.cursor.step),
            steps: 1,
            material: over.cursor.material,
        };
        let command = SpawnEntities::new_entity(
            world,
            Guid::new_random(),
            "Grid block",
            Transform::from_translation(*center),
        )
        .and_then(|command| command.with_component(world, &brush))
        .map_err(|_| refused("grid_block_limit", "Could not place a grid block"))?;
        built.push(command);
    }
    let mut applied: Vec<SpawnEntities> = Vec::with_capacity(built.len());
    for mut command in built {
        command.apply_or_unwind(world);
        if command.spawned_entities.last().is_none() {
            command.revert(world);
            for mut done in applied.into_iter().rev() {
                done.revert(world);
            }
            return Err(refused("grid_block_limit", "Could not place a grid block"));
        }
        applied.push(command);
    }
    let bits: Vec<u64> = applied
        .iter()
        .filter_map(|command| command.spawned_entities.last().copied())
        .collect();
    let last = bits.last().copied();
    let mut group = CommandGroup::new("Push grid blocks");
    for command in applied {
        group.push(Box::new(command));
    }
    let depth = crate::undo_agent::push_discrete(world, Box::new(group));
    if let Some(bits) = last.and_then(|bits| crate::command::resolve_entity(world, bits)) {
        world
            .get_resource_or_insert_with(Selection::default)
            .select(bits, SelectMode::Replace);
    }
    let mut value = view_json("push", &over.cursor, over.plane, depth);
    value["entities"] = json!(bits);
    value["cells"] = json!(cells);
    value["centers"] = json!(centers.iter().map(Vec3::to_array).collect::<Vec<_>>());
    store_view(world, over.cursor, over.plane);
    Ok(value)
}

fn pull_cells(world: &mut World, over: Overlay) -> Result<Value, RpcError> {
    let rows = placed(world);
    let cells = target_cells(&rows, &over, false)?;
    let centers = centers_of(&over, &cells)?;
    let mut bits = Vec::new();
    for center in &centers {
        let matches: Vec<u64> = rows
            .iter()
            .filter(|row| is_cell(row, &over.cursor.group, over.cursor.step, *center))
            .map(|row| row.entity.to_bits())
            .collect();
        if matches.is_empty() {
            return Err(refused("grid_block_empty", "That grid cell is empty"));
        }
        for bits_of in matches {
            if !bits.contains(&bits_of) {
                bits.push(bits_of);
            }
        }
    }
    let mut command = DespawnEntities::prepared(world, bits.clone())
        .map_err(|err| refused("hierarchy_scene", err.reason))?;
    command.apply_or_unwind(world);
    let mut group = CommandGroup::new("Pull grid blocks");
    group.push(Box::new(command));
    let depth = crate::undo_agent::push_discrete(world, Box::new(group));
    if let Some(mut selection) = world.remove_resource::<Selection>() {
        selection.retain_alive(world);
        world.insert_resource(selection);
    }
    let mut value = view_json("pull", &over.cursor, over.plane, depth);
    value["entities"] = json!(bits);
    value["cells"] = json!(cells);
    value["centers"] = json!(centers.iter().map(Vec3::to_array).collect::<Vec<_>>());
    store_view(world, over.cursor, over.plane);
    Ok(value)
}

fn control_list() -> [Control; 23] {
    use crate::agent_parity::{
        BLOCKOUT_GRID_CELL_BACK, BLOCKOUT_GRID_CELL_DOWN, BLOCKOUT_GRID_CELL_FORWARD,
        BLOCKOUT_GRID_CELL_LEFT, BLOCKOUT_GRID_CELL_RIGHT, BLOCKOUT_GRID_CELL_UP, BLOCKOUT_GRID_COARSER,
        BLOCKOUT_GRID_FACE_NEG_I, BLOCKOUT_GRID_FACE_NEG_J, BLOCKOUT_GRID_FACE_NEG_K,
        BLOCKOUT_GRID_FACE_POS_I, BLOCKOUT_GRID_FACE_POS_J, BLOCKOUT_GRID_FACE_POS_K, BLOCKOUT_GRID_FEWER,
        BLOCKOUT_GRID_FINER, BLOCKOUT_GRID_FRONT, BLOCKOUT_GRID_GROUND, BLOCKOUT_GRID_MORE,
        BLOCKOUT_GRID_PLANE_BACK, BLOCKOUT_GRID_PLANE_FORWARD, BLOCKOUT_GRID_PULL, BLOCKOUT_GRID_PUSH,
        BLOCKOUT_GRID_SIDE,
    };
    [
        Control {
            action: &BLOCKOUT_GRID_GROUND,
            kind: Click::Plane("xz"),
        },
        Control {
            action: &BLOCKOUT_GRID_FRONT,
            kind: Click::Plane("xy"),
        },
        Control {
            action: &BLOCKOUT_GRID_SIDE,
            kind: Click::Plane("yz"),
        },
        Control {
            action: &BLOCKOUT_GRID_PLANE_BACK,
            kind: Click::Offset(-1),
        },
        Control {
            action: &BLOCKOUT_GRID_PLANE_FORWARD,
            kind: Click::Offset(1),
        },
        Control {
            action: &BLOCKOUT_GRID_FINER,
            kind: Click::Step(0.5),
        },
        Control {
            action: &BLOCKOUT_GRID_COARSER,
            kind: Click::Step(2.0),
        },
        Control {
            action: &BLOCKOUT_GRID_CELL_LEFT,
            kind: Click::Cell([-1, 0, 0]),
        },
        Control {
            action: &BLOCKOUT_GRID_CELL_RIGHT,
            kind: Click::Cell([1, 0, 0]),
        },
        Control {
            action: &BLOCKOUT_GRID_CELL_BACK,
            kind: Click::Cell([0, -1, 0]),
        },
        Control {
            action: &BLOCKOUT_GRID_CELL_FORWARD,
            kind: Click::Cell([0, 1, 0]),
        },
        Control {
            action: &BLOCKOUT_GRID_CELL_DOWN,
            kind: Click::Cell([0, 0, -1]),
        },
        Control {
            action: &BLOCKOUT_GRID_CELL_UP,
            kind: Click::Cell([0, 0, 1]),
        },
        Control {
            action: &BLOCKOUT_GRID_FACE_POS_I,
            kind: Click::Face("+i"),
        },
        Control {
            action: &BLOCKOUT_GRID_FACE_NEG_I,
            kind: Click::Face("-i"),
        },
        Control {
            action: &BLOCKOUT_GRID_FACE_POS_J,
            kind: Click::Face("+j"),
        },
        Control {
            action: &BLOCKOUT_GRID_FACE_NEG_J,
            kind: Click::Face("-j"),
        },
        Control {
            action: &BLOCKOUT_GRID_FACE_POS_K,
            kind: Click::Face("+k"),
        },
        Control {
            action: &BLOCKOUT_GRID_FACE_NEG_K,
            kind: Click::Face("-k"),
        },
        Control {
            action: &BLOCKOUT_GRID_FEWER,
            kind: Click::Count(-1),
        },
        Control {
            action: &BLOCKOUT_GRID_MORE,
            kind: Click::Count(1),
        },
        Control {
            action: &BLOCKOUT_GRID_PUSH,
            kind: Click::Push,
        },
        Control {
            action: &BLOCKOUT_GRID_PULL,
            kind: Click::Pull,
        },
    ]
}

fn params_of(control: &Control, cursor: &GridBlockCursor) -> Value {
    match control.kind {
        Click::Plane(name) => json!({"op":"plane","plane":name}),
        Click::Offset(delta) => {
            json!({"op":"cursor","offset":cursor.offset.saturating_add(delta).clamp(-CELL_LIMIT, CELL_LIMIT)})
        }
        Click::Step(factor) => json!({"op":"cursor","step":scale_step(cursor.step, factor)}),
        Click::Cell(delta) => json!({"op":"cursor","cell":shift_cell(cursor.cell, delta)}),
        Click::Face(dir) => json!({"op":"cursor","dir":dir}),
        Click::Count(delta) => json!({"op":"cursor","count":cursor.count.saturating_add(delta).clamp(1, 64)}),
        Click::Push => json!({"op":"push"}),
        Click::Pull => json!({"op":"pull"}),
    }
}

fn selected(control: &Control, cursor: &GridBlockCursor, plane: GridPlane) -> bool {
    match control.kind {
        Click::Plane(name) => plane.name() == name,
        Click::Face(dir) => cursor.dir.name() == dir,
        _ => false,
    }
}

fn once(world: &mut World, frame: u64) -> bool {
    let mut latch = world.get_resource_or_insert_with(GridUiLatch::default);
    if latch.frame == Some(frame) {
        return false;
    }
    latch.frame = Some(frame);
    true
}

/// Create ▸ Blockout grid items in draw order, with the parameters a click sends from the
/// default cursor. The menu list and the drawn submenu share this list.
#[must_use]
pub(crate) fn menu_calls() -> Vec<(&'static crate::agent_parity::EditorAction, Value)> {
    let cursor = GridBlockCursor::default();
    control_list()
        .into_iter()
        .map(|control| (control.action, params_of(&control, &cursor)))
        .collect()
}

/// Draws the grid-block controls. Returns a toast when a push, a pull or a failed edit ran,
/// and the id of the Push blocks button (always drawn, so keyboard focus can activate it).
/// View edits toast nothing. One click in a frame is one call.
#[must_use]
pub fn controls(ui: &mut egui::Ui, world: &mut World) -> (Option<String>, egui::Id) {
    ui.separator();
    ui.label(tr!("ed-grid-block-heading", "Grid blocks"));
    let (cursor, plane) = view_of(world);
    ui.label(tr!(
        "ed-grid-block-cursor",
        "Cell { $i }, { $j }, { $k } · { $count } · { $step } m",
        i = cursor.cell[0],
        j = cursor.cell[1],
        k = cursor.cell[2],
        count = cursor.count,
        step = cursor.step,
    ));
    ui.label(tr!(
        "ed-grid-block-group",
        "Group { $group }",
        group = cursor.group.as_str()
    ));
    let mut toast = None;
    let mut push_id = egui::Id::NULL;
    for control in control_list() {
        let response = match control.kind {
            Click::Plane(_) | Click::Face(_) => {
                let label = control.action.label_text();
                crate::agent_parity::action_selectable(
                    ui,
                    control.action,
                    &label,
                    selected(&control, &cursor, plane),
                )
            }
            _ => crate::agent_parity::action_button(ui, control.action),
        };
        if control.action.id == crate::agent_parity::BLOCKOUT_GRID_PUSH.id {
            push_id = response.id;
        }
        if response.clicked() && once(world, ui.ctx().cumulative_frame_nr()) {
            match edit(world, &params_of(&control, &cursor)) {
                Ok(value) => match value.get("op").and_then(Value::as_str) {
                    Some("push") => toast = Some(tr!("ed-grid-block-pushed", "Pushed grid blocks")),
                    Some("pull") => toast = Some(tr!("ed-grid-block-pulled", "Pulled grid blocks")),
                    _ => {}
                },
                Err(err) => toast = Some(err.message),
            }
        }
    }
    (toast, push_id)
}

/// `editor.grid_block`: read or move the grid cursor, or push and pull cubes in one undo step.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, crate::viewport_agent::Handler)> {
    const fn p(
        name: &'static str,
        kind: &'static str,
        required: bool,
        description: &'static str,
    ) -> ParamSchema {
        ParamSchema {
            name,
            kind,
            required,
            description,
        }
    }
    const FIELDS: &[ParamSchema] = &[
        p("op", "string", true, "status, plane, cursor, push or pull"),
        p("plane", "string", false, "xz, xy or yz. Required for plane"),
        p(
            "offset",
            "integer",
            false,
            "Cell steps of the plane along its normal",
        ),
        p(
            "step",
            "number",
            false,
            "Cube edge in meters, above 0.00001 and at most 10000",
        ),
        p(
            "group",
            "string",
            false,
            "Blockout group, nonempty and at most 128 bytes",
        ),
        p("cell", "array", false, "Three integer cell indices i, j, k"),
        p("dir", "string", false, "+i, -i, +j, -j, +k or -k"),
        p("count", "integer", false, "Cubes to push or pull, 1 through 64"),
        p(
            "material",
            "integer",
            false,
            "Face slot 0 through 255, used by push",
        ),
        p(
            "ray_origin",
            "array",
            false,
            "Ray start. Both ray fields are required together",
        ),
        p(
            "ray_dir",
            "array",
            false,
            "Ray direction. Both ray fields are required together",
        ),
    ];
    vec![(
        MethodSchema {
            name: "editor.grid_block",
            tool: "grid_block",
            description: "Push or pull grid cubes as blockout brushes, or set the grid cursor. \
                Push and pull are one undo step. Plane, offset, step, group, cell, direction, \
                count and material are view state.",
            params: FIELDS,
            result: "{ op, plane, offset, step, group, cell, dir, count, material, undo_depth, entities?, cells?, centers? }",
            mutating: true,
            permission: Permission::EditScene,
        },
        edit,
    )]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cell_center_follows_the_plane_frame() {
        let ground = cell_center(GridPlane::Xz, 0, 1.0, [0, 0, 0]).expect("origin cell");
        assert_eq!(ground, Vec3::new(0.5, 0.5, 0.5));
        assert_eq!(
            cell_center(GridPlane::Xz, 0, 1.0, [0, 0, 1]).expect("up one"),
            Vec3::new(0.5, 1.5, 0.5)
        );
        assert_eq!(
            cell_center(GridPlane::Xz, 0, 1.0, [0, 0, 2]).expect("up two"),
            Vec3::new(0.5, 2.5, 0.5)
        );
        assert_eq!(
            cell_center(GridPlane::Xy, 3, 2.0, [1, 0, 0]).expect("front plane"),
            Vec3::new(3.0, 1.0, 7.0)
        );
    }

    #[test]
    fn slab_enters_the_max_face_along_y() {
        let (t, normal) = ray_aabb(
            Vec3::new(0.5, 5.0, 0.5),
            Vec3::new(0.0, -1.0, 0.0),
            Vec3::new(0.0, 1.0, 0.0),
            Vec3::new(1.0, 2.0, 1.0),
        )
        .expect("hit");
        assert_eq!(t, 3.0);
        assert_eq!(normal, Vec3::Y);
    }
}
