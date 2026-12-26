// SPDX-License-Identifier: MPL-2.0
//! Per-instance settings and output of play-in-editor's multiplayer sessions (ADR-13432,
//! `book/agents/pie-instances.md`).
//!
//! **Settings.** The dedicated server and every client have one row: extra command-line arguments,
//! tags, a window size and position, gamepad routing, an audio device and a fixed frame rate; the
//! server row also has a debug draw tint. Rows are per-user view state of the project, written
//! atomically to [`INSTANCES_FILE`] (never into project content, never on the undo stack). A start
//! with separate processes hands each child its row: the arguments go on its command line, the rest
//! goes into its environment ([`apply`]). A row set while a session runs takes effect at the next
//! start.
//!
//! **Output.** Each running instance's lines are kept in a bounded log per instance
//! ([`crate::pie_process::INSTANCE_LOG_LINES`]) and drawn as one tab per instance, plus an "All" tab
//! with every line in arrival order; a console line can be sent to every running instance at once
//! (the server reads it as a server console command; a client started with
//! [`dev_server::PIE_CONSOLE_ENV`] reads it from its standard input).

use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::process::Command;

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_asset_pipeline::dev_server;
use regia_ecs::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::pie_net::{MAX_PIE_CLIENTS, PieNet, PieNetMode};
use crate::pie_process::{INSTANCE_LOG_LINES, PieProcesses, ProcessRole};
use crate::viewport_agent::Handler;

/// The per-user settings file, under the project root.
pub const INSTANCES_FILE: &str = ".regia/pie_instances.ron";

/// The version of [`INSTANCES_FILE`] this editor reads and writes.
pub const INSTANCES_VERSION: u32 = 1;

/// The most extra arguments or tags one instance keeps.
pub const MAX_LIST_ITEMS: usize = 32;

/// The longest argument, tag or audio device name, in bytes.
pub const MAX_TEXT_LEN: usize = 256;

/// The window width and height an instance may ask for, in logical pixels.
pub const WINDOW_SIDE: RangeInclusive<u32> = 64..=16384;

/// The window position an instance may ask for, per axis, in logical pixels.
pub const WINDOW_POS: RangeInclusive<i32> = -32768..=32768;

/// The fixed frame rates an instance may ask for.
pub const FIXED_FPS: RangeInclusive<u32> = 1..=1000;

/// The most lines `editor.pie_instance_log` returns at once.
pub const MAX_LOG_PAGE: u64 = 2000;

/// Which gamepads an instance reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GamepadRoute {
    /// Every connected pad (the default).
    #[default]
    Any,
    /// No pad: the instance plays with keyboard and mouse only.
    None,
    /// The pad with this index alone.
    Pad(u32),
}

impl GamepadRoute {
    /// The highest pad index a route may name.
    pub const MAX_PAD: u32 = 15;

    /// The protocol and environment value: `any`, `none` or the pad index.
    #[must_use]
    pub fn to_json(self) -> Value {
        match self {
            Self::Any => json!("any"),
            Self::None => json!("none"),
            Self::Pad(n) => json!(n),
        }
    }

    /// The [`dev_server::GAMEPAD_ENV`] value.
    #[must_use]
    pub fn env_value(self) -> String {
        match self {
            Self::Any => "any".to_owned(),
            Self::None => "none".to_owned(),
            Self::Pad(n) => n.to_string(),
        }
    }

    /// Reads `any`, `none` or a pad index.
    #[must_use]
    pub fn from_json(value: &Value) -> Option<Self> {
        match value {
            Value::String(s) if s == "any" => Some(Self::Any),
            Value::String(s) if s == "none" => Some(Self::None),
            v => v
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .filter(|n| *n <= Self::MAX_PAD)
                .map(Self::Pad),
        }
    }
}

/// One instance's settings.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct InstanceSettings {
    /// Appended to the instance's command line, one entry per argument.
    pub extra_args: Vec<String>,
    /// Free labels handed to the instance ([`dev_server::PIE_TAGS_ENV`], comma-separated).
    pub tags: Vec<String>,
    /// The window size of a windowed client, `[width, height]` in logical pixels.
    pub window_size: Option<[u32; 2]>,
    /// The window position of a windowed client, `[x, y]` in logical pixels.
    pub window_pos: Option<[i32; 2]>,
    /// Which gamepads the instance reads.
    pub gamepad: GamepadRoute,
    /// The audio output device name; empty is the system default, `off` runs without audio.
    pub audio_device: String,
    /// A fixed frame rate (frames per second); `None` keeps the instance's own pacing.
    pub fixed_fps: Option<u32>,
    /// The debug draw tint, RGBA (the server row only).
    pub debug_tint: Option<[u8; 4]>,
}

impl InstanceSettings {
    /// Whether every field is at its default (such a row is not written).
    #[must_use]
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// The protocol view.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "extra_args": self.extra_args,
            "tags": self.tags,
            "window_size": self.window_size,
            "window_pos": self.window_pos,
            "gamepad": self.gamepad.to_json(),
            "audio_device": self.audio_device,
            "fixed_fps": self.fixed_fps,
            "debug_tint": self.debug_tint,
        })
    }
}

/// The contents of [`INSTANCES_FILE`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct InstancesDoc {
    /// [`INSTANCES_VERSION`].
    pub format_version: u32,
    /// The dedicated server's row.
    pub server: InstanceSettings,
    /// Client rows by client index; a missing row is the default.
    pub clients: Vec<InstanceSettings>,
}

impl Default for InstancesDoc {
    fn default() -> Self {
        Self {
            format_version: INSTANCES_VERSION,
            server: InstanceSettings::default(),
            clients: Vec::new(),
        }
    }
}

impl InstancesDoc {
    /// The row of `role` (the default when it has none).
    #[must_use]
    pub fn get(&self, role: ProcessRole) -> InstanceSettings {
        match role {
            ProcessRole::Server => self.server.clone(),
            ProcessRole::Client(k) => self.clients.get(k as usize).cloned().unwrap_or_default(),
        }
    }

    /// Replaces the row of `role`; trailing default client rows are dropped.
    pub fn set(&mut self, role: ProcessRole, settings: InstanceSettings) {
        match role {
            ProcessRole::Server => self.server = settings,
            ProcessRole::Client(k) => {
                let k = k as usize;
                if self.clients.len() <= k {
                    self.clients.resize(k + 1, InstanceSettings::default());
                }
                self.clients[k] = settings;
                while self.clients.last().is_some_and(InstanceSettings::is_default) {
                    self.clients.pop();
                }
            }
        }
    }
}

/// A refused value: `code` is the lowercase protocol code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceError {
    /// `pie_instance_unknown`, `pie_instance_field` or `pie_instance_server_only`.
    pub code: &'static str,
    /// Human text.
    pub message: String,
}

fn refuse<T>(code: &'static str, message: impl Into<String>) -> Result<T, InstanceError> {
    Err(InstanceError {
        code,
        message: message.into(),
    })
}

fn check_list(field: &str, items: &[String], tags: bool) -> Result<(), InstanceError> {
    if items.len() > MAX_LIST_ITEMS {
        return refuse(
            "pie_instance_field",
            format!("`{field}` holds at most {MAX_LIST_ITEMS} entries"),
        );
    }
    for item in items {
        if item.len() > MAX_TEXT_LEN || item.contains(['\n', '\r', '\0']) {
            return refuse(
                "pie_instance_field",
                format!("`{field}` entries are one line of at most {MAX_TEXT_LEN} bytes"),
            );
        }
        if tags && (item.trim().is_empty() || item.contains(',') || item.trim() != item) {
            return refuse(
                "pie_instance_field",
                format!("tag {item:?}: a tag is not empty, has no comma and no outer spaces"),
            );
        }
    }
    Ok(())
}

/// Checks the values of `settings` for `role`.
///
/// # Errors
///
/// `pie_instance_field` for a value out of range, `pie_instance_server_only` for a client with a
/// debug tint.
pub fn validate(role: ProcessRole, settings: &InstanceSettings) -> Result<(), InstanceError> {
    check_list("extra_args", &settings.extra_args, false)?;
    check_list("tags", &settings.tags, true)?;
    if let Some([w, h]) = settings.window_size
        && !(WINDOW_SIDE.contains(&w) && WINDOW_SIDE.contains(&h))
    {
        return refuse(
            "pie_instance_field",
            format!(
                "window_size {w} x {h}: each side is {} to {}",
                WINDOW_SIDE.start(),
                WINDOW_SIDE.end()
            ),
        );
    }
    if let Some([x, y]) = settings.window_pos
        && !(WINDOW_POS.contains(&x) && WINDOW_POS.contains(&y))
    {
        return refuse(
            "pie_instance_field",
            format!(
                "window_pos {x}, {y}: each axis is {} to {}",
                WINDOW_POS.start(),
                WINDOW_POS.end()
            ),
        );
    }
    if let GamepadRoute::Pad(n) = settings.gamepad
        && n > GamepadRoute::MAX_PAD
    {
        return refuse(
            "pie_instance_field",
            format!("gamepad {n}: a pad index is 0 to {}", GamepadRoute::MAX_PAD),
        );
    }
    if settings.audio_device.len() > MAX_TEXT_LEN || settings.audio_device.contains(['\n', '\r', '\0']) {
        return refuse(
            "pie_instance_field",
            format!("audio_device is one line of at most {MAX_TEXT_LEN} bytes"),
        );
    }
    if let Some(fps) = settings.fixed_fps
        && !FIXED_FPS.contains(&fps)
    {
        return refuse(
            "pie_instance_field",
            format!(
                "fixed_fps {fps}: a rate is {} to {}",
                FIXED_FPS.start(),
                FIXED_FPS.end()
            ),
        );
    }
    if settings.debug_tint.is_some() && role != ProcessRole::Server {
        return refuse(
            "pie_instance_server_only",
            "debug_tint is a server setting; clients have none",
        );
    }
    Ok(())
}

/// Hands `settings` to a child about to start: the extra arguments go on its command line, the
/// other fields into its environment (the variables of [`dev_server`]).
pub fn apply(settings: &InstanceSettings, cmd: &mut Command) {
    cmd.args(&settings.extra_args);
    if !settings.tags.is_empty() {
        cmd.env(dev_server::PIE_TAGS_ENV, settings.tags.join(","));
    }
    if let Some([w, h]) = settings.window_size {
        cmd.env(dev_server::WINDOW_SIZE_ENV, format!("{w}x{h}"));
    }
    if let Some([x, y]) = settings.window_pos {
        cmd.env(dev_server::WINDOW_POS_ENV, format!("{x},{y}"));
    }
    if settings.gamepad != GamepadRoute::Any {
        cmd.env(dev_server::GAMEPAD_ENV, settings.gamepad.env_value());
    }
    match settings.audio_device.as_str() {
        "" => {}
        "off" => {
            cmd.env("REGIA_AUDIO", "off");
        }
        device => {
            // Windowed clients start with audio off; a named device turns it back on.
            cmd.env_remove("REGIA_AUDIO")
                .env(dev_server::AUDIO_DEVICE_ENV, device);
        }
    }
    if let Some(fps) = settings.fixed_fps {
        cmd.env(dev_server::FIXED_FPS_ENV, fps.to_string());
    }
    if let Some([r, g, b, a]) = settings.debug_tint {
        cmd.env(dev_server::DEBUG_TINT_ENV, format!("{r},{g},{b},{a}"));
    }
}

/// Splits a command-line field into arguments: whitespace separates them, double quotes keep
/// whitespace inside one. Inside quotes, escape a backslash or a quote with a backslash.
#[must_use]
pub fn split_args(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut started = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if quoted && matches!(chars.peek(), Some('"' | '\\')) => {
                if let Some(escaped) = chars.next() {
                    current.push(escaped);
                }
            }
            '"' => {
                quoted = !quoted;
                started = true;
            }
            c if c.is_whitespace() && !quoted => {
                if started {
                    out.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            c => {
                current.push(c);
                started = true;
            }
        }
    }
    if started {
        out.push(current);
    }
    out
}

/// Joins arguments for the command-line field ([`split_args`] reads it back).
#[must_use]
pub fn join_args(args: &[String]) -> String {
    args.iter()
        .map(|a| {
            if a.is_empty() || a.chars().any(|c| c.is_whitespace() || c == '"') {
                format!("\"{}\"", a.replace('\\', "\\\\").replace('"', "\\\""))
            } else {
                a.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Splits a comma-separated tag field; blank entries are dropped.
#[must_use]
pub fn split_tags(text: &str) -> Vec<String> {
    text.split(',')
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The open project's instance rows and where they are saved.
#[derive(Resource, Debug, Default)]
pub struct PieInstances {
    doc: InstancesDoc,
    loaded_for: Option<Option<PathBuf>>,
    error: Option<String>,
    keep_file: bool,
    pending_save: bool,
    ui: OutputUi,
}

/// The Net tab's instance output state (view state, not saved).
#[derive(Debug, Default)]
struct OutputUi {
    tab: Option<OutputTab>,
    console: String,
    last_broadcast: Option<String>,
    drafts: Vec<(ProcessRole, RowDraft)>,
}

/// One output tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutputTab {
    All,
    Instance(ProcessRole),
}

/// The text fields of one row while they are typed in.
#[derive(Debug, Default, Clone)]
struct RowDraft {
    args: String,
    tags: String,
    audio: String,
    /// One of the row's text fields has focus: the draft is not refreshed from the row.
    editing: bool,
}

impl PieInstances {
    /// The rows.
    #[must_use]
    pub fn doc(&self) -> &InstancesDoc {
        &self.doc
    }

    /// The last read or write failure.
    #[must_use]
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// The file the rows are saved to (`None` without a project).
    #[must_use]
    pub fn file(&self) -> Option<PathBuf> {
        self.loaded_for
            .clone()
            .flatten()
            .map(|root| root.join(INSTANCES_FILE))
    }

    /// Reads [`INSTANCES_FILE`] under `root` when the project changed since the last read. A missing
    /// file is no rows; an unreadable one is no rows and [`Self::error`], and it is never overwritten.
    pub fn ensure_loaded(&mut self, root: Option<&Path>) {
        let root = root.map(Path::to_path_buf);
        if self.loaded_for.as_ref() == Some(&root) {
            return;
        }
        self.doc = InstancesDoc::default();
        self.error = None;
        self.keep_file = false;
        self.pending_save = false;
        self.ui.drafts.clear();
        if let Some(root) = &root {
            let path = root.join(INSTANCES_FILE);
            match std::fs::read_to_string(&path) {
                Ok(text) => match ron::from_str::<InstancesDoc>(&text) {
                    Ok(doc) if doc.format_version == INSTANCES_VERSION => self.doc = doc,
                    Ok(doc) => {
                        self.error = Some(format!(
                            "{} has format_version {} (this editor reads {INSTANCES_VERSION}); it is ignored",
                            path.display(),
                            doc.format_version
                        ));
                    }
                    Err(e) => self.error = Some(format!("cannot read {}: {e}", path.display())),
                },
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => self.error = Some(format!("cannot read {}: {e}", path.display())),
            }
            self.keep_file = self.error.is_some();
        }
        self.loaded_for = Some(root);
    }

    /// Checks and stores the row of `role`, then writes the file. Returns whether it was written
    /// (`false` without a project, or when the file could not be read or written: see
    /// [`Self::error`]).
    ///
    /// # Errors
    ///
    /// See [`validate`]; nothing changes then.
    pub fn set(&mut self, role: ProcessRole, settings: InstanceSettings) -> Result<bool, InstanceError> {
        validate(role, &settings)?;
        self.doc.set(role, settings);
        Ok(self.save())
    }

    /// Writes the rows atomically (`false` when they were not written).
    fn save(&mut self) -> bool {
        self.pending_save = false;
        let Some(path) = self.file() else {
            return false;
        };
        if self.keep_file {
            return false;
        }
        let text = match ron::ser::to_string_pretty(&self.doc, regia_core::ron_pretty()) {
            Ok(t) => t,
            Err(e) => {
                self.error = Some(format!("cannot write {}: {e}", path.display()));
                return false;
            }
        };
        match crate::atomic_write::write_atomic(&path, text.as_bytes()) {
            Ok(()) => {
                self.error = None;
                true
            }
            Err(e) => {
                tracing::warn!(target: "regia_editor", "PIE instance settings not saved: {e}");
                self.error = Some(e);
                false
            }
        }
    }
}

/// The instance rows a session with `net`'s configuration has: the server (dedicated mode) and one
/// per client.
#[must_use]
pub fn roles(mode: PieNetMode, clients: u32) -> Vec<ProcessRole> {
    let server = (mode == PieNetMode::Dedicated).then_some(ProcessRole::Server);
    server
        .into_iter()
        .chain((0..clients.min(MAX_PIE_CLIENTS)).map(ProcessRole::Client))
        .collect()
}

/// Loads the open project's rows into the world's [`PieInstances`] (inserted when missing).
pub fn sync(world: &mut World) {
    let root = crate::matgraph_editor::project_root(world);
    world
        .get_resource_or_insert_with::<PieInstances>(Default::default)
        .ensure_loaded(root.as_deref());
}

/// The rows to hand to a start, read from the world (loaded first).
#[must_use]
pub fn doc_for_start(world: &mut World) -> InstancesDoc {
    sync(world);
    world.resource::<PieInstances>().doc.clone()
}

fn role_label(role: ProcessRole) -> String {
    match role {
        ProcessRole::Server => tr!("ed-pie-instances-server", "Server"),
        ProcessRole::Client(k) => tr!("ed-pie-instances-client", "Client { $k }", k = k),
    }
}

/// Draws the per-instance rows (Net tab, "Instances").
pub fn settings_panel(ui: &mut egui::Ui, world: &mut World) {
    let _span = tracing::trace_span!("pie_instances_panel").entered();
    sync(world);
    let (mode, clients) = world
        .get_resource::<PieNet>()
        .map_or((PieNetMode::Offline, 0), |n| (n.mode, n.clients));
    let mut state = world.remove_resource::<PieInstances>().unwrap_or_default();
    egui::CollapsingHeader::new(tr!("ed-pie-instances-title", "Instances"))
        .id_salt("pie-instances")
        .default_open(false)
        .show(ui, |ui| {
            ui.weak(tr!(
                "ed-pie-instances-hint",
                "Per-instance settings, saved for you in this project. Changes apply at the next start."
            ));
            if let Some(e) = &state.error {
                let kib_status_color_1 =
                    crate::theme::tone(ui.ctx(), crate::theme::Tone::Error, egui::Color32::LIGHT_RED);
                ui.colored_label(
                    kib_status_color_1,
                    crate::controls::status_line(crate::theme::Tone::Error, e.as_str()),
                );
            }
            let rows = roles(mode, clients);
            if rows.is_empty() {
                ui.label(tr!(
                    "ed-pie-instances-none",
                    "No instances: set listen or dedicated and at least one client."
                ));
            }
            for role in rows {
                ui.push_id(role.prefix(), |ui| {
                    egui::CollapsingHeader::new(role_label(role))
                        .default_open(false)
                        .show(ui, |ui| row_ui(ui, &mut state, role));
                });
            }
        });
    // One write after a drag or an edit ends, not one per frame while it runs.
    if state.pending_save && !ui.ctx().egui_is_using_pointer() {
        state.save();
    }
    world.insert_resource(state);
}

/// A labelled single-line field bound to `text`; returns whether it was committed (focus left or
/// Enter) and whether it has focus.
fn text_field(ui: &mut egui::Ui, label: String, hint: String, text: &mut String) -> (bool, bool) {
    let label = ui.label(label);
    let edit = ui.add(crate::controls::floor_singleline(ui, text).hint_text(hint));
    let edit = edit.labelled_by(label.id);
    ui.end_row();
    (edit.lost_focus(), edit.has_focus())
}

fn row_ui(ui: &mut egui::Ui, state: &mut PieInstances, role: ProcessRole) {
    let mut row = state.doc.get(role);
    let before = row.clone();
    let draft_index = match state.ui.drafts.iter().position(|(r, _)| *r == role) {
        Some(i) => i,
        None => {
            state.ui.drafts.push((role, RowDraft::default()));
            state.ui.drafts.len() - 1
        }
    };
    let mut draft = state.ui.drafts[draft_index].1.clone();
    if !draft.editing {
        draft = RowDraft {
            args: join_args(&row.extra_args),
            tags: row.tags.join(", "),
            audio: row.audio_device.clone(),
            editing: false,
        };
    }
    let mut commit = false;
    let mut editing = false;
    egui::Grid::new("pie-instance-row").num_columns(2).show(ui, |ui| {
        let (c, f) = text_field(
            ui,
            tr!("ed-pie-instances-extra-arguments", "Extra arguments"),
            tr!(
                "ed-pie-instances-extra-arguments-hint",
                "--flag value \"with spaces\""
            ),
            &mut draft.args,
        );
        commit |= c;
        editing |= f;
        let (c, f) = text_field(
            ui,
            tr!("ed-pie-instances-tags", "Tags"),
            tr!("ed-pie-instances-tags-hint", "comma-separated"),
            &mut draft.tags,
        );
        commit |= c;
        editing |= f;
        let size_label = ui.label(tr!("ed-pie-instances-window-size", "Window size"));
        ui.horizontal(|ui| {
            let mut on = row.window_size.is_some();
            let check = ui.checkbox(&mut on, "").labelled_by(size_label.id);
            if check.changed() {
                row.window_size = on.then_some([1280, 720]);
            }
            if let Some([w, h]) = row.window_size.as_mut() {
                let width = ui.label(tr!("ed-pie-instances-width", "Width"));
                ui.add(egui::DragValue::new(w).range(WINDOW_SIDE))
                    .labelled_by(width.id);
                let height = ui.label(tr!("ed-pie-instances-height", "Height"));
                ui.add(egui::DragValue::new(h).range(WINDOW_SIDE))
                    .labelled_by(height.id);
            }
        });
        ui.end_row();
        let pos_label = ui.label(tr!("ed-pie-instances-window-position", "Window position"));
        ui.horizontal(|ui| {
            let mut on = row.window_pos.is_some();
            let check = ui.checkbox(&mut on, "").labelled_by(pos_label.id);
            if check.changed() {
                row.window_pos = on.then_some([0, 0]);
            }
            if let Some([x, y]) = row.window_pos.as_mut() {
                let x_label = ui.label(tr!("ed-pie-instances-position-x", "X"));
                ui.add(egui::DragValue::new(x).range(WINDOW_POS))
                    .labelled_by(x_label.id);
                let y_label = ui.label(tr!("ed-pie-instances-position-y", "Y"));
                ui.add(egui::DragValue::new(y).range(WINDOW_POS))
                    .labelled_by(y_label.id);
            }
        });
        ui.end_row();
        let gamepad_label = ui.label(tr!("ed-pie-instances-gamepad", "Gamepad"));
        let shown = match row.gamepad {
            GamepadRoute::Any => tr!("ed-pie-instances-gamepad-any", "Any pad"),
            GamepadRoute::None => tr!("ed-pie-instances-gamepad-none", "No pad"),
            GamepadRoute::Pad(n) => tr!("ed-pie-instances-gamepad-pad", "Pad { $n }", n = n),
        };
        egui::ComboBox::from_id_salt("pie-instance-gamepad")
            .selected_text(shown)
            .show_ui(ui, |ui| {
                ui.selectable_value(
                    &mut row.gamepad,
                    GamepadRoute::Any,
                    tr!("ed-pie-instances-gamepad-any", "Any pad"),
                );
                ui.selectable_value(
                    &mut row.gamepad,
                    GamepadRoute::None,
                    tr!("ed-pie-instances-gamepad-none", "No pad"),
                );
                for n in 0..=GamepadRoute::MAX_PAD {
                    ui.selectable_value(
                        &mut row.gamepad,
                        GamepadRoute::Pad(n),
                        tr!("ed-pie-instances-gamepad-pad", "Pad { $n }", n = n),
                    );
                }
            })
            .response
            .labelled_by(gamepad_label.id);
        ui.end_row();
        let (c, f) = text_field(
            ui,
            tr!("ed-pie-instances-audio-device", "Audio device"),
            tr!(
                "ed-pie-instances-audio-device-hint",
                "blank: default; off: no audio"
            ),
            &mut draft.audio,
        );
        commit |= c;
        editing |= f;
        let fps_label = ui.label(tr!("ed-pie-instances-fixed-frame-rate", "Fixed frame rate"));
        ui.horizontal(|ui| {
            let mut on = row.fixed_fps.is_some();
            let check = ui.checkbox(&mut on, "").labelled_by(fps_label.id);
            if check.changed() {
                row.fixed_fps = on.then_some(60);
            }
            if let Some(fps) = row.fixed_fps.as_mut() {
                ui.add(egui::DragValue::new(fps).range(FIXED_FPS))
                    .labelled_by(fps_label.id);
            }
        });
        ui.end_row();
        if role == ProcessRole::Server {
            let tint_label = ui.label(tr!("ed-pie-instances-debug-tint", "Debug draw tint"));
            ui.horizontal(|ui| {
                let mut on = row.debug_tint.is_some();
                let check = ui.checkbox(&mut on, "").labelled_by(tint_label.id);
                if check.changed() {
                    row.debug_tint = on.then_some([255, 128, 0, 255]);
                }
                if let Some(tint) = row.debug_tint.as_mut() {
                    ui.color_edit_button_srgba_unmultiplied(tint)
                        .labelled_by(tint_label.id);
                }
            });
            ui.end_row();
        }
    });
    if commit {
        row.extra_args = split_args(&draft.args);
        row.tags = split_tags(&draft.tags);
        row.audio_device = draft.audio.trim().to_owned();
    }
    draft.editing = editing;
    state.ui.drafts[draft_index].1 = draft;
    if row != before {
        match validate(role, &row) {
            Ok(()) => {
                state.doc.set(role, row);
                state.pending_save = true;
            }
            Err(e) => state.error = Some(format!("{}: {}", e.code, e.message)),
        }
    }
}

/// Draws the per-instance output tabs and the broadcast line (Net tab, separate processes).
pub fn output_panel(ui: &mut egui::Ui, world: &mut World) {
    let _span = tracing::trace_span!("pie_instances_output").entered();
    let has_output = world
        .get_resource::<PieProcesses>()
        .is_some_and(|p| p.instance_logs().next().is_some());
    if !has_output {
        return;
    }
    let mut state = world.remove_resource::<PieInstances>().unwrap_or_default();
    let send = output_ui(ui, world.resource::<PieProcesses>(), &mut state.ui);
    if let Some(line) = send {
        let report = world.resource_mut::<PieProcesses>().broadcast(&line);
        state.ui.last_broadcast = Some(tr!(
            "ed-pie-instances-sent",
            "Sent to { $n } instances ({ $failed } failed)",
            n = report.reached.len(),
            failed = report.failed.len()
        ));
    }
    world.insert_resource(state);
}

/// The output tabs and the broadcast line; returns a line to send.
fn output_ui(ui: &mut egui::Ui, procs: &PieProcesses, view: &mut OutputUi) -> Option<String> {
    let mut send = None;
    egui::CollapsingHeader::new(tr!("ed-pie-instances-output", "Instance output"))
        .id_salt("pie-instance-output")
        .default_open(true)
        .show(ui, |ui| {
            let tabs: Vec<ProcessRole> = procs.instance_logs().map(|(role, _)| role).collect();
            let mut tab = view.tab.unwrap_or(OutputTab::All);
            if let OutputTab::Instance(role) = tab
                && !tabs.contains(&role)
            {
                tab = OutputTab::All;
            }
            ui.horizontal_wrapped(|ui| {
                ui.selectable_value(&mut tab, OutputTab::All, tr!("ed-pie-instances-all", "All"));
                for role in &tabs {
                    let name = if procs.process_alive(*role) {
                        role_label(*role)
                    } else {
                        tr!(
                            "ed-pie-instances-exited-tab",
                            "{ $name } (exited)",
                            name = role_label(*role)
                        )
                    };
                    ui.selectable_value(&mut tab, OutputTab::Instance(*role), name);
                }
            });
            view.tab = Some(tab);
            let log = match tab {
                OutputTab::All => Some(procs.all_log()),
                OutputTab::Instance(role) => procs
                    .instance_logs()
                    .find(|(r, _)| *r == role)
                    .map(|(_, log)| log),
            };
            let rows = log.map_or(0, crate::pie_process::InstanceLog::len);
            let row_height = ui.text_style_height(&egui::TextStyle::Monospace);
            let salt = match tab {
                OutputTab::All => "all".to_owned(),
                OutputTab::Instance(role) => role.prefix(),
            };
            // Only the visible rows are laid out (a log holds up to a few thousand lines).
            egui::ScrollArea::vertical()
                .id_salt(("pie-instance-output-lines", salt))
                .max_height(row_height * 16.0)
                .stick_to_bottom(true)
                .auto_shrink([false, true])
                .show_rows(ui, row_height, rows, |ui, range| {
                    for i in range {
                        if let Some(line) = log.and_then(|l| l.get(i)) {
                            ui.monospace(line.as_str());
                        }
                    }
                });
            ui.horizontal(|ui| {
                let label = ui.label(tr!("ed-pie-instances-console", "Console (all instances)"));
                let edit = ui
                    .add(
                        crate::controls::floor_singleline(ui, &mut view.console).hint_text(tr!(
                            "ed-pie-instances-console-hint",
                            "a command for every instance"
                        )),
                    )
                    .labelled_by(label.id);
                let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                let button = ui.button(tr!("ed-pie-instances-send-to-all", "Send to all"));
                if (enter || button.clicked()) && !view.console.trim().is_empty() {
                    send = Some(std::mem::take(&mut view.console).trim().to_owned());
                }
            });
            if let Some(last) = &view.last_broadcast {
                ui.weak(last.as_str());
            }
        });
    send
}

fn rpc(e: &InstanceError) -> RpcError {
    let hint = match e.code {
        "pie_instance_unknown" => {
            "`instance` is \"server\" (dedicated mode) or a client index below editor.pie_net_config's clients"
        }
        "pie_instance_server_only" => "set debug_tint on instance \"server\"",
        _ => "see book/agents/pie-instances.md for the ranges",
    };
    RpcError::new(INVALID_PARAMS, e.code, e.message.clone(), hint)
}

/// Reads `instance`: `"server"` or a client index (`"all"` too when `all` is allowed; `None` then).
fn parse_instance(params: &Value, all: bool) -> Result<Option<ProcessRole>, InstanceError> {
    match params.get("instance") {
        Some(Value::String(s)) if s == "server" => Ok(Some(ProcessRole::Server)),
        Some(Value::String(s)) if s == "all" && all => Ok(None),
        Some(v) => match v.as_u64().and_then(|n| u32::try_from(n).ok()) {
            Some(k) if k < MAX_PIE_CLIENTS => Ok(Some(ProcessRole::Client(k))),
            _ => refuse(
                "pie_instance_unknown",
                format!(
                    "instance {v}: \"server\", a client index{}",
                    if all { " or \"all\"" } else { "" }
                ),
            ),
        },
        None if all => Ok(None),
        None => refuse("pie_instance_unknown", "`instance` is required"),
    }
}

fn row_json(role: ProcessRole, settings: &InstanceSettings) -> Value {
    let mut v = settings.to_json();
    if let Value::Object(map) = &mut v {
        let instance = match role {
            ProcessRole::Server => json!("server"),
            ProcessRole::Client(k) => json!(k),
        };
        map.insert("instance".into(), instance);
        map.insert("label".into(), json!(role.prefix()));
    }
    v
}

fn listing(world: &mut World) -> Value {
    sync(world);
    let (mode, clients) = world
        .get_resource::<PieNet>()
        .map_or((PieNetMode::Offline, 0), |n| (n.mode, n.clients));
    let state = world.resource::<PieInstances>();
    let rows: Vec<Value> = roles(mode, clients)
        .into_iter()
        .map(|r| row_json(r, &state.doc.get(r)))
        .collect();
    json!({
        "mode": mode.as_str(),
        "clients": clients,
        "file": state.file().map(|p| p.display().to_string()),
        "error": state.error(),
        "instances": rows,
    })
}

/// `editor.pie_instances`.
fn pie_instances(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    Ok(listing(world))
}

fn string_list(params: &Value, key: &str) -> Result<Option<Vec<String>>, InstanceError> {
    match params.get(key) {
        None => Ok(None),
        Some(Value::Array(items)) => items
            .iter()
            .map(|v| v.as_str().map(str::to_owned))
            .collect::<Option<Vec<_>>>()
            .map(Some)
            .ok_or_else(|| InstanceError {
                code: "pie_instance_field",
                message: format!("`{key}` is an array of strings"),
            }),
        Some(_) => refuse("pie_instance_field", format!("`{key}` is an array of strings")),
    }
}

/// Reads an optional fixed-size integer array: absent → no change, `null` → clear.
fn opt_array<T: TryFrom<i64>, const N: usize>(
    params: &Value,
    key: &str,
) -> Result<Option<Option<[T; N]>>, InstanceError> {
    let bad = || InstanceError {
        code: "pie_instance_field",
        message: format!("`{key}` is null or an array of {N} whole numbers"),
    };
    match params.get(key) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(Value::Array(items)) if items.len() == N => {
            let mut out = Vec::with_capacity(N);
            for item in items {
                let n = item.as_i64().ok_or_else(bad)?;
                out.push(T::try_from(n).map_err(|_| bad())?);
            }
            let array: [T; N] = out.try_into().map_err(|_| bad())?;
            Ok(Some(Some(array)))
        }
        Some(_) => Err(bad()),
    }
}

/// Applies the fields present in `params` to `row`.
fn patch(row: &mut InstanceSettings, params: &Value) -> Result<(), InstanceError> {
    if params.get("reset").and_then(Value::as_bool) == Some(true) {
        *row = InstanceSettings::default();
    }
    if let Some(args) = string_list(params, "extra_args")? {
        row.extra_args = args;
    }
    if let Some(tags) = string_list(params, "tags")? {
        row.tags = tags;
    }
    if let Some(size) = opt_array::<u32, 2>(params, "window_size")? {
        row.window_size = size;
    }
    if let Some(pos) = opt_array::<i32, 2>(params, "window_pos")? {
        row.window_pos = pos;
    }
    if let Some(v) = params.get("gamepad") {
        row.gamepad = GamepadRoute::from_json(v).ok_or_else(|| InstanceError {
            code: "pie_instance_field",
            message: format!(
                "gamepad {v}: \"any\", \"none\" or a pad index 0 to {}",
                GamepadRoute::MAX_PAD
            ),
        })?;
    }
    match params.get("audio_device") {
        None => {}
        Some(Value::Null) => row.audio_device.clear(),
        Some(Value::String(s)) => row.audio_device = s.trim().to_owned(),
        Some(_) => return refuse("pie_instance_field", "`audio_device` is a string or null"),
    }
    match params.get("fixed_fps") {
        None => {}
        Some(Value::Null) => row.fixed_fps = None,
        Some(v) => {
            row.fixed_fps =
                Some(
                    v.as_u64()
                        .and_then(|n| u32::try_from(n).ok())
                        .ok_or_else(|| InstanceError {
                            code: "pie_instance_field",
                            message: "`fixed_fps` is null or a whole number".into(),
                        })?,
                );
        }
    }
    if let Some(tint) = opt_array::<u8, 4>(params, "debug_tint")? {
        row.debug_tint = tint;
    }
    Ok(())
}

/// `editor.pie_instance_set`.
fn pie_instance_set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let role = parse_instance(params, false)
        .map_err(|e| rpc(&e))?
        .ok_or_else(|| {
            rpc(&InstanceError {
                code: "pie_instance_unknown",
                message: "`instance` is required".into(),
            })
        })?;
    let (mode, clients) = world
        .get_resource::<PieNet>()
        .map_or((PieNetMode::Offline, 0), |n| (n.mode, n.clients));
    if let ProcessRole::Client(k) = role
        && k >= clients
    {
        return Err(rpc(&InstanceError {
            code: "pie_instance_unknown",
            message: format!("client {k}: the session has {clients} clients"),
        }));
    }
    sync(world);
    let mut state = world.resource_mut::<PieInstances>();
    let mut row = state.doc.get(role);
    patch(&mut row, params).map_err(|e| rpc(&e))?;
    let saved = state.set(role, row.clone()).map_err(|e| rpc(&e))?;
    state.ui.drafts.retain(|(r, _)| *r != role);
    let file = state.file().map(|p| p.display().to_string());
    let error = state.error().map(str::to_owned);
    Ok(json!({
        "instance": row_json(role, &row),
        "saved": saved,
        "file": file,
        "error": error,
        "server_used": mode == PieNetMode::Dedicated,
    }))
}

/// `editor.pie_instance_log`.
fn pie_instance_log(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let role = parse_instance(params, true).map_err(|e| rpc(&e))?;
    let limit = match params.get("limit") {
        None | Some(Value::Null) => 200,
        Some(v) => v
            .as_u64()
            .ok_or_else(|| RpcError::invalid_params("`limit` must be a whole number"))?
            .clamp(1, MAX_LOG_PAGE),
    };
    let from = match params.get("from") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_u64()
                .ok_or_else(|| RpcError::invalid_params("`from` must be a whole number"))?,
        ),
    };
    let mut procs = world.get_resource_or_insert_with::<PieProcesses>(Default::default);
    procs.pump();
    let log = match role {
        None => Some(procs.all_log()),
        Some(r) => procs.instance_logs().find(|(x, _)| *x == r).map(|(_, l)| l),
    };
    let Some(log) = log else {
        let label = role.map_or_else(|| "all".to_owned(), ProcessRole::prefix);
        return Err(RpcError::new(
            INVALID_PARAMS,
            "pie_instance_no_log",
            format!("{label} has no output in this session"),
            "editor.pie_processes lists the instances that ran",
        ));
    };
    let first = log.first();
    let total = log.total();
    let start = from
        .map_or_else(|| total.saturating_sub(limit), |f| f.max(first))
        .min(total);
    let lines: Vec<String> = log.range(start, limit).cloned().collect();
    let running = role.map_or_else(|| procs.alive() > 0, |r| procs.process_alive(r));
    let capacity = if role.is_none() {
        crate::pie_process::ALL_LOG_LINES
    } else {
        INSTANCE_LOG_LINES
    };
    Ok(json!({
        "instance": match role {
            None => json!("all"),
            Some(ProcessRole::Server) => json!("server"),
            Some(ProcessRole::Client(k)) => json!(k),
        },
        "label": role.map_or_else(|| "all".to_owned(), ProcessRole::prefix),
        "running": running,
        "first": first,
        "total": total,
        "from": start,
        "lines": lines,
        "capacity": capacity,
    }))
}

/// `editor.pie_console_broadcast`.
fn pie_console_broadcast(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let line = params
        .get("line")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::invalid_params("`line` is a string"))?;
    let line = line.trim();
    if line.is_empty() || line.contains(['\n', '\r']) {
        return Err(RpcError::new(
            INVALID_PARAMS,
            "pie_broadcast_empty",
            "the console line is empty or has a line break",
            "send one non-empty line",
        ));
    }
    let mut procs = world.get_resource_or_insert_with::<PieProcesses>(Default::default);
    procs.pump();
    let report = procs.broadcast(line);
    if report.reached.is_empty() && report.failed.is_empty() {
        return Err(RpcError::new(
            INVALID_PARAMS,
            "pie_broadcast_no_instances",
            "no separate-process instance runs",
            "start play with editor.pie_net_config { separate_processes: true } first",
        ));
    }
    let labels = |roles: &[ProcessRole]| roles.iter().map(|r| r.prefix()).collect::<Vec<_>>();
    Ok(json!({
        "line": line,
        "reached": labels(&report.reached),
        "failed": labels(&report.failed),
    }))
}

const INSTANCE_PARAM: ParamSchema = ParamSchema {
    name: "instance",
    kind: "any",
    required: true,
    description: "\"server\" (the dedicated server) or a 0-based client index.",
};

/// The per-instance methods.
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.pie_instances",
                tool: "pie_instances",
                description: "List play-in-editor's per-instance multiplayer settings: one row per instance of the configured session (the server in dedicated mode, then each client) with its extra arguments, tags, window size and position, gamepad routing, audio device, fixed frame rate and (server) debug draw tint, and the per-user file they are saved to.",
                params: &[],
                result: "{ mode, clients, file, error, instances: [{ instance, label, extra_args, tags, window_size, window_pos, gamepad, audio_device, fixed_fps, debug_tint }] }",
                mutating: false,
                permission: Permission::Read,
            },
            pie_instances as Handler,
        ),
        (
            MethodSchema {
                name: "editor.pie_instance_set",
                tool: "pie_instance_set",
                description: "Set one instance's play-in-editor multiplayer settings and save them to the project's per-user file. Only the fields given change; null clears an optional field; reset: true starts from the defaults. Applies at the next start with separate processes. View state: not on the undo stack.",
                params: &[
                    INSTANCE_PARAM,
                    ParamSchema {
                        name: "extra_args",
                        kind: "array",
                        required: false,
                        description: "Command-line arguments appended to the instance's command, one string per argument (at most 32, 256 bytes each).",
                    },
                    ParamSchema {
                        name: "tags",
                        kind: "array",
                        required: false,
                        description: "Labels for the instance (no comma, no outer spaces); it reads them comma-joined from REGIA_PIE_TAGS.",
                    },
                    ParamSchema {
                        name: "window_size",
                        kind: "array",
                        required: false,
                        description: "[width, height] of a windowed client, 64 to 16384 each, or null.",
                    },
                    ParamSchema {
                        name: "window_pos",
                        kind: "array",
                        required: false,
                        description: "[x, y] of a windowed client, -32768 to 32768 each, or null.",
                    },
                    ParamSchema {
                        name: "gamepad",
                        kind: "any",
                        required: false,
                        description: "\"any\" (default), \"none\" or a pad index 0 to 15.",
                    },
                    ParamSchema {
                        name: "audio_device",
                        kind: "string",
                        required: false,
                        description: "Output device name; empty or null is the default, \"off\" runs without audio.",
                    },
                    ParamSchema {
                        name: "fixed_fps",
                        kind: "integer",
                        required: false,
                        description: "A fixed frame rate 1 to 1000, or null for the instance's own pacing.",
                    },
                    ParamSchema {
                        name: "debug_tint",
                        kind: "array",
                        required: false,
                        description: "Server only: [r, g, b, a] 0 to 255 tinting its debug draw, or null.",
                    },
                    ParamSchema {
                        name: "reset",
                        kind: "boolean",
                        required: false,
                        description: "Start from the default row before applying the other fields.",
                    },
                ],
                result: "{ instance: { instance, label, extra_args, tags, window_size, window_pos, gamepad, audio_device, fixed_fps, debug_tint }, saved, file, error, server_used }",
                mutating: true,
                permission: Permission::Play,
            },
            pie_instance_set as Handler,
        ),
        (
            MethodSchema {
                name: "editor.pie_instance_log",
                tool: "pie_instance_log",
                description: "Read one instance's output in a separate-process play session (its Net tab output tab): \"server\", a client index, or \"all\" (every line in arrival order). Lines are numbered from the session start; older ones past the per-instance capacity are gone (first says where the kept lines begin).",
                params: &[
                    ParamSchema {
                        name: "instance",
                        kind: "any",
                        required: false,
                        description: "\"server\", a 0-based client index, or \"all\" (default).",
                    },
                    ParamSchema {
                        name: "from",
                        kind: "integer",
                        required: false,
                        description: "First line number to return (default: the last `limit` lines).",
                    },
                    ParamSchema {
                        name: "limit",
                        kind: "integer",
                        required: false,
                        description: "Most lines to return (default 200, at most 2000).",
                    },
                ],
                result: "{ instance, label, running, first, total, from, lines, capacity }",
                mutating: false,
                permission: Permission::Read,
            },
            pie_instance_log as Handler,
        ),
        (
            MethodSchema {
                name: "editor.pie_console_broadcast",
                tool: "pie_console_broadcast",
                description: "Send one console line to every running instance of a separate-process play session at once: the dedicated server runs it as a server console command, each client receives it on its console input. Returns the instances it reached and those whose input was closed.",
                params: &[ParamSchema {
                    name: "line",
                    kind: "string",
                    required: true,
                    description: "One console line (no line break).",
                }],
                result: "{ line, reached, failed }",
                mutating: true,
                permission: Permission::Play,
            },
            pie_console_broadcast as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn method(name: &str) -> Handler {
        crate::pie_net::methods()
            .into_iter()
            .find(|(s, _)| s.name == name)
            .map(|(_, h)| h)
            .unwrap_or_else(|| panic!("{name} registered"))
    }

    fn call(world: &mut World, name: &str, params: Value) -> Result<Value, RpcError> {
        method(name)(world, &params)
    }

    fn code(r: &Result<Value, RpcError>) -> String {
        match r {
            Err(e) => e
                .data
                .as_ref()
                .and_then(|d| d["code"].as_str())
                .unwrap_or("")
                .to_owned(),
            Ok(v) => panic!("expected an error, got {v}"),
        }
    }

    fn world_with_project(tag: &str) -> (World, PathBuf) {
        let root = regia_test_utils::unique_temp_dir(tag);
        let mut world = World::new();
        world.insert_resource(crate::agent_ext::EditorProject {
            root: Some(root.clone()),
        });
        let mut net = PieNet::default();
        net.configure(Some(PieNetMode::Dedicated), Some(3), None, None)
            .unwrap_or_else(|e| panic!("configure: {e:?}"));
        world.insert_resource(net);
        (world, root)
    }

    /// PIE-09: the multiplayer options list one row per instance (server, then each client) with
    /// every field, a row is set through the agent twin, and it is saved and read back in a new
    /// editor world on the same project.
    #[test]
    fn pie_instances_list_one_row_per_instance_and_persist() {
        let (mut world, root) = world_with_project("pie-instances-persist");
        let listed = call(&mut world, "editor.pie_instances", json!({})).unwrap_or_else(|e| panic!("{e:?}"));
        let rows = listed["instances"].as_array().expect("rows");
        assert_eq!(rows.len(), 4, "server + 3 clients: {listed:#}");
        assert_eq!(rows[0]["instance"], "server");
        assert_eq!(rows[3]["instance"], 2);
        for key in [
            "extra_args",
            "tags",
            "window_size",
            "window_pos",
            "gamepad",
            "audio_device",
            "fixed_fps",
            "debug_tint",
        ] {
            assert!(rows[1].get(key).is_some(), "{key} in {listed:#}");
        }
        let set = call(
            &mut world,
            "editor.pie_instance_set",
            json!({
                "instance": 1,
                "extra_args": ["--trace", "two words"],
                "tags": ["blue", "bot"],
                "window_size": [800, 600],
                "window_pos": [-10, 40],
                "gamepad": 2,
                "audio_device": "off",
                "fixed_fps": 30
            }),
        )
        .unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(set["saved"], true, "{set:#}");
        assert_eq!(set["instance"]["gamepad"], 2);
        call(
            &mut world,
            "editor.pie_instance_set",
            json!({ "instance": "server", "debug_tint": [255, 0, 0, 128], "extra_args": ["--name", "pie"] }),
        )
        .unwrap_or_else(|e| panic!("{e:?}"));
        assert!(root.join(INSTANCES_FILE).is_file(), "saved under .regia");

        // A new editor world on the same project reads the rows back.
        let (mut again, other_root) = world_with_project("pie-instances-persist-other");
        again.insert_resource(crate::agent_ext::EditorProject {
            root: Some(root.clone()),
        });
        let listed = call(&mut again, "editor.pie_instances", json!({})).unwrap_or_else(|e| panic!("{e:?}"));
        let rows = &listed["instances"];
        assert_eq!(rows[0]["debug_tint"], json!([255, 0, 0, 128]), "{listed:#}");
        assert_eq!(rows[0]["extra_args"], json!(["--name", "pie"]));
        assert_eq!(rows[2]["extra_args"], json!(["--trace", "two words"]));
        assert_eq!(rows[2]["tags"], json!(["blue", "bot"]));
        assert_eq!(rows[2]["window_size"], json!([800, 600]));
        assert_eq!(rows[2]["window_pos"], json!([-10, 40]));
        assert_eq!(rows[2]["audio_device"], "off");
        assert_eq!(rows[2]["fixed_fps"], 30);
        assert_eq!(rows[1]["gamepad"], "any", "client 0 untouched");
        // Settings are view state: nothing went on the undo stack.
        assert!(
            again
                .get_resource::<crate::command::UndoStack>()
                .is_none_or(|u| u.top_entry_id().is_none())
        );
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&other_root);
    }

    /// PIE-09: bad rows are refused with their codes and change nothing.
    #[test]
    fn pie_instance_set_refuses_bad_values() {
        let (mut world, root) = world_with_project("pie-instances-refuse");
        let r = call(
            &mut world,
            "editor.pie_instance_set",
            json!({ "instance": 3, "tags": ["a"] }),
        );
        assert_eq!(code(&r), "pie_instance_unknown", "3 clients: 0..2");
        let r = call(
            &mut world,
            "editor.pie_instance_set",
            json!({ "instance": "nope" }),
        );
        assert_eq!(code(&r), "pie_instance_unknown");
        let r = call(
            &mut world,
            "editor.pie_instance_set",
            json!({ "instance": 0, "window_size": [10, 10] }),
        );
        assert_eq!(code(&r), "pie_instance_field");
        let r = call(
            &mut world,
            "editor.pie_instance_set",
            json!({ "instance": 0, "fixed_fps": 0 }),
        );
        assert_eq!(code(&r), "pie_instance_field");
        let r = call(
            &mut world,
            "editor.pie_instance_set",
            json!({ "instance": 0, "gamepad": 16 }),
        );
        assert_eq!(code(&r), "pie_instance_field");
        let r = call(
            &mut world,
            "editor.pie_instance_set",
            json!({ "instance": 0, "tags": ["a,b"] }),
        );
        assert_eq!(code(&r), "pie_instance_field");
        let r = call(
            &mut world,
            "editor.pie_instance_set",
            json!({ "instance": 0, "debug_tint": [1, 2, 3, 4] }),
        );
        assert_eq!(code(&r), "pie_instance_server_only");
        assert!(!root.join(INSTANCES_FILE).exists(), "nothing was saved");
        let r = call(
            &mut world,
            "editor.pie_console_broadcast",
            json!({ "line": "  " }),
        );
        assert_eq!(code(&r), "pie_broadcast_empty");
        let r = call(
            &mut world,
            "editor.pie_console_broadcast",
            json!({ "line": "status" }),
        );
        assert_eq!(code(&r), "pie_broadcast_no_instances");
        let r = call(&mut world, "editor.pie_instance_log", json!({ "instance": 0 }));
        assert_eq!(code(&r), "pie_instance_no_log");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// PIE-09: a row reaches the child's command: arguments on the command line, the rest in its
    /// environment.
    #[test]
    fn a_row_is_applied_to_the_child_command() {
        let row = InstanceSettings {
            extra_args: vec!["--x".into(), "y z".into()],
            tags: vec!["red".into(), "bot".into()],
            window_size: Some([640, 480]),
            window_pos: Some([5, -6]),
            gamepad: GamepadRoute::Pad(1),
            audio_device: "off".into(),
            fixed_fps: Some(24),
            debug_tint: None,
        };
        let mut cmd = Command::new("child");
        apply(&row, &mut cmd);
        let args: Vec<_> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(args, ["--x", "y z"]);
        let env: std::collections::BTreeMap<String, String> = cmd
            .get_envs()
            .filter_map(|(k, v)| {
                Some((
                    k.to_string_lossy().into_owned(),
                    v?.to_string_lossy().into_owned(),
                ))
            })
            .collect();
        assert_eq!(env[dev_server::PIE_TAGS_ENV], "red,bot");
        assert_eq!(env[dev_server::WINDOW_SIZE_ENV], "640x480");
        assert_eq!(env[dev_server::WINDOW_POS_ENV], "5,-6");
        assert_eq!(env[dev_server::GAMEPAD_ENV], "1");
        assert_eq!(env["REGIA_AUDIO"], "off");
        assert_eq!(env[dev_server::FIXED_FPS_ENV], "24");
        assert!(!env.contains_key(dev_server::DEBUG_TINT_ENV));
    }

    #[test]
    fn argument_fields_round_trip() {
        let args = vec![
            "--a".to_owned(),
            "two words".to_owned(),
            "q\"uote".to_owned(),
            String::new(),
        ];
        assert_eq!(split_args(&join_args(&args)), args);
        assert_eq!(split_args("  -v   --level  \"a b\" "), ["-v", "--level", "a b"]);
        assert_eq!(split_tags(" a, ,b ,"), ["a", "b"]);
    }

    #[test]
    fn rows_follow_the_session_shape() {
        assert_eq!(
            roles(PieNetMode::Listen, 2),
            [ProcessRole::Client(0), ProcessRole::Client(1)]
        );
        assert_eq!(
            roles(PieNetMode::Dedicated, 1),
            [ProcessRole::Server, ProcessRole::Client(0)]
        );
        let mut doc = InstancesDoc::default();
        doc.set(
            ProcessRole::Client(3),
            InstanceSettings {
                fixed_fps: Some(5),
                ..InstanceSettings::default()
            },
        );
        assert_eq!(doc.clients.len(), 4);
        doc.set(ProcessRole::Client(3), InstanceSettings::default());
        assert!(doc.clients.is_empty(), "trailing default rows are not kept");
    }

    #[test]
    fn an_unreadable_file_is_reported_and_never_overwritten() {
        let root = regia_test_utils::unique_temp_dir("pie-instances-bad-file");
        std::fs::create_dir_all(root.join(".regia")).expect("dir");
        std::fs::write(root.join(INSTANCES_FILE), "not ron (").expect("write");
        let mut state = PieInstances::default();
        state.ensure_loaded(Some(&root));
        assert!(state.error().is_some());
        let saved = state
            .set(
                ProcessRole::Client(0),
                InstanceSettings {
                    fixed_fps: Some(10),
                    ..InstanceSettings::default()
                },
            )
            .unwrap_or_else(|e| panic!("{e:?}"));
        assert!(!saved);
        assert_eq!(
            std::fs::read_to_string(root.join(INSTANCES_FILE)).expect("read"),
            "not ron ("
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn all_instance_log_reports_its_capacity_and_stopped_state() {
        let mut world = World::new();
        let out = call(&mut world, "editor.pie_instance_log", json!({})).expect("all log");
        assert_eq!(out["running"], false, "no child process runs: {out:#}");
        assert_eq!(out["capacity"], crate::pie_process::ALL_LOG_LINES, "{out:#}");
        assert_eq!(out["lines"], json!([]));
    }

    #[test]
    fn argument_fields_preserve_quoted_backslashes() {
        let args = vec![
            r"C:\Program Files\".to_owned(),
            r#"a\"b"#.to_owned(),
            r"\\server\share".to_owned(),
        ];
        assert_eq!(split_args(&join_args(&args)), args);
    }

    #[test]
    fn instance_log_pages_survive_retention_rollover() {
        let mut log = crate::pie_process::InstanceLog::new(3);
        for n in 0..6 {
            log.push(n.to_string());
        }
        assert_eq!(log.total(), 6);
        assert_eq!(log.first(), 3);
        assert_eq!(log.len(), 3);
        let page = |from, limit| log.range(from, limit).cloned().collect::<Vec<_>>();
        assert_eq!(page(0, 10), ["3", "4", "5"]);
        assert_eq!(page(4, 1), ["4"]);
        assert!(page(6, 10).is_empty());
        assert!(page(u64::MAX, 10).is_empty());
        assert!(page(3, 0).is_empty());
    }
}
