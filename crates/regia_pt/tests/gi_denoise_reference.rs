// SPDX-License-Identifier: MPL-2.0
//! The GI denoiser (ADR-864) on path-traced frames, scored against a converged trace.
//!
//! The synthetic scenarios of `regia_render/tests/gi_denoise.rs` have exact truths but
//! made-up noise. Here the noise is the path tracer's own: sixteen one-sample frames of the
//! Cornell box's indirect diffuse light (different seeds, pixel centres, so the guides are
//! exact), denoised with the first-hit albedo as the reflectance (divided out before the filter
//! and multiplied back after it, as Schied et al. do) and compared with a 512-sample trace of the
//! same view. The bounds are conservative (set before
//! the first GPU run); the test prints the measured values so they can be tightened.
//!
//! `path_traced_samples_retrace_with_the_previous_seed` covers the history confidence
//! (ADR-16976) for this signal: the tracer gives the same image for the same seed and scene, so
//! tracing the previous frame's seed in the current scene is the retrace. In a still room every
//! retraced sample equals the stored one; after the light dims they differ and the history is
//! dropped.

use std::sync::OnceLock;

use regia_pt::{PathTracer, PtImage, PtScene, PtSettings, scenes};
use regia_render::RenderDevice;
use regia_render::gi_denoise::confidence::{confidence_cells, retrace_pixel};
use regia_render::gi_denoise::{
    GiDenoiseInput, GiDenoiseSettings, GiDenoiser, GiRetraceSample, luminance, metrics,
};

const SIZE: u32 = 48;
const FRAMES: u32 = 16;

/// One frame's raw and denoised colors.
type RawAndDenoised = (Vec<[f32; 3]>, Vec<[f32; 3]>);

fn tracer() -> &'static PathTracer {
    static T: OnceLock<PathTracer> = OnceLock::new();
    T.get_or_init(|| {
        let device = RenderDevice::headless().expect("headless device");
        PathTracer::new(&device).expect("compile the path tracer")
    })
}

fn trace(spp: u32, seed: u32) -> PtImage {
    trace_scene(&scenes::cornell_box(SIZE, SIZE, true), spp, seed)
}

fn trace_scene(scene: &PtScene, spp: u32, seed: u32) -> PtImage {
    let settings = PtSettings {
        spp,
        max_bounces: 8,
        seed,
        rr_start: 3,
        jitter: false,
        samples_per_submit: 64,
        pick_light: Default::default(),
    };
    tracer().render(scene, &settings).expect("render")
}

#[test]
fn denoised_one_sample_frames_approach_the_converged_trace() {
    let reference = trace(512, 7);
    let n = (SIZE * SIZE) as usize;
    // Pixels with a surface whose albedo is not black (the light is emissive, albedo 0).
    let mask: Vec<bool> = reference
        .depth
        .iter()
        .zip(&reference.albedo)
        .map(|(z, a)| *z > 0.0 && regia_render::gi_denoise::luminance(*a) > 0.01)
        .collect();
    let mut denoiser = GiDenoiser::new(GiDenoiseSettings::default()).expect("denoiser");
    let motion = vec![[0.0f32; 2]; n];
    let mut sum = vec![[0.0f32; 3]; n];
    let mut previous: Option<RawAndDenoised> = None;
    let mut raw_flicker = 0.0f32;
    let mut flicker = 0.0f32;
    let mut pairs = 0u32;
    let mut last = None;
    for frame in 0..FRAMES {
        let image = trace(1, 100 + frame);
        let guide: Vec<[f32; 4]> = image
            .normal
            .iter()
            .zip(&image.depth)
            .map(|(nrm, z)| [nrm[0], nrm[1], nrm[2], *z])
            .collect();
        let input = GiDenoiseInput {
            width: SIZE,
            height: SIZE,
            noisy: &image.indirect_diffuse,
            guide: &guide,
            motion: &motion,
        };
        let filtered = denoiser
            .denoise_demodulated(&input, &image.albedo)
            .expect("denoise")
            .color;
        for (s, c) in sum.iter_mut().zip(&image.indirect_diffuse) {
            for (a, b) in s.iter_mut().zip(c) {
                *a += b;
            }
        }
        if frame >= FRAMES / 2
            && let Some((prev_raw, prev_out)) = previous.as_ref()
        {
            raw_flicker += metrics::temporal_flicker(prev_raw, &image.indirect_diffuse, &motion, &mask, SIZE)
                .expect("raw flicker");
            flicker += metrics::temporal_flicker(prev_out, &filtered, &motion, &mask, SIZE).expect("flicker");
            pairs += 1;
        }
        previous = Some((image.indirect_diffuse.clone(), filtered.clone()));
        last = Some((image, filtered));
    }
    let (image, filtered) = last.expect("frames ran");
    let average: Vec<[f32; 3]> = sum.iter().map(|s| s.map(|v| v / FRAMES as f32)).collect();
    let truth = &reference.indirect_diffuse;
    let raw = metrics::relative_rmse(&image.indirect_diffuse, truth, &mask).expect("raw");
    let averaged = metrics::relative_rmse(&average, truth, &mask).expect("average");
    let denoised = metrics::relative_rmse(&filtered, truth, &mask).expect("denoised");
    let bias = metrics::mean_bias(&filtered, truth, &mask).expect("bias");
    let raw_flicker = raw_flicker / pairs as f32;
    let flicker = flicker / pairs as f32;
    eprintln!(
        "gi_denoise on the path-traced Cornell box ({SIZE}x{SIZE}, {FRAMES} frames of 1 spp vs 512 spp): \
         rel rmse raw {raw:.4}, {FRAMES}-frame average {averaged:.4}, denoised {denoised:.4}; bias {bias:+.4}; \
         flicker raw {raw_flicker:.4}, denoised {flicker:.4}"
    );
    assert!(denoised < 0.5 * raw, "denoised {denoised} vs one sample {raw}");
    assert!(
        denoised < averaged,
        "denoised {denoised} should beat a plain {FRAMES}-sample average {averaged}"
    );
    // The luminance weight trims the bright tail of the noise, so the filter darkens a little
    // (-1.4 % on the synthetic scenes); the path tracer's tail is longer.
    assert!(bias.abs() < 0.2, "bias {bias}");
    assert!(
        flicker < 0.25 * raw_flicker,
        "flicker {flicker} vs raw {raw_flicker}"
    );
}

/// The Cornell box with its light at `scale` of the standard radiance.
fn room(scale: f32) -> PtScene {
    let mut scene = scenes::cornell_box(SIZE, SIZE, true);
    for material in &mut scene.materials {
        material.emissive = material.emissive.map(|e| e * scale);
    }
    scene
}

/// One retraced sample per confidence cell: `stored` is the previous frame's image, `retraced`
/// the previous frame's seed traced in the current scene.
fn retrace_samples(stored: &PtImage, retraced: &PtImage, frame: u32, divisor: u32) -> Vec<GiRetraceSample> {
    let (cols, rows) = confidence_cells(SIZE, SIZE, divisor);
    let mut samples = Vec::with_capacity((cols * rows) as usize);
    for cy in 0..rows {
        for cx in 0..cols {
            let pixel = retrace_pixel([cx, cy], frame, divisor, SIZE, SIZE);
            let i = (pixel[1] * SIZE + pixel[0]) as usize;
            samples.push(GiRetraceSample {
                pixel,
                stored: luminance(stored.indirect_diffuse[i]),
                retraced: luminance(retraced.indirect_diffuse[i]),
            });
        }
    }
    samples
}

#[test]
fn path_traced_samples_retrace_with_the_previous_seed() {
    const STILL_FRAMES: u32 = 8;
    const DIM: f32 = 0.25;
    let n = (SIZE * SIZE) as usize;
    let motion = vec![[0.0f32; 2]; n];
    let plain = GiDenoiseSettings::default();
    let confident = GiDenoiseSettings {
        confidence: true,
        ..GiDenoiseSettings::default()
    };
    let divisor = confident.confidence_divisor;
    let mut base = GiDenoiser::new(plain).expect("denoiser");
    let mut with = GiDenoiser::new(confident).expect("denoiser");
    let (bright, dim) = (room(1.0), room(DIM));
    let mut previous: Option<PtImage> = None;
    let mut unequal = 0usize;
    let mut total = 0usize;
    let mut still_confidence = Vec::new();
    let mut outputs = None;
    for frame in 0..=STILL_FRAMES {
        // The light dims on the last frame.
        let scene = if frame < STILL_FRAMES { &bright } else { &dim };
        let image = trace_scene(scene, 1, 100 + frame);
        let guide: Vec<[f32; 4]> = image
            .normal
            .iter()
            .zip(&image.depth)
            .map(|(nrm, z)| [nrm[0], nrm[1], nrm[2], *z])
            .collect();
        let input = GiDenoiseInput {
            width: SIZE,
            height: SIZE,
            noisy: &image.indirect_diffuse,
            guide: &guide,
            motion: &motion,
        };
        let plain_out = base
            .denoise_demodulated(&input, &image.albedo)
            .expect("denoise")
            .color;
        let out = match previous.as_ref() {
            Some(stored) => {
                let retraced = trace_scene(scene, 1, 100 + frame - 1);
                let samples = retrace_samples(stored, &retraced, frame, divisor);
                if frame < STILL_FRAMES {
                    total += samples.len();
                    unequal += samples
                        .iter()
                        .filter(|s| (s.retraced - s.stored).abs() > 0.01 * s.retraced.max(s.stored))
                        .count();
                }
                with.denoise_retraced(&input, Some(&image.albedo), &samples)
            }
            None => with.denoise_demodulated(&input, &image.albedo),
        }
        .expect("denoise")
        .color;
        let mean = with.confidence().map(|c| c.mean());
        if frame < STILL_FRAMES {
            if let Some(mean) = mean {
                still_confidence.push(mean);
            }
            // Full confidence leaves the history as long as it was.
            let worst = out
                .iter()
                .zip(&plain_out)
                .flat_map(|(a, b)| a.iter().zip(b).map(|(x, y)| (x - y).abs() / y.abs().max(1e-3)))
                .fold(0.0f32, f32::max);
            assert!(
                worst < 1e-3,
                "frame {frame}: full confidence moved the output by {worst}"
            );
            previous = Some(image);
        } else {
            outputs = Some((
                image,
                plain_out,
                out,
                mean.expect("a confidence after the light dims"),
            ));
        }
    }
    assert!(
        total > 0 && unequal * 100 <= total,
        "{unequal} of {total} unchanged samples differ"
    );
    assert_eq!(still_confidence.len(), (STILL_FRAMES - 1) as usize);
    for mean in &still_confidence {
        assert!(*mean >= 0.98, "still room: mean confidence {mean}");
    }
    let (image, plain_out, out, dim_confidence) = outputs.expect("the dim frame ran");
    let reference = trace_scene(&dim, 256, 7);
    let mask: Vec<bool> = reference
        .depth
        .iter()
        .zip(&reference.albedo)
        .map(|(z, a)| *z > 0.0 && luminance(*a) > 0.01)
        .collect();
    let truth = &reference.indirect_diffuse;
    let raw = metrics::relative_rmse(&image.indirect_diffuse, truth, &mask).expect("raw");
    let base_error = metrics::relative_rmse(&plain_out, truth, &mask).expect("base");
    let error = metrics::relative_rmse(&out, truth, &mask).expect("confident");
    eprintln!(
        "history confidence on the path-traced Cornell box: {unequal} of {total} still samples differ; \
         light to {DIM}: mean confidence {dim_confidence:.3}, rel rmse on the dim frame raw {raw:.4}, \
         color-based {base_error:.4}, with retraced samples {error:.4}"
    );
    assert!(
        dim_confidence < 0.5,
        "the dimmed light left the confidence at {dim_confidence}"
    );
    assert!(
        error <= base_error * 1.02,
        "the retraced samples made the dim frame worse: {error} vs {base_error}"
    );
}
