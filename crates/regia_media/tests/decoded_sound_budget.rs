// SPDX-License-Identifier: MPL-2.0
//! Decoded sound has a byte budget, whatever rate, channel count and packet length the file declares: silence is
//! given to the sink in small pieces and a prepared loop pass holds a bounded amount of sound. Neither changes how
//! many samples a pass gives, so the sound stays with the picture. Bytes and counts, not clocks.

use std::io::Cursor;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use regia_media::codec::{PCM_FLOAT, RAW_VIDEO};
use regia_media::container::TrackKind;
use regia_media::mux::{MuxOptions, MuxPacket, MuxTrack, mux, pattern_frame};
use regia_media::session::{AudioSink, FeedPoll, FrameFeed, Session, SessionOptions};
use regia_test_utils::alloc_counter::{self, CountingAlloc};

#[global_allocator]
static ALLOCATOR: CountingAlloc = CountingAlloc::new();

/// One measurement at a time: the counter is global to the process.
static MEASURING: Mutex<()> = Mutex::new(());

fn measuring() -> MutexGuard<'static, ()> {
    MEASURING.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The budget of one player's decoded sound: the size its PCM ring is capped at.
const BUDGET_BYTES: usize = 8 * 1024 * 1024;

/// What reached the sink, without keeping it.
#[derive(Default)]
struct Heard {
    samples: u64,
    /// Samples that are not silence.
    sound: u64,
    largest_push: usize,
    /// Samples since the start of the pass, checked against `expect` where they are not silent.
    in_pass: u64,
    expect: Option<fn(u64) -> f32>,
    misplaced: u64,
    first: Vec<f32>,
}

#[derive(Clone, Default)]
struct Meter(Arc<Mutex<Heard>>);

impl Meter {
    fn get(&self) -> MutexGuard<'_, Heard> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Samples, samples that are not silence, and samples out of place.
    fn totals(&self) -> (u64, u64, u64) {
        let heard = self.get();
        (heard.samples, heard.sound, heard.misplaced)
    }
}

impl AudioSink for Meter {
    fn push(&mut self, _pts_ns: i64, samples: &[f32]) {
        let mut heard = self.get();
        heard.largest_push = heard.largest_push.max(samples.len());
        heard.samples += samples.len() as u64;
        for &s in samples {
            if s != 0.0 {
                heard.sound += 1;
                if heard.expect.is_some_and(|at| at(heard.in_pass) != s) {
                    heard.misplaced += 1;
                }
            }
            heard.in_pass += 1;
            if heard.first.len() < 16 {
                heard.first.push(s);
            }
        }
    }

    fn flush(&mut self) {}
}

fn video_packet(pts_ns: i64) -> MuxPacket {
    MuxPacket {
        track: 1,
        pts_ns,
        keyframe: true,
        data: pattern_frame(16, 8, 0),
    }
}

fn sound_packet(pts_ns: i64, samples: &[f32]) -> MuxPacket {
    MuxPacket {
        track: 2,
        pts_ns,
        keyframe: true,
        data: samples.iter().flat_map(|s| s.to_le_bytes()).collect(),
    }
}

/// A raw clip with a float PCM track.
fn clip(audio: (f64, u8), packet_ns: Option<u64>, duration_ns: u64, packets: &[MuxPacket]) -> Vec<u8> {
    let track = |number, kind, codec: &str, default_duration_ns| MuxTrack {
        number,
        kind,
        codec_id: codec.to_string(),
        default_duration_ns,
        language: "und".to_string(),
        default: true,
        video: None,
        audio: None,
    };
    let tracks = [
        MuxTrack {
            video: Some((16, 8, Some("I420".to_string()))),
            ..track(1, TrackKind::Video, RAW_VIDEO, Some(40_000_000))
        },
        MuxTrack {
            audio: Some(audio),
            ..track(2, TrackKind::Audio, PCM_FLOAT, packet_ns)
        },
    ];
    let opts = MuxOptions {
        duration_ns: Some(duration_ns),
        ..MuxOptions::default()
    };
    mux(&opts, &tracks, packets)
}

fn open(bytes: Vec<u8>, meter: &Meter) -> Session {
    Session::open(
        Cursor::new(bytes),
        &SessionOptions::default(),
        Some(Box::new(meter.clone())),
    )
    .expect("the clip opens")
}

fn play_pass(session: &mut Session) {
    loop {
        match session.poll(true) {
            FeedPoll::Frame(_) => {}
            FeedPoll::End => return,
            other => panic!("the pass failed: {other:?}"),
        }
    }
}

const TEN_SECONDS: u64 = 10_000_000_000;
/// Ten seconds at the highest rate and channel count a track may declare.
const TEN_SECONDS_SAMPLES: u64 = 768_000 * 10 * 8;

/// A packet the decoder refuses becomes silence of its length, without a buffer of that length.
#[test]
fn a_rejected_packet_of_ten_seconds_costs_no_ten_second_buffer() {
    let _guard = measuring();
    let broken = MuxPacket {
        data: vec![1, 2, 3],
        ..sound_packet(0, &[])
    };
    let bytes = clip(
        (768_000.0, 8),
        Some(TEN_SECONDS),
        TEN_SECONDS,
        &[video_packet(0), broken],
    );
    let meter = Meter::default();
    let mut session = open(bytes, &meter);
    let ((), largest) = alloc_counter::largest_request_in(|| play_pass(&mut session));
    assert_eq!(FrameFeed::stats(&session).audio.corrupt, 1);
    assert_eq!(
        meter.get().samples,
        TEN_SECONDS_SAMPLES,
        "the silence keeps its length"
    );
    assert!(largest <= BUDGET_BYTES, "asked for {largest} bytes at once");
    assert!(meter.get().largest_push * 4 <= BUDGET_BYTES);
}

/// The silence that pads a loop pass is as long as before, and no buffer of that length exists, in the pass that
/// plays or in the one prepared ahead.
#[test]
fn a_long_loop_pad_is_given_in_pieces() {
    let _guard = measuring();
    let bytes = clip(
        (768_000.0, 8),
        None,
        TEN_SECONDS,
        &[video_packet(0), sound_packet(0, &[0.5; 64])],
    );
    let meter = Meter::default();
    let mut session = open(bytes, &meter);
    session.set_loop_audio(true);
    let ((), largest) = alloc_counter::largest_request_in(|| {
        for _ in 0..2 {
            play_pass(&mut session);
            session.rewind_loop();
        }
    });
    // Two passes, and the third's prepared sound, which the second wrap gave.
    assert_eq!(meter.get().samples, 3 * TEN_SECONDS_SAMPLES);
    assert_eq!(meter.get().sound, 3 * 64);
    assert!(largest <= BUDGET_BYTES, "asked for {largest} bytes at once");
    assert!(meter.get().largest_push * 4 <= BUDGET_BYTES);
}

const LONG_RATE: u64 = 48_000;
const LONG_CHANNELS: u64 = 8;

/// The sound of the long clip at a sample index of its pass: never silent, and different in neighbouring frames.
fn long_level(index: u64) -> f32 {
    ((index / LONG_CHANNELS) % 1000 + 1) as f32 / 1024.0
}

/// A clip with one picture never has two pictures to prepare, so the preparation reads its whole sound. It keeps
/// the budget's worth and stands silence in for the rest, so what follows stays in place.
#[test]
fn a_prepared_pass_holds_a_bounded_amount_of_sound_in_place() {
    let _guard = measuring();
    let quarter = LONG_RATE * LONG_CHANNELS / 4;
    let mut packets = vec![video_packet(0)];
    for k in 0..40u64 {
        let samples: Vec<f32> = (k * quarter..(k + 1) * quarter).map(long_level).collect();
        packets.push(sound_packet(k as i64 * 250_000_000, &samples));
    }
    let meter = Meter::default();
    let mut session = open(
        clip(
            (LONG_RATE as f64, LONG_CHANNELS as u8),
            None,
            TEN_SECONDS,
            &packets,
        ),
        &meter,
    );
    drop(packets);
    session.set_loop_audio(true);
    meter.get().expect = Some(long_level);
    let pass = 40 * quarter;
    play_pass(&mut session);
    assert_eq!(
        meter.totals(),
        (pass, pass, 0),
        "a pass that plays is given whole"
    );
    {
        let mut heard = meter.get();
        (heard.samples, heard.sound, heard.in_pass) = (0, 0, 0);
    }
    session.rewind_loop();
    let heard = meter.get();
    assert!(
        heard.sound * 4 <= BUDGET_BYTES as u64,
        "the prepared pass held {} bytes of sound",
        heard.sound * 4
    );
    assert!(
        heard.sound * 4 > BUDGET_BYTES as u64 / 2,
        "it holds what the budget allows"
    );
    assert_eq!(heard.samples, pass, "the pass keeps its length");
    assert_eq!(heard.misplaced, 0, "every held sample is at its place");
}

/// Packets of one sample each.
const TINY: u64 = 1_500_000;

/// Many tiny packets hold no more than the budget either: what is kept for each packet counts too.
#[test]
fn a_prepared_pass_of_tiny_packets_stays_in_the_budget() {
    let _guard = measuring();
    let mut packets = vec![video_packet(0)];
    packets.extend((0..TINY as i64).map(|k| sound_packet(k / 500 * 1_000_000, &[0.5])));
    let meter = Meter::default();
    let mut session = open(
        clip((500_000.0, 1), None, TINY / 500 * 1_000_000, &packets),
        &meter,
    );
    drop(packets);
    session.set_loop_audio(true);
    let ((), peak) = alloc_counter::process_peak_bytes(|| play_pass(&mut session));
    // The held bytes, a doubling of their buffer, and the demuxer's current cluster.
    assert!(
        peak <= 3 * BUDGET_BYTES as u64,
        "the prepared pass took {peak} bytes"
    );
    session.rewind_loop();
    assert_eq!(meter.get().samples, 2 * TINY);
}

/// A PCM packet that ends inside a frame loses that frame: the next packet's channels stay in their places.
#[test]
fn a_packet_that_ends_inside_a_frame_does_not_swap_the_channels() {
    let _guard = measuring();
    let bytes = clip(
        (48_000.0, 2),
        None,
        40_000_000,
        &[
            video_packet(0),
            sound_packet(0, &[0.25, -0.25, 0.25]),
            sound_packet(1_000_000, &[0.25, -0.25, 0.25, -0.25]),
        ],
    );
    let meter = Meter::default();
    play_pass(&mut open(bytes, &meter));
    assert_eq!(meter.get().first, vec![0.25, -0.25, 0.25, -0.25, 0.25, -0.25]);
}
