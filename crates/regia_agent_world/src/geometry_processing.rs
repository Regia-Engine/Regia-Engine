// SPDX-License-Identifier: MPL-2.0
//! Geometry kernels over explicit EditMesh arrays, shared with the editor mesh tools.

use crate::protocol::{INVALID_PARAMS, RpcError};
use regia_gen::edit::{EditMesh, processing};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

const HINT: &str = "see agents/geometry-processing for mesh shape, options, constraints and limits";

fn bad(message: impl Into<String>) -> RpcError {
    RpcError::new(INVALID_PARAMS, "geometry_invalid_params", message, HINT)
}
fn options<T: DeserializeOwned>(value: &Value) -> Result<T, RpcError> {
    serde_json::from_value(value.clone()).map_err(|e| bad(format!("options: {e}")))
}
fn output<T: serde::Serialize>(value: T) -> Result<Value, RpcError> {
    serde_json::to_value(value).map_err(|e| RpcError::internal(format!("geometry result: {e}")))
}
fn kernel(error: regia_gen::GenError) -> RpcError {
    RpcError::new(INVALID_PARAMS, error.code(), error.to_string(), HINT)
}

/// Run one geometry operation on an explicit editable mesh without changing a world.
/// `op` is remesh_uniform, remesh_adaptive, fair, fill_holes, curvature, geodesic or decimate.
/// `options` is the corresponding processing parameter object; `{}` uses defaults.
/// Returns mesh/stats/hash for edits or values/distances and stats for analysis.
///
/// # Errors
/// `geometry_invalid_params` for malformed options or an unknown operation, or the kernel's
/// `gen_invalid_input` and `gen_too_large` refusals. See `book/agents/geometry-processing.md`.
pub fn run(op: &str, mesh: &EditMesh, opts: &Value) -> Result<Value, RpcError> {
    let result = match op {
        "remesh_uniform" => processing::uniform_remesh(mesh, &options(opts)?),
        "remesh_adaptive" => processing::adaptive_remesh(mesh, &options(opts)?),
        "fair" => processing::fair(mesh, &options(opts)?),
        "fill_holes" => processing::fill_holes(mesh, &options(opts)?),
        "decimate" => processing::decimate(mesh, &options(opts)?),
        "curvature" => {
            let out = processing::curvature(mesh, &options(opts)?).map_err(kernel)?;
            let evaluated = out.values.iter().flatten().count();
            let mut out = output(out)?;
            out["stats"] = json!({"vertices":mesh.positions.len(),"evaluated":evaluated});
            return Ok(out);
        }
        "geodesic" => {
            let out = processing::geodesic(mesh, &options(opts)?).map_err(kernel)?;
            let reached = out.reached;
            let mut out = output(out)?;
            out["stats"] = json!({"vertices":mesh.positions.len(),"reached":reached});
            return Ok(out);
        }
        _ => return Err(bad(format!("unknown geometry operation `{op}`"))),
    }
    .map_err(kernel)?;
    let hash = result.mesh.hash();
    let mut out = output(result)?;
    out["hash"] = json!(hash);
    Ok(out)
}

#[doc(hidden)]
pub fn call(method: &str, params: &Value) -> Result<Value, RpcError> {
    let raw = params.get("mesh").ok_or_else(|| bad("mesh is required"))?;
    let mesh: EditMesh = serde_json::from_value(raw.clone()).map_err(|e| bad(format!("mesh: {e}")))?;
    let opts = params.get("options").cloned().unwrap_or_else(|| json!({}));
    run(method.strip_prefix("gen.").unwrap_or(method), &mesh, &opts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::{assert_listed, assert_result_named};
    fn triangle() -> Value {
        json!({"positions":[[0.0,0.0,0.0],[1.0,0.0,0.0],[0.0,1.0,0.0]],"uvs":[],"triangles":[[0,1,2]],"materials":[0]})
    }
    #[test]
    fn geometry_methods_have_contracts_and_repeatable_known_answers() {
        for (method, opts) in [
            ("gen.remesh_uniform", json!({"edge_length":1})),
            ("gen.remesh_adaptive", json!({})),
            ("gen.fair", json!({})),
            ("gen.fill_holes", json!({"max_edges":3})),
            ("gen.curvature", json!({})),
            ("gen.geodesic", json!({"sources":[0]})),
            ("gen.decimate", json!({"target_triangles":4})),
        ] {
            let params = json!({"mesh":triangle(),"options":opts});
            let mut params = params;
            if method == "gen.fill_holes" {
                params["mesh"] = json!({"positions":[[1,1,1],[-1,-1,1],[-1,1,-1],[1,-1,-1]],"uvs":[],"triangles":[[0,1,3],[0,3,2],[1,2,3]],"materials":[0,0,0]});
            }
            let mut world = regia_app::prelude::World::new();
            let crate::LocalReply::Done(result) = crate::call_local(&mut world, method, params.clone(), None)
            else {
                panic!("pure geometry is immediate")
            };
            let out = result.expect("geometry op");
            assert_result_named(method, &out);
            assert_eq!(out, call(method, &params).expect("repeat"));
            if method == "gen.geodesic" {
                assert_eq!(out["distances"], json!([0., 1., 1.]));
                assert_eq!(out["stats"]["reached"], 3);
            }
            if method == "gen.fill_holes" {
                assert_eq!(out["stats"]["holes_filled"], 1);
                assert_eq!(out["stats"]["triangles"], 4);
            }
            if method == "gen.fair" {
                assert_eq!(out["mesh"], triangle());
            }
        }
    }
    #[test]
    fn geometry_error_codes_are_declared() {
        for (params, want) in [
            (json!({}), "geometry_invalid_params"),
            (
                json!({"mesh":triangle(),"options":{"not_an_option":1}}),
                "geometry_invalid_params",
            ),
            (
                json!({"mesh":triangle(),"options":{"edge_length":-1}}),
                "gen_invalid_input",
            ),
        ] {
            let err = call("gen.remesh_uniform", &params).expect_err("refused");
            let code = err.data.as_ref().and_then(|d| d["code"].as_str()).unwrap_or("");
            assert_eq!(code, want);
            assert_listed("gen.remesh_uniform", code);
        }
    }
}
