// SPDX-License-Identifier: MPL-2.0
//! Weather coupling of the plant dynamics (spec 141 § 10, ADR-11116): rain weight, snow load and
//! shedding, and storm breaks, all on the CPU mirror so a server decides them deterministically.
//!
//! - **Rain weight** (§ 10.1): wet leaves carry a water film `Δm = ρ_water t_film A_leaf w` (film
//!   by preset, wetness `w` from spec 99's `SurfaceWeather`). The added mass lowers each kept mode
//!   by the first-order (Rayleigh) perturbation `ω'_k = ω_k / sqrt(1 + ΔM_k)` with
//!   `ΔM_k = Σ_b Δm_b |v_k(b)|²`, `v_k(b)` the displacement of bone `b`'s midpoint (where the cook
//!   lumps its mass) per unit `q_k`; the mode shapes are renormalized by the same factor, so no
//!   eigen solve runs at run time. The weight also droops the plant (below).
//! - **Snow load** (§ 10.2): snow settles on the upward-facing leaf and branch area from spec 99's
//!   snow depth (capped by what the preset's foliage holds). A load `F_b = −g Δm_b ŷ` at each
//!   midpoint gives the generalized force `f_k = Σ_b v_k(b) · F_b` and the static residual's
//!   sample-point force, so the integrated pose settles on the static droop
//!   `α = Σ φ_k f_k / ω_k² + Σ_s R_s F_s` (mode-acceleration). When a bone's displayed bend or
//!   stress ratio passes the preset's shed threshold, the snow of its subtree is shed
//!   ([`PlantSnow::shed`]): the load resets and the plant springs up through its modes.
//! - **Storm breaks** (§ 10.3): the bending stress at a joint is `σ = k |α| / S` (joint stiffness,
//!   displayed angle, section modulus). A breakable plant breaks the first joint whose `σ` passes
//!   the modulus of rupture times its seeded flaw factor (`0.6..1.0`, [`flaw_factor`]); its
//!   subtree is hidden and becomes a debris body through `regia_physics::destruction` with the
//!   subtree's cooked mass ([`BreakDebris`]).
//!
//! Original code (spec 141 § 17: Craig and Kurdila for the static residual, Rayleigh's quotient for
//! the mass perturbation, Pirk et al. 2014 for stress-driven breaks).

use super::runtime::{SpeciesTable, displayed_angle, zoh_transition};
use super::{MAX_PLANT_MODES, MAX_WIND_SAMPLES, NO_PARENT, PlantDynamics, foliage_preset};

/// Density of water, kg/m³.
pub const WATER_DENSITY_KG_M3: f64 = 1000.0;
/// Density of snow held on foliage, kg/m³ (settled fresh snow).
pub const SNOW_DENSITY_KG_M3: f64 = 150.0;
/// Gravity, m/s².
pub const GRAVITY_M_S2: f64 = 9.81;
/// Flaw factors are drawn in `FLAW_RANGE[0]..FLAW_RANGE[1]` (spec 141 § 10.3).
pub const FLAW_RANGE: [f32; 2] = [0.6, 1.0];
/// Wood density a preset-less model is assumed to have, kg/m³ (its leaf mass estimate).
const DEFAULT_WOOD_DENSITY: f64 = 800.0;
/// Leaf areal density a preset-less model is assumed to have, kg/m².
const DEFAULT_LEAF_AREAL_DENSITY: f64 = 0.2;

/// The weather constants of a preset (spec 141 § 10): kept beside the preset table so
/// additional presets get the defaults until they set their own.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlantWeatherParams {
    /// Water film on wet leaves, metres (0.1-0.3 mm).
    pub film_m: f64,
    /// The snow depth the foliage holds at most, metres.
    pub snow_hold_m: f64,
    /// Displayed bend past which a bone sheds its subtree's snow, radians.
    pub shed_angle_rad: f32,
    /// Stress ratio (`σ` over the modulus of rupture) past which a bone sheds.
    pub shed_stress_ratio: f32,
}

impl Default for PlantWeatherParams {
    fn default() -> Self {
        Self {
            film_m: 0.2e-3,
            snow_hold_m: 0.05,
            shed_angle_rad: 0.35,
            shed_stress_ratio: 0.5,
        }
    }
}

/// The weather constants of preset `name` (the defaults for a preset without its own row).
#[must_use]
pub fn plant_weather_params(name: &str) -> PlantWeatherParams {
    let d = PlantWeatherParams::default();
    match name {
        "conifer" => PlantWeatherParams {
            film_m: 0.1e-3,
            snow_hold_m: 0.12,
            shed_angle_rad: 0.45,
            ..d
        },
        "broadleaf_tree" => PlantWeatherParams {
            film_m: 0.15e-3,
            snow_hold_m: 0.04,
            ..d
        },
        "shrub" | "grass_clump" | "reed" => PlantWeatherParams {
            film_m: 0.25e-3,
            snow_hold_m: 0.06,
            shed_angle_rad: 0.5,
            ..d
        },
        _ => d,
    }
}

/// The weather a plant stands in (spec 99 `SurfaceWeather`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PlantWeather {
    /// Wetness of exposed surfaces, `0..1`.
    pub wetness: f32,
    /// Settled snow depth, metres.
    pub snow_depth_m: f32,
}

impl PlantWeather {
    /// Dry, no snow.
    pub const DRY: Self = Self {
        wetness: 0.0,
        snow_depth_m: 0.0,
    };
}

fn clean(x: f32, max: f32) -> f64 {
    if x.is_finite() {
        f64::from(x.clamp(0.0, max))
    } else {
        0.0
    }
}

fn sub(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

/// The displacement of `point` (rigid on bone `bone`) per unit `q_k`: the linearized chain
/// `Σ_j Σ_a φ_k(j)_a (a_j,a × (p − c_j))` over the joints `j` from the bone to its root.
#[must_use]
pub fn mode_point_shape(model: &PlantDynamics, k: usize, bone: usize, point: [f64; 3]) -> [f64; 3] {
    let nb = model.bones.len();
    let mut out = [0.0f64; 3];
    let mut j = bone;
    let mut guard = 0usize;
    while j < nb && guard <= nb {
        let b = &model.bones[j];
        let phi = model.angle_shape(k, j);
        let r = sub(point, b.pivot.map(f64::from));
        let axes = [b.axis0.map(f64::from), b.axis1()];
        for (a, axis) in axes.iter().enumerate() {
            let c = cross(*axis, r);
            let p = f64::from(phi[a]);
            out = [out[0] + c[0] * p, out[1] + c[1] * p, out[2] + c[2] * p];
        }
        if b.parent == NO_PARENT {
            break;
        }
        j = usize::from(b.parent);
        guard += 1;
    }
    out
}

fn midpoint(model: &PlantDynamics, b: usize) -> [f64; 3] {
    let bone = &model.bones[b];
    let (p, t) = (bone.pivot.map(f64::from), bone.tip.map(f64::from));
    [0.5 * (p[0] + t[0]), 0.5 * (p[1] + t[1]), 0.5 * (p[2] + t[2])]
}

/// The leaf area carried by each bone, m²: the bone's cooked mass less its wood
/// (`ρ_w π r² L`, the preset's wood density) over the preset's leaf areal density.
#[must_use]
pub fn bone_leaf_areas(model: &PlantDynamics) -> Vec<f64> {
    let preset = foliage_preset(&model.preset);
    let rho_w = preset.map_or(DEFAULT_WOOD_DENSITY, |p| p.wood_density_kg_m3);
    let sigma = preset
        .map_or(DEFAULT_LEAF_AREAL_DENSITY, |p| p.leaf_areal_density_kg_m2)
        .max(1e-6);
    model
        .bones
        .iter()
        .map(|b| {
            let r = f64::from(b.radius_m);
            let wood = rho_w * std::f64::consts::PI * r * r * b.length();
            ((f64::from(b.mass_kg) - wood).max(0.0)) / sigma
        })
        .collect()
}

/// The snow-catching (upward-facing) area of each bone, m²: half its leaf area (leaves face every
/// way) plus the horizontal projection of its branch (`2 r L sin θ` from the vertical).
#[must_use]
pub fn bone_snow_areas(model: &PlantDynamics, leaf_areas: &[f64]) -> Vec<f64> {
    model
        .bones
        .iter()
        .zip(leaf_areas)
        .map(|(b, leaf)| {
            let dir = b.direction();
            let horizontal = (1.0 - dir[1] * dir[1]).max(0.0).sqrt();
            0.5 * leaf + 2.0 * f64::from(b.radius_m) * b.length() * horizontal
        })
        .collect()
}

/// The weather load of one species in one weather (spec 141 § 10.1-10.2), in the cooked modes'
/// coordinates (before the wet renormalization).
#[derive(Clone, Debug, PartialEq)]
pub struct WeatherLoad {
    /// Water added to each bone, kg.
    pub rain_kg: Vec<f64>,
    /// Snow on each bone at full load, kg.
    pub snow_kg: Vec<f64>,
    /// `ΔM_k` of the water and the full snow load.
    pub mode_mass: Vec<f64>,
    /// `ω'_k / ω_k = 1 / sqrt(1 + ΔM_k)`.
    pub frequency_scale: Vec<f64>,
    /// Midpoint displacement shapes `v_k(b)` (`k * bones + b`).
    pub midpoint_shapes: Vec<[f64; 3]>,
}

impl WeatherLoad {
    /// The load of `model` in `weather` for its first `modes` modes.
    #[must_use]
    pub fn new(model: &PlantDynamics, weather: PlantWeather, modes: usize) -> Self {
        let params = plant_weather_params(&model.preset);
        let nb = model.bones.len();
        let nk = modes.min(model.modes.len()).min(MAX_PLANT_MODES);
        let leaf = bone_leaf_areas(model);
        let snow_area = bone_snow_areas(model, &leaf);
        let wet = clean(weather.wetness, 1.0);
        let depth = clean(weather.snow_depth_m, 100.0).min(params.snow_hold_m);
        let rain_kg: Vec<f64> = leaf
            .iter()
            .map(|a| WATER_DENSITY_KG_M3 * params.film_m * a * wet)
            .collect();
        let snow_kg: Vec<f64> = snow_area.iter().map(|a| SNOW_DENSITY_KG_M3 * depth * a).collect();
        let mut midpoint_shapes = Vec::with_capacity(nk * nb);
        for k in 0..nk {
            for b in 0..nb {
                midpoint_shapes.push(mode_point_shape(model, k, b, midpoint(model, b)));
            }
        }
        let mode_mass: Vec<f64> = (0..nk)
            .map(|k| {
                (0..nb)
                    .map(|b| {
                        let v = midpoint_shapes[k * nb + b];
                        (rain_kg[b] + snow_kg[b]) * dot(v, v)
                    })
                    .sum()
            })
            .collect();
        let frequency_scale = mode_mass.iter().map(|m| 1.0 / (1.0 + m).sqrt()).collect();
        Self {
            rain_kg,
            snow_kg,
            mode_mass,
            frequency_scale,
            midpoint_shapes,
        }
    }

    /// Modes the load covers.
    #[must_use]
    pub fn modes(&self) -> usize {
        self.mode_mass.len()
    }

    /// `ω'_k / ω_k = 1 / sqrt(1 + ΔM_k)` computed only over bones not marked `hidden`
    /// (spec 141 § 10.1-10.3): rain and snow on detached bones do not lower the surviving
    /// plant's modal frequencies.
    #[must_use]
    pub fn frequency_scale_masked(&self, hidden: &[bool]) -> Vec<f64> {
        let nb = self.rain_kg.len();
        let nk = self.modes();
        (0..nk)
            .map(|k| {
                let m: f64 = (0..nb)
                    .filter(|&b| !hidden.get(b).copied().unwrap_or(false))
                    .map(|b| {
                        let v = self.midpoint_shapes[k * nb + b];
                        (self.rain_kg[b] + self.snow_kg[b]) * dot(v, v)
                    })
                    .sum();
                1.0 / (1.0 + m).sqrt()
            })
            .collect()
    }

    /// The perturbed angular frequencies `ω'_k`, rad/s.
    #[must_use]
    pub fn frequencies(&self, model: &PlantDynamics) -> Vec<f64> {
        self.frequency_scale
            .iter()
            .zip(&model.modes)
            .map(|(s, m)| f64::from(m.omega) * s)
            .collect()
    }

    /// The gravity load of the water and of the snow (each bone's snow scaled by
    /// `snow_fraction[b]`, 1 where it is missing) along object −Y as a [`StaticLoad`] in the
    /// cooked modes' coordinates: the generalized forces through the midpoint shapes and the
    /// per-sample sum the static residual reads.
    #[must_use]
    pub fn static_load(&self, model: &PlantDynamics, snow_fraction: &[f32]) -> StaticLoad {
        self.static_load_along(model, snow_fraction, [0.0, -1.0, 0.0])
    }

    /// [`Self::static_load`] with gravity along the unit object-space direction `down` (a plant
    /// tilted on a slope).
    #[must_use]
    pub fn static_load_along(
        &self,
        model: &PlantDynamics,
        snow_fraction: &[f32],
        down: [f64; 3],
    ) -> StaticLoad {
        self.static_load_masked(model, snow_fraction, &[], down)
    }

    /// [`Self::static_load_along`] excluding bones marked `hidden` (detached by a break,
    /// spec 141 § 10.1-10.3): rain and snow on detached bones do not load the surviving plant.
    #[must_use]
    pub fn static_load_masked(
        &self,
        model: &PlantDynamics,
        snow_fraction: &[f32],
        hidden: &[bool],
        down: [f64; 3],
    ) -> StaticLoad {
        let nb = model.bones.len();
        let mut out = StaticLoad::default();
        let weight: Vec<f64> = (0..nb)
            .map(|b| {
                if hidden.get(b).copied().unwrap_or(false) {
                    return 0.0;
                }
                let f = snow_fraction.get(b).map_or(1.0, |f| clean(*f, 1.0));
                GRAVITY_M_S2 * (self.rain_kg[b] + self.snow_kg[b] * f)
            })
            .collect();
        for (k, slot) in out.modal.iter_mut().enumerate().take(self.modes()) {
            let mut f = 0.0f64;
            for (b, w) in weight.iter().enumerate() {
                f += dot(self.midpoint_shapes[k * nb + b], down) * w;
            }
            *slot = f as f32;
        }
        let ns = model.sample_points.len().min(MAX_WIND_SAMPLES);
        for (b, w) in weight.iter().enumerate() {
            let s = usize::from(model.bones[b].sample);
            if s < ns {
                for (a, d) in down.iter().enumerate() {
                    out.sample[s][a] += (w * d) as f32;
                }
            }
        }
        out
    }
}

/// A constant external load on one plant (rain and snow weight), added every tick by
/// [`super::runtime::ModalBank::set_static_load`]: generalized forces per mode and the sample-point
/// forces of the static residual.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct StaticLoad {
    /// Generalized force per mode, in the table's modal coordinates.
    pub modal: [f32; MAX_PLANT_MODES],
    /// Force per wind sample point, newtons.
    pub sample: [[f32; 3]; MAX_WIND_SAMPLES],
}

impl StaticLoad {
    /// This load in a weathered table's coordinates (modes renormalized by `frequency_scale`).
    #[must_use]
    pub fn renormalized(mut self, frequency_scale: &[f64]) -> Self {
        for (f, s) in self.modal.iter_mut().zip(frequency_scale) {
            *f = (f64::from(*f) * s) as f32;
        }
        self
    }

    /// Whether the load is exactly zero.
    #[must_use]
    pub fn is_zero(&self) -> bool {
        self.modal.iter().all(|f| *f == 0.0) && self.sample.iter().all(|s| *s == [0.0; 3])
    }
}

/// `base` (a species table of `model`) with the weather's added mass: each mode's frequency
/// lowered by `load.frequency_scale` and its shapes renormalized by the same factor (the
/// transitions are recomputed for the table's tick).
#[must_use]
pub fn weathered_table(base: &SpeciesTable, load: &WeatherLoad) -> SpeciesTable {
    weathered_table_for_scales(base, &load.frequency_scale)
}

/// `base` with each mode's frequency and shapes renormalized by `frequency_scale` (used for
/// broken plants whose detached bones no longer contribute added weather mass).
#[must_use]
pub fn weathered_table_for_scales(base: &SpeciesTable, frequency_scale: &[f64]) -> SpeciesTable {
    let mut t = base.clone();
    for (k, &c) in frequency_scale.iter().enumerate().take(t.modes) {
        let cf = c as f32;
        t.omega[k] = (f64::from(base.omega[k]) * c) as f32;
        t.transitions[k] = zoh_transition(f64::from(t.omega[k]), f64::from(t.zeta[k]), f64::from(t.dt));
        for s in 0..t.samples {
            let w = &mut t.wind_projections[k * t.samples + s];
            *w = w.map(|v| v * cf);
        }
        t.participation[k] = t.participation[k].map(|v| v * cf);
        for b in 0..t.bones {
            let d = &mut t.displacement_shapes[k * t.bones + b];
            *d = d.map(|v| v * cf);
            let a = &mut t.angle_shapes[k * t.bones + b];
            *a = a.map(|v| v * cf);
        }
    }
    t
}

/// A plant's snow: the fraction of its full load each bone still carries.
#[derive(Clone, Debug, PartialEq)]
pub struct PlantSnow {
    /// Per bone, `0..1`.
    pub fraction: Vec<f32>,
    /// Sheds so far.
    pub sheds: u64,
}

/// One shed (spec 141 § 10.2): the VFX burst's place and size.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SnowShed {
    /// The bone whose subtree shed.
    pub bone: u16,
    /// The bone's rest midpoint, object space (the burst's origin).
    pub position: [f32; 3],
    /// Snow released, kg.
    pub mass_kg: f32,
}

/// Bone `b` and every bone below it (the cooked order puts parents first).
#[must_use]
pub fn subtree(model: &PlantDynamics, b: usize) -> Vec<usize> {
    let nb = model.bones.len();
    let mut inside = vec![false; nb];
    let mut out = Vec::new();
    if b >= nb {
        return out;
    }
    inside[b] = true;
    out.push(b);
    for i in b + 1..nb {
        let p = model.bones[i].parent;
        if p != NO_PARENT && inside.get(usize::from(p)).copied().unwrap_or(false) {
            inside[i] = true;
            out.push(i);
        }
    }
    out
}

/// The bending stress ratio `σ / MOR` of bone `b` for a displayed angle `angle` (radians):
/// `σ = k |α| / S`.
#[must_use]
pub fn stress_ratio(model: &PlantDynamics, b: usize, angle: f32) -> f32 {
    let Some(bone) = model.bones.get(b) else {
        return 0.0;
    };
    let mor = model.params.modulus_of_rupture_pa.max(1.0);
    let s = bone.section_modulus_m3.max(1e-12);
    bone.stiffness * angle.abs() / s / mor
}

impl PlantSnow {
    /// A plant under its full snow load.
    #[must_use]
    pub fn full(model: &PlantDynamics) -> Self {
        Self {
            fraction: vec![1.0; model.bones.len()],
            sheds: 0,
        }
    }

    /// Clears snow from bones marked `hidden` (detached by a break, spec 141 § 10.2-10.3).
    pub fn clear_hidden(&mut self, hidden: &[bool]) {
        for (f, &h) in self.fraction.iter_mut().zip(hidden) {
            if h {
                *f = 0.0;
            }
        }
    }

    /// Sheds the snow of every bone whose displayed bend or stress ratio is past the preset's
    /// threshold, for modal coordinates `q` and sample forces `forces` of table `sp`; the shed
    /// subtrees' loads go to zero. Bones are checked root first, so a shed parent takes its
    /// children with it. Returns the sheds of this call.
    pub fn shed(
        &mut self,
        model: &PlantDynamics,
        sp: &SpeciesTable,
        load: &WeatherLoad,
        q: &[f32],
        forces: &[[f32; 3]],
    ) -> Vec<SnowShed> {
        self.shed_masked(model, sp, load, q, forces, &[])
    }

    /// [`Self::shed`] skipping bones marked `hidden` (already detached by a break).
    pub fn shed_masked(
        &mut self,
        model: &PlantDynamics,
        sp: &SpeciesTable,
        load: &WeatherLoad,
        q: &[f32],
        forces: &[[f32; 3]],
        hidden: &[bool],
    ) -> Vec<SnowShed> {
        let params = plant_weather_params(&model.preset);
        let mut out = Vec::new();
        for b in 0..model.bones.len().min(sp.bones) {
            if hidden.get(b).copied().unwrap_or(false) {
                continue;
            }
            if self.fraction.get(b).copied().unwrap_or(0.0) <= 0.0 {
                continue;
            }
            let angle = displayed_angle(sp, b, q, forces);
            let past =
                angle >= params.shed_angle_rad || stress_ratio(model, b, angle) >= params.shed_stress_ratio;
            if !past {
                continue;
            }
            let mut mass = 0.0f64;
            for i in subtree(model, b) {
                if hidden.get(i).copied().unwrap_or(false) {
                    if let Some(f) = self.fraction.get_mut(i) {
                        *f = 0.0;
                    }
                    continue;
                }
                if let Some(f) = self.fraction.get_mut(i) {
                    mass += load.snow_kg.get(i).copied().unwrap_or(0.0) * f64::from(*f);
                    *f = 0.0;
                }
            }
            if mass > 0.0 {
                self.sheds += 1;
                out.push(SnowShed {
                    bone: b as u16,
                    position: midpoint(model, b).map(|v| v as f32),
                    mass_kg: mass as f32,
                });
            }
        }
        out
    }
}

/// The seeded flaw factor of a plant (spec 141 § 10.3), in [`FLAW_RANGE`]: a pure function of the
/// world seed and the plant's stable id, so every run and the server draw the same.
#[must_use]
pub fn flaw_factor(seed: u64, plant_id: u64) -> f32 {
    let mut x = seed ^ plant_id.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    // splitmix64 finalizer.
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^= x >> 31;
    let unit = (x >> 40) as f32 / (1u64 << 24) as f32;
    FLAW_RANGE[0] + (FLAW_RANGE[1] - FLAW_RANGE[0]) * unit
}

/// A storm break (spec 141 § 10.3): the bone that broke, the tick, and what the debris body is
/// made of.
#[derive(Clone, Debug, PartialEq)]
pub struct BreakDebris {
    /// The broken joint's bone (its subtree is hidden and falls).
    pub bone: u16,
    /// The simulation tick it broke on.
    pub tick: u64,
    /// The stress ratio over the flaw-scaled rupture modulus that broke it (≥ 1).
    pub overload: f32,
    /// The subtree's bones.
    pub bones: Vec<u16>,
    /// The subtree's cooked mass, kg.
    pub mass_kg: f32,
    /// The subtree's center of mass, object space (rest pose).
    pub centroid: [f32; 3],
    /// A convex proxy: the subtree's capsule end points pushed out by their radii, object space.
    pub hull: Vec<[f32; 3]>,
}

/// The break model of one plant: its flaw factor and the joints already broken.
#[derive(Clone, Debug, PartialEq)]
pub struct PlantBreaks {
    /// The plant's flaw factor ([`flaw_factor`]).
    pub flaw: f32,
    /// Bones hidden by a break (the broken subtrees), per bone.
    pub hidden: Vec<bool>,
    /// The breaks so far, in order.
    pub breaks: Vec<BreakDebris>,
}

impl PlantBreaks {
    /// A whole plant with flaw factor `flaw`.
    #[must_use]
    pub fn new(model: &PlantDynamics, flaw: f32) -> Self {
        Self {
            flaw,
            hidden: vec![false; model.bones.len()],
            breaks: Vec::new(),
        }
    }

    /// Checks every joint on tick `tick` for modal coordinates `q` and sample forces `forces`
    /// of table `sp`; breaks the most overloaded joint past `MOR × flaw` (at most one per tick,
    /// none for a non-breakable preset) and returns it.
    pub fn check(
        &mut self,
        model: &PlantDynamics,
        sp: &SpeciesTable,
        q: &[f32],
        forces: &[[f32; 3]],
        tick: u64,
    ) -> Option<BreakDebris> {
        if !model.params.breakable {
            return None;
        }
        let limit = self.flaw.clamp(FLAW_RANGE[0], FLAW_RANGE[1]);
        let mut worst: Option<(usize, f32)> = None;
        let bone_count = model.bones.len().min(sp.bones);
        for (b, hidden) in self.hidden.iter().enumerate().take(bone_count) {
            if *hidden {
                continue;
            }
            let ratio = stress_ratio(model, b, displayed_angle(sp, b, q, forces)) / limit;
            if ratio >= 1.0 && worst.is_none_or(|(_, r)| ratio > r) {
                worst = Some((b, ratio));
            }
        }
        let (b, overload) = worst?;
        Some(self.break_subtree(model, b, tick, overload))
    }

    /// Checks every joint on tick `tick` using explicit per-bone bending angle magnitudes
    /// (radians) and an optional per-instance `strength_scale` multiplier (external force
    /// blowdown path, ADR-15928); breaks the most overloaded joint past `MOR * flaw *
    /// strength_scale` (at most one per tick) and returns it.
    pub fn check_with_angles(
        &mut self,
        model: &PlantDynamics,
        angles: &[f32],
        strength_scale: f32,
        tick: u64,
    ) -> Option<BreakDebris> {
        if !model.params.breakable {
            return None;
        }
        let scale = if strength_scale.is_finite() && strength_scale > 0.0 {
            strength_scale
        } else {
            1.0
        };
        let limit = self.flaw.clamp(FLAW_RANGE[0], FLAW_RANGE[1]) * scale;
        let mut worst: Option<(usize, f32)> = None;
        for (b, &angle) in angles.iter().enumerate().take(model.bones.len()) {
            if self.hidden[b] {
                continue;
            }
            let ratio = stress_ratio(model, b, angle) / limit;
            if ratio >= 1.0 && worst.is_none_or(|(_, r)| ratio > r) {
                worst = Some((b, ratio));
            }
        }
        let (b, overload) = worst?;
        Some(self.break_subtree(model, b, tick, overload))
    }

    /// Hides bone `b`'s remaining (still-attached) subtree and records the break.
    fn break_subtree(&mut self, model: &PlantDynamics, b: usize, tick: u64, overload: f32) -> BreakDebris {
        let bones: Vec<usize> = subtree(model, b)
            .into_iter()
            .filter(|&i| !self.hidden.get(i).copied().unwrap_or(false))
            .collect();
        let mut mass = 0.0f64;
        let mut moment = [0.0f64; 3];
        let mut hull = Vec::with_capacity(bones.len() * 12);
        for &i in &bones {
            if let Some(h) = self.hidden.get_mut(i) {
                *h = true;
            }
            let bone = &model.bones[i];
            let m = f64::from(bone.mass_kg);
            let mid = midpoint(model, i);
            mass += m;
            moment = [
                moment[0] + mid[0] * m,
                moment[1] + mid[1] * m,
                moment[2] + mid[2] * m,
            ];
            let r = bone.capsule_radius_m.max(bone.radius_m).max(0.01);
            let offsets = [
                [r, 0.0, 0.0],
                [-r, 0.0, 0.0],
                [0.0, r, 0.0],
                [0.0, -r, 0.0],
                [0.0, 0.0, r],
                [0.0, 0.0, -r],
            ];
            for end in [bone.pivot, bone.tip] {
                for off in offsets {
                    hull.push([end[0] + off[0], end[1] + off[1], end[2] + off[2]]);
                }
            }
        }
        let centroid = if mass > 0.0 {
            moment.map(|v| (v / mass) as f32)
        } else {
            midpoint(model, b).map(|v| v as f32)
        };
        let debris = BreakDebris {
            bone: b as u16,
            tick,
            overload,
            bones: bones.iter().map(|i| *i as u16).collect(),
            mass_kg: mass as f32,
            centroid,
            hull,
        };
        self.breaks.push(debris.clone());
        debris
    }

    /// The share of each wind sample's drag area still attached (hidden bones catch no wind),
    /// `1` where nothing broke.
    #[must_use]
    pub fn remaining_drag(&self, model: &PlantDynamics) -> [f32; MAX_WIND_SAMPLES] {
        let mut total = [0.0f64; MAX_WIND_SAMPLES];
        let mut kept = [0.0f64; MAX_WIND_SAMPLES];
        for (b, bone) in model.bones.iter().enumerate() {
            let s = usize::from(bone.sample);
            if s >= MAX_WIND_SAMPLES {
                continue;
            }
            let a = f64::from(bone.drag_area_m2.max(0.0));
            total[s] += a;
            if !self.hidden.get(b).copied().unwrap_or(false) {
                kept[s] += a;
            }
        }
        let mut out = [1.0f32; MAX_WIND_SAMPLES];
        for (o, (k, t)) in out.iter_mut().zip(kept.iter().zip(&total)) {
            if *t > 0.0 {
                *o = (k / t) as f32;
            }
        }
        out
    }

    /// `table` (the plant's species table) with the broken subtrees' drag removed.
    #[must_use]
    pub fn broken_table(&self, model: &PlantDynamics, table: &SpeciesTable) -> SpeciesTable {
        let mut t = table.clone();
        for (b, d) in t.bone_drag.iter_mut().enumerate() {
            if self.hidden.get(b).copied().unwrap_or(false) {
                *d = 0.0;
            }
        }
        let keep = self.remaining_drag(model);
        for (d, k) in t.sample_drag.iter_mut().zip(keep) {
            *d *= k;
        }
        t
    }

    /// Breaks bone `bone` now (the agent's `foliage.break`), whatever its stress; `None` when the
    /// bone does not exist or is already hidden.
    pub fn force_break(&mut self, model: &PlantDynamics, bone: usize, tick: u64) -> Option<BreakDebris> {
        if bone >= model.bones.len() || self.hidden[bone] {
            return None;
        }
        Some(self.break_subtree(model, bone, tick, 0.0))
    }
}
