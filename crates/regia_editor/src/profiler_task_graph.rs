// SPDX-License-Identifier: MPL-2.0
//! `editor.profiler_task_graph`: one frame's task links, critical path and per-core
//! context switches (`docs/specs/83-prefab-profiler-volumes.md` § 4.6, ADR-15118).
//!
//! Read-only. The call does not move the Timeline tab's held frame and does not ask a
//! process source to poll. Edit and play read the in-process profiler. A process or
//! dev-build source uses a timeline snapshot the panel already holds.

use regia::telemetry::profile_capture::CaptureTimelineFrame;
use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::profiler_source::ProfilerView;
use crate::task_graph::{
    CoreRun, DEFAULT_MAX_TASK_NODES, MAX_TASK_NODES, TaskGraph, TaskGraphInput, TaskId, TaskLinkKind,
    TaskWait, build_task_graph, frame_has_span,
};
use crate::viewport_agent::Handler;

/// `editor.profiler_task_graph` and the read it shares with the panel.
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.profiler_task_graph",
            tool: "profiler_task_graph",
            description: "Read one frame's task graph for the Profiler source: each span is a node, nesting is a contains link, a same-thread happens-before is a follows link, and waits add caller-supplied predecessors. The critical path is the longest dependency chain by exclusive time. core_runs names per-core thread slices and produces context switches; with none, no core is inferred. Read-only: it does not move the held frame and does not start a process poll. A cycle sets cycle and leaves the path empty.",
            params: &[
                ParamSchema {
                    name: "frame",
                    kind: "integer",
                    required: false,
                    description: "Retained frame number. Absent reads the newest in-process frame, or the held snapshot for a process source.",
                },
                ParamSchema {
                    name: "max_nodes",
                    kind: "integer",
                    required: false,
                    description: "Most spans kept, 1-8192 (default 2000), in thread-index order then span order.",
                },
                ParamSchema {
                    name: "waits",
                    kind: "array",
                    required: false,
                    description: "Predecessor edges, at most 8192. Each object is predecessor_thread, predecessor_span, successor_thread, successor_span.",
                },
                ParamSchema {
                    name: "core_runs",
                    kind: "array",
                    required: false,
                    description: "Per-core slices, at most 8192. Each object is core, thread, start_ns, end_ns.",
                },
            ],
            result: "{ frame, truncated, cycle, schedule_recorded, critical_path_ns, critical_path: [{ thread, span }], nodes: [{ thread, span, name, thread_name, depth, start_ns, end_ns, exclusive_ns, layer, order, core }], links: [{ from: { thread, span }, to: { thread, span }, kind, on_critical_path }], switches: [{ core, at_ns, from_thread, to_thread }] }",
            mutating: false,
            permission: Permission::Read,
        },
        profiler_task_graph as Handler,
    )]
}

fn profiler_task_graph(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let frame_number = optional_u64(params, "frame", "profiler_bad_frame")?;
    let max_nodes = bounded(
        params,
        "max_nodes",
        DEFAULT_MAX_TASK_NODES,
        MAX_TASK_NODES,
        "profiler_bad_max_nodes",
    )?;
    let waits = match params.get("waits") {
        None | Some(Value::Null) => Vec::new(),
        Some(value) => parse_waits(value)?,
    };
    let core_runs = match params.get("core_runs") {
        None | Some(Value::Null) => Vec::new(),
        Some(value) => parse_core_runs(value)?,
    };
    let frame = load_frame(world, frame_number)?;
    for wait in &waits {
        if !frame_has_span(&frame, wait.predecessor) || !frame_has_span(&frame, wait.successor) {
            return Err(refused(
                "profiler_bad_waits",
                "a wait names a span that is not in this frame",
            ));
        }
    }
    let graph = build_task_graph(&TaskGraphInput {
        frame: &frame,
        waits: &waits,
        core_runs: &core_runs,
        max_nodes,
    });
    Ok(graph_json(&frame, &graph))
}

fn load_frame(world: &World, frame: Option<u64>) -> Result<CaptureTimelineFrame, RpcError> {
    let kind = world
        .get_resource::<ProfilerView>()
        .map(|view| view.source().kind())
        .unwrap_or("edit");
    match kind {
        "process" | "remote" => held_snapshot(world, frame),
        _ => in_process_frame(world, kind == "pie", frame),
    }
}

fn in_process_frame(world: &World, play: bool, frame: Option<u64>) -> Result<CaptureTimelineFrame, RpcError> {
    let Some(profiler) = world
        .get_resource::<regia::Profiler>()
        .map(|profiler| profiler.0.clone())
    else {
        return Err(refused("profiler_no_timeline", "no frame profiler is installed"));
    };
    if !profiler.timeline_enabled() {
        return Err(refused("profiler_no_timeline", "Record timeline is off"));
    }
    let Some(recorded) = profiler.timeline_frame(frame) else {
        return Err(match frame {
            Some(number) => refused(
                "profiler_bad_frame",
                format!("frame {number} is not in the history"),
            ),
            None => refused("profiler_no_timeline", "no frame recorded yet"),
        });
    };
    let whole = CaptureTimelineFrame::from_frame(&recorded);
    Ok(crate::thread_timeline::split_timeline(&whole, play))
}

fn held_snapshot(world: &World, frame: Option<u64>) -> Result<CaptureTimelineFrame, RpcError> {
    let snapshot = world
        .get_resource::<ProfilerView>()
        .and_then(|view| view.worker().map(|worker| worker.snapshot()));
    let Some(snapshot) = snapshot else {
        return Err(refused(
            "profiler_no_timeline",
            "no timeline snapshot is held for this source",
        ));
    };
    let Some(timeline) = snapshot.timeline else {
        let message = snapshot
            .timeline_error
            .clone()
            .unwrap_or_else(|| "no timeline snapshot is held for this source".to_owned());
        return Err(refused("profiler_no_timeline", message));
    };
    if let Some(number) = frame
        && timeline.number != number
    {
        return Err(refused(
            "profiler_bad_frame",
            format!("frame {number} is not the held timeline snapshot"),
        ));
    }
    Ok(timeline.as_ref().clone())
}

fn graph_json(frame: &CaptureTimelineFrame, graph: &TaskGraph) -> Value {
    json!({
        "frame": frame.number,
        "truncated": graph.truncated,
        "cycle": graph.cycle,
        "schedule_recorded": graph.schedule_recorded,
        "critical_path_ns": graph.critical_path_ns,
        "critical_path": graph.critical_path.iter().map(|id| id_json(*id)).collect::<Vec<_>>(),
        "nodes": graph.nodes.iter().map(|node| json!({
            "thread": node.id.thread,
            "span": node.id.span,
            "name": node.name,
            "thread_name": node.thread_name,
            "depth": node.depth,
            "start_ns": node.start_ns,
            "end_ns": node.end_ns,
            "exclusive_ns": node.exclusive_ns,
            "layer": node.layer,
            "order": node.order,
            "core": node.core,
        })).collect::<Vec<_>>(),
        "links": graph.links.iter().map(|link| json!({
            "from": id_json(link.from),
            "to": id_json(link.to),
            "kind": kind_name(link.kind),
            "on_critical_path": link.on_critical_path,
        })).collect::<Vec<_>>(),
        "switches": graph.switches.iter().map(|switch| json!({
            "core": switch.core,
            "at_ns": switch.at_ns,
            "from_thread": switch.from_thread,
            "to_thread": switch.to_thread,
        })).collect::<Vec<_>>(),
    })
}

fn id_json(id: TaskId) -> Value {
    json!({ "thread": id.thread, "span": id.span })
}

fn kind_name(kind: TaskLinkKind) -> &'static str {
    match kind {
        TaskLinkKind::Contains => "contains",
        TaskLinkKind::Follows => "follows",
        TaskLinkKind::Waits => "waits",
    }
}

fn optional_u64(params: &Value, key: &str, code: &'static str) -> Result<Option<u64>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .map(Some)
            .ok_or_else(|| refused(code, format!("`{key}` must be an integer"))),
    }
}

fn bounded(
    params: &Value,
    key: &str,
    default: usize,
    max: usize,
    code: &'static str,
) -> Result<usize, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(value) => value
            .as_u64()
            .and_then(|number| usize::try_from(number).ok())
            .filter(|number| (1..=max).contains(number))
            .ok_or_else(|| refused(code, format!("`{key}` must be an integer in 1..={max}"))),
    }
}

fn parse_waits(value: &Value) -> Result<Vec<TaskWait>, RpcError> {
    let Some(items) = value.as_array() else {
        return Err(refused("profiler_bad_waits", "`waits` must be an array"));
    };
    if items.len() > MAX_TASK_NODES {
        return Err(refused(
            "profiler_bad_waits",
            format!("`waits` is longer than {MAX_TASK_NODES}"),
        ));
    }
    let mut waits = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        if !item.is_object() {
            return Err(refused(
                "profiler_bad_waits",
                format!("waits[{index}] must be an object"),
            ));
        }
        let predecessor = TaskId {
            thread: required_u32(item, "predecessor_thread", index, "profiler_bad_waits")?,
            span: required_u32(item, "predecessor_span", index, "profiler_bad_waits")?,
        };
        let successor = TaskId {
            thread: required_u32(item, "successor_thread", index, "profiler_bad_waits")?,
            span: required_u32(item, "successor_span", index, "profiler_bad_waits")?,
        };
        if predecessor == successor {
            return Err(refused(
                "profiler_bad_waits",
                format!("waits[{index}] must name two different spans"),
            ));
        }
        waits.push(TaskWait {
            predecessor,
            successor,
        });
    }
    Ok(waits)
}

fn parse_core_runs(value: &Value) -> Result<Vec<CoreRun>, RpcError> {
    let Some(items) = value.as_array() else {
        return Err(refused("profiler_bad_core_runs", "`core_runs` must be an array"));
    };
    if items.len() > MAX_TASK_NODES {
        return Err(refused(
            "profiler_bad_core_runs",
            format!("`core_runs` is longer than {MAX_TASK_NODES}"),
        ));
    }
    let mut runs = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        if !item.is_object() {
            return Err(refused(
                "profiler_bad_core_runs",
                format!("core_runs[{index}] must be an object"),
            ));
        }
        let start_ns = required_u64(item, "start_ns", index, "profiler_bad_core_runs")?;
        let end_ns = required_u64(item, "end_ns", index, "profiler_bad_core_runs")?;
        if end_ns < start_ns {
            return Err(refused(
                "profiler_bad_core_runs",
                format!("core_runs[{index}] ends before it starts"),
            ));
        }
        runs.push(CoreRun {
            core: required_u16(item, "core", index)?,
            thread: required_u32(item, "thread", index, "profiler_bad_core_runs")?,
            start_ns,
            end_ns,
        });
    }
    Ok(runs)
}

fn required_u32(item: &Value, key: &str, index: usize, code: &'static str) -> Result<u32, RpcError> {
    item.get(key)
        .and_then(Value::as_u64)
        .and_then(|number| u32::try_from(number).ok())
        .ok_or_else(|| {
            let limit = u32::MAX;
            refused(code, format!("[{index}].{key} must be an integer in 0..={limit}"))
        })
}

fn required_u64(item: &Value, key: &str, index: usize, code: &'static str) -> Result<u64, RpcError> {
    item.get(key).and_then(Value::as_u64).ok_or_else(|| {
        let limit = u64::MAX;
        refused(code, format!("[{index}].{key} must be an integer in 0..={limit}"))
    })
}

fn required_u16(item: &Value, key: &str, index: usize) -> Result<u16, RpcError> {
    item.get(key)
        .and_then(Value::as_u64)
        .and_then(|number| u16::try_from(number).ok())
        .ok_or_else(|| {
            let limit = u16::MAX;
            refused(
                "profiler_bad_core_runs",
                format!("[{index}].{key} must be an integer in 0..={limit}"),
            )
        })
}

fn refused(code: &'static str, message: impl Into<String>) -> RpcError {
    RpcError::new(INVALID_PARAMS, code, message, "see book/agents/profiler.md")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing_subscriber::layer::SubscriberExt;

    fn handler(name: &str) -> Handler {
        methods()
            .into_iter()
            .find(|(schema, _)| schema.name == name)
            .map(|(_, handler)| handler)
            .expect(name)
    }

    /// The editor method returns the frame's containment links and the caller's context switches.
    #[test]
    fn editor_profiler_task_graph_returns_the_frames_task_links() {
        let mut world = World::new();
        let profiler = regia_core::profiling::FrameProfiler::new();
        profiler.set_timeline_enabled(true);
        world.insert_resource(regia::Profiler(profiler.clone()));
        world.insert_resource(regia::telemetry::SpanProfiler(profiler.clone()));
        let dispatch = tracing::Dispatch::new(tracing_subscriber::registry().with(profiler.clone()));
        tracing::dispatcher::with_default(&dispatch, || {
            let _root = tracing::info_span!("graph_root").entered();
            let _leaf = tracing::info_span!("graph_leaf").entered();
            drop(_leaf);
            drop(_root);
            profiler.end_frame();
        });

        let answer = handler("editor.profiler_task_graph")(
            &mut world,
            &json!({
                "core_runs": [
                    { "core": 0, "thread": 1, "start_ns": 0, "end_ns": 20 },
                    { "core": 0, "thread": 2, "start_ns": 20, "end_ns": 40 }
                ]
            }),
        )
        .expect("editor.profiler_task_graph");

        let nodes = answer["nodes"].as_array().expect("nodes");
        let root = nodes
            .iter()
            .find(|node| node["name"] == "graph_root")
            .expect("graph_root");
        let leaf = nodes
            .iter()
            .find(|node| node["name"] == "graph_leaf")
            .expect("graph_leaf");
        let links = answer["links"].as_array().expect("links");
        assert!(links.iter().any(|link| {
            link["kind"] == "contains"
                && link["from"]["thread"] == root["thread"]
                && link["from"]["span"] == root["span"]
                && link["to"]["thread"] == leaf["thread"]
                && link["to"]["span"] == leaf["span"]
        }));
        assert_eq!(answer["cycle"], false);
        assert_eq!(answer["schedule_recorded"], true);
        let switches = answer["switches"].as_array().expect("switches");
        assert_eq!(switches.len(), 1);
        assert_eq!(switches[0]["core"], 0);
        assert_eq!(switches[0]["at_ns"], 20);
        assert_eq!(switches[0]["from_thread"], 1);
        assert_eq!(switches[0]["to_thread"], 2);
        assert!(
            answer["critical_path"]
                .as_array()
                .is_some_and(|path| !path.is_empty())
        );
    }

    /// A `max_nodes` outside 1..=8192 is refused before a frame is read.
    #[test]
    fn editor_profiler_task_graph_refuses_a_bad_max_nodes() {
        let mut world = World::new();
        let error = handler("editor.profiler_task_graph")(&mut world, &json!({ "max_nodes": 0 }))
            .expect_err("max_nodes 0");
        assert_eq!(
            error.data.as_ref().and_then(|data| data["code"].as_str()),
            Some("profiler_bad_max_nodes")
        );
    }
}
