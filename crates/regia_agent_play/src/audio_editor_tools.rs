// SPDX-License-Identifier: MPL-2.0
//! `audio.editor_tools` (`book/agents/audio-editor-tools.md`, ADR-16853): offline verification and
//! editor-tool helpers for WSOLA pitch-preserving shuttle, forward/reverse scrub windows, and
//! 32-bit IEEE float WAV headroom round-trips.

use regia_audio::{
    DEFAULT_SCRUB_FADE_SECS, DEFAULT_SCRUB_WINDOW_SECS, FloatTakeRecorder, ShuttleError, ShuttleState,
    SoundAsset, SoundDecodeLimits, WAV_FORMAT_IEEE_FLOAT, decode_wav_f32, encode_wav_f32, scrub_window,
    shuttle_render,
};
use regia_ecs::prelude::World;
use serde_json::{Value, json};

use crate::protocol::{self, RpcError};

const MAX_TEST_SAMPLES: usize = 65_536;
const MAX_PREVIEW_SAMPLES: usize = 32;

fn bad_op(message: impl Into<String>, hint: &'static str) -> RpcError {
    RpcError::new(protocol::INVALID_PARAMS, "audio_editor_bad_op", message, hint)
}

fn shuttle_rpc_error(err: &ShuttleError) -> RpcError {
    let hint = match err {
        ShuttleError::Speed(_) => "pass a finite speed with magnitude in 0.25..=4.0",
        ShuttleError::Empty => "pass non-empty PCM samples",
        ShuttleError::Channels(_) => "pass 1 or 2 interleaved channels in complete frames",
        ShuttleError::Window(_) => "pass window_secs in (0, 2] and fade_secs >= 0",
        ShuttleError::SampleRate(_) => "pass sample_rate in 1..=384000",
    };
    RpcError::new(protocol::INVALID_PARAMS, err.code(), err.to_string(), hint)
}

/// Estimates fundamental frequency of a mono tone via interpolated rising zero-crossings.
fn measured_hz(samples: &[f32], sample_rate: f32) -> Option<f32> {
    if samples.len() < 16 {
        return None;
    }
    let from = samples.len() / 8;
    let to = samples.len() - samples.len() / 8;
    let (mut first, mut last, mut count) = (None, None, 0usize);
    for i in from.max(1)..to {
        let (a, b) = (samples[i - 1], samples[i]);
        if a < 0.0 && b >= 0.0 {
            let at = (i - 1) as f32 + a / (a - b);
            first.get_or_insert(at);
            last = Some(at);
            count += 1;
        }
    }
    let (first, last) = (first?, last?);
    (count > 1 && last > first).then(|| (count - 1) as f32 * sample_rate / (last - first))
}

fn opt_f32(params: &Value, key: &str, default: f32) -> Result<f32, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => v
            .as_f64()
            .filter(|x| x.is_finite())
            .map(|x| x as f32)
            .ok_or_else(|| {
                bad_op(
                    format!("`{key}` must be a finite number"),
                    "pass a finite JSON number",
                )
            }),
    }
}

fn opt_u32(params: &Value, key: &str, default: u32) -> Result<u32, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => v.as_u64().and_then(|n| u32::try_from(n).ok()).ok_or_else(|| {
            bad_op(
                format!("`{key}` must be a non-negative integer"),
                "pass a valid u32",
            )
        }),
    }
}

fn opt_bool(params: &Value, key: &str, default: bool) -> Result<bool, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => v
            .as_bool()
            .ok_or_else(|| bad_op(format!("`{key}` must be a boolean"), "pass true or false")),
    }
}

/// `audio.editor_tools`: exercises WSOLA pitch-preserving shuttle, forward/reverse scrub windows,
/// and 32-bit IEEE float WAV headroom round-trips without needing an audio output device.
pub fn editor_tools(_world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let op = params.get("operation").and_then(Value::as_str).ok_or_else(|| {
        bad_op(
            "`operation` is required: shuttle, scrub or float_wav_roundtrip",
            "pass operation: \"shuttle\", \"scrub\" or \"float_wav_roundtrip\"",
        )
    })?;
    match op {
        "shuttle" => run_shuttle(params),
        "scrub" => run_scrub(params),
        "float_wav_roundtrip" => run_float_wav_roundtrip(params),
        other => Err(bad_op(
            format!("unknown operation `{other}`"),
            "operation must be shuttle, scrub or float_wav_roundtrip",
        )),
    }
}

fn run_shuttle(params: &Value) -> Result<Value, RpcError> {
    let speed = opt_f32(params, "speed", 2.0)?;
    let hz = opt_f32(params, "hz", 440.0)?;
    if !(20.0..=8_000.0).contains(&hz) {
        return Err(bad_op(
            "`hz` must be in 20..=8000",
            "pass a finite frequency in Hz",
        ));
    }
    let secs = opt_f32(params, "secs", 1.0)?;
    if !(0.1..=2.0).contains(&secs) {
        return Err(bad_op("`secs` must be in 0.1..=2.0", "pass duration in seconds"));
    }
    let sample_rate = opt_u32(params, "sample_rate", 48_000)?;
    let preserve_pitch = opt_bool(params, "preserve_pitch", true)?;

    // Validate speed and sample rate through regia_audio's own checks.
    regia_audio::check_shuttle_speed(speed).map_err(|e| shuttle_rpc_error(&e))?;
    if sample_rate == 0 || sample_rate > regia_audio::MAX_SOUND_SAMPLE_RATE {
        return Err(shuttle_rpc_error(&ShuttleError::SampleRate(sample_rate)));
    }

    let source_frames =
        ((f64::from(secs) * f64::from(sample_rate)).round() as usize).clamp(256, MAX_TEST_SAMPLES);
    let tone: Vec<f32> = (0..source_frames)
        .map(|i| (std::f32::consts::TAU * hz * i as f32 / sample_rate as f32).sin() * 0.5)
        .collect();
    let start_frame = if speed < 0.0 { source_frames } else { 0 };
    let out_frames =
        ((source_frames as f64 / f64::from(speed.abs())).round() as usize).clamp(1, MAX_TEST_SAMPLES);
    let out = shuttle_render(
        &tone,
        1,
        sample_rate,
        start_frame,
        out_frames,
        speed,
        preserve_pitch,
    )
    .map_err(|e| shuttle_rpc_error(&e))?;
    let measured = measured_hz(&out, sample_rate as f32);

    let mut result = json!({
        "operation": "shuttle",
        "speed": speed,
        "reverse": speed < 0.0,
        "preserve_pitch": preserve_pitch,
        "sample_rate": sample_rate,
        "hz": hz,
        "measured_hz": measured,
        "pitch_error": measured.map(|m| (m / hz - 1.0).abs()),
        "frames": out.len(),
    });

    if let Some(jkl) = params.get("jkl") {
        let keys = jkl.as_array().ok_or_else(|| {
            bad_op(
                "`jkl` must be an array of key strings",
                "e.g. [\"l\", \"l\", \"k\", \"j\"]",
            )
        })?;
        if keys.len() > 64 {
            return Err(bad_op(
                "`jkl` accepts at most 64 steps",
                "shorten the jkl sequence",
            ));
        }
        let mut state = ShuttleState::new();
        let mut trace = Vec::with_capacity(keys.len());
        for entry in keys {
            let key = entry
                .as_str()
                .ok_or_else(|| bad_op("each `jkl` step must be a string", "use j, k, l, kj or kl"))?;
            let next = match key {
                "l" | "L" => state.press_l(),
                "j" | "J" => state.press_j(),
                "k" | "K" => state.press_k(),
                "kl" | "KL" => state.k_plus_l(),
                "kj" | "KJ" => state.k_plus_j(),
                other => {
                    return Err(bad_op(
                        format!("unknown jkl key `{other}`"),
                        "use j, k, l, kj or kl",
                    ));
                }
            };
            trace.push(next);
        }
        result["jkl_speeds"] = json!(trace);
    }

    Ok(result)
}

fn run_scrub(params: &Value) -> Result<Value, RpcError> {
    let sample_rate = opt_u32(params, "sample_rate", 48_000)?;
    let window_secs = opt_f32(params, "window_secs", DEFAULT_SCRUB_WINDOW_SECS)?;
    let fade_secs = opt_f32(params, "fade_secs", DEFAULT_SCRUB_FADE_SECS)?;
    let reverse = opt_bool(params, "reverse", true)?;

    let samples: Vec<f32> = if let Some(raw) = params.get("samples") {
        let arr = raw
            .as_array()
            .ok_or_else(|| bad_op("`samples` must be an array of numbers", "pass finite f32 samples"))?;
        if arr.len() > MAX_TEST_SAMPLES {
            return Err(bad_op(
                format!("`samples` exceeds {MAX_TEST_SAMPLES}"),
                "pass at most 65536 samples",
            ));
        }
        let mut out = Vec::with_capacity(arr.len());
        for v in arr {
            let f = v.as_f64().filter(|x| x.is_finite()).ok_or_else(|| {
                bad_op(
                    "all `samples` must be finite numbers",
                    "remove non-finite entries",
                )
            })?;
            out.push(f as f32);
        }
        out
    } else {
        let len = (sample_rate as usize).clamp(64, MAX_TEST_SAMPLES);
        (0..len).map(|i| i as f32 / len as f32).collect()
    };

    let cursor_frame = if let Some(cf) = params.get("cursor_frame") {
        cf.as_u64().and_then(|n| usize::try_from(n).ok()).ok_or_else(|| {
            bad_op(
                "`cursor_frame` must be a non-negative integer",
                "pass a frame index",
            )
        })?
    } else {
        let cursor_secs = opt_f32(params, "cursor_secs", 0.5)?;
        if cursor_secs < 0.0 {
            return Err(bad_op("`cursor_secs` must be >= 0", "pass a non-negative time"));
        }
        (f64::from(cursor_secs) * f64::from(sample_rate)).round() as usize
    };

    let out = scrub_window(
        &samples,
        1,
        sample_rate,
        cursor_frame,
        window_secs,
        fade_secs,
        reverse,
    )
    .map_err(|e| shuttle_rpc_error(&e))?;
    let peak = out.iter().copied().map(f32::abs).fold(0.0_f32, f32::max);
    let preview: Vec<f32> = out.iter().copied().take(MAX_PREVIEW_SAMPLES).collect();
    Ok(json!({
        "operation": "scrub",
        "reverse": reverse,
        "sample_rate": sample_rate,
        "frames": out.len(),
        "peak": peak,
        "first_sample": out.first().copied(),
        "last_sample": out.last().copied(),
        "preview": preview,
    }))
}

fn run_float_wav_roundtrip(params: &Value) -> Result<Value, RpcError> {
    let sample_rate = opt_u32(params, "sample_rate", 48_000)?;
    let channels_u32 = opt_u32(params, "channels", 1)?;
    let channels =
        u16::try_from(channels_u32).map_err(|_| bad_op("`channels` out of range", "pass 1 or 2"))?;
    if channels == 0 || channels > 2 {
        return Err(bad_op(
            "`channels` must be 1 or 2 for float_wav_roundtrip",
            "pass channels: 1 or 2",
        ));
    }

    let input: Vec<f32> = if let Some(raw) = params.get("samples") {
        let arr = raw
            .as_array()
            .ok_or_else(|| bad_op("`samples` must be an array of numbers", "pass finite f32 samples"))?;
        if arr.len() > MAX_TEST_SAMPLES {
            return Err(bad_op(
                format!("`samples` exceeds {MAX_TEST_SAMPLES}"),
                "pass at most 65536 samples",
            ));
        }
        let mut out = Vec::with_capacity(arr.len());
        for v in arr {
            let f = v.as_f64().filter(|x| x.is_finite()).ok_or_else(|| {
                bad_op(
                    "all `samples` must be finite numbers",
                    "remove non-finite entries",
                )
            })?;
            out.push(f as f32);
        }
        out
    } else {
        let gain_db = opt_f32(params, "gain_db", 6.0)?;
        if !(-60.0..=24.0).contains(&gain_db) {
            return Err(bad_op(
                "`gain_db` must be in -60..=24",
                "pass e.g. 6.0 for +6 dBFS",
            ));
        }
        let frames = opt_u32(params, "frames", 1_024)?.clamp(16, 16_384) as usize;
        let gain = 10.0_f32.powf(gain_db / 20.0);
        let mut buf = Vec::with_capacity(frames * usize::from(channels));
        for i in 0..frames {
            let s = (std::f32::consts::TAU * 440.0 * i as f32 / sample_rate.max(1) as f32).sin() * gain;
            for _ in 0..channels {
                buf.push(s);
            }
        }
        buf
    };

    let mut recorder = FloatTakeRecorder::new(channels, sample_rate)
        .map_err(|e| bad_op(e.to_string(), "check channels and sample_rate"))?;
    recorder
        .push_interleaved(&input)
        .map_err(|e| bad_op(e.to_string(), "samples length must be a multiple of channels"))?;
    let bytes = encode_wav_f32(recorder.samples(), channels, sample_rate)
        .map_err(|e| bad_op(e.to_string(), "check samples, channels and sample_rate"))?;
    let reopened = decode_wav_f32(&bytes, "roundtrip.wav")
        .map_err(|e| RpcError::internal(format!("float WAV decode failed: {e}")))?;
    let asset =
        SoundAsset::from_bytes_static_with_limits(bytes, "roundtrip.wav", &SoundDecodeLimits::default())
            .map_err(|e| RpcError::internal(format!("SoundAsset decode failed: {e}")))?;
    let (asset_frames, _) = asset
        .decoded_stereo_frames()
        .ok_or_else(|| RpcError::internal("SoundAsset produced no static frames"))?;
    let asset_peak = asset_frames
        .iter()
        .flat_map(|&[left, right]| [left.abs(), right.abs()])
        .fold(0.0_f32, f32::max);
    let max_abs_diff = recorder
        .samples()
        .iter()
        .zip(&reopened.samples)
        .map(|(a, b)| (a - b).abs())
        .fold(0.0_f32, f32::max);
    let bit_exact = recorder.samples().len() == reopened.samples.len()
        && recorder
            .samples()
            .iter()
            .zip(&reopened.samples)
            .all(|(a, b)| a.to_bits() == b.to_bits());

    Ok(json!({
        "operation": "float_wav_roundtrip",
        "channels": reopened.channels,
        "sample_rate": reopened.sample_rate,
        "frames": reopened.frames(),
        "format_tag": WAV_FORMAT_IEEE_FLOAT,
        "bits_per_sample": 32,
        "recorded_peak": recorder.peak(),
        "recorded_peak_dbfs": recorder.peak_dbfs(),
        "reopened_peak": reopened.peak(),
        "reopened_peak_dbfs": reopened.peak_dbfs(),
        "sound_asset_peak": asset_peak,
        "max_abs_diff": max_abs_diff,
        "bit_exact": bit_exact,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editor_tools_verifies_shuttle_scrub_and_float_wav_headroom() {
        let mut world = World::new();

        // 2x WSOLA shuttle keeps pitch within 2%.
        let shuttle = editor_tools(
            &mut world,
            &json!({
                "operation": "shuttle",
                "speed": 2.0,
                "hz": 440.0,
                "secs": 1.0,
                "jkl": ["l", "l", "l", "k", "j", "j"]
            }),
        )
        .expect("shuttle");
        let pitch_err = shuttle["pitch_error"].as_f64().expect("pitch error");
        assert!(pitch_err < 0.02, "2x shuttle pitch error too high: {shuttle}");
        assert_eq!(shuttle["jkl_speeds"], json!([1.0, 2.0, 4.0, 0.0, -1.0, -2.0]));

        // Reverse scrub plays the reversed window.
        let scrub = editor_tools(
            &mut world,
            &json!({
                "operation": "scrub",
                "samples": [0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8],
                "sample_rate": 100,
                "cursor_frame": 6,
                "window_secs": 0.04,
                "fade_secs": 0.0,
                "reverse": true
            }),
        )
        .expect("scrub");
        assert_eq!(scrub["frames"], json!(4));
        assert_eq!(scrub["reverse"], json!(true));
        let first = scrub["first_sample"].as_f64().expect("first");
        let last = scrub["last_sample"].as_f64().expect("last");
        assert!((first - 0.6).abs() < 1.0e-5, "first reversed sample: {first}");
        assert!((last - 0.3).abs() < 1.0e-5, "last reversed sample: {last}");

        // +6 dBFS float32 WAV roundtrip preserves headroom bit-exact.
        let wav = editor_tools(
            &mut world,
            &json!({
                "operation": "float_wav_roundtrip",
                "gain_db": 6.0,
                "channels": 1,
                "sample_rate": 48_000,
                "frames": 1_024
            }),
        )
        .expect("float wav");
        assert_eq!(wav["format_tag"], json!(3));
        assert_eq!(wav["bits_per_sample"], json!(32));
        assert_eq!(wav["bit_exact"], json!(true));
        let peak_db = wav["reopened_peak_dbfs"].as_f64().expect("peak db");
        assert!((peak_db - 6.0).abs() < 0.1, "expected ~+6 dBFS, got {peak_db}");
        let asset_peak = wav["sound_asset_peak"].as_f64().expect("asset peak");
        assert!(
            asset_peak > 1.95,
            "SoundAsset must preserve +6 dBFS headroom: {asset_peak}"
        );

        // Bad operation and bad shuttle speed return their stable codes.
        let code = |err: &RpcError| {
            err.data
                .as_ref()
                .and_then(|d| d["code"].as_str())
                .unwrap_or_default()
                .to_string()
        };
        let bad = editor_tools(&mut world, &json!({ "operation": "unknown" })).expect_err("bad op");
        assert_eq!(code(&bad), "audio_editor_bad_op");
        let bad_speed = editor_tools(&mut world, &json!({ "operation": "shuttle", "speed": 9.0 }))
            .expect_err("bad speed");
        assert_eq!(code(&bad_speed), "shuttle_speed");
    }
}
