// SPDX-License-Identifier: MPL-2.0
//! Live Tuning dock (ADR-16404).
//!
//! The dock reads `tune.list` from the one running game and queues edits with `tune.set`.
//! The game is a launch, a device, a separate play process, or an attached agent directory.
//! A slider travels in the dial's 0..1 norm and uses `DialSpec::to_norm` and
//! `DialSpec::from_norm`, so a log scale stays the game's mapping.
//! Group tabs follow HOVER, PILOT, CAM, CTRL, GUN, IMPACT, AI, then any other name.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use regia_agent::client::{Client, ClientError};
use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use regia_tune::{DialKind, DialScale, DialSpec, TuneSet, TuneSource, TuneValue};
use serde_json::{Value, json};

use crate::agent_parity::action_button;
use crate::command::{EditorCommand, apply_and_push};
use crate::viewport_agent::Handler;

/// How often an open dock reads `tune.list` again, in egui frames.
const REFRESH_EVERY: u32 = 20;
/// Read timeout on a game call. A dead game must not hold the editor frame longer than this.
const CALL_TIMEOUT: Duration = Duration::from_secs(2);

/// Group tab order. Names not in this list follow, sorted by name.
const GROUP_ORDER: &[&str] = &["HOVER", "PILOT", "CAM", "CTRL", "GUN", "IMPACT", "AI"];

/// Session state of the Live Tuning dock.
#[derive(Resource, Clone, Default)]
pub struct LiveTuningDock {
    /// Window ▸ Live Tuning asked the dock to open.
    open: bool,
    /// Chosen remote source id. Empty means the only running game.
    runtime: Option<String>,
    query: String,
    /// Selected group. Empty shows every group.
    group: String,
    changed_only: bool,
    pinned: BTreeSet<String>,
    message: String,
    show_diff: bool,
    show_journal: bool,
    journal: Value,
    attach_dir: String,
    preset_name: String,
    last: Option<Value>,
    frames: u32,
}

/// Draws the Live Tuning dock.
pub fn show(ui: &mut egui::Ui, world: &mut World) {
    let mut dock = world
        .get_resource_mut::<LiveTuningDock>()
        .map(|mut dock| {
            dock.frames = dock.frames.saturating_add(1);
            dock.clone()
        })
        .unwrap_or_else(|| LiveTuningDock {
            frames: 1,
            ..LiveTuningDock::default()
        });
    if dock.frames == 1 || dock.frames.is_multiple_of(REFRESH_EVERY) {
        refresh(world, &mut dock);
    }
    draw(ui, world, &mut dock);
    world.insert_resource(dock);
}

/// The error text of a pull that finds no running game (`tune_no_game`).
const NO_GAME: &str = "No running game is attached.";

/// The error text of a pull that finds several running games (`tune_ambiguous_source`).
const MANY_GAMES: &str = "More than one game is running.";

/// The text the dock draws for `message`. The dock keeps the protocol's English error text because
/// [`refresh`] compares it; the two texts a pull sets without any user action are drawn translated.
fn shown_message(message: &str) -> String {
    match message {
        NO_GAME => tr!("ed-live-tuning-no-game", "No running game is attached."),
        MANY_GAMES => tr!("ed-live-tuning-many-games", "More than one game is running."),
        other => other.to_owned(),
    }
}

fn refresh(world: &mut World, dock: &mut LiveTuningDock) {
    match pull(world, dock.runtime.as_deref()) {
        Ok(list) => {
            dock.last = Some(list);
            if dock.message.starts_with("No running game") || dock.message.starts_with("More than one") {
                dock.message.clear();
            }
        }
        Err(err) => {
            // An open stop offer, or pins with no game, must keep the dock text.
            let offer_open = world.get_resource::<crate::tune_pins::TuneStopOffer>().is_some();
            let pins = crate::tune_pins::has_pins(world);
            if regia_code(&err) == "tune_no_game" && (pins || offer_open) {
                dock.last = None;
                if dock.message.starts_with("No running game") {
                    dock.message.clear();
                }
            } else if !offer_open {
                dock.message = err.message.clone();
            }
        }
    }
}

fn draw(ui: &mut egui::Ui, world: &mut World, dock: &mut LiveTuningDock) {
    // Pins merge into a working copy. `dock.last` stays the game's list so a later refresh
    // does not append the same pin rows again.
    let mut list = dock.last.clone().unwrap_or_else(empty_list);
    crate::tune_pins::merge_into_list(world, &mut list);
    let list = reorder_list(list);
    let tuned = list.get("tuned").and_then(Value::as_bool).unwrap_or(false);
    let allow_save = list
        .get("allow_save_as_shipped")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    ui.horizontal(|ui| {
        ui.strong(tr!("ed-live-tuning-title", "Live Tuning"));
        if tuned {
            ui.label(tr!("ed-live-tuning-tuned", "TUNED"));
        }
        if action_button(ui, &crate::agent_parity::LIVE_TUNING_REFRESH).clicked() {
            refresh(world, dock);
        }
    });
    source_row(ui, world, dock);
    ui.horizontal(|ui| {
        ui.label(tr!("ed-live-tuning-search", "Search"));
        ui.add(crate::controls::floor_text_line(ui, &mut dock.query));
        ui.checkbox(&mut dock.changed_only, tr!("ed-live-tuning-changed", "Changed"));
    });
    group_tabs(ui, dock, &list);
    if dock.message.is_empty()
        && let Some(changed) = world
            .get_resource::<crate::tune_pins::TuneStopOffer>()
            .map(|offer| offer.changed)
    {
        dock.message = crate::tune_pins::offer_message(changed);
    }
    if !dock.message.is_empty() {
        ui.label(shown_message(&dock.message));
    }
    if !allow_save {
        ui.label(tr!(
            "ed-live-tuning-shipped-in-code",
            "Shipped values live in code."
        ));
    }
    for dial in visible_dials(&list, dock) {
        dial_row(ui, world, dock, &dial);
    }
    action_row(ui, world, dock, allow_save);
    if dock.show_diff
        && let Some(list) = dock.last.as_ref()
    {
        ui.label(diff_note(&diff_of(list)));
    }
    if dock.show_journal {
        journal_view(ui, world, &dock.journal);
    }
}

fn source_row(ui: &mut egui::Ui, world: &mut World, dock: &mut LiveTuningDock) {
    let sources = crate::remote_world::sources(world);
    ui.horizontal(|ui| {
        let label = dock
            .runtime
            .as_deref()
            .and_then(|id| sources.iter().find(|s| s.id == id))
            .map(|s| s.label.clone())
            .unwrap_or_else(|| tr!("ed-live-tuning-auto", "Automatic"));
        egui::ComboBox::from_id_salt("live-tuning-source")
            .selected_text(label)
            .show_ui(ui, |ui| {
                if ui
                    .selectable_label(dock.runtime.is_none(), tr!("ed-live-tuning-auto", "Automatic"))
                    .clicked()
                {
                    dock.runtime = None;
                    refresh(world, dock);
                }
                for source in sources.iter().filter(|s| s.dir.is_some()) {
                    if ui
                        .selectable_label(dock.runtime.as_deref() == Some(source.id.as_str()), &source.label)
                        .clicked()
                    {
                        dock.runtime = Some(source.id.clone());
                        refresh(world, dock);
                    }
                }
            });
        ui.add(crate::controls::floor_text_line(ui, &mut dock.attach_dir));
        if action_button(ui, &crate::agent_parity::LIVE_TUNING_ATTACH).clicked() {
            let params = json!({ "dir": dock.attach_dir, "label": "Manual" });
            match tune_attach(world, &params) {
                Ok(value) => {
                    dock.runtime = value.get("runtime").and_then(Value::as_str).map(str::to_owned);
                    dock.message.clear();
                    refresh(world, dock);
                }
                Err(err) => dock.message = err.message,
            }
        }
    });
}

fn group_tabs(ui: &mut egui::Ui, dock: &mut LiveTuningDock, list: &Value) {
    let Some(groups) = list.get("groups").and_then(Value::as_array) else {
        return;
    };
    if groups.is_empty() {
        return;
    }
    ui.horizontal(|ui| {
        if ui
            .selectable_label(dock.group.is_empty(), tr!("ed-live-tuning-all", "All"))
            .clicked()
        {
            dock.group.clear();
        }
        for group in groups {
            let Some(name) = group.get("name").and_then(Value::as_str) else {
                continue;
            };
            let changed = group.get("changed").and_then(Value::as_u64).unwrap_or(0);
            let title = if changed == 0 {
                name.to_owned()
            } else {
                format!("{name} ({changed})")
            };
            if ui.selectable_label(dock.group == name, title).clicked() {
                dock.group = name.to_owned();
            }
        }
    });
}

fn dial_row(ui: &mut egui::Ui, world: &mut World, dock: &mut LiveTuningDock, dial: &Value) {
    let Some(id) = dial.get("id").and_then(Value::as_str) else {
        return;
    };
    let label = dial.get("label").and_then(Value::as_str).unwrap_or(id);
    let unit = dial.get("unit").and_then(Value::as_str).unwrap_or("");
    let delta = dial.get("delta_text").and_then(Value::as_str).unwrap_or("");
    let mut pinned = dock.pinned.contains(id);
    ui.horizontal(|ui| {
        if ui.checkbox(&mut pinned, "").changed() {
            if pinned {
                dock.pinned.insert(id.to_owned());
            } else {
                dock.pinned.remove(id);
            }
        }
        ui.label(label);
        if dial.get("play").and_then(Value::as_bool) == Some(true) {
            ui.label(tr!("ed-live-tuning-play-dot", "play"));
        }
        ui.label(delta);
        ui.monospace(value_text(dial.get("value").unwrap_or(&Value::Null), unit));
    });
    let hint_low = dial.get("hint_low").and_then(Value::as_str).unwrap_or("");
    let hint_high = dial.get("hint_high").and_then(Value::as_str).unwrap_or("");
    let kind = dial.get("kind").and_then(Value::as_str).unwrap_or("f32");
    match kind {
        "bool" => {
            let mut on = dial.get("value").and_then(Value::as_bool).unwrap_or(false);
            if ui.checkbox(&mut on, "").changed() {
                queue(world, dock, id, json!(on));
            }
        }
        "choice" => choice_row(ui, world, dock, dial, id),
        _ => slider_row(ui, world, dock, dial, id),
    }
    ui.horizontal(|ui| {
        ui.weak(hint_low);
        ui.weak(hint_high);
    });
}

fn slider_row(ui: &mut egui::Ui, world: &mut World, dock: &mut LiveTuningDock, dial: &Value, id: &str) {
    let Some(spec) = spec_of(dial) else {
        return;
    };
    let shown = tune_value_of(&spec, dial.get("value").unwrap_or(&Value::Null));
    let mut norm = shown
        .as_ref()
        .and_then(|value| spec.to_norm(value).ok())
        .unwrap_or(0.0) as f32;
    let response = ui.add(egui::Slider::new(&mut norm, 0.0..=1.0).show_value(false));
    if let Some(shipped) = tune_value_of(&spec, dial.get("shipped").unwrap_or(&Value::Null))
        && let Ok(shipped_norm) = spec.to_norm(&shipped)
    {
        paint_shipped_tick(ui, response.rect, shipped_norm as f32);
    }
    if response.changed()
        && let Ok(value) = spec.from_norm(f64::from(norm))
    {
        queue(world, dock, id, tune_value_json(&value));
    }
}

fn choice_row(ui: &mut egui::Ui, world: &mut World, dock: &mut LiveTuningDock, dial: &Value, id: &str) {
    let labels = dial.get("labels").and_then(Value::as_array);
    let current = dial.get("value").and_then(Value::as_u64).unwrap_or(0) as usize;
    let text = labels
        .and_then(|rows| rows.get(current))
        .and_then(Value::as_str)
        .unwrap_or("");
    egui::ComboBox::from_id_salt(id)
        .selected_text(text)
        .show_ui(ui, |ui| {
            let Some(labels) = labels else {
                return;
            };
            for (index, label) in labels.iter().enumerate() {
                let Some(label) = label.as_str() else {
                    continue;
                };
                if ui.selectable_label(index == current, label).clicked() {
                    queue(world, dock, id, json!(index));
                }
            }
        });
}

fn paint_shipped_tick(ui: &egui::Ui, rect: egui::Rect, norm: f32) {
    let x = rect.left() + rect.width() * norm.clamp(0.0, 1.0);
    ui.painter().line_segment(
        [egui::pos2(x, rect.top()), egui::pos2(x, rect.bottom())],
        egui::Stroke::new(1.0, egui::Color32::from_rgb(220, 180, 60)),
    );
}

fn action_row(ui: &mut egui::Ui, world: &mut World, dock: &mut LiveTuningDock, allow_save: bool) {
    if world.get_resource::<crate::tune_pins::TuneStopOffer>().is_some() {
        ui.horizontal(|ui| {
            if action_button(ui, &crate::agent_parity::LIVE_TUNING_KEEP).clicked() {
                dock.message = crate::tune_pins::request_keep(world, None);
            }
            if action_button(ui, &crate::agent_parity::LIVE_TUNING_DISCARD).clicked() {
                world
                    .get_resource_or_insert_with(crate::pie::PieRequests::default)
                    .push(crate::pie::PieRequest::Stop);
            }
        });
    }
    ui.horizontal(|ui| {
        if action_button(ui, &crate::agent_parity::LIVE_TUNING_DIFF).clicked() {
            dock.show_diff = !dock.show_diff;
        }
        if allow_save && action_button(ui, &crate::agent_parity::LIVE_TUNING_SAVE).clicked() {
            dock.message = save_clicked(world, dock);
        }
        if action_button(ui, &crate::agent_parity::LIVE_TUNING_EXPORT).clicked() {
            dock.message = export_clicked(world, dock);
        }
        if action_button(ui, &crate::agent_parity::LIVE_TUNING_REVERT).clicked() {
            let params = runtime_params(dock);
            dock.message = match tune_reset(world, &params) {
                Ok(_) => tr!("ed-live-tuning-reverted", "Reverted to shipped."),
                Err(err) => err.message,
            };
        }
    });
    ui.horizontal(|ui| {
        ui.add(crate::controls::floor_text_line(ui, &mut dock.preset_name));
        if action_button(ui, &crate::agent_parity::LIVE_TUNING_PRESET).clicked() {
            let mut params = runtime_params(dock);
            params["name"] = json!(dock.preset_name);
            dock.message = match tune_preset_save(world, &params) {
                Ok(_) => tr!("ed-live-tuning-preset-saved", "Preset saved."),
                Err(err) => err.message,
            };
        }
        if action_button(ui, &crate::agent_parity::LIVE_TUNING_JOURNAL).clicked() {
            dock.show_journal = !dock.show_journal;
            if dock.show_journal {
                dock.journal = tune_journal(world, &runtime_params(dock))
                    .unwrap_or_else(|err| json!({ "error": err.message }));
            }
        }
    });
}

fn save_clicked(world: &mut World, dock: &LiveTuningDock) -> String {
    let Some(path) = suggested_path(world, "saved.tune.ron") else {
        return tr!("ed-live-tuning-no-project", "Open a project before saving.");
    };
    match tune_save(world, &json!({ "path": path, "runtime": dock.runtime })) {
        Ok(_) => tr!("ed-live-tuning-saved", "Saved. Undo restores the previous file."),
        Err(err) => err.message,
    }
}

fn export_clicked(world: &mut World, dock: &LiveTuningDock) -> String {
    let Some(path) = suggested_path(world, "patch.tune.ron") else {
        return tr!("ed-live-tuning-no-project", "Open a project before saving.");
    };
    match tune_export(world, &json!({ "path": path, "runtime": dock.runtime })) {
        Ok(_) => tr!("ed-live-tuning-exported", "Patch exported."),
        Err(err) => err.message,
    }
}

fn suggested_path(world: &World, name: &str) -> Option<String> {
    let root = world
        .get_resource::<crate::agent_ext::EditorProject>()?
        .root
        .as_ref()?;
    Some(root.join(name).display().to_string())
}

fn journal_view(ui: &mut egui::Ui, world: &World, journal: &Value) {
    if let Some(kept) = world.get_resource::<crate::tune_pins::KeptTunePatch>() {
        ui.label(kept.summary());
    }
    for line in crate::tune_pins::journal_lines(world) {
        ui.label(line);
    }
    let Some(entries) = journal.get("entries").and_then(Value::as_array) else {
        ui.label(journal.get("error").and_then(Value::as_str).unwrap_or(""));
        return;
    };
    for entry in entries {
        let id = entry.get("id").and_then(Value::as_str).unwrap_or("");
        let source = entry.get("source").and_then(Value::as_str).unwrap_or("");
        let when = entry.get("wall_unix_ms").and_then(Value::as_u64).unwrap_or(0);
        ui.label(tr!(
            "ed-live-tuning-journal-line",
            "{ $id } { $old } -> { $new } from { $source } at { $when }",
            id = id,
            old = entry.get("old").map(|v| v.to_string()).unwrap_or_default(),
            new = entry.get("new").map(|v| v.to_string()).unwrap_or_default(),
            source = source,
            when = when
        ));
    }
}

fn queue(world: &mut World, dock: &mut LiveTuningDock, id: &str, value: Value) {
    if crate::tune_pins::owns_pin(world, id) {
        match crate::tune_pins::set_from_dock(world, id, &value) {
            Ok(()) => {
                dock.message.clear();
                refresh(world, dock);
            }
            Err(err) => dock.message = err.message,
        }
        return;
    }
    let mut params = runtime_params(dock);
    params["id"] = json!(id);
    params["value"] = value;
    match tune_set(world, &params) {
        Ok(_) => {
            dock.message.clear();
            refresh(world, dock);
        }
        Err(err) => dock.message = err.message,
    }
}

fn runtime_params(dock: &LiveTuningDock) -> Value {
    match &dock.runtime {
        Some(runtime) => json!({ "runtime": runtime }),
        None => json!({}),
    }
}

fn value_text(value: &Value, unit: &str) -> String {
    let text = match value {
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    };
    if unit.is_empty() || text.is_empty() {
        text
    } else {
        format!("{text} {unit}")
    }
}

fn visible_dials(list: &Value, dock: &LiveTuningDock) -> Vec<Value> {
    let Some(dials) = list.get("dials").and_then(Value::as_array) else {
        return Vec::new();
    };
    let query = dock.query.to_ascii_lowercase();
    dials
        .iter()
        .filter(|dial| dial_visible(dial, dock, &query))
        .cloned()
        .collect()
}

fn dial_visible(dial: &Value, dock: &LiveTuningDock, query: &str) -> bool {
    let id = dial.get("id").and_then(Value::as_str).unwrap_or("");
    let pinned = dock.pinned.contains(id);
    if !dock.group.is_empty() && !pinned {
        let group = dial.get("group").and_then(Value::as_str).unwrap_or("");
        if group != dock.group {
            return false;
        }
    }
    if dock.changed_only && !pinned && !dial_changed(dial) {
        return false;
    }
    if query.is_empty() {
        return true;
    }
    let label = dial.get("label").and_then(Value::as_str).unwrap_or("");
    let group = dial.get("group").and_then(Value::as_str).unwrap_or("");
    id.to_ascii_lowercase().contains(query)
        || label.to_ascii_lowercase().contains(query)
        || group.to_ascii_lowercase().contains(query)
}

fn dial_changed(dial: &Value) -> bool {
    !json_same(
        dial.get("value").unwrap_or(&Value::Null),
        dial.get("shipped").unwrap_or(&Value::Null),
    )
}

fn json_same(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Number(a), Value::Number(b)) => a.as_f64() == b.as_f64(),
        _ => left == right,
    }
}

/// Rank of a group tab. Known names stay in `GROUP_ORDER`; other names sort after them.
#[must_use]
pub fn group_rank(name: &str) -> (usize, &str) {
    let rank = GROUP_ORDER
        .iter()
        .position(|group| *group == name)
        .unwrap_or(GROUP_ORDER.len());
    (rank, name)
}

/// Sorts groups and dials into the dock's tab order.
#[must_use]
pub(crate) fn reorder_list(mut list: Value) -> Value {
    if let Some(groups) = list.get_mut("groups").and_then(Value::as_array_mut) {
        groups.sort_by(|left, right| {
            let lname = left.get("name").and_then(Value::as_str).unwrap_or("");
            let rname = right.get("name").and_then(Value::as_str).unwrap_or("");
            group_rank(lname).cmp(&group_rank(rname))
        });
    }
    if let Some(dials) = list.get_mut("dials").and_then(Value::as_array_mut) {
        dials.sort_by(|left, right| {
            let lgroup = left.get("group").and_then(Value::as_str).unwrap_or("");
            let rgroup = right.get("group").and_then(Value::as_str).unwrap_or("");
            group_rank(lgroup).cmp(&group_rank(rgroup)).then_with(|| {
                left.get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .cmp(right.get("id").and_then(Value::as_str).unwrap_or(""))
            })
        });
    }
    list
}

/// The remote source the dock should call.
///
/// A stored id wins while that source still has an agent directory. Otherwise the only
/// remote source is used. Several remote sources without a choice is `tune_ambiguous_source`.
/// None is `tune_no_game`.
pub fn pick_tune_source<'a>(
    sources: &'a [crate::remote_world::RemoteSource],
    selected: Option<&str>,
) -> Result<&'a crate::remote_world::RemoteSource, &'static str> {
    if let Some(id) = selected
        && let Some(source) = sources
            .iter()
            .find(|source| source.id == id && source.dir.is_some())
    {
        return Ok(source);
    }
    let mut remote = sources.iter().filter(|source| source.dir.is_some());
    match (remote.next(), remote.next()) {
        (Some(only), None) => Ok(only),
        (None, _) => Err("tune_no_game"),
        (Some(_), Some(_)) => Err("tune_ambiguous_source"),
    }
}

fn pull(world: &mut World, runtime: Option<&str>) -> Result<Value, RpcError> {
    let sources = crate::remote_world::sources(world);
    let source = pick_tune_source(&sources, runtime).map_err(pick_error)?;
    let dir = source.dir.clone().ok_or_else(|| {
        tune_err(
            "tune_no_game",
            "that source has no agent directory",
            "pick a running game",
        )
    })?;
    let list = call_game(&dir, "tune.list", json!({}))?;
    Ok(reorder_list(list))
}

fn pick_error(code: &'static str) -> RpcError {
    match code {
        "tune_ambiguous_source" => tune_err(code, MANY_GAMES, "pass runtime, or attach one agent directory"),
        _ => tune_err(
            "tune_no_game",
            NO_GAME,
            "launch an external program or attach its agent directory",
        ),
    }
}

fn call_game(dir: &Path, method: &str, params: Value) -> Result<Value, RpcError> {
    let (endpoint, token) = regia_agent::endpoint::read(dir).map_err(|err| {
        tune_err(
            "tune_no_endpoint",
            format!("no endpoint in {}: {err}", dir.display()),
            "wait until the game writes its endpoint",
        )
    })?;
    let mut client = Client::connect(&endpoint.url, &token).map_err(connection_error)?;
    client
        .set_read_timeout(Some(CALL_TIMEOUT))
        .map_err(connection_error)?;
    match client.call(method, params) {
        Ok(value) => Ok(value),
        Err(ClientError::Rpc(rpc)) => Err(forward_rpc(rpc)),
        Err(err) => Err(connection_error(err)),
    }
}

fn connection_error(err: ClientError) -> RpcError {
    tune_err(
        "tune_no_endpoint",
        err.to_string(),
        "the game's agent server did not answer",
    )
}

fn forward_rpc(rpc: RpcError) -> RpcError {
    let code = regia_code(&rpc);
    let code = if code.is_empty() { "tune_io" } else { code };
    let hint = rpc
        .data
        .as_ref()
        .and_then(|data| data.get("hint"))
        .and_then(Value::as_str)
        .unwrap_or("see book/agents/live-tuning.md");
    let code = code.to_owned();
    let hint = hint.to_owned();
    RpcError::new(rpc.code, &code, rpc.message, hint)
}

/// The `code` field of an agent error, or empty when the payload has none.
#[must_use]
pub(crate) fn regia_code(err: &RpcError) -> &str {
    err.data
        .as_ref()
        .and_then(|data| data.get("code"))
        .and_then(Value::as_str)
        .unwrap_or("")
}

/// An invalid-params error whose `code` is a `tune_*` token.
pub(crate) fn tune_err(code: &'static str, message: impl Into<String>, hint: impl Into<String>) -> RpcError {
    RpcError::new(INVALID_PARAMS, code, message, hint)
}

fn param_runtime(params: &Value) -> Option<&str> {
    params
        .get("runtime")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
}

fn dock_runtime(world: &World) -> Option<String> {
    world
        .get_resource::<LiveTuningDock>()
        .and_then(|dock| dock.runtime.clone())
}

fn runtime_of(params: &Value, world: &World) -> Option<String> {
    param_runtime(params)
        .map(str::to_owned)
        .or_else(|| dock_runtime(world))
}

/// Queues the dock for both the Window menu and the agent, even without a running game.
pub(crate) fn open_dock(world: &mut World) {
    world.get_resource_or_insert_with(LiveTuningDock::default).open = true;
    crate::editor_layout::LayoutRequests::push(
        world,
        crate::editor_layout::LayoutRequest::Open(crate::shell::Panel::LiveTuning),
    );
}

fn tune_list(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let open = match params.get("open") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(open)) => *open,
        Some(_) => return Err(RpcError::wrong_type("open", "a boolean")),
    };
    if open {
        open_dock(world);
    }
    let runtime = runtime_of(params, world);
    match pull(world, runtime.as_deref()) {
        Ok(list) => {
            if let Some(mut dock) = world.get_resource_mut::<LiveTuningDock>() {
                dock.last = Some(list.clone());
                dock.message.clear();
            }
            Ok(list)
        }
        Err(err) if open && regia_code(&err) == "tune_no_game" => Ok(json!({
            "context": "",
            "changed": 0,
            "groups": [],
            "dials": [],
            "live_edit": false,
            "allow_save_as_shipped": true,
            "tuned": false,
            "fingerprint": 0,
            "generation": 0,
            "error": "tune_no_game",
            "note": "No running game is attached.",
        })),
        Err(err) => Err(err),
    }
}

fn tune_set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let id = params
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| {
            tune_err(
                "tune_bad_params",
                "id is required",
                "pass the dial id from editor.tune_list",
            )
        })?;
    let value = params.get("value").cloned().ok_or_else(|| {
        tune_err(
            "tune_bad_params",
            "value is required",
            "pass a JSON value of the dial kind",
        )
    })?;
    let runtime = runtime_of(params, world);
    let sources = crate::remote_world::sources(world);
    let source = pick_tune_source(&sources, runtime.as_deref()).map_err(pick_error)?;
    let dir = source.dir.clone().ok_or_else(|| pick_error("tune_no_game"))?;
    call_game(
        &dir,
        "tune.set",
        json!({ "id": id, "value": value, "source": "editor" }),
    )
}

fn tune_reset(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let mut forwarded = serde_json::Map::new();
    if let Some(id) = params.get("id") {
        forwarded.insert("id".into(), id.clone());
    }
    if let Some(group) = params.get("group") {
        forwarded.insert("group".into(), group.clone());
    }
    if let Some(all) = params.get("all") {
        forwarded.insert("all".into(), all.clone());
    }
    if forwarded.is_empty() {
        forwarded.insert("all".into(), Value::Bool(true));
    }
    // `tune.reset` records TuneSource::Agent and has no source parameter.
    let runtime = runtime_of(params, world);
    let sources = crate::remote_world::sources(world);
    let source = pick_tune_source(&sources, runtime.as_deref()).map_err(pick_error)?;
    let dir = source.dir.clone().ok_or_else(|| pick_error("tune_no_game"))?;
    call_game(&dir, "tune.reset", Value::Object(forwarded))
}

fn tune_export(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let path = tune_path(params)?;
    let runtime = runtime_of(params, world);
    let list = pull(world, runtime.as_deref())?;
    export_list_to(&list, Path::new(&path))?;
    Ok(json!({ "path": path, "kind": "patch" }))
}

fn tune_save(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let path = tune_path(params)?;
    let runtime = runtime_of(params, world);
    let list = pull(world, runtime.as_deref())?;
    if !list
        .get("allow_save_as_shipped")
        .and_then(Value::as_bool)
        .unwrap_or(true)
    {
        return Err(tune_err(
            "tune_shipped_pinned",
            "Shipped values live in code.",
            "export a patch instead of saving over the shipped baseline",
        ));
    }
    let before = read_optional(Path::new(&path))
        .map_err(|err| tune_err("tune_io", err, "check that the directory is readable"))?;
    let mut set = set_from_list(&list)?;
    set.save_as_shipped(Path::new(&path)).map_err(tune_from)?;
    let after = regia_agent::confined_fs::read(&path).map_err(|err| {
        tune_err(
            "tune_io",
            format!("reading {path} after save: {err}"),
            "check that the path is writable",
        )
    })?;
    apply_and_push(
        world,
        RewriteTuneFile {
            path: PathBuf::from(&path),
            before,
            after,
        },
    );
    Ok(json!({ "path": path, "undoable": true }))
}

fn tune_diff(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let runtime = runtime_of(params, world);
    let list = pull(world, runtime.as_deref())?;
    Ok(diff_of(&list))
}

fn tune_attach(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let dir = params
        .get("dir")
        .and_then(Value::as_str)
        .filter(|dir| !dir.is_empty() && !dir.chars().any(char::is_control))
        .ok_or_else(|| tune_err("tune_bad_params", "dir is required", "pass an agent directory"))?;
    let label = params
        .get("label")
        .and_then(Value::as_str)
        .unwrap_or("Attached game");
    let id = crate::remote_world::attach(world, label, PathBuf::from(dir));
    let mut dock = world.get_resource_or_insert_with(LiveTuningDock::default);
    dock.runtime = Some(id.clone());
    Ok(json!({ "runtime": id, "dir": dir }))
}

fn tune_journal(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let runtime = runtime_of(params, world);
    let sources = crate::remote_world::sources(world);
    let source = pick_tune_source(&sources, runtime.as_deref()).map_err(pick_error)?;
    let dir = source.dir.clone().ok_or_else(|| pick_error("tune_no_game"))?;
    let mut forwarded = json!({});
    if let Some(limit) = params.get("limit") {
        forwarded["limit"] = limit.clone();
    }
    call_game(&dir, "tune.journal", forwarded)
}

fn tune_preset_save(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .ok_or_else(|| tune_err("tune_bad_params", "name is required", "pass a preset name"))?;
    let runtime = runtime_of(params, world);
    let sources = crate::remote_world::sources(world);
    let source = pick_tune_source(&sources, runtime.as_deref()).map_err(pick_error)?;
    let dir = source.dir.clone().ok_or_else(|| pick_error("tune_no_game"))?;
    let mut forwarded = json!({ "name": name });
    if let Some(note) = params.get("note") {
        forwarded["note"] = note.clone();
    }
    if let Some(only) = params.get("only_changed") {
        forwarded["only_changed"] = only.clone();
    }
    call_game(&dir, "tune.preset_save", forwarded)
}

fn tune_path(params: &Value) -> Result<String, RpcError> {
    let path = params
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| tune_err("tune_bad_params", "path is required", "pass a .tune.ron path"))?;
    check_tune_path(path)?;
    Ok(path.to_owned())
}

/// A `.tune.ron` path: non-empty, at most 4096 bytes, no control characters.
pub(crate) fn check_tune_path(path: &str) -> Result<(), RpcError> {
    if path.is_empty()
        || path.len() > 4096
        || path.chars().any(char::is_control)
        || !path.ends_with(".tune.ron")
    {
        return Err(tune_err(
            "tune_bad_params",
            "path must end in .tune.ron and contain no control characters",
            "pass a .tune.ron path",
        ));
    }
    Ok(())
}

/// A `tune.list` object with no game and no dials.
#[must_use]
pub(crate) fn empty_list() -> Value {
    json!({
        "context": "",
        "changed": 0,
        "groups": [],
        "dials": [],
        "live_edit": false,
        "allow_save_as_shipped": true,
        "tuned": false,
        "fingerprint": 0,
        "generation": 0,
    })
}

/// Shows `message` in the dock and asks the layout to open the panel.
pub(crate) fn note_and_open(world: &mut World, message: String) {
    let mut dock = world.get_resource_or_insert_with(LiveTuningDock::default);
    dock.message = message;
    dock.open = true;
}

/// Rows whose shown value differs from shipped, plus whether the baseline lives in code.
#[must_use]
pub fn diff_of(list: &Value) -> Value {
    let allow = list
        .get("allow_save_as_shipped")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let mut rows = Vec::new();
    if let Some(dials) = list.get("dials").and_then(Value::as_array) {
        for dial in dials {
            if !dial_changed(dial) {
                continue;
            }
            rows.push(json!({
                "id": dial.get("id").and_then(Value::as_str).unwrap_or(""),
                "shipped": dial.get("shipped").cloned().unwrap_or(Value::Null),
                "value": dial.get("value").cloned().unwrap_or(Value::Null),
                "delta_text": dial.get("delta_text").and_then(Value::as_str).unwrap_or(""),
            }));
        }
    }
    json!({
        "rows": rows,
        "shipped_in_code": !allow,
        "note": if allow { "" } else { "Shipped values live in code." },
    })
}

fn diff_note(diff: &Value) -> String {
    let note = diff.get("note").and_then(Value::as_str).unwrap_or("");
    let count = diff
        .get("rows")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    if note.is_empty() {
        format!("{count} dials differ from shipped")
    } else {
        format!("{note} {count} dials differ from shipped")
    }
}

/// Writes a patch of `list`'s shown values. Queued edits are included because `value` is shown.
pub fn export_list_to(list: &Value, path: &Path) -> Result<(), RpcError> {
    let set = set_from_list(list)?;
    set.export_patch_to(path).map_err(tune_from)
}

/// Rebuilds the game's dials in the editor. The copy is always editable: [`TuneSet::new`] locks edits in
/// a build without `debug_assertions`, and the editor people download is such a build. Whether the game
/// accepts edits is the game's own check.
fn set_from_list(list: &Value) -> Result<TuneSet, RpcError> {
    let mut set = TuneSet::with_live_edit(true);
    let dials = list.get("dials").and_then(Value::as_array).ok_or_else(|| {
        tune_err(
            "tune_format",
            "tune.list has no dials",
            "call editor.tune_list again",
        )
    })?;
    for dial in dials {
        let spec = spec_of(dial).ok_or_else(|| {
            tune_err(
                "tune_format",
                "a dial row is missing its id or kind",
                "call editor.tune_list again",
            )
        })?;
        let shipped = tune_value_of(&spec, dial.get("shipped").unwrap_or(&Value::Null)).ok_or_else(|| {
            tune_err(
                "tune_format",
                format!("shipped value of {} does not match its kind", spec.id),
                "call editor.tune_list again",
            )
        })?;
        register(&mut set, &spec, &shipped)?;
        let shown = tune_value_of(&spec, dial.get("value").unwrap_or(&Value::Null)).unwrap_or(shipped);
        set.set(&spec.id, shown, TuneSource::Editor).map_err(tune_from)?;
    }
    set.apply_pending(0);
    if list.get("allow_save_as_shipped").and_then(Value::as_bool) == Some(false) {
        set.set_allow_save_as_shipped(false);
    }
    Ok(set)
}

fn register(set: &mut TuneSet, spec: &DialSpec, shipped: &TuneValue) -> Result<(), RpcError> {
    let spec = spec.clone();
    let result = match shipped {
        TuneValue::F32(value) => set.register_f32(spec, *value).map(|_| ()),
        TuneValue::I32(value) => set.register_i32(spec, *value).map(|_| ()),
        TuneValue::Bool(value) => set.register_bool(spec, *value).map(|_| ()),
        TuneValue::Choice(value) => set.register_choice(spec, *value).map(|_| ()),
        TuneValue::Multiplier(value) => set.register_multiplier(spec, *value).map(|_| ()),
    };
    result.map_err(tune_from)
}

/// Maps a tune-crate error onto the same `tune_*` code the game returns.
pub(crate) fn tune_from(err: regia_tune::TuneError) -> RpcError {
    tune_err(err.code(), err.message(), "see book/agents/live-tuning.md")
}

fn spec_of(dial: &Value) -> Option<DialSpec> {
    let id = dial.get("id").and_then(Value::as_str)?;
    let group = dial.get("group").and_then(Value::as_str).unwrap_or("AI");
    let kind = match dial.get("kind").and_then(Value::as_str).unwrap_or("f32") {
        "i32" => DialKind::I32,
        "bool" => DialKind::Bool,
        "multiplier" => DialKind::Multiplier,
        "choice" => {
            let labels = dial
                .get("labels")
                .and_then(Value::as_array)
                .map(|rows| {
                    rows.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            DialKind::Choice { labels }
        }
        _ => DialKind::F32,
    };
    let mut spec = DialSpec::new(id, group, kind)
        .label(dial.get("label").and_then(Value::as_str).unwrap_or(id))
        .range(
            dial.get("min").and_then(Value::as_f64).unwrap_or(0.0),
            dial.get("max").and_then(Value::as_f64).unwrap_or(1.0),
        )
        .step(dial.get("step").and_then(Value::as_f64).unwrap_or(0.0))
        .unit(dial.get("unit").and_then(Value::as_str).unwrap_or(""))
        .hints(
            dial.get("hint_low").and_then(Value::as_str).unwrap_or(""),
            dial.get("hint_high").and_then(Value::as_str).unwrap_or(""),
        );
    if dial.get("scale").and_then(Value::as_str) == Some("log") {
        spec = spec.scale(DialScale::Log);
    }
    if dial.get("note").and_then(Value::as_str).is_some() {
        spec = spec.note(dial.get("note").and_then(Value::as_str).unwrap_or(""));
    }
    Some(spec)
}

fn tune_value_of(spec: &DialSpec, raw: &Value) -> Option<TuneValue> {
    match (&spec.kind, raw) {
        (DialKind::Bool, Value::Bool(bit)) => Some(TuneValue::Bool(*bit)),
        (DialKind::I32, Value::Number(number)) => number
            .as_i64()
            .and_then(|n| i32::try_from(n).ok())
            .map(TuneValue::I32),
        (DialKind::F32, Value::Number(number)) => number.as_f64().map(|n| TuneValue::F32(n as f32)),
        (DialKind::Multiplier, Value::Number(number)) => {
            number.as_f64().map(|n| TuneValue::Multiplier(n as f32))
        }
        (DialKind::Choice { .. }, Value::Number(number)) => number
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .map(TuneValue::Choice),
        _ => None,
    }
}

fn tune_value_json(value: &TuneValue) -> Value {
    match value {
        TuneValue::F32(number) | TuneValue::Multiplier(number) => json!(number),
        TuneValue::I32(number) => json!(number),
        TuneValue::Bool(bit) => json!(bit),
        TuneValue::Choice(index) => json!(index),
    }
}

/// The file's bytes, or `Ok(None)` when it is not there.
pub(crate) fn read_optional(path: &Path) -> Result<Option<Vec<u8>>, String> {
    match regia_agent::confined_fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(format!("reading {}: {err}", path.display())),
    }
}

/// Writes `bytes` by a temp file in the same directory, then rename.
pub(crate) fn write_bytes(path: &Path, bytes: &[u8]) -> Result<(), String> {
    crate::atomic_write::guard_direct_write(path)?;
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|err| format!("creating {}: {err}", parent.display()))?;
    }
    let tmp = path.with_extension("ron.tmp");
    regia_agent::confined_fs::write(&tmp, bytes)
        .map_err(|err| format!("writing {}: {err}", tmp.display()))?;
    regia_agent::confined_fs::rename(&tmp, path).map_err(|err| {
        let _ = std::fs::remove_file(&tmp);
        format!("replacing {}: {err}", path.display())
    })
}

/// Restores the bytes of a `.tune.ron` file. The level document is unchanged.
pub(crate) struct RewriteTuneFile {
    /// File the command writes.
    pub(crate) path: PathBuf,
    /// Bytes before the write. `None` means the file did not exist.
    pub(crate) before: Option<Vec<u8>>,
    /// Bytes the command writes.
    pub(crate) after: Vec<u8>,
}

impl EditorCommand for RewriteTuneFile {
    fn apply(&mut self, _world: &mut World) {
        let _ = write_bytes(&self.path, &self.after);
    }

    fn revert(&mut self, _world: &mut World) {
        match &self.before {
            Some(bytes) => {
                let _ = write_bytes(&self.path, bytes);
            }
            None => {
                if crate::atomic_write::guard_direct_write(&self.path).is_ok() {
                    let _ = std::fs::remove_file(&self.path);
                }
            }
        }
    }

    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }

    fn description(&self) -> String {
        format!("Save tuning {}", self.path.display())
    }

    fn changes_level_state(&self) -> bool {
        false
    }
}

/// Editor agent methods of the Live Tuning dock.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.tune_attach",
                tool: "tune_attach",
                description: "Attach a game that was started outside the editor, by its agent directory. \
                    The Live Tuning dock selects that source. Errors: tune_bad_params.",
                params: &[
                    ParamSchema {
                        name: "dir",
                        kind: "string",
                        required: true,
                        description: "Agent directory that contains endpoint.json and token.",
                    },
                    ParamSchema {
                        name: "label",
                        kind: "string",
                        required: false,
                        description: "Name shown in the source list. Default: Attached game.",
                    },
                ],
                result: "{ runtime, dir }",
                mutating: true,
                permission: Permission::Play,
            },
            tune_attach as Handler,
        ),
        (
            MethodSchema {
                name: "editor.tune_diff",
                tool: "tune_diff",
                description: "Shown value against shipped for each dial of the running game. \
                    When allow_save_as_shipped is false, note is \"Shipped values live in code.\" \
                    Errors: tune_no_game, tune_ambiguous_source, tune_no_endpoint.",
                params: &[ParamSchema {
                    name: "runtime",
                    kind: "string",
                    required: false,
                    description: "Remote source id from editor.remote_sources. Omit to use the only running game.",
                }],
                result: "{ rows: [{ id, shipped, value, delta_text }], shipped_in_code, note }",
                mutating: false,
                permission: Permission::Read,
            },
            tune_diff as Handler,
        ),
        (
            MethodSchema {
                name: "editor.tune_export",
                tool: "tune_export",
                description: "Write a .tune.ron patch of the shown dial values to path. \
                    The path is the caller's and may be absolute. Errors: tune_no_game, \
                    tune_ambiguous_source, tune_no_endpoint, tune_bad_params, tune_io, tune_format.",
                params: &[
                    ParamSchema {
                        name: "path",
                        kind: "string",
                        required: true,
                        description: "File path ending in .tune.ron.",
                    },
                    ParamSchema {
                        name: "runtime",
                        kind: "string",
                        required: false,
                        description: "Remote source id. Omit to use the only running game.",
                    },
                ],
                result: "{ path, kind: \"patch\" }",
                mutating: true,
                permission: Permission::Play,
            },
            tune_export as Handler,
        ),
        (
            MethodSchema {
                name: "editor.tune_journal",
                tool: "tune_journal",
                description: "Journal rows from the running game: id, old, new, source, tick, wall_unix_ms. \
                    Errors: tune_no_game, tune_ambiguous_source, tune_no_endpoint, tune_bad_params.",
                params: &[
                    ParamSchema {
                        name: "limit",
                        kind: "integer",
                        required: false,
                        description: "How many newest rows. Default 50, range 1..=4096.",
                    },
                    ParamSchema {
                        name: "runtime",
                        kind: "string",
                        required: false,
                        description: "Remote source id. Omit to use the only running game.",
                    },
                ],
                result: "{ entries: [{ tick, wall_unix_ms, id, old, new, source }] }",
                mutating: false,
                permission: Permission::Read,
            },
            tune_journal as Handler,
        ),
        (
            MethodSchema {
                name: "editor.tune_list",
                tool: "tune_list",
                description: "Dials of the running game, groups ordered HOVER, PILOT, CAM, CTRL, GUN, IMPACT, AI. \
                    open true shows the Live Tuning dock and, when no game is running, returns empty dials \
                    with error tune_no_game. Without open, no game is an error so a script can poll. \
                    Errors: tune_no_game, tune_ambiguous_source, tune_no_endpoint.",
                params: &[
                    ParamSchema {
                        name: "runtime",
                        kind: "string",
                        required: false,
                        description: "Remote source id. Omit to use the only running game.",
                    },
                    ParamSchema {
                        name: "open",
                        kind: "boolean",
                        required: false,
                        description: "Open the Live Tuning dock. With no game, the call still succeeds.",
                    },
                ],
                result: "tune.list fields, plus error and note when open and no game is running",
                mutating: false,
                permission: Permission::Read,
            },
            tune_list as Handler,
        ),
        (
            MethodSchema {
                name: "editor.tune_preset_save",
                tool: "tune_preset_save",
                description: "Save the running game's shown dials as a user preset. \
                    Errors: tune_no_game, tune_ambiguous_source, tune_no_endpoint, tune_bad_params, \
                    tune_preset_reserved, tune_preset_exists, tune_format, tune_editing_locked.",
                params: &[
                    ParamSchema {
                        name: "name",
                        kind: "string",
                        required: true,
                        description: "Preset name. Shipped baseline is reserved.",
                    },
                    ParamSchema {
                        name: "note",
                        kind: "string",
                        required: false,
                        description: "Short note stored with the preset.",
                    },
                    ParamSchema {
                        name: "only_changed",
                        kind: "boolean",
                        required: false,
                        description: "Store only dials that differ from shipped.",
                    },
                    ParamSchema {
                        name: "runtime",
                        kind: "string",
                        required: false,
                        description: "Remote source id. Omit to use the only running game.",
                    },
                ],
                result: "tune.preset_save result",
                mutating: true,
                permission: Permission::Play,
            },
            tune_preset_save as Handler,
        ),
        (
            MethodSchema {
                name: "editor.tune_reset",
                tool: "tune_reset",
                description: "Queue a return to shipped for one dial, one group, or every dial. \
                    The game commits on its next tick. Errors: tune_no_game, tune_ambiguous_source, \
                    tune_no_endpoint, tune_bad_params, tune_unknown_id, tune_editing_locked.",
                params: &[
                    ParamSchema {
                        name: "id",
                        kind: "string",
                        required: false,
                        description: "One dial. Omit with group and all to reset every dial.",
                    },
                    ParamSchema {
                        name: "group",
                        kind: "string",
                        required: false,
                        description: "Every dial in this group.",
                    },
                    ParamSchema {
                        name: "all",
                        kind: "boolean",
                        required: false,
                        description: "True resets every dial. Pass only one of id, group, all.",
                    },
                    ParamSchema {
                        name: "runtime",
                        kind: "string",
                        required: false,
                        description: "Remote source id. Omit to use the only running game.",
                    },
                ],
                result: "tune.reset result",
                mutating: true,
                permission: Permission::Play,
            },
            tune_reset as Handler,
        ),
        (
            MethodSchema {
                name: "editor.tune_save",
                tool: "tune_save",
                description: "Write the shown values as the new shipped baseline at path, as one undo step. \
                    When the game's allow_save_as_shipped is false, the call writes nothing and returns \
                    tune_shipped_pinned. Errors: tune_no_game, tune_ambiguous_source, tune_no_endpoint, \
                    tune_bad_params, tune_io, tune_format, tune_shipped_pinned.",
                params: &[
                    ParamSchema {
                        name: "path",
                        kind: "string",
                        required: true,
                        description: "File path ending in .tune.ron. May be absolute.",
                    },
                    ParamSchema {
                        name: "runtime",
                        kind: "string",
                        required: false,
                        description: "Remote source id. Omit to use the only running game.",
                    },
                ],
                result: "{ path, undoable: true }",
                mutating: true,
                permission: Permission::Play,
            },
            tune_save as Handler,
        ),
        (
            MethodSchema {
                name: "editor.tune_set",
                tool: "tune_set",
                description: "Queue one dial change on the running game. source is editor. \
                    The game commits on its next tick. Errors: tune_no_game, tune_ambiguous_source, \
                    tune_no_endpoint, tune_bad_params, tune_unknown_id, tune_kind_mismatch, \
                    tune_out_of_range, tune_editing_locked.",
                params: &[
                    ParamSchema {
                        name: "id",
                        kind: "string",
                        required: true,
                        description: "Dial id from editor.tune_list.",
                    },
                    ParamSchema {
                        name: "value",
                        kind: "any",
                        required: true,
                        description: "JSON value of the dial kind: number, boolean, or choice index.",
                    },
                    ParamSchema {
                        name: "runtime",
                        kind: "string",
                        required: false,
                        description: "Remote source id. Omit to use the only running game.",
                    },
                ],
                result: "tune.set result: queued, generation, pending",
                mutating: true,
                permission: Permission::Play,
            },
            tune_set as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote_world::RemoteSource;

    fn source(id: &str, kind: &'static str, dir: Option<&str>) -> RemoteSource {
        RemoteSource {
            id: id.into(),
            label: id.into(),
            kind,
            dir: dir.map(PathBuf::from),
        }
    }

    #[test]
    fn groups_follow_the_dock_order() {
        let mut names = ["AI", "GUN", "HOVER", "ZED", "CAM", "PILOT", "CTRL", "IMPACT"];
        names.sort_by(|left, right| group_rank(left).cmp(&group_rank(right)));
        assert_eq!(
            names,
            ["HOVER", "PILOT", "CAM", "CTRL", "GUN", "IMPACT", "AI", "ZED"]
        );
    }

    #[test]
    fn one_remote_source_is_automatic() {
        let sources = vec![
            source("edit", "edit", None),
            source("launch", "launch", Some("/games/agent")),
        ];
        let picked = pick_tune_source(&sources, None).expect("the launch");
        assert_eq!(picked.id, "launch");
        let kept = pick_tune_source(&sources, Some("launch")).expect("stored id");
        assert_eq!(kept.id, "launch");
        let gone = pick_tune_source(&sources, Some("missing")).expect("falls back");
        assert_eq!(gone.id, "launch");
    }

    #[test]
    fn several_games_need_a_choice() {
        let sources = vec![
            source("launch", "launch", Some("/games/a")),
            source("attached-0", "attached", Some("/games/b")),
        ];
        assert_eq!(
            pick_tune_source(&sources, None).expect_err("two"),
            "tune_ambiguous_source"
        );
        assert_eq!(
            pick_tune_source(&sources, Some("attached-0")).expect("chosen").id,
            "attached-0"
        );
        assert_eq!(pick_tune_source(&[], None).expect_err("none"), "tune_no_game");
    }

    fn sample_list(allow_save: bool) -> Value {
        json!({
            "allow_save_as_shipped": allow_save,
            "tuned": true,
            "groups": [
                { "name": "AI", "changed": 0 },
                { "name": "HOVER", "changed": 1 },
                { "name": "PILOT", "changed": 0 }
            ],
            "dials": [
                {
                    "id": "pilot.sens",
                    "label": "Sens",
                    "group": "PILOT",
                    "kind": "f32",
                    "unit": "",
                    "min": 0, "max": 2, "step": 0,
                    "scale": "linear",
                    "hint_low": "low", "hint_high": "high",
                    "note": "", "quick": false,
                    "value": 1, "shipped": 1, "live": 1, "queued": false,
                    "norm": 0.5, "delta_text": "0", "labels": []
                },
                {
                    "id": "hover.lift",
                    "label": "Lift",
                    "group": "HOVER",
                    "kind": "f32",
                    "unit": "m/s",
                    "min": 0, "max": 100, "step": 1,
                    "scale": "linear",
                    "hint_low": "soft", "hint_high": "hard",
                    "note": "", "quick": false,
                    "value": 40, "shipped": 10, "live": 40, "queued": false,
                    "norm": 0.4, "delta_text": "+30 m/s", "labels": []
                }
            ]
        })
    }

    #[test]
    fn list_reorder_puts_hover_before_pilot() {
        let list = reorder_list(sample_list(true));
        let names: Vec<_> = list["groups"]
            .as_array()
            .expect("groups")
            .iter()
            .filter_map(|g| g["name"].as_str())
            .collect();
        assert_eq!(names, ["HOVER", "PILOT", "AI"]);
        assert_eq!(list["dials"][0]["id"], "hover.lift");
    }

    #[test]
    fn impact_sits_before_ai() {
        let list = reorder_list(json!({
            "groups": [
                { "name": "AI", "changed": 0 },
                { "name": "IMPACT", "changed": 0 }
            ],
            "dials": [
                { "id": "ai.range", "group": "AI" },
                { "id": "impact.kick", "group": "IMPACT" }
            ]
        }));
        let names: Vec<_> = list["groups"]
            .as_array()
            .expect("groups")
            .iter()
            .filter_map(|group| group["name"].as_str())
            .collect();
        assert_eq!(names, ["IMPACT", "AI"]);
        assert_eq!(list["dials"][0]["id"], "impact.kick");
        assert_eq!(list["dials"][1]["id"], "ai.range");
    }

    #[test]
    fn pinned_baseline_says_shipped_values_live_in_code() {
        let diff = diff_of(&sample_list(false));
        assert_eq!(diff["shipped_in_code"], json!(true));
        assert_eq!(diff["note"], "Shipped values live in code.");
        assert_eq!(diff["rows"][0]["id"], "hover.lift");
        assert_eq!(diff["rows"].as_array().expect("rows").len(), 1);
        let open = diff_of(&sample_list(true));
        assert_eq!(open["shipped_in_code"], json!(false));
        assert_eq!(open["note"], "");
    }

    #[test]
    fn export_writes_the_shown_dial() {
        let dir = regia_test_utils::unique_temp_dir("tune-export");
        let path = dir.join("patch.tune.ron");
        export_list_to(&sample_list(false), &path).expect("export");
        let text = std::fs::read_to_string(&path).expect("read");
        assert!(text.contains("hover.lift"), "{text}");
        assert!(text.contains("40"), "{text}");
        assert!(!text.contains("pilot.sens"), "{text}");
    }

    #[test]
    fn open_with_no_game_succeeds_and_a_poll_does_not() {
        let mut world = World::new();
        let opened = tune_list(&mut world, &json!({ "open": true })).expect("menu open");
        assert_eq!(opened["dials"].as_array().expect("dials").len(), 0);
        assert_eq!(opened["error"], "tune_no_game");
        assert!(world.resource::<LiveTuningDock>().open);
        let requests = &world.resource::<crate::editor_layout::LayoutRequests>().pending;
        assert!(requests.iter().any(|r| {
            matches!(
                r,
                crate::editor_layout::LayoutRequest::Open(crate::shell::Panel::LiveTuning)
            )
        }));
        let err = tune_list(&mut world, &json!({})).expect_err("poll");
        assert_eq!(regia_code(&err), "tune_no_game");
    }

    #[test]
    fn attach_without_an_endpoint_is_tune_no_endpoint() {
        let dir = regia_test_utils::unique_temp_dir("tune-attach");
        let mut world = World::new();
        let attached = tune_attach(
            &mut world,
            &json!({ "dir": dir.display().to_string(), "label": "Outside" }),
        )
        .expect("attach");
        assert_eq!(attached["runtime"], "attached-0");
        let err = tune_list(&mut world, &json!({})).expect_err("no endpoint");
        assert_eq!(regia_code(&err), "tune_no_endpoint");
    }

    #[test]
    fn tune_methods_are_registered() {
        let names: Vec<&str> = methods().into_iter().map(|(schema, _)| schema.name).collect();
        for name in [
            "editor.tune_attach",
            "editor.tune_diff",
            "editor.tune_export",
            "editor.tune_journal",
            "editor.tune_list",
            "editor.tune_preset_save",
            "editor.tune_reset",
            "editor.tune_save",
            "editor.tune_set",
        ] {
            assert!(names.contains(&name), "{name}");
        }
    }

    #[test]
    fn the_panel_draws_a_cached_list() {
        // A pixel golden of this panel is not blessed here. The accesskit labels check the row.
        let mut world = World::new();
        world.insert_resource(LiveTuningDock {
            last: Some(reorder_list(sample_list(false))),
            frames: 2,
            ..LiveTuningDock::default()
        });
        let ctx = egui::Context::default();
        let update = crate::canvas_keys::test_input::frame(&ctx, [900.0, 700.0], vec![], |ui| {
            egui::CentralPanel::default().show(ui, |ui| show(ui, &mut world));
        });
        let labels: Vec<String> = update
            .nodes
            .iter()
            .filter_map(|(_, node)| node.label().map(str::to_string))
            .collect();
        // AccessKit names the interactive controls. A pinned baseline hides Save to data.
        assert!(labels.iter().any(|label| label == "HOVER (1)"), "{labels:?}");
        assert!(labels.iter().any(|label| label == "Export patch"), "{labels:?}");
        assert!(labels.iter().all(|label| label != "Save to data"), "{labels:?}");
    }
}
