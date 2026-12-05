// SPDX-License-Identifier: MPL-2.0
//! CT-12: source and cooked clip diagnostics (ADR-8549).

#[path = "support/gltf_lint.rs"]
mod fixture;

use std::path::{Path, PathBuf};

use regia_animation::RootMotionMode;
use regia_animation::clip::{AnimationClip, JointTrack, MorphTrack, TrackCurve};
use regia_asset_pipeline::clip_lint::{
    AnimationDelivery, ClipClassPolicy, ClipLintRequest, ClipLintSettings, lint_bounded_metadata,
    lint_cooked_clip, lint_gltf_clips, parse_settings,
};
use regia_asset_pipeline::gltf_anim::{ClipOptions, ClipRange};
use regia_asset_pipeline::source_lint::{ProduceLimits, SourceDocument, SourceLintPolicy, produce, rules};
use regia_asset_pipeline::source_lint_cache::{ScanRequest, scan};
use regia_core::math::{Quat, Vec3};
use serde_json::json;

struct Temp {
    dir: PathBuf,
}

impl Temp {
    fn new(tag: &str) -> Self {
        Self {
            dir: regia_test_utils::unique_temp_dir(tag),
        }
    }

    fn write(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.dir.join(name);
        regia_test_utils::write_atomic(&path, bytes).expect("write");
        path
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

struct Channel {
    node: usize,
    path: &'static str,
    interpolation: &'static str,
    times: Vec<f32>,
    output: Vec<f32>,
    dimensions: usize,
}

fn rotation(node: usize, interpolation: &'static str, times: &[f32], quats: &[[f32; 4]]) -> Channel {
    Channel {
        node,
        path: "rotation",
        interpolation,
        times: times.to_vec(),
        output: quats.iter().flatten().copied().collect(),
        dimensions: 4,
    }
}

fn glb(channels: &[Channel], morph_target: bool) -> Vec<u8> {
    let mut document = fixture::Fixture::stretched();
    document.json["nodes"] = json!([{"name": "Body", "mesh": 0}, {"name": "Joint"}]);
    document.json["skins"] = json!([{"joints": [1]}]);
    if morph_target {
        document.json["meshes"][0]["primitives"][0]["targets"] = json!([{"POSITION": 0}]);
    }
    let mut samplers = Vec::new();
    let mut listed = Vec::new();
    for (index, channel) in channels.iter().enumerate() {
        let input = document.accessor(&channel.times, 1);
        let output = document.accessor(&channel.output, channel.dimensions);
        samplers.push(json!({
            "input": input,
            "output": output,
            "interpolation": channel.interpolation,
        }));
        listed.push(json!({
            "sampler": index,
            "target": {"node": channel.node, "path": channel.path},
        }));
    }
    if !channels.is_empty() {
        document.json["animations"] = json!([{
            "name": "walk",
            "samplers": samplers,
            "channels": listed,
        }]);
    }
    document.glb()
}

fn pair() -> Vec<f32> {
    vec![0.0, 1.0]
}

fn identity_pair() -> Vec<[f32; 4]> {
    vec![[0.0, 0.0, 0.0, 1.0], [0.0, 0.0, 0.0, 1.0]]
}

fn joint_rotation(quats: &[[f32; 4]]) -> Vec<u8> {
    glb(&[rotation(1, "LINEAR", &pair(), quats)], false)
}

fn lint_at(path: &Path, settings: &ClipLintSettings) -> regia_asset_pipeline::clip_lint::ClipLintReport {
    let report = lint_gltf_clips(path, settings).expect("lint");
    assert!(!report.rewrote_source);
    assert_eq!(
        report.work.allocations,
        report.work.channels + report.work.keys + report.work.findings
    );
    assert_eq!(report.work.channels, report.channels.len());
    assert_eq!(report.work.findings, report.findings.len());
    report
}

fn has(report: &regia_asset_pipeline::clip_lint::ClipLintReport, code: &str, location: &str) -> bool {
    report.findings.iter().any(|row| {
        row.code == code
            && row.location == location
            && row.location.contains("clip/")
            && row.location.contains("channel/")
    })
}

fn cooked_file(clip: &AnimationClip) -> Vec<u8> {
    let payload = clip.to_cooked_payload().expect("payload");
    let header = regia_asset::CookedHeader {
        format_version: regia_asset::COOKED_FORMAT_VERSION,
        type_tag: regia_animation::cooked::clip_type_tag(),
        asset_id: regia_asset::AssetId(regia_core::id::Guid::from_u128(1)),
        importer_version: 1,
        dependencies: Vec::new(),
        payload_len: u64::try_from(payload.len()).expect("len"),
    };
    regia_asset::encode_cooked_file(&header, &payload).expect("encode")
}

fn joint_clip(duration: f32, rotations: TrackCurve<Quat>) -> AnimationClip {
    let mut clip = AnimationClip::empty("walk", duration);
    clip.tracks.push(JointTrack {
        joint: 0,
        translations: TrackCurve::Static(Vec3::ZERO),
        rotations,
        scales: TrackCurve::Static(Vec3::ONE),
    });
    clip
}

#[test]
fn out_of_range_split_names_the_planned_clip_and_an_end_on_the_duration_is_clean() {
    let temp = Temp::new("clip-lint-range");
    let bytes = joint_rotation(&identity_pair());
    let path = temp.write("model.glb", &bytes);
    let before = std::fs::read(&path).expect("read");
    let far = ClipLintSettings {
        ranges: vec![ClipRange {
            name: "a".into(),
            start: 0.0,
            end: 2.0,
        }],
        ..ClipLintSettings::default()
    };
    let report = lint_at(&path, &far);
    assert!(has(
        &report,
        "clip_range_out_of_range",
        "clip/walk_a/channel/range"
    ));
    let again = lint_at(&path, &far);
    assert_eq!(report, again);
    let edge = ClipLintSettings {
        ranges: vec![ClipRange {
            name: "a".into(),
            start: 0.0,
            end: 1.0,
        }],
        ..ClipLintSettings::default()
    };
    let clean = lint_at(&path, &edge);
    assert!(
        clean
            .findings
            .iter()
            .all(|row| row.code != "clip_range_out_of_range")
    );
    assert_eq!(std::fs::read(&path).expect("read"), before);
}

#[test]
fn quaternion_sequence_and_morph_findings_use_stable_locations() {
    let temp = Temp::new("clip-lint-quat");
    let nan = f32::from_bits(0x7fc0_0000);
    let cases = [
        (
            joint_rotation(&[[nan, 0.0, 0.0, 1.0], [0.0, 0.0, 0.0, 1.0]]),
            "clip_quaternion_nonfinite",
            "clip/walk/channel/0/key/0",
        ),
        (
            joint_rotation(&[[0.0, 0.0, 0.0, 0.0], [0.0, 0.0, 0.0, 1.0]]),
            "clip_quaternion_zero",
            "clip/walk/channel/0/key/0",
        ),
        (
            joint_rotation(&[[0.0, 0.0, 0.0, 1.0], [0.0, 0.0, 0.0, 1.0]]),
            "clip_key_sequence",
            "clip/walk/channel/0/key/1",
        ),
    ];
    let decreasing = glb(&[rotation(1, "LINEAR", &[1.0, 0.5], &identity_pair())], false);
    let morph = glb(
        &[Channel {
            node: 0,
            path: "weights",
            interpolation: "LINEAR",
            times: pair(),
            output: vec![0.0, 1.0],
            dimensions: 1,
        }],
        false,
    );
    let path = temp.write("nan.glb", &cases[0].0);
    assert!(has(
        &lint_at(&path, &ClipLintSettings::default()),
        cases[0].1,
        cases[0].2
    ));
    let path = temp.write("zero.glb", &cases[1].0);
    assert!(has(
        &lint_at(&path, &ClipLintSettings::default()),
        cases[1].1,
        cases[1].2
    ));
    let path = temp.write("order.glb", &decreasing);
    assert!(has(
        &lint_at(&path, &ClipLintSettings::default()),
        cases[2].1,
        cases[2].2
    ));
    let path = temp.write("morph.glb", &morph);
    let report = lint_at(&path, &ClipLintSettings::default());
    assert!(has(&report, "clip_morph_incompatible", "clip/walk/channel/0"));
    assert!(report.findings.iter().all(|row| row.code != "clip_key_sequence"));
}

#[test]
fn a_non_unit_source_rotation_and_valid_cubic_and_morph_clips_stay_clean() {
    let temp = Temp::new("clip-lint-clean");
    let non_unit = temp.write(
        "non-unit.glb",
        &joint_rotation(&[[0.0, 0.0, 0.0, 2.0], [1.0, 0.0, 0.0, 1.0]]),
    );
    let report = lint_at(&non_unit, &ClipLintSettings::default());
    assert!(report.findings.is_empty(), "{:?}", report.findings);

    let mut cubic = Vec::new();
    for _ in 0..2 {
        cubic.extend_from_slice(&[0.0, 0.0, 0.0, 0.0]);
        cubic.extend_from_slice(&[0.0, 0.0, 0.0, 1.0]);
        cubic.extend_from_slice(&[0.0, 0.0, 0.0, 0.0]);
    }
    let quats: Vec<[f32; 4]> = cubic
        .chunks(4)
        .map(|item| [item[0], item[1], item[2], item[3]])
        .collect();
    let cubic_path = temp.write(
        "cubic.glb",
        &glb(&[rotation(1, "CUBICSPLINE", &pair(), &quats)], false),
    );
    assert!(
        lint_at(&cubic_path, &ClipLintSettings::default())
            .findings
            .is_empty()
    );

    let morph = glb(
        &[Channel {
            node: 0,
            path: "weights",
            interpolation: "LINEAR",
            times: pair(),
            output: vec![0.0, 1.0],
            dimensions: 1,
        }],
        true,
    );
    let morph_path = temp.write("morph.glb", &morph);
    assert!(
        lint_at(&morph_path, &ClipLintSettings::default())
            .findings
            .is_empty()
    );
}

#[test]
fn plain_node_and_joint_delivery_change_support_without_dropping_channels() {
    let temp = Temp::new("clip-lint-delivery");
    let bytes = glb(
        &[
            rotation(0, "LINEAR", &pair(), &identity_pair()),
            rotation(1, "LINEAR", &pair(), &identity_pair()),
        ],
        false,
    );
    let path = temp.write("model.glb", &bytes);
    let off = lint_at(&path, &ClipLintSettings::default());
    let on_settings = ClipLintSettings {
        delivery: AnimationDelivery {
            plain_node_transform: true,
            ..AnimationDelivery::importer_default()
        },
        ..ClipLintSettings::default()
    };
    let on = lint_at(&path, &on_settings);
    let shape = |report: &regia_asset_pipeline::clip_lint::ClipLintReport| {
        report
            .channels
            .iter()
            .map(|row| {
                (
                    row.clip.clone(),
                    row.channel,
                    row.node,
                    row.property.clone(),
                    row.keys,
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(shape(&off), shape(&on));
    assert_eq!(off.channels.len(), 2);
    assert!(!off.channels[0].supported);
    assert!(off.channels[1].supported);
    assert!(on.channels[0].supported);
    assert!(has(&off, "clip_unsupported_target", "clip/walk/channel/0"));
    assert!(
        !on.findings
            .iter()
            .any(|row| row.code == "clip_unsupported_target")
    );

    let joints_off = ClipLintSettings {
        delivery: AnimationDelivery {
            joint_transform: false,
            ..AnimationDelivery::importer_default()
        },
        ..ClipLintSettings::default()
    };
    let dropped = lint_at(&path, &joints_off);
    assert_eq!(shape(&dropped), shape(&off));
    assert!(!dropped.channels[1].supported);
    assert!(has(&dropped, "clip_unsupported_target", "clip/walk/channel/1"));
}

#[test]
fn loop_and_root_motion_are_opt_in_and_do_not_edit_the_source() {
    let temp = Temp::new("clip-lint-loop");
    let half = std::f32::consts::FRAC_PI_4;
    let turned = [0.0, half.sin(), 0.0, half.cos()];
    let bytes = glb(
        &[
            Channel {
                node: 1,
                path: "translation",
                interpolation: "LINEAR",
                times: pair(),
                output: vec![0.0, 0.0, 0.0, 2.0, 0.0, 0.0],
                dimensions: 3,
            },
            rotation(1, "LINEAR", &pair(), &[[0.0, 0.0, 0.0, 1.0], turned]),
        ],
        false,
    );
    let path = temp.write("model.glb", &bytes);
    let before = blake3::hash(&std::fs::read(&path).expect("read"));
    let open = lint_at(&path, &ClipLintSettings::default());
    assert!(
        open.findings
            .iter()
            .all(|row| row.code != "clip_loop_tolerance" && row.code != "clip_root_motion_tolerance")
    );

    let class = |loop_gap: Option<f32>, root_gap: Option<f32>| ClipClassPolicy {
        class_name: "locomotion".into(),
        clips: vec!["walk".into()],
        loop_rotation_radians: loop_gap,
        root_motion_metres: root_gap,
    };
    let tight = ClipLintSettings {
        classes: vec![class(Some(0.01), Some(0.5))],
        root_motion: RootMotionMode::XZ,
        ..ClipLintSettings::default()
    };
    let flagged = lint_at(&path, &tight);
    assert!(has(&flagged, "clip_loop_tolerance", "clip/walk/channel/loop"));
    assert!(has(
        &flagged,
        "clip_root_motion_tolerance",
        "clip/walk/channel/root"
    ));

    let loose = ClipLintSettings {
        classes: vec![class(Some(4.0), Some(10.0))],
        root_motion: RootMotionMode::XZ,
        ..ClipLintSettings::default()
    };
    let quiet = lint_at(&path, &loose);
    assert!(
        quiet
            .findings
            .iter()
            .all(|row| row.code != "clip_loop_tolerance" && row.code != "clip_root_motion_tolerance")
    );

    let no_mode = ClipLintSettings {
        classes: vec![class(None, Some(0.5))],
        ..ClipLintSettings::default()
    };
    let still = lint_at(&path, &no_mode);
    assert!(
        still
            .findings
            .iter()
            .all(|row| row.code != "clip_root_motion_tolerance")
    );
    let negative = ClipLintSettings {
        classes: vec![class(Some(-1.0), None)],
        ..ClipLintSettings::default()
    };
    assert!(
        lint_at(&path, &negative)
            .findings
            .iter()
            .all(|row| row.code != "clip_loop_tolerance")
    );
    assert_eq!(blake3::hash(&std::fs::read(&path).expect("read")), before);

    let skipped = ClipLintSettings {
        ranges: vec![ClipRange {
            name: "a".into(),
            start: 0.0,
            end: 9.0,
        }],
        clips: vec![ClipOptions {
            animation: "walk".into(),
            skip: true,
            ..ClipOptions::default()
        }],
        ..ClipLintSettings::default()
    };
    let skipped_report = lint_at(&path, &skipped);
    assert_eq!(skipped_report.channels.len(), 2);
    assert!(
        skipped_report
            .findings
            .iter()
            .all(|row| row.code != "clip_range_out_of_range")
    );
}

#[test]
fn a_zero_finding_budget_is_an_error_and_fuzz_counters_stay_bounded() {
    let temp = Temp::new("clip-lint-budget");
    let path = temp.write(
        "zero.glb",
        &joint_rotation(&[[0.0, 0.0, 0.0, 0.0], [0.0, 0.0, 0.0, 1.0]]),
    );
    let settings = ClipLintSettings {
        max_findings: 0,
        ..ClipLintSettings::default()
    };
    let error = lint_gltf_clips(&path, &settings).expect_err("budget");
    assert_eq!(error.code(), "clip_lint_limit");

    let mut clean = vec![1_u8];
    clean.extend(0.0_f32.to_le_bytes());
    clean.extend([0.0_f32, 0.0, 0.0, 1.0].into_iter().flat_map(f32::to_le_bytes));
    let once = lint_bounded_metadata(&clean);
    assert_eq!(once, lint_bounded_metadata(&clean));
    assert!(once.findings.is_empty());
    assert!(once.work.keys <= 64);
    assert_eq!(
        once.work.allocations,
        once.work.channels + once.work.keys + once.work.findings
    );
    let mut extra = clean.clone();
    extra.extend([9_u8; 40]);
    assert_eq!(lint_bounded_metadata(&extra), once);

    let mut zero = vec![1_u8];
    zero.extend([0_u8; 20]);
    let zero_report = lint_bounded_metadata(&zero);
    assert!(has(
        &zero_report,
        "clip_quaternion_zero",
        "clip/fuzz/channel/0/key/0"
    ));

    let mut declared = vec![200_u8];
    declared.extend([0_u8; 8]);
    let capped = lint_bounded_metadata(&declared);
    assert_eq!(capped.work.keys, 64);
    assert!(capped.work.keys <= 64);
    assert_eq!(
        capped.work.allocations,
        capped.work.channels + capped.work.keys + capped.work.findings
    );
    assert_eq!(capped, lint_bounded_metadata(&declared));
}

#[test]
fn cooked_corpus_stays_readable_and_new_cooked_keys_are_diagnosed() {
    let root =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../regia_agent/tests/fixtures/format-corpus/cooked-clip");
    for name in ["v1.fckd", "v2.fckd", "v3.fckd"] {
        let bytes = std::fs::read(root.join(name)).expect(name);
        let report = lint_cooked_clip(&bytes, &ClipLintSettings::default()).expect(name);
        assert!(!report.rewrote_source);
        assert_eq!(
            report.work.allocations,
            report.work.channels + report.work.keys + report.work.findings
        );
    }
    let garbage = lint_cooked_clip(&[0, 1, 2, 3], &ClipLintSettings::default()).expect_err("garbage");
    assert_eq!(garbage.code(), "clip_unreadable");

    let non_unit = cooked_file(&joint_clip(
        1.0,
        TrackCurve::Static(Quat::from_xyzw(0.0, 0.0, 0.0, 2.0)),
    ));
    let report = lint_cooked_clip(&non_unit, &ClipLintSettings::default()).expect("cooked");
    assert!(has(
        &report,
        "clip_quaternion_non_unit",
        "clip/walk/channel/0/key/0"
    ));

    let short = joint_clip(
        0.1,
        TrackCurve::Animated {
            times: vec![0.0, 1.0],
            values: vec![Quat::IDENTITY, Quat::IDENTITY],
            exact_rotation: false,
        },
    );
    let duration = lint_cooked_clip(&cooked_file(&short), &ClipLintSettings::default()).expect("duration");
    assert!(has(&duration, "clip_duration_keys", "clip/walk/channel/duration"));

    let uneven = joint_clip(
        1.0,
        TrackCurve::Animated {
            times: vec![0.0, 1.0],
            values: vec![Quat::IDENTITY],
            exact_rotation: false,
        },
    );
    let keys = lint_cooked_clip(&cooked_file(&uneven), &ClipLintSettings::default()).expect("keys");
    assert!(has(&keys, "clip_duration_keys", "clip/walk/channel/0/key/0"));

    let backwards = joint_clip(
        1.0,
        TrackCurve::Animated {
            times: vec![1.0, 0.0],
            values: vec![Quat::IDENTITY, Quat::IDENTITY],
            exact_rotation: false,
        },
    );
    let order = lint_cooked_clip(&cooked_file(&backwards), &ClipLintSettings::default()).expect("order");
    assert!(has(&order, "clip_key_sequence", "clip/walk/channel/0/key/1"));

    let mut morph = AnimationClip::empty("walk", 1.0);
    morph
        .morph_tracks
        .push(MorphTrack::new(4, TrackCurve::Static(0.5)));
    let settings = ClipLintSettings {
        morph_target_count: Some(2),
        ..ClipLintSettings::default()
    };
    let morph_report = lint_cooked_clip(&cooked_file(&morph), &settings).expect("morph");
    assert!(has(
        &morph_report,
        "clip_morph_incompatible",
        "clip/walk/channel/morph-4/key/0"
    ));

    let joints_off = ClipLintSettings {
        delivery: AnimationDelivery {
            joint_transform: false,
            ..AnimationDelivery::importer_default()
        },
        ..ClipLintSettings::default()
    };
    let identity = cooked_file(&joint_clip(1.0, TrackCurve::Static(Quat::IDENTITY)));
    let listed = lint_cooked_clip(&identity, &ClipLintSettings::default()).expect("clean cooked");
    assert!(listed.findings.is_empty(), "{:?}", listed.findings);
    let hidden = lint_cooked_clip(&identity, &joints_off).expect("delivery");
    assert_eq!(hidden.channels.len(), listed.channels.len());
    assert!(!hidden.channels[0].supported);
    assert!(
        hidden
            .findings
            .iter()
            .any(|row| row.code == "clip_unsupported_target")
    );
}

#[test]
fn produce_and_scan_keep_clip_evidence_and_the_geometry_code() {
    let bytes = glb(
        &[rotation(
            0,
            "LINEAR",
            &pair(),
            &[[0.0, 0.0, 0.0, 0.0], [0.0, 0.0, 0.0, 1.0]],
        )],
        false,
    );
    let sources = [SourceDocument {
        path: "model.glb",
        bytes: &bytes,
    }];
    let policy = SourceLintPolicy::from_ron("(format_version: 1)").expect("policy");
    let report =
        produce(&sources, &policy, "default", &ProduceLimits::default(), &|| false).expect("produce");
    assert!(
        report
            .findings
            .iter()
            .any(|row| row.rule_id == "clip_quaternion_zero")
    );
    assert!(
        report
            .findings
            .iter()
            .any(|row| row.rule_id == "gltf_rig_non_joint_channel")
    );
    let ids: Vec<&str> = rules().iter().map(|rule| rule.id).collect();
    assert!(ids.windows(2).all(|pair| pair[0] < pair[1]));
    assert!(ids.contains(&"clip_quaternion_zero"));

    let temp = Temp::new("clip-lint-scan");
    let path = temp.write("model.glb", &bytes);
    let request = ScanRequest {
        project: temp.dir.clone(),
        target: "default".into(),
        paths: vec![path],
        changed: None,
        strict: false,
        fix: false,
        cancel_file: None,
        report_path: None,
        material_profile: None,
        skip_staging: false,
        record_limits: false,
    };
    let first = scan(&request).expect("scan");
    assert!(
        first
            .report
            .findings
            .iter()
            .any(|row| row.rule_id == "clip_quaternion_zero")
    );
    assert_eq!(first.counters.cache_hits, 0);
    let second = scan(&request).expect("rescan");
    assert!(second.counters.cache_hits >= 1);
    assert_eq!(second.report.evidence_key, first.report.evidence_key);
}

#[test]
fn settings_json_refuses_unknown_fields_and_unknown_root_motion() {
    let error = parse_settings::<ClipLintRequest>(json!({"nope": true})).expect_err("unknown");
    assert_eq!(error.code(), "clip_lint_settings");
    let request = parse_settings::<ClipLintRequest>(json!({"root_motion": "spin"})).expect("object");
    let error = request.into_settings(None, None).expect_err("mode");
    assert_eq!(error.code(), "clip_lint_settings");
}
