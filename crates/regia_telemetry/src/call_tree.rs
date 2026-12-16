// SPDX-License-Identifier: MPL-2.0
//! Caller and callee trees for one span name on a [`TimelineStrip`]
//! (`docs/specs/83-prefab-profiler-volumes.md` § 4.6, ADR-15117).
//!
//! The parent of a span is the open span on the same thread whose depth is one less and whose
//! interval contains the child's start, the same stack walk the range table uses for direct-child
//! exclusive time. Aggregation is by name along that chain, so a recursive name stays finite: each
//! recorded instance is visited once and the walk stops at [`MAX_CALL_TREE_DEPTH`].

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::profile_capture::{CaptureSpan, TimelineStrip};
use crate::range_analysis::{TimeRange, ns_to_ms_rounded, span_intersects_range, strip_extent_ns};

/// Default caller and callee depth below the selected span.
pub const DEFAULT_CALL_TREE_DEPTH: usize = 8;

/// Most levels below the selected span a call may ask for.
pub const MAX_CALL_TREE_DEPTH: usize = 32;

/// One aggregated node in a caller or callee tree.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CallTreeNode {
    /// Span name at this path step.
    pub name: String,
    /// Instances aggregated into this node.
    pub count: u64,
    /// Inclusive time, milliseconds.
    ///
    /// On the callee tree this is the node's own span time. On the caller tree it is the
    /// selected span's time attributed through this caller, not the caller's own duration.
    pub inclusive_ms: f64,
    /// Exclusive time, milliseconds.
    ///
    /// Callee exclusive is inclusive minus the sum of direct children's inclusive times.
    /// Caller exclusive is the selected span's time for which this caller is the outermost
    /// (inclusive minus the children's inclusive, which carry a subset of that same time).
    /// The caller root's exclusive is selected time with no caller.
    pub exclusive_ms: f64,
    /// Children, most inclusive time first, then by name.
    pub children: Vec<CallTreeNode>,
}

/// Caller and callee trees for one span name over a strip range.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CallTrees {
    /// The selected span name.
    pub span: String,
    /// The range the trees were aggregated over, nanoseconds `(start, end)`.
    pub range_ns: (u64, u64),
    /// Levels walked below the selected span.
    pub depth: usize,
    /// Inverted callers. Children are immediate callers of the parent node.
    pub callers: CallTreeNode,
    /// Direct and nested callees of the selected span.
    pub callees: CallTreeNode,
}

#[derive(Default)]
struct Agg {
    count: u64,
    inclusive_ns: u64,
    children: BTreeMap<String, Agg>,
}

struct Built {
    name: String,
    count: u64,
    inclusive_ns: u64,
    exclusive_ns: u64,
    children: Vec<Built>,
}

/// Aggregates callers and callees of `span` on `strip`.
///
/// `range` `None` keeps every instance. A caller that starts before the range still counts when
/// the selected instance intersects the range. `threads` `None` keeps every thread; `Some` keeps
/// only those names. `clip` trims each counted duration to the overlap with `range`.
/// `max_depth` is clamped to 1 through [`MAX_CALL_TREE_DEPTH`].
#[must_use]
pub fn compute_call_trees(
    strip: &TimelineStrip,
    range: Option<TimeRange>,
    span: &str,
    max_depth: usize,
    threads: Option<&[String]>,
    clip: bool,
) -> CallTrees {
    let _span = tracing::info_span!("profiler_compute_call_trees").entered();
    let depth = max_depth.clamp(1, MAX_CALL_TREE_DEPTH);
    let range_ns = match range {
        Some(r) => (r.start_ns, r.end_ns),
        None => (0, strip_extent_ns(strip)),
    };
    let empty = || CallTreeNode {
        name: span.to_owned(),
        count: 0,
        inclusive_ms: 0.0,
        exclusive_ms: 0.0,
        children: Vec::new(),
    };
    if span.trim().is_empty() {
        return CallTrees {
            span: span.to_owned(),
            range_ns,
            depth,
            callers: empty(),
            callees: empty(),
        };
    }
    let mut callers = Agg::default();
    let mut callees = Agg::default();
    for thread in &strip.combined.threads {
        if let Some(allow) = threads
            && !allow.contains(&thread.name)
        {
            continue;
        }
        let (parents, children) = link_parents(&thread.spans);
        for (idx, sample) in thread.spans.iter().enumerate() {
            if sample.name != span || !intersects(sample, range) {
                continue;
            }
            let dur = duration_ns(sample, range, clip);
            callers.count = callers.count.saturating_add(1);
            callers.inclusive_ns = callers.inclusive_ns.saturating_add(dur);
            walk_callers(&mut callers, &thread.spans, &parents, parents[idx], depth, dur);
            callees.count = callees.count.saturating_add(1);
            callees.inclusive_ns = callees.inclusive_ns.saturating_add(dur);
            walk_callees(&mut callees, &thread.spans, &children, idx, depth, range, clip);
        }
    }
    CallTrees {
        span: span.to_owned(),
        range_ns,
        depth,
        callers: finish(span.to_owned(), callers),
        callees: finish(span.to_owned(), callees),
    }
}

fn intersects(span: &CaptureSpan, range: Option<TimeRange>) -> bool {
    match range {
        None => true,
        Some(range) => span_intersects_range(span, range),
    }
}

fn duration_ns(span: &CaptureSpan, range: Option<TimeRange>, clip: bool) -> u64 {
    let start = span.start_ns;
    let end = span.end_ns.max(start);
    if clip && let Some(r) = range {
        let s = start.max(r.start_ns);
        let e = end.min(r.end_ns).max(s);
        return e.saturating_sub(s);
    }
    end.saturating_sub(start)
}

/// Parent index per span, and each span's direct children, using the range table's stack.
fn link_parents(spans: &[CaptureSpan]) -> (Vec<Option<usize>>, Vec<Vec<usize>>) {
    let mut order: Vec<usize> = (0..spans.len()).collect();
    order.sort_by(|&a, &b| {
        let left = &spans[a];
        let right = &spans[b];
        (left.start_ns, left.depth, left.end_ns.max(left.start_ns)).cmp(&(
            right.start_ns,
            right.depth,
            right.end_ns.max(right.start_ns),
        ))
    });
    let mut parent = vec![None; spans.len()];
    let mut children = vec![Vec::new(); spans.len()];
    let mut stack: Vec<usize> = Vec::new();
    for idx in order {
        let span = &spans[idx];
        let raw_start = span.start_ns;
        while let Some(&top) = stack.last() {
            let top_span = &spans[top];
            let top_end = top_span.end_ns.max(top_span.start_ns);
            if top_span.depth >= span.depth || top_end <= raw_start {
                stack.pop();
            } else {
                break;
            }
        }
        if let Some(&p) = stack.last()
            && spans[p].depth.saturating_add(1) == span.depth
        {
            parent[idx] = Some(p);
            children[p].push(idx);
        }
        stack.push(idx);
    }
    (parent, children)
}

fn walk_callers(
    node: &mut Agg,
    spans: &[CaptureSpan],
    parents: &[Option<usize>],
    parent: Option<usize>,
    depth_left: usize,
    selected_ns: u64,
) {
    let Some(idx) = parent else {
        return;
    };
    if depth_left == 0 {
        return;
    }
    let child = node.children.entry(spans[idx].name.clone()).or_default();
    child.count = child.count.saturating_add(1);
    child.inclusive_ns = child.inclusive_ns.saturating_add(selected_ns);
    walk_callers(child, spans, parents, parents[idx], depth_left - 1, selected_ns);
}

fn walk_callees(
    node: &mut Agg,
    spans: &[CaptureSpan],
    children: &[Vec<usize>],
    idx: usize,
    depth_left: usize,
    range: Option<TimeRange>,
    clip: bool,
) {
    if depth_left == 0 {
        return;
    }
    for &child_idx in &children[idx] {
        let sample = &spans[child_idx];
        if !intersects(sample, range) {
            continue;
        }
        let child = node.children.entry(sample.name.clone()).or_default();
        child.count = child.count.saturating_add(1);
        child.inclusive_ns = child
            .inclusive_ns
            .saturating_add(duration_ns(sample, range, clip));
        walk_callees(child, spans, children, child_idx, depth_left - 1, range, clip);
    }
}

fn finish(name: String, agg: Agg) -> CallTreeNode {
    let built = finish_built(name, agg);
    publish(built)
}

fn finish_built(name: String, agg: Agg) -> Built {
    let mut children: Vec<Built> = agg
        .children
        .into_iter()
        .map(|(child_name, child)| finish_built(child_name, child))
        .collect();
    children.sort_by(|a, b| {
        b.inclusive_ns
            .cmp(&a.inclusive_ns)
            .then_with(|| a.name.cmp(&b.name))
    });
    let child_ns = children
        .iter()
        .fold(0_u64, |sum, child| sum.saturating_add(child.inclusive_ns));
    Built {
        name,
        count: agg.count,
        inclusive_ns: agg.inclusive_ns,
        exclusive_ns: agg.inclusive_ns.saturating_sub(child_ns),
        children,
    }
}

fn publish(built: Built) -> CallTreeNode {
    CallTreeNode {
        name: built.name,
        count: built.count,
        inclusive_ms: ns_to_ms_rounded(built.inclusive_ns),
        exclusive_ms: ns_to_ms_rounded(built.exclusive_ns),
        children: built.children.into_iter().map(publish).collect(),
    }
}

/// A child of `node` with this name.
#[must_use]
pub fn child_named<'a>(node: &'a CallTreeNode, name: &str) -> Option<&'a CallTreeNode> {
    node.children.iter().find(|child| child.name == name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile_capture::{CaptureThread, CaptureTimelineFrame, timeline_strip};

    fn span(name: &str, start: u64, end: u64, depth: u16) -> CaptureSpan {
        CaptureSpan {
            name: name.to_owned(),
            start_ns: start,
            end_ns: end,
            depth,
        }
    }

    fn strip_of(spans: Vec<CaptureSpan>) -> TimelineStrip {
        timeline_strip(&[CaptureTimelineFrame {
            number: 1,
            frame_ns: 1_000,
            dropped: 0,
            threads: vec![CaptureThread {
                index: 0,
                name: "main".to_owned(),
                spans,
            }],
        }])
    }

    #[test]
    fn caller_and_callee_trees_aggregate_a_selected_span() {
        // A calls B calls C, and D calls B. Selecting B lists both callers and the callee.
        // Durations are microseconds so `ns_to_ms_rounded` keeps three millisecond digits.
        let strip = strip_of(vec![
            span("A", 0, 100_000, 0),
            span("B", 10_000, 60_000, 1),
            span("C", 20_000, 40_000, 2),
            span("D", 70_000, 90_000, 0),
            span("B", 75_000, 85_000, 1),
        ]);
        let trees = compute_call_trees(&strip, None, "B", DEFAULT_CALL_TREE_DEPTH, None, false);
        assert_eq!(trees.callees.count, 2);
        assert_eq!(trees.callers.count, 2);
        assert!((trees.callees.inclusive_ms - 0.060).abs() < 1.0e-9);
        let c = child_named(&trees.callees, "C").expect("callee C");
        assert_eq!(c.count, 1);
        assert!((c.inclusive_ms - 0.020).abs() < 1.0e-9);
        let a = child_named(&trees.callers, "A").expect("caller A");
        let d = child_named(&trees.callers, "D").expect("caller D");
        assert_eq!(a.count, 1);
        assert_eq!(d.count, 1);
        assert!((a.inclusive_ms - 0.050).abs() < 1.0e-9);
        assert!((d.inclusive_ms - 0.010).abs() < 1.0e-9);
        // Caller exclusive is selected time for which that caller is outermost.
        assert!((a.exclusive_ms - 0.050).abs() < 1.0e-9);
        assert!((trees.callers.exclusive_ms - 0.0).abs() < 1.0e-9);
        // Callee exclusive drops the direct child's time.
        assert!((trees.callees.exclusive_ms - 0.040).abs() < 1.0e-9);
    }

    #[test]
    fn call_trees_drop_instances_outside_the_range() {
        let strip = strip_of(vec![
            span("A", 0, 100, 0),
            span("B", 10, 60, 1),
            span("C", 20, 40, 2),
            span("D", 70, 90, 0),
            span("B", 75, 85, 1),
        ]);
        let range = TimeRange::new(0, 70);
        let trees = compute_call_trees(&strip, Some(range), "B", 8, None, false);
        assert_eq!(trees.callees.count, 1);
        assert!(child_named(&trees.callers, "D").is_none());
        assert!(child_named(&trees.callers, "A").is_some());
        assert!(child_named(&trees.callees, "C").is_some());
    }

    #[test]
    fn call_trees_keep_a_caller_that_starts_before_the_range() {
        let strip = strip_of(vec![span("A", 0, 100, 0), span("B", 80, 90, 1)]);
        let trees = compute_call_trees(&strip, Some(TimeRange::new(75, 95)), "B", 4, None, false);
        assert_eq!(trees.callees.count, 1);
        assert!(child_named(&trees.callers, "A").is_some());
    }

    #[test]
    fn call_trees_stop_at_the_depth_cap_for_recursion() {
        let strip = strip_of(vec![
            span("A", 0, 100, 0),
            span("A", 10, 90, 1),
            span("A", 20, 80, 2),
            span("A", 30, 70, 3),
        ]);
        let trees = compute_call_trees(&strip, None, "A", 2, None, false);
        fn deepest(node: &CallTreeNode) -> usize {
            1 + node.children.iter().map(deepest).max().unwrap_or(0)
        }
        assert!(deepest(&trees.callees) <= 3, "root plus two levels");
        assert!(child_named(&trees.callees, "A").is_some());
        assert_eq!(trees.callees.count, 4);
    }

    #[test]
    fn call_trees_attribute_selected_time_once_through_a_recursive_caller() {
        // Outer A calls mid A calls B. Selecting B attributes B's duration once at each
        // caller level. A flat sum of those levels would count B twice.
        let strip = strip_of(vec![
            span("A", 0, 200_000, 0),
            span("A", 10_000, 150_000, 1),
            span("B", 20_000, 60_000, 2),
        ]);
        let trees = compute_call_trees(&strip, None, "B", DEFAULT_CALL_TREE_DEPTH, None, false);
        assert_eq!(trees.callers.count, 1);
        let mid = child_named(&trees.callers, "A").expect("immediate caller");
        let outer = child_named(mid, "A").expect("outer caller");
        assert_eq!(mid.count, 1);
        assert_eq!(outer.count, 1);
        assert!((mid.inclusive_ms - 0.040).abs() < 1.0e-9);
        assert!((outer.inclusive_ms - 0.040).abs() < 1.0e-9);
        assert!((mid.exclusive_ms - 0.0).abs() < 1.0e-9);
        assert!((outer.exclusive_ms - 0.040).abs() < 1.0e-9);
        assert!(child_named(outer, "A").is_none());
    }

    #[test]
    fn call_trees_clamp_depth_to_one_through_32() {
        let strip = strip_of(vec![span("A", 0, 100_000, 0), span("B", 10_000, 60_000, 1)]);
        let floor = compute_call_trees(&strip, None, "B", 0, None, false);
        assert_eq!(floor.depth, 1);
        assert!(child_named(&floor.callers, "A").is_some());
        let cap = compute_call_trees(&strip, None, "B", 10_000, None, false);
        assert_eq!(cap.depth, MAX_CALL_TREE_DEPTH);
        assert!(child_named(&cap.callers, "A").is_some());
    }

    #[test]
    fn call_trees_for_an_unknown_name_are_empty() {
        let strip = strip_of(vec![span("A", 0, 10, 0)]);
        let trees = compute_call_trees(&strip, None, "missing", 8, None, false);
        assert_eq!(trees.callees.count, 0);
        assert_eq!(trees.callers.count, 0);
        assert!(trees.callees.children.is_empty());
        assert!(trees.callers.children.is_empty());
        let blank = compute_call_trees(&strip, None, "  ", 8, None, false);
        assert_eq!(blank.callees.count, 0);
    }
}
