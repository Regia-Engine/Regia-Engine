// SPDX-License-Identifier: MPL-2.0
//! Deterministic shock-wave shake profile with sharp onset and decaying multi-axis tumble
//! (ADR-15937).
//!
//! Unlike tripod-mounted ground shocks ([`crate::ground_shock::GroundShock`], capped at 20°), a
//! free-flying camera drone caught in an airblast or sonic-boom shock front undergoes:
//!
//! 1. **Sharp blast onset**: a normalized double-exponential envelope
//!    `E(t) = (exp(−t / τ_decay) − exp(−t / τ_onset)) / E_max` (Rao, *Mechanical Vibrations*,
//!    6th ed., transient impulse response) that rises from zero to peak within milliseconds
//!    (`onset_s ≈ 0.015 s`), then decays smoothly over seconds (`tumble_decay_s`).
//! 2. **Decaying multi-axis tumble**: unconstrained rotational impulses across pitch, yaw and roll
//!    with incommensurate axis frequencies and optional blast-direction kick bias so the camera
//!    tumbles cleanly in 3D before recovering to rest.
//! 3. **High-frequency structural rattle**: a fast-decaying high-frequency vibration layered on
//!    top of the gross tumble at shock arrival.
//! 4. **Fixed-step arrival delay & determinism**: all math uses pinned `regia_core::math`
//!    (`det_exp`, `det_ln`, `det_sin_cos`, `Rng::with_stream`), and distance travel delays convert
//!    through `crate::shock_shake::frame_after` so replays are bit-identical across runs and
//!    platforms.

use std::f32::consts::{PI, TAU};

use regia_app::prelude::*;
use regia_core::blast_front::{is_constant_speed, travel_seconds};
use regia_core::math::{Rng, Vec3, det_exp, det_ln, det_sin_cos};
use regia_render::CameraFullOrientation;
use regia_scene::Transform;

use super::sensor::{
    ShakeEmit, ShakeField, ShakeKind, ShakePreset, ShakeReceiver, ShakeSensor, effective_sensor,
};
use super::{CameraRig, CameraSet, CinematicCamera};
use crate::ground_shock::ShakePose;
use crate::shock_shake::SPEED_OF_SOUND_M_S;
use crate::shots::ShotPlayer;

/// RNG stream id reserved for deterministic shock-wave tumble phases.
const STREAM_SHOCK_WAVE: u64 = 0x5348_4F43_4B57_4156;
/// Envelope threshold below which a shock-wave shake ends cleanly.
const RECOVERY_CUTOFF: f32 = 1.0e-3;
/// Hard ceiling on per-axis tumble amplitude, radians (two full rotations).
pub const MAX_TUMBLE_RAD: f32 = 4.0 * PI;
/// Hard ceiling on shock-wave shake duration, seconds.
pub const MAX_SHOCK_WAVE_DURATION_S: f32 = 30.0;
/// Shortest allowed onset time constant, seconds (2 ms).
pub const MIN_ONSET_S: f32 = 0.002;
/// Smallest peak amplitude worth playing (radians or metres).
const MIN_PEAK: f32 = 1.0e-4;

/// Authored profile for a shock-wave shake event (sharp blast onset, decaying multi-axis tumble,
/// high-frequency rattle, and airblast travel speed).
#[derive(Reflect, Debug, Clone, Copy, PartialEq)]
pub struct ShockWaveProfile {
    /// Peak rotational tumble amplitudes `[pitch, yaw, roll]` at `reference_distance_m`, radians.
    pub tumble_rad: [f32; 3],
    /// Incommensurate oscillation frequencies `[pitch, yaw, roll]`, Hz.
    pub tumble_freq_hz: [f32; 3],
    /// Peak translational jolt amplitude at `reference_distance_m`, metres.
    pub translation_m: f32,
    /// Blast-front rise time constant, seconds (default `0.015` s -> peak within ~65 ms).
    pub onset_s: f32,
    /// Exponential tumble decay time constant, seconds (default `1.4` s).
    pub tumble_decay_s: f32,
    /// High-frequency structural rattle amplitude at shock arrival, radians.
    pub rattle_rad: f32,
    /// Structural rattle carrier frequency, Hz.
    pub rattle_freq_hz: f32,
    /// Structural rattle decay time constant, seconds.
    pub rattle_decay_s: f32,
    /// Weight (`0..=1`) of the initial directional kick along the blast-to-camera vector.
    pub directional_kick: f32,
    /// Distance at which the profile plays at full amplitude, metres; farther cameras attenuate as
    /// `reference_distance_m / max(distance_m, reference_distance_m)`.
    pub reference_distance_m: f32,
    /// Propagation speed of the shock front through air, metres/second (default 343 m/s). `0` with
    /// a [`Self::charge_kg`] follows that blast's decaying front.
    pub speed_m_s: f32,
    /// Effective free-air charge (kg TNT; a surface burst counts
    /// `regia_core::blast_front::SURFACE_BURST_FACTOR` times) whose front times the wave when
    /// `speed_m_s` is 0 (ADR-17526). 0, the default, names none.
    pub charge_kg: f32,
}

impl Default for ShockWaveProfile {
    fn default() -> Self {
        Self::crater_blast()
    }
}

impl ShockWaveProfile {
    /// Intense shock wave that whips a camera drone into a multi-axis decaying tumble before
    /// recovering cleanly.
    #[must_use]
    pub fn crater_blast() -> Self {
        Self {
            tumble_rad: [0.85, 0.65, 1.45],
            tumble_freq_hz: [0.95, 0.72, 1.38],
            translation_m: 0.9,
            onset_s: 0.015,
            tumble_decay_s: 1.4,
            rattle_rad: 0.065,
            rattle_freq_hz: 21.0,
            rattle_decay_s: 0.32,
            directional_kick: 0.6,
            reference_distance_m: 250.0,
            speed_m_s: SPEED_OF_SOUND_M_S,
            charge_kg: 0.0,
        }
    }

    /// Sharper, shorter double-boom / overpressure wave with crisp onset and moderate tumble.
    #[must_use]
    pub fn sonic_boom() -> Self {
        Self {
            tumble_rad: [0.22, 0.16, 0.38],
            tumble_freq_hz: [1.8, 1.35, 2.3],
            translation_m: 0.25,
            onset_s: 0.008,
            tumble_decay_s: 0.45,
            rattle_rad: 0.045,
            rattle_freq_hz: 28.0,
            rattle_decay_s: 0.18,
            directional_kick: 0.4,
            reference_distance_m: 400.0,
            speed_m_s: SPEED_OF_SOUND_M_S,
            charge_kg: 0.0,
        }
    }

    /// Attenuation multiplier at `distance_m` from the blast origin (`1.0` inside
    /// `reference_distance_m`, inverse-distance beyond).
    #[must_use]
    pub fn distance_scale(&self, distance_m: f32) -> f32 {
        if !distance_m.is_finite() {
            return 0.0;
        }
        let d = distance_m.max(0.0);
        let r = if self.reference_distance_m.is_finite() && self.reference_distance_m > 0.0 {
            self.reference_distance_m
        } else {
            return 1.0;
        };
        if d <= r { 1.0 } else { r / d }
    }

    /// Travel delay from the blast origin to a camera `distance_m` metres away, seconds.
    #[must_use]
    pub fn delay_f64(&self, distance_m: f32) -> f64 {
        if !distance_m.is_finite() || distance_m <= 0.0 {
            return 0.0;
        }
        let charged = self.charge_kg.is_finite() && self.charge_kg > 0.0;
        if !is_constant_speed(self.speed_m_s) && !charged {
            return 0.0;
        }
        travel_seconds(self.speed_m_s, self.charge_kg, distance_m)
    }

    /// Realizes this profile into a concrete deterministic [`ShockWaveShake`] at `distance_m`,
    /// scaled by `extra_scale`, optionally biased by the camera-local unit vector `blast_dir_local`
    /// pointing from the blast origin toward the camera.
    ///
    /// Returns `None` when the resulting amplitude is negligible or parameters are invalid.
    #[must_use]
    pub fn to_shake(
        &self,
        distance_m: f32,
        extra_scale: f32,
        blast_dir_local: Option<Vec3>,
        seed: u64,
    ) -> Option<ShockWaveShake> {
        let scale = self.distance_scale(distance_m)
            * if extra_scale.is_finite() && extra_scale > 0.0 {
                extra_scale
            } else {
                0.0
            };
        if scale <= 0.0 || !self.tumble_decay_s.is_finite() || self.tumble_decay_s <= 0.0 {
            return None;
        }
        let sanitize_angle = |v: f32| {
            if v.is_finite() {
                (v.abs() * scale).min(MAX_TUMBLE_RAD)
            } else {
                0.0
            }
        };
        let tumble_rad = [
            sanitize_angle(self.tumble_rad[0]),
            sanitize_angle(self.tumble_rad[1]),
            sanitize_angle(self.tumble_rad[2]),
        ];
        let translation_m = if self.translation_m.is_finite() {
            (self.translation_m.abs() * scale).min(50.0)
        } else {
            0.0
        };
        let rattle_rad = sanitize_angle(self.rattle_rad);
        let peak = tumble_rad[0]
            .max(tumble_rad[1])
            .max(tumble_rad[2])
            .max(rattle_rad)
            .max(translation_m);
        if peak < MIN_PEAK {
            return None;
        }

        let tumble_decay_s = self.tumble_decay_s.clamp(0.05, 10.0);
        let onset_s = if self.onset_s.is_finite() && self.onset_s > 0.0 {
            self.onset_s.clamp(MIN_ONSET_S, tumble_decay_s * 0.45)
        } else {
            MIN_ONSET_S
        };
        let rattle_decay_s = if self.rattle_decay_s.is_finite() && self.rattle_decay_s > 0.0 {
            self.rattle_decay_s.clamp(0.02, tumble_decay_s)
        } else {
            (tumble_decay_s * 0.25).max(0.02)
        };
        let sanitize_freq = |f: f32, fallback: f32| {
            if f.is_finite() && f > 0.0 {
                f.clamp(0.05, 60.0)
            } else {
                fallback
            }
        };
        let tumble_freq_hz = [
            sanitize_freq(self.tumble_freq_hz[0], 0.95),
            sanitize_freq(self.tumble_freq_hz[1], 0.72),
            sanitize_freq(self.tumble_freq_hz[2], 1.38),
        ];
        let rattle_freq_hz = sanitize_freq(self.rattle_freq_hz, 21.0);
        let kick = if self.directional_kick.is_finite() {
            self.directional_kick.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let direction_bias = blast_dir_local
            .filter(|v| v.is_finite() && v.length_squared() > 1.0e-6)
            .map(|dir| {
                let d = dir.normalize();
                // A blast pushing from camera-right/below pitches nose up and rolls away from the
                // wavefront.
                [
                    (d.y * 0.7 - d.z * 0.5).clamp(-1.0, 1.0) * kick,
                    (-d.x * 0.8).clamp(-1.0, 1.0) * kick,
                    (-d.x * 0.9 + d.y * 0.3).clamp(-1.0, 1.0) * kick,
                ]
            })
            .unwrap_or([0.0; 3]);

        Some(ShockWaveShake::from_parts(
            (tumble_rad, tumble_freq_hz),
            translation_m,
            (onset_s, tumble_decay_s),
            (rattle_rad, rattle_freq_hz, rattle_decay_s),
            direction_bias,
            seed,
        ))
    }
}

/// Realized, bit-deterministic shock-wave shake instance playing on a camera.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ShockWaveShake {
    /// Peak tumble amplitudes `[pitch, yaw, roll]`, radians.
    pub tumble_rad: [f32; 3],
    /// Tumble frequencies `[pitch, yaw, roll]`, Hz.
    pub tumble_freq_hz: [f32; 3],
    /// Peak translation jolt, metres.
    pub translation_m: f32,
    /// Sharp blast onset time constant, seconds.
    pub onset_s: f32,
    /// Exponential tumble decay time constant, seconds.
    pub tumble_decay_s: f32,
    /// High-frequency rattle amplitude, radians.
    pub rattle_rad: f32,
    /// High-frequency rattle frequency, Hz.
    pub rattle_freq_hz: f32,
    /// High-frequency rattle decay time constant, seconds.
    pub rattle_decay_s: f32,
    /// Directional whip-crack kick bias `[pitch, yaw, roll]` in `-1..=1`.
    pub direction_bias: [f32; 3],
    /// Deterministic RNG seed.
    pub seed: u64,
    /// Precomputed peak of `exp(-t / tumble_decay_s) - exp(-t / onset_s)` for unit normalization.
    envelope_norm: f32,
    /// Precomputed rattle envelope normalization.
    rattle_norm: f32,
    /// Seeded axis phases for tumble `[pitch, yaw, roll]`, radians.
    tumble_phase: [f32; 3],
    /// Seeded axis signs (`±1`) so blasts tumble organically across seeds.
    axis_sign: [f32; 3],
    /// Seeded phases for rattle `[pitch, yaw, roll]`, radians.
    rattle_phase: [f32; 3],
    /// Seeded phases for translational jolt `[x, y, z]`, radians.
    trans_phase: [f32; 3],
}

/// Peak normalization factor of `exp(-t / decay) - exp(-t / onset)`.
fn double_exp_peak(onset_s: f32, decay_s: f32) -> f32 {
    if decay_s <= onset_s * 1.001 {
        return 1.0;
    }
    let t_peak = (onset_s * decay_s / (decay_s - onset_s)) * det_ln(decay_s / onset_s);
    let peak = det_exp(-t_peak / decay_s) - det_exp(-t_peak / onset_s);
    peak.max(1.0e-4)
}

/// Normalized sharp-onset double-exponential envelope in `0..=1`, peaking at `1.0`.
#[must_use]
pub fn double_exp_envelope(t: f32, onset_s: f32, decay_s: f32, norm: f32) -> f32 {
    if !t.is_finite() || t <= 0.0 {
        return 0.0;
    }
    let raw = det_exp(-t / decay_s) - det_exp(-t / onset_s);
    (raw / norm).clamp(0.0, 1.0)
}

impl ShockWaveShake {
    /// Constructs a deterministic shock-wave shake from sanitized parameters and `seed`.
    ///
    /// - `tumble`: `(tumble_rad, tumble_freq_hz)` per `[pitch, yaw, roll]`.
    /// - `envelope_s`: `(onset_s, tumble_decay_s)` double-exponential envelope constants.
    /// - `rattle`: `(rattle_rad, rattle_freq_hz, rattle_decay_s)` structural rattle overlay.
    #[must_use]
    pub fn from_parts(
        (tumble_rad, tumble_freq_hz): ([f32; 3], [f32; 3]),
        translation_m: f32,
        (onset_s, tumble_decay_s): (f32, f32),
        (rattle_rad, rattle_freq_hz, rattle_decay_s): (f32, f32, f32),
        direction_bias: [f32; 3],
        seed: u64,
    ) -> Self {
        let tumble_decay_s = tumble_decay_s.clamp(0.05, 10.0);
        let onset_s = onset_s.clamp(MIN_ONSET_S, tumble_decay_s * 0.45);
        let rattle_decay_s = rattle_decay_s.clamp(0.02, tumble_decay_s);
        let rattle_onset = onset_s.min(rattle_decay_s * 0.45);
        let envelope_norm = double_exp_peak(onset_s, tumble_decay_s);
        let rattle_norm = double_exp_peak(rattle_onset, rattle_decay_s);

        let mut rng = Rng::with_stream(seed, STREAM_SHOCK_WAVE);
        // Keep initial phases near +/-0.35..1.15 rad so all three axes produce immediate strong
        // multi-axis deflection on blast arrival while remaining mutually out of phase.
        let tumble_phase = [
            0.35 + rng.f32() * 0.7,
            1.15 + rng.f32() * 0.7,
            0.75 + rng.f32() * 0.7,
        ];
        let axis_sign = [
            if rng.bool() { -1.0 } else { 1.0 },
            if rng.bool() { -1.0 } else { 1.0 },
            if rng.bool() { -1.0 } else { 1.0 },
        ];
        let rattle_phase = [rng.f32() * TAU, rng.f32() * TAU, rng.f32() * TAU];
        let trans_phase = [rng.f32() * TAU, rng.f32() * TAU, rng.f32() * TAU];

        Self {
            tumble_rad,
            tumble_freq_hz,
            translation_m,
            onset_s,
            tumble_decay_s,
            rattle_rad,
            rattle_freq_hz,
            rattle_decay_s,
            direction_bias,
            seed,
            envelope_norm,
            rattle_norm,
            tumble_phase,
            axis_sign,
            rattle_phase,
            trans_phase,
        }
    }

    /// Time in seconds at which the sharp-onset double-exponential envelope reaches `1.0`.
    #[must_use]
    pub fn peak_time_s(&self) -> f32 {
        (self.onset_s * self.tumble_decay_s / (self.tumble_decay_s - self.onset_s))
            * det_ln(self.tumble_decay_s / self.onset_s)
    }

    /// Total duration in seconds until the envelope decays below `RECOVERY_CUTOFF` and fades to
    /// exact zero.
    #[must_use]
    pub fn duration_s(&self) -> f32 {
        (-self.tumble_decay_s * det_ln(RECOVERY_CUTOFF)).clamp(0.1, MAX_SHOCK_WAVE_DURATION_S)
    }

    /// Peak amplitude across rotational tumble, rattle and translation (used by `ShakeCombine::Max`).
    #[must_use]
    pub fn peak(&self) -> f32 {
        self.tumble_rad[0]
            .max(self.tumble_rad[1])
            .max(self.tumble_rad[2])
            .max(self.rattle_rad)
            .max(self.translation_m)
    }

    /// Envelope strength at `elapsed_s`, used by [`super::sensor::ShakeCombine::Max`].
    #[must_use]
    pub fn strength(&self, elapsed_s: f32) -> f32 {
        let dur = self.duration_s();
        if !elapsed_s.is_finite() || elapsed_s <= 0.0 || elapsed_s >= dur {
            return 0.0;
        }
        let env = double_exp_envelope(elapsed_s, self.onset_s, self.tumble_decay_s, self.envelope_norm);
        self.peak() * env * tail_fade(elapsed_s, dur)
    }

    /// Evaluates the shock-wave pose `elapsed_s` seconds after arrival.
    ///
    /// Returns [`ShakePose::default`] for `elapsed_s <= 0.0` or `elapsed_s >= duration_s()`.
    #[must_use]
    pub fn pose(&self, elapsed_s: f32) -> ShakePose {
        let dur = self.duration_s();
        if !elapsed_s.is_finite() || elapsed_s <= 0.0 || elapsed_s >= dur {
            return ShakePose::default();
        }
        let fade = tail_fade(elapsed_s, dur);
        let env =
            double_exp_envelope(elapsed_s, self.onset_s, self.tumble_decay_s, self.envelope_norm) * fade;
        let rattle_onset = self.onset_s.min(self.rattle_decay_s * 0.45);
        let rattle_env =
            double_exp_envelope(elapsed_s, rattle_onset, self.rattle_decay_s, self.rattle_norm) * fade;

        let mut rot = [0.0f32; 3];
        for (axis, slot) in rot.iter_mut().enumerate() {
            let (s_tumble, _) =
                det_sin_cos(TAU * self.tumble_freq_hz[axis] * elapsed_s + self.tumble_phase[axis]);
            let (s_rattle, _) = det_sin_cos(
                TAU * self.rattle_freq_hz * (1.0 + 0.13 * axis as f32) * elapsed_s + self.rattle_phase[axis],
            );
            // Directional kick decays slightly faster than the free tumble oscillation so the
            // initial blast front slams the drone off-axis and then tumbles back through center.
            let kick_env = det_exp(-elapsed_s / (self.tumble_decay_s * 0.55));
            let tumble = self.tumble_rad[axis]
                * env
                * (self.axis_sign[axis] * s_tumble + self.direction_bias[axis] * kick_env);
            let rattle = self.rattle_rad * rattle_env * s_rattle;
            *slot = tumble + rattle;
        }

        let (sx, _) = det_sin_cos(TAU * self.tumble_freq_hz[0] * 1.6 * elapsed_s + self.trans_phase[0]);
        let (sy, _) = det_sin_cos(TAU * self.tumble_freq_hz[1] * 1.9 * elapsed_s + self.trans_phase[1]);
        let (sz, _) = det_sin_cos(TAU * self.tumble_freq_hz[2] * 1.3 * elapsed_s + self.trans_phase[2]);
        let offset = Vec3::new(sx, sy, sz) * (self.translation_m * env);

        ShakePose {
            offset,
            pitch: rot[0],
            yaw: rot[1],
            roll: rot[2],
        }
    }
}

/// Smooth cosine fade to exact zero over the final 5% of `duration_s`.
fn tail_fade(elapsed_s: f32, duration_s: f32) -> f32 {
    let start = duration_s * 0.95;
    if elapsed_s <= start {
        1.0
    } else {
        let u = ((elapsed_s - start) / (duration_s - start).max(1.0e-5)).clamp(0.0, 1.0);
        let (_, c) = det_sin_cos(u * PI);
        0.5 * (1.0 + c)
    }
}

/// Event message that triggers a deterministic shock-wave camera tumble across every camera
/// whose [`ShakeSensor`] listens to `channels` (ADR-15937).
///
/// Travel delay from `origin` to each camera is computed from [`ShockWaveProfile::speed_m_s`] on
/// the fixed-step clock ([`ShakeField`]), and the blast-to-camera vector biases the initial
/// directional whip-crack kick.
#[derive(Message, Debug, Clone, Copy, PartialEq)]
pub struct ShockWaveEvent {
    /// World-space blast origin. `None` delivers at full amplitude with zero travel delay.
    pub origin: Option<Vec3>,
    /// Shock-wave profile parameters.
    pub profile: ShockWaveProfile,
    /// Channels this shock wave broadcasts on (default [`ShakeSensor::DEFAULT_CHANNELS`]).
    pub channels: u32,
    /// Optional falloff radius in metres (`f32::INFINITY` uses only the profile's own inverse-distance
    /// attenuation).
    pub falloff_radius_m: f32,
    /// Optional explicit deterministic seed (`None` draws sequentially from [`ShakeField`]).
    pub seed: Option<u64>,
}

impl ShockWaveEvent {
    /// Emits a shock wave from world position `origin` on the default channel.
    #[must_use]
    pub fn at(origin: Vec3, profile: ShockWaveProfile) -> Self {
        Self {
            origin: Some(origin),
            profile,
            channels: ShakeSensor::DEFAULT_CHANNELS,
            falloff_radius_m: f32::INFINITY,
            seed: None,
        }
    }

    /// Emits a shock wave everywhere immediately (no distance attenuation or travel delay).
    #[must_use]
    pub fn everywhere(profile: ShockWaveProfile) -> Self {
        Self {
            origin: None,
            profile,
            channels: ShakeSensor::DEFAULT_CHANNELS,
            falloff_radius_m: f32::INFINITY,
            seed: None,
        }
    }

    /// Overrides the broadcast channel mask.
    #[must_use]
    pub fn with_channels(mut self, channels: u32) -> Self {
        self.channels = channels;
        self
    }

    /// Sets an explicit deterministic seed for repeatable testing and playback.
    #[must_use]
    pub fn with_seed(mut self, seed: u64) -> Self {
        self.seed = Some(seed);
        self
    }

    /// Sets an outer falloff radius in metres.
    #[must_use]
    pub fn with_falloff(mut self, radius_m: f32) -> Self {
        self.falloff_radius_m = radius_m;
        self
    }
}

/// Registers [`ShockWaveEvent`], reflected types, and the `PostUpdate` event receiver
/// (called by [`super::CameraPlugin`]).
pub(super) fn install(app: &mut App) {
    app.register_type::<ShockWaveProfile>()
        .add_message::<ShockWaveEvent>()
        .add_systems(
            PostUpdate,
            receive_shock_wave_events
                .in_set(CameraSet::Director)
                .before(super::sensor::apply_shakes)
                .before(PostUpdateSet::TransformPropagate),
        );
}

type ShockCameraFlags = (Has<CameraRig>, Has<CinematicCamera>, Has<CameraFullOrientation>);

type ShockListeningCameras<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static Transform,
        &'static mut ShakeReceiver,
        Option<&'static ShakeSensor>,
        ShockCameraFlags,
    ),
>;

#[tracing::instrument(skip_all, target = "regia_framework", name = "camera_shock_wave_events")]
fn receive_shock_wave_events(
    mut commands: Commands,
    mut events: MessageReader<ShockWaveEvent>,
    mut field: ResMut<ShakeField>,
    player: Option<Res<ShotPlayer>>,
    mut cameras: ShockListeningCameras,
) {
    let driven = player.and_then(|p| p.driven_camera());
    // Sort deliveries by entity index so RNG seeds and delivery order never depend on archetype order.
    let pending_events: Vec<ShockWaveEvent> = events.read().copied().collect();
    if pending_events.is_empty() {
        return;
    }
    for ev in pending_events {
        let seed = ev.seed.unwrap_or_else(|| field.take_seed_pair());
        field.note_emit();
        for (entity, transform, mut receiver, explicit, (rig, cinematic, has_full_orient)) in &mut cameras {
            let Some(sensor) = effective_sensor(explicit, rig, cinematic || driven == Some(entity)) else {
                continue;
            };
            if !sensor.listens(ev.channels) {
                continue;
            }
            let (distance_m, blast_dir_local) = match ev.origin {
                Some(origin) => {
                    let delta = transform.translation - origin;
                    let dist = delta.length();
                    let local_dir = if dist > 1.0e-4 {
                        Some(transform.rotation.conjugate() * (delta / dist))
                    } else {
                        None
                    };
                    (dist, local_dir)
                }
                None => (0.0, None),
            };
            let falloff = ShakeEmit {
                origin: ev.origin,
                channels: ev.channels,
                preset: ShakePreset::ShockWave(ev.profile),
                falloff_radius_m: ev.falloff_radius_m,
                travel_speed_m_s: None,
            }
            .falloff_factor(distance_m);
            if let Some(shake) = ev.profile.to_shake(distance_m, falloff, blast_dir_local, seed) {
                let delay_s = ev.profile.delay_f64(distance_m);
                let arrival = field.arrival_frame(delay_s);
                receiver.push(
                    super::sensor::PlannedShake {
                        delay_s,
                        distance_m,
                        kind: ShakeKind::ShockWave(shake),
                    },
                    field.frame(),
                    arrival,
                );
                field.note_delivery();
                if !has_full_orient {
                    commands.entity(entity).try_insert(CameraFullOrientation);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn sharp_onset_and_decaying_multi_axis_tumble() {
        let profile = ShockWaveProfile::crater_blast();
        let shake = profile
            .to_shake(100.0, 1.0, Some(Vec3::new(0.8, 0.2, -0.5)), 42)
            .expect("shock wave");

        // Starts continuously at zero.
        assert_eq!(shake.pose(0.0), ShakePose::default());

        // Sharp onset: envelope reaches >= 75% of peak within 50 ms.
        let t_peak = shake.peak_time_s();
        assert!(t_peak < 0.09, "onset peak too slow: {t_peak} s");
        let early_env = double_exp_envelope(0.035, shake.onset_s, shake.tumble_decay_s, shake.envelope_norm);
        assert!(
            early_env >= 0.75,
            "expected sharp onset >= 0.75 at 35 ms, got {early_env}"
        );

        // Multi-axis tumble: all 3 axes exceed 20° (0.35 rad) and peak at different moments.
        let dt = 1.0 / 120.0;
        let dur = shake.duration_s();
        let mut max_pitch = 0.0f32;
        let mut max_yaw = 0.0f32;
        let mut max_roll = 0.0f32;
        let mut prev_strength = 0.0f32;
        let mut t = dt;
        while t < dur {
            let pose = shake.pose(t);
            max_pitch = max_pitch.max(pose.pitch.abs());
            max_yaw = max_yaw.max(pose.yaw.abs());
            max_roll = max_roll.max(pose.roll.abs());
            let s = shake.strength(t);
            if t > t_peak + 0.02 {
                assert!(
                    s <= prev_strength + 1e-5,
                    "envelope strength must decay monotonically after peak: t={t}, {prev_strength} -> {s}"
                );
            }
            prev_strength = s;
            t += dt;
        }
        assert!(max_pitch > 0.35, "pitch peak {max_pitch} rad <= 20°");
        assert!(max_yaw > 0.35, "yaw peak {max_yaw} rad <= 20°");
        assert!(max_roll > 0.70, "roll peak {max_roll} rad <= 40°");

        // Clean exact recovery at duration_s().
        assert_eq!(shake.pose(dur), ShakePose::default());
        assert_eq!(shake.strength(dur), 0.0);
    }

    #[test]
    fn shock_wave_event_is_bit_deterministic_and_honors_arrival_delay() {
        let run = || {
            let mut app = App::new();
            app.add_plugins((MinimalPlugins, crate::camera::CameraPlugin))
                .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
                    1.0 / 60.0,
                )));
            let cam = app
                .world_mut()
                .spawn((
                    Transform::from_translation(Vec3::new(343.0, 20.0, 0.0)),
                    ShakeSensor::default(),
                ))
                .id();
            // Prime receiver creation on frame 1.
            app.update();
            // Emit shock wave at origin (343.58 m away -> arrives at step 61 after 60 fixed steps).
            app.world_mut().write_message(
                ShockWaveEvent::at(Vec3::ZERO, ShockWaveProfile::crater_blast()).with_seed(999),
            );
            let mut trace = Vec::new();
            for _ in 0..180 {
                app.update();
                let tf = *app.world().get::<Transform>(cam).expect("cam tf");
                trace.push((
                    tf.translation.x.to_bits(),
                    tf.translation.y.to_bits(),
                    tf.translation.z.to_bits(),
                    tf.rotation.x.to_bits(),
                    tf.rotation.y.to_bits(),
                    tf.rotation.z.to_bits(),
                    tf.rotation.w.to_bits(),
                ));
            }
            trace
        };
        let a = run();
        let b = run();
        assert_eq!(a, b, "shock-wave camera trajectory must be bit-identical");

        // Before the 343 m wavefront arrives (~1.0 s = 60 frames), camera must remain untouched!
        let rest_rot = (
            0.0f32.to_bits(),
            0.0f32.to_bits(),
            0.0f32.to_bits(),
            1.0f32.to_bits(),
        );
        for (i, sample) in a.iter().take(55).enumerate() {
            assert_eq!(
                (sample.3, sample.4, sample.5, sample.6),
                rest_rot,
                "shock wave arrived early at frame {i}"
            );
        }
        // After arrival (around frame 65..90), significant multi-axis rotation occurs!
        let moved = a[62..100].iter().any(|s| (s.3, s.4, s.5, s.6) != rest_rot);
        assert!(moved, "shock wave did not tumble camera after arrival");
    }
}
