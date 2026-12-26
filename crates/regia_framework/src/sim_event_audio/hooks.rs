// SPDX-License-Identifier: MPL-2.0
//! Simulation-event sound hooks (ADR-15931): air wakes past fast bodies, ambient creature
//! startle responses, shock-shake arrivals, and plant limb-bend creaks.

use std::collections::BTreeSet;

use regia_app::FixedTime;
use regia_audio::sim_sounds::{
    ShockSoundKind, SimCuePlayRequest, SimEventAudioBank, SimEventKind, SimEventRecord, play_sim_cue,
};
use regia_audio::{Audio, AudioListener, CueAssets, MUTE_DB, RolloffCurve, SoundAssets, cue_event_seed};
use regia_core::math::wake::{WakeBody, WakeShape};
use regia_core::math::{Vec3, det_ln_f64};
use regia_ecs::ecs::system::SystemParam;
use regia_ecs::prelude::*;
use regia_physics::Velocity;
use regia_render::foliage_dynamics::{FoliageBendSample, FoliageDynamicsRuntime};
use regia_scene::wind_field::{WindAutoSources, WindSourceKind};
use regia_scene::{GlobalTransform, Transform};
use serde::{Deserialize, Serialize};

use crate::bird::{Bird, BirdPhase, Trigger, TriggerCause, perch_centre};
use crate::camera_body::CameraBody;
use crate::camera_body::proximity::closing_speed;
use crate::shock_shake::{ShockArrived, ShockWaveKind};

use super::SimEventAudioState;
use super::emitters::{fixed_dt_secs, world_position};

/// Natural logarithm of 10 for deterministic `log10` via `det_ln_f64`.
const LN_10: f64 = std::f64::consts::LN_10;

/// Fast-moving body that emits an air-wake sound cue when its wake front sweeps past a listener.
#[derive(Component, Clone, Debug, PartialEq)]
pub struct AirWakeSource {
    /// Wake profile (radius, speed ramp, pulse width, reach; ADR-1502).
    pub wake: WakeShape,
    /// Optional explicit velocity (m/s). When `None`, uses `Velocity` or `Transform` delta.
    pub velocity_override: Option<Vec3>,
    /// Enables or disables wake cue emission for this body.
    pub enabled: bool,
}

impl Default for AirWakeSource {
    fn default() -> Self {
        Self {
            wake: WakeShape::default(),
            velocity_override: None,
            enabled: true,
        }
    }
}

/// Direct ECS message notifying the air-wake sound hook that a fast body swept air past a point.
#[derive(Message, Clone, Copy, Debug, PartialEq)]
pub struct AirWakeEvent {
    /// Stable identifier for per-body cooldown and deterministic seeding.
    pub source_id: u64,
    /// World position of the wake pass.
    pub position: Vec3,
    /// Body speed, m/s.
    pub speed_m_s: f32,
    /// Peak wake gust at the listener/probe, m/s.
    pub gust_m_s: f32,
}

/// What startled an ambient creature into fleeing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StartleCause {
    /// A stimulus came within `distance_m`.
    Proximity,
    /// A fast object closed within `alert_distance_m` at `>= closing_speed_m_s`.
    FastApproach,
    /// A loud sound exceeded `loudness_threshold_db` after inverse-distance attenuation.
    Loud,
    /// A passing body's air wake exceeded `gust_m_s`.
    Wake,
}

impl StartleCause {
    /// Lowercase wire name (`proximity`, `fast_approach`, `loud`, `wake`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Proximity => "proximity",
            Self::FastApproach => "fast_approach",
            Self::Loud => "loud",
            Self::Wake => "wake",
        }
    }
}

/// Loud or fast stimulus that can startle nearby ambient creatures.
#[derive(Message, Clone, Copy, Debug, PartialEq)]
pub struct StartleStimulus {
    /// Stable identifier of the stimulus source.
    pub source_id: u64,
    /// World position of the stimulus.
    pub position: Vec3,
    /// World velocity of the moving object (m/s; `Vec3::ZERO` for stationary sounds).
    pub velocity: Vec3,
    /// Acoustic source level at 1 m reference distance, dB (`MUTE_DB` for silent motion).
    pub loudness_db: f32,
    /// Optional hard reach cap, metres (`None` = evaluated purely by creature thresholds).
    pub max_range_m: Option<f32>,
}

/// Component turning any entity into a continuous loud or fast stimulus for nearby creatures.
#[derive(Component, Clone, Copy, Debug, PartialEq)]
pub struct StartleStimulator {
    /// Acoustic source level at 1 m reference distance, dB (`MUTE_DB` = motion-only).
    pub loudness_db: f32,
    /// Minimum speed to act as a motion stimulus, m/s.
    pub min_speed_m_s: f32,
    /// Optional velocity override (m/s) when the entity has no `Velocity` component.
    pub velocity_override: Option<Vec3>,
    /// Optional maximum reach, metres.
    pub max_range_m: Option<f32>,
    /// Enables or disables this stimulator.
    pub enabled: bool,
}

impl Default for StartleStimulator {
    fn default() -> Self {
        Self {
            loudness_db: MUTE_DB,
            min_speed_m_s: 8.0,
            velocity_override: None,
            max_range_m: None,
            enabled: true,
        }
    }
}

/// Current flee state of a [`StartleableCreature`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum CreatureStartleState {
    /// Calm / perched / grazing.
    #[default]
    Idle,
    /// Actively fleeing away from a startle stimulus.
    Fleeing {
        /// Unit horizontal/3D flee direction away from the stimulus.
        direction: Vec3,
        /// Forward flee speed, m/s.
        speed_m_s: f32,
        /// Vertical climb speed during flight/escape, m/s.
        climb_speed_m_s: f32,
        /// Elapsed flee time, seconds.
        elapsed_s: f32,
        /// What triggered the startle.
        cause: StartleCause,
        /// Fixed step on which the creature startled.
        triggered_step: u64,
    },
}

/// Ambient creature component that flees and plays a data-driven cue when startled by a loud or
/// fast object.
#[derive(Component, Clone, Debug, PartialEq)]
pub struct StartleableCreature {
    /// Creature kind used to look up per-kind cue defaults in [`SimEventAudioBank::startle`]
    /// (for example `"bird"`, `"deer"`).
    pub kind: String,
    /// Optional per-entity cue override; empty falls back to `SimEventAudioBank::startle`.
    pub flee_cue: String,
    /// Proximity startle radius for any object, metres.
    pub distance_m: f32,
    /// Range within which a fast closing object startles the creature, metres.
    pub alert_distance_m: f32,
    /// Closing speed threshold within `alert_distance_m`, m/s.
    pub closing_speed_m_s: f32,
    /// Minimum received loudness (`loudness_db - 20 log10(max(1, d))`) that startles, dB.
    pub loudness_threshold_db: f32,
    /// Minimum air-wake gust speed that startles, m/s.
    pub gust_m_s: f32,
    /// Escape speed while fleeing, m/s.
    pub flee_speed_m_s: f32,
    /// Upward climb speed while fleeing, m/s (for example `4.0` for birds, `0.0` for ground fauna).
    pub climb_speed_m_s: f32,
    /// Duration of the flee phase before returning to `Idle`, seconds.
    pub flee_duration_s: f32,
    /// Fixed steps before the creature can be startled again.
    pub cooldown_steps: u64,
    /// Deterministic seed for cue variation picking.
    pub seed: u64,
    /// Current state (`Idle` or `Fleeing`).
    pub state: CreatureStartleState,
}

impl Default for StartleableCreature {
    fn default() -> Self {
        Self {
            kind: "bird".into(),
            flee_cue: String::new(),
            distance_m: 18.0,
            alert_distance_m: 90.0,
            closing_speed_m_s: 12.0,
            loudness_threshold_db: -24.0,
            gust_m_s: 2.0,
            flee_speed_m_s: 12.0,
            climb_speed_m_s: 4.0,
            flee_duration_s: 4.0,
            cooldown_steps: 60,
            seed: 1,
            state: CreatureStartleState::Idle,
        }
    }
}

impl StartleableCreature {
    /// True while this creature is actively fleeing.
    #[must_use]
    pub fn is_fleeing(&self) -> bool {
        matches!(self.state, CreatureStartleState::Fleeing { .. })
    }
}

/// Emitted whenever a [`StartleableCreature`] or [`Bird`] is startled into fleeing.
#[derive(Message, Clone, Debug, PartialEq)]
pub struct CreatureStartled {
    /// Startled entity.
    pub entity: Entity,
    /// Fixed step on which the startle fired.
    pub step: u64,
    /// Creature kind label.
    pub kind: String,
    /// What startled the creature.
    pub cause: StartleCause,
    /// Creature position when startled.
    pub position: Vec3,
    /// Stimulus position when startled.
    pub stimulus_position: Vec3,
    /// Unit flee direction chosen away from the stimulus.
    pub flee_direction: Vec3,
    /// Cue name dispatched.
    pub cue: String,
    /// Whether an audible voice started on the mixer.
    pub started: bool,
}

/// Explicit plant limb-bend event message for custom or non-`FoliageDynamicsRuntime` plants.
#[derive(Message, Clone, Copy, Debug, PartialEq)]
pub struct LimbBendEvent {
    /// Stable plant identifier (for example `entity.to_bits()`).
    pub source_id: u64,
    /// Bone / limb index within the plant.
    pub bone: u16,
    /// World position of the bending joint.
    pub position: Vec3,
    /// Displayed bend angle magnitude, radians.
    pub bend_rad: f32,
    /// Rate of change of the bend angle, rad/s.
    pub bend_rate_rad_s: f32,
    /// Bending stress ratio (`σ / MOR`).
    pub stress_ratio: f32,
    /// Limb radius, metres.
    pub radius_m: f32,
}

/// Returns the received level in dB at `distance_m` from a source with `source_db` at 1 m using
/// inverse-distance spherical spreading (`source_db - 20 log10(max(1, d))`).
#[must_use]
pub fn attenuated_loudness_db(source_db: f32, distance_m: f32) -> f32 {
    if !source_db.is_finite() || source_db <= MUTE_DB || !distance_m.is_finite() {
        return MUTE_DB;
    }
    let d = f64::from(distance_m.max(1.0));
    let loss = 20.0 * (det_ln_f64(d) / LN_10);
    (f64::from(source_db) - loss).max(f64::from(MUTE_DB)) as f32
}

/// Evaluates whether `stimulus` startles a creature at `creature_pos` with the given thresholds.
#[must_use]
pub fn evaluate_startle_stimulus(
    creature_pos: Vec3,
    distance_m: f32,
    alert_distance_m: f32,
    closing_speed_m_s: f32,
    loudness_threshold_db: f32,
    stimulus: &StartleStimulus,
) -> Option<StartleCause> {
    let dist = creature_pos.distance(stimulus.position);
    if !dist.is_finite() {
        return None;
    }
    if stimulus.max_range_m.is_some_and(|cap| dist > cap) {
        return None;
    }
    if distance_m > 0.0 && dist <= distance_m {
        return Some(StartleCause::Proximity);
    }
    let closing = closing_speed(stimulus.position, stimulus.velocity, creature_pos);
    if alert_distance_m > 0.0
        && closing_speed_m_s > 0.0
        && dist <= alert_distance_m
        && closing >= closing_speed_m_s
    {
        return Some(StartleCause::FastApproach);
    }
    let received_db = attenuated_loudness_db(stimulus.loudness_db, dist);
    if received_db > MUTE_DB && received_db >= loudness_threshold_db {
        return Some(StartleCause::Loud);
    }
    None
}

type ListenerRow = (
    Entity,
    Option<&'static GlobalTransform>,
    Option<&'static Transform>,
);
type ListenerQuery<'w, 's> = Query<'w, 's, ListenerRow, With<AudioListener>>;
type AirWakeSourceRow = (
    Entity,
    &'static AirWakeSource,
    Option<&'static GlobalTransform>,
    Option<&'static Transform>,
    Option<&'static Velocity>,
);

/// Resolves the primary listener world position from [`Audio`], an [`AudioListener`] entity, or
/// the world origin.
fn primary_listener_position(audio: Option<&Audio>, listeners: &ListenerQuery<'_, '_>) -> Vec3 {
    if let Some((_, frame)) = audio.and_then(|a| a.listeners().first()) {
        return frame.position;
    }
    listeners
        .iter()
        .min_by_key(|(e, ..)| e.to_bits())
        .map_or(Vec3::ZERO, |(_, g, l)| world_position(g, l))
}

/// Shared audio resources for event hooks.
#[derive(SystemParam)]
pub struct HookAudioIo<'w> {
    bank: Res<'w, SimEventAudioBank>,
    audio: Option<ResMut<'w, Audio>>,
    cues: Option<Res<'w, CueAssets>>,
    sounds: Option<Res<'w, SoundAssets>>,
}

/// World inputs read by [`step_air_wake_sounds`].
#[derive(SystemParam)]
pub struct AirWakeInputs<'w, 's> {
    fixed: Option<Res<'w, FixedTime>>,
    camera_body: Option<Res<'w, CameraBody>>,
    wind_auto: Option<Res<'w, WindAutoSources>>,
    wake_events: MessageReader<'w, 's, AirWakeEvent>,
    sources: Query<'w, 's, AirWakeSourceRow>,
    listeners: ListenerQuery<'w, 's>,
}

/// `FixedUpdate` system: triggers data-driven air-wake sound cues when fast bodies (`CameraBody`,
/// [`AirWakeSource`], `WindAutoSources` vehicles, or [`AirWakeEvent`]) sweep air past a listener.
pub fn step_air_wake_sounds(
    mut inputs: AirWakeInputs<'_, '_>,
    mut io: HookAudioIo<'_>,
    mut state: ResMut<SimEventAudioState>,
) {
    let _span = tracing::debug_span!(target: "regia_framework", "sim_air_wake_sounds").entered();
    let cfg = io.bank.air_wake.clone();
    if !io.bank.enabled || !cfg.enabled {
        inputs.wake_events.read().for_each(drop);
        return;
    }
    let dt = fixed_dt_secs(inputs.fixed.as_deref());
    let step = state.step;
    let listener_pos = primary_listener_position(io.audio.as_deref(), &inputs.listeners);

    struct WakeCandidate {
        source_id: u64,
        position: Vec3,
        speed_m_s: f32,
        gust_m_s: f32,
        volume_db: f32,
        pitch: f32,
    }
    let mut candidates = Vec::new();

    // 1. Explicit AirWakeEvent messages.
    for event in inputs.wake_events.read() {
        if let Some(params) = cfg.evaluate(event.speed_m_s, event.gust_m_s) {
            candidates.push(WakeCandidate {
                source_id: event.source_id,
                position: event.position,
                speed_m_s: event.speed_m_s,
                gust_m_s: event.gust_m_s,
                volume_db: params.volume_db,
                pitch: params.pitch,
            });
        }
    }

    // 2. ADR-1502 CameraBody wake at the listener.
    if let Some(body_res) = inputs.camera_body.as_deref()
        && let Some(body) = body_res.state()
    {
        let speed = body.velocity.length();
        let sample = body_res.spec().wake.sample(&body, listener_pos);
        if sample.since_front_s >= 0.0
            && sample.since_front_s <= cfg.front_window_s
            && let Some(params) = cfg.evaluate(speed, sample.peak_m_s)
        {
            candidates.push(WakeCandidate {
                source_id: 0xCA3E_BA0D,
                position: body.position,
                speed_m_s: speed,
                gust_m_s: sample.peak_m_s,
                volume_db: params.volume_db,
                pitch: params.pitch,
            });
        }
    }

    // 3. Explicit AirWakeSource entities (sorted deterministically by entity bits).
    let mut source_entities: Vec<Entity> = inputs.sources.iter().map(|(e, ..)| e).collect();
    source_entities.sort_unstable_by_key(|e| e.to_bits());
    let alive: BTreeSet<Entity> = source_entities.iter().copied().collect();
    state.wake_prev_pos.retain(|e, _| alive.contains(e));

    for entity in source_entities {
        let Ok((_, src, global, local, velocity)) = inputs.sources.get(entity) else {
            continue;
        };
        if !src.enabled {
            continue;
        }
        let pos = world_position(global, local);
        let prev = state.wake_prev_pos.insert(entity, (pos, step));
        let vel = src
            .velocity_override
            .or_else(|| velocity.map(|v| v.linear))
            .unwrap_or_else(|| {
                prev.and_then(|(p, s)| {
                    (step > s && dt > 0.0).then(|| (pos - p) / ((step - s) as f32 * dt as f32))
                })
                .unwrap_or(Vec3::ZERO)
            });
        let speed = vel.length();
        let sample = src.wake.sample(
            &WakeBody {
                position: pos,
                velocity: vel,
            },
            listener_pos,
        );
        if sample.since_front_s >= 0.0
            && sample.since_front_s <= cfg.front_window_s
            && let Some(params) = cfg.evaluate(speed, sample.peak_m_s)
        {
            candidates.push(WakeCandidate {
                source_id: entity.to_bits(),
                position: pos,
                speed_m_s: speed,
                gust_m_s: sample.peak_m_s,
                volume_db: params.volume_db,
                pitch: params.pitch,
            });
        }
    }

    // 4. Automatic vehicle wind wakes offered by WindWakePlugin.
    if let Some(auto) = inputs.wind_auto.as_deref() {
        let default_wake = WakeShape::default();
        for inst in &auto.sources {
            if let WindSourceKind::Vehicle {
                velocity_m_per_s,
                frontal_area_m2,
            } = inst.source.kind
            {
                let pos = Vec3::from_array(inst.position);
                let speed = velocity_m_per_s.length();
                let mut wake = default_wake;
                wake.radius_m = (frontal_area_m2 / std::f32::consts::PI).sqrt().max(0.25);
                let sample = wake.sample(
                    &WakeBody {
                        position: pos,
                        velocity: velocity_m_per_s,
                    },
                    listener_pos,
                );
                if sample.since_front_s >= 0.0
                    && sample.since_front_s <= cfg.front_window_s
                    && let Some(params) = cfg.evaluate(speed, sample.peak_m_s)
                {
                    candidates.push(WakeCandidate {
                        source_id: inst.id,
                        position: pos,
                        speed_m_s: speed,
                        gust_m_s: sample.peak_m_s,
                        volume_db: params.volume_db,
                        pitch: params.pitch,
                    });
                }
            }
        }
    }

    // Loudest wakes first; deterministic tie-break on source_id.
    candidates.sort_unstable_by(|a, b| {
        b.volume_db
            .total_cmp(&a.volume_db)
            .then_with(|| a.source_id.cmp(&b.source_id))
    });

    let mut fired_now = 0u32;
    for c in candidates {
        if state
            .wake_cooldowns
            .get(&c.source_id)
            .is_some_and(|&last| step < last.saturating_add(cfg.cooldown_steps))
        {
            state.stats.cooled_down = state.stats.cooled_down.saturating_add(1);
            continue;
        }
        if fired_now >= cfg.max_per_step {
            state.stats.dropped_by_budget = state.stats.dropped_by_budget.saturating_add(1);
            continue;
        }
        state.wake_cooldowns.insert(c.source_id, step);
        fired_now += 1;
        state.stats.air_wake_cues = state.stats.air_wake_cues.saturating_add(1);

        let seed = cue_event_seed(c.source_id ^ 0xA1B0_1234, step);
        let started = if let Some(audio) = io.audio.as_deref_mut() {
            let req = SimCuePlayRequest {
                cue_or_sound: &cfg.cue,
                bus: &cfg.bus,
                position: Some(c.position),
                volume_db: c.volume_db,
                pitch: c.pitch,
                min_distance: cfg.min_distance_m,
                max_distance: cfg.max_distance_m,
                rolloff: RolloffCurve::Log { db_per_doubling: 6.0 },
                seed,
            };
            match play_sim_cue(audio, io.cues.as_deref(), io.sounds.as_deref(), &req) {
                Ok(out) => out.started,
                Err(error) => {
                    tracing::warn!(target: "regia_framework", "air wake cue failed: {error}");
                    false
                }
            }
        } else {
            false
        };

        state.record(SimEventRecord {
            kind: SimEventKind::AirWake,
            step,
            source_id: c.source_id,
            cue: cfg.cue.clone(),
            position: Some(c.position.to_array()),
            volume_db: c.volume_db,
            pitch: c.pitch,
            seed,
            started,
            detail: format!("speed={:.1}m/s gust={:.2}m/s", c.speed_m_s, c.gust_m_s),
        });
    }
    if state.wake_cooldowns.len() > 2048 {
        let cd = cfg.cooldown_steps;
        state
            .wake_cooldowns
            .retain(|_, &mut last| step < last.saturating_add(cd));
    }
}

/// `FixedUpdate` system: turns [`ShockArrived`] messages from [`crate::shock_shake::ShockShakePlugin`]
/// into data-driven shock sound cues on the exact arrival step, and emits a loud
/// [`StartleStimulus`] so nearby creatures react.
pub fn step_shock_shake_sounds(
    mut io: HookAudioIo<'_>,
    mut state: ResMut<SimEventAudioState>,
    mut arrived: MessageReader<ShockArrived>,
    mut stimuli: MessageWriter<StartleStimulus>,
) {
    let _span = tracing::debug_span!(target: "regia_framework", "sim_shock_shake_sounds").entered();
    let cfg = io.bank.shock_shake.clone();
    if !io.bank.enabled || !cfg.enabled {
        arrived.read().for_each(drop);
        return;
    }
    let step = state.step;
    for (idx, event) in arrived.read().enumerate() {
        let kind = match event.kind {
            ShockWaveKind::Blast => ShockSoundKind::Blast,
            ShockWaveKind::Seismic => ShockSoundKind::Seismic,
            ShockWaveKind::Airblast => ShockSoundKind::Airblast,
        };
        let cue = cfg.cue_for(kind);
        let params = cfg.evaluate(event.amplitude, event.distance_m);
        let position = if cfg.spatialize { event.position } else { None };
        let source_id = (event.blast_frame << 16) ^ ((kind as u64) << 8) ^ (idx as u64);
        let seed = cue_event_seed(source_id ^ 0x540C_4000, event.arrival_frame);

        let started = if let Some(audio) = io.audio.as_deref_mut() {
            let req = SimCuePlayRequest {
                cue_or_sound: cue,
                bus: &cfg.bus,
                position,
                volume_db: params.volume_db,
                pitch: params.pitch,
                min_distance: cfg.min_distance_m,
                max_distance: cfg.max_distance_m,
                rolloff: RolloffCurve::Log { db_per_doubling: 6.0 },
                seed,
            };
            match play_sim_cue(audio, io.cues.as_deref(), io.sounds.as_deref(), &req) {
                Ok(out) => out.started,
                Err(error) => {
                    tracing::warn!(target: "regia_framework", "shock shake cue failed: {error}");
                    false
                }
            }
        } else {
            false
        };

        state.stats.shock_cues = state.stats.shock_cues.saturating_add(1);
        state.record(SimEventRecord {
            kind: SimEventKind::ShockShake,
            step,
            source_id,
            cue: cue.to_owned(),
            position: position.map(|p| p.to_array()),
            volume_db: params.volume_db,
            pitch: params.pitch,
            seed,
            started,
            detail: format!(
                "wave={} dist={:.1}m amp={:.3}",
                kind.as_str(),
                event.distance_m,
                event.amplitude
            ),
        });

        // A blast arrival is also a loud startle stimulus for nearby ambient creatures.
        if let Some(pos) = event.position {
            stimuli.write(StartleStimulus {
                source_id,
                position: pos,
                velocity: Vec3::ZERO,
                loudness_db: (params.volume_db + 36.0).max(0.0),
                max_range_m: None,
            });
        }
    }
}

type StartleStimulatorRow = (
    Entity,
    &'static StartleStimulator,
    Option<&'static GlobalTransform>,
    Option<&'static Transform>,
    Option<&'static Velocity>,
);
type StartleCreatureRow = (
    Entity,
    &'static mut StartleableCreature,
    &'static mut Transform,
    Option<&'static GlobalTransform>,
);
type StartleQueries<'w, 's> = ParamSet<
    'w,
    's,
    (
        Query<'w, 's, StartleStimulatorRow>,
        Query<'w, 's, StartleCreatureRow>,
    ),
>;

/// World queries and stimulus readers for [`step_startle_events`].
#[derive(SystemParam)]
pub struct StartleWorld<'w, 's> {
    fixed: Option<Res<'w, FixedTime>>,
    camera_body: Option<Res<'w, CameraBody>>,
    stimulus_reader: MessageReader<'w, 's, StartleStimulus>,
    startled_writer: MessageWriter<'w, CreatureStartled>,
    queries: StartleQueries<'w, 's>,
    birds: Query<'w, 's, (Entity, &'static mut Bird)>,
}

/// `FixedUpdate` system: evaluates startle stimuli against [`StartleableCreature`]s and perched
/// ADR-1502 [`Bird`]s, advances fleeing creatures deterministically each step, emits
/// [`CreatureStartled`], and plays data-driven cues.
pub fn step_startle_events(
    mut world: StartleWorld<'_, '_>,
    mut io: HookAudioIo<'_>,
    mut state: ResMut<SimEventAudioState>,
) {
    let _span = tracing::debug_span!(target: "regia_framework", "sim_startle_events").entered();
    let dt = fixed_dt_secs(world.fixed.as_deref()) as f32;
    let step = state.step;
    let cfg = io.bank.startle.clone();
    let enabled = io.bank.enabled && cfg.enabled;

    // Collect all stimuli for this step in deterministic order.
    let mut stimuli: Vec<StartleStimulus> = world.stimulus_reader.read().copied().collect();

    let stim_query = world.queries.p0();
    let mut stim_entities: Vec<Entity> = stim_query.iter().map(|(e, ..)| e).collect();
    stim_entities.sort_unstable_by_key(|e| e.to_bits());
    for entity in stim_entities {
        let Ok((_, stim, global, local, velocity)) = stim_query.get(entity) else {
            continue;
        };
        if !stim.enabled {
            continue;
        }
        let pos = world_position(global, local);
        let vel = stim
            .velocity_override
            .or_else(|| velocity.map(|v| v.linear))
            .unwrap_or(Vec3::ZERO);
        if vel.length() >= stim.min_speed_m_s || stim.loudness_db > MUTE_DB {
            stimuli.push(StartleStimulus {
                source_id: entity.to_bits(),
                position: pos,
                velocity: vel,
                loudness_db: stim.loudness_db,
                max_range_m: stim.max_range_m,
            });
        }
    }

    if let Some(body_res) = world.camera_body.as_deref()
        && let Some(body) = body_res.state()
    {
        stimuli.push(StartleStimulus {
            source_id: 0xCA3E_BA0D,
            position: body.position,
            velocity: body.velocity,
            loudness_db: MUTE_DB,
            max_range_m: None,
        });
    }

    // 1. Evaluate and advance StartleableCreature entities in deterministic entity-bit order.
    let mut creature_entities: Vec<Entity> = world.queries.p1().iter().map(|(e, ..)| e).collect();
    creature_entities.sort_unstable_by_key(|e| e.to_bits());
    let alive_creatures: BTreeSet<Entity> = creature_entities.iter().copied().collect();
    state.startle_cooldowns.retain(|e, _| alive_creatures.contains(e));

    for entity in creature_entities {
        let mut creature_query = world.queries.p1();
        let Ok((_, mut creature, mut transform, global)) = creature_query.get_mut(entity) else {
            continue;
        };
        let pos = world_position(global, Some(&transform));

        // Advance fleeing motion deterministically on the fixed step.
        if let CreatureStartleState::Fleeing {
            direction,
            speed_m_s,
            climb_speed_m_s,
            ref mut elapsed_s,
            ..
        } = creature.state
        {
            let step_vel = direction * speed_m_s + Vec3::Y * climb_speed_m_s;
            transform.translation += step_vel * dt;
            *elapsed_s += dt;
            if *elapsed_s >= creature.flee_duration_s.max(0.0) {
                creature.state = CreatureStartleState::Idle;
            }
            continue;
        }

        if !enabled {
            continue;
        }
        let cd = if creature.cooldown_steps > 0 {
            creature.cooldown_steps
        } else {
            cfg.cooldown_steps
        };
        if state
            .startle_cooldowns
            .get(&entity)
            .is_some_and(|&last| step < last.saturating_add(cd))
        {
            continue;
        }

        // Check stimuli (explicit + stimulators + camera body), then wake gust from CameraBody.
        let mut hit: Option<(StartleCause, Vec3)> = None;
        for s in &stimuli {
            if let Some(cause) = evaluate_startle_stimulus(
                pos,
                creature.distance_m,
                creature.alert_distance_m,
                creature.closing_speed_m_s,
                creature.loudness_threshold_db,
                s,
            ) {
                hit = Some((cause, s.position));
                break;
            }
        }
        if hit.is_none()
            && creature.gust_m_s > 0.0
            && let Some(body_res) = world.camera_body.as_deref()
            && let Some(body) = body_res.state()
        {
            let w = body_res.spec().wake.sample(&body, pos);
            if w.since_front_s >= 0.0 && w.since_front_s < 1.0 && w.peak_m_s >= creature.gust_m_s {
                hit = Some((StartleCause::Wake, body.position));
            }
        }

        let Some((cause, stim_pos)) = hit else {
            continue;
        };
        let mut away = pos - stim_pos;
        away.y = 0.0;
        let flee_dir = if away.length_squared() > 1.0e-6 {
            away.normalize()
        } else {
            Vec3::X
        };
        let speed_m_s = creature.flee_speed_m_s.max(0.0);
        let climb_speed_m_s = creature.climb_speed_m_s;
        creature.state = CreatureStartleState::Fleeing {
            direction: flee_dir,
            speed_m_s,
            climb_speed_m_s,
            elapsed_s: dt,
            cause,
            triggered_step: step,
        };
        // Begin fleeing immediately on the trigger fixed step.
        transform.translation += (flee_dir * speed_m_s + Vec3::Y * climb_speed_m_s) * dt;
        state.startle_cooldowns.insert(entity, step);

        let cue = cfg.cue_for(&creature.kind, &creature.flee_cue).to_owned();
        let seed = cue_event_seed(entity.to_bits() ^ creature.seed ^ 0x57A8_71E0, step);
        let pitch = cfg.pitch_for_seed(seed);
        let started = if let Some(audio) = io.audio.as_deref_mut() {
            let req = SimCuePlayRequest {
                cue_or_sound: &cue,
                bus: &cfg.bus,
                position: Some(pos),
                volume_db: cfg.volume_db,
                pitch,
                min_distance: cfg.min_distance_m,
                max_distance: cfg.max_distance_m,
                rolloff: RolloffCurve::Log { db_per_doubling: 6.0 },
                seed,
            };
            match play_sim_cue(audio, io.cues.as_deref(), io.sounds.as_deref(), &req) {
                Ok(out) => out.started,
                Err(error) => {
                    tracing::warn!(target: "regia_framework", "startle cue failed: {error}");
                    false
                }
            }
        } else {
            false
        };

        state.stats.startle_cues = state.stats.startle_cues.saturating_add(1);
        state.record(SimEventRecord {
            kind: SimEventKind::Startle,
            step,
            source_id: entity.to_bits(),
            cue: cue.clone(),
            position: Some(pos.to_array()),
            volume_db: cfg.volume_db,
            pitch,
            seed,
            started,
            detail: format!("kind={} cause={}", creature.kind, cause.as_str()),
        });
        world.startled_writer.write(CreatureStartled {
            entity,
            step,
            kind: creature.kind.clone(),
            cause,
            position: pos,
            stimulus_position: stim_pos,
            flee_direction: flee_dir,
            cue,
            started,
        });
    }

    // 2. Hook loud/fast StartleStimulus messages into perched ADR-1502 Bird entities.
    if enabled && !stimuli.is_empty() {
        let mut bird_entities: Vec<Entity> = world.birds.iter().map(|(e, _)| e).collect();
        bird_entities.sort_unstable_by_key(|e| e.to_bits());
        let sim_time = (step as f64) * f64::from(dt);
        for entity in bird_entities {
            let Ok((_, mut bird)) = world.birds.get_mut(entity) else {
                continue;
            };
            if bird.sim().trigger().is_some() {
                continue;
            }
            let spec = bird.sim().spec().startle;
            let pos = perch_centre(bird.sim().spec());
            for s in &stimuli {
                if let Some(cause) = evaluate_startle_stimulus(
                    pos,
                    spec.distance_m,
                    spec.alert_distance_m,
                    spec.closing_speed_m_s,
                    -24.0,
                    s,
                ) {
                    let trigger_cause = match cause {
                        StartleCause::Proximity => TriggerCause::Distance,
                        StartleCause::FastApproach => TriggerCause::Closing,
                        StartleCause::Loud | StartleCause::Wake => TriggerCause::Wake,
                    };
                    bird.sim_mut().set_trigger(Some(Trigger {
                        time_s: world.camera_body.as_deref().map_or(sim_time, CameraBody::time),
                        cause: trigger_cause,
                        camera_position: s.position.to_array(),
                        camera_velocity: s.velocity.to_array(),
                        distance_m: pos.distance(s.position),
                        closing_m_s: closing_speed(s.position, s.velocity, pos),
                    }));
                    state.announced_birds.insert(entity);
                    let away = (pos - s.position).normalize_or_zero();
                    let cue = cfg.cue_for("bird", "").to_owned();
                    let seed = cue_event_seed(entity.to_bits() ^ 0xB18D_57A8, step);
                    let pitch = cfg.pitch_for_seed(seed);
                    let started = if let Some(audio) = io.audio.as_deref_mut() {
                        let req = SimCuePlayRequest {
                            cue_or_sound: &cue,
                            bus: &cfg.bus,
                            position: Some(pos),
                            volume_db: cfg.volume_db,
                            pitch,
                            min_distance: cfg.min_distance_m,
                            max_distance: cfg.max_distance_m,
                            rolloff: RolloffCurve::Log { db_per_doubling: 6.0 },
                            seed,
                        };
                        play_sim_cue(audio, io.cues.as_deref(), io.sounds.as_deref(), &req)
                            .map(|o| o.started)
                            .unwrap_or(false)
                    } else {
                        false
                    };
                    state.stats.startle_cues = state.stats.startle_cues.saturating_add(1);
                    state.record(SimEventRecord {
                        kind: SimEventKind::Startle,
                        step,
                        source_id: entity.to_bits(),
                        cue: cue.clone(),
                        position: Some(pos.to_array()),
                        volume_db: cfg.volume_db,
                        pitch,
                        seed,
                        started,
                        detail: format!("kind=bird cause={}", cause.as_str()),
                    });
                    world.startled_writer.write(CreatureStartled {
                        entity,
                        step,
                        kind: "bird".into(),
                        cause,
                        position: pos,
                        stimulus_position: s.position,
                        flee_direction: if away.length_squared() > 0.0 {
                            away
                        } else {
                            Vec3::X
                        },
                        cue,
                        started,
                    });
                    break;
                }
            }
        }
    }
}

/// `PostUpdate` system: plays the startle cue when an ADR-1502 [`Bird`] leaves [`BirdPhase::Perched`]
/// under `BirdPlugin`'s path/online trigger without having been triggered via [`StartleStimulus`].
pub fn observe_bird_startles(
    mut io: HookAudioIo<'_>,
    mut state: ResMut<SimEventAudioState>,
    mut startled_writer: MessageWriter<CreatureStartled>,
    birds: Query<(Entity, &Bird)>,
) {
    let _span = tracing::debug_span!(target: "regia_framework", "sim_observe_bird_startles").entered();
    let cfg = io.bank.startle.clone();
    if !io.bank.enabled || !cfg.enabled {
        return;
    }
    let step = state.step;
    let mut order: Vec<Entity> = birds.iter().map(|(e, _)| e).collect();
    order.sort_unstable_by_key(|e| e.to_bits());
    let alive: BTreeSet<Entity> = order.iter().copied().collect();
    state.announced_birds.retain(|e| alive.contains(e));

    for entity in order {
        let Ok((_, bird)) = birds.get(entity) else {
            continue;
        };
        let Some(pose) = bird.pose() else {
            continue;
        };
        if pose.phase == BirdPhase::Perched {
            // Re-arm if time scrubbed back before the startle.
            state.announced_birds.remove(&entity);
            continue;
        }
        if !state.announced_birds.insert(entity) {
            continue;
        }
        let trigger = bird.sim().trigger().copied();
        let cause = match trigger.map(|t| t.cause) {
            Some(TriggerCause::Distance) => StartleCause::Proximity,
            Some(TriggerCause::Closing) => StartleCause::FastApproach,
            Some(TriggerCause::Wake) | None => StartleCause::Wake,
        };
        let stim_pos = trigger.map_or(Vec3::ZERO, |t| Vec3::from_array(t.camera_position));
        let away = (pose.position - stim_pos).normalize_or_zero();
        let cue = cfg.cue_for("bird", "").to_owned();
        let seed = cue_event_seed(entity.to_bits() ^ 0xB18D_9A74, step);
        let pitch = cfg.pitch_for_seed(seed);
        let started = if let Some(audio) = io.audio.as_deref_mut() {
            let req = SimCuePlayRequest {
                cue_or_sound: &cue,
                bus: &cfg.bus,
                position: Some(pose.position),
                volume_db: cfg.volume_db,
                pitch,
                min_distance: cfg.min_distance_m,
                max_distance: cfg.max_distance_m,
                rolloff: RolloffCurve::Log { db_per_doubling: 6.0 },
                seed,
            };
            play_sim_cue(audio, io.cues.as_deref(), io.sounds.as_deref(), &req)
                .map(|o| o.started)
                .unwrap_or(false)
        } else {
            false
        };
        state.stats.startle_cues = state.stats.startle_cues.saturating_add(1);
        state.record(SimEventRecord {
            kind: SimEventKind::Startle,
            step,
            source_id: entity.to_bits(),
            cue: cue.clone(),
            position: Some(pose.position.to_array()),
            volume_db: cfg.volume_db,
            pitch,
            seed,
            started,
            detail: format!("kind=bird cause={}", cause.as_str()),
        });
        startled_writer.write(CreatureStartled {
            entity,
            step,
            kind: "bird".into(),
            cause,
            position: pose.position,
            stimulus_position: stim_pos,
            flee_direction: if away.length_squared() > 0.0 {
                away
            } else {
                Vec3::X
            },
            cue,
            started,
        });
    }
}

/// `PostUpdate` system (before `update_foliage_dynamics`): enables per-tick limb-bend sampling on
/// [`FoliageDynamicsRuntime`] at the configured `bend_threshold_rad`.
pub fn sync_limb_creak_threshold(
    bank: Res<SimEventAudioBank>,
    mut runtime: Option<ResMut<FoliageDynamicsRuntime>>,
) {
    let Some(runtime) = runtime.as_deref_mut() else {
        return;
    };
    let wanted = (bank.enabled && bank.limb_creak.enabled).then_some(bank.limb_creak.bend_threshold_rad);
    if runtime.bend_report_threshold() != wanted {
        runtime.set_bend_report_threshold(wanted);
    }
}

/// `PostUpdate` system (after `update_foliage_dynamics`, before `AudioSync`): drains limb-bend
/// samples from [`FoliageDynamicsRuntime`] and explicit [`LimbBendEvent`] messages, enforces
/// thresholds, per-limb fixed-step cooldowns, and per-step voice caps, and plays creak cues.
pub fn drain_limb_creak_sounds(
    mut io: HookAudioIo<'_>,
    mut state: ResMut<SimEventAudioState>,
    mut runtime: Option<ResMut<FoliageDynamicsRuntime>>,
    mut bend_events: MessageReader<LimbBendEvent>,
) {
    let _span = tracing::debug_span!(target: "regia_framework", "sim_limb_creak_sounds").entered();
    let cfg = io.bank.limb_creak.clone();
    let mut samples: Vec<FoliageBendSample> = runtime
        .as_deref_mut()
        .map(FoliageDynamicsRuntime::take_bend_samples)
        .unwrap_or_default();

    let fallback_tick = state.step;
    if !io.bank.enabled || !cfg.enabled {
        bend_events.read().for_each(drop);
        return;
    }

    struct CreakCandidate {
        tick: u64,
        source_id: u64,
        bone: u16,
        position: Vec3,
        bend_rad: f32,
        stress_ratio: f32,
        volume_db: f32,
        pitch: f32,
    }
    let mut candidates = Vec::new();

    for sample in samples.drain(..) {
        if let Some(params) = cfg.evaluate(
            sample.bend_rad,
            sample.bend_rate_rad_s,
            sample.stress_ratio,
            sample.radius_m,
        ) {
            candidates.push(CreakCandidate {
                tick: sample.tick,
                source_id: sample.entity.to_bits(),
                bone: sample.bone,
                position: Vec3::from_array(sample.position),
                bend_rad: sample.bend_rad,
                stress_ratio: sample.stress_ratio,
                volume_db: params.volume_db,
                pitch: params.pitch,
            });
        }
    }
    for event in bend_events.read() {
        if let Some(params) = cfg.evaluate(
            event.bend_rad,
            event.bend_rate_rad_s,
            event.stress_ratio,
            event.radius_m,
        ) {
            candidates.push(CreakCandidate {
                tick: fallback_tick,
                source_id: event.source_id,
                bone: event.bone,
                position: event.position,
                bend_rad: event.bend_rad,
                stress_ratio: event.stress_ratio,
                volume_db: params.volume_db,
                pitch: params.pitch,
            });
        }
    }
    if candidates.is_empty() {
        return;
    }

    // Group chronologically by fixed tick; within each tick pick the strongest bends deterministically.
    candidates.sort_unstable_by(|a, b| {
        a.tick
            .cmp(&b.tick)
            .then_with(|| b.bend_rad.total_cmp(&a.bend_rad))
            .then_with(|| b.stress_ratio.total_cmp(&a.stress_ratio))
            .then_with(|| a.source_id.cmp(&b.source_id))
            .then_with(|| a.bone.cmp(&b.bone))
    });

    let mut current_tick: Option<u64> = None;
    let mut fired_in_tick = 0u32;
    let mut latest_tick = fallback_tick;

    for c in candidates {
        if current_tick != Some(c.tick) {
            current_tick = Some(c.tick);
            fired_in_tick = 0;
        }
        latest_tick = latest_tick.max(c.tick);
        let key = (c.source_id, c.bone);
        if state
            .creak_cooldowns
            .get(&key)
            .is_some_and(|&last| c.tick < last.saturating_add(cfg.cooldown_steps))
        {
            state.stats.cooled_down = state.stats.cooled_down.saturating_add(1);
            continue;
        }
        if fired_in_tick >= cfg.max_creaks_per_step {
            state.stats.dropped_by_budget = state.stats.dropped_by_budget.saturating_add(1);
            continue;
        }
        state.creak_cooldowns.insert(key, c.tick);
        fired_in_tick += 1;
        state.stats.limb_creak_cues = state.stats.limb_creak_cues.saturating_add(1);

        let seed = cue_event_seed(c.source_id ^ (u64::from(c.bone) << 32) ^ 0xC8EA_4000, c.tick);
        let started = if let Some(audio) = io.audio.as_deref_mut() {
            let req = SimCuePlayRequest {
                cue_or_sound: &cfg.cue,
                bus: &cfg.bus,
                position: Some(c.position),
                volume_db: c.volume_db,
                pitch: c.pitch,
                min_distance: cfg.min_distance_m,
                max_distance: cfg.max_distance_m,
                rolloff: RolloffCurve::Log { db_per_doubling: 6.0 },
                seed,
            };
            match play_sim_cue(audio, io.cues.as_deref(), io.sounds.as_deref(), &req) {
                Ok(out) => out.started,
                Err(error) => {
                    tracing::warn!(target: "regia_framework", "limb creak cue failed: {error}");
                    false
                }
            }
        } else {
            false
        };

        state.record(SimEventRecord {
            kind: SimEventKind::LimbCreak,
            step: c.tick,
            source_id: c.source_id,
            cue: cfg.cue.clone(),
            position: Some(c.position.to_array()),
            volume_db: c.volume_db,
            pitch: c.pitch,
            seed,
            started,
            detail: format!(
                "bone={} bend={:.3}rad stress={:.2}",
                c.bone, c.bend_rad, c.stress_ratio
            ),
        });
    }

    if state.creak_cooldowns.len() > 4096 {
        let cd = cfg.cooldown_steps;
        state
            .creak_cooldowns
            .retain(|_, &mut last| latest_tick < last.saturating_add(cd));
    }
}
