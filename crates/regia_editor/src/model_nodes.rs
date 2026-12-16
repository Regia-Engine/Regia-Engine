// SPDX-License-Identifier: MPL-2.0
//! `editor.model_nodes`: the per-node view of a glTF/GLB ([`crate::mesh_source::load_gltf_model_nodes`])
//! over the agent protocol (`book/agents/model-nodes.md`). Each node of the default scene comes
//! back with its source identity (glTF node index, index path, parent, children), its local and
//! world transforms, its kind (mesh, collision, socket, empty), whether the filter left its mesh
//! out, its model-space bounds and its parts per material. Nothing is spawned; the file is read
//! on the CPU.

use std::sync::Arc;

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_core::math::{Mat4, Vec3};
use regia_ecs::prelude::*;
use regia_render::CpuMaterial;
use serde_json::{Value, json};

use crate::mesh_source::{GltfLoadOptions, LoadedModelNode, LoadedModelNodes, load_gltf_model_nodes};
use crate::viewport_agent::Handler;

/// `data.reason` when the file cannot be loaded (unreadable, refused, or no triangles left).
pub const REASON_MODEL_LOAD_FAILED: &str = "model_load_failed";
/// `data.reason` when `node` names a node that is not in the default scene.
pub const REASON_NODE_NOT_IN_SCENE: &str = "node_not_in_scene";

fn with_reason(mut error: RpcError, reason: &str) -> RpcError {
    if let Some(data) = error.data.as_mut().and_then(Value::as_object_mut) {
        data.insert("reason".into(), Value::String(reason.into()));
    }
    error
}

fn vec3(v: Vec3) -> Value {
    json!([v.x, v.y, v.z])
}

fn matrix(m: &Mat4) -> Value {
    json!(m.to_cols_array())
}

fn bounds(aabb: Option<(Vec3, Vec3)>) -> Value {
    aabb.map_or(
        Value::Null,
        |(min, max)| json!({ "min": vec3(min), "max": vec3(max) }),
    )
}

/// One node as `editor.model_nodes` returns it.
#[must_use]
pub fn node_json(node: &LoadedModelNode) -> Value {
    let parts: Vec<Value> = node
        .parts
        .iter()
        .map(|p| {
            let mesh = &p.part.mesh;
            json!({
                "material": p.part.material_name,
                "material_index": p.material_index,
                "triangles": mesh.indices.len() / 3,
                "vertices": mesh.vertices.len(),
                "bounds": bounds(mesh.vertices.iter().map(|v| Vec3::from_array(v.position)).fold(
                    None,
                    |acc: Option<(Vec3, Vec3)>, p| Some(acc.map_or((p, p), |(lo, hi)| (lo.min(p), hi.max(p)))),
                )),
            })
        })
        .collect();
    json!({
        "index": node.index,
        "name": node.name,
        "display_name": node.display_name,
        "index_path": node.index_path,
        "name_path": node.name_path,
        "parent": node.parent,
        "children": node.children,
        "depth": node.depth(),
        "kind": node.kind.as_str(),
        "mesh": node.mesh,
        "filtered": node.filtered,
        "mirrored": node.mirrored(),
        "local": matrix(&node.local),
        "world": matrix(&node.world),
        "bounds": bounds(node.aabb),
        "triangles": node.triangles(),
        "vertices": node.vertices(),
        "parts": parts,
    })
}

/// The whole view as `editor.model_nodes` returns it (`subtree`: only that node and its
/// descendants in `nodes`; `roots`, `sockets` and `totals` always cover the model).
#[must_use]
pub fn view_json(view: &LoadedModelNodes, subtree: Option<usize>) -> Value {
    let nodes: Vec<Value> = match subtree {
        Some(index) => view.subtree(index).map(node_json).collect(),
        None => view.nodes.iter().map(node_json).collect(),
    };
    json!({
        "roots": view.roots,
        "nodes": nodes,
        "sockets": view.sockets().map(|n| n.index).collect::<Vec<_>>(),
        "totals": {
            "nodes": view.nodes.len(),
            "triangles": view.triangles(),
            "vertices": view.nodes.iter().filter(|n| n.kind != crate::mesh_source::ModelNodeKind::Collision)
                .map(LoadedModelNode::vertices).sum::<usize>(),
            "collision_triangles": view.collision_triangles(),
            "bounds": { "min": vec3(view.aabb_min), "max": vec3(view.aabb_max) },
        },
    })
}

/// `editor.model_nodes`.
fn model_nodes(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let path = params
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::invalid_params("`path` is required"))?;
    let lod = match params.get("lod") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_u64()
                .and_then(|level| u32::try_from(level).ok())
                .ok_or_else(|| RpcError::wrong_type("lod", "a whole number (the LOD level to keep)"))?,
        ),
    };
    let keep_collision = match params.get("keep_collision") {
        None | Some(Value::Null) => false,
        Some(value) => value
            .as_bool()
            .ok_or_else(|| RpcError::wrong_type("keep_collision", "a boolean"))?,
    };
    let subtree = match params.get("node") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_u64()
                .and_then(|index| usize::try_from(index).ok())
                .ok_or_else(|| RpcError::wrong_type("node", "a glTF node index"))?,
        ),
    };
    let full = crate::mesh_source::agent_asset_path(world, "path", path)?;
    let keep = move |name: &str| {
        lod.is_none_or(|level| regia_asset_pipeline::parse_lod_name(name).is_none_or(|(_, l)| l == level))
    };
    let view = load_gltf_model_nodes(
        &full,
        &Arc::new(CpuMaterial::default()),
        &keep,
        GltfLoadOptions {
            keep_collision_nodes: keep_collision,
        },
    )
    .map_err(|err| {
        with_reason(
            RpcError::not_found(
                err,
                "check the path; glTF/GLB with triangles in its default scene",
            ),
            REASON_MODEL_LOAD_FAILED,
        )
    })?;
    if let Some(index) = subtree
        && view.node(index).is_none()
    {
        return Err(with_reason(
            RpcError::invalid_params(format!("node {index} is not in the default scene")),
            REASON_NODE_NOT_IN_SCENE,
        ));
    }
    let mut result = view_json(&view, subtree);
    result["path"] = Value::String(path.to_string());
    Ok(result)
}

/// The model-nodes agent surface.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.model_nodes",
            tool: "model_nodes",
            description: "Per-node view of a glTF/GLB (CPU only, nothing spawned): every node of the default \
            scene with its glTF node index (the stable key; names repeat or are missing), index path from \
            the scene root, parent and children, local and world matrices, kind (mesh, collision, socket, \
            empty), whether the LOD or collision filter left its mesh out, model-space bounds, and its \
            parts per material (triangles, vertices, bounds). Totals match the merged model the viewer \
            loads with the same filter. Reasons: model_load_failed, node_not_in_scene.",
            params: &[
                ParamSchema {
                    name: "path",
                    kind: "string",
                    required: true,
                    description: "Project-relative path of the .glb/.gltf.",
                },
                ParamSchema {
                    name: "lod",
                    kind: "integer",
                    required: false,
                    description: "Keep only this level of `<name>_LOD<n>` nodes (other nodes always kept). \
                    Default: every level.",
                },
                ParamSchema {
                    name: "keep_collision",
                    kind: "boolean",
                    required: false,
                    description: "Bake `collision_*` meshes as the collision layer. Default false.",
                },
                ParamSchema {
                    name: "node",
                    kind: "integer",
                    required: false,
                    description: "Only list this node (glTF index) and its descendants.",
                },
            ],
            result: "{ path, roots, nodes: [{ index, name, display_name, index_path, name_path, parent, \
            children, depth, kind, mesh, filtered, mirrored, local, world, bounds, triangles, vertices, \
            parts: [{ material, material_index, triangles, vertices, bounds }] }], sockets, totals: { nodes, \
            triangles, vertices, collision_triangles, bounds } }",
            mutating: false,
            permission: Permission::Read,
        },
        model_nodes as Handler,
    )]
}
