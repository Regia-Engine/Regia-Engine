// SPDX-License-Identifier: MPL-2.0
//! Explicit attribute-preserving source geometry repair (ADR-12145).
use regia_agent::protocol::RpcError;
use regia_asset_pipeline::gltf_lint::{GltfLintSettings, fix::drop_coincident};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

/// Prepare or write exact duplicate-triangle repair next to a project source.
pub fn run(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let path = params
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::invalid_params("path is required"))?;
    let input = regia_agent::req_path::project_file(world, "path", path)?;
    if params
        .get("output")
        .is_some_and(|v| !v.is_null() && !v.is_string())
    {
        return Err(RpcError::invalid_params("output must be a string"));
    }
    if crate::content_lint_jobs::sync_limit_error(&input).is_some() {
        return Err(RpcError::invalid_params(
            "synchronous repair accepts at most 1 MiB encoded input; use regia assets lint-geometry --drop-coincident --output for larger sources",
        ));
    }
    let output = params
        .get("output")
        .and_then(Value::as_str)
        .map(|out| regia_agent::req_path::project_path(world, "output", out))
        .transpose()?;
    let cap = crate::content_lint_jobs::SYNC_MAX_ENCODED_BYTES;
    let settings = GltfLintSettings {
        input_limits: regia_asset_pipeline::content_lint::ContentLimits {
            max_encoded_bytes: cap,
            max_json_bytes: cap,
            max_external_bytes: cap,
            max_decoded_bytes: cap * 4,
            ..Default::default()
        },
        ..Default::default()
    };
    let fixed = drop_coincident(&input, &settings).map_err(|e| RpcError::invalid_params(e.to_string()))?;
    if let Some(output) = &output {
        fixed
            .write_new_next_to(&input, output)
            .map_err(|e| RpcError::invalid_params(e.to_string()))?;
    }
    Ok(
        json!({"dropped_triangles":fixed.dropped_triangles,"changed_primitives":fixed.changed_primitives,"output":output,"dry_run":output.is_none()}),
    )
}

/// Editor-owned schema and handler: the desktop asset pipeline never enters runtime crates.
pub fn agent_method() -> (
    regia_agent::schema::MethodSchema,
    crate::export_glb::MethodHandler,
) {
    use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
    (
        MethodSchema {
            name: "asset.drop_coincident",
            tool: "asset_drop_coincident",
            description: "Prepare exact same-winding full-attribute triangle repair; optionally publish a new .gltf beside source. Output omitted means dry run. See book/agents/geometry-fix.md.",
            params: &[
                ParamSchema {
                    name: "path",
                    kind: "string",
                    required: true,
                    description: "Project-relative glTF/GLB source.",
                },
                ParamSchema {
                    name: "output",
                    kind: "string",
                    required: false,
                    description: "New project-relative .gltf beside source; omit for dry run.",
                },
            ],
            result: "{ dropped_triangles, changed_primitives, output, dry_run }",
            mutating: true,
            permission: Permission::Assets,
        },
        run,
    )
}
