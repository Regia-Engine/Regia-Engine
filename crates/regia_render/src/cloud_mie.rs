// SPDX-License-Identifier: MPL-2.0
//! The approximate Mie phase function for water droplets (Jendersie & d'Eon 2023).
//!
//! Water droplets scatter visible light by Mie scattering: a narrow bright peak around the sun
//! (the "silver lining") and a broad back-scatter side (the "glory"), with almost nothing at
//! 90°. The full Mie series is too costly to evaluate per march step or per scatter event, so the
//! renderer uses the closed-form approximation of Jendersie & d'Eon, "An Approximate Mie
//! Scattering Function for Fog and Cloud Rendering" (SIGGRAPH 2023): a Henyey–Greenstein lobe for
//! the forward peak blended with a Draine lobe for the back-scatter side, four parameters fitted
//! to the droplet diameter (5–50 µm). The paper reports it within about 5 % of the true Mie curve
//! over that range.
//!
//! This is the CPU reference for the WGSL in `clouds.wgsl` (raster march) and `pt.wgsl` (path
//! tracer), and the one definition both sample from. The Draine phase (Draine, "Scattering by
//! Interstellar Dust Grains. I. Optical and Ultraviolet", ApJ 598, 2003) is a Henyey–Greenstein
//! lobe times a `(1 + alpha cos²θ)` factor that lifts the forward and backward directions at the
//! expense of the sides; with `alpha = 0` it is exactly Henyey–Greenstein.

/// The default cloud droplet diameter in micrometres. Typical cumulus droplets run 10–30 µm; 20 µm
/// is a representative mean, sits in the middle of the paper's 5–50 µm fit range, and gives an
/// asymmetry close to the 0.85 the march previously hard-coded.
pub const CLOUD_DROPLET_DIAMETER_UM: f32 = 20.0;

/// Henyey–Greenstein phase function, per steradian, at the scattering-angle cosine `cos_t`
/// (`cos_t = dot(in, out)` of the propagation directions). Integrates to 1 over the sphere.
pub fn hg(cos_t: f32, g: f32) -> f32 {
    let g2 = g * g;
    let denom = 1.0 + g2 - 2.0 * g * cos_t;
    let denom = if denom > 1e-4 { denom } else { 1e-4 };
    (1.0 - g2) / (4.0 * std::f32::consts::PI * denom * denom.sqrt())
}

/// Draine's phase function (Draine 2003), per steradian: a Henyey–Greenstein lobe of asymmetry
/// `g` times a `(1 + alpha cos²θ)` factor, normalised so it integrates to 1. With `alpha = 0` it
/// is Henyey–Greenstein. `alpha > 0` lifts the forward and backward directions and suppresses the
/// sides, the shape of the rainbow and glory.
pub fn draine(cos_t: f32, g: f32, alpha: f32) -> f32 {
    let g2 = g * g;
    let denom = 1.0 + g2 - 2.0 * g * cos_t;
    let denom = if denom > 1e-4 { denom } else { 1e-4 };
    let base = (1.0 - g2) / (4.0 * std::f32::consts::PI * denom * denom.sqrt());
    let norm = 1.0 + alpha * (1.0 + 2.0 * g2) / 3.0;
    base * (1.0 + alpha * cos_t * cos_t) / norm
}

/// The four parameters of the approximate Mie phase function, fitted to the droplet diameter by
/// Jendersie & d'Eon (2023).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CloudMiePhase {
    /// Asymmetry of the forward Henyey–Greenstein lobe `g_hg` (the silver lining).
    pub g_hg: f32,
    /// Asymmetry of the Draine lobe `g_draine` (the broader rainbow/glory side).
    pub g_draine: f32,
    /// Strength `alpha` of the Draine `(1 + alpha cos²θ)` factor.
    pub alpha: f32,
    /// Weight `w_draine` of the Draine lobe (`1 − w_draine` weights the Henyey–Greenstein lobe).
    pub w_draine: f32,
}

impl CloudMiePhase {
    /// The fit's four numbers for a droplet `diameter_um` micrometres across, clamped to the
    /// paper's 5–50 µm range. Larger droplets scatter more forward, so `g_hg` and the mean
    /// scattering cosine both rise with diameter. A non-finite diameter falls back to the default.
    pub fn for_droplet(diameter_um: f32) -> Self {
        let d = if diameter_um.is_finite() {
            diameter_um.clamp(5.0, 50.0)
        } else {
            CLOUD_DROPLET_DIAMETER_UM
        };
        Self {
            g_hg: (-0.0990567 / (d - 1.67154)).exp(),
            g_draine: (-2.20679 / (d + 3.91029) - 0.428934).exp(),
            alpha: (3.62489 - 8.29288 / (d + 5.52825)).exp(),
            w_draine: (-0.599085 / (d - 0.641583) - 0.665888).exp(),
        }
    }

    /// The phase at the scattering-angle cosine `cos_t`, per steradian, integrating to 1.
    pub fn eval(&self, cos_t: f32) -> f32 {
        (1.0 - self.w_draine) * hg(cos_t, self.g_hg)
            + self.w_draine * draine(cos_t, self.g_draine, self.alpha)
    }

    /// The mean scattering cosine (the phase's asymmetry `g`). The forward lobe contributes
    /// `g_hg`; the Draine lobe contributes its own mean, `(g + alpha·g·(3 + 2g²)/5) /
    /// (1 + alpha·(1 + 2g²)/3)`, from the first and third moments of Henyey–Greenstein.
    pub fn mean_cosine(&self) -> f32 {
        let g = self.g_draine;
        let g2 = g * g;
        let mean_draine =
            (g + self.alpha * g * (3.0 + 2.0 * g2) / 5.0) / (1.0 + self.alpha * (1.0 + 2.0 * g2) / 3.0);
        (1.0 - self.w_draine) * self.g_hg + self.w_draine * mean_draine
    }
}

/// A scattering-angle cosine drawn exactly from `phase`'s density, so a scatter event's value
/// over its probability is 1. The lobe is chosen by `w_draine`; the Henyey–Greenstein lobe is
/// sampled by inversion, and the Draine lobe by drawing from Henyey–Greenstein(`g_draine`) and
/// accepting with the `(1 + alpha cos²θ)` factor (about six draws in ten kept). `rng` yields
/// uniform `[0, 1)`.
pub fn sample_cosine<R: FnMut() -> f32>(phase: &CloudMiePhase, rng: &mut R) -> f32 {
    if rng() < phase.w_draine {
        // Rejection-sample the Draine lobe from a Henyey–Greenstein envelope.
        loop {
            let cos_t = sample_hg(phase.g_draine, rng);
            if rng() * (1.0 + phase.alpha) < 1.0 + phase.alpha * cos_t * cos_t {
                return cos_t;
            }
        }
    }
    sample_hg(phase.g_hg, rng)
}

/// A cosine drawn from Henyey–Greenstein with asymmetry `g` by inverting its cumulative
/// distribution. `u` is uniform `[0, 1)`.
pub fn sample_hg<R: FnMut() -> f32>(g: f32, rng: &mut R) -> f32 {
    if g.abs() < 1e-3 {
        return 1.0 - 2.0 * rng();
    }
    let u = rng();
    let s = (1.0 - g * g) / (1.0 - g + 2.0 * g * u);
    ((1.0 + g * g - s * s) / (2.0 * g)).clamp(-1.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A small deterministic linear-congruential generator, uniform in `[0, 1)`. Not for
    /// production use; it only drives the sampling-distribution tests.
    struct Lcg(u64);

    impl Lcg {
        fn next(&mut self) -> f32 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((self.0 >> 33) as f32) / (1u64 << 31) as f32
        }
    }

    /// The phase's marginal probability density over the scattering cosine `mu`: `2π p(mu)`, since
    /// the phase is per steradian and the azimuth integrates out to `2π`. It integrates to 1 over
    /// `[-1, 1]`.
    fn marginal(phase: &CloudMiePhase, mu: f32) -> f32 {
        2.0 * std::f32::consts::PI * phase.eval(mu)
    }

    /// Composite Simpson over `[lo, hi]` with `n` (even) intervals.
    fn simpson<F: Fn(f32) -> f32>(f: F, lo: f32, hi: f32, n: usize) -> f32 {
        let n = n.max(2);
        let h = (hi - lo) / n as f32;
        let mut sum = f(lo) + f(hi);
        for i in 1..n {
            let mu = lo + h * i as f32;
            let w = if i % 2 == 0 { 2.0 } else { 4.0 };
            sum += w * f(mu);
        }
        sum * h / 3.0
    }

    /// Simpson intervals, enough to resolve the `TRACTABLE` phase's forward lobe (the fit's own
    /// forward lobe has `g_hg` near 0.99, a near-delta no uniform grid holds to `1e-3`, so the
    /// normalization and exact-sampling properties are checked on this phase; the same code path
    /// serves the fit, whose normalization then follows from `hg` and `draine` each being 1).
    const N: usize = 20_000;

    /// A phase with lobes broad enough to integrate numerically to `1e-3`: the blend, its
    /// normalization and its sampler are what the tests exercise.
    const TRACTABLE: CloudMiePhase = CloudMiePhase {
        g_hg: 0.8,
        g_draine: 0.5,
        alpha: 10.0,
        w_draine: 0.4,
    };

    /// Henyey–Greenstein integrates to 1 over the sphere.
    #[test]
    fn hg_integrates_to_one() {
        for g in [0.3, 0.8, 0.9] {
            let integral = simpson(|m| 2.0 * std::f32::consts::PI * hg(m, g), -1.0, 1.0, N);
            assert!((integral - 1.0).abs() < 1e-3, "g {g}: integral {integral}");
        }
    }

    /// Draine's phase integrates to 1 over the sphere for any `alpha` (the `(1 + alpha cos²)`
    /// factor is normalised out by `1 + alpha(1 + 2g²)/3`).
    #[test]
    fn draine_integrates_to_one() {
        for alpha in [0.0, 5.0, 20.0] {
            let integral = simpson(
                |m| 2.0 * std::f32::consts::PI * draine(m, 0.5, alpha),
                -1.0,
                1.0,
                N,
            );
            assert!(
                (integral - 1.0).abs() < 1e-3,
                "alpha {alpha}: integral {integral}"
            );
        }
    }

    /// The blended phase integrates to 1 over the sphere.
    #[test]
    fn phase_integrates_to_one() {
        let integral = simpson(|m| marginal(&TRACTABLE, m), -1.0, 1.0, N);
        assert!((integral - 1.0).abs() < 1e-3, "integral {integral}");
    }

    /// The fit's mean cosine matches the physical Mie asymmetry for 10 and 20 µm droplets (about
    /// 0.86 and 0.88), and the closed form agrees with a numeric first moment.
    #[test]
    fn mean_cosine_matches_the_fit() {
        assert!((CloudMiePhase::for_droplet(10.0).mean_cosine() - 0.864).abs() < 1e-3);
        assert!((CloudMiePhase::for_droplet(20.0).mean_cosine() - 0.879).abs() < 1e-3);
        // The closed form against a numeric first moment on the tractable phase.
        let num = simpson(|m| m * marginal(&TRACTABLE, m), -1.0, 1.0, N);
        let den = simpson(|m| marginal(&TRACTABLE, m), -1.0, 1.0, N);
        let numeric = num / den;
        assert!(
            (numeric - TRACTABLE.mean_cosine()).abs() < 1e-3,
            "numeric {numeric} vs analytic {}",
            TRACTABLE.mean_cosine()
        );
    }

    /// The exact sampler's output follows the phase: a chi-square over a 25-bin histogram of the
    /// scattering cosine. The count per bin must track the phase's integral over that bin.
    #[test]
    fn sampler_follows_the_phase() {
        let phase = &TRACTABLE;
        let bins = 25usize;
        let draws = 1_000_000usize;
        let mut counts = vec![0usize; bins];
        let mut lcg = Lcg(0x9e3779b97f4a7c15);
        let mut rng = || lcg.next();
        for _ in 0..draws {
            let mu = sample_cosine(phase, &mut rng);
            let idx = (((mu + 1.0) * 0.5).clamp(0.0, 0.999999) * bins as f32) as usize;
            counts[idx] += 1;
        }
        // Expected count per bin: the marginal pdf integrated over the bin, times the draws. The
        // fine Simpson is accumulated straight into the bins in one pass.
        let h = 2.0 / N as f32;
        let mut bin_sum = vec![0.0f32; bins];
        for i in 0..=N {
            let mu = -1.0 + 2.0 * (i as f32) / (N as f32);
            let w = if i == 0 || i == N {
                1.0
            } else if i % 2 == 0 {
                2.0
            } else {
                4.0
            };
            let idx = (((mu + 1.0) * 0.5).clamp(0.0, 0.999999) * bins as f32) as usize;
            bin_sum[idx] += w * marginal(phase, mu);
        }
        let mut chi2 = 0.0;
        for b in 0..bins {
            let expected = bin_sum[b] * h / 3.0 * draws as f32;
            let diff = counts[b] as f32 - expected;
            chi2 += diff * diff / expected.max(1.0);
        }
        // 24 degrees of freedom; a correct sampler stays well under the 99 % critical value.
        assert!(
            chi2 < 45.0,
            "chi-square {chi2} too high: the sampler does not follow the phase"
        );
    }
}
