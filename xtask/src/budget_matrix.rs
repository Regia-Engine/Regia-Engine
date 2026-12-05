// SPDX-License-Identifier: MPL-2.0
//! The agreed performance budget matrix, `docs/perf-budgets.md` (ADR-10119, v0.8 exit bar 4).
//!
//! The matrix is a markdown document with four kinds of table, told apart by their header row:
//!
//! - the device table (`| Device id | Device | Host | Stands for | Farm |`): every device the build machines has (`Farm` is `yes`)
//!   and every reference class it does not have (`Farm` is `no device`);
//! - the metric table (`| Metric id | Metric | Unit |`);
//! - matrix tables (`| Row | Device | Metric | Scene / tier | Bar | Source | Command | Baseline | Status |`), one row per
//!   measured cell;
//! - the tool-gap table (`| Gap | What is missing | Rows | Proposed tool |`).
//!
//! [`check_text`] enforces what exit bar 4 needs from the document itself: every (device, metric) pair has at least
//! one row; every row names a bar, a source, a command (or a tool gap) and a status from the fixed vocabulary; a farm
//! device is never `no device`; a device the build machines does not have is never claimed as measured; a `baseline` or
//! `recorded` row carries its number; every `cargo` command in a Command cell names a real workspace package, test,
//! example, bench or `xtask` subcommand; and a project question with a default is present. It does not run any command:
//! the numbers come from the device runs the document cites.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// The matrix document, relative to the repository root.
pub const MATRIX_PATH: &str = "docs/perf-budgets.md";

const DEVICE_HEADER: [&str; 5] = ["Device id", "Device", "Host", "Stands for", "Farm"];
const METRIC_HEADER: [&str; 3] = ["Metric id", "Metric", "Unit"];
const ROW_HEADER: [&str; 9] = [
    "Row",
    "Device",
    "Metric",
    "Scene / tier",
    "Bar",
    "Source",
    "Command",
    "Baseline",
    "Status",
];
const GAP_HEADER: [&str; 4] = ["Gap", "What is missing", "Rows", "Proposed tool"];

/// One device or reference class of the device table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    /// The id rows use (`deck`, `rtx5080`, ...).
    pub id: String,
    /// True when the build machines has the device; false for a reference class marked `no device`.
    pub farm: bool,
    /// The 1-based line of the device row.
    pub line: usize,
}

/// The status of one matrix row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// Measured on the base this matrix was written against (the Baseline cell holds the number).
    Baseline,
    /// The newest number from an earlier recorded round; the run on the current head is owed.
    Recorded,
    /// Runnable today with the named command, never recorded yet.
    Owed,
    /// No command measures it yet; the payload is the gap id (`G-01`).
    ToolGap(String),
    /// The metric does not apply to the device; the payload is the reason.
    NotApplicable(String),
    /// A reference class the build machines does not have (`no device`, with the purchase in the Bar or Source cell).
    NoDevice,
    /// The M1-floor form of [`Status::NoDevice`]: `not measured: no device`.
    NotMeasuredNoDevice,
}

impl Status {
    fn parse(cell: &str) -> Option<Status> {
        let cell = cell.trim();
        let lower = cell.to_ascii_lowercase();
        if lower == "baseline" {
            return Some(Status::Baseline);
        }
        if lower == "recorded" {
            return Some(Status::Recorded);
        }
        if lower == "owed" {
            return Some(Status::Owed);
        }
        if lower == "no device" {
            return Some(Status::NoDevice);
        }
        if lower == "not measured: no device" {
            return Some(Status::NotMeasuredNoDevice);
        }
        if let Some(rest) = lower.strip_prefix("tool gap ") {
            let id = rest.trim().to_ascii_uppercase();
            if !id.is_empty() && !id.contains(' ') {
                return Some(Status::ToolGap(id));
            }
            return None;
        }
        if let Some(rest) = cell.strip_prefix("n/a:") {
            let reason = rest.trim();
            if !reason.is_empty() {
                return Some(Status::NotApplicable(reason.to_string()));
            }
        }
        None
    }

    fn claims_number(&self) -> bool {
        matches!(self, Status::Baseline | Status::Recorded)
    }

    fn claims_device(&self) -> bool {
        matches!(self, Status::Baseline | Status::Recorded | Status::Owed)
    }

    fn is_no_device(&self) -> bool {
        matches!(self, Status::NoDevice | Status::NotMeasuredNoDevice)
    }
}

/// One row of a matrix table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// The row id, `<device>.<metric>[.<suffix>]`.
    pub id: String,
    /// The device id.
    pub device: String,
    /// The metric id.
    pub metric: String,
    /// The Scene / tier cell.
    pub scene: String,
    /// The Bar cell.
    pub bar: String,
    /// The Source cell.
    pub source: String,
    /// The Command cell.
    pub command: String,
    /// The Baseline cell.
    pub baseline: String,
    /// The parsed Status cell, `None` when it is not in the vocabulary.
    pub status: Option<Status>,
    /// The Status cell as written.
    pub status_text: String,
    /// The 1-based line of the row.
    pub line: usize,
}

/// The parsed document.
#[derive(Debug, Clone, Default)]
pub struct Matrix {
    /// The device table.
    pub devices: Vec<Device>,
    /// The metric ids, in table order.
    pub metrics: Vec<String>,
    /// Every matrix row of every matrix table.
    pub rows: Vec<Row>,
    /// The tool-gap ids.
    pub gaps: BTreeSet<String>,
    /// True when a `## Project question` heading exists.
    pub owner_question: bool,
    /// True when that section has a line starting with `Default:` (or `**Default:**`).
    pub owner_default: bool,
}

/// One problem the check found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    /// The 1-based line, 0 for a whole-document problem.
    pub line: usize,
    /// A lowercase code (`cell_missing`, `status_unknown`, ...).
    pub code: &'static str,
    /// What is wrong.
    pub message: String,
}

/// The result of [`check`].
#[derive(Debug, Clone)]
pub struct Report {
    /// The parsed document.
    pub matrix: Matrix,
    /// Every problem, in line order.
    pub findings: Vec<Finding>,
}

fn cells(line: &str) -> Option<Vec<String>> {
    let t = line.trim();
    if !t.starts_with('|') || !t.ends_with('|') || t.len() < 2 {
        return None;
    }
    let inner = &t[1..t.len() - 1];
    // A `|` inside backticks is part of a command, not a column break.
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_code = false;
    let mut chars = inner.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '`' => {
                in_code = !in_code;
                cur.push(c);
            }
            '\\' if chars.peek() == Some(&'|') => {
                cur.push('|');
                chars.next();
            }
            '|' if !in_code => {
                out.push(cur.trim().to_string());
                cur.clear();
            }
            _ => cur.push(c),
        }
    }
    out.push(cur.trim().to_string());
    Some(out)
}

fn is_separator(cells: &[String]) -> bool {
    !cells.is_empty()
        && cells
            .iter()
            .all(|c| !c.is_empty() && c.chars().all(|ch| ch == '-' || ch == ':' || ch == ' '))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Table {
    None,
    Devices,
    Metrics,
    Rows,
    Gaps,
}

fn strip_code(cell: &str) -> String {
    cell.trim().trim_matches('`').trim().to_string()
}

/// Parse the document text.
pub fn parse(text: &str) -> Matrix {
    let mut m = Matrix::default();
    let mut table = Table::None;
    let mut in_owner = false;
    for (idx, line) in text.lines().enumerate() {
        let no = idx + 1;
        let trimmed = line.trim_start();
        if trimmed.starts_with('#') {
            let title = trimmed.trim_start_matches('#').trim();
            in_owner = title.eq_ignore_ascii_case("project question");
            if in_owner {
                m.owner_question = true;
            }
            table = Table::None;
            continue;
        }
        if in_owner && (trimmed.starts_with("Default:") || trimmed.starts_with("**Default:**")) {
            m.owner_default = true;
        }
        let Some(row) = cells(line) else {
            table = Table::None;
            continue;
        };
        if is_separator(&row) {
            continue;
        }
        let header: Vec<&str> = row.iter().map(String::as_str).collect();
        if header == DEVICE_HEADER {
            table = Table::Devices;
            continue;
        }
        if header == METRIC_HEADER {
            table = Table::Metrics;
            continue;
        }
        if header == ROW_HEADER {
            table = Table::Rows;
            continue;
        }
        if header == GAP_HEADER {
            table = Table::Gaps;
            continue;
        }
        match table {
            Table::None => {}
            Table::Devices if row.len() == DEVICE_HEADER.len() => {
                let farm = row[4].trim().eq_ignore_ascii_case("yes");
                m.devices.push(Device {
                    id: strip_code(&row[0]),
                    farm,
                    line: no,
                });
            }
            Table::Metrics if row.len() == METRIC_HEADER.len() => m.metrics.push(strip_code(&row[0])),
            Table::Rows if row.len() == ROW_HEADER.len() => m.rows.push(Row {
                id: strip_code(&row[0]),
                device: strip_code(&row[1]),
                metric: strip_code(&row[2]),
                scene: row[3].clone(),
                bar: row[4].clone(),
                source: row[5].clone(),
                command: row[6].clone(),
                baseline: row[7].clone(),
                status: Status::parse(&row[8]),
                status_text: row[8].clone(),
                line: no,
            }),
            Table::Gaps if row.len() == GAP_HEADER.len() => {
                m.gaps.insert(strip_code(&row[0]).to_ascii_uppercase());
            }
            // A row with the wrong column count inside a known table.
            Table::Devices | Table::Metrics | Table::Rows | Table::Gaps => {
                m.rows.push(Row {
                    id: String::new(),
                    device: String::new(),
                    metric: String::new(),
                    scene: String::new(),
                    bar: String::new(),
                    source: String::new(),
                    command: String::new(),
                    baseline: String::new(),
                    status: None,
                    status_text: format!("<{} columns>", row.len()),
                    line: no,
                });
            }
        }
    }
    m
}

/// What the command check can look up in the tree: workspace packages and `xtask` subcommands.
pub trait Tree {
    /// The directory of a workspace package, `None` when no member has that name.
    fn package_dir(&self, name: &str) -> Option<PathBuf>;
    /// True when `cargo xtask <name>` is a subcommand.
    fn has_xtask(&self, name: &str) -> bool;
}

/// The real repository: members under `crates/*`, `samples/*`, `samples/*/android` and `xtask`, and the `Cmd` enum
/// of `xtask/src/main.rs`.
pub struct RepoTree {
    packages: BTreeMap<String, PathBuf>,
    xtask_main: String,
}

impl RepoTree {
    /// Read the package names and the xtask command list under `root`.
    pub fn new(root: &Path) -> Result<RepoTree> {
        let mut packages = BTreeMap::new();
        let mut dirs = vec![root.join("xtask")];
        for parent in ["crates", "samples"] {
            let Ok(entries) = std::fs::read_dir(root.join(parent)) else {
                continue;
            };
            for e in entries.flatten() {
                let p = e.path();
                if p.is_dir() {
                    dirs.push(p.join("android"));
                    dirs.push(p);
                }
            }
        }
        for dir in dirs {
            let manifest = dir.join("Cargo.toml");
            let Ok(text) = std::fs::read_to_string(&manifest) else {
                continue;
            };
            let Ok(value) = text.parse::<toml::Table>() else {
                continue;
            };
            if let Some(name) = value
                .get("package")
                .and_then(|p| p.get("name"))
                .and_then(|n| n.as_str())
            {
                packages.insert(name.to_string(), dir);
            }
        }
        let main = root.join("xtask/src/main.rs");
        let xtask_main =
            std::fs::read_to_string(&main).with_context(|| format!("read {}", main.display()))?;
        Ok(RepoTree { packages, xtask_main })
    }
}

fn camel(kebab: &str) -> String {
    kebab
        .split('-')
        .map(|part| {
            let mut c = part.chars();
            match c.next() {
                Some(f) => f.to_ascii_uppercase().to_string() + c.as_str(),
                None => String::new(),
            }
        })
        .collect()
}

impl Tree for RepoTree {
    fn package_dir(&self, name: &str) -> Option<PathBuf> {
        self.packages.get(name).cloned()
    }

    fn has_xtask(&self, name: &str) -> bool {
        let variant = camel(name);
        self.xtask_main.lines().any(|l| {
            let t = l.trim_start();
            t.strip_prefix(variant.as_str())
                .is_some_and(|rest| rest.starts_with(',') || rest.starts_with('(') || rest.starts_with(" {"))
        }) || self.xtask_main.contains(&format!("name = \"{name}\""))
    }
}

fn code_spans(cell: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = cell;
    while let Some(start) = rest.find('`') {
        let after = &rest[start + 1..];
        let Some(end) = after.find('`') else { break };
        out.push(after[..end].to_string());
        rest = &after[end + 1..];
    }
    out
}

fn target_exists(dir: &Path, kind: &str, name: &str) -> bool {
    dir.join(kind).join(format!("{name}.rs")).is_file() || dir.join(kind).join(name).join("main.rs").is_file()
}

fn check_command(span: &str, tree: &dyn Tree, line: usize, out: &mut Vec<Finding>) {
    let tokens: Vec<&str> = span.split_whitespace().collect();
    let Some(cargo_at) = tokens.iter().position(|t| *t == "cargo") else {
        return;
    };
    let args = &tokens[cargo_at + 1..];
    // `cargo +toolchain ...` and `cargo ndk -t arm64-v8a ...` keep their package flags further on.
    if args.first() == Some(&"xtask") {
        match args.get(1) {
            Some(sub) if tree.has_xtask(sub) => {}
            Some(sub) => out.push(Finding {
                line,
                code: "command_unknown_xtask",
                message: format!("`cargo xtask {sub}` is not an xtask subcommand"),
            }),
            None => out.push(Finding {
                line,
                code: "command_unknown_xtask",
                message: "`cargo xtask` without a subcommand".to_string(),
            }),
        }
        return;
    }
    // Everything after a bare `--` belongs to the binary, not to cargo.
    let cut = args.iter().position(|t| *t == "--").unwrap_or(args.len());
    let flag_before_cut = |name: &str| -> Option<&str> {
        args[..cut]
            .iter()
            .position(|t| *t == name)
            .and_then(|i| args.get(i + 1).copied())
    };
    let package = flag_before_cut("-p").or_else(|| flag_before_cut("--package"));
    let Some(package) = package else {
        return;
    };
    let Some(dir) = tree.package_dir(package) else {
        out.push(Finding {
            line,
            code: "command_unknown_package",
            message: format!("`-p {package}` is not a workspace package"),
        });
        return;
    };
    for (option, kind) in [
        ("--test", "tests"),
        ("--example", "examples"),
        ("--bench", "benches"),
    ] {
        if let Some(name) = flag_before_cut(option)
            && !target_exists(&dir, kind, name)
        {
            out.push(Finding {
                line,
                code: "command_unknown_target",
                message: format!("`{option} {name}`: no {kind}/{name}.rs in package `{package}`"),
            });
        }
    }
}

fn empty(cell: &str) -> bool {
    let t = cell.trim();
    t.is_empty() || t == "-" || t == "—"
}

/// Check the parsed document. `tree` resolves the commands; `None` skips the command check.
pub fn check_matrix(m: &Matrix, tree: Option<&dyn Tree>) -> Vec<Finding> {
    let mut out = Vec::new();
    if m.devices.is_empty() {
        out.push(Finding {
            line: 0,
            code: "no_devices",
            message: "no device table".to_string(),
        });
    }
    if m.metrics.is_empty() {
        out.push(Finding {
            line: 0,
            code: "no_metrics",
            message: "no metric table".to_string(),
        });
    }
    if m.rows.is_empty() {
        out.push(Finding {
            line: 0,
            code: "no_rows",
            message: "no matrix rows".to_string(),
        });
    }
    if !m.owner_question {
        out.push(Finding {
            line: 0,
            code: "owner_question_missing",
            message: "no `## Project question` section".to_string(),
        });
    } else if !m.owner_default {
        out.push(Finding {
            line: 0,
            code: "owner_default_missing",
            message: "the project question has no `Default:` line".to_string(),
        });
    }
    let devices: BTreeMap<&str, &Device> = m.devices.iter().map(|d| (d.id.as_str(), d)).collect();
    let metrics: BTreeSet<&str> = m.metrics.iter().map(String::as_str).collect();
    let mut seen_ids = BTreeSet::new();
    let mut cells_seen: BTreeSet<(&str, &str)> = BTreeSet::new();
    for row in &m.rows {
        let line = row.line;
        if row.id.is_empty() && row.device.is_empty() {
            out.push(Finding {
                line,
                code: "row_columns",
                message: format!("table row with the wrong column count ({})", row.status_text),
            });
            continue;
        }
        if !seen_ids.insert(row.id.as_str()) {
            out.push(Finding {
                line,
                code: "row_duplicate_id",
                message: format!("row id `{}` repeats", row.id),
            });
        }
        let prefix = format!("{}.{}", row.device, row.metric);
        if row.id != prefix && !row.id.starts_with(&format!("{prefix}.")) {
            out.push(Finding {
                line,
                code: "row_id_mismatch",
                message: format!("row id `{}` does not start with `{prefix}`", row.id),
            });
        }
        let device = devices.get(row.device.as_str());
        if device.is_none() {
            out.push(Finding {
                line,
                code: "row_unknown_device",
                message: format!("device `{}` is not in the device table", row.device),
            });
        }
        if !metrics.contains(row.metric.as_str()) {
            out.push(Finding {
                line,
                code: "row_unknown_metric",
                message: format!("metric `{}` is not in the metric table", row.metric),
            });
        }
        cells_seen.insert((row.device.as_str(), row.metric.as_str()));
        for (name, cell) in [
            ("Bar", &row.bar),
            ("Source", &row.source),
            ("Command", &row.command),
        ] {
            if empty(cell) {
                out.push(Finding {
                    line,
                    code: "row_empty_field",
                    message: format!("`{}`: empty {name}", row.id),
                });
            }
        }
        let Some(status) = &row.status else {
            out.push(Finding {
                line,
                code: "status_unknown",
                message: format!(
                    "`{}`: status `{}` is not one of baseline, recorded, owed, tool gap G-nn, n/a: <reason>, no device, \
                     not measured: no device",
                    row.id, row.status_text
                ),
            });
            continue;
        };
        if status.claims_number() && empty(&row.baseline) {
            out.push(Finding {
                line,
                code: "baseline_missing",
                message: format!(
                    "`{}` is `{}` but its Baseline cell is empty",
                    row.id, row.status_text
                ),
            });
        }
        if let Some(d) = device {
            if d.farm && status.is_no_device() {
                out.push(Finding {
                    line,
                    code: "farm_device_no_device",
                    message: format!(
                        "`{}`: `{}` is a farm device but the row says no device",
                        row.id, d.id
                    ),
                });
            }
            if !d.farm && status.claims_device() {
                out.push(Finding {
                    line,
                    code: "no_device_measured",
                    message: format!(
                        "`{}`: the farm has no `{}` but the row is `{}`",
                        row.id, d.id, row.status_text
                    ),
                });
            }
        }
        if let Status::ToolGap(id) = status
            && !m.gaps.contains(id)
        {
            out.push(Finding {
                line,
                code: "gap_unknown",
                message: format!(
                    "`{}` names tool gap {id}, which is not in the tool-gap table",
                    row.id
                ),
            });
        }
        if let Some(tree) = tree {
            for span in code_spans(&row.command) {
                check_command(&span, tree, line, &mut out);
            }
        }
    }
    for d in &m.devices {
        for metric in &m.metrics {
            if !cells_seen.contains(&(d.id.as_str(), metric.as_str())) {
                out.push(Finding {
                    line: d.line,
                    code: "cell_missing",
                    message: format!("no row for device `{}`, metric `{metric}`", d.id),
                });
            }
        }
    }
    out.sort_by_key(|f| f.line);
    out
}

/// Parse and check a document text against `tree`.
pub fn check_text(text: &str, tree: Option<&dyn Tree>) -> Report {
    let matrix = parse(text);
    let findings = check_matrix(&matrix, tree);
    Report { matrix, findings }
}

/// Read and check [`MATRIX_PATH`] under the repository `root`.
pub fn check(root: &Path) -> Result<Report> {
    let path = root.join(MATRIX_PATH);
    let text = std::fs::read_to_string(&path).with_context(|| format!("budget matrix {}", path.display()))?;
    let tree = RepoTree::new(root)?;
    Ok(check_text(&text, Some(&tree)))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeTree;

    impl Tree for FakeTree {
        fn package_dir(&self, name: &str) -> Option<PathBuf> {
            (name == "regia_detsim").then(|| PathBuf::from("/nonexistent/regia_detsim"))
        }

        fn has_xtask(&self, name: &str) -> bool {
            name == "player-sweep"
        }
    }

    const GOOD: &str = "\
# Matrix

| Device id | Device | Host | Stands for | Farm |
|---|---|---|---|---|
| `deck` | Steam Deck | deck | Deck tier | yes |
| `m1` | Apple M1 | none | macOS floor | no device |

| Metric id | Metric | Unit |
|---|---|---|
| `frame` | Frame time | ms |
| `ai` | AI tick | ms |

| Row | Device | Metric | Scene / tier | Bar | Source | Command | Baseline | Status |
|---|---|---|---|---|---|---|---|---|
| `deck.frame.sweep` | `deck` | `frame` | sweep, deck | <= 25 ms | spec 27 § 2.5 | `cargo xtask player-sweep` | 20.1 ms | recorded |
| `deck.ai` | `deck` | `ai` | 900 units | <= 8.3 ms | ADR-8561 | gap G-01 | - | tool gap G-01 |
| `m1.frame` | `m1` | `frame` | High | = desktop ref | 06 § 3 | buy an M1 | - | not measured: no device |
| `m1.ai` | `m1` | `ai` | 900 units | <= 8.3 ms | ADR-8561 | buy an M1 | - | no device |

| Gap | What is missing | Rows | Proposed tool |
|---|---|---|---|
| G-01 | a Deck AI run | `deck.ai` | a dist step |

## Project question

Which devices?

Default: the hardware we have.
";

    fn codes(text: &str) -> Vec<&'static str> {
        check_text(text, None).findings.iter().map(|f| f.code).collect()
    }

    #[test]
    fn a_complete_matrix_has_no_findings() {
        let r = check_text(GOOD, None);
        assert_eq!(r.findings, Vec::new());
        assert_eq!(r.matrix.devices.len(), 2);
        assert_eq!(r.matrix.rows.len(), 4);
        assert_eq!(r.matrix.rows[1].status, Some(Status::ToolGap("G-01".to_string())));
    }

    #[test]
    fn a_missing_cell_is_named() {
        let text = GOOD.replace(
            "| `m1.ai` | `m1` | `ai` | 900 units | <= 8.3 ms | ADR-8561 | buy an M1 | - | no device |\n",
            "",
        );
        assert_eq!(codes(&text), vec!["cell_missing"]);
    }

    #[test]
    fn not_measured_on_a_farm_device_is_refused() {
        let text = GOOD.replace("| 20.1 ms | recorded |", "| - | not measured: no device |");
        assert_eq!(codes(&text), vec!["farm_device_no_device"]);
        let text = GOOD.replace("| 20.1 ms | recorded |", "| - | not measured |");
        assert_eq!(codes(&text), vec!["status_unknown"]);
    }

    #[test]
    fn a_device_the_farm_lacks_cannot_be_measured() {
        let text = GOOD.replace("| buy an M1 | - | no device |", "| buy an M1 | 3 ms | baseline |");
        assert_eq!(codes(&text), vec!["no_device_measured"]);
    }

    #[test]
    fn a_recorded_row_needs_its_number() {
        let text = GOOD.replace("| 20.1 ms | recorded |", "| - | recorded |");
        assert_eq!(codes(&text), vec!["baseline_missing"]);
    }

    #[test]
    fn an_unknown_gap_and_an_empty_bar_are_named() {
        let text = GOOD.replace("| tool gap G-01 |", "| tool gap G-09 |");
        assert_eq!(codes(&text), vec!["gap_unknown"]);
        let text = GOOD.replace("| <= 25 ms |", "|  |");
        assert_eq!(codes(&text), vec!["row_empty_field"]);
    }

    #[test]
    fn the_owner_question_needs_a_default() {
        let text = GOOD.replace("Default: the hardware we have.", "");
        assert_eq!(codes(&text), vec!["owner_default_missing"]);
        let text = GOOD.replace("## Project question", "## Other");
        assert_eq!(codes(&text), vec!["owner_question_missing"]);
    }

    #[test]
    fn row_ids_follow_device_and_metric() {
        let text = GOOD.replace("| `deck.ai` |", "| `deck.frame.x` |");
        assert_eq!(codes(&text), vec!["row_id_mismatch"]);
        let text = GOOD.replace("| `deck.ai` |", "| `deck.frame.sweep` |");
        assert!(codes(&text).contains(&"row_duplicate_id"));
    }

    #[test]
    fn commands_are_resolved_against_the_tree() {
        let tree = FakeTree;
        let check = |cmd: &str| -> Vec<&'static str> {
            let text = GOOD.replace("`cargo xtask player-sweep`", cmd);
            check_text(&text, Some(&tree))
                .findings
                .iter()
                .map(|f| f.code)
                .collect()
        };
        assert_eq!(
            check("`cargo xtask player-sweep --profile deck`"),
            Vec::<&str>::new()
        );
        assert_eq!(
            check("`cargo xtask no-such-thing`"),
            vec!["command_unknown_xtask"]
        );
        assert_eq!(
            check("`cargo run --release -p regia_nope --example x`"),
            vec!["command_unknown_package"]
        );
        // The fake package directory has no examples, so the example is unknown.
        assert_eq!(
            check("`VK_ICD_FILENAMES=x cargo run --release -p regia_detsim --example scale_soak -- --ai`"),
            vec!["command_unknown_target"]
        );
        // Flags after `--` belong to the binary and are not read as cargo flags.
        assert_eq!(
            check("`cargo run -p regia_detsim -- --test whatever`"),
            Vec::<&str>::new()
        );
    }

    #[test]
    fn a_pipe_inside_a_command_is_not_a_column() {
        let text = GOOD.replace(
            "`cargo xtask player-sweep`",
            "`cargo xtask player-sweep | tee log`",
        );
        assert_eq!(codes(&text), Vec::<&str>::new());
    }

    #[test]
    fn kebab_names_map_to_variants() {
        assert_eq!(camel("player-sweep"), "PlayerSweep");
        assert_eq!(camel("soak"), "Soak");
    }
}
