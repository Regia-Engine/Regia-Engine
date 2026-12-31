// SPDX-License-Identifier: MPL-2.0
//! Runtime-safe agent methods for project-wide shared material values (MAT-07, ADR-14897):
//! `render.shared_value_get`, `render.shared_value_set`, and `render.shared_value_reset`.

use regia_app::prelude::*;
use regia_matgraph::{ParamValue, SharedMaterialValues, SharedValueError};
use regia_render::RuntimeRenderer;
use serde_json::{Value, json};

use crate::protocol::{INVALID_PARAMS, NOT_FOUND, RpcError};

fn map_error(err: SharedValueError) -> RpcError {
    match err {
        SharedValueError::UnknownSet(set) => RpcError::new(
            NOT_FOUND,
            "shared_value_unknown_set",
            format!("unknown shared material value set `{set}`"),
            "call render.shared_value_get {} to list registered sets",
        ),
        SharedValueError::UnknownEntry { set, entry } => RpcError::new(
            NOT_FOUND,
            "shared_value_unknown_entry",
            format!("unknown shared material value `{entry}` in set `{set}`"),
            "call render.shared_value_get { set } to list entries in this set",
        ),
        SharedValueError::UnknownEntryId(id) => RpcError::new(
            NOT_FOUND,
            "shared_value_unknown_entry",
            format!(
                "unknown shared material value entry id ({}, slot {})",
                id.set.0, id.slot
            ),
            "call render.shared_value_get { set } to inspect available entries",
        ),
        SharedValueError::TypeMismatch {
            set,
            entry,
            expected,
            got,
        } => RpcError::new(
            INVALID_PARAMS,
            "shared_value_type_mismatch",
            format!("shared value `{set}.{entry}` expects {expected:?}, got {got:?}"),
            "pass a value whose component count matches the entry's declared type",
        ),
        SharedValueError::NonFinite { set, entry } => RpcError::new(
            INVALID_PARAMS,
            "shared_value_non_finite",
            format!("shared value `{set}.{entry}` must contain finite numbers"),
            "replace NaN or infinite components with finite f32 values",
        ),
        SharedValueError::InvalidSet(msg) => RpcError::invalid_params(msg),
        SharedValueError::TableFull(err) => RpcError::invalid_params(err.to_string()),
    }
}

/// Parses a JSON value into [`ParamValue`]: accepts either tagged serde form
/// (`{"Float": 0.5}`, `{"Color": [0.0, 1.0, 0.0]}`, `{"Vec4": [...]}`) or plain numbers/arrays
/// (`0.5`, `[r, g, b]`, `[x, y, z, w]`).
pub(crate) fn parse_param_value(raw: &Value) -> Result<ParamValue, RpcError> {
    if let Some(n) = raw.as_f64() {
        return Ok(ParamValue::Float(n as f32));
    }
    if let Some(arr) = raw.as_array() {
        let mut nums = Vec::with_capacity(arr.len());
        for item in arr {
            let Some(n) = item.as_f64() else {
                return Err(RpcError::invalid_params("`value` array elements must be numbers"));
            };
            nums.push(n as f32);
        }
        return match nums.as_slice() {
            [a, b] => Ok(ParamValue::Vec2([*a, *b])),
            [a, b, c] => Ok(ParamValue::Vec3([*a, *b, *c])),
            [a, b, c, d] => Ok(ParamValue::Vec4([*a, *b, *c, *d])),
            _ => Err(RpcError::invalid_params(
                "`value` array must have 2, 3, or 4 numeric components",
            )),
        };
    }
    serde_json::from_value::<ParamValue>(raw.clone()).map_err(|_| {
        RpcError::invalid_params(
            "`value` must be a number, a 2/3/4-element float array, or a tagged ParamValue object",
        )
    })
}

fn value_json(v: ParamValue) -> Value {
    serde_json::to_value(v).unwrap_or(Value::Null)
}

fn required_str<'a>(params: &'a Value, key: &str) -> Result<&'a str, RpcError> {
    crate::params::opt_str(params, key)?
        .filter(|s| !s.is_empty())
        .ok_or_else(|| RpcError::invalid_params(format!("`{key}` (non-empty string) is required")))
}

fn sync_if_renderer(world: &mut World) {
    if world.contains_resource::<RuntimeRenderer>() && world.contains_resource::<SharedMaterialValues>() {
        world.resource_scope(|world, mut shared: Mut<SharedMaterialValues>| {
            if let Some(mut renderer) = world.get_resource_mut::<RuntimeRenderer>() {
                let _ = shared.sync_to_renderer(&mut renderer.0);
            }
        });
    }
}

/// `render.shared_value_get { set?, entry? }`: lists registered shared material value sets,
/// entries in one set, or one entry's current value and override state.
pub fn get(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let upload_count = world
        .get_resource::<RuntimeRenderer>()
        .map_or(0, |r| r.0.shared_param_upload_count());
    let set_opt = crate::params::opt_str(params, "set")?;
    let entry_opt = crate::params::opt_str(params, "entry")?;
    let Some(shared) = world.get_resource::<SharedMaterialValues>() else {
        if let Some(set) = set_opt {
            return Err(map_error(SharedValueError::UnknownSet(set.to_string())));
        }
        return Ok(json!({ "sets": [], "upload_count": upload_count }));
    };

    let Some(set) = set_opt else {
        if entry_opt.is_some() {
            return Err(RpcError::invalid_params(
                "`set` is required when `entry` is provided",
            ));
        }
        let sets: Vec<Value> = shared
            .list_sets()
            .into_iter()
            .map(|s| {
                json!({
                    "id": s.id.0,
                    "key": s.key,
                    "name": s.name,
                    "scope": s.scope.as_str(),
                    "entry_count": s.entry_count,
                    "revision": s.revision,
                })
            })
            .collect();
        return Ok(json!({ "sets": sets, "upload_count": upload_count }));
    };

    let scope = shared
        .scope(set)
        .ok_or_else(|| map_error(SharedValueError::UnknownSet(set.to_string())))?;
    let entries = shared.entries(set).map_err(map_error)?;

    if let Some(entry) = entry_opt {
        let snap = entries.into_iter().find(|e| e.name == entry).ok_or_else(|| {
            map_error(SharedValueError::UnknownEntry {
                set: set.to_string(),
                entry: entry.to_string(),
            })
        })?;
        return Ok(json!({
            "set": set,
            "entry": snap.name,
            "slot": snap.slot,
            "value": value_json(snap.value),
            "default": value_json(snap.default_value),
            "overridden": snap.overridden,
            "scope": scope.as_str(),
            "upload_count": upload_count,
        }));
    }

    let entries_json: Vec<Value> = entries
        .into_iter()
        .map(|snap| {
            json!({
                "name": snap.name,
                "slot": snap.slot,
                "value": value_json(snap.value),
                "default": value_json(snap.default_value),
                "overridden": snap.overridden,
                "category": snap.category,
                "tooltip": snap.tooltip,
                "range": snap.range.map(|r| json!({ "min": r.min, "max": r.max, "step": r.step })),
            })
        })
        .collect();
    Ok(json!({
        "set": set,
        "scope": scope.as_str(),
        "entries": entries_json,
        "upload_count": upload_count,
    }))
}

/// `render.shared_value_set { set, entry, value }`: sets a runtime shared material value entry.
pub fn set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let set = required_str(params, "set")?;
    let entry = required_str(params, "entry")?;
    let raw_value = params
        .get("value")
        .ok_or_else(|| RpcError::invalid_params("`value` is required"))?;
    let value = parse_param_value(raw_value)?;

    let (before, after) = {
        let Some(mut shared) = world.get_resource_mut::<SharedMaterialValues>() else {
            return Err(map_error(SharedValueError::UnknownSet(set.to_string())));
        };
        let before = shared.get(set, entry).map_err(map_error)?;
        shared.set(set, entry, value).map_err(map_error)?;
        let after = shared.get(set, entry).map_err(map_error)?;
        (before, after)
    };

    sync_if_renderer(world);
    Ok(json!({
        "set": set,
        "entry": entry,
        "before": value_json(before),
        "after": value_json(after),
    }))
}

/// `render.shared_value_reset { set }`: resets all runtime overrides in `set` back to asset defaults.
pub fn reset(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let set = required_str(params, "set")?;
    let count = {
        let Some(mut shared) = world.get_resource_mut::<SharedMaterialValues>() else {
            return Err(map_error(SharedValueError::UnknownSet(set.to_string())));
        };
        shared.reset_set(set).map_err(map_error)?;
        shared.entries(set).map_err(map_error)?.len()
    };

    sync_if_renderer(world);
    Ok(json!({
        "set": set,
        "reset": true,
        "entry_count": count,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_matgraph::{MaterialParamSet, SharedParamDecl, SharedParamScope};

    fn test_world() -> World {
        let mut world = World::new();
        let mut shared = SharedMaterialValues::new();
        let mut set = MaterialParamSet::new("weather");
        set.params
            .push(SharedParamDecl::new("wetness", ParamValue::Float(0.2)));
        set.params
            .push(SharedParamDecl::new("tint", ParamValue::Color([1.0, 0.0, 0.0])));
        shared
            .register_set("weather", set, SharedParamScope::Project)
            .expect("register");
        world.insert_resource(shared);
        world
    }

    #[test]
    fn shared_value_get_set_reset_and_error_codes() {
        let mut world = test_world();

        let listed = get(&mut world, &json!({})).expect("list");
        assert_eq!(listed["sets"].as_array().expect("sets").len(), 1);

        let updated = set(
            &mut world,
            &json!({ "set": "weather", "entry": "tint", "value": [0.0, 1.0, 0.0] }),
        )
        .expect("set tint");
        assert_eq!(updated["after"], json!({ "Color": [0.0, 1.0, 0.0] }));

        let one = get(&mut world, &json!({ "set": "weather", "entry": "tint" })).expect("get one");
        assert_eq!(one["overridden"], true);
        assert_eq!(one["value"], json!({ "Color": [0.0, 1.0, 0.0] }));

        let bad_entry = set(
            &mut world,
            &json!({ "set": "weather", "entry": "nope", "value": 1.0 }),
        )
        .expect_err("unknown entry");
        assert_eq!(
            bad_entry.data.as_ref().and_then(|d| d["code"].as_str()),
            Some("shared_value_unknown_entry")
        );

        let bad_type = set(
            &mut world,
            &json!({ "set": "weather", "entry": "tint", "value": 1.0 }),
        )
        .expect_err("type mismatch");
        assert_eq!(
            bad_type.data.as_ref().and_then(|d| d["code"].as_str()),
            Some("shared_value_type_mismatch")
        );

        let rst = reset(&mut world, &json!({ "set": "weather" })).expect("reset");
        assert_eq!(rst["reset"], true);

        let after_reset =
            get(&mut world, &json!({ "set": "weather", "entry": "tint" })).expect("get after reset");
        assert_eq!(after_reset["overridden"], false);
        assert_eq!(after_reset["value"], json!({ "Color": [1.0, 0.0, 0.0] }));
    }
}
