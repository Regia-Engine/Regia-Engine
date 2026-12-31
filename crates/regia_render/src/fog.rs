// SPDX-License-Identifier: MPL-2.0
//! Distance, exponential height, airless-geometry and underwater fog (`specs/13` § 6, ADR-14253).
//!
//! Optical depth grows with view distance and falls off with height so valleys
//! hold more fog than peaks; underwater views apply per-channel Beer–Lambert
//! extinction and homogeneous in-scattering along the water column. Provenance:
//! Hoffman & Preetham, "Rendering Outdoor Light Scattering", GDC 2002 (public
//! slides); Filament atmospheric fog notes (Apache-2.0); Mobley, *Light and Water*
//! (1994) ch. 3 and Pope & Fry (1997) for Beer–Lambert water attenuation.
//! Re-derived; no proprietary engine code consulted.

use std::sync::{Arc, Mutex, PoisonError};

use regia_app::prelude::*;

/// How the fog amount grows with distance ([`FogSettings::mode`], ADR-11442).
#[derive(Debug, Clone, Copy, PartialEq, Default, serde::Serialize, serde::Deserialize)]
pub enum FogMode {
    /// Exponential height fog (the default): amount `1 − exp(−τ)` with the optical depth `τ`
    /// from [`FogSettings::density`], [`FogSettings::height_falloff`] and
    /// [`FogSettings::base_height`].
    #[default]
    Exponential,
    /// Linear distance fog, a band in metres from the eye: clear up to `start`, total at `end`,
    /// amount `clamp((d − start) / (end − start), 0, 1)` with `d` the eye distance. Height plays
    /// no part, and `density`, `height_falloff` and `base_height` are ignored. The classic
    /// fog of games that give `FogStart` / `FogEnd` distances.
    Linear {
        /// Distance (metres) up to which there is no fog.
        start: f32,
        /// Distance (metres) at which the fog is total. Values at or below `start` are treated
        /// as `start` plus [`LINEAR_FOG_MIN_BAND_M`] (at least the next `f32` above `start`).
        end: f32,
    },
}

/// [`FogMode::Linear`]: the narrowest band (metres) the fog uses, so `end <= start` stays finite.
pub const LINEAR_FOG_MIN_BAND_M: f32 = 1.0e-3;

impl FogMode {
    /// The protocol name: `exponential` or `linear`.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Exponential => "exponential",
            Self::Linear { .. } => "linear",
        }
    }

    /// The linear band `(start, end)` the fog uses: `start` at least 0, `end` at least
    /// `start + LINEAR_FOG_MIN_BAND_M`, and above `start` even where that sum rounds back to
    /// `start` (past 32 768 m). `None` for [`Self::Exponential`] or a non-finite input.
    #[must_use]
    pub fn linear_band(&self) -> Option<(f32, f32)> {
        match *self {
            Self::Linear { start, end } if start.is_finite() && end.is_finite() => {
                let start = start.max(0.0);
                // `next_up` keeps the width non-zero (a finite `1 / (end - start)`) where the
                // f32 sum loses the minimum band.
                let min_end = (start + LINEAR_FOG_MIN_BAND_M).max(start.next_up());
                Some((start, end.max(min_end)))
            }
            _ => None,
        }
    }
}

/// Default underwater per-channel extinction σ_t (1/metres, linear RGB) for clear natural water:
/// red attenuates fastest, green moderately, blue least (Pope & Fry 1997; Mobley 1994).
pub const DEFAULT_UNDERWATER_EXTINCTION: [f32; 3] = [0.45, 0.08, 0.04];

/// Default underwater homogeneous in-scatter colour (linear, display-referred RGB).
pub const DEFAULT_UNDERWATER_COLOR: [f32; 3] = [0.02, 0.14, 0.24];

/// Per-view underwater optical medium (ADR-14253): homogeneous Beer–Lambert per-channel
/// extinction and in-scattering along the camera-to-surface water column.
///
/// Transmittance over distance `d` (metres) is `T(d) = exp(-extinction * d)` per RGB channel,
/// and the shaded radiance mixes as `scene * T(d) + color * (1 - T(d))`. Blended draws evaluate
/// `d` at their own fragment depth, identically to [`FogMode::Linear`].
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct UnderwaterFog {
    /// Per-view enable flag. When true, the view renders inside this water column instead of
    /// the above-water atmospheric fog. Also activated per view during runtime extraction when
    /// the camera eye lies inside a [`WaterVolume`] component.
    pub enabled: bool,
    /// Per-channel extinction coefficient σ_t (1/metres, linear RGB, >= 0).
    pub extinction: [f32; 3],
    /// Homogeneous in-scatter colour (linear, display-referred RGB, >= 0).
    pub color: [f32; 3],
}

impl Default for UnderwaterFog {
    fn default() -> Self {
        Self::OFF
    }
}

impl UnderwaterFog {
    /// Disabled underwater medium with the default clear-water parameters.
    pub const OFF: Self = Self {
        enabled: false,
        extinction: DEFAULT_UNDERWATER_EXTINCTION,
        color: DEFAULT_UNDERWATER_COLOR,
    };

    /// Enabled underwater medium with per-channel `extinction` (1/m) and homogeneous in-scatter
    /// `color` (linear, display-referred RGB).
    #[must_use]
    pub const fn new(extinction: [f32; 3], color: [f32; 3]) -> Self {
        Self {
            enabled: true,
            extinction,
            color,
        }
    }

    /// Non-negative, finite per-channel extinction σ_t (1/m); non-finite or negative components
    /// clamp to `0`.
    #[must_use]
    pub fn sanitized_extinction(&self) -> [f32; 3] {
        self.extinction
            .map(|s| if s.is_finite() { s.max(0.0) } else { 0.0 })
    }

    /// Non-negative, finite in-scatter colour (linear, display-referred RGB); non-finite or
    /// negative components clamp to `0`.
    #[must_use]
    pub fn sanitized_color(&self) -> [f32; 3] {
        self.color.map(|c| if c.is_finite() { c.max(0.0) } else { 0.0 })
    }

    /// Per-channel Beer–Lambert transmittance `exp(-extinction * distance)` over `distance` metres.
    /// Returns `[1.0; 3]` when disabled or `distance <= 0`.
    #[must_use]
    pub fn transmittance(&self, distance: f32) -> [f32; 3] {
        if !self.enabled || !distance.is_finite() || distance <= 0.0 {
            return [1.0; 3];
        }
        let sigma = self.sanitized_extinction();
        [
            (-sigma[0] * distance).exp(),
            (-sigma[1] * distance).exp(),
            (-sigma[2] * distance).exp(),
        ]
    }

    /// Applies this water column to `scene_rgb` at `distance` metres:
    /// `scene_rgb * T(d) + color * (1 - T(d))` per channel.
    #[must_use]
    pub fn apply(&self, scene_rgb: [f32; 3], distance: f32) -> [f32; 3] {
        if !self.enabled {
            return scene_rgb;
        }
        let t = self.transmittance(distance);
        let c = self.sanitized_color();
        [
            c[0] + (scene_rgb[0] - c[0]) * t[0],
            c[1] + (scene_rgb[1] - c[1]) * t[1],
            c[2] + (scene_rgb[2] - c[2]) * t[2],
        ]
    }
}

/// An axis-aligned water volume (ADR-14253).
///
/// While a camera's eye lies inside one, runtime extraction activates [`FogSettings::underwater`]
/// for that view with [`Self::medium`].
#[derive(Component, Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct WaterVolume {
    /// World centre, metres.
    pub center: [f32; 3],
    /// Half extents, metres. A non-positive or non-finite axis contains no point.
    pub half_extent: [f32; 3],
    /// Underwater optical medium applied while the camera eye lies inside the box.
    pub medium: UnderwaterFog,
}

impl Default for WaterVolume {
    fn default() -> Self {
        Self {
            center: [0.0; 3],
            half_extent: [0.0; 3],
            medium: UnderwaterFog {
                enabled: true,
                ..UnderwaterFog::OFF
            },
        }
    }
}

impl WaterVolume {
    /// Creates a water volume centred at `center` with `half_extent` (metres) and an active
    /// underwater medium with per-channel `extinction` (1/m) and in-scatter `color`.
    #[must_use]
    pub const fn new(center: [f32; 3], half_extent: [f32; 3], extinction: [f32; 3], color: [f32; 3]) -> Self {
        Self {
            center,
            half_extent,
            medium: UnderwaterFog::new(extinction, color),
        }
    }

    /// True when `point` lies inside the box, faces included.
    #[must_use]
    pub fn contains(self, point: [f32; 3]) -> bool {
        if self
            .half_extent
            .iter()
            .any(|axis| !axis.is_finite() || *axis <= 0.0)
            || self.center.iter().any(|axis| !axis.is_finite())
        {
            return false;
        }
        point.iter().enumerate().all(|(axis, value)| {
            value.is_finite() && (value - self.center[axis]).abs() <= self.half_extent[axis]
        })
    }
}

/// Per-view fog (`specs/13` § 6: exponential height fog, linear distance band, airless
/// geometry-only option, or underwater Beer–Lambert water column).
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct FogSettings {
    /// Master enable.
    pub enabled: bool,
    /// How the amount grows with distance: exponential height fog (the default) or a linear
    /// band ([`FogMode::Linear`], ADR-11442). The colour, [`Self::sky_inscatter`] and every pass
    /// that fogs (meshes opaque and blended, terrain, grass, scatter, water, the engine sky)
    /// apply the same amount either way.
    pub mode: FogMode,
    /// Base extinction density at [`Self::base_height`] (1/metres).
    pub density: f32,
    /// Exponential height falloff (1/metres). Larger values hug the ground.
    pub height_falloff: f32,
    /// World Y (metres) at which [`Self::density`] applies.
    pub base_height: f32,
    /// Fog colour in linear display-referred RGB.
    ///
    /// Shaders that light in photometric units must divide this by the EV100
    /// exposure before the mix. The exposure pass then returns it to this range.
    /// Paths that already exposure the lighting (terrain) mix this colour directly.
    ///
    /// With [`Self::sky_inscatter`] the mesh renderer uses only this colour's hue
    /// (normalised to unit luminance) as a tint on the sky in-scatter.
    pub color: [f32; 3],
    /// Aerial perspective: in-scatter the horizon sky radiance in the view direction
    /// (plus a forward-scattering glow toward the sun) instead of the flat [`Self::color`],
    /// with the optical depth integrated along the ray. Distance then recedes into the
    /// sky the frame shows. The mesh forward pass and the shared terrain colour pass
    /// both honour this; the offscreen terrain path keeps the flat colour.
    pub sky_inscatter: bool,
    /// Per-view underwater optical medium (ADR-14253). When enabled, replaces above-water fog
    /// with Beer–Lambert per-channel extinction and homogeneous in-scatter colour on all
    /// surfaces (including blended draws at their own depth) and the sky.
    pub underwater: UnderwaterFog,
    /// Airless-world geometry-only fog option (ADR-14253). When true, the fog band applies to
    /// geometry only and leaves sky pixels above the horizon unfogged so black space, stars and
    /// planets remain visible. Default `false`.
    pub airless: bool,
}

impl Default for FogSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: FogMode::Exponential,
            density: 0.012,
            height_falloff: 0.08,
            base_height: 0.0,
            color: [0.55, 0.62, 0.72],
            sky_inscatter: false,
            underwater: UnderwaterFog::OFF,
            airless: false,
        }
    }
}

impl FogSettings {
    /// Dense haze suitable for outdoor heightfield evidence (visible within ~150 m).
    #[must_use]
    pub fn outdoor_haze() -> Self {
        Self {
            enabled: true,
            mode: FogMode::Exponential,
            density: 0.018,
            height_falloff: 0.06,
            base_height: 0.0,
            color: [0.58, 0.66, 0.78],
            sky_inscatter: false,
            underwater: UnderwaterFog::OFF,
            airless: false,
        }
    }

    /// The default look's aerial perspective ([`crate::RenderSettings::default`]):
    /// sky-coloured haze that takes ~10 % of the contrast at 500 m and ~35 % at 2 km
    /// for a camera near the base height, thinning with altitude (≈ 1 km scale height).
    /// A stand-in until the M15c atmosphere replaces it.
    #[must_use]
    pub fn aerial() -> Self {
        Self {
            enabled: true,
            mode: FogMode::Exponential,
            density: 2.2e-4,
            height_falloff: 1.0e-3,
            base_height: 0.0,
            color: [0.70, 0.72, 0.75],
            sky_inscatter: true,
            underwater: UnderwaterFog::OFF,
            airless: false,
        }
    }

    /// Linear distance fog from `start` to `end` metres in `color` (linear, display-referred),
    /// with the rest of the fields at their defaults ([`FogMode::Linear`]).
    #[must_use]
    pub fn linear(start: f32, end: f32, color: [f32; 3]) -> Self {
        Self {
            enabled: true,
            mode: FogMode::Linear { start, end },
            color,
            ..Self::default()
        }
    }

    /// Linear distance fog on an airless world: applies the band from `start` to `end` metres
    /// to geometry only, leaving sky pixels unfogged (ADR-14253).
    #[must_use]
    pub fn linear_airless(start: f32, end: f32, color: [f32; 3]) -> Self {
        Self {
            airless: true,
            ..Self::linear(start, end, color)
        }
    }

    /// Active underwater medium with per-channel `extinction` (1/m) and homogeneous in-scatter
    /// `color` (linear, display-referred RGB; ADR-14253).
    #[must_use]
    pub fn underwater(extinction: [f32; 3], color: [f32; 3]) -> Self {
        Self {
            underwater: UnderwaterFog::new(extinction, color),
            ..Self::default()
        }
    }

    /// Packs into a GPU `vec4`.
    ///
    /// - Underwater ([`UnderwaterFog::enabled`], ADR-14253): `(σ_r, σ_g, σ_b, 4)`
    ///   ([`GPU_FOG_UNDERWATER_FLAG`]).
    /// - Linear ([`FogMode::Linear`], ADR-11442): `(1 / (end − start), start, 0, 2 / 3 / 0)`:
    ///   `w` is `2` ([`GPU_FOG_LINEAR_FLAG`]) when enabled with sky fogged, `3`
    ///   ([`GPU_FOG_LINEAR_AIRLESS_FLAG`]) when [`Self::airless`] keeps sky pixels unfogged,
    ///   or `0` when disabled.
    /// - Exponential: `(density, height_falloff, base_height, enabled 1/0)`.
    #[must_use]
    pub fn params_vec4(&self) -> [f32; 4] {
        if self.underwater.enabled {
            let [sr, sg, sb] = self.underwater.sanitized_extinction();
            return [sr, sg, sb, GPU_FOG_UNDERWATER_FLAG];
        }
        if let Some((start, end)) = self.mode.linear_band() {
            let flag = if !self.enabled {
                0.0
            } else if self.airless {
                GPU_FOG_LINEAR_AIRLESS_FLAG
            } else {
                GPU_FOG_LINEAR_FLAG
            };
            return [1.0 / (end - start), start, 0.0, flag];
        }
        [
            self.density.max(0.0),
            self.height_falloff.max(0.0),
            self.base_height,
            if self.enabled { 1.0 } else { 0.0 },
        ]
    }

    /// Packs fog colour into a GPU `vec4`; `a` = 1 for [`Self::sky_inscatter`].
    /// When [`Self::underwater`] is enabled, packs the underwater in-scatter colour with `a = 0`.
    #[must_use]
    pub fn color_vec4(&self) -> [f32; 4] {
        if self.underwater.enabled {
            let [r, g, b] = self.underwater.sanitized_color();
            return [r, g, b, 0.0];
        }
        [
            self.color[0],
            self.color[1],
            self.color[2],
            if self.sky_inscatter { 1.0 } else { 0.0 },
        ]
    }

    /// Per-channel transmittance for an additive contribution between the eye and a surface
    /// (ADR-11644, ADR-14253). Underwater views return per-channel Beer–Lambert transmittance
    /// `exp(-extinction * distance)`; air fog returns `[t; 3]` from [`Self::additive_transmittance`].
    #[must_use]
    pub fn additive_transmittance_rgb(&self, camera: [f32; 3], world: [f32; 3]) -> [f32; 3] {
        if self.underwater.enabled {
            let distance = camera
                .into_iter()
                .zip(world)
                .map(|(a, b)| (a - b) * (a - b))
                .sum::<f32>()
                .sqrt();
            return self.underwater.transmittance(distance);
        }
        [self.additive_transmittance(camera, world); 3]
    }

    /// Transmittance for an additive contribution between the eye and a surface.
    /// Uses the flat fog's endpoint density or the aerial fog's ray-integrated height density,
    /// with no in-scatter; a [`FogMode::Linear`] band gives `1 − amount` in either fog style
    /// (ADR-11644). Underwater views return the Rec. 709 luminance-weighted Beer–Lambert
    /// transmittance (use [`Self::additive_transmittance_rgb`] for the exact per-channel vector).
    /// Disabled fog returns one. CPU mirror of the forward shader.
    #[must_use]
    pub fn additive_transmittance(&self, camera: [f32; 3], world: [f32; 3]) -> f32 {
        if self.underwater.enabled {
            let t = self.additive_transmittance_rgb(camera, world);
            return (0.2126 * t[0] + 0.7152 * t[1] + 0.0722 * t[2]).clamp(0.0, 1.0);
        }
        if !self.enabled {
            return 1.0;
        }
        let distance = camera
            .into_iter()
            .zip(world)
            .map(|(a, b)| (a - b) * (a - b))
            .sum::<f32>()
            .sqrt();
        if self.mode.linear_band().is_some() {
            return 1.0 - linear_fog_amount_packed(distance, self.params_vec4());
        }
        if self.density <= 0.0 {
            return 1.0;
        }
        if !self.sky_inscatter {
            let flat = Self {
                height_falloff: self.height_falloff.max(0.0),
                ..*self
            };
            return 1.0 - fog_factor(distance, world[1], &flat);
        }
        let k = self.height_falloff.max(0.0);
        let start = self.density * (-k * (camera[1] - self.base_height)).exp();
        let delta = k * (world[1] - camera[1]);
        let integral = if delta.abs() > 1e-4 {
            (1.0 - (-delta).exp()) / delta
        } else {
            1.0
        };
        (-(start * distance * integral).max(0.0)).exp()
    }
}

/// [`FogSettings::params_vec4`]'s `w` for an enabled [`FogMode::Linear`] fog.
pub const GPU_FOG_LINEAR_FLAG: f32 = 2.0;

/// [`FogSettings::params_vec4`]'s `w` for an enabled [`FogMode::Linear`] fog with
/// [`FogSettings::airless`] set (applies to geometry only; leaves sky pixels unfogged; ADR-14253).
pub const GPU_FOG_LINEAR_AIRLESS_FLAG: f32 = 3.0;

/// [`FogSettings::params_vec4`]'s `w` for an enabled [`UnderwaterFog`] medium (ADR-14253):
/// `params.xyz` holds per-channel Beer–Lambert extinction σ_t (1/m).
pub const GPU_FOG_UNDERWATER_FLAG: f32 = 4.0;

/// Per-channel Beer–Lambert transmittance `exp(-extinction * distance)` from packed
/// [`FogSettings::params_vec4`] (`params.xyz` = per-channel extinction, `params.w > 3.5`).
/// CPU mirror of the shaders' `underwater_transmittance`.
#[must_use]
pub fn underwater_transmittance_packed(distance: f32, params: [f32; 4]) -> [f32; 3] {
    let d = if distance.is_finite() {
        distance.max(0.0)
    } else {
        0.0
    };
    [
        (-params[0].max(0.0) * d).exp(),
        (-params[1].max(0.0) * d).exp(),
        (-params[2].max(0.0) * d).exp(),
    ]
}

/// The linear band's amount from the packed `params` ([`FogSettings::params_vec4`]):
/// `clamp((distance − start) / (end − start), 0, 1)`. The CPU mirror of the shaders'
/// `linear_fog_amount` (`fog.wgsl`, `terrain.wgsl` and the terrain crate's other passes).
#[must_use]
pub fn linear_fog_amount_packed(distance: f32, params: [f32; 4]) -> f32 {
    ((distance - params[1]) * params[0]).clamp(0.0, 1.0)
}

/// Fog amount along a view ray of length `distance` ending at world height `world_y`.
///
/// Underwater ([`UnderwaterFog::enabled`]): luminance-weighted absorption `1 − luma(exp(−σ_t · d))`
/// (use [`UnderwaterFog::transmittance`] or [`apply_fog`] for the exact per-channel attenuation).
/// Exponential ([`FogMode::Exponential`]): `1 − exp(−τ)` with `τ` =
/// `distance · density · exp(−height_falloff · (world_y − base_height))`; the return is that
/// amount, clamped to `[0, 1]`, not `τ` itself. Linear ([`FogMode::Linear`]):
/// `clamp((distance − start) / (end − start), 0, 1)`, whatever `world_y`.
#[must_use]
pub fn fog_factor(distance: f32, world_y: f32, fog: &FogSettings) -> f32 {
    if fog.underwater.enabled {
        let t = fog.underwater.transmittance(distance);
        let trans = 0.2126 * t[0] + 0.7152 * t[1] + 0.0722 * t[2];
        return (1.0 - trans).clamp(0.0, 1.0);
    }
    if !fog.enabled || distance <= 0.0 {
        return 0.0;
    }
    if fog.mode.linear_band().is_some() {
        return linear_fog_amount_packed(distance, fog.params_vec4());
    }
    if fog.density <= 0.0 {
        return 0.0;
    }
    let height_density = fog.density * (-fog.height_falloff * (world_y - fog.base_height)).exp();
    let optical = (distance.max(0.0) * height_density).max(0.0);
    1.0 - (-optical).exp()
}

/// Applies `fog` to `scene_rgb`: per-channel Beer–Lambert attenuation and in-scattering when
/// [`FogSettings::underwater`] is enabled, otherwise lerps toward `fog.color` by [`fog_factor`].
#[must_use]
pub fn apply_fog(scene_rgb: [f32; 3], distance: f32, world_y: f32, fog: &FogSettings) -> [f32; 3] {
    if fog.underwater.enabled {
        return fog.underwater.apply(scene_rgb, distance);
    }
    let t = fog_factor(distance, world_y, fog);
    [
        scene_rgb[0] + (fog.color[0] - scene_rgb[0]) * t,
        scene_rgb[1] + (fog.color[1] - scene_rgb[1]) * t,
        scene_rgb[2] + (fog.color[2] - scene_rgb[2]) * t,
    ]
}

// --- Froxel fog sun-shadow lookup (ADR-3122) ----------------------------------------------------
//
// CPU mirror of `shadow_at` and the scatter pass's sample placement in `volumetric_fog.wgsl`:
// which texel of the sun cascade a froxel sample reads, where it sits in the cascade's fade band,
// and the depth bias of the compare. `render.fog_shadow` reports it and
// `tests/fog_shadow_lookup.rs` checks it against the shader on lavapipe.
//
// The depth bias in shadow-map texels plus a slope term: "Common Techniques to Improve Shadow
// Depth Maps" (Microsoft Learn, Win32 docs); the receiver-plane reasoning behind the slope term:
// Isidoro, "Shadow Mapping: GPU-based Tips and Techniques" (GDC 2006). Froxel samples placed in
// the visible air in front of a surface: Wronski, "Volumetric Fog" (SIGGRAPH 2014 Advances).

/// How the froxel fog reads the sun shadow (`VolumetricFogSettings::sun_shadow`, ADR-3122).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum FogSunShadowRule {
    /// The v0.2 rule, the default look: the compare's depth bias is a fixed
    /// [`FOG_LEGACY_SHADOW_BIAS_NDC`] share of the cascade's depth extent (about a metre along the
    /// sun on a 200 m view, several on a long one); a shadowed sample in the outer
    /// [`FOG_CASCADE_FADE`] of the cascade's square fades to lit; and a sample that lies beyond
    /// the surface it looks at is pulled back onto that surface. Air within the bias under a roof,
    /// samples on a roof's underside and shadowed air near the square's edge read the sun.
    #[default]
    Legacy,
    /// Calibrated against the path tracer (spec 27 § 2.2 fog rows): the bias is
    /// [`fog_sun_shadow_bias_m`], shadow-map texels of the cascade read plus a slope term; the
    /// compare decides everywhere inside the cascade's square (no fade to lit; outside it the
    /// fog has no shadow information and reads lit, as the forward pass does past its shadow
    /// distance); and a froxel whose slice holds a surface spreads its samples over the air in
    /// front of that surface ([`fog_sample_depth`]) instead of piling them onto it.
    Calibrated,
}

impl FogSunShadowRule {
    /// Every rule, in protocol order.
    pub const ALL: [Self; 2] = [Self::Legacy, Self::Calibrated];

    /// The protocol name: `legacy` or `calibrated`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Legacy => "legacy",
            Self::Calibrated => "calibrated",
        }
    }

    /// The rule named `name` ([`Self::as_str`]).
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|r| r.as_str() == name)
    }

    /// The fog uniform's flag for this rule (`FogGpu::grid.w`): 0 legacy, 1 calibrated.
    #[must_use]
    pub const fn gpu_flag(self) -> f32 {
        match self {
            Self::Legacy => 0.0,
            Self::Calibrated => 1.0,
        }
    }
}

/// [`FogSunShadowRule::Legacy`]'s depth bias, in the cascade's NDC depth.
pub const FOG_LEGACY_SHADOW_BIAS_NDC: f32 = 0.002;

/// [`FogSunShadowRule::Legacy`]: share of the cascade's half-width over which the fog's sun shadow
/// fades to lit at the edge of the square. The cascade may keep a placement for many frames
/// (cascade anchoring), and the fade softens the step when it moves.
pub const FOG_CASCADE_FADE: f32 = 0.15;

/// [`fog_sun_shadow_bias_m`]: constant bias in texels of the cascade read. Half a texel keeps
/// a precision margin without lighting a whole texel of air under a flat roof (ADR-4199).
pub const FOG_SHADOW_BIAS_TEXELS: f32 = 0.5;

/// [`fog_sun_shadow_bias_m`]: texels per unit slope of level ground seen from the sun. A sample
/// on lit ground sits up to half a texel from the texel centre, which is that slope times half a
/// texel deeper or shallower along the sun.
pub const FOG_SHADOW_GROUND_SLOPE_TEXELS: f32 = 0.5;

/// [`fog_sun_shadow_bias_m`]: the ground slope is capped here (a sun about 5.7° high).
pub const FOG_SHADOW_MAX_SLOPE: f32 = 10.0;

/// The sun cascade the fog reads.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FogSunCascade {
    /// World to shadow clip (orthographic, depth `0..1`).
    pub light_view_proj: [[f32; 4]; 4],
    /// Shadow-map size (texels on a side).
    pub resolution: u32,
    /// World size of one shadow texel (metres).
    pub texel_m: f32,
    /// The orthographic depth extent (metres): NDC depth 1 is this far along the sun from 0.
    pub depth_m: f32,
}

impl FogSunCascade {
    /// The cascade drawn with `light_view_proj` at `resolution`² texels. An orthographic matrix's
    /// x row has length `1 / half-width` and its z row `1 / depth extent`.
    #[must_use]
    pub fn new(light_view_proj: [[f32; 4]; 4], resolution: u32) -> Self {
        let m = light_view_proj;
        let row = |r: usize| (m[0][r] * m[0][r] + m[1][r] * m[1][r] + m[2][r] * m[2][r]).sqrt();
        let (x, z) = (row(0), row(2));
        let resolution = resolution.max(1);
        Self {
            light_view_proj,
            resolution,
            texel_m: if x > 0.0 {
                2.0 / (x * resolution as f32)
            } else {
                0.0
            },
            depth_m: if z > 0.0 { 1.0 / z } else { 0.0 },
        }
    }

    /// `(ndc.x, ndc.y, ndc.z)` of `world` in this cascade.
    #[must_use]
    pub fn ndc(&self, world: [f32; 3]) -> [f32; 3] {
        let m = self.light_view_proj;
        let clip = |r: usize| m[0][r] * world[0] + m[1][r] * world[1] + m[2][r] * world[2] + m[3][r];
        let w = clip(3).max(1.0e-5);
        [clip(0) / w, clip(1) / w, clip(2) / w]
    }

    /// The compare's depth bias in NDC depth under `rule` for a sun traveling along `sun_travel`.
    #[must_use]
    pub fn bias_ndc(&self, rule: FogSunShadowRule, sun_travel: [f32; 3]) -> f32 {
        match rule {
            FogSunShadowRule::Legacy => FOG_LEGACY_SHADOW_BIAS_NDC,
            FogSunShadowRule::Calibrated if self.depth_m > 0.0 => {
                fog_sun_shadow_bias_m(self.texel_m, sun_travel) / self.depth_m
            }
            FogSunShadowRule::Calibrated => 0.0,
        }
    }

    /// Where `world` falls in this cascade and what the compare there reads.
    #[must_use]
    pub fn sample(
        &self,
        rule: FogSunShadowRule,
        sun_travel: [f32; 3],
        world: [f32; 3],
    ) -> FogSunShadowSample {
        let [x, y, z] = self.ndc(world);
        let (u, v) = (x * 0.5 + 0.5, 0.5 - y * 0.5);
        let inside = (0.0..=1.0).contains(&u) && (0.0..=1.0).contains(&v) && (0.0..=1.0).contains(&z);
        let edge = x.abs().max(y.abs());
        let fade = match rule {
            FogSunShadowRule::Legacy => fog_cascade_fade(edge),
            FogSunShadowRule::Calibrated => 0.0,
        };
        let size = self.resolution.max(1);
        let texel = inside.then(|| {
            let t = |c: f32| ((c * size as f32) as u32).min(size - 1);
            [t(u), t(v)]
        });
        let state = if !inside {
            FogCascadeState::Outside
        } else if fade > 0.0 {
            FogCascadeState::Faded
        } else {
            FogCascadeState::Covered
        };
        FogSunShadowSample {
            state,
            edge,
            fade,
            texel,
            ndc_z: z,
            bias_ndc: self.bias_ndc(rule, sun_travel),
        }
    }
}

/// [`FogSunShadowRule::Calibrated`]'s depth bias (metres along the sun) on a cascade of `texel_m`
/// texels: [`FOG_SHADOW_BIAS_TEXELS`] plus [`FOG_SHADOW_GROUND_SLOPE_TEXELS`] times the slope of
/// level ground seen from the sun (capped at [`FOG_SHADOW_MAX_SLOPE`]). Air has no normal; level
/// ground is the surface the froxel samples nearest a surface sit over most.
#[must_use]
pub fn fog_sun_shadow_bias_m(texel_m: f32, sun_travel: [f32; 3]) -> f32 {
    let [x, y, z] = sun_travel;
    let len = (x * x + y * y + z * z).sqrt();
    let up = if len > 0.0 { (y / len).abs() } else { 1.0 };
    let slope = ((1.0 - up * up).max(0.0).sqrt() / up.max(1.0e-3)).min(FOG_SHADOW_MAX_SLOPE);
    texel_m.max(0.0) * FOG_SHADOW_GROUND_SLOPE_TEXELS.mul_add(slope, FOG_SHADOW_BIAS_TEXELS)
}

fn smoothstep(e0: f32, e1: f32, x: f32) -> f32 {
    let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * 2.0f32.mul_add(-t, 3.0)
}

/// The fade at `edge = max(|ndc.x|, |ndc.y|)`: `smoothstep(1 − FOG_CASCADE_FADE, 1, edge)`, 0 inside
/// the band and 1 at the square's edge. A shadowed sample reads this much sun.
#[must_use]
pub fn fog_cascade_fade(edge: f32) -> f32 {
    smoothstep(1.0 - FOG_CASCADE_FADE, 1.0, edge)
}

/// Where a fog sample sits in the cascade the fog reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FogCascadeState {
    /// Inside the square, short of the fade band: the compare alone decides.
    Covered,
    /// In the outer [`FOG_CASCADE_FADE`] of the square under [`FogSunShadowRule::Legacy`]: a
    /// shadowed sample reads [`FogSunShadowSample::fade`] of the sun.
    Faded,
    /// Outside the square or its depth range: the sample reads the sun unshadowed.
    Outside,
}

impl FogCascadeState {
    /// The protocol name: `covered`, `faded` or `outside`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Covered => "covered",
            Self::Faded => "faded",
            Self::Outside => "outside",
        }
    }
}

/// One fog sample's sun-shadow lookup ([`FogSunCascade::sample`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FogSunShadowSample {
    /// Where the sample sits in the cascade.
    pub state: FogCascadeState,
    /// `max(|ndc.x|, |ndc.y|)`.
    pub edge: f32,
    /// The sun a shadowed sample still reads: [`fog_cascade_fade`] of [`Self::edge`] under
    /// [`FogSunShadowRule::Legacy`], 0 under [`FogSunShadowRule::Calibrated`].
    pub fade: f32,
    /// Shadow-map texel `(x, y)` the compare reads (`None` outside).
    pub texel: Option<[u32; 2]>,
    /// The sample's NDC depth in the cascade.
    pub ndc_z: f32,
    /// The compare's bias in NDC depth.
    pub bias_ndc: f32,
}

impl FogSunShadowSample {
    /// Whether the compare finds a caster: the sample is deeper than `stored + bias`.
    #[must_use]
    pub fn occluded(&self, stored: f32) -> bool {
        self.texel.is_some() && self.ndc_z > stored + self.bias_ndc
    }

    /// The sun visibility `shadow_at` returns given the shadow map's stored depth at
    /// [`Self::texel`]: 1 outside or unoccluded, [`Self::fade`] when occluded.
    #[must_use]
    pub fn visibility(&self, stored: f32) -> f32 {
        if self.occluded(stored) { self.fade } else { 1.0 }
    }
}

/// Distance along a froxel sub-ray at which the scatter pass samples the air (`fs_scatter`):
/// sub-sample `i` of 4 sits at `mid + len (fract(0.375 + 0.618034 i) − 0.5) / 2` in the slice
/// `[start, start + len]` (centre `mid`). Under [`FogSunShadowRule::Legacy`] `surface` is the
/// farthest surface the froxel's four sub-rays meet and the sample is clamped to it: in a slice
/// that holds a surface, the samples beyond it pile onto it (or lie behind another sub-ray's
/// nearer surface). Under [`FogSunShadowRule::Calibrated`] `surface` is this sub-ray's own
/// surface, and when it lies inside the slice the sample's place in the slice is scaled onto the
/// air in front of it, `[start, surface]`, so every sample lies in visible air; a sub-ray whose
/// surface is in front of the slice sees no air in it and gives `None` (the froxel averages the
/// sub-rays that see air, and holds no in-scatter when none does).
#[must_use]
pub fn fog_sample_depth(
    rule: FogSunShadowRule,
    start: f32,
    mid: f32,
    len: f32,
    i: u32,
    surface: f32,
) -> Option<f32> {
    let jitter = ((0.618_034f32 * i as f32 + 0.375).fract() - 0.5) * 0.5;
    let depth = len.mul_add(jitter, mid);
    match rule {
        FogSunShadowRule::Legacy => Some(depth.min(surface)),
        FogSunShadowRule::Calibrated if surface <= start => None,
        FogSunShadowRule::Calibrated if surface >= start + len => Some(depth.min(surface)),
        FogSunShadowRule::Calibrated => {
            let share = (surface - start) / len.max(1.0e-6);
            Some(share.mul_add(depth - start, start))
        }
    }
}

/// The weight of a froxel sub-ray's sample in the froxel (`fs_scatter`): 1 under
/// [`FogSunShadowRule::Legacy`] (a plain average of the four); under
/// [`FogSunShadowRule::Calibrated`] the share of the slice `[start, start + len]` in front of the
/// sub-ray's own `surface`, so a sub-ray that sees a thin layer of air in front of a surface does
/// not stand for the whole slice (pixels behind it read the slice whole), and one whose surface is
/// in front of the slice weighs 0. A froxel whose weights are all 0 holds no in-scatter.
#[must_use]
pub fn fog_sample_weight(rule: FogSunShadowRule, start: f32, len: f32, surface: f32) -> f32 {
    match rule {
        FogSunShadowRule::Legacy => 1.0,
        FogSunShadowRule::Calibrated => ((surface - start) / len.max(1.0e-6)).clamp(0.0, 1.0),
    }
}

/// What the last froxel fog pass read for the sun shadow ([`FogSunShadowProbe`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FogSunShadowFrame {
    /// The rule it ran.
    pub rule: FogSunShadowRule,
    /// Index of the cascade it read among the frame's sun cascades (0 = finest), when known.
    pub cascade_index: Option<usize>,
    /// Sun cascades the frame drew.
    pub cascade_count: usize,
    /// The cascade it read; `None` when the fog ran without sun shadows (every sample lit).
    pub cascade: Option<FogSunCascade>,
    /// The sun's travel direction.
    pub sun_travel: [f32; 3],
}

impl FogSunShadowFrame {
    /// The compare's bias in NDC depth (0 without a cascade).
    #[must_use]
    pub fn bias_ndc(&self) -> f32 {
        self.cascade
            .map_or(0.0, |c| c.bias_ndc(self.rule, self.sun_travel))
    }

    /// The compare's bias in metres along the sun (0 without a cascade).
    #[must_use]
    pub fn bias_m(&self) -> f32 {
        self.cascade.map_or(0.0, |c| self.bias_ndc() * c.depth_m)
    }

    /// The lookup at `world`; `None` without a cascade (lit everywhere).
    #[must_use]
    pub fn sample(&self, world: [f32; 3]) -> Option<FogSunShadowSample> {
        self.cascade.map(|c| c.sample(self.rule, self.sun_travel, world))
    }
}

/// A slot the froxel fog writes what it read for the sun shadow into, once per drawn fog pass
/// (`OutdoorParams::fog_shadow_probe`). Clones share the slot. As a resource (the render plugin
/// inserts one) the runtime shares it with the renderer and `render.fog_shadow` reads it. Its `Debug` prints no contents,
/// so a filled probe does not change the outdoor parameters' key.
#[derive(Resource, Clone, Default)]
pub struct FogSunShadowProbe(Arc<Mutex<Option<FogSunShadowFrame>>>);

impl FogSunShadowProbe {
    /// The last fog pass's sun-shadow read, `None` before the first.
    #[must_use]
    pub fn last(&self) -> Option<FogSunShadowFrame> {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Stores a fog pass's read.
    pub fn publish(&self, frame: FogSunShadowFrame) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(frame);
    }
}

impl std::fmt::Debug for FogSunShadowProbe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FogSunShadowProbe")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn additive_transmittance_is_beer_lambert_without_inscatter() {
        let mut fog = FogSettings {
            enabled: true,
            density: 0.2,
            height_falloff: 0.0,
            color: [0.0, 1.0, 0.0],
            ..FogSettings::default()
        };
        for aerial in [false, true] {
            fog.sky_inscatter = aerial;
            assert!((fog.additive_transmittance([0.0; 3], [0.0, 0.0, 5.0]) - (-1.0_f32).exp()).abs() < 1e-6);
            assert_eq!(fog.additive_transmittance([0.0; 3], [0.0; 3]), 1.0);
        }
        fog.height_falloff = 0.2;
        let up = fog.additive_transmittance([0.0; 3], [0.0, 5.0, 0.0]);
        let down = fog.additive_transmittance([0.0, 5.0, 0.0], [0.0; 3]);
        assert!((up - down).abs() < 1e-6, "ray integral is symmetric");
        fog.enabled = false;
        assert_eq!(fog.additive_transmittance([0.0; 3], [0.0, 0.0, 5.0]), 1.0);
    }

    #[test]
    fn additive_transmittance_follows_the_linear_band() {
        // ADR-11644: the additive path takes `1 − amount` under a linear band, in both the flat
        // and the aerial style, and the band ignores `density` (zero here).
        let mut fog = FogSettings {
            enabled: true,
            density: 0.0,
            height_falloff: 0.3,
            mode: FogMode::Linear {
                start: 10.0,
                end: 30.0,
            },
            ..FogSettings::default()
        };
        for aerial in [false, true] {
            fog.sky_inscatter = aerial;
            for (z, want) in [
                (5.0_f32, 1.0_f32),
                (10.0, 1.0),
                (20.0, 0.5),
                (30.0, 0.0),
                (90.0, 0.0),
            ] {
                let got = fog.additive_transmittance([0.0; 3], [0.0, 0.0, z]);
                assert!(
                    (got - want).abs() < 1e-6,
                    "aerial {aerial} d {z}: {got} vs {want}"
                );
            }
            // Height plays no part in the band: 12 m up and 16 m out is 20 m away.
            let got = fog.additive_transmittance([0.0; 3], [0.0, 12.0, 16.0]);
            assert!((got - 0.5).abs() < 1e-6, "aerial {aerial}: {got}");
        }
        fog.enabled = false;
        assert_eq!(fog.additive_transmittance([0.0; 3], [0.0, 0.0, 20.0]), 1.0);
    }

    #[test]
    fn disabled_fog_is_identity() {
        let fog = FogSettings::default();
        assert_eq!(fog_factor(100.0, 10.0, &fog), 0.0);
        let c = apply_fog([0.2, 0.3, 0.4], 100.0, 10.0, &fog);
        assert_eq!(c, [0.2, 0.3, 0.4]);
    }

    #[test]
    fn distance_increases_fog() {
        let fog = FogSettings::outdoor_haze();
        let near = fog_factor(20.0, 5.0, &fog);
        let far = fog_factor(200.0, 5.0, &fog);
        assert!(far > near + 0.1, "near={near} far={far}");
        assert!(far <= 1.0);
    }

    #[test]
    fn height_reduces_fog() {
        let fog = FogSettings::outdoor_haze();
        let valley = fog_factor(120.0, 2.0, &fog);
        let peak = fog_factor(120.0, 80.0, &fog);
        assert!(valley > peak + 0.05, "valley={valley} peak={peak}");
    }

    #[test]
    fn apply_moves_toward_fog_color() {
        let fog = FogSettings::outdoor_haze();
        let out = apply_fog([0.0, 0.0, 0.0], 250.0, 5.0, &fog);
        assert!(out[0] > 0.1 && out[2] > out[0], "got {out:?}");
    }

    /// At the base height with no falloff, optical depth is `distance * density` and the
    /// return is `1 - exp(-τ)`, not `τ`.
    #[test]
    fn fog_factor_is_the_amount_not_the_optical_depth() {
        let fog = FogSettings {
            enabled: true,
            density: 0.01,
            height_falloff: 0.0,
            base_height: 0.0,
            ..FogSettings::default()
        };
        let amount = fog_factor(100.0, 0.0, &fog);
        let expect = 1.0 - (-1.0f32).exp();
        assert!((amount - expect).abs() < 1.0e-5, "{amount} vs {expect}");
        assert!((amount - 1.0).abs() > 0.1, "the return is not the optical depth");
    }

    /// The linear band is clear up to `start`, total at `end`, linear between, and
    /// independent of height.
    #[test]
    fn linear_fog_is_a_band_from_start_to_end() {
        let fog = FogSettings::linear(50.0, 175.0, [0.212, 0.060, 0.006]);
        assert_eq!(fog_factor(10.0, 0.0, &fog), 0.0);
        assert_eq!(fog_factor(50.0, 0.0, &fog), 0.0);
        assert!((fog_factor(112.5, 0.0, &fog) - 0.5).abs() < 1e-6);
        assert_eq!(fog_factor(175.0, 0.0, &fog), 1.0);
        assert_eq!(fog_factor(1.0e6, 0.0, &fog), 1.0);
        assert_eq!(fog_factor(112.5, 500.0, &fog), fog_factor(112.5, -40.0, &fog));
        let c = apply_fog([0.0, 0.0, 0.0], 400.0, 0.0, &fog);
        assert_eq!(c, fog.color);
    }

    /// The packed uniform keeps the shaders' "fog on" test true and selects the band with `w`.
    #[test]
    fn linear_fog_packs_inverse_width_start_and_flag() {
        let fog = FogSettings::linear(50.0, 175.0, [1.0; 3]);
        let p = fog.params_vec4();
        assert_eq!(p, [1.0 / 125.0, 50.0, 0.0, GPU_FOG_LINEAR_FLAG]);
        assert!(p[3] > 0.5 && p[0] > 0.0, "the shaders' fog-on test");
        let off = FogSettings {
            enabled: false,
            ..fog
        };
        assert_eq!(off.params_vec4()[3], 0.0);
        assert_eq!(fog_factor(400.0, 0.0, &off), 0.0);
        for d in [0.0, 49.0, 60.0, 112.5, 174.0, 900.0] {
            assert_eq!(
                linear_fog_amount_packed(d, p),
                fog_factor(d, 0.0, &fog).max(0.0),
                "d={d}"
            );
        }
    }

    /// A degenerate band stays finite (a step at `start`), a negative start is clamped to the eye,
    /// and the exponential default packs exactly as before.
    #[test]
    fn linear_fog_edge_cases_and_exponential_unchanged() {
        let step = FogSettings::linear(80.0, 80.0, [1.0; 3]);
        let p = step.params_vec4();
        assert!(p[0].is_finite() && p[0] > 0.0);
        assert_eq!(fog_factor(79.0, 0.0, &step), 0.0);
        assert_eq!(fog_factor(81.0, 0.0, &step), 1.0);
        let neg = FogSettings::linear(-20.0, 100.0, [1.0; 3]);
        assert_eq!(neg.mode.linear_band(), Some((0.0, 100.0)));
        let nan = FogSettings::linear(f32::NAN, 100.0, [1.0; 3]);
        assert_eq!(
            nan.mode.linear_band(),
            None,
            "non-finite falls back to exponential"
        );
        let exp = FogSettings::outdoor_haze();
        assert_eq!(exp.params_vec4(), [0.018, 0.06, 0.0, 1.0]);
        assert_eq!(FogMode::default().as_str(), "exponential");
        assert_eq!(step.mode.as_str(), "linear");
    }

    #[test]
    fn underwater_beer_lambert_transmittance_packing_and_sanitization() {
        let ext = [0.45, 0.08, 0.04];
        let color = [0.02, 0.14, 0.24];
        let fog = FogSettings::underwater(ext, color);
        assert!(fog.underwater.enabled);
        assert_eq!(fog.params_vec4(), [0.45, 0.08, 0.04, GPU_FOG_UNDERWATER_FLAG]);
        assert_eq!(fog.color_vec4(), [0.02, 0.14, 0.24, 0.0]);
        // At d = 0 transmittance is 1 and scene colour is unchanged.
        assert_eq!(fog.underwater.transmittance(0.0), [1.0; 3]);
        assert_eq!(apply_fog([0.8, 0.7, 0.6], 0.0, 0.0, &fog), [0.8, 0.7, 0.6]);
        // Per-channel Beer-Lambert: red attenuates much faster than green and blue.
        let t5 = fog.underwater.transmittance(5.0);
        assert!((t5[0] - (-0.45_f32 * 5.0).exp()).abs() < 1e-6);
        assert!((t5[1] - (-0.08_f32 * 5.0).exp()).abs() < 1e-6);
        assert!((t5[2] - (-0.04_f32 * 5.0).exp()).abs() < 1e-6);
        assert!(t5[0] < t5[1] && t5[1] < t5[2]);
        assert_eq!(underwater_transmittance_packed(5.0, fog.params_vec4()), t5);
        assert_eq!(fog.additive_transmittance_rgb([0.0; 3], [0.0, 0.0, 5.0]), t5);
        // Far distance converges to the in-scatter colour.
        let far = apply_fog([1.0, 1.0, 1.0], 1000.0, 0.0, &fog);
        for c in 0..3 {
            assert!((far[c] - color[c]).abs() < 1e-5, "c={c}: {far:?}");
        }
        // Zero red extinction leaves red untouched while attenuating green and blue.
        let zero_red = FogSettings::underwater([0.0, 0.5, 0.5], [0.0, 0.0, 0.0]);
        let out = apply_fog([0.9, 0.9, 0.9], 4.0, 0.0, &zero_red);
        assert!((out[0] - 0.9).abs() < 1e-6);
        assert!(out[1] < 0.2 && out[2] < 0.2);
        // Negative / non-finite values clamp cleanly to 0.
        let bad = UnderwaterFog::new([-1.0, f32::NAN, f32::INFINITY], [-0.5, f32::NAN, 0.3]);
        assert_eq!(bad.sanitized_extinction(), [0.0, 0.0, 0.0]);
        assert_eq!(bad.sanitized_color(), [0.0, 0.0, 0.3]);
        assert_eq!(bad.transmittance(10.0), [1.0, 1.0, 1.0]);
    }

    #[test]
    fn airless_linear_packs_distinct_flag_and_keeps_geometry_band() {
        let fog = FogSettings::linear_airless(50.0, 175.0, [0.4, 0.3, 0.2]);
        assert!(fog.airless);
        let p = fog.params_vec4();
        assert_eq!(p, [1.0 / 125.0, 50.0, 0.0, GPU_FOG_LINEAR_AIRLESS_FLAG]);
        assert!((fog_factor(112.5, 0.0, &fog) - 0.5).abs() < 1e-6);
        let off = FogSettings {
            enabled: false,
            ..fog
        };
        assert_eq!(off.params_vec4()[3], 0.0);
    }

    #[test]
    fn water_volume_contains_and_rejects_degenerate_boxes() {
        let vol = WaterVolume::new(
            [0.0, -5.0, 0.0],
            [10.0, 5.0, 10.0],
            [0.4, 0.1, 0.05],
            [0.0, 0.1, 0.2],
        );
        assert!(vol.contains([0.0, -5.0, 0.0]));
        assert!(vol.contains([10.0, 0.0, -10.0]), "boundary faces included");
        assert!(!vol.contains([0.0, 0.1, 0.0]), "above water surface");
        assert!(!vol.contains([f32::NAN, -5.0, 0.0]));
        assert!(
            !WaterVolume::default().contains([0.0; 3]),
            "zero half-extent contains nothing"
        );
        let bad = WaterVolume {
            half_extent: [10.0, -1.0, 10.0],
            ..vol
        };
        assert!(!bad.contains([0.0, -5.0, 0.0]));
    }

    #[test]
    fn fog_settings_serde_defaults_load_legacy_json_and_ron() {
        // Legacy JSON missing `mode`, `underwater`, and `airless`.
        let legacy_json = r#"{
            "enabled": true,
            "density": 0.02,
            "height_falloff": 0.05,
            "base_height": 1.0,
            "color": [0.4, 0.5, 0.6],
            "sky_inscatter": false
        }"#;
        let parsed: FogSettings = serde_json::from_str(legacy_json).expect("legacy json");
        assert!(parsed.enabled);
        assert_eq!(parsed.mode, FogMode::Exponential);
        assert_eq!(parsed.underwater, UnderwaterFog::OFF);
        assert!(!parsed.airless);
        assert!((parsed.density - 0.02).abs() < 1e-6);

        // Empty JSON object loads full defaults.
        let empty: FogSettings = serde_json::from_str("{}").expect("empty json");
        assert_eq!(empty, FogSettings::default());

        // Legacy RON missing new fields.
        let legacy_ron = "(enabled: true, density: 0.03, color: (0.2, 0.3, 0.4))";
        let ron_parsed: FogSettings = ron::from_str(legacy_ron).expect("legacy ron");
        assert!(ron_parsed.enabled);
        assert_eq!(ron_parsed.mode, FogMode::Exponential);
        assert_eq!(ron_parsed.underwater, UnderwaterFog::OFF);
        assert!(!ron_parsed.airless);

        // Round-trip of new airless and underwater settings in both JSON and RON.
        let airless = FogSettings::linear_airless(40.0, 160.0, [0.3, 0.25, 0.2]);
        assert_eq!(
            serde_json::from_str::<FogSettings>(&serde_json::to_string(&airless).expect("ser")).expect("de"),
            airless
        );
        let uw = FogSettings::underwater([0.5, 0.1, 0.05], [0.02, 0.14, 0.24]);
        assert_eq!(
            ron::from_str::<FogSettings>(&ron::to_string(&uw).expect("ser")).expect("de"),
            uw
        );
    }
}
