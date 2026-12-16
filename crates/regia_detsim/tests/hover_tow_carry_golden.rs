// SPDX-License-Identifier: MPL-2.0
//! 300-tick tow and carry goldens for [`HoverTowCarry`] (ADR-15625).
//!
//! Each tick mixes the seam hash, the tow-book hash, and that tick's tow events, then clears
//! the event log. The book is not mixed into `HoverSeam::hash_into`. The locked words match
//! the `PLATFORM LEGS` print on x86_64 and on aarch64 under `qemu-aarch64`.

use regia_detsim::hover::host::{
    FlatFloor, FleetHull, FleetInput, HoverBody, HoverHullGeometry, HoverHullShape, HoverSeam, HoverTowCarry,
};
use regia_detsim::hover::{ClimbTuning, HoverLimits, HoverParams, WorldPhysics};
use regia_detsim::tick::tick_dt;
use regia_phys_core::collide::step::NoStatics;
use regia_phys_core::det_math::Mode;
use regia_phys_core::hash::{Mix, STATE_HASH_TAG, StateHash};
use regia_phys_core::hover::GrappleParams;
use regia_phys_core::linalg::Vec3;
use regia_phys_core::seam::{SeamParams, StandIn};
use regia_phys_core::state::{restore, snapshot};
use regia_phys_core::world::WorldDef;

const TICKS: u32 = 300;
/// `PLATFORM LEGS: hover_tow_golden` on x86_64 and aarch64 (`qemu-aarch64`).
const LOCKED_HOVER_TOW_300: u64 = 0xc115_f15b_a0e1_317a;
/// `PLATFORM LEGS: hover_carry_golden` on x86_64 and aarch64 (`qemu-aarch64`).
const LOCKED_HOVER_CARRY_300: u64 = 0x2992_2c3a_3821_5f29;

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
        HoverHullGeometry::from_boxes(&[("body", [0.0, 0.0, 0.0], [1.6, 0.4, 2.1])]).expect("box hull");
    HoverHullShape {
        geometry,
        mass_kg,
        stand_in: StandIn::Kinematic,
    }
}

fn push_hulls(mode: Mode, masses: &[f32], positions: &[[f32; 3]]) -> HoverSeam {
    let types: Vec<_> = masses
        .iter()
        .map(|&mass| {
            (
                FleetHull::new(HoverParams::DEFAULT_HULL, 2.1, 1.6),
                hull_shape(mass),
            )
        })
        .collect();
    let mut hs = HoverSeam::new(types, world_def(mode), SeamParams::default()).expect("hover seam");
    for (index, pos) in positions.iter().enumerate() {
        hs.push_hull(
            HoverBody::at_rest(*pos, 0.0, &HoverParams::DEFAULT_HULL),
            index as u32,
        )
        .expect("push");
    }
    hs
}

fn steer(tick: u32) -> f32 {
    if tick < 100 {
        0.35
    } else if tick < 200 {
        -0.55
    } else {
        0.2
    }
}

fn mix_tick(mix: &mut Mix, hs: &HoverSeam, book: &HoverTowCarry) {
    mix.u64(hs.state_hash());
    mix.u64(book.state_hash());
    for event in book.events() {
        event.hash_into(mix);
    }
}

fn step_pair(hs: &mut HoverSeam, book: &mut HoverTowCarry, inputs: &[FleetInput], floor: &FlatFloor) {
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

fn run_tow(mode: Mode, perturb_offset: bool) -> u64 {
    let floor = FlatFloor(0.0);
    let mut hs = push_hulls(mode, &[1800.0, 900.0], &[[0.0, 0.0, 0.0], [0.0, 0.0, -12.0]]);
    let z = if perturb_offset {
        f32::from_bits((-8.0f32).to_bits().wrapping_add(1))
    } else {
        -8.0
    };
    let mut book = HoverTowCarry::new();
    book.attach_tow(&hs, GrappleParams::rigid(Vec3::new(0.0, 0.0, z), 5_000.0), 0, 1)
        .expect("tow");
    let mut mix = Mix::new(STATE_HASH_TAG);
    for tick in 0..TICKS {
        let inputs = [
            FleetInput::new(0, [1.0, 0.0, steer(tick)]),
            FleetInput::new(1, [0.0, 0.0, 0.0]),
        ];
        step_pair(&mut hs, &mut book, &inputs, &floor);
        mix_tick(&mut mix, &hs, &book);
        book.clear_events();
    }
    mix.finish()
}

fn run_carry(mode: Mode) -> u64 {
    let floor = FlatFloor(0.0);
    let mut hs = push_hulls(mode, &[1600.0], &[[0.0, 0.0, 0.0]]);
    let mut book = HoverTowCarry::new();
    let id = book
        .attach_carry(&hs, 0, Vec3::new(0.0, 0.25, -3.0), 0.2)
        .expect("carry");
    let mut mix = Mix::new(STATE_HASH_TAG);
    for tick in 0..TICKS {
        let inputs = [FleetInput::new(0, [1.0, 0.0, steer(tick)])];
        step_pair(&mut hs, &mut book, &inputs, &floor);
        if tick == 150 {
            book.detach_carry(id).expect("detach");
        }
        mix_tick(&mut mix, &hs, &book);
        book.clear_events();
    }
    assert!(!book.cargo()[0].attached, "cargo stays released after tick 150");
    mix.finish()
}

#[test]
fn hover_tow_golden() {
    let strict = run_tow(Mode::Strict, false);
    let again = run_tow(Mode::Strict, false);
    let fast = run_tow(Mode::Fast, false);
    let perturbed = run_tow(Mode::Strict, true);
    println!("PLATFORM LEGS: hover_tow_golden 0x{strict:016x}");
    assert_eq!(strict, again, "two tow runs diverged");
    assert_eq!(strict, fast, "Strict and Fast tow goldens diverged");
    assert_ne!(strict, perturbed, "a 1-ULP offset must change the tow digest");

    let floor = FlatFloor(0.0);
    let mut live_hs = push_hulls(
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
    for tick in 0..150u32 {
        let inputs = [
            FleetInput::new(0, [1.0, 0.0, steer(tick)]),
            FleetInput::new(1, [0.0, 0.0, 0.0]),
        ];
        step_pair(&mut live_hs, &mut live_book, &inputs, &floor);
        live_book.clear_events();
    }
    let seam_bytes = snapshot(&live_hs, 150).expect("seam snapshot");
    let tow_bytes = snapshot(&live_book, 150).expect("tow snapshot");
    live_book.clear_events();
    let (tick, mut restored_hs): (u64, HoverSeam) = restore(&seam_bytes).expect("seam restore");
    let (_, mut restored_book): (u64, HoverTowCarry) = restore(&tow_bytes).expect("tow restore");
    assert_eq!(tick, 150);
    assert_eq!(live_hs.state_hash(), restored_hs.state_hash());
    assert_eq!(live_book.state_hash(), restored_book.state_hash());
    for tick in 150..TICKS {
        let inputs = [
            FleetInput::new(0, [1.0, 0.0, steer(tick)]),
            FleetInput::new(1, [0.0, 0.0, 0.0]),
        ];
        step_pair(&mut live_hs, &mut live_book, &inputs, &floor);
        step_pair(&mut restored_hs, &mut restored_book, &inputs, &floor);
        assert_eq!(live_hs.state_hash(), restored_hs.state_hash());
        assert_eq!(live_book.state_hash(), restored_book.state_hash());
    }

    assert_eq!(
        strict, LOCKED_HOVER_TOW_300,
        "hover_tow_golden: got 0x{strict:016x}, expected 0x{LOCKED_HOVER_TOW_300:016x}"
    );
}

#[test]
fn hover_carry_golden() {
    let strict = run_carry(Mode::Strict);
    let again = run_carry(Mode::Strict);
    let fast = run_carry(Mode::Fast);
    println!("PLATFORM LEGS: hover_carry_golden 0x{strict:016x}");
    assert_eq!(strict, again, "two carry runs diverged");
    assert_eq!(strict, fast, "Strict and Fast carry goldens diverged");
    assert_eq!(
        strict, LOCKED_HOVER_CARRY_300,
        "hover_carry_golden: got 0x{strict:016x}, expected 0x{LOCKED_HOVER_CARRY_300:016x}"
    );
}
