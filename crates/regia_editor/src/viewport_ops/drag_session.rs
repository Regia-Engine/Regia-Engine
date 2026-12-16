// SPDX-License-Identifier: MPL-2.0

use super::{
    GizmoDelta, GizmoEdit, GizmoOutcome, GizmoPivot, HierarchyError, PivotMode, apply_delta_in,
    hierarchy_ops, member_step, parent_affine, pivot_offset_for, selection_pivot, to_world, top_transforms,
};
use crate::command::{EditorCommand, UndoStack};
use crate::selection::Selection;
use crate::viewport::{GizmoMode, GizmoSpace};
use crate::viewport_ops;
use regia_core::math::{Affine3A, Quat, Vec3};
use regia_ecs::prelude::*;
use regia_scene::prelude::Transform;

struct DragMember {
    entity: Entity,
    parent: Option<Entity>,
    affine: Affine3A,
}

/// Holds a live preview and its starting poses outside the undo stack until commit.
pub(crate) struct GizmoDragSession {
    edit: GizmoEdit,
    members: Vec<DragMember>,
    next: Vec<Transform>,
    last_delta: GizmoDelta,
    copies: Vec<Entity>,
    /// Copies an Alt tap left at their stamped poses, in stamp order.
    left: Vec<Entity>,
    /// The left copies' `(entity bits, start, stamped)` poses, written after the duplicates.
    left_entries: Vec<(u64, Transform, Transform)>,
    /// One duplicate per Alt tap, applied after the first duplicate and reverted before it.
    stamps: Vec<Box<dyn EditorCommand>>,
    original_selection: Option<Selection>,
    anchor_parent: Option<Entity>,
    anchor_affine: Affine3A,
    pivot: Option<Vec3>,
    individual_offset: Option<Vec3>,
    /// The starting pivot and active entity's basis in world space.
    pub(crate) frame: Transform,
}

impl GizmoDragSession {
    /// Captures the selected roots and their gizmo frame, optionally starting with copies.
    pub(crate) fn begin(
        world: &mut World,
        entities: &[Entity],
        active: Option<Entity>,
        duplicate: bool,
    ) -> Result<Self, HierarchyError> {
        let originals = top_transforms(world, entities);
        let roots: Vec<_> = originals.iter().map(|(entity, _)| *entity).collect();
        let active = active.or_else(|| world.get_resource::<Selection>().and_then(Selection::primary));
        let &(anchor, anchor_start) = originals
            .iter()
            .find(|(entity, _)| Some(*entity) == active)
            .or_else(|| originals.last())
            .ok_or(HierarchyError::NoEntities)?;
        let anchor_parent = world.get::<ChildOf>(anchor).map(ChildOf::parent);
        let anchor_affine = parent_affine(world, anchor);
        let mode = world.get_resource::<GizmoPivot>().copied().unwrap_or_default().0;
        let pivot = selection_pivot(world, &originals, Some(anchor), mode, entities);
        let individual_offset = (mode == PivotMode::Individual)
            .then(|| pivot_offset_for(world, entities))
            .filter(|offset| *offset != Vec3::ZERO && offset.is_finite());
        let frame = to_world(
            anchor_affine,
            &Transform {
                translation: pivot.unwrap_or(anchor_start.translation),
                ..anchor_start
            },
        );
        let original_selection = duplicate
            .then(|| world.get_resource::<Selection>().cloned())
            .flatten();
        let (copies, batch, items) = if duplicate {
            let (copies, batch) = hierarchy_ops::preview_duplicate(world, &roots, Vec3::ZERO)?;
            let items = top_transforms(world, &copies);
            (copies, Some(Box::new(batch) as Box<dyn EditorCommand>), items)
        } else {
            (Vec::new(), None, originals)
        };
        let members = items
            .iter()
            .map(|&(entity, _)| DragMember {
                entity,
                parent: world.get::<ChildOf>(entity).map(ChildOf::parent),
                affine: parent_affine(world, entity),
            })
            .collect();
        let label = if duplicate {
            tr!(
                "ed-viewport-ops-gizmo-duplicate-drag-undo",
                "Duplicate and transform selection"
            )
        } else {
            tr!("ed-viewport-ops-gizmo-drag-undo", "Transform selection")
        };
        let edit = GizmoEdit {
            label,
            duplicate: batch,
            entries: items
                .iter()
                .map(|&(entity, pose)| (entity.to_bits(), pose, pose))
                .collect(),
        };
        Ok(Self {
            edit,
            members,
            next: Vec::with_capacity(items.len()),
            last_delta: GizmoDelta::default(),
            copies,
            left: Vec::new(),
            left_entries: Vec::new(),
            stamps: Vec::new(),
            original_selection,
            anchor_parent,
            anchor_affine,
            pivot,
            individual_offset,
            frame,
        })
    }

    /// Converts a world translation and rotation into the active root's parent coordinates.
    pub(crate) fn world_delta(&self, translation: Vec3, rotation: Quat, scale: Vec3) -> GizmoDelta {
        let mut delta =
            viewport_ops::delta_in_parent(Quat::IDENTITY, self.anchor_affine, translation, rotation, scale);
        if rotation == Quat::IDENTITY {
            delta.rotation = Quat::IDENTITY;
        }
        delta
    }

    /// Whether another edit has moved, removed, or reparented a preview target.
    pub(crate) fn owns_preview(&self, world: &World) -> bool {
        self.members
            .iter()
            .zip(&self.edit.entries)
            .all(|(member, &(_, _, after))| {
                world.get::<Transform>(member.entity) == Some(&after)
                    && world.get::<ChildOf>(member.entity).map(ChildOf::parent) == member.parent
            })
    }

    /// Recomputes from the start poses, leaving the previous preview visible if a result is invalid.
    pub(crate) fn preview(&mut self, world: &mut World, mut delta: GizmoDelta) -> bool {
        if delta.scale == Vec3::ONE {
            delta.scale_basis = None;
        }
        if delta == self.last_delta {
            return true;
        }
        self.next.clear();
        for (member, &(_, before, _)) in self.members.iter().zip(&self.edit.entries) {
            let (step, pivot) = if member.parent == self.anchor_parent {
                (delta, self.pivot)
            } else {
                member_step(self.anchor_affine, member.affine, &delta, self.pivot)
            };
            let pivot = self.individual_offset.map_or(pivot, |offset| {
                let local = member.affine.inverse().transform_vector3(offset);
                Some(before.translation + if local.is_finite() { local } else { offset })
            });
            let mut pose = if step == GizmoDelta::default() {
                before
            } else {
                apply_delta_in(&before, pivot, &step, member.affine)
            };
            if step.rotation == Quat::IDENTITY {
                pose.rotation = before.rotation;
            }
            if !pose.translation.is_finite() || !pose.rotation.is_finite() || !pose.scale.is_finite() {
                return false;
            }
            self.next.push(pose);
        }
        for ((member, (_, _, after)), &pose) in
            self.members.iter().zip(&mut self.edit.entries).zip(&self.next)
        {
            if *after != pose
                && let Some(mut current) = world.get_mut::<Transform>(member.entity)
            {
                *current = pose;
                *after = pose;
            }
        }
        self.last_delta = delta;
        true
    }

    /// How far the first dragged root moved in world space, which a move carries the gizmo by.
    pub(crate) fn moved_by(&self) -> Vec3 {
        self.members.first().zip(self.edit.entries.first()).map_or(
            Vec3::ZERO,
            |(member, (_, before, after))| {
                member.affine.transform_point3(after.translation)
                    - member.affine.transform_point3(before.translation)
            },
        )
    }

    /// Whether the session started with copies, so an Alt tap can leave one behind.
    pub(crate) fn duplicates(&self) -> bool {
        self.edit.duplicate.is_some()
    }

    /// The copies Alt taps left behind, in stamp order.
    pub(crate) fn left(&self) -> &[Entity] {
        &self.left
    }

    /// Leaves the dragged copies at their preview poses and continues the drag with new copies of
    /// them, which start at the same poses and are selected. Each new copy keeps the start pose of
    /// the copy it was made from, so the step still applies from the drag's start. Returns the new
    /// copies; a session without copies does nothing.
    ///
    /// # Errors
    /// When the copies cannot be duplicated (a missing guid, a removed entity).
    pub(crate) fn stamp(&mut self, world: &mut World) -> Result<Vec<Entity>, HierarchyError> {
        if self.edit.duplicate.is_none() {
            return Ok(Vec::new());
        }
        let roots: Vec<Entity> = self.members.iter().map(|member| member.entity).collect();
        let (copies, mut batch) = hierarchy_ops::preview_duplicate(world, &roots, Vec3::ZERO)?;
        if copies.len() != roots.len() {
            batch.revert(world);
            if let Some(selection) = self.copies_selection() {
                world.insert_resource(selection);
            }
            return Err(HierarchyError::Scene(format!(
                "{} of {} copies were made",
                copies.len(),
                roots.len()
            )));
        }
        for ((member, entry), &copy) in self.members.iter_mut().zip(&mut self.edit.entries).zip(&copies) {
            self.left.push(member.entity);
            self.left_entries.push(*entry);
            member.entity = copy;
            member.parent = world.get::<ChildOf>(copy).map(ChildOf::parent);
            member.affine = parent_affine(world, copy);
            entry.0 = copy.to_bits();
            // The scene round trip may print the pose with less precision than the preview holds.
            if let Some(mut pose) = world.get_mut::<Transform>(copy) {
                *pose = entry.2;
            }
        }
        self.stamps.push(Box::new(batch));
        self.copies.clone_from(&copies);
        Ok(copies)
    }

    /// A selection of exactly the current copies.
    fn copies_selection(&self) -> Option<Selection> {
        let mut selection = Selection::default();
        selection.select_only(&self.copies);
        (!self.copies.is_empty()).then_some(selection)
    }

    /// The copies, moved roots, and pivot in the active root's parent space.
    pub(crate) fn outcome(&self) -> GizmoOutcome {
        GizmoOutcome {
            moved: self.members.iter().map(|member| member.entity).collect(),
            copies: self.left.iter().chain(&self.copies).copied().collect(),
            pivot: self.pivot,
        }
    }

    /// Commits the preview as an applied edit. A no-op preserves the redo branch.
    pub(crate) fn commit(mut self, world: &mut World, seal: bool) -> bool {
        if self.edit.duplicate.is_none() && self.edit.entries.iter().all(|(_, old, new)| old == new) {
            return false;
        }
        if !self.stamps.is_empty()
            && let Some(first) = self.edit.duplicate.take()
        {
            let mut commands = vec![first];
            commands.append(&mut self.stamps);
            self.edit.duplicate = Some(Box::new(hierarchy_ops::CommandBatch {
                label: self.edit.label.clone(),
                commands,
            }));
            let mut entries = std::mem::take(&mut self.left_entries);
            entries.append(&mut self.edit.entries);
            self.edit.entries = entries;
        }
        if seal {
            crate::mesh_brush::seal_stroke(world);
        }
        world
            .get_resource_or_insert_with::<UndoStack>(UndoStack::new)
            .push(Box::new(self.edit));
        if seal {
            crate::mesh_brush::seal_stroke(world);
        }
        true
    }

    /// Restores owned preview poses and removes any copies created for the session.
    pub(crate) fn cancel(mut self, world: &mut World) {
        if let Some(duplicate) = &mut self.edit.duplicate {
            let restore_selection = world
                .get_resource::<Selection>()
                .is_some_and(|selection| selection.entities() == self.copies);
            for stamp in self.stamps.iter_mut().rev() {
                stamp.revert(world);
            }
            duplicate.revert(world);
            if restore_selection {
                if let Some(mut selection) = self.original_selection {
                    selection.retain_alive(world);
                    world.insert_resource(selection);
                } else {
                    world.remove_resource::<Selection>();
                }
            }
            return;
        }
        for (member, &(_, before, after)) in self.members.iter().zip(&self.edit.entries) {
            if before != after
                && world.get::<ChildOf>(member.entity).map(ChildOf::parent) == member.parent
                && let Some(mut current) = world.get_mut::<Transform>(member.entity)
                && *current == after
            {
                *current = before;
            }
        }
    }
}

/// An axis key, optionally modified to keep the other two axes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ConstraintKey {
    /// The key's coordinate index, from X to Z.
    pub(crate) axis: usize,
    /// Whether the key names the plane normal instead of the allowed axis.
    pub(crate) plane: bool,
}

/// The current constraint and its independent reference space.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Constraint {
    /// The last axis chord pressed.
    pub(crate) key: ConstraintKey,
    /// Whether to use the starting active entity's axes.
    pub(crate) local: bool,
}

impl Constraint {
    /// A different chord starts in the handle's space. Repeating a chord toggles the space.
    pub(crate) fn press(previous: Option<Self>, key: ConstraintKey, space: GizmoSpace) -> Self {
        let local = match previous {
            Some(previous) if previous.key == key => !previous.local,
            _ => space == GizmoSpace::Local,
        };
        Self { key, local }
    }

    /// Basis of the allowed axes.
    pub(crate) fn basis(self, rotation: Quat) -> Quat {
        if self.local { rotation } else { Quat::IDENTITY }
    }

    /// A mask for projecting a vector into the allowed axes in constraint space.
    pub(crate) fn mask(self) -> Vec3 {
        let axis = Vec3::AXES[self.key.axis];
        if self.key.plane { Vec3::ONE - axis } else { axis }
    }
}

/// Builds a transform step for one tool. Rotation motion is in radians and scale motion is
/// expressed as factors minus one so disallowed axes have the same zero as the other tools.
pub(crate) fn tool_delta(
    session: &GizmoDragSession,
    mode: GizmoMode,
    basis: Quat,
    motion: Vec3,
    scale_basis: Option<Quat>,
) -> GizmoDelta {
    match mode {
        GizmoMode::Translate => session.world_delta(basis * motion, Quat::IDENTITY, Vec3::ONE),
        GizmoMode::Rotate => {
            session.world_delta(Vec3::ZERO, Quat::from_scaled_axis(basis * motion), Vec3::ONE)
        }
        GizmoMode::Scale => GizmoDelta {
            scale: Vec3::ONE + motion,
            scale_basis,
            ..GizmoDelta::default()
        },
        GizmoMode::Select | GizmoMode::Combined => GizmoDelta::default(),
    }
}

/// Converts exact input to motion along the active axis, plane, or handle direction.
pub(crate) fn numeric_motion(
    mode: GizmoMode,
    constraint: Option<Constraint>,
    mask: Vec3,
    motion: Vec3,
    value: f32,
) -> Option<Vec3> {
    let fallback = Vec3::AXES
        .into_iter()
        .find(|axis| axis.dot(mask) > 0.0)
        .unwrap_or(Vec3::X);
    let direction = if constraint.is_some_and(|constraint| !constraint.key.plane) {
        fallback
    } else {
        motion.try_normalize().unwrap_or(fallback)
    };
    match mode {
        GizmoMode::Translate => Some(direction * value),
        GizmoMode::Rotate => Some(direction * value.to_radians()),
        _ => None,
    }
}

/// Sets typed factors directly, retaining precision for factors close to zero.
pub(crate) fn numeric_scale(mask: Vec3, factor: f32, basis: Option<Quat>) -> Option<GizmoDelta> {
    let mask = if mask == Vec3::ZERO { Vec3::X } else { mask };
    (factor > 0.0 && factor.is_finite()).then(|| GizmoDelta {
        scale: Vec3::select(mask.cmpgt(Vec3::ZERO), Vec3::splat(factor), Vec3::ONE),
        scale_basis: basis,
        ..GizmoDelta::default()
    })
}
