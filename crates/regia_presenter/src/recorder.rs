// SPDX-License-Identifier: MPL-2.0
//! One recording (ADR-16768): claims the frames of a constant rate, queues their pictures
//! without waiting, and encodes them on a thread of its own.
//!
//! The video's length is the number of claimed frames, not the number of pictures. The encoder
//! thread fills a frame whose picture never came by repeating the one before it, so a busy
//! encoder costs smoothness and never timing, and the app never waits for it.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::JoinHandle;

use crossbeam_channel::{Receiver, Sender, TrySendError, bounded};
use regia_media::encode::webm::WebmEncoder;
use regia_media::encode::{EncodeError, EncodeSettings, check_picture};

use crate::record::{FrameSlot, Picture, RecordError, RecordRequest, RecordState, RecordStatus};
use crate::scrub::Scrubber;

/// Bytes of waiting pictures the queue may hold (a 3840x2160 picture is 33 MB).
const QUEUE_BYTES: usize = 256 << 20;
/// The fewest pictures the queue holds: one being taken while one waits.
const QUEUE_MIN: usize = 2;
/// The most pictures the queue holds.
const QUEUE_MAX: usize = 16;
/// Bytes of one RGBA pixel.
const RGBA: usize = 4;
/// The encoder's fastest speed setting: a live recording must keep up, and interface pictures
/// change little from frame to frame.
const ENCODER_SPEED: u8 = 10;
/// Added to `seconds * fps` so a frame time that is a rounding error early still counts.
const SLOT_EPSILON: f64 = 1e-6;

/// Where encoded pictures go. The encoder in an app; the tests put a slow or failing one here.
pub(crate) trait Sink: Send {
    /// Appends one RGBA picture.
    fn push(&mut self, rgba: &[u8]) -> Result<(), EncodeError>;
    /// Completes the file; answers its size in bytes.
    fn finish(self: Box<Self>) -> Result<u64, EncodeError>;
}

/// Opens the sink once the picture size (even sides) is known.
pub(crate) type OpenSink = Box<dyn FnOnce(u32, u32) -> Result<Box<dyn Sink>, EncodeError> + Send>;

impl Sink for WebmEncoder {
    fn push(&mut self, rgba: &[u8]) -> Result<(), EncodeError> {
        self.push_rgba(rgba)
    }

    fn finish(self: Box<Self>) -> Result<u64, EncodeError> {
        WebmEncoder::finish(*self, None).map(|report| report.bytes)
    }
}

/// Counters both threads write.
#[derive(Default)]
struct Counters {
    /// Frames claimed: the video's length.
    slots: AtomicU64,
    late: AtomicU64,
    repeated: AtomicU64,
}

struct Queued {
    index: u64,
    picture: Picture,
}

/// Why the encoder thread ended.
type Outcome = Result<u64, ThreadError>;

enum ThreadError {
    NoFrames,
    Encode(EncodeError),
}

impl From<EncodeError> for ThreadError {
    fn from(error: EncodeError) -> Self {
        Self::Encode(error)
    }
}

/// A running, finishing or finished recording.
pub(crate) struct Recorder {
    id: u64,
    request: RecordRequest,
    /// The size every picture must have; the first picture's when there is no preset.
    size: Option<(u32, u32)>,
    started_s: Option<f64>,
    /// A frame has begun since the start, and one has been drawn to its end.
    frame_began: bool,
    frame_drawn: bool,
    queue: Option<Sender<Queued>>,
    /// Sized for the first picture: the queue opens with it.
    queue_len: Option<usize>,
    open: Option<OpenSink>,
    worker: Option<JoinHandle<Outcome>>,
    counters: Arc<Counters>,
    captured: u64,
    dropped: u64,
    wrong_size: u64,
    bytes: u64,
    state: RecordState,
    error: Option<RecordError>,
    scrubber: Arc<Scrubber>,
    /// A private text was drawn: the file goes, whatever the encoder makes of it.
    private_seen: bool,
}

/// Pictures of `width` x `height` the queue holds.
fn queue_len(width: u32, height: u32) -> usize {
    let bytes = (width as usize * height as usize * RGBA).max(1);
    (QUEUE_BYTES / bytes).clamp(QUEUE_MIN, QUEUE_MAX)
}

/// `size` with odd sides cut by one pixel: 4:2:0 video needs even ones.
const fn even((width, height): (u32, u32)) -> (u32, u32) {
    (width & !1, height & !1)
}

impl Recorder {
    /// Claims the file and gets ready; the encoder starts with the first picture.
    pub(crate) fn start(
        id: u64,
        request: RecordRequest,
        size: Option<(u32, u32)>,
    ) -> Result<Self, RecordError> {
        let scrubber = Arc::new(Scrubber::for_project(&request.project).refusing(&request.private));
        claim(&request.file).map_err(|error| match error.kind() {
            std::io::ErrorKind::AlreadyExists => RecordError::FileExists,
            _ => failed(&EncodeError::io(&request.file, &error), &scrubber),
        })?;
        let (path, fps) = (request.file.clone(), request.fps);
        let open: OpenSink = Box::new(move |width, height| {
            let settings = EncodeSettings {
                speed: ENCODER_SPEED,
                ..EncodeSettings::default()
            };
            let encoder = WebmEncoder::create(&path, width, height, fps, 1, &settings)?;
            Ok(Box::new(encoder))
        });
        Ok(Self::with_sink(id, request, size, None, open, scrubber))
    }

    fn with_sink(
        id: u64,
        request: RecordRequest,
        size: Option<(u32, u32)>,
        queue_len: Option<usize>,
        open: OpenSink,
        scrubber: Arc<Scrubber>,
    ) -> Self {
        Self {
            id,
            request,
            size,
            started_s: None,
            frame_began: false,
            frame_drawn: false,
            queue: None,
            queue_len,
            open: Some(open),
            worker: None,
            counters: Arc::default(),
            captured: 0,
            dropped: 0,
            wrong_size: 0,
            bytes: 0,
            state: RecordState::Recording,
            error: None,
            scrubber,
            private_seen: false,
        }
    }

    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    /// Whether pictures are being taken.
    pub(crate) fn is_recording(&self) -> bool {
        self.state == RecordState::Recording
    }

    /// Whether another recording must wait for this one.
    pub(crate) fn is_busy(&self) -> bool {
        match self.state {
            RecordState::Recording => true,
            RecordState::Finishing => self.worker.as_ref().is_some_and(|worker| !worker.is_finished()),
            RecordState::Idle | RecordState::Saved | RecordState::Failed => false,
        }
    }

    /// The redaction of this recording.
    pub(crate) fn scrubber(&self) -> Arc<Scrubber> {
        Arc::clone(&self.scrubber)
    }

    /// The app begins drawing a frame.
    pub(crate) fn begin_frame(&mut self) {
        self.frame_began = true;
    }

    /// The app has drawn a frame. Only one that began after the start is clean throughout.
    pub(crate) fn end_frame(&mut self) {
        self.frame_drawn |= self.frame_began;
    }

    /// The number of the frame shown at `now` seconds in a video that began at `started`.
    fn index_at(&self, started: f64, now: f64) -> u64 {
        ((now - started) * f64::from(self.request.fps) + SLOT_EPSILON)
            .floor()
            .max(0.0) as u64
    }

    /// The video's length in frames at `now` seconds, the frame being drawn included. That frame
    /// is claimed only when it has been drawn, after the calls of its update were answered.
    pub(crate) fn frames_at(&self, now: f64) -> u64 {
        let claimed = self.counters.slots.load(Ordering::Acquire);
        match self.started_s {
            Some(started) if self.is_recording() => claimed.max(self.index_at(started, now) + 1),
            _ => claimed,
        }
    }

    /// Claims the frame due at `now` seconds, once.
    pub(crate) fn frame_due(&mut self, now: f64) -> Option<FrameSlot> {
        self.poll();
        if self.state != RecordState::Recording || !self.frame_drawn {
            return None;
        }
        let started = *self.started_s.get_or_insert(now);
        let index = self.index_at(started, now);
        if index < self.counters.slots.load(Ordering::Relaxed) {
            return None;
        }
        self.counters.slots.store(index + 1, Ordering::Release);
        Some(FrameSlot {
            recording: self.id,
            index,
        })
    }

    /// Queues the picture for `slot`, or counts why not. Never waits.
    pub(crate) fn offer(&mut self, slot: FrameSlot, picture: Picture) {
        if slot.recording != self.id || self.state != RecordState::Recording {
            return;
        }
        let size = *self.size.get_or_insert(picture.size());
        let full = match &picture {
            Picture::Rgba {
                width,
                height,
                pixels,
            } => pixels.len() == *width as usize * *height as usize * RGBA,
            Picture::Egui(_) => true,
        };
        if picture.size() != size || !full {
            self.wrong_size += 1;
            return;
        }
        self.captured += 1;
        let queued = Queued {
            index: slot.index,
            picture,
        };
        match self.queue(size).map(|queue| queue.try_send(queued)) {
            Some(Ok(())) => {}
            Some(Err(TrySendError::Full(_) | TrySendError::Disconnected(_))) | None => self.dropped += 1,
        }
    }

    /// The queue; opened, with the encoder thread behind it, on first use.
    fn queue(&mut self, size: (u32, u32)) -> Option<&Sender<Queued>> {
        if let Some(open) = self.open.take() {
            let (send, receive) = bounded(self.queue_len.unwrap_or_else(|| queue_len(size.0, size.1)));
            let counters = Arc::clone(&self.counters);
            let fps = self.request.fps;
            let worker = std::thread::Builder::new()
                .name("regia_presenter record".into())
                .spawn(move || encode(&receive, size, fps, open, &counters));
            match worker {
                Ok(worker) => {
                    self.worker = Some(worker);
                    self.queue = Some(send);
                }
                Err(error) => self.fail(ThreadError::Encode(EncodeError::new(
                    "encode_failed",
                    format!("the encoder thread did not start: {error}"),
                ))),
            }
        }
        self.queue.as_ref()
    }

    /// Ends the recording: closes the queue, which tells the encoder thread to write what is
    /// left. Does not wait for it.
    pub(crate) fn stop(&mut self) {
        if self.state == RecordState::Recording {
            self.state = RecordState::Finishing;
            self.queue = None;
            self.open = None;
        }
        self.poll();
    }

    /// Ends the recording because a private text was drawn. The picture with it is not taken.
    pub(crate) fn refuse_private(&mut self) {
        if self.state == RecordState::Recording {
            self.private_seen = true;
            self.stop();
        }
    }

    /// Whether the queue has room for another picture.
    pub(crate) fn has_room(&self) -> bool {
        self.queue.as_ref().is_none_or(|queue| !queue.is_full())
    }

    /// Takes the encoder thread's outcome when it has ended.
    fn poll(&mut self) {
        match self.state {
            RecordState::Recording if self.worker.as_ref().is_some_and(JoinHandle::is_finished) => {}
            RecordState::Finishing if self.worker.as_ref().is_none_or(JoinHandle::is_finished) => {}
            _ => return,
        }
        self.queue = None;
        let outcome = match self.worker.take().map(JoinHandle::join) {
            Some(Ok(outcome)) => outcome,
            Some(Err(_)) => Err(ThreadError::Encode(EncodeError::new(
                "encode_failed",
                "the encoder thread panicked",
            ))),
            None => Err(ThreadError::NoFrames),
        };
        match outcome {
            Ok(_) if self.private_seen => self.fail(ThreadError::NoFrames),
            Ok(bytes) => {
                self.bytes = bytes;
                self.state = RecordState::Saved;
            }
            Err(error) => self.fail(error),
        }
    }

    fn fail(&mut self, error: ThreadError) {
        // The empty file claimed at the start; the encoder removes its own partial files.
        let _ = std::fs::remove_file(&self.request.file);
        self.state = RecordState::Failed;
        self.error = Some(match error {
            _ if self.private_seen => RecordError::Private,
            ThreadError::NoFrames => RecordError::NoFrames {
                wrong_size: self.wrong_size,
            },
            ThreadError::Encode(error) => failed(&error, &self.scrubber),
        });
    }

    /// The progress so far.
    pub(crate) fn status(&mut self) -> RecordStatus {
        self.poll();
        RecordStatus {
            state: self.state,
            path: self.request.shown.clone(),
            fps: self.request.fps,
            size: self.size.map_or((0, 0), even),
            frames: self.counters.slots.load(Ordering::Acquire),
            captured: self.captured,
            dropped: self.dropped + self.counters.late.load(Ordering::Relaxed),
            wrong_size: self.wrong_size,
            repeated: self.counters.repeated.load(Ordering::Relaxed),
            bytes: self.bytes,
        }
    }

    /// The progress, or the error that ended the recording.
    pub(crate) fn result(&mut self) -> Result<RecordStatus, RecordError> {
        let status = self.status();
        self.error.clone().map_or(Ok(status), Err)
    }
}

impl Drop for Recorder {
    /// The app is closing: waits for the encoder, so the file is complete.
    fn drop(&mut self) {
        self.stop();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// Makes the file's folder and an empty file, failing when the file exists: the check and the
/// claim are one step.
fn claim(file: &Path) -> std::io::Result<()> {
    if let Some(folder) = file.parent() {
        std::fs::create_dir_all(folder)?;
    }
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(file)
        .map(drop)
}

fn failed(error: &EncodeError, scrubber: &Scrubber) -> RecordError {
    RecordError::Failed {
        code: error.code(),
        message: scrubber.scrub(&error.message).into_owned(),
    }
}

/// The encoder thread: writes every claimed frame in order until the queue closes, repeating the
/// previous picture (or the first one, at the start) for a frame without its own.
fn encode(
    queue: &Receiver<Queued>,
    size: (u32, u32),
    fps: u32,
    open: OpenSink,
    counters: &Counters,
) -> Outcome {
    let (width, height) = even(size);
    check_picture(width, height, fps, 1)?;
    let mut sink = open(width, height)?;
    let mut last: Vec<u8> = Vec::new();
    let mut written = 0u64;
    for queued in queue {
        if queued.index < written {
            // Its frame was filled already, or the host answered out of order.
            counters.late.fetch_add(1, Ordering::Relaxed);
            continue;
        }
        let picture = even_rgba(queued.picture);
        if last.is_empty() {
            last.clone_from(&picture);
        }
        repeat(&mut *sink, &last, queued.index - written, counters)?;
        sink.push(&picture)?;
        written = queued.index + 1;
        last = picture;
    }
    if last.is_empty() {
        return Err(ThreadError::NoFrames);
    }
    let slots = counters.slots.load(Ordering::Acquire);
    repeat(&mut *sink, &last, slots.saturating_sub(written), counters)?;
    Ok(sink.finish()?)
}

fn repeat(sink: &mut dyn Sink, rgba: &[u8], times: u64, counters: &Counters) -> Result<(), EncodeError> {
    for _ in 0..times {
        sink.push(rgba)?;
        counters.repeated.fetch_add(1, Ordering::Relaxed);
    }
    Ok(())
}

/// The picture as RGBA with even sides: an odd last column or row is cut off.
fn even_rgba(picture: Picture) -> Vec<u8> {
    let size = picture.size();
    let (width, height) = even(size);
    let pixels = match picture {
        Picture::Rgba { pixels, .. } => pixels,
        Picture::Egui(image) => image.pixels.iter().flat_map(|c| c.to_array()).collect(),
    };
    if size == (width, height) {
        return pixels;
    }
    pixels
        .chunks_exact(size.0 as usize * RGBA)
        .take(height as usize)
        .flat_map(|row| &row[..width as usize * RGBA])
        .copied()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Records the first byte of each picture. Each push first waits for a permit, when there
    /// is a gate.
    struct FakeSink {
        pushed: Arc<Mutex<Vec<u8>>>,
        gate: Option<Receiver<()>>,
        fail_at: Option<usize>,
    }

    impl Sink for FakeSink {
        fn push(&mut self, rgba: &[u8]) -> Result<(), EncodeError> {
            if let Some(gate) = &self.gate {
                let _ = gate.recv();
            }
            let mut pushed = self.pushed.lock().expect("not poisoned");
            if self.fail_at == Some(pushed.len()) {
                return Err(EncodeError::new("encode_failed", "disk full at /srv/build/out/x"));
            }
            pushed.push(rgba[0]);
            Ok(())
        }

        fn finish(self: Box<Self>) -> Result<u64, EncodeError> {
            Ok(self.pushed.lock().expect("not poisoned").len() as u64)
        }
    }

    struct Rig {
        recorder: Recorder,
        pushed: Arc<Mutex<Vec<u8>>>,
    }

    fn rig(gate: Option<Receiver<()>>, fail_at: Option<usize>, queue: usize) -> Rig {
        let pushed = Arc::new(Mutex::new(Vec::new()));
        let sink = FakeSink {
            pushed: Arc::clone(&pushed),
            gate,
            fail_at,
        };
        let request = RecordRequest {
            file: std::env::temp_dir().join("regia-presenter-recorder-test-never-written.webm"),
            shown: "recordings/x.webm".into(),
            project: "/srv/build".into(),
            fps: 10,
            private: Vec::new(),
        };
        let mut recorder = Recorder::with_sink(
            7,
            request,
            None,
            Some(queue),
            Box::new(move |_, _| Ok(Box::new(sink))),
            Arc::new(Scrubber::for_project(Path::new("/srv/build"))),
        );
        recorder.begin_frame();
        recorder.end_frame();
        Rig { recorder, pushed }
    }

    fn picture(value: u8, width: u32, height: u32) -> Picture {
        Picture::Rgba {
            width,
            height,
            pixels: vec![value; width as usize * height as usize * RGBA],
        }
    }

    fn finish(recorder: &mut Recorder) -> Result<RecordStatus, RecordError> {
        recorder.stop();
        loop {
            match recorder.result() {
                Ok(status) if status.state == RecordState::Finishing => {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                done => return done,
            }
        }
    }

    #[test]
    fn a_frame_is_claimed_once_and_time_sets_its_number() {
        let mut rig = rig(None, None, 4);
        let index = |slot: Option<FrameSlot>| slot.map(FrameSlot::index);
        assert_eq!(index(rig.recorder.frame_due(5.0)), Some(0));
        assert_eq!(index(rig.recorder.frame_due(5.05)), None);
        assert_eq!(index(rig.recorder.frame_due(5.1)), Some(1));
        assert_eq!(index(rig.recorder.frame_due(5.5)), Some(5));
        assert_eq!(rig.recorder.status().frames, 6);
    }

    #[test]
    fn the_length_includes_the_frame_being_drawn() {
        let mut rig = rig(None, None, 4);
        assert_eq!(
            rig.recorder.frames_at(5.0),
            0,
            "the video begins with the first claim"
        );
        assert!(rig.recorder.frame_due(5.0).is_some());
        assert_eq!(rig.recorder.frames_at(5.0), 1);
        assert_eq!(rig.recorder.frames_at(5.05), 1);
        assert_eq!(rig.recorder.frames_at(5.1), 2, "asked before frame 1 is claimed");
        assert!(rig.recorder.frame_due(5.1).is_some());
        assert_eq!(rig.recorder.frames_at(5.1), 2, "and after");
        rig.recorder.stop();
        assert_eq!(
            rig.recorder.frames_at(9.0),
            2,
            "a stopped recording does not grow"
        );
    }

    #[test]
    fn nothing_is_captured_before_a_whole_frame_was_drawn_clean() {
        let mut rig = rig(None, None, 4);
        rig.recorder.frame_began = false;
        rig.recorder.frame_drawn = false;
        rig.recorder.end_frame();
        assert_eq!(
            rig.recorder.frame_due(0.0),
            None,
            "the frame began before the start"
        );
        rig.recorder.begin_frame();
        assert_eq!(rig.recorder.frame_due(0.0), None);
        rig.recorder.end_frame();
        assert!(rig.recorder.frame_due(0.0).is_some());
    }

    #[test]
    fn missing_frames_repeat_the_previous_picture() {
        let mut rig = rig(None, None, 16);
        // Frame 0 is claimed and never answered; 1 and 4 are; 2, 3 never come due; 5 is the last.
        let _unanswered = rig.recorder.frame_due(0.0).expect("0");
        let one = rig.recorder.frame_due(0.1).expect("1");
        rig.recorder.offer(one, picture(11, 16, 16));
        let four = rig.recorder.frame_due(0.4).expect("4");
        rig.recorder.offer(four, picture(44, 16, 16));
        let _unanswered = rig.recorder.frame_due(0.5).expect("5");
        let status = finish(&mut rig.recorder).expect("saved");
        assert_eq!(
            *rig.pushed.lock().expect("not poisoned"),
            [11, 11, 11, 11, 44, 44]
        );
        assert_eq!((status.state, status.frames), (RecordState::Saved, 6));
        assert_eq!((status.captured, status.repeated, status.dropped), (2, 4, 0));
        assert_eq!(status.bytes, 6, "the sink's answer");
    }

    #[test]
    fn a_stuck_encoder_drops_pictures_and_never_blocks_the_app() {
        let (permit, gate) = bounded(64);
        let mut rig = rig(Some(gate), None, 2);
        for frame in 0..20u8 {
            let slot = rig.recorder.frame_due(f64::from(frame) * 0.1).expect("due");
            // The encoder has no permit yet: were this a waiting send, the test would hang here.
            rig.recorder.offer(slot, picture(frame, 16, 16));
        }
        let status = rig.recorder.status();
        assert_eq!(status.captured, 20);
        // Two wait in the queue and at most one is in the encoder's hands.
        assert!((17..=18).contains(&status.dropped), "{status:?}");
        rig.recorder.stop();
        assert_eq!(
            rig.recorder.status().state,
            RecordState::Finishing,
            "stop does not wait"
        );
        for _ in 0..20 {
            permit.send(()).expect("the sink waits");
        }
        let status = finish(&mut rig.recorder).expect("saved");
        assert_eq!(status.frames, 20);
        assert_eq!(
            rig.pushed.lock().expect("not poisoned").len(),
            20,
            "every dropped frame was filled"
        );
    }

    #[test]
    fn pictures_of_another_size_or_recording_are_refused() {
        let mut rig = rig(None, None, 4);
        let slot = rig.recorder.frame_due(0.0).expect("due");
        rig.recorder.offer(slot, picture(1, 32, 16));
        let slot = rig.recorder.frame_due(0.1).expect("due");
        rig.recorder.offer(slot, picture(2, 16, 32));
        let slot = rig.recorder.frame_due(0.2).expect("due");
        rig.recorder.offer(
            slot,
            Picture::Rgba {
                width: 32,
                height: 16,
                pixels: vec![0; 5],
            },
        );
        let stale = FrameSlot {
            recording: 6,
            index: 2,
        };
        rig.recorder.offer(stale, picture(3, 32, 16));
        let status = finish(&mut rig.recorder).expect("saved");
        assert_eq!((status.captured, status.wrong_size), (1, 2));
        assert_eq!(*rig.pushed.lock().expect("not poisoned"), [1, 1, 1]);
        assert_eq!(status.size, (32, 16));
    }

    #[test]
    fn no_picture_is_an_error_that_counts_the_refused_ones() {
        let mut rig = rig(None, None, 4);
        rig.recorder.size = Some((1920, 1080));
        let slot = rig.recorder.frame_due(0.0).expect("due");
        rig.recorder.offer(slot, picture(1, 64, 64));
        assert_eq!(
            finish(&mut rig.recorder),
            Err(RecordError::NoFrames { wrong_size: 1 })
        );
        assert_eq!(rig.recorder.status().state, RecordState::Failed);
        assert!(!rig.recorder.is_busy(), "another recording may start");
    }

    #[test]
    fn an_encoder_failure_ends_the_recording_without_naming_the_path() {
        let mut rig = rig(None, Some(1), 8);
        for frame in 0..3u8 {
            let slot = rig.recorder.frame_due(f64::from(frame) * 0.1).expect("due");
            rig.recorder.offer(slot, picture(frame, 16, 16));
            if frame == 0 {
                while rig.pushed.lock().expect("not poisoned").is_empty() {
                    std::thread::yield_now();
                }
            } else {
                break;
            }
        }
        match finish(&mut rig.recorder) {
            Err(RecordError::Failed { code, message }) => {
                assert_eq!(code, "encode_failed");
                assert!(message.contains("out/x"), "{message}");
                assert!(!message.contains("/srv/build"), "{message}");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn odd_sizes_lose_their_last_row_and_column() {
        let pixels: Vec<u8> = (0..3u8 * 3).flat_map(|v| [v; 4]).collect();
        let cut = even_rgba(Picture::Rgba {
            width: 3,
            height: 3,
            pixels,
        });
        let first: Vec<u8> = cut.as_chunks::<4>().0.iter().map(|p| p[0]).collect();
        assert_eq!(first, [0, 1, 3, 4]);
    }

    #[test]
    fn the_queue_is_bounded_by_bytes() {
        assert_eq!(queue_len(3840, 2160), 8);
        assert_eq!(queue_len(320, 180), QUEUE_MAX);
        assert_eq!(queue_len(8192, 8192), QUEUE_MIN);
    }
}
