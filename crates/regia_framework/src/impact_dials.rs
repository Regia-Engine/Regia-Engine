// SPDX-License-Identifier: MPL-2.0
//! IMPACT dials for vehicle rumble and the blast-shock law (ADR-16506).
//!
//! [`install`] binds [`VehicleFeedback`] and seeds both packs from the engine defaults.
//! `ShockShake` is not a component, and it exists only in the client build. A caller applies it,
//! then builds a shake. The wobble
//! rate and the falloff of that shake stay on the CAM shake pack (`camera.shake`): this pack
//! does not register them again. A shock already on the schedule keeps the shake it was built with.
//!
//! The copy system reads the queue and the generation. It writes only when a commit moves the
//! generation. [`regia_tune::ecs::apply_tunables`] clones its binding lists, so this system copies
//! [`VehicleFeedback`] itself and leaves that global mark to the other packs.

use std::sync::{Arc, MutexGuard};

use regia_app::prelude::*;
use regia_tune::ecs::{self, SharedTune};
use regia_tune::{DialKind, DialSpec, Tunable, TuneError, TuneSet, TuneValue};
use tracing::debug_span;

#[cfg(feature = "client")]
use crate::shock_shake::ShockShake;
use crate::vehicle_feedback::VehicleFeedback;

fn f32_spec(id: &str, label: &str, unit: &str, span: (f64, f64, f64), hints: (&str, &str)) -> DialSpec {
    let (min, max, step) = span;
    let (low, high) = hints;
    DialSpec::new(id, "IMPACT", DialKind::F32)
        .label(label)
        .unit(unit)
        .range(min, max)
        .step(step)
        .hints(low, high)
}

fn take_f32(set: &TuneSet, id: &str, slot: &mut f32) {
    // Same bits stay stored as they are, so an unchanged dial does not rewrite the field.
    if let Some(TuneValue::F32(value) | TuneValue::Multiplier(value)) = set.get(id)
        && slot.to_bits() != value.to_bits()
    {
        *slot = value;
    }
}

fn rumble_specs() -> [DialSpec; 7] {
    [
        f32_spec(
            "impact.rumble.torque_deadband",
            "Torque deadband",
            "Nm",
            (0.0, 500.0, 0.5),
            ("loose", "stiff"),
        ),
        f32_spec(
            "impact.rumble.torque_full_scale",
            "Torque full",
            "Nm",
            (1.0, 2000.0, 1.0),
            ("light", "heavy"),
        ),
        f32_spec(
            "impact.rumble.jolt_threshold",
            "Jolt threshold",
            "1",
            (0.0, 10.0, 0.25),
            ("soft", "hard"),
        ),
        f32_spec(
            "impact.rumble.jolt_full_scale",
            "Jolt full",
            "1",
            (0.25, 20.0, 0.25),
            ("soft", "hard"),
        ),
        // 0.12 is not on a dyadic step, so step 0 keeps the shipped fade exact.
        f32_spec(
            "impact.rumble.jolt_decay",
            "Jolt fade",
            "s",
            (0.001, 5.0, 0.0),
            ("long", "short"),
        ),
        f32_spec(
            "impact.rumble.strength_scale",
            "Strength",
            "1",
            (0.0, 1.0, 0.25),
            ("off", "full"),
        ),
        // 0.1 is not on a dyadic step.
        f32_spec(
            "impact.rumble.request_duration",
            "Request time",
            "s",
            (0.001, 2.0, 0.0),
            ("short", "long"),
        ),
    ]
}

#[cfg(feature = "client")]
fn shock_specs() -> [DialSpec; 5] {
    [
        f32_spec(
            "impact.shock.energy",
            "Energy",
            "m",
            (0.0, 20.0, 0.25),
            ("soft", "hard"),
        )
        .note("Wobble rate and falloff stay on camera.shake"),
        f32_spec(
            "impact.shock.speed_m_s",
            "Shock speed",
            "m/s",
            (1.0, 4000.0, 1.0),
            ("slow", "fast"),
        ),
        f32_spec(
            "impact.shock.reference_distance_m",
            "Reference distance",
            "m",
            (1.0, 100_000.0, 1.0),
            ("near", "far"),
        ),
        f32_spec(
            "impact.shock.max_amplitude",
            "Max amplitude",
            "m",
            (0.0, 5.0, 0.25),
            ("still", "hard"),
        ),
        f32_spec(
            "impact.shock.duration_s",
            "Duration",
            "s",
            (0.0, 30.0, 0.25),
            ("short", "long"),
        ),
    ]
}

impl Tunable for VehicleFeedback {
    fn dials() -> Vec<DialSpec> {
        rumble_specs().to_vec()
    }

    fn seed(&self, set: &mut TuneSet) -> Result<(), TuneError> {
        let map = &self.map;
        let values = [
            map.torque_deadband,
            map.torque_full_scale,
            map.jolt_threshold,
            map.jolt_full_scale,
            map.jolt_decay,
            map.strength_scale,
            map.request_duration,
        ];
        for (spec, value) in rumble_specs().into_iter().zip(values) {
            set.register_f32(spec, value)?;
        }
        Ok(())
    }

    fn apply(&mut self, set: &TuneSet) {
        let map = &mut self.map;
        take_f32(set, "impact.rumble.torque_deadband", &mut map.torque_deadband);
        take_f32(set, "impact.rumble.torque_full_scale", &mut map.torque_full_scale);
        take_f32(set, "impact.rumble.jolt_threshold", &mut map.jolt_threshold);
        take_f32(set, "impact.rumble.jolt_full_scale", &mut map.jolt_full_scale);
        take_f32(set, "impact.rumble.jolt_decay", &mut map.jolt_decay);
        take_f32(set, "impact.rumble.strength_scale", &mut map.strength_scale);
        take_f32(set, "impact.rumble.request_duration", &mut map.request_duration);
    }
}

#[cfg(feature = "client")]
impl Tunable for ShockShake {
    fn dials() -> Vec<DialSpec> {
        shock_specs().to_vec()
    }

    fn seed(&self, set: &mut TuneSet) -> Result<(), TuneError> {
        let values = [
            self.energy,
            self.speed_m_s,
            self.reference_distance_m,
            self.max_amplitude,
            self.duration_s,
        ];
        for (spec, value) in shock_specs().into_iter().zip(values) {
            set.register_f32(spec, value)?;
        }
        Ok(())
    }

    fn apply(&mut self, set: &TuneSet) {
        take_f32(set, "impact.shock.energy", &mut self.energy);
        take_f32(set, "impact.shock.speed_m_s", &mut self.speed_m_s);
        take_f32(
            set,
            "impact.shock.reference_distance_m",
            &mut self.reference_distance_m,
        );
        take_f32(set, "impact.shock.max_amplitude", &mut self.max_amplitude);
        take_f32(set, "impact.shock.duration_s", &mut self.duration_s);
    }
}

fn seed_absent(set: &mut TuneSet, id: &str, seed: impl FnOnce(&mut TuneSet) -> Result<(), TuneError>) {
    if set.get(id).is_some() {
        return;
    }
    let _ = seed(set);
}

/// Seeds the rumble map from the engine defaults. The client build also seeds the shock law.
///
/// An id that is already registered is left as it is, including its shipped baseline.
/// `ShockShake` is a client module, so a server build has the rumble ids only.
pub fn seed(set: &mut TuneSet) -> Result<(), TuneError> {
    seed_absent(set, "impact.rumble.torque_deadband", |set| {
        VehicleFeedback::default().seed(set)
    });
    #[cfg(feature = "client")]
    seed_absent(set, "impact.shock.energy", |set| ShockShake::default().seed(set));
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct RumbleSnapshot([Option<u32>; 7]);

impl RumbleSnapshot {
    fn capture(set: &TuneSet) -> Self {
        Self([
            read_f32_bits(set, "impact.rumble.torque_deadband"),
            read_f32_bits(set, "impact.rumble.torque_full_scale"),
            read_f32_bits(set, "impact.rumble.jolt_threshold"),
            read_f32_bits(set, "impact.rumble.jolt_full_scale"),
            read_f32_bits(set, "impact.rumble.jolt_decay"),
            read_f32_bits(set, "impact.rumble.strength_scale"),
            read_f32_bits(set, "impact.rumble.request_duration"),
        ])
    }
}

fn read_f32_bits(set: &TuneSet, id: &str) -> Option<u32> {
    match set.get(id) {
        Some(TuneValue::F32(value) | TuneValue::Multiplier(value)) => Some(value.to_bits()),
        _ => None,
    }
}

/// Generation last copied onto [`VehicleFeedback`], and the tick of the next commit.
///
/// [`install`] inserts this. The fields are private. A game orders the system, and does not write this value.
#[derive(Resource)]
pub struct ImpactDialCopy {
    generation: u64,
    tick: u64,
    rumble: RumbleSnapshot,
}

fn lock(tune: &SharedTune) -> MutexGuard<'_, TuneSet> {
    match tune.0.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// Binds [`VehicleFeedback`] and seeds the shared set.
///
/// Does not call [`regia_tune::ecs::TunePlugin::install`], which would replace a set another
/// pack or the game already stored. After the seed, the current generation is marked copied so
/// the first tick does not overwrite an authored map with the engine defaults.
pub fn install(world: &mut World) {
    ecs::ensure_shared(world);
    ecs::bind_component::<VehicleFeedback>(world);
    let mut seeded = None;
    if let Some(shared) = world.get_resource::<SharedTune>() {
        let held = SharedTune(Arc::clone(&shared.0));
        let mut set = lock(&held);
        let _ = seed(&mut set);
        seeded = Some((set.generation(), RumbleSnapshot::capture(&set)));
    }
    if let Some((generation, rumble)) = seeded
        && world.get_resource::<ImpactDialCopy>().is_none()
    {
        world.insert_resource(ImpactDialCopy {
            generation,
            tick: 0,
            rumble,
        });
    }
    ecs::arm_current(world);
}

/// Commits queued IMPACT dials and copies the rumble map when the generation changes.
///
/// Device, channel, and request counters on [`VehicleFeedback`] stay as the step left them.
/// Changes on unrelated packs leave authored rumble maps untouched. `ShockShake` is not copied
/// here: the caller applies that value, then builds a shake.
pub fn apply_impact_dials(
    tune: Option<Res<SharedTune>>,
    mark: Option<ResMut<ImpactDialCopy>>,
    mut feedback: Query<&mut VehicleFeedback>,
) {
    let (Some(tune), Some(mut mark)) = (tune, mark) else {
        return;
    };
    let mut set = lock(&tune);
    let tick = mark.tick;
    mark.tick = tick.wrapping_add(1);
    if set.pending_count() == 0 && set.generation() == mark.generation {
        return;
    }
    set.apply_pending(tick);
    let generation = set.generation();
    if generation == mark.generation {
        return;
    }
    let next_rumble = RumbleSnapshot::capture(&set);
    if next_rumble != mark.rumble {
        let _span = debug_span!("tune_packs.impact").entered();
        for mut item in &mut feedback {
            item.apply(&set);
        }
        mark.rumble = next_rumble;
    }
    mark.generation = generation;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vehicle_feedback::VehicleFeedbackMap;
    use regia_ecs::ecs::system::RunSystemOnce as _;
    use regia_tune::{TuneSource, TuneValue};

    fn round_trip(id: &str, value: f32, seed_one: impl Fn(&mut TuneSet) -> Result<(), TuneError>) {
        let mut set = TuneSet::with_live_edit(true);
        seed_one(&mut set).expect("seed");
        assert!(set.get(id).is_some(), "{id}");
        assert!(!set.is_tuned());
        set.set(id, TuneValue::F32(value), TuneSource::Agent)
            .expect("set");
        assert!(!set.is_tuned());
        set.apply_pending(1);
        assert!(set.is_tuned());
        assert_eq!(set.get(id), Some(TuneValue::F32(value)));
        let dir = regia_test_utils::unique_temp_dir("impact-dials");
        let path = dir.join("shipped.tune.ron");
        set.save_as_shipped(&path).expect("save");
        assert!(!set.is_tuned());
        let text = std::fs::read_to_string(&path).expect("read");
        let mut fresh = TuneSet::with_live_edit(true);
        seed_one(&mut fresh).expect("seed again");
        fresh.load_shipped_str(&text).expect("load");
        assert_eq!(fresh.get(id), Some(TuneValue::F32(value)));
        assert!(!fresh.is_tuned());
    }

    #[test]
    fn rumble_seeds_round_trips_and_leaves_the_default_map() {
        round_trip("impact.rumble.torque_deadband", 12.0, |set| {
            VehicleFeedback::default().seed(set)
        });
        let mut set = TuneSet::with_live_edit(true);
        VehicleFeedback::default().seed(&mut set).expect("seed");
        let mut feedback = VehicleFeedback::default();
        let device = feedback.device;
        let requests = feedback.requests;
        let before = feedback.map;
        feedback.apply(&set);
        assert_eq!(feedback.map, before);
        assert_eq!(feedback.device, device);
        assert_eq!(feedback.requests, requests);
        set.set(
            "impact.rumble.torque_deadband",
            TuneValue::F32(12.0),
            TuneSource::Agent,
        )
        .expect("set");
        feedback.apply(&set);
        assert_eq!(
            feedback.map.torque_deadband.to_bits(),
            before.torque_deadband.to_bits()
        );
        set.apply_pending(1);
        feedback.apply(&set);
        assert_eq!(feedback.map.torque_deadband.to_bits(), 12.0f32.to_bits());
        assert_eq!(feedback.device, device);
        feedback.apply(&set);
        assert_eq!(feedback.map.torque_deadband.to_bits(), 12.0f32.to_bits());
        let strength = feedback.map.low(77.5);
        assert_ne!(
            VehicleFeedbackMap::default().low(77.5).to_bits(),
            strength.to_bits()
        );
    }

    #[cfg(feature = "client")]
    #[test]
    fn shock_seeds_round_trips_and_keeps_the_cam_shake_rate() {
        round_trip("impact.shock.energy", 2.5, |set| ShockShake::default().seed(set));
        let mut set = TuneSet::with_live_edit(true);
        seed(&mut set).expect("seed");
        assert!(set.get("camera.shake.frequency_hz").is_none());
        assert!(set.get("impact.shock.frequency_hz").is_none());
        let mut shock = ShockShake::default();
        let before = shock;
        shock.apply(&set);
        assert_eq!(shock, before);
        let (_delay, shake) = shock.to_shake(1000.0).expect("shake");
        assert_eq!(shake.frequency_hz.to_bits(), 7.0f32.to_bits());
        assert_eq!(shake.falloff.to_bits(), 2.0f32.to_bits());
        set.set("impact.shock.duration_s", TuneValue::F32(4.0), TuneSource::Agent)
            .expect("set");
        set.apply_pending(1);
        shock.apply(&set);
        let (_delay, moved) = shock.to_shake(1000.0).expect("moved");
        assert_eq!(moved.duration_secs.to_bits(), 4.0f32.to_bits());
        assert_eq!(moved.frequency_hz.to_bits(), 7.0f32.to_bits());
        assert_eq!(moved.falloff.to_bits(), 2.0f32.to_bits());
        shock.apply(&set);
        assert_eq!(shock.duration_s.to_bits(), 4.0f32.to_bits());
    }

    #[test]
    fn ecs_keeps_an_authored_map_until_a_dial_commits() {
        let mut world = World::new();
        let authored = VehicleFeedback::new(
            VehicleFeedbackMap {
                torque_deadband: 8.0,
                ..VehicleFeedbackMap::default()
            },
            Some(3),
        );
        let entity = world.spawn(authored).id();
        install(&mut world);
        world.run_system_once(apply_impact_dials).expect("apply");
        let kept = world.get::<VehicleFeedback>(entity).expect("feedback");
        assert_eq!(kept.map.torque_deadband.to_bits(), 8.0f32.to_bits());
        assert_eq!(kept.device, Some(3));
        {
            let shared = world.get_resource::<SharedTune>().expect("set");
            let held = SharedTune(Arc::clone(&shared.0));
            let mut set = lock(&held);
            set.set(
                "impact.rumble.torque_deadband",
                TuneValue::F32(20.0),
                TuneSource::Agent,
            )
            .expect("set");
        }
        world.run_system_once(apply_impact_dials).expect("apply");
        let copied = world.get::<VehicleFeedback>(entity).expect("feedback");
        assert_eq!(copied.map.torque_deadband.to_bits(), 20.0f32.to_bits());
        assert_eq!(copied.device, Some(3));
        {
            let shared = world.get_resource::<SharedTune>().expect("set");
            let held = SharedTune(Arc::clone(&shared.0));
            let mut set = lock(&held);
            assert!(set.is_tuned());
            set.reset_id("impact.rumble.torque_deadband", TuneSource::Agent)
                .expect("reset");
        }
        world.run_system_once(apply_impact_dials).expect("apply");
        let restored = world.get::<VehicleFeedback>(entity).expect("feedback");
        assert_eq!(
            restored.map.torque_deadband.to_bits(),
            VehicleFeedbackMap::default().torque_deadband.to_bits()
        );
        assert_eq!(restored.device, Some(3));
    }
}
