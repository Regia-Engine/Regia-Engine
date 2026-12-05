// SPDX-License-Identifier: MPL-2.0
//! Visual caret steps at bidirectional run boundaries (ADR-10680, KI-AU-003; amends ADR-7208 and
//! ADR-9340): a step from the caret drawn at `x` always moves the caret on screen, in the asked
//! direction, to the next stop (never back, never over a stop), also when the caret is drawn
//! where no stop is (the other run's boundary byte, a stale position) and when two stops sit
//! 0.6 px apart. Hand-built caret maps: no font, no shaping, exact numbers.

use regia_ui::{CaretCluster, CaretLine, CaretMap};

fn cluster(start: usize, end: usize, x0: f32, x1: f32, rtl: bool) -> CaretCluster {
    CaretCluster {
        start,
        end,
        x0,
        x1,
        rtl,
    }
}

fn line(text: &str, rtl: bool, clusters: Vec<CaretCluster>) -> CaretMap {
    CaretMap {
        text: text.to_owned(),
        lines: vec![CaretLine {
            top: 0.0,
            height: 10.0,
            start: 0,
            end: text.len(),
            origin_x: 0.0,
            rtl,
            clusters,
        }],
    }
}

/// `ab` + Hebrew `אב` + `cd` in a left-to-right paragraph, 10 px a letter. Screen order:
/// `a b ב א c d`. Stops: (0, 0) (10, 1) (20, 2) (30, 4) (40, 6) (50, 7) (60, 8).
fn mixed_ltr() -> CaretMap {
    let text = "abאבcd";
    line(
        text,
        false,
        vec![
            cluster(0, 1, 0.0, 10.0, false),
            cluster(1, 2, 10.0, 20.0, false),
            cluster(2, 4, 30.0, 40.0, true),
            cluster(4, 6, 20.0, 30.0, true),
            cluster(6, 7, 40.0, 50.0, false),
            cluster(7, 8, 50.0, 60.0, false),
        ],
    )
}

/// The stops are what the test assumes (the base of every case below).
#[test]
fn the_mixed_line_has_one_stop_per_screen_position() {
    let xs: Vec<(f32, usize)> = mixed_ltr().visual_stops(0);
    assert_eq!(
        xs,
        vec![
            (0.0, 0),
            (10.0, 1),
            (20.0, 2),
            (30.0, 4),
            (40.0, 6),
            (50.0, 7),
            (60.0, 8)
        ]
    );
}

/// A caret drawn between two stops (x = 35, where no stop is) for a byte whose own stop is far
/// away (byte 2's stop is at x = 20): Right goes to the first stop right of the caret (x = 40)
/// and Left to the first stop left of it (x = 30). Before the fix the step started from byte 2's
/// own stop, so Right went to x = 30 (left of the caret: the wrong way) and Left to x = 10 (over
/// two stops).
#[test]
fn a_caret_between_stops_steps_to_its_screen_neighbors() {
    let map = mixed_ltr();
    assert_eq!(
        map.visual_step(2, 35.0, true),
        Some((40.0, 6)),
        "Right from x = 35"
    );
    assert_eq!(
        map.visual_step(2, 35.0, false),
        Some((30.0, 4)),
        "Left from x = 35"
    );
    // A caret at a stop steps as before (control).
    assert_eq!(map.visual_step(2, 20.0, true), Some((30.0, 4)));
    assert_eq!(map.visual_step(2, 20.0, false), Some((10.0, 1)));
    // Past the line's edges there is no visual step.
    assert_eq!(map.visual_step(8, 60.0, true), None);
    assert_eq!(map.visual_step(0, 0.0, false), None);
}

/// Every visual step from every caret position on the line, stop or between stops, moves the
/// caret on screen in the asked direction to the nearest stop that way.
#[test]
fn every_visual_step_moves_the_caret_one_stop_on_screen() {
    let map = mixed_ltr();
    let stops = map.visual_stops(0);
    for byte in [0usize, 1, 2, 4, 6, 7, 8] {
        for tenth in 0..=600 {
            let x = tenth as f32 / 10.0;
            for right in [true, false] {
                // At a stop (within the 0.5 px same-position tolerance) the step goes to the
                // neighbor stop; between stops, to the first stop past `x` that way.
                let at = stops.iter().position(|s| (s.0 - x).abs() < 0.5);
                let want = match at {
                    Some(i) if right => stops.get(i + 1).copied(),
                    Some(i) => i.checked_sub(1).and_then(|j| stops.get(j)).copied(),
                    None if right => stops.iter().find(|s| s.0 > x).copied(),
                    None => stops.iter().rev().find(|s| s.0 < x).copied(),
                };
                let got = map.visual_step(byte, x, right);
                assert_eq!(got, want, "byte {byte} at x {x}, right {right}");
                if let Some(g) = got {
                    assert!(
                        if right { g.0 > x } else { g.0 < x } || at.is_some(),
                        "byte {byte} at x {x}, right {right}: moved the wrong way to {g:?}"
                    );
                }
            }
        }
    }
}

/// Two stops 0.6 px apart (a 0.6 px wide cluster between `a` and `b`) are two screen positions.
/// A caret drawn at the second (x = 10.6) for the first one's byte stepped Right to x = 10.6,
/// where it already was: the hint match took 0.6 px as "at its own stop" (0.75 px) while the
/// stops' dedup kept the two apart (0.5 px). One tolerance now: the step moves to x = 20.6.
#[test]
fn a_step_from_a_caret_drawn_at_a_close_neighbor_stop_moves() {
    let map = line(
        "axb",
        false,
        vec![
            cluster(0, 1, 0.0, 10.0, false),
            cluster(1, 2, 10.0, 10.6, false),
            cluster(2, 3, 10.6, 20.6, false),
        ],
    );
    assert_eq!(
        map.visual_stops(0),
        vec![(0.0, 0), (10.0, 1), (10.6, 2), (20.6, 3)]
    );
    let step = map.visual_step(1, 10.6, true);
    assert_eq!(step, Some((20.6, 3)), "Right from the caret at x = 10.6");
    let back = map.visual_step(2, 10.0, false);
    assert_eq!(back, Some((0.0, 0)), "Left from the caret at x = 10.0");
}

/// A visual word step from a caret drawn between stops starts at the first stop past it too:
/// in `ab אב cd` (spaces 10 px) the caret drawn at x = 45 inside the Hebrew word, for the byte of
/// the space before it, steps Right to the Hebrew word's right edge (x = 50), not back to its
/// left edge.
#[test]
fn a_word_step_from_between_stops_goes_the_asked_way() {
    // Screen: a b _ ב א _ c d ; bytes: a0 b1 _2 א3-4 ב5-6 _7 c8 d9 (end 10).
    let text = "ab אב cd";
    let map = line(
        text,
        false,
        vec![
            cluster(0, 1, 0.0, 10.0, false),
            cluster(1, 2, 10.0, 20.0, false),
            cluster(2, 3, 20.0, 30.0, false),
            cluster(3, 5, 40.0, 50.0, true),
            cluster(5, 7, 30.0, 40.0, true),
            cluster(7, 8, 50.0, 60.0, false),
            cluster(8, 9, 60.0, 70.0, false),
            cluster(9, 10, 70.0, 80.0, false),
        ],
    );
    let right = map.visual_word_step(3, 45.0, true).expect("a step right");
    assert!(right.0 > 45.0, "Ctrl+Right from x = 45 went to {right:?}");
    assert_eq!(right.0, 50.0, "the Hebrew word's right edge");
    let left = map.visual_word_step(3, 45.0, false).expect("a step left");
    assert!(left.0 < 45.0, "Ctrl+Left from x = 45 went to {left:?}");
    assert_eq!(left.0, 30.0, "the Hebrew word's left edge");
}
