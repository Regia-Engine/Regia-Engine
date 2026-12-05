// SPDX-License-Identifier: MPL-2.0
//! Spec 104 § 12.4 acceptance for the Rig Graph panel (ADR-10769): the panel
//! opens a `.riggraph.ron` through the format's loader and poses it with the runtime's solve, the
//! viewport's effector widget drives that solve, one undo returns the previous pose hash, and
//! Tab, Enter and Space operate every control.

use std::path::{Path, PathBuf};

use egui::accesskit::Role;
use egui::{Key, Modifiers, PointerButton};
use regia_animation::pose::Pose;
use regia_animation::rig_graph::{
    ControlInput, ControlMode, MirrorAxis, RigGraphDocument, RigInputs, pose_hash, solve,
};
use regia_core::math::Vec3;

use super::panel::{canvas_name, rig_graph_panel};
use super::*;
use crate::canvas_keys::test_input::{frame, key, labels_of, tab_to};

const SIZE: [f32; 2] = [1100.0, 900.0];

/// The demo biped's arms as a hand-written `.riggraph.ron` (not the editor's writer): two
/// two-bone arm chains with IK hand effectors, an FK chest control, a left/right mirror.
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

fn edit_world() -> World {
    let mut world = World::new();
    world.init_resource::<UndoStack>();
    world
}

/// Writes `text` as `<dir>/<name>` atomically (temporary file, then rename).
fn write_rig(dir: &Path, name: &str, text: &str) -> PathBuf {
    let path = dir.join(name);
    let tmp = dir.join(format!("{name}.tmp"));
    std::fs::write(&tmp, text).expect("write the temporary rig");
    std::fs::rename(&tmp, &path).expect("rename the rig into place");
    path
}

fn editor(world: &World) -> &RigGraphEditor {
    world.resource::<RigGraphEditor>()
}

fn hash(world: &World) -> u64 {
    editor(world).pose_hash().expect("a document is open")
}

fn depth(world: &World) -> usize {
    world.resource::<UndoStack>().undo_depth()
}

fn control(world: &World, name: &str) -> usize {
    editor(world).control_index(name).expect("the control exists")
}

fn bind_pose() -> Pose {
    crate::anim::demo_rig::skeleton().bind_pose_pose()
}

/// The world position of joint `name` on the panel's working pose.
fn joint_world(world: &World, name: &str) -> Vec3 {
    let e = editor(world);
    let skeleton = e.skeleton.as_ref().expect("skeleton");
    let j = skeleton.joint_index(name).expect("joint") as usize;
    skeleton.globals(&e.pose, None)[j].w_axis.truncate()
}

fn open_arm_rig(tag: &str) -> (World, PathBuf) {
    let dir = regia_test_utils::unique_temp_dir(tag);
    let path = write_rig(&dir, "arm.riggraph.ron", ARM_RIG);
    let mut world = edit_world();
    open(&mut world, &path).expect("the arm rig opens");
    (world, dir)
}

/// A temp `.riggraph.ron` opens through `RigGraphDocument::from_ron_str` (the loader's document,
/// its refusals and their codes), compiles against the preview rig, and a move runs the runtime's
/// solve pass: the panel's pose is bit for bit `rig_graph::solve` of the same inputs, with the hand
/// on its target within the spec 17 § 6 IK bar of 1 mm.
#[test]
fn panel_loads_via_from_ron_str() {
    let (mut world, dir) = open_arm_rig("rig-graph-panel-load");
    let loaded = RigGraphDocument::from_ron_str(ARM_RIG).expect("the loader accepts the rig");
    assert_eq!(
        editor(&world).doc.as_ref(),
        Some(&loaded),
        "the loader's document"
    );
    assert_eq!(
        editor(&world).compile_error,
        None,
        "it compiles on the demo biped"
    );
    assert!(editor(&world).compiled().is_some());
    assert!(!editor(&world).dirty(), "an opened file is clean");
    assert_eq!(
        hash(&world),
        pose_hash(&bind_pose()),
        "the working pose starts at the bind pose"
    );

    // The runtime solve runs: the same inputs through `rig_graph::solve` give the same bits.
    let hand = control(&world, "hand_l_ik");
    let start = editor(&world).widget_position(hand).expect("widget");
    let target = start + Vec3::new(0.06, 0.12, 0.08);
    move_control(&mut world, hand, target).expect("the effector moves");
    let skeleton = crate::anim::demo_rig::skeleton();
    let compiled = loaded.compile(&skeleton).expect("compile");
    let expected = solve(
        &compiled,
        &bind_pose(),
        &RigInputs {
            controls: vec![ControlInput {
                control: hand,
                translation: Some(target),
                rotation: None,
            }],
            mirror_follow: false,
        },
    );
    assert_eq!(
        editor(&world).pose,
        expected,
        "the panel runs the runtime's solve"
    );
    assert_ne!(hash(&world), pose_hash(&bind_pose()), "the pose moved");
    let reach = joint_world(&world, "hand_l").distance(target);
    assert!(reach < 1e-3, "the hand reaches its target: {reach} m");
    assert_eq!(depth(&world), 1, "one move, one undo entry");

    // The loader's refusals reach the panel with the loader's codes; the open document stays.
    let unknown = write_rig(
        &dir,
        "typo.riggraph.ron",
        &ARM_RIG.replacen("color: None", "colour: None", 1),
    );
    let err = open(&mut world, &unknown).expect_err("an unknown field is refused");
    assert_eq!(err.code, "invalid_document", "{err}");
    let duplicate = write_rig(
        &dir,
        "dup.riggraph.ron",
        &ARM_RIG.replace("\"hand_r_ik\"", "\"hand_l_ik\""),
    );
    let err = open(&mut world, &duplicate).expect_err("a duplicate control is refused");
    assert_eq!(err.code, "duplicate_control", "{err}");
    let newer = write_rig(
        &dir,
        "newer.riggraph.ron",
        &ARM_RIG.replacen("format_version: 1", "format_version: 2", 1),
    );
    let err = open(&mut world, &newer).expect_err("a newer version is refused");
    assert_eq!(err.code, "invalid_document", "{err}");
    assert!(err.message.contains("format version 2"), "{err}");
    assert_eq!(
        editor(&world).path.as_deref(),
        Some(dir.join("arm.riggraph.ron").as_path())
    );
    let wrong = dir.join("arm.goap.ron");
    assert_eq!(open(&mut world, &wrong).expect_err("not a rig").code, "bad_path");

    // A document the loader accepts but the skeleton refuses opens, shows the compile code, and
    // poses nothing.
    let joint = write_rig(
        &dir,
        "joint.riggraph.ron",
        &ARM_RIG.replacen("root: \"upperarm_l\"", "root: \"no_such_joint\"", 1),
    );
    open(&mut world, &joint).expect("the loader accepts it (joints are a compile check)");
    let (code, _) = editor(&world).compile_error.clone().expect("compile refused");
    assert_eq!(code, "unknown_joint");
    let err = move_control(&mut world, 0, Vec3::ZERO).expect_err("nothing poses");
    assert_eq!(err.code, "invalid_document");

    // Save writes the canonical text, which the loader reads back to the same document.
    open(&mut world, &dir.join("arm.riggraph.ron")).expect("reopen");
    let saved = dir.join("copy.riggraph.ron");
    world
        .resource_mut::<RigGraphEditor>()
        .save(Some(&saved))
        .expect("save");
    let text = std::fs::read_to_string(&saved).expect("read back");
    assert_eq!(
        RigGraphDocument::from_ron_str(&text).expect("reload"),
        loaded,
        "save round-trips through the loader"
    );
    assert_eq!(text, loaded.to_ron_string().expect("writer"), "canonical bytes");
    let _ = std::fs::remove_dir_all(&dir);
}

fn pointer_move(pos: egui::Pos2) -> egui::Event {
    egui::Event::PointerMoved(pos)
}

fn pointer_button(pos: egui::Pos2, pressed: bool) -> egui::Event {
    egui::Event::PointerButton {
        pos,
        button: PointerButton::Primary,
        pressed,
        modifiers: Modifiers::NONE,
    }
}

/// The viewport draws the effector widget where the control is, and dragging that widget with
/// the pointer re-solves the pose: the pose hash changes, the hand follows the widget, and the
/// whole drag is one undo entry.
#[test]
fn viewport_shows_the_effector() {
    let (mut world, dir) = open_arm_rig("rig-graph-panel-viewport");
    let ctx = egui::Context::default();
    let draw = |world: &mut World, events: Vec<egui::Event>| {
        frame(&ctx, SIZE, events, |ui| rig_graph_panel(ui, world))
    };
    let first = draw(&mut world, vec![]);
    let name = canvas_name(editor(&world));
    assert_eq!(name, "Rig Graph viewport, 3 controls");
    assert!(
        labels_of(&first, Role::Canvas).contains(&name),
        "{:?}",
        labels_of(&first, Role::Canvas)
    );
    let view = editor(&world).ui.view.expect("the viewport drew");
    let hand = control(&world, "hand_l_ik");
    let at = editor(&world).widget_position(hand).expect("widget");
    let p = view.to_screen(at);
    assert!(
        view.rect.contains(p),
        "the effector is inside the viewport: {p:?} in {:?}",
        view.rect
    );
    let (h0, d0) = (hash(&world), depth(&world));

    let moved = egui::vec2(36.0, -48.0);
    draw(&mut world, vec![pointer_move(p)]);
    draw(&mut world, vec![pointer_button(p, true)]);
    draw(&mut world, vec![pointer_move(p + moved * 0.5)]);
    assert!(
        editor(&world).drag.is_some(),
        "the press on the widget began a drag"
    );
    assert_ne!(hash(&world), h0, "the pose follows the pointer during the drag");
    assert_eq!(depth(&world), d0, "nothing is pushed before the release");
    draw(&mut world, vec![pointer_move(p + moved)]);
    draw(&mut world, vec![pointer_button(p + moved, false)]);
    draw(&mut world, vec![]);

    assert!(editor(&world).drag.is_none(), "the release ended the drag");
    assert_ne!(
        hash(&world),
        h0,
        "moving the effector widget changes the solved pose hash"
    );
    assert_eq!(depth(&world), d0 + 1, "one drag, one undo entry");
    let target = at + view.delta_to_world(moved);
    let widget = editor(&world).widget_position(hand).expect("widget");
    assert!(
        widget.distance(target) < 1e-4,
        "the widget sits under the pointer: {widget} vs {target}"
    );
    let reach = joint_world(&world, "hand_l").distance(target);
    assert!(reach < 1e-3, "the hand follows the widget: {reach} m");
    // The widget is drawn where it now is.
    draw(&mut world, vec![]);
    let view = editor(&world).ui.view.expect("drawn");
    assert!((view.to_screen(widget) - (p + moved)).length() < 0.01);
    let _ = std::fs::remove_dir_all(&dir);
}

/// One undo returns the previous pose hash after each gesture kind (move, mode switch, FK turn,
/// mirror, reset), and redo returns the later one.
#[test]
fn panel_undo_restores_the_pose() {
    let (mut world, dir) = open_arm_rig("rig-graph-panel-undo");
    let h0 = hash(&world);
    let hand = control(&world, "hand_l_ik");
    let at = editor(&world).widget_position(hand).expect("widget");

    begin_drag(&mut world, hand);
    for step in 1..=4 {
        drag_to(&mut world, at + Vec3::new(0.02, 0.04, 0.02) * step as f32);
    }
    assert!(end_drag(&mut world));
    let h1 = hash(&world);
    assert_ne!(h1, h0);
    assert_eq!(depth(&world), 1, "a four-move drag is one entry");
    assert!(crate::command::undo_world(&mut world));
    assert_eq!(hash(&world), h0, "one undo returns the previous hash");
    assert_eq!(editor(&world).widget_position(hand), Some(at), "and the widget");
    assert!(crate::command::redo_world(&mut world));
    assert_eq!(hash(&world), h1, "redo returns the later hash");

    // A mode switch does not move the pose (spec 104 § 6); its undo restores the mode.
    set_mode(&mut world, hand, ControlMode::Fk).expect("to FK");
    assert_eq!(hash(&world), h1, "IK → FK keeps the pose");
    assert_eq!(
        editor(&world).doc.as_ref().map(|d| d.controls[hand].mode),
        Some(ControlMode::Fk)
    );
    assert!(crate::command::undo_world(&mut world));
    assert_eq!(
        editor(&world).doc.as_ref().map(|d| d.controls[hand].mode),
        Some(ControlMode::Ik)
    );
    assert_eq!(hash(&world), h1);

    // An FK turn, a whole-pose mirror and a reset: each one entry, each undone to h1.
    let chest = control(&world, "chest_fk");
    nudge(&mut world, chest, Vec3::Y).expect("turn the chest");
    assert_ne!(hash(&world), h1);
    assert!(crate::command::undo_world(&mut world));
    assert_eq!(hash(&world), h1);
    mirror_pose(&mut world).expect("mirror");
    assert_ne!(hash(&world), h1);
    assert!(crate::command::undo_world(&mut world));
    assert_eq!(hash(&world), h1);
    reset_pose(&mut world).expect("reset");
    assert_eq!(hash(&world), h0);
    assert!(crate::command::undo_world(&mut world));
    assert_eq!(hash(&world), h1);

    // An undo step of a document that is no longer open does nothing.
    open(&mut world, &dir.join("arm.riggraph.ron")).expect("reopen");
    assert!(crate::command::undo_world(&mut world));
    assert_eq!(hash(&world), h0, "the reopened document is untouched");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Tab reaches every control the test uses; Enter and Space operate them; the viewport takes
/// arrow keys. No step needs the pointer.
#[test]
fn keyboard_operates_the_panel() {
    let (mut world, dir) = open_arm_rig("rig-graph-panel-keys");
    let ctx = egui::Context::default();
    let h0 = hash(&world);
    let press = |world: &mut World, k: Key, m: Modifiers| {
        frame(&ctx, SIZE, vec![key(k, m)], |ui| rig_graph_panel(ui, world));
        frame(&ctx, SIZE, vec![], |ui| rig_graph_panel(ui, world));
    };
    frame(&ctx, SIZE, vec![], |ui| rig_graph_panel(ui, &mut world));

    // Enter on a control row selects it.
    tab_to(&ctx, SIZE, "chest_fk", false, 80, |ui| {
        rig_graph_panel(ui, &mut world)
    });
    press(&mut world, Key::Enter, Modifiers::NONE);
    let chest = control(&world, "chest_fk");
    assert_eq!(editor(&world).selected, Some(chest), "Enter selects the row");

    // Space on a nudge button turns the FK chest: the pose changes, one undo entry.
    tab_to(&ctx, SIZE, "+X", false, 80, |ui| rig_graph_panel(ui, &mut world));
    press(&mut world, Key::Space, Modifiers::NONE);
    let h1 = hash(&world);
    assert_ne!(h1, h0, "Space pressed +X");
    assert_eq!(depth(&world), 1);

    // The viewport: Space selects the next control, an arrow key moves it.
    let name = canvas_name(editor(&world));
    tab_to(&ctx, SIZE, &name, false, 80, |ui| rig_graph_panel(ui, &mut world));
    press(&mut world, Key::Space, Modifiers::NONE);
    let hand = control(&world, "hand_l_ik");
    assert_eq!(
        editor(&world).selected,
        Some(hand),
        "Space on the viewport: next control"
    );
    let at = editor(&world).widget_position(hand).expect("widget");
    press(&mut world, Key::ArrowUp, Modifiers::NONE);
    let moved = editor(&world).widget_position(hand).expect("widget");
    assert!(
        moved.distance(at + Vec3::Y * NUDGE_M) < 1e-5,
        "ArrowUp moved the effector up one nudge: {at} → {moved}"
    );
    let h2 = hash(&world);
    assert_ne!(h2, h1);
    assert_eq!(depth(&world), 2);

    // Enter on the FK mode button switches the effector without moving the pose.
    tab_to(&ctx, SIZE, "FK", false, 80, |ui| rig_graph_panel(ui, &mut world));
    press(&mut world, Key::Enter, Modifiers::NONE);
    assert_eq!(
        editor(&world).doc.as_ref().map(|d| d.controls[hand].mode),
        Some(ControlMode::Fk)
    );
    assert_eq!(hash(&world), h2, "the switch does not pop");
    assert_eq!(depth(&world), 3);

    // Space on Reset pose returns the bind pose.
    tab_to(&ctx, SIZE, "Reset pose", false, 80, |ui| {
        rig_graph_panel(ui, &mut world)
    });
    press(&mut world, Key::Space, Modifiers::NONE);
    assert_eq!(hash(&world), h0);
    assert_eq!(depth(&world), 4);
    let _ = std::fs::remove_dir_all(&dir);
}

/// New starts the starter rig on the demo biped; it compiles and its effector poses.
#[test]
fn a_new_document_poses_the_preview_rig() {
    let mut world = edit_world();
    new_document(&mut world, None);
    assert!(editor(&world).is_open());
    assert_eq!(editor(&world).rig_name, "Demo biped");
    assert_eq!(editor(&world).compile_error, None);
    let hand = control(&world, "hand_r_ik");
    let at = editor(&world).widget_position(hand).expect("widget");
    nudge(&mut world, hand, Vec3::new(0.0, NUDGE_M, NUDGE_M)).expect("nudge");
    assert_ne!(hash(&world), pose_hash(&bind_pose()));
    let reach = joint_world(&world, "hand_r").distance(at + Vec3::new(0.0, NUDGE_M, NUDGE_M));
    assert!(reach < 1e-3, "{reach}");
    let err = world
        .resource_mut::<RigGraphEditor>()
        .save(None)
        .expect_err("a new document has no path");
    assert_eq!(err.code, "bad_path");
}

/// Presets save the working pose into the document and apply it back; the Clip source seeds from
/// the preview rig's clip at a time and is recorded in a preset; every step is one undo entry; a
/// saved document with presets reloads through the loader.
#[test]
fn presets_and_the_clip_seed_are_one_undo_step_each() {
    let (mut world, dir) = open_arm_rig("rig-graph-panel-presets");
    let h0 = hash(&world);
    let hand = control(&world, "hand_l_ik");
    let at = editor(&world).widget_position(hand).expect("widget");
    move_control(&mut world, hand, at + Vec3::new(0.05, 0.1, 0.05)).expect("move");
    let h1 = hash(&world);

    save_preset(&mut world, "reach").expect("save preset");
    assert_eq!(depth(&world), 2);
    assert!(editor(&world).dirty(), "a preset is a document edit");
    assert_eq!(
        save_preset(&mut world, "reach").expect_err("same name").code,
        "duplicate_pose"
    );
    assert_eq!(
        save_preset(&mut world, "  ").expect_err("no name").code,
        "bad_setting"
    );
    reset_pose(&mut world).expect("reset");
    assert_eq!(hash(&world), h0);
    apply_preset(&mut world, "reach").expect("apply");
    assert_eq!(hash(&world), h1, "the preset gives the saved pose back");
    assert!(crate::command::undo_world(&mut world));
    assert_eq!(hash(&world), h0, "one undo returns the pose before the apply");
    assert_eq!(
        apply_preset(&mut world, "nope").expect_err("no such preset").code,
        "unknown_preset"
    );

    // The Clip source: Enter on a seed button samples the clip at the panel's time.
    let ctx = egui::Context::default();
    frame(&ctx, SIZE, vec![], |ui| rig_graph_panel(ui, &mut world));
    assert!(
        editor(&world).clips.iter().any(|c| c == "Walk"),
        "{:?}",
        editor(&world).clips
    );
    tab_to(&ctx, SIZE, "Time +", false, 80, |ui| {
        rig_graph_panel(ui, &mut world)
    });
    for _ in 0..3 {
        frame(&ctx, SIZE, vec![key(Key::Enter, Modifiers::NONE)], |ui| {
            rig_graph_panel(ui, &mut world)
        });
    }
    assert!((editor(&world).ui.clip_time - 0.3).abs() < 1e-5);
    tab_to(&ctx, SIZE, "Seed Walk", false, 80, |ui| {
        rig_graph_panel(ui, &mut world)
    });
    frame(&ctx, SIZE, vec![key(Key::Enter, Modifiers::NONE)], |ui| {
        rig_graph_panel(ui, &mut world)
    });
    let time = editor(&world).ui.clip_time;
    let mut walk = bind_pose();
    super::preview_clips(&world)
        .iter()
        .find(|c| c.name == "Walk")
        .expect("Walk")
        .sample_pose(time, &mut walk);
    assert_eq!(
        hash(&world),
        pose_hash(&walk),
        "the seed is the clip sampled over the bind pose"
    );
    assert_ne!(hash(&world), h0);
    assert_eq!(
        seed_clip(&mut world, "Nope", 0.0).expect_err("no clip").code,
        "unknown_clip"
    );
    assert_eq!(
        seed_clip(&mut world, "Walk", f32::NAN)
            .expect_err("bad time")
            .code,
        "bad_setting"
    );
    save_preset(&mut world, "walk").expect("save the walk pose");
    let doc = editor(&world).doc.clone().expect("doc");
    assert_eq!(
        doc.poses
            .iter()
            .find(|p| p.name == "walk")
            .map(|p| p.source.clone()),
        Some(regia_animation::rig_graph::PresetSource::Clip {
            clip: "Walk".into(),
            time
        })
    );

    // Delete, undo the delete; then the document saves and reloads with both presets.
    delete_preset(&mut world, "reach").expect("delete");
    assert_eq!(editor(&world).doc.as_ref().map(|d| d.poses.len()), Some(1));
    assert!(crate::command::undo_world(&mut world));
    assert_eq!(editor(&world).doc.as_ref().map(|d| d.poses.len()), Some(2));
    let saved = dir.join("posed.riggraph.ron");
    world
        .resource_mut::<RigGraphEditor>()
        .save(Some(&saved))
        .expect("save");
    open(&mut world, &saved).expect("reopen");
    assert_eq!(
        editor(&world).doc.as_ref(),
        Some(&doc),
        "presets survive the file"
    );
    apply_preset(&mut world, "reach").expect("apply after reload");
    assert_eq!(hash(&world), h1);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The view modes and the per-control Show boxes change what the viewport draws and picks, by
/// keyboard, without touching the pose or the undo stack (view state, spec 104 § 7).
#[test]
fn view_modes_and_hidden_controls_change_what_the_viewport_draws() {
    let (mut world, dir) = open_arm_rig("rig-graph-panel-view");
    let ctx = egui::Context::default();
    let draw = |world: &mut World, events: Vec<egui::Event>| {
        frame(&ctx, SIZE, events, |ui| rig_graph_panel(ui, world));
    };
    draw(&mut world, vec![]);
    assert_eq!(editor(&world).ui.drawn, vec![0, 1, 2], "every control draws");
    let (h0, d0) = (hash(&world), depth(&world));

    // Space on "Show hand_l_ik" hides the left hand: not drawn, not picked.
    let hand = control(&world, "hand_l_ik");
    let at = editor(&world).widget_position(hand).expect("widget");
    tab_to(&ctx, SIZE, "Show hand_l_ik", false, 80, |ui| {
        rig_graph_panel(ui, &mut world)
    });
    draw(&mut world, vec![key(Key::Space, Modifiers::NONE)]);
    draw(&mut world, vec![]);
    assert!(editor(&world).ui.is_hidden(hand));
    assert_eq!(editor(&world).ui.drawn, vec![1, 2]);
    let view = editor(&world).ui.view.expect("drawn");
    let p = view.to_screen(at);
    draw(&mut world, vec![pointer_move(p)]);
    draw(&mut world, vec![pointer_button(p, true)]);
    draw(&mut world, vec![pointer_move(p + egui::vec2(30.0, -30.0))]);
    draw(
        &mut world,
        vec![pointer_button(p + egui::vec2(30.0, -30.0), false)],
    );
    draw(&mut world, vec![]);
    assert_eq!(hash(&world), h0, "a hidden control is not picked");

    // Bind skeleton mode draws no controls; Both draws the shown ones again.
    tab_to(&ctx, SIZE, "Bind skeleton", false, 80, |ui| {
        rig_graph_panel(ui, &mut world)
    });
    draw(&mut world, vec![key(Key::Enter, Modifiers::NONE)]);
    draw(&mut world, vec![]);
    assert_eq!(editor(&world).ui.mode, panel::ViewMode::Bind);
    assert!(editor(&world).ui.drawn.is_empty());
    tab_to(&ctx, SIZE, "Both", false, 80, |ui| {
        rig_graph_panel(ui, &mut world)
    });
    draw(&mut world, vec![key(Key::Enter, Modifiers::NONE)]);
    draw(&mut world, vec![]);
    assert_eq!(editor(&world).ui.drawn, vec![1, 2]);
    assert_eq!(
        (hash(&world), depth(&world)),
        (h0, d0),
        "view state is not an edit"
    );

    // The chain list shows the document's chains.
    let update = frame(&ctx, SIZE, vec![], |ui| rig_graph_panel(ui, &mut world));
    // A label's text is its AccessKit value (a button's is its label): read both.
    let texts: Vec<String> = update
        .nodes
        .iter()
        .flat_map(|(_, node)| [node.label(), node.value()])
        .flatten()
        .map(str::to_string)
        .collect();
    assert!(
        texts.iter().any(|t| t.starts_with("ArmL: upperarm_l to hand_l")),
        "{texts:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Spec 104 § 4 and § 6: `mode` is meaningful on an `Fk` binding, and a mode switch is one
/// document field plus one undo entry. The pose hash stays put (spec 104 § 6). While the mode
/// is `Ik`, an FK turn does not run (spec 104 § 5.2). Undo restores `Fk` on the document and on
/// the compiled control, and a turn moves the pose again.
///
/// `CompiledRigGraph::set_mode` writes the new mode and then returns `ModeSwitch::Unchanged`
/// for an `Fk` binding switched to `Ik` (no chain target to seed). The panel treats that as
/// "nothing happened", so the document stays `Fk`, the undo stack stays empty, and the compiled
/// control stays `Ik`. Later pose-only undos do not recompile, so the chest stops turning while
/// the file still says `Fk`.
#[test]
fn an_fk_binding_mode_switch_is_recorded_on_the_document() {
    let (mut world, dir) = open_arm_rig("rig-graph-panel-fk-mode");
    let chest = control(&world, "chest_fk");
    let before = hash(&world);

    set_mode(&mut world, chest, ControlMode::Ik).expect("an Fk binding accepts a mode");

    let doc_mode = editor(&world).doc.as_ref().expect("doc").controls[chest].mode;
    let compiled_mode = editor(&world).compiled().expect("compiled").controls()[chest].mode;
    assert_eq!(
        doc_mode,
        ControlMode::Ik,
        "the document records the mode (spec 104 § 6)"
    );
    assert_eq!(
        compiled_mode, doc_mode,
        "the compiled control's mode matches the document"
    );
    assert_eq!(hash(&world), before, "the switch does not move the pose");
    assert_eq!(depth(&world), 1, "one mode switch, one undo entry");

    // FK runs only for an Fk-mode control. The turn is not an undo entry.
    let _ = nudge(&mut world, chest, Vec3::X);
    assert_eq!(
        hash(&world),
        before,
        "an FK turn does not run while the control's mode is Ik"
    );
    assert_eq!(depth(&world), 1, "an ignored turn is not an undo entry");

    assert!(crate::command::undo_world(&mut world), "undo the mode switch");
    assert_eq!(
        editor(&world).doc.as_ref().expect("doc").controls[chest].mode,
        ControlMode::Fk,
        "undo restores the document mode"
    );
    assert_eq!(
        editor(&world).compiled().expect("compiled").controls()[chest].mode,
        ControlMode::Fk,
        "undo restores the compiled mode (a pose-only restore must not leave it Ik)"
    );
    nudge(&mut world, chest, Vec3::X).expect("the chest turns again");
    assert_ne!(hash(&world), before, "Fk mode turns the chest");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Spec 104 § 5 step 5: with mirror follow on, the partner chain solves to the mirrored goal.
/// The partner is an IK effector, so its widget is the stored target
/// (`RigGraphEditor::widget_position`). That target has to become the mirrored goal. Leaving
/// the previous target in place draws the widget on the old goal and the next drag starts there,
/// while the arm is on the mirrored one.
#[test]
fn mirror_follow_puts_the_partner_widget_on_the_mirrored_goal() {
    let (mut world, dir) = open_arm_rig("rig-graph-panel-mirror-follow");
    let left = control(&world, "hand_l_ik");
    let right = control(&world, "hand_r_ik");

    let right_at = editor(&world).widget_position(right).expect("right widget");
    let parked = right_at + Vec3::new(0.0, 0.18, -0.12);
    move_control(&mut world, right, parked).expect("park the right hand");
    assert_eq!(editor(&world).widget_position(right), Some(parked));

    world.resource_mut::<RigGraphEditor>().mirror_follow = true;
    let left_at = editor(&world).widget_position(left).expect("left widget");
    let left_target = left_at + Vec3::new(0.04, 0.08, 0.02);
    move_control(&mut world, left, left_target).expect("move the left hand with mirror follow");
    assert_eq!(
        editor(&world).widget_position(left),
        Some(left_target),
        "the moved control's widget is its target"
    );

    let mirrored = MirrorAxis::X.reflect_translation(left_target);
    let widget = editor(&world).widget_position(right).expect("right widget");
    let widget_gap = widget.distance(mirrored);
    assert!(
        widget_gap < 1e-4,
        "the partner widget sits on the mirrored goal {mirrored:?}, not the parked target {parked:?}: widget {widget:?} (gap {widget_gap} m)"
    );
    let joint_gap = joint_world(&world, "hand_r").distance(mirrored);
    assert!(
        joint_gap < 1e-3,
        "mirror follow solves the partner chain to that goal: {joint_gap} m"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mirror_follow_drag_undo_redo_restores_both_widgets() {
    let (mut world, dir) = open_arm_rig("rig-graph-mirror-undo");
    let left = control(&world, "hand_l_ik");
    let right = control(&world, "hand_r_ik");
    let parked = Vec3::new(-0.2, 1.2, -0.12);
    move_control(&mut world, right, parked).expect("park");
    let before = hash(&world);
    let left_before = editor(&world).widget_position(left);
    let d0 = depth(&world);
    world.resource_mut::<RigGraphEditor>().mirror_follow = true;
    assert!(world.resource_mut::<RigGraphEditor>().begin_drag(left));
    // Deliberately unreachable: the widget must retain the goal, not the best-effort tip.
    let goal = Vec3::new(3.0, 2.0, 0.3);
    world.resource_mut::<RigGraphEditor>().drag_to(goal * 0.5);
    world.resource_mut::<RigGraphEditor>().drag_to(goal);
    end_drag(&mut world);
    assert_eq!(depth(&world), d0 + 1);
    let mirrored = MirrorAxis::X.reflect_translation(goal);
    assert_eq!(editor(&world).widget_position(right), Some(mirrored));
    let after = hash(&world);
    assert!(crate::command::undo_world(&mut world));
    assert_eq!(hash(&world), before);
    assert_eq!(editor(&world).widget_position(right), Some(parked));
    assert_eq!(editor(&world).widget_position(left), left_before);
    assert!(crate::command::redo_world(&mut world));
    assert_eq!(hash(&world), after);
    assert_eq!(editor(&world).widget_position(right), Some(mirrored));
    assert!(world.resource_mut::<RigGraphEditor>().begin_drag(right));
    assert_eq!(editor(&world).drag.as_ref().expect("next drag").start, mirrored);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn fk_binding_mode_redo_save_and_repeated_switch_stay_in_sync() {
    let (mut world, dir) = open_arm_rig("rig-graph-mode-redo");
    let chest = control(&world, "chest_fk");
    set_mode(&mut world, chest, ControlMode::Ik).expect("switch");
    set_mode(&mut world, chest, ControlMode::Ik).expect("same mode");
    assert_eq!(depth(&world), 1);
    assert!(crate::command::undo_world(&mut world));
    assert!(crate::command::redo_world(&mut world));
    assert_eq!(
        editor(&world).compiled().expect("compiled").controls()[chest].mode,
        ControlMode::Ik
    );
    let text = editor(&world)
        .doc
        .as_ref()
        .expect("doc")
        .to_ron_string()
        .expect("save");
    let loaded = RigGraphDocument::from_ron_str(&text).expect("reload");
    assert_eq!(loaded.controls[chest].mode, ControlMode::Ik);
    set_mode(&mut world, chest, ControlMode::Fk).expect("back");
    assert_eq!(depth(&world), 2);
    let _ = std::fs::remove_dir_all(&dir);
}
