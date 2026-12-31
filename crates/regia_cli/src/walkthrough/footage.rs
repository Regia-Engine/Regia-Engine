// SPDX-License-Identifier: MPL-2.0
//! The files of a finished recording: the video, a side file with each step's times, and a WebVTT
//! caption file; and the search for private texts in them (`book/agents/walkthrough.md`).

use std::collections::BTreeMap;
use std::path::Path;

use serde::Serialize;

use super::record::{Footage, RECORD_FAILED, RECORD_PRIVACY, Region, Take};
use super::release::ReleaseId;
use super::steps::{Status, StepError, StepReport};
use super::tutorial::Tutorial;

/// Version of the side file.
pub const RECORDING_SCHEMA: u32 = 1;
/// The side file's `kind`.
pub const RECORDING_KIND: &str = "regia_tutorial_recording";
/// The files of one recording.
const EXTENSIONS: [&str; 3] = ["webm", "json", "vtt"];
/// Account and host names that say nothing about a person.
const GENERIC: &[&str] = &[
    "admin",
    "administrator",
    "guest",
    "home",
    "local",
    "localhost",
    "root",
    "runner",
    "test",
    "user",
];
/// Bounds of one private text (`presenter.record_start`).
const SHORTEST_CHARS: usize = regia_agent::presenter::MIN_PRIVATE_CHARS;
const LONGEST_BYTES: usize = regia_agent::presenter::MAX_TEXT_BYTES;

/// The recording's entry in the run's report.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RecordingReport {
    /// The video, a file name in the report folder.
    pub video: String,
    /// The side file.
    pub side_file: String,
    /// The caption file.
    pub captions: String,
    /// The number of frames.
    pub frames: u64,
    /// The length.
    pub seconds: f64,
}

#[derive(Serialize)]
struct SideFile<'a> {
    schema: u32,
    kind: &'static str,
    tutorial: &'a str,
    page: &'a str,
    title: &'a str,
    release: SideRelease<'a>,
    video: String,
    captions: String,
    fps: u32,
    width: u32,
    height: u32,
    frames: u64,
    seconds: f64,
    /// Captions and pressed keys are in the picture.
    overlay: bool,
    /// How fast the steps' texts are read.
    words_per_minute: u32,
    /// Every step of the tutorial passed.
    complete: bool,
    /// The one step a retake shows.
    retake: Option<&'a str>,
    steps: Vec<SideStep<'a>>,
}

#[derive(Serialize)]
struct SideRelease<'a> {
    version: &'a str,
    commit: Option<&'a str>,
}

#[derive(Serialize)]
struct SideStep<'a> {
    id: &'a str,
    index: usize,
    title: &'a str,
    text: &'a str,
    status: Status,
    filmed: bool,
    start_frame: u64,
    end_frame: u64,
    start_s: f64,
    end_s: f64,
    /// The control the step highlighted last, in the picture's pixels.
    #[serde(skip_serializing_if = "Option::is_none")]
    highlight: Option<Region>,
    /// The empty corner region, there from the step's first frame to its last.
    #[serde(skip_serializing_if = "Option::is_none")]
    corner: Option<SideCorner>,
}

#[derive(Serialize)]
struct SideCorner {
    at: &'static str,
    percent: u8,
    #[serde(flatten)]
    area: Region,
}

/// A text that names the person or the computer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Private {
    /// What it is, for messages, which never repeat the text.
    pub what: &'static str,
    /// The text.
    pub text: String,
}

/// The home folder, account name and host name of `caller`, whose computer is called `host`.
#[must_use]
pub fn private_texts(caller: &BTreeMap<String, String>, host: Option<&str>) -> Vec<Private> {
    let value = |name: &str| {
        caller
            .iter()
            .find(|(key, _)| key.as_str() == name || (cfg!(windows) && key.eq_ignore_ascii_case(name)))
            .map(|(_, value)| value.trim().trim_end_matches(['/', '\\']).to_owned())
    };
    let mut found: Vec<Private> = Vec::new();
    let mut add = |what, text: String| {
        let usable = text.chars().count() >= SHORTEST_CHARS
            && text.len() <= LONGEST_BYTES
            && !GENERIC.contains(&text.to_ascii_lowercase().as_str());
        if usable && found.iter().all(|p| p.text != text) {
            found.push(Private { what, text });
        }
    };
    for name in ["HOME", "USERPROFILE"] {
        add("the home folder", value(name).unwrap_or_default());
    }
    for name in ["USER", "USERNAME", "LOGNAME"] {
        add("the account name", value(name).unwrap_or_default());
    }
    let names = [
        value("HOSTNAME"),
        value("COMPUTERNAME"),
        host.map(|h| h.trim().to_owned()),
    ];
    for name in names.into_iter().flatten() {
        let short = name.split('.').next().unwrap_or_default().to_owned();
        add("the computer's name", name);
        add("the computer's name", short);
    }
    found
}

/// This computer's name, when the system tells it.
#[must_use]
pub fn host_name() -> Option<String> {
    let from_file = ["/proc/sys/kernel/hostname", "/etc/hostname"]
        .iter()
        .find_map(|path| std::fs::read_to_string(path).ok());
    from_file.or_else(|| {
        let output = regia_core::program::command("hostname").output().ok()?;
        String::from_utf8(output.stdout).ok()
    })
}

/// What of `private` stands in `text` as a word of its own, in any case; a path also in the forms a
/// JSON file or another system's separators give it.
fn found_in(text: &str, private: &[Private]) -> Option<&'static str> {
    let text = text.to_lowercase();
    private.iter().find_map(|p| {
        let plain = p.text.to_lowercase();
        let forms = [plain.replace('\\', "\\\\"), plain.replace('\\', "/"), plain];
        forms.iter().any(|form| has_word(&text, form)).then_some(p.what)
    })
}

fn has_word(text: &str, word: &str) -> bool {
    let part = |c: Option<char>| c.is_some_and(char::is_alphanumeric);
    text.match_indices(word).any(|(at, _)| {
        let (before, after) = (&text[..at], &text[at + word.len()..]);
        // `/home/al` is not in `/home/alice`, and `al` is not in `crystal`.
        let starts = !word.starts_with(char::is_alphanumeric) || !part(before.chars().next_back());
        starts && !part(after.chars().next())
    })
}

/// The seconds of `frame`, in whole milliseconds as the caption file has them.
fn seconds(frame: u64, fps: u32) -> f64 {
    millis(frame, fps) as f64 / 1000.0
}

fn millis(frame: u64, fps: u32) -> u64 {
    let fps = u64::from(fps.max(1));
    (frame * 1000 + fps / 2) / fps
}

/// `HH:MM:SS.mmm`.
fn timestamp(frame: u64, fps: u32) -> String {
    let ms = millis(frame, fps);
    let (s, ms) = (ms / 1000, ms % 1000);
    format!("{:02}:{:02}:{:02}.{ms:03}", s / 3600, s / 60 % 60, s % 60)
}

/// The caption file: one cue per filmed step, named by the step's id.
fn webvtt(steps: &[SideStep<'_>], fps: u32) -> String {
    let mut text = "WEBVTT\n".to_owned();
    for step in steps.iter().filter(|s| s.filmed && s.end_frame > s.start_frame) {
        let spoken = step.text.split_whitespace().collect::<Vec<_>>().join(" ");
        let spoken = spoken
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        text.push_str(&format!(
            "\n{}\n{} --> {}\n{spoken}\n",
            step.id,
            timestamp(step.start_frame, fps),
            timestamp(step.end_frame, fps),
        ));
    }
    text
}

/// Deletes the files of the recording named `stem` in `out`.
pub fn delete(out: &Path, stem: &str) {
    for extension in EXTENSIONS {
        let _ = std::fs::remove_file(out.join(format!("{stem}.{extension}")));
    }
}

/// Moves the video of `footage` into `out` and writes the two files beside it.
///
/// # Errors
///
/// `record_failed`: a file cannot be written. `record_privacy_violation`: one of `private` stands in
/// a file. Nothing of the recording is left in either case.
pub fn write(
    out: &Path,
    tutorial: &Tutorial,
    release: &ReleaseId,
    take: &Take,
    footage: &Footage,
    reports: &[StepReport],
    private: &[Private],
) -> Result<RecordingReport, StepError> {
    let stem = take.file_stem(&tutorial.id);
    let result = write_files(out, &stem, tutorial, release, take, footage, reports, private);
    if result.is_err() {
        delete(out, &stem);
        let _ = std::fs::remove_file(&footage.file);
    }
    result
}

/// Whether every step the take is for did its work: all of them, or the one a retake films. A
/// retake skips the others, and its own step is skipped when one that leads to it failed.
fn is_complete(take: &Take, reports: &[StepReport]) -> bool {
    let done = |r: &StepReport| r.status == Status::Pass || (r.optional && r.status == Status::Fail);
    match take.retake.as_deref() {
        Some(id) => reports.iter().any(|r| r.id == id && done(r)),
        None => reports.iter().all(done),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "one caller, which has them as arguments"
)]
fn write_files(
    out: &Path,
    stem: &str,
    tutorial: &Tutorial,
    release: &ReleaseId,
    take: &Take,
    footage: &Footage,
    reports: &[StepReport],
    private: &[Private],
) -> Result<RecordingReport, StepError> {
    let failed = |what: &str, e: std::io::Error| StepError::new(RECORD_FAILED, format!("{what}: {e}"));
    let [video, side_file, captions] = EXTENSIONS.map(|extension| format!("{stem}.{extension}"));
    let fps = footage.fps;
    let steps: Vec<SideStep<'_>> = footage
        .steps
        .iter()
        .filter_map(|span| Some((span, reports.get(span.index)?)))
        .map(|(span, report)| SideStep {
            id: &report.id,
            index: report.index,
            title: &report.title,
            text: &report.text,
            status: report.status,
            filmed: span.filmed,
            start_frame: span.start,
            end_frame: span.end,
            start_s: seconds(span.start, fps),
            end_s: seconds(span.end, fps),
            highlight: span.highlight,
            corner: span.corner.as_ref().map(|shown| SideCorner {
                at: shown.corner.at.name(),
                percent: shown.corner.percent,
                area: shown.area,
            }),
        })
        .collect();
    let vtt = webvtt(&steps, fps);
    let side = SideFile {
        schema: RECORDING_SCHEMA,
        kind: RECORDING_KIND,
        tutorial: &tutorial.id,
        page: &tutorial.page,
        title: &tutorial.content.title,
        release: SideRelease {
            version: &release.version,
            commit: release.commit.as_deref(),
        },
        video: video.clone(),
        captions: captions.clone(),
        fps,
        width: footage.width,
        height: footage.height,
        frames: footage.frames,
        seconds: seconds(footage.frames, fps),
        overlay: take.overlay,
        words_per_minute: take.words_per_minute,
        complete: is_complete(take, reports),
        retake: take.retake.as_deref(),
        steps,
    };
    let json = serde_json::to_string_pretty(&side)
        .map_err(|e| StepError::new(RECORD_FAILED, format!("{side_file}: {e}")))?
        + "\n";
    let bytes = std::fs::read(&footage.file).map_err(|e| failed("reading the video", e))?;
    let refuse = |file: &str, what: &str| {
        Err(StepError::new(
            RECORD_PRIVACY,
            format!("{file} would hold {what}; the recording was deleted"),
        ))
    };
    for (file, text) in [(&side_file, &json), (&captions, &vtt)] {
        if let Some(what) = found_in(text, private) {
            return refuse(file, what);
        }
    }
    // A name of a few letters occurs in compressed pictures by chance; a whole path does not.
    for p in private.iter().filter(|p| p.text.contains(['/', '\\'])) {
        let needle = p.text.as_bytes();
        if bytes.windows(needle.len()).any(|window| window == needle) {
            return refuse(&video, p.what);
        }
    }
    let target = out.join(&video);
    if std::fs::rename(&footage.file, &target).is_err() {
        // The report folder may be on another disk than the work folder.
        std::fs::write(&target, &bytes).map_err(|e| failed(&video, e))?;
    }
    std::fs::write(out.join(&side_file), json).map_err(|e| failed(&side_file, e))?;
    std::fs::write(out.join(&captions), vtt).map_err(|e| failed(&captions, e))?;
    Ok(RecordingReport {
        video,
        side_file,
        captions,
        frames: footage.frames,
        seconds: seconds(footage.frames, fps),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_are_whole_milliseconds() {
        assert_eq!(timestamp(0, 30), "00:00:00.000");
        assert_eq!(timestamp(1, 30), "00:00:00.033");
        assert_eq!(timestamp(30 * 3_725 + 15, 30), "01:02:05.500");
        assert!((seconds(1, 30) - 0.033).abs() < 1e-9);
    }

    #[test]
    fn a_private_text_is_found_as_a_word() {
        let private = |text: &str| {
            [Private {
                what: "it",
                text: text.to_owned(),
            }]
        };
        for (text, word, found) in [
            ("open /home/al/x", "/home/al", true),
            ("open /home/alice/x", "/home/al", false),
            ("a crystal", "al", false),
            ("by Al.", "al", true),
            (r#"{"p":"C:\\Users\\al\\x"}"#, r"C:\Users\al", true),
            ("C:/Users/al", r"C:\Users\al", true),
            ("x/home/al", "/home/al", true),
        ] {
            assert_eq!(
                found_in(text, &private(word)).is_some(),
                found,
                "{word} in {text}"
            );
        }
    }

    #[test]
    fn generic_and_short_names_are_not_private() {
        let caller: BTreeMap<String, String> = [("HOME", "/home/al/"), ("USER", "al"), ("LOGNAME", "root")]
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect();
        let texts: Vec<String> = private_texts(&caller, Some("desk-7.lan\n"))
            .into_iter()
            .map(|p| p.text)
            .collect();
        assert_eq!(texts, ["/home/al", "desk-7.lan", "desk-7"]);
    }
}
