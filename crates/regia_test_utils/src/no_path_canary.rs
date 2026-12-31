// SPDX-License-Identifier: MPL-2.0
//! The no-path canary (ADR-16768): fails a test when an output names this machine.
//!
//! An output that is meant to be shared (a recording, a caption list, a system report) must not
//! hold the user's home folder, account name, host name, project path or any other absolute
//! path. [`Canary::from_env`] knows those values for the machine the test runs on, and
//! [`Canary::check`] looks for them, and for anything shaped like an absolute path, in text or
//! bytes. [`Canary::check_binary`] is the same for compressed files, where short patterns occur
//! by chance.
//!
//! It shares no code with the redaction in `regia_core::privacy`, so it also catches a hole in
//! that code. A failure names the kind of leak and where it is, never the value, so a test log
//! does not leak it either.
//!
//! ```
//! use regia_test_utils::no_path_canary::Canary;
//!
//! let canary = Canary::from_env();
//! canary.assert_clean("caption", "Save scenes/arena.scene.ron");
//! assert!(canary.check("caption", "Save /home/ann/arena.scene.ron").is_err());
//! ```

use std::path::Path;

use crate::temp::TempDir;

/// The shortest value looked for as a word of its own. A shorter one (`al`) is only looked for
/// right after a path separator.
const MIN_WORD_BYTES: usize = 3;

/// The shortest value [`Canary::check_binary`] looks for: a run this long does not turn up by
/// chance in a few megabytes of compressed data.
const MIN_BINARY_BYTES: usize = 6;

/// Account and host names that are ordinary words. They are only looked for right after a path
/// separator, so a test run by `root` or on `localhost` can still print those words.
const COMMON_WORDS: &[&str] = &[
    "admin",
    "administrator",
    "agent",
    "build",
    "builder",
    "ci",
    "desktop",
    "dev",
    "docker",
    "editor",
    "guest",
    "home",
    "host",
    "laptop",
    "linux",
    "local",
    "localhost",
    "mac",
    "nobody",
    "owner",
    "pc",
    "project",
    "regia",
    "root",
    "runner",
    "scene",
    "server",
    "system",
    "test",
    "tester",
    "user",
    "users",
    "windows",
];

/// Text only an absolute path has, whatever its case.
const PATH_SHAPES: &[&str] = &["/home/", "/users/", "\\users\\", "\\\\users\\\\", "%2fhome%2f"];

/// One value that must not appear.
#[derive(Clone, Debug)]
struct Value {
    /// What it is, for the failure message.
    label: String,
    /// Its lower-case spelling.
    lower: Vec<u8>,
    /// A whole path: found anywhere it is not the start of a longer folder name.
    path: bool,
    /// Only looked for right after a path separator.
    after_separator_only: bool,
}

/// What a check found. The message holds the label and the place, never the value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CanaryHit {
    /// What was checked, as the caller named it.
    pub what: String,
    /// Which value or path shape was found (`HOME`, `host name`, `path shape /home/`).
    pub label: String,
    /// Byte offset of the find.
    pub offset: usize,
}

impl std::fmt::Display for CanaryHit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} leaks {} at byte {} (the value is withheld)",
            self.what, self.label, self.offset
        )
    }
}

impl std::error::Error for CanaryHit {}

/// The values of this machine, and the search for them (see the module docs).
#[derive(Clone, Debug, Default)]
pub struct Canary {
    values: Vec<Value>,
}

impl Canary {
    /// A canary that knows no values: only path shapes are found.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The canary for this process: home folder, account name and host name, as far as the
    /// environment and the system tell them.
    #[must_use]
    pub fn from_env() -> Self {
        let mut canary = Self::new();
        for var in ["HOME", "USERPROFILE"] {
            if let Ok(home) = std::env::var(var) {
                canary = canary.with_path(var, Path::new(&home));
                if let Some(name) = Path::new(&home).file_name().and_then(|name| name.to_str()) {
                    canary = canary.with_value(&format!("the last folder of {var}"), name);
                }
            }
        }
        for var in ["USER", "USERNAME", "LOGNAME"] {
            if let Ok(name) = std::env::var(var) {
                canary = canary.with_value(var, &name);
            }
        }
        for name in host_names() {
            canary = canary.with_value("the host name", &name);
        }
        canary
    }

    /// Also looks for `value` as a whole word, in any ASCII case. A common word, or one under
    /// three bytes, is only looked for right after a path separator.
    #[must_use]
    pub fn with_value(mut self, label: &str, value: &str) -> Self {
        let lower = value.trim().to_ascii_lowercase();
        if !lower.is_empty() && !lower.contains(['/', '\\']) {
            self.push(Value {
                label: label.to_owned(),
                after_separator_only: lower.len() < MIN_WORD_BYTES || COMMON_WORDS.contains(&lower.as_str()),
                lower: lower.into_bytes(),
                path: false,
            });
        }
        self
    }

    /// Also looks for the folder `path`, with either separator, JSON-escaped and
    /// percent-encoded. A bare root (`/`, `C:\`) adds nothing.
    #[must_use]
    pub fn with_path(mut self, label: &str, path: &Path) -> Self {
        let text = path.to_string_lossy().to_ascii_lowercase();
        let text = text.strip_prefix(r"\\?\").unwrap_or(&text);
        let text = text.trim_end_matches(['/', '\\']).replace('\\', "/");
        if text.trim_start_matches('/').is_empty() || !text.contains('/') {
            return self;
        }
        for spelling in [
            text.clone(),
            text.replace('/', r"\"),
            text.replace('/', r"\\"),
            text.replace('/', r"\/"),
            text.replace('/', "%2f"),
            text.replace('/', "%5c"),
        ] {
            self.push(Value {
                label: label.to_owned(),
                lower: spelling.into_bytes(),
                path: true,
                after_separator_only: false,
            });
        }
        self
    }

    /// Also looks for the absolute path of the project at `root`. Its folder name alone is not a
    /// leak: apps show the project's name.
    #[must_use]
    pub fn with_project(self, root: &Path) -> Self {
        let canonical = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        self.with_path("the project path", root)
            .with_path("the project path", &canonical)
    }

    /// Also looks for a planted folder: its path, and its name, which nothing else can produce
    /// (see [`Self::plant`]).
    #[must_use]
    pub fn with_planted(self, dir: &TempDir) -> Self {
        let name = dir
            .path()
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        self.with_path("the planted folder's path", dir.path())
            .with_value("the planted folder's name", &name)
    }

    /// A temporary folder with a canary name. Put a project or a file in it, add it with
    /// [`Self::with_planted`], and any output that names it holds a real path.
    ///
    /// # Panics
    /// Panics when the folder cannot be created, like [`TempDir::new`].
    #[must_use]
    pub fn plant() -> TempDir {
        TempDir::new("no-path-canary")
    }

    fn push(&mut self, value: Value) {
        if !self.values.iter().any(|known| {
            known.lower == value.lower && known.after_separator_only == value.after_separator_only
        }) {
            self.values.push(value);
        }
    }

    /// Fails when `bytes` hold one of the values or anything shaped like an absolute path:
    /// `/home/`, `/Users/`, `\Users\`, a drive letter (`C:\`, `D:/`), or a separator followed by
    /// a value. Text is searched as UTF-8 and as UTF-16.
    pub fn check(&self, what: &str, bytes: impl AsRef<[u8]>) -> Result<(), CanaryHit> {
        let lower = bytes.as_ref().to_ascii_lowercase();
        self.check_values(what, &lower, 0)?;
        if let Some(offset) = drive_letter(&lower) {
            return Err(hit(what, "path shape C:\\", offset));
        }
        check_shapes(what, &lower)?;
        // UTF-16 text (either byte order) read as its low bytes. ASCII in UTF-8 has no zero
        // bytes, so ordinary text skips this.
        if lower.contains(&0) {
            for start in [0, 1] {
                let narrow: Vec<u8> = lower.iter().skip(start).step_by(2).copied().collect();
                self.check_values(what, &narrow, 0)?;
                check_shapes(what, &narrow)?;
            }
        }
        Ok(())
    }

    /// [`Self::check`] for compressed or binary files (a video). Values under six bytes and drive
    /// letters are left out, because they occur by chance.
    pub fn check_binary(&self, what: &str, bytes: impl AsRef<[u8]>) -> Result<(), CanaryHit> {
        let lower = bytes.as_ref().to_ascii_lowercase();
        self.check_values(what, &lower, MIN_BINARY_BYTES)?;
        check_shapes(what, &lower)
    }

    /// [`Self::check`], panicking on a find.
    ///
    /// # Panics
    /// Panics when the check fails.
    #[track_caller]
    pub fn assert_clean(&self, what: &str, bytes: impl AsRef<[u8]>) {
        if let Err(hit) = self.check(what, bytes) {
            panic!("no-path canary: {hit}");
        }
    }

    fn check_values(&self, what: &str, lower: &[u8], min_bytes: usize) -> Result<(), CanaryHit> {
        for value in &self.values {
            if value.lower.len() < min_bytes {
                continue;
            }
            for offset in finds(lower, &value.lower) {
                let before = offset.checked_sub(1).map(|at| lower[at]);
                let after = lower.get(offset + value.lower.len()).copied();
                let separated = before.is_some_and(|b| b == b'/' || b == b'\\');
                let found = !after.is_some_and(is_word)
                    && if value.after_separator_only {
                        separated
                    } else {
                        value.path || !before.is_some_and(is_word)
                    };
                if found {
                    return Err(hit(what, &value.label, offset));
                }
            }
        }
        Ok(())
    }
}

fn hit(what: &str, label: &str, offset: usize) -> CanaryHit {
    CanaryHit {
        what: what.to_owned(),
        label: label.to_owned(),
        offset,
    }
}

fn check_shapes(what: &str, lower: &[u8]) -> Result<(), CanaryHit> {
    for shape in PATH_SHAPES {
        if let Some(offset) = finds(lower, shape.as_bytes()).next() {
            return Err(hit(what, &format!("path shape {shape}"), offset));
        }
    }
    Ok(())
}

/// Where a drive letter with a separator (`c:\`, `d:/`) starts, not counting the end of a longer
/// word (`https://`).
fn drive_letter(lower: &[u8]) -> Option<usize> {
    lower.windows(3).enumerate().find_map(|(at, w)| {
        let starts = at == 0 || !is_word(lower[at - 1]);
        (starts && w[0].is_ascii_lowercase() && w[1] == b':' && matches!(w[2], b'/' | b'\\')).then_some(at)
    })
}

/// Every offset of `needle` in `hay`. An empty needle has none.
fn finds<'a>(hay: &'a [u8], needle: &'a [u8]) -> impl Iterator<Item = usize> + 'a {
    let first = needle.first().copied();
    hay.iter()
        .enumerate()
        .filter_map(move |(at, byte)| (Some(*byte) == first && hay[at..].starts_with(needle)).then_some(at))
}

/// Whether `b` continues a word: a letter, a digit, `_`, or a byte of a non-ASCII character.
fn is_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80
}

/// The names this machine goes by, as far as the environment and the system files tell them,
/// with the part before the first dot as well.
fn host_names() -> Vec<String> {
    let mut names: Vec<String> = ["HOSTNAME", "COMPUTERNAME"]
        .iter()
        .filter_map(|var| std::env::var(var).ok())
        .chain(
            ["/proc/sys/kernel/hostname", "/etc/hostname"]
                .iter()
                .filter_map(|file| std::fs::read_to_string(file).ok()),
        )
        // macOS, Windows and BSD without the variable; the command exists on all of them.
        .chain(
            std::process::Command::new("hostname")
                .output()
                .ok()
                .map(|output| String::from_utf8_lossy(&output.stdout).into_owned()),
        )
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty())
        .collect();
    let short: Vec<String> = names
        .iter()
        .filter_map(|name| name.split_once('.').map(|(short, _)| short.to_owned()))
        .collect();
    names.extend(short);
    names.sort();
    names.dedup();
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    fn label(canary: &Canary, text: impl AsRef<[u8]>) -> Option<String> {
        canary.check("text", text).err().map(|hit| hit.label)
    }

    #[test]
    fn clean_text_passes() {
        let canary = Canary::from_env()
            .with_value("USER", "annabel")
            .with_path("HOME", Path::new("/data/people/annabel"));
        for text in [
            "",
            "Save scenes/arena.scene.ron",
            "https://example.com/docs?a=1",
            "ratio 16:9, 3/4 done",
            "[path] and [user]",
            "the annabelle rose",
        ] {
            canary.assert_clean("text", text);
        }
    }

    #[test]
    fn every_path_shape_is_found() {
        let canary = Canary::new();
        for text in [
            "open /home/x/y",
            "open /Users/x/y",
            r"open \Users\x",
            r#""C:\\Users\\x""#,
            r"C:\work",
            "at d:/work",
            "%2Fhome%2Fx",
        ] {
            assert!(label(&canary, text).is_some(), "{text}");
        }
    }

    #[test]
    fn values_are_found_as_whole_words_in_any_case() {
        let canary = Canary::new().with_value("USER", "annabel");
        for text in ["by Annabel.", "/mnt/annabel/x", "annabel", "annabel@box"] {
            assert_eq!(label(&canary, text).as_deref(), Some("USER"), "{text}");
        }
    }

    #[test]
    fn a_common_or_short_name_is_found_only_after_a_separator() {
        for name in ["root", "al"] {
            let canary = Canary::new().with_value("USER", name);
            assert_eq!(label(&canary, format!("the {name} node")), None);
            assert_eq!(label(&canary, format!("/{name}/x")).as_deref(), Some("USER"));
            assert_eq!(label(&canary, format!("\\{name}")).as_deref(), Some("USER"));
        }
    }

    #[test]
    fn a_path_is_found_in_every_spelling() {
        let canary = Canary::new().with_path("HOME", Path::new("/data/people/annabel"));
        for text in [
            "/data/people/annabel/x",
            r"\data\people\annabel",
            r"\\data\\people\\annabel\\x",
            r"\/data\/people\/annabel",
            "file:%2Fdata%2Fpeople%2Fannabel",
            "/DATA/people/Annabel",
        ] {
            assert_eq!(label(&canary, text).as_deref(), Some("HOME"), "{text}");
        }
        assert_eq!(label(&canary, "/data/people/annabelle"), None);
        assert_eq!(
            label(&Canary::new().with_path("HOME", Path::new("/")), "a / b"),
            None
        );
    }

    #[test]
    fn utf16_text_is_read() {
        let canary = Canary::new().with_value("USER", "annabel");
        for big_endian in [false, true] {
            let wide = |text: &str| -> Vec<u8> {
                text.encode_utf16()
                    .flat_map(|unit| {
                        if big_endian {
                            unit.to_be_bytes()
                        } else {
                            unit.to_le_bytes()
                        }
                    })
                    .collect()
            };
            assert_eq!(label(&canary, wide("by Annabel")).as_deref(), Some("USER"));
            assert!(label(&canary, wide("/home/x")).is_some());
            assert_eq!(label(&canary, wide("nothing")), None);
        }
    }

    #[test]
    fn binary_check_skips_what_occurs_by_chance() {
        let canary = Canary::new()
            .with_value("USER", "ann")
            .with_value("host", "annabel");
        assert_eq!(canary.check_binary("video", b"\x00ann\x01c:\\\x02"), Ok(()));
        assert!(canary.check_binary("video", b"\x00annabel\x01").is_err());
        assert!(canary.check_binary("video", b"\x00/home/x").is_err());
    }

    #[test]
    fn this_machine_and_a_planted_project_are_found() {
        let planted = Canary::plant();
        let canary = Canary::from_env()
            .with_planted(&planted)
            .with_project(planted.path());
        let file = planted.path().join("scenes").join("arena.scene.ron");
        assert!(label(&canary, file.to_string_lossy().as_bytes()).is_some());
        let name = planted
            .path()
            .file_name()
            .expect("a file name")
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            label(&canary, format!("in {name}")).as_deref(),
            Some("the planted folder's name")
        );
        for var in ["HOME", "USERPROFILE"] {
            if let Ok(home) = std::env::var(var)
                && Path::new(&home).components().count() > 2
            {
                assert!(label(&canary, format!("{home}/x")).is_some(), "{var}");
            }
        }
    }

    #[test]
    fn a_failure_withholds_the_value() {
        let canary = Canary::new().with_value("USER", "annabel");
        let hit = canary
            .check("caption", "by annabel")
            .expect_err("the user name is a hit");
        let message = hit.to_string();
        assert!(!message.contains("annabel"), "{message}");
        assert!(
            message.contains("caption") && message.contains("USER"),
            "{message}"
        );
    }

    #[test]
    #[should_panic(expected = "no-path canary: caption leaks")]
    fn assert_clean_panics_on_a_find() {
        Canary::new().assert_clean("caption", "/home/ann");
    }
}
