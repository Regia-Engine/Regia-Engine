// SPDX-License-Identifier: MPL-2.0
//! Layout invalidation log for the live UI debugger: per frame, why [`crate::layout`] was asked
//! to relayout — the full-run causes (window, safe area, locale, root, despawn, an explicit
//! request) and, per node, which of its layout inputs changed.
//!
//! Recording is off by default. [`crate::layout::mark_layout_dirty`] checks one flag and returns
//! to its normal path, so an idle UI pays no allocation for the log. While on, the log keeps the
//! newest [`LAYOUT_LOG_FRAMES`] frames that invalidated anything, and at most
//! [`LAYOUT_LOG_NODES_PER_FRAME`] nodes per frame (the true count is kept).

use std::collections::{HashMap, VecDeque};

use regia_app::prelude::*;
use regia_ecs::ecs::system::SystemParam;
use serde_json::{Value, json};

use crate::node::{Border, NodeName, NodeStyle};
use crate::scroll::{ListItems, ListView};
use crate::text::Text;

/// Frames the log keeps; older frames are dropped first.
pub const LAYOUT_LOG_FRAMES: usize = 120;
/// Nodes kept per frame; the rest are counted in `nodes_total` only.
pub const LAYOUT_LOG_NODES_PER_FRAME: usize = 64;

/// Full-relayout causes, in the order they are reported.
pub const FULL_REASONS: [&str; 6] = [
    "requested",
    "window",
    "safe_area",
    "localization",
    "root",
    "despawn",
];
/// Per-node causes, one bit each, in the order they are reported.
pub const NODE_REASONS: [&str; 8] = [
    "theme",
    "added",
    "children",
    "style",
    "text",
    "border",
    "list_view",
    "list_items",
];

/// Bit of a reason in [`FULL_REASONS`] or [`NODE_REASONS`].
pub(crate) const fn bit(index: usize) -> u16 {
    1 << index
}

pub(crate) const FULL_REQUESTED: u16 = bit(0);
pub(crate) const FULL_WINDOW: u16 = bit(1);
pub(crate) const FULL_SAFE_AREA: u16 = bit(2);
pub(crate) const FULL_LOCALIZATION: u16 = bit(3);
pub(crate) const FULL_ROOT: u16 = bit(4);
pub(crate) const FULL_DESPAWN: u16 = bit(5);

pub(crate) const NODE_THEME: u16 = bit(0);
pub(crate) const NODE_ADDED: u16 = bit(1);
pub(crate) const NODE_CHILDREN: u16 = bit(2);

fn names(mask: u16, table: &[&'static str]) -> Vec<&'static str> {
    table
        .iter()
        .enumerate()
        .filter(|(i, _)| mask & bit(*i) != 0)
        .map(|(_, name)| *name)
        .collect()
}

/// One node's layout inputs that changed in a frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeInvalidation {
    /// The node.
    pub node: Entity,
    /// Reason names from [`NODE_REASONS`], in table order.
    pub reasons: Vec<&'static str>,
}

/// Everything that invalidated layout in one frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayoutInvalidation {
    /// Simulation frame number (0 when the app has no clock).
    pub frame: u64,
    /// Full-relayout causes from [`FULL_REASONS`]; empty for an incremental frame.
    pub full: Vec<&'static str>,
    /// Invalidated nodes, sorted by id, at most [`LAYOUT_LOG_NODES_PER_FRAME`].
    pub nodes: Vec<NodeInvalidation>,
    /// Invalidated nodes before the per-frame cap.
    pub nodes_total: usize,
}

/// The bounded invalidation history. Installed by `UiPlugin` with recording off.
#[derive(Resource, Debug, Default)]
pub struct LayoutInvalidationLog {
    recording: bool,
    frames: VecDeque<LayoutInvalidation>,
}

impl LayoutInvalidationLog {
    /// Whether frames are being recorded.
    #[must_use]
    pub fn recording(&self) -> bool {
        self.recording
    }

    /// Starts or stops recording. Stopping keeps the frames already logged; starting clears them,
    /// so a session reads only its own frames.
    pub fn set_recording(&mut self, on: bool) {
        if on && !self.recording {
            self.frames.clear();
        }
        self.recording = on;
    }

    /// Logged frames, oldest first.
    pub fn frames(&self) -> impl ExactSizeIterator<Item = &LayoutInvalidation> {
        self.frames.iter()
    }

    pub(crate) fn push(&mut self, frame: u64, full: u16, nodes: &HashMap<Entity, u16>) {
        if full == 0 && nodes.is_empty() {
            return;
        }
        let mut list: Vec<(Entity, u16)> = nodes.iter().map(|(e, m)| (*e, *m)).collect();
        list.sort_by_key(|(e, _)| e.to_bits());
        let nodes_total = list.len();
        list.truncate(LAYOUT_LOG_NODES_PER_FRAME);
        if self.frames.len() == LAYOUT_LOG_FRAMES {
            self.frames.pop_front();
        }
        self.frames.push_back(LayoutInvalidation {
            frame,
            full: names(full, &FULL_REASONS),
            nodes: list
                .into_iter()
                .map(|(node, mask)| NodeInvalidation {
                    node,
                    reasons: names(mask, &NODE_REASONS),
                })
                .collect(),
            nodes_total,
        });
    }
}

/// What [`crate::layout::mark_layout_dirty`] needs to record reasons: the log, the clock and a
/// read-only view of the change ticks of each layout input.
#[derive(SystemParam)]
pub struct InvalidationRecorder<'w, 's> {
    log: Option<ResMut<'w, LayoutInvalidationLog>>,
    time: Option<Res<'w, regia_app::Time>>,
    inputs: Query<
        'w,
        's,
        (
            Option<Ref<'static, NodeStyle>>,
            Option<Ref<'static, Text>>,
            Option<Ref<'static, Border>>,
            Option<Ref<'static, ListView>>,
            Option<Ref<'static, ListItems>>,
        ),
    >,
}

/// Per-frame reason accumulator; empty and unused while recording is off.
#[derive(Default)]
pub(crate) struct FrameReasons {
    pub(crate) full: u16,
    pub(crate) nodes: HashMap<Entity, u16>,
}

impl FrameReasons {
    pub(crate) fn node(&mut self, node: Entity, reason: u16) {
        *self.nodes.entry(node).or_default() |= reason;
    }
}

impl InvalidationRecorder<'_, '_> {
    /// Whether this frame's reasons should be gathered.
    pub(crate) fn active(&self) -> bool {
        self.log.as_ref().is_some_and(|log| log.recording)
    }

    /// The input bits of a node whose style, text, border or list state changed this frame.
    pub(crate) fn input_reasons(&self, node: Entity) -> u16 {
        let Ok((style, text, border, view, items)) = self.inputs.get(node) else {
            return 0;
        };
        let changed = [
            style.is_some_and(|r| r.is_changed()),
            text.is_some_and(|r| r.is_changed()),
            border.is_some_and(|r| r.is_changed()),
            view.is_some_and(|r| r.is_changed()),
            items.is_some_and(|r| r.is_changed()),
        ];
        changed
            .iter()
            .enumerate()
            .filter(|(_, c)| **c)
            .fold(0, |mask, (i, _)| mask | bit(3 + i))
    }

    /// Appends a frame's reasons to the log.
    pub(crate) fn commit(&mut self, reasons: &FrameReasons) {
        let frame = self.time.as_ref().map_or(0, |t| t.frame_count());
        if let Some(log) = self.log.as_mut() {
            log.push(frame, reasons.full, &reasons.nodes);
        }
    }
}

/// `ui.layout_invalidations`: optionally starts or stops recording, then returns the newest
/// `frames` logged frames (all when `None`), oldest first. Node names are read at call time.
pub fn layout_invalidations(world: &mut World, record: Option<bool>, frames: Option<usize>) -> Value {
    let _span = tracing::trace_span!("ui_layout_invalidations").entered();
    let mut log = world.get_resource_or_insert_with(LayoutInvalidationLog::default);
    if let Some(on) = record {
        log.set_recording(on);
    }
    let recording = log.recording;
    let total = log.frames.len();
    let keep = frames.unwrap_or(total).min(total);
    let picked: Vec<LayoutInvalidation> = log.frames.iter().skip(total - keep).cloned().collect();
    let frames: Vec<Value> = picked
        .iter()
        .map(|f| {
            let nodes: Vec<Value> = f
                .nodes
                .iter()
                .map(|n| {
                    json!({
                        "node": n.node.to_bits(),
                        "name": world.get::<NodeName>(n.node).map(|name| name.0.clone()),
                        "alive": world.get_entity(n.node).is_ok(),
                        "reasons": n.reasons,
                    })
                })
                .collect();
            json!({
                "frame": f.frame,
                "full": f.full,
                "nodes_total": f.nodes_total,
                "nodes": nodes,
            })
        })
        .collect();
    json!({
        "recording": recording,
        "logged": total,
        "capacity": LAYOUT_LOG_FRAMES,
        "frames": frames,
    })
}

#[cfg(test)]
mod tests;
