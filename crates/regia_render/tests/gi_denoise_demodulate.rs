// SPDX-License-Identifier: MPL-2.0
//! Reflectance demodulation of the GI denoiser (ADR-16883, `book/agents/gi-denoise.md`): a signal
//! that already holds the surface color is divided by it before the filter and multiplied after, so
//! texture keeps its contrast, and a signal without surface color is filtered exactly as before.
//! CPU reference only: no GPU, no wall clock.

use regia_render::gi_denoise::demodulate::{REFLECTANCE_FLOOR, demodulate, remodulate, specular_reflectance};
use regia_render::gi_denoise::scenario::{GiScenario, GiScenarioKind};
use regia_render::gi_denoise::{
    GiDenoise, GiDenoiseError, GiDenoiseInput, GiDenoiseSettings, GiDenoiser, luminance,
};

const W: u32 = 64;
const H: u32 = 64;
const N: usize = (W * H) as usize;

/// A repeatable hash of three integers to `[0, 1)` (SplitMix64's finalizer).
fn unit(x: u64, y: u64, t: u64) -> f32 {
    let mut z = x
        .wrapping_mul(0x9E37_79B9_7F4A_7C15)
        .wrapping_add(y.wrapping_mul(0xBF58_476D_1CE4_E5B9))
        .wrapping_add(t.wrapping_mul(0x94D0_49BB_1331_11EB));
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    (z >> 40) as f32 / (1u64 << 24) as f32
}

/// Two-pixel checker of a dark and a light warm paint.
fn checker() -> Vec<[f32; 3]> {
    (0..N)
        .map(|i| {
            let (x, y) = (i as u32 % W, i as u32 / W);
            if (x / 2 + y / 2).is_multiple_of(2) {
                [0.72, 0.60, 0.48]
            } else {
                [0.36, 0.30, 0.24]
            }
        })
        .collect()
}

/// `(light - dark) / (light + dark)` of the mean luminance over the two checker colors.
fn contrast(image: &[[f32; 3]], albedo: &[[f32; 3]]) -> f64 {
    let mean = |light: bool| {
        let picked: Vec<f64> = image
            .iter()
            .zip(albedo)
            .filter(|(_, a)| (a[0] > 0.5) == light)
            .map(|(c, _)| f64::from(luminance(*c)))
            .collect();
        picked.iter().sum::<f64>() / picked.len() as f64
    };
    let (light, dark) = (mean(true), mean(false));
    (light - dark) / (light + dark)
}

#[test]
fn gi_denoise_keeps_texture_contrast() {
    let albedo = checker();
    let guide = vec![[0.0, 0.0, 1.0, 10.0]; N];
    let motion = vec![[0.0; 2]; N];
    let mut plain = GiDenoiser::new(GiDenoiseSettings::default()).expect("denoiser");
    let mut demodulated = plain.clone();
    let (mut blurred, mut kept, mut noise) = (Vec::new(), Vec::new(), 0.0f64);
    for t in 0..16u64 {
        // Constant light with one exponentially distributed sample per pixel, the noise of a
        // single diffuse ray, on a textured surface.
        let noisy: Vec<[f32; 3]> = (0..N)
            .map(|i| {
                let e = -(1.0 - unit(i as u64 % u64::from(W), i as u64 / u64::from(W), t)).ln();
                albedo[i].map(|a| a * e)
            })
            .collect();
        let input = GiDenoiseInput {
            width: W,
            height: H,
            noisy: &noisy,
            guide: &guide,
            motion: &motion,
        };
        blurred = plain.denoise(&input).expect("plain frame").color;
        kept = demodulated
            .denoise_demodulated(&input, &albedo)
            .expect("demodulated frame")
            .color;
        noise = noisy
            .iter()
            .zip(&albedo)
            .map(|(c, a)| (f64::from(luminance(*c) / luminance(*a)) - 1.0).powi(2))
            .sum::<f64>()
            / N as f64;
    }
    let truth = contrast(&albedo, &albedo);
    let without = contrast(&blurred, &albedo) / truth;
    let with = contrast(&kept, &albedo) / truth;
    println!("checker contrast kept: {without:.4} without demodulation, {with:.4} with");
    // The case is only a test while the plain filter blurs it.
    assert!(
        without < 0.95,
        "the undivided signal kept {without} of its contrast"
    );
    assert!((0.95..=1.05).contains(&with), "kept {with} of the contrast");
    // The contrast is not kept by leaving the noise in.
    let left = kept
        .iter()
        .zip(&albedo)
        .map(|(c, a)| (f64::from(luminance(*c) / luminance(*a)) - 1.0).powi(2))
        .sum::<f64>()
        / N as f64;
    println!("light noise: mean square error {noise:.4} in, {left:.4} out");
    assert!(left < 0.05 * noise, "noise {noise} -> {left}");
}

#[test]
fn gi_denoise_demodulate_round_trip() {
    let gold = [1.0, 0.71, 0.29];
    let cases: [(&str, [f32; 3]); 7] = [
        ("black", [0.0; 3]),
        ("white", [1.0; 3]),
        ("saturated red", [0.8, 0.0, 0.0]),
        // A metal has no diffuse color; its reflection is divided by the specular term.
        ("metal, diffuse", [0.0; 3]),
        ("metal, reflection", specular_reflectance(gold, 0.3, 1.0)),
        ("metal, grazing", specular_reflectance(gold, 0.3, 0.0)),
        ("dielectric, grazing", specular_reflectance([0.04; 3], 0.05, 0.0)),
    ];
    let guide = vec![[0.0, 0.0, 1.0, 10.0]; N];
    let motion = vec![[0.0; 2]; N];
    let light = [3.0, 2.0, 0.5];
    for (name, reflectance) in cases {
        assert!(
            reflectance
                .iter()
                .all(|r| r.is_finite() && (0.0..=1.01).contains(r)),
            "{name}: {reflectance:?}"
        );
        // Light the surface reflects, and light the reflectance cannot explain (an emissive
        // texel, a filtered albedo): both come back.
        for signal in [[0, 1, 2].map(|k| light[k] * reflectance[k]), [40.0, 0.25, 1000.0]] {
            let back = remodulate(demodulate(signal, reflectance), reflectance);
            let noisy = vec![signal; N];
            let reflectances = vec![reflectance; N];
            let input = GiDenoiseInput {
                width: W,
                height: H,
                noisy: &noisy,
                guide: &guide,
                motion: &motion,
            };
            let mut denoiser = GiDenoiser::new(GiDenoiseSettings::default()).expect("denoiser");
            let mut out = Vec::new();
            for _ in 0..4 {
                out = denoiser
                    .denoise_demodulated(&input, &reflectances)
                    .expect("frame")
                    .color;
            }
            for got in std::iter::once(&back).chain(&out) {
                for (g, s) in got.iter().zip(signal) {
                    assert!(
                        g.is_finite() && (g - s).abs() <= 2e-5 * s,
                        "{name}: {signal:?} came back as {got:?}"
                    );
                }
            }
        }
    }
    // A reflectance that is not a number counts as black.
    let back = remodulate(
        demodulate([1.0; 3], [f32::NAN, f32::INFINITY, -1.0]),
        [f32::NAN, f32::INFINITY, -1.0],
    );
    assert!(back.iter().all(|v| (v - 1.0).abs() < 1e-5), "{back:?}");
    const { assert!(REFLECTANCE_FLOOR > 0.0) };
}

#[test]
fn gi_denoise_irradiance_inputs_unchanged() {
    // A signal without surface color takes the path that never divides: a denoiser that never saw a
    // reflectance and one that goes back to plain input after one agree bit for bit on every
    // scenario.
    for kind in GiScenarioKind::ALL {
        let scenario = GiScenario {
            frames: 6,
            warmup: 1,
            step_frame: 3,
            ..GiScenario::new(kind)
        };
        let mut plain = GiDenoiser::new(GiDenoiseSettings::default()).expect("denoiser");
        let mut used = plain.clone();
        let first = scenario.frame(0);
        let ones = vec![[0.5; 3]; first.input().noisy.len()];
        used.denoise_demodulated(&first.input(), &ones)
            .expect("demodulated frame");
        for t in 0..scenario.frames {
            let frame = scenario.frame(t);
            let a = plain.denoise(&frame.input()).expect("frame");
            // Changing the mode drops the history of the other signal without a reset.
            let b = used.denoise(&frame.input()).expect("frame");
            let bits = |v: &[[f32; 3]]| -> Vec<u32> { v.iter().flatten().map(|f| f.to_bits()).collect() };
            assert_eq!(bits(&a.color), bits(&b.color), "{kind:?} frame {t}");
            assert_eq!(a, b, "{kind:?} frame {t}");
        }
    }
}

#[test]
fn a_reflectance_of_the_wrong_size_is_refused_and_keeps_the_history() {
    let guide = vec![[0.0, 0.0, 1.0, 10.0]; N];
    let motion = vec![[0.0; 2]; N];
    let noisy = vec![[1.0; 3]; N];
    let input = GiDenoiseInput {
        width: W,
        height: H,
        noisy: &noisy,
        guide: &guide,
        motion: &motion,
    };
    let mut denoiser = GiDenoiser::new(GiDenoiseSettings::default()).expect("denoiser");
    let albedo = vec![[0.5; 3]; N];
    denoiser.denoise_demodulated(&input, &albedo).expect("frame");
    let err = denoiser
        .denoise_demodulated(&input, &albedo[1..])
        .expect_err("one pixel short");
    assert_eq!(err.code(), "gi_denoise_size_mismatch");
    assert!(
        matches!(err, GiDenoiseError::SizeMismatch { buffer: "reflectance", got, .. } if got == N - 1),
        "{err}"
    );
    let next = denoiser
        .denoise_demodulated_frame(&input, &albedo)
        .expect("frame");
    assert!(next.history_len.iter().all(|n| *n == 2.0));
}
