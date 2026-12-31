// SPDX-License-Identifier: MPL-2.0
//! Procedural graph layout aids presented as canvas layout (ADR-13583).
//!
//! A procedural graph stores its notes and reroutes as document nodes (`note` with a `text`
//! setting, `reroute` with one input and one output). The canvas draws a note as a comment frame
//! and a reroute that sits inside a wire as a point on that wire, so neither takes a node slot.
//! The document is read, never rewritten: the saved graph and its pin connectivity stay as they
//! are, including branch points (one reroute feeding several inputs) and reroutes that are not
//! wired through. A reroute the canvas cannot fold into a wire (unconnected, half connected, fed
//! by more than one edge, or on a loop) stays a canvas node.

use std::collections::{BTreeMap, BTreeSet};

use regia_procgen::{ProcGraph, SettingValue};

use crate::graph_kit::frames::{COMMENT_HEADER, COMMENT_MIN_SIZE};
use crate::graph_kit::layout::{CanvasLayout, CommentFrame};
use crate::graph_kit::overlay::LayoutEvent;

/// Narrowest note frame (canvas points).
pub const NOTE_MIN_WIDTH: f32 = 200.0;

/// Widest note frame (canvas points): longer lines run past the frame edge.
pub const NOTE_MAX_WIDTH: f32 = 480.0;

/// Height of one line of note text (canvas points).
const NOTE_LINE: f32 = 18.0;

/// Width of one character of note text, an estimate for the frame size (canvas points).
const NOTE_CHAR: f32 = 7.5;

/// A wire from a real output pin to a real input pin that runs through folded reroutes.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct GuidedWire {
    /// `(node, output pin)` the wire starts at.
    pub from: (u32, String),
    /// `(node, input pin)` the wire ends at.
    pub to: (u32, String),
    /// The folded reroutes it passes, in order from `from` to `to`.
    pub via: Vec<u32>,
}

/// How the canvas presents a graph's notes and reroutes.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LegacyLayout {
    /// Each note node with the frame it draws as.
    pub notes: Vec<(u32, CommentFrame)>,
    /// Reroutes drawn as points on their wires (not canvas nodes).
    pub folded: BTreeSet<u32>,
    /// The wires through folded reroutes, one per reachable input pin and path: a branch point
    /// gives one wire per branch, sharing the points up to the branch.
    pub guided: Vec<GuidedWire>,
}

impl LegacyLayout {
    /// Whether node `id` is drawn as layout rather than as a canvas node.
    #[must_use]
    pub fn hides(&self, id: u32) -> bool {
        self.folded.contains(&id) || self.notes.iter().any(|(n, _)| *n == id)
    }

    /// The node ids drawn as layout.
    #[must_use]
    pub fn hidden(&self) -> BTreeSet<u32> {
        self.folded
            .iter()
            .copied()
            .chain(self.notes.iter().map(|(n, _)| *n))
            .collect()
    }
}

/// The default frame width and height that fit `text` between [`NOTE_MIN_WIDTH`] and
/// [`NOTE_MAX_WIDTH`].
fn note_fit_size(text: &str) -> [f32; 2] {
    let lines = text.lines().count().max(1);
    let widest = text.lines().map(|l| l.chars().count()).max().unwrap_or(0);
    let width = (NOTE_CHAR * widest as f32 + 24.0).clamp(NOTE_MIN_WIDTH, NOTE_MAX_WIDTH);
    let height = (COMMENT_HEADER + NOTE_LINE * lines as f32 + 16.0).max(COMMENT_MIN_SIZE);
    [width, height]
}

/// The frame a note with `text` at `at` draws as: its minimum corner on `at`, sized to fit the
/// text between [`NOTE_MIN_WIDTH`] and [`NOTE_MAX_WIDTH`].
#[must_use]
pub fn note_frame(at: (f64, f64), text: &str) -> CommentFrame {
    let [width, height] = note_fit_size(text);
    let min = [at.0 as f32, at.1 as f32];
    CommentFrame {
        title: text.to_string(),
        min,
        max: [min[0] + width, min[1] + height],
    }
}

/// View-state box of a resized note frame relative to its document node's `at` corner: kept off
/// the undo stack (ADR-13583).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct NoteBox {
    /// Offset of the frame's minimum corner from the note node's `at` (canvas points).
    pub offset: [f32; 2],
    /// Frame width and height (canvas points).
    pub size: [f32; 2],
}

/// Reads how `graph`'s notes and reroutes draw on the canvas. Cost is linear in the edges for
/// each round of the fold, and the fold settles in at most one round per reroute.
#[must_use]
pub fn legacy_layout(graph: &ProcGraph) -> LegacyLayout {
    let _span = tracing::trace_span!("procgen_legacy_layout").entered();
    let ty = |id: u32| graph.nodes.get(&id).map(|n| n.ty.as_str());
    let notes = graph
        .nodes
        .iter()
        .filter(|(_, n)| n.ty == "note")
        .map(|(id, n)| {
            let text = n
                .settings
                .get("text")
                .and_then(SettingValue::as_text)
                .unwrap_or("");
            (*id, note_frame(n.at, text))
        })
        .collect();
    let mut incoming: BTreeMap<u32, Vec<usize>> = BTreeMap::new();
    let mut outgoing: BTreeMap<u32, Vec<usize>> = BTreeMap::new();
    for (k, e) in graph.edges.iter().enumerate() {
        incoming.entry(e.to.0).or_default().push(k);
        outgoing.entry(e.from.0).or_default().push(k);
    }
    let real = |id: u32| ty(id).is_some_and(|t| t != "note" && t != "reroute");
    let mut folded: BTreeSet<u32> = graph
        .nodes
        .iter()
        .filter(|(_, n)| n.ty == "reroute")
        .map(|(id, _)| *id)
        .collect();
    loop {
        let before = folded.len();
        let keep: BTreeSet<u32> = folded
            .iter()
            .copied()
            .filter(|r| {
                let ins = incoming.get(r).map_or(&[][..], Vec::as_slice);
                let outs = outgoing.get(r).map_or(&[][..], Vec::as_slice);
                let [only] = ins else {
                    return false;
                };
                let source = graph.edges[*only].from.0;
                !outs.is_empty()
                    && (real(source) || folded.contains(&source))
                    && outs.iter().all(|k| {
                        let target = graph.edges[*k].to.0;
                        real(target) || folded.contains(&target)
                    })
            })
            .collect();
        // A folded reroute must reach a real output by walking upstream; a loop of reroutes
        // never does.
        folded = keep
            .iter()
            .copied()
            .filter(|r| {
                let mut at = *r;
                for _ in 0..=keep.len() {
                    let Some(&[only]) = incoming.get(&at).map(Vec::as_slice) else {
                        return false;
                    };
                    at = graph.edges[only].from.0;
                    if real(at) {
                        return true;
                    }
                    if !keep.contains(&at) {
                        return false;
                    }
                }
                false
            })
            .collect();
        if folded.len() == before {
            break;
        }
    }
    let mut guided = Vec::new();
    for e in &graph.edges {
        if folded.contains(&e.from.0) || !folded.contains(&e.to.0) {
            continue;
        }
        // Depth-first through the folded reroutes. Each folded reroute has one incoming edge, so
        // a path never revisits one; the bound guards a malformed graph all the same.
        let mut stack = vec![(e.to.0, vec![e.to.0])];
        while let Some((at, via)) = stack.pop() {
            if via.len() > folded.len() {
                continue;
            }
            for k in outgoing.get(&at).into_iter().flatten().rev() {
                let next = &graph.edges[*k];
                if folded.contains(&next.to.0) {
                    let mut further = via.clone();
                    further.push(next.to.0);
                    stack.push((next.to.0, further));
                } else {
                    guided.push(GuidedWire {
                        from: e.from.clone(),
                        to: next.to.clone(),
                        via: via.clone(),
                    });
                }
            }
        }
    }
    LegacyLayout {
        notes,
        folded,
        guided,
    }
}

/// A document revision's [`LegacyLayout`] and the canvas layout drawn from it: one frame per note
/// and one rerouted wire per [`GuidedWire`], keyed by its index in [`LegacyLayout::guided`].
#[derive(Clone, Debug, Default)]
pub struct LegacyCanvas {
    /// The document revision this was read from.
    pub revision: u64,
    /// The notes and reroutes read from the document.
    pub aids: LegacyLayout,
    /// What the canvas draws and its grips edit.
    pub layout: CanvasLayout<usize>,
    /// `(frame, note)`: the frame each note draws as.
    pub frames: Vec<(u32, u32)>,
}

impl LegacyCanvas {
    /// The canvas layout of `graph` at `revision`. A note whose frame was resized takes its offset
    /// and size from `note_boxes` (view state, kept off the undo stack).
    #[must_use]
    pub fn new(graph: &ProcGraph, revision: u64, note_boxes: &BTreeMap<u32, NoteBox>) -> Self {
        let aids = legacy_layout(graph);
        let mut layout = CanvasLayout::default();
        let mut frames = Vec::with_capacity(aids.notes.len());
        for (note, frame) in &aids.notes {
            let mut frame = frame.clone();
            if let Some(view) = note_boxes.get(note) {
                frame.min = [frame.min[0] + view.offset[0], frame.min[1] + view.offset[1]];
                frame.max = [frame.min[0] + view.size[0], frame.min[1] + view.size[1]];
            }
            if let Ok(id) = layout.add_frame(frame) {
                frames.push((id, *note));
            }
        }
        for (i, wire) in aids.guided.iter().enumerate() {
            let _ = layout.set_points(i, via_points(graph, &wire.via));
        }
        Self {
            revision,
            aids,
            layout,
            frames,
        }
    }

    /// Whether there is anything to draw.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.frames.is_empty() && self.aids.guided.is_empty()
    }

    /// The node moves the grips asked for since the layout was read: a note follows a header drag
    /// ([`LayoutEvent::FrameMoved`]) and every other node whose position lies inside the frame
    /// before that drag (including a folded reroute) moves by the same delta. A point drag already
    /// in `moves` wins over that carry. Any frame resize — including left and top grips that shift
    /// `min` — goes to `note_boxes` as view state instead, and returning a frame to its default fit
    /// clears its entry. A point added or removed on a guided wire is put back: the points are the
    /// document's reroutes, which the grips do not add or delete.
    pub fn moves(
        &mut self,
        graph: &ProcGraph,
        events: &[LayoutEvent],
        note_boxes: &mut BTreeMap<u32, NoteBox>,
    ) -> Vec<(u32, (f64, f64))> {
        let mut moves = BTreeMap::new();
        for (frame, note) in &self.frames {
            let (Some(f), Some(n)) = (self.layout.frame(*frame), graph.nodes.get(note)) else {
                continue;
            };
            let header_moved = events
                .iter()
                .any(|e| matches!(e, LayoutEvent::FrameMoved { frame: moved_id, .. } if moved_id == frame));
            if header_moved {
                let offset = note_boxes.get(note).map_or([0.0, 0.0], |v| v.offset);
                let target = [f.min[0] - offset[0], f.min[1] - offset[1]];
                let old = [n.at.0 as f32, n.at.1 as f32];
                if moved(old, target) {
                    let delta = [target[0] - old[0], target[1] - old[1]];
                    moves.insert(*note, (f64::from(target[0]), f64::from(target[1])));
                    // The frame in `layout` is already at the dragged position. Shift it back by
                    // the note's delta to recover the rectangle that contained the other nodes.
                    let old_min = [f.min[0] - delta[0], f.min[1] - delta[1]];
                    let old_max = [f.max[0] - delta[0], f.max[1] - delta[1]];
                    for (&id, node) in &graph.nodes {
                        if id == *note || moves.contains_key(&id) {
                            continue;
                        }
                        let at = [node.at.0 as f32, node.at.1 as f32];
                        if crate::graph_kit::frames::holds(old_min, old_max, at) {
                            moves.insert(id, (f64::from(at[0] + delta[0]), f64::from(at[1] + delta[1])));
                        }
                    }
                }
            } else {
                let offset = [f.min[0] - n.at.0 as f32, f.min[1] - n.at.1 as f32];
                let size = [f.max[0] - f.min[0], f.max[1] - f.min[1]];
                let text = n
                    .settings
                    .get("text")
                    .and_then(SettingValue::as_text)
                    .unwrap_or("");
                let fit_size = note_fit_size(text);
                if moved(offset, [0.0, 0.0]) || moved(size, fit_size) {
                    note_boxes.insert(*note, NoteBox { offset, size });
                } else {
                    note_boxes.remove(note);
                }
            }
        }
        for (i, wire) in self.aids.guided.iter().enumerate() {
            let points = self.layout.points(&i);
            if points.len() != wire.via.len() {
                let _ = self.layout.set_points(i, via_points(graph, &wire.via));
                continue;
            }
            for (r, p) in wire.via.iter().zip(points) {
                if let Some(n) = graph.nodes.get(r)
                    && moved([n.at.0 as f32, n.at.1 as f32], *p)
                {
                    moves.insert(*r, (f64::from(p[0]), f64::from(p[1])));
                }
            }
        }
        moves.into_iter().collect()
    }
}

/// Whether two canvas points are more than half a point apart on either axis.
fn moved(a: [f32; 2], b: [f32; 2]) -> bool {
    (a[0] - b[0]).abs() > 0.5 || (a[1] - b[1]).abs() > 0.5
}

/// The canvas positions of the reroutes `via`.
fn via_points(graph: &ProcGraph, via: &[u32]) -> Vec<[f32; 2]> {
    via.iter()
        .filter_map(|r| graph.nodes.get(r))
        .map(|n| [n.at.0 as f32, n.at.1 as f32])
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_procgen::{Edge, NodeEntry, ProcNodeRegistry};

    fn node(ty: &str, x: f64) -> NodeEntry {
        let mut n = NodeEntry::new(ty);
        n.at = (x, 0.0);
        n
    }

    /// `graph` with its folded reroutes gone and each guided wire as a direct edge: what the
    /// canvas shows as nodes and wires.
    fn as_drawn(graph: &ProcGraph, layout: &LegacyLayout) -> ProcGraph {
        let mut drawn = graph.clone();
        drawn.nodes.retain(|id, _| !layout.folded.contains(id));
        drawn
            .edges
            .retain(|e| !layout.folded.contains(&e.from.0) && !layout.folded.contains(&e.to.0));
        for w in &layout.guided {
            drawn.edges.push(Edge {
                from: w.from.clone(),
                to: w.to.clone(),
            });
        }
        drawn
    }

    /// Graph 1 -> reroute 10 -> reroute 11 -> {2.a, reroute 12 -> 3.a}, plus an unconnected
    /// reroute 13, a half-connected reroute 14 (1 -> 14, nothing out), a reroute loop 15 <-> 16
    /// and a note 20.
    fn sample() -> ProcGraph {
        let mut g = ProcGraph::default();
        g.nodes.insert(1, node("sample.region", 0.0));
        g.nodes.insert(2, node("density.curve", 400.0));
        g.nodes.insert(3, node("density.curve", 400.0));
        for (id, x) in [(10, 100.0), (11, 200.0), (12, 300.0), (13, 50.0), (14, 60.0)] {
            g.nodes.insert(id, node("reroute", x));
        }
        g.nodes.insert(15, node("reroute", 70.0));
        g.nodes.insert(16, node("reroute", 80.0));
        let mut note = node("note", -40.0);
        note.settings
            .insert("text".into(), SettingValue::Str("rocks here\nand here".into()));
        g.nodes.insert(20, note);
        g.edges = vec![
            Edge::new(1, "out", 10, "in"),
            Edge::new(10, "out", 11, "in"),
            Edge::new(11, "out", 2, "in"),
            Edge::new(11, "out", 12, "in"),
            Edge::new(12, "out", 3, "in"),
            Edge::new(1, "out", 14, "in"),
            Edge::new(15, "out", 16, "in"),
            Edge::new(16, "out", 15, "in"),
        ];
        g
    }

    #[test]
    fn log_05_a_branching_reroute_chain_folds_into_guided_wires() {
        let layout = legacy_layout(&sample());
        assert_eq!(layout.folded, BTreeSet::from([10, 11, 12]));
        let mut wires = layout.guided.clone();
        wires.sort();
        assert_eq!(
            wires,
            vec![
                GuidedWire {
                    from: (1, "out".into()),
                    to: (2, "in".into()),
                    via: vec![10, 11],
                },
                GuidedWire {
                    from: (1, "out".into()),
                    to: (3, "in".into()),
                    via: vec![10, 11, 12],
                },
            ]
        );
    }

    #[test]
    fn log_05_unconnected_half_connected_and_looped_reroutes_stay_nodes() {
        let layout = legacy_layout(&sample());
        for id in [13, 14, 15, 16] {
            assert!(!layout.hides(id), "reroute {id} stays a canvas node");
        }
        // A reroute fed by two edges keeps both: it is not folded.
        let mut g = sample();
        g.nodes.insert(4, node("sample.region", 0.0));
        g.edges.push(Edge::new(4, "out", 10, "in"));
        let layout = legacy_layout(&g);
        assert!(layout.folded.is_empty(), "{:?}", layout.folded);
        assert!(layout.guided.is_empty());
    }

    #[test]
    fn log_05_the_drawn_graph_keeps_the_pin_connectivity() {
        let registry = ProcNodeRegistry::with_builtins();
        let mut graphs = vec![sample()];
        let mut joined = sample();
        joined.nodes.insert(4, node("sample.region", 0.0));
        joined.edges.push(Edge::new(4, "out", 10, "in"));
        graphs.push(joined);
        for g in graphs {
            let layout = legacy_layout(&g);
            assert_eq!(
                as_drawn(&g, &layout).graph_hash(&registry),
                g.graph_hash(&registry),
                "the reroute-collapsed edges are the same"
            );
        }
    }

    #[test]
    fn log_05_a_note_draws_as_a_frame_at_its_position() {
        let layout = legacy_layout(&sample());
        let [(id, frame)] = layout.notes.as_slice() else {
            panic!("one note: {:?}", layout.notes);
        };
        assert_eq!(*id, 20);
        assert_eq!(frame.title, "rocks here\nand here");
        assert_eq!(frame.min, [-40.0, 0.0]);
        assert_eq!(frame.max[0] - frame.min[0], NOTE_MIN_WIDTH);
        assert!(frame.max[1] - frame.min[1] >= COMMENT_HEADER + 2.0 * NOTE_LINE);
        assert!(layout.hides(20));
        let long = note_frame((0.0, 0.0), &"x".repeat(400));
        assert_eq!(long.max[0], NOTE_MAX_WIDTH);
    }

    #[test]
    fn log_05_procgen_layout_drags_move_document_nodes_and_resizes_stay_view_state() {
        let g = sample();
        let mut note_boxes = BTreeMap::new();
        let mut canvas = LegacyCanvas::new(&g, 7, &note_boxes);
        assert_eq!(canvas.revision, 7);
        assert_eq!(canvas.layout.frames().len(), 1);
        assert_eq!(canvas.layout.reroutes().len(), 2);
        assert!(
            canvas.moves(&g, &[], &mut note_boxes).is_empty(),
            "nothing moved yet"
        );
        // A resize is remembered as view state without emitting a document move.
        let (frame, _) = canvas.frames[0];
        let f = canvas.layout.frame(frame).cloned().expect("frame");
        let resized_frame = CommentFrame {
            title: f.title.clone(),
            min: f.min,
            max: [f.max[0] + 50.0, f.max[1]],
        };
        canvas.layout.set_frame(frame, resized_frame).expect("set");
        assert!(canvas.moves(&g, &[], &mut note_boxes).is_empty());
        assert_eq!(
            note_boxes.get(&20).map(|b| b.size[0]),
            Some(NOTE_MIN_WIDTH + 50.0)
        );
        // A frame header drag moves the note while keeping its resized width.
        let f = canvas.layout.frame(frame).cloned().expect("frame");
        let moved_frame = CommentFrame {
            title: f.title.clone(),
            min: [f.min[0] + 10.0, f.min[1] + 20.0],
            max: [f.max[0] + 10.0, f.max[1] + 20.0],
        };
        canvas.layout.set_frame(frame, moved_frame).expect("set");
        // Dragging reroute 11's point on the first wire moves the document reroute.
        let wire = canvas
            .aids
            .guided
            .iter()
            .position(|w| w.via == [10, 11])
            .expect("wire");
        canvas
            .layout
            .set_points(wire, vec![[100.0, 0.0], [210.0, 30.0]])
            .expect("points");
        // A point added on the other wire is put back.
        let other = 1 - wire;
        let mut extra = canvas.layout.points(&other).to_vec();
        extra.push([999.0, 999.0]);
        canvas.layout.set_points(other, extra).expect("points");
        let events = [LayoutEvent::FrameMoved {
            frame,
            travel: egui::vec2(10.0, 20.0),
        }];
        let moves = canvas.moves(&g, &events, &mut note_boxes);
        // The widened frame holds nodes 1, 10, 13, 14, 15 and 16. Reroute 11 is inside too,
        // but its point drag is the move that sticks. 2, 3 and 12 sit outside the frame.
        assert_eq!(
            moves,
            vec![
                (1, (10.0, 20.0)),
                (10, (110.0, 20.0)),
                (11, (210.0, 30.0)),
                (13, (60.0, 20.0)),
                (14, (70.0, 20.0)),
                (15, (80.0, 20.0)),
                (16, (90.0, 20.0)),
                (20, (-30.0, 20.0)),
            ]
        );
        assert_eq!(
            note_boxes.get(&20).map(|b| b.size[0]),
            Some(NOTE_MIN_WIDTH + 50.0)
        );
        assert_eq!(canvas.layout.points(&other).len(), 3, "the added point is gone");
        // The next revision keeps the resized width.
        let again = LegacyCanvas::new(&g, 8, &note_boxes);
        let f = again.layout.frame(again.frames[0].0).expect("frame");
        assert_eq!(f.max[0] - f.min[0], NOTE_MIN_WIDTH + 50.0);
    }

    #[test]
    fn log_05_note_left_and_top_resize_emits_no_document_move() {
        use crate::graph_kit::frames::{FrameGrip, drag_frame};

        let mut g = sample();
        let mut note_boxes = BTreeMap::new();
        let mut canvas = LegacyCanvas::new(&g, 7, &note_boxes);
        let (frame, _) = canvas.frames[0];
        let initial = canvas.layout.frame(frame).cloned().expect("frame");

        // Every resize grip that shifts `min` (left, top, NW, NE, SW) stays view state only.
        for grip in [
            FrameGrip::Resize {
                left: true,
                right: false,
                top: false,
                bottom: false,
            },
            FrameGrip::Resize {
                left: false,
                right: false,
                top: true,
                bottom: false,
            },
            FrameGrip::Resize {
                left: true,
                right: false,
                top: true,
                bottom: false,
            },
            FrameGrip::Resize {
                left: false,
                right: true,
                top: true,
                bottom: false,
            },
            FrameGrip::Resize {
                left: true,
                right: false,
                top: false,
                bottom: true,
            },
        ] {
            let (min, max) = drag_frame(initial.min, initial.max, grip, egui::vec2(-30.0, -25.0));
            let resized = CommentFrame {
                title: initial.title.clone(),
                min,
                max,
            };
            canvas.layout.set_frame(frame, resized.clone()).expect("set");
            let moves = canvas.moves(&g, &[], &mut note_boxes);
            assert!(
                moves.is_empty(),
                "resize grip {grip:?} must emit no document move: {moves:?}"
            );
            let rebuilt = LegacyCanvas::new(&g, 8, &note_boxes);
            let restored = rebuilt.layout.frame(rebuilt.frames[0].0).expect("frame");
            assert_eq!(restored.min, resized.min);
            assert_eq!(restored.max, resized.max);
        }

        // Leave the frame resized on both left and top, then drag its header: the document node
        // moves by the header travel while the view-state offset and size stay intact across undo.
        let left_top = CommentFrame {
            title: initial.title.clone(),
            min: [initial.min[0] - 30.0, initial.min[1] - 25.0],
            max: initial.max,
        };
        canvas.layout.set_frame(frame, left_top.clone()).expect("set");
        assert!(canvas.moves(&g, &[], &mut note_boxes).is_empty());

        let travel = egui::vec2(40.0, 15.0);
        let moved_frame = CommentFrame {
            title: left_top.title.clone(),
            min: [left_top.min[0] + travel.x, left_top.min[1] + travel.y],
            max: [left_top.max[0] + travel.x, left_top.max[1] + travel.y],
        };
        canvas.layout.set_frame(frame, moved_frame.clone()).expect("set");
        let events = [LayoutEvent::FrameMoved { frame, travel }];
        let moves = canvas.moves(&g, &events, &mut note_boxes);
        // The resized frame, shifted back by the header travel, holds 1, 10, 13, 14, 15 and 16.
        // Reroute 11 at x = 200 is outside that rectangle.
        assert_eq!(
            moves,
            vec![
                (1, (40.0, 15.0)),
                (10, (140.0, 15.0)),
                (13, (90.0, 15.0)),
                (14, (100.0, 15.0)),
                (15, (110.0, 15.0)),
                (16, (120.0, 15.0)),
                (20, (0.0, 15.0)),
            ]
        );

        let old_at = g.nodes.get(&20).expect("note").at;
        let note_at = moves.iter().find(|(id, _)| *id == 20).expect("note move").1;
        g.nodes.get_mut(&20).expect("note").at = note_at;
        let after_move = LegacyCanvas::new(&g, 9, &note_boxes);
        let after_f = after_move.layout.frame(after_move.frames[0].0).expect("frame");
        assert_eq!(after_f.min, moved_frame.min);
        assert_eq!(after_f.max, moved_frame.max);

        // Undoing the document move restores the exact pre-drag resized frame.
        g.nodes.get_mut(&20).expect("note").at = old_at;
        let after_undo = LegacyCanvas::new(&g, 10, &note_boxes);
        let undo_f = after_undo.layout.frame(after_undo.frames[0].0).expect("frame");
        assert_eq!(undo_f.min, left_top.min);
        assert_eq!(undo_f.max, left_top.max);
    }

    #[test]
    fn kib_editor_graph_interaction_note_drag_carries_contained_nodes() {
        let g = sample();
        let mut note_boxes = BTreeMap::new();
        let mut canvas = LegacyCanvas::new(&g, 1, &note_boxes);
        let (frame, _) = canvas.frames[0];
        let f = canvas.layout.frame(frame).cloned().expect("frame");
        let moved_frame = CommentFrame {
            title: f.title.clone(),
            min: [f.min[0] + 10.0, f.min[1] + 20.0],
            max: [f.max[0] + 10.0, f.max[1] + 20.0],
        };
        canvas.layout.set_frame(frame, moved_frame).expect("set");
        let moves = canvas.moves(
            &g,
            &[LayoutEvent::FrameMoved {
                frame,
                travel: egui::vec2(10.0, 20.0),
            }],
            &mut note_boxes,
        );
        let at = |id| moves.iter().find(|(n, _)| *n == id).map(|(_, p)| *p);
        assert_eq!(at(1), Some((10.0, 20.0)), "a node inside the frame travels");
        assert_eq!(at(10), Some((110.0, 20.0)), "a folded reroute inside travels");
        assert_eq!(at(11), None, "a node outside the frame stays");
        assert_eq!(at(2), None, "a node outside the frame stays");
        assert_eq!(at(20), Some((-30.0, 20.0)));
    }

    #[test]
    fn log_05_resizing_note_back_to_fit_clears_view_state() {
        let g = sample();
        let mut note_boxes = BTreeMap::new();
        let mut canvas = LegacyCanvas::new(&g, 7, &note_boxes);
        let (frame, _) = canvas.frames[0];
        let fit = canvas.layout.frame(frame).cloned().expect("frame");
        let wider = CommentFrame {
            title: fit.title.clone(),
            min: fit.min,
            max: [fit.max[0] + 50.0, fit.max[1]],
        };
        canvas.layout.set_frame(frame, wider).expect("set");
        assert!(canvas.moves(&g, &[], &mut note_boxes).is_empty());
        assert!(note_boxes.contains_key(&20));

        // Resizing back to the default fit clears the view-state override instead of snapping back.
        canvas.layout.set_frame(frame, fit.clone()).expect("set");
        assert!(canvas.moves(&g, &[], &mut note_boxes).is_empty());
        assert!(
            !note_boxes.contains_key(&20),
            "returning a note frame to its fit size clears the view-state entry"
        );
        let rebuilt = LegacyCanvas::new(&g, 8, &note_boxes);
        let after = rebuilt.layout.frame(rebuilt.frames[0].0).expect("frame");
        assert_eq!(after.min, fit.min);
        assert_eq!(after.max, fit.max);
    }
}
