// SPDX-License-Identifier: MPL-2.0
//! The Tests panel's view model: dotted test paths, grouping into a tree, the text filter and status
//! toggles, tri-state group checks, presets, and the CSV / TSV of what is shown.
//!
//! A test's path is `<source>.<level>.<name>`; placed tests have the source `placed` and the level's
//! file stem as their level. The view (filter, toggles, grouping, collapsed groups) never changes
//! the selection: "select visible" is the one action that turns the view into a selection.
//!
//! Filter text is a list of whitespace-separated terms, matched case-insensitively. A plain term
//! must occur in the test's path; `tag:name` needs that tag; a leading `-` turns either kind into an
//! exclusion. Every inclusion must hold and no exclusion may.
//!
//! All of this is view state: none of it goes on the undo stack.

use std::collections::{BTreeMap, BTreeSet};

use regia_framework::functional::{TestRecord, TestReport, Verdict};

use crate::tests_panel::TestRow;

/// The source part of a placed test's path.
pub const PLACED_SOURCE: &str = "placed";

// The preset, status, grouping and run-setting types live with the file format they are saved in
// (`config/test_presets.ron`, `regia_framework::functional::presets`), which `regia test --preset`
// reads too.
pub use regia_framework::functional::presets::{
    BUILTIN_PRESETS, GroupBy, MAX_REPEAT, RowStatus, RunSettings, StatusToggles, TestPreset,
};

#[derive(Clone, Debug, PartialEq, Eq)]
enum Term {
    Text(String),
    Tag(String),
}

/// A parsed filter text.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TextFilter {
    include: Vec<Term>,
    exclude: Vec<Term>,
}

impl TextFilter {
    /// Parses filter text (see the module docs). A lone `-` or an empty `tag:` is ignored.
    #[must_use]
    pub fn parse(text: &str) -> Self {
        let mut out = Self::default();
        for word in text.split_whitespace() {
            let (negate, word) = match word.strip_prefix('-') {
                Some(rest) => (true, rest),
                None => (false, word),
            };
            let lower = word.to_lowercase();
            let term = match lower.strip_prefix("tag:") {
                Some("") => continue,
                Some(tag) => Term::Tag(tag.to_owned()),
                None if lower.is_empty() => continue,
                None => Term::Text(lower),
            };
            if negate {
                out.exclude.push(term);
            } else {
                out.include.push(term);
            }
        }
        out
    }

    /// Whether the filter has no terms.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.include.is_empty() && self.exclude.is_empty()
    }

    /// Whether a row passes the filter.
    #[must_use]
    pub fn matches(&self, row: &ViewRow) -> bool {
        let hit = |term: &Term| match term {
            Term::Text(text) => row.path_lower.contains(text.as_str()),
            Term::Tag(tag) => row.tags_lower.iter().any(|t| t == tag),
        };
        self.include.iter().all(hit) && !self.exclude.iter().any(hit)
    }
}

/// One test as the view shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViewRow {
    /// The test's index in [`crate::tests_panel::TestsPanel::rows`].
    pub index: usize,
    /// The test's name.
    pub name: String,
    /// `<source>.<level>.<name>`.
    pub path: String,
    /// The level part of the path.
    pub level: String,
    /// Tags as written.
    pub tags: Vec<String>,
    /// The last result.
    pub status: RowStatus,
    /// Warnings of the last result: the report's notes.
    pub warnings: usize,
    /// Errors of the last result: failed or aborted passes and steps, or one for a failed test
    /// with neither.
    pub errors: usize,
    /// Wall time of the last result.
    pub duration_ms: Option<u64>,
    /// The last result's message.
    pub message: String,
    path_lower: String,
    tags_lower: Vec<String>,
}

/// The level part of a path: the level file's stem, or `unsaved` with no level file.
#[must_use]
pub fn level_segment(level: &str) -> String {
    std::path::Path::new(level)
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("unsaved")
        .to_owned()
}

/// The view rows of `rows`, with the results of `report`.
#[must_use]
pub fn view_rows(rows: &[TestRow], report: Option<&TestReport>, level: &str) -> Vec<ViewRow> {
    let level = level_segment(level);
    let records: BTreeMap<&str, &TestRecord> = report
        .map(|r| r.tests.iter().map(|t| (t.name.as_str(), t)).collect())
        .unwrap_or_default();
    rows.iter()
        .enumerate()
        .map(|(index, row)| {
            let record = records.get(row.name.as_str()).copied();
            let status = RowStatus::of(row.enabled, record);
            let errors = record.map_or(0, |r| {
                let failed = |v: Verdict| matches!(v, Verdict::Failed | Verdict::Aborted);
                let n = r.passes.iter().filter(|p| failed(p.verdict)).count()
                    + r.steps.iter().filter(|s| failed(s.verdict)).count();
                if n == 0 && matches!(status, RowStatus::Failed | RowStatus::Errored) {
                    1
                } else {
                    n
                }
            });
            let path = format!("{PLACED_SOURCE}.{level}.{}", row.name);
            ViewRow {
                index,
                name: row.name.clone(),
                path_lower: path.to_lowercase(),
                path,
                level: level.clone(),
                tags_lower: row.tags.iter().map(|t| t.to_lowercase()).collect(),
                tags: row.tags.clone(),
                status,
                warnings: record.map_or(0, |r| r.notes.len()),
                errors,
                duration_ms: record.and_then(|r| r.wall_ms),
                message: record.map_or_else(String::new, |r| r.message.clone()),
            }
        })
        .collect()
}

/// The indices (into `view`) of the rows the filter and toggles show, in order.
#[must_use]
pub fn visible(view: &[ViewRow], filter: &TextFilter, toggles: &StatusToggles) -> Vec<usize> {
    let _span = tracing::debug_span!(target: "regia_editor", "tests_view_filter").entered();
    view.iter()
        .enumerate()
        .filter(|(_, row)| {
            toggles.shows(row.status) && (!toggles.has_warnings || row.warnings > 0) && filter.matches(row)
        })
        .map(|(i, _)| i)
        .collect()
}

/// A group's check state from its members.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TriState {
    /// No member is selected.
    None,
    /// Some members are selected.
    Some,
    /// Every member is selected.
    All,
}

impl TriState {
    /// The agent's name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Some => "some",
            Self::All => "all",
        }
    }
}

/// The check state of `members` (indices into `view`) given the selected names.
#[must_use]
pub fn check_state(members: &[usize], view: &[ViewRow], chosen: &BTreeSet<String>) -> TriState {
    let picked = members
        .iter()
        .filter(|&&i| view.get(i).is_some_and(|r| chosen.contains(&r.name)))
        .count();
    if picked == 0 {
        TriState::None
    } else if picked == members.len() {
        TriState::All
    } else {
        TriState::Some
    }
}

/// One line of the tree: a group header or a test.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeLine {
    /// Indent level.
    pub depth: usize,
    /// What the line says: the segment, tag, level or result of a group; the test name of a test.
    pub label: String,
    /// A key unique in the tree (collapse state is kept by it).
    pub key: String,
    /// The visible tests under the line (indices into the view rows); one for a test line.
    pub members: Vec<usize>,
    /// The test of a test line.
    pub test: Option<usize>,
}

#[derive(Default)]
struct Node {
    children: BTreeMap<String, Node>,
    tests: Vec<usize>,
}

impl Node {
    fn members(&self, out: &mut Vec<usize>) {
        out.extend(&self.tests);
        for child in self.children.values() {
            child.members(out);
        }
    }

    fn emit(
        &self,
        depth: usize,
        prefix: &str,
        view: &[ViewRow],
        collapsed: &BTreeSet<String>,
        out: &mut Vec<TreeLine>,
    ) {
        for (label, child) in &self.children {
            let key = format!("{prefix}{label}/");
            let mut members = Vec::new();
            child.members(&mut members);
            out.push(TreeLine {
                depth,
                label: label.clone(),
                key: key.clone(),
                members,
                test: None,
            });
            if !collapsed.contains(&key) {
                child.emit(depth + 1, &key, view, collapsed, out);
            }
        }
        for &test in &self.tests {
            if let Some(row) = view.get(test) {
                out.push(TreeLine {
                    depth,
                    label: row.name.clone(),
                    key: format!("{prefix}#{}", row.name),
                    members: vec![test],
                    test: Some(test),
                });
            }
        }
    }
}

/// The tree of the visible rows grouped by `by`, flattened into lines, skipping the children of
/// collapsed groups. Groups come in name order; tests inside a group keep the order of `shown`.
#[must_use]
pub fn tree_lines(
    view: &[ViewRow],
    shown: &[usize],
    by: GroupBy,
    collapsed: &BTreeSet<String>,
) -> Vec<TreeLine> {
    let _span = tracing::debug_span!(target: "regia_editor", "tests_view_tree").entered();
    let mut root = Node::default();
    for &i in shown {
        let Some(row) = view.get(i) else { continue };
        let groups: Vec<Vec<String>> = match by {
            GroupBy::Path => {
                let mut segments: Vec<String> = row.path.split('.').map(str::to_owned).collect();
                segments.pop();
                vec![segments]
            }
            GroupBy::Tag if row.tags.is_empty() => vec![vec!["untagged".to_owned()]],
            GroupBy::Tag => {
                let unique: BTreeSet<&String> = row.tags.iter().collect();
                unique.into_iter().map(|t| vec![t.clone()]).collect()
            }
            GroupBy::Level => vec![vec![row.level.clone()]],
            GroupBy::Result => vec![vec![row.status.name().to_owned()]],
        };
        for group in groups {
            let mut node = &mut root;
            for segment in group {
                node = node.children.entry(segment).or_default();
            }
            node.tests.push(i);
        }
    }
    let mut out = Vec::new();
    root.emit(0, "", view, collapsed, &mut out);
    out
}

/// A built-in preset resolved against the current tests: All selects every test, Failed last run
/// selects the failed and errored tests of the last report, Smoke filters on and selects the
/// `smoke` tag.
#[must_use]
pub fn builtin_preset(name: &str, view: &[ViewRow]) -> Option<TestPreset> {
    let base = TestPreset::named(name);
    let names = |keep: &dyn Fn(&ViewRow) -> bool| -> Vec<String> {
        view.iter().filter(|r| keep(r)).map(|r| r.name.clone()).collect()
    };
    match name {
        "All" => Some(TestPreset {
            selection: names(&|r| r.status != RowStatus::Skipped),
            ..base
        }),
        "Failed last run" => Some(TestPreset {
            selection: names(&|r| matches!(r.status, RowStatus::Failed | RowStatus::Errored)),
            ..base
        }),
        "Smoke" => Some(TestPreset {
            selection: names(&|r| r.tags_lower.iter().any(|t| t == "smoke")),
            filter: "tag:smoke".to_owned(),
            ..base
        }),
        _ => None,
    }
}

/// The CSV columns.
pub const CSV_HEADERS: [&str; 6] = ["path", "verdict", "duration_ms", "warnings", "errors", "message"];

fn row_fields(row: &ViewRow) -> [String; 6] {
    [
        row.path.clone(),
        row.status.name().to_owned(),
        row.duration_ms.map_or_else(String::new, |ms| ms.to_string()),
        row.warnings.to_string(),
        row.errors.to_string(),
        row.message.clone(),
    ]
}

/// The CSV of exactly the rows `shown` lists, through the shared CSV writer.
///
/// # Errors
///
/// The writer failed.
pub fn csv(view: &[ViewRow], shown: &[usize]) -> Result<String, String> {
    regia::telemetry::csv_table::records_to_csv(
        &CSV_HEADERS,
        shown.iter().filter_map(|&i| view.get(i)).map(row_fields),
    )
    .map_err(|e| e.to_string())
}

/// Tab-separated rows (header first) of the selected rows among `shown`, for the clipboard. Tabs
/// and line breaks inside a field become spaces.
#[must_use]
pub fn tsv(view: &[ViewRow], shown: &[usize], chosen: &BTreeSet<String>) -> String {
    let clean = |s: &str| s.replace(['\t', '\n', '\r'], " ");
    let mut out = CSV_HEADERS.join("\t");
    for row in shown
        .iter()
        .filter_map(|&i| view.get(i))
        .filter(|r| chosen.contains(&r.name))
    {
        out.push('\n');
        let fields: Vec<String> = row_fields(row).iter().map(|f| clean(f)).collect();
        out.push_str(&fields.join("\t"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_ecs::prelude::Entity;

    fn row(name: &str, tags: &[&str], enabled: bool) -> TestRow {
        TestRow {
            name: name.to_owned(),
            tags: tags.iter().map(|t| (*t).to_owned()).collect(),
            owner: String::new(),
            description: String::new(),
            enabled,
            entity: Entity::PLACEHOLDER,
        }
    }

    fn record(name: &str, verdict: Verdict, notes: usize) -> TestRecord {
        TestRecord {
            name: name.to_owned(),
            level: String::new(),
            tags: Vec::new(),
            verdict,
            message: format!("{name} said\tso"),
            skipped: false,
            passes: Vec::new(),
            steps: Vec::new(),
            frames: 1,
            blessed: false,
            notes: (0..notes).map(|n| format!("note {n}")).collect(),
            wall_ms: Some(12),
        }
    }

    fn fixture() -> Vec<ViewRow> {
        let rows = vec![
            row("door.opens", &["smoke", "doors"], true),
            row("door.locks", &["doors"], true),
            row("ai.patrol", &["AI"], true),
            row("ai.flee", &[], true),
            row("old.thing", &["smoke"], false),
        ];
        let mut report = TestReport::new("", 0);
        report.tests = vec![
            record("door.opens", Verdict::Passed, 1),
            record("door.locks", Verdict::Failed, 0),
            record("ai.patrol", Verdict::Aborted, 0),
        ];
        view_rows(&rows, Some(&report), "levels/castle.level.ron")
    }

    fn names(view: &[ViewRow], shown: &[usize]) -> Vec<String> {
        shown.iter().map(|&i| view[i].name.clone()).collect()
    }

    #[test]
    fn prf_16_paths_statuses_and_counts() {
        let view = fixture();
        assert_eq!(view[0].path, "placed.castle.level.door.opens");
        let statuses: Vec<RowStatus> = view.iter().map(|r| r.status).collect();
        assert_eq!(
            statuses,
            [
                RowStatus::Passed,
                RowStatus::Failed,
                RowStatus::Errored,
                RowStatus::NotRun,
                RowStatus::Skipped
            ]
        );
        assert_eq!((view[0].warnings, view[1].errors), (1, 1));
    }

    #[test]
    fn prf_16_filter_terms_tags_and_exclusions() {
        let view = fixture();
        let all = StatusToggles::default();
        let shown = |text: &str| names(&view, &visible(&view, &TextFilter::parse(text), &all));
        assert_eq!(shown("DOOR"), ["door.opens", "door.locks"]);
        assert_eq!(shown("tag:smoke"), ["door.opens", "old.thing"]);
        assert_eq!(shown("tag:ai"), ["ai.patrol"], "tags match case-insensitively");
        assert_eq!(shown("door -tag:smoke"), ["door.locks"]);
        assert_eq!(shown("-door -old"), ["ai.patrol", "ai.flee"]);
        assert_eq!(
            shown("- tag:"),
            names(&view, &[0, 1, 2, 3, 4]),
            "empty terms are ignored"
        );
        let failing = StatusToggles {
            passed: false,
            skipped: false,
            not_run: false,
            ..StatusToggles::default()
        };
        assert_eq!(
            names(&view, &visible(&view, &TextFilter::default(), &failing)),
            ["door.locks", "ai.patrol"]
        );
        let warned = StatusToggles {
            has_warnings: true,
            ..StatusToggles::default()
        };
        assert_eq!(
            names(&view, &visible(&view, &TextFilter::default(), &warned)),
            ["door.opens"]
        );
    }

    #[test]
    fn prf_16_tree_groups_by_path_tag_level_and_result_with_tri_state() {
        let view = fixture();
        let shown: Vec<usize> = (0..view.len()).collect();
        let none = BTreeSet::new();
        let by_path = tree_lines(&view, &shown, GroupBy::Path, &none);
        let labels: Vec<(usize, &str)> = by_path.iter().map(|l| (l.depth, l.label.as_str())).collect();
        assert_eq!(
            labels,
            [
                (0, "placed"),
                (1, "castle"),
                (2, "level"),
                (3, "ai"),
                (4, "ai.patrol"),
                (4, "ai.flee"),
                (3, "door"),
                (4, "door.opens"),
                (4, "door.locks"),
                (3, "old"),
                (4, "old.thing"),
            ]
        );
        // Collapsing a group hides its lines but keeps its members.
        let collapsed: BTreeSet<String> = [by_path[6].key.clone()].into();
        let folded = tree_lines(&view, &shown, GroupBy::Path, &collapsed);
        assert_eq!(folded.len(), by_path.len() - 2);
        assert_eq!(folded[6].members.len(), 2);
        // A test with two tags is under both.
        let by_tag = tree_lines(&view, &shown, GroupBy::Tag, &none);
        let groups: Vec<(&str, usize)> = by_tag
            .iter()
            .filter(|l| l.test.is_none())
            .map(|l| (l.label.as_str(), l.members.len()))
            .collect();
        assert_eq!(groups, [("AI", 1), ("doors", 2), ("smoke", 2), ("untagged", 1)]);
        let by_result = tree_lines(&view, &shown, GroupBy::Result, &none);
        assert!(by_result.iter().any(|l| l.label == "not_run" && l.members == [3]));
        assert_eq!(
            tree_lines(&view, &shown, GroupBy::Level, &none)[0].label,
            "castle.level"
        );
        // Tri-state over the doors group.
        let doors = &by_tag[2].members;
        let mut chosen = BTreeSet::new();
        assert_eq!(check_state(doors, &view, &chosen), TriState::None);
        chosen.insert("door.opens".to_owned());
        assert_eq!(check_state(doors, &view, &chosen), TriState::Some);
        chosen.insert("door.locks".to_owned());
        assert_eq!(check_state(doors, &view, &chosen), TriState::All);
    }

    #[test]
    fn prf_16_csv_holds_exactly_the_visible_rows_and_tsv_the_selected() {
        let view = fixture();
        let shown = visible(&view, &TextFilter::parse("door"), &StatusToggles::default());
        let text = csv(&view, &shown).expect("csv");
        let (headers, rows) = regia::telemetry::csv_table::parse_csv_table(&text).expect("parses");
        assert_eq!(headers, CSV_HEADERS);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0][0], "placed.castle.level.door.opens");
        assert_eq!(rows[1][1], "failed");
        assert_eq!(rows[0][2], "12");
        let chosen: BTreeSet<String> = ["door.locks".to_owned(), "ai.flee".to_owned()].into();
        let tsv = tsv(&view, &shown, &chosen);
        let lines: Vec<&str> = tsv.lines().collect();
        assert_eq!(lines.len(), 2, "header and the one selected visible row");
        assert!(lines[1].ends_with("door.locks said so"), "{tsv}");
    }

    #[test]
    fn prf_16_builtin_presets_resolve_against_the_last_run() {
        let view = fixture();
        let failed = builtin_preset("Failed last run", &view).expect("builtin");
        assert_eq!(failed.selection, ["door.locks", "ai.patrol"]);
        let smoke = builtin_preset("Smoke", &view).expect("builtin");
        assert_eq!(smoke.filter, "tag:smoke");
        assert_eq!(smoke.selection, ["door.opens", "old.thing"]);
        assert_eq!(builtin_preset("All", &view).expect("builtin").selection.len(), 4);
        assert!(builtin_preset("Nightly", &view).is_none());
        assert_eq!(smoke.name, "Smoke", "a resolved built-in carries its name");
    }

    /// Filtering 5,000 tests: the time is recorded for the report, never asserted.
    #[test]
    fn prf_16_five_thousand_tests_filter_measurement() {
        let rows: Vec<TestRow> = (0..5000)
            .map(|i| {
                row(
                    &format!("suite{}.case{i}", i % 50),
                    if i % 7 == 0 { &["smoke"] } else { &["slow"] },
                    true,
                )
            })
            .collect();
        let view = view_rows(&rows, None, "levels/big.level.ron");
        let filter = TextFilter::parse("suite1 -tag:slow");
        let started = std::time::Instant::now();
        let shown = visible(&view, &filter, &StatusToggles::default());
        let lines = tree_lines(&view, &shown, GroupBy::Path, &BTreeSet::new());
        let elapsed = started.elapsed();
        assert!(!shown.is_empty() && !lines.is_empty());
        eprintln!(
            "prf_16 filter+tree of 5000 tests: {} visible, {} lines, {:?}",
            shown.len(),
            lines.len(),
            elapsed
        );
    }
}
