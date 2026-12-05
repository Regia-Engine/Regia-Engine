// SPDX-License-Identifier: MPL-2.0
//! FSR 3.1 on the spec 27 § 2.3 temporal chart.
//!
//! The TSR chart (`regia_render::temporal_chart`, ADR-2638) already renders its scene through
//! [`regia_render::TemporalUpscaler::Fsr3`]. This test drives that public entry
//! ([`regia_render::temporal_chart::run`] with [`regia_render::temporal_chart::ChartRequest::pan`])
//! at scale 0.67 and at scale 0.5 and prints the five § 2.3 numbers at each scale.
//!
//! The scene, the 2 px/frame pan, the 120 motion frames, the moving-box ghosting pass and the
//! held-chart stability pass are `run`'s. This file does not reimplement a metric. Default [`regia_render::Fsr3Settings`]
//! are what the chart already applies (no extra settings field: every chart input the resolve
//! reads is already on the frame).
//!
//! `fsr31_chart_prints_ten_numbers_at_067_and_050` fails only when a number is non-finite or a
//! run does not finish; a miss of a § 2.3 target there is printed. The residual pin (ADR-7933) and
//! the pan thin-geometry test at 0.67 and 0.77 and the 0.67 smear test (ADR-10220) assert their bars.
//!
//! Agent surface: no new method. `seeing.temporal_chart { upscaler: "fsr3", scale }` already
//! returns these five numbers for one scale (`book/agents/temporal-chart.md`). This test is the
//! measurement that runs both scales without pinning a target.

use regia_render::TemporalUpscaler;
use regia_render::temporal_chart::{ChartReport, ChartRequest, TARGETS, run};

/// Scales spec 27 § 4.2 stage 4 measures (the TSR chart's pair).
const SCALES: [f32; 2] = [0.67, 0.5];

fn device() -> regia_render::RenderDevice {
    match regia_render::RenderDevice::shared_headless() {
        Ok(device) => device,
        Err(err) => panic!("no GPU adapter (install Mesa lavapipe): {err}"),
    }
}

/// The five § 2.3 numbers, in spec order.
fn five(report: &ChartReport) -> [(&'static str, f32); 5] {
    [
        ("motion_clarity", report.motion.motion_clarity),
        ("thin_geometry", report.motion.thin_geometry),
        ("ghosting", report.ghost.ghosting),
        ("disocclusion_px", report.ghost.disocclusion_px),
        ("stability", report.stability.flip),
    ]
}

fn print_scale(scale: f32, report: &ChartReport) {
    let numbers = five(report);
    println!(
        "fsr_chart scale={scale:.2} motion_clarity={:.6} thin_geometry={:.6} \
         ghosting={:.6} disocclusion_px={:.6} stability={:.6}",
        numbers[0].1, numbers[1].1, numbers[2].1, numbers[3].1, numbers[4].1
    );
    // Beside the five: the residual and held |ΔL| the TSR table prints in brackets.
    println!(
        "fsr_chart scale={scale:.2} detail ghost_residual={:.6} stability_luma_delta={:.6} \
         frames_rendered={}",
        report.ghost.ghost_residual, report.stability.luma_delta, report.frames_rendered
    );
    let misses: Vec<&str> = report
        .checks()
        .iter()
        .filter(|check| !check.3)
        .map(|check| check.0)
        .collect();
    if misses.is_empty() {
        println!("fsr_chart scale={scale:.2} meets § 2.3");
    } else {
        println!(
            "fsr_chart scale={scale:.2} misses § 2.3: {} \
             (targets clarity>={:.2} thin>={:.2} ghost<={:.3} smear<={:.0} stability<={:.3})",
            misses.join(", "),
            TARGETS.motion_clarity,
            TARGETS.thin_geometry,
            TARGETS.ghosting,
            TARGETS.disocclusion_px,
            TARGETS.stability,
        );
    }
}

/// FSR 3.1 at 0.67 and 0.5 on the TSR chart's pan. Prints ten numbers. Fails only on a
/// non-finite number or a run that does not finish.
#[test]
fn fsr31_chart_prints_ten_numbers_at_067_and_050() {
    let device = device();
    for scale in SCALES {
        let request = ChartRequest::pan(TemporalUpscaler::Fsr3, scale);
        let report = match run(&device, &request) {
            Ok(report) => report,
            Err(err) => panic!("FSR 3.1 chart at scale {scale} did not finish: {err}"),
        };
        assert_eq!(
            report.request.upscaler,
            TemporalUpscaler::Fsr3,
            "chart run did not keep the FSR 3.1 resolve"
        );
        for (name, value) in five(&report) {
            assert!(
                value.is_finite(),
                "FSR 3.1 scale {scale} {name} is not finite: {value}"
            );
        }
        print_scale(scale, &report);
    }
}

/// Highest ghost residual (the trail's peak, the bracketed number beside ghosting) the FSR 3.1
/// ghost scene may leave at each scale (ADR-7933). A regression pin on the ADR-7678 resolve, not a
/// § 2.3 target: ADR-7678 reads 0.0423 / 0.0419 at 0.67 and 0.0765 / 0.0759 at 0.5 (lavapipe /
/// RTX 5090); the held ADR-7875 accumulate read 0.0617 / 0.0611 and 0.0854 / 0.0858. A resolve
/// change that raises the residual past this needs its own ADR.
const GHOST_RESIDUAL_PINS: [(f32, f32); 2] = [(0.67, 0.05), (0.5, 0.08)];

/// The FSR 3.1 ghost scene's residual stays at the ADR-7678 resolve's level at 0.67 and 0.5
/// (ADR-7933).
#[test]
fn fsr31_ghost_residual_holds_at_067_and_050() {
    let device = device();
    let mut misses = Vec::new();
    for (scale, pin) in GHOST_RESIDUAL_PINS {
        let ghost = match regia_render::temporal_chart::measure_ghost(
            &device,
            &ChartRequest::pan(TemporalUpscaler::Fsr3, scale),
        ) {
            Ok(ghost) => ghost,
            Err(err) => panic!("FSR 3.1 ghost scene ({scale}) did not finish: {err}"),
        };
        println!(
            "fsr_chart scale={scale:.2} ghosting={:.6} ghost_residual={:.6} disocclusion_px={:.1}",
            ghost.ghosting, ghost.ghost_residual, ghost.disocclusion_px
        );
        assert!(
            ghost.ghost_residual.is_finite(),
            "FSR 3.1 {scale} ghost residual is not finite"
        );
        if ghost.ghost_residual > pin {
            misses.push(format!(
                "scale {scale}: ghost residual {:.4} (pin ≤ {pin:.3})",
                ghost.ghost_residual
            ));
        }
    }
    assert!(
        misses.is_empty(),
        "FSR 3.1 ghost residual above the ADR-7678 level: {}",
        misses.join("; ")
    );
}

/// The five § 2.3 numbers of FSR 3.1 at `scale` for the pan and the orbit:
/// `(pan, orbit, ghost, stability)`.
fn measure_all(
    device: &regia_render::RenderDevice,
    scale: f32,
) -> (
    regia_render::temporal_chart::MotionNumbers,
    regia_render::temporal_chart::MotionNumbers,
    regia_render::temporal_chart::GhostNumbers,
    regia_render::temporal_chart::StabilityNumbers,
) {
    let motion = |request: ChartRequest| match regia_render::temporal_chart::measure_motion(device, &request)
    {
        Ok((numbers, _, _)) => numbers,
        Err(err) => panic!(
            "FSR 3.1 {} at {scale} did not finish: {err}",
            request.motion.name()
        ),
    };
    let pan = motion(ChartRequest::pan(TemporalUpscaler::Fsr3, scale));
    let orbit = motion(ChartRequest::orbit(TemporalUpscaler::Fsr3, scale));
    let request = ChartRequest::pan(TemporalUpscaler::Fsr3, scale);
    let ghost = match regia_render::temporal_chart::measure_ghost(device, &request) {
        Ok(ghost) => ghost,
        Err(err) => panic!("FSR 3.1 ghost scene at {scale} did not finish: {err}"),
    };
    let stability = match regia_render::temporal_chart::measure_stability(device, &request) {
        Ok(stability) => stability,
        Err(err) => panic!("FSR 3.1 held chart at {scale} did not finish: {err}"),
    };
    println!(
        "fsr_chart scale={scale:.2} pan clarity={:.4} thin={:.4} orbit clarity={:.4} thin={:.4} \
         ghosting={:.4} residual={:.4} smear_px={:.1} stability={:.4} luma_delta={:.3}",
        pan.motion_clarity,
        pan.thin_geometry,
        orbit.motion_clarity,
        orbit.thin_geometry,
        ghost.ghosting,
        ghost.ghost_residual,
        ghost.disocclusion_px,
        stability.flip,
        stability.luma_delta
    );
    (pan, orbit, ghost, stability)
}

/// FSR 3.1 meets spec 27 § 2.3 thin geometry on the pan at 0.67 and 0.77 (ADR-10220, tracked
/// locks; KI-RN-033). Before ADR-10220 a 1 px lattice member the last frame's samples missed was
/// lost: pan thin geometry read 0.661 at 0.67 and 0.774 at 0.77 (RTX 5080; 0.661 lavapipe at 0.67),
/// the share of members that frame sampled. The orbit (0.857 at 0.67 after ADR-10220) still
/// misses § 2.3; ADR-10220 records the numbers and the remaining cause.
#[test]
fn fsr31_pan_thin_geometry_meets_section_2_3_at_067_and_077() {
    let device = device();
    let mut misses = Vec::new();
    for scale in [0.67, 0.77] {
        let request = ChartRequest::pan(TemporalUpscaler::Fsr3, scale);
        let pan = match regia_render::temporal_chart::measure_motion(&device, &request) {
            Ok((numbers, _, _)) => numbers,
            Err(err) => panic!("FSR 3.1 pan at {scale} did not finish: {err}"),
        };
        println!(
            "fsr_chart scale={scale:.2} pan clarity={:.4} thin={:.4}",
            pan.motion_clarity, pan.thin_geometry
        );
        if pan.thin_geometry < TARGETS.thin_geometry {
            misses.push(format!(
                "scale {scale}: pan thin geometry {:.3}",
                pan.thin_geometry
            ));
        }
    }
    assert!(
        misses.is_empty(),
        "FSR 3.1 misses § 2.3 pan thin geometry (≥ {:.2}): {}",
        TARGETS.thin_geometry,
        misses.join("; ")
    );
}

/// FSR 3.1 at 0.67 meets spec 27 § 2.3 disocclusion: no smear over 2 px behind the moving box
/// (ADR-10220). Before ADR-10220 it read 3 px (lavapipe and card): dilation handed the ground behind
/// the box's trailing edge the box's motion and depth, so it passed the disocclusion test.
#[test]
fn fsr31_067_smear_meets_section_2_3() {
    let device = device();
    let request = ChartRequest::pan(TemporalUpscaler::Fsr3, 0.67);
    let ghost = match regia_render::temporal_chart::measure_ghost(&device, &request) {
        Ok(ghost) => ghost,
        Err(err) => panic!("FSR 3.1 ghost scene at 0.67 did not finish: {err}"),
    };
    println!(
        "fsr_chart scale=0.67 ghosting={:.4} residual={:.4} smear_px={:.1}",
        ghost.ghosting, ghost.ghost_residual, ghost.disocclusion_px
    );
    assert!(
        ghost.disocclusion_px <= TARGETS.disocclusion_px,
        "FSR 3.1 at 0.67 smears {:.1} px behind the moving box (§ 2.3: ≤ {:.0} px)",
        ghost.disocclusion_px,
        TARGETS.disocclusion_px
    );
}

/// The orbit's last frame bar by bar against the native still (`FSR_CHART_BARS`): every lost
/// bar's column, its contrast and the native's, and the luma of columns −2..=+2 in both images.
fn print_bars(device: &regia_render::RenderDevice, scale: f32) {
    let request = ChartRequest::orbit(TemporalUpscaler::Fsr3, scale);
    let (numbers, moving, native) = match regia_render::temporal_chart::measure_motion(device, &request) {
        Ok(v) => v,
        Err(err) => panic!("FSR 3.1 orbit at {scale} did not finish: {err}"),
    };
    // The orbit ends head-on with the camera at x = 0.
    let got = regia_render::temporal_chart::lattice_bars(&moving, 0.0);
    let want = regia_render::temporal_chart::lattice_bars(&native, 0.0);
    let mut sorted: Vec<f32> = want.iter().map(|b| b.1).collect();
    sorted.sort_by(f32::total_cmp);
    let median = sorted.get(sorted.len() / 2).copied().unwrap_or(1.0);
    println!(
        "fsr_bars scale={scale:.2} orbit thin={:.4} bars={} native_median={median:.1}",
        numbers.thin_geometry,
        got.len()
    );
    // A lattice row between two horizontal members (the lattice spans rows 138..174, pitch 6).
    let row = 143;
    let luma = |img: &regia_render::ForwardResult, x: i32| -> String {
        let x = x.clamp(0, img.width as i32 - 1) as u32;
        img.pixels[((row * img.width + x) * 4 + 1) as usize].to_string()
    };
    for ((col, c), (_, n)) in got.iter().zip(&want) {
        if *c >= 0.5 * median {
            continue;
        }
        let around = |img: &regia_render::ForwardResult| {
            (-2..=2).map(|d| luma(img, col + d)).collect::<Vec<_>>().join(",")
        };
        println!(
            "fsr_bars lost col={col} contrast={c:.1} native={n:.1} fsr[-2..2]={} native[-2..2]={}",
            around(&moving),
            around(&native)
        );
    }
}

/// Tuning aid (ADR-10220): FSR 3.1's numbers at `FSR_CHART_SCALES` (default `0.67,0.77,1.0`),
/// pan and orbit clarity and thin geometry, ghosting with its residual, smear and held stability.
/// `FSR_CHART_SMEAR_FRAMES=16,21,...` prints instead, per scored ghost frame, the excess FLIP
/// and the luma with and without the box on the centre row behind the trailing edge;
/// `FSR_CHART_BARS=1` prints the orbit's lost lattice bars.
#[test]
#[ignore = "tuning aid; run by hand"]
fn fsr31_scale_probe() {
    let env = |k: &str| regia_core::brand::env_var_os(k).map(|v| v.to_string_lossy().into_owned());
    let scales: Vec<f32> = env("FSR_CHART_SCALES")
        .unwrap_or_else(|| "0.67,0.77,1.0".into())
        .split(',')
        .filter_map(|s| s.trim().parse().ok())
        .collect();
    let device = device();
    for scale in scales {
        if env("FSR_CHART_BARS").is_some() {
            print_bars(&device, scale);
            continue;
        }
        let Some(frames) = env("FSR_CHART_SMEAR_FRAMES") else {
            measure_all(&device, scale);
            continue;
        };
        let request = ChartRequest::pan(TemporalUpscaler::Fsr3, scale);
        let (w, h) = regia_render::temporal_chart::CHART_SIZE;
        for frame in frames.split(',').filter_map(|f| f.trim().parse::<u32>().ok()) {
            let (a, b, map, edge) = match regia_render::temporal_chart::ghost_sample(&device, &request, frame)
            {
                Ok(v) => v,
                Err(err) => panic!("ghost sample {frame}: {err}"),
            };
            let cy = (h / 2) as i32;
            let at = |x: i32| (cy as u32 * w + x.clamp(0, w as i32 - 1) as u32) as usize;
            let flip: Vec<String> = (1..=8).map(|d| format!("{:.2}", map[at(edge - d)])).collect();
            let la: Vec<String> = (-2..=8)
                .map(|d| a.pixels[at(edge - d) * 4 + 1].to_string())
                .collect();
            let lb: Vec<String> = (-2..=8)
                .map(|d| b.pixels[at(edge - d) * 4 + 1].to_string())
                .collect();
            println!(
                "fsr_smear scale={scale:.2} frame={frame} edge={edge} flip[1..8]={} with[-2..8]={} without[-2..8]={}",
                flip.join(" "),
                la.join(" "),
                lb.join(" ")
            );
        }
    }
}
