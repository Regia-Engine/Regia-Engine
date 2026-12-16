// SPDX-License-Identifier: MPL-2.0
//! Per-pane camera modes (ADR-14911): follow the selection, lock the view rotation, and step the
//! field of view from the keyboard.
//!
//! - **Follow selection.** Framing the selection twice in a row in a pane (no camera input
//!   between the two) turns follow on: each frame the pane's orbit target moves by however far
//!   the selection's bounds center moved, so the selection stays where framing put it, in the
//!   edit world and in a play world alike. Any navigation input in the pane (drag, wheel,
//!   trackpad, SpaceMouse, fly keys, a view preset or bookmark recall) ends it.
//! - **Rotation lock.** Orbit and look gestures do nothing in the pane; pan, dolly, zoom and
//!   framing still work.
//! - **Field of view keys.** `view.fov_narrow`, `view.fov_widen` and `view.fov_reset` step the
//!   active perspective pane's field of view by [`FOV_STEP_DEG`] inside [`FOV_RANGE`].
//!
//! All three are view state: kept for the session in [`PaneNavMode`] (a field of the pane's
//! [`crate::views::PaneDisplay`]), never saved with the view state file and never on the undo
//! stack. The pane's badge strip shows "Following" and "Rotation locked" while they are on and the
//! field of view while it differs from the default (`crate::viewport_badges`).

use regia_agent::protocol::RpcError;
use regia_core::math::Vec3;
use regia_ecs::prelude::{Entity, World};
use serde_json::{Value, json};

use crate::camera_nav::NavGesture;
use crate::viewport::EditorCamera;
use crate::views::ViewportLayout;

/// One field-of-view key step, in degrees.
pub const FOV_STEP_DEG: f32 = 5.0;

/// The field of view the keys and the agent accept, in degrees (the camera toolbar's range).
pub const FOV_RANGE: std::ops::RangeInclusive<f32> = 20.0..=120.0;

/// How many framings in a row turn follow on.
pub const FRAMINGS_TO_FOLLOW: u8 = 2;

/// The palette commands of this module (`command_palette::COMMANDS` lists them; a keymap binding
/// runs them like any command). They act on the main viewport's active pane.
pub const COMMAND_IDS: &[&str] = &[
    "view.toggle_follow_selection",
    "view.toggle_rotation_lock",
    "view.fov_narrow",
    "view.fov_widen",
    "view.fov_reset",
];

/// The session-only camera modes of one viewport pane.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct PaneNavMode {
    /// The pane's camera tracks the selection as it moves.
    pub follow_selection: bool,
    /// Orbit and look are off in the pane.
    pub rotation_locked: bool,
    /// Framings of the selection since the pane's last navigation input.
    pub framings: u8,
    /// The selection's bounds center the follow last moved the camera to; `None` until the next
    /// frame measures it.
    pub follow_anchor: Option<Vec3>,
}

/// The default field of view of a perspective pane, in degrees.
#[must_use]
pub fn default_fov() -> f32 {
    EditorCamera::default().fov_deg
}

/// The center of the selection's bounds in `world`, `None` with nothing measurable selected.
#[must_use]
pub fn selection_center(world: &World, entities: &[Entity]) -> Option<Vec3> {
    crate::overlays::selection_aabb(world, entities).map(|(min, max)| (min + max) * 0.5)
}

/// Records one framing of the selection in pane `pane`. The second framing in a row turns follow
/// on, anchored at the selection's current center. Returns true when this call turned it on.
pub fn note_framing(world: &World, layout: &mut ViewportLayout, pane: usize, entities: &[Entity]) -> bool {
    let center = selection_center(world, entities);
    let mode = &mut layout.display_mut(pane).nav;
    mode.framings = mode.framings.saturating_add(1);
    if mode.follow_selection || mode.framings < FRAMINGS_TO_FOLLOW || center.is_none() {
        return false;
    }
    mode.follow_selection = true;
    mode.follow_anchor = center;
    true
}

/// Records navigation input in pane `pane`: the framing count starts over and follow ends.
/// Returns true when follow was on.
pub fn note_nav_input(layout: &mut ViewportLayout, pane: usize) -> bool {
    let mode = &mut layout.display_mut(pane).nav;
    let was = mode.follow_selection;
    mode.framings = 0;
    mode.follow_selection = false;
    mode.follow_anchor = None;
    was
}

/// Turns follow in pane `pane` on or off. On, the next [`step_follow`] anchors at the selection's
/// center.
pub fn set_follow(layout: &mut ViewportLayout, pane: usize, on: bool) {
    let mode = &mut layout.display_mut(pane).nav;
    mode.follow_selection = on;
    mode.follow_anchor = None;
    if !on {
        mode.framings = 0;
    }
}

/// One frame of follow in pane `pane`: moves `camera`'s target by how far the selection's center
/// moved since the anchor, then re-anchors. While `easing` (a framing move still running) the
/// anchor is kept, so the move lands where the ease ends plus everything the selection moved
/// meanwhile. Idempotent within a frame: a second UI pass sees a zero offset. Returns the offset
/// applied.
pub fn step_follow(
    world: &World,
    layout: &mut ViewportLayout,
    pane: usize,
    camera: &mut EditorCamera,
    easing: bool,
) -> Vec3 {
    if !layout.display(pane).nav.follow_selection {
        return Vec3::ZERO;
    }
    let selected: Vec<Entity> = world
        .get_resource::<crate::selection::Selection>()
        .map(|s| s.entities().to_vec())
        .unwrap_or_default();
    let center = selection_center(world, &selected);
    let mode = &mut layout.display_mut(pane).nav;
    let (Some(center), Some(anchor)) = (center, mode.follow_anchor) else {
        // Nothing to follow this frame, or the first frame after follow turned on.
        mode.follow_anchor = center;
        return Vec3::ZERO;
    };
    if easing {
        return Vec3::ZERO;
    }
    let offset = center - anchor;
    camera.target += offset;
    mode.follow_anchor = Some(center);
    offset
}

/// Whether pointer gesture `gesture` may move pane `pane`'s camera: orbit and look are off while
/// the pane's rotation is locked.
#[must_use]
pub fn gesture_allowed(layout: &ViewportLayout, pane: usize, gesture: NavGesture) -> bool {
    !(layout.display(pane).nav.rotation_locked && matches!(gesture, NavGesture::Orbit | NavGesture::Look))
}

/// Puts `before`'s yaw and pitch back on `camera` when pane `pane`'s rotation is locked (the
/// trackpad twist and the SpaceMouse orbit turn the view about its target, so this undoes only
/// their turn). Returns true when it changed the camera.
pub fn hold_rotation(
    layout: &ViewportLayout,
    pane: usize,
    before: &EditorCamera,
    camera: &mut EditorCamera,
) -> bool {
    if !layout.display(pane).nav.rotation_locked || (camera.yaw == before.yaw && camera.pitch == before.pitch)
    {
        return false;
    }
    camera.yaw = before.yaw;
    camera.pitch = before.pitch;
    true
}

/// A field-of-view key step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FovStep {
    /// Narrower by [`FOV_STEP_DEG`] (zooms in).
    Narrow,
    /// Wider by [`FOV_STEP_DEG`].
    Widen,
    /// Back to [`default_fov`].
    Reset,
}

impl FovStep {
    /// The step of a `view.fov_*` command id or an agent `fov` value (`narrow`, `widen`, `reset`).
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name.strip_prefix("view.fov_").unwrap_or(name) {
            "narrow" => Some(Self::Narrow),
            "widen" => Some(Self::Widen),
            "reset" => Some(Self::Reset),
            _ => None,
        }
    }

    /// The field of view after this step from `fov_deg`, clamped to [`FOV_RANGE`].
    #[must_use]
    pub fn apply(self, fov_deg: f32) -> f32 {
        let next = match self {
            Self::Narrow => fov_deg - FOV_STEP_DEG,
            Self::Widen => fov_deg + FOV_STEP_DEG,
            Self::Reset => default_fov(),
        };
        next.clamp(*FOV_RANGE.start(), *FOV_RANGE.end())
    }
}

/// Steps the field of view of the main viewport's pane `pane`. Orthographic panes have none.
///
/// # Errors
///
/// `pane_fov_orthographic` for an orthographic pane.
pub fn step_fov(world: &mut World, pane: usize, step: FovStep) -> Result<f32, RpcError> {
    let mut layout = world.get_resource_or_insert_with(ViewportLayout::default).clone();
    let (kind, mut camera) = layout.pane_camera(world, pane);
    if kind.is_ortho() {
        return Err(ortho_error());
    }
    camera.fov_deg = step.apply(camera.fov_deg);
    let fov = camera.fov_deg;
    layout.set_pane_camera(world, pane, camera);
    world.insert_resource(layout);
    Ok(fov)
}

fn ortho_error() -> RpcError {
    RpcError::new(
        regia_agent::protocol::INVALID_PARAMS,
        "pane_fov_orthographic",
        "an orthographic pane has no field of view",
        "pick a perspective pane",
    )
}

/// Runs one of [`COMMAND_IDS`] on the main viewport's active pane; returns the status line,
/// `None` for another id.
pub fn run_command(world: &mut World, id: &str) -> Option<String> {
    if !COMMAND_IDS.contains(&id) {
        return None;
    }
    let pane = world
        .get_resource_or_insert_with(ViewportLayout::default)
        .active_pane();
    if let Some(step) = FovStep::from_name(id) {
        return Some(match step_fov(world, pane, step) {
            Ok(fov) => format!("Field of view {fov:.0}° in this pane"),
            Err(err) => format!("Field of view: {}", err.message),
        });
    }
    let mut layout = world.get_resource_or_insert_with(ViewportLayout::default);
    let message = if id == "view.toggle_follow_selection" {
        let on = !layout.display(pane).nav.follow_selection;
        set_follow(&mut layout, pane, on);
        format!("Follow selection {} in this pane", if on { "on" } else { "off" })
    } else {
        let mode = &mut layout.display_mut(pane).nav;
        mode.rotation_locked = !mode.rotation_locked;
        format!(
            "View rotation {} in this pane",
            if mode.rotation_locked {
                "locked"
            } else {
                "unlocked"
            }
        )
    };
    Some(message)
}

/// The modes of the main viewport's pane `pane` as JSON.
#[must_use]
pub fn mode_json(world: &World, layout: &ViewportLayout, pane: usize) -> Value {
    let (kind, camera) = layout.pane_camera(world, pane);
    let mode = layout.display(pane).nav;
    json!({
        "pane": pane,
        "follow_selection": mode.follow_selection,
        "rotation_locked": mode.rotation_locked,
        "framings": mode.framings,
        "fov_deg": (!kind.is_ortho()).then_some(camera.fov_deg),
    })
}

/// `editor.pane_camera_mode`.
fn pane_camera_mode(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let mut layout = world.get_resource_or_insert_with(ViewportLayout::default).clone();
    let pane = match params.get("pane") {
        None | Some(Value::Null) => layout.active_pane(),
        Some(value) => value
            .as_u64()
            .filter(|p| *p < 4)
            .ok_or_else(|| RpcError::invalid_params("`pane` must be 0..=3"))? as usize,
    };
    let flag = |name: &str| -> Result<Option<bool>, RpcError> {
        match params.get(name) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::Bool(on)) => Ok(Some(*on)),
            Some(_) => Err(RpcError::invalid_params(format!("`{name}` must be a bool"))),
        }
    };
    let follow = flag("follow_selection")?;
    let locked = flag("rotation_locked")?;
    let framed = flag("frame_selection")?.unwrap_or(false);
    let nav_input = flag("nav_input")?.unwrap_or(false);
    // The field of view: a step name or a number of degrees, checked before anything changes.
    let fov = match params.get("fov") {
        None | Some(Value::Null) => None,
        Some(Value::String(name)) => Some(FovValue::Step(FovStep::from_name(name).ok_or_else(|| {
            RpcError::invalid_params(format!(
                "unknown fov step `{name}` (narrow, widen, reset, or degrees)"
            ))
        })?)),
        Some(value) => Some(FovValue::Degrees(
            value
                .as_f64()
                .map(|v| v as f32)
                .filter(|v| FOV_RANGE.contains(v))
                .ok_or_else(|| {
                    RpcError::invalid_params("`fov` must be narrow, widen, reset or 20..=120 degrees")
                })?,
        )),
    };
    let (kind, mut camera) = layout.pane_camera(world, pane);
    if fov.is_some() && kind.is_ortho() {
        return Err(ortho_error());
    }
    if nav_input {
        note_nav_input(&mut layout, pane);
    }
    if framed {
        let selected: Vec<Entity> = world
            .get_resource::<crate::selection::Selection>()
            .map(|s| s.entities().to_vec())
            .unwrap_or_default();
        crate::viewport::focus_camera(world, &mut camera, &selected);
        note_framing(world, &mut layout, pane, &selected);
    }
    if let Some(on) = follow {
        set_follow(&mut layout, pane, on);
    }
    if let Some(on) = locked {
        layout.display_mut(pane).nav.rotation_locked = on;
    }
    match fov {
        Some(FovValue::Step(step)) => camera.fov_deg = step.apply(camera.fov_deg),
        Some(FovValue::Degrees(deg)) => camera.fov_deg = deg,
        None => {}
    }
    layout.set_pane_camera(world, pane, camera);
    let out = mode_json(world, &layout, pane);
    world.insert_resource(layout);
    Ok(out)
}

/// An agent `fov` value.
enum FovValue {
    Step(FovStep),
    Degrees(f32),
}

/// The methods of this module (`editor.pane_camera_mode`).
#[must_use]
pub fn methods() -> Vec<(regia_agent::schema::MethodSchema, crate::viewport_agent::Handler)> {
    use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
    vec![(
        MethodSchema {
            name: "editor.pane_camera_mode",
            tool: "pane_camera_mode",
            description: "A main viewport pane's camera modes (ADR-14911), view state only (never saved, never on the \
                undo stack): follow_selection keeps the pane's camera tracking the selection as it moves (framing \
                twice in a row turns it on; any navigation input ends it); rotation_locked turns orbit and look off \
                (pan, zoom and framing still work); fov steps the perspective field of view (narrow, widen, reset, \
                or degrees 20..=120). frame_selection frames the selection as the F key does and counts toward \
                follow; nav_input stands in for camera input and ends follow. With no params, reads the modes. \
                Error pane_fov_orthographic.",
            params: &[
                ParamSchema {
                    name: "pane",
                    kind: "integer",
                    required: false,
                    description: "The pane (0-3); default the active pane.",
                },
                ParamSchema {
                    name: "follow_selection",
                    kind: "boolean",
                    required: false,
                    description: "Turn follow selection on or off (view.toggle_follow_selection).",
                },
                ParamSchema {
                    name: "rotation_locked",
                    kind: "boolean",
                    required: false,
                    description: "Lock or unlock the view rotation (view.toggle_rotation_lock).",
                },
                ParamSchema {
                    name: "fov",
                    kind: "string|number",
                    required: false,
                    description: "narrow, widen or reset (view.fov_narrow, view.fov_widen, view.fov_reset), \
                        or a number of degrees in 20..=120.",
                },
                ParamSchema {
                    name: "frame_selection",
                    kind: "boolean",
                    required: false,
                    description: "Frame the selection in the pane, counting toward follow (twice in a row turns \
                        it on).",
                },
                ParamSchema {
                    name: "nav_input",
                    kind: "boolean",
                    required: false,
                    description: "Count as camera navigation input in the pane: ends follow and the framing count.",
                },
            ],
            result: "{ pane, follow_selection, rotation_locked, framings, fov_deg }",
            mutating: true,
            permission: Permission::Read,
        },
        pane_camera_mode as crate::viewport_agent::Handler,
    )]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::selection::Selection;
    use regia_scene::prelude::Transform;

    fn selected_world(at: Vec3) -> (World, Entity) {
        let mut world = World::new();
        let entity = world.spawn(Transform::from_translation(at)).id();
        // The editor propagates transforms every frame; bounds read the world transform.
        regia_scene::prelude::propagate_transforms(&mut world);
        let mut selection = Selection::default();
        selection.select_only(&[entity]);
        world.insert_resource(selection);
        (world, entity)
    }

    #[test]
    fn fov_steps_clamp_to_the_range() {
        assert_eq!(FovStep::Narrow.apply(60.0), 55.0);
        assert_eq!(FovStep::Widen.apply(60.0), 65.0);
        assert_eq!(FovStep::Narrow.apply(22.0), 20.0);
        assert_eq!(FovStep::Widen.apply(119.0), 120.0);
        assert_eq!(FovStep::Reset.apply(33.0), default_fov());
        assert_eq!(FovStep::from_name("view.fov_widen"), Some(FovStep::Widen));
        assert_eq!(FovStep::from_name("sideways"), None);
    }

    #[test]
    fn rotation_lock_blocks_orbit_and_look_only() {
        let mut layout = ViewportLayout::default();
        for gesture in [
            NavGesture::Orbit,
            NavGesture::Look,
            NavGesture::Pan,
            NavGesture::Dolly,
        ] {
            assert!(gesture_allowed(&layout, 0, gesture));
        }
        layout.display_mut(0).nav.rotation_locked = true;
        assert!(!gesture_allowed(&layout, 0, NavGesture::Orbit));
        assert!(!gesture_allowed(&layout, 0, NavGesture::Look));
        assert!(gesture_allowed(&layout, 0, NavGesture::Pan));
        assert!(gesture_allowed(&layout, 0, NavGesture::Dolly));
        assert!(
            gesture_allowed(&layout, 1, NavGesture::Orbit),
            "the lock is per pane"
        );
    }

    #[test]
    fn follow_tracks_the_selection_center_and_waits_for_an_ease() {
        let (mut world, entity) = selected_world(Vec3::new(1.0, 0.0, 0.0));
        let mut layout = ViewportLayout::default();
        assert!(!note_framing(&world, &mut layout, 0, &[entity]));
        assert!(
            note_framing(&world, &mut layout, 0, &[entity]),
            "the second framing follows"
        );
        let mut camera = EditorCamera::default();
        let start = camera.target;
        world.get_mut::<Transform>(entity).expect("pose").translation = Vec3::new(3.0, 0.0, 0.0);
        regia_scene::prelude::propagate_transforms(&mut world);
        assert_eq!(step_follow(&world, &mut layout, 0, &mut camera, true), Vec3::ZERO);
        let moved = step_follow(&world, &mut layout, 0, &mut camera, false);
        assert!((moved - Vec3::new(2.0, 0.0, 0.0)).length() < 1e-5);
        assert!((camera.target - start - moved).length() < 1e-5);
        assert_eq!(
            step_follow(&world, &mut layout, 0, &mut camera, false),
            Vec3::ZERO,
            "a second pass in the frame moves nothing"
        );
        assert!(note_nav_input(&mut layout, 0));
        assert!(!layout.display(0).nav.follow_selection);
        assert_eq!(layout.display(0).nav.framings, 0);
    }

    /// `editor.pane_camera_mode` reads the modes, sets follow, rotation lock and a field-of-view
    /// step, ends follow on navigation input, and refuses a field of view on an orthographic pane.
    #[test]
    fn editor_pane_camera_mode_sets_follow_lock_and_fov() {
        let (mut world, _entity) = selected_world(Vec3::ZERO);
        let handler = methods()
            .into_iter()
            .find(|(schema, _)| schema.name == "editor.pane_camera_mode")
            .map(|(_, handler)| handler)
            .expect("editor.pane_camera_mode is registered");
        let read = handler(&mut world, &json!({})).expect("read modes");
        assert_eq!(read["follow_selection"], false);
        assert_eq!(read["rotation_locked"], false);
        assert_eq!(read["fov_deg"], default_fov());
        let set = handler(
            &mut world,
            &json!({
                "pane": 0,
                "follow_selection": true,
                "rotation_locked": true,
                "fov": "narrow",
            }),
        )
        .expect("set modes");
        assert_eq!(set["pane"], 0);
        assert_eq!(set["follow_selection"], true);
        assert_eq!(set["rotation_locked"], true);
        assert_eq!(set["framings"], 0);
        assert_eq!(set["fov_deg"], default_fov() - FOV_STEP_DEG);
        let ended = handler(&mut world, &json!({ "nav_input": true })).expect("nav input");
        assert_eq!(ended["follow_selection"], false);
        assert_eq!(ended["rotation_locked"], true);
        assert_eq!(ended["fov_deg"], default_fov() - FOV_STEP_DEG);
        world.resource_mut::<ViewportLayout>().panes[1].kind = crate::views::ViewKind::Top;
        let err = handler(&mut world, &json!({ "pane": 1, "fov": 40.0 })).expect_err("ortho fov");
        assert_eq!(
            err.data
                .as_ref()
                .and_then(|data| data.get("code"))
                .and_then(Value::as_str),
            Some("pane_fov_orthographic")
        );
    }
}
