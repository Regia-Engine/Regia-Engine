// SPDX-License-Identifier: MPL-2.0
//! Sun shadow diagnostics (ADR-10977, `book/agents/shadow-diagnostics.md`): why a shadow looks
//! wrong, as numbers an agent can act on.
//!
//! [`diagnose_sun`] places the sun cascades exactly as the renderer does
//! ([`crate::sun_cascades::sun_cascades`]), casts one camera ray per sampled pixel into a
//! [`ShadowDiagScene`], and models the forward shader's sun shadow test at that surface: the
//! cascade a receiver picks by its distance to the eye and the blend band at the far end of each
//! cascade (`sample_csm_cascades`), the normal offset and constant depth bias of `sample_cascade`
//! (the same texel-relative amounts and caps), and the receiver-plane compare. The shadow map's
//! stored depth at a texel is the nearest surface along the light ray through the texel's center,
//! cast into the same scene. The filter kernel (PCF, PCSS) is not modelled: one texel, nearest.
//!
//! Per sampled pixel it measures:
//!
//! - **Texels per pixel**: the shadow-map texels one screen pixel covers, `sqrt |det J|` of the
//!   Jacobian from screen pixels to shadow texels (the screen-space derivatives of the shadow
//!   coordinate on the receiver's tangent plane). Under 0.5 a texel spans two pixels or more and
//!   the shadow looks blocky; over 2 the map spends texels the screen cannot show.
//! - **Seams**: the cascade mix (`cascade + blend weight`) jumps by more than half a cascade
//!   between the pixel and its right or lower neighbor (cascades meeting without a blend).
//! - **Leaks and peter-panning**: the receiver is occluded (a ray toward the sun meets a
//!   surface), the unbiased test sees a distinct occluder in the texel, yet the biased test is lit.
//!   Occluders within [`CONTACT_SPAN_TEXELS`] texels of the receiver count as peter-panning (a gap
//!   at the caster's contact), farther ones as leaks.
//! - **Acne**: the receiver is not occluded, the texel stores the receiver's own surface, and the
//!   bias does not cover the compare's error (the receiver-plane depth's precision, or half a
//!   texel's slope without the receiver plane).
//!
//! It turns the counts into stable [`ShadowHint`] codes.
//!
//! ## Provenance
//!
//! Texels per pixel as the aliasing measure: Stamminger and Drettakis, "Perspective Shadow Maps",
//! SIGGRAPH 2002; Lloyd, Govindaraju, Quammen, Molnar and Manocha, "Logarithmic Perspective Shadow
//! Maps", ACM TOG 27(4), 2008 (the aliasing error as the ratio of shadow-texel to pixel footprint).
//! Acne as a depth difference under the bias span: Dou, Yan, Kim, Wang and Grimm, "Adaptive Depth
//! Bias for Shadow Maps", JCGT 3(4), 2014. The code, the seam and leak rules and the hint rules are
//! Regia Engine's own.

use regia_core::glam::{Mat4, Vec3, Vec4};

use crate::FrameQuality;
use crate::forward::ShadowUniforms;
use crate::sun_cascades::{SunCascadeView, sun_cascades};

/// The forward shader's blend band: the last share of each cascade's distance range that blends
/// into the next cascade (`sample_csm_cascades`, `0.15`).
pub const SUN_CASCADE_BLEND_BAND: f32 = 0.15;

/// `sample_cascade`'s constant depth bias, cascade texels (`CSM_DEPTH_BIAS_TEXELS`).
pub const CSM_DEPTH_BIAS_TEXELS: f32 = 1.0;
/// `sample_cascade`'s cap on the constant depth bias on fine cascades, meters.
pub const CSM_DEPTH_BIAS_MAX_M: f32 = 0.03;
/// `sample_cascade`'s normal offset, cascade texels (times `sin θ`).
pub const CSM_NORMAL_OFFSET_TEXELS: f32 = 1.0;
/// `sample_cascade`'s cap on the normal offset on fine cascades, meters.
pub const CSM_NORMAL_OFFSET_MAX_M: f32 = 0.04;
const CSM_FINE_TEXEL_M: f32 = 0.5;
const CSM_COARSE_TEXEL_M: f32 = 1.5;
const CSM_COARSE_DEPTH_BIAS_TEXELS: f32 = 1.0;
const CSM_COARSE_NORMAL_OFFSET_TEXELS: f32 = 0.5;
const CSM_MAX_TAN: f32 = 12.0;

/// Pages per axis of one paged sun cascade (`paged_shadow`): a paged cascade holds the square of it.
pub const SUN_PAGES_PER_AXIS: u32 = crate::paged_shadow::SUN_PAGES_PER_AXIS;

/// Below this many texels per pixel a sample counts as under-sampled (blocky).
pub const UNDERSAMPLED_BELOW: f32 = 0.5;
/// Above this many texels per pixel a sample counts as over-sampled (texels wasted).
pub const OVERSAMPLED_ABOVE: f32 = 2.0;
/// Under-sampled share of the sampled receivers, percent, above which the report hints
/// [`ShadowHint::RaiseCascadeResolution`].
pub const UNDERSAMPLED_HINT_PCT: f32 = 10.0;
/// Occluders this many cascade texels or nearer to the receiver (along the sun ray) count as the
/// caster's contact: a biased-away shadow there is peter-panning, farther away a leak.
pub const CONTACT_SPAN_TEXELS: f32 = 4.0;
/// The depth compare's precision, normalized shadow depth: a couple of ulps of a 32-bit float
/// depth near 1, the error a receiver-plane compare against the receiver's own surface keeps.
pub const DEPTH_PRECISION: f32 = 1.0 / 2_097_152.0;
/// Most sampled pixels one diagnosis casts (each costs one camera ray, up to twelve shadow-map
/// rays including the nine-texel interior check, and one sun-occlusion ray).
pub const MAX_SAMPLES: u32 = 65_536;
/// Default sample budget of [`ShadowDiagSettings`].
pub const DEFAULT_SAMPLES: u32 = 160 * 90;

/// A surface a [`ShadowDiagScene`] ray met.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SceneHit {
    /// Distance along the (unit) ray, meters.
    pub t: f32,
    /// Unit surface normal, either side.
    pub normal: [f32; 3],
}

/// What the diagnosis casts rays into: the frame's receivers and shadow casters.
pub trait ShadowDiagScene {
    /// The nearest surface along the unit ray `origin + t · dir`, `0 < t <= max_t`.
    fn cast(&self, origin: [f32; 3], dir: [f32; 3], max_t: f32) -> Option<SceneHit>;
}

/// A list of world-space triangles (both sides), tested one by one: a small scene for tests and
/// hosts without a pick structure.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TriangleScene {
    /// The triangles, world meters.
    pub triangles: Vec<[[f32; 3]; 3]>,
}

impl TriangleScene {
    /// Adds the two triangles of the quad `a b c d` (in order around its edge).
    pub fn quad(&mut self, a: [f32; 3], b: [f32; 3], c: [f32; 3], d: [f32; 3]) {
        self.triangles.push([a, b, c]);
        self.triangles.push([a, c, d]);
    }

    /// Adds the twelve triangles of an axis-aligned box from `lo` to `hi`.
    pub fn cuboid(&mut self, lo: [f32; 3], hi: [f32; 3]) {
        let p = |x: usize, y: usize, z: usize| {
            [
                if x == 0 { lo[0] } else { hi[0] },
                if y == 0 { lo[1] } else { hi[1] },
                if z == 0 { lo[2] } else { hi[2] },
            ]
        };
        self.quad(p(0, 0, 0), p(1, 0, 0), p(1, 1, 0), p(0, 1, 0));
        self.quad(p(0, 0, 1), p(0, 1, 1), p(1, 1, 1), p(1, 0, 1));
        self.quad(p(0, 0, 0), p(0, 1, 0), p(0, 1, 1), p(0, 0, 1));
        self.quad(p(1, 0, 0), p(1, 0, 1), p(1, 1, 1), p(1, 1, 0));
        self.quad(p(0, 0, 0), p(0, 0, 1), p(1, 0, 1), p(1, 0, 0));
        self.quad(p(0, 1, 0), p(1, 1, 0), p(1, 1, 1), p(0, 1, 1));
    }
}

impl ShadowDiagScene for TriangleScene {
    fn cast(&self, origin: [f32; 3], dir: [f32; 3], max_t: f32) -> Option<SceneHit> {
        let o = Vec3::from_array(origin);
        let d = Vec3::from_array(dir);
        let mut best: Option<SceneHit> = None;
        for tri in &self.triangles {
            let [a, b, c] = tri.map(Vec3::from_array);
            let e1 = b - a;
            let e2 = c - a;
            let p = d.cross(e2);
            let det = e1.dot(p);
            if det.abs() < 1.0e-12 {
                continue;
            }
            let inv = 1.0 / det;
            let s = o - a;
            let u = s.dot(p) * inv;
            if !(0.0..=1.0).contains(&u) {
                continue;
            }
            let q = s.cross(e1);
            let v = d.dot(q) * inv;
            if v < 0.0 || u + v > 1.0 {
                continue;
            }
            let t = e2.dot(q) * inv;
            if t <= 0.0 || t > max_t || best.is_some_and(|h| h.t <= t) {
                continue;
            }
            best = Some(SceneHit {
                t,
                normal: e1.cross(e2).normalize_or_zero().to_array(),
            });
        }
        best
    }
}

/// The camera a diagnosis looks through.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShadowDiagCamera {
    /// Camera position, world meters.
    pub eye: [f32; 3],
    /// Unit view direction.
    pub forward: [f32; 3],
    /// Vertical field of view, radians.
    pub fov_y: f32,
    /// Frame width, pixels.
    pub width: u32,
    /// Frame height, pixels.
    pub height: u32,
    /// Near plane, meters.
    pub near: f32,
    /// Far plane, meters.
    pub far: f32,
}

impl ShadowDiagCamera {
    /// The cascade fit view of this camera.
    #[must_use]
    pub fn cascade_view(&self) -> SunCascadeView {
        SunCascadeView {
            eye: self.eye,
            forward: self.forward,
            fov_y: self.fov_y,
            aspect: self.width.max(1) as f32 / self.height.max(1) as f32,
            near: self.near,
            far: self.far,
        }
    }

    /// World size of one pixel at distance `d` straight ahead, meters.
    #[must_use]
    pub fn pixel_m_at(&self, d: f32) -> f32 {
        d * 2.0 * (self.fov_y * 0.5).tan() / self.height.max(1) as f32
    }

    fn basis(&self) -> (Vec3, Vec3, Vec3) {
        let f = Vec3::from_array(self.forward).normalize_or_zero();
        let up_hint = if f.y.abs() > 0.999 { Vec3::Z } else { Vec3::Y };
        let r = f.cross(up_hint).normalize_or_zero();
        let u = r.cross(f);
        (f, r, u)
    }

    /// The unit ray direction through the continuous pixel position `(x, y)` (top-left origin).
    fn ray(&self, basis: (Vec3, Vec3, Vec3), x: f32, y: f32) -> Vec3 {
        let (f, r, u) = basis;
        let tan = (self.fov_y * 0.5).tan();
        let aspect = self.width.max(1) as f32 / self.height.max(1) as f32;
        let nx = 2.0 * x / self.width.max(1) as f32 - 1.0;
        let ny = 1.0 - 2.0 * y / self.height.max(1) as f32;
        (f + r * (nx * tan * aspect) + u * (ny * tan)).normalize_or_zero()
    }
}

/// What-if settings of a diagnosis. The defaults are what the renderer does.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShadowDiagSettings {
    /// Blend band, the share of a cascade's range (renderer: [`SUN_CASCADE_BLEND_BAND`]).
    pub blend_band: f32,
    /// Constant depth bias in cascade texels, uncapped (`None`: the renderer's capped amount).
    pub depth_bias_texels: Option<f32>,
    /// Normal offset in cascade texels (times `sin θ`), uncapped (`None`: the renderer's).
    pub normal_offset_texels: Option<f32>,
    /// Compare against the receiver's plane at the texel center (the renderer's forward path);
    /// `false` compares the receiver's own depth (a plain shadow test).
    pub receiver_plane: bool,
    /// Most pixels to sample; the frame is sampled on an even grid (at most [`MAX_SAMPLES`]).
    pub samples: u32,
}

impl Default for ShadowDiagSettings {
    fn default() -> Self {
        Self {
            blend_band: SUN_CASCADE_BLEND_BAND,
            depth_bias_texels: None,
            normal_offset_texels: None,
            receiver_plane: true,
            samples: DEFAULT_SAMPLES,
        }
    }
}

/// A stable hint code of a [`ShadowDiagReport`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ShadowHint {
    /// Too many receivers are under-sampled: raise the cascade resolution (or shorten the shadow
    /// distance).
    RaiseCascadeResolution,
    /// One cascade is under-sampled while another is over-sampled: move the split between them.
    MoveSplit,
    /// Acne on grazing receivers: raise the normal offset.
    RaiseNormalBias,
    /// The normal offset carries receivers past their occluder: lower it.
    LowerNormalBias,
    /// Acne: raise the constant depth bias.
    RaiseDepthBias,
    /// The depth bias lights occluded receivers (leaks, peter-panning): lower it.
    LowerDepthBias,
    /// Cascades meet without a blend: widen the blend band.
    BlendBandTooNarrow,
}

impl ShadowHint {
    /// Every hint, in code order.
    pub const ALL: [Self; 7] = [
        Self::RaiseCascadeResolution,
        Self::MoveSplit,
        Self::RaiseNormalBias,
        Self::LowerNormalBias,
        Self::RaiseDepthBias,
        Self::LowerDepthBias,
        Self::BlendBandTooNarrow,
    ];

    /// The stable lower-case code (`raise_cascade_resolution`, `move_split`, `raise_normal_bias`,
    /// `lower_normal_bias`, `raise_depth_bias`, `lower_depth_bias`, `blend_band_too_narrow`).
    #[must_use]
    pub fn code(self) -> &'static str {
        match self {
            Self::RaiseCascadeResolution => "raise_cascade_resolution",
            Self::MoveSplit => "move_split",
            Self::RaiseNormalBias => "raise_normal_bias",
            Self::LowerNormalBias => "lower_normal_bias",
            Self::RaiseDepthBias => "raise_depth_bias",
            Self::LowerDepthBias => "lower_depth_bias",
            Self::BlendBandTooNarrow => "blend_band_too_narrow",
        }
    }
}

/// The 5th, 50th and 95th percentiles of a sample set (0 when empty).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Percentiles {
    /// 5th percentile.
    pub p5: f32,
    /// Median.
    pub p50: f32,
    /// 95th percentile.
    pub p95: f32,
}

impl Percentiles {
    /// Nearest-rank percentiles of `values` (sorted in place).
    #[must_use]
    pub fn of(values: &mut [f32]) -> Self {
        if values.is_empty() {
            return Self::default();
        }
        values.sort_by(f32::total_cmp);
        let at = |p: f32| {
            let rank = ((p * values.len() as f32).ceil() as usize).clamp(1, values.len());
            values[rank - 1]
        };
        Self {
            p5: at(0.05),
            p50: at(0.5),
            p95: at(0.95),
        }
    }
}

/// One cascade's share of a [`ShadowDiagReport`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CascadeDiag {
    /// Cascade index.
    pub cascade: u32,
    /// Far split, meters from the eye.
    pub split_m: f32,
    /// World size of one texel, meters.
    pub texel_m: f32,
    /// Sampled receivers that pick this cascade.
    pub pixels: u32,
    /// Their texels per pixel.
    pub texels_per_pixel: Percentiles,
}

/// The numbers of one light's diagnosis ([`diagnose_sun`]).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ShadowDiagReport {
    /// Pixels sampled (camera rays cast).
    pub samples: u32,
    /// The sample grid's step, pixels.
    pub stride: u32,
    /// Sampled pixels that show a surface.
    pub receivers: u32,
    /// Receivers past the last cascade (no sun shadow there).
    pub outside_pixels: u32,
    /// Shadow-map edge, texels.
    pub resolution: u32,
    /// Per cascade.
    pub cascades: Vec<CascadeDiag>,
    /// Texels per pixel over every receiver inside the cascades.
    pub texels_per_pixel: Percentiles,
    /// Receivers under [`UNDERSAMPLED_BELOW`] texels per pixel, percent.
    pub undersampled_pct: f32,
    /// Receivers over [`OVERSAMPLED_ABOVE`] texels per pixel, percent.
    pub oversampled_pct: f32,
    /// Receivers on a cascade seam (no blend between them and a neighbor).
    pub seam_pixels: u32,
    /// Occluded receivers the biased test lights, occluder past the contact span.
    pub leak_pixels: u32,
    /// Occluded receivers the biased test lights, occluder within the contact span.
    pub peter_pan_pixels: u32,
    /// Unoccluded receivers whose bias does not cover the compare's self error.
    pub acne_pixels: u32,
    /// Leaks and peter-panning the normal offset alone causes.
    pub normal_offset_leaks: u32,
    /// Leaks and peter-panning the depth bias alone causes.
    pub depth_bias_leaks: u32,
    /// Acne on grazing receivers (`n · l < 0.5`).
    pub grazing_acne: u32,
    /// The hint codes, in [`ShadowHint`] order.
    pub hints: Vec<ShadowHint>,
}

/// One cascade's placement, as the shader reads it.
#[derive(Clone, Copy)]
struct Cascade {
    vp: Mat4,
    inv: Mat4,
    split: f32,
    texel_m: f32,
    depth_scale: f32,
}

impl Cascade {
    /// `(u, v, z)`: shadow UV (+v down) and normalized depth.
    fn uvz(&self, p: Vec3) -> Vec3 {
        let c = self.vp * p.extend(1.0);
        let n = c.truncate() / c.w;
        Vec3::new(n.x * 0.5 + 0.5, 0.5 - n.y * 0.5, n.z)
    }

    fn world_at(&self, u: f32, v: f32, z: f32) -> Vec3 {
        let c = self.inv * Vec4::new(u * 2.0 - 1.0, 1.0 - v * 2.0, z, 1.0);
        c.truncate() / c.w
    }
}

/// The renderer's distance → (cascade, blend weight toward the next cascade).
fn cascade_mix(cascades: &[Cascade], band_frac: f32, d: f32) -> (usize, f32) {
    let count = cascades.len();
    let mut c = 0;
    for i in 1..count {
        if d > cascades[i - 1].split {
            c = i;
        }
    }
    let hi = cascades[c].split;
    let lo = if c > 0 { cascades[c - 1].split } else { 0.0 };
    let band = ((hi - lo) * band_frac).max(1.0e-3);
    let t = ((d - (hi - band)) / band).clamp(0.0, 1.0);
    (c, t)
}

/// What one shadow test saw.
struct Test {
    /// Stored depth minus the biased receiver depth (≥ 0: lit).
    margin: f32,
    /// Stored depth minus the receiver plane's depth at the texel center.
    self_gap: f32,
    /// Unbiased compare error: the receiver plane's precision, or half a texel's slope.
    self_err: f32,
}

struct Shading<'a, S: ShadowDiagScene + ?Sized> {
    scene: &'a S,
    resolution: f32,
    settings: ShadowDiagSettings,
}

impl<S: ShadowDiagScene + ?Sized> Shading<'_, S> {
    fn offset_m(&self, c: &Cascade, sin_theta: f32) -> f32 {
        let coarse = smoothstep(CSM_FINE_TEXEL_M, CSM_COARSE_TEXEL_M, c.texel_m);
        let m = match self.settings.normal_offset_texels {
            Some(texels) => texels * c.texel_m,
            None => lerp(
                (CSM_NORMAL_OFFSET_TEXELS * c.texel_m).min(CSM_NORMAL_OFFSET_MAX_M),
                CSM_COARSE_NORMAL_OFFSET_TEXELS * c.texel_m,
                coarse,
            ),
        };
        m * sin_theta
    }

    fn bias_m(&self, c: &Cascade) -> f32 {
        let coarse = smoothstep(CSM_FINE_TEXEL_M, CSM_COARSE_TEXEL_M, c.texel_m);
        match self.settings.depth_bias_texels {
            Some(texels) => texels * c.texel_m,
            None => lerp(
                (CSM_DEPTH_BIAS_TEXELS * c.texel_m).min(CSM_DEPTH_BIAS_MAX_M),
                CSM_COARSE_DEPTH_BIAS_TEXELS * c.texel_m,
                coarse,
            ),
        }
    }

    /// The stored depth at the texel holding `uv`: the nearest surface along the light ray through
    /// the texel center (1 = nothing).
    fn stored(&self, c: &Cascade, uv: [f32; 2]) -> ([f32; 2], f32) {
        let res = self.resolution;
        let center = [
            ((uv[0] * res).floor() + 0.5) / res,
            ((uv[1] * res).floor() + 0.5) / res,
        ];
        let a = c.world_at(center[0], center[1], 0.0);
        let b = c.world_at(center[0], center[1], 1.0);
        let len = (b - a).length();
        let dir = (b - a) / len.max(1.0e-9);
        let z = match self.scene.cast(a.to_array(), dir.to_array(), len) {
            Some(hit) => c.uvz(a + dir * hit.t).z,
            None => 1.0,
        };
        (center, z)
    }

    /// The shader's test at receiver `p` (normal `n`, sun direction `l`) with `offset_m` along the
    /// normal and `bias_m` constant bias. `None` outside the cascade.
    fn test(&self, c: &Cascade, p: Vec3, n: Vec3, offset_m: f32, bias_m: f32) -> Option<Test> {
        self.test_at(c, p, n, offset_m, bias_m, [0.0, 0.0])
    }

    /// [`Self::test`] on the texel `shift` texels from the receiver's.
    fn test_at(
        &self,
        c: &Cascade,
        p: Vec3,
        n: Vec3,
        offset_m: f32,
        bias_m: f32,
        shift: [f32; 2],
    ) -> Option<Test> {
        let q = p + n * offset_m;
        let uvz = c.uvz(q);
        if !(0.0..=1.0).contains(&uvz.x) || !(0.0..=1.0).contains(&uvz.y) {
            return None;
        }
        let at = [
            uvz.x + shift[0] / self.resolution,
            uvz.y + shift[1] / self.resolution,
        ];
        let (center, stored) = self.stored(c, at);
        // Receiver-plane depth change per UV unit, capped at CSM_MAX_TAN (`receiver_plane_slope`).
        let slope = plane_slope(c, n, self.resolution);
        let du = center[0] - uvz.x;
        let dv = center[1] - uvz.y;
        let plane_z = uvz.z + slope[0] * du + slope[1] * dv;
        let receiver = if self.settings.receiver_plane {
            plane_z
        } else {
            uvz.z
        };
        let half_texel_slope = 0.5 * (slope[0].abs() + slope[1].abs()) / self.resolution;
        let self_err = if self.settings.receiver_plane {
            DEPTH_PRECISION
        } else {
            DEPTH_PRECISION + half_texel_slope
        };
        Some(Test {
            margin: stored - (receiver - bias_m * c.depth_scale),
            self_gap: stored - plane_z,
            self_err,
        })
    }
}

impl<S: ShadowDiagScene + ?Sized> Shading<'_, S> {
    /// The unbiased test sees a distinct occluder (in front of the receiver's plane by more than
    /// the compare's error and a quarter texel) in the receiver's texel and its eight neighbors: the
    /// receiver is at least a texel inside the shadow, so a lit biased test there is not the
    /// shadow edge's own quantization.
    fn deep_shadow(&self, c: &Cascade, p: Vec3, n: Vec3) -> bool {
        let tolerance = 0.25 * c.texel_m * c.depth_scale;
        (-1..=1).all(|dy| {
            (-1..=1).all(|dx| {
                self.test_at(c, p, n, 0.0, 0.0, [dx as f32, dy as f32])
                    .is_some_and(|t| t.self_gap < -(t.self_err + tolerance))
            })
        })
    }
}

/// The receiver plane's depth change per UV unit in cascade `c` (`regia::shadows::receiver_plane_slope`),
/// capped at [`CSM_MAX_TAN`] per texel like the shader.
fn plane_slope(c: &Cascade, n: Vec3, resolution: f32) -> [f32; 2] {
    // Light-space (u, v, z) is affine in world space for the orthographic cascade: the plane's
    // gradient there is the world normal through the inverse-transpose of that map.
    let m = Mat4::from_cols(
        c.vp.x_axis * Vec4::new(0.5, -0.5, 1.0, 0.0),
        c.vp.y_axis * Vec4::new(0.5, -0.5, 1.0, 0.0),
        c.vp.z_axis * Vec4::new(0.5, -0.5, 1.0, 0.0),
        Vec4::W,
    );
    let g = m.inverse().transpose().transform_vector3(n);
    if g.z.abs() < 1.0e-12 {
        return [0.0, 0.0];
    }
    let mut s = [-g.x / g.z, -g.y / g.z];
    let max_per_uv = CSM_MAX_TAN * c.texel_m * c.depth_scale * resolution;
    let len = s[0].hypot(s[1]);
    if len > max_per_uv && len > 0.0 {
        s = [s[0] * max_per_uv / len, s[1] * max_per_uv / len];
    }
    s
}

fn smoothstep(a: f32, b: f32, x: f32) -> f32 {
    let t = ((x - a) / (b - a)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

/// Texels per pixel at the image center in the `shadow_texel_density` view: a pixel `pixel_m`
/// across seen at `n_dot_v` covers `pixel_m² / |n · v|` of the receiver, which the sun projects to
/// `× n · l` on its own plane, `texel_m²` per texel. Equal to [`diagnose_sun`]'s Jacobian on a
/// plane at the pixel the view ray meets head-on.
#[must_use]
pub fn texels_per_pixel_closed_form(pixel_m: f32, n_dot_l: f32, n_dot_v: f32, texel_m: f32) -> f32 {
    texels_per_pixel_projected(pixel_m, n_dot_l, n_dot_v, 1.0, texel_m)
}

/// Shadow texels per perspective screen pixel at an arbitrary image position.
///
/// `pixel_m` is the pixel width on a plane parallel to the image at the receiver's camera-space
/// depth. `view_cos` is the absolute cosine between the view ray and the camera's forward axis.
/// The receiver footprint is `pixel_m² × view_cos / |n · v|`; the light projects it by `n · l`.
/// At the image center `view_cos` is 1 and this is [`texels_per_pixel_closed_form`]. Like the
/// shader, the denominator is capped at 0.05 for grazing receivers.
#[must_use]
pub fn texels_per_pixel_projected(
    pixel_m: f32,
    n_dot_l: f32,
    n_dot_v: f32,
    view_cos: f32,
    texel_m: f32,
) -> f32 {
    pixel_m * (n_dot_l.max(0.0) * view_cos.abs().clamp(0.0, 1.0) / n_dot_v.abs().max(0.05)).sqrt()
        / texel_m.max(1.0e-9)
}

/// The shader's cascades for `camera`, as [`diagnose_sun`] reads them.
#[must_use]
pub fn sun_cascades_for(
    camera: &ShadowDiagCamera,
    sun_travel: [f32; 3],
    quality: &FrameQuality,
) -> ShadowUniforms {
    sun_cascades(&camera.cascade_view(), sun_travel, quality)
}

/// Diagnoses the sun shadow of `scene` seen through `camera`: the sun travels along `sun_travel`,
/// its cascades are what `quality` places, and `settings` holds the what-ifs (module docs).
#[must_use]
pub fn diagnose_sun(
    scene: &(impl ShadowDiagScene + ?Sized),
    camera: &ShadowDiagCamera,
    sun_travel: [f32; 3],
    quality: &FrameQuality,
    settings: &ShadowDiagSettings,
) -> ShadowDiagReport {
    let _span = tracing::info_span!("shadow_diagnose_sun").entered();
    let uniforms = sun_cascades_for(camera, sun_travel, quality);
    let count = (uniforms.count[0] as usize).clamp(1, uniforms.cascades.len());
    let cascades: Vec<Cascade> = uniforms.cascades[..count]
        .iter()
        .map(|u| {
            let vp = Mat4::from_cols_array_2d(&u.light_view_proj);
            Cascade {
                vp,
                inv: vp.inverse(),
                split: u.split_distance,
                texel_m: u.bias[0].max(1.0e-6),
                depth_scale: u.bias[1].max(1.0e-9),
            }
        })
        .collect();
    let resolution = quality.csm_resolution.max(1);
    let shading = Shading {
        scene,
        resolution: resolution as f32,
        settings: *settings,
    };
    let l = -Vec3::from_array(sun_travel).normalize_or_zero();
    let band = settings.blend_band.clamp(0.0, 1.0);

    let width = camera.width.max(1);
    let height = camera.height.max(1);
    let budget = settings.samples.clamp(1, MAX_SAMPLES);
    // The sample count decreases monotonically with stride. Find the same smallest valid
    // stride without a viewport-sized search (the public API accepts every u32 extent).
    let mut lo = 1u32;
    let mut hi = width.max(height);
    while lo < hi {
        let mid = lo.midpoint(hi);
        let samples = u64::from(width.div_ceil(mid)) * u64::from(height.div_ceil(mid));
        if samples > u64::from(budget) {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    let stride = lo;
    let basis = camera.basis();
    let eye = Vec3::from_array(camera.eye);
    let max_t = if camera.far.is_finite() { camera.far } else { 1.0e7 };

    let mut report = ShadowDiagReport {
        stride,
        resolution,
        ..ShadowDiagReport::default()
    };
    let mut per_cascade: Vec<Vec<f32>> = vec![Vec::new(); count];
    let mut all = Vec::new();
    for py in (0..height).step_by(stride as usize) {
        for px in (0..width).step_by(stride as usize) {
            report.samples += 1;
            let (x, y) = (px as f32 + 0.5, py as f32 + 0.5);
            let dir = camera.ray(basis, x, y);
            let Some(hit) = scene.cast(camera.eye, dir.to_array(), max_t) else {
                continue;
            };
            report.receivers += 1;
            let p = eye + dir * hit.t;
            let mut n = Vec3::from_array(hit.normal).normalize_or_zero();
            if n.dot(dir) > 0.0 {
                n = -n;
            }
            let d = hit.t;
            let last = cascades[count - 1].split;
            if d > last {
                report.outside_pixels += 1;
                continue;
            }
            let (ci, t) = cascade_mix(&cascades, band, d);
            let c = &cascades[ci];
            let mix = ci as f32 + t;
            // Neighbors on the receiver's tangent plane (what the screen-space derivatives see).
            let on_plane = |dx: f32, dy: f32| -> Option<Vec3> {
                let r = camera.ray(basis, x + dx, y + dy);
                let denom = n.dot(r);
                if denom.abs() < 1.0e-6 {
                    return None;
                }
                let s = n.dot(p - eye) / denom;
                (s > 0.0).then_some(eye + r * s)
            };
            let res = resolution as f32;
            let (nx, ny) = (on_plane(1.0, 0.0), on_plane(0.0, 1.0));
            if let (Some(qx), Some(qy)) = (nx, ny) {
                let t0 = c.uvz(p) * res;
                let tx = c.uvz(qx) * res - t0;
                let ty = c.uvz(qy) * res - t0;
                let tpp = (tx.x * ty.y - tx.y * ty.x).abs().sqrt();
                if tpp.is_finite() {
                    per_cascade[ci].push(tpp);
                    all.push(tpp);
                }
                // Seams: the cascade mix at the neighbors.
                let jump = [qx, qy].iter().any(|q| {
                    let dq = (*q - eye).length();
                    let mq = if dq > last {
                        count as f32
                    } else {
                        let (cq, tq) = cascade_mix(&cascades, band, dq);
                        cq as f32 + tq
                    };
                    (mq - mix).abs() > 0.5
                });
                if jump {
                    report.seam_pixels += 1;
                }
            }

            // The shadow tests.
            let no_l = n.dot(l).clamp(0.0, 1.0);
            let sin_theta = (1.0 - no_l * no_l).max(0.0).sqrt();
            let offset = shading.offset_m(c, sin_theta);
            let bias = shading.bias_m(c);
            let Some(biased) = shading.test(c, p, n, offset, bias) else {
                continue;
            };
            // The receiver's own occlusion: a ray toward the sun from just off the surface.
            let back = n.dot(l) <= 0.0;
            let lift = (0.01 * c.texel_m).clamp(1.0e-4, 1.0e-2);
            let occluder = if back {
                Some(0.0)
            } else {
                scene
                    .cast((p + n * lift).to_array(), l.to_array(), 1.0e6)
                    .map(|h| h.t)
            };
            if biased.margin >= 0.0
                && let Some(dist) = occluder.filter(|_| shading.deep_shadow(c, p, n))
            {
                if dist <= CONTACT_SPAN_TEXELS * c.texel_m && !back {
                    report.peter_pan_pixels += 1;
                } else {
                    report.leak_pixels += 1;
                }
                if shading.test(c, p, n, 0.0, bias).is_some_and(|t| t.margin < 0.0) {
                    report.normal_offset_leaks += 1;
                }
                if shading.test(c, p, n, offset, 0.0).is_some_and(|t| t.margin < 0.0) {
                    report.depth_bias_leaks += 1;
                }
            }
            // Unoccluded and the texel holds the receiver's own surface: acne when the bias does
            // not cover the compare's error (shadowed now, or lit only by the rounding's luck).
            if occluder.is_none() {
                let own = biased.self_gap.abs() <= biased.self_err + 0.25 * c.texel_m * c.depth_scale;
                if own && biased.margin - biased.self_err < 0.0 {
                    report.acne_pixels += 1;
                    if no_l < 0.5 {
                        report.grazing_acne += 1;
                    }
                }
            }
        }
    }

    let inside = all.len() as f32;
    report.texels_per_pixel = Percentiles::of(&mut all);
    if inside > 0.0 {
        let under = per_cascade
            .iter()
            .flatten()
            .filter(|v| **v < UNDERSAMPLED_BELOW)
            .count();
        let over = per_cascade
            .iter()
            .flatten()
            .filter(|v| **v > OVERSAMPLED_ABOVE)
            .count();
        report.undersampled_pct = 100.0 * under as f32 / inside;
        report.oversampled_pct = 100.0 * over as f32 / inside;
    }
    report.cascades = cascades
        .iter()
        .zip(per_cascade.iter_mut())
        .enumerate()
        .map(|(i, (c, values))| CascadeDiag {
            cascade: i as u32,
            split_m: c.split,
            texel_m: c.texel_m,
            pixels: values.len() as u32,
            texels_per_pixel: Percentiles::of(values),
        })
        .collect();
    report.hints = hints(&report);
    report
}

/// The hint codes the counts of `report` call for, in [`ShadowHint`] order.
#[must_use]
pub fn hints(report: &ShadowDiagReport) -> Vec<ShadowHint> {
    let mut out = Vec::new();
    if report.undersampled_pct > UNDERSAMPLED_HINT_PCT {
        out.push(ShadowHint::RaiseCascadeResolution);
    }
    let used: Vec<&CascadeDiag> = report.cascades.iter().filter(|c| c.pixels > 0).collect();
    let under = used.iter().any(|c| c.texels_per_pixel.p50 < UNDERSAMPLED_BELOW);
    let over = used.iter().any(|c| c.texels_per_pixel.p50 > OVERSAMPLED_ABOVE);
    if under && over {
        out.push(ShadowHint::MoveSplit);
    }
    if report.grazing_acne > 0 && 2 * report.grazing_acne >= report.acne_pixels {
        out.push(ShadowHint::RaiseNormalBias);
    }
    if report.normal_offset_leaks > 0 {
        out.push(ShadowHint::LowerNormalBias);
    }
    if report.acne_pixels > 0 {
        out.push(ShadowHint::RaiseDepthBias);
    }
    if report.depth_bias_leaks > 0 {
        out.push(ShadowHint::LowerDepthBias);
    }
    if report.seam_pixels > 0 {
        out.push(ShadowHint::BlendBandTooNarrow);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hint_codes_are_lowercase_and_unique() {
        let mut codes: Vec<&str> = ShadowHint::ALL.iter().map(|h| h.code()).collect();
        for c in &codes {
            assert!(c.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'), "{c}");
        }
        codes.sort_unstable();
        codes.dedup();
        assert_eq!(codes.len(), ShadowHint::ALL.len());
    }

    #[test]
    fn percentiles_take_the_nearest_rank() {
        let mut v: Vec<f32> = (1..=100).map(|i| i as f32).collect();
        let p = Percentiles::of(&mut v);
        assert_eq!((p.p5, p.p50, p.p95), (5.0, 50.0, 95.0));
        assert_eq!(Percentiles::of(&mut []), Percentiles::default());
    }

    #[test]
    fn the_triangle_scene_hits_the_nearest_face() {
        let mut s = TriangleScene::default();
        s.cuboid([-1.0, -1.0, -1.0], [1.0, 1.0, 1.0]);
        let hit = s.cast([0.0, 0.0, 5.0], [0.0, 0.0, -1.0], 100.0).expect("hit");
        assert!((hit.t - 4.0).abs() < 1.0e-5);
        assert!((hit.normal[2].abs() - 1.0).abs() < 1.0e-5);
        assert!(s.cast([0.0, 0.0, 5.0], [0.0, 0.0, 1.0], 100.0).is_none());
    }

    /// The shader's closed form (view `shadow_texel_density`) matches the Jacobian at the image
    /// center on a plane tilted toward neither the camera nor the sun.
    #[test]
    fn the_closed_form_matches_the_jacobian_on_a_tilted_plane() {
        let n = Vec3::new(0.3, 1.0, 0.4).normalize();
        let mut scene = TriangleScene::default();
        let (t, b) = (n.any_orthonormal_vector(), n.cross(n.any_orthonormal_vector()));
        let c = |a: f32, bb: f32| (t * a + b * bb).to_array();
        scene.quad(c(-20.0, -20.0), c(20.0, -20.0), c(20.0, 20.0), c(-20.0, 20.0));
        let eye = Vec3::new(1.0, 2.5, 2.0);
        let camera = ShadowDiagCamera {
            eye: eye.to_array(),
            forward: (-eye).normalize().to_array(),
            fov_y: 1.0,
            width: 101,
            height: 101,
            near: 0.1,
            far: 100.0,
        };
        let sun = Vec3::new(0.4, -1.0, -0.2).normalize();
        let quality = FrameQuality {
            csm_cascade_count: 4,
            csm_resolution: 2048,
            ..FrameQuality::LAB
        };
        let settings = ShadowDiagSettings {
            samples: 1,
            ..ShadowDiagSettings::default()
        };
        // A one-pixel view of the same lens, one pixel's angle wide: its pixel is the center one.
        let mut center = camera;
        center.width = 1;
        center.height = 1;
        center.fov_y = camera.fov_y / 101.0;
        let one = diagnose_sun(&scene, &center, sun.to_array(), &quality, &settings);
        let cascade = one.cascades.iter().find(|c| c.pixels == 1).expect("one receiver");
        let d = eye.length();
        let v = eye / d;
        let closed =
            texels_per_pixel_closed_form(center.pixel_m_at(d), n.dot(-sun), n.dot(v), cascade.texel_m);
        let jacobian = one.texels_per_pixel.p50;
        assert!(
            (closed - jacobian).abs() / jacobian < 0.02,
            "closed {closed} vs jacobian {jacobian}"
        );
    }

    #[test]
    fn projected_density_matches_the_jacobian_away_from_the_image_center() {
        let camera = ShadowDiagCamera {
            eye: [0.0; 3],
            forward: [0.0, 0.0, -1.0],
            fov_y: 1.5,
            width: 1920,
            height: 1080,
            near: 0.1,
            far: 100.0,
        };
        let basis = camera.basis();
        let n = Vec3::new(0.2, 0.3, 1.0).normalize();
        let light = Vec3::new(0.4, 0.1, 1.0).normalize();
        let light_x = light.any_orthonormal_vector();
        let light_y = light.cross(light_x);
        let texel_m = 0.02;
        for (x, y) in [(960.0, 540.0), (1800.0, 100.0), (120.0, 950.0)] {
            let ray = camera.ray(basis, x, y);
            let p = ray * (-5.0 / ray.z);
            let on_plane = |dx, dy| {
                let r = camera.ray(basis, x + dx, y + dy);
                r * (n.dot(p) / n.dot(r))
            };
            // Symmetric subpixel differences approximate the local Jacobian, independent of the
            // footprint formula used in the shader.
            let dx = (on_plane(0.5, 0.0) - on_plane(-0.5, 0.0)) / texel_m;
            let dy = (on_plane(0.0, 0.5) - on_plane(0.0, -0.5)) / texel_m;
            let jacobian = (dx.dot(light_x) * dy.dot(light_y) - dx.dot(light_y) * dy.dot(light_x))
                .abs()
                .sqrt();
            let actual = texels_per_pixel_projected(
                camera.pixel_m_at(-p.z),
                n.dot(light),
                n.dot(-ray),
                ray.dot(basis.0),
                texel_m,
            );
            assert!(
                (actual - jacobian).abs() / jacobian < 0.002,
                "pixel ({x}, {y}): projected {actual}, Jacobian {jacobian}"
            );
        }
    }

    #[test]
    fn the_blend_band_mixes_toward_the_next_cascade() {
        let c = |split| Cascade {
            vp: Mat4::IDENTITY,
            inv: Mat4::IDENTITY,
            split,
            texel_m: 0.01,
            depth_scale: 0.01,
        };
        let cs = [c(10.0), c(30.0)];
        assert_eq!(cascade_mix(&cs, 0.15, 5.0), (0, 0.0));
        let (i, t) = cascade_mix(&cs, 0.15, 9.25);
        assert_eq!(i, 0);
        assert!((t - 0.5).abs() < 1.0e-4);
        assert_eq!(cascade_mix(&cs, 0.15, 10.5).0, 1);
    }
}
