// SPDX-License-Identifier: MPL-2.0
//! The GPU GI denoiser against the CPU reference (ADR-864).
//!
//! Both run every regression scenario frame by frame from the same input; the GPU output must
//! stay within a small tolerance of the CPU's (the drivers' `exp` and `pow` are not
//! bit-exact, and the history carries the difference forward), its history lengths must match
//! exactly, and its scores against the ground truth must match the CPU's. Skips without a GPU
//! adapter. The demodulating mode and the debug grid are held to the same tolerances, and the
//! history confidence from retraced samples (ADR-16976) to 1/255 per cell.
//!
//! Anti-lag is a threshold test on per-square statistics, and GPU division and square root
//! are not correctly rounded: on noisy input a square sitting exactly at the threshold could
//! decide differently on the two sides. The scenario comparisons therefore run with anti-lag
//! off; `gpu_anti_lag_matches_on_a_clean_light_step` checks it where the decision has a wide
//! margin.

use regia_render::RenderDevice;
use regia_render::gi_denoise::confidence::{
    MAX_CONFIDENCE_DIVISOR, MAX_CONFIDENCE_PASSES, MIN_CONFIDENCE_DIVISOR,
};
use regia_render::gi_denoise::scenario::{GiScenario, GiScenarioKind, run_scenario, run_scenario_gpu};
use regia_render::gi_denoise::{
    GiDenoiseGpu, GiDenoiseGrid, GiDenoiseInput, GiDenoiseSettings, GiDenoiser, GiRetraceSample, luminance,
    metrics,
};

fn device() -> Option<RenderDevice> {
    match RenderDevice::shared_headless() {
        Ok(device) => Some(device),
        Err(err) => {
            eprintln!("skipping: no GPU adapter (lavapipe) available: {err}");
            None
        }
    }
}

/// Mean and largest per-pixel luminance difference, relative to the CPU frame's mean.
fn difference(cpu: &[[f32; 3]], gpu: &[[f32; 3]]) -> (f32, f32) {
    let mean = cpu.iter().map(|c| f64::from(luminance(*c))).sum::<f64>() / cpu.len() as f64;
    let mut sum = 0.0f64;
    let mut max = 0.0f64;
    for (a, b) in cpu.iter().zip(gpu) {
        let d = f64::from((luminance(*a) - luminance(*b)).abs());
        sum += d;
        max = max.max(d);
    }
    let scale = mean.max(1e-6);
    ((sum / cpu.len() as f64 / scale) as f32, (max / scale) as f32)
}

fn compare(kind: GiScenarioKind, settings: &GiDenoiseSettings, frames: u32, device: &RenderDevice) {
    let scenario = GiScenario {
        frames,
        warmup: 1,
        step_frame: frames / 2,
        ..GiScenario::new(kind)
    };
    let mut cpu = GiDenoiser::new(settings.clone()).expect("cpu denoiser");
    let mut gpu = GiDenoiseGpu::new(device, settings.clone()).expect("gpu denoiser");
    for t in 0..scenario.frames {
        let f = scenario.frame(t);
        let a = cpu.denoise(&f.input()).expect("cpu frame");
        let b = gpu.denoise(&f.input()).expect("gpu frame");
        assert_eq!(a.color.len(), b.color.len());
        for (i, (la, lb)) in a.history_len.iter().zip(&b.history_len).enumerate() {
            assert!(
                (la - lb).abs() < 1e-4,
                "{} frame {t} pixel {i}: history {la} vs {lb}",
                kind.name()
            );
        }
        let (mean, max) = difference(&a.color, &b.color);
        assert!(
            mean < 1e-3 && max < 2e-2,
            "{} frame {t}: GPU differs from the CPU reference by {mean} mean, {max} max",
            kind.name()
        );
        let ra = metrics::relative_rmse(&a.color, &f.truth, &f.surface).expect("cpu score");
        let rb = metrics::relative_rmse(&b.color, &f.truth, &f.surface).expect("gpu score");
        assert!(
            (ra - rb).abs() <= 0.01 * ra.max(0.01),
            "{} frame {t}: rmse {ra} vs {rb}",
            kind.name()
        );
    }
    assert_eq!(gpu.frames(), u64::from(scenario.frames));
}

fn no_antilag() -> GiDenoiseSettings {
    GiDenoiseSettings {
        antilag_sigma: 0.0,
        ..GiDenoiseSettings::default()
    }
}

#[test]
fn gpu_matches_the_cpu_reference_on_every_scenario() {
    let Some(device) = device() else { return };
    for kind in GiScenarioKind::ALL {
        compare(kind, &no_antilag(), 24, &device);
    }
}

#[test]
fn gpu_anti_lag_matches_on_a_clean_light_step() {
    let Some(device) = device() else { return };
    let (w, h) = (24u32, 20u32);
    let n = (w * h) as usize;
    let guide = vec![[0.0f32, 0.0, 1.0, 10.0]; n];
    let motion = vec![[0.0f32; 2]; n];
    let dim = vec![[1.0f32; 3]; n];
    let bright = vec![[4.0f32; 3]; n];
    let mut cpu = GiDenoiser::new(GiDenoiseSettings::default()).expect("cpu denoiser");
    let mut gpu = GiDenoiseGpu::new(&device, GiDenoiseSettings::default()).expect("gpu denoiser");
    for frame in 0..16 {
        let noisy = if frame < 10 { &dim } else { &bright };
        let input = GiDenoiseInput {
            width: w,
            height: h,
            noisy,
            guide: &guide,
            motion: &motion,
        };
        let a = cpu.denoise(&input).expect("cpu frame");
        let b = gpu.denoise(&input).expect("gpu frame");
        for (i, ((ca, cb), (la, lb))) in a
            .color
            .iter()
            .zip(&b.color)
            .zip(a.history_len.iter().zip(&b.history_len))
            .enumerate()
        {
            assert!(
                (ca[0] - cb[0]).abs() < 1e-3 * ca[0].max(1.0),
                "frame {frame} pixel {i}: {ca:?} vs {cb:?}"
            );
            assert!(
                (la - lb).abs() < 1e-3,
                "frame {frame} pixel {i}: history {la} vs {lb}"
            );
        }
        if frame == 10 {
            // The step frame: both blend the new light in at 3/4 (1 -> 3.25).
            assert!((b.color[0][0] - 3.25).abs() < 1e-2, "{:?}", b.color[0]);
        }
    }
}

#[test]
fn gpu_matches_with_feedback_and_without_the_spatial_passes() {
    let Some(device) = device() else { return };
    let feedback = GiDenoiseSettings {
        history_from_first_pass: true,
        ..no_antilag()
    };
    compare(GiScenarioKind::Disocclusion, &feedback, 16, &device);
    let temporal_only = GiDenoiseSettings {
        atrous_iterations: 0,
        ..no_antilag()
    };
    compare(GiScenarioKind::Pan, &temporal_only, 16, &device);
    let even = GiDenoiseSettings {
        atrous_iterations: 4,
        ..no_antilag()
    };
    compare(GiScenarioKind::Static, &even, 12, &device);
}

#[test]
fn gpu_reset_resize_and_bad_input() {
    let Some(device) = device() else { return };
    let mut gpu = GiDenoiseGpu::new(&device, GiDenoiseSettings::default()).expect("gpu denoiser");
    let scenario = GiScenario::new(GiScenarioKind::Static);
    for t in 0..3 {
        gpu.denoise(&scenario.frame(t).input()).expect("frame");
    }
    gpu.reset();
    let out = gpu.denoise(&scenario.frame(3).input()).expect("after the cut");
    assert!(
        out.history_len.iter().all(|l| *l == 1.0),
        "a cut restarts every history"
    );

    // A resize drops the history too.
    let small = GiScenario {
        width: 32,
        height: 24,
        ..GiScenario::new(GiScenarioKind::Static)
    };
    let out = gpu.denoise(&small.frame(0).input()).expect("resized");
    assert_eq!(out.color.len(), 32 * 24);
    assert!(out.history_len.iter().all(|l| *l == 1.0));

    // NaN, infinity and negative input never reach the output.
    let f = small.frame(1);
    let mut noisy = f.noisy.clone();
    noisy[5] = [f32::NAN, f32::INFINITY, -1.0];
    noisy[40] = [f32::NEG_INFINITY; 3];
    let input = GiDenoiseInput {
        noisy: &noisy,
        ..f.input()
    };
    let out = gpu.denoise(&input).expect("frame with bad values");
    assert!(out.color.iter().flatten().all(|v| v.is_finite() && *v >= 0.0));

    let short = GiDenoiseInput {
        motion: &f.motion[..10],
        ..f.input()
    };
    let err = gpu.denoise(&short).expect_err("short buffer");
    assert_eq!(err.code(), "gi_denoise_size_mismatch");
}

#[test]
fn gpu_scenario_scores_match_the_cpu_scores() {
    let Some(device) = device() else { return };
    for kind in GiScenarioKind::ALL {
        let scenario = GiScenario {
            frames: 32,
            step_frame: 24,
            ..GiScenario::new(kind)
        };
        let cpu = run_scenario(&scenario, &no_antilag()).expect("cpu run");
        let gpu = run_scenario_gpu(&scenario, &no_antilag(), &device).expect("gpu run");
        let close = |a: f32, b: f32| (a - b).abs() <= 0.02 * a.abs().max(b.abs()) + 1e-4;
        assert!(
            close(cpu.rel_rmse, gpu.rel_rmse),
            "{}: {cpu:?} vs {gpu:?}",
            kind.name()
        );
        assert!(
            close(cpu.flicker, gpu.flicker),
            "{}: {cpu:?} vs {gpu:?}",
            kind.name()
        );
        assert!(close(cpu.bias, gpu.bias), "{}: {cpu:?} vs {gpu:?}", kind.name());
        assert_eq!(cpu.lag_frames, gpu.lag_frames, "{}", kind.name());
        if let (Some(a), Some(b)) = (cpu.edge_leak, gpu.edge_leak) {
            assert!((a - b).abs() < 1e-3, "{}: leak {a} vs {b}", kind.name());
        }
    }
}

/// A reflectance per pixel: a checker of a bright and a dark color, with a column of black and one of
/// colored metal.
fn textured(width: u32, height: u32) -> Vec<[f32; 3]> {
    (0..width * height)
        .map(|i| {
            let (x, y) = (i % width, i / width);
            match x {
                5 => [0.0; 3],
                9 => [1.0, 0.71, 0.29],
                _ if (x / 3 + y / 3).is_multiple_of(2) => [0.8, 0.6, 0.4],
                _ => [0.05, 0.1, 0.2],
            }
        })
        .collect()
}

#[test]
fn gi_denoise_gpu_matches_cpu() {
    let Some(device) = device() else { return };
    for (kind, iterations, first_pass) in [
        (GiScenarioKind::Static, 5, false),
        (GiScenarioKind::Pan, 4, false),
        (GiScenarioKind::Disocclusion, 5, true),
        (GiScenarioKind::MovingShadow, 0, false),
    ] {
        let settings = GiDenoiseSettings {
            atrous_iterations: iterations,
            history_from_first_pass: first_pass,
            ..no_antilag()
        };
        let scenario = GiScenario {
            frames: 12,
            warmup: 1,
            step_frame: 6,
            ..GiScenario::new(kind)
        };
        let reflectance = textured(scenario.width, scenario.height);
        let mut cpu = GiDenoiser::new(settings.clone()).expect("cpu denoiser");
        let mut gpu = GiDenoiseGpu::new(&device, settings.clone()).expect("gpu denoiser");
        for t in 0..scenario.frames {
            let frame = scenario.frame(t);
            let noisy: Vec<[f32; 3]> = frame
                .noisy
                .iter()
                .zip(&reflectance)
                .map(|(c, r)| [c[0] * r[0], c[1] * r[1], c[2] * r[2]])
                .collect();
            let input = GiDenoiseInput {
                noisy: &noisy,
                ..frame.input()
            };
            let name = format!("{} frame {t}", kind.name());
            let (a, stages) = cpu.denoise_stages(&input, Some(&reflectance)).expect("cpu frame");
            // The grid only reads the stages: the frames with it match the reference as well.
            let (b, drawn) = if t % 2 == 1 {
                let (b, grid) = gpu
                    .denoise_with_grid(&input, Some(&reflectance))
                    .expect("gpu frame with the grid");
                (b, Some(grid))
            } else {
                let b = gpu.denoise_demodulated(&input, &reflectance).expect("gpu frame");
                (b, None)
            };
            for (i, (la, lb)) in a.history_len.iter().zip(&b.history_len).enumerate() {
                assert!((la - lb).abs() < 1e-4, "{name} pixel {i}: history {la} vs {lb}");
            }
            let (mean, max) = difference(&a.color, &b.color);
            assert!(mean < 1e-3 && max < 2e-2, "{name}: {mean} mean, {max} max");
            let Some(drawn) = drawn else { continue };
            let expected = stages.grid(&settings);
            assert_eq!((drawn.width, drawn.height), (expected.width, expected.height));
            assert_eq!(drawn.tiles, expected.tiles, "{name}");
            for tile in &expected.tiles {
                let read = |grid: &GiDenoiseGrid| -> Vec<[f32; 3]> {
                    (0..tile.height)
                        .flat_map(|y| (0..tile.width).map(move |x| (x, y)))
                        .map(|(x, y)| grid.pixels[((tile.y + y) * grid.width + tile.x + x) as usize].rgb)
                        .collect()
                };
                let (mean, max) = difference(&read(&expected), &read(&drawn));
                assert!(
                    mean < 2e-3 && max < 2e-2,
                    "{name} tile {}: {mean} mean, {max} max",
                    tile.label
                );
            }
            for (a, b) in expected.pixels.iter().zip(&drawn.pixels) {
                assert_eq!(a.light, b.light, "{name}");
            }
        }
    }
}

#[test]
fn a_change_of_mode_restarts_the_gpu_history() {
    let Some(device) = device() else { return };
    let mut gpu = GiDenoiseGpu::new(&device, no_antilag()).expect("gpu denoiser");
    let scenario = GiScenario::new(GiScenarioKind::Static);
    let reflectance = textured(scenario.width, scenario.height);
    for t in 0..3 {
        gpu.denoise(&scenario.frame(t).input()).expect("plain frame");
    }
    let out = gpu
        .denoise_demodulated(&scenario.frame(3).input(), &reflectance)
        .expect("demodulated frame");
    assert!(out.history_len.iter().all(|l| *l <= 1.0));
    let err = gpu
        .denoise_demodulated(&scenario.frame(4).input(), &reflectance[1..])
        .expect_err("a reflectance of the wrong size");
    assert_eq!(err.code(), "gi_denoise_size_mismatch");
}

/// Runs one scenario through both denoisers with retraced samples and holds the GPU confidence
/// to 1/255 of the CPU's in every cell of every frame; returns the lowest confidence seen.
fn compare_confidence(
    kind: GiScenarioKind,
    settings: &GiDenoiseSettings,
    drop_every_other: bool,
    device: &RenderDevice,
) -> f32 {
    let scenario = GiScenario {
        frames: 20,
        warmup: 1,
        step_frame: 10,
        ..GiScenario::new(kind)
    };
    let mut cpu = GiDenoiser::new(settings.clone()).expect("cpu denoiser");
    let mut gpu = GiDenoiseGpu::new(device, settings.clone()).expect("gpu denoiser");
    let mut lowest = 1.0f32;
    for t in 0..scenario.frames {
        let f = scenario.frame(t);
        let mut retrace = scenario.retrace(t, settings.confidence_divisor);
        if drop_every_other {
            for (k, sample) in retrace.iter_mut().enumerate() {
                if (k as u32 + t) % 2 == 1 {
                    *sample = GiRetraceSample::NONE;
                }
            }
        }
        let a = cpu
            .denoise_retraced(&f.input(), None, &retrace)
            .expect("cpu frame");
        let b = gpu
            .denoise_retraced(&f.input(), None, &retrace)
            .expect("gpu frame");
        let expected = cpu.confidence().cloned();
        let drawn = gpu.read_confidence().expect("gpu confidence");
        match (expected, drawn) {
            (None, None) => assert_eq!(t, 0, "{}: only the first frame has no history", kind.name()),
            (Some(expected), Some(drawn)) => {
                assert_eq!(
                    (
                        expected.cols,
                        expected.rows,
                        expected.divisor,
                        expected.width,
                        expected.height
                    ),
                    (drawn.cols, drawn.rows, drawn.divisor, drawn.width, drawn.height),
                    "{} frame {t}",
                    kind.name()
                );
                assert_eq!(expected.retraces, drawn.retraces, "{} frame {t}", kind.name());
                assert_eq!(expected.cells.len(), drawn.cells.len());
                for (k, (ca, cb)) in expected.cells.iter().zip(&drawn.cells).enumerate() {
                    assert!(
                        (ca - cb).abs() <= 1.0 / 255.0,
                        "{} frame {t} cell {k}: confidence {ca} on the CPU, {cb} on the GPU",
                        kind.name()
                    );
                    lowest = lowest.min(*cb);
                }
            }
            (expected, drawn) => panic!(
                "{} frame {t}: CPU confidence {:?}, GPU confidence {:?}",
                kind.name(),
                expected.map(|c| c.mean()),
                drawn.map(|c| c.mean())
            ),
        }
        let (mean, max) = difference(&a.color, &b.color);
        assert!(
            mean < 2e-3 && max < 5e-2,
            "{} frame {t}: GPU differs from the CPU reference by {mean} mean, {max} max",
            kind.name()
        );
    }
    lowest
}

#[test]
fn cpu_and_gpu_confidence_agree() {
    let Some(device) = device() else { return };
    let mut lowest = 1.0f32;
    for kind in GiScenarioKind::ALL {
        for (divisor, passes) in [
            (5, GiDenoiseSettings::default().confidence_passes),
            (5, 5),
            (3, 1),
            (8, 0),
            (MIN_CONFIDENCE_DIVISOR, MAX_CONFIDENCE_PASSES),
            (MAX_CONFIDENCE_DIVISOR, MAX_CONFIDENCE_PASSES),
        ] {
            let settings = GiDenoiseSettings {
                confidence: true,
                confidence_divisor: divisor,
                confidence_passes: passes,
                ..no_antilag()
            };
            lowest = lowest.min(compare_confidence(kind, &settings, false, &device));
        }
        // Every other cell without a sample: those take their neighbors' difference on both sides.
        let settings = GiDenoiseSettings {
            confidence: true,
            ..no_antilag()
        };
        lowest = lowest.min(compare_confidence(kind, &settings, true, &device));
    }
    // The grid includes frames where the light changes: the comparison is not of all-ones.
    assert!(
        lowest < 0.5,
        "no scenario frame lost confidence (lowest {lowest})"
    );
}

/// A single changed sample at the last pixel must reach the opposite corner of a 5×5
/// stencil across a workgroup boundary, even on a slope. Depth, normal and sky still stop it.
#[test]
fn confidence_crosses_a_partial_tile_only_on_the_same_plane() {
    let Some(device) = device() else { return };
    let scenario = GiScenario {
        width: 43,
        height: 47,
        ..GiScenario::new(GiScenarioKind::Static)
    };
    let mut frame = scenario.frame(0);
    for (i, guide) in frame.guide.iter_mut().enumerate() {
        let (x, y) = (i % 43, i / 43);
        let depth = 32.0 - 0.375 * y as f32;
        *guide = if x < 25 {
            [1.0, 0.0, 0.0, depth]
        } else if y < 30 {
            [0.0, 1.0, 0.0, depth + 24.0]
        } else if (x / 5, y / 5) == (7, 7) {
            [0.0; 4]
        } else {
            [0.0, 1.0, 0.0, depth]
        };
    }
    let mut samples = vec![GiRetraceSample::NONE; 9 * 10];
    samples[9 * 9 + 8] = GiRetraceSample::new([42, 46], [1.0; 3], [0.25; 3]);
    for passes in [1, 2, MAX_CONFIDENCE_PASSES] {
        let settings = GiDenoiseSettings {
            confidence: true,
            confidence_passes: passes,
            confidence_sensitivity: 1.0,
            ..no_antilag()
        };
        let mut cpu = GiDenoiser::new(settings.clone()).expect("cpu denoiser");
        let mut gpu = GiDenoiseGpu::new(&device, settings).expect("gpu denoiser");
        for _ in 0..2 {
            cpu.denoise_retraced(&frame.input(), None, &samples)
                .expect("cpu frame");
            gpu.denoise_retraced(&frame.input(), None, &samples)
                .expect("gpu frame");
        }
        let reference = cpu.confidence().expect("second frame");
        let result = gpu.read_confidence().expect("readback").expect("second frame");
        assert_eq!((result.cols, result.rows, result.retraces), (9, 10, 1));
        assert_eq!(result.cells.len(), reference.cells.len());
        assert!(result.cells[7 * 9 + 6] < 1.0);
        for (i, (&actual, &expected)) in result.cells.iter().zip(&reference.cells).enumerate() {
            assert!(
                (actual - expected).abs() <= 1.0 / 255.0,
                "cell {i}, {passes} passes"
            );
            if i % 9 < 5 || i / 9 < 6 || i == 7 * 9 + 7 {
                assert_eq!(actual, 1.0, "leak at {i} after {passes} passes");
            }
        }
    }
}

#[test]
fn the_confidence_tile_matches_the_cpu_grid() {
    let Some(device) = device() else { return };
    let settings = GiDenoiseSettings {
        confidence: true,
        ..no_antilag()
    };
    let scenario = GiScenario {
        frames: 14,
        warmup: 1,
        step_frame: 8,
        ..GiScenario::new(GiScenarioKind::LightStep)
    };
    let mut cpu = GiDenoiser::new(settings.clone()).expect("cpu denoiser");
    let mut gpu = GiDenoiseGpu::new(&device, settings.clone()).expect("gpu denoiser");
    let mut reddest = 0.0f32;
    for t in 0..scenario.frames {
        let f = scenario.frame(t);
        let retrace = scenario.retrace(t, settings.confidence_divisor);
        let (_, stages) = cpu
            .denoise_retraced_stages(&f.input(), None, &retrace)
            .expect("cpu frame");
        let (_, drawn) = gpu
            .denoise_retraced_with_grid(&f.input(), None, &retrace)
            .expect("gpu frame");
        let expected = stages.grid(&settings);
        assert_eq!((drawn.width, drawn.height), (expected.width, expected.height));
        assert_eq!(drawn.tiles, expected.tiles, "frame {t}");
        let tile = expected.tiles.last().expect("a tile");
        assert_eq!(tile.label, "confidence");
        for y in 0..tile.height {
            for x in 0..tile.width {
                let i = ((tile.y + y) * expected.width + tile.x + x) as usize;
                let (a, b) = (expected.pixels[i], drawn.pixels[i]);
                assert!(!a.light && !b.light, "frame {t}: the tile is a display value");
                for c in 0..3 {
                    assert!(
                        (a.rgb[c] - b.rgb[c]).abs() <= 1.0 / 255.0,
                        "frame {t} tile pixel ({x}, {y}): {:?} on the CPU, {:?} on the GPU",
                        a.rgb,
                        b.rgb
                    );
                }
                // The first frame has no history: nothing was retraced, the tile is all green.
                if t == 0 {
                    assert_eq!(b.rgb, [0.0, 1.0, 0.0]);
                }
                reddest = reddest.max(b.rgb[0]);
            }
        }
    }
    assert!(
        reddest > 0.5,
        "the light switch never showed in the tile ({reddest})"
    );
}

#[test]
fn gpu_confidence_off_ignores_the_retraced_samples() {
    let Some(device) = device() else { return };
    let scenario = GiScenario {
        frames: 12,
        warmup: 1,
        step_frame: 6,
        ..GiScenario::new(GiScenarioKind::LightStep)
    };
    let mut plain = GiDenoiseGpu::new(&device, GiDenoiseSettings::default()).expect("gpu denoiser");
    let mut retraced = GiDenoiseGpu::new(&device, GiDenoiseSettings::default()).expect("gpu denoiser");
    for t in 0..scenario.frames {
        let f = scenario.frame(t);
        let a = plain.denoise(&f.input()).expect("plain frame");
        // With the switch off the samples are not even size-checked.
        let b = retraced
            .denoise_retraced(&f.input(), None, &scenario.retrace(t, 5)[1..])
            .expect("retraced frame");
        assert_eq!(a.color, b.color, "frame {t}");
        assert_eq!(a.history_len, b.history_len, "frame {t}");
        assert!(retraced.read_confidence().expect("confidence").is_none());
    }
}

/// Full confidence selects the same filter as no confidence, so the GPU output is the same too
/// (ADR-17127).
#[test]
fn gpu_agreeing_samples_are_identical_to_no_samples() {
    let Some(device) = device() else { return };
    let settings = GiDenoiseSettings {
        confidence: true,
        ..GiDenoiseSettings::default()
    };
    for kind in GiScenarioKind::ALL {
        let scenario = GiScenario {
            frames: 12,
            warmup: 1,
            step_frame: 6,
            ..GiScenario::new(kind)
        };
        let mut plain = GiDenoiseGpu::new(&device, GiDenoiseSettings::default()).expect("gpu denoiser");
        let mut confident = GiDenoiseGpu::new(&device, settings.clone()).expect("gpu denoiser");
        for t in 0..scenario.frames {
            let f = scenario.frame(t);
            let agreeing: Vec<_> = scenario
                .retrace(t, settings.confidence_divisor)
                .into_iter()
                .map(|s| GiRetraceSample {
                    retraced: s.stored,
                    ..s
                })
                .collect();
            let a = plain.denoise(&f.input()).expect("plain frame");
            let b = confident
                .denoise_retraced(&f.input(), None, &agreeing)
                .expect("retraced frame");
            assert_eq!(a.color, b.color, "{} frame {t}: color", kind.name());
            assert_eq!(a.variance, b.variance, "{} frame {t}: variance", kind.name());
            assert_eq!(a.history_len, b.history_len, "{} frame {t}: history", kind.name());
        }
    }
}

#[test]
fn gpu_retraced_samples_of_the_wrong_size_are_refused() {
    let Some(device) = device() else { return };
    let settings = GiDenoiseSettings {
        confidence: true,
        ..GiDenoiseSettings::default()
    };
    let mut gpu = GiDenoiseGpu::new(&device, settings).expect("gpu denoiser");
    let scenario = GiScenario::new(GiScenarioKind::Static);
    let f = scenario.frame(0);
    let err = gpu
        .denoise_retraced(&f.input(), None, &scenario.retrace(0, 5)[1..])
        .expect_err("one sample short");
    assert_eq!(err.code(), "gi_denoise_size_mismatch");
}
