// SPDX-License-Identifier: MPL-2.0
//! Spec 104 § 12.5 acceptance for the `riggraph.*` agent methods (ADR-10790): every call goes
//! through the agent dispatcher (`regia_agent::call_local`) with the editor's methods installed,
//! exactly as a client's request does.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use regia_agent::protocol::{METHOD_NOT_FOUND, RpcError};
use regia_agent::{AgentConfig, AgentPermissions, LocalReply, call_local};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use super::agent::RIGGRAPH_ERROR_CODES;
use crate::command::UndoStack;

/// The demo biped's arms: two two-bone chains with IK hand effectors, an FK chest control, a
/// left/right mirror (hand-written, not the editor's writer).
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

/// A world with the editor's agent methods installed, rooted at `root`.
fn agent_world(root: &Path) -> World {
    let mut world = World::new();
    world.insert_resource(regia_agent::AgentSettings {
        project_dir: Some(root.to_path_buf()),
    });
    world.insert_resource(AgentPermissions {
        config: AgentConfig::default(),
        source: None,
    });
    world.init_resource::<UndoStack>();
    // The dispatcher stamps provenance records with the frame count.
    world.init_resource::<regia_app::prelude::Time>();
    crate::agent_ext::install(&mut world);
    world
}

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, RpcError> {
    match call_local(world, method, params, Some("riggraph-test")) {
        LocalReply::Done(result) => result,
        LocalReply::Pending(_) => panic!("{method} answers at once"),
    }
}

fn ok(world: &mut World, method: &str, params: Value) -> Value {
    call(world, method, params.clone()).unwrap_or_else(|e| panic!("{method} {params}: {e:?}"))
}

/// The `data.reason` of a refused call.
fn reason(world: &mut World, method: &str, params: Value) -> String {
    match call(world, method, params.clone()) {
        Ok(v) => panic!("{method} {params} should be refused, answered {v}"),
        Err(e) => e
            .data
            .as_ref()
            .and_then(|d| d.get("reason"))
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("{method}: no data.reason in {e:?}"))
            .to_string(),
    }
}

/// Writes `text` as `<dir>/<name>` atomically (temporary file, then rename).
fn write_rig(dir: &Path, name: &str, text: &str) -> PathBuf {
    let path = dir.join(name);
    let tmp = dir.join(format!("{name}.tmp"));
    std::fs::write(&tmp, text).expect("write the temporary rig");
    std::fs::rename(&tmp, &path).expect("rename the rig into place");
    path
}

fn path_text(path: &Path) -> String {
    path.display().to_string()
}

fn control<'a>(state: &'a Value, name: &str) -> &'a Value {
    state["controls"]
        .as_array()
        .and_then(|list| list.iter().find(|c| c["name"] == name))
        .unwrap_or_else(|| panic!("no control {name} in {state}"))
}

fn pose_hash(world: &mut World) -> String {
    ok(world, "riggraph.state", json!({}))["pose_hash"]
        .as_str()
        .expect("a pose hash")
        .to_string()
}

#[test]
fn riggraph_open_get_edit_round_trip() {
    let dir = regia_test_utils::unique_temp_dir("riggraph-round-trip");
    let mut world = agent_world(&dir);
    let file = write_rig(&dir, "arms.riggraph.ron", ARM_RIG);

    let opened = ok(&mut world, "riggraph.open", json!({ "path": path_text(&file) }));
    assert_eq!(opened["valid"], true, "{opened}");
    assert_eq!(opened["counts"]["controls"], 3, "{opened}");
    assert_eq!(opened["dirty"], false);

    // Read a control.
    let state = ok(&mut world, "riggraph.state", json!({}));
    let hand = control(&state, "hand_l_ik");
    assert_eq!(hand["size"], json!(0.06_f32));
    assert_eq!(hand["mode"], "Ik");
    assert_eq!(hand["binding"], json!({ "IkEffector": { "chain": "ArmL" } }));

    // Write it.
    let depth = world.resource::<UndoStack>().undo_depth();
    ok(
        &mut world,
        "riggraph.control",
        json!({ "op": "set", "name": "hand_l_ik", "fields": { "size": 0.125, "shape": "Sphere" } }),
    );
    assert_eq!(
        world.resource::<UndoStack>().undo_depth(),
        depth + 1,
        "one undo entry per edit"
    );

    // Read it back, in the session and from the file.
    let state = ok(&mut world, "riggraph.state", json!({}));
    assert_eq!(control(&state, "hand_l_ik")["size"], json!(0.125));
    assert_eq!(control(&state, "hand_l_ik")["shape"], "Sphere");
    assert_eq!(state["dirty"], true);
    let saved = ok(&mut world, "riggraph.save", json!({}));
    assert_eq!(saved["dirty"], false, "{saved}");
    let first = std::fs::read(&file).expect("read the saved rig");
    ok(&mut world, "riggraph.open", json!({ "path": path_text(&file) }));
    let state = ok(&mut world, "riggraph.state", json!({}));
    assert_eq!(control(&state, "hand_l_ik")["size"], json!(0.125));
    assert_eq!(control(&state, "hand_l_ik")["shape"], "Sphere");
    // An unchanged document re-saves byte for byte.
    ok(&mut world, "riggraph.save", json!({}));
    assert_eq!(std::fs::read(&file).expect("read again"), first);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn riggraph_unknown_method_is_rejected() {
    let dir = regia_test_utils::unique_temp_dir("riggraph-unknown");
    let mut world = agent_world(&dir);
    let file = write_rig(&dir, "arms.riggraph.ron", ARM_RIG);
    // The draft prefix (ADR-10625 point 2), spelled from its words so the old name stays out of
    // the tree, and the editor-prefixed spellings spec 104 forbids: none is registered.
    let draft = ["control", "rig"].concat();
    let refused = [
        format!("{draft}.open"),
        format!("{draft}.state"),
        "control_rig.open".to_string(),
        "editor.rig_open".to_string(),
        "editor.rig_graph_open".to_string(),
        "editor.riggraph_open".to_string(),
    ];
    for method in &refused {
        let error = call(&mut world, method, json!({ "path": path_text(&file) }))
            .expect_err("an unregistered method is refused");
        assert_eq!(error.code, METHOD_NOT_FOUND, "{method}: {error:?}");
    }
    assert!(
        world
            .get_resource::<super::RigGraphEditor>()
            .is_none_or(|e| !e.is_open()),
        "nothing opened the rig"
    );
    // No `editor.rig_*` method is registered at all; the `riggraph.*` set is.
    let extension = world.resource::<regia_agent::extension::AgentExtension>().clone();
    let names = extension.method_names();
    assert!(
        !names.iter().any(|n| n.starts_with("editor.rig_")),
        "no editor.rig_* method"
    );
    for method in [
        "riggraph.open",
        "riggraph.state",
        "riggraph.control",
        "riggraph.chain",
        "riggraph.constraint",
        "riggraph.mirror",
        "riggraph.pose",
        "riggraph.solve",
        "riggraph.save",
        "riggraph.viewport",
        "riggraph.pick",
        "riggraph.key",
        "riggraph.gesture",
    ] {
        assert!(names.contains(&method), "{method} is registered");
    }
    ok(&mut world, "riggraph.open", json!({ "path": path_text(&file) }));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Spec 104 § 12.5: build the biped's arm chains and spine and pose them through `riggraph.*`
/// only (open → chain → control → solve → mirror → preset → save), then re-open the file and read
/// the same state.
#[test]
fn riggraph_builds_and_poses_a_rig_end_to_end() {
    let dir = regia_test_utils::unique_temp_dir("riggraph-e2e");
    let mut world = agent_world(&dir);
    let file = dir.join("biped.riggraph.ron");
    let opened = ok(
        &mut world,
        "riggraph.open",
        json!({ "create": true, "path": path_text(&file), "rig": "demo" }),
    );
    let bind = opened["pose_hash"].as_str().expect("hash").to_string();
    // Start from an empty document: remove what New put there.
    for name in ["hand_l_ik", "hand_r_ik", "chest_fk"] {
        ok(
            &mut world,
            "riggraph.control",
            json!({ "op": "remove", "name": name }),
        );
    }
    for name in ["ArmL", "ArmR"] {
        ok(
            &mut world,
            "riggraph.chain",
            json!({ "op": "remove", "name": name }),
        );
    }
    ok(&mut world, "riggraph.mirror", json!({ "clear": true }));

    // Chains.
    for (name, root, tip, solver) in [
        ("ArmL", "upperarm_l", "hand_l", "two_bone"),
        ("ArmR", "upperarm_r", "hand_r", "two_bone"),
        ("Spine", "pelvis", "chest", "fabrik"),
    ] {
        ok(
            &mut world,
            "riggraph.chain",
            json!({ "op": "add", "name": name, "root": root, "tip": tip, "solver": solver }),
        );
    }
    ok(
        &mut world,
        "riggraph.chain",
        json!({ "op": "set", "name": "Spine", "iterations": 24, "tolerance": 0.0005 }),
    );
    // Controls.
    let offset =
        json!({ "translation": [0.0, 0.0, 0.0], "rotation": [0.0, 0.0, 0.0, 1.0], "scale": [1.0, 1.0, 1.0] });
    for (name, joint, chain) in [
        ("hand_l_ik", "hand_l", "ArmL"),
        ("hand_r_ik", "hand_r", "ArmR"),
        ("chest_ik", "chest", "Spine"),
    ] {
        ok(
            &mut world,
            "riggraph.control",
            json!({ "op": "add", "name": name, "control": {
                "space": { "Joint": { "joint": joint, "offset": offset } },
                "binding": { "IkEffector": { "chain": chain } },
            } }),
        );
    }
    let mirror = ok(
        &mut world,
        "riggraph.mirror",
        json!({ "axis": "x", "pairs": [["_l", "_r"]] }),
    );
    assert_eq!(mirror["valid"], true, "{mirror}");
    ok(
        &mut world,
        "riggraph.constraint",
        json!({ "op": "add", "name": "chest_follow", "on": "chest_ik", "kind": "orient", "target": "hand_l_ik", "enabled": false }),
    );

    // Solve: the left hand reaches, the right arm follows the mirrored goal.
    let state = ok(&mut world, "riggraph.state", json!({}));
    let at = control(&state, "hand_l_ik")["position"].clone();
    let target = [
        at[0].as_f64().expect("x") as f32 + 0.05,
        at[1].as_f64().expect("y") as f32 + 0.15,
        at[2].as_f64().expect("z") as f32 - 0.1,
    ];
    let solved = ok(
        &mut world,
        "riggraph.solve",
        json!({ "control": "hand_l_ik", "translation": target, "steps": 4, "mirror_follow": true }),
    );
    assert_eq!(solved["steps"], 4);
    assert!(
        solved["residual_m"].as_f64().expect("a residual") < 1e-3,
        "within 1 mm: {solved}"
    );
    assert_eq!(solved["mirrored_chains"], json!(["ArmR"]), "{solved}");
    let moved: BTreeSet<&str> = solved["moved"]
        .as_array()
        .expect("moved")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        moved.contains("upperarm_l") && moved.contains("upperarm_r"),
        "{solved}"
    );
    assert!(!moved.contains("spine"), "the spine stays: {solved}");
    let posed = solved["pose_hash"].as_str().expect("hash").to_string();
    assert_ne!(posed, bind);

    // The same solve replayed gives the same bits.
    ok(&mut world, "editor.undo", json!({}));
    assert_eq!(pose_hash(&mut world), bind, "undo returns the bind pose");
    let again = ok(
        &mut world,
        "riggraph.solve",
        json!({ "control": "hand_l_ik", "translation": target, "steps": 4 }),
    );
    assert_eq!(again["pose_hash"], posed, "deterministic");

    // Turn the head (mirror-follow left the pose symmetric), mirror, then a preset.
    let turned = ok(
        &mut world,
        "riggraph.pose",
        json!({ "op": "set", "joint": "head", "rotation": [0.0, 0.3826834, 0.0, 0.9238795] }),
    );
    let posed = turned["pose_hash"].as_str().expect("hash").to_string();
    let mirrored = ok(&mut world, "riggraph.pose", json!({ "op": "mirror" }));
    assert_ne!(mirrored["pose_hash"], posed);
    ok(&mut world, "riggraph.pose", json!({ "op": "mirror" }));
    assert_eq!(pose_hash(&mut world), posed, "mirror twice is the identity");
    ok(
        &mut world,
        "riggraph.pose",
        json!({ "op": "preset", "preset": "save", "name": "reach" }),
    );
    ok(
        &mut world,
        "riggraph.pose",
        json!({ "op": "preset", "preset": "rename", "name": "reach", "to": "reach_up" }),
    );
    let got = ok(
        &mut world,
        "riggraph.pose",
        json!({ "op": "get", "joints": ["hand_l", "hand_r"] }),
    );
    assert_eq!(got["joints"].as_array().map(Vec::len), Some(2), "{got}");
    assert_eq!(got["joints"][0]["name"], "hand_l");
    let before_save = ok(&mut world, "riggraph.state", json!({}));
    let saved = ok(&mut world, "riggraph.save", json!({}));
    assert_eq!(saved["path"], path_text(&file));

    // Re-open: the same document, the working pose back at bind, the preset restores the pose.
    ok(
        &mut world,
        "riggraph.open",
        json!({ "path": path_text(&file), "rig": "demo" }),
    );
    let reopened = ok(&mut world, "riggraph.state", json!({}));
    for key in ["controls", "chains", "constraints", "presets", "mirror"] {
        let strip = |v: &Value| {
            let mut v = v.clone();
            if let Some(list) = v.as_array_mut() {
                for item in list {
                    if let Some(map) = item.as_object_mut() {
                        map.remove("target");
                        map.remove("position");
                    }
                }
            }
            v
        };
        assert_eq!(
            strip(&reopened[key]),
            strip(&before_save[key]),
            "{key} survives the file"
        );
    }
    assert_eq!(reopened["pose_hash"], bind);
    let applied = ok(
        &mut world,
        "riggraph.pose",
        json!({ "op": "preset", "preset": "apply", "name": "reach_up" }),
    );
    assert_eq!(applied["pose_hash"], posed, "the preset holds the posed bits");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Every error code of the page fires once through the dispatcher.
#[test]
fn riggraph_error_codes_fire_through_the_dispatcher() {
    let dir = regia_test_utils::unique_temp_dir("riggraph-errors");
    let mut world = agent_world(&dir);
    let mut seen = BTreeSet::new();
    let mut expect = |world: &mut World, code: &str, method: &str, params: Value| {
        assert_eq!(reason(world, method, params.clone()), code, "{method} {params}");
        seen.insert(code.to_string());
    };

    expect(&mut world, "rig_not_open", "riggraph.state", json!({}));
    let bad = write_rig(&dir, "bad.riggraph.ron", "(format_version: 1, nonsense: 3)");
    expect(
        &mut world,
        "invalid_document",
        "riggraph.open",
        json!({ "path": path_text(&bad) }),
    );
    expect(
        &mut world,
        "bad_path",
        "riggraph.open",
        json!({ "path": path_text(&dir.join("arms.txt")) }),
    );
    expect(
        &mut world,
        "open_failed",
        "riggraph.open",
        json!({ "path": path_text(&dir.join("missing.riggraph.ron")) }),
    );
    expect(
        &mut world,
        "path_outside_project",
        "riggraph.open",
        json!({ "path": "../outside.riggraph.ron" }),
    );

    let file = write_rig(&dir, "arms.riggraph.ron", ARM_RIG);
    ok(&mut world, "riggraph.open", json!({ "path": path_text(&file) }));
    let fk = json!({ "Joint": { "joint": "chest", "offset": { "translation": [0.0, 0.0, 0.0], "rotation": [0.0, 0.0, 0.0, 1.0], "scale": [1.0, 1.0, 1.0] } } });
    expect(
        &mut world,
        "duplicate_control",
        "riggraph.control",
        json!({ "op": "add", "name": "chest_fk", "control": { "space": fk, "binding": { "Fk": { "joint": "chest" } } } }),
    );
    expect(
        &mut world,
        "duplicate_chain",
        "riggraph.chain",
        json!({ "op": "add", "name": "ArmL", "root": "upperarm_l", "tip": "forearm_l", "solver": "fabrik" }),
    );
    expect(
        &mut world,
        "duplicate_chain_span",
        "riggraph.chain",
        json!({ "op": "add", "name": "ArmL2", "root": "upperarm_l", "tip": "hand_l", "solver": "ccd" }),
    );
    expect(
        &mut world,
        "duplicate_binding",
        "riggraph.control",
        json!({ "op": "add", "name": "hand_l_ik2", "control": { "space": fk, "binding": { "IkEffector": { "chain": "ArmL" } } } }),
    );
    expect(
        &mut world,
        "unknown_chain",
        "riggraph.control",
        json!({ "op": "add", "name": "foot_ik", "control": { "space": fk, "binding": { "IkEffector": { "chain": "LegL" } } } }),
    );
    ok(
        &mut world,
        "riggraph.constraint",
        json!({ "op": "add", "name": "c1", "on": "hand_l_ik", "kind": "point", "target": "hand_r_ik" }),
    );
    expect(
        &mut world,
        "duplicate_constraint",
        "riggraph.constraint",
        json!({ "op": "add", "name": "c1", "on": "chest_fk", "kind": "orient", "target": "hand_r_ik" }),
    );
    expect(
        &mut world,
        "cyclic_constraint",
        "riggraph.constraint",
        json!({ "op": "add", "name": "c2", "on": "hand_r_ik", "kind": "point", "target": "hand_l_ik" }),
    );
    expect(
        &mut world,
        "unknown_constraint",
        "riggraph.constraint",
        json!({ "op": "remove", "name": "c9" }),
    );
    expect(
        &mut world,
        "unknown_control",
        "riggraph.solve",
        json!({ "control": "nope", "translation": [0.0, 1.0, 0.0] }),
    );
    expect(
        &mut world,
        "unknown_joint",
        "riggraph.chain",
        json!({ "op": "add", "name": "Tail", "root": "pelvis", "tip": "tail_03", "solver": "fabrik" }),
    );
    expect(
        &mut world,
        "chain_not_a_chain",
        "riggraph.chain",
        json!({ "op": "add", "name": "Back", "root": "hand_l", "tip": "upperarm_l", "solver": "fabrik" }),
    );
    expect(
        &mut world,
        "chain_not_two_bone",
        "riggraph.chain",
        json!({ "op": "add", "name": "Neck", "root": "pelvis", "tip": "head", "solver": "two_bone" }),
    );
    expect(
        &mut world,
        "bad_setting",
        "riggraph.solve",
        json!({ "control": "hand_l_ik", "translation": [0.0, 1.0, 0.0], "steps": 0 }),
    );
    expect(
        &mut world,
        "unknown_clip",
        "riggraph.pose",
        json!({ "op": "clip", "clip": "no_such_clip", "time": 0.5 }),
    );
    ok(
        &mut world,
        "riggraph.pose",
        json!({ "op": "preset", "preset": "save", "name": "rest" }),
    );
    expect(
        &mut world,
        "duplicate_pose",
        "riggraph.pose",
        json!({ "op": "preset", "preset": "save", "name": "rest" }),
    );
    expect(
        &mut world,
        "unknown_preset",
        "riggraph.pose",
        json!({ "op": "preset", "preset": "apply", "name": "missing" }),
    );
    let taken = dir.join("taken.riggraph.ron");
    std::fs::create_dir_all(&taken).expect("a directory where the file would go");
    expect(
        &mut world,
        "save_failed",
        "riggraph.save",
        json!({ "path": path_text(&taken) }),
    );

    // solve_diverged: an FK root control that may translate, moved 5 m in one step; the pose is
    // left as it was, and ten steps of 0.5 m pass.
    let root_space = json!({ "World": { "translation": [0.0, 0.0, 0.0], "rotation": [0.0, 0.0, 0.0, 1.0], "scale": [1.0, 1.0, 1.0] } });
    ok(
        &mut world,
        "riggraph.control",
        json!({ "op": "add", "name": "root_fk", "control": { "space": root_space, "binding": { "Fk": { "joint": "root", "translate": true } } } }),
    );
    let before = pose_hash(&mut world);
    let depth = world.resource::<UndoStack>().undo_depth();
    expect(
        &mut world,
        "solve_diverged",
        "riggraph.solve",
        json!({ "control": "root_fk", "translation": [5.0, 0.0, 0.0], "rotation": [0.0, 0.0, 0.0, 1.0] }),
    );
    assert_eq!(pose_hash(&mut world), before, "a diverged solve changes nothing");
    assert_eq!(world.resource::<UndoStack>().undo_depth(), depth);
    let stepped = ok(
        &mut world,
        "riggraph.solve",
        json!({ "control": "root_fk", "translation": [5.0, 0.0, 0.0], "rotation": [0.0, 0.0, 0.0, 1.0], "steps": 10 }),
    );
    assert_ne!(stepped["pose_hash"], json!(before));

    // bad_mirror: the pose mirror of a document without a mirror setup.
    ok(&mut world, "riggraph.mirror", json!({ "clear": true }));
    expect(
        &mut world,
        "bad_mirror",
        "riggraph.pose",
        json!({ "op": "mirror" }),
    );

    // no_rig: keying needs the Animation editor's preview rig, whose clips are keyed.
    expect(
        &mut world,
        "no_rig",
        "riggraph.key",
        json!({ "clip": "Walk", "time": 0.0 }),
    );
    // rig_mismatch: the preview rig is not the rig the document was opened on.
    let mut other = crate::anim::PreviewRig::demo();
    let mut renamed = (*other.skeleton).clone();
    renamed.joint_names[0] = "other_root".into();
    other.skeleton = std::sync::Arc::new(renamed);
    let mut anim = crate::anim::AnimEditor::default();
    anim.set_rig(other, None).expect("the preview rig loads");
    world.insert_resource(anim);
    expect(
        &mut world,
        "rig_mismatch",
        "riggraph.key",
        json!({ "clip": "Walk", "time": 0.0 }),
    );
    world.remove_resource::<crate::anim::AnimEditor>();

    let all: BTreeSet<String> = RIGGRAPH_ERROR_CODES.iter().map(|c| (*c).to_string()).collect();
    assert_eq!(seen, all, "every documented code fires once");
    for code in RIGGRAPH_ERROR_CODES {
        assert!(
            code.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'),
            "{code} is lowercase ascii"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// `editor.undo` reverts each edit class: a control, a chain, a constraint, the mirror setup, a
/// joint write, a solve, a mode switch over a list (one entry, pose hash unchanged), a preset.
#[test]
fn riggraph_undo_reverts_each_edit_class() {
    let dir = regia_test_utils::unique_temp_dir("riggraph-undo");
    let mut world = agent_world(&dir);
    let file = write_rig(&dir, "arms.riggraph.ron", ARM_RIG);
    ok(&mut world, "riggraph.open", json!({ "path": path_text(&file) }));
    let snapshot = |world: &mut World| {
        let s = ok(world, "riggraph.state", json!({}));
        json!([
            s["controls"],
            s["chains"],
            s["constraints"],
            s["mirror"],
            s["presets"],
            s["pose_hash"]
        ])
    };
    let edits = [
        (
            "riggraph.control",
            json!({ "op": "rename", "name": "chest_fk", "to": "torso_fk" }),
        ),
        (
            "riggraph.chain",
            json!({ "op": "set", "name": "ArmL", "solver": "fabrik", "iterations": 12 }),
        ),
        (
            "riggraph.constraint",
            json!({ "op": "add", "name": "aim", "on": "chest_fk", "kind": "aim", "target": "hand_l_ik", "weight": 0.5 }),
        ),
        ("riggraph.mirror", json!({ "clear": true })),
        (
            "riggraph.pose",
            json!({ "op": "set", "joint": "head", "rotation": [0.0, 0.3826834, 0.0, 0.9238795] }),
        ),
        (
            "riggraph.solve",
            json!({ "control": "chest_fk", "rotation": [0.0, 0.0, 0.0998334, 0.9950042] }),
        ),
        (
            "riggraph.pose",
            json!({ "op": "preset", "preset": "save", "name": "p" }),
        ),
    ];
    for (method, params) in edits {
        let before = snapshot(&mut world);
        let depth = world.resource::<UndoStack>().undo_depth();
        ok(&mut world, method, params.clone());
        assert_eq!(
            world.resource::<UndoStack>().undo_depth(),
            depth + 1,
            "{method} {params}: one entry"
        );
        assert_ne!(
            snapshot(&mut world),
            before,
            "{method} {params} changed something"
        );
        ok(&mut world, "editor.undo", json!({}));
        assert_eq!(snapshot(&mut world), before, "undo reverts {method} {params}");
    }

    // A mode switch over a list: one entry, the pose hash unchanged, undo restores the modes.
    let hash = pose_hash(&mut world);
    let depth = world.resource::<UndoStack>().undo_depth();
    let switched = ok(
        &mut world,
        "riggraph.control",
        json!({ "op": "mode", "controls": ["hand_l_ik", "hand_r_ik"], "mode": "fk" }),
    );
    assert_eq!(world.resource::<UndoStack>().undo_depth(), depth + 1);
    assert_eq!(switched["pose_hash"], json!(hash), "no pop");
    assert_eq!(control(&switched, "hand_l_ik")["mode"], "Fk");
    assert_eq!(control(&switched, "hand_r_ik")["mode"], "Fk");
    ok(&mut world, "editor.undo", json!({}));
    let state = ok(&mut world, "riggraph.state", json!({}));
    assert_eq!(control(&state, "hand_l_ik")["mode"], "Ik");
    assert_eq!(control(&state, "hand_r_ik")["mode"], "Ik");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Builds a one-clip Anim Graph (the demo biped's Walk, driven by a `Speed` parameter) in the
/// Animation editor through its own agent methods.
fn walk_graph(world: &mut World) {
    ok(world, "editor.anim_open", json!({ "create": true }));
    ok(world, "editor.anim_param", json!({ "name": "Speed" }));
    let node = ok(
        world,
        "editor.anim_add_node",
        json!({ "kind": "clip", "data": { "clip": "Walk", "speed": 1.0 } }),
    )["node"]
        .as_u64()
        .expect("node id");
    ok(world, "editor.anim_connect", json!({ "child": node }));
}

/// Spec 104 § 12.5: `riggraph.pose { op: "graph" }` with the preview graph's params and steps
/// seeds a working pose whose hash equals the Anim Graph preview's evaluated pose for the same
/// inputs (preview speed 1.0; the speed slider does not scale a seed and keeps its value).
#[test]
fn riggraph_graph_seed_matches_the_anim_graph_preview() {
    let dir = regia_test_utils::unique_temp_dir("riggraph-graph-seed");
    let inputs = json!({ "Speed": 1.0 });

    // The oracle: a world that never saw the Rig Graph, preview at speed 1.0.
    let mut oracle = agent_world(&dir);
    walk_graph(&mut oracle);
    let preview = ok(
        &mut oracle,
        "editor.anim_preview",
        json!({ "params": inputs, "advance": 0.4, "speed": 1.0 }),
    );
    assert!(preview["error"].is_null(), "{preview}");
    let want = format!(
        "{:016x}",
        regia_animation::rig_graph::pose_hash(&oracle.resource::<crate::anim::AnimEditor>().preview.pose)
    );

    let mut world = agent_world(&dir);
    walk_graph(&mut world);
    // The slider at half speed must not change the seed, and keeps its value.
    ok(&mut world, "editor.anim_preview", json!({ "speed": 0.5 }));
    let file = write_rig(&dir, "arms.riggraph.ron", ARM_RIG);
    let opened = ok(&mut world, "riggraph.open", json!({ "path": path_text(&file) }));
    let depth = world.resource::<UndoStack>().undo_depth();
    let seeded = ok(
        &mut world,
        "riggraph.pose",
        json!({ "op": "graph", "params": inputs, "advance": 0.4 }),
    );
    assert_eq!(seeded["pose_hash"], json!(want), "the seed is the preview's pose");
    assert_ne!(seeded["pose_hash"], opened["pose_hash"], "Walk moved the rig");
    assert_eq!(world.resource::<UndoStack>().undo_depth(), depth + 1);
    assert_eq!(
        world.resource::<crate::anim::AnimEditor>().preview.speed,
        0.5,
        "the speed slider keeps its value"
    );
    ok(&mut world, "editor.undo", json!({}));
    assert_eq!(pose_hash(&mut world), opened["pose_hash"].as_str().expect("hash"));
    let _ = std::fs::remove_dir_all(&dir);
}

fn revision(world: &World) -> u64 {
    world.resource::<super::RigGraphEditor>().revision
}

/// ADR-10790 point 5 and the book: a `solve_diverged` refusal restores the state. The pose hash
/// and the undo depth already stay put; the revision, the Mirror follow toggle and the panel's
/// last residual (drawn from `editor.report`) must stay put too.
#[test]
fn riggraph_diverged_solve_restores_revision_mirror_follow_and_report() {
    let dir = regia_test_utils::unique_temp_dir("riggraph-diverge-restore");
    let mut world = agent_world(&dir);
    let file = write_rig(&dir, "arms.riggraph.ron", ARM_RIG);
    ok(&mut world, "riggraph.open", json!({ "path": path_text(&file) }));

    let root_space = json!({
        "World": {
            "translation": [0.0, 0.0, 0.0],
            "rotation": [0.0, 0.0, 0.0, 1.0],
            "scale": [1.0, 1.0, 1.0]
        }
    });
    ok(
        &mut world,
        "riggraph.control",
        json!({
            "op": "add",
            "name": "root_fk",
            "control": {
                "space": root_space,
                "binding": { "Fk": { "joint": "root", "translate": true } }
            }
        }),
    );

    // A small IK solve leaves a chain residual on the panel and a pose the refusal must keep.
    let at = control(&ok(&mut world, "riggraph.state", json!({})), "hand_l_ik")["position"].clone();
    let target = [
        at[0].as_f64().expect("x") as f32 + 0.05,
        at[1].as_f64().expect("y") as f32 + 0.15,
        at[2].as_f64().expect("z") as f32 - 0.1,
    ];
    ok(
        &mut world,
        "riggraph.solve",
        json!({ "control": "hand_l_ik", "translation": target, "steps": 4 }),
    );

    let before_rev = revision(&world);
    let before_follow = world.resource::<super::RigGraphEditor>().mirror_follow;
    let before_report = world.resource::<super::RigGraphEditor>().report.clone();
    let before_hash = pose_hash(&mut world);
    let before_depth = world.resource::<UndoStack>().undo_depth();
    assert!(
        !before_report.residuals.is_empty(),
        "the IK solve should have left a residual for the panel to show"
    );
    assert!(!before_follow, "Mirror follow starts off");

    assert_eq!(
        reason(
            &mut world,
            "riggraph.solve",
            json!({
                "control": "root_fk",
                "translation": [5.0, 0.0, 0.0],
                "rotation": [0.0, 0.0, 0.0, 1.0],
                "mirror_follow": true
            }),
        ),
        "solve_diverged"
    );

    let mut problems = Vec::new();
    if revision(&world) != before_rev {
        problems.push(format!("revision {} -> {}", before_rev, revision(&world)));
    }
    if world.resource::<super::RigGraphEditor>().mirror_follow != before_follow {
        problems.push("mirror_follow changed".to_string());
    }
    if world.resource::<super::RigGraphEditor>().report != before_report {
        problems.push("solve report changed (the panel's last residual)".to_string());
    }
    if pose_hash(&mut world) != before_hash {
        problems.push("pose hash changed".to_string());
    }
    if world.resource::<UndoStack>().undo_depth() != before_depth {
        problems.push("undo depth changed".to_string());
    }
    assert!(
        problems.is_empty(),
        "a refused solve_diverged must restore the state (ADR-10790 point 5): {problems:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `riggraph.open { create: true }` with no path starts a document that has nowhere to save.
/// The panel's Save button writes whatever the path field shows, so the field must not keep the
/// file that was open before.
#[test]
fn riggraph_create_without_path_clears_the_panel_path() {
    let dir = regia_test_utils::unique_temp_dir("riggraph-create-path");
    let mut world = agent_world(&dir);
    let file = write_rig(&dir, "arms.riggraph.ron", ARM_RIG);
    let before = std::fs::read(&file).expect("the file before create");
    ok(&mut world, "riggraph.open", json!({ "path": path_text(&file) }));
    assert!(
        !world.resource::<super::RigGraphEditor>().ui.path.is_empty(),
        "opening a file fills the panel path field"
    );

    ok(&mut world, "riggraph.open", json!({ "create": true }));
    let state = ok(&mut world, "riggraph.state", json!({}));
    assert!(
        state["path"].is_null(),
        "a new document has no save path: {state}"
    );
    let field = world.resource::<super::RigGraphEditor>().ui.path.clone();
    assert!(
        field.is_empty(),
        "panel path field {field:?} still names the previous file while the document path is null; \
         the panel Save button writes that field and would overwrite {file:?}"
    );
    assert_eq!(
        std::fs::read(&file).expect("the file after create"),
        before,
        "create does not write the previous file"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A call that writes nothing is not a change: `revision` stays, and no undo entry appears.
/// `riggraph.pose { op: "set" }` with only a joint, and `riggraph.chain { op: "set" }` with only
/// a name, both take that path today and still bump `revision`.
#[test]
fn riggraph_noop_writes_leave_revision_and_undo() {
    let dir = regia_test_utils::unique_temp_dir("riggraph-noop");
    let mut world = agent_world(&dir);
    let file = write_rig(&dir, "arms.riggraph.ron", ARM_RIG);
    ok(&mut world, "riggraph.open", json!({ "path": path_text(&file) }));

    let mut problems = Vec::new();
    for (what, method, params) in [
        (
            "pose set with no translation, rotation or scale",
            "riggraph.pose",
            json!({ "op": "set", "joint": "head" }),
        ),
        (
            "chain set with no fields",
            "riggraph.chain",
            json!({ "op": "set", "name": "ArmL" }),
        ),
    ] {
        let rev = revision(&world);
        let depth = world.resource::<UndoStack>().undo_depth();
        let hash = pose_hash(&mut world);
        ok(&mut world, method, params);
        if revision(&world) != rev || world.resource::<UndoStack>().undo_depth() != depth {
            problems.push(format!(
                "{what}: revision {rev} -> {}, undo {depth} -> {}",
                revision(&world),
                world.resource::<UndoStack>().undo_depth()
            ));
        }
        assert_eq!(pose_hash(&mut world), hash, "{what} must not move the pose");
    }
    assert!(
        problems.is_empty(),
        "a write that changes nothing must leave revision and the undo stack: {problems:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Known issue, pinned: `riggraph.pose { op: "snapshot" }` is not served. It answers
/// `bad_setting` and changes nothing (ADR-10790 point 7).
#[test]
fn riggraph_snapshot_seed_is_refused_and_changes_nothing() {
    let dir = regia_test_utils::unique_temp_dir("riggraph-snapshot");
    let mut world = agent_world(&dir);
    let file = write_rig(&dir, "arms.riggraph.ron", ARM_RIG);
    ok(&mut world, "riggraph.open", json!({ "path": path_text(&file) }));
    let rev = revision(&world);
    let depth = world.resource::<UndoStack>().undo_depth();
    let hash = pose_hash(&mut world);
    assert_eq!(
        reason(&mut world, "riggraph.pose", json!({ "op": "snapshot" })),
        "bad_setting"
    );
    assert_eq!(revision(&world), rev, "a refused snapshot seed changes nothing");
    assert_eq!(world.resource::<UndoStack>().undo_depth(), depth);
    assert_eq!(pose_hash(&mut world), hash);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Writing existing values is also a no-op, including all document-edit routes. Real changes
/// still advance revision and add exactly one undo entry.
#[test]
fn riggraph_repeated_values_leave_state_and_history() {
    let dir = regia_test_utils::unique_temp_dir("riggraph-repeated-values");
    let mut world = agent_world(&dir);
    ok(&mut world, "riggraph.open", json!({ "create": true }));
    ok(
        &mut world,
        "riggraph.constraint",
        json!({ "op": "add", "name": "aim", "on": "chest_fk", "kind": "aim", "target": "hand_l_ik", "weight": 0.5 }),
    );
    let head = ok(
        &mut world,
        "riggraph.pose",
        json!({ "op": "get", "joints": ["head"] }),
    );
    for (method, params) in [
        (
            "riggraph.pose",
            json!({ "op": "set", "joint": "head", "translation": head["joints"][0]["translation"], "scale": head["joints"][0]["scale"] }),
        ),
        (
            "riggraph.control",
            json!({ "op": "set", "name": "chest_fk", "fields": { "size": 0.2 } }),
        ),
        (
            "riggraph.chain",
            json!({ "op": "set", "name": "ArmL", "solver": "two_bone", "iterations": null }),
        ),
        (
            "riggraph.constraint",
            json!({ "op": "set", "name": "aim", "weight": 0.5 }),
        ),
        ("riggraph.mirror", json!({ "axis": "x", "pairs": [["_l", "_r"]] })),
    ] {
        let before = ok(&mut world, "riggraph.state", json!({}));
        let depth = world.resource::<UndoStack>().undo_depth();
        ok(&mut world, method, params.clone());
        assert_eq!(
            ok(&mut world, "riggraph.state", json!({})),
            before,
            "{method} {params}"
        );
        assert_eq!(world.resource::<UndoStack>().undo_depth(), depth);
    }
    let rev = revision(&world);
    let depth = world.resource::<UndoStack>().undo_depth();
    ok(
        &mut world,
        "riggraph.pose",
        json!({ "op": "set", "joint": "head", "scale": [1.2, 1.0, 1.0] }),
    );
    assert_eq!(revision(&world), rev + 1);
    assert_eq!(world.resource::<UndoStack>().undo_depth(), depth + 1);
    let _ = std::fs::remove_dir_all(dir);
}

/// The panel helper and direct editor API share the same document installation as the agent.
#[test]
fn riggraph_panel_new_document_path_tracks_installation() {
    let dir = regia_test_utils::unique_temp_dir("riggraph-panel-new-path");
    let mut world = agent_world(&dir);
    let file = dir.join("new.riggraph.ron");
    super::new_document(&mut world, Some(file.clone()));
    assert_eq!(
        world.resource::<super::RigGraphEditor>().ui.path,
        path_text(&file)
    );
    super::new_document(&mut world, None);
    let editor = world.resource::<super::RigGraphEditor>();
    assert!(editor.path.is_none());
    assert!(editor.ui.path.is_empty());
    assert_eq!(reason(&mut world, "riggraph.save", json!({})), "bad_path");
    assert!(!file.exists());
    let _ = std::fs::remove_dir_all(dir);
}

/// A refused agent solve must not cancel an active panel drag or affect the next solve through
/// reused scratch. Compare the next successful solve with a world that never saw the refusal.
#[test]
fn riggraph_refused_solve_keeps_drag_and_next_solve() {
    let dir = regia_test_utils::unique_temp_dir("riggraph-refused-drag");
    let setup = || {
        let mut world = agent_world(&dir);
        ok(&mut world, "riggraph.open", json!({ "create": true }));
        ok(
            &mut world,
            "riggraph.control",
            json!({ "op": "set", "name": "chest_fk", "fields": {
                "space": { "World": { "translation": [0.0, 0.0, 0.0], "rotation": [0.0, 0.0, 0.0, 1.0], "scale": [1.0, 1.0, 1.0] } },
                "binding": { "Fk": { "joint": "root", "translate": true } }
            } }),
        );
        let index = world
            .resource::<super::RigGraphEditor>()
            .control_index("hand_l_ik")
            .expect("hand");
        assert!(super::begin_drag(&mut world, index));
        world
    };
    let mut world = setup();
    let mut oracle = setup();
    let before = ok(&mut world, "riggraph.state", json!({}));
    let drag = world
        .resource::<super::RigGraphEditor>()
        .drag
        .clone()
        .expect("drag");
    let report = world.resource::<super::RigGraphEditor>().report.clone();
    assert_eq!(
        reason(
            &mut world,
            "riggraph.solve",
            json!({
                "control": "chest_fk", "translation": [5.0, 0.0, 0.0],
                "rotation": [0.0, 0.0, 0.0, 1.0], "steps": 2, "mirror_follow": true
            })
        ),
        "solve_diverged"
    );
    assert_eq!(ok(&mut world, "riggraph.state", json!({})), before);
    let editor = world.resource::<super::RigGraphEditor>();
    let kept = editor.drag.as_ref().expect("refusal keeps the drag");
    assert_eq!(kept.control, drag.control);
    assert_eq!(kept.start, drag.start);
    assert_eq!(kept.before, drag.before);
    assert_eq!(editor.report, report);
    let rev = revision(&world);
    let request = json!({ "control": "hand_l_ik", "translation": [0.25, 1.15, -0.1], "steps": 4 });
    assert_eq!(
        ok(&mut world, "riggraph.solve", request.clone()),
        ok(&mut oracle, "riggraph.solve", request),
    );
    assert_eq!(
        ok(&mut world, "riggraph.state", json!({})),
        ok(&mut oracle, "riggraph.state", json!({})),
    );
    assert_eq!(revision(&world), rev + 1, "one revision for all four steps");
    let _ = std::fs::remove_dir_all(dir);
}

/// ANI-05 through the dispatcher: `riggraph.viewport` lists the controls as level gizmos at the
/// rig's placement, `riggraph.pick` picks and selects with a level ray (no undo entry), a
/// `riggraph.solve` poses the rig, and `riggraph.key` keys the pose into the preview rig's clip
/// as one undo entry that `editor.undo` reverts.
#[test]
fn riggraph_viewport_pick_and_key_through_the_dispatcher() {
    let dir = regia_test_utils::unique_temp_dir("riggraph-viewport-agent");
    let mut world = agent_world(&dir);
    let mut anim = crate::anim::AnimEditor::default();
    anim.set_rig(crate::anim::PreviewRig::demo(), None)
        .expect("the preview rig loads");
    world.insert_resource(anim);
    let file = write_rig(&dir, "arms.riggraph.ron", ARM_RIG);
    ok(&mut world, "riggraph.open", json!({ "path": path_text(&file) }));
    let depth = world.resource::<UndoStack>().undo_depth();

    let place: Vec<f32> =
        regia_core::math::Mat4::from_translation(regia_core::math::Vec3::new(3.0, 0.0, 0.0))
            .to_cols_array()
            .to_vec();
    let view = ok(
        &mut world,
        "riggraph.viewport",
        json!({ "active": true, "rig_to_world": place }),
    );
    assert_eq!(view["active"], true, "{view}");
    let gizmos = view["gizmos"].as_array().expect("gizmos");
    assert_eq!(gizmos.len(), 3, "{view}");
    let hand = gizmos
        .iter()
        .find(|g| g["control"] == "hand_l_ik")
        .expect("the left hand gizmo");
    assert_eq!(hand["shape"], "box");
    assert_eq!(hand["handle"], "translate");
    let chest = gizmos.iter().find(|g| g["control"] == "chest_fk").expect("chest");
    assert_eq!(chest["handle"], "rotate");
    let at: Vec<f64> = hand["position"]
        .as_array()
        .expect("position")
        .iter()
        .filter_map(Value::as_f64)
        .collect();
    assert_eq!(at.len(), 3);
    assert!(at[0] > 1.0, "the placement moved the gizmo: {at:?}");

    let picked = ok(
        &mut world,
        "riggraph.pick",
        json!({ "origin": [at[0], at[1], at[2] + 2.0], "direction": [0.0, 0.0, -1.0] }),
    );
    assert_eq!(picked["picked"], "hand_l_ik", "{picked}");
    assert_eq!(picked["selected"], "hand_l_ik", "{picked}");
    assert_eq!(picked["hits"][0]["control"], "hand_l_ik", "{picked}");
    let missed = ok(
        &mut world,
        "riggraph.pick",
        json!({ "origin": [at[0], at[1] + 5.0, at[2] + 2.0], "direction": [0.0, 0.0, -1.0] }),
    );
    assert_eq!(missed["hits"], json!([]), "{missed}");
    assert_eq!(missed["picked"], Value::Null);
    assert_eq!(missed["selected"], "hand_l_ik", "a miss keeps the selection");
    assert_eq!(
        world.resource::<UndoStack>().undo_depth(),
        depth,
        "view state only"
    );

    // Pose: move the left hand up 10 cm (rig space), then key it into Walk at 0.2 s.
    let state = ok(&mut world, "riggraph.state", json!({}));
    let target = control(&state, "hand_l_ik")["position"].clone();
    let goal: Vec<f64> = target
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_f64).collect())
        .unwrap_or_default();
    assert_eq!(goal.len(), 3, "{state}");
    ok(
        &mut world,
        "riggraph.solve",
        json!({ "control": "hand_l_ik", "translation": [goal[0], goal[1] + 0.1, goal[2]] }),
    );
    let posed = world.resource::<UndoStack>().undo_depth();
    let keyed = ok(&mut world, "riggraph.key", json!({ "clip": "Walk", "time": 0.2 }));
    assert_eq!(keyed["clip"], "Walk", "{keyed}");
    assert_eq!(keyed["pushed"], true, "{keyed}");
    let keys = keyed["keys"].as_array().expect("keys");
    assert!(keys.iter().any(|k| k["joint"] == "upperarm_l"), "{keyed}");
    assert_eq!(world.resource::<UndoStack>().undo_depth(), posed + 1);
    ok(&mut world, "editor.undo", json!({}));
    assert_eq!(world.resource::<UndoStack>().undo_depth(), posed);

    assert_eq!(
        reason(
            &mut world,
            "riggraph.key",
            json!({ "all": true, "controls": ["hand_l_ik"] })
        ),
        "bad_setting"
    );
    assert_eq!(
        reason(
            &mut world,
            "riggraph.pick",
            json!({ "origin": [0.0, 0.0, 0.0], "direction": [0.0, 0.0, 0.0] })
        ),
        "bad_setting"
    );
    assert_eq!(
        reason(
            &mut world,
            "riggraph.viewport",
            json!({ "rig_to_world": [1.0, 2.0] })
        ),
        "bad_setting"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `riggraph.gesture`: press on the hand's gizmo, move, release (one undo entry); press and
/// cancel (nothing pushed, pose back); a double press on a bone selects the chain's effector;
/// Tab's mode switch; and the refusals (no ray, no gesture to move, an unknown op, no selection).
#[test]
fn riggraph_gesture_through_the_dispatcher() {
    let dir = regia_test_utils::unique_temp_dir("riggraph-gesture-agent");
    let mut world = agent_world(&dir);
    let mut anim = crate::anim::AnimEditor::default();
    anim.set_rig(crate::anim::PreviewRig::demo(), None)
        .expect("the preview rig loads");
    world.insert_resource(anim);
    let file = write_rig(&dir, "arms.riggraph.ron", ARM_RIG);
    ok(&mut world, "riggraph.open", json!({ "path": path_text(&file) }));
    let depth = |world: &World| world.resource::<UndoStack>().undo_depth();
    let d0 = depth(&world);
    let h0 = pose_hash(&mut world);

    let view = ok(&mut world, "riggraph.viewport", json!({ "active": true }));
    let at: Vec<f64> = view["gizmos"]
        .as_array()
        .and_then(|g| g.iter().find(|g| g["control"] == "hand_l_ik"))
        .and_then(|g| g["position"].as_array())
        .map(|p| p.iter().filter_map(Value::as_f64).collect())
        .unwrap_or_default();
    assert_eq!(at.len(), 3, "{view}");
    let ray = |dx: f64, dy: f64| {
        json!({
            "origin": [at[0] + dx, at[1] + dy, at[2] + 2.0],
            "direction": [0.0, 0.0, -1.0],
            "view_normal": [0.0, 0.0, -1.0],
        })
    };
    let with = |mut base: Value, extra: Value| {
        if let (Some(b), Some(e)) = (base.as_object_mut(), extra.as_object()) {
            for (k, v) in e {
                b.insert(k.clone(), v.clone());
            }
        }
        base
    };

    let pressed = ok(
        &mut world,
        "riggraph.gesture",
        with(ray(0.0, 0.0), json!({ "op": "press" })),
    );
    assert_eq!(pressed["picked"], "hand_l_ik", "{pressed}");
    assert_eq!(pressed["selected"], "hand_l_ik", "{pressed}");
    assert_eq!(pressed["gesture"]["kind"], "move", "{pressed}");
    assert_eq!(pressed["gesture"]["control"], "hand_l_ik", "{pressed}");
    let moved = ok(
        &mut world,
        "riggraph.gesture",
        with(ray(0.03, 0.08), json!({ "op": "move" })),
    );
    assert_eq!(moved["solved"], true, "{moved}");
    assert_ne!(moved["pose_hash"], json!(h0));
    assert_eq!(depth(&world), d0, "nothing pushed mid-gesture");
    let released = ok(&mut world, "riggraph.gesture", json!({ "op": "release" }));
    assert_eq!(released["pushed"], true, "{released}");
    assert_eq!(released["gesture"], Value::Null);
    assert_eq!(depth(&world), d0 + 1);
    let h1 = pose_hash(&mut world);

    let at_now = ok(&mut world, "riggraph.viewport", json!({}));
    let now: Vec<f64> = at_now["gizmos"]
        .as_array()
        .and_then(|g| g.iter().find(|g| g["control"] == "hand_l_ik"))
        .and_then(|g| g["position"].as_array())
        .map(|p| p.iter().filter_map(Value::as_f64).collect())
        .unwrap_or_default();
    assert_eq!(now.len(), 3, "{at_now}");
    let pressed = ok(
        &mut world,
        "riggraph.gesture",
        json!({ "op": "press", "origin": [now[0], now[1], now[2] + 2.0], "direction": [0.0, 0.0, -1.0] }),
    );
    assert_eq!(pressed["gesture"]["kind"], "move", "{pressed}");
    ok(
        &mut world,
        "riggraph.gesture",
        json!({ "op": "move", "origin": [now[0], now[1] - 0.1, now[2] + 2.0], "direction": [0.0, 0.0, -1.0] }),
    );
    let cancelled = ok(&mut world, "riggraph.gesture", json!({ "op": "cancel" }));
    assert_eq!(cancelled["cancelled"], true, "{cancelled}");
    assert_eq!(pose_hash(&mut world), h1, "cancel restores the pose");
    assert_eq!(depth(&world), d0 + 1, "cancel pushes nothing");

    // Alt: pick through without starting a gesture.
    let through = ok(
        &mut world,
        "riggraph.gesture",
        json!({ "op": "press", "origin": [now[0], now[1], now[2] + 2.0], "direction": [0.0, 0.0, -1.0], "through": true }),
    );
    assert_eq!(through["gesture"], Value::Null, "{through}");

    // Tab: the selected IK hand switches to FK and back, one entry each.
    let fk = ok(&mut world, "riggraph.gesture", json!({ "op": "toggle_mode" }));
    assert_eq!(fk["mode"], "fk", "{fk}");
    let ik = ok(&mut world, "riggraph.gesture", json!({ "op": "toggle_mode" }));
    assert_eq!(ik["mode"], "ik", "{ik}");
    assert_eq!(depth(&world), d0 + 3);

    assert_eq!(
        reason(&mut world, "riggraph.gesture", json!({ "op": "press" })),
        "bad_setting"
    );
    assert_eq!(
        reason(
            &mut world,
            "riggraph.gesture",
            with(ray(0.0, 0.0), json!({ "op": "move" }))
        ),
        "bad_setting"
    );
    assert_eq!(
        reason(&mut world, "riggraph.gesture", json!({ "op": "spin" })),
        "bad_setting"
    );
    assert_eq!(
        reason(
            &mut world,
            "riggraph.gesture",
            with(ray(0.0, 0.0), json!({ "op": "press", "pick_size": -1.0 }))
        ),
        "bad_setting"
    );
    world.resource_mut::<super::RigGraphEditor>().selected = None;
    assert_eq!(
        reason(&mut world, "riggraph.gesture", json!({ "op": "toggle_mode" })),
        "bad_setting"
    );
    assert_eq!(depth(&world), d0 + 3, "no refusal pushes an entry");
}

/// `riggraph.gesture` refuses explicit zero or non-finite `view_normal` values with `bad_setting`
/// instead of silently falling back to `direction`, while omitted `view_normal` still defaults.
#[test]
fn riggraph_gesture_refuses_invalid_view_normal() {
    let dir = regia_test_utils::unique_temp_dir("riggraph-gesture-view-normal");
    let mut world = agent_world(&dir);
    let mut anim = crate::anim::AnimEditor::default();
    anim.set_rig(crate::anim::PreviewRig::demo(), None)
        .expect("the preview rig loads");
    world.insert_resource(anim);
    let file = write_rig(&dir, "arms.riggraph.ron", ARM_RIG);
    ok(&mut world, "riggraph.open", json!({ "path": path_text(&file) }));

    let view = ok(&mut world, "riggraph.viewport", json!({ "active": true }));
    let at: Vec<f64> = view["gizmos"]
        .as_array()
        .and_then(|g| g.iter().find(|g| g["control"] == "hand_l_ik"))
        .and_then(|g| g["position"].as_array())
        .map(|p| p.iter().filter_map(Value::as_f64).collect())
        .unwrap_or_default();
    assert_eq!(at.len(), 3, "{view}");

    for bad in [
        json!([0.0, 0.0, 0.0]),
        json!([1e300, 0.0, 0.0]),
        json!([1e30, 0.0, 0.0]),
    ] {
        assert_eq!(
            reason(
                &mut world,
                "riggraph.gesture",
                json!({
                    "op": "press",
                    "origin": [at[0], at[1], at[2] + 2.0],
                    "direction": [0.0, 0.0, -1.0],
                    "view_normal": bad,
                }),
            ),
            "bad_setting",
            "invalid view_normal must be refused on press: {bad}"
        );
    }

    // Omitting view_normal still defaults to direction and starts the gesture.
    let pressed = ok(
        &mut world,
        "riggraph.gesture",
        json!({
            "op": "press",
            "origin": [at[0], at[1], at[2] + 2.0],
            "direction": [0.0, 0.0, -1.0],
        }),
    );
    assert_eq!(pressed["gesture"]["kind"], "move", "{pressed}");

    for bad in [json!([0.0, 0.0, 0.0]), json!([1e300, 0.0, 0.0])] {
        assert_eq!(
            reason(
                &mut world,
                "riggraph.gesture",
                json!({
                    "op": "move",
                    "origin": [at[0] + 0.03, at[1] + 0.05, at[2] + 2.0],
                    "direction": [0.0, 0.0, -1.0],
                    "view_normal": bad,
                }),
            ),
            "bad_setting",
            "invalid view_normal must be refused on move: {bad}"
        );
    }
    ok(&mut world, "riggraph.gesture", json!({ "op": "cancel" }));
    let _ = std::fs::remove_dir_all(&dir);
}

/// The panel's view state, without the typed File field (two worlds open files in two temp
/// directories).
fn panel_view(world: &mut World) -> Value {
    let mut state = ok(world, "riggraph.panel", json!({}));
    if let Some(map) = state.as_object_mut() {
        map.remove("path");
    }
    state
}

/// `riggraph.state` without the document path.
fn doc_state(world: &mut World) -> Value {
    let mut state = ok(world, "riggraph.state", json!({ "joints": true }));
    if let Some(map) = state.as_object_mut() {
        map.remove("path");
    }
    state
}

fn control_index(world: &World, name: &str) -> usize {
    world
        .resource::<super::RigGraphEditor>()
        .doc
        .as_ref()
        .and_then(|d| d.controls.iter().position(|c| c.name == name))
        .unwrap_or_else(|| panic!("no control {name}"))
}

/// Each `riggraph.panel` action presses its control: the answer is the panel's view state after it.
#[test]
fn riggraph_panel_presses_each_control() {
    let dir = regia_test_utils::unique_temp_dir("riggraph-panel-actions");
    let mut world = agent_world(&dir);
    let file = write_rig(&dir, "arms.riggraph.ron", ARM_RIG);

    let closed = ok(&mut world, "riggraph.panel", json!({}));
    assert_eq!(closed["open"], false, "{closed}");

    let opened = ok(
        &mut world,
        "riggraph.panel",
        json!({ "action": "open", "path": path_text(&file) }),
    );
    assert_eq!(opened["open"], true, "{opened}");
    assert_eq!(opened["path"], json!(path_text(&file)));
    assert_eq!(opened["dirty"], false);
    assert_eq!(opened["axis"], "front");
    assert_eq!(opened["view"], "controls");

    let s = ok(
        &mut world,
        "riggraph.panel",
        json!({ "action": "select", "control": "hand_l_ik" }),
    );
    assert_eq!(s["selected"], "hand_l_ik");

    let hidden = ok(
        &mut world,
        "riggraph.panel",
        json!({ "action": "show", "control": "chest_fk", "on": false }),
    );
    assert_eq!(hidden["hidden"], json!(["chest_fk"]));
    let shown = ok(
        &mut world,
        "riggraph.panel",
        json!({ "action": "show", "control": "chest_fk", "on": true }),
    );
    assert_eq!(shown["hidden"], json!([]));

    let bind = shown["pose_hash"].clone();
    let moved = ok(
        &mut world,
        "riggraph.panel",
        json!({ "action": "nudge", "control": "hand_l_ik", "direction": "+x" }),
    );
    assert_ne!(moved["pose_hash"], bind, "a nudge moves the effector");
    let turned = ok(
        &mut world,
        "riggraph.panel",
        json!({ "action": "nudge", "control": "chest_fk", "direction": "-Z" }),
    );
    assert_ne!(
        turned["pose_hash"], moved["pose_hash"],
        "a nudge turns the FK control"
    );

    let state = ok(
        &mut world,
        "riggraph.panel",
        json!({ "action": "mode", "control": "hand_l_ik", "mode": "fk" }),
    );
    assert_eq!(state["dirty"], true, "a mode switch edits the document");
    assert_eq!(
        control(&ok(&mut world, "riggraph.state", json!({})), "hand_l_ik")["mode"],
        "Fk"
    );

    let mirrored = ok(&mut world, "riggraph.panel", json!({ "action": "mirror" }));
    assert_ne!(mirrored["pose_hash"], state["pose_hash"], "the pose mirrors");
    let follow = ok(
        &mut world,
        "riggraph.panel",
        json!({ "action": "mirror_follow", "on": false }),
    );
    assert_eq!(follow["mirror_follow"], false);

    let side = ok(
        &mut world,
        "riggraph.panel",
        json!({ "action": "axis", "axis": "side" }),
    );
    assert_eq!(side["axis"], "side");
    let both = ok(
        &mut world,
        "riggraph.panel",
        json!({ "action": "view", "view": "both" }),
    );
    assert_eq!(both["view"], "both");

    ok(
        &mut world,
        "riggraph.panel",
        json!({ "action": "time", "step": "+" }),
    );
    let up = ok(
        &mut world,
        "riggraph.panel",
        json!({ "action": "time", "step": "+" }),
    );
    assert!(
        (up["clip_time"].as_f64().unwrap_or(0.0) - 0.2).abs() < 1e-5,
        "{up}"
    );
    let down = ok(
        &mut world,
        "riggraph.panel",
        json!({ "action": "time", "step": "-" }),
    );
    assert!(
        (down["clip_time"].as_f64().unwrap_or(0.0) - 0.1).abs() < 1e-5,
        "{down}"
    );
    for _ in 0..3 {
        ok(
            &mut world,
            "riggraph.panel",
            json!({ "action": "time", "step": "-" }),
        );
    }
    let floor = ok(&mut world, "riggraph.panel", json!({}));
    assert_eq!(floor["clip_time"], json!(0.0), "Time - stops at zero");
    ok(
        &mut world,
        "riggraph.panel",
        json!({ "action": "time", "step": "+" }),
    );

    let seeded = ok(
        &mut world,
        "riggraph.panel",
        json!({ "action": "seed", "clip": "Walk" }),
    );
    assert_ne!(
        seeded["pose_hash"], mirrored["pose_hash"],
        "the clip seeds the pose"
    );

    let saved = ok(
        &mut world,
        "riggraph.panel",
        json!({ "action": "preset_save", "name": "stride" }),
    );
    assert_eq!(saved["presets"], json!(["stride"]));
    assert_eq!(saved["preset_name"], "stride");

    let reset = ok(&mut world, "riggraph.panel", json!({ "action": "reset" }));
    assert_eq!(reset["pose_hash"], bind, "Reset pose returns to the bind pose");
    let applied = ok(
        &mut world,
        "riggraph.panel",
        json!({ "action": "preset_apply", "name": "stride" }),
    );
    assert_eq!(applied["pose_hash"], seeded["pose_hash"]);
    let deleted = ok(
        &mut world,
        "riggraph.panel",
        json!({ "action": "preset_delete", "name": "stride" }),
    );
    assert_eq!(deleted["presets"], json!([]));

    let saved = ok(&mut world, "riggraph.panel", json!({ "action": "save" }));
    assert_eq!(saved["dirty"], false, "{saved}");
    let text = std::fs::read_to_string(&file).expect("read the saved rig");
    assert!(text.contains("mode: Fk"), "the saved mode switch: {text}");

    let copy = dir.join("copy.riggraph.ron");
    ok(
        &mut world,
        "riggraph.panel",
        json!({ "action": "save", "path": path_text(&copy) }),
    );
    assert!(copy.exists(), "Save writes to the File field's path");

    let fresh = dir.join("fresh.riggraph.ron");
    let new = ok(
        &mut world,
        "riggraph.panel",
        json!({ "action": "new", "path": path_text(&fresh) }),
    );
    assert_eq!(new["open"], true, "{new}");
    assert_eq!(new["presets"], json!([]));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Every refusal of `riggraph.panel` is one of the documented codes.
#[test]
fn riggraph_panel_refusals() {
    let dir = regia_test_utils::unique_temp_dir("riggraph-panel-refusals");
    let mut world = agent_world(&dir);
    let file = write_rig(&dir, "arms.riggraph.ron", ARM_RIG);
    let mut seen = BTreeSet::new();
    let mut expect = |world: &mut World, code: &str, params: Value| {
        assert_eq!(reason(world, "riggraph.panel", params.clone()), code, "{params}");
        assert!(
            RIGGRAPH_ERROR_CODES.contains(&code),
            "{code} is a documented code"
        );
        seen.insert(code.to_string());
    };

    expect(&mut world, "rig_not_open", json!({ "action": "reset" }));
    expect(&mut world, "rig_not_open", json!({ "action": "save" }));
    expect(&mut world, "bad_path", json!({ "action": "open" }));
    expect(
        &mut world,
        "bad_path",
        json!({ "action": "open", "path": "rigs/arms.ron" }),
    );
    expect(
        &mut world,
        "path_outside_project",
        json!({ "action": "open", "path": "../outside.riggraph.ron" }),
    );
    expect(
        &mut world,
        "open_failed",
        json!({ "action": "open", "path": path_text(&dir.join("missing.riggraph.ron")) }),
    );
    expect(&mut world, "bad_setting", json!({ "action": 3 }));

    ok(
        &mut world,
        "riggraph.panel",
        json!({ "action": "open", "path": path_text(&file) }),
    );
    expect(&mut world, "bad_setting", json!({ "action": "explode" }));
    expect(&mut world, "bad_setting", json!({ "action": "select" }));
    expect(
        &mut world,
        "unknown_control",
        json!({ "action": "select", "control": "tail_fk" }),
    );
    expect(
        &mut world,
        "bad_setting",
        json!({ "action": "show", "control": "chest_fk" }),
    );
    expect(
        &mut world,
        "bad_setting",
        json!({ "action": "mode", "control": "chest_fk", "mode": "spline" }),
    );
    expect(
        &mut world,
        "bad_setting",
        json!({ "action": "nudge", "control": "chest_fk", "direction": "+w" }),
    );
    expect(
        &mut world,
        "bad_setting",
        json!({ "action": "axis", "axis": "top" }),
    );
    expect(
        &mut world,
        "bad_setting",
        json!({ "action": "view", "view": "wire" }),
    );
    expect(
        &mut world,
        "bad_setting",
        json!({ "action": "time", "step": "*" }),
    );
    expect(
        &mut world,
        "unknown_clip",
        json!({ "action": "seed", "clip": "no_such_clip" }),
    );
    expect(
        &mut world,
        "unknown_preset",
        json!({ "action": "preset_apply", "name": "missing" }),
    );
    expect(
        &mut world,
        "unknown_preset",
        json!({ "action": "preset_delete", "name": "missing" }),
    );
    ok(
        &mut world,
        "riggraph.panel",
        json!({ "action": "preset_save", "name": "rest" }),
    );
    expect(
        &mut world,
        "duplicate_pose",
        json!({ "action": "preset_save", "name": "rest" }),
    );
    ok(&mut world, "riggraph.mirror", json!({ "clear": true }));
    expect(
        &mut world,
        "bad_mirror",
        json!({ "action": "mirror_follow", "on": true }),
    );
    expect(&mut world, "bad_mirror", json!({ "action": "mirror" }));
    expect(
        &mut world,
        "bad_path",
        json!({ "action": "save", "path": "arms.txt" }),
    );

    // A refused press changes nothing: the panel's view is what it was.
    let before = ok(&mut world, "riggraph.panel", json!({}));
    let _ = call(
        &mut world,
        "riggraph.panel",
        json!({ "action": "seed", "clip": "no_such_clip" }),
    );
    assert_eq!(ok(&mut world, "riggraph.panel", json!({})), before);

    let want: BTreeSet<String> = [
        "rig_not_open",
        "bad_path",
        "path_outside_project",
        "open_failed",
        "bad_setting",
        "unknown_control",
        "unknown_clip",
        "unknown_preset",
        "duplicate_pose",
        "bad_mirror",
    ]
    .iter()
    .map(|c| (*c).to_string())
    .collect();
    assert_eq!(seen, want);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The panel's own controls (requests applied by the code the panel calls after drawing) and
/// `riggraph.panel` leave the same document, pose, undo depth and panel view after every press.
#[test]
fn riggraph_panel_and_the_panel_controls_leave_identical_state() {
    use super::panel::{self, NUDGES, Request, ViewAxis, ViewMode};
    use regia_animation::rig_graph::ControlMode;

    let dir_ui = regia_test_utils::unique_temp_dir("riggraph-panel-ui");
    let dir_agent = regia_test_utils::unique_temp_dir("riggraph-panel-agent");
    let mut ui = agent_world(&dir_ui);
    let mut agent = agent_world(&dir_agent);
    let file_ui = write_rig(&dir_ui, "arms.riggraph.ron", ARM_RIG);
    let file_agent = write_rig(&dir_agent, "arms.riggraph.ron", ARM_RIG);

    // The person types the path into the File field and presses Open.
    ui.get_resource_or_insert_with(super::RigGraphEditor::default)
        .ui
        .path = path_text(&file_ui);
    panel::apply(&mut ui, Request::Open);
    ok(
        &mut agent,
        "riggraph.panel",
        json!({ "action": "open", "path": path_text(&file_agent) }),
    );

    let nudge = |world: &World, name: &str, label: &str| {
        let control = control_index(world, name);
        let dir = NUDGES
            .iter()
            .find(|(l, _)| *l == label)
            .map(|(_, d)| *d)
            .unwrap_or_else(|| panic!("no nudge {label}"));
        Request::Nudge(
            control,
            panel::nudge_step(world.resource::<super::RigGraphEditor>(), control, dir),
        )
    };
    let time = |world: &World, forward: bool| {
        Request::ClipTime(panel::stepped_clip_time(
            world.resource::<super::RigGraphEditor>().ui.clip_time,
            forward,
        ))
    };

    type Press = Box<dyn Fn(&mut World) -> Request>;
    let steps: Vec<(Press, Value)> = vec![
        (
            Box::new(|w: &mut World| Request::Select(control_index(w, "hand_l_ik"))),
            json!({ "action": "select", "control": "hand_l_ik" }),
        ),
        (
            Box::new(move |w: &mut World| nudge(w, "hand_l_ik", "+X")),
            json!({ "action": "nudge", "control": "hand_l_ik", "direction": "+x" }),
        ),
        (
            Box::new(move |w: &mut World| nudge(w, "chest_fk", "+Y")),
            json!({ "action": "nudge", "control": "chest_fk", "direction": "+y" }),
        ),
        (
            Box::new(|w: &mut World| Request::Mode(control_index(w, "hand_l_ik"), ControlMode::Fk)),
            json!({ "action": "mode", "control": "hand_l_ik", "mode": "fk" }),
        ),
        (
            Box::new(|_: &mut World| Request::Mirror),
            json!({ "action": "mirror" }),
        ),
        (
            Box::new(|_: &mut World| Request::MirrorFollow(false)),
            json!({ "action": "mirror_follow", "on": false }),
        ),
        (
            Box::new(|_: &mut World| Request::Axis(ViewAxis::Side)),
            json!({ "action": "axis", "axis": "side" }),
        ),
        (
            Box::new(|_: &mut World| Request::Mode2(ViewMode::Both)),
            json!({ "action": "view", "view": "both" }),
        ),
        (
            Box::new(|w: &mut World| Request::Hide(control_index(w, "chest_fk"), true)),
            json!({ "action": "show", "control": "chest_fk", "on": false }),
        ),
        (
            Box::new(move |w: &mut World| time(w, true)),
            json!({ "action": "time", "step": "+" }),
        ),
        (
            Box::new(move |w: &mut World| time(w, true)),
            json!({ "action": "time", "step": "+" }),
        ),
        (
            Box::new(move |w: &mut World| time(w, false)),
            json!({ "action": "time", "step": "-" }),
        ),
        (
            Box::new(|_: &mut World| Request::SeedClip("Walk".into())),
            json!({ "action": "seed", "clip": "Walk" }),
        ),
        (
            Box::new(|w: &mut World| {
                w.get_resource_or_insert_with(super::RigGraphEditor::default)
                    .ui
                    .preset_name = "stride".into();
                Request::SavePreset
            }),
            json!({ "action": "preset_save", "name": "stride" }),
        ),
        (
            Box::new(|_: &mut World| Request::Reset),
            json!({ "action": "reset" }),
        ),
        (
            Box::new(|_: &mut World| Request::ApplyPreset("stride".into())),
            json!({ "action": "preset_apply", "name": "stride" }),
        ),
        (
            Box::new(|_: &mut World| Request::DeletePreset("stride".into())),
            json!({ "action": "preset_delete", "name": "stride" }),
        ),
        // A refused press: the panel shows a toast, the method answers the refusal; neither
        // changes the document.
        (
            Box::new(|_: &mut World| Request::ApplyPreset("missing".into())),
            json!({ "action": "preset_apply", "name": "missing" }),
        ),
        (
            Box::new(|_: &mut World| Request::Save),
            json!({ "action": "save" }),
        ),
    ];

    for (i, (press, params)) in steps.iter().enumerate() {
        let request = press(&mut ui);
        panel::apply(&mut ui, request);
        let _ = call(&mut agent, "riggraph.panel", params.clone());
        assert_eq!(
            panel_view(&mut ui),
            panel_view(&mut agent),
            "panel view after step {i} {params}"
        );
        assert_eq!(
            doc_state(&mut ui),
            doc_state(&mut agent),
            "document after step {i} {params}"
        );
        assert_eq!(
            ui.resource::<UndoStack>().undo_depth(),
            agent.resource::<UndoStack>().undo_depth(),
            "undo depth after step {i} {params}"
        );
    }
    assert_eq!(
        std::fs::read(&file_ui).expect("read the panel's save"),
        std::fs::read(&file_agent).expect("read the method's save"),
        "both saves write the same bytes"
    );
    // Undo reverts both the same way.
    ok(&mut ui, "editor.undo", json!({}));
    ok(&mut agent, "editor.undo", json!({}));
    assert_eq!(doc_state(&mut ui), doc_state(&mut agent));
    let _ = std::fs::remove_dir_all(&dir_ui);
    let _ = std::fs::remove_dir_all(&dir_agent);
}
