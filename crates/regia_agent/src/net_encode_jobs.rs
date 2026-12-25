// SPDX-License-Identifier: MPL-2.0
//! Agent method `net.encode_jobs` (`book/agents/net-encode-jobs.md`, ADR-16441).
//!
//! The host encode of one tick is a batch of per-client jobs. An ECS server's report is
//! `ServerReplication::encode_jobs`. A game-owned replication lives outside the ECS world, so
//! the host publishes it into `NetEncodeJobs` (`ExternalReplication::publish_encode_jobs`).
//! This handler reads both. It opens no socket and changes nothing. With neither source the
//! answer is a zero host report and an empty list.

use regia_app::prelude::*;
use regia_net::NetEncodeJobs;
use regia_net::encode_jobs::EncodeJobReport;
use regia_net::replication::ServerReplication;
use serde_json::{Map, Value, json};

use crate::protocol::{INVALID_PARAMS, NOT_FOUND, RpcError};

const METHOD: &str = "net.encode_jobs";

fn bad_params(message: String) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        "encode_jobs_bad_params",
        message,
        "pass {} for the host report and every published replication, or { \"replication\": \"<label>\" }",
    )
}

/// Reads `{}` or `{replication: label}`.
fn label(params: &Value) -> Result<Option<&str>, RpcError> {
    match params {
        Value::Null => Ok(None),
        Value::Object(map) => {
            if let Some(key) = map.keys().find(|k| k.as_str() != "replication") {
                return Err(bad_params(format!("{METHOD}: unknown parameter `{key}`")));
            }
            match map.get("replication") {
                None | Some(Value::Null) => Ok(None),
                Some(Value::String(s)) if !s.is_empty() => Ok(Some(s.as_str())),
                Some(_) => Err(bad_params(format!(
                    "{METHOD}: `replication` must be a non-empty string"
                ))),
            }
        }
        _ => Err(bad_params(format!("{METHOD} takes an object"))),
    }
}

fn report_json(report: &EncodeJobReport) -> Value {
    json!({
        "workers": report.workers,
        "jobs": report.jobs,
        "budget_ns": report.budget_ns,
        "work_ns": report.work_ns,
        "wait_ns": report.wait_ns,
        "wall_ns": report.wall_ns,
        "over_budget": report.over_budget,
        "samples": report.samples.iter().map(|sample| json!({
            "index": sample.index,
            "work_ns": sample.work_ns,
            "wait_ns": sample.wait_ns,
            "over_budget": sample.over_budget,
        })).collect::<Vec<_>>(),
    })
}

/// `net.encode_jobs`: the ECS host's last encode batch, and every published external batch
/// (or the one named by `replication`).
pub fn encode_jobs(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let label = label(params)?;
    let published = world.get_resource::<NetEncodeJobs>();
    if let Some(label) = label
        && published.and_then(|p| p.get(label)).is_none()
    {
        let known: Vec<&str> =
            published.map_or_else(Vec::new, |p| p.entries().keys().map(String::as_str).collect());
        return Err(RpcError::new(
            NOT_FOUND,
            "encode_jobs_unknown",
            format!("no encode-job snapshot named `{label}`"),
            format!("published: {known:?} ({METHOD} with {{}} lists them)"),
        ));
    }
    let host = world
        .get_resource::<ServerReplication>()
        .map(|rep| rep.encode_jobs().clone())
        .unwrap_or_default();
    let mut replications = Vec::new();
    if let Some(published) = world.get_resource::<NetEncodeJobs>() {
        for (name, entry) in published.entries() {
            if label.is_none_or(|wanted| wanted == name.as_str()) {
                let mut object = match report_json(&entry.report) {
                    Value::Object(map) => map,
                    other => Map::from_iter([("report".to_owned(), other)]),
                };
                object.insert("label".into(), json!(name));
                object.insert("tick".into(), json!(entry.tick));
                object.insert("publishes".into(), json!(entry.publishes));
                replications.push(Value::Object(object));
            }
        }
    }
    Ok(json!({
        "host": report_json(&host),
        "replications": replications,
    }))
}

#[cfg(test)]
mod tests {
    use regia_app::prelude::*;
    use regia_net::encode_jobs::{EncodeJobReport, EncodeJobSample};
    use regia_net::{NetEncodeJobs, NetTick};
    use serde_json::{Value, json};

    use crate::protocol::RpcError;

    fn call(world: &mut World, params: Value) -> Result<Value, RpcError> {
        crate::dispatch::call_in_process(world, super::METHOD, params).expect("answers at once")
    }

    fn code(err: &RpcError) -> String {
        err.data
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    }

    #[test]
    fn an_idle_world_answers_zeros() {
        let mut world = World::new();
        let value = call(&mut world, json!({})).expect("idle");
        assert_eq!(value["host"]["jobs"], 0);
        assert_eq!(value["host"]["workers"], 0);
        assert_eq!(value["host"]["budget_ns"], 0);
        assert_eq!(value["host"]["over_budget"], 0);
        assert_eq!(value["host"]["samples"], json!([]));
        assert_eq!(value["replications"], json!([]));
    }

    #[test]
    fn a_published_label_is_listed_and_an_unknown_one_is_refused() {
        let mut world = World::new();
        let report = EncodeJobReport::from_samples(
            4,
            0,
            40,
            vec![
                EncodeJobSample::measured(0, 30, 0, 0),
                EncodeJobSample::measured(1, 50, 10, 0),
            ],
        );
        let mut published = NetEncodeJobs::default();
        assert!(published.publish("world", NetTick(12), report));
        world.insert_resource(published);
        let value = call(&mut world, json!({})).expect("all");
        assert_eq!(value["replications"][0]["label"], "world");
        assert_eq!(value["replications"][0]["tick"], 12);
        assert_eq!(value["replications"][0]["publishes"], 1);
        assert_eq!(value["replications"][0]["jobs"], 2);
        assert_eq!(value["replications"][0]["samples"][1]["index"], 1);
        let one = call(&mut world, json!({ "replication": "world" })).expect("one");
        assert_eq!(one["replications"].as_array().map(Vec::len), Some(1));
        let err = call(&mut world, json!({ "replication": "nope" })).expect_err("unknown");
        assert_eq!(code(&err), "encode_jobs_unknown");
    }

    #[test]
    fn unknown_parameters_are_refused() {
        let mut world = World::new();
        for bad in [
            json!({ "workers": 4 }),
            json!({ "replication": "" }),
            json!({ "replication": 3 }),
        ] {
            let err = call(&mut world, bad.clone()).expect_err("bad params");
            assert_eq!(code(&err), "encode_jobs_bad_params", "{bad}: {err:?}");
        }
        // A value that is not an object is refused by the dispatcher before the handler.
        let err = call(&mut world, json!([1])).expect_err("not an object");
        assert_eq!(code(&err), "F0002");
    }
}
