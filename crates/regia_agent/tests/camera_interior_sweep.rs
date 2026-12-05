// SPDX-License-Identifier: MPL-2.0
//! `camera.interior_state` runs the sphere sweep over the loaded cooked world when the call passes
//! `feet` (KI-WD-026, ADR-10491; book/agents/interior-camera.md "Sphere sweep").
//!
//! Without the sweep the method would answer the blend-shortened eye: beside a wall 1 m from the
//! pivot that eye sits 2.5 m out, through the wall.

use regia_agent::protocol::RpcError;
use regia_agent::terrain_mesh_layers::TerrainMeshLayers;
use regia_agent::{LocalReply, call_local};
use regia_app::prelude::*;
use regia_world_geom::WorldGeom;
use regia_world_geom::cook::{CookInputs, GroundInput, cook};
use regia_world_geom::cooked::{CookedTile, CookedTriangle, TriKind, encode_canonical};
use regia_world_geom::interior::{CameraInteriorParams, ChaseFrame, InteriorProfile, RampSpan};
use serde_json::{Value, json};

fn tri(index: u32, kind: TriKind, v: [[i32; 3]; 3]) -> CookedTriangle {
    CookedTriangle {
        v,
        kind,
        flags: 0,
        layer: 0,
        index,
        section: None,
        material: 0,
    }
}

fn slab(index: u32, kind: TriKind, y_mm: i32) -> [CookedTriangle; 2] {
    [
        tri(
            index,
            kind,
            [
                [-10_000, y_mm, -10_000],
                [10_000, y_mm, -10_000],
                [-10_000, y_mm, 10_000],
            ],
        ),
        tri(
            index + 1,
            kind,
            [
                [-10_000, y_mm, 10_000],
                [10_000, y_mm, -10_000],
                [10_000, y_mm, 10_000],
            ],
        ),
    ]
}

/// A floor at 0, a roof at 4 m and a wall at x = 1 m (z from -2 to 2 m), on a 32 m flat map.
fn walled_tube() -> WorldGeom {
    let input = GroundInput {
        lattice_n: 17,
        width_m: 32.0,
        offset_m: 0.0,
        step_m: 0.031_25,
        counts: vec![0; 17 * 17],
    };
    let mut cooked = cook(&CookInputs {
        document: b"(version: 1, ground_tile_cells: 16, layers: [])",
        ground: &input,
        terrain: None,
        read_file: &|_| Err("no sources".into()),
    })
    .expect("cook")
    .file
    .canonical;
    let mut triangles = Vec::new();
    triangles.extend(slab(0, TriKind::Floor, 0));
    triangles.extend(slab(2, TriKind::Roof, 4_000));
    triangles.push(tri(
        4,
        TriKind::Wall,
        [[1_000, 0, -2_000], [1_000, 4_000, -2_000], [1_000, 0, 2_000]],
    ));
    triangles.push(tri(
        5,
        TriKind::Wall,
        [[1_000, 4_000, -2_000], [1_000, 4_000, 2_000], [1_000, 0, 2_000]],
    ));
    cooked.tiles = vec![CookedTile {
        origin_mm: [0, 0],
        triangles,
    }];
    WorldGeom::from_canonical_bytes(&encode_canonical(&cooked).expect("encode")).expect("load")
}

fn with_world(geom: &WorldGeom) -> World {
    let mut world = World::new();
    world.insert_resource(Time::default());
    world.insert_resource(TerrainMeshLayers {
        geom: geom.clone(),
        state: geom.new_state(),
        report: None,
        bake: None,
        map: "tube".to_string(),
        sim_owned: false,
    });
    world
}

fn call(world: &mut World, params: Value) -> Result<Value, RpcError> {
    match call_local(world, "camera.interior_state", params, None) {
        LocalReply::Done(result) => result,
        LocalReply::Pending(_) => panic!("camera.interior_state answers in the call"),
    }
}

fn vec3(value: &Value) -> [f32; 3] {
    let a = value.as_array().expect("three numbers");
    [0, 1, 2].map(|i| a[i].as_f64().expect("number") as f32)
}

fn reason(err: &RpcError) -> String {
    err.data
        .as_ref()
        .and_then(|d| d.get("reason"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

const FEET: [f32; 3] = [0.0, 0.0, 0.0];
const PIVOT: [f32; 3] = [0.0, 1.7, 0.0];
const DESIRED: [f32; 3] = [8.0, 1.7, 0.0];
const DT: f32 = 1.0 / 60.0;

#[test]
fn feet_runs_the_sphere_sweep_and_stops_short_of_the_wall() {
    let geom = walled_tube();
    let params = CameraInteriorParams::default();
    let mut world = with_world(&geom);
    let first = call(
        &mut world,
        json!({ "dt_s": DT, "feet": FEET, "pivot": PIVOT, "desired": DESIRED }),
    )
    .expect("swept frame");
    let eye = vec3(&first["eye"]);
    assert!(
        eye[0] + params.interior_sphere_m < 1.0,
        "the swept eye crossed the wall: {eye:?} ({first})"
    );
    assert_eq!(first["swept"], true);

    // The same frame through the host's own profile: the method is `InteriorProfile::place`.
    let state = geom.new_state();
    let mut profile = InteriorProfile::new();
    let no_hole = |_: f32, _: f32| false;
    let ramps: &[RampSpan<'_>] = &[];
    let frame = |dt_s: f32| ChaseFrame {
        feet: FEET,
        pivot: PIVOT,
        desired: DESIRED,
        exterior: DESIRED,
        dt_s,
        hole_at: &no_hole,
        ramps,
    };
    let host_first = profile.place(&geom, &state, &frame(DT), &params);
    assert_eq!(eye, host_first.eye);
    assert_eq!(vec3(&first["look"]), host_first.look);

    // Round-tripping `state` (with the sweep's memory) follows the host's profile frame by frame.
    let mut carried = first["state"].clone();
    for _ in 0..20 {
        let next = call(
            &mut world,
            json!({ "dt_s": DT, "feet": FEET, "pivot": PIVOT, "desired": DESIRED, "state": carried }),
        )
        .expect("swept frame");
        let host = profile.place(&geom, &state, &frame(DT), &params);
        assert_eq!(vec3(&next["eye"]), host.eye);
        assert_eq!(next["zone"], host.zone.as_str());
        carried = next["state"].clone();
    }
    assert!(carried["boom_len_m"].is_number() || carried["boom_len_m"].is_null());
    assert_eq!(vec3(&carried["last_feet"]), FEET);
}

#[test]
fn feet_without_a_cooked_world_is_no_world_geom() {
    let mut world = World::new();
    world.insert_resource(Time::default());
    let err = call(
        &mut world,
        json!({ "dt_s": DT, "feet": FEET, "pivot": PIVOT, "desired": DESIRED }),
    )
    .expect_err("no geometry");
    assert_eq!(reason(&err), "no_world_geom");
    let err = call(
        &mut world,
        json!({ "feet": FEET, "pivot": PIVOT, "desired": DESIRED }),
    )
    .expect_err("feet without dt_s");
    assert_eq!(reason(&err), "interior_bad_state");
    let err = call(
        &mut world,
        json!({ "dt_s": DT, "exterior": DESIRED, "pivot": PIVOT, "desired": DESIRED }),
    )
    .expect_err("exterior without feet");
    assert_eq!(reason(&err), "interior_bad_state");
    // Without feet nothing changes: the shaped eye, no sweep, `swept` false.
    let plain = call(
        &mut world,
        json!({ "dt_s": DT, "pivot": PIVOT, "desired": DESIRED }),
    )
    .expect("shaped eye");
    assert_eq!(plain["swept"], false);
}
