// SPDX-License-Identifier: MPL-2.0
//! Moment-based order-independent transparency (ADR-10993, `book/agents/oit.md`): the `moments`
//! mode of [`crate::RenderProfile::oit_mode`].
//!
//! Weighted blended transparency ([`crate::oit`]) gets the share of the background that shows
//! exactly, but its color of several different layers is a weighted average that leaks the back
//! layer's color. This mode follows Münstermann, Krumpen, Klein and Peters, "Moment-based
//! order-independent transparency" (Proc. ACM Comput. Graph. Interact. Tech. 1(1), 2018):
//!
//! 1. **Moments.** Every translucent fragment adds its optical depth `a = -ln(transmittance)` and
//!    the optical depth times the first four powers of its warped depth `z` to two 32-bit float
//!    targets: `b0 = Σ a` and `b_k = Σ a·z^k`. A colored pane's optical depth is per channel
//!    (phenomenological transparency, McGuire and Mara, IEEE TVCG 23(5), 2017): the targets also
//!    hold the per-channel totals, and the moments weigh each fragment by the mean of its three.
//! 2. **Shading.** Every fragment is shaded once and weighted by the transmittance in front of it,
//!    which the moments give: of all the distributions of optical depth over depth with these
//!    moments, the one with three points, one of them at the fragment's own depth, bounds the share
//!    that lies in front ([`fraction_in_front`]). An additive fragment (a particle, an additive
//!    material) carries no optical depth but is dimmed by what lies in front of it, as any other.
//!    A fragment whose transmittance in front is below [`EARLY_OUT_TRANSMITTANCE`] in every
//!    channel is not shaded at all (it is behind opaque smoke) and is counted.
//! 3. **Composite.** The image behind is multiplied by the exact total transmittance, per
//!    channel. The covered layers' light is normalized so that the share it takes is exactly what
//!    the layers took from the image, and the additive light is added on top.
//!
//! The reconstruction is our own derivation from the paper's equations (a Cholesky factorization of
//! the 3×3 Hankel matrix of the moments, the quadratic through the other two support points, their
//! weights from the Vandermonde system), not code from it. The same arithmetic is in
//! `shaders/oit_moments.wgsl`; the GPU passes are [`gpu`].
//!
//! [`composite_sorted`] is the reference: the fragments sorted far to near and blended one after
//! another. [`delta_e_2000`] measures how far an image is from it (Sharma, Wu and Dalal, "The
//! CIEDE2000 color-difference formula: implementation notes, supplementary test data, and
//! mathematical observations", Color Research & Application 30(1), 2005).

pub mod gpu;

/// Format of the moments target: `b1..b4`, the optical-depth-weighted powers of depth. Blending it
/// needs [`wgpu::Features::FLOAT32_BLENDABLE`] ([`moments_supported`]).
pub const MOMENTS_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba32Float;
/// Format of the optical depth target: the per-channel totals in red, green and blue and the
/// moments' weight `b0` in alpha. 32-bit so `b_k / b0` keeps the moments' precision.
pub const OPTICAL_DEPTH_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba32Float;
/// Format of the shading pass's three targets: the weighted light, the weighted share taken and the
/// additive light.
pub const SHADE_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;

/// How far the normalized moments move toward [`BIAS_MOMENTS`] before the reconstruction: keeps the
/// Hankel matrix positive definite in 32-bit floats when the fragments sit at one or two depths. The
/// paper biases the same way, with a value of this order for 32-bit power moments. Larger values
/// blur layers that lie close together in warped depth (ADR-10993).
pub const MOMENT_BIAS: f32 = 5.0e-7;
/// The moments of the uniform distribution on `[-1, 1]`: `b1..b4`, the bias's target, an interior
/// point of the moment space.
pub const BIAS_MOMENTS: [f32; 4] = [0.0, 1.0 / 3.0, 0.0, 1.0 / 5.0];
/// Which share of the support point at the fragment's own depth counts as in front of it: 0 is the
/// lower bound, 1 the upper bound. The paper's suggested value.
pub const OVERESTIMATION: f32 = 0.25;
/// A fragment whose transmittance in front is below this in every channel is not shaded: it adds
/// less than one 8-bit step.
pub const EARLY_OUT_TRANSMITTANCE: f32 = 1.0 / 255.0;
/// The smallest transmittance a fragment's optical depth is taken from: an opaque fragment adds
/// `-ln(1e-6) ≈ 13.8`.
pub const MIN_TRANSMITTANCE: f32 = 1.0e-6;
/// Below this total optical depth a pixel has nothing that absorbs, and everything in it shows at
/// full strength.
pub const MIN_OPTICAL_DEPTH: f32 = 1.0e-6;

/// The frame's depth warp: `shaders/lab_forward.wgsl`'s `OIT_WARP_NEAR` and `OIT_WARP_FAR`, in
/// meters. Layers nearer than `near` or farther than `far` share its end of the range.
pub const FRAME_WARP: DepthWarp = DepthWarp {
    near: 0.5,
    far: 250.0,
};

/// Which order-independent transparency a profile asks for ([`crate::RenderProfile::oit_mode`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum OitMode {
    /// Weighted blended ([`crate::oit`]): two half-float targets, on every device. The default.
    #[default]
    Weighted,
    /// Moment-based (this module): needs 32-bit float blending; a device without it runs
    /// [`OitMode::Weighted`].
    Moments,
}

impl OitMode {
    /// The protocol name: `weighted` or `moments`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Weighted => "weighted",
            Self::Moments => "moments",
        }
    }

    /// Parses a protocol name.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "weighted" => Some(Self::Weighted),
            "moments" => Some(Self::Moments),
            _ => None,
        }
    }
}

/// Whether a device with `features` can run [`OitMode::Moments`]: its targets blend 32-bit floats.
#[must_use]
pub fn moments_supported(features: wgpu::Features) -> bool {
    features.contains(wgpu::Features::FLOAT32_BLENDABLE)
}

/// Maps a distance from the eye to the moments' depth in `[-1, 1]`, logarithmically between `near`
/// and `far` (the paper warps depth the same way, so near layers keep resolution).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DepthWarp {
    /// Distance that maps to -1. Above 0.
    pub near: f32,
    /// Distance that maps to 1. Above `near`.
    pub far: f32,
}

impl DepthWarp {
    /// The warped depth of `distance`, clamped to `[-1, 1]`.
    #[must_use]
    pub fn warp(self, distance: f32) -> f32 {
        let near = self.near.max(1.0e-6);
        let far = self.far.max(near * 1.0001);
        let t = (distance.max(near).ln() - near.ln()) / (far.ln() - near.ln());
        (t * 2.0 - 1.0).clamp(-1.0, 1.0)
    }
}

/// One translucent fragment.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MomentFragment {
    /// Linear light of what covers: straight (not multiplied by `alpha`). For an additive
    /// fragment, the light it adds.
    pub color: [f32; 3],
    /// Coverage: the share of what is behind that the fragment's own light replaces.
    pub alpha: f32,
    /// Per-channel transmittance of the uncovered share: `[1; 3]` for a plain translucent surface,
    /// a colored pane's tint otherwise. What shows through is `(1 - alpha) · tint`.
    pub tint: [f32; 3],
    /// The fragment adds light and absorbs nothing.
    pub additive: bool,
    /// Distance from the eye.
    pub distance: f32,
}

impl MomentFragment {
    /// A plain translucent fragment: `color` over what is behind, at `alpha`.
    #[must_use]
    pub const fn over(color: [f32; 3], alpha: f32, distance: f32) -> Self {
        Self {
            color,
            alpha,
            tint: [1.0; 3],
            additive: false,
            distance,
        }
    }

    /// An additive fragment that adds `color`.
    #[must_use]
    pub const fn additive(color: [f32; 3], distance: f32) -> Self {
        Self {
            color,
            alpha: 0.0,
            tint: [1.0; 3],
            additive: true,
            distance,
        }
    }

    /// A colored pane that lets `tint` through and adds no light.
    #[must_use]
    pub const fn filter(tint: [f32; 3], distance: f32) -> Self {
        Self {
            color: [0.0; 3],
            alpha: 0.0,
            tint,
            additive: false,
            distance,
        }
    }

    /// Per-channel transmittance: what shows through the fragment. 1 for an additive fragment.
    #[must_use]
    pub fn transmittance(self) -> [f32; 3] {
        if self.additive {
            return [1.0; 3];
        }
        let open = 1.0 - self.alpha.clamp(0.0, 1.0);
        self.tint
            .map(|t| (open * t.clamp(0.0, 1.0)).max(MIN_TRANSMITTANCE))
    }

    /// Per-channel optical depth `-ln(transmittance)`.
    #[must_use]
    pub fn optical_depth(self) -> [f32; 3] {
        self.transmittance().map(|t| -t.ln())
    }
}

/// What the moments pass leaves in one pixel.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct MomentSums {
    /// `b0`: the sum of the fragments' mean optical depth (the moments' weight).
    pub b0: f32,
    /// `b1..b4`: the sum of the mean optical depth times the warped depth to the powers 1..4.
    pub moments: [f32; 4],
    /// The per-channel total optical depth: the image behind shows `exp(-total)`.
    pub total: [f32; 3],
}

impl MomentSums {
    /// Adds a fragment, as the additive blend of the moments pass does.
    pub fn add(&mut self, fragment: MomentFragment, warp: DepthWarp) {
        let depth = fragment.optical_depth();
        let mean = (depth[0] + depth[1] + depth[2]) / 3.0;
        let z = warp.warp(fragment.distance);
        let z2 = z * z;
        self.b0 += mean;
        for (sum, power) in self.moments.iter_mut().zip([z, z2, z2 * z, z2 * z2]) {
            *sum += mean * power;
        }
        for (sum, value) in self.total.iter_mut().zip(depth) {
            *sum += value;
        }
    }

    /// The sums over `fragments`.
    #[must_use]
    pub fn of(fragments: &[MomentFragment], warp: DepthWarp) -> Self {
        let mut sums = Self::default();
        for &fragment in fragments {
            sums.add(fragment, warp);
        }
        sums
    }

    /// Per-channel transmittance in front of warped depth `z`: the estimated share of the optical
    /// depth that lies in front ([`fraction_in_front`]) of each channel's total.
    #[must_use]
    pub fn transmittance_at(&self, z: f32) -> [f32; 3] {
        if self.b0 < MIN_OPTICAL_DEPTH {
            return [1.0; 3];
        }
        let share = fraction_in_front(self.moments.map(|b| b / self.b0), z);
        self.total.map(|total| (-share * total).exp())
    }
}

/// The share of a distribution on `[-1, 1]` with normalized power moments `moments` (`b1..b4`) that
/// lies in front of `z`, plus [`OVERESTIMATION`] of what lies at `z` itself, in `[0, 1]`.
///
/// The moments are first biased toward [`BIAS_MOMENTS`]. The distribution with these moments that
/// has three support points, one of them at `z`, then gives the bound: the other two points are the
/// roots of the polynomial `c0 + c1·x + c2·x²` whose coefficients solve `B c = (1, z, z²)`, `B` the
/// Hankel matrix of the moments, and each point's weight follows from the Vandermonde system of the
/// first three moments.
#[must_use]
pub fn fraction_in_front(moments: [f32; 4], z: f32) -> f32 {
    let [b1, b2, b3, b4] =
        std::array::from_fn(|k| moments[k] * (1.0 - MOMENT_BIAS) + BIAS_MOMENTS[k] * MOMENT_BIAS);
    // B = L D Lᵀ with L = [[1, 0, 0], [b1, 1, 0], [b2, l32, 1]], D = diag(1, d22, d33).
    let d22 = (b2 - b1 * b1).max(1.0e-12);
    let l32 = (b3 - b1 * b2) / d22;
    let d33 = (b4 - b2 * b2 - l32 * l32 * d22).max(1.0e-12);
    // L y = (1, z, z²), then D w = y, then Lᵀ c = w.
    let y1 = z - b1;
    let y2 = z * z - b2 - l32 * y1;
    let c2 = y2 / d33;
    let c1 = y1 / d22 - l32 * c2;
    let c0 = 1.0 - b1 * c1 - b2 * c2;
    // Points: z and the roots of c0 + c1 x + c2 x².
    let (z1, z2) = if c2.abs() > 1.0e-20 {
        let half_p = 0.5 * c1 / c2;
        let root = (half_p * half_p - c0 / c2).max(0.0).sqrt();
        (-half_p - root, -half_p + root)
    } else if c1.abs() > 1.0e-20 {
        // One root only: the other point is at infinity and carries no weight.
        (-c0 / c1, f32::INFINITY)
    } else {
        return OVERESTIMATION;
    };
    let weight = |k: f32, m: f32, n: f32| -> f32 {
        if !m.is_finite() {
            // The limit as m goes to infinity: (b1 - n) / (k - n).
            return (b1 - n) / (k - n);
        }
        if !n.is_finite() {
            return (b1 - m) / (k - m);
        }
        (m * n - b1 * (m + n) + b2) / ((k - m) * (k - n))
    };
    let w0 = weight(z, z1, z2);
    let w1 = if z1.is_finite() { weight(z1, z, z2) } else { 0.0 };
    let w2 = if z2.is_finite() { weight(z2, z, z1) } else { 0.0 };
    let mut share = OVERESTIMATION * w0;
    if z1 < z {
        share += w1;
    }
    if z2 < z {
        share += w2;
    }
    if share.is_finite() {
        share.clamp(0.0, 1.0)
    } else {
        OVERESTIMATION
    }
}

/// A moments composite: the color and how many fragments the early-out skipped.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MomentPixel {
    /// Linear color.
    pub color: [f32; 3],
    /// Fragments not shaded because the transmittance in front was below
    /// [`EARLY_OUT_TRANSMITTANCE`].
    pub skipped: u32,
}

/// The moments composite of `fragments` over `background`, in any order. `early_out` skips the
/// fragments behind opaque layers, as the GPU pass does.
#[must_use]
pub fn composite_moments(
    background: [f32; 3],
    fragments: &[MomentFragment],
    warp: DepthWarp,
    early_out: bool,
) -> MomentPixel {
    let sums = MomentSums::of(fragments, warp);
    let mut light = [0.0f32; 3];
    let mut taken = [0.0f32; 3];
    let mut added = [0.0f32; 3];
    let mut skipped = 0;
    for &fragment in fragments {
        let front = sums.transmittance_at(warp.warp(fragment.distance));
        if early_out && front.iter().all(|&t| t < EARLY_OUT_TRANSMITTANCE) {
            skipped += 1;
            continue;
        }
        let shaded = ShadeOut::of(fragment, front);
        for (sum, value) in light
            .iter_mut()
            .chain(&mut taken)
            .chain(&mut added)
            .zip(shaded.light.into_iter().chain(shaded.taken).chain(shaded.added))
        {
            *sum += value;
        }
    }
    MomentPixel {
        color: resolve(background, sums.total, light, taken, added),
        skipped,
    }
}

/// What one fragment adds in the shading pass.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ShadeOut {
    /// Its covered light times the transmittance in front.
    pub light: [f32; 3],
    /// What it takes from the light behind (`1 - transmittance`) times the transmittance in front.
    pub taken: [f32; 3],
    /// Its additive light times the transmittance in front.
    pub added: [f32; 3],
}

impl ShadeOut {
    /// What `fragment` adds when `front` lets through what is in front of it.
    #[must_use]
    pub fn of(fragment: MomentFragment, front: [f32; 3]) -> Self {
        if fragment.additive {
            return Self {
                light: [0.0; 3],
                taken: [0.0; 3],
                added: std::array::from_fn(|c| fragment.color[c].max(0.0) * front[c]),
            };
        }
        let alpha = fragment.alpha.clamp(0.0, 1.0);
        let through = fragment.transmittance();
        Self {
            light: std::array::from_fn(|c| fragment.color[c].max(0.0) * alpha * front[c]),
            taken: std::array::from_fn(|c| (1.0 - through[c]) * front[c]),
            added: [0.0; 3],
        }
    }
}

/// The composite's arithmetic: the background through the exact total transmittance, the covered
/// light scaled so that its share is exactly what the layers took, and the additive light.
#[must_use]
pub fn resolve(
    background: [f32; 3],
    total: [f32; 3],
    light: [f32; 3],
    taken: [f32; 3],
    added: [f32; 3],
) -> [f32; 3] {
    std::array::from_fn(|c| {
        let through = (-total[c]).exp();
        let scale = if taken[c] > 1.0e-7 {
            (1.0 - through) / taken[c]
        } else {
            0.0
        };
        light[c] * scale + added[c] + background[c] * through
    })
}

/// The reference: `fragments` sorted far to near and blended one after another over `background`.
#[must_use]
pub fn composite_sorted(background: [f32; 3], fragments: &[MomentFragment]) -> [f32; 3] {
    let mut ordered = fragments.to_vec();
    ordered.sort_by(|a, b| b.distance.total_cmp(&a.distance));
    let mut color = background;
    for fragment in ordered {
        if fragment.additive {
            for (c, add) in color.iter_mut().zip(fragment.color) {
                *c += add.max(0.0);
            }
            continue;
        }
        let alpha = fragment.alpha.clamp(0.0, 1.0);
        let through = fragment.transmittance();
        color = std::array::from_fn(|c| fragment.color[c].max(0.0) * alpha + color[c] * through[c]);
    }
    color
}

/// CIE L*a*b* (D65 white) of a linear sRGB color, each channel clamped to `[0, 1]`.
#[must_use]
pub fn linear_srgb_to_lab(rgb: [f32; 3]) -> [f64; 3] {
    let [r, g, b] = rgb.map(|c| f64::from(c.clamp(0.0, 1.0)));
    let x = 0.412_456_4 * r + 0.357_576_1 * g + 0.180_437_5 * b;
    let y = 0.212_672_9 * r + 0.715_152_2 * g + 0.072_175_0 * b;
    let z = 0.019_333_9 * r + 0.119_192_0 * g + 0.950_304_1 * b;
    let f = |t: f64| {
        let d = 6.0 / 29.0;
        if t > d * d * d {
            t.cbrt()
        } else {
            t / (3.0 * d * d) + 4.0 / 29.0
        }
    };
    let (fx, fy, fz) = (f(x / 0.950_47), f(y), f(z / 1.088_83));
    [116.0 * fy - 16.0, 500.0 * (fx - fy), 200.0 * (fy - fz)]
}

/// CIEDE2000 color difference of two L*a*b* colors (kL = kC = kH = 1).
#[must_use]
pub fn delta_e_2000(lab1: [f64; 3], lab2: [f64; 3]) -> f64 {
    let [l1, a1, b1] = lab1;
    let [l2, a2, b2] = lab2;
    let pow7 = |v: f64| v.powi(7);
    let c_mean = (a1.hypot(b1) + a2.hypot(b2)) / 2.0;
    let g = 0.5 * (1.0 - (pow7(c_mean) / (pow7(c_mean) + pow7(25.0))).sqrt());
    let (a1p, a2p) = ((1.0 + g) * a1, (1.0 + g) * a2);
    let (c1p, c2p) = (a1p.hypot(b1), a2p.hypot(b2));
    let hue = |b: f64, a: f64| {
        if b == 0.0 && a == 0.0 {
            0.0
        } else {
            b.atan2(a).to_degrees().rem_euclid(360.0)
        }
    };
    let (h1p, h2p) = (hue(b1, a1p), hue(b2, a2p));
    let dl = l2 - l1;
    let dc = c2p - c1p;
    let chroma_zero = c1p * c2p == 0.0;
    let dh_angle = if chroma_zero {
        0.0
    } else if (h2p - h1p).abs() <= 180.0 {
        h2p - h1p
    } else if h2p - h1p > 180.0 {
        h2p - h1p - 360.0
    } else {
        h2p - h1p + 360.0
    };
    let dh = 2.0 * (c1p * c2p).sqrt() * (dh_angle.to_radians() / 2.0).sin();
    let l_mean = (l1 + l2) / 2.0;
    let cp_mean = (c1p + c2p) / 2.0;
    let h_mean = if chroma_zero {
        h1p + h2p
    } else if (h1p - h2p).abs() <= 180.0 {
        (h1p + h2p) / 2.0
    } else if h1p + h2p < 360.0 {
        (h1p + h2p + 360.0) / 2.0
    } else {
        (h1p + h2p - 360.0) / 2.0
    };
    let t = 1.0 - 0.17 * (h_mean - 30.0).to_radians().cos()
        + 0.24 * (2.0 * h_mean).to_radians().cos()
        + 0.32 * (3.0 * h_mean + 6.0).to_radians().cos()
        - 0.20 * (4.0 * h_mean - 63.0).to_radians().cos();
    let d_theta = 30.0 * (-((h_mean - 275.0) / 25.0).powi(2)).exp();
    let rc = 2.0 * (pow7(cp_mean) / (pow7(cp_mean) + pow7(25.0))).sqrt();
    let sl = 1.0 + 0.015 * (l_mean - 50.0).powi(2) / (20.0 + (l_mean - 50.0).powi(2)).sqrt();
    let sc = 1.0 + 0.045 * cp_mean;
    let sh = 1.0 + 0.015 * cp_mean * t;
    let rt = -(2.0 * d_theta).to_radians().sin() * rc;
    let (tl, tc, th) = (dl / sl, dc / sc, dh / sh);
    (tl * tl + tc * tc + th * th + rt * tc * th).max(0.0).sqrt()
}

/// CIEDE2000 between two linear sRGB colors.
#[must_use]
pub fn delta_e_linear(a: [f32; 3], b: [f32; 3]) -> f64 {
    delta_e_2000(linear_srgb_to_lab(a), linear_srgb_to_lab(b))
}

#[cfg(test)]
mod tests {
    use super::*;

    const WARP: DepthWarp = DepthWarp { near: 0.5, far: 50.0 };

    fn close(a: [f32; 3], b: [f32; 3], tolerance: f32) -> bool {
        a.iter().zip(b).all(|(x, y)| (x - y).abs() <= tolerance)
    }

    /// The formula against Sharma, Wu and Dalal's published test pairs.
    #[test]
    fn ciede2000_matches_the_published_test_pairs() {
        let pairs = [
            ([50.0, 2.6772, -79.7751], [50.0, 0.0, -82.7485], 2.0425),
            ([50.0, 3.1571, -77.2803], [50.0, 0.0, -82.7485], 2.8615),
            ([50.0, 2.8361, -74.0200], [50.0, 0.0, -82.7485], 3.4412),
            ([50.0, -1.3802, -84.2814], [50.0, 0.0, -82.7485], 1.0),
            ([50.0, 0.0, 0.0], [50.0, -1.0, 2.0], 2.3669),
            ([50.0, 2.49, -0.001], [50.0, -2.49, 0.0009], 7.1792),
            ([60.2574, -34.0099, 36.2677], [60.4626, -34.1751, 39.4387], 1.2644),
            ([22.7233, 20.0904, -46.6940], [23.0331, 14.9730, -42.5619], 2.0373),
            ([2.0776, 0.0795, -1.1350], [0.9033, -0.0636, -0.5514], 0.9082),
        ];
        for (a, b, expected) in pairs {
            let got = delta_e_2000(a, b);
            assert!(
                (got - expected).abs() < 1.0e-4,
                "{a:?} {b:?}: {got} vs {expected}"
            );
        }
    }

    /// The warp is monotonic and spans [-1, 1].
    #[test]
    fn the_warp_spans_the_range_in_order() {
        assert_eq!(WARP.warp(0.1), -1.0);
        assert!((WARP.warp(0.5) + 1.0).abs() < 1.0e-6);
        assert!((WARP.warp(50.0) - 1.0).abs() < 1.0e-6);
        assert_eq!(WARP.warp(1.0e6), 1.0);
        let mut last = -2.0;
        for step in 1..100 {
            let z = WARP.warp(step as f32 * 0.5);
            assert!(z >= last, "{step}");
            last = z;
        }
    }

    /// One layer is exactly the "over" operator, whatever its depth and alpha.
    #[test]
    fn one_layer_is_exact() {
        for distance in [0.6, 3.0, 40.0] {
            for alpha in [0.05, 0.5, 0.95] {
                let layer = MomentFragment::over([0.9, 0.3, 0.6], alpha, distance);
                let got = composite_moments([0.2, 0.4, 0.1], &[layer], WARP, false).color;
                let want = composite_sorted([0.2, 0.4, 0.1], &[layer]);
                assert!(
                    close(got, want, 1.0e-4),
                    "{alpha} at {distance}: {got:?} vs {want:?}"
                );
            }
        }
    }

    /// The share of the background that shows is the exact product, per channel.
    #[test]
    fn the_background_shows_through_the_exact_product() {
        let layers = [
            MomentFragment::over([0.0; 3], 0.5, 2.0),
            MomentFragment::filter([1.0, 0.2, 0.2], 4.0),
            MomentFragment::over([0.0; 3], 0.25, 9.0),
        ];
        let got = composite_moments([1.0; 3], &layers, WARP, false).color;
        let want = [0.5 * 0.75, 0.5 * 0.2 * 0.75, 0.5 * 0.2 * 0.75];
        assert!(close(got, want, 1.0e-5), "{got:?}");
    }

    /// Additive light behind a pane is dimmed by it; in front of it, it is not.
    #[test]
    fn additive_light_is_dimmed_only_by_what_is_in_front() {
        let pane = MomentFragment::over([0.5; 3], 0.5, 3.0);
        let glow = [0.6, 0.3, 0.1];
        let base = composite_moments([0.0; 3], &[pane], WARP, false).color;
        let behind = composite_moments(
            [0.0; 3],
            &[MomentFragment::additive(glow, 6.0), pane],
            WARP,
            false,
        )
        .color;
        let front = composite_moments(
            [0.0; 3],
            &[pane, MomentFragment::additive(glow, 1.5)],
            WARP,
            false,
        )
        .color;
        for (((behind_c, front_c), base_c), glow_c) in behind.iter().zip(front).zip(base).zip(glow) {
            assert!(((behind_c - base_c) / glow_c - 0.5).abs() < 0.01, "{behind:?}");
            assert!(((front_c - base_c) / glow_c - 1.0).abs() < 0.01, "{front:?}");
        }
    }

    /// The reconstructed share in front is a CDF: 0 before every layer, near 1 after them all, and
    /// it does not fall with depth.
    #[test]
    fn the_share_in_front_rises_with_depth() {
        let layers = [
            MomentFragment::over([0.0; 3], 0.4, 2.0),
            MomentFragment::over([0.0; 3], 0.6, 5.0),
            MomentFragment::over([0.0; 3], 0.3, 12.0),
        ];
        let sums = MomentSums::of(&layers, WARP);
        let normalized = sums.moments.map(|b| b / sums.b0);
        assert!(fraction_in_front(normalized, -1.0) < 0.02);
        assert!(fraction_in_front(normalized, 1.0) > 0.98);
        let mut last = -1.0;
        for step in 0..=200 {
            let z = -1.0 + step as f32 / 100.0;
            let share = fraction_in_front(normalized, z);
            assert!(share + 1.0e-3 >= last, "{z}: {share} after {last}");
            last = share;
        }
    }

    /// The fragments behind an opaque wall are skipped, and the image does not change for it.
    #[test]
    fn the_early_out_skips_what_cannot_show() {
        let mut layers = vec![MomentFragment::over([0.3; 3], 0.999, 2.0)];
        for i in 0..20 {
            layers.push(MomentFragment::over([0.8, 0.2, 0.1], 0.3, 4.0 + i as f32));
        }
        let full = composite_moments([0.5; 3], &layers, WARP, false);
        let skipping = composite_moments([0.5; 3], &layers, WARP, true);
        assert_eq!(full.skipped, 0);
        assert!(skipping.skipped > 0, "{skipping:?}");
        assert!(delta_e_linear(full.color, skipping.color) < 1.0);
    }

    fn library(text: &str) -> &str {
        let start = text.find("// BEGIN oit moments library").expect("library start");
        let end = text.find("// END oit moments library").expect("library end");
        &text[start..end]
    }

    /// The forward variant and the passes share one text of the reconstruction, and its constants
    /// are this module's.
    #[test]
    fn the_moments_library_is_one_text() {
        let passes = library(include_str!("../shaders/oit_moments.wgsl"));
        let forward = library(include_str!("../shaders/lab_forward.wgsl"));
        assert_eq!(passes, forward);
        // Each shader constant beside the value it must equal.
        let pairs: [(&str, f32, f32); 6] = [
            ("const OIT_MOMENT_BIAS: f32 = 5.0e-7;", MOMENT_BIAS, 5.0e-7),
            ("const OIT_OVERESTIMATION: f32 = 0.25;", OVERESTIMATION, 0.25),
            (
                "const OIT_EARLY_OUT_TRANSMITTANCE: f32 = 1.0 / 255.0;",
                EARLY_OUT_TRANSMITTANCE,
                1.0 / 255.0,
            ),
            (
                "const OIT_MIN_TRANSMITTANCE: f32 = 1.0e-6;",
                MIN_TRANSMITTANCE,
                1.0e-6,
            ),
            (
                "const OIT_MIN_OPTICAL_DEPTH: f32 = 1.0e-6;",
                MIN_OPTICAL_DEPTH,
                1.0e-6,
            ),
            (
                "const OIT_BIAS_MOMENTS: vec4<f32> = vec4<f32>(0.0, 1.0 / 3.0, 0.0, 1.0 / 5.0);",
                BIAS_MOMENTS[1],
                1.0 / 3.0,
            ),
        ];
        for (line, value, expected) in pairs {
            assert!(passes.contains(line), "{line}");
            assert!((value - expected).abs() <= f32::EPSILON * expected, "{line}");
        }
        let forward_text = include_str!("../shaders/lab_forward.wgsl");
        assert!(forward_text.contains("const OIT_WARP_NEAR: f32 = 0.5;"));
        assert!(forward_text.contains("const OIT_WARP_FAR: f32 = 250.0;"));
        assert_eq!(
            FRAME_WARP,
            DepthWarp {
                near: 0.5,
                far: 250.0
            }
        );
    }

    /// Mode names round trip, and only 32-bit float blending enables moments.
    #[test]
    fn modes_parse_and_need_float32_blending() {
        for mode in [OitMode::Weighted, OitMode::Moments] {
            assert_eq!(OitMode::parse(mode.as_str()), Some(mode));
        }
        assert_eq!(OitMode::parse("sorted"), None);
        assert_eq!(OitMode::default(), OitMode::Weighted);
        assert!(!moments_supported(wgpu::Features::empty()));
        assert!(moments_supported(wgpu::Features::FLOAT32_BLENDABLE));
    }
}
