// SPDX-License-Identifier: MPL-2.0
//! The direct BRDF's energy model (ADR-2632, `book/agents/brdf-energy.md`).
//!
//! [`BrdfEnergy::Legacy`] is the BRDF every frame shipped with: Lambert weighted by
//! `1 − F(l·h)` and, with a material's `multi_scatter`, the GGX lobe scaled by Turquin's
//! compensation and the diffuse by `1 − E_s(μo)` (the single-scatter albedo). A white dielectric
//! seen at a grazing angle reflects more than it receives there: 1.68 of the incident energy
//! without `multi_scatter` (the look-measure finding, gap row "BRDF energy excess"). With
//! `multi_scatter` it reached 1.12 while the DFG table's scale and bias used the Schlick-G term;
//! with the height-correlated table (ADR-16237) `E_s` matches the lobe and it stays within 1.004.
//!
//! [`BrdfEnergy::Compensated`] is the Kulla & Conty 2017 form ("Revisiting Physically Based
//! Shading at Imageworks", SIGGRAPH course notes, § "Energy compensation" and "Energy
//! conservation of the diffuse"):
//!
//! - the multiple-scattering lobe is an additive, reciprocal term
//!   `f_ms = F_add (1 − E(μo)) (1 − E(μi)) / (π (1 − E_avg))` with
//!   `F_add = F_avg² E_avg / (1 − F_avg (1 − E_avg))`, where `E` is the F = 1 single-scatter
//!   albedo (the DFG table's B channel) and `E_avg` its cosine-weighted average (A);
//! - the diffuse is the share of the light the whole specular layer leaves, on both sides:
//!   `ρ/π · (1 − E_spec(μo)) (1 − E_spec(μi)) / (1 − E_spec,avg)`, with
//!   `E_spec(μ) = E_F(μ) + F_add (1 − E(μ))` and `E_spec,avg = F0 (E_avg − b̄) + b̄ + F_add (1 − E_avg)`,
//!   `b̄` the table's own average of the Fresnel-bias part ([`fresnel_bias_average`]).
//!
//! Both terms are symmetric in the two directions (Helmholtz reciprocity), and a white material
//! reflects at most the energy it receives at every angle: the diffuse integrates to
//! `ρ (1 − E_spec(μo))` and the specular to `E_spec(μo)`. `E_F(μ)`, the Fresnel-weighted
//! single-scatter albedo, is the split-sum Fresnel share `(F0·scale + bias) / (scale + bias)` of
//! the height-correlated lobe's albedo `E`. The image-based terms get the same accounting: the
//! diffuse environment is weighted by `1 − (F0·scale + bias) − ms`, the share the split-sum
//! specular and its multiple scattering leave.
//!
//! The setting is a forward shader axis ([`BRDF_ENERGY_COMPENSATED_DEF`]) and a path-tracer
//! flag. Off (the default) the shaders compose exactly what they composed before.

use std::cell::Cell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU8, Ordering};

use naga_oil::compose::ShaderDefValue;

/// The forward shader define of [`BrdfEnergy::Compensated`] (`lab_forward.wgsl`,
/// `forward_mobile.wgsl` and the visibility-buffer resolve built from the former).
pub const BRDF_ENERGY_COMPENSATED_DEF: &str = "BRDF_ENERGY_COMPENSATED";

/// The environment variable that sets the process-wide mode ([`process_brdf_energy`]) before
/// the first forward module composes: `compensated` or `legacy`.
pub const BRDF_ENERGY_ENV: &str = "REGIA_BRDF_ENERGY";

/// The energy model of the direct BRDF and the image-based terms (ADR-2632).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum BrdfEnergy {
    /// The shipped BRDF: Lambert under `1 − F(l·h)`, Turquin's specular compensation. Frames
    /// and goldens are unchanged.
    #[default]
    Legacy,
    /// Kulla & Conty's reciprocal multiple scattering and diffuse coupling: a white furnace
    /// returns at most its input at every angle and roughness.
    Compensated,
}

impl BrdfEnergy {
    /// Every mode, in declaration order.
    pub const ALL: [Self; 2] = [Self::Legacy, Self::Compensated];

    /// The protocol name: `legacy` or `compensated`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Legacy => "legacy",
            Self::Compensated => "compensated",
        }
    }

    /// The mode named `name` ([`Self::name`], case-insensitive, trimmed), if any.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        let name = name.trim();
        Self::ALL
            .into_iter()
            .find(|mode| mode.name().eq_ignore_ascii_case(name))
    }

    /// The path tracer's code for the mode (`globals.dfg.z` in `pt.wgsl`): 0 legacy, 1 compensated.
    #[must_use]
    pub fn shader_code(self) -> u32 {
        match self {
            Self::Legacy => 0,
            Self::Compensated => 1,
        }
    }

    /// Adds [`BRDF_ENERGY_COMPENSATED_DEF`] to a forward module's `defs` for
    /// [`Self::Compensated`]; [`Self::Legacy`] adds nothing, so the module is the one it always was.
    pub fn add_forward_def(self, defs: &mut HashMap<String, ShaderDefValue>) {
        if self == Self::Compensated {
            defs.insert(
                BRDF_ENERGY_COMPENSATED_DEF.to_string(),
                ShaderDefValue::Bool(true),
            );
        }
    }
}

const UNSET: u8 = u8::MAX;
static PROCESS: AtomicU8 = AtomicU8::new(UNSET);

fn code(mode: BrdfEnergy) -> u8 {
    match mode {
        BrdfEnergy::Legacy => 0,
        BrdfEnergy::Compensated => 1,
    }
}

/// The process-wide mode every forward module composes with: what [`set_process_brdf_energy`]
/// last set, else [`BRDF_ENERGY_ENV`] (read once), else [`BrdfEnergy::Legacy`]. Pipelines built
/// before a change keep the mode they were built with.
#[must_use]
pub fn process_brdf_energy() -> BrdfEnergy {
    let mut value = PROCESS.load(Ordering::Relaxed);
    if value == UNSET {
        let from_env = regia_core::brand::env_var(BRDF_ENERGY_ENV)
            .ok()
            .and_then(|v| BrdfEnergy::from_name(&v))
            .unwrap_or_default();
        // A concurrent `set_process_brdf_energy` wins over the environment.
        value = match PROCESS.compare_exchange(UNSET, code(from_env), Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => code(from_env),
            Err(current) => current,
        };
    }
    if value == 1 {
        BrdfEnergy::Compensated
    } else {
        BrdfEnergy::Legacy
    }
}

/// Sets the process-wide mode (see [`process_brdf_energy`]). Forward modules composed from now
/// on take it; a renderer's existing pipelines do not change until they are rebuilt.
pub fn set_process_brdf_energy(mode: BrdfEnergy) {
    PROCESS.store(code(mode), Ordering::Relaxed);
}

thread_local! {
    /// The model a keyed compile is composing, or [`UNSET`] when the frame latch applies.
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static COMPOSE: Cell<u8> = const { Cell::new(UNSET) };
}

/// Runs `body` so every forward module it composes takes `mode`, including a compile that runs
/// after the frame that recorded `mode` has ended. Nested calls restore the outer model.
pub(crate) fn compose_with_model<R>(mode: BrdfEnergy, body: impl FnOnce() -> R) -> R {
    let previous = COMPOSE.with(|cell| cell.replace(code(mode)));
    let _restore = ComposeRestore(previous);
    body()
}

struct ComposeRestore(u8);

impl Drop for ComposeRestore {
    fn drop(&mut self) {
        COMPOSE.with(|cell| cell.set(self.0));
    }
}

fn composing_model() -> BrdfEnergy {
    match COMPOSE.with(|cell| cell.get()) {
        0 => BrdfEnergy::Legacy,
        1 => BrdfEnergy::Compensated,
        _ => frame_brdf_energy(),
    }
}

/// Adds the frame's model (or a [`compose_with_model`] override) to a forward module's `defs`.
/// A caller-supplied define is removed first, so a Legacy key cannot keep a Compensated module.
pub(crate) fn add_process_def(defs: &mut HashMap<String, ShaderDefValue>) {
    defs.remove(BRDF_ENERGY_COMPENSATED_DEF);
    composing_model().add_forward_def(defs);
}

/// Startup: a render profile that opted in to a non-default model sets the process-wide mode before
/// the first frame composes a forward module. A `Legacy` profile, the default, leaves the mode alone,
/// so it never undoes [`BRDF_ENERGY_ENV`] or a host's [`set_process_brdf_energy`].
pub(crate) fn apply_profile_model(settings: Option<regia_app::prelude::Res<crate::RenderSettings>>) {
    let Some(settings) = settings else {
        return;
    };
    if settings.profile.brdf_energy != BrdfEnergy::Legacy {
        set_process_brdf_energy(settings.profile.brdf_energy);
    }
}

/// Guard for one open frame's BRDF model (ADR-15816). Dropping the guard that opened the frame
/// ends it. A guard from a refused second begin does not.
#[derive(Debug)]
pub struct BrdfFrameGuard {
    open: bool,
}

impl BrdfFrameGuard {
    /// Whether this guard opened the frame. A refused nested begin is not open.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.open
    }
}

impl Drop for BrdfFrameGuard {
    fn drop(&mut self) {
        if self.open {
            end_brdf_frame();
        }
    }
}

thread_local! {
    /// The model latched by the open frame on this thread, or [`UNSET`] when no frame is open.
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static FRAME: Cell<u8> = const { Cell::new(UNSET) };
}

/// Opens a frame scope on the current thread. The model every pipeline key and forward module in
/// the scope must use is the process model at this call. A second begin while a frame is open on
/// this thread is refused: the returned guard is not open and does not end the outer frame.
#[must_use]
pub fn begin_brdf_frame() -> BrdfFrameGuard {
    let mode = process_brdf_energy();
    let open = FRAME.with(|cell| {
        if cell.get() == UNSET {
            cell.set(code(mode));
            true
        } else {
            false
        }
    });
    BrdfFrameGuard { open }
}

/// The model an open frame composes and stamps. With no frame open, the process model.
#[must_use]
pub fn frame_brdf_energy() -> BrdfEnergy {
    match FRAME.with(Cell::get) {
        UNSET => process_brdf_energy(),
        1 => BrdfEnergy::Compensated,
        _ => BrdfEnergy::Legacy,
    }
}

/// Ends the open frame. A mid-frame [`set_process_brdf_energy`] stays in the process model for
/// the next begin. Idempotent: a rollback that already ended the frame leaves it ended.
pub fn end_brdf_frame() {
    FRAME.with(|cell| cell.set(UNSET));
}

/// Restores the process model to the value latched by the open frame and ends that frame.
/// Does nothing when no frame is open.
pub fn rollback_brdf_frame() {
    let latched = FRAME.with(Cell::get);
    if latched != UNSET {
        PROCESS.store(latched, Ordering::Relaxed);
        FRAME.with(|cell| cell.set(UNSET));
    }
}

/// The model a fresh pipeline key records for this frame: opaque, a later variant (thin film,
/// subsurface, decals, the visibility resolve) and a prewarm key built in the same open scope.
#[must_use]
pub(crate) fn stamp_brdf() -> BrdfEnergy {
    frame_brdf_energy()
}

/// Opaque, transparent and prewarm stamps of the current frame. They are one model.
#[must_use]
#[cfg(test)]
pub(crate) fn stamped_frame_models() -> [BrdfEnergy; 3] {
    [stamp_brdf(), stamp_brdf(), stamp_brdf()]
}

/// Discriminant a forward module cache stores beside its other axes. Distinct models must not
/// share an entry.
#[must_use]
pub(crate) fn module_cache_tag(mode: BrdfEnergy) -> u8 {
    code(mode)
}

/// Whether `build_pipeline_set` may reuse the forward module composed at pipe-build time.
/// The full-extras encoded set may reuse it only when `key` and `composed` are the same model.
#[must_use]
pub(crate) fn reuse_composed_forward_module(
    key: BrdfEnergy,
    composed: BrdfEnergy,
    encode: bool,
    sun_rt: bool,
    studio_off: bool,
    full_extras: bool,
) -> bool {
    encode && !sun_rt && !studio_off && full_extras && key == composed
}

/// Directional terms of one thin-film compensated diffuse coupling (ADR-15816).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FilmDiffuseCoupling {
    /// Diffuse lobe per unit diffuse colour, one entry per channel.
    pub diffuse: [f32; 3],
    /// Specular-layer directional albedo toward the view, per channel, in 0..=1.
    pub spec_o: [f32; 3],
    /// Specular-layer directional albedo toward the light, per channel, in 0..=1.
    pub spec_i: [f32; 3],
    /// Cosine-weighted average of that albedo, per channel. The same after swapping directions.
    pub spec_avg: [f32; 3],
}

/// One direction's specular albedo: the base single-scatter share mixed with the pure-film share
/// by `cover`, then the multiple-scattering addition. `film_f` is the Airy Fresnel at cover 1.
fn film_directional_albedo(
    base_f0: f32,
    film_f: f32,
    sample: DfgSample,
    energy: f32,
    f_add: f32,
    cover: f32,
) -> f32 {
    let base_share = single_scatter_albedo(base_f0, sample);
    let film_share = (film_f * energy).clamp(0.0, 1.0);
    let mixed = base_share + (film_share - base_share) * cover;
    (mixed + f_add * (1.0 - energy)).min(1.0)
}

/// Compensated diffuse coupling of a thin-film material (ADR-15816). `mu_o` and `mu_i` are the
/// view and light cosines. `sample_o` and `sample_i` are the DFG samples at those cosines.
/// `cover` 0 matches [`compensated_terms`] for `base_f0`. Swapping the two directions swaps
/// nothing in the result.
///
/// Strict order, per channel: clamp both cosines; Airy Fresnel at cover 1; clamp `E` and `E_avg`;
/// mix the base single-scatter share with `clamp(F · E, 0, 1)` by `clamp(cover, 0, 1)`; `F_add`
/// from `base_f0` when `multi_scatter` is set; directional albedo
/// `min(E_F + F_add · (1 − E), 1)`; average albedo from `base_f0` only; diffuse
/// `(1 − spec_o) · (1 − spec_i) / (π · max(1 − spec_avg, 1e-4))`.
#[allow(clippy::too_many_arguments)] // ADR-15816: one argument per shader input, matching with_film_compensation.
#[must_use]
pub fn film_compensated_diffuse(
    base_f0: [f32; 3],
    perceptual: f32,
    mu_o: f32,
    mu_i: f32,
    sample_o: DfgSample,
    sample_i: DfgSample,
    cover: f32,
    ior: f32,
    thickness: f32,
    multi_scatter: bool,
) -> FilmDiffuseCoupling {
    let mu_o = mu_o.clamp(0.0, 1.0);
    let mu_i = mu_i.clamp(0.0, 1.0);
    let cover = cover.clamp(0.0, 1.0);
    // Cover 1 is the pure film. Mixing that share by `cover` afterwards leaves cover 0 equal to
    // the base single-scatter albedo; passing `cover` into `fresnel` as well would apply it twice.
    let film_o = crate::thin_film::fresnel(mu_o, base_f0, 1.0, ior, thickness);
    let film_i = crate::thin_film::fresnel(mu_i, base_f0, 1.0, ior, thickness);
    let e_avg = sample_o[3].clamp(0.0, 1.0);
    let e_o = sample_o[2].clamp(0.0, 1.0);
    let e_i = sample_i[2].clamp(0.0, 1.0);
    let bias = fresnel_bias_average(perceptual);
    let rows: [_; 3] = std::array::from_fn(|k| {
        let f_add = if multi_scatter {
            multi_scatter_fresnel(base_f0[k], e_avg)
        } else {
            0.0
        };
        let spec_o = film_directional_albedo(base_f0[k], film_o[k], sample_o, e_o, f_add, cover);
        let spec_i = film_directional_albedo(base_f0[k], film_i[k], sample_i, e_i, f_add, cover);
        let spec_avg = (base_f0[k] * (e_avg - bias).max(0.0) + bias + f_add * (1.0 - e_avg)).min(1.0);
        let diffuse =
            (1.0 - spec_o) * (1.0 - spec_i) * std::f32::consts::FRAC_1_PI / (1.0 - spec_avg).max(1e-4);
        (diffuse, spec_o, spec_i, spec_avg)
    });
    FilmDiffuseCoupling {
        diffuse: std::array::from_fn(|k| rows[k].0),
        spec_o: std::array::from_fn(|k| rows[k].1),
        spec_i: std::array::from_fn(|k| rows[k].2),
        spec_avg: std::array::from_fn(|k| rows[k].3),
    }
}

/// Analytic split-sum scale and bias of the lite shader (`forward_mobile.wgsl::env_brdf_approx`).
/// Lazarov 2013, with Karis 2014's fit.
#[must_use]
pub fn lite_env_brdf_approx(perceptual: f32, mu: f32) -> [f32; 2] {
    let r0 = -perceptual + 1.0;
    let r1 = perceptual * -0.0275 + 0.0425;
    let r2 = perceptual * -0.572 + 1.04;
    let r3 = perceptual * 0.022 - 0.04;
    let a004 = (r0 * r0).min((-9.28 * mu).exp2()) * r0 + r1;
    [-1.04 * a004 + r2, 1.04 * a004 + r3]
}

/// Share of diffuse a lite compensated direct light keeps: `1 − (F0·scale + bias)` at `mu`.
#[must_use]
pub fn lite_directional_leave(f0: f32, perceptual: f32, mu: f32) -> f32 {
    let ab = lite_env_brdf_approx(perceptual, mu.clamp(0.0, 1.0));
    1.0 - (f0 * ab[0] + ab[1]).clamp(0.0, 1.0)
}

/// Lite compensated diffuse weight of one direct light (ADR-15816). Equals
/// [`lite_directional_leave`] at `mu_o` when `mu_o == mu_i`, so a head-on fragment keeps the
/// single partition. Reciprocal in the two cosines, and never larger than either leave.
/// A normal-incidence reflectance of 1 keeps no diffuse: the analytic split-sum fit does not
/// reach 1, so the metal case is applied after the minimum.
#[must_use]
pub fn lite_compensated_diffuse_weight(f0: f32, perceptual: f32, mu_o: f32, mu_i: f32) -> f32 {
    if f0 >= 1.0 {
        return 0.0;
    }
    lite_directional_leave(f0, perceptual, mu_o).min(lite_directional_leave(f0, perceptual, mu_i))
}

/// A DFG table sample as the shaders read it: split-sum scale and bias, the F = 1 single-scatter
/// albedo `E(μ)` and its cosine-weighted average `E_avg` (`crate::build_brdf_lut`).
pub type DfgSample = [f32; 4];

/// The Fresnel-weighted single-scatter albedo `E_F(μ)` of one channel with normal-incidence
/// reflectance `f0`: the split sum's Fresnel share of the height-correlated lobe's albedo.
#[must_use]
pub fn single_scatter_albedo(f0: f32, s: DfgSample) -> f32 {
    let split = s[0] + s[1];
    if split <= 1e-4 {
        return 0.0;
    }
    ((f0 * s[0] + s[1]) / split * s[2]).clamp(0.0, 1.0)
}

/// The headroom added to the multiple-scattering lobe's normalization `1 − E_avg`, 1/255. The
/// table's `E_avg` is a 32-point midpoint average of `E`, while the lobe integrates the bilinear
/// table, whose clamped edge columns average up to about 2·10⁻⁴ lower; the headroom covers that
/// gap and the binary16 rounding. A larger denominator only takes energy away, so the lobe never
/// reflects more than it should.
pub const MS_NORMALIZATION_MARGIN: f32 = 1.0 / 255.0;

/// Highest roughness of the fit [`fresnel_bias_average`]: the last table row's centre (the table
/// is constant above it).
const FIT_MAX_ROUGHNESS: f32 = 0.984_375;

/// [`fresnel_bias_average`]'s polynomial in perceptual roughness, highest power first.
const BIAS_AVERAGE_FIT: [f32; 7] = [
    0.76836705,
    -2.27123,
    2.3012536,
    -0.74550605,
    -0.112312816,
    0.015362726,
    0.04742673,
];

/// The cosine-weighted average over n·v of the Fresnel-bias part of [`single_scatter_albedo`],
/// `b̄ = 2 ∫ bias / (scale + bias) · E(μ) μ dμ`, at perceptual roughness `perceptual`: a degree-6
/// fit of the table's own average (`build_brdf_lut`), within 0.0005 everywhere
/// (`regia_pt` test `the_bias_average_fit_tracks_the_table`). With it the specular layer's
/// average albedo is `F0 (E_avg − b̄) + b̄`, the diffuse coupling's exact normalization (the
/// smooth limit is Schlick's `F_avg`: `b̄ → 1/21`). Mirrors `pbr_brdf.wgsl::fresnel_bias_average`.
#[must_use]
pub fn fresnel_bias_average(perceptual: f32) -> f32 {
    let r = perceptual.clamp(0.0, FIT_MAX_ROUGHNESS);
    BIAS_AVERAGE_FIT.iter().fold(0.0, |acc, c| acc * r + c)
}

/// Kulla & Conty's Fresnel term of the multiple-scattering lobe,
/// `F_add = F_avg² E_avg / (1 − F_avg (1 − E_avg))`, with Schlick's `F_avg = f0 + (1 − f0)/21`.
#[must_use]
pub fn multi_scatter_fresnel(f0: f32, e_avg: f32) -> f32 {
    let favg = f0 + (1.0 - f0) / 21.0;
    let e_avg = e_avg.clamp(0.0, 1.0);
    favg * favg * e_avg / (1.0 - favg * (1.0 - e_avg)).max(1e-4)
}

/// The compensated BRDF's two energy terms for one channel, cosine excluded: the multiple-
/// scattering lobe `f_ms` and the diffuse lobe per unit diffuse colour (multiply by `ρ`). `so`
/// and `si` are the DFG samples at the view's and the light's cosines at perceptual roughness
/// `perceptual`; `multi_scatter` turns the specular's multiple scattering on (a material's flag).
/// Mirrors `pbr_brdf.wgsl::with_compensation`.
#[must_use]
pub fn compensated_terms(
    f0: f32,
    perceptual: f32,
    so: DfgSample,
    si: DfgSample,
    multi_scatter: bool,
) -> (f32, f32) {
    let e_avg = so[3].clamp(0.0, 1.0);
    let f_add = if multi_scatter {
        multi_scatter_fresnel(f0, e_avg)
    } else {
        0.0
    };
    let e_o = so[2].clamp(0.0, 1.0);
    let e_i = si[2].clamp(0.0, 1.0);
    let inv_pi = std::f32::consts::FRAC_1_PI;
    let ms = f_add * (1.0 - e_o) * (1.0 - e_i) * inv_pi / (1.0 - e_avg + MS_NORMALIZATION_MARGIN);
    let spec_o = (single_scatter_albedo(f0, so) + f_add * (1.0 - e_o)).min(1.0);
    let spec_i = (single_scatter_albedo(f0, si) + f_add * (1.0 - e_i)).min(1.0);
    let bias = fresnel_bias_average(perceptual);
    let spec_avg = (f0 * (e_avg - bias).max(0.0) + bias + f_add * (1.0 - e_avg)).min(1.0);
    let diffuse = (1.0 - spec_o) * (1.0 - spec_i) * inv_pi / (1.0 - spec_avg).max(1e-4);
    (ms, diffuse)
}

/// The share of the diffuse environment light the specular layer leaves under
/// [`BrdfEnergy::Compensated`] for one channel: `1 − E_ibl − ms`, where `E_ibl = f0·scale + bias`
/// is the split-sum specular and `ms` its multiple scattering (`multi_scatter_ems` in
/// `pbr_lighting.wgsl`, when `multi_scatter`). Mirrors `pbr_brdf.wgsl::compensated_env_diffuse`.
#[must_use]
pub fn compensated_env_diffuse(f0: f32, s: DfgSample, multi_scatter: bool) -> f32 {
    let ess = (s[0] + s[1]).clamp(0.0, 1.0);
    let fss = f0 * s[0] + s[1];
    let ms = if multi_scatter {
        let favg = f0 + (1.0 - f0) / 21.0;
        let ems = 1.0 - ess;
        fss * favg * ems / (1.0 - favg * ems).max(1e-4)
    } else {
        0.0
    };
    (1.0 - fss - ms).clamp(0.0, 1.0)
}

/// [`compensated_env_diffuse`] where only part of the environment's specular is added beside the
/// diffuse: `spec_cover` is the share of the diffuse environment light whose split-sum specular the
/// shader adds, `ms_cover` the share whose multiple scattering it adds (both clamped to 0..=1). The
/// diffuse gives up only what a specular term returns, so a flat ambient with no reflection (cover
/// 0) keeps the full diffuse. Mirrors `pbr_brdf.wgsl::compensated_env_diffuse_covered`.
#[must_use]
pub fn compensated_env_diffuse_covered(f0: f32, s: DfgSample, spec_cover: f32, ms_cover: f32) -> f32 {
    let ess = (s[0] + s[1]).clamp(0.0, 1.0);
    let fss = f0 * s[0] + s[1];
    let favg = f0 + (1.0 - f0) / 21.0;
    let ems = 1.0 - ess;
    let ms = fss * favg * ems / (1.0 - favg * ems).max(1e-4);
    let sc = spec_cover.clamp(0.0, 1.0);
    let mc = ms_cover.clamp(0.0, 1.0);
    (1.0 - fss * sc - ms * mc).clamp(0.0, 1.0)
}

#[cfg(test)]
pub(crate) fn lock_process_for_test() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|poison| poison.into_inner())
}

#[cfg(test)]
pub(crate) struct ProcessRestore(pub(crate) BrdfEnergy);

#[cfg(test)]
impl Drop for ProcessRestore {
    fn drop(&mut self) {
        end_brdf_frame();
        set_process_brdf_energy(self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_round_trip_and_the_default_is_legacy() {
        for mode in BrdfEnergy::ALL {
            assert_eq!(BrdfEnergy::from_name(mode.name()), Some(mode));
        }
        assert_eq!(
            BrdfEnergy::from_name(" Compensated\n"),
            Some(BrdfEnergy::Compensated)
        );
        assert_eq!(BrdfEnergy::from_name("kulla"), None);
        assert_eq!(BrdfEnergy::default(), BrdfEnergy::Legacy);
        assert_eq!(BrdfEnergy::Legacy.shader_code(), 0);
        assert_eq!(BrdfEnergy::Compensated.shader_code(), 1);
    }

    #[test]
    fn legacy_adds_no_define_and_compensated_adds_the_declared_axis() {
        let mut defs = HashMap::new();
        BrdfEnergy::Legacy.add_forward_def(&mut defs);
        assert!(defs.is_empty(), "a legacy module composes what it always did");
        BrdfEnergy::Compensated.add_forward_def(&mut defs);
        let names: Vec<&String> = defs.keys().collect();
        assert_eq!(names, [BRDF_ENERGY_COMPENSATED_DEF]);
        assert!(
            crate::forward_permutations::FORWARD_AXES
                .iter()
                .any(|axis| axis.name == BRDF_ENERGY_COMPENSATED_DEF)
        );
    }

    /// The image-based diffuse weight closes the split-sum furnace exactly: a white dielectric
    /// under a uniform environment returns `weight + E_ibl + ms = 1`, never more.
    #[test]
    fn the_environment_weight_closes_the_split_sum_furnace() {
        let lut = crate::build_brdf_lut();
        let n = lut.size;
        for y in 0..n {
            for x in 0..n {
                let s: DfgSample = lut.texel(x, y);
                for ms in [false, true] {
                    for f0 in [0.02f32, 0.04, 0.08] {
                        let w = compensated_env_diffuse(f0, s, ms);
                        let ess = (s[0] + s[1]).clamp(0.0, 1.0);
                        let fss = f0 * s[0] + s[1];
                        let favg = f0 + (1.0 - f0) / 21.0;
                        let extra = if ms {
                            fss * favg * (1.0 - ess) / (1.0 - favg * (1.0 - ess))
                        } else {
                            0.0
                        };
                        let total = w + fss + extra;
                        assert!(total <= 1.0 + 1e-5, "x {x} y {y} ms {ms} f0 {f0}: {total}");
                        assert!((0.0..=1.0).contains(&w));
                    }
                }
            }
        }
    }

    /// The covered weight gives up only what a specular term returns: no reflection added (cover
    /// 0) keeps the whole diffuse, full cover is the split-sum weight, and every partial cover
    /// still closes the furnace (`weight + cover·E_ibl + cover·ms <= 1`) without going under the
    /// full-cover weight.
    #[test]
    fn the_covered_weight_returns_only_what_a_specular_term_adds() {
        let lut = crate::build_brdf_lut();
        let n = lut.size;
        for y in 0..n {
            for x in 0..n {
                let s: DfgSample = lut.texel(x, y);
                for f0 in [0.02f32, 0.04, 0.08, 1.0] {
                    assert_eq!(compensated_env_diffuse_covered(f0, s, 0.0, 0.0), 1.0);
                    let full = compensated_env_diffuse_covered(f0, s, 1.0, 1.0);
                    assert!(
                        (full - compensated_env_diffuse(f0, s, true)).abs() <= 1e-6,
                        "x {x} y {y}"
                    );
                    let ss = compensated_env_diffuse_covered(f0, s, 1.0, 0.0);
                    assert!(
                        (ss - compensated_env_diffuse(f0, s, false)).abs() <= 1e-6,
                        "x {x} y {y}"
                    );
                    let ess = (s[0] + s[1]).clamp(0.0, 1.0);
                    let fss = f0 * s[0] + s[1];
                    let favg = f0 + (1.0 - f0) / 21.0;
                    let ms = fss * favg * (1.0 - ess) / (1.0 - favg * (1.0 - ess));
                    for cover in [0.25f32, 0.5, 0.75] {
                        let w = compensated_env_diffuse_covered(f0, s, cover, cover);
                        assert!(w >= full - 1e-6, "x {x} y {y} cover {cover}");
                        if f0 < 1.0 {
                            let total = w + cover * (fss + ms);
                            assert!(total <= 1.0 + 1e-5, "x {x} y {y} f0 {f0} cover {cover}: {total}");
                        }
                    }
                }
            }
        }
        // Out-of-range covers clamp.
        let s: DfgSample = [0.6, 0.05, 0.8, 0.85];
        assert_eq!(
            compensated_env_diffuse_covered(0.04, s, 2.0, -1.0),
            compensated_env_diffuse_covered(0.04, s, 1.0, 0.0)
        );
    }

    /// Both terms are symmetric in the view and the light (Helmholtz reciprocity).
    #[test]
    fn the_terms_are_symmetric_in_the_two_directions() {
        let a: DfgSample = [0.6, 0.05, 0.8, 0.85];
        let b: DfgSample = [0.3, 0.1, 0.6, 0.85];
        for ms in [false, true] {
            for f0 in [0.04f32, 0.5, 1.0] {
                let ab = compensated_terms(f0, 0.5, a, b, ms);
                let ba = compensated_terms(f0, 0.5, b, a, ms);
                assert!(
                    (ab.0 - ba.0).abs() < 1e-7 && (ab.1 - ba.1).abs() < 1e-7,
                    "{ab:?} {ba:?}"
                );
            }
        }
    }

    /// The smooth limit of the bias average is Schlick's `F_avg − F0 = (1 − F0)/21` share.
    #[test]
    fn the_bias_average_has_its_smooth_limit() {
        assert!((fresnel_bias_average(0.0) - 1.0 / 21.0).abs() < 1e-3);
        assert_eq!(fresnel_bias_average(1.0), fresnel_bias_average(FIT_MAX_ROUGHNESS));
        for i in 0..=20 {
            let b = fresnel_bias_average(i as f32 / 20.0);
            assert!((0.0..0.05).contains(&b), "{b}");
        }
    }

    /// The shader's copy of the fit is this one, coefficient for coefficient.
    #[test]
    fn the_shader_fit_is_the_cpu_fit() {
        let wgsl = include_str!("../shaders/pbr_brdf.wgsl");
        let body = wgsl
            .split("fn fresnel_bias_average")
            .nth(1)
            .and_then(|rest| rest.split("\n}\n").next())
            .expect("pbr_brdf.wgsl has fresnel_bias_average");
        for c in BIAS_AVERAGE_FIT {
            let text = format!("{}", c.abs());
            assert!(
                body.contains(&text),
                "coefficient {c} missing from the shader fit:\n{body}"
            );
        }
        assert!(
            body.contains("0.984375"),
            "the shader clamps at the last row centre"
        );
    }

    #[test]
    fn a_white_conductor_has_no_diffuse_and_full_multi_scatter_fresnel() {
        assert!((multi_scatter_fresnel(1.0, 0.7) - 1.0).abs() < 1e-6);
        let s: DfgSample = [0.5, 0.1, 0.6, 0.7];
        let (ms, _) = compensated_terms(1.0, 0.5, s, s, true);
        // f_ms = (1 − E)² / (π (1 − E_avg + margin)) for F_add = 1.
        let want = 0.4 * 0.4 / (std::f32::consts::PI * (0.3 + MS_NORMALIZATION_MARGIN));
        assert!((ms - want).abs() < 1e-6, "{ms} vs {want}");
        let (none, _) = compensated_terms(1.0, 0.5, s, s, false);
        assert_eq!(none, 0.0);
    }

    /// Every forward module the renderer composes takes the define: the lab shader (CPU and
    /// GPU-driven paths, thin film, subsurface, the Adreno workaround, glass), the visibility-buffer
    /// resolve built from it and every lite tier. Each composes, passes naga's validator and
    /// `spirv-val` (the shader gate's checks), and differs from its legacy module.
    #[test]
    fn every_forward_module_composes_and_validates_with_the_compensated_define() {
        let lab = include_str!("../shaders/lab_forward.wgsl");
        let mut cases: Vec<(&str, &str, Vec<&str>)> = vec![
            ("lab_forward.wgsl", lab, vec![]),
            ("lab_forward.wgsl", lab, vec!["ALPHA_TEST", "skip_srgb_encode"]),
            ("lab_forward.wgsl", lab, vec!["GPU_DRIVEN", "skip_srgb_encode"]),
            ("lab_forward.wgsl", lab, vec!["THIN_FILM", "ALPHA_TEST"]),
            ("lab_forward.wgsl", lab, vec!["WEATHERING", "ALPHA_TEST"]),
            (
                "lab_forward.wgsl",
                lab,
                vec!["SUBSURFACE", "ALPHA_TEST", "skip_srgb_encode"],
            ),
            (
                "lab_forward.wgsl",
                lab,
                vec!["SUN_SHADOW_PCF_ONLY", "STUDIO_IBL_OFF", "ALPHA_TEST"],
            ),
            ("lab_forward.wgsl", lab, vec!["GLASS", "ALPHA_TEST"]),
            (
                "vis_resolve.wgsl",
                crate::visbuffer::gpu::resolve_source(),
                vec!["VISBUFFER"],
            ),
        ];
        let lite = include_str!("../shaders/forward_mobile.wgsl");
        let mut lite_sets = Vec::new();
        for tier in [
            crate::forward_lite::ForwardLite::Low,
            crate::forward_lite::ForwardLite::High,
        ] {
            for weather in [false, true] {
                lite_sets.push(crate::forward_lite::lite_defs(tier, true, true, weather));
            }
            let mut lit = crate::forward_lite::lite_defs(tier, false, true, false);
            lit.insert("LIGHTMAP".to_string(), ShaderDefValue::Bool(true));
            lite_sets.push(lit);
        }
        cases.push(("lab_forward.wgsl", lab, vec!["MASK_DECALS", "ALPHA_TEST"]));
        let to_defs = |names: &[&str]| -> HashMap<String, ShaderDefValue> {
            names
                .iter()
                .map(|n| ((*n).to_string(), ShaderDefValue::Bool(true)))
                .collect()
        };
        let mut all: Vec<(&str, &str, HashMap<String, ShaderDefValue>)> = cases
            .into_iter()
            .map(|(file, source, names)| (file, source, to_defs(&names)))
            .collect();
        for defs in lite_sets {
            all.push((crate::forward_lite::FORWARD_LITE_SHADER_FILE, lite, defs));
        }
        let mut problems = Vec::new();
        for (file, source, legacy_defs) in all {
            let mut defs = legacy_defs.clone();
            BrdfEnergy::Compensated.add_forward_def(&mut defs);
            let module = match crate::compose_source(source, file, defs.clone()) {
                Ok(module) => module,
                Err(err) => {
                    problems.push(format!("{file} {defs:?}: {err}"));
                    continue;
                }
            };
            if let Err(err) = crate::shader_check::spirv_validate(file, &module) {
                problems.push(format!("{file} {defs:?}: {err}"));
            }
            let legacy = crate::compose_source(source, file, legacy_defs).expect("legacy module composes");
            let count = |m: &naga::Module| -> usize {
                m.entry_points
                    .iter()
                    .map(|e| e.function.expressions.len())
                    .sum::<usize>()
                    + m.functions
                        .iter()
                        .map(|(_, f)| f.expressions.len())
                        .sum::<usize>()
            };
            assert_ne!(
                count(&module),
                count(&legacy),
                "{file}: the define changed nothing"
            );
        }
        assert!(problems.is_empty(), "{}", problems.join("\n"));
    }

    fn lock_process() -> std::sync::MutexGuard<'static, ()> {
        lock_process_for_test()
    }

    struct Restore(BrdfEnergy);
    impl Drop for Restore {
        fn drop(&mut self) {
            end_brdf_frame();
            set_process_brdf_energy(self.0);
        }
    }

    /// A DFG sample at a texel centre. The cosine the table stores there is `(index + 0.5) / size`.
    fn lut_at(col: usize, row: usize) -> (f32, f32, DfgSample) {
        let lut = crate::build_brdf_lut();
        let n = lut.size as usize;
        let sample = lut.texel(col as u32, row as u32);
        let centre = |index: usize| (index as f32 + 0.5) / n as f32;
        (centre(col), centre(row), sample)
    }

    #[test]
    fn kib_render_material_models_open_frame_keeps_the_model_it_began_with() {
        let _lock = lock_process();
        let saved = process_brdf_energy();
        let _restore = Restore(saved);
        set_process_brdf_energy(BrdfEnergy::Legacy);
        let frame = begin_brdf_frame();
        assert!(frame.is_open());
        set_process_brdf_energy(BrdfEnergy::Compensated);
        let mut defs = HashMap::new();
        add_process_def(&mut defs);
        assert!(
            !defs.contains_key(BRDF_ENERGY_COMPENSATED_DEF),
            "a frame that began legacy still composes {}",
            frame_brdf_energy().name()
        );
        assert_eq!(frame_brdf_energy(), BrdfEnergy::Legacy);
    }

    #[test]
    fn kib_render_material_models_second_begin_is_refused() {
        let _lock = lock_process();
        let saved = process_brdf_energy();
        let _restore = Restore(saved);
        set_process_brdf_energy(BrdfEnergy::Legacy);
        let outer = begin_brdf_frame();
        assert!(outer.is_open());
        set_process_brdf_energy(BrdfEnergy::Compensated);
        let inner = begin_brdf_frame();
        assert!(!inner.is_open(), "a second begin must not re-latch");
        drop(inner);
        assert_eq!(
            frame_brdf_energy(),
            BrdfEnergy::Legacy,
            "dropping the refused guard must not end the outer frame"
        );
    }

    #[test]
    fn kib_render_material_models_rollback_restores_the_process_model() {
        let _lock = lock_process();
        let saved = process_brdf_energy();
        let _restore = Restore(saved);
        set_process_brdf_energy(BrdfEnergy::Legacy);
        let frame = begin_brdf_frame();
        assert!(frame.is_open());
        set_process_brdf_energy(BrdfEnergy::Compensated);
        rollback_brdf_frame();
        assert_eq!(process_brdf_energy(), BrdfEnergy::Legacy);
        assert_eq!(frame_brdf_energy(), BrdfEnergy::Legacy);
        drop(frame);
    }

    #[test]
    fn kib_render_material_models_unknown_mode_is_refused() {
        let _lock = lock_process();
        let saved = process_brdf_energy();
        assert!(BrdfEnergy::from_name("not-a-model").is_none());
        assert!(BrdfEnergy::from_name("").is_none());
        assert_eq!(process_brdf_energy(), saved);
    }

    #[test]
    fn kib_render_material_models_opaque_transparent_and_prewarm_share_the_latched_model() {
        let _lock = lock_process();
        let saved = process_brdf_energy();
        let _restore = Restore(saved);
        set_process_brdf_energy(BrdfEnergy::Legacy);
        let _frame = begin_brdf_frame();
        set_process_brdf_energy(BrdfEnergy::Compensated);
        let stamped = stamped_frame_models();
        assert_eq!(
            stamped,
            [BrdfEnergy::Legacy; 3],
            "opaque, transparent and prewarm stamps mixed: {stamped:?}"
        );
    }

    #[test]
    fn kib_render_material_models_module_cache_keys_include_the_model() {
        assert_ne!(
            module_cache_tag(BrdfEnergy::Legacy),
            module_cache_tag(BrdfEnergy::Compensated),
            "a lite, thin-film, decal, subsurface or visibility module cache that ignores the model keeps the first one"
        );
    }

    #[test]
    fn kib_render_material_models_forward_module_is_not_reused_across_models() {
        assert!(
            !reuse_composed_forward_module(
                BrdfEnergy::Legacy,
                BrdfEnergy::Compensated,
                true,
                false,
                false,
                true,
            ),
            "the opaque set must not reuse a forward module composed for the other model"
        );
        assert!(reuse_composed_forward_module(
            BrdfEnergy::Compensated,
            BrdfEnergy::Compensated,
            true,
            false,
            false,
            true,
        ));
        assert!(!reuse_composed_forward_module(
            BrdfEnergy::Compensated,
            BrdfEnergy::Compensated,
            true,
            true,
            false,
            true,
        ));
    }

    #[test]
    fn kib_render_material_models_film_diffuse_is_reciprocal_and_closed() {
        let f0 = [0.04, 0.06, 0.05];
        let ior = 1.5;
        let thickness = 520.0;
        let cols = [2usize, 10, 18, 28];
        let rows = [2usize, 14, 26];
        let mut saw_angle_shift = false;
        for &row in &rows {
            for (a, &col_o) in cols.iter().enumerate() {
                for &col_i in cols.iter().skip(a + 1) {
                    let (mu_o, perceptual, sample_o) = lut_at(col_o, row);
                    let (mu_i, _, sample_i) = lut_at(col_i, row);
                    let film_o = crate::thin_film::fresnel(mu_o, f0, 1.0, ior, thickness);
                    let film_i = crate::thin_film::fresnel(mu_i, f0, 1.0, ior, thickness);
                    if (film_o[0] - film_i[0]).abs() > 0.02 {
                        saw_angle_shift = true;
                    }
                    for cover in [0.0, 1.0] {
                        for ms in [false, true] {
                            let ab = film_compensated_diffuse(
                                f0, perceptual, mu_o, mu_i, sample_o, sample_i, cover, ior, thickness, ms,
                            );
                            let ba = film_compensated_diffuse(
                                f0, perceptual, mu_i, mu_o, sample_i, sample_o, cover, ior, thickness, ms,
                            );
                            for (k, (got, swapped)) in ab.diffuse.into_iter().zip(ba.diffuse).enumerate() {
                                assert!(
                                    (got - swapped).abs() < 1e-5,
                                    "cover {cover} ms {ms} mu {mu_o}/{mu_i} ch {k}: {got} vs {swapped}"
                                );
                                assert!((0.0..=1.0).contains(&ab.spec_o[k]));
                                assert!((0.0..=1.0).contains(&ab.spec_i[k]));
                                assert!((0.0..=1.0).contains(&ab.spec_avg[k]));
                                assert!(ab.diffuse[k] >= 0.0);
                                let closed = ab.diffuse[k] * std::f32::consts::PI * (1.0 - ab.spec_avg[k])
                                    - (1.0 - ab.spec_o[k]) * (1.0 - ab.spec_i[k]);
                                assert!(closed.abs() < 1e-4, "closure {closed}");
                                if cover == 0.0 {
                                    let (_, want) =
                                        compensated_terms(f0[k], perceptual, sample_o, sample_i, ms);
                                    assert!(
                                        (ab.diffuse[k] - want).abs() < 1e-5,
                                        "cover 0 left compensated_terms: {} vs {want}",
                                        ab.diffuse[k]
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
        assert!(saw_angle_shift, "the fixed film samples never changed with angle");
    }

    #[test]
    fn kib_render_material_models_lite_diffuse_is_reciprocal() {
        let f0 = 0.04;
        let angles = [0.1f32, 0.35, 0.6, 0.95];
        let rough = [0.1f32, 0.45, 0.8];
        for &perceptual in &rough {
            for (a, &mu_o) in angles.iter().enumerate() {
                for &mu_i in angles.iter().skip(a) {
                    let w = lite_compensated_diffuse_weight(f0, perceptual, mu_o, mu_i);
                    let swapped = lite_compensated_diffuse_weight(f0, perceptual, mu_i, mu_o);
                    let leave_o = lite_directional_leave(f0, perceptual, mu_o);
                    let leave_i = lite_directional_leave(f0, perceptual, mu_i);
                    assert!(
                        (w - swapped).abs() < 1e-5,
                        "perceptual {perceptual} mu {mu_o}/{mu_i}: {w} vs {swapped}"
                    );
                    assert!((0.0..=1.0).contains(&w));
                    assert!(
                        w <= leave_o + 1e-5 && w <= leave_i + 1e-5,
                        "{w} {leave_o} {leave_i}"
                    );
                    if (mu_o - mu_i).abs() < 1e-6 {
                        assert!((w - leave_o).abs() < 1e-6, "head-on weight {w} leave {leave_o}");
                    }
                }
            }
        }
        assert_eq!(lite_compensated_diffuse_weight(1.0, 0.5, 0.2, 0.8), 0.0);
        let mobile = include_str!("../shaders/forward_mobile.wgsl");
        let body = mobile
            .split("fn env_brdf_approx")
            .nth(1)
            .and_then(|rest| rest.split("\n}\n").next())
            .expect("forward_mobile.wgsl has env_brdf_approx");
        for token in [
            "-1.0", "-0.0275", "-0.572", "0.022", "0.0425", "1.04", "-0.04", "-9.28",
        ] {
            assert!(body.contains(token), "{token} missing from the lite fit");
        }
    }

    #[test]
    fn kib_render_material_models_shaders_evaluate_both_directions() {
        let lab = include_str!("../shaders/lab_forward.wgsl");
        let mobile = include_str!("../shaders/forward_mobile.wgsl");
        let pbr = include_str!("../shaders/pbr_brdf.wgsl");
        assert!(
            pbr.contains("fn with_film_compensation"),
            "the full path has no film coupling that takes both cosines"
        );
        assert!(
            lab.matches("with_film_compensation").count() >= 3,
            "sun, extra directional and local lights must call the film coupling"
        );
        assert!(
            mobile.contains("lite_reciprocal_diffuse_weight"),
            "the lite direct term still scales by the view only"
        );
    }
}
