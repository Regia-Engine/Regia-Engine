// SPDX-License-Identifier: MPL-2.0
//! `cargo xtask release-notes`: build one release note from the fragments a revision range adds.
//!
//! ```text
//! cargo xtask release-notes --from v0.2.13 --to HEAD [--tag v0.2.14] [--out FILE] [--include-modified]
//! cargo xtask release-notes --from LAST_TAG --to HEAD --snapshot 2026.12.24
//! cargo xtask release-notes --from v0.2.13 --to HEAD --tag v0.2.14 --archive
//! cargo xtask release-notes --check [--write-baseline]
//! ```
//!
//! # What it does
//!
//! - **Selection.** `git diff --name-status --no-renames <from> <to> -- docs/releases` lists the fragments the
//!   range adds (status `A`; `M` too with `--include-modified`). A fragment is a root file `v<digits>…-<lane>.md`
//!   that is not a release note or a draft, a file in `docs/releases/unreleased/`, or a file in
//!   `docs/releases/fragments/<tag>/` (ADR-2312, ADR-2767). A fragment that the range adds in `fragments/` while it
//!   deletes the same file name elsewhere is a move, not a new fragment.
//! - **Parsing.** Each fragment is read at `<to>` (`git show`). `## New`, `## Changed`, `## Fixed`, `## Upgrade`
//!   and `## Known issues` (and any other `##` section, such as `## Golden changes`) hold *items*: one top-level
//!   list entry with its continuation lines, or one paragraph. A `###` heading inside a section names the *area*
//!   of the items under it; items before any `###` are in `General`. Code fences are never split.
//! - **Output.** One note: a draft banner, a placeholder for the summary, then the sections in a fixed
//!   order, each grouped by area. Every item keeps its text verbatim and ends with `<!-- src: <fragment>.md -->`.
//!   Identical items in several fragments are merged with all their sources. Items in **Upgrade** and
//!   **Known issues** that only say there is nothing to report (a closed vocabulary such as `No API changes.`) are
//!   collapsed into one `<!-- none: … -->` comment per section. The output has no timestamps and is the same for
//!   the same input.
//! - **`--snapshot YYYY.MM.DD`** builds the note of a weekly release: it goes by its snapshot tag, always has the
//!   sections *Theme types*, *Formats* and *Agent protocol and tool wire*, each filled from the diff between the
//!   two revisions or with a sentence that nothing changed, and has a *Slipped* section to fill in
//!   ([`crate::weekly_release`], which also checks the final note; ADR-16634).
//! - **Counts.** The note's item count is computed from the text it wrote (the `src` and `none` comments) and
//!   compared with the items parsed from the fragments; every Upgrade and Known issues item must also appear
//!   verbatim in the note. A mismatch prints an error and fails the command.
//! - **`--check`** lints the fragments in the working tree (required headings, a `# ` title, an empty Upgrade
//!   claim next to a `docs/api-snapshots/*.txt` change in the commit that brought the fragment in, and the naming
//!   rule; a root fragment named for a release before `v0.5.1` is history and is checked for its slug
//!   only, ADR-11166). Findings listed in the baseline (`xtask/release-notes-baseline.txt`, one `file<TAB>rule` per line)
//!   are old and only counted; any other finding is an error. `--write-baseline` rewrites the baseline from the
//!   current findings (for old fragments only, never to hide a new one). The commit that brought a
//!   fragment in is the one adding its file name with the fewest fragment additions ([`attribute_snapshots`],
//!   ADR-12355). The rule needs the full history: without git, in a shallow clone or on a squashed history the
//!   check fails, unless `--no-snapshot-rule` turns the rule off, which the summary line then says.
//! - **`--archive`** (with `--tag` or `--snapshot`) moves the selected fragments from the working tree into
//!   `docs/releases/fragments/<tag>/`. It runs once per release; `adr-index` reads that folder.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use anyhow::{Context, Result, bail};
use clap::Args as ClapArgs;

use crate::adr_index::{RELEASES, release_version};
use crate::weekly_release::{Evidence, REVIEW_MARK, SECTIONS, SnapshotDate, no_change, version_at};
use regia_core::engine_version::note_version_line;

/// Baseline of known lint findings in old fragments, relative to the workspace root.
pub const BASELINE: &str = "xtask/release-notes-baseline.txt";
/// The legacy fragment prefix (ADR-2312 keeps it valid while fragments still use it).
/// ADR-7624 adds the `v<major>.<minor>.<patch>-` prefix from `v0.5.1` on ([`FIRST_VERSIONED`]).
pub const LEGACY_PREFIX: &str = "v0.1.28-";

/// The first release whose fragments may carry their version in the name (ADR-7624, ADR-7684): a root fragment
/// `v<major>.<minor>.<patch>-<lane>.md` is valid from `v0.5.1` on. An older version prefix other than
/// [`LEGACY_PREFIX`] is a stale prefix (`v0.1.21-open-kit.md`): [`naming_problem`] still reports it,
/// and the `--check` lint reports it only when the fragment slug is wrong ([`old_root_problem`], ADR-11166).
pub const FIRST_VERSIONED: (u32, u32, u32) = (0, 5, 1);

/// The start of the finding [`naming_problem`] gives a root fragment whose version prefix it does not
/// accept. The baseline keys on this text (`xtask/release-notes-baseline.txt`): keep it as it was.
const ROOT_NAME_FINDING: &str = "a root fragment is named";

/// Whether a root fragment (not under `unreleased/` or `fragments/`) carries a well-formed release version
/// older than [`FIRST_VERSIONED`] (ADR-11166): `v0.1.19-eyes-bind-poses.md` to `v0.2.3-red-rouge.md`, the
/// lane-template names of the releases before fragments were versioned. These files are history, so the
/// `--check` lint no longer counts their names ([`old_root_problem`]).
pub fn is_old_root_version(path: &str) -> bool {
    old_root_lane(path).is_some()
}

/// The lane of a root fragment named for a release older than [`FIRST_VERSIONED`], if it is one.
fn old_root_lane(path: &str) -> Option<&str> {
    let rest = path.strip_prefix("docs/releases/")?;
    if rest.contains('/') || release_version(rest).is_some() {
        return None;
    }
    let stem = rest.strip_suffix(".md")?;
    // The legacy prefix is an accepted name, whatever version it spells.
    if stem.starts_with(LEGACY_PREFIX) {
        return None;
    }
    let (version, lane) = split_version_prefix(stem)?;
    (version < FIRST_VERSIONED).then_some(lane)
}

/// The naming finding of a root fragment named for a release older than [`FIRST_VERSIONED`]
/// ([`is_old_root_version`]): nothing when its fragment slug is well formed, the slug finding otherwise.
/// [`naming_problem`] reports every such name as a stale version; the lint reports only this (ADR-11166).
pub fn old_root_problem(path: &str) -> Option<String> {
    let lane = old_root_lane(path)?;
    (!lane_ok(lane)).then(|| format!("lane name `{lane}` must be lowercase ascii, digits, `-`, `_`, `.`"))
}

/// `name` split into its `v<major>.<minor>.<patch>-` release prefix and the rest, if it has such a prefix
/// (ADR-7624, such as `v0.5.1-`). Each of the three parts is one or more ASCII digits that fit in a `u32`.
pub fn split_version_prefix(name: &str) -> Option<((u32, u32, u32), &str)> {
    let rest = name.strip_prefix('v')?;
    let mut parts = rest.splitn(3, '.');
    let (major, minor, tail) = (parts.next()?, parts.next()?, parts.next()?);
    let (patch, lane) = tail.split_once('-')?;
    let number = |p: &str| {
        if p.bytes().all(|b| b.is_ascii_digit()) {
            p.parse::<u32>().ok()
        } else {
            None
        }
    };
    Some(((number(major)?, number(minor)?, number(patch)?), lane))
}

/// The lane of a root fragment file stem that carries an accepted release prefix: [`LEGACY_PREFIX`] or a
/// version from [`FIRST_VERSIONED`] on.
fn root_fragment_lane(stem: &str) -> Option<&str> {
    if let Some(lane) = stem.strip_prefix(LEGACY_PREFIX) {
        return Some(lane);
    }
    split_version_prefix(stem).and_then(|(version, lane)| (version >= FIRST_VERSIONED).then_some(lane))
}

/// Arguments of `cargo xtask release-notes`.
#[derive(ClapArgs, Debug)]
pub struct Args {
    /// First revision (exclusive): the previous tag.
    #[arg(long)]
    pub from: Option<String>,
    /// Last revision (inclusive); fragments are read at this revision.
    #[arg(long)]
    pub to: Option<String>,
    /// Tag the note is for, such as `v0.2.14`. Names the title and the `--archive` folder.
    #[arg(long)]
    pub tag: Option<String>,
    /// Build a weekly release's note: its snapshot tag, `YYYY.MM.DD`. Without `--tag` it also names the title and
    /// the `--archive` folder.
    #[arg(long)]
    pub snapshot: Option<String>,
    /// Write the note to this file instead of standard output.
    #[arg(long)]
    pub out: Option<PathBuf>,
    /// Also take fragments the range modified, not only the ones it added.
    #[arg(long)]
    pub include_modified: bool,
    /// Lint the fragments in the working tree instead of building a note.
    #[arg(long)]
    pub check: bool,
    /// With `--check`: rewrite the baseline from the current findings.
    #[arg(long)]
    pub write_baseline: bool,
    /// With `--check`: lint without the git history, so without the empty-upgrade rule. Without this flag a
    /// tree with no git history, a shallow clone or a squashed history fails the check.
    #[arg(long)]
    pub no_snapshot_rule: bool,
    /// Move the selected fragments into `docs/releases/fragments/<tag>/` (needs `--tag` or `--snapshot`).
    #[arg(long)]
    pub archive: bool,
}

// ---------------------------------------------------------------------------------------------------------------
// Paths and range selection
// ---------------------------------------------------------------------------------------------------------------

/// Whether a repository-relative path is a release fragment (see the module docs).
pub fn is_fragment_path(path: &str) -> bool {
    let Some(rest) = path.strip_prefix("docs/releases/") else {
        return false;
    };
    if !rest.ends_with(".md") {
        return false;
    }
    if let Some(name) = rest.strip_prefix("unreleased/") {
        return !name.contains('/') && name != "README.md";
    }
    if let Some(inner) = rest.strip_prefix("fragments/") {
        return inner.matches('/').count() == 1 && !inner.ends_with("/README.md");
    }
    if rest.contains('/')
        || release_version(rest).is_some()
        || rest.ends_with("-draft.md")
        || is_release_companion(rest)
    {
        return false;
    }
    let mut chars = rest.chars();
    chars.next() == Some('v') && chars.next().is_some_and(|c| c.is_ascii_digit())
}

/// Suffixes of the documents that sit next to a release note `v<version>.md` and are not fragments: the section
/// map that records the note's sources and the tag-day runbook (ADR-12355).
pub const RELEASE_COMPANION_SUFFIXES: [&str; 2] = ["-section-map.md", "-runbook.md"];

/// Whether a root file name is a release companion: a release version followed by one of
/// [`RELEASE_COMPANION_SUFFIXES`] (`v0.6.0-section-map.md`). A release fragment whose name only ends the same way,
/// such as `v0.1.28-tag-runbook.md`, is not one, because `v0.1.28-tag` is not a release version.
fn is_release_companion(name: &str) -> bool {
    RELEASE_COMPANION_SUFFIXES.iter().any(|suffix| {
        name.strip_suffix(suffix)
            .is_some_and(|stem| release_version(&format!("{stem}.md")).is_some())
    })
}

/// The fragment name used in attributions: the file name without `.md`.
pub fn fragment_name(path: &str) -> String {
    let file = path.rsplit('/').next().unwrap_or(path);
    file.strip_suffix(".md").unwrap_or(file).to_string()
}

/// Fragment paths a `git diff --name-status --no-renames` output selects: added files, plus modified ones when
/// `include_modified`. Sorted and unique by fragment name. A file added under `fragments/` whose name the same
/// output deletes elsewhere is a move and is skipped.
pub fn select_fragments(name_status: &str, include_modified: bool) -> Vec<String> {
    let mut deleted: BTreeSet<String> = BTreeSet::new();
    let mut taken: BTreeMap<String, String> = BTreeMap::new();
    let rows: Vec<(&str, &str)> = name_status
        .lines()
        .filter_map(|l| l.split_once('\t'))
        .map(|(s, p)| (s.trim(), p.trim()))
        .collect();
    for (status, path) in &rows {
        if *status == "D" && is_fragment_path(path) {
            deleted.insert(fragment_name(path));
        }
    }
    for (status, path) in rows {
        let wanted = status == "A" || (include_modified && status == "M");
        if !wanted || !is_fragment_path(path) {
            continue;
        }
        let name = fragment_name(path);
        if status == "A" && path.contains("/fragments/") && deleted.contains(&name) {
            continue;
        }
        taken.entry(name).or_insert_with(|| path.to_string());
    }
    taken.into_values().collect()
}

/// A fragment slug a release-note file may carry: lowercase ascii, digits, `-`, `_` and `.`, starting with a
/// lowercase letter or a digit.
fn lane_ok(lane: &str) -> bool {
    !lane.is_empty()
        && lane
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && lane
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.'))
}

/// The naming-rule problem of a fragment path, if any (ADR-2312, ADR-2767). A root fragment named for a
/// release older than [`FIRST_VERSIONED`] is reported here whatever its slug; the `--check` lint reports
/// only a wrong fragment slug for it ([`old_root_problem`], ADR-11166).
pub fn naming_problem(path: &str) -> Option<String> {
    let rest = path.strip_prefix("docs/releases/")?;
    if let Some(name) = rest.strip_prefix("unreleased/") {
        let lane = name.strip_suffix(".md")?;
        if !lane_ok(lane) {
            return Some(format!(
                "lane name `{lane}` must be lowercase ascii, digits, `-`, `_`, `.`"
            ));
        }
        if lane.starts_with('v') && lane.chars().nth(1).is_some_and(|c| c.is_ascii_digit()) {
            return Some("an unreleased fragment carries no version in its name".into());
        }
        return None;
    }
    if let Some(inner) = rest.strip_prefix("fragments/") {
        let (tag, file) = inner.split_once('/')?;
        if release_version(&format!("{tag}.md")).is_none() {
            return Some(format!("folder `{tag}` is not a release tag"));
        }
        let lane = file.strip_suffix(".md")?;
        return (!lane_ok(split_version_prefix(lane).map_or(lane, |(_, l)| l)))
            .then(|| format!("fragment name `{lane}` is not lowercase ascii"));
    }
    let lane = root_fragment_lane(rest.strip_suffix(".md")?);
    match lane {
        Some(l) if lane_ok(l) => None,
        Some(l) => Some(format!(
            "lane name `{l}` must be lowercase ascii, digits, `-`, `_`, `.`"
        )),
        None => Some(format!(
            "{ROOT_NAME_FINDING} `{LEGACY_PREFIX}<lane>.md`; new ones go to `unreleased/<lane>.md`"
        )),
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Fragment parsing
// ---------------------------------------------------------------------------------------------------------------

/// The standard sections of a fragment, in the order a note prints them, then the other headings by name.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    /// `## New`
    New,
    /// `## Changed`
    Changed,
    /// `## Fixed`
    Fixed,
    /// `## Theme types`, a fixed section of a weekly note.
    ThemeTypes,
    /// `## Formats`, a fixed section of a weekly note.
    Formats,
    /// `## Agent protocol and tool wire`, a fixed section of a weekly note.
    Wire,
    /// `## Upgrade`
    Upgrade,
    /// `## Known issues`
    Known,
    /// Any other `##` heading, such as `Golden changes` or `Documentation`.
    Other(String),
}

impl Kind {
    fn from_heading(h: &str) -> Kind {
        let l = h.trim().to_ascii_lowercase();
        if l == "new" || l.starts_with("new ") || l.starts_with("added") {
            Kind::New
        } else if l.starts_with("changed") || l == "changes" {
            Kind::Changed
        } else if l.starts_with("fixed") || l == "fixes" {
            Kind::Fixed
        } else if l.starts_with("upgrade") {
            Kind::Upgrade
        } else if l.starts_with("known issue") {
            Kind::Known
        } else if l == "theme types" {
            Kind::ThemeTypes
        } else if l == "formats" {
            Kind::Formats
        } else if l == "agent protocol and tool wire" {
            Kind::Wire
        } else {
            Kind::Other(h.trim().to_string())
        }
    }

    /// The heading text a note prints.
    #[must_use]
    pub fn title(&self) -> String {
        match self {
            Kind::New => "New".into(),
            Kind::Changed => "Changed".into(),
            Kind::Fixed => "Fixed".into(),
            Kind::ThemeTypes => "Theme types".into(),
            Kind::Formats => "Formats".into(),
            Kind::Wire => "Agent protocol and tool wire".into(),
            Kind::Upgrade => "Upgrade".into(),
            Kind::Known => "Known issues".into(),
            Kind::Other(s) => s.clone(),
        }
    }
}

/// One item of a fragment section.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// The `###` heading the item sits under, or `General`.
    pub area: String,
    /// The item's lines verbatim, joined with `\n`, with no trailing blank line.
    pub text: String,
}

/// A parsed fragment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fragment {
    /// File name without `.md`.
    pub name: String,
    /// Text of the first `# ` heading.
    pub title: Option<String>,
    /// Every `##` section in file order; a heading used twice appears twice.
    pub sections: Vec<(Kind, Vec<Entry>)>,
}

impl Fragment {
    /// The items of every section of `kind`.
    pub fn items(&self, kind: &Kind) -> Vec<&Entry> {
        self.sections
            .iter()
            .filter(|(k, _)| k == kind)
            .flat_map(|(_, e)| e.iter())
            .collect()
    }

    /// Whether the fragment has a section of `kind` (even an empty one).
    pub fn has(&self, kind: &Kind) -> bool {
        self.sections.iter().any(|(k, _)| k == kind)
    }

    /// Number of items in all sections.
    pub fn item_count(&self) -> usize {
        self.sections.iter().map(|(_, e)| e.len()).sum()
    }
}

fn is_fence(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with("```") || t.starts_with("~~~")
}

fn is_bullet(line: &str) -> bool {
    if line.starts_with("- ") || line.starts_with("* ") || line.starts_with("+ ") {
        return true;
    }
    let digits = line.chars().take_while(char::is_ascii_digit).count();
    digits > 0 && (line[digits..].starts_with(". ") || line[digits..].starts_with(") "))
}

/// Split the lines of one area block into items.
fn split_items(body: &[String]) -> Vec<String> {
    let mut items: Vec<(Vec<String>, bool)> = Vec::new();
    let mut in_fence = false;
    let mut blanks = 0usize;
    for raw in body {
        let line = raw.trim_end();
        if in_fence {
            if let Some((cur, _)) = items.last_mut() {
                cur.push(line.to_string());
            }
            if is_fence(line) {
                in_fence = false;
            }
            continue;
        }
        if line.is_empty() {
            blanks += 1;
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        let bullet = indent == 0 && is_bullet(line);
        let continues = match items.last() {
            None => false,
            Some((_, cur_bullet)) => {
                if bullet {
                    false
                } else if blanks == 0 {
                    true
                } else {
                    indent > 0 && *cur_bullet
                }
            }
        };
        if continues {
            if let Some((cur, _)) = items.last_mut() {
                for _ in 0..blanks {
                    cur.push(String::new());
                }
                cur.push(line.to_string());
            }
        } else {
            items.push((vec![line.to_string()], bullet));
        }
        blanks = 0;
        if is_fence(line) {
            in_fence = true;
        }
    }
    items.into_iter().map(|(l, _)| l.join("\n")).collect()
}

/// Parse a fragment's text. Text before the first `##` (the title and any intro) is not an item.
pub fn parse_fragment(name: &str, text: &str) -> Fragment {
    struct Block {
        kind: Kind,
        area: String,
        lines: Vec<String>,
    }
    let mut title = None;
    let mut blocks: Vec<Block> = Vec::new();
    let mut section_starts: Vec<usize> = Vec::new();
    let mut in_fence = false;
    for line in text.lines() {
        if in_fence {
            if let Some(b) = blocks.last_mut() {
                b.lines.push(line.to_string());
            }
            if is_fence(line) {
                in_fence = false;
            }
            continue;
        }
        if let Some(h) = line.strip_prefix("## ") {
            section_starts.push(blocks.len());
            blocks.push(Block {
                kind: Kind::from_heading(h),
                area: "General".into(),
                lines: Vec::new(),
            });
            continue;
        }
        if let Some(h) = line.strip_prefix("### ")
            && let Some(last) = blocks.last()
        {
            let kind = last.kind.clone();
            blocks.push(Block {
                kind,
                area: h.trim().to_string(),
                lines: Vec::new(),
            });
            continue;
        }
        if title.is_none()
            && let Some(t) = line.strip_prefix("# ")
        {
            title = Some(t.trim().to_string());
            continue;
        }
        if let Some(b) = blocks.last_mut() {
            b.lines.push(line.to_string());
            if is_fence(line) {
                in_fence = true;
            }
        }
    }
    let mut sections: Vec<(Kind, Vec<Entry>)> = Vec::new();
    let mut section_index = 0usize;
    for (i, b) in blocks.iter().enumerate() {
        if section_starts.get(section_index) == Some(&i) {
            sections.push((b.kind.clone(), Vec::new()));
            section_index += 1;
        }
        if let Some((_, entries)) = sections.last_mut() {
            for text in split_items(&b.lines) {
                entries.push(Entry {
                    area: b.area.clone(),
                    text,
                });
            }
        }
    }
    Fragment {
        name: name.to_string(),
        title,
        sections,
    }
}

/// Words an item may use and still be "there is nothing to report". Any other word makes it a real item.
const NOTHING_WORDS: &[&str] = &[
    "none",
    "no",
    "nothing",
    "api",
    "apis",
    "change",
    "changes",
    "changed",
    "host",
    "hosts",
    "visible",
    "host-visible",
    "public",
    "breaking",
    "format",
    "formats",
    "shape",
    "shapes",
    "removed",
    "only",
    "tests",
    "test",
    "docs",
    "doc",
    "documentation",
    "code",
    "and",
    "in",
    "this",
    "lane",
    "to",
    "the",
    "new",
    "items",
    "item",
    "on",
    "a",
    "for",
    "here",
    "required",
    "needed",
    "snapshot",
    "snapshots",
    "surface",
    "protocol",
    "agent",
    "else",
    "stable",
    "crates",
    "crate",
    "any",
    "or",
    "of",
    "is",
    "are",
    "needs",
    "need",
    "upgrade",
    "known",
    "issues",
    "issue",
    "added",
    "at",
    "all",
    "other",
    "than",
    "beyond",
    "internal",
    "behavior",
    "behaviour",
    "feature",
    "features",
    "dependency",
    "dependencies",
    "golden",
    "goldens",
    "unchanged",
    "default",
    "defaults",
];

/// Whether an Upgrade or Known issues item only says there is nothing to report. Items with code spans, digits,
/// colons or any word outside a small closed vocabulary are never empty claims.
pub fn is_empty_claim(text: &str) -> bool {
    let body = text
        .trim_start_matches(|c: char| c == '-' || c == '*' || c == '+' || c.is_whitespace())
        .trim();
    if body.is_empty() || body.len() > 80 || body.contains('`') || body.contains(':') || body.contains('\n') {
        return false;
    }
    let lower = body.to_ascii_lowercase();
    let mut words = lower
        .split(|c: char| c.is_whitespace() || matches!(c, '.' | ',' | ';' | '(' | ')'))
        .filter(|w| !w.is_empty());
    let Some(first) = words.next() else {
        return false;
    };
    if !matches!(first, "none" | "no" | "nothing") {
        return false;
    }
    words.all(|w| NOTHING_WORDS.contains(&w))
}

/// Whether an item of `kind` only says there is nothing to report. The weekly sections may also name their own
/// subject (`No format changes.`); New, Changed and Fixed items always count as items.
fn says_nothing(kind: &Kind, text: &str) -> bool {
    match kind {
        Kind::Upgrade | Kind::Known => is_empty_claim(text),
        Kind::ThemeTypes | Kind::Formats | Kind::Wire => {
            const SUBJECT: [&str; 6] = ["theme", "type", "types", "format", "wire", "tool"];
            let rest: Vec<&str> = text
                .split_whitespace()
                .filter(|w| !SUBJECT.contains(&w.to_ascii_lowercase().as_str()))
                .collect();
            is_empty_claim(&rest.join(" "))
        }
        _ => false,
    }
}

// ---------------------------------------------------------------------------------------------------------------
// The note
// ---------------------------------------------------------------------------------------------------------------

/// A built note and its counts.
#[derive(Debug)]
pub struct Note {
    /// The markdown text.
    pub text: String,
    /// Items parsed from the fragments (all sections).
    pub expected_items: usize,
    /// Items found in the text written (`src` and `none` attributions).
    pub written_items: usize,
    /// Problems found while checking the note against the fragments; empty when the counts match.
    pub errors: Vec<String>,
}

/// Header facts for [`build_note`].
#[derive(Debug, Default, Clone)]
pub struct NoteInfo {
    /// Previous tag or revision.
    pub from: String,
    /// Revision the fragments were read at.
    pub to: String,
    /// The tag, when known.
    pub tag: Option<String>,
    /// Set for the note of a weekly release.
    pub weekly: Option<Weekly>,
}

/// What a weekly note adds to the fragments.
#[derive(Debug, Default, Clone)]
pub struct Weekly {
    /// The snapshot tag, `YYYY.MM.DD`.
    pub snapshot: String,
    /// The engine version the weekly reports.
    pub version: String,
    /// The changes the diff shows, for the three fixed sections.
    pub evidence: Evidence,
}

struct Merged {
    text: String,
    sources: Vec<String>,
}

/// Build the note for `fragments` (any order; the output sorts them).
pub fn build_note(fragments: &[Fragment], info: &NoteInfo) -> Note {
    let mut frags: Vec<&Fragment> = fragments.iter().collect();
    frags.sort_by(|a, b| a.name.cmp(&b.name));
    frags.dedup_by(|a, b| a.name == b.name);

    // kind -> area key -> (display area, items in source order)
    type Areas = BTreeMap<String, (String, Vec<Merged>)>;
    let mut by_kind: BTreeMap<Kind, Areas> = BTreeMap::new();
    let mut nothing: BTreeMap<Kind, Vec<String>> = BTreeMap::new();
    let mut expected = 0usize;
    for f in &frags {
        for (kind, entries) in &f.sections {
            for e in entries {
                expected += 1;
                if says_nothing(kind, &e.text) {
                    let names = nothing.entry(kind.clone()).or_default();
                    if !names.contains(&f.name) {
                        names.push(f.name.clone());
                    }
                    continue;
                }
                let areas = by_kind.entry(kind.clone()).or_default();
                let (_, items) = areas
                    .entry(e.area.to_ascii_lowercase())
                    .or_insert_with(|| (e.area.clone(), Vec::new()));
                match items.iter_mut().find(|m| m.text == e.text) {
                    Some(m) => {
                        if !m.sources.contains(&f.name) {
                            m.sources.push(f.name.clone());
                        }
                    }
                    None => items.push(Merged {
                        text: e.text.clone(),
                        sources: vec![f.name.clone()],
                    }),
                }
            }
        }
    }

    let snapshot = info.weekly.as_ref().map(|w| w.snapshot.as_str());
    let tag = info.tag.as_deref().or(snapshot).unwrap_or("(untagged)");
    let mut out = String::new();
    out.push_str(&format!("# Regia Engine {tag} (draft)\n\n"));
    out.push_str(&format!(
        "> **DRAFT.** Generated by `cargo xtask release-notes --from {} --to {}` from {} fragments. Items keep the\n\
         > fragment text; each ends with the fragment that wrote it. The lead writes the summary below and the\n\
         > release is cut from a reviewed copy of this file.\n\n",
        info.from,
        info.to,
        frags.len()
    ));
    out.push_str(
        "<!-- SUMMARY: owner-voice summary of this release goes here (hand-written placeholder) -->\n\n",
    );
    if !info.from.is_empty() {
        out.push_str(&format!("Builds on {}.\n\n", info.from));
    }
    if let Some(weekly) = &info.weekly {
        out.push_str(&format!(
            "Snapshot tag: `{}`. An app that builds against the engine can pin it.\n\n{}\n\n",
            weekly.snapshot,
            note_version_line(&weekly.version)
        ));
    }
    out.push_str("The fragments: ");
    out.push_str(
        &frags
            .iter()
            .map(|f| format!("`{}`", f.name))
            .collect::<Vec<_>>()
            .join(", "),
    );
    out.push_str(".\n");

    let mut kinds: BTreeSet<Kind> = by_kind.keys().cloned().collect();
    kinds.extend(nothing.keys().cloned());
    if info.weekly.is_some() {
        kinds.extend(SECTIONS.iter().map(|(kind, _)| kind.clone()));
    }
    for kind in kinds {
        let heading = match &kind {
            Kind::Upgrade => format!("Upgrade: host changes since {}", info.from),
            k => k.title(),
        };
        out.push_str(&format!("\n## {heading}\n"));
        if let Some(weekly) = &info.weekly
            && SECTIONS.iter().any(|(k, _)| *k == kind)
        {
            let changes = weekly.evidence.of(&kind);
            if !changes.is_empty() {
                let lines: Vec<&str> = changes.iter().map(|c| c.text.as_str()).collect();
                out.push_str(&format!("\n{}\n", lines.join("\n")));
            } else if !by_kind.contains_key(&kind) {
                out.push_str(&format!("\n{}\n", no_change(&kind, &info.from)));
            }
        }
        if let Some(areas) = by_kind.get(&kind) {
            let mut keys: Vec<&String> = areas.keys().collect();
            keys.sort_by_key(|k| (k.as_str() != "general", k.to_string()));
            for key in keys {
                let (display, items) = &areas[key];
                out.push_str(&format!("\n### {display}\n\n"));
                for m in items {
                    out.push_str(&attributed(&m.text, &m.sources));
                    out.push('\n');
                }
            }
        }
        if let Some(names) = nothing.get(&kind) {
            out.push_str(&format!("\n<!-- none: {} -->\n", names.join(", ")));
        }
    }

    if info.weekly.is_some() {
        out.push_str(&format!(
            "\n## Slipped\n\n{REVIEW_MARK} list each item that moved to a later weekly with its new date, or write \
             that nothing slipped -->\n"
        ));
    }

    let known: BTreeSet<String> = frags.iter().map(|f| f.name.clone()).collect();
    let written = count_attributions(&out, &known);
    let mut errors = Vec::new();
    if written != expected {
        errors.push(format!(
            "item count mismatch: {expected} items in the fragments, {written} in the note"
        ));
    }
    for f in &frags {
        for kind in [Kind::Upgrade, Kind::Known] {
            for e in f.items(&kind) {
                if !is_empty_claim(&e.text) && !out.contains(&e.text) {
                    errors.push(format!(
                        "{} {} item is not verbatim in the note: {}",
                        f.name,
                        kind.title(),
                        first_line(&e.text)
                    ));
                }
            }
        }
    }
    Note {
        text: out,
        expected_items: expected,
        written_items: written,
        errors,
    }
}

fn first_line(s: &str) -> &str {
    s.lines().next().unwrap_or("")
}

/// The item text followed by its attribution comment. A last line that a trailing comment would break (a fence or
/// a table row) gets the comment on its own line.
fn attributed(text: &str, sources: &[String]) -> String {
    let comment = format!("<!-- src: {} -->", sources.join(", "));
    let last = text.lines().last().unwrap_or("");
    if is_fence(last) || last.trim_start().starts_with('|') || last.is_empty() {
        format!("{text}\n{comment}")
    } else {
        format!("{text} {comment}")
    }
}

/// Items in a note: the fragment names (from `names`) in every `src` comment plus those in every `none` comment.
/// Comments an item quotes, such as `<!-- src: ... -->` in prose, name no fragment and count nothing.
pub fn count_attributions(note: &str, names: &BTreeSet<String>) -> usize {
    let mut n = 0;
    let mut rest = note;
    while let Some(start) = rest.find("<!-- ") {
        let after = &rest[start + 5..];
        let Some(end) = after.find(" -->") else { break };
        let body = &after[..end];
        for prefix in ["src: ", "none: "] {
            if let Some(list) = body.strip_prefix(prefix) {
                n += list.split(", ").filter(|s| names.contains(*s)).count();
            }
        }
        rest = &after[end + 4..];
    }
    n
}

// ---------------------------------------------------------------------------------------------------------------
// Lint
// ---------------------------------------------------------------------------------------------------------------

/// Lint findings of one fragment as `rule` strings (`rule` is stable text, used in the baseline).
/// `snapshot_changed` is true when the commit that brought the fragment in changed a `docs/api-snapshots/*.txt`.
pub fn lint_fragment(path: &str, frag: &Fragment, snapshot_changed: bool) -> Vec<String> {
    let mut out = Vec::new();
    // A root fragment named for a release before `v0.5.1` is history: only a wrong fragment slug is
    // reported for it (ADR-11166). Every other path takes the full name rule.
    let naming = if is_old_root_version(path) {
        old_root_problem(path)
    } else {
        naming_problem(path)
    };
    if let Some(p) = naming {
        out.push(format!("naming: {p}"));
    }
    if frag.title.is_none() {
        out.push("missing-title".into());
    }
    for (kind, name) in [(Kind::Upgrade, "Upgrade"), (Kind::Known, "Known issues")] {
        if !frag.has(&kind) {
            out.push(format!("missing-heading: ## {name}"));
        }
    }
    if ![Kind::New, Kind::Changed, Kind::Fixed]
        .iter()
        .any(|k| frag.has(k))
    {
        out.push("missing-heading: ## New, ## Changed or ## Fixed".into());
    }
    for (kind, entries) in &frag.sections {
        if entries.is_empty() {
            out.push(format!("empty-section: ## {}", kind.title()));
        }
    }
    if snapshot_changed {
        let real = frag
            .items(&Kind::Upgrade)
            .iter()
            .any(|e| !is_empty_claim(&e.text));
        if !real {
            out.push("empty-upgrade: docs/api-snapshots changed but Upgrade lists nothing".into());
        }
    }
    out
}

/// Parse the baseline text into a set of `(file, rule)` pairs. Blank lines and `#` lines are comments.
pub fn parse_baseline(text: &str) -> BTreeSet<(String, String)> {
    text.lines()
        .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
        .filter_map(|l| l.split_once('\t'))
        .map(|(f, r)| (f.to_string(), r.to_string()))
        .collect()
}

/// One lint finding: `(fragment file, rule text)`.
pub type Finding = (String, String);

/// Split findings into `(old, new)` against the baseline.
pub fn split_findings(findings: &[Finding], baseline: &BTreeSet<Finding>) -> (Vec<Finding>, Vec<Finding>) {
    findings.iter().cloned().partition(|f| baseline.contains(f))
}

// ---------------------------------------------------------------------------------------------------------------
// Command
// ---------------------------------------------------------------------------------------------------------------

/// Runs git in `root` and returns its standard output; a failed command is an error with git's message.
pub(crate) fn git(root: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .with_context(|| format!("running git {}", args.join(" ")))?;
    if !out.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Every fragment path in the working tree.
fn working_tree_fragments(root: &Path) -> Result<Vec<String>> {
    let base = root.join(RELEASES);
    let mut dirs = vec![base.clone(), base.join("unreleased")];
    if let Ok(rd) = std::fs::read_dir(base.join("fragments")) {
        dirs.extend(rd.filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| p.is_dir()));
    }
    let mut out = Vec::new();
    for dir in dirs {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for entry in rd {
            let path = entry
                .with_context(|| format!("listing {}", dir.display()))?
                .path();
            let Ok(rel) = path.strip_prefix(root) else {
                continue;
            };
            let rel = rel.to_string_lossy().replace('\\', "/");
            if is_fragment_path(&rel) {
                out.push(rel);
            }
        }
    }
    out.sort();
    Ok(out)
}

/// One commit of the history the empty-upgrade rule reads (see [`parse_history`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryCommit {
    /// Number of parents: 0 for a root commit, 2 or more for a merge.
    pub parents: usize,
    /// The commit changed a `docs/api-snapshots/*.txt` (a merge: in its diff against the first parent).
    pub snapshot_changed: bool,
    /// File names (`v0.1.28-lane.md`) of the fragments the commit adds (a merge: against the first parent).
    pub added: Vec<String>,
}

/// The file name of a repository-relative path.
fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// Parse the output of `git log --full-history --diff-merges=first-parent --name-status --no-renames
/// --format=@@%H %P` into commits, newest first.
pub fn parse_history(log: &str) -> Vec<HistoryCommit> {
    let mut out: Vec<HistoryCommit> = Vec::new();
    for line in log.lines() {
        if let Some(head) = line.strip_prefix("@@") {
            out.push(HistoryCommit {
                parents: head.split_whitespace().count().saturating_sub(1),
                snapshot_changed: false,
                added: Vec::new(),
            });
        } else if let (Some(commit), Some((status, path))) = (out.last_mut(), line.split_once('\t')) {
            if path.starts_with("docs/api-snapshots/") && path.ends_with(".txt") {
                commit.snapshot_changed = true;
            }
            if status == "A" && is_fragment_path(path) {
                commit.added.push(file_name(path).to_string());
            }
        }
    }
    out
}

/// For each fragment file name: whether the commit that brought the fragment in changed an API snapshot.
///
/// That commit is the one adding the file name with the fewest fragment additions: a lane commit, or the merge
/// of one lane. A roll-up merge or an archive move also adds the file, but together with many other fragments,
/// so their snapshot changes are not charged to every fragment they carry. On a tie a merge wins, because its
/// first-parent diff holds every commit of the merged lane, including a snapshot change made in a commit other
/// than the one that wrote the fragment. File names, not paths, are compared, so a fragment archived into
/// `fragments/<tag>/` keeps the commit that wrote it. A fragment that only a root commit adds means the history
/// was squashed or cut, so the rule cannot be applied and the result is an error.
pub fn attribute_snapshots(history: &[HistoryCommit]) -> Result<BTreeMap<String, bool>> {
    // File name -> (fragment additions of the commit, commit is not a merge, snapshot changed).
    let mut best: BTreeMap<&str, (usize, bool, bool)> = BTreeMap::new();
    let mut from_root: BTreeSet<&str> = BTreeSet::new();
    for commit in history {
        for name in &commit.added {
            if commit.parents == 0 {
                from_root.insert(name.as_str());
                continue;
            }
            let candidate = (commit.added.len(), commit.parents < 2, commit.snapshot_changed);
            best.entry(name.as_str())
                .and_modify(|b| {
                    // History is newest-first: on an equal `(added, !is_merge)` tie, prefer the
                    // older commit so a single-fragment `--archive` move does not overwrite the
                    // commit that introduced the fragment.
                    if (candidate.0, candidate.1) <= (b.0, b.1) {
                        *b = candidate;
                    }
                })
                .or_insert(candidate);
        }
    }
    let truncated: Vec<&str> = from_root.into_iter().filter(|n| !best.contains_key(n)).collect();
    if let Some(first) = truncated.first() {
        bail!(
            "{} fragments (such as {first}) are only added by a root commit: the history is squashed or cut, \
             so the commit that brought each fragment in is unknown",
            truncated.len()
        );
    }
    Ok(best
        .into_iter()
        .map(|(name, (_, _, snap))| (name.to_string(), snap))
        .collect())
}

/// For each fragment file name: whether the commit that brought it in changed an API snapshot
/// ([`attribute_snapshots`]). Fails without git, in a shallow clone and on a squashed history.
fn snapshot_changes(root: &Path) -> Result<BTreeMap<String, bool>> {
    if git(root, &["rev-parse", "--is-shallow-repository"])?.trim() == "true" {
        bail!("the clone is shallow (`git fetch --unshallow` gives the full history)");
    }
    let log = git(
        root,
        &[
            "log",
            "--full-history",
            "--diff-merges=first-parent",
            "--name-status",
            "--no-renames",
            "--format=@@%H %P",
            "--",
            "docs/releases",
            "docs/api-snapshots",
        ],
    )?;
    attribute_snapshots(&parse_history(&log))
}

fn read_baseline(root: &Path) -> BTreeSet<(String, String)> {
    std::fs::read_to_string(root.join(BASELINE))
        .map(|t| parse_baseline(&t))
        .unwrap_or_default()
}

fn run_check(root: &Path, args: &Args) -> Result<ExitCode> {
    let paths = working_tree_fragments(root)?;
    // The empty-upgrade rule needs the history. Without it the check fails rather than passing with one rule
    // missing; `--no-snapshot-rule` turns the rule off on purpose and says so in the summary line.
    let snaps = if args.no_snapshot_rule {
        BTreeMap::new()
    } else {
        snapshot_changes(root).context(
            "the empty-upgrade rule needs the full git history (pass --no-snapshot-rule to lint without it)",
        )?
    };
    let mut findings: Vec<(String, String)> = Vec::new();
    for path in &paths {
        let text = std::fs::read_to_string(root.join(path)).with_context(|| format!("reading {path}"))?;
        let frag = parse_fragment(&fragment_name(path), &text);
        let file = path.trim_start_matches("docs/releases/").to_string();
        let snapshot_changed = snaps.get(file_name(path)).copied().unwrap_or(false);
        for rule in lint_fragment(path, &frag, snapshot_changed) {
            findings.push((file.clone(), rule));
        }
    }
    findings.sort();
    if args.write_baseline {
        let mut text = String::from(
            "# Known lint findings of old fragments (cargo xtask release-notes --check). file<TAB>rule.\n\
             # A finding in this list is reported as old; any other finding fails the check.\n",
        );
        for (f, r) in &findings {
            text.push_str(&format!("{f}\t{r}\n"));
        }
        std::fs::write(root.join(BASELINE), text).with_context(|| format!("writing {BASELINE}"))?;
        println!("release-notes: wrote {BASELINE} ({} findings)", findings.len());
        return Ok(ExitCode::SUCCESS);
    }
    let (old, new) = split_findings(&findings, &read_baseline(root));
    println!(
        "release-notes: {} fragments checked, {} old findings in the baseline, {} new{}",
        paths.len(),
        old.len(),
        new.len(),
        if args.no_snapshot_rule {
            " (empty-upgrade rule off: --no-snapshot-rule)"
        } else {
            ""
        }
    );
    for (f, r) in &new {
        eprintln!("release-notes: {f}: {r}");
    }
    Ok(if new.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// Runs the command against the workspace at `root`.
pub fn run(root: &Path, args: &Args) -> Result<ExitCode> {
    if args.check {
        return run_check(root, args);
    }
    let (Some(from), Some(to)) = (&args.from, &args.to) else {
        bail!("release-notes needs --from <rev> and --to <rev> (or --check)");
    };
    let tag = args.tag.as_ref().or(args.snapshot.as_ref());
    if args.archive && tag.is_none() {
        bail!("--archive needs --tag or --snapshot");
    }
    let weekly = match &args.snapshot {
        Some(snapshot) if SnapshotDate::parse(snapshot).is_none() => {
            bail!("--snapshot `{snapshot}` is not a date like 2026.12.24")
        }
        Some(snapshot) => Some(Weekly {
            snapshot: snapshot.clone(),
            version: version_at(root, to)?,
            evidence: Evidence::collect(root, from, to)?,
        }),
        None => None,
    };
    let status = git(
        root,
        &["diff", "--name-status", "--no-renames", from, to, "--", RELEASES],
    )?;
    let paths = select_fragments(&status, args.include_modified);
    let mut fragments = Vec::new();
    for path in &paths {
        let text = git(root, &["show", &format!("{to}:{path}")])?;
        fragments.push(parse_fragment(&fragment_name(path), &text));
    }
    let mut failed = false;
    for f in &fragments {
        if f.item_count() == 0 {
            eprintln!("release-notes: error: fragment {} has no items", f.name);
            failed = true;
        }
    }
    let note = build_note(
        &fragments,
        &NoteInfo {
            from: from.clone(),
            to: to.clone(),
            tag: args.tag.clone(),
            weekly,
        },
    );
    for e in &note.errors {
        eprintln!("release-notes: error: {e}");
        failed = true;
    }
    eprintln!(
        "release-notes: {} fragments, {} items parsed, {} items in the note",
        fragments.len(),
        note.expected_items,
        note.written_items
    );
    match &args.out {
        Some(out) => {
            let tmp = out.with_extension("md.tmp");
            std::fs::write(&tmp, &note.text).with_context(|| format!("writing {}", tmp.display()))?;
            std::fs::rename(&tmp, out).with_context(|| format!("replacing {}", out.display()))?;
            eprintln!("release-notes: wrote {}", out.display());
        }
        None => print!("{}", note.text),
    }
    if args.archive
        && !failed
        && let Some(tag) = tag
    {
        archive(root, tag, &paths)?;
    }
    Ok(if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

/// Move the fragments that exist in the working tree to `docs/releases/fragments/<tag>/`.
fn archive(root: &Path, tag: &str, paths: &[String]) -> Result<()> {
    if release_version(&format!("{tag}.md")).is_none() {
        bail!("--tag `{tag}` is not a release tag like v0.2.14 or 2026.12.24");
    }
    let dest = root.join(RELEASES).join("fragments").join(tag);
    let mut moved = 0;
    for path in paths {
        let src = root.join(path);
        if !src.is_file() || path.contains("/fragments/") {
            continue;
        }
        std::fs::create_dir_all(&dest).with_context(|| format!("creating {}", dest.display()))?;
        let file = path.rsplit('/').next().unwrap_or(path);
        let target = dest.join(file);
        if target.exists() {
            eprintln!("release-notes: {} exists, left {path} in place", target.display());
            continue;
        }
        std::fs::rename(&src, &target).with_context(|| format!("moving {path}"))?;
        moved += 1;
    }
    eprintln!("release-notes: archived {moved} fragments to docs/releases/fragments/{tag}/");
    Ok(())
}

/// Truth checks for the v0.5.0 candidate note (`docs/releases/v0.5.0.md`), kept next to the
/// fragment tooling that builds it (ADR-5155's refresh sweeps the same sources).
///
/// Every check fails when the note drifts from the tree at the candidate: the Upgrade
/// section's shipped format versions must equal the versions v0.5.0 ships (frozen in
/// `docs/formats/format-hashes-v0.5.0.ron`), breaking changes since
/// the note's base must be listed under Upgrade / Agent protocol, and a Known issue must
/// not cite an ADR that has no heading in `docs/decisions.md`.
///
/// The note is a record of what v0.5.0 shipped, so nothing here reads the live format
/// registry: a later format bump is checked against a later upgrade note
/// ([`v060_note_truth`], ADR-8208).
#[cfg(test)]
mod v050_note_truth {
    use std::fs;
    use std::path::{Path, PathBuf};

    /// Workspace root: the xtask manifest sits one level below it.
    fn root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
    }

    fn note() -> String {
        fs::read_to_string(root().join("docs/releases/v0.5.0.md")).expect("read v0.5.0.md")
    }

    /// The body of the note's `<hashes> <name>` heading, up to the next heading of the same
    /// or a higher level. The heading must start the line, so `### Agent protocol` does not
    /// match the `#### Agent protocol: ...` subsection of the Added section.
    pub(super) fn section<'a>(note: &'a str, level: usize, name: &str) -> &'a str {
        let marker = format!("{} ", "#".repeat(level));
        let start = note
            .lines()
            .position(|l| {
                l.strip_prefix(&marker).is_some_and(|rest| {
                    rest.strip_prefix(name)
                        .is_some_and(|tail| tail.is_empty() || tail.starts_with([' ', ':']))
                })
            })
            .map(|i| note.lines().take(i).map(|l| l.len() + 1).sum())
            .unwrap_or_else(|| panic!("missing heading {marker}{name}"));
        let rest = &note[start..];
        // The heading line itself counts: starting at 0 cut every section short by the
        // heading's length (found by `v060_note_truth::missing_or_wrong_rows_are_reported`).
        let mut offset = rest.lines().next().map_or(0, |l| l.len() + 1);
        for line in rest.lines().skip(1) {
            let hashes = line.chars().take_while(|&c| c == '#').count();
            if (1..=level).contains(&hashes) && line.chars().nth(hashes) == Some(' ') {
                break;
            }
            offset += line.len() + 1;
        }
        &rest[..offset.min(rest.len())]
    }

    /// A section runs to the next heading of its level or higher and keeps its last line, also
    /// when it is the end of the note.
    #[test]
    fn section_keeps_its_whole_body() {
        let text = "# Title\n\n## Upgrade\n\n### Built\n\n| `ui` | 10 → 11 |\n| `vfx` | 7 → 8 |\n\n## Known issues\n\nNone.\n";
        assert_eq!(
            section(text, 3, "Built"),
            "### Built\n\n| `ui` | 10 → 11 |\n| `vfx` | 7 → 8 |\n\n"
        );
        assert!(section(text, 2, "Upgrade").ends_with("| `vfx` | 7 → 8 |\n\n"));
        assert_eq!(section(text, 2, "Known issues"), "## Known issues\n\nNone.\n");
    }

    /// Every `v<digits>` version on a line, so `v4 → v5` and `v1-v4` both count.
    fn versions_on(line: &str) -> impl Iterator<Item = u32> + '_ {
        line.split('v').filter_map(|tail| {
            let digits: String = tail.chars().take_while(|c| c.is_ascii_digit()).collect();
            if digits.is_empty() {
                None
            } else {
                digits.parse().ok()
            }
        })
    }

    /// The highest version the Upgrade section claims for a format must be the version the
    /// v0.5.0 shipped (a note that says `.ui.ron` v9 / `.seq.ron` v3 / `.fgiv` v4 while
    /// the candidate shipped v10 / v5 / v5 fails). Only the segment right after the format name
    /// counts, so a sibling format on the same line does not leak its version in. The code side
    /// is the frozen v0.5.0 table, not the live constants: the note records v0.5.0, and a later
    /// bump belongs in a later note (ADR-8208,
    /// `v060_note_truth::upgrade_draft_lists_the_code_versions`).
    #[test]
    fn upgrade_lists_shipped_format_versions() {
        let errors = format_version_errors(&note(), &frozen_v050_format_versions());
        assert!(errors.is_empty(), "{errors:#?}");
    }

    /// The release-note extension of each checked format and its row name in the format
    /// registry (`docs/formats/format-hashes.ron` and its frozen per-release copies).
    pub(super) const REGISTRY_NAMES: [(&str, &str); 3] =
        [(".ui.ron", "ui"), (".seq.ron", "sequence"), (".fgiv", "baked-gi")];

    /// The frozen format table of a release: `formats: { name: (version, hash) }`, only the
    /// version is read.
    #[derive(serde::Deserialize)]
    pub(super) struct VersionTable {
        /// Every registered format by its registry name.
        pub(super) formats: std::collections::BTreeMap<String, VersionRow>,
    }

    /// One registry row; the schema hash is not read.
    #[derive(serde::Deserialize)]
    pub(super) struct VersionRow {
        /// The format version.
        pub(super) version: u32,
    }

    /// Reads a format table (`docs/formats/format-hashes*.ron`) relative to the workspace root.
    pub(super) fn version_table(path: &str) -> VersionTable {
        let text = fs::read_to_string(root().join(path)).unwrap_or_else(|e| panic!("read {path}: {e}"));
        ron::from_str(&text).unwrap_or_else(|e| panic!("parse {path}: {e}"))
    }

    /// The versions v0.5.0 shipped, by format: the pinned table
    /// `docs/formats/format-hashes-v0.5.0.ron` (equal to `git show v0.5.0:docs/formats/format-hashes.ron`,
    /// never edited after the tag).
    fn frozen_v050_format_versions() -> [(&'static str, u32); 3] {
        let table = version_table("docs/formats/format-hashes-v0.5.0.ron");
        REGISTRY_NAMES.map(|(format, name)| {
            let row = table
                .formats
                .get(name)
                .unwrap_or_else(|| panic!("{name} is not in the frozen v0.5.0 table"));
            (format, row.version)
        })
    }

    /// The pinned literals and the frozen v0.5.0 table agree: both record what v0.5.0 shipped.
    #[test]
    fn frozen_v050_table_matches_shipped_at_v050() {
        assert_eq!(frozen_v050_format_versions(), SHIPPED_AT_V050);
    }

    /// The versions the code writes today, by format.
    pub(super) fn live_format_versions() -> [(&'static str, u32); 3] {
        [
            (".ui.ron", regia_ui::UI_RON_VERSION),
            (".seq.ron", regia_framework::sequencer::SEQUENCE_FORMAT_VERSION),
            (".fgiv", regia_asset::baked_gi::BAKED_GI_VERSION),
        ]
    }

    /// The highest version the Upgrade section claims for `format`, 0 if it names none.
    fn claimed_max(upgrade: &str, format: &str) -> u32 {
        upgrade
            .lines()
            .filter_map(|l| l.find(format).map(|i| &l[i..]))
            .flat_map(|tail| {
                let segment: String = tail.chars().take_while(|&c| c != ',' && c != ';').collect();
                versions_on(&segment).collect::<Vec<u32>>()
            })
            .max()
            .unwrap_or(0)
    }

    /// The format versions v0.5.0 ships, as its Upgrade section must state them. Pinned
    /// literals: a format bump after the tag moves the code constants, never the tagged note.
    pub(super) const SHIPPED_AT_V050: [(&str, u32); 3] = [(".ui.ron", 10), (".seq.ron", 5), (".fgiv", 5)];

    /// Whether the note still carries its DRAFT banner (the first line after the title).
    fn is_draft(note: &str) -> bool {
        note.lines()
            .skip(1)
            .map(str::trim)
            .find(|l| !l.is_empty())
            .is_some_and(|l| l.starts_with("DRAFT"))
    }

    /// Every format whose Upgrade claim differs from the version v0.5.0 ships; while the note
    /// is a draft, also every pinned version the code (`live`) no longer writes, so a pre-tag
    /// bump updates the note and the pin together.
    fn format_version_errors(note: &str, live: &[(&str, u32)]) -> Vec<String> {
        let upgrade = section(note, 2, "Upgrade");
        let draft = is_draft(note);
        let mut errors = Vec::new();
        for (format, pinned) in SHIPPED_AT_V050 {
            let max = claimed_max(upgrade, format);
            if max != pinned {
                errors.push(format!(
                    "{format}: the note's Upgrade section claims up to v{max}, v0.5.0 ships v{pinned}"
                ));
            }
            let code = live.iter().find(|(f, _)| *f == format).map(|&(_, v)| v);
            if draft
                && let Some(code) = code
                && code != pinned
            {
                errors.push(format!(
                    "{format}: the code writes v{code}, the draft note and SHIPPED_AT_V050 say v{pinned}; \
                     a bump before the tag updates both"
                ));
            }
        }
        errors
    }

    /// The note without its DRAFT banner, as it reads once v0.5.0 is tagged.
    fn tagged(note: &str) -> String {
        note.replacen(
            "DRAFT, not a tagged or gate-approved release.",
            "Tagged release.",
            1,
        )
    }

    /// The first format bump after the tag must not fail the gate, because the only "fix"
    /// would be rewriting a tagged
    /// note. A tagged note is checked against the versions v0.5.0 shipped, not the live code.
    #[test]
    fn format_versions_survive_a_post_tag_bump() {
        let bumped = live_format_versions().map(|(format, v)| (format, v + 1));
        let errors = format_version_errors(&tagged(&note()), &bumped);
        assert!(
            errors.is_empty(),
            "a post-tag format bump fails the tagged note: {errors:#?}"
        );
    }

    /// While the note is still a draft, a pre-tag bump the note has not caught up with is
    /// still reported.
    #[test]
    fn draft_note_still_catches_a_pre_tag_bump() {
        let text = note();
        if !is_draft(&text) {
            return; // tagged: the live-code comparison no longer applies
        }
        let bumped = live_format_versions().map(|(format, v)| (format, v + 1));
        assert_eq!(format_version_errors(&text, &bumped).len(), 3);
    }

    /// A tagged note that misstates a shipped version is still caught.
    #[test]
    fn tagged_note_with_a_wrong_version_fails() {
        let wrong = tagged(&note()).replace("`.ui.ron` v10", "`.ui.ron` v11");
        let errors = format_version_errors(&wrong, &live_format_versions());
        assert!(errors.iter().any(|e| e.starts_with(".ui.ron")), "{errors:#?}");
    }

    /// `editor.hot_reload` was removed and replaced by `agent.hot_reload` (a job)
    /// (ADR-5993); a strict agent client's method list breaks without a note.
    #[test]
    fn agent_protocol_documents_hot_reload_rename() {
        let text = note();
        let agent = section(&text, 3, "Agent protocol");
        assert!(
            agent.contains("agent.hot_reload"),
            "the Agent protocol section must name the new `agent.hot_reload` method"
        );
        assert!(
            agent.contains("editor.hot_reload"),
            "the Agent protocol section must say `editor.hot_reload` was removed"
        );
    }

    /// Every method the code refuses in a shipping build (`net_dev_only`, the lagcomp
    /// dev gate) must appear in the Changed list of shipping refusals. Bullets
    /// wrap across lines, so continuation lines are joined before matching.
    #[test]
    fn changed_lists_every_shipping_gated_net_method() {
        let flat = note().replace("\n  ", " ");
        for method in [
            "net.set_client_rate",
            "net.grant_relevance",
            "lagcomp.raycast",
            "lagcomp.rewound_shapes",
            "net.set_interp_delay",
            "net.force_correction",
        ] {
            assert!(
                flat.lines().any(|l| l.contains(method) && l.contains("refuse")),
                "{method} is refused in shipping builds but the note lists no such refusal"
            );
        }
    }

    /// `ModsLimits::max_pak_entry_bytes` folded into `max_file_bytes`: a
    /// public field removal that must appear under Upgrade.
    #[test]
    fn upgrade_documents_mods_limits_cap_fold() {
        let text = note();
        let upgrade = section(&text, 2, "Upgrade");
        assert!(
            upgrade.contains("max_pak_entry_bytes") && upgrade.contains("max_file_bytes"),
            "the Upgrade section must document the ModsLimits cap fold into max_file_bytes"
        );
    }

    /// A Known issue must not cite an ADR that has no heading in docs/decisions.md: mark
    /// it `ADR pending` instead (ADR-7200, for one, is only promised in the prose of ADR-7298).
    /// Bullets wrap across lines, so the whole item is checked.
    #[test]
    fn known_issue_adr_cites_resolve() {
        let text = note();
        let known = section(&text, 2, "Known issues");
        let decisions = fs::read_to_string(root().join("docs/decisions.md")).expect("read decisions.md");
        let mut item = String::new();
        let check = |item: &str| {
            if !item.contains("ADR-") {
                return;
            }
            for tail in item.split("ADR-") {
                let digits: String = tail.chars().take_while(|c| c.is_ascii_digit()).collect();
                if digits.is_empty() {
                    continue;
                }
                let heading = format!("## ADR-{digits}");
                let has_heading = decisions.lines().any(|l| {
                    l.starts_with(&heading)
                        && l.chars()
                            .nth(heading.chars().count())
                            .is_none_or(|c| !c.is_ascii_digit())
                });
                let marked_pending = item.contains("ADR pending");
                assert!(
                    has_heading || marked_pending,
                    "Known issue cites ADR-{digits}, which has no heading in docs/decisions.md: {item}"
                );
            }
        };
        for line in known.lines() {
            if line.starts_with("- ") {
                check(&item);
                item.clear();
            }
            item.push_str(line);
            item.push(' ');
        }
        check(&item);
    }

    /// The "DX12 without DXC crashes in FXC" known issue is fixed
    /// (ADR-5971): the Known issues section must not carry the crash claim, and the Fixed
    /// section must cite the fix.
    #[test]
    fn fxc_crash_is_fixed_not_a_known_issue() {
        let errors = fxc_errors(&note());
        assert!(errors.is_empty(), "{errors:#?}");
    }

    /// The FXC check over any note text.
    fn fxc_errors(note: &str) -> Vec<String> {
        let mut errors = Vec::new();
        if section(note, 2, "Known issues").contains("crashes in FXC") {
            errors.push(
                "the FXC stack-overflow crash is fixed at the candidate (ADR-5971); drop the stale known issue"
                    .to_string(),
            );
        }
        if !section(note, 2, "Fixed").contains("ADR-5971") {
            errors.push("the Fixed section must cite the FXC fix (ADR-5971)".to_string());
        }
        errors
    }

    /// A note that cites ADR-5971 only under Known issues (FXC's
    /// slowness) has not cited the fix; the cite must be in the Fixed section.
    #[test]
    fn fxc_fix_cite_outside_fixed_does_not_count() {
        let only_known = "# N\n\n## Fixed\n\n- Something else.\n\n## Known issues\n\n\
                          - FXC is slow; DXC stays recommended. (ADR-5971)\n";
        let errors = fxc_errors(only_known);
        assert!(
            errors.iter().any(|e| e.contains("Fixed section")),
            "an ADR-5971 cite under Known issues passed as the Fixed cite: {errors:#?}"
        );
    }

    /// Each method a shipping build refuses, with the `data.reason` it refuses with
    /// (`crates/regia_agent_world/src/net_lagcomp.rs` `dev_gate`, `net_interp.rs`, `net_predict.rs`
    /// and the contract table in `contract.rs`).
    const SHIPPING_REFUSALS: [(&str, &str); 6] = [
        ("net.set_client_rate", "net_dev_only"),
        ("net.grant_relevance", "net_dev_only"),
        ("net.set_interp_delay", "net_dev_only"),
        ("net.force_correction", "net_dev_only"),
        ("lagcomp.raycast", "lagcomp_dev_only"),
        ("lagcomp.rewound_shapes", "lagcomp_dev_only"),
    ];

    /// The `errors` list of `method`'s entry in the agent contract table, if it has one.
    fn contract_errors(contract: &str, method: &str) -> Option<Vec<String>> {
        let at = contract.find(&format!("\"{method}\","))?;
        let rest = &contract[at..];
        let open = rest.find("&[")? + 2;
        let close = open + rest[open..].find(']')?;
        Some(
            rest[open..close]
                .split(',')
                .map(|s| s.trim().trim_matches('"').to_string())
                .filter(|s| !s.is_empty())
                .collect(),
        )
    }

    /// The `*_dev_only` reason code a refusal bullet names first after `method`.
    fn refusal_code_after<'a>(line: &'a str, method: &str) -> Option<&'a str> {
        let after = &line[line.find(&format!("`{method}`"))? + method.len() + 2..];
        let end = after.find("_dev_only")? + "_dev_only".len();
        let start = after[..end]
            .rfind(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'))
            .map_or(0, |i| i + 1);
        Some(&after[start..end])
    }

    /// The Changed bullet said `lagcomp.raycast` and
    /// `lagcomp.rewound_shapes` refuse with `net_dev_only`; they refuse with
    /// `lagcomp_dev_only`, and a client matching the reason code is misled. Every refusal
    /// bullet that names a gated method must name that method's own code after it. The table
    /// is checked against the contract's error lists where the contract lists one.
    #[test]
    fn shipping_refusals_name_each_methods_reason_code() {
        let contract = fs::read_to_string(root().join("crates/regia_agent_core/src/contract.rs"))
            .expect("read contract.rs");
        let flat = note().replace("\n  ", " ");
        let mut errors = Vec::new();
        for (method, code) in SHIPPING_REFUSALS {
            if let Some(listed) = contract_errors(&contract, method)
                && listed.iter().any(|e| e.ends_with("_dev_only"))
                && !listed.iter().any(|e| e == code)
            {
                errors.push(format!(
                    "{method}: the contract lists {listed:?}, the table says {code}"
                ));
            }
            let bullets: Vec<&str> = flat
                .lines()
                .filter(|l| l.contains(&format!("`{method}`")) && l.contains("refuse"))
                .collect();
            if bullets.is_empty() {
                errors.push(format!("{method}: no refusal bullet names it"));
            }
            for line in bullets {
                let named = refusal_code_after(line, method);
                if named != Some(code) {
                    errors.push(format!(
                        "{method} refuses with {code}, the note says {named:?}: {line}"
                    ));
                }
            }
        }
        assert!(errors.is_empty(), "{errors:#?}");
    }

    /// The summary must not claim the Mobile Low golden misses the seam bar: it passes the
    /// seam/FLIP bars. Its re-bless is recorded in ADR-5993 item 12, so the summary must say it
    /// is re-blessed after approval and must no longer say it is held for review. Whitespace is
    /// flattened first
    /// so a wrapped phrase still matches.
    #[test]
    fn summary_records_mobile_low_golden_rebless() {
        let text = note();
        let summary = section(&text, 2, "What v0.5 delivers");
        let flat = summary.split_whitespace().collect::<Vec<_>>().join(" ");
        for stale in ["Mobile Low golden do not", "Mobile Low golden misses"] {
            assert!(
                !flat.contains(stale),
                "the summary misstates the Mobile Low golden's bar: {stale:?}"
            );
        }
        assert!(
            !flat.contains("held for owner review"),
            "the maintainers approved the Mobile Low golden re-bless (ADR-5993 item 12); the summary must not say it is held"
        );
        assert!(
            flat.contains("Mobile Low golden is re-blessed after the maintainers' approval"),
            "the summary must say the Mobile Low golden is re-blessed after the maintainers' approval"
        );
    }
}

/// Truth checks for the v0.6.0 upgrade note (`docs/releases/v0.6.0-upgrade-draft.md`, ADR-7724):
/// the v0.5.0 note's live-version checks, moved here once `.ui.ron` passed its v0.5.0
/// version (ADR-8208).
///
/// Every format whose registry version moved past its v0.5.0 version needs a row in the note's
/// "Format changes on the v0.6 line (built)" table that states the step (`10 → 11`), and every
/// format v0.5.0 did not have must be named in the Upgrade section.
#[cfg(test)]
mod v060_note_truth {
    use super::v050_note_truth::{
        REGISTRY_NAMES, VersionTable, live_format_versions, section, version_table,
    };

    /// The draft the release lead moves into the v0.6.0 note at the tag.
    const NOTE: &str = "docs/releases/v0.6.0-upgrade-draft.md";

    /// The heading of the table of format changes that have landed.
    const BUILT_TABLE: &str = "Format changes on the v0.6 line (built)";

    /// The draft, or `None` in a public export, which leaves it out (ADR-11157).
    fn note() -> Option<String> {
        regia_test_utils::internal_files::internal_text(NOTE)
    }

    /// The built-table row of `format`: a table line whose first cell is `` `format` ``.
    fn built_row<'a>(note: &'a str, format: &str) -> Option<&'a str> {
        let cell = format!("| `{format}` |");
        section(note, 3, BUILT_TABLE)
            .lines()
            .find(|l| l.starts_with(&cell))
    }

    /// Every way `note` misstates the registry's move from `shipped` to `live`: a bumped
    /// format with no built row stating `old → new`, and a new format the Upgrade section does
    /// not name.
    fn bump_errors(note: &str, shipped: &VersionTable, live: &VersionTable) -> Vec<String> {
        let upgrade = section(note, 2, "Upgrade");
        let mut errors = Vec::new();
        for (name, now) in &live.formats {
            match shipped.formats.get(name) {
                Some(then) if then.version != now.version => {
                    let step = format!("{} → {}", then.version, now.version);
                    if !built_row(note, name).is_some_and(|row| row.contains(&step)) {
                        errors.push(format!(
                            "{name}: v{} in v0.5.0, v{} now, but the \"{BUILT_TABLE}\" table has no `{name}` row \
                             stating {step}",
                            then.version, now.version
                        ));
                    }
                }
                Some(_) => {}
                None => {
                    if !upgrade.contains(&format!("`{name}`")) {
                        errors.push(format!(
                            "{name}: new since v0.5.0 (v{}), but the Upgrade section does not name `{name}`",
                            now.version
                        ));
                    }
                }
            }
        }
        errors
    }

    /// The note lists every format bump and every new format v0.6.0 shipped: the frozen
    /// v0.6.0 table (`docs/formats/format-hashes-v0.6.0.ron`, equal to `git show
    /// v0.6.0:docs/formats/format-hashes.ron`) against the frozen v0.5.0 table. The note is a
    /// record of what v0.6.0 shipped, and the live check is the v0.7 upgrade guide's
    /// (`v070_guide_truth`, ADR-10183), so a v0.7 bump does not turn this note red.
    #[test]
    fn upgrade_draft_lists_every_format_change_since_v050() {
        let Some(note) = note() else {
            return;
        };
        let errors = bump_errors(
            &note,
            &version_table("docs/formats/format-hashes-v0.5.0.ron"),
            &version_table("docs/formats/format-hashes-v0.6.0.ron"),
        );
        assert!(errors.is_empty(), "{errors:#?}");
    }

    /// The code-constant-against-note check, against this note: a format whose version moved
    /// past its v0.5.0 version has a built row stating the step to the version the code wrote
    /// when v0.6.0 shipped. That is the format's row in the frozen v0.6.0 table
    /// (`registry_rows_match_the_code_constants` held the rows equal to the code constants at
    /// the tag), not the live constants, so a later bump does not turn this record red; the live
    /// constants stay tied to the live registry below, and the live registry to the release
    /// baseline by `check-formats` (ADR-11358).
    #[test]
    fn upgrade_draft_lists_the_code_versions() {
        let Some(text) = note() else {
            return;
        };
        let shipped = version_table("docs/formats/format-hashes-v0.5.0.ron");
        let v060 = version_table("docs/formats/format-hashes-v0.6.0.ron");
        let mut errors = Vec::new();
        for (format, name) in REGISTRY_NAMES {
            let code = v060.formats.get(name).map_or(0, |row| row.version);
            let then = shipped.formats.get(name).map_or(0, |row| row.version);
            if code == then {
                continue;
            }
            let step = format!("{then} → {code}");
            if !built_row(&text, name).is_some_and(|row| row.contains(&step)) {
                errors.push(format!(
                    "{format}: the code writes v{code}, v0.5.0 shipped v{then}; the note needs a `{name}` row stating {step}"
                ));
            }
        }
        assert!(errors.is_empty(), "{errors:#?}");
    }

    /// The registry rows the checks read are the code constants (so the registry check above is
    /// the live code's truth for these formats, too).
    #[test]
    fn registry_rows_match_the_code_constants() {
        let live = version_table("docs/formats/format-hashes.ron");
        for ((format, code), (_, name)) in live_format_versions().into_iter().zip(REGISTRY_NAMES) {
            let registered = live.formats.get(name).map(|row| row.version);
            assert_eq!(registered, Some(code), "{format}: registry row `{name}`");
        }
    }

    /// The check fires: a note without the `ui` row, a row with the wrong step, and a new
    /// format the note does not name are each reported.
    #[test]
    fn missing_or_wrong_rows_are_reported() {
        let table = |rows: &[(&str, u32)]| VersionTable {
            formats: rows
                .iter()
                .map(|&(name, version)| (name.to_string(), super::v050_note_truth::VersionRow { version }))
                .collect(),
        };
        let shipped = table(&[("ui", 10), ("vfx", 7), ("bake", 2)]);
        let live = table(&[("ui", 11), ("vfx", 8), ("bake", 2), ("glyphs", 1)]);
        let good = "## Upgrade\n\n### Format changes on the v0.6 line (built)\n\n| Format | Step |\n|---|---|\n\
                    | `ui` | 10 → 11 |\n| `vfx` | 7 → 8 |\n\nNew formats: `glyphs`.\n";
        assert!(bump_errors(good, &shipped, &live).is_empty());
        let no_ui = good.replace("| `ui` | 10 → 11 |\n", "");
        let wrong = good.replace("7 → 8", "6 → 7");
        let unnamed = good.replace("`glyphs`", "glyphs");
        let first = |text: &str| bump_errors(text, &shipped, &live);
        assert!(first(&no_ui)[0].starts_with("ui:"), "{:?}", first(&no_ui));
        assert!(first(&wrong)[0].starts_with("vfx:"), "{:?}", first(&wrong));
        assert!(first(&unnamed)[0].starts_with("glyphs:"), "{:?}", first(&unnamed));
        // A row in the planned table does not count: the step must be in the built table.
        let planned = no_ui.replace("New formats", "### Planned\n\n| `ui` | 10 → 11 |\n\nNew formats");
        assert_eq!(first(&planned).len(), 1, "{:?}", first(&planned));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL: &str = "# Fragment: alpha\n\nIntro text.\n\n## New\n\n- **Thing.** First line\n  continued here.\n- Second item.\n\n### Rendering\n\n- Draw call fix.\n\n## Changed\n\n- Changed one.\n\n## Fixed\n\n- Fixed one.\n\n## Upgrade\n\n- `Foo` gains a field `bar`; struct literals need `..Default::default()`.\n\n  A second paragraph of the same item.\n- No API changes.\n\n## Known issues\n\nNone.\n";

    #[test]
    fn parses_sections_items_and_areas() {
        let f = parse_fragment("alpha", FULL);
        assert_eq!(f.title.as_deref(), Some("Fragment: alpha"));
        assert_eq!(f.items(&Kind::New).len(), 3);
        assert_eq!(
            f.items(&Kind::New)[0].text,
            "- **Thing.** First line\n  continued here."
        );
        assert_eq!(f.items(&Kind::New)[2].area, "Rendering");
        assert_eq!(f.items(&Kind::Upgrade).len(), 2);
        assert!(f.items(&Kind::Upgrade)[0].text.contains("A second paragraph"));
        assert_eq!(f.items(&Kind::Known)[0].text, "None.");
    }

    #[test]
    fn code_fences_hide_headings_and_stay_whole() {
        let t = "# t\n\n## Upgrade\n\n- Migrate:\n  ```toml\n  ## not a heading\n\n  - not a bullet\n  ```\n- Next.\n\n## Known issues\n\n- x\n";
        let f = parse_fragment("a", t);
        let up = f.items(&Kind::Upgrade);
        assert_eq!(up.len(), 2);
        assert!(up[0].text.contains("## not a heading") && up[0].text.contains("- not a bullet"));
        assert_eq!(f.items(&Kind::Known).len(), 1);
    }

    #[test]
    fn lint_reports_missing_sections() {
        let f = parse_fragment("beta", "# Beta\n\n## Fixed\n\n- One.\n");
        let rules = lint_fragment("docs/releases/unreleased/beta.md", &f, false);
        assert!(rules.contains(&"missing-heading: ## Upgrade".to_string()));
        assert!(rules.contains(&"missing-heading: ## Known issues".to_string()));
        assert!(!rules.iter().any(|r| r.contains("New, ## Changed")));
        let none = parse_fragment("gamma", "# G\n\n## Upgrade\n\n- x\n\n## Known issues\n\n- y\n");
        assert!(
            lint_fragment("docs/releases/unreleased/gamma.md", &none, false)
                .contains(&"missing-heading: ## New, ## Changed or ## Fixed".to_string())
        );
        let notitle = parse_fragment("d", "## New\n\n- a\n");
        assert!(
            lint_fragment("docs/releases/unreleased/d.md", &notitle, false)
                .contains(&"missing-title".to_string())
        );
    }

    #[test]
    fn empty_upgrade_next_to_a_snapshot_change_is_a_finding() {
        let f = parse_fragment(
            "e",
            "# E\n\n## New\n\n- a\n\n## Upgrade\n\n- No API changes.\n\n## Known issues\n\n- None.\n",
        );
        let rules = lint_fragment("docs/releases/unreleased/e.md", &f, true);
        assert!(rules.iter().any(|r| r.starts_with("empty-upgrade")));
        assert!(
            !lint_fragment("docs/releases/unreleased/e.md", &f, false)
                .iter()
                .any(|r| r.starts_with("empty-upgrade"))
        );
        let real = parse_fragment(
            "e",
            "# E\n\n## New\n\n- a\n\n## Upgrade\n\n- `Foo` gains `bar`.\n\n## Known issues\n\n- None.\n",
        );
        assert!(lint_fragment("docs/releases/unreleased/e.md", &real, true).is_empty());
    }

    #[test]
    fn empty_claims_are_strict() {
        assert!(is_empty_claim("None."));
        assert!(is_empty_claim("- No API changes. Tests only."));
        assert!(is_empty_claim("No host-visible API changes."));
        assert!(!is_empty_claim("None host-visible (`button_order` is private)."));
        assert!(!is_empty_claim("No API removed. Hosts must now call init."));
        assert!(!is_empty_claim("No API removed: `Foo` gains a field."));
        assert!(!is_empty_claim("`Foo` gains a field."));
    }

    #[test]
    fn naming_rule() {
        assert!(naming_problem("docs/releases/unreleased/my-lane.md").is_none());
        assert!(naming_problem("docs/releases/unreleased/v0.2.15-my-lane.md").is_some());
        assert!(naming_problem("docs/releases/unreleased/My_Lane.md").is_some());
        assert!(naming_problem("docs/releases/v0.1.28-my-lane.md").is_none());
        assert!(naming_problem("docs/releases/v0.1.21-open-kit.md").is_some());
        assert!(naming_problem("docs/releases/fragments/v0.2.14/v0.1.28-a.md").is_none());
        assert!(naming_problem("docs/releases/fragments/latest/a.md").is_some());
    }

    /// ADR-7624: a root fragment may carry its release, `v<major>.<minor>.<patch>-<lane>.md`; the legacy
    /// `v0.1.28-` form keeps working, and a bad lane or a malformed version is still a finding.
    #[test]
    fn naming_rule_accepts_a_semver_prefix() {
        assert!(naming_problem("docs/releases/v0.5.1-ai-runtime-fixes.md").is_none());
        assert!(naming_problem("docs/releases/v0.5.1-w9-arc-device-churn.md").is_none());
        assert!(naming_problem("docs/releases/v10.22.333-a.md").is_none());
        assert!(naming_problem("docs/releases/fragments/v0.5.1/v0.5.1-a.md").is_none());
        // Still accepted: the legacy form.
        assert!(naming_problem("docs/releases/v0.1.28-my-lane.md").is_none());
        // Bad: an invalid name after a good prefix.
        assert!(naming_problem("docs/releases/v0.5.1-My_Lane.md").is_some());
        assert!(naming_problem("docs/releases/v0.5.1-.md").is_some());
        assert!(naming_problem("docs/releases/fragments/v0.5.1/v0.5.1-Bad.md").is_some());
        // Bad: a stale version prefix (before the first versioned release, ADR-7684), the legacy one apart.
        assert!(naming_problem("docs/releases/v0.5.0-lane.md").is_some());
        assert!(naming_problem("docs/releases/v0.4.9-lane.md").is_some());
        assert!(naming_problem("docs/releases/v0.1.27-lane.md").is_some());
        // Bad: not a version prefix.
        assert!(naming_problem("docs/releases/v0.5-lane.md").is_some());
        assert!(naming_problem("docs/releases/v0.5.x-lane.md").is_some());
        assert!(naming_problem("docs/releases/v0.5.1lane.md").is_some());
        assert!(naming_problem("docs/releases/vx.5.1-lane.md").is_some());
        assert!(naming_problem("docs/releases/lane.md").is_some());
        // An unreleased fragment still carries no version.
        assert!(naming_problem("docs/releases/unreleased/v0.5.1-lane.md").is_some());
    }

    #[test]
    fn range_selection() {
        let diff = "A\tdocs/releases/v0.1.28-a.md\nA\tdocs/releases/unreleased/b.md\nM\tdocs/releases/v0.1.28-c.md\n\
                    A\tdocs/releases/v0.2.14-draft.md\nA\tdocs/releases/v0.2.13.md\nA\tdocs/releases/README.md\n\
                    A\tdocs/releases/fragments/v0.2.14/v0.1.28-m.md\nD\tdocs/releases/v0.1.28-m.md\n\
                    A\tdocs/other.md\nA\tdocs/releases/v0.1.28-a.md\n";
        assert_eq!(
            select_fragments(diff, false),
            vec!["docs/releases/unreleased/b.md", "docs/releases/v0.1.28-a.md"]
        );
        let with_modified = select_fragments(diff, true);
        assert!(with_modified.contains(&"docs/releases/v0.1.28-c.md".to_string()));
        assert!(!is_fragment_path("docs/releases/v0.2.13-draft.md"));
        assert!(!is_fragment_path("docs/releases/LAUNCH-template.md"));
        // A weekly's note goes by its date, and so does the folder of its used fragments (ADR-16714).
        assert!(!is_fragment_path("docs/releases/2026.12.24.md"));
        let archived = |tag: &str| naming_problem(&format!("docs/releases/fragments/{tag}/lane.md"));
        assert_eq!(archived("2026.12.24"), None);
        assert!(archived("2026.12.32").is_some_and(|p| p.contains("not a release tag")));
    }

    /// ADR-12355: the section map and the runbook next to a release note are not fragments, so the lint does
    /// not ask them for release-note sections; a release fragment that only ends the same way still is one.
    #[test]
    fn release_companions_are_not_fragments() {
        assert!(!is_fragment_path("docs/releases/v0.5.0-section-map.md"));
        assert!(!is_fragment_path("docs/releases/v0.6.0-section-map.md"));
        assert!(!is_fragment_path("docs/releases/v0.5.0-runbook.md"));
        assert!(!is_fragment_path("docs/releases/v0.6.0-upgrade-draft.md"));
        assert!(is_fragment_path("docs/releases/v0.1.28-tag-runbook.md"));
        assert!(is_fragment_path("docs/releases/v0.9.0-v09-section-map.md"));
        assert!(is_fragment_path("docs/releases/v0.6.0-lane.md"));
        let diff = "A\tdocs/releases/v0.6.0-section-map.md\nA\tdocs/releases/v0.6.0-lane.md\n";
        assert_eq!(
            select_fragments(diff, false),
            vec!["docs/releases/v0.6.0-lane.md"]
        );
    }

    /// One `git log --full-history --diff-merges=first-parent --name-status --no-renames --format=@@%H %P`
    /// listing, newest first: an archive move, a roll-up merge of two lanes, the merge of lane `a` (whose
    /// snapshot change sits in a commit other than the fragment's), lane `a`'s two commits and lane `b`'s
    /// commit, and the root commit.
    const HISTORY: &str = "@@a1 r9\n\
        A\tdocs/releases/fragments/v0.2.14/v0.1.28-a.md\n\
        A\tdocs/releases/fragments/v0.2.14/v0.1.28-b.md\n\
        D\tdocs/releases/v0.1.28-a.md\n\
        D\tdocs/releases/v0.1.28-b.md\n\
        @@r9 i8 l7\n\
        A\tdocs/releases/v0.1.28-a.md\n\
        A\tdocs/releases/v0.1.28-b.md\n\
        M\tdocs/api-snapshots/regia_core.txt\n\
        @@m6 i5 a4\n\
        A\tdocs/releases/v0.1.28-a.md\n\
        M\tdocs/api-snapshots/regia_core.txt\n\
        @@a4 a3\n\
        A\tdocs/releases/v0.1.28-a.md\n\
        @@a3 i5\n\
        M\tdocs/api-snapshots/regia_core.txt\n\
        @@b2 i1\n\
        A\tdocs/releases/v0.1.28-b.md\n\
        A\tdocs/releases/README.md\n\
        @@i1\n\
        A\tdocs/releases/README.md\n\
        A\tdocs/api-snapshots/regia_core.txt\n";

    #[test]
    fn history_parses_parents_snapshots_and_fragment_additions() {
        let commits = parse_history(HISTORY);
        assert_eq!(commits.len(), 7);
        assert_eq!(commits[0].parents, 1);
        assert_eq!(commits[0].added, vec!["v0.1.28-a.md", "v0.1.28-b.md"]);
        assert!(!commits[0].snapshot_changed);
        assert_eq!(commits[1].parents, 2);
        assert!(commits[1].snapshot_changed);
        assert!(commits[4].snapshot_changed && commits[4].added.is_empty());
        // README.md is not a fragment.
        assert_eq!(commits[5].added, vec!["v0.1.28-b.md"]);
        assert_eq!(commits[6].parents, 0);
        assert!(commits[6].added.is_empty());
    }

    /// ADR-12355: the roll-up merge changed a snapshot, but only lane `a` did. Lane `b`'s fragment is charged to
    /// its own commit (no snapshot change), lane `a`'s to its merge (whose first-parent diff holds the snapshot
    /// change made in another commit of the lane), and the archive copies keep the same answers.
    #[test]
    fn snapshot_changes_are_charged_to_the_lane_not_the_roll_up() {
        let snaps = attribute_snapshots(&parse_history(HISTORY)).expect("full history");
        assert_eq!(snaps.get("v0.1.28-a.md"), Some(&true));
        assert_eq!(snaps.get("v0.1.28-b.md"), Some(&false));
        assert_eq!(snaps.len(), 2);
    }

    /// ADR-12355: a squashed or cut history (a root commit adds the fragments) is an error, not a pass.
    #[test]
    fn a_squashed_history_is_an_error() {
        let squashed = "@@s1\nA\tdocs/releases/v0.1.28-a.md\nA\tdocs/api-snapshots/regia_core.txt\n";
        let err = attribute_snapshots(&parse_history(squashed)).expect_err("squashed history");
        assert!(err.to_string().contains("root commit"), "{err}");
        // A root commit that adds a fragment some later commit also adds is fine: the later one answers.
        let readded = "@@c2 c1\nA\tdocs/releases/v0.1.28-a.md\n@@c1\nA\tdocs/releases/v0.1.28-a.md\n\
                       A\tdocs/api-snapshots/regia_core.txt\n";
        let snaps = attribute_snapshots(&parse_history(readded)).expect("re-added");
        assert_eq!(snaps.get("v0.1.28-a.md"), Some(&false));
    }

    /// ADR-12355: `--check` in a tree without git history fails instead of skipping the empty-upgrade rule, and
    /// passes with `--no-snapshot-rule`, which names the rule as off.
    #[test]
    fn check_without_history_fails_unless_the_rule_is_turned_off() {
        let root = regia_test_utils::unique_temp_dir("release-notes-nogit");
        std::fs::create_dir_all(root.join(RELEASES)).expect("fixture dir");
        std::fs::write(
            root.join(RELEASES).join("v0.1.28-a.md"),
            "# A\n\n## Fixed\n\n- One.\n\n## Upgrade\n\n- No API changes.\n\n## Known issues\n\n- None.\n",
        )
        .expect("fixture fragment");
        let mut args = Args {
            from: None,
            to: None,
            tag: None,
            snapshot: None,
            out: None,
            include_modified: false,
            check: true,
            write_baseline: false,
            no_snapshot_rule: false,
            archive: false,
        };
        // The temp dir is normally outside any repository; if a host puts it inside one, git finds that history
        // and the no-history half of the test does not apply.
        let in_repo = git(&root, &["rev-parse", "--git-dir"]).is_ok();
        if !in_repo {
            let err = run(&root, &args).expect_err("no history");
            assert!(format!("{err:#}").contains("--no-snapshot-rule"), "{err:#}");
        }
        args.no_snapshot_rule = true;
        let code = run(&root, &args).expect("rule off");
        assert_eq!(format!("{code:?}"), format!("{:?}", ExitCode::SUCCESS));
        std::fs::remove_dir_all(&root).expect("remove fixture");
    }

    fn two_fragments() -> Vec<Fragment> {
        vec![
            parse_fragment(
                "b-lane",
                "# B\n\n## New\n\n- Shared item.\n- B only.\n\n## Upgrade\n\n- `Foo` gains `bar`.\n\n## Known issues\n\n- None.\n",
            ),
            parse_fragment(
                "a-lane",
                "# A\n\n## New\n\n### Rendering\n\n- Shared item.\n\n## New\n\n- Shared item.\n\n## Upgrade\n\n- `Foo` gains `bar`.\n- No API changes.\n\n## Known issues\n\n- Slow on Adreno: see ADR-1.\n",
            ),
        ]
    }

    #[test]
    fn duplicates_merge_and_counts_match() {
        let info = NoteInfo {
            from: "v0.2.13".into(),
            to: "HEAD".into(),
            tag: Some("v0.2.14".into()),
            weekly: None,
        };
        let note = build_note(&two_fragments(), &info);
        assert!(note.errors.is_empty(), "{:?}", note.errors);
        assert_eq!(note.expected_items, note.written_items);
        assert_eq!(note.expected_items, 9);
        // The identical General item is merged across both fragments; the Rendering one is its own area.
        assert!(note.text.contains("- Shared item. <!-- src: a-lane, b-lane -->"));
        assert!(
            note.text
                .contains("- `Foo` gains `bar`. <!-- src: a-lane, b-lane -->")
        );
        assert!(note.text.contains("<!-- none: a-lane -->") || note.text.contains("<!-- none: b-lane -->"));
        assert!(note.text.starts_with("# Regia Engine v0.2.14 (draft)"));
        assert!(note.text.contains("## Upgrade: host changes since v0.2.13"));
    }

    #[test]
    fn upgrade_and_known_items_survive_verbatim() {
        let item = "- `Foo` gains a field `bar`; struct literals need `..Default::default()`.\n\n  A second paragraph of the same item.";
        let f = parse_fragment("alpha", FULL);
        let note = build_note(&[f], &NoteInfo::default());
        assert!(note.errors.is_empty(), "{:?}", note.errors);
        assert!(note.text.contains(item));
    }

    #[test]
    fn output_is_deterministic_and_order_independent() {
        let info = NoteInfo::default();
        let mut frags = two_fragments();
        let a = build_note(&frags, &info).text;
        frags.reverse();
        assert_eq!(a, build_note(&frags, &info).text);
        assert!(!a.contains("20"), "no dates or years in the output: {a}");
    }

    #[test]
    fn a_dropped_item_is_a_count_mismatch() {
        let note = build_note(&two_fragments(), &NoteInfo::default());
        let tampered = note.text.replace("<!-- src: b-lane -->", "");
        let names: BTreeSet<String> = ["a-lane", "b-lane"].iter().map(|s| s.to_string()).collect();
        assert!(count_attributions(&tampered, &names) < note.expected_items);
        let quoted = format!("{}\n<!-- src: ... -->\n", note.text);
        assert_eq!(count_attributions(&quoted, &names), note.expected_items);
    }

    #[test]
    fn baseline_splits_old_and_new() {
        let base = parse_baseline("# c\nold.md\tmissing-title\n");
        let found = vec![
            ("old.md".to_string(), "missing-title".to_string()),
            ("new.md".to_string(), "missing-title".to_string()),
        ];
        let (old, new) = split_findings(&found, &base);
        assert_eq!(old.len(), 1);
        assert_eq!(new, vec![("new.md".to_string(), "missing-title".to_string())]);
    }

    /// A fragment with every section, for a workspace with no git repository.
    const WHOLE: &str =
        "# Lane\n\n## New\n\n- One.\n\n## Upgrade\n\n- No API change.\n\n## Known issues\n\n- None.\n";

    /// The workspace root: the xtask manifest sits one level below it.
    fn workspace_root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
    }

    /// `--check` for a temp workspace: it has no git history, so the empty-upgrade rule (which reads the
    /// history) is off, as `--no-snapshot-rule` sets it; the name and section rules still run.
    fn check_args() -> Args {
        Args {
            from: None,
            to: None,
            tag: None,
            out: None,
            include_modified: false,
            check: true,
            write_baseline: false,
            archive: false,
            no_snapshot_rule: true,
            snapshot: None,
        }
    }

    /// Writes `text` to `<root>/docs/releases/<name>` (the folders are created), atomically.
    fn fragment(root: &Path, name: &str, text: &str) {
        let dir = root.join(RELEASES);
        std::fs::create_dir_all(&dir).expect("docs/releases");
        let path = dir.join(name);
        let temp = dir.join(format!("{name}.tmp"));
        std::fs::write(&temp, text).expect("write fragment");
        std::fs::rename(&temp, &path).expect("publish fragment");
    }

    /// KI-TD-023 (ADR-11166): a root fragment named for a release before [`FIRST_VERSIONED`] is quiet
    /// in `--check`. The name rule still tells it from the accepted names, the lint no longer counts
    /// it: the eight files are historical (`v0.1.19-eyes-bind-poses.md` to `v0.2.3-red-rouge.md`) and
    /// their finding sat in the baseline as noise.
    #[test]
    fn an_old_root_fragment_is_quiet() {
        // The name rule itself is unchanged (ADR-7684): the old prefix is not an accepted name.
        assert!(naming_problem("docs/releases/v0.1.24-lane.md").is_some());
        // A release note is not a fragment at all.
        assert!(!is_fragment_path("docs/releases/v0.1.24.md"));
        let f = parse_fragment("v0.1.24-lane", WHOLE);
        assert!(lint_fragment("docs/releases/v0.1.24-lane.md", &f, false).is_empty());
        let root = regia_test_utils::unique_temp_dir("release-notes-old-root");
        fragment(&root, "v0.1.24-lane.md", WHOLE);
        assert_eq!(
            run(&root, &check_args()).expect("--check runs"),
            ExitCode::SUCCESS
        );
        // The committed old fragments are quiet about their names too.
        for name in [
            "v0.1.19-eyes-bind-poses.md",
            "v0.1.20-lod-tiers.md",
            "v0.1.21-open-kit.md",
        ] {
            assert!(is_old_root_version(&format!("docs/releases/{name}")), "{name}");
            assert!(
                old_root_problem(&format!("docs/releases/{name}")).is_none(),
                "{name}"
            );
        }
        assert!(!is_old_root_version("docs/releases/v0.5.1-lane.md"));
        assert!(!is_old_root_version("docs/releases/v0.1.28-lane.md"));
        assert!(!is_old_root_version("docs/releases/unreleased/lane.md"));
        // A bad fragment slug under an old version is still a finding.
        let bad = old_root_problem("docs/releases/v0.1.24-My_Lane.md").expect("a bad lane is named");
        assert!(bad.contains("lane name"), "{bad}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// KI-TD-023: a fragment named for the version under test is still checked, section by section.
    #[test]
    fn a_current_fragment_with_a_missing_section_still_fails() {
        let name = format!("v{}-lane.md", env!("CARGO_PKG_VERSION"));
        let path = format!("docs/releases/{name}");
        assert!(naming_problem(&path).is_none(), "{path}");
        assert!(is_fragment_path(&path));
        let text = "# Lane\n\n## New\n\n- One.\n";
        let f = parse_fragment(&name, text);
        let rules = lint_fragment(&path, &f, false);
        assert!(
            rules.contains(&"missing-heading: ## Upgrade".to_string()),
            "{rules:?}"
        );
        assert!(
            rules.contains(&"missing-heading: ## Known issues".to_string()),
            "{rules:?}"
        );
        let root = regia_test_utils::unique_temp_dir("release-notes-current");
        fragment(&root, &name, text);
        assert_eq!(
            run(&root, &check_args()).expect("--check runs"),
            ExitCode::FAILURE
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// KI-TD-023: the baseline holds no stale-version naming line any more; each of its lines is a finding
    /// the lint still produces for a committed fragment.
    #[test]
    fn the_baseline_no_longer_lists_the_old_root_names() {
        let root = workspace_root();
        let text = std::fs::read_to_string(root.join(BASELINE)).expect("read the baseline");
        let stale: Vec<&str> = text
            .lines()
            .filter(|line| line.contains("naming: a root fragment is named"))
            .collect();
        assert!(stale.is_empty(), "{stale:#?}");
        let baseline = parse_baseline(&text);
        assert!(!baseline.is_empty());
        for (file, rule) in &baseline {
            let path = format!("docs/releases/{file}");
            let fragment_text =
                std::fs::read_to_string(root.join(&path)).unwrap_or_else(|err| panic!("read {path}: {err}"));
            let frag = parse_fragment(&fragment_name(&path), &fragment_text);
            assert!(
                lint_fragment(&path, &frag, false).contains(rule),
                "the baseline lists `{file}: {rule}`, which the lint no longer reports"
            );
        }
    }
}

/// Truth checks for the v0.7 upgrade guide (`docs/guide/upgrade-v07.md`, format batch 2, ADR-10183). Every format
/// whose version moved past its v0.6.0 version has a guide table row whose first cell starts with the format's name
/// and which states the step (`13 → 14`), and every format v0.6.0 did not have is named in the guide. The guide is a
/// record of what the v0.7 line shipped, so it is checked against the frozen v0.7.2 table
/// (`docs/formats/format-hashes-v0.7.2.ron`), and the live check is the v0.8 guide's (`v080_guide_truth`,
/// ADR-11276). A later format bump does not turn this guide red.
#[cfg(test)]
mod v070_guide_truth {
    use std::fs;
    use std::path::Path;

    use super::v050_note_truth::{VersionTable, version_table};

    /// The upgrade guide of format batch 2.
    const GUIDE: &str = "docs/guide/upgrade-v07.md";

    fn guide() -> String {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        fs::read_to_string(root.join(GUIDE)).expect("read the v0.7 upgrade guide")
    }

    /// Every way `guide` misstates the registry's move from `shipped` (v0.6.0) to `live`.
    fn guide_errors(guide: &str, shipped: &VersionTable, live: &VersionTable) -> Vec<String> {
        guide_errors_in(GUIDE, "v0.6.0", guide, shipped, live)
    }

    /// Every way the guide `text` (at `path`) misstates the registry's move from `shipped` (the release named
    /// `since`) to `live`. Shared with the v0.8 guide's check.
    pub(super) fn guide_errors_in(
        path: &str,
        since: &str,
        guide: &str,
        shipped: &VersionTable,
        live: &VersionTable,
    ) -> Vec<String> {
        let mut errors = Vec::new();
        for (name, now) in &live.formats {
            match shipped.formats.get(name) {
                Some(then) if then.version != now.version => {
                    let cell = format!("| `{name}`");
                    let step = format!("{} → {}", then.version, now.version);
                    if !guide.lines().any(|l| l.starts_with(&cell) && l.contains(&step)) {
                        errors.push(format!(
                            "{name}: v{} in {since}, v{} now, but {path} has no `{name}` table row stating {step}",
                            then.version, now.version
                        ));
                    }
                }
                Some(_) => {}
                None => {
                    if !guide.contains(&format!("`{name}`")) {
                        errors.push(format!(
                            "{name}: new since {since} (v{}), but {path} does not name `{name}`",
                            now.version
                        ));
                    }
                }
            }
        }
        errors
    }

    /// The guide states every format step and names every new format the v0.7 line shipped (v0.6.0 to the frozen
    /// v0.7.2 table, the last v0.7.x release).
    #[test]
    fn the_v07_guide_lists_every_format_change_since_v060() {
        let errors = guide_errors(
            &guide(),
            &version_table("docs/formats/format-hashes-v0.6.0.ron"),
            &version_table("docs/formats/format-hashes-v0.7.2.ron"),
        );
        assert!(errors.is_empty(), "{errors:#?}");
    }

    /// The check fires: a missing row, a wrong step and an unnamed new format are each reported, and a row for a
    /// longer name does not count for a shorter one.
    #[test]
    fn missing_or_wrong_guide_rows_are_reported() {
        let table = |rows: &[(&str, u32)]| VersionTable {
            formats: rows
                .iter()
                .map(|&(name, version)| (name.to_string(), super::v050_note_truth::VersionRow { version }))
                .collect(),
        };
        let shipped = table(&[("scene", 13), ("decal", 2), ("bake", 3)]);
        let live = table(&[("scene", 14), ("decal", 3), ("bake", 3), ("gait", 1)]);
        let good = "| Format | Step |\n|---|---|\n| `scene` (`.level.ron`) | 13 → 14 | text |\n\
                    | `decal` | 2 → 3 |\n\nNew: `gait`.\n";
        assert!(guide_errors(good, &shipped, &live).is_empty());
        let first = |text: &str| guide_errors(text, &shipped, &live);
        let no_scene = good.replace("| `scene` (`.level.ron`) | 13 → 14 | text |\n", "");
        assert!(
            first(&no_scene)[0].starts_with("scene:"),
            "{:?}",
            first(&no_scene)
        );
        let wrong = good.replace("2 → 3", "1 → 2");
        assert!(first(&wrong)[0].starts_with("decal:"), "{:?}", first(&wrong));
        let unnamed = good.replace("`gait`", "gait");
        assert!(first(&unnamed)[0].starts_with("gait:"), "{:?}", first(&unnamed));
        let longer = good.replace("| `decal` |", "| `decal-ron` |");
        assert!(first(&longer)[0].starts_with("decal:"), "{:?}", first(&longer));
    }
}

/// Truth checks for the v0.8 upgrade guide (`docs/guide/upgrade-v08.md`, ADR-11276). Every format whose version
/// moved past the frozen v0.7.2 table has a guide table row whose first cell starts with the format's name and which
/// states the step (`14 → 15`), and every format v0.7.2 did not have is named in the guide. The guide is a record of
/// what v0.8.0 shipped, so it is checked against the frozen v0.8.0 table (`docs/formats/format-hashes-v0.8.0.ron`,
/// ADR-11358), and a later format bump does not turn it red. Same rules as
/// `v070_guide_truth`.
#[cfg(test)]
mod v080_guide_truth {
    use std::fs;
    use std::path::Path;

    use super::v050_note_truth::version_table;
    use super::v070_guide_truth::guide_errors_in;

    /// The v0.8 upgrade guide.
    const GUIDE: &str = "docs/guide/upgrade-v08.md";

    /// The release the guide upgrades from: the last v0.7.x tag.
    const SINCE: &str = "docs/formats/format-hashes-v0.7.2.ron";

    /// The release the guide upgrades to: v0.8.0, whose table records the minor release (ADR-11358).
    const UNTIL: &str = "docs/formats/format-hashes-v0.8.0.ron";

    fn guide() -> String {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        fs::read_to_string(root.join(GUIDE)).expect("read the v0.8 upgrade guide")
    }

    /// The guide states every format step and names every new format v0.8.0 shipped.
    #[test]
    fn the_v08_guide_lists_every_format_change_since_v072() {
        let errors = guide_errors_in(
            GUIDE,
            "v0.7.2",
            &guide(),
            &version_table(SINCE),
            &version_table(UNTIL),
        );
        assert!(errors.is_empty(), "{errors:#?}");
    }

    /// The minor-release guide and patch-release notes cover consecutive frozen tables.
    #[test]
    fn the_v08_guides_cover_the_check_formats_baseline() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let source = fs::read_to_string(root.join("src/check_formats.rs")).expect("read check_formats.rs");
        assert!(source.contains(&format!("const V080_BASELINE: &str = \"{UNTIL}\";")));
        let patch = "docs/formats/format-hashes-v0.8.1.ron";
        assert!(source.contains(&format!("const V081_BASELINE: &str = \"{patch}\";")));
        let notes = "docs/releases/v0.8.1.md";
        let text = fs::read_to_string(root.join("..").join(notes)).expect("read patch release notes");
        let errors = guide_errors_in(
            notes,
            "v0.8.0",
            &text,
            &version_table(UNTIL),
            &version_table(patch),
        );
        assert!(errors.is_empty(), "{errors:#?}");
        assert!(
            guide().contains("v0.7.2"),
            "{GUIDE} does not say it upgrades from v0.7.2"
        );
    }
}

/// Truth checks for the weekly upgrade guide (`docs/guide/upgrade-weekly.md`, ADR-17238), which covers the move from
/// v0.9.1 to the first dated weekly tag:
///
/// - every format whose version in the live table (`docs/formats/format-hashes.ron`, which `cargo xtask check-formats`
///   holds equal to the code) moved past the frozen v0.9.1 table has a guide table row stating the step, and every
///   format v0.9.1 did not have is named (same rules as `v070_guide_truth`);
/// - every `docs/api-snapshots/BREAKING.md` row v0.9.1 did not carry has its item, in backticks, in the guide's
///   section for the row's crate.
///
/// The guide records one move. When the first weekly is tagged, its frozen table replaces the live one here and its row
/// counts bound the breaking changes, so that later changes belong to a later guide.
#[cfg(test)]
mod weekly_guide_truth {
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs;
    use std::path::{Path, PathBuf};

    use super::v050_note_truth::{section, version_table};
    use super::v070_guide_truth::guide_errors_in;

    const GUIDE: &str = "docs/guide/upgrade-weekly.md";
    const SINCE: &str = "docs/formats/format-hashes-v0.9.1.ron";
    const LIVE: &str = "docs/formats/format-hashes.ron";

    /// How many breaking-change rows v0.9.1 carried per version cell. Rows are only ever appended, and `cargo xtask
    /// api-snapshot --rotate` moves them in order, so the rows of a version past its count are newer than v0.9.1. A
    /// version not listed had none.
    const SHIPPED_ROWS: &[(&str, usize)] = &[
        ("0.2.10", 2443),
        ("0.2.11", 24),
        ("0.2.12", 4),
        ("0.2.13", 24),
        ("0.2.14", 88),
        ("0.2.15", 104),
        ("0.2.16", 66),
        ("0.2.17", 5),
        ("0.2.18", 22),
        ("0.2.19", 34),
        ("0.2.20", 33),
        ("0.2.22", 5),
        ("0.2.23", 6108),
        ("0.5.0", 808),
        ("0.6.0", 67),
        ("0.6.1", 37),
        ("0.7.0", 159),
        ("0.7.2", 2),
        ("0.8.0", 74),
        ("0.8.1", 21),
        ("0.8.2", 92),
        ("0.8.3", 99),
        ("0.9.0", 6),
    ];

    fn root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
    }

    fn guide() -> String {
        fs::read_to_string(root().join(GUIDE)).expect("read the weekly upgrade guide")
    }

    /// The version, crate and item cells of every breaking-change row of `text`, in file order.
    fn rows(text: &str) -> Vec<(String, String, String)> {
        text.lines()
            .filter_map(|line| {
                let mut cells = line.strip_prefix("| ")?.split(" | ");
                let version = cells.next()?.trim();
                if !version.starts_with(|c: char| c.is_ascii_digit()) {
                    return None;
                }
                let krate = cells.next()?.trim();
                let item = cells.nth(1)?.trim().trim_matches('`');
                Some((version.to_owned(), krate.to_owned(), item.to_owned()))
            })
            .collect()
    }

    /// The `(crate, item)` pairs of the rows past each version's `shipped` count.
    fn new_breaks(
        rows: &[(String, String, String)],
        shipped: &[(&str, usize)],
    ) -> BTreeSet<(String, String)> {
        let mut seen: BTreeMap<&str, usize> = BTreeMap::new();
        let mut out = BTreeSet::new();
        for (version, krate, item) in rows {
            let count = seen.entry(version).or_default();
            *count += 1;
            let old = shipped.iter().find(|(v, _)| v == version).map_or(0, |r| r.1);
            if *count > old {
                out.insert((krate.clone(), item.clone()));
            }
        }
        out
    }

    /// Every pair of `breaks` the guide does not name in its crate's `### <crate>` section.
    fn break_errors(guide: &str, breaks: &BTreeSet<(String, String)>) -> Vec<String> {
        breaks
            .iter()
            .filter_map(|(krate, item)| {
                if !guide.lines().any(|l| l == format!("### {krate}")) {
                    return Some(format!("{krate} {item}: {GUIDE} has no `### {krate}` section"));
                }
                (!section(guide, 3, krate).contains(&format!("`{item}`"))).then(|| {
                    format!(
                        "{krate} {item}: broke after v0.9.1, but {GUIDE} does not name `{item}` under {krate}"
                    )
                })
            })
            .collect()
    }

    #[test]
    fn the_weekly_guide_lists_every_format_change_since_v091() {
        let errors = guide_errors_in(
            GUIDE,
            "v0.9.1",
            &guide(),
            &version_table(SINCE),
            &version_table(LIVE),
        );
        assert!(errors.is_empty(), "{errors:#?}");
    }

    #[test]
    fn the_weekly_guide_names_every_breaking_change_since_v091() {
        let dir = root().join("docs/api-snapshots");
        let mut text = String::new();
        let mut archives: Vec<PathBuf> = fs::read_dir(dir.join("breaking"))
            .expect("list the rotated breaking-change files")
            .map(|entry| entry.expect("read a directory entry").path())
            .collect();
        archives.sort();
        archives.push(dir.join("BREAKING.md"));
        for path in archives {
            text.push_str(&fs::read_to_string(&path).expect("read a breaking-change file"));
            text.push('\n');
        }
        let rows = rows(&text);
        for &(version, count) in SHIPPED_ROWS {
            let now = rows.iter().filter(|r| r.0 == version).count();
            assert!(
                now >= count,
                "{version}: {now} rows, v0.9.1 had {count}; rows are never deleted"
            );
        }
        let errors = break_errors(&guide(), &new_breaks(&rows, SHIPPED_ROWS));
        assert!(errors.is_empty(), "{errors:#?}");
    }

    /// The checks fire: a row past the shipped count is new whatever its version cell says, and an item missing from
    /// its own crate's section is reported even when another crate's section names it.
    #[test]
    fn new_rows_missing_from_the_guide_are_reported() {
        let table = "| Version | Crate | Kind | Item | Why |\n|---|---|---|---|---|\n\
                     | 0.8.3 | regia_net | changed | `Old` | a |\n\
                     | 0.8.3 | regia_net | changed | `Late` | a \\| b |\n\
                     | 0.9.2 | regia_vfx | removed | `Gone::new` | c |\n";
        let breaks = new_breaks(&rows(table), &[("0.8.3", 1)]);
        let pair = |krate: &str, item: &str| (krate.to_owned(), item.to_owned());
        assert_eq!(
            breaks,
            BTreeSet::from([pair("regia_net", "Late"), pair("regia_vfx", "Gone::new")])
        );
        let good = "# G\n\n### regia_net\n\n`Late` text\n\n### regia_vfx\n\n`Gone::new` text\n";
        assert!(break_errors(good, &breaks).is_empty());
        let wrong_crate = good
            .replace("`Late` text", "text")
            .replace("`Gone::new`", "`Gone::new` `Late`");
        assert_eq!(break_errors(&wrong_crate, &breaks).len(), 1);
        assert!(break_errors(&wrong_crate, &breaks)[0].starts_with("regia_net Late:"));
        let no_section = good.replace("### regia_vfx", "regia_vfx");
        assert!(break_errors(&no_section, &breaks)[0].starts_with("regia_vfx Gone::new:"));
    }
}
