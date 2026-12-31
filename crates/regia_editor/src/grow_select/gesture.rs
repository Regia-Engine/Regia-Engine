// SPDX-License-Identifier: MPL-2.0
//! The live edit of a grown group: begin, any number of previews, then commit or cancel.
//!
//! Every preview starts again from the state the gesture began with, so a long drag does not
//! resample its own output. A commit is one undo entry that also puts the group back.

use std::sync::Arc;

use regia_core::math::{Affine3A, Quat, Vec3};
use regia_ecs::prelude::*;
use regia_scene::prelude::Transform;
use regia_terrain::{Terrain, TerrainScatterPaint};

use super::region::{GroupTransform, GrowError};
use super::sources::{pivot_of, points, terrain_of};
use super::terrain_edit::{CellBlock, PaintedBlock};
use super::{GrowPoints, GrownGroup, PointSet, current_group, set_group};
use crate::command::{CommandGroup, EditorCommand, resolve_entity};
use crate::hierarchy_ops::{self, CommandBatch};
use crate::selection::{Selection, SelectionSnapshot};
use crate::terrain_tool::{TerrainStrokeCommand, TerrainTool};
use crate::viewport_ops::GizmoEdit;

/// One move or copy of the current group, applied to the world while it lasts.
///
/// Dropping a gesture leaves its preview in the world: end it with [`GroupGesture::commit`] or
/// [`GroupGesture::cancel`].
pub struct GroupGesture {
    copy: bool,
    before: GrownGroup,
    after: GrownGroup,
    pivot: Vec3,
    /// The last preview, after rounding to the target's grid.
    transform: GroupTransform,
    body: Body,
}

enum Body {
    Entities(EntityBody),
    Terrain {
        entity: Entity,
        block: CellBlock,
        /// The strokes in the world now, in the order they were applied.
        applied: Vec<TerrainStrokeCommand>,
    },
    Painted {
        entity: Entity,
        block: PaintedBlock,
        applied: Vec<TerrainStrokeCommand>,
    },
    Splats {
        before: Arc<PointSet>,
    },
}

/// An entity that a gesture moves, and the space its transform is in.
struct Mover {
    entity: Entity,
    before: Transform,
    parent: Affine3A,
}

struct EntityBody {
    movers: Vec<Mover>,
    /// The copies' spawn command.
    duplicate: Option<CommandBatch>,
    selection: SelectionSnapshot,
    /// Block size when the members are voxels.
    lattice: Option<f32>,
}

fn edit_error(err: impl std::fmt::Display) -> GrowError {
    GrowError::Edit(err.to_string())
}

impl GroupGesture {
    /// Starts moving the current group, or a copy of it, about `pivot` ([`pivot_of`] when `None`).
    /// The pivot is rounded to a height sample on a terrain and to a block of a voxel group.
    ///
    /// # Errors
    /// [`GrowError::NoGroup`], [`GrowError::Stale`], [`GrowError::Busy`] (a brush stroke is running
    /// or the active edit layer is locked), [`GrowError::Full`] (no room for the copy) or
    /// [`GrowError::Edit`]. The world is unchanged then.
    pub fn begin(world: &mut World, copy: bool, pivot: Option<Vec3>) -> Result<Self, GrowError> {
        let before = current_group(world)
            .filter(|g| !g.is_empty())
            .ok_or(GrowError::NoGroup)?;
        if pivot.is_some_and(|p| !p.is_finite()) {
            return Err(GrowError::Transform("pivot must be finite".into()));
        }
        let middle = pivot_of(world, &before)?;
        let mut pivot = pivot.unwrap_or(middle);
        let body = match &before {
            GrownGroup::Terrain { terrain, cells } => {
                let entity = ready_terrain(world, *terrain)?;
                crate::terrain_layers::check_stroke_target(world, entity)
                    .map_err(|err| GrowError::Busy(err.to_string()))?;
                let block = CellBlock::new(world, entity, Arc::clone(cells), &mut pivot, copy)?;
                Body::Terrain {
                    entity,
                    block,
                    applied: Vec::new(),
                }
            }
            GrownGroup::Painted { terrain, class, ids } => {
                let entity = ready_terrain(world, *terrain)?;
                let store = &world
                    .get::<TerrainScatterPaint>(entity)
                    .ok_or(GrowError::Stale)?
                    .0;
                Body::Painted {
                    entity,
                    block: PaintedBlock::new(store, class, ids, copy)?,
                    applied: Vec::new(),
                }
            }
            GrownGroup::Instances(bits) => Body::Entities(EntityBody::new(world, bits, copy, None)?),
            GrownGroup::Voxels(bits) => {
                let (step, origin) = lattice_of(world, bits)?;
                pivot = origin + ((pivot - origin) / step).round() * step;
                if copy {
                    check_block_room(world, bits)?;
                }
                Body::Entities(EntityBody::new(world, bits, copy, Some(step))?)
            }
            GrownGroup::Splats(indices) => {
                let before = Arc::clone(points(world)?);
                if indices.iter().any(|&i| i as usize >= before.len()) {
                    return Err(GrowError::Stale);
                }
                if copy && u32::try_from(before.len() + indices.len()).is_err() {
                    return Err(GrowError::Full("the splat set cannot hold the copy".into()));
                }
                Body::Splats { before }
            }
        };
        let after = match &body {
            Body::Entities(entities) if copy => entities.group(&before),
            _ => before.clone(),
        };
        Ok(Self {
            copy,
            before,
            after,
            pivot,
            transform: GroupTransform::default(),
            body,
        })
    }

    /// The point the gesture turns and scales about.
    #[must_use]
    pub fn pivot(&self) -> Vec3 {
        self.pivot
    }

    /// Whether it makes a copy.
    #[must_use]
    pub fn is_copy(&self) -> bool {
        self.copy
    }

    /// The group as the last preview left it.
    #[must_use]
    pub fn group(&self) -> &GrownGroup {
        &self.after
    }

    /// Shows `transform`, replacing the last preview. Movement is rounded to whole cells on a
    /// terrain (X and Z) and to whole blocks for voxels.
    ///
    /// # Errors
    /// [`GrowError::Transform`], [`GrowError::OutsideTerrain`], [`GrowError::Stale`] or
    /// [`GrowError::Edit`]; the last good preview stays in the world.
    pub fn preview(&mut self, world: &mut World, transform: &GroupTransform) -> Result<(), GrowError> {
        let _span = tracing::info_span!(target: "regia_editor", "grow_region.preview").entered();
        transform.validate()?;
        let mut transform = *transform;
        match &mut self.body {
            Body::Entities(body) => {
                if let Some(step) = body.lattice {
                    transform.translate = (transform.translate / step).round() * step;
                }
                body.preview(world, self.pivot, &transform)?;
            }
            Body::Terrain {
                entity,
                block,
                applied,
            } => {
                block.round(&mut transform);
                revert_all(world, applied);
                let planned = block.plan(world, *entity, &transform);
                // The old strokes go back when the new plan fails.
                let (strokes, cells) = match planned {
                    Ok(planned) => planned,
                    Err(err) => {
                        apply_all(world, applied);
                        return Err(err);
                    }
                };
                *applied = strokes
                    .into_iter()
                    .map(|stroke| TerrainStrokeCommand::new(*entity, stroke))
                    .collect();
                apply_all(world, applied);
                if let GrownGroup::Terrain { cells: after, .. } = &mut self.after {
                    *after = Arc::new(cells);
                }
            }
            Body::Painted {
                entity,
                block,
                applied,
            } => {
                // Reads the ground only, so the strokes in the world do not matter to it.
                let map = &world.get::<Terrain>(*entity).ok_or(GrowError::Stale)?.map;
                let stroke = block.plan(map, self.pivot, &transform)?;
                revert_all(world, applied);
                *applied = stroke
                    .map(|stroke| TerrainStrokeCommand::new(*entity, stroke))
                    .into_iter()
                    .collect();
                apply_all(world, applied);
                if let GrownGroup::Painted { ids, .. } = &mut self.after {
                    *ids = if applied.is_empty() {
                        block.old_ids()
                    } else {
                        block.new_ids()
                    };
                }
            }
            Body::Splats { before } => {
                let GrownGroup::Splats(members) = &self.before else {
                    return Err(GrowError::Stale);
                };
                let mut points = world
                    .get_resource_mut::<GrowPoints>()
                    .ok_or(GrowError::NoSplats)?;
                let set = Arc::make_mut(&mut points.0);
                let indices = set.place(before, members, self.copy, self.pivot, &transform)?;
                self.after = GrownGroup::Splats(Arc::new(indices));
            }
        }
        self.transform = transform;
        Ok(())
    }

    /// Takes the preview back: the world and the selection are as they were before the gesture.
    pub fn cancel(mut self, world: &mut World) {
        match &mut self.body {
            Body::Entities(body) => {
                for mover in &body.movers {
                    write(world, mover.entity, mover.before);
                }
                body.drop_copies(world);
            }
            Body::Terrain { applied, .. } | Body::Painted { applied, .. } => revert_all(world, applied),
            Body::Splats { before } => world.insert_resource(GrowPoints(Arc::clone(before))),
        }
    }

    /// Ends the gesture as one undo entry and makes the moved members (or the copies) the current
    /// group. Returns whether anything changed; a gesture that changed nothing leaves no entry.
    ///
    /// # Errors
    /// [`GrowError::Busy`] when the terrain's edit layer refuses the edit; the world is as before
    /// the gesture then.
    pub fn commit(mut self, world: &mut World) -> Result<bool, GrowError> {
        let idle = self.transform.is_identity()
            || match &self.body {
                Body::Terrain { applied, .. } | Body::Painted { applied, .. } => applied.is_empty(),
                Body::Entities(_) | Body::Splats { .. } => false,
            };
        if idle {
            self.cancel(world);
            return Ok(false);
        }
        let label = format!(
            "{} {} ({})",
            if self.copy { "Copy" } else { "Move" },
            self.before.kind().name(),
            self.before.len()
        );
        let mut group = CommandGroup::new(label.clone());
        match &mut self.body {
            Body::Entities(body) => {
                let entries = body
                    .movers
                    .iter()
                    .filter_map(|m| Some((m.entity.to_bits(), m.before, *world.get::<Transform>(m.entity)?)))
                    .collect();
                group.push(Box::new(GizmoEdit {
                    label,
                    duplicate: body
                        .duplicate
                        .take()
                        .map(|batch| Box::new(batch) as Box<dyn EditorCommand>),
                    entries,
                }));
            }
            Body::Terrain { entity, applied, .. } | Body::Painted { entity, applied, .. } => {
                commit_strokes(world, *entity, applied, &mut group)?;
            }
            Body::Splats { before } => {
                let after = Arc::clone(points(world)?);
                group.push(Box::new(SetPoints {
                    before: Arc::clone(before),
                    after,
                }));
            }
        }
        group.push(Box::new(SetGroup {
            before: self.before,
            after: self.after.clone(),
        }));
        set_group(world, Some(self.after));
        crate::undo_agent::push_discrete(world, Box::new(group));
        Ok(true)
    }
}

/// Moves (or copies) the current group in one step. Returns whether anything changed.
///
/// # Errors
/// As [`GroupGesture::begin`], [`GroupGesture::preview`] and [`GroupGesture::commit`]; the world is
/// unchanged then.
pub fn transform_group(
    world: &mut World,
    copy: bool,
    pivot: Option<Vec3>,
    transform: &GroupTransform,
) -> Result<bool, GrowError> {
    transform.validate()?;
    let mut gesture = GroupGesture::begin(world, copy, pivot)?;
    if let Err(err) = gesture.preview(world, transform) {
        gesture.cancel(world);
        return Err(err);
    }
    gesture.commit(world)
}

/// The gesture the viewport is dragging.
#[derive(Resource, Default)]
pub struct LiveGesture(pub Option<GroupGesture>);

/// Cancels the viewport's gesture, if one runs. Returns whether there was one.
pub fn cancel_live(world: &mut World) -> bool {
    let live = world
        .get_resource_mut::<LiveGesture>()
        .and_then(|mut slot| slot.0.take());
    match live {
        Some(gesture) => {
            gesture.cancel(world);
            true
        }
        None => false,
    }
}

/// The terrain behind `bits`, with no stroke running on it and every finished one on the stack.
fn ready_terrain(world: &mut World, bits: u64) -> Result<Entity, GrowError> {
    if world
        .get_resource::<TerrainTool>()
        .is_some_and(TerrainTool::stroking)
    {
        return Err(GrowError::Busy("a terrain stroke is still running".into()));
    }
    crate::terrain_tool::drain_stroke_log(world);
    Ok(terrain_of(world, bits)?.0)
}

fn apply_all(world: &mut World, strokes: &mut [TerrainStrokeCommand]) {
    for stroke in strokes {
        stroke.apply(world);
    }
}

fn revert_all(world: &mut World, strokes: &mut [TerrainStrokeCommand]) {
    for stroke in strokes.iter_mut().rev() {
        stroke.revert(world);
    }
}

/// Puts previewed strokes on `group` through the terrain's edit layers. The preview wrote the
/// composite, which a layer must see as a stroke on top of the unedited one.
fn commit_strokes(
    world: &mut World,
    entity: Entity,
    applied: &mut Vec<TerrainStrokeCommand>,
    group: &mut CommandGroup,
) -> Result<(), GrowError> {
    revert_all(world, applied);
    for mut stroke in applied.drain(..) {
        stroke.apply(world);
        let Some(command) = crate::terrain_layers::stroke_command(world, entity, stroke.stroke().clone())
        else {
            group.revert(world);
            return Err(GrowError::Busy(
                "the terrain's active edit layer refused the edit".into(),
            ));
        };
        group.push(command);
    }
    Ok(())
}

/// Block size and one block center of a voxel group.
fn lattice_of(world: &World, bits: &[u64]) -> Result<(f32, Vec3), GrowError> {
    let entity = bits
        .first()
        .and_then(|bits| resolve_entity(world, *bits))
        .ok_or(GrowError::Stale)?;
    let step = world
        .get::<crate::blockout::BlockoutBrush>(entity)
        .map(|brush| brush.size.x)
        .filter(|step| step.is_finite() && *step > 0.0)
        .ok_or(GrowError::Stale)?;
    let origin = Vec3::from(hierarchy_ops::world_affine(world, entity).translation);
    Ok((step, origin))
}

/// A blockout group bakes at most [`crate::grid_block::GROUP_CAP`] brushes.
fn check_block_room(world: &mut World, bits: &[u64]) -> Result<(), GrowError> {
    let cap = crate::grid_block::GROUP_CAP;
    let name = bits
        .first()
        .and_then(|bits| resolve_entity(world, *bits))
        .and_then(|e| world.get::<crate::blockout::BlockoutBrush>(e))
        .map(|brush| brush.group.clone())
        .ok_or(GrowError::Stale)?;
    let held = crate::grid_block::placed(world)
        .iter()
        .filter(|row| row.brush.group == name)
        .count();
    if held + bits.len() > cap {
        return Err(GrowError::Full(format!(
            "blockout group \"{name}\" holds {held} brushes; {} more would pass the limit of {cap}",
            bits.len()
        )));
    }
    Ok(())
}

fn write(world: &mut World, entity: Entity, value: Transform) {
    if let Some(mut transform) = world.get_mut::<Transform>(entity) {
        *transform = value;
    }
}

impl EntityBody {
    fn new(world: &mut World, bits: &[u64], copy: bool, lattice: Option<f32>) -> Result<Self, GrowError> {
        let members = bits
            .iter()
            .map(|bits| resolve_entity(world, *bits).ok_or(GrowError::Stale))
            .collect::<Result<Vec<_>, _>>()?;
        if !copy && members.iter().any(|e| crate::viewport_ops::is_locked(world, *e)) {
            return Err(GrowError::Edit("a member of the group is locked".into()));
        }
        let selection = world.get_resource_or_insert_with(Selection::default).snapshot();
        let (roots, duplicate) = if copy {
            let (copies, batch) =
                hierarchy_ops::preview_duplicate(world, &members, Vec3::ZERO).map_err(edit_error)?;
            (copies, Some(batch))
        } else {
            hierarchy_ops::validate_entities(world, &members).map_err(edit_error)?;
            (hierarchy_ops::top_level(world, &members), None)
        };
        let mut body = Self {
            movers: Vec::with_capacity(roots.len()),
            duplicate,
            selection,
            lattice,
        };
        for entity in roots {
            let parent = world.get::<ChildOf>(entity).map_or(Affine3A::IDENTITY, |c| {
                hierarchy_ops::world_affine(world, c.parent())
            });
            match world.get::<Transform>(entity) {
                Some(before) if parent.matrix3.determinant().abs() > 1e-12 => body.movers.push(Mover {
                    entity,
                    before: *before,
                    parent,
                }),
                _ => {
                    body.drop_copies(world);
                    return Err(GrowError::Edit(
                        "a member has no transform, or its parent is scaled to zero".into(),
                    ));
                }
            }
        }
        Ok(body)
    }

    /// Removes the copies and selects what was selected before.
    fn drop_copies(&mut self, world: &mut World) {
        if let Some(mut batch) = self.duplicate.take() {
            batch.revert(world);
            world
                .get_resource_or_insert_with(Selection::default)
                .restore(&self.selection);
        }
    }

    /// The copies as a group of `like`'s kind. Copies nested in another copy move with it and are
    /// not listed.
    fn group(&self, like: &GrownGroup) -> GrownGroup {
        let mut bits: Vec<u64> = self.movers.iter().map(|m| m.entity.to_bits()).collect();
        bits.sort_unstable();
        match like {
            GrownGroup::Voxels(_) => GrownGroup::Voxels(Arc::new(bits)),
            _ => GrownGroup::Instances(Arc::new(bits)),
        }
    }

    fn preview(&self, world: &mut World, pivot: Vec3, transform: &GroupTransform) -> Result<(), GrowError> {
        // Blocks that stay on their lattice keep their orientation: a turned cube is the same cube,
        // and an unturned one can still be grown over and extended.
        let rigid_blocks =
            self.lattice.is_some() && transform.scale == 1.0 && transform.quarter_turns().is_some();
        let turn = if rigid_blocks {
            Quat::IDENTITY
        } else {
            transform.rotation()
        };
        let slides = transform.scale == 1.0 && transform.quarter_turns() == Some(0);
        let mut placed = Vec::with_capacity(self.movers.len());
        for mover in &self.movers {
            let mut value = mover.before;
            let to_local = mover.parent.inverse();
            if slides {
                value.translation += to_local.transform_vector3(transform.translate);
            } else {
                let start = mover.parent.transform_point3(mover.before.translation);
                value.translation = to_local.transform_point3(transform.apply(pivot, start));
                let (_, parent_turn, _) = mover.parent.to_scale_rotation_translation();
                if turn != Quat::IDENTITY {
                    value.rotation =
                        (parent_turn.inverse() * turn * parent_turn * mover.before.rotation).normalize();
                }
                value.scale = mover.before.scale * transform.scale;
            }
            if !value.translation.is_finite() || !value.scale.is_finite() {
                return Err(GrowError::Transform(
                    "a member would leave the number range".into(),
                ));
            }
            placed.push((mover.entity, value));
        }
        for (entity, value) in placed {
            write(world, entity, value);
        }
        Ok(())
    }
}

impl PointSet {
    /// Writes `members` of `before`, transformed, into this set: over themselves, or for a copy
    /// after the last splat of `before`. Returns their indices here.
    fn place(
        &mut self,
        before: &Self,
        members: &[u32],
        copy: bool,
        pivot: Vec3,
        transform: &GroupTransform,
    ) -> Result<Vec<u32>, GrowError> {
        let base = before.len();
        if self.len() != base && !(copy && self.len() == base + members.len()) {
            // The set was replaced while the gesture ran.
            return Err(GrowError::Stale);
        }
        if copy && self.len() == base {
            for &member in members {
                let i = member as usize;
                self.positions.push(before.positions[i]);
                self.rotations.push(before.rotations[i]);
                self.scales.push(before.scales[i]);
                self.sources.push(before.sources[i]);
                if let (Some(labels), Some(label)) = (&mut self.labels, before.label(i)) {
                    labels.push(label);
                }
            }
        }
        let turn = transform.rotation();
        let mut out = Vec::with_capacity(members.len());
        for (n, &member) in members.iter().enumerate() {
            let from = member as usize;
            let to = if copy { base + n } else { from };
            self.positions[to] = transform.apply(pivot, before.positions[from]);
            self.rotations[to] = if turn == Quat::IDENTITY {
                before.rotations[from]
            } else {
                (turn * before.rotations[from]).normalize()
            };
            self.scales[to] = before.scales[from] * transform.scale;
            out.push(to as u32);
        }
        Ok(out)
    }
}

/// Brings a group back with the edit that changed it. Session state: not part of the level.
struct SetGroup {
    before: GrownGroup,
    after: GrownGroup,
}

impl EditorCommand for SetGroup {
    fn apply(&mut self, world: &mut World) {
        set_group(world, Some(self.after.clone()));
    }

    fn revert(&mut self, world: &mut World) {
        set_group(world, Some(self.before.clone()));
    }

    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }

    fn changes_level_state(&self) -> bool {
        false
    }

    fn description(&self) -> String {
        "Set grown group".into()
    }
}

/// Swaps the splat set.
struct SetPoints {
    before: Arc<PointSet>,
    after: Arc<PointSet>,
}

impl EditorCommand for SetPoints {
    fn apply(&mut self, world: &mut World) {
        world.insert_resource(GrowPoints(Arc::clone(&self.after)));
    }

    fn revert(&mut self, world: &mut World) {
        world.insert_resource(GrowPoints(Arc::clone(&self.before)));
    }

    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }

    fn description(&self) -> String {
        "Move splats".into()
    }
}
