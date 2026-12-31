// SPDX-License-Identifier: MPL-2.0
//! Dials for the tracked-vehicle engine, gearbox and belt (ADR-16406).
//!
//! The kinematic track in `regia_detsim` has its own pack. These are the solver settings.
//! An ECS-free caller copies them with [`regia_tune::Tunable::apply`] before the next step.
//! The curve, the gear-ratio lists, the mode and the wheel index lists are not dials.

use regia_tune::{DialKind, DialSpec, Tunable, TuneError, TuneSet, TuneValue};

use super::{VehicleEngineSettings, VehicleTrackSettings, VehicleTransmissionSettings};

fn f32_spec(id: &str, label: &str, unit: &str, span: (f64, f64, f64), hints: (&str, &str)) -> DialSpec {
    let (min, max, step) = span;
    let (low, high) = hints;
    DialSpec::new(id, "TRACK", DialKind::F32)
        .label(label)
        .unit(unit)
        .range(min, max)
        .step(step)
        .hints(low, high)
}

macro_rules! f32_pack {
    ($ty:ty, $prefix:literal, [$($field:ident, $label:literal, $unit:literal, $min:expr, $max:expr, $step:expr, $low:literal, $high:literal,)*]) => {
        impl Tunable for $ty {
            fn dials() -> Vec<DialSpec> {
                vec![
                    $(
                        f32_spec(
                            concat!($prefix, ".", stringify!($field)),
                            $label,
                            $unit,
                            ($min, $max, $step),
                            ($low, $high),
                        ),
                    )*
                ]
            }

            fn seed(&self, set: &mut TuneSet) -> Result<(), TuneError> {
                $(
                    set.register_f32(
                        f32_spec(
                            concat!($prefix, ".", stringify!($field)),
                            $label,
                            $unit,
                            ($min, $max, $step),
                            ($low, $high),
                        ),
                        self.$field,
                    )?;
                )*
                Ok(())
            }

            fn apply(&mut self, set: &TuneSet) {
                $(
                    if let Some(TuneValue::F32(value) | TuneValue::Multiplier(value)) =
                        set.get(concat!($prefix, ".", stringify!($field)))
                    {
                        self.$field = value;
                    }
                )*
            }
        }
    };
}

// `angular_damping` 0.2 and `clutch_release_time` 0.3 are not dyadic, so their step is 0.
f32_pack!(
    VehicleEngineSettings,
    "track.engine",
    [
        max_torque,
        "Torque",
        "N.m",
        0.0,
        10000000.0,
        10.0,
        "weak",
        "strong",
        min_rpm,
        "Idle",
        "rpm",
        0.0,
        20000.0,
        50.0,
        "low",
        "high",
        max_rpm,
        "Redline",
        "rpm",
        1.0,
        20000.0,
        50.0,
        "low",
        "high",
        inertia,
        "Flywheel",
        "kg.m2",
        0.0,
        1000.0,
        0.25,
        "light",
        "heavy",
        angular_damping,
        "Engine damp",
        "1/s",
        0.0,
        100.0,
        0.0,
        "free",
        "heavy",
    ]
);

f32_pack!(
    VehicleTransmissionSettings,
    "track.gear",
    [
        switch_time,
        "Shift time",
        "s",
        0.0,
        10.0,
        0.25,
        "snappy",
        "slow",
        clutch_release_time,
        "Clutch in",
        "s",
        0.0,
        10.0,
        0.0,
        "snappy",
        "slow",
        switch_latency,
        "Shift wait",
        "s",
        0.0,
        10.0,
        0.25,
        "short",
        "long",
        shift_up_rpm,
        "Shift up",
        "rpm",
        0.0,
        20000.0,
        50.0,
        "early",
        "late",
        shift_down_rpm,
        "Shift down",
        "rpm",
        0.0,
        20000.0,
        50.0,
        "early",
        "late",
        clutch_strength,
        "Clutch",
        "1",
        0.0,
        1000.0,
        0.5,
        "slip",
        "lock",
    ]
);

f32_pack!(
    VehicleTrackSettings,
    "track.belt",
    [
        inertia,
        "Belt inertia",
        "kg.m2",
        0.0,
        100000.0,
        0.5,
        "light",
        "heavy",
        angular_damping,
        "Belt damp",
        "1/s",
        0.0,
        100.0,
        0.25,
        "free",
        "heavy",
        max_brake_torque,
        "Belt brake",
        "N.m",
        0.0,
        10000000.0,
        50.0,
        "weak",
        "strong",
        differential_ratio,
        "Final drive",
        "1",
        0.5,
        100.0,
        0.5,
        "tall",
        "short",
    ]
);

/// Seeds the engine, gearbox and belt when their first id is absent.
pub fn seed(set: &mut TuneSet) -> Result<(), TuneError> {
    if set.get("track.engine.max_torque").is_none() {
        VehicleEngineSettings::default().seed(set)?;
    }
    if set.get("track.gear.switch_time").is_none() {
        VehicleTransmissionSettings::default().seed(set)?;
    }
    if set.get("track.belt.inertia").is_none() {
        VehicleTrackSettings::default().seed(set)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vehicle::VehicleEngine;

    fn edited<T: Tunable + Default>(id: &str, value: f32) -> TuneSet {
        let mut set = TuneSet::with_live_edit(true);
        T::default().seed(&mut set).expect("seed");
        set.set(id, TuneValue::F32(value), regia_tune::TuneSource::Agent)
            .expect("set");
        set.apply_pending(1);
        set
    }

    #[test]
    fn engine_torque_changes_and_repeats() {
        let torque = |max_torque: f32| {
            let set = edited::<VehicleEngineSettings>("track.engine.max_torque", max_torque);
            let mut settings = VehicleEngineSettings::default();
            settings.apply(&set);
            let engine = VehicleEngine::new(settings);
            engine.get_torque(1.0)
        };
        let shipped = torque(500.0);
        let moved = torque(1000.0);
        assert_ne!(shipped.to_bits(), moved.to_bits());
        assert_eq!(moved.to_bits(), torque(1000.0).to_bits());
    }

    #[test]
    fn belt_damping_changes_and_repeats() {
        let kept = |damping: f32| {
            let set = edited::<VehicleTrackSettings>("track.belt.angular_damping", damping);
            let mut settings = VehicleTrackSettings::default();
            settings.apply(&set);
            let dt = 1.0 / 60.0;
            1000.0 * crate::float::det_max(1.0 - settings.angular_damping * dt, 0.0)
        };
        let shipped = kept(0.5);
        let moved = kept(1.0);
        assert_ne!(shipped.to_bits(), moved.to_bits());
        assert_eq!(moved.to_bits(), kept(1.0).to_bits());
    }

    #[test]
    fn clutch_strength_changes_and_repeats() {
        let torque = |strength: f32| {
            let set = edited::<VehicleTransmissionSettings>("track.gear.clutch_strength", strength);
            let mut settings = VehicleTransmissionSettings::default();
            settings.apply(&set);
            settings.clutch_strength * 0.25
        };
        let shipped = torque(10.0);
        let moved = torque(20.0);
        assert_ne!(shipped.to_bits(), moved.to_bits());
        assert_eq!(moved.to_bits(), torque(20.0).to_bits());
    }
}
