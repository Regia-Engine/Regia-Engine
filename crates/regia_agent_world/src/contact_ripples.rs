// SPDX-License-Identifier: MPL-2.0
//! Contact ripples on the agent protocol (ADR-16548, `book/agents/water.md`).
//!
//! `water.put_ripple` adds one render-only sprite. `water.ripples` reports how many are live.
//! The sprites are not read by buoyancy.
//!
//! Error code: `water_ripple_bad_params`.

use regia_app::prelude::*;
use regia_terrain::water_body::{ContactRippleField, RippleParamError};
use serde_json::{Value, json};

use crate::protocol::{INVALID_PARAMS, RpcError};

const GUIDE: &str = "see book/agents/water.md";

fn bad_params(field: &str, message: impl Into<String>) -> RpcError {
    let code = "water_ripple_bad_params";
    let msg = message.into();
    let mut err = RpcError::new(INVALID_PARAMS, code, format!("[{code}] {msg}"), GUIDE);
    if let Some(Value::Object(data)) = err.data.as_mut() {
        data.insert("reason".into(), Value::String(code.into()));
        data.insert("field".into(), Value::String(field.into()));
    }
    err
}

fn require_f32(params: &Value, name: &str) -> Result<f32, RpcError> {
    let Some(value) = params.get(name) else {
        return Err(bad_params(name, format!("`{name}` is required")));
    };
    let number = value
        .as_f64()
        .ok_or_else(|| bad_params(name, format!("`{name}` must be a number")))?;
    let finite = number as f32;
    if !finite.is_finite() {
        return Err(bad_params(name, format!("`{name}` must be finite")));
    }
    Ok(finite)
}

fn require_vec3(params: &Value, name: &str) -> Result<[f32; 3], RpcError> {
    let Some(value) = params.get(name) else {
        return Err(bad_params(name, format!("`{name}` is required")));
    };
    let Some(items) = value.as_array() else {
        return Err(bad_params(
            name,
            format!("`{name}` must be an array of 3 numbers"),
        ));
    };
    if items.len() != 3 {
        return Err(bad_params(
            name,
            format!("`{name}` must be an array of 3 numbers"),
        ));
    }
    let mut out = [0.0; 3];
    for (index, item) in items.iter().enumerate() {
        let number = item
            .as_f64()
            .ok_or_else(|| bad_params(name, format!("`{name}` must be an array of 3 numbers")))?;
        let finite = number as f32;
        if !finite.is_finite() {
            return Err(bad_params(name, format!("`{name}` must be finite")));
        }
        out[index] = finite;
    }
    Ok(out)
}

fn field_name(error: RippleParamError) -> &'static str {
    match error {
        RippleParamError::NonFinite => "pos",
        RippleParamError::Size => "size",
        RippleParamError::Strength => "strength",
    }
}

/// `water.put_ripple { pos, size, strength }`: one render-only sprite.
#[doc(hidden)]
pub fn put_ripple(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let pos = require_vec3(params, "pos")?;
    let size = require_f32(params, "size")?;
    let strength = require_f32(params, "strength")?;
    world.init_resource::<ContactRippleField>();
    let mut field = world.resource_mut::<ContactRippleField>();
    match field.put(pos, size, strength) {
        Ok(serial) => Ok(json!({
            "serial": serial,
            "live": field.len(),
            "dropped": field.dropped(),
            "capacity": field.capacity(),
        })),
        Err(error) => Err(bad_params(
            field_name(error),
            match error {
                RippleParamError::NonFinite => "pos, size and strength must be finite",
                RippleParamError::Size => "size must be greater than 0",
                RippleParamError::Strength => "strength must be greater than 0",
            },
        )),
    }
}

/// `water.ripples`: live sprites, how many were dropped, and the capacity.
///
/// A world with no field answers zeros and the capacity.
#[doc(hidden)]
pub fn ripples(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    let (live, dropped, capacity) = world
        .get_resource::<ContactRippleField>()
        .map_or((0, 0, ContactRippleField::default().capacity()), |field| {
            (field.len(), field.dropped(), field.capacity())
        });
    Ok(json!({
        "count": live,
        "live": live,
        "dropped": dropped,
        "capacity": capacity,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn put_ripple_appears_and_a_bad_size_is_refused() {
        let mut world = World::new();
        let empty = ripples(&mut world, &json!({})).expect("empty");
        assert_eq!(empty["live"].as_u64(), Some(0));
        assert_eq!(empty["capacity"].as_u64(), Some(64));
        let put = put_ripple(
            &mut world,
            &json!({"pos": [1.0, 0.0, 2.0], "size": 0.8, "strength": 0.4}),
        )
        .expect("sprite");
        assert_eq!(put["serial"].as_u64(), Some(1));
        assert_eq!(put["live"].as_u64(), Some(1));
        let listed = ripples(&mut world, &json!({})).expect("one");
        assert_eq!(listed["count"].as_u64(), Some(1));
        let err = put_ripple(
            &mut world,
            &json!({"pos": [0.0, 0.0, 0.0], "size": 0.0, "strength": 1.0}),
        )
        .expect_err("size");
        let code = err
            .data
            .as_ref()
            .and_then(|data| data.get("code"))
            .and_then(Value::as_str);
        assert_eq!(code, Some("water_ripple_bad_params"));
        assert_eq!(
            err.data
                .as_ref()
                .and_then(|data| data.get("field"))
                .and_then(Value::as_str),
            Some("size")
        );
        let still = ripples(&mut world, &json!({})).expect("kept");
        assert_eq!(still["live"].as_u64(), Some(1));
    }

    #[test]
    fn a_missing_position_names_the_field() {
        let mut world = World::new();
        let err = put_ripple(&mut world, &json!({"size": 1.0, "strength": 1.0})).expect_err("pos");
        assert_eq!(
            err.data
                .as_ref()
                .and_then(|data| data.get("code"))
                .and_then(Value::as_str),
            Some("water_ripple_bad_params")
        );
        assert_eq!(
            err.data
                .as_ref()
                .and_then(|data| data.get("field"))
                .and_then(Value::as_str),
            Some("pos")
        );
    }
}
