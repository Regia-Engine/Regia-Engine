// SPDX-License-Identifier: MPL-2.0
//! Strict and Fast cross-architecture goldens for unified world queries, canonical tie-breaking
//! and the parameterized `floor_under` rule family (spec 142 § 5, ADR-14315).
//!
//! Each scenario folds its outputs (raw float bits included) into one 64-bit word. Both
//! `Mode::Strict` and `Mode::Fast` must produce identical words on every supported target
//! (x86-64, aarch64, any OS).

#[path = "support/rng.rs"]
mod rng;

use regia_phys_core::body::{BodyDef, BodyType, ShapeDef};
use regia_phys_core::det_math::{DetMath, PortableTrig};
use regia_phys_core::geom::compound::{Compound, CompoundChild};
use regia_phys_core::geom::height::{GridFrame, HeightGrid, HeightInterp};
use regia_phys_core::geom::mesh::{Mesh, MeshDef};
use regia_phys_core::geom::shape::Shape;
use regia_phys_core::geom::tri_source::HeightField;
use regia_phys_core::geom::tris::{LayeredGroundParams, StaticTriSet};
use regia_phys_core::hash::{FloatRule, Mix, StateHash};
use regia_phys_core::linalg::{Quaternion, Transform, Vec3};
use regia_phys_core::query::floor::{
    FloorBodyPolicy, FloorHolePolicy, FloorLayerMode, FloorQuery, FloorSample, FloorTiePolicy,
    FloorUnderHook, FloorUnderParams, FloorUnderRule, GroundRule,
};
use regia_phys_core::query::layered::LayeredGround;
use regia_phys_core::query::unified::{
    BodyEntry, BruteForceBodyBackend, ClosestPointInput, OverlapQuery, QueryFilter, QueryHit, RayInput,
    ShapeCastInput, SliceBodyBackend, StaticScene, UnifiedQueryWorld,
};
use regia_phys_core::{Mode, World, WorldDef};
use rng::Rng;

const TAG: u64 = u64::from_le_bytes(*b"RGUNIGD1");

fn fold_hits(mix: &mut Mix, hits: &[QueryHit]) {
    mix.u64(hits.len() as u64);
    for h in hits {
        h.hash_into(mix);
    }
}

fn flat_quad_mesh(y: f32, half_xz: f32) -> Mesh {
    let vertices = [
        Vec3::new(-half_xz, y, -half_xz),
        Vec3::new(-half_xz, y, half_xz),
        Vec3::new(half_xz, y, half_xz),
        Vec3::new(half_xz, y, -half_xz),
    ];
    let indices = [0, 1, 2, 0, 2, 3];
    Mesh::build(&MeshDef::new(&vertices, &indices)).expect("flat quad")
}

fn tie_break_golden(mode: Mode, rule: FloatRule) -> u64 {
    let _fp = mode.enter_step();
    let mut mix = Mix::with_rule(TAG ^ 1, rule);

    let cols = 9;
    let rows = 9;
    let frame = GridFrame {
        origin: [-16.0, -16.0],
        spacing: 4.0,
        mirror_x: false,
        height_scale: regia_phys_core::geom::height::Scale::IDENTITY,
        ..GridFrame::default()
    };
    let grid =
        HeightGrid::new(frame, HeightInterp::Bilinear, cols, rows, vec![0.0; cols * rows]).expect("grid");
    let hf = Shape::height_field(HeightField::from_grid(grid).expect("valid test fixture"));
    let quad_a = Shape::mesh(flat_quad_mesh(0.0, 12.0));
    let quad_b = Shape::mesh(flat_quad_mesh(0.0, 12.0));
    let plane = Shape::half_space(Vec3::Y, 0.0);

    let mut statics = StaticScene::new();
    statics.push_shape(50, Transform::IDENTITY, &quad_b);
    statics.push_shape(20, Transform::IDENTITY, &plane);
    statics.push_shape(10, Transform::IDENTITY, &quad_a);
    statics.push_shape(5, Transform::IDENTITY, &hf);

    let box_shape = Shape::cuboid(2.0, 1.0, 2.0);
    let entries = [
        BodyEntry {
            stable_id: 2,
            body_type: BodyType::Dynamic,
            layer_mask: u32::MAX,
            transform: Transform {
                p: Vec3::new(0.0, -1.0, 0.0),
                q: Quaternion::IDENTITY,
            },
            shape: &box_shape,
        },
        BodyEntry {
            stable_id: 1,
            body_type: BodyType::Kinematic,
            layer_mask: u32::MAX,
            transform: Transform {
                p: Vec3::new(0.0, 1.0, 0.0),
                q: Quaternion::IDENTITY,
            },
            shape: &box_shape,
        },
    ];
    let bodies = SliceBodyBackend(&entries);
    let uworld = UnifiedQueryWorld::new(&statics, &bodies);

    // Rays on and off the shared cell diagonal, casts, overlaps, closest points on coplanar ties.
    for (x, z) in [(0.5, 0.5), (0.8, 0.2), (-1.0, -1.0), (1.25, -0.75)] {
        let ray = RayInput::segment(Vec3::new(x, 4.0, z), Vec3::new(x, -4.0, z));
        fold_hits(&mut mix, &uworld.ray_cast_all(ray, &QueryFilter::ALL, mode));

        let sphere = Shape::sphere(Vec3::ZERO, 0.4);
        let cast = ShapeCastInput {
            shape: &sphere,
            transform: Transform {
                p: Vec3::new(x, 3.5, z),
                q: Quaternion::IDENTITY,
            },
            translation: Vec3::new(0.0, -6.0, 0.0),
            max_fraction: 1.0,
        };
        fold_hits(&mut mix, &uworld.shape_cast_all(&cast, &QueryFilter::ALL, mode));

        let ov = OverlapQuery {
            shape: &sphere,
            transform: Transform {
                p: Vec3::new(x, 0.0, z),
                q: Quaternion::IDENTITY,
            },
        };
        fold_hits(&mut mix, &uworld.overlap_all(&ov, &QueryFilter::ALL, mode));

        let cp = ClosestPointInput {
            point: Vec3::new(x, 0.0, z),
            max_distance: 3.0,
        };
        fold_hits(&mut mix, &uworld.closest_point_all(cp, &QueryFilter::ALL, mode));
    }

    mix.finish()
}

fn mixed_world_queries_golden(mode: Mode, rule: FloatRule) -> u64 {
    let _fp = mode.enter_step();
    let mut mix = Mix::with_rule(TAG ^ 2, rule);

    let mut world = World::new(WorldDef {
        mode,
        ..WorldDef::default()
    });
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::half_space(Vec3::Y, 0.0)),
        ))
        .expect("ground");

    let mut rng = Rng::new(0x5247_4433_0000_0001);
    for i in 0..12 {
        let x = -10.0 + (i % 4) as f32 * 6.5 + rng.f32() * 0.5;
        let z = -10.0 + (i / 4) as f32 * 6.5 + rng.f32() * 0.5;
        let y = 1.5 + (i % 3) as f32 * 2.0;
        let shape = match i % 4 {
            0 => Shape::sphere(Vec3::ZERO, 0.75),
            1 => Shape::capsule(Vec3::new(0.0, -0.4, 0.0), Vec3::new(0.0, 0.4, 0.0), 0.35),
            2 => Shape::cuboid(0.8, 0.5, 0.8),
            _ => Shape::compound(
                Compound::new(vec![
                    CompoundChild::new(
                        Shape::cuboid(0.6, 0.25, 0.6),
                        Transform {
                            p: Vec3::new(0.0, -0.25, 0.0),
                            q: Quaternion::IDENTITY,
                        },
                    ),
                    CompoundChild::new(
                        Shape::sphere(Vec3::ZERO, 0.4),
                        Transform {
                            p: Vec3::new(0.0, 0.4, 0.0),
                            q: Quaternion::IDENTITY,
                        },
                    ),
                ])
                .expect("compound"),
            ),
        };
        let btype = if i % 4 == 0 {
            BodyType::Kinematic
        } else {
            BodyType::Dynamic
        };
        world
            .create_body(&BodyDef::new(btype, Vec3::new(x, y, z), ShapeDef::new(shape)))
            .expect("body");
    }

    for _ in 0..15 {
        world.step(1.0 / 60.0);
    }
    let world_hash = world.state_hash();
    mix.u64(world_hash);

    let cols = 17;
    let rows = 17;
    let mut samples = vec![0.0f32; cols * rows];
    for iz in 0..rows {
        for ix in 0..cols {
            let x = -16.0 + ix as f32 * 2.0;
            let z = -16.0 + iz as f32 * 2.0;
            samples[iz * cols + ix] =
                1.2 * DetMath::sin(&PortableTrig, x * 0.15) * DetMath::cos(&PortableTrig, z * 0.13);
        }
    }
    let grid = HeightGrid::new(
        GridFrame {
            origin: [-16.0, -16.0],
            spacing: 2.0,
            mirror_x: false,
            height_scale: regia_phys_core::geom::height::Scale::IDENTITY,
            ..GridFrame::default()
        },
        HeightInterp::Bilinear,
        cols,
        rows,
        samples,
    )
    .expect("wavy grid");
    let hf = Shape::height_field(HeightField::from_grid(grid).expect("valid test fixture"));
    let deck = Shape::mesh(flat_quad_mesh(4.5, 10.0));
    let mut statics = StaticScene::new();
    statics.push_shape(100, Transform::IDENTITY, &hf);
    statics.push_shape(200, Transform::IDENTITY, &deck);

    let bodies = BruteForceBodyBackend::new(&world);
    let uworld = UnifiedQueryWorld::new(&statics, &bodies);

    for q in 0..240 {
        let rx = rng.f32() * 24.0 - 12.0;
        let ry = rng.f32() * 10.0 - 1.0;
        let rz = rng.f32() * 24.0 - 12.0;
        let dx = rng.f32() * 10.0 - 5.0;
        let dy = rng.f32() * 10.0 - 6.0;
        let dz = rng.f32() * 10.0 - 5.0;
        match q % 4 {
            0 => {
                let ray = RayInput {
                    origin: Vec3::new(rx, ry, rz),
                    translation: Vec3::new(dx, dy, dz),
                    max_fraction: 1.0,
                };
                fold_hits(&mut mix, &uworld.ray_cast_all(ray, &QueryFilter::ALL, mode));
            }
            1 => {
                let s = Shape::sphere(Vec3::ZERO, 0.35);
                let cast = ShapeCastInput {
                    shape: &s,
                    transform: Transform {
                        p: Vec3::new(rx, ry, rz),
                        q: Quaternion::IDENTITY,
                    },
                    translation: Vec3::new(dx, dy, dz),
                    max_fraction: 1.0,
                };
                fold_hits(&mut mix, &uworld.shape_cast_all(&cast, &QueryFilter::ALL, mode));
            }
            2 => {
                let s = Shape::sphere(Vec3::ZERO, 0.9);
                let ov = OverlapQuery {
                    shape: &s,
                    transform: Transform {
                        p: Vec3::new(rx, ry, rz),
                        q: Quaternion::IDENTITY,
                    },
                };
                fold_hits(&mut mix, &uworld.overlap_all(&ov, &QueryFilter::ALL, mode));
            }
            _ => {
                let cp = ClosestPointInput {
                    point: Vec3::new(rx, ry, rz),
                    max_distance: 4.5,
                };
                fold_hits(&mut mix, &uworld.closest_point_all(cp, &QueryFilter::ALL, mode));
            }
        }
    }

    assert_eq!(world.state_hash(), world_hash, "queries mutated world state");
    mix.finish()
}

fn floor_rule_family_golden(mode: Mode, rule: FloatRule) -> u64 {
    let _fp = mode.enter_step();
    let mut mix = Mix::with_rule(TAG ^ 3, rule);

    let cols = 17;
    let rows = 17;
    let grid = HeightGrid::new(
        GridFrame {
            origin: [-16.0, -16.0],
            spacing: 2.0,
            mirror_x: false,
            height_scale: regia_phys_core::geom::height::Scale::IDENTITY,
            ..GridFrame::default()
        },
        HeightInterp::Bilinear,
        cols,
        rows,
        vec![0.0; cols * rows],
    )
    .expect("grid");
    let floors = vec![
        [[-6.0, -8.0, -6.0], [6.0, -8.0, 6.0], [6.0, -8.0, -6.0]],
        [[-6.0, -8.0, -6.0], [-6.0, -8.0, 6.0], [6.0, -8.0, 6.0]],
        [[-6.0, 3.0, -6.0], [6.0, 3.0, 6.0], [6.0, 3.0, -6.0]],
        [[-6.0, 3.0, -6.0], [-6.0, 3.0, 6.0], [6.0, 3.0, 6.0]],
        [[-6.0, 7.0, -6.0], [6.0, 7.0, 6.0], [6.0, 7.0, -6.0]],
        [[-6.0, 7.0, -6.0], [-6.0, 7.0, 6.0], [6.0, 7.0, 6.0]],
    ];
    let ceilings = vec![
        [[-6.0, -4.0, -6.0], [6.0, -4.0, -6.0], [6.0, -4.0, 6.0]],
        [[-6.0, -4.0, -6.0], [6.0, -4.0, 6.0], [-6.0, -4.0, 6.0]],
        [[-6.0, 4.4, -6.0], [6.0, 4.4, -6.0], [6.0, 4.4, 6.0]],
        [[-6.0, 4.4, -6.0], [6.0, 4.4, 6.0], [-6.0, 4.4, 6.0]],
    ];
    let holes = vec![vec![[-2.0, -2.0], [2.0, -2.0], [2.0, 2.0], [-2.0, 2.0]]];
    let surfaces =
        StaticTriSet::build(&floors, &ceilings, &holes, LayeredGroundParams::default()).expect("surf");

    let plat = Shape::cuboid(2.5, 0.5, 2.5);
    let entries = [
        BodyEntry {
            stable_id: 11,
            body_type: BodyType::Kinematic,
            layer_mask: 0b0011,
            transform: Transform {
                p: Vec3::new(0.0, 1.5, 0.0), // top at y = 2.0
                q: Quaternion::IDENTITY,
            },
            shape: &plat,
        },
        BodyEntry {
            stable_id: 22,
            body_type: BodyType::Dynamic,
            layer_mask: 0b0011,
            transform: Transform {
                p: Vec3::new(8.0, -0.5, 0.0), // top at y = 0.0 (coplanar with terrain)
                q: Quaternion::IDENTITY,
            },
            shape: &plat,
        },
    ];
    let bodies = SliceBodyBackend(&entries);
    let base = LayeredGround::new(&grid, Some(&surfaces), LayeredGroundParams::default()).with_mode(mode);

    fn pick_lowest(_xz: [f32; 2], _y: f32, cands: &[FloorSample]) -> Option<FloorSample> {
        cands.last().copied()
    }

    let rules = [
        FloorUnderRule::REGIA,
        FloorUnderRule::from_params(FloorUnderParams {
            layer_mode: FloorLayerMode::Nearest,
            search_above: Some(4.0),
            search_below: 10.0,
            body_policy: FloorBodyPolicy::include_all(0.5),
            ..FloorUnderParams::REGIA
        }),
        FloorUnderRule::from_params(FloorUnderParams {
            layer_mode: FloorLayerMode::HighestWithHeadroom { min_headroom: 2.5 },
            search_above: Some(1.0),
            search_below: 16.0,
            body_policy: FloorBodyPolicy::include_all(0.5),
            ..FloorUnderParams::REGIA
        }),
        FloorUnderRule::from_params(FloorUnderParams {
            hole_policy: FloorHolePolicy::HardVoid,
            tie_policy: FloorTiePolicy::TerrainBeforeSurface,
            ..FloorUnderParams::REGIA
        }),
        FloorUnderRule::from_params(FloorUnderParams {
            hole_policy: FloorHolePolicy::IgnoreHoles,
            body_policy: FloorBodyPolicy::Include {
                min_normal_y: 0.7,
                layer_mask: 0b0010,
                exclude_body: Some(11),
                include_static: true,
                include_dynamic: true,
                include_kinematic: true,
            },
            ..FloorUnderParams::REGIA
        }),
        FloorUnderRule::from_params(FloorUnderParams {
            search_above: Some(12.0),
            search_below: 20.0,
            ..FloorUnderParams::REGIA
        })
        .with_hook(FloorUnderHook(pick_lowest)),
    ];

    let mut rng = Rng::new(0x5247_4433_0000_0002);
    for _ in 0..80 {
        let x = rng.f32() * 20.0 - 10.0;
        let z = rng.f32() * 20.0 - 10.0;
        let y = rng.f32() * 24.0 - 12.0;
        for rule in &rules {
            let sample = base.floor_under_with([x, z], y, rule, Some(&bodies), mode);
            sample.hash_into(&mut mix);
        }
        base.floor_with_rule([x, z], y, GroundRule::RawGrid)
            .hash_into(&mut mix);
    }

    mix.finish()
}

/// Locked Strict/Fast golden words (verified bit-identical on x86-64 Linux and aarch64 under qemu-aarch64).
const GOLDEN_TIE_BREAK: u64 = 0xe388_3a35_9f3e_a59d;
// The mixed-world word folds `World::state_hash` after 15 steps (ADR-14304, ADR-15062).
// Tie-break and the floor-rule word are unchanged. The simulated-world word is the current
// solver world; the previous constant was recorded before that world landed.
const GOLDEN_MIXED_WORLD: u64 = 0x0a30_7a5f_6b84_d9ff;
const GOLDEN_FLOOR_RULES: u64 = 0x6f47_baea_28af_c8c6;

#[test]
fn unified_queries_strict_and_fast_goldens_are_locked() {
    let strict = [
        tie_break_golden(Mode::Strict, FloatRule::Canonical),
        mixed_world_queries_golden(Mode::Strict, FloatRule::Canonical),
        floor_rule_family_golden(Mode::Strict, FloatRule::Canonical),
    ];
    let fast = [
        tie_break_golden(Mode::Fast, FloatRule::Canonical),
        mixed_world_queries_golden(Mode::Fast, FloatRule::Canonical),
        floor_rule_family_golden(Mode::Fast, FloatRule::Canonical),
    ];
    assert_eq!(
        strict, fast,
        "Mode::Strict and Mode::Fast golden words must match"
    );
    let expected = [GOLDEN_TIE_BREAK, GOLDEN_MIXED_WORLD, GOLDEN_FLOOR_RULES];
    assert_eq!(
        strict, expected,
        "unified query golden words: tie={:#018x}, mixed={:#018x}, floor={:#018x}",
        strict[0], strict[1], strict[2]
    );
}

/// Raw-bit companions of the canonical words above: the same scenarios folded with
/// [`FloatRule::Raw`], so a signed-zero or NaN-payload difference in any returned float (floor
/// normals included) changes the word. Verified on x86-64 Linux and aarch64 under qemu-aarch64.
const GOLDEN_TIE_BREAK_RAW: u64 = 0xe388_3a35_9f3e_a59d;
const GOLDEN_MIXED_WORLD_RAW: u64 = 0x0a30_7a5f_6b84_d9ff;
const GOLDEN_FLOOR_RULES_RAW: u64 = 0x0e29_7377_ca75_fba8;

#[test]
fn unified_queries_raw_bit_goldens_are_locked() {
    let strict = [
        tie_break_golden(Mode::Strict, FloatRule::Raw),
        mixed_world_queries_golden(Mode::Strict, FloatRule::Raw),
        floor_rule_family_golden(Mode::Strict, FloatRule::Raw),
    ];
    let fast = [
        tie_break_golden(Mode::Fast, FloatRule::Raw),
        mixed_world_queries_golden(Mode::Fast, FloatRule::Raw),
        floor_rule_family_golden(Mode::Fast, FloatRule::Raw),
    ];
    assert_eq!(
        strict, fast,
        "Mode::Strict and Mode::Fast raw-bit words must match"
    );
    let expected = [
        GOLDEN_TIE_BREAK_RAW,
        GOLDEN_MIXED_WORLD_RAW,
        GOLDEN_FLOOR_RULES_RAW,
    ];
    assert_eq!(
        strict, expected,
        "unified query raw-bit words: tie={:#018x}, mixed={:#018x}, floor={:#018x}",
        strict[0], strict[1], strict[2]
    );
}
