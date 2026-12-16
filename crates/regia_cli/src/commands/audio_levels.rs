// SPDX-License-Identifier: MPL-2.0
//! `regia audio levels` (ADR-14449): peak, RMS, clipping and edge silence of audio files.
//!
//! Each file is decoded by the runtime decoder ([`regia::audio::SoundAsset::from_file_static`],
//! so WAV, Ogg Vorbis, FLAC and MP3 all work) and measured by
//! [`regia::audio::offline_tools::pcm_levels`] over its stereo playback frames. A mono file is
//! measured as the two identical channels it plays as, so its clipped-sample count is doubled.
//!
//! Exit status: 0 when every file is within the peak limit and unclipped, 1 when any file is over
//! the limit or clips, 2 for a usage error or a file that cannot be decoded.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Args, Subcommand};
use regia::audio::SoundAsset;
use regia::audio::offline_tools::PcmLevels;
use serde_json::{Value, json};

/// `regia audio` subcommands.
#[derive(Debug, Subcommand)]
pub enum AudioCommand {
    /// Report peak and RMS dBFS, clipping and leading/trailing silence of audio files.
    #[command(after_help = "\
Examples:
    regia audio levels assets/audio/sfx/*.wav
    regia audio levels music.ogg --peak-limit -1 --silence-db -50 --json

Exit codes:
    0  every file is at or under the peak limit and has no clipped samples
    1  a file is over the peak limit or has clipped samples
    2  usage error or a file that cannot be decoded (audio_levels_usage, audio_levels_read)
")]
    Levels(LevelsArgs),
}

/// `regia audio levels`.
#[derive(Debug, Args)]
pub struct LevelsArgs {
    /// Audio files (WAV, Ogg Vorbis, FLAC, MP3).
    #[arg(required = true)]
    pub files: Vec<PathBuf>,
    /// Highest permitted sample peak, in dBFS.
    #[arg(long = "peak-limit", value_name = "DB", default_value_t = -3.0, allow_negative_numbers = true)]
    pub peak_limit: f64,
    /// Level at or below which a frame counts as silent, in dBFS (negative).
    #[arg(long = "silence-db", value_name = "DB", default_value_t = -60.0, allow_negative_numbers = true)]
    pub silence_db: f64,
    /// Print one JSON object on stdout.
    #[arg(long, default_value_t = false)]
    pub json: bool,
}

/// Runs a `regia audio` subcommand and returns its exit status.
pub fn run(command: &AudioCommand) -> ExitCode {
    let AudioCommand::Levels(args) = command;
    let (status, text, doc) = levels_status(args);
    if args.json {
        println!("{doc}");
    } else if status == 2 && doc["files"].as_array().is_none_or(Vec::is_empty) {
        eprint!("{text}");
    } else {
        print!("{text}");
    }
    ExitCode::from(status)
}

/// A level in dBFS: `20·log10(amplitude)`, `None` for digital silence.
fn dbfs(amplitude: f64) -> Option<f64> {
    (amplitude > 0.0).then(|| 20.0 * amplitude.log10())
}

/// The JSON number of a dBFS value rounded to 0.01 dB, or `null` for silence.
fn db_value(db: Option<f64>) -> Value {
    db.map_or(Value::Null, |db| json!((db * 100.0).round() / 100.0))
}

fn db_text(db: Option<f64>) -> String {
    db.map_or_else(|| "-inf".to_string(), |db| format!("{db:.2}"))
}

/// One measured file as JSON, and whether it is flagged.
fn file_report(path: &str, levels: &PcmLevels, peak_limit: f64) -> (Value, bool) {
    let peak_db = dbfs(f64::from(levels.peak));
    let rms_db = dbfs(levels.rms);
    let over_limit = peak_db.is_some_and(|db| db > peak_limit);
    let flagged = over_limit || levels.clipped_samples > 0;
    let rate = f64::from(levels.sample_rate);
    let seconds = |frames: usize| frames as f64 / rate;
    let doc = json!({
        "path": path,
        "ok": true,
        "frames": levels.frames,
        "sample_rate": levels.sample_rate,
        "duration_seconds": seconds(levels.frames),
        "peak": levels.peak,
        "peak_dbfs": db_value(peak_db),
        "rms": levels.rms,
        "rms_dbfs": db_value(rms_db),
        "clipped_samples": levels.clipped_samples,
        "leading_silent_frames": levels.leading_silent_frames,
        "leading_silence_seconds": seconds(levels.leading_silent_frames),
        "trailing_silent_frames": levels.trailing_silent_frames,
        "trailing_silence_seconds": seconds(levels.trailing_silent_frames),
        "over_limit": over_limit,
        "flagged": flagged,
    });
    (doc, flagged)
}

/// `regia audio levels` as `(exit status, text, JSON document)`.
fn levels_status(args: &LevelsArgs) -> (u8, String, Value) {
    const COMMAND: &str = "audio levels";
    let usage = |message: String| {
        let doc = json!({
            "command": COMMAND,
            "ok": false,
            "error": {"code": "audio_levels_usage", "message": message},
            "files": [],
        });
        (2, format!("error: audio_levels_usage: {message}\n"), doc)
    };
    if !args.peak_limit.is_finite() {
        return usage(format!(
            "--peak-limit {} is not a finite dB value",
            args.peak_limit
        ));
    }
    if !args.silence_db.is_finite() || args.silence_db >= 0.0 {
        return usage(format!(
            "--silence-db {} must be a finite negative dB value",
            args.silence_db
        ));
    }
    let threshold = 10f64.powf(args.silence_db / 20.0) as f32;
    let mut files = Vec::new();
    let mut text = String::new();
    let mut unreadable = false;
    let mut flagged_any = false;
    for path in &args.files {
        let shown = path.display().to_string();
        let measured = SoundAsset::from_file_static(path)
            .map_err(|e| e.to_string())
            .and_then(|sound| sound.offline_levels(threshold).map_err(|e| e.to_string()));
        match measured {
            Ok(levels) => {
                let (doc, flagged) = file_report(&shown, &levels, args.peak_limit);
                flagged_any |= flagged;
                let mut notes = Vec::new();
                if doc["over_limit"] == true {
                    notes.push(format!("over the {:.2} dBFS peak limit", args.peak_limit));
                }
                if levels.clipped_samples > 0 {
                    notes.push(format!("{} clipped samples", levels.clipped_samples));
                }
                text.push_str(&format!(
                    "{shown}: peak {} dBFS, RMS {} dBFS, silence {:.3} s lead / {:.3} s tail{}\n",
                    db_text(dbfs(f64::from(levels.peak))),
                    db_text(dbfs(levels.rms)),
                    doc["leading_silence_seconds"].as_f64().unwrap_or_default(),
                    doc["trailing_silence_seconds"].as_f64().unwrap_or_default(),
                    if notes.is_empty() {
                        String::new()
                    } else {
                        format!(" — {}", notes.join(", "))
                    }
                ));
                files.push(doc);
            }
            Err(message) => {
                unreadable = true;
                text.push_str(&format!("{shown}: error: audio_levels_read: {message}\n"));
                files.push(json!({
                    "path": shown,
                    "ok": false,
                    "error": {"code": "audio_levels_read", "message": message},
                }));
            }
        }
    }
    let status = if unreadable { 2 } else { u8::from(flagged_any) };
    let doc = json!({
        "command": COMMAND,
        "ok": status == 0,
        "peak_limit_dbfs": args.peak_limit,
        "silence_dbfs": args.silence_db,
        "files": files,
    });
    (status, text, doc)
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia::audio::offline_tools::pcm_levels;
    use std::path::Path;

    /// A little-endian PCM WAV of interleaved integer samples at `bits` (16 or 24) per sample.
    fn wav(samples: &[i32], channels: u16, rate: u32, bits: u16) -> Vec<u8> {
        let bytes_per = usize::from(bits / 8);
        let data_len = (samples.len() * bytes_per) as u32;
        let block = channels * (bits / 8);
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + data_len).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&rate.to_le_bytes());
        out.extend_from_slice(&(rate * u32::from(block)).to_le_bytes());
        out.extend_from_slice(&block.to_le_bytes());
        out.extend_from_slice(&bits.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_len.to_le_bytes());
        for sample in samples {
            out.extend_from_slice(&sample.to_le_bytes()[..bytes_per]);
        }
        out
    }

    /// Stereo integer frames: `lead` silent frames, a ramp-shaped tone peaking at `peak`, then
    /// `tail` silent frames; the right channel is the left at half level.
    fn tone(lead: usize, body: usize, tail: usize, peak: i32) -> Vec<i32> {
        let mut out = vec![0; lead * 2];
        for i in 0..body {
            // A triangle wave: exact integer values, no float rounding in the fixture.
            let phase = (i % 40) as i32;
            let tri = if phase < 20 { phase - 10 } else { 30 - phase };
            let left = tri * peak / 10;
            out.extend([left, left / 2]);
        }
        out.extend(vec![0; tail * 2]);
        out
    }

    fn levels(files: &[&Path], peak_limit: f64) -> (u8, Value) {
        let (status, _, doc) = levels_status(&LevelsArgs {
            files: files.iter().map(|p| p.to_path_buf()).collect(),
            peak_limit,
            silence_db: -60.0,
            json: true,
        });
        (status, doc)
    }

    #[test]
    fn audio_levels_cli_matches_pcm_levels() {
        let dir = regia_test_utils::unique_temp_dir("audio-levels-match");
        for (bits, scale, peak) in [(16u16, 32768.0f32, 16_384i32), (24, 8_388_608.0, 4_194_304)] {
            let ints = tone(480, 4_800, 960, peak);
            let path = dir.join(format!("tone_{bits}.wav"));
            std::fs::write(&path, wav(&ints, 2, 48_000, bits)).expect("write wav");
            // The decoder's integer scaling, then the same analysis the command runs.
            let floats: Vec<f32> = ints.iter().map(|&s| s as f32 / scale).collect();
            let expected = pcm_levels(&floats, 2, 48_000, 10f64.powf(-60.0 / 20.0) as f32).expect("levels");
            let (status, doc) = levels(&[&path], -3.0);
            assert_eq!(status, 0, "{bits}-bit tone peaks at -6 dBFS: {doc}");
            let file = &doc["files"][0];
            assert_eq!(file["frames"], expected.frames);
            assert_eq!(file["sample_rate"], 48_000);
            assert_eq!(
                file["peak"].as_f64(),
                Some(f64::from(expected.peak)),
                "{bits}-bit peak"
            );
            assert_eq!(file["rms"].as_f64(), Some(expected.rms), "{bits}-bit rms");
            assert_eq!(file["clipped_samples"], expected.clipped_samples);
            assert_eq!(file["leading_silent_frames"], expected.leading_silent_frames);
            assert_eq!(file["trailing_silent_frames"], expected.trailing_silent_frames);
            assert!(expected.leading_silent_frames >= 480 && expected.trailing_silent_frames >= 960);
            assert_eq!(file["peak_dbfs"], json!(-6.02), "{bits}-bit");
            assert_eq!(
                file["leading_silence_seconds"].as_f64(),
                Some(expected.leading_silent_frames as f64 / 48_000.0)
            );
            assert_eq!(file["flagged"], false);
        }
        let silent = dir.join("silent.wav");
        std::fs::write(&silent, wav(&[0; 200], 2, 48_000, 16)).expect("write wav");
        let (status, doc) = levels(&[&silent], -3.0);
        assert_eq!(status, 0);
        assert_eq!(doc["files"][0]["peak_dbfs"], Value::Null);
        assert_eq!(doc["files"][0]["rms_dbfs"], Value::Null);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn audio_levels_peak_limit_exit_code() {
        let dir = regia_test_utils::unique_temp_dir("audio-levels-limit");
        // About -1 dBFS (29205 / 32768).
        let loud = dir.join("loud.wav");
        std::fs::write(&loud, wav(&tone(0, 800, 0, 29_205), 2, 44_100, 16)).expect("write wav");
        let quiet = dir.join("quiet.wav");
        std::fs::write(&quiet, wav(&tone(0, 800, 0, 4_194_304), 2, 44_100, 24)).expect("write wav");
        let (status, doc) = levels(&[&quiet, &loud], -3.0);
        assert_eq!(status, 1, "{doc}");
        assert_eq!(doc["files"][0]["over_limit"], false);
        assert_eq!(doc["files"][1]["over_limit"], true);
        assert_eq!(doc["files"][1]["clipped_samples"], 0);
        let (status, doc) = levels(&[&quiet, &loud], -0.5);
        assert_eq!(status, 0, "-1 dBFS is under a -0.5 limit: {doc}");

        // A full-scale negative sample is a clipped sample whatever the limit.
        let clipped = dir.join("clipped.wav");
        std::fs::write(&clipped, wav(&[0, 0, -32_768, 0, 0, 0], 2, 44_100, 16)).expect("write wav");
        let (status, doc) = levels(&[&clipped], 6.0);
        assert_eq!(status, 1, "{doc}");
        assert_eq!(doc["files"][0]["clipped_samples"], 1);

        // An unreadable file wins over a flagged one; bad thresholds are usage errors.
        let (status, doc) = levels(&[&loud, &dir.join("absent.wav")], -3.0);
        assert_eq!(status, 2);
        assert_eq!(doc["files"][1]["error"]["code"], "audio_levels_read");
        // Bytes no decoder accepts, and a WAV cut off inside its header, are read errors too.
        let garbage = dir.join("garbage.wav");
        std::fs::write(&garbage, b"RIFF\x04\0\0\0not audio at all").expect("write garbage");
        let truncated = dir.join("truncated.wav");
        let full = wav(&tone(0, 800, 0, 29_205), 2, 44_100, 16);
        std::fs::write(&truncated, &full[..20]).expect("write truncated");
        let (status, doc) = levels(&[&garbage, &truncated], -3.0);
        assert_eq!(status, 2, "{doc}");
        assert_eq!(doc["files"][0]["error"]["code"], "audio_levels_read");
        assert_eq!(doc["files"][1]["error"]["code"], "audio_levels_read");
        let (status, _, doc) = levels_status(&LevelsArgs {
            files: vec![loud.clone()],
            peak_limit: -3.0,
            silence_db: 0.0,
            json: true,
        });
        assert_eq!(
            (status, doc["error"]["code"].as_str()),
            (2, Some("audio_levels_usage"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
