// SPDX-License-Identifier: MPL-2.0
//! `--record`: a tutorial run filmed as footage a person can cut (`book/agents/walkthrough.md`,
//! ADR-16955).
//!
//! [`Filming`] stands between the step runner and the programs. It opens the presenter's recording
//! before the first call to the editor, gives every step the time its text needs, and notes at which
//! frame each step ends. The editor's film clock counts drawn frames while it records, so the frame
//! numbers, not the wall clock, are the times of the video.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use regia_agent::presenter::Corner;
use regia_agent::tutorial::TutorialStep;
use regia_agent::tutorial::page::PageStep;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::editor::patient;
use super::retake::{States, is_level_edit};
use super::steps::{Driver, StepError};
use super::{Misuse, Options};

/// Error code: the editor cannot record.
pub const RECORD_UNSUPPORTED: &str = "record_unsupported";
/// Error code: the page shut the editor down and then needed another one.
pub const RECORD_EDITOR_ENDED: &str = "record_editor_ended";
/// Error code: no step of the page used the editor, so there was nothing to film.
pub const RECORD_NO_EDITOR: &str = "record_no_editor";
/// Error code: the video or a file next to it could not be written.
pub const RECORD_FAILED: &str = "record_failed";
/// Error code: a private text was drawn, or stands in a file next to the video.
pub const RECORD_PRIVACY: &str = regia_agent::presenter::RECORD_PRIVACY;

/// The project folder the editor writes the video to.
pub const TAKE_FOLDER: &str = "tutorial-recording";
/// Frames per second when `--fps` is not given.
const DEFAULT_FPS: u32 = 30;
/// Words per minute when `--reading-speed` is not given: a calm speaking voice.
pub(super) const DEFAULT_WORDS_PER_MINUTE: u32 = 150;
/// The accepted reading speeds.
pub(super) const READING_SPEEDS: std::ops::RangeInclusive<u32> = 60..=400;
/// The shortest step, whatever its text.
const SHORTEST_STEP_S: f64 = 1.0;
/// The longest hold of one `presenter.record_hold` call.
const LONGEST_HOLD_S: f64 = 60.0;
/// The profile must outlive a `regia` command that builds a game: nothing renews it meanwhile.
const PROFILE_LEASE_S: u32 = 3_600;
/// Calls made before the recording starts. Each takes a frame of the editor, and its panels need a
/// few to settle at a new size and scale.
const SETTLE_CALLS: usize = 6;
/// Longest wait for a frame count to move or a file to be finished. A bound on a hang.
const STALL_BOUND: Duration = Duration::from_secs(600);
/// The pause between two questions about the film or its file. The editor takes a limited number of
/// presenter calls each second (50 by default), and the page's own edits share that budget.
const POLL: Duration = Duration::from_millis(50);
/// A page that repeats a call this long waits for the game, not for a file to load: from then on the
/// film moves, by [`POLL_HOLD_S`] per [`POLL_HOLD_EVERY`].
const POLL_PATIENCE: Duration = Duration::from_secs(10);
const POLL_HOLD_EVERY: Duration = Duration::from_millis(500);
const POLL_HOLD_S: f64 = 0.5;

/// The presenter's names of the sizes a take has, and their pixels.
pub(super) const PRESET_SIZES: [(&str, (u32, u32)); 6] = [
    ("1080p", (1920, 1080)),
    ("1440p", (2560, 1440)),
    ("2160p", (3840, 2160)),
    ("vertical", (1080, 1920)),
    ("vertical_1440p", (1440, 2560)),
    ("vertical_2160p", (2160, 3840)),
];

/// How a run is filmed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Take {
    /// The presenter's name of the size.
    pub preset: &'static str,
    /// Frames per second.
    pub fps: u32,
    /// How fast the steps' texts are read.
    pub words_per_minute: u32,
    /// Show captions and pressed keys. Without them the run has the same frames.
    pub overlay: bool,
    /// Film only this step.
    pub retake: Option<String>,
}

impl Take {
    /// The take the flags ask for; `None` without `--record`.
    ///
    /// # Errors
    ///
    /// [`Misuse`]: a value out of range, or flags that do not go together.
    pub fn from_options(args: &Options) -> Result<Option<Self>, Misuse> {
        let refuse = |message: &str| Err(Misuse(message.to_owned()));
        if !args.record {
            let stray = [
                (args.size.is_some(), "--size"),
                (args.vertical, "--vertical"),
                (args.fps.is_some(), "--fps"),
                (args.reading_speed.is_some(), "--reading-speed"),
                (args.no_overlay, "--no-overlay"),
                (args.retake.is_some(), "--retake"),
            ];
            return match stray.into_iter().find(|(set, _)| *set) {
                Some((_, flag)) => refuse(&format!("{flag} needs --record")),
                None => Ok(None),
            };
        }
        if args.no_gpu {
            return refuse("--record draws the editor, which --no-gpu does not");
        }
        if args.retake.is_some() && args.tutorials.len() != 1 {
            return refuse("--retake films one step of one tutorial: name it with --tutorial ID");
        }
        let size = args.size.as_deref().unwrap_or("1080p");
        let preset = match (size.to_ascii_lowercase().as_str(), args.vertical) {
            ("1080p", false) => "1080p",
            ("1440p", false) => "1440p",
            ("4k" | "2160p", false) => "2160p",
            ("1080p", true) => "vertical",
            ("1440p", true) => "vertical_1440p",
            ("4k" | "2160p", true) => "vertical_2160p",
            _ => return refuse(&format!("--size {size}: use 1080p, 1440p or 4k")),
        };
        let fps = args.fps.unwrap_or(DEFAULT_FPS);
        if !(1..=60).contains(&fps) {
            return refuse("--fps is 1 to 60");
        }
        let words_per_minute = args.reading_speed.unwrap_or(DEFAULT_WORDS_PER_MINUTE);
        if !READING_SPEEDS.contains(&words_per_minute) {
            return refuse("--reading-speed is 60 to 400 words per minute");
        }
        Ok(Some(Self {
            preset,
            fps,
            words_per_minute,
            overlay: !args.no_overlay,
            retake: args.retake.clone(),
        }))
    }

    /// The name of this take's files, without an extension. A run without the overlay and a retake
    /// have names of their own, so they lie next to the first one.
    #[must_use]
    pub fn file_stem(&self, tutorial: &str) -> String {
        let mut stem = tutorial.to_owned();
        if let Some(step) = &self.retake {
            stem.push_str(&format!(".take-{step}"));
        }
        if !self.overlay {
            stem.push_str(".no-overlay");
        }
        stem
    }

    /// The frames `step` lasts at least: the time to read its text aloud.
    #[must_use]
    pub fn reading_frames(&self, step: &PageStep) -> u64 {
        let words = step.text.split_whitespace().count() as f64;
        let seconds = (words * 60.0 / f64::from(self.words_per_minute)).max(SHORTEST_STEP_S);
        (seconds * f64::from(self.fps)).ceil() as u64
    }
}

/// A rectangle of a picture, in whole pixels from its top left.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Region {
    /// Pixels from the left edge.
    pub x: u32,
    /// Pixels from the top edge.
    pub y: u32,
    /// Pixels across.
    pub width: u32,
    /// Pixels down.
    pub height: u32,
}

impl Region {
    /// The part of an answer's `x`, `y`, `width` and `height` that is inside a picture of
    /// `picture` pixels; `None` when a key is missing or nothing is inside.
    fn from_answer(answer: &Value, picture: Option<(u32, u32)>) -> Option<Self> {
        let number = |key: &str| answer[key].as_i64();
        let (x, y) = (number("x")?, number("y")?);
        let (right, bottom) = (x + number("width")?, y + number("height")?);
        let (across, down) = picture.map_or((i64::from(u32::MAX), i64::from(u32::MAX)), |(w, h)| {
            (i64::from(w), i64::from(h))
        });
        let (left, top) = (x.clamp(0, across), y.clamp(0, down));
        let (right, bottom) = (right.clamp(0, across), bottom.clamp(0, down));
        let whole = |n: i64| u32::try_from(n).ok();
        (right > left && bottom > top).then_some(Self {
            x: whole(left)?,
            y: whole(top)?,
            width: whole(right - left)?,
            height: whole(bottom - top)?,
        })
    }
}

/// The empty corner region as a step's pictures have it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CornerArea {
    /// What the page asks for.
    pub corner: Corner,
    /// Where that is in the picture.
    pub area: Region,
}

/// Where a step is in the video.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepSpan {
    /// The step's position in the page, from 0.
    pub index: usize,
    /// Its first frame.
    pub start: u64,
    /// The frame after its last one: the next step's first.
    pub end: u64,
    /// Whether the video shows it: a step after the page shut the editor down is not filmed.
    pub filmed: bool,
    /// The control the step highlighted last.
    pub highlight: Option<Region>,
    /// The empty corner region, when the step shows one.
    pub corner: Option<CornerArea>,
}

/// A finished video.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Footage {
    /// The file the editor wrote, inside the project.
    pub file: PathBuf,
    /// Frames per second.
    pub fps: u32,
    /// Picture width in pixels.
    pub width: u32,
    /// Picture height in pixels.
    pub height: u32,
    /// The number of frames.
    pub frames: u64,
    /// The steps, in page order.
    pub steps: Vec<StepSpan>,
}

enum Stage {
    /// No editor has been filmed yet.
    Before,
    /// The editor records.
    Rolling,
    /// The video is written.
    Done(Footage),
    /// The recording failed. Every later step fails with the same error.
    Failed(StepError),
}

/// A call the page repeats.
struct Repeated {
    method: String,
    params: Value,
    since: Instant,
    held: Instant,
}

/// A driver that films what the steps do with another one.
pub struct Filming<'a> {
    inner: &'a mut dyn Driver,
    take: &'a Take,
    /// Texts that must not be in a picture.
    private: &'a [String],
    /// The video's name, without folder and extension.
    stem: String,
    /// The first step to film; the ones before it only prepare the project.
    from: usize,
    states: Option<States>,
    stage: Stage,
    /// The step that runs now.
    current: Option<(usize, PageStep)>,
    /// The folder of the project the editor runs on.
    project: PathBuf,
    /// Steps that ended before there was an editor to film. They are shown when it opens.
    unseen: Vec<(usize, PageStep)>,
    spans: Vec<StepSpan>,
    /// The frame the running step starts at.
    border: u64,
    /// The level differs from its file.
    unsaved_level: bool,
    /// Something that `editor.save_level` does not write may differ from its file.
    unsaved_other: bool,
    repeated: Option<Repeated>,
    /// The running step's own time limit.
    limit: Option<Duration>,
    /// The picture's size, from the editor's answer to the recording profile.
    picture: Option<(u32, u32)>,
    /// The highlight the editor reported last, and the number of the last one a finished step had.
    highlight: Option<(u64, Region)>,
    highlights_used: u64,
    /// The corner region the page asks for at the running step, and the one the editor shows.
    corner: Option<Corner>,
    corner_shown: Option<CornerArea>,
}

impl<'a> Filming<'a> {
    /// Films the steps from number `from` on, into files named `stem`. `states`, when given, keeps
    /// the project as it is before each step that can be filmed again from there.
    pub fn new(
        inner: &'a mut dyn Driver,
        take: &'a Take,
        private: &'a [String],
        stem: &str,
        from: usize,
        states: Option<States>,
    ) -> Self {
        Self {
            inner,
            take,
            private,
            stem: stem.to_owned(),
            from,
            states,
            stage: Stage::Before,
            current: None,
            project: PathBuf::new(),
            unseen: Vec::new(),
            spans: Vec::new(),
            border: 0,
            unsaved_level: false,
            unsaved_other: false,
            repeated: None,
            limit: None,
            picture: None,
            highlight: None,
            highlights_used: 0,
            corner: None,
            corner_shown: None,
        }
    }

    /// Ends the recording and answers the video; `None` when nothing was filmed. Steps that needed
    /// no editor are shown in one now when `passed` is set and they made a project.
    ///
    /// # Errors
    ///
    /// The recording failed, now or during a step. No video is left then.
    pub fn finish(mut self, passed: bool) -> Result<Option<Footage>, StepError> {
        let project = self.inner.folder().to_path_buf();
        if passed
            && matches!(self.stage, Stage::Before)
            && !self.unseen.is_empty()
            && project.join("Regia.toml").is_file()
        {
            self.project = project;
            self.or_fail(Self::open)?;
        }
        if matches!(self.stage, Stage::Rolling) {
            self.close()?;
        }
        match self.stage {
            Stage::Before | Stage::Rolling => Ok(None),
            Stage::Done(footage) => Ok(Some(footage)),
            Stage::Failed(error) => Err(error),
        }
    }

    /// A call of the recording itself.
    fn control(&mut self, method: &str, params: Value) -> Result<Value, StepError> {
        self.inner
            .call(method, patient(params), "Recording")
            .map_err(|mut error| {
                error.method.get_or_insert_with(|| method.to_owned());
                error
            })
    }

    /// Notes `error` as the end of the recording.
    fn fail(&mut self, error: StepError) -> StepError {
        self.stage = Stage::Failed(error.clone());
        error
    }

    /// Runs `work`, whose failure ends the recording and gives the editor its look back.
    fn or_fail<T>(&mut self, work: impl FnOnce(&mut Self) -> Result<T, StepError>) -> Result<T, StepError> {
        work(self).map_err(|error| {
            let cause = self.cause_of(error);
            self.end_profile();
            self.fail(cause)
        })
    }

    /// The error to report for `error`: a recording that ended by itself says why when it is
    /// stopped.
    fn cause_of(&mut self, error: StepError) -> StepError {
        if error.code != regia_agent::presenter::NOT_RECORDING {
            return error;
        }
        self.control("presenter.record_stop", json!({}))
            .err()
            .unwrap_or(error)
    }

    /// Ends the recording profile and the presenter. The editor also does it by itself when the
    /// profile's lease ends.
    fn end_profile(&mut self) {
        if self.inner.running() {
            let _ = self.control("presenter.record_profile", json!({ "profile": null }));
            let _ = self.control("presenter.stop", json!({}));
        }
    }

    /// Starts the editor and its recording when the running step is to be filmed and nothing is yet.
    fn open_when_due(&mut self) -> Result<(), StepError> {
        if !self.inner.running() {
            self.project = self.inner.folder().to_path_buf();
        }
        let filmed = self
            .current
            .as_ref()
            .is_some_and(|(index, _)| *index >= self.from);
        match &self.stage {
            Stage::Before if filmed => {
                // The step's limit is for what the page does, not for the recording's own calls and
                // the steps that are shown late.
                self.inner.set_limit(None);
                let opened = self.or_fail(Self::open);
                self.inner.set_limit(self.limit);
                opened
            }
            Stage::Done(_) if !self.inner.running() => {
                let error = StepError::new(
                    RECORD_EDITOR_ENDED,
                    "the page shut the editor down before; a recording films one editor",
                );
                Err(self.fail(error))
            }
            Stage::Failed(error) => Err(error.clone()),
            _ => Ok(()),
        }
    }

    fn open(&mut self) -> Result<(), StepError> {
        if self.inner.mutating("presenter.record_profile")?.is_none() {
            return Err(StepError::new(
                RECORD_UNSUPPORTED,
                "this release's editor has no recording profile; --record needs a newer release",
            ));
        }
        self.control("presenter.start", json!({}))?;
        let answer = self.control(
            "presenter.record_profile",
            json!({
                "profile": "tutorial",
                "preset": self.take.preset,
                "key_display": self.take.overlay,
                "captions": self.take.overlay,
                "lease_s": PROFILE_LEASE_S,
            }),
        )?;
        self.picture = picture_size(&answer["profile"]["view"]);
        for _ in 0..SETTLE_CALLS {
            self.control("presenter.set_speed", json!({ "speed": 1.0 }))?;
        }
        let path = format!("{TAKE_FOLDER}/{}.webm", self.stem);
        self.control(
            "presenter.record_start",
            json!({ "path": path, "fps": self.take.fps, "private": self.private }),
        )?;
        self.stage = Stage::Rolling;
        for (index, step) in std::mem::take(&mut self.unseen) {
            self.show_text(&step)?;
            self.end_span(index, &step, true)?;
        }
        if let Some((_, step)) = self.current.clone() {
            self.show_corner(&step)?;
        }
        Ok(())
    }

    /// Shows the text of a step that has no call to show it with, and the step's corner region.
    fn show_text(&mut self, step: &PageStep) -> Result<(), StepError> {
        let limit = regia_agent::presenter::MAX_TEXT_BYTES;
        let mut params = json!({ "text": cut(&step.title, limit), "why": cut(&step.text, limit) });
        let wanted = step.corner.unwrap_or(self.corner);
        self.corner = wanted;
        let moves = wanted != self.corner_shown.as_ref().map(|shown| shown.corner);
        if moves {
            params["corner"] = wanted.map_or(
                Value::Null,
                |corner| json!({ "at": corner.at.name(), "percent": corner.percent }),
            );
        }
        let answer = self.control("presenter.caption", params)?;
        if moves {
            let area = Region::from_answer(&answer["corner"], self.picture);
            self.corner_shown = match (wanted, area) {
                (Some(corner), Some(area)) => Some(CornerArea { corner, area }),
                (None, _) => None,
                (Some(_), None) => {
                    return Err(StepError::new(
                        RECORD_UNSUPPORTED,
                        "this release's editor has no corner region; the page needs a newer release",
                    ));
                }
            };
        }
        Ok(())
    }

    /// Shows, moves or hides the corner region when `step` asks for another one than there is.
    fn show_corner(&mut self, step: &PageStep) -> Result<(), StepError> {
        let wanted = step.corner.unwrap_or(self.corner);
        if wanted != self.corner_shown.as_ref().map(|shown| shown.corner) {
            return self.show_text(step);
        }
        self.corner = wanted;
        Ok(())
    }

    /// The frames recorded and the seconds the picture is still held.
    fn hold(&mut self, seconds: f64) -> Result<(u64, f64), StepError> {
        let answer = self.control("presenter.record_hold", json!({ "seconds": seconds }))?;
        let hold = &answer["hold"];
        self.highlight = hold["highlight"]["serial"]
            .as_u64()
            .zip(Region::from_answer(&hold["highlight"], self.picture));
        match (hold["frame"].as_u64(), hold["holding_s"].as_f64()) {
            (Some(frame), Some(left)) => Ok((frame, left)),
            _ => Err(StepError::new(
                RECORD_FAILED,
                format!("presenter.record_hold answered {answer}"),
            )),
        }
    }

    /// Holds the picture until the video has `frames` frames, and answers how many it has.
    fn hold_until(&mut self, frames: u64) -> Result<u64, StepError> {
        let (mut now, mut left) = self.hold(0.0)?;
        let mut moved = Instant::now();
        loop {
            if left <= 0.0 {
                if now >= frames {
                    return Ok(now);
                }
                let missing = (frames - now) as f64 / f64::from(self.take.fps);
                self.hold(missing.min(LONGEST_HOLD_S))?;
            }
            self.inner.pause(POLL);
            let (next, next_left) = self.hold(0.0)?;
            if next > now {
                moved = Instant::now();
            } else if moved.elapsed() >= STALL_BOUND {
                return Err(StepError::new(
                    RECORD_FAILED,
                    format!("no new frame within {} s", STALL_BOUND.as_secs()),
                ));
            }
            (now, left) = (next, next_left);
        }
    }

    /// Ends the running span at the current frame, or later when `read` is set and the step's text
    /// needs more time.
    fn end_span(&mut self, index: usize, step: &PageStep, read: bool) -> Result<(), StepError> {
        let wanted = if read { self.take.reading_frames(step) } else { 0 };
        let end = self.hold_until(self.border + wanted)?;
        let highlight = self
            .highlight
            .filter(|(serial, _)| *serial > self.highlights_used);
        if let Some((serial, _)) = highlight {
            self.highlights_used = serial;
        }
        self.spans.push(StepSpan {
            index,
            start: self.border,
            end,
            filmed: true,
            highlight: highlight.map(|(_, region)| region),
            corner: self.corner_shown.clone(),
        });
        self.border = end;
        Ok(())
    }

    /// Stops the recording and waits for the file.
    fn close(&mut self) -> Result<(), StepError> {
        let footage = self.or_fail(|this| {
            let started = Instant::now();
            let record = loop {
                let answer = this.control("presenter.record_stop", json!({}))?;
                match answer["record"]["state"].as_str() {
                    Some("saved") => break answer["record"].clone(),
                    Some("finishing") if started.elapsed() < STALL_BOUND => this.inner.pause(POLL),
                    _ => {
                        return Err(StepError::new(
                            RECORD_FAILED,
                            format!("the video was not finished: {}", answer["record"]),
                        ));
                    }
                }
            };
            this.footage_of(&record)
        })?;
        self.end_profile();
        self.stage = Stage::Done(footage);
        Ok(())
    }

    fn footage_of(&mut self, record: &Value) -> Result<Footage, StepError> {
        let number = |key: &str| record[key].as_u64().and_then(|n| u32::try_from(n).ok());
        let (Some(path), Some(frames), Some(fps), Some(width), Some(height)) = (
            record["path"].as_str(),
            record["frames"].as_u64(),
            number("fps"),
            number("width"),
            number("height"),
        ) else {
            return Err(StepError::new(
                RECORD_FAILED,
                format!("presenter.record_stop answered {record}"),
            ));
        };
        // The frame that was being drawn when the last step ended belongs to that step.
        if let Some(last) = self.spans.last_mut() {
            last.end = frames;
        }
        Ok(Footage {
            file: self.project.join(path),
            fps,
            width,
            height,
            frames,
            steps: std::mem::take(&mut self.spans),
        })
    }

    /// The page shuts the editor down: the video ends here, with the running step in it.
    fn close_before_shutdown(&mut self) -> Result<(), StepError> {
        if !matches!(self.stage, Stage::Rolling) {
            return Ok(());
        }
        if let Some((index, step)) = self.current.clone() {
            self.or_fail(|this| this.end_span(index, &step, true))?;
        }
        self.close()
    }

    /// Notes what `method` leaves unsaved.
    fn note_change(&mut self, method: &str) -> Result<(), StepError> {
        if method.starts_with("presenter.") {
            // It changes how the editor is shown, nothing a document holds.
        } else if method == "editor.save_level" {
            self.unsaved_level = false;
        } else if self.inner.mutating(method)? != Some(false) {
            self.unsaved_level = true;
            // Other documents have save calls of their own, which this does not follow.
            self.unsaved_other |= !is_level_edit(method);
        }
        Ok(())
    }

    /// Lets the film move on while the page repeats `method` for longer than loading takes.
    fn keep_moving(&mut self, method: &str, params: &Value) -> Result<(), StepError> {
        let now = Instant::now();
        match &mut self.repeated {
            Some(last) if last.method == method && last.params == *params => {
                let due = last.since.elapsed() >= POLL_PATIENCE && last.held.elapsed() >= POLL_HOLD_EVERY;
                if !due || !matches!(self.stage, Stage::Rolling) {
                    return Ok(());
                }
                last.held = now;
                self.or_fail(|this| this.hold(POLL_HOLD_S).map(drop))
            }
            _ => {
                self.repeated = Some(Repeated {
                    method: method.to_owned(),
                    params: params.clone(),
                    since: now,
                    held: now,
                });
                Ok(())
            }
        }
    }
}

impl Driver for Filming<'_> {
    fn cli(&mut self, args: &[String]) -> Result<(), StepError> {
        self.inner.cli(args)
    }

    fn cd(&mut self, dir: &str) -> Result<(), StepError> {
        self.inner.cd(dir)
    }

    fn call(&mut self, method: &str, params: Value, caption: &str) -> Result<Value, StepError> {
        if method == "agent.shutdown" {
            self.close_before_shutdown()?;
            let answer = self.inner.call(method, params, caption)?;
            // What was not saved is gone; the next editor starts from the files.
            (self.unsaved_level, self.unsaved_other) = (false, false);
            return Ok(answer);
        }
        self.open_when_due()?;
        self.keep_moving(method, &params)?;
        // The presenter holds a filmed call for seconds of the film, and a film second takes as long as
        // its pictures take to draw, so the limit a reader has is too short here.
        let answer = self.inner.call(method, patient(params), caption)?;
        self.note_change(method)?;
        Ok(answer)
    }

    fn mutating(&mut self, method: &str) -> Result<Option<bool>, StepError> {
        self.open_when_due()?;
        self.inner.mutating(method)
    }

    fn screenshot(&mut self) -> Result<Option<Vec<u8>>, StepError> {
        self.open_when_due()?;
        self.inner.screenshot()
    }

    fn running(&self) -> bool {
        self.inner.running()
    }

    fn folder(&self) -> &Path {
        self.inner.folder()
    }

    fn mark_log(&mut self) {
        self.inner.mark_log();
    }

    fn log_since_mark(&self) -> Vec<String> {
        self.inner.log_since_mark()
    }

    fn pause(&mut self, time: Duration) {
        self.inner.pause(time);
    }

    fn set_limit(&mut self, limit: Option<Duration>) {
        self.limit = limit;
        self.inner.set_limit(limit);
    }

    fn step_begins(
        &mut self,
        index: usize,
        step: &PageStep,
        vars: &BTreeMap<String, String>,
    ) -> Result<(), StepError> {
        if let Stage::Failed(error) = &self.stage {
            return Err(error.clone());
        }
        self.current = Some((index, step.clone()));
        self.repeated = None;
        let saved = !self.inner.running() || !(self.unsaved_level || self.unsaved_other);
        if saved && let Some(states) = &self.states {
            states
                .save(index, self.inner.folder(), vars)
                .map_err(|e| StepError::new(RECORD_FAILED, format!("keeping the project's state: {e:#}")))?;
        }
        if index < self.from {
            // The region a retake's first step takes over from the steps before it.
            self.corner = step.corner.unwrap_or(self.corner);
            return Ok(());
        }
        // A retake starts here, with the editor the steps before it have used.
        if matches!(self.stage, Stage::Before) && self.inner.running() {
            self.open_when_due()?;
        }
        // The last call of an editor is not shown: the video ends before it.
        let has_call = step
            .actions
            .iter()
            .any(|a| matches!(a, TutorialStep::Agent(call) if call.method != "agent.shutdown"));
        if matches!(self.stage, Stage::Rolling) && !has_call {
            self.or_fail(|this| this.show_text(step))?;
        } else if matches!(self.stage, Stage::Rolling) {
            self.or_fail(|this| this.show_corner(step))?;
        }
        Ok(())
    }

    fn step_ends(&mut self, index: usize, step: &PageStep, passed: bool) -> Result<(), StepError> {
        if index < self.from {
            return Ok(());
        }
        match &mut self.stage {
            Stage::Before => self.unseen.push((index, step.clone())),
            // Asking for a frame would start another editor, whose recording this is not.
            Stage::Rolling if !self.inner.running() => {
                return Err(self.fail(StepError::new(
                    RECORD_FAILED,
                    "the editor ended during the recording",
                )));
            }
            Stage::Rolling => return self.or_fail(|this| this.end_span(index, step, passed)),
            Stage::Done(footage) => {
                if footage.steps.iter().all(|span| span.index != index) {
                    footage.steps.push(StepSpan {
                        index,
                        start: footage.frames,
                        end: footage.frames,
                        filmed: false,
                        highlight: None,
                        corner: None,
                    });
                }
            }
            Stage::Failed(error) => return Err(error.clone()),
        }
        Ok(())
    }
}

/// The picture's size in the `view` of the editor's answer to a recording profile.
fn picture_size(view: &Value) -> Option<(u32, u32)> {
    let number = |key: &str| view[key].as_u64().and_then(|n| u32::try_from(n).ok());
    number("width").zip(number("height"))
}

/// `text` cut to at most `bytes` bytes, at a character.
fn cut(text: &str, bytes: usize) -> &str {
    let mut end = text.len().min(bytes);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}
