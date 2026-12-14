// SPDX-License-Identifier: MPL-2.0
//! Acceptance, repro and Strict golden tests for deterministic debris (`regia_phys_core::debris`,
//! ADR-14320).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_phys_core::constants::LINEAR_SLOP;
use regia_phys_core::debris::{
    BallisticParams, BounceContext, BounceResult, BounceRule, ChunkCollide, ChunkId, ChunkKindSpec,
    ChunkState, ClosedFormChunk, DebrisConfig, DebrisSystem, DirtyCell, F32Scalar, FixedScalar, FlatFloor,
    FractureDecodeError, FractureHull, FracturePiece, FracturePieces, PieceMass, PoseScalarKind,
    QuantizeGrid, RigidDebrisConfig, SpawnChunkRequest, SpawnOutcome, SpawnOverlapRule, SteppedChunk,
    TerrainFloor, eval_closed_form, max_static_penetration, quantize_quaternion, quantize_vec3, step_chunk,
};
use regia_phys_core::geom::height::{GridFrame, HeightGrid, HeightInterp};
use regia_phys_core::geom::params::HullParams;
use regia_phys_core::linalg::{Quaternion, Transform, Vec3, sqrt};
use regia_phys_core::state;
use regia_phys_core::{
    BodyDef, BodyId, BodyType, Material, Mode, PinnedLibm, Shape, ShapeDef, StateHash, World, WorldDef,
};

const DT: f32 = 1.0 / 60.0;

struct Lcg(u64);

impl Lcg {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u32(&mut self) -> u32 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 32) as u32
    }

    fn unit(&mut self) -> f32 {
        (self.next_u32() >> 8) as f32 / (1u32 << 24) as f32
    }

    fn range(&mut self, lo: f32, hi: f32) -> f32 {
        lo + (hi - lo) * self.unit()
    }
}

/// Build an enclosed static pit: thick floor (top at y = 0) and 4 static walls around `[-half, half]`.
fn build_pit(world: &mut World, half_width: f32, wall_height: f32, thickness: f32) {
    let mut floor_shape = ShapeDef::new(Shape::cuboid(
        half_width + thickness,
        thickness * 0.5,
        half_width + thickness,
    ));
    floor_shape.material.friction = 0.7;
    floor_shape.material.restitution = 0.05;
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::new(0.0, -thickness * 0.5, 0.0),
            floor_shape,
        ))
        .unwrap();

    let wall_y = wall_height * 0.5;
    let walls = [
        (
            Vec3::new(half_width + thickness * 0.5, wall_y, 0.0),
            Shape::cuboid(thickness * 0.5, wall_height * 0.5, half_width + thickness),
        ),
        (
            Vec3::new(-(half_width + thickness * 0.5), wall_y, 0.0),
            Shape::cuboid(thickness * 0.5, wall_height * 0.5, half_width + thickness),
        ),
        (
            Vec3::new(0.0, wall_y, half_width + thickness * 0.5),
            Shape::cuboid(half_width + thickness, wall_height * 0.5, thickness * 0.5),
        ),
        (
            Vec3::new(0.0, wall_y, -(half_width + thickness * 0.5)),
            Shape::cuboid(half_width + thickness, wall_height * 0.5, thickness * 0.5),
        ),
    ];
    for (pos, shape) in walls {
        let mut s = ShapeDef::new(shape);
        s.material.friction = 0.6;
        s.material.restitution = 0.05;
        world
            .create_body(&BodyDef::new(BodyType::Static, pos, s))
            .unwrap();
    }
}

fn rigid_box_req(
    pos: Vec3,
    half: [f32; 3],
    vel: Vec3,
    ang_vel: Vec3,
    lifetime: Option<f32>,
) -> SpawnChunkRequest {
    SpawnChunkRequest {
        position: pos,
        rotation: Quaternion::IDENTITY,
        orientation_rad: [0.0, 0.0, 0.0],
        linear_velocity: vel,
        angular_velocity: ang_vel,
        lifetime,
        kind: ChunkKindSpec::rigid(
            Shape::cuboid(half[0], half[1], half[2]),
            600.0,
            Material {
                friction: 0.7,
                restitution: 0.05,
                rolling_resistance: 0.1,
                tangent_velocity: Vec3::ZERO,
            },
        ),
    }
}

fn kinetic(world: &World, id: BodyId) -> f64 {
    let v = world.linear_velocity(id);
    let w = world.angular_velocity(id);
    let iw = world.world_inertia(id).mul_v(w);
    0.5 * f64::from(world.mass(id)) * f64::from(v.dot(v)) + 0.5 * f64::from(w.dot(iw))
}

fn total_rigid_energy(sys: &DebrisSystem) -> f64 {
    let g = f64::from(-sys.world().def().gravity.y);
    let mut sum = 0.0f64;
    for c in sys.chunks() {
        if let ChunkState::Rigid { body_id, .. } = c.state {
            let w = sys.world();
            sum +=
                kinetic(w, body_id) + f64::from(w.mass(body_id)) * g * f64::from(w.center_of_mass(body_id).y);
        }
    }
    sum
}

// -------------------------------------------------------------------------------------------------
// 1. 500-chunk pit acceptance: settle and sleep within 20 s; static penetration <= LINEAR_SLOP
// -------------------------------------------------------------------------------------------------

#[test]
fn five_hundred_chunks_in_pit_settle_sleep_and_stay_within_static_slop() {
    let mut sys = DebrisSystem::new(
        WorldDef {
            mode: Mode::Strict,
            enable_sleep: true,
            substeps: 4,
            ..WorldDef::default()
        },
        DebrisConfig {
            max_chunks: 500,
            default_lifetime: 0.0,
            rigid: RigidDebrisConfig {
                linear_damping: 0.2,
                angular_damping: 0.25,
                sleep_threshold: 0.08,
                ..RigidDebrisConfig::default()
            },
            ..DebrisConfig::default()
        },
    );
    // Enclosed 9.6 m x 9.6 m pit so 500 hull chunks drop in 3 dense layers, collide with the floor,
    // all four walls and each other, settle and sleep well within 20 s.
    build_pit(sys.world_mut(), 4.8, 8.0, 1.0);

    let mut rng = Lcg::new(0xD7_500_001);
    let cols = 13usize;
    let rows = 13usize;
    let layers = 3usize;
    let spacing = 0.68f32;
    let offset = -0.5 * (cols as f32 - 1.0) * spacing;
    let mut spawned = 0usize;
    'spawn: for layer in 0..layers {
        for r in 0..rows {
            for c in 0..cols {
                if spawned == 500 {
                    break 'spawn;
                }
                let hx = rng.range(0.14, 0.20);
                let hy = rng.range(0.12, 0.18);
                let hz = rng.range(0.14, 0.20);
                let jitter_x = rng.range(-0.08, 0.08);
                let jitter_z = rng.range(-0.08, 0.08);
                let x = offset + c as f32 * spacing + jitter_x;
                let z = offset + r as f32 * spacing + jitter_z;
                let y = 0.25 + layer as f32 * 0.42;
                let vel = Vec3::new(rng.range(-0.8, 0.8), rng.range(-0.3, 0.1), rng.range(-0.8, 0.8));
                let ang = Vec3::new(rng.range(-1.5, 1.5), rng.range(-1.5, 1.5), rng.range(-1.5, 1.5));
                let out = sys.spawn_chunk(
                    rigid_box_req(Vec3::new(x, y, z), [hx, hy, hz], vel, ang, None),
                    &PinnedLibm,
                );
                assert!(
                    matches!(out, SpawnOutcome::Spawned(_)),
                    "chunk {spawned} dropped: {out:?}"
                );
                spawned += 1;
            }
        }
    }
    assert_eq!(spawned, 500);
    assert_eq!(sys.active_count(), 500);
    assert_eq!(sys.max_rigid_static_penetration(), 0.0);

    let floor = FlatFloor::at(0.0);
    let mut worst_pen_after_1s = 0.0f32;
    let mut worst_pen_step = 0u32;
    let mut slept_step: Option<u32> = None;

    for step in 1..=1200u32 {
        let stats = sys.step(DT, &floor, &PinnedLibm);
        if step >= 60 {
            let pen = sys.max_rigid_static_penetration();
            if pen > worst_pen_after_1s {
                worst_pen_after_1s = pen;
                worst_pen_step = step;
            }
            assert!(
                pen <= LINEAR_SLOP,
                "step {step}: chunk penetrated static geometry by {pen} m (> LINEAR_SLOP {LINEAR_SLOP} m)"
            );
        }
        if stats.awake_rigid == 0 {
            slept_step = Some(step);
            break;
        }
    }

    sys.world().validate().unwrap();
    let slept_step = slept_step.unwrap_or_else(|| {
        panic!(
            "500 chunks did not all sleep within 20 s (1200 steps): still awake = {}",
            sys.awake_rigid_count()
        )
    });
    assert_eq!(sys.sleeping_rigid_count(), 500);
    println!(
        "500-chunk pit: all 500 asleep at step {slept_step} ({:.2} s), worst static penetration after 1 s = {:.6} m at step {worst_pen_step} (limit {LINEAR_SLOP} m), hash {:#018x}",
        slept_step as f32 * DT,
        worst_pen_after_1s,
        sys.state_hash()
    );
}

// -------------------------------------------------------------------------------------------------
// 2. Energy never rises from contact (D10 test shape)
// -------------------------------------------------------------------------------------------------

#[test]
fn rigid_debris_energy_never_rises_from_contact() {
    let mut sys = DebrisSystem::new(
        WorldDef {
            mode: Mode::Strict,
            enable_sleep: false,
            substeps: 4,
            ..WorldDef::default()
        },
        DebrisConfig {
            max_chunks: 64,
            default_lifetime: 0.0,
            rigid: RigidDebrisConfig {
                linear_damping: 0.0,
                angular_damping: 0.0,
                ..RigidDebrisConfig::default()
            },
            ..DebrisConfig::default()
        },
    );
    let plane = ShapeDef::new(Shape::half_space(Vec3::Y, 0.0));
    sys.world_mut()
        .create_body(&BodyDef::new(BodyType::Static, Vec3::ZERO, plane))
        .unwrap();

    // Resting and sliding hull chunks starting on the ground and stacked without initial overlap,
    // zero restitution: contact must never pump energy.
    for k in 0..8 {
        let h = 0.25f32;
        let x = k as f32 * 1.2 - 4.0;
        let req = SpawnChunkRequest {
            position: Vec3::new(x, h, 0.0),
            rotation: Quaternion::IDENTITY,
            orientation_rad: [0.0; 3],
            linear_velocity: Vec3::new(0.8 + 0.25 * k as f32, 0.0, -0.3 * k as f32),
            angular_velocity: Vec3::new(0.0, 1.5, 0.0),
            lifetime: None,
            kind: ChunkKindSpec::rigid(
                Shape::cuboid(h, h, h),
                800.0,
                Material {
                    friction: 0.5,
                    restitution: 0.0,
                    ..Material::default()
                },
            ),
        };
        assert!(matches!(
            sys.spawn_chunk(req, &PinnedLibm),
            SpawnOutcome::Spawned(_)
        ));
    }
    // Two stacked pairs in dynamic-dynamic contact under load.
    for pair in 0..2 {
        let h = 0.25f32;
        let x = pair as f32 * 2.0 - 1.0;
        for layer in 0..2 {
            let req = SpawnChunkRequest {
                position: Vec3::new(x, h + layer as f32 * (2.0 * h), 2.5),
                rotation: Quaternion::IDENTITY,
                orientation_rad: [0.0; 3],
                linear_velocity: Vec3::new(0.6, 0.0, 0.0),
                angular_velocity: Vec3::ZERO,
                lifetime: None,
                kind: ChunkKindSpec::rigid(
                    Shape::cuboid(h, h, h),
                    800.0,
                    Material {
                        friction: 0.6,
                        restitution: 0.0,
                        ..Material::default()
                    },
                ),
            };
            assert!(matches!(
                sys.spawn_chunk(req, &PinnedLibm),
                SpawnOutcome::Spawned(_)
            ));
        }
    }

    let floor = FlatFloor::at(0.0);
    let e0 = total_rigid_energy(&sys);
    assert!(e0 > 0.0);
    let mut prev = e0;
    let mut worst_step_rise = f64::MIN;
    let mut worst_start_rise = f64::MIN;
    for step in 1..=600 {
        sys.step(DT, &floor, &PinnedLibm);
        let e = total_rigid_energy(&sys);
        let step_r = (e - prev) / e0;
        let start_r = (e - e0) / e0;
        if step_r > worst_step_rise {
            worst_step_rise = step_r;
        }
        if start_r > worst_start_rise {
            worst_start_rise = start_r;
        }
        assert!(
            step_r <= 1.0e-5,
            "step {step}: contact raised energy by {step_r:.3e} relative to start"
        );
        assert!(
            start_r <= 1.0e-5,
            "step {step}: total energy exceeded start by {start_r:.3e}"
        );
        prev = e;
    }
    println!(
        "energy trace: e0={e0:.4} J, end={prev:.4} J, worst_step_rise={worst_step_rise:.3e}, worst_start_rise={worst_start_rise:.3e}"
    );
}

// -------------------------------------------------------------------------------------------------
// 3. Quantize-on-store: resting pile stays asleep & idempotence
// -------------------------------------------------------------------------------------------------

#[test]
fn resting_pile_stays_asleep_under_quantize_on_store() {
    let grid = QuantizeGrid::mm_mrad_q10(60.0);
    let mut sys = DebrisSystem::new(
        WorldDef {
            mode: Mode::Strict,
            enable_sleep: true,
            substeps: 4,
            ..WorldDef::default()
        },
        DebrisConfig {
            max_chunks: 64,
            default_lifetime: 0.0,
            rigid: RigidDebrisConfig {
                quantize: Some(grid),
                linear_damping: 0.15,
                angular_damping: 0.2,
                sleep_threshold: 0.06,
                ..RigidDebrisConfig::default()
            },
            ..DebrisConfig::default()
        },
    );
    build_pit(sys.world_mut(), 4.0, 6.0, 1.0);

    // 3x3 base + 2x2 second layer + 1x1 top = 14 chunks in a resting pile.
    let h = 0.25f32;
    let mut spawned = 0;
    for layer in 0..3usize {
        let side = 3 - layer;
        let off = -0.5 * (side as f32 - 1.0) * (2.0 * h + 0.02);
        let y = h + 0.01 + layer as f32 * (2.0 * h + 0.02);
        for ix in 0..side {
            for iz in 0..side {
                let p = Vec3::new(
                    off + ix as f32 * (2.0 * h + 0.02),
                    y,
                    off + iz as f32 * (2.0 * h + 0.02),
                );
                let out = sys.spawn_chunk(
                    rigid_box_req(p, [h, h, h], Vec3::ZERO, Vec3::ZERO, None),
                    &PinnedLibm,
                );
                assert!(matches!(out, SpawnOutcome::Spawned(_)));
                spawned += 1;
            }
        }
    }
    assert_eq!(spawned, 14);

    let floor = FlatFloor::at(0.0);
    let mut slept_at = None;
    for step in 1..=600 {
        let stats = sys.step(DT, &floor, &PinnedLibm);
        if stats.awake_rigid == 0 {
            slept_at = Some(step);
            break;
        }
    }
    let slept_at = slept_at.expect("quantized resting pile did not sleep within 10 s");
    assert_eq!(sys.sleeping_rigid_count(), 14);

    // Record exact quantized poses when asleep, then step 300 more ticks (5 s): pile must stay
    // completely asleep with identical quantized coordinates.
    let asleep_poses: Vec<_> = sys
        .chunks()
        .iter()
        .map(|c| match &c.state {
            ChunkState::Rigid {
                body_id, quantized, ..
            } => (
                c.id,
                sys.world().position(*body_id),
                quantized.expect("quantized pose stored"),
            ),
            _ => unreachable!(),
        })
        .collect();
    for (_, _, qp) in &asleep_poses {
        assert_eq!(qp.lin_vel, [0, 0, 0]);
        assert_eq!(qp.ang_vel, [0, 0, 0]);
    }

    for extra in 1..=300 {
        let stats = sys.step(DT, &floor, &PinnedLibm);
        assert_eq!(
            stats.awake_rigid, 0,
            "quantized resting pile woke up at extra step {extra}"
        );
    }
    sys.world().validate().unwrap();
    for (i, c) in sys.chunks().iter().enumerate() {
        if let ChunkState::Rigid {
            body_id, quantized, ..
        } = &c.state
        {
            assert_eq!(sys.world().position(*body_id), asleep_poses[i].1);
            assert_eq!(quantized.unwrap(), asleep_poses[i].2);
        }
    }
    println!("quantized resting pile: asleep at step {slept_at}, stayed asleep for 300 extra ticks");
}

#[test]
fn quantize_vec3_and_quaternion_are_idempotent() {
    let mut rng = Lcg::new(0x001D_E110);
    for _ in 0..1000 {
        let v = Vec3::new(
            rng.range(-50.0, 50.0),
            rng.range(-50.0, 50.0),
            rng.range(-50.0, 50.0),
        );
        let (i1, f1) = quantize_vec3(v, 0.001);
        let (i2, f2) = quantize_vec3(f1, 0.001);
        assert_eq!(i1, i2);
        assert_eq!(f1, f2);

        let axis = Vec3::new(rng.range(-1.0, 1.0), rng.range(-1.0, 1.0), rng.range(-1.0, 1.0)).normalize();
        let angle = rng.range(0.0, core::f32::consts::PI);
        let q = if axis.length_squared() > 0.0 {
            Quaternion::from_axis_angle(axis, angle, &PinnedLibm)
        } else {
            Quaternion::IDENTITY
        };
        let (r1, q1) = quantize_quaternion(q, 0.001, &PinnedLibm);
        let (r2, q2) = quantize_quaternion(q1, 0.001, &PinnedLibm);
        assert_eq!(r1, r2, "angle {angle} axis {axis:?} not idempotent");
        assert_eq!(q1, q2);
    }
}

// -------------------------------------------------------------------------------------------------
// 4. Spawn-time overlap rule: relocate or drop; never inside static geometry
// -------------------------------------------------------------------------------------------------

#[test]
fn spawn_overlap_rule_relocates_or_drops_never_spawns_inside_static() {
    let floor = FlatFloor::at(0.0);

    // Case A: Drop rule rejects overlapping spawns without evicting anything.
    let mut drop_sys = DebrisSystem::new(
        WorldDef::default(),
        DebrisConfig {
            max_chunks: 4,
            rigid: RigidDebrisConfig {
                spawn_overlap: SpawnOverlapRule::Drop { overlap_slop: 0.0 },
                ..RigidDebrisConfig::default()
            },
            ..DebrisConfig::default()
        },
    );
    build_pit(drop_sys.world_mut(), 2.0, 4.0, 1.0);
    // Embedded in floor (center y = 0.05 with half-height 0.25 -> 0.20 m into floor).
    let dropped = drop_sys.spawn_chunk(
        rigid_box_req(
            Vec3::new(0.0, 0.05, 0.0),
            [0.25, 0.25, 0.25],
            Vec3::ZERO,
            Vec3::ZERO,
            None,
        ),
        &PinnedLibm,
    );
    assert_eq!(dropped, SpawnOutcome::DroppedOverlap);
    assert_eq!(drop_sys.active_count(), 0);

    // Case B: RelocateOrDrop pushes slightly embedded chunk cleanly out of wall/floor, and drops
    // deeply buried chunk that exceeds max_push.
    let mut reloc_sys = DebrisSystem::new(
        WorldDef::default(),
        DebrisConfig {
            max_chunks: 16,
            default_lifetime: 0.0,
            rigid: RigidDebrisConfig {
                spawn_overlap: SpawnOverlapRule::RelocateOrDrop {
                    max_push: 0.5,
                    max_iterations: 8,
                    clearance: 0.002,
                },
                ..RigidDebrisConfig::default()
            },
            ..DebrisConfig::default()
        },
    );
    build_pit(reloc_sys.world_mut(), 2.0, 4.0, 1.0);

    // Slightly embedded in the +X wall (wall inner face at x = 2.0; chunk center at x = 1.9, hx = 0.25).
    let out = reloc_sys.spawn_chunk(
        rigid_box_req(
            Vec3::new(1.9, 1.0, 0.0),
            [0.25, 0.25, 0.25],
            Vec3::new(4.0, 1.0, 0.0),
            Vec3::ZERO,
            None,
        ),
        &PinnedLibm,
    );
    let SpawnOutcome::Spawned(cid) = out else {
        panic!("expected slight wall overlap to relocate, got {out:?}");
    };
    assert_eq!(reloc_sys.max_rigid_static_penetration(), 0.0);
    let pose0 = reloc_sys.query_chunk_pose(cid, &floor, &PinnedLibm).unwrap();
    assert_eq!(pose0.collide, ChunkCollide::Full);
    assert!(
        pose0.position.x <= 1.75,
        "relocated x {} still near wall",
        pose0.position.x
    );

    // Deeply embedded inside the +X wall (center at x = 2.5, needs > 0.75 m push > max_push 0.5).
    let buried = reloc_sys.spawn_chunk(
        rigid_box_req(
            Vec3::new(2.5, 1.0, 0.0),
            [0.25, 0.25, 0.25],
            Vec3::ZERO,
            Vec3::ZERO,
            None,
        ),
        &PinnedLibm,
    );
    assert_eq!(buried, SpawnOutcome::DroppedOverlap);
    assert_eq!(reloc_sys.active_count(), 1);

    // Step the relocated chunk thrown into the wall: it must bounce back inside the pit, settle,
    // and never end up inside the wall or floor.
    for _ in 0..300 {
        reloc_sys.step(DT, &floor, &PinnedLibm);
    }
    let final_pose = reloc_sys.query_chunk_pose(cid, &floor, &PinnedLibm).unwrap();
    assert!(
        final_pose.position.x < 2.0 - 0.2,
        "chunk ended inside +X wall: {:?}",
        final_pose.position
    );
    assert!(
        final_pose.position.y >= 0.24,
        "chunk sank through floor: {:?}",
        final_pose.position
    );
    assert!(reloc_sys.max_rigid_static_penetration() <= LINEAR_SLOP);
    let body_id = match reloc_sys.chunks()[0].state {
        ChunkState::Rigid { body_id, .. } => body_id,
        _ => unreachable!(),
    };
    assert!(max_static_penetration(reloc_sys.world(), body_id) <= LINEAR_SLOP);
}

// -------------------------------------------------------------------------------------------------
// 5. Removal by cap and lifetime gives the exact same IDs on every run (oldest first, then id)
// -------------------------------------------------------------------------------------------------

#[test]
fn removal_by_cap_and_lifetime_is_deterministic_oldest_then_id() {
    let run = || -> (Vec<ChunkId>, Vec<ChunkId>, u64) {
        let mut sys = DebrisSystem::new(
            WorldDef::default(),
            DebrisConfig {
                max_chunks: 4,
                default_lifetime: 0.5, // 30 ticks at 60 Hz
                ..DebrisConfig::default()
            },
        );
        build_pit(sys.world_mut(), 5.0, 5.0, 1.0);
        let floor = FlatFloor::at(0.0);
        let mut cap_removed = Vec::new();
        let mut life_removed = Vec::new();

        // Spawn 3 chunks at tick 0 (ids 1, 2, 3) with long lifetimes, 2 chunks at tick 2 (ids 4, 5)
        // which triggers cap eviction of id 1 (oldest tick 0, lowest id).
        for i in 0..3 {
            let req = rigid_box_req(
                Vec3::new(i as f32 - 1.0, 1.0, 0.0),
                [0.2, 0.2, 0.2],
                Vec3::ZERO,
                Vec3::ZERO,
                Some(2.0),
            );
            assert!(matches!(
                sys.spawn_chunk(req, &PinnedLibm),
                SpawnOutcome::Spawned(_)
            ));
        }
        sys.step(DT, &floor, &PinnedLibm);
        sys.step(DT, &floor, &PinnedLibm);
        for i in 0..2 {
            let req = rigid_box_req(
                Vec3::new(i as f32, 2.0, 1.0),
                [0.2, 0.2, 0.2],
                Vec3::ZERO,
                Vec3::ZERO,
                Some(0.25), // expires in 15 ticks
            );
            assert!(matches!(
                sys.spawn_chunk(req, &PinnedLibm),
                SpawnOutcome::Spawned(_)
            ));
        }
        cap_removed.extend_from_slice(sys.last_removed());

        // Step 20 ticks: ids 4 and 5 expire at tick 17 (same spawn tick 2 -> removed in ascending id
        // order [4, 5]); ids 2 and 3 remain alive.
        for _ in 0..20 {
            sys.step(DT, &floor, &PinnedLibm);
            life_removed.extend_from_slice(sys.last_removed());
        }
        sys.world().validate().unwrap();
        (cap_removed, life_removed, sys.state_hash())
    };

    let (cap_a, life_a, hash_a) = run();
    let (cap_b, life_b, hash_b) = run();
    assert_eq!(cap_a, vec![ChunkId(1)]);
    assert_eq!(life_a, vec![ChunkId(4), ChunkId(5)]);
    assert_eq!(cap_a, cap_b);
    assert_eq!(life_a, life_b);
    assert_eq!(hash_a, hash_b);
}

// -------------------------------------------------------------------------------------------------
// 6. Strict == Fast hash at every step + Snapshot round-trip & continuation
// -------------------------------------------------------------------------------------------------

fn build_mixed_system(mode: Mode, quantize: Option<QuantizeGrid>) -> DebrisSystem {
    let mut sys = DebrisSystem::new(
        WorldDef {
            mode,
            enable_sleep: true,
            substeps: 4,
            ..WorldDef::default()
        },
        DebrisConfig {
            max_chunks: 32,
            default_lifetime: 5.0,
            rigid: RigidDebrisConfig {
                quantize,
                ..RigidDebrisConfig::default()
            },
            ..DebrisConfig::default()
        },
    );
    build_pit(sys.world_mut(), 4.0, 6.0, 1.0);

    // Rigid chunks from offline FracturePieces.
    let pieces = FracturePieces::box_grid(2, 2, 2, [0.18, 0.18, 0.18], 700.0);
    let outcomes = sys.spawn_fracture_pieces(
        &pieces,
        Transform::new(Vec3::new(0.0, 1.8, 0.0), Quaternion::IDENTITY),
        Vec3::new(0.5, 1.2, -0.3),
        1.5,
        &HullParams::default(),
        &PinnedLibm,
    );
    assert!(outcomes.iter().all(|o| matches!(o, SpawnOutcome::Spawned(_))));

    // Ballistic closed-form chunk.
    assert!(matches!(
        sys.spawn_chunk(
            SpawnChunkRequest {
                position: Vec3::new(-1.0, 2.0, 0.5),
                rotation: Quaternion::IDENTITY,
                orientation_rad: [0.1, 0.2, 0.3],
                linear_velocity: Vec3::new(1.5, 4.0, -0.8),
                angular_velocity: Vec3::new(2.0, 1.0, -1.5),
                lifetime: Some(4.0),
                kind: ChunkKindSpec::BallisticClosedForm {
                    half_height: 0.12,
                    seed: 42,
                },
            },
            &PinnedLibm,
        ),
        SpawnOutcome::Spawned(_)
    ));

    // Stepped F32 chunk.
    assert!(matches!(
        sys.spawn_chunk(
            SpawnChunkRequest {
                position: Vec3::new(1.0, 2.0, -0.5),
                rotation: Quaternion::IDENTITY,
                orientation_rad: [0.0, 0.5, 0.0],
                linear_velocity: Vec3::new(-1.0, 3.0, 1.2),
                angular_velocity: Vec3::new(1.0, -2.0, 0.5),
                lifetime: Some(4.0),
                kind: ChunkKindSpec::BallisticStepped {
                    scalar: PoseScalarKind::F32,
                    half_height: 0.1,
                },
            },
            &PinnedLibm,
        ),
        SpawnOutcome::Spawned(_)
    ));

    // Stepped Fixed chunk (mm, mrad, Q10 velocity per tick).
    assert!(matches!(
        sys.spawn_chunk(
            SpawnChunkRequest {
                position: Vec3::new(0.0, 2.2, 1.0),
                rotation: Quaternion::IDENTITY,
                orientation_rad: [0.2, 0.0, -0.1],
                linear_velocity: Vec3::new(0.8, 3.5, -1.0),
                angular_velocity: Vec3::new(-1.0, 1.5, 0.8),
                lifetime: Some(4.0),
                kind: ChunkKindSpec::BallisticStepped {
                    scalar: PoseScalarKind::Fixed,
                    half_height: 0.15,
                },
            },
            &PinnedLibm,
        ),
        SpawnOutcome::Spawned(_)
    ));

    sys
}

#[test]
fn strict_and_fast_hashes_match_and_snapshot_continues_identically() {
    let floor = FlatFloor::at(0.0);
    let mut strict = build_mixed_system(Mode::Strict, Some(QuantizeGrid::mm_mrad_q10(60.0)));
    let mut fast = build_mixed_system(Mode::Fast, Some(QuantizeGrid::mm_mrad_q10(60.0)));
    assert_eq!(strict.state_hash(), fast.state_hash());

    for step in 1..=90 {
        strict.step(DT, &floor, &PinnedLibm);
        fast.step(DT, &floor, &PinnedLibm);
        assert_eq!(
            strict.state_hash(),
            fast.state_hash(),
            "Strict != Fast at step {step}"
        );
    }

    // Save framed snapshot at tick 90 and restore into a brand new DebrisSystem.
    let bytes = state::snapshot(&strict, strict.tick()).expect("snapshot saves");
    let (saved_tick, mut restored): (u64, DebrisSystem) = state::restore(&bytes).expect("snapshot loads");
    assert_eq!(saved_tick, strict.tick());
    assert_eq!(restored.state_hash(), strict.state_hash());
    assert_eq!(restored.removal_queue(), strict.removal_queue());

    // Continue both for 120 more ticks (including ballistic expiry at tick 240? step 90+120=210,
    // plus spawn a new chunk at step 150 to exercise removal queue too).
    for step in 91..=250 {
        if step == 150 {
            let req = rigid_box_req(
                Vec3::new(0.0, 3.0, 0.0),
                [0.2, 0.2, 0.2],
                Vec3::new(0.2, -1.0, 0.1),
                Vec3::ZERO,
                Some(1.0),
            );
            let a = strict.spawn_chunk(req.clone(), &PinnedLibm);
            let b = restored.spawn_chunk(req.clone(), &PinnedLibm);
            let c = fast.spawn_chunk(req, &PinnedLibm);
            assert_eq!(a, b);
            assert_eq!(a, c);
        }
        strict.step(DT, &floor, &PinnedLibm);
        restored.step(DT, &floor, &PinnedLibm);
        fast.step(DT, &floor, &PinnedLibm);
        assert_eq!(
            strict.state_hash(),
            restored.state_hash(),
            "restored diverged from live Strict at step {step}"
        );
        assert_eq!(
            strict.state_hash(),
            fast.state_hash(),
            "Fast diverged from Strict at step {step}"
        );
    }
    strict.world().validate().unwrap();
    restored.world().validate().unwrap();
}

// -------------------------------------------------------------------------------------------------
// 7. Ballistic tier: closed-form bounce rules + hook, generic stepped F32/Fixed, dirty-cell resettle
// -------------------------------------------------------------------------------------------------

fn double_bounce_hook(ctx: BounceContext) -> BounceResult {
    if ctx.bounce_index >= 2 {
        BounceResult {
            velocity: [0.0, 0.0, 0.0],
            angular_velocity: [0.0, 0.0, 0.0],
            resting: true,
        }
    } else {
        BounceResult {
            velocity: [
                ctx.velocity[0] * 0.5,
                -ctx.velocity[1] * 0.6,
                ctx.velocity[2] * 0.5,
            ],
            angular_velocity: [0.0, 0.0, 0.0],
            resting: false,
        }
    }
}

#[test]
fn ballistic_closed_form_rules_and_custom_hook() {
    let floor = FlatFloor::at(1.0);
    let chunk = ClosedFormChunk {
        origin: [0.0, 3.0, 0.0],
        velocity: [2.0, 0.0, 0.0],
        orientation: [0.0, 0.0, 0.0],
        angular_velocity: [0.0, 3.0, 0.0],
        half_height: 0.2,
        seed: 7,
    };

    // ElasticRest: drops 1.8 m to rest_y = 1.2 m (t_hit = sqrt(3.6 / 9.81) ~ 0.6057 s), bounces,
    // and rests well before t = 5.0 s.
    let params = BallisticParams::REGIA;
    let mid_air = eval_closed_form(&chunk, 0.3, &params, &floor, &PinnedLibm);
    assert!(!mid_air.resting);
    assert_eq!(mid_air.bounces, 0);
    assert!((mid_air.position[0] - 0.6).abs() < 1.0e-5);
    assert!((mid_air.position[1] - (3.0 - 0.5 * 9.81 * 0.09)).abs() < 1.0e-4);

    let rested = eval_closed_form(&chunk, 5.0, &params, &floor, &PinnedLibm);
    assert!(rested.resting);
    assert!(rested.bounces >= 2);
    assert!((rested.position[1] - 1.2).abs() < 1.0e-5);
    assert_eq!(rested.velocity, [0.0, 0.0, 0.0]);
    assert!(rested.alive);

    let expired = eval_closed_form(&chunk, params.lifetime + 0.1, &params, &floor, &PinnedLibm);
    assert!(!expired.alive);

    // StopOnFirstHit rests after exactly 1 bounce.
    let stop_params = BallisticParams {
        bounce_rule: BounceRule::StopOnFirstHit,
        ..BallisticParams::REGIA
    };
    let stopped = eval_closed_form(&chunk, 2.0, &stop_params, &floor, &PinnedLibm);
    assert!(stopped.resting);
    assert_eq!(stopped.bounces, 1);
    assert!((stopped.position[1] - 1.2).abs() < 1.0e-5);

    // Custom hook rests on bounce 2.
    let hook_params = BallisticParams {
        bounce_rule: BounceRule::Custom(double_bounce_hook),
        ..BallisticParams::REGIA
    };
    let hooked = eval_closed_form(&chunk, 4.0, &hook_params, &floor, &PinnedLibm);
    assert!(hooked.resting);
    assert_eq!(hooked.bounces, 2);
}

#[test]
fn stepped_f32_and_fixed_settle_and_resettle_on_dirty_cells() {
    let params = BallisticParams {
        bounce_rule: BounceRule::StopOnFirstHit,
        ..BallisticParams::REGIA
    };
    let frame = GridFrame {
        origin: [0.0, 0.0],
        spacing: 2.0,
        ..GridFrame::default()
    };
    // 4x4 height grid initially flat at y = 2.0 m.
    let high_grid = HeightGrid::new(frame, HeightInterp::Bilinear, 4, 4, vec![2.0; 16]).unwrap();
    let high_floor = TerrainFloor(&high_grid);

    let mut sys = DebrisSystem::new(
        WorldDef::default(),
        DebrisConfig {
            ballistic: params,
            default_lifetime: 0.0,
            ..DebrisConfig::default()
        },
    );
    // Spawn two chunks in cell (1, 1) (world x, z in [2, 4)) and one in cell (0, 0).
    let SpawnOutcome::Spawned(f32_in) = sys.spawn_chunk(
        SpawnChunkRequest {
            position: Vec3::new(3.0, 3.5, 3.0),
            rotation: Quaternion::IDENTITY,
            orientation_rad: [0.0; 3],
            linear_velocity: Vec3::ZERO,
            angular_velocity: Vec3::new(0.0, 1.0, 0.0),
            lifetime: None,
            kind: ChunkKindSpec::BallisticStepped {
                scalar: PoseScalarKind::F32,
                half_height: 0.25,
            },
        },
        &PinnedLibm,
    ) else {
        unreachable!()
    };
    let SpawnOutcome::Spawned(fixed_in) = sys.spawn_chunk(
        SpawnChunkRequest {
            position: Vec3::new(3.2, 3.5, 2.8),
            rotation: Quaternion::IDENTITY,
            orientation_rad: [0.0; 3],
            linear_velocity: Vec3::ZERO,
            angular_velocity: Vec3::new(0.0, 1.0, 0.0),
            lifetime: None,
            kind: ChunkKindSpec::BallisticStepped {
                scalar: PoseScalarKind::Fixed,
                half_height: 0.25,
            },
        },
        &PinnedLibm,
    ) else {
        unreachable!()
    };
    let SpawnOutcome::Spawned(fixed_out) = sys.spawn_chunk(
        SpawnChunkRequest {
            position: Vec3::new(0.5, 3.5, 0.5),
            rotation: Quaternion::IDENTITY,
            orientation_rad: [0.0; 3],
            linear_velocity: Vec3::ZERO,
            angular_velocity: Vec3::ZERO,
            lifetime: None,
            kind: ChunkKindSpec::BallisticStepped {
                scalar: PoseScalarKind::Fixed,
                half_height: 0.25,
            },
        },
        &PinnedLibm,
    ) else {
        unreachable!()
    };

    for _ in 0..120 {
        sys.step(DT, &high_floor, &PinnedLibm);
    }
    for id in [f32_in, fixed_in, fixed_out] {
        let p = sys.query_chunk_pose(id, &high_floor, &PinnedLibm).unwrap();
        assert!(p.resting, "chunk {id:?} did not rest");
        assert!((p.position.y - 2.25).abs() <= 0.002, "rest y {:?}", p.position);
    }

    // Lower the terrain to y = 0.5 m and notify ONLY dirty cell (1, 1).
    let low_grid = HeightGrid::new(frame, HeightInterp::Bilinear, 4, 4, vec![0.5; 16]).unwrap();
    let low_floor = TerrainFloor(&low_grid);
    let woken = sys.notify_dirty_cells(&[DirtyCell { col: 1, row: 1 }], &frame);
    assert_eq!(woken, 2);

    for _ in 0..120 {
        sys.step(DT, &low_floor, &PinnedLibm);
    }
    // Chunks in cell (1, 1) re-settled to 0.75 m; chunk in cell (0, 0) stayed at 2.25 m.
    let p_f32 = sys.query_chunk_pose(f32_in, &low_floor, &PinnedLibm).unwrap();
    let p_fix = sys.query_chunk_pose(fixed_in, &low_floor, &PinnedLibm).unwrap();
    let p_out = sys.query_chunk_pose(fixed_out, &low_floor, &PinnedLibm).unwrap();
    assert!(p_f32.resting && (p_f32.position.y - 0.75).abs() <= 0.002);
    assert!(p_fix.resting && (p_fix.position.y - 0.75).abs() <= 0.002);
    assert!(p_out.resting && (p_out.position.y - 2.25).abs() <= 0.002);

    // Direct generic step_chunk check on both scalars with identical call site.
    let mut a = SteppedChunk::<F32Scalar>::from_si([0.0, 2.0, 0.0], [0.0; 3], [0.0; 3], [0.0; 3], 0.1, DT);
    let mut b = SteppedChunk::<FixedScalar>::from_si([0.0, 2.0, 0.0], [0.0; 3], [0.0; 3], [0.0; 3], 0.1, DT);
    for _ in 0..90 {
        step_chunk(&mut a, &params, DT, &FlatFloor::at(0.0));
        step_chunk(&mut b, &params, DT, &FlatFloor::at(0.0));
    }
    assert!(a.resting && b.resting);
    assert!((a.position_m()[1] - b.position_m()[1]).abs() <= 0.002);
}

// -------------------------------------------------------------------------------------------------
// 8. Offline fracture pieces codec, hull build and hostile decode
// -------------------------------------------------------------------------------------------------

#[test]
fn fracture_pieces_round_trip_hull_conversion_and_hostile_refusal() {
    let pieces = FracturePieces::new(vec![
        FracturePiece {
            name: "hull_a".to_owned(),
            hulls: vec![FractureHull::box_corners([0.0, 0.0, 0.0], [0.3, 0.2, 0.4])],
            local_position: [-0.3, 0.0, 0.0],
            local_rotation: [0.0, 0.0, 0.0, 1.0],
            mass: PieceMass::Mass(12.0),
            friction: 0.65,
            restitution: 0.1,
        },
        FracturePiece {
            name: "compound_b".to_owned(),
            hulls: vec![
                FractureHull::box_corners([-0.1, 0.0, 0.0], [0.15, 0.15, 0.15]),
                FractureHull::box_corners([0.1, 0.0, 0.0], [0.15, 0.15, 0.15]),
            ],
            local_position: [0.3, 0.1, 0.0],
            local_rotation: [0.0, 0.0, 0.0, 1.0],
            mass: PieceMass::Density(900.0),
            friction: 0.5,
            restitution: 0.2,
        },
    ])
    .expect("valid fracture pieces");

    let bytes = pieces.encode().expect("encode");
    let decoded = FracturePieces::decode(&bytes).expect("decode");
    assert_eq!(decoded, pieces);
    assert_eq!(decoded.encode().expect("re-encode"), bytes);
    assert_eq!(decoded.fingerprint().unwrap(), pieces.fingerprint().unwrap());

    // Hull conversion verifies exact mass from PieceMass::Mass.
    let (hull_a, density_a) = pieces.pieces[0]
        .to_runtime_hull(&HullParams::default())
        .expect("runtime hull a");
    let mass_a = density_a * hull_a.volume;
    assert!((mass_a - 12.0).abs() < 1.0e-4, "mass_a = {mass_a}");
    let (hull_b, density_b) = pieces.pieces[1]
        .to_runtime_hull(&HullParams::default())
        .expect("runtime hull b");
    assert!(hull_b.volume > 0.0);
    assert_eq!(density_b, 900.0);

    // Every truncated prefix fails cleanly.
    for cut in 0..bytes.len() {
        assert!(FracturePieces::decode(&bytes[..cut]).is_err());
    }
    // Wrong magic & wrong version & trailing byte.
    let mut bad_magic = bytes.clone();
    bad_magic[0] = b'X';
    assert_eq!(
        FracturePieces::decode(&bad_magic),
        Err(FractureDecodeError::Invalid("magic"))
    );
    let mut bad_ver = bytes.clone();
    bad_ver[6] = b'9';
    bad_ver[7] = b'9';
    assert!(matches!(
        FracturePieces::decode(&bad_ver),
        Err(FractureDecodeError::Invalid(msg)) if msg.contains("unsupported format version")
    ));
    let mut trailing = bytes.clone();
    trailing.push(0);
    assert_eq!(
        FracturePieces::decode(&trailing),
        Err(FractureDecodeError::Invalid("trailing bytes"))
    );
}

// -------------------------------------------------------------------------------------------------
// 9. Strict goldens with PLATFORM LEGS output (locked after x86-64 + aarch64 verification)
// -------------------------------------------------------------------------------------------------

/// Rigid debris golden: 32 fracture-piece hulls dropped into a pit with quantize-on-store enabled,
/// stepped 180 ticks (3 s) in Strict and Fast mode.
#[test]
fn strict_golden_det_debris_rigid_quantized() {
    let floor = FlatFloor::at(0.0);
    let build = |mode: Mode| {
        let mut sys = DebrisSystem::new(
            WorldDef {
                mode,
                enable_sleep: true,
                substeps: 4,
                ..WorldDef::default()
            },
            DebrisConfig {
                max_chunks: 64,
                default_lifetime: 0.0,
                rigid: RigidDebrisConfig {
                    quantize: Some(QuantizeGrid::mm_mrad_q10(60.0)),
                    ..RigidDebrisConfig::default()
                },
                ..DebrisConfig::default()
            },
        );
        build_pit(sys.world_mut(), 3.0, 6.0, 1.0);
        let pieces = FracturePieces::box_grid(4, 2, 4, [0.16, 0.16, 0.16], 750.0);
        sys.spawn_fracture_pieces(
            &pieces,
            Transform::new(Vec3::new(0.0, 1.6, 0.0), Quaternion::IDENTITY),
            Vec3::new(0.3, 1.0, -0.2),
            1.8,
            &HullParams::default(),
            &PinnedLibm,
        );
        sys
    };

    let mut strict = build(Mode::Strict);
    let mut fast = build(Mode::Fast);
    for step in 1..=180 {
        strict.step(DT, &floor, &PinnedLibm);
        fast.step(DT, &floor, &PinnedLibm);
        assert_eq!(
            strict.state_hash(),
            fast.state_hash(),
            "Fast diverged from Strict at step {step}"
        );
    }
    strict.world().validate().unwrap();
    let hash = strict.state_hash();
    println!("PLATFORM LEGS: strict_golden_det_debris_rigid_quantized {hash:#018x}");
    assert_eq!(
        hash, LOCKED_RIGID_QUANTIZED_HASH,
        "strict_golden_det_debris_rigid_quantized moved: got {hash:#018x}"
    );
}

/// Mixed-tier debris golden: rigid hulls + closed-form + stepped F32 + stepped Fixed stepped
/// 180 ticks in Strict and Fast mode.
#[test]
fn strict_golden_det_debris_mixed() {
    let floor = FlatFloor::at(0.0);
    let mut strict = build_mixed_system(Mode::Strict, None);
    let mut fast = build_mixed_system(Mode::Fast, None);
    for step in 1..=180 {
        strict.step(DT, &floor, &PinnedLibm);
        fast.step(DT, &floor, &PinnedLibm);
        assert_eq!(
            strict.state_hash(),
            fast.state_hash(),
            "Fast diverged from Strict at step {step}"
        );
    }
    strict.world().validate().unwrap();
    let hash = strict.state_hash();
    println!("PLATFORM LEGS: strict_golden_det_debris_mixed {hash:#018x}");
    assert_eq!(
        hash, LOCKED_MIXED_HASH,
        "strict_golden_det_debris_mixed moved: got {hash:#018x}"
    );
}

/// Verify `DebrisFloor` + `ChunkCollide` + `sqrt` helper stay finite under extreme inputs.
#[test]
fn degenerate_and_zero_dt_steps_stay_finite() {
    let mut sys = DebrisSystem::new(WorldDef::default(), DebrisConfig::default());
    let floor = FlatFloor::at(0.0);
    assert!(matches!(
        sys.spawn_chunk(
            rigid_box_req(
                Vec3::new(0.0, 1.0, 0.0),
                [0.2, 0.2, 0.2],
                Vec3::ZERO,
                Vec3::ZERO,
                None
            ),
            &PinnedLibm,
        ),
        SpawnOutcome::Spawned(_)
    ));
    let _ = sys.step(0.0, &floor, &PinnedLibm);
    let _ = sys.step(DT, &floor, &PinnedLibm);
    assert!(
        sqrt(
            sys.world()
                .position(match sys.chunks()[0].state {
                    ChunkState::Rigid { body_id, .. } => body_id,
                    _ => unreachable!(),
                })
                .length_squared()
        )
        .is_finite()
    );
}

// Strict goldens. Inertia uses `(R * I) * Rᵀ` (ADR-14732, re-pinned in ADR-14795).
// ADR-15060 revisits a multi-point contact on a finite convex static that one soft push leaves
// past LINEAR_SLOP, so the cuboid pit settles to these hashes.
const LOCKED_RIGID_QUANTIZED_HASH: u64 = 0x646f_6a2b_2740_90c9;
const LOCKED_MIXED_HASH: u64 = 0x2cef_1d0d_746a_795d;
