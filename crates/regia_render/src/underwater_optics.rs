// SPDX-License-Identifier: MIT
// Portions ported from Swash (https://github.com/Zicore/swash, commit 339d120),
// Copyright (c) 2026 Zicore, MIT license.
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
// SOFTWARE.

//! Underwater optics (ADR-14838, ADR-16507): fitted water-optics presets, camera submersion state,
//! and marine snow particulates.
//!
//! - **Fitted water-optics presets (D2).** [`WaterOpticsPreset`] provides real-water RGB
//!   absorption and scattering curves (`Lagoon`, `Atlantic`, `Emerald`, ported from Swash
//!   `optics.ts`, plus `Tropical` for warm, very clear reef coves — turquoise over pale coral
//!   sand, deep blue past a reef drop-off), parameterized by `clarity` (`0..=1`) and mirrored by
//!   the analytic water-medium integral [`under_haze`] (from Swash `optics.wgsl`). Existing
//!   defaults (`FogSettings::default()`, `UnderwaterFog::default()`, `WaterLook::default()`) stay
//!   unchanged until a preset is selected.
//! - **The underwater flag.** [`WaterCamera`] tracks every tick whether the active camera's eye is
//!   under water, how deep, and whether it just crossed the surface. [`update_water_camera`] fills
//!   it in `PostUpdate` from [`WaterBodySubmersion`] (published by `regia_terrain` when a
//!   water body's underwater view is enabled), [`WaterVolume`] boxes, or a forced
//!   [`crate::FogSettings::underwater`]. The audio bridge in `regia` switches the underwater audio
//!   snapshot on it.
//! - **Particulates (marine snow).** Stateless instanced quads in a world-anchored box wrapped
//!   around the eye, lit by downwelling sun and sky light and attenuated by Beer–Lambert
//!   transmittance.
//! - **Single shaft implementation (ADR-16507).** Underwater sun shafts and caustics live solely
//!   in `regia_terrain::water_body` (`caustics.rs` / `caustics_gpu.rs`, ADR-2432 / ADR-3251 /
//!   ADR-15783). This module does not run a duplicate shaft pass.

use std::sync::{Arc, Mutex};

use regia_app::prelude::*;
use regia_scene::GlobalTransform;
use serde::{Deserialize, Serialize};

use crate::translucent::{LayerCamera, TranslucentLayer};
use crate::{Camera, RenderProfilePreset, RenderSettings, RenderTarget, UnderwaterFog, WaterVolume};

/// Refractive index of water used to bend light at the surface.
pub const WATER_IOR: f32 = 1.333;
/// The animation clock wraps to this many seconds, so `f32` time keeps its precision.
pub const UNDERWATER_LOOP_S: f64 = 512.0;
/// The most particulates one frame draws, whatever the settings ask.
pub const MAX_PARTICULATES: u32 = 65_536;
/// Default clarity pivot of the Swash optics curve (`0` = murky, `0.7` = default, `1` = very clear).
pub const DEFAULT_CLARITY: f32 = 0.7;
/// Default clarity for the warm tropical reef preset.
pub const TROPICAL_DEFAULT_CLARITY: f32 = 0.85;
/// Suspended sand and silt scattering per metre at clarity 0 (Swash `optics.ts`).
pub const SILT_SCATTER: [f32; 3] = [0.57, 0.60, 0.63];
/// Suspended sand and silt absorption per metre at clarity 0 (Swash `optics.ts`).
pub const SILT_ABSORB: [f32; 3] = [0.05, 0.07, 0.12];

/// Fitted optical presets for seawater (Swash `optics.ts` + warm tropical cove preset).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize, Reflect)]
#[serde(rename_all = "snake_case")]
pub enum WaterOpticsPreset {
    /// Warm coastal lagoon (Swash default fit): olive-teal over shallow sand, clear blue at depth.
    #[default]
    Lagoon,
    /// Colder, particle-rich temperate ocean: blue-grey open water.
    Atlantic,
    /// Yellow-matter coastal water: blue absorbed faster, green open water.
    Emerald,
    /// Warm, very clear tropical cove: luminous turquoise over pale coral sand and deep sapphire
    /// blue past a reef drop-off.
    Tropical,
}

impl WaterOpticsPreset {
    /// Wire name used on the agent protocol and in config files.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Lagoon => "lagoon",
            Self::Atlantic => "atlantic",
            Self::Emerald => "emerald",
            Self::Tropical => "tropical",
        }
    }

    /// Parses a wire name (`"lagoon"`, `"atlantic"`, `"emerald"`, `"tropical"`).
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "lagoon" => Some(Self::Lagoon),
            "atlantic" => Some(Self::Atlantic),
            "emerald" => Some(Self::Emerald),
            "tropical" => Some(Self::Tropical),
            _ => None,
        }
    }

    /// All supported preset names.
    pub const ALL_NAMES: &'static [&'static str] = &["lagoon", "atlantic", "emerald", "tropical"];

    /// Recommended clarity for this preset (`0.7` for Swash presets, `0.85` for `Tropical`).
    #[must_use]
    pub const fn default_clarity(self) -> f32 {
        match self {
            Self::Tropical => TROPICAL_DEFAULT_CLARITY,
            Self::Lagoon | Self::Atlantic | Self::Emerald => DEFAULT_CLARITY,
        }
    }

    /// Base per-metre absorption and scattering at `clarity = 0.7`.
    #[must_use]
    pub const fn base_optics(self) -> WaterOptics {
        match self {
            Self::Lagoon => WaterOptics {
                absorption: [0.204, 0.032, 0.054],
                scattering: [0.0056, 0.0155, 0.115],
            },
            Self::Atlantic => WaterOptics {
                absorption: [0.228, 0.042, 0.075],
                scattering: [0.010, 0.026, 0.115],
            },
            Self::Emerald => WaterOptics {
                absorption: [0.215, 0.030, 0.085],
                scattering: [0.010, 0.028, 0.085],
            },
            // Warm, very clear tropical water: strong red absorption + very low green/blue
            // absorption give bright turquoise over pale coral sand, while low-red, strongly
            // blue-biased scattering turns deep water past a reef drop-off into deep blue.
            Self::Tropical => WaterOptics {
                absorption: [0.30, 0.024, 0.020],
                scattering: [0.0022, 0.013, 0.056],
            },
        }
    }

    /// Optics evaluated at [`Self::default_clarity`].
    #[must_use]
    pub fn optics(self) -> WaterOptics {
        water_optics(self, self.default_clarity())
    }
}

/// Per-metre optical coefficients of a water body, shared by views from above and below.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Reflect)]
#[serde(default)]
pub struct WaterOptics {
    /// Spectral absorption coefficient (1/m) for red, green and blue.
    pub absorption: [f32; 3],
    /// Spectral scattering coefficient (1/m) for red, green and blue.
    pub scattering: [f32; 3],
}

impl Default for WaterOptics {
    fn default() -> Self {
        water_optics(WaterOpticsPreset::Lagoon, DEFAULT_CLARITY)
    }
}

impl WaterOptics {
    /// Adds the absorption and scattering of suspended sediment. One unit of optical
    /// load adds the silt component of the murkiest clarity setting.
    #[must_use]
    pub fn with_sediment(self, load: f32) -> Self {
        if !load.is_finite() || load <= 0.0 {
            return self;
        }
        let load = load.min(4.0);
        Self {
            absorption: std::array::from_fn(|i| self.absorption[i] + SILT_ABSORB[i] * load),
            scattering: std::array::from_fn(|i| self.scattering[i] + SILT_SCATTER[i] * load),
        }
    }

    /// Total beam extinction (`absorption + scattering`, 1/m).
    #[must_use]
    pub fn extinction(self) -> [f32; 3] {
        [
            self.absorption[0] + self.scattering[0],
            self.absorption[1] + self.scattering[1],
            self.absorption[2] + self.scattering[2],
        ]
    }

    /// Distance in metres at which a dark object fades into the water (2% contrast, green channel).
    #[must_use]
    pub fn visibility_m(self) -> f32 {
        visibility_m(self)
    }

    /// Asymptotic open-water medium color for [`UnderwaterFog`] under daylight illumination,
    /// matching [`under_haze`] at infinite horizontal reach.
    #[must_use]
    pub fn open_water_color(self) -> [f32; 3] {
        let ext = self.extinction();
        let fade = [
            self.absorption[0] + 0.35 * self.scattering[0],
            self.absorption[1] + 0.35 * self.scattering[1],
            self.absorption[2] + 0.35 * self.scattering[2],
        ];
        // Horizontal look at shallow depth: radiance scales as scatter / (loss + 1.25 * fade).
        let raw = [
            self.scattering[0] / (ext[0] + 1.25 * fade[0]).max(1e-4),
            self.scattering[1] / (ext[1] + 1.25 * fade[1]).max(1e-4),
            self.scattering[2] / (ext[2] + 1.25 * fade[2]).max(1e-4),
        ];
        let peak = raw[0].max(raw[1]).max(raw[2]).max(1e-4);
        let scale = 0.28 / peak;
        [
            (raw[0] * scale).clamp(0.0, 1.0),
            (raw[1] * scale).clamp(0.0, 1.0),
            (raw[2] * scale).clamp(0.0, 1.0),
        ]
    }

    /// Builds an enabled [`UnderwaterFog`] whose Beer–Lambert extinction and in-scatter color
    /// match these optics.
    #[must_use]
    pub fn to_underwater_fog(self) -> UnderwaterFog {
        UnderwaterFog::new(self.extinction(), self.open_water_color())
    }
}

/// Evaluates a fitted water-optics preset at `clarity` in `0.0..=1.0` (`0` = murky silt,
/// `0.7` = preset reference, `1.0` = very clear). Ported from Swash `optics.ts`.
#[must_use]
pub fn water_optics(preset: WaterOpticsPreset, clarity: f32) -> WaterOptics {
    let base = preset.base_optics();
    let c = clarity.clamp(0.0, 1.0);
    // Clearer than 0.7: fewer fine particles. Murkier: grey sediment absorption and scattering.
    let fine = 1.0 - 0.55 * ((c - 0.7).max(0.0) / 0.3);
    let silt = ((0.7 - c).max(0.0) / 0.7).powf(1.5);
    WaterOptics {
        absorption: [
            base.absorption[0] + SILT_ABSORB[0] * silt,
            base.absorption[1] + SILT_ABSORB[1] * silt,
            base.absorption[2] + SILT_ABSORB[2] * silt,
        ],
        scattering: [
            base.scattering[0] * fine + SILT_SCATTER[0] * silt,
            base.scattering[1] * fine + SILT_SCATTER[1] * silt,
            base.scattering[2] * fine + SILT_SCATTER[2] * silt,
        ],
    }
}

/// Distance in metres at which a dark object fades into the water (2% contrast in green).
/// Ported from Swash `optics.ts`.
#[must_use]
pub fn visibility_m(optics: WaterOptics) -> f32 {
    50.0_f32.ln() / (optics.absorption[1] + optics.scattering[1]).max(1e-5)
}

/// Parameters of the underwater radiative medium (CPU mirror of `under_Medium` in Swash
/// `optics.wgsl`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UnderMedium {
    /// Absorption per metre.
    pub absorb: [f32; 3],
    /// Scattering per metre.
    pub scatter: [f32; 3],
    /// Unit direction toward the sun below the surface (refracted).
    pub sun: [f32; 3],
    /// Sunlight just below the surface across its rays (scene linear).
    pub beam: [f32; 3],
    /// Skylight just below the surface on a horizontal plane (scene linear).
    pub sky: [f32; 3],
    /// Mean reflectance of the seabed lighting the column from below.
    pub bed: [f32; 3],
}

/// Result of integrating water radiance along a ray segment (CPU mirror of `under_Haze` in
/// Swash `optics.wgsl`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UnderHaze {
    /// Radiance scattered into the ray.
    pub light: [f32; 3],
    /// Transmittance for whatever lies behind the segment.
    pub keep: [f32; 3],
}

/// Fresnel reflectance from air into water for the cosine of the incidence angle in air.
#[must_use]
pub fn under_fresnel_down(cosine: f32) -> f32 {
    let c = cosine.clamp(0.0, 1.0);
    let g = (WATER_IOR * WATER_IOR - 1.0 + c * c).sqrt();
    let a = (g - c) / (g + c);
    let b = (c * (g + c) - 1.0) / (c * (g - c) + 1.0);
    0.5 * a * a * (1.0 + b * b)
}

/// Fresnel reflectance from water into air for the cosine in water (`1.0` beyond the critical
/// angle).
#[must_use]
pub fn under_fresnel_up(cosine: f32) -> f32 {
    let c = cosine.clamp(0.0, 1.0);
    let out = 1.0 - WATER_IOR * WATER_IOR * (1.0 - c * c);
    if out <= 0.0 {
        return 1.0;
    }
    let t = out.sqrt();
    let s = (WATER_IOR * c - t) / (WATER_IOR * c + t);
    let p = (c - WATER_IOR * t) / (c + WATER_IOR * t);
    0.5 * (s * s + p * p)
}

/// Unit direction toward the sun after refraction at level water (Swash `optics.wgsl`).
#[must_use]
pub fn under_sun_below(sun: [f32; 3]) -> [f32; 3] {
    let hx = sun[0] / WATER_IOR;
    let hz = sun[2] / WATER_IOR;
    [hx, (1.0 - (hx * hx + hz * hz)).max(0.0).sqrt(), hz]
}

/// Constructs an [`UnderMedium`] from above-surface lighting (Swash `optics.wgsl`).
#[must_use]
pub fn under_medium(
    absorb: [f32; 3],
    scatter: [f32; 3],
    bed: [f32; 3],
    sun: [f32; 3],
    sunlight: [f32; 3],
    skylight: [f32; 3],
) -> UnderMedium {
    let below = under_sun_below(sun);
    let into = sun[1].max(0.0) * (1.0 - under_fresnel_down(sun[1])) / below[1].max(1e-4);
    UnderMedium {
        absorb,
        scatter,
        sun: below,
        beam: [sunlight[0] * into, sunlight[1] * into, sunlight[2] * into],
        sky: [skylight[0] * 0.934, skylight[1] * 0.934, skylight[2] * 0.934],
        bed,
    }
}

/// Downwelling diffuse attenuation per metre (forward-scattered light is retained).
#[must_use]
pub fn under_fade(m: &UnderMedium) -> [f32; 3] {
    [
        m.absorb[0] + 0.35 * m.scatter[0],
        m.absorb[1] + 0.35 * m.scatter[1],
        m.absorb[2] + 0.35 * m.scatter[2],
    ]
}

/// Sunlight remaining at `depth` metres below the surface, across its rays.
#[must_use]
pub fn under_sun_at(m: &UnderMedium, depth: f32) -> [f32; 3] {
    let fade = under_fade(m);
    let path = depth.max(0.0) / m.sun[1].max(1e-4);
    [
        m.beam[0] * (-fade[0] * path).exp(),
        m.beam[1] * (-fade[1] * path).exp(),
        m.beam[2] * (-fade[2] * path).exp(),
    ]
}

/// Skylight remaining at `depth` metres below the surface, on a horizontal plane.
#[must_use]
pub fn under_sky_at(m: &UnderMedium, depth: f32) -> [f32; 3] {
    let fade = under_fade(m);
    let path = 1.25 * depth.max(0.0);
    [
        m.sky[0] * (-fade[0] * path).exp(),
        m.sky[1] * (-fade[1] * path).exp(),
        m.sky[2] * (-fade[2] * path).exp(),
    ]
}

/// The Henyey–Greenstein phase function (1/sr).
#[must_use]
pub fn hg_phase(cos_theta: f32, g: f32) -> f32 {
    let denom = (1.0 + g * g - 2.0 * g * cos_theta).max(1e-4);
    (1.0 - g * g) / (4.0 * std::f32::consts::PI * denom * denom.sqrt())
}

/// Multi-lobe phase function for light scattered out of the sun beam per metre (Swash `optics.wgsl`).
#[must_use]
pub fn under_glow(scatter: [f32; 3], cosine: f32) -> [f32; 3] {
    let grey = (scatter[0] + scatter[1] + scatter[2]) / 3.0;
    let broad = 0.66 * hg_phase(cosine, 0.22);
    let forward = 0.26 * hg_phase(cosine, 0.74) + 0.14 * hg_phase(cosine, 0.93);
    [
        scatter[0] * broad + grey * forward,
        scatter[1] * broad + grey * forward,
        scatter[2] * broad + grey * forward,
    ]
}

/// Phase function for diffuse skylight in water (mean `1 / 4π`, brightest looking up).
#[must_use]
pub fn under_sky_phase(up: f32) -> f32 {
    let s = 0.5 + 0.5 * up;
    (0.35 + 1.95 * s * s) / (4.0 * std::f32::consts::PI)
}

/// Integral of `exp(-rate * t)` over `0..reach` per channel, stable near `rate * reach == 0`.
#[must_use]
pub fn under_path(rate: [f32; 3], reach: f32) -> [f32; 3] {
    let mut out = [0.0; 3];
    for i in 0..3 {
        let x = rate[i] * reach;
        out[i] = if x.abs() < 0.02 {
            reach * (1.0 - 0.5 * x * (1.0 - x / 3.0))
        } else {
            (1.0 - (-x).exp()) / rate[i]
        };
    }
    out
}

/// Closed-form in-water radiance and transmittance from an eye `depth` metres below the surface
/// along unit direction `dir` over `reach` metres (Swash `optics.wgsl`).
#[must_use]
pub fn under_haze(m: &UnderMedium, dir: [f32; 3], depth: f32, reach: f32) -> UnderHaze {
    let loss = [
        m.absorb[0] + m.scatter[0],
        m.absorb[1] + m.scatter[1],
        m.absorb[2] + m.scatter[2],
    ];
    let fade = under_fade(m);
    let d = depth.max(0.0);
    let sun_y = m.sun[1].max(1e-4);
    let sun_rate = [fade[0] / sun_y, fade[1] / sun_y, fade[2] / sun_y];
    let sky_rate = [fade[0] * 1.25, fade[1] * 1.25, fade[2] * 1.25];
    let sun_path = under_path(
        [
            loss[0] - sun_rate[0] * dir[1],
            loss[1] - sun_rate[1] * dir[1],
            loss[2] - sun_rate[2] * dir[1],
        ],
        reach,
    );
    let sky_path = under_path(
        [
            loss[0] - sky_rate[0] * dir[1],
            loss[1] - sky_rate[1] * dir[1],
            loss[2] - sky_rate[2] * dir[1],
        ],
        reach,
    );
    let cos_sun = dir[0] * m.sun[0] + dir[1] * m.sun[1] + dir[2] * m.sun[2];
    let glow = under_glow(m.scatter, cos_sun);
    let sky_p = under_sky_phase(dir[1]);
    let bounce_p = under_sky_phase(-dir[1]);
    let mut light = [0.0; 3];
    let mut keep = [0.0; 3];
    for i in 0..3 {
        let sunward = (-sun_rate[i] * d).exp() * sun_path[i];
        let diffuse = (-sky_rate[i] * d).exp() * sky_path[i];
        let bounce = m.bed[i] * (m.beam[i] * m.sun[1] + m.sky[i]) * bounce_p;
        light[i] = m.beam[i] * glow[i] * sunward + m.scatter[i] * (m.sky[i] * sky_p + bounce) * diffuse;
        keep[i] = (-loss[i] * reach).exp();
    }
    UnderHaze { light, keep }
}

/// Marine snow drawn around an underwater camera.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Reflect)]
#[serde(default)]
pub struct UnderwaterParticulates {
    /// Draw particulates (subject to the tier).
    pub enabled: bool,
    /// Particles in the box around the eye before the tier scales them (clamped to
    /// [`MAX_PARTICULATES`]).
    pub count: u32,
    /// Particle radius, metres (each varies between 0.6x and 1.4x).
    pub size: f32,
    /// Half-size of the box wrapped around the eye, metres. Particles fade out toward it.
    pub radius: f32,
    /// Drift of the whole field, metres per second (sinking snow has a negative `y`).
    pub drift: [f32; 3],
    /// Diffuse albedo of a particle (`0..=1`).
    pub albedo: f32,
    /// Seed of the particle placement.
    pub seed: u32,
}

impl Default for UnderwaterParticulates {
    fn default() -> Self {
        Self {
            enabled: true,
            count: 3000,
            size: 0.02,
            radius: 14.0,
            drift: [0.04, -0.06, 0.02],
            albedo: 0.6,
            seed: 7,
        }
    }
}

/// How much of the underwater optics a tier draws.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize, Reflect)]
#[serde(rename_all = "snake_case")]
pub enum UnderwaterOpticsTier {
    /// Full particulate count and full-quality medium/lens (Desktop High and up).
    #[default]
    Full,
    /// Half particulate count (Desktop Low).
    Reduced,
    /// Half particulate count, no extra volumetric work (Deck).
    NoShafts,
    /// Underwater fog alone: no particulates (mobile).
    FogOnly,
}

impl UnderwaterOpticsTier {
    /// The tier a render preset draws.
    #[must_use]
    pub fn for_preset(preset: RenderProfilePreset) -> Self {
        match preset {
            RenderProfilePreset::MobileLow | RenderProfilePreset::MobileHigh => Self::FogOnly,
            RenderProfilePreset::Deck => Self::NoShafts,
            RenderProfilePreset::DesktopLow => Self::Reduced,
            RenderProfilePreset::DesktopHigh
            | RenderProfilePreset::DesktopUltra
            | RenderProfilePreset::Cinematic => Self::Full,
        }
    }

    /// The fraction of the configured particulates the tier draws.
    #[must_use]
    pub fn particulate_scale(self) -> f32 {
        match self {
            Self::Full => 1.0,
            Self::Reduced | Self::NoShafts => 0.5,
            Self::FogOnly => 0.0,
        }
    }
}

/// Settings of the underwater optics (insert or edit the resource; defaults keep existing frames
/// unchanged).
#[derive(Resource, Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Reflect)]
#[serde(default)]
pub struct UnderwaterOptics {
    /// Active fitted water-optics preset (`None` leaves the scene's authored fog/water colors
    /// untouched; `Some(preset)` derives absorption and scattering via [`water_optics`]).
    pub preset: Option<WaterOpticsPreset>,
    /// Water clarity in `0.0..=1.0` used with [`Self::preset`] (`0.7` default).
    pub clarity: f32,
    /// Marine snow particulates.
    pub particulates: UnderwaterParticulates,
    /// Water surface height used when no [`WaterVolume`] or water body supplies one (map-wide
    /// underwater mode).
    pub surface_height: Option<f32>,
    /// Tier override; `None` follows the render preset ([`UnderwaterOpticsTier::for_preset`],
    /// [`UnderwaterOpticsTier::Full`] without a preset).
    pub tier: Option<UnderwaterOpticsTier>,
}

impl Default for UnderwaterOptics {
    fn default() -> Self {
        Self {
            preset: None,
            clarity: DEFAULT_CLARITY,
            particulates: UnderwaterParticulates::default(),
            surface_height: None,
            tier: None,
        }
    }
}

impl UnderwaterOptics {
    /// The tier in effect under `render`.
    #[must_use]
    pub fn effective_tier(&self, render: Option<&RenderSettings>) -> UnderwaterOpticsTier {
        self.tier
            .or_else(|| {
                render
                    .and_then(RenderSettings::preset)
                    .map(UnderwaterOpticsTier::for_preset)
            })
            .unwrap_or_default()
    }

    /// Resolved [`WaterOptics`] when [`Self::preset`] is set.
    #[must_use]
    pub fn resolved_optics(&self) -> Option<WaterOptics> {
        self.preset.map(|p| water_optics(p, self.clarity))
    }
}

/// Submersion reported by an external water system (such as `regia_terrain`'s `WaterPlugin`),
/// read by [`update_water_camera`] so diving into a terrain water body drives [`WaterCamera`],
/// underwater audio, marine snow and the wet lens without duplicating a [`WaterVolume`].
#[derive(Resource, Debug, Clone, Copy, PartialEq, Default)]
pub struct WaterBodySubmersion {
    /// Whether the active camera is under a water body whose underwater view is enabled.
    pub underwater: bool,
    /// World Y of the water surface at the camera XZ (when near or under a body).
    pub surface_height: Option<f32>,
    /// Surface slope `(dh/dx, dh/dz)` at the camera XZ for split-screen waterline tilt.
    pub surface_slope: [f32; 2],
    /// Water depth from surface to bed at the camera XZ (metres).
    pub water_depth_m: f32,
    /// Medium parameters of the active water body.
    pub medium: UnderwaterFog,
    /// Spectral absorption and scattering of the active water body.
    pub optics: Option<WaterOptics>,
    /// Additional optical load from the shallow-water column at the camera.
    pub sediment: f32,
}

/// Whether the active camera is under water this tick (ADR-14838).
///
/// Updated in `PostUpdate` after transform propagation by [`update_water_camera`]. The changed
/// flags hold for exactly the tick whose update saw the crossing.
#[derive(Resource, Debug, Clone, Copy, PartialEq, Default)]
pub struct WaterCamera {
    underwater: bool,
    entered: bool,
    exited: bool,
    depth_m: f32,
    surface_height: Option<f32>,
    eye: [f32; 3],
    medium: [f32; 3],
    medium_color: [f32; 3],
    crossings: u64,
}

impl WaterCamera {
    /// True while the active camera's eye is under water.
    #[must_use]
    pub fn is_underwater(&self) -> bool {
        self.underwater
    }

    /// True on the tick the eye went under.
    #[must_use]
    pub fn just_entered(&self) -> bool {
        self.entered
    }

    /// True on the tick the eye came up.
    #[must_use]
    pub fn just_exited(&self) -> bool {
        self.exited
    }

    /// True on a tick that crossed the waterline either way.
    #[must_use]
    pub fn just_changed(&self) -> bool {
        self.entered || self.exited
    }

    /// Metres from the eye up to the surface (0 when dry or when the surface is unknown).
    #[must_use]
    pub fn depth_m(&self) -> f32 {
        self.depth_m
    }

    /// Height of the surface above the eye, when known.
    #[must_use]
    pub fn surface_height(&self) -> Option<f32> {
        self.surface_height
    }

    /// The eye this tick was decided for.
    #[must_use]
    pub fn eye(&self) -> [f32; 3] {
        self.eye
    }

    /// Per-channel extinction of the water around the eye (zero when dry).
    #[must_use]
    pub fn extinction(&self) -> [f32; 3] {
        self.medium
    }

    /// In-scatter colour of the water around the eye (zero when dry).
    #[must_use]
    pub fn medium_color(&self) -> [f32; 3] {
        self.medium_color
    }

    /// Waterline crossings since start.
    #[must_use]
    pub fn crossings(&self) -> u64 {
        self.crossings
    }

    /// Records this tick's state: `under` is `Some((surface, medium))` while the eye is under.
    pub fn record(&mut self, eye: [f32; 3], under: Option<(Option<f32>, UnderwaterFog)>) {
        let was = self.underwater;
        let now = under.is_some();
        self.underwater = now;
        self.entered = now && !was;
        self.exited = was && !now;
        if self.entered || self.exited {
            self.crossings += 1;
        }
        self.eye = eye;
        match under {
            Some((surface, medium)) => {
                self.surface_height = surface;
                self.depth_m = surface.map_or(0.0, |s| (s - eye[1]).max(0.0));
                self.medium = medium.extinction;
                self.medium_color = medium.color;
            }
            None => {
                self.surface_height = None;
                self.depth_m = 0.0;
                self.medium = [0.0; 3];
                self.medium_color = [0.0; 3];
            }
        }
    }
}

/// The water state of `eye`: a forced fog medium wins, then the first [`WaterVolume`] whose box
/// holds `eye`, else `None` when dry.
#[must_use]
pub fn water_at(
    eye: [f32; 3],
    volumes: &[WaterVolume],
    forced: Option<UnderwaterFog>,
    forced_surface: Option<f32>,
) -> Option<(Option<f32>, UnderwaterFog)> {
    if let Some(medium) = forced.filter(|m| m.enabled) {
        let surface = volumes
            .iter()
            .find(|v| v.contains(eye))
            .map(volume_top)
            .or(forced_surface);
        return Some((surface, medium));
    }
    volumes.iter().find(|v| v.contains(eye)).map(|v| {
        (
            Some(volume_top(v)),
            UnderwaterFog {
                enabled: true,
                ..v.medium
            },
        )
    })
}

fn volume_top(volume: &WaterVolume) -> f32 {
    volume.center[1] + volume.half_extent[1]
}

fn active_eye<'a>(
    cameras: impl Iterator<Item = (Entity, &'a Camera, &'a GlobalTransform)>,
) -> Option<[f32; 3]> {
    cameras
        .filter_map(|(entity, camera, global)| {
            let eye = global.translation();
            eye.is_finite().then_some((
                !matches!(camera.target, RenderTarget::Window),
                camera.order,
                entity,
                eye.to_array(),
            ))
        })
        .min_by_key(|(off_window, order, entity, _)| (*off_window, *order, *entity))
        .map(|(_, _, _, eye)| eye)
}

/// Installs [`WaterCamera`], [`UnderwaterOptics`], [`WaterBodySubmersion`], the wet-lens
/// settings/state ([`crate::WaterLensSettings`], [`crate::WaterLensState`]) and the waterline
/// medium settings/state ([`crate::UnderwaterMediumSettings`], [`crate::UnderwaterMediumState`])
/// in `PostUpdate`/`Visibility`, after the camera's global transform is final for the tick.
#[derive(Debug, Clone, Copy, Default)]
pub struct UnderwaterOpticsPlugin;

impl Plugin for UnderwaterOpticsPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<WaterCamera>()
            .init_resource::<UnderwaterOptics>()
            .init_resource::<WaterBodySubmersion>()
            .init_resource::<crate::underwater_lens::WaterLensSettings>()
            .init_resource::<crate::underwater_lens::WaterLensState>()
            .init_resource::<crate::underwater_medium::UnderwaterMediumSettings>()
            .init_resource::<crate::underwater_medium::UnderwaterMediumState>()
            .add_systems(
                PostUpdate,
                (update_water_camera, sync_underwater_optics)
                    .chain()
                    .in_set(PostUpdateSet::Visibility),
            );
    }
}

/// `PostUpdate` (after transform propagation): decides [`WaterCamera`] for this tick.
#[tracing::instrument(target = "regia_render", skip_all, level = "trace")]
pub fn update_water_camera(
    cameras: Query<(Entity, &Camera, &GlobalTransform)>,
    volumes: Query<(Entity, &WaterVolume)>,
    render: Option<Res<RenderSettings>>,
    optics: Option<Res<UnderwaterOptics>>,
    body_sub: Option<Res<WaterBodySubmersion>>,
    mut water: ResMut<WaterCamera>,
) {
    let Some(eye) = active_eye(cameras.iter()) else {
        if water.underwater {
            let last = water.eye;
            water.record(last, None);
        } else if water.just_changed() {
            water.entered = false;
            water.exited = false;
        }
        return;
    };
    let mut rows: Vec<(Entity, WaterVolume)> = volumes.iter().map(|(e, v)| (e, *v)).collect();
    rows.sort_by_key(|(entity, _)| entity.index_u32());
    let list: Vec<WaterVolume> = rows.into_iter().map(|(_, v)| v).collect();
    let forced = render.as_deref().map(|r| r.fog.underwater);
    let surface = optics.as_deref().and_then(|o| o.surface_height);
    let mut state = water_at(eye, &list, forced, surface);
    if let Some((_, fog)) = &mut state
        && let Some(sub) = body_sub.as_deref().filter(|s| s.underwater && s.sediment > 0.0)
    {
        // A volume supplies extinction and the color at infinite range. Combine
        // its in-scatter with that of the grains before dividing by total loss.
        let grains = WaterOptics {
            absorption: [0.0; 3],
            scattering: [0.0; 3],
        }
        .with_sediment(sub.sediment)
        .to_underwater_fog();
        let extinction = std::array::from_fn(|i| fog.extinction[i] + grains.extinction[i]);
        fog.color = std::array::from_fn(|i| {
            (fog.color[i] * fog.extinction[i] + grains.color[i] * grains.extinction[i])
                / extinction[i].max(1.0e-6)
        });
        fog.extinction = extinction;
    } else if state.is_none()
        && let Some(sub) = body_sub.as_deref()
        && sub.underwater
    {
        let medium = optics
            .as_deref()
            .and_then(UnderwaterOptics::resolved_optics)
            .map(|base| base.with_sediment(sub.sediment).to_underwater_fog())
            .unwrap_or(sub.medium);
        state = Some((
            sub.surface_height,
            UnderwaterFog {
                enabled: true,
                ..medium
            },
        ));
    }
    let mut next = *water;
    next.record(eye, state);
    if next != *water {
        *water = next;
    }
}

/// The animation clock of the optics: game time wrapped to [`UNDERWATER_LOOP_S`].
#[must_use]
pub fn optics_time(elapsed_secs: f64) -> f32 {
    elapsed_secs.rem_euclid(UNDERWATER_LOOP_S) as f32
}

/// The unit direction toward the sun inside the water: `to_sun` (above the water, unit)
/// refracted through a flat surface. `None` when the sun is at or below the horizon.
#[must_use]
pub fn refracted_sun(to_sun: [f32; 3]) -> Option<[f32; 3]> {
    let d = regia_core::glam::Vec3::from_array(to_sun).normalize_or_zero();
    if d.y <= 1e-3 {
        return None;
    }
    let eta = 1.0 / WATER_IOR;
    let cos_i = d.y;
    let k = 1.0 - eta * eta * (1.0 - cos_i * cos_i);
    let incident = -d;
    let t = incident * eta + regia_core::glam::Vec3::Y * (eta * cos_i - k.sqrt());
    Some((-t).normalize().to_array())
}

fn pcg(v: u32) -> u32 {
    let state = v.wrapping_mul(747_796_405).wrapping_add(2_891_336_453);
    let word = ((state >> ((state >> 28) + 4)) ^ state).wrapping_mul(277_803_737);
    (word >> 22) ^ word
}

fn unit_from(h: u32) -> f32 {
    (h >> 8) as f32 / 16_777_216.0
}

/// One particulate rebuilt as the vertex stage builds it: `(world position, fade 0..1)`.
#[must_use]
pub fn particulate_at(
    particulates: &UnderwaterParticulates,
    index: u32,
    eye: [f32; 3],
    surface_height: f32,
    time: f32,
) -> ([f32; 3], f32) {
    let radius = particulates.radius;
    let box_size = 2.0 * radius;
    let h = |k: u32| {
        unit_from(pcg(index
            .wrapping_mul(4)
            .wrapping_add(k)
            .wrapping_add(particulates.seed.wrapping_mul(1_664_525))))
    };
    let wrap = |v: f32| v - box_size * (v / box_size).floor();
    let mut world = [0.0; 3];
    let mut dist2 = 0.0;
    for axis in 0..3 {
        let base = h(axis as u32) * box_size + particulates.drift[axis] * time;
        let local = wrap(base - eye[axis] + radius) - radius;
        world[axis] = eye[axis] + local;
        dist2 += local * local;
    }
    let dist = dist2.sqrt();
    let smooth = |e0: f32, e1: f32, x: f32| {
        let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
        t * t * (3.0 - 2.0 * t)
    };
    let mut fade = (1.0 - smooth(0.55 * radius, radius, dist)) * smooth(0.15, 0.45, dist);
    if surface_height - world[1] < 0.0 {
        fade = 0.0;
    }
    (world, fade)
}

/// What the frame draws for underwater marine snow, handed to [`UnderwaterOpticsLayer`] each tick.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UnderwaterFrame {
    /// Surface height; particles above it are clipped.
    pub surface_height: Option<f32>,
    /// The water around the eye.
    pub medium: UnderwaterFog,
    /// Particulates after tier scaling.
    pub particulates: UnderwaterParticulates,
    /// The tier in effect.
    pub tier: UnderwaterOpticsTier,
    /// Animation time ([`optics_time`]).
    pub time: f32,
}

impl UnderwaterFrame {
    /// The frame for `optics` at `tier`, `water` around the eye and `time`.
    #[must_use]
    pub fn new(
        optics: &UnderwaterOptics,
        tier: UnderwaterOpticsTier,
        water: &WaterCamera,
        time: f32,
    ) -> Self {
        let mut particulates = optics.particulates;
        particulates.count =
            (particulates.count.min(MAX_PARTICULATES) as f32 * tier.particulate_scale()).round() as u32;
        particulates.enabled &= particulates.count > 0 && particulates.radius > 0.0;
        Self {
            surface_height: water.surface_height(),
            medium: UnderwaterFog {
                enabled: true,
                extinction: water.extinction(),
                color: water.medium_color(),
            },
            particulates,
            tier,
            time,
        }
    }
}

/// Counters [`UnderwaterOpticsLayer`] publishes for tests and the agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct UnderwaterOpticsStats {
    /// Particulates drawn by the last frame.
    pub particulates_drawn: u32,
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct OpticsUniform {
    eye: [f32; 4],
    right: [f32; 4],
    up: [f32; 4],
    beam: [f32; 4],
    sun: [f32; 4],
    extinction: [f32; 4],
    ambient: [f32; 4],
    particles: [f32; 4],
    drift: [f32; 4],
    view_proj: [[f32; 4]; 4],
}

/// Shader contract row for `Optics` in `shaders/underwater_optics.wgsl`.
pub(crate) fn contract_rows() -> Vec<crate::ContractRow> {
    vec![crate::contract_row!(
        "underwater_optics.wgsl",
        "Optics",
        OpticsUniform {
            eye,
            right,
            up,
            beam,
            sun,
            extinction,
            ambient,
            particles,
            drift,
            view_proj
        }
    )]
}

struct LayerState {
    frame: Option<UnderwaterFrame>,
    armed: Option<Armed>,
    pipelines: Vec<(wgpu::TextureFormat, wgpu::RenderPipeline)>,
    stats: UnderwaterOpticsStats,
}

#[derive(Clone, Copy)]
struct Armed {
    hdr: bool,
    particulates: u32,
}

/// Underwater marine snow as a translucent layer. Inactive while no [`UnderwaterFrame`] is set.
pub struct UnderwaterOpticsLayer {
    device: wgpu::Device,
    queue: wgpu::Queue,
    uniform: wgpu::Buffer,
    module: wgpu::ShaderModule,
    draw_layout: wgpu::BindGroupLayout,
    draw_pipeline_layout: wgpu::PipelineLayout,
    state: Mutex<LayerState>,
}

impl std::fmt::Debug for UnderwaterOpticsLayer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UnderwaterOpticsLayer").finish_non_exhaustive()
    }
}

impl UnderwaterOpticsLayer {
    /// Builds the layer's shaders and bind layouts on `device`.
    #[must_use]
    pub fn new(device: &wgpu::Device, queue: &wgpu::Queue) -> Self {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("underwater optics"),
            source: wgpu::ShaderSource::Wgsl(include_str!("../shaders/underwater_optics.wgsl").into()),
        });
        let uniform = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("underwater optics uniform"),
            size: std::mem::size_of::<OpticsUniform>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let draw_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("underwater optics draw"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });
        let draw_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("underwater optics draw"),
            bind_group_layouts: &[Some(&draw_layout)],
            immediate_size: 0,
        });
        Self {
            device: device.clone(),
            queue: queue.clone(),
            uniform,
            module,
            draw_layout,
            draw_pipeline_layout,
            state: Mutex::new(LayerState {
                frame: None,
                armed: None,
                pipelines: Vec::new(),
                stats: UnderwaterOpticsStats::default(),
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, LayerState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Sets what the next frames draw; `None` turns the layer off (the camera is dry).
    pub fn set_frame(&self, frame: Option<UnderwaterFrame>) {
        let mut state = self.lock();
        state.frame = frame;
        if frame.is_none() {
            state.armed = None;
        }
    }

    /// What the layer draws now.
    #[must_use]
    pub fn frame(&self) -> Option<UnderwaterFrame> {
        self.lock().frame
    }

    /// The layer's counters.
    #[must_use]
    pub fn stats(&self) -> UnderwaterOpticsStats {
        self.lock().stats
    }

    fn pipeline_for(&self, state: &mut LayerState, format: wgpu::TextureFormat) -> usize {
        if let Some(i) = state.pipelines.iter().position(|(f, _)| *f == format) {
            return i;
        }
        let pipeline = self
            .device
            .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("underwater particulates"),
                layout: Some(&self.draw_pipeline_layout),
                vertex: wgpu::VertexState {
                    module: &self.module,
                    entry_point: Some("vs_particulates"),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    buffers: &[],
                },
                fragment: Some(wgpu::FragmentState {
                    module: &self.module,
                    entry_point: Some("fs_particulates"),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: Some(wgpu::DepthStencilState {
                    format: wgpu::TextureFormat::Depth32Float,
                    depth_write_enabled: Some(false),
                    depth_compare: Some(wgpu::CompareFunction::LessEqual),
                    stencil: wgpu::StencilState::default(),
                    bias: wgpu::DepthBiasState::default(),
                }),
                multisample: wgpu::MultisampleState::default(),
                multiview_mask: None,
                cache: None,
            });
        state.pipelines.push((format, pipeline));
        state.pipelines.len() - 1
    }

    fn draw_any(&self, pass: &mut wgpu::RenderPass<'_>, format: wgpu::TextureFormat, hdr: bool) {
        let mut state = self.lock();
        let Some(armed) = state.armed.filter(|a| a.hdr == hdr && a.particulates > 0) else {
            return;
        };
        let _span = tracing::info_span!("underwater_optics_draw").entered();
        let index = self.pipeline_for(&mut state, format);
        let bind = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("underwater optics draw"),
            layout: &self.draw_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: self.uniform.as_entire_binding(),
            }],
        });
        let pipeline = &state.pipelines[index].1;
        pass.set_bind_group(0, &bind, &[]);
        pass.set_pipeline(pipeline);
        pass.draw(0..6, 0..armed.particulates);
    }
}

struct ViewBasis {
    fwd: regia_core::glam::Vec3,
    right: regia_core::glam::Vec3,
    up: regia_core::glam::Vec3,
    tan_half: f32,
    aspect: f32,
}

fn view_basis(camera: &LayerCamera) -> ViewBasis {
    use regia_core::glam::Vec3;
    let eye = Vec3::from_array(camera.eye);
    let fwd = (Vec3::from_array(camera.target) - eye).normalize_or(Vec3::NEG_Z);
    let right = fwd.cross(Vec3::from_array(camera.up)).normalize_or(Vec3::X);
    let up = right.cross(fwd);
    ViewBasis {
        fwd,
        right,
        up,
        tan_half: (camera.fov_y * 0.5).tan(),
        aspect: camera.width.max(1) as f32 / camera.height.max(1) as f32,
    }
}

/// The unit view direction through `uv` (`0..1`, `y` down) of `camera`.
#[must_use]
pub fn view_dir(camera: &LayerCamera, uv: [f32; 2]) -> [f32; 3] {
    let b = view_basis(camera);
    let nx = uv[0] * 2.0 - 1.0;
    let ny = 1.0 - uv[1] * 2.0;
    (b.fwd + b.right * (nx * b.tan_half * b.aspect) + b.up * (ny * b.tan_half))
        .normalize()
        .to_array()
}

fn uniform_for(frame: &UnderwaterFrame, camera: &LayerCamera) -> OpticsUniform {
    use regia_core::glam::Vec3;
    use regia_core::glam::camera::rh::view::look_to_mat4;
    let eye = Vec3::from_array(camera.eye);
    let ViewBasis {
        fwd,
        right,
        up,
        tan_half,
        aspect,
    } = view_basis(camera);
    let near = camera.near.max(1e-3);
    let far = camera.far.max(near * 2.0);
    let view = look_to_mat4(eye, fwd, up);
    let proj = regia_core::glam::camera::rh::proj::directx::perspective(camera.fov_y, aspect, near, far);
    let beam = refracted_sun(camera.sun_direction).unwrap_or([0.0, -1.0, 0.0]);
    let sun_lux = if camera.sun_illuminance > 0.0 && beam[1] > 0.0 {
        camera.sun_illuminance
    } else {
        0.0
    };
    let sun = camera.sun_color.map(|c| c * sun_lux);
    let ambient = camera
        .sky_ambient
        .map_or([0.0; 3], |sky| sky[0].map(|l| l * std::f32::consts::PI));
    let out_scale = if camera.hdr {
        camera.display_exposure / camera.exposure.max(1e-12)
    } else {
        camera.display_exposure
    };
    let p = &frame.particulates;
    OpticsUniform {
        eye: [eye.x, eye.y, eye.z, frame.time],
        right: [right.x, right.y, right.z, tan_half * aspect],
        up: [up.x, up.y, up.z, tan_half],
        beam: [beam[0], beam[1], beam[2], out_scale],
        sun: [sun[0], sun[1], sun[2], frame.surface_height.unwrap_or(f32::MAX)],
        extinction: [
            frame.medium.extinction[0],
            frame.medium.extinction[1],
            frame.medium.extinction[2],
            0.0,
        ],
        ambient: [ambient[0], ambient[1], ambient[2], 0.0],
        particles: [p.count as f32, p.size, p.radius, p.albedo],
        drift: [p.drift[0], p.drift[1], p.drift[2], p.seed as i32 as f32],
        view_proj: (proj * view).to_cols_array_2d(),
    }
}

impl TranslucentLayer for UnderwaterOpticsLayer {
    fn simulate(
        &self,
        _depth: &wgpu::TextureView,
        camera: &LayerCamera,
        _encoder: &mut wgpu::CommandEncoder,
    ) {
        let mut state = self.lock();
        let Some(frame) = state.frame else {
            state.armed = None;
            return;
        };
        let _span = tracing::info_span!("underwater_optics").entered();
        let uniform = uniform_for(&frame, camera);
        self.queue
            .write_buffer(&self.uniform, 0, bytemuck::bytes_of(&uniform));
        let particulates = if frame.particulates.enabled {
            frame.particulates.count
        } else {
            0
        };
        state.stats.particulates_drawn = particulates;
        state.armed = Some(Armed {
            hdr: camera.hdr,
            particulates,
        });
    }

    fn draw(&self, pass: &mut wgpu::RenderPass<'_>, format: wgpu::TextureFormat) {
        self.draw_any(pass, format, false);
    }

    fn participates_in_hdr(&self) -> bool {
        true
    }

    fn is_active(&self) -> bool {
        self.lock().frame.is_some()
    }

    fn draw_hdr(&self, pass: &mut wgpu::RenderPass<'_>, format: wgpu::TextureFormat) {
        self.draw_any(pass, format, true);
    }

    fn capture_name(&self) -> &str {
        "underwater_optics"
    }
}

/// The GPU side of the underwater marine snow layer and BeforePost medium/lens pass, inserted
/// once a render device exists and underwater optics, medium or rain-on-lens becomes active.
#[derive(Resource, Clone, Debug)]
pub struct UnderwaterOpticsState {
    /// The marine snow layer the runtime frame draws.
    pub layer: Arc<UnderwaterOpticsLayer>,
    /// Shared handle to the D3/D1 `BeforePost` render-graph pass (`underwater_medium_lens`).
    pub post: crate::underwater_medium::UnderwaterPostHandle,
    /// The device the passes were built on.
    pub device_id: u64,
}

type UnderwaterRenderHandles<'w> = (
    Option<Res<'w, crate::RenderDevice>>,
    Option<Res<'w, UnderwaterOpticsState>>,
    Option<ResMut<'w, crate::RuntimeRenderer>>,
);

type UnderwaterInputs<'w> = (
    Res<'w, WaterCamera>,
    Option<Res<'w, UnderwaterOptics>>,
    Option<Res<'w, WaterBodySubmersion>>,
);

type UnderwaterPassConfigs<'w> = (
    Option<Res<'w, crate::underwater_medium::UnderwaterMediumSettings>>,
    Option<ResMut<'w, crate::underwater_lens::WaterLensSettings>>,
);

type UnderwaterPassStates<'w> = (
    Option<ResMut<'w, crate::underwater_medium::UnderwaterMediumState>>,
    Option<ResMut<'w, crate::underwater_lens::WaterLensState>>,
);

/// `PostUpdate` (after [`update_water_camera`]): builds the marine snow layer and the D3/D1
/// `BeforePost` pass once a device exists and an underwater or wet-lens feature is active,
/// registers them with `RuntimeRenderer`, and syncs settings and live states.
pub fn sync_underwater_optics(
    mut commands: Commands,
    (device, state, renderer): UnderwaterRenderHandles<'_>,
    (water, optics, body_sub): UnderwaterInputs<'_>,
    (medium_settings, mut lens_settings): UnderwaterPassConfigs<'_>,
    (mut medium_state, mut lens_state): UnderwaterPassStates<'_>,
    (render, time): (Option<Res<RenderSettings>>, Option<Res<regia_app::Time>>),
) {
    let Some(device) = device else { return };
    let med_cfg = medium_settings.as_deref().copied().unwrap_or_default();
    let mut lens_cfg = lens_settings.as_deref().copied().unwrap_or_default();
    let spray = lens_cfg.pending_spray;
    let clear_lens = lens_cfg.pending_clear;
    if let Some(ls) = lens_settings.as_deref_mut()
        && (ls.pending_spray != 0.0 || ls.pending_clear)
    {
        ls.pending_spray = 0.0;
        ls.pending_clear = false;
    }
    lens_cfg.pending_spray = 0.0;
    lens_cfg.pending_clear = false;

    let want_gpu = water.is_underwater()
        || med_cfg.enabled
        || lens_cfg.rain_rate > 0.0
        || spray > 0.0
        || lens_state.as_deref().is_some_and(|s| s.wet);

    let mut new_post_pass = None;
    let state = match state {
        Some(state) if state.device_id == device.device_id() => state.clone(),
        _ => {
            if !want_gpu {
                return;
            }
            let _span = tracing::info_span!("underwater_optics_build").entered();
            let (post, pass) =
                crate::underwater_medium::UnderwaterPostHandle::new(&device.device, &device.queue);
            new_post_pass = Some(pass);
            let built = UnderwaterOpticsState {
                layer: Arc::new(UnderwaterOpticsLayer::new(&device.device, &device.queue)),
                post,
                device_id: device.device_id(),
            };
            commands.insert_resource(built.clone());
            built
        }
    };
    let optics = optics.as_deref().copied().unwrap_or_default();
    let elapsed = time.as_deref().map_or(0.0, |t| t.elapsed().as_secs_f64());
    let dt = time.as_deref().map_or(1.0 / 60.0, |t| t.delta_secs());
    let frame = water.is_underwater().then(|| {
        let tier = optics.effective_tier(render.as_deref());
        UnderwaterFrame::new(&optics, tier, &water, optics_time(elapsed))
    });
    state.layer.set_frame(frame);

    let sub = body_sub.as_deref().copied().unwrap_or_default();
    let surface_height = sub
        .surface_height
        .or_else(|| water.surface_height())
        .or(optics.surface_height)
        .unwrap_or(0.0);
    let active_optics = med_cfg
        .custom_optics
        .or_else(|| optics.resolved_optics())
        .or(sub.optics)
        .unwrap_or_default()
        .with_sediment(sub.sediment);
    let post_frame = crate::underwater_medium::UnderwaterPostFrame {
        medium: crate::underwater_medium::UnderwaterMediumSettings {
            custom_optics: med_cfg.custom_optics.map(|_| active_optics),
            ..med_cfg
        },
        lens: lens_cfg,
        optics: active_optics,
        surface_height,
        surface_slope: sub.surface_slope,
        water_depth_m: if sub.water_depth_m > 0.0 {
            sub.water_depth_m
        } else {
            10.0
        },
        dt: dt.clamp(1.0 / 240.0, 0.1),
        time: optics_time(elapsed),
        spray,
        clear_lens,
        ..crate::underwater_medium::UnderwaterPostFrame::default()
    };
    let eye_near_surface = med_cfg.enabled && (water.eye()[1] - surface_height) < 1.2;
    let (m_state, l_state) = state
        .post
        .update(post_frame, eye_near_surface || water.is_underwater());
    if let Some(ms) = medium_state.as_deref_mut()
        && *ms != m_state
    {
        *ms = m_state;
    }
    if let Some(ls) = lens_state.as_deref_mut()
        && *ls != l_state
    {
        *ls = l_state;
    }

    if let Some(mut renderer) = renderer {
        let installed = renderer
            .0
            .translucent_layers()
            .iter()
            .any(|layer| std::ptr::addr_eq(Arc::as_ptr(layer), Arc::as_ptr(&state.layer)));
        if !installed {
            let end = renderer.0.translucent_layers().len();
            renderer.0.insert_translucent_layer(end, state.layer.clone());
        }
        if let Some(pass) = new_post_pass
            && !renderer
                .0
                .registered_passes()
                .iter()
                .any(|name| name == crate::underwater_medium::UNDERWATER_POST_PASS_NAME)
            && let Err(error) = renderer.0.register_pass(Box::new(pass))
        {
            tracing::warn!(target: "regia_render", %error, "underwater_medium_lens pass not registered");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn volume() -> WaterVolume {
        WaterVolume::new(
            [0.0, -50.0, 0.0],
            [500.0, 50.0, 500.0],
            [0.3, 0.07, 0.05],
            [0.0, 0.1, 0.2],
        )
    }

    #[test]
    fn flag_flips_on_the_crossing_tick_only() {
        let mut water = WaterCamera::default();
        let volumes = [volume()];
        water.record([0.0, 2.0, 0.0], water_at([0.0, 2.0, 0.0], &volumes, None, None));
        assert!(!water.is_underwater() && !water.just_changed());
        water.record([0.0, -1.0, 0.0], water_at([0.0, -1.0, 0.0], &volumes, None, None));
        assert!(water.is_underwater() && water.just_entered());
        assert!((water.depth_m() - 1.0).abs() < 1e-6);
        water.record([0.0, -2.0, 0.0], water_at([0.0, -2.0, 0.0], &volumes, None, None));
        assert!(water.is_underwater() && !water.just_changed());
        water.record([0.0, 1.0, 0.0], water_at([0.0, 1.0, 0.0], &volumes, None, None));
        assert!(!water.is_underwater() && water.just_exited());
        assert_eq!(water.crossings(), 2);
    }

    #[test]
    fn a_forced_medium_is_under_water_everywhere() {
        let forced = UnderwaterFog::new([0.3, 0.07, 0.05], [0.0, 0.1, 0.2]);
        let state = water_at([0.0, 900.0, 0.0], &[], Some(forced), Some(1000.0));
        assert_eq!(state.map(|s| s.0), Some(Some(1000.0)));
        assert!(water_at([0.0, 900.0, 0.0], &[], Some(UnderwaterFog::OFF), None).is_none());
    }

    #[test]
    fn suspended_sand_affects_the_camera_volume_once_and_clears() {
        use regia_core::math::{Affine3A, Vec3};

        let mut app = App::new();
        app.init_resource::<WaterCamera>()
            .insert_resource(WaterBodySubmersion {
                underwater: true,
                ..Default::default()
            })
            .add_systems(Update, update_water_camera);
        app.world_mut().spawn((
            Camera::default(),
            GlobalTransform(Affine3A::from_translation(Vec3::NEG_Y)),
        ));
        let clear = volume().medium;
        app.world_mut().spawn(volume());
        for load in [0.0, 0.25, 1.0, 1.0, 0.0] {
            app.world_mut().resource_mut::<WaterBodySubmersion>().sediment = load;
            app.update();
            let water = app.world().resource::<WaterCamera>();
            assert!(water.is_underwater());
            assert_eq!(water.crossings(), 1);
            if load == 0.0 {
                assert_eq!(water.extinction(), clear.extinction);
                assert_eq!(water.medium_color(), clear.color);
            } else {
                let expected =
                    std::array::from_fn(|i| clear.extinction[i] + (SILT_ABSORB[i] + SILT_SCATTER[i]) * load);
                assert_eq!(water.extinction(), expected);
                assert_ne!(water.medium_color(), clear.color);
            }
        }
    }

    #[test]
    fn the_refracted_beam_is_steeper_than_the_sun() {
        let low_sun = regia_core::glam::Vec3::new(1.0, 0.5, 0.0).normalize().to_array();
        let beam = refracted_sun(low_sun).expect("sun above the horizon");
        assert!(beam[1] > low_sun[1]);
        assert!((regia_core::glam::Vec3::from_array(beam).length() - 1.0).abs() < 1e-5);
        assert!(refracted_sun([1.0, -0.1, 0.0]).is_none());
    }

    #[test]
    fn tiers_follow_the_presets() {
        assert_eq!(
            UnderwaterOpticsTier::for_preset(RenderProfilePreset::Deck),
            UnderwaterOpticsTier::NoShafts
        );
        assert_eq!(
            UnderwaterOpticsTier::for_preset(RenderProfilePreset::MobileHigh),
            UnderwaterOpticsTier::FogOnly
        );
        let mut water = WaterCamera::default();
        water.record([0.0, -10.0, 0.0], Some((Some(0.0), volume().medium)));
        let optics = UnderwaterOptics::default();
        let deck = UnderwaterFrame::new(&optics, UnderwaterOpticsTier::NoShafts, &water, 0.0);
        assert!(deck.particulates.enabled && deck.particulates.count == optics.particulates.count / 2);
        let mobile = UnderwaterFrame::new(&optics, UnderwaterOpticsTier::FogOnly, &water, 0.0);
        assert!(!mobile.particulates.enabled);
        let desktop = UnderwaterFrame::new(&optics, UnderwaterOpticsTier::Full, &water, 0.0);
        assert!(desktop.particulates.count == optics.particulates.count);
    }

    #[test]
    fn particulates_stay_put_in_the_world_and_thin_with_distance() {
        let p = UnderwaterParticulates {
            drift: [0.0; 3],
            ..UnderwaterParticulates::default()
        };
        let (a, _) = particulate_at(&p, 11, [0.0, -10.0, 0.0], 0.0, 0.0);
        let (b, _) = particulate_at(&p, 11, [0.5, -10.0, 0.25], 0.0, 0.0);
        let moved = (0..3).map(|i| (a[i] - b[i]).abs()).fold(0.0_f32, f32::max);
        let wrapped = (0..3).any(|i| (a[i] - b[i]).abs() > p.radius);
        assert!(
            moved < 1e-4 || wrapped,
            "a particle followed the camera: {a:?} -> {b:?}"
        );
        let eye = [0.0, -20.0, 0.0];
        let (mut near, mut far) = (Vec::new(), Vec::new());
        for i in 0..4000 {
            let (pos, fade) = particulate_at(&p, i, eye, 0.0, 0.0);
            let d =
                ((pos[0] - eye[0]).powi(2) + (pos[1] - eye[1]).powi(2) + (pos[2] - eye[2]).powi(2)).sqrt();
            if (1.0..0.4 * p.radius).contains(&d) {
                near.push(fade);
            } else if d > 0.9 * p.radius {
                far.push(fade);
            }
        }
        let mean = |v: &[f32]| v.iter().sum::<f32>() / v.len().max(1) as f32;
        assert!(!near.is_empty() && !far.is_empty());
        assert!(
            mean(&near) > 0.9 && mean(&far) < 0.2,
            "near {} far {}",
            mean(&near),
            mean(&far)
        );
    }

    #[test]
    fn swash_lagoon_visibility_curve_matches_reference() {
        // Swash optics.ts reference: 5.5 m, 14 m, 82 m, 100 m at clarity 0, 0.35, 0.7, 1.0.
        let v0 = visibility_m(water_optics(WaterOpticsPreset::Lagoon, 0.0));
        let v35 = visibility_m(water_optics(WaterOpticsPreset::Lagoon, 0.35));
        let v70 = visibility_m(water_optics(WaterOpticsPreset::Lagoon, 0.7));
        let v100 = visibility_m(water_optics(WaterOpticsPreset::Lagoon, 1.0));
        assert!((v0 - 5.5).abs() < 0.5, "clarity 0 visibility {v0}");
        assert!((v35 - 14.0).abs() < 1.5, "clarity 0.35 visibility {v35}");
        assert!((v70 - 82.0).abs() < 2.0, "clarity 0.7 visibility {v70}");
        assert!((v100 - 100.0).abs() < 3.0, "clarity 1.0 visibility {v100}");
    }

    #[test]
    fn tropical_preset_is_turquoise_over_sand_and_deep_blue_past_dropoff() {
        let o = WaterOpticsPreset::Tropical.optics();
        assert!(
            visibility_m(o) > 100.0,
            "warm clear tropical preset should exceed 100 m visibility: {}",
            visibility_m(o)
        );
        let sun = regia_core::glam::Vec3::new(0.4, 0.85, 0.3).normalize().to_array();
        let m = under_medium(
            o.absorption,
            o.scattering,
            [0.72, 0.68, 0.56],
            sun,
            [3.0, 2.9, 2.7],
            [0.6, 0.8, 1.2],
        );
        // Looking down at pale coral sand 3 m deep: red is strongly attenuated, green & blue
        // stay high (turquoise).
        let sand_albedo = [0.76, 0.72, 0.60];
        let sun_on_bed = under_sun_at(&m, 3.0);
        let sky_on_bed = under_sky_at(&m, 3.0);
        let h_shallow = under_haze(&m, [0.0, -1.0, 0.0], 0.0, 3.0);
        let mut shallow_rgb = [0.0; 3];
        for i in 0..3 {
            let bed_lit = sand_albedo[i] * (sun_on_bed[i] * m.sun[1] + sky_on_bed[i]) / std::f32::consts::PI;
            shallow_rgb[i] = bed_lit * h_shallow.keep[i] + h_shallow.light[i];
        }
        assert!(
            shallow_rgb[1] > shallow_rgb[0] * 2.0 && shallow_rgb[2] > shallow_rgb[0] * 1.8,
            "shallow sand should read turquoise (G,B >> R): {shallow_rgb:?}"
        );
        // Looking across deep open water past the reef drop-off: deep blue dominates green and red.
        let h_deep = under_haze(&m, [0.0, 0.0, -1.0], 4.0, 200.0);
        assert!(
            h_deep.light[2] > h_deep.light[1] * 1.7 && h_deep.light[1] > h_deep.light[0] * 3.0,
            "deep water past drop-off should read deep blue (B > G >> R): {:?}",
            h_deep.light
        );
    }

    #[test]
    fn fresnel_up_reaches_total_internal_reflection_past_critical_angle() {
        // Critical angle for n = 1.333 is arcsin(1/1.333) ≈ 48.6°, cos ≈ 0.661.
        assert!(under_fresnel_up(1.0) < 0.03);
        assert!((under_fresnel_up(0.60) - 1.0).abs() < 1e-6);
        assert!((under_fresnel_up(0.0) - 1.0).abs() < 1e-6);
    }
}
