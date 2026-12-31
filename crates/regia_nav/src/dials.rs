// SPDX-License-Identifier: MPL-2.0
//! AI dials for the navigation agent, the crowd parameters, and the velocity planner (ADR-16506).
//!
//! [`install`] binds [`NavAgent`]. [`CrowdAgentParams`] and [`AvoidanceParams`] are not components.
//! A caller applies them, then steps the crowd. The crowd step does not read the tune set.
//! `height` and `avoidance_priority` are stored on the agent. [`crate::NavPlugin`] steering does
//! not read them.
//!
//! The copy system reads the queue and the generation. It writes only when a commit moves the
//! generation, so a steady step does not allocate a binding list.

use std::sync::{Arc, MutexGuard};

use regia_app::prelude::*;
use regia_tune::ecs::{self, SharedTune};
use regia_tune::{DialKind, DialSpec, Tunable, TuneError, TuneSet, TuneValue};
use tracing::debug_span;

use crate::agent::NavAgent;
use crate::crowd::{AvoidanceParams, CrowdAgentParams};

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

fn nav_specs() -> [DialSpec; 6] {
    [
        // 0.35 and 1.6 are not on a dyadic step.
        f32_spec("ai.nav.radius", "Radius", "m", (0.05, 4.0, 0.0), ("thin", "wide")),
        f32_spec(
            "ai.nav.height",
            "Height",
            "m",
            (0.05, 8.0, 0.0),
            ("short", "tall"),
        ),
        f32_spec(
            "ai.nav.max_speed",
            "Max speed",
            "m/s",
            (0.0, 40.0, 0.5),
            ("slow", "fast"),
        ),
        f32_spec(
            "ai.nav.acceleration",
            "Acceleration",
            "m/s2",
            (0.0, 200.0, 0.5),
            ("lazy", "sharp"),
        ),
        f32_spec(
            "ai.nav.avoidance_priority",
            "Avoid priority",
            "1",
            (0.0, 1.0, 0.25),
            ("yield", "push"),
        ),
        // 1.5 is dyadic. The floor 0.1 is not, so a positive step would move the shipped value.
        f32_spec(
            "ai.nav.time_horizon",
            "Time horizon",
            "s",
            (0.1, 10.0, 0.0),
            ("short", "long"),
        ),
    ]
}

fn crowd_f32_specs() -> [DialSpec; 7] {
    [
        f32_spec(
            "ai.crowd.radius",
            "Crowd radius",
            "m",
            (0.05, 4.0, 0.0),
            ("thin", "wide"),
        ),
        f32_spec(
            "ai.crowd.height",
            "Crowd height",
            "m",
            (0.05, 8.0, 0.0),
            ("short", "tall"),
        ),
        f32_spec(
            "ai.crowd.max_speed",
            "Crowd speed",
            "m/s",
            (0.0, 40.0, 0.5),
            ("slow", "fast"),
        ),
        f32_spec(
            "ai.crowd.max_acceleration",
            "Crowd accel",
            "m/s2",
            (0.0, 200.0, 0.5),
            ("lazy", "sharp"),
        ),
        // `12 * radius` and `30 * radius` are not dyadic when the radius is 0.35.
        f32_spec(
            "ai.crowd.collision_query_range",
            "Query range",
            "m",
            (0.05, 200.0, 0.0),
            ("near", "far"),
        ),
        f32_spec(
            "ai.crowd.path_optimization_range",
            "Shortcut range",
            "m",
            (0.0, 500.0, 0.0),
            ("tight", "wide"),
        ),
        f32_spec(
            "ai.crowd.separation_weight",
            "Separation",
            "1",
            (0.0, 20.0, 0.5),
            ("close", "apart"),
        ),
    ]
}

fn crowd_bool_specs() -> [DialSpec; 4] {
    [
        bool_spec("ai.crowd.avoidance", "Avoidance", "off", "on"),
        bool_spec("ai.crowd.separation", "Separate", "off", "on"),
        bool_spec("ai.crowd.optimize_visibility", "Shortcuts", "off", "on"),
        bool_spec("ai.crowd.anticipate_turns", "Anticipate", "off", "on"),
    ]
}

fn steer_f32_specs() -> [DialSpec; 6] {
    [
        // 0.4 is not on a dyadic step.
        f32_spec(
            "ai.steer.velocity_bias",
            "Velocity bias",
            "1",
            (0.0, 1.0, 0.0),
            ("current", "desired"),
        ),
        f32_spec(
            "ai.steer.weight_desired",
            "Desired",
            "1",
            (0.0, 20.0, 0.25),
            ("loose", "tight"),
        ),
        f32_spec(
            "ai.steer.weight_current",
            "Current",
            "1",
            (0.0, 20.0, 0.25),
            ("loose", "tight"),
        ),
        f32_spec(
            "ai.steer.weight_side",
            "Side",
            "1",
            (0.0, 20.0, 0.25),
            ("either", "keep"),
        ),
        f32_spec(
            "ai.steer.weight_impact",
            "Impact",
            "1",
            (0.0, 20.0, 0.25),
            ("late", "early"),
        ),
        // 2.5 is dyadic. The floor 0.05 is not, so a positive step would move the shipped value.
        f32_spec(
            "ai.steer.horizon",
            "Horizon",
            "s",
            (0.05, 30.0, 0.0),
            ("short", "long"),
        ),
    ]
}

fn steer_i32_specs() -> [DialSpec; 3] {
    [
        i32_spec(
            "ai.steer.divisions",
            "Divisions",
            (1.0, 32.0, 1.0),
            ("coarse", "fine"),
        ),
        i32_spec("ai.steer.rings", "Rings", (1.0, 4.0, 1.0), ("few", "many")),
        i32_spec("ai.steer.depth", "Depth", (1.0, 8.0, 1.0), ("flat", "deep")),
    ]
}

impl Tunable for NavAgent {
    fn dials() -> Vec<DialSpec> {
        nav_specs().to_vec()
    }

    fn seed(&self, set: &mut TuneSet) -> Result<(), TuneError> {
        let values = [
            self.radius,
            self.height,
            self.max_speed,
            self.acceleration,
            self.avoidance_priority,
            self.time_horizon,
        ];
        for (spec, value) in nav_specs().into_iter().zip(values) {
            set.register_f32(spec, value)?;
        }
        Ok(())
    }

    fn apply(&mut self, set: &TuneSet) {
        take_f32(set, "ai.nav.radius", &mut self.radius);
        take_f32(set, "ai.nav.height", &mut self.height);
        take_f32(set, "ai.nav.max_speed", &mut self.max_speed);
        take_f32(set, "ai.nav.acceleration", &mut self.acceleration);
        take_f32(set, "ai.nav.avoidance_priority", &mut self.avoidance_priority);
        take_f32(set, "ai.nav.time_horizon", &mut self.time_horizon);
    }
}

impl Tunable for CrowdAgentParams {
    fn dials() -> Vec<DialSpec> {
        let mut specs = crowd_f32_specs().to_vec();
        specs.extend(crowd_bool_specs());
        specs
    }

    fn seed(&self, set: &mut TuneSet) -> Result<(), TuneError> {
        let values = [
            self.radius,
            self.height,
            self.max_speed,
            self.max_acceleration,
            self.collision_query_range,
            self.path_optimization_range,
            self.separation_weight,
        ];
        for (spec, value) in crowd_f32_specs().into_iter().zip(values) {
            set.register_f32(spec, value)?;
        }
        let flags = [
            self.avoidance,
            self.separation,
            self.optimize_visibility,
            self.anticipate_turns,
        ];
        for (spec, value) in crowd_bool_specs().into_iter().zip(flags) {
            set.register_bool(spec, value)?;
        }
        Ok(())
    }

    fn apply(&mut self, set: &TuneSet) {
        take_f32(set, "ai.crowd.radius", &mut self.radius);
        take_f32(set, "ai.crowd.height", &mut self.height);
        take_f32(set, "ai.crowd.max_speed", &mut self.max_speed);
        take_f32(set, "ai.crowd.max_acceleration", &mut self.max_acceleration);
        take_f32(
            set,
            "ai.crowd.collision_query_range",
            &mut self.collision_query_range,
        );
        take_f32(
            set,
            "ai.crowd.path_optimization_range",
            &mut self.path_optimization_range,
        );
        take_f32(set, "ai.crowd.separation_weight", &mut self.separation_weight);
        take_bool(set, "ai.crowd.avoidance", &mut self.avoidance);
        take_bool(set, "ai.crowd.separation", &mut self.separation);
        take_bool(set, "ai.crowd.optimize_visibility", &mut self.optimize_visibility);
        take_bool(set, "ai.crowd.anticipate_turns", &mut self.anticipate_turns);
    }
}

impl Tunable for AvoidanceParams {
    fn dials() -> Vec<DialSpec> {
        let mut specs = steer_f32_specs().to_vec();
        specs.extend(steer_i32_specs());
        specs
    }

    fn seed(&self, set: &mut TuneSet) -> Result<(), TuneError> {
        let values = [
            self.velocity_bias,
            self.weight_desired,
            self.weight_current,
            self.weight_side,
            self.weight_impact,
            self.horizon,
        ];
        for (spec, value) in steer_f32_specs().into_iter().zip(values) {
            set.register_f32(spec, value)?;
        }
        let counts = [self.divisions as i32, self.rings as i32, self.depth as i32];
        for (spec, value) in steer_i32_specs().into_iter().zip(counts) {
            set.register_i32(spec, value)?;
        }
        Ok(())
    }

    fn apply(&mut self, set: &TuneSet) {
        take_f32(set, "ai.steer.velocity_bias", &mut self.velocity_bias);
        take_f32(set, "ai.steer.weight_desired", &mut self.weight_desired);
        take_f32(set, "ai.steer.weight_current", &mut self.weight_current);
        take_f32(set, "ai.steer.weight_side", &mut self.weight_side);
        take_f32(set, "ai.steer.weight_impact", &mut self.weight_impact);
        take_f32(set, "ai.steer.horizon", &mut self.horizon);
        take_u32(set, "ai.steer.divisions", &mut self.divisions, 1, 32);
        take_u32(set, "ai.steer.rings", &mut self.rings, 1, 4);
        take_u32(set, "ai.steer.depth", &mut self.depth, 1, 8);
    }
}

fn seed_absent(set: &mut TuneSet, id: &str, seed: impl FnOnce(&mut TuneSet) -> Result<(), TuneError>) {
    if set.get(id).is_some() {
        return;
    }
    let _ = seed(set);
}

/// Seeds the agent, the crowd, and the velocity planner from the engine defaults.
///
/// An id that is already registered is left as it is, including its shipped baseline.
/// `link_filter` and the crowd snap box are not dials.
pub fn seed(set: &mut TuneSet) -> Result<(), TuneError> {
    seed_absent(set, "ai.nav.radius", |set| NavAgent::default().seed(set));
    seed_absent(set, "ai.crowd.radius", |set| {
        CrowdAgentParams::default().seed(set)
    });
    seed_absent(set, "ai.steer.velocity_bias", |set| {
        AvoidanceParams::default().seed(set)
    });
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct NavSnapshot([Option<u32>; 6]);

impl NavSnapshot {
    fn capture(set: &TuneSet) -> Self {
        Self([
            read_f32_bits(set, "ai.nav.radius"),
            read_f32_bits(set, "ai.nav.height"),
            read_f32_bits(set, "ai.nav.max_speed"),
            read_f32_bits(set, "ai.nav.acceleration"),
            read_f32_bits(set, "ai.nav.avoidance_priority"),
            read_f32_bits(set, "ai.nav.time_horizon"),
        ])
    }
}

fn read_f32_bits(set: &TuneSet, id: &str) -> Option<u32> {
    match set.get(id) {
        Some(TuneValue::F32(value) | TuneValue::Multiplier(value)) => Some(value.to_bits()),
        _ => None,
    }
}

/// Generation last copied onto [`NavAgent`], and the tick of the next commit.
///
/// [`install`] inserts this. The fields are private. A game orders the system, and does not write this value.
#[derive(Resource)]
pub struct NavDialCopy {
    generation: u64,
    tick: u64,
    nav: NavSnapshot,
}

fn lock(tune: &SharedTune) -> MutexGuard<'_, TuneSet> {
    match tune.0.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// Binds [`NavAgent`] and seeds the shared set.
///
/// Does not call [`regia_tune::ecs::TunePlugin::install`]. After the seed, the current generation
/// is marked copied so the first tick does not overwrite an authored agent.
pub fn install(world: &mut World) {
    ecs::ensure_shared(world);
    ecs::bind_component::<NavAgent>(world);
    let mut seeded = None;
    if let Some(shared) = world.get_resource::<SharedTune>() {
        let held = SharedTune(Arc::clone(&shared.0));
        let mut set = lock(&held);
        let _ = seed(&mut set);
        seeded = Some((set.generation(), NavSnapshot::capture(&set)));
    }
    if let Some((generation, nav)) = seeded
        && world.get_resource::<NavDialCopy>().is_none()
    {
        world.insert_resource(NavDialCopy {
            generation,
            tick: 0,
            nav,
        });
    }
    ecs::arm_current(world);
}

/// Commits queued navigation dials and copies [`NavAgent`] when the generation changes.
///
/// Changes on unrelated packs leave authored agents untouched. Crowd and steering values are not
/// components. The caller applies those, then steps.
pub fn apply_nav_dials(
    tune: Option<Res<SharedTune>>,
    mark: Option<ResMut<NavDialCopy>>,
    mut agents: Query<&mut NavAgent>,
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
    let next_nav = NavSnapshot::capture(&set);
    if next_nav != mark.nav {
        let _span = debug_span!("tune_packs.nav").entered();
        for mut agent in &mut agents {
            // `Mut` does not implement `Tunable`. The dereference is the component.
            Tunable::apply(&mut *agent, &set);
        }
        mark.nav = next_nav;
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
        let dir = regia_test_utils::unique_temp_dir("nav-dials");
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
    fn nav_seeds_round_trips_and_leaves_the_default_agent() {
        round_trip_f32("ai.nav.radius", 0.8, |set| NavAgent::default().seed(set));
        let mut set = TuneSet::with_live_edit(true);
        NavAgent::default().seed(&mut set).expect("seed");
        let mut agent = NavAgent::default();
        let before = agent.clone();
        Tunable::apply(&mut agent, &set);
        assert_eq!(agent, before);
        set.set("ai.nav.max_speed", TuneValue::F32(6.0), TuneSource::Agent)
            .expect("set");
        set.apply_pending(1);
        Tunable::apply(&mut agent, &set);
        assert_eq!(agent.max_speed.to_bits(), 6.0f32.to_bits());
        Tunable::apply(&mut agent, &set);
        assert_eq!(agent.max_speed.to_bits(), 6.0f32.to_bits());
        assert_eq!(agent.radius.to_bits(), before.radius.to_bits());
    }

    #[test]
    fn crowd_and_steer_seed_round_trip_and_keep_defaults() {
        round_trip_f32("ai.crowd.max_speed", 6.0, |set| {
            CrowdAgentParams::default().seed(set)
        });
        round_trip_f32("ai.steer.weight_desired", 4.0, |set| {
            AvoidanceParams::default().seed(set)
        });
        let mut set = TuneSet::with_live_edit(true);
        seed(&mut set).expect("seed");
        let mut crowd = CrowdAgentParams::default();
        let before_crowd = crowd;
        crowd.apply(&set);
        assert_eq!(crowd, before_crowd);
        set.set("ai.crowd.avoidance", TuneValue::Bool(false), TuneSource::Agent)
            .expect("set");
        set.apply_pending(1);
        crowd.apply(&set);
        assert!(!crowd.avoidance);
        crowd.apply(&set);
        assert!(!crowd.avoidance);
        let mut steer = AvoidanceParams::default();
        let before_steer = steer;
        let mut fresh = TuneSet::with_live_edit(true);
        AvoidanceParams::default().seed(&mut fresh).expect("seed");
        steer.apply(&fresh);
        assert_eq!(steer, before_steer);
        fresh
            .set("ai.steer.divisions", TuneValue::I32(0), TuneSource::Agent)
            .expect("set");
        fresh.apply_pending(1);
        steer.apply(&fresh);
        assert_eq!(steer.divisions, 1);
        assert_eq!(steer.rings, before_steer.rings);
        assert_eq!(steer.depth, before_steer.depth);
    }

    #[test]
    fn ecs_keeps_an_authored_speed_until_a_dial_commits() {
        let mut world = World::new();
        let entity = world
            .spawn(NavAgent {
                max_speed: 1.25,
                ..NavAgent::default()
            })
            .id();
        install(&mut world);
        world.run_system_once(apply_nav_dials).expect("apply");
        let kept = world.get::<NavAgent>(entity).expect("agent").max_speed;
        assert_eq!(kept.to_bits(), 1.25f32.to_bits());
        {
            let shared = world.get_resource::<SharedTune>().expect("set");
            let held = SharedTune(Arc::clone(&shared.0));
            let mut set = lock(&held);
            set.set("ai.nav.max_speed", TuneValue::F32(8.0), TuneSource::Agent)
                .expect("set");
        }
        world.run_system_once(apply_nav_dials).expect("apply");
        let copied = world.get::<NavAgent>(entity).expect("agent").max_speed;
        assert_eq!(copied.to_bits(), 8.0f32.to_bits());
        {
            let shared = world.get_resource::<SharedTune>().expect("set");
            let held = SharedTune(Arc::clone(&shared.0));
            let mut set = lock(&held);
            assert!(set.is_tuned());
            set.reset_id("ai.nav.max_speed", TuneSource::Agent)
                .expect("reset");
        }
        world.run_system_once(apply_nav_dials).expect("apply");
        let restored = world.get::<NavAgent>(entity).expect("agent").max_speed;
        assert_eq!(restored.to_bits(), NavAgent::default().max_speed.to_bits());
    }
}
