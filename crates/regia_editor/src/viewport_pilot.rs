// SPDX-License-Identifier: MPL-2.0
//! Pilot, look-through and the viewport's camera menu (spec addendum § 3.6-3.7, ADR-7768,
//! ADR-14929, `book/agents/viewport-tools.md`).
//!
//! Every perspective pane runs its own session, keyed by [`PaneKey`]: a main-viewport pane or a
//! pane of a viewport instance ([`crate::viewport_instance`]). Each pane pilots or looks through
//! its own target, and ending one pane's session puts back that pane's camera only.
//!
//! **Pilot** locks a pane's editor camera to an entity: a scene camera, a light or any entity with
//! a `Transform`. The camera jumps to the entity's position and facing (its −Z); from then on every
//! camera move (fly, pan, dolly, the SpaceMouse, an eased focus) moves the entity by exactly the
//! camera's motion, and every turn turns it by the camera's turn. While piloting, the orbit drags
//! look around in place instead of circling a point ahead. The whole session is one undo step: the
//! frames that moved the entity coalesce into one transform edit, sealed when the session begins
//! and when it ends. One pilot runs at a time (starting one ends a pilot in another pane), since
//! two would interleave edits inside one undo step. Eject (the banner's button, `Ctrl+Shift+L`
//! again, the `view.eject` command, `editor.pilot { entity: null }`) ends it and leaves the pane's
//! camera where it is, with its own field of view back.
//!
//! **Look through** shows a scene camera's view without editing anything: the pane's camera takes
//! that camera's pose and field of view every frame (navigation is ignored), until another camera
//! is picked or **Editor camera** returns to the pose saved when it began. Any number of panes can
//! look through cameras at once.
//!
//! For a scene camera (`regia_render::Camera`) both use its vertical field of view, so the framing
//! is the game's. Orthographic scene cameras still draw in perspective, as the runtime frame does
//! (ADR-869). Orthographic panes (top, front, side) run no session: a pane switched away from
//! perspective drops its session where it stands.
//!
//! The viewport toolbar's **Camera** menu ([`camera_menu`]) acts on the toolbar's active pane: it
//! lists every scene camera (with a search field), looks through or pilots one, pilots the
//! selection, ejects, sets the camera preview size ([`crate::camera_preview`]) and toggles the
//! composition guides ([`crate::overlays::ViewportGuides`]). The pane hook ([`pane_hook`]) runs the
//! follow step and draws the "Piloting `<name>`" banner with its Eject button and the guides in
//! every perspective pane. Palette commands and the pilot hotkey act on the focused pane
//! ([`target_pane`]).

use std::collections::BTreeMap;

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_core::math::{Quat, Vec3};
use regia_ecs::prelude::*;
use regia_scene::prelude::Transform;
use serde_json::{Value, json};

use crate::command::{SetTransform, UndoStack};
use crate::viewport::EditorCamera;
use crate::viewport_agent::Handler;
use crate::viewport_instance::ViewportInstances;
use crate::views::{ViewKind, ViewportLayout};

/// The orbit pitch limit of [`EditorCamera::orbit`], radians: a piloted pose never leaves it,
/// so the next drag does not jump.
const PITCH_LIMIT: f32 = 1.45;

/// The number of panes of one viewport ([`ViewportLayout::panes`]).
const PANES: usize = 4;

/// One viewport pane: a pane of the main viewport (`instance: None`) or of a viewport instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct PaneKey {
    /// The viewport instance id, or `None` for the main viewport.
    pub instance: Option<u64>,
    /// The pane index, 0 to 3 ([`ViewportLayout::panes`]).
    pub pane: usize,
}

impl PaneKey {
    /// The main viewport's first pane (the agent methods' default).
    pub const MAIN: Self = Self {
        instance: None,
        pane: 0,
    };

    /// The protocol form: `{ instance: id|null, pane }`.
    #[must_use]
    pub fn to_json(self) -> Value {
        json!({ "instance": self.instance, "pane": self.pane })
    }
}

/// What a pane is locked to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PilotMode {
    /// Camera moves move and turn the entity (one undo step per session).
    Pilot,
    /// The view follows a scene camera; nothing is edited.
    LookThrough,
}

impl PilotMode {
    /// The protocol name (`pilot`, `look_through`).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Pilot => "pilot",
            Self::LookThrough => "look_through",
        }
    }
}

/// One pane's running pilot or look-through session (view state: never saved, never on the undo
/// stack itself).
#[derive(Debug, Clone, PartialEq)]
pub struct ViewportPilot {
    /// The piloted or viewed entity.
    pub entity: Entity,
    /// Pilot or look through.
    pub mode: PilotMode,
    /// The pane's camera when the session began: look-through returns to it, pilot restores its
    /// field of view.
    pub saved: EditorCamera,
    /// The pane's camera after the last follow step (the next step's motion is measured from it).
    camera: EditorCamera,
    /// The entity's world rotation relative to the camera's: `entity = camera_rotation * offset`.
    offset: Quat,
    /// The egui frame of the last pane follow step: egui's second pass of a frame repeats the held
    /// fly keys, and the entity must move once per painted frame.
    followed_frame: Option<u64>,
}

/// Every pane's session, the cameras written outside a pane's draw and the focused pane.
#[derive(Resource, Debug, Clone, Default)]
pub struct ViewportPilots {
    /// The running sessions by pane.
    sessions: BTreeMap<PaneKey, ViewportPilot>,
    /// Cameras a session start, follow or eject wrote while the pane was not drawing: the pane
    /// takes its entry as the truth on its next draw (its own copy is older).
    pending: BTreeMap<PaneKey, EditorCamera>,
    /// The pane that holds the keyboard focus (the last pane drawn active in a focused panel).
    focus: Option<PaneKey>,
}

impl ViewportPilots {
    /// The session of `pane`, if one runs.
    #[must_use]
    pub fn get(&self, pane: PaneKey) -> Option<&ViewportPilot> {
        self.sessions.get(&pane)
    }

    /// Every running session, ordered by pane (main viewport first).
    pub fn iter(&self) -> impl Iterator<Item = (PaneKey, &ViewportPilot)> {
        self.sessions.iter().map(|(pane, session)| (*pane, session))
    }

    /// The focused pane, once one has been drawn.
    #[must_use]
    pub fn focus(&self) -> Option<PaneKey> {
        self.focus
    }

    /// Whether no session runs.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.sessions.is_empty()
    }

    /// Forgets every camera written outside a pane's draw (the caller wrote the panes itself).
    pub fn clear_pending(&mut self) {
        self.pending.clear();
    }
}

/// Why a pilot or look-through could not begin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PilotError {
    /// The entity does not exist.
    NotFound,
    /// The entity has no `Transform`.
    NoTransform,
    /// Look through needs a scene camera (`regia_render::Camera`).
    NotACamera,
    /// Pilot edits the level: not in a play world.
    Playing,
    /// Nothing is selected to pilot.
    NoSelection,
    /// `fly` was asked with no pilot session running in the pane.
    NotActive,
    /// The viewport instance is not registered, or the pane index is past 3.
    NoPane,
    /// The pane shows an orthographic view (top, front, side).
    NotPerspective,
}

impl PilotError {
    /// The stable agent error reason.
    #[must_use]
    pub fn code(self) -> &'static str {
        match self {
            Self::NotFound => "pilot_not_found",
            Self::NoTransform => "pilot_no_transform",
            Self::NotACamera => "look_through_not_camera",
            Self::Playing => "pilot_in_play",
            Self::NoSelection => "pilot_no_selection",
            Self::NotActive => "pilot_not_active",
            Self::NoPane => "pilot_no_pane",
            Self::NotPerspective => "pilot_pane_not_perspective",
        }
    }

    /// A sentence for the status line.
    #[must_use]
    pub fn message(self) -> &'static str {
        match self {
            Self::NotFound => "the entity does not exist",
            Self::NoTransform => "the entity has no transform to pilot",
            Self::NotACamera => "only a scene camera can be looked through",
            Self::Playing => "pilot edits the level; stop play first",
            Self::NoSelection => "select a camera, light or entity to pilot",
            Self::NotActive => "no pilot session is running in the pane",
            Self::NoPane => "the viewport pane does not exist",
            Self::NotPerspective => "pilot and look through need a perspective pane",
        }
    }

    fn rpc(self) -> RpcError {
        let hint = match self {
            Self::NotFound => "pass an entity id from editor.cameras or the outliner",
            Self::NoTransform => "pilot an entity that has a Transform",
            Self::NotACamera => "pass a camera from editor.cameras, or use editor.pilot",
            Self::Playing => "editor.stop_play first",
            Self::NoSelection => "pass `entity`",
            Self::NotActive => "start one with editor.pilot { entity } in the same pane",
            Self::NoPane => "pass a registered viewport `instance` (or null) and a `pane` from 0 to 3",
            Self::NotPerspective => "switch the pane to a perspective view, or pass another `pane`",
        };
        RpcError::new(INVALID_PARAMS, self.code(), self.message(), hint)
    }
}

/// The world rotation of the editor camera's view (looking down its −Z).
#[must_use]
pub fn camera_rotation(camera: &EditorCamera) -> Quat {
    Quat::from_rotation_y(camera.yaw) * Quat::from_rotation_x(-camera.pitch)
}

/// The unit vector from the orbit target to the eye.
fn orbit_dir(yaw: f32, pitch: f32) -> Vec3 {
    let (sin_yaw, cos_yaw) = yaw.sin_cos();
    let (sin_pitch, cos_pitch) = pitch.sin_cos();
    Vec3::new(cos_pitch * sin_yaw, sin_pitch, cos_pitch * cos_yaw)
}

/// An entity's world position and rotation (from its local transforms up the hierarchy).
#[must_use]
pub fn entity_pose(world: &World, entity: Entity) -> Option<(Vec3, Quat)> {
    world.get::<Transform>(entity)?;
    let (rotation, translation) = crate::camera_nav::world_pose(world, entity);
    Some((translation, rotation))
}

/// The editor camera at `eye` looking along `rotation`'s forward (−Z), keeping `base`'s
/// distance, speed and field of view. The pitch stays inside the orbit limit.
#[must_use]
pub fn camera_at(base: &EditorCamera, eye: Vec3, rotation: Quat) -> EditorCamera {
    let back = -(rotation * Vec3::NEG_Z).normalize_or(Vec3::NEG_Z);
    let pitch = back.y.clamp(-1.0, 1.0).asin().clamp(-PITCH_LIMIT, PITCH_LIMIT);
    let yaw = if back.x.abs() + back.z.abs() > 1e-6 {
        back.x.atan2(back.z)
    } else {
        // Straight up or down: the entity's up gives the heading.
        let up = rotation * Vec3::Y;
        (-up.x).atan2(-up.z)
    };
    let mut camera = base.clone();
    camera.yaw = yaw;
    camera.pitch = pitch;
    camera.target = eye - orbit_dir(yaw, pitch) * camera.distance;
    camera
}

/// A scene camera's vertical field of view in degrees.
fn camera_fov_deg(world: &World, entity: Entity) -> Option<f32> {
    world
        .get::<regia_render::Camera>(entity)
        .map(|camera| camera.fov_y.to_degrees())
        .filter(|fov| fov.is_finite())
        .map(|fov| fov.clamp(1.0, 179.0))
}

/// A pane's view kind and camera as the world holds them: the main viewport's perspective first
/// pane is the [`EditorCamera`] resource, its other panes are [`ViewportLayout`] entries, and an
/// instance's panes come from its [`ViewportInstances`] record. `None` for an unregistered
/// instance or a pane index past 3.
#[must_use]
pub fn pane_view(world: &World, pane: PaneKey) -> Option<(ViewKind, EditorCamera)> {
    if pane.pane >= PANES {
        return None;
    }
    match pane.instance {
        None => {
            let slot = world.get_resource::<ViewportLayout>().map_or_else(
                || ViewportLayout::default().panes[pane.pane].clone(),
                |layout| layout.panes[pane.pane].clone(),
            );
            if pane.pane == 0 && slot.kind == ViewKind::Perspective {
                let camera = world.get_resource::<EditorCamera>().cloned().unwrap_or_default();
                Some((slot.kind, camera))
            } else {
                Some((slot.kind, slot.camera))
            }
        }
        Some(id) => world
            .get_resource::<ViewportInstances>()?
            .get(id)
            .map(|record| record.instance.pane_camera(pane.pane)),
    }
}

/// Writes `camera` into `pane` where the world keeps it (see [`pane_view`]) and queues it for the
/// pane's next draw.
fn write_pane(world: &mut World, pane: PaneKey, camera: EditorCamera) {
    if pane.pane >= PANES {
        return;
    }
    match pane.instance {
        None => {
            let main_perspective = pane.pane == 0
                && pane_view(world, pane).is_some_and(|(kind, _)| kind == ViewKind::Perspective);
            if main_perspective {
                world.insert_resource(camera.clone());
                if let Some(mut layout) = world.get_resource_mut::<ViewportLayout>() {
                    layout.panes[0].camera = camera.clone();
                }
            } else {
                world.get_resource_or_insert_with(ViewportLayout::default).panes[pane.pane].camera =
                    camera.clone();
            }
        }
        Some(id) => {
            let written = camera.clone();
            ViewportInstances::edit(world, id, false, move |instance| {
                instance.set_pane_camera(pane.pane, written);
            });
        }
    }
    world
        .get_resource_or_insert_with(ViewportPilots::default)
        .pending
        .insert(pane, camera);
}

/// The session of `pane`, if one runs.
#[must_use]
pub fn session(world: &World, pane: PaneKey) -> Option<&ViewportPilot> {
    world.get_resource::<ViewportPilots>()?.get(pane)
}

/// The session of the main viewport's first pane, if one runs.
#[must_use]
pub fn current(world: &World) -> Option<&ViewportPilot> {
    session(world, PaneKey::MAIN)
}

/// Whether the primary selection is a piloted entity (its gizmo would sit on the eye, so the
/// viewport hides it while the session runs).
#[must_use]
pub fn hides_gizmo(world: &World) -> bool {
    let Some(primary) = world
        .get_resource::<crate::selection::Selection>()
        .and_then(crate::selection::Selection::primary)
    else {
        return false;
    };
    world.get_resource::<ViewportPilots>().is_some_and(|pilots| {
        pilots
            .sessions
            .values()
            .any(|s| s.mode == PilotMode::Pilot && s.entity == primary)
    })
}

/// The pane palette commands and the pilot hotkey act on: the focused pane while it still exists,
/// else the main viewport's active pane.
#[must_use]
pub fn target_pane(world: &World) -> PaneKey {
    world
        .get_resource::<ViewportPilots>()
        .and_then(ViewportPilots::focus)
        .filter(|pane| pane_view(world, *pane).is_some())
        .unwrap_or_else(|| PaneKey {
            instance: None,
            pane: world
                .get_resource::<ViewportLayout>()
                .map_or(0, |layout| layout.active.min(PANES - 1)),
        })
}

/// Records `pane` as the focused pane (written only when it changes).
pub fn note_focus(world: &mut World, pane: PaneKey) {
    let current = world
        .get_resource::<ViewportPilots>()
        .and_then(ViewportPilots::focus);
    if current != Some(pane) {
        world.get_resource_or_insert_with(ViewportPilots::default).focus = Some(pane);
    }
}

/// Removes `pane`'s session without touching its camera, sealing a pilot's undo step.
fn drop_session(world: &mut World, pane: PaneKey) -> Option<ViewportPilot> {
    let state = world
        .get_resource_mut::<ViewportPilots>()?
        .sessions
        .remove(&pane)?;
    if state.mode == PilotMode::Pilot {
        world.get_resource_or_insert_with(UndoStack::new).seal();
    }
    Some(state)
}

/// Begins piloting or looking through `entity` in `pane` (ending that pane's session first; the
/// camera saved by the first one is kept, so **Editor camera** always returns to where the user
/// was). Starting a pilot ejects a pilot running in any other pane.
///
/// # Errors
///
/// [`PilotError`] when the entity is missing, has no transform, is not a camera (look through),
/// the world is a play world (pilot), the pane does not exist or is not a perspective pane.
pub fn start_in(world: &mut World, pane: PaneKey, entity: Entity, mode: PilotMode) -> Result<(), PilotError> {
    if world.get_entity(entity).is_err() {
        return Err(PilotError::NotFound);
    }
    if mode == PilotMode::Pilot && world.contains_resource::<crate::render::PlayWorld>() {
        return Err(PilotError::Playing);
    }
    if mode == PilotMode::LookThrough && world.get::<regia_render::Camera>(entity).is_none() {
        return Err(PilotError::NotACamera);
    }
    let Some((eye, rotation)) = entity_pose(world, entity) else {
        return Err(PilotError::NoTransform);
    };
    let Some((kind, pane_camera)) = pane_view(world, pane) else {
        return Err(PilotError::NoPane);
    };
    if kind != ViewKind::Perspective {
        return Err(PilotError::NotPerspective);
    }
    let saved = match drop_session(world, pane) {
        Some(previous) => previous.saved,
        None => pane_camera,
    };
    if mode == PilotMode::Pilot {
        let others: Vec<PaneKey> = world
            .get_resource::<ViewportPilots>()
            .map(|pilots| {
                pilots
                    .iter()
                    .filter(|(_, s)| s.mode == PilotMode::Pilot)
                    .map(|(key, _)| key)
                    .collect()
            })
            .unwrap_or_default();
        for other in others {
            eject_in(world, other);
        }
    }
    let mut camera = camera_at(&saved, eye, rotation);
    if let Some(fov) = camera_fov_deg(world, entity) {
        camera.fov_deg = fov;
    }
    let offset = (camera_rotation(&camera).inverse() * rotation).normalize();
    if mode == PilotMode::Pilot {
        // The session's moves coalesce into one entry, apart from any edit before it.
        world.get_resource_or_insert_with(UndoStack::new).seal();
    }
    world
        .get_resource_or_insert_with(ViewportPilots::default)
        .sessions
        .insert(
            pane,
            ViewportPilot {
                entity,
                mode,
                saved,
                camera: camera.clone(),
                offset,
                followed_frame: None,
            },
        );
    write_pane(world, pane, camera);
    Ok(())
}

/// [`start_in`] on the main viewport's first pane.
///
/// # Errors
///
/// As [`start_in`].
pub fn start(world: &mut World, entity: Entity, mode: PilotMode) -> Result<(), PilotError> {
    start_in(world, PaneKey::MAIN, entity, mode)
}

/// Pilots the primary selection from `pane`.
///
/// # Errors
///
/// [`PilotError::NoSelection`] with nothing selected, else as [`start_in`].
pub fn pilot_selection_in(world: &mut World, pane: PaneKey) -> Result<Entity, PilotError> {
    let entity = world
        .get_resource::<crate::selection::Selection>()
        .and_then(crate::selection::Selection::primary)
        .ok_or(PilotError::NoSelection)?;
    start_in(world, pane, entity, PilotMode::Pilot).map(|()| entity)
}

/// Pilots the primary selection from the main viewport's first pane.
///
/// # Errors
///
/// As [`pilot_selection_in`].
pub fn pilot_selection(world: &mut World) -> Result<Entity, PilotError> {
    pilot_selection_in(world, PaneKey::MAIN)
}

/// Ends `pane`'s session; every other pane keeps its own. Pilot leaves the pane's camera where it
/// is (its own field of view back) and seals the session's undo step; look through returns the
/// pane to the saved camera. Answers the session that ended.
pub fn eject_in(world: &mut World, pane: PaneKey) -> Option<ViewportPilot> {
    let state = drop_session(world, pane)?;
    match state.mode {
        PilotMode::Pilot => {
            if let Some((_, mut camera)) = pane_view(world, pane) {
                camera.fov_deg = state.saved.fov_deg;
                write_pane(world, pane, camera);
            }
        }
        PilotMode::LookThrough => write_pane(world, pane, state.saved.clone()),
    }
    Some(state)
}

/// [`eject_in`] on the main viewport's first pane.
pub fn eject(world: &mut World) -> Option<ViewportPilot> {
    eject_in(world, PaneKey::MAIN)
}

/// Moves `entity` by the world-space `delta` and, when given, gives it the world rotation
/// `rotation`, as one coalescing transform edit (the session's undo step). A move that does not
/// turn keeps the entity's rotation bit for bit.
fn move_entity(world: &mut World, entity: Entity, delta: Vec3, rotation: Option<Quat>) {
    let Some(old) = world.get::<Transform>(entity).copied() else {
        return;
    };
    let parent = world.get::<ChildOf>(entity).map(ChildOf::parent);
    let (local_delta, parent_rotation) = match parent {
        Some(parent) => {
            let affine = crate::hierarchy_ops::world_affine(world, parent);
            if affine.matrix3.determinant().abs() <= 1e-12 {
                return;
            }
            let (_, parent_rotation, _) = affine.to_scale_rotation_translation();
            (affine.inverse().transform_vector3(delta), parent_rotation)
        }
        None => (delta, Quat::IDENTITY),
    };
    let mut new = old;
    new.translation = old.translation + local_delta;
    if let Some(rotation) = rotation {
        new.rotation = (parent_rotation.inverse() * rotation).normalize();
    }
    if new == old || !new.translation.is_finite() || !new.rotation.is_finite() {
        return;
    }
    world.entity_mut(entity).insert(new);
    world
        .get_resource_or_insert_with(UndoStack::new)
        .push(Box::new(SetTransform {
            entity: entity.to_bits(),
            old,
            new,
        }));
}

/// One follow step of `pane`'s session on `camera` (the pane's camera after this frame's input).
/// Pilot: the camera's motion since the last step moves the entity (looking turns in place); look
/// through: the camera takes the scene camera's pose. A session whose entity is gone ends. Answers
/// whether a session runs in the pane after the step.
pub fn follow_pane(world: &mut World, pane: PaneKey, camera: &mut EditorCamera) -> bool {
    let Some(mut state) = session(world, pane).cloned() else {
        return false;
    };
    let Some((eye, rotation)) = entity_pose(world, state.entity) else {
        drop_session(world, pane);
        return false;
    };
    match state.mode {
        PilotMode::LookThrough => {
            let mut next = camera_at(camera, eye, rotation);
            next.fov_deg = camera_fov_deg(world, state.entity).unwrap_or(next.fov_deg);
            *camera = next;
        }
        PilotMode::Pilot => {
            if *camera == state.camera {
                return true;
            }
            let from = &state.camera;
            // Fly and pan move the target with the eye; a dolly shortens the distance; an orbit
            // turns around the target. Piloting keeps the distance, moves the eye by the first two
            // and turns in place for the third.
            let moved = camera.target - from.target;
            let dolly = from.distance - camera.distance;
            let mut next = camera.clone();
            next.distance = from.distance;
            let dir = orbit_dir(next.yaw, next.pitch);
            let from_eye = from.eye();
            let eye_next = from_eye + moved - dir * dolly;
            next.target = eye_next - dir * next.distance;
            let turned = (next.yaw != from.yaw || next.pitch != from.pitch)
                .then(|| (camera_rotation(&next) * state.offset).normalize());
            move_entity(world, state.entity, eye_next - from_eye, turned);
            *camera = next;
        }
    }
    state.camera = camera.clone();
    world
        .get_resource_or_insert_with(ViewportPilots::default)
        .sessions
        .insert(pane, state);
    true
}

/// [`follow_pane`] once per egui frame `frame` for a pilot session (the pane's path): egui's second
/// pass of a frame repeats the held fly keys and would move the entity twice in one painted frame,
/// so a repeat of the frame leaves it; the next frame's step carries the camera's motion since the
/// last step. Look through follows on every pass (it only sets the camera). Answers whether a
/// session runs.
pub fn follow_pane_in_frame(world: &mut World, pane: PaneKey, camera: &mut EditorCamera, frame: u64) -> bool {
    let Some(state) = session(world, pane) else {
        return false;
    };
    if state.mode == PilotMode::Pilot && state.followed_frame == Some(frame) {
        return true;
    }
    let running = follow_pane(world, pane, camera);
    if let Some(mut pilots) = world.get_resource_mut::<ViewportPilots>()
        && let Some(state) = pilots.sessions.get_mut(&pane)
    {
        state.followed_frame = Some(frame);
    }
    running
}

/// [`follow_pane`] on the camera the world holds for `pane` (the agent path, with no pane
/// drawing); a pane that is no longer perspective drops its session.
pub fn follow_pane_view(world: &mut World, pane: PaneKey) -> bool {
    let Some((kind, mut camera)) = pane_view(world, pane) else {
        return false;
    };
    if kind != ViewKind::Perspective {
        drop_session(world, pane);
        return false;
    }
    let running = follow_pane(world, pane, &mut camera);
    if running {
        write_pane(world, pane, camera);
    }
    running
}

/// [`follow_pane`] on the main viewport's first pane.
pub fn follow(world: &mut World, camera: &mut EditorCamera) -> bool {
    follow_pane(world, PaneKey::MAIN, camera)
}

/// [`follow_pane_in_frame`] on the main viewport's first pane.
pub fn follow_in_frame(world: &mut World, camera: &mut EditorCamera, frame: u64) -> bool {
    follow_pane_in_frame(world, PaneKey::MAIN, camera, frame)
}

/// [`follow_pane_view`] on the main viewport's first pane.
pub fn follow_world(world: &mut World) -> bool {
    follow_pane_view(world, PaneKey::MAIN)
}

/// Every scene camera of the world (entities with `regia_render::Camera` and a `Transform`),
/// sorted by name, filtered by a case-insensitive `query` on the name.
#[must_use]
pub fn scene_cameras(world: &mut World, query: &str) -> Vec<(Entity, String)> {
    let needle = query.trim().to_lowercase();
    let mut cameras: Vec<(Entity, String)> = world
        .query_filtered::<Entity, (With<regia_render::Camera>, With<Transform>)>()
        .iter(world)
        .collect::<Vec<_>>()
        .into_iter()
        .map(|entity| (entity, crate::outliner::display_name(world, entity)))
        .filter(|(_, name)| needle.is_empty() || name.to_lowercase().contains(&needle))
        .collect();
    cameras.sort_by(|a, b| a.1.cmp(&b.1).then(a.0.to_bits().cmp(&b.0.to_bits())));
    cameras
}

/// The pane running a pilot session, if any (one runs at a time).
fn pilot_pane(world: &World) -> Option<PaneKey> {
    world
        .get_resource::<ViewportPilots>()?
        .iter()
        .find(|(_, s)| s.mode == PilotMode::Pilot)
        .map(|(pane, _)| pane)
}

/// Runs a palette command of this module (`view.pilot`, `view.eject`, `view.look_through_next`,
/// `view.editor_camera`) on the [`target_pane`]; answers the status line. `view.pilot` ejects a
/// running pilot wherever it runs, so the hotkey toggles.
pub fn run_command(world: &mut World, id: &str) -> String {
    let pane = target_pane(world);
    match id {
        "view.pilot" => {
            if let Some(piloted) = pilot_pane(world) {
                return eject_message(world, piloted);
            }
            match pilot_selection_in(world, pane) {
                Ok(entity) => format!("Piloting {}", crate::outliner::display_name(world, entity)),
                Err(err) => format!("Pilot: {}", err.message()),
            }
        }
        "view.eject" => {
            let ejected = if session(world, pane).is_some() {
                Some(pane)
            } else {
                pilot_pane(world)
            };
            match ejected {
                Some(ejected) => eject_message(world, ejected),
                None => "Nothing to eject".to_owned(),
            }
        }
        "view.look_through_next" => {
            let cameras = scene_cameras(world, "");
            if cameras.is_empty() {
                return "The level has no cameras".to_owned();
            }
            let at = session(world, pane)
                .filter(|p| p.mode == PilotMode::LookThrough)
                .and_then(|p| cameras.iter().position(|(e, _)| *e == p.entity));
            let (entity, name) = cameras[at.map_or(0, |i| (i + 1) % cameras.len())].clone();
            match start_in(world, pane, entity, PilotMode::LookThrough) {
                Ok(()) => format!("Looking through {name}"),
                Err(err) => format!("Look through: {}", err.message()),
            }
        }
        "view.editor_camera" => {
            if session(world, pane).is_some() {
                eject_message(world, pane)
            } else {
                "Already on the editor camera".to_owned()
            }
        }
        _ => String::new(),
    }
}

fn eject_message(world: &mut World, pane: PaneKey) -> String {
    match eject_in(world, pane) {
        Some(state) => {
            let name = crate::outliner::display_name(world, state.entity);
            match state.mode {
                PilotMode::Pilot => format!("Ejected from {name}"),
                PilotMode::LookThrough => "Back to the editor camera".to_owned(),
            }
        }
        None => "Nothing to eject".to_owned(),
    }
}

/// The pane hook of every pane, before the pane stores its camera: a camera written outside the
/// draw replaces the pane's copy; then, in a perspective pane, the follow step, the pilot banner
/// with Eject and the composition guides. A pane that is not perspective drops its session.
pub fn pane_hook(
    ui: &mut egui::Ui,
    world: &mut World,
    rect: egui::Rect,
    pane: PaneKey,
    perspective: bool,
    camera: &mut EditorCamera,
) {
    let pending = world
        .get_resource_mut::<ViewportPilots>()
        .and_then(|mut pilots| pilots.pending.remove(&pane));
    if let Some(written) = pending {
        *camera = written;
    }
    if !perspective {
        drop_session(world, pane);
        return;
    }
    follow_pane_in_frame(world, pane, camera, ui.ctx().cumulative_frame_nr());
    crate::overlays::paint_guides(ui, rect, world);
    banner(ui, world, rect, pane, camera);
}

/// "Piloting `<name>`" or "Looking through `<name>`" and its Eject button, at the pane's top left.
fn banner(ui: &mut egui::Ui, world: &mut World, rect: egui::Rect, pane: PaneKey, camera: &mut EditorCamera) {
    let Some(state) = session(world, pane).cloned() else {
        return;
    };
    let name = crate::outliner::display_name(world, state.entity);
    let text = match state.mode {
        PilotMode::Pilot => format!("Piloting {name}"),
        PilotMode::LookThrough => format!("Looking through {name}"),
    };
    let spacing = ui.spacing().item_spacing.x;
    let area = egui::Rect::from_min_size(
        rect.left_top() + egui::vec2(spacing, spacing),
        egui::vec2(
            (rect.width() - 2.0 * spacing).max(1.0),
            ui.spacing().interact_size.y * 1.5,
        ),
    );
    let mut ejected = false;
    ui.scope_builder(egui::UiBuilder::new().max_rect(area), |ui| {
        egui::Frame::popup(ui.style()).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(text).strong());
                let action = match state.mode {
                    PilotMode::Pilot => &crate::agent_parity::VIEW_EJECT,
                    PilotMode::LookThrough => &crate::agent_parity::VIEW_EDITOR_CAMERA,
                };
                if crate::agent_parity::action_button(ui, action).clicked() {
                    ejected = true;
                }
            });
        });
    });
    if ejected && let Some(state) = eject_in(world, pane) {
        // The pane's own copy is this frame's camera; the world's copy is older.
        if let Some(mut pilots) = world.get_resource_mut::<ViewportPilots>() {
            pilots.pending.remove(&pane);
        }
        match state.mode {
            PilotMode::Pilot => camera.fov_deg = state.saved.fov_deg,
            PilotMode::LookThrough => *camera = state.saved,
        }
    }
}

/// The egui temp-data key of the camera menu's search text.
fn search_id() -> egui::Id {
    egui::Id::new("regia_editor::viewport-camera-search")
}

/// The viewport toolbar's **Camera** menu for `pane` (the toolbar's active pane): scene cameras
/// with a search field (look through, pilot), Editor camera, pilot the selection, eject, the
/// preview size and the composition guides. Pilot and look-through are disabled, with a note,
/// while the pane is not `perspective`. Every item is a focusable button (Tab reaches it; Enter
/// runs it).
pub fn camera_menu(ui: &mut egui::Ui, world: &mut World, pane: PaneKey, perspective: bool) {
    use crate::agent_parity as parity;
    let session = session(world, pane).cloned();
    let title = match &session {
        Some(state) => tr!(
            "ed-viewport-pilot-camera-named",
            "Camera: { $name }",
            name = crate::outliner::display_name(world, state.entity)
        ),
        None => tr!("ed-viewport-pilot-camera-editor", "Camera: Editor"),
    };
    ui.menu_button(title, |ui| {
        if !perspective {
            ui.label(tr!(
                "ed-viewport-pilot-perspective-only",
                "Pilot and look through work in a perspective pane"
            ));
        }
        ui.add_enabled_ui(perspective, |ui| {
            let mut query = ui
                .ctx()
                .data(|data| data.get_temp::<String>(search_id()))
                .unwrap_or_default();
            let search = ui.add(crate::controls::floor_singleline(ui, &mut query).hint_text(tr!("ed-viewport-pilot-search-cameras", "Search cameras")));
            let search = crate::a11y_audit::spoken_only(search, egui::WidgetType::TextEdit, &tr!("ed-viewport-pilot-search-cameras", "Search cameras"));
            if search.changed() {
                ui.ctx().data_mut(|data| data.insert_temp(search_id(), query.clone()));
            }
            let editor_label = if session.is_none() {
                "Editor camera (current)".to_owned()
            } else {
                parity::VIEW_EDITOR_CAMERA.label.to_owned()
            };
            if parity::action_button_text(ui, &parity::VIEW_EDITOR_CAMERA, editor_label).clicked() {
                eject_in(world, pane);
                ui.close();
            }
            let cameras = scene_cameras(world, &query);
            if cameras.is_empty() {
                ui.label(tr!("ed-viewport-pilot-no-scene-cameras-match", "No scene cameras match"));
            }
            for (entity, name) in cameras {
                ui.horizontal(|ui| {
                    let viewing = session
                        .as_ref()
                        .is_some_and(|s| s.entity == entity && s.mode == PilotMode::LookThrough);
                    let label = if viewing { format!("{name} (viewing)") } else { name.clone() };
                    if parity::action_button_text(ui, &parity::VIEW_LOOK_THROUGH, label).clicked() {
                        if let Err(err) = start_in(world, pane, entity, PilotMode::LookThrough) {
                            tracing::warn!(target: "regia_editor", code = err.code(), "look through: {}", err.message());
                        }
                        ui.close();
                    }
                    if parity::action_button_text(ui, &parity::VIEW_PILOT_CAMERA, tr!("ed-viewport-pilot-pilot", "Pilot { $name }", name = name)).clicked() {
                        if let Err(err) = start_in(world, pane, entity, PilotMode::Pilot) {
                            tracing::warn!(target: "regia_editor", code = err.code(), "pilot: {}", err.message());
                        }
                        ui.close();
                    }
                });
            }
            ui.separator();
            let has_selection = world
                .get_resource::<crate::selection::Selection>()
                .is_some_and(|s| s.primary().is_some());
            if parity::action_enabled(ui, has_selection, &parity::VIEW_PILOT, Some("Pilot selection (Ctrl+Shift+L)".to_owned()))
                .clicked()
            {
                if let Err(err) = pilot_selection_in(world, pane) {
                    tracing::warn!(target: "regia_editor", code = err.code(), "pilot: {}", err.message());
                }
                ui.close();
            }
            if session.as_ref().is_some_and(|s| s.mode == PilotMode::Pilot)
                && parity::action_button(ui, &parity::VIEW_EJECT).clicked()
            {
                eject_in(world, pane);
                ui.close();
            }
        });
        ui.separator();
        crate::camera_preview::size_menu(ui, world);
        ui.separator();
        crate::overlays::guides_menu(ui, world);
    });
}

// ---------------------------------------------------------------------------
// Agent protocol
// ---------------------------------------------------------------------------

fn entity_param(world: &World, params: &Value) -> Result<Option<Option<Entity>>, RpcError> {
    match params.get("entity") {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(value) => {
            let bits = value
                .as_u64()
                .ok_or_else(|| RpcError::invalid_params("`entity` is an entity id or null"))?;
            let entity = Entity::try_from_bits(bits).ok_or_else(|| PilotError::NotFound.rpc())?;
            if world.get_entity(entity).is_err() {
                return Err(PilotError::NotFound.rpc());
            }
            Ok(Some(Some(entity)))
        }
    }
}

/// The `instance` and `pane` params (default: the main viewport's first pane). A value of the
/// wrong type is `invalid_params`; an unregistered instance or a pane index past 3 is
/// `pilot_no_pane`, so a read or an eject never reports a pane that is not there.
fn pane_param(world: &World, params: &Value) -> Result<PaneKey, RpcError> {
    let instance = match params.get("instance") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_u64()
                .ok_or_else(|| RpcError::invalid_params("`instance` is a viewport instance id or null"))?,
        ),
    };
    let pane = match params.get("pane") {
        None | Some(Value::Null) => 0,
        Some(value) => {
            let index = value
                .as_u64()
                .ok_or_else(|| RpcError::invalid_params("`pane` is a pane index from 0 to 3"))?;
            usize::try_from(index).unwrap_or(usize::MAX)
        }
    };
    let pane = PaneKey { instance, pane };
    if pane_view(world, pane).is_none() {
        return Err(PilotError::NoPane.rpc());
    }
    Ok(pane)
}

fn session_json(world: &World, pane: PaneKey) -> Value {
    let camera = pane_view(world, pane)
        .map(|(_, camera)| camera)
        .unwrap_or_default();
    let eye = camera.eye();
    match session(world, pane) {
        Some(state) => json!({
            "mode": state.mode.name(),
            "entity": state.entity.to_bits(),
            "name": crate::outliner::display_name(world, state.entity),
            "eye": [eye.x, eye.y, eye.z],
            "fov_deg": camera.fov_deg,
            "pane": pane.to_json(),
        }),
        None => json!({
            "mode": Value::Null,
            "entity": Value::Null,
            "eye": [eye.x, eye.y, eye.z],
            "fov_deg": camera.fov_deg,
            "pane": pane.to_json(),
        }),
    }
}

/// `editor.pilot`.
fn pilot_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let pane = pane_param(world, params)?;
    match entity_param(world, params)? {
        Some(Some(entity)) => {
            start_in(world, pane, entity, PilotMode::Pilot).map_err(PilotError::rpc)?;
        }
        Some(None) => {
            eject_in(world, pane);
        }
        None => {}
    }
    if let Some(fly) = params.get("fly") {
        if session(world, pane).is_none_or(|p| p.mode != PilotMode::Pilot) {
            return Err(PilotError::NotActive.rpc());
        }
        let axis = |name: &str| fly.get(name).and_then(Value::as_f64).unwrap_or(0.0) as f32;
        let seconds = fly.get("seconds").and_then(Value::as_f64).unwrap_or(1.0 / 60.0) as f32;
        if !(seconds.is_finite() && (0.0..=10.0).contains(&seconds)) {
            return Err(RpcError::invalid_params("`fly.seconds` is 0 to 10"));
        }
        let steps = fly.get("steps").and_then(Value::as_u64).unwrap_or(1).min(600);
        for _ in 0..steps {
            let Some((_, mut camera)) = pane_view(world, pane) else {
                break;
            };
            camera.fly(
                seconds,
                axis("forward").clamp(-1.0, 1.0),
                axis("right").clamp(-1.0, 1.0),
                axis("up").clamp(-1.0, 1.0),
            );
            let running = follow_pane(world, pane, &mut camera);
            write_pane(world, pane, camera);
            if !running {
                break;
            }
        }
    }
    Ok(session_json(world, pane))
}

/// `editor.cameras`.
fn cameras_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let query = params.get("query").and_then(Value::as_str).unwrap_or("");
    let running: Vec<(PaneKey, Entity, PilotMode)> = world
        .get_resource::<ViewportPilots>()
        .map(|pilots| pilots.iter().map(|(pane, s)| (pane, s.entity, s.mode)).collect())
        .unwrap_or_default();
    let rows: Vec<Value> = scene_cameras(world, query)
        .into_iter()
        .map(|(entity, name)| {
            json!({
                "entity": entity.to_bits(),
                "name": name,
                "fov_deg": camera_fov_deg(world, entity),
                "viewing": running
                    .iter()
                    .find(|(_, e, _)| *e == entity)
                    .map(|(_, _, mode)| mode.name()),
            })
        })
        .collect();
    let sessions: Vec<Value> = running
        .iter()
        .map(|(pane, _, _)| session_json(world, *pane))
        .collect();
    Ok(json!({
        "cameras": rows,
        "session": session_json(world, PaneKey::MAIN),
        "sessions": sessions,
    }))
}

/// `editor.look_through`.
fn look_through_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let pane = pane_param(world, params)?;
    match entity_param(world, params)? {
        Some(Some(entity)) => {
            start_in(world, pane, entity, PilotMode::LookThrough).map_err(PilotError::rpc)?;
        }
        Some(None) => {
            eject_in(world, pane);
        }
        None => {
            return Err(RpcError::invalid_params(
                "`entity` (a camera id, or null for the editor camera) is required",
            ));
        }
    }
    follow_pane_view(world, pane);
    Ok(session_json(world, pane))
}

/// The `instance` param of the pane-targeted methods.
const INSTANCE_PARAM: ParamSchema = ParamSchema {
    name: "instance",
    kind: "number",
    required: false,
    description: "Viewport instance id (editor.viewport_instances); omitted or null is the main viewport.",
};

/// The `pane` param of the pane-targeted methods.
const PANE_PARAM: ParamSchema = ParamSchema {
    name: "pane",
    kind: "number",
    required: false,
    description: "Pane index 0 to 3 of that viewport (default 0); the pane must be a perspective view.",
};

/// The agent methods of pilot and look-through (`book/agents/viewport-tools.md`).
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.pilot",
                tool: "pilot",
                description: "Pilot an entity from a viewport pane (ADR-7768, ADR-14929; default the main viewport's first pane): the pane's camera locks to it and camera moves move it (one undo step per session; one pilot at a time). entity null ejects that pane. fly runs fixed fly steps through the pilot.",
                params: &[
                    ParamSchema {
                        name: "entity",
                        kind: "number",
                        required: false,
                        description: "Entity to pilot (a camera, light or any entity with a Transform); null ejects.",
                    },
                    ParamSchema {
                        name: "fly",
                        kind: "object",
                        required: false,
                        description: "{ forward, right, up (each -1..1), seconds (default 1/60), steps (default 1, at most 600) }: fly steps applied through the running pilot.",
                    },
                    INSTANCE_PARAM,
                    PANE_PARAM,
                ],
                result: "{ mode: pilot|look_through|null, entity, name, eye, fov_deg, pane: { instance, pane } }",
                mutating: true,
                permission: Permission::EditScene,
            },
            pilot_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.cameras",
                tool: "cameras",
                description: "Every scene camera of the level (the viewport's Camera menu), sorted by name, the main viewport's first-pane session and every pane's running pilot or look-through session.",
                params: &[ParamSchema {
                    name: "query",
                    kind: "string",
                    required: false,
                    description: "Case-insensitive name filter (the menu's search field).",
                }],
                result: "{ cameras: [{ entity, name, fov_deg, viewing }], session, sessions: [{ mode, entity, name, eye, fov_deg, pane }] }",
                mutating: false,
                permission: Permission::Read,
            },
            cameras_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.look_through",
                tool: "look_through",
                description: "Look through a scene camera in a viewport pane without editing it (ADR-7768, ADR-14929; default the main viewport's first pane); entity null returns that pane to its editor camera.",
                params: &[
                    ParamSchema {
                        name: "entity",
                        kind: "number",
                        required: true,
                        description: "A camera id from editor.cameras, or null.",
                    },
                    INSTANCE_PARAM,
                    PANE_PARAM,
                ],
                result: "{ mode, entity, name, eye, fov_deg, pane: { instance, pane } }",
                mutating: false,
                permission: Permission::Read,
            },
            look_through_method as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn world_with_light() -> (World, Entity) {
        let mut world = World::new();
        world.insert_resource(EditorCamera::default());
        world.insert_resource(UndoStack::new());
        let light = world
            .spawn((
                Transform {
                    translation: Vec3::new(2.0, 3.0, -4.0),
                    rotation: Quat::from_rotation_y(0.7) * Quat::from_rotation_x(-0.3),
                    scale: Vec3::splat(1.5),
                },
                regia_render::PointLight::default(),
            ))
            .id();
        (world, light)
    }

    #[test]
    fn pilot_starts_at_the_entity_eye_and_facing() {
        let (mut world, light) = world_with_light();
        start(&mut world, light, PilotMode::Pilot).expect("pilot");
        let camera = world.resource::<EditorCamera>().clone();
        let (eye, rotation) = entity_pose(&world, light).expect("pose");
        assert!(
            (camera.eye() - eye).length() < 1e-4,
            "{:?} vs {eye:?}",
            camera.eye()
        );
        let forward = rotation * Vec3::NEG_Z;
        assert!((camera.forward() - forward).length() < 1e-4);
    }

    /// Pilot a light, fly 10 fixed steps, eject: the light moved by exactly
    /// the camera's motion and one undo restores it.
    #[test]
    fn piloting_a_light_moves_it_by_the_camera_motion_and_one_undo_restores_it() {
        let (mut world, light) = world_with_light();
        let before = *world.get::<Transform>(light).expect("transform");
        let depth = world.resource::<UndoStack>().undo_depth();
        start(&mut world, light, PilotMode::Pilot).expect("pilot");
        let eye_start = world.resource::<EditorCamera>().eye();
        for step in 0..10 {
            let mut camera = world.resource::<EditorCamera>().clone();
            camera.fly(1.0 / 60.0, 1.0, if step % 2 == 0 { 0.5 } else { -0.25 }, 0.3);
            world.insert_resource(camera);
            assert!(follow_world(&mut world));
        }
        let eye_end = world.resource::<EditorCamera>().eye();
        eject(&mut world).expect("eject");
        let after = *world.get::<Transform>(light).expect("transform");
        let camera_motion = eye_end - eye_start;
        assert!(camera_motion.length() > 0.5, "the camera flew: {camera_motion:?}");
        let light_motion = after.translation - before.translation;
        assert!(
            (light_motion - camera_motion).length() < 1e-4,
            "light {light_motion:?} vs camera {camera_motion:?}"
        );
        assert_eq!(after.rotation, before.rotation, "flying does not turn it");
        assert_eq!(after.scale, before.scale);
        assert_eq!(
            world.resource::<UndoStack>().undo_depth(),
            depth + 1,
            "one undo step"
        );
        assert!(crate::command::undo_world(&mut world));
        assert_eq!(*world.get::<Transform>(light).expect("transform"), before);
    }

    #[test]
    fn looking_around_while_piloting_turns_in_place() {
        let (mut world, light) = world_with_light();
        start(&mut world, light, PilotMode::Pilot).expect("pilot");
        let before = *world.get::<Transform>(light).expect("transform");
        let mut camera = world.resource::<EditorCamera>().clone();
        camera.orbit(40.0, 10.0);
        world.insert_resource(camera);
        follow_world(&mut world);
        let after = *world.get::<Transform>(light).expect("transform");
        assert!(
            (after.translation - before.translation).length() < 1e-4,
            "stays put"
        );
        assert!(after.rotation.angle_between(before.rotation) > 0.1, "turns");
        let camera = world.resource::<EditorCamera>().clone();
        let (_, rotation) = entity_pose(&world, light).expect("pose");
        assert!(
            (camera.forward() - rotation * Vec3::NEG_Z).length() < 1e-3,
            "still looks along it"
        );
    }

    #[test]
    fn look_through_follows_a_camera_without_editing_and_editor_camera_returns() {
        let mut world = World::new();
        let editor = EditorCamera::default();
        world.insert_resource(editor.clone());
        world.insert_resource(UndoStack::new());
        let cam = world
            .spawn((
                Transform::from_translation(Vec3::new(0.0, 2.0, 10.0)),
                regia_render::Camera {
                    fov_y: 30f32.to_radians(),
                    ..Default::default()
                },
            ))
            .id();
        assert_eq!(start(&mut world, cam, PilotMode::LookThrough), Ok(()));
        let mut camera = world.resource::<EditorCamera>().clone();
        assert!(
            (camera.fov_deg - 30.0).abs() < 1e-3,
            "exact framing: {}",
            camera.fov_deg
        );
        camera.fly(1.0, 1.0, 0.0, 0.0);
        follow(&mut world, &mut camera);
        assert!(
            (camera.eye() - Vec3::new(0.0, 2.0, 10.0)).length() < 1e-4,
            "navigation is ignored"
        );
        assert_eq!(world.resource::<UndoStack>().undo_depth(), 0, "nothing edited");
        eject(&mut world);
        assert_eq!(*world.resource::<EditorCamera>(), editor);
        let point = world.spawn(Transform::default()).id();
        assert_eq!(
            start(&mut world, point, PilotMode::LookThrough),
            Err(PilotError::NotACamera)
        );
    }

    #[test]
    fn a_piloted_child_moves_by_the_world_motion() {
        let (mut world, _) = world_with_light();
        let parent = world
            .spawn(Transform {
                translation: Vec3::new(1.0, 0.0, 0.0),
                rotation: Quat::from_rotation_y(1.0),
                scale: Vec3::splat(2.0),
            })
            .id();
        let child = world
            .spawn((Transform::from_translation(Vec3::Y), ChildOf(parent)))
            .id();
        let (start_eye, _) = entity_pose(&world, child).expect("pose");
        start(&mut world, child, PilotMode::Pilot).expect("pilot");
        let mut camera = world.resource::<EditorCamera>().clone();
        camera.target += Vec3::new(0.0, 0.0, 3.0);
        world.insert_resource(camera);
        follow_world(&mut world);
        let (end_eye, _) = entity_pose(&world, child).expect("pose");
        assert!(
            (end_eye - start_eye - Vec3::new(0.0, 0.0, 3.0)).length() < 1e-4,
            "{end_eye:?}"
        );
    }

    #[test]
    fn guides_lay_out_the_letterbox_thirds_cross_and_safe_boxes() {
        use crate::overlays::{ViewportGuides, guide_lines, letterbox_rect, safe_rects};
        let pane = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1600.0, 900.0));
        let wide = letterbox_rect(pane, Some(2.39));
        assert!((wide.width() - 1600.0).abs() < 1e-3);
        assert!(
            (wide.height() - 1600.0 / 2.39).abs() < 1e-2,
            "bars top and bottom"
        );
        assert_eq!(wide.center(), pane.center());
        let tall = letterbox_rect(pane, Some(9.0 / 16.0));
        assert!((tall.height() - 900.0).abs() < 1e-3);
        assert!(
            (tall.width() - 900.0 * 9.0 / 16.0).abs() < 1e-2,
            "bars left and right"
        );
        assert_eq!(letterbox_rect(pane, None), pane);
        let guides = ViewportGuides {
            thirds: true,
            center: true,
            safe_areas: true,
            letterbox: None,
        };
        let lines = guide_lines(pane, &guides);
        assert_eq!(lines.len(), 6, "four thirds lines and a two-arm cross");
        assert!((lines[0][0].x - 1600.0 / 3.0).abs() < 1e-3);
        assert!((lines[1][0].y - 300.0).abs() < 1e-3);
        let safe = safe_rects(pane, &guides);
        assert!((safe[0].width() - 1600.0 * crate::overlays::SAFE_ACTION).abs() < 1e-2);
        assert!((safe[1].height() - 900.0 * crate::overlays::SAFE_TITLE).abs() < 1e-2);
        assert!(guide_lines(pane, &ViewportGuides::default()).is_empty());
        assert!(!ViewportGuides::default().any());
    }

    #[test]
    fn the_piloted_selection_has_no_gizmo_while_piloted() {
        let (mut world, light) = world_with_light();
        let mut selection = crate::selection::Selection::default();
        selection.select(light, crate::selection::SelectMode::Replace);
        world.insert_resource(selection);
        assert!(!hides_gizmo(&world));
        assert_eq!(pilot_selection(&mut world), Ok(light));
        assert!(hides_gizmo(&world));
        eject(&mut world);
        assert!(!hides_gizmo(&world));
    }

    /// Two panes run their own sessions; ejecting one leaves the other, and a pane switched to
    /// an orthographic view refuses a session.
    #[test]
    fn panes_run_their_own_sessions() {
        let (mut world, light) = world_with_light();
        let cam = world
            .spawn((
                Transform::from_translation(Vec3::new(0.0, 2.0, 10.0)),
                regia_render::Camera::default(),
            ))
            .id();
        let mut layout = ViewportLayout::default();
        layout.panes[1].kind = ViewKind::Perspective;
        let side_before = layout.panes[1].camera.clone();
        world.insert_resource(layout);
        let side = PaneKey {
            instance: None,
            pane: 1,
        };
        assert_eq!(start_in(&mut world, side, cam, PilotMode::LookThrough), Ok(()));
        assert_eq!(start(&mut world, light, PilotMode::Pilot), Ok(()));
        assert_eq!(session(&world, side).map(|s| s.entity), Some(cam));
        assert_eq!(current(&world).map(|s| s.entity), Some(light));
        assert_eq!(
            start_in(
                &mut world,
                PaneKey {
                    instance: None,
                    pane: 2
                },
                cam,
                PilotMode::LookThrough
            ),
            Err(PilotError::NotPerspective)
        );
        assert_eq!(
            start_in(
                &mut world,
                PaneKey {
                    instance: Some(3),
                    pane: 0
                },
                cam,
                PilotMode::LookThrough
            ),
            Err(PilotError::NoPane)
        );
        assert!(eject_in(&mut world, side).is_some());
        assert_eq!(world.resource::<ViewportLayout>().panes[1].camera, side_before);
        assert!(current(&world).is_some(), "the pilot keeps running");
        // A second pilot in another pane ends the first.
        assert_eq!(start_in(&mut world, side, light, PilotMode::Pilot), Ok(()));
        assert!(current(&world).is_none());
        assert_eq!(pilot_pane(&world), Some(side));
    }

    /// A zero scale leaves no rotation in the world matrix; the pose keeps the entity's own.
    #[test]
    fn the_pose_of_a_zero_scale_entity_is_finite() {
        let turn = Quat::from_rotation_y(0.5);
        for scale in [Vec3::ZERO, Vec3::new(1.0, 0.0, 1.0)] {
            let mut world = World::new();
            let flat = Transform {
                translation: Vec3::ONE,
                rotation: turn,
                scale,
            };
            let entity = world.spawn(flat).id();
            let (eye, rotation) = entity_pose(&world, entity).expect("pose");
            assert_eq!(eye, Vec3::ONE);
            assert!(rotation.angle_between(turn) < 1e-3, "{scale}: {rotation}");
        }
    }
}
