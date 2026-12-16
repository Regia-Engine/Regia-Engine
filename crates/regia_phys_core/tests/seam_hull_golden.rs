// SPDX-License-Identifier: MPL-2.0
//! Cross-architecture Strict/Fast golden for multi-part convex hulls and [`AxisHoverSeamDriver`]
//! on [`regia_phys_core::seam::Seam`] (ADR-15574).
//!
//! Prints `PLATFORM LEGS: seam_multi_part_hull_golden 0x...` for cross-architecture comparison
//! (x86_64 Linux, aarch64 Linux/macOS, x86_64 Windows).

use std::sync::Arc;

use regia_phys_core::BodyType;
use regia_phys_core::arena::EntityId;
use regia_phys_core::body::{BodyDef, ShapeDef};
use regia_phys_core::collide::step::NoStatics;
use regia_phys_core::det_math::Mode;
use regia_phys_core::geom::shape::Shape;
use regia_phys_core::geom::{CollisionModel, ConvexPart, HullParams};
use regia_phys_core::hash::{Mix, STATE_HASH_TAG, StateHash};
use regia_phys_core::hover::{
    AxisHoverSeamDriver, HoverClass, HoverGround, HoverInput, HoverParams, HoverState,
};
use regia_phys_core::linalg::{Quaternion, Vec3};
use regia_phys_core::query::floor::{FloorHitId, FloorKind, FloorQuery, FloorRule, FloorSample};
use regia_phys_core::seam::{
    ControllerDef, DefaultSeamHooks, Seam, SeamEvent, SeamParams, StandIn, hull_shape_from_model,
};
use regia_phys_core::state::{restore, snapshot};
use regia_phys_core::types::ColliderShape;
use regia_phys_core::world::WorldDef;

const DT: f32 = 1.0 / 60.0;
const TICKS: u32 = 300;
const LOCKED_SEAM_MULTI_PART_HULL_300: u64 = 0x9573_ea2c_1770_8a05;

fn eid(index: u32) -> EntityId {
    EntityId { index, generation: 1 }
}

fn box_pts(c: [f32; 3], h: [f32; 3]) -> Vec<[f32; 3]> {
    let mut out = Vec::with_capacity(8);
    for sx in [-1.0f32, 1.0] {
        for sy in [-1.0, 1.0] {
            for sz in [-1.0, 1.0] {
                out.push([c[0] + sx * h[0], c[1] + sy * h[1], c[2] + sz * h[2]]);
            }
        }
    }
    out
}

fn multi_part_craft_model() -> Arc<CollisionModel> {
    let hp = HullParams::default();
    let chassis = ConvexPart::from_points("chassis", &box_pts([0.0, -0.15, 0.0], [1.8, 0.35, 2.0]), &hp)
        .expect("chassis");
    let turret =
        ConvexPart::from_points("turret", &box_pts([0.0, 0.9, -0.1], [0.5, 0.7, 0.6]), &hp).expect("turret");
    let wing_l = ConvexPart::from_points("wing_l", &box_pts([-1.6, 0.4, 0.2], [0.25, 0.45, 0.9]), &hp)
        .expect("wing_l");
    Arc::new(CollisionModel::from_parts(vec![chassis, turret, wing_l]).expect("craft model"))
}

fn obstacle_pylon_model() -> Arc<CollisionModel> {
    let hp = HullParams::default();
    let base =
        ConvexPart::from_points("base", &box_pts([0.0, 0.0, 0.0], [1.2, 0.6, 1.2]), &hp).expect("base");
    let spire =
        ConvexPart::from_points("spire", &box_pts([0.0, 1.2, 0.0], [0.5, 0.8, 0.5]), &hp).expect("spire");
    Arc::new(CollisionModel::from_parts(vec![base, spire]).expect("pylon model"))
}

struct SlopedGround;

impl FloorQuery for SlopedGround {
    fn floor_under(&self, xz: [f32; 2], _y: f32) -> Option<FloorSample> {
        let h = 0.02 * xz[0] + 0.015 * xz[1];
        let normal = regia_phys_core::geom::height::normal([0.02, 0.015]);
        Some(FloorSample {
            y: h,
            normal,
            kind: FloorKind::Terrain,
            layer: 0,
            hit_id: FloorHitId::Terrain,
            rule: FloorRule::TerrainOnly,
        })
    }

    fn raw_ground(&self, xz: [f32; 2]) -> Option<FloorSample> {
        self.floor_under(xz, 0.0)
    }

    fn nearest_floor(&self, xz: [f32; 2], y: f32) -> Option<FloorSample> {
        self.floor_under(xz, y)
    }

    fn rest_floor(&self, xz: [f32; 2], y: f32, _c: f32) -> Option<FloorSample> {
        self.floor_under(xz, y)
    }

    fn ceiling_over(&self, _xz: [f32; 2], _y: f32) -> Option<f32> {
        None
    }

    fn layer_of_point(&self, _p: [f32; 3]) -> u32 {
        0
    }
}

impl HoverGround for SlopedGround {}

fn hash_events(events: &[SeamEvent], mix: &mut Mix) {
    mix.u64(events.len() as u64);
    for e in events {
        mix.u64(e.kind as u64);
        mix.u64(u64::from(e.a.index));
        mix.u64(u64::from(e.b.index));
        e.impulse.hash_into(mix);
        mix.f32(e.normal_impulse);
        e.point.hash_into(mix);
        e.normal.hash_into(mix);
        mix.f32(e.closing_speed);
    }
}

fn build_scene(mode: Mode, perturb_x: f32) -> (Seam, Vec<(EntityId, HoverState)>) {
    let craft_model = multi_part_craft_model();
    let craft_shape = hull_shape_from_model(&craft_model);
    let pylon_model = obstacle_pylon_model();
    let pylon_shape = hull_shape_from_model(&pylon_model);

    let def = WorldDef {
        mode,
        gravity: Vec3::ZERO,
        enable_sleep: false,
        ..WorldDef::default()
    };
    let mut seam = Seam::new(def, SeamParams::default());

    let mut states = Vec::new();
    let spawns = [
        (1u32, Vec3::new(-2.0 + perturb_x, 1.0, -8.0), StandIn::Kinematic),
        (
            2u32,
            Vec3::new(2.2, 1.0, -6.0),
            StandIn::Driven {
                hertz: 8.0,
                damping_ratio: 1.0,
                max_force: 2.0e5,
            },
        ),
    ];
    for (id, pos, stand_in) in spawns {
        let mut hs = HoverState::new(HoverClass {
            altitude: 1.0,
            veloc_forward: 16.0,
            veloc_strafe: 8.0,
            accel_thrust: 22.0,
            omega_turn: 1.8,
            ..HoverClass::default()
        });
        hs.pose.position = pos;
        seam.add_controller_with_hull(
            &ControllerDef {
                entity: eid(id),
                position: pos,
                rotation: Quaternion::IDENTITY,
                velocity: Vec3::ZERO,
                shape: craft_shape,
                mass: 1800.0,
                stand_in,
            },
            Some(Arc::clone(&craft_model)),
        )
        .expect("craft");
        states.push((eid(id), hs));
    }

    // Light Push crates along the tracks.
    for i in 0..4u32 {
        let p = Vec3::new(-2.0 + 1.4 * i as f32, 1.1, -1.0 + 2.5 * i as f32);
        let shape = ColliderShape::Box {
            centre: [0.0; 3],
            half: [0.35, 0.35, 0.35],
        };
        let mut bdef = BodyDef::new(
            BodyType::Dynamic,
            p,
            ShapeDef::new(Shape::cuboid(0.35, 0.35, 0.35)),
        );
        bdef.enable_sleep = false;
        let bid = seam.create_body(eid(10 + i), &bdef, shape).expect("crate");
        let unit = Shape::cuboid(0.35, 0.35, 0.35).mass_data(1.0);
        seam.world_mut().set_mass_data(
            bid,
            regia_phys_core::MassData {
                mass: 65.0,
                center: unit.center,
                inertia: unit.inertia.scale(65.0 / unit.mass),
            },
        );
    }

    // Heavy multi-part Obstacle pylon ahead.
    let mut odef = BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(0.0, 1.0, 7.5),
        ShapeDef::new(Shape::sphere(Vec3::ZERO, 1.0)),
    );
    odef.enable_sleep = false;
    let oid = seam
        .create_body_with_hull(eid(30), &odef, pylon_shape, Some(pylon_model))
        .expect("pylon");
    let unit = seam.body_shape(eid(30)).expect("pylon shape").mass_data(1.0);
    seam.world_mut().set_mass_data(
        oid,
        regia_phys_core::MassData {
            mass: 22_000.0,
            center: unit.center,
            inertia: unit.inertia.scale(22_000.0 / unit.mass),
        },
    );

    (seam, states)
}

fn run_scene(mode: Mode, perturb_x: f32) -> (u64, usize) {
    let (mut seam, mut states) = build_scene(mode, perturb_x);
    let params = HoverParams {
        mode,
        tick_hz: 60.0,
        ..HoverParams::default()
    };
    let mut mix = Mix::new(STATE_HASH_TAG);
    let mut total_events = 0usize;
    for tick in 0..TICKS {
        let turn_a = if tick < 120 { 0.12 } else { -0.15 };
        let turn_b = if tick < 150 { -0.1 } else { 0.14 };
        let inputs = [
            (
                eid(1),
                HoverInput {
                    throttle: 1.0,
                    strafe: 0.1,
                    turn: turn_a,
                    manual: true,
                    ..HoverInput::default()
                },
            ),
            (
                eid(2),
                HoverInput {
                    throttle: 0.9,
                    strafe: -0.15,
                    turn: turn_b,
                    manual: true,
                    ..HoverInput::default()
                },
            ),
        ];
        let mut driver = AxisHoverSeamDriver::new(&mut states, &inputs, &SlopedGround, &params);
        seam.step_with_driver(DT, &NoStatics, &mut DefaultSeamHooks, &mut driver);
        mix.u64(seam.state_hash());
        for (_, hs) in &states {
            mix.u64(hs.state_hash());
        }
        hash_events(seam.events(), &mut mix);
        total_events += seam.events().len();
    }
    (mix.finish(), total_events)
}

#[test]
fn seam_multi_part_hull_golden() {
    let (strict, events) = run_scene(Mode::Strict, 0.0);
    let (fast, fast_events) = run_scene(Mode::Fast, 0.0);
    println!("PLATFORM LEGS: seam_multi_part_hull_golden 0x{strict:016x} events={events}");
    assert!(events > 5, "scene must exercise real contacts, got {events}");
    assert_eq!(strict, fast, "Strict and Fast diverged");
    assert_eq!(events, fast_events);

    // Mid-run snapshot restore control at tick 150.
    let (mut live, mut live_states) = build_scene(Mode::Strict, 0.0);
    let params = HoverParams {
        mode: Mode::Strict,
        tick_hz: 60.0,
        ..HoverParams::default()
    };
    for tick in 0..150u32 {
        let turn_a = if tick < 120 { 0.12 } else { -0.15 };
        let inputs = [
            (
                eid(1),
                HoverInput {
                    throttle: 1.0,
                    strafe: 0.1,
                    turn: turn_a,
                    manual: true,
                    ..HoverInput::default()
                },
            ),
            (
                eid(2),
                HoverInput {
                    throttle: 0.9,
                    strafe: -0.15,
                    turn: -0.1,
                    manual: true,
                    ..HoverInput::default()
                },
            ),
        ];
        let mut driver = AxisHoverSeamDriver::new(&mut live_states, &inputs, &SlopedGround, &params);
        live.step_with_driver(DT, &NoStatics, &mut DefaultSeamHooks, &mut driver);
    }
    let bytes = snapshot(&live, 150).expect("snapshot");
    let (tick, mut restored): (u64, Seam) = restore(&bytes).expect("restore");
    assert_eq!(tick, 150);
    let mut restored_states = live_states.clone();
    for _ in 150..TICKS {
        let inputs = [
            (
                eid(1),
                HoverInput {
                    throttle: 1.0,
                    strafe: 0.1,
                    turn: -0.15,
                    manual: true,
                    ..HoverInput::default()
                },
            ),
            (
                eid(2),
                HoverInput {
                    throttle: 0.9,
                    strafe: -0.15,
                    turn: 0.14,
                    manual: true,
                    ..HoverInput::default()
                },
            ),
        ];
        let mut d1 = AxisHoverSeamDriver::new(&mut live_states, &inputs, &SlopedGround, &params);
        live.step_with_driver(DT, &NoStatics, &mut DefaultSeamHooks, &mut d1);
        let mut d2 = AxisHoverSeamDriver::new(&mut restored_states, &inputs, &SlopedGround, &params);
        restored.step_with_driver(DT, &NoStatics, &mut DefaultSeamHooks, &mut d2);
        assert_eq!(live.state_hash(), restored.state_hash());
        assert_eq!(live.events(), restored.events());
    }

    // Planted bit-flip sensitivity check.
    let (perturbed, _) = run_scene(Mode::Strict, f32::from_bits(1.0f32.to_bits() + 1) - 1.0);
    assert_ne!(strict, perturbed, "golden hash must detect a 1-ULP state change");

    assert_eq!(
        strict, LOCKED_SEAM_MULTI_PART_HULL_300,
        "seam_multi_part_hull_golden: got 0x{strict:016x}, expected 0x{LOCKED_SEAM_MULTI_PART_HULL_300:016x}"
    );
}
