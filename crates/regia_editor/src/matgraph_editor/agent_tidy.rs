// SPDX-License-Identifier: MPL-2.0
//! The agent twins of graph cleanup, ignored surface outputs and texture-slot defaults
//! (ADR-13418): `editor.matgraph_cleanup`, `editor.matgraph_ignored_outputs` and
//! `editor.matgraph_texture_defaults`.

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use super::agent::{edit_answer, open_editor, refused, required};
use super::tidy;

type Handler = fn(&mut World, &Value) -> Result<Value, RpcError>;

const fn p(name: &'static str, kind: &'static str, required: bool, description: &'static str) -> ParamSchema {
    ParamSchema {
        name,
        kind,
        required,
        description,
    }
}

const fn m(
    name: &'static str,
    tool: &'static str,
    description: &'static str,
    params: &'static [ParamSchema],
    result: &'static str,
    mutating: bool,
) -> MethodSchema {
    MethodSchema {
        name,
        tool,
        description,
        params,
        result,
        mutating,
        permission: if mutating {
            Permission::EditScene
        } else {
            Permission::Read
        },
    }
}

/// The methods with their handlers.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            m(
                "editor.matgraph_cleanup",
                "matgraph_cleanup",
                "Remove the nodes of the open graph or function that no output reads, directly or through other nodes (a function keeps its Input nodes), as one undo step; the toolbar's Clean up. dry_run lists them without removing. Refused for an instance, and for a document whose outputs are all unwired.",
                &const {
                    [p(
                        "dry_run",
                        "boolean",
                        false,
                        "List the nodes that would go without removing them (default false).",
                    )]
                },
                "{ removed, count, dry_run, revision, ok, errors }",
                true,
            ),
            matgraph_cleanup as Handler,
        ),
        (
            m(
                "editor.matgraph_ignored_outputs",
                "matgraph_ignored_outputs",
                "The surface outputs the open graph's shading does not read, as the canvas sink dims them: an unlit graph ignores metallic, roughness, normal, occlusion and emissive; an opaque one ignores alpha. Empty for a function tab.",
                &[],
                "{ ignored: [{ slot, why, reason, wired }] }",
                false,
            ),
            matgraph_ignored_outputs as Handler,
        ),
        (
            m(
                "editor.matgraph_texture_defaults",
                "matgraph_texture_defaults",
                "Give the texture sample wired into a data output (roughness, metallic, occlusion, normal) linear sampling and the output's channel (occlusion r, roughness g, metallic b through a Swizzle; normal through UnpackNormal), as one undo step. The texture stays sRGB when base_color or emissive samples it too. The canvas applies this after every wire into the sink, as its own undo step.",
                &const { [p("slot", "string", true, "The surface output.")] },
                "{ applied, slot, texture?, sample?, channel?, linear?, kept_srgb_for?, adapter?, revision, ok, errors }",
                true,
            ),
            matgraph_texture_defaults as Handler,
        ),
    ]
}

/// `editor.matgraph_cleanup`.
fn matgraph_cleanup(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let dry_run = match params.get("dry_run") {
        None => false,
        Some(Value::Bool(value)) => *value,
        Some(_) => {
            return Err(RpcError::new(
                regia_agent::protocol::INVALID_PARAMS,
                "invalid_params",
                "`dry_run` must be a boolean",
                "omit dry_run to clean up, or set it to true to preview without editing",
            ));
        }
    };
    let removed = if dry_run {
        let editor = open_editor(world)?;
        let mut doc = editor.doc.clone();
        tidy::cleanup_doc(&mut doc).map_err(refused)?
    } else {
        open_editor(world)?;
        tidy::cleanup(world).map_err(refused)?
    };
    let count = removed.len();
    Ok(edit_answer(
        world,
        json!({ "removed": removed, "count": count, "dry_run": dry_run }),
    ))
}

/// `editor.matgraph_ignored_outputs`.
fn matgraph_ignored_outputs(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    let editor = open_editor(world)?;
    let ignored: Vec<Value> = tidy::doc_ignored_outputs(&editor.doc)
        .into_iter()
        .map(|(slot, why)| {
            json!({
                "slot": slot,
                "why": why.name(),
                "reason": why.reason(),
                "wired": editor.doc.sink_get(slot).is_some(),
            })
        })
        .collect();
    Ok(json!({ "ignored": ignored }))
}

/// `editor.matgraph_texture_defaults`.
fn matgraph_texture_defaults(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let slot = required(params, "slot")?;
    if !regia_matgraph::SurfaceOutputs::SLOTS.contains(&slot) {
        return Err(refused(format!(
            "`{slot}` is not a surface output (the outputs: {})",
            regia_matgraph::SurfaceOutputs::SLOTS.join(", ")
        )));
    }
    open_editor(world)?;
    let out = match tidy::texture_defaults(world, slot).map_err(refused)? {
        Some(done) => json!({
            "applied": true,
            "slot": done.slot,
            "texture": done.texture,
            "sample": done.sample,
            "channel": done.channel.name(),
            "linear": done.linear,
            "kept_srgb_for": done.kept_srgb_for,
            "adapter": done.adapter,
        }),
        None => json!({ "applied": false, "slot": slot }),
    };
    Ok(edit_answer(world, out))
}
