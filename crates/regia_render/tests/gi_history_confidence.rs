// SPDX-License-Identifier: MPL-2.0
//! History confidence from retraced samples on the CPU reference (ADR-16976,
//! `book/agents/gi-denoise.md` § History confidence).
//!
//! Every scenario is a deterministic synthetic sequence with a known ground truth
//! (`regia_render::gi_denoise::scenario`); its retraced samples are the previous frame's noisy
//! sample of one pixel per cell under the current frame's light. Each test runs the same sequence
//! with the switch off (the color-based method alone) and on, and compares the two. No GPU, no
//! wall clock.

use regia_render::gi_denoise::confidence::{confidence_cells, retrace_budget};
use regia_render::gi_denoise::scenario::{GiDenoiseReport, GiScenario, GiScenarioKind, run_scenario};
use regia_render::gi_denoise::{GiDenoiseSettings, GiDenoiser, GiRetraceSample};

fn with_confidence() -> GiDenoiseSettings {
    GiDenoiseSettings {
        confidence: true,
        ..GiDenoiseSettings::default()
    }
}

fn report(scenario: &GiScenario, settings: &GiDenoiseSettings) -> GiDenoiseReport {
    run_scenario(scenario, settings).expect("scenario runs")
}

/// A light step from `from` to `to` at frame 24 of 64.
fn light_step(from: f32, to: f32) -> GiScenario {
    GiScenario {
        frames: 64,
        light_from: from,
        light_to: to,
        ..GiScenario::new(GiScenarioKind::LightStep)
    }
}

/// Frames until the error is under a tenth of the step, or the frames left in the run when it
/// never gets there.
fn settle(scenario: &GiScenario, settings: &GiDenoiseSettings) -> u32 {
    report(scenario, settings)
        .settle_frames
        .unwrap_or(scenario.frames - scenario.step_frame)
}

/// The mean error behind the moving shadow: lit pixels, by frames since the shadow left them.
fn trail(r: &GiDenoiseReport) -> f32 {
    let trail = r.moving_shadow_trail.expect("trail scored");
    trail.iter().sum::<f32>() / trail.len() as f32
}

#[test]
fn light_switch_lag_halves() {
    let no_antilag = GiDenoiseSettings {
        antilag_sigma: 0.0,
        ..GiDenoiseSettings::default()
    };
    let mut slow_cases = 0;
    // The light turns off (a quarter is left), dims, and turns on; with the block anti-lag and
    // without it (the history alone sets the lag there).
    for (from, to) in [(1.0, 0.25), (1.0, 0.6), (0.25, 1.0)] {
        for base_settings in [GiDenoiseSettings::default(), no_antilag.clone()] {
            let scenario = light_step(from, to);
            let base = settle(&scenario, &base_settings);
            let on = GiDenoiseSettings {
                confidence: true,
                ..base_settings.clone()
            };
            let lag = settle(&scenario, &on);
            eprintln!(
                "light {from} -> {to}, anti-lag sigma {}: {base} frames without confidence, {lag} with",
                base_settings.antilag_sigma
            );
            assert!(
                lag <= (base / 2).max(3),
                "light {from} -> {to}, anti-lag sigma {}: {lag} frames with confidence, {base} without",
                base_settings.antilag_sigma
            );
            if base > 6 {
                slow_cases += 1;
            }
        }
    }
    // The comparison must include steps the color-based method is slow on, or it shows nothing.
    assert!(slow_cases >= 2, "only {slow_cases} steps lag without confidence");
}

#[test]
fn still_scene_confidence_is_full() {
    // Scored from frame 64 on: the noise left after 64 frames of history.
    let scenario = GiScenario {
        frames: 80,
        warmup: 64,
        ..GiScenario::new(GiScenarioKind::Static)
    };
    let base = report(&scenario, &GiDenoiseSettings::default());
    let on = report(&scenario, &with_confidence());
    let mean = on.mean_confidence.expect("confidence scored");
    eprintln!(
        "still scene: confidence {mean}, rel rmse {} without, {} with",
        base.rel_rmse, on.rel_rmse
    );
    assert!(mean >= 0.98, "mean confidence {mean}");
    assert!(
        on.rel_rmse <= base.rel_rmse * 1.05,
        "noise {} with confidence, {} without",
        on.rel_rmse,
        base.rel_rmse
    );
    assert!(on.flicker <= base.flicker * 1.05, "{on:?} vs {base:?}");
    assert!(base.mean_confidence.is_none() && base.retraces == 0, "{base:?}");
    // A camera pan changes no light either: the samples follow the surface.
    let pan = report(&GiScenario::new(GiScenarioKind::Pan), &with_confidence());
    assert!(pan.mean_confidence.expect("pan scored") >= 0.98, "{pan:?}");
}

#[test]
fn moving_shadow_leaves_no_trail() {
    for speed in [1, 2] {
        let scenario = GiScenario {
            shadow_speed: speed,
            ..GiScenario::new(GiScenarioKind::MovingShadow)
        };
        let base = report(&scenario, &GiDenoiseSettings::default());
        let on = report(&scenario, &with_confidence());
        eprintln!(
            "moving shadow {speed} px/frame: trail {:.4} -> {:.4}, lead {:?} -> {:?}, still {:?} -> {:?}, \
             flicker {:?} -> {:?}, confidence {:?}",
            trail(&base),
            trail(&on),
            base.moving_shadow_lead.map(|l| l.iter().sum::<f32>() / 10.0),
            on.moving_shadow_lead.map(|l| l.iter().sum::<f32>() / 10.0),
            base.moving_shadow_still,
            on.moving_shadow_still,
            base.moving_shadow_flicker,
            on.moving_shadow_flicker,
            on.mean_confidence,
        );
        assert!(
            trail(&on) <= trail(&base) * 0.7,
            "{speed} px/frame: error behind the shadow {} with confidence, {} without",
            trail(&on),
            trail(&base)
        );
    }
}

#[test]
fn unchanged_sample_retraces_equal() {
    // Nothing lights differently in these three: every sample traces back to what was stored.
    for kind in [
        GiScenarioKind::Static,
        GiScenarioKind::Pan,
        GiScenarioKind::Disocclusion,
    ] {
        let scenario = GiScenario::new(kind);
        let mut samples = 0usize;
        let mut equal = 0usize;
        for t in 1..scenario.frames {
            for s in scenario.retrace(t, 5) {
                assert!(s.is_some(), "{} frame {t}: {s:?}", kind.name());
                samples += 1;
                if (s.retraced - s.stored).abs() <= 0.01 * s.stored.abs() {
                    equal += 1;
                }
            }
        }
        assert!(
            equal * 100 >= samples * 99,
            "{}: {equal} of {samples} samples retrace equal",
            kind.name()
        );
        let r = report(&scenario, &with_confidence());
        assert_eq!(r.mean_confidence, Some(1.0), "{}: {r:?}", kind.name());
    }
    // A changed light does move them.
    let step = GiScenario::new(GiScenarioKind::LightStep);
    let at_step = step.retrace(step.step_frame, 5);
    assert!(
        at_step
            .iter()
            .all(|s| (s.retraced - 4.0 * s.stored).abs() <= 1e-3 * s.stored),
        "the step quadruples every sample"
    );
}

#[test]
fn switch_off_is_byte_identical() {
    for kind in GiScenarioKind::ALL {
        let scenario = GiScenario::new(kind);
        let mut plain = GiDenoiser::new(GiDenoiseSettings::default()).expect("denoiser");
        let mut off = GiDenoiser::new(GiDenoiseSettings::default()).expect("denoiser");
        for t in 0..scenario.frames {
            let f = scenario.frame(t);
            let a = plain.denoise(&f.input()).expect("plain frame");
            // Samples are handed over, the switch is off: they are ignored.
            let b = off
                .denoise_retraced(&f.input(), None, &scenario.retrace(t, 5))
                .expect("retraced frame");
            let bits = |c: &[[f32; 3]]| c.iter().flatten().map(|v| v.to_bits()).collect::<Vec<_>>();
            assert_eq!(bits(&a.color), bits(&b.color), "{} frame {t}", kind.name());
            assert_eq!(
                a.history_len.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
                b.history_len.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
                "{} frame {t}",
                kind.name()
            );
            assert!(off.confidence().is_none());
        }
        // The scores of the run are the ones the plain run gives.
        let base = report(&scenario, &GiDenoiseSettings::default());
        let explicit = report(
            &scenario,
            &GiDenoiseSettings {
                confidence: false,
                confidence_divisor: 3,
                confidence_passes: 1,
                confidence_sensitivity: 9.0,
                ..GiDenoiseSettings::default()
            },
        );
        assert_eq!(base, explicit, "{}", kind.name());
    }
}

/// Samples that all trace back to what was stored change no bit of the output, the variance or the
/// history, whatever the noise and the motion (ADR-17127).
#[test]
fn agreeing_samples_are_bit_identical_to_no_samples() {
    for kind in GiScenarioKind::ALL {
        let scenario = GiScenario::new(kind);
        let mut plain = GiDenoiser::new(GiDenoiseSettings::default()).expect("denoiser");
        let mut confident = GiDenoiser::new(with_confidence()).expect("denoiser");
        for t in 0..scenario.frames {
            let f = scenario.frame(t);
            let agreeing: Vec<_> = scenario
                .retrace(t, 5)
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
            if t > 0 {
                let mean = confident.confidence().expect("confidence ran").mean();
                assert_eq!(mean.to_bits(), 1.0f32.to_bits(), "{} frame {t}", kind.name());
            }
            let bits = |v: &[f32]| v.iter().map(|v| v.to_bits()).collect::<Vec<_>>();
            assert_eq!(
                bits(a.color.as_flattened()),
                bits(b.color.as_flattened()),
                "{} frame {t}: color",
                kind.name()
            );
            assert_eq!(
                bits(&a.variance),
                bits(&b.variance),
                "{} frame {t}: variance",
                kind.name()
            );
            assert_eq!(
                bits(&a.history_len),
                bits(&b.history_len),
                "{} frame {t}: history",
                kind.name()
            );
        }
    }
}

#[test]
fn retrace_budget_holds() {
    for (w, h) in [
        (64u32, 48u32),
        (61, 47),
        (16, 12),
        (1920, 1080),
        (2560, 1440),
        (2561, 1441),
    ] {
        for divisor in [2u32, 5, 8, 16] {
            let (cols, rows) = confidence_cells(w, h, divisor);
            assert_eq!((cols, rows), (w.div_ceil(divisor), h.div_ceil(divisor)));
            assert_eq!(
                retrace_budget(w, h, divisor),
                w.div_ceil(divisor) * h.div_ceil(divisor)
            );
        }
    }
    for kind in GiScenarioKind::ALL {
        let scenario = GiScenario {
            width: 61,
            height: 47,
            ..GiScenario::new(kind)
        };
        let budget = retrace_budget(scenario.width, scenario.height, 5);
        assert_eq!(budget, 13 * 10);
        let mut denoiser = GiDenoiser::new(with_confidence()).expect("denoiser");
        let mut total = 0u64;
        for t in 0..scenario.frames {
            let f = scenario.frame(t);
            let samples = scenario.retrace(t, 5);
            assert_eq!(samples.len(), budget as usize);
            denoiser
                .denoise_retraced(&f.input(), None, &samples)
                .expect("retraced frame");
            let rays = denoiser.confidence().map_or(0, |c| c.retraces);
            assert!(rays <= budget, "{} frame {t}: {rays} rays", kind.name());
            total += u64::from(rays);
        }
        let r = report(&scenario, &with_confidence());
        assert_eq!(r.retraces, total, "{}", kind.name());
        assert!(r.retraces <= u64::from(budget) * u64::from(scenario.frames - 1));
        // One more sample than cells is refused, not traced.
        let f = scenario.frame(1);
        let mut samples = scenario.retrace(1, 5);
        samples.push(samples[0]);
        let err = denoiser
            .denoise_retraced(&f.input(), None, &samples)
            .expect_err("too many samples");
        assert_eq!(err.code(), "gi_denoise_size_mismatch");
    }
}

/// Prints the scores the defaults were chosen from (ADR-16976): pass count against sensitivity.
/// Run with `--nocapture` to see the table.
#[test]
fn confidence_settings_sweep() {
    let moving = GiScenario::new(GiScenarioKind::MovingShadow);
    let fast = GiScenario {
        shadow_speed: 2,
        ..moving.clone()
    };
    let dim = light_step(1.0, 0.6);
    let off = light_step(1.0, 0.25);
    let on = light_step(0.25, 1.0);
    let base = GiDenoiseSettings::default();
    let row = |label: &str, s: &GiDenoiseSettings| {
        let m = report(&moving, s);
        let f = report(&fast, s);
        let s_no = GiDenoiseSettings {
            antilag_sigma: 0.0,
            ..s.clone()
        };
        eprintln!(
            "{label}: trail {:.4} lead {:.4} still {:.4} flicker {:.4} rmse {:.4} conf {:.3} | 2px trail {:.4} still {:.4} | \
             settle off {} dim {} on {} | no anti-lag: off {} dim {} on {}",
            trail(&m),
            m.moving_shadow_lead.map_or(0.0, |l| l.iter().sum::<f32>() / 10.0),
            m.moving_shadow_still.unwrap_or(0.0),
            m.moving_shadow_flicker.unwrap_or(0.0),
            m.rel_rmse,
            m.mean_confidence.unwrap_or(1.0),
            trail(&f),
            f.moving_shadow_still.unwrap_or(0.0),
            settle(&off, s),
            settle(&dim, s),
            settle(&on, s),
            settle(&off, &s_no),
            settle(&dim, &s_no),
            settle(&on, &s_no),
        );
    };
    row("base", &base);
    for passes in [0u32, 1, 2, 3, 5] {
        for sensitivity in [1.0f32, 2.0, 4.0, 8.0] {
            let s = GiDenoiseSettings {
                confidence: true,
                confidence_passes: passes,
                confidence_sensitivity: sensitivity,
                ..GiDenoiseSettings::default()
            };
            row(&format!("passes {passes} sensitivity {sensitivity}"), &s);
        }
    }
    for divisor in [3u32, 8] {
        let s = GiDenoiseSettings {
            confidence: true,
            confidence_divisor: divisor,
            ..GiDenoiseSettings::default()
        };
        row(&format!("divisor {divisor}"), &s);
    }
}
