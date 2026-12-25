// SPDX-License-Identifier: MPL-2.0
//! A fixed-step sim reads dials only after `apply_pending`. Two runs with the same queues match
//! by bits. No ECS.

use regia_macros::Tunable;
use regia_tune::{DialKind, DialSpec, Tunable as TuneApply, TuneError, TuneSet, TuneSource, TuneValue};

struct Move {
    accel: f32,
}

impl TuneApply for Move {
    fn dials() -> Vec<DialSpec> {
        vec![DialSpec::new("sim.accel", "CTRL", DialKind::F32).range(0.0, 10.0)]
    }

    fn seed(&self, set: &mut TuneSet) -> Result<(), TuneError> {
        let spec = DialSpec::new("sim.accel", "CTRL", DialKind::F32).range(0.0, 10.0);
        set.register_f32(spec, self.accel)?;
        Ok(())
    }

    fn apply(&mut self, set: &TuneSet) {
        if let Some(TuneValue::F32(value)) = set.get("sim.accel") {
            self.accel = value;
        }
    }
}

fn zero_clock() -> u64 {
    0
}

fn run(change: bool) -> Vec<u32> {
    let mut params = Move { accel: 1.0 };
    let mut set = TuneSet::new();
    set.set_clock(zero_clock);
    match params.seed(&mut set) {
        Ok(()) => {}
        Err(err) => panic!("{err}"),
    }
    let mut speed = 0.0f32;
    let dt = 0.5f32;
    let mut speeds = Vec::new();
    for tick in 0..4u64 {
        set.apply_pending(tick);
        params.apply(&set);
        speed += params.accel * dt;
        speeds.push(speed.to_bits());
        if change && tick == 1 {
            match set.set("sim.accel", TuneValue::F32(3.0), TuneSource::Panel) {
                Ok(()) => {}
                Err(err) => panic!("{err}"),
            }
        }
    }
    speeds
}

#[test]
fn a_mid_tick_edit_lands_on_the_next_tick_and_replays() {
    let changed = run(true);
    let again = run(true);
    let baseline = run(false);
    assert_eq!(changed, again);
    assert_eq!(
        changed,
        vec![
            0.5f32.to_bits(),
            1.0f32.to_bits(),
            2.5f32.to_bits(),
            4.0f32.to_bits()
        ]
    );
    assert_eq!(baseline.last().copied(), Some(2.0f32.to_bits()));
}

#[derive(Clone, Copy, Tunable)]
#[tune(group = "HOVER", prefix = "vehicle.hover")]
struct HoverFeel {
    #[tune(label = "Accel", min = 0.0, max = 40.0, step = 0.5, unit = "m/s2")]
    accel: f32,
}

#[derive(Clone, Copy, Tunable)]
#[tune(group = "PILOT", prefix = "pilot")]
struct PilotFeel {
    #[tune(label = "Turn", min = 0.0, max = 8.0)]
    turn: f32,
}

impl Default for HoverFeel {
    fn default() -> Self {
        Self { accel: 6.0 }
    }
}

impl Default for PilotFeel {
    fn default() -> Self {
        Self { turn: 1.25 }
    }
}

fn integrate(hover: HoverFeel, pilot: PilotFeel) -> Vec<u32> {
    let mut speed = 0.0f32;
    let mut out = Vec::new();
    for _ in 0..4 {
        speed += hover.accel * pilot.turn;
        out.push(speed.to_bits());
    }
    out
}

#[test]
fn code_defaults_match_a_run_that_never_loads_a_dial_file() {
    let plain = integrate(HoverFeel::default(), PilotFeel::default());
    let mut hover = HoverFeel::default();
    let mut pilot = PilotFeel::default();
    let mut set = TuneSet::with_live_edit(true);
    set.set_clock(zero_clock);
    match hover.seed(&mut set) {
        Ok(()) => {}
        Err(err) => panic!("{err}"),
    }
    match pilot.seed(&mut set) {
        Ok(()) => {}
        Err(err) => panic!("{err}"),
    }
    match set.get("vehicle.hover.accel") {
        Some(TuneValue::F32(value)) => assert_eq!(value.to_bits(), HoverFeel::default().accel.to_bits()),
        other => panic!("hover {other:?}"),
    }
    match set.get("pilot.turn") {
        Some(TuneValue::F32(value)) => assert_eq!(value.to_bits(), PilotFeel::default().turn.to_bits()),
        other => panic!("pilot {other:?}"),
    }
    assert!(!set.is_tuned());
    assert_eq!(set.tune_fingerprint(), 0);
    let mut speed = 0.0f32;
    let mut tuned = Vec::new();
    for tick in 0..4u64 {
        set.apply_pending(tick);
        hover.apply(&set);
        pilot.apply(&set);
        speed += hover.accel * pilot.turn;
        tuned.push(speed.to_bits());
    }
    assert_eq!(tuned, plain);
    assert_eq!(hover.accel.to_bits(), HoverFeel::default().accel.to_bits());
    assert_eq!(pilot.turn.to_bits(), PilotFeel::default().turn.to_bits());
}
