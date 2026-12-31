// SPDX-License-Identifier: MPL-2.0
//! Froxel volumetric fog (`specs/26` § 4).
//!
//! Each froxel stores in-scatter and extinction. Light comes from the sun (shadowed by a
//! cascade shadow map) and from a few local lights. Slices are integrated front to back
//! and blended with the previous frame after reprojection.
//!
//! Wronski, "Volumetric Fog: Unified compute shader based solution to atmospheric
//! scattering", SIGGRAPH 2014 Advances in Real-Time Rendering. Henyey–Greenstein phase:
//! Henyey & Greenstein, Astrophysical Journal 1941.

use regia_app::prelude::*;

/// Axis-aligned box or sphere of extra fog density (1/metres).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FogVolume {
    /// Box centred at `center` with half-extents `extents` (metres).
    Box {
        /// World-space centre.
        center: [f32; 3],
        /// Half-size on each axis (metres).
        extents: [f32; 3],
        /// Extinction added inside the box (1/metres).
        density: f32,
    },
    /// Sphere.
    Sphere {
        /// World-space centre.
        center: [f32; 3],
        /// Radius (metres).
        radius: f32,
        /// Extinction added inside the sphere (1/metres).
        density: f32,
    },
}

impl FogVolume {
    /// Fog that exists only inside `interior` (ADR-3257): a [`Self::Box`] with the interior's
    /// centre and half extents, so the froxel grid adds `density` exactly where
    /// [`crate::InteriorVolume::contains`] holds (a tunnel's dust, a cave's haze). An interior
    /// that contains no point (a non-positive or non-finite axis, a non-finite centre) gives a
    /// volume of density 0, and a negative or non-finite `density` adds none, so the fog never
    /// leaks past the interior it is bounded by.
    #[must_use]
    pub fn interior(interior: crate::InteriorVolume, density: f32) -> Self {
        let valid = interior
            .half_extent
            .iter()
            .all(|axis| axis.is_finite() && *axis > 0.0)
            && interior.center.iter().all(|c| c.is_finite());
        let density = if valid && density.is_finite() {
            density.max(0.0)
        } else {
            0.0
        };
        Self::Box {
            center: interior.center,
            extents: interior.half_extent,
            density,
        }
    }

    /// Density contributed at `point`, or zero outside the volume.
    #[must_use]
    pub fn density_at(self, point: [f32; 3]) -> f32 {
        match self {
            Self::Box {
                center,
                extents,
                density,
            } => {
                let inside = (0..3).all(|c| (point[c] - center[c]).abs() <= extents[c].abs());
                if inside { density.max(0.0) } else { 0.0 }
            }
            Self::Sphere {
                center,
                radius,
                density,
            } => {
                let d2 = (0..3).map(|c| point[c] - center[c]).map(|d| d * d).sum::<f32>();
                if d2 <= radius.max(0.0) * radius.max(0.0) {
                    density.max(0.0)
                } else {
                    0.0
                }
            }
        }
    }
}

/// The shape of a [`FogVolumeComponent`], in the entity's local space.
#[derive(Reflect, Debug, Clone, Copy, PartialEq)]
#[reflect(Default, Clone)]
pub enum FogVolumeShape {
    /// A box with these half extents (meters).
    Box {
        /// Half-size on each local axis (meters).
        half_extents: [f32; 3],
    },
    /// A sphere of this radius (meters).
    Sphere {
        /// Radius (meters).
        radius: f32,
    },
}

impl Default for FogVolumeShape {
    fn default() -> Self {
        Self::Box {
            half_extents: [2.0; 3],
        }
    }
}

/// A saved fog volume placed by an entity (scene format v16, ADR-12507): each frame the renderer
/// adds it to the code-added [`FogVolumes`] at the entity's world transform. The box stays axis
/// aligned (the froxel density test is axis aligned): the entity's rotation is not applied, its
/// scale is (a sphere takes the largest axis).
///
/// # Example
///
/// ```
/// use regia_render::{FogVolume, FogVolumeComponent, FogVolumeShape};
/// use regia_core::math::Vec3;
/// use regia_scene::{GlobalTransform, Transform};
///
/// let haze = FogVolumeComponent {
///     shape: FogVolumeShape::Sphere { radius: 3.0 },
///     density: 0.2,
/// };
/// let at = GlobalTransform::IDENTITY.mul_transform(&Transform::from_translation(Vec3::Y));
/// assert_eq!(
///     haze.volume(&at),
///     FogVolume::Sphere { center: [0.0, 1.0, 0.0], radius: 3.0, density: 0.2 }
/// );
/// ```
#[derive(Component, Reflect, Debug, Clone, Copy, PartialEq)]
#[reflect(Component, Default, Clone)]
pub struct FogVolumeComponent {
    /// Box or sphere, in the entity's local space.
    pub shape: FogVolumeShape,
    /// Extinction added inside the volume (1/meters).
    pub density: f32,
}

impl Default for FogVolumeComponent {
    fn default() -> Self {
        Self {
            shape: FogVolumeShape::default(),
            density: 0.05,
        }
    }
}

impl FogVolumeComponent {
    /// The world-space [`FogVolume`] this component adds at `at`.
    #[must_use]
    pub fn volume(&self, at: &regia_scene::GlobalTransform) -> FogVolume {
        let local = at.to_transform();
        let center = local.translation.to_array();
        let scale = local.scale.abs();
        match self.shape {
            FogVolumeShape::Box { half_extents } => FogVolume::Box {
                center,
                extents: [
                    half_extents[0] * scale.x,
                    half_extents[1] * scale.y,
                    half_extents[2] * scale.z,
                ],
                density: self.density,
            },
            FogVolumeShape::Sphere { radius } => FogVolume::Sphere {
                center,
                radius: radius * scale.max_element(),
                density: self.density,
            },
        }
    }
}

/// Participating-media settings for the froxel grid.
#[derive(Resource, Debug, Clone, Copy, PartialEq)]
pub struct VolumetricFogSettings {
    /// Height-fog extinction at [`Self::base_height`] (1/metres). Zero leaves only volumes.
    pub density: f32,
    /// Exponential height falloff (1/metres).
    pub height_falloff: f32,
    /// World Y where [`Self::density`] applies (metres).
    pub base_height: f32,
    /// Scatter colour, each channel in `0..1`.
    pub albedo: [f32; 3],
    /// Henyey–Greenstein anisotropy, `-1..1`. Positive is forward scattering.
    pub anisotropy: f32,
    /// Weight of the previous frame after reprojection (`0` disables history).
    pub history_weight: f32,
    /// On a planet whose air is not Earth's (Mars), scatter like that planet's aerosol:
    /// the preset's dust single-scattering albedo and mean asymmetry replace
    /// [`Self::albedo`] and [`Self::anisotropy`] (`OutdoorParams::fog_medium`). Martian
    /// haze is dust that absorbs blue, not white water fog; a white medium under the
    /// butterscotch sky printed as a lavender-grey wall. Earth and airless presets keep
    /// the authored values. Default on.
    pub planet_medium: bool,
    /// How the fog reads the sun shadow (ADR-3122). Default
    /// [`FogSunShadowRule::Legacy`](crate::fog::FogSunShadowRule::Legacy), the v0.2 look;
    /// [`FogSunShadowRule::Calibrated`](crate::fog::FogSunShadowRule::Calibrated) keeps the
    /// sun out of the air under a roof (spec 27 § 2.2 fog rows) and moves fogged frames.
    pub sun_shadow: crate::fog::FogSunShadowRule,
    /// How far the froxel slices extend, metres (ADR-16522).
    ///
    /// `0` (the default) spans them from the camera near plane to the camera far plane, which
    /// is what every existing frame does. A positive value caps that span at
    /// `min(camera far, max_distance_m)`. A pixel farther than the cap keeps the last slice's
    /// integrated fog; it does not go clear. The cap does not move the geometric hit, only
    /// which slice a distance reads.
    pub max_distance_m: f32,
}

impl Default for VolumetricFogSettings {
    fn default() -> Self {
        Self {
            density: 0.0,
            height_falloff: 0.04,
            base_height: 0.0,
            albedo: [0.85, 0.88, 0.92],
            anisotropy: 0.35,
            history_weight: 0.85,
            planet_medium: true,
            sun_shadow: crate::fog::FogSunShadowRule::Legacy,
            max_distance_m: 0.0,
        }
    }
}

/// Depth slices of the froxel grid. The integrate loop in `volumetric_fog.wgsl` walks this many.
pub const FROXEL_SLICE_COUNT: u32 = 16;

/// Near-plane floor of the froxel shader (`max(camera near, 0.05)` in `volumetric_fog.wgsl`).
///
/// [`froxel_depth`] floors the near plane at 0.01. The slice helpers below use this floor so a
/// probe reports the slice the shader samples.
pub const FROXEL_SHADER_NEAR_M: f32 = 0.05;

/// Far distance the exponential slices span, metres.
///
/// `max_distance_m <= 0` (or non-finite) returns the camera far plane, floored at
/// `near + 0.05`, which is `distribution_far` in `volumetric_fog.wgsl` when `range.x` is 0.
/// A positive finite value returns `min(camera far, max_distance_m)`, still floored at
/// `near + 0.05`.
#[must_use]
pub fn froxel_distribution_far(camera_near: f32, camera_far: f32, max_distance_m: f32) -> f32 {
    let near = camera_near.max(FROXEL_SHADER_NEAR_M);
    let camera_far = camera_far.max(near + 0.05);
    if max_distance_m.is_finite() && max_distance_m > 0.0 {
        camera_far.min(max_distance_m).max(near + 0.05)
    } else {
        camera_far
    }
}

/// Near edge of froxel slice `slice`, metres. `slice == slice_count` is the far edge of the
/// last slice. `near` and `far` are the camera planes; the shader floors are applied here.
/// Pass [`froxel_distribution_far`] as `far` when a fog-range cap is in use.
#[must_use]
pub fn froxel_slice_edge(slice: u32, slice_count: u32, near: f32, far: f32) -> f32 {
    let count = slice_count.max(1) as f32;
    let near = near.max(FROXEL_SHADER_NEAR_M);
    let far = far.max(near + 0.05);
    let t = slice as f32 / count;
    near * (far / near).powf(t)
}

/// Thickness of froxel slice `slice`, metres: the gap between its edges, at least 0.01.
/// Same floors as [`froxel_slice_edge`].
#[must_use]
pub fn froxel_slice_thickness(slice: u32, slice_count: u32, near: f32, far: f32) -> f32 {
    let a = froxel_slice_edge(slice, slice_count, near, far);
    let b = froxel_slice_edge(slice.saturating_add(1), slice_count, near, far);
    (b - a).max(0.01)
}

/// Index of the froxel slice that contains `distance_m`, in `0..slice_count`.
///
/// `floor(ln(d / near) / ln(far / near) * count)`, clamped. A distance on the far plane
/// lands in the last slice. Same floors as [`froxel_slice_edge`].
#[must_use]
pub fn froxel_slice_index(distance_m: f32, slice_count: u32, near: f32, far: f32) -> u32 {
    let count = slice_count.max(1);
    let near = near.max(FROXEL_SHADER_NEAR_M);
    let far = far.max(near + 0.05);
    let d = if distance_m.is_finite() {
        distance_m.clamp(near, far)
    } else {
        near
    };
    let t = (d / near).ln() / (far / near).ln();
    let s = (t * count as f32).floor();
    (s as u32).min(count - 1)
}

/// List of fog volumes. Empty means height fog only (or nothing, if that density is zero).
#[derive(Resource, Debug, Clone, Default)]
pub struct FogVolumes {
    /// Volumes summed into the froxel density.
    pub volumes: Vec<FogVolume>,
}

/// One local light the fog march can see. Intensity is luminous intensity (candela) for both
/// kinds, the quantity the forward shader multiplies by inverse-square falloff. A point light's
/// lumens convert with `lm / 4π` (`KHR_lights_punctual` § 5.3); [`FogLight::from_local`] does it.
///
/// Build it with [`FogLight::point`] or [`FogLight::spot`]: fields may be added (v0.2.0 added
/// [`Self::cone`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FogLight {
    /// World position (metres).
    pub position: [f32; 3],
    /// Linear RGB.
    pub color: [f32; 3],
    /// Candela, multiplied by the windowed inverse-square falloff ([`fog_light_falloff`]).
    pub intensity: f32,
    /// Radius of the windowed inverse-square falloff (metres).
    pub radius: f32,
    /// The spot cone, `None` for a point light (lights every direction).
    pub cone: Option<FogCone>,
}

/// A spot light's cone in the fog, the same linear ramp the forward pass applies
/// (`spot_attenuation` in `pbr_lighting.wgsl`): full inside the inner half-angle, zero
/// outside the outer one.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FogCone {
    /// Direction from the light into the scene (unit length).
    pub direction: [f32; 3],
    /// `cos` of the inner half-angle.
    pub cos_inner: f32,
    /// `cos` of the outer half-angle.
    pub cos_outer: f32,
}

impl FogCone {
    /// Cone term for a sample whose unit direction toward the light is `to_light`.
    #[must_use]
    pub fn factor(&self, to_light: [f32; 3]) -> f32 {
        let cos_angle = -dot(unit(self.direction), to_light);
        let denom = (self.cos_inner - self.cos_outer).max(1.0e-4);
        ((cos_angle - self.cos_outer) / denom).clamp(0.0, 1.0)
    }

    /// GPU packing: `xyz = −direction · s`, `w = −cos_outer · s` with
    /// `s = 1 / max(cos_inner − cos_outer, 1e-4)`, so the shader's cone term is
    /// `saturate(dot(xyz, to_light) + w)`, the same ramp as [`Self::factor`].
    #[must_use]
    pub fn gpu(&self) -> [f32; 4] {
        let d = unit(self.direction);
        let s = 1.0 / (self.cos_inner - self.cos_outer).max(1.0e-4);
        [-d[0] * s, -d[1] * s, -d[2] * s, -self.cos_outer * s]
    }
}

impl FogLight {
    /// A point light: `intensity_cd` in candela (lumens / 4π).
    #[must_use]
    pub fn point(position: [f32; 3], color: [f32; 3], intensity_cd: f32, radius: f32) -> Self {
        Self {
            position,
            color,
            intensity: intensity_cd,
            radius,
            cone: None,
        }
    }

    /// A spot light: `intensity_cd` in candela, `direction` from the light into the scene,
    /// cone half-angles in radians (as `SpotLight` / `LabSpotLight` hold them).
    #[must_use]
    pub fn spot(
        position: [f32; 3],
        direction: [f32; 3],
        color: [f32; 3],
        intensity_cd: f32,
        range: f32,
        inner_angle: f32,
        outer_angle: f32,
    ) -> Self {
        Self {
            position,
            color,
            intensity: intensity_cd,
            radius: range,
            cone: Some(FogCone {
                direction: unit(direction),
                cos_inner: inner_angle.cos(),
                cos_outer: outer_angle.cos(),
            }),
        }
    }

    /// Cone term toward a sample (1 for a point light). `to_light` is unit length.
    #[must_use]
    pub fn cone_factor(&self, to_light: [f32; 3]) -> f32 {
        self.cone.map_or(1.0, |cone| cone.factor(to_light))
    }

    /// The cone row of the fog uniform: [`FogCone::gpu`], or `(0, 0, 0, 1)` (term 1) for a
    /// point light.
    #[must_use]
    pub fn gpu_cone(&self) -> [f32; 4] {
        self.cone.map_or([0.0, 0.0, 0.0, 1.0], |cone| cone.gpu())
    }
}

/// Extinction at `point` from height fog plus every volume.
#[must_use]
pub fn extinction_at(point: [f32; 3], settings: &VolumetricFogSettings, volumes: &[FogVolume]) -> f32 {
    let height = settings.density.max(0.0)
        * (-settings.height_falloff.max(0.0) * (point[1] - settings.base_height)).exp();
    let extra: f32 = volumes.iter().map(|volume| volume.density_at(point)).sum();
    (height + extra).max(0.0)
}

/// Length (metres) of the paths [`fog_layer_optical_depth`] integrates. Mirrors
/// `FOG_LAYER_RANGE_M` in `volumetric_fog.wgsl`.
pub const FOG_LAYER_RANGE_M: f32 = 20_000.0;

/// Optical depth of the exponential height fog from `point` along the unit
/// direction `dir`, out to [`FOG_LAYER_RANGE_M`].
///
/// For a horizontally uniform layer `σ(y) = density · e^(−k (y − base))` the integral
/// along `p + t·d` is `σ(p) · (1 − e^(−k d_y L)) / (k d_y)`. A sun a few degrees up
/// crosses kilometres of ground haze (large depth), a high sun only the column above
/// the point. Volumes are not included. The froxel shader dims each sample's
/// sunlight by `exp(−depth)` toward the sun and its skylight by the diffuse
/// transmittance of the column above (`exp(−1.66 · depth_up)`, Elsasser's
/// diffusivity factor).
#[must_use]
pub fn fog_layer_optical_depth(point: [f32; 3], dir: [f32; 3], settings: &VolumetricFogSettings) -> f32 {
    let k = settings.height_falloff.max(0.0);
    let rho = (settings.density.max(0.0) * (-k * (point[1] - settings.base_height)).exp()).max(0.0);
    let a = k * dir[1];
    if (a * FOG_LAYER_RANGE_M).abs() < 1.0e-4 {
        return rho * FOG_LAYER_RANGE_M;
    }
    let x = (a * FOG_LAYER_RANGE_M).clamp(-30.0, 30.0);
    rho * (1.0 - (-x).exp()) / a
}

/// Henyey–Greenstein phase function (1/sr).
#[must_use]
pub fn henyey_greenstein(cos_theta: f32, g: f32) -> f32 {
    let g = g.clamp(-0.99, 0.99);
    let g2 = g * g;
    let denom = (1.0 + g2 - 2.0 * g * cos_theta).max(1.0e-4).powf(1.5);
    (1.0 - g2) / (4.0 * std::f32::consts::PI * denom)
}

/// Sun term for one froxel sample.
#[derive(Clone, Copy, Debug)]
pub struct SunScattering {
    /// Travel direction, from the sun toward the scene.
    pub travel: [f32; 3],
    /// Linear sun colour.
    pub color: [f32; 3],
    /// Illuminance in lux.
    pub illuminance: f32,
    /// 0 in shadow, 1 in light.
    pub shadow: f32,
}

/// In-scatter per metre (cd/m² / m) from the sun and local lights at one sample.
///
/// `view_dir` points from the camera toward the sample.
#[must_use]
pub fn inscatter_per_metre(
    point: [f32; 3],
    view_dir: [f32; 3],
    sun: &SunScattering,
    lights: &[FogLight],
    settings: &VolumetricFogSettings,
    volumes: &[FogVolume],
) -> [f32; 3] {
    let ext = extinction_at(point, settings, volumes);
    if ext <= 0.0 {
        return [0.0; 3];
    }
    let to_sun = [-sun.travel[0], -sun.travel[1], -sun.travel[2]];
    let cos_sun = dot(view_dir, to_sun).clamp(-1.0, 1.0);
    let phase = henyey_greenstein(cos_sun, settings.anisotropy);
    let sun_t = (-fog_layer_optical_depth(point, unit(to_sun), settings)).exp();
    let mut light = mul(
        sun.color,
        sun.illuminance.max(0.0) * phase * sun.shadow.clamp(0.0, 1.0) * sun_t,
    );
    for lamp in lights.iter().take(4) {
        let offset = sub(lamp.position, point);
        let dist = length(offset).max(1.0e-3);
        let falloff = fog_light_falloff(dist, lamp.radius);
        let to_light = mul(offset, 1.0 / dist);
        let phase_l = henyey_greenstein(dot(view_dir, to_light).clamp(-1.0, 1.0), settings.anisotropy);
        let scale = lamp.intensity.max(0.0) * falloff * phase_l * lamp.cone_factor(to_light);
        light = add(light, mul(lamp.color, scale));
    }
    [
        ext * settings.albedo[0].clamp(0.0, 1.0) * light[0],
        ext * settings.albedo[1].clamp(0.0, 1.0) * light[1],
        ext * settings.albedo[2].clamp(0.0, 1.0) * light[2],
    ]
}

/// Distance falloff of a local light in the fog: the forward pass's windowed inverse square,
/// `saturate(1 − (d / r)⁴)² / (d² + 1)` (`distance_attenuation` in `pbr_lighting.wgsl`; Lagarde,
/// Frostbite 2014). 0 when `radius` is not positive.
#[must_use]
pub fn fog_light_falloff(distance: f32, radius: f32) -> f32 {
    if radius <= 0.0 {
        return 0.0;
    }
    let d = distance.max(0.0);
    let window = (1.0 - (d / radius).powi(4)).clamp(0.0, 1.0);
    window * window / (d * d + 1.0)
}

/// Front-to-back integral of a homogeneous segment. Returns (inscatter, transmittance).
#[must_use]
pub fn integrate_segment(inscatter_per_m: [f32; 3], extinction: f32, length_m: f32) -> ([f32; 3], f32) {
    let length_m = length_m.max(0.0);
    let extinction = extinction.max(0.0);
    if length_m <= 0.0 {
        return ([0.0; 3], 1.0);
    }
    let optical = extinction * length_m;
    let transmittance = (-optical).exp();
    let integral = if optical < 1.0e-4 {
        length_m
    } else {
        (1.0 - transmittance) / extinction
    };
    (mul(inscatter_per_m, integral), transmittance)
}

/// Exponential froxel depth (metres along the view axis), Wronski's distribution.
#[must_use]
pub fn froxel_depth(slice: u32, slice_count: u32, near: f32, far: f32) -> f32 {
    let count = slice_count.max(1) as f32;
    let t = (slice as f32 + 0.5) / count;
    let near = near.max(0.01);
    let far = far.max(near + 0.01);
    near * (far / near).powf(t)
}

/// Reprojects a world point into the previous camera's clip UV and clip-space z (`0..1`).
///
/// U and V are the previous view's screen position. W is the clip-space depth `clip.z / clip.w`,
/// not a froxel slice. `near` and `far` are unused: view-axis depth from clip z is
/// projection-dependent, and this function does not receive the previous eye. A caller that
/// knows that eye uses [`froxel_slice_uvw`]. The fog history blend samples the log slice itself
/// and does not call this function.
///
/// `None` when the point is outside the previous frustum or behind it, which rejects history.
#[must_use]
pub fn reproject_froxel(
    world: [f32; 3],
    prev_view_proj: [[f32; 4]; 4],
    near: f32,
    far: f32,
) -> Option<[f32; 3]> {
    let clip = mul_mat4(prev_view_proj, [world[0], world[1], world[2], 1.0]);
    if clip[3].abs() < 1.0e-5 {
        return None;
    }
    let ndc_x = clip[0] / clip[3];
    let ndc_y = clip[1] / clip[3];
    let ndc_z = clip[2] / clip[3];
    if !(-1.0..=1.0).contains(&ndc_x) || !(-1.0..=1.0).contains(&ndc_y) || !(0.0..=1.0).contains(&ndc_z) {
        return None;
    }
    let u = ndc_x * 0.5 + 0.5;
    let v = 1.0 - (ndc_y * 0.5 + 0.5);
    // View-axis depth from the clip z is projection-dependent. Callers that know the
    // previous eye pass the distance through `froxel_slice_uvw` instead. Here the slice
    // coordinate is the clip-space depth, which is monotonic in the engine's 0..1 Z.
    let _ = (near, far);
    Some([u, v, ndc_z])
}

/// Slice coordinate `0..1` from a view-axis distance, matching [`froxel_depth`].
#[must_use]
pub fn froxel_slice_uvw(distance_m: f32, near: f32, far: f32) -> f32 {
    let near = near.max(0.01);
    let far = far.max(near + 0.01);
    let d = distance_m.clamp(near, far);
    (d / near).ln() / (far / near).ln()
}

/// History blend. `history_weight` is how much of the previous integrated result to keep.
#[must_use]
pub fn blend_history(
    current: [f32; 4],
    history: [f32; 4],
    history_weight: f32,
    history_valid: bool,
) -> [f32; 4] {
    if !history_valid {
        return current;
    }
    let w = history_weight.clamp(0.0, 0.95);
    [
        current[0] + (history[0] - current[0]) * w,
        current[1] + (history[1] - current[1]) * w,
        current[2] + (history[2] - current[2]) * w,
        current[3] + (history[3] - current[3]) * w,
    ]
}

/// History this many standard deviations from the current frame is suspect: the fog history
/// filter starts to follow the current frame faster (the three-sigma outlier rule).
pub const FOG_HISTORY_REJECT_START_SIGMA: f32 = 3.0;
/// History this many standard deviations away is stale light: the filter takes
/// [`FOG_HISTORY_REJECT_RATE`] of the current frame.
pub const FOG_HISTORY_REJECT_FULL_SIGMA: f32 = 8.0;
/// The current frame's share the filter rises to for stale history: half, so a stale froxel
/// halves its error every frame while one noisy frame still cannot replace the history.
pub const FOG_HISTORY_REJECT_RATE: f32 = 0.5;
/// The smallest standard deviation the z-score divides by, as a fraction of the mean
/// luminance: about four half-float steps, so storage rounding in a flat fog never reads as a
/// moving light.
pub const FOG_HISTORY_NOISE_FLOOR: f32 = 2.0e-3;

/// Rec. 709 luminance of a fog in-scatter color, used by the history z-score.
#[must_use]
pub fn fog_luminance(c: [f32; 3]) -> f32 {
    0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2]
}

/// One axis of the 3×3 tent pre-blur: 1/2 at offset 0, 1/4 at ±1.
#[must_use]
pub fn fog_tent_weight(offset: i32) -> f32 {
    if offset == 0 { 0.5 } else { 0.25 }
}

/// The current frame's share of the fog blend for history `z_score` standard deviations away:
/// `rate` (the setting's share) up to [`FOG_HISTORY_REJECT_START_SIGMA`], then a linear rise to
/// [`FOG_HISTORY_REJECT_RATE`] at [`FOG_HISTORY_REJECT_FULL_SIGMA`]. A setting that already
/// takes more of the current frame is kept.
#[must_use]
pub fn fog_history_rate(rate: f32, z_score: f32) -> f32 {
    let ramp = (z_score - FOG_HISTORY_REJECT_START_SIGMA)
        / (FOG_HISTORY_REJECT_FULL_SIGMA - FOG_HISTORY_REJECT_START_SIGMA);
    let stale = rate.max(FOG_HISTORY_REJECT_RATE);
    rate + (stale - rate) * ramp.clamp(0.0, 1.0)
}

/// The Catmull-Rom spline as a reconstruction kernel: Keys' cubic convolution kernel with
/// a = −1/2, the weight of a texel `d` texels from the sample point. 1 at 0, 0 at the other
/// integers, negative lobes between 1 and 2, 0 from 2 on.
#[must_use]
pub fn catmull_rom_kernel(d: f32) -> f32 {
    let d = d.abs();
    if d < 1.0 {
        (1.5 * d - 2.5) * d * d + 1.0
    } else if d < 2.0 {
        ((-0.5 * d + 2.5) * d - 4.0) * d + 2.0
    } else {
        0.0
    }
}

/// A froxel grid on the CPU: `size` = (x, y, slices), cells indexed `x + y·gx + s·gx·gy`, each
/// holding integrated in-scatter (rgb) and transmittance (a), as the GPU's integrated atlas does.
#[derive(Clone, Copy, Debug)]
pub struct FroxelGrid<'a> {
    /// Cells across, down and in depth.
    pub size: [u32; 3],
    /// The cells, `size[0] * size[1] * size[2]` of them.
    pub cells: &'a [[f32; 4]],
}

impl FroxelGrid<'_> {
    /// The cell at (x, y, s), each index clamped to its own axis (clamp-to-edge); clear air
    /// (in-scatter 0, transmittance 1) when the grid has fewer cells than `size` says.
    #[must_use]
    pub fn cell_clamped(&self, x: i32, y: i32, s: i32) -> [f32; 4] {
        let [gx, gy, gz] = self.size.map(|n| n.max(1) as i32);
        let x = x.clamp(0, gx - 1);
        let y = y.clamp(0, gy - 1);
        let s = s.clamp(0, gz - 1);
        let index = (x + y * gx + s * gx * gy) as usize;
        self.cells.get(index).copied().unwrap_or([0.0, 0.0, 0.0, 1.0])
    }
}

/// This frame's froxel softened with its neighbors in the same slice by the 3×3 tent, and how far the softened
/// luminance can be expected to wander from frame to frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SoftenedFroxel {
    /// The tent-weighted mean (in-scatter rgb, transmittance a).
    pub value: [f32; 4],
    /// The tent-weighted mean luminance of the cells.
    pub luminance: f32,
    /// Standard deviation of the softened luminance: the cells' weighted luminance deviation
    /// times `sqrt(Σw²) / Σw`, the deviation of a weighted mean of independent cells.
    pub spread: f32,
}

/// Tent pre-blur of the integrated grid around (x, y) in slice `s`, as `fs_integrate` computes
/// it. The tent stays inside one slice: integrated fog grows with depth, so a depth tap would
/// pull the mean toward the nearer slice's smaller values. Cells past the grid's lateral edges
/// are left out (the spread accounts for the fewer cells); a non-finite component reads as
/// clear air's.
#[must_use]
pub fn soften_froxel(grid: &FroxelGrid<'_>, x: i32, y: i32, s: i32) -> SoftenedFroxel {
    let [gx, gy, gz] = grid.size.map(|n| n as i32);
    let clear = [0.0, 0.0, 0.0, 1.0];
    let mut sum = [0.0f32; 4];
    // Σw, Σw², Σw·L and Σw·L².
    let mut moments = [0.0f32; 4];
    if s < 0 || s >= gz {
        return SoftenedFroxel {
            value: clear,
            luminance: 0.0,
            spread: 0.0,
        };
    }
    for dy in -1..=1 {
        for dx in -1..=1 {
            let (cx, cy) = (x + dx, y + dy);
            if cx < 0 || cy < 0 || cx >= gx || cy >= gy {
                continue;
            }
            let raw = grid.cell_clamped(cx, cy, s);
            let v: [f32; 4] = std::array::from_fn(|i| if raw[i].is_finite() { raw[i] } else { clear[i] });
            let w = fog_tent_weight(dx) * fog_tent_weight(dy);
            for (acc, c) in sum.iter_mut().zip(v) {
                *acc += c * w;
            }
            let l = fog_luminance([v[0], v[1], v[2]]);
            moments[0] += w;
            moments[1] += w * w;
            moments[2] += w * l;
            moments[3] += w * l * l;
        }
    }
    if moments[0] <= 0.0 {
        return SoftenedFroxel {
            value: clear,
            luminance: 0.0,
            spread: 0.0,
        };
    }
    let total = moments[0];
    let luminance = moments[2] / total;
    let deviation = (moments[3] / total - luminance * luminance).max(0.0).sqrt();
    SoftenedFroxel {
        value: sum.map(|c| c / total),
        luminance,
        spread: deviation * moments[1].sqrt() / total,
    }
}

/// Last frame's integrated fog at grid coordinate `uvw` (0..1 per axis): a Catmull-Rom read
/// over the 4×4×4 cells around it, clamped to the range of the 8 nearest cells so its negative
/// lobes add no ring.
#[must_use]
pub fn sample_froxel_history(grid: &FroxelGrid<'_>, uvw: [f32; 3]) -> [f32; 4] {
    // Continuous cell coordinate (cell centers at integers) and the cell just below it.
    let p: [f32; 3] = std::array::from_fn(|a| uvw[a] * grid.size[a].max(1) as f32 - 0.5);
    let lo_cell = p.map(|v| v.floor() as i32);
    let mut sum = [0.0f32; 4];
    let mut lo = [f32::MAX; 4];
    let mut hi = [f32::MIN; 4];
    for dz in -1..=2 {
        for dy in -1..=2 {
            for dx in -1..=2 {
                let cell = [lo_cell[0] + dx, lo_cell[1] + dy, lo_cell[2] + dz];
                let weight: f32 = (0..3)
                    .map(|a| catmull_rom_kernel(p[a] - cell[a] as f32))
                    .product();
                let texel = grid.cell_clamped(cell[0], cell[1], cell[2]);
                let nearest = [dx, dy, dz].iter().all(|d| (0..=1).contains(d));
                for (c, t) in texel.into_iter().enumerate() {
                    sum[c] += t * weight;
                    if nearest {
                        lo[c] = lo[c].min(t);
                        hi[c] = hi[c].max(t);
                    }
                }
            }
        }
    }
    // max/min, not `clamp`: an all-NaN neighborhood leaves lo > hi, which `clamp` panics on.
    std::array::from_fn(|c| sum[c].max(lo[c]).min(hi[c]))
}

/// How many of `current`'s spreads the history's luminance lies from the softened luminance,
/// with the spread floored at [`FOG_HISTORY_NOISE_FLOOR`] of the luminance.
#[must_use]
pub fn fog_history_z_score(current: &SoftenedFroxel, history: [f32; 4]) -> f32 {
    let floor = FOG_HISTORY_NOISE_FLOOR * current.luminance.abs() + 1.0e-6;
    (fog_luminance([history[0], history[1], history[2]]) - current.luminance).abs()
        / current.spread.max(floor)
}

/// The fog history filter's blend: `history` (from [`sample_froxel_history`]) mixed into this
/// frame's softened froxel. `history_weight` is the history's share (clamped to 0..0.95), as in
/// [`blend_history`]; while `scene_moving`, history several spreads from this frame
/// ([`fog_history_z_score`]) is stale light and the blend follows this frame faster
/// ([`fog_history_rate`]). Invalid history returns this frame's value.
#[must_use]
pub fn filter_fog_history(
    current: &SoftenedFroxel,
    history: [f32; 4],
    history_weight: f32,
    history_valid: bool,
    scene_moving: bool,
) -> [f32; 4] {
    let value = current.value;
    if !history_valid {
        return value;
    }
    let mut rate = 1.0 - history_weight.clamp(0.0, 0.95);
    if scene_moving {
        rate = fog_history_rate(rate, fog_history_z_score(current, history));
    }
    // A non-finite history component is replaced by this frame's instead of persisting.
    std::array::from_fn(|c| {
        let out = history[c] + (value[c] - history[c]) * rate;
        if out.is_finite() { out } else { value[c] }
    })
}

fn dot(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn add(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

fn sub(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn mul(a: [f32; 3], s: f32) -> [f32; 3] {
    [a[0] * s, a[1] * s, a[2] * s]
}

fn length(a: [f32; 3]) -> f32 {
    dot(a, a).sqrt()
}

fn unit(a: [f32; 3]) -> [f32; 3] {
    let l = length(a);
    if l > 1.0e-8 {
        mul(a, 1.0 / l)
    } else {
        [0.0, 1.0, 0.0]
    }
}

fn mul_mat4(m: [[f32; 4]; 4], v: [f32; 4]) -> [f32; 4] {
    // Column-major, matching glam's `to_cols_array_2d`.
    [
        m[0][0] * v[0] + m[1][0] * v[1] + m[2][0] * v[2] + m[3][0] * v[3],
        m[0][1] * v[0] + m[1][1] * v[1] + m[2][1] * v[2] + m[3][1] * v[3],
        m[0][2] * v[0] + m[1][2] * v[1] + m[2][2] * v[2] + m[3][2] * v[3],
        m[0][3] * v[0] + m[1][3] * v[1] + m[2][3] * v[2] + m[3][3] * v[3],
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> VolumetricFogSettings {
        VolumetricFogSettings {
            density: 0.0,
            ..VolumetricFogSettings::default()
        }
    }

    #[test]
    fn box_and_sphere_densities_are_local() {
        let box_v = FogVolume::Box {
            center: [0.0, 1.0, 0.0],
            extents: [1.0, 1.0, 2.0],
            density: 0.4,
        };
        let sphere = FogVolume::Sphere {
            center: [5.0, 1.0, 0.0],
            radius: 1.5,
            density: 0.2,
        };
        assert!((box_v.density_at([0.0, 1.0, 0.0]) - 0.4).abs() < 1.0e-6);
        assert_eq!(box_v.density_at([3.0, 1.0, 0.0]), 0.0);
        assert!((sphere.density_at([5.0, 1.0, 0.0]) - 0.2).abs() < 1.0e-6);
        assert_eq!(sphere.density_at([5.0, 1.0, 2.0]), 0.0);
        let sum = extinction_at([0.0, 1.0, 0.0], &settings(), &[box_v, sphere]);
        assert!((sum - 0.4).abs() < 1.0e-5);
    }

    #[test]
    fn interior_fog_exists_exactly_where_the_interior_contains_the_point() {
        let tube = crate::InteriorVolume::with_floor([0.0, -3.25, 40.0], [5.0, 2.75, 40.0]);
        let fog = FogVolume::interior(tube, 0.01);
        // A lattice through and around the box, edges included: density iff contained.
        for i in -8..=8 {
            for j in -8..=8 {
                for k in -8..=8 {
                    let p = [i as f32 * 0.75, -3.25 + j as f32 * 0.5, 40.0 + k as f32 * 6.0];
                    let expect = if tube.contains(p) { 0.01 } else { 0.0 };
                    assert_eq!(fog.density_at(p), expect, "at {p:?}");
                }
            }
        }
        assert_eq!(fog.density_at([5.0, -0.5, 80.0]), 0.01, "the corner is inside");
        assert_eq!(fog.density_at([5.001, -3.0, 40.0]), 0.0);
        // An interior that contains nothing adds no fog anywhere (a negative axis would turn
        // into a box through `abs`).
        for bad in [
            crate::InteriorVolume::with_floor([0.0; 3], [-5.0, 2.0, 2.0]),
            crate::InteriorVolume::with_floor([0.0; 3], [5.0, 0.0, 2.0]),
            crate::InteriorVolume::with_floor([0.0; 3], [5.0, f32::NAN, 2.0]),
            crate::InteriorVolume::with_floor([f32::INFINITY, 0.0, 0.0], [5.0, 2.0, 2.0]),
        ] {
            let fog = FogVolume::interior(bad, 0.5);
            assert_eq!(fog.density_at([0.0; 3]), 0.0);
            assert_eq!(fog.density_at([4.0, 1.0, 1.0]), 0.0);
        }
        for density in [-1.0, f32::NAN, f32::INFINITY] {
            assert_eq!(FogVolume::interior(tube, density).density_at(tube.center), 0.0);
        }
    }

    #[test]
    fn shadow_kills_the_sun_and_a_local_light_falls_off() {
        let volume = FogVolume::Box {
            center: [0.0, 1.0, 0.0],
            extents: [4.0, 2.0, 4.0],
            density: 0.2,
        };
        let fog = settings();
        let view = [0.0, 0.0, -1.0];
        let sun = |shadow: f32, illuminance: f32| SunScattering {
            travel: [0.0, -1.0, 0.0],
            color: [1.0, 1.0, 1.0],
            illuminance,
            shadow,
        };
        let lit = inscatter_per_metre([0.0, 1.0, 0.0], view, &sun(1.0, 50_000.0), &[], &fog, &[volume]);
        let dark = inscatter_per_metre([0.0, 1.0, 0.0], view, &sun(0.0, 50_000.0), &[], &fog, &[volume]);
        assert!(lit[1] > 1.0, "lit fog scatters, {lit:?}");
        assert!(
            dark[1] < lit[1] * 0.05,
            "shadow removes the sun, dark {dark:?} lit {lit:?}"
        );
        let lamp = FogLight::point([0.0, 1.0, 0.0], [1.0, 0.8, 0.5], 5_000.0, 8.0);
        let near = inscatter_per_metre([0.4, 1.0, 0.0], view, &sun(0.0, 0.0), &[lamp], &fog, &[volume]);
        let far = inscatter_per_metre([3.0, 1.0, 0.0], view, &sun(0.0, 0.0), &[lamp], &fog, &[volume]);
        assert!(near[0] > far[0] * 3.0, "near {near:?} far {far:?}");
    }

    #[test]
    fn a_low_sun_is_extinguished_by_the_ground_haze_it_crosses() {
        // Mars-like ground haze: 4.2e-4 /m at the floor, 83 m scale height.
        let haze = VolumetricFogSettings {
            density: 4.2e-4,
            height_falloff: 0.012,
            base_height: 0.0,
            ..VolumetricFogSettings::default()
        };
        let toward = |deg: f32| {
            let r = deg.to_radians();
            [r.cos(), r.sin(), 0.0]
        };
        let floor = [0.0, 2.0, 0.0];
        let noon = (-fog_layer_optical_depth(floor, toward(60.0), &haze)).exp();
        let dusk = (-fog_layer_optical_depth(floor, toward(4.0), &haze)).exp();
        let up = fog_layer_optical_depth(floor, [0.0, 1.0, 0.0], &haze);
        // Closed form straight up: σ / k.
        assert!(
            (up - 4.2e-4 * (-0.012f32 * 2.0).exp() / 0.012).abs() < 1.0e-3,
            "{up}"
        );
        assert!(noon > 0.95, "a high sun barely dims, T {noon}");
        assert!(dusk < 0.65, "a 4° sun crosses ≈ 1.2 km of floor haze, T {dusk}");
        // Above the layer the sun is clear again.
        let rim = (-fog_layer_optical_depth([0.0, 400.0, 0.0], toward(4.0), &haze)).exp();
        assert!(
            rim > dusk + 0.25,
            "a mesa top sits above the haze, T {rim} vs {dusk}"
        );
        // No falloff: uniform fog over the whole range.
        let flat = VolumetricFogSettings {
            density: 1.0e-5,
            height_falloff: 0.0,
            ..VolumetricFogSettings::default()
        };
        let d = fog_layer_optical_depth([0.0; 3], toward(10.0), &flat);
        assert!((d - 1.0e-5 * FOG_LAYER_RANGE_M).abs() < 1.0e-4, "{d}");
        // The in-scatter of a valley sample follows the extinguished sun.
        let sun = |deg: f32| SunScattering {
            travel: mul(toward(deg), -1.0),
            color: [1.0; 3],
            illuminance: 20_000.0,
            shadow: 1.0,
        };
        let view = [0.0, 0.0, 1.0];
        let low = inscatter_per_metre(floor, view, &sun(4.0), &[], &haze, &[]);
        let high = inscatter_per_metre(floor, view, &sun(60.0), &[], &haze, &[]);
        assert!(low[1] < high[1] * 0.75, "low {low:?} high {high:?}");
    }

    #[test]
    fn integrate_segment_conserves_a_dark_far_end() {
        let (light, t) = integrate_segment([2.0, 2.0, 2.0], 0.2, 10.0);
        assert!(t < 0.2, "optical depth 2, transmittance {t}");
        assert!(
            light[0] > 1.0 && light[0] < 2.0 / 0.2,
            "bounded inscatter {light:?}"
        );
        let (zero, t1) = integrate_segment([0.0; 3], 0.0, 4.0);
        assert_eq!(zero, [0.0; 3]);
        assert!((t1 - 1.0).abs() < 1.0e-4);
    }

    #[test]
    fn froxel_slices_are_exponential_and_reproject() {
        let near = froxel_depth(0, 16, 0.5, 80.0);
        let far = froxel_depth(15, 16, 0.5, 80.0);
        assert!(near < 2.0, "{near}");
        assert!(far > 40.0 && far < 80.0, "{far}");
        assert!(froxel_slice_uvw(near, 0.5, 80.0) < 0.1);
        let identity = [
            [1.0, 0.0, 0.0, 0.0],
            [0.0, 1.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 0.0],
            [0.0, 0.0, 0.0, 1.0],
        ];
        // A point at the origin is the NDC origin only for a view-proj that maps it there.
        // This orthographic-like matrix maps world (0,0,0) to NDC 0 and z 0.5.
        let vp = [
            [1.0, 0.0, 0.0, 0.0],
            [0.0, 1.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 0.0],
            [0.0, 0.0, 0.5, 1.0],
        ];
        let uvw = reproject_froxel([0.0, 0.0, 0.0], vp, 0.5, 80.0).expect("inside");
        assert!((uvw[0] - 0.5).abs() < 1.0e-4, "{uvw:?}");
        assert!((uvw[1] - 0.5).abs() < 1.0e-4, "{uvw:?}");
        assert!((uvw[2] - 0.5).abs() < 1.0e-4, "W is clip z, {uvw:?}");
        let same = reproject_froxel([0.0, 0.0, 0.0], vp, 0.5, 8.0).expect("inside");
        assert!((same[2] - uvw[2]).abs() < 1.0e-6, "far does not change clip z");
        assert!(
            (froxel_slice_uvw(1.0, 0.5, 80.0) - froxel_slice_uvw(1.0, 0.5, 8.0)).abs() > 1.0e-3,
            "the log slice does change with far"
        );
        assert!(reproject_froxel([4.0, 0.0, 0.0], identity, 0.5, 80.0).is_none());
        let kept = blend_history([1.0, 0.0, 0.0, 1.0], [0.0, 0.0, 0.0, 0.0], 0.5, true);
        assert!((kept[0] - 0.5).abs() < 1.0e-5);
        let rejected = blend_history([1.0, 0.0, 0.0, 1.0], [0.0; 4], 0.5, false);
        assert_eq!(rejected[0], 1.0);
    }

    #[test]
    fn catmull_rom_kernel_sums_to_one_and_interpolates() {
        for t in [0.0f32, 0.25, 0.5, 0.9] {
            let sum: f32 = (-1..=2).map(|i| catmull_rom_kernel(t - i as f32)).sum();
            assert!((sum - 1.0).abs() < 1.0e-6, "{t}: {sum}");
        }
        assert_eq!(catmull_rom_kernel(0.0), 1.0);
        for d in [1.0, -1.0, 2.0, 2.5] {
            assert!(catmull_rom_kernel(d).abs() < 1.0e-6, "{d}");
        }
        assert!(catmull_rom_kernel(1.5) < 0.0, "the negative lobe");
    }

    #[test]
    fn fog_history_rate_ramps_between_the_sigmas() {
        assert_eq!(fog_history_rate(0.15, 0.0), 0.15);
        assert_eq!(fog_history_rate(0.15, FOG_HISTORY_REJECT_START_SIGMA), 0.15);
        let mid = 0.5 * (FOG_HISTORY_REJECT_START_SIGMA + FOG_HISTORY_REJECT_FULL_SIGMA);
        assert!((fog_history_rate(0.15, mid) - 0.5 * (0.15 + FOG_HISTORY_REJECT_RATE)).abs() < 1.0e-6);
        assert_eq!(fog_history_rate(0.15, 100.0), FOG_HISTORY_REJECT_RATE);
        // A setting that already favors the current frame is never lowered.
        assert_eq!(fog_history_rate(0.7, 100.0), 0.7);
    }

    #[test]
    fn softened_spread_is_the_weighted_means_deviation() {
        // Inside the grid, a checker of two luminances: the 3×3 tent's sqrt(Σw²)/Σw is 3/8.
        let size = [5, 5, 5];
        let cells = grid_of(size, |x, y, s| {
            if (x + y + s) % 2 == 0 {
                [1.0, 1.0, 1.0, 1.0]
            } else {
                [0.0, 0.0, 0.0, 1.0]
            }
        });
        let grid = FroxelGrid { size, cells: &cells };
        let soft = soften_froxel(&grid, 2, 2, 2);
        let mean = soft.luminance;
        let deviation = (mean * (1.0 - mean)).sqrt();
        assert!((soft.spread - deviation * 0.375).abs() < 1.0e-5, "{soft:?}");
        // In a corner fewer cells average, so the softened value wanders more.
        let corner = soften_froxel(&grid, 0, 0, 0);
        let corner_dev = (corner.luminance * (1.0 - corner.luminance)).sqrt();
        assert!(corner.spread / corner_dev > soft.spread / deviation, "{corner:?}");
    }

    fn grid_of(size: [u32; 3], f: impl Fn(u32, u32, u32) -> [f32; 4]) -> Vec<[f32; 4]> {
        let mut cells = Vec::new();
        for s in 0..size[2] {
            for y in 0..size[1] {
                for x in 0..size[0] {
                    cells.push(f(x, y, s));
                }
            }
        }
        cells
    }

    #[test]
    fn softening_keeps_a_uniform_grid_and_renormalizes_at_the_edges() {
        let size = [4, 3, 5];
        let cells = grid_of(size, |_, _, _| [0.2, 0.4, 0.6, 0.5]);
        let grid = FroxelGrid { size, cells: &cells };
        for (x, y, s) in [(0, 0, 0), (1, 1, 2), (3, 2, 4)] {
            let soft = soften_froxel(&grid, x, y, s);
            for (got, want) in soft.value.iter().zip(cells[0]) {
                assert!((got - want).abs() < 1.0e-6, "{soft:?}");
            }
            assert!(soft.spread < 1.0e-4, "{soft:?}");
        }
        // Fog that grows with depth keeps each slice's own value: the tent never mixes slices.
        let deepening = grid_of(size, |_, _, s| [0.1 * (s + 1) as f32, 0.0, 0.0, 1.0]);
        let grid = FroxelGrid {
            size,
            cells: &deepening,
        };
        for s in 0..5 {
            let soft = soften_froxel(&grid, 1, 1, s);
            assert!(
                (soft.value[0] - 0.1 * (s + 1) as f32).abs() < 1.0e-6,
                "{s}: {soft:?}"
            );
        }
        // A non-finite cell reads as clear air, not as a NaN in every neighbor.
        let mut bad = cells.clone();
        bad[5] = [f32::NAN, 0.4, f32::INFINITY, 0.5];
        let grid = FroxelGrid { size, cells: &bad };
        assert!(soften_froxel(&grid, 1, 1, 0).value.iter().all(|c| c.is_finite()));
    }

    #[test]
    fn history_read_hits_cell_centers_and_never_overshoots_an_edge() {
        let size = [8, 4, 6];
        // A hard step in x: a plain Catmull-Rom read rings past both sides of it.
        let cells = grid_of(size, |x, _, _| {
            if x < 4 {
                [0.0, 0.0, 0.0, 1.0]
            } else {
                [1.0, 1.0, 1.0, 0.2]
            }
        });
        let grid = FroxelGrid { size, cells: &cells };
        let center = |x: u32, y: u32, s: u32| {
            [
                (x as f32 + 0.5) / size[0] as f32,
                (y as f32 + 0.5) / size[1] as f32,
                (s as f32 + 0.5) / size[2] as f32,
            ]
        };
        assert_eq!(sample_froxel_history(&grid, center(2, 1, 3)), cells[2]);
        assert_eq!(
            sample_froxel_history(&grid, center(5, 2, 0)),
            [1.0, 1.0, 1.0, 0.2]
        );
        for i in 0..=40 {
            let u = i as f32 / 40.0;
            let v = sample_froxel_history(&grid, [u, 0.4, 0.5]);
            assert!((0.0..=1.0).contains(&v[0]), "u {u}: {v:?}");
            assert!((0.2..=1.0).contains(&v[3]), "u {u}: {v:?}");
        }
    }

    #[test]
    fn a_still_scene_blends_like_blend_history() {
        let current = SoftenedFroxel {
            value: [1.0, 0.5, 0.25, 0.8],
            luminance: 0.6,
            spread: 0.0,
        };
        let history = [0.0, 0.0, 0.0, 1.0];
        assert_eq!(
            filter_fog_history(&current, history, 0.85, true, false),
            blend_history(current.value, history, 0.85, true)
        );
        assert_eq!(
            filter_fog_history(&current, history, 0.85, false, true),
            current.value
        );
        let nan = filter_fog_history(&current, [f32::NAN, 0.0, 0.0, 1.0], 0.85, true, false);
        assert_eq!(nan[0], current.value[0]);
    }

    /// A lamp leaves a froxel: with the scene moving, stale history far outside this frame's
    /// spread decays at up to half per frame, against 15 % per frame for the plain blend.
    #[test]
    fn a_moving_scene_drops_stale_light_in_a_few_frames() {
        let dark = SoftenedFroxel {
            value: [0.01, 0.01, 0.01, 0.9],
            luminance: 0.01,
            spread: 0.001,
        };
        let frames_to_settle = |moving: bool| {
            let mut history = [1.0, 1.0, 1.0, 0.5];
            (1..=60)
                .find(|_| {
                    history = filter_fog_history(&dark, history, 0.85, true, moving);
                    history[0] - dark.value[0] < 0.02
                })
                .unwrap_or(61)
        };
        let plain = frames_to_settle(false);
        let filtered = frames_to_settle(true);
        assert!(plain >= 20, "plain blend settles in {plain}");
        assert!(filtered <= 8, "filtered settles in {filtered}");
    }

    /// Near 0.5 m and far 20 km, 16 exponential slices (ADR-16522). Slice 0 is under half a
    /// metre; the slice that covers 100 m is about 94 m thick and the next about 182 m.
    #[test]
    fn a_20km_far_plane_thickens_the_slices_around_100m() {
        let far = froxel_distribution_far(0.5, 20_000.0, 0.0);
        assert!((far - 20_000.0).abs() < 1.0e-2, "{far}");
        assert!((froxel_distribution_far(0.5, 20_000.0, f32::NAN) - far).abs() < 1.0e-3);
        let t0 = froxel_slice_thickness(0, FROXEL_SLICE_COUNT, 0.5, far);
        let t8 = froxel_slice_thickness(8, FROXEL_SLICE_COUNT, 0.5, far);
        let t9 = froxel_slice_thickness(9, FROXEL_SLICE_COUNT, 0.5, far);
        assert!((t0 - 0.4696).abs() < 0.01, "slice 0 {t0}");
        assert!((t8 - 93.92).abs() < 0.2, "slice 8 {t8}");
        assert!((t9 - 182.14).abs() < 0.5, "slice 9 {t9}");
        let at_100 = froxel_slice_index(100.0, FROXEL_SLICE_COUNT, 0.5, far);
        assert_eq!(at_100, 8, "100 m sits in the ~94 m slice");
        let capped = froxel_distribution_far(0.5, 20_000.0, 400.0);
        assert!((capped - 400.0).abs() < 1.0e-3, "{capped}");
        let open_i = froxel_slice_index(20.0, FROXEL_SLICE_COUNT, 0.5, far);
        let cap_i = froxel_slice_index(20.0, FROXEL_SLICE_COUNT, 0.5, capped);
        let open_t = froxel_slice_thickness(open_i, FROXEL_SLICE_COUNT, 0.5, far);
        let cap_t = froxel_slice_thickness(cap_i, FROXEL_SLICE_COUNT, 0.5, capped);
        assert!(
            cap_t < open_t * 0.7,
            "a 400 m cap thins the slice at 20 m: capped {cap_t} open {open_t}"
        );
    }
}
