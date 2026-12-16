// SPDX-License-Identifier: MPL-2.0
//! A bounded history of a watched AI tree's recent ticks, shared by the behavior tree editor and
//! the state tree editor (ADR-15129).
//!
//! Each editor frame that sees a new tick of the watched tree records one [`TickFrame`]: the tick
//! number, one value per node (a behavior tree node's status, or whether a state is active) and
//! the nodes whose value differs from the frame before. The ring keeps the newest
//! [`HISTORY_CAPACITY`] frames, so its memory is bounded whatever the play session length.
//!
//! The editor reads the history through a cursor: live (follow the newest frame) or pinned to a
//! recorded tick. Stepping, seeking and "jump to the previous or next change of this node" move
//! the cursor; none of it touches the document or the undo stack (it is view state). A breakpoint
//! on a node's entry or exit fires when a recorded frame shows that edge: the history pins the
//! cursor to that frame and the caller pauses play.
//!
//! The history samples the tree once per editor frame. While play runs at full speed several
//! fixed steps can pass between two editor frames, and only the last of them is recorded; while
//! play is paused and stepped one tick at a time, every tick is recorded.

use std::collections::{BTreeSet, VecDeque};

/// How many frames a history keeps (the oldest is dropped first).
pub const HISTORY_CAPACITY: usize = 256;

/// The two edges a breakpoint can watch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Edge {
    /// The node became active (a behavior tree node started running, a state was entered).
    Enter,
    /// The node stopped being active (a running node finished, a state was left).
    Exit,
}

impl Edge {
    /// The protocol spelling (`enter`, `exit`).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Enter => "enter",
            Self::Exit => "exit",
        }
    }

    /// Parses the protocol spelling.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "enter" => Some(Self::Enter),
            "exit" => Some(Self::Exit),
            _ => None,
        }
    }
}

/// One recorded tick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TickFrame<S> {
    /// The tree's tick counter when the frame was recorded.
    pub tick: u64,
    /// One value per node, in the tree's node order.
    pub nodes: Vec<S>,
    /// Indices of the nodes whose value differs from the previous frame (empty on the first).
    pub changed: Vec<usize>,
}

/// A breakpoint that fired: the frame and the node edge it saw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BreakHit {
    /// The recorded tick that showed the edge.
    pub tick: u64,
    /// The node index.
    pub node: usize,
    /// Which edge.
    pub edge: Edge,
}

/// A request from the history controls (panel or agent) to move the cursor or change a
/// breakpoint; [`TickHistory::apply`] performs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryAction {
    /// Move the cursor by this many recorded frames (negative: older).
    Step(i64),
    /// Pin the cursor to the newest frame at or before this tick.
    Seek(u64),
    /// Follow the newest frame again.
    Live,
    /// Pin the cursor to the nearest older frame where the node changed.
    PrevChange(usize),
    /// Pin the cursor to the nearest newer frame where the node changed.
    NextChange(usize),
    /// Set or clear a breakpoint.
    Break {
        /// The node index.
        node: usize,
        /// The edge to watch.
        edge: Edge,
        /// Set (`true`) or clear (`false`).
        on: bool,
    },
}

/// The ring of recent ticks with its cursor and breakpoints (see the module docs).
#[derive(Debug, Clone)]
pub struct TickHistory<S> {
    frames: VecDeque<TickFrame<S>>,
    capacity: usize,
    /// The watched entity and the caller's layout key the frames belong to.
    source: Option<(u64, u64)>,
    /// The pinned tick, `None` while following the newest frame.
    cursor: Option<u64>,
    breakpoints: BTreeSet<(usize, Edge)>,
    last_hit: Option<BreakHit>,
    recorded: u64,
}

impl<S: Clone + PartialEq> Default for TickHistory<S> {
    fn default() -> Self {
        Self::with_capacity(HISTORY_CAPACITY)
    }
}

impl<S: Clone + PartialEq> TickHistory<S> {
    /// An empty history keeping at most `capacity` frames (at least one).
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            frames: VecDeque::new(),
            capacity: capacity.max(1),
            source: None,
            cursor: None,
            breakpoints: BTreeSet::new(),
            last_hit: None,
            recorded: 0,
        }
    }

    /// Records the watched tree's state after a tick. `entity` and `layout` identify what is
    /// watched: when either differs from the recorded frames (another agent, a reloaded tree of
    /// another shape) the frames start over. A frame with the same tick and values as the newest
    /// is not recorded again; a tick counter that went backwards (the tree restarted) starts over.
    /// `active` says whether a node value counts as active for the enter and exit breakpoints.
    ///
    /// Returns the breakpoint that fired on this frame, if any; the cursor is then pinned to it.
    pub fn record(
        &mut self,
        entity: u64,
        layout: u64,
        tick: u64,
        nodes: &[S],
        active: impl Fn(&S) -> bool,
    ) -> Option<BreakHit> {
        if self.source != Some((entity, layout)) {
            self.clear();
            self.source = Some((entity, layout));
        }
        if let Some(last) = self.frames.back() {
            if tick == last.tick && last.nodes == nodes {
                return None;
            }
            if tick < last.tick || last.nodes.len() != nodes.len() {
                self.clear_frames();
            } else if tick == last.tick {
                // Same tick, new values (a reload applied between ticks): replace the frame.
                self.frames.pop_back();
            }
        }
        let mut hit = None;
        let changed: Vec<usize> = match self.frames.back() {
            Some(prev) => {
                let changed: Vec<usize> = (0..nodes.len()).filter(|&i| prev.nodes[i] != nodes[i]).collect();
                for &i in &changed {
                    let edge = match (active(&prev.nodes[i]), active(&nodes[i])) {
                        (false, true) => Edge::Enter,
                        (true, false) => Edge::Exit,
                        _ => continue,
                    };
                    if hit.is_none() && self.breakpoints.contains(&(i, edge)) {
                        hit = Some(BreakHit { tick, node: i, edge });
                    }
                }
                changed
            }
            None => Vec::new(),
        };
        self.frames.push_back(TickFrame {
            tick,
            nodes: nodes.to_vec(),
            changed,
        });
        while self.frames.len() > self.capacity {
            self.frames.pop_front();
        }
        self.recorded += 1;
        if let Some(hit) = hit {
            self.cursor = Some(hit.tick);
            self.last_hit = Some(hit);
        }
        hit
    }

    fn clear_frames(&mut self) {
        self.frames.clear();
        self.cursor = None;
    }

    /// Drops every frame, the cursor, the last hit and the watched source; breakpoints stay.
    pub fn clear(&mut self) {
        self.clear_frames();
        self.source = None;
        self.last_hit = None;
        self.recorded = 0;
    }

    /// Recorded frames, oldest first.
    pub fn frames(&self) -> impl ExactSizeIterator<Item = &TickFrame<S>> {
        self.frames.iter()
    }

    /// How many frames are kept.
    #[must_use]
    pub fn len(&self) -> usize {
        self.frames.len()
    }

    /// Whether no frame is kept.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    /// The most frames kept.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Frames recorded since the watch began (more than [`Self::len`] once the ring wrapped).
    #[must_use]
    pub fn recorded(&self) -> u64 {
        self.recorded
    }

    /// The pinned tick, `None` while live.
    #[must_use]
    pub fn cursor(&self) -> Option<u64> {
        self.cursor
    }

    /// Whether the cursor follows the newest frame.
    #[must_use]
    pub fn is_live(&self) -> bool {
        self.cursor.is_none()
    }

    /// The index of the frame the cursor shows: the newest frame at or before the pinned tick (the
    /// oldest when the pinned tick has left the ring), or the newest while live.
    #[must_use]
    pub fn view_index(&self) -> Option<usize> {
        if self.frames.is_empty() {
            return None;
        }
        Some(match self.cursor {
            None => self.frames.len() - 1,
            Some(tick) => self.frames.iter().rposition(|f| f.tick <= tick).unwrap_or(0),
        })
    }

    /// The frame the cursor shows.
    #[must_use]
    pub fn view(&self) -> Option<&TickFrame<S>> {
        self.view_index().and_then(|i| self.frames.get(i))
    }

    /// The pinned frame, `None` while live (the editor then shows the live state).
    #[must_use]
    pub fn pinned(&self) -> Option<&TickFrame<S>> {
        self.cursor.and(self.view())
    }

    fn pin_index(&mut self, index: usize) -> Option<u64> {
        let tick = self.frames.get(index)?.tick;
        self.cursor = Some(tick);
        Some(tick)
    }

    /// Moves the cursor `delta` frames (negative: older), clamped to the ring. Returns the tick
    /// now shown.
    pub fn step(&mut self, delta: i64) -> Option<u64> {
        let at = self.view_index()?;
        let last = self.frames.len() - 1;
        let target = if delta < 0 {
            at.saturating_sub(usize::try_from(delta.unsigned_abs()).unwrap_or(usize::MAX))
        } else {
            at.saturating_add(usize::try_from(delta).unwrap_or(usize::MAX))
                .min(last)
        };
        self.pin_index(target)
    }

    /// Pins the cursor to the newest frame at or before `tick` (the oldest frame when `tick` is
    /// older than the ring). Returns the tick now shown.
    pub fn seek(&mut self, tick: u64) -> Option<u64> {
        let index = self.frames.iter().rposition(|f| f.tick <= tick).unwrap_or(0);
        self.pin_index(index)
    }

    /// Follows the newest frame again.
    pub fn go_live(&mut self) {
        self.cursor = None;
    }

    /// Pins the cursor to the nearest frame older (`forward == false`) or newer than the shown one
    /// in which `node` changed. Returns its tick, or `None` (cursor unchanged) when there is none.
    pub fn jump_to_change(&mut self, node: usize, forward: bool) -> Option<u64> {
        let at = self.view_index()?;
        let found = if forward {
            (at + 1..self.frames.len()).find(|&i| self.frames[i].changed.contains(&node))
        } else {
            (0..at).rev().find(|&i| self.frames[i].changed.contains(&node))
        }?;
        self.pin_index(found)
    }

    /// The recorded ticks on which `node` changed, oldest first (the timeline's markers).
    #[must_use]
    pub fn change_ticks(&self, node: usize) -> Vec<u64> {
        self.frames
            .iter()
            .filter(|f| f.changed.contains(&node))
            .map(|f| f.tick)
            .collect()
    }

    /// Sets (`on`) or clears a breakpoint. Returns whether the set changed.
    pub fn set_break(&mut self, node: usize, edge: Edge, on: bool) -> bool {
        if on {
            self.breakpoints.insert((node, edge))
        } else {
            self.breakpoints.remove(&(node, edge))
        }
    }

    /// Whether a breakpoint watches `node`'s `edge`.
    #[must_use]
    pub fn has_break(&self, node: usize, edge: Edge) -> bool {
        self.breakpoints.contains(&(node, edge))
    }

    /// Every breakpoint, by node then edge.
    pub fn breakpoints(&self) -> impl Iterator<Item = (usize, Edge)> + '_ {
        self.breakpoints.iter().copied()
    }

    /// Drops the breakpoints on nodes at or past `nodes` (the tree shrank).
    pub fn retain_breaks_below(&mut self, nodes: usize) {
        self.breakpoints.retain(|(node, _)| *node < nodes);
    }

    /// The breakpoint that fired last (kept until the frames start over).
    #[must_use]
    pub fn last_hit(&self) -> Option<BreakHit> {
        self.last_hit
    }

    /// Performs a control request. Returns the tick now shown (`None` for a breakpoint change, a
    /// return to live, or a move with nothing recorded).
    pub fn apply(&mut self, action: HistoryAction) -> Option<u64> {
        match action {
            HistoryAction::Step(delta) => self.step(delta),
            HistoryAction::Seek(tick) => self.seek(tick),
            HistoryAction::Live => {
                self.go_live();
                None
            }
            HistoryAction::PrevChange(node) => self.jump_to_change(node, false),
            HistoryAction::NextChange(node) => self.jump_to_change(node, true),
            HistoryAction::Break { node, edge, on } => {
                self.set_break(node, edge, on);
                None
            }
        }
    }

    /// The history as protocol JSON: `{ frames, capacity, recorded, oldest_tick, newest_tick,
    /// cursor, live, shown_tick, changes, breakpoints, last_hit }`. `changes` lists `{ tick, node }`
    /// per changed node, newest last, at most `max_changes` of the newest; `node_name` names a
    /// node index for the agent (a state name, or the node index as text).
    #[must_use]
    pub fn to_json(
        &self,
        max_changes: usize,
        node_name: impl Fn(usize) -> serde_json::Value,
    ) -> serde_json::Value {
        let mut changes: Vec<serde_json::Value> = self
            .frames
            .iter()
            .rev()
            .flat_map(|f| f.changed.iter().rev().map(move |&n| (f.tick, n)))
            .take(max_changes)
            .map(|(tick, n)| serde_json::json!({ "tick": tick, "node": node_name(n) }))
            .collect();
        changes.reverse();
        let breakpoints: Vec<serde_json::Value> = self
            .breakpoints
            .iter()
            .map(|(n, e)| serde_json::json!({ "node": node_name(*n), "edge": e.name() }))
            .collect();
        serde_json::json!({
            "frames": self.frames.len(),
            "capacity": self.capacity,
            "recorded": self.recorded,
            "oldest_tick": self.frames.front().map(|f| f.tick),
            "newest_tick": self.frames.back().map(|f| f.tick),
            "cursor": self.cursor,
            "live": self.cursor.is_none(),
            "shown_tick": self.view().map(|f| f.tick),
            "changes": changes,
            "breakpoints": breakpoints,
            "last_hit": self.last_hit.map(|h| serde_json::json!({
                "tick": h.tick,
                "node": node_name(h.node),
                "edge": h.edge.name(),
            })),
        })
    }
}

/// How many of the newest changes the history methods list.
pub const AGENT_CHANGES: usize = 64;

/// An `F0002` error with `data.reason` (the editors' agent error shape).
#[must_use]
pub fn refused(reason: &str, message: impl Into<String>, hint: &str) -> regia_agent::protocol::RpcError {
    let mut error =
        regia_agent::protocol::RpcError::new(regia_agent::protocol::INVALID_PARAMS, "F0002", message, hint);
    if let Some(serde_json::Value::Object(data)) = error.data.as_mut() {
        data.insert("reason".into(), serde_json::json!(reason));
    }
    error
}

fn bad_params(message: impl Into<String>, hint: &str) -> regia_agent::protocol::RpcError {
    refused("bad_params", message, hint)
}

/// Parses the parameters of a `*_history_control` method into one [`HistoryAction`]: exactly one
/// of `step` (integer), `tick` (integer), `live: true`, `change: "previous" | "next"` (with
/// `node`) or `break: "enter" | "exit"` (with `node`, and `on`, default `true`). `node` resolves
/// the `node` parameter to an index, or fails with the editor's own error.
///
/// # Errors
///
/// `bad_params` when no control or more than one is given or a value has the wrong type,
/// `bad_edge` for an unknown `break` edge, and whatever `node` returns.
pub fn control_from_params(
    params: &serde_json::Value,
    node: impl Fn(&serde_json::Value) -> Result<usize, regia_agent::protocol::RpcError>,
) -> Result<HistoryAction, regia_agent::protocol::RpcError> {
    let hint = "pass one of step, tick, live, change (with node) or break (with node)";
    let given: Vec<&str> = ["step", "tick", "live", "change", "break"]
        .into_iter()
        .filter(|k| params.get(*k).is_some_and(|v| !v.is_null()))
        .collect();
    let [control] = given.as_slice() else {
        return Err(bad_params(
            format!("expected exactly one history control, got {}", given.len()),
            hint,
        ));
    };
    let value = &params[*control];
    let node_param = || node(params.get("node").unwrap_or(&serde_json::Value::Null));
    Ok(match *control {
        "step" => HistoryAction::Step(
            value
                .as_i64()
                .ok_or_else(|| bad_params("`step` must be an integer", "use -1 for one tick back"))?,
        ),
        "tick" => HistoryAction::Seek(
            value
                .as_u64()
                .ok_or_else(|| bad_params("`tick` must be a non-negative integer", hint))?,
        ),
        "live" => {
            if value.as_bool() != Some(true) {
                return Err(bad_params("`live` must be true", hint));
            }
            HistoryAction::Live
        }
        "change" => match value.as_str() {
            Some("previous") => HistoryAction::PrevChange(node_param()?),
            Some("next") => HistoryAction::NextChange(node_param()?),
            _ => return Err(bad_params("`change` must be \"previous\" or \"next\"", hint)),
        },
        _ => {
            let edge = value.as_str().and_then(Edge::parse).ok_or_else(|| {
                refused(
                    "bad_edge",
                    "`break` must be \"enter\" or \"exit\"",
                    "enter: the node becomes active; exit: it stops being active",
                )
            })?;
            let on = match params.get("on") {
                None | Some(serde_json::Value::Null) => true,
                Some(v) => v
                    .as_bool()
                    .ok_or_else(|| bad_params("`on` must be a boolean", "true sets, false clears"))?,
            };
            HistoryAction::Break {
                node: node_param()?,
                edge,
                on,
            }
        }
    })
}

/// The node values of the frame shown at the cursor, when the cursor is pinned (the editors'
/// outline then colors nodes from history instead of the live state).
#[must_use]
pub fn pinned_nodes<S: Clone + PartialEq>(history: &TickHistory<S>) -> Option<&[S]> {
    history.pinned().map(|f| f.nodes.as_slice())
}

/// Draws the history controls for one tree: step back and forward, live, a timeline of the
/// recorded frames with the selected node's change markers (click to seek), previous and next
/// change of the selected node, and break on its entry or exit. `selected` is the selected node's
/// index and display name. Returns the control the user worked, if any.
pub fn history_bar<S: Clone + PartialEq>(
    ui: &mut egui::Ui,
    history: &TickHistory<S>,
    selected: Option<(usize, String)>,
) -> Option<HistoryAction> {
    let mut action = None;
    let accents = crate::theme::ui_tokens(ui.ctx()).accents;
    ui.horizontal_wrapped(|ui| {
        let any = !history.is_empty();
        let back = ui.add_enabled(
            any,
            egui::Button::new(tr!("ed-ai-history-step-back", "◀ Step back")),
        );
        if back.clicked() {
            action = Some(HistoryAction::Step(-1));
        }
        let forward = ui.add_enabled(
            any && !history.is_live(),
            egui::Button::new(tr!("ed-ai-history-step-forward", "Step forward ▶")),
        );
        if forward.clicked() {
            action = Some(HistoryAction::Step(1));
        }
        if ui
            .add_enabled(
                !history.is_live(),
                egui::Button::new(tr!("ed-ai-history-live", "Live")),
            )
            .clicked()
        {
            action = Some(HistoryAction::Live);
        }
        let shown = history.view().map_or(0, |f| f.tick);
        let text = if history.is_live() {
            tr!(
                "ed-ai-history-showing-live",
                "showing live, tick { $tick } ({ $frames } of { $capacity } ticks kept)",
                tick = shown,
                frames = history.len(),
                capacity = history.capacity()
            )
        } else {
            tr!(
                "ed-ai-history-showing-tick",
                "showing tick { $tick } from history ({ $frames } of { $capacity } ticks kept)",
                tick = shown,
                frames = history.len(),
                capacity = history.capacity()
            )
        };
        ui.label(text);
        if let Some(hit) = history.last_hit() {
            ui.colored_label(
                accents.alert,
                tr!(
                    "ed-ai-history-break-hit",
                    "paused on { $edge } at tick { $tick }",
                    edge = hit.edge.name(),
                    tick = hit.tick
                ),
            );
        }
    });
    if let Some(seek) = timeline(ui, history, selected.as_ref().map(|(n, _)| *n)) {
        action = Some(HistoryAction::Seek(seek));
    }
    if let Some((node, label)) = selected {
        ui.horizontal_wrapped(|ui| {
            ui.label(tr!("ed-ai-history-selected", "{ $node }:", node = label.as_str()));
            if ui
                .button(tr!("ed-ai-history-previous-change", "Previous change"))
                .clicked()
            {
                action = Some(HistoryAction::PrevChange(node));
            }
            if ui
                .button(tr!("ed-ai-history-next-change", "Next change"))
                .clicked()
            {
                action = Some(HistoryAction::NextChange(node));
            }
            for (edge, text) in [
                (Edge::Enter, tr!("ed-ai-history-break-on-enter", "Break on enter")),
                (Edge::Exit, tr!("ed-ai-history-break-on-exit", "Break on exit")),
            ] {
                let mut on = history.has_break(node, edge);
                if ui.checkbox(&mut on, text).changed() {
                    action = Some(HistoryAction::Break { node, edge, on });
                }
            }
        });
    }
    action
}

/// The timeline strip: one column per recorded frame, the selected node's changes marked, the
/// shown frame highlighted. A click or drag seeks to the frame under the pointer; Left and Right
/// arrows step while it has focus.
fn timeline<S: Clone + PartialEq>(
    ui: &mut egui::Ui,
    history: &TickHistory<S>,
    node: Option<usize>,
) -> Option<u64> {
    let tokens = crate::theme::ui_tokens(ui.ctx());
    let height = ui.spacing().interact_size.y * 0.75;
    let width = ui.available_width().max(1.0);
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::click_and_drag());
    let response = response.on_hover_text(tr!(
        "ed-ai-history-timeline-hint",
        "Click a tick to show it; marks are the selected node's changes"
    ));
    let spoken = tr!(
        "ed-ai-history-timeline",
        "Tick history timeline, { $frames } ticks",
        frames = history.len()
    );
    let shown_tick = history.view().map_or(0.0, |f| f.tick as f64);
    response.widget_info(|| egui::WidgetInfo::slider(true, shown_tick, &spoken));
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 2.0, ui.visuals().extreme_bg_color);
    let n = history.len();
    if n == 0 {
        return None;
    }
    let column = rect.width() / n as f32;
    let x_of = |i: usize| rect.left() + (i as f32 + 0.5) * column;
    if let Some(node) = node {
        for (i, frame) in history.frames().enumerate() {
            if frame.changed.contains(&node) {
                let x = x_of(i);
                painter.line_segment(
                    [egui::pos2(x, rect.top()), egui::pos2(x, rect.bottom())],
                    egui::Stroke::new(1.0, tokens.accents.active),
                );
            }
        }
    }
    if let Some(at) = history.view_index() {
        let x = x_of(at);
        let half = (column * 0.5).max(1.5);
        painter.rect_filled(
            egui::Rect::from_min_max(
                egui::pos2(x - half, rect.top()),
                egui::pos2(x + half, rect.bottom()),
            ),
            1.0,
            tokens.accents.select.gamma_multiply(0.6),
        );
    }
    if response.has_focus() {
        let (left, right) = ui.input(|i| {
            (
                i.key_pressed(egui::Key::ArrowLeft),
                i.key_pressed(egui::Key::ArrowRight),
            )
        });
        let at = history.view_index().unwrap_or(n - 1);
        if left && at > 0 {
            return history.frames().nth(at - 1).map(|f| f.tick);
        }
        if right && at + 1 < n {
            return history.frames().nth(at + 1).map(|f| f.tick);
        }
    }
    if (response.clicked() || response.dragged())
        && let Some(pos) = response.interact_pointer_pos()
    {
        let index = (((pos.x - rect.left()) / column).floor().max(0.0) as usize).min(n - 1);
        return history.frames().nth(index).map(|f| f.tick);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn on(v: &bool) -> bool {
        *v
    }

    #[test]
    fn the_ring_keeps_the_newest_frames_and_skips_repeats() {
        let mut h = TickHistory::<bool>::with_capacity(3);
        for tick in 1..=5 {
            h.record(7, 0, tick, &[tick % 2 == 0], on);
            h.record(7, 0, tick, &[tick % 2 == 0], on);
        }
        assert_eq!(h.len(), 3);
        assert_eq!(h.recorded(), 5);
        assert_eq!(h.frames().map(|f| f.tick).collect::<Vec<_>>(), [3, 4, 5]);
        // Another entity starts over.
        h.record(8, 0, 9, &[true], on);
        assert_eq!(h.len(), 1);
        // A tick counter going backwards (restart) starts over too.
        h.record(8, 0, 10, &[false], on);
        h.record(8, 0, 2, &[false], on);
        assert_eq!(h.frames().map(|f| f.tick).collect::<Vec<_>>(), [2]);
    }

    #[test]
    fn stepping_seeking_and_going_live() {
        let mut h = TickHistory::<u8>::default();
        for tick in 10..20 {
            h.record(1, 0, tick, &[u8::try_from(tick).unwrap_or(0) / 4], |_| false);
        }
        assert!(h.is_live());
        assert_eq!(h.view().map(|f| f.tick), Some(19));
        assert_eq!(h.step(-3), Some(16));
        assert_eq!(h.step(-100), Some(10), "clamped to the oldest");
        assert_eq!(h.step(2), Some(12));
        assert_eq!(h.seek(15), Some(15));
        assert_eq!(h.seek(3), Some(10));
        // New ticks while pinned do not move the cursor.
        h.record(1, 0, 20, &[5], |_| false);
        assert_eq!(h.view().map(|f| f.tick), Some(10));
        h.go_live();
        assert_eq!(h.view().map(|f| f.tick), Some(20));
        assert!(h.pinned().is_none());
    }

    #[test]
    fn jump_to_change_finds_the_frame_a_node_changed() {
        let mut h = TickHistory::<bool>::default();
        // Node 1 flips on ticks 3 and 7; node 0 on tick 5.
        let rows = [
            (1, [false, false]),
            (2, [false, false]),
            (3, [false, true]),
            (4, [false, true]),
            (5, [true, true]),
            (6, [true, true]),
            (7, [true, false]),
            (8, [true, false]),
        ];
        for (tick, nodes) in rows {
            h.record(1, 0, tick, &nodes, on);
        }
        assert_eq!(h.change_ticks(1), [3, 7]);
        assert_eq!(h.jump_to_change(1, false), Some(7));
        assert_eq!(h.jump_to_change(1, false), Some(3));
        assert_eq!(h.jump_to_change(1, false), None, "nothing older");
        assert_eq!(h.cursor(), Some(3));
        assert_eq!(h.jump_to_change(0, true), Some(5));
        assert_eq!(h.jump_to_change(1, true), Some(7));
    }

    #[test]
    fn a_breakpoint_on_enter_or_exit_pins_the_frame_it_fired_on() {
        let mut h = TickHistory::<bool>::default();
        h.set_break(0, Edge::Exit, true);
        assert_eq!(
            h.record(1, 0, 1, &[true], on),
            None,
            "the first frame has no edge"
        );
        assert_eq!(h.record(1, 0, 2, &[true], on), None);
        let hit = h.record(1, 0, 3, &[false], on).expect("exit fires");
        assert_eq!((hit.tick, hit.node, hit.edge), (3, 0, Edge::Exit));
        assert_eq!(h.cursor(), Some(3));
        assert_eq!(h.record(1, 0, 4, &[true], on), None, "no enter breakpoint");
        h.apply(HistoryAction::Break {
            node: 0,
            edge: Edge::Enter,
            on: true,
        });
        h.record(1, 0, 5, &[false], on);
        assert_eq!(h.record(1, 0, 6, &[true], on).map(|h| h.edge), Some(Edge::Enter));
        let json = h.to_json(10, |n| serde_json::json!(n));
        assert_eq!(json["last_hit"]["tick"], 6);
        assert_eq!(json["breakpoints"].as_array().map(Vec::len), Some(2));
        assert_eq!(json["changes"].as_array().map(Vec::len), Some(4));
    }
}
