// SPDX-License-Identifier: MPL-2.0
//! CT-11: sound delivery lint through the agent protocol (ADR-8548).
//!
//! The tone is synthesized here. Synchronization is reflected counters, not sleeps.

use std::path::Path;

use regia_agent::protocol::{self, RpcError};
use regia_agent::{AgentConfig, AgentPermissions, LocalReply, call_local};
use regia_app::prelude::*;
use regia_asset::{AssetId, MetaSidecar};
use serde_json::{Value, json};

const RATE: u32 = 48_000;
const FRAMES: u64 = 4_800;

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, RpcError> {
    match call_local(world, method, params, Some("audio-lint")) {
        LocalReply::Done(result) => result,
        LocalReply::Pending(_) => panic!("{method} is synchronous"),
    }
}

fn call_app(app: &mut App, method: &str, params: Value) -> Result<Value, RpcError> {
    match call_local(app.world_mut(), method, params, Some("audio-lint")) {
        LocalReply::Done(result) => result,
        LocalReply::Pending(answer) => {
            app.update();
            let response = answer.try_recv().expect("one deterministic update");
            match (response.result, response.error) {
                (_, Some(error)) => Err(error),
                (Some(result), None) => Ok(result),
                _ => panic!("missing response"),
            }
        }
    }
}

fn open_world(root: &Path, read_only: bool) -> World {
    let mut world = World::new();
    world.insert_resource(regia_agent::AgentSettings {
        project_dir: Some(root.to_path_buf()),
    });
    let config = if read_only {
        AgentConfig {
            read_only: true,
            permissions: ["read".to_string()].into_iter().collect(),
            ..Default::default()
        }
    } else {
        AgentConfig::default()
    };
    world.insert_resource(AgentPermissions { config, source: None });
    regia_editor::agent_ext::install(&mut world);
    world
}

fn silence_wav() -> Vec<u8> {
    let data = vec![0u8; (FRAMES as usize) * 2];
    let block = 2u32;
    let mut out = Vec::with_capacity(44 + data.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&RATE.to_le_bytes());
    out.extend_from_slice(&(RATE * block).to_le_bytes());
    out.extend_from_slice(&(block as u16).to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&data);
    out
}

fn write_sound(root: &Path) -> (String, Vec<u8>) {
    let rel = "assets/sfx/tone.wav";
    let full = root.join(rel);
    std::fs::create_dir_all(full.parent().expect("parent")).expect("dir");
    let bytes = silence_wav();
    regia_test_utils::write_atomic(&full, &bytes).expect("wav");
    let id = "67e55044-10b1-426f-9247-bb680e5fe0c8"
        .parse::<AssetId>()
        .expect("guid");
    let mut meta = MetaSidecar::new("audio", id);
    meta.settings = Some("(loop_start_secs: Some(0.5), loop_end_secs: Some(0.1))".to_string());
    let text = meta.to_ron_string().expect("meta ron");
    regia_test_utils::write_atomic(&regia_asset::meta_path_for(&full), text.as_bytes()).expect("meta");
    (rel.to_string(), bytes)
}

#[derive(Component, Reflect, Clone, Debug, Default)]
#[reflect(Component, Default)]
struct AudioLintEvidence {
    findings: u64,
    samples_checked: u64,
    decoded_bytes: u64,
}

#[test]
fn headless_workflow_waits_for_meter_evidence_and_apply_keeps_the_wav() {
    for method in ["asset.audio_lint", "asset.audio_lint_apply"] {
        assert!(
            regia_agent::guide_mentions(method),
            "{method} missing from agent.guide"
        );
    }
    let root = regia_test_utils::unique_temp_dir("audio-lint-workflow");
    let (rel, wav_bytes) = write_sound(&root);
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.add_plugins(regia_scene::ScenePlugin);
    app.insert_resource(regia_agent::AgentSettings {
        project_dir: Some(root.clone()),
    });
    app.add_plugins(regia_agent::AgentPlugin);
    app.register_type::<AudioLintEvidence>();
    regia_editor::agent_ext::install(app.world_mut());
    app.finish_plugins();
    app.update();

    let report = call_app(
        &mut app,
        "asset.audio_lint",
        json!({"path": rel, "strict": false}),
    )
    .expect("lint");
    assert_eq!(report["ok"], true);
    assert_eq!(report["writes_media"], Value::Null);
    assert_eq!(report["preview"]["writes_media"], false);
    assert!(
        !report["preview"]["settings_ron"]
            .as_str()
            .expect("ron")
            .contains("loop_")
    );
    assert_eq!(report["clean"], false);
    let findings = report["findings"].as_array().expect("findings");
    assert!(findings.iter().any(|row| row["rule_id"] == "audio_loop_range"));
    assert!(findings.iter().any(|row| row["rule_id"] == "audio_silence"));
    assert!(findings.iter().any(|row| row["rule_id"] == "audio_short_clip"));
    let samples_checked = report["work"]["samples_checked"].as_u64().expect("samples");
    let decoded_bytes = report["work"]["decoded_bytes"].as_u64().expect("bytes");
    assert_eq!(samples_checked, FRAMES * 2);
    assert_eq!(decoded_bytes, FRAMES * 8);
    assert_eq!(report["work"]["decodes"], 1);

    let entity = app
        .world_mut()
        .spawn(AudioLintEvidence {
            findings: findings.len() as u64,
            samples_checked,
            decoded_bytes,
        })
        .id();
    let selector = json!(entity.to_bits());
    let condition = json!({"all": [
        {"entity": selector, "component": "AudioLintEvidence", "path": "findings", "op": "eq", "value": findings.len()},
        {"entity": selector, "component": "AudioLintEvidence", "path": "samples_checked", "op": "eq", "value": samples_checked},
        {"entity": selector, "component": "AudioLintEvidence", "path": "decoded_bytes", "op": "eq", "value": decoded_bytes}
    ]});
    let waited = call_app(&mut app, "play.wait_until", json!({"condition": condition})).expect("wait_until");
    assert_eq!(waited["satisfied"], true, "{waited}");
    app.world_mut().insert_resource(Time::default());
    let checked = call_app(
        &mut app,
        "play.expect",
        json!({"assertions": [
            {"name": "audio lint evidence", "condition": condition},
            {"name": "gameplay is not paused", "condition": {"resource": "Time", "path": "paused", "op": "eq", "value": false}}
        ]}),
    )
    .expect("expect");
    assert_eq!(checked["pass"], true, "{checked}");

    let applied = call_app(
        &mut app,
        "asset.audio_lint_apply",
        json!({"path": rel, "scope": "asset"}),
    )
    .expect("apply");
    assert_eq!(applied["ok"], true);
    assert_eq!(applied["applied"], true);
    assert_eq!(applied["writes_media"], false);
    assert_eq!(applied["scope"], "asset");
    assert_eq!(
        std::fs::read(root.join(&rel)).expect("wav"),
        wav_bytes,
        "apply does not rewrite PCM"
    );
    let meta = std::fs::read_to_string(regia_asset::meta_path_for(&root.join(&rel))).expect("meta");
    assert!(!meta.contains("loop_start_secs"), "{meta}");
    assert!(!meta.contains("loop_end_secs"), "{meta}");

    let again = call_app(&mut app, "asset.audio_lint", json!({"path": rel})).expect("relint");
    assert_eq!(again["clean"], true);
    assert!(
        !again["findings"]
            .as_array()
            .expect("findings")
            .iter()
            .any(|row| row["rule_id"] == "audio_loop_range")
    );
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn read_only_apply_is_denied_and_a_bad_policy_is_not_written() {
    let root = regia_test_utils::unique_temp_dir("audio-lint-readonly");
    let (rel, wav_bytes) = write_sound(&root);
    let mut world = open_world(&root, true);
    let err = call(
        &mut world,
        "asset.audio_lint_apply",
        json!({"path": rel, "scope": "asset"}),
    )
    .expect_err("read-only");
    assert_eq!(err.code, protocol::PERMISSION_DENIED);
    assert_eq!(err.data.expect("data")["code"], "F0012");
    assert_eq!(std::fs::read(root.join(&rel)).expect("wav"), wav_bytes);

    let mut editing = open_world(&root, false);
    let refused = call(
        &mut editing,
        "asset.audio_lint_apply",
        json!({"scope": "project", "loudness_toml": "target_lufs = 9.0\n"}),
    )
    .expect_err("malformed policy");
    assert_eq!(refused.data.expect("data")["reason"], "audio_invalid_policy");
    assert!(!root.join("loudness.toml").exists());

    let untouched = call(
        &mut editing,
        "asset.audio_lint_apply",
        json!({"scope": "project"}),
    )
    .expect("missing file");
    assert_eq!(untouched["applied"], false);
    assert!(!root.join("loudness.toml").exists());

    let escape = call(
        &mut editing,
        "asset.audio_lint",
        json!({"path": "../outside.wav"}),
    )
    .expect_err("escape");
    assert_eq!(escape.data.expect("data")["reason"], "path_outside_project");

    let unknown =
        call(&mut editing, "asset.audio_lint", json!({"path": rel, "extra": 1})).expect_err("param");
    assert_eq!(unknown.data.expect("data")["reason"], "audio_lint_params");
    std::fs::remove_dir_all(root).expect("cleanup");
}

/// A 1 s stereo 1 kHz tone at amplitude 0.2 whose right channel is the inverse of the left
/// (not dual mono), 16-bit PCM at `RATE`.
fn tone_wav() -> Vec<u8> {
    let frames = RATE as usize;
    let mut data = Vec::with_capacity(frames * 4);
    for i in 0..frames {
        let sample = ((i as f32 / RATE as f32) * 1000.0 * std::f32::consts::TAU).sin() * 0.2;
        data.extend_from_slice(&((sample * 32_767.0) as i16).to_le_bytes());
        data.extend_from_slice(&((-sample * 32_767.0) as i16).to_le_bytes());
    }
    let block = 4u32;
    let mut out = Vec::with_capacity(44 + data.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&RATE.to_le_bytes());
    out.extend_from_slice(&(RATE * block).to_le_bytes());
    out.extend_from_slice(&(block as u16).to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&data);
    out
}

/// Writes `bytes` at `rel` and, when `settings` is `Some`, a sidecar with that settings field.
/// `settings` of `Some(None)` writes a sidecar with no settings; `None` writes no sidecar.
fn place(root: &Path, rel: &str, bytes: &[u8], settings: Option<Option<&str>>) {
    let full = root.join(rel);
    std::fs::create_dir_all(full.parent().expect("parent")).expect("dir");
    regia_test_utils::write_atomic(&full, bytes).expect("wav");
    if let Some(settings) = settings {
        let parent = "67e55044-10b1-426f-9247-bb680e5fe0c8"
            .parse::<AssetId>()
            .expect("guid");
        let id = AssetId::sub_asset(parent, rel);
        let mut meta = MetaSidecar::new("audio", id);
        meta.settings = settings.map(str::to_owned);
        let text = meta.to_ron_string().expect("meta ron");
        regia_test_utils::write_atomic(&regia_asset::meta_path_for(&full), text.as_bytes()).expect("meta");
    }
}

/// The editor side, over a mixed set: `asset.audio_lint_apply` rewrites only the sidecar of the
/// sound whose settings were flagged. Clean sounds (no settings, valid settings, hand-formatted
/// sidecar text) keep their `.meta` byte for byte, report `applied` and `flagged` false, and a
/// sound with no sidecar is refused without creating one. No WAV changes.
#[test]
fn apply_rewrites_only_the_flagged_sound_in_a_mixed_set() {
    let root = regia_test_utils::unique_temp_dir("audio-lint-mixed");
    let tone = tone_wav();
    let flagged = "assets/sfx/looped.wav";
    let clean_bare = "assets/sfx/clean.wav";
    let clean_tuned = "assets/sfx/tuned.wav";
    let clean_hand = "assets/sfx/hand.wav";
    let no_meta = "assets/sfx/fresh.wav";
    place(
        &root,
        flagged,
        &tone,
        Some(Some("(loop_start_secs: Some(0.5), loop_end_secs: Some(0.1))")),
    );
    place(&root, clean_bare, &tone, Some(None));
    place(
        &root,
        clean_tuned,
        &tone,
        Some(Some("(target_lufs: Some(-20.0))")),
    );
    place(&root, clean_hand, &tone, None);
    // A sidecar in a layout the serializer would not produce: a rewrite would change its bytes.
    let hand_meta = regia_asset::meta_path_for(&root.join(clean_hand));
    regia_test_utils::write_atomic(
        &hand_meta,
        b"(format_version: 2, id: \"67e55044-10b1-426f-9247-bb680e5fe0c8\", importer: \"audio\")\n",
    )
    .expect("hand meta");
    place(&root, no_meta, &tone, None);

    let mut world = open_world(&root, false);
    let clean = [clean_bare, clean_tuned, clean_hand];
    let before: Vec<Vec<u8>> = clean
        .iter()
        .map(|rel| std::fs::read(regia_asset::meta_path_for(&root.join(rel))).expect("meta"))
        .collect();
    for rel in clean {
        let report = call(&mut world, "asset.audio_lint", json!({"path": rel})).expect("lint");
        assert_eq!(report["clean"], true, "{rel}: {report}");
        assert_eq!(report["preview"]["settings_ron"], "", "{rel}: {report}");
    }
    for rel in [flagged, clean_bare, clean_tuned, clean_hand] {
        let applied = call(
            &mut world,
            "asset.audio_lint_apply",
            json!({"path": rel, "scope": "asset"}),
        )
        .unwrap_or_else(|err| panic!("{rel}: {err:?}"));
        assert_eq!(applied["writes_media"], false);
        let is_flagged = rel == flagged;
        assert_eq!(applied["flagged"], is_flagged, "{rel}: {applied}");
        assert_eq!(applied["applied"], is_flagged, "{rel}: {applied}");
    }
    for (rel, before) in clean.iter().zip(&before) {
        let after = std::fs::read(regia_asset::meta_path_for(&root.join(rel))).expect("meta");
        assert_eq!(
            before,
            &after,
            "{rel}: apply rewrote an unflagged sidecar\nbefore: {}\nafter: {}",
            String::from_utf8_lossy(before),
            String::from_utf8_lossy(&after)
        );
    }
    let fixed = std::fs::read_to_string(regia_asset::meta_path_for(&root.join(flagged))).expect("meta");
    assert!(!fixed.contains("loop_start_secs"), "{fixed}");

    let missing = call(
        &mut world,
        "asset.audio_lint_apply",
        json!({"path": no_meta, "scope": "asset"}),
    );
    assert_eq!(
        missing.expect_err("no sidecar").data.expect("data")["reason"],
        "asset_not_imported"
    );
    assert!(!regia_asset::meta_path_for(&root.join(no_meta)).exists());
    for rel in [flagged, clean_bare, clean_tuned, clean_hand, no_meta] {
        assert_eq!(std::fs::read(root.join(rel)).expect("wav"), tone, "{rel}");
    }
    std::fs::remove_dir_all(root).expect("cleanup");
}
