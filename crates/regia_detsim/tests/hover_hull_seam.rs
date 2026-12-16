// SPDX-License-Identifier: MPL-2.0
//! Integration tests for [`HoverSeam`] (`regia_detsim::hover::host::seam` <->
//! `regia_phys_core::seam`, ADR-15574): bit-identity without contacts, Push crates, Obstacle
//! walls, concave multi-part convex hulls, hull-hull collisions, multi-level `FloorQuery`
//! (`LayeredGround`), Strict/Fast equality and mid-run `DetState` restore.

use regia_detsim::hover::host::{
    FlatFloor, FleetHull, FleetInput, FloorFn, HoverBody, HoverFleet, HoverHullGeometry, HoverHullShape,
    HoverSeam,
};
use regia_detsim::hover::{ClimbTuning, HoverLimits, HoverParams, WorldPhysics};
use regia_detsim::tick::tick_dt;
use regia_phys_core::arena::EntityId;
use regia_phys_core::body::{BodyDef, BodyType, ShapeDef};
use regia_phys_core::collide::step::NoStatics;
use regia_phys_core::det_math::Mode;
use regia_phys_core::geom::TerrainHeight;
use regia_phys_core::geom::shape::Shape;
use regia_phys_core::geom::tris::{LayeredGroundParams, StaticTriSet};
use regia_phys_core::hash::StateHash;
use regia_phys_core::linalg::Vec3;
use regia_phys_core::query::floor::GroundRule;
use regia_phys_core::query::layered::LayeredGround;
use regia_phys_core::seam::{DefaultSeamHooks, EventKind, PairKind, SeamParams, StandIn};
use regia_phys_core::state::{restore, snapshot};
use regia_phys_core::types::ColliderShape;
use regia_phys_core::world::{BodyId, WorldDef};

fn eid(index: u32) -> EntityId {
    EntityId { index, generation: 1 }
}

fn world_def(mode: Mode) -> WorldDef {
    WorldDef {
        mode,
        gravity: Vec3::ZERO,
        enable_sleep: false,
        ..WorldDef::default()
    }
}

/// 3-part notched hover hull: wide low chassis, narrow centered turret, left fin.
/// Open notch at `(x=+1.3, y=+1.4, z=0)` sits well inside the bounding sphere.
fn notched_hull_shape(mass_kg: f32) -> HoverHullShape {
    let geom = HoverHullGeometry::from_boxes(&[
        ("chassis", [0.0, -0.15, 0.0], [2.0, 0.35, 2.0]),
        ("turret", [0.0, 1.2, 0.0], [0.4, 1.0, 0.5]),
        ("left_fin", [-1.8, 1.1, 0.0], [0.2, 0.9, 0.5]),
    ])
    .expect("notched hull geometry");
    HoverHullShape {
        geometry: geom,
        mass_kg,
        stand_in: StandIn::Kinematic,
    }
}

fn add_box_body(
    hs: &mut HoverSeam,
    id: u32,
    body_type: BodyType,
    pos: Vec3,
    vel: Vec3,
    half: [f32; 3],
    mass: f32,
) -> BodyId {
    let shape = ColliderShape::Box {
        centre: [0.0; 3],
        half,
    };
    let mut def = BodyDef::new(
        body_type,
        pos,
        ShapeDef::new(Shape::cuboid(half[0], half[1], half[2])),
    );
    def.linear_velocity = vel;
    def.enable_sleep = false;
    let body = hs.create_body(eid(id), &def, shape, None).expect("body");
    if body_type == BodyType::Dynamic && mass > 0.0 {
        let unit = Shape::cuboid(half[0], half[1], half[2]).mass_data(1.0);
        hs.seam_mut().world_mut().set_mass_data(
            body,
            regia_phys_core::MassData {
                mass,
                center: unit.center,
                inertia: unit.inertia.scale(mass / unit.mass),
            },
        );
    }
    body
}

#[test]
fn no_contact_hover_seam_matches_standalone_hover_fleet_bit_for_bit() {
    let floor = FloorFn(|x: f32, z: f32| 0.05 * x - 0.03 * z);
    let hull = FleetHull::new(HoverParams::DEFAULT_HULL, 2.0, 1.0);
    let shape = notched_hull_shape(2000.0);

    let mut plain = HoverFleet::new(vec![hull]);
    let mut coupled = HoverSeam::new(
        vec![(hull, shape)],
        world_def(Mode::Strict),
        SeamParams::default(),
    )
    .expect("hover seam");

    let start = HoverBody::at_rest([0.0, 0.0, 0.0], 0.25, &HoverParams::DEFAULT_HULL);
    let s_plain = plain.push(start, 0);
    let (s_coupled, _) = coupled.push_hull(start, 0).expect("push");
    assert_eq!(s_plain, s_coupled);

    let inputs = [FleetInput::new(0, [1.0, 0.2, -0.3])];
    for tick in 0..120 {
        plain.step_all(
            &inputs,
            &floor,
            &WorldPhysics::EARTH,
            &HoverLimits::DEFAULT,
            &ClimbTuning::AIR_TIME,
            tick_dt(),
        );
        let rep = coupled.step_all(
            &inputs,
            &floor,
            &NoStatics,
            &WorldPhysics::EARTH,
            &HoverLimits::DEFAULT,
            &ClimbTuning::AIR_TIME,
            tick_dt(),
        );
        assert_eq!(rep.contacts_applied, 0, "tick {tick}: unexpected contact");
        let a = plain.body(0);
        let b = coupled.fleet().body(0);
        assert_eq!(
            a.pos.map(f32::to_bits),
            b.pos.map(f32::to_bits),
            "tick {tick}: pos bits diverged"
        );
        assert_eq!(
            a.state.state_hash(),
            b.state.state_hash(),
            "tick {tick}: HoverState diverged"
        );
    }
}

#[test]
fn hover_hull_pushes_crates_and_stops_at_heavy_obstacle() {
    let hull = FleetHull::new(HoverParams::DEFAULT_HULL, 2.0, 2.0);
    let shape = notched_hull_shape(2000.0);
    let mut hs = HoverSeam::new(
        vec![(hull, shape)],
        world_def(Mode::Strict),
        SeamParams::default(),
    )
    .expect("hover seam");

    let start = HoverBody::at_rest([0.0, 0.0, 0.0], 0.0, &HoverParams::DEFAULT_HULL);
    let (slot, ctrl_eid) = hs.push_hull(start, 0).expect("push hull");
    assert!(matches!(
        hs.seam().controller_shape(ctrl_eid),
        Some(Shape::Compound(_))
    ));

    // Light crate ahead on the right track (Push) and heavy block ahead on the left track
    // (Obstacle) so the crate is not sandwiched between the hover hull and the heavy block.
    let crate_body = add_box_body(
        &mut hs,
        10,
        BodyType::Dynamic,
        Vec3::new(1.4, 1.0, 6.0),
        Vec3::ZERO,
        [0.4, 0.4, 0.4],
        60.0,
    );
    let heavy_body = add_box_body(
        &mut hs,
        20,
        BodyType::Dynamic,
        Vec3::new(-1.2, 1.0, 14.0),
        Vec3::ZERO,
        [1.0, 1.5, 1.0],
        25_000.0,
    );

    let floor = FlatFloor(0.0);
    let inputs = [FleetInput::new(slot, [1.0, 0.0, 0.0])];
    let mut push_events = 0usize;
    let mut obstacle_events = 0usize;
    for _ in 0..140 {
        hs.step_all(
            &inputs,
            &floor,
            &NoStatics,
            &WorldPhysics::EARTH,
            &HoverLimits::DEFAULT,
            &ClimbTuning::AIR_TIME,
            tick_dt(),
        );
        assert_eq!(hs.seam().pair_kind(ctrl_eid, eid(10)), Some(PairKind::Push));
        assert_eq!(hs.seam().pair_kind(ctrl_eid, eid(20)), Some(PairKind::Obstacle));
        for e in hs.events() {
            match e.kind {
                EventKind::Push => push_events += 1,
                EventKind::Obstacle => obstacle_events += 1,
                EventKind::ControllerPair => {}
            }
        }
    }
    assert!(push_events > 0, "hover hull should push the light crate");
    assert!(obstacle_events > 0, "hover hull should hit the heavy obstacle");
    assert!(
        hs.seam().world().position(crate_body).z > 7.5,
        "crate was not pushed forward"
    );
    assert!(
        hs.seam().world().linear_velocity(heavy_body).z > 0.1,
        "heavy obstacle should take opposite impulse from hover hull"
    );
}

#[test]
fn hover_hull_concave_notch_passes_both_push_and_obstacle_bodies() {
    let hull = FleetHull::new(HoverParams::DEFAULT_HULL, 2.0, 2.0);
    let shape = notched_hull_shape(2000.0);
    let mut hs = HoverSeam::new(
        vec![(hull, shape)],
        world_def(Mode::Strict),
        SeamParams::default(),
    )
    .expect("hover seam");

    let start = HoverBody::at_rest([0.0, 0.0, -5.0], 0.0, &HoverParams::DEFAULT_HULL);
    let (slot, _) = hs.push_hull(start, 0).expect("push hull");

    // Hanging heavy obstacle at notch height (hull rides at y = 1.0, so notch y = 1.0 + 1.4 = 2.4).
    let notch_obstacle = add_box_body(
        &mut hs,
        10,
        BodyType::Dynamic,
        Vec3::new(1.3, 2.4, 0.0),
        Vec3::ZERO,
        [0.2, 0.2, 0.2],
        20_000.0,
    );
    // Light Push crate also hanging in the open right notch further ahead.
    let notch_crate = add_box_body(
        &mut hs,
        11,
        BodyType::Dynamic,
        Vec3::new(1.3, 2.4, 3.0),
        Vec3::ZERO,
        [0.2, 0.2, 0.2],
        50.0,
    );

    let floor = FlatFloor(0.0);
    let inputs = [FleetInput::new(slot, [1.0, 0.0, 0.0])];
    let mut total_events = 0usize;
    for _ in 0..80 {
        hs.step_all(
            &inputs,
            &floor,
            &NoStatics,
            &WorldPhysics::EARTH,
            &HoverLimits::DEFAULT,
            &ClimbTuning::AIR_TIME,
            tick_dt(),
        );
        total_events += hs.events().len();
    }
    assert!(
        hs.fleet().body(slot).pos[2] > 6.0,
        "hover hull should drive cleanly past z = 6.0, ended at {}",
        hs.fleet().body(slot).pos[2]
    );
    assert_eq!(
        total_events, 0,
        "real multi-part hover hull must not hit bodies hanging in the open concave notch"
    );
    assert_eq!(hs.seam().world().linear_velocity(notch_obstacle), Vec3::ZERO);
    assert_eq!(hs.seam().world().linear_velocity(notch_crate), Vec3::ZERO);
}

#[test]
fn two_hover_hulls_collide_as_controller_pair_and_restore_deterministically() {
    let make = |mode: Mode| {
        let hull = FleetHull::new(HoverParams::DEFAULT_HULL, 2.0, 2.0);
        let shape = notched_hull_shape(2000.0);
        let mut hs =
            HoverSeam::new(vec![(hull, shape)], world_def(mode), SeamParams::default()).expect("hover seam");
        let a = HoverBody::at_rest([0.0, 0.0, -6.0], 0.0, &HoverParams::DEFAULT_HULL);
        let b = HoverBody::at_rest([0.0, 0.0, 6.0], core::f32::consts::PI, &HoverParams::DEFAULT_HULL);
        hs.push_hull(a, 0).expect("a");
        hs.push_hull(b, 0).expect("b");
        let _crate_body = add_box_body(
            &mut hs,
            50,
            BodyType::Dynamic,
            Vec3::new(0.0, 1.0, -1.0),
            Vec3::ZERO,
            [0.35, 0.35, 0.35],
            50.0,
        );
        hs
    };

    let mut strict = make(Mode::Strict);
    let mut fast = make(Mode::Fast);
    let floor = FlatFloor(0.0);
    let inputs = [
        FleetInput::new(0, [1.0, 0.0, 0.0]),
        FleetInput::new(1, [1.0, 0.0, 0.0]),
    ];

    let mut pair_events = 0usize;
    for _ in 0..60 {
        strict.step_all(
            &inputs,
            &floor,
            &NoStatics,
            &WorldPhysics::EARTH,
            &HoverLimits::DEFAULT,
            &ClimbTuning::AIR_TIME,
            tick_dt(),
        );
        fast.step_all(
            &inputs,
            &floor,
            &NoStatics,
            &WorldPhysics::EARTH,
            &HoverLimits::DEFAULT,
            &ClimbTuning::AIR_TIME,
            tick_dt(),
        );
        assert_eq!(strict.state_hash(), fast.state_hash());
        pair_events += strict
            .events()
            .iter()
            .filter(|e| e.kind == EventKind::ControllerPair)
            .count();
    }

    let bytes = snapshot(&strict, 60).expect("snapshot");
    let (tick, mut restored): (u64, HoverSeam) = restore(&bytes).expect("restore");
    assert_eq!(tick, 60);
    assert_eq!(restored.state_hash(), strict.state_hash());

    for _ in 0..60 {
        strict.step_all(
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
        assert_eq!(strict.state_hash(), restored.state_hash());
        assert_eq!(strict.events(), restored.events());
        pair_events += strict
            .events()
            .iter()
            .filter(|e| e.kind == EventKind::ControllerPair)
            .count();
    }
    assert!(
        pair_events > 0,
        "head-on hover hulls must emit ControllerPair events"
    );
}

struct FlatTerrain(f32);

impl TerrainHeight for FlatTerrain {
    fn height(&self, _x: f32, _z: f32) -> Option<f32> {
        Some(self.0)
    }
    fn base_height(&self, _x: f32, _z: f32) -> Option<f32> {
        Some(self.0)
    }
    fn gradient(&self, _x: f32, _z: f32) -> Option<[f32; 2]> {
        Some([0.0, 0.0])
    }
}

#[test]
fn hover_seam_rides_layered_ground_bridge_via_floor_query() {
    let terrain = FlatTerrain(0.0);
    // An elevated bridge deck at y = 5.0 covering x in [-10, 10], z in [-10, 30] (+Y winding).
    let deck_tris = [
        [[-10.0, 5.0, -10.0], [-10.0, 5.0, 30.0], [10.0, 5.0, 30.0]],
        [[-10.0, 5.0, -10.0], [10.0, 5.0, 30.0], [10.0, 5.0, -10.0]],
    ];
    let set = StaticTriSet::new(&deck_tris, &[]).expect("deck");
    let layered = LayeredGround::new(&terrain, Some(&set), LayeredGroundParams::default());

    let hull = FleetHull::new(HoverParams::DEFAULT_HULL, 2.0, 1.0);
    let shape = notched_hull_shape(1800.0);
    let mut hs = HoverSeam::new(
        vec![(hull, shape)],
        world_def(Mode::Strict),
        SeamParams::default(),
    )
    .expect("hover seam");

    // Hull 0 starts on the elevated deck (y = 6.0); hull 1 starts underneath on terrain (y = 1.0).
    let on_deck = HoverBody::at_rest([0.0, 5.0, 0.0], 0.0, &HoverParams::DEFAULT_HULL);
    let under_deck = HoverBody::at_rest([0.0, 0.0, 0.0], 0.0, &HoverParams::DEFAULT_HULL);
    hs.push_hull(on_deck, 0).expect("on_deck");
    hs.push_hull(under_deck, 0).expect("under_deck");

    let inputs = [
        FleetInput::new(0, [1.0, 0.0, 0.0]),
        FleetInput::new(1, [1.0, 0.0, 0.0]),
    ];
    for _ in 0..60 {
        hs.step_all_on_floor_query(
            &inputs,
            &layered,
            GroundRule::Layered,
            &NoStatics,
            &mut DefaultSeamHooks,
            &WorldPhysics::EARTH,
            &HoverLimits::DEFAULT,
            &ClimbTuning::AIR_TIME,
            tick_dt(),
        );
    }
    let y_top = hs.fleet().body(0).pos[1];
    let y_bot = hs.fleet().body(1).pos[1];
    assert!(
        (y_top - 6.0).abs() < 0.3,
        "bridge hull should stay near deck ride height ~6.0 m, got {y_top}"
    );
    assert!(
        (y_bot - 1.0).abs() < 0.3,
        "under-bridge hull should stay near terrain ride height ~1.0 m, got {y_bot}"
    );
    assert_eq!(
        hs.events().len(),
        0,
        "stacked hulls on separate bridge/terrain levels must not collide vertically"
    );
}
