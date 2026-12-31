// SPDX-License-Identifier: MPL-2.0

use super::drag_readout::{DisplayUnits, DragReadout, LengthUnit, snap_motion};
use super::{GizmoMode, GizmoSpace, GizmoState, PanelKind, clip_segment_to_near};
use crate::selection::Selection;
use crate::viewport_ops::drag_session::{
    Constraint, ConstraintKey, GizmoDragSession, numeric_motion, tool_delta,
};
use crate::viewport_ops::{GizmoDelta, effective_snap, view_rotation};
use crate::views::ViewCamera;
use regia_core::math::{Quat, Vec2, Vec3};
use regia_ecs::prelude::*;
use regia_scene::prelude::Transform;

/// A pane identity across layout changes and independent editor windows.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct DragPane(pub PanelKind, pub u64, pub usize, pub egui::ViewportId);

/// A keyboard transform waiting for the active viewport pane to start it (`gizmo.modal_translate`,
/// `gizmo.modal_rotate`, `gizmo.modal_scale`, `editor.modal_transform`). The pane draws next
/// frame, so the request carries only the tool; the pane supplies the view and the pointer.
#[derive(Resource, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ModalRequest(pub(crate) GizmoMode);

/// What a keyboard transform is doing, for `editor.modal_transform`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ModalStatus {
    /// The tool of the queued request, before a pane starts it.
    pub(crate) pending: Option<GizmoMode>,
    /// The tool of the running keyboard transform.
    pub(crate) live: Option<GizmoMode>,
    /// Its axis or plane constraint.
    pub(crate) constraint: Option<Constraint>,
    /// Its typed amount, as typed.
    pub(crate) typed: String,
    /// The active field of the typed entry (0-based), cycled by Tab.
    pub(crate) field: usize,
}

/// Why an `editor.modal_transform` step was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ModalError {
    /// No keyboard transform is running.
    NotLive,
    /// The typed amount failed parsing or does not fit the active tool.
    BadAmount(super::typed_entry::TypedEntryError),
}

#[derive(Default, Resource)]
pub(crate) struct LevelGizmoDrag {
    live: Option<PointerDrag>,
    // A canceled or keyboard-confirmed gesture keeps its pointer ownership through release.
    suppressed: Option<egui::ViewportId>,
    input_frame: Option<(egui::ViewportId, u64)>,
}

impl LevelGizmoDrag {
    /// Whether the preview must be resolved before saving or sending other edits to the viewport.
    pub(crate) fn previewing(world: &World) -> bool {
        world
            .get_resource::<Self>()
            .is_some_and(|drag| drag.live.is_some())
    }

    /// The live drag's readout (`None` without a drag or before its first step).
    #[cfg(test)]
    pub(crate) fn readout(world: &World) -> Option<DragReadout> {
        world
            .get_resource::<Self>()
            .and_then(|drag| drag.live.as_ref())
            .and_then(|drag| drag.readout.clone())
    }

    /// The copies Alt taps left during the live drag.
    #[cfg(test)]
    pub(crate) fn left_copies(world: &World) -> Vec<Entity> {
        world
            .get_resource::<Self>()
            .and_then(|drag| drag.live.as_ref())
            .map(|drag| drag.edit.left().to_vec())
            .unwrap_or_default()
    }

    /// Queues a keyboard transform for the active pane; the select tool has none, and the
    /// combined tool is not one operation (a keyboard transform names move, rotate or scale).
    /// Any live preview is canceled first so the new request starts on the next frame.
    pub(crate) fn request_modal(world: &mut World, mode: GizmoMode) -> bool {
        if matches!(mode, GizmoMode::Select | GizmoMode::Combined) {
            return false;
        }
        if Self::previewing(world) {
            Self::cancel_preview(world);
        }
        world.insert_resource(ModalRequest(mode));
        true
    }

    /// Whether `pane` runs a keyboard transform.
    pub(super) fn modal_in(world: &World, pane: DragPane) -> bool {
        world
            .get_resource::<Self>()
            .and_then(|state| state.live.as_ref())
            .is_some_and(|drag| drag.modal && drag.pane == pane)
    }

    /// The queued and running keyboard transform.
    pub(crate) fn modal_status(world: &World) -> ModalStatus {
        let drag = world
            .get_resource::<Self>()
            .and_then(|state| state.live.as_ref())
            .filter(|drag| drag.modal);
        ModalStatus {
            pending: world.get_resource::<ModalRequest>().map(|request| request.0),
            live: drag.map(|drag| drag.mode),
            constraint: drag.and_then(|drag| drag.constraint),
            typed: drag.map(|drag| drag.number.clone()).unwrap_or_default(),
            field: drag.map_or(0, |drag| drag.field),
        }
    }

    /// Applies axis keys and a typed amount to the running keyboard transform, as its keys do,
    /// recomputes the preview, then confirms (`Some(true)`, one undo step) or cancels
    /// (`Some(false)`) it. Returns the status and whether an undo step was pushed.
    pub(crate) fn modal_step(
        world: &mut World,
        keys: &[ConstraintKey],
        amount: Option<&str>,
        finish: Option<bool>,
    ) -> Result<(ModalStatus, bool), ModalError> {
        let Some(mut state) = world.remove_resource::<Self>() else {
            return Err(ModalError::NotLive);
        };
        let result = state.modal_step_in(world, keys, amount, finish);
        if state.live.is_some() || state.suppressed() {
            world.insert_resource(state);
        }
        result.map(|committed| (Self::modal_status(world), committed))
    }

    fn modal_step_in(
        &mut self,
        world: &mut World,
        keys: &[ConstraintKey],
        amount: Option<&str>,
        finish: Option<bool>,
    ) -> Result<bool, ModalError> {
        let Some(drag) = self.live.as_mut().filter(|drag| drag.modal) else {
            return Err(ModalError::NotLive);
        };
        if let Some(amount) = amount
            && !amount.is_empty()
        {
            // The typed entry parses the richer grammar too: coordinates, relative offsets, polar
            // and units. Each mode accepts only its own forms and unit dimension.
            let entry = super::typed_entry::parse(amount).map_err(ModalError::BadAmount)?;
            validate_entry(drag.mode, &entry).map_err(ModalError::BadAmount)?;
        }
        for key in keys {
            drag.constraint = Some(Constraint::press(drag.constraint, *key, drag.space));
        }
        if let Some(amount) = amount {
            amount.clone_into(&mut drag.number);
            drag.field = drag.field.min(drag.field_count().saturating_sub(1));
        }
        let settings = world.get_resource::<GizmoState>().cloned().unwrap_or_default();
        let length = world
            .get_resource::<DisplayUnits>()
            .map(|units| units.length)
            .unwrap_or_default();
        if let Some((delta, readout)) =
            drag.delta(drag.last_pointer, &settings, false, drag.raw_pose(), length)
            && drag.edit.preview(world, delta)
        {
            drag.readout = readout;
        }
        Ok(match (finish, self.live.take()) {
            (Some(true), Some(drag)) => drag.edit.commit(world, true),
            (Some(false), Some(drag)) => {
                drag.edit.cancel(world);
                false
            }
            (_, drag) => {
                self.live = drag;
                false
            }
        })
    }
    fn suppress(&mut self, pane: DragPane) {
        self.suppressed = Some(pane.3);
    }

    fn suppressed(&self) -> bool {
        self.suppressed.is_some()
    }

    fn cancel(&mut self, world: &mut World) {
        if let Some(drag) = self.live.take() {
            self.suppress(drag.pane);
            drag.edit.cancel(world);
        }
    }

    /// Resolves the transient poses before an explicit save snapshots the level.
    pub(crate) fn cancel_preview(world: &mut World) {
        crate::grow_select::cancel_live(world);
        world.remove_resource::<ModalRequest>();
        if let Some(mut state) = world.remove_resource::<Self>() {
            state.cancel(world);
            world.insert_resource(state);
        }
    }

    pub(super) fn cancel_owner(world: &mut World, pane: DragPane) {
        if world
            .get_resource::<Self>()
            .and_then(|state| state.live.as_ref())
            .is_some_and(|drag| drag.pane == pane)
        {
            Self::cancel_preview(world);
        }
    }

    /// Clears a preview when its pane is no longer drawn in its window.
    pub(crate) fn cancel_hidden(ctx: &egui::Context, world: &mut World) {
        crate::grow_select::ui::cancel_hidden(ctx, world);
        if world
            .get_resource::<Self>()
            .and_then(|state| state.live.as_ref())
            .is_some_and(|live| {
                live.pane.3 == ctx.viewport_id() && live.seen_frame != ctx.cumulative_frame_nr()
            })
        {
            Self::cancel_preview(world);
            ctx.request_repaint();
        }
    }

    /// Releases the drag if a detached window disappears before its next UI pass.
    pub(crate) fn retain_window(world: &mut World, exists: impl Fn(egui::ViewportId) -> bool) {
        let Some(mut state) = world.remove_resource::<Self>() else {
            return;
        };
        if state.live.as_ref().is_some_and(|drag| !exists(drag.pane.3)) {
            state.cancel(world);
        }
        if state.suppressed.is_some_and(|window| !exists(window)) {
            state.suppressed = None;
        }
        if state.live.is_some() || state.suppressed() {
            world.insert_resource(state);
        }
    }

    /// Gives the active drag's keys priority over the shell and other viewport tools.
    pub(crate) fn capture_input(ctx: &egui::Context, world: &mut World) -> bool {
        let Some(mut state) = world.remove_resource::<Self>() else {
            return false;
        };
        let frame = (ctx.viewport_id(), ctx.cumulative_frame_nr());
        if state.input_frame != Some(frame) {
            state.input_frame = Some(frame);
            if state.suppressed == Some(ctx.viewport_id())
                && ctx.input(|i| {
                    i.pointer.primary_pressed()
                        || (!i.pointer.primary_down() && !i.pointer.primary_released())
                })
            {
                state.suppressed = None;
            }
            if let Some(drag) = &mut state.live
                && drag.pane.3 == ctx.viewport_id()
            {
                let cancel = ctx.input_mut(|input| {
                    let count = input.events.len();
                    input.events.retain(|event| {
                        !matches!(
                            event,
                            egui::Event::Key {
                                key: egui::Key::Escape,
                                pressed: true,
                                ..
                            }
                        )
                    });
                    input.events.len() != count
                        || !input.focused
                        || input.pointer.button_pressed(egui::PointerButton::Secondary)
                });
                if cancel {
                    state.cancel(world);
                    ctx.request_repaint();
                } else {
                    ctx.input_mut(|input| input.events.retain(|event| !drag.input(event)));
                    drag.stamp_on_alt(world, ctx.input(|i| i.modifiers.alt));
                }
            }
        }
        let owns_input = state.live.is_some() || state.suppressed();
        world.insert_resource(state);
        owns_input
    }
}

struct PointerDrag {
    edit: GizmoDragSession,
    pane: DragPane,
    seen_frame: u64,
    mode: GizmoMode,
    /// The pane's tool when the drag began; changing the tool cancels the drag.
    tool: GizmoMode,
    /// Started by a key with no handle grabbed: the pointer drives it with no button held, and a
    /// click or Enter confirms it.
    modal: bool,
    /// The pivot projected into the pane, for the keyboard rotate and scale.
    pivot_screen: Option<egui::Pos2>,
    last_pointer: egui::Pos2,
    space: GizmoSpace,
    raw: Transform,
    start_shown: Transform,
    constraint: Option<Constraint>,
    confirm: bool,
    selected: Vec<Entity>,
    start_pointer: egui::Pos2,
    view_axes: Quat,
    units_per_point: f32,
    handle_size: f32,
    number: String,
    /// The typed entry's active field (0-based), cycled by Tab within the field count.
    field: usize,
    /// Whether Alt was down at the last input pass, so a press while dragging copies is one tap.
    alt_down: bool,
    /// The last measured step, drawn beside the gizmo.
    readout: Option<DragReadout>,
    /// Vertex-to-vertex snap: the selection's snap points minus the starting pivot (empty unless
    /// that mode was on when the drag started).
    vertex_offsets: Vec<Vec3>,
    /// The primary entity and its world position when the drag started: what the slide direction
    /// is measured from.
    primary_start: Option<(Entity, Vec3)>,
    /// How the gizmo's frame sat on the surface below it when the drag started; read once, so a
    /// drag across other surfaces does not change it.
    rest: Option<crate::surface_tools::RestOffset>,
}

struct DragStart<'a> {
    pane: DragPane,
    mode: GizmoMode,
    modal: bool,
    view: ViewCamera,
    rect: egui::Rect,
    handle_size: f32,
    settings: &'a GizmoState,
    shown: Transform,
    raw: Transform,
    pointer: egui::Pos2,
    alt: bool,
}

impl PointerDrag {
    fn new(world: &World, edit: GizmoDragSession, start: DragStart<'_>) -> Self {
        let depth = (edit.frame.translation - start.view.eye)
            .dot(start.view.forward())
            .max(start.view.near);
        let units_per_point = 2.0 * depth * (start.view.fov_y * 0.5).tan() / start.rect.height().max(1.0);
        let size = Vec2::new(start.rect.width(), start.rect.height());
        let pivot_screen = start
            .view
            .project(edit.frame.translation, size)
            .filter(|at| at.is_finite())
            .map(|at| start.rect.left_top() + egui::vec2(at.x, at.y));
        let selected = world.resource::<Selection>().entities().to_vec();
        let options = world
            .get_resource::<crate::surface_tools::PlacementOptions>()
            .copied()
            .unwrap_or_default();
        let vertex_offsets = if start.mode == GizmoMode::Translate
            && options.vertex_mode == crate::surface_tools::VertexSnapMode::VertexToVertex
        {
            crate::surface_tools::snap_source_points(world, &selected, options.vertex_colliders)
                .into_iter()
                .map(|p| p - edit.frame.translation)
                .collect()
        } else {
            Vec::new()
        };
        let primary_start = world.resource::<Selection>().primary().map(|e| {
            (
                e,
                Vec3::from(crate::hierarchy_ops::world_affine(world, e).translation),
            )
        });
        let rest = if start.mode == GizmoMode::Translate {
            crate::surface_tools::rest_offset(world, &edit.frame, &selected)
        } else {
            None
        };
        Self {
            edit,
            pane: start.pane,
            seen_frame: 0,
            mode: start.mode,
            tool: start.settings.mode,
            modal: start.modal,
            pivot_screen,
            last_pointer: start.pointer,
            space: start.settings.space,
            raw: start.raw,
            start_shown: start.shown,
            constraint: None,
            confirm: false,
            selected,
            start_pointer: start.pointer,
            view_axes: view_rotation(&start.view),
            units_per_point,
            handle_size: start.handle_size.max(1.0),
            number: String::new(),
            field: 0,
            alt_down: start.alt,
            readout: None,
            vertex_offsets,
            primary_start,
            rest,
        }
    }

    /// Leaves the dragged copies where they are on an Alt press during a duplicate drag. Reads the
    /// held state rather than key events, so a second UI pass in the same frame sees no new press.
    fn stamp_on_alt(&mut self, world: &mut World, alt: bool) {
        let pressed = alt && !self.alt_down;
        self.alt_down = alt;
        if !pressed || !self.edit.duplicates() {
            return;
        }
        match self.edit.stamp(world) {
            Ok(_) => {
                self.selected = world
                    .get_resource::<Selection>()
                    .map(|selection| selection.entities().to_vec())
                    .unwrap_or_default();
            }
            Err(error) => tracing::warn!(target: "regia_editor", "gizmo drag copy: {error}"),
        }
    }

    fn typed(&self) -> bool {
        !self.number.is_empty()
    }

    /// How many fields the current typed text parses to, so Tab cycles within them.
    fn field_count(&self) -> usize {
        super::typed_entry::parse(&self.number).map_or(1, |entry| entry.field_count())
    }

    /// The typed entry's world-space translation for a coordinate form (absolute, relative or
    /// polar), or `None` for an amount or angle (which move along the constraint axis instead).
    /// `mask` is the constraint's axis mask in world space.
    fn coordinate_motion(&self, entry: &super::typed_entry::TypedEntry, mask: Vec3) -> Option<Vec3> {
        let motion = match entry {
            super::typed_entry::TypedEntry::Absolute(position) => {
                mask * (*position - self.edit.frame.translation)
            }
            super::typed_entry::TypedEntry::Relative(offset) => mask * *offset,
            super::typed_entry::TypedEntry::Polar { distance, angle_deg } => {
                // Angle zero is the view's right, positive toward the view's up, in the view plane.
                let angle = angle_deg.to_radians();
                let right = self.view_axes * Vec3::X;
                let up = self.view_axes * Vec3::Y;
                mask * ((right * angle.cos() + up * angle.sin()) * *distance)
            }
            _ => return None,
        };
        motion.is_finite().then_some(motion)
    }

    fn input(&mut self, event: &egui::Event) -> bool {
        match event {
            egui::Event::Key {
                key,
                pressed: true,
                repeat,
                modifiers,
                ..
            } if !modifiers.command && !modifiers.alt => {
                let axis = match key {
                    egui::Key::X => 0,
                    egui::Key::Y => 1,
                    egui::Key::Z => 2,
                    egui::Key::Enter => {
                        self.confirm = true;
                        return true;
                    }
                    egui::Key::Backspace => {
                        self.number.pop();
                        self.field = self.field.min(self.field_count().saturating_sub(1));
                        return true;
                    }
                    egui::Key::Tab => {
                        let count = self.field_count();
                        if count > 1 {
                            self.field = if modifiers.shift {
                                (self.field + count - 1) % count
                            } else {
                                (self.field + 1) % count
                            };
                        }
                        return true;
                    }
                    _ => return false,
                };
                if !repeat {
                    let key = ConstraintKey {
                        axis,
                        plane: modifiers.shift,
                    };
                    self.constraint = Some(Constraint::press(self.constraint, key, self.space));
                }
                true
            }
            egui::Event::Text(text) if !text.is_empty() && accepts_entry_text(&self.number, text) => {
                for ch in text.chars() {
                    if self.number.len() + ch.len_utf8() > super::typed_entry::MAX_ENTRY_LEN {
                        break;
                    }
                    self.number.push(ch);
                }
                true
            }
            _ => false,
        }
    }

    fn raw_pose(&self) -> Transform {
        let start = self.edit.frame;
        match self.mode {
            GizmoMode::Translate => Transform {
                translation: self.raw.translation,
                ..start
            },
            GizmoMode::Rotate if self.raw.rotation != self.start_shown.rotation => Transform {
                rotation: (self.raw.rotation * self.start_shown.rotation.inverse() * start.rotation)
                    .normalize(),
                ..start
            },
            GizmoMode::Scale => Transform {
                scale: self.raw.scale,
                ..start
            },
            _ => start,
        }
    }

    /// The step from the drag's start and its readout in `length` units.
    fn delta(
        &self,
        pointer: egui::Pos2,
        settings: &GizmoState,
        command: bool,
        raw_pose: Transform,
        length: LengthUnit,
    ) -> Option<(GizmoDelta, Option<DragReadout>)> {
        let start = self.edit.frame;
        let mut raw = GizmoDelta::between(&start, &raw_pose);
        if raw_pose.rotation == start.rotation {
            raw.rotation = Quat::IDENTITY;
        }
        let handle_basis = if self.space == GizmoSpace::World {
            Quat::IDENTITY
        } else {
            self.start_shown.rotation
        };
        let mut scale_basis =
            matches!(self.space, GizmoSpace::Parent | GizmoSpace::View).then_some(handle_basis);
        let (basis, mut motion) = if let Some(constraint) = self.constraint {
            let basis = constraint.basis(self.edit.frame.rotation);
            scale_basis = Some(basis);
            (basis, self.constrained_motion(basis, constraint, pointer))
        } else if self.modal {
            self.free_motion(pointer)
        } else if self.typed() {
            let motion = match self.mode {
                GizmoMode::Translate => handle_basis.inverse() * raw.translation,
                GizmoMode::Rotate => handle_basis.inverse() * raw.rotation.to_scaled_axis(),
                GizmoMode::Scale => raw.scale - Vec3::ONE,
                GizmoMode::Select | GizmoMode::Combined => Vec3::ZERO,
            };
            (handle_basis, motion)
        } else {
            let snapped =
                effective_snap(settings.snap, command) && snap_motion(self.mode, settings, Vec3::ZERO).1;
            let readout = match self.mode {
                GizmoMode::Rotate => DragReadout::of_rotation(raw.rotation, snapped),
                mode => DragReadout::measure(mode, raw.translation, raw.scale, snapped, length),
            };
            return Some((
                GizmoDelta {
                    scale_basis,
                    ..self.edit.world_delta(raw.translation, raw.rotation, raw.scale)
                },
                readout,
            ));
        };
        let mut snapped = false;
        if self.typed() {
            let entry = super::typed_entry::parse(&self.number).ok()?;
            validate_entry(self.mode, &entry).ok()?;
            let mask = match (self.constraint, self.modal, self.mode) {
                (Some(constraint), ..) => constraint.mask(),
                // A typed keyboard scale is uniform and a typed keyboard rotation turns about the
                // view axis, whatever the pointer did.
                (None, true, GizmoMode::Scale) => Vec3::ONE,
                (None, true, GizmoMode::Rotate) => Vec3::Z,
                _ => Vec3::select(motion.abs().cmpgt(Vec3::splat(1e-5)), Vec3::ONE, Vec3::ZERO),
            };
            if self.mode == GizmoMode::Scale {
                let factor = match entry {
                    super::typed_entry::TypedEntry::Amount { value, unit: None } => value,
                    _ => return None,
                };
                let delta = crate::viewport_ops::drag_session::numeric_scale(mask, factor, scale_basis)?;
                let readout = DragReadout::measure(self.mode, Vec3::ZERO, delta.scale, false, length);
                return Some((delta, readout));
            }
            // Absolute, relative and polar coordinates set a position or offset directly. The
            // constraint's axis mask (all axes when unconstrained) picks which components change.
            if self.mode == GizmoMode::Translate {
                let coord_mask = self.constraint.map_or(Vec3::ONE, Constraint::mask);
                if let Some(world_motion) = self.coordinate_motion(&entry, coord_mask) {
                    let delta = self.edit.world_delta(world_motion, Quat::IDENTITY, Vec3::ONE);
                    let readout = DragReadout::measure(self.mode, world_motion, Vec3::ONE, false, length);
                    return Some((delta, readout));
                }
            }
            let value = match self.mode {
                GizmoMode::Translate => entry.distance_meters(),
                GizmoMode::Rotate => entry.angle_degrees(),
                _ => None,
            }?;
            motion = numeric_motion(self.mode, self.constraint, mask, motion, value)?;
        } else if !self.modal && settings.snaps(self.mode, command) {
            (motion, snapped) = snap_motion(self.mode, settings, motion);
        }
        let readout = DragReadout::measure(self.mode, basis * motion, Vec3::ONE + motion, snapped, length);
        Some((
            tool_delta(&self.edit, self.mode, basis, motion, scale_basis),
            readout,
        ))
    }

    /// The unconstrained keyboard transform: translate in the view plane through the pivot,
    /// rotate about the view axis by the pointer's turn around the pivot, scale uniformly by the
    /// pointer's distance from the pivot over its starting distance.
    fn free_motion(&self, pointer: egui::Pos2) -> (Quat, Vec3) {
        let drag = pointer - self.start_pointer;
        match self.mode {
            GizmoMode::Translate => (
                Quat::IDENTITY,
                self.view_axes * Vec3::new(drag.x, -drag.y, 0.0) * self.units_per_point,
            ),
            GizmoMode::Rotate => {
                let angle = if self.typed() {
                    1.0
                } else {
                    self.screen_turn(pointer)
                };
                (self.view_axes, Vec3::Z * angle)
            }
            GizmoMode::Scale => (Quat::IDENTITY, Vec3::splat(self.screen_scale(pointer) - 1.0)),
            GizmoMode::Select | GizmoMode::Combined => (Quat::IDENTITY, Vec3::ZERO),
        }
    }

    /// The pivot's on-screen position when the pointer started far enough from it to measure a
    /// turn or a distance ratio.
    fn measurable_pivot(&self) -> Option<egui::Pos2> {
        self.pivot_screen
            .filter(|pivot| (self.start_pointer - *pivot).length() >= MODAL_MIN_RADIUS)
    }

    /// The pointer's counterclockwise turn around the pivot since the start, in radians (screen y
    /// grows down, so it is flipped to the view's up). Near the pivot, horizontal motion turns.
    fn screen_turn(&self, pointer: egui::Pos2) -> f32 {
        let Some(pivot) = self.measurable_pivot() else {
            return (pointer.x - self.start_pointer.x) / self.handle_size;
        };
        let from = self.start_pointer - pivot;
        let to = pointer - pivot;
        let (from, to) = (Vec2::new(from.x, -from.y), Vec2::new(to.x, -to.y));
        from.perp_dot(to).atan2(from.dot(to))
    }

    /// The uniform scale factor from the pointer's distance to the pivot.
    fn screen_scale(&self, pointer: egui::Pos2) -> f32 {
        let factor = match self.measurable_pivot() {
            Some(pivot) => (pointer - pivot).length() / (self.start_pointer - pivot).length(),
            None => {
                let drag = pointer - self.start_pointer;
                1.0 + (drag.x - drag.y) / self.handle_size
            }
        };
        factor.max(MODAL_MIN_SCALE)
    }

    fn constrained_motion(&self, basis: Quat, constraint: Constraint, pointer: egui::Pos2) -> Vec3 {
        let drag = pointer - self.start_pointer;
        let in_view = Vec3::new(drag.x, -drag.y, 0.0);
        let into_basis = basis.inverse() * self.view_axes;
        let mask = constraint.mask();
        match self.mode {
            GizmoMode::Translate => {
                let axis = Vec3::AXES[constraint.key.axis];
                let along_view = into_basis.inverse() * axis;
                let motion = if !constraint.key.plane && along_view.z.abs() > 0.99995 {
                    axis * -drag.y
                } else {
                    mask * (into_basis * in_view)
                };
                motion * self.units_per_point
            }
            GizmoMode::Rotate => {
                let axis = Vec3::AXES[constraint.key.axis];
                let along_view = into_basis.inverse() * axis;
                let spin = if !constraint.key.plane && along_view.z.abs() > 0.99995 {
                    axis * drag.x
                } else {
                    mask * (into_basis * Vec3::Z.cross(in_view))
                };
                spin / self.handle_size
            }
            GizmoMode::Scale => mask * ((drag.x - drag.y) / self.handle_size).max(-0.999),
            GizmoMode::Select | GizmoMode::Combined => Vec3::ZERO,
        }
    }

    /// Paint the constraint in the owning pane and show the typed value as accessible text.
    fn paint(&self, ui: &mut egui::Ui, world: &World, view: &ViewCamera, rect: egui::Rect) {
        let tokens = crate::theme::tokens(world);
        let mut constraint_text = None;
        let modal_text = self.modal.then(|| match self.mode {
            GizmoMode::Rotate => tr!(
                "ed-viewport-gizmo-modal-rotate",
                "Rotating: Enter or click confirms, Esc cancels"
            ),
            GizmoMode::Scale => tr!(
                "ed-viewport-gizmo-modal-scale",
                "Scaling: Enter or click confirms, Esc cancels"
            ),
            _ => tr!(
                "ed-viewport-gizmo-modal-translate",
                "Moving: Enter or click confirms, Esc cancels"
            ),
        });
        if self.modal
            && self.mode != GizmoMode::Translate
            && let Some(pivot) = self.pivot_screen
        {
            ui.painter_at(rect).line_segment(
                [pivot, self.last_pointer],
                egui::Stroke::new(crate::theme::FOCUS_RING_WIDTH, tokens.overlay.selection_outline),
            );
        }
        if let Some(constraint) = self.constraint {
            let center = self.edit.frame.translation;
            let basis = constraint.basis(self.edit.frame.rotation);
            let colors = [
                tokens.overlay.gizmo_x,
                tokens.overlay.gizmo_y,
                tokens.overlay.gizmo_z,
            ];
            let size = Vec2::new(rect.width(), rect.height());
            let reach = 2.0 * size.max_element() * self.units_per_point;
            let painter = ui.painter_at(rect);
            for (axis, color) in colors.into_iter().enumerate() {
                if constraint.mask()[axis] == 0.0 {
                    continue;
                }
                let offset = basis * Vec3::AXES[axis] * reach;
                if let Some((a, b)) = clip_segment_to_near(
                    view.eye,
                    view.forward(),
                    view.near,
                    center - offset,
                    center + offset,
                ) && let (Some(a), Some(b)) = (view.project(a, size), view.project(b, size))
                    && a.is_finite()
                    && b.is_finite()
                {
                    let (a, b) = if (a - b).length_squared() < 1.0
                        && let Some(center) = view.project(center, size)
                    {
                        let reach = match self.mode {
                            GizmoMode::Rotate => Vec2::new(size.x, 0.0),
                            GizmoMode::Scale => size,
                            _ => Vec2::new(0.0, size.y),
                        };
                        (center - reach, center + reach)
                    } else {
                        (a, b)
                    };
                    painter.line_segment(
                        [
                            rect.left_top() + egui::vec2(a.x, a.y),
                            rect.left_top() + egui::vec2(b.x, b.y),
                        ],
                        egui::Stroke::new(crate::theme::FOCUS_RING_WIDTH, color),
                    );
                }
            }
            let space = if constraint.local {
                tr!("ed-viewport-gizmo-space-local", "Local")
            } else {
                tr!("ed-viewport-gizmo-space-world", "World")
            };
            constraint_text = Some(if constraint.key.plane {
                let axes = ["YZ", "XZ", "XY"][constraint.key.axis];
                tr!(
                    "ed-viewport-gizmo-constraint-plane",
                    "{ $space } { $axes } plane",
                    space = space,
                    axes = axes
                )
            } else {
                let axis = ["X", "Y", "Z"][constraint.key.axis];
                tr!(
                    "ed-viewport-gizmo-constraint-axis",
                    "{ $space } { $axis } axis",
                    space = space,
                    axis = axis
                )
            });
        }
        let typed = self.typed().then(|| match self.mode {
            GizmoMode::Translate => tr!(
                "ed-viewport-gizmo-typed-meters",
                "Distance { $value } m",
                value = self.number
            ),
            GizmoMode::Rotate => tr!(
                "ed-viewport-gizmo-typed-degrees",
                "Rotation { $value }°",
                value = self.number
            ),
            _ => tr!(
                "ed-viewport-gizmo-typed-factor",
                "Scale factor { $value }",
                value = self.number
            ),
        });
        if modal_text.is_some() || constraint_text.is_some() || typed.is_some() {
            let area = rect.shrink2(ui.spacing().item_spacing);
            ui.scope_builder(egui::UiBuilder::new().max_rect(area), |ui| {
                egui::Frame::new()
                    .fill(tokens.well)
                    .inner_margin(ui.spacing().button_padding)
                    .show(ui, |ui| {
                        for text in modal_text.into_iter().chain(constraint_text).chain(typed) {
                            ui.colored_label(tokens.strong, text);
                        }
                    });
            });
        }
        self.paint_readout(ui, tokens, view, rect);
    }

    /// Draws the readout beside the gizmo's current center, kept inside the pane.
    fn paint_readout(
        &self,
        ui: &mut egui::Ui,
        tokens: &crate::theme::ThemeTokens,
        view: &ViewCamera,
        rect: egui::Rect,
    ) {
        let Some(readout) = &self.readout else {
            return;
        };
        let mut center = self.edit.frame.translation;
        if self.mode == GizmoMode::Translate {
            center += self.edit.moved_by();
        }
        let size = Vec2::new(rect.width(), rect.height());
        let Some(at) = view.project(center, size).filter(|at| at.is_finite()) else {
            return;
        };
        let spacing = ui.spacing().item_spacing;
        let min = rect.left_top() + egui::vec2(at.x, at.y) + egui::Vec2::splat(self.handle_size) * 0.5;
        let area = egui::Rect::from_min_max(min, rect.right_bottom() - spacing);
        if area.width() <= 0.0 || area.height() <= 0.0 {
            return;
        }
        ui.scope_builder(egui::UiBuilder::new().max_rect(area), |ui| {
            egui::Frame::new()
                .fill(tokens.well)
                .inner_margin(ui.spacing().button_padding)
                .show(ui, |ui| {
                    ui.colored_label(tokens.strong, readout.text());
                });
        });
    }
}

/// The smallest pointer distance from the pivot, in points, that measures a keyboard rotation or
/// scale; closer starts fall back to horizontal and vertical motion.
const MODAL_MIN_RADIUS: f32 = 8.0;

/// The smallest keyboard scale factor, so the pointer on the pivot never collapses the selection.
const MODAL_MIN_SCALE: f32 = 1e-3;

/// Checks that a parsed entry's form and unit dimension fit the active transform tool.
fn validate_entry(
    mode: GizmoMode,
    entry: &super::typed_entry::TypedEntry,
) -> Result<(), super::typed_entry::TypedEntryError> {
    use super::typed_entry::{TypedEntry, TypedEntryError, Unit};
    match (mode, entry) {
        (
            GizmoMode::Translate,
            TypedEntry::Absolute(_)
            | TypedEntry::Relative(_)
            | TypedEntry::Polar { .. }
            | TypedEntry::Amount {
                unit: None | Some(Unit::Length { .. }),
                ..
            },
        ) => Ok(()),
        (
            GizmoMode::Translate,
            TypedEntry::Angle { .. }
            | TypedEntry::Amount {
                unit: Some(Unit::Angle { .. }),
                ..
            },
        ) => Err(TypedEntryError {
            code: "typed_unit_mismatch",
            message: "a move drag takes a distance or coordinates, not an angle".to_owned(),
        }),
        (
            GizmoMode::Rotate,
            TypedEntry::Angle { .. }
            | TypedEntry::Amount {
                unit: None | Some(Unit::Angle { .. }),
                ..
            },
        ) => Ok(()),
        (GizmoMode::Rotate, _) => Err(TypedEntryError {
            code: "typed_unit_mismatch",
            message: "a rotate drag takes an angle, not a length or coordinates".to_owned(),
        }),
        (GizmoMode::Scale, TypedEntry::Amount { value, unit: None }) if *value > 0.0 => Ok(()),
        (GizmoMode::Scale, TypedEntry::Amount { unit: None, .. }) => Err(TypedEntryError {
            code: "typed_syntax",
            message: "a scale factor must be positive".to_owned(),
        }),
        (GizmoMode::Scale, _) => Err(TypedEntryError {
            code: "typed_unit_mismatch",
            message: "a scale drag takes a bare positive factor".to_owned(),
        }),
        _ => Err(TypedEntryError {
            code: "typed_syntax",
            message: "this tool does not accept a typed entry".to_owned(),
        }),
    }
}

/// Whether `ch` can start a typed entry (digits, sign, decimal point, or grammar prefix).
fn is_entry_start_char(ch: char) -> bool {
    ch.is_ascii_digit() || matches!(ch, '.' | '-' | '+' | '@' | '<')
}

/// Whether `ch` belongs to the typed-entry alphabet: digits, grammar punctuation, `°`, or a
/// unit/exponent letter (`c d e f g i k m n t`). The axis letters `x`, `y` and `z` are excluded
/// so a stray text event beside the X, Y or Z key never pollutes the typed number; a unit
/// therefore never spells `yd` (yards) via the keyboard, while `mm cm m km in ft mi deg °` type.
fn is_entry_char(ch: char) -> bool {
    ch.is_ascii_digit()
        || matches!(ch, '.' | '-' | '+' | ',' | '@' | '<' | '°')
        || matches!(
            ch.to_ascii_lowercase(),
            'c' | 'd' | 'e' | 'f' | 'g' | 'i' | 'k' | 'm' | 'n' | 't'
        )
}

/// Whether `text` is a valid keystroke chunk for the current typed buffer: every character must
/// belong to the entry alphabet, and an empty buffer only begins typed mode on a valid start
/// character so stray hotkeys never hijack an untyped pointer drag.
fn accepts_entry_text(current: &str, text: &str) -> bool {
    let mut chars = text.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    let first_ok = if current.is_empty() {
        is_entry_start_char(first)
    } else {
        is_entry_char(first)
    };
    first_ok && chars.all(is_entry_char)
}

/// The visible pane and its selected transform target.
pub(super) struct GizmoPane<'a> {
    pub(super) id: DragPane,
    /// The pane draws and takes the transform handle (not hidden, not the select tool).
    pub(super) handle: bool,
    /// The pane takes keyboard transforms (it is the active pane with the keys).
    pub(super) active: bool,
    pub(super) view: ViewCamera,
    pub(super) aspect: f32,
    pub(super) settings: &'a GizmoState,
    pub(super) selected: &'a [Entity],
    pub(super) primary: Entity,
    pub(super) current: Transform,
}

/// Drives the current handle and the owned preview for this pane.
pub(super) fn level_gizmo(
    ui: &mut egui::Ui,
    world: &mut World,
    response: &egui::Response,
    gizmo: &mut transform_gizmo_egui::Gizmo,
    pane: GizmoPane<'_>,
) {
    let _span = tracing::info_span!(target: "regia_editor", "level_gizmo").entered();
    let rect = response.rect;
    let mut state = world.remove_resource::<LevelGizmoDrag>().unwrap_or_default();
    if state.live.as_ref().is_some_and(|drag| {
        drag.pane == pane.id
            && (drag.selected != pane.selected
                || drag.tool != pane.settings.mode
                || !drag.edit.owns_preview(world))
    }) {
        state.cancel(world);
    }
    let live = state.live.as_ref().filter(|drag| drag.pane == pane.id);
    let (down, release, pressed, pointer, alt, command) = ui.input(|i| {
        (
            i.pointer.primary_down(),
            i.pointer.primary_released(),
            i.pointer.primary_pressed(),
            i.pointer.interact_pos().or_else(|| i.pointer.hover_pos()),
            i.modifiers.alt,
            i.modifiers.command,
        )
    });
    let pivot_held = live.is_none()
        && pane.settings.mode != GizmoMode::Translate
        && crate::command_palette::hold_chord(world, "gizmo.pivot_offset").is_some_and(|chord| {
            crate::editor_keymap::chord_held(ui.ctx(), chord, crate::editor_keymap::physical_keys(world))
        });
    let modes = if pivot_held {
        transform_gizmo_egui::GizmoMode::all_translate()
    } else {
        pane.settings.mode.handle_modes()
    };
    let space = live.map_or(pane.settings.space, |drag| drag.space);
    let shown = live.map_or_else(|| idle_pose(world, &pane), |drag| drag.raw);
    gizmo.update_config(transform_gizmo_egui::GizmoConfig {
        view_matrix: super::to_row(pane.view.view()),
        projection_matrix: super::to_row(pane.view.projection(pane.aspect)),
        viewport: rect,
        modes,
        orientation: if space == GizmoSpace::World {
            transform_gizmo_egui::GizmoOrientation::Global
        } else {
            transform_gizmo_egui::GizmoOrientation::Local
        },
        snapping: pane.settings.snaps(
            if pivot_held {
                GizmoMode::Translate
            } else {
                live.map_or(pane.settings.mode, |drag| drag.mode)
            },
            command,
        ),
        snap_distance: pane.settings.snap_distance,
        snap_angle: pane.settings.snap_angle_deg.to_radians(),
        snap_scale: pane.settings.snap_scale,
        pixels_per_point: ui.ctx().pixels_per_point(),
        // Axis colors, size, idle opacity and hover color come from the theme (ADR-13270).
        visuals: super::gizmo_visuals(&crate::theme::tokens(world).overlay),
        ..*gizmo.config()
    });
    let enabled =
        pane.handle && !state.suppressed() && (state.live.is_none() || live.is_some_and(|drag| !drag.modal));
    let target = [super::gizmo_target(&shown)];
    if enabled && live.is_none() && ui.input(|i| i.pointer.primary_pressed()) {
        // A pane hidden during cancellation can still have a held handle in its picker.
        super::gizmo_update(ui, gizmo, response, &target, false, false);
    }
    let sample = super::gizmo_update(ui, gizmo, response, &target, enabled, live.is_some() && release);
    // The combined tool draws every handle family; the grabbed handle names the operation.
    let grabbed = sample.as_ref().map_or(pane.settings.mode, |(result, _)| {
        grabbed_mode(pane.settings.mode, result)
    });
    let updated = sample.and_then(|(_, updated)| updated.first().and_then(super::transform_from_gizmo));
    if live.is_none()
        && let Some(raw) = updated
    {
        if pivot_held {
            let items = crate::viewport_ops::selection_items(world, pane.selected);
            let pivot = world
                .get_resource::<crate::viewport_ops::GizmoPivot>()
                .copied()
                .unwrap_or_default()
                .0;
            let parent = crate::viewport_ops::parent_affine(world, pane.primary);
            let bare = crate::viewport_ops::selection_pivot(world, &items, Some(pane.primary), pivot, &[])
                .unwrap_or(pane.current.translation);
            crate::viewport_ops::set_pivot_offset(
                world,
                pane.selected,
                raw.translation - parent.transform_point3(bare),
            );
        } else if let Some(pointer) = ui.input(|i| i.pointer.press_origin().or(pointer)) {
            match GizmoDragSession::begin(world, pane.selected, Some(pane.primary), alt) {
                Ok(edit) => {
                    response.request_focus();
                    state.live = Some(PointerDrag::new(
                        world,
                        edit,
                        DragStart {
                            pane: pane.id,
                            mode: grabbed,
                            modal: false,
                            view: pane.view,
                            rect,
                            handle_size: gizmo.config().visuals.gizmo_size,
                            settings: pane.settings,
                            shown,
                            raw,
                            pointer,
                            alt,
                        },
                    ));
                }
                Err(error) => {
                    tracing::warn!(target: "regia_editor", "gizmo drag: {error}");
                    state.suppress(pane.id);
                }
            }
        }
    }
    if pane.active
        && state.live.is_none()
        && let Some(ModalRequest(mode)) = world.remove_resource::<ModalRequest>()
    {
        start_modal(world, response, gizmo, &pane, &mut state, mode, shown, pointer);
    }
    if let Some(drag) = state.live.as_mut().filter(|drag| drag.pane == pane.id) {
        drag.seen_frame = ui.ctx().cumulative_frame_nr();
        if let Some(raw) = updated {
            drag.raw = raw;
        }
        let at = pointer.unwrap_or(drag.last_pointer);
        drag.last_pointer = at;
        let raw_pose = if drag.modal {
            drag.raw_pose()
        } else {
            snapped_pose(ui, world, &pane, drag, pointer, rect)
        };
        let length = world
            .get_resource::<DisplayUnits>()
            .map(|units| units.length)
            .unwrap_or_default();
        if let Some((delta, readout)) = drag.delta(at, pane.settings, command, raw_pose, length)
            && drag.edit.preview(world, delta)
        {
            drag.readout = readout;
        }
        drag.paint(ui, world, &pane.view, rect);
        if pane.handle && !drag.modal && drag.constraint.is_none() {
            super::paint_gizmo(ui, gizmo);
        }
        let modal = drag.modal;
        if (drag.confirm || if modal { pressed } else { release })
            && let Some(drag) = state.live.take()
        {
            // A confirming click must not reach the picker or the handle under it.
            state.suppress(pane.id);
            if drag.mode == GizmoMode::Translate
                && let Some((primary, from)) = drag.primary_start
            {
                let moved = Vec3::from(crate::hierarchy_ops::world_affine(world, primary).translation) - from;
                if moved.length() > f32::EPSILON && moved.is_finite() {
                    world.insert_resource(crate::surface_tools::SlideDirection(moved.normalize()));
                }
            }
            drag.edit.commit(world, true);
            super::gizmo_update(ui, gizmo, response, &target, false, false);
        } else if !modal && !down {
            state.cancel(world);
        }
        ui.ctx().request_repaint();
    } else if pane.handle {
        if enabled
            && pane.settings.mode == GizmoMode::Translate
            && let Some(pointer) = pointer.filter(|pointer| rect.contains(*pointer))
        {
            vertex_snap(ui, world, &pane, rect, pointer, None);
        }
        super::paint_gizmo(ui, gizmo);
    }
    if !pivot_held && let Some(text) = super::scale_snap_cue(pane.settings, command) {
        paint_scale_snap_cue(
            ui,
            world,
            &pane,
            rect,
            shown.translation,
            gizmo.config().visuals.gizmo_size,
            text,
        );
    }
    if state.live.is_some() || state.suppressed() {
        world.insert_resource(state);
    }
}

/// The single operation a handle drag performs: the tool itself, or for the combined tool the
/// family of the handle the gizmo reports as grabbed.
pub(crate) fn grabbed_mode(tool: GizmoMode, result: &transform_gizmo_egui::GizmoResult) -> GizmoMode {
    use transform_gizmo_egui::GizmoResult;
    if tool != GizmoMode::Combined {
        return tool;
    }
    match result {
        GizmoResult::Translation { .. } => GizmoMode::Translate,
        GizmoResult::Rotation { .. } | GizmoResult::Arcball { .. } => GizmoMode::Rotate,
        GizmoResult::Scale { .. } => GizmoMode::Scale,
    }
}

/// Starts a keyboard transform of the selection from the pointer, or from a point one handle
/// length right of the pivot when the pointer is outside the pane.
#[expect(
    clippy::too_many_arguments,
    reason = "the pane's UI, world, handle and drag state are all live borrows of the caller"
)]
fn start_modal(
    world: &mut World,
    response: &egui::Response,
    gizmo: &transform_gizmo_egui::Gizmo,
    pane: &GizmoPane<'_>,
    state: &mut LevelGizmoDrag,
    mode: GizmoMode,
    shown: Transform,
    pointer: Option<egui::Pos2>,
) {
    let rect = response.rect;
    let edit = match GizmoDragSession::begin(world, pane.selected, Some(pane.primary), false) {
        Ok(edit) => edit,
        Err(error) => {
            tracing::warn!(target: "regia_editor", "keyboard transform: {error}");
            return;
        }
    };
    let handle_size = gizmo.config().visuals.gizmo_size;
    let mut drag = PointerDrag::new(
        world,
        edit,
        DragStart {
            pane: pane.id,
            mode,
            modal: true,
            view: pane.view,
            rect,
            handle_size,
            settings: pane.settings,
            shown,
            raw: shown,
            pointer: rect.center(),
            alt: false,
        },
    );
    let start = pointer.filter(|at| rect.contains(*at)).unwrap_or_else(|| {
        drag.pivot_screen
            .map_or(rect.center(), |pivot| pivot + egui::vec2(drag.handle_size, 0.0))
    });
    drag.start_pointer = start;
    drag.last_pointer = start;
    response.request_focus();
    state.live = Some(drag);
}

/// The scale snap cue: a framed label under the scale handle's center, in the gizmo ring's theme
/// color, at the theme's small text size (so it follows `ui_scale`).
fn paint_scale_snap_cue(
    ui: &egui::Ui,
    world: &World,
    pane: &GizmoPane<'_>,
    rect: egui::Rect,
    origin: Vec3,
    handle_size: f32,
    text: String,
) {
    let size = Vec2::new(rect.width(), rect.height());
    let Some(at) = pane.view.project(origin, size) else {
        return;
    };
    let color = crate::theme::tokens(world).overlay.gizmo_ring;
    let painter = ui.painter_at(rect);
    let font = egui::TextStyle::Small.resolve(ui.style());
    let galley = painter.layout_no_wrap(text, font, color);
    let pad = ui.spacing().button_padding;
    let anchor = rect.left_top() + egui::vec2(at.x, at.y + handle_size * 0.5 + pad.y);
    let frame = egui::Rect::from_center_size(
        anchor + egui::vec2(0.0, galley.size().y * 0.5),
        galley.size() + 2.0 * pad,
    );
    painter.rect(
        frame,
        ui.visuals().widgets.noninteractive.corner_radius,
        ui.visuals().extreme_bg_color,
        egui::Stroke::new(crate::theme::FOCUS_RING_WIDTH, color),
        egui::StrokeKind::Inside,
    );
    painter.galley(frame.min + pad, galley, color);
}
fn idle_pose(world: &World, pane: &GizmoPane<'_>) -> Transform {
    let pivot = world
        .get_resource::<crate::viewport_ops::GizmoPivot>()
        .copied()
        .unwrap_or_default()
        .0;
    let items = crate::viewport_ops::selection_items(world, pane.selected);
    let anchor = items
        .iter()
        .find(|(entity, _)| *entity == pane.primary)
        .or_else(|| items.last())
        .map_or(pane.primary, |(entity, _)| *entity);
    let local = crate::viewport_ops::gizmo_frame_in(world, &items, Some(anchor), pivot, pane.selected)
        .unwrap_or(pane.current);
    let parent = crate::viewport_ops::parent_affine(world, anchor);
    let pose = crate::viewport_ops::to_world(parent, &local);
    let space = pane.settings.space;
    if space == GizmoSpace::World {
        return pose;
    }
    let (_, parent_rotation, _) = parent.to_scale_rotation_translation();
    Transform {
        rotation: crate::viewport_ops::space_basis(
            space,
            pose.rotation,
            parent_rotation,
            view_rotation(&pane.view),
        ),
        ..pose
    }
}

fn snapped_pose(
    ui: &egui::Ui,
    world: &World,
    pane: &GizmoPane<'_>,
    drag: &PointerDrag,
    pointer: Option<egui::Pos2>,
    rect: egui::Rect,
) -> Transform {
    let pose = drag.raw_pose();
    if drag.mode != GizmoMode::Translate || drag.constraint.is_some() || drag.typed() {
        return pose;
    }
    let Some(pointer) = pointer.filter(|pointer| rect.contains(*pointer)) else {
        return pose;
    };
    if let Some(translation) = vertex_snap(
        ui,
        world,
        pane,
        rect,
        pointer,
        Some((&drag.vertex_offsets, pose.translation)),
    ) {
        return Transform { translation, ..pose };
    }
    let size = Vec2::new(rect.width(), rect.height());
    let local = Vec2::new(pointer.x - rect.left(), pointer.y - rect.top());
    let surface = world
        .get_resource::<crate::surface_tools::SurfaceSnap>()
        .copied()
        .unwrap_or_default();
    if surface.enabled
        && let Some(hit) = crate::surface_tools::surface_at(world, &pane.view, size, local, pane.selected)
    {
        return match &drag.rest {
            Some(rest) if surface.rest => {
                crate::surface_tools::surface_rest_pose(&drag.edit.frame, rest, &hit, &surface)
            }
            _ => crate::surface_tools::surface_snap_pose(&drag.edit.frame, &hit, &surface),
        };
    }
    pose
}

/// Vertex snap while translating: marks the candidate vertices and the chosen target, and returns
/// the pivot translation that snaps. `moving` is the drag's snap points relative to the pivot and
/// the pivot's current position, when a drag runs; with vertex-to-vertex offsets the nearest one
/// lands on the target and is marked too.
fn vertex_snap(
    ui: &egui::Ui,
    world: &World,
    pane: &GizmoPane<'_>,
    rect: egui::Rect,
    pointer: egui::Pos2,
    moving: Option<(&[Vec3], Vec3)>,
) -> Option<Vec3> {
    let options = world
        .get_resource::<crate::surface_tools::PlacementOptions>()
        .copied()
        .unwrap_or_default();
    let vertex_on = options.vertex_snap
        || crate::command_palette::hold_chord(world, "gizmo.vertex_snap").is_some_and(|chord| {
            crate::editor_keymap::chord_held(ui.ctx(), chord, crate::editor_keymap::physical_keys(world))
        });
    if !vertex_on {
        return None;
    }
    let to_vertex = options.vertex_mode == crate::surface_tools::VertexSnapMode::VertexToVertex;
    // Pivot mode keeps its own target rule (only the active entity's meshes left out); vertex mode
    // moves the whole selection, so none of it is a target.
    let ignored = if to_vertex {
        pane.selected
    } else {
        std::slice::from_ref(&pane.primary)
    };
    let size = Vec2::new(rect.width(), rect.height());
    let local = Vec2::new(pointer.x - rect.left(), pointer.y - rect.top());
    let ring = ui.spacing().interact_size.y / 3.0;
    let target = crate::surface_tools::vertex_target_at(
        world,
        &pane.view,
        size,
        local,
        ignored,
        options.vertex_colliders,
        ring * 2.0,
    )?;
    let tokens = crate::theme::tokens(world);
    let painter = ui.painter_at(rect);
    let at = |p: Vec3| {
        pane.view
            .project(p, size)
            .map(|px| rect.left_top() + egui::vec2(px.x, px.y))
    };
    for candidate in &target.candidates {
        if let Some(pos) = at(*candidate) {
            painter.circle_filled(
                pos,
                crate::theme::FOCUS_RING_WIDTH * 1.5,
                tokens.overlay.selection_outline,
            );
        }
    }
    let stroke = egui::Stroke::new(crate::theme::FOCUS_RING_WIDTH, tokens.overlay.selection_outline);
    if let Some(pos) = at(target.position) {
        painter.circle_stroke(pos, ring, stroke);
    }
    let Some((offsets, pivot)) = moving.filter(|(offsets, _)| to_vertex && !offsets.is_empty()) else {
        return Some(target.position);
    };
    let offset = crate::surface_tools::nearest_source_offset(offsets, pivot, target.position)?;
    if let Some(pos) = at(pivot + offset) {
        painter.circle_stroke(
            pos,
            ring * 0.5,
            egui::Stroke::new(crate::theme::FOCUS_RING_WIDTH, tokens.overlay.gizmo_ring),
        );
    }
    Some(target.position - offset)
}

#[cfg(test)]
mod tests {
    use super::*;
    use transform_gizmo_egui::GizmoResult;

    #[test]
    fn combined_tool_takes_the_grabbed_handle_family() {
        let translation = GizmoResult::Translation {
            delta: [1.0, 0.0, 0.0].into(),
            total: [1.0, 0.0, 0.0].into(),
        };
        let rotation = GizmoResult::Rotation {
            axis: [0.0, 1.0, 0.0].into(),
            delta: 0.1,
            total: 0.1,
            is_view_axis: false,
        };
        let arcball = GizmoResult::Arcball {
            delta: [0.0, 0.0, 0.0, 1.0].into(),
            total: [0.0, 0.0, 0.0, 1.0].into(),
        };
        let scale = GizmoResult::Scale {
            total: [2.0, 2.0, 2.0].into(),
        };
        let combined = GizmoMode::Combined;
        assert_eq!(grabbed_mode(combined, &translation), GizmoMode::Translate);
        assert_eq!(grabbed_mode(combined, &rotation), GizmoMode::Rotate);
        assert_eq!(grabbed_mode(combined, &arcball), GizmoMode::Rotate);
        assert_eq!(grabbed_mode(combined, &scale), GizmoMode::Scale);
        // A single-family tool keeps its own mode whatever the gizmo reports.
        for tool in [GizmoMode::Translate, GizmoMode::Rotate, GizmoMode::Scale] {
            for result in [&translation, &rotation, &arcball, &scale] {
                assert_eq!(grabbed_mode(tool, result), tool);
            }
        }
    }
}
