// SPDX-License-Identifier: MPL-2.0
//! Per-entity frame scrubbing of the development visual log (UI parity P-320).
//! The panel and agent select the same exact frame; the viewport and captures project the same
//! entries. A closed panel performs no ring scans unless an agent requests a refresh.
//! `save` writes the panel's snapshot as a `.vislog` recording and `open` scrubs one again (ADR-10532).

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_core::math::Vec2;
use regia_ecs::prelude::*;
use regia_framework::visual_log::{VisualEntry, VisualLog, VisualShape};
use regia_framework::visual_log_file::{
    MAX_NAME_BYTES, VisualLogFileError, VisualLogRecording, load_visual_log, save_visual_log,
};
use serde_json::{Value, json};

use crate::debug_overlay_selected::parameter_error;
use crate::gameplay_panel::{LiveSource, play_running};
use crate::overlays::OverlayShape;
use crate::pie::PieSession;
use crate::viewport_agent::Handler;
use crate::views::ViewCamera;

/// Most entities one request can select (bounds request and overlay work).
pub const MAX_SELECTED_ENTITIES: usize = 256;

/// The Visual Log panel's view state and retained recording snapshot.
#[derive(Resource, Debug, Default)]
pub struct VisualLogPanel {
    /// Entities chosen for playback; full ids preserve generations and historical entities.
    pub entities: Vec<Entity>,
    /// Exact frame to draw. None chooses the latest frame on the first refresh.
    pub frame: Option<u64>,
    /// Entries of precisely the chosen frame and entities.
    pub entries: Vec<VisualEntry>,
    /// Entities with any retained entries, including despawned ones.
    pub available_entities: Vec<Entity>,
    /// Retained frame numbers, including empty frames.
    pub frames: Vec<u64>,
    /// Source world of the recording.
    pub source: LiveSource,
    /// Ring snapshots copied; unchanged or closed/idle views do not increment it.
    pub snapshots: u64,
    /// The `.vislog` recording being scrubbed instead of the live log (`editor.visual_log { open }`), as
    /// the request spelled it; `None` follows the live log.
    pub file: Option<String>,
    /// Entity names of the snapshot: read from the source world when a snapshot is copied (despawned
    /// entities keep the name they had), or taken from an opened recording.
    pub names: std::collections::BTreeMap<Entity, String>,
    recording: Option<VisualLog>,
    refresh_requested: bool,
    visible: bool,
    last_ui_frame: Option<u64>,
}

/// Only the selected frame's entries cross into the viewport's world.
#[derive(Resource, Clone, Debug, Default)]
pub struct VisualLogOverlay {
    /// World-space entries to draw.
    pub entries: Vec<VisualEntry>,
}

impl VisualLogPanel {
    /// Copies a changed recording, then selects exactly the requested frame. The snapshot remains
    /// available after play stops; it never rewinds or modifies the game.
    pub fn refresh(&mut self, log: &VisualLog, source: LiveSource) {
        let _span = tracing::debug_span!("visual_log_panel_refresh").entered();
        if self.source != source
            || self.recording.as_ref().is_none_or(|old| {
                old.recording_id() != log.recording_id() || old.revision() != log.revision()
            })
        {
            if self.source != source
                || self
                    .recording
                    .as_ref()
                    .is_none_or(|old| old.recording_id() != log.recording_id())
            {
                self.names.clear();
            }
            self.recording = Some(log.clone());
            self.available_entities = log.entities();
            self.frames = log.frames();
            self.snapshots = self.snapshots.saturating_add(1);
        }
        self.source = source;
        self.frame = self.frame.or(log.frame());
        self.select_entries();
    }

    /// Names the snapshot's new entities from `world` (the recording's source world). An entity keeps the
    /// first name read for it (also after it is gone), so a play frame costs one lookup per new entity;
    /// names are cut to the recording file's bound.
    fn collect_names(&mut self, world: &World) {
        let _span = tracing::debug_span!("visual_log_panel_names").entered();
        for entity in &self.available_entities {
            if self.names.contains_key(entity) {
                continue;
            }
            if let Ok(entity_ref) = world.get_entity(*entity)
                && let Some(name) = entity_ref.get::<regia_scene::prelude::Name>()
                && !name.as_str().is_empty()
            {
                let mut end = name.as_str().len().min(MAX_NAME_BYTES);
                while !name.as_str().is_char_boundary(end) {
                    end -= 1;
                }
                self.names.insert(*entity, name.as_str()[..end].to_owned());
            }
        }
    }

    /// Refreshes from the live `log` of `world` and names new entities when a snapshot was copied.
    fn refresh_live(&mut self, world: &World, source: LiveSource) {
        let Some(log) = world.get_resource::<VisualLog>() else {
            return;
        };
        let before = self.snapshots;
        self.refresh(log, source);
        if self.snapshots != before {
            self.collect_names(world);
        }
    }

    /// Replaces the snapshot with an opened recording.
    fn show_recording(&mut self, recording: &VisualLogRecording, file: String) {
        let log = recording.to_log();
        self.available_entities = log.entities();
        self.frames = log.frames();
        self.names = recording
            .names
            .iter()
            .filter_map(|n| Some((Entity::try_from_bits(n.entity)?, n.name.clone())))
            .collect();
        self.frame = log.frame();
        self.recording = Some(log);
        self.file = Some(file);
        self.snapshots = self.snapshots.saturating_add(1);
    }

    fn select_entries(&mut self) {
        self.entries = match (&self.recording, self.frame) {
            (Some(log), Some(frame)) => log.entries(frame, &self.entities),
            _ => Vec::new(),
        };
    }

    fn json(&self) -> Value {
        let entries: Vec<_> = self
            .entries
            .iter()
            .map(|entry| {
                let shape = match &entry.shape {
                    VisualShape::Line { from, to } => {
                        json!({ "kind": "line", "from": from.to_array(), "to": to.to_array() })
                    }
                    VisualShape::Text { at, text } => {
                        json!({ "kind": "text", "at": at.to_array(), "text": text })
                    }
                };
                json!({ "entity": entry.entity.to_bits(), "frame": entry.frame, "shape": shape })
            })
            .collect();
        json!({ "entities": self.entities.iter().map(|e| e.to_bits()).collect::<Vec<_>>(),
            "frame": self.frame, "entries": entries, "frames": self.frames,
            "available_entities": self.available_entities.iter().map(|e| e.to_bits()).collect::<Vec<_>>(),
            "names": self.names.iter().map(|(e, name)| json!({ "entity": e.to_bits(), "name": name })).collect::<Vec<_>>(),
            "source": if self.file.is_some() { "file" } else { self.source.name() },
            "file": self.file, "snapshots": self.snapshots,
            "retained": self.frame.is_some_and(|frame| self.frames.contains(&frame)),
            "frame_count": self.recording.as_ref().map_or(0, VisualLog::frame_count),
            "entry_count": self.recording.as_ref().map_or(0, VisualLog::entry_count),
            "dropped": self.recording.as_ref().map_or(0, VisualLog::dropped),
            "queued": self.refresh_requested })
    }
}

/// Refreshes only requested/visible views, then supplies playback to the play viewport. The editor
/// loop calls this once after simulation; repeated egui passes cannot duplicate recording.
pub fn pump(edit: &mut World, session: Option<&mut PieSession>) {
    let Some(mut panel) = edit.remove_resource::<VisualLogPanel>() else {
        return;
    };
    if !panel.refresh_requested && !panel.visible {
        edit.insert_resource(panel);
        return;
    }
    if let Some(session) = session {
        let play = session.app.world_mut();
        if crate::theme::tokens(play) != crate::theme::tokens(edit) {
            play.insert_resource(crate::theme::tokens(edit).clone());
        }
        if panel.file.is_none() {
            panel.refresh_live(play, LiveSource::Play);
        }
        play.insert_resource(VisualLogOverlay {
            entries: panel.entries.clone(),
        });
    } else if panel.file.is_none() {
        panel.refresh_live(edit, LiveSource::Edit);
    }
    edit.insert_resource(VisualLogOverlay {
        entries: panel.entries.clone(),
    });
    panel.refresh_requested = false;
    panel.visible = false;
    edit.insert_resource(panel);
}

/// A request path parameter: a non-empty string, resolved by the editor's document-path rule.
fn path_param(
    world: &World,
    params: &Value,
    key: &str,
) -> Result<Option<(String, std::path::PathBuf)>, RpcError> {
    let Some(value) = params.get(key) else {
        return Ok(None);
    };
    let text = value.as_str().filter(|s| !s.is_empty()).ok_or_else(|| {
        parameter_error(
            "invalid_params",
            format!("`{key}` must be a non-empty path string"),
        )
    })?;
    let path = crate::agent_ext::document_request_path(world, key, text)?;
    Ok(Some((text.to_owned(), path)))
}

/// A recording-file failure as an agent error: the file error's lowercase code in `data.code` and
/// `data.reason`, the path in the message.
fn file_error(action: &str, path: &str, error: &VisualLogFileError) -> RpcError {
    parameter_error(error.code(), format!("{action} {path}: {error}"))
}

/// Selects entities and an exact recorded frame, or reads the current view with empty params.
/// Historical ids are accepted. A missing/evicted frame draws zero entries, never a nearby frame.
/// During play a refresh is queued to the next editor frame; call again to read its result.
///
/// `open` replaces the view with a saved `.vislog` recording (it stays until `live: true`), `save` writes
/// the view's snapshot (live or opened) to a recording after the selection is applied, and `live: true`
/// returns to the live log. That return drops the opened file's frame list and entity list. A world with
/// a `VisualLog` then copies the live lists (during play, on the next editor frame); a world without one,
/// which is the edit world while play is stopped, answers with both lists empty. Paths follow the editor's
/// document-path rule (ADR-7388). The suffix is not checked; callers use `.vislog`.
///
/// # Errors
/// `invalid_params` for a malformed entity array, more than 256 entities, a non-u64 frame, a
/// non-string or empty path, a non-boolean `live`, or `open` together with `save` or `live`;
/// `path_outside_project` for a path outside the project and temp directory; `visual_log_empty` to
/// save with no recording; the recording-file codes of `VisualLogFileError::code` for a failed
/// save or open. A refused parameter or a failed `open` changes nothing; a failed `save` keeps the
/// selection sent with it and writes no file.
pub fn configure(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let entities = params
        .get("entities")
        .map(|value| {
            let values = value
                .as_array()
                .filter(|values| values.len() <= MAX_SELECTED_ENTITIES)
                .ok_or_else(|| {
                    parameter_error(
                        "invalid_params",
                        "`entities` must be an array of at most 256 entity ids",
                    )
                })?;
            let mut entities = values
                .iter()
                .map(|v| {
                    v.as_u64().and_then(Entity::try_from_bits).ok_or_else(|| {
                        parameter_error("invalid_params", "`entities` must contain entity ids")
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;
            entities.sort_unstable();
            entities.dedup();
            Ok::<_, RpcError>(entities)
        })
        .transpose()?;
    let frame = params
        .get("frame")
        .map(|v| {
            v.as_u64()
                .ok_or_else(|| parameter_error("invalid_params", "`frame` must be an unsigned integer"))
        })
        .transpose()?;
    let live = params
        .get("live")
        .map(|v| {
            v.as_bool()
                .ok_or_else(|| parameter_error("invalid_params", "`live` must be a boolean"))
        })
        .transpose()?
        .unwrap_or(false);
    let save = path_param(world, params, "save")?;
    let open = path_param(world, params, "open")?;
    if open.is_some() && (save.is_some() || live) {
        return Err(parameter_error(
            "invalid_params",
            "`open` cannot be combined with `save` or `live`; send them as separate requests",
        ));
    }
    let opened = match &open {
        Some((text, path)) => {
            Some(load_visual_log(path).map_err(|error| file_error("cannot open", text, &error))?)
        }
        None => None,
    };
    let mut panel = world.remove_resource::<VisualLogPanel>().unwrap_or_default();
    if let (Some((text, _)), Some(recording)) = (&open, &opened) {
        panel.show_recording(recording, text.clone());
    }
    if live && panel.file.take().is_some() {
        // Drop the file's lists too. `refresh_live` fills them when a live log exists; with none,
        // or while play queues the refresh, the answer stays empty.
        panel.recording = None;
        panel.names.clear();
        panel.frame = None;
        panel.frames.clear();
        panel.available_entities.clear();
    }
    if let Some(entities) = entities {
        panel.entities = entities;
    }
    if let Some(frame) = frame {
        panel.frame = Some(frame);
    }
    if panel.file.is_none() {
        if play_running(world) {
            panel.refresh_requested = true;
        } else {
            panel.refresh_live(world, LiveSource::Edit);
        }
    }
    panel.select_entries();
    let mut saved = None;
    if let Some((text, path)) = &save {
        let result = match &panel.recording {
            Some(log) => {
                let recording = VisualLogRecording::from_log(log, |entity| panel.names.get(&entity).cloned());
                save_visual_log(&recording, path).map_err(|error| file_error("cannot save", text, &error))
            }
            None => Err(parameter_error(
                "visual_log_empty",
                "no visual log recording to save: install VisualLogPlugin (play-in-editor does) and read once first",
            )),
        };
        if let Err(error) = result {
            world.insert_resource(VisualLogOverlay {
                entries: panel.entries.clone(),
            });
            world.insert_resource(panel);
            return Err(error);
        }
        saved = Some(text.clone());
    }
    world.insert_resource(VisualLogOverlay {
        entries: panel.entries.clone(),
    });
    let mut answer = panel.json();
    answer["saved"] = json!(saved);
    world.insert_resource(panel);
    Ok(answer)
}

/// Draws named, keyboard-focusable entity selectors and a frame slider (Tab, Space and arrows).
/// egui's point layout inherits the editor appearance scale. All colors come from theme tokens.
pub fn show(ui: &mut egui::Ui, world: &mut World) {
    let _span = tracing::debug_span!("visual_log_panel_ui").entered();
    world.init_resource::<VisualLogPanel>();
    world.resource_mut::<VisualLogPanel>().visible = true;
    let panel = world.resource::<VisualLogPanel>();
    let mut entities = panel.entities.clone();
    let mut frame = panel.frame.unwrap_or(0);
    let mut changed = false;
    ui.heading(tr!("ed-visual-log-panel-visual-log", "Visual Log"));
    let mut back_to_live = false;
    if let Some(file) = &panel.file {
        ui.label(tr!(
            "ed-visual-log-panel-recording-file",
            "Recording: file { $file }",
            file = file
        ));
        back_to_live = ui
            .button(tr!("ed-visual-log-panel-back-to-live-log", "Back to live log"))
            .clicked();
    } else {
        ui.label(tr!(
            "ed-visual-log-panel-recording-world",
            "Recording: { $name } world",
            name = panel.source.name()
        ));
    }
    if let (Some(first), Some(last)) = (panel.frames.first(), panel.frames.last()) {
        changed |= ui
            .add(
                egui::Slider::new(&mut frame, *first..=*last)
                    .text(tr!("ed-visual-log-panel-recorded-frame", "Recorded frame")),
            )
            .changed();
    } else {
        ui.weak(tr!(
            "ed-visual-log-panel-no-recorded-frames-start-play",
            "No recorded frames. Start play with visual logging enabled."
        ));
    }
    egui::ScrollArea::vertical()
        .id_salt("visual-log-entities")
        .max_height(180.0)
        .show(ui, |ui| {
            for entity in &panel.available_entities {
                let row_id = ui.make_persistent_id(("visual-log-entity", entity.to_bits()));
                ui.scope_builder(egui::UiBuilder::new().id(row_id), |ui| {
                    let selected = entities.contains(entity);
                    let label = match panel.names.get(entity) {
                        Some(name) => format!("Entity {} {name}", entity.to_bits()),
                        None => format!("Entity {}", entity.to_bits()),
                    };
                    if ui.selectable_label(selected, label).clicked() {
                        if selected {
                            entities.retain(|e| e != entity);
                        } else if entities.len() < MAX_SELECTED_ENTITIES {
                            entities.push(*entity);
                        }
                        changed = true;
                    }
                });
            }
        });
    let ui_frame = ui.ctx().cumulative_frame_nr();
    if back_to_live && world.resource::<VisualLogPanel>().last_ui_frame != Some(ui_frame) {
        let _ = configure(world, &json!({ "live": true }));
        world.resource_mut::<VisualLogPanel>().last_ui_frame = Some(ui_frame);
    }
    if changed && world.resource::<VisualLogPanel>().last_ui_frame != Some(ui_frame) {
        let _ = configure(
            world,
            &json!({ "entities": entities.iter().map(|e| e.to_bits()).collect::<Vec<_>>(), "frame": frame }),
        );
        world.resource_mut::<VisualLogPanel>().last_ui_frame = Some(ui_frame);
    }
    let panel = world.resource::<VisualLogPanel>();
    ui.label(tr!(
        "ed-visual-log-panel-entries-at-frame",
        "{ $len } entries at frame { $n }",
        len = panel.entries.len(),
        n = panel.frame.unwrap_or(0)
    ));
    if panel.frame.is_some_and(|frame| !panel.frames.contains(&frame)) {
        ui.weak(tr!(
            "ed-visual-log-panel-this-frame-is-not-retained",
            "This frame is not retained; no shapes are drawn."
        ));
    }
    egui::ScrollArea::vertical()
        .id_salt("visual-log-messages")
        .show(ui, |ui| {
            for entry in &panel.entries {
                match &entry.shape {
                    VisualShape::Text { text, .. } => {
                        ui.label(format!("{}: {text}", entry.entity.to_bits()));
                    }
                    VisualShape::Line { from, to } => {
                        ui.label(tr!(
                            "ed-visual-log-panel-line-to",
                            "{ $to_bits }: line { $from } to { $to }",
                            to_bits = entry.entity.to_bits(),
                            from = format!("{:?}", from),
                            to = format!("{:?}", to)
                        ));
                    }
                }
            }
        });
}

/// Clips and projects world-space primitives for both live drawing and captured pixels.
#[must_use]
pub fn project_shapes(
    shapes: &[VisualShape],
    view: &ViewCamera,
    size: Vec2,
    color: egui::Color32,
) -> Vec<OverlayShape> {
    let _span = tracing::debug_span!("visual_log_project").entered();
    let mut out = Vec::with_capacity(shapes.len());
    for shape in shapes {
        match shape {
            VisualShape::Line { from, to } => {
                if !from.is_finite() || !to.is_finite() {
                    continue;
                }
                let near = view.near * if view.ortho { 0.5 } else { 2.5 };
                if let Some((from, to)) =
                    crate::viewport::clip_segment_to_near(view.eye, view.forward(), near, *from, *to)
                    && let (Some(a), Some(b)) = (view.project(from, size), view.project(to, size))
                    && a.is_finite()
                    && b.is_finite()
                {
                    out.push(OverlayShape::Line {
                        a,
                        b,
                        color,
                        thickness: 0,
                    });
                }
            }
            VisualShape::Text { at, text } => {
                if at.is_finite()
                    && (view.eye - *at).dot(view.forward()) < 0.0
                    && let Some(at) = view.project(*at, size)
                    && at.is_finite()
                {
                    out.push(OverlayShape::Text {
                        at,
                        text: text.clone(),
                        color,
                    });
                }
            }
        }
    }
    out
}

/// Playback shapes for the shared viewport/capture overlay builder.
#[must_use]
pub fn overlays(world: &World, view: &ViewCamera, size: Vec2) -> Vec<OverlayShape> {
    if crate::clean_capture::is_on(world) {
        return Vec::new();
    }
    let Some(overlay) = world.get_resource::<VisualLogOverlay>() else {
        return Vec::new();
    };
    if overlay.entries.is_empty() {
        return Vec::new();
    }
    let shapes: Vec<_> = overlay.entries.iter().map(|e| e.shape.clone()).collect();
    project_shapes(
        &shapes,
        view,
        size,
        crate::theme::tokens(world).overlay.icon_camera,
    )
}

/// Agent schema and dispatcher handler for visual-log scrubbing.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.visual_log",
            tool: "visual_log",
            description: "Select historical entities and an exact frame of the bounded visual log. Empty params read/refresh state; play refreshes on the next editor frame. `save` writes the view as a .vislog recording, `open` scrubs a saved one until `live: true`.",
            params: &[
                ParamSchema {
                    name: "entities",
                    kind: "array",
                    required: false,
                    description: "Full entity ids to draw; empty draws nothing, maximum 256.",
                },
                ParamSchema {
                    name: "frame",
                    kind: "integer",
                    required: false,
                    description: "Exact recorded frame; an absent or evicted frame draws nothing.",
                },
                ParamSchema {
                    name: "save",
                    kind: "string",
                    required: false,
                    description: "Write the view's recording (live or opened) to this path after the selection is applied. Document-path rule; use a .vislog name (the suffix is not checked).",
                },
                ParamSchema {
                    name: "open",
                    kind: "string",
                    required: false,
                    description: "Scrub this saved .vislog recording instead of the live log until `live: true`; not with `save` or `live`.",
                },
                ParamSchema {
                    name: "live",
                    kind: "boolean",
                    required: false,
                    description: "true returns from an opened recording to the live log and drops that file's frame and entity lists.",
                },
            ],
            result: "{entities, frame, entries, frames, available_entities, names, source, file, saved, snapshots, retained, frame_count, entry_count, dropped, queued}",
            mutating: true,
            permission: Permission::Read,
        },
        configure as Handler,
    )]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::views::ViewKind;
    use regia_app::prelude::*;
    use regia_core::math::Vec3;
    use regia_framework::visual_log::VisualLogPlugin;

    #[derive(Resource)]
    struct TestEntity(Entity);

    fn logging_system(entity: Res<TestEntity>, mut log: ResMut<VisualLog>) {
        if log.frame().is_some_and(|frame| (10..=20).contains(&frame)) {
            regia_framework::debug_log!(entity.0, line, log, Vec3::ZERO, Vec3::X);
        }
    }

    #[test]
    fn visual_log_panel_scrubbing_fifteen_draws_exactly_the_recorded_line() {
        let mut app = App::new();
        app.add_plugins((MinimalPlugins, VisualLogPlugin));
        let entity = app.world_mut().spawn_empty().id();
        app.insert_resource(TestEntity(entity));
        app.add_systems(Update, logging_system);
        for _ in 0..25 {
            app.update();
        }
        let value = configure(
            app.world_mut(),
            &json!({ "entities": [entity.to_bits()], "frame": 15 }),
        )
        .expect("scrub");
        assert_eq!(value["entries"].as_array().expect("entries").len(), 1);
        let view = ViewCamera::of(ViewKind::Front, &crate::viewport::EditorCamera::default());
        let size = Vec2::new(640.0, 480.0);
        let color = crate::theme::tokens(app.world()).overlay.icon_camera;
        let expected = OverlayShape::Line {
            a: view.project(Vec3::ZERO, size).expect("visible"),
            b: view.project(Vec3::X, size).expect("visible"),
            color,
            thickness: 0,
        };
        assert_eq!(
            overlays(app.world(), &view, size),
            std::slice::from_ref(&expected)
        );
        let show = crate::views::ShowFlags {
            grid: false,
            icons: false,
            bounds: false,
            audio: false,
            ..Default::default()
        };
        assert_eq!(
            crate::overlays::build_overlays(app.world(), &view, ViewKind::Front, size, show),
            [expected]
        );
        configure(app.world_mut(), &json!({ "frame": 21 })).expect("empty frame");
        assert!(overlays(app.world(), &view, size).is_empty());
        configure(app.world_mut(), &json!({ "frame": 15, "entities": [] })).expect("empty selection");
        assert!(overlays(app.world(), &view, size).is_empty());
    }

    /// KI-ED-105 (ADR-10212): a Visual Log text entry is drawn into a captured pane (the
    /// screenshot an agent takes), not only in the live panel: the capture changes pixels around
    /// the label's projected anchor and nowhere else.
    #[test]
    fn a_visual_log_text_entry_is_drawn_into_the_capture() {
        let mut world = World::new();
        let entity = world.spawn_empty().id();
        let mut log = VisualLog::new(2, 1);
        log.begin_frame(15);
        regia_framework::debug_log!(entity, text, log, Vec3::ZERO, "arrived");
        world.insert_resource(log);
        configure(
            &mut world,
            &json!({ "entities": [entity.to_bits()], "frame": 15 }),
        )
        .expect("scrub");
        let view = ViewCamera::of(ViewKind::Front, &crate::viewport::EditorCamera::default());
        let size = Vec2::new(320.0, 240.0);
        let anchor = view.project(Vec3::ZERO, size).expect("visible");
        let base = egui::Color32::from_rgb(10, 20, 30);
        let mut frame = crate::render::PaneFrame {
            image: egui::ColorImage::filled([320, 240], base),
            view,
            ids: None,
            info: crate::render::PaneInfo {
                possessed: true,
                ..Default::default()
            },
        };
        crate::overlays::paint_capture_overlays(&mut frame, &world, ViewKind::Front);
        let changed: Vec<(f32, f32)> = frame
            .image
            .pixels
            .iter()
            .enumerate()
            .filter(|(_, p)| **p != base)
            .map(|(i, _)| ((i % 320) as f32, (i / 320) as f32))
            .collect();
        assert!(
            changed.len() >= 20,
            "the label `arrived` is drawn into the capture: {} pixels changed",
            changed.len()
        );
        assert!(
            changed.iter().all(|&(x, y)| x >= anchor.x - 2.0
                && x <= anchor.x + 120.0
                && y >= anchor.y - 20.0
                && y <= anchor.y + 2.0),
            "only around the label's left-bottom anchor {anchor:?}"
        );
    }

    #[test]
    fn visual_log_panel_preserves_history_after_despawn_and_is_idle_when_closed() {
        let mut world = World::new();
        let entity = world.spawn_empty().id();
        let mut log = VisualLog::new(2, 1);
        log.begin_frame(15);
        regia_framework::debug_log!(entity, text, log, Vec3::ZERO, "arrived");
        world.insert_resource(log);
        world.despawn(entity);
        configure(
            &mut world,
            &json!({ "entities": [entity.to_bits()], "frame": 15 }),
        )
        .expect("history");
        let snapshots = world.resource::<VisualLogPanel>().snapshots;
        for _ in 0..20 {
            pump(&mut world, None);
        }
        assert_eq!(world.resource::<VisualLogPanel>().snapshots, snapshots);
        assert_eq!(world.resource::<VisualLogPanel>().entries.len(), 1);
        for frame in 16..=17 {
            world.resource_mut::<VisualLog>().begin_frame(frame);
        }
        let value = configure(&mut world, &json!({})).expect("refresh");
        assert_eq!(value["frame_count"], 2);
        assert_eq!(value["retained"], false);
        assert_eq!(value["entries"], json!([]));
        assert!(configure(&mut world, &json!({ "entities": ["bad"], "frame": 17 })).is_err());
        assert_eq!(world.resource::<VisualLogPanel>().frame, Some(15));
    }

    #[test]
    fn visual_log_panel_keyboard_selects_entities_and_scrubs_at_two_scales() {
        use crate::canvas_keys::test_input::{focused_name, frame, key, tab_to};
        for scale in [1.0, 1.75] {
            let ctx = egui::Context::default();
            let mut world = World::new();
            let mut prefs = crate::editor_prefs::EditorPreferences::default();
            prefs
                .set(
                    "appearance.ui_scale",
                    &crate::editor_prefs::PrefValue::Float(scale),
                )
                .expect("scale preference");
            world.insert_resource(prefs);
            crate::editor_prefs::apply_prefs(Some(&ctx), &mut world);
            let mut ids = [world.spawn_empty().id(), world.spawn_empty().id()];
            ids.sort();
            let [newcomer, entity] = ids;
            let mut log = VisualLog::default();
            for number in 10..=20 {
                log.begin_frame(number);
                regia_framework::debug_log!(entity, line, log, Vec3::ZERO, Vec3::X);
            }
            world.insert_resource(log);
            configure(&mut world, &json!({ "frame": 15 })).expect("snapshot");
            let size = [900.0, 900.0];
            let audit = |update: &egui::accesskit::TreeUpdate| {
                assert!(crate::a11y_audit::unnamed_widgets(update).is_empty());
            };
            audit(&frame(&ctx, size, vec![], |ui| show(ui, &mut world)));
            // Follow named Tab stops independently: Right on an entity row is focus navigation,
            // so it must not be inserted between focusing that row and activating it with Space.
            audit(&tab_to(&ctx, size, "Recorded frame", false, 10, |ui| {
                show(ui, &mut world)
            }));
            audit(&frame(
                &ctx,
                size,
                vec![key(egui::Key::ArrowRight, egui::Modifiers::NONE)],
                |ui| show(ui, &mut world),
            ));
            frame(&ctx, size, vec![], |ui| show(ui, &mut world));
            assert_eq!(
                world.resource::<VisualLogPanel>().frame,
                Some(16),
                "timeline by keyboard at {scale}"
            );
            audit(&tab_to(
                &ctx,
                size,
                &format!("Entity {}", entity.to_bits()),
                false,
                10,
                |ui| show(ui, &mut world),
            ));
            // A newly recorded entity sorts before the focused row. Stable entity widget ids
            // must keep Space bound to the same entity while the live list grows.
            {
                let mut log = world.resource_mut::<VisualLog>();
                log.begin_frame(21);
                regia_framework::debug_log!(newcomer, line, log, Vec3::ZERO, Vec3::Y);
            }
            configure(&mut world, &json!({})).expect("new entity snapshot");
            let update = frame(&ctx, size, vec![], |ui| show(ui, &mut world));
            audit(&update);
            assert_eq!(
                focused_name(&update),
                Some(format!("Entity {}", entity.to_bits()))
            );
            audit(&frame(
                &ctx,
                size,
                vec![key(egui::Key::Space, egui::Modifiers::NONE)],
                |ui| show(ui, &mut world),
            ));
            frame(&ctx, size, vec![], |ui| show(ui, &mut world));
            let panel = world.resource::<VisualLogPanel>();
            assert_eq!(panel.entities, [entity], "entity by keyboard at {scale}");
            assert_eq!(panel.entries.len(), 1);
            assert_eq!(panel.entries[0].frame, 16);
        }
    }

    #[test]
    fn visual_log_panel_possessed_capture_diffs_against_a_control_without_goldens() {
        let mut world = World::new();
        let entity = world.spawn_empty().id();
        let mut log = VisualLog::default();
        log.begin_frame(15);
        regia_framework::debug_log!(entity, line, log, Vec3::ZERO, Vec3::X);
        world.insert_resource(log);
        let view = ViewCamera::of(ViewKind::Front, &crate::viewport::EditorCamera::default());
        let mut frame = crate::render::PaneFrame {
            image: egui::ColorImage::filled([64, 64], crate::theme::tokens(&world).overlay.grid_minor),
            view,
            ids: None,
            info: crate::render::PaneInfo {
                possessed: true,
                ..Default::default()
            },
        };
        let control = frame.image.clone();
        crate::overlays::paint_capture_overlays(&mut frame, &world, ViewKind::Front);
        assert_eq!(frame.image.pixels, control.pixels, "off by default");
        configure(
            &mut world,
            &json!({ "entities": [entity.to_bits()], "frame": 15 }),
        )
        .expect("scrub");
        crate::overlays::paint_capture_overlays(&mut frame, &world, ViewKind::Front);
        let changed = frame
            .image
            .pixels
            .iter()
            .zip(&control.pixels)
            .filter(|(a, b)| a != b)
            .count();
        assert!(
            changed > 0,
            "explicit debug lines remain visible in the game camera"
        );
        let color = crate::theme::tokens(&world).overlay.icon_camera;
        assert!(
            frame
                .image
                .pixels
                .iter()
                .zip(&control.pixels)
                .all(|(a, b)| a == b || *a == color)
        );
    }

    #[test]
    fn visual_log_panel_drops_projection_overflow() {
        let world = World::new();
        let view = ViewCamera::of(ViewKind::Front, &crate::viewport::EditorCamera::default());
        let huge = Vec3::new(f32::MAX, 0.0, 0.0);
        let size = Vec2::new(640.0, 480.0);
        assert!(!view.project(huge, size).expect("in front").is_finite());
        let shapes = [
            VisualShape::Line {
                from: Vec3::ZERO,
                to: huge,
            },
            VisualShape::Text {
                at: huge,
                text: "outside".into(),
            },
        ];
        assert!(
            project_shapes(
                &shapes,
                &view,
                size,
                crate::theme::tokens(&world).overlay.icon_camera
            )
            .is_empty()
        );
    }

    #[test]
    fn visual_log_panel_new_recording_with_same_revision_refreshes_its_cache() {
        let mut world = World::new();
        let entity = world.spawn_empty().id();
        let mut first = VisualLog::default();
        first.begin_frame(15);
        regia_framework::debug_log!(entity, line, first, Vec3::ZERO, Vec3::X);
        let mut panel = VisualLogPanel {
            entities: vec![entity],
            frame: Some(15),
            ..Default::default()
        };
        panel.refresh(&first, LiveSource::Play);
        let mut second = VisualLog::default();
        second.begin_frame(15);
        regia_framework::debug_log!(entity, line, second, Vec3::ZERO, Vec3::Y);
        assert_eq!(first.revision(), second.revision());
        panel.refresh(&second, LiveSource::Play);
        assert_eq!(panel.entries, second.entries(15, &[entity]));
        assert_eq!(panel.snapshots, 2);
    }

    fn reason(error: &RpcError) -> Option<&str> {
        error.data.as_ref()?.get("reason")?.as_str()
    }

    #[derive(Resource)]
    struct Named(Entity, Entity);

    fn two_entity_system(ids: Res<Named>, mut log: ResMut<VisualLog>) {
        if let Some(frame) = log.frame().filter(|frame| (10..=20).contains(frame)) {
            regia_framework::debug_log!(ids.0, line, log, Vec3::ZERO, Vec3::new(frame as f32, 0.0, 0.0));
            regia_framework::debug_log!(ids.1, text, log, Vec3::Y, format!("frame {frame}"));
        }
    }

    fn logging_app() -> (App, Entity, Entity) {
        let mut app = App::new();
        app.add_plugins((MinimalPlugins, VisualLogPlugin));
        let guard = app
            .world_mut()
            .spawn(regia_scene::prelude::Name::new("Guard"))
            .id();
        let crate_box = app.world_mut().spawn_empty().id();
        app.insert_resource(Named(guard, crate_box));
        app.add_systems(Update, two_entity_system);
        for _ in 0..25 {
            app.update();
        }
        (app, guard, crate_box)
    }

    /// ADR-10212 § 6 / ADR-10532: open a saved recording and scrub the same frame the live log draws.
    #[test]
    fn visual_log_panel_save_then_open_scrubs_the_live_frame() {
        let (mut app, guard, crate_box) = logging_app();
        let dir = regia_test_utils::TempDir::new("visual-log-panel-save");
        let path = dir.path().join("session.vislog");
        let path_text = path.to_string_lossy().into_owned();
        let selection = json!({ "entities": [guard.to_bits(), crate_box.to_bits()], "frame": 15 });
        let live = configure(app.world_mut(), &selection).expect("live scrub");
        assert_eq!(live["entries"].as_array().expect("entries").len(), 2);
        assert_eq!(live["source"], "edit");
        let view = ViewCamera::of(ViewKind::Front, &crate::viewport::EditorCamera::default());
        let size = Vec2::new(640.0, 480.0);
        let live_overlay = overlays(app.world(), &view, size);
        assert!(!live_overlay.is_empty(), "frame 15 draws in the live view");

        let mut save = selection.clone();
        save["save"] = json!(path_text);
        let saved = configure(app.world_mut(), &save).expect("save");
        assert_eq!(saved["saved"], json!(path_text));
        assert_eq!(
            saved["entries"], live["entries"],
            "saving does not change the view"
        );
        assert!(path.is_file(), "save writes the recording");

        // A new session: the recording is the only source of frame 15.
        let mut world = World::new();
        let opened = configure(
            &mut world,
            &json!({ "open": path_text, "entities": [guard.to_bits(), crate_box.to_bits()], "frame": 15 }),
        )
        .expect("open");
        assert_eq!(opened["source"], "file");
        assert_eq!(opened["file"], json!(path_text));
        assert_eq!(opened["entries"], live["entries"]);
        assert_eq!(opened["frames"], live["frames"]);
        assert_eq!(opened["available_entities"], live["available_entities"]);
        assert_eq!(opened["frame_count"], live["frame_count"]);
        assert_eq!(opened["entry_count"], live["entry_count"]);
        assert_eq!(opened["dropped"], live["dropped"]);
        assert_eq!(
            opened["names"],
            json!([{ "entity": guard.to_bits(), "name": "Guard" }])
        );
        assert_eq!(overlays(&world, &view, size), live_overlay);
        for frame in [10, 20, 21] {
            let file = configure(&mut world, &json!({ "frame": frame })).expect("scrub file");
            let live = configure(app.world_mut(), &json!({ "frame": frame })).expect("scrub live");
            assert_eq!(file["entries"], live["entries"], "frame {frame}");
        }
        // The opened recording stays until `live: true`, which returns to the world's own log.
        assert_eq!(configure(&mut world, &json!({})).expect("read")["source"], "file");
        let back = configure(&mut world, &json!({ "live": true })).expect("live");
        assert_eq!(back["source"], "edit");
        assert_eq!(back["file"], Value::Null);
        assert_eq!(back["entries"], json!([]));
        assert_eq!(back["frame_count"], 0);
    }

    /// `live: true` returns the view to the live log. The edit world has no `VisualLog` (play-in-editor
    /// installs the plugin on the play session only), so the answer is an empty recording: the opened
    /// file's frame list and entity list do not remain.
    #[test]
    fn visual_log_panel_live_drops_the_opened_frames_when_no_live_log_exists() {
        let dir = regia_test_utils::TempDir::new("visual-log-panel-live-clear");
        let path = dir.path().join("session.vislog");
        let path_text = path.to_string_lossy().into_owned();
        save_visual_log(&regia_framework::visual_log_file::fixture_recording(), &path).expect("fixture");
        let mut world = World::new();
        assert!(
            world.get_resource::<VisualLog>().is_none(),
            "precondition: a fresh edit world has no live visual log"
        );
        let opened = configure(&mut world, &json!({ "open": path_text })).expect("open");
        assert!(
            opened["frames"]
                .as_array()
                .is_some_and(|frames| !frames.is_empty()),
            "precondition: the opened recording has frames"
        );
        assert!(
            opened["available_entities"]
                .as_array()
                .is_some_and(|entities| !entities.is_empty()),
            "precondition: the opened recording has entities"
        );
        let back = configure(&mut world, &json!({ "live": true })).expect("live");
        assert_eq!(back["source"], "edit");
        assert_eq!(back["file"], Value::Null);
        assert_eq!(back["queued"], false);
        assert_eq!(back["frame_count"], 0);
        assert_eq!(back["entries"], json!([]));
        assert_eq!(back["names"], json!([]));
        assert_eq!(back["frames"], json!([]));
        assert_eq!(back["available_entities"], json!([]));
        let again = configure(&mut world, &json!({})).expect("read again");
        assert_eq!(again["frames"], json!([]));
        assert_eq!(again["available_entities"], json!([]));
        assert_eq!(again["source"], "edit");
    }

    /// When this world has a `VisualLog`, `{ "live": true }` drops the opened lists and copies that log.
    #[test]
    fn visual_log_panel_live_refills_frames_from_the_world_log() {
        let (mut app, _, _) = logging_app();
        let dir = regia_test_utils::TempDir::new("visual-log-panel-live-refill");
        let path = dir.path().join("other.vislog");
        let path_text = path.to_string_lossy().into_owned();
        save_visual_log(&regia_framework::visual_log_file::fixture_recording(), &path).expect("fixture");
        let live = configure(app.world_mut(), &json!({})).expect("read live");
        let opened = configure(app.world_mut(), &json!({ "open": path_text })).expect("open");
        assert_eq!(opened["source"], "file");
        assert_ne!(opened["frames"], live["frames"]);
        let back = configure(app.world_mut(), &json!({ "live": true })).expect("live");
        assert_eq!(back["source"], "edit");
        assert_eq!(back["file"], Value::Null);
        assert_eq!(back["queued"], false);
        assert_eq!(back["frames"], live["frames"]);
        assert_eq!(back["available_entities"], live["available_entities"]);
        assert_eq!(back["frame_count"], live["frame_count"]);
        assert_eq!(back["names"], live["names"]);
    }

    /// During play the live copy waits for the next editor frame, so this answer does not keep the file's lists.
    #[test]
    fn visual_log_panel_live_during_play_drops_the_opened_frames_until_refresh() {
        let dir = regia_test_utils::TempDir::new("visual-log-panel-live-play");
        let path = dir.path().join("session.vislog");
        let path_text = path.to_string_lossy().into_owned();
        save_visual_log(&regia_framework::visual_log_file::fixture_recording(), &path).expect("fixture");
        let mut world = World::new();
        let entity = world.spawn_empty().id();
        let mut log = VisualLog::default();
        log.begin_frame(3);
        regia_framework::debug_log!(entity, line, log, Vec3::ZERO, Vec3::X);
        world.insert_resource(log);
        world.insert_resource(crate::pie::PieStatus {
            mode: Some(crate::pie::PlayMode::Playing),
            ..Default::default()
        });
        let opened = configure(&mut world, &json!({ "open": path_text })).expect("open");
        assert!(opened["frames"].as_array().is_some_and(|frames| frames.len() > 1));
        let back = configure(&mut world, &json!({ "live": true })).expect("live");
        assert_eq!(back["queued"], true);
        assert_eq!(back["source"], "edit");
        assert_eq!(back["file"], Value::Null);
        assert_eq!(back["frames"], json!([]));
        assert_eq!(back["available_entities"], json!([]));
        assert_eq!(back["entries"], json!([]));
        assert_eq!(back["names"], json!([]));
    }

    /// A call without `save` and `open` answers the live query exactly as before (the existing contract).
    #[test]
    fn visual_log_panel_query_without_save_or_open_answers_the_live_log() {
        let (mut app, guard, _) = logging_app();
        let value = configure(
            app.world_mut(),
            &json!({ "entities": [guard.to_bits()], "frame": 15 }),
        )
        .expect("live query");
        assert_eq!(value["source"], "edit");
        assert_eq!(value["file"], Value::Null);
        assert_eq!(value["saved"], Value::Null);
        assert_eq!(
            value["entries"],
            json!([{ "entity": guard.to_bits(), "frame": 15,
                "shape": { "kind": "line", "from": [0.0, 0.0, 0.0], "to": [15.0, 0.0, 0.0] } }])
        );
        // `live: true` without an opened file is a plain read.
        let again = configure(app.world_mut(), &json!({ "live": true })).expect("live read");
        assert_eq!(again["entries"], value["entries"]);
    }

    #[test]
    fn visual_log_panel_refuses_a_version_two_recording_and_keeps_the_view() {
        let (mut app, guard, _) = logging_app();
        let dir = regia_test_utils::TempDir::new("visual-log-panel-v2");
        let path = dir.path().join("future.vislog");
        let path_text = path.to_string_lossy().into_owned();
        configure(
            app.world_mut(),
            &json!({ "entities": [guard.to_bits()], "frame": 15, "save": path_text }),
        )
        .expect("save");
        let mut bytes = std::fs::read(&path).expect("read");
        bytes[4..8].copy_from_slice(&2u32.to_le_bytes());
        std::fs::write(&path, &bytes).expect("write v2");
        let err = configure(app.world_mut(), &json!({ "open": path_text })).expect_err("v2 refused");
        assert_eq!(reason(&err), Some("visual_log_newer_version"), "{err:?}");
        assert!(err.message.contains("version 2"), "{}", err.message);
        let view = configure(app.world_mut(), &json!({})).expect("read");
        assert_eq!(view["source"], "edit", "a refused open keeps the live view");
        assert_eq!(view["entries"].as_array().map(Vec::len), Some(1));
        bytes[4..8].copy_from_slice(&0u32.to_le_bytes());
        std::fs::write(&path, &bytes).expect("write v0");
        let err = configure(app.world_mut(), &json!({ "open": path_text })).expect_err("v0 refused");
        assert_eq!(reason(&err), Some("visual_log_unsupported_version"), "{err:?}");
    }

    #[test]
    fn visual_log_panel_save_and_open_error_codes() {
        let dir = regia_test_utils::TempDir::new("visual-log-panel-errors");
        let path = dir.path().join("x.vislog");
        let path_text = path.to_string_lossy().into_owned();
        let mut world = World::new();
        let err = configure(&mut world, &json!({ "save": path_text })).expect_err("nothing to save");
        assert_eq!(reason(&err), Some("visual_log_empty"));
        assert!(!path.exists());
        world.insert_resource(VisualLog::default());
        for bad in [
            json!({ "save": 3 }),
            json!({ "open": "" }),
            json!({ "live": "yes" }),
            json!({ "open": path_text, "save": path_text }),
            json!({ "open": path_text, "live": true }),
        ] {
            let err = configure(&mut world, &bad).expect_err("invalid");
            assert_eq!(reason(&err), Some("invalid_params"), "{bad}");
        }
        let err = configure(&mut world, &json!({ "open": "../outside.vislog" })).expect_err("outside");
        assert_eq!(reason(&err), Some("path_outside_project"), "{err:?}");
        let err = configure(&mut world, &json!({ "open": path_text })).expect_err("missing");
        assert_eq!(reason(&err), Some("visual_log_io"));
        std::fs::write(&path, b"RVLG").expect("cut file");
        let err = configure(&mut world, &json!({ "open": path_text })).expect_err("cut");
        assert_eq!(reason(&err), Some("visual_log_truncated"));
        std::fs::write(&path, b"not a recording at all").expect("junk");
        let err = configure(&mut world, &json!({ "open": path_text })).expect_err("junk");
        assert_eq!(reason(&err), Some("visual_log_corrupt"));
        // An empty ring saves and opens.
        configure(&mut world, &json!({ "save": path_text })).expect("empty save");
        let opened = configure(&mut world, &json!({ "open": path_text })).expect("empty open");
        assert_eq!(opened["frame_count"], 0);
        assert_eq!(opened["frame"], Value::Null);
    }
}
