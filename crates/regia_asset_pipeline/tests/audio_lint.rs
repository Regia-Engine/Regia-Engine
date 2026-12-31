// SPDX-License-Identifier: MPL-2.0
//! Delivery-policy lint (ADR-8548). Tones are synthesized here; no external media.

use std::path::{Path, PathBuf};

use regia_asset_pipeline::audio_cook::LOUDNESS_CONFIG_FILE;
use regia_asset_pipeline::audio_lint::{
    AudioFinding, AudioLintInput, AudioLintReport, AudioMeasureState, AudioSeverity, MeterEvidence,
    RULE_CHANNELS, RULE_DECODE, RULE_DUAL_MONO, RULE_DURATION, RULE_IMPULSE, RULE_LOOP, RULE_NON_FINITE,
    RULE_POLICY, RULE_SAMPLE_RATE, RULE_SHORT_CLIP, RULE_SILENCE, RULE_TRUE_PEAK, RecordedDelivery,
    SampleScan, lint_record, lint_sound, project_view,
};
use regia_audio::DUAL_MONO_OFFSET_LU;

const RATE: u32 = 48_000;

fn sine(seconds: f64, amp: f32) -> Vec<f32> {
    let len = (seconds * f64::from(RATE)) as usize;
    (0..len)
        .map(|i| ((i as f32 / RATE as f32) * 1000.0 * std::f32::consts::TAU).sin() * amp)
        .collect()
}

fn wav(samples: &[f32], channels: u16) -> Vec<u8> {
    let mut data = Vec::with_capacity(samples.len() * 2 * usize::from(channels));
    for sample in samples {
        for _ in 0..channels {
            data.extend_from_slice(&((sample * 32_767.0) as i16).to_le_bytes());
        }
    }
    wrap_pcm(&data, channels)
}

/// Stereo PCM whose right channel is the inverse of the left, so the clip is not dual-mono.
fn distinct_stereo(seconds: f64, amp: f32) -> Vec<u8> {
    let len = (seconds * f64::from(RATE)) as usize;
    let mut data = Vec::with_capacity(len * 4);
    for i in 0..len {
        let sample = ((i as f32 / RATE as f32) * 1000.0 * std::f32::consts::TAU).sin() * amp;
        data.extend_from_slice(&((sample * 32_767.0) as i16).to_le_bytes());
        data.extend_from_slice(&((-sample * 32_767.0) as i16).to_le_bytes());
    }
    wrap_pcm(&data, 2)
}

fn wrap_pcm(data: &[u8], channels: u16) -> Vec<u8> {
    let block = 2 * u32::from(channels);
    let mut out = Vec::with_capacity(44 + data.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&RATE.to_le_bytes());
    out.extend_from_slice(&(RATE * block).to_le_bytes());
    out.extend_from_slice(&(block as u16).to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(data);
    out
}

fn project(tag: &str) -> PathBuf {
    regia_test_utils::unique_temp_dir(tag)
}

fn write_atomic(path: &Path, bytes: &[u8]) {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes).expect("write temp");
    std::fs::rename(&tmp, path).expect("publish");
}

fn write_policy(root: &Path, text: &str) {
    write_atomic(&root.join(LOUDNESS_CONFIG_FILE), text.as_bytes());
}

fn lint(
    bytes: &[u8],
    settings: Option<&str>,
    root: &Path,
    strict: bool,
    meter: &mut MeterEvidence,
) -> AudioLintReport {
    lint_sound(
        &AudioLintInput {
            path: "assets/sfx/tone.wav",
            bytes,
            settings_text: settings,
            project_root: root,
            strict,
        },
        meter,
    )
}

fn rule<'a>(report: &'a AudioLintReport, id: &str) -> &'a AudioFinding {
    report
        .findings
        .iter()
        .find(|finding| finding.rule_id == id)
        .unwrap_or_else(|| panic!("missing {id} in {report:?}"))
}

fn has_state(report: &AudioLintReport, state: AudioMeasureState) -> bool {
    report.states.contains(&state)
}

#[test]
fn silence_and_short_clips_are_explicit_non_error_states() {
    let root = project("audio-lint-states");
    let mut meter = MeterEvidence::default();
    let silent = lint(&wav(&vec![0.0; RATE as usize], 1), None, &root, false, &mut meter);
    assert!(has_state(&silent, AudioMeasureState::Silence));
    assert!(!has_state(&silent, AudioMeasureState::ShortClip));
    assert!(silent.measured_integrated_lufs.is_none());
    assert_eq!(rule(&silent, RULE_SILENCE).severity, AudioSeverity::Info);
    assert!(silent.is_clean());
    assert!(silent.is_strict_clean());
    assert_eq!(silent.samples, SampleScan::Finite);

    let short = lint(&wav(&sine(0.1, 0.3), 2), None, &root, true, &mut meter);
    assert!(has_state(&short, AudioMeasureState::ShortClip));
    assert!(short.measured_integrated_lufs.is_some());
    assert!(!has_state(&short, AudioMeasureState::Silence));
    assert_eq!(rule(&short, RULE_SHORT_CLIP).severity, AudioSeverity::Info);
    assert!(short.is_clean());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn over_peak_reports_measured_and_limited_values() {
    let root = project("audio-lint-peak");
    write_policy(&root, "target_lufs = -5.0\ntrue_peak_ceiling_db = -30.0\n");
    let mut meter = MeterEvidence::default();
    let report = lint(&wav(&sine(1.0, 0.1), 2), None, &root, false, &mut meter);
    assert!(report.peak_limited, "{report:?}");
    assert!(report.measured_gain_db > report.limited_gain_db);
    let measured_peak = report.measured_true_peak_db.expect("measured peak");
    let limited_peak = report.limited_true_peak_db.expect("limited peak");
    assert!(
        (measured_peak - limited_peak).abs() > 0.05,
        "{measured_peak} vs {limited_peak}"
    );
    let integrated = report.measured_integrated_lufs.expect("loud");
    assert!((report.measured_gain_db - (-5.0 - integrated)).abs() < 0.05);
    assert_eq!(rule(&report, RULE_TRUE_PEAK).severity, AudioSeverity::Warning);
    assert!(report.is_clean());
    assert!(!report.is_strict_clean());
    assert_eq!(report.units.integrated_lufs, "LUFS as-played");
    assert_eq!(report.units.true_peak_db, "dBTP");
    assert_eq!(report.units.gain_db, "dB");
    assert!(!report.preview.writes_media);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn invalid_loop_decode_limit_and_malformed_policy_are_not_clean() {
    let root = project("audio-lint-invalid");
    let bytes = wav(&sine(1.0, 0.1), 2);
    let mut meter = MeterEvidence::default();
    let looped = lint(
        &bytes,
        Some("(loop_start_secs: Some(0.5), loop_end_secs: Some(0.1))"),
        &root,
        false,
        &mut meter,
    );
    assert_eq!(rule(&looped, RULE_LOOP).severity, AudioSeverity::Error);
    assert!(!looped.is_clean());
    assert!(!looped.preview.settings_ron.contains("loop_"));
    assert!(!looped.preview.writes_media);

    write_policy(&root, "[classes.sfx]\nmax_decoded_bytes = 0\n");
    let mut limited = MeterEvidence::default();
    let decode = lint(&bytes, None, &root, false, &mut limited);
    assert_eq!(rule(&decode, RULE_DECODE).severity, AudioSeverity::Error);
    assert!(!decode.is_clean());
    assert_eq!(decode.asset_decoded_bytes, 0);
    assert_eq!(limited.decoded_bytes, 0);
    assert_eq!(limited.samples_checked, 0);
    let again = lint(&bytes, None, &root, false, &mut limited);
    assert_eq!(limited.decodes, 1);
    assert_eq!(limited.reuses, 1);
    assert_eq!(again.asset_decoded_bytes, 0);
    assert!(again.work.meter_reused);

    write_policy(&root, "target_lufs = 9.0\n");
    let mut strict_meter = MeterEvidence::default();
    let strict = lint(&bytes, None, &root, true, &mut strict_meter);
    assert_eq!(rule(&strict, RULE_POLICY).severity, AudioSeverity::Error);
    assert!(
        rule(&strict, RULE_POLICY)
            .message
            .contains("audio_invalid_policy")
    );
    assert!(!strict.is_clean());
    assert!(!strict.accepted());
    assert!(!strict.used_fallback());
    assert_eq!(strict.limited_gain_db, 0.0);
    let loose = lint(&bytes, None, &root, false, &mut strict_meter);
    assert!(!loose.is_clean());
    assert!(loose.used_fallback());
    assert!(!loose.accepted());
    let good = project("audio-lint-fallback");
    let clean = lint(&bytes, None, &good, false, &mut strict_meter);
    assert!((loose.limited_gain_db - clean.limited_gain_db).abs() < 0.05);
    assert_eq!(strict_meter.decodes, 1, "policy changes reuse the meter");

    write_policy(&root, "[classes.not_a_class]\nmax_decoded_bytes = 8\n");
    let unknown = lint(&bytes, None, &root, true, &mut MeterEvidence::default());
    assert!(!unknown.accepted());
    assert!(!unknown.is_clean());

    write_policy(&root, "[classes.sfx]\nmax_duration_secs = nan\n");
    let nan_policy = lint(&bytes, None, &root, true, &mut MeterEvidence::default());
    assert!(!nan_policy.is_clean());
    assert!(!nan_policy.accepted());
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&good);
}

#[test]
fn pre_mastered_opt_out_is_preserved() {
    let root = project("audio-lint-premaster");
    let bytes = wav(&sine(1.0, 0.5), 2);
    let mut meter = MeterEvidence::default();
    let opted = lint(&bytes, Some("(normalize: Some(false))"), &root, false, &mut meter);
    assert!(opted.pre_mastered);
    assert_eq!(opted.limited_gain_db, 0.0);
    assert!(!opted.peak_limited);
    assert!(opted.accepted());
    let open = lint(&bytes, None, &root, false, &mut meter);
    assert!(!open.pre_mastered);
    assert!(open.limited_gain_db != 0.0 || open.peak_limited);
    assert_eq!(meter.decodes, 1);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn unchanged_source_reuses_meter_evidence() {
    let root = project("audio-lint-reuse");
    let bytes = wav(&sine(1.0, 0.1), 2);
    let frames = u64::from(RATE);
    let mut meter = MeterEvidence::default();
    let first = lint(&bytes, None, &root, false, &mut meter);
    assert_eq!(meter.decodes, 1);
    assert_eq!(meter.reuses, 0);
    assert_eq!(first.asset_samples_checked, frames * 2);
    assert_eq!(first.asset_decoded_bytes, frames * 8);
    assert_eq!(first.samples, SampleScan::Finite);
    assert!(!first.work.meter_reused);
    let second = lint(&bytes, None, &root, false, &mut meter);
    assert_eq!(meter.decodes, 1);
    assert_eq!(meter.reuses, 1);
    assert_eq!(meter.samples_checked, frames * 2);
    assert_eq!(meter.decoded_bytes, frames * 8);
    assert!(second.work.meter_reused);
    assert_eq!(second.asset_samples_checked, frames * 2);
    let third = lint(
        &bytes,
        Some("(target_lufs: Some(-16.0))"),
        &root,
        false,
        &mut meter,
    );
    assert_eq!(meter.decodes, 1);
    assert_eq!(meter.reuses, 2);
    assert_eq!(meter.samples_checked, frames * 2);
    assert!((third.limited_gain_db - first.limited_gain_db).abs() > 0.05);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn dual_mono_reports_as_played_and_single_channel_levels() {
    let root = project("audio-lint-mono");
    let report = lint(
        &wav(&sine(1.0, 0.2), 1),
        None,
        &root,
        false,
        &mut MeterEvidence::default(),
    );
    assert!(has_state(&report, AudioMeasureState::DualMono));
    assert_eq!(rule(&report, RULE_DUAL_MONO).severity, AudioSeverity::Info);
    assert_eq!(report.channels, 1);
    assert_eq!(report.units.single_channel_lufs, "LUFS");
    let integrated = report.measured_integrated_lufs.expect("as played");
    let single = report.single_channel_lufs.expect("single channel");
    assert!((single - (integrated - DUAL_MONO_OFFSET_LU)).abs() < 0.05);
    assert!(report.is_clean());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn impulse_responses_are_a_separate_state_from_silence() {
    let root = project("audio-lint-ir");
    let click = lint(
        &wav(&sine(0.1, 0.3), 2),
        Some("(impulse_response: Some(true))"),
        &root,
        false,
        &mut MeterEvidence::default(),
    );
    assert!(has_state(&click, AudioMeasureState::Impulse));
    assert!(has_state(&click, AudioMeasureState::ShortClip));
    assert_eq!(rule(&click, RULE_IMPULSE).severity, AudioSeverity::Info);
    assert!(click.is_clean());
    assert_eq!(click.limited_gain_db, 0.0);
    assert!(!click.pre_mastered);

    let silent = lint(
        &wav(&vec![0.0; RATE as usize / 10], 1),
        Some("(impulse_response: Some(true))"),
        &root,
        false,
        &mut MeterEvidence::default(),
    );
    assert!(has_state(&silent, AudioMeasureState::Silence));
    assert!(has_state(&silent, AudioMeasureState::Impulse));
    assert_eq!(rule(&silent, RULE_IMPULSE).severity, AudioSeverity::Error);
    assert!(rule(&silent, RULE_IMPULSE).message.contains("ir_silent"));
    assert!(!silent.is_clean());

    let long = lint(
        &wav(&sine(5.0, 0.2), 1),
        Some("(class: Some(impulse))"),
        &root,
        false,
        &mut MeterEvidence::default(),
    );
    assert_eq!(rule(&long, RULE_IMPULSE).severity, AudioSeverity::Error);
    assert!(rule(&long, RULE_IMPULSE).message.contains("ir_too_long"));
    assert!(!long.is_clean());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn non_finite_samples_are_not_reported_as_silence() {
    let root = project("audio-lint-nan");
    let frames = (0.05 * f64::from(RATE)) as usize;
    let zeros = vec![0.0_f32; frames * 2];
    let measured = regia_audio::measure_delivery_interleaved(&zeros, RATE).expect("scan");
    assert!(measured.loudness.integrated_lufs.is_none());
    assert!(measured.finite_samples);
    let meter = MeterEvidence::default();
    let report = lint_record(
        &RecordedDelivery {
            path: "assets/sfx/nan.wav",
            loudness: measured.loudness,
            samples: SampleScan::NonFinite,
            decoded_bytes: measured.decoded_bytes,
            samples_checked: measured.samples_checked,
            settings_text: None,
            project_root: &root,
            strict: false,
        },
        &meter,
    );
    assert_eq!(meter.decodes, 0);
    assert_eq!(rule(&report, RULE_NON_FINITE).severity, AudioSeverity::Error);
    assert!(!has_state(&report, AudioMeasureState::Silence));
    assert!(report.measured_integrated_lufs.is_none());
    assert!(!report.is_clean());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn class_budgets_warn_and_the_project_view_names_provenance() {
    let root = project("audio-lint-class");
    let missing = project_view(&root);
    assert!(!missing.delivery.present());
    assert!(missing.delivery.accepted());
    assert!(missing.delivery.problem().is_none());
    assert_eq!(missing.effective.class_name, "sfx");
    assert_eq!(missing.effective.class_provenance, "engine_defaults");
    assert_eq!(missing.units.integrated_lufs, "LUFS as-played");

    write_policy(
        &root,
        "[classes.sfx]\nmax_sample_rate = 24000\nmax_duration_secs = 0.5\nmax_channels = 1\n",
    );
    let report = lint(
        &distinct_stereo(1.0, 0.2),
        None,
        &root,
        false,
        &mut MeterEvidence::default(),
    );
    assert_eq!(rule(&report, RULE_SAMPLE_RATE).severity, AudioSeverity::Warning);
    assert_eq!(rule(&report, RULE_DURATION).severity, AudioSeverity::Warning);
    assert_eq!(rule(&report, RULE_CHANNELS).severity, AudioSeverity::Warning);
    assert!(report.is_clean());
    assert!(!report.is_strict_clean());
    assert_eq!(report.effective.thresholds_provenance, "project_policy");
    assert_eq!(report.channels, 2);
    let view = project_view(&root);
    assert!(view.delivery.accepted());
    assert_eq!(view.effective.max_sample_rate, 24_000);
    assert_eq!(view.effective.thresholds_provenance, "project_policy");
    let _ = std::fs::remove_dir_all(&root);
}

/// Pipeline half: only a flagged settings defect previews a settings change.
/// A clean tone, a tone with valid settings, and a peak-limited tone (a warning, not a settings
/// defect) preview nothing; a bad loop range and a malformed settings string still do.
#[test]
fn only_flagged_settings_preview_a_rewrite() {
    let root = project("audio-lint-flagged-preview");
    let clean = lint(
        &distinct_stereo(1.0, 0.2),
        None,
        &root,
        false,
        &mut MeterEvidence::default(),
    );
    assert!(clean.is_clean(), "{clean:?}");
    assert!(
        !clean
            .findings
            .iter()
            .any(|f| f.rule_id == RULE_LOOP || f.rule_id == RULE_POLICY)
    );
    assert!(!clean.preview.writes_media);
    assert_eq!(
        clean.preview.settings_ron, "",
        "unflagged sound previews a rewrite"
    );

    let tuned = lint(
        &distinct_stereo(1.0, 0.2),
        Some("(target_lufs: Some(-20.0))"),
        &root,
        false,
        &mut MeterEvidence::default(),
    );
    assert!(tuned.is_clean(), "{tuned:?}");
    assert_eq!(tuned.preview.settings_ron, "", "valid settings preview a rewrite");

    let loud = lint(
        &distinct_stereo(1.0, 0.99),
        None,
        &root,
        false,
        &mut MeterEvidence::default(),
    );
    if loud.peak_limited {
        assert_eq!(rule(&loud, RULE_TRUE_PEAK).severity, AudioSeverity::Warning);
    }
    assert_eq!(
        loud.preview.settings_ron, "",
        "a warning is not a settings defect"
    );

    let looped = lint(
        &distinct_stereo(1.0, 0.2),
        Some("(loop_start_secs: Some(0.5), loop_end_secs: Some(0.1))"),
        &root,
        false,
        &mut MeterEvidence::default(),
    );
    assert_eq!(rule(&looped, RULE_LOOP).severity, AudioSeverity::Error);
    assert!(!looped.preview.settings_ron.is_empty());
    assert!(!looped.preview.settings_ron.contains("loop_"));

    let malformed = lint(
        &distinct_stereo(1.0, 0.2),
        Some("(target_lufs: Some(\"loud\"))"),
        &root,
        false,
        &mut MeterEvidence::default(),
    );
    assert_eq!(rule(&malformed, RULE_POLICY).severity, AudioSeverity::Error);
    assert!(!malformed.preview.settings_ron.is_empty());
    let _ = std::fs::remove_dir_all(&root);
}

/// The evidence key names everything the report depends on: the class limits in `loudness.toml`,
/// and whether the file was accepted at all.
#[test]
fn class_limits_and_a_broken_policy_change_the_evidence_key() {
    let root = project("audio-lint-evidence-class");
    let mut meter = MeterEvidence::default();
    let bytes = wav(&sine(1.0, 0.1), 1);
    let mut keys = Vec::new();
    for policy in [
        "",
        "[classes.sfx]\nmax_duration_secs = 10.0\n",
        "[classes.sfx]\nmax_duration_secs = 0.5\n",
        "[classes.sfx]\nmin_sample_rate = 96000\n",
        "[classes.sfx]\nmax_sample_rate = 96000\n",
        "[classes.sfx]\nmax_channels = 1\n",
        "[classes.sfx]\nmax_decoded_bytes = 65536\n",
        "[classes.sfx]\nnormalize = false\n",
        "unknown_key = 1\n",
    ] {
        write_policy(&root, policy);
        keys.push(lint(&bytes, Some("(class: Some(sfx))"), &root, false, &mut meter).evidence_key);
    }
    let mut unique = keys.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), keys.len(), "{keys:?}");
    // Another class's limits are not this sound's.
    write_policy(&root, "[classes.music]\nmax_duration_secs = 1.0\n");
    let other = lint(&bytes, Some("(class: Some(sfx))"), &root, false, &mut meter);
    assert_eq!(other.evidence_key, keys[0]);
    let _ = std::fs::remove_dir_all(&root);
}
