// SPDX-License-Identifier: MPL-2.0
//! Delivery-policy lint for one sound (ADR-8548).
//!
//! The meter is [`regia_audio::SoundLoudness`] (ITU-R BS.1770-4 / EBU R128). This module does not
//! measure loudness itself and does not rewrite PCM. A malformed `loudness.toml` or `.meta`
//! settings string is `audio_invalid_policy`: cook still falls back, and strict lint does not
//! treat that fallback as a clean pass.

use std::collections::HashMap;
use std::path::Path;

use regia_audio::{
    AudioError, DUAL_MONO_OFFSET_LU, LoudnessPolicy, SoundDecodeLimits, SoundLoudness, measure_delivery,
};
use serde::Serialize;

use crate::audio_cook::{
    AudioDeliveryFile, AudioImporterSettings, ClassBudget, SoundDeliveryClass, load_delivery_file,
};

/// Info: the clip is shorter than one 400 ms gating block.
pub const RULE_SHORT_CLIP: &str = "audio_short_clip";
/// Info: no gating block rose above the absolute gate.
pub const RULE_SILENCE: &str = "audio_silence";
/// Info: left and right samples match on every frame.
pub const RULE_DUAL_MONO: &str = "audio_dual_mono";
/// Info when an impulse response checks out; an error when the kernel refuses it.
pub const RULE_IMPULSE: &str = "audio_impulse";
/// Info: a finite measurement with an integrated loudness.
pub const RULE_MEASURED: &str = "audio_measured";
/// Error: the loop start and end are not a range inside the clip.
pub const RULE_LOOP: &str = "audio_loop_range";
/// Error: decoding stopped on the byte cap before a frame was stored.
pub const RULE_DECODE: &str = "audio_decode_limit";
/// Error: `loudness.toml` or the `.meta` settings string is not a usable policy.
pub const RULE_POLICY: &str = "audio_invalid_policy";
/// Error: a decoded sample is NaN or infinite.
pub const RULE_NON_FINITE: &str = "audio_non_finite";
/// Error: the bytes did not decode.
pub const RULE_UNREADABLE: &str = "audio_unreadable";
/// Warning: the true-peak ceiling lowered the gain. Measured and limited values are both reported.
pub const RULE_TRUE_PEAK: &str = "audio_true_peak";
/// Warning: the sample rate is outside the class window.
pub const RULE_SAMPLE_RATE: &str = "audio_sample_rate";
/// Warning: the clip is longer than the class allows.
pub const RULE_DURATION: &str = "audio_duration";
/// Warning: the source has more channels than the class allows.
pub const RULE_CHANNELS: &str = "audio_channels";

/// The number came from the engine class table.
pub const PROVENANCE_ENGINE: &str = "engine_defaults";
/// The number came from `loudness.toml`.
pub const PROVENANCE_PROJECT: &str = "project_policy";
/// The number came from the asset `.meta` settings.
pub const PROVENANCE_ASSET: &str = "asset_overlay";
/// The file was refused, so the number is not a silent substitute for it.
pub const PROVENANCE_INVALID: &str = "invalid_policy";

/// How clean the findings are.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LintCleanliness {
    /// No errors and no warnings.
    Clean,
    /// Warnings only. Strict lint does not pass.
    Warnings,
    /// At least one error.
    Errors,
}

/// What lint did with a policy file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyAcceptance {
    /// Settings and `loudness.toml` both parsed (a missing file counts as parsed defaults).
    Accepted,
    /// Strict lint refused a malformed policy and did not apply fallback gain.
    Refused,
    /// The malformation is recorded and the engine defaults the cook would use were applied.
    Fallback,
}

/// Explicit measurement state. Several can apply to one clip.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioMeasureState {
    /// Integrated loudness is present.
    Measured,
    /// Shorter than one gating block.
    ShortClip,
    /// No block above the absolute gate. Not used for a non-finite buffer.
    Silence,
    /// Every frame has identical left and right samples.
    DualMono,
    /// The asset is an impulse response.
    Impulse,
}

/// Whether samples were scanned.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SampleScan {
    /// Every scanned sample was finite.
    Finite,
    /// At least one sample was NaN or infinite.
    NonFinite,
    /// The decoder stored no frame.
    Unscanned,
}

/// Severity of one finding.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioSeverity {
    /// Fails `clean`.
    Error,
    /// Fails strict lint and leaves `clean` true.
    Warning,
    /// A named measurement state.
    Info,
}

/// One diagnostic.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AudioFinding {
    /// Stable rule id.
    pub rule_id: String,
    /// Error, warning, or info.
    pub severity: AudioSeverity,
    /// What was measured or refused.
    pub message: String,
}

/// Unit labels for the report numbers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct AudioUnits {
    /// Integrated loudness, as the stereo mixer plays it.
    pub integrated_lufs: &'static str,
    /// Single-channel loudness of a dual-mono source.
    pub single_channel_lufs: &'static str,
    /// True peak.
    pub true_peak_db: &'static str,
    /// Normalization gain.
    pub gain_db: &'static str,
}

impl Default for AudioUnits {
    fn default() -> Self {
        Self {
            integrated_lufs: "LUFS as-played",
            single_channel_lufs: "LUFS",
            true_peak_db: "dBTP",
            gain_db: "dB",
        }
    }
}

/// Class thresholds and the policy that produced the gain, with provenance per field.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct EffectivePolicy {
    /// Class name (`sfx`, `dialogue`, `music`, `ambience`, `ui`, `impulse`).
    pub class_name: String,
    /// Where the class came from.
    pub class_provenance: String,
    /// Target loudness, LUFS.
    pub target_lufs: f32,
    /// Where the target came from.
    pub target_provenance: String,
    /// True-peak ceiling, dBTP.
    pub true_peak_ceiling_db: f32,
    /// Where the ceiling came from.
    pub ceiling_provenance: String,
    /// Whether gain is applied.
    pub normalize: bool,
    /// Where that switch came from.
    pub normalize_provenance: String,
    /// Lowest sample rate, Hz.
    pub min_sample_rate: u32,
    /// Highest sample rate, Hz.
    pub max_sample_rate: u32,
    /// Highest source channel count.
    pub max_channels: u32,
    /// Longest clip before a duration warning, seconds.
    pub max_duration_secs: f64,
    /// Decode-byte cap.
    pub max_decoded_bytes: u64,
    /// Where the threshold numbers came from.
    pub thresholds_provenance: String,
}

/// A settings change. It never rewrites PCM.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AudioFixPreview {
    /// Partial `.meta` settings RON to apply. Empty when no finding flagged the sound's
    /// settings (`audio_loop_range`, or `audio_invalid_policy` for a malformed settings
    /// string): there is nothing to apply and the sidecar stays as it is.
    pub settings_ron: String,
    /// Always false.
    pub writes_media: bool,
    /// Existing settings transaction (`editor.set_import_settings`).
    pub apply_via: &'static str,
    /// Replacement `loudness.toml` when the project file was refused.
    pub loudness_toml: Option<String>,
}

/// Counters for one meter cache. They are deterministic: a reuse does not decode again.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct AudioLintWork {
    /// Decodes performed by this cache.
    pub decodes: u64,
    /// Cache hits.
    pub reuses: u64,
    /// Frame bytes stored by those decodes. A decode-limit miss adds nothing.
    pub decoded_bytes: u64,
    /// Samples visited by those decodes.
    pub samples_checked: u64,
    /// This call reused a cached decode.
    pub meter_reused: bool,
}

/// The lint report for one sound.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AudioLintReport {
    /// Asset path the caller passed.
    pub path: String,
    /// Errors, warnings, or neither.
    pub cleanliness: LintCleanliness,
    /// Whether the policy was applied, refused, or replaced by cook's defaults.
    pub acceptance: PolicyAcceptance,
    /// `normalize: Some(false)` on a sound that is not an impulse response.
    pub pre_mastered: bool,
    /// Measurement states, in a fixed order.
    pub states: Vec<AudioMeasureState>,
    /// Findings, sorted by rule id.
    pub findings: Vec<AudioFinding>,
    /// As-played integrated loudness. `None` for silence.
    pub measured_integrated_lufs: Option<f32>,
    /// Single-channel LUFS for a dual-mono source (`integrated − 3.0103`).
    pub single_channel_lufs: Option<f32>,
    /// True peak of the source, dBTP, before gain.
    pub measured_true_peak_db: Option<f32>,
    /// True peak after the limited gain. `None` when strict lint refused the policy.
    pub limited_true_peak_db: Option<f32>,
    /// `target − integrated` before the ceiling, dB. 0 when gain was not applied.
    pub measured_gain_db: f32,
    /// Gain written on the loudness record, dB.
    pub limited_gain_db: f32,
    /// The ceiling lowered the gain.
    pub peak_limited: bool,
    /// Sample rate, Hz. 0 when nothing was decoded.
    pub sample_rate: u32,
    /// Source channels: 1 when dual-mono, 2 otherwise, 0 when nothing was decoded.
    pub channels: u32,
    /// Decoded length, seconds.
    pub duration_secs: f64,
    /// Finite-sample scan.
    pub samples: SampleScan,
    /// Frame bytes of this asset. 0 when the decode stored nothing.
    pub asset_decoded_bytes: u64,
    /// Samples visited for this asset.
    pub asset_samples_checked: u64,
    /// Policy and class thresholds actually used.
    pub effective: EffectivePolicy,
    /// Unit labels for the numbers above.
    pub units: AudioUnits,
    /// Cumulative meter counters after this call.
    pub work: AudioLintWork,
    /// BLAKE3 of the bytes, settings, policy (with the class's own limits and why a broken file was
    /// rejected), class, and strict flag.
    pub evidence_key: String,
    /// Settings preview. `writes_media` is false.
    pub preview: AudioFixPreview,
}

impl AudioLintReport {
    /// No error findings. Warnings and info still count as clean.
    #[must_use]
    pub fn is_clean(&self) -> bool {
        !matches!(self.cleanliness, LintCleanliness::Errors)
    }

    /// No error or warning findings.
    #[must_use]
    pub fn is_strict_clean(&self) -> bool {
        matches!(self.cleanliness, LintCleanliness::Clean)
    }

    /// The policy and the settings string were both usable.
    #[must_use]
    pub fn accepted(&self) -> bool {
        matches!(self.acceptance, PolicyAcceptance::Accepted)
    }

    /// Cook's fallback policy was applied after a malformed file.
    #[must_use]
    pub fn used_fallback(&self) -> bool {
        matches!(self.acceptance, PolicyAcceptance::Fallback)
    }

    /// JSON object, including `clean`, `strict_clean`, `accepted`, and `used_fallback`.
    #[must_use]
    pub fn to_value(&self) -> serde_json::Value {
        match serde_json::to_value(self) {
            Ok(serde_json::Value::Object(mut object)) => {
                object.insert("clean".into(), serde_json::json!(self.is_clean()));
                object.insert("strict_clean".into(), serde_json::json!(self.is_strict_clean()));
                object.insert("accepted".into(), serde_json::json!(self.accepted()));
                object.insert("used_fallback".into(), serde_json::json!(self.used_fallback()));
                serde_json::Value::Object(object)
            }
            Ok(other) => other,
            Err(error) => serde_json::json!({ "ok": false, "error": error.to_string() }),
        }
    }
}

/// Project policy without decoding a sound.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AudioPolicyView {
    /// The `loudness.toml` read.
    pub delivery: AudioDeliveryFile,
    /// Effective class and thresholds.
    pub effective: EffectivePolicy,
    /// Unit labels.
    pub units: AudioUnits,
}

impl AudioPolicyView {
    /// JSON for a shared editor, CLI, or agent report.
    #[must_use]
    pub fn to_value(&self) -> serde_json::Value {
        match serde_json::to_value(self) {
            Ok(serde_json::Value::Object(mut object)) => {
                object.insert("present".into(), serde_json::json!(self.delivery.present()));
                object.insert("accepted".into(), serde_json::json!(self.delivery.accepted()));
                object.insert("problem".into(), serde_json::json!(self.delivery.problem()));
                serde_json::Value::Object(object)
            }
            Ok(other) => other,
            Err(error) => serde_json::json!({ "ok": false, "error": error.to_string() }),
        }
    }
}

/// One sound to lint.
pub struct AudioLintInput<'a> {
    /// Project-relative path, for the report only.
    pub path: &'a str,
    /// Source bytes. They are not modified.
    pub bytes: &'a [u8],
    /// `.meta` settings RON. Empty uses the class defaults.
    pub settings_text: Option<&'a str>,
    /// Project root that holds `loudness.toml`.
    pub project_root: &'a Path,
    /// When set, a malformed policy does not receive fallback gain.
    pub strict: bool,
}

/// An already measured record. Lint does not decode it.
pub struct RecordedDelivery<'a> {
    /// Project-relative path.
    pub path: &'a str,
    /// Pre-policy loudness record.
    pub loudness: SoundLoudness,
    /// Finite-sample scan of those frames.
    pub samples: SampleScan,
    /// Frame bytes already counted.
    pub decoded_bytes: u64,
    /// Samples already visited.
    pub samples_checked: u64,
    /// `.meta` settings RON.
    pub settings_text: Option<&'a str>,
    /// Project root that holds `loudness.toml`.
    pub project_root: &'a Path,
    /// When set, a malformed policy does not receive fallback gain.
    pub strict: bool,
}

/// Cache of pre-policy measurements, keyed by the source bytes and the decode caps.
#[derive(Debug, Default)]
pub struct MeterEvidence {
    slots: HashMap<String, Slot>,
    /// Decodes this cache has performed.
    pub decodes: u64,
    /// Lookups that did not decode.
    pub reuses: u64,
    /// Frame bytes stored. Failed decodes add 0.
    pub decoded_bytes: u64,
    /// Samples visited. Failed decodes add 0.
    pub samples_checked: u64,
}

#[derive(Clone, Debug)]
struct Slot {
    outcome: SlotOutcome,
    impulse: Option<Result<(), String>>,
}

#[derive(Clone, Debug)]
enum SlotOutcome {
    Measured {
        loudness: SoundLoudness,
        samples: SampleScan,
        decoded_bytes: u64,
        samples_checked: u64,
    },
    Failed {
        rule_id: &'static str,
        message: String,
    },
}

struct Resolved {
    class: SoundDeliveryClass,
    budget: ClassBudget,
    effective: EffectivePolicy,
    normalize: bool,
    impulse: bool,
    pre_mastered: bool,
}

struct GainView {
    measured_integrated_lufs: Option<f32>,
    single_channel_lufs: Option<f32>,
    measured_true_peak_db: Option<f32>,
    limited_true_peak_db: Option<f32>,
    measured_gain_db: f32,
    limited_gain_db: f32,
    peak_limited: bool,
    sample_rate: u32,
    channels: u32,
    duration_secs: f64,
}

/// Lints one sound. Identical bytes and decode caps reuse the cached meter record.
#[must_use]
pub fn lint_sound(input: &AudioLintInput<'_>, meter: &mut MeterEvidence) -> AudioLintReport {
    let _span = tracing::debug_span!(
        target: "regia_asset_pipeline",
        "audio_lint",
        path = input.path
    )
    .entered();
    let file = load_delivery_file(input.project_root);
    let (parsed, settings_problem) = AudioImporterSettings::from_meta_string(input.settings_text);
    let settings_ok = settings_problem.is_none();
    let settings = if settings_ok {
        parsed
    } else {
        AudioImporterSettings::default()
    };
    let resolved = resolve(&file, &settings, settings_ok);
    let limits = decode_limits(resolved.budget);
    let key = cache_key(input.bytes, limits);
    let reused = meter.slots.contains_key(&key);
    if reused {
        meter.reuses += 1;
    } else {
        let outcome = decode_outcome(meter, input.bytes, input.path, limits);
        meter.slots.insert(
            key.clone(),
            Slot {
                outcome,
                impulse: None,
            },
        );
    }
    let impulse = if resolved.impulse {
        ensure_impulse(meter, &key, input.bytes)
    } else {
        None
    };
    let outcome = meter.slots.get(&key).map(|slot| slot.outcome.clone());
    judge(JudgeCtx {
        path: input.path,
        content: input.bytes,
        settings_text: input.settings_text.unwrap_or(""),
        strict: input.strict,
        file: &file,
        settings: &settings,
        settings_ok,
        settings_problem: settings_problem.as_deref(),
        resolved: &resolved,
        outcome: outcome.as_ref(),
        impulse: impulse.as_ref(),
        meter,
        meter_reused: reused,
    })
}

/// Lints a record the caller already measured. `meter` is not updated.
#[must_use]
pub fn lint_record(record: &RecordedDelivery<'_>, meter: &MeterEvidence) -> AudioLintReport {
    let file = load_delivery_file(record.project_root);
    let (parsed, settings_problem) = AudioImporterSettings::from_meta_string(record.settings_text);
    let settings_ok = settings_problem.is_none();
    let settings = if settings_ok {
        parsed
    } else {
        AudioImporterSettings::default()
    };
    let resolved = resolve(&file, &settings, settings_ok);
    let outcome = SlotOutcome::Measured {
        loudness: record.loudness,
        samples: record.samples,
        decoded_bytes: record.decoded_bytes,
        samples_checked: record.samples_checked,
    };
    let tag = record.samples_checked.to_le_bytes();
    judge(JudgeCtx {
        path: record.path,
        content: &tag,
        settings_text: record.settings_text.unwrap_or(""),
        strict: record.strict,
        file: &file,
        settings: &settings,
        settings_ok,
        settings_problem: settings_problem.as_deref(),
        resolved: &resolved,
        outcome: Some(&outcome),
        impulse: None,
        meter,
        meter_reused: false,
    })
}

/// Reads `loudness.toml` and the engine class table. No sound is decoded.
#[must_use]
pub fn project_view(project_root: &Path) -> AudioPolicyView {
    let file = load_delivery_file(project_root);
    let resolved = resolve(&file, &AudioImporterSettings::default(), true);
    AudioPolicyView {
        delivery: file,
        effective: resolved.effective,
        units: AudioUnits::default(),
    }
}

struct JudgeCtx<'a> {
    path: &'a str,
    content: &'a [u8],
    settings_text: &'a str,
    strict: bool,
    file: &'a AudioDeliveryFile,
    settings: &'a AudioImporterSettings,
    settings_ok: bool,
    settings_problem: Option<&'a str>,
    resolved: &'a Resolved,
    outcome: Option<&'a SlotOutcome>,
    impulse: Option<&'a Result<(), String>>,
    meter: &'a MeterEvidence,
    meter_reused: bool,
}

fn judge(ctx: JudgeCtx<'_>) -> AudioLintReport {
    let acceptance = acceptance_of(ctx.file, ctx.settings_ok, ctx.strict);
    let applied = !matches!(acceptance, PolicyAcceptance::Refused);
    let gain = gain_view(
        ctx.outcome,
        ctx.resolved,
        ctx.file,
        ctx.settings,
        ctx.settings_ok,
        applied,
    );
    let mut findings = Vec::new();
    let mut states = Vec::new();
    push_policy_findings(&mut findings, ctx.settings_problem, ctx.file.problem());
    push_outcome_findings(
        &mut findings,
        &mut states,
        ctx.outcome,
        ctx.resolved,
        &gain,
        ctx.impulse,
        ctx.settings,
    );
    let drop_loop = findings.iter().any(|finding| finding.rule_id == RULE_LOOP);
    findings.sort_by(|left, right| {
        left.rule_id
            .cmp(&right.rule_id)
            .then(severity_rank(left.severity).cmp(&severity_rank(right.severity)))
    });
    let (asset_decoded_bytes, asset_samples_checked, samples) = asset_scan(ctx.outcome);
    AudioLintReport {
        path: ctx.path.to_string(),
        cleanliness: cleanliness_of(&findings),
        acceptance,
        pre_mastered: ctx.resolved.pre_mastered,
        states,
        findings,
        measured_integrated_lufs: gain.measured_integrated_lufs,
        single_channel_lufs: gain.single_channel_lufs,
        measured_true_peak_db: gain.measured_true_peak_db,
        limited_true_peak_db: gain.limited_true_peak_db,
        measured_gain_db: gain.measured_gain_db,
        limited_gain_db: gain.limited_gain_db,
        peak_limited: gain.peak_limited,
        sample_rate: gain.sample_rate,
        channels: gain.channels,
        duration_secs: gain.duration_secs,
        samples,
        asset_decoded_bytes,
        asset_samples_checked,
        effective: ctx.resolved.effective.clone(),
        units: AudioUnits::default(),
        work: AudioLintWork {
            decodes: ctx.meter.decodes,
            reuses: ctx.meter.reuses,
            decoded_bytes: ctx.meter.decoded_bytes,
            samples_checked: ctx.meter.samples_checked,
            meter_reused: ctx.meter_reused,
        },
        evidence_key: evidence_key(
            ctx.content,
            ctx.settings_text,
            ctx.file,
            ctx.resolved.class,
            ctx.strict,
        ),
        preview: preview_of(ctx.settings, ctx.settings_ok, drop_loop, ctx.file),
    }
}

fn acceptance_of(file: &AudioDeliveryFile, settings_ok: bool, strict: bool) -> PolicyAcceptance {
    if file.accepted() && settings_ok {
        PolicyAcceptance::Accepted
    } else if strict {
        PolicyAcceptance::Refused
    } else {
        PolicyAcceptance::Fallback
    }
}

fn push_policy_findings(findings: &mut Vec<AudioFinding>, settings: Option<&str>, policy: Option<&str>) {
    if let Some(problem) = settings {
        findings.push(finding(RULE_POLICY, AudioSeverity::Error, problem));
    }
    if let Some(problem) = policy {
        findings.push(finding(RULE_POLICY, AudioSeverity::Error, problem));
    }
}

fn push_outcome_findings(
    findings: &mut Vec<AudioFinding>,
    states: &mut Vec<AudioMeasureState>,
    outcome: Option<&SlotOutcome>,
    resolved: &Resolved,
    gain: &GainView,
    impulse: Option<&Result<(), String>>,
    settings: &AudioImporterSettings,
) {
    match outcome {
        Some(SlotOutcome::Failed { rule_id, message }) => {
            findings.push(finding(rule_id, AudioSeverity::Error, message));
        }
        Some(SlotOutcome::Measured {
            loudness, samples, ..
        }) => {
            push_sample_states(findings, states, loudness, *samples);
            push_budget_findings(findings, loudness, resolved);
            if let Some(problem) = describe_loop(
                settings.loop_start_secs,
                settings.loop_end_secs,
                loudness.duration_secs(),
            ) {
                findings.push(finding(RULE_LOOP, AudioSeverity::Error, problem));
            }
        }
        None => {}
    }
    if resolved.impulse {
        states.push(AudioMeasureState::Impulse);
        match impulse {
            Some(Ok(())) => findings.push(finding(
                RULE_IMPULSE,
                AudioSeverity::Info,
                "impulse response fits the desktop tier",
            )),
            Some(Err(message)) => findings.push(finding(RULE_IMPULSE, AudioSeverity::Error, message)),
            None => {}
        }
    }
    if gain.peak_limited {
        findings.push(finding(
            RULE_TRUE_PEAK,
            AudioSeverity::Warning,
            format!(
                "measured true peak {} dBTP, limited true peak {} dBTP; measured gain {} dB, limited gain {} dB",
                fmt_opt(gain.measured_true_peak_db),
                fmt_opt(gain.limited_true_peak_db),
                gain.measured_gain_db,
                gain.limited_gain_db
            ),
        ));
    }
}

fn push_sample_states(
    findings: &mut Vec<AudioFinding>,
    states: &mut Vec<AudioMeasureState>,
    loudness: &SoundLoudness,
    samples: SampleScan,
) {
    if loudness.short_clip {
        states.push(AudioMeasureState::ShortClip);
        findings.push(finding(
            RULE_SHORT_CLIP,
            AudioSeverity::Info,
            "shorter than one 400 ms gating block; integrated loudness is ungated",
        ));
    }
    if samples == SampleScan::NonFinite {
        findings.push(finding(
            RULE_NON_FINITE,
            AudioSeverity::Error,
            "a decoded sample is NaN or infinite",
        ));
        return;
    }
    if samples != SampleScan::Finite {
        return;
    }
    if loudness.integrated_lufs.is_none() {
        states.push(AudioMeasureState::Silence);
        findings.push(finding(
            RULE_SILENCE,
            AudioSeverity::Info,
            "no gating block above the absolute gate",
        ));
    } else {
        states.push(AudioMeasureState::Measured);
        findings.push(finding(
            RULE_MEASURED,
            AudioSeverity::Info,
            "integrated loudness is LUFS as played",
        ));
    }
    if loudness.dual_mono {
        states.push(AudioMeasureState::DualMono);
        findings.push(finding(
            RULE_DUAL_MONO,
            AudioSeverity::Info,
            "left and right match; single-channel LUFS is the as-played value minus 3.0103",
        ));
    }
}

fn push_budget_findings(findings: &mut Vec<AudioFinding>, loudness: &SoundLoudness, resolved: &Resolved) {
    let budget = resolved.budget;
    if loudness.sample_rate < budget.min_hz || loudness.sample_rate > budget.max_hz {
        findings.push(finding(
            RULE_SAMPLE_RATE,
            AudioSeverity::Warning,
            format!(
                "sample rate {} Hz is outside {}..={} Hz for class {}",
                loudness.sample_rate,
                budget.min_hz,
                budget.max_hz,
                resolved.class.as_str()
            ),
        ));
    }
    if loudness.duration_secs() > budget.max_secs {
        findings.push(finding(
            RULE_DURATION,
            AudioSeverity::Warning,
            format!(
                "duration {} s is past the {} s class budget",
                loudness.duration_secs(),
                budget.max_secs
            ),
        ));
    }
    let channels = source_channels(loudness);
    if channels > budget.max_channels {
        findings.push(finding(
            RULE_CHANNELS,
            AudioSeverity::Warning,
            format!(
                "source has {channels} channels; class {} allows {}",
                resolved.class.as_str(),
                budget.max_channels
            ),
        ));
    }
}

fn gain_view(
    outcome: Option<&SlotOutcome>,
    resolved: &Resolved,
    file: &AudioDeliveryFile,
    settings: &AudioImporterSettings,
    settings_ok: bool,
    applied: bool,
) -> GainView {
    let Some(SlotOutcome::Measured {
        loudness, samples, ..
    }) = outcome
    else {
        return GainView {
            measured_integrated_lufs: None,
            single_channel_lufs: None,
            measured_true_peak_db: None,
            limited_true_peak_db: None,
            measured_gain_db: 0.0,
            limited_gain_db: 0.0,
            peak_limited: false,
            sample_rate: 0,
            channels: 0,
            duration_secs: 0.0,
        };
    };
    let mut record = *loudness;
    let target = (settings_ok).then_some(settings.target_lufs).flatten();
    let measured_gain_db = if applied {
        raw_gain(&record, &file.policy, resolved.normalize, target)
    } else {
        0.0
    };
    if applied {
        record.apply_policy(&file.policy, resolved.normalize, target);
    }
    let limited_gain_db = if applied { record.gain_db } else { 0.0 };
    let peak_limited = applied && record.peak_limited;
    let measured_true_peak_db = match samples {
        SampleScan::Finite | SampleScan::NonFinite => loudness.true_peak_db,
        SampleScan::Unscanned => None,
    };
    let integrated = (*samples == SampleScan::Finite)
        .then_some(loudness.integrated_lufs)
        .flatten();
    GainView {
        single_channel_lufs: (loudness.dual_mono)
            .then_some(integrated)
            .flatten()
            .map(|value| value - DUAL_MONO_OFFSET_LU),
        limited_true_peak_db: applied
            .then_some(measured_true_peak_db)
            .flatten()
            .map(|peak| peak + limited_gain_db),
        measured_integrated_lufs: integrated,
        measured_true_peak_db,
        measured_gain_db,
        limited_gain_db,
        peak_limited,
        sample_rate: loudness.sample_rate,
        channels: source_channels(loudness),
        duration_secs: loudness.duration_secs(),
    }
}

fn raw_gain(
    loudness: &SoundLoudness,
    policy: &LoudnessPolicy,
    normalize: bool,
    target_override: Option<f32>,
) -> f32 {
    if !normalize {
        return 0.0;
    }
    let Some(measured) = loudness.integrated_lufs else {
        return 0.0;
    };
    let target = target_override
        .filter(|value| value.is_finite())
        .unwrap_or(policy.target_lufs);
    let gain = target - measured;
    if gain.is_finite() { gain } else { 0.0 }
}

fn source_channels(loudness: &SoundLoudness) -> u32 {
    if loudness.dual_mono { 1 } else { 2 }
}

fn asset_scan(outcome: Option<&SlotOutcome>) -> (u64, u64, SampleScan) {
    match outcome {
        Some(SlotOutcome::Measured {
            decoded_bytes,
            samples_checked,
            samples,
            ..
        }) => (*decoded_bytes, *samples_checked, *samples),
        Some(SlotOutcome::Failed { .. }) | None => (0, 0, SampleScan::Unscanned),
    }
}

fn cleanliness_of(findings: &[AudioFinding]) -> LintCleanliness {
    if findings
        .iter()
        .any(|finding| finding.severity == AudioSeverity::Error)
    {
        LintCleanliness::Errors
    } else if findings
        .iter()
        .any(|finding| finding.severity == AudioSeverity::Warning)
    {
        LintCleanliness::Warnings
    } else {
        LintCleanliness::Clean
    }
}

fn preview_of(
    settings: &AudioImporterSettings,
    settings_ok: bool,
    drop_loop: bool,
    file: &AudioDeliveryFile,
) -> AudioFixPreview {
    // A settings change is proposed only for a flagged settings defect: a malformed settings
    // string (`audio_invalid_policy`) resets to the defaults and an invalid loop range
    // (`audio_loop_range`) drops the loop. Any other sound keeps its sidecar as it is, so the
    // preview is empty and apply writes nothing.
    let shown = if !settings_ok {
        Some(AudioImporterSettings::default())
    } else if drop_loop {
        Some(settings.without_loop())
    } else {
        None
    };
    AudioFixPreview {
        settings_ron: shown
            .map(|settings| settings.to_partial_ron())
            .unwrap_or_default(),
        writes_media: false,
        apply_via: "editor.set_import_settings",
        loudness_toml: (!file.accepted()).then(crate::audio_cook::default_delivery_toml),
    }
}

fn decode_outcome(
    meter: &mut MeterEvidence,
    bytes: &[u8],
    path: &str,
    limits: SoundDecodeLimits,
) -> SlotOutcome {
    meter.decodes += 1;
    match measure_delivery(bytes.to_vec(), path, &limits) {
        Ok(measured) => {
            meter.decoded_bytes += measured.decoded_bytes;
            meter.samples_checked += measured.samples_checked;
            SlotOutcome::Measured {
                loudness: measured.loudness,
                samples: if measured.finite_samples {
                    SampleScan::Finite
                } else {
                    SampleScan::NonFinite
                },
                decoded_bytes: measured.decoded_bytes,
                samples_checked: measured.samples_checked,
            }
        }
        Err(error) => {
            let (rule_id, message) = failure_of(&error);
            SlotOutcome::Failed { rule_id, message }
        }
    }
}

fn ensure_impulse(meter: &mut MeterEvidence, key: &str, bytes: &[u8]) -> Option<Result<(), String>> {
    let slot = meter.slots.get_mut(key)?;
    if slot.impulse.is_none() && matches!(slot.outcome, SlotOutcome::Measured { .. }) {
        let checked = crate::audio_cook::check_impulse_response(bytes).map_err(|error| error.to_string());
        slot.impulse = Some(checked);
    }
    slot.impulse.clone()
}

fn failure_of(error: &AudioError) -> (&'static str, String) {
    match error {
        AudioError::DecodeLimit { .. } => (RULE_DECODE, error.to_string()),
        _ => (RULE_UNREADABLE, error.to_string()),
    }
}

fn cache_key(bytes: &[u8], limits: SoundDecodeLimits) -> String {
    format!(
        "{}:{:x}:{}",
        blake3::hash(bytes).to_hex(),
        limits.max_secs.to_bits(),
        limits.max_bytes
    )
}

fn decode_limits(budget: ClassBudget) -> SoundDecodeLimits {
    let engine = SoundDecodeLimits::default();
    SoundDecodeLimits {
        max_secs: engine.max_secs,
        max_bytes: budget.max_decoded_bytes.min(engine.max_bytes),
    }
}

fn evidence_key(
    content: &[u8],
    settings: &str,
    file: &AudioDeliveryFile,
    class: SoundDeliveryClass,
    strict: bool,
) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(content);
    hasher.update(settings.as_bytes());
    hasher.update(&file.policy.target_lufs.to_le_bytes());
    hasher.update(&file.policy.true_peak_ceiling_db.to_le_bytes());
    hasher.update(class.as_str().as_bytes());
    hasher.update(&[u8::from(strict)]);
    // A rejected policy changes what applies, and its message is in the findings.
    if let Some(problem) = file.problem() {
        hasher.update(b"rejected");
        hasher.update(problem.as_bytes());
    }
    // The project's limits for this class, as `resolve` applies them. Each set field is tagged, so
    // two limits of the same value do not hash alike.
    let over = file
        .accepted()
        .then(|| file.classes.get(&class).copied())
        .flatten()
        .unwrap_or_default();
    let fields = [
        over.min_sample_rate.map(u64::from),
        over.max_sample_rate.map(u64::from),
        over.max_channels.map(u64::from),
        over.max_duration_secs.map(f64::to_bits),
        over.max_decoded_bytes,
        over.normalize.map(u64::from),
    ];
    for (tag, value) in (0u8..).zip(fields) {
        if let Some(value) = value {
            hasher.update(&[tag]);
            hasher.update(&value.to_le_bytes());
        }
    }
    hasher.finalize().to_hex().to_string()
}

fn resolve(file: &AudioDeliveryFile, settings: &AudioImporterSettings, settings_ok: bool) -> Resolved {
    let (class, class_provenance) = resolve_class(file, settings, settings_ok);
    let over = if file.accepted() {
        file.classes.get(&class).copied()
    } else {
        None
    };
    let budget = class.budget().overlay(over.unwrap_or_default());
    let thresholds_provenance = if file.present() && !file.accepted() {
        PROVENANCE_INVALID
    } else if over.is_some_and(crate::audio_cook::ClassThresholdOverride::is_override) {
        PROVENANCE_PROJECT
    } else {
        class_provenance
    };
    let impulse = class == SoundDeliveryClass::Impulse || (settings_ok && settings.is_impulse_response());
    let normalize = if impulse {
        false
    } else if settings_ok {
        settings.normalize.unwrap_or(budget.normalize)
    } else {
        true
    };
    let normalize_provenance =
        normalize_provenance(file, settings, settings_ok, impulse, over, class_provenance);
    let (target_lufs, target_provenance) = resolve_named(
        settings_ok.then_some(settings.target_lufs).flatten(),
        file.accepted() && file.target_from_file,
        file.policy.target_lufs,
        file,
    );
    let (true_peak_ceiling_db, ceiling_provenance) = resolve_named(
        None,
        file.accepted() && file.ceiling_from_file,
        file.policy.true_peak_ceiling_db,
        file,
    );
    let pre_mastered = settings_ok && settings.normalize == Some(false) && !impulse;
    Resolved {
        effective: EffectivePolicy {
            class_name: class.as_str().to_string(),
            class_provenance: class_provenance.to_string(),
            target_lufs,
            target_provenance: target_provenance.to_string(),
            true_peak_ceiling_db,
            ceiling_provenance: ceiling_provenance.to_string(),
            normalize,
            normalize_provenance: normalize_provenance.to_string(),
            min_sample_rate: budget.min_hz,
            max_sample_rate: budget.max_hz,
            max_channels: budget.max_channels,
            max_duration_secs: budget.max_secs,
            max_decoded_bytes: budget.max_decoded_bytes,
            thresholds_provenance: thresholds_provenance.to_string(),
        },
        class,
        budget,
        normalize,
        impulse,
        pre_mastered,
    }
}

fn resolve_class(
    file: &AudioDeliveryFile,
    settings: &AudioImporterSettings,
    settings_ok: bool,
) -> (SoundDeliveryClass, &'static str) {
    if settings_ok && let Some(class) = settings.class {
        return (class, PROVENANCE_ASSET);
    }
    if file.accepted()
        && let Some(class) = file.default_class
    {
        return (class, PROVENANCE_PROJECT);
    }
    if file.present() && !file.accepted() {
        (SoundDeliveryClass::Sfx, PROVENANCE_INVALID)
    } else {
        (SoundDeliveryClass::Sfx, PROVENANCE_ENGINE)
    }
}

fn resolve_named(
    asset: Option<f32>,
    from_file: bool,
    file_value: f32,
    file: &AudioDeliveryFile,
) -> (f32, &'static str) {
    if let Some(value) = asset {
        return (value, PROVENANCE_ASSET);
    }
    if from_file {
        return (file_value, PROVENANCE_PROJECT);
    }
    if file.present() && !file.accepted() {
        (file_value, PROVENANCE_INVALID)
    } else {
        (file_value, PROVENANCE_ENGINE)
    }
}

fn normalize_provenance(
    file: &AudioDeliveryFile,
    settings: &AudioImporterSettings,
    settings_ok: bool,
    impulse: bool,
    over: Option<crate::audio_cook::ClassThresholdOverride>,
    class_provenance: &'static str,
) -> &'static str {
    if settings_ok
        && (impulse || settings.normalize.is_some())
        && (settings.is_impulse_response() || settings.normalize.is_some())
    {
        return PROVENANCE_ASSET;
    }
    if over.is_some_and(|item| item.normalize.is_some()) && file.accepted() {
        return PROVENANCE_PROJECT;
    }
    if file.present() && !file.accepted() {
        PROVENANCE_INVALID
    } else {
        class_provenance
    }
}

fn finding(rule_id: &str, severity: AudioSeverity, message: impl Into<String>) -> AudioFinding {
    AudioFinding {
        rule_id: rule_id.to_string(),
        severity,
        message: message.into(),
    }
}

fn severity_rank(severity: AudioSeverity) -> u8 {
    match severity {
        AudioSeverity::Error => 0,
        AudioSeverity::Warning => 1,
        AudioSeverity::Info => 2,
    }
}

fn fmt_opt(value: Option<f32>) -> String {
    match value {
        Some(number) => number.to_string(),
        None => "none".to_string(),
    }
}

fn describe_loop(start: Option<f64>, end: Option<f64>, duration: f64) -> Option<String> {
    match (start, end) {
        (None, None) => None,
        (Some(start), Some(end))
            if start.is_finite()
                && end.is_finite()
                && start >= 0.0
                && end > start
                && start <= duration
                && end <= duration =>
        {
            None
        }
        (Some(start), Some(end)) => Some(format!(
            "loop {start}..{end} s is not a range inside the {duration} s clip"
        )),
        _ => Some("loop range needs both a start and an end".to_string()),
    }
}
