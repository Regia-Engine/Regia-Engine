// SPDX-License-Identifier: MPL-2.0
//! Every garment case of the `physics.cloth_*` methods: what they answer, what they change, and each refusal with
//! its reason. The learned solver runs on its CPU reference.

#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_framework::cloth::ClothGluePlugin;
use regia_framework::cloth::garment::{GarmentSim, GarmentState, LearnedClothBackend};
use regia_physics::cloth::asset::{MapData, MeshRef, SimMeshInput};
use regia_physics::cloth::garment::learned_drive::LearnedDevice;
use regia_physics::cloth::garment::lod::{GarmentAsset, GarmentLayerMesh, GarmentMeshes};
use regia_physics::cloth::garment::{
    GARMENT_FORMAT_VERSION, GarmentCollision, GarmentLayerSource, GarmentSolverChoice, GarmentSource,
    LearnedClothParams, ModelRef, PatternRestKind, RestDihedralMode, default_xpbd_fallback,
};
use regia_physics::cloth::learned::weights::ClothNetWeights;

use crate::cloth::install_cloth_methods;
use crate::extension::AgentExtension;
use crate::protocol::RpcError;

const HZ: f64 = 62.5;
const MODEL: &str = "models/test.clothnet.bin";

/// The trained model the test garment names.
fn model_ref() -> ModelRef {
    ModelRef {
        path: MODEL.to_owned(),
        blake3: "0".repeat(64),
    }
}

/// Two crossing squares when `crossed`, else one square; the first two vertices are pinned.
fn garment(solver: GarmentSolverChoice, crossed: bool) -> Arc<GarmentAsset> {
    let mut mesh = SimMeshInput {
        positions: vec![
            Vec3::new(0.0, 0.0, 0.0),
            Vec3::new(0.2, 0.0, 0.0),
            Vec3::new(0.0, -0.2, 0.0),
            Vec3::new(0.2, -0.2, 0.0),
        ],
        triangles: vec![[0, 2, 1], [1, 2, 3]],
        ..SimMeshInput::default()
    };
    if crossed {
        mesh.positions.extend([
            Vec3::new(0.05, -0.05, -0.1),
            Vec3::new(0.05, -0.05, 0.1),
            Vec3::new(0.05, -0.15, 0.0),
        ]);
        mesh.triangles.push([4, 5, 6]);
    }
    let needs_model = solver.needs_model();
    let source = GarmentSource {
        format_version: GARMENT_FORMAT_VERSION,
        name: "patch".to_owned(),
        skeleton: None,
        solver,
        model: needs_model.then(model_ref),
        layers: vec![GarmentLayerSource {
            name: "patch".to_owned(),
            layer_index: 0,
            sim_mesh: MeshRef {
                source: "patch.glb".to_owned(),
                node: "Patch".to_owned(),
            },
            render_mesh: None,
            layer_gap: 0.004,
            pattern_rest: PatternRestKind::RestMesh3d,
            rest_dihedrals: RestDihedralMode::Flat,
            maps: BTreeMap::from([(
                "pin".to_owned(),
                MapData::Sparse {
                    default: 0.0,
                    entries: vec![(0, 1.0), (1, 1.0)],
                },
            )]),
            attach_slack: 0.0,
            attach_damping: 0.0,
            joint_pins: Vec::new(),
        }],
        stitches: Vec::new(),
        tets: None,
        collision: GarmentCollision::default(),
        learned_params: LearnedClothParams {
            dt: 1.0 / 62.5,
            substeps: 1,
            iterations: 3,
            min_iterations: 1,
            gravity_scale: 0.0,
            ..LearnedClothParams::default()
        },
        xpbd_fallback: default_xpbd_fallback(),
        lods: Vec::new(),
    };
    let meshes = GarmentMeshes {
        layers: vec![GarmentLayerMesh {
            sim: mesh,
            render: None,
        }],
        ..GarmentMeshes::default()
    };
    Arc::new(GarmentAsset::cook(&source, &meshes, None).expect("the patch cooks"))
}

fn app() -> App {
    let mut app = App::new();
    let mut fixed = FixedTime::default();
    fixed.hz = HZ;
    app.add_plugins(MinimalPlugins)
        .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
            1.0 / HZ,
        )))
        .insert_resource(fixed)
        .add_plugins(ClothGluePlugin);
    install_cloth_methods(app.world_mut());
    app
}

/// The learned solver on the CPU reference, with weights that keep the cloth still.
fn with_model(app: &mut App) {
    let seeded = ClothNetWeights::seeded_random(1);
    let still = ClothNetWeights::new(vec![0.0; seeded.parameter_count()], seeded.meta().clone())
        .expect("weights of the right size");
    let mut backend = app.world_mut().resource_mut::<LearnedClothBackend>();
    backend.set_device(Some(LearnedDevice::Reference));
    backend.insert_model(&model_ref(), Arc::new(still));
    backend.ms_per_iteration = Some(0.1);
}

fn hang(app: &mut App, asset: Arc<GarmentAsset>) -> Entity {
    app.world_mut()
        .spawn((
            GarmentSim::new(asset),
            regia_scene::Transform::default(),
            regia_scene::GlobalTransform::default(),
        ))
        .id()
}

fn steps(app: &mut App, count: usize) {
    for _ in 0..count {
        app.update();
    }
}

fn call(app: &mut App, method: &str, params: Value) -> Result<Value, RpcError> {
    let handler = app
        .world()
        .resource::<AgentExtension>()
        .method(method)
        .map(|(_, handler)| handler)
        .expect("registered");
    handler(app.world_mut(), &params)
}

/// `data.code` and `data.reason` of a refusal.
fn reason(result: Result<Value, RpcError>) -> (String, String) {
    let data = result.expect_err("refused").data.expect("data");
    let text = |key: &str| data[key].as_str().unwrap_or_default().to_owned();
    (text("code"), text("reason"))
}

fn refused(reason: &str) -> (String, String) {
    ("F0002".to_owned(), reason.to_owned())
}

fn inspect(app: &mut App, entity: Entity, more: Value) -> Value {
    let mut params = json!({ "target": { "entity": entity.to_bits() } });
    if let (Value::Object(params), Value::Object(more)) = (&mut params, more) {
        params.extend(more);
    }
    let result = call(app, "physics.cloth_inspect", params).expect("inspect");
    assert_eq!(result["solvers"].as_array().map(Vec::len), Some(1), "{result}");
    result
}

#[test]
fn cloth_methods_success_and_errors() {
    let mut app = app();
    with_model(&mut app);
    let entity = hang(&mut app, garment(GarmentSolverChoice::Auto, false));
    let target = json!({ "entity": entity.to_bits() });
    steps(&mut app, 4);

    // physics.cloth_inspect: the learned solver runs, and the row says so.
    let result = inspect(
        &mut app,
        entity,
        json!({ "particles": { "from": 1, "count": 2 } }),
    );
    let row = &result["solvers"][0];
    assert_eq!(row["name"], format!("garment:{}", entity.to_bits()));
    assert_eq!(row["kind"], "garment");
    assert_eq!(row["solver"], "learned_gpu", "{row}");
    assert_eq!(row["requested_solver"], "auto");
    assert_eq!(row["fallback_level"], 0);
    assert!(row["fallback_reason"].is_null());
    assert_eq!(
        row["iteration_budget"],
        json!({ "min": 1, "max": 3, "active": row["iterations"] })
    );
    assert!(row["intersections"].is_null(), "only counted when asked");
    assert_eq!(row["nan_faults"], 0);
    assert_eq!(row["particles"].as_array().map(Vec::len), Some(2));
    assert_eq!(row["replay_digest"].as_str().map(str::len), Some(16));
    assert_eq!(row["instance"]["entity"], entity.to_bits());
    assert_eq!(row["instance"]["asset"], "patch");
    assert!(row["instance"]["problem"].is_null());
    assert_eq!(result["learned_budget"]["active_learned_characters"], 1);
    assert!(result["learned_budget"]["used_gpu_ms"].as_f64().expect("number") > 0.0);
    // The name works as a target too, and without one the garment is listed.
    for params in [
        json!({ "target": { "name": row["name"] } }),
        json!({ "check_intersections": true }),
    ] {
        let listed = call(&mut app, "physics.cloth_inspect", params).expect("inspect");
        assert_eq!(listed["solvers"][0]["name"], row["name"]);
    }
    assert_eq!(
        reason(call(
            &mut app,
            "physics.cloth_inspect",
            json!({ "target": target, "particles": { "from": 99 } }),
        )),
        refused("cloth_particle_out_of_range")
    );
    assert_eq!(
        reason(call(
            &mut app,
            "physics.cloth_inspect",
            json!({ "check_intersections": 1 }),
        )),
        refused("cloth_bad_param")
    );

    // physics.cloth_set_params: every key, then back to the asset's values.
    let patch =
        json!({ "solver": "xpbd", "learned_iterations": 2, "dat": false, "learned_max_distance": 4.0 });
    let set = call(
        &mut app,
        "physics.cloth_set_params",
        json!({ "target": target, "patch": patch }),
    )
    .expect("set");
    assert_eq!(set["params"], patch);
    assert_eq!(
        set["applied"],
        json!(["dat", "learned_iterations", "learned_max_distance", "solver"])
    );
    steps(&mut app, 2);
    let row = inspect(&mut app, entity, json!({}))["solvers"][0].clone();
    assert_eq!(row["solver"], "xpbd");
    assert_eq!(row["requested_solver"], "xpbd");
    assert_eq!(row["fallback_level"], 1);
    assert!(row["residual"].is_null() && row["gpu_ms"].is_null());
    let back =
        json!({ "solver": null, "learned_iterations": null, "dat": null, "learned_max_distance": null });
    let set = call(
        &mut app,
        "physics.cloth_set_params",
        json!({ "target": target, "patch": back }),
    )
    .expect("set");
    assert_eq!(
        set["params"],
        json!({ "solver": "auto", "learned_iterations": 3, "dat": true, "learned_max_distance": 15.0 })
    );
    for patch in [
        json!({ "solver": "gpu" }),
        json!({ "solver": 1 }),
        json!({ "learned_iterations": 0 }),
        json!({ "learned_iterations": 31 }),
        json!({ "dat": "yes" }),
        json!({ "learned_max_distance": 0.0 }),
        json!({ "damping": 0.1 }),
        // The first key is good and the second is not, so neither applies.
        json!({ "dat": false, "learned_max_distance": -1.0 }),
    ] {
        assert_eq!(
            reason(call(
                &mut app,
                "physics.cloth_set_params",
                json!({ "target": target, "patch": patch }),
            )),
            refused("cloth_bad_param"),
            "{patch}"
        );
    }
    assert_eq!(
        app.world().get::<GarmentSim>(entity).expect("garment").dat,
        None,
        "a refused patch changes nothing"
    );

    // physics.cloth_reset.
    let reset = call(&mut app, "physics.cloth_reset", json!({ "target": target })).expect("reset");
    assert!(reset["state"].is_string(), "{reset}");
    steps(&mut app, 1);
    let row = inspect(&mut app, entity, json!({}))["solvers"][0].clone();
    assert_eq!(row["state"], "settling");
    let gone = json!({ "target": { "name": "garment:123456" } });
    assert_eq!(
        reason(call(&mut app, "physics.cloth_reset", gone)),
        ("F0003".to_owned(), "cloth_not_found".to_owned())
    );
}

#[test]
fn a_fabric_goes_on_a_garment_and_comes_off_again() {
    let mut app = app();
    let entity = hang(&mut app, garment(GarmentSolverChoice::Xpbd, false));
    steps(&mut app, 3);
    let target = json!({ "entity": entity.to_bits() });
    let set = |app: &mut App, fabric: Value| {
        call(
            app,
            "physics.cloth_set_params",
            json!({ "target": target, "patch": { "fabric": fabric } }),
        )
    };
    let result = set(&mut app, json!("denim")).expect("set");
    assert_eq!(result["applied"], json!(["fabric"]));
    let echoed = result["params"]["fabric"].clone();
    assert_eq!(echoed["layers"]["patch"]["weight"], 400.0);
    steps(&mut app, 2);
    let masses = |app: &App| -> Vec<f32> {
        let state = app.world().get::<GarmentState>(entity).expect("state");
        assert!(state.problem().is_none(), "{:?}", state.problem());
        let garment = state.preview().expect("running").garment();
        garment.layer_masses().map(|(_, mass)| mass).collect()
    };
    // 0.04 m2 of 400 g/m2.
    let heavy = masses(&app);
    assert!((heavy[0] - 0.016).abs() < 1e-6, "{heavy:?}");
    assert_eq!(
        set(&mut app, echoed.clone()).expect("set")["params"]["fabric"],
        echoed
    );

    let unknown = set(&mut app, json!("tweed"));
    assert_eq!(reason(unknown), refused("cloth_fabric_unknown"));
    let wrong = set(&mut app, json!({ "layers": { "sleeve": "silk" } }));
    assert_eq!(reason(wrong), refused("cloth_bad_param"));
    steps(&mut app, 1);
    assert_eq!(masses(&app), heavy, "a refused patch changes nothing");

    let off = set(&mut app, Value::Null).expect("set");
    assert!(off["params"].get("fabric").is_none(), "{off}");
    steps(&mut app, 2);
    assert_ne!(masses(&app), heavy);

    let listed = call(&mut app, "physics.cloth_fabrics", json!({})).expect("listed");
    assert_eq!(listed["fabrics"][0]["name"], "light_cotton");
}

#[test]
fn cloth_set_budget_limits_and_refuses() {
    let mut app = app();
    with_model(&mut app);
    let entity = hang(&mut app, garment(GarmentSolverChoice::Auto, false));
    steps(&mut app, 2);
    let set = call(
        &mut app,
        "physics.cloth_set_budget",
        json!({ "max_gpu_ms": 1.5, "max_learned_characters": 0 }),
    )
    .expect("set");
    assert_eq!(set["max_gpu_ms"], 1.5);
    assert_eq!(set["max_learned_characters"], 0);
    assert!(set["used_gpu_ms"].is_number() && set["active_learned_characters"].is_number());
    steps(&mut app, 2);
    let result = inspect(&mut app, entity, json!({}));
    assert_eq!(result["solvers"][0]["solver"], "xpbd");
    assert_eq!(result["solvers"][0]["fallback_reason"], "character_cap");
    assert_eq!(result["learned_budget"]["active_learned_characters"], 0);
    // An absent field keeps its value.
    let same = call(&mut app, "physics.cloth_set_budget", json!({})).expect("read back");
    assert_eq!(
        (&same["max_gpu_ms"], &same["max_learned_characters"]),
        (&json!(1.5), &json!(0))
    );
    for params in [
        json!({ "max_gpu_ms": -0.1 }),
        json!({ "max_gpu_ms": "fast" }),
        json!({ "max_learned_characters": 257 }),
        json!({ "max_learned_characters": 1.5 }),
        json!({ "max_gpu_ms": 1.0, "max_learned_characters": -1 }),
    ] {
        assert_eq!(
            reason(call(&mut app, "physics.cloth_set_budget", params.clone())),
            refused("cloth_bad_param"),
            "{params}"
        );
    }
    let same = call(&mut app, "physics.cloth_set_budget", json!({})).expect("read back");
    assert_eq!(same["max_gpu_ms"], 1.5, "a refused call changes nothing");

    let mut bare = App::new();
    install_cloth_methods(bare.world_mut());
    assert_eq!(
        reason(call(&mut bare, "physics.cloth_set_budget", json!({}))),
        ("F0003".to_owned(), "cloth_plugin_missing".to_owned())
    );
}

#[test]
fn asking_for_the_learned_solver_says_why_it_cannot_run() {
    let ask = |entity: Entity| json!({ "target": { "entity": entity.to_bits() }, "patch": { "solver": "learned_gpu" } });
    let mut app = app();
    let entity = hang(&mut app, garment(GarmentSolverChoice::Auto, false));
    steps(&mut app, 2);
    assert_eq!(
        reason(call(&mut app, "physics.cloth_set_params", ask(entity))),
        refused("cloth_gpu_unavailable")
    );

    with_model(&mut app);
    call(&mut app, "physics.cloth_set_params", ask(entity)).expect("a device and a model");
    let plain = hang(&mut app, garment(GarmentSolverChoice::Xpbd, false));
    assert_eq!(
        reason(call(&mut app, "physics.cloth_set_params", ask(plain))),
        refused("cloth_bad_param"),
        "an XPBD garment names no model"
    );

    // Each way a model file is refused reaches the caller by its own code.
    let still = ClothNetWeights::seeded_random(1);
    for (error, code) in [
        (
            ClothNetWeights::from_bytes(b"not a model").expect_err("refused"),
            "clothnet_invalid",
        ),
        (
            regia_physics::cloth::learned::weights::ClothNetError::UnsupportedVersion(9),
            "clothnet_unsupported_version",
        ),
        (
            ClothNetWeights::from_bytes_with_hash(&still.to_bytes(), &"0".repeat(64))
                .expect_err("another file"),
            "clothnet_hash_mismatch",
        ),
    ] {
        app.world_mut()
            .resource_mut::<LearnedClothBackend>()
            .refuse_model(&model_ref(), &error);
        assert_eq!(
            reason(call(&mut app, "physics.cloth_set_params", ask(entity))),
            refused(code)
        );
        steps(&mut app, 2);
        let row = inspect(&mut app, entity, json!({}))["solvers"][0].clone();
        assert_eq!(row["solver"], "xpbd", "{code}");
        assert_eq!(row["fallback_reason"], code);
    }
}

#[test]
fn faults_and_intersections_show_in_inspect() {
    let mut app = app();
    with_model(&mut app);
    let crossed = hang(&mut app, garment(GarmentSolverChoice::Auto, true));
    let clean = hang(&mut app, garment(GarmentSolverChoice::Auto, false));
    steps(&mut app, 2);
    let check = json!({ "check_intersections": true });
    let count = |app: &mut App, entity| {
        inspect(app, entity, check.clone())["solvers"][0]["intersections"]
            .as_u64()
            .expect("counted")
    };
    assert!(count(&mut app, crossed) > 0, "the third triangle cuts the square");
    assert_eq!(count(&mut app, clean), 0);

    app.world_mut()
        .get_mut::<GarmentState>(clean)
        .expect("state")
        .inject_fault()
        .expect("runs on the learned solver");
    steps(&mut app, 2);
    let row = inspect(&mut app, clean, json!({}))["solvers"][0].clone();
    assert_eq!(row["nan_faults"], 1, "{row}");
    assert_eq!(row["solver"], "xpbd");
    assert_eq!(row["fallback_reason"], "nan_guard");
    let other = inspect(&mut app, crossed, json!({}))["solvers"][0].clone();
    assert_eq!(
        other["solver"], "learned_gpu",
        "its neighbor keeps the learned solver"
    );
}

#[test]
fn cloth_rows_have_the_same_solver_fields() {
    let mut app = app();
    let mut solver =
        regia_physics::cloth::ClothSolver::new(regia_physics::cloth::ClothConfig::default()).expect("solver");
    solver.add_particle(Vec3::Y, 1.0).expect("particle");
    app.world_mut()
        .resource_mut::<regia_physics::cloth::ClothSet>()
        .insert("plain", solver);
    let result = call(
        &mut app,
        "physics.cloth_inspect",
        json!({ "check_intersections": true }),
    )
    .expect("inspect");
    let row = &result["solvers"][0];
    assert_eq!(row["solver"], "xpbd");
    assert_eq!(row["requested_solver"], "xpbd");
    assert_eq!(row["fallback_level"], 1);
    assert_eq!(row["iterations"], row["iteration_budget"]["active"]);
    assert_eq!(row["intersections"], 0);
    assert_eq!(row["replay_digest"], row["digest"]);
    assert_eq!(
        reason(call(
            &mut app,
            "physics.cloth_set_params",
            json!({ "target": { "name": "plain" }, "patch": { "solver": "auto" } }),
        )),
        refused("cloth_bad_param"),
        "a plain cloth has no learned solver to choose"
    );
}
