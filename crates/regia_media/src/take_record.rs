// SPDX-License-Identifier: MPL-2.0
//! The take record: the JSON file `capture.stop` writes beside a live-captured take
//! (`docs/formats/take-record.md`, format `take-record`).
//!
//! `<take stem>.take.json` repeats the stop report's facts under the report's own field names, and
//! adds what a program that opens the folder later cannot ask the engine for: the take's SHA-256,
//! when it started, which project and level it shows, its color tags, and the `.frec` input
//! recording that re-renders it. It is written for failed takes too, so a dropped frame stays
//! visible after the engine exits.

use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::live_capture::{DropCause, DropCounts, DropEvent, DropFailureReport, MAX_DROP_EVENTS};

/// Current `record_version`.
pub const TAKE_RECORD_VERSION: u32 = 1;
/// File-name suffix of a take record, after the take's stem.
pub const TAKE_RECORD_SUFFIX: &str = ".take.json";
/// Largest record file the reader accepts, in bytes.
pub const MAX_TAKE_RECORD_BYTES: u64 = 4 * 1024 * 1024;

/// Why a take record was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TakeRecordError {
    /// The file is larger than [`MAX_TAKE_RECORD_BYTES`].
    #[error("take record is {0} bytes; the limit is {MAX_TAKE_RECORD_BYTES}")]
    TooLarge(u64),
    /// Not JSON, or a field is missing or has the wrong type.
    #[error("take record is malformed: {0}")]
    Malformed(String),
    /// `record_version` is 0 or newer than this build reads.
    #[error("take record has record_version {0}; this build reads 1 to {TAKE_RECORD_VERSION}")]
    UnsupportedVersion(u32),
    /// `failure_report.events` holds more than [`MAX_DROP_EVENTS`] entries.
    #[error("take record lists {0} drop events; the limit is {MAX_DROP_EVENTS}")]
    TooManyEvents(usize),
}

/// Color tags of the take's video track.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TakeColor {
    /// Color primaries (`bt709`).
    pub primaries: String,
    /// Transfer function (`srgb`, IEC 61966-2-1).
    pub transfer: String,
    /// Luma/chroma matrix (`bt709`).
    pub matrix: String,
    /// Sample range (`limited`).
    pub range: String,
}

impl TakeColor {
    /// The tags live capture writes into every container: BT.709 primaries and matrix, sRGB
    /// transfer, limited range ([`crate::mux::WebmColour::SRGB_BT709_LIMITED`]).
    #[must_use]
    pub fn srgb_bt709_limited() -> Self {
        Self {
            primaries: "bt709".to_owned(),
            transfer: "srgb".to_owned(),
            matrix: "bt709".to_owned(),
            range: "limited".to_owned(),
        }
    }
}

/// The input recording saved with a take (`capture.start { record_inputs: true }`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TakeInputRecording {
    /// Path of the `.frec` (or `.regiademo`) file, relative to the record.
    pub path: String,
    /// SHA-256 of that file, 64 lowercase hex digits.
    pub sha256: String,
    /// Recorded fixed steps.
    pub steps: u64,
    /// Fixed steps per second.
    pub tick_rate_hz: u32,
    /// Seed the recording was started with.
    pub seed: u64,
    /// Whether the recording holds world snapshots, which `demo.play` needs to restore the start
    /// state.
    pub has_world_snapshots: bool,
}

/// One take, as written to `<take stem>.take.json`. Readers ignore fields they do not know.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TakeRecord {
    /// Format version ([`TAKE_RECORD_VERSION`]).
    pub record_version: u32,
    /// Version of the engine that wrote the take.
    pub engine_version: String,
    /// `[project] id` of the project manifest; empty when the app has none.
    pub project_id: String,
    /// Level that was current when the take started; empty when there was none.
    pub scene: String,
    /// Start time, RFC 3339 UTC.
    pub started_utc: String,
    /// Media duration in milliseconds.
    pub duration_ms: f64,
    /// Path of the take, relative to the record.
    pub path: String,
    /// Size of the take in bytes; 0 when the encoder left no finished file.
    pub bytes: u64,
    /// SHA-256 of the take, 64 lowercase hex digits; empty when the encoder left no finished file.
    pub sha256: String,
    /// `ok` or `failed`.
    pub status: String,
    /// Protocol error code of a failed take.
    pub error_code: Option<String>,
    /// Container (`matroska` or `webm`).
    pub container: String,
    /// Video codec name.
    pub codec: String,
    /// Encoder backend label.
    pub backend: String,
    /// Picture width in pixels.
    pub width: u32,
    /// Picture height in pixels.
    pub height: u32,
    /// Frame-rate numerator.
    pub fps_num: u32,
    /// Frame-rate denominator.
    pub fps_den: u32,
    /// Pacing mode (`realtime` or `fixed`).
    pub pacing: String,
    /// Color tags of the video track.
    pub color: TakeColor,
    /// Whether the game's HUD is in the picture.
    pub hud: bool,
    /// Frames taken from the renderer.
    pub frames_captured: u64,
    /// Frames written to the container.
    pub frames_encoded: u64,
    /// Dropped video frames.
    pub dropped_frames: u64,
    /// Drops by cause.
    pub drops: DropCounts,
    /// What failed, when `status` is `failed` because of drops or the encoder.
    pub failure_report: Option<DropFailureReport>,
    /// Whether the take has an audio track.
    pub audio: bool,
    /// Audio codec (`none` without audio).
    pub audio_codec: String,
    /// Audio source (`live_tap`, `offline_pump` or `disabled`).
    pub audio_mode: String,
    /// Audio sample rate in Hz; 0 without audio.
    pub audio_sample_rate: u32,
    /// Audio channels; 0 without audio.
    pub audio_channels: u32,
    /// Last measured audio/video offset in milliseconds.
    pub av_sync_offset_ms: f64,
    /// Largest measured audio/video offset in milliseconds.
    pub max_av_sync_offset_ms: f64,
    /// The input recording saved with the take, if any.
    pub input_recording: Option<TakeInputRecording>,
}

impl TakeRecord {
    /// The record as pretty JSON with a trailing newline.
    ///
    /// # Errors
    /// [`TakeRecordError::Malformed`] when serialization fails.
    pub fn to_json(&self) -> Result<String, TakeRecordError> {
        let mut text =
            serde_json::to_string_pretty(self).map_err(|e| TakeRecordError::Malformed(e.to_string()))?;
        text.push('\n');
        Ok(text)
    }

    /// Reads a record. The version is checked before the other fields, so a newer record is
    /// refused by its version and not by a field this build does not have.
    ///
    /// # Errors
    /// [`TakeRecordError`]: too large, malformed, an unsupported version, or too many drop events.
    pub fn from_json(bytes: &[u8]) -> Result<Self, TakeRecordError> {
        #[derive(Deserialize)]
        struct Head {
            record_version: u32,
        }
        let len = bytes.len() as u64;
        if len > MAX_TAKE_RECORD_BYTES {
            return Err(TakeRecordError::TooLarge(len));
        }
        let malformed = |e: serde_json::Error| TakeRecordError::Malformed(e.to_string());
        let head: Head = serde_json::from_slice(bytes).map_err(malformed)?;
        if !(1..=TAKE_RECORD_VERSION).contains(&head.record_version) {
            return Err(TakeRecordError::UnsupportedVersion(head.record_version));
        }
        let record: Self = serde_json::from_slice(bytes).map_err(malformed)?;
        let events = record.failure_report.as_ref().map_or(0, |r| r.events.len());
        if events > MAX_DROP_EVENTS {
            return Err(TakeRecordError::TooManyEvents(events));
        }
        Ok(record)
    }

    /// A complete record that uses every field: a failed take with one drop event, audio and an
    /// input recording (documentation, fuzz fixture, tests).
    #[must_use]
    pub fn example() -> Self {
        let drops = DropCounts {
            readback_ring: 1,
            ..DropCounts::default()
        };
        Self {
            record_version: TAKE_RECORD_VERSION,
            engine_version: "0.9.3".to_owned(),
            project_id: "harbor".to_owned(),
            scene: "docks".to_owned(),
            started_utc: "2026-12-31T18:04:05Z".to_owned(),
            duration_ms: 2000.0,
            path: "flight.mkv".to_owned(),
            bytes: 4096,
            sha256: "0".repeat(64),
            status: "failed".to_owned(),
            error_code: Some("capture_frames_dropped".to_owned()),
            container: "matroska".to_owned(),
            codec: "ffv1".to_owned(),
            backend: "ffmpeg_pipe_ffv1".to_owned(),
            width: 1920,
            height: 1080,
            fps_num: 60,
            fps_den: 1,
            pacing: "realtime".to_owned(),
            color: TakeColor::srgb_bt709_limited(),
            hud: false,
            frames_captured: 119,
            frames_encoded: 119,
            dropped_frames: 1,
            drops,
            failure_report: Some(DropFailureReport {
                code: "capture_frames_dropped".to_owned(),
                summary: "1 video frame dropped".to_owned(),
                dropped_frames: 1,
                dropped_audio_samples: 0,
                drops,
                events: vec![DropEvent {
                    frame_index: 5,
                    pts_ms: 83.5,
                    cause: DropCause::ReadbackRing,
                    detail: "all readback slots were in flight".to_owned(),
                }],
                events_truncated: false,
                hint: "raise ring_depth".to_owned(),
            }),
            audio: true,
            audio_codec: "pcm_s16le".to_owned(),
            audio_mode: "live_tap".to_owned(),
            audio_sample_rate: 48_000,
            audio_channels: 2,
            av_sync_offset_ms: 1.5,
            max_av_sync_offset_ms: 4.25,
            input_recording: Some(TakeInputRecording {
                path: "flight.frec".to_owned(),
                sha256: "1".repeat(64),
                steps: 120,
                tick_rate_hz: 60,
                seed: 42,
                has_world_snapshots: true,
            }),
        }
    }
}

/// The record path of a take: `takes/flight.mkv` gives `takes/flight.take.json`. Takes that differ
/// only in their extension share one record, which names its take in `path`.
#[must_use]
pub fn take_record_path(take: &Path) -> PathBuf {
    let mut name = take.file_stem().unwrap_or(OsStr::new("take")).to_os_string();
    name.push(TAKE_RECORD_SUFFIX);
    take.with_file_name(name)
}

/// `target` as seen from the folder of `record`, with `/` separators. Falls back to `target` itself
/// when the two share no root (another Windows drive).
#[must_use]
pub fn path_beside_record(record: &Path, target: &Path) -> String {
    let folder = record.parent().unwrap_or(Path::new(""));
    let from: Vec<Component<'_>> = folder.components().collect();
    let to: Vec<Component<'_>> = target.components().collect();
    let shared = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    if shared == 0 && (folder.is_absolute() || target.is_absolute()) {
        return target.to_string_lossy().into_owned();
    }
    let up = from[shared..].iter().map(|_| "..".to_owned());
    let down = to[shared..]
        .iter()
        .map(|c| c.as_os_str().to_string_lossy().into_owned());
    up.chain(down).collect::<Vec<_>>().join("/")
}

/// The version of a take record, `Ok(None)` for a file without a `record_version` (the
/// `regia upgrade-project` probe skips it).
///
/// # Errors
/// A `record_version` that is not a 32-bit unsigned number.
pub fn probe_version(bytes: &[u8]) -> Result<Option<u32>, String> {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(bytes) else {
        return Ok(None);
    };
    let Some(version) = value.get("record_version") else {
        return Ok(None);
    };
    version
        .as_u64()
        .and_then(|v| u32::try_from(v).ok())
        .map(Some)
        .ok_or_else(|| "take record without a numeric record_version".to_owned())
}

/// The field and variant lists `cargo xtask check-formats` hashes for `take-record`.
#[must_use]
pub fn take_record_schema_fingerprint() -> String {
    use regia_core::schema::{join_field_lists, serde_field_names, serde_variant_names};
    join_field_lists(&[
        serde_field_names::<TakeRecord>(),
        serde_field_names::<TakeColor>(),
        serde_field_names::<DropCounts>(),
        serde_field_names::<DropFailureReport>(),
        serde_field_names::<DropEvent>(),
        serde_variant_names::<DropCause>(),
        serde_field_names::<TakeInputRecording>(),
    ])
}

/// `take-record` is at its first version: no migration steps.
#[must_use]
pub fn take_record_migration_sources() -> Vec<u32> {
    Vec::new()
}

/// The `regia upgrade-project` migrator: version 1 is current, so there is nothing older to migrate
/// from.
///
/// # Errors
/// Always, for any `from` (no older version exists).
pub fn migrate_take_record(_bytes: &[u8], from: u32) -> Result<Vec<u8>, String> {
    Err(format!(
        "no take-record migrator from v{from} (v1 is the first version)"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn example_value() -> serde_json::Value {
        serde_json::to_value(TakeRecord::example()).expect("example serializes")
    }

    fn read(value: &serde_json::Value) -> Result<TakeRecord, TakeRecordError> {
        TakeRecord::from_json(value.to_string().as_bytes())
    }

    #[test]
    fn example_round_trips_and_is_stable_text() {
        let record = TakeRecord::example();
        let text = record.to_json().expect("writes");
        assert!(text.ends_with("}\n"));
        let back = TakeRecord::from_json(text.as_bytes()).expect("reads");
        assert_eq!(back, record);
        assert_eq!(back.to_json().expect("writes"), text);
    }

    /// The frozen version 1 file (`format-corpus/take-record/v1.json`) is the example, byte for byte.
    #[test]
    fn frozen_v1_file_is_the_example() {
        let frozen = include_str!("../../regia_agent/tests/fixtures/format-corpus/take-record/v1.json");
        assert_eq!(
            TakeRecord::from_json(frozen.as_bytes()),
            Ok(TakeRecord::example())
        );
        assert_eq!(TakeRecord::example().to_json().as_deref(), Ok(frozen));
    }

    #[test]
    fn reader_ignores_unknown_fields_and_refuses_missing_ones() {
        let mut value = example_value();
        value["later_field"] = serde_json::json!({ "x": 1 });
        value["color"]["later_field"] = serde_json::json!("y");
        assert_eq!(read(&value), Ok(TakeRecord::example()));

        let mut value = example_value();
        value.as_object_mut().expect("object").remove("sha256");
        assert!(matches!(read(&value), Err(TakeRecordError::Malformed(m)) if m.contains("sha256")));
    }

    #[test]
    fn newer_version_is_refused_by_version_before_its_fields() {
        let newer = serde_json::json!({ "record_version": TAKE_RECORD_VERSION + 1 });
        assert_eq!(
            read(&newer),
            Err(TakeRecordError::UnsupportedVersion(TAKE_RECORD_VERSION + 1))
        );
        let zero = serde_json::json!({ "record_version": 0 });
        assert_eq!(read(&zero), Err(TakeRecordError::UnsupportedVersion(0)));
    }

    #[test]
    fn size_and_event_limits_hold() {
        let big = vec![b' '; MAX_TAKE_RECORD_BYTES as usize + 1];
        assert_eq!(
            TakeRecord::from_json(&big),
            Err(TakeRecordError::TooLarge(MAX_TAKE_RECORD_BYTES + 1))
        );

        let mut record = TakeRecord::example();
        let report = record.failure_report.as_mut().expect("example has a report");
        let event = report.events[0].clone();
        report.events = vec![event.clone(); MAX_DROP_EVENTS];
        let text = record.to_json().expect("writes");
        assert!(TakeRecord::from_json(text.as_bytes()).is_ok());
        record
            .failure_report
            .as_mut()
            .expect("example has a report")
            .events
            .push(event);
        let text = record.to_json().expect("writes");
        assert_eq!(
            TakeRecord::from_json(text.as_bytes()),
            Err(TakeRecordError::TooManyEvents(MAX_DROP_EVENTS + 1))
        );
    }

    #[test]
    fn record_path_replaces_only_the_last_extension() {
        for (take, record) in [
            ("takes/flight.mkv", "takes/flight.take.json"),
            ("takes/flight.v2.webm", "takes/flight.v2.take.json"),
            ("flight", "flight.take.json"),
        ] {
            assert_eq!(take_record_path(Path::new(take)), PathBuf::from(record));
        }
    }

    #[test]
    fn paths_are_relative_to_the_record() {
        for (record, target, expected) in [
            ("/p/takes/a.take.json", "/p/takes/a.mkv", "a.mkv"),
            ("/p/takes/a.take.json", "/p/inputs/a.frec", "../inputs/a.frec"),
            ("/p/takes/a.take.json", "/p/takes/in/a.frec", "in/a.frec"),
            ("a.take.json", "a.mkv", "a.mkv"),
            ("takes/a.take.json", "/other/a.frec", "/other/a.frec"),
        ] {
            assert_eq!(
                path_beside_record(Path::new(record), Path::new(target)),
                expected,
                "{record} -> {target}"
            );
        }
    }

    #[test]
    fn probe_reads_only_take_records() {
        let text = TakeRecord::example().to_json().expect("writes");
        assert_eq!(probe_version(text.as_bytes()), Ok(Some(TAKE_RECORD_VERSION)));
        assert_eq!(probe_version(b"{\"version\": 1}"), Ok(None));
        assert_eq!(probe_version(b"not json"), Ok(None));
        assert!(probe_version(b"{\"record_version\": \"1\"}").is_err());
    }

    #[test]
    fn color_tags_match_the_muxer() {
        // Matroska/H.273 numbers: 1 = BT.709 (primaries and matrix), 13 = sRGB, range 1 = limited.
        let tags = crate::mux::WebmColour::SRGB_BT709_LIMITED;
        assert_eq!(
            (tags.primaries, tags.transfer, tags.matrix, tags.range),
            (1, 13, 1, 1)
        );
        let color = TakeColor::srgb_bt709_limited();
        assert_eq!(
            [&color.primaries, &color.transfer, &color.matrix, &color.range],
            ["bt709", "srgb", "bt709", "limited"]
        );
    }
}
