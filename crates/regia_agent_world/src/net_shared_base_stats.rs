// SPDX-License-Identifier: MPL-2.0
//! Agent method `net.shared_base_stats` (`book/agents/net-shared-base.md`, ADR-16965).
//!
//! A [`SharedBase`](regia_net::shared_base::SharedBase) lives in the game's own code, outside any ECS
//! world, so the engine cannot find it. The game publishes `SharedBase::stats()` under a label into the
//! `regia_net::NetSharedBaseStats` resource (`SharedBase::publish_stats`), and this handler reads the
//! published snapshots: world steps, delta cost, and each seat's overlay and last delta. It opens no
//! socket and changes nothing. Without the resource or a snapshot the answer is an empty list.

use regia_app::prelude::*;
use regia_net::NetSharedBaseStats;
use regia_net::shared_base::{SharedBaseCounters, SharedBaseStatsEntry};
use serde_json::{Map, Value, json};

use crate::protocol::{INVALID_PARAMS, NOT_FOUND, RpcError};

const METHOD: &str = "net.shared_base_stats";

fn bad_params(message: String) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        "shared_base_bad_params",
        message,
        "pass {} for every published shared base, or { \"label\": \"<label>\" }",
    )
}

/// Reads `{}` or `{label}`.
fn label(params: &Value) -> Result<Option<&str>, RpcError> {
    match params {
        Value::Null => Ok(None),
        Value::Object(map) => {
            if let Some(key) = map.keys().find(|k| k.as_str() != "label") {
                return Err(bad_params(format!("{METHOD}: unknown parameter `{key}`")));
            }
            match map.get("label") {
                None | Some(Value::Null) => Ok(None),
                Some(Value::String(s)) if !s.is_empty() => Ok(Some(s.as_str())),
                Some(_) => Err(bad_params(format!(
                    "{METHOD}: `label` must be a non-empty string"
                ))),
            }
        }
        _ => Err(bad_params(format!("{METHOD} takes an object"))),
    }
}

/// Summary of published per-tick shared-base counters for `net.stats` and `net.play_feel`
/// (ADR-17260). Returns `Value::Null` when no shared base has published counters or stats.
pub fn shared_base_summary_value(world: &World) -> Value {
    let Some(published) = world.get_resource::<NetSharedBaseStats>() else {
        return Value::Null;
    };
    let Some(c) = published.aggregate_counters() else {
        return Value::Null;
    };
    let labels: Vec<&str> = published.all_counters().keys().map(String::as_str).collect();
    json!({
        "labels": labels,
        "tick": c.tick,
        "sends": c.sends,
        "steps": c.steps_last,
        "steps_total": c.steps_total,
        "distinct_bases": c.distinct_bases,
        "distinct_bases_max": c.distinct_bases_max,
        "max_bases": c.max_bases,
        "fallbacks": c.fallbacks_last,
        "fallbacks_total": c.fallbacks_total,
        "encode_bytes": c.encode_bytes_last,
        "encode_bytes_total": c.encode_bytes_total,
        "chain_reuses": c.chain_reuses_last,
        "chain_reuses_total": c.chain_reuses_total,
    })
}

/// One published snapshot: `SharedBaseStats` as it serializes, with `label`, the publish `tick`,
/// `publishes`, and per-tick counter fields added (ADR-17260).
fn entry_json(label: &str, entry: &SharedBaseStatsEntry, counters: Option<SharedBaseCounters>) -> Value {
    // `SharedBaseStats` is a serde struct of integers, floats and lists: it always writes an object.
    let mut out = match serde_json::to_value(&entry.stats) {
        Ok(Value::Object(map)) => map,
        other => Map::from_iter([("stats".to_owned(), other.unwrap_or(Value::Null))]),
    };
    let c = counters.unwrap_or_default();
    out.insert("label".into(), json!(label));
    out.insert("tick".into(), json!(entry.tick));
    out.insert("publishes".into(), json!(entry.publishes));
    out.insert("distinct_bases".into(), json!(c.distinct_bases));
    out.insert("distinct_bases_max".into(), json!(c.distinct_bases_max));
    out.insert("max_bases".into(), json!(c.max_bases));
    out.insert("fallbacks_last".into(), json!(c.fallbacks_last));
    out.insert("fallbacks_total".into(), json!(c.fallbacks_total));
    out.insert("encode_bytes_total".into(), json!(c.encode_bytes_total));
    out.insert("chain_reuses_last".into(), json!(c.chain_reuses_last));
    out.insert("chain_reuses_total".into(), json!(c.chain_reuses_total));
    Value::Object(out)
}

/// `net.shared_base_stats`: every published shared base snapshot, or the one named by `label`.
pub fn shared_base_stats(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let label = label(params)?;
    let published = world.get_resource::<NetSharedBaseStats>();
    if let Some(label) = label
        && published.and_then(|p| p.get(label)).is_none()
    {
        let known: Vec<&str> =
            published.map_or_else(Vec::new, |p| p.entries().keys().map(String::as_str).collect());
        return Err(RpcError::new(
            NOT_FOUND,
            "shared_base_unknown",
            format!("no shared base snapshot named `{label}`"),
            format!("published: {known:?} ({METHOD} with {{}} lists them)"),
        ));
    }
    let bases: Vec<Value> = published
        .iter()
        .flat_map(|p| {
            p.entries()
                .iter()
                .map(move |(l, entry)| (l, entry, p.snapshot_counters(l)))
        })
        .filter(|(l, _, _)| label.is_none_or(|wanted| wanted == l.as_str()))
        .map(|(l, entry, counters)| entry_json(l, entry, counters))
        .collect();
    Ok(json!({ "bases": bases }))
}

#[cfg(test)]
mod tests;
