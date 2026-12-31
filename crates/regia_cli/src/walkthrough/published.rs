// SPDX-License-Identifier: MPL-2.0
//! The manifest of published tutorials: the pages as they were published, the release each was made
//! with, and its recording (`docs/specs/143-getting-started.md` § 6, `book/agents/walkthrough.md`).
//!
//! The manifest and everything it names lie in one folder, so the folder can be copied to where the
//! next release is tested.

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::compare::DEFAULT_LIMIT;
use super::footage::{RECORDING_KIND, RECORDING_SCHEMA};
use super::record::{DEFAULT_WORDS_PER_MINUTE, READING_SPEEDS, Region, Take};
use super::tutorial::{Tutorial, parse_tutorial};
use super::{Misuse, record};

/// Version of the manifest.
pub const PUBLISHED_SCHEMA: u32 = 1;
/// The manifest's `kind`.
pub const PUBLISHED_KIND: &str = "regia_published_tutorials";
/// Longest tutorial id: it is part of file names.
const ID_CHARS: usize = 64;

/// The release a tutorial was published with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceRelease {
    /// Its version.
    pub version: String,
    /// The commit it was built from, when it is known.
    #[serde(default)]
    pub commit: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ManifestFile {
    #[serde(rename = "schema")]
    _schema: u32,
    #[serde(rename = "kind")]
    _kind: String,
    #[serde(default)]
    picture_limit: Option<f64>,
    tutorials: Vec<Entry>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    id: String,
    page: String,
    release: SourceRelease,
    #[serde(default)]
    recording: Option<String>,
    #[serde(default)]
    side_file: Option<String>,
}

/// What a rerun reads of a recording's side file.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Recording {
    tutorial: String,
    release: SourceRelease,
    /// Frames per second.
    pub fps: u32,
    /// Picture width in pixels.
    pub width: u32,
    /// Picture height in pixels.
    pub height: u32,
    /// Captions and pressed keys are in the picture.
    pub overlay: bool,
    complete: bool,
    #[serde(default)]
    retake: Option<String>,
    #[serde(default)]
    words_per_minute: Option<u32>,
    /// The steps, in page order.
    pub steps: Vec<RecordedStep>,
}

/// One step of a published recording.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct RecordedStep {
    /// The id written in the page.
    pub id: String,
    /// The video shows it.
    pub filmed: bool,
    /// Its first frame.
    pub start_frame: u64,
    /// The frame after its last one.
    pub end_frame: u64,
    /// The control it highlighted last.
    #[serde(default)]
    pub highlight: Option<Region>,
}

impl Recording {
    /// The take that films a page as this recording was filmed.
    ///
    /// # Errors
    ///
    /// The side file names a picture the recorder does not make.
    pub fn take(&self) -> Result<Take, String> {
        let preset = record::PRESET_SIZES
            .iter()
            .find(|(_, size)| *size == (self.width, self.height))
            .map(|(name, _)| *name)
            .ok_or_else(|| format!("no recording has {} x {} pixels", self.width, self.height))?;
        let words_per_minute = self.words_per_minute.unwrap_or(DEFAULT_WORDS_PER_MINUTE);
        if !(1..=60).contains(&self.fps) || !READING_SPEEDS.contains(&words_per_minute) {
            return Err(format!(
                "no recording has {} frames per second and {words_per_minute} words per minute",
                self.fps
            ));
        }
        Ok(Take {
            preset,
            fps: self.fps,
            words_per_minute,
            overlay: self.overlay,
            retake: None,
        })
    }
}

/// The recording a tutorial was published with.
#[derive(Debug, Clone, PartialEq)]
pub struct Film {
    /// The video.
    pub video: PathBuf,
    /// How it was filmed.
    pub take: Take,
    /// What its side file says.
    pub side: Recording,
}

/// One published tutorial.
#[derive(Debug, Clone, PartialEq)]
pub struct Published {
    /// Its name in the manifest.
    pub id: String,
    /// The page, relative to the manifest's folder.
    pub page: String,
    /// The release it was published with.
    pub release: SourceRelease,
    /// The page's steps, or why this release's reader refuses the page.
    pub tutorial: Result<Tutorial, String>,
    /// Its recording, when it was published with one.
    pub film: Option<Film>,
}

/// A manifest with what it names.
#[derive(Debug, Clone, PartialEq)]
pub struct Manifest {
    /// The share of a region's cells that may differ.
    pub picture_limit: f64,
    /// The tutorials, in the manifest's order.
    pub tutorials: Vec<Published>,
}

/// `name` in `folder`: a file inside it, also after links are followed.
fn file_in(folder: &Path, name: &str) -> Result<PathBuf, String> {
    let relative = Path::new(name);
    let plain = relative.components().all(|c| matches!(c, Component::Normal(_)));
    if name.is_empty() || name.contains('\\') || !plain {
        return Err(format!(
            "`{name}` is not a path inside the manifest's folder, with `/` between its parts"
        ));
    }
    let path = std::fs::canonicalize(folder.join(relative)).map_err(|e| format!("{name}: {e}"))?;
    let root = std::fs::canonicalize(folder).map_err(|e| format!("{}: {e}", folder.display()))?;
    if !path.starts_with(&root) {
        return Err(format!("`{name}` leads out of the manifest's folder"));
    }
    if !path.is_file() {
        return Err(format!("{name} is not a file"));
    }
    Ok(path)
}

/// Reads JSON whose `schema` and `kind` are the given ones.
fn read_json<T: serde::de::DeserializeOwned>(path: &Path, kind: &str, schema: u32) -> Result<T, String> {
    let named = |e: String| format!("{}: {e}", path.display());
    let text = std::fs::read_to_string(path).map_err(|e| named(e.to_string()))?;
    let value: Value = serde_json::from_str(&text).map_err(|e| named(e.to_string()))?;
    if value["kind"] != kind {
        return Err(named(format!("not a `{kind}` file")));
    }
    if value["schema"] != schema {
        return Err(named(format!(
            "schema {}, and this release reads schema {schema}",
            value["schema"]
        )));
    }
    serde_json::from_value(value).map_err(|e| named(e.to_string()))
}

impl Entry {
    fn film(&self, folder: &Path) -> Result<Option<Film>, String> {
        let (video, side_file) = match (&self.recording, &self.side_file) {
            (None, None) => return Ok(None),
            (Some(video), Some(side_file)) => (video, side_file),
            _ => return Err("`recording` and `side_file` go together".to_owned()),
        };
        let side: Recording = read_json(&file_in(folder, side_file)?, RECORDING_KIND, RECORDING_SCHEMA)?;
        if side.tutorial != self.id {
            return Err(format!("{side_file} is of tutorial `{}`", side.tutorial));
        }
        if side.release != self.release {
            return Err(format!(
                "{side_file} was recorded on release {}",
                side.release.version
            ));
        }
        if !side.complete || side.retake.is_some() {
            return Err(format!("{side_file} is not of a recording of the whole tutorial"));
        }
        Ok(Some(Film {
            video: file_in(folder, video)?,
            take: side.take().map_err(|e| format!("{side_file}: {e}"))?,
            side,
        }))
    }

    fn load(self, folder: &Path) -> Result<Published, String> {
        let page = file_in(folder, &self.page)?;
        let text = std::fs::read_to_string(&page).map_err(|e| format!("{}: {e}", self.page))?;
        // A page the present reader refuses is an outdated page, not a wrong manifest.
        let tutorial = parse_tutorial(&self.id, &self.page, &text)
            .map_err(|Misuse(problem)| problem)
            .and_then(|found| found.ok_or_else(|| format!("{} has no steps", self.page)));
        let film = self.film(folder)?;
        if let (Ok(tutorial), Some(film)) = (&tutorial, &film) {
            let steps = &tutorial.content.steps;
            if let Some(other) = film
                .side
                .steps
                .iter()
                .find(|s| steps.iter().all(|p| p.id != s.id))
            {
                return Err(format!(
                    "the recording has step `{}`, which {} does not have: it is of another page",
                    other.id, self.page
                ));
            }
        }
        Ok(Published {
            film,
            tutorial,
            id: self.id,
            page: self.page,
            release: self.release,
        })
    }
}

/// Reads the manifest at `path` and every file it names, or only what the `wanted` tutorials need.
///
/// # Errors
///
/// [`Misuse`]: the manifest or a side file is not well formed, names a file that is not there or lies
/// outside its folder, or has no tutorial of a wanted name. Nothing has been run then.
pub fn load(path: &Path, wanted: &[String]) -> Result<Manifest, Misuse> {
    let refuse = |problem: String| Misuse(format!("{}: {problem}", path.display()));
    let file: ManifestFile = read_json(path, PUBLISHED_KIND, PUBLISHED_SCHEMA).map_err(Misuse)?;
    let picture_limit = file.picture_limit.unwrap_or(DEFAULT_LIMIT);
    if !(0.0..1.0).contains(&picture_limit) {
        return Err(refuse(
            "`picture_limit` is a share: 0 or more and below 1".to_owned(),
        ));
    }
    if file.tutorials.is_empty() {
        return Err(refuse("no tutorials in it".to_owned()));
    }
    let mut known = BTreeSet::new();
    for entry in &file.tutorials {
        let plain = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
        if entry.id.is_empty() || entry.id.len() > ID_CHARS || !entry.id.chars().all(plain) {
            return Err(refuse(format!(
                "id `{}`: use 1 to {ID_CHARS} of the characters a-z, A-Z, 0-9, `-` and `_`",
                entry.id
            )));
        }
        // Two ids that differ in case alone would share their files on some systems.
        if !known.insert(entry.id.to_ascii_lowercase()) {
            return Err(refuse(format!("two tutorials are called `{}`", entry.id)));
        }
    }
    if let Some(name) = wanted
        .iter()
        .find(|name| file.tutorials.iter().all(|entry| entry.id != **name))
    {
        let ids: Vec<&str> = file.tutorials.iter().map(|entry| entry.id.as_str()).collect();
        return Err(refuse(format!(
            "no tutorial `{name}` in it (tutorials: {})",
            ids.join(", ")
        )));
    }
    let folder = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let tutorials = file
        .tutorials
        .into_iter()
        .filter(|entry| wanted.is_empty() || wanted.contains(&entry.id))
        .map(|entry| {
            let id = entry.id.clone();
            entry
                .load(folder)
                .map_err(|e| refuse(format!("tutorial `{id}`: {e}")))
        })
        .collect::<Result<_, _>>()?;
    Ok(Manifest {
        picture_limit,
        tutorials,
    })
}
