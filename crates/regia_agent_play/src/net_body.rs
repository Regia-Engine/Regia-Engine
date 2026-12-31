// SPDX-License-Identifier: MPL-2.0
//! Agent-protocol surface of networked rigid bodies (ADR-2902, ADR-16963;
//! `book/agents/net-bodies.md`): `net.bodies` and `net.set_body_prediction`.
//!
//! Errors:
//! - `F0002` with `data.reason`: `net_bodies_not_installed` (no `NetBodyPlugin` on this process)
//!   and `limit_out_of_range` (above 10000); a `limit` that is not a non-negative integer is
//!   `F0002` with `data.param`.
//! - `net_body_prediction_out_of_range`: `cap`, `depth` or `quiet_ticks` on
//!   `net.set_body_prediction` is missing-type, non-integer or outside its documented bounds.

use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_framework::net_body::{
    body_prediction_policy, net_bodies_installed, net_body_report, set_body_prediction as apply_policy,
};
use regia_net::{
    BodyPredictionPolicy, MAX_BODY_PREDICTION_CAP, MAX_BODY_PREDICTION_DEPTH, MAX_BODY_PREDICTION_QUIET_TICKS,
};
use serde_json::{Value, json};

use crate::protocol::{INVALID_PARAMS, RpcError};

/// Rows `net.bodies` returns when `limit` is not given.
const DEFAULT_LIMIT: u64 = 64;
/// The largest `limit`.
const MAX_LIMIT: u64 = 10_000;
/// Guide reference in error hints.
const GUIDE: &str = "see book/agents/net-bodies.md";

fn reason(reason: &str, message: &str, hint: &str) -> RpcError {
    let mut r = RpcError::new(INVALID_PARAMS, "F0002", message, hint);
    if let Some(Value::Object(data)) = r.data.as_mut() {
        data.insert("reason".into(), json!(reason));
    }
    r
}

fn prediction_out_of_range(field: &str, message: impl Into<String>) -> RpcError {
    let code = "net_body_prediction_out_of_range";
    let msg = message.into();
    let mut err = RpcError::new(INVALID_PARAMS, code, format!("[{code}] {msg}"), GUIDE);
    if let Some(Value::Object(data)) = err.data.as_mut() {
        data.insert("reason".into(), Value::String(code.into()));
        data.insert("field".into(), Value::String(field.into()));
    }
    err
}

fn vec3(v: Vec3) -> Value {
    json!([v.x, v.y, v.z])
}

fn policy_json(policy: BodyPredictionPolicy) -> Value {
    json!({
        "cap": policy.cap,
        "depth": policy.depth,
        "quiet_ticks": policy.quiet_ticks,
    })
}

fn parse_opt_u32(params: &Value, key: &str, min: u32, max: u32) -> Result<Option<u32>, RpcError> {
    let Some(raw) = params.get(key) else {
        return Ok(None);
    };
    if raw.is_null() {
        return Ok(None);
    }
    let Some(v) = raw.as_u64() else {
        return Err(prediction_out_of_range(
            key,
            format!("`{key}` must be an integer in {min}..={max}"),
        ));
    };
    let Ok(v32) = u32::try_from(v) else {
        return Err(prediction_out_of_range(
            key,
            format!("`{key}` {v} is outside {min}..={max}"),
        ));
    };
    if v32 < min || v32 > max {
        return Err(prediction_out_of_range(
            key,
            format!("`{key}` {v32} is outside {min}..={max}"),
        ));
    }
    Ok(Some(v32))
}

/// `net.bodies`: counts, asleep bodies, predicted props, refusals, bytes per second and the first
/// `limit` rows.
#[doc(hidden)]
pub fn bodies(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let limit = crate::params::opt_u64(params, "limit")?.unwrap_or(DEFAULT_LIMIT);
    if limit > MAX_LIMIT {
        return Err(reason(
            "limit_out_of_range",
            "limit must be a whole number in 0..=10000",
            "omit it for 64 rows",
        ));
    }
    if !net_bodies_installed(world) {
        return Err(reason(
            "net_bodies_not_installed",
            "networked bodies are not installed on this process",
            "add regia_framework::net_body::NetBodyPlugin after NetPlugin and PhysicsPlugin on every process",
        ));
    }
    let r = net_body_report(world, limit as usize);
    let rows: Vec<Value> = r
        .rows
        .iter()
        .map(|row| {
            json!({
                "entity": row.entity.to_bits(),
                "net_id": row.net_id.map(|id| id.0),
                "role": row.role,
                "kind": row.kind,
                "asleep": row.asleep,
                "position": vec3(row.position),
                "velocity": vec3(row.velocity),
                "bytes_per_second": row.bytes_per_second,
                "ticks_in_set": row.ticks_in_set,
                "last_correction_m": row.last_correction_m,
                "refused_reason": row.refused_reason,
            })
        })
        .collect();
    Ok(json!({
        "side": if r.server { "server" } else { "client" },
        "bodies": r.bodies,
        "asleep": r.asleep,
        "awake": r.bodies - r.asleep,
        "proxies": r.proxies,
        "predicted": r.predicted,
        "refused": r.refused,
        "bytes_per_second": r.bytes_per_second,
        "fell_asleep": r.stats.fell_asleep,
        "woke": r.stats.woke,
        "moved_steps": r.stats.moved_steps,
        "proxies_followed": r.stats.proxies_followed,
        "teleports": r.stats.teleports,
        "prediction_policy": policy_json(r.prediction_policy),
        "prediction_stats": {
            "entries": r.prediction_stats.entries,
            "exits": r.prediction_stats.exits,
            "rollbacks": r.prediction_stats.rollbacks,
            "replayed_ticks": r.prediction_stats.replayed_ticks,
            "refusals_total": r.prediction_stats.refusals_total,
            "max_set_size": r.prediction_stats.max_set_size,
            "last_refused": r.prediction_stats.last_refused,
        },
        "rows": rows,
    }))
}

/// `net.set_body_prediction`: inspects or updates the client pushed-prop prediction policy
/// (`cap`, `depth`, `quiet_ticks`, ADR-16963).
#[doc(hidden)]
pub fn set_body_prediction(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    if !net_bodies_installed(world) {
        return Err(reason(
            "net_bodies_not_installed",
            "networked bodies are not installed on this process",
            "add regia_framework::net_body::NetBodyPlugin after NetPlugin and PhysicsPlugin on every process",
        ));
    }
    let before = body_prediction_policy(world);
    let cap = parse_opt_u32(params, "cap", 0, MAX_BODY_PREDICTION_CAP)?.unwrap_or(before.cap);
    let depth = parse_opt_u32(params, "depth", 0, MAX_BODY_PREDICTION_DEPTH)?.unwrap_or(before.depth);
    let quiet_ticks = parse_opt_u32(params, "quiet_ticks", 1, MAX_BODY_PREDICTION_QUIET_TICKS)?
        .unwrap_or(before.quiet_ticks);
    let next = BodyPredictionPolicy {
        cap,
        depth,
        quiet_ticks,
    };
    let after =
        apply_policy(world, next).map_err(|err| prediction_out_of_range("policy", err.to_string()))?;
    Ok(json!({
        "before": policy_json(before),
        "after": policy_json(after),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_framework::net_body::{NetBodyShape, ReplicatedBody, install_net_body};
    use regia_scene::transform::Transform;

    fn reason_of(e: &RpcError) -> Option<String> {
        e.data
            .as_ref()
            .and_then(|d| d.get("reason"))
            .and_then(Value::as_str)
            .map(str::to_string)
    }

    fn code_of(e: &RpcError) -> Option<String> {
        e.data
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str)
            .map(str::to_string)
    }

    /// `net.bodies` round-trips with prediction fields, and each error reason is produced.
    #[test]
    fn net_bodies_round_trips_and_its_reasons() {
        let mut bare = World::new();
        let e = bodies(&mut bare, &json!({})).expect_err("not installed");
        assert_eq!(reason_of(&e).as_deref(), Some("net_bodies_not_installed"));

        let mut world = World::new();
        install_net_body(&mut world);
        for x in 0..3 {
            world.spawn((
                Transform::from_translation(Vec3::new(x as f32, 0.5, 0.0)),
                ReplicatedBody::with_shape(NetBodyShape::Ball { radius: 0.5 }),
            ));
        }
        let out = bodies(&mut world, &json!({ "limit": 2 })).expect("bodies");
        assert_eq!(out["bodies"], 3);
        assert_eq!(out["predicted"], 0);
        assert_eq!(out["refused"], 0);
        assert_eq!(out["prediction_policy"]["cap"], 16);
        assert_eq!(out["prediction_policy"]["depth"], 2);
        assert_eq!(out["prediction_policy"]["quiet_ticks"], 20);
        assert_eq!(out["rows"].as_array().map(Vec::len), Some(2));
        assert_eq!(out["side"], "client");
        assert_eq!(out["rows"][0]["role"], "local");
        assert_eq!(out["rows"][0]["ticks_in_set"], 0);
        assert_eq!(out["rows"][0]["last_correction_m"], 0.0);
        assert!(out["rows"][0]["refused_reason"].is_null());
        assert!(out["bytes_per_second"].is_null());

        let e = bodies(&mut world, &json!({ "limit": -1 })).expect_err("negative limit");
        assert_eq!(
            e.data.as_ref().and_then(|d| d.get("param")),
            Some(&json!("limit"))
        );
        let e = bodies(&mut world, &json!({ "limit": 10_001 })).expect_err("bad limit");
        assert_eq!(reason_of(&e).as_deref(), Some("limit_out_of_range"));
    }

    /// `net.set_body_prediction` validates and updates the policy, refusing out-of-range values
    /// with `net_body_prediction_out_of_range`.
    #[test]
    fn net_set_body_prediction_validates_and_updates() {
        let mut bare = World::new();
        let e = set_body_prediction(&mut bare, &json!({ "cap": 8 })).expect_err("not installed");
        assert_eq!(reason_of(&e).as_deref(), Some("net_bodies_not_installed"));

        let mut world = World::new();
        install_net_body(&mut world);

        let out = set_body_prediction(&mut world, &json!({ "cap": 24, "depth": 3, "quiet_ticks": 30 }))
            .expect("update policy");
        assert_eq!(out["before"], json!({ "cap": 16, "depth": 2, "quiet_ticks": 20 }));
        assert_eq!(out["after"], json!({ "cap": 24, "depth": 3, "quiet_ticks": 30 }));

        // Partial update keeps untouched fields.
        let out = set_body_prediction(&mut world, &json!({ "cap": 0 })).expect("disable via cap=0");
        assert_eq!(out["after"], json!({ "cap": 0, "depth": 3, "quiet_ticks": 30 }));

        for bad in [
            json!({ "cap": 257 }),
            json!({ "cap": -1 }),
            json!({ "depth": 9 }),
            json!({ "quiet_ticks": 0 }),
            json!({ "quiet_ticks": 601 }),
            json!({ "cap": "sixteen" }),
        ] {
            let err = set_body_prediction(&mut world, &bad).expect_err("out of range");
            assert_eq!(code_of(&err).as_deref(), Some("net_body_prediction_out_of_range"));
            assert_eq!(
                reason_of(&err).as_deref(),
                Some("net_body_prediction_out_of_range")
            );
        }
    }
}
