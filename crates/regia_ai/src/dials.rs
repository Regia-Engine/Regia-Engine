// SPDX-License-Identifier: MPL-2.0
//! AI dials for perception ranges and the perception budget (ADR-16506).
//!
//! [`install`] binds [`Perception`] and [`PerceptionSettings`], and seeds the cadence periods
//! from [`regia_detsim`]. The cadence itself is not a component. A caller applies it, then
//! builds the schedule. The lockstep step does not read the tune set.
//!
//! The copy system reads the queue and the generation. It writes only when a commit moves the
//! generation, so a steady step does not allocate a binding list. Team id is not a dial.

use std::sync::{Arc, MutexGuard};

use regia_app::prelude::*;
use regia_tune::ecs::{self, SharedTune};
use regia_tune::{DialKind, DialSpec, Tunable, TuneError, TuneSet, TuneValue};
use tracing::debug_span;

use crate::perception::Perception;
use crate::perception_system::PerceptionSettings;

fn f32_spec(id: &str, label: &str, unit: &str, span: (f64, f64, f64), hints: (&str, &str)) -> DialSpec {
    let (min, max, step) = span;
    let (low, high) = hints;
    DialSpec::new(id, "AI", DialKind::F32)
        .label(label)
        .unit(unit)
        .range(min, max)
        .step(step)
        .hints(low, high)
}

fn i32_spec(id: &str, label: &str, span: (f64, f64, f64), hints: (&str, &str)) -> DialSpec {
    let (min, max, step) = span;
    let (low, high) = hints;
    DialSpec::new(id, "AI", DialKind::I32)
        .label(label)
        .unit("1")
        .range(min, max)
        .step(step)
        .hints(low, high)
}

fn bool_spec(id: &str, label: &str, low: &str, high: &str) -> DialSpec {
    DialSpec::new(id, "AI", DialKind::Bool)
        .label(label)
        .hints(low, high)
        .quick()
}

fn take_f32(set: &TuneSet, id: &str, slot: &mut f32) {
    if let Some(TuneValue::F32(value) | TuneValue::Multiplier(value)) = set.get(id)
        && slot.to_bits() != value.to_bits()
    {
        *slot = value;
    }
}

fn take_bool(set: &TuneSet, id: &str, slot: &mut bool) {
    if let Some(TuneValue::Bool(value)) = set.get(id)
        && *slot != value
    {
        *slot = value;
    }
}

fn take_u32(set: &TuneSet, id: &str, slot: &mut u32, min: i32, max: i32) {
    if let Some(TuneValue::I32(value)) = set.get(id) {
        let value = value.clamp(min, max);
        let value = u32::try_from(value).unwrap_or(0);
        if *slot != value {
            *slot = value;
        }
    }
}

fn sense_f32_specs() -> [DialSpec; 6] {
    [
        f32_spec(
            "ai.sense.sight_radius",
            "Sight radius",
            "m",
            (0.0, 200.0, 1.0),
            ("near", "far"),
        ),
        // `90f32.to_radians()` is not on a dyadic step.
        f32_spec(
            "ai.sense.sight_half_angle",
            "Sight angle",
            "rad",
            (0.0, std::f64::consts::PI, 0.0),
            ("narrow", "wide"),
        ),
        f32_spec(
            "ai.sense.hearing_radius",
            "Hearing radius",
            "m",
            (0.0, 200.0, 1.0),
            ("near", "far"),
        ),
        // Zero means the lose cone matches the acquire cone, so the step stays free.
        f32_spec(
            "ai.sense.sight_lose_radius",
            "Lose radius",
            "m",
            (0.0, 400.0, 0.0),
            ("acquire", "wide"),
        ),
        f32_spec(
            "ai.sense.sight_lose_half_angle",
            "Lose angle",
            "rad",
            (0.0, std::f64::consts::PI, 0.0),
            ("acquire", "wide"),
        ),
        f32_spec(
            "ai.sense.touch_radius",
            "Touch radius",
            "m",
            (0.0, 200.0, 0.0),
            ("off", "far"),
        ),
    ]
}

fn budget_i32_specs() -> [DialSpec; 3] {
    [
        i32_spec(
            "ai.budget.sight_interval_ticks",
            "Sight interval",
            (1.0, 240.0, 1.0),
            ("often", "rare"),
        ),
        i32_spec(
            "ai.budget.sight_checks_per_tick",
            "Sight checks",
            (0.0, 4096.0, 1.0),
            ("off", "many"),
        )
        .note("0 stops sight"),
        i32_spec(
            "ai.budget.touch_interval_ticks",
            "Touch interval",
            (1.0, 240.0, 1.0),
            ("often", "rare"),
        )
        .note("A stored 0 is treated as 1"),
    ]
}

fn budget_f32_specs() -> [DialSpec; 2] {
    [
        f32_spec(
            "ai.budget.damage_full_strength",
            "Damage full",
            "1",
            (0.0, 1000.0, 1.0),
            ("soft", "hard"),
        )
        .note("0 reads as strength 1"),
        f32_spec(
            "ai.budget.detection_threshold",
            "Detection",
            "1",
            (0.0, 100.0, 0.25),
            ("instant", "sure"),
        ),
    ]
}

impl Tunable for Perception {
    fn dials() -> Vec<DialSpec> {
        let mut specs = sense_f32_specs().to_vec();
        specs.push(bool_spec("ai.sense.share_knowledge", "Share", "alone", "team"));
        specs
    }

    fn seed(&self, set: &mut TuneSet) -> Result<(), TuneError> {
        let values = [
            self.sight_radius,
            self.sight_half_angle,
            self.hearing_radius,
            self.sight_lose_radius,
            self.sight_lose_half_angle,
            self.touch_radius,
        ];
        for (spec, value) in sense_f32_specs().into_iter().zip(values) {
            set.register_f32(spec, value)?;
        }
        set.register_bool(
            bool_spec("ai.sense.share_knowledge", "Share", "alone", "team"),
            self.share_knowledge,
        )?;
        Ok(())
    }

    fn apply(&mut self, set: &TuneSet) {
        take_f32(set, "ai.sense.sight_radius", &mut self.sight_radius);
        take_f32(set, "ai.sense.sight_half_angle", &mut self.sight_half_angle);
        take_f32(set, "ai.sense.hearing_radius", &mut self.hearing_radius);
        take_f32(set, "ai.sense.sight_lose_radius", &mut self.sight_lose_radius);
        take_f32(
            set,
            "ai.sense.sight_lose_half_angle",
            &mut self.sight_lose_half_angle,
        );
        take_f32(set, "ai.sense.touch_radius", &mut self.touch_radius);
        take_bool(set, "ai.sense.share_knowledge", &mut self.share_knowledge);
    }
}

impl Tunable for PerceptionSettings {
    fn dials() -> Vec<DialSpec> {
        let mut specs = budget_i32_specs().to_vec();
        specs.extend(budget_f32_specs());
        specs
    }

    fn seed(&self, set: &mut TuneSet) -> Result<(), TuneError> {
        let counts = [
            i32::try_from(self.sight_interval_ticks).unwrap_or(i32::MAX),
            i32::try_from(self.sight_checks_per_tick).unwrap_or(i32::MAX),
            i32::try_from(self.touch_interval_ticks).unwrap_or(i32::MAX),
        ];
        for (spec, value) in budget_i32_specs().into_iter().zip(counts) {
            set.register_i32(spec, value)?;
        }
        let values = [self.damage_full_strength, self.detection_threshold];
        for (spec, value) in budget_f32_specs().into_iter().zip(values) {
            set.register_f32(spec, value)?;
        }
        Ok(())
    }

    fn apply(&mut self, set: &TuneSet) {
        take_u32(
            set,
            "ai.budget.sight_interval_ticks",
            &mut self.sight_interval_ticks,
            1,
            240,
        );
        take_u32(
            set,
            "ai.budget.sight_checks_per_tick",
            &mut self.sight_checks_per_tick,
            0,
            4096,
        );
        take_u32(
            set,
            "ai.budget.touch_interval_ticks",
            &mut self.touch_interval_ticks,
            1,
            240,
        );
        take_f32(
            set,
            "ai.budget.damage_full_strength",
            &mut self.damage_full_strength,
        );
        take_f32(
            set,
            "ai.budget.detection_threshold",
            &mut self.detection_threshold,
        );
    }
}

fn seed_absent(set: &mut TuneSet, id: &str, seed: impl FnOnce(&mut TuneSet) -> Result<(), TuneError>) {
    if set.get(id).is_some() {
        return;
    }
    let _ = seed(set);
}

/// Seeds perception, its budget, and the cadence periods from the engine defaults.
///
/// An id that is already registered is left as it is, including its shipped baseline.
/// Team id, confidence half-lives, and the perception counters are not dials.
pub fn seed(set: &mut TuneSet) -> Result<(), TuneError> {
    seed_absent(set, "ai.sense.sight_radius", |set| {
        Perception::default().seed(set)
    });
    seed_absent(set, "ai.budget.sight_interval_ticks", |set| {
        PerceptionSettings::default().seed(set)
    });
    // A perception world has no physics pack. `seed_cadence` skips an id a physics world already
    // registered, so the decide period is not registered twice.
    regia_detsim::dials::seed_cadence(set)?;
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct SenseSnapshot {
    floats: [Option<u32>; 6],
    share: Option<bool>,
}

impl SenseSnapshot {
    fn capture(set: &TuneSet) -> Self {
        Self {
            floats: [
                read_f32_bits(set, "ai.sense.sight_radius"),
                read_f32_bits(set, "ai.sense.sight_half_angle"),
                read_f32_bits(set, "ai.sense.hearing_radius"),
                read_f32_bits(set, "ai.sense.sight_lose_radius"),
                read_f32_bits(set, "ai.sense.sight_lose_half_angle"),
                read_f32_bits(set, "ai.sense.touch_radius"),
            ],
            share: read_bool(set, "ai.sense.share_knowledge"),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct BudgetSnapshot {
    ints: [Option<i32>; 3],
    floats: [Option<u32>; 2],
}

impl BudgetSnapshot {
    fn capture(set: &TuneSet) -> Self {
        Self {
            ints: [
                read_i32(set, "ai.budget.sight_interval_ticks"),
                read_i32(set, "ai.budget.sight_checks_per_tick"),
                read_i32(set, "ai.budget.touch_interval_ticks"),
            ],
            floats: [
                read_f32_bits(set, "ai.budget.damage_full_strength"),
                read_f32_bits(set, "ai.budget.detection_threshold"),
            ],
        }
    }
}

fn read_f32_bits(set: &TuneSet, id: &str) -> Option<u32> {
    match set.get(id) {
        Some(TuneValue::F32(value) | TuneValue::Multiplier(value)) => Some(value.to_bits()),
        _ => None,
    }
}

fn read_i32(set: &TuneSet, id: &str) -> Option<i32> {
    match set.get(id) {
        Some(TuneValue::I32(value)) => Some(value),
        _ => None,
    }
}

fn read_bool(set: &TuneSet, id: &str) -> Option<bool> {
    match set.get(id) {
        Some(TuneValue::Bool(value)) => Some(value),
        _ => None,
    }
}

/// Generation last copied onto perception, and the tick of the next commit.
///
/// [`install`] inserts this. The fields are private. A game orders the system, and does not write this value.
#[derive(Resource)]
pub struct AiDialCopy {
    generation: u64,
    tick: u64,
    sense: SenseSnapshot,
    budget: BudgetSnapshot,
}

fn lock(tune: &SharedTune) -> MutexGuard<'_, TuneSet> {
    match tune.0.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// Binds perception and seeds the shared set.
///
/// Does not call [`regia_tune::ecs::TunePlugin::install`]. After the seed, the current generation
/// is marked copied so the first tick does not overwrite an authored sense or budget.
pub fn install(world: &mut World) {
    ecs::ensure_shared(world);
    ecs::bind_component::<Perception>(world);
    ecs::bind_resource::<PerceptionSettings>(world);
    let mut seeded = None;
    if let Some(shared) = world.get_resource::<SharedTune>() {
        let held = SharedTune(Arc::clone(&shared.0));
        let mut set = lock(&held);
        let _ = seed(&mut set);
        seeded = Some((
            set.generation(),
            SenseSnapshot::capture(&set),
            BudgetSnapshot::capture(&set),
        ));
    }
    if let Some((generation, sense, budget)) = seeded
        && world.get_resource::<AiDialCopy>().is_none()
    {
        world.insert_resource(AiDialCopy {
            generation,
            tick: 0,
            sense,
            budget,
        });
    }
    ecs::arm_current(world);
}

/// Commits queued AI dials and copies perception when the generation changes.
///
/// A steady step returns before the query. Only the pack whose dials changed is copied, so a
/// change on another pack leaves authored sense or budget values untouched. The cadence is not
/// copied here.
pub fn apply_ai_dials(
    tune: Option<Res<SharedTune>>,
    mark: Option<ResMut<AiDialCopy>>,
    mut senses: Query<&mut Perception>,
    settings: Option<ResMut<PerceptionSettings>>,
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
    let next_sense = SenseSnapshot::capture(&set);
    let next_budget = BudgetSnapshot::capture(&set);
    let sense_changed = next_sense != mark.sense;
    let budget_changed = next_budget != mark.budget;
    if sense_changed || budget_changed {
        let _span = debug_span!("tune_packs.ai").entered();
        if sense_changed {
            for mut sense in &mut senses {
                // `Mut` does not implement `Tunable`. The dereference is the component.
                Tunable::apply(&mut *sense, &set);
            }
            mark.sense = next_sense;
        }
        if budget_changed {
            if let Some(mut settings) = settings {
                Tunable::apply(&mut *settings, &set);
            }
            mark.budget = next_budget;
        }
    }
    mark.generation = generation;
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_ecs::ecs::system::RunSystemOnce as _;
    use regia_tune::{TuneSource, TuneValue};

    fn round_trip_f32(id: &str, value: f32, seed_one: impl Fn(&mut TuneSet) -> Result<(), TuneError>) {
        let mut set = TuneSet::with_live_edit(true);
        seed_one(&mut set).expect("seed");
        assert!(set.get(id).is_some(), "{id}");
        assert!(!set.is_tuned());
        set.set(id, TuneValue::F32(value), TuneSource::Agent)
            .expect("set");
        assert!(!set.is_tuned());
        set.apply_pending(1);
        assert!(set.is_tuned());
        let dir = regia_test_utils::unique_temp_dir("ai-dials");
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
    fn sense_seeds_round_trips_and_leaves_team() {
        round_trip_f32("ai.sense.sight_radius", 80.0, |set| {
            Perception::default().seed(set)
        });
        let mut set = TuneSet::with_live_edit(true);
        Perception::default().seed(&mut set).expect("seed");
        let mut sense = Perception::default();
        let team = sense.team;
        let before = sense.clone();
        Tunable::apply(&mut sense, &set);
        assert_eq!(sense, before);
        set.set(
            "ai.sense.share_knowledge",
            TuneValue::Bool(true),
            TuneSource::Agent,
        )
        .expect("set");
        set.apply_pending(1);
        Tunable::apply(&mut sense, &set);
        assert!(sense.share_knowledge);
        assert_eq!(sense.team, team);
        Tunable::apply(&mut sense, &set);
        assert!(sense.share_knowledge);
        assert_eq!(sense.sight_radius.to_bits(), before.sight_radius.to_bits());
    }

    #[test]
    fn budget_seeds_round_trips_and_clamps_a_zero_interval() {
        round_trip_f32("ai.budget.detection_threshold", 1.0, |set| {
            PerceptionSettings::default().seed(set)
        });
        let mut set = TuneSet::with_live_edit(true);
        PerceptionSettings::default().seed(&mut set).expect("seed");
        let mut settings = PerceptionSettings::default();
        let before = settings.clone();
        Tunable::apply(&mut settings, &set);
        assert_eq!(settings, before);
        set.set(
            "ai.budget.sight_interval_ticks",
            TuneValue::I32(0),
            TuneSource::Agent,
        )
        .expect("set");
        set.apply_pending(1);
        Tunable::apply(&mut settings, &set);
        assert_eq!(settings.sight_interval_ticks, 1);
        assert_eq!(settings.sight_checks_per_tick, before.sight_checks_per_tick);
        Tunable::apply(&mut settings, &set);
        assert_eq!(settings.sight_interval_ticks, 1);
    }

    #[test]
    fn ecs_keeps_authored_senses_until_a_dial_commits() {
        let mut world = World::new();
        world.insert_resource(PerceptionSettings {
            sight_interval_ticks: 1,
            sight_checks_per_tick: 256,
            ..PerceptionSettings::default()
        });
        let entity = world
            .spawn(Perception {
                sight_radius: 12.0,
                ..Perception::default()
            })
            .id();
        install(&mut world);
        world.run_system_once(apply_ai_dials).expect("apply");
        let kept = world.get::<Perception>(entity).expect("sense");
        assert_eq!(kept.sight_radius.to_bits(), 12.0f32.to_bits());
        let kept_settings = world.get_resource::<PerceptionSettings>().expect("budget");
        assert_eq!(kept_settings.sight_interval_ticks, 1);
        assert_eq!(kept_settings.sight_checks_per_tick, 256);
        {
            let shared = world.get_resource::<SharedTune>().expect("set");
            let held = SharedTune(Arc::clone(&shared.0));
            let mut set = lock(&held);
            set.set("ai.sense.sight_radius", TuneValue::F32(80.0), TuneSource::Agent)
                .expect("set");
        }
        world.run_system_once(apply_ai_dials).expect("apply");
        let copied = world.get::<Perception>(entity).expect("sense");
        assert_eq!(copied.sight_radius.to_bits(), 80.0f32.to_bits());
        assert_eq!(world.resource::<PerceptionSettings>().sight_interval_ticks, 1);
        {
            let shared = world.get_resource::<SharedTune>().expect("set");
            let held = SharedTune(Arc::clone(&shared.0));
            let mut set = lock(&held);
            assert!(set.is_tuned());
            set.reset_id("ai.sense.sight_radius", TuneSource::Agent)
                .expect("reset");
        }
        world.run_system_once(apply_ai_dials).expect("apply");
        let restored = world.get::<Perception>(entity).expect("sense");
        assert_eq!(
            restored.sight_radius.to_bits(),
            Perception::default().sight_radius.to_bits()
        );
        assert_eq!(world.resource::<PerceptionSettings>().sight_checks_per_tick, 256);
    }

    #[test]
    fn ecs_updates_budget_without_overwriting_authored_senses() {
        let mut world = World::new();
        world.insert_resource(PerceptionSettings::default());
        let entity = world
            .spawn(Perception {
                sight_radius: 12.0,
                ..Perception::default()
            })
            .id();
        install(&mut world);
        {
            let shared = world.get_resource::<SharedTune>().expect("set");
            let held = SharedTune(Arc::clone(&shared.0));
            let mut set = lock(&held);
            set.set(
                "ai.budget.sight_interval_ticks",
                TuneValue::I32(12),
                TuneSource::Agent,
            )
            .expect("set");
        }
        world.run_system_once(apply_ai_dials).expect("apply");
        assert_eq!(world.resource::<PerceptionSettings>().sight_interval_ticks, 12);
        assert_eq!(
            world
                .get::<Perception>(entity)
                .expect("sense")
                .sight_radius
                .to_bits(),
            12.0f32.to_bits()
        );
    }
}
