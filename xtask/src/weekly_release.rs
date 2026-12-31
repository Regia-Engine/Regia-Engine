// SPDX-License-Identifier: MPL-2.0
//! `cargo xtask release-contract`: check a weekly release against the contract apps rely on (ADR-16634).
//!
//! ```text
//! cargo xtask release-contract --tag 2026.12.24 [--rev HEAD] [--from TAG] [--notes FILE] [--assets DIR]
//! cargo xtask release-contract --tag 2026.12.24 --version-only
//! ```
//!
//! The command only reads: it never creates a tag, signs a file or publishes anything.
//!
//! # What it checks
//!
//! - **Snapshot tag.** `YYYY.MM.DD`, zero-padded, a real calendar date, later than every other snapshot tag. A
//!   day other than Thursday is printed as a note: a checkpoint may be cut on another day.
//! - **Version order.** A weekly is named by its date only (ADR-16714). Its `[workspace.package] version` is a
//!   build number that apps compare: at the revision it sorts after the version at every snapshot tag and after
//!   every `vX.Y.Z` tag, by semver precedence. Build metadata does not order, so it is refused, and a `0.x` version
//!   has no pre-release suffix. The release's own snapshot tag, and a version tag of the same number, are left out
//!   when they already name the revision; on another commit they are an error.
//! - **Reported version.** The crates that tell an app the engine version ([`REPORTING_CRATES`]) take it from the
//!   workspace, so `agent.hello` moves with every weekly.
//! - **Notes.** The three sections of [`SECTIONS`] are there, say something, and name every change that the diff
//!   against the last release shows ([`Evidence`]); no draft marker is left.
//! - **Assets** (`--assets`). The Linux tarball is there, `SHA256SUMS` lists it, and every listed file matches. The
//!   packaged `regia` and `regia-editor` run and report the version and the snapshot tag ([`packaged_tag_errors`]).
//!
//! # Evidence
//!
//! `cargo xtask release-notes --snapshot` writes the sections from the same [`Evidence`] this command checks:
//!
//! - theme types: the public items of the theme sources of `regia_ui` and `regia_editor`, by source scan;
//! - formats: `docs/formats/format-hashes.ron`, plus the manifests that table does not list ([`FORMAT_CONSTANTS`]);
//! - wire: the agent method snapshots, [`WIRE_CONSTANTS`], and the tool wire sources ([`TOOL_WIRE`]). A tool
//!   wire source has no snapshot, so a changed one leaves a review marker that a person must answer.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::Args as ClapArgs;
use regia_update::manifest::parse_version;

use crate::api_snapshot::scan::{self, ApiLine, DEPRECATED_SUFFIX};
use crate::release_notes::{Kind, git};

/// The three sections every weekly note has, in print order, with what each one covers.
pub const SECTIONS: [(Kind, &str); 3] = [
    (Kind::ThemeTypes, "theme type"),
    (Kind::Formats, "format"),
    (Kind::Wire, "agent protocol or tool wire"),
];

/// Starts a comment that a person must replace before the note is final.
pub const REVIEW_MARK: &str = "<!-- REVIEW:";

/// Text that only a draft note has.
const DRAFT_MARKS: [&str; 3] = [REVIEW_MARK, "<!-- SUMMARY:", "> **DRAFT.**"];

/// The crates that report the engine version to an app: `agent.hello` (`regia_agent`), the editor's own version
/// (`regia_editor`), the engine version constant (`regia_core`) and `regia --version` (`regia_cli`).
pub const REPORTING_CRATES: [&str; 4] = ["regia_agent", "regia_editor", "regia_core", "regia_cli"];

const FORMAT_TABLE: &str = "docs/formats/format-hashes.ron";
const PROTOCOL_SNAPSHOT: &str = "docs/api-snapshots/agent-protocol.txt";
const EDITOR_METHODS: &str = "docs/api-snapshots/editor-agent-methods.txt";

/// A version constant read from source: what it versions, the file and the constant's name.
type Constant = (&'static str, &'static str, &'static str);

/// Formats an app reads that `docs/formats/format-hashes.ron` does not list.
pub const FORMAT_CONSTANTS: [Constant; 2] = [
    (
        "tool-manifest",
        "crates/regia_editor/src/tools/manifest.rs",
        "MANIFEST_FORMAT",
    ),
    (
        "render-manifest",
        "crates/regia_agent/src/render_out/mod.rs",
        "MANIFEST_SCHEMA",
    ),
];

/// Versions of the wire itself.
pub const WIRE_CONSTANTS: [Constant; 1] = [(
    "agent-protocol",
    "crates/regia_agent_core/src/protocol.rs",
    "PROTOCOL_VERSION",
)];

/// The sources that define what an out-of-process tool sees: its environment, limits, error codes, manifest and
/// scoped token.
pub const TOOL_WIRE: [&str; 4] = [
    "crates/regia_agent/src/scope.rs",
    "crates/regia_editor/src/tools/agent.rs",
    "crates/regia_editor/src/tools/host.rs",
    "crates/regia_editor/src/tools/manifest.rs",
];

/// Theme sources: a file, or a folder ending in `/` for every `.rs` file in it.
pub const THEME_SOURCES: [&str; 5] = [
    "crates/regia_editor/src/design_tokens.rs",
    "crates/regia_editor/src/theme.rs",
    "crates/regia_editor/src/theme_recipe.rs",
    "crates/regia_ui/src/theme.rs",
    "crates/regia_ui/src/theme/",
];

/// Arguments of `cargo xtask release-contract`.
#[derive(ClapArgs, Debug)]
pub struct Args {
    /// The weekly's snapshot tag, `YYYY.MM.DD`. It does not have to exist yet.
    #[arg(long)]
    pub tag: String,
    /// The revision to release.
    #[arg(long, default_value = "HEAD")]
    pub rev: String,
    /// The last release to compare the notes with (default: the last release, by version).
    #[arg(long)]
    pub from: Option<String>,
    /// The release note (default: `docs/releases/<tag>.md` in the working tree).
    #[arg(long)]
    pub notes: Option<PathBuf>,
    /// The folder with the release files and `SHA256SUMS`. Without it the files are reported as not checked.
    #[arg(long)]
    pub assets: Option<PathBuf>,
    /// Check only the snapshot tag, the version order and the reported version.
    #[arg(long, conflicts_with_all = ["notes", "assets", "from"])]
    pub version_only: bool,
}

// ---------------------------------------------------------------------------------------------------------------
// Snapshot tags and version order
// ---------------------------------------------------------------------------------------------------------------

/// The date a snapshot tag names. Dates order as the tags do.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct SnapshotDate {
    year: u32,
    month: u32,
    day: u32,
}

impl SnapshotDate {
    /// Reads `YYYY.MM.DD`: ten characters, zero-padded, a real calendar date.
    #[must_use]
    pub fn parse(tag: &str) -> Option<Self> {
        let [year, month, day] = regia_core::release_tag::snapshot_date(tag)?;
        Some(Self { year, month, day })
    }

    /// Year, month and day.
    #[must_use]
    pub fn parts(self) -> [u32; 3] {
        [self.year, self.month, self.day]
    }

    /// Whether the date is a Thursday, the weekly's day.
    #[must_use]
    pub fn is_thursday(self) -> bool {
        // Sakamoto's day-of-week method: 0 is Sunday.
        const SHIFT: [u32; 12] = [0, 3, 2, 5, 0, 3, 5, 1, 4, 6, 2, 4];
        let year = if self.month < 3 { self.year - 1 } else { self.year };
        let shift = SHIFT[self.month as usize - 1];
        (year + year / 4 - year / 100 + year / 400 + shift + self.day) % 7 == 4
    }
}

/// A release tag in the repository and the version it released.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Released {
    /// The tag name: a snapshot tag or `vX.Y.Z`.
    pub tag: String,
    /// The commit it names.
    pub commit: String,
    /// The engine version there, without a leading `v`.
    pub version: String,
}

/// The problems of releasing `version` at `commit` as `tag`, against the tags that exist.
#[must_use]
pub fn order_errors(tag: &str, version: &str, commit: &str, released: &[Released]) -> Vec<String> {
    let mut errors = Vec::new();
    let date = SnapshotDate::parse(tag);
    if date.is_none() {
        errors.push(format!(
            "`{tag}` is not a snapshot tag: use YYYY.MM.DD, such as 2026.12.24"
        ));
    }
    let candidate = parse_version(version);
    match &candidate {
        None => errors.push(format!(
            "the workspace version `{version}` is not a semver version"
        )),
        Some(v) => {
            if !v.build.is_empty() {
                errors.push(format!(
                    "the workspace version `{version}` has build metadata, which does not order releases"
                ));
            }
            if v.major == 0 && !v.pre.is_empty() {
                errors.push(format!(
                    "the workspace version `{version}` has a pre-release suffix: it sorts before {}.{}.{}",
                    v.major, v.minor, v.patch
                ));
            }
        }
    }
    let own = [tag.to_owned(), format!("v{version}")];
    for r in released {
        if own.contains(&r.tag) {
            if r.commit != commit {
                errors.push(format!(
                    "tag `{}` exists and names another commit ({})",
                    r.tag, r.commit
                ));
            }
            continue;
        }
        if let (Some(mine), Some(theirs)) = (date, SnapshotDate::parse(&r.tag))
            && theirs > mine
        {
            errors.push(format!(
                "snapshot tag `{tag}` is older than the released `{}`",
                r.tag
            ));
        }
        if candidate.is_some() && parse_version(&r.version) >= candidate {
            errors.push(format!(
                "version {version} does not sort after {}, released as `{}`: raise [workspace.package] version",
                r.version, r.tag
            ));
        }
    }
    errors
}

/// The release with the highest version among `released`, leaving out the tags of the release being checked.
#[must_use]
pub fn last_release<'a>(tag: &str, version: &str, released: &'a [Released]) -> Option<&'a Released> {
    let own = format!("v{version}");
    released
        .iter()
        .filter(|r| r.tag != tag && r.tag != own)
        .max_by(|a, b| {
            let key = |r: &Released| (parse_version(&r.version), SnapshotDate::parse(&r.tag));
            key(a).cmp(&key(b))
        })
}

fn workspace_version(manifest: &str) -> Result<String> {
    let table: toml::Table = toml::from_str(manifest).context("parsing Cargo.toml")?;
    table
        .get("workspace")
        .and_then(|w| w.get("package"))
        .and_then(|p| p.get("version"))
        .and_then(toml::Value::as_str)
        .map(str::to_owned)
        .context("Cargo.toml has no [workspace.package] version")
}

/// Whether a crate manifest takes its version from the workspace.
fn inherits_version(manifest: &str) -> Result<bool> {
    let table: toml::Table = toml::from_str(manifest).context("parsing a crate's Cargo.toml")?;
    Ok(table
        .get("package")
        .and_then(|p| p.get("version"))
        .and_then(|v| v.get("workspace"))
        .and_then(toml::Value::as_bool)
        == Some(true))
}

fn commit_of(root: &Path, rev: &str) -> Result<String> {
    let spec = format!("{rev}^{{commit}}");
    let out = git(root, &["rev-parse", "--verify", "--end-of-options", &spec])?;
    // `rev-parse` echoes `--end-of-options` on some git versions; the commit is the last line.
    out.lines()
        .last()
        .map(str::to_owned)
        .with_context(|| format!("`{rev}` names no commit"))
}

/// The file at a commit, or `None` when the commit does not have it.
fn show(root: &Path, commit: &str, path: &str) -> Result<Option<String>> {
    if git(root, &["ls-tree", "--name-only", commit, "--", path])?
        .trim()
        .is_empty()
    {
        return Ok(None);
    }
    git(root, &["show", &format!("{commit}:{path}")]).map(Some)
}

fn show_required(root: &Path, commit: &str, path: &str) -> Result<String> {
    show(root, commit, path)?.with_context(|| format!("{path} is not in {commit}"))
}

/// The workspace version at `rev`.
pub(crate) fn version_at(root: &Path, rev: &str) -> Result<String> {
    workspace_version(&show_required(root, &commit_of(root, rev)?, "Cargo.toml")?)
}

/// Every release tag of the repository; a tag that is neither `v<semver>` nor a snapshot date is no release.
fn released(root: &Path) -> Result<Vec<Released>> {
    let mut out = Vec::new();
    for tag in git(root, &["tag", "--list"])?.lines() {
        let snapshot = SnapshotDate::parse(tag).is_some();
        let named = tag.strip_prefix('v').filter(|v| parse_version(v).is_some());
        if !snapshot && named.is_none() {
            continue;
        }
        let commit = commit_of(root, &format!("refs/tags/{tag}"))?;
        let version = match named {
            Some(version) => version.to_owned(),
            None => workspace_version(&show_required(root, &commit, "Cargo.toml")?)
                .with_context(|| format!("the version at snapshot tag {tag}"))?,
        };
        out.push(Released {
            tag: tag.to_owned(),
            commit,
            version,
        });
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------------------------------
// Evidence
// ---------------------------------------------------------------------------------------------------------------

/// One change the diff shows: the bullet a draft note prints, and the names the final note must keep.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    /// The markdown list entry.
    pub text: String,
    /// Names that must stand in backticks in the section.
    pub names: Vec<String>,
}

/// What changed between two revisions, by note section.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Evidence {
    /// Public items of the theme sources.
    pub theme: Vec<Change>,
    /// File formats.
    pub formats: Vec<Change>,
    /// Agent protocol and tool wire.
    pub wire: Vec<Change>,
}

impl Evidence {
    /// Compares two revisions of the repository at `root`.
    pub fn collect(root: &Path, from: &str, to: &str) -> Result<Self> {
        let (old, new) = (commit_of(root, from)?, commit_of(root, to)?);
        let table = |commit: &str| -> Result<BTreeMap<String, FormatRow>> {
            show(root, commit, FORMAT_TABLE)?.map_or_else(|| Ok(BTreeMap::new()), |t| format_table(&t))
        };
        let new_table = format_table(&show_required(root, &new, FORMAT_TABLE)?)?;
        let mut formats = format_changes(&table(&old)?, &new_table);
        formats.extend(constant_changes(root, &old, &new, &FORMAT_CONSTANTS)?);

        let methods = |commit: &str| -> Result<BTreeMap<String, BTreeSet<String>>> {
            Ok(method_rows(
                &show(root, commit, PROTOCOL_SNAPSHOT)?.unwrap_or_default(),
                &show(root, commit, EDITOR_METHODS)?.unwrap_or_default(),
            ))
        };
        show_required(root, &new, PROTOCOL_SNAPSHOT)?;
        let mut wire = constant_changes(root, &old, &new, &WIRE_CONSTANTS)?;
        wire.extend(method_changes(&methods(&old)?, &methods(&new)?));
        for path in TOOL_WIRE {
            let (was, now) = (show(root, &old, path)?, show(root, &new, path)?);
            wire.extend(tool_wire_change(path, was.as_deref(), now.as_deref()));
        }
        Ok(Self {
            theme: theme_changes(root, &old, &new)?,
            formats,
            wire,
        })
    }

    /// The changes of one weekly section; empty for any other section.
    #[must_use]
    pub fn of(&self, kind: &Kind) -> &[Change] {
        match kind {
            Kind::ThemeTypes => &self.theme,
            Kind::Formats => &self.formats,
            Kind::Wire => &self.wire,
            _ => &[],
        }
    }
}

/// A row of the format table.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
struct FormatRow {
    version: u32,
    hash: String,
}

fn format_table(text: &str) -> Result<BTreeMap<String, FormatRow>> {
    #[derive(serde::Deserialize)]
    struct Table {
        formats: BTreeMap<String, FormatRow>,
    }
    Ok(ron::from_str::<Table>(text)
        .with_context(|| format!("parsing {FORMAT_TABLE}"))?
        .formats)
}

fn format_changes(old: &BTreeMap<String, FormatRow>, new: &BTreeMap<String, FormatRow>) -> Vec<Change> {
    let names: BTreeSet<&String> = old.keys().chain(new.keys()).collect();
    names
        .into_iter()
        .filter_map(|name| {
            let what = match (old.get(name), new.get(name)) {
                (None, Some(now)) => format!("new, version {}", now.version),
                (Some(was), None) => format!("removed (was version {})", was.version),
                (Some(was), Some(now)) if was.version != now.version => {
                    format!("version {} → {}", was.version, now.version)
                }
                (Some(was), Some(now)) if was.hash != now.hash => {
                    format!("shape changed, still version {}", now.version)
                }
                _ => return None,
            };
            Some(Change {
                text: format!("- `{name}`: {what}."),
                names: vec![name.clone()],
            })
        })
        .collect()
}

/// The value of `pub const NAME: T = value;` as source text.
fn constant_value(source: &str, name: &str) -> Option<String> {
    source.lines().find_map(|line| {
        let rest = line.strip_prefix("pub const ")?.strip_prefix(name)?;
        let (_, value) = rest.strip_prefix(':')?.split_once('=')?;
        Some(value.trim().trim_end_matches(';').trim_matches('"').to_owned())
    })
}

fn constant_changes(root: &Path, old: &str, new: &str, table: &[Constant]) -> Result<Vec<Change>> {
    let mut out = Vec::new();
    for (label, path, name) in table {
        let now = constant_value(&show_required(root, new, path)?, name).with_context(|| {
            format!("{path} has no `pub const {name}`: update the table in weekly_release.rs")
        })?;
        let was = show(root, old, path)?.and_then(|text| constant_value(&text, name));
        let what = match was {
            Some(was) if was == now => continue,
            Some(was) => format!("version {was} → {now}"),
            None => format!("new, version {now}"),
        };
        out.push(Change {
            text: format!("- `{label}`: {what}."),
            names: vec![(*label).to_owned()],
        });
    }
    Ok(out)
}

/// Each method's snapshot rows, from the protocol snapshot's blocks and the editor's one-line signatures.
fn method_rows(protocol: &str, editor: &str) -> BTreeMap<String, BTreeSet<String>> {
    let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut current = None;
    for line in protocol.lines().filter(|l| !l.starts_with('#')) {
        if let Some(name) = line.strip_prefix("method: ") {
            out.entry(name.to_owned()).or_default();
            current = Some(name.to_owned());
        } else if let Some(codes) = line.strip_prefix("universal: ") {
            out.entry("universal error codes".into())
                .or_default()
                .insert(format!("errors: {codes}"));
            current = None;
        } else if let (Some(name), false) = (&current, line.trim().is_empty()) {
            out.entry(name.clone())
                .or_default()
                .insert(line.trim().to_owned());
        }
    }
    for line in editor.lines().filter(|l| !l.starts_with('#')) {
        if let Some((name, params)) = line.split_once('(') {
            let params = params.trim_end().trim_end_matches(')');
            let rows = out.entry(name.to_owned()).or_default();
            // The marker row keeps a method without parameters in the comparison.
            rows.insert("editor method".into());
            rows.extend(
                params
                    .split(", ")
                    .filter(|p| !p.is_empty())
                    .map(|p| format!("param: {}", p.replacen(": ", " ", 1))),
            );
        }
    }
    out
}

/// What a snapshot row describes: `param x`, `limit`, `result`, `errors`.
fn row_subject(row: &str) -> String {
    match row.split_once(": ") {
        Some(("param", rest)) => {
            let name = rest.split_whitespace().next().unwrap_or(rest);
            format!("param {}", name.trim_end_matches('?'))
        }
        Some((key, _)) => key.to_owned(),
        None => row.to_owned(),
    }
}

fn method_changes(
    old: &BTreeMap<String, BTreeSet<String>>,
    new: &BTreeMap<String, BTreeSet<String>>,
) -> Vec<Change> {
    let mut out = Vec::new();
    let listed = |label: &str, names: Vec<&String>| {
        (!names.is_empty()).then(|| Change {
            text: format!("- {label}: {}.", ticked(names.iter().map(|n| n.as_str()))),
            names: names.into_iter().cloned().collect(),
        })
    };
    out.extend(listed(
        "New methods",
        new.keys().filter(|n| !old.contains_key(*n)).collect(),
    ));
    out.extend(listed(
        "Removed methods",
        old.keys().filter(|n| !new.contains_key(*n)).collect(),
    ));
    for (name, now) in new {
        let Some(was) = old.get(name) else { continue };
        let subjects: BTreeSet<String> = was.symmetric_difference(now).map(|r| row_subject(r)).collect();
        if !subjects.is_empty() {
            let subjects: Vec<String> = subjects.into_iter().collect();
            out.push(Change {
                text: format!("- `{name}` changed: {}.", subjects.join(", ")),
                names: vec![name.clone()],
            });
        }
    }
    out
}

fn ticked<'a>(names: impl Iterator<Item = &'a str>) -> String {
    names.map(|n| format!("`{n}`")).collect::<Vec<_>>().join(", ")
}

/// A changed tool wire source, with a review marker: the diff cannot tell a wire change from an internal one.
/// Whole-line comments and blank lines do not count.
fn tool_wire_change(path: &str, old: Option<&str>, new: Option<&str>) -> Option<Change> {
    let code = |text: Option<&str>| -> Option<Vec<String>> {
        text.map(|t| {
            t.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.starts_with("//"))
                .map(str::to_owned)
                .collect()
        })
    };
    let (old, new) = (code(old), code(new));
    let what = match (&old, &new) {
        (was, now) if was == now => return None,
        (None, _) => "added",
        (_, None) => "removed",
        _ => "changed",
    };
    Some(Change {
        text: format!(
            "- `{path}` {what}: {REVIEW_MARK} say what a running tool sees, or that it sees no difference -->"
        ),
        names: vec![path.to_owned()],
    })
}

fn theme_files(root: &Path, commit: &str) -> Result<BTreeSet<String>> {
    let mut args = vec!["ls-tree", "-r", "--name-only", commit, "--"];
    args.extend(THEME_SOURCES);
    Ok(git(root, &args)?
        .lines()
        .filter(|l| l.ends_with(".rs"))
        .map(str::to_owned)
        .collect())
}

/// The public items of one source file, read as the root of a crate of its own.
fn public_items(root: &Path, commit: &str, path: &str, scratch: &Path) -> Result<Vec<ApiLine>> {
    let Some(text) = show(root, commit, path)? else {
        return Ok(Vec::new());
    };
    let file = scratch.join("lib.rs");
    std::fs::write(&file, text).with_context(|| format!("writing {}", file.display()))?;
    scan::scan_crate(&file).with_context(|| format!("scanning {path} at {commit}"))
}

/// A folder under the system's temp folder that is removed when it goes out of scope.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Result<Self> {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("regia-release-contract-{}-{stamp}", std::process::id()));
        // `create_dir` refuses a folder that exists, so no other process's files are read or removed.
        std::fs::create_dir(&dir).with_context(|| format!("creating {}", dir.display()))?;
        Ok(Self(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn theme_changes(root: &Path, old: &str, new: &str) -> Result<Vec<Change>> {
    let new_files = theme_files(root, new)?;
    if new_files.is_empty() {
        bail!("no theme source at {new}: update THEME_SOURCES in weekly_release.rs");
    }
    let files: BTreeSet<String> = theme_files(root, old)?.union(&new_files).cloned().collect();
    let scratch = Scratch::new()?;
    let mut out = Vec::new();
    for path in &files {
        let was = public_items(root, old, path, &scratch.0)?;
        let now = public_items(root, new, path, &scratch.0)?;
        out.extend(theme_file_change(path, &was, &now));
    }
    Ok(out)
}

/// The item a snapshot key belongs to, and the member it names: `Tokens.gap` is `gap` of `Tokens`.
fn split_key(key: &str) -> (&str, &str) {
    let end = key.find([':', '.', ' ']).unwrap_or(key.len());
    let (item, rest) = key.split_at(end);
    (item, rest.trim_start_matches([':', '.', ' ']))
}

/// The fields or variants a struct or enum signature lists, by name. A signature that lists none (`{ .. }`, a tuple
/// struct, any other item) gives an empty map: the scan has a line of its own for each member of a `{ .. }` item.
fn listed_members(signature: &str) -> BTreeMap<&str, &str> {
    let mut out = BTreeMap::new();
    let Some((head, body)) = signature.split_once(" { ") else {
        return out;
    };
    let Some(body) = body.strip_suffix(" }") else {
        return out;
    };
    if !head.split(' ').any(|word| word == "struct" || word == "enum") {
        return out;
    }
    let (mut depth, mut start, mut previous) = (0_i32, 0, ' ');
    let mut cells = Vec::new();
    for (at, c) in body.char_indices() {
        match c {
            '(' | '[' | '{' | '<' => depth += 1,
            // The `>` of `->` closes nothing.
            '>' if previous == '-' => {}
            ')' | ']' | '}' | '>' => depth -= 1,
            ',' if depth == 0 => {
                cells.push(&body[start..at]);
                start = at + 1;
            }
            _ => {}
        }
        previous = c;
    }
    cells.push(&body[start..]);
    for cell in cells {
        let cell = cell.trim();
        let mut rest = cell;
        while let Some((_, tail)) = rest.strip_prefix("#[").and_then(|r| r.split_once("] ")) {
            rest = tail;
        }
        let rest = rest.strip_prefix("pub ").unwrap_or(rest);
        let end = rest
            .find(|c: char| !c.is_alphanumeric() && c != '_')
            .unwrap_or(rest.len());
        if end > 0 {
            out.insert(&rest[..end], cell);
        }
    }
    out
}

/// Item, then member, then the signatures seen for it. The member `""` is the item's own signature.
type Members = BTreeMap<String, BTreeMap<String, BTreeSet<String>>>;

/// The members of every item, whether the scan lists them in the item's signature or on lines of their own, so an
/// item that becomes `#[non_exhaustive]` keeps its fields.
fn item_members(lines: &[ApiLine]) -> Members {
    let mut out = Members::new();
    for line in lines {
        let (item, member) = split_key(&line.key);
        let members = out.entry(item.to_owned()).or_default();
        let mut add = |name: &str, signature: &str| {
            members
                .entry(name.to_owned())
                .or_default()
                .insert(signature.to_owned());
        };
        add(member, &line.signature);
        if member.is_empty() {
            for (name, cell) in listed_members(&line.signature) {
                add(name, cell);
            }
        }
    }
    out
}

fn theme_file_change(path: &str, old: &[ApiLine], new: &[ApiLine]) -> Option<Change> {
    let (before, after) = (item_members(old), item_members(new));
    // Item, then what happened to its members.
    let mut changed: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for (item, now) in &after {
        let Some(was) = before.get(item).filter(|was| *was != now) else {
            continue;
        };
        let names: BTreeSet<&String> = was.keys().chain(now.keys()).filter(|n| !n.is_empty()).collect();
        let members = names.into_iter().filter_map(|name| {
            let what = match (was.get(name), now.get(name)) {
                (None, _) => "new",
                (_, None) => "removed",
                (old, new) if old != new => "changed",
                _ => return None,
            };
            let deprecation = match what {
                "new" => "now deprecated",
                "removed" => "no longer deprecated",
                _ => "deprecation note changed",
            };
            Some(match name.strip_suffix(DEPRECATED_SUFFIX) {
                Some(member) => format!("`{member}` {deprecation}"),
                None if name == DEPRECATED_SUFFIX.trim_start() => deprecation.to_owned(),
                None => format!("{what} `{name}`"),
            })
        });
        changed.insert(item, members.collect());
    }
    let (before, after): (BTreeSet<&str>, BTreeSet<&str>) = (
        before.keys().map(String::as_str).collect(),
        after.keys().map(String::as_str).collect(),
    );
    let new_items: Vec<&str> = after.difference(&before).copied().collect();
    let gone: Vec<&str> = before.difference(&after).copied().collect();
    if new_items.is_empty() && gone.is_empty() && changed.is_empty() {
        return None;
    }
    let mut text = format!("- `{path}`:");
    if !new_items.is_empty() {
        text.push_str(&format!("\n  - new: {}", ticked(new_items.iter().copied())));
    }
    if !gone.is_empty() {
        text.push_str(&format!("\n  - removed: {}", ticked(gone.iter().copied())));
    }
    for (item, members) in &changed {
        text.push_str(&format!("\n  - changed: `{item}`"));
        if !members.is_empty() {
            text.push_str(&format!(" ({})", members.join(", ")));
        }
    }
    let mut names = vec![path.to_owned()];
    names.extend(new_items.iter().chain(&gone).map(|n| (*n).to_owned()));
    names.extend(changed.keys().map(|n| (*n).to_owned()));
    Some(Change { text, names })
}

// ---------------------------------------------------------------------------------------------------------------
// Notes
// ---------------------------------------------------------------------------------------------------------------

/// The sentence a section has when nothing changed since `from`.
#[must_use]
pub fn no_change(kind: &Kind, from: &str) -> String {
    let what = SECTIONS
        .iter()
        .find(|(k, _)| k == kind)
        .map_or("", |(_, what)| what);
    format!("No {what} changes since `{from}`.")
}

/// The bodies of every `## <title>` section of a note; headings inside code fences do not count.
fn section_bodies(note: &str, title: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let (mut inside, mut fenced) = (false, false);
    for line in note.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            fenced = !fenced;
        } else if !fenced && (line.starts_with("# ") || line.starts_with("## ")) {
            inside = line.strip_prefix("## ").is_some_and(|h| h.trim() == title);
            if inside {
                out.push(String::new());
            }
            continue;
        }
        if inside && let Some(body) = out.last_mut() {
            body.push_str(line);
            body.push('\n');
        }
    }
    out
}

/// Text without its `<!-- … -->` comments; an unclosed comment runs to the end.
fn without_comments(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find("<!--") {
        out.push_str(&rest[..start]);
        rest = rest[start..].split_once("-->").map_or("", |(_, tail)| tail);
    }
    out.push_str(rest);
    out
}

/// The problems of a final weekly note: a missing, repeated or empty section, a change it does not name, a
/// "no changes" sentence next to changes, a missing snapshot tag, or a draft marker.
#[must_use]
pub fn note_errors(note: &str, tag: &str, from: &str, evidence: &Evidence) -> Vec<String> {
    let mut errors = Vec::new();
    if !note.contains(&format!("`{tag}`")) {
        errors.push(format!("the note does not name the snapshot tag `{tag}`"));
    }
    for mark in DRAFT_MARKS {
        let count = note.matches(mark).count();
        if count > 0 {
            errors.push(format!("{count} draft marker(s) `{mark}` left in the note"));
        }
    }
    for (kind, _) in &SECTIONS {
        let title = kind.title();
        let bodies = section_bodies(note, &title);
        let body = match bodies.as_slice() {
            [] => {
                errors.push(format!("the note has no `## {title}` section"));
                continue;
            }
            [one] => without_comments(one),
            many => {
                errors.push(format!("the note has {} `## {title}` sections", many.len()));
                continue;
            }
        };
        let says_something = body
            .lines()
            .any(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#'));
        if !says_something {
            errors.push(format!(
                "`## {title}` is empty: write \"{}\" when nothing changed",
                no_change(kind, from)
            ));
            continue;
        }
        let changes = evidence.of(kind);
        if !changes.is_empty() && body.contains(&no_change(kind, from)) {
            errors.push(format!(
                "`## {title}` says nothing changed since `{from}`, but the diff shows changes"
            ));
        }
        let missing: BTreeSet<&String> = changes
            .iter()
            .flat_map(|c| &c.names)
            .filter(|n| !body.contains(&format!("`{n}`")))
            .collect();
        for name in missing {
            errors.push(format!("`## {title}` does not name `{name}`, which changed"));
        }
    }
    errors
}

/// The problem of a weekly note that does not state the version its release reports. An app that pins a version finds
/// the date-named notes it has to read by this line only.
fn note_version_error(note: &str, version: &str) -> Option<String> {
    let line = regia_core::engine_version::note_version_line(version);
    (!without_comments(note).lines().any(|l| l == line))
        .then(|| format!("the note does not state the released version: add the line \"{line}\""))
}

// ---------------------------------------------------------------------------------------------------------------
// Assets
// ---------------------------------------------------------------------------------------------------------------

/// The Linux archive's file name: the date of the weekly names it, not the reported version (ADR-17976).
#[must_use]
pub fn linux_tarball(tag: &str) -> String {
    format!("regia-{tag}-linux-x86_64.tar.gz")
}

/// The problems of a release folder: no Linux tarball, no `SHA256SUMS`, a release file it does not list, or a
/// listed file that is missing or does not match.
pub fn asset_errors(dir: &Path, tag: &str) -> Result<Vec<String>> {
    let mut errors = Vec::new();
    let tarball = linux_tarball(tag);
    let mut files = BTreeSet::new();
    for entry in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let entry = entry.with_context(|| format!("reading {}", dir.display()))?;
        if entry.path().is_file() {
            files.insert(entry.file_name().to_string_lossy().into_owned());
        }
    }
    if !files.contains(&tarball) {
        errors.push(format!("no {tarball} in {}", dir.display()));
    }
    if !files.contains("SHA256SUMS") {
        errors.push(format!("no SHA256SUMS in {}", dir.display()));
        return Ok(errors);
    }
    let sums = std::fs::read_to_string(dir.join("SHA256SUMS")).context("reading SHA256SUMS")?;
    let mut listed = BTreeSet::new();
    for line in sums.lines().filter(|l| !l.trim().is_empty()) {
        // `sha256sum` writes `<hex>  <name>`, or `<hex> *<name>` in binary mode.
        let row = line
            .split_once(' ')
            .map(|(hash, name)| (hash, name.trim_start_matches([' ', '*'])))
            .filter(|(hash, name)| {
                hash.len() == 64
                    && hash.bytes().all(|b| b.is_ascii_hexdigit())
                    && !name.is_empty()
                    && !name.contains(['/', '\\'])
            });
        let Some((hash, name)) = row else {
            errors.push(format!("SHA256SUMS: `{line}` is not `<sha256>  <file name>`"));
            continue;
        };
        listed.insert(name.to_owned());
        if !files.contains(name) {
            errors.push(format!(
                "SHA256SUMS lists {name}, which is not in {}",
                dir.display()
            ));
            continue;
        }
        let actual = regia_asset::provenance_import::file_sha256_hex(&dir.join(name))
            .with_context(|| format!("hashing {name}"))?;
        if !actual.eq_ignore_ascii_case(hash) {
            errors.push(format!("{name} does not match its SHA256SUMS row"));
        }
    }
    for name in files.iter().filter(|n| n.starts_with("regia-")) {
        if !listed.contains(name) {
            errors.push(format!("SHA256SUMS does not list {name}"));
        }
    }
    Ok(errors)
}

/// The programs of the Linux archive that pin the release tag in a new project.
const PINNING_PROGRAMS: [&str; 2] = ["regia", "regia-editor"];

/// The problems of what the packaged programs report as their release.
///
/// A new project pins the tag that `regia` or `regia-editor` was built with (ADR-16875). An archive built without
/// `REGIA_SNAPSHOT_TAG`, or with the tag of another weekly, would give projects that do not build, so both programs
/// are unpacked to a scratch folder and asked for `--version`. They are Linux x86-64 programs: on another host this
/// is an error, not a skipped check. An archive that is missing is left to [`asset_errors`].
pub fn packaged_tag_errors(dir: &Path, version: &str, tag: &str) -> Result<Vec<String>> {
    let name = linux_tarball(tag);
    let tarball = dir.join(&name);
    if !tarball.is_file() {
        return Ok(Vec::new());
    }
    let listing = Command::new("tar")
        .arg("-tzf")
        .arg(&tarball)
        .output()
        .context("running tar")?;
    if !listing.status.success() {
        return Ok(vec![format!(
            "{name} cannot be read: {}",
            String::from_utf8_lossy(&listing.stderr).trim()
        )]);
    }
    let listing = String::from_utf8_lossy(&listing.stdout).into_owned();
    // The programs are at the top of the archive's one folder.
    let member = |program: &str| {
        let named: Vec<&str> = listing
            .lines()
            .filter(|line| {
                let path = line.strip_prefix("./").unwrap_or(line);
                path.split_once('/').is_some_and(|(folder, file)| {
                    !matches!(folder, "" | "." | "..") && !folder.contains('\\') && file == program
                })
            })
            .collect();
        named
    };
    let scratch = Scratch::new()?;
    let mut errors = Vec::new();
    for program in PINNING_PROGRAMS {
        // Unpacking a second entry of the name would replace the program that is read here.
        let member = match member(program)[..] {
            [] => {
                errors.push(format!("{name} has no `{program}`"));
                continue;
            }
            [member] => member,
            _ => {
                errors.push(format!("{name} has more than one `{program}`"));
                continue;
            }
        };
        let unpacked = Command::new("tar")
            .arg("-xzf")
            .arg(&tarball)
            .arg("-C")
            .arg(&scratch.0)
            .args(["--", member])
            .output()
            .context("running tar")?;
        if !unpacked.status.success() {
            errors.push(format!(
                "`{program}` of {name} cannot be unpacked: {}",
                String::from_utf8_lossy(&unpacked.stderr).trim()
            ));
            continue;
        }
        match version_text(&scratch.0.join(member), &scratch.0, VERSION_LIMIT) {
            Ok(text) => errors.extend(reported_errors(program, &text, version, tag)),
            Err(e) => errors.push(format!("`{program} --version` of {name} failed: {e:#}")),
        }
    }
    Ok(errors)
}

/// How long a packaged program may take to print its version.
const VERSION_LIMIT: Duration = Duration::from_secs(20);

/// The text `program --version` prints, or why there is none.
///
/// An editor that does not know the flag opens its window and keeps running. The program therefore gets no display,
/// `scratch` as its home folder and `limit` to finish. Its output goes to a file, because a process it starts could
/// hold a pipe open.
fn version_text(program: &Path, scratch: &Path, limit: Duration) -> Result<String> {
    let out = scratch.join("version.txt");
    let mut command = Command::new(program);
    command
        .arg("--version")
        .env("HOME", scratch)
        .stdin(Stdio::null())
        .stdout(std::fs::File::create(&out)?)
        .stderr(Stdio::null());
    for name in [
        "DISPLAY",
        "WAYLAND_DISPLAY",
        "XDG_CACHE_HOME",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_STATE_HOME",
    ] {
        command.env_remove(name);
    }
    let mut child = command
        .spawn()
        .context("it does not run here; check the files on Linux x86-64")?;
    let start = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if start.elapsed() >= limit {
            let _ = child.kill();
            let _ = child.wait();
            bail!("it did not finish in {} s", limit.as_secs());
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    if !status.success() {
        bail!("{status}");
    }
    Ok(String::from_utf8_lossy(&std::fs::read(&out)?).into_owned())
}

/// Compares the `--version` text of `program`, `<program> <version> (<tag>)` or `<program> <version> (<tag>, <commit>)`,
/// with the release.
fn reported_errors(program: &str, text: &str, version: &str, tag: &str) -> Vec<String> {
    let line = text.lines().next().unwrap_or_default().trim();
    let rest = line.strip_prefix(program).unwrap_or_default().trim_start();
    let (reported, details) = rest.split_once(' ').unwrap_or((rest, ""));
    let mut errors = Vec::new();
    if reported != version {
        errors.push(format!(
            "the packaged `{program}` reports `{line}`, not version {version}"
        ));
    }
    let built = details
        .trim_start_matches('(')
        .trim_end_matches(')')
        .split(", ")
        .find(|part| regia_core::release_tag::is_release_tag(part));
    let variable = regia_core::release_tag::VARIABLE;
    match built {
        Some(built) if built == tag => {}
        Some(built) => errors.push(format!(
            "the packaged `{program}` reports the tag `{built}`, not `{tag}`: build it with {variable}={tag}"
        )),
        None => errors.push(format!(
            "the packaged `{program}` reports no release tag (`{line}`): build it with {variable}={tag}"
        )),
    }
    errors
}

// ---------------------------------------------------------------------------------------------------------------
// Command
// ---------------------------------------------------------------------------------------------------------------

/// Everything the command found.
#[derive(Debug, Default)]
pub struct Report {
    /// Facts that do not fail the check.
    pub notes: Vec<String>,
    /// Broken parts of the contract.
    pub errors: Vec<String>,
}

/// Checks the release `args` describes in the repository at `root`.
pub fn check(root: &Path, args: &Args) -> Result<Report> {
    let mut report = Report::default();
    let commit = commit_of(root, &args.rev)?;
    let version = workspace_version(&show_required(root, &commit, "Cargo.toml")?)?;
    let released = released(root)?;
    report
        .errors
        .extend(order_errors(&args.tag, &version, &commit, &released));
    if SnapshotDate::parse(&args.tag).is_some_and(|d| !d.is_thursday()) {
        report.notes.push(format!(
            "{} is not a Thursday, the day of the public weekly",
            args.tag
        ));
    }
    for name in REPORTING_CRATES {
        let path = format!("crates/{name}/Cargo.toml");
        if !inherits_version(&show_required(root, &commit, &path)?)? {
            report.errors.push(format!(
                "{path}: use `version.workspace = true`, so the version it reports moves with the release"
            ));
        }
    }
    report.notes.push(format!(
        "`{}` is {commit}, which reports version {version}",
        args.tag
    ));
    if args.version_only {
        report
            .notes
            .push("notes and assets not checked (--version-only)".into());
        return Ok(report);
    }

    let from = match (&args.from, last_release(&args.tag, &version, &released)) {
        (Some(from), _) => from.clone(),
        (None, Some(last)) => last.tag.clone(),
        (None, None) => bail!("no release tag to compare with: pass --from <rev>"),
    };
    let path = args
        .notes
        .clone()
        .unwrap_or_else(|| root.join(format!("docs/releases/{}.md", args.tag)));
    match std::fs::read_to_string(&path) {
        Ok(note) => {
            let evidence = Evidence::collect(root, &from, &commit)?;
            report
                .errors
                .extend(note_errors(&note, &args.tag, &from, &evidence));
            // A version tag names its note `v<version>.md`, which needs no line.
            if SnapshotDate::parse(&args.tag).is_some() {
                report.errors.extend(note_version_error(&note, &version));
            }
            report.notes.push(format!(
                "{} compared with the changes since {from}",
                path.display()
            ));
        }
        Err(e) => report
            .errors
            .push(format!("no release note at {}: {e}", path.display())),
    }
    match &args.assets {
        Some(dir) => {
            report.errors.extend(asset_errors(dir, &args.tag)?);
            report
                .errors
                .extend(packaged_tag_errors(dir, &version, &args.tag)?);
        }
        None => report
            .notes
            .push("release files not checked: pass --assets DIR once they are built".into()),
    }
    Ok(report)
}

/// Runs the command against the workspace at `root`.
pub fn run(root: &Path, args: &Args) -> Result<ExitCode> {
    let report = check(root, args)?;
    for note in &report.notes {
        println!("release-contract: {note}");
    }
    for error in &report.errors {
        eprintln!("release-contract: error: {error}");
    }
    if report.errors.is_empty() {
        println!("release-contract: ok");
        Ok(ExitCode::SUCCESS)
    } else {
        eprintln!("release-contract: {} problem(s)", report.errors.len());
        Ok(ExitCode::FAILURE)
    }
}

#[cfg(test)]
mod tests;
