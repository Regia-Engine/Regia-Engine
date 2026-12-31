// SPDX-License-Identifier: MPL-2.0
//! Material analyzer (AST-22, ADR-13386): groups the project's preset materials
//! (`.material.ron`) by shared base and parameter set, to find materials that could become
//! instances of one material.
//!
//! Two materials share a **base** when they use the same shader (the standard surface or one
//! custom shader) and the same parent. They share a **parameter set** when the same inputs
//! exist: the same texture slots are filled, the same optional blocks are present (clearcoat,
//! anisotropy, hard surface and its detail, parallax and edge wear, transmission, thin film,
//! weather, subsurface), the same number of overlay layers, and the same render state (alpha
//! mode, culling, depth write, ORM packing). A group of two or more such materials lists its
//! members, the fields whose values differ between them (the parameters an instance would
//! override), and the members that are exact duplicates of each other (equal in every field
//! but the name).
//!
//! The scan reads every `.material.ron` under `assets/` on a worker thread with progress and
//! cancel ([`crate::editor_jobs::WorkerJob`]); the window lists the groups in a virtualized
//! list, and each member row opens that material. Analyzing reads files and edits nothing, so
//! it adds no undo entry. `editor.material_analyze` is the agent route
//! (`book/agents/material-analyzer-convert.md`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_asset::{AlphaMode, CullMode, MaterialAssetRon, MaterialShaderRef, TextureSlot};
use regia_ecs::prelude::*;
use serde::Serialize;
use serde_json::{Value, json};

use crate::editor_jobs::{WorkerContext, WorkerJob};
use crate::viewport_agent::Handler;

/// Materials one scan reads at most; past it the report says `truncated`.
pub const MAX_MATERIALS: usize = 20_000;
/// Largest material file the scan reads (bytes); a larger one is listed as unreadable.
pub const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;
/// Folders the scan does not enter (build output and version control).
const SKIP_DIRS: &[&str] = &["target", "dist", "build", ".git", ".regia"];

/// A group of materials with the same base and parameter set.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct MaterialGroup {
    /// The shared base: `standard` or `custom:<id>`, plus ` parent:<id>` when they share a parent.
    pub base: String,
    /// The shared parameter set: the filled texture slots, the present optional blocks and the
    /// render state, as stable keys (`base_color_map`, `clearcoat`, `alpha:mask`, …).
    pub parameter_set: Vec<String>,
    /// Members, project-relative (`assets/…`), sorted.
    pub members: Vec<String>,
    /// Fields whose values differ between members: what an instance of one shared material would
    /// override. Empty when every member is the same material.
    pub differing: Vec<String>,
    /// Members that are exact duplicates of each other (equal in every field but the name), as
    /// sets of two or more paths.
    pub duplicates: Vec<Vec<String>>,
}

/// A material file the scan could not read or parse.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct UnreadableMaterial {
    /// Project-relative path.
    pub path: String,
    /// Why.
    pub error: String,
}

/// The analyzer's report.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct AnalyzerReport {
    /// Materials read and parsed.
    pub scanned: usize,
    /// Materials in a group of two or more.
    pub grouped: usize,
    /// Groups of two or more, largest first.
    pub groups: Vec<MaterialGroup>,
    /// Files that did not read or parse.
    pub unreadable: Vec<UnreadableMaterial>,
    /// The scan stopped at [`MAX_MATERIALS`].
    pub truncated: bool,
}

fn base_key(material: &MaterialAssetRon) -> String {
    let mut key = match &material.shader {
        MaterialShaderRef::Standard => "standard".to_string(),
        MaterialShaderRef::Custom(id) => format!("custom:{id}"),
    };
    if let Some(parent) = &material.parent {
        key.push_str(&format!(" parent:{parent}"));
    }
    key
}

fn parameter_set(material: &MaterialAssetRon) -> Vec<String> {
    let mut set = Vec::new();
    let base = &material.base;
    for (name, slot) in [
        ("base_color_map", &base.base_color_map),
        ("normal_map", &base.normal_map),
        ("orm_map", &base.orm_map),
        ("emissive_map", &base.emissive_map),
    ] {
        if slot.is_some() {
            set.push(name.to_string());
        }
    }
    if !base.orm_packed {
        set.push("orm_unpacked".into());
    }
    if let Some(coat) = &material.clearcoat {
        set.push("clearcoat".into());
        if coat.normal_map.is_some() {
            set.push("clearcoat_normal_map".into());
        }
    }
    if material.anisotropy.is_some() {
        set.push("anisotropy".into());
    }
    if let Some(hs) = &material.hard_surface {
        set.push("hard_surface".into());
        for (name, present) in [
            ("detail", hs.detail.is_some()),
            ("parallax", hs.parallax.is_some()),
            ("edge_wear", hs.edge_wear.is_some()),
        ] {
            if present {
                set.push(name.into());
            }
        }
    }
    for (name, present) in [
        ("transmission", material.transmission.is_some()),
        ("thin_film", material.thin_film.is_some()),
        ("weathering", material.weathering.is_some()),
        ("bent_normal_map", material.bent_normal_map.is_some()),
        ("weather", material.weather.is_some()),
        ("subsurface", material.subsurface.is_some()),
        (
            "transmission_roughness",
            material.transmission_roughness.is_some(),
        ),
    ] {
        if present {
            set.push(name.into());
        }
    }
    if !material.layers.is_empty() {
        set.push(format!("layers:{}", material.layers.len()));
    }
    let state = &material.render_state;
    set.push(
        match state.alpha_mode {
            AlphaMode::Opaque => "alpha:opaque",
            AlphaMode::Mask => "alpha:mask",
            AlphaMode::Blend => "alpha:blend",
        }
        .into(),
    );
    if let Some(cull) = state.cull_mode {
        set.push(
            match cull {
                CullMode::None => "cull:none",
                CullMode::Front => "cull:front",
                CullMode::Back => "cull:back",
            }
            .into(),
        );
    }
    if let Some(depth_write) = state.depth_write {
        set.push(format!("depth_write:{depth_write}"));
    }
    set
}

fn slot_text(slot: Option<&TextureSlot>) -> String {
    match slot {
        None => String::new(),
        Some(TextureSlot::Path(path)) => format!("path:{path}"),
        Some(TextureSlot::Asset(id)) => format!("asset:{id}"),
    }
}

/// The values an instance could override, by field (every member of a group has the same list).
fn values(material: &MaterialAssetRon) -> [(&'static str, String); 21] {
    let base = &material.base;
    let state = &material.render_state;
    [
        ("base_color", format!("{:?}", base.base_color)),
        ("metallic", format!("{:?}", base.metallic)),
        ("roughness", format!("{:?}", base.roughness)),
        ("emissive", format!("{:?}", base.emissive)),
        ("emissive_strength", format!("{:?}", base.emissive_strength)),
        ("ior", format!("{:?}", base.ior)),
        ("base_color_map", slot_text(base.base_color_map.as_ref())),
        ("normal_map", slot_text(base.normal_map.as_ref())),
        ("orm_map", slot_text(base.orm_map.as_ref())),
        ("emissive_map", slot_text(base.emissive_map.as_ref())),
        ("alpha_cutoff", format!("{:?}", state.alpha_cutoff)),
        ("queue_offset", state.queue_offset.to_string()),
        ("clearcoat", format!("{:?}", material.clearcoat)),
        ("anisotropy", format!("{:?}", material.anisotropy)),
        ("hard_surface", format!("{:?}", material.hard_surface)),
        ("transmission", format!("{:?}", material.transmission)),
        ("thin_film", format!("{:?}", material.thin_film)),
        ("weathering", format!("{:?}", material.weathering)),
        ("bent_normal_map", slot_text(material.bent_normal_map.as_ref())),
        ("layers", format!("{:?}", material.layers)),
        (
            "weather_subsurface",
            format!(
                "{:?} {:?} {:?}",
                material.weather, material.subsurface, material.transmission_roughness
            ),
        ),
    ]
}

/// `material` with what does not define how it draws cleared (its name and format version), so
/// two exact duplicates compare equal.
fn identity(material: &MaterialAssetRon) -> MaterialAssetRon {
    let mut copy = material.clone();
    copy.name = None;
    copy.format_version = 0;
    copy
}

/// Groups `materials` (project-relative path, parsed material) by base and parameter set. Pure:
/// the scan and the tests call it.
#[must_use]
pub fn analyze(materials: &[(String, MaterialAssetRon)]) -> AnalyzerReport {
    let _span =
        tracing::info_span!(target: "regia_editor", "material_analyze", n = materials.len()).entered();
    let mut by_key: BTreeMap<(String, Vec<String>), Vec<usize>> = BTreeMap::new();
    for (i, (_, material)) in materials.iter().enumerate() {
        by_key
            .entry((base_key(material), parameter_set(material)))
            .or_default()
            .push(i);
    }
    let mut groups = Vec::new();
    for ((base, parameter_set), mut members) in by_key {
        if members.len() < 2 {
            continue;
        }
        members.sort_by(|a, b| materials[*a].0.cmp(&materials[*b].0));
        let rows: Vec<_> = members.iter().map(|&i| values(&materials[i].1)).collect();
        let differing = (0..rows[0].len())
            .filter(|&field| rows.iter().any(|row| row[field].1 != rows[0][field].1))
            .map(|field| rows[0][field].0.to_string())
            .collect();
        let mut sets: Vec<(MaterialAssetRon, Vec<String>)> = Vec::new();
        for &i in &members {
            let (path, material) = &materials[i];
            let id = identity(material);
            match sets.iter_mut().find(|(seen, _)| *seen == id) {
                Some((_, paths)) => paths.push(path.clone()),
                None => sets.push((id, vec![path.clone()])),
            }
        }
        let duplicates = sets
            .into_iter()
            .map(|(_, paths)| paths)
            .filter(|paths| paths.len() > 1)
            .collect();
        groups.push(MaterialGroup {
            base,
            parameter_set,
            members: members.iter().map(|&i| materials[i].0.clone()).collect(),
            differing,
            duplicates,
        });
    }
    groups.sort_by(|a, b| {
        b.members
            .len()
            .cmp(&a.members.len())
            .then_with(|| a.members.cmp(&b.members))
    });
    AnalyzerReport {
        scanned: materials.len(),
        grouped: groups.iter().map(|g| g.members.len()).sum(),
        groups,
        unreadable: Vec::new(),
        truncated: false,
    }
}

/// The `.material.ron` files under `root/assets`, project-relative and sorted. Symbolic links
/// are not followed. Answers `Err` when cancelled.
fn material_files(root: &Path, context: &WorkerContext) -> Result<(Vec<PathBuf>, bool), String> {
    let mut found = Vec::new();
    let assets = root.join("assets");
    if !std::fs::symlink_metadata(&assets).is_ok_and(|meta| meta.is_dir()) {
        return Ok((found, false));
    }
    let mut stack = vec![assets];
    let mut truncated = false;
    'walk: while let Some(dir) = stack.pop() {
        if context.cancelled() {
            return Err("Cancelled".into());
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let name = entry.file_name().to_string_lossy().to_string();
            if kind.is_dir() {
                if !name.starts_with('.') && !SKIP_DIRS.contains(&name.as_str()) {
                    stack.push(entry.path());
                }
            } else if kind.is_file() && name.ends_with(crate::material_convert::MATERIAL_SUFFIX) {
                if found.len() >= MAX_MATERIALS {
                    truncated = true;
                    break 'walk;
                }
                found.push(entry.path());
            }
        }
        context.progress(
            None,
            &tr!(
                "ed-material-analyzer-finding",
                "Finding materials ({ $n })",
                n = found.len()
            ),
        );
    }
    found.sort();
    Ok((found, truncated))
}

fn relative(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

/// Reads and groups every `.material.ron` under `root/assets` (the worker's task).
///
/// # Errors
///
/// `Cancelled` when the job was cancelled.
pub fn scan_project(root: &Path, context: &WorkerContext) -> Result<AnalyzerReport, String> {
    let (files, truncated) = material_files(root, context)?;
    let mut materials = Vec::with_capacity(files.len());
    let mut unreadable = Vec::new();
    let total = files.len().max(1) as f64;
    for (i, path) in files.iter().enumerate() {
        if context.cancelled() {
            return Err("Cancelled".into());
        }
        if i.is_multiple_of(64) {
            context.progress(
                Some(i as f64 / total),
                &tr!(
                    "ed-material-analyzer-reading",
                    "Reading materials ({ $i }/{ $n })",
                    i = i,
                    n = files.len()
                ),
            );
        }
        let rel = relative(root, path);
        let read = std::fs::metadata(path)
            .map_err(|e| e.to_string())
            .and_then(|meta| {
                if meta.len() > MAX_FILE_BYTES {
                    Err(format!("larger than {MAX_FILE_BYTES} bytes"))
                } else {
                    std::fs::read(path).map_err(|e| e.to_string())
                }
            })
            .and_then(|bytes| MaterialAssetRon::from_ron(&bytes).map_err(|e| e.to_string()));
        match read {
            Ok(material) => materials.push((rel, material)),
            Err(error) => unreadable.push(UnreadableMaterial { path: rel, error }),
        }
    }
    let mut report = analyze(&materials);
    report.unreadable = unreadable;
    report.truncated = truncated;
    Ok(report)
}

/// One line of the window's virtualized list.
#[derive(Clone, Debug, PartialEq)]
enum Row {
    /// A group's heading.
    Group(usize),
    /// A group's differing fields.
    Differs(usize),
    /// A member: group, member index.
    Member(usize, usize),
    /// An unreadable file.
    Unreadable(usize),
}

fn rows_of(report: &AnalyzerReport) -> Vec<Row> {
    let mut rows = Vec::new();
    for (g, group) in report.groups.iter().enumerate() {
        rows.push(Row::Group(g));
        rows.push(Row::Differs(g));
        rows.extend((0..group.members.len()).map(|m| Row::Member(g, m)));
    }
    rows.extend((0..report.unreadable.len()).map(Row::Unreadable));
    rows
}

/// The material analyzer window and its background scan.
#[derive(Resource, Default)]
pub struct MaterialAnalyzerPanel {
    /// Whether the window is visible.
    pub open: bool,
    /// The latest completed report.
    pub report: Option<AnalyzerReport>,
    /// The report flattened into list rows (built once per report).
    rows: Vec<Row>,
    job: Option<WorkerJob<Result<AnalyzerReport, String>>>,
    /// The project the report belongs to.
    project: Option<PathBuf>,
    error: Option<String>,
    progress: Option<(Option<f32>, String)>,
}

impl Drop for MaterialAnalyzerPanel {
    fn drop(&mut self) {
        if let Some(job) = &mut self.job {
            job.cancel();
            job.wait();
        }
    }
}

impl MaterialAnalyzerPanel {
    /// Waits for the running scan to return, for headless callers and deterministic tests. Poll
    /// [`tick`] (or the agent method) afterwards to publish the result.
    pub fn wait(&mut self) {
        if let Some(job) = &mut self.job {
            job.wait();
        }
    }

    /// Whether a scan is running.
    #[must_use]
    pub fn running(&self) -> bool {
        self.job.is_some()
    }

    fn state(&self) -> &'static str {
        if self.job.is_some() {
            "running"
        } else if self.error.is_some() {
            "failed"
        } else if self.report.is_some() {
            "done"
        } else {
            "idle"
        }
    }
}

fn err(code: &str, message: impl Into<String>) -> RpcError {
    RpcError::new(INVALID_PARAMS, code, message, "")
}

/// Starts a scan of the open project.
///
/// # Errors
///
/// `material_analyze_no_project`, `material_analyze_busy`, `material_analyze_failed` (the
/// worker did not start).
pub fn start(world: &mut World) -> Result<String, RpcError> {
    let root = crate::mesh_source::project_root(world)
        .ok_or_else(|| err("material_analyze_no_project", "Open a project first"))?;
    if world
        .get_resource::<MaterialAnalyzerPanel>()
        .is_some_and(MaterialAnalyzerPanel::running)
    {
        return Err(err("material_analyze_busy", "The material analyzer is running"));
    }
    let scan_root = root.clone();
    let job = WorkerJob::spawn(
        world,
        "material_analyze",
        "material_analyze",
        tr!("ed-material-analyzer-working", "Analyzing materials"),
        "material-analyze",
        move |context| scan_project(&scan_root, &context),
    )
    .map_err(|e| err("material_analyze_failed", e))?;
    let id = job.id.clone();
    let mut panel = world.get_resource_or_insert_with(MaterialAnalyzerPanel::default);
    panel.job = Some(job);
    panel.project = Some(root);
    panel.error = None;
    panel.progress = None;
    Ok(id)
}

/// Shows the window, starting a scan when there is no report yet.
pub fn open_window(world: &mut World) {
    let mut panel = world.get_resource_or_insert_with(MaterialAnalyzerPanel::default);
    panel.open = true;
    let idle = panel.report.is_none() && !panel.running();
    if idle && let Err(e) = start(world) {
        world.resource_mut::<MaterialAnalyzerPanel>().error = Some(e.message);
    }
}

/// Applies a finished scan and follows the running one's progress. Bounded work: one poll of the
/// worker, no file access.
#[tracing::instrument(target = "regia_editor", skip_all, name = "material_analyzer_tick")]
pub fn tick(world: &mut World) {
    let Some(mut panel) = world.remove_resource::<MaterialAnalyzerPanel>() else {
        return;
    };
    let root = crate::mesh_source::project_root(world);
    if panel.project.is_some() && panel.project != root {
        // Another project: the report and a running scan belong to the old one.
        if let Some(job) = &panel.job {
            job.cancel();
        }
        panel.report = None;
        panel.rows.clear();
        panel.error = None;
        panel.project = root;
    }
    if let Some(mut job) = panel.job.take() {
        if let Some(outcome) = job.take() {
            let cancelled = job.context().cancelled();
            match outcome.and_then(|r| r) {
                Ok(report) if !cancelled => {
                    job.end(world, Ok((json!(&report), false)));
                    panel.rows = rows_of(&report);
                    panel.report = Some(report);
                }
                other => {
                    let message = other.err().unwrap_or_else(|| "Cancelled".into());
                    if cancelled {
                        job.end(world, Ok((json!({ "cancelled": true }), true)));
                    } else {
                        job.end(world, Err(("material_analyze_failed", message.clone())));
                    }
                    panel.error = Some(message);
                }
            }
            panel.progress = None;
        } else {
            let fraction = job.context().fraction();
            job.sync_row(
                world,
                &tr!("ed-material-analyzer-working", "Analyzing materials"),
                fraction,
            );
            panel.progress = Some((fraction, job.context().message()));
            panel.job = Some(job);
        }
    }
    world.insert_resource(panel);
}

/// What the window asked for this frame.
enum WindowAction {
    Run,
    Open(String),
}

fn group_heading(group: &MaterialGroup) -> String {
    tr!(
        "ed-material-analyzer-group",
        "{ $n } materials · { $base } · { $set }",
        n = group.members.len(),
        base = group.base,
        set = group.parameter_set.join(", ")
    )
}

fn group_differs(group: &MaterialGroup) -> String {
    if group.differing.is_empty() {
        tr!(
            "ed-material-analyzer-identical",
            "Every member draws the same: keep one and point the rest at it"
        )
    } else {
        tr!(
            "ed-material-analyzer-differs",
            "Instance parameters: { $fields }",
            fields = group.differing.join(", ")
        )
    }
}

fn draw(ui: &mut egui::Ui, panel: &MaterialAnalyzerPanel) -> Option<WindowAction> {
    let mut action = None;
    ui.horizontal(|ui| {
        if crate::agent_parity::action_enabled(
            ui,
            !panel.running(),
            &crate::agent_parity::MATERIAL_ANALYZER_RUN,
            None,
        )
        .clicked()
        {
            action = Some(WindowAction::Run);
        }
        if panel.running() {
            crate::brand_motion::working(ui, "material_analyzer", None);
            if let Some((_, message)) = &panel.progress {
                ui.weak(message);
            }
        }
    });
    if let Some(error) = &panel.error {
        ui.colored_label(ui.visuals().error_fg_color, error);
    }
    let Some(report) = &panel.report else {
        if !panel.running() {
            ui.label(tr!(
                "ed-material-analyzer-run-to-see",
                "Analyze to group the project's materials."
            ));
        }
        return action;
    };
    ui.label(tr!(
        "ed-material-analyzer-summary",
        "{ $scanned } materials read; { $grouped } in { $groups } groups that could share one material",
        scanned = report.scanned,
        grouped = report.grouped,
        groups = report.groups.len()
    ));
    if report.truncated {
        ui.weak(tr!(
            "ed-material-analyzer-truncated",
            "Stopped at { $max } materials.",
            max = MAX_MATERIALS
        ));
    }
    if panel.rows.is_empty() {
        ui.label(tr!(
            "ed-material-analyzer-no-groups",
            "No two materials share a base and parameter set."
        ));
        return action;
    }
    let row_height = ui.spacing().interact_size.y;
    let duplicate_text = tr!("ed-material-analyzer-duplicate", "exact duplicate");
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show_rows(ui, row_height, panel.rows.len(), |ui, range| {
            for row in &panel.rows[range] {
                match *row {
                    Row::Group(g) => {
                        if let Some(group) = report.groups.get(g) {
                            ui.strong(group_heading(group));
                        }
                    }
                    Row::Differs(g) => {
                        if let Some(group) = report.groups.get(g) {
                            ui.weak(group_differs(group));
                        }
                    }
                    Row::Member(g, m) => {
                        let Some(path) = report.groups.get(g).and_then(|group| group.members.get(m)) else {
                            continue;
                        };
                        ui.horizontal(|ui| {
                            ui.add_space(ui.spacing().indent);
                            if crate::agent_parity::action_button_text(
                                ui,
                                &crate::agent_parity::MATERIAL_ANALYZER_OPEN_MEMBER,
                                path.as_str(),
                            )
                            .clicked()
                            {
                                action = Some(WindowAction::Open(path.clone()));
                            }
                            let duplicate = report.groups[g].duplicates.iter().any(|set| set.contains(path));
                            if duplicate {
                                ui.weak(&duplicate_text);
                            }
                        });
                    }
                    Row::Unreadable(u) => {
                        if let Some(bad) = report.unreadable.get(u) {
                            ui.colored_label(
                                ui.visuals().warn_fg_color,
                                tr!(
                                    "ed-material-analyzer-unreadable",
                                    "{ $path }: { $error }",
                                    path = bad.path,
                                    error = bad.error
                                ),
                            );
                        }
                    }
                }
            }
        });
    action
}

/// Draws the material analyzer window (when open) with keyboard-reachable buttons, theme colors
/// and spacing that follow `ui_scale`, and a virtualized list.
#[tracing::instrument(target = "regia_editor", skip_all, name = "material_analyzer_window")]
pub fn show(ctx: &egui::Context, world: &mut World) {
    tick(world);
    let Some(mut panel) = world.remove_resource::<MaterialAnalyzerPanel>() else {
        return;
    };
    if !panel.open {
        world.insert_resource(panel);
        return;
    }
    let mut open = panel.open;
    let mut action = None;
    egui::Window::new(tr!("ed-material-analyzer-title", "Material analyzer"))
        .open(&mut open)
        .show(ctx, |ui| {
            action = draw(ui, &panel);
        });
    panel.open = open;
    world.insert_resource(panel);
    match action {
        Some(WindowAction::Run) => {
            if let Err(e) = start(world) {
                world.resource_mut::<MaterialAnalyzerPanel>().error = Some(e.message);
            }
        }
        Some(WindowAction::Open(path)) => {
            if let Err(e) = crate::asset_open::open(world, &path) {
                world.resource_mut::<MaterialAnalyzerPanel>().error = Some(e.message);
            }
        }
        None => {}
    }
}

/// `editor.material_analyze { op?, path?, open? }`.
fn material_analyze(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    world.get_resource_or_insert_with(MaterialAnalyzerPanel::default);
    tick(world);
    if let Some(open) = params.get("open").filter(|v| !v.is_null()) {
        world.resource_mut::<MaterialAnalyzerPanel>().open = open
            .as_bool()
            .ok_or_else(|| err("material_analyze_bad_params", "open must be a boolean"))?;
    }
    let op = match params.get("op") {
        None | Some(Value::Null) => "status",
        Some(Value::String(op)) => op.as_str(),
        Some(_) => return Err(err("material_analyze_bad_params", "op must be a string")),
    };
    let mut opened = Value::Null;
    match op {
        "status" => {}
        "run" => {
            start(world)?;
        }
        "open" => {
            let path = params.get("path").and_then(Value::as_str).ok_or_else(|| {
                err(
                    "material_analyze_bad_params",
                    "open needs `path`, a member of a group",
                )
            })?;
            let rel = crate::asset_open::project_relative(path);
            let listed = world
                .resource::<MaterialAnalyzerPanel>()
                .report
                .as_ref()
                .is_some_and(|r| r.groups.iter().any(|g| g.members.contains(&rel)));
            if !listed {
                return Err(err(
                    "material_analyze_not_listed",
                    format!("{rel} is not a member of a group in the last report"),
                ));
            }
            opened = crate::asset_open::open(world, &rel)?.to_json();
        }
        other => {
            return Err(err(
                "material_analyze_bad_params",
                format!("op is status, run or open (got {other})"),
            ));
        }
    }
    let panel = world.resource::<MaterialAnalyzerPanel>();
    Ok(json!({
        "state": panel.state(),
        "job": panel.job.as_ref().map(|j| &j.id),
        "progress": panel.progress.as_ref().map(|(f, m)| json!({ "fraction": f, "message": m })),
        "report": panel.report,
        "error": panel.error,
        "open": panel.open,
        "opened": opened,
    }))
}

/// The analyzer's agent method.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.material_analyze",
            tool: "material_analyze",
            description: "Group the project's .material.ron files by shared base (shader and parent) and parameter set (filled texture slots, optional blocks, render state) to find materials that could become instances of one material. op run scans assets/ on a worker (poll status, or agent.job_status with job); each group lists members, the differing fields (instance parameters) and exact duplicates; op open opens a listed member. Errors: material_analyze_no_project, material_analyze_busy, material_analyze_failed, material_analyze_bad_params, material_analyze_not_listed.",
            params: &[
                ParamSchema {
                    name: "op",
                    kind: "string",
                    required: false,
                    description: "status (default), run, or open.",
                },
                ParamSchema {
                    name: "path",
                    kind: "string",
                    required: false,
                    description: "For open: a member path from the report (assets/…).",
                },
                ParamSchema {
                    name: "open",
                    kind: "boolean",
                    required: false,
                    description: "Show or hide the material analyzer window.",
                },
            ],
            result: "{ state: idle|running|done|failed, job, progress, report: { scanned, grouped, groups: [{ base, parameter_set, members, differing, duplicates }], unreadable, truncated }, error, open, opened }",
            mutating: false,
            permission: Permission::Read,
        },
        material_analyze as Handler,
    )]
}

#[cfg(test)]
mod tests;
