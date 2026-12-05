// SPDX-License-Identifier: MPL-2.0
//! Spec 50 runtime rules: I/O retries (§ 2.9) and the loop audio rule (§ 2.6: each pass of sound
//! is trimmed or padded to the video's length). Fixed steps and
//! sample counts only, never wall clock.

use std::io::{self, Cursor, Read, Seek, SeekFrom};
use std::sync::{Arc, Mutex, PoisonError};

use regia_media::codec::{PCM_FLOAT, RAW_VIDEO};
use regia_media::container::{Demuxer, MkvDemuxer, TrackKind};
use regia_media::mux::{MuxOptions, MuxPacket, MuxTrack, PatternClip, ToneAudio, pattern_frame, tone_packet};
use regia_media::player::{ClockInput, ClockMode, LoopMode, PlayState, PlayerCore};
use regia_media::session::{AudioSink, Session, SessionOptions};

// ---- § 2.9 I/O errors are retried three times -------------------------------------------------------

/// Bytes in memory whose reads starting at `fail_at` fail `failures` times (after the first
/// visit, which the open's metadata walk makes), then succeed.
struct Flaky {
    data: Vec<u8>,
    pos: u64,
    fail_at: u64,
    visits: u32,
    failures: u32,
}

impl Read for Flaky {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos == self.fail_at {
            self.visits += 1;
            if self.visits > 1 && self.failures > 0 {
                self.failures -= 1;
                return Err(io::Error::other("injected transient read failure"));
            }
        }
        let start = (self.pos as usize).min(self.data.len());
        let n = buf.len().min(self.data.len() - start);
        buf[..n].copy_from_slice(&self.data[start..start + n]);
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for Flaky {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        self.pos = match from {
            SeekFrom::Start(p) => p,
            SeekFrom::End(d) => (self.data.len() as i64 + d).max(0) as u64,
            SeekFrom::Current(d) => (self.pos as i64 + d).max(0) as u64,
        };
        Ok(self.pos)
    }
}

/// The offset of the second cluster of a pattern clip (cues every 5 frames, so frame 5 opens it).
fn second_cluster(bytes: &[u8]) -> u64 {
    // Cluster ID 0x1F43B675; the first is the first match after the header elements.
    let id = [0x1F, 0x43, 0xB6, 0x75];
    let hits: Vec<usize> = bytes
        .windows(4)
        .enumerate()
        .filter(|(_, w)| *w == id)
        .map(|(i, _)| i)
        .collect();
    assert!(hits.len() >= 2, "the fixture has two clusters");
    hits[1] as u64
}

fn read_all(reader: Flaky) -> Result<usize, regia_media::MediaError> {
    let mut demux = MkvDemuxer::open(reader)?;
    let mut n = 0;
    while demux.next_packet()?.is_some() {
        n += 1;
    }
    Ok(n)
}

/// A read that fails three times and then works is not the end of the clip: every packet arrives.
#[test]
fn a_read_error_that_clears_within_three_retries_still_reads_every_packet() {
    let bytes = PatternClip::new(16, 8, 10, 25).to_webm();
    let at = second_cluster(&bytes);
    let flaky = Flaky {
        data: bytes,
        pos: 0,
        fail_at: at,
        visits: 0,
        failures: 3,
    };
    assert_eq!(read_all(flaky).expect("three failed reads are retried"), 10);
}

/// A fourth failure in a row is `io_failed`.
#[test]
fn a_read_error_that_persists_past_three_retries_is_io_failed() {
    let bytes = PatternClip::new(16, 8, 10, 25).to_webm();
    let at = second_cluster(&bytes);
    let flaky = Flaky {
        data: bytes,
        pos: 0,
        fail_at: at,
        visits: 0,
        failures: 4,
    };
    let err = read_all(flaky).expect_err("a fourth failure stands");
    assert_eq!(err.code(), "io_failed", "{err}");
}

// ---- § 2.6 loop audio is trimmed or padded to the video's duration -------------------------------

/// Collects what the session queues for the mixer, and how often it was flushed.
#[derive(Clone, Default)]
struct Shared(Arc<Mutex<(Vec<f32>, u32)>>);

impl Shared {
    fn samples(&self) -> Vec<f32> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).0.clone()
    }
}

impl AudioSink for Shared {
    fn push(&mut self, _pts_ns: i64, samples: &[f32]) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .0
            .extend_from_slice(samples);
    }

    fn flush(&mut self) {
        let mut g = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        g.0.clear();
        g.1 += 1;
    }
}

const FPS: u32 = 25;
const FRAME_NS: u64 = 40_000_000;
const RATE: u32 = 8_000;
const VIDEO_FRAMES: u32 = 10;

/// A 10-frame clip whose mono tone track has `audio_frames` packets of one video frame each.
fn clip_with_audio(audio_frames: u32) -> Vec<u8> {
    let tone = ToneAudio {
        rate: RATE,
        channels: 1,
        freq_hz: 500.0,
        amplitude: 0.5,
    };
    let tracks = vec![
        MuxTrack {
            number: 1,
            kind: TrackKind::Video,
            codec_id: RAW_VIDEO.to_string(),
            default_duration_ns: Some(FRAME_NS),
            language: "und".to_string(),
            default: true,
            video: Some((16, 8, Some("I420".to_string()))),
            audio: None,
        },
        MuxTrack {
            number: 2,
            kind: TrackKind::Audio,
            codec_id: PCM_FLOAT.to_string(),
            default_duration_ns: None,
            language: "eng".to_string(),
            default: true,
            video: None,
            audio: Some((f64::from(RATE), 1)),
        },
    ];
    let mut packets = Vec::new();
    for k in 0..VIDEO_FRAMES.max(audio_frames) {
        let pts = (u64::from(k) * FRAME_NS) as i64;
        if k < VIDEO_FRAMES {
            packets.push(MuxPacket {
                track: 1,
                pts_ns: pts,
                keyframe: k.is_multiple_of(5),
                data: pattern_frame(16, 8, k),
            });
        }
        if k < audio_frames {
            packets.push(MuxPacket {
                track: 2,
                pts_ns: pts,
                keyframe: true,
                data: tone_packet(tone, FRAME_NS, k),
            });
        }
    }
    let opts = MuxOptions {
        cues: true,
        duration_ns: Some(u64::from(VIDEO_FRAMES) * FRAME_NS),
        ..MuxOptions::default()
    };
    regia_media::mux::mux(&opts, &tracks, &packets)
}

/// Plays the clip twice (`Count(2)`) in `Lockstep` to its end and returns what reached the mixer.
fn two_passes(bytes: Vec<u8>) -> Vec<f32> {
    let sink = Shared::default();
    let session = Session::open(
        Cursor::new(bytes),
        &SessionOptions::default(),
        Some(Box::new(sink.clone())),
    )
    .expect("opens");
    let info = session.info().clone();
    let mut core = PlayerCore::new();
    core.open(
        Box::new(session),
        info,
        ClockMode::Lockstep,
        LoopMode::Count(2),
        true,
        0.0,
    );
    for _ in 0..60 {
        core.tick(ClockInput::Step { dt_ns: FRAME_NS });
        if core.state() == PlayState::Ended {
            break;
        }
    }
    assert_eq!(core.state(), PlayState::Ended, "two passes end");
    sink.samples()
}

/// Samples of one 0.4 s pass at 8 kHz mono.
const PASS: usize = (VIDEO_FRAMES as usize) * (RATE as usize) / (FPS as usize);

/// Audio 0.08 s longer than the video: each pass queues exactly the video's 0.4 s, and the second
/// pass's sound starts where the first one's video ended (sample 0 of the tone again).
#[test]
fn a_looping_clip_trims_long_audio_to_the_video_pass() {
    let samples = two_passes(clip_with_audio(VIDEO_FRAMES + 2));
    assert_eq!(samples.len(), 2 * PASS, "two passes of the video's length");
    assert_eq!(
        &samples[PASS..PASS + 64],
        &samples[..64],
        "the second pass starts at the clip's first sample"
    );
}

/// Audio 0.08 s shorter than the video: each pass is padded with silence to the video's 0.4 s.
#[test]
fn a_looping_clip_pads_short_audio_with_silence_to_the_video_pass() {
    let samples = two_passes(clip_with_audio(VIDEO_FRAMES - 2));
    assert_eq!(samples.len(), 2 * PASS, "two passes of the video's length");
    let short = PASS - 2 * (RATE as usize) / (FPS as usize);
    assert!(
        samples[short..PASS].iter().all(|s| *s == 0.0),
        "the gap is silence"
    );
    assert!(samples[..short].iter().any(|s| *s != 0.0), "the tone plays");
    assert_eq!(
        &samples[PASS..PASS + 64],
        &samples[..64],
        "the second pass restarts the tone"
    );
}
