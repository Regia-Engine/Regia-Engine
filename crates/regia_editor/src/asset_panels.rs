// SPDX-License-Identifier: MPL-2.0
//! The asset audit panels (`docs/specs/32-asset-validation-and-audit.md` § 8): Problems, Reference
//! graph and Size map, over the validators and queries of `regia_asset_pipeline`.
//!
//! [`AssetPanels`] is the one model the egui panels and the agent methods
//! (`crate::asset_panels_agent`, `book/agents/asset-validators.md`) share, so a human and an agent
//! see the same run. The panels never change content: they read an asset set and report what the
//! user picks through [`AssetPanels::take_selected`], which the shell turns into a Content
//! Browser selection.

use regia_asset_pipeline::asset_audit::{
    AuditError, AuditIndex, AuditIndexCache, Column, Combine, GraphQuery, GraphResult, GroupBy, Side,
    SizeMap, SizeMapQuery,
};
use regia_asset_pipeline::asset_graph::{AssetKind, AssetSet};
use regia_asset_pipeline::validation_rules::ValidationFile;
use regia_asset_pipeline::validators::{
    RunSettings, Scope, Severity, Trigger, ValidationReport, ValidatorRegistry,
};
use regia_ecs::prelude::*;

use crate::content_collections::{CollectionError, CollectionScope, ContentLibrary, member_key};
use crate::treemap::{Cell, squarify};

/// The severities in the order rows sort by, worst first.
pub const SEVERITIES: [Severity; 3] = [Severity::Error, Severity::Warning, Severity::Info];

/// The lowercase name of a severity (the panel's label and the agent's spelling).
#[must_use]
pub fn severity_name(severity: Severity) -> &'static str {
    match severity {
        Severity::Error => "error",
        Severity::Warning => "warning",
        Severity::Info => "info",
    }
}

/// A severity's label in the editor's language (the filter checkboxes).
fn severity_label(severity: Severity) -> String {
    match severity {
        Severity::Error => tr!("ed-asset-panels-severity-error", "error"),
        Severity::Warning => tr!("ed-asset-panels-severity-warning", "warning"),
        Severity::Info => tr!("ed-asset-panels-severity-info", "info"),
    }
}

fn severity_rank(severity: Severity) -> usize {
    SEVERITIES
        .iter()
        .position(|s| *s == severity)
        .unwrap_or(SEVERITIES.len())
}

/// Where the asset set of a panel came from, for the `editor.asset_panels_state` answer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PanelSource {
    /// Nothing ran yet.
    #[default]
    None,
    /// The set came in an agent request.
    Request,
    /// The editor's loaded asset registry.
    Registry,
}

impl PanelSource {
    /// The agent's spelling.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Request => "set",
            Self::Registry => "registry",
        }
    }
}

/// One finding of the Problems panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProblemRow {
    /// How serious.
    pub severity: Severity,
    /// The stable finding code.
    pub code: String,
    /// The validator that reported it.
    pub validator: String,
    /// The asset.
    pub asset: String,
    /// The text.
    pub text: String,
    /// What to do about it.
    pub hint: Option<String>,
}

/// The Problems panel: the last run's findings, sorted, and the filters over them.
///
/// The list can be grouped by source (the validator or system that reported a row) under
/// collapsible headers, worst group first, and identical consecutive rows show once with a count
/// (ADR-7789).
#[derive(Debug, Clone, PartialEq)]
pub struct ProblemsState {
    /// The last report.
    pub report: Option<ValidationReport>,
    /// Every finding: worst first, then asset, validator and the validator's own order.
    pub rows: Vec<ProblemRow>,
    /// Severities hidden by the filter.
    pub hidden_severities: Vec<Severity>,
    /// Show one validator only.
    pub validator: Option<String>,
    /// The scope of the last run, which *Re-run* repeats.
    pub last_scope: Option<Scope>,
    /// List the rows under one collapsible header per source (validator or system).
    pub grouped: bool,
    /// Show identical consecutive rows once, with a count.
    pub collapse_duplicates: bool,
    /// Sources whose group is collapsed.
    pub closed_groups: std::collections::BTreeSet<String>,
    /// The row last clicked (an index into [`Self::rows`]): *Copy selected* copies it.
    pub selected_row: Option<usize>,
    /// The egui frame whose control changes were applied ([`Self::apply_toggles`]).
    pub toggled_frame: Option<u64>,
}

/// One change a Problems panel control asks for. The panel applies them once per egui frame: a
/// second UI pass of the frame sees the same click and would flip the setting back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProblemToggle {
    /// Show (`true`) or hide a severity.
    Severity(Severity, bool),
    /// Group by source on or off.
    Grouped(bool),
    /// Collapse duplicates on or off.
    CollapseDuplicates(bool),
    /// Open or collapse the group of this source.
    Group(String),
}

impl Default for ProblemsState {
    fn default() -> Self {
        Self {
            report: None,
            rows: Vec::new(),
            hidden_severities: Vec::new(),
            validator: None,
            last_scope: None,
            grouped: false,
            collapse_duplicates: true,
            closed_groups: std::collections::BTreeSet::new(),
            selected_row: None,
            toggled_frame: None,
        }
    }
}

impl ProblemsState {
    /// Applies the control changes of egui frame `frame`, once: a second call for the same frame
    /// (egui's second UI pass) changes nothing. Returns whether it applied any.
    pub fn apply_toggles(&mut self, toggles: Vec<ProblemToggle>, frame: u64) -> bool {
        if toggles.is_empty() || self.toggled_frame == Some(frame) {
            return false;
        }
        self.toggled_frame = Some(frame);
        for toggle in toggles {
            match toggle {
                ProblemToggle::Severity(severity, show) => self.show_severity(severity, show),
                ProblemToggle::Grouped(on) => self.grouped = on,
                ProblemToggle::CollapseDuplicates(on) => self.collapse_duplicates = on,
                ProblemToggle::Group(source) => self.toggle_group(&source),
            }
        }
        true
    }
}

/// A run of identical consecutive findings: the first row, its index in [`ProblemsState::rows`]
/// and how many rows it stands for.
pub type ProblemRun<'a> = (&'a ProblemRow, usize, usize);

/// One line of the Problems list as drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProblemItem<'a> {
    /// A source's header (grouped view).
    Header {
        /// The validator or system.
        source: &'a str,
        /// Its rows after the filters (a collapsed run counts once).
        rows: usize,
        /// Its worst severity.
        worst: Severity,
        /// Whether its rows are listed.
        open: bool,
    },
    /// A finding: the row, its index in [`ProblemsState::rows`] and how many identical consecutive
    /// rows it stands for.
    Row(&'a ProblemRow, usize, usize),
}

impl ProblemsState {
    /// Takes in a report: the findings of every row, sorted (asset, validator and finding order
    /// come sorted from the runner, so a stable sort by severity keeps them).
    pub fn set_report(&mut self, report: ValidationReport) {
        let mut rows: Vec<ProblemRow> = report
            .results
            .iter()
            .flat_map(|row| {
                row.findings.iter().map(|finding| ProblemRow {
                    severity: finding.severity,
                    code: finding.code.clone(),
                    validator: row.validator.clone(),
                    asset: row.asset.clone(),
                    text: finding.text.clone(),
                    hint: finding.hint.clone(),
                })
            })
            .collect();
        rows.sort_by_key(|row| severity_rank(row.severity));
        self.rows = rows;
        self.selected_row = None;
        self.report = Some(report);
    }

    /// The rows the filters let through.
    #[must_use]
    pub fn visible(&self) -> Vec<&ProblemRow> {
        self.rows
            .iter()
            .filter(|row| !self.hidden_severities.contains(&row.severity))
            .filter(|row| self.validator.as_ref().is_none_or(|v| *v == row.validator))
            .collect()
    }

    /// The rows the filters let through with their indices in [`Self::rows`], identical
    /// consecutive rows folded into the first with a count when [`Self::collapse_duplicates`] is on.
    #[must_use]
    pub fn visible_runs(&self) -> Vec<ProblemRun<'_>> {
        let mut runs: Vec<ProblemRun<'_>> = Vec::new();
        for (index, row) in self.rows.iter().enumerate() {
            if self.hidden_severities.contains(&row.severity)
                || self.validator.as_ref().is_some_and(|v| *v != row.validator)
            {
                continue;
            }
            match runs.last_mut() {
                Some((last, _, count)) if self.collapse_duplicates && *last == row => *count += 1,
                _ => runs.push((row, index, 1)),
            }
        }
        runs
    }

    /// The list as drawn: [`Self::visible_runs`], or grouped by source (worst severity first, then
    /// name) with a header per source and its rows when the group is open.
    #[must_use]
    pub fn items(&self) -> Vec<ProblemItem<'_>> {
        let runs = self.visible_runs();
        if !self.grouped {
            return runs
                .into_iter()
                .map(|(row, index, count)| ProblemItem::Row(row, index, count))
                .collect();
        }
        let mut groups: std::collections::BTreeMap<&str, Vec<ProblemRun<'_>>> =
            std::collections::BTreeMap::new();
        for run in runs {
            groups.entry(run.0.validator.as_str()).or_default().push(run);
        }
        let mut order: Vec<(&str, Vec<ProblemRun<'_>>)> = groups.into_iter().collect();
        let worst = |rows: &[ProblemRun<'_>]| {
            rows.iter()
                .map(|(row, _, _)| severity_rank(row.severity))
                .min()
                .unwrap_or(SEVERITIES.len())
        };
        order.sort_by_key(|(name, rows)| (worst(rows), *name));
        let mut items = Vec::new();
        for (source, rows) in order {
            let open = !self.closed_groups.contains(source);
            items.push(ProblemItem::Header {
                source,
                rows: rows.len(),
                worst: SEVERITIES.get(worst(&rows)).copied().unwrap_or(Severity::Info),
                open,
            });
            if open {
                items.extend(
                    rows.into_iter()
                        .map(|(row, index, count)| ProblemItem::Row(row, index, count)),
                );
            }
        }
        items
    }

    /// Opens or collapses the group of `source`.
    pub fn toggle_group(&mut self, source: &str) {
        if !self.closed_groups.remove(source) {
            self.closed_groups.insert(source.to_owned());
        }
    }

    /// What *Copy all* copies: the drawn list, one line each (a header as `[source] (N)`, a
    /// collapsed run with ` (×N)`).
    #[must_use]
    pub fn copy_all_text(&self) -> String {
        let lines: Vec<String> = self
            .items()
            .into_iter()
            .map(|item| match item {
                ProblemItem::Header { source, rows, .. } => format!("[{source}] ({rows})"),
                ProblemItem::Row(row, _, count) => {
                    let mut line = problem_line(row);
                    if count > 1 {
                        line.push_str(&format!(" (×{count})"));
                    }
                    line
                }
            })
            .collect();
        lines.join("\n")
    }

    /// What *Copy selected* copies: the last clicked row, with its hint.
    #[must_use]
    pub fn selected_text(&self) -> Option<String> {
        let row = self.rows.get(self.selected_row?)?;
        let mut text = problem_line(row);
        if let Some(hint) = &row.hint {
            text.push_str(&format!("\n  hint: {hint}"));
        }
        Some(text)
    }

    /// The validators with a finding, sorted (the filter's choices).
    #[must_use]
    pub fn validators(&self) -> Vec<String> {
        let mut names: Vec<String> = self.rows.iter().map(|row| row.validator.clone()).collect();
        names.sort();
        names.dedup();
        names
    }

    /// Shows or hides a severity.
    pub fn show_severity(&mut self, severity: Severity, show: bool) {
        self.hidden_severities.retain(|s| *s != severity);
        if !show {
            self.hidden_severities.push(severity);
        }
    }
}

/// The Reference graph panel: the current query, its answer and the history of queries.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReferenceGraphState {
    /// The query on screen.
    pub query: GraphQuery,
    /// Its answer.
    pub result: Option<GraphResult>,
    /// Every query shown, oldest first.
    history: Vec<GraphQuery>,
    /// Where [`Self::query`] is in `history`.
    cursor: usize,
    /// View setting: nodes the type, path and tag filters reject stay in the graph, drawn dimmed,
    /// instead of being left out.
    pub dim_filtered: bool,
    /// With [`Self::dim_filtered`], the shown nodes the filters reject (sorted).
    pub dimmed: Vec<String>,
    /// The nodes picked for "shared references", in pick order.
    pub picked: Vec<String>,
}

impl ReferenceGraphState {
    /// Runs `query` and, when it answers, records it after the current history position (a
    /// forward history is dropped, as a browser does). An error leaves the panel as it was.
    pub fn show(&mut self, set: &AssetSet, query: GraphQuery) -> Result<(), AuditError> {
        let (result, dimmed) = self.answer(set, &query)?;
        self.history.truncate((self.cursor + 1).min(self.history.len()));
        if self.history.last() != Some(&query) {
            self.history.push(query.clone());
        }
        self.cursor = self.history.len().saturating_sub(1);
        self.query = query;
        self.result = Some(result);
        self.dimmed = dimmed;
        Ok(())
    }

    /// Runs `query` against a pre-built revision [`AuditIndex`] and records it in history.
    pub fn show_indexed(&mut self, index: &AuditIndex, query: GraphQuery) -> Result<(), AuditError> {
        let (result, dimmed) = self.answer_indexed(index, &query)?;
        self.history.truncate((self.cursor + 1).min(self.history.len()));
        if self.history.last() != Some(&query) {
            self.history.push(query.clone());
        }
        self.cursor = self.history.len().saturating_sub(1);
        self.query = query;
        self.result = Some(result);
        self.dimmed = dimmed;
        Ok(())
    }

    /// `query`'s answer and its dimmed nodes using a pre-built revision [`AuditIndex`].
    fn answer_indexed(
        &self,
        index: &AuditIndex,
        query: &GraphQuery,
    ) -> Result<(GraphResult, Vec<String>), AuditError> {
        if !self.dim_filtered {
            return Ok((index.graph_query(query)?, Vec::new()));
        }
        let mut open = query.clone();
        open.kinds.clear();
        open.path_glob = None;
        open.tag_filters.clear();
        let result = index.graph_query(&open)?;
        let mut dimmed: Vec<String> = result
            .columns
            .iter()
            .flat_map(|column| column.nodes.iter())
            .filter(|path| !index.filter_accepts(query, path))
            .cloned()
            .collect();
        dimmed.sort();
        dimmed.dedup();
        Ok((result, dimmed))
    }

    /// `query`'s answer and its dimmed nodes. With [`Self::dim_filtered`] the graph is walked
    /// without the type, path and tag filters, and the nodes those filters reject are returned
    /// as dimmed.
    fn answer(&self, set: &AssetSet, query: &GraphQuery) -> Result<(GraphResult, Vec<String>), AuditError> {
        let index = AuditIndex::build(set, 0);
        self.answer_indexed(&index, query)
    }

    /// Turns dimming of filtered nodes on or off and re-answers the query on screen (a view
    /// setting: the history is unchanged). An error leaves the panel as it was.
    pub fn set_dim_filtered(&mut self, set: &AssetSet, on: bool) -> Result<(), AuditError> {
        let was = self.dim_filtered;
        self.dim_filtered = on;
        if self.result.is_none() {
            return Ok(());
        }
        let query = self.query.clone();
        match self.answer(set, &query) {
            Ok((result, dimmed)) => {
                self.result = Some(result);
                self.dimmed = dimmed;
                Ok(())
            }
            Err(err) => {
                self.dim_filtered = was;
                Err(err)
            }
        }
    }

    /// Whether `node` is drawn dimmed.
    #[must_use]
    pub fn is_dimmed(&self, node: &str) -> bool {
        self.dimmed.binary_search_by(|d| d.as_str().cmp(node)).is_ok()
    }

    /// Picks `node` for shared references, or unpicks it when it is picked.
    pub fn toggle_pick(&mut self, node: &str) {
        if let Some(at) = self.picked.iter().position(|p| p == node) {
            self.picked.remove(at);
        } else {
            self.picked.push(node.to_owned());
        }
    }

    /// Re-centers the graph on `assets` together, keeping only what every one of them refers to
    /// and is referred to by (the intersect combine). Clears the picks.
    pub fn shared(&mut self, set: &AssetSet, assets: &[String]) -> Result<(), AuditError> {
        let mut query = self.query.clone();
        query.roots = assets.to_vec();
        query.combine = Combine::Intersect;
        query.folder_expanded = false;
        query.pages.clear();
        self.show(set, query)?;
        self.picked.clear();
        Ok(())
    }

    /// The nodes shown on one side, nearest hop first, each once.
    #[must_use]
    pub fn side_nodes(&self, side: Side) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let Some(result) = &self.result else {
            return out;
        };
        let mut columns: Vec<&Column> = result.columns.iter().filter(|c| c.side == side).collect();
        columns.sort_by_key(|c| c.hop);
        for column in columns {
            for node in &column.nodes {
                if !out.contains(node) {
                    out.push(node.clone());
                }
            }
        }
        out
    }

    /// The shown lists as text, one path per line: one side's nodes alone, or (`None`) the roots
    /// and both sides, each list under a `# <list>` line.
    #[must_use]
    pub fn copy_text(&self, side: Option<Side>) -> String {
        let Some(result) = &self.result else {
            return String::new();
        };
        let mut out = String::new();
        let list = |out: &mut String, header: Option<&str>, nodes: &[String]| {
            if let Some(header) = header {
                out.push_str("# ");
                out.push_str(header);
                out.push('\n');
            }
            for node in nodes {
                out.push_str(node);
                out.push('\n');
            }
        };
        match side {
            Some(side) => list(&mut out, None, &self.side_nodes(side)),
            None => {
                list(&mut out, Some("roots"), &result.roots);
                for side in [Side::Referrers, Side::Dependencies] {
                    list(&mut out, Some(side.label()), &self.side_nodes(side));
                }
            }
        }
        out
    }

    /// Whether there is an earlier query.
    #[must_use]
    pub fn can_back(&self) -> bool {
        self.cursor > 0
    }

    /// Whether there is a later query.
    #[must_use]
    pub fn can_forward(&self) -> bool {
        self.cursor + 1 < self.history.len()
    }

    /// Goes one query back (`-1`) or forward (`1`). False when there is none.
    pub fn step(&mut self, set: &AssetSet, delta: isize) -> Result<bool, AuditError> {
        let Some(target) = self
            .cursor
            .checked_add_signed(delta)
            .filter(|t| *t < self.history.len())
        else {
            return Ok(false);
        };
        let query = self.history[target].clone();
        let (result, dimmed) = self.answer(set, &query)?;
        self.result = Some(result);
        self.dimmed = dimmed;
        self.query = query;
        self.cursor = target;
        Ok(true)
    }

    /// Re-centers the graph on `asset`.
    pub fn recenter(&mut self, set: &AssetSet, asset: &str) -> Result<(), AuditError> {
        let mut query = self.query.clone();
        query.roots = vec![asset.to_owned()];
        query.combine = Combine::Union;
        query.folder_expanded = false;
        query.pages.clear();
        self.show(set, query)
    }

    /// Shows the next chunk of a column (the "more" node); the last chunk wraps to the first.
    pub fn more(&mut self, set: &AssetSet, side: Side, hop: u32) -> Result<(), AuditError> {
        let Some(column) = self.column(side, hop) else {
            return Ok(());
        };
        let next = (column.page + 1) % column.pages.max(1);
        let mut query = self.query.clone();
        query.pages.retain(|(s, h, _)| !(*s == side && *h == hop));
        query.pages.push((side, hop, next));
        self.show(set, query)
    }

    /// Adds or removes a kind from the type filter.
    pub fn toggle_kind(&mut self, set: &AssetSet, kind: AssetKind) -> Result<(), AuditError> {
        let mut query = self.query.clone();
        if let Some(at) = query.kinds.iter().position(|k| *k == kind) {
            query.kinds.remove(at);
        } else {
            query.kinds.push(kind);
            query.kinds.sort();
        }
        query.pages.clear();
        self.show(set, query)
    }

    /// One column of the answer.
    #[must_use]
    pub fn column(&self, side: Side, hop: u32) -> Option<&Column> {
        self.result
            .as_ref()?
            .columns
            .iter()
            .find(|column| column.side == side && column.hop == hop)
    }
}

/// Per-revision cache of the indexed asset audit graph shared across the Reference graph panel,
/// Size map panel and asset audit agent methods.
#[derive(Resource, Debug, Clone, Default)]
pub struct AssetAuditIndexCache {
    cache: AuditIndexCache,
}

impl AssetAuditIndexCache {
    /// Returns the cached [`AuditIndex`] for `set`, rebuilding only when the set changes.
    pub fn get_or_build(&mut self, set: &AssetSet) -> std::sync::Arc<AuditIndex> {
        self.cache.get_or_build_for_set(set)
    }

    /// How many times this cache built an [`AuditIndex`].
    #[must_use]
    pub fn builds(&self) -> u64 {
        self.cache.builds()
    }
}

/// Fetches or builds the cached [`AuditIndex`] for `set` in `world`.
pub fn cached_audit_index(world: &mut World, set: &AssetSet) -> std::sync::Arc<AuditIndex> {
    let mut cache = world.get_resource_or_insert_with(AssetAuditIndexCache::default);
    cache.get_or_build(set)
}

/// A graph path (with or without the `assets/` prefix, ADR-7725) as the project-relative path a
/// collection stores: the spelling that names a file under `root`, else the `assets/` one.
#[must_use]
pub fn project_rel(root: &std::path::Path, path: &str) -> String {
    if path.starts_with("assets/") || root.join(path).is_file() {
        return path.to_owned();
    }
    format!("assets/{path}")
}

/// The name a new collection of one side gets: `<first root's stem> <side>`, with ` 2`, ` 3`, …
/// appended while a collection of that name exists.
#[must_use]
pub fn side_collection_name(library: &ContentLibrary, graph: &ReferenceGraphState, side: Side) -> String {
    let stem = graph
        .result
        .as_ref()
        .and_then(|r| r.roots.first())
        .or_else(|| graph.query.roots.first())
        .map(|root| {
            let file = root.rsplit('/').next().unwrap_or(root);
            file.split('.').next().unwrap_or(file).to_owned()
        })
        .filter(|stem| !stem.is_empty())
        .unwrap_or_else(|| "graph".to_owned());
    let base = format!("{stem} {}", side.label());
    let mut name = base.clone();
    let mut n = 2;
    while library.find(&name, None).is_some() {
        name = format!("{base} {n}");
        n += 1;
    }
    name
}

/// Makes a static collection of the nodes `graph` shows on `side` (named `name`, or
/// [`side_collection_name`]); answers its name and how many assets it holds. Collections are
/// project files written at once, not undoable document edits (as every collection command).
///
/// # Errors
///
/// `collection_no_project`, or a [`ContentLibrary::create`] / [`ContentLibrary::add`] error.
pub fn collection_from_side(
    world: &mut World,
    graph: &ReferenceGraphState,
    side: Side,
    name: Option<&str>,
    scope: CollectionScope,
) -> Result<(String, usize), CollectionError> {
    let Some(root) = crate::content_collections::library(world) else {
        return Err(CollectionError::new(
            "collection_no_project",
            "no project is open: start the editor with --project <dir>",
        ));
    };
    let keys: Vec<String> = graph
        .side_nodes(side)
        .iter()
        .map(|path| member_key(&root, &project_rel(&root, path)))
        .collect();
    let mut library = world.get_resource_or_insert_with(ContentLibrary::default);
    let name = match name {
        Some(name) => name.trim().to_owned(),
        None => side_collection_name(&library, graph, side),
    };
    library.create(scope, &name, None)?;
    let added = library.add(&name, &keys)?;
    Ok((name, added))
}

/// The Size map panel: the query, its rows and the treemap of them.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SizeMapState {
    /// The query on screen.
    pub query: SizeMapQuery,
    /// Its answer.
    pub result: Option<SizeMap>,
    /// The layout of the rows in the last drawn rectangle.
    pub cells: Vec<Cell>,
    /// The rectangle `cells` fills.
    pub area: (f32, f32),
}

/// What a point of the treemap shows (the panel's hover text).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SizeHover {
    /// The row's name.
    pub name: String,
    /// Bytes.
    pub bytes: u64,
    /// Parts per ten thousand of the closure.
    pub share_bp: u32,
    /// What deleting it saves.
    pub exclusive_bytes: u64,
}

impl SizeMapState {
    /// Runs `query` against a pre-built revision [`AuditIndex`]. An error leaves the panel as it was.
    pub fn show_indexed(&mut self, index: &AuditIndex, query: SizeMapQuery) -> Result<(), AuditError> {
        let result = index.size_map(&query)?;
        self.query = query;
        self.result = Some(result);
        self.cells.clear();
        self.area = (0.0, 0.0);
        Ok(())
    }

    /// Runs `query`. An error leaves the panel as it was.
    pub fn show(&mut self, set: &AssetSet, query: SizeMapQuery) -> Result<(), AuditError> {
        let index = AuditIndex::build(set, 0);
        self.show_indexed(&index, query)
    }

    /// Lays the rows out in a `w` × `h` rectangle (a no-op when it already is).
    pub fn layout(&mut self, w: f32, h: f32) {
        if self.area == (w, h) && !self.cells.is_empty() {
            return;
        }
        let sizes: Vec<u64> = self
            .result
            .iter()
            .flat_map(|map| map.rows.iter().map(|row| row.bytes))
            .collect();
        self.cells = squarify(&sizes, w, h);
        self.area = (w, h);
    }

    /// What the treemap shows at a point.
    #[must_use]
    pub fn hover(&self, x: f32, y: f32) -> Option<SizeHover> {
        let map = self.result.as_ref()?;
        let cell = self.cells.iter().find(|cell| cell.contains(x, y))?;
        let row = map.rows.get(cell.index)?;
        let share_bp = if map.total_bytes == 0 {
            0
        } else {
            (u128::from(row.bytes) * 10_000 / u128::from(map.total_bytes)) as u32
        };
        Some(SizeHover {
            name: row.name.clone(),
            bytes: row.bytes,
            share_bp,
            exclusive_bytes: row.exclusive_bytes,
        })
    }
}

/// The model of the three panels.
#[derive(Resource, Debug, Clone, Default, PartialEq)]
pub struct AssetPanels {
    /// The Problems panel.
    pub problems: ProblemsState,
    /// The Reference graph panel.
    pub graph: ReferenceGraphState,
    /// The Size map panel.
    pub size_map: SizeMapState,
    /// Where the last set came from.
    pub source: PanelSource,
    /// The last error a panel action hit (shown in the panels, cleared by the next action).
    pub error: Option<String>,
    /// The last audit CSV the Content Browser's *Audit to CSV* wrote.
    pub last_csv: Option<String>,
    selected: Option<String>,
}

impl AssetPanels {
    /// Runs the validators of `file` over `set` with `scope`: the panel's *Validate* and
    /// *Re-run*. A manual run; the report fills the Problems panel.
    pub fn validate(&mut self, set: &AssetSet, file: &ValidationFile, scope: Scope) {
        self.validate_with(set, file, scope, &[]);
    }

    /// [`Self::validate`] with extension validators run after the built-ins (ADR-13370;
    /// [`crate::extension::validators::enabled`]).
    pub fn validate_with(
        &mut self,
        set: &AssetSet,
        file: &ValidationFile,
        scope: Scope,
        extensions: &[std::sync::Arc<dyn regia_asset_pipeline::validators::Validator>],
    ) {
        let _span = tracing::info_span!("validate_run", trigger = "panel").entered();
        let settings = RunSettings {
            scope: scope.clone(),
            trigger: Trigger::Manual,
            exclude: file.exclude.clone(),
            ..RunSettings::default()
        };
        let mut registry = ValidatorRegistry::with_rules(file);
        crate::extension::validators::add_to(&mut registry, extensions);
        let report = registry.run_with(set, &settings);
        self.problems.set_report(report);
        self.problems.last_scope = Some(scope);
    }

    /// Records that the user picked an asset. The panels never change content: this is the
    /// selection event the shell hands to the Content Browser.
    pub fn select(&mut self, asset: impl Into<String>) {
        self.selected = Some(asset.into());
    }

    /// The asset picked since the last call.
    pub fn take_selected(&mut self) -> Option<String> {
        self.selected.take()
    }

    /// Opens the size map of the graph's roots ("open size map").
    pub fn open_size_map(&mut self, set: &AssetSet) -> Result<(), AuditError> {
        let query = SizeMapQuery {
            roots: self.graph.query.roots.clone(),
            group_by: GroupBy::Asset,
            ..self.size_map.query.clone()
        };
        self.size_map.show(set, query)
    }
}

/// The editor's loaded registry as an asset set, when one is loaded.
#[must_use]
pub fn registry_set(world: &World) -> Option<AssetSet> {
    world
        .get_resource::<regia_asset::registry::LoadedAssetRegistry>()
        .map(|loaded| {
            let set = AssetSet::from_registry(&loaded.registry);
            // Layouts are raw files: their component `use` edges come from the files (ADR-3147).
            match world
                .get_resource::<crate::agent_ext::EditorProject>()
                .and_then(|p| p.root.clone())
            {
                Some(root) => set.with_ui_layouts(&root.join("assets")),
                None => set,
            }
        })
}

/// The project's `config/validation.ron`, or the defaults; a file that does not load is an error
/// the panel shows.
pub fn project_rules(world: &World) -> Result<ValidationFile, String> {
    let Some(root) = crate::mesh_source::project_root(world) else {
        return Ok(ValidationFile::default());
    };
    let path = root.join("config").join("validation.ron");
    if !path.is_file() {
        return Ok(ValidationFile::default());
    }
    let text =
        regia_agent::confined_fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    ValidationFile::from_ron(&text).map_err(|e| format!("{}: {e}", path.display()))
}

/// A menu action of the Content Browser (spec 32 § 8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssetAction {
    /// Validate these paths (a folder path gathers what is under it).
    Validate(String),
    /// Validate the asset and what it depends on.
    ValidateWithDependencies(String),
    /// Open the reference graph on the asset.
    ReferenceGraph(String),
    /// Open the size map of the asset.
    SizeMap(String),
    /// Write the audit CSV of the asset or folder to `.regia/audit/`.
    AuditCsv(String),
    /// Validate the whole project.
    ValidateProject,
}

/// `folder` (a Content Browser folder, `assets/props` or `props`) as the set spells it: the set's
/// paths may carry the `assets/` prefix or not (ADR-7725).
#[must_use]
pub fn folder_in_set(set: &AssetSet, folder: &str) -> String {
    let folder = folder.trim_end_matches('/');
    let under = |prefix: &str| {
        let prefix = format!("{prefix}/");
        set.assets.iter().any(|asset| asset.path.starts_with(&prefix))
    };
    if under(folder) {
        return folder.to_owned();
    }
    match folder.strip_prefix("assets/") {
        Some(bare) if under(bare) => bare.to_owned(),
        _ => folder.to_owned(),
    }
}

/// Every asset of `set` under `folder` (recursive), in set order: the roots a folder's Reference
/// graph and Size map start from (ADR-7725).
#[must_use]
pub fn folder_assets(set: &AssetSet, folder: &str) -> Vec<String> {
    let prefix = format!("{}/", folder_in_set(set, folder));
    set.assets
        .iter()
        .filter(|asset| asset.path.starts_with(&prefix))
        .map(|asset| asset.path.clone())
        .collect()
}

/// `path`'s roots: itself when the set has it, else the assets under it as a folder (`true`: the
/// folder was expanded, which raises the reference graph's root cap).
fn roots_of(set: &AssetSet, path: &str) -> (Vec<String>, bool) {
    if set.get(path).is_some() {
        return (vec![path.to_owned()], false);
    }
    let under = folder_assets(set, path);
    if under.is_empty() {
        (vec![path.to_owned()], false)
    } else {
        (under, true)
    }
}

/// Carries out a menu action on the editor's registry and answers the toast text. Every panel the
/// action fills reports its own result; the toast says where it went.
pub fn run_action(world: &mut World, action: AssetAction) -> String {
    let Some(set) = registry_set(world) else {
        return "no asset registry is loaded: cook the project first".to_owned();
    };
    let rules = match project_rules(world) {
        Ok(rules) => rules,
        Err(err) => return err,
    };
    let root = crate::mesh_source::project_root(world);
    let extensions = crate::extension::validators::enabled(world);
    let index = cached_audit_index(world, &set);
    let mut panels = world.get_resource_or_insert_with(AssetPanels::default);
    panels.source = PanelSource::Registry;
    panels.error = None;
    match action {
        AssetAction::Validate(path) => {
            let scope = if index.contains_path(&path) {
                Scope::Assets(vec![path])
            } else {
                Scope::Folder {
                    path: folder_in_set(&set, &path),
                    recursive: true,
                }
            };
            panels.validate_with(&set, &rules, scope, &extensions);
            problems_toast(&panels)
        }
        AssetAction::ValidateWithDependencies(path) => {
            panels.validate_with(&set, &rules, Scope::WithDependencies(vec![path]), &extensions);
            problems_toast(&panels)
        }
        AssetAction::ValidateProject => {
            panels.validate_with(&set, &rules, Scope::Project, &extensions);
            problems_toast(&panels)
        }
        AssetAction::ReferenceGraph(path) => {
            let (roots, folder_expanded) = roots_of(&set, &path);
            let query = GraphQuery {
                roots,
                combine: Combine::Union,
                folder_expanded,
                pages: Vec::new(),
                ..panels.graph.query.clone()
            };
            match panels.graph.show_indexed(&index, query) {
                Ok(()) => format!("reference graph of {path}"),
                Err(err) => report_error(&mut panels, &err),
            }
        }
        AssetAction::SizeMap(path) => {
            let query = SizeMapQuery {
                roots: roots_of(&set, &path).0,
                ..panels.size_map.query.clone()
            };
            match panels.size_map.show_indexed(&index, query) {
                Ok(()) => format!("size map of {path}"),
                Err(err) => report_error(&mut panels, &err),
            }
        }
        AssetAction::AuditCsv(path) => {
            let selection: Vec<String> = if index.contains_path(&path) {
                vec![path.clone()]
            } else {
                folder_assets(&set, &path)
            };
            let csv = index.audit_csv(&selection);
            let toast = match root.as_deref().map(|root| write_audit(root, &path, &csv)) {
                Some(Ok(file)) => format!("audit written to {}", file.display()),
                Some(Err(err)) => format!("audit not written: {err}"),
                None => "no project is open".to_owned(),
            };
            panels.last_csv = Some(csv);
            toast
        }
    }
}

fn report_error(panels: &mut AssetPanels, err: &AuditError) -> String {
    let text = format!("{}: {err}", err.code());
    panels.error = Some(text.clone());
    text
}

fn problems_toast(panels: &AssetPanels) -> String {
    let rows = panels.problems.rows.len();
    format!("validation: {rows} finding(s), see Problems")
}

/// Writes the CSV under `.regia/audit/`, temp file then rename.
fn write_audit(root: &std::path::Path, path: &str, csv: &str) -> std::io::Result<std::path::PathBuf> {
    let dir = root.join(".regia/audit");
    std::fs::create_dir_all(&dir)?;
    let stem: String = path
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    let file = dir.join(format!("{stem}.csv"));
    let tmp = file.with_extension("csv.tmp");
    regia_agent::confined_fs::write(&tmp, csv)?;
    regia_agent::confined_fs::rename(&tmp, &file)?;
    Ok(file)
}

// ---------------------------------------------------------------------------
// egui
// ---------------------------------------------------------------------------

/// What a panel's frame asked for (actions run after the panel's borrow of the model ends).
enum GraphAction {
    Back,
    Forward,
    Depth(Side, u32),
    Width(u32),
    Kind(AssetKind),
    More(Side, u32),
    Recenter(String),
    OpenSizeMap,
    /// Pick or unpick a node for shared references.
    Pick(String),
    /// Re-center on these nodes together, keeping their shared references.
    Shared(Vec<String>),
    /// Copy one side's list, or (`None`) every list, to the clipboard.
    Copy(Option<Side>),
    /// Make a collection of one side's nodes.
    Collection(Side),
    /// Dim filtered nodes instead of hiding them.
    Dim(bool),
}

impl GraphAction {
    /// Whether the action toggles or writes something, so a second UI pass of the same frame
    /// must not apply it again.
    fn once_per_frame(&self) -> bool {
        matches!(
            self,
            Self::Pick(_) | Self::Shared(_) | Self::Copy(_) | Self::Collection(_) | Self::Dim(_)
        )
    }
}

/// A human size.
#[must_use]
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// One finding as one line: `<severity> <code> <asset>: <text>` (the CLI's form).
#[must_use]
pub fn problem_line(row: &ProblemRow) -> String {
    format!(
        "{} {} {}: {}",
        severity_name(row.severity),
        row.code,
        row.asset,
        row.text
    )
}

/// The entity GUIDs a finding's text names (each one a link that selects the entity).
#[must_use]
pub fn problem_entities(row: &ProblemRow) -> Vec<String> {
    crate::log_links::parse_links(&row.text)
        .into_iter()
        .filter(|link| link.target == crate::log_links::LinkTarget::Entity)
        .map(|link| link.path().to_owned())
        .collect()
}

/// The Problems panel.
pub fn problems_panel(ui: &mut egui::Ui, world: &mut World) {
    let mut panels = world.remove_resource::<AssetPanels>().unwrap_or_default();
    let mut rerun = false;
    let mut copy = None;
    // Toggle changes are applied once per frame, after the list (ProblemToggle).
    let mut toggles: Vec<ProblemToggle> = Vec::new();
    ui.horizontal_wrapped(|ui| {
        rerun = ui.button(tr!("ed-asset-panels-re-run", "Re-run")).clicked();
        for severity in SEVERITIES {
            let mut show = !panels.problems.hidden_severities.contains(&severity);
            if ui.checkbox(&mut show, severity_label(severity)).changed() {
                toggles.push(ProblemToggle::Severity(severity, show));
            }
        }
        let current = panels.problems.validator.clone();
        egui::ComboBox::from_id_salt("problems-validator")
            .selected_text(
                current
                    .clone()
                    .unwrap_or_else(|| tr!("ed-asset-panels-all-validators", "all validators")),
            )
            .show_ui(ui, |ui| {
                if ui
                    .selectable_label(
                        current.is_none(),
                        tr!("ed-asset-panels-all-validators", "all validators"),
                    )
                    .clicked()
                {
                    panels.problems.validator = None;
                }
                for name in panels.problems.validators() {
                    let chosen = current.as_deref() == Some(name.as_str());
                    if ui.selectable_label(chosen, &name).clicked() {
                        panels.problems.validator = Some(name);
                    }
                }
            });
        let mut grouped = panels.problems.grouped;
        if ui
            .checkbox(
                &mut grouped,
                tr!("ed-asset-panels-group-by-source", "Group by source"),
            )
            .on_hover_text(tr!(
                "ed-asset-panels-one-collapsible-group-per-validator",
                "One collapsible group per validator or system"
            ))
            .changed()
        {
            toggles.push(ProblemToggle::Grouped(grouped));
        }
        let mut collapse = panels.problems.collapse_duplicates;
        if ui
            .checkbox(
                &mut collapse,
                tr!("ed-asset-panels-collapse-duplicates", "Collapse duplicates"),
            )
            .on_hover_text(tr!(
                "ed-asset-panels-identical-consecutive-findings-show-once",
                "Identical consecutive findings show once, with a count"
            ))
            .changed()
        {
            toggles.push(ProblemToggle::CollapseDuplicates(collapse));
        }
        if ui.button(tr!("ed-asset-panels-copy-all", "Copy all")).clicked() {
            copy = Some(panels.problems.copy_all_text());
        }
        if ui
            .add_enabled(
                panels.problems.selected_row.is_some(),
                egui::Button::new(tr!("ed-asset-panels-copy-selected", "Copy selected")),
            )
            .clicked()
        {
            copy = panels.problems.selected_text();
        }
    });
    if let Some(text) = copy {
        ui.ctx().copy_text(text);
    }
    // Diagnostic colors from the theme (Preferences ▸ Theme ▸ Diagnostic colors, ADR-7838).
    let theme = crate::theme::ui_tokens(ui.ctx());
    let severity_color = |severity: Severity| {
        let level = match severity {
            Severity::Error => crate::theme::DiagnosticLevel::Error,
            Severity::Warning => crate::theme::DiagnosticLevel::Warning,
            Severity::Info => crate::theme::DiagnosticLevel::Info,
        };
        crate::theme::diagnostic_color(&theme, level)
    };
    if let Some(error) = &panels.error {
        ui.colored_label(severity_color(Severity::Error), error);
    }
    match &panels.problems.report {
        None => {
            ui.label(tr!(
                "ed-asset-panels-nothing-validated-yet-use-validate",
                "Nothing validated yet: use Validate in the Content Browser, or Re-run."
            ));
        }
        Some(report) => {
            ui.label(tr!("ed-asset-panels-passed-failed-with-warnings-not", "{ $passed } passed, { $failed } failed, { $warnings } with warnings, { $not_validated } not validated", passed = report.summary.passed, failed = report.summary.failed, warnings = report.summary.warnings, not_validated = report.summary.not_validated));
        }
    }
    let mut picked = None;
    let mut toggled = None;
    let mut entity = None;
    let mut fix: Option<String> = None;
    // Only the rows in view are laid out (ADR-7306): a project-wide validation can list tens of
    // thousands of findings.
    let items = panels.problems.items();
    let selected = panels.problems.selected_row;
    let row_height = ui.spacing().interact_size.y;
    egui::ScrollArea::vertical().show_rows(ui, row_height, items.len(), |ui, range| {
        for item in &items[range] {
            match *item {
                ProblemItem::Header {
                    source,
                    rows,
                    worst,
                    open,
                } => {
                    let mark = if open { "▼" } else { "▶" };
                    let response = ui
                        .selectable_label(open, format!("{mark} {source} ({rows})"))
                        .on_hover_text(tr!(
                            "ed-asset-panels-worst",
                            "worst: { $n }",
                            n = severity_name(worst)
                        ));
                    if response.clicked() {
                        toggled = Some(source.to_owned());
                    }
                }
                ProblemItem::Row(row, index, count) => {
                    ui.horizontal(|ui| {
                        if panels.problems.grouped {
                            ui.add_space(row_height);
                        }
                        let mut line = problem_line(row);
                        if count > 1 {
                            line = format!("×{count} {line}");
                        }
                        // A missing reference gets the fixer's buttons in front of its line (ADR-7822).
                        let missing = (row.code == "validate_reference_missing")
                            .then(|| crate::content_actions::missing_path_of(&row.text))
                            .flatten();
                        if let Some(missing) = missing {
                            missing_reference_buttons(ui, missing, &mut fix);
                        }
                        let response = ui.selectable_label(
                            selected == Some(index),
                            egui::RichText::new(line).color(severity_color(row.severity)),
                        );
                        let response = match &row.hint {
                            Some(hint) => response.on_hover_text(hint),
                            None => response,
                        };
                        if response.clicked() {
                            picked = Some((row.asset.clone(), index));
                        }
                        for guid in problem_entities(row) {
                            if ui
                                .link(tr!("ed-asset-panels-entity", "entity { $n }", n = &guid[..8]))
                                .on_hover_text(tr!(
                                    "ed-asset-panels-select-and-frame-entity",
                                    "Select and frame entity { $guid }",
                                    guid = guid
                                ))
                                .clicked()
                            {
                                entity = Some(guid);
                            }
                        }
                    });
                }
            }
        }
    });
    drop(items);
    if let Some(source) = toggled {
        toggles.push(ProblemToggle::Group(source));
    }
    if panels
        .problems
        .apply_toggles(toggles, ui.ctx().cumulative_frame_nr())
    {
        // The list is laid out from the new settings on the next frame.
        ui.ctx().request_repaint();
    }
    if let Some((asset, index)) = picked {
        panels.problems.selected_row = Some(index);
        panels.select(asset);
    }
    world.insert_resource(panels);
    if let Some(guid) = entity
        && let Err(err) = crate::log_links::select_entity_by_guid(world, &guid)
    {
        world.resource_mut::<AssetPanels>().error = Some(err.message);
    }
    if rerun {
        rerun_problems(world);
    }
    // The level's configuration warnings (a second source, ADR-7772).
    entity_warnings_section(ui, world);
    // The open material graphs' compile errors (a third source).
    graph_errors_section(ui, world);
    // The open logic graph's issues, each linked to its node (ADR-8021).
    crate::logic_graph_editor::problems::problems_section(ui, world);
    // The open animation graph's compile, validation and unreachable-node problems (KI-ED-072,
    // ADR-10217 (6)).
    crate::anim::problems::problems_section(ui, world);
    if let Some(missing) = fix {
        crate::content_actions::open_picker(world, crate::content_actions::PickerPurpose::Retarget, &missing);
    }
}

/// Repeats the last validation over the registry (the whole project the first time).
pub fn rerun_problems(world: &mut World) {
    // The project's other logic graphs are validated again too (ADR-10208).
    crate::logic_graph_editor::problems::scan_project(world);
    let Some(set) = registry_set(world) else {
        world.get_resource_or_insert_with(AssetPanels::default).error =
            Some("registry_not_loaded: cook the project first".to_owned());
        return;
    };
    let rules = project_rules(world);
    let extensions = crate::extension::validators::enabled(world);
    let mut panels = world.get_resource_or_insert_with(AssetPanels::default);
    match rules {
        Ok(rules) => {
            let scope = panels.problems.last_scope.clone().unwrap_or(Scope::Project);
            panels.source = PanelSource::Registry;
            panels.error = None;
            panels.validate_with(&set, &rules, scope, &extensions);
        }
        Err(err) => panels.error = Some(err),
    }
}

/// What the Reference Graph shows before an asset is chosen (ADR-8586).
pub const REFERENCE_GRAPH_EMPTY: crate::l10n::EdStr = ed_str!(
    "ed-asset-panels-reference-graph-empty",
    "No asset chosen yet. Right-click an asset in the Content Browser and choose Reference graph."
);

/// What the Size Map shows before an asset is chosen (ADR-8586).
pub const SIZE_MAP_EMPTY: crate::l10n::EdStr = ed_str!(
    "ed-asset-panels-size-map-empty",
    "No asset chosen yet. Right-click an asset in the Content Browser and choose Size map."
);

/// The Reference graph panel.
pub fn reference_graph_panel(ui: &mut egui::Ui, world: &mut World) {
    let _span = tracing::debug_span!("editor_reference_graph_panel").entered();
    let mut panels = world.remove_resource::<AssetPanels>().unwrap_or_default();
    let mut actions: Vec<GraphAction> = Vec::new();
    let mut fix: Option<String> = None;
    // Wraps in a narrow dock instead of cutting "Open size map" off (ADR-8586).
    ui.horizontal_wrapped(|ui| {
        if ui
            .add_enabled(panels.graph.can_back(), egui::Button::new("<"))
            .clicked()
        {
            actions.push(GraphAction::Back);
        }
        if ui
            .add_enabled(panels.graph.can_forward(), egui::Button::new(">"))
            .clicked()
        {
            actions.push(GraphAction::Forward);
        }
        let query = &panels.graph.query;
        let (mut referrers, mut dependencies, mut width) =
            (query.referrer_depth, query.dependency_depth, query.max_per_column);
        ui.label(tr!("ed-asset-panels-referrers", "referrers"));
        if ui
            .add(egui::DragValue::new(&mut referrers).range(0..=8))
            .changed()
        {
            actions.push(GraphAction::Depth(Side::Referrers, referrers));
        }
        ui.label(tr!("ed-asset-panels-dependencies", "dependencies"));
        if ui
            .add(egui::DragValue::new(&mut dependencies).range(0..=8))
            .changed()
        {
            actions.push(GraphAction::Depth(Side::Dependencies, dependencies));
        }
        ui.label(tr!("ed-asset-panels-width", "width"));
        if ui.add(egui::DragValue::new(&mut width).range(1..=500)).changed() {
            actions.push(GraphAction::Width(width));
        }
        if ui
            .button(tr!("ed-asset-panels-open-size-map", "Open size map"))
            .clicked()
        {
            actions.push(GraphAction::OpenSizeMap);
        }
        let mut dim = panels.graph.dim_filtered;
        if ui
            .checkbox(&mut dim, tr!("ed-asset-panels-dim-filtered", "Dim filtered"))
            .on_hover_text(tr!(
                "ed-asset-panels-dim-filtered-tip",
                "Show the nodes the filters hide, dimmed"
            ))
            .changed()
        {
            actions.push(GraphAction::Dim(dim));
        }
    });
    // Diagnostic colors from the theme (Preferences ▸ Theme ▸ Diagnostic colors, ADR-7838).
    let theme = crate::theme::ui_tokens(ui.ctx());
    let severity_color = |severity: Severity| {
        let level = match severity {
            Severity::Error => crate::theme::DiagnosticLevel::Error,
            Severity::Warning => crate::theme::DiagnosticLevel::Warning,
            Severity::Info => crate::theme::DiagnosticLevel::Info,
        };
        crate::theme::diagnostic_color(&theme, level)
    };
    if let Some(error) = &panels.error {
        ui.colored_label(severity_color(Severity::Error), error);
    }
    if let Some(result) = &panels.graph.result {
        ui.horizontal_wrapped(|ui| {
            ui.label(tr!("ed-asset-panels-types", "types:"));
            for kind in &result.types_present {
                let on = panels.graph.query.kinds.is_empty() || panels.graph.query.kinds.contains(kind);
                if ui.selectable_label(on, kind_name(*kind)).clicked() {
                    actions.push(GraphAction::Kind(*kind));
                }
            }
        });
        egui::ScrollArea::both().show(ui, |ui| {
            ui.horizontal_top(|ui| {
                let referrers: Vec<&Column> = result
                    .columns
                    .iter()
                    .rev()
                    .filter(|c| c.side == Side::Referrers)
                    .collect();
                for column in referrers {
                    graph_column(ui, &panels.graph, column, &mut actions);
                }
                ui.vertical(|ui| {
                    ui.strong(tr!("ed-asset-panels-selection", "selection"));
                    for root in &result.roots {
                        let picked = panels.graph.picked.contains(root);
                        let response = ui.selectable_label(picked, root);
                        if response.clicked() && ui.input(|i| i.modifiers.command) {
                            actions.push(GraphAction::Pick(root.clone()));
                        }
                        node_menu(&response, root, &panels.graph, &mut actions);
                    }
                });
                for column in result.columns.iter().filter(|c| c.side == Side::Dependencies) {
                    graph_column(ui, &panels.graph, column, &mut actions);
                }
            });
            if !result.missing.is_empty() {
                // Each missing reference can be retargeted onto an asset (ADR-7822).
                ui.label(tr!("ed-asset-panels-missing", "missing:"));
                for missing in &result.missing {
                    missing_reference_row(ui, missing, &mut fix);
                }
            }
        });
    } else {
        ui.weak(REFERENCE_GRAPH_EMPTY.text());
    }
    // egui may run the panel again in the same frame and see the same click: a pick, copy or
    // new collection is applied once per frame.
    if actions.iter().any(GraphAction::once_per_frame)
        && !crate::mode2d::first_apply_this_frame(ui.ctx(), egui::Id::new("reference-graph-node-menu"))
    {
        actions.retain(|action| !action.once_per_frame());
    }
    let mut collections: Vec<Side> = Vec::new();
    actions.retain(|action| match action {
        GraphAction::Pick(asset) => {
            panels.graph.toggle_pick(asset);
            false
        }
        GraphAction::Copy(side) => {
            ui.ctx().copy_text(panels.graph.copy_text(*side));
            false
        }
        GraphAction::Collection(side) => {
            collections.push(*side);
            false
        }
        _ => true,
    });
    if !actions.is_empty() {
        apply_graph_actions(world, &mut panels, actions);
    }
    for side in collections {
        panels.error = match collection_from_side(world, &panels.graph, side, None, CollectionScope::Personal)
        {
            Ok(_) => None,
            Err(err) => Some(format!("{}: {}", err.code, err.message)),
        };
    }
    world.insert_resource(panels);
    if let Some(missing) = fix {
        crate::content_actions::open_picker(world, crate::content_actions::PickerPurpose::Retarget, &missing);
    }
}

fn graph_column(
    ui: &mut egui::Ui,
    graph: &ReferenceGraphState,
    column: &Column,
    actions: &mut Vec<GraphAction>,
) {
    let muted = crate::theme::ui_tokens(ui.ctx()).muted;
    ui.vertical(|ui| {
        ui.strong(format!("{} {}", column.side.label(), column.hop));
        for node in &column.nodes {
            let picked = graph.picked.contains(node);
            let text = if graph.is_dimmed(node) {
                egui::RichText::new(node).color(muted)
            } else {
                egui::RichText::new(node)
            };
            let response = ui
                .selectable_label(picked, text)
                .on_hover_text(tr!("ed-asset-panels-re-center-here", "re-center here"));
            if response.clicked() {
                // Ctrl/Cmd-click picks the node for shared references; a plain click re-centers.
                if ui.input(|i| i.modifiers.command) {
                    actions.push(GraphAction::Pick(node.clone()));
                } else {
                    actions.push(GraphAction::Recenter(node.clone()));
                }
            }
            node_menu(&response, node, graph, actions);
        }
        if column.hidden > 0
            && ui
                .button(tr!(
                    "ed-asset-panels-more",
                    "{ $hidden } more",
                    hidden = column.hidden
                ))
                .clicked()
        {
            actions.push(GraphAction::More(column.side, column.hop));
        }
    });
}

/// The node context menu: re-center, pick for shared references, shared references of the picks
/// and this node, a collection or a copy of either side's list, and dimming of filtered nodes. A
/// right click opens it at the pointer; Shift+F10 on the focused node opens it under the node.
fn node_menu(
    response: &egui::Response,
    node: &str,
    graph: &ReferenceGraphState,
    actions: &mut Vec<GraphAction>,
) {
    crate::inspector::reflect_ui::field_context_menu(response, |ui| {
        if ui
            .button(tr!("ed-asset-panels-menu-re-center", "Re-center here"))
            .clicked()
        {
            actions.push(GraphAction::Recenter(node.to_owned()));
            ui.close();
        }
        let picked = graph.picked.iter().any(|p| p == node);
        let pick_label = if picked {
            tr!("ed-asset-panels-menu-unpick", "Unpick for shared references")
        } else {
            tr!("ed-asset-panels-menu-pick", "Pick for shared references")
        };
        if ui.button(pick_label).clicked() {
            actions.push(GraphAction::Pick(node.to_owned()));
            ui.close();
        }
        let mut shared = graph.picked.clone();
        if !picked {
            shared.push(node.to_owned());
        }
        if ui
            .add_enabled(
                shared.len() >= 2,
                egui::Button::new(tr!(
                    "ed-asset-panels-menu-shared",
                    "Show shared references of { $count } assets",
                    count = shared.len()
                )),
            )
            .on_disabled_hover_text(tr!(
                "ed-asset-panels-menu-shared-tip",
                "Pick another node first (Ctrl-click or Pick for shared references)"
            ))
            .clicked()
        {
            actions.push(GraphAction::Shared(shared));
            ui.close();
        }
        ui.separator();
        let referrers = !graph.side_nodes(Side::Referrers).is_empty();
        let dependencies = !graph.side_nodes(Side::Dependencies).is_empty();
        let items = [
            (
                referrers,
                tr!(
                    "ed-asset-panels-menu-collection-referrers",
                    "New collection from referrers"
                ),
                GraphAction::Collection(Side::Referrers),
            ),
            (
                dependencies,
                tr!(
                    "ed-asset-panels-menu-collection-dependencies",
                    "New collection from dependencies"
                ),
                GraphAction::Collection(Side::Dependencies),
            ),
            (
                referrers,
                tr!("ed-asset-panels-menu-copy-referrers", "Copy referrers"),
                GraphAction::Copy(Some(Side::Referrers)),
            ),
            (
                dependencies,
                tr!("ed-asset-panels-menu-copy-dependencies", "Copy dependencies"),
                GraphAction::Copy(Some(Side::Dependencies)),
            ),
            (
                true,
                tr!("ed-asset-panels-copy-all", "Copy all"),
                GraphAction::Copy(None),
            ),
        ];
        for (enabled, label, action) in items {
            if ui.add_enabled(enabled, egui::Button::new(label)).clicked() {
                actions.push(action);
                ui.close();
            }
        }
        ui.separator();
        let mut dim = graph.dim_filtered;
        if ui
            .checkbox(&mut dim, tr!("ed-asset-panels-menu-dim", "Dim filtered nodes"))
            .changed()
        {
            actions.push(GraphAction::Dim(dim));
            ui.close();
        }
    });
}

fn kind_name(kind: AssetKind) -> String {
    format!("{kind:?}").to_lowercase()
}

fn apply_graph_actions(world: &World, panels: &mut AssetPanels, actions: Vec<GraphAction>) {
    let Some(set) = registry_set(world) else {
        panels.error = Some("registry_not_loaded: cook the project first".to_owned());
        return;
    };
    for action in actions {
        let result = match action {
            GraphAction::Back => panels.graph.step(&set, -1).map(|_| ()),
            GraphAction::Forward => panels.graph.step(&set, 1).map(|_| ()),
            GraphAction::Depth(side, depth) => {
                let mut query = panels.graph.query.clone();
                match side {
                    Side::Referrers => query.referrer_depth = depth,
                    Side::Dependencies => query.dependency_depth = depth,
                }
                panels.graph.show(&set, query)
            }
            GraphAction::Width(width) => {
                let mut query = panels.graph.query.clone();
                query.max_per_column = width;
                query.pages.clear();
                panels.graph.show(&set, query)
            }
            GraphAction::Kind(kind) => panels.graph.toggle_kind(&set, kind),
            GraphAction::More(side, hop) => panels.graph.more(&set, side, hop),
            GraphAction::Recenter(asset) => {
                panels.select(asset.clone());
                panels.graph.recenter(&set, &asset)
            }
            GraphAction::OpenSizeMap => panels.open_size_map(&set),
            GraphAction::Shared(assets) => panels.graph.shared(&set, &assets),
            GraphAction::Dim(on) => panels.graph.set_dim_filtered(&set, on),
            // The panel runs these itself (view-only, clipboard, or world collection).
            GraphAction::Pick(_) | GraphAction::Copy(_) | GraphAction::Collection(_) => Ok(()),
        };
        panels.error = result.err().map(|e| format!("{}: {e}", e.code()));
    }
}

/// The Size map panel: a squarified treemap of the rows.
pub fn size_map_panel(ui: &mut egui::Ui, world: &mut World) {
    let mut panels = world.remove_resource::<AssetPanels>().unwrap_or_default();
    // Diagnostic colors from the theme (Preferences ▸ Theme ▸ Diagnostic colors, ADR-7838).
    let theme = crate::theme::ui_tokens(ui.ctx());
    let severity_color = |severity: Severity| {
        let level = match severity {
            Severity::Error => crate::theme::DiagnosticLevel::Error,
            Severity::Warning => crate::theme::DiagnosticLevel::Warning,
            Severity::Info => crate::theme::DiagnosticLevel::Info,
        };
        crate::theme::diagnostic_color(&theme, level)
    };
    if let Some(error) = &panels.error {
        ui.colored_label(severity_color(Severity::Error), error);
    }
    if let Some(map) = &panels.size_map.result {
        ui.label(tr!(
            "ed-asset-panels-assets-in-total-shared-exclusive",
            "{ $closure_assets } assets, { $n } in total, { $n2 } shared, { $n3 } exclusive",
            closure_assets = map.closure_assets,
            n = format_bytes(map.total_bytes),
            n2 = format_bytes(map.shared_bytes),
            n3 = format_bytes(map.exclusive_bytes)
        ));
    } else {
        ui.weak(SIZE_MAP_EMPTY.text());
        world.insert_resource(panels);
        return;
    }
    let (rect, response) = ui.allocate_exact_size(ui.available_size(), egui::Sense::hover());
    panels.size_map.layout(rect.width(), rect.height());
    let painter = ui.painter_at(rect);
    let cells = panels.size_map.cells.clone();
    for cell in &cells {
        let area =
            egui::Rect::from_min_size(rect.min + egui::vec2(cell.x, cell.y), egui::vec2(cell.w, cell.h));
        // The hue walks with the row index, so neighbors differ.
        let hue = (cell.index as f32 * 0.618_034).fract();
        let fill = egui::ecolor::Hsva::new(hue, 0.45, 0.55, 1.0);
        painter.rect_filled(area.shrink(0.5), 0.0, fill);
        if let Some(row) = panels
            .size_map
            .result
            .as_ref()
            .and_then(|m| m.rows.get(cell.index))
            && cell.w > 60.0
            && cell.h > 16.0
        {
            let name = row.name.rsplit('/').next().unwrap_or(&row.name);
            painter.with_clip_rect(area).text(
                area.min + egui::vec2(3.0, 2.0),
                egui::Align2::LEFT_TOP,
                name,
                egui::FontId::proportional(12.0),
                egui::Color32::WHITE,
            );
        }
    }
    if let Some(pointer) = response.hover_pos()
        && let Some(hover) = panels
            .size_map
            .hover(pointer.x - rect.min.x, pointer.y - rect.min.y)
    {
        response.on_hover_text(tr!(
            "ed-asset-panels-exclusive",
            "{ $name }\n{ $n } ({ $n2 } %)\nexclusive { $n3 }",
            name = hover.name,
            n = format_bytes(hover.bytes),
            n2 = format!("{:.2}", f64::from(hover.share_bp) / 100.0),
            n3 = format_bytes(hover.exclusive_bytes)
        ));
    }
    world.insert_resource(panels);
}

/// The Problems rows of the level's configuration warnings (`crate::config_checks`, ADR-7772): one
/// warning-level row per warning, validator `config_checks`, the entity's name as the asset.
#[must_use]
pub fn config_warning_rows(world: &World) -> Vec<ProblemRow> {
    let Some(checks) = world.get_resource::<crate::config_checks::ConfigChecks>() else {
        return Vec::new();
    };
    checks
        .all()
        .iter()
        .flat_map(|(entity, warnings)| {
            let name = crate::outliner::display_name(world, *entity);
            warnings.iter().map(move |warning| ProblemRow {
                severity: Severity::Warning,
                code: warning.code.to_string(),
                validator: "config_checks".to_string(),
                asset: name.clone(),
                text: warning.text.clone(),
                hint: Some(warning.fix_hint.clone()),
            })
        })
        .collect()
}

/// The Problems panel's section of configuration warnings; a click selects the entity. The checks
/// run on change only (`crate::config_checks::update`).
fn entity_warnings_section(ui: &mut egui::Ui, world: &mut World) {
    crate::config_checks::update(world);
    let Some(checks) = world.get_resource::<crate::config_checks::ConfigChecks>() else {
        return;
    };
    if checks.all().is_empty() {
        return;
    }
    let entities: Vec<Entity> = checks.all().keys().copied().collect();
    let rows = config_warning_rows(world);
    ui.separator();
    ui.strong(tr!(
        "ed-asset-panels-level-configuration-warning-s",
        "Level configuration ({ $len ->\n    [one] { $len } warning\n   *[other] { $len } warnings\n})",
        len = rows.len()
    ));
    let mut picked = None;
    let mut reveal = None;
    let mut index = 0;
    for entity in entities {
        let count = world
            .get_resource::<crate::config_checks::ConfigChecks>()
            .map_or(0, |c| c.warnings_of(entity).len());
        for row in rows.iter().skip(index).take(count) {
            let line = format!("warning {} {}: {}", row.code, row.asset, row.text);
            let field = crate::config_checks::warning_field(world, entity, &row.code);
            ui.horizontal_wrapped(|ui| {
                let response = ui.selectable_label(false, line);
                let response = match &row.hint {
                    Some(hint) => response.on_hover_text(hint),
                    None => response,
                };
                if response.clicked() {
                    picked = Some(entity);
                }
                // The fix hint's field, revealed in the Inspector (ADR-12781).
                if let Some((type_path, path)) = field {
                    let label = crate::agent_parity::INSPECTOR_REVEAL_FIELD.label_text();
                    let response =
                        crate::agent_parity::action_button(ui, &crate::agent_parity::INSPECTOR_REVEAL_FIELD);
                    let spoken = tr!(
                        "ed-asset-panels-show-field",
                        "{ $label }: { $path } of { $entity }",
                        label = label,
                        path = path,
                        entity = row.asset.clone()
                    );
                    if crate::a11y_audit::name(response, egui::WidgetType::Button, &spoken)
                        .on_hover_text(&spoken)
                        .clicked()
                    {
                        reveal = Some((entity, type_path, path));
                    }
                }
            });
        }
        index += count;
    }
    // A click is an input event of one pass; a reveal of the same field again is harmless.
    if let Some((entity, type_path, path)) = reveal {
        if let Err((code, message)) =
            crate::inspector::reveal::request_reveal(world, Some(entity), type_path, path)
        {
            world.resource_mut::<AssetPanels>().error = Some(format!("{code}: {message}"));
        }
        return;
    }
    if let Some(entity) = picked {
        let mut selection = world
            .get_resource::<crate::selection::Selection>()
            .cloned()
            .unwrap_or_default();
        selection.select(entity, crate::selection::SelectMode::Replace);
        world.insert_resource(selection);
    }
}

/// The open material graphs' compile errors: one line per error with an **Open**
/// link (a focusable button named "Open `<target>` in `<tab>`") that activates the tab, selects
/// the node and brings the Material Graph panel forward. `editor.problems_panel`'s
/// `graph_errors` and `open_graph_error` are its agent twin.
fn graph_errors_section(ui: &mut egui::Ui, world: &mut World) {
    let problems = crate::matgraph_editor::problems::world_problems(world);
    if problems.is_empty() {
        return;
    }
    let theme = crate::theme::ui_tokens(ui.ctx());
    let color = crate::theme::diagnostic_color(&theme, crate::theme::DiagnosticLevel::Error);
    ui.separator();
    ui.strong(tr!(
        "ed-asset-panels-material-graphs-error-s",
        "Material graphs ({ $len ->\n    [one] { $len } error\n   *[other] { $len } errors\n})",
        len = problems.len()
    ));
    let mut open = None;
    for (index, problem) in problems.iter().enumerate() {
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(problem.line()).color(color));
            let name = format!("Open {} in {}", problem.target, problem.label);
            let button = crate::a11y_audit::name(
                ui.add(crate::controls::floor_button(
                    ui,
                    tr!("ed-asset-panels-open", "Open"),
                )),
                egui::WidgetType::Button,
                &name,
            );
            if button.clicked() {
                open = Some(index);
            }
        });
    }
    // egui may run the panel twice in a frame: follow a link once per frame.
    let frame = ui.ctx().cumulative_frame_nr();
    let guard = egui::Id::new("problems-graph-open-frame");
    if let Some(index) = open
        && ui.data(|d| d.get_temp::<u64>(guard)) != Some(frame)
    {
        ui.data_mut(|d| d.insert_temp(guard, frame));
        if let Err(err) = crate::matgraph_editor::problems::open_world_problem(world, index) {
            world.get_resource_or_insert_with(AssetPanels::default).error = Some(err);
        }
    }
}

/// Validates `paths` in one run (the Content Browser's bulk Validate, ADR-7822); the findings
/// fill the Problems panel. Answers the toast line.
pub fn validate_paths(world: &mut World, paths: &[String]) -> String {
    let Some(set) = registry_set(world) else {
        return "no asset registry is loaded: cook the project first".to_owned();
    };
    let rules = match project_rules(world) {
        Ok(rules) => rules,
        Err(err) => return err,
    };
    let extensions = crate::extension::validators::enabled(world);
    let mut panels = world.get_resource_or_insert_with(AssetPanels::default);
    panels.source = PanelSource::Registry;
    panels.error = None;
    panels.validate_with(&set, &rules, Scope::Assets(paths.to_vec()), &extensions);
    problems_toast(&panels)
}

/// **Retarget…** and **Find similar** of one missing reference (both open the asset picker; Find
/// similar lists the assets with the same file name first). Focusable buttons.
fn missing_reference_buttons(ui: &mut egui::Ui, missing: &str, fix: &mut Option<String>) {
    let retarget = crate::agent_parity::action_button(ui, &crate::agent_parity::MISSING_RETARGET).clicked();
    let similar =
        crate::agent_parity::action_button(ui, &crate::agent_parity::MISSING_FIND_SIMILAR).clicked();
    if retarget || similar {
        *fix = Some(missing.to_owned());
    }
}

/// One missing reference of the Reference graph: its path and the fixer's buttons.
fn missing_reference_row(ui: &mut egui::Ui, missing: &str, fix: &mut Option<String>) {
    ui.horizontal(|ui| {
        ui.label(missing);
        missing_reference_buttons(ui, missing, fix);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const SET: &str = r##"#![enable(implicit_some)]
    (
        format_version: 2,
        assets: [
            (path: "scenes/main.scene", kind: scene, references: ["meshes/rock.mesh", "meshes/tree.mesh", "textures/gone.png"], cooked_bytes: 10),
            (path: "meshes/rock.mesh", kind: mesh, references: ["textures/shared.png"], cooked_bytes: 100),
            (path: "meshes/tree.mesh", kind: mesh, references: ["textures/shared.png"], cooked_bytes: 200),
            (path: "textures/shared.png", kind: texture, cooked_bytes: 1000, texture_size: (8192, 8192)),
            (path: "textures/loose.png", kind: texture, cooked_bytes: 5),
        ],
    )"##;

    fn set() -> AssetSet {
        AssetSet::from_ron(SET).expect("set")
    }

    fn validated() -> AssetPanels {
        let mut panels = AssetPanels::default();
        panels.validate(&set(), &ValidationFile::default(), Scope::Project);
        panels
    }

    fn root(asset: &str) -> GraphQuery {
        GraphQuery {
            roots: vec![asset.to_owned()],
            ..GraphQuery::default()
        }
    }

    #[test]
    fn problems_sort_worst_first_and_filter_by_severity_and_validator() {
        let panels = validated();
        let rows = &panels.problems.rows;
        assert!(!rows.is_empty());
        let ranks: Vec<usize> = rows.iter().map(|r| severity_rank(r.severity)).collect();
        let mut sorted = ranks.clone();
        sorted.sort_unstable();
        assert_eq!(ranks, sorted, "worst first");
        assert!(rows.iter().any(|r| r.code == "validate_reference_missing"));

        let mut filtered = panels.problems.clone();
        filtered.show_severity(Severity::Error, false);
        assert!(filtered.visible().iter().all(|r| r.severity != Severity::Error));
        filtered.show_severity(Severity::Error, true);
        assert_eq!(filtered.visible().len(), rows.len());

        filtered.validator = Some("missing_references".to_owned());
        assert!(!filtered.visible().is_empty());
        assert!(
            filtered
                .visible()
                .iter()
                .all(|r| r.validator == "missing_references")
        );
        assert!(panels.problems.validators().windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn a_click_is_a_selection_event_and_nothing_else() {
        let mut panels = validated();
        let before = panels.problems.clone();
        panels.select("textures/gone.png");
        assert_eq!(panels.take_selected().as_deref(), Some("textures/gone.png"));
        assert_eq!(panels.take_selected(), None);
        assert_eq!(panels.problems, before);
    }

    #[test]
    fn rerun_repeats_the_scope() {
        let mut panels = AssetPanels::default();
        let scope = Scope::Assets(vec!["meshes/rock.mesh".to_owned()]);
        panels.validate(&set(), &ValidationFile::default(), scope.clone());
        assert_eq!(panels.problems.last_scope, Some(scope));
        let report = panels.problems.report.as_ref().expect("report");
        assert!(report.results.iter().all(|row| row.asset == "meshes/rock.mesh"));
    }

    #[test]
    fn the_graph_keeps_a_history_of_queries() {
        let set = set();
        let mut graph = ReferenceGraphState::default();
        assert!(!graph.can_back() && !graph.can_forward());
        graph.show(&set, root("meshes/rock.mesh")).expect("one");
        graph.recenter(&set, "textures/shared.png").expect("two");
        assert!(graph.can_back() && !graph.can_forward());
        assert_eq!(graph.query.roots, ["textures/shared.png"]);

        assert!(graph.step(&set, -1).expect("back"));
        assert_eq!(graph.query.roots, ["meshes/rock.mesh"]);
        assert!(graph.can_forward());
        assert!(!graph.step(&set, -1).expect("no earlier"));
        assert!(graph.step(&set, 1).expect("forward"));
        assert_eq!(graph.query.roots, ["textures/shared.png"]);

        // A new query after going back drops the forward history.
        graph.step(&set, -1).expect("back");
        graph.recenter(&set, "meshes/tree.mesh").expect("three");
        assert!(!graph.can_forward());
    }

    #[test]
    fn an_error_leaves_the_graph_as_it_was() {
        let set = set();
        let mut graph = ReferenceGraphState::default();
        graph.show(&set, root("meshes/rock.mesh")).expect("one");
        let before = graph.clone();
        let err = graph.show(&set, root("nope")).expect_err("unknown");
        assert_eq!(err.code(), "unknown_asset");
        assert_eq!(graph, before);
    }

    #[test]
    fn the_more_node_pages_a_column_and_wraps() {
        let mut assets = String::new();
        let mut uses = Vec::new();
        for n in 0..5 {
            uses.push(format!("\"t/{n}.png\""));
            assets += &format!("(path: \"t/{n}.png\", kind: texture, cooked_bytes: 1),");
        }
        let text = format!(
            "(format_version: 2, assets: [(path: \"s.scene\", kind: scene, references: [{}], cooked_bytes: 1), {assets}])",
            uses.join(",")
        );
        let set = AssetSet::from_ron(&text).expect("set");
        let mut graph = ReferenceGraphState::default();
        let mut query = root("s.scene");
        query.max_per_column = 2;
        graph.show(&set, query).expect("show");
        let first = graph.column(Side::Dependencies, 1).expect("column").clone();
        assert_eq!((first.nodes.len(), first.hidden), (2, 3));

        graph.more(&set, Side::Dependencies, 1).expect("more");
        let second = graph.column(Side::Dependencies, 1).expect("column").clone();
        assert_eq!(second.page, 1);
        assert_ne!(second.nodes, first.nodes);

        graph.more(&set, Side::Dependencies, 1).expect("more");
        graph.more(&set, Side::Dependencies, 1).expect("wraps");
        assert_eq!(graph.column(Side::Dependencies, 1).expect("column").page, 0);
    }

    #[test]
    fn the_type_filter_comes_from_types_present_and_toggles() {
        let set = set();
        let mut graph = ReferenceGraphState::default();
        graph.show(&set, root("scenes/main.scene")).expect("show");
        let present = graph.result.as_ref().expect("result").types_present.clone();
        assert!(present.contains(&AssetKind::Mesh));
        graph.toggle_kind(&set, AssetKind::Texture).expect("on");
        assert_eq!(graph.query.kinds, [AssetKind::Texture]);
        assert_eq!(graph.result.as_ref().expect("result").types_present, present);
        graph.toggle_kind(&set, AssetKind::Texture).expect("off");
        assert!(graph.query.kinds.is_empty());
    }

    /// AST-12: picking two nodes and asking for their shared references re-centers on both with
    /// the intersect combine, keeps only what both share, and clears the picks.
    #[test]
    fn graph_shared_keeps_only_common_references() {
        let set = set();
        let mut graph = ReferenceGraphState::default();
        graph.show(&set, root("scenes/main.scene")).expect("show");
        graph.toggle_pick("meshes/rock.mesh");
        graph.toggle_pick("meshes/tree.mesh");
        graph.toggle_pick("meshes/tree.mesh");
        assert_eq!(graph.picked, ["meshes/rock.mesh"]);
        graph.toggle_pick("meshes/tree.mesh");
        let picked = graph.picked.clone();
        graph.shared(&set, &picked).expect("shared");
        assert_eq!(graph.query.combine, Combine::Intersect);
        assert_eq!(graph.query.roots, picked);
        assert!(graph.picked.is_empty());
        assert_eq!(graph.side_nodes(Side::Dependencies), ["textures/shared.png"]);
        assert_eq!(graph.side_nodes(Side::Referrers), ["scenes/main.scene"]);
        assert!(graph.step(&set, -1).expect("back"), "shared is a history step");
        assert_eq!(graph.query.roots, ["scenes/main.scene"]);
    }

    /// AST-12: the copied text lists the shown nodes, one side alone or every list under a header.
    #[test]
    fn graph_copy_text_lists_shown_nodes() {
        let set = set();
        let mut graph = ReferenceGraphState::default();
        assert_eq!(graph.copy_text(None), "");
        let mut query = root("meshes/rock.mesh");
        query.referrer_depth = 1;
        query.dependency_depth = 1;
        graph.show(&set, query).expect("show");
        assert_eq!(graph.copy_text(Some(Side::Referrers)), "scenes/main.scene\n");
        assert_eq!(graph.copy_text(Some(Side::Dependencies)), "textures/shared.png\n");
        assert_eq!(
            graph.copy_text(None),
            "# roots\nmeshes/rock.mesh\n# referrers\nscenes/main.scene\n# dependencies\ntextures/shared.png\n"
        );
    }

    /// AST-12: with dimming on, the nodes the type filter hides stay in the graph and are listed
    /// as dimmed; turning it off drops them again. Neither is a history step.
    #[test]
    fn graph_dim_filtered_keeps_and_lists_hidden_nodes() {
        let set = set();
        let mut graph = ReferenceGraphState::default();
        let mut query = root("scenes/main.scene");
        query.dependency_depth = 2;
        query.kinds = vec![AssetKind::Texture];
        graph.show(&set, query).expect("show");
        assert!(
            !graph
                .side_nodes(Side::Dependencies)
                .contains(&"meshes/rock.mesh".to_owned())
        );

        graph.set_dim_filtered(&set, true).expect("dim on");
        let shown = graph.side_nodes(Side::Dependencies);
        assert!(shown.contains(&"meshes/rock.mesh".to_owned()), "{shown:?}");
        assert!(shown.contains(&"textures/shared.png".to_owned()), "{shown:?}");
        assert_eq!(graph.dimmed, ["meshes/rock.mesh", "meshes/tree.mesh"]);
        assert!(graph.is_dimmed("meshes/tree.mesh"));
        assert!(!graph.is_dimmed("textures/shared.png"));
        assert!(!graph.can_back(), "a view setting, not a history step");

        graph.set_dim_filtered(&set, false).expect("dim off");
        assert!(graph.dimmed.is_empty());
        assert!(
            !graph
                .side_nodes(Side::Dependencies)
                .contains(&"meshes/rock.mesh".to_owned())
        );
    }

    /// AST-12: a side's collection is named after the first root and numbered while taken.
    #[test]
    fn graph_side_collection_names_follow_the_root() {
        let root_dir = regia_test_utils::unique_temp_dir("graph_side_collection");
        let mut world = World::new();
        world.insert_resource(crate::agent_ext::EditorProject {
            root: Some(root_dir.clone()),
        });
        let set = set();
        let mut graph = ReferenceGraphState::default();
        graph.show(&set, root("meshes/rock.mesh")).expect("show");
        let (name, added) = collection_from_side(
            &mut world,
            &graph,
            Side::Referrers,
            None,
            CollectionScope::Personal,
        )
        .expect("collection");
        assert_eq!((name.as_str(), added), ("rock referrers", 1));
        let (again, _) = collection_from_side(
            &mut world,
            &graph,
            Side::Referrers,
            None,
            CollectionScope::Personal,
        )
        .expect("second");
        assert_eq!(again, "rock referrers 2");
        let library = world.resource::<ContentLibrary>();
        let (_, collection) = library.find("rock referrers", None).expect("stored");
        assert_eq!(collection.assets, ["assets/scenes/main.scene"]);
        assert_eq!(project_rel(&root_dir, "assets/x.png"), "assets/x.png");

        let mut empty = World::new();
        let err = collection_from_side(
            &mut empty,
            &graph,
            Side::Referrers,
            None,
            CollectionScope::Personal,
        )
        .expect_err("no project");
        assert_eq!(err.code, "collection_no_project");
    }

    #[test]
    fn the_graph_opens_the_size_map_of_its_roots() {
        let set = set();
        let mut panels = AssetPanels::default();
        panels.graph.show(&set, root("meshes/rock.mesh")).expect("show");
        panels.open_size_map(&set).expect("open");
        let map = panels.size_map.result.as_ref().expect("map");
        assert_eq!(map.total_bytes, 1100);
    }

    #[test]
    fn hover_reads_the_row_under_the_point() {
        let set = set();
        let mut state = SizeMapState::default();
        state
            .show(
                &set,
                SizeMapQuery {
                    roots: vec!["scenes/main.scene".to_owned()],
                    ..SizeMapQuery::default()
                },
            )
            .expect("show");
        state.layout(400.0, 300.0);
        assert_eq!(state.cells.len(), 4);
        let biggest = state.cells.iter().find(|c| c.index == 0).copied().expect("cell");
        let hover = state
            .hover(biggest.x + biggest.w / 2.0, biggest.y + biggest.h / 2.0)
            .expect("hover");
        assert_eq!(hover.name, "textures/shared.png");
        assert_eq!(hover.bytes, 1000);
        assert_eq!(hover.share_bp, (1000_u32 * 10_000) / 1310);
        assert_eq!(state.hover(-1.0, -1.0), None);
    }

    #[test]
    fn panels_never_touch_the_set() {
        let original = set();
        let working = original.clone();
        let mut panels = validated();
        panels
            .graph
            .show(&working, root("meshes/rock.mesh"))
            .expect("graph");
        panels.open_size_map(&working).expect("map");
        assert_eq!(working, original);
    }

    #[test]
    fn the_panels_draw_without_a_project() {
        let mut world = World::new();
        let mut panels = validated();
        panels
            .graph
            .show(&set(), root("scenes/main.scene"))
            .expect("graph");
        panels.open_size_map(&set()).expect("map");
        world.insert_resource(panels);
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            problems_panel(ui, &mut world);
            reference_graph_panel(ui, &mut world);
            size_map_panel(ui, &mut world);
        });
        output.textures_delta.clear();
        assert!(world.contains_resource::<AssetPanels>());
    }

    /// AST-12: the panel draws picked and dimmed nodes (and their node menus) without a project.
    #[test]
    fn graph_draws_picked_and_dimmed_nodes() {
        let mut world = World::new();
        let mut panels = AssetPanels::default();
        let mut query = root("scenes/main.scene");
        query.dependency_depth = 2;
        query.kinds = vec![AssetKind::Texture];
        panels.graph.show(&set(), query).expect("graph");
        panels.graph.set_dim_filtered(&set(), true).expect("dim");
        panels.graph.toggle_pick("meshes/rock.mesh");
        world.insert_resource(panels);
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            reference_graph_panel(ui, &mut world);
        });
        output.textures_delta.clear();
        let panels = world.resource::<AssetPanels>();
        assert_eq!(panels.graph.picked, ["meshes/rock.mesh"]);
        assert!(panels.graph.is_dimmed("meshes/rock.mesh"));
    }

    /// Re-centering after a shared-references query resets `combine` back to Union so later
    /// multi-root or folder queries do not stay stuck in Intersect mode.
    #[test]
    fn graph_recenter_resets_intersect_combine_after_shared() {
        let set = set();
        let mut graph = ReferenceGraphState::default();
        graph.show(&set, root("scenes/main.scene")).expect("show");
        graph
            .shared(&set, &["meshes/rock.mesh".into(), "meshes/tree.mesh".into()])
            .expect("shared");
        assert_eq!(graph.query.combine, Combine::Intersect);

        graph.recenter(&set, "meshes/rock.mesh").expect("recenter");
        assert_eq!(graph.query.combine, Combine::Union);
        assert!(!graph.query.folder_expanded);
    }

    /// Picking a node in the panel UI (Ctrl-click) is view state and works without a loaded
    /// asset registry, matching `editor.reference_graph_panel { action: "pick" }`.
    #[test]
    fn graph_ui_ctrl_click_pick_works_without_a_loaded_registry() {
        let mut world = World::new();
        let mut panels = AssetPanels::default();
        panels
            .graph
            .show(&set(), root("meshes/rock.mesh"))
            .expect("graph");
        world.insert_resource(panels);
        let ctx = egui::Context::default();
        let size = [900.0, 600.0];
        let mut draw = |ui: &mut egui::Ui| {
            egui::CentralPanel::default().show(ui, |ui| reference_graph_panel(ui, &mut world));
        };
        let update = crate::canvas_keys::test_input::frame(&ctx, size, vec![], &mut draw);
        let bounds = update
            .nodes
            .iter()
            .find_map(|(_, node)| {
                (node.label() == Some("meshes/rock.mesh"))
                    .then(|| node.bounds())
                    .flatten()
            })
            .expect("root node bounds");
        let pos = egui::pos2(
            (bounds.x0 + bounds.x1) as f32 * 0.5,
            (bounds.y0 + bounds.y1) as f32 * 0.5,
        );
        let cmd = egui::Modifiers::COMMAND;
        crate::canvas_keys::test_input::frame(
            &ctx,
            size,
            vec![egui::Event::ModifiersChanged(cmd), egui::Event::PointerMoved(pos)],
            &mut draw,
        );
        crate::canvas_keys::test_input::frame(
            &ctx,
            size,
            vec![
                egui::Event::ModifiersChanged(cmd),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: cmd,
                },
            ],
            &mut draw,
        );
        crate::canvas_keys::test_input::frame(
            &ctx,
            size,
            vec![
                egui::Event::ModifiersChanged(cmd),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: cmd,
                },
            ],
            &mut draw,
        );
        let panels = world.resource::<AssetPanels>();
        assert_eq!(panels.error, None);
        assert_eq!(panels.graph.picked, ["meshes/rock.mesh"]);
    }

    #[test]
    fn a_menu_action_without_a_registry_says_so() {
        let mut world = World::new();
        let toast = run_action(&mut world, AssetAction::ValidateProject);
        assert!(toast.contains("cook the project"), "{toast}");
    }

    #[test]
    fn bytes_read_in_the_right_unit() {
        assert_eq!(format_bytes(12), "12 B");
        assert_eq!(format_bytes(2048), "2.0 KB");
        assert_eq!(format_bytes(5 * 1024 * 1024), "5.0 MB");
    }

    fn finding(severity: Severity, validator: &str, asset: &str, text: &str) -> ProblemRow {
        ProblemRow {
            severity,
            code: format!("{validator}_code"),
            validator: validator.to_owned(),
            asset: asset.to_owned(),
            text: text.to_owned(),
            hint: None,
        }
    }

    fn grouped_state() -> ProblemsState {
        let guid = "67e55044-10b1-426f-9247-bb680e5fe0c8";
        ProblemsState {
            rows: vec![
                finding(Severity::Error, "missing_references", "a.level", "gone.png"),
                finding(Severity::Warning, "naming_rules", "B.png", "upper case"),
                finding(Severity::Warning, "naming_rules", "B.png", "upper case"),
                finding(Severity::Warning, "naming_rules", "B.png", "upper case"),
                finding(
                    Severity::Warning,
                    "missing_references",
                    "c.level",
                    &format!("entity {guid} has no mesh"),
                ),
                finding(Severity::Info, "naming_rules", "d.png", "long"),
            ],
            ..ProblemsState::default()
        }
    }

    /// P-154: identical consecutive findings show once with a count; grouping lists one header per
    /// source, worst source first; a closed group keeps only its header; Copy all follows the list.
    #[test]
    fn problems_group_by_source_and_collapse_duplicates() {
        let mut problems = grouped_state();
        let runs = problems.visible_runs();
        assert_eq!(runs.len(), 4);
        assert_eq!((runs[1].1, runs[1].2), (1, 3), "rows 1..=3 are one run of 3");
        problems.collapse_duplicates = false;
        assert_eq!(problems.visible_runs().len(), 6);
        problems.collapse_duplicates = true;

        problems.grouped = true;
        let items = problems.items();
        assert_eq!(items.len(), 2 + 4);
        assert!(
            matches!(
                items[0],
                ProblemItem::Header {
                    source: "missing_references",
                    rows: 2,
                    worst: Severity::Error,
                    open: true
                }
            ),
            "{items:?}"
        );
        assert!(matches!(
            items[3],
            ProblemItem::Header {
                source: "naming_rules",
                rows: 2,
                worst: Severity::Warning,
                ..
            }
        ));
        problems.toggle_group("missing_references");
        let items = problems.items();
        assert_eq!(items.len(), 1 + 1 + 2);
        assert_eq!(
            problems.copy_all_text(),
            "[missing_references] (2)\n[naming_rules] (2)\nwarning naming_rules_code B.png: upper case (×3)\ninfo naming_rules_code d.png: long"
        );
        // The severity filter applies before the grouping.
        problems.hidden_severities = vec![Severity::Info, Severity::Warning];
        assert_eq!(
            problems.items().len(),
            1,
            "only the closed missing_references header"
        );

        assert_eq!(problems.selected_text(), None);
        problems.selected_row = Some(4);
        assert!(
            problems
                .selected_text()
                .is_some_and(|t| t.starts_with("warning missing_references_code c.level"))
        );
        assert_eq!(
            problem_entities(&problems.rows[4]),
            ["67e55044-10b1-426f-9247-bb680e5fe0c8"]
        );
    }

    /// egui's second UI pass of a frame sees the same click; the
    /// Problems controls apply it once, so grouping, a severity and a group header stick.
    #[test]
    fn problems_toggles_apply_once_per_frame() {
        let mut problems = grouped_state();
        assert!(problems.apply_toggles(vec![ProblemToggle::Grouped(true)], 5));
        // The second pass reads `grouped: true` and its checkbox asks for false.
        assert!(!problems.apply_toggles(vec![ProblemToggle::Grouped(false)], 5));
        assert!(problems.grouped, "grouping sticks");
        assert!(problems.apply_toggles(
            vec![
                ProblemToggle::Group("naming_rules".into()),
                ProblemToggle::Severity(Severity::Info, false),
                ProblemToggle::CollapseDuplicates(false),
            ],
            6
        ));
        assert!(!problems.apply_toggles(vec![ProblemToggle::Group("naming_rules".into())], 6));
        assert!(
            problems.closed_groups.contains("naming_rules"),
            "the header stays collapsed"
        );
        assert!(problems.hidden_severities.contains(&Severity::Info));
        assert!(!problems.collapse_duplicates);
        assert!(
            !problems.apply_toggles(Vec::new(), 7),
            "nothing asked: nothing applied"
        );
        assert!(problems.apply_toggles(vec![ProblemToggle::Grouped(false)], 7));
        assert!(!problems.grouped);
    }

    /// Accessibility bar: Group by source and a group header work from the keyboard.
    #[test]
    fn problems_grouping_works_from_the_keyboard() {
        use crate::canvas_keys::test_input::{frame, key, tab_to};
        let mut world = World::new();
        world.insert_resource(AssetPanels {
            problems: grouped_state(),
            ..AssetPanels::default()
        });
        let ctx = egui::Context::default();
        let size = [1400.0, 700.0];
        let draw = |ui: &mut egui::Ui, world: &mut World| {
            egui::CentralPanel::default().show(ui, |ui| problems_panel(ui, world));
        };
        frame(&ctx, size, vec![], |ui| draw(ui, &mut world));
        tab_to(&ctx, size, "Group by source", false, 40, |ui| {
            draw(ui, &mut world)
        });
        frame(
            &ctx,
            size,
            vec![key(egui::Key::Space, egui::Modifiers::NONE)],
            |ui| draw(ui, &mut world),
        );
        assert!(world.resource::<AssetPanels>().problems.grouped);
        tab_to(&ctx, size, "▼ naming_rules (2)", false, 40, |ui| {
            draw(ui, &mut world)
        });
        frame(
            &ctx,
            size,
            vec![key(egui::Key::Enter, egui::Modifiers::NONE)],
            |ui| draw(ui, &mut world),
        );
        assert!(
            world
                .resource::<AssetPanels>()
                .problems
                .closed_groups
                .contains("naming_rules")
        );
        tab_to(&ctx, size, "Copy all", false, 40, |ui| draw(ui, &mut world));
    }

    /// KIM-021 consumer test: `AssetPanels` actions (`ReferenceGraph`, `SizeMap`, `AuditCsv`)
    /// share one per-revision [`AssetAuditIndexCache`] without rebuilding until the registry
    /// changes, and `dim_filtered` filters nodes through the indexed lookup.
    #[test]
    fn kib_editor_asset_budget_kim021_editor_panels_and_agent_reuse_revision_index() {
        use regia_asset::AssetId;
        use regia_asset::registry::{AssetRegistry, LoadedAssetRegistry, RegistryEntry};
        use regia_core::id::Guid;

        let id = |n: u128| AssetId(Guid::from_u128(n));
        let mut entries = Vec::new();
        let chain_len = 120u128;
        entries.push(RegistryEntry {
            id: id(1),
            path: "assets/scenes/root.scene.ron".into(),
            type_path: "regia_scene::Scene".into(),
            dependencies: vec![id(2)],
            tags: Default::default(),
            size: 10,
        });
        for i in 2..=chain_len {
            let deps = if i < chain_len {
                vec![id(i + 1)]
            } else {
                vec![id(2)]
            };
            entries.push(RegistryEntry {
                id: id(i),
                path: format!("assets/meshes/m{i:03}.mesh"),
                type_path: "regia_asset::CpuMesh".into(),
                dependencies: deps,
                tags: Default::default(),
                size: 5,
            });
        }

        let cache = regia_test_utils::unique_temp_dir("kib-editor-audit-cache");
        std::fs::create_dir_all(&cache).expect("mkdir");
        let reg_path = regia_asset::registry::cache_registry_path(&cache);
        AssetRegistry::from_entries(entries.clone())
            .write_to(&reg_path)
            .expect("write registry");
        let loaded = LoadedAssetRegistry::load(&cache, None)
            .expect("load")
            .expect("registry");

        let mut world = World::new();
        world.insert_resource(loaded);

        let toast1 = run_action(
            &mut world,
            AssetAction::ReferenceGraph("assets/scenes/root.scene.ron".into()),
        );
        assert!(toast1.contains("reference graph"), "{toast1}");
        assert_eq!(world.resource::<AssetAuditIndexCache>().builds(), 1);

        let toast2 = run_action(
            &mut world,
            AssetAction::SizeMap("assets/scenes/root.scene.ron".into()),
        );
        assert!(toast2.contains("size map"), "{toast2}");
        assert_eq!(
            world.resource::<AssetAuditIndexCache>().builds(),
            1,
            "size map reuses the cached revision index"
        );
        let panels = world.resource::<AssetPanels>();
        assert_eq!(
            panels.size_map.result.as_ref().map(|m| m.closure_assets),
            Some(chain_len as u64)
        );

        let _ = run_action(
            &mut world,
            AssetAction::AuditCsv("assets/scenes/root.scene.ron".into()),
        );
        assert_eq!(
            world.resource::<AssetAuditIndexCache>().builds(),
            1,
            "audit CSV reuses the cached revision index"
        );

        // Mutating the registry produces a new fingerprint and rebuilds the index once.
        entries.push(RegistryEntry {
            id: id(999),
            path: "assets/textures/extra.png".into(),
            type_path: "regia_asset::CpuTexture".into(),
            dependencies: Vec::new(),
            tags: Default::default(),
            size: 42,
        });
        entries[0].dependencies.push(id(999));
        AssetRegistry::from_entries(entries)
            .write_to(&reg_path)
            .expect("write updated registry");
        let loaded2 = LoadedAssetRegistry::load(&cache, None)
            .expect("load updated")
            .expect("registry updated");
        world.insert_resource(loaded2);
        let _ = run_action(
            &mut world,
            AssetAction::SizeMap("assets/scenes/root.scene.ron".into()),
        );
        assert_eq!(world.resource::<AssetAuditIndexCache>().builds(), 2);
        let panels = world.resource::<AssetPanels>();
        assert_eq!(
            panels.size_map.result.as_ref().map(|m| m.closure_assets),
            Some((chain_len + 1) as u64)
        );

        // Dim-filtered graph queries work through the indexed path.
        let set = registry_set(&world).expect("set");
        let mut graph = ReferenceGraphState::default();
        let mut query = GraphQuery {
            roots: vec!["assets/scenes/root.scene.ron".into()],
            dependency_depth: 2,
            kinds: vec![AssetKind::Texture],
            ..GraphQuery::default()
        };
        graph.show(&set, query.clone()).expect("filtered");
        graph.set_dim_filtered(&set, true).expect("dim on");
        assert!(graph.is_dimmed("assets/meshes/m002.mesh"));
        assert!(!graph.is_dimmed("assets/textures/extra.png"));
        query.kinds.clear();
        graph.show(&set, query).expect("unfiltered");
        assert!(graph.dimmed.is_empty());
        let _ = std::fs::remove_dir_all(&cache);
    }
}
