// SPDX-License-Identifier: MPL-2.0
//! Acceptance tests for `.motiondb.ron` v3 custom feature channels (ADR-15976):
//! - scalar and vector custom channels cooked with the same per-feature normalization as existing
//!   features,
//! - runtime query values and per-channel weights (weight 1 picks nearest channel value; weight 0
//!   or no channels equals the v2 baseline bit for bit),
//! - v2 source byte-identical cooked output and v3 cooked round-trip,
//! - determinism across repeated builds, cooks and searches,
//! - matcher integration, weight overlays and invalid-query refusal.

use regia_animation::clip::{AnimationClip, JointTrack, TrackCurve};
use regia_animation::motion_matching::{
    CustomFeatureChannel, CustomFeatureQuery, CustomFeatureValue, EntrySource, Exclusion, MatcherSettings,
    MotionDatabase, MotionDatabaseSource, MotionMatchError, MotionMatcher, NormalizationSource,
    SampleWeightsSource, SchemaSource, SearchMethod, TrajectoryPoint, WeightsSource,
};
use regia_animation::pose::translated;
use regia_animation::skeleton::Skeleton;
use regia_core::math::{Quat, Vec3};

fn rig() -> Skeleton {
    Skeleton::from_local_bind(
        vec!["root".into(), "foot_l".into(), "foot_r".into()],
        vec![None, Some(0), Some(0)],
        vec![
            translated(Vec3::ZERO),
            translated(Vec3::new(-0.1, 0.0, 0.0)),
            translated(Vec3::new(0.1, 0.0, 0.0)),
        ],
    )
    .expect("skeleton")
}

fn straight_clip(name: &str, speed: f32) -> AnimationClip {
    let times: Vec<f32> = (0..=30).map(|k| k as f32 / 30.0).collect();
    let mut clip = AnimationClip::empty(name, 1.0);
    clip.tracks.push(JointTrack {
        joint: 0,
        translations: TrackCurve::Animated {
            times: times.clone(),
            values: times.iter().map(|&t| Vec3::new(0.0, 0.0, speed * t)).collect(),
            exact_rotation: false,
        },
        rotations: TrackCurve::Static(Quat::IDENTITY),
        scales: TrackCurve::Static(Vec3::ONE),
    });
    for (joint, side) in [(1u32, 1.0f32), (2, -1.0)] {
        clip.tracks.push(JointTrack {
            joint,
            translations: TrackCurve::Animated {
                times: times.clone(),
                values: times
                    .iter()
                    .map(|&t| Vec3::new(-0.1 * side, 0.0, side * 0.3 * (std::f32::consts::TAU * t).sin()))
                    .collect(),
                exact_rotation: false,
            },
            rotations: TrackCurve::Static(Quat::IDENTITY),
            scales: TrackCurve::Static(Vec3::ONE),
        });
    }
    clip
}

fn two_clip_source(
    normalization: NormalizationSource,
    clip_a_features: Vec<CustomFeatureChannel>,
    clip_b_features: Vec<CustomFeatureChannel>,
) -> MotionDatabaseSource {
    MotionDatabaseSource {
        format_version: 3,
        skeleton: "rig.skeleton".into(),
        schema: SchemaSource {
            root_joint: "root".into(),
            forward: [0.0, 0.0, 1.0],
            feet: vec!["foot_l".into(), "foot_r".into()],
            trajectory_times: vec![1.0 / 3.0, 2.0 / 3.0, 1.0],
            history_times: Vec::new(),
            sample_rate: 30.0,
            weights: WeightsSource::default(),
            normalization,
            pose_joints: Vec::new(),
            sample_weights: SampleWeightsSource::default(),
            contacts: None,
        },
        tags: vec!["clip_a".into(), "clip_b".into()],
        mirror_pairs: vec![("foot_l".into(), "foot_r".into())],
        entries: vec![
            EntrySource {
                clip: "a.clip".into(),
                looping: true,
                tags: vec!["clip_a".into()],
                mirrored: false,
                trim: (0.0, 0.0),
                spans: Vec::new(),
                distance_matched: false,
                custom_features: clip_a_features,
            },
            EntrySource {
                clip: "b.clip".into(),
                looping: true,
                tags: vec!["clip_b".into()],
                mirrored: false,
                trim: (0.0, 0.0),
                spans: Vec::new(),
                distance_matched: false,
                custom_features: clip_b_features,
            },
        ],
    }
}

fn straight_trajectory(speed: f32) -> Vec<TrajectoryPoint> {
    [1.0 / 3.0, 2.0 / 3.0, 1.0]
        .into_iter()
        .map(|t| TrajectoryPoint::ahead(speed * t))
        .collect()
}

#[test]
fn scalar_custom_channel_is_cooked_into_feature_vectors_and_round_trips() {
    let skeleton = rig();
    let clip_a = straight_clip("slow", 2.0);
    let clip_b = straight_clip("fast", 2.0);
    let baseline_src = two_clip_source(NormalizationSource::GroupDeviation, Vec::new(), Vec::new());
    let custom_src = two_clip_source(
        NormalizationSource::GroupDeviation,
        vec![CustomFeatureChannel {
            name: "speed".into(),
            value: CustomFeatureValue::Scalar(1.0),
            weight: 1.0,
        }],
        vec![CustomFeatureChannel {
            name: "speed".into(),
            value: CustomFeatureValue::Scalar(5.0),
            weight: 1.0,
        }],
    );

    let lookup = |path: &str| match path {
        "a.clip" => Some(&clip_a),
        "b.clip" => Some(&clip_b),
        _ => None,
    };
    let baseline = baseline_src.build(&skeleton, lookup).expect("baseline build");
    let built = custom_src.build(&skeleton, lookup).expect("custom build");

    assert_eq!(
        built.dimensions(),
        baseline.dimensions() + 1,
        "scalar custom channel `speed` must add 1 dimension to the cooked feature vector"
    );
    assert_eq!(built.schema().custom_channels.len(), 1);
    assert_eq!(built.schema().custom_channels[0].name, "speed");
    assert!(!built.schema().custom_channels[0].is_vector);
    assert_eq!(built.schema().custom_channels[0].dims, 1);

    let payload = built.to_cooked_payload().expect("cook payload");
    let loaded = MotionDatabase::from_cooked_payload(&payload).expect("reload cooked payload");
    assert_eq!(loaded.dimensions(), baseline.dimensions() + 1);
    assert_eq!(loaded.content_hash(), built.content_hash());
    assert_eq!(loaded.schema().custom_channels, built.schema().custom_channels);
    assert_eq!(
        loaded.frame_custom_feature(0, "speed"),
        Some(CustomFeatureValue::Scalar(1.0))
    );
    assert_eq!(
        loaded.frame_custom_feature(loaded.clips()[1].start, "speed"),
        Some(CustomFeatureValue::Scalar(5.0))
    );
}

#[test]
fn scalar_channel_weight_one_picks_nearest_and_weight_zero_matches_v2_baseline() {
    let skeleton = rig();
    // Same locomotion geometry on both clips so the scalar custom channel alone separates them,
    // plus a second check with distinct locomotion speeds so the v2 baseline has a non-tie winner.
    let clip_a = straight_clip("slow", 2.0);
    let clip_b = straight_clip("fast", 2.0);
    let lookup = |path: &str| match path {
        "a.clip" => Some(&clip_a),
        "b.clip" => Some(&clip_b),
        _ => None,
    };
    let baseline = two_clip_source(NormalizationSource::GroupDeviation, Vec::new(), Vec::new())
        .build(&skeleton, lookup)
        .expect("baseline");
    let db = two_clip_source(
        NormalizationSource::GroupDeviation,
        vec![CustomFeatureChannel {
            name: "speed".into(),
            value: CustomFeatureValue::Scalar(1.0),
            weight: 1.0,
        }],
        vec![CustomFeatureChannel {
            name: "speed".into(),
            value: CustomFeatureValue::Scalar(5.0),
            weight: 1.0,
        }],
    )
    .build(&skeleton, lookup)
    .expect("custom db");
    let cooked = MotionDatabase::from_cooked_payload(&db.to_cooked_payload().expect("cook")).expect("load");

    let traj = straight_trajectory(2.0);
    let base_query = baseline.query_with_mean_pose(&traj);
    let base_hit = baseline
        .search_query(&base_query, Exclusion::NONE, SearchMethod::Auto)
        .expect("base search")
        .expect("hit");
    assert_eq!(baseline.frame(base_hit.frame).expect("frame").clip, 0);

    for candidate_db in [&db, &cooked] {
        // Weight 1.0 with speed near clip B (5.0) picks clip B across all search methods.
        let mut q_fast = candidate_db.query_with_mean_pose(&traj);
        q_fast.custom_features = vec![CustomFeatureQuery::scalar("speed", 4.8, 1.0)];
        for method in [SearchMethod::BruteForce, SearchMethod::KdTree, SearchMethod::Auto] {
            let hit = candidate_db
                .search_query(&q_fast, Exclusion::NONE, method)
                .expect("search")
                .expect("hit");
            assert_eq!(
                candidate_db.frame(hit.frame).expect("frame").clip,
                1,
                "{method:?}: speed=4.8 weight=1 picks clip B"
            );
        }

        // Weight 1.0 with speed near clip A (1.0) picks clip A.
        let mut q_slow = candidate_db.query_with_mean_pose(&traj);
        q_slow.custom_features = vec![CustomFeatureQuery::scalar("speed", 1.2, 1.0)];
        let hit_slow = candidate_db
            .search_query(&q_slow, Exclusion::NONE, SearchMethod::KdTree)
            .expect("search")
            .expect("hit");
        assert_eq!(candidate_db.frame(hit_slow.frame).expect("frame").clip, 0);

        // Weight 0.0 matches the v2 baseline frame and cost bit for bit.
        let mut q_zero = candidate_db.query_with_mean_pose(&traj);
        q_zero.custom_features = vec![CustomFeatureQuery::scalar("speed", 5.0, 0.0)];
        let hit_zero = candidate_db
            .search_query(&q_zero, Exclusion::NONE, SearchMethod::Auto)
            .expect("search")
            .expect("hit");
        assert_eq!(hit_zero.frame, base_hit.frame);
        assert_eq!(hit_zero.cost.to_bits(), base_hit.cost.to_bits());

        // No custom channels in query also matches the v2 baseline frame and cost bit for bit.
        let q_none = candidate_db.query_with_mean_pose(&traj);
        let hit_none = candidate_db
            .search_query(&q_none, Exclusion::NONE, SearchMethod::Auto)
            .expect("search")
            .expect("hit");
        assert_eq!(hit_none.frame, base_hit.frame);
        assert_eq!(hit_none.cost.to_bits(), base_hit.cost.to_bits());
    }

    // Distinct locomotion speeds (walk 1.5 vs run 4.0) with unequal clip lengths: weight 0 must
    // still match the v2 baseline bit for bit even though the channel mean is asymmetric.
    let walk = straight_clip("walk", 1.5);
    let mut run = straight_clip("run", 4.0);
    run.duration = 0.6;
    let asym_lookup = |path: &str| match path {
        "a.clip" => Some(&walk),
        "b.clip" => Some(&run),
        _ => None,
    };
    let asym_base = two_clip_source(NormalizationSource::GroupDeviation, Vec::new(), Vec::new())
        .build(&skeleton, asym_lookup)
        .expect("asym base");
    let asym_custom = two_clip_source(
        NormalizationSource::GroupDeviation,
        vec![CustomFeatureChannel {
            name: "speed".into(),
            value: CustomFeatureValue::Scalar(1.0),
            weight: 1.0,
        }],
        vec![CustomFeatureChannel {
            name: "speed".into(),
            value: CustomFeatureValue::Scalar(9.0),
            weight: 1.0,
        }],
    )
    .build(&skeleton, asym_lookup)
    .expect("asym custom");

    let walk_traj = straight_trajectory(1.5);
    let base_pick = asym_base
        .search_query(
            &asym_base.query_with_mean_pose(&walk_traj),
            Exclusion::NONE,
            SearchMethod::Auto,
        )
        .expect("base")
        .expect("hit");
    assert_eq!(asym_base.frame(base_pick.frame).expect("frame").clip, 0);

    let mut q_zero = asym_custom.query_with_mean_pose(&walk_traj);
    q_zero.custom_features = vec![CustomFeatureQuery::scalar("speed", 9.0, 0.0)];
    let zero_pick = asym_custom
        .search_query(&q_zero, Exclusion::NONE, SearchMethod::Auto)
        .expect("zero")
        .expect("hit");
    assert_eq!(zero_pick.frame, base_pick.frame);
    assert_eq!(zero_pick.cost.to_bits(), base_pick.cost.to_bits());
}

#[test]
fn vector_custom_channel_is_cooked_into_feature_vectors_and_round_trips() {
    let skeleton = rig();
    let clip_a = straight_clip("left", 2.0);
    let clip_b = straight_clip("right", 2.0);
    let lookup = |path: &str| match path {
        "a.clip" => Some(&clip_a),
        "b.clip" => Some(&clip_b),
        _ => None,
    };

    for mode in [
        NormalizationSource::GroupDeviation,
        NormalizationSource::PerDimension,
        NormalizationSource::None,
    ] {
        let baseline = two_clip_source(mode, Vec::new(), Vec::new())
            .build(&skeleton, lookup)
            .expect("baseline build");
        let built = two_clip_source(
            mode,
            vec![CustomFeatureChannel {
                name: "aim_dir".into(),
                value: CustomFeatureValue::Vector(vec![-1.0, 0.0, 0.0]),
                weight: 1.0,
            }],
            vec![CustomFeatureChannel {
                name: "aim_dir".into(),
                value: CustomFeatureValue::Vector(vec![1.0, 0.0, 0.0]),
                weight: 1.0,
            }],
        )
        .build(&skeleton, lookup)
        .expect("custom build");

        assert_eq!(
            built.dimensions(),
            baseline.dimensions() + 3,
            "3D vector custom channel `aim_dir` must add 3 dimensions ({mode:?})"
        );
        let payload = built.to_cooked_payload().expect("cook payload");
        let loaded = MotionDatabase::from_cooked_payload(&payload).expect("reload cooked payload");
        assert_eq!(loaded.dimensions(), baseline.dimensions() + 3);
        assert_eq!(loaded.content_hash(), built.content_hash());

        let traj = straight_trajectory(2.0);
        let base_hit = baseline
            .search_query(
                &baseline.query_with_mean_pose(&traj),
                Exclusion::NONE,
                SearchMethod::Auto,
            )
            .expect("base")
            .expect("hit");

        let mut q_right = loaded.query_with_mean_pose(&traj);
        q_right.custom_features = vec![CustomFeatureQuery::vector("aim_dir", vec![0.9, 0.0, 0.1], 1.0)];
        let hit_right = loaded
            .search_query(&q_right, Exclusion::NONE, SearchMethod::KdTree)
            .expect("right")
            .expect("hit");
        assert_eq!(
            loaded.frame(hit_right.frame).expect("frame").clip,
            1,
            "{mode:?}: vector channel near clip B picks clip B"
        );

        let mut q_left = loaded.query_with_mean_pose(&traj);
        q_left.custom_features = vec![CustomFeatureQuery::vector("aim_dir", vec![-0.9, 0.0, 0.1], 1.0)];
        let hit_left = loaded
            .search_query(&q_left, Exclusion::NONE, SearchMethod::KdTree)
            .expect("left")
            .expect("hit");
        assert_eq!(
            loaded.frame(hit_left.frame).expect("frame").clip,
            0,
            "{mode:?}: vector channel near clip A picks clip A"
        );

        let mut q_zero = loaded.query_with_mean_pose(&traj);
        q_zero.custom_features = vec![CustomFeatureQuery::vector("aim_dir", vec![1.0, 0.0, 0.0], 0.0)];
        let hit_zero = loaded
            .search_query(&q_zero, Exclusion::NONE, SearchMethod::Auto)
            .expect("zero")
            .expect("hit");
        assert_eq!(hit_zero.frame, base_hit.frame);
        assert_eq!(hit_zero.cost.to_bits(), base_hit.cost.to_bits());
    }
}

#[test]
fn search_and_cooking_with_custom_channels_are_deterministic_across_runs() {
    let skeleton = rig();
    let clip_a = straight_clip("a", 1.5);
    let clip_b = straight_clip("b", 3.5);
    let lookup = |path: &str| match path {
        "a.clip" => Some(&clip_a),
        "b.clip" => Some(&clip_b),
        _ => None,
    };
    let build_once = || {
        two_clip_source(
            NormalizationSource::GroupDeviation,
            vec![
                CustomFeatureChannel {
                    name: "speed".into(),
                    value: CustomFeatureValue::Scalar(1.5),
                    weight: 1.0,
                },
                CustomFeatureChannel {
                    name: "aim_dir".into(),
                    value: CustomFeatureValue::Vector(vec![0.0, 0.0, 1.0]),
                    weight: 0.75,
                },
            ],
            vec![
                CustomFeatureChannel {
                    name: "speed".into(),
                    value: CustomFeatureValue::Scalar(4.0),
                    weight: 1.0,
                },
                CustomFeatureChannel {
                    name: "aim_dir".into(),
                    value: CustomFeatureValue::Vector(vec![1.0, 0.0, 0.0]),
                    weight: 0.75,
                },
            ],
        )
        .build(&skeleton, lookup)
        .expect("build")
    };

    let db1 = build_once();
    let db2 = build_once();
    let p1 = db1.to_cooked_payload().expect("cook 1");
    let p2 = db2.to_cooked_payload().expect("cook 2");
    assert_eq!(p1, p2, "cooked payload bytes must be deterministic");
    assert_eq!(db1.content_hash(), db2.content_hash());

    let traj = straight_trajectory(2.5);
    for custom in [
        vec![
            CustomFeatureQuery::scalar("speed", 3.8, 1.0),
            CustomFeatureQuery::vector("aim_dir", vec![0.8, 0.0, 0.2], 0.75),
        ],
        vec![CustomFeatureQuery::scalar("speed", 3.8, 2.5)],
        vec![CustomFeatureQuery::scalar("speed", 3.8, 0.0)],
        Vec::new(),
    ] {
        let mut q1 = db1.query_with_mean_pose(&traj);
        q1.custom_features = custom.clone();
        let mut q2 = db2.query_with_mean_pose(&traj);
        q2.custom_features = custom;
        for method in [SearchMethod::BruteForce, SearchMethod::KdTree, SearchMethod::Auto] {
            let h1 = db1
                .search_query(&q1, Exclusion::NONE, method)
                .expect("h1")
                .expect("hit");
            let h2 = db2
                .search_query(&q2, Exclusion::NONE, method)
                .expect("h2")
                .expect("hit");
            assert_eq!(h1.frame, h2.frame);
            assert_eq!(h1.cost.to_bits(), h2.cost.to_bits());
        }
    }
}

#[test]
fn matcher_overlays_edge_cases_and_invalid_queries() {
    let skeleton = rig();
    let clip_a = straight_clip("a", 2.0);
    let clip_b = straight_clip("b", 2.0);
    let lookup = |path: &str| match path {
        "a.clip" => Some(&clip_a),
        "b.clip" => Some(&clip_b),
        _ => None,
    };

    // Clip B omits `style` (defaults to 0.0) and is mirrored (mirrored range inherits values).
    let mut src = two_clip_source(
        NormalizationSource::GroupDeviation,
        vec![
            CustomFeatureChannel {
                name: "style".into(),
                value: CustomFeatureValue::Scalar(1.0),
                weight: 1.0,
            },
            CustomFeatureChannel {
                name: "const_ch".into(),
                value: CustomFeatureValue::Scalar(3.0),
                weight: 1.0,
            },
        ],
        vec![CustomFeatureChannel {
            name: "const_ch".into(),
            value: CustomFeatureValue::Scalar(3.0),
            weight: 1.0,
        }],
    );
    src.entries[0].mirrored = true;
    let db = src.build(&skeleton, lookup).expect("build");
    assert_eq!(db.clips().len(), 3, "clip A, clip A mirrored, clip B");
    assert_eq!(
        db.frame_custom_feature(db.clips()[1].start, "style"),
        Some(CustomFeatureValue::Scalar(1.0)),
        "mirrored range inherits source entry custom feature"
    );
    assert_eq!(
        db.frame_custom_feature(db.clips()[2].start, "style"),
        Some(CustomFeatureValue::Scalar(0.0)),
        "omitted channel defaults to 0.0"
    );

    // Matcher uses `custom_features` on update and exposes per-channel costs in candidate report.
    let traj = straight_trajectory(2.0);
    let mut matcher = MotionMatcher::new(MatcherSettings::default());
    matcher.custom_features = vec![CustomFeatureQuery::scalar("style", 0.0, 2.0)];
    let step = matcher.update(&db, &traj, 0.0).expect("first pick");
    assert_eq!(step.playback.clip, 2, "style=0.0 selects clip B (default 0.0)");
    let report = matcher.candidate_report(&db, 4).expect("report");
    assert!(!report.rows.is_empty());
    let costs = matcher
        .custom_channel_costs(&db, step.playback.frame)
        .expect("channel costs");
    assert_eq!(costs.len(), 2);

    // Weight overlay adjusts build weights and forces scan when moved far.
    let overlay = db
        .with_custom_channel_weights(&[("style", 3.0)])
        .expect("overlay");
    assert!(overlay.forces_brute_force());

    // Invalid queries return typed errors without panicking.
    let mut bad = db.query_with_mean_pose(&traj);
    bad.custom_features = vec![CustomFeatureQuery::scalar("missing", 1.0, 1.0)];
    assert!(matches!(
        db.search_query(&bad, Exclusion::NONE, SearchMethod::Auto),
        Err(MotionMatchError::BadCustomFeature(_))
    ));

    bad.custom_features = vec![CustomFeatureQuery::vector("style", vec![1.0, 2.0], 1.0)];
    assert!(matches!(
        db.search_query(&bad, Exclusion::NONE, SearchMethod::Auto),
        Err(MotionMatchError::BadCustomFeature(_))
    ));

    bad.custom_features = vec![CustomFeatureQuery::scalar("style", f32::NAN, 1.0)];
    assert!(matches!(
        db.search_query(&bad, Exclusion::NONE, SearchMethod::Auto),
        Err(MotionMatchError::NonFiniteQuery)
    ));

    bad.custom_features = vec![CustomFeatureQuery::scalar("style", 1.0, -0.5)];
    assert!(matches!(
        db.search_query(&bad, Exclusion::NONE, SearchMethod::Auto),
        Err(MotionMatchError::BadCustomFeature(_))
    ));

    bad.custom_features = vec![
        CustomFeatureQuery::scalar("style", 1.0, 1.0),
        CustomFeatureQuery::scalar("style", 0.5, 1.0),
    ];
    assert!(matches!(
        db.search_query(&bad, Exclusion::NONE, SearchMethod::Auto),
        Err(MotionMatchError::BadCustomFeature(_))
    ));
}

#[test]
fn v5_custom_features_fixture_round_trips() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../regia_agent/tests/fixtures/format-corpus/motiondb-cooked/v5-custom-features.bin");
    let skeleton = rig();
    let clip_a = straight_clip("slow", 2.0);
    let clip_b = straight_clip("fast", 2.0);
    let lookup = |p: &str| match p {
        "a.clip" => Some(&clip_a),
        "b.clip" => Some(&clip_b),
        _ => None,
    };
    let built = two_clip_source(
        NormalizationSource::GroupDeviation,
        vec![
            CustomFeatureChannel {
                name: "speed".into(),
                value: CustomFeatureValue::Scalar(1.0),
                weight: 1.0,
            },
            CustomFeatureChannel {
                name: "aim_dir".into(),
                value: CustomFeatureValue::Vector(vec![-1.0, 0.0, 0.0]),
                weight: 0.75,
            },
        ],
        vec![
            CustomFeatureChannel {
                name: "speed".into(),
                value: CustomFeatureValue::Scalar(5.0),
                weight: 1.0,
            },
            CustomFeatureChannel {
                name: "aim_dir".into(),
                value: CustomFeatureValue::Vector(vec![1.0, 0.0, 0.0]),
                weight: 0.75,
            },
        ],
    )
    .build(&skeleton, lookup)
    .expect("build");
    if std::env::var_os("REGIA_BLESS_FORMAT_CORPUS").is_some() {
        std::fs::write(&path, built.to_cooked_payload().expect("cook")).expect("write fixture");
    }
    let bytes = std::fs::read(&path).expect("read v5-custom-features.bin");
    let loaded = MotionDatabase::from_cooked_payload(&bytes).expect("load the fixture");
    assert_eq!(loaded.schema().custom_channels.len(), 2);
    assert_eq!(loaded.to_cooked_payload().expect("re-encode"), bytes);
    let traj = straight_trajectory(2.0);
    let mut query = loaded.query_with_mean_pose(&traj);
    query.custom_features = vec![CustomFeatureQuery::scalar("speed", 5.0, 1.0)];
    let hit = loaded
        .search_query(&query, Exclusion::NONE, SearchMethod::Auto)
        .expect("search")
        .expect("hit");
    assert_eq!(loaded.frame(hit.frame).expect("frame").clip, 1);
}
