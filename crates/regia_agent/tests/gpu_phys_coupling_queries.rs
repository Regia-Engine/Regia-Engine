// SPDX-License-Identifier: MPL-2.0
//! Agent-protocol acceptance tests for tier-1 GPU physics coupling and batched queries:
//! `gpu_physics.cast_rays`, `gpu_physics.shape_cast_batch`, `gpu_physics.overlap_batch`,
//! `gpu_physics.take_results`, `gpu_physics.take_impulses`, lockstep `play.expect` refusal,
//! and one-frame-late token lifecycle (`docs/specs/146-gpu-physics.md` §§ 5, 6, 8; ADR-16922).

use regia_agent::gpu_physics::GpuPhysicsResource;
use regia_agent::protocol::RpcError;
use regia_agent::{AgentConfig, AgentPermissions, LocalReply, call_local};
use regia_app::prelude::*;
use regia_phys_core::linalg::Vec3;
use regia_phys_core::{BodyDef, BodyType, Mode, Shape, ShapeDef, World as PhysWorld, WorldDef};
use serde_json::{Value, json};

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, RpcError> {
    match call_local(world, method, params, None) {
        LocalReply::Done(res) => res,
        LocalReply::Pending(_) => panic!("dispatcher deferred immediate method {method}"),
    }
}

fn error_code(res: &Result<Value, RpcError>) -> String {
    res.as_ref()
        .err()
        .and_then(|e| e.data.as_ref())
        .and_then(|d| d.get("code"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn agent_app() -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins).insert_resource(AgentPermissions {
        config: AgentConfig {
            rate_limit_per_second: 10_000,
            heavy_rate_limit_per_second: 10_000,
            ..AgentConfig::default()
        },
        source: None,
    });
    app
}

#[test]
fn lockstep_worlds_refuse_all_coupling_and_query_agent_methods() {
    let cases = [
        ("strict", GpuPhysicsResource::lockstep_strict()),
        ("detsim", GpuPhysicsResource::lockstep_detsim()),
        (
            "partner_game_sim",
            GpuPhysicsResource::lockstep_partner_game_sim(),
        ),
    ];

    for (label, res) in cases {
        let mut app = agent_app();
        app.insert_resource(res);

        let st = match call(app.world_mut(), "gpu_physics.status", json!({})) {
            Ok(v) => v,
            Err(err) => panic!("{label}: status errored: {err:?}"),
        };
        assert_eq!(st["mode"], json!("off"), "{label}");
        assert_eq!(st["reason"], json!("lockstep_refused"), "{label}");
        assert_eq!(st["buffer_creations"], json!(0), "{label}");
        assert_eq!(st["gpu_queries"], json!(0), "{label}");

        for (method, params) in [
            (
                "gpu_physics.cast_rays",
                json!({ "rays": [{ "origin": [0.0, 0.0, -5.0], "direction": [0.0, 0.0, 1.0], "max_distance": 10.0 }] }),
            ),
            (
                "gpu_physics.shape_cast_batch",
                json!({ "casts": [{ "shape": { "kind": "sphere", "radius": 0.5 }, "transform": { "position": [0.0, 0.0, -5.0] }, "displacement": [0.0, 0.0, 10.0] }] }),
            ),
            (
                "gpu_physics.overlap_batch",
                json!({ "queries": [{ "sphere": { "center": [0.0, 0.0, 0.0], "radius": 1.0 } }] }),
            ),
            ("gpu_physics.take_results", json!({ "token": "q_1" })),
            ("gpu_physics.take_impulses", json!({})),
        ] {
            let resp = call(app.world_mut(), method, params);
            assert_eq!(
                error_code(&resp),
                "lockstep_refused",
                "{label}: {method} must fail with lockstep_refused, got {resp:?}"
            );
        }

        let st_after = match call(app.world_mut(), "gpu_physics.status", json!({})) {
            Ok(v) => v,
            Err(err) => panic!("{label}: status after errored: {err:?}"),
        };
        assert_eq!(st_after["buffer_creations"], json!(0), "{label}");
        assert_eq!(st_after["gpu_queries"], json!(0), "{label}");
    }
}

#[test]
fn fast_world_batched_queries_and_impulses_round_trip_one_frame_late() {
    let mut phys_world = PhysWorld::new(WorldDef {
        mode: Mode::Fast,
        gravity: Vec3::ZERO,
        ..WorldDef::default()
    });
    let sph = phys_world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::ZERO,
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 1.0)),
        ))
        .expect("create sphere");
    let sph_gen = phys_world.body_generation(sph).unwrap_or(0);

    let mut app = agent_app();
    app.insert_resource(GpuPhysicsResource::new_no_compute(phys_world, false, false));

    let tag_res = call(
        app.world_mut(),
        "gpu_physics.tag_body",
        json!({ "body": sph.index(), "generation": sph_gen }),
    )
    .expect("tag_body");
    assert_eq!(tag_res["slot"], json!(0));

    // Submit ray, shape cast, and overlap batches on frame N.
    let ray_tok = call(
        app.world_mut(),
        "gpu_physics.cast_rays",
        json!({
            "rays": [
                { "origin": [0.0, 0.0, -5.0], "direction": [0.0, 0.0, 1.0], "max_distance": 10.0 },
                { "origin": [0.0, 10.0, -5.0], "direction": [0.0, 0.0, 1.0], "max_distance": 10.0 }
            ]
        }),
    )
    .expect("cast_rays")["token"]
        .as_str()
        .expect("token")
        .to_owned();

    let sc_tok = call(
        app.world_mut(),
        "gpu_physics.shape_cast_batch",
        json!({
            "casts": [
                {
                    "shape": { "kind": "sphere", "radius": 0.5 },
                    "transform": { "position": [0.0, 0.0, -5.0] },
                    "displacement": [0.0, 0.0, 10.0]
                },
                {
                    "shape": { "kind": "sphere", "radius": 0.5 },
                    "transform": { "position": [0.0, 0.0, -5.0] },
                    "displacement": [0.0, 0.0, 2.0]
                }
            ]
        }),
    )
    .expect("shape_cast_batch")["token"]
        .as_str()
        .expect("token")
        .to_owned();

    let ov_tok = call(
        app.world_mut(),
        "gpu_physics.overlap_batch",
        json!({
            "queries": [
                { "aabb": { "min": [-0.5, -0.5, -0.5], "max": [0.5, 0.5, 0.5] } },
                { "aabb": { "min": [5.0, 5.0, 5.0], "max": [6.0, 6.0, 6.0] } }
            ]
        }),
    )
    .expect("overlap_batch")["token"]
        .as_str()
        .expect("token")
        .to_owned();

    // Same frame: results_not_ready; forged token: unknown_token.
    assert_eq!(
        error_code(&call(
            app.world_mut(),
            "gpu_physics.take_results",
            json!({ "token": ray_tok })
        )),
        "results_not_ready"
    );
    assert_eq!(
        error_code(&call(
            app.world_mut(),
            "gpu_physics.take_results",
            json!({ "token": "forged_token_42" })
        )),
        "unknown_token"
    );

    // Advance one frame -> tokens become ready.
    app.world_mut()
        .resource_mut::<GpuPhysicsResource>()
        .advance_frame();

    let ray_out = call(
        app.world_mut(),
        "gpu_physics.take_results",
        json!({ "token": ray_tok }),
    )
    .expect("take ray results");
    assert_eq!(ray_out["ready"], json!(true));
    assert_eq!(ray_out["kind"], json!("ray"));
    assert_eq!(ray_out["hits"][0]["hit"], json!(true));
    assert_eq!(ray_out["hits"][1]["hit"], json!(false));

    let sc_out = call(
        app.world_mut(),
        "gpu_physics.take_results",
        json!({ "token": sc_tok }),
    )
    .expect("take shape cast results");
    assert_eq!(sc_out["ready"], json!(true));
    assert_eq!(sc_out["kind"], json!("shape_cast"));
    assert_eq!(sc_out["hits"][0]["hit"], json!(true));
    assert_eq!(sc_out["hits"][1]["hit"], json!(false));

    let ov_out = call(
        app.world_mut(),
        "gpu_physics.take_results",
        json!({ "token": ov_tok }),
    )
    .expect("take overlap results");
    assert_eq!(ov_out["ready"], json!(true));
    assert_eq!(ov_out["kind"], json!("overlap"));
    assert_eq!(ov_out["hits"][0]["slots"], json!([0]));
    assert_eq!(ov_out["hits"][1]["slots"], json!([]));

    // Consumed token returns unknown_token.
    assert_eq!(
        error_code(&call(
            app.world_mut(),
            "gpu_physics.take_results",
            json!({ "token": ray_tok })
        )),
        "unknown_token"
    );

    // take_impulses succeeds on Fast world and returns empty array when no contacts occurred.
    let imp_out = call(app.world_mut(), "gpu_physics.take_impulses", json!({})).expect("take_impulses");
    assert_eq!(imp_out["impulses"], json!([]));
}

/// One optional field of a batched query, with values it accepts and values it must refuse.
struct OptionalField<'a> {
    method: &'a str,
    /// The batch parameter that holds the entries.
    list: &'a str,
    /// An entry that is valid without the field.
    entry: &'a Value,
    field: &'a str,
    accepted: &'a [Value],
    refused: &'a [Value],
}

#[test]
fn a_wrong_typed_optional_query_field_is_refused_never_defaulted() {
    let ray = json!({ "origin": [0.0, 0.0, -5.0], "direction": [0.0, 0.0, 1.0], "max_distance": 10.0 });
    let cast = json!({
        "shape": { "kind": "sphere", "radius": 0.5 },
        "transform": { "position": [0.0, 0.0, -5.0] },
        "displacement": [0.0, 0.0, 10.0]
    });
    let sphere = json!({ "sphere": { "center": [0.0, 0.0, 0.0], "radius": 1.0 } });
    let flat_box = json!({ "kind": "aabb", "min": [0.0, 0.0, 0.0], "max": [1.0, 1.0, 1.0] });

    // The last refused mask is an integer that 32 bits cannot hold.
    let masks = [Value::Null, json!(u32::MAX)];
    let bad_masks = [
        json!("all"),
        json!(-1),
        json!(1.5),
        json!(true),
        json!([1]),
        json!(u64::from(u32::MAX) + 1),
    ];
    let max_hits = [Value::Null, json!(1), json!(1024)];
    let bad_max_hits = [
        json!("64"),
        json!(-1),
        json!(2.5),
        json!({}),
        json!(0),
        json!(1025),
    ];
    // A wrong-typed volume must not fall through to the entry's other, valid volume.
    let volumes = [Value::Null];
    let bad_volumes = [json!(5), json!("box"), json!([0.0, 1.0]), json!(true)];

    let mask_of = |method, list, entry| OptionalField {
        method,
        list,
        entry,
        field: "mask",
        accepted: &masks,
        refused: &bad_masks,
    };
    let overlap_field = |entry, field, accepted, refused| OptionalField {
        method: "gpu_physics.overlap_batch",
        list: "queries",
        entry,
        field,
        accepted,
        refused,
    };
    let cases = [
        mask_of("gpu_physics.cast_rays", "rays", &ray),
        mask_of("gpu_physics.shape_cast_batch", "casts", &cast),
        mask_of("gpu_physics.overlap_batch", "queries", &sphere),
        overlap_field(&sphere, "max_hits", &max_hits, &bad_max_hits),
        overlap_field(&sphere, "aabb", &volumes, &bad_volumes),
        overlap_field(&flat_box, "sphere", &volumes, &bad_volumes),
    ];

    // With a physics world installed the query parsers answer. Without one the dispatcher's own shape
    // check does, and a valid batch then fails only because there is no world.
    let mut with_world = agent_app();
    with_world.insert_resource(GpuPhysicsResource::fast_no_compute());
    for (label, mut app, valid_code) in [("world", with_world, ""), ("no world", agent_app(), "body_cap")] {
        for case in &cases {
            let (method, list, field) = (case.method, case.list, case.field);
            let mut submit = |entry: &Value| {
                let reply = call(app.world_mut(), method, json!({ list: [entry] }));
                error_code(&reply)
            };
            assert_eq!(
                submit(case.entry),
                valid_code,
                "{label}: {method} without `{field}`"
            );
            let mut entry = case.entry.clone();
            for value in case.accepted {
                entry[field] = value.clone();
                assert_eq!(
                    submit(&entry),
                    valid_code,
                    "{label}: {method} `{field}` = {value}"
                );
            }
            for value in case.refused {
                entry[field] = value.clone();
                assert_eq!(
                    submit(&entry),
                    "bad_params",
                    "{label}: {method} `{field}` = {value}"
                );
            }
        }
    }
}
