// SPDX-License-Identifier: MPL-2.0
//! Cross-architecture Strict/Fast golden for [`HoverSeam`] (`regia_detsim::hover::host::seam` <->
//! `regia_phys_core::seam`, ADR-15574).
//!
//! Steps three multi-part convex hover hulls (both Kinematic and Driven stand-ins) on a rolling
//! floor against light Push crates and heavy multi-part Obstacle blocks for 300 ticks, checking
//! Strict == Fast, mid-run `DetState` restore, 1-ULP sensitivity and the locked cross-arch hash.
//!
//! Prints `PLATFORM LEGS: hover_hull_seam_golden 0x...` for x86_64/aarch64/Windows comparison.

use std::sync::Arc;

use regia_detsim::hover::host::{
    FleetHull, FleetInput, FloorFn, HoverBody, HoverHullGeometry, HoverHullShape, HoverSeam,
};
use regia_detsim::hover::{ClimbTuning, HoverLimits, HoverParams, WorldPhysics};
use regia_detsim::math;
use regia_detsim::tick::tick_dt;
use regia_phys_core::arena::EntityId;
use regia_phys_core::body::{BodyDef, BodyType, ShapeDef};
use regia_phys_core::collide::step::NoStatics;
use regia_phys_core::det_math::Mode;
use regia_phys_core::geom::shape::Shape;
use regia_phys_core::geom::{CollisionModel, ConvexPart, HullParams};
use regia_phys_core::hash::{Mix, STATE_HASH_TAG, StateHash};
use regia_phys_core::linalg::Vec3;
use regia_phys_core::seam::{SeamEvent, SeamParams, StandIn, hull_shape_from_model};
use regia_phys_core::state::{restore, snapshot};
use regia_phys_core::types::ColliderShape;
use regia_phys_core::world::WorldDef;

const TICKS: u32 = 300;
const LOCKED_HOVER_HULL_SEAM_300: u64 = 0xd3e6_4f13_7a5d_c580;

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

fn rolling_floor() -> FloorFn<impl Fn(f32, f32) -> f32> {
    FloorFn(|x: f32, z: f32| 0.35 * math::sin(0.08 * x) * math::cos(0.06 * z))
}

fn build_hover_seam(mode: Mode, perturb_one_ulp: bool) -> HoverSeam {
    let tank_geom = HoverHullGeometry::from_boxes(&[
        ("chassis", [0.0, -0.15, 0.0], [1.8, 0.35, 2.2]),
        ("turret", [0.0, 0.9, -0.2], [0.55, 0.65, 0.7]),
        ("left_pod", [-1.6, 0.35, 0.3], [0.25, 0.4, 0.9]),
    ])
    .expect("tank geom");
    let scout_geom = HoverHullGeometry::from_boxes(&[
        ("body", [0.0, 0.0, 0.0], [1.1, 0.35, 1.6]),
        ("nose", [0.0, 0.05, 1.8], [0.5, 0.25, 0.5]),
    ])
    .expect("scout geom");

    let tank_hull = FleetHull::new(HoverParams::DEFAULT_HULL, 2.2, 1.8);
    let scout_params = HoverParams {
        max_forward_speed: 36.0,
        thrust_accel: 22.0,
        ..HoverParams::DEFAULT_HULL
    };
    let scout_hull = FleetHull::new(scout_params, 1.8, 1.1);

    let tank_shape = HoverHullShape {
        geometry: tank_geom,
        mass_kg: 2400.0,
        stand_in: StandIn::Kinematic,
    };
    let scout_shape = HoverHullShape {
        geometry: scout_geom,
        mass_kg: 1100.0,
        stand_in: StandIn::Driven {
            hertz: 10.0,
            damping_ratio: 1.0,
            max_force: 1.8e5,
        },
    };

    let def = WorldDef {
        mode,
        gravity: Vec3::ZERO,
        enable_sleep: false,
        ..WorldDef::default()
    };
    let mut hs = HoverSeam::new(
        vec![(tank_hull, tank_shape), (scout_hull, scout_shape)],
        def,
        SeamParams::default(),
    )
    .expect("hover seam");

    let floor = rolling_floor();
    let x0 = if perturb_one_ulp {
        f32::from_bits((-3.5f32).to_bits() + 1)
    } else {
        -3.5
    };
    let f0 = floor.0(x0, -10.0);
    let f1 = floor.0(3.5, -10.0);
    let f2 = floor.0(0.0, 12.0);
    hs.push_hull(HoverBody::at_rest([x0, f0, -10.0], 0.15, &tank_hull.params), 0)
        .expect("tank 0");
    hs.push_hull(HoverBody::at_rest([3.5, f1, -10.0], -0.2, &scout_hull.params), 1)
        .expect("scout 1");
    hs.push_hull(
        HoverBody::at_rest([0.0, f2, 12.0], core::f32::consts::PI, &tank_hull.params),
        0,
    )
    .expect("tank 2");

    // Five light Push crates scattered across the arena.
    for i in 0..5u32 {
        let x = -3.0 + 1.5 * i as f32;
        let z = -3.0 + 2.0 * (i % 3) as f32;
        let y = floor.0(x, z) + 1.0;
        let shape = ColliderShape::Box {
            centre: [0.0; 3],
            half: [0.35, 0.35, 0.35],
        };
        let mut bdef = BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(x, y, z),
            ShapeDef::new(Shape::cuboid(0.35, 0.35, 0.35)),
        );
        bdef.enable_sleep = false;
        let bid = hs.create_body(eid(100 + i), &bdef, shape, None).expect("crate");
        let unit = Shape::cuboid(0.35, 0.35, 0.35).mass_data(1.0);
        hs.seam_mut().world_mut().set_mass_data(
            bid,
            regia_phys_core::MassData {
                mass: 55.0,
                center: unit.center,
                inertia: unit.inertia.scale(55.0 / unit.mass),
            },
        );
    }

    // One heavy multi-part Obstacle bastion in the center.
    let hp = HullParams::default();
    let bastion = Arc::new(
        CollisionModel::from_parts(vec![
            ConvexPart::from_points("base", &box_pts([0.0, 0.0, 0.0], [1.4, 0.8, 1.4]), &hp).expect("base"),
            ConvexPart::from_points("tower", &box_pts([0.0, 1.4, 0.0], [0.6, 0.9, 0.6]), &hp).expect("tower"),
        ])
        .expect("bastion"),
    );
    let bshape = hull_shape_from_model(&bastion);
    let by = floor.0(0.0, 1.5) + 0.8;
    let mut odef = BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(0.0, by, 1.5),
        ShapeDef::new(Shape::sphere(Vec3::ZERO, 1.0)),
    );
    odef.enable_sleep = false;
    let oid = hs
        .create_body(eid(200), &odef, bshape, Some(bastion))
        .expect("bastion body");
    let unit = hs
        .seam()
        .body_shape(eid(200))
        .expect("bastion shape")
        .mass_data(1.0);
    hs.seam_mut().world_mut().set_mass_data(
        oid,
        regia_phys_core::MassData {
            mass: 30_000.0,
            center: unit.center,
            inertia: unit.inertia.scale(30_000.0 / unit.mass),
        },
    );

    hs
}

fn inputs_for(tick: u32) -> [FleetInput; 3] {
    let steer0 = if tick < 120 { 0.15 } else { -0.25 };
    let steer1 = if tick < 140 { -0.2 } else { 0.2 };
    let steer2 = if tick < 160 { 0.1 } else { -0.1 };
    [
        FleetInput::new(0, [1.0, 0.15, steer0]),
        FleetInput::new(1, [0.95, -0.2, steer1]),
        FleetInput::new(2, [0.85, 0.0, steer2]),
    ]
}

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

fn run_scene(mode: Mode, perturb_one_ulp: bool) -> (u64, usize) {
    let mut hs = build_hover_seam(mode, perturb_one_ulp);
    let floor = rolling_floor();
    let mut mix = Mix::new(STATE_HASH_TAG);
    let mut total_events = 0usize;
    for tick in 0..TICKS {
        let inputs = inputs_for(tick);
        hs.step_all(
            &inputs,
            &floor,
            &NoStatics,
            &WorldPhysics::EARTH,
            &HoverLimits::DEFAULT,
            &ClimbTuning::AIR_TIME,
            tick_dt(),
        );
        mix.u64(hs.state_hash());
        hash_events(hs.events(), &mut mix);
        total_events += hs.events().len();
    }
    (mix.finish(), total_events)
}

#[test]
fn hover_hull_seam_golden() {
    let (strict, events) = run_scene(Mode::Strict, false);
    let (fast, fast_events) = run_scene(Mode::Fast, false);
    println!("PLATFORM LEGS: hover_hull_seam_golden 0x{strict:016x} events={events}");
    assert!(
        events > 10,
        "golden scene must exercise real seam contacts, got {events}"
    );
    assert_eq!(strict, fast, "Strict and Fast diverged");
    assert_eq!(events, fast_events);

    // Mid-run snapshot restore control at tick 150.
    let mut live = build_hover_seam(Mode::Strict, false);
    let floor = rolling_floor();
    for tick in 0..150u32 {
        let inputs = inputs_for(tick);
        live.step_all(
            &inputs,
            &floor,
            &NoStatics,
            &WorldPhysics::EARTH,
            &HoverLimits::DEFAULT,
            &ClimbTuning::AIR_TIME,
            tick_dt(),
        );
    }
    let bytes = snapshot(&live, 150).expect("snapshot");
    let (tick, mut restored): (u64, HoverSeam) = restore(&bytes).expect("restore");
    assert_eq!(tick, 150);
    assert_eq!(live.state_hash(), restored.state_hash());
    for tick in 150..TICKS {
        let inputs = inputs_for(tick);
        live.step_all(
            &inputs,
            &floor,
            &NoStatics,
            &WorldPhysics::EARTH,
            &HoverLimits::DEFAULT,
            &ClimbTuning::AIR_TIME,
            tick_dt(),
        );
        restored.step_all(
            &inputs,
            &floor,
            &NoStatics,
            &WorldPhysics::EARTH,
            &HoverLimits::DEFAULT,
            &ClimbTuning::AIR_TIME,
            tick_dt(),
        );
        assert_eq!(live.state_hash(), restored.state_hash());
        assert_eq!(live.events(), restored.events());
    }

    // 1-ULP sensitivity check.
    let (perturbed, _) = run_scene(Mode::Strict, true);
    assert_ne!(strict, perturbed, "golden must detect a 1-ULP change");

    assert_eq!(
        strict, LOCKED_HOVER_HULL_SEAM_300,
        "hover_hull_seam_golden: got 0x{strict:016x}, expected 0x{LOCKED_HOVER_HULL_SEAM_300:016x}"
    );
}
