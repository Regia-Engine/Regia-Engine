// SPDX-License-Identifier: MPL-2.0
//! Spec 50 § 2.6 (post-v0.5.0 wave 4, ADR-9460): a looping clip prepares the first pictures of
//! its next pass before the wrap, so the wrap does not wait for a decode. The proof is
//! deterministic and uses only the feed API that existed before: the file "goes away" (every read
//! fails) after the end of the first pass is delivered and before the wrap. A feed that decodes the
//! next pass only after `rewind_loop` fails then; one that prepared those pictures shows them.
//! Fixed inputs only, never wall clock.

use std::io::{self, Cursor, Read, Seek, SeekFrom};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use regia_media::mux::{PatternClip, ToneAudio};
use regia_media::ring::{RingBudget, RingFeed};
use regia_media::session::{AudioSink, FeedPoll, FrameFeed, Session, SessionOptions, WorkerFeed};

/// An in-memory file whose reads all fail once `gone` is set (a removed card, a dropped share).
struct VanishingFile {
    inner: Cursor<Vec<u8>>,
    gone: Arc<AtomicBool>,
}

impl Read for VanishingFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.gone.load(Ordering::Acquire) {
            return Err(io::Error::other("the file went away"));
        }
        self.inner.read(buf)
    }
}

impl Seek for VanishingFile {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        self.inner.seek(from)
    }
}

const FRAMES: u32 = 10;
const FRAME_NS: i64 = 40_000_000;

fn looping_session(gone: &Arc<AtomicBool>, sink: Option<Box<dyn AudioSink>>, audio: bool) -> Session {
    let mut clip = PatternClip::new(16, 8, FRAMES, 25);
    if audio {
        clip.audio = Some(ToneAudio {
            rate: 8_000,
            channels: 1,
            freq_hz: 500.0,
            amplitude: 0.5,
        });
    }
    let file = VanishingFile {
        inner: Cursor::new(clip.to_webm()),
        gone: Arc::clone(gone),
    };
    let mut session = Session::open(file, &SessionOptions::default(), sink).expect("the fixture opens");
    // What the plugin does for a looping player before it hands the session to a feed.
    session.set_loop_audio(true);
    session
}

/// Plays one pass to its end, makes the file vanish, wraps, and returns the next polls.
fn wrap_after_the_file_vanished(feed: &mut dyn FrameFeed, gone: &AtomicBool) -> Vec<FeedPoll> {
    let mut first_pass = Vec::new();
    loop {
        match feed.poll(true) {
            FeedPoll::Frame(p) => first_pass.push(p.pts_ns),
            FeedPoll::End => break,
            FeedPoll::Pending => continue,
            FeedPoll::Failed(e) => panic!("the first pass failed: {e}"),
        }
    }
    let expected: Vec<i64> = (0..i64::from(FRAMES)).map(|k| k * FRAME_NS).collect();
    assert_eq!(first_pass, expected, "the first pass shows every picture");
    gone.store(true, Ordering::Release);
    feed.rewind_loop();
    (0..2).map(|_| feed.poll(true)).collect()
}

fn assert_next_pass_ready(polls: &[FeedPoll], feed: &str) {
    for (k, poll) in polls.iter().enumerate() {
        match poll {
            FeedPoll::Frame(p) => assert_eq!(p.pts_ns, k as i64 * FRAME_NS, "{feed}: picture {k} of pass 2"),
            other => panic!(
                "{feed}: picture {k} of the next pass was not prepared before the wrap (the file was gone \
                 by then): {other:?}"
            ),
        }
    }
}

/// The blocking session (`Lockstep`) prepares the next pass's first pictures at the end of a pass.
#[test]
fn a_looping_session_prepares_the_next_pass_before_the_wrap() {
    let gone = Arc::new(AtomicBool::new(false));
    let mut session = looping_session(&gone, None, false);
    let polls = wrap_after_the_file_vanished(&mut session, &gone);
    assert_next_pass_ready(&polls, "session");
}

/// The worker-thread feed (`Game`/`Audio` clocks without a ring budget) does the same.
#[test]
fn a_looping_worker_feed_prepares_the_next_pass_before_the_wrap() {
    let gone = Arc::new(AtomicBool::new(false));
    let session = looping_session(&gone, None, false);
    let mut feed = WorkerFeed::spawn(session, 4).expect("the worker starts");
    let polls = wrap_after_the_file_vanished(&mut feed, &gone);
    assert_next_pass_ready(&polls, "worker feed");
}

/// The ring feed (a ring budget set) does the same.
#[test]
fn a_looping_ring_feed_prepares_the_next_pass_before_the_wrap() {
    let gone = Arc::new(AtomicBool::new(false));
    let session = looping_session(&gone, None, false);
    let mut feed = RingFeed::spawn(session, RingBudget::default()).expect("the ring starts");
    let polls = wrap_after_the_file_vanished(&mut feed, &gone);
    assert_next_pass_ready(&polls, "ring feed");
}

/// Collects what reaches the mixer.
#[derive(Clone, Default)]
struct Collected(Arc<Mutex<Vec<f32>>>);

impl Collected {
    fn len(&self) -> usize {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).len()
    }
}

impl AudioSink for Collected {
    fn push(&mut self, _pts_ns: i64, samples: &[f32]) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(samples);
    }

    fn flush(&mut self) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).clear();
    }
}

/// The prepared pass's sound waits for the wrap: at the end of a pass the mixer holds exactly one
/// pass, the wrap queues the next pass's sound after it, and a seek instead drops the prepared
/// pass (nothing of it is ever heard).
#[test]
fn the_prepared_pass_sound_is_queued_only_at_the_wrap() {
    let pass = (FRAMES as usize) * 8_000 / 25;
    let gone = Arc::new(AtomicBool::new(false));
    let sink = Collected::default();
    let mut session = looping_session(&gone, Some(Box::new(sink.clone())), true);
    while !matches!(session.poll(true), FeedPoll::End) {}
    assert_eq!(sink.len(), pass, "one pass of sound at the end of the pass");
    session.rewind_loop();
    assert!(matches!(session.poll(true), FeedPoll::Frame(_)), "pass 2 starts");
    assert!(
        sink.len() > pass,
        "the wrap queues the next pass's sound after the first"
    );

    let gone = Arc::new(AtomicBool::new(false));
    let sink = Collected::default();
    let mut session = looping_session(&gone, Some(Box::new(sink.clone())), true);
    while !matches!(session.poll(true), FeedPoll::End) {}
    session.seek(0);
    assert_eq!(sink.len(), 0, "a seek flushes");
    while !matches!(session.poll(true), FeedPoll::End) {}
    assert_eq!(
        sink.len(),
        pass,
        "after the seek exactly one pass of sound: the prepared pass's held sound was dropped"
    );
}
