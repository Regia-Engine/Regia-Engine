// SPDX-License-Identifier: MPL-2.0
//! Nonblocking deformation decomposition through a desktop pipeline backend.

use crate::jobs::{JobHandle, JobRegistry};
use crate::protocol::{INVALID_PARAMS, RpcError};
use regia_app::prelude::*;
use serde_json::{Value, json};

/// Desktop pipeline hooks. Runtime agents have no dependency on the asset pipeline.
#[derive(Resource, Clone, Copy)]
pub struct DecompositionBackend {
    /// Validate dimensions, numeric values and work limits before starting a worker.
    pub validate: fn(&Value) -> Result<(), RpcError>,
    /// Run the fit off the protocol thread, publishing progress and honoring cancellation.
    pub run: fn(Value, &JobHandle) -> Result<Value, RpcError>,
}

/// A decomposition refusal with a stable machine-readable code and a fix hint.
pub fn error(code: &str, message: impl Into<String>) -> RpcError {
    RpcError {
        code: INVALID_PARAMS,
        message: message.into(),
        data: Some(
            json!({ "code": code, "hint": "See guide skin-decomposition; reduce cache size or correct the input." }),
        ),
    }
}

/// Nested vertex-cache schema without linking the desktop pipeline.
pub(crate) fn param_shape(param: &str) -> Option<Value> {
    match param {
        "clip" => {
            let point = json!({ "type": "array", "minItems": 3, "maxItems": 3,
                "items": { "type": "number", "minimum": -1e15, "maximum": 1e15 } });
            let positions = json!({ "type": "array", "minItems": 3, "items": point });
            Some(json!({ "type": "object", "additionalProperties": false,
                "required": ["rest_positions", "frames"], "properties": {
                    "rest_positions": positions,
                    "frames": { "type": "array", "minItems": 1, "items": positions }
                } }))
        }
        "bone_count" => Some(json!({ "type": "integer", "minimum": 1, "maximum": 64 })),
        "iterations" => Some(json!({ "type": "integer", "minimum": 1, "maximum": 1000, "default": 30 })),
        "max_influences" => Some(json!({ "type": "integer", "minimum": 1, "maximum": 8, "default": 4 })),
        _ => None,
    }
}

/// Start `asset.decompose`; returns a registry job id without blocking on the solver.
pub fn start(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let backend = world
        .get_resource::<DecompositionBackend>()
        .copied()
        .ok_or_else(|| {
            error(
                "decompose_unavailable",
                "Open a desktop editor or install DecompositionBackend in the host",
            )
        })?;
    (backend.validate)(params)?;
    world.init_resource::<JobRegistry>();
    if world.resource::<JobRegistry>().running("decompose").is_some() {
        return Err(error(
            "decompose_busy",
            "A decomposition is already running; poll or cancel its job",
        ));
    }
    let (id, handle) =
        world
            .resource_mut::<JobRegistry>()
            .start("decompose", "Fit vertex animation to bones", true);
    let request = params.clone();
    let worker_handle = handle.clone();
    let spawned = std::thread::Builder::new()
        .name("skin-decompose".into())
        .spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                (backend.run)(request, &worker_handle)
            }));
            match result {
                Ok(Ok(result)) => worker_handle.finish(result),
                Ok(Err(err)) => {
                    if worker_handle.cancel_requested() {
                        worker_handle.finish_as(Value::Null, true);
                    } else {
                        let code = err
                            .data
                            .as_ref()
                            .and_then(|d| d["code"].as_str())
                            .unwrap_or("decompose_numerical");
                        worker_handle.fail(code, err.message);
                    }
                }
                Err(_) => worker_handle.fail("decompose_numerical", "Decomposition worker panicked"),
            }
        });
    if let Err(err) = spawned {
        handle.fail("decompose_worker", err.to_string());
        return Err(error(
            "decompose_worker",
            format!("Cannot start decomposition worker: {err}"),
        ));
    }
    Ok(json!({ "job": id }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::JobState;
    use std::sync::{Mutex, mpsc};

    static COMPLETION: Mutex<Option<mpsc::Sender<JobHandle>>> = Mutex::new(None);

    fn validate_test(params: &Value) -> Result<(), RpcError> {
        if params["bone_count"] == 0 {
            Err(error("decompose_invalid_input", "zero bones"))
        } else {
            Ok(())
        }
    }

    fn run_test(params: Value, handle: &JobHandle) -> Result<Value, RpcError> {
        let completed = COMPLETION
            .lock()
            .expect("completion lock")
            .take()
            .expect("sender");
        use regia_asset_pipeline::skin_decompose::{self, DecompositionOptions, VertexAnimation};
        let clip: VertexAnimation = serde_json::from_value(params["clip"].clone())
            .map_err(|e| error("decompose_invalid_input", e.to_string()))?;
        let result = skin_decompose::decompose(
            &clip,
            DecompositionOptions {
                bone_count: 1,
                iterations: 2,
                max_influences: 1,
            },
        )
        .map_err(|e| error(e.code(), e.to_string()))?;
        let result = serde_json::to_value(result).map_err(|e| error("decompose_numerical", e.to_string()))?;
        handle.finish(result.clone());
        completed.send(handle.clone()).expect("test receiver");
        Ok(result)
    }

    #[test]
    fn skin_decomposition_runs_real_pipeline_off_thread_and_reads_the_job_result() {
        let mut world = World::new();
        world.insert_resource(DecompositionBackend {
            validate: validate_test,
            run: run_test,
        });
        let (sender, receiver) = mpsc::channel();
        *COMPLETION.lock().expect("completion lock") = Some(sender);
        let params = json!({ "bone_count": 1, "clip": {
            "rest_positions": [[0,0,0],[1,0,0],[0,1,0]],
            "frames": [[[0,0,1],[1,0,1],[0,1,1]]]
        }});
        world.init_resource::<crate::safety::AgentPermissions>();
        world.init_resource::<crate::dispatch::RateLimit>();
        let started = crate::dispatch::call_in_process(&mut world, "asset.decompose", params.clone())
            .expect("immediate job id")
            .expect("start worker");
        let handle = receiver.recv().expect("worker completed");
        assert_eq!(handle.state(), JobState::Done);
        let status =
            crate::jobs::job_status(&mut world, &json!({ "job": started["job"] }), &mut |_, _, _| {
                unreachable!("registry job")
            })
            .expect("status");
        assert_eq!(status["state"], "done");
        assert!(status["result"]["stats"]["rmse"].as_f64().expect("rmse") < 1e-6);
        assert_eq!(status["result"]["skeleton"]["joint_names"], json!(["bone_0"]));
        assert_eq!(status["result"]["weights"].as_array().expect("weights").len(), 3);

        let invalid = start(&mut world, &json!({ "bone_count": 0 })).expect_err("validate before spawning");
        assert_eq!(invalid.data.expect("code")["code"], "decompose_invalid_input");
        let (_, running) = world
            .resource_mut::<JobRegistry>()
            .start("decompose", "held by test", true);
        let busy = start(&mut world, &params).expect_err("only one worker");
        assert_eq!(busy.data.expect("code")["code"], "decompose_busy");
        running.finish(Value::Null);
    }
}
