// SPDX-License-Identifier: MPL-2.0
//! Default-feature CPU contract tests for tier-1 GPU physics coupling, one-frame-late impulse
//! ring, batched query tokens, and lockstep refusal (spec 146 §§ 1, 5, 6, 8; ADR-15690, ADR-16922).

use regia_phys_core::linalg::Vec3;
use regia_phys_core::state::{DetState, DetWriter};
use regia_phys_core::{BodyDef, BodyType, Mode, Shape, ShapeDef, World, WorldDef};
use regia_phys_gpu::agent;
use regia_phys_gpu::{
    BODY_TYPE_KINEMATIC, CpuImpulse, GpuPhysicsError, GpuPhysicsTier, GpuStaticPrim, ImpulseBatch,
    OverlapQuery, OverlapVolume, PickerConfig, QueryResults, QueryShape, QueryToken, RayHit, RayQuery,
    ShapeCastQuery, SoaHostBuffers, StaticBvhHostData, WorldAuthority, shape_cast_batch_oracle,
};
use serde_json::json;

fn fast_world() -> World {
    World::new(WorldDef {
        mode: Mode::Fast,
        gravity: Vec3::ZERO,
        ..WorldDef::default()
    })
}

fn snapshot_bytes(world: &World) -> Vec<u8> {
    let mut w = DetWriter::new();
    DetState::save(world, &mut w);
    match w.into_bytes() {
        Ok(b) => b,
        Err(err) => panic!("DetWriter::into_bytes: {err}"),
    }
}

#[test]
fn cpu_lockstep_refuses_all_coupling_and_query_methods() {
    let cases = [
        ("strict", Mode::Strict, WorldAuthority::Strict),
        ("detsim", Mode::Fast, WorldAuthority::detsim()),
        ("partner_game_sim", Mode::Fast, WorldAuthority::partner_game_sim()),
    ];
    for (label, mode, auth) in cases {
        let mut world = World::new(WorldDef {
            mode,
            ..WorldDef::default()
        });
        let id = world
            .create_body(&BodyDef::new(
                BodyType::Dynamic,
                Vec3::ZERO,
                ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
            ))
            .expect("create body");
        let generation = world.body_generation(id).unwrap_or(0);
        let mut tier = GpuPhysicsTier::with_no_compute(auth, PickerConfig::default());

        assert_eq!(
            tier.register_cpu_obstacle(&world, id, generation),
            Err(GpuPhysicsError::LockstepRefused),
            "{label}"
        );
        assert_eq!(
            tier.take_impulses(&world),
            Err(GpuPhysicsError::LockstepRefused),
            "{label}"
        );
        assert_eq!(
            tier.apply_gpu_impulses(
                &mut world,
                &[CpuImpulse {
                    cpu_body: id,
                    generation,
                    impulse: [1.0, 0.0, 0.0],
                    point: [0.0; 3],
                    frame: 0,
                }]
            ),
            Err(GpuPhysicsError::LockstepRefused),
            "{label}"
        );
        assert_eq!(
            tier.cast_rays(&world, &[RayQuery::new([0.0, 0.0, -5.0], [0.0, 0.0, 1.0], 10.0)]),
            Err(GpuPhysicsError::LockstepRefused),
            "{label}"
        );
        assert_eq!(
            tier.shape_cast_batch(
                &world,
                &[ShapeCastQuery::sphere(0.5, [0.0, 0.0, -5.0], [0.0, 0.0, 10.0])]
            ),
            Err(GpuPhysicsError::LockstepRefused),
            "{label}"
        );
        assert_eq!(
            tier.overlap_batch(&world, &[OverlapQuery::sphere([0.0; 3], 1.0, 16)]),
            Err(GpuPhysicsError::LockstepRefused),
            "{label}"
        );
        assert_eq!(
            tier.take_results(&world, &QueryToken::from("q_1")),
            Err(GpuPhysicsError::LockstepRefused),
            "{label}"
        );

        // Hashed ray stays on CPU and hits the sphere with 0 GPU queries and 0 buffers.
        let hit = tier
            .cast_ray_hashed(&world, RayQuery::new([0.0, 0.0, -5.0], [0.0, 0.0, 1.0], 10.0))
            .expect("hashed ray");
        assert!(hit.is_some(), "{label}: hashed ray must hit sphere");
        assert_eq!(tier.gpu_query_count(), 0, "{label}");
        assert_eq!(tier.buffer_creations(), 0, "{label}");
    }
}

#[test]
fn cpu_impulse_ring_enforces_one_frame_delay_and_generation_drop() {
    let mut world = fast_world();
    let b0 = world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::ZERO,
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
        ))
        .expect("b0");
    assert!(world.destroy_body(b0));
    let b1 = world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::ZERO,
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
        ))
        .expect("b1");
    assert_eq!(world.body_generation(b1), Some(1));

    let mut tier =
        GpuPhysicsTier::with_no_compute(WorldAuthority::for_core_world(&world), PickerConfig::default());
    let slot = tier
        .register_cpu_obstacle(&world, b1, 1)
        .expect("register obstacle");
    assert_eq!(tier.host().flags[slot as usize].body_type, BODY_TYPE_KINEMATIC);
    assert_eq!(tier.host().inv_mass_inertia[slot as usize].data, [0.0; 4]);

    // Produce an impulse on frame 0 and finish frame 0 (frame_counter becomes 1).
    let rec = CpuImpulse {
        cpu_body: b1,
        generation: 1,
        impulse: [0.0, 4.0, 0.0],
        point: [0.0, 0.0, 0.0],
        frame: 0,
    };
    tier.stage_impulse_batch(
        &world,
        ImpulseBatch {
            frame: 0,
            impulses: vec![rec],
            overflow: false,
        },
    )
    .expect("stage");
    tier.advance_frame(&world).expect("finish frame 0");
    assert_eq!(tier.frame_counter(), 1);

    // Still in producing frame 0: withheld by take_impulses and rejected by apply_gpu_impulses.
    assert!(tier.take_impulses(&world).expect("take").impulses.is_empty());
    assert_eq!(
        tier.apply_gpu_impulses(&mut world, &[rec]),
        Err(GpuPhysicsError::ResultsNotReady)
    );
    assert_eq!(world.linear_velocity(b1), Vec3::ZERO);

    // Snapshot is equal while impulse waits in the ring.
    let snap_before = snapshot_bytes(&world);

    // Advance into frame 1 (frame_counter becomes 2): impulse arrives one frame late.
    tier.advance_frame(&world).expect("advance to frame 1");
    assert_eq!(snapshot_bytes(&world), snap_before);

    // Recycle slot to generation 2 before apply -> must drop with 0 applied and identical snapshot.
    assert!(world.destroy_body(b1));
    let b2 = world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(3.0, 0.0, 0.0),
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
        ))
        .expect("b2");
    assert_eq!(b2, b1);
    assert_eq!(world.body_generation(b2), Some(2));
    let snap_gen2 = snapshot_bytes(&world);

    let batch = tier.take_impulses(&world).expect("take ready");
    assert_eq!(batch.frame, 0);
    assert_eq!(batch.impulses.len(), 1);

    let rep = tier
        .apply_gpu_impulses(&mut world, &batch.impulses)
        .expect("apply");
    assert_eq!(rep.applied, 0);
    assert_eq!(rep.dropped_stale, 1);
    assert_eq!(snapshot_bytes(&world), snap_gen2);
}

#[test]
fn cpu_query_tokens_and_agent_dispatch_round_trip() {
    let mut world = fast_world();
    let sph = world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::ZERO,
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 1.0)),
        ))
        .expect("sphere");
    let bx = world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(5.0, 0.0, 0.0),
            ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5)),
        ))
        .expect("box");

    let mut tier =
        GpuPhysicsTier::with_no_compute(WorldAuthority::for_core_world(&world), PickerConfig::default());
    let s_sph = tier.tag_body(&world, sph, 0).expect("tag sphere");
    let s_bx = tier.tag_body(&world, bx, 0).expect("tag box");

    let tok_val = agent::dispatch(
        &mut tier,
        &world,
        "gpu_physics.cast_rays",
        &json!({ "rays": [{ "origin": [0.0, 0.0, -5.0], "direction": [0.0, 0.0, 1.0], "max_distance": 10.0 }] }),
    )
    .expect("cast_rays");
    let tok = tok_val["token"].as_str().expect("token str").to_owned();

    assert_eq!(
        agent::dispatch(
            &mut tier,
            &world,
            "gpu_physics.take_results",
            &json!({ "token": tok })
        )
        .err(),
        Some(GpuPhysicsError::ResultsNotReady)
    );
    assert_eq!(
        agent::dispatch(
            &mut tier,
            &world,
            "gpu_physics.take_results",
            &json!({ "token": "forged" })
        )
        .err(),
        Some(GpuPhysicsError::UnknownToken)
    );

    let sc_tok = tier
        .shape_cast_batch(
            &world,
            &[
                ShapeCastQuery {
                    shape: QueryShape::Box {
                        half_extents: [0.5, 0.5, 0.5],
                    },
                    position: [2.0, 0.0, 0.0],
                    orientation: [0.0, 0.0, 0.0, 1.0],
                    displacement: [4.0, 0.0, 0.0],
                    mask: u32::MAX,
                },
                ShapeCastQuery {
                    shape: QueryShape::Box {
                        half_extents: [0.5, 0.5, 0.5],
                    },
                    position: [2.0, 0.0, 0.0],
                    orientation: [0.0, 0.0, 0.0, 1.0],
                    displacement: [1.0, 0.0, 0.0],
                    mask: u32::MAX,
                },
            ],
        )
        .expect("shape_cast_batch");
    let ov_tok = tier
        .overlap_batch(
            &world,
            &[
                OverlapQuery {
                    volume: OverlapVolume::Aabb {
                        min: [4.75, -0.25, -0.25],
                        max: [5.25, 0.25, 0.25],
                    },
                    max_hits: 8,
                    mask: u32::MAX,
                },
                OverlapQuery::aabb([10.0, 10.0, 10.0], [11.0, 11.0, 11.0], 8),
            ],
        )
        .expect("overlap_batch");

    tier.advance_frame(&world).expect("advance frame");

    let ray_res = agent::dispatch(
        &mut tier,
        &world,
        "gpu_physics.take_results",
        &json!({ "token": tok }),
    )
    .expect("take ray results");
    assert_eq!(ray_res["ready"], json!(true));
    assert_eq!(ray_res["hits"][0]["hit"], json!(true));
    assert_eq!(ray_res["hits"][0]["slot"], json!(s_sph));

    let QueryResults::ShapeCasts(sc_hits) = tier.take_results(&world, &sc_tok).expect("take sc") else {
        panic!("expected shape casts");
    };
    assert_eq!(sc_hits[0].expect("reach").slot, Some(s_bx));
    assert!((sc_hits[0].expect("reach").fraction - 0.5).abs() < 1e-3);
    assert!(sc_hits[1].is_none());

    let QueryResults::Overlaps(ov_hits) = tier.take_results(&world, &ov_tok).expect("take ov") else {
        panic!("expected overlaps");
    };
    assert_eq!(ov_hits[0].slots, vec![s_bx]);
    assert!(ov_hits[1].slots.is_empty());
}

/// Unit directions spread over the sphere on a Fibonacci lattice.
fn lattice_directions(count: u32) -> Vec<[f32; 3]> {
    let golden = std::f32::consts::PI * (3.0 - 5.0_f32.sqrt());
    (0..count)
        .map(|i| {
            let y = 1.0 - 2.0 * (i as f32 + 0.5) / count as f32;
            let ring = (1.0 - y * y).sqrt();
            let phi = golden * i as f32;
            [ring * phi.cos(), y, ring * phi.sin()]
        })
        .collect()
}

/// Smallest distance from the segment `p +- (0, hh, 0)` to the origin-centered box `half`.
fn y_segment_box_distance(p: [f32; 3], hh: f32, half: [f32; 3]) -> f32 {
    let dx = (p[0].abs() - half[0]).max(0.0);
    let dy = (p[1].abs() - half[1] - hh).max(0.0);
    let dz = (p[2].abs() - half[2]).max(0.0);
    (dx * dx + dy * dy + dz * dz).sqrt()
}

/// Host buffers holding one box with the given half-extents at `center`.
fn single_box_host(center: [f32; 3], half: [f32; 3]) -> SoaHostBuffers {
    let mut world = fast_world();
    let id = world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(center[0], center[1], center[2]),
            ShapeDef::new(Shape::cuboid(half[0], half[1], half[2])),
        ))
        .expect("create box");
    let generation = world.body_generation(id).unwrap_or(0);
    let mut host = SoaHostBuffers::default();
    host.tag_body(&world, id, generation, 16, 256).expect("tag box");
    host
}

fn cast_one(host: &SoaHostBuffers, prims: &[GpuStaticPrim], cast: ShapeCastQuery) -> Option<RayHit> {
    shape_cast_batch_oracle(host, &StaticBvhHostData::default(), prims, &[cast])[0]
}

/// A sphere dropped straight onto a box face away from the world origin stops at the face.
#[test]
fn cpu_sphere_cast_hits_box_face() {
    let host = single_box_host([10.0, 0.0, 0.0], [0.5, 0.5, 0.5]);
    let hit = cast_one(
        &host,
        &[],
        ShapeCastQuery::sphere(0.5, [10.0, 3.0, 0.0], [0.0, -4.0, 0.0]),
    )
    .expect("sphere cast reaching the box must hit");
    assert!((hit.fraction - 0.5).abs() < 1.0e-4, "fraction {}", hit.fraction);
    assert!(hit.normal[1] > 0.999, "normal {:?}", hit.normal);
}

/// Sphere and capsule casts from every side reach a box, as a GPU body and as a static primitive,
/// at the exact surface distance, and casts that pass beside it miss.
#[test]
fn cpu_round_shape_casts_match_exact_box_distance() {
    let half = [0.4, 0.9, 0.6];
    for center in [[0.0, 0.0, 0.0], [120.0, -40.0, 75.0]] {
        let body_host = single_box_host(center, half);
        let empty_host = SoaHostBuffers::default();
        let static_box = [GpuStaticPrim::oriented_box(center, [0.0, 0.0, 0.0, 1.0], half)];
        for (radius, half_height) in [(0.35_f32, 0.0_f32), (0.25, 0.5)] {
            for dir in lattice_directions(256) {
                let start = [0, 1, 2].map(|k| center[k] + dir[k] * 6.0);
                let shape = if half_height > 0.0 {
                    QueryShape::Capsule { radius, half_height }
                } else {
                    QueryShape::Sphere { radius }
                };
                let toward = ShapeCastQuery {
                    shape,
                    position: start,
                    orientation: [0.0, 0.0, 0.0, 1.0],
                    displacement: dir.map(|d| d * -8.0),
                    mask: u32::MAX,
                };
                // Perpendicular to `dir`, so the cast never comes closer than its start.
                let side = if dir[1].abs() < 0.9 {
                    [-dir[2], 0.0, dir[0]]
                } else {
                    [0.0, -dir[2], dir[1]]
                };
                let beside = ShapeCastQuery {
                    displacement: side.map(|d| d * 8.0),
                    ..toward
                };
                for (host, prims) in [(&body_host, &[][..]), (&empty_host, &static_box[..])] {
                    let hit = cast_one(host, prims, toward).unwrap_or_else(|| {
                        panic!("missed box: center {center:?} dir {dir:?} hh {half_height}")
                    });
                    let at = [0, 1, 2].map(|k| dir[k] * (6.0 - 8.0 * hit.fraction));
                    let gap = y_segment_box_distance(at, half_height, half) - radius;
                    assert!(
                        gap.abs() < 2.0e-3,
                        "center {center:?} dir {dir:?} hh {half_height}: contact gap {gap}"
                    );
                    assert!(cast_one(host, prims, beside).is_none(), "beside dir {dir:?}");
                }
            }
        }
    }
}
