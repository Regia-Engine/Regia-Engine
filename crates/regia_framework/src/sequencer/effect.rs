// SPDX-License-Identifier: MPL-2.0
//! Deterministic particle-effect tracks (`.seq.ron` v7, ADR-14432, ADR-14895).
//!
//! Each active [`super::EffectSection`] on a [`super::Channel::Effect`] track drives a
//! deterministic simulation stepped at a fixed interval (`1 / rate`, defaulting to the sequence's
//! `fps`), never on the wall clock. A section's random seed is pinned explicitly when
//! `EffectSection::seed != 0`, or derived deterministically from its track name and section path
//! ([`effective_seed`]), so duplicating a section yields a distinct seed.
//!
//! **Scrubbing and forward play.** At sequence time `t`, the section's simulation age is
//! `sim_time = offset + (t - start)` and its integer step index is
//! `floor(sim_time * rate + 1e-6)`. Forward play advancing monotonically from `current_step`
//! steps forward without resetting; any jump (scrub, seek, reverse play, loop wrap, or parameter
//! change) resets to step 0 and re-simulates with the same fixed step, so jumping to `t` from any
//! prior playhead position yields the exact same live particle count, particle state hash and
//! rendered frame as continuous forward play to `t`.
//!
//! **Re-simulation cap.** Interactive jumps cap re-simulation at [`MAX_RESIM_STEPS`] (600) steps,
//! simulating the trailing 600 steps when past the cap and marking [`EffectSectionStatus::capped`]
//! so the editor can show a marker while keeping repeated jumps to the same `t` identical.
//! External-clock render-out (`ClockSource::External` or [`SequenceEffects::force_uncapped`]) is
//! never capped.

use std::collections::{BTreeMap, BTreeSet};

use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_scene::{GlobalTransform, Transform};
use regia_vfx::format::{VfxParamValue, VfxSystemDef};
use regia_vfx::inputs::EffectInputState;
use regia_vfx::probe::{DeterministicEffectSim, ProbeSettings};
use regia_vfx::scene::{VfxLibrary, VfxScene};
use regia_vfx::sim::LodInput;

use super::asset::Sequence;
use super::player::{ClockSource, PlaybackStatus, SequenceIssue, SequencePlayer, SequencerSet};
use super::sample::{ChannelValue, EffectSample, SequenceLibrary};

/// Maximum fixed steps one interactive jump re-simulates (render-out is uncapped).
pub const MAX_RESIM_STEPS: u64 = 600;

/// What happens when the playhead leaves an effect section during forward play.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EffectStopMode {
    /// Clears the effect immediately outside sections (default).
    #[default]
    ClearImmediately,
    /// Stops emitting new particles while letting live particles finish their lifetimes.
    StopSpawning,
}

impl EffectStopMode {
    /// Lowercase protocol name (`clear` or `stop_spawning`).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::ClearImmediately => "clear",
            Self::StopSpawning => "stop_spawning",
        }
    }

    /// Parses [`Self::name`].
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "clear" => Some(Self::ClearImmediately),
            "stop_spawning" => Some(Self::StopSpawning),
            _ => None,
        }
    }
}

/// Deterministic random seed for an effect section: explicit `seed` when non-zero, otherwise an
/// FNV-1a 64-bit hash of the section's track name and tree path (always non-zero).
#[must_use]
pub fn effective_seed(path: &[usize], track: &str, explicit_seed: u64) -> u64 {
    if explicit_seed != 0 {
        return explicit_seed;
    }
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut h = OFFSET;
    for &b in track.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(PRIME);
    }
    h ^= 0xff;
    h = h.wrapping_mul(PRIME);
    for &index in path {
        for b in (index as u64).to_le_bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(PRIME);
        }
    }
    h | 1
}

/// Parameters for one deterministic effect evaluation pass ([`SequenceEffects::evaluate`]).
pub struct EffectEvalParams<'a> {
    /// The player entity owning this evaluation state.
    pub player: Entity,
    /// Sequence being evaluated.
    pub sequence: &'a Sequence,
    /// Sub-sequence library (`None` when the sequence has no sub-sequences).
    pub library: Option<&'a SequenceLibrary>,
    /// Sequence time in seconds.
    pub time: f64,
    /// Fixed simulation step rate in Hz (clamped to `1..=240`, defaulting to `30`).
    pub rate: f32,
    /// Disables the [`MAX_RESIM_STEPS`] cap (set for render-out / external clock).
    pub uncapped: bool,
    /// Deactivation policy when the playhead leaves a section.
    pub stop_mode: EffectStopMode,
}

/// Deterministic evaluation status of one effect section at the player's current time.
#[derive(Clone, Debug, PartialEq)]
pub struct EffectSectionStatus {
    /// The section's place in the sequence tree: `[track, section]` pairs.
    pub path: Vec<usize>,
    /// Name of the effect track.
    pub track: String,
    /// Optional bound entity target name (after sub-sequence renames).
    pub target: Option<String>,
    /// Effect library name or `.vfx.ron` path.
    pub effect: String,
    /// `true` while the playhead is inside the section (or tailing out under `StopSpawning`).
    pub active: bool,
    /// Section simulation time in seconds (`offset + (time - start)`).
    pub sim_time: f64,
    /// Current simulated age of the effect instance in seconds.
    pub age: f32,
    /// Integer fixed step reached.
    pub step: u64,
    /// Effective deterministic seed in use.
    pub seed: u64,
    /// Exact live particle count at this step.
    pub live_particles: u32,
    /// `true` when interactive re-simulation hit [`MAX_RESIM_STEPS`].
    pub capped: bool,
    /// Deterministic FNV-1a 64-bit hash of all live particles' states.
    pub state_hash: u64,
    /// Total full re-simulations performed on this section (scrubs / jumps).
    pub resims: u64,
    /// Active stop policy.
    pub stop_mode: EffectStopMode,
    /// Error code if the effect asset could not be resolved (`unknown_effect`).
    pub error: Option<String>,
}

/// Fingerprint of the section inputs that invalidate incremental stepping and force a re-sim.
#[derive(Clone, Debug, PartialEq)]
struct EffectConfigKey {
    effect: String,
    seed: u64,
    rate_bits: u32,
    float_params: BTreeMap<String, u32>,
    color_params: BTreeMap<String, [u32; 4]>,
}

impl EffectConfigKey {
    fn from_sample(sample: &EffectSample<'_>, seed: u64, rate: f32) -> Self {
        let float_params = sample
            .float_params
            .iter()
            .map(|(k, v)| (k.clone(), v.to_bits()))
            .collect();
        let color_params = sample
            .color_params
            .iter()
            .map(|(k, c)| (k.clone(), c.map(f32::to_bits)))
            .collect();
        Self {
            effect: sample.effect.to_string(),
            seed,
            rate_bits: rate.to_bits(),
            float_params,
            color_params,
        }
    }
}

struct RunningEffect {
    config: EffectConfigKey,
    sim: DeterministicEffectSim,
    /// Last resolved definition (used for software preview rendering without extra lookup).
    last_def: VfxSystemDef,
    /// The fixed step index corresponding to the current `sim` state.
    current_step: u64,
    /// Sequence time of the last evaluation (for tail stepping and reverse detection).
    last_seq_time: f64,
    /// Whether this section is currently in the post-end `StopSpawning` tail phase.
    stopping: bool,
    /// Synced instance id in [`VfxScene`], if spawned.
    scene_id: Option<u64>,
    status: EffectSectionStatus,
}

#[derive(Default)]
struct PlayerEffects {
    running: BTreeMap<Vec<usize>, RunningEffect>,
}

/// Deterministic particle-effect driver for every [`SequencePlayer`] (ADR-14895).
///
/// Installed by [`super::SequencerPlugin`]. Also callable directly from editor preview and tests
/// via [`Self::evaluate`].
#[derive(Resource, Default)]
pub struct SequenceEffects {
    /// Deactivation policy when leaving a section during forward play.
    pub stop_mode: EffectStopMode,
    /// Disables the [`MAX_RESIM_STEPS`] cap even under `ClockSource::Gameplay`.
    pub force_uncapped: bool,
    players: BTreeMap<Entity, PlayerEffects>,
}

impl SequenceEffects {
    /// Current status of every tracked effect section of `player`, in path order.
    #[must_use]
    pub fn sections(&self, player: Entity) -> Vec<EffectSectionStatus> {
        self.players
            .get(&player)
            .map(|p| p.running.values().map(|r| r.status.clone()).collect())
            .unwrap_or_default()
    }

    /// `true` when no player currently tracks any effect section.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.players.values().all(|p| p.running.is_empty())
    }

    /// Clears all tracked effect state for `player`, removing any synced [`VfxScene`] instances.
    pub fn clear_player(&mut self, player: Entity, scene: Option<&mut VfxScene>) {
        if let Some(entry) = self.players.remove(&player)
            && let Some(scene) = scene
        {
            for r in entry.running.into_values() {
                if let Some(id) = r.scene_id {
                    scene.remove(id);
                }
            }
        }
    }

    /// Deterministically renders the current simulated particles of section `path` on `player`
    /// into an RGBA8 buffer from camera `(eye, target, fov_y)`.
    #[must_use]
    pub fn render_section_rgba(
        &self,
        player: Entity,
        path: &[usize],
        size: (u32, u32),
        eye: Vec3,
        target: Vec3,
        fov_y: f32,
    ) -> Option<Vec<u8>> {
        let running = self.players.get(&player)?.running.get(path)?;
        Some(
            running
                .sim
                .render_rgba(&running.last_def, size.0, size.1, eye, target, fov_y),
        )
    }

    /// Evaluates every active effect section of `params.sequence` at `params.time`, updating this
    /// resource's deterministic simulators and optionally syncing externally-driven instances into
    /// `scene`.
    pub fn evaluate(
        &mut self,
        params: &EffectEvalParams<'_>,
        resolve_def: impl Fn(&str) -> Option<VfxSystemDef>,
        resolve_pose: impl Fn(Option<&str>) -> (Vec3, Vec3),
        mut scene: Option<&mut VfxScene>,
    ) -> Vec<EffectSectionStatus> {
        let _span = tracing::info_span!(
            target: "regia_framework",
            "seq_effects_evaluate",
            time = params.time,
            uncapped = params.uncapped
        )
        .entered();
        let rate = if params.rate.is_finite() && params.rate >= 1.0 {
            params.rate.min(240.0)
        } else {
            30.0
        };
        let dt = 1.0 / rate;
        let frame = match params.library {
            Some(lib) => params.sequence.sample_with(params.time, lib),
            None => params.sequence.sample(params.time),
        };
        let entry = self.players.entry(params.player).or_default();
        let mut active_paths: BTreeSet<Vec<usize>> = BTreeSet::new();
        let mut out = Vec::with_capacity(frame.effects.len());

        for sample in &frame.effects {
            active_paths.insert(sample.path.clone());
            let seed = effective_seed(&sample.path, sample.track, sample.seed);
            let target_step = step_index(sample.sim_time, rate);
            let config = EffectConfigKey::from_sample(sample, seed, rate);
            let (origin, forward) = resolve_pose(sample.target);
            let Some(base_def) = resolve_def(sample.effect) else {
                if let Some(old) = entry.running.remove(&sample.path)
                    && let Some(id) = old.scene_id
                    && let Some(s) = scene.as_deref_mut()
                {
                    s.remove(id);
                }
                out.push(EffectSectionStatus {
                    path: sample.path.clone(),
                    track: sample.track.to_string(),
                    target: sample.target.map(str::to_string),
                    effect: sample.effect.to_string(),
                    active: false,
                    sim_time: sample.sim_time,
                    age: 0.0,
                    step: 0,
                    seed,
                    live_particles: 0,
                    capped: false,
                    state_hash: 0,
                    resims: 0,
                    stop_mode: params.stop_mode,
                    error: Some("unknown_effect".to_string()),
                });
                continue;
            };
            let seq_time_bias = params.time - sample.sim_time;
            let settings = ProbeSettings {
                dt,
                seed,
                ..ProbeSettings::default()
            };

            let can_step_forward = entry.running.get(&sample.path).is_some_and(|r| {
                !r.stopping
                    && !(params.uncapped && r.status.capped)
                    && r.config == config
                    && target_step >= r.current_step
                    && target_step - r.current_step <= 2
                    && params.time + 1.0e-6 >= r.last_seq_time
            });

            if can_step_forward && let Some(running) = entry.running.get_mut(&sample.path) {
                let delta_steps = target_step - running.current_step;
                for s in 0..delta_steps {
                    let step_num = running.current_step + s + 1;
                    let step_seq_t = seq_time_bias + step_num as f64 * f64::from(dt);
                    let resolved_def =
                        resolve_step_def(&base_def, sample, params.sequence, params.library, step_seq_t);
                    running.sim.step(&resolved_def, origin, forward);
                    running.last_def = resolved_def;
                    if let Some(id) = running.scene_id
                        && let Some(sc) = scene.as_deref_mut()
                    {
                        if let Some(inst) = sc.instance_mut(id) {
                            inst.set_transform(origin, forward, dt);
                        }
                        let _ = sc.step_instance(id, dt, &LodInput { camera_pos: origin }, u32::MAX);
                    }
                }
                running.current_step = target_step;
                running.last_seq_time = params.time;
                update_status(
                    running,
                    sample,
                    target_step,
                    running.status.capped,
                    params.stop_mode,
                );
                out.push(running.status.clone());
            } else {
                let prev_resims = entry.running.get(&sample.path).map_or(0, |r| r.status.resims);
                if let Some(old) = entry.running.remove(&sample.path)
                    && let Some(id) = old.scene_id
                    && let Some(sc) = scene.as_deref_mut()
                {
                    sc.remove(id);
                }
                let capped = !params.uncapped && target_step > MAX_RESIM_STEPS;
                let sim_steps = if capped { MAX_RESIM_STEPS } else { target_step };
                let start_step = target_step - sim_steps;
                let mut sim = DeterministicEffectSim::new(&base_def, settings, origin, forward);
                let mut last_def = base_def.clone();
                let scene_id = scene.as_deref_mut().and_then(|sc| {
                    let id = sc.spawn(base_def.name.as_str(), origin, forward, seed)?;
                    if let Some(inst) = sc.instance_mut(id) {
                        inst.set_externally_driven(true);
                    }
                    Some(id)
                });
                for i in 0..sim_steps {
                    let step_num = start_step + i + 1;
                    let step_seq_t = seq_time_bias + step_num as f64 * f64::from(dt);
                    let resolved_def =
                        resolve_step_def(&base_def, sample, params.sequence, params.library, step_seq_t);
                    sim.step(&resolved_def, origin, forward);
                    last_def = resolved_def;
                    if let Some(id) = scene_id
                        && let Some(sc) = scene.as_deref_mut()
                    {
                        if let Some(inst) = sc.instance_mut(id) {
                            inst.set_transform(origin, forward, dt);
                        }
                        let _ = sc.step_instance(id, dt, &LodInput { camera_pos: origin }, u32::MAX);
                    }
                }
                let status = EffectSectionStatus {
                    path: sample.path.clone(),
                    track: sample.track.to_string(),
                    target: sample.target.map(str::to_string),
                    effect: sample.effect.to_string(),
                    active: true,
                    sim_time: sample.sim_time,
                    age: sim.age(),
                    step: target_step,
                    seed,
                    live_particles: sim.live_particles(),
                    capped,
                    state_hash: sim.state_hash(),
                    resims: prev_resims.saturating_add(1),
                    stop_mode: params.stop_mode,
                    error: None,
                };
                out.push(status.clone());
                entry.running.insert(
                    sample.path.clone(),
                    RunningEffect {
                        config,
                        sim,
                        last_def,
                        current_step: target_step,
                        last_seq_time: params.time,
                        stopping: false,
                        scene_id,
                        status,
                    },
                );
            }
        }

        // Handle sections the playhead left.
        let inactive_paths: Vec<Vec<usize>> = entry
            .running
            .keys()
            .filter(|p| !active_paths.contains(*p))
            .cloned()
            .collect();
        for path in inactive_paths {
            let mut keep = false;
            if params.stop_mode == EffectStopMode::StopSpawning
                && let Some(running) = entry.running.get_mut(&path)
                && params.time >= running.last_seq_time
            {
                if !running.stopping {
                    running.stopping = true;
                    running.sim.stop_spawning();
                    if let Some(id) = running.scene_id
                        && let Some(sc) = scene.as_deref_mut()
                    {
                        sc.stop(id);
                    }
                }
                let tail_dt = (params.time - running.last_seq_time).max(0.0);
                let tail_steps = ((tail_dt * f64::from(rate)) + 1.0e-6).floor() as u64;
                let clamped_steps = if params.uncapped {
                    tail_steps
                } else {
                    tail_steps.min(MAX_RESIM_STEPS)
                };
                let (origin, forward) = resolve_pose(running.status.target.as_deref());
                for _ in 0..clamped_steps {
                    running.sim.step(&running.last_def, origin, forward);
                    if let Some(id) = running.scene_id
                        && let Some(sc) = scene.as_deref_mut()
                    {
                        let _ = sc.step_instance(id, dt, &LodInput { camera_pos: origin }, u32::MAX);
                    }
                    if running.sim.live_particles() == 0 {
                        break;
                    }
                }
                running.last_seq_time = params.time;
                running.status.age = running.sim.age();
                running.status.live_particles = running.sim.live_particles();
                running.status.state_hash = running.sim.state_hash();
                running.status.active = running.sim.live_particles() > 0;
                running.status.stop_mode = params.stop_mode;
                if running.sim.live_particles() > 0 {
                    out.push(running.status.clone());
                    keep = true;
                }
            }
            if !keep
                && let Some(removed) = entry.running.remove(&path)
                && let Some(id) = removed.scene_id
                && let Some(sc) = scene.as_deref_mut()
            {
                sc.remove(id);
            }
        }
        out
    }
}

fn update_status(
    running: &mut RunningEffect,
    sample: &EffectSample<'_>,
    step: u64,
    capped: bool,
    stop_mode: EffectStopMode,
) {
    running.status.active = true;
    running.status.sim_time = sample.sim_time;
    running.status.age = running.sim.age();
    running.status.step = step;
    running.status.live_particles = running.sim.live_particles();
    running.status.capped = capped;
    running.status.state_hash = running.sim.state_hash();
    running.status.stop_mode = stop_mode;
    running.status.error = None;
}

/// Converts simulation time (seconds) at fixed `rate` (Hz) into an integer step count.
#[must_use]
pub fn step_index(sim_time: f64, rate: f32) -> u64 {
    if !sim_time.is_finite() || sim_time <= 0.0 || !rate.is_finite() || rate <= 0.0 {
        return 0;
    }
    ((sim_time * f64::from(rate)) + 1.0e-6).floor().max(0.0) as u64
}

/// Resolves an effect asset name or `.vfx.ron` path in `library`.
#[must_use]
pub fn resolve_vfx_def<'a>(library: &'a VfxLibrary, name: &str) -> Option<&'a VfxSystemDef> {
    if let Some(idx) = library.index(name) {
        return Some(library.def(idx));
    }
    let stem = name
        .rsplit('/')
        .next()
        .unwrap_or(name)
        .strip_suffix(".vfx.ron")
        .unwrap_or(name);
    library.index(stem).map(|idx| library.def(idx))
}

/// Combines section-level parameter overrides with any keyed sequence tracks targeting this
/// effect binding's `vfx.param.<name>` or `param.<name>` at `step_seq_time`.
fn resolve_step_def(
    base_def: &VfxSystemDef,
    sample: &EffectSample<'_>,
    sequence: &Sequence,
    library: Option<&SequenceLibrary>,
    step_seq_time: f64,
) -> VfxSystemDef {
    let mut floats = sample.float_params.clone();
    let mut colors = sample.color_params.clone();
    if let Some(target) = sample.target {
        let step_frame = match library {
            Some(lib) => sequence.sample_with(step_seq_time, lib),
            None => sequence.sample(step_seq_time),
        };
        for v in &step_frame.values {
            if v.target != target {
                continue;
            }
            let param = v
                .property
                .strip_prefix("vfx.param.")
                .or_else(|| v.property.strip_prefix("param."));
            let Some(param) = param else {
                continue;
            };
            match v.value {
                ChannelValue::Float(val) => {
                    floats.insert(param.to_string(), val);
                }
                ChannelValue::Vec3(rgb) => {
                    colors.insert(param.to_string(), [rgb[0], rgb[1], rgb[2], 1.0]);
                }
                ChannelValue::Bool(_) => {}
            }
        }
    }
    // Unknown names and kind mismatches are ignored: the track does not change that input.
    let mut state = EffectInputState::from_def(base_def);
    for (name, value) in &floats {
        let _ = state.set_runtime(name, VfxParamValue::Float(*value));
    }
    for (name, color) in &colors {
        let _ = state.set_runtime(name, VfxParamValue::Color(*color));
    }
    state.apply_to_def(base_def)
}

/// Returns `true` when any player has effect sections or tracked effect state to clean up.
fn effects_wanted(players: Query<&SequencePlayer>, effects: Res<SequenceEffects>) -> bool {
    !effects.is_empty() || players.iter().any(SequencePlayer::has_effect_sections)
}

/// Synchronizes all active [`SequencePlayer`]s' effect sections with [`SequenceEffects`] and
/// [`VfxScene`] (runs in `PostUpdate` after [`SequencerSet::Apply`] and the transform propagation,
/// so a bound effect sits where its entity is on this frame).
fn sync_effects(
    mut effects: ResMut<SequenceEffects>,
    mut scene: Option<ResMut<VfxScene>>,
    mut players: Query<(Entity, &mut SequencePlayer)>,
    transforms: Query<(&Transform, Option<&GlobalTransform>)>,
) {
    let _span = tracing::info_span!(target: "regia_framework", "seq_effects_sync").entered();
    let mut live_players = BTreeSet::new();
    let stop_mode = effects.stop_mode;
    let force_uncapped = effects.force_uncapped;

    for (entity, mut player) in &mut players {
        live_players.insert(entity);
        let active = matches!(
            player.status(),
            PlaybackStatus::Playing | PlaybackStatus::Paused | PlaybackStatus::Finished
        );
        if !active || !player.has_effect_sections() {
            effects.clear_player(entity, scene.as_deref_mut());
            continue;
        }
        let Some(scene_ref) = scene.as_deref_mut() else {
            continue;
        };
        let time = player.time();
        let rate = player.sequence().fps;
        let uncapped = force_uncapped || player.clock == ClockSource::External;
        let target_map = player.target_entities().clone();
        let resolve_pose = |target: Option<&str>| -> (Vec3, Vec3) {
            let Some(name) = target else {
                return (Vec3::ZERO, Vec3::Z);
            };
            let Some(&e) = target_map.get(name) else {
                return (Vec3::ZERO, Vec3::Z);
            };
            if let Ok((tf, global)) = transforms.get(e) {
                if let Some(g) = global {
                    let (_, rot, pos) = g.0.to_scale_rotation_translation();
                    return (pos, rot * Vec3::Z);
                }
                return (tf.translation, tf.rotation * Vec3::Z);
            }
            (Vec3::ZERO, Vec3::Z)
        };
        let sequence = player.sequence().clone();
        // The library the player's other tracks play from: the resource may hold other content.
        let library = player.library();
        let frame = match library {
            Some(lib) => sequence.sample_with(time, lib),
            None => sequence.sample(time),
        };
        // Snapshot only the definitions referenced by currently active effect sections.
        let mut active_defs: BTreeMap<String, VfxSystemDef> = BTreeMap::new();
        for s in &frame.effects {
            if !active_defs.contains_key(s.effect)
                && let Some(def) = resolve_vfx_def(scene_ref.library(), s.effect)
            {
                active_defs.insert(s.effect.to_string(), def.clone());
            }
        }
        let eval_params = EffectEvalParams {
            player: entity,
            sequence: &sequence,
            library,
            time,
            rate,
            uncapped,
            stop_mode,
        };
        let statuses = effects.evaluate(
            &eval_params,
            |name| active_defs.get(name).cloned(),
            resolve_pose,
            Some(scene_ref),
        );
        for st in statuses {
            if st.error.as_deref() == Some("unknown_effect") {
                player.report(SequenceIssue::UnknownEffect {
                    track: st.track,
                    effect: st.effect,
                });
            }
        }
    }

    let stale: Vec<Entity> = effects
        .players
        .keys()
        .copied()
        .filter(|e| !live_players.contains(e))
        .collect();
    for entity in stale {
        effects.clear_player(entity, scene.as_deref_mut());
    }
}

/// Installs [`SequenceEffects`] and [`sync_effects`] (`PostUpdate`, after [`SequencerSet::Apply`] and
/// [`PostUpdateSet::TransformPropagate`]).
pub(crate) fn install(app: &mut App) {
    app.init_resource::<SequenceEffects>();
    app.add_systems(
        PostUpdate,
        sync_effects
            .after(SequencerSet::Apply)
            .after(PostUpdateSet::TransformPropagate)
            .run_if(effects_wanted),
    );
}
