// SPDX-License-Identifier: MPL-2.0
// Original code (spec 55 § 11.6).

//! Which solver every garment runs on (spec 55 § 11.6): the authored choice, limited by the device, the
//! trained model, the camera distance, the number of characters, the time of the graphics device and
//! the particle budget.
//!
//! [`Levels::decide`] is a plain function of its inputs and of the state it left at the previous
//! step. It reads no clock and orders garments by distance and arrival, so the same inputs give the
//! same levels.

use regia_ecs::spawn_order::SpawnKey;
use regia_physics::cloth::garment::GarmentSolverChoice;
use regia_physics::cloth::lod::{LOD_HYSTERESIS, budget_cost};
use regia_physics::cloth::preview::GarmentLevel;

/// The device lacks compute shaders or a limit the learned solver needs, or there is no device.
pub const DEVICE_UNSUPPORTED: &str = "device_unsupported";
/// The garment names a trained model that did not load.
pub const MODEL_UNAVAILABLE: &str = "model_unavailable";
/// A material value of the garment is outside the range the model was trained on.
pub const OUTSIDE_MODEL_DOMAIN: &str = "garment_outside_model_domain";
/// The garment is too far from the camera.
pub const DISTANCE: &str = "distance";
/// Nearer characters use every learned place.
pub const CHARACTER_CAP: &str = "character_cap";
/// The learned garments took more time of the graphics device than allowed.
pub const GPU_BUDGET: &str = "gpu_budget";
/// Nearer cloth uses every particle of the budget.
pub const PARTICLE_BUDGET: &str = "particle_budget";
/// The authored or set solver changed.
pub const REQUESTED: &str = "requested";

/// Fixed steps a garment stays off the learned solver after the time budget took it down.
pub const BUDGET_COOLDOWN_STEPS: u32 = 30;
/// Fixed steps the average of the learned time covers.
const AVERAGE_STEPS: f32 = 8.0;
/// Fixed steps between two changes of effort, so that the average has seen the last one.
const EFFORT_HOLD_STEPS: u32 = 8;
/// Share of the time budget that learned garments may grow into again.
const REGROW_SHARE: f32 = 0.85;

/// What the controller reads of one garment at a fixed step.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LevelInput {
    /// Arrival order of the garment.
    pub key: SpawnKey,
    /// The character that wears the garment, which counts once against the character cap.
    pub character: u64,
    /// Distance to the camera in meters, 0 without a camera.
    pub distance: f32,
    /// The solver asked for.
    pub choice: GarmentSolverChoice,
    /// The highest level the present mesh LOD allows.
    pub lod_level: GarmentLevel,
    /// Whether the garment names a trained model.
    pub has_model: bool,
    /// Why the garment cannot run on the learned solver at all.
    pub blocked: Option<&'static str>,
    /// Distance beyond which `Auto` leaves the learned solver.
    pub learned_max_distance: f32,
    /// Distance beyond which XPBD stops.
    pub off_distance: f32,
    /// Particles of the garment.
    pub particles: usize,
    /// Fewest and most iterations of the learned solver.
    pub iterations: [u32; 2],
    /// Milliseconds one fixed step takes on the learned solver for each iteration.
    pub ms_per_iteration: f32,
}

/// The level of one garment and why.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LevelState {
    /// The level.
    pub level: GarmentLevel,
    /// Why the garment runs below the solver asked for, `None` when it does not.
    pub reason: Option<&'static str>,
    /// Iterations of the learned solver per substep.
    pub iterations: u32,
    /// The best level after a guard fault, and its reason. It holds until [`Self::clear_fault`].
    fault: Option<(GarmentLevel, &'static str)>,
    /// Fixed steps until the time budget lets the garment back.
    cooldown: u32,
    /// The time budget took the garment down.
    over_time: bool,
    /// Beyond the learned distance, with hysteresis.
    far: bool,
    /// Beyond the XPBD distance, with hysteresis.
    off: bool,
}

impl Default for LevelState {
    fn default() -> Self {
        Self {
            level: GarmentLevel::XpbdLod,
            reason: None,
            iterations: u32::MAX,
            fault: None,
            cooldown: 0,
            over_time: false,
            far: false,
            off: false,
        }
    }
}

impl LevelState {
    /// Records a guard fault: the garment now runs on `level` and does not go above it.
    pub fn note_fault(&mut self, level: GarmentLevel, reason: &'static str) {
        self.fault = Some((level, reason));
        self.level = level;
        self.reason = Some(reason);
    }

    /// Lets a garment that faulted try its solver again.
    pub fn clear_fault(&mut self) {
        self.fault = None;
    }
}

/// The limits of one fixed step.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LevelLimits {
    /// Most milliseconds of the graphics device for every learned garment together; 0 turns the
    /// learned solver off.
    pub max_gpu_ms: f32,
    /// Most characters on the learned solver.
    pub max_learned_characters: u32,
    /// Particle-substeps left for garments on XPBD.
    pub particles: usize,
}

/// A garment that changes level.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LevelChange {
    /// Index of the garment in the inputs.
    pub index: usize,
    /// The level it leaves.
    pub from: GarmentLevel,
    /// The level it enters.
    pub to: GarmentLevel,
    /// The limit that began to hold or, on the way up, that no longer holds.
    pub reason: &'static str,
}

/// The controller's state across garments.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Levels {
    /// Average time of the learned garments per fixed step in milliseconds.
    average_ms: f32,
    hold: u32,
    characters: u32,
}

/// `distance` as the ranking sees it: a garment that holds a place keeps it until another one is a tenth
/// nearer.
fn ranked(distance: f32, holds: bool) -> f32 {
    if holds {
        distance * (1.0 - LOD_HYSTERESIS)
    } else {
        distance
    }
}

/// Whether `distance` is beyond `limit`, changing only a tenth past it.
fn beyond(distance: f32, limit: f32, was: bool) -> bool {
    let edge = if was {
        limit * (1.0 - LOD_HYSTERESIS)
    } else {
        limit * (1.0 + LOD_HYSTERESIS)
    };
    distance > edge
}

/// The solver asked for, before any limit.
pub(super) fn wanted(input: &LevelInput) -> GarmentLevel {
    let choice = match input.choice {
        GarmentSolverChoice::Auto if input.has_model => GarmentLevel::LearnedGpu,
        GarmentSolverChoice::LearnedGpu => GarmentLevel::LearnedGpu,
        GarmentSolverChoice::Auto | GarmentSolverChoice::Xpbd => GarmentLevel::XpbdLod,
        GarmentSolverChoice::Skinned => GarmentLevel::Skinned,
    };
    if input.lod_level.index() > choice.index() {
        input.lod_level
    } else {
        choice
    }
}

impl Levels {
    /// Average time of the learned garments per fixed step in milliseconds.
    #[must_use]
    pub fn average_ms(&self) -> f32 {
        self.average_ms
    }

    /// Characters on the learned solver after the last [`Self::decide`].
    #[must_use]
    pub fn characters(&self) -> u32 {
        self.characters
    }

    /// Chooses the level of every garment for the next fixed step. `states` belongs to `inputs` by
    /// index. Garments that change level are appended to `changes`, in the order of the inputs.
    pub fn decide(
        &mut self,
        inputs: &[LevelInput],
        states: &mut [LevelState],
        limits: &LevelLimits,
        changes: &mut Vec<LevelChange>,
    ) {
        debug_assert_eq!(inputs.len(), states.len());
        let before: Vec<(GarmentLevel, Option<&'static str>)> =
            states.iter().map(|s| (s.level, s.reason)).collect();
        let mut next: Vec<(GarmentLevel, Option<&'static str>)> = inputs
            .iter()
            .zip(states.iter_mut())
            .map(|(input, state)| alone(input, state, limits))
            .collect();
        self.cap_characters(inputs, &before, limits, &mut next);
        self.fit_time(inputs, states, &before, limits, &mut next);
        fit_particles(inputs, &before, limits, &mut next);

        let mut learned: Vec<u64> = Vec::new();
        for (index, (state, (level, reason))) in states.iter_mut().zip(next).enumerate() {
            if level == GarmentLevel::LearnedGpu {
                learned.push(inputs[index].character);
            }
            let (from, was) = before[index];
            if level != from {
                changes.push(LevelChange {
                    index,
                    from,
                    to: level,
                    reason: if level.index() > from.index() { reason } else { was }.unwrap_or(REQUESTED),
                });
            }
            state.level = level;
            state.reason = reason;
        }
        learned.sort_unstable();
        learned.dedup();
        self.characters = u32::try_from(learned.len()).unwrap_or(u32::MAX);
    }

    /// Keeps the learned solver for the nearest characters.
    fn cap_characters(
        &self,
        inputs: &[LevelInput],
        before: &[(GarmentLevel, Option<&'static str>)],
        limits: &LevelLimits,
        next: &mut [(GarmentLevel, Option<&'static str>)],
    ) {
        // Nearest garment and earliest arrival of every character that wants a place.
        let mut characters: Vec<(f32, SpawnKey, u64)> = Vec::new();
        for (index, input) in inputs.iter().enumerate() {
            if next[index].0 != GarmentLevel::LearnedGpu {
                continue;
            }
            let distance = ranked(input.distance, before[index].0 == GarmentLevel::LearnedGpu);
            match characters.iter_mut().find(|c| c.2 == input.character) {
                Some(character) => {
                    character.0 = character.0.min(distance);
                    character.1 = character.1.min(input.key);
                }
                None => characters.push((distance, input.key, input.character)),
            }
        }
        let places = limits.max_learned_characters as usize;
        if characters.len() <= places {
            return;
        }
        characters.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        for &(_, _, character) in &characters[places..] {
            for (index, input) in inputs.iter().enumerate() {
                if input.character == character && next[index].0 == GarmentLevel::LearnedGpu {
                    next[index] = below_learned(input, before[index].0, CHARACTER_CAP);
                }
            }
        }
    }

    /// Fits the learned garments into the time budget: fewer iterations for the farthest one first,
    /// then the farthest one off the learned solver.
    fn fit_time(
        &mut self,
        inputs: &[LevelInput],
        states: &mut [LevelState],
        before: &[(GarmentLevel, Option<&'static str>)],
        limits: &LevelLimits,
        next: &mut [(GarmentLevel, Option<&'static str>)],
    ) {
        let cost = |index: usize, iterations: u32| inputs[index].ms_per_iteration * iterations as f32;
        // Garments already running, nearest first, then those that would join.
        let mut running: Vec<usize> = Vec::new();
        let mut joining: Vec<usize> = Vec::new();
        for (index, input) in inputs.iter().enumerate() {
            if next[index].0 != GarmentLevel::LearnedGpu {
                continue;
            }
            let [low, high] = input.iterations;
            states[index].iterations = states[index].iterations.clamp(low.min(high), high);
            if before[index].0 == GarmentLevel::LearnedGpu {
                running.push(index);
            } else {
                joining.push(index);
            }
        }
        let near = |a: &usize, b: &usize| {
            let (a, b) = (&inputs[*a], &inputs[*b]);
            a.distance.total_cmp(&b.distance).then(a.key.cmp(&b.key))
        };
        running.sort_by(near);
        joining.sort_by(near);

        let mut total: f32 = running.iter().map(|&i| cost(i, states[i].iterations)).sum();
        self.average_ms += (total - self.average_ms) * (2.0 / (AVERAGE_STEPS + 1.0));
        if running.is_empty() {
            self.average_ms = 0.0;
        }
        self.hold = self.hold.saturating_sub(1);
        let cap = limits.max_gpu_ms;
        if self.average_ms > cap && total > cap && self.hold == 0 {
            for &index in running.iter().rev() {
                while total > cap && states[index].iterations > inputs[index].iterations[0] {
                    total -= inputs[index].ms_per_iteration;
                    states[index].iterations -= 1;
                }
            }
            while total > cap {
                let Some(index) = running.pop() else {
                    break;
                };
                total -= cost(index, states[index].iterations);
                states[index].cooldown = BUDGET_COOLDOWN_STEPS;
                states[index].over_time = true;
                next[index] = below_learned(&inputs[index], before[index].0, GPU_BUDGET);
            }
            self.hold = EFFORT_HOLD_STEPS;
        } else if self.average_ms < cap * REGROW_SHARE
            && self.hold == 0
            && let Some(&index) = running.iter().find(|&&i| {
                states[i].iterations < inputs[i].iterations[1]
                    && total + inputs[i].ms_per_iteration <= cap * REGROW_SHARE
            })
        {
            states[index].iterations += 1;
            total += inputs[index].ms_per_iteration;
            self.hold = EFFORT_HOLD_STEPS;
        }
        for index in joining {
            let [low, high] = inputs[index].iterations;
            if states[index].over_time {
                states[index].iterations = low.min(high);
            }
            // Fewer iterations first, down to the least the garment allows.
            while total + cost(index, states[index].iterations) > cap && states[index].iterations > low {
                states[index].iterations -= 1;
            }
            let needed = cost(index, states[index].iterations);
            if total + needed > cap {
                next[index] = below_learned(&inputs[index], before[index].0, GPU_BUDGET);
            } else {
                total += needed;
                states[index].over_time = false;
            }
        }
    }
}

/// The level of one garment without looking at the others.
fn alone(
    input: &LevelInput,
    state: &mut LevelState,
    limits: &LevelLimits,
) -> (GarmentLevel, Option<&'static str>) {
    state.far = beyond(input.distance, input.learned_max_distance, state.far);
    state.off = beyond(input.distance, input.off_distance, state.off);
    state.cooldown = state.cooldown.saturating_sub(1);
    let mut level = wanted(input);
    let mut reason = None;
    if let Some((highest, why)) = state.fault
        && highest.index() > level.index()
    {
        level = highest;
        reason = Some(why);
    }
    if level == GarmentLevel::LearnedGpu {
        // A garment that asks for the learned solver by name keeps it at any distance.
        let far = state.far && input.choice == GarmentSolverChoice::Auto;
        let limit = input
            .blocked
            .or_else(|| far.then_some(DISTANCE))
            .or_else(|| (limits.max_gpu_ms <= 0.0 || state.cooldown > 0).then_some(GPU_BUDGET));
        if limit.is_some() {
            level = GarmentLevel::XpbdLod;
            reason = limit;
        }
    }
    if level == GarmentLevel::XpbdLod && state.off {
        return (GarmentLevel::Skinned, Some(DISTANCE));
    }
    (level, reason)
}

/// Where a garment goes that loses its place on the learned solver.
fn below_learned(
    input: &LevelInput,
    before: GarmentLevel,
    reason: &'static str,
) -> (GarmentLevel, Option<&'static str>) {
    if beyond(
        input.distance,
        input.off_distance,
        before == GarmentLevel::Skinned,
    ) {
        (GarmentLevel::Skinned, Some(DISTANCE))
    } else {
        (GarmentLevel::XpbdLod, Some(reason))
    }
}

/// Keeps XPBD for the nearest garments whose particles fit.
fn fit_particles(
    inputs: &[LevelInput],
    before: &[(GarmentLevel, Option<&'static str>)],
    limits: &LevelLimits,
    next: &mut [(GarmentLevel, Option<&'static str>)],
) {
    let mut order: Vec<usize> = (0..inputs.len())
        .filter(|&i| next[i].0 == GarmentLevel::XpbdLod)
        .collect();
    let mut total: usize = order.iter().map(|&i| budget_cost(inputs[i].particles, 0)).sum();
    if total <= limits.particles {
        return;
    }
    let distance = |i: usize| ranked(inputs[i].distance, before[i].0 != GarmentLevel::Skinned);
    order.sort_by(|&a, &b| {
        distance(a)
            .total_cmp(&distance(b))
            .then(inputs[a].key.cmp(&inputs[b].key))
    });
    while total > limits.particles {
        let Some(index) = order.pop() else {
            return;
        };
        total -= budget_cost(inputs[index].particles, 0);
        next[index] = (GarmentLevel::Skinned, Some(PARTICLE_BUDGET));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMITS: LevelLimits = LevelLimits {
        max_gpu_ms: 2.0,
        max_learned_characters: 8,
        particles: 8_192,
    };

    fn garment(index: u32, distance: f32) -> LevelInput {
        LevelInput {
            key: (u64::from(index), index, u64::from(index)),
            character: u64::from(index),
            distance,
            choice: GarmentSolverChoice::Auto,
            lod_level: GarmentLevel::LearnedGpu,
            has_model: true,
            blocked: None,
            learned_max_distance: 15.0,
            off_distance: 60.0,
            particles: 1_000,
            iterations: [5, 10],
            ms_per_iteration: 0.01,
        }
    }

    struct Rig {
        inputs: Vec<LevelInput>,
        states: Vec<LevelState>,
        levels: Levels,
        changes: Vec<LevelChange>,
    }

    impl Rig {
        fn new(inputs: Vec<LevelInput>) -> Self {
            Self {
                states: vec![LevelState::default(); inputs.len()],
                inputs,
                levels: Levels::default(),
                changes: Vec::new(),
            }
        }

        fn run(&mut self, limits: &LevelLimits, steps: usize) {
            for _ in 0..steps {
                self.levels
                    .decide(&self.inputs, &mut self.states, limits, &mut self.changes);
            }
        }

        fn now(&self) -> Vec<(GarmentLevel, Option<&'static str>)> {
            self.states.iter().map(|s| (s.level, s.reason)).collect()
        }
    }

    use GarmentLevel::{LearnedGpu, Skinned, XpbdLod};

    #[test]
    fn auto_uses_the_model_when_there_is_one() {
        let plain = LevelInput {
            has_model: false,
            ..garment(1, 1.0)
        };
        let mut rig = Rig::new(vec![garment(0, 1.0), plain]);
        rig.run(&LIMITS, 1);
        assert_eq!(rig.now(), [(LearnedGpu, None), (XpbdLod, None)]);
        assert_eq!(rig.levels.characters(), 1);
    }

    #[test]
    fn a_blocked_garment_says_why() {
        let blocked = LevelInput {
            blocked: Some(DEVICE_UNSUPPORTED),
            ..garment(0, 1.0)
        };
        let mut rig = Rig::new(vec![blocked]);
        rig.run(&LIMITS, 1);
        assert_eq!(rig.now(), [(XpbdLod, Some(DEVICE_UNSUPPORTED))]);
    }

    #[test]
    fn distance_changes_level_a_tenth_past_the_limit() {
        let mut rig = Rig::new(vec![garment(0, 1.0)]);
        rig.run(&LIMITS, 1);
        for (distance, expected) in [
            (16.4, LearnedGpu),
            (16.6, XpbdLod),
            (13.6, XpbdLod),
            (13.4, LearnedGpu),
            (66.5, Skinned),
            (54.5, Skinned),
            (53.5, XpbdLod),
        ] {
            rig.inputs[0].distance = distance;
            rig.run(&LIMITS, 1);
            assert_eq!(rig.states[0].level, expected, "at {distance} m");
        }
        let reasons: Vec<_> = rig.changes.iter().skip(1).map(|c| c.reason).collect();
        assert_eq!(reasons, [DISTANCE; 4]);
    }

    #[test]
    fn a_named_learned_solver_ignores_the_distance_but_not_the_caps() {
        let named = LevelInput {
            choice: GarmentSolverChoice::LearnedGpu,
            ..garment(0, 40.0)
        };
        let mut rig = Rig::new(vec![named]);
        rig.run(&LIMITS, 1);
        assert_eq!(rig.now(), [(LearnedGpu, None)]);
        let none = LevelLimits {
            max_learned_characters: 0,
            ..LIMITS
        };
        rig.run(&none, 1);
        assert_eq!(rig.now(), [(XpbdLod, Some(CHARACTER_CAP))]);
    }

    #[test]
    fn the_cap_counts_characters_and_keeps_the_nearest() {
        let coat = LevelInput {
            character: 0,
            ..garment(3, 9.0)
        };
        let mut rig = Rig::new(vec![garment(0, 2.0), garment(1, 3.0), garment(2, 4.0), coat]);
        let two = LevelLimits {
            max_learned_characters: 2,
            ..LIMITS
        };
        rig.run(&two, 1);
        assert_eq!(
            rig.now(),
            [
                (LearnedGpu, None),
                (LearnedGpu, None),
                (XpbdLod, Some(CHARACTER_CAP)),
                (LearnedGpu, None)
            ]
        );
        assert_eq!(rig.levels.characters(), 2);
        // A character slightly nearer does not take the place, a tenth nearer does.
        rig.inputs[2].distance = 2.9;
        rig.run(&two, 1);
        assert_eq!(rig.states[2].level, XpbdLod);
        rig.inputs[2].distance = 2.6;
        rig.run(&two, 1);
        assert_eq!(rig.states[2].level, LearnedGpu);
        assert_eq!(rig.states[1].level, XpbdLod);
    }

    #[test]
    fn too_much_time_takes_iterations_before_garments() {
        // Joins at 1.0 ms, then the measured cost doubles twice.
        let mut rig = Rig::new(vec![
            LevelInput {
                ms_per_iteration: 0.05,
                ..garment(0, 2.0)
            },
            LevelInput {
                ms_per_iteration: 0.05,
                ..garment(1, 8.0)
            },
        ]);
        rig.run(&LIMITS, 20);
        assert_eq!(rig.now(), [(LearnedGpu, None); 2]);
        assert_eq!(rig.states[1].iterations, 10);
        for input in &mut rig.inputs {
            input.ms_per_iteration = 0.13;
        }
        rig.run(&LIMITS, 20);
        assert_eq!(rig.now(), [(LearnedGpu, None); 2]);
        assert_eq!(rig.states[0].iterations, 10, "the nearest keeps its effort");
        assert_eq!(rig.states[1].iterations, 5);
        for input in &mut rig.inputs {
            input.ms_per_iteration = 0.3;
        }
        rig.run(&LIMITS, 20);
        assert_eq!(rig.now(), [(LearnedGpu, None), (XpbdLod, Some(GPU_BUDGET))]);
        // Cheap again: back after the cooldown, at the least effort, then growing.
        for input in &mut rig.inputs {
            input.ms_per_iteration = 0.01;
        }
        rig.run(&LIMITS, 5);
        assert_eq!(rig.states[1].level, XpbdLod, "still cooling down");
        rig.run(&LIMITS, 200);
        assert_eq!(rig.now(), [(LearnedGpu, None); 2]);
        assert_eq!(rig.states[1].iterations, 10);
    }

    #[test]
    fn a_zero_time_budget_turns_the_learned_solver_off() {
        let mut rig = Rig::new(vec![garment(0, 2.0)]);
        rig.run(
            &LevelLimits {
                max_gpu_ms: 0.0,
                ..LIMITS
            },
            3,
        );
        assert_eq!(rig.now(), [(XpbdLod, Some(GPU_BUDGET))]);
    }

    #[test]
    fn the_particle_budget_skins_the_farthest_garment() {
        let mut inputs = vec![garment(0, 9.0), garment(1, 2.0)];
        for input in &mut inputs {
            input.choice = GarmentSolverChoice::Xpbd;
        }
        let mut rig = Rig::new(inputs);
        let small = LevelLimits {
            particles: budget_cost(1_000, 0),
            ..LIMITS
        };
        rig.run(&small, 1);
        assert_eq!(rig.now(), [(Skinned, Some(PARTICLE_BUDGET)), (XpbdLod, None)]);
    }

    #[test]
    fn a_fault_holds_until_it_is_cleared() {
        let mut rig = Rig::new(vec![garment(0, 2.0), garment(1, 2.0)]);
        rig.run(&LIMITS, 1);
        rig.states[0].note_fault(XpbdLod, "nan_guard");
        rig.run(&LIMITS, 100);
        assert_eq!(rig.now(), [(XpbdLod, Some("nan_guard")), (LearnedGpu, None)]);
        rig.states[0].clear_fault();
        rig.run(&LIMITS, 1);
        assert_eq!(rig.now(), [(LearnedGpu, None); 2]);
    }

    #[test]
    fn a_coarse_lod_asks_for_less_and_gives_no_reason() {
        let coarse = LevelInput {
            lod_level: Skinned,
            ..garment(0, 2.0)
        };
        let mut rig = Rig::new(vec![coarse]);
        rig.run(&LIMITS, 1);
        assert_eq!(rig.now(), [(Skinned, None)]);
        assert_eq!(rig.changes[0].reason, REQUESTED);
    }
}
