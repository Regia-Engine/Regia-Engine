// SPDX-License-Identifier: MPL-2.0
//! Tests for project-wide shared material values (MAT-07, ADR-14897):
//! - AC 1: Two different materials reading one shared color entry both turn green on the next
//!   rendered frame when game code updates the entry, with zero new pipelines created.
//! - AC 5: Level-scope sets reset to asset defaults on level reload; project-scope sets keep
//!   their runtime values.
//! - AC 6: Reading a fifth distinct shared parameter set in one material fails compile with the
//!   binding-budget error naming the node.
//! - AC 7: Setting an unknown entry, mismatched type, or non-finite value returns an error
//!   without panicking.
//! - AC 8: Steady frames with no value changes perform zero GPU buffer uploads.

use std::collections::BTreeMap;

use regia_ecs::ecs::system::RunSystemOnce;
use regia_ecs::prelude::World;
use regia_matgraph::{
    MaterialGraph, MaterialParamSet, Node, ParamValue, SharedMaterialValues, SharedParamDecl,
    SharedParamScope, SharedSetResolution, SharedValueError, ValueType, compile_unvalidated,
    compile_with_shared_sets, compile_with_shared_sets_resolved, default_params, lab_material,
    reset_level_shared_values,
};
use regia_render::{
    DirectionalLightUniform, FrameQuality, FrameRenderer, LabMaterial, LabMesh, LabScene, LabVertex,
    RenderDevice,
};
use regia_scene::level::{LevelId, LevelLoaded};

/// MAT-07 core (AC 6): a `SharedParam` node emits a live lookup into the shared-values GPU table
/// rather than a zero stub, and reading a fifth distinct set in one material fails compile with
/// a binding-budget error naming the node.
#[test]
fn mat07_shared_param_reads_live_table_and_enforces_four_set_budget() {
    let mut graph = MaterialGraph::new("shared_tint_test");
    graph
        .shared_param_sets
        .insert("weather".into(), "assets/materials/weather.matparams.ron".into());
    graph.nodes.insert(
        "tint".into(),
        Node::SharedParam {
            set: "weather".into(),
            name: "tint".into(),
            ty: ValueType::Vec3,
        },
    );
    graph.output.base_color = Some("tint".into());

    let compiled = compile_unvalidated(&graph).expect("valid single-set shared param graph compiles");
    assert!(
        compiled.wgsl.contains("shared_params["),
        "SharedParam node must read from the shared_params uniform table, got:\n{}",
        compiled.wgsl
    );
    assert_eq!(compiled.shared_param_sets.len(), 1);
    assert_eq!(
        compiled.shared_param_sets[0].path,
        "assets/materials/weather.matparams.ron"
    );

    let mut over_budget = MaterialGraph::new("five_sets");
    for i in 1..=5 {
        let alias = format!("set_{i}");
        over_budget
            .shared_param_sets
            .insert(alias.clone(), format!("assets/materials/set_{i}.matparams.ron"));
        over_budget.nodes.insert(
            format!("p{i}"),
            Node::SharedParam {
                set: alias,
                name: "x".into(),
                ty: ValueType::Float,
            },
        );
    }
    over_budget
        .nodes
        .insert("s12".into(), Node::Add("p1".into(), "p2".into()));
    over_budget
        .nodes
        .insert("s34".into(), Node::Add("p3".into(), "p4".into()));
    over_budget
        .nodes
        .insert("s14".into(), Node::Add("s12".into(), "s34".into()));
    over_budget
        .nodes
        .insert("all".into(), Node::Add("s14".into(), "p5".into()));
    over_budget.output.roughness = Some("all".into());

    let err = compile_unvalidated(&over_budget)
        .expect_err("reading a fifth shared parameter set must fail compile");
    assert!(
        err.0
            .iter()
            .any(|e| e.node.as_deref() == Some("p5") && e.message.contains("4")),
        "expected binding-budget error naming node `p5`, got: {err:?}"
    );
}

/// AC 5: Level-scope sets reset to asset defaults when `LevelLoaded` fires; project-scope sets
/// retain their runtime values across level reloads.
#[test]
fn mat07_level_scope_resets_on_reload_project_scope_persists() {
    let mut world = World::new();
    world.init_resource::<regia_ecs::ecs::message::Messages<LevelLoaded>>();

    let mut project_set = MaterialParamSet::new("project_globals");
    project_set
        .params
        .push(SharedParamDecl::new("season", ParamValue::Float(0.0)));

    let mut level_set = MaterialParamSet::new("level_fog");
    level_set
        .params
        .push(SharedParamDecl::new("fog_density", ParamValue::Float(0.1)));

    let mut shared = SharedMaterialValues::new();
    shared
        .register_set(
            "assets/project.matparams.ron",
            project_set,
            SharedParamScope::Project,
        )
        .expect("register project set");
    shared
        .register_set("assets/level.matparams.ron", level_set, SharedParamScope::Level)
        .expect("register level set");

    shared
        .set("assets/project.matparams.ron", "season", ParamValue::Float(0.75))
        .expect("override project value");
    shared
        .set(
            "assets/level.matparams.ron",
            "fog_density",
            ParamValue::Float(0.9),
        )
        .expect("override level value");
    world.insert_resource(shared);

    // Fire LevelLoaded and run the reset system.
    world.write_message(LevelLoaded {
        level: LevelId::default(),
        entities: 0,
    });
    world
        .run_system_once(reset_level_shared_values)
        .expect("run reset system");

    let shared = world.resource::<SharedMaterialValues>();
    assert_eq!(
        shared
            .get("assets/project.matparams.ron", "season")
            .expect("project value"),
        ParamValue::Float(0.75),
        "project-scope set must keep its runtime value across level reload"
    );
    assert_eq!(
        shared
            .get("assets/level.matparams.ron", "fog_density")
            .expect("level value"),
        ParamValue::Float(0.1),
        "level-scope set must reset to its asset default on level reload"
    );
}

/// AC 7 + missing-set fallback: unknown set/entry, type mismatch, and non-finite inputs return
/// structured errors without panicking; a missing set file compiles with baked fallback defaults
/// and a warning.
#[test]
fn mat07_unknown_entry_type_mismatch_non_finite_and_missing_set_fallback() {
    let mut set = MaterialParamSet::new("weather");
    set.params
        .push(SharedParamDecl::new("tint", ParamValue::Color([0.2, 0.4, 0.6])));
    set.params
        .push(SharedParamDecl::new("wetness", ParamValue::Float(0.3)));

    let mut shared = SharedMaterialValues::new();
    shared
        .register_set("weather", set, SharedParamScope::Project)
        .expect("register");

    assert!(matches!(
        shared.set("missing_set", "tint", ParamValue::Float(1.0)),
        Err(SharedValueError::UnknownSet(_))
    ));
    assert!(matches!(
        shared.set("weather", "does_not_exist", ParamValue::Float(1.0)),
        Err(SharedValueError::UnknownEntry { .. })
    ));
    assert!(matches!(
        shared.set("weather", "tint", ParamValue::Float(0.5)),
        Err(SharedValueError::TypeMismatch { .. })
    ));
    assert!(matches!(
        shared.set("weather", "wetness", ParamValue::Color([1.0, 0.0, 0.0])),
        Err(SharedValueError::TypeMismatch { .. })
    ));
    assert!(matches!(
        shared.set("weather", "wetness", ParamValue::Float(f32::NAN)),
        Err(SharedValueError::NonFinite { .. })
    ));

    // Entry id handle works even after live rename.
    let id = shared.entry_id("weather", "wetness").expect("id");
    shared
        .rename_entry_live("weather", "wetness", "rain_wetness")
        .expect("rename live");
    shared
        .set_by_id(id, ParamValue::Float(0.85))
        .expect("set by stable id after rename");
    assert_eq!(
        shared.get("weather", "rain_wetness").expect("get renamed"),
        ParamValue::Float(0.85)
    );

    // Missing set on disk compiles with baked last known default and records a warning.
    let mut g = MaterialGraph::new("fallback_test");
    g.shared_param_sets
        .insert("gone".into(), "assets/gone.matparams.ron".into());
    g.nodes.insert(
        "tint".into(),
        Node::SharedParam {
            set: "gone".into(),
            name: "tint".into(),
            ty: ValueType::Vec3,
        },
    );
    g.output.base_color = Some("tint".into());
    let mut resolved = BTreeMap::new();
    resolved.insert(
        "assets/gone.matparams.ron".to_string(),
        SharedSetResolution::Missing {
            fallbacks: BTreeMap::from([("tint".to_string(), ParamValue::Color([0.25, 0.5, 0.75]))]),
        },
    );
    let compiled = compile_with_shared_sets_resolved(&g, &BTreeMap::new(), &resolved)
        .expect("missing set compiles with fallback");
    assert!(
        !compiled.warnings.is_empty(),
        "missing set compile must emit a warning"
    );
    assert!(
        !compiled.wgsl.contains("shared_params["),
        "missing set must bake constant instead of reading shared_params"
    );
    assert!(
        compiled.wgsl.contains("vec3<f32>(0.25, 0.5, 0.75)"),
        "missing set must bake last known default, got:\n{}",
        compiled.wgsl
    );
}

fn quad_mesh(x_min: f32, x_max: f32) -> LabMesh {
    let mut mesh = LabMesh::unskinned();
    for (p, uv) in [
        ([x_min, -1.0, 0.0], [0.0, 1.0]),
        ([x_max, -1.0, 0.0], [1.0, 1.0]),
        ([x_max, 1.0, 0.0], [1.0, 0.0]),
        ([x_min, 1.0, 0.0], [0.0, 0.0]),
    ] {
        mesh.vertices
            .push(LabVertex::from_pos_normal_uv(p, [0.0, 0.0, 1.0], uv));
    }
    mesh.indices = vec![0, 1, 2, 0, 2, 3];
    mesh
}

fn two_quad_scene(mat_left: LabMaterial, mat_right: LabMaterial) -> LabScene {
    let mut left = quad_mesh(-1.2, -0.05);
    left.material = 0;
    let mut right = quad_mesh(0.05, 1.2);
    right.material = 1;
    LabScene {
        width: 64,
        height: 64,
        eye: [0.0, 0.0, 2.2],
        target: [0.0, 0.0, 0.0],
        fov_y: 0.9,
        near: 0.05,
        far: 20.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: false,
        exposure_ev: 12.0,
        ambient_lux: 0.0,
        double_sided: true,
        post: None,
        directional: DirectionalLightUniform::new([0.0, 0.0, -1.0], [1.0, 1.0, 1.0], 0.0),
        local_lights: Vec::new(),
        materials: vec![mat_left, mat_right],
        meshes: vec![left, right],
    }
}

fn pixel_at(pixels: &[u8], width: u32, x: u32, y: u32) -> [u8; 4] {
    let i = ((y * width + x) * 4) as usize;
    [pixels[i], pixels[i + 1], pixels[i + 2], pixels[i + 3]]
}

/// AC 1 & AC 8: Two distinct materials reading shared entry `tint` both render red initially,
/// stay flat in GPU upload count across unchanged frames, and both turn green on the next frame
/// when game code sets `tint` to green — with zero new pipelines created.
#[test]
fn mat07_two_materials_update_live_on_gpu_without_new_pipeline_and_zero_steady_uploads() {
    let Ok(device) = RenderDevice::headless() else {
        return;
    };

    let set_key = "assets/materials/weather.matparams.ron";
    let mut param_set = MaterialParamSet::new("weather");
    param_set
        .params
        .push(SharedParamDecl::new("wetness", ParamValue::Float(0.2)));
    param_set
        .params
        .push(SharedParamDecl::new("tint", ParamValue::Color([1.0, 0.0, 0.0])));

    let sets = BTreeMap::from([(set_key.to_string(), param_set.clone())]);

    // Material A: unlit base color directly from shared `tint`.
    let mut graph_a = MaterialGraph::new("mat_a");
    graph_a.shared_param_sets.insert("weather".into(), set_key.into());
    graph_a.shading.unlit = true;
    graph_a.nodes.insert(
        "tint".into(),
        Node::SharedParam {
            set: "weather".into(),
            name: "tint".into(),
            ty: ValueType::Vec3,
        },
    );
    graph_a.output.base_color = Some("tint".into());

    // Material B: distinct shader structure (multiplies shared `tint` by 1.0 and sets roughness),
    // guaranteeing two different pipeline keys.
    let mut graph_b = MaterialGraph::new("mat_b");
    graph_b.shared_param_sets.insert("w".into(), set_key.into());
    graph_b.shading.unlit = true;
    graph_b.nodes.insert(
        "tint".into(),
        Node::SharedParam {
            set: "w".into(),
            name: "tint".into(),
            ty: ValueType::Vec3,
        },
    );
    graph_b.nodes.insert("one".into(), Node::Float(1.0));
    graph_b
        .nodes
        .insert("scaled".into(), Node::Mul("tint".into(), "one".into()));
    graph_b.output.base_color = Some("scaled".into());
    graph_b.output.roughness = Some("one".into());

    let comp_a = compile_with_shared_sets(&graph_a, &BTreeMap::new(), &sets).expect("compile A");
    let comp_b = compile_with_shared_sets(&graph_b, &BTreeMap::new(), &sets).expect("compile B");
    assert_ne!(comp_a.key, comp_b.key, "two distinct material graphs");

    let mat_a =
        lab_material(&graph_a, &comp_a, default_params(&graph_a, 0.0), &BTreeMap::new()).expect("mat A");
    let mat_b =
        lab_material(&graph_b, &comp_b, default_params(&graph_b, 0.0), &BTreeMap::new()).expect("mat B");

    let mut shared = SharedMaterialValues::new();
    shared
        .register_set(set_key, param_set, SharedParamScope::Project)
        .expect("register");

    let mut renderer = FrameRenderer::new();
    shared.sync_to_renderer(&mut renderer).expect("initial sync");

    let scene = two_quad_scene(mat_a, mat_b);
    let frame_scene = scene.as_frame_scene_with_quality(FrameQuality::LAB);

    // Frame 1: both quads render red.
    let f1 = renderer.render_offscreen(&device, &frame_scene).expect("frame 1");
    let left_1 = pixel_at(&f1.pixels, 64, 16, 32);
    let right_1 = pixel_at(&f1.pixels, 64, 48, 32);
    assert!(
        left_1[0] > 180 && left_1[1] < 40 && left_1[2] < 40,
        "material A should render red initially, got {left_1:?}"
    );
    assert!(
        right_1[0] > 180 && right_1[1] < 40 && right_1[2] < 40,
        "material B should render red initially, got {right_1:?}"
    );

    let uploads_after_f1 = renderer.shared_param_upload_count();
    assert_eq!(uploads_after_f1, 1, "initial registration uploaded once");
    let pipes_after_f1 = regia_render::frame_path_counters().pipelines;

    // Frames 2 & 3 with no value changes: zero uploads (AC 8).
    shared.sync_to_renderer(&mut renderer).expect("noop sync 2");
    let _ = renderer.render_offscreen(&device, &frame_scene).expect("frame 2");
    shared.sync_to_renderer(&mut renderer).expect("noop sync 3");
    let _ = renderer.render_offscreen(&device, &frame_scene).expect("frame 3");
    assert_eq!(
        renderer.shared_param_upload_count(),
        uploads_after_f1,
        "steady frames with no value changes must not upload"
    );

    // Game code sets `tint` to green -> next frame turns BOTH materials green with zero new pipelines (AC 1).
    shared
        .set(set_key, "tint", ParamValue::Color([0.0, 1.0, 0.0]))
        .expect("set tint green");
    shared.sync_to_renderer(&mut renderer).expect("sync green");

    let f4 = renderer.render_offscreen(&device, &frame_scene).expect("frame 4");
    let left_4 = pixel_at(&f4.pixels, 64, 16, 32);
    let right_4 = pixel_at(&f4.pixels, 64, 48, 32);
    assert!(
        left_4[1] > 180 && left_4[0] < 40 && left_4[2] < 40,
        "material A should turn green on the next frame, got {left_4:?}"
    );
    assert!(
        right_4[1] > 180 && right_4[0] < 40 && right_4[2] < 40,
        "material B should turn green on the next frame, got {right_4:?}"
    );
    assert_eq!(
        renderer.shared_param_upload_count(),
        uploads_after_f1 + 1,
        "value change uploads exactly once"
    );
    assert_eq!(
        regia_render::frame_path_counters().pipelines,
        pipes_after_f1,
        "updating a shared value must create zero new pipelines"
    );
}
