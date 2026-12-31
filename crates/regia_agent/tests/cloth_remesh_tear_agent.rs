// SPDX-License-Identifier: MPL-2.0
//! Agent-protocol acceptance tests for re-meshed cloth tearing (ADR-17299):
//! `cloth.tear_get`, `cloth.tear_set`, the `"cloth.tear"` agent event stream record, and
//! `physics.cloth_preview` remeshed tearing bake readback.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use regia_agent::cloth::install_cloth_methods;
use regia_agent::events::{AgentEventLog, record_events};
use regia_agent::extension::AgentExtension;
use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_framework::cloth::garment::GarmentSim;
use regia_framework::cloth::{ClothGluePlugin, ClothGlueState, ClothSim};
use regia_physics::cloth::asset::{ClothSource, MapData, MeshRef, SimMeshInput};
use regia_physics::cloth::garment::lod::{GarmentAsset, GarmentLayerMesh, GarmentMeshes};
use regia_physics::cloth::garment::{
    GarmentLayerSource, GarmentSolverChoice, GarmentSource, PatternRestKind, RestDihedralMode,
    default_xpbd_fallback,
};
use regia_physics::cloth::{ClothAsset, ClothConfig, ClothGrid, ClothSet, ClothSolver};
use regia_scene::Transform;
use serde_json::{Value, json};

fn call_ext(
    world: &mut World,
    method: &str,
    params: &Value,
) -> Result<Value, regia_agent::protocol::RpcError> {
    let ext = world
        .get_resource::<AgentExtension>()
        .cloned()
        .expect("AgentExtension installed");
    let (_, handler) = ext.method(method).expect("method registered");
    handler(world, params)
}

fn reason_of(err: regia_agent::protocol::RpcError) -> String {
    err.data
        .as_ref()
        .and_then(|d| d.get("reason"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn sheet_mesh(cols: u32, rows: u32, spacing: f32) -> SimMeshInput {
    let mut mesh = SimMeshInput::default();
    for r in 0..=rows {
        for c in 0..=cols {
            mesh.positions
                .push(Vec3::new(c as f32 * spacing, r as f32 * spacing, 0.0));
            mesh.uvs.push([c as f32 / cols as f32, r as f32 / rows as f32]);
        }
    }
    let stride = cols + 1;
    for r in 0..rows {
        for c in 0..cols {
            let i = r * stride + c;
            mesh.triangles.push([i, i + 1, i + stride]);
            mesh.triangles.push([i + 1, i + stride + 1, i + stride]);
        }
    }
    mesh
}

#[test]
fn cloth_tear_get_and_set_work_on_cloth_solver_and_garment() {
    let mut world = World::new();
    install_cloth_methods(&mut world);

    // Without ClothPlugin / ClothSet: cloth_plugin_missing.
    let err = call_ext(
        &mut world,
        "cloth.tear_get",
        &json!({ "target": { "name": "flag" } }),
    )
    .expect_err("no plugin");
    assert_eq!(reason_of(err), "cloth_plugin_missing");

    // Add a ClothSet with one grid solver.
    let mut solver = ClothSolver::new(ClothConfig::default()).expect("config");
    solver
        .add_grid(&ClothGrid {
            origin: Vec3::ZERO,
            u_axis: Vec3::X,
            v_axis: Vec3::Y,
            columns: 5,
            rows: 5,
            spacing: 0.1,
            particle_mass: 0.05,
            stretch_compliance: 1e-3,
            shear_compliance: 1e-3,
            bend_compliance: 1e-2,
        })
        .expect("grid");
    let mut set = ClothSet::default();
    set.insert("flag", solver);
    world.insert_resource(set);

    let initial = call_ext(
        &mut world,
        "cloth.tear_get",
        &json!({ "target": { "name": "flag" } }),
    )
    .expect("tear_get");
    assert_eq!(initial["per_edge"], Value::Null);
    assert_eq!(initial["remesh"], Value::Null);
    assert_eq!(initial["stats"]["particles"], 25);
    assert_eq!(initial["stats"]["remesh_splits"], 0);

    // Configure both remesh and per_edge atomically.
    let updated = call_ext(
        &mut world,
        "cloth.tear_set",
        &json!({
            "target": { "name": "flag" },
            "remesh": {
                "enabled": true,
                "toughness": 1.4,
                "max_splits_per_step": 3,
                "max_added_particles": 128,
                "min_edge_length": 0.008,
                "snap_fraction": 0.15,
                "fallback_per_edge": true,
                "max_fallback_per_step": 2
            },
            "per_edge": { "strain": 1.8, "max_per_step": 5 }
        }),
    )
    .expect("tear_set");
    assert_eq!(updated["remesh"]["enabled"], true);
    assert!((updated["remesh"]["toughness"].as_f64().expect("f") - 1.4).abs() < 1e-5);
    assert_eq!(updated["remesh"]["max_splits_per_step"], 3);
    assert_eq!(updated["remesh"]["max_added_particles"], 128);
    assert_eq!(updated["remesh"]["fallback_per_edge"], true);
    assert_eq!(updated["remesh"]["max_fallback_per_step"], 2);
    assert!((updated["per_edge"]["strain"].as_f64().expect("f") - 1.8).abs() < 1e-5);
    assert_eq!(updated["per_edge"]["max_per_step"], 5);

    // Invalid call changes nothing.
    let bad = call_ext(
        &mut world,
        "cloth.tear_set",
        &json!({
            "target": { "name": "flag" },
            "remesh": { "toughness": 0.5 },
            "per_edge": { "strain": 3.0, "max_per_step": 1 }
        }),
    )
    .expect_err("bad toughness");
    assert_eq!(reason_of(bad), "cloth_bad_param");
    let after_bad = call_ext(
        &mut world,
        "cloth.tear_get",
        &json!({ "target": { "name": "flag" } }),
    )
    .expect("tear_get");
    assert_eq!(after_bad, updated);

    // Disable remesh with null.
    let cleared = call_ext(
        &mut world,
        "cloth.tear_set",
        &json!({ "target": { "name": "flag" }, "remesh": null }),
    )
    .expect("clear");
    assert_eq!(cleared["remesh"], Value::Null);
    assert_eq!(cleared["per_edge"]["max_per_step"], 5);

    // Unknown target returns cloth_not_found.
    let missing = call_ext(
        &mut world,
        "cloth.tear_get",
        &json!({ "target": { "name": "nope" } }),
    )
    .expect_err("missing");
    assert_eq!(reason_of(missing), "cloth_not_found");

    // Also works on a GarmentSim entity.
    let source = GarmentSource {
        format_version: 1,
        name: "shirt".to_owned(),
        skeleton: None,
        solver: GarmentSolverChoice::Xpbd,
        model: None,
        layers: vec![GarmentLayerSource {
            name: "cloth".to_owned(),
            layer_index: 0,
            sim_mesh: MeshRef {
                source: "s.glb".to_owned(),
                node: "S".to_owned(),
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
        collision: Default::default(),
        learned_params: Default::default(),
        xpbd_fallback: default_xpbd_fallback(),
        lods: Vec::new(),
    };
    let asset = Arc::new(
        GarmentAsset::cook(
            &source,
            &GarmentMeshes {
                layers: vec![GarmentLayerMesh {
                    sim: sheet_mesh(3, 3, 0.1),
                    render: None,
                }],
                ..Default::default()
            },
            None,
        )
        .expect("cook"),
    );
    let garment_entity = world.spawn(GarmentSim::new(asset)).id();
    let g_set = call_ext(
        &mut world,
        "cloth.tear_set",
        &json!({
            "target": { "entity": garment_entity.to_bits() },
            "remesh": { "enabled": true, "toughness": 1.35, "max_splits_per_step": 2 }
        }),
    )
    .expect("garment tear_set");
    assert_eq!(g_set["remesh"]["enabled"], true);
    assert_eq!(g_set["remesh"]["max_splits_per_step"], 2);
    let g_get = call_ext(
        &mut world,
        "cloth.tear_get",
        &json!({ "target": { "name": format!("garment:{}", garment_entity.to_bits()) } }),
    )
    .expect("garment tear_get");
    assert_eq!(g_get["remesh"]["max_splits_per_step"], 2);
}

#[test]
fn cloth_tear_events_reach_agent_event_stream() {
    // `events.list` advertises `cloth.tear`.
    let listed = regia_agent::events::list_events_json();
    let kinds: Vec<&str> = listed["events"]
        .as_array()
        .expect("events")
        .iter()
        .filter_map(|e| e["kind"].as_str())
        .collect();
    assert!(
        kinds.contains(&"cloth.tear"),
        "`cloth.tear` missing from events.list: {kinds:?}"
    );

    let mut app = App::new();
    app.add_plugins((
        regia_app::MinimalPlugins,
        regia_scene::ScenePlugin,
        regia_animation::prelude::AnimationPlugin,
        ClothGluePlugin,
    ));
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )));
    app.init_resource::<AgentEventLog>();
    app.add_systems(Last, record_events);
    install_cloth_methods(app.world_mut());

    let mesh = sheet_mesh(6, 6, 0.1);
    let ron = r#"(format_version: 1, name: "ev_flag", sim_mesh: (source: "f.glb", node: "F"),
            params: (substeps: 4, iterations: 1, gravity_scale: 0.0, stretch_compliance: 0.002, shear_compliance: 0.002))"#;
    let source = ClothSource::from_ron_str(ron).expect("parse");
    let asset = Arc::new(ClothAsset::cook(&source, &mesh, None, &[]).expect("cook"));
    let entity = app
        .world_mut()
        .spawn((ClothSim::new(asset), Transform::IDENTITY))
        .id();

    for _ in 0..3 {
        app.update();
    }
    let solver_name = app
        .world()
        .get::<ClothGlueState>(entity)
        .expect("state")
        .solver()
        .to_owned();
    {
        let mut set = app.world_mut().resource_mut::<ClothSet>();
        let solver = set.get_mut(&solver_name).expect("solver");
        for i in (0..=6).chain(42..=48) {
            solver.pin(i).expect("pin");
        }
    }

    // Arm remesh tearing with a small budget (1 split/step + fallback) via `cloth.tear_set`.
    call_ext(
        app.world_mut(),
        "cloth.tear_set",
        &json!({
            "target": { "entity": entity.to_bits() },
            "remesh": {
                "enabled": true,
                "toughness": 1.25,
                "max_splits_per_step": 1,
                "max_added_particles": 128,
                "fallback_per_edge": true,
                "max_fallback_per_step": 3
            }
        }),
    )
    .expect("tear_set");

    for _ in 0..50 {
        {
            let mut set = app.world_mut().resource_mut::<ClothSet>();
            let solver = set.get_mut(&solver_name).expect("solver");
            for i in 42..=48 {
                let p = solver.particles()[i].position;
                solver
                    .set_position(i, p + Vec3::new(0.005, 0.025, 0.0))
                    .expect("pull");
            }
        }
        app.update();
    }

    let records = app.world().resource::<AgentEventLog>().records_snapshot(200);
    let tear_records: Vec<_> = records.iter().filter(|r| r.kind == "cloth.tear").collect();
    assert!(
        !tear_records.is_empty(),
        "expected cloth.tear events in AgentEventLog"
    );
    assert!(
        tear_records.iter().any(|r| r.data["mode"] == "remesh"
            && r.data["entity"] == json!(entity.to_bits())
            && r.data["topology_version"].as_u64().unwrap_or(0) > 0),
        "expected remesh cloth.tear record: {tear_records:?}"
    );
    assert!(
        tear_records
            .iter()
            .any(|r| r.data["mode"] == "per_edge" && r.data["entity"] == json!(entity.to_bits())),
        "expected fallback per_edge cloth.tear record: {tear_records:?}"
    );
}

#[test]
fn cloth_preview_agent_method_supports_remesh_tear_bake_readback() {
    let mut world = World::new();
    install_cloth_methods(&mut world);

    let mesh = sheet_mesh(4, 4, 0.1);
    let positions: Vec<[f32; 3]> = mesh.positions.iter().map(Vec3::to_array).collect();
    let uvs = mesh.uvs.clone();
    let triangles = mesh.triangles.clone();
    let joints: Vec<[u16; 4]> = mesh
        .positions
        .iter()
        .map(|p| if p.y >= 0.39 { [1, 0, 0, 0] } else { [0, 0, 0, 0] })
        .collect();
    let weights = vec![[1.0f32, 0.0, 0.0, 0.0]; positions.len()];
    let pins: String = (0..=4)
        .chain(20..=24)
        .map(|i| format!("({i}, 1.0)"))
        .collect::<Vec<_>>()
        .join(", ");
    let garment = format!(
        r#"(format_version: 1, name: "preview_tear", solver: Xpbd,
            xpbd_fallback: (gravity_scale: 0.0, substeps: 4, iterations: 1),
            layers: [(
                name: "cloth",
                sim_mesh: (source: "p.glb", node: "P"),
                pattern_rest: RestMesh3d,
                rest_dihedrals: Flat,
                layer_index: 0,
                maps: {{ "pin": Sparse(default: 0.0, entries: [{pins}]) }}
            )])"#
    );
    let id = [
        1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
    ];
    let mut poses = Vec::new();
    for step in 0..45 {
        let mut pulled = id;
        pulled[12] = 0.008 * step as f32;
        pulled[13] = 0.02 * step as f32;
        poses.push(json!({ "joints": [id, pulled] }));
    }
    let req = json!({
        "garment": garment,
        "meshes": [{
            "positions": positions,
            "triangles": triangles,
            "uvs": uvs,
            "joints": joints,
            "weights": weights
        }],
        "skeleton": [
            { "name": "root", "inverse_bind": id },
            { "name": "pull", "inverse_bind": id }
        ],
        "poses": poses,
        "steps": 45,
        "remesh_tear": {
            "enabled": true,
            "toughness": 1.25,
            "max_splits_per_step": 4,
            "max_added_particles": 128
        }
    });

    let first = call_ext(&mut world, "physics.cloth_preview", &req).expect("preview");
    let second = call_ext(&mut world, "physics.cloth_preview", &req).expect("repeat");
    assert_eq!(first, second, "preview remeshed tearing must be deterministic");
    assert!(first["remesh_splits"].as_u64().unwrap_or(0) > 0, "{first}");
    assert!(first["topology_version"].as_u64().unwrap_or(0) > 0, "{first}");
    assert!(first["particles"].as_u64().unwrap_or(0) > 25, "{first}");
    assert_eq!(
        first["uvs"].as_array().expect("uvs").len(),
        first["particles"].as_u64().expect("p") as usize
    );
}
