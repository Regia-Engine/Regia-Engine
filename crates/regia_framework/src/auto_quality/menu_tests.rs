// SPDX-License-Identifier: MPL-2.0
use super::*;

#[test]
fn menu_reduces_pixels_but_cpu_bound_frames_reduce_tier() {
    let gpu = evaluate_menu(
        MenuSample {
            frame_ms: 30.0,
            gpu_ms: Some(28.0),
        },
        QualityTier::High,
        QualityTier::Ultra,
        1.0,
    );
    assert_eq!(gpu.tier, QualityTier::High);
    assert!((gpu.scale - (25.0_f32 / 30.0).sqrt()).abs() < 0.0001);
    let cpu = evaluate_menu(
        MenuSample {
            frame_ms: 70.0,
            gpu_ms: Some(8.0),
        },
        QualityTier::High,
        QualityTier::Ultra,
        1.0,
    );
    assert_eq!(cpu.tier, QualityTier::Medium);
    assert_eq!(cpu.scale, QualityTier::Medium.profile().render_scale);
}

#[test]
fn caps_invalid_samples_and_empty_windows_cannot_raise_the_plan() {
    let pick = evaluate_menu(
        MenuSample {
            frame_ms: f32::NAN,
            gpu_ms: None,
        },
        QualityTier::Ultra,
        QualityTier::Low,
        f32::NAN,
    );
    assert_eq!(pick.tier, QualityTier::Low);
    assert_eq!(pick.scale, 1.0);
    let mut run = MenuBench::new(QualityTier::High, 0.8);
    for _ in 0..4 {
        let pick = run.finish_window(QualityTier::Medium);
        assert_eq!((pick.tier, pick.scale), (QualityTier::Medium, 0.8));
    }
    assert!(run.is_done());
}

#[test]
fn governor_accumulates_steps_without_applying_during_match() {
    let mut governor = MatchGovernor::default();
    for _ in 0..400 {
        governor.push(100.0, QualityTier::Ultra);
    }
    assert_eq!(governor.pending(), Some(QualityTier::VeryLow));
    assert_eq!(governor.end_match(), Some(QualityTier::VeryLow));
    assert_eq!(governor.end_match(), None);
    for _ in 0..1000 {
        governor.push(10.0, QualityTier::High);
    }
    assert_eq!(governor.end_match(), None);
}

#[test]
fn preload_hitches_and_invalid_readings_do_not_raise_or_lower_a_fast_menu() {
    let mut run = MenuBench::new(QualityTier::Medium, 0.67);
    for ms in [4.0, 4.0, 4.0, 900.0, 4.0, f32::INFINITY, -1.0] {
        run.push(MenuSample {
            frame_ms: ms,
            gpu_ms: Some(f32::NAN),
        });
    }
    let pick = run.finish_window(QualityTier::Ultra);
    assert_eq!((pick.tier, pick.scale), (QualityTier::Medium, 0.67));
    let (frames, median, p95) = run.measurements();
    assert_eq!(frames, 5);
    assert_eq!(
        median,
        Some(MenuSample {
            frame_ms: 4.0,
            gpu_ms: None
        })
    );
    assert_eq!(p95, Some(900.0));
}

#[test]
fn floors_stay_in_their_platform_family_and_the_scale_never_rises() {
    for tier in QualityTier::EVERY {
        let mut run = MenuBench::new(tier, 0.5);
        for _ in 0..6 {
            run.push(MenuSample {
                frame_ms: 100.0,
                gpu_ms: Some(90.0),
            });
            let pick = run.finish_window(QualityTier::Ultra);
            assert!(pick.scale <= 0.5);
            if tier == QualityTier::Deck {
                assert_eq!(pick.tier, QualityTier::Deck);
            }
            if matches!(tier, QualityTier::MobileHigh | QualityTier::MobileLow) {
                assert!(matches!(
                    pick.tier,
                    QualityTier::MobileHigh | QualityTier::MobileLow
                ));
            }
        }
    }
}

#[test]
fn a_floor_tier_can_still_cut_pixels_without_leaving_its_family() {
    let pick = evaluate_menu(
        MenuSample {
            frame_ms: 100.0,
            gpu_ms: Some(90.0),
        },
        QualityTier::MobileLow,
        QualityTier::Ultra,
        1.0,
    );
    assert_eq!((pick.tier, pick.scale), (QualityTier::MobileLow, 0.75));
    let cpu = evaluate_menu(
        MenuSample {
            frame_ms: 100.0,
            gpu_ms: Some(10.0),
        },
        QualityTier::MobileLow,
        QualityTier::Ultra,
        1.0,
    );
    assert_eq!((cpu.tier, cpu.scale), (QualityTier::MobileLow, 1.0));
}

#[test]
fn menu_honors_the_hosts_frame_rate_target() {
    let sample = MenuSample {
        frame_ms: 30.0,
        gpu_ms: Some(28.0),
    };
    let pick = evaluate_menu_at_fps(sample, QualityTier::High, QualityTier::Ultra, 1.0, 30.0);
    assert_eq!((pick.tier, pick.scale), (QualityTier::High, 1.0));
    let mut run = MenuBench::new(QualityTier::High, 1.0).with_target_fps(30.0);
    run.push(sample);
    assert_eq!(run.finish_window(QualityTier::Ultra), pick);
    assert!(evaluate_menu(sample, QualityTier::High, QualityTier::Ultra, 1.0).scale < 1.0);
}
