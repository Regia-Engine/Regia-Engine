// SPDX-License-Identifier: MPL-2.0
//! `regia.tune.dial` and `regia.tune.get` (ADR-16389).
//!
//! The table is parsed before the registry lock is taken. The lock is not held across a Lua call.
//! A string's length and the number of labels are checked before anything is copied: a script's
//! string can be megabytes long, and its copy would be outside the mod's memory cap.

use std::sync::{Arc, Mutex};

use mlua::{Lua, LuaString, Table, Value};
use regia_tune::lua_api::{self, LuaDialRequest};
use regia_tune::{
    DialKind, DialScale, DialSpec, MAX_CHOICES, MAX_GROUP_LEN, MAX_ID_LEN, MAX_LABEL_LEN, MAX_NOTE_LEN,
    TuneSet, TuneValue,
};

use crate::host::charge;

/// Instructions one `regia.tune.dial` costs.
const DIAL_COST: u64 = 128;
/// Instructions one `regia.tune.get` costs.
const GET_COST: u64 = 16;
/// Longest `unit`, in bytes ([`DialSpec::validate`]).
const MAX_UNIT_LEN: usize = 16;

/// Adds `regia.tune` with `dial` and `get`.
pub(crate) fn install(lua: &Lua, regia: &Table, tune: Arc<Mutex<TuneSet>>) -> mlua::Result<()> {
    let table = lua.create_table()?;
    let dial_tune = Arc::clone(&tune);
    table.raw_set(
        "dial",
        lua.create_function(move |lua, args: Table| {
            charge(lua, DIAL_COST)?;
            dial_call(&dial_tune, &args)
        })?,
    )?;
    let get_tune = tune;
    table.raw_set(
        "get",
        lua.create_function(move |lua, id: LuaString| {
            charge(lua, GET_COST)?;
            get_call(&get_tune, &id)
        })?,
    )?;
    regia.raw_set("tune", table)?;
    Ok(())
}

fn dial_call(tune: &Arc<Mutex<TuneSet>>, args: &Table) -> mlua::Result<Value> {
    let request = parse_dial(args)?;
    let mut guard = tune.lock().map_err(|_| runtime("tune_locked"))?;
    lua_api::declare(&mut guard, request).map_err(tune_err)?;
    Ok(Value::Nil)
}

fn get_call(tune: &Arc<Mutex<TuneSet>>, id: &LuaString) -> mlua::Result<Value> {
    if id.as_bytes().len() > MAX_ID_LEN {
        return Err(runtime(format!(
            "tune_unknown_id: a dial id is at most {MAX_ID_LEN} bytes"
        )));
    }
    let id = id.to_str()?;
    let guard = tune.lock().map_err(|_| runtime("tune_locked"))?;
    let value = lua_api::get(&guard, &id).map_err(tune_err)?;
    Ok(to_lua(value))
}

fn parse_dial(table: &Table) -> mlua::Result<LuaDialRequest> {
    let id = req_string(table, "id", MAX_ID_LEN)?;
    let group = req_string(table, "group", MAX_GROUP_LEN)?;
    let kind = kind_of(table)?;
    let mut spec = DialSpec::new(id, group, kind);
    if let Some(label) = opt_string(table, "label", MAX_LABEL_LEN)? {
        spec = spec.label(label);
    }
    if let Some(unit) = opt_string(table, "unit", MAX_UNIT_LEN)? {
        spec = spec.unit(unit);
    }
    if let Some(note) = opt_string(table, "note", MAX_NOTE_LEN)? {
        spec = spec.note(note);
    }
    let low = opt_string(table, "hint_low", MAX_LABEL_LEN)?;
    let high = opt_string(table, "hint_high", MAX_LABEL_LEN)?;
    if low.is_some() || high.is_some() {
        spec = spec.hints(low.unwrap_or_default(), high.unwrap_or_default());
    }
    let min = opt_number(table, "min")?;
    let max = opt_number(table, "max")?;
    if min.is_some() || max.is_some() {
        spec = spec.range(min.unwrap_or(0.0), max.unwrap_or(1.0));
    }
    if let Some(step) = opt_number(table, "step")? {
        spec = spec.step(step);
    }
    if let Some(scale) = lua_string(table, "scale")? {
        spec = spec.scale(scale_of(&scale)?);
    }
    if opt_bool(table, "quick")? {
        spec = spec.quick();
    }
    let initial = initial_value(&spec, table)?;
    Ok(LuaDialRequest { spec, initial })
}

fn kind_of(table: &Table) -> mlua::Result<DialKind> {
    let Some(name) = lua_string(table, "kind")?.filter(|name| !name.as_bytes().is_empty()) else {
        return Err(runtime("tune_bad_params: `kind` is required"));
    };
    match &*name.as_bytes() {
        b"f32" => Ok(DialKind::F32),
        b"i32" => Ok(DialKind::I32),
        b"bool" => Ok(DialKind::Bool),
        b"multiplier" => Ok(DialKind::Multiplier),
        b"choice" => Ok(DialKind::Choice {
            labels: choice_labels(table)?,
        }),
        _ => Err(runtime(
            "tune_kind_mismatch: kind must be f32, i32, bool, choice, or multiplier",
        )),
    }
}

fn choice_labels(table: &Table) -> mlua::Result<Vec<String>> {
    let Value::Table(labels) = table.raw_get("labels")? else {
        return Err(runtime("tune_bad_params: choice dials need a labels table"));
    };
    let mut out = Vec::new();
    for label in labels.sequence_values::<LuaString>() {
        if out.len() == MAX_CHOICES {
            return Err(runtime(format!(
                "tune_out_of_range: a choice dial needs 1 to {MAX_CHOICES} labels"
            )));
        }
        out.push(copied(&label?, "choice label", MAX_LABEL_LEN)?);
    }
    if out.is_empty() {
        return Err(runtime("tune_bad_params: choice labels are empty"));
    }
    Ok(out)
}

fn scale_of(name: &LuaString) -> mlua::Result<DialScale> {
    match &*name.as_bytes() {
        b"linear" => Ok(DialScale::Linear),
        b"log" => Ok(DialScale::Log),
        _ => Err(runtime("tune_bad_params: scale must be linear or log")),
    }
}

fn initial_value(spec: &DialSpec, table: &Table) -> mlua::Result<TuneValue> {
    let value: Value = table.raw_get("value")?;
    match (&spec.kind, value) {
        (DialKind::Bool, Value::Boolean(bit)) => Ok(TuneValue::Bool(bit)),
        (DialKind::I32, other) => Ok(TuneValue::I32(whole(&other)?)),
        (DialKind::F32, other) => Ok(TuneValue::F32(finite(&other)?)),
        (DialKind::Multiplier, other) => Ok(TuneValue::Multiplier(finite(&other)?)),
        (DialKind::Choice { .. }, Value::Integer(index)) => choice_index(index),
        (DialKind::Choice { .. }, Value::Number(index)) => choice_index(whole_f64(index)?),
        (DialKind::Choice { labels }, Value::String(label)) => {
            let text = label.to_str()?;
            let Some(index) = labels.iter().position(|item| **item == *text) else {
                return Err(runtime(if text.len() > MAX_LABEL_LEN {
                    format!("tune_out_of_range: a choice label is at most {MAX_LABEL_LEN} bytes")
                } else {
                    format!("tune_out_of_range: no choice labeled {}", &*text)
                }));
            };
            let Some(index) = u32::try_from(index).ok() else {
                return Err(runtime("tune_out_of_range: choice index does not fit"));
            };
            Ok(TuneValue::Choice(index))
        }
        _ => Err(runtime("tune_kind_mismatch: value does not match kind")),
    }
}

fn choice_index(index: i64) -> mlua::Result<TuneValue> {
    let Some(index) = u32::try_from(index).ok() else {
        return Err(runtime("tune_out_of_range: choice index does not fit"));
    };
    Ok(TuneValue::Choice(index))
}

fn whole(value: &Value) -> mlua::Result<i32> {
    let number = match value {
        Value::Integer(integer) => *integer,
        Value::Number(number) => whole_f64(*number)?,
        _ => return Err(runtime("tune_kind_mismatch: i32 value must be a whole number")),
    };
    i32::try_from(number).map_err(|_| runtime("tune_out_of_range: value is outside i32"))
}

fn whole_f64(number: f64) -> mlua::Result<i64> {
    if !number.is_finite() {
        return Err(runtime("tune_out_of_range: value must be finite"));
    }
    let mut trunc = number.trunc();
    if trunc.to_bits() != number.to_bits() {
        return Err(runtime("tune_kind_mismatch: i32 value must be a whole number"));
    }
    if trunc.to_bits() == (-0.0_f64).to_bits() {
        trunc = 0.0;
    }
    let as_i = trunc as i64;
    if (as_i as f64).to_bits() != trunc.to_bits() {
        return Err(runtime("tune_out_of_range: value is outside i32"));
    }
    Ok(as_i)
}

fn finite(value: &Value) -> mlua::Result<f32> {
    let number = match value {
        Value::Integer(integer) => *integer as f64,
        Value::Number(number) => *number,
        _ => return Err(runtime("tune_kind_mismatch: value must be a number")),
    };
    if !number.is_finite() {
        return Err(runtime("tune_out_of_range: value must be finite"));
    }
    Ok(number as f32)
}

fn to_lua(value: TuneValue) -> Value {
    match value {
        TuneValue::Bool(bit) => Value::Boolean(bit),
        TuneValue::I32(number) => Value::Integer(i64::from(number)),
        TuneValue::Choice(index) => Value::Integer(i64::from(index)),
        TuneValue::F32(number) | TuneValue::Multiplier(number) => Value::Number(f64::from(number)),
    }
}

fn req_string(table: &Table, key: &str, max: usize) -> mlua::Result<String> {
    match opt_string(table, key, max)? {
        Some(text) if !text.is_empty() => Ok(text),
        _ => Err(runtime(format!("tune_bad_params: `{key}` is required"))),
    }
}

fn opt_string(table: &Table, key: &str, max: usize) -> mlua::Result<Option<String>> {
    lua_string(table, key)?
        .map(|text| copied(&text, key, max))
        .transpose()
}

/// The string at `key`, not copied yet.
fn lua_string(table: &Table, key: &str) -> mlua::Result<Option<LuaString>> {
    match table.raw_get::<Value>(key)? {
        Value::Nil => Ok(None),
        Value::String(text) => Ok(Some(text)),
        _ => Err(runtime(format!("tune_kind_mismatch: `{key}` must be a string"))),
    }
}

/// A copy of `text`, refused before it is made when `text` is longer than `max` bytes.
fn copied(text: &LuaString, what: &str, max: usize) -> mlua::Result<String> {
    if text.as_bytes().len() > max {
        return Err(runtime(format!("tune_format: {what} is longer than {max} bytes")));
    }
    Ok(text.to_str()?.to_owned())
}

fn opt_number(table: &Table, key: &str) -> mlua::Result<Option<f64>> {
    match table.raw_get::<Value>(key)? {
        Value::Nil => Ok(None),
        Value::Integer(integer) => Ok(Some(integer as f64)),
        Value::Number(number) => Ok(Some(number)),
        _ => Err(runtime(format!("tune_kind_mismatch: `{key}` must be a number"))),
    }
}

fn opt_bool(table: &Table, key: &str) -> mlua::Result<bool> {
    match table.raw_get::<Value>(key)? {
        Value::Nil => Ok(false),
        Value::Boolean(bit) => Ok(bit),
        _ => Err(runtime(format!("tune_kind_mismatch: `{key}` must be a bool"))),
    }
}

fn tune_err(err: regia_tune::TuneError) -> mlua::Error {
    runtime(format!("{}: {}", err.code(), err.message()))
}

fn runtime(message: impl Into<String>) -> mlua::Error {
    mlua::Error::runtime(message.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dial_registers_and_get_reads_the_live_value() {
        let lua = mlua::Lua::new();
        let tune = std::sync::Arc::new(std::sync::Mutex::new(regia_tune::TuneSet::new()));
        let regia = match lua.create_table() {
            Ok(table) => table,
            Err(err) => panic!("{err}"),
        };
        if let Err(err) = install(&lua, &regia, tune) {
            panic!("{err}");
        }
        if let Err(err) = lua.globals().set("regia", regia) {
            panic!("{err}");
        }
        let script = r#"
            regia.tune.dial({
                id = "weapon.sidearm.speed",
                group = "GUN",
                kind = "f32",
                value = 100,
                min = 50,
                max = 1500,
                step = 10,
                unit = "m/s"
            })
            return regia.tune.get("weapon.sidearm.speed")
        "#;
        let value: f64 = match lua.load(script).eval() {
            Ok(value) => value,
            Err(err) => panic!("{err}"),
        };
        assert_eq!(value.to_bits(), 100.0_f64.to_bits());
    }
}
