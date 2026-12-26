// SPDX-License-Identifier: MPL-2.0
//! Planar acceptance test 9 (`planar_static_joints_do_not_snag`) and corner-behavior checks for
//! static planar outlines (`Shape::planar_outline` / `Mesh::from_planar_outline`, ADR-15433).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_phys_core::float::det_max;
use regia_phys_core::hash::StateHash;
use regia_phys_core::{
    BodyDef, BodyType, DEFAULT_PLANAR_SLAB, Material, Mode, PlanarChain, PlanarDef, Shape, ShapeDef, Vec3,
    World, WorldDef,
};

const DT: f32 = 1.0 / 60.0;

/// Build a 32 m flat floor (`y = 0`, outward normal `(0, +1, 0)`) split into two separate 16 m
/// static chunk bodies abutting at `x = 16`, each subdivided into 16 internal 1 m segments with
/// ghost continuations across the chunk border (`x = 16`).
fn build_chunked_flat_floor_world() -> World {
    let mut world = World::new(WorldDef {
        gravity: Vec3::new(0.0, -10.0, 0.0),
        mode: Mode::Strict,
        planar: Some(PlanarDef::new(DEFAULT_PLANAR_SLAB)),
        ..WorldDef::default()
    });

    // Outward normal is to the RIGHT of directed edge `v1 -> v2` (solid on the left), so a top
    // floor surface facing `+Y` runs right-to-left (`x` decreasing).
    //
    // Chunk 0 covers `x in [0, 16]`, continuing from Chunk 1 on its right via `ghost_prev = (17, 0)`.
    let pts_chunk0: Vec<[f32; 2]> = (0..=16).rev().map(|x| [x as f32, 0.0]).collect();
    let chain0 = PlanarChain::open(pts_chunk0).with_ghosts(Some([17.0, 0.0]), None);
    let shape0 = Shape::planar_outline(&[chain0], DEFAULT_PLANAR_SLAB).unwrap();
    let mut sdef0 = ShapeDef::new(shape0);
    sdef0.material = Material {
        friction: 0.2,
        restitution: 0.0,
        ..Material::default()
    };
    world
        .create_body(&BodyDef::new(BodyType::Static, Vec3::ZERO, sdef0))
        .unwrap();

    // Chunk 1 covers `x in [16, 32]`, continuing into Chunk 0 on its left via `ghost_next = (15, 0)`.
    let pts_chunk1: Vec<[f32; 2]> = (16..=32).rev().map(|x| [x as f32, 0.0]).collect();
    let chain1 = PlanarChain::open(pts_chunk1).with_ghosts(None, Some([15.0, 0.0]));
    let shape1 = Shape::planar_outline(&[chain1], DEFAULT_PLANAR_SLAB).unwrap();
    let mut sdef1 = ShapeDef::new(shape1);
    sdef1.material = Material {
        friction: 0.2,
        restitution: 0.0,
        ..Material::default()
    };
    world
        .create_body(&BodyDef::new(BodyType::Static, Vec3::ZERO, sdef1))
        .unwrap();

    world
}

fn run_slide_no_snag(label: &str, shape: Shape, start_y: f32) {
    let mut world = build_chunked_flat_floor_world();
    let mut sdef = ShapeDef::new(shape);
    sdef.material = Material {
        friction: 0.2,
        restitution: 0.0,
        ..Material::default()
    };
    let mut bdef = BodyDef::new(BodyType::Dynamic, Vec3::new(2.0, start_y, 0.0), sdef);
    bdef.enable_sleep = false;
    let body = world.create_body(&bdef).unwrap();
    let mass = world.body_mass_data(body).mass;

    // Settle onto the floor before pushing.
    for _ in 0..30 {
        world.step(DT);
    }

    // Push horizontally with constant force well above static/dynamic friction (`mu * m * g = 2*m`).
    let push_force = Vec3::new(8.0 * mass, 0.0, 0.0);
    let mut prev_vx = 0.0f32;
    let mut crossed_chunk_border = false;
    let mut contact_steps = 0usize;
    let mut max_normal_dev = 0.0f32;
    let mut max_speed_drop_frac = 0.0f32;

    for step in 0..240 {
        let pos = world.position(body);
        world.apply_force(body, push_force, pos, true);
        world.step(DT);

        let p = world.position(body);
        let v = world.linear_velocity(body);
        assert_eq!(p.z.to_bits(), 0, "{label} step {step}: p.z != 0");
        assert_eq!(v.z.to_bits(), 0, "{label} step {step}: v.z != 0");

        if p.x >= 16.0 {
            crossed_chunk_border = true;
        }

        // Verify every contact normal equals `(0, +1, 0)` with zero deviation.
        for c in world.contacts() {
            if !c.touching {
                continue;
            }
            for m in c.manifolds {
                contact_steps += 1;
                assert_eq!(m.normal.z, 0.0, "{label} step {step}: normal.z != 0");
                let dev = det_max(m.normal.x.abs(), (m.normal.y - 1.0).abs());
                max_normal_dev = det_max(max_normal_dev, dev);
                assert!(
                    dev < 1e-4,
                    "{label} step {step} at x={:.4}: normal {:?} deviated from (0, 1, 0)",
                    p.x,
                    m.normal
                );
            }
        }

        // Once moving above 0.5 m/s, horizontal speed must never drop by more than 1% at any joint.
        if prev_vx > 0.5 {
            let drop_frac = (prev_vx - v.x) / prev_vx;
            max_speed_drop_frac = det_max(max_speed_drop_frac, drop_frac);
            assert!(
                drop_frac <= 0.01,
                "{label} step {step} at x={:.4}: horizontal speed dropped by {:.2}% ({:.4} -> {:.4})",
                p.x,
                drop_frac * 100.0,
                prev_vx,
                v.x
            );
        }
        prev_vx = v.x;
        if p.x > 29.0 {
            break;
        }
    }

    let final_x = world.position(body).x;
    assert!(
        crossed_chunk_border && final_x > 25.0,
        "{label}: expected to slide past chunk border x=16 to >25m, ended at x={final_x:.3}"
    );
    assert!(contact_steps > 20, "{label}: expected continuous floor contact");
    assert!(max_normal_dev < 1e-4);
    assert!(max_speed_drop_frac <= 0.01);
}

/// Test 9: box, circle, and capsule pushed along a 32 m flat floor made of abutting static outline
/// segments crossing a simulated chunk border at `x = 16` never snag or see deviated normals.
#[test]
fn planar_static_joints_do_not_snag() {
    run_slide_no_snag(
        "box",
        Shape::planar_box(0.5, 0.5, DEFAULT_PLANAR_SLAB).unwrap(),
        0.5,
    );
    run_slide_no_snag("circle", Shape::planar_circle([0.0, 0.0], 0.5), 0.5);
    run_slide_no_snag(
        "capsule",
        Shape::planar_capsule([-0.4, 0.0], [0.4, 0.0], 0.3),
        0.3,
    );
}

/// Concave 90-degree inner wall corner: sliding box glides smoothly along the floor and stops
/// cleanly against the vertical wall with exact `(0, 1, 0)` and `(-1, 0, 0)` normals.
#[test]
fn planar_static_outline_concave_corner_no_ghost_snag() {
    let mut world = World::new(WorldDef {
        gravity: Vec3::new(0.0, -10.0, 0.0),
        mode: Mode::Strict,
        planar: Some(PlanarDef::new(DEFAULT_PLANAR_SLAB)),
        ..WorldDef::default()
    });

    // Wall on the right (`x = 8`, facing `-X`) meeting floor (`y = 0`, facing `+Y`):
    // Directed chain `(8, 4) -> (8, 0) -> (4, 0) -> (0, 0)` has solid on its left, air above/left.
    let chain = PlanarChain::open(vec![[8.0, 4.0], [8.0, 0.0], [4.0, 0.0], [0.0, 0.0]]);
    let outline = Shape::planar_outline(&[chain], DEFAULT_PLANAR_SLAB).unwrap();
    let mut floor_def = ShapeDef::new(outline);
    floor_def.material = Material {
        friction: 0.05,
        restitution: 0.0,
        ..Material::default()
    };
    world
        .create_body(&BodyDef::new(BodyType::Static, Vec3::ZERO, floor_def))
        .unwrap();

    let mut box_def = ShapeDef::new(Shape::planar_box(0.5, 0.5, DEFAULT_PLANAR_SLAB).unwrap());
    box_def.material = Material {
        friction: 0.05,
        restitution: 0.0,
        ..Material::default()
    };
    let mut bdef = BodyDef::new(BodyType::Dynamic, Vec3::new(2.0, 0.5, 0.0), box_def);
    bdef.linear_velocity = Vec3::new(6.0, 0.0, 0.0);
    bdef.enable_sleep = false;
    let body = world.create_body(&bdef).unwrap();

    let mut hit_wall = false;
    for _ in 0..180 {
        world.step(DT);
        let p = world.position(body);
        assert_eq!(p.z.to_bits(), 0);
        // Must not snag at internal floor joint `x = 4` and must not tunnel past wall `x = 8`.
        assert!(p.x <= 7.7, "box tunneled into right wall at x={:.4}", p.x);
        if p.x > 7.4 {
            hit_wall = true;
        }
        for c in world.contacts() {
            if !c.touching {
                continue;
            }
            for m in c.manifolds {
                assert_eq!(m.normal.z, 0.0);
                // Every normal on this L-corner is either floor `(0, 1)` or wall `(-1, 0)`.
                let is_floor = m.normal.x.abs() < 1e-4 && (m.normal.y - 1.0).abs() < 1e-4;
                let is_wall = (m.normal.x + 1.0).abs() < 1e-4 && m.normal.y.abs() < 1e-4;
                assert!(is_floor || is_wall, "unexpected corner normal {:?}", m.normal);
            }
        }
    }
    assert!(hit_wall, "box should reach the wall x=7.5 without snagging");
    let final_x = world.position(body).x;
    let final_vx = world.linear_velocity(body).x;
    assert!(
        final_x <= 7.52 && final_x > 7.0 && final_vx.abs() < 0.1,
        "box should come to rest in front of wall x=7.5, ended at x={final_x:.4} vx={final_vx:.4}"
    );
}

/// Convex 90-degree cliff corner: a circle rolling off the cliff edge drops cleanly over the corner.
#[test]
fn planar_static_outline_convex_cliff_rolls_over() {
    let mut world = World::new(WorldDef {
        gravity: Vec3::new(0.0, -10.0, 0.0),
        mode: Mode::Strict,
        planar: Some(PlanarDef::new(DEFAULT_PLANAR_SLAB)),
        ..WorldDef::default()
    });

    // Cliff dropping down at `x = 4`: directed chain `(4, -4) -> (4, 0) -> (0, 0)` has solid below/left,
    // outward normals `(+1, 0)` on the vertical cliff face and `(0, +1)` on the top ledge.
    let chain = PlanarChain::open(vec![[4.0, -4.0], [4.0, 0.0], [0.0, 0.0]]);
    let outline = Shape::planar_outline(&[chain], DEFAULT_PLANAR_SLAB).unwrap();
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(outline),
        ))
        .unwrap();

    let mut bdef = BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(2.5, 0.5, 0.0),
        ShapeDef::new(Shape::planar_circle([0.0, 0.0], 0.5)),
    );
    bdef.linear_velocity = Vec3::new(3.0, 0.0, 0.0);
    bdef.enable_sleep = false;
    let body = world.create_body(&bdef).unwrap();

    for _ in 0..120 {
        world.step(DT);
        let p = world.position(body);
        assert_eq!(p.z.to_bits(), 0);
        for c in world.contacts() {
            if !c.touching {
                continue;
            }
            for m in c.manifolds {
                assert_eq!(m.normal.z, 0.0);
                // Admissible convex cone at `(4, 0)` is upper-right quadrant (`nx >= 0, ny >= 0`).
                assert!(
                    m.normal.x >= -1e-3 && m.normal.y >= -1e-3,
                    "unexpected cliff normal {:?}",
                    m.normal
                );
            }
        }
    }
    let final_pos = world.position(body);
    assert!(
        final_pos.x > 4.5 && final_pos.y < -0.5,
        "circle should roll cleanly off cliff edge, ended at {:?}",
        final_pos
    );
}

/// Chunked planar outlines with flat, concave, and convex ghost boundary patches round-trip
/// bit-identically through `World::save_snapshot` / `restore_snapshot` (ADR-15739).
#[test]
fn planar_static_outline_ghosts_survive_snapshot_round_trip() {
    let mut world = build_chunked_flat_floor_world();
    // Add a second outline with a concave ghost_prev and a convex ghost_next.
    let concave_convex =
        PlanarChain::open(vec![[10.0, 4.0], [6.0, 4.0]]).with_ghosts(Some([10.0, 6.0]), Some([6.0, 2.0]));
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::planar_outline(&[concave_convex], DEFAULT_PLANAR_SLAB).unwrap()),
        ))
        .unwrap();

    let mut bdef = BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(14.0, 0.5, 0.0),
        ShapeDef::new(Shape::planar_box(0.5, 0.5, DEFAULT_PLANAR_SLAB).unwrap()),
    );
    bdef.linear_velocity = Vec3::new(6.0, 0.0, 0.0);
    world.create_body(&bdef).unwrap();

    for _ in 0..10 {
        world.step(DT);
    }
    let snap = world.save_snapshot().expect("save ghost outline snapshot");
    let hash_at_snap = world.state_hash();

    let mut restored = World::new(WorldDef {
        mode: Mode::Strict,
        planar: Some(PlanarDef::new(DEFAULT_PLANAR_SLAB)),
        ..WorldDef::default()
    });
    restored
        .restore_snapshot(&snap)
        .expect("restore ghost outline snapshot");
    assert_eq!(restored.state_hash(), hash_at_snap);

    for _ in 0..40 {
        world.step(DT);
        restored.step(DT);
    }
    assert_eq!(restored.state_hash(), world.state_hash());
}
