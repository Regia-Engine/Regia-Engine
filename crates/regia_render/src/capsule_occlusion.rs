// SPDX-License-Identifier: MPL-2.0
//! Capsule occlusion: characters darken the indirect light around and under them (ADR-11270).
//!
//! The probe GI does not see characters, the screen-space AO sees only what is on screen and
//! near, and the contact shadows cover only the sun. Each character carries a small set of
//! capsules posed from its skeleton every frame
//! ([`regia_scene::character_capsules::CharacterCapsules`], fitted by
//! `regia_animation::capsule_rig::CapsuleRig`). The forward passes (every tier, the Mobile forward
//! path included) evaluate per pixel the cosine-weighted occlusion of the hemisphere by the
//! capsules of the characters near it, combined as a product (the usual independence
//! approximation), and multiply the indirect light (sky, image light, probe GI, baked volume,
//! reflections) by it. Where the screen-space AO also runs, the pixel takes the **minimum** of
//! the two visibilities, not their product: both see the same body, so a product would darken
//! it twice.
//!
//! **One capsule** (segment `a`–`b`, radius `r`) seen from a receiver at `p` with normal `n` is a
//! cylinder band plus two half-sphere caps:
//!
//! - The band is integrated over the angle `φ` the segment subtends from `p`. A straight line's
//!   directions sweep one great circle, so even `φ` steps are even in solid angle. At each step
//!   the cylinder's cross-section spans the latitude band `|ψ| ≤ asin(r cos φ / h)` (`h` the
//!   distance from `p` to the line), and the cosine-weighted measure of that band,
//!   `∫ cos ψ · max(0, A cos ψ + B sin ψ) dψ` with `A`, `B` the normal's components along the
//!   step's direction and across the great circle, has a closed form clipped at the receiver's
//!   horizon (`band_slice`). [`crate::capsule_occlusion::BAND_STEPS`] midpoint steps.
//! - Each cap is half of the sphere's exact form factor: `x²·cos θ` above the horizon
//!   (`x = r / d`) and the partial-visibility expression of the plane-element-to-sphere
//!   configuration factor across it (Howell, *A Catalog of Radiation Heat Transfer Configuration
//!   Factors*; the same form Quilez's public sphere-occlusion article derives).
//! - The capsule contains the sphere at its point nearest `p`, so the result is never below that
//!   sphere's factor; a receiver inside the capsule is fully occluded.
//!
//! A sphere (`a == b`) is exact. Against a numerically integrated hemisphere the capsule form is
//! within 0.02 on the acceptance configurations (`capsule_occlusion_matches_closed_form`).
//! Capsule occluders for indirect shadows follow Iwanicki, "Lighting Technology of The Last of
//! Us" (SIGGRAPH 2013 course); sphere-set occluders follow Ren et al., "Real-time soft shadows in
//! dynamic scenes using spherical harmonic exponentiation" (SIGGRAPH 2006). The code is original.
//!
//! **Culling.** A capsule's occlusion is full out to [`crate::capsule_occlusion::CAPSULE_FULL_RADII`] radii from its
//! segment and fades to nothing at [`crate::capsule_occlusion::CAPSULE_CUTOFF_RADII`]. The frame uploads at most
//! [`MAX_OCCLUSION_CHARACTERS`] characters (nearest the eye first, none past
//! [`CapsuleOcclusionSettings::max_distance`]) and [`MAX_OCCLUSION_CAPSULES`] capsules; a pixel
//! tests each character's bounding sphere (grown by the cut-off) before its capsules, so pixels
//! away from every character pay one sphere test per character.
//!
//! With the switch off, or no character in reach, the frame uniform holds a zero count and every
//! frame is the frame without the feature, bit for bit.

use regia_core::glam::Vec3;
use regia_ecs::prelude::*;
use regia_scene::character_capsules::CharacterCapsules;

use crate::runtime::ExtractedFrame;

/// Draws every character's body capsules as gizmo lines while on (`render.set_capsule_occlusion`
/// `draw_capsules`): the axis and four lines along the surface per capsule, and a ring at each end.
#[derive(Resource, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CapsuleGizmos(pub bool);

/// The capsule wireframes of [`CapsuleGizmos`] (runs in `Render` before
/// [`crate::gizmos::GizmoSystems::Collect`] while enabled, after `PostUpdate` poses and flushes
/// [`CharacterCapsules`]).
pub fn draw_capsule_gizmos(characters: Query<&CharacterCapsules>, mut gizmos: crate::gizmos::Gizmos) {
    let _span = tracing::info_span!("draw_capsule_gizmos").entered();
    let color = regia_core::math::Color::rgb(0.3, 0.9, 0.5);
    for cap in characters.iter().flat_map(|c| &c.capsules) {
        let axis = (cap.b - cap.a).normalize_or(Vec3::Y);
        let side = axis.any_orthonormal_vector();
        let up = axis.cross(side);
        gizmos.line(cap.a, cap.b, color);
        for dir in [side, -side, up, -up] {
            gizmos.line(cap.a + dir * cap.radius, cap.b + dir * cap.radius, color);
        }
        for centre in [cap.a, cap.b] {
            let steps = 12;
            for k in 0..steps {
                let t0 = std::f32::consts::TAU * k as f32 / steps as f32;
                let t1 = std::f32::consts::TAU * (k + 1) as f32 / steps as f32;
                let p = |t: f32| centre + (side * t.cos() + up * t.sin()) * cap.radius;
                gizmos.line(p(t0), p(t1), color);
            }
        }
    }
}

/// Copies every non-empty [`CharacterCapsules`] into [`ExtractedFrame::occlusion_characters`]
/// (runs after [`crate::extract_frame`]). Characters off screen still darken what is on screen,
/// so there is no visibility filter; a parked layer's characters are left out.
#[tracing::instrument(skip_all)]
pub fn extract_character_capsules(
    mut extracted: ResMut<ExtractedFrame>,
    characters: Query<&CharacterCapsules, Without<regia_scene::layers::LayerParked>>,
) {
    let out = &mut extracted.occlusion_characters;
    out.clear();
    out.extend(characters.iter().filter(|c| !c.capsules.is_empty()).cloned());
}

/// Most characters one frame's capsule occlusion holds (`lab_forward.wgsl` `capsule_chars`).
pub const MAX_OCCLUSION_CHARACTERS: usize = 16;

/// Most capsules one frame's capsule occlusion holds (`lab_forward.wgsl` `capsules`): 16 humanoids of
/// 13 with room to spare; the rows are 8 KiB of the frame uniform.
pub const MAX_OCCLUSION_CAPSULES: usize = 256;

/// Full occlusion out to this many radii from a capsule's segment.
pub const CAPSULE_FULL_RADII: f32 = 4.0;

/// No occlusion from this many radii from a capsule's segment.
pub const CAPSULE_CUTOFF_RADII: f32 = 6.0;

/// Band steps over the subtended angle (`forward_capsules.wgsl` `CAPSULE_BAND_STEPS`).
pub const BAND_STEPS: usize = 8;

/// Default [`CapsuleOcclusionSettings::max_distance`], metres from the eye.
pub const DEFAULT_MAX_DISTANCE: f32 = 40.0;

/// The renderer's capsule occlusion switch and tuning
/// ([`crate::FrameRenderer::set_capsule_occlusion`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CapsuleOcclusionSettings {
    /// On (the profile's [`crate::RenderProfile::capsule_occlusion`] column by default).
    pub enabled: bool,
    /// How much of the blocked light is removed, 0..=1 (1 = all of it).
    pub strength: f32,
    /// Characters whose bounds lie farther than this from the eye are not uploaded, metres.
    pub max_distance: f32,
    /// Debug view: the forward passes draw the capsule visibility as grey (1 = open) instead of
    /// the lit colour.
    pub debug_view: bool,
}

impl Default for CapsuleOcclusionSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            strength: 1.0,
            max_distance: DEFAULT_MAX_DISTANCE,
            debug_view: false,
        }
    }
}

impl CapsuleOcclusionSettings {
    /// The settings with the strength clamped to 0..=1 and a non-finite or negative distance
    /// replaced by the default.
    #[must_use]
    pub fn sanitized(self) -> Self {
        Self {
            strength: if self.strength.is_finite() {
                self.strength.clamp(0.0, 1.0)
            } else {
                1.0
            },
            max_distance: if self.max_distance.is_finite() && self.max_distance >= 0.0 {
                self.max_distance
            } else {
                DEFAULT_MAX_DISTANCE
            },
            ..self
        }
    }
}

/// What the last frame's capsule occlusion uploaded ([`crate::FrameRenderer::capsule_occlusion_report`]).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CapsuleOcclusionReport {
    /// The switch the last frame used.
    pub enabled: bool,
    /// Characters the host set ([`crate::FrameRenderer::set_occlusion_characters`]).
    pub characters_set: usize,
    /// Characters the last frame uploaded.
    pub characters: usize,
    /// Capsules the last frame uploaded.
    pub capsules: usize,
    /// Characters left out: past the distance, past [`MAX_OCCLUSION_CHARACTERS`], or past the
    /// capsule budget.
    pub characters_dropped: usize,
    /// Frames that uploaded at least one capsule.
    pub frames: u64,
}

/// The renderer's capsule occlusion state: settings, the host's characters and the last report.
#[derive(Default)]
pub(crate) struct CapsuleOcclusionState {
    pub(crate) settings: CapsuleOcclusionSettings,
    pub(crate) characters: Vec<CharacterCapsules>,
    pub(crate) report: CapsuleOcclusionReport,
}

/// The frame uniform's capsule rows (`LabFrame::capsule_head`, `capsule_chars`, `capsules`).
#[derive(Clone, Copy)]
pub(crate) struct CapsuleRows {
    /// `x` = capsules, `y` = characters, `z` = strength, `w` = 1 for the debug view.
    pub(crate) head: [f32; 4],
    /// Per character: bounding centre (`w` = reach, the radius within which its capsules act),
    /// then `x` = first capsule, `y` = capsule count.
    pub(crate) chars: [[f32; 4]; 2 * MAX_OCCLUSION_CHARACTERS],
    /// Per capsule: `a` (`w` = radius), `b` (`w` = 0).
    pub(crate) capsules: [[f32; 4]; 2 * MAX_OCCLUSION_CAPSULES],
}

impl Default for CapsuleRows {
    fn default() -> Self {
        Self {
            head: [0.0; 4],
            chars: [[0.0; 4]; 2 * MAX_OCCLUSION_CHARACTERS],
            capsules: [[0.0; 4]; 2 * MAX_OCCLUSION_CAPSULES],
        }
    }
}

/// Packs the characters nearest `eye` into the frame uniform's rows (all zero when the switch is
/// off or none is in reach) and returns the report.
pub(crate) fn pack_rows(
    settings: &CapsuleOcclusionSettings,
    characters: &[CharacterCapsules],
    eye: Vec3,
    rows: &mut CapsuleRows,
) -> CapsuleOcclusionReport {
    *rows = CapsuleRows::default();
    let settings = settings.sanitized();
    let mut report = CapsuleOcclusionReport {
        enabled: settings.enabled,
        characters_set: characters.len(),
        ..Default::default()
    };
    if !settings.enabled || settings.strength <= 0.0 {
        return report;
    }
    // (distance from the eye to the bounds, index, centre, reach)
    let mut near: Vec<(f32, usize, Vec3, f32)> = characters
        .iter()
        .enumerate()
        .filter_map(|(i, c)| {
            let (centre, radius) = c.bounds()?;
            let max_r = c.capsules.iter().map(|k| k.radius).fold(0.0f32, f32::max);
            let reach = radius + (CAPSULE_CUTOFF_RADII - 1.0) * max_r;
            let dist = (centre.distance(eye) - radius).max(0.0);
            Some((dist, i, centre, reach))
        })
        .collect();
    near.retain(|(dist, ..)| *dist <= settings.max_distance);
    near.sort_by(|x, y| x.0.total_cmp(&y.0).then(x.1.cmp(&y.1)));
    let mut first = 0usize;
    let mut chars = 0usize;
    for &(_, i, centre, reach) in &near {
        let set = &characters[i].capsules;
        if chars >= MAX_OCCLUSION_CHARACTERS || first + set.len() > MAX_OCCLUSION_CAPSULES {
            continue;
        }
        rows.chars[2 * chars] = [centre.x, centre.y, centre.z, reach];
        rows.chars[2 * chars + 1] = [first as f32, set.len() as f32, 0.0, 0.0];
        for (k, cap) in set.iter().enumerate() {
            rows.capsules[2 * (first + k)] = [cap.a.x, cap.a.y, cap.a.z, cap.radius];
            rows.capsules[2 * (first + k) + 1] = [cap.b.x, cap.b.y, cap.b.z, 0.0];
        }
        first += set.len();
        chars += 1;
    }
    report.characters = chars;
    report.capsules = first;
    report.characters_dropped = characters.len() - chars;
    if chars > 0 {
        rows.head = [
            first as f32,
            chars as f32,
            settings.strength,
            if settings.debug_view { 1.0 } else { 0.0 },
        ];
    }
    report
}

/// Exact form factor of a sphere from a receiver whose normal is at cosine `c` from the sphere's
/// centre, with `x` = r / d (module docs).
#[must_use]
pub fn sphere_blocked(c: f32, x: f32) -> f32 {
    if x >= 1.0 {
        return 1.0;
    }
    if c >= x {
        return x * x * c;
    }
    if c <= -x {
        return 0.0;
    }
    let h2 = 1.0 / (x * x);
    let s = (1.0 - c * c).max(1e-12).sqrt();
    let sq = (h2 - 1.0).sqrt();
    let a = (sq / (h2.sqrt() * s)).clamp(-1.0, 1.0).asin();
    let b = (-sq * c / s).clamp(-1.0, 1.0).acos();
    let f = 0.5 - a / std::f32::consts::PI
        + (c * b - sq * (1.0 - h2 * c * c).max(0.0).sqrt()) / (std::f32::consts::PI * h2);
    f.clamp(0.0, 1.0)
}

fn sphere_at(to_c: Vec3, n: Vec3, r: f32) -> f32 {
    let d = to_c.length();
    if d <= r {
        return 1.0;
    }
    sphere_blocked(n.dot(to_c) / d, r / d)
}

/// `∫ cos ψ · max(0, A cos ψ + B sin ψ) dψ` over `ψ ∈ [−ψm, ψm]` (module docs).
fn band_slice(a: f32, b: f32, psi_m: f32) -> f32 {
    let delta = b.atan2(a);
    let lo = (-psi_m).max(delta - std::f32::consts::FRAC_PI_2);
    let hi = psi_m.min(delta + std::f32::consts::FRAC_PI_2);
    if hi <= lo {
        return 0.0;
    }
    let f = |q: f32| a * (0.5 * q + 0.25 * (2.0 * q).sin()) - 0.5 * b * q.cos() * q.cos();
    f(hi) - f(lo)
}

/// Blocked fraction (0 open, 1 fully blocked) of the cosine-weighted hemisphere around the unit
/// normal `n` at `p` for the capsule `a`–`b` of radius `r`, without the distance fade (module
/// docs; `forward_capsules.wgsl` `capsule_blocked`).
#[must_use]
pub fn capsule_blocked(p: Vec3, n: Vec3, a: Vec3, b: Vec3, r: f32) -> f32 {
    let ab = b - a;
    let len2 = ab.length_squared();
    let t = if len2 > 1e-12 {
        ((p - a).dot(ab) / len2).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let nearest = sphere_at(a + ab * t - p, n, r);
    let len = len2.sqrt();
    if len < 1e-6 {
        return nearest;
    }
    let u = ab / len;
    let s0 = (p - a).dot(u);
    let hv = a + u * s0 - p;
    let h = hv.length();
    if h <= r {
        return if (0.0..=len).contains(&s0) { 1.0 } else { nearest };
    }
    let eh = hv / h;
    let bn = n.dot(eh.cross(u));
    let pa = (-s0).atan2(h);
    let pb = (len - s0).atan2(h);
    let dphi = (pb - pa) / BAND_STEPS as f32;
    let mut band = 0.0f32;
    for k in 0..BAND_STEPS {
        let ph = pa + dphi * (k as f32 + 0.5);
        let w = eh * ph.cos() + u * ph.sin();
        let x = (r * ph.cos() / h).min(1.0);
        band += band_slice(n.dot(w), bn, x.asin());
    }
    band *= dphi / std::f32::consts::PI;
    let caps = 0.5 * (sphere_at(a - p, n, r) + sphere_at(b - p, n, r));
    (band + caps).max(nearest).clamp(0.0, 1.0)
}

/// The fade of a capsule's occlusion with the receiver's distance `d` from its segment (module
/// docs).
#[must_use]
pub fn distance_fade(d: f32, r: f32) -> f32 {
    let t =
        ((CAPSULE_CUTOFF_RADII * r - d) / ((CAPSULE_CUTOFF_RADII - CAPSULE_FULL_RADII) * r)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Visibility (1 = open) at `p` with normal `n` under every capsule of `characters`, with the
/// distance fade and `strength` (0..=1): what the forward passes multiply the indirect light by
/// (before the minimum with the screen-space AO).
#[must_use]
pub fn capsule_visibility(characters: &[CharacterCapsules], p: Vec3, n: Vec3, strength: f32) -> f32 {
    let mut vis = 1.0f32;
    for cap in characters.iter().flat_map(|c| &c.capsules) {
        let fade = distance_fade(cap.segment_distance(p), cap.radius);
        if fade > 0.0 {
            vis *= 1.0 - fade * capsule_blocked(p, n, cap.a, cap.b, cap.radius);
        }
    }
    1.0 - strength.clamp(0.0, 1.0) * (1.0 - vis)
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_scene::character_capsules::BodyCapsule;

    /// Small deterministic generator (SplitMix64).
    struct Rng(u64);

    impl Rng {
        fn next_f64(&mut self) -> f64 {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^= z >> 31;
            (z >> 11) as f64 / (1u64 << 53) as f64
        }
    }

    /// Whether the ray `o + s·d` (s ≥ 0, `d` unit) passes within `r` of the segment `a`–`b`.
    fn ray_hits_capsule(o: [f64; 3], d: [f64; 3], a: [f64; 3], b: [f64; 3], r: f64) -> bool {
        let sub = |x: [f64; 3], y: [f64; 3]| [x[0] - y[0], x[1] - y[1], x[2] - y[2]];
        let dot = |x: [f64; 3], y: [f64; 3]| x[0] * y[0] + x[1] * y[1] + x[2] * y[2];
        let v = sub(b, a);
        let w = sub(o, a);
        let (aa, bb, cc, dd, ee) = (dot(d, d), dot(d, v), dot(v, v), dot(d, w), dot(v, w));
        let mut cands: Vec<(f64, f64)> = Vec::with_capacity(4);
        let den = aa * cc - bb * bb;
        if den > 1e-14 {
            cands.push(((bb * ee - cc * dd) / den, (aa * ee - bb * dd) / den));
        }
        for t in [0.0, 1.0] {
            cands.push(((bb * t - dd) / aa, t));
        }
        if cc > 1e-14 {
            cands.push((0.0, ee / cc));
        }
        cands.into_iter().any(|(s, t)| {
            let s = s.max(0.0);
            let t = t.clamp(0.0, 1.0);
            let q = [
                o[0] + s * d[0] - (a[0] + t * v[0]),
                o[1] + s * d[1] - (a[1] + t * v[1]),
                o[2] + s * d[2] - (a[2] + t * v[2]),
            ];
            dot(q, q) <= r * r
        })
    }

    /// Cosine-weighted Monte Carlo estimate of the blocked fraction around +Y at the origin.
    fn integrated(a: Vec3, b: Vec3, r: f32, samples: u32, rng: &mut Rng) -> f64 {
        let (a, b) = (a.as_dvec3().to_array(), b.as_dvec3().to_array());
        let mut hit = 0u32;
        for _ in 0..samples {
            let (u1, u2) = (rng.next_f64(), rng.next_f64());
            let rr = u1.sqrt();
            let th = std::f64::consts::TAU * u2;
            let d = [rr * th.cos(), (1.0 - u1).sqrt(), rr * th.sin()];
            if ray_hits_capsule([0.0; 3], d, a, b, f64::from(r)) {
                hit += 1;
            }
        }
        f64::from(hit) / f64::from(samples)
    }

    /// Acceptance (ADR-11270): the per-capsule closed form against a numerically integrated
    /// hemisphere (1e5 cosine-weighted samples, fixed seed) for 20 fixed configurations (spheres,
    /// limbs beside, above and across the receiver, a capsule crossing the horizon); max abs error
    /// ≤ 0.02.
    #[test]
    fn capsule_occlusion_matches_closed_form() {
        let v = |x: f32, y: f32, z: f32| Vec3::new(x, y, z);
        let configs = [
            (v(0.0, 1.0, 0.0), v(0.0, 1.0, 0.0), 0.3),
            (v(0.5, 0.2, 0.0), v(0.5, 0.2, 0.0), 0.3),
            (v(1.0, 0.0, 0.0), v(1.0, 0.0, 0.0), 0.4),
            (v(0.6, -0.1, 0.0), v(0.6, -0.1, 0.0), 0.3),
            (v(0.0, 0.3, 0.0), v(0.0, 0.9, 0.0), 0.12),
            (v(0.2, 0.15, 0.0), v(0.2, 0.9, 0.0), 0.1),
            (v(-0.3, 0.4, 0.1), v(0.3, 0.4, 0.1), 0.08),
            (v(0.0, 0.15, -0.2), v(0.0, 0.15, 0.25), 0.1),
            (v(0.25, 0.1, 0.0), v(0.25, 0.55, 0.0), 0.06),
            (v(0.0, 0.95, 0.0), v(0.0, 1.4, 0.0), 0.16),
            (v(0.3, 0.05, 0.0), v(0.3, 0.5, 0.0), 0.07),
            (v(0.1, 0.08, -0.3), v(0.1, 0.08, 0.3), 0.07),
            (v(0.4, 0.6, 0.0), v(0.4, 1.2, 0.2), 0.15),
            (v(-0.2, 0.3, 0.2), v(0.4, 0.1, -0.1), 0.09),
            (v(0.0, 0.2, 0.0), v(0.0, 0.2, 0.0), 0.15),
            (v(0.5, 0.5, 0.5), v(-0.5, 0.5, -0.5), 0.1),
            (v(0.15, -0.05, 0.0), v(0.15, 0.4, 0.0), 0.1),
            (v(0.0, 0.12, 0.3), v(0.0, 0.6, 0.3), 0.08),
            (v(-0.05, 0.5, 0.0), v(0.05, 1.2, 0.0), 0.13),
            (v(0.8, 0.3, 0.0), v(0.8, 1.5, 0.0), 0.14),
        ];
        let mut rng = Rng(0x00c5_9c59);
        let mut worst = 0.0f64;
        for (i, (a, b, r)) in configs.into_iter().enumerate() {
            let reference = integrated(a, b, r, 100_000, &mut rng);
            let closed = f64::from(capsule_blocked(Vec3::ZERO, Vec3::Y, a, b, r));
            let err = (closed - reference).abs();
            eprintln!("config {i:2}: closed {closed:.4} integrated {reference:.4} err {err:.4}");
            worst = worst.max(err);
            assert!(
                err <= 0.02,
                "config {i}: closed form {closed} vs integrated {reference}"
            );
        }
        eprintln!("max abs error {worst:.4}");
    }

    /// A T-posed humanoid's 13 capsules (the GPU test's body), feet on the floor at the origin.
    fn t_pose() -> CharacterCapsules {
        let v = |x: f32, y: f32, z: f32| Vec3::new(x, y, z);
        let mut body = CharacterCapsules::default();
        for s in [1.0f32, -1.0] {
            let x = 0.1 * s;
            body.push(BodyCapsule::new(v(x, 0.05, 0.0), v(x, 0.05, -0.15), 0.045));
            body.push(BodyCapsule::new(v(x, 0.08, 0.0), v(x, 0.5, 0.0), 0.055));
            body.push(BodyCapsule::new(v(x, 0.5, 0.0), v(x, 0.95, 0.0), 0.08));
            body.push(BodyCapsule::new(
                v(0.2 * s, 1.45, 0.0),
                v(0.5 * s, 1.45, 0.0),
                0.05,
            ));
            body.push(BodyCapsule::new(
                v(0.5 * s, 1.45, 0.0),
                v(0.77 * s, 1.45, 0.0),
                0.04,
            ));
        }
        body.push(BodyCapsule::new(v(-0.1, 0.95, 0.0), v(0.1, 0.95, 0.0), 0.11));
        body.push(BodyCapsule::new(v(0.0, 1.05, 0.0), v(0.0, 1.5, 0.0), 0.15));
        body.push(BodyCapsule::new(v(0.0, 1.6, 0.0), v(0.0, 1.72, 0.0), 0.10));
        body
    }

    /// The shaded visibility (product of capsules, distance fade) against the traced union of the
    /// whole body (rays against every capsule at once, no product, no fade) over the floor disc
    /// under the feet: the darkening agrees within 20 %. The CPU stand-in for a path-traced
    /// reference without bounce light.
    #[test]
    fn capsule_set_matches_traced_union() {
        let body = t_pose();
        let mut rng = Rng(0x0005_eed5);
        let (radius, grid) = (0.2f32, 8);
        let (mut shaded, mut traced, mut n) = (0.0f64, 0.0f64, 0u32);
        for i in 0..grid {
            for j in 0..grid {
                let x = -radius + 2.0 * radius * (i as f32 + 0.5) / grid as f32;
                let z = -radius + 2.0 * radius * (j as f32 + 0.5) / grid as f32;
                if x * x + z * z > radius * radius {
                    continue;
                }
                let p = Vec3::new(x, 0.0, z - 0.05);
                shaded += f64::from(capsule_visibility(std::slice::from_ref(&body), p, Vec3::Y, 1.0));
                let o = p.as_dvec3().to_array();
                let rays = 4000u32;
                let mut hit = 0u32;
                for _ in 0..rays {
                    let (u1, u2) = (rng.next_f64(), rng.next_f64());
                    let rr = u1.sqrt();
                    let th = std::f64::consts::TAU * u2;
                    let d = [rr * th.cos(), (1.0 - u1).sqrt(), rr * th.sin()];
                    if body.capsules.iter().any(|c| {
                        ray_hits_capsule(
                            o,
                            d,
                            c.a.as_dvec3().to_array(),
                            c.b.as_dvec3().to_array(),
                            f64::from(c.radius),
                        )
                    }) {
                        hit += 1;
                    }
                }
                traced += 1.0 - f64::from(hit) / f64::from(rays);
                n += 1;
            }
        }
        let (shaded, traced) = (shaded / f64::from(n), traced / f64::from(n));
        let ratio = (1.0 - shaded) / (1.0 - traced);
        eprintln!(
            "foot disc visibility: shaded {shaded:.4}, traced union {traced:.4}, darkening ratio {ratio:.3}"
        );
        assert!((0.8..=1.2).contains(&ratio), "darkening ratio {ratio}");
    }

    #[test]
    fn a_sphere_is_the_exact_form_factor_and_symmetric_at_the_horizon() {
        // Wholly above: x²·cos θ.
        assert!((sphere_blocked(1.0, 0.5) - 0.25).abs() < 1e-6);
        // Centre on the horizon: half the sphere's disc is visible, the factor is continuous.
        let above = sphere_blocked(0.3001, 0.3);
        let at = sphere_blocked(0.2999, 0.3);
        assert!((above - at).abs() < 1e-3, "{above} vs {at}");
        assert_eq!(sphere_blocked(-0.31, 0.3), 0.0);
        assert_eq!(sphere_blocked(0.0, 1.0), 1.0);
    }

    #[test]
    fn far_capsules_fade_out_and_the_product_combines() {
        let body = CharacterCapsules {
            capsules: vec![BodyCapsule::new(
                Vec3::new(0.0, 0.1, 0.0),
                Vec3::new(0.0, 0.9, 0.0),
                0.1,
            )],
        };
        // Beside the capsule: occluded; far away: open exactly.
        let near = capsule_visibility(
            std::slice::from_ref(&body),
            Vec3::new(0.2, 0.0, 0.0),
            Vec3::Y,
            1.0,
        );
        assert!(near < 0.95, "{near}");
        let far = capsule_visibility(
            std::slice::from_ref(&body),
            Vec3::new(3.0, 0.0, 0.0),
            Vec3::Y,
            1.0,
        );
        assert_eq!(far, 1.0);
        // Strength 0 leaves the light alone; two bodies multiply.
        assert_eq!(
            capsule_visibility(
                std::slice::from_ref(&body),
                Vec3::new(0.2, 0.0, 0.0),
                Vec3::Y,
                0.0
            ),
            1.0
        );
        let two = capsule_visibility(&[body.clone(), body], Vec3::new(0.2, 0.0, 0.0), Vec3::Y, 1.0);
        assert!((two - near * near).abs() < 1e-6);
    }

    fn body_at(x: f32) -> CharacterCapsules {
        CharacterCapsules {
            capsules: (0..13)
                .map(|i| {
                    BodyCapsule::new(
                        Vec3::new(x, 0.1 * i as f32, 0.0),
                        Vec3::new(x, 0.1 * i as f32 + 0.2, 0.0),
                        0.08,
                    )
                })
                .collect(),
        }
    }

    #[test]
    fn pack_rows_is_zero_when_off_and_keeps_the_nearest() {
        let mut rows = CapsuleRows::default();
        let chars: Vec<_> = (0..20).map(|i| body_at(i as f32 * 3.0)).collect();
        let off = pack_rows(
            &CapsuleOcclusionSettings::default(),
            &chars,
            Vec3::ZERO,
            &mut rows,
        );
        assert!(!off.enabled && off.capsules == 0);
        assert_eq!(rows.head, [0.0; 4]);
        let on = CapsuleOcclusionSettings {
            enabled: true,
            ..Default::default()
        };
        let report = pack_rows(&on, &chars, Vec3::ZERO, &mut rows);
        // 40 m reaches 14 of the bodies (x ≤ 39 m); 13 capsules each.
        assert_eq!(report.characters, 14);
        assert_eq!(report.capsules, 14 * 13);
        assert_eq!(report.characters_dropped, 6);
        assert_eq!(rows.head[0] as usize, report.capsules);
        assert_eq!(rows.head[1] as usize, report.characters);
        // Nearest first.
        assert!(rows.chars[0][0].abs() < 1e-6);
        let far = CapsuleOcclusionSettings {
            enabled: true,
            max_distance: 1000.0,
            ..Default::default()
        };
        let report = pack_rows(&far, &chars, Vec3::ZERO, &mut rows);
        assert_eq!(report.characters, MAX_OCCLUSION_CHARACTERS);
        assert_eq!(report.capsules, MAX_OCCLUSION_CHARACTERS * 13);
        assert!(report.capsules <= MAX_OCCLUSION_CAPSULES);
    }

    fn capsule_block(source: &str) -> &str {
        let start = source.find("// BEGIN capsule visibility").unwrap_or(0);
        let end = source.find("// END capsule visibility").unwrap_or(source.len());
        &source[start..end]
    }

    #[test]
    fn capsule_visibility_wgsl_copies_match() {
        let lab = capsule_block(include_str!("../shaders/lab_forward.wgsl"));
        let lite = capsule_block(include_str!("../shaders/forward_mobile.wgsl"));
        assert!(lab.contains("fn capsule_visibility("), "the lab copy is missing");
        assert_eq!(
            lab, lite,
            "the capsule visibility loop drifted between the forward shaders"
        );
    }

    #[test]
    fn switching_capsule_occlusion_keeps_the_preset() {
        for preset in [
            crate::RenderProfilePreset::DesktopHigh,
            crate::RenderProfilePreset::MobileHigh,
            crate::RenderProfilePreset::MobileLow,
            crate::RenderProfilePreset::DesktopLow,
        ] {
            let mut settings = crate::RenderSettings::from_profile(preset);
            assert!(
                settings.profile.capsule_occlusion,
                "{preset:?} ships capsule occlusion"
            );
            settings.profile.capsule_occlusion = false;
            assert_eq!(
                settings.preset(),
                Some(preset),
                "turning it off moved {preset:?}'s tier"
            );
        }
    }

    #[test]
    fn wgsl_mirrors_the_cpu_constants() {
        let wgsl = include_str!("../shaders/forward_capsules.wgsl");
        assert!(wgsl.contains(&format!("const CAPSULE_BAND_STEPS: u32 = {BAND_STEPS}u;")));
        assert!(wgsl.contains(&format!(
            "const CAPSULE_FULL_RADII: f32 = {CAPSULE_FULL_RADII:.1};"
        )));
        assert!(wgsl.contains(&format!(
            "const CAPSULE_CUTOFF_RADII: f32 = {CAPSULE_CUTOFF_RADII:.1};"
        )));
        for file in [
            include_str!("../shaders/lab_forward.wgsl"),
            include_str!("../shaders/forward_mobile.wgsl"),
        ] {
            assert!(file.contains(&format!(
                "capsule_chars: array<vec4<f32>, {}>",
                2 * MAX_OCCLUSION_CHARACTERS
            )));
            assert!(file.contains(&format!(
                "capsules: array<vec4<f32>, {}>",
                2 * MAX_OCCLUSION_CAPSULES
            )));
        }
    }
}
