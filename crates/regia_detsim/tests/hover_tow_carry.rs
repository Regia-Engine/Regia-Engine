// SPDX-License-Identifier: MPL-2.0
//! Host tests for [`HoverTowCarry`] (ADR-15625): mass gate, pose follow, detach, death,
//! world collision of the towed hull, and a seam hash that does not move when the book is empty.

use regia_detsim::hover::host::{
    FlatFloor, FleetHull, FleetInput, HoverBody, HoverHullGeometry, HoverHullShape, HoverSeam, HoverTowCarry,
    TowCarryError, TowEventKind,
};
use regia_detsim::hover::{ClimbTuning, HoverLimits, HoverParams, WorldPhysics};
use regia_detsim::tick::tick_dt;
use regia_phys_core::arena::EntityId;
use regia_phys_core::body::{BodyDef, BodyType, ShapeDef};
use regia_phys_core::collide::step::NoStatics;
use regia_phys_core::det_math::Mode;
use regia_phys_core::geom::shape::Shape;
use regia_phys_core::hash::StateHash;
use regia_phys_core::hover::{BreakReason, GrappleParams};
use regia_phys_core::linalg::Vec3;
use regia_phys_core::seam::{EventKind, SeamParams, StandIn};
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

fn hull_shape(mass_kg: f32) -> HoverHullShape {
    let geometry =
        HoverHullGeometry::from_boxes(&[("body", [0.0, 0.0, 0.0], [1.5, 0.4, 2.0])]).expect("box hull");
    HoverHullShape {
        geometry,
        mass_kg,
        stand_in: StandIn::Kinematic,
    }
}

/// One hull type per hull so `mass_kg` can differ. `positions` are `[x, floor_y, z]`.
fn seam(mode: Mode, masses: &[f32], positions: &[[f32; 3]]) -> HoverSeam {
    let types: Vec<_> = masses
        .iter()
        .map(|&mass| {
            (
                FleetHull::new(HoverParams::DEFAULT_HULL, 2.0, 1.5),
                hull_shape(mass),
            )
        })
        .collect();
    let mut hs = HoverSeam::new(types, world_def(mode), SeamParams::default()).expect("hover seam");
    for (index, pos) in positions.iter().enumerate() {
        let body = HoverBody::at_rest(*pos, 0.0, &HoverParams::DEFAULT_HULL);
        hs.push_hull(body, index as u32).expect("push hull");
    }
    hs
}

fn add_box_body(hs: &mut HoverSeam, id: u32, pos: Vec3, half: [f32; 3], mass: f32) -> BodyId {
    let shape = ColliderShape::Box {
        centre: [0.0; 3],
        half,
    };
    let mut def = BodyDef::new(
        BodyType::Dynamic,
        pos,
        ShapeDef::new(Shape::cuboid(half[0], half[1], half[2])),
    );
    def.enable_sleep = false;
    let body = hs.create_body(eid(id), &def, shape, None).expect("body");
    let unit = Shape::cuboid(half[0], half[1], half[2]).mass_data(1.0);
    hs.seam_mut().world_mut().set_mass_data(
        body,
        regia_phys_core::MassData {
            mass,
            center: unit.center,
            inertia: unit.inertia.scale(mass / unit.mass),
        },
    );
    body
}

fn step(hs: &mut HoverSeam, book: &mut HoverTowCarry, inputs: &[FleetInput], floor: &FlatFloor) {
    hs.step_all(
        inputs,
        floor,
        &NoStatics,
        &WorldPhysics::EARTH,
        &HoverLimits::DEFAULT,
        &ClimbTuning::AIR_TIME,
        tick_dt(),
    );
    book.apply(hs, floor).expect("apply");
}

#[test]
fn empty_apply_leaves_the_seam_hash_and_pose_bits() {
    let floor = FlatFloor(0.0);
    let mut plain = seam(Mode::Strict, &[1800.0], &[[0.0, 0.0, 0.0]]);
    let mut with_book = seam(Mode::Strict, &[1800.0], &[[0.0, 0.0, 0.0]]);
    let inputs = [FleetInput::new(0, [1.0, 0.0, 0.15])];
    let mut book = HoverTowCarry::new();
    for _ in 0..30 {
        plain.step_all(
            &inputs,
            &floor,
            &NoStatics,
            &WorldPhysics::EARTH,
            &HoverLimits::DEFAULT,
            &ClimbTuning::AIR_TIME,
            tick_dt(),
        );
        with_book.step_all(
            &inputs,
            &floor,
            &NoStatics,
            &WorldPhysics::EARTH,
            &HoverLimits::DEFAULT,
            &ClimbTuning::AIR_TIME,
            tick_dt(),
        );
        let before = with_book.state_hash();
        book.apply(&mut with_book, &floor).expect("apply");
        assert_eq!(
            with_book.state_hash(),
            before,
            "an empty book must not write hulls"
        );
    }
    assert!(book.links().is_empty());
    assert_eq!(plain.state_hash(), with_book.state_hash());
    assert_eq!(
        plain.fleet().body(0).pos.map(f32::to_bits),
        with_book.fleet().body(0).pos.map(f32::to_bits)
    );
}

#[test]
fn equal_mass_attaches_and_a_heavier_target_is_refused() {
    let hs = seam(
        Mode::Strict,
        &[500.0, 500.0],
        &[[0.0, 0.0, 0.0], [0.0, 0.0, -6.0]],
    );
    let mut book = HoverTowCarry::new();
    let params = GrappleParams::rigid(Vec3::new(0.0, 0.0, -4.0), 500.0);
    book.attach_tow(&hs, params, 0, 1).expect("equal mass");
    assert_eq!(book.links().len(), 1);
    assert_eq!(book.events()[0].kind, TowEventKind::Attach);
    assert_eq!(
        book.links()[0].params.rotation,
        regia_phys_core::hover::GrappleRotation::FullAttitude
    );

    let heavy = seam(
        Mode::Strict,
        &[500.0, 800.0],
        &[[0.0, 0.0, 0.0], [0.0, 0.0, -6.0]],
    );
    let mut gated = HoverTowCarry::new();
    let err = gated
        .attach_tow(
            &heavy,
            GrappleParams::rigid(Vec3::new(0.0, 0.0, -4.0), 500.0),
            0,
            1,
        )
        .expect_err("mass gate");
    assert!(matches!(err, TowCarryError::MassGate { .. }));
    assert_eq!(err.code(), "tow_mass_gate");
    assert!(gated.links().is_empty());
    let event = gated.events().first().expect("break event");
    assert_eq!(event.kind, TowEventKind::Break);
    assert_eq!(event.reason, Some(BreakReason::MassGate));
}

#[test]
fn same_hull_and_a_second_link_are_refused() {
    let hs = seam(
        Mode::Strict,
        &[1000.0, 400.0],
        &[[0.0, 0.0, 0.0], [0.0, 0.0, -6.0]],
    );
    let mut book = HoverTowCarry::new();
    let params = GrappleParams::rigid(Vec3::new(0.0, 0.0, -4.0), 5_000.0);
    let err = book.attach_tow(&hs, params, 0, 0).expect_err("same");
    assert!(matches!(err, TowCarryError::SameHull));
    book.attach_tow(&hs, params, 0, 1).expect("first");
    let err = book.attach_tow(&hs, params, 0, 1).expect_err("again");
    assert!(matches!(err, TowCarryError::AlreadyLinked));
    assert_eq!(book.links().len(), 1);
}

#[test]
fn carry_follows_then_keeps_its_pose_after_detach_and_carrier_death() {
    let floor = FlatFloor(0.0);
    let mut hs = seam(Mode::Strict, &[1600.0], &[[1.0, 0.0, 2.0]]);
    let mut book = HoverTowCarry::new();
    let id = book
        .attach_carry(&hs, 0, Vec3::new(0.0, 0.0, -4.0), 0.0)
        .expect("carry");
    let body = hs.fleet().body(0);
    let cargo = book.cargo()[0];
    assert!(cargo.attached);
    assert_eq!(cargo.pos.x.to_bits(), body.pos[0].to_bits());
    assert_eq!(cargo.pos.y.to_bits(), body.pos[1].to_bits());
    assert_eq!(cargo.pos.z.to_bits(), (body.pos[2] - 4.0).to_bits());
    assert_eq!(cargo.velocity.x.to_bits(), 0.0f32.to_bits());

    let inputs = [FleetInput::new(0, [1.0, 0.0, 0.4])];
    for _ in 0..20 {
        step(&mut hs, &mut book, &inputs, &floor);
    }
    let followed = book.cargo()[0];
    book.detach_carry(id).expect("detach");
    assert!(!book.cargo()[0].attached);
    for _ in 0..15 {
        step(&mut hs, &mut book, &inputs, &floor);
    }
    let frozen = book.cargo()[0];
    assert_eq!(frozen.pos.x.to_bits(), followed.pos.x.to_bits());
    assert_eq!(frozen.pos.y.to_bits(), followed.pos.y.to_bits());
    assert_eq!(frozen.pos.z.to_bits(), followed.pos.z.to_bits());
    assert_eq!(frozen.yaw.to_bits(), followed.yaw.to_bits());
    assert_eq!(frozen.velocity.x.to_bits(), followed.velocity.x.to_bits());

    let mut hs = seam(Mode::Strict, &[1600.0], &[[0.0, 0.0, 0.0]]);
    let mut book = HoverTowCarry::new();
    book.attach_carry(&hs, 0, Vec3::new(0.0, 0.5, -2.0), 0.1)
        .expect("carry");
    step(&mut hs, &mut book, &inputs, &floor);
    let pose = hs.fleet().body(0).pos;
    let cargo_pos = book.cargo()[0].pos;
    book.kill_hull(0).expect("kill");
    assert_eq!(hs.fleet().body(0).pos.map(f32::to_bits), pose.map(f32::to_bits));
    assert!(!book.cargo()[0].attached);
    assert_eq!(book.cargo()[0].pos.x.to_bits(), cargo_pos.x.to_bits());
    assert_eq!(book.cargo()[0].pos.z.to_bits(), cargo_pos.z.to_bits());
    assert!(book.events().iter().any(|event| {
        event.kind == TowEventKind::Break && event.reason == Some(BreakReason::CarrierDead)
    }));
    let err = book.kill_hull(0).expect_err("second kill");
    assert!(matches!(err, TowCarryError::DeadHull(0)));
    let err = book.kill_hull(1025).expect_err("slot");
    assert!(matches!(err, TowCarryError::UnknownSlot(1025)));
}

#[test]
fn towed_hull_still_collides_while_the_grapple_holds() {
    let floor = FlatFloor(0.0);
    let mut hs = seam(
        Mode::Strict,
        &[1800.0, 900.0],
        &[[0.0, 0.0, 40.0], [0.0, 0.0, 0.0]],
    );
    let mut params = GrappleParams::rigid(Vec3::new(0.0, 0.0, -8.0), 5_000.0);
    params.correction = 0.01;
    params.tug_drives = false;
    let mut book = HoverTowCarry::new();
    book.attach_tow(&hs, params, 0, 1).expect("tow");
    let towed = hs.entity_of(1).expect("towed entity");
    add_box_body(&mut hs, 40, Vec3::new(0.0, 1.0, 7.0), [3.0, 1.5, 1.0], 25_000.0);
    let inputs = [
        FleetInput::new(0, [0.0, 0.0, 0.0]),
        FleetInput::new(1, [1.0, 0.0, 0.0]),
    ];
    let mut hits = 0usize;
    for _ in 0..140 {
        step(&mut hs, &mut book, &inputs, &floor);
        assert_eq!(
            book.links().len(),
            1,
            "the grapple must stay up through the contact"
        );
        for event in hs.events() {
            let involves = event.a == towed || event.b == towed;
            if involves && matches!(event.kind, EventKind::Obstacle | EventKind::Push) {
                hits += 1;
            }
        }
    }
    assert!(
        hs.seam().controller_shape(towed).is_some(),
        "towed hull keeps its collider"
    );
    assert!(
        hits > 0,
        "towed hull must contact the world while attached, hits={hits}"
    );
}

#[test]
fn detach_diverges_from_a_twin_that_stays_attached() {
    let floor = FlatFloor(0.0);
    let build = || {
        let hs = seam(
            Mode::Strict,
            &[1800.0, 900.0],
            &[[0.0, 0.0, 0.0], [0.0, 0.0, -10.0]],
        );
        let mut book = HoverTowCarry::new();
        book.attach_tow(
            &hs,
            GrappleParams::rigid(Vec3::new(0.0, 0.0, -6.0), 5_000.0),
            0,
            1,
        )
        .expect("tow");
        (hs, book)
    };
    let inputs = [
        FleetInput::new(0, [1.0, 0.0, 0.25]),
        FleetInput::new(1, [0.0, 0.0, 0.0]),
    ];
    let (mut held_hs, mut held_book) = build();
    let (mut free_hs, mut free_book) = build();
    for _ in 0..40 {
        step(&mut held_hs, &mut held_book, &inputs, &floor);
        step(&mut free_hs, &mut free_book, &inputs, &floor);
    }
    free_book.detach_tow(0, 1).expect("detach");
    for _ in 0..40 {
        step(&mut held_hs, &mut held_book, &inputs, &floor);
        step(&mut free_hs, &mut free_book, &inputs, &floor);
    }
    let held = held_hs.fleet().body(1).pos;
    let free = free_hs.fleet().body(1).pos;
    let gap_x = held[0] - free[0];
    let gap_z = held[2] - free[2];
    let gap2 = gap_x * gap_x + gap_z * gap_z;
    assert!(
        gap2 > 0.25 * 0.25,
        "detached hull should leave the towed path, gap^2={gap2}"
    );
    assert!(held_book.links().len() == 1);
    assert!(free_book.links().is_empty());
}

#[test]
fn snapshot_restore_continues_bit_exactly_and_strict_matches_fast() {
    let floor = FlatFloor(0.0);
    let run = |mode: Mode| {
        let mut hs = seam(mode, &[1800.0, 900.0], &[[0.0, 0.0, 0.0], [0.0, 0.0, -12.0]]);
        let mut book = HoverTowCarry::new();
        book.attach_tow(
            &hs,
            GrappleParams::rigid(Vec3::new(0.0, 0.0, -8.0), 5_000.0),
            0,
            1,
        )
        .expect("tow");
        book.attach_carry(&hs, 0, Vec3::new(0.0, 0.2, -1.5), 0.05)
            .expect("carry");
        let inputs = [
            FleetInput::new(0, [1.0, 0.0, 0.2]),
            FleetInput::new(1, [0.0, 0.0, 0.0]),
        ];
        for _ in 0..12 {
            step(&mut hs, &mut book, &inputs, &floor);
        }
        (hs.state_hash(), book.state_hash())
    };
    let strict = run(Mode::Strict);
    let fast = run(Mode::Fast);
    assert_eq!(strict, fast, "Strict and Fast tow books diverged");

    let mut live_hs = seam(
        Mode::Strict,
        &[1800.0, 900.0],
        &[[0.0, 0.0, 0.0], [0.0, 0.0, -12.0]],
    );
    let mut live_book = HoverTowCarry::new();
    live_book
        .attach_tow(
            &live_hs,
            GrappleParams::rigid(Vec3::new(0.0, 0.0, -8.0), 5_000.0),
            0,
            1,
        )
        .expect("tow");
    let inputs = [
        FleetInput::new(0, [1.0, 0.0, -0.15]),
        FleetInput::new(1, [0.0, 0.0, 0.0]),
    ];
    for _ in 0..8 {
        step(&mut live_hs, &mut live_book, &inputs, &floor);
    }
    let seam_bytes = snapshot(&live_hs, 8).expect("seam snapshot");
    let tow_bytes = snapshot(&live_book, 8).expect("tow snapshot");
    live_book.clear_events();
    let (tick, mut restored_hs): (u64, HoverSeam) = restore(&seam_bytes).expect("seam restore");
    let (tow_tick, mut restored_book): (u64, HoverTowCarry) = restore(&tow_bytes).expect("tow restore");
    assert_eq!(tick, 8);
    assert_eq!(tow_tick, 8);
    assert!(restored_book.events().is_empty());
    assert_eq!(live_hs.state_hash(), restored_hs.state_hash());
    assert_eq!(live_book.state_hash(), restored_book.state_hash());
    for _ in 0..6 {
        step(&mut live_hs, &mut live_book, &inputs, &floor);
        step(&mut restored_hs, &mut restored_book, &inputs, &floor);
        assert_eq!(live_hs.state_hash(), restored_hs.state_hash());
        assert_eq!(live_book.state_hash(), restored_book.state_hash());
        assert_eq!(live_book.events(), restored_book.events());
    }
}
