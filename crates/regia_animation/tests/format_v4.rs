// SPDX-License-Identifier: MPL-2.0
//! Tests for `cooked-clip` v4 and `animedit` v2 fold (ADR-14432: ANI-02 curve extrapolation and
//! ANI-06 ranged notifies).

use regia_animation::authoring::{
    ANIMEDIT_FORMAT_VERSION, AnimEditDocument, ClipEdits, EditCurve, EditPropertyTrack,
};
use regia_animation::clip::{
    AnimationClip, CLIP_FORMAT_VERSION, NamedCurve, Notify, PropertyTrack, TrackCurve, clip_migration_sources,
};
use regia_animation::curve::{Curve, CurveExtrapolation, CurveKey, CurveKeyKind};

#[test]
fn curve_extrapolation_all_five_modes_work_pre_and_post() {
    let mut curve = Curve::from(vec![
        CurveKey::new(1.0, 2.0, CurveKeyKind::Linear),
        CurveKey::new(3.0, 6.0, CurveKeyKind::Linear),
    ]);

    // Hold (default)
    assert_eq!(curve.value_at(0.0), 2.0);
    assert_eq!(curve.value_at(5.0), 6.0);

    // Linear: slope is (6 - 2) / (3 - 1) = 2.0
    curve.pre = CurveExtrapolation::Linear;
    curve.post = CurveExtrapolation::Linear;
    assert!((curve.value_at(0.0) - 0.0).abs() < 1e-5);
    assert!((curve.value_at(4.0) - 8.0).abs() < 1e-5);

    // Loop: span is 2.0, t=4.0 maps to t=2.0 -> value 4.0; t=0.0 maps to t=2.0 -> value 4.0
    curve.pre = CurveExtrapolation::Loop;
    curve.post = CurveExtrapolation::Loop;
    assert!((curve.value_at(0.0) - 4.0).abs() < 1e-5);
    assert!((curve.value_at(4.0) - 4.0).abs() < 1e-5);

    // LoopWithOffset: delta per cycle = 4.0; cycle +1 at t=4.0 -> 4.0 + 4.0 = 8.0; cycle -1 at t=0.0 -> 4.0 - 4.0 = 0.0
    curve.pre = CurveExtrapolation::LoopWithOffset;
    curve.post = CurveExtrapolation::LoopWithOffset;
    assert!((curve.value_at(0.0) - 0.0).abs() < 1e-5);
    assert!((curve.value_at(4.0) - 8.0).abs() < 1e-5);

    // PingPong: odd cycle mirrors [1, 3]; t=3.5 -> mirrored t=2.5 -> value 5.0; t=0.5 -> mirrored t=1.5 -> value 3.0
    curve.pre = CurveExtrapolation::PingPong;
    curve.post = CurveExtrapolation::PingPong;
    assert!((curve.value_at(0.5) - 3.0).abs() < 1e-5);
    assert!((curve.value_at(3.5) - 5.0).abs() < 1e-5);
}

#[test]
fn cooked_clip_v4_ranged_notifies_and_curve_extrapolation_round_trip() {
    assert_eq!(CLIP_FORMAT_VERSION, 4);
    assert_eq!(clip_migration_sources(), vec![1, 2, 3]);

    let mut clip = AnimationClip {
        name: "attack".to_string(),
        duration: 1.5,
        sample_rate: 30.0,
        tracks: Vec::new(),
        morph_tracks: Vec::new(),
        notifies: vec![
            Notify {
                time: 0.1,
                name: "swing_start".to_string(),
                payload: None,
                duration: None,
            },
            Notify {
                time: 0.25,
                name: "hitbox_active".to_string(),
                payload: Some("heavy".to_string()),
                duration: Some(0.4),
            },
        ],
        curves: vec![NamedCurve {
            name: "trail".to_string(),
            curve: TrackCurve::Animated {
                times: vec![0.0, 1.0],
                values: vec![0.0, 1.0],
                exact_rotation: false,
            },
            pre: CurveExtrapolation::Hold,
            post: CurveExtrapolation::PingPong,
        }],
        property_tracks: vec![PropertyTrack {
            path: "Light.intensity".to_string(),
            curve: TrackCurve::Animated {
                times: vec![0.0, 1.0],
                values: vec![1.0, 3.0],
                exact_rotation: false,
            },
            pre: CurveExtrapolation::Linear,
            post: CurveExtrapolation::LoopWithOffset,
        }],
        root_motion: None,
        node_animation: None,
    };

    assert!(!clip.notifies[0].is_ranged());
    assert!(clip.notifies[1].is_ranged());
    assert!((clip.notifies[1].end_time() - 0.65).abs() < 1e-6);
    assert!((clip.curves[0].sample(1.25) - 0.75).abs() < 1e-5);
    assert!((clip.property_tracks[0].sample(1.5) - 4.0).abs() < 1e-5);

    let payload = clip.to_cooked_payload().expect("encode v4");
    let (version, decoded) = AnimationClip::decode_cooked_payload(&payload).expect("decode v4");
    assert_eq!(version, CLIP_FORMAT_VERSION);
    assert_eq!(decoded, clip);

    // Patching header to v5 must be refused.
    let mut future = payload.clone();
    future[4..8].copy_from_slice(&(CLIP_FORMAT_VERSION + 1).to_le_bytes());
    assert!(AnimationClip::from_cooked_payload(&future).is_err());

    // Authoring sidecar v3 fold round-trips ranged notifies and curve extrapolation.
    let mut curve = Curve::from(vec![
        CurveKey::new(0.0, 0.0, CurveKeyKind::Linear),
        CurveKey::new(1.0, 2.0, CurveKeyKind::Linear),
    ]);
    curve.pre = CurveExtrapolation::Linear;
    curve.post = CurveExtrapolation::Loop;
    let doc = AnimEditDocument {
        format_version: ANIMEDIT_FORMAT_VERSION,
        sockets: Vec::new(),
        ik_chains: Vec::new(),
        clips: vec![ClipEdits {
            clip: "attack".to_string(),
            notifies: clip.notifies.clone(),
            curves: vec![EditCurve {
                name: "trail".to_string(),
                curve: curve.clone(),
                handles: Vec::new(),
            }],
            property_tracks: vec![EditPropertyTrack {
                path: "Light.intensity".to_string(),
                curve,
                handles: Vec::new(),
            }],
            root_motion: None,
            trim_end: None,
            time_scale: None,
        }],
    };
    let ron = doc.to_ron_string().expect("serialize animedit v3");
    let parsed = AnimEditDocument::from_ron_str(&ron).expect("parse animedit v3");
    assert_eq!(parsed, doc);
    assert!(parsed.apply_to_clip(&mut clip));
    assert_eq!(clip.curves[0].pre, CurveExtrapolation::Linear);
    assert_eq!(clip.curves[0].post, CurveExtrapolation::Loop);
}
