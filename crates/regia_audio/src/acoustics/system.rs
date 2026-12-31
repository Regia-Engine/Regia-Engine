// SPDX-License-Identifier: MPL-2.0
//! The ECS side of spatial acoustics (ADR-11235): the [`AudioAcoustics`] resource, the
//! [`AudioExtendedSource`] component and the [`acoustics_update`] system that runs before the audio
//! sync and hands the mixer its parameters.
//!
//! Frame order: `acoustics_update` reads the listener the previous `AudioSync` placed, answers
//! within the tier's budget, smooths, and writes (a) extended-source placements onto [`Audio`],
//! (b) per-emitter spectral losses onto [`AudioOcclusion`], (c) the room reverb (and, on tiers
//! with a room impulse response, the room IR) onto [`Audio`]. `AudioSync` applies them that frame:
//! results are one frame late and interpolated, and the audio thread itself never waits on a
//! geometry query.

use std::collections::HashMap;
use std::sync::Arc;

use regia_app::{App, Plugin, PostUpdate, PostUpdateSet};
use regia_core::math::Vec3;
use regia_ecs::prelude::*;
use regia_scene::{GlobalTransform, Transform};

use super::extended::{ExtendedHearing, ExtendedSource, PreparedSource};
use super::geometry::AcousticGeometry;
use super::room::{RoomEstimate, RoomProbe, early_reflections};
use super::spectral::{OcclusionSettings, SpectralLoss, SpectralOcclusion};
use super::{AcousticsBudget, AcousticsTier, reverb_drive};
use crate::audio::Audio;
use crate::convolution::{ConvolutionTier, ImpulseResponse};
use crate::occlusion::AudioOcclusion;
use crate::reverb_zone::ReverbMix;
use crate::spatial::AudioEmitter;

/// The name the room impulse response is registered under ([`Audio::register_impulse_response`]).
pub const ROOM_IR_NAME: &str = "__regia_room";

/// Seconds between room impulse-response rebuilds at most.
const ROOM_IR_MIN_INTERVAL_SECS: f32 = 1.0;

/// An emitter that is a line or an area, not a point (ADR-11235 § 1). The entity also needs an
/// [`AudioEmitter`]; the shape's points are world space (a water ribbon's centreline, a grass
/// field's outline), so the entity's transform does not move them.
#[derive(Component, Clone, Debug, PartialEq)]
pub struct AudioExtendedSource(pub ExtendedSource);

/// Where and how the mixer plays an extended source this frame (set by [`acoustics_update`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ExtendedOverride {
    /// The voice's position: the nearest point of the shape.
    pub position: Vec3,
    /// Spread 0..=1: the emitter's spatial blend is reduced by up to 60 % at full spread, widening
    /// the image toward the listener's whole field.
    pub spread: f32,
    /// Level change over the emitter's point rolloff, dB (line integral plus variation).
    pub gain_db: f32,
    /// Pitch multiplier from the per-cell variation.
    pub pitch: f32,
}

impl ExtendedOverride {
    /// The placement a hearing gives.
    pub fn from_hearing(hearing: &ExtendedHearing) -> Self {
        Self {
            position: hearing.nearest,
            spread: hearing.spread,
            gain_db: hearing.gain_db + hearing.variation_db,
            pitch: hearing.pitch,
        }
    }

    /// The emitter as the mixer should play it: spatial blend narrowed by the spread, level and
    /// pitch from the line integral and variation.
    pub fn apply(&self, emitter: &AudioEmitter) -> AudioEmitter {
        let mut out = emitter.clone();
        out.spatial_blend = emitter.spatial_blend * (1.0 - 0.6 * self.spread.clamp(0.0, 1.0));
        if self.gain_db.is_finite() {
            out.volume_db += self.gain_db;
        }
        if self.pitch.is_finite() && self.pitch > 0.0 {
            out.pitch *= self.pitch;
        }
        out
    }
}

/// What the last [`acoustics_update`] did (agent protocol, profiling).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AcousticsFrameStats {
    /// Frames run.
    pub frames: u64,
    /// Occlusion segment queries this frame (fan rays and edge searches).
    pub occlusion_queries: usize,
    /// Emitters with an occlusion state this frame.
    pub occluded_emitters: usize,
    /// Emitters among them blocked at least partly.
    pub blocked_emitters: usize,
    /// Room probe rays this frame.
    pub room_rays: usize,
    /// Extended sources evaluated this frame.
    pub extended_sources: usize,
    /// Segments (and area samples) their evaluation tested.
    pub extended_segments: usize,
    /// Room impulse responses rendered so far.
    pub room_ir_builds: u64,
}

/// Spatial acoustics: the tier, its budget, the geometry, and every per-emitter state.
#[derive(Resource)]
pub struct AudioAcoustics {
    /// The tier (set [`AudioAcoustics::set_tier`] to reset the budget from it).
    tier: AcousticsTier,
    /// The budget in effect (starts from the tier's; any field may be changed).
    pub budget: AcousticsBudget,
    /// Master switch.
    pub enabled: bool,
    geometry: Option<Arc<dyn AcousticGeometry>>,
    occlusion: HashMap<Entity, SpectralOcclusion>,
    cursor: usize,
    room: RoomProbe,
    room_mix: Option<ReverbMix>,
    extended: HashMap<Entity, PreparedSource>,
    hearings: HashMap<Entity, ExtendedHearing>,
    stats: AcousticsFrameStats,
    ir_clock: f32,
    ir_rt60: f32,
    ir_ready: bool,
    listener: Vec3,
}

impl std::fmt::Debug for AudioAcoustics {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioAcoustics")
            .field("tier", &self.tier)
            .field("enabled", &self.enabled)
            .field("geometry", &self.geometry.is_some())
            .field("stats", &self.stats)
            .finish()
    }
}

impl Default for AudioAcoustics {
    fn default() -> Self {
        Self::new(AcousticsTier::platform_default())
    }
}

impl AudioAcoustics {
    /// Acoustics at `tier`, no geometry yet.
    pub fn new(tier: AcousticsTier) -> Self {
        let budget = tier.budget();
        Self {
            tier,
            budget,
            enabled: true,
            geometry: None,
            occlusion: HashMap::new(),
            cursor: 0,
            room: RoomProbe::new(budget.room),
            room_mix: None,
            extended: HashMap::new(),
            hearings: HashMap::new(),
            stats: AcousticsFrameStats::default(),
            ir_clock: f32::INFINITY,
            ir_rt60: 0.0,
            ir_ready: false,
            listener: Vec3::ZERO,
        }
    }

    /// The tier.
    pub fn tier(&self) -> AcousticsTier {
        self.tier
    }

    /// Switches to `tier`: the budget resets to the tier's and the room probe restarts.
    pub fn set_tier(&mut self, tier: AcousticsTier) {
        self.tier = tier;
        self.budget = tier.budget();
        self.room = RoomProbe::new(self.budget.room);
        self.occlusion.clear();
    }

    /// Installs the geometry acoustics queries (replacing any previous one).
    pub fn set_geometry(&mut self, geometry: Arc<dyn AcousticGeometry>) {
        self.geometry = Some(geometry);
        self.occlusion.clear();
        self.room = RoomProbe::new(self.budget.room);
    }

    /// Removes the geometry: occlusion and the room stop (extended sources keep working).
    pub fn clear_geometry(&mut self) {
        self.geometry = None;
        self.occlusion.clear();
        self.room = RoomProbe::new(self.budget.room);
    }

    /// The installed geometry.
    pub fn geometry(&self) -> Option<&Arc<dyn AcousticGeometry>> {
        self.geometry.as_ref()
    }

    /// The smoothed room estimate around player 0.
    pub fn room(&self) -> &RoomEstimate {
        self.room.estimate()
    }

    /// The room reverb last handed to the mixer.
    pub fn room_mix(&self) -> Option<ReverbMix> {
        self.room_mix
    }

    /// Whether the room impulse response is registered and in use.
    pub fn room_ir_ready(&self) -> bool {
        self.ir_ready
    }

    /// The listener position the last update used.
    pub fn listener(&self) -> Vec3 {
        self.listener
    }

    /// The occlusion of `emitter` (smoothed loss), if it has a state.
    pub fn occlusion_of(&self, emitter: Entity) -> Option<SpectralLoss> {
        self.occlusion.get(&emitter).map(SpectralOcclusion::smoothed_loss)
    }

    /// Every emitter's occlusion, sorted by entity.
    pub fn occlusions(&self) -> Vec<(Entity, SpectralLoss)> {
        let mut out: Vec<_> = self
            .occlusion
            .iter()
            .map(|(e, s)| (*e, s.smoothed_loss()))
            .collect();
        out.sort_by_key(|(e, _)| *e);
        out
    }

    /// Every extended source's latest hearing, sorted by entity.
    pub fn hearings(&self) -> Vec<(Entity, ExtendedHearing)> {
        let mut out: Vec<_> = self.hearings.iter().map(|(e, h)| (*e, h.clone())).collect();
        out.sort_by_key(|(e, _)| *e);
        out
    }

    /// What the last update did.
    pub fn stats(&self) -> AcousticsFrameStats {
        self.stats
    }
}

/// Adds [`AudioAcoustics`] (at the platform's tier, unless one is already inserted) and
/// [`acoustics_update`] before the audio sync. Opt-in: without it the mixer is unchanged.
#[derive(Debug, Default, Clone, Copy)]
pub struct AcousticsPlugin;

impl Plugin for AcousticsPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<AudioAcoustics>().add_systems(
            PostUpdate,
            acoustics_update
                .after(PostUpdateSet::TransformPropagate)
                .before(PostUpdateSet::AudioSync),
        );
    }
}

type AcousticEmitterQuery<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static AudioEmitter,
        Option<&'static GlobalTransform>,
        Option<&'static Transform>,
        Option<&'static AudioExtendedSource>,
    ),
>;

/// `PostUpdate` system before `AudioSync` (added by [`AcousticsPlugin`]): extended sources, the
/// spectral occlusion fan and the room probe, within the tier's budget (see the module docs).
#[tracing::instrument(target = "regia_audio", skip_all, level = "trace")]
pub fn acoustics_update(
    time: Res<regia_app::Time>,
    acoustics: Option<ResMut<AudioAcoustics>>,
    audio: Option<ResMut<Audio>>,
    occlusion: Option<ResMut<AudioOcclusion>>,
    emitters: AcousticEmitterQuery,
) {
    let (Some(mut acoustics), Some(mut audio)) = (acoustics, audio) else {
        return;
    };
    let _span = tracing::debug_span!("acoustics_update").entered();
    let mut occlusion = occlusion;
    let dt = time.delta_secs();
    let acoustics = &mut *acoustics;
    acoustics.stats = AcousticsFrameStats {
        frames: acoustics.stats.frames + 1,
        room_ir_builds: acoustics.stats.room_ir_builds,
        ..AcousticsFrameStats::default()
    };
    let active = acoustics.enabled && acoustics.tier != AcousticsTier::Off;
    let listener = audio
        .listeners()
        .first()
        .map(|(_, f)| f.position)
        .unwrap_or(Vec3::ZERO);
    acoustics.listener = listener;
    let budget = acoustics.budget;

    // 1. Extended sources.
    let mut overrides: Vec<(Entity, ExtendedOverride)> = Vec::new();
    // Occlusion fan targets along each line source (equal-energy points of the creek).
    let mut targets: HashMap<Entity, Vec<Vec3>> = HashMap::new();
    let fan = budget.occlusion.rays_per_emitter;
    if active && budget.extended_enabled {
        let _span = tracing::trace_span!("acoustics_extended").entered();
        let mut seen = Vec::new();
        for (entity, emitter, _, _, source) in &emitters {
            let Some(AudioExtendedSource(source)) = source else {
                continue;
            };
            seen.push(entity);
            let taps = source.taps.min(budget.extended_taps.max(1));
            let stale = acoustics
                .extended
                .get(&entity)
                .is_none_or(|p| !p.source().same_with_taps(source, taps));
            if stale {
                let mut s = source.clone();
                s.taps = taps;
                match s.prepare() {
                    Some(p) => {
                        acoustics.extended.insert(entity, p);
                    }
                    None => {
                        acoustics.extended.remove(&entity);
                        continue;
                    }
                }
            }
            let Some(prepared) = acoustics.extended.get(&entity) else {
                continue;
            };
            let hearing = prepared.hear(listener, emitter.max_distance);
            if emitter.occlusion {
                targets.insert(entity, prepared.occlusion_targets(listener, fan));
            }
            acoustics.stats.extended_sources += 1;
            acoustics.stats.extended_segments += hearing.segments_tested;
            overrides.push((entity, ExtendedOverride::from_hearing(&hearing)));
            acoustics.hearings.insert(entity, hearing);
        }
        acoustics.extended.retain(|e, _| seen.contains(e));
        acoustics.hearings.retain(|e, _| seen.contains(e));
    } else {
        acoustics.extended.clear();
        acoustics.hearings.clear();
    }
    audio.set_extended_overrides(&overrides);

    // 2. Spectral occlusion.
    let geometry = acoustics.geometry.clone();
    match (&geometry, occlusion.as_deref_mut()) {
        (Some(geom), Some(occ)) if active && budget.occlusion_enabled => {
            let _span = tracing::trace_span!("acoustics_occlusion").entered();
            let mut candidates: Vec<(f32, Entity, Vec3, f32)> = emitters
                .iter()
                .filter(|(_, emitter, ..)| emitter.occlusion)
                .filter_map(|(entity, emitter, global, local, _)| {
                    let (position, spread) = match overrides.iter().find(|(e, _)| *e == entity) {
                        Some((_, o)) => (o.position, o.spread),
                        None => (crate::plugin::pose(global, local).0, 0.0),
                    };
                    let d = position.distance(listener);
                    (d.is_finite() && d < emitter.max_distance).then_some((d, entity, position, spread))
                })
                .collect();
            candidates.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
            candidates.truncate(budget.max_occluded_emitters);
            acoustics
                .occlusion
                .retain(|e, _| candidates.iter().any(|c| c.1 == *e));
            let n = candidates.len();
            let mut queries = budget.queries_per_frame;
            let mut spent_queries = 0usize;
            if n > 0 {
                let start = acoustics.cursor % n;
                let mut visited = 0;
                for k in 0..n {
                    if queries == 0 {
                        break;
                    }
                    let (_, entity, position, spread) = candidates[(start + k) % n];
                    let fan_targets = targets.get(&entity).map_or(&[][..], Vec::as_slice);
                    let settings = OcclusionSettings {
                        // A line samples itself (fan targets); an area a disk widened by its spread.
                        source_radius_m: budget.occlusion.source_radius_m
                            + if fan_targets.is_empty() { 3.0 * spread } else { 0.0 },
                        ..budget.occlusion
                    };
                    let state = acoustics.occlusion.entry(entity).or_default();
                    spent_queries += state.step_toward(
                        geom.as_ref(),
                        listener,
                        position,
                        fan_targets,
                        &settings,
                        &mut queries,
                    );
                    visited += 1;
                }
                acoustics.cursor = (start + visited.max(1)) % n;
            }
            acoustics.stats.occlusion_queries = spent_queries;
            acoustics.stats.occluded_emitters = n;
            let mut reports = Vec::with_capacity(n);
            for (_, entity, ..) in &candidates {
                if let Some(state) = acoustics.occlusion.get_mut(entity) {
                    state.smooth(dt, &budget.occlusion);
                    let loss = state.smoothed_loss();
                    if loss.fraction_blocked > 0.0 {
                        acoustics.stats.blocked_emitters += 1;
                    }
                    reports.push((*entity, loss));
                }
            }
            occ.set_spectral(reports);
        }
        (_, occ) => {
            acoustics.occlusion.clear();
            if let Some(occ) = occ {
                occ.set_spectral(Vec::new());
            }
        }
    }

    // 3. Room.
    match &geometry {
        Some(geom) if active && budget.room_enabled => {
            let mut rays = budget.room.rays_per_frame;
            let before = rays;
            let estimate = acoustics
                .room
                .step(geom.as_ref(), listener, dt, &mut rays)
                .clone();
            acoustics.stats.room_rays = before - rays;
            let mix = reverb_drive(&estimate);
            acoustics.room_mix = Some(mix);
            audio.set_room_reverb(Some(mix));
            // The room impulse response: rebuilt when the decay moved by 15 % or more, at most
            // once a second, on tiers that convolve.
            acoustics.ir_clock += dt.max(0.0);
            let convolves = budget.room_ir && audio.convolution_tier() != ConvolutionTier::Low;
            if convolves && estimate.answered >= estimate.planes.len().max(1) && estimate.enclosure > 0.05 {
                let t = estimate.rt60_mid();
                let moved = acoustics.ir_rt60 <= 0.0 || (t / acoustics.ir_rt60 - 1.0).abs() > 0.15;
                if moved && acoustics.ir_clock >= ROOM_IR_MIN_INTERVAL_SECS {
                    let max_secs = audio.convolution_tier().max_ir_secs();
                    let samples = room_impulse_response(&estimate, listener, 48_000, max_secs, 0x5eed);
                    match ImpulseResponse::mono(samples, 48_000)
                        .and_then(|ir| audio.register_impulse_response(ROOM_IR_NAME, ir))
                    {
                        Ok(()) => {
                            acoustics.ir_ready = true;
                            acoustics.ir_rt60 = t;
                            acoustics.ir_clock = 0.0;
                            acoustics.stats.room_ir_builds += 1;
                        }
                        Err(error) => {
                            tracing::debug!(target: "regia_audio", "room impulse response refused: {error}");
                            acoustics.ir_ready = false;
                        }
                    }
                }
            } else if !convolves {
                acoustics.ir_ready = false;
            }
            audio.set_room_ir(acoustics.ir_ready && estimate.enclosure > 0.05);
        }
        _ => {
            acoustics.room_mix = None;
            acoustics.ir_ready = false;
            audio.set_room_reverb(None);
            audio.set_room_ir(false);
        }
    }
}

/// A mono impulse response for `estimate` heard at `listener`: the direct impulse, the
/// listener-centred first-order reflections off the estimate's planes (a source at the listener:
/// delay `2d / c`, level from spreading over `2d` and the surface's mid-band absorption), then an
/// exponentially decaying noise tail at the mid-band RT60, low-passed by the estimate's damping.
/// Seeded and pure. Length: the RT60 (at most `max_secs`, at least 50 ms).
pub fn room_impulse_response(
    estimate: &RoomEstimate,
    listener: Vec3,
    sample_rate: u32,
    max_secs: f32,
    seed: u64,
) -> Vec<f32> {
    let rate = sample_rate.max(8_000) as f32;
    let t60 = estimate.rt60_mid().clamp(0.05, max_secs.max(0.05));
    let len = ((t60 * rate) as usize).max(64);
    let mut ir = vec![0.0f32; len];
    ir[0] = 1.0;
    // Reflections of a source standing at the listener.
    let source = listener + Vec3::new(0.0, 0.0, -0.01);
    for r in early_reflections(listener, source, &estimate.planes, None) {
        let at = (r.delay_s * rate) as usize;
        if at < len {
            ir[at] += 10f32.powf(r.gain_db[1] / 20.0) * 0.5;
        }
    }
    // Tail from the mean free time onward, scaled so its energy relative to the direct impulse is
    // the diffuse-field ratio reverb_drive uses.
    let start = ((estimate.mean_free_path_m.max(1.0) / crate::spatial::SPEED_OF_SOUND) * rate) as usize;
    let level = 10f32.powf(reverb_drive(estimate).send_db / 20.0) * estimate.enclosure.clamp(0.0, 1.0);
    let decay = (-6.907_755 / (t60 * rate)).exp(); // 60 dB over T60 in amplitude: ln(1000)
    let damping = estimate.damping().clamp(0.0, 0.95);
    let mut x = seed | 1;
    let mut lp = 0.0f32;
    let mut amp = level * 0.05;
    for s in ir.iter_mut().skip(start.min(len)) {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let noise = ((x >> 40) as f32 / (1u64 << 24) as f32) * 2.0 - 1.0;
        lp += (noise - lp) * (1.0 - damping * 0.9);
        *s += lp * amp;
        amp *= decay;
    }
    ir
}

#[cfg(test)]
mod tests {
    use super::super::geometry::{AcousticMaterial, AcousticPrimitives, OpenFace};
    use super::super::room::RoomProbeSettings;
    use super::*;

    fn cave_estimate() -> RoomEstimate {
        let geom = AcousticPrimitives::new()
            .with_ground(0.0, AcousticMaterial::Earth)
            .with_cave(
                Vec3::new(0.0, 2.0, -10.0),
                Vec3::new(3.0, 2.0, 10.0),
                2.0,
                AcousticMaterial::WetRock,
                OpenFace::PosZ,
            );
        let mut probe = RoomProbe::new(RoomProbeSettings::default());
        for _ in 0..16 {
            let mut budget = usize::MAX;
            probe.step(&geom, Vec3::new(0.0, 1.7, -12.0), 1.0 / 60.0, &mut budget);
        }
        probe.raw().clone()
    }

    #[test]
    fn room_ir_rings_for_its_rt60_and_starts_with_the_direct_sound() {
        let estimate = cave_estimate();
        let ir = room_impulse_response(&estimate, Vec3::new(0.0, 1.7, -12.0), 48_000, 2.0, 7);
        assert_eq!(ir[0], 1.0);
        assert!(ir.len() <= 96_000 && ir.len() >= 2400);
        assert_eq!(
            ir,
            room_impulse_response(&estimate, Vec3::new(0.0, 1.7, -12.0), 48_000, 2.0, 7)
        );
        // Energy decays: the last tenth is far below the first tenth of the tail.
        let tenth = ir.len() / 10;
        let e = |r: &[f32]| r.iter().map(|v| v * v).sum::<f32>();
        assert!(e(&ir[ir.len() - tenth..]) < e(&ir[1..tenth]) * 0.01);
        assert!(ir.iter().all(|v| v.is_finite()));
    }

    #[test]
    fn extended_override_widens_and_lifts_the_emitter() {
        let emitter = AudioEmitter::default();
        let o = ExtendedOverride {
            position: Vec3::ZERO,
            spread: 1.0,
            gain_db: 6.0,
            pitch: 1.02,
        };
        let applied = o.apply(&emitter);
        assert!((applied.spatial_blend - emitter.spatial_blend * 0.4).abs() < 1e-6);
        assert!((applied.volume_db - emitter.volume_db - 6.0).abs() < 1e-6);
        assert!((applied.pitch - emitter.pitch * 1.02).abs() < 1e-6);
        let broken = ExtendedOverride {
            gain_db: f32::NAN,
            pitch: f32::NAN,
            ..o
        };
        let applied = broken.apply(&emitter);
        assert_eq!(applied.volume_db, emitter.volume_db);
        assert_eq!(applied.pitch, emitter.pitch);
    }

    #[test]
    fn tier_switch_resets_the_budget() {
        let mut a = AudioAcoustics::new(AcousticsTier::Desktop);
        a.budget.queries_per_frame = 7;
        a.set_tier(AcousticsTier::Phone);
        assert_eq!(a.budget, AcousticsTier::Phone.budget());
        assert_eq!(a.tier(), AcousticsTier::Phone);
        a.set_geometry(Arc::new(AcousticPrimitives::new().with_cave(
            Vec3::ZERO,
            Vec3::splat(2.0),
            1.0,
            AcousticMaterial::Rock,
            OpenFace::PosX,
        )));
        assert!(a.geometry().is_some());
        a.clear_geometry();
        assert!(a.geometry().is_none());
    }

    /// A tier with fewer taps than the source asks for prepares it once, not on every frame.
    #[test]
    fn a_source_with_capped_taps_is_prepared_once() {
        for tier in [AcousticsTier::Phone, AcousticsTier::Deck, AcousticsTier::Desktop] {
            let mut app = regia_app::App::new();
            app.insert_resource(regia_app::Time::default());
            app.insert_resource(Audio::new(&crate::AudioSettings {
                headless: true,
                ..Default::default()
            }));
            app.insert_resource(AudioAcoustics::new(tier));
            let creek = ExtendedSource::line([Vec3::ZERO, Vec3::X * 40.0]);
            let entity = app
                .world_mut()
                .spawn((AudioEmitter::default(), AudioExtendedSource(creek.clone())))
                .id();
            app.add_systems(regia_app::PostUpdate, acoustics_update);
            // The points of the prepared copy keep their place in memory while it is kept.
            let points = |app: &regia_app::App| {
                let source = app.world().resource::<AudioAcoustics>().extended[&entity].source();
                match &source.shape {
                    super::super::ExtendedShape::Line { points, .. } => points.as_ptr(),
                    super::super::ExtendedShape::Area { .. } => std::ptr::null(),
                }
            };
            app.update();
            let first = points(&app);
            let mut spacers = Vec::new();
            for _ in 0..4 {
                spacers.push(creek.clone());
                app.update();
                assert_eq!(points(&app), first, "{tier:?}: prepared again");
            }
            // A change of the source is still seen.
            app.world_mut()
                .entity_mut(entity)
                .insert(AudioExtendedSource(ExtendedSource {
                    variation_db: 0.0,
                    ..creek
                }));
            app.update();
            let extended = &app.world().resource::<AudioAcoustics>().extended;
            assert_eq!(extended[&entity].source().variation_db, 0.0, "{tier:?}");
        }
    }
}
