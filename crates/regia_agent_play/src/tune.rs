// SPDX-License-Identifier: MPL-2.0
//! `tune.*` on the game agent server (ADR-16389, ADR-16406, ADR-16413, `book/agents/live-tuning.md`).
//!
//! The registry is [`regia_ui::LiveDials`] when the game inserted one, otherwise
//! [`regia_tune::ecs::SharedTune`] when a pack installed one, otherwise [`TuneSession`].
//! `tune.set` only queues. The sim commits the queue with [`TuneSet::apply_pending`] at a tick
//! boundary. The in-game panel does not commit it. `tune.ab_record` runs one feel scenario on
//! the shipped side and again on the live side.

use std::path::{Component, Path};
use std::sync::Arc;

use regia_ecs::prelude::*;
use regia_tune::ecs::SharedTune;
use regia_tune::{DialKind, DialSpec, JournalEntry, TuneDelta, TuneError, TuneSet, TuneSource, TuneValue};
use serde_json::{Map, Number, Value, json};

use crate::protocol::{INVALID_PARAMS, RpcError};

/// Live dials for the game agent.
///
/// Insert this before play with the dials the game registered. A later insert replaces an empty
/// session that a read created. `tune.set` only queues.
#[derive(Resource)]
pub struct TuneSession(
    /// The dial registry.
    pub TuneSet,
);

#[doc(hidden)]
pub fn list(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    Ok(with_tune_mut(world, |set| list_value(set)))
}

#[doc(hidden)]
pub fn get(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let id = req_id(params)?;
    with_tune_mut(world, |set| one_dial(set, &id))
}

#[doc(hidden)]
pub fn set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let map = object(params).ok_or_else(|| bad("id"))?;
    let source = parse_source(map)?;
    with_tune_mut(world, |set| {
        let planned = plan(set, map)?;
        let mut queued = 0_u64;
        for (id, value) in planned {
            set.set(&id, value, source).map_err(|err| from_tune(&err))?;
            queued += 1;
        }
        Ok(json!({
            "queued": queued,
            "generation": set.generation(),
            "pending": set.pending_count(),
        }))
    })
}

#[doc(hidden)]
pub fn reset(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let which = reset_which(params)?;
    with_tune_mut(world, |set| {
        let reset = match &which {
            ResetWhich::All => set.reset_all(TuneSource::Agent),
            ResetWhich::Id(id) => set.reset_id(id, TuneSource::Agent),
            ResetWhich::Group(group) => set.reset_group(group, TuneSource::Agent),
        }
        .map_err(|err| from_tune(&err))?;
        Ok(json!({ "reset": reset, "generation": set.generation() }))
    })
}

#[doc(hidden)]
pub fn presets(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    Ok(with_tune_mut(world, |set| {
        let rows: Vec<Value> = set
            .presets()
            .iter()
            .map(|preset| json!({ "name": preset.name, "kind": preset.kind.as_str(), "note": preset.note }))
            .collect();
        json!({ "presets": rows })
    }))
}

#[doc(hidden)]
pub fn preset_apply(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let name = req_name(params)?;
    with_tune_mut(world, |set| {
        let queued = set.apply_preset(&name).map_err(|err| from_tune(&err))?;
        Ok(json!({ "name": name, "queued": queued }))
    })
}

#[doc(hidden)]
pub fn preset_save(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let (name, note, only_changed) = save_args(params)?;
    with_tune_mut(world, |set| {
        set.save_user_preset(&name, &note, only_changed)
            .map_err(|err| from_tune(&err))?;
        Ok(json!({ "name": name, "kind": "user" }))
    })
}

#[doc(hidden)]
pub fn diff(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    Ok(with_tune_mut(world, |set| json!({ "changed": diff_rows(set) })))
}

#[doc(hidden)]
pub fn save(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let raw = req_path(params)?;
    let root = crate::req_path::project_root(world);
    if root.as_os_str().is_empty() {
        return Err(tune_rpc(
            "tune_io",
            "no project directory is set",
            "set the agent project directory",
        ));
    }
    let full = crate::req_path::project_path_in(&root, "path", &raw)?;
    crate::req_path::refuse_special(&raw, &full)?;
    with_tune_mut(world, |set| {
        let backup = set.save_as_shipped(&full).map_err(|err| from_tune(&err))?;
        let backup = match backup {
            Some(_) => Value::String(format!("{raw}.bak")),
            None => Value::Null,
        };
        Ok(json!({ "path": raw, "backup": backup }))
    })
}

#[doc(hidden)]
pub fn journal(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let limit = journal_limit(params)?;
    Ok(with_tune_mut(world, |set| {
        let rows = set.journal();
        let start = rows.len().saturating_sub(limit);
        let entries: Vec<Value> = rows[start..].iter().map(entry_json).collect();
        json!({ "entries": entries })
    }))
}

#[doc(hidden)]
pub fn ab_record(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let map = object(params).ok_or_else(|| bad("scenario"))?;
    let scenario = match map.get("scenario") {
        Some(Value::String(name)) if !name.is_empty() => name.clone(),
        _ => return Err(bad("scenario")),
    };
    let seconds = match map.get("seconds") {
        Some(Value::Number(number)) => number.as_f64().ok_or_else(|| bad("seconds"))?,
        _ => return Err(bad("seconds")),
    };
    if !seconds.is_finite() || seconds <= 0.0 {
        return Err(bad("seconds"));
    }
    let Some(scenario_seconds) = regia_physics::feel::scenario_seconds(&scenario) else {
        return Err(tune_rpc(
            "tune_ab_scenario",
            format!("unknown feel scenario {scenario:?}"),
            "scenario is one of hover-accel, hover-coast, hover-turn, car-accel, car-skidpad, car-bump-strip",
        ));
    };
    let root = crate::req_path::project_root(world);
    if root.as_os_str().is_empty() {
        return Err(tune_rpc(
            "tune_io",
            "no project directory is set",
            "set the agent project directory",
        ));
    }
    // Commit first so the live recording matches the values the next tick copies.
    let (shipped_hull, shipped_car, live_hull, live_car) = with_tune_mut(world, |set| {
        set.apply_pending(0);
        (
            regia_physics::dials::feel_hull_shipped(set),
            regia_physics::dials::feel_car_shipped(set),
            regia_physics::dials::feel_hull(set),
            regia_physics::dials::feel_car(set),
        )
    });
    let shipped = regia_physics::feel::run_scenario_with(&scenario, "shipped", &shipped_hull, &shipped_car)
        .map_err(|err| {
        tune_rpc(
            "tune_ab_feel",
            err.to_string(),
            "the built-in scenario could not run",
        )
    })?;
    let live =
        regia_physics::feel::run_scenario_with(&scenario, "live", &live_hull, &live_car).map_err(|err| {
            tune_rpc(
                "tune_ab_feel",
                err.to_string(),
                "the built-in scenario could not run",
            )
        })?;
    let tolerance = zero_tolerance(&shipped);
    let report = regia_feel::compare(&shipped, &live, &tolerance).map_err(|err| {
        tune_rpc(
            "tune_ab_feel",
            err.to_string(),
            "the two recordings could not be compared",
        )
    })?;
    let shipped_name = format!("{scenario}-shipped.feelrec");
    let live_name = format!("{scenario}-live.feelrec");
    let report_name = format!("{scenario}-ab.txt");
    write_recording(&root.join(&shipped_name), &shipped)?;
    write_recording(&root.join(&live_name), &live)?;
    write_bytes(&root.join(&report_name), report.to_text().as_bytes())?;
    let channels: Vec<Value> = report
        .channels
        .iter()
        .map(|channel| {
            json!({
                "name": channel.name,
                "max_abs_err": channel.max_abs_err,
                "pass": channel.pass,
            })
        })
        .collect();
    Ok(json!({
        "scenario": scenario,
        "seconds": seconds,
        "scenario_seconds": scenario_seconds,
        "channels": channels,
        "shipped": shipped_name,
        "live": live_name,
        "report": report_name,
    }))
}

/// Opens the in-game panel. `params` is `null` or an object. An unknown `tab` is refused when
/// the set has dials, and the panel stays as it was.
#[doc(hidden)]
pub fn panel_open(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let map = optional_object(params)?;
    let tab = match map.and_then(|fields| fields.get("tab")) {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(_) => return Err(bad("tab")),
    };
    let pass_through = match map.and_then(|fields| fields.get("pass_through")) {
        None | Some(Value::Null) => None,
        Some(Value::Bool(bit)) => Some(*bit),
        Some(_) => return Err(bad("pass_through")),
    };
    with_panel(world, |set, panel, config| {
        if let Some(name) = tab.as_deref() {
            if !name.is_empty() && !set.specs().is_empty() {
                let groups = regia_ui::tune_panel::ordered_groups(set, config);
                if !groups.iter().any(|(group, _)| group == name) {
                    return Err(bad("tab"));
                }
            }
            panel.tab = name.to_owned();
        }
        if let Some(bit) = pass_through {
            panel.pass_through = bit;
        }
        panel.open(set, config);
        Ok(regia_ui::tune_panel::panel_state_value(set, panel, config))
    })
}

/// Releases compare, then closes the panel. The last tab stays.
#[doc(hidden)]
pub fn panel_close(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let _map = optional_object(params)?;
    with_panel(world, |set, panel, config| {
        panel.close(set);
        Ok(regia_ui::tune_panel::panel_state_value(set, panel, config))
    })
}

/// Reads the panel. Answers when the panel is closed.
#[doc(hidden)]
pub fn panel_state(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let _map = optional_object(params)?;
    with_panel(world, |set, panel, config| {
        Ok(regia_ui::tune_panel::panel_state_value(set, panel, config))
    })
}

/// `play.expect` predicate `tune.value`: the committed value, not a queued edit.
///
/// The sim calls `apply_pending`. The panel and `tune.set` only queue.
#[doc(hidden)]
pub fn expect_value(world: &World, condition: &Value) -> Result<(bool, String), String> {
    let fields = condition.as_object().ok_or("tune.value needs an object")?;
    let id = fields
        .get("id")
        .and_then(Value::as_str)
        .ok_or("tune.value needs a string id")?;
    let expected = fields.get("value").ok_or("tune.value needs value")?;
    let got = if let Some(dials) = world.get_resource::<regia_ui::LiveDials>() {
        dials.lock().get(id)
    } else if let Some(shared) = world.get_resource::<SharedTune>() {
        match shared.0.lock() {
            Ok(guard) => guard.get(id),
            Err(poisoned) => poisoned.into_inner().get(id),
        }
    } else if let Some(session) = world.get_resource::<TuneSession>() {
        session.0.get(id)
    } else {
        None
    };
    let Some(got) = got else {
        return Ok((false, format!("no committed value for {id}")));
    };
    let holds = match (&got, expected) {
        (TuneValue::F32(number) | TuneValue::Multiplier(number), Value::Number(want)) => want
            .as_f64()
            .is_some_and(|want| (f64::from(*number) - want).abs() <= 1e-3),
        (TuneValue::I32(number), Value::Number(want)) => want.as_i64() == Some(i64::from(*number)),
        (TuneValue::Bool(bit), Value::Bool(want)) => bit == want,
        (TuneValue::Choice(index), Value::Number(want)) => want.as_u64() == Some(u64::from(*index)),
        _ => false,
    };
    Ok((holds, format!("{id} committed {got:?}, expected {expected}")))
}

/// The panel and the set together. A config `pass_through` of true stays on when the panel flag is false.
///
/// The set is the same one `with_tune_mut` locks: `LiveDials`, then `SharedTune`, then `TuneSession`.
fn with_panel<R>(
    world: &mut World,
    body: impl FnOnce(&mut TuneSet, &mut regia_ui::TunePanel, &regia_ui::TunePanelConfig) -> R,
) -> R {
    if world.get_resource::<regia_ui::TunePanel>().is_none() {
        world.insert_resource(regia_ui::TunePanel::default());
    }
    if world.get_resource::<regia_ui::TunePanelConfig>().is_none() {
        world.insert_resource(regia_ui::TunePanelConfig::default());
    }
    let config = world.resource::<regia_ui::TunePanelConfig>().clone();
    if let Some(arc) = world
        .get_resource::<regia_ui::LiveDials>()
        .map(regia_ui::LiveDials::handle)
    {
        let mut panel = world.resource::<regia_ui::TunePanel>().clone();
        let result = {
            let mut set = arc.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            body(&mut set, &mut panel, &config)
        };
        world.insert_resource(panel);
        result
    } else if let Some(arc) = world.get_resource::<SharedTune>().map(|tune| Arc::clone(&tune.0)) {
        let mut panel = world.resource::<regia_ui::TunePanel>().clone();
        let result = {
            let mut set = match arc.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            body(&mut set, &mut panel, &config)
        };
        world.insert_resource(panel);
        result
    } else {
        let mut panel = world.remove_resource::<regia_ui::TunePanel>().unwrap_or_default();
        let result = {
            let mut session = session(world);
            body(&mut session.0, &mut panel, &config)
        };
        world.insert_resource(panel);
        result
    }
}

fn optional_object(params: &Value) -> Result<Option<&Map<String, Value>>, RpcError> {
    match params {
        Value::Null => Ok(None),
        Value::Object(map) => Ok(Some(map)),
        _ => Err(bad("params")),
    }
}

fn session(world: &mut World) -> Mut<'_, TuneSession> {
    if world.get_resource::<TuneSession>().is_none() {
        world.insert_resource(TuneSession(TuneSet::new()));
    }
    world.resource_mut::<TuneSession>()
}

/// Locks the registry `tune.*` reads and writes.
///
/// [`regia_ui::LiveDials`] is the set the in-game panel draws, so it wins when the game inserted
/// one. [`SharedTune`] is the set a running pack copies, and it wins over [`TuneSession`]. The
/// three are different objects.
fn with_tune_mut<R>(world: &mut World, body: impl FnOnce(&mut TuneSet) -> R) -> R {
    if let Some(arc) = world
        .get_resource::<regia_ui::LiveDials>()
        .map(regia_ui::LiveDials::handle)
    {
        let mut set = arc.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        return body(&mut set);
    }
    let shared = world.get_resource::<SharedTune>().map(|tune| Arc::clone(&tune.0));
    if let Some(tune) = shared {
        let mut guard = match tune.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        return body(&mut guard);
    }
    let mut session = session(world);
    body(&mut session.0)
}

/// Names every channel with a zero allowance, so any movement is listed and fails its sample.
fn zero_tolerance(recording: &regia_feel::Recording) -> regia_feel::FeelTolerance {
    let mut tolerance = regia_feel::FeelTolerance::new(regia_feel::Alignment::SameTicks);
    let zero = regia_feel::ChannelTolerance {
        abs: 0.0,
        rel: 0.0,
        rms: None,
    };
    for channel in &recording.channels {
        tolerance.channels.0.push((channel.name.clone(), zero));
    }
    tolerance
}

fn write_recording(path: &Path, recording: &regia_feel::Recording) -> Result<(), RpcError> {
    let mut bytes = Vec::new();
    recording.write(&mut bytes).map_err(|err| {
        tune_rpc(
            "tune_io",
            err.to_string(),
            "check that the project directory is writable",
        )
    })?;
    write_bytes(path, &bytes)
}

fn write_bytes(path: &Path, bytes: &[u8]) -> Result<(), RpcError> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static TMP: AtomicU64 = AtomicU64::new(0);
    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let file = path.file_name().and_then(|name| name.to_str()).unwrap_or("feel");
    let pid = std::process::id();
    let n = TMP.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".{file}.{pid}.{n}.tmp"));
    let io = |err: std::io::Error| {
        tune_rpc(
            "tune_io",
            err.to_string(),
            "check that the project directory is writable",
        )
    };
    crate::req_path::write_new_temp(&tmp, bytes).map_err(io)?;
    if let Err(err) = crate::confined_fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(io(err));
    }
    Ok(())
}

fn list_value(set: &TuneSet) -> Value {
    let groups: Vec<Value> = set
        .groups()
        .into_iter()
        .map(|(name, changed)| json!({ "name": name, "changed": changed }))
        .collect();
    let dials: Vec<Value> = set.specs().iter().map(|spec| dial_row(set, spec)).collect();
    json!({
        "context": set.context(),
        "changed": set.changed_count(),
        "groups": groups,
        "dials": dials,
        "live_edit": set.live_edit(),
        "allow_save_as_shipped": set.allow_save_as_shipped(),
        "tuned": set.is_tuned(),
        "fingerprint": set.tune_fingerprint(),
        "generation": set.generation(),
    })
}

fn dial_row(set: &TuneSet, spec: &DialSpec) -> Value {
    let id = spec.id.as_str();
    json!({
        "id": id,
        "label": spec.label,
        "group": spec.group,
        "kind": spec.kind.as_str(),
        "unit": spec.unit,
        "min": float_json(spec.min),
        "max": float_json(spec.max),
        "step": float_json(spec.step),
        "scale": spec.scale.as_str(),
        "hint_low": spec.hint_low,
        "hint_high": spec.hint_high,
        "note": spec.note,
        "quick": spec.quick,
        "value": opt_value(set.shown(id)),
        "shipped": opt_value(set.shipped(id)),
        "live": opt_value(set.get(id)),
        "queued": set.is_queued(id).unwrap_or(false),
        "norm": set.norm_of(id).map(float_json).unwrap_or(Value::Null),
        "delta_text": set.delta_text(id).unwrap_or_default(),
        "labels": spec.kind.labels(),
    })
}

fn one_dial(set: &TuneSet, id: &str) -> Result<Value, RpcError> {
    let spec = set.spec(id).ok_or_else(|| unknown(id))?;
    Ok(json!({
        "id": id,
        "value": opt_value(set.shown(id)),
        "shipped": opt_value(set.shipped(id)),
        "live": opt_value(set.get(id)),
        "queued": set.is_queued(id).unwrap_or(false),
        "norm": set.norm_of(id).map(float_json).unwrap_or(Value::Null),
        "delta_text": set.delta_text(id).unwrap_or_default(),
        "unit": spec.unit,
        "kind": spec.kind.as_str(),
    }))
}

fn diff_rows(set: &TuneSet) -> Vec<Value> {
    let mut rows = Vec::new();
    for spec in set.specs() {
        let changed = match set.delta(&spec.id) {
            Some(TuneDelta::Unchanged) | None => false,
            Some(_) => true,
        };
        if !changed {
            continue;
        }
        rows.push(json!({
            "id": spec.id,
            "shipped": opt_value(set.shipped(&spec.id)),
            "value": opt_value(set.shown(&spec.id)),
            "delta_text": set.delta_text(&spec.id).unwrap_or_default(),
        }));
    }
    rows
}

fn entry_json(entry: &JournalEntry) -> Value {
    json!({
        "tick": entry.tick,
        "wall_unix_ms": entry.wall_unix_ms,
        "id": entry.id,
        "old": value_json(&entry.old),
        "new": value_json(&entry.new),
        "source": entry.source.as_str(),
    })
}

fn plan(set: &TuneSet, map: &Map<String, Value>) -> Result<Vec<(String, TuneValue)>, RpcError> {
    if map.contains_key("id") && map.contains_key("changes") {
        return Err(bad("changes"));
    }
    if let Some(changes) = map.get("changes") {
        let Value::Array(items) = changes else {
            return Err(bad("changes"));
        };
        if items.is_empty() {
            return Err(bad("changes"));
        }
        let mut planned = Vec::with_capacity(items.len());
        for item in items {
            planned.push(one_change(set, item)?);
        }
        return Ok(planned);
    }
    if !map.contains_key("id") {
        return Err(bad("id"));
    }
    let id = match map.get("id") {
        Some(Value::String(text)) if !text.is_empty() => text.clone(),
        _ => return Err(bad("id")),
    };
    let raw = map.get("value").ok_or_else(|| bad("value"))?;
    let value = stored(set, &id, raw)?;
    Ok(vec![(id, value)])
}

fn one_change(set: &TuneSet, item: &Value) -> Result<(String, TuneValue), RpcError> {
    let Some(map) = item.as_object() else {
        return Err(bad("changes"));
    };
    let id = match map.get("id") {
        Some(Value::String(text)) if !text.is_empty() => text.clone(),
        _ => return Err(bad("id")),
    };
    let raw = map.get("value").ok_or_else(|| bad("value"))?;
    let value = stored(set, &id, raw)?;
    Ok((id, value))
}

fn stored(set: &TuneSet, id: &str, raw: &Value) -> Result<TuneValue, RpcError> {
    let spec = set.spec(id).ok_or_else(|| unknown(id))?;
    parse_value(spec, raw)
}

fn parse_value(spec: &DialSpec, raw: &Value) -> Result<TuneValue, RpcError> {
    let value = match (&spec.kind, raw) {
        (DialKind::Bool, Value::Bool(bit)) => TuneValue::Bool(*bit),
        (DialKind::I32, Value::Number(number)) => TuneValue::I32(i32_number(number)?),
        (DialKind::F32, Value::Number(number)) => TuneValue::F32(f32_number(number)?),
        (DialKind::Multiplier, Value::Number(number)) => TuneValue::Multiplier(f32_number(number)?),
        (DialKind::Choice { labels }, Value::String(label)) => choice_label(labels, label)?,
        (DialKind::Choice { .. }, Value::Number(number)) => choice_index(number)?,
        _ => return Err(kind_mismatch(&spec.id)),
    };
    spec.normalize_value(value).map_err(|err| from_tune(&err))
}

fn choice_label(labels: &[String], label: &str) -> Result<TuneValue, RpcError> {
    let Some(index) = labels.iter().position(|item| item == label) else {
        return Err(tune_rpc(
            "tune_out_of_range",
            format!("no choice labeled {label}"),
            "pass a label from the dial or an index",
        ));
    };
    let Some(index) = u32::try_from(index).ok() else {
        return Err(tune_rpc(
            "tune_out_of_range",
            "choice index does not fit",
            "use a shorter label list",
        ));
    };
    Ok(TuneValue::Choice(index))
}

fn choice_index(number: &Number) -> Result<TuneValue, RpcError> {
    let Some(index) = number.as_u64() else {
        return Err(kind_mismatch("choice"));
    };
    let Some(index) = u32::try_from(index).ok() else {
        return Err(tune_rpc(
            "tune_out_of_range",
            "choice index does not fit",
            "pass an index in the label list",
        ));
    };
    Ok(TuneValue::Choice(index))
}

fn i32_number(number: &Number) -> Result<i32, RpcError> {
    let Some(value) = number.as_i64() else {
        return Err(kind_mismatch("i32"));
    };
    i32::try_from(value).map_err(|_| {
        tune_rpc(
            "tune_out_of_range",
            "value is outside i32",
            "pass a whole number in the dial range",
        )
    })
}

fn f32_number(number: &Number) -> Result<f32, RpcError> {
    let Some(value) = number.as_f64() else {
        return Err(tune_rpc(
            "tune_out_of_range",
            "value must be finite",
            "pass a finite number",
        ));
    };
    if !value.is_finite() {
        return Err(tune_rpc(
            "tune_out_of_range",
            "value must be finite",
            "pass a finite number",
        ));
    }
    Ok(value as f32)
}

enum ResetWhich {
    All,
    Id(String),
    Group(String),
}

fn reset_which(params: &Value) -> Result<ResetWhich, RpcError> {
    let Some(map) = object(params) else {
        return Ok(ResetWhich::All);
    };
    let id_on = map.contains_key("id");
    let group_on = map.contains_key("group");
    let all_on = map.contains_key("all");
    let count = usize::from(id_on) + usize::from(group_on) + usize::from(all_on);
    if count > 1 {
        return Err(bad("selector"));
    }
    if count == 0 {
        return Ok(ResetWhich::All);
    }
    if id_on {
        let id = match map.get("id") {
            Some(Value::String(text)) if !text.is_empty() => text.clone(),
            _ => return Err(bad("id")),
        };
        return Ok(ResetWhich::Id(id));
    }
    if group_on {
        let group = match map.get("group") {
            Some(Value::String(text)) => text.clone(),
            _ => return Err(bad("group")),
        };
        return Ok(ResetWhich::Group(group));
    }
    match map.get("all") {
        Some(Value::Bool(true)) => Ok(ResetWhich::All),
        _ => Err(bad("all")),
    }
}

fn save_args(params: &Value) -> Result<(String, String, bool), RpcError> {
    let map = object(params).ok_or_else(|| bad("name"))?;
    let name = match map.get("name") {
        Some(Value::String(text)) => text.clone(),
        _ => return Err(bad("name")),
    };
    let note = match map.get("note") {
        None => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(_) => return Err(bad("note")),
    };
    let only_changed = match map.get("only_changed") {
        None => false,
        Some(Value::Bool(bit)) => *bit,
        Some(_) => return Err(bad("only_changed")),
    };
    Ok((name, note, only_changed))
}

fn req_name(params: &Value) -> Result<String, RpcError> {
    let map = object(params).ok_or_else(|| bad("name"))?;
    match map.get("name") {
        Some(Value::String(text)) if !text.is_empty() => Ok(text.clone()),
        _ => Err(bad("name")),
    }
}

fn req_id(params: &Value) -> Result<String, RpcError> {
    let map = object(params).ok_or_else(|| bad("id"))?;
    match map.get("id") {
        Some(Value::String(text)) if !text.is_empty() => Ok(text.clone()),
        _ => Err(bad("id")),
    }
}

fn req_path(params: &Value) -> Result<String, RpcError> {
    let map = object(params).ok_or_else(|| bad("path"))?;
    let raw = match map.get("path") {
        Some(Value::String(text)) => text.as_str(),
        _ => return Err(bad("path")),
    };
    if !tune_path_ok(raw) {
        return Err(bad("path"));
    }
    Ok(raw.to_string())
}

fn tune_path_ok(raw: &str) -> bool {
    if raw.is_empty()
        || raw.contains('\0')
        || raw.contains('\\')
        || raw.contains(':')
        || !raw.ends_with(".tune.ron")
    {
        return false;
    }
    let path = Path::new(raw);
    if path.is_absolute() {
        return false;
    }
    path.components().all(|component| match component {
        Component::Normal(part) => part.to_str().is_some(),
        Component::CurDir => true,
        Component::ParentDir | Component::RootDir | Component::Prefix(_) => false,
    })
}

fn journal_limit(params: &Value) -> Result<usize, RpcError> {
    let Some(map) = object(params) else {
        return Ok(50);
    };
    match map.get("limit") {
        None => Ok(50),
        Some(Value::Number(number)) => {
            let Some(value) = number.as_u64() else {
                return Err(bad("limit"));
            };
            let Some(value) = usize::try_from(value).ok() else {
                return Err(bad("limit"));
            };
            if (1..=4096).contains(&value) {
                Ok(value)
            } else {
                Err(bad("limit"))
            }
        }
        Some(_) => Err(bad("limit")),
    }
}

fn parse_source(map: &Map<String, Value>) -> Result<TuneSource, RpcError> {
    match map.get("source") {
        None => Ok(TuneSource::Agent),
        Some(Value::String(text)) => TuneSource::parse(text).ok_or_else(|| bad("source")),
        Some(_) => Err(bad("source")),
    }
}

fn object(params: &Value) -> Option<&Map<String, Value>> {
    params.as_object()
}

fn opt_value(value: Option<TuneValue>) -> Value {
    value.as_ref().map(value_json).unwrap_or(Value::Null)
}

fn value_json(value: &TuneValue) -> Value {
    match value {
        TuneValue::F32(number) | TuneValue::Multiplier(number) => float_json(f64::from(*number)),
        TuneValue::I32(number) => json!(number),
        TuneValue::Bool(bit) => json!(bit),
        TuneValue::Choice(index) => json!(index),
    }
}

fn float_json(value: f64) -> Value {
    Number::from_f64(value).map(Value::Number).unwrap_or(Value::Null)
}

fn bad(field: &str) -> RpcError {
    tune_rpc(
        "tune_bad_params",
        format!("bad tune parameter `{field}`"),
        "check the method's parameters in book/agents/live-tuning.md",
    )
}

fn unknown(id: &str) -> RpcError {
    tune_rpc(
        "tune_unknown_id",
        format!("no dial is registered as {id}"),
        "tune.list names every registered id",
    )
}

fn kind_mismatch(id: &str) -> RpcError {
    tune_rpc(
        "tune_kind_mismatch",
        format!("value kind does not match dial {id}"),
        "pass a JSON value of the dial kind",
    )
}

fn from_tune(err: &TuneError) -> RpcError {
    tune_rpc(err.code(), err.message(), hint_for(err.code()))
}

fn tune_rpc(code: &'static str, message: impl Into<String>, hint: &str) -> RpcError {
    RpcError::new(INVALID_PARAMS, code, message, hint)
}

fn hint_for(code: &str) -> &'static str {
    match code {
        "tune_unknown_id" => "tune.list names every registered id",
        "tune_kind_mismatch" => "pass a JSON value of the dial kind",
        "tune_editing_locked" => "live editing is off in this build; dials still load from data",
        "tune_out_of_range" => "pass a finite value; a choice index must be in the label list",
        "tune_preset_unknown" => "tune.presets lists the names",
        "tune_preset_reserved" => "pick a name other than Shipped baseline",
        "tune_preset_exists" => "pick a name that is not already a game or user preset",
        "tune_io" => "check that the project directory is writable",
        "tune_format" => "keep the preset name and note inside the documented limits",
        "tune_duplicate_id" => "register each dial id once",
        "tune_shipped_pinned" => "this set keeps its shipped baseline; export a patch instead",
        "tune_ab_scenario" => {
            "scenario is one of hover-accel, hover-coast, hover-turn, car-accel, car-skidpad, car-bump-strip"
        }
        "tune_ab_feel" => "the built-in scenario could not run, or the two recordings could not be compared",
        _ => "check the tune method parameters",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn zero_clock() -> u64 {
        0
    }

    fn code_of(err: &RpcError) -> &str {
        err.data
            .as_ref()
            .and_then(|data| data.get("code"))
            .and_then(Value::as_str)
            .unwrap_or("")
    }

    fn must(result: Result<Value, RpcError>) -> Value {
        match result {
            Ok(value) => value,
            Err(err) => panic!("{err:?}"),
        }
    }

    fn world_with(edit: bool) -> (World, std::path::PathBuf) {
        let dir = regia_test_utils::unique_temp_dir("tune-agent");
        let mut world = World::new();
        world.insert_resource(crate::AgentSettings {
            project_dir: Some(dir.clone()),
        });
        let mut set = TuneSet::with_live_edit(edit);
        let spec = DialSpec::new("weapon.sidearm.speed", "GUN", DialKind::F32)
            .label("Bullet speed")
            .range(50.0, 1500.0)
            .step(10.0)
            .unit("m/s");
        match set.register_f32(spec, 100.0) {
            Ok(_) => {}
            Err(err) => panic!("{err}"),
        }
        set.set_clock(zero_clock);
        world.insert_resource(TuneSession(set));
        (world, dir)
    }

    #[test]
    fn set_queues_and_list_shows_the_pending_value() {
        let (mut world, _) = world_with(true);
        let queued = must(set(
            &mut world,
            &json!({"id": "weapon.sidearm.speed", "value": 400}),
        ));
        assert_eq!(queued["queued"], json!(1));
        assert_eq!(queued["generation"], json!(0));
        assert_eq!(queued["pending"], json!(1));
        let listed = must(list(&mut world, &Value::Null));
        let dial = &listed["dials"][0];
        assert_eq!(dial["value"], json!(400.0));
        assert_eq!(dial["live"], json!(100.0));
        assert_eq!(dial["queued"], json!(true));
        assert_eq!(listed["changed"], json!(1));
        assert_eq!(listed["tuned"], json!(false));
        assert_eq!(listed["fingerprint"], json!(0));
        assert_eq!(listed["allow_save_as_shipped"], json!(true));
        assert_eq!(listed["groups"][0]["name"], json!("GUN"));
        assert_eq!(listed["groups"][0]["changed"], json!(1));
    }

    #[test]
    fn unknown_get_and_locked_set() {
        let (mut world, _) = world_with(true);
        let missing = match get(&mut world, &json!({"id": "no.such"})) {
            Err(err) => err,
            Ok(value) => panic!("known {value}"),
        };
        assert_eq!(code_of(&missing), "tune_unknown_id");
        let (mut locked, _) = world_with(false);
        let refused = match set(&mut locked, &json!({"id": "weapon.sidearm.speed", "value": 400})) {
            Err(err) => err,
            Ok(value) => panic!("queued {value}"),
        };
        assert_eq!(code_of(&refused), "tune_editing_locked");
        let listed = must(list(&mut locked, &json!({})));
        assert_eq!(listed["live_edit"], json!(false));
        assert_eq!(listed["dials"][0]["live"], json!(100.0));
    }

    #[test]
    fn save_refuses_a_parent_path_and_writes_a_relative_file() {
        let (mut world, dir) = world_with(true);
        let refused = match save(&mut world, &json!({"path": "../outside.tune.ron"})) {
            Err(err) => err,
            Ok(value) => panic!("wrote {value}"),
        };
        assert_eq!(code_of(&refused), "tune_bad_params");
        assert!(!dir.join("outside.tune.ron").exists());
        let empty = match save(&mut world, &json!({})) {
            Err(err) => err,
            Ok(value) => panic!("wrote {value}"),
        };
        assert_eq!(code_of(&empty), "tune_bad_params");
        let written = must(save(&mut world, &json!({"path": "sidearm.tune.ron"})));
        assert_eq!(written["path"], json!("sidearm.tune.ron"));
        assert!(written["backup"].is_null());
        assert!(dir.join("sidearm.tune.ron").is_file());
    }

    #[test]
    fn a_pinned_baseline_refuses_save_as_shipped() {
        let (mut world, dir) = world_with(true);
        {
            let mut session = session(&mut world);
            session.0.set_allow_save_as_shipped(false);
        }
        let listed = must(list(&mut world, &Value::Null));
        assert_eq!(listed["allow_save_as_shipped"], json!(false));
        let refused = match save(&mut world, &json!({"path": "sidearm.tune.ron"})) {
            Err(err) => err,
            Ok(value) => panic!("wrote {value}"),
        };
        assert_eq!(code_of(&refused), "tune_shipped_pinned");
        assert!(!dir.join("sidearm.tune.ron").exists());
    }

    #[test]
    fn journal_preset_and_reset() {
        let (mut world, _) = world_with(true);
        must(set(
            &mut world,
            &json!({"id": "weapon.sidearm.speed", "value": 400, "source": "agent"}),
        ));
        {
            let mut session = session(&mut world);
            session.0.apply_pending(3);
        }
        let rows = must(journal(&mut world, &json!({})));
        assert_eq!(rows["entries"][0]["tick"], json!(3));
        assert_eq!(rows["entries"][0]["wall_unix_ms"], json!(0));
        assert_eq!(rows["entries"][0]["source"], json!("agent"));
        let saved = must(preset_save(
            &mut world,
            &json!({"name": "arcade", "note": "snappier", "only_changed": true}),
        ));
        assert_eq!(saved["kind"], json!("user"));
        let listed = must(presets(&mut world, &Value::Null));
        assert_eq!(listed["presets"][0]["kind"], json!("baseline"));
        let reset = must(reset(&mut world, &json!({})));
        assert_eq!(reset["reset"], json!(1));
        let applied = must(preset_apply(&mut world, &json!({"name": "arcade"})));
        assert_eq!(applied["name"], json!("arcade"));
        let shown = must(get(&mut world, &json!({"id": "weapon.sidearm.speed"})));
        assert_eq!(shown["value"], json!(400.0));
        assert_eq!(shown["live"], json!(400.0));
    }

    #[test]
    fn bad_limit_and_non_object_list() {
        let (mut world, _) = world_with(true);
        let bad_limit = match journal(&mut world, &json!({"limit": 0})) {
            Err(err) => err,
            Ok(value) => panic!("limit {value}"),
        };
        assert_eq!(code_of(&bad_limit), "tune_bad_params");
        let listed = must(list(&mut world, &Value::Bool(true)));
        assert!(listed["dials"].as_array().is_some());
    }

    #[test]
    fn ab_record_rejects_an_unknown_scenario() {
        let (mut world, dir) = world_with(true);
        let missing = match ab_record(&mut world, &json!({"scenario": "nope", "seconds": 1})) {
            Err(err) => err,
            Ok(value) => panic!("ran {value}"),
        };
        assert_eq!(code_of(&missing), "tune_ab_scenario");
        assert!(!dir.join("nope-live.feelrec").exists());
        let bad_seconds = match ab_record(&mut world, &json!({"scenario": "hover-accel", "seconds": 0})) {
            Err(err) => err,
            Ok(value) => panic!("ran {value}"),
        };
        assert_eq!(code_of(&bad_seconds), "tune_bad_params");
    }

    #[test]
    fn ab_record_lists_the_speed_channel() {
        let dir = regia_test_utils::unique_temp_dir("tune-ab");
        let mut world = World::new();
        world.insert_resource(crate::AgentSettings {
            project_dir: Some(dir.clone()),
        });
        let mut set = TuneSet::with_live_edit(true);
        regia_physics::dials::seed(&mut set).expect("seed");
        set.set(
            "hover.max_drive_force",
            TuneValue::F32(12_000.0),
            TuneSource::Agent,
        )
        .expect("set");
        world.insert_resource(TuneSession(set));
        let params = json!({"scenario": "hover-accel", "seconds": 1.0});
        let first = must(ab_record(&mut world, &params));
        let speed = first["channels"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["name"] == "speed"))
            .expect("speed channel");
        assert!(speed["max_abs_err"].as_f64().unwrap_or(0.0) > 0.0);
        assert!(dir.join("hover-accel-shipped.feelrec").is_file());
        assert!(dir.join("hover-accel-live.feelrec").is_file());
        assert!(dir.join("hover-accel-ab.txt").is_file());
        let live_a = std::fs::read(dir.join("hover-accel-live.feelrec")).expect("live");
        let second = must(ab_record(&mut world, &params));
        let live_b = std::fs::read(dir.join("hover-accel-live.feelrec")).expect("live again");
        assert_eq!(live_a, live_b);
        assert_eq!(first["channels"], second["channels"]);
        assert_eq!(first["scenario_seconds"], json!(6.0));
    }

    #[test]
    fn a_dev_script_opens_the_panel_changes_a_dial_and_expect_sees_the_applied_value() {
        let (mut world, _) = world_with(true);
        let session = world.remove_resource::<TuneSession>().expect("session");
        world.insert_resource(regia_ui::LiveDials::new(session.0));
        let closed = answered(crate::dispatch::call_in_process(
            &mut world,
            "tune.panel_state",
            Value::Null,
        ));
        assert_eq!(closed["open"], json!(false));
        assert_eq!(closed["tuned"], json!(false));
        let opened = answered(crate::dispatch::call_in_process(
            &mut world,
            "tune.panel_open",
            json!({ "tab": "GUN" }),
        ));
        assert_eq!(opened["open"], json!(true));
        assert_eq!(opened["tab"], json!("GUN"));
        let queued = answered(crate::dispatch::call_in_process(
            &mut world,
            "tune.set",
            json!({ "id": "weapon.sidearm.speed", "value": 400 }),
        ));
        assert_eq!(queued["pending"], json!(1));
        // The sim commits. The panel and tune.set only queue.
        world.resource::<regia_ui::LiveDials>().lock().apply_pending(1);
        let report = must(crate::playtest::expect(
            &mut world,
            &json!({
                "assertions": [{
                    "name": "speed applied",
                    "condition": {
                        "predicate": "tune.value",
                        "id": "weapon.sidearm.speed",
                        "value": 400
                    }
                }]
            }),
        ));
        assert_eq!(report["pass"], json!(true));
        assert_eq!(report["failed"], json!(0));
        let tuned = answered(crate::dispatch::call_in_process(
            &mut world,
            "tune.panel_state",
            json!({}),
        ));
        assert_eq!(tuned["tuned"], json!(true));
        assert_eq!(tuned["open"], json!(true));
        let closed = answered(crate::dispatch::call_in_process(
            &mut world,
            "tune.panel_close",
            Value::Null,
        ));
        assert_eq!(closed["open"], json!(false));
        let refused = match crate::dispatch::call_in_process(
            &mut world,
            "tune.panel_open",
            json!({ "tab": "NO_SUCH" }),
        ) {
            Some(Err(err)) => err,
            Some(Ok(value)) => panic!("opened {value}"),
            None => panic!("deferred"),
        };
        assert_eq!(code_of(&refused), "tune_bad_params");
        let still = answered(crate::dispatch::call_in_process(
            &mut world,
            "tune.panel_state",
            json!({}),
        ));
        assert_eq!(still["open"], json!(false));
    }

    #[test]
    fn a_game_toggle_opens_the_panel_and_panel_state_follows() {
        let (mut world, _) = world_with(true);
        let session = world.remove_resource::<TuneSession>().expect("session");
        world.insert_resource(regia_ui::LiveDials::new(session.0));
        world.insert_resource(regia_ui::TunePanel::default());
        world.insert_resource(regia_ui::TunePanelConfig::default());
        {
            let config = world.resource::<regia_ui::TunePanelConfig>().clone();
            let mut panel = world.resource::<regia_ui::TunePanel>().clone();
            {
                // `LiveDials::lock` recovers a poisoned mutex and yields the set.
                let mut set = world.resource::<regia_ui::LiveDials>().lock();
                panel.toggle(&mut set, &config);
            }
            world.insert_resource(panel);
        }
        let opened = answered(crate::dispatch::call_in_process(
            &mut world,
            "tune.panel_state",
            json!({}),
        ));
        assert_eq!(opened["open"], json!(true));
        {
            let config = world.resource::<regia_ui::TunePanelConfig>().clone();
            let mut panel = world.resource::<regia_ui::TunePanel>().clone();
            {
                let mut set = world.resource::<regia_ui::LiveDials>().lock();
                panel.toggle(&mut set, &config);
            }
            world.insert_resource(panel);
        }
        let closed = answered(crate::dispatch::call_in_process(
            &mut world,
            "tune.panel_state",
            json!({}),
        ));
        assert_eq!(closed["open"], json!(false));
    }

    #[test]
    fn list_shows_impact_and_ai_pack_ids() {
        let (mut world, _) = world_with(true);
        {
            let mut session = world.resource_mut::<TuneSession>();
            regia_framework::impact_dials::seed(&mut session.0).expect("impact");
            regia_nav::dials::seed(&mut session.0).expect("nav");
            regia_ai::dials::seed(&mut session.0).expect("ai");
            regia_detsim::dials::seed(&mut session.0).expect("detsim");
        }
        let listed = must(list(&mut world, &Value::Null));
        let ids: Vec<&str> = listed["dials"]
            .as_array()
            .expect("dials")
            .iter()
            .filter_map(|dial| dial["id"].as_str())
            .collect();
        for id in [
            "impact.rumble.torque_deadband",
            "impact.shock.energy",
            "ai.nav.radius",
            "ai.steer.weight_desired",
            "ai.sense.sight_radius",
            "ai.cadence.decide_ticks",
        ] {
            assert!(ids.contains(&id), "{id}");
        }
    }

    #[test]
    fn agent_set_moves_impact_nav_and_ai_components_on_next_tick() {
        use regia_ecs::ecs::system::RunSystemOnce as _;

        let mut world = World::new();
        world.insert_resource(SharedTune(Arc::new(std::sync::Mutex::new(
            TuneSet::with_live_edit(true),
        ))));
        let feedback = world
            .spawn(regia_framework::vehicle_feedback::VehicleFeedback::new(
                regia_framework::vehicle_feedback::VehicleFeedbackMap {
                    torque_deadband: 7.5,
                    ..Default::default()
                },
                Some(2),
            ))
            .id();
        let nav_agent = world
            .spawn(regia_nav::NavAgent {
                max_speed: 3.5,
                ..Default::default()
            })
            .id();
        let sense = world
            .spawn(regia_ai::Perception {
                sight_radius: 18.0,
                ..Default::default()
            })
            .id();
        world.insert_resource(regia_ai::PerceptionSettings {
            sight_interval_ticks: 2,
            ..Default::default()
        });

        regia_framework::impact_dials::install(&mut world);
        regia_nav::dials::install(&mut world);
        regia_ai::dials::install(&mut world);

        let before = answered(crate::dispatch::call_in_process(
            &mut world,
            "tune.list",
            json!({}),
        ));
        assert_eq!(before["tuned"], json!(false));

        let queued = answered(crate::dispatch::call_in_process(
            &mut world,
            "tune.set",
            json!({
                "changes": [
                    { "id": "impact.rumble.torque_deadband", "value": 15.0 },
                    { "id": "ai.nav.max_speed", "value": 9.0 },
                    { "id": "ai.sense.sight_radius", "value": 75.0 },
                    { "id": "ai.budget.sight_interval_ticks", "value": 12 }
                ]
            }),
        ));
        assert_eq!(queued["queued"], json!(4));
        assert_eq!(
            world
                .get::<regia_framework::vehicle_feedback::VehicleFeedback>(feedback)
                .expect("feedback")
                .map
                .torque_deadband
                .to_bits(),
            7.5f32.to_bits()
        );
        assert_eq!(
            world
                .get::<regia_nav::NavAgent>(nav_agent)
                .expect("nav")
                .max_speed
                .to_bits(),
            3.5f32.to_bits()
        );

        world
            .run_system_once(regia_framework::impact_dials::apply_impact_dials)
            .expect("impact");
        world
            .run_system_once(regia_nav::dials::apply_nav_dials)
            .expect("nav");
        world
            .run_system_once(regia_ai::dials::apply_ai_dials)
            .expect("ai");

        assert_eq!(
            world
                .get::<regia_framework::vehicle_feedback::VehicleFeedback>(feedback)
                .expect("feedback")
                .map
                .torque_deadband
                .to_bits(),
            15.0f32.to_bits()
        );
        assert_eq!(
            world
                .get::<regia_nav::NavAgent>(nav_agent)
                .expect("nav")
                .max_speed
                .to_bits(),
            9.0f32.to_bits()
        );
        assert_eq!(
            world
                .get::<regia_ai::Perception>(sense)
                .expect("sense")
                .sight_radius
                .to_bits(),
            75.0f32.to_bits()
        );
        assert_eq!(
            world
                .resource::<regia_ai::PerceptionSettings>()
                .sight_interval_ticks,
            12
        );

        let nav_dial = answered(crate::dispatch::call_in_process(
            &mut world,
            "tune.get",
            json!({ "id": "ai.nav.max_speed" }),
        ));
        assert_eq!(nav_dial["live"], json!(9.0));
        assert_eq!(nav_dial["queued"], json!(false));

        let after = answered(crate::dispatch::call_in_process(
            &mut world,
            "tune.list",
            json!({}),
        ));
        assert_eq!(after["tuned"], json!(true));

        let reset = answered(crate::dispatch::call_in_process(
            &mut world,
            "tune.reset",
            json!({ "group": "AI" }),
        ));
        assert_eq!(reset["reset"], json!(3));
        world
            .run_system_once(regia_framework::impact_dials::apply_impact_dials)
            .expect("impact");
        world
            .run_system_once(regia_nav::dials::apply_nav_dials)
            .expect("nav");
        world
            .run_system_once(regia_ai::dials::apply_ai_dials)
            .expect("ai");

        assert_eq!(
            world
                .get::<regia_framework::vehicle_feedback::VehicleFeedback>(feedback)
                .expect("feedback")
                .map
                .torque_deadband
                .to_bits(),
            15.0f32.to_bits()
        );
        assert_eq!(
            world
                .get::<regia_nav::NavAgent>(nav_agent)
                .expect("nav")
                .max_speed
                .to_bits(),
            regia_nav::NavAgent::default().max_speed.to_bits()
        );
        assert_eq!(
            world
                .get::<regia_ai::Perception>(sense)
                .expect("sense")
                .sight_radius
                .to_bits(),
            regia_ai::Perception::default().sight_radius.to_bits()
        );
        assert_eq!(
            world
                .resource::<regia_ai::PerceptionSettings>()
                .sight_interval_ticks,
            regia_ai::PerceptionSettings::default().sight_interval_ticks
        );
    }

    fn answered(result: Option<Result<Value, RpcError>>) -> Value {
        match result {
            Some(Ok(value)) => value,
            Some(Err(err)) => panic!("{err:?}"),
            None => panic!("deferred"),
        }
    }

    /// A link in the project does not take a save, its backup or a recording out of it.
    #[cfg(unix)]
    #[test]
    fn a_link_out_of_the_project_is_never_written_through() {
        let (mut world, dir) = world_with(true);
        let outside = regia_test_utils::unique_temp_dir("tune-agent-outside");
        std::fs::write(outside.join("a.tune.ron"), "keep").expect("victim");
        std::os::unix::fs::symlink(&outside, dir.join("away")).expect("dir link");
        for path in ["away/a.tune.ron", "away/new.tune.ron"] {
            let error = save(&mut world, &json!({ "path": path })).expect_err(path);
            assert_eq!(code_of(&error), "F0002", "{path}");
        }
        assert_eq!(
            std::fs::read(outside.join("a.tune.ron")).expect("victim"),
            b"keep"
        );
        assert_eq!(
            std::fs::read_dir(&outside).expect("dir").count(),
            1,
            "nothing was added"
        );

        // The backup's name is known, a save's temporary name can be guessed: links there are replaced.
        std::os::unix::fs::symlink(outside.join("bak.txt"), dir.join("own.tune.ron.bak")).expect("bak link");
        for n in 0..256 {
            let name = format!(".own.tune.ron.{}.{n}.tmp", std::process::id());
            std::os::unix::fs::symlink(outside.join("tmp.txt"), dir.join(name)).expect("temp link");
        }
        for _ in 0..2 {
            must(save(&mut world, &json!({ "path": "own.tune.ron" })));
        }
        assert!(!outside.join("bak.txt").exists(), "the backup followed a link");
        assert!(!outside.join("tmp.txt").exists(), "the save followed a link");
        assert!(dir.join("own.tune.ron.bak").is_file());

        // The temporary name of a recording is predictable; a link planted there is replaced.
        for n in 0..256 {
            let name = format!(".x-ab.txt.{}.{n}.tmp", std::process::id());
            std::os::unix::fs::symlink(outside.join("made.txt"), dir.join(name)).expect("temp link");
        }
        write_bytes(&dir.join("x-ab.txt"), b"report").expect("writes");
        assert!(
            !outside.join("made.txt").exists(),
            "written through the planted link"
        );
    }
}
