// SPDX-License-Identifier: MPL-2.0
//! Batch calls (ADR-16075): one call from the script reads or writes many entities. The vectors cross
//! as plain numbers in one array, so a unit costs a few table slots instead of a host call and a
//! vector object.

use mlua::{Lua, Table, Value};
use regia_core::math::Vec3;

use super::query::Uncapped;
use super::{
    BATCH_ENTITY_COST, Budget, MAX_BATCH_ENTITIES, ModWorld, WorldOp, decl_prop, require_decl, world_call,
};
use crate::error::{HostError, LuaErrorCode};
use crate::value::{ScriptValue, component_arg, entity_arg, lua_type};

/// Most bytes one `regia.set_props` call copies out of its values table. The copies wait on the
/// Rust heap, outside the mod's memory cap, until every value is checked.
const MAX_SET_PROPS_BYTES: u64 = 8 * 1024 * 1024;
/// Bytes of a copied property value one budget instruction pays for.
const PROP_BYTES_PER_INSTRUCTION: u64 = 64;

/// Charges for `bytes` of property values copied out of the script.
pub(super) fn charge_copy(budget: &Budget, bytes: u64) -> mlua::Result<()> {
    budget.charge(bytes / PROP_BYTES_PER_INSTRUCTION)
}

fn bad(message: impl Into<String>) -> mlua::Error {
    HostError::lua(LuaErrorCode::BadValue, message.into())
}

fn table_arg<'a>(value: &'a Value, what: &str) -> mlua::Result<&'a Table> {
    match value {
        Value::Table(table) => Ok(table),
        other => Err(bad(format!("{what} must be a table, got {}", lua_type(other)))),
    }
}

/// The entities of array `list`, charged before they are read.
fn entities(budget: &Budget, list: &Value) -> mlua::Result<Vec<u64>> {
    let list = table_arg(list, "the entities")?;
    let count = list.raw_len();
    if count > MAX_BATCH_ENTITIES {
        return Err(bad(format!(
            "a batch call takes at most {MAX_BATCH_ENTITIES} entities, got {count}"
        )));
    }
    budget.charge(count as u64 * BATCH_ENTITY_COST)?;
    (1..=count)
        .map(|i| entity_arg(&list.raw_get::<Value>(i)?))
        .collect()
}

fn count_value(count: usize) -> Value {
    Value::Number(count as f64)
}

/// Writes x, y, z of entity `i` into `out[3i - 2 .. 3i]`, `nil` for an entity without a position.
/// The numbers are stored with the memory cap lifted ([`Uncapped`]): at most
/// [`MAX_BATCH_ENTITIES`] entities, so a warm call stores them without allocating.
pub(super) fn positions(
    lua: &Lua,
    world: &mut dyn ModWorld,
    budget: &Budget,
    list: &Value,
    out: &Value,
) -> mlua::Result<Value> {
    let out = table_arg(out, "the output")?;
    let mut found = 0;
    let entities = entities(budget, list)?;
    let uncapped = Uncapped::lift(lua);
    for (i, entity) in entities.into_iter().enumerate() {
        let at = i * 3;
        if let Some(p) = world.position(entity) {
            found += 1;
            out.raw_set(at + 1, p.x)?;
            out.raw_set(at + 2, p.y)?;
            out.raw_set(at + 3, p.z)?;
        } else {
            for axis in 1..=3 {
                out.raw_set(at + axis, Value::Nil)?;
            }
        }
    }
    uncapped.restore()?;
    Ok(count_value(found))
}

/// Moves entity `i` to `xyz[3i - 2 .. 3i]`; an entity whose x is `nil` stays. Nothing moves when any
/// position is refused.
pub(super) fn set_positions(
    world: &mut dyn ModWorld,
    budget: &Budget,
    list: &Value,
    xyz: &Value,
) -> mlua::Result<Value> {
    let xyz = table_arg(xyz, "the positions")?;
    let mut moves = Vec::new();
    for (i, entity) in entities(budget, list)?.into_iter().enumerate() {
        let at = i * 3;
        let Some(x) = xyz.raw_get::<Option<f32>>(at + 1)? else {
            continue;
        };
        let p = Vec3::new(x, xyz.raw_get(at + 2)?, xyz.raw_get(at + 3)?);
        if !p.is_finite() {
            return Err(bad("positions must be finite"));
        }
        moves.push((entity, p));
    }
    let moved = moves
        .into_iter()
        .filter(|(entity, p)| world.set_position(*entity, *p))
        .count();
    Ok(count_value(moved))
}

/// `args` is `{ component, key, values }`.
fn prop_args(lua: &Lua, args: &Value) -> mlua::Result<(String, String, Table)> {
    let args = table_arg(args, "the arguments")?;
    let decl = component_arg(&args.raw_get::<Value>(1)?)?;
    require_decl(lua, &decl)?;
    let key = component_arg(&args.raw_get::<Value>(2)?)?;
    let values = table_arg(&args.raw_get::<Value>(3)?, "the values")?.clone();
    Ok((decl, key, values))
}

/// Writes property `key` of entity `i`'s component into `values[i]`, `nil` for an entity without it.
pub(super) fn get_props(
    lua: &Lua,
    world: &mut dyn ModWorld,
    budget: &Budget,
    list: &Value,
    args: &Value,
) -> mlua::Result<Value> {
    let (decl, key, out) = prop_args(lua, args)?;
    // An unknown key is a mistake in the script, as it is for `set_prop`.
    decl_prop(lua, &decl, &key)?;
    let mut found = 0;
    for (i, entity) in entities(budget, list)?.into_iter().enumerate() {
        let value = world.component_prop(entity, &decl, &key);
        found += usize::from(value.is_some());
        let value = match value {
            Some(value) => value.to_lua(lua)?,
            None => Value::Nil,
        };
        out.raw_set(i + 1, value)?;
    }
    Ok(count_value(found))
}

/// Sets property `key` of entity `i`'s component to `values[i]`; a `nil` value leaves it. Nothing is
/// set when any value is refused.
pub(super) fn set_props(
    lua: &Lua,
    world: &mut dyn ModWorld,
    budget: &Budget,
    list: &Value,
    args: &Value,
) -> mlua::Result<Value> {
    let (decl, key, values) = prop_args(lua, args)?;
    let prop = decl_prop(lua, &decl, &key)?;
    let mut edits = Vec::new();
    let mut bytes = 0u64;
    for (i, entity) in entities(budget, list)?.into_iter().enumerate() {
        let value = values.raw_get::<Value>(i + 1)?;
        if matches!(value, Value::Nil) {
            continue;
        }
        let value = ScriptValue::from_lua(&value)?;
        let weight = value.weight();
        charge_copy(budget, weight)?;
        bytes = bytes.saturating_add(weight);
        if bytes > MAX_SET_PROPS_BYTES {
            return Err(bad(format!(
                "regia.set_props takes at most {MAX_SET_PROPS_BYTES} bytes of values per call: set fewer \
                 entities per call"
            )));
        }
        edits.push((entity, prop.coerce(value).map_err(bad)?));
    }
    let mut set = 0;
    for (entity, value) in edits {
        set += usize::from(world.set_component_prop(entity, &decl, &key, value));
    }
    Ok(count_value(set))
}

/// Adds the batch functions to the `regia` table.
pub(super) fn install(lua: &Lua, regia: &Table) -> mlua::Result<()> {
    regia.raw_set(
        "positions",
        lua.create_function(|lua, (list, out): (Value, Option<Table>)| {
            super::note_deprecated(lua, super::Deprecated::Positions);
            let out = out.map_or_else(|| lua.create_table(), Ok)?;
            let found = world_call(lua, WorldOp::Positions, list, Value::Table(out.clone()))?;
            Ok((out, found))
        })?,
    )?;
    regia.raw_set(
        "set_positions",
        lua.create_function(|lua, (list, xyz): (Value, Value)| {
            world_call(lua, WorldOp::SetPositions, list, xyz)
        })?,
    )?;
    regia.raw_set(
        "get_props",
        lua.create_function(
            |lua, (list, component, key, out): (Value, Value, Value, Option<Table>)| {
                let out = out.map_or_else(|| lua.create_table(), Ok)?;
                let args = lua.create_sequence_from([component, key, Value::Table(out.clone())])?;
                let found = world_call(lua, WorldOp::GetPropsOf, list, Value::Table(args))?;
                Ok((out, found))
            },
        )?,
    )?;
    regia.raw_set(
        "set_props",
        lua.create_function(
            |lua, (list, component, key, values): (Value, Value, Value, Value)| {
                let args = lua.create_sequence_from([component, key, values])?;
                world_call(lua, WorldOp::SetPropsOf, list, Value::Table(args))
            },
        )?,
    )
}
