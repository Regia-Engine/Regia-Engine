// SPDX-License-Identifier: MPL-2.0
//! ANI-05 viewport posing (spec 104 § 7): the pointer gestures on the Rig Graph's control gizmos
//! (press, move, release, Esc), the Both handle of a skeleton root, the double click on a bone,
//! Tab between FK and IK, K to key, the pick floor the viewport draws with, and the gizmos drawn
//! over a level viewport pane.

use std::path::{Path, PathBuf};

use regia_animation::rig_graph::ControlMode;
use regia_core::math::{Mat4, Quat, Vec2, Vec3};

use super::gesture::{
    GestureKind, PaneKeyboard, PressOptions, ViewRay, cancel, key_now, move_to, pick_chain, press,
    ray_segment, release, toggle_mode,
};
use super::viewport::{ControlGizmo, GizmoHandle, gizmos, pick, pick_sized};
use super::*;
use crate::anim::{AnimEditor, PreviewRig};

/// The demo biped's left arm (an IK hand on a two-bone chain), an FK chest and an FK control on
/// the skeleton root (hand-written, not the editor's writer).
const POSE_RIG: &str = r#"(
    format_version: 1,
    mirror: None,
    chains: [
        (name: "ArmL", root: "upperarm_l", tip: "hand_l", solver: TwoBone, iterations: None, tolerance: None, limits: None),
    ],
    controls: [
        (
            name: "hand_l_ik", shape: Box, size: 0.06, color: None,
            space: Joint(joint: "hand_l", offset: (translation: (0.0, 0.0, 0.0), rotation: (0.0, 0.0, 0.0, 1.0), scale: (1.0, 1.0, 1.0))),
            binding: IkEffector(chain: "ArmL"), mode: Ik, mirror_of: None,
        ),
        (
            name: "chest_fk", shape: Circle, size: 0.2, color: None,
            space: Joint(joint: "chest", offset: (translation: (0.0, 0.0, 0.0), rotation: (0.0, 0.0, 0.0, 1.0), scale: (1.0, 1.0, 1.0))),
            binding: Fk(joint: "chest", translate: false), mode: Fk, mirror_of: None,
        ),
        (
            name: "root_fk", shape: Circle, size: 0.5, color: None,
            space: Joint(joint: "root", offset: (translation: (0.0, 0.0, 0.0), rotation: (0.0, 0.0, 0.0, 1.0), scale: (1.0, 1.0, 1.0))),
            binding: Fk(joint: "root", translate: false), mode: Fk, mirror_of: None,
        ),
    ],
    constraints: [],
    poses: [],
)"#;

fn write_rig(dir: &Path, name: &str, text: &str) -> PathBuf {
    let path = dir.join(name);
    let tmp = dir.join(format!("{name}.tmp"));
    std::fs::write(&tmp, text).expect("write the temporary rig");
    std::fs::rename(&tmp, &path).expect("rename the rig into place");
    path
}

/// The pose rig opened over the Animation editor's demo preview rig (whose clips are keyed).
fn open_rig(tag: &str) -> World {
    let dir = regia_test_utils::unique_temp_dir(tag);
    let path = write_rig(&dir, "pose.riggraph.ron", POSE_RIG);
    let mut world = World::new();
    world.init_resource::<UndoStack>();
    let mut anim = AnimEditor::default();
    anim.set_rig(PreviewRig::demo(), None)
        .expect("the preview rig loads");
    world.insert_resource(anim);
    open(&mut world, &path).expect("the pose rig opens");
    world
}

fn editor(world: &World) -> &RigGraphEditor {
    world.resource::<RigGraphEditor>()
}

fn depth(world: &World) -> usize {
    world.resource::<UndoStack>().undo_depth()
}

fn hash(world: &World) -> u64 {
    editor(world).pose_hash().expect("a document is open")
}

fn control(world: &World, name: &str) -> usize {
    editor(world).control_index(name).expect("the control exists")
}

fn gizmo_of(world: &World, control: usize) -> ControlGizmo {
    let mut out = Vec::new();
    gizmos(editor(world), &mut out);
    out.into_iter()
        .find(|g| g.control == control)
        .expect("the control is a gizmo")
}

/// Joint `name`'s rig-space position in the working pose.
fn joint_at(world: &World, name: &str) -> Vec3 {
    let e = editor(world);
    let compiled = e.compiled().expect("the rig compiles");
    let skeleton = compiled.skeleton();
    let j = skeleton.joint_index(name).expect("the joint exists") as usize;
    skeleton.globals(&e.pose, None)[j].w_axis.truncate()
}

/// A ray straight down -Z from 2 m in front of `at`, the camera looking down -Z.
fn ray_at(at: Vec3) -> ViewRay {
    ViewRay {
        origin: at + Vec3::new(0.0, 0.0, 2.0),
        direction: Vec3::NEG_Z,
        view_normal: Vec3::NEG_Z,
    }
}

fn near(a: Vec3, b: Vec3) -> bool {
    (a - b).length() < 1e-4
}

/// Press, move, release: the picked IK hand follows the pointer on the plane through it facing
/// the camera, the drag is one undo entry on release, and undo returns the pose before it.
#[test]
fn riggraph_gesture_press_move_release_is_one_undo_entry() {
    let mut world = open_rig("riggraph-gesture-drag");
    let hand = control(&world, "hand_l_ik");
    let h0 = hash(&world);
    let at = gizmo_of(&world, hand).position;
    let outcome = press(&mut world, ray_at(at), PressOptions::default()).expect("press");
    assert_eq!(outcome.picked, Some(hand), "{outcome:?}");
    assert_eq!(outcome.gesture, Some(GestureKind::Move));
    assert_eq!(editor(&world).selected, Some(hand));
    let goal = at + Vec3::new(0.04, 0.07, 0.0);
    assert!(move_to(&mut world, ray_at(goal)));
    assert_eq!(depth(&world), 0, "nothing is pushed while the pointer is held");
    assert!(release(&mut world), "release pushes the drag");
    assert_eq!(depth(&world), 1);
    assert!(editor(&world).viewport.gesture.is_none());
    let now = gizmo_of(&world, hand).position;
    assert!(near(now, goal), "{now} vs {goal}");
    assert!(crate::command::undo_world(&mut world));
    assert_eq!(hash(&world), h0);
}

/// Esc: a cancelled drag or turn puts the pose and the targets back and pushes nothing.
#[test]
fn riggraph_gesture_cancel_restores_and_pushes_nothing() {
    let mut world = open_rig("riggraph-gesture-cancel");
    let hand = control(&world, "hand_l_ik");
    let chest = control(&world, "chest_fk");
    let h0 = hash(&world);
    let targets = editor(&world).targets.clone();
    let at = gizmo_of(&world, hand).position;
    press(&mut world, ray_at(at), PressOptions::default()).expect("press");
    assert!(move_to(&mut world, ray_at(at + Vec3::new(0.0, 0.1, 0.0))));
    assert_ne!(hash(&world), h0, "the drag posed the rig");
    assert!(cancel(&mut world));
    assert_eq!(hash(&world), h0, "cancel restores the pose");
    assert_eq!(editor(&world).targets, targets, "cancel restores the targets");
    assert!(editor(&world).drag.is_none());
    assert!(editor(&world).viewport.gesture.is_none());
    assert!(!release(&mut world), "nothing is left to release");
    assert_eq!(depth(&world), 0);

    let c = gizmo_of(&world, chest).position;
    let options = PressOptions {
        min_half: 0.2,
        ..PressOptions::default()
    };
    let outcome = press(&mut world, ray_at(c + Vec3::new(0.08, 0.0, 0.0)), options).expect("press");
    assert_eq!(outcome.gesture, Some(GestureKind::Turn), "{outcome:?}");
    assert!(move_to(&mut world, ray_at(c + Vec3::new(0.0, 0.08, 0.0))));
    assert_ne!(hash(&world), h0, "the turn posed the rig");
    assert!(cancel(&mut world));
    assert_eq!(hash(&world), h0);
    assert_eq!(depth(&world), 0);
    assert!(!cancel(&mut world), "nothing is left to cancel");
}

/// The Both handle: a press on the skeleton root's FK control moves the root (its joint goes
/// where the pointer goes); with `turn` (Shift) the same control turns instead. One entry each.
#[test]
fn riggraph_gesture_root_moves_and_shift_turns() {
    let mut world = open_rig("riggraph-gesture-root");
    let root = control(&world, "root_fk");
    assert_eq!(gizmo_of(&world, root).handle, GizmoHandle::Both);
    assert!(editor(&world).moves(root));
    assert!(!editor(&world).translates(root));
    let h0 = hash(&world);
    let at = gizmo_of(&world, root).position;
    let outcome = press(&mut world, ray_at(at), PressOptions::default()).expect("press");
    assert_eq!(outcome.picked, Some(root), "{outcome:?}");
    assert_eq!(outcome.gesture, Some(GestureKind::Move));
    let offset = Vec3::new(0.3, 0.1, 0.0);
    assert!(move_to(&mut world, ray_at(at + offset)));
    assert!(release(&mut world));
    assert_eq!(depth(&world), 1);
    let moved = joint_at(&world, "root");
    assert!(near(moved, at + offset), "{moved} vs {}", at + offset);
    assert!(
        editor(&world).targets.get(root).copied().flatten().is_none(),
        "an FK root keeps no target"
    );
    let h1 = hash(&world);
    assert_ne!(h1, h0);

    // Shift: turn about the view axis through the root, a quarter turn counterclockwise as seen
    // from the camera.
    let at = gizmo_of(&world, root).position;
    let before = gizmo_of(&world, root).rotation;
    let turn = PressOptions {
        turn: true,
        ..PressOptions::default()
    };
    let outcome = press(&mut world, ray_at(at + Vec3::new(0.1, 0.0, 0.0)), turn).expect("press");
    assert_eq!(outcome.gesture, Some(GestureKind::Turn), "{outcome:?}");
    assert!(move_to(&mut world, ray_at(at + Vec3::new(0.0, 0.1, 0.0))));
    assert!(release(&mut world));
    assert_eq!(depth(&world), 2);
    let after = gizmo_of(&world, root).rotation;
    let expected = Quat::from_rotation_z(std::f32::consts::FRAC_PI_2) * before;
    assert!(
        after.dot(expected).abs() > 1.0 - 1e-4,
        "{after:?} vs {expected:?}"
    );
    assert!(
        near(gizmo_of(&world, root).position, at),
        "a turn keeps the root in place"
    );

    assert!(crate::command::undo_world(&mut world));
    assert_eq!(hash(&world), h1);
    assert!(crate::command::undo_world(&mut world));
    assert_eq!(hash(&world), h0);
}

/// A turn follows the pointer's sweep around the control in both directions, about the view axis,
/// whatever the rig's placement in the level.
#[test]
fn riggraph_gesture_turn_follows_the_pointer() {
    let mut world = open_rig("riggraph-gesture-turn");
    let place = Mat4::from_rotation_translation(Quat::from_rotation_y(0.5), Vec3::new(1.0, 0.0, -2.0));
    world.resource_mut::<RigGraphEditor>().viewport.rig_to_world = place;
    let chest = control(&world, "chest_fk");
    let c = gizmo_of(&world, chest).position;
    let before = gizmo_of(&world, chest).rotation;
    let options = PressOptions {
        min_half: 0.2,
        ..PressOptions::default()
    };
    for (end, angle) in [
        (Vec3::new(0.0, 0.08, 0.0), std::f32::consts::FRAC_PI_2),
        (Vec3::new(0.0, -0.08, 0.0), -std::f32::consts::FRAC_PI_2),
        (Vec3::new(-0.08, 0.0, 0.0), std::f32::consts::PI),
    ] {
        press(&mut world, ray_at(c + Vec3::new(0.08, 0.0, 0.0)), options).expect("press");
        assert!(move_to(&mut world, ray_at(c + end)));
        let after = gizmo_of(&world, chest).rotation;
        let expected = Quat::from_rotation_z(angle) * before;
        assert!(
            after.dot(expected).abs() > 1.0 - 1e-4,
            "{angle}: {after:?} vs {expected:?}"
        );
        assert!(cancel(&mut world));
    }
    // The pointer on the center: no turn.
    press(&mut world, ray_at(c + Vec3::new(0.08, 0.0, 0.0)), options).expect("press");
    assert!(move_to(&mut world, ray_at(c)));
    assert!(gizmo_of(&world, chest).rotation.dot(before).abs() > 1.0 - 1e-5);
    assert!(cancel(&mut world));
    assert_eq!(depth(&world), 0);
}

/// Alt-click: the press picks the control behind the selected one and starts no drag.
#[test]
fn riggraph_gesture_alt_click_picks_through_without_a_drag() {
    let mut world = open_rig("riggraph-gesture-through");
    let hand = control(&world, "hand_l_ik");
    let chest = control(&world, "chest_fk");
    let a = gizmo_of(&world, hand).position;
    let b = gizmo_of(&world, chest).position;
    let across = (b - a).normalize();
    let ray = ViewRay {
        origin: a - across,
        direction: across,
        view_normal: across,
    };
    let options = PressOptions {
        min_half: 0.05,
        ..PressOptions::default()
    };
    let first = press(&mut world, ray, options).expect("press");
    assert_eq!(first.picked, Some(hand), "{first:?}");
    assert!(first.hits.iter().any(|h| h.control == chest), "{first:?}");
    assert!(cancel(&mut world), "the plain press began a drag");
    let through = PressOptions {
        through: true,
        ..options
    };
    let behind = press(&mut world, ray, through).expect("press through");
    assert_eq!(behind.picked, Some(chest), "{behind:?}");
    assert_eq!(behind.gesture, None, "a pick-through starts no drag");
    assert!(editor(&world).drag.is_none());
    assert_eq!(editor(&world).selected, Some(chest));
    assert_eq!(depth(&world), 0, "selection is view state");

    // A miss keeps the selection and starts nothing.
    let miss = press(
        &mut world,
        ray_at(a + Vec3::new(0.0, 5.0, 0.0)),
        PressOptions::default(),
    )
    .expect("press");
    assert_eq!(miss.picked, None);
    assert_eq!(miss.selected, Some(chest));
    assert!(editor(&world).viewport.gesture.is_none());
}

/// A double click on a bone of an IK chain selects the chain's effector, with no drag; a double
/// click away from every bone does not; a hidden effector's chain is not taken.
#[test]
fn riggraph_gesture_double_click_on_a_bone_selects_the_chain_effector() {
    let mut world = open_rig("riggraph-gesture-double");
    let hand = control(&world, "hand_l_ik");
    let chest = control(&world, "chest_fk");
    world.resource_mut::<RigGraphEditor>().selected = Some(chest);
    let upper = joint_at(&world, "upperarm_l");
    let lower = joint_at(&world, "forearm_l");
    let mid = (upper + lower) * 0.5;
    let double = PressOptions {
        double: true,
        bone_radius: 0.02,
        ..PressOptions::default()
    };
    let outcome = press(&mut world, ray_at(mid), double).expect("press");
    assert_eq!(outcome.chain, Some(0), "{outcome:?}");
    assert_eq!(outcome.selected, Some(hand));
    assert_eq!(outcome.gesture, None);
    assert!(editor(&world).drag.is_none());

    world.resource_mut::<RigGraphEditor>().selected = Some(chest);
    let away = press(&mut world, ray_at(mid + Vec3::new(0.4, 0.0, 0.0)), double).expect("press");
    assert_eq!(away.chain, None, "{away:?}");
    assert_ne!(away.selected, Some(hand));

    {
        let mut e = world.resource_mut::<RigGraphEditor>();
        let n = e.doc.as_ref().map_or(0, |d| d.controls.len());
        e.ui.hidden.resize(n, false);
        e.ui.hidden[hand] = true;
    }
    assert_eq!(
        pick_chain(editor(&world), mid + Vec3::Z * 2.0, Vec3::NEG_Z, &|_| 0.02),
        None
    );
    assert_eq!(depth(&world), 0);
}

/// The ray-to-segment closest approach: a crossing ray, a ray past the segment's end, a ray
/// starting beyond the segment's nearest point (clamped to t = 0), a parallel ray, a point segment.
#[test]
fn riggraph_ray_segment_closest_points() {
    let (a, b) = (Vec3::new(-1.0, 0.0, 0.0), Vec3::new(1.0, 0.0, 0.0));
    let (t, gap) = ray_segment(Vec3::new(0.5, 0.2, 3.0), Vec3::NEG_Z, a, b);
    assert!((t - 3.0).abs() < 1e-5 && (gap - 0.2).abs() < 1e-5, "{t} {gap}");
    let (t, gap) = ray_segment(Vec3::new(2.0, 0.0, 3.0), Vec3::NEG_Z, a, b);
    assert!(
        (t - 3.0).abs() < 1e-5 && (gap - 1.0).abs() < 1e-5,
        "past the end: {t} {gap}"
    );
    let (t, gap) = ray_segment(Vec3::new(0.0, 0.0, -1.0), Vec3::NEG_Z, a, b);
    assert!(
        t.abs() < 1e-6 && (gap - 1.0).abs() < 1e-5,
        "behind the origin: {t} {gap}"
    );
    let (_, gap) = ray_segment(Vec3::new(-5.0, 0.3, 0.0), Vec3::X, a, b);
    assert!((gap - 0.3).abs() < 1e-5, "parallel: {gap}");
    let (t, gap) = ray_segment(Vec3::new(0.0, 0.0, 2.0), Vec3::NEG_Z, Vec3::ZERO, Vec3::ZERO);
    assert!((t - 2.0).abs() < 1e-5 && gap.abs() < 1e-5, "a point: {t} {gap}");
}

/// Tab: the selected IK effector switches between FK and IK, one undo entry each; a control that
/// is not an effector, or no selection, is refused and changes nothing.
#[test]
fn riggraph_gesture_tab_switches_fk_and_ik() {
    let mut world = open_rig("riggraph-gesture-tab");
    let hand = control(&world, "hand_l_ik");
    let chest = control(&world, "chest_fk");
    let mode = |world: &World| {
        editor(world)
            .compiled()
            .and_then(|c| c.controls().get(hand).map(|c| c.mode))
    };
    world.resource_mut::<RigGraphEditor>().selected = None;
    assert_eq!(
        toggle_mode(&mut world).map_err(|e| e.code),
        Err("bad_setting".to_string()),
        "no selection"
    );
    world.resource_mut::<RigGraphEditor>().selected = Some(hand);
    assert_eq!(toggle_mode(&mut world).ok(), Some(ControlMode::Fk));
    assert_eq!(mode(&world), Some(ControlMode::Fk));
    assert_eq!(depth(&world), 1);
    assert_eq!(gizmo_of(&world, hand).handle, GizmoHandle::Rotate);
    assert_eq!(toggle_mode(&mut world).ok(), Some(ControlMode::Ik));
    assert_eq!(depth(&world), 2);
    world.resource_mut::<RigGraphEditor>().selected = Some(chest);
    assert_eq!(
        toggle_mode(&mut world).map_err(|e| e.code),
        Err("bad_setting".to_string()),
        "an FK control has one mode"
    );
    assert_eq!(depth(&world), 2);
    assert!(crate::command::undo_world(&mut world));
    assert_eq!(mode(&world), Some(ControlMode::Fk));
}

/// K: the pose keys into the seeded clip as one undo entry and the panel's message line and a
/// notification say so; a second K with nothing changed keys nothing and says that instead.
#[test]
fn riggraph_key_now_keys_and_tells_the_user() {
    let mut world = open_rig("riggraph-gesture-key");
    seed_clip(&mut world, "Walk", 0.3).expect("seed Walk");
    let seeded = depth(&world);
    let hand = control(&world, "hand_l_ik");
    let at = gizmo_of(&world, hand).position;
    press(&mut world, ray_at(at), PressOptions::default()).expect("press");
    assert!(move_to(&mut world, ray_at(at + Vec3::new(0.0, 0.1, 0.05))));
    assert!(release(&mut world));
    let report = key_now(&mut world).expect("key");
    assert!(report.pushed, "{report:?}");
    assert_eq!(report.clip, "Walk");
    assert_eq!(depth(&world), seeded + 2);
    let toast = editor(&world).toast.clone();
    assert!(toast.starts_with("Keyed "), "{toast}");
    assert!(toast.contains("Walk"), "{toast}");
    let posted = world
        .get_resource::<crate::notifications::Notifications>()
        .map_or(0, |n| n.len());
    assert!(posted >= 1, "a notification was posted");

    let again = key_now(&mut world).expect("key again");
    assert!(!again.pushed);
    assert_eq!(depth(&world), seeded + 2, "nothing to key pushes nothing");
    assert!(
        editor(&world).toast.starts_with("Nothing to key"),
        "{}",
        editor(&world).toast
    );
}

/// The pick floor: a control smaller than the floor picks at the floor's size, the same size the
/// viewport draws it at, and at its own size when that is larger.
#[test]
fn riggraph_pick_floor_matches_the_drawn_size() {
    let world = open_rig("riggraph-gesture-floor");
    let hand = control(&world, "hand_l_ik");
    let g = gizmo_of(&world, hand);
    let beside = g.position + Vec3::new(0.05, 0.0, 2.0);
    assert!(
        pick(editor(&world), beside, Vec3::NEG_Z)
            .iter()
            .all(|h| h.control != hand),
        "0.05 m off a 0.03 m half box misses"
    );
    let hits = pick_sized(editor(&world), beside, Vec3::NEG_Z, &|_| 0.06);
    assert!(hits.iter().any(|h| h.control == hand), "{hits:?}");
    let hits = pick_sized(
        editor(&world),
        g.position + Vec3::new(0.02, 0.0, 2.0),
        Vec3::NEG_Z,
        &|_| 0.0,
    );
    assert!(hits.iter().any(|h| h.control == hand), "{hits:?}");
}

/// Runs one egui frame of the viewport tool over a 400×300 pane with the given input events.
fn frame(
    world: &mut World,
    ctx: &egui::Context,
    view: &crate::views::ViewCamera,
    events: Vec<egui::Event>,
) -> bool {
    let input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(400.0, 300.0),
        )),
        events,
        ..Default::default()
    };
    let mut owned = false;
    let mut out = ctx.run_ui(input, |ui| {
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(400.0, 300.0));
        owned = super::gesture::viewport_input(ui, world, view, rect, 0, false, PaneKeyboard::Nobody);
    });
    out.textures_delta.clear();
    owned
}

/// The viewport tool over an egui pane: it owns the pointer on a control, a press and drag poses
/// the rig, the release is one undo entry, Esc during a drag cancels it, and nothing is owned
/// while the tool is off.
#[test]
fn riggraph_viewport_pane_drags_and_cancels() {
    let mut world = open_rig("riggraph-gesture-pane");
    let hand = control(&world, "hand_l_ik");
    let at = gizmo_of(&world, hand).position;
    let view = crate::views::ViewCamera {
        eye: at + Vec3::new(0.0, 0.0, 2.0),
        target: at,
        fov_y: 0.8,
        near: 0.05,
        far: 100.0,
        ortho: false,
    };
    let size = Vec2::new(400.0, 300.0);
    let px = view.project(at, size).expect("the hand is in view");
    let pos = egui::pos2(px.x, px.y);
    let ctx = egui::Context::default();
    assert!(
        !frame(&mut world, &ctx, &view, vec![egui::Event::PointerMoved(pos)]),
        "the tool is off"
    );
    world.resource_mut::<RigGraphEditor>().viewport.active = true;
    assert!(
        frame(&mut world, &ctx, &view, vec![egui::Event::PointerMoved(pos)]),
        "hovering a control"
    );
    let button = |pressed| egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    let h0 = hash(&world);
    assert!(frame(&mut world, &ctx, &view, vec![button(true)]));
    assert_eq!(editor(&world).selected, Some(hand));
    assert!(editor(&world).viewport.gesture.is_some());
    let to = egui::pos2(pos.x + 20.0, pos.y - 20.0);
    assert!(frame(
        &mut world,
        &ctx,
        &view,
        vec![egui::Event::PointerMoved(to)]
    ));
    assert_ne!(hash(&world), h0, "the drag posed the rig");
    assert_eq!(depth(&world), 0);
    let up = egui::Event::PointerButton {
        pos: to,
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers: egui::Modifiers::NONE,
    };
    assert!(frame(&mut world, &ctx, &view, vec![up]));
    assert_eq!(depth(&world), 1, "the release pushed the drag");
    assert!(editor(&world).viewport.gesture.is_none());
    let h1 = hash(&world);

    // Esc mid-drag: the pose goes back, nothing is pushed.
    let at = gizmo_of(&world, hand).position;
    let px = view.project(at, size).expect("in view");
    let pos = egui::pos2(px.x, px.y);
    let press_at = egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed: true,
        modifiers: egui::Modifiers::NONE,
    };
    frame(
        &mut world,
        &ctx,
        &view,
        vec![egui::Event::PointerMoved(pos), press_at],
    );
    frame(
        &mut world,
        &ctx,
        &view,
        vec![egui::Event::PointerMoved(egui::pos2(pos.x, pos.y - 30.0))],
    );
    assert_ne!(hash(&world), h1);
    let esc = egui::Event::Key {
        key: egui::Key::Escape,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    };
    frame(&mut world, &ctx, &view, vec![esc]);
    assert_eq!(hash(&world), h1, "Esc cancelled the drag");
    assert!(editor(&world).viewport.gesture.is_none());
    assert_eq!(depth(&world), 1);
}

/// Keys over the viewport pane: Tab switches the selected IK effector between FK and IK only when
/// the pointer is inside the pane, K keys the pose into the seeded clip, and turning the tool off
/// mid-drag commits the in-progress drag as one undo entry.
#[test]
fn riggraph_viewport_pane_keys_tab_and_k() {
    let mut world = open_rig("riggraph-gesture-pane-keys");
    seed_clip(&mut world, "Walk", 0.3).expect("seed Walk");
    let seeded = depth(&world);
    let hand = control(&world, "hand_l_ik");
    let at = gizmo_of(&world, hand).position;
    let view = crate::views::ViewCamera {
        eye: at + Vec3::new(0.0, 0.0, 2.0),
        target: at,
        fov_y: 0.8,
        near: 0.05,
        far: 100.0,
        ortho: false,
    };
    let size = Vec2::new(400.0, 300.0);
    let px = view.project(at, size).expect("the hand is in view");
    let pos = egui::pos2(px.x, px.y);
    let ctx = egui::Context::default();
    world.resource_mut::<RigGraphEditor>().viewport.active = true;
    world.resource_mut::<RigGraphEditor>().selected = Some(hand);

    let key_ev = |key: egui::Key| egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    };
    let mode = |world: &World| {
        editor(world)
            .compiled()
            .and_then(|c| c.controls().get(hand).map(|c| c.mode))
    };

    // Pointer outside the pane: Tab does not switch modes.
    frame(
        &mut world,
        &ctx,
        &view,
        vec![
            egui::Event::PointerMoved(egui::pos2(450.0, 350.0)),
            key_ev(egui::Key::Tab),
        ],
    );
    assert_eq!(mode(&world), Some(ControlMode::Ik));
    assert_eq!(depth(&world), seeded);

    // Pointer inside the pane: Tab switches IK -> FK -> IK.
    frame(
        &mut world,
        &ctx,
        &view,
        vec![egui::Event::PointerMoved(pos), key_ev(egui::Key::Tab)],
    );
    assert_eq!(mode(&world), Some(ControlMode::Fk));
    assert_eq!(depth(&world), seeded + 1);
    frame(&mut world, &ctx, &view, vec![key_ev(egui::Key::Tab)]);
    assert_eq!(mode(&world), Some(ControlMode::Ik));
    assert_eq!(depth(&world), seeded + 2);

    // Start a drag, pose the rig, then turn the tool off mid-drag: the drag commits once.
    let press_ev = egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed: true,
        modifiers: egui::Modifiers::NONE,
    };
    assert!(frame(&mut world, &ctx, &view, vec![press_ev]));
    assert!(frame(
        &mut world,
        &ctx,
        &view,
        vec![egui::Event::PointerMoved(egui::pos2(pos.x + 15.0, pos.y - 15.0))],
    ));
    assert_eq!(depth(&world), seeded + 2);
    world.resource_mut::<RigGraphEditor>().viewport.active = false;
    assert!(!frame(&mut world, &ctx, &view, vec![]));
    assert!(editor(&world).viewport.gesture.is_none());
    assert!(editor(&world).drag.is_none());
    assert_eq!(depth(&world), seeded + 3);

    // Turn back on and press K over the pane to key the changed pose into Walk.
    world.resource_mut::<RigGraphEditor>().viewport.active = true;
    frame(
        &mut world,
        &ctx,
        &view,
        vec![egui::Event::PointerMoved(pos), key_ev(egui::Key::K)],
    );
    assert_eq!(depth(&world), seeded + 4);
    assert!(
        editor(&world).toast.starts_with("Keyed "),
        "{}",
        editor(&world).toast
    );
}

/// A real `Sense::click_and_drag` level viewport pane that holds keyboard focus (the Tab-to-pane
/// accessibility path) still lets K key the pose and Tab switch FK/IK while the pointer is inside
/// the pane; when a different widget holds focus, viewport K and Tab stay gated so that widget's
/// keys and Tab traversal are untouched. The Tab that moves the focus onto the pane is traversal:
/// it focuses the pane and edits nothing.
#[test]
fn riggraph_viewport_focused_pane_accepts_tab_and_k() {
    let mut world = open_rig("riggraph-gesture-focused-pane");
    seed_clip(&mut world, "Walk", 0.3).expect("seed Walk");
    let hand = control(&world, "hand_l_ik");
    let at = gizmo_of(&world, hand).position;
    let view = crate::views::ViewCamera {
        eye: at + Vec3::new(0.0, 0.0, 2.0),
        target: at,
        fov_y: 0.8,
        near: 0.05,
        far: 100.0,
        ortho: false,
    };
    let size = Vec2::new(400.0, 300.0);
    let px = view.project(at, size).expect("the hand is in view");
    let pos = egui::pos2(px.x, px.y);
    let ctx = egui::Context::default();
    world.resource_mut::<RigGraphEditor>().viewport.active = true;
    world.resource_mut::<RigGraphEditor>().selected = Some(hand);

    // Pose the hand once so K has a non-empty delta to key into Walk.
    press(&mut world, ray_at(at), PressOptions::default()).expect("press");
    assert!(move_to(&mut world, ray_at(at + Vec3::new(0.04, 0.05, 0.0))));
    assert!(release(&mut world));
    let base_depth = depth(&world);

    let key_ev = |key: egui::Key| egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    };
    let mode = |world: &World| {
        editor(world)
            .compiled()
            .and_then(|c| c.controls().get(hand).map(|c| c.mode))
    };

    let pane_rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(400.0, 300.0));
    let other_a_rect = egui::Rect::from_min_size(egui::pos2(410.0, 0.0), egui::vec2(80.0, 40.0));
    let other_b_rect = egui::Rect::from_min_size(egui::pos2(410.0, 50.0), egui::vec2(80.0, 40.0));

    let run = |world: &mut World, events: Vec<egui::Event>| -> (egui::Id, egui::Id, egui::Id) {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(520.0, 300.0),
            )),
            events,
            ..Default::default()
        };
        let mut ids = None;
        let mut out = ctx.run_ui(input, |ui| {
            let pid = ui.id().with(("viewport-pane", 0usize));
            let keyboard = PaneKeyboard::before_layout(ui, pid);
            let resp = ui.interact(pane_rect, pid, egui::Sense::click_and_drag());
            super::gesture::viewport_input(ui, world, &view, pane_rect, 0, resp.has_focus(), keyboard);

            let aid = ui.id().with("riggraph-other-canvas");
            let _ = ui.interact(other_a_rect, aid, egui::Sense::click_and_drag());

            let bid = ui.id().with("riggraph-other-next");
            let _ = ui.interact(other_b_rect, bid, egui::Sense::click_and_drag());
            ids = Some((pid, aid, bid));
        });
        out.textures_delta.clear();
        ids.expect("frame ran")
    };

    // Register widgets and hover inside the viewport pane.
    let (pid, aid, bid) = run(&mut world, vec![egui::Event::PointerMoved(pos)]);

    // Focus the viewport pane (the Tab-to-pane accessibility state) and settle one frame.
    ctx.memory_mut(|m| m.request_focus(pid));
    run(&mut world, vec![egui::Event::PointerMoved(pos)]);
    assert_eq!(ctx.memory(|m| m.focused()), Some(pid), "pane holds focus");

    // K must key the pose while the viewport pane holds focus.
    run(&mut world, vec![key_ev(egui::Key::K)]);
    assert_eq!(
        depth(&world),
        base_depth + 1,
        "K must key the pose when the viewport pane holds focus"
    );
    assert!(
        editor(&world).toast.starts_with("Keyed "),
        "{}",
        editor(&world).toast
    );

    // Tab while the viewport pane holds focus must switch IK -> FK.
    assert_eq!(ctx.memory(|m| m.focused()), Some(pid));
    run(&mut world, vec![key_ev(egui::Key::Tab)]);
    assert_eq!(
        mode(&world),
        Some(ControlMode::Fk),
        "Tab must switch IK -> FK when the viewport pane holds focus"
    );
    assert_eq!(depth(&world), base_depth + 2);

    // Unfocused -> Tab over the viewport pane focuses the pane in ui.interact. That Tab is the focus
    // move onto the pane: it must not switch FK -> IK in the same frame.
    ctx.memory_mut(|m| m.surrender_focus(pid));
    if let Some(cur) = ctx.memory(|m| m.focused()) {
        ctx.memory_mut(|m| m.surrender_focus(cur));
    }
    run(&mut world, vec![egui::Event::PointerMoved(pos)]);
    assert_eq!(ctx.memory(|m| m.focused()), None);
    run(&mut world, vec![key_ev(egui::Key::Tab)]);
    assert_eq!(
        ctx.memory(|m| m.focused()),
        Some(pid),
        "Tab focused the pane widget"
    );
    assert_eq!(
        mode(&world),
        Some(ControlMode::Fk),
        "the Tab that focuses the viewport pane must not switch FK -> IK"
    );
    assert_eq!(
        depth(&world),
        base_depth + 2,
        "moving the keyboard focus onto the pane pushes nothing"
    );
    // Back to IK: the next block poses the hand with a move, and an FK control turns instead.
    assert_eq!(toggle_mode(&mut world).ok(), Some(ControlMode::Ik));

    // When a different widget holds focus (e.g. the Rig Graph panel canvas), K and Tab must NOT
    // fire on the viewport even while the pointer hovers inside the viewport pane.
    let at2 = gizmo_of(&world, hand).position;
    press(&mut world, ray_at(at2), PressOptions::default()).expect("press 2");
    assert!(move_to(&mut world, ray_at(at2 + Vec3::new(-0.03, 0.04, 0.0))));
    assert!(release(&mut world));
    let before_other = depth(&world);

    ctx.memory_mut(|m| m.request_focus(aid));
    run(&mut world, vec![egui::Event::PointerMoved(pos)]);
    assert_eq!(ctx.memory(|m| m.focused()), Some(aid));

    run(&mut world, vec![key_ev(egui::Key::K)]);
    assert_eq!(
        depth(&world),
        before_other,
        "K must not key the viewport while another widget holds focus"
    );

    run(&mut world, vec![key_ev(egui::Key::Tab)]);
    assert_eq!(
        mode(&world),
        Some(ControlMode::Ik),
        "Tab must not toggle viewport mode while another widget holds focus"
    );
    assert_eq!(depth(&world), before_other);
    assert_eq!(
        ctx.memory(|m| m.focused()),
        Some(bid),
        "Tab advances focus normally from the other widget"
    );
}

/// A key press with no modifier.
fn key(key: egui::Key) -> egui::Event {
    egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    }
}

/// The mode of control `hand` in the compiled rig.
fn mode_of(world: &World, hand: usize) -> Option<ControlMode> {
    editor(world)
        .compiled()
        .and_then(|c| c.controls().get(hand).map(|c| c.mode))
}

/// The pose rig with the viewport tool on, the IK hand selected and a camera 2 m in front of the hand:
/// the state the Tab gate acts on. Returns the hand's control index, the camera and the hand's place on
/// screen, inside a 400×300 pane at the origin.
fn tool_world(tag: &str) -> (World, crate::views::ViewCamera, egui::Pos2, usize) {
    let mut world = open_rig(tag);
    let hand = control(&world, "hand_l_ik");
    let at = gizmo_of(&world, hand).position;
    let view = crate::views::ViewCamera {
        eye: at + Vec3::new(0.0, 0.0, 2.0),
        target: at,
        fov_y: 0.8,
        near: 0.05,
        far: 100.0,
        ortho: false,
    };
    let px = view
        .project(at, Vec2::new(400.0, 300.0))
        .expect("the hand is in view");
    let mut editor = world.resource_mut::<RigGraphEditor>();
    editor.viewport.active = true;
    editor.selected = Some(hand);
    (world, view, egui::pos2(px.x, px.y), hand)
}

/// The widgets of one frame of [`pane_frame`], in the order a level viewport panel creates them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PaneWidgets {
    /// The focusable button before the pane (a toolbar's), in a frame that has one.
    before: Option<egui::Id>,
    /// The viewport pane.
    pane: egui::Id,
    /// A focusable widget drawn over the pane after the pane's own `interact`: a pane badge or a
    /// review pin.
    badge: egui::Id,
    /// The first focusable widget after the pane's input (the next panel's).
    after: egui::Id,
}

/// Runs one egui frame laid out like a level viewport panel around the Rig Graph tool's input: the
/// 400×300 pane is a `Sense::click_and_drag` widget, [`PaneWidgets::badge`] is created between the
/// pane's `interact` and the tool's input (where `viewport_pane` draws its badges and review pins),
/// and the tool runs where `viewport_pane` calls it. `toolbar` adds a focusable button before the
/// pane. `discard` makes egui run the frame's UI a second time (a discarded first pass). Returns the
/// widget ids and how many passes ran.
fn pane_frame(
    world: &mut World,
    ctx: &egui::Context,
    view: &crate::views::ViewCamera,
    events: Vec<egui::Event>,
    toolbar: bool,
    discard: bool,
) -> (PaneWidgets, usize) {
    let widgets = PaneWidgets {
        before: toolbar.then_some(egui::Id::new("riggraph-viewport-toolbar")),
        pane: egui::Id::new("riggraph-viewport-pane"),
        badge: egui::Id::new("riggraph-viewport-badge"),
        after: egui::Id::new("riggraph-next-panel"),
    };
    let pane_rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(400.0, 300.0));
    let badge_rect = egui::Rect::from_min_size(egui::pos2(376.0, 4.0), egui::vec2(20.0, 16.0));
    let beside = |top: f32| egui::Rect::from_min_size(egui::pos2(410.0, top), egui::vec2(80.0, 20.0));
    let mut passes = 0;
    let mut out = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(520.0, 300.0),
            )),
            events,
            ..Default::default()
        },
        |ui| {
            passes += 1;
            if let Some(before) = widgets.before {
                let _ = ui.interact(beside(100.0), before, egui::Sense::click());
            }
            // As `viewport_pane` does: read the keyboard, lay out the pane, draw its badge, run the tool.
            let keyboard = PaneKeyboard::before_layout(ui, widgets.pane);
            let response = ui.interact(pane_rect, widgets.pane, egui::Sense::click_and_drag());
            let _ = ui.interact(badge_rect, widgets.badge, egui::Sense::click());
            let _ =
                super::gesture::viewport_input(ui, world, view, pane_rect, 0, response.has_focus(), keyboard);
            let _ = ui.interact(beside(200.0), widgets.after, egui::Sense::click());
            if discard && passes == 1 {
                ui.ctx()
                    .request_discard("test: the pane's UI runs again in this frame");
            }
        },
    );
    out.textures_delta.clear();
    (widgets, passes)
}

/// Tab with the focused pane when a focusable widget sits between the pane and the tool's input, as a
/// pane badge or a review pin does: egui has already handed the focus to that widget when the tool
/// reads it, so the gate is the keyboard the pane came into the frame with. The mode switches once,
/// and the keyboard focus moves on as it does without the tool.
#[test]
fn riggraph_viewport_tab_with_the_focused_pane_toggles_past_a_badge() {
    let (mut world, view, pos, hand) = tool_world("riggraph-gesture-tab-badge");
    let ctx = egui::Context::default();
    let (widgets, _) = pane_frame(
        &mut world,
        &ctx,
        &view,
        vec![egui::Event::PointerMoved(pos)],
        false,
        false,
    );
    ctx.memory_mut(|m| m.request_focus(widgets.pane));
    let _ = pane_frame(
        &mut world,
        &ctx,
        &view,
        vec![egui::Event::PointerMoved(pos)],
        false,
        false,
    );
    assert_eq!(
        ctx.memory(|m| m.focused()),
        Some(widgets.pane),
        "the pane holds the keyboard focus"
    );

    pane_frame(&mut world, &ctx, &view, vec![key(egui::Key::Tab)], false, false);
    assert_eq!(
        mode_of(&world, hand),
        Some(ControlMode::Fk),
        "Tab with the focused pane switches IK -> FK"
    );
    assert_eq!(depth(&world), 1, "one undo entry");
    assert_eq!(
        ctx.memory(|m| m.focused()),
        Some(widgets.badge),
        "Tab moved the keyboard focus on to the next widget, as it does without the tool"
    );
}

/// The Tab that moves the keyboard focus onto the pane is traversal, whether nothing had the focus
/// (the pane is the first focusable widget of the frame) or the widget before the pane hands it on:
/// the pane gets the focus, the mode and the undo stack stay as they were. The next Tab, with the
/// pane holding the keyboard, switches.
#[test]
fn riggraph_viewport_tab_onto_the_pane_does_not_switch_mode() {
    // Nothing has the keyboard: Tab gives it to the first focusable widget, the pane.
    let (mut world, view, pos, hand) = tool_world("riggraph-gesture-tab-onto-first");
    let ctx = egui::Context::default();
    let (widgets, _) = pane_frame(
        &mut world,
        &ctx,
        &view,
        vec![egui::Event::PointerMoved(pos)],
        false,
        false,
    );
    assert_eq!(ctx.memory(|m| m.focused()), None, "nothing has the keyboard");
    pane_frame(&mut world, &ctx, &view, vec![key(egui::Key::Tab)], false, false);
    assert_eq!(
        ctx.memory(|m| m.focused()),
        Some(widgets.pane),
        "Tab focused the pane"
    );
    assert_eq!(
        mode_of(&world, hand),
        Some(ControlMode::Ik),
        "the Tab that focused the pane switched nothing"
    );
    assert_eq!(depth(&world), 0, "moving the focus onto the pane pushes nothing");
    pane_frame(&mut world, &ctx, &view, vec![key(egui::Key::Tab)], false, false);
    assert_eq!(
        mode_of(&world, hand),
        Some(ControlMode::Fk),
        "the next Tab, with the pane holding the keyboard, switches"
    );
    assert_eq!(depth(&world), 1);

    // The toolbar button before the pane has the keyboard: Tab hands the focus on to the pane.
    let (mut world, view, pos, hand) = tool_world("riggraph-gesture-tab-onto-next");
    let ctx = egui::Context::default();
    let (widgets, _) = pane_frame(
        &mut world,
        &ctx,
        &view,
        vec![egui::Event::PointerMoved(pos)],
        true,
        false,
    );
    let before = widgets.before.expect("the frame has a toolbar button");
    ctx.memory_mut(|m| m.request_focus(before));
    let _ = pane_frame(
        &mut world,
        &ctx,
        &view,
        vec![egui::Event::PointerMoved(pos)],
        true,
        false,
    );
    assert_eq!(
        ctx.memory(|m| m.focused()),
        Some(before),
        "the toolbar button has the keyboard"
    );
    pane_frame(&mut world, &ctx, &view, vec![key(egui::Key::Tab)], true, false);
    assert_eq!(
        ctx.memory(|m| m.focused()),
        Some(widgets.pane),
        "Tab handed the keyboard focus on to the pane"
    );
    assert_eq!(
        mode_of(&world, hand),
        Some(ControlMode::Ik),
        "the Tab that moved the focus onto the pane switched nothing"
    );
    assert_eq!(depth(&world), 0, "moving the focus onto the pane pushes nothing");
}

/// Tab from a widget inside the pane (a badge) moves the keyboard focus on: nothing holds it when the
/// tool reads it, but the Tab is still traversal, so the mode and the undo stack stay as they were.
#[test]
fn riggraph_viewport_tab_from_a_pane_badge_does_not_switch_mode() {
    let (mut world, view, pos, hand) = tool_world("riggraph-gesture-tab-from-badge");
    let ctx = egui::Context::default();
    let (widgets, _) = pane_frame(
        &mut world,
        &ctx,
        &view,
        vec![egui::Event::PointerMoved(pos)],
        false,
        false,
    );
    ctx.memory_mut(|m| m.request_focus(widgets.badge));
    let _ = pane_frame(
        &mut world,
        &ctx,
        &view,
        vec![egui::Event::PointerMoved(pos)],
        false,
        false,
    );
    assert_eq!(
        ctx.memory(|m| m.focused()),
        Some(widgets.badge),
        "the badge holds the keyboard focus"
    );

    pane_frame(&mut world, &ctx, &view, vec![key(egui::Key::Tab)], false, false);
    assert_eq!(
        ctx.memory(|m| m.focused()),
        Some(widgets.after),
        "Tab moved the keyboard focus on from the badge"
    );
    assert_eq!(
        mode_of(&world, hand),
        Some(ControlMode::Ik),
        "Tab from the badge is traversal: it must not switch the mode"
    );
    assert_eq!(depth(&world), 0, "Tab from the badge pushes nothing");
}

/// egui runs a frame's UI twice when it discards a pass. The keys then act once: Tab with the
/// focused pane switches the mode once, and the Tab that lands on the pane switches nothing in
/// either pass, though the second pass begins with the pane holding the keyboard.
#[test]
fn riggraph_viewport_tab_acts_once_in_a_frame_egui_runs_twice() {
    let (mut world, view, pos, hand) = tool_world("riggraph-gesture-tab-twice");
    let ctx = egui::Context::default();
    let (widgets, passes) = pane_frame(
        &mut world,
        &ctx,
        &view,
        vec![egui::Event::PointerMoved(pos)],
        false,
        false,
    );
    assert_eq!(passes, 1, "a frame without a discard runs once");

    // Nothing has the keyboard: the Tab that focuses the pane pushes nothing in either pass.
    let (_, passes) = pane_frame(&mut world, &ctx, &view, vec![key(egui::Key::Tab)], false, true);
    assert_eq!(passes, 2, "the discarded first pass ran the pane's UI again");
    assert_eq!(
        ctx.memory(|m| m.focused()),
        Some(widgets.pane),
        "Tab focused the pane"
    );
    assert_eq!(
        mode_of(&world, hand),
        Some(ControlMode::Ik),
        "the Tab onto the pane switched nothing"
    );
    assert_eq!(depth(&world), 0, "the Tab onto the pane pushed nothing");

    // The pane holds the keyboard: one Tab, two passes, one switch.
    pane_frame(
        &mut world,
        &ctx,
        &view,
        vec![egui::Event::PointerMoved(pos)],
        false,
        false,
    );
    let (_, passes) = pane_frame(&mut world, &ctx, &view, vec![key(egui::Key::Tab)], false, true);
    assert_eq!(passes, 2, "the discarded first pass ran the pane's UI again");
    assert_eq!(
        mode_of(&world, hand),
        Some(ControlMode::Fk),
        "Tab switched IK -> FK"
    );
    assert_eq!(depth(&world), 1, "one undo entry, not one per pass");
    assert_eq!(
        ctx.memory(|m| m.focused()),
        Some(widgets.badge),
        "the keyboard focus moved on once"
    );
}

/// Undo/redo (`restore`), open/new (`install`), and direct `end_drag`/`cancel_drag` all clear
/// `viewport.gesture` alongside `drag`, so no stale gesture survives across a document or history
/// change.
#[test]
fn riggraph_gesture_clears_on_undo_open_new_and_drag_end() {
    let dir = regia_test_utils::unique_temp_dir("riggraph-gesture-clear");
    let path = write_rig(&dir, "pose.riggraph.ron", POSE_RIG);
    let mut world = World::new();
    world.init_resource::<UndoStack>();
    let mut anim = AnimEditor::default();
    anim.set_rig(PreviewRig::demo(), None)
        .expect("the preview rig loads");
    world.insert_resource(anim);
    open(&mut world, &path).expect("the pose rig opens");

    // Push one undo entry so undo/redo both have work to restore.
    let hand = control(&world, "hand_l_ik");
    let at = gizmo_of(&world, hand).position;
    press(&mut world, ray_at(at), PressOptions::default()).expect("press");
    assert!(move_to(&mut world, ray_at(at + Vec3::new(0.04, 0.07, 0.0))));
    assert!(release(&mut world));
    assert_eq!(depth(&world), 1);

    // Start a turn gesture, then undo: both drag and viewport.gesture must clear.
    let chest = control(&world, "chest_fk");
    let c = gizmo_of(&world, chest).position;
    let turn_opts = PressOptions {
        min_half: 0.2,
        ..PressOptions::default()
    };
    let started = press(&mut world, ray_at(c + Vec3::new(0.08, 0.0, 0.0)), turn_opts).expect("press");
    assert_eq!(started.gesture, Some(GestureKind::Turn));
    assert!(editor(&world).viewport.gesture.is_some());
    assert!(crate::command::undo_world(&mut world));
    assert!(editor(&world).drag.is_none());
    assert!(
        editor(&world).viewport.gesture.is_none(),
        "undo must clear viewport.gesture"
    );
    assert!(
        !move_to(&mut world, ray_at(c + Vec3::new(0.0, 0.08, 0.0))),
        "move_to must return false after undo cleared the gesture"
    );

    // Start a gesture, then redo: viewport.gesture must clear.
    press(&mut world, ray_at(c + Vec3::new(0.08, 0.0, 0.0)), turn_opts).expect("press");
    assert!(editor(&world).viewport.gesture.is_some());
    assert!(crate::command::redo_world(&mut world));
    assert!(editor(&world).drag.is_none());
    assert!(
        editor(&world).viewport.gesture.is_none(),
        "redo must clear viewport.gesture"
    );

    // Start a gesture, then new_document (install): viewport.gesture must clear.
    press(&mut world, ray_at(c + Vec3::new(0.08, 0.0, 0.0)), turn_opts).expect("press");
    assert!(editor(&world).viewport.gesture.is_some());
    new_document(&mut world, None);
    assert!(editor(&world).drag.is_none());
    assert!(
        editor(&world).viewport.gesture.is_none(),
        "new_document must clear viewport.gesture"
    );

    // Reopen, start a gesture, then open again (install): viewport.gesture must clear.
    open(&mut world, &path).expect("reopen");
    let c = gizmo_of(&world, control(&world, "chest_fk")).position;
    press(&mut world, ray_at(c + Vec3::new(0.08, 0.0, 0.0)), turn_opts).expect("press");
    assert!(editor(&world).viewport.gesture.is_some());
    open(&mut world, &path).expect("open over active gesture");
    assert!(editor(&world).drag.is_none());
    assert!(
        editor(&world).viewport.gesture.is_none(),
        "open must clear viewport.gesture"
    );

    // Direct cancel_drag and end_drag must also clear viewport.gesture so callers cannot desync them.
    let c = gizmo_of(&world, control(&world, "chest_fk")).position;
    press(&mut world, ray_at(c + Vec3::new(0.08, 0.0, 0.0)), turn_opts).expect("press");
    assert!(cancel_drag(&mut world));
    assert!(
        editor(&world).viewport.gesture.is_none(),
        "cancel_drag must clear viewport.gesture"
    );

    press(&mut world, ray_at(c + Vec3::new(0.08, 0.0, 0.0)), turn_opts).expect("press");
    end_drag(&mut world);
    assert!(
        editor(&world).viewport.gesture.is_none(),
        "end_drag must clear viewport.gesture"
    );
}

/// Two small box controls separated in depth so each relies on the 6-point viewport pick floor.
const DEPTH_FLOOR_RIG: &str = r#"(
    format_version: 1,
    mirror: None,
    chains: [],
    controls: [
        (
            name: "near_box", shape: Box, size: 0.01, color: None,
            space: Joint(joint: "chest", offset: (translation: (0.0, 0.0, 0.0), rotation: (0.0, 0.0, 0.0, 1.0), scale: (1.0, 1.0, 1.0))),
            binding: Fk(joint: "chest", translate: false), mode: Fk, mirror_of: None,
        ),
        (
            name: "far_box", shape: Box, size: 0.01, color: None,
            space: Joint(joint: "root", offset: (translation: (0.0, 0.0, -10.0), rotation: (0.0, 0.0, 0.0, 1.0), scale: (1.0, 1.0, 1.0))),
            binding: Fk(joint: "root", translate: false), mode: Fk, mirror_of: None,
        ),
    ],
    constraints: [],
    poses: [],
)"#;

/// `viewport_input` preserves the per-control depth-dependent 6-point pick floor on Alt-click:
/// picking through a near control hits a small far control behind it when the cursor is inside
/// the far control's 6-point outline (not collapsed to the near control's smaller world floor).
#[test]
fn riggraph_viewport_input_alt_click_keeps_per_point_depth_floor() {
    let dir = regia_test_utils::unique_temp_dir("riggraph-depth-floor-alt");
    let path = write_rig(&dir, "depth.riggraph.ron", DEPTH_FLOOR_RIG);
    let mut world = World::new();
    world.init_resource::<UndoStack>();
    let mut anim = AnimEditor::default();
    anim.set_rig(PreviewRig::demo(), None)
        .expect("the preview rig loads");
    world.insert_resource(anim);
    open(&mut world, &path).expect("depth rig opens");
    world.resource_mut::<RigGraphEditor>().viewport.active = true;

    let near_id = control(&world, "near_box");
    let far_id = control(&world, "far_box");
    let p_near = gizmo_of(&world, near_id).position;
    let p_far = gizmo_of(&world, far_id).position;
    let axis = (p_far - p_near).normalize();
    let view = crate::views::ViewCamera {
        eye: p_near - axis * 2.0,
        target: p_far,
        fov_y: 0.8,
        near: 0.05,
        far: 100.0,
        ortho: false,
    };
    let size = Vec2::new(400.0, 300.0);
    let center_px = view.project(p_near, size).expect("near control in view");
    let far_px = view.project(p_far, size).expect("far control in view");
    assert!(
        (center_px - far_px).length() < 1e-3,
        "controls must line up along the camera ray: {center_px} vs {far_px}"
    );

    // Alt-click 3 points off center: inside the 6-point floor of both controls, but outside the
    // near control's smaller world floor when projected to the far control's depth.
    let ctx = egui::Context::default();
    world.resource_mut::<RigGraphEditor>().selected = Some(near_id);
    let pos = egui::pos2(center_px.x + 3.0, center_px.y);
    let alt_press = egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed: true,
        modifiers: egui::Modifiers::ALT,
    };
    assert!(frame(
        &mut world,
        &ctx,
        &view,
        vec![
            egui::Event::ModifiersChanged(egui::Modifiers::ALT),
            egui::Event::PointerMoved(pos),
            alt_press,
        ],
    ));
    assert_eq!(
        editor(&world).selected,
        Some(far_id),
        "Alt-click must pick through to the far control using its own depth floor"
    );
    assert!(
        editor(&world).viewport.gesture.is_none(),
        "Alt-click pick-through starts no drag"
    );
}

/// Clicking the outer rim of a box control's 6-point outline succeeds whenever hover succeeds
/// (the pick floor is evaluated at the control's position, not the nearer ray entry surface).
#[test]
fn riggraph_viewport_input_rim_click_matches_hover_floor() {
    let dir = regia_test_utils::unique_temp_dir("riggraph-depth-floor-rim");
    let path = write_rig(&dir, "depth.riggraph.ron", DEPTH_FLOOR_RIG);
    let mut world = World::new();
    world.init_resource::<UndoStack>();
    let mut anim = AnimEditor::default();
    anim.set_rig(PreviewRig::demo(), None)
        .expect("the preview rig loads");
    world.insert_resource(anim);
    open(&mut world, &path).expect("depth rig opens");
    world.resource_mut::<RigGraphEditor>().viewport.active = true;

    let near_id = control(&world, "near_box");
    let g_near = gizmo_of(&world, near_id);
    let face_axis = (g_near.rotation * Vec3::Z).normalize();
    let rim_view = crate::views::ViewCamera {
        eye: g_near.position + face_axis * 2.0,
        target: g_near.position,
        fov_y: 0.8,
        near: 0.05,
        far: 100.0,
        ortho: false,
    };
    let size = Vec2::new(400.0, 300.0);
    let px = rim_view.project(g_near.position, size).expect("in view");
    // The 3D box's front face sits closer than `g_near.position`, so its projected rim reaches
    // slightly past 6.0 pt (~6.10 pt). At 6.05 pt hover hits, while collapsing the floor to
    // `floor(entry)` shrinks the press box below 6.00 pt and misses.
    let rim = egui::pos2(px.x + 6.05, px.y);
    let rim_ctx = egui::Context::default();
    world.resource_mut::<RigGraphEditor>().selected = None;
    assert!(
        frame(
            &mut world,
            &rim_ctx,
            &rim_view,
            vec![egui::Event::PointerMoved(rim)]
        ),
        "hover at 6.05 pt must hit the 6-pt box's front rim"
    );
    let rim_press = egui::Event::PointerButton {
        pos: rim,
        button: egui::PointerButton::Primary,
        pressed: true,
        modifiers: egui::Modifiers::NONE,
    };
    assert!(
        frame(&mut world, &rim_ctx, &rim_view, vec![rim_press]),
        "press at the hovered 6.05 pt rim must also hit"
    );
    assert_eq!(editor(&world).selected, Some(near_id));
    assert!(editor(&world).viewport.gesture.is_some());
}

/// Pressing a turning FK control right at its center does not leave `turn_of` stuck at identity:
/// the first non-degenerate pointer move establishes the reference angle and subsequent sweeps
/// rotate the control cleanly.
#[test]
fn riggraph_gesture_center_press_on_turn_control_recovers_on_move() {
    let mut world = open_rig("riggraph-gesture-turn-center");
    let chest = control(&world, "chest_fk");
    let c = gizmo_of(&world, chest).position;
    let before = gizmo_of(&world, chest).rotation;

    let outcome = press(&mut world, ray_at(c), PressOptions::default()).expect("press at center");
    assert_eq!(outcome.picked, Some(chest));
    assert_eq!(outcome.gesture, Some(GestureKind::Turn));

    // Staying on center stays at identity.
    assert!(move_to(&mut world, ray_at(c)));
    assert!(gizmo_of(&world, chest).rotation.dot(before).abs() > 1.0 - 1e-5);

    // First non-degenerate move seeds the reference direction without jumping; the next sweep turns.
    assert!(move_to(&mut world, ray_at(c + Vec3::new(0.08, 0.0, 0.0))));
    assert!(gizmo_of(&world, chest).rotation.dot(before).abs() > 1.0 - 1e-5);
    assert!(move_to(&mut world, ray_at(c + Vec3::new(0.0, 0.08, 0.0))));
    let after = gizmo_of(&world, chest).rotation;
    let expected = Quat::from_rotation_z(std::f32::consts::FRAC_PI_2) * before;
    assert!(
        after.dot(expected).abs() > 1.0 - 1e-4,
        "center-pressed turn must rotate after seeding reference: {after:?} vs {expected:?}"
    );
    assert!(cancel(&mut world));
}
