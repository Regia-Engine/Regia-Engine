// SPDX-License-Identifier: MPL-2.0
//! Desktop pipeline backend for deformation decomposition jobs.

use regia_agent::jobs::JobHandle;
use regia_agent::protocol::RpcError;
use regia_agent::skin_decompose::{DecompositionBackend, error};
use regia_asset_pipeline::skin_decompose::{self, DecompositionOptions, VertexAnimation};
use serde::Deserialize;
use serde_json::Value;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    clip: VertexAnimation,
    bone_count: usize,
    #[serde(default = "default_iterations")]
    iterations: usize,
    #[serde(default = "default_influences")]
    max_influences: usize,
}
fn default_iterations() -> usize {
    30
}
fn default_influences() -> usize {
    4
}
impl Request {
    fn options(&self) -> DecompositionOptions {
        DecompositionOptions {
            bone_count: self.bone_count,
            iterations: self.iterations,
            max_influences: self.max_influences,
        }
    }
}
fn parse(params: &Value) -> Result<Request, RpcError> {
    serde_json::from_value(params.clone()).map_err(|e| error("decompose_invalid_input", e.to_string()))
}
fn validate(params: &Value) -> Result<(), RpcError> {
    let request = parse(params)?;
    skin_decompose::validate(&request.clip, request.options()).map_err(|e| error(e.code(), e.to_string()))
}
fn run(params: Value, handle: &JobHandle) -> Result<Value, RpcError> {
    let request = parse(&params)?;
    let result = skin_decompose::decompose_with_progress(&request.clip, request.options(), |done, total| {
        handle.progress(
            Some(done as f64 / total as f64),
            format!("Fitting iteration {done}/{total}"),
        );
        !handle.cancel_requested()
    })
    .map_err(|e| error(e.code(), e.to_string()))?;
    serde_json::to_value(result).map_err(|e| error("decompose_numerical", e.to_string()))
}

/// The pipeline hooks installed by the editor agent extension.
pub(crate) fn backend() -> DecompositionBackend {
    DecompositionBackend { validate, run }
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_agent::jobs::JobRegistry;
    use regia_ecs::prelude::*;
    use serde_json::json;

    #[test]
    fn skin_decompose_backend_validates_fits_and_cancels() {
        let request = json!({ "bone_count": 1, "iterations": 2, "clip": {
            "rest_positions": [[0,0,0],[1,0,0],[0,1,0]],
            "frames": [[[0,0,1],[1,0,1],[0,1,1]]]
        }});
        validate(&request).expect("valid input");
        let mut world = World::new();
        world.init_resource::<JobRegistry>();
        let (_, handle) = world
            .resource_mut::<JobRegistry>()
            .start("decompose", "test", true);
        let result = run(request.clone(), &handle).expect("fit");
        assert!(result["stats"]["rmse"].as_f64().expect("rmse") < 1e-6);
        handle.request_cancel();
        let cancelled = run(request.clone(), &handle).expect_err("cancelled");
        assert_eq!(cancelled.data.expect("code")["code"], "decompose_cancelled");
        let mut malformed = request.clone();
        malformed["iterations"] = json!(0);
        assert_eq!(
            validate(&malformed)
                .expect_err("zero iterations")
                .data
                .expect("data")["code"],
            "decompose_invalid_input"
        );
        let mut malformed = request;
        malformed["clip"]["frames"][0] = json!([]);
        assert!(validate(&malformed).is_err());
    }
}
