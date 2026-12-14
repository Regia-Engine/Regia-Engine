// SPDX-License-Identifier: MPL-2.0
//! ANI-05 acceptance (spec 104 § 7): the Rig Graph's controls are pickable gizmos in the level
//! viewport, a viewport drag or turn poses the rig as one undo entry, and the posed result keys
//! into the preview rig's clip as one undo entry.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use regia_animation::pose::Pose;
use regia_animation::rig_graph::{ControlShape, pose_hash};
use regia_animation::skeleton::Skeleton;
use regia_core::math::{Mat4, Quat, Vec3};

use super::key::{KeyJoints, key_pose};
use super::viewport::{
    ControlGizmo, GizmoHandle, begin_turn, drag_along_ray, gizmos, pick, pick_and_select, turn_to,
};
use super::*;
use crate::anim::{AnimEditor, PreviewRig};

/// The demo biped's arms (hand-written, not the editor's writer): IK hand effectors on two-bone
/// arm chains, an FK chest control, a left/right mirror.
const ARM_RIG: &str = r#"(
    format_version: 1,
    mirror: Some((
        axis: X,
        pairs: [("_l", "_r")],
    )),
    chains: [
        (name: "ArmL", root: "upperarm_l", tip: "hand_l", solver: TwoBone, iterations: None, tolerance: None, limits: None),
        (name: "ArmR", root: "upperarm_r", tip: "hand_r", solver: TwoBone, iterations: None, tolerance: None, limits: None),
    ],
    controls: [
        (
            name: "hand_l_ik", shape: Box, size: 0.06, color: None,
            space: Joint(joint: "hand_l", offset: (translation: (0.0, 0.0, 0.0), rotation: (0.0, 0.0, 0.0, 1.0), scale: (1.0, 1.0, 1.0))),
            binding: IkEffector(chain: "ArmL"), mode: Ik, mirror_of: None,
        ),
        (
            name: "hand_r_ik", shape: Box, size: 0.06, color: None,
            space: Joint(joint: "hand_r", offset: (translation: (0.0, 0.0, 0.0), rotation: (0.0, 0.0, 0.0, 1.0), scale: (1.0, 1.0, 1.0))),
            binding: IkEffector(chain: "ArmR"), mode: Ik, mirror_of: None,
        ),
        (
            name: "chest_fk", shape: Circle, size: 0.2, color: None,
            space: Joint(joint: "chest", offset: (translation: (0.0, 0.0, 0.0), rotation: (0.0, 0.0, 0.0, 1.0), scale: (1.0, 1.0, 1.0))),
            binding: Fk(joint: "chest", translate: false), mode: Fk, mirror_of: None,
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

/// The arm rig opened over the Animation editor's demo preview rig (whose clips are keyed).
fn open_on_preview_rig(tag: &str) -> World {
    let dir = regia_test_utils::unique_temp_dir(tag);
    let path = write_rig(&dir, "arm.riggraph.ron", ARM_RIG);
    let mut world = World::new();
    world.init_resource::<UndoStack>();
    let mut anim = AnimEditor::default();
    anim.set_rig(PreviewRig::demo(), None)
        .expect("the preview rig loads");
    world.insert_resource(anim);
    open(&mut world, &path).expect("the arm rig opens");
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

fn gizmo_list(world: &World) -> Vec<ControlGizmo> {
    let mut out = Vec::new();
    gizmos(editor(world), &mut out);
    out
}

fn gizmo_of(world: &World, control: usize) -> ControlGizmo {
    gizmo_list(world)
        .into_iter()
        .find(|g| g.control == control)
        .expect("the control is a gizmo")
}

/// Clip `name` of the preview rig sampled at `time` over the bind pose.
fn sampled(world: &World, name: &str, time: f32) -> Pose {
    let rig = world
        .resource::<AnimEditor>()
        .rig
        .as_ref()
        .expect("a preview rig");
    let mut pose = rig.skeleton.bind_pose_pose();
    rig.clips
        .iter()
        .find(|c| c.name == name)
        .expect("the clip")
        .sample_pose(time, &mut pose);
    pose
}

fn near(a: Vec3, b: Vec3) -> bool {
    (a - b).length() < 1e-4
}

/// Every visible control is a gizmo at its world transform with its shape, pick size and handle;
/// the rig's placement in the level moves and scales them; hidden controls are not listed.
#[test]
fn riggraph_gizmos_follow_the_controls_and_the_placement() {
    let mut world = open_on_preview_rig("riggraph-gizmos");
    let hand = control(&world, "hand_l_ik");
    let chest = control(&world, "chest_fk");
    let list = gizmo_list(&world);
    assert_eq!(list.len(), 3, "{list:?}");
    let g = gizmo_of(&world, hand);
    let at = editor(&world).widget_position(hand).expect("widget");
    assert!(near(g.position, at), "{g:?} vs {at}");
    assert_eq!(g.shape, ControlShape::Box);
    assert!((g.half_size - 0.03).abs() < 1e-6, "{g:?}");
    assert_eq!(g.handle, GizmoHandle::Translate);
    let c = gizmo_of(&world, chest);
    assert_eq!(c.shape, ControlShape::Circle);
    assert!((c.half_size - 0.1).abs() < 1e-6, "{c:?}");
    assert_eq!(c.handle, GizmoHandle::Rotate);

    // Selection and the mirror partner's tint.
    world.resource_mut::<RigGraphEditor>().selected = Some(hand);
    let partner = control(&world, "hand_r_ik");
    assert!(gizmo_of(&world, hand).selected);
    assert!(gizmo_of(&world, partner).partner);
    assert!(!gizmo_of(&world, chest).partner);

    // Placement: translated and doubled in the level.
    let place =
        Mat4::from_scale_rotation_translation(Vec3::splat(2.0), Quat::IDENTITY, Vec3::new(5.0, 0.0, 1.0));
    world.resource_mut::<RigGraphEditor>().viewport.rig_to_world = place;
    let moved = gizmo_of(&world, hand);
    assert!(near(moved.position, place.transform_point3(at)), "{moved:?}");
    assert!((moved.half_size - 0.06).abs() < 1e-6, "{moved:?}");

    // Hidden controls are not gizmos.
    {
        let mut e = world.resource_mut::<RigGraphEditor>();
        let n = e.doc.as_ref().map_or(0, |d| d.controls.len());
        e.ui.hidden.resize(n, false);
        e.ui.hidden[hand] = true;
    }
    assert!(gizmo_list(&world).iter().all(|g| g.control != hand));
    assert_eq!(depth(&world), 0, "gizmos are view state");
}

/// A level-space ray picks the nearest control's gizmo and selects it; pick-through selects the
/// one behind; a miss or a hidden control changes nothing; nothing goes on the undo stack.
#[test]
fn riggraph_pick_selects_the_nearest_control() {
    let mut world = open_on_preview_rig("riggraph-pick");
    let hand_l = control(&world, "hand_l_ik");
    let hand_r = control(&world, "hand_r_ik");
    let l = gizmo_of(&world, hand_l).position;
    let r = gizmo_of(&world, hand_r).position;
    assert!((l - r).length() > 0.2, "the hands are apart: {l} {r}");

    // Straight at the left hand from 2 m in front.
    let (hits, selected) = pick_and_select(&mut world, l + Vec3::new(0.0, 0.0, 2.0), Vec3::NEG_Z, false);
    assert_eq!(hits.first().map(|h| h.control), Some(hand_l), "{hits:?}");
    let d = hits[0].distance;
    assert!(d > 1.9 && d < 2.0, "entry distance {d}");
    assert_eq!(selected, Some(hand_l));

    // A ray from beyond the left hand through both hands: nearest first, pick-through goes behind.
    let across = (r - l).normalize();
    let origin = l - across * 1.0;
    let hits = pick(editor(&world), origin, across);
    assert_eq!(hits.first().map(|h| h.control), Some(hand_l), "{hits:?}");
    assert!(hits.iter().any(|h| h.control == hand_r), "{hits:?}");
    assert!(
        hits.windows(2).all(|w| w[0].distance <= w[1].distance),
        "{hits:?}"
    );
    let (_, selected) = pick_and_select(&mut world, origin, across, true);
    assert_eq!(
        selected,
        Some(hits[1].control),
        "pick-through selects the hit behind"
    );
    let (_, selected) = pick_and_select(&mut world, origin, across, false);
    assert_eq!(selected, Some(hand_l), "a plain click selects the nearest again");

    // A miss keeps the selection.
    let (hits, selected) = pick_and_select(&mut world, l + Vec3::new(0.0, 5.0, 2.0), Vec3::NEG_Z, false);
    assert!(hits.is_empty(), "{hits:?}");
    assert_eq!(selected, Some(hand_l));

    // A hidden control is not picked.
    {
        let mut e = world.resource_mut::<RigGraphEditor>();
        let n = e.doc.as_ref().map_or(0, |d| d.controls.len());
        e.ui.hidden.resize(n, false);
        e.ui.hidden[hand_l] = true;
    }
    let hits = pick(editor(&world), l + Vec3::new(0.0, 0.0, 2.0), Vec3::NEG_Z);
    assert!(hits.iter().all(|h| h.control != hand_l), "{hits:?}");
    assert_eq!(depth(&world), 0, "picking is view state");
}

/// A viewport drag moves the control along the view plane and poses the rig; a turn rotates an FK
/// control; each is one undo entry, and undo returns the pose before it.
#[test]
fn riggraph_viewport_drag_and_turn_are_one_undo_entry_each() {
    let mut world = open_on_preview_rig("riggraph-drag");
    let place = Mat4::from_translation(Vec3::new(2.0, 0.0, 0.0));
    world.resource_mut::<RigGraphEditor>().viewport.rig_to_world = place;
    let hand = control(&world, "hand_l_ik");
    let chest = control(&world, "chest_fk");
    let h0 = hash(&world);
    let start = editor(&world).widget_position(hand).expect("widget");

    assert!(begin_drag(&mut world, hand));
    let goal = place.transform_point3(start + Vec3::new(0.05, 0.08, 0.0));
    let eye = goal + Vec3::new(0.0, 0.0, 3.0);
    assert!(drag_along_ray(&mut world, eye, goal - eye, Vec3::NEG_Z));
    assert!(end_drag(&mut world));
    assert_eq!(depth(&world), 1);
    let h1 = hash(&world);
    assert_ne!(h1, h0, "the drag posed the rig");
    let now = editor(&world).widget_position(hand).expect("widget");
    assert!(near(now, start + Vec3::new(0.05, 0.08, 0.0)), "{now} vs {start}");

    // A ray parallel to the drag plane does not move anything.
    assert!(begin_drag(&mut world, hand));
    assert!(!drag_along_ray(&mut world, eye, Vec3::X, Vec3::NEG_Z));
    assert!(!end_drag(&mut world), "an unmoved drag pushes nothing");
    assert_eq!(depth(&world), 1);

    // Turn the FK chest; an IK effector has no turn.
    assert!(!begin_turn(&mut world, hand));
    assert!(begin_turn(&mut world, chest));
    assert_eq!(editor(&world).selected, Some(chest));
    turn_to(&mut world, Quat::from_rotation_y(0.4));
    assert!(end_drag(&mut world));
    assert_eq!(depth(&world), 2);
    assert_ne!(hash(&world), h1, "the turn posed the rig");

    assert!(crate::command::undo_world(&mut world));
    assert_eq!(hash(&world), h1);
    assert!(crate::command::undo_world(&mut world));
    assert_eq!(hash(&world), h0);
}

/// ANI-05's "keys land in the clip": the pose made in the viewport keys into the preview rig's
/// clip at the seeded time as one undo entry; the clip there then gives the working pose back;
/// undo restores the clip; a named control keys only its own joints.
#[test]
fn riggraph_key_lands_in_the_clip() {
    let mut world = open_on_preview_rig("riggraph-key");
    seed_clip(&mut world, "Walk", 0.3).expect("seed Walk");
    let seeded_depth = depth(&world);
    let before = pose_hash(&sampled(&world, "Walk", 0.3));
    let hand = control(&world, "hand_l_ik");
    let at = editor(&world).widget_position(hand).expect("widget");
    move_control(&mut world, hand, at + Vec3::new(0.04, 0.1, 0.06)).expect("move");
    assert_eq!(depth(&world), seeded_depth + 1);

    let report = key_pose(&mut world, None, None, KeyJoints::Changed).expect("key");
    assert_eq!(report.clip, "Walk");
    assert!((report.time - 0.3).abs() < 1e-6, "{report:?}");
    assert!(report.pushed);
    assert!(!report.keys.is_empty());
    assert_eq!(depth(&world), seeded_depth + 2, "one undo entry for the key");

    // The clip at the key time is the working pose.
    let pose = editor(&world).pose.clone();
    let keyed = sampled(&world, "Walk", 0.3);
    for j in 0..pose.len() {
        assert!(
            near(keyed.translations[j], pose.translations[j]),
            "joint {j} translation"
        );
        assert!(
            keyed.rotations[j].dot(pose.rotations[j]).abs() > 1.0 - 1e-5,
            "joint {j} rotation"
        );
        assert!(near(keyed.scales[j], pose.scales[j]), "joint {j} scale");
    }
    assert_ne!(pose_hash(&keyed), before);
    assert!(editor(&world).pose_hash().is_some(), "the document stays open");

    // Undo puts the clip back; the working pose is not touched by keying or its undo.
    let working = hash(&world);
    assert!(crate::command::undo_world(&mut world));
    assert_eq!(pose_hash(&sampled(&world, "Walk", 0.3)), before);
    assert_eq!(hash(&world), working);

    // Keying a named control writes only its chain's joints.
    let skeleton = editor(&world).skeleton.clone().expect("skeleton");
    let report = key_pose(
        &mut world,
        Some("Walk"),
        Some(0.5),
        KeyJoints::Controls(vec!["hand_l_ik".into()]),
    )
    .expect("key the left hand");
    assert!(report.pushed);
    assert!(!report.keys.is_empty());
    for k in &report.keys {
        let name = &skeleton.joint_names[k.joint as usize];
        assert!(name.ends_with("_l"), "{name} is not on the left arm");
    }
}

/// Refusals: no clip of that name, a time outside the clip, an unknown control, an empty control
/// list, no preview rig, a document posed on another rig. None of them changes anything.
#[test]
fn riggraph_key_refusals_change_nothing() {
    let mut world = open_on_preview_rig("riggraph-key-refusals");
    let hand = control(&world, "hand_l_ik");
    let at = editor(&world).widget_position(hand).expect("widget");
    move_control(&mut world, hand, at + Vec3::new(0.0, 0.1, 0.0)).expect("move");
    let d = depth(&world);
    let code = |world: &mut World, clip: Option<&str>, time: Option<f32>, joints: KeyJoints| {
        key_pose(world, clip, time, joints).expect_err("refused").code
    };
    assert_eq!(
        code(&mut world, Some("Nope"), Some(0.0), KeyJoints::Changed),
        "unknown_clip"
    );
    assert_eq!(
        code(&mut world, Some("Walk"), Some(99.0), KeyJoints::Changed),
        "bad_setting"
    );
    assert_eq!(
        code(&mut world, Some("Walk"), Some(f32::NAN), KeyJoints::All),
        "bad_setting"
    );
    assert_eq!(
        code(
            &mut world,
            Some("Walk"),
            Some(0.0),
            KeyJoints::Controls(vec!["nope".into()])
        ),
        "unknown_control"
    );
    assert_eq!(
        code(
            &mut world,
            Some("Walk"),
            Some(0.0),
            KeyJoints::Controls(Vec::new())
        ),
        "bad_setting"
    );

    // Another rig in the Animation editor than the one the document was opened on.
    let other = {
        let rig = world.resource::<AnimEditor>().rig.as_ref().expect("rig");
        let mut s: Skeleton = (*rig.skeleton).clone();
        s.joint_names[0] = "other_root".into();
        Arc::new(s)
    };
    let original = world
        .resource::<AnimEditor>()
        .rig
        .as_ref()
        .expect("rig")
        .skeleton
        .clone();
    world
        .resource_mut::<AnimEditor>()
        .rig
        .as_mut()
        .expect("rig")
        .skeleton = other;
    assert_eq!(
        code(&mut world, Some("Walk"), Some(0.0), KeyJoints::Changed),
        "rig_mismatch"
    );
    world
        .resource_mut::<AnimEditor>()
        .rig
        .as_mut()
        .expect("rig")
        .skeleton = original;

    // No preview rig at all.
    let rig = world.resource_mut::<AnimEditor>().rig.take();
    assert_eq!(
        code(&mut world, Some("Walk"), Some(0.0), KeyJoints::Changed),
        "no_rig"
    );
    world.resource_mut::<AnimEditor>().rig = rig;

    assert_eq!(depth(&world), d, "no refusal pushes an undo entry");
    let ok =
        key_pose(&mut world, Some("Walk"), Some(0.0), KeyJoints::Changed).expect("keys after the refusals");
    assert!(ok.pushed);
}
