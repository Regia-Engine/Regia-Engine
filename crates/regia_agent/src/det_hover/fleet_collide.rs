// SPDX-License-Identifier: MPL-2.0
//! `detsim.hover_fleet_collide`: a [`HoverFleet`] of up to [`MAX_FLEET_HULLS`] hulls stepped with the
//! hull contact pass ([`HoverFleet::resolve_contacts`], ADR-10747), stateless.
//!
//! Errors: `hover_bad_params` (`data.field`, `data.reason`: `unknown_field`, `wrong_type`, a
//! [`regia_detsim::hover::HoverParamsErrorKind`] code, `bad_config`, `bad_collider`, `too_many`,
//! `bad_obstacle`), `hover_bad_input` (a position, yaw or input that is not finite numbers of the right
//! shape) and `hover_steps_limit` (`steps` outside 1 to [`MAX_FLEET_STEPS`]).

use regia_detsim::ground_vehicle::dynamic::StaticBox;
use regia_detsim::hover::host::{
    FlatFloor, FleetHull, FleetInput, HoverBody, HoverFleet, HullCollider, HullContact, HullContactConfig,
    HullContactOther, HullContactSetup,
};
use regia_detsim::hover::{ClimbTuning, HoverLimits, HoverParams, WorldPhysics};
use regia_detsim::tick::tick_dt;
use serde_json::{Value, json};

use super::{bad_input, bad_params, f32_of, object, overlay};
use crate::protocol::{INVALID_PARAMS, RpcError};

/// Most hulls in one call.
pub(crate) const MAX_FLEET_HULLS: usize = 32;
/// Most hull types in one call.
const MAX_HULL_TYPES: usize = 8;
/// Most obstacles in one call.
const MAX_OBSTACLES: usize = 64;
/// Most ticks one call steps.
pub(crate) const MAX_FLEET_STEPS: u64 = 10_000;
/// Most contacts listed in an answer (the count covers all of them).
const MAX_LISTED_CONTACTS: usize = 256;

fn steps_limit(v: &Value) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        "hover_steps_limit",
        format!("[hover_steps_limit] `steps` = {v} is not a whole number from 1 to {MAX_FLEET_STEPS}"),
        "split a longer run into calls; see book/agents/det-penetration-hull-contact.md",
    )
}

fn array<'a>(params: &'a Value, key: &str, max: usize) -> Result<&'a [Value], RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(&[]),
        Some(Value::Array(items)) if items.len() <= max => Ok(items),
        Some(Value::Array(_)) => Err(bad_params(
            key,
            "too_many",
            format!("`{key}` holds more than {max} entries"),
        )),
        Some(_) => Err(bad_params(key, "wrong_type", format!("`{key}` must be an array"))),
    }
}

fn number(
    map: &serde_json::Map<String, Value>,
    key: &str,
    what: &str,
    default: f32,
) -> Result<f32, RpcError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => f32_of(v, what),
    }
}

fn floats<const N: usize>(value: Option<&Value>, what: &str) -> Result<Option<[f32; N]>, RpcError> {
    let Some(value) = value.filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let items = value
        .as_array()
        .filter(|a| a.len() == N)
        .ok_or_else(|| bad_input(format!("`{what}` must be an array of {N} numbers")))?;
    let mut out = [0.0_f32; N];
    for (slot, item) in out.iter_mut().zip(items) {
        *slot = f32_of(item, what)?;
    }
    Ok(Some(out))
}

/// The hull types: `[{ half_length, half_width, half_height_m, mass_kg, params }]`, each over the
/// default hull (2 m x 1 m half footprint, [`HullCollider::DEFAULT`], [`HoverParams::DEFAULT_HULL`]).
fn hull_types(params: &Value) -> Result<(Vec<FleetHull>, Vec<HullCollider>), RpcError> {
    let entries = array(params, "hull_types", MAX_HULL_TYPES)?;
    let mut hulls = Vec::new();
    let mut colliders = Vec::new();
    for entry in entries {
        let map = entry
            .as_object()
            .ok_or_else(|| bad_params("hull_types", "wrong_type", "a hull type is an object"))?;
        let hp: HoverParams = overlay(
            &HoverParams::DEFAULT_HULL,
            object(entry, "params")?,
            "hull_types.params",
            true,
        )?;
        hp.validate().map_err(|e| {
            bad_params(
                &format!("hull_types.params.{}", e.field),
                e.kind.code(),
                e.to_string(),
            )
        })?;
        let half_length = number(map, "half_length", "hull_types.half_length", 2.0)?;
        let half_width = number(map, "half_width", "hull_types.half_width", 1.0)?;
        for (field, v) in [("half_length", half_length), ("half_width", half_width)] {
            if !(v > 0.0 && v <= 1.0e4) {
                return Err(bad_params(
                    &format!("hull_types.{field}"),
                    "out_of_range",
                    format!("`{field}` = {v} must be above 0 and at most 10000"),
                ));
            }
        }
        hulls.push(FleetHull::new(hp, half_length, half_width));
        colliders.push(HullCollider {
            half_height_m: number(
                map,
                "half_height_m",
                "hull_types.half_height_m",
                HullCollider::DEFAULT.half_height_m,
            )?,
            mass_kg: number(
                map,
                "mass_kg",
                "hull_types.mass_kg",
                HullCollider::DEFAULT.mass_kg,
            )?,
        });
    }
    if hulls.is_empty() {
        hulls.push(FleetHull::new(HoverParams::DEFAULT_HULL, 2.0, 1.0));
        colliders.push(HullCollider::DEFAULT);
    }
    Ok((hulls, colliders))
}

fn contact_config(params: &Value) -> Result<Option<HullContactConfig>, RpcError> {
    match params.get("contact") {
        None | Some(Value::Null) => Ok(Some(HullContactConfig::DEFAULT)),
        Some(Value::Bool(false)) => Ok(None),
        Some(Value::Bool(true)) => Ok(Some(HullContactConfig::DEFAULT)),
        Some(Value::Object(map)) => {
            let d = HullContactConfig::DEFAULT;
            let iterations = match map.get("iterations") {
                None | Some(Value::Null) => d.iterations,
                Some(v) => v.as_u64().and_then(|n| u32::try_from(n).ok()).ok_or_else(|| {
                    bad_params(
                        "contact.iterations",
                        "wrong_type",
                        "`contact.iterations` must be a whole number",
                    )
                })?,
            };
            Ok(Some(HullContactConfig {
                iterations,
                restitution: number(map, "restitution", "contact.restitution", d.restitution)?,
                friction: number(map, "friction", "contact.friction", d.friction)?,
                push_fraction: number(map, "push_fraction", "contact.push_fraction", d.push_fraction)?,
            }))
        }
        Some(_) => Err(bad_params(
            "contact",
            "wrong_type",
            "`contact` is an object, true or false",
        )),
    }
}

fn obstacles(params: &Value) -> Result<Vec<StaticBox>, RpcError> {
    let mut out = Vec::new();
    for entry in array(params, "obstacles", MAX_OBSTACLES)? {
        let map = entry
            .as_object()
            .ok_or_else(|| bad_params("obstacles", "wrong_type", "an obstacle is an object"))?;
        let center = floats::<2>(map.get("center"), "obstacles.center")?.unwrap_or([0.0; 2]);
        let b = StaticBox {
            center,
            yaw: number(map, "yaw", "obstacles.yaw", 0.0)?,
            half_length_m: number(map, "half_length_m", "obstacles.half_length_m", 1.0)?,
            half_width_m: number(map, "half_width_m", "obstacles.half_width_m", 1.0)?,
            y_min: number(map, "y_min", "obstacles.y_min", -1.0)?,
            y_max: number(map, "y_max", "obstacles.y_max", 5.0)?,
        };
        b.validate()
            .map_err(|e| bad_params(e.field, "bad_obstacle", e.to_string()))?;
        out.push(b);
    }
    Ok(out)
}

fn contact_json(c: &HullContact, tick: u64) -> Value {
    let other = match c.other {
        HullContactOther::Hull(slot) => json!({ "hull": slot }),
        HullContactOther::Obstacle(index) => json!({ "obstacle": index }),
    };
    json!({
        "tick": tick,
        "pass": c.pass,
        "hull": c.hull,
        "other": other,
        "depth": c.depth,
        "normal": c.normal,
        "point": c.point,
        "impulse": c.impulse,
        "closing_m_s": c.closing_m_s,
    })
}

/// FNV-1a over the bits of every hull's position, velocity, yaw and yaw rate, in slot order.
fn fleet_digest(fleet: &HoverFleet) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for body in fleet.bodies() {
        let s = &body.state;
        let turn = [s.yaw, s.yaw_rate];
        let words = body.pos.iter().chain(s.velocity.iter()).chain(turn.iter());
        for w in words {
            for b in w.to_bits().to_le_bytes() {
                h ^= u64::from(b);
                h = h.wrapping_mul(0x0000_0100_0000_01b3);
            }
        }
    }
    format!("{h:016x}")
}

/// `detsim.hover_fleet_collide`: step a fleet of hover hulls on a flat floor with the hull contact
/// pass (or without it, `contact: false`) and answer the final hulls, the contacts and the deepest
/// overlap left after any tick.
pub(crate) fn hover_fleet_collide(params: &Value) -> Result<Value, RpcError> {
    hover_fleet_collide_inner(params).map_err(|mut error| {
        // Shared parsers also serve the older method; give this call its own guide page.
        if let Some(Value::String(hint)) = error.data.as_mut().and_then(|data| data.get_mut("hint")) {
            *hint = hint.replace(
                "book/agents/det-hover.md",
                "book/agents/det-penetration-hull-contact.md",
            );
        }
        error
    })
}

fn hover_fleet_collide_inner(params: &Value) -> Result<Value, RpcError> {
    let steps = match params.get("steps").filter(|v| !v.is_null()) {
        None => 60,
        Some(v) => match v.as_u64() {
            Some(n) if (1..=MAX_FLEET_STEPS).contains(&n) => n,
            _ => return Err(steps_limit(v)),
        },
    };
    let (hull_types, colliders) = hull_types(params)?;
    let config = contact_config(params)?;
    if let Some(config) = &config {
        config
            .validate()
            .map_err(|e| bad_params(&format!("contact.{}", e.field()), e.code(), e.to_string()))?;
    }
    for (index, c) in colliders.iter().enumerate() {
        for (field, v, max) in [
            ("half_height_m", c.half_height_m, 100.0),
            ("mass_kg", c.mass_kg, 1.0e7),
        ] {
            if !(v > 0.0 && v <= max) {
                return Err(bad_params(
                    &format!("hull_types.{field}"),
                    "bad_collider",
                    format!("hull type {index} `{field}` = {v} must be above 0 and at most {max}"),
                ));
            }
        }
    }
    let obstacles = obstacles(params)?;
    let floor_y = match params.get("floor_y") {
        None | Some(Value::Null) => 0.0,
        Some(v) => f32_of(v, "floor_y")?,
    };
    let entries = array(params, "hulls", MAX_FLEET_HULLS)?;
    if entries.is_empty() {
        return Err(bad_params(
            "hulls",
            "wrong_type",
            "`hulls` needs at least one hull",
        ));
    }
    let mut fleet = HoverFleet::new(hull_types.clone());
    let mut inputs = Vec::with_capacity(entries.len());
    for entry in entries {
        let map = entry
            .as_object()
            .ok_or_else(|| bad_params("hulls", "wrong_type", "a hull is an object"))?;
        let hull_type = match map.get("type") {
            None | Some(Value::Null) => 0,
            Some(v) => v
                .as_u64()
                .filter(|&t| (t as usize) < hull_types.len())
                .ok_or_else(|| bad_params("hulls.type", "out_of_range", "`type` names no hull type"))?
                as u32,
        };
        let xz = floats::<2>(map.get("pos"), "hulls.pos")?.unwrap_or([0.0; 2]);
        let yaw = number(map, "yaw", "hulls.yaw", 0.0)?;
        let axes = floats::<3>(map.get("input"), "hulls.input")?.unwrap_or([0.0; 3]);
        let hp = hull_types[hull_type as usize].params;
        let slot = fleet.push(HoverBody::at_rest([xz[0], floor_y, xz[1]], yaw, &hp), hull_type);
        inputs.push(FleetInput::new(slot, axes));
    }
    let setup = config.map(|config| HullContactSetup {
        colliders: &colliders,
        obstacles: &obstacles,
        config,
    });
    let floor = FlatFloor(floor_y);
    let mut contacts = Vec::with_capacity(64);
    let mut listed = Vec::new();
    let mut total = 0_u64;
    let mut first_tick = Value::Null;
    let mut deepest = 0.0_f32;
    for tick in 1..=steps {
        fleet.step_all(
            &inputs,
            &floor,
            &WorldPhysics::EARTH,
            &HoverLimits::DEFAULT,
            &ClimbTuning::AIR_TIME,
            tick_dt(),
        );
        if let Some(setup) = &setup {
            contacts.clear();
            let n = fleet
                .resolve_contacts(setup, &mut contacts)
                .map_err(|e| bad_params(e.field(), e.code(), e.to_string()))?;
            if n > 0 && first_tick.is_null() {
                first_tick = json!(tick);
            }
            total += u64::from(n);
            for c in &contacts {
                if listed.len() < MAX_LISTED_CONTACTS {
                    listed.push(contact_json(c, tick));
                }
            }
        }
        let count = fleet.len() as u32;
        for a in 0..count {
            for b in a + 1..count {
                let depth = fleet.hull_overlap(&colliders, a, b);
                if depth > deepest {
                    deepest = depth;
                }
            }
        }
    }
    let hulls: Vec<Value> = fleet
        .bodies()
        .iter()
        .enumerate()
        .map(|(slot, b)| {
            json!({
                "slot": slot,
                "pos": b.pos,
                "velocity": b.state.velocity,
                "yaw": b.state.yaw,
                "yaw_rate": b.state.yaw_rate,
            })
        })
        .collect();
    Ok(json!({
        "steps": steps,
        "dt": tick_dt(),
        "contact": setup.is_some(),
        "hulls": hulls,
        "contacts": { "count": total, "first_tick": first_tick, "list": listed },
        "max_overlap_m": deepest,
        "digest": fleet_digest(&fleet),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(error: &RpcError) -> Option<&str> {
        error.data.as_ref().and_then(|d| d["code"].as_str())
    }

    fn crossing(contact: Value) -> Value {
        json!({
            "hulls": [
                { "pos": [-30.0, 0.0], "yaw": core::f32::consts::FRAC_PI_2, "input": [1.0, 0.0, 0.0] },
                { "pos": [0.0, -30.0], "yaw": 0.0, "input": [1.0, 0.0, 0.0] }
            ],
            "contact": contact,
            "steps": 600
        })
    }

    #[test]
    fn crossing_hulls_collide_and_answer_the_same_bits_twice() {
        let a = hover_fleet_collide(&crossing(Value::Null)).expect("runs");
        assert_eq!(a, hover_fleet_collide(&crossing(Value::Null)).expect("runs"));
        assert!(a["contacts"]["count"].as_u64().is_some_and(|n| n > 0), "{a}");
        assert_eq!(a["contacts"]["list"][0]["other"]["hull"], 1);
        let deepest = a["max_overlap_m"].as_f64().expect("number");
        let free = hover_fleet_collide(&crossing(json!(false))).expect("runs");
        assert_eq!(free["contacts"]["count"], 0);
        let free_deepest = free["max_overlap_m"].as_f64().expect("number");
        assert!(free_deepest > 1.0 && deepest < 0.5, "{free_deepest} vs {deepest}");
        assert_ne!(a["digest"], free["digest"]);
    }

    #[test]
    fn refusals_have_their_codes() {
        let one = json!([{ "pos": [0.0, 0.0] }]);
        for (call, field, reason) in [
            (
                json!({ "hulls": one, "contact": { "iterations": 0 } }),
                "contact.iterations",
                "bad_config",
            ),
            (
                json!({ "hulls": one, "hull_types": [{ "mass_kg": 0.0 }] }),
                "hull_types.mass_kg",
                "bad_collider",
            ),
            (
                json!({ "hulls": one, "hull_types": [{ "params": { "no_such": 1.0 } }] }),
                "hull_types.params.no_such",
                "unknown_field",
            ),
            (json!({ "hulls": [] }), "hulls", "wrong_type"),
            (
                json!({ "hulls": [{ "pos": [0.0, 0.0], "type": 3 }] }),
                "hulls.type",
                "out_of_range",
            ),
            (
                json!({ "hulls": one, "obstacles": [{ "half_width_m": 0.0 }] }),
                "obstacle.half_width_m",
                "bad_obstacle",
            ),
        ] {
            let error = hover_fleet_collide(&call).expect_err("refused");
            assert_eq!(code(&error), Some("hover_bad_params"), "{call}");
            let data = error.data.as_ref().expect("data");
            assert_eq!(data["field"].as_str(), Some(field), "{call}");
            assert_eq!(data["reason"].as_str(), Some(reason), "{call}");
        }
        let too_many: Vec<Value> = (0..33)
            .map(|i| json!({ "pos": [i as f32 * 10.0, 0.0] }))
            .collect();
        let error = hover_fleet_collide(&json!({ "hulls": too_many })).expect_err("refused");
        assert_eq!(code(&error), Some("hover_bad_params"));
        let error = hover_fleet_collide(&json!({ "hulls": [{ "pos": [0.0, f64::NAN] }] }));
        assert!(error.is_err());
        let error = hover_fleet_collide(&json!({ "hulls": [{ "input": [1.0] }] })).expect_err("refused");
        assert_eq!(code(&error), Some("hover_bad_input"));
        for steps in [json!(0), json!(10_001)] {
            let error = hover_fleet_collide(&json!({ "hulls": one, "steps": steps })).expect_err("refused");
            assert_eq!(code(&error), Some("hover_steps_limit"));
        }
    }

    /// `contact: false` is the documented control (the book and `contact_config`). The published
    /// schema types `contact` as an object, so a schema-driven client rejects that call. A `|`
    /// union is what `MethodSchema::params_json_schema` emits as a type array.
    #[test]
    fn hover_fleet_collide_contact_schema_accepts_the_documented_boolean() {
        let method = crate::schema::method("detsim.hover_fleet_collide").expect("registered");
        let schema = method.params_json_schema();
        let ty = &schema["properties"]["contact"]["type"];
        let accepts_bool = match ty {
            Value::String(word) => word == "boolean",
            Value::Array(items) => items.iter().any(|item| item.as_str() == Some("boolean")),
            _ => false,
        };
        assert!(
            accepts_bool,
            "contact schema type is {ty}; it must accept boolean (contact: false)"
        );
    }

    /// `hover_bad_params` and `hover_bad_input` must name the page that documents this method.
    /// `book/agents/det-hover.md` does not. `hover_steps_limit` already names the right page.
    #[test]
    fn hover_fleet_collide_errors_name_the_page_that_documents_the_method() {
        const PAGE: &str = "book/agents/det-penetration-hull-contact.md";
        let bad_field = hover_fleet_collide(&json!({
            "hulls": [{ "pos": [0.0, 0.0] }],
            "contact": { "iterations": 0 }
        }))
        .expect_err("refused");
        let bad_shape = hover_fleet_collide(&json!({
            "hulls": [{ "input": [1.0] }]
        }))
        .expect_err("refused");
        for error in [&bad_field, &bad_shape] {
            let hint = error.data.as_ref().and_then(|d| d["hint"].as_str()).unwrap_or("");
            assert!(
                hint.contains(PAGE),
                "hint must name the method's book page, got {hint}"
            );
        }
    }
}
