// SPDX-License-Identifier: MPL-2.0
//! On-screen redaction while recording (ADR-16768).
//!
//! [`Scrubber::scrub`] makes one string fit to be filmed: paths under the project become
//! project-relative, keys, tokens and e-mail addresses are hidden by `regia_core::privacy`, any
//! other absolute path becomes `[path]`, and the account and host names become `[user]` and
//! `[host]`.
//!
//! [`Scrubber::scrub_painted`] applies it to every text the app painted this frame, whichever
//! panel drew it, by laying the changed text out again in the same format. Text it cannot reach
//! that way (a layer no area owns, or anything drawn after the presenter) is caught by
//! [`RecordGuard`], which looks at the finished frame and blanks it: hiding too much is safe,
//! showing a path is not.

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};

use egui::epaint::text::{ByteRange, ByteRangeExt as _, LayoutJob};
use egui::epaint::{ClippedShape, TextShape};
use egui::layers::ShapeIdx;
use egui::{Context, Galley, LayerId, Shape};
use regia_core::privacy;

use crate::Shared;

/// What stands for an absolute path outside the project.
const PATH_MARK: &str = "[path]";
/// What stands for the project folder itself.
const PROJECT_MARK: &str = "[project]";
/// What stands for the host name.
const HOST_MARK: &str = "[host]";
/// The shortest account or host name hidden as a word of its own.
const MIN_NAME_CHARS: usize = 3;
/// Strings remembered. An app shows a few hundred; a scrolling log must not grow this.
const CACHE_LEN: usize = 4096;
/// Host names that say nothing about a machine, and the words of the marks themselves.
const PLAIN_WORDS: &[&str] = &[
    "desktop",
    "host",
    "laptop",
    "linux",
    "localhost",
    "mac",
    "path",
    "project",
    "server",
    "user",
    "windows",
];

/// Makes text fit to be filmed (see the module docs).
pub(crate) struct Scrubber {
    /// Spellings of the project folder, lower case, longest first.
    project: Vec<String>,
    /// Words to hide, with their marks.
    names: Vec<(String, &'static str)>,
    /// Texts, lower case, that must not be left after redaction.
    refused: Vec<String>,
    cache: Mutex<Cache>,
}

#[derive(Default)]
struct Cache {
    /// Secrets registered when the entries were made; a new one makes them stale.
    secrets: Vec<String>,
    /// The redacted text, or `None` when the text is fine as it is.
    known: HashMap<String, Option<Arc<str>>>,
}

impl Scrubber {
    /// The redaction for a recording in the project at `root`.
    pub(crate) fn for_project(root: &Path) -> Self {
        let mut names: Vec<(String, &'static str)> = privacy::account_names()
            .iter()
            .map(|name| (name.clone(), privacy::REDACTED_USER))
            .collect();
        names.extend(host_names().iter().map(|name| (name.clone(), HOST_MARK)));
        Self::new(root, names)
    }

    fn new(root: &Path, names: Vec<(String, &'static str)>) -> Self {
        let mut project = Vec::new();
        let canonical = root.canonicalize().ok();
        for root in [Some(root), canonical.as_deref()].into_iter().flatten() {
            let text = root.to_string_lossy();
            let text = text.strip_prefix(r"\\?\").unwrap_or(&text);
            if !root.is_absolute() && !text.starts_with('/') {
                continue;
            }
            // Apps also print a project in the home folder as `~/...`.
            for spelling in [Cow::Borrowed(text), privacy::scrub_home(text)] {
                project.extend(
                    privacy::home_spellings(&spelling)
                        .into_iter()
                        .map(|spelling| spelling.to_ascii_lowercase()),
                );
            }
        }
        // A project that is the home folder itself leaves a bare `~`, which is not a path.
        project.retain(|spelling| spelling.len() > 2);
        project.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        project.dedup();
        let names = names
            .into_iter()
            .filter(|(name, _)| {
                name.chars().count() >= MIN_NAME_CHARS
                    && !PLAIN_WORDS.contains(&name.to_ascii_lowercase().as_str())
            })
            .map(|(name, mark)| (name.to_ascii_lowercase(), mark))
            .collect();
        Self {
            project,
            names,
            refused: Vec::new(),
            cache: Mutex::default(),
        }
    }

    /// The same redaction, with texts [`Self::leaks`] looks for.
    pub(crate) fn refusing(mut self, terms: &[String]) -> Self {
        self.refused = terms
            .iter()
            .filter(|term| !term.trim().is_empty())
            .map(|term| term.to_ascii_lowercase())
            .collect();
        self
    }

    /// Whether a text of a finished, redacted frame has one of the refused texts in it.
    pub(crate) fn leaks(&self, shapes: &[ClippedShape]) -> bool {
        if self.refused.is_empty() {
            return false;
        }
        let mut found = false;
        for clipped in shapes {
            for_each_text(&clipped.shape, &mut |text| {
                found = found || self.is_refused(text.galley.text());
            });
        }
        found
    }

    /// Whether a refused text stands in `text` as a whole word or path.
    fn is_refused(&self, text: &str) -> bool {
        self.refused.iter().any(|term| hide_word(text, term, "") != text)
    }

    /// `text` as it may be filmed; borrowed when nothing had to change.
    pub(crate) fn scrub<'a>(&self, text: &'a str) -> Cow<'a, str> {
        if !text.contains(|c: char| c.is_alphanumeric()) {
            return Cow::Borrowed(text);
        }
        let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
        let known = cache.known.get(text).cloned();
        let clean = known.unwrap_or_else(|| {
            let scrubbed = self.scrub_uncached(text);
            let clean = (scrubbed != text).then(|| Arc::from(scrubbed));
            if cache.known.len() >= CACHE_LEN {
                cache.known.clear();
            }
            cache.known.insert(text.to_owned(), clean.clone());
            clean
        });
        clean.map_or(Cow::Borrowed(text), |clean| Cow::Owned(clean.to_string()))
    }

    /// Forgets the cached answers when a secret was registered since they were made.
    fn refresh(&self) {
        let secrets = privacy::registered_secrets();
        let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
        if cache.secrets != secrets {
            cache.known.clear();
            cache.secrets = secrets;
        }
    }

    fn scrub_uncached(&self, text: &str) -> String {
        let mut out = text.to_owned();
        // The project first: the later steps would hide the start of its path.
        for root in &self.project {
            out = relative_to(&out, root);
        }
        out = privacy::scrub_log(&out);
        out = hide_paths(&out);
        for (name, mark) in &self.names {
            out = hide_word(&out, name, mark);
        }
        out
    }

    /// Redacts every text painted so far in this frame, in every layer egui lists.
    pub(crate) fn scrub_painted(&self, ctx: &Context) {
        self.refresh();
        let mut layers: Vec<LayerId> = ctx.memory(|memory| memory.layer_ids().collect());
        for layer in [LayerId::background(), LayerId::debug()] {
            if !layers.contains(&layer) {
                layers.push(layer);
            }
        }
        // Found under one lock, laid out without it, and written back under it again: the font
        // system is behind the same lock.
        let mut found: Vec<(LayerId, ShapeIdx, Vec<Arc<Galley>>)> = Vec::new();
        ctx.graphics(|graphics| {
            for layer in &layers {
                let Some(list) = graphics.get(*layer) else {
                    continue;
                };
                for (at, clipped) in list.all_entries().enumerate() {
                    let mut dirty = Vec::new();
                    for_each_text(&clipped.shape, &mut |text| {
                        if matches!(self.scrub(text.galley.text()), Cow::Owned(_)) {
                            dirty.push(Arc::clone(&text.galley));
                        }
                    });
                    if !dirty.is_empty() {
                        found.push((*layer, ShapeIdx(at), dirty));
                    }
                }
            }
        });
        for (layer, at, dirty) in found {
            let clean: Vec<Arc<Galley>> = dirty
                .iter()
                .map(|galley| {
                    let job = with_text(&galley.job, self.scrub(galley.text()).into_owned());
                    ctx.fonts_mut(|fonts| fonts.layout_job(job))
                })
                .collect();
            ctx.graphics_mut(|graphics| {
                if let Some(list) = graphics.get_mut(layer) {
                    list.mutate_shape(at, |clipped: &mut ClippedShape| {
                        for_each_text_mut(&mut clipped.shape, &mut |shape| {
                            if let Shape::Text(text) = shape
                                && let Some(n) = dirty.iter().position(|old| Arc::ptr_eq(old, &text.galley))
                            {
                                text.galley = Arc::clone(&clean[n]);
                            }
                        });
                    });
                }
            });
        }
    }

    /// Blanks every text of a finished frame that still needs redaction.
    fn blank_rest(&self, shapes: &mut [ClippedShape]) {
        self.refresh();
        for clipped in shapes {
            for_each_text_mut(&mut clipped.shape, &mut |shape| {
                if let Shape::Text(text) = shape
                    && matches!(self.scrub(text.galley.text()), Cow::Owned(_))
                {
                    *shape = Shape::Noop;
                }
            });
        }
    }
}

/// `job` with other text, in the format its text began with.
fn with_text(job: &LayoutJob, text: String) -> LayoutJob {
    let mut job = job.clone();
    job.sections.truncate(1);
    if let Some(section) = job.sections.first_mut() {
        section.byte_range = ByteRange::full(&text);
    }
    job.text = text;
    job
}

fn for_each_text(shape: &Shape, see: &mut dyn FnMut(&TextShape)) {
    match shape {
        Shape::Text(text) => see(text),
        Shape::Vec(shapes) => shapes.iter().for_each(|shape| for_each_text(shape, see)),
        _ => {}
    }
}

/// Calls `change` with each shape that is a text.
fn for_each_text_mut(shape: &mut Shape, change: &mut dyn FnMut(&mut Shape)) {
    match shape {
        Shape::Text(_) => change(shape),
        Shape::Vec(shapes) => shapes
            .iter_mut()
            .for_each(|shape| for_each_text_mut(shape, change)),
        _ => {}
    }
}

/// The last look at a frame before egui hands it to the renderer (see the module docs). Holds
/// the presenter weakly, so an app's context does not keep it alive.
pub(crate) struct RecordGuard(pub(crate) Weak<Shared>);

impl egui::Plugin for RecordGuard {
    fn debug_name(&self) -> &'static str {
        "regia_presenter.record_guard"
    }

    fn output_hook(&mut self, _ctx: &Context, output: &mut egui::FullOutput) {
        let Some(shared) = self.0.upgrade() else {
            return;
        };
        let Some(scrubber) = shared.scrubber() else {
            return;
        };
        scrubber.blank_rest(&mut output.shapes);
        if scrubber.leaks(&output.shapes) {
            let mut recording = shared.recording.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(recorder) = recording.as_mut() {
                recorder.refuse_private();
            }
        }
    }
}

/// `text` with the folder `root` (lower case) taken off the paths under it, and a mark where it
/// stands alone.
fn relative_to(text: &str, root: &str) -> String {
    // ASCII lower-casing keeps every byte offset.
    let lower = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    let mut from = 0;
    while let Some(at) = lower.get(from..).and_then(|rest| rest.find(root)) {
        let start = from + at;
        let end = start + root.len();
        from = end;
        let before = text[..start].chars().next_back();
        let rest = &text[end..];
        if before.is_some_and(is_folder_char) || rest.starts_with(is_folder_char) {
            continue;
        }
        let below = separator_len(rest);
        out.push_str(&text[copied..start]);
        if below == 0 || !rest[below..].starts_with(is_folder_char) {
            out.push_str(PROJECT_MARK);
            copied = end;
        } else {
            copied = end + below;
        }
    }
    out.push_str(&text[copied..]);
    out
}

/// Bytes of the path separator `rest` starts with, in any spelling: `/`, `\`, `\\`, `\/`, `%2F`,
/// `%5C`.
fn separator_len(rest: &str) -> usize {
    let encoded = rest
        .get(..3)
        .is_some_and(|s| s.eq_ignore_ascii_case("%2f") || s.eq_ignore_ascii_case("%5c"));
    if encoded {
        return 3;
    }
    rest.bytes().take_while(|b| matches!(b, b'/' | b'\\')).count()
}

/// Whether `c` can be part of a folder name that continues a word: `game` in `game2`.
fn is_folder_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '~' | '$')
}

/// `text` with every absolute path replaced by [`PATH_MARK`]: `/a/b`, `~/a`, `C:\a`, `\\host\a`,
/// `file://...`, and percent-encoded ones. A single `/word` stays (it reads as a command), and
/// so do web addresses and relative paths.
fn hide_paths(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut before: Option<char> = None;
    let mut at = 0;
    while let Some(c) = text[at..].chars().next() {
        let starts = !before.is_some_and(|b| is_folder_char(b) || matches!(b, '/' | '\\' | ']' | '%'));
        let web = before == Some(':') && text[at..].starts_with("//");
        if starts
            && !web
            && let Some(len) = path_len(&text[at..])
        {
            out.push_str(PATH_MARK);
            at += len;
            before = Some(']');
        } else {
            out.push(c);
            at += c.len_utf8();
            before = Some(c);
        }
    }
    out
}

/// Bytes of the absolute path `text` starts with, if it starts with one.
fn path_len(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let encoded = separator_len(text) == 3;
    // Where the path's names begin, and whether one name is enough to call it a path.
    let (names, one_is_enough) = if text
        .get(..7)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("file://"))
    {
        (7, true)
    } else if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'/' | b'\\')
    {
        (3, true)
    } else if bytes[0] == b'~' && separator_len(&text[1..]) > 0 {
        (1 + separator_len(&text[1..]), true)
    } else {
        let lead = separator_len(text);
        if lead == 0 {
            return None;
        }
        (lead, text.starts_with(r"\\"))
    };
    let mut end = names + run_len(&text[names..]);
    // A folder name with a space in it: the path goes on when the next word has a separator and
    // the last name does not already look like a file.
    while !encoded
        && text[end..].starts_with(' ')
        && !last_name(&text[..end]).contains('.')
        && !text[..end].ends_with([',', ';', ')', ':', '!', '?'])
    {
        let next = &text[end + 1..];
        let len = run_len(next);
        let continues = next.starts_with(|c: char| c.is_alphanumeric())
            && next[..len].contains(['/', '\\'])
            && !next[..len].contains("://");
        if !continues {
            break;
        }
        end += 1 + len;
    }
    let path = &text[..end];
    let path = if path.contains('[') {
        path.trim_end_matches(['.', ',', ';', '!', '?', ')'])
    } else {
        path.trim_end_matches(['.', ',', ';', '!', '?', ')', ']', '}'])
    };
    let below = path.get(names..).unwrap_or_default();
    let deep = below.contains(['/', '\\']) || (encoded && below.contains('%'));
    let named = below.starts_with(|c: char| is_folder_char(c) || c == '[' || c == '/');
    (named && (one_is_enough || deep)).then_some(path.len())
}

/// Bytes up to where an unquoted path must end: a space, a quote, a colon, or a character no
/// folder name has.
fn run_len(text: &str) -> usize {
    text.find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '`' | '<' | '>' | '|' | '*' | ':'))
        .unwrap_or(text.len())
}

fn last_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

/// `text` with `name` (lower case) replaced by `mark` where it stands as a whole word, in any
/// ASCII case.
fn hide_word(text: &str, name: &str, mark: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    let mut out = String::with_capacity(text.len());
    let (mut copied, mut from) = (0, 0);
    while let Some(at) = lower.get(from..).and_then(|rest| rest.find(name)) {
        let start = from + at;
        let end = start + name.len();
        from = end;
        let inside = text[..start].ends_with(is_word) || text[end..].starts_with(is_word);
        if !inside {
            out.push_str(&text[copied..start]);
            out.push_str(mark);
            copied = end;
        }
    }
    out.push_str(&text[copied..]);
    out
}

/// This machine's names, read once: the environment and the system files, or the `hostname`
/// command where neither has it. With the part before the first dot as well.
fn host_names() -> &'static [String] {
    static NAMES: OnceLock<Vec<String>> = OnceLock::new();
    NAMES.get_or_init(|| {
        let mut names: Vec<String> = ["HOSTNAME", "COMPUTERNAME"]
            .iter()
            .filter_map(|var| std::env::var(var).ok())
            .chain(
                ["/proc/sys/kernel/hostname", "/etc/hostname"]
                    .iter()
                    .filter_map(|file| std::fs::read_to_string(file).ok()),
            )
            .collect();
        if names.iter().all(|name| name.trim().is_empty())
            && let Ok(output) = regia_core::program::command("hostname").output()
        {
            names.push(String::from_utf8_lossy(&output.stdout).into_owned());
        }
        let mut names: Vec<String> = names
            .iter()
            .map(|name| name.trim())
            .flat_map(|name| [name, name.split('.').next().unwrap_or(name)])
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .collect();
        names.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        names.dedup();
        names
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scrubber() -> Scrubber {
        Scrubber::new(
            Path::new("/data/work/arena"),
            vec![
                ("annabel".into(), privacy::REDACTED_USER),
                ("Forge-7".into(), HOST_MARK),
                ("user".into(), privacy::REDACTED_USER),
            ],
        )
    }

    #[test]
    fn project_paths_become_relative() {
        let scrubber = scrubber();
        for (text, want) in [
            (
                "Save /data/work/arena/scenes/a.scene.ron",
                "Save scenes/a.scene.ron",
            ),
            (r"\data\work\arena\scenes\a.ron", r"scenes\a.ron"),
            (r#""\\data\\work\\arena\\a.ron""#, r#""a.ron""#),
            ("Project: /data/work/arena", "Project: [project]"),
            ("in /data/work/arena/.", "in ."),
            ("/data/work/arena, /data/work/arena/b.png", "[project], b.png"),
            // Another folder that only starts the same.
            ("/data/work/arena2/a.ron", "[path]"),
        ] {
            assert_eq!(scrubber.scrub(text), want, "{text}");
        }
    }

    #[test]
    fn other_absolute_paths_are_hidden() {
        let scrubber = scrubber();
        for (text, want) in [
            ("cache at /var/cache/x/y.bin", "cache at [path]"),
            ("/srv/build/a.rs:12:3: error", "[path]:12:3: error"),
            (r"C:\Games\arena.exe is running", "[path] is running"),
            ("path=D:/work/x", "path=[path]"),
            (r"\\nas\share\x.png", "[path]"),
            ("file:///srv/x.png", "[path]"),
            ("~/notes/todo.txt", "[path]"),
            ("(see /opt/tool/readme.md).", "(see [path])."),
            ("/mnt/My Games/arena/a.ron loaded", "[path] loaded"),
            ("box:/srv/x/y", "box:[path]"),
            ("%2Fsrv%2Fx%2Fy", "[path]"),
        ] {
            assert_eq!(scrubber.scrub(text), want, "{text}");
        }
    }

    #[test]
    fn ordinary_text_is_borrowed_unchanged() {
        let scrubber = scrubber();
        for text in [
            "",
            "Save scenes/a.scene.ron",
            "https://example.com/docs/a",
            "3 / 4 done, 16:9, and/or",
            "type /help",
            "annabelle",
            "the user",
            "Speed 0.5x",
            "~",
        ] {
            assert!(matches!(scrubber.scrub(text), Cow::Borrowed(_)), "{text}");
        }
    }

    #[test]
    fn names_and_secrets_are_hidden() {
        let scrubber = scrubber();
        assert_eq!(scrubber.scrub("Signed in as Annabel"), "Signed in as [user]");
        assert_eq!(scrubber.scrub("host forge-7 ready"), "host [host] ready");
        let shown = scrubber.scrub("token=8f1c2d3e4f5a6b7c8d9e").into_owned();
        assert!(!shown.contains("8f1c2d3e"), "{shown}");
        let shown = scrubber.scrub("mail annabel@example.com").into_owned();
        assert!(!shown.contains("example.com"), "{shown}");
    }

    #[test]
    fn redacted_text_needs_no_second_pass() {
        let scrubber = scrubber();
        for text in [
            "Save /data/work/arena/a.ron for annabel on forge-7",
            "/data/work/arena",
            "/mnt/annabel/x and ~/y/z",
            "/mnt/annabel",
        ] {
            let once = scrubber.scrub(text).into_owned();
            assert!(
                matches!(scrubber.scrub(&once), Cow::Borrowed(_)),
                "{text} -> {once}"
            );
        }
    }

    #[test]
    fn a_secret_registered_later_is_hidden_too() {
        let scrubber = scrubber();
        assert_eq!(scrubber.scrub("room plum-otter-91"), "room plum-otter-91");
        privacy::add_secret("plum-otter-91");
        scrubber.refresh();
        assert!(!scrubber.scrub("room plum-otter-91").contains("plum-otter-91"));
    }
}
