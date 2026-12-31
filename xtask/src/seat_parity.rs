// SPDX-License-Identifier: MPL-2.0
//! `seat-parity`: both halves of the editor's parity rule in one report (spec 143 § 5.5).
//!
//! **UI → agent.** Every control of the editor has an agent path: the action registry
//! (`regia_editor::agent_parity::ACTIONS`) and the scan allowlist
//! `crates/regia_editor/agent-parity-allow.ron` classify each one (ADR-7307). This check counts
//! them by class and holds the allowlist's `gap` count to the ratchet.
//!
//! **Agent → UI.** Every agent method that changes or shows project state has a way for a person
//! to do or see the same thing. A method is covered when a UI control names it (an allowlist row or
//! a registry action of class `method`, `os_dialog` or `confirm`, or a menu item whose method it
//! is), or when `crates/regia_editor/agent-ui-paths.ron` classifies it:
//!
//! ```ron
//! // ratchet: ui_to_agent_gap = 21, agent_to_ui_gap = 4
//! [
//!     (method: "editor.gizmo_drag", class: gesture, ui: "Viewport: drag a gizmo handle"),
//!     (method: "agent.hello", class: protocol_only, note: "session handshake; no project state"),
//!     (method: "editor.foo_bar", class: gap, note: "no UI; follow-up: v094-gs-parity-ui-gaps"),
//! ]
//! ```
//!
//! Classes: `panel` (`ui` names a panel that shows the data, or a menu path that opens it), `menu`
//! (`ui` is a menu path), `shortcut` (`ui` names a palette command id or a default chord), `gesture`
//! (a viewport or canvas gesture), `cli` (a `regia` command), `protocol_only` (session plumbing
//! that reads or changes no project state; needs a `note`) and `gap` (needs a `note` with
//! `follow-up: <lane or KI id>`).
//!
//! xtask does not link the editor, so the editor's side comes from checked-in snapshots that
//! `regia_editor` tests keep current: `docs/api-snapshots/editor-agent-methods.txt` (the method
//! table) and `docs/api-snapshots/editor-actions.txt` (registry actions, menu paths, palette
//! commands with their shortcuts, fixed keys and panels). The runtime methods come from
//! [`regia_agent::schema::METHODS`].
//!
//! Finding codes: `unclassified` (a method neither named by a control nor classified),
//! `stale_row` (a row for a method that is not shipped, that a control already names, or a second
//! row for one method), `gap_without_follow_up`, `ui_path_unknown` (a `panel`, `menu` or `shortcut`
//! row whose `ui` names nothing the snapshot lists) and `ratchet_grew` (a `gap` count above the
//! value stored in the file header; the counts may only fall).
//!
//! `cargo xtask seat-parity [--json]` runs it; `book-check` runs it whenever both files exist.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};

/// The classified list, relative to the workspace root.
pub const PATHS_FILE: &str = "crates/regia_editor/agent-ui-paths.ron";
/// The editor's UI surface snapshot, relative to the workspace root.
pub const ACTIONS_SNAPSHOT: &str = "docs/api-snapshots/editor-actions.txt";
/// The UI → agent allowlist, relative to the workspace root.
pub const ALLOWLIST_FILE: &str = "crates/regia_editor/agent-parity-allow.ron";
/// The JSON report's format version.
pub const FORMAT_VERSION: u32 = 1;

/// The agent → UI classes, in report order.
pub const PATH_CLASSES: &[&str] = &[
    "panel",
    "menu",
    "shortcut",
    "gesture",
    "cli",
    "protocol_only",
    "gap",
];

/// Separator of menu path segments, as the editor's menus and palette show them.
const MENU_SEP: &str = " ▸ ";

/// The class of one `agent-ui-paths.ron` row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PathClass {
    /// A panel shows the same data.
    Panel,
    /// A menu item does the same.
    Menu,
    /// A keyboard shortcut or palette command does the same.
    Shortcut,
    /// A viewport or canvas gesture does the same.
    Gesture,
    /// A `regia` command does the same.
    Cli,
    /// Session plumbing that reads or changes no project state.
    ProtocolOnly,
    /// No UI path yet.
    Gap,
}

impl PathClass {
    /// The class name the file and the report use.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Panel => "panel",
            Self::Menu => "menu",
            Self::Shortcut => "shortcut",
            Self::Gesture => "gesture",
            Self::Cli => "cli",
            Self::ProtocolOnly => "protocol_only",
            Self::Gap => "gap",
        }
    }
}

/// One row of `agent-ui-paths.ron`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PathRow {
    /// The agent method.
    pub method: String,
    /// How a person does or sees the same thing.
    pub class: PathClass,
    /// The UI path (required for every class but `protocol_only` and `gap`).
    #[serde(default)]
    pub ui: String,
    /// Why (required for `protocol_only`; for `gap` it carries `follow-up: <lane or KI id>`).
    #[serde(default)]
    pub note: String,
}

/// The stored `gap` counts of the file header (`// ratchet: ui_to_agent_gap = N, agent_to_ui_gap = M`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Ratchet {
    /// Allowlist rows of class `gap` (controls with no agent path).
    pub ui_to_agent_gap: usize,
    /// `agent-ui-paths.ron` rows of class `gap` (methods with no UI path).
    pub agent_to_ui_gap: usize,
}

/// The parsed `agent-ui-paths.ron`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathsFile {
    /// The ratchet header.
    pub ratchet: Ratchet,
    /// The rows, in file order.
    pub rows: Vec<PathRow>,
}

/// Parses `agent-ui-paths.ron` text: the ratchet header and the rows. A row that lacks the `ui` or
/// `note` its class needs is a parse error (the file is malformed, not merely out of date).
pub fn parse_paths(text: &str) -> Result<PathsFile, String> {
    let header = text
        .lines()
        .find_map(|line| line.trim().strip_prefix("// ratchet:"))
        .ok_or_else(|| {
            format!("{PATHS_FILE}: no `// ratchet: ui_to_agent_gap = N, agent_to_ui_gap = M` header")
        })?;
    let mut ui_to_agent = None;
    let mut agent_to_ui = None;
    for part in header.split(',') {
        let (key, value) = part.split_once('=').ok_or_else(|| {
            format!(
                "{PATHS_FILE}: ratchet entry `{}` is not `key = count`",
                part.trim()
            )
        })?;
        let value: usize = value
            .trim()
            .parse()
            .map_err(|_| format!("{PATHS_FILE}: ratchet count `{}` is not a number", value.trim()))?;
        match key.trim() {
            "ui_to_agent_gap" => ui_to_agent = Some(value),
            "agent_to_ui_gap" => agent_to_ui = Some(value),
            other => return Err(format!("{PATHS_FILE}: unknown ratchet key `{other}`")),
        }
    }
    let (Some(ui_to_agent_gap), Some(agent_to_ui_gap)) = (ui_to_agent, agent_to_ui) else {
        return Err(format!(
            "{PATHS_FILE}: the ratchet header needs ui_to_agent_gap and agent_to_ui_gap"
        ));
    };
    let rows: Vec<PathRow> = ron::from_str(text).map_err(|err| format!("{PATHS_FILE}: {err}"))?;
    for row in &rows {
        let needs_ui = !matches!(row.class, PathClass::ProtocolOnly | PathClass::Gap);
        if needs_ui && row.ui.trim().is_empty() {
            return Err(format!(
                "{PATHS_FILE}: `{}` ({}) has no `ui`",
                row.method,
                row.class.name()
            ));
        }
        if row.class == PathClass::ProtocolOnly && row.note.trim().is_empty() {
            return Err(format!(
                "{PATHS_FILE}: `{}` (protocol_only) has no `note`",
                row.method
            ));
        }
    }
    Ok(PathsFile {
        ratchet: Ratchet {
            ui_to_agent_gap,
            agent_to_ui_gap,
        },
        rows,
    })
}

/// The editor's UI surface, from `editor-actions.txt`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UiSurface {
    /// Registry action classes, one entry per action.
    pub action_classes: Vec<String>,
    /// Methods a registry action or a menu item names.
    pub named: BTreeSet<String>,
    /// Menu paths (`Menu ▸ Label`).
    pub menu_paths: BTreeSet<String>,
    /// Palette command ids.
    pub commands: BTreeSet<String>,
    /// Default chords of palette commands and the fixed editor keys.
    pub chords: BTreeSet<String>,
    /// Panel ids and titles.
    pub panels: BTreeSet<String>,
}

/// Parses `editor-actions.txt`.
pub fn parse_surface(text: &str) -> Result<UiSurface, String> {
    let mut surface = UiSurface::default();
    for (n, line) in text.lines().enumerate() {
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        let bad = || format!("{ACTIONS_SNAPSHOT}:{}: malformed line `{line}`", n + 1);
        let (kind, rest) = line.split_once(": ").ok_or_else(bad)?;
        let fields: Vec<&str> = rest.split('\t').collect();
        match (kind, fields.as_slice()) {
            ("action", [_id, _panel, class, via, _label]) => {
                surface.action_classes.push((*class).to_owned());
                if matches!(*class, "method" | "os_dialog" | "confirm") && !via.is_empty() {
                    surface.named.insert((*via).to_owned());
                }
            }
            ("menu", [path, method]) => {
                surface.menu_paths.insert((*path).to_owned());
                if !method.is_empty() {
                    surface.named.insert((*method).to_owned());
                }
            }
            ("command", [id, shortcut, _title]) => {
                surface.commands.insert((*id).to_owned());
                if !shortcut.is_empty() {
                    surface.chords.insert((*shortcut).to_owned());
                }
            }
            ("key", [chord, _what]) => {
                surface.chords.insert((*chord).to_owned());
            }
            ("panel", [id, title]) => {
                surface.panels.insert((*id).to_owned());
                surface.panels.insert((*title).to_owned());
            }
            _ => return Err(bad()),
        }
    }
    Ok(surface)
}

/// The allowlist's site classes (`regia_editor::agent_parity::SiteClass`; a class this list lacks
/// fails the parse, so a new class is noticed here).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum SiteClass {
    Method,
    Command,
    ViewOnly,
    OsDialog,
    Confirm,
    Gap,
}

impl SiteClass {
    fn name(self) -> &'static str {
        match self {
            Self::Method => "method",
            Self::Command => "command",
            Self::ViewOnly => "view_only",
            Self::OsDialog => "os_dialog",
            Self::Confirm => "confirm",
            Self::Gap => "gap",
        }
    }
}

/// The fields of an allowlist row this check reads (the row has more; serde skips them).
#[derive(Debug, Deserialize)]
struct AllowRow {
    class: SiteClass,
    #[serde(default)]
    via: String,
}

/// The allowlist rows' `(class, via)` pairs.
fn parse_allowlist(text: &str) -> Result<Vec<(String, String)>, String> {
    let rows: Vec<AllowRow> = ron::from_str(text).map_err(|err| format!("{ALLOWLIST_FILE}: {err}"))?;
    Ok(rows
        .into_iter()
        .map(|row| (row.class.name().to_owned(), row.via))
        .collect())
}

/// Everything the check reads, as text and lists, so tests can hand it fixtures.
#[derive(Debug, Clone, Default)]
pub struct Inputs {
    /// Editor extension method names (the editor method snapshot).
    pub editor_methods: Vec<String>,
    /// Runtime schema method names.
    pub runtime_methods: Vec<String>,
    /// `agent-parity-allow.ron` text.
    pub allowlist: String,
    /// `editor-actions.txt` text.
    pub surface: String,
    /// `agent-ui-paths.ron` text.
    pub paths: String,
}

/// One problem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    /// `agent_to_ui` or `ui_to_agent`.
    pub direction: &'static str,
    /// The finding code.
    pub code: &'static str,
    /// The method (or, for a ratchet finding, the counter) it is about.
    pub subject: String,
    /// What is wrong and what to do.
    pub message: String,
}

/// The check's result.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    /// UI controls by class (registry actions and allowlist sites).
    pub ui_to_agent: BTreeMap<String, usize>,
    /// Agent methods by class (`named` for methods a control names, then the row classes).
    pub agent_to_ui: BTreeMap<String, usize>,
    /// The stored ratchet.
    pub ratchet: Ratchet,
    /// The problems; empty means the check passes.
    pub findings: Vec<Finding>,
    /// Advice that does not fail the check (a ratchet that can be lowered).
    pub hints: Vec<String>,
}

impl Report {
    /// Whether the check passes.
    #[must_use]
    pub fn ok(&self) -> bool {
        self.findings.is_empty()
    }

    /// The JSON report (`format_version: 1`).
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "format_version": FORMAT_VERSION,
            "ok": self.ok(),
            "counts": {
                "ui_to_agent": self.ui_to_agent,
                "agent_to_ui": self.agent_to_ui,
            },
            "ratchet": {
                "ui_to_agent_gap": self.ratchet.ui_to_agent_gap,
                "agent_to_ui_gap": self.ratchet.agent_to_ui_gap,
            },
            "findings": self.findings.iter().map(|f| json!({
                "direction": f.direction,
                "code": f.code,
                "subject": f.subject,
                "message": f.message,
            })).collect::<Vec<_>>(),
        })
    }
}

/// Whether `note` names a follow-up: `follow-up: <lane>` (`v094-…`) or `follow-up: KI-…`.
fn has_follow_up(note: &str) -> bool {
    let Some((_, after)) = note.split_once("follow-up:") else {
        return false;
    };
    let token: String = after
        .trim_start()
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    let lane =
        token.starts_with('v') && token.contains('-') && token[1..].starts_with(|c: char| c.is_ascii_digit());
    let ki = token.starts_with("KI-") && token.len() > 3;
    lane || ki
}

/// Whether `ui` starts with menu path `path` (the whole path, or the path then more detail).
fn starts_with_menu_path(ui: &str, path: &str) -> bool {
    ui == path || ui.strip_prefix(path).is_some_and(|rest| rest.starts_with(' '))
}

/// Whether the `ui` of a `panel`, `menu` or `shortcut` row names something the editor has.
fn ui_path_known(class: PathClass, ui: &str, surface: &UiSurface) -> bool {
    let menu = || {
        surface
            .menu_paths
            .iter()
            .any(|path| starts_with_menu_path(ui, path))
    };
    match class {
        PathClass::Panel => {
            let head = ui.split(MENU_SEP).next().unwrap_or(ui);
            let head = head.split(": ").next().unwrap_or(head).trim();
            surface.panels.contains(head) || menu()
        }
        PathClass::Menu => menu(),
        PathClass::Shortcut => {
            // At least one token is a known command id or chord, and every token shaped like one
            // (a dotted id or a `+` chord) is known, so a misspelled id cannot hide behind a key.
            let known = |token: &str| surface.commands.contains(token) || surface.chords.contains(token);
            let tokens: Vec<&str> = ui
                .split(|c: char| c.is_whitespace() || matches!(c, '(' | ')' | ','))
                .filter(|token| !token.is_empty())
                .collect();
            tokens.iter().any(|token| known(token))
                && tokens
                    .iter()
                    .filter(|token| token.contains('.') || token.contains('+'))
                    .all(|token| known(token))
        }
        _ => true,
    }
}

/// Runs the check over `inputs`. Malformed input (a file that does not parse) is an error; every
/// rule violation is a [`Finding`].
pub fn evaluate(inputs: &Inputs) -> Result<Report, String> {
    let allow = parse_allowlist(&inputs.allowlist)?;
    let surface = parse_surface(&inputs.surface)?;
    let paths = parse_paths(&inputs.paths)?;
    let mut report = Report {
        ratchet: paths.ratchet,
        ..Report::default()
    };

    // UI → agent: registry actions and allowlist sites by class.
    for class in surface
        .action_classes
        .iter()
        .chain(allow.iter().map(|(class, _)| class))
    {
        *report.ui_to_agent.entry(class.clone()).or_default() += 1;
    }
    let mut named: BTreeSet<&str> = surface.named.iter().map(String::as_str).collect();
    for (class, via) in &allow {
        if matches!(class.as_str(), "method" | "os_dialog" | "confirm") && !via.is_empty() {
            named.insert(via.as_str());
        }
    }

    // Agent → UI.
    let shipped: BTreeSet<&str> = inputs
        .editor_methods
        .iter()
        .chain(&inputs.runtime_methods)
        .map(String::as_str)
        .collect();
    let mut rows: BTreeMap<&str, &PathRow> = BTreeMap::new();
    for row in &paths.rows {
        let subject = row.method.as_str();
        if rows.insert(subject, row).is_some() {
            report.findings.push(Finding {
                direction: "agent_to_ui",
                code: "stale_row",
                subject: subject.to_owned(),
                message: format!("`{subject}` has more than one row in {PATHS_FILE}; keep one"),
            });
            continue;
        }
        if !shipped.contains(subject) {
            report.findings.push(Finding {
                direction: "agent_to_ui",
                code: "stale_row",
                subject: subject.to_owned(),
                message: format!(
                    "`{subject}` is not an editor or runtime agent method; remove its row from {PATHS_FILE}"
                ),
            });
            continue;
        }
        if named.contains(subject) {
            report.findings.push(Finding {
                direction: "agent_to_ui",
                code: "stale_row",
                subject: subject.to_owned(),
                message: format!("a UI control already names `{subject}`; remove its row from {PATHS_FILE}"),
            });
            continue;
        }
        if row.class == PathClass::Gap && !has_follow_up(&row.note) {
            report.findings.push(Finding {
                direction: "agent_to_ui",
                code: "gap_without_follow_up",
                subject: subject.to_owned(),
                message: format!(
                    "`{subject}` is a gap with no follow-up; write `follow-up: <lane or KI id>` in its note"
                ),
            });
        }
        if !ui_path_known(row.class, &row.ui, &surface) {
            report.findings.push(Finding {
                direction: "agent_to_ui",
                code: "ui_path_unknown",
                subject: subject.to_owned(),
                message: format!(
                    "`{subject}` ({}) names `{}`, which is not a {} the editor lists in {ACTIONS_SNAPSHOT}",
                    row.class.name(),
                    row.ui,
                    match row.class {
                        PathClass::Panel => "panel or menu path",
                        PathClass::Menu => "menu path",
                        _ => "palette command id or shortcut",
                    }
                ),
            });
        }
    }
    for method in &shipped {
        if named.contains(method) {
            *report.agent_to_ui.entry("named".into()).or_default() += 1;
        } else if let Some(row) = rows.get(method) {
            *report.agent_to_ui.entry(row.class.name().into()).or_default() += 1;
        } else {
            report.findings.push(Finding {
                direction: "agent_to_ui",
                code: "unclassified",
                subject: (*method).to_owned(),
                message: format!(
                    "no UI control names `{method}` and {PATHS_FILE} has no row for it; add one \
                     (panel, menu, shortcut, gesture, cli, protocol_only with a note, or gap with a follow-up)"
                ),
            });
        }
    }
    for class in PATH_CLASSES {
        report.agent_to_ui.entry((*class).into()).or_default();
    }
    report.agent_to_ui.entry("named".into()).or_default();

    // The ratchet: gap counts may only fall.
    let gaps = [
        (
            "ui_to_agent",
            "ui_to_agent_gap",
            report.ui_to_agent.get("gap").copied().unwrap_or(0),
            paths.ratchet.ui_to_agent_gap,
        ),
        (
            "agent_to_ui",
            "agent_to_ui_gap",
            report.agent_to_ui.get("gap").copied().unwrap_or(0),
            paths.ratchet.agent_to_ui_gap,
        ),
    ];
    for (direction, key, now, stored) in gaps {
        if now > stored {
            report.findings.push(Finding {
                direction,
                code: "ratchet_grew",
                subject: key.to_owned(),
                message: format!(
                    "{now} `gap` rows, more than the {stored} the {PATHS_FILE} header allows; give the new \
                     ones a UI (or an agent path) instead of a gap"
                ),
            });
        } else if now < stored {
            report.hints.push(format!(
                "{key} fell to {now} (header says {stored}); lower the header in {PATHS_FILE}"
            ));
        }
    }
    Ok(report)
}

/// Method names of the editor method snapshot.
fn editor_methods(root: &Path) -> Result<Vec<String>> {
    let path = root.join(crate::editor_agent_coverage::SNAPSHOT_PATH);
    let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let methods = crate::editor_agent_coverage::parse_snapshot(&text).map_err(anyhow::Error::msg)?;
    Ok(methods.into_iter().map(|method| method.name).collect())
}

/// Reads the workspace's inputs.
pub fn workspace_inputs(root: &Path) -> Result<Inputs> {
    let read = |rel: &str| {
        let path = root.join(rel);
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))
    };
    Ok(Inputs {
        editor_methods: editor_methods(root)?,
        runtime_methods: regia_agent::schema::METHODS
            .iter()
            .map(|schema| schema.name.to_owned())
            .collect(),
        allowlist: read(ALLOWLIST_FILE)?,
        surface: read(ACTIONS_SNAPSHOT)?,
        paths: read(PATHS_FILE)?,
    })
}

/// Runs the check over the workspace.
pub fn check(root: &Path) -> Result<Report> {
    let inputs = workspace_inputs(root)?;
    evaluate(&inputs).map_err(anyhow::Error::msg)
}

/// Whether the workspace has the files the check reads (`book-check` skips it otherwise).
#[must_use]
pub fn present(root: &Path) -> bool {
    root.join(PATHS_FILE).is_file() && root.join(ACTIONS_SNAPSHOT).is_file()
}

/// Runs `cargo xtask seat-parity [--json]` and returns the exit code.
pub fn run(root: &Path, json_out: bool) -> Result<ExitCode> {
    if !present(root) {
        bail!("seat-parity needs {PATHS_FILE} and {ACTIONS_SNAPSHOT}");
    }
    let report = check(root)?;
    if json_out {
        println!("{}", serde_json::to_string_pretty(&report.to_json())?);
    } else {
        for finding in &report.findings {
            eprintln!(
                "error: [{} {}] {}",
                finding.direction, finding.code, finding.message
            );
        }
        for hint in &report.hints {
            println!("hint: {hint}");
        }
        let fmt = |counts: &BTreeMap<String, usize>| {
            counts
                .iter()
                .map(|(class, n)| format!("{class} {n}"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        println!("seat-parity: ui_to_agent: {}", fmt(&report.ui_to_agent));
        println!("seat-parity: agent_to_ui: {}", fmt(&report.agent_to_ui));
        if report.ok() {
            println!("seat-parity: ok");
        } else {
            eprintln!("seat-parity: {} finding(s)", report.findings.len());
        }
    }
    Ok(if report.ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALLOW: &str = r#"// fixture
[
    (file:"a.rs",line:1,call:"button",text:"ui.button(\"Save\")",class:method,via:"editor.save"),
    (file:"a.rs",line:2,call:"button",text:"ui.button(\"Scroll\")",class:view_only,via:""),
    (file:"b.rs",line:3,call:"button",text:"ui.button(\"Rig\")",class:gap,via:"",note:"rig"),
]
"#;

    const SURFACE: &str = "# format: 1\n\
        action: file.open\tshell.file\tos_dialog\teditor.open\tOpen…\n\
        action: create.cube\tshell.create\tcommand\tcreate.cube\tCube\n\
        menu: File ▸ Open…\teditor.open\n\
        menu: Window ▸ Layout ▸ Save layout…\teditor.layout_save_menu\n\
        command: edit.undo\tCtrl+Z\tUndo\n\
        command: view.focus\tF\tFocus selection\n\
        key: Ctrl+Shift+P\tthe command palette\n\
        panel: outliner\tOutliner\n\
        panel: output_log\tOutput Log\n";

    fn inputs(paths: &str, editor: &[&str]) -> Inputs {
        Inputs {
            editor_methods: editor.iter().map(|s| (*s).to_owned()).collect(),
            runtime_methods: vec!["logs.read".into()],
            allowlist: ALLOW.into(),
            surface: SURFACE.into(),
            paths: paths.into(),
        }
    }

    const CLEAN: &str = r#"// ratchet: ui_to_agent_gap = 1, agent_to_ui_gap = 1
[
    (method: "editor.outliner_state", class: panel, ui: "Outliner"),
    (method: "editor.layout_save", class: menu, ui: "Window ▸ Layout ▸ Save layout…"),
    (method: "editor.focus", class: shortcut, ui: "F (view.focus)"),
    (method: "editor.gizmo_drag", class: gesture, ui: "Viewport: drag a gizmo handle"),
    (method: "editor.export", class: cli, ui: "regia asset export"),
    (method: "agent.hello", class: protocol_only, note: "session handshake; no project state"),
    (method: "editor.foo", class: gap, note: "no UI; follow-up: v094-gs-parity-ui-gaps"),
    (method: "logs.read", class: panel, ui: "Output Log"),
]
"#;

    const EDITOR: &[&str] = &[
        "editor.save",
        "editor.open",
        "editor.layout_save_menu",
        "editor.outliner_state",
        "editor.layout_save",
        "editor.focus",
        "editor.gizmo_drag",
        "editor.export",
        "agent.hello",
        "editor.foo",
    ];

    fn codes(report: &Report) -> Vec<(&'static str, &str)> {
        report
            .findings
            .iter()
            .map(|f| (f.code, f.subject.as_str()))
            .collect()
    }

    #[test]
    fn seat_parity_clean_fixture_passes() {
        let report = evaluate(&inputs(CLEAN, EDITOR)).expect("evaluate");
        assert!(report.ok(), "{:?}", report.findings);
        assert_eq!(report.agent_to_ui["named"], 3);
        assert_eq!(report.agent_to_ui["gap"], 1);
        assert_eq!(report.agent_to_ui["panel"], 2);
        assert_eq!(report.ui_to_agent["gap"], 1);
        assert_eq!(report.ui_to_agent["os_dialog"], 1);
        assert_eq!(report.ui_to_agent["command"], 1);
    }

    #[test]
    fn seat_parity_unclassified_fails() {
        let mut editor = EDITOR.to_vec();
        editor.push("editor.new_thing");
        let report = evaluate(&inputs(CLEAN, &editor)).expect("evaluate");
        assert_eq!(codes(&report), vec![("unclassified", "editor.new_thing")]);
        assert_eq!(report.findings[0].direction, "agent_to_ui");
    }

    #[test]
    fn seat_parity_stale_row_fails() {
        let editor: Vec<&str> = EDITOR.iter().copied().filter(|m| *m != "editor.export").collect();
        let report = evaluate(&inputs(CLEAN, &editor)).expect("evaluate");
        assert_eq!(codes(&report), vec![("stale_row", "editor.export")]);
        // A row for a method a control already names is stale too.
        let named = CLEAN.replace("editor.export", "editor.save");
        let report = evaluate(&inputs(&named, EDITOR)).expect("evaluate");
        assert!(
            codes(&report).contains(&("stale_row", "editor.save")),
            "{:?}",
            report.findings
        );
    }

    #[test]
    fn seat_parity_gap_without_follow_up_fails() {
        let paths = CLEAN.replace("no UI; follow-up: v094-gs-parity-ui-gaps", "no UI yet");
        let report = evaluate(&inputs(&paths, EDITOR)).expect("evaluate");
        assert_eq!(codes(&report), vec![("gap_without_follow_up", "editor.foo")]);
        let ki = CLEAN.replace("v094-gs-parity-ui-gaps", "KI-ED-123");
        assert!(evaluate(&inputs(&ki, EDITOR)).expect("evaluate").ok());
    }

    #[test]
    fn seat_parity_ui_path_unknown_fails() {
        for (from, to, method) in [
            (
                "ui: \"Outliner\"",
                "ui: \"Outliner Plus\"",
                "editor.outliner_state",
            ),
            (
                "Window ▸ Layout ▸ Save layout…",
                "Window ▸ Layout ▸ Keep layout",
                "editor.layout_save",
            ),
            ("F (view.focus)", "G (view.frame)", "editor.focus"),
            ("F (view.focus)", "F (view.focuss)", "editor.focus"),
        ] {
            let paths = CLEAN.replace(from, to);
            let report = evaluate(&inputs(&paths, EDITOR)).expect("evaluate");
            assert_eq!(codes(&report), vec![("ui_path_unknown", method)], "{to}");
        }
    }

    #[test]
    fn seat_parity_ratchet_grew_fails() {
        let paths = CLEAN.replace("agent_to_ui_gap = 1", "agent_to_ui_gap = 0");
        let report = evaluate(&inputs(&paths, EDITOR)).expect("evaluate");
        assert_eq!(codes(&report), vec![("ratchet_grew", "agent_to_ui_gap")]);
        let paths = CLEAN.replace("ui_to_agent_gap = 1", "ui_to_agent_gap = 0");
        let report = evaluate(&inputs(&paths, EDITOR)).expect("evaluate");
        assert_eq!(codes(&report), vec![("ratchet_grew", "ui_to_agent_gap")]);
        assert_eq!(report.findings[0].direction, "ui_to_agent");
        // A count that fell passes with a hint to lower the header.
        let paths = CLEAN.replace("agent_to_ui_gap = 1", "agent_to_ui_gap = 3");
        let report = evaluate(&inputs(&paths, EDITOR)).expect("evaluate");
        assert!(report.ok());
        assert_eq!(report.hints.len(), 1);
    }

    #[test]
    fn seat_parity_malformed_rows_are_errors() {
        let no_note = CLEAN.replace(", note: \"session handshake; no project state\"", "");
        assert!(evaluate(&inputs(&no_note, EDITOR)).is_err());
        let no_ui = CLEAN.replace(", ui: \"regia asset export\"", "");
        assert!(evaluate(&inputs(&no_ui, EDITOR)).is_err());
        let no_header = CLEAN.replacen("// ratchet: ui_to_agent_gap = 1, agent_to_ui_gap = 1", "", 1);
        assert!(evaluate(&inputs(&no_header, EDITOR)).is_err());
        let bad_class = CLEAN.replace("class: cli", "class: script");
        assert!(evaluate(&inputs(&bad_class, EDITOR)).is_err());
    }

    #[test]
    fn seat_parity_json_shape() {
        let mut editor = EDITOR.to_vec();
        editor.push("editor.new_thing");
        let report = evaluate(&inputs(CLEAN, &editor)).expect("evaluate");
        let text = serde_json::to_string(&report.to_json()).expect("serialize");
        let value: Value = serde_json::from_str(&text).expect("parse");
        assert_eq!(value["format_version"], 1);
        assert_eq!(value["ok"], false);
        for class in PATH_CLASSES {
            assert!(value["counts"]["agent_to_ui"][class].is_u64(), "{class}");
        }
        assert!(value["counts"]["ui_to_agent"]["method"].is_u64());
        let finding = &value["findings"][0];
        assert_eq!(finding["direction"], "agent_to_ui");
        assert_eq!(finding["code"], "unclassified");
        assert_eq!(finding["subject"], "editor.new_thing");
        assert!(finding["message"].is_string());
    }

    fn workspace_root() -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
    }

    #[test]
    fn seat_parity_workspace_has_no_findings() {
        let report = check(&workspace_root()).expect("check");
        let lines: Vec<String> = report
            .findings
            .iter()
            .map(|f| format!("[{} {}] {}", f.direction, f.code, f.message))
            .collect();
        assert!(report.ok(), "seat-parity findings:\n{}", lines.join("\n"));
    }

    #[test]
    fn seat_parity_removing_a_row_names_the_method() {
        let mut inputs = workspace_inputs(&workspace_root()).expect("inputs");
        let paths = parse_paths(&inputs.paths).expect("parse");
        let row = paths.rows.first().expect("at least one row");
        let needle = format!("(method: \"{}\",", row.method);
        let kept: Vec<&str> = inputs
            .paths
            .lines()
            .filter(|line| !line.contains(&needle))
            .collect();
        inputs.paths = kept.join("\n");
        let report = evaluate(&inputs).expect("evaluate");
        assert!(
            report.findings.iter().any(|f| f.code == "unclassified"
                && f.subject == row.method
                && f.message.contains(&row.method)),
            "{:?}",
            report.findings
        );
    }
}
