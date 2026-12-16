// SPDX-License-Identifier: MPL-2.0
//! ANI-02: every curve kind samples outside its keys through the one shared extrapolation.
//!
//! The same three linear keys are built as a curve table, a clip curve, a clip property track, a
//! sequencer float track and an editor curve. Outside the keys each must give the curve table's
//! value for every mode on both sides, near the keys and far from them (where an f32 loop count
//! rounds to the wrong repetition), and the loop period must follow the keys.

use regia_animation::clip::{NamedCurve as ClipCurve, PropertyTrack, TrackCurve};
use regia_animation::curve::{Curve, CurveExtrapolation, CurveKey, CurveKeyKind};
use regia_framework::curve_table::{
    CurveKey as TableKey, CurveTable, Extrap, NamedCurve as TableCurve, TableInterp,
};
use regia_framework::sequencer::Track;
use regia_framework::sequencer::sample::ChannelValue;

const KEYS: [(f32, f32); 3] = [(0.5, 1.0), (1.0, 3.0), (2.0, 2.0)];
const MODES: [(Extrap, CurveExtrapolation); 5] = [
    (Extrap::Hold, CurveExtrapolation::Hold),
    (Extrap::Linear, CurveExtrapolation::Linear),
    (Extrap::Cycle, CurveExtrapolation::Loop),
    (Extrap::CycleOffset, CurveExtrapolation::LoopWithOffset),
    (Extrap::PingPong, CurveExtrapolation::PingPong),
];

fn table(pre: Extrap, post: Extrap, keys: &[(f32, f32)]) -> CurveTable {
    let mut curve = TableCurve::new("c", keys.iter().map(|&(x, y)| TableKey::new(x, y)).collect());
    curve.pre = pre;
    curve.post = post;
    match CurveTable::new(TableInterp::Linear, vec![curve]) {
        Ok(table) => table,
        Err(error) => panic!("table rejected: {error:?}"),
    }
}

fn track_curve(keys: &[(f32, f32)]) -> TrackCurve<f32> {
    TrackCurve::Animated {
        times: keys.iter().map(|k| k.0).collect(),
        values: keys.iter().map(|k| k.1).collect(),
        exact_rotation: false,
    }
}

fn editor_curve(pre: CurveExtrapolation, post: CurveExtrapolation, keys: &[(f32, f32)]) -> Curve {
    let mut curve = Curve::from(
        keys.iter()
            .map(|&(x, y)| CurveKey::new(x, y, CurveKeyKind::Linear))
            .collect::<Vec<_>>(),
    );
    curve.pre = pre;
    curve.post = post;
    curve
}

fn sequencer_track(pre: CurveExtrapolation, post: CurveExtrapolation, keys: &[(f32, f32)]) -> Track {
    let keys = keys
        .iter()
        .map(|(t, v)| format!("(time: {t:?}, value: {v:?}, ease: Linear)"))
        .collect::<Vec<_>>()
        .join(", ");
    let text = format!(
        "(name: \"t\", target: \"x\", property: \"p\", keys: Float([{keys}]), pre_extrap: {}, post_extrap: {})",
        ron_mode(pre),
        ron_mode(post)
    );
    match ron::from_str(&text) {
        Ok(track) => track,
        Err(error) => panic!("track did not parse: {error}"),
    }
}

fn ron_mode(mode: CurveExtrapolation) -> &'static str {
    match mode {
        CurveExtrapolation::Hold => "Hold",
        CurveExtrapolation::Linear => "Linear",
        CurveExtrapolation::Loop => "Loop",
        CurveExtrapolation::LoopWithOffset => "LoopWithOffset",
        CurveExtrapolation::PingPong => "PingPong",
    }
}

fn float(value: ChannelValue) -> f32 {
    match value {
        ChannelValue::Float(v) => v,
        other => panic!("expected a float, got {other:?}"),
    }
}

fn close(a: f32, b: f32) -> bool {
    (a - b).abs() <= 1e-4 * (1.0 + b.abs())
}

/// Sample points outside `[0.5, 2.0]` (span 1.5): the acceptance points at 1.5 and 0.25 spans
/// before the first key and 0.25 and 2.5 spans after the last, plus points millions of spans out.
fn outside_points() -> Vec<f32> {
    let (first, last, span) = (0.5_f32, 2.0_f32, 1.5_f32);
    vec![
        first - 1.5 * span,
        first - 0.25 * span,
        last + 0.25 * span,
        last + 2.5 * span,
        first - 7.3 * span,
        last + 11.6 * span,
        -1.0e7 - 0.3,
        1.0e7 + 0.7,
        3.0e7,
        -3.3e7,
    ]
}

#[test]
fn every_curve_kind_extrapolates_like_the_curve_table() {
    let clip = track_curve(&KEYS);
    for (table_pre, pre) in MODES {
        for (table_post, post) in MODES {
            let reference = table(table_pre, table_post, &KEYS);
            let clip_curve = ClipCurve {
                name: "c".into(),
                curve: clip.clone(),
                pre,
                post,
            };
            let property = PropertyTrack {
                path: "p".into(),
                curve: clip.clone(),
                pre,
                post,
            };
            let editor = editor_curve(pre, post, &KEYS);
            let sequencer = sequencer_track(pre, post, &KEYS);
            for x in outside_points() {
                let Some(want) = reference.sample_named("c", x) else {
                    panic!("curve table lost its curve");
                };
                let got = [
                    ("clip curve", clip_curve.sample(x)),
                    ("property track", property.sample(x)),
                    ("editor curve", editor.value_at(x)),
                    ("sequencer track", float(sequencer.sample(x))),
                ];
                for (kind, value) in got {
                    assert!(
                        close(value, want),
                        "{kind} pre {pre:?} post {post:?} at {x}: {value} != curve table {want}"
                    );
                }
            }
        }
    }
}

#[test]
fn moving_the_last_key_changes_the_loop_period() {
    // Keys 0 -> 1 over [0, 1]: a quarter span past the end equals a quarter span into the keys.
    let short = editor_curve(
        CurveExtrapolation::Hold,
        CurveExtrapolation::Loop,
        &[(0.0, 0.0), (1.0, 1.0)],
    );
    assert!(close(short.value_at(1.25), short.value_at(0.25)));
    // Moving the last key to 2 makes the period 2: the value at 2.5 repeats the one at 0.5.
    let long = editor_curve(
        CurveExtrapolation::Hold,
        CurveExtrapolation::Loop,
        &[(0.0, 0.0), (2.0, 1.0)],
    );
    assert!(close(long.value_at(2.5), long.value_at(0.5)));
    assert!(!close(long.value_at(2.5), short.value_at(2.5)));
    // The same holds for the clip and table kinds, which must not cache a period either.
    let reference = table(Extrap::Hold, Extrap::Cycle, &[(0.0, 0.0), (2.0, 1.0)]);
    assert_eq!(reference.sample_named("c", 2.5), Some(0.25));
}

#[test]
fn linear_after_a_step_segment_holds_and_one_key_is_constant() {
    let mut stepped = Curve::from(vec![
        CurveKey::new(0.0, 1.0, CurveKeyKind::Linear),
        CurveKey::new(1.0, 2.0, CurveKeyKind::Constant),
        CurveKey::new(2.0, 5.0, CurveKeyKind::Constant),
    ]);
    stepped.post = CurveExtrapolation::Linear;
    assert_eq!(
        stepped.value_at(3.5),
        5.0,
        "a step into the last key leaves with zero slope"
    );

    for (_, mode) in MODES {
        let one = editor_curve(mode, mode, &[(1.0, 4.0)]);
        let clip = ClipCurve {
            name: "c".into(),
            curve: track_curve(&[(1.0, 4.0)]),
            pre: mode,
            post: mode,
        };
        let seq = sequencer_track(mode, mode, &[(1.0, 4.0)]);
        for x in [-100.0, 0.0, 0.99, 1.01, 7.0, 1.0e6] {
            assert_eq!(one.value_at(x), 4.0, "{mode:?} editor at {x}");
            assert_eq!(clip.sample(x), 4.0, "{mode:?} clip at {x}");
            assert_eq!(float(seq.sample(x)), 4.0, "{mode:?} sequencer at {x}");
        }
    }
}
