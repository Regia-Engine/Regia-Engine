// SPDX-License-Identifier: MPL-2.0
//! The BVH retarget write: the panel's map reaches the cooked retargeted clip, and undo puts the
//! `.meta` back.

use serde_json::json;

use super::super::methods;
use super::*;
use crate::agent_ext::EditorProject;

/// Two legs under a hip; `LegA` swings 90 degrees about X over the clip, `LegB` stays at rest.
const LEGS_BVH: &str = "HIERARCHY\nROOT Hips\n{\n  OFFSET 0 0 0\n  CHANNELS 6 Xposition Yposition Zposition Zrotation Xrotation Yrotation\n  JOINT LegA\n  {\n    OFFSET -0.1 -0.1 0\n    CHANNELS 3 Zrotation Xrotation Yrotation\n    End Site\n    {\n      OFFSET 0 -0.4 0\n    }\n  }\n  JOINT LegB\n  {\n    OFFSET 0.1 -0.1 0\n    CHANNELS 3 Zrotation Xrotation Yrotation\n    End Site\n    {\n      OFFSET 0 -0.4 0\n    }\n  }\n}\nMOTION\nFrames: 3\nFrame Time: 0.1\n0 1 0 0 0 0 0 0 0 0 0 0\n0 1 0 0 0 0 0 45 0 0 0 0\n0 1 0 0 0 0 0 90 0 0 0 0\n";

fn le_f32(values: &[f32]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_le_bytes()).collect()
}

/// A binary glTF of `doc` with `bin` as its one buffer.
fn pack_glb(doc: &Value, bin: &[u8]) -> Vec<u8> {
    let mut json = serde_json::to_vec(doc).unwrap_or_default();
    while !json.len().is_multiple_of(4) {
        json.push(b' ');
    }
    let total = 12 + 8 + json.len() + 8 + bin.len();
    let mut glb = b"glTF".to_vec();
    for word in [2, total, json.len()] {
        glb.extend_from_slice(&u32::try_from(word).unwrap_or(u32::MAX).to_le_bytes());
    }
    glb.extend_from_slice(b"JSON");
    glb.extend_from_slice(&json);
    glb.extend_from_slice(&u32::try_from(bin.len()).unwrap_or(u32::MAX).to_le_bytes());
    glb.extend_from_slice(b"BIN\0");
    glb.extend_from_slice(bin);
    glb
}

/// A target skin `Pelvis` → `Left`, `Right` whose leg names no humanoid guess pairs with `LegA` and
/// `LegB`, plus an unskinned triangle.
fn target_glb() -> Vec<u8> {
    let mut bin = le_f32(&[0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
    for i in 0u32..3 {
        bin.extend_from_slice(&i.to_le_bytes());
    }
    let doc = json!({
        "asset": {"version": "2.0"},
        "scene": 0,
        "scenes": [{"nodes": [0, 3]}],
        "nodes": [
            {"name": "Pelvis", "translation": [0.0, 1.0, 0.0], "children": [1, 2]},
            {"name": "Left", "translation": [0.1, -0.1, 0.0]},
            {"name": "Right", "translation": [-0.1, -0.1, 0.0]},
            {"name": "Tri", "mesh": 0}
        ],
        "meshes": [{"primitives": [{"attributes": {"POSITION": 0}, "indices": 1}]}],
        "skins": [{"joints": [0, 1, 2]}],
        "accessors": [
            {"bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3",
             "min": [0.0, 0.0, 0.0], "max": [1.0, 1.0, 0.0]},
            {"bufferView": 1, "componentType": 5125, "count": 3, "type": "SCALAR"}
        ],
        "bufferViews": [
            {"buffer": 0, "byteOffset": 0, "byteLength": 36},
            {"buffer": 0, "byteOffset": 36, "byteLength": 12}
        ],
        "buffers": [{"byteLength": bin.len()}]
    });
    pack_glb(&doc, &bin)
}

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, RpcError> {
    let (_, handler) = methods()
        .into_iter()
        .find(|(schema, _)| schema.name == method)
        .unwrap_or_else(|| panic!("{method} is listed"));
    handler(world, &params)
}

fn reason(result: Result<Value, RpcError>) -> String {
    match result {
        Ok(value) => panic!("expected a refusal, got {value}"),
        Err(error) => error
            .data
            .as_ref()
            .and_then(|d| d.get("reason"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
    }
}

/// The cooked `retarget/<clip>` sub-asset of the BVH, when the cook wrote one.
fn cooked_retarget_clip(root: &Path, bvh: &Path, clip: &str) -> Option<AnimationClip> {
    let meta =
        regia_asset::MetaSidecar::from_ron(&std::fs::read(regia_asset::meta_path_for(bvh)).ok()?).ok()?;
    let id = regia_asset_pipeline::subasset_remap::sub_id(meta.id, &format!("retarget/{clip}"));
    let cache = regia_asset::cooked_cache_dir(root, regia_asset_pipeline::host_platform());
    let bytes = std::fs::read(cache.join(regia_asset::cooked_file_name(id))).ok()?;
    regia_animation::cooked::load_cooked_clip(&bytes)
        .ok()
        .map(|(_, clip)| clip)
}

/// Degrees a joint's rotation turns between the clip's start and end.
fn swing_deg(clip: &AnimationClip, joint: u32) -> f32 {
    clip.tracks
        .iter()
        .find(|t| t.joint == joint)
        .map_or(0.0, |track| {
            let a = track.rotations.sample(0.0).normalize();
            let b = track.rotations.sample(clip.duration).normalize();
            let d = a.conjugate() * b;
            (2.0 * d.xyz().length().atan2(d.w.abs())).to_degrees()
        })
}

#[test]
fn ani_16_the_bvh_cook_retargets_with_the_panels_bone_map() {
    let root = regia_test_utils::unique_temp_dir("retarget-bvh-write");
    let bvh = root.join("assets/anim/legs.bvh");
    let target = root.join("rigs/target.glb");
    for (path, bytes) in [(&bvh, LEGS_BVH.as_bytes().to_vec()), (&target, target_glb())] {
        std::fs::create_dir_all(path.parent().expect("parent")).expect("folder");
        std::fs::write(path, bytes).expect("fixture");
    }
    crate::asset_ops_agent::cook_for_job(&root).expect("first cook writes the .meta");
    let clip_name = convert_bvh(LEGS_BVH.as_bytes(), "legs", &BvhImportSettings::default())
        .expect("fixture imports")
        .clip
        .name;
    assert!(
        cooked_retarget_clip(&root, &bvh, &clip_name).is_none(),
        "no retargeted clip before the map is written"
    );

    let mut world = World::new();
    world.insert_resource(EditorProject {
        root: Some(root.clone()),
    });
    assert_eq!(
        reason(call(&mut world, "editor.retarget_write_bvh", json!({}))),
        "retarget_bvh_not_bvh",
        "nothing open, no path"
    );
    call(
        &mut world,
        "editor.retarget_open",
        json!({ "source": "assets/anim/legs.bvh", "target": "rigs/target.glb" }),
    )
    .expect("open");
    assert_eq!(
        reason(call(&mut world, "editor.retarget_write_bvh", json!({}))),
        "retarget_bvh_empty_map"
    );
    // Crossed legs: a name or humanoid guess would never pair LegA with Right.
    for (role, source, target) in [
        ("pelvis", Some("Hips"), Some("Pelvis")),
        ("leg_a", Some("LegA"), Some("Right")),
        ("leg_b", Some("LegB"), Some("Left")),
        ("spare", Some("LegB"), None),
        ("twice", Some("Hips"), Some("Left")),
    ] {
        call(
            &mut world,
            "editor.retarget_map_set",
            json!({ "role": role, "source": source, "target": target }),
        )
        .expect("map row");
    }
    assert_eq!(
        reason(call(&mut world, "editor.retarget_write_bvh", json!({}))),
        "retarget_bvh_joint_reused"
    );
    call(
        &mut world,
        "editor.retarget_map_set",
        json!({ "role": "twice", "source": null, "target": null }),
    )
    .expect("clear row");
    assert_eq!(
        reason(call(
            &mut world,
            "editor.retarget_write_bvh",
            json!({ "target": "assets/anim/legs.bvh" })
        )),
        "retarget_bvh_bad_target"
    );
    assert_eq!(
        reason(call(
            &mut world,
            "editor.retarget_write_bvh",
            json!({ "skin": 3 })
        )),
        "retarget_bvh_bad_target"
    );
    let old_meta = std::fs::read(regia_asset::meta_path_for(&bvh)).expect("meta");

    let result = call(&mut world, "editor.retarget_write_bvh", json!({})).expect("write");
    let expected = json!({ "Hips": "Pelvis", "LegA": "Right", "LegB": "Left" });
    assert_eq!(result["bone_map"], expected, "{result}");
    assert_eq!(result["skipped_roles"], json!(["spare"]), "{result}");
    assert_eq!(result["target"], "rigs/target.glb");
    assert_eq!(result["errors"], json!([]), "{result}");
    let new_meta = std::fs::read(regia_asset::meta_path_for(&bvh)).expect("meta");
    let settings = regia_asset::MetaSidecar::from_ron(&new_meta)
        .expect("meta parses")
        .settings;
    let settings = BvhImportSettings::try_from_meta_string(settings.as_deref()).expect("settings parse");
    let retarget = settings.retarget.expect("retarget written");
    assert_eq!(retarget.target, "rigs/target.glb");
    assert_eq!(retarget.skin, 0);
    assert_eq!(json!(retarget.bone_map), expected);

    let clip = cooked_retarget_clip(&root, &bvh, &clip_name).expect("the cook wrote the retargeted clip");
    let skeleton = regia_asset_pipeline::gltf_anim::import_gltf_animation(
        &target_glb(),
        &regia_asset_pipeline::gltf_anim::GltfAnimSettings::default(),
    )
    .expect("target imports")
    .skins
    .remove(0)
    .skeleton;
    let joint = |name: &str| skeleton.joint_index(name).expect("target joint");
    let right = swing_deg(&clip, joint("Right"));
    let left = swing_deg(&clip, joint("Left"));
    assert!(right > 60.0, "Right follows LegA's swing: {right} degrees");
    assert!(left < 1.0, "Left follows the resting LegB: {left} degrees");

    let undo_depth = |world: &World| world.get_resource::<UndoStack>().map_or(0, UndoStack::undo_depth);
    assert_eq!(undo_depth(&world), 1, "one undo entry");
    assert!(crate::command::undo_world(&mut world));
    assert_eq!(
        std::fs::read(regia_asset::meta_path_for(&bvh)).expect("meta"),
        old_meta
    );
    assert!(crate::command::redo_world(&mut world));
    assert_eq!(
        std::fs::read(regia_asset::meta_path_for(&bvh)).expect("meta"),
        new_meta
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// A target skin `Pelvis` → `Left`, `Right` with a skinned triangle bound to `Right` (joint 2),
/// so `MeshSource::Gltf` loads a weighted `PreviewMesh` for the Retarget panel preview.
fn target_skinned_glb() -> Vec<u8> {
    let mut bin = le_f32(&[
        -0.2, 0.8, 0.0, // v0
        0.0, 0.8, 0.0, // v1
        -0.1, 0.4, 0.0, // v2
    ]);
    // 3 u32 indices (12 bytes; offset 36)
    for i in 0u32..3 {
        bin.extend_from_slice(&i.to_le_bytes());
    }
    // 3 * VEC4<u16> JOINTS_0 (24 bytes; offset 48), all bound to skin slot 2 ("Right")
    for _ in 0..3 {
        for j in [2u16, 0, 0, 0] {
            bin.extend_from_slice(&j.to_le_bytes());
        }
    }
    // 3 * VEC4<f32> WEIGHTS_0 (48 bytes; offset 72)
    for _ in 0..3 {
        bin.extend_from_slice(&le_f32(&[1.0, 0.0, 0.0, 0.0]));
    }
    let doc = json!({
        "asset": {"version": "2.0"},
        "scene": 0,
        "scenes": [{"nodes": [0, 3]}],
        "nodes": [
            {"name": "Pelvis", "translation": [0.0, 1.0, 0.0], "children": [1, 2]},
            {"name": "Left", "translation": [0.1, -0.1, 0.0]},
            {"name": "Right", "translation": [-0.1, -0.1, 0.0]},
            {"name": "SkinnedTri", "mesh": 0, "skin": 0}
        ],
        "meshes": [{"primitives": [{
            "attributes": {"POSITION": 0, "JOINTS_0": 2, "WEIGHTS_0": 3},
            "indices": 1
        }]}],
        "skins": [{"joints": [0, 1, 2]}],
        "accessors": [
            {"bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3",
             "min": [-0.2, 0.4, 0.0], "max": [0.0, 0.8, 0.0]},
            {"bufferView": 1, "componentType": 5125, "count": 3, "type": "SCALAR"},
            {"bufferView": 2, "componentType": 5123, "count": 3, "type": "VEC4"},
            {"bufferView": 3, "componentType": 5126, "count": 3, "type": "VEC4"}
        ],
        "bufferViews": [
            {"buffer": 0, "byteOffset": 0, "byteLength": 36},
            {"buffer": 0, "byteOffset": 36, "byteLength": 12},
            {"buffer": 0, "byteOffset": 48, "byteLength": 24},
            {"buffer": 0, "byteOffset": 72, "byteLength": 48}
        ],
        "buffers": [{"byteLength": bin.len()}]
    });
    pack_glb(&doc, &bin)
}

#[test]
fn ani_16_bvh_write_preserves_settings_and_refuses_missing_joints_or_unimported() {
    let root = regia_test_utils::unique_temp_dir("retarget-bvh-edges");
    let bvh = root.join("assets/anim/legs.bvh");
    let unimported = root.join("assets/anim/unimported.bvh");
    let outside = root.join("clips/outside.bvh");
    let other_bvh = root.join("assets/anim/other.bvh");
    let target = root.join("rigs/target.glb");
    let other_bvh_text = LEGS_BVH.replace("LegA", "ArmA");
    for (path, bytes) in [
        (&bvh, LEGS_BVH.as_bytes().to_vec()),
        (&outside, LEGS_BVH.as_bytes().to_vec()),
        (&other_bvh, other_bvh_text.into_bytes()),
        (&target, target_glb()),
    ] {
        std::fs::create_dir_all(path.parent().expect("parent")).expect("folder");
        std::fs::write(path, bytes).expect("fixture");
    }
    crate::asset_ops_agent::cook_for_job(&root).expect("initial cook");
    // Pre-seed a non-default BVH setting (unit_scale) and an existing setup path that must survive the retarget merge.
    let setup_path = "assets/retarget/legs.retarget.ron";
    crate::asset_ops_agent::set_import_settings_at(
        &root,
        "assets/anim/legs.bvh",
        Some(&format!(
            "(unit_scale: 0.01, retarget: Some((target: \"rigs/target.glb\", skin: 0, bone_map: {{}}, setup: Some(\"{setup_path}\"))))"
        )),
    )
    .expect("seed unit_scale and setup setting");
    // Write unimported.bvh after all cooks so it has no .meta.
    std::fs::write(&unimported, LEGS_BVH.as_bytes()).expect("unimported");

    let mut world = World::new();
    world.insert_resource(EditorProject {
        root: Some(root.clone()),
    });
    call(
        &mut world,
        "editor.retarget_open",
        json!({ "source": "assets/anim/legs.bvh", "target": "rigs/target.glb" }),
    )
    .expect("open");
    for (role, source, target_joint) in [
        ("pelvis", "Hips", "Pelvis"),
        ("leg_a", "LegA", "Right"),
        ("leg_b", "LegB", "Left"),
    ] {
        call(
            &mut world,
            "editor.retarget_map_set",
            json!({ "role": role, "source": source, "target": target_joint }),
        )
        .expect("map");
    }

    assert_eq!(
        reason(call(
            &mut world,
            "editor.retarget_write_bvh",
            json!({ "bvh": "clips/outside.bvh" })
        )),
        "retarget_bvh_not_bvh",
        "BVH outside assets/ is refused"
    );
    assert_eq!(
        reason(call(
            &mut world,
            "editor.retarget_write_bvh",
            json!({ "bvh": "assets/anim/unimported.bvh" })
        )),
        "asset_not_imported",
        "BVH without .meta is refused"
    );
    assert_eq!(
        reason(call(
            &mut world,
            "editor.retarget_write_bvh",
            json!({ "bvh": "assets/anim/other.bvh" })
        )),
        "retarget_bvh_joint_missing",
        "BVH missing a mapped source joint is refused"
    );

    call(&mut world, "editor.retarget_write_bvh", json!({})).expect("write");
    let meta =
        regia_asset::MetaSidecar::from_ron(&std::fs::read(regia_asset::meta_path_for(&bvh)).expect("meta"))
            .expect("parse meta");
    let parsed = BvhImportSettings::try_from_meta_string(meta.settings.as_deref()).expect("settings");
    assert!(
        (parsed.unit_scale - 0.01).abs() < 1e-6,
        "existing unit_scale setting survived merge: {}",
        parsed.unit_scale
    );
    let retarget = parsed.retarget.expect("retarget present");
    assert_eq!(retarget.bone_map.get("LegA").map(String::as_str), Some("Right"));
    assert_eq!(
        retarget.setup.as_deref(),
        Some(setup_path),
        "existing setup path must survive editor.retarget_write_bvh"
    );
    assert!(crate::command::undo_world(&mut world));
    let undone_meta =
        regia_asset::MetaSidecar::from_ron(&std::fs::read(regia_asset::meta_path_for(&bvh)).expect("meta"))
            .expect("parse undone meta");
    let undone = BvhImportSettings::try_from_meta_string(undone_meta.settings.as_deref()).expect("undone");
    assert_eq!(
        undone.retarget.expect("retarget").setup.as_deref(),
        Some(setup_path),
        "undo keeps existing setup path"
    );
    assert!(crate::command::redo_world(&mut world));
    let redone_meta =
        regia_asset::MetaSidecar::from_ron(&std::fs::read(regia_asset::meta_path_for(&bvh)).expect("meta"))
            .expect("parse redone meta");
    let redone = BvhImportSettings::try_from_meta_string(redone_meta.settings.as_deref()).expect("redone");
    assert_eq!(
        redone.retarget.expect("retarget").setup.as_deref(),
        Some(setup_path),
        "redo keeps existing setup path"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn ani_16_retarget_panel_previews_target_skinned_mesh() {
    let root = regia_test_utils::unique_temp_dir("retarget-skinned-preview");
    let bvh = root.join("assets/anim/legs.bvh");
    let target = root.join("rigs/target_skinned.glb");
    for (path, bytes) in [
        (&bvh, LEGS_BVH.as_bytes().to_vec()),
        (&target, target_skinned_glb()),
    ] {
        std::fs::create_dir_all(path.parent().expect("parent")).expect("folder");
        std::fs::write(path, bytes).expect("fixture");
    }
    let mut world = World::new();
    world.insert_resource(EditorProject {
        root: Some(root.clone()),
    });
    call(
        &mut world,
        "editor.retarget_open",
        json!({ "source": "assets/anim/legs.bvh", "target": "rigs/target_skinned.glb" }),
    )
    .expect("open");
    for (role, source_joint, target_joint) in [
        ("pelvis", "Hips", "Pelvis"),
        ("leg_a", "LegA", "Right"),
        ("leg_b", "LegB", "Left"),
    ] {
        call(
            &mut world,
            "editor.retarget_map_set",
            json!({ "role": role, "source": source_joint, "target": target_joint }),
        )
        .expect("map");
    }
    let (mesh_path, target_skeleton) = {
        let panel = world.resource::<RetargetPanel>();
        let target_rig = panel.target.as_ref().expect("target rig");
        (
            target_rig
                .mesh_source
                .clone()
                .expect("target glTF supplies a mesh source"),
            target_rig.skeleton.clone(),
        )
    };
    let preview_mesh = super::super::super::preview_mesh::MeshSource::Gltf(mesh_path)
        .prepare(&target_skeleton)
        .expect("skinned preview mesh loads for the retarget target");
    let (start_globals, end_globals) = {
        let mut panel = world.resource_mut::<RetargetPanel>();
        let (_, start) = panel.preview_globals(0.0).expect("start pose");
        let (_, end) = panel.preview_globals(0.2).expect("end pose");
        (start, end)
    };
    let start_palette = preview_mesh.palette(&start_globals).expect("start palette");
    let end_palette = preview_mesh.palette(&end_globals).expect("end palette");
    assert_eq!(start_palette.len(), 3);
    assert_eq!(end_palette.len(), 3);
    // Slot 2 is `Right`, mapped from the swinging `LegA`: its skin matrix must move from start to end.
    let diff: f32 = start_palette[2]
        .m
        .iter()
        .flatten()
        .zip(end_palette[2].m.iter().flatten())
        .map(|(a, b)| (a - b).abs())
        .sum();
    assert!(
        diff > 0.5,
        "retargeted BVH pose drives the target skinned mesh palette (Right delta {diff})"
    );
    let _ = std::fs::remove_dir_all(&root);
}

const SETUP: &str = "assets/retarget/legs.retarget.ron";

/// A cooked project (`assets/anim/legs.bvh` with lossless clips, `rigs/target.glb`) with the crossed
/// legs mapped in the panel and a rest offset on the leg that moves. The map is not saved yet.
fn setup_project(tag: &str) -> (PathBuf, PathBuf, World) {
    let root = regia_test_utils::unique_temp_dir(tag);
    let bvh = root.join("assets/anim/legs.bvh");
    let target = root.join("rigs/target.glb");
    for (path, bytes) in [(&bvh, LEGS_BVH.as_bytes().to_vec()), (&target, target_glb())] {
        std::fs::create_dir_all(path.parent().expect("parent")).expect("folder");
        std::fs::write(path, bytes).expect("fixture");
    }
    std::fs::create_dir_all(root.join("assets/retarget")).expect("setup folder");
    crate::asset_ops_agent::cook_for_job(&root).expect("initial cook");
    crate::asset_ops_agent::set_import_settings_at(
        &root,
        "assets/anim/legs.bvh",
        Some("(lossless_clips: true)"),
    )
    .expect("lossless, so a cooked clip compares exactly");
    let mut world = World::new();
    world.insert_resource(EditorProject {
        root: Some(root.clone()),
    });
    call(
        &mut world,
        "editor.retarget_open",
        json!({ "source": "assets/anim/legs.bvh", "target": "rigs/target.glb" }),
    )
    .expect("open");
    for (role, source, target) in [
        ("hips", "Hips", "Pelvis"),
        ("leftUpperLeg", "LegA", "Right"),
        ("rightUpperLeg", "LegB", "Left"),
    ] {
        call(
            &mut world,
            "editor.retarget_map_set",
            json!({ "role": role, "source": source, "target": target }),
        )
        .expect("map");
    }
    offset_moving_leg(&mut world, 25.0);
    (root, bvh, world)
}

fn offset_moving_leg(world: &mut World, degrees: f32) {
    call(
        world,
        "editor.retarget_map_set",
        json!({ "chain": "left_leg", "rest_offset_deg": [0.0, 0.0, degrees] }),
    )
    .expect("offset");
}

fn save_setup(world: &mut World) {
    call(world, "editor.retarget_save", json!({ "path": SETUP })).expect("save");
}

fn written_retarget(bvh: &Path) -> BvhRetarget {
    let meta =
        regia_asset::MetaSidecar::from_ron(&std::fs::read(regia_asset::meta_path_for(bvh)).expect("meta"))
            .expect("meta parses");
    BvhImportSettings::try_from_meta_string(meta.settings.as_deref())
        .expect("settings")
        .retarget
        .expect("retarget")
}

/// What the runtime retargeter bakes with the setup file at `path`.
fn runtime_bake(path: &Path) -> AnimationClip {
    let settings = BvhImportSettings {
        lossless_clips: true,
        ..Default::default()
    };
    let import = convert_bvh(LEGS_BVH.as_bytes(), "legs", &settings).expect("bvh");
    let target = regia_asset_pipeline::gltf_anim::import_gltf_animation(
        &target_glb(),
        &regia_asset_pipeline::gltf_anim::GltfAnimSettings::default(),
    )
    .expect("target")
    .skins
    .remove(0)
    .skeleton;
    let setup = RetargetSetup::from_ron_str(&std::fs::read_to_string(path).expect("setup")).expect("setup");
    let mut clip = setup
        .build(&import.skeleton, &target)
        .expect("fits")
        .retarget_clip(&import.clip);
    clip.name = import.clip.name;
    clip
}

#[test]
fn kib_bvh_retarget_cook_panel_setup_bakes_into_the_cook_cache() {
    let (root, bvh, mut world) = setup_project("retarget-bvh-setup");
    save_setup(&mut world);
    let result = call(&mut world, "editor.retarget_write_bvh", json!({})).expect("write");
    assert_eq!(result["errors"], json!([]), "{result}");
    assert_eq!(written_retarget(&bvh).setup.as_deref(), Some(SETUP));
    assert_eq!(result["setup"], SETUP, "{result}");
    assert_eq!(result["unsaved_edits"], false, "{result}");

    let cache = regia_asset::cooked_cache_dir(&root, regia_asset_pipeline::host_platform());
    let manifest = regia_asset::AssetManifest::read_from_cache(&cache)
        .expect("manifest")
        .expect("present");
    assert!(
        manifest
            .id_for_path("assets/anim/legs.bvh#retarget/legs")
            .is_some(),
        "the bake is an asset of the cook cache"
    );
    let first = cooked_retarget_clip(&root, &bvh, "legs").expect("bake");
    assert_eq!(first, runtime_bake(&root.join(SETUP)));

    // The panel saves a new offset: the next cook follows the file, without another write.
    offset_moving_leg(&mut world, -35.0);
    save_setup(&mut world);
    let report = crate::asset_ops_agent::cook_for_job(&root).expect("cook");
    // The setup file itself is listed as a raw file without an importer.
    let failures: Vec<_> = report
        .errors
        .iter()
        .filter(|(_, error)| !crate::launch::is_benign_cook_error(error))
        .collect();
    assert!(failures.is_empty(), "{failures:?}");
    let second = cooked_retarget_clip(&root, &bvh, "legs").expect("bake");
    assert_ne!(second, first, "the saved edit reaches the bake");
    assert_eq!(second, runtime_bake(&root.join(SETUP)));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn kib_bvh_retarget_cook_write_reports_edits_the_setup_file_lacks() {
    let (root, bvh, mut world) = setup_project("retarget-bvh-unsaved");
    let result = call(&mut world, "editor.retarget_write_bvh", json!({})).expect("write");
    assert_eq!(result["setup"], Value::Null, "never saved: {result}");
    assert_eq!(result["unsaved_edits"], true, "{result}");
    assert_eq!(written_retarget(&bvh).setup, None);

    save_setup(&mut world);
    call(&mut world, "editor.retarget_write_bvh", json!({})).expect("write");
    let saved = runtime_bake(&root.join(SETUP));
    offset_moving_leg(&mut world, 60.0);
    let result = call(&mut world, "editor.retarget_write_bvh", json!({})).expect("write");
    assert_eq!(result["setup"], SETUP, "{result}");
    assert_eq!(result["unsaved_edits"], true, "{result}");
    assert_eq!(cooked_retarget_clip(&root, &bvh, "legs"), Some(saved));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn kib_bvh_retarget_cook_write_refuses_a_setup_that_does_not_fit() {
    let (root, bvh, mut world) = setup_project("retarget-bvh-bad-setup");
    save_setup(&mut world);
    let good = std::fs::read_to_string(root.join(SETUP)).expect("setup");
    let other = "assets/retarget/other.retarget.ron";
    std::fs::write(root.join(other), good.replace("\"Right\"", "\"Tail\"")).expect("other setup");
    let before = std::fs::read(regia_asset::meta_path_for(&bvh)).expect("meta");
    for bad in [other, "assets/retarget/absent.retarget.ron", "rigs/target.glb"] {
        assert_eq!(
            reason(call(
                &mut world,
                "editor.retarget_write_bvh",
                json!({ "setup": bad })
            )),
            "retarget_bvh_bad_setup",
            "{bad}"
        );
    }
    assert_eq!(
        std::fs::read(regia_asset::meta_path_for(&bvh)).expect("meta"),
        before,
        "a refusal writes nothing"
    );

    call(&mut world, "editor.retarget_write_bvh", json!({ "setup": SETUP })).expect("named setup");
    assert_eq!(written_retarget(&bvh).setup.as_deref(), Some(SETUP));
    let result = call(&mut world, "editor.retarget_write_bvh", json!({ "setup": null })).expect("cleared");
    assert_eq!(result["setup"], Value::Null, "{result}");
    assert_eq!(written_retarget(&bvh).setup, None, "null drops the setup");
    let _ = std::fs::remove_dir_all(&root);
}
