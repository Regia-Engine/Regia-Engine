// SPDX-License-Identifier: MPL-2.0
//! Spatial acoustics from the world (ADR-11235, `docs/specs/16-audio.md` § 3g):
//!
//! 1. **Extended sources** ([`ExtendedSource`], [`AudioExtendedSource`]): line and area emitters
//!    (a creek, a shore, a grass field) heard from their nearest point, at the level of the line
//!    integral, with a spread that widens as the listener approaches and a per-cell variation.
//! 2. **Partial, frequency-dependent occlusion with diffraction** ([`SpectralOcclusion`]): a
//!    budgeted, amortised fan of rays per emitter, mass-law transmission per material and edge
//!    diffraction (Maekawa / Kurze–Anderson) around obstacles; highs drop first.
//! 3. **Geometry-derived room acoustics** ([`RoomProbe`]): a ray probe around the listener
//!    estimates enclosure, volume and surface materials, drives the reverb (Eyring RT60, density,
//!    damping) and first-order image-source early reflections; authored reverb zones override it.
//! 4. **Budgets per tier** ([`AcousticsTier`]): desktop, Steam Deck, phone, off.
//!
//! The geometry is anything implementing [`AcousticGeometry`]; [`AcousticPrimitives`] is the
//! analytic scene used by tests, the listening demo and games that place occluders by hand.
//! Install one on [`AudioAcoustics`] and add [`AcousticsPlugin`]. The audio thread never queries
//! geometry: the [`acoustics_update`] system answers on the game thread within its budget and
//! hands the mixer smoothed parameters a frame late (kira tweens them further).

mod extended;
mod geometry;
mod render;
mod room;
mod spectral;
mod system;

pub use extended::{
    CHUNK as EXTENDED_CHUNK, ExtendedHearing, ExtendedShape, ExtendedSource, ExtendedTap, MAX_AREA_SAMPLES,
    MAX_TAPS, PreparedSource,
};
pub use geometry::{
    AcousticGeometry, AcousticHit, AcousticMaterial, AcousticPrimitive, AcousticPrimitives, BAND_HZ, Bands,
    Crossing, MAX_TRANSMISSION_LOSS_DB, OpenFace, PrimitiveShape,
};
pub use render::{
    CreekScenario, ListenerPath, RENDER_RATE, RenderMode, RenderedScenario, ScenarioMetrics, render_scenario,
    write_wav_stereo,
};
pub use room::{
    AIR_ATTENUATION_PER_M, EarlyReflection, MAX_EARLY_REFLECTIONS, MAX_LINEAR_RATE_PER_SEC,
    MAX_LOG_RATE_PER_SEC, MAX_PROBE_DIRECTIONS, RT60_RANGE, ReflectorPlane, RoomEstimate, RoomProbe,
    RoomProbeSettings, early_reflections, fibonacci_sphere,
};
pub use spectral::{
    MAX_BARRIER_DB, MAX_FAN_RAYS, MAX_OCCLUSION_DB, OcclusionSettings, RayResult, SpectralLoss,
    SpectralOcclusion, barrier_attenuation_db, cast_ray, combine as combine_occlusion, cutoff_for_excess,
    diffraction_loss_db, fan_point, find_detours,
};
pub use system::{
    AcousticsFrameStats, AcousticsPlugin, AudioAcoustics, AudioExtendedSource, ExtendedOverride,
    ROOM_IR_NAME, acoustics_update, room_impulse_response,
};

use crate::reverb_zone::ReverbMix;

/// How much acoustics work a platform does each frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum AcousticsTier {
    /// No acoustics: emitters keep the single-ray occlusion and authored zones only.
    Off,
    /// Phones: a 4-ray fan, side edges only, a 32-direction room probe, two reflections, no room
    /// impulse response.
    Phone,
    /// Handheld PCs (Steam Deck): a 6-ray fan, three edges, a 64-direction probe, four reflections.
    Deck,
    /// Desktop: an 8-ray fan, three edges, a 96-direction probe, six reflections.
    #[default]
    Desktop,
}

impl AcousticsTier {
    /// Every tier, cheapest first.
    pub const ALL: [Self; 4] = [Self::Off, Self::Phone, Self::Deck, Self::Desktop];

    /// The snake_case name (agent protocol, editor).
    pub fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Phone => "phone",
            Self::Deck => "deck",
            Self::Desktop => "desktop",
        }
    }

    /// The tier named `name`.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|t| t.name() == name)
    }

    /// The tier for the platform this build targets: phone on Android and iOS, desktop
    /// elsewhere (a Steam Deck build selects [`AcousticsTier::Deck`] at run time).
    pub fn platform_default() -> Self {
        if cfg!(any(target_os = "android", target_os = "ios")) {
            Self::Phone
        } else {
            Self::Desktop
        }
    }

    /// The budget of this tier.
    pub fn budget(self) -> AcousticsBudget {
        let occlusion = |rays, edges| OcclusionSettings {
            rays_per_emitter: rays,
            edge_directions: edges,
            ..OcclusionSettings::default()
        };
        let room = |directions, rays_per_frame, early| RoomProbeSettings {
            directions,
            rays_per_frame,
            early_reflections: early,
            ..RoomProbeSettings::default()
        };
        match self {
            Self::Off => AcousticsBudget {
                occlusion_enabled: false,
                occlusion: occlusion(1, 0),
                queries_per_frame: 0,
                max_occluded_emitters: 0,
                room_enabled: false,
                room: room(8, 0, 0),
                room_ir: false,
                extended_enabled: false,
                extended_taps: 1,
            },
            Self::Phone => AcousticsBudget {
                occlusion_enabled: true,
                occlusion: occlusion(4, 2),
                queries_per_frame: 96,
                max_occluded_emitters: 16,
                room_enabled: true,
                room: room(32, 8, 2),
                room_ir: false,
                extended_enabled: true,
                extended_taps: 1,
            },
            Self::Deck => AcousticsBudget {
                occlusion_enabled: true,
                occlusion: occlusion(6, 3),
                queries_per_frame: 256,
                max_occluded_emitters: 32,
                room_enabled: true,
                room: room(64, 16, 4),
                room_ir: true,
                extended_enabled: true,
                extended_taps: 2,
            },
            Self::Desktop => AcousticsBudget {
                occlusion_enabled: true,
                occlusion: occlusion(8, 3),
                queries_per_frame: 512,
                max_occluded_emitters: 64,
                room_enabled: true,
                room: room(96, 24, 6),
                room_ir: true,
                extended_enabled: true,
                extended_taps: 3,
            },
        }
    }
}

/// The per-frame acoustics budget of a tier ([`AcousticsTier::budget`]); every field may be
/// overridden on [`AudioAcoustics::budget`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AcousticsBudget {
    /// Partial, frequency-dependent occlusion on.
    pub occlusion_enabled: bool,
    /// How occlusion samples and smooths.
    pub occlusion: OcclusionSettings,
    /// Segment queries per frame for occlusion (fan rays plus edge searches), all emitters.
    pub queries_per_frame: usize,
    /// Most emitters that keep an occlusion state (the nearest first).
    pub max_occluded_emitters: usize,
    /// Geometry-derived room acoustics on.
    pub room_enabled: bool,
    /// How the room probe samples (its `rays_per_frame` is the room's per-frame budget).
    pub room: RoomProbeSettings,
    /// Render the estimated room (early reflections and tail) as an impulse response for the
    /// zone convolver (needs a convolution tier above `Low`).
    pub room_ir: bool,
    /// Extended sources on (off: they play at their entity's position).
    pub extended_enabled: bool,
    /// Decorrelated taps an extended source reports.
    pub extended_taps: usize,
}

/// The reverb a room estimate asks for: weight = enclosure, feedback from the mid-band RT60
/// (`10^(−3 τ / T)` for the reverb's ~30 ms comb loop), damping from the high/low RT60 ratio,
/// level from the diffuse-field ratio `T / V` and width from the mean free path.
pub fn reverb_drive(estimate: &RoomEstimate) -> ReverbMix {
    let t = estimate.rt60_mid().max(RT60_RANGE.0);
    let feedback = 10f32.powf(-3.0 * 0.03 / t).clamp(0.2, 0.96);
    // Reverberant-to-direct energy grows with T / V (diffuse field, A = 0.161 V / T); +16 dB puts a
    // 480 m³ wet cave with a 5 s decay near −4 dB.
    let ratio = t / estimate.volume_m3.max(1.0);
    let send_db = (10.0 * ratio.max(1e-9).log10() + 16.0).clamp(-30.0, 0.0);
    ReverbMix {
        weight: estimate.enclosure.clamp(0.0, 1.0),
        send_db,
        feedback,
        damping: estimate.damping().clamp(0.05, 0.9),
        stereo_width: (0.4 + estimate.mean_free_path_m / 10.0).clamp(0.4, 1.0),
    }
}

/// The derived room reverb under an authored zone mix: the authored mix's weight `w` wins that
/// share (every parameter interpolates toward it), the room keeps the rest. No authored mix:
/// the room alone; no room: the authored mix unchanged.
pub fn blend_reverb(room: Option<ReverbMix>, authored: Option<ReverbMix>) -> Option<ReverbMix> {
    match (room, authored) {
        (None, a) => a,
        (Some(r), None) => Some(r),
        (Some(r), Some(a)) => {
            let w = a.weight.clamp(0.0, 1.0);
            let lerp = |x: f32, y: f32| x + (y - x) * w;
            Some(ReverbMix {
                weight: w + (1.0 - w) * r.weight.clamp(0.0, 1.0),
                send_db: lerp(r.send_db, a.send_db),
                feedback: lerp(r.feedback, a.feedback),
                damping: lerp(r.damping, a.damping),
                stereo_width: lerp(r.stereo_width, a.stereo_width),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiers_scale_their_budgets() {
        let [off, phone, deck, desktop] = AcousticsTier::ALL.map(AcousticsTier::budget);
        assert!(!off.occlusion_enabled && !off.room_enabled && !off.extended_enabled);
        assert!(
            phone.queries_per_frame < deck.queries_per_frame
                && deck.queries_per_frame < desktop.queries_per_frame
        );
        assert!(
            phone.room.directions < deck.room.directions && deck.room.directions < desktop.room.directions
        );
        assert!(phone.occlusion.rays_per_emitter < desktop.occlusion.rays_per_emitter);
        assert!(!phone.room_ir && desktop.room_ir);
        for t in AcousticsTier::ALL {
            assert_eq!(AcousticsTier::from_name(t.name()), Some(t));
        }
        assert_eq!(AcousticsTier::from_name("console"), None);
    }

    #[test]
    fn a_long_decay_drives_a_long_reverb_and_authored_zones_win() {
        let mut cave = RoomEstimate::OPEN_FIELD;
        cave.enclosure = 1.0;
        cave.volume_m3 = 480.0;
        cave.rt60_s = [5.5, 5.0, 3.0];
        cave.mean_free_path_m = 4.0;
        let mut small = cave.clone();
        small.rt60_s = [0.4, 0.4, 0.3];
        small.volume_m3 = 60.0;
        let (c, s) = (reverb_drive(&cave), reverb_drive(&small));
        assert!(c.feedback > s.feedback && c.feedback <= 0.96);
        assert!(
            c.damping > s.damping,
            "the cave's highs decay faster relative to its lows"
        );
        assert!((c.send_db - -3.9).abs() < 0.5, "{}", c.send_db);
        assert_eq!(reverb_drive(&RoomEstimate::OPEN_FIELD).weight, 0.0);
        // A fully weighted authored zone replaces the room; half weight lands halfway.
        let authored = ReverbMix {
            weight: 1.0,
            send_db: -10.0,
            feedback: 0.5,
            damping: 0.5,
            stereo_width: 0.5,
        };
        assert_eq!(blend_reverb(Some(c), Some(authored)), Some(authored));
        let half = blend_reverb(
            Some(c),
            Some(ReverbMix {
                weight: 0.5,
                ..authored
            }),
        )
        .expect("mix");
        assert!((half.feedback - (c.feedback + 0.5) * 0.5).abs() < 1e-5);
        assert_eq!(blend_reverb(None, Some(authored)), Some(authored));
        assert_eq!(blend_reverb(Some(c), None), Some(c));
        assert_eq!(blend_reverb(None, None), None);
    }
}
