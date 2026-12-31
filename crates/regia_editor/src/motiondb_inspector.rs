// SPDX-License-Identifier: MPL-2.0
//! The Motion database inspector (`docs/specs/52-motion-matching.md` § 6, ADR-7235): a
//! `.motiondb.ron` source file opened from the project's `assets/`, shown as a schema form, the clip
//! entries with their tag chips, a span timeline per entry (add `unindexed`, `pass_through` and
//! `landing_bias` ranges by dragging), the source checks the build would refuse or warn about, and
//! size stats; plus, when a character in the world uses the database, the built frame count, the
//! k-d tree and the build warnings (from [`crate::mm_panel::database_view`]).
//!
//! It is a section of the Motion Matching panel. Edits change the document in memory (`dirty`);
//! `save` writes it back atomically at the current format version. Agent surface:
//! `editor.motiondb_inspect` and `editor.motiondb_edit` (`book/agents/motion-matching.md`).

use std::path::Path;

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_animation::motion_matching::{
    EntrySource, MotionDatabaseSource, MotionMatching, SpanKindSource, SpanSource,
};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::atomic_write::{CheckedSaveError, DiskBase, save_checked};
use crate::data_panels::{PanelError, confined};
use crate::viewport_agent::Handler;

const HINT: &str = "see book/agents/motion-matching.md";
const PREFIX: &str = "motiondb";
const SUFFIXES: &[&str] = &[".motiondb.ron"];
/// The landing bias range the build accepts (spec 52 § 4).
const BIAS_LIMIT: f32 = 100.0;
/// The most tags a database has (one bit each).
const MAX_TAGS: usize = 32;

fn err(code: &str, message: impl Into<String>) -> PanelError {
    PanelError::new(&format!("{PREFIX}_{code}"), message)
}

/// The span kinds the timeline adds by dragging.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DragKind {
    /// Not indexed.
    #[default]
    Unindexed,
    /// Played through, never a jump target.
    PassThrough,
    /// A landing bias (default value -0.5, a preferred landing).
    LandingBias,
}

impl DragKind {
    /// Every kind, in toolbar order.
    pub const ALL: [Self; 3] = [Self::Unindexed, Self::PassThrough, Self::LandingBias];

    /// `unindexed`, `pass_through` or `landing_bias`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Unindexed => "unindexed",
            Self::PassThrough => "pass_through",
            Self::LandingBias => "landing_bias",
        }
    }

    /// The kind called `name`.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.name() == name)
    }
}

/// The name and value of a source span kind.
fn kind_parts(kind: &SpanKindSource) -> (&'static str, Value) {
    match kind {
        SpanKindSource::PassThrough => ("pass_through", Value::Null),
        SpanKindSource::Unindexed => ("unindexed", Value::Null),
        SpanKindSource::LandingBias(bias) => ("landing_bias", json!(bias)),
        SpanKindSource::Tag(tags) => ("tag", json!(tags)),
    }
}

/// One source check finding.
#[derive(Debug, Clone, PartialEq)]
pub struct SourceIssue {
    /// Stable code: `motiondb_bad_span`, `motiondb_unknown_tag`, `motiondb_bad_trim`,
    /// `motiondb_too_many_tags`, `motiondb_no_mirror_table` or `motiondb_overlapping_spans`.
    pub code: &'static str,
    /// The entry, when the finding belongs to one.
    pub entry: Option<usize>,
    /// What is wrong.
    pub message: String,
    /// `error` (the build refuses it) or `warning`.
    pub severity: &'static str,
}

/// The checks the inspector runs on a source before any build (the build reports the rest).
#[must_use]
pub fn check_source(source: &MotionDatabaseSource) -> Vec<SourceIssue> {
    let mut out = Vec::new();
    let mut issue = |code, entry, severity, message: String| {
        out.push(SourceIssue {
            code,
            entry,
            message,
            severity,
        });
    };
    if source.tags.len() > MAX_TAGS {
        issue(
            "motiondb_too_many_tags",
            None,
            "error",
            format!("{} tags; a database has at most {MAX_TAGS}", source.tags.len()),
        );
    }
    let known = |tag: &String| source.tags.contains(tag);
    for (index, entry) in source.entries.iter().enumerate() {
        for tag in entry.tags.iter().filter(|t| !known(t)) {
            issue(
                "motiondb_unknown_tag",
                Some(index),
                "error",
                format!("tag `{tag}` is not in the database's tag list"),
            );
        }
        if entry.mirrored && source.mirror_pairs.is_empty() {
            issue(
                "motiondb_no_mirror_table",
                Some(index),
                "error",
                "a mirrored entry needs mirror_pairs".to_owned(),
            );
        }
        if !(entry.trim.0.is_finite() && entry.trim.1.is_finite()) || entry.trim.0 < 0.0 || entry.trim.1 < 0.0
        {
            issue(
                "motiondb_bad_trim",
                Some(index),
                "error",
                format!("trim {:?} must be two finite, non-negative seconds", entry.trim),
            );
        }
        for (s, span) in entry.spans.iter().enumerate() {
            let (start, end) = span.range;
            if !(start.is_finite() && end.is_finite()) || start < 0.0 || end <= start {
                issue(
                    "motiondb_bad_span",
                    Some(index),
                    "error",
                    format!("span {s}: range ({start}, {end}) must be finite with 0 <= start < end"),
                );
            }
            match &span.kind {
                SpanKindSource::LandingBias(bias) if !bias.is_finite() || bias.abs() > BIAS_LIMIT => issue(
                    "motiondb_bad_span",
                    Some(index),
                    "error",
                    format!("span {s}: landing bias {bias} is outside [-{BIAS_LIMIT}, {BIAS_LIMIT}]"),
                ),
                SpanKindSource::Tag(tags) => {
                    for tag in tags.iter().filter(|t| !known(t)) {
                        issue(
                            "motiondb_unknown_tag",
                            Some(index),
                            "error",
                            format!("span {s}: tag `{tag}` is not in the database's tag list"),
                        );
                    }
                }
                _ => {}
            }
        }
        for (a, first) in entry.spans.iter().enumerate() {
            for second in entry.spans.iter().skip(a + 1) {
                let same = std::mem::discriminant(&first.kind) == std::mem::discriminant(&second.kind);
                if same && first.range.0 < second.range.1 && second.range.0 < first.range.1 {
                    issue(
                        "motiondb_overlapping_spans",
                        Some(index),
                        "warning",
                        format!(
                            "two {} spans overlap: {:?} and {:?}",
                            kind_parts(&first.kind).0,
                            first.range,
                            second.range
                        ),
                    );
                }
            }
        }
    }
    out
}

/// The open document.
#[derive(Debug, Clone, PartialEq)]
pub struct MotionDbDoc {
    /// Path under `assets/`.
    pub path: String,
    /// The source.
    pub source: MotionDatabaseSource,
    /// Edited since it was opened or saved.
    pub dirty: bool,
    /// The file as it was opened or last saved.
    disk: DiskBase,
}

/// The inspector's state (an edit-world resource).
#[derive(Resource, Debug, Clone, Default, PartialEq)]
pub struct MotionDbInspector {
    /// The open document.
    pub doc: Option<MotionDbDoc>,
    /// The span kind the timeline adds by dragging.
    pub drag_kind: DragKind,
    /// The last failed operation.
    pub error: Option<PanelError>,
    /// The path field of the panel.
    pub path_field: String,
}

impl MotionDbInspector {
    /// Opens `path` (relative to the project's `assets/`); an open document is replaced.
    ///
    /// # Errors
    /// `motiondb_no_project`, `motiondb_bad_path`, `motiondb_file_not_found` or `motiondb_bad_source`.
    pub fn open(&mut self, project: Option<&Path>, path: &str) -> Result<(), PanelError> {
        let root = project
            .map(|p| p.join("assets"))
            .ok_or_else(|| err("no_project", "open a project first"))?;
        let file = confined(&root, path, SUFFIXES, PREFIX)?;
        let text =
            std::fs::read_to_string(&file).map_err(|e| err("file_not_found", format!("{path}: {e}")))?;
        let source =
            MotionDatabaseSource::from_ron_str(&text).map_err(|e| err("bad_source", e.to_string()))?;
        self.doc = Some(MotionDbDoc {
            path: path.to_owned(),
            source,
            dirty: false,
            disk: DiskBase::new(&file, text.into_bytes()),
        });
        self.path_field = path.to_owned();
        Ok(())
    }

    /// Writes the document back atomically at the current format version.
    ///
    /// # Errors
    /// `motiondb_no_document`, `motiondb_no_project`, `motiondb_bad_source`, `motiondb_io_failed`, or
    /// `motiondb_disk_changed` when the file changed on disk since it was opened or saved.
    pub fn save(&mut self, project: Option<&Path>) -> Result<String, PanelError> {
        self.save_with(project, false)
    }

    /// [`Self::save`]; with `overwrite` ("keep mine") a file that changed on disk is replaced too.
    ///
    /// # Errors
    /// As [`Self::save`], without `motiondb_disk_changed` when `overwrite` is set.
    pub fn save_with(&mut self, project: Option<&Path>, overwrite: bool) -> Result<String, PanelError> {
        let doc = self
            .doc
            .as_mut()
            .ok_or_else(|| err("no_document", "open a .motiondb.ron first"))?;
        let root = project
            .map(|p| p.join("assets"))
            .ok_or_else(|| err("no_project", "open a project first"))?;
        let file = confined(&root, &doc.path, SUFFIXES, PREFIX)?;
        let text = doc
            .source
            .to_ron_string()
            .map_err(|e| err("bad_source", e.to_string()))?;
        let saved = save_checked(&file, Some(&doc.disk), Some(text.as_bytes()), overwrite).map_err(|e| {
            let code = match e {
                CheckedSaveError::Conflict { .. } => e.code(),
                _ => "io_failed",
            };
            err(code, e.to_string())
        })?;
        doc.disk = saved.base;
        doc.dirty = false;
        Ok(doc.path.clone())
    }

    fn entry_mut(&mut self, entry: usize) -> Result<&mut EntrySource, PanelError> {
        let doc = self
            .doc
            .as_mut()
            .ok_or_else(|| err("no_document", "open a .motiondb.ron first"))?;
        let count = doc.source.entries.len();
        doc.source
            .entries
            .get_mut(entry)
            .ok_or_else(|| err("bad_entry", format!("entry {entry} of {count}")))
    }

    fn mark_edited(&mut self) {
        if let Some(doc) = self.doc.as_mut() {
            doc.dirty = true;
        }
    }

    /// Adds a `kind` span over `[start, end)` clip seconds to `entry` (`bias` for a landing bias,
    /// default -0.5). Spans stay sorted by start.
    ///
    /// # Errors
    /// `motiondb_no_document`, `motiondb_bad_entry` or `motiondb_bad_span`.
    pub fn add_span(
        &mut self,
        entry: usize,
        kind: DragKind,
        range: (f32, f32),
        bias: Option<f32>,
    ) -> Result<(), PanelError> {
        let (start, end) = (range.0.min(range.1), range.0.max(range.1));
        if !(start.is_finite() && end.is_finite()) || start < 0.0 || end <= start {
            return Err(err(
                "bad_span",
                format!(
                    "range ({}, {}) must be finite with 0 <= start < end",
                    range.0, range.1
                ),
            ));
        }
        let kind = match kind {
            DragKind::Unindexed => SpanKindSource::Unindexed,
            DragKind::PassThrough => SpanKindSource::PassThrough,
            DragKind::LandingBias => {
                let bias = bias.unwrap_or(-0.5);
                if !bias.is_finite() || bias.abs() > BIAS_LIMIT {
                    return Err(err(
                        "bad_span",
                        format!("landing bias {bias} is outside [-{BIAS_LIMIT}, {BIAS_LIMIT}]"),
                    ));
                }
                SpanKindSource::LandingBias(bias)
            }
        };
        let entry = self.entry_mut(entry)?;
        entry.spans.push(SpanSource {
            kind,
            range: (start, end),
        });
        entry.spans.sort_by(|a, b| a.range.0.total_cmp(&b.range.0));
        self.mark_edited();
        Ok(())
    }

    /// Removes span `index` of `entry`.
    ///
    /// # Errors
    /// `motiondb_no_document`, `motiondb_bad_entry` or `motiondb_bad_span`.
    pub fn remove_span(&mut self, entry: usize, index: usize) -> Result<(), PanelError> {
        let entry = self.entry_mut(entry)?;
        if index >= entry.spans.len() {
            return Err(err("bad_span", format!("span {index} of {}", entry.spans.len())));
        }
        entry.spans.remove(index);
        self.mark_edited();
        Ok(())
    }

    /// Sets the tag chips of `entry` (each must be in the database's tag list).
    ///
    /// # Errors
    /// `motiondb_no_document`, `motiondb_bad_entry` or `motiondb_unknown_tag`.
    pub fn set_tags(&mut self, entry: usize, tags: Vec<String>) -> Result<(), PanelError> {
        let known = self
            .doc
            .as_ref()
            .map(|d| d.source.tags.clone())
            .unwrap_or_default();
        if let Some(tag) = tags.iter().find(|t| !known.contains(t)) {
            return Err(err(
                "unknown_tag",
                format!("tag `{tag}` is not in the database's tag list"),
            ));
        }
        let mut tags = tags;
        tags.dedup();
        self.entry_mut(entry)?.tags = tags;
        self.mark_edited();
        Ok(())
    }

    /// The inspector as the agent reads it. `world` supplies the built database of a character
    /// that uses the open file.
    #[must_use]
    pub fn json(&self, world: &World) -> Value {
        let Some(doc) = &self.doc else {
            return json!({
                "path": null,
                "drag_kind": self.drag_kind.name(),
                "error": self.error.as_ref().map(|e| json!({ "code": e.code, "message": e.message })),
            });
        };
        let source = &doc.source;
        let entries: Vec<Value> = source
            .entries
            .iter()
            .enumerate()
            .map(|(index, e)| {
                json!({
                    "index": index,
                    "clip": e.clip,
                    "looping": e.looping,
                    "mirrored": e.mirrored,
                    "distance_matched": e.distance_matched,
                    "trim": [e.trim.0, e.trim.1],
                    "tags": e.tags,
                    "spans": e.spans.iter().map(|s| {
                        let (kind, value) = kind_parts(&s.kind);
                        json!({ "kind": kind, "value": value, "range": [s.range.0, s.range.1] })
                    }).collect::<Vec<_>>(),
                })
            })
            .collect();
        let issues = check_source(source);
        let spans_of = |name: &str| {
            source
                .entries
                .iter()
                .flat_map(|e| &e.spans)
                .filter(|s| kind_parts(&s.kind).0 == name)
                .count()
        };
        let built = built_view(world, &doc.path);
        json!({
            "path": doc.path,
            "dirty": doc.dirty,
            "format_version": source.format_version,
            "skeleton": source.skeleton,
            "schema": serde_json::to_value(&source.schema).unwrap_or(Value::Null),
            "tags": source.tags,
            "mirror_pairs": source.mirror_pairs.len(),
            "entries": entries,
            "issues": issues.iter().map(|i| json!({
                "code": i.code,
                "entry": i.entry,
                "severity": i.severity,
                "message": i.message,
            })).collect::<Vec<_>>(),
            "stats": {
                "entries": source.entries.len(),
                "mirrored": source.entries.iter().filter(|e| e.mirrored).count(),
                "tags": source.tags.len(),
                "spans": {
                    "unindexed": spans_of("unindexed"),
                    "pass_through": spans_of("pass_through"),
                    "landing_bias": spans_of("landing_bias"),
                    "tag": spans_of("tag"),
                },
            },
            "built": built,
            "drag_kind": self.drag_kind.name(),
            "error": self.error.as_ref().map(|e| json!({ "code": e.code, "message": e.message })),
        })
    }
}

/// The built database of the first character whose asset is `path` (frames, k-d tree, build
/// warnings), or null when none uses it.
fn built_view(world: &World, path: &str) -> Value {
    let Some(mut query) = world.try_query::<(Entity, &MotionMatching)>() else {
        return Value::Null;
    };
    let mut users: Vec<Entity> = query.iter(world).map(|(e, _)| e).collect();
    users.sort_by_key(|e| e.to_bits());
    users
        .into_iter()
        .filter_map(|e| crate::mm_panel::database_view(world, e))
        .find(|view| {
            view["asset"].as_str().is_some_and(|asset| {
                asset == path || asset.ends_with(&format!("/{path}")) || path.ends_with(asset)
            })
        })
        .map_or(Value::Null, |view| {
            json!({
                "frames": view["frames"],
                "dimensions": view["dimensions"],
                "kd": view["kd"],
                "content_hash": view["content_hash"],
                "warnings": view["warnings"],
            })
        })
}

// ------------------------------------------------------------------------------------------- UI

/// Height of one entry's span timeline, points.
const LANE_HEIGHT: f32 = 16.0;

fn span_color(kind: &SpanKindSource) -> egui::Color32 {
    match kind {
        SpanKindSource::Unindexed => egui::Color32::from_rgb(130, 130, 130),
        SpanKindSource::PassThrough => egui::Color32::from_rgb(90, 150, 230),
        SpanKindSource::LandingBias(_) => egui::Color32::from_rgb(230, 170, 70),
        SpanKindSource::Tag(_) => egui::Color32::from_rgb(120, 200, 120),
    }
}

/// One entry's span timeline: the spans as bars over `[0, length]` seconds; a drag adds a span of
/// the chosen kind, a right click on a span removes it. Returns the edit to make.
fn span_lane(ui: &mut egui::Ui, entry: &EntrySource, length: f32) -> Option<LaneEdit> {
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(ui.available_width().max(120.0), LANE_HEIGHT),
        egui::Sense::click_and_drag(),
    );
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 2.0, egui::Color32::from_gray(35));
    let x_of = |t: f32| rect.left() + rect.width() * (t / length).clamp(0.0, 1.0);
    let t_of = |x: f32| ((x - rect.left()) / rect.width().max(1.0) * length).clamp(0.0, length);
    for span in &entry.spans {
        let bar = egui::Rect::from_x_y_ranges(x_of(span.range.0)..=x_of(span.range.1), rect.y_range());
        painter.rect_filled(bar, 2.0, span_color(&span.kind).gamma_multiply(0.8));
    }
    let drag_id = response.id.with("span_drag");
    if response.drag_started()
        && let Some(p) = response.interact_pointer_pos()
    {
        ui.data_mut(|d| d.insert_temp(drag_id, t_of(p.x)));
    }
    let start: Option<f32> = ui.data(|d| d.get_temp(drag_id));
    if let (Some(start), Some(p)) = (start, response.interact_pointer_pos()) {
        let now = t_of(p.x);
        let ghost = egui::Rect::from_x_y_ranges(x_of(start.min(now))..=x_of(start.max(now)), rect.y_range());
        painter.rect_stroke(
            ghost,
            2.0,
            egui::Stroke::new(1.0, egui::Color32::WHITE),
            egui::StrokeKind::Inside,
        );
        if response.drag_stopped() {
            ui.data_mut(|d| d.remove::<f32>(drag_id));
            if (now - start).abs() > 1e-3 {
                return Some(LaneEdit::Add(start.min(now), start.max(now)));
            }
        }
    }
    if response.secondary_clicked()
        && let Some(p) = response.interact_pointer_pos()
    {
        let t = t_of(p.x);
        if let Some(index) = entry.spans.iter().position(|s| s.range.0 <= t && t < s.range.1) {
            return Some(LaneEdit::Remove(index));
        }
    }
    None
}

/// An edit from a span lane.
enum LaneEdit {
    Add(f32, f32),
    Remove(usize),
}

/// Draws the inspector (a section of the Motion Matching panel).
pub fn motiondb_inspector_ui(ui: &mut egui::Ui, world: &mut World) {
    let _span = tracing::debug_span!(target: "regia_editor", "motiondb_inspector").entered();
    let project = world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|p| p.root.clone());
    let mut inspector = world.remove_resource::<MotionDbInspector>().unwrap_or_default();
    ui.horizontal(|ui| {
        ui.add(
            crate::controls::floor_singleline(ui, &mut inspector.path_field)
                .hint_text(tr!(
                    "ed-motiondb-inspector-anim-hero-motiondb-ron",
                    "anim/hero.motiondb.ron"
                ))
                .desired_width(220.0),
        );
        if ui.button(tr!("ed-motiondb-inspector-open", "Open")).clicked() {
            let path = inspector.path_field.clone();
            inspector.error = inspector.open(project.as_deref(), &path).err();
        }
        let dirty = inspector.doc.as_ref().is_some_and(|d| d.dirty);
        if ui
            .add_enabled(
                dirty,
                egui::Button::new(tr!("ed-motiondb-inspector-save", "Save")),
            )
            .clicked()
        {
            inspector.error = inspector.save(project.as_deref()).err();
        }
    });
    if let Some(e) = &inspector.error {
        ui.colored_label(
            egui::Color32::from_rgb(230, 90, 90),
            format!("{}: {}", e.code, e.message),
        );
        if e.code == "motiondb_disk_changed" && crate::file_swap::keep_mine_prompt(ui) {
            inspector.error = inspector.save_with(project.as_deref(), true).err();
        }
    }
    let view = inspector.json(world);
    let Some(doc) = inspector.doc.clone() else {
        ui.weak(tr!(
            "ed-motiondb-inspector-open-a-motiondb-ron-under",
            "Open a .motiondb.ron under assets/ to inspect its schema, entries and spans."
        ));
        world.insert_resource(inspector);
        return;
    };
    egui::CollapsingHeader::new(tr!("ed-motiondb-inspector-schema", "Schema"))
        .default_open(false)
        .show(ui, |ui| {
            egui::Grid::new("motiondb_schema").striped(true).show(ui, |ui| {
                if let Some(fields) = view["schema"].as_object() {
                    for (name, value) in fields {
                        ui.label(name);
                        ui.monospace(value.to_string());
                        ui.end_row();
                    }
                }
            });
        });
    ui.label(tr!(
        "ed-motiondb-inspector-entries-mirrored-tags-skeleton",
        "{ $n } entries · { $n2 } mirrored · { $n3 } tags · skeleton { $skeleton }",
        n = view["stats"]["entries"],
        n2 = view["stats"]["mirrored"],
        n3 = view["stats"]["tags"],
        skeleton = doc.source.skeleton
    ));
    if let Some(built) = view["built"].as_object() {
        ui.label(tr!(
            "ed-motiondb-inspector-built-frames-dims-k-d",
            "built: { $n } frames · { $n2 } dims · k-d { $n3 } · { $n4 } warnings",
            n = built["frames"],
            n2 = built["dimensions"],
            n3 = built["kd"],
            n4 = built["warnings"].as_array().map_or(0, Vec::len)
        ));
    }
    ui.horizontal(|ui| {
        ui.label(tr!("ed-motiondb-inspector-drag-adds", "Drag adds"));
        for kind in DragKind::ALL {
            if ui
                .selectable_label(inspector.drag_kind == kind, kind.name())
                .clicked()
            {
                inspector.drag_kind = kind;
            }
        }
        ui.weak(tr!(
            "ed-motiondb-inspector-right-click-removes",
            "(right click removes)"
        ));
    });
    let mut edits: Vec<(usize, LaneEdit)> = Vec::new();
    let mut tag_edits: Vec<(usize, Vec<String>)> = Vec::new();
    for (index, entry) in doc.source.entries.iter().enumerate() {
        ui.horizontal_wrapped(|ui| {
            ui.strong(&entry.clip);
            for tag in &doc.source.tags {
                let on = entry.tags.contains(tag);
                if ui.selectable_label(on, tag).clicked() {
                    let mut tags: Vec<String> = doc
                        .source
                        .tags
                        .iter()
                        .filter(|t| (*t == tag) != entry.tags.contains(t))
                        .cloned()
                        .collect();
                    tags.retain(|t| doc.source.tags.contains(t));
                    tag_edits.push((index, tags));
                }
            }
        });
        let length = entry
            .spans
            .iter()
            .map(|s| s.range.1)
            .fold(entry.trim.0 + entry.trim.1, f32::max)
            .max(1.0)
            * 1.25;
        if let Some(edit) = span_lane(ui, entry, length) {
            edits.push((index, edit));
        }
    }
    for (index, edit) in edits {
        let result = match edit {
            LaneEdit::Add(a, b) => inspector.add_span(index, inspector.drag_kind, (a, b), None),
            LaneEdit::Remove(span) => inspector.remove_span(index, span),
        };
        inspector.error = result.err();
    }
    for (index, tags) in tag_edits {
        inspector.error = inspector.set_tags(index, tags).err();
    }
    let issues = view["issues"].as_array().cloned().unwrap_or_default();
    if !issues.is_empty() {
        ui.separator();
        for issue in issues {
            ui.colored_label(
                if issue["severity"] == "error" {
                    egui::Color32::from_rgb(230, 90, 90)
                } else {
                    egui::Color32::from_rgb(230, 180, 80)
                },
                format!(
                    "{} {}: {}",
                    issue["code"].as_str().unwrap_or_default(),
                    issue["entry"],
                    issue["message"].as_str().unwrap_or_default()
                ),
            );
        }
    }
    world.insert_resource(inspector);
}

// --------------------------------------------------------------------------------------- agent

fn project_root(world: &World) -> Option<std::path::PathBuf> {
    world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|p| p.root.clone())
}

fn with_inspector<T>(
    world: &mut World,
    f: impl FnOnce(&mut MotionDbInspector, &World) -> Result<T, PanelError>,
) -> Result<T, RpcError> {
    let mut inspector = world.remove_resource::<MotionDbInspector>().unwrap_or_default();
    let result = f(&mut inspector, world);
    match &result {
        Ok(_) => inspector.error = None,
        Err(e) => inspector.error = Some(e.clone()),
    }
    world.insert_resource(inspector);
    result.map_err(|e| e.rpc(HINT))
}

fn state(world: &World) -> Value {
    match world.get_resource::<MotionDbInspector>() {
        Some(inspector) => inspector.json(world),
        None => MotionDbInspector::default().json(world),
    }
}

/// `editor.motiondb_inspect { path? }`.
fn inspect(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    if let Some(path) = params.get("path").filter(|v| !v.is_null()) {
        let path = path
            .as_str()
            .ok_or_else(|| err("bad_path", "path must be a string").rpc(HINT))?
            .to_owned();
        let project = project_root(world);
        with_inspector(world, |inspector, _| inspector.open(project.as_deref(), &path))?;
    }
    Ok(state(world))
}

fn usize_param(params: &Value, name: &str, code: &str) -> Result<usize, RpcError> {
    params
        .get(name)
        .and_then(Value::as_u64)
        .map(|v| v as usize)
        .ok_or_else(|| err(code, format!("`{name}` must be a non-negative integer")).rpc(HINT))
}

/// `editor.motiondb_edit { op, entry?, kind?, range?, bias?, index?, tags? }`.
fn edit(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let op = params
        .get("op")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    match op.as_str() {
        "add_span" => {
            let entry = usize_param(params, "entry", "bad_entry")?;
            let kind = params
                .get("kind")
                .and_then(Value::as_str)
                .and_then(DragKind::from_name)
                .ok_or_else(|| {
                    err("bad_span", "kind must be unindexed, pass_through or landing_bias").rpc(HINT)
                })?;
            let range = params
                .get("range")
                .and_then(Value::as_array)
                .filter(|a| a.len() == 2)
                .and_then(|a| Some((a[0].as_f64()? as f32, a[1].as_f64()? as f32)))
                .ok_or_else(|| err("bad_span", "range must be [start, end] in clip seconds").rpc(HINT))?;
            let bias = match params.get("bias") {
                None | Some(Value::Null) => None,
                Some(v) => Some(
                    v.as_f64()
                        .ok_or_else(|| err("bad_span", "bias must be a number").rpc(HINT))?
                        as f32,
                ),
            };
            with_inspector(world, |i, _| i.add_span(entry, kind, range, bias))?;
        }
        "remove_span" => {
            let entry = usize_param(params, "entry", "bad_entry")?;
            let index = usize_param(params, "index", "bad_span")?;
            with_inspector(world, |i, _| i.remove_span(entry, index))?;
        }
        "set_tags" => {
            let entry = usize_param(params, "entry", "bad_entry")?;
            let tags: Vec<String> = params
                .get("tags")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
                .ok_or_else(|| err("unknown_tag", "tags must be an array of tag names").rpc(HINT))?;
            with_inspector(world, |i, _| i.set_tags(entry, tags))?;
        }
        "set_drag_kind" => {
            let kind = params
                .get("kind")
                .and_then(Value::as_str)
                .and_then(DragKind::from_name)
                .ok_or_else(|| {
                    err("bad_span", "kind must be unindexed, pass_through or landing_bias").rpc(HINT)
                })?;
            with_inspector(world, |i, _| {
                i.drag_kind = kind;
                Ok(())
            })?;
        }
        "save" => {
            let project = project_root(world);
            let overwrite = params.get("overwrite").and_then(Value::as_bool).unwrap_or(false);
            with_inspector(world, |i, _| {
                i.save_with(project.as_deref(), overwrite).map(|_| ())
            })?;
        }
        other => {
            return Err(err(
                "bad_op",
                format!("unknown op {other:?}: add_span, remove_span, set_tags, set_drag_kind or save"),
            )
            .rpc(HINT));
        }
    }
    Ok(state(world))
}

const STATE: &str = "{ path, dirty, format_version, skeleton, schema, tags, mirror_pairs, entries: [{ index, clip, looping, \
    mirrored, distance_matched, trim, tags, spans: [{ kind, value, range }] }], issues: [{ code, entry, severity, message }], \
    stats: { entries, mirrored, tags, spans: { unindexed, pass_through, landing_bias, tag } }, built: null | { frames, \
    dimensions, kd, content_hash, warnings }, drag_kind, error }";

const INSPECT_PARAMS: &[ParamSchema] = &[ParamSchema {
    name: "path",
    kind: "string",
    required: false,
    description: "A .motiondb.ron under assets/ to open (replaces the open one); omit to read the open one.",
}];

const EDIT_PARAMS: &[ParamSchema] = &[
    ParamSchema {
        name: "op",
        kind: "string",
        required: true,
        description: "add_span, remove_span, set_tags, set_drag_kind or save.",
    },
    ParamSchema {
        name: "entry",
        kind: "integer",
        required: false,
        description: "The entry index (add_span, remove_span, set_tags).",
    },
    ParamSchema {
        name: "kind",
        kind: "string",
        required: false,
        description: "add_span / set_drag_kind: unindexed, pass_through or landing_bias.",
    },
    ParamSchema {
        name: "range",
        kind: "array",
        required: false,
        description: "add_span: [start, end] clip seconds.",
    },
    ParamSchema {
        name: "bias",
        kind: "number",
        required: false,
        description: "add_span landing_bias: -100..100 (default -0.5).",
    },
    ParamSchema {
        name: "index",
        kind: "integer",
        required: false,
        description: "remove_span: the span index in the entry.",
    },
    ParamSchema {
        name: "tags",
        kind: "array",
        required: false,
        description: "set_tags: the entry's tag chips (names from the database's tag list).",
    },
    ParamSchema {
        name: "overwrite",
        kind: "boolean",
        required: false,
        description: "save: keep mine, write even though the file changed on disk (default false).",
    },
];

/// The Motion database inspector's agent surface.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.motiondb_inspect",
                tool: "motiondb_inspect",
                description: "The Motion database inspector: open a .motiondb.ron under assets/ (or read the open one) \
                    and get its schema, entries with tag chips and spans, the source checks (issues), stats, and the \
                    built database of a character that uses it.",
                params: INSPECT_PARAMS,
                result: STATE,
                mutating: false,
                permission: Permission::Read,
            },
            inspect as Handler,
        ),
        (
            MethodSchema {
                name: "editor.motiondb_edit",
                tool: "motiondb_edit",
                description: "Edit the open motion database as the inspector does: add or remove a span on an entry's \
                    timeline, set an entry's tag chips, pick the drag kind, or save the file (atomic, current format \
                    version; motiondb_disk_changed when the file changed on disk since it was opened or saved).",
                params: EDIT_PARAMS,
                result: STATE,
                mutating: true,
                permission: Permission::EditScene,
            },
            edit as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCE: &str = r#"(
        format_version: 2,
        skeleton: "characters/hero.skeleton",
        schema: (root_joint: "hips", feet: ["left_foot", "right_foot"]),
        tags: ["walk", "run"],
        entries: [
            (clip: "anim/walk.clip", looping: true, tags: ["walk"],
             spans: [(kind: landing_bias(-0.5), range: (0.0, 0.2))]),
            (clip: "anim/run.clip", tags: ["run"]),
        ],
    )"#;

    fn project() -> std::path::PathBuf {
        let dir = regia_test_utils::unique_temp_dir("motiondb-inspector");
        let file = dir.join("assets/anim/hero.motiondb.ron");
        std::fs::create_dir_all(file.parent().expect("parent")).expect("dirs");
        std::fs::write(&file, SOURCE).expect("write");
        dir
    }

    #[test]
    fn opens_edits_spans_and_tags_and_saves_round_trip() {
        let root = project();
        let world = World::new();
        let mut inspector = MotionDbInspector::default();
        inspector
            .open(Some(&root), "anim/hero.motiondb.ron")
            .expect("open");
        let view = inspector.json(&world);
        assert_eq!(view["entries"].as_array().map(Vec::len), Some(2));
        assert_eq!(view["entries"][0]["spans"][0]["kind"], "landing_bias");
        assert_eq!(view["schema"]["root_joint"], "hips");
        assert_eq!(view["issues"], json!([]));
        assert_eq!(view["built"], Value::Null);
        inspector
            .add_span(1, DragKind::Unindexed, (0.6, 0.1), None)
            .expect("add");
        inspector
            .add_span(1, DragKind::PassThrough, (0.0, 0.05), None)
            .expect("add");
        let spans = &inspector.doc.as_ref().expect("doc").source.entries[1].spans;
        assert_eq!(spans[0].kind, SpanKindSource::PassThrough, "sorted by start");
        assert_eq!(spans[1].range, (0.1, 0.6), "a drag either way gives start < end");
        inspector
            .set_tags(1, vec!["run".into(), "walk".into()])
            .expect("tags");
        inspector.remove_span(0, 0).expect("remove");
        assert!(inspector.doc.as_ref().expect("doc").dirty);
        inspector.save(Some(&root)).expect("save");
        let mut again = MotionDbInspector::default();
        again.open(Some(&root), "anim/hero.motiondb.ron").expect("reopen");
        let source = &again.doc.as_ref().expect("doc").source;
        assert!(source.entries[0].spans.is_empty());
        assert_eq!(source.entries[1].spans.len(), 2);
        assert_eq!(source.entries[1].tags, vec!["run".to_owned(), "walk".to_owned()]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn edits_and_paths_are_checked_with_codes() {
        let root = project();
        let mut inspector = MotionDbInspector::default();
        let code = |e: PanelError| e.code;
        assert_eq!(
            code(
                inspector
                    .add_span(0, DragKind::Unindexed, (0.0, 1.0), None)
                    .expect_err("no doc")
            ),
            "motiondb_no_document"
        );
        assert_eq!(
            code(
                inspector
                    .open(Some(&root), "../x.motiondb.ron")
                    .expect_err("escape")
            ),
            "motiondb_bad_path"
        );
        assert_eq!(
            code(
                inspector
                    .open(Some(&root), "anim/none.motiondb.ron")
                    .expect_err("missing")
            ),
            "motiondb_file_not_found"
        );
        assert_eq!(
            code(
                inspector
                    .open(None, "anim/hero.motiondb.ron")
                    .expect_err("no project")
            ),
            "motiondb_no_project"
        );
        inspector
            .open(Some(&root), "anim/hero.motiondb.ron")
            .expect("open");
        assert_eq!(
            code(
                inspector
                    .add_span(9, DragKind::Unindexed, (0.0, 1.0), None)
                    .expect_err("entry")
            ),
            "motiondb_bad_entry"
        );
        assert_eq!(
            code(
                inspector
                    .add_span(0, DragKind::Unindexed, (0.5, 0.5), None)
                    .expect_err("empty")
            ),
            "motiondb_bad_span"
        );
        assert_eq!(
            code(
                inspector
                    .add_span(0, DragKind::LandingBias, (0.0, 1.0), Some(500.0))
                    .expect_err("bias")
            ),
            "motiondb_bad_span"
        );
        assert_eq!(
            code(inspector.set_tags(0, vec!["jump".into()]).expect_err("tag")),
            "motiondb_unknown_tag"
        );
        assert_eq!(
            code(inspector.remove_span(0, 7).expect_err("span")),
            "motiondb_bad_span"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn source_checks_find_what_the_build_refuses() {
        let mut source = MotionDatabaseSource::from_ron_str(SOURCE).expect("parse");
        assert!(check_source(&source).is_empty());
        source.entries[0].tags.push("jump".into());
        source.entries[1].mirrored = true;
        source.entries[1].spans.push(SpanSource {
            kind: SpanKindSource::Unindexed,
            range: (0.5, 0.2),
        });
        source.entries[0].spans.push(SpanSource {
            kind: SpanKindSource::LandingBias(1.0),
            range: (0.1, 0.3),
        });
        let codes: Vec<&str> = check_source(&source).iter().map(|i| i.code).collect();
        for code in [
            "motiondb_unknown_tag",
            "motiondb_no_mirror_table",
            "motiondb_bad_span",
            "motiondb_overlapping_spans",
        ] {
            assert!(codes.contains(&code), "{code} in {codes:?}");
        }
    }

    /// A source changed on disk since it was opened or saved is not overwritten; the document keeps
    /// its edit.
    #[test]
    fn a_save_never_overwrites_a_file_changed_on_disk() {
        let root = project();
        let file = root.join("assets/anim/hero.motiondb.ron");
        let mut inspector = MotionDbInspector::default();
        inspector
            .open(Some(&root), "anim/hero.motiondb.ron")
            .expect("open");
        for tags in [["walk"], ["run"]] {
            inspector
                .set_tags(1, tags.map(str::to_owned).to_vec())
                .expect("tags");
            inspector.save(Some(&root)).expect("the file is as last seen");
        }
        inspector.set_tags(1, Vec::new()).expect("tags");
        let other = SOURCE.replace("anim/run.clip", "anim/sprint.clip");
        std::fs::write(&file, &other).expect("outside change");
        let error = inspector.save(Some(&root)).expect_err("the file changed on disk");
        assert_eq!(error.code, "motiondb_disk_changed", "{error:?}");
        assert_eq!(std::fs::read_to_string(&file).expect("file"), other);
        let doc = inspector.doc.as_ref().expect("doc");
        assert!(doc.dirty && doc.source.entries[1].tags.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A refused edit leaves an unchanged document clean.
    #[test]
    fn a_refused_edit_does_not_mark_the_document_edited() {
        let root = project();
        let mut inspector = MotionDbInspector::default();
        inspector
            .open(Some(&root), "anim/hero.motiondb.ron")
            .expect("open");
        inspector
            .add_span(9, DragKind::Unindexed, (0.0, 1.0), None)
            .expect_err("no such entry");
        inspector.set_tags(9, Vec::new()).expect_err("no such entry");
        inspector.remove_span(9, 0).expect_err("no such entry");
        inspector.remove_span(0, 7).expect_err("no such span");
        assert!(!inspector.doc.as_ref().expect("doc").dirty);
        inspector.remove_span(0, 0).expect("remove");
        assert!(inspector.doc.as_ref().expect("doc").dirty);
        let _ = std::fs::remove_dir_all(&root);
    }
}
