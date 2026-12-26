// SPDX-License-Identifier: MPL-2.0
//! Geometry graph protocol handlers sharing the editor's transactional document operations.

use super::{GeometryNodesEditor, evaluate, replace};
use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use regia_gen::geometry_graph::{Evaluation, Graph, GraphError, MAX_ASSET_BYTES, NodeId, NodeOp};
use serde_json::{Value, json};
use std::io::Read;

type Handler = fn(&mut World, &Value) -> Result<Value, RpcError>;
fn error(code: &str, message: impl Into<String>) -> RpcError {
    RpcError::new(INVALID_PARAMS, code, message, "See book/agents/geometry-nodes.md")
}
fn graph_error(e: GraphError) -> RpcError {
    error(e.code(), e.to_string())
}
fn text<'a>(params: &'a Value, key: &str) -> Result<&'a str, RpcError> {
    params
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| error("geonodes_invalid", format!("{key} must be a string")))
}
fn id(params: &Value, key: &str) -> Result<NodeId, RpcError> {
    params
        .get(key)
        .and_then(Value::as_u64)
        .and_then(|v| NodeId::try_from(v).ok())
        .ok_or_else(|| error("geonodes_invalid", format!("{key} must be a node id")))
}
fn document(world: &World) -> Result<Graph, RpcError> {
    world
        .get_resource::<GeometryNodesEditor>()
        .and_then(|s| s.document.clone())
        .ok_or_else(|| error("geonodes_no_graph", "Create or load a geometry graph first"))
}
fn commit(world: &mut World, graph: Graph) -> Result<Value, RpcError> {
    let before_revision = world
        .get_resource::<GeometryNodesEditor>()
        .map(|state| state.revision);
    replace(world, graph).map_err(graph_error)?;
    let changed = world
        .get_resource::<GeometryNodesEditor>()
        .map(|state| state.revision)
        != before_revision;
    Ok(json!({"changed":changed}))
}
fn create(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let sample = match params.get("sample") {
        None => false,
        Some(Value::Bool(value)) => *value,
        _ => return Err(error("geonodes_invalid", "sample must be a boolean")),
    };
    commit(
        world,
        if sample {
            Graph::scattered_rocks()
        } else {
            Graph::default()
        },
    )
}
fn add(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let mut graph = document(world)?;
    let op: NodeOp =
        serde_json::from_value(params["op"].clone()).map_err(|e| error("geonodes_invalid", e.to_string()))?;
    let position = match params.get("position") {
        Some(v) => serde_json::from_value(v.clone()).map_err(|e| error("geonodes_invalid", e.to_string()))?,
        None => [0.0; 2],
    };
    let node = graph.add(op, position).map_err(graph_error)?;
    replace(world, graph).map_err(graph_error)?;
    Ok(json!({"node":node}))
}
fn connect(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let mut graph = document(world)?;
    graph
        .connect(id(params, "from")?, id(params, "to")?, text(params, "input")?)
        .map_err(graph_error)?;
    commit(world, graph)
}
fn disconnect(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let mut graph = document(world)?;
    let node = id(params, "node")?;
    let n = graph
        .nodes
        .get_mut(&node)
        .ok_or_else(|| error("geonodes_connection", "unknown node"))?;
    if n.inputs.remove(text(params, "input")?).is_none() {
        return Err(error("geonodes_connection", "input is not connected"));
    }
    commit(world, graph)
}
fn set_params(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let mut graph = document(world)?;
    let node = id(params, "node")?;
    let entry = graph
        .nodes
        .get_mut(&node)
        .ok_or_else(|| error("geonodes_connection", "unknown node"))?;
    let fields = params["params"]
        .as_object()
        .ok_or_else(|| error("geonodes_invalid", "params must be an object"))?;
    let mut op = serde_json::to_value(&entry.op).map_err(|e| error("geonodes_invalid", e.to_string()))?;
    for (key, value) in fields {
        if key == "kind" || op.get(key).is_none() {
            return Err(error(
                "geonodes_invalid",
                format!("unknown or immutable parameter {key}"),
            ));
        }
        op[key] = value.clone();
    }
    entry.op = serde_json::from_value(op).map_err(|e| error("geonodes_invalid", e.to_string()))?;
    commit(world, graph)
}
fn set_output(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let mut graph = document(world)?;
    let node = id(params, "node")?;
    if !graph.nodes.contains_key(&node) {
        return Err(error("geonodes_connection", "unknown node"));
    }
    graph.output = node;
    commit(world, graph)
}
fn remove(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let mut graph = document(world)?;
    let node = id(params, "node")?;
    if graph.nodes.remove(&node).is_none() {
        return Err(error("geonodes_connection", "unknown node"));
    }
    for n in graph.nodes.values_mut() {
        n.inputs.retain(|_, source| *source != node);
    }
    if graph.output == node {
        graph.output = graph.nodes.last_key_value().map_or(0, |(&id, _)| id);
    }
    commit(world, graph)
}
pub(super) fn stats_json(result: &Evaluation) -> Value {
    let (vertices, triangles) = result
        .mesh()
        .map_or((0, 0), |m| (m.positions.len(), m.triangles.len()));
    json!({"hash":result.hash,"kind":result.value.socket_type(),"vertices":vertices,"triangles":triangles,"executed":result.executed,"cached":result.cached,"node_hashes":result.node_hashes})
}
fn run(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    document(world)?;
    evaluate(world).map(|r| stats_json(&r)).map_err(graph_error)
}
fn stats(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    world
        .get_resource::<GeometryNodesEditor>()
        .and_then(|s| s.result.as_ref())
        .map(stats_json)
        .ok_or_else(|| error("geonodes_not_evaluated", "Evaluate the current document first"))
}
fn get(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    serde_json::to_value(document(world)?).map_err(|e| error("geonodes_invalid", e.to_string()))
}
fn catalog(_world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    Ok(
        json!({"nodes":NodeOp::catalog().into_iter().map(|op|json!({"kind":op.kind(),"op":op,"output":op.output_type(),"inputs":op.inputs().iter().map(|s|json!({"name":s.name,"type":s.ty,"required":s.required})).collect::<Vec<_>>()})).collect::<Vec<_>>()}),
    )
}
fn load(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let path = regia_agent::req_path::project_file(world, "path", text(params, "path")?)?;
    if !path.to_string_lossy().ends_with(".geonodes.json") {
        return Err(error("geonodes_invalid", "path must end in .geonodes.json"));
    }
    let file = std::fs::File::open(path).map_err(|e| error("geonodes_io", e.to_string()))?;
    let mut bytes = Vec::new();
    file.take(MAX_ASSET_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| error("geonodes_io", e.to_string()))?;
    if bytes.len() > MAX_ASSET_BYTES {
        return Err(error("geonodes_limit", "asset bytes"));
    }
    let text = std::str::from_utf8(&bytes).map_err(|e| error("geonodes_invalid", e.to_string()))?;
    commit(world, Graph::from_json(text).map_err(graph_error)?)
}
fn save(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let path = text(params, "path")?;
    if !path.ends_with(".geonodes.json") {
        return Err(error("geonodes_invalid", "path must end in .geonodes.json"));
    }
    let resolved = regia_agent::req_path::project_path(world, "path", path)?;
    let encoded = document(world)?.to_json().map_err(graph_error)?;
    regia_procgen::pgout::write_atomic(&resolved, encoded.as_bytes())
        .map_err(|e| error("geonodes_io", e.to_string()))?;
    Ok(json!({"path":path,"bytes":encoded.len()}))
}
const fn p(name: &'static str, kind: &'static str, required: bool, description: &'static str) -> ParamSchema {
    ParamSchema {
        name,
        kind,
        required,
        description,
    }
}
/// One method row; a method that needs no more than read permission does not change the scene.
const fn schema(
    name: &'static str,
    tool: &'static str,
    description: &'static str,
    params: &'static [ParamSchema],
    result: &'static str,
    permission: Permission,
) -> MethodSchema {
    MethodSchema {
        name,
        tool,
        description,
        params,
        result,
        mutating: !matches!(permission, Permission::Read),
        permission,
    }
}
pub(crate) fn methods() -> Vec<(MethodSchema, Handler)> {
    const ROWS: [(MethodSchema, Handler); 13] = [
        (
            schema(
                "geonodes.create",
                "geonodes_create",
                "Create an empty geometry graph or the twelve-node scattered-rock sample.",
                &[p(
                    "sample",
                    "boolean",
                    false,
                    "Use the built-in terrain and rocks sample.",
                )],
                "{ changed }",
                Permission::EditScene,
            ),
            create,
        ),
        (
            schema(
                "geonodes.add_node",
                "geonodes_add_node",
                "Add a typed geometry node. The new node becomes the selected output.",
                &[
                    p("op", "object", true, "Operator from geonodes.catalog."),
                    p("position", "array", false, "Finite canvas [x,y]."),
                ],
                "{ node }",
                Permission::EditScene,
            ),
            add,
        ),
        (
            schema(
                "geonodes.connect",
                "geonodes_connect",
                "Connect compatible sockets; cycles and invalid types leave the graph unchanged.",
                &[
                    p("from", "integer", true, "Source node."),
                    p("to", "integer", true, "Target node."),
                    p("input", "string", true, "Target socket name."),
                ],
                "{ changed }",
                Permission::EditScene,
            ),
            connect,
        ),
        (
            schema(
                "geonodes.set_params",
                "geonodes_set_params",
                "Change literal node parameters as one global undo entry.",
                &[
                    p("node", "integer", true, "Node id."),
                    p(
                        "params",
                        "object",
                        true,
                        "Existing parameter fields to replace; kind is immutable.",
                    ),
                ],
                "{ changed }",
                Permission::EditScene,
            ),
            set_params,
        ),
        (
            schema(
                "geonodes.set_output",
                "geonodes_set_output",
                "Choose the node whose value is evaluated.",
                &[p("node", "integer", true, "Node id.")],
                "{ changed }",
                Permission::EditScene,
            ),
            set_output,
        ),
        (
            schema(
                "geonodes.remove_node",
                "geonodes_remove_node",
                "Remove a node and its incident wires.",
                &[p("node", "integer", true, "Node id.")],
                "{ changed }",
                Permission::EditScene,
            ),
            remove,
        ),
        (
            schema(
                "geonodes.disconnect",
                "geonodes_disconnect",
                "Disconnect one input.",
                &[
                    p("node", "integer", true, "Target node."),
                    p("input", "string", true, "Input socket."),
                ],
                "{ changed }",
                Permission::EditScene,
            ),
            disconnect,
        ),
        (
            schema(
                "geonodes.evaluate",
                "geonodes_evaluate",
                "Evaluate the output with the runtime cache; return content hash and exact executed/cached node IDs.",
                &[],
                "{ hash, kind, vertices, triangles, executed, cached, node_hashes }",
                Permission::Read,
            ),
            run,
        ),
        (
            schema(
                "geonodes.stats",
                "geonodes_stats",
                "Read the last evaluation; edits make it unavailable until evaluation.",
                &[],
                "{ hash, kind, vertices, triangles, executed, cached, node_hashes }",
                Permission::Read,
            ),
            stats,
        ),
        (
            schema(
                "geonodes.document",
                "geonodes_document",
                "Read the current versioned geometry graph.",
                &[],
                "{ version, nodes, output }",
                Permission::Read,
            ),
            get,
        ),
        (
            schema(
                "geonodes.catalog",
                "geonodes_catalog",
                "List typed sockets and default parameters of every geometry operator.",
                &[],
                "{ nodes }",
                Permission::Read,
            ),
            catalog,
        ),
        (
            schema(
                "geonodes.load",
                "geonodes_load",
                "Load a bounded project-relative .geonodes.json graph as one undo entry.",
                &[p("path", "string", true, "Project-relative asset path.")],
                "{ changed }",
                Permission::EditScene,
            ),
            load,
        ),
        (
            schema(
                "geonodes.save",
                "geonodes_save",
                "Atomically save the current graph to a project-relative .geonodes.json asset.",
                &[p("path", "string", true, "Project-relative output path.")],
                "{ path, bytes }",
                Permission::Assets,
            ),
            save,
        ),
    ];
    ROWS.to_vec()
}
