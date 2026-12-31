// SPDX-License-Identifier: MPL-2.0
//! Lava: a water body drawn as molten rock (ADR-14606). The surface is opaque and self-lit: its
//! emission follows a temperature ramp, cooled crust plates float on it and drift with the
//! body's flow, and none of the water's optics (reflection, refraction, caustics, foam, glint)
//! run. Every tier draws it, Low included (it reads no scene copy).
//!
//! The crust is cellular noise (Worley 1996): the plates are the cells' interiors and the melt
//! shows in the cracks along their borders, where `F2 − F1` is small. The pattern is advected by
//! the flow with two crossfaded layers half a cycle apart (Vlachos 2010), on a cycle of its own
//! ([`LAVA_CYCLE_SECS`]) long enough for slow, viscous drift. The functions here are the CPU
//! mirror of `water_body.wgsl` `lava_heat` and `lava_surface`.
//!
//! Crust plates take the sun (screen-space visibility on the composite path, otherwise
//! unshadowed), the sky ambient and the frame's extra directional lights. With sun visibility 1
//! and no extra light, [`LavaLook::crust_lit`] matches the unshadowed sun-plus-ambient product.
//! [`LavaLook::cast_on`] is the irradiance a 1 m² melt patch sends to one receiver, and
//! [`LavaLook::heat_haze`] is the weight `regia_render`'s heat-haze pass reads (ADR-16606).
//! `haze_sources` turns each lava body into one hot-air column for that pass.

use regia_app::prelude::*;
use serde::{Deserialize, Serialize};

use super::{WaterBodyError, finite3, range};

/// Seconds per crust flow-map cycle: a layer drifts this long before it fades out and restarts.
/// A divisor of [`super::clock::WATER_CLOCK_LAP_SECS`] (50 cycles per lap). `water_body.wgsl`
/// declares the same value as `LAVA_CYCLE_SECS`.
pub const LAVA_CYCLE_SECS: f64 = 12.8;

/// Sun, sky and extra-light input for one crust sample (the CPU mirror of `lava_surface`).
///
/// Per channel `i` the lit term adds two products. The sun-and-ambient product is
/// `albedo_i / π * (sun_illuminance * max(sun_dir_y, 0) * sun_visibility * sun_color_i + ambient)`.
/// The extra-light product is `albedo_i * extra_light_in_i`.
/// `extra_light_in` is already divided by π, as `water_extra_lights` builds `light_in`.
///
/// A non-finite sun visibility is unshadowed (1). A non-finite sun illuminance, sun height, sun
/// colour, ambient or extra channel is 0. Sun illuminance, sun height, sun colour and ambient
/// are clamped at 0 before they are multiplied.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LavaCrustLight {
    /// Sun illuminance on a level surface facing the sun (the frame's `sun_dir.w`).
    pub sun_illuminance: f32,
    /// World +Y component of the unit direction toward the sun.
    pub sun_dir_y: f32,
    /// Linear sun colour.
    pub sun_color: [f32; 3],
    /// Sky ambient (the frame's `sun_color.w`).
    pub ambient: f32,
    /// Screen-space sun visibility, 0 shadowed through 1 lit. Non-finite stays unshadowed.
    pub sun_visibility: f32,
    /// Extra-light irradiance on the level surface, divided by π, per channel.
    pub extra_light_in: [f32; 3],
}

/// Heat, crust cover, melt radiance and haze weight at one lava sample.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LavaHooks {
    /// Melt heat, 0..=1.
    pub heat: f32,
    /// Crust cover, 0..=1.
    pub crust: f32,
    /// Melt radiance at `heat` (cd/m² per channel).
    pub radiance: [f32; 3],
    /// Weight `regia_render`'s heat-haze pass applies (ADR-16606).
    pub haze: f32,
}

/// The molten look of a body (a field of [`super::WaterLook`]): with it set, the body draws as
/// lava instead of water.
///
/// The emitted radiance of the melt is `emissive × luminance × heat^ramp` per channel, where the
/// heat is 1 in the middle of a crack and falls toward the crust; a larger `ramp` exponent makes
/// a channel fade sooner, so cooler melt shifts from yellow-white to deep red as a glowing body
/// does. The crust plates are dark rock lit only by the scene's light (so they read black at
/// night) plus a faint residual glow.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Reflect)]
#[serde(default)]
pub struct LavaLook {
    /// Linear colour of the hottest melt (its brightest channel is usually 1).
    pub emissive: [f32; 3],
    /// Luminance of the hottest melt (cd/m²): `emissive` is scaled by it.
    pub luminance: f32,
    /// Per-channel exponent of the temperature ramp (0.25..=16): higher fades the channel sooner
    /// as the melt cools.
    pub ramp: [f32; 3],
    /// Linear albedo of the cooled crust (0..=1), lit by the scene's sun and sky.
    pub crust_color: [f32; 3],
    /// How closed the crust is (0..=1): it sets the cracks' width, not the crust's share of the
    /// surface. At 0 wide melt channels run between the plates (about 2 % of the surface is
    /// crust), at 0.5 about a quarter is crust, at 1 the plates close to hairline cracks (about
    /// four fifths crust).
    pub crust_coverage: f32,
    /// Mean size of a crust plate (m).
    pub crust_scale: f32,
    /// Heat left in the crust (0..=1): the glow of a plate against the melt's 1.
    pub crust_glow: f32,
}

impl Default for LavaLook {
    fn default() -> Self {
        Self {
            emissive: [1.0, 0.36, 0.06],
            luminance: 2500.0,
            ramp: [1.0, 2.0, 4.0],
            crust_color: [0.05, 0.045, 0.04],
            crust_coverage: 0.5,
            crust_scale: 2.0,
            crust_glow: 0.04,
        }
    }
}

impl LavaLook {
    /// Checks every field is finite and inside its range.
    ///
    /// # Errors
    ///
    /// The first field that is not.
    pub fn validate(&self) -> Result<(), WaterBodyError> {
        finite3("lava.emissive", self.emissive)?;
        for c in self.emissive {
            range("lava.emissive", c, 0.0, 64.0)?;
        }
        range("lava.luminance", self.luminance, 0.0, 1.0e6)?;
        for c in self.ramp {
            range("lava.ramp", c, 0.25, 16.0)?;
        }
        for c in self.crust_color {
            range("lava.crust_color", c, 0.0, 1.0)?;
        }
        range("lava.crust_coverage", self.crust_coverage, 0.0, 1.0)?;
        range("lava.crust_scale", self.crust_scale, 0.05, 1000.0)?;
        range("lava.crust_glow", self.crust_glow, 0.0, 1.0)
    }

    /// The melt's radiance at `heat` (0..=1; cd/m² per channel): `emissive × luminance ×
    /// heat^ramp`.
    #[must_use]
    pub fn radiance(&self, heat: f32) -> [f32; 3] {
        let h = heat.clamp(0.0, 1.0);
        std::array::from_fn(|i| self.emissive[i] * self.luminance * h.powf(self.ramp[i]))
    }

    /// Heat (0..=1) and crust cover (0..=1) of the still pattern at world `(x, z)`.
    #[must_use]
    pub fn heat_at(&self, xz: [f32; 2]) -> (f32, f32) {
        lava_heat(xz, self.crust_scale, self.crust_coverage, self.crust_glow)
    }

    /// Heat and crust cover at world `(x, z)` on a body drifting at `flow` (m/s), `seconds` after
    /// tick 0: the two advected layers of [`lava_phases`], crossfaded.
    #[must_use]
    pub fn heat_flowing(&self, xz: [f32; 2], flow: [f32; 2], seconds: f64) -> (f32, f32) {
        let p = lava_phases(seconds);
        let cycle = LAVA_CYCLE_SECS as f32;
        let at = |phase: f32, offset: [f32; 2]| {
            self.heat_at([
                xz[0] - flow[0] * phase * cycle + offset[0],
                xz[1] - flow[1] * phase * cycle + offset[1],
            ])
        };
        let (ha, ca) = at(p.a, [0.0, 0.0]);
        let (hb, cb) = at(p.b, LAYER_B_OFFSET);
        (
            ha * p.weight_a + hb * (1.0 - p.weight_a),
            ca * p.weight_a + cb * (1.0 - p.weight_a),
        )
    }

    /// Crust radiance (cd/m² per channel) under `light`. See [`LavaCrustLight`] for the product
    /// order. The albedo is [`Self::crust_color`].
    #[must_use]
    pub fn crust_lit(&self, light: LavaCrustLight) -> [f32; 3] {
        let vis = if light.sun_visibility.is_finite() {
            light.sun_visibility.clamp(0.0, 1.0)
        } else {
            1.0
        };
        let sun_e = finite_nonneg(light.sun_illuminance);
        let sun_y = finite_nonneg(light.sun_dir_y);
        let ambient = finite_nonneg(light.ambient);
        let pi = std::f32::consts::PI;
        std::array::from_fn(|i| {
            let sun_c = finite_nonneg(light.sun_color[i]);
            let extra = if light.extra_light_in[i].is_finite() {
                light.extra_light_in[i]
            } else {
                0.0
            };
            let sun_term = sun_e * sun_y * vis * sun_c + ambient;
            self.crust_color[i] / pi * sun_term + self.crust_color[i] * extra
        })
    }

    /// Irradiance (cd/m² per channel) at a receiver `offset` meters from a 1 m² horizontal melt
    /// patch of `heat`. `n` is +Y and `l` is the unit offset. Per channel,
    /// `E_i = radiance_i * max(n·l, 0) / (π * max(d², 1e-8))`, with `d² = offset · offset` and
    /// `radiance` from [`Self::radiance`]. A zero offset, a non-finite offset, or `n·l <= 0`
    /// returns zero.
    #[must_use]
    pub fn cast_on(&self, heat: f32, offset: [f32; 3]) -> [f32; 3] {
        const MIN_D2: f32 = 1.0e-8;
        if !offset.iter().all(|c| c.is_finite()) {
            return [0.0; 3];
        }
        let d2 = offset[0] * offset[0] + offset[1] * offset[1] + offset[2] * offset[2];
        if !(d2.is_finite() && d2 > 0.0) {
            return [0.0; 3];
        }
        let n_dot_l = offset[1] / d2.sqrt();
        if !(n_dot_l.is_finite() && n_dot_l > 0.0) {
            return [0.0; 3];
        }
        let radiance = self.radiance(heat);
        let denom = std::f32::consts::PI * d2.max(MIN_D2);
        std::array::from_fn(|i| radiance[i] * n_dot_l / denom)
    }

    /// Weight the heat-haze pass applies at `heat` (clamped to 0..=1, ADR-16606). Non-finite
    /// heat is 0.
    #[must_use]
    pub fn heat_haze(heat: f32) -> f32 {
        if heat.is_finite() {
            heat.clamp(0.0, 1.0)
        } else {
            0.0
        }
    }

    /// Heat, crust, radiance and haze weight at world `(x, z)` on a body drifting at `flow`
    /// (m/s), `seconds` after tick 0.
    #[must_use]
    pub fn hooks_at(&self, xz: [f32; 2], flow: [f32; 2], seconds: f64) -> LavaHooks {
        let (heat, crust) = self.heat_flowing(xz, flow, seconds);
        LavaHooks {
            heat,
            crust,
            radiance: self.radiance(heat),
            haze: Self::heat_haze(heat),
        }
    }
}

fn finite_nonneg(value: f32) -> f32 {
    if value.is_finite() { value.max(0.0) } else { 0.0 }
}

/// World offset (m) of the second crust layer, so the two layers do not show the same plates.
pub const LAYER_B_OFFSET: [f32; 2] = [17.3, 5.9];

/// The two crust layers of one instant: phases half a cycle apart and the first layer's triangle
/// weight (Vlachos 2010), on the [`LAVA_CYCLE_SECS`] cycle.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LavaPhases {
    /// Phase of layer A in 0..1.
    pub a: f32,
    /// Phase of layer B in 0..1.
    pub b: f32,
    /// Weight of layer A (`1 − |2a − 1|`); layer B's is `1 − weight_a`.
    pub weight_a: f32,
}

/// The crust layers' phases at `seconds` (reduced in `f64`; non-finite or negative gives 0).
#[must_use]
pub fn lava_phases(seconds: f64) -> LavaPhases {
    let s = if seconds.is_finite() && seconds >= 0.0 {
        seconds
    } else {
        0.0
    };
    let a = (s / LAVA_CYCLE_SECS).fract();
    let b = (a + 0.5).fract();
    LavaPhases {
        a: a as f32,
        b: b as f32,
        weight_a: (1.0 - (2.0 * a - 1.0).abs()) as f32,
    }
}

/// PCG integer hash (Jarzynski & Olano 2020, "Hash Functions for GPU Rendering"); the WGSL
/// `lava_hash` is the same.
#[must_use]
fn pcg(v: u32) -> u32 {
    let state = v.wrapping_mul(747_796_405).wrapping_add(2_891_336_453);
    let word = ((state >> ((state >> 28) + 4)) ^ state).wrapping_mul(277_803_737);
    (word >> 22) ^ word
}

/// The feature point of cell `(i, j)`, jittered inside the cell.
fn feature(i: i32, j: i32) -> [f32; 2] {
    let h = pcg((i as u32).wrapping_add(pcg(j as u32)));
    [
        i as f32 + (h & 0xffff) as f32 / 65_535.0,
        j as f32 + (h >> 16) as f32 / 65_535.0,
    ]
}

/// Distances to the nearest and second-nearest feature points at `q` (cell units): Worley's
/// `F1` and `F2`.
#[must_use]
pub fn worley(q: [f32; 2]) -> (f32, f32) {
    let ci = q[0].floor() as i32;
    let cj = q[1].floor() as i32;
    let mut f1 = f32::MAX;
    let mut f2 = f32::MAX;
    for dj in -1..=1 {
        for di in -1..=1 {
            let p = feature(ci + di, cj + dj);
            let d = ((p[0] - q[0]).powi(2) + (p[1] - q[1]).powi(2)).sqrt();
            if d < f1 {
                f2 = f1;
                f1 = d;
            } else if d < f2 {
                f2 = d;
            }
        }
    }
    (f1, f2)
}

fn smoothstep(a: f32, b: f32, x: f32) -> f32 {
    let t = ((x - a) / (b - a)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Heat (0..=1) and crust cover (0..=1) of the still crust pattern at world `xz`: plates of mean
/// size `scale` (m) cover `coverage` of the surface; melt shows in the cracks between them, hottest
/// in the middle of a crack; a plate keeps `glow` and its own fine cracks glow dimly. The CPU
/// mirror of `water_body.wgsl` `lava_heat`.
#[must_use]
pub fn lava_heat(xz: [f32; 2], scale: f32, coverage: f32, glow: f32) -> (f32, f32) {
    heat_faded(xz, scale, coverage, glow, 1.0)
}

/// [`lava_heat`] with the plates' fine cracks scaled by `fine_fade` (0..=1), as the shader fades
/// them where a pixel covers them.
fn heat_faded(xz: [f32; 2], scale: f32, coverage: f32, glow: f32, fine_fade: f32) -> (f32, f32) {
    let s = scale.max(0.05);
    let (f1, f2) = worley([xz[0] / s, xz[1] / s]);
    let edge = f2 - f1;
    // Crack half-width in cell units: wide open melt at coverage 0, hairlines at 1.
    let w = 0.02 + 0.73 * (1.0 - coverage.clamp(0.0, 1.0));
    let crust = smoothstep(w, w + 0.12, edge);
    let melt = 1.0 - 0.6 * smoothstep(0.0, w + 0.12, edge);
    // Fine cracks across the plates, at about a third of their size.
    let mut fine = 0.0;
    if fine_fade > 0.0 {
        let (g1, g2) = worley([xz[0] / (0.37 * s) + 3.1, xz[1] / (0.37 * s) + 7.7]);
        fine = 0.3 * (1.0 - smoothstep(0.0, 0.07, g2 - g1)) * fine_fade;
    }
    let plate = glow.max(fine * (0.3 + 0.7 * glow.sqrt()));
    (melt * (1.0 - crust) + plate * crust, crust)
}

/// Crust cells per side of the square [`LavaLook::far_mean`] averages over.
const MEAN_CELLS: u32 = 24;
/// Samples per cell side in [`LavaLook::far_mean`].
const MEAN_SUB: u32 = 3;

impl LavaLook {
    /// What the shader fades the crust pattern to where a pixel covers many plates, so the
    /// distant surface keeps the near surface's average brightness and colour: per channel the
    /// mean of `heat^ramp` (the melt's radiance over [`LavaLook::radiance`]`(1)`), and in `w` the
    /// mean crust cover.
    ///
    /// The average is over the pattern without its fine cracks (they fade out first) and over
    /// the layer crossfade's weights, since the two layers' blend is less contrasted than either
    /// layer alone and the ramp's exponents make the mean of the radiance depend on that. It is
    /// taken in cell units, so it does not depend on `crust_scale`. Deterministic: a fixed grid
    /// of `MEAN_CELLS`² cells, `MEAN_SUB`² samples each.
    pub(crate) fn far_mean(&self) -> [f32; 4] {
        self.pattern_mean(MEAN_CELLS, MEAN_SUB)
    }

    fn pattern_mean(&self, cells: u32, sub: u32) -> [f32; 4] {
        let n = cells * sub;
        let mut sum = [0.0f64; 4];
        for j in 0..n {
            for i in 0..n {
                let q = [(i as f32 + 0.5) / sub as f32, (j as f32 + 0.5) / sub as f32];
                // The second layer is another stretch of the same pattern; weights spread
                // evenly over 0..1 (the golden-ratio sequence), as the cycle sweeps them.
                let k = j * n + i;
                let weight = (k as f32 * 0.618_034 + 0.5).fract();
                let (ha, ca) = heat_faded(q, 1.0, self.crust_coverage, self.crust_glow, 0.0);
                let (hb, cb) = heat_faded(
                    [q[0] + LAYER_B_OFFSET[0], q[1] + LAYER_B_OFFSET[1]],
                    1.0,
                    self.crust_coverage,
                    self.crust_glow,
                    0.0,
                );
                let heat = (ha * weight + hb * (1.0 - weight)).clamp(0.0, 1.0);
                for (c, s) in sum.iter_mut().take(3).enumerate() {
                    *s += f64::from(heat.powf(self.ramp[c]));
                }
                sum[3] += f64::from(ca * weight + cb * (1.0 - weight));
            }
        }
        let count = f64::from(n * n);
        sum.map(|s| (s / count) as f32)
    }
}

/// One hot-air column for the heat-haze pass (ADR-16606).
struct HazeGeom {
    center_xz: [f32; 2],
    surface_y: f32,
    radius_m: f32,
    flow: [f32; 2],
}

/// Hot-air columns for `regia_render`'s heat-haze pass, one per lava body, in order.
///
/// At most [`regia_render::MAX_COLUMNS`]. A body with a non-positive radius or a haze of 0 is
/// skipped. The radius is the horizontal reach of the body around its mean point, and `haze` is
/// [`LavaLook::hooks_at`] at that point.
pub(crate) fn haze_sources(bodies: &[super::WaterBody], seconds: f64) -> Vec<regia_render::LavaHazeColumn> {
    let mut out = Vec::new();
    for body in bodies {
        if out.len() >= regia_render::MAX_COLUMNS {
            break;
        }
        let Some(lava) = body.look.lava else {
            continue;
        };
        let Some(geom) = haze_geom(body) else {
            continue;
        };
        if !(geom.radius_m.is_finite() && geom.radius_m > 0.0) {
            continue;
        }
        let haze = lava.hooks_at(geom.center_xz, geom.flow, seconds).haze;
        if !(haze.is_finite() && haze > 0.0) {
            continue;
        }
        out.push(regia_render::LavaHazeColumn {
            center_xz: geom.center_xz,
            surface_y: geom.surface_y,
            radius_m: geom.radius_m,
            height_m: regia_render::COLUMN_HEIGHT_M,
            haze,
        });
    }
    out
}

/// [`haze_sources`] in the frame's local space: the bodies are world-anchored, the haze pass marches
/// rays from the local eye. `origin` is the local origin in the bodies' space (spec 78 § 12.2).
pub(crate) fn local_haze_sources(
    bodies: &[super::WaterBody],
    seconds: f64,
    origin: [f32; 3],
) -> Vec<regia_render::LavaHazeColumn> {
    let mut columns = haze_sources(bodies, seconds);
    for column in &mut columns {
        column.center_xz[0] -= origin[0];
        column.center_xz[1] -= origin[2];
        column.surface_y -= origin[1];
    }
    columns
}

fn point_finite(p: [f32; 3]) -> bool {
    p.iter().all(|c| c.is_finite())
}

fn finite_flow(flow: [f32; 2]) -> [f32; 2] {
    if flow.iter().all(|c| c.is_finite()) {
        flow
    } else {
        [0.0, 0.0]
    }
}

fn haze_geom(body: &super::WaterBody) -> Option<HazeGeom> {
    match &body.shape {
        super::WaterShape::Plane {
            center,
            half_extent,
            flow,
        } => {
            if !point_finite(*center) || !half_extent.iter().all(|c| c.is_finite()) {
                return None;
            }
            Some(HazeGeom {
                center_xz: [center[0], center[2]],
                surface_y: center[1],
                radius_m: half_extent[0].hypot(half_extent[1]),
                flow: finite_flow(*flow),
            })
        }
        super::WaterShape::Ribbon { points } => ribbon_geom(body, points),
        super::WaterShape::Outline {
            level, outline, flow, ..
        } => {
            if !level.is_finite() {
                return None;
            }
            let finite: Vec<[f32; 2]> = outline
                .iter()
                .copied()
                .filter(|p| p.iter().all(|c| c.is_finite()))
                .collect();
            mean_disc(finite.iter().map(|p| [p[0], *level, p[1]]), finite_flow(*flow))
        }
        super::WaterShape::Mesh { vertices, .. } => {
            let finite: Vec<&super::WaterMeshVertex> =
                vertices.iter().filter(|v| point_finite(v.position)).collect();
            if finite.is_empty() {
                return None;
            }
            let mut fx = 0.0f64;
            let mut fz = 0.0f64;
            let mut n = 0u32;
            for v in &finite {
                if v.flow.iter().all(|c| c.is_finite()) {
                    fx += f64::from(v.flow[0]);
                    fz += f64::from(v.flow[1]);
                    n += 1;
                }
            }
            let flow = if n == 0 {
                [0.0, 0.0]
            } else {
                [(fx / f64::from(n)) as f32, (fz / f64::from(n)) as f32]
            };
            mean_disc(finite.iter().map(|v| v.position), flow)
        }
    }
}

fn ribbon_geom(body: &super::WaterBody, points: &[super::RibbonPoint]) -> Option<HazeGeom> {
    let finite: Vec<usize> = points
        .iter()
        .enumerate()
        .filter(|(_, p)| point_finite(p.position) && p.width.is_finite() && p.width > 0.0)
        .map(|(i, _)| i)
        .collect();
    let geom = mean_disc(finite.iter().map(|&i| points[i].position), [0.0, 0.0])?;
    let mut radius = 0.0f32;
    for &i in &finite {
        let p = &points[i];
        let d = (p.position[0] - geom.center_xz[0]).hypot(p.position[2] - geom.center_xz[1]);
        radius = radius.max(d + 0.5 * p.width);
    }
    let flow = ribbon_flow(body, points, &finite);
    Some(HazeGeom {
        radius_m: radius,
        flow,
        ..geom
    })
}

fn ribbon_flow(body: &super::WaterBody, points: &[super::RibbonPoint], finite: &[usize]) -> [f32; 2] {
    if finite.len() < 2 {
        return [0.0, 0.0];
    }
    let a = points[finite[0]].position;
    let b = points[finite[1]].position;
    let dx = b[0] - a[0];
    let dz = b[2] - a[2];
    let len = dx.hypot(dz);
    if !(len.is_finite() && len > 0.0) {
        return [0.0, 0.0];
    }
    let speeds = body.point_speeds();
    let speed = speeds.get(finite[0]).copied().unwrap_or(0.0);
    if !speed.is_finite() {
        return [0.0, 0.0];
    }
    [dx / len * speed, dz / len * speed]
}

fn mean_disc(points: impl Iterator<Item = [f32; 3]>, flow: [f32; 2]) -> Option<HazeGeom> {
    let mut n = 0u32;
    let mut x = 0.0f64;
    let mut y = 0.0f64;
    let mut z = 0.0f64;
    let mut stored = Vec::new();
    for p in points {
        if !point_finite(p) {
            continue;
        }
        x += f64::from(p[0]);
        y += f64::from(p[1]);
        z += f64::from(p[2]);
        n += 1;
        stored.push(p);
    }
    if n == 0 {
        return None;
    }
    let center_xz = [(x / f64::from(n)) as f32, (z / f64::from(n)) as f32];
    let surface_y = (y / f64::from(n)) as f32;
    let mut radius = 0.0f32;
    for p in stored {
        radius = radius.max((p[0] - center_xz[0]).hypot(p[2] - center_xz[1]));
    }
    Some(HazeGeom {
        center_xz,
        surface_y,
        radius_m: radius,
        flow,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_validate_and_bad_values_are_refused() {
        assert_eq!(LavaLook::default().validate(), Ok(()));
        let bad = LavaLook {
            crust_coverage: 1.5,
            ..LavaLook::default()
        };
        assert!(matches!(
            bad.validate(),
            Err(WaterBodyError::OutOfRange {
                name: "lava.crust_coverage",
                ..
            })
        ));
        let nan = LavaLook {
            emissive: [f32::NAN, 0.0, 0.0],
            ..LavaLook::default()
        };
        assert!(matches!(nan.validate(), Err(WaterBodyError::NotFinite(_))));
        let flat = LavaLook {
            ramp: [0.0, 1.0, 1.0],
            ..LavaLook::default()
        };
        assert!(flat.validate().is_err());
    }

    #[test]
    fn the_ramp_reddens_as_the_melt_cools() {
        let look = LavaLook::default();
        let hot = look.radiance(1.0);
        let cool = look.radiance(0.4);
        for (got, want) in hot.iter().zip([2500.0f32, 900.0, 150.0]) {
            assert!((got - want).abs() < 1.0e-3 * want, "{hot:?}");
        }
        // Every channel dims, green and blue faster than red.
        assert!(cool.iter().zip(hot).all(|(c, h)| *c < h));
        assert!(cool[1] / cool[0] < hot[1] / hot[0]);
        assert!(cool[2] / cool[0] < hot[2] / hot[0]);
        assert_eq!(look.radiance(0.0), [0.0; 3]);
    }

    #[test]
    fn worley_distances_are_ordered_and_bounded() {
        for k in 0..400 {
            let q = [k as f32 * 0.173 - 30.0, (k * 7 % 31) as f32 * 0.29 - 4.0];
            let (f1, f2) = worley(q);
            assert!(f1 <= f2, "{q:?}");
            // A feature point lies inside the query's own cell.
            assert!(f1 < std::f32::consts::SQRT_2 + 1.0e-4, "{q:?}");
        }
    }

    fn mean_crust(coverage: f32) -> f32 {
        let mut sum = 0.0;
        let n = 80;
        for j in 0..n {
            for i in 0..n {
                let (_, c) = lava_heat([i as f32 * 0.25, j as f32 * 0.25], 2.0, coverage, 0.04);
                sum += c;
            }
        }
        sum / (n * n) as f32
    }

    #[test]
    fn coverage_sets_the_share_of_crust() {
        let (low, mid, high) = (mean_crust(0.0), mean_crust(0.5), mean_crust(1.0));
        assert!(low < 0.1, "{low}");
        assert!(low < mid && mid < high, "{low} {mid} {high}");
        assert!(high > 0.75, "{high}");
    }

    /// The far-field mean is the pattern's: it matches a denser, larger average for open,
    /// default and closed crusts and a steep ramp, where the single mean heat raised to the ramp
    /// (`mean(heat)^ramp`) is far darker and redder than the pattern it stands for.
    #[test]
    fn the_far_mean_matches_the_pattern_average() {
        for coverage in [0.0f32, 0.5, 1.0] {
            for ramp in [[1.0f32, 2.0, 4.0], [1.0, 4.0, 8.0]] {
                let look = LavaLook {
                    crust_coverage: coverage,
                    ramp,
                    ..LavaLook::default()
                };
                let got = look.far_mean();
                let want = look.pattern_mean(64, 4);
                for c in 0..4 {
                    assert!(
                        (got[c] - want[c]).abs() < 0.02,
                        "{coverage} {ramp:?}: {got:?} vs {want:?}"
                    );
                }
                // Every channel lies between the coolest and hottest heat's.
                for c in 0..3 {
                    assert!(got[c] > 0.0 && got[c] < 1.0, "{got:?}");
                }
            }
        }
        // The steeper channels average well above the mean heat's own power (red's ramp is 1, so
        // its mean is the mean heat).
        let mean = LavaLook::default().far_mean();
        assert!(mean[1] > 1.1 * mean[0].powf(2.0), "{mean:?}");
        assert!(mean[2] > 1.5 * mean[0].powf(4.0), "{mean:?}");
    }

    #[test]
    fn the_far_mean_does_not_depend_on_plate_size() {
        let small = LavaLook {
            crust_scale: 0.3,
            ..LavaLook::default()
        };
        assert_eq!(small.far_mean(), LavaLook::default().far_mean());
    }

    #[test]
    fn cracks_are_hotter_than_plates() {
        let look = LavaLook::default();
        let (mut crack, mut plate) = (Vec::new(), Vec::new());
        for j in 0..60 {
            for i in 0..60 {
                let (h, c) = look.heat_at([i as f32 * 0.2, j as f32 * 0.2]);
                if c < 0.01 {
                    crack.push(h);
                } else if c > 0.99 {
                    plate.push(h);
                }
            }
        }
        let mean = |v: &[f32]| v.iter().sum::<f32>() / v.len().max(1) as f32;
        assert!(!crack.is_empty() && !plate.is_empty());
        assert!(mean(&crack) > 0.5, "{}", mean(&crack));
        assert!(mean(&plate) < 0.2, "{}", mean(&plate));
    }

    #[test]
    fn phases_cross_fade_and_restart_unseen() {
        let p0 = lava_phases(0.0);
        assert_eq!((p0.a, p0.b, p0.weight_a), (0.0, 0.5, 0.0));
        let half = lava_phases(LAVA_CYCLE_SECS * 0.5);
        assert!((half.weight_a - 1.0).abs() < 1.0e-6);
        assert_eq!(lava_phases(f64::NAN), p0);
        // The cycle divides the shader clock's lap.
        let laps = super::super::clock::WATER_CLOCK_LAP_SECS / LAVA_CYCLE_SECS;
        assert_eq!(laps, laps.round());
    }

    /// The crust drifts with the flow: the pattern a short time later matches the earlier one
    /// moved downstream by `flow × dt`, and matches it worse unmoved or moved upstream.
    #[test]
    fn crust_moves_with_the_flow() {
        let look = LavaLook::default();
        let flow = [0.5f32, 0.0];
        let (t0, dt) = (LAVA_CYCLE_SECS * 0.45, 1.0);
        let row = |t: f64, shift: f32| -> Vec<f32> {
            (0..400)
                .map(|i| {
                    let x = i as f32 * 0.05 - shift;
                    look.heat_flowing([x, 1.3], flow, t).0
                })
                .collect()
        };
        let before = row(t0, 0.0);
        let err = |shift: f32| -> f32 {
            let after = row(t0 + dt, -shift);
            before
                .iter()
                .zip(&after)
                .map(|(a, b)| (a - b).powi(2))
                .sum::<f32>()
        };
        let downstream = err(0.5);
        assert!(downstream < 0.25 * err(0.0), "{downstream} {}", err(0.0));
        assert!(downstream < 0.25 * err(-0.5), "{downstream} {}", err(-0.5));
    }

    /// The haze stands over the lava after a floating-origin rebase, as hot as before it.
    #[test]
    fn haze_columns_move_with_the_local_origin() {
        use super::{haze_sources, local_haze_sources};
        use crate::water_body::{WaterBody, WaterLook};
        let lava = WaterBody::plane(
            [1000.0, 2.0, -300.0],
            [3.0, 4.0],
            WaterLook::lava(LavaLook::default()),
        );
        let bodies = [lava];
        let world = haze_sources(&bodies, 7.0);
        assert_eq!(local_haze_sources(&bodies, 7.0, [0.0; 3]), world);
        let local = local_haze_sources(&bodies, 7.0, [1024.0, 64.0, -256.0]);
        assert_eq!(local[0].center_xz, [-24.0, -44.0]);
        assert_eq!(local[0].surface_y, -62.0);
        assert_eq!(
            (local[0].radius_m, local[0].height_m, local[0].haze),
            (world[0].radius_m, world[0].height_m, world[0].haze)
        );
        assert!(include_str!("gpu.rs").contains("super::lava::local_haze_sources("));
    }

    #[test]
    fn haze_sources_follow_the_body_and_drop_water() {
        use super::haze_sources;
        use crate::water_body::{RibbonPoint, WaterBody, WaterLook, WaterMeshVertex, WaterShape};

        let water = WaterBody::plane([1.0, 2.0, 3.0], [4.0, 5.0], WaterLook::lake());
        assert!(haze_sources(&[water], 0.0).is_empty());

        let lava = WaterBody::plane([1.0, 2.0, 3.0], [3.0, 4.0], WaterLook::lava(LavaLook::default()));
        let columns = haze_sources(&[lava], 0.0);
        assert_eq!(columns.len(), 1);
        assert_eq!(columns[0].center_xz, [1.0, 3.0]);
        assert_eq!(columns[0].surface_y, 2.0);
        assert_eq!(columns[0].radius_m, 5.0);
        assert!(columns[0].haze > 0.0);
        assert_eq!(columns[0].height_m, regia_render::COLUMN_HEIGHT_M);

        let ribbon = WaterBody::ribbon(
            vec![
                RibbonPoint {
                    position: [0.0, 1.0, 0.0],
                    width: 2.0,
                    depth: 0.5,
                    speed: Some(2.0),
                },
                RibbonPoint {
                    position: [4.0, 1.0, 0.0],
                    width: 2.0,
                    depth: 0.5,
                    speed: Some(2.0),
                },
            ],
            WaterLook::lava(LavaLook::default()),
        );
        let columns = haze_sources(&[ribbon], 1.0);
        assert_eq!(columns.len(), 1);
        assert_eq!(columns[0].center_xz, [2.0, 0.0]);
        assert_eq!(columns[0].surface_y, 1.0);
        assert_eq!(columns[0].radius_m, 3.0);

        let mut outline = WaterBody::plane([0.0; 3], [1.0, 1.0], WaterLook::lava(LavaLook::default()));
        outline.shape = WaterShape::Outline {
            level: 4.0,
            outline: vec![[0.0, 0.0], [6.0, 0.0], [0.0, 8.0]],
            holes: Vec::new(),
            flow: [0.0, 0.0],
        };
        let columns = haze_sources(&[outline], 0.0);
        assert_eq!(columns[0].surface_y, 4.0);
        assert!(columns[0].radius_m > 0.0);

        let mut mesh = WaterBody::plane([0.0; 3], [1.0, 1.0], WaterLook::lava(LavaLook::default()));
        mesh.shape = WaterShape::Mesh {
            vertices: vec![
                WaterMeshVertex {
                    position: [0.0, 1.0, 0.0],
                    flow: [2.0, 0.0],
                    depth: None,
                },
                WaterMeshVertex {
                    position: [4.0, 1.0, 0.0],
                    flow: [0.0, 2.0],
                    depth: None,
                },
            ],
            indices: vec![0, 1, 0],
        };
        let columns = haze_sources(&[mesh], 0.0);
        assert_eq!(columns[0].center_xz, [2.0, 0.0]);
        assert_eq!(columns[0].radius_m, 2.0);

        let mut bodies = Vec::new();
        for i in 0..regia_render::MAX_COLUMNS + 1 {
            bodies.push(WaterBody::plane(
                [i as f32, 0.0, 0.0],
                [1.0, 1.0],
                WaterLook::lava(LavaLook::default()),
            ));
        }
        assert_eq!(haze_sources(&bodies, 0.0).len(), regia_render::MAX_COLUMNS);

        let flat = WaterBody::plane([0.0; 3], [0.0, 0.0], WaterLook::lava(LavaLook::default()));
        assert!(haze_sources(&[flat], 0.0).is_empty());
    }
}

#[cfg(test)]
mod kib_lava_light_query {
    use glam::{Quat, Vec3};
    use regia_app::prelude::*;

    use regia_render::MAX_EXTRA_DIRECTIONAL;

    use super::super::float::{FloatPose, Floater, float_forces};
    use super::super::gpu::SHADER;
    use super::super::query::{BodyRef, lava_raycast_all, lava_surface_at, raycast_all, surface_at};
    use super::super::receive::{DepthTexels, ExtraLightTile, Receiver, extra_light_input};
    use super::super::{WaterBody, WaterClock, WaterLook, WaterSurface};
    use super::{LavaCrustLight, LavaLook};

    fn entity(index: u32) -> Entity {
        Entity::from_raw_u32(index).expect("entity index")
    }

    fn one<'a>(body: &'a WaterBody) -> [BodyRef<'a>; 1] {
        [BodyRef {
            entity: entity(1),
            body,
            shore: None,
        }]
    }

    fn clock() -> WaterClock {
        WaterClock::default()
    }

    fn water_at(bodies: &[WaterBody], x: f32, z: f32) -> Option<WaterSurface> {
        let refs = bodies.iter().enumerate().map(|(i, body)| BodyRef {
            entity: entity(i as u32 + 1),
            body,
            shore: None,
        });
        surface_at(refs, x, z, &clock(), false, None).map(|(_, surface)| surface)
    }

    fn pose_at(y: f32) -> FloatPose {
        FloatPose {
            position: Vec3::new(0.0, y, 0.0),
            rotation: Quat::IDENTITY,
            center_of_mass: Vec3::new(0.0, y, 0.0),
            linear_velocity: Vec3::ZERO,
            angular_velocity: Vec3::ZERO,
        }
    }

    fn lava_plane(y: f32) -> WaterBody {
        WaterBody::plane([0.0, y, 0.0], [20.0, 20.0], WaterLook::lava(LavaLook::default()))
    }

    fn lake_plane(y: f32) -> WaterBody {
        WaterBody::plane([0.0, y, 0.0], [20.0, 20.0], WaterLook::lake())
    }

    /// The WGSL function, not the rest of the shader, so a water-path call does not count.
    fn lava_surface_fn() -> &'static str {
        let start = SHADER.find("fn lava_surface(").expect("lava_surface");
        let rest = &SHADER[start..];
        let end = rest.find("\n@fragment").expect("fragment after lava_surface");
        &rest[..end]
    }

    #[test]
    fn kib_lava_light_query_surface_skips_lava() {
        let lava = lava_plane(0.0);
        assert!(
            surface_at(one(&lava), 0.0, 0.0, &clock(), false, None).is_none(),
            "a lava plane is not a water surface"
        );
    }

    #[test]
    fn kib_lava_light_query_probe_skips_lava() {
        let lava = lava_plane(0.0);
        assert!(
            lava.probe(0.0, 0.0).is_none(),
            "water.probe does not answer a lava body"
        );
        assert!(
            lava.lava_probe(0.0, 0.0).is_some(),
            "lava_probe answers the lava body"
        );
        let lake = lake_plane(0.0);
        assert!(lake.probe(0.0, 0.0).is_some(), "a lake still probes as water");
        assert!(lake.lava_probe(0.0, 0.0).is_none(), "lava_probe skips water");
        assert!(
            lava.surface_on(0.0, 0.0, &clock(), None).is_some(),
            "drawing still resolves a lava plane"
        );
    }

    #[test]
    fn kib_lava_light_query_raycast_skips_lava() {
        let lava = lava_plane(0.0);
        let hit = raycast_all(
            one(&lava),
            [0.0, 10.0, 0.0],
            [0.0, -1.0, 0.0],
            40.0,
            &clock(),
            false,
            None,
        );
        assert!(hit.is_none(), "a water ray does not cross lava");
        let lava_hit = lava_raycast_all(
            one(&lava),
            [0.0, 10.0, 0.0],
            [0.0, -1.0, 0.0],
            40.0,
            &clock(),
            false,
        )
        .expect("the lava query crosses the lava plane");
        assert!((lava_hit.1.surface.height - 0.0).abs() < 1.0e-3);
    }

    #[test]
    fn kib_lava_light_query_floater_stays_dry_on_lava() {
        let lava = lava_plane(0.0);
        let dry = float_forces(
            &Floater::sphere(0.5),
            &pose_at(0.0),
            |x, z| water_at(std::slice::from_ref(&lava), x, z),
            9.81,
        );
        assert_eq!(dry.wet_points, 0, "a floater does not float on lava");
        let lake = lake_plane(0.0);
        let wet = float_forces(
            &Floater::sphere(0.5),
            &pose_at(0.0),
            |x, z| water_at(std::slice::from_ref(&lake), x, z),
            9.81,
        );
        assert!(wet.wet_points > 0, "the same floater is wet on a lake");
    }

    #[test]
    fn kib_lava_light_query_overlap_keeps_lower_water() {
        let bodies = [lava_plane(2.0), lake_plane(0.0)];
        let surface = water_at(&bodies, 0.0, 0.0).expect("the lake under the lava");
        assert_eq!(
            surface.height, 0.0,
            "the water query answers the lake, not the lava"
        );
        let on_lake = float_forces(
            &Floater::sphere(0.4),
            &pose_at(0.0),
            |x, z| water_at(&bodies, x, z),
            9.81,
        );
        assert!(on_lake.wet_points > 0, "a floater on the lower lake stays wet");
        let on_lava = float_forces(
            &Floater::sphere(0.3),
            &pose_at(2.0),
            |x, z| water_at(&bodies, x, z),
            9.81,
        );
        assert_eq!(
            on_lava.wet_points, 0,
            "a floater that only meets the lava stays dry"
        );
        let refs = bodies.iter().enumerate().map(|(i, body)| BodyRef {
            entity: entity(i as u32 + 1),
            body,
            shore: None,
        });
        let lava = lava_surface_at(refs, 0.0, 0.0, &clock(), false).expect("the lava sheet");
        assert_eq!(
            lava.1.height, 2.0,
            "the lava query answers the lava, not the lake"
        );
    }

    #[test]
    fn kib_lava_light_query_shader_shadows_and_extra_lights() {
        let body = lava_surface_fn();
        assert!(
            body.contains("sun_visibility("),
            "the crust is not shadowed by the sun"
        );
        assert!(
            body.contains("extra.light_in"),
            "extra directional lights do not light the crust"
        );
    }

    fn noon() -> LavaCrustLight {
        LavaCrustLight {
            sun_illuminance: 1000.0,
            sun_dir_y: 0.5,
            sun_color: [0.9, 0.8, 0.7],
            ambient: 40.0,
            sun_visibility: 1.0,
            extra_light_in: [0.0; 3],
        }
    }

    #[test]
    fn kib_lava_light_query_unshadowed_matches_old_formula() {
        let look = LavaLook::default();
        let light = noon();
        let lit = look.crust_lit(light);
        let old = std::array::from_fn(|i| {
            let sun = light.sun_illuminance * light.sun_dir_y * light.sun_color[i] + light.ambient;
            look.crust_color[i] / std::f32::consts::PI * sun
        });
        assert_eq!(lit, old);
    }

    #[test]
    fn kib_lava_light_query_sun_shadow_darkens_sun_only() {
        let look = LavaLook::default();
        let lit = look.crust_lit(noon());
        let dark = look.crust_lit(LavaCrustLight {
            sun_visibility: 0.0,
            ..noon()
        });
        let ambient = std::array::from_fn(|i| look.crust_color[i] / std::f32::consts::PI * 40.0);
        assert_eq!(dark, ambient);
        assert!(lit[0] > dark[0] && lit[1] > dark[1] && lit[2] > dark[2]);
    }

    /// An orthographic light looking straight down: the same tile the water extra-light test uses.
    fn down_tile() -> ExtraLightTile {
        ExtraLightTile {
            view_proj: [
                [1.0, 0.0, 0.0, 0.0],
                [0.0, 0.0, -0.05, 0.0],
                [0.0, -1.0, 0.0, 0.0],
                [0.0, 0.0, 0.5, 1.0],
            ],
            uv: [1.0, 1.0, 0.0, 0.0],
            bias: [0.01, 0.05, 0.0, 0.0],
        }
    }

    fn receiver() -> Receiver {
        Receiver {
            p: [0.0, 0.0, 0.0],
            normal: [0.0, 1.0, 0.0],
            origin: [0.0; 3],
            eye: [0.0, 2.0, -5.0],
        }
    }

    fn rows_red(code: f32) -> [[f32; 4]; 2 * MAX_EXTRA_DIRECTIONAL] {
        let mut rows = [[0.0; 4]; 2 * MAX_EXTRA_DIRECTIONAL];
        rows[0] = [0.0, -1.0, 0.0, 1.0];
        rows[1] = [10.0, 0.0, 0.0, code];
        rows
    }

    #[test]
    fn kib_lava_light_query_colored_extra_light() {
        let look = LavaLook::default();
        let tiles = [down_tile()];
        let at = receiver();
        let far = [1.0f32];
        let near = [0.25f32];
        let lit_atlas = DepthTexels {
            width: 1,
            height: 1,
            depth: &far,
        };
        let shadow_atlas = DepthTexels {
            width: 1,
            height: 1,
            depth: &near,
        };
        let red = extra_light_input(&rows_red(1.0), &at, &tiles, &lit_atlas);
        let shadowed = extra_light_input(&rows_red(1.0), &at, &tiles, &shadow_atlas);
        let uncoded = extra_light_input(&rows_red(0.0), &at, &tiles, &shadow_atlas);
        assert_eq!(shadowed, [0.0; 3]);
        assert!(red[0] > 0.0 && red[1] == 0.0 && red[2] == 0.0);
        assert_eq!(uncoded, red, "a code of 0 stays lit");
        let dark = LavaCrustLight {
            sun_illuminance: 0.0,
            sun_dir_y: 0.0,
            sun_color: [0.0; 3],
            ambient: 0.0,
            sun_visibility: 1.0,
            extra_light_in: [0.0; 3],
        };
        let base = look.crust_lit(dark);
        let colored = look.crust_lit(LavaCrustLight {
            extra_light_in: red,
            ..dark
        });
        let blocked = look.crust_lit(LavaCrustLight {
            extra_light_in: shadowed,
            ..dark
        });
        assert_eq!(blocked, base);
        assert_eq!(colored[1], base[1]);
        assert_eq!(colored[2], base[2]);
        assert_eq!(colored[0], base[0] + look.crust_color[0] * red[0]);
    }

    #[test]
    fn kib_lava_light_query_cast_falls_with_distance() {
        let look = LavaLook::default();
        let hot = look.radiance(1.0);
        let pi = std::f32::consts::PI;
        assert_eq!(
            look.cast_on(1.0, [0.0, 1.0, 0.0]),
            std::array::from_fn(|i| hot[i] / pi)
        );
        assert_eq!(
            look.cast_on(1.0, [0.0, 2.0, 0.0]),
            std::array::from_fn(|i| hot[i] / (pi * 4.0))
        );
        assert_eq!(look.cast_on(1.0, [0.0; 3]), [0.0; 3]);
        assert_eq!(look.cast_on(1.0, [f32::NAN, 1.0, 0.0]), [0.0; 3]);
        assert_eq!(look.cast_on(1.0, [0.0, -1.0, 0.0]), [0.0; 3]);
    }

    #[test]
    fn kib_lava_light_query_heat_haze_tracks_heat() {
        assert_eq!(LavaLook::heat_haze(0.25), 0.25);
        assert_eq!(LavaLook::heat_haze(2.0), 1.0);
        assert_eq!(LavaLook::heat_haze(-1.0), 0.0);
        assert_eq!(LavaLook::heat_haze(f32::NAN), 0.0);
        let look = LavaLook::default();
        let hooks = look.hooks_at([0.2, 0.4], [0.0, 0.0], 0.0);
        assert_eq!(hooks.haze, LavaLook::heat_haze(hooks.heat));
        assert_eq!(hooks.radiance, look.radiance(hooks.heat));
        assert!((0.0..=1.0).contains(&hooks.heat));
        assert!((0.0..=1.0).contains(&hooks.crust));
    }

    #[test]
    fn kib_lava_light_query_defaults_unchanged() {
        let look = LavaLook::default();
        assert_eq!(look.emissive, [1.0, 0.36, 0.06]);
        assert_eq!(look.luminance, 2500.0);
        assert_eq!(look.ramp, [1.0, 2.0, 4.0]);
        assert_eq!(look.crust_color, [0.05, 0.045, 0.04]);
        assert_eq!(look.crust_coverage, 0.5);
        assert_eq!(look.crust_scale, 2.0);
        assert_eq!(look.crust_glow, 0.04);
    }

    #[test]
    fn kib_lava_light_query_bad_light_is_not_nan() {
        let look = LavaLook::default();
        let lit = look.crust_lit(LavaCrustLight {
            sun_illuminance: f32::NAN,
            sun_dir_y: f32::INFINITY,
            sun_color: [f32::NAN, 1.0, f32::NEG_INFINITY],
            ambient: f32::NAN,
            sun_visibility: f32::NAN,
            extra_light_in: [f32::NAN, 1.0, f32::INFINITY],
        });
        assert!(lit.iter().all(|c| c.is_finite()), "{lit:?}");
        assert_eq!(lit[1], look.crust_color[1]);
        assert_eq!(lit[0], 0.0);
        assert_eq!(lit[2], 0.0);
    }
}
