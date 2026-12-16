// SPDX-License-Identifier: MPL-2.0
//! Task dependency graph for one captured profiler frame (ADR-15118,
//! `docs/specs/83-prefab-profiler-volumes.md` § 4.6).
//!
//! Nesting becomes a `contains` link and is not a critical-path edge. Same-thread
//! happens-before becomes a `follows` link. Two spans at one timestamp keep a single
//! follows edge, from the lower span index. Caller-supplied waits join the path only
//! when the predecessor has already ended. The longest path uses `petgraph`'s
//! topological sort. A cycle drops a depth-first back edge and leaves the path empty.
//! Per-core runs are an input: this module does not record them.

use std::collections::{HashMap, HashSet};

use petgraph::algo::toposort;
use petgraph::graph::{DiGraph, NodeIndex};
use regia::telemetry::profile_capture::{CaptureSpan, CaptureTimelineFrame};
use regia_core::profiling::MAX_TIMELINE_SPANS_PER_FRAME;

use crate::task_graph_layout::{self, NodePlace};

/// Default node cap for one frame's task graph.
pub const DEFAULT_MAX_TASK_NODES: usize = 2_000;

/// Hard node cap. It matches one frame's timeline span cap.
pub const MAX_TASK_NODES: usize = MAX_TIMELINE_SPANS_PER_FRAME;

/// One span in one frame: the profiler's thread index and the span's position on that thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TaskId {
    /// `CaptureThread::index` for the thread that recorded the span.
    pub thread: u32,
    /// Position of the span in that thread's span list.
    pub span: u32,
}

/// How two tasks are linked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskLinkKind {
    /// The source span is the nesting parent of the target on the same thread.
    Contains,
    /// The source ends at or before the target starts, on the same thread, and is not an ancestor.
    Follows,
    /// The caller named the source as a predecessor the target waits for.
    Waits,
}

/// One directed link.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TaskLink {
    /// The predecessor, or the nesting parent.
    pub from: TaskId,
    /// The successor, or the nested span.
    pub to: TaskId,
    /// Which relation this edge is.
    pub kind: TaskLinkKind,
    /// Whether `from` is immediately followed by `to` on the chosen critical path.
    pub on_critical_path: bool,
}

/// One task node, with the layout coordinates a later panel can draw.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskNode {
    /// Stable id inside this frame.
    pub id: TaskId,
    /// Span name.
    pub name: String,
    /// Thread name as the timeline recorded it.
    pub thread_name: String,
    /// Nesting depth on the thread (0 is a root).
    pub depth: u16,
    /// Enter, ns from the frame start.
    pub start_ns: u64,
    /// Exit, ns from the frame start.
    pub end_ns: u64,
    /// Inclusive duration minus the inclusive durations of direct `contains` children.
    /// Saturates at 0 when those children overlap.
    pub exclusive_ns: u64,
    /// Earliest feasible dependency rank.
    pub layer: u32,
    /// Left-to-right index among the real nodes of [`Self::layer`].
    pub order: u32,
    /// Core with the largest overlap of this span's thread, when a schedule was supplied.
    pub core: Option<u16>,
}

/// One slice of a thread running on a core. The caller supplies these; the profiler does not record them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CoreRun {
    /// Core index chosen by the caller.
    pub core: u16,
    /// Thread index (`TaskId::thread`) that ran.
    pub thread: u32,
    /// Slice start, ns from the frame start.
    pub start_ns: u64,
    /// Slice end, ns from the frame start. A slice with `end_ns < start_ns` is ignored.
    pub end_ns: u64,
}

/// A thread change on one core, at the later slice's start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContextSwitch {
    /// Core the two slices share.
    pub core: u16,
    /// Start of the later slice.
    pub at_ns: u64,
    /// Thread that was running on the earlier slice.
    pub from_thread: u32,
    /// Thread that starts at `at_ns`.
    pub to_thread: u32,
}

/// A caller-supplied wait. The successor cannot start until the predecessor has ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TaskWait {
    /// Task that must end first.
    pub predecessor: TaskId,
    /// Task that waits.
    pub successor: TaskId,
}

/// Inputs of one build. Borrows the captured frame; waits and core runs are optional.
pub struct TaskGraphInput<'a> {
    /// The frame whose spans become nodes.
    pub frame: &'a CaptureTimelineFrame,
    /// Extra happens-before edges. Unknown ids are skipped.
    pub waits: &'a [TaskWait],
    /// Per-core slices. Empty means the schedule was not recorded.
    pub core_runs: &'a [CoreRun],
    /// Most nodes to keep, in thread-index order then span order. Zero keeps nothing.
    pub max_nodes: usize,
}

/// One frame's task graph.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TaskGraph {
    /// Kept spans, in thread-index order then span order.
    pub nodes: Vec<TaskNode>,
    /// `contains`, then `follows`, then `waits` in the caller's order.
    pub links: Vec<TaskLink>,
    /// Nodes of the longest dependency path, first to last. Empty when `cycle` is set.
    pub critical_path: Vec<TaskId>,
    /// Sum of [`TaskNode::exclusive_ns`] along [`Self::critical_path`].
    pub critical_path_ns: u64,
    /// Context switches, ordered by core, then time, then thread.
    pub switches: Vec<ContextSwitch>,
    /// A dependency edge closed a cycle and was dropped. The path is empty in that case.
    pub cycle: bool,
    /// The frame had more spans than `max_nodes`.
    pub truncated: bool,
    /// `core_runs` was non-empty. False means no core was inferred.
    pub schedule_recorded: bool,
}

/// Builds the task graph for one frame.
///
/// The build is on demand (an agent call, not a per-frame editor tick). A frame at the span
/// cap is large enough to exceed a tenth of a millisecond, so the whole build sits in one span.
#[must_use]
pub fn build_task_graph(input: &TaskGraphInput<'_>) -> TaskGraph {
    let _span = tracing::info_span!("profiler_task_graph").entered();
    assemble(input)
}

struct RawNode {
    id: TaskId,
    name: String,
    thread_name: String,
    depth: u16,
    start_ns: u64,
    end_ns: u64,
    /// Which captured thread this span came from, so same-index threads stay separate.
    slot: usize,
}

struct DraftLink {
    from: usize,
    to: usize,
    kind: TaskLinkKind,
}

fn assemble(input: &TaskGraphInput<'_>) -> TaskGraph {
    let (raw, truncated) = collect_nodes(input.frame, input.max_nodes);
    let node_count = raw.len();
    let mut parent = vec![None; node_count];
    let mut drafts: Vec<DraftLink> = Vec::new();
    for group in groups_by_slot(&raw) {
        link_thread(&raw, &group, &mut parent, &mut drafts);
    }
    let index_of = index_by_id(&raw);
    append_waits(&index_of, input.waits, &mut drafts);
    let exclusive = exclusive_weights(&raw, &parent);
    let path_edges = path_edges_of(&raw, &drafts);
    let (dag, cycle) = reduce_to_dag(node_count, path_edges);
    let (path, path_ns) = if cycle {
        (Vec::new(), 0)
    } else {
        longest_path(node_count, &dag, &exclusive).unwrap_or_else(|| (Vec::new(), 0))
    };
    let on_path: HashSet<(usize, usize)> = path.windows(2).map(|pair| (pair[0], pair[1])).collect();
    let places = task_graph_layout::place_nodes(node_count, &dag);
    let schedule_recorded = !input.core_runs.is_empty();
    let switches = if schedule_recorded {
        context_switches(input.core_runs)
    } else {
        Vec::new()
    };
    let nodes = raw
        .iter()
        .enumerate()
        .map(|(index, node)| {
            let place = places
                .get(index)
                .copied()
                .unwrap_or(NodePlace { layer: 0, order: 0 });
            TaskNode {
                id: node.id,
                name: node.name.clone(),
                thread_name: node.thread_name.clone(),
                depth: node.depth,
                start_ns: node.start_ns,
                end_ns: node.end_ns,
                exclusive_ns: exclusive.get(index).copied().unwrap_or(0),
                layer: place.layer,
                order: place.order,
                core: if schedule_recorded {
                    core_of(node, input.core_runs)
                } else {
                    None
                },
            }
        })
        .collect();
    let links = drafts
        .iter()
        .filter_map(|draft| {
            Some(TaskLink {
                from: raw.get(draft.from)?.id,
                to: raw.get(draft.to)?.id,
                kind: draft.kind,
                on_critical_path: !cycle && on_path.contains(&(draft.from, draft.to)),
            })
        })
        .collect();
    let critical_path = path
        .iter()
        .filter_map(|&index| raw.get(index).map(|node| node.id))
        .collect();
    TaskGraph {
        nodes,
        links,
        critical_path,
        critical_path_ns: path_ns,
        switches,
        cycle,
        truncated,
        schedule_recorded,
    }
}

fn collect_nodes(frame: &CaptureTimelineFrame, max_nodes: usize) -> (Vec<RawNode>, bool) {
    let mut order: Vec<usize> = (0..frame.threads.len()).collect();
    order.sort_by_key(|&index| (frame.threads[index].index, index));
    let mut raw = Vec::new();
    let mut truncated = false;
    for (slot, &thread_index) in order.iter().enumerate() {
        let thread = &frame.threads[thread_index];
        for (span_index, span) in thread.spans.iter().enumerate() {
            if raw.len() >= max_nodes {
                truncated = true;
                return (raw, truncated);
            }
            let Ok(span_id) = u32::try_from(span_index) else {
                truncated = true;
                continue;
            };
            raw.push(raw_node(thread.index, span_id, &thread.name, span, slot));
        }
    }
    (raw, truncated)
}

fn raw_node(thread: u32, span_id: u32, thread_name: &str, span: &CaptureSpan, slot: usize) -> RawNode {
    RawNode {
        id: TaskId {
            thread,
            span: span_id,
        },
        name: span.name.clone(),
        thread_name: thread_name.to_owned(),
        depth: span.depth,
        start_ns: span.start_ns,
        end_ns: span.end_ns,
        slot,
    }
}

fn groups_by_slot(nodes: &[RawNode]) -> Vec<Vec<usize>> {
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for (index, node) in nodes.iter().enumerate() {
        if groups.len() <= node.slot {
            groups.resize_with(node.slot + 1, Vec::new);
        }
        groups[node.slot].push(index);
    }
    groups
}

/// Nesting parent and same-thread happens-before, for one captured thread.
fn link_thread(
    nodes: &[RawNode],
    group: &[usize],
    parent: &mut [Option<usize>],
    drafts: &mut Vec<DraftLink>,
) {
    let mut ordered = group.to_vec();
    ordered.sort_by_key(|&index| {
        let node = &nodes[index];
        (node.start_ns, node.depth, node.end_ns, node.id.span)
    });
    let mut open: Vec<usize> = Vec::new();
    for &index in &ordered {
        let node = &nodes[index];
        while let Some(&top) = open.last() {
            let ended = nodes[top].end_ns < node.start_ns;
            let not_outer = nodes[top].depth >= node.depth;
            if ended || not_outer {
                open.pop();
            } else {
                break;
            }
        }
        if node.depth > 0
            && let Some(&top) = open.last()
        {
            parent[index] = Some(top);
            drafts.push(DraftLink {
                from: top,
                to: index,
                kind: TaskLinkKind::Contains,
            });
        }
        open.push(index);
    }
    for &index in group {
        if let Some(pred) = follows_predecessor(nodes, group, parent, index) {
            drafts.push(DraftLink {
                from: pred,
                to: index,
                kind: TaskLinkKind::Follows,
            });
        }
    }
}

fn follows_predecessor(
    nodes: &[RawNode],
    group: &[usize],
    parent: &[Option<usize>],
    index: usize,
) -> Option<usize> {
    let node = &nodes[index];
    let mut best: Option<usize> = None;
    for &other in group {
        if other == index {
            continue;
        }
        let candidate = &nodes[other];
        if candidate.end_ns > node.start_ns {
            continue;
        }
        if is_ancestor(parent, other, index) {
            continue;
        }
        // Two spans that each end at the other's start are the same instant. Keep the
        // edge from the lower span index only, so the pair is not a cycle.
        if node.end_ns <= candidate.start_ns && node.id.span < candidate.id.span {
            continue;
        }
        let replace = match best {
            None => true,
            Some(current) => {
                let kept = &nodes[current];
                (candidate.end_ns, candidate.id.span) > (kept.end_ns, kept.id.span)
            }
        };
        if replace {
            best = Some(other);
        }
    }
    best
}

fn is_ancestor(parent: &[Option<usize>], maybe: usize, mut node: usize) -> bool {
    let mut guard = 0usize;
    while let Some(next) = parent.get(node).copied().flatten() {
        if next == maybe {
            return true;
        }
        node = next;
        guard += 1;
        if guard > parent.len() {
            break;
        }
    }
    false
}

fn index_by_id(nodes: &[RawNode]) -> HashMap<TaskId, usize> {
    nodes
        .iter()
        .enumerate()
        .map(|(index, node)| (node.id, index))
        .collect()
}

fn append_waits(index_of: &HashMap<TaskId, usize>, waits: &[TaskWait], drafts: &mut Vec<DraftLink>) {
    for wait in waits {
        if wait.predecessor == wait.successor {
            continue;
        }
        let Some(&from) = index_of.get(&wait.predecessor) else {
            continue;
        };
        let Some(&to) = index_of.get(&wait.successor) else {
            continue;
        };
        if from == to {
            continue;
        }
        drafts.push(DraftLink {
            from,
            to,
            kind: TaskLinkKind::Waits,
        });
    }
}

fn exclusive_weights(nodes: &[RawNode], parent: &[Option<usize>]) -> Vec<u64> {
    let mut child_sum = vec![0u64; nodes.len()];
    for (index, node) in nodes.iter().enumerate() {
        if let Some(parent_index) = parent.get(index).copied().flatten() {
            child_sum[parent_index] = child_sum[parent_index].saturating_add(inclusive(node));
        }
    }
    nodes
        .iter()
        .enumerate()
        .map(|(index, node)| inclusive(node).saturating_sub(child_sum[index]))
        .collect()
}

fn inclusive(node: &RawNode) -> u64 {
    node.end_ns.saturating_sub(node.start_ns)
}

/// Dependency edges: every `follows`, plus a `waits` whose predecessor has already ended.
fn path_edges_of(nodes: &[RawNode], drafts: &[DraftLink]) -> Vec<(usize, usize)> {
    let mut edges = Vec::new();
    for draft in drafts {
        let keep = match draft.kind {
            TaskLinkKind::Contains => false,
            TaskLinkKind::Follows => true,
            TaskLinkKind::Waits => nodes[draft.from].end_ns <= nodes[draft.to].start_ns,
        };
        if keep {
            edges.push((draft.from, draft.to));
        }
    }
    edges.sort_unstable();
    edges.dedup();
    edges
}

/// Drops one DFS back edge per remaining cycle. Other edges stay. `petgraph`'s
/// topological sort then runs on the DAG for the longest path.
fn reduce_to_dag(node_count: usize, edges: Vec<(usize, usize)>) -> (Vec<(usize, usize)>, bool) {
    task_graph_layout::without_closing_edges(node_count, &edges)
}

/// Longest path by exclusive weight. Ties prefer fewer nodes, then the smaller node index.
fn longest_path(node_count: usize, edges: &[(usize, usize)], weight: &[u64]) -> Option<(Vec<usize>, u64)> {
    if node_count == 0 {
        return Some((Vec::new(), 0));
    }
    let mut graph: DiGraph<(), ()> = DiGraph::with_capacity(node_count, edges.len());
    let ids: Vec<NodeIndex> = (0..node_count).map(|_| graph.add_node(())).collect();
    for &(from, to) in edges {
        if let (Some(&source), Some(&target)) = (ids.get(from), ids.get(to)) {
            graph.add_edge(source, target, ());
        }
    }
    let order = toposort(&graph, None).ok()?;
    let mut dist = weight.to_vec();
    if dist.len() < node_count {
        dist.resize(node_count, 0);
    }
    let mut hops = vec![1u32; node_count];
    let mut pred: Vec<Option<usize>> = vec![None; node_count];
    for node in order {
        let index = node.index();
        let outgoing: Vec<usize> = graph.neighbors(node).map(|next| next.index()).collect();
        for target in outgoing {
            let candidate = dist[index].saturating_add(weight.get(target).copied().unwrap_or(0));
            let hop_count = hops[index].saturating_add(1);
            if relaxes(
                candidate,
                hop_count,
                index,
                dist[target],
                hops[target],
                pred[target],
            ) {
                dist[target] = candidate;
                hops[target] = hop_count;
                pred[target] = Some(index);
            }
        }
    }
    let mut best = 0usize;
    for index in 1..node_count {
        if better_end(index, best, &dist, &hops) {
            best = index;
        }
    }
    let path = walk_path(&pred, best);
    Some((path, dist[best]))
}

fn relaxes(
    candidate: u64,
    hop_count: u32,
    from: usize,
    current: u64,
    current_hops: u32,
    current_pred: Option<usize>,
) -> bool {
    if candidate > current {
        return true;
    }
    if candidate < current {
        return false;
    }
    if hop_count < current_hops {
        return true;
    }
    if hop_count > current_hops {
        return false;
    }
    match current_pred {
        Some(pred) => from < pred,
        None => true,
    }
}

fn better_end(index: usize, best: usize, dist: &[u64], hops: &[u32]) -> bool {
    dist[index] > dist[best]
        || (dist[index] == dist[best] && hops[index] < hops[best])
        || (dist[index] == dist[best] && hops[index] == hops[best] && index < best)
}

fn walk_path(pred: &[Option<usize>], end: usize) -> Vec<usize> {
    let mut reversed = vec![end];
    let mut guard = 0usize;
    while let Some(&node) = reversed.last() {
        let Some(next) = pred.get(node).copied().flatten() else {
            break;
        };
        reversed.push(next);
        guard += 1;
        if guard > pred.len() {
            break;
        }
    }
    reversed.reverse();
    reversed
}

/// Consecutive slices on one core whose threads differ. Ordered by core, start, then thread.
pub fn context_switches(runs: &[CoreRun]) -> Vec<ContextSwitch> {
    let mut ordered: Vec<&CoreRun> = runs.iter().filter(|run| run.end_ns >= run.start_ns).collect();
    ordered.sort_by_key(|run| (run.core, run.start_ns, run.thread, run.end_ns));
    let mut switches = Vec::new();
    let mut previous: Option<&CoreRun> = None;
    for run in ordered {
        if let Some(earlier) = previous
            && earlier.core == run.core
            && earlier.thread != run.thread
        {
            switches.push(ContextSwitch {
                core: run.core,
                at_ns: run.start_ns,
                from_thread: earlier.thread,
                to_thread: run.thread,
            });
        }
        previous = Some(run);
    }
    switches
}

fn core_of(node: &RawNode, runs: &[CoreRun]) -> Option<u16> {
    let mut best: Option<(u64, u16)> = None;
    for run in runs {
        if run.thread != node.id.thread || run.end_ns < run.start_ns {
            continue;
        }
        let overlap = overlap_ns(node.start_ns, node.end_ns, run.start_ns, run.end_ns);
        if overlap == 0 {
            continue;
        }
        let replace = match best {
            None => true,
            Some((kept_overlap, kept_core)) => {
                overlap > kept_overlap || (overlap == kept_overlap && run.core < kept_core)
            }
        };
        if replace {
            best = Some((overlap, run.core));
        }
    }
    best.map(|(_, core)| core)
}

fn overlap_ns(start: u64, end: u64, run_start: u64, run_end: u64) -> u64 {
    let from = start.max(run_start);
    let to = end.min(run_end);
    to.saturating_sub(from)
}

/// Whether `id` names a span in `frame` (before the node cap drops later spans).
#[must_use]
pub fn frame_has_span(frame: &CaptureTimelineFrame, id: TaskId) -> bool {
    frame.threads.iter().any(|thread| {
        thread.index == id.thread && usize::try_from(id.span).is_ok_and(|index| index < thread.spans.len())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia::telemetry::profile_capture::{CaptureSpan, CaptureThread};

    fn span(name: &str, start: u64, end: u64, depth: u16) -> CaptureSpan {
        CaptureSpan {
            name: name.to_owned(),
            start_ns: start,
            end_ns: end,
            depth,
        }
    }

    fn thread(index: u32, spans: Vec<CaptureSpan>) -> CaptureThread {
        CaptureThread {
            index,
            name: format!("t{index}"),
            spans,
        }
    }

    fn frame(threads: Vec<CaptureThread>) -> CaptureTimelineFrame {
        CaptureTimelineFrame {
            number: 7,
            frame_ns: 100,
            dropped: 0,
            threads,
        }
    }

    fn build(frame: &CaptureTimelineFrame, waits: &[TaskWait], runs: &[CoreRun]) -> TaskGraph {
        build_task_graph(&TaskGraphInput {
            frame,
            waits,
            core_runs: runs,
            max_nodes: 64,
        })
    }

    fn link_kind(graph: &TaskGraph, kind: TaskLinkKind) -> Vec<&TaskLink> {
        graph.links.iter().filter(|link| link.kind == kind).collect()
    }

    /// A frame's nested spans are containment links, and a later sibling follows the earlier one.
    #[test]
    fn task_links_for_a_frame() {
        let frame = frame(vec![thread(
            0,
            vec![
                span("parent", 0, 100, 0),
                span("early", 0, 10, 1),
                span("late", 50, 80, 1),
            ],
        )]);
        let graph = build(&frame, &[], &[]);
        assert!(!graph.truncated);
        assert!(!graph.schedule_recorded);
        assert!(graph.switches.is_empty());
        assert!(!graph.cycle);
        let contains = link_kind(&graph, TaskLinkKind::Contains);
        assert_eq!(contains.len(), 2);
        assert!(
            contains
                .iter()
                .any(|link| link.from.span == 0 && link.to.span == 1)
        );
        assert!(
            contains
                .iter()
                .any(|link| link.from.span == 0 && link.to.span == 2)
        );
        assert!(contains.iter().all(|link| !link.on_critical_path));
        let follows = link_kind(&graph, TaskLinkKind::Follows);
        assert_eq!(follows.len(), 1);
        assert_eq!(follows[0].from.span, 1);
        assert_eq!(follows[0].to.span, 2);
    }

    /// Worker W (40 ns) then main B (50 ns) beats the same-thread chain A then B (60 ns).
    #[test]
    fn critical_path_is_the_longest_path() {
        let frame = frame(vec![
            thread(0, vec![span("a", 0, 10, 0), span("b", 50, 100, 0)]),
            thread(1, vec![span("w", 0, 40, 0)]),
            thread(2, vec![span("c", 0, 5, 0)]),
        ]);
        let waits = [
            TaskWait {
                predecessor: TaskId { thread: 1, span: 0 },
                successor: TaskId { thread: 0, span: 1 },
            },
            // B ends at 100, after C starts, so this wait is shown and stays off the path.
            TaskWait {
                predecessor: TaskId { thread: 0, span: 1 },
                successor: TaskId { thread: 2, span: 0 },
            },
        ];
        let graph = build(&frame, &waits, &[]);
        assert!(!graph.cycle);
        assert_eq!(
            graph.critical_path,
            vec![TaskId { thread: 1, span: 0 }, TaskId { thread: 0, span: 1 },]
        );
        assert_eq!(graph.critical_path_ns, 90);
        let late = graph
            .links
            .iter()
            .find(|link| link.kind == TaskLinkKind::Waits && link.to.thread == 2);
        let late = late.expect("ineligible wait is still a link");
        assert!(!late.on_critical_path);
        let used = graph
            .links
            .iter()
            .find(|link| link.kind == TaskLinkKind::Waits && link.from.thread == 1)
            .expect("eligible wait");
        assert!(used.on_critical_path);
    }

    /// Three mutual waits at one timestamp form a cycle. Links stay; the path is empty.
    #[test]
    fn a_cycle_in_wait_links_is_reported_and_has_no_critical_path() {
        let frame = frame(vec![
            thread(0, vec![span("a", 5, 5, 0)]),
            thread(1, vec![span("b", 5, 5, 0)]),
            thread(2, vec![span("c", 5, 5, 0)]),
        ]);
        let waits = [
            TaskWait {
                predecessor: TaskId { thread: 0, span: 0 },
                successor: TaskId { thread: 1, span: 0 },
            },
            TaskWait {
                predecessor: TaskId { thread: 1, span: 0 },
                successor: TaskId { thread: 2, span: 0 },
            },
            TaskWait {
                predecessor: TaskId { thread: 2, span: 0 },
                successor: TaskId { thread: 0, span: 0 },
            },
        ];
        let graph = build(&frame, &waits, &[]);
        assert!(graph.cycle);
        assert!(graph.critical_path.is_empty());
        assert_eq!(graph.critical_path_ns, 0);
        assert_eq!(link_kind(&graph, TaskLinkKind::Waits).len(), 3);
        assert!(graph.links.iter().all(|link| !link.on_critical_path));
    }

    /// A core that runs thread 1 and then thread 2 switches at the later start.
    /// Equal overlap on two cores keeps the lower core index.
    #[test]
    fn a_core_schedule_reports_context_switches() {
        let frame = frame(vec![thread(1, vec![span("work", 0, 30, 0)])]);
        let runs = [
            CoreRun {
                core: 0,
                thread: 1,
                start_ns: 0,
                end_ns: 20,
            },
            CoreRun {
                core: 0,
                thread: 2,
                start_ns: 20,
                end_ns: 40,
            },
            CoreRun {
                core: 1,
                thread: 1,
                start_ns: 10,
                end_ns: 30,
            },
        ];
        let graph = build(&frame, &[], &runs);
        assert!(graph.schedule_recorded);
        assert_eq!(
            graph.switches,
            vec![ContextSwitch {
                core: 0,
                at_ns: 20,
                from_thread: 1,
                to_thread: 2,
            }]
        );
        assert_eq!(graph.nodes[0].core, Some(0));
    }

    /// A wrapping parent does not take the path from its children: exclusive time leaves the
    /// parent at 40 ns and the child chain at 60 ns.
    #[test]
    fn nested_containment_is_not_the_critical_path() {
        let frame = frame(vec![thread(
            0,
            vec![
                span("parent", 0, 100, 0),
                span("early", 0, 10, 1),
                span("late", 50, 100, 1),
            ],
        )]);
        let graph = build(&frame, &[], &[]);
        assert!(!graph.cycle);
        assert_eq!(
            graph.critical_path,
            vec![TaskId { thread: 0, span: 1 }, TaskId { thread: 0, span: 2 },]
        );
        assert_eq!(graph.critical_path_ns, 60);
        assert_eq!(graph.nodes[0].exclusive_ns, 40);
    }

    /// The cap keeps the earliest spans in thread-index order and reports the drop.
    #[test]
    fn a_node_cap_drops_later_spans_and_sets_truncated() {
        let captured = frame(vec![
            thread(1, vec![span("later_thread", 0, 1, 0)]),
            thread(0, vec![span("kept", 0, 1, 0), span("dropped", 2, 3, 0)]),
        ]);
        let graph = build_task_graph(&TaskGraphInput {
            frame: &captured,
            waits: &[],
            core_runs: &[],
            max_nodes: 1,
        });
        assert!(graph.truncated);
        assert_eq!(graph.nodes.len(), 1);
        assert_eq!(graph.nodes[0].name, "kept");
        assert_eq!(graph.nodes[0].id.thread, 0);
        assert_eq!(graph.nodes[0].id.span, 0);
    }

    /// Two zero-length spans at one timestamp are one follows edge, lower span index to
    /// higher. They must not set `cycle` and wipe the exclusive path of a later span.
    #[test]
    fn simultaneous_point_spans_keep_a_critical_path() {
        let frame = frame(vec![thread(
            0,
            vec![
                span("mark_a", 0, 0, 0),
                span("mark_b", 0, 0, 0),
                span("work", 0, 40, 0),
            ],
        )]);
        let graph = build(&frame, &[], &[]);
        assert!(!graph.cycle);
        assert_eq!(graph.critical_path, vec![TaskId { thread: 0, span: 2 }]);
        assert_eq!(graph.critical_path_ns, 40);
        let follows = link_kind(&graph, TaskLinkKind::Follows);
        assert!(
            follows
                .iter()
                .any(|link| link.from.span == 0 && link.to.span == 1)
        );
        assert!(
            follows
                .iter()
                .all(|link| !(link.from.span == 1 && link.to.span == 0))
        );
    }
}
