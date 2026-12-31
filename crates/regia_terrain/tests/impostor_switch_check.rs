// SPDX-License-Identifier: MPL-2.0
//! Mesh-to-impostor handoff at the engine grid (ADR-16493).
//!
//! Three stand-ins, twelve directions, fade start and fade end, LDR-FLIP under the measured
//! bound. A one-cell capture shift scores above that bound. The cross-fade step stays under
//! its bound, and a hard midpoint does not. The grid study reports 8, 10, 12 and 16 and does
//! not change the engine default.
//!
//! `REGIA_IMPOSTOR_BROKEN_MUST_PASS=1` asserts the broken impostor still passes. That run fails.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_terrain::scatter::impostor::ImpostorSettings;
use regia_terrain::scatter::impostor_check::{
    CROSSFADE_COVERAGE_STEP_BOUND, CROSSFADE_STEPS, CaptureShift, CheckRequest, FadeBlend, HERO_GRID,
    PROPOSED_DEFAULT_GRID, SHIFT_FLIP_MARGIN, SWITCH_FLIP_MEAN_BOUND, SampleTree, check_crossfade,
    check_tree, crossfade_luma_step_bound, grid_study, recommend_hero,
};

fn broken_must_pass() -> bool {
    std::env::var("REGIA_IMPOSTOR_BROKEN_MUST_PASS").as_deref() == Ok("1")
}

#[test]
fn switch_pairs_stay_under_the_flip_bound() {
    let request = CheckRequest::default();
    assert_eq!(request.grid, 8);
    assert_eq!(ImpostorSettings::default().grid, 8);
    let mut rows = Vec::new();
    for tree in SampleTree::all() {
        let good = check_tree(tree, &request);
        let start_worst = good
            .at_fade_start
            .iter()
            .map(|v| v.flip_mean)
            .fold(0.0f32, f32::max);
        eprintln!(
            "IMPOSTORSWITCH tree={} worst_start={start_worst} worst_end={} bytes={} bake_s={:.4}",
            tree.name(),
            good.worst_switch_flip(),
            good.atlas_bytes,
            good.bake_secs
        );
        for (label, views) in [("start", &good.at_fade_start), ("end", &good.at_fade_end)] {
            for view in views {
                eprintln!(
                    "IMPOSTORSWITCH tree={} where={label} flip={} between={} low={} dist={}",
                    tree.name(),
                    view.flip_mean,
                    u8::from(view.between),
                    u8::from(view.low_elevation),
                    view.distance_m
                );
            }
        }
        let bad = check_tree(
            tree,
            &CheckRequest {
                shift: CaptureShift::OneCellX,
                ..request
            },
        );
        eprintln!(
            "IMPOSTORSWITCH tree={} shifted_end={}",
            tree.name(),
            bad.worst_switch_flip()
        );
        rows.push((tree, good.worst_flip(), bad.worst_switch_flip()));
    }
    for (tree, good, shifted) in rows {
        assert!(
            good <= SWITCH_FLIP_MEAN_BOUND,
            "{} worst {good} bound {SWITCH_FLIP_MEAN_BOUND}",
            tree.name()
        );
        let shift_line = good + SHIFT_FLIP_MARGIN;
        if broken_must_pass() {
            assert!(
                shifted <= shift_line,
                "{} shifted {shifted} should have stayed within {SHIFT_FLIP_MARGIN} of {good}",
                tree.name()
            );
        } else {
            assert!(
                shifted > shift_line,
                "{} shifted {shifted} did not clear {shift_line} (good {good})",
                tree.name()
            );
        }
    }
}

#[test]
fn crossfade_steps_stay_under_the_bound() {
    let request = CheckRequest::default();
    let mut rows = Vec::new();
    for tree in SampleTree::all() {
        let smooth = check_crossfade(tree, &request, FadeBlend::Linear, CROSSFADE_STEPS);
        let hard = check_crossfade(tree, &request, FadeBlend::HardMidpoint, CROSSFADE_STEPS);
        eprintln!(
            "IMPOSTORSWITCH tree={} smooth_luma={} smooth_cover={} hard_luma={} hard_cover={}",
            tree.name(),
            smooth.max_luminance_step,
            smooth.max_coverage_step,
            hard.max_luminance_step,
            hard.max_coverage_step
        );
        rows.push((tree, smooth, hard));
    }
    for (tree, smooth, hard) in rows {
        let luma_bound = crossfade_luma_step_bound(tree);
        assert!(
            smooth.max_luminance_step <= luma_bound,
            "{} luma {} bound {luma_bound}",
            tree.name(),
            smooth.max_luminance_step
        );
        assert!(
            smooth.max_coverage_step <= CROSSFADE_COVERAGE_STEP_BOUND,
            "{} coverage {} bound {CROSSFADE_COVERAGE_STEP_BOUND}",
            tree.name(),
            smooth.max_coverage_step
        );
        let hard_fails =
            hard.max_luminance_step > luma_bound || hard.max_coverage_step > CROSSFADE_COVERAGE_STEP_BOUND;
        if broken_must_pass() {
            assert!(
                !hard_fails,
                "{} hard cut stayed inside the step bounds",
                tree.name()
            );
        } else {
            assert!(hard_fails, "{} hard cut did not step past the bound", tree.name());
        }
    }
}

#[test]
fn grid_study_reports_four_grids_and_keeps_eight() {
    assert_eq!(ImpostorSettings::default().grid, 8);
    assert_eq!(PROPOSED_DEFAULT_GRID, 8);
    let study = grid_study();
    eprintln!("IMPOSTORSWITCH grid views flip bytes bake_s");
    for row in &study.rows {
        eprintln!(
            "IMPOSTORSWITCH grid={} views={} flip={} bytes={} bake_s={:.4}",
            row.grid, row.views, row.worst_flip_mean, row.atlas_bytes, row.bake_secs
        );
        for (tree, flip) in row.flip_by_tree {
            eprintln!(
                "IMPOSTORSWITCH grid={} tree={} flip={flip}",
                row.grid,
                tree.name()
            );
        }
    }
    assert_eq!(study.rows.len(), 4);
    assert_eq!(study.recommended_default, PROPOSED_DEFAULT_GRID);
    assert_eq!(study.hero_grid, recommend_hero(&study.rows));
    assert_eq!(recommend_hero(&study.rows), HERO_GRID);
}
