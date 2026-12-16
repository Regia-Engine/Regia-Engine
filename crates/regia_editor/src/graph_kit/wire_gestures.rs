// SPDX-License-Identifier: MPL-2.0
//! Wire-editing gestures shared by every node-graph canvas (v0.9.1): the cut stroke, the
//! node-onto-wire splice and the wire-end relink, and the pointer state that detects each.
//!
//! The modifier conventions follow [`super::connect_feedback`]: **Alt is destructive, Command
//! moves, a plain drag selects or drops**.
//!
//! - **Cut** — Alt + drag across the canvas (starting on empty canvas, not a pin) draws a stroke;
//!   on release the host removes every wire the stroke crossed, in one undo step.
//! - **Insert** — a node (new or dragged) dropped on a wire splices it in: the wire's output to
//!   the node's input, the node's output to the wire's old target. When the pin types do not
//!   match, nothing changes and the host shows a hint.
//! - **Relink** — Command + drag a wire's end off its pin onto another compatible pin moves that
//!   end, keeping the other end, in one undo step.
//!
//! The geometry is pure and takes wires already tessellated to polylines (graph space): a host
//! passes the polyline [`super::reroute::reroute_path`] gives a rerouted wire, and the samples of
//! a plain Bézier (the material graph tessellates those in its own wire-hit module; other graphs
//! have their own). This keeps the shared hit tests allocation-free except for the returned key
//! list: they never build a per-wire Vec, so a large graph does not churn the frame allocator.
//!
//! Every hit test that can exceed 0.1 ms on a large graph runs under a `tracing` span so a
//! profiler can attribute it.

use egui::Pos2;
use egui::emath::TSTransform;
use egui_snarl::{InPinId, OutPinId};

use super::connect_feedback::{PointerRead, pin_at};
use super::overlay::PinKey;

/// How near (canvas points) a cut stroke or a dropped node must come to a wire to touch it.
pub const WIRE_TOUCH: f32 = 6.0;

/// Distance from `p` to the segment `a`..`b`.
#[must_use]
pub fn point_segment_distance(p: Pos2, a: Pos2, b: Pos2) -> f32 {
    let ab = b - a;
    let len2 = ab.length_sq();
    let t = if len2 > 0.0 {
        ((p - a).dot(ab) / len2).clamp(0.0, 1.0)
    } else {
        0.0
    };
    (a + ab * t - p).length()
}

/// The signed area (twice the triangle area) of `(a, b, c)`: positive when `c` is left of the
/// directed line `a` → `b`.
#[must_use]
fn orient(a: Pos2, b: Pos2, c: Pos2) -> f32 {
    (b.x - a.x) * (c.y - a.y) - (b.y - a.y) * (c.x - a.x)
}

/// Whether the closed segment `a0`..`a1` and `b0`..`b1` intersect (properly, or touching at an
/// endpoint or along a collinear overlap).
#[must_use]
pub fn segments_cross(a0: Pos2, a1: Pos2, b0: Pos2, b1: Pos2) -> bool {
    let d1 = orient(b0, b1, a0);
    let d2 = orient(b0, b1, a1);
    let d3 = orient(a0, a1, b0);
    let d4 = orient(a0, a1, b1);
    if ((d1 > 0.0 && d2 < 0.0) || (d1 < 0.0 && d2 > 0.0))
        && ((d3 > 0.0 && d4 < 0.0) || (d3 < 0.0 && d4 > 0.0))
    {
        return true;
    }
    // Collinear: an endpoint of one lies on the other segment.
    (d1 == 0.0 && on_segment(b0, b1, a0))
        || (d2 == 0.0 && on_segment(b0, b1, a1))
        || (d3 == 0.0 && on_segment(a0, a1, b0))
        || (d4 == 0.0 && on_segment(a0, a1, b1))
}

/// Whether `p` lies on the closed segment `a`..`b`, given `p` is collinear with it.
fn on_segment(a: Pos2, b: Pos2, p: Pos2) -> bool {
    p.x >= a.x.min(b.x) && p.x <= a.x.max(b.x) && p.y >= a.y.min(b.y) && p.y <= a.y.max(b.y)
}

/// The shortest distance between the closed segments `a0`..`a1` and `b0`..`b1`: zero when they
/// cross (or touch), otherwise the nearest endpoint to the other segment.
#[must_use]
pub fn segment_segment_distance(a0: Pos2, a1: Pos2, b0: Pos2, b1: Pos2) -> f32 {
    if segments_cross(a0, a1, b0, b1) {
        return 0.0;
    }
    [
        point_segment_distance(a0, b0, b1),
        point_segment_distance(a1, b0, b1),
        point_segment_distance(b0, a0, a1),
        point_segment_distance(b1, a0, a1),
    ]
    .into_iter()
    .fold(f32::INFINITY, f32::min)
}

/// The wire keys `stroke` crosses: for each wire, whether any stroke segment comes within
/// `threshold` of any wire segment. Returns the keys in wire order, each at most once. `stroke`
/// is the ordered pointer samples (graph space); `wires` yields one polyline per wire.
///
/// No per-wire allocation is made here, so the cost is the product of the stroke length and the
/// wire count — the reason a cut on a very large graph runs under a span.
pub fn cut_wires<'a, K>(
    stroke: &[Pos2],
    wires: impl IntoIterator<Item = (K, &'a [Pos2])>,
    threshold: f32,
) -> Vec<K> {
    let _span = tracing::trace_span!(target: "regia_editor", "graph.wire_cut_hit").entered();
    let mut cut = Vec::new();
    for (key, polyline) in wires {
        if polyline_crosses(stroke, polyline, threshold) {
            cut.push(key);
        }
    }
    cut
}

/// Whether any segment of `stroke` comes within `threshold` of any segment of `wire`.
fn polyline_crosses(stroke: &[Pos2], wire: &[Pos2], threshold: f32) -> bool {
    for pair in stroke.windows(2) {
        let (a0, a1) = (pair[0], pair[1]);
        for wpair in wire.windows(2) {
            if segment_segment_distance(a0, a1, wpair[0], wpair[1]) <= threshold {
                return true;
            }
        }
    }
    false
}

/// The wire key nearest `p` within `threshold`, if any: which wire a dropped node lands on.
/// Ties go to the wire that appears first.
pub fn wire_at<'a, K>(
    p: Pos2,
    wires: impl IntoIterator<Item = (K, &'a [Pos2])>,
    threshold: f32,
) -> Option<K> {
    let _span = tracing::trace_span!(target: "regia_editor", "graph.wire_at").entered();
    let mut best: Option<(f32, K)> = None;
    for (key, polyline) in wires {
        let distance = polyline
            .windows(2)
            .map(|w| point_segment_distance(p, w[0], w[1]))
            .fold(f32::INFINITY, f32::min);
        if distance <= threshold && best.as_ref().is_none_or(|(d, _)| distance < *d) {
            best = Some((distance, key));
        }
    }
    best.map(|(_, key)| key)
}

/// The two wires a splice replaces one crossed wire with. A node dropped on the wire
/// `out → target` with a free input `node_in` and a free output `node_out` becomes
/// `out → node_in` (the head) and `node_out → target` (the tail). The host checks the pin types
/// (its own verdict, as in [`super::connect_feedback`]) before it commits; when they do not
/// match it makes no change and shows a hint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Splice {
    /// The wire's old output to the node's input.
    pub head: (OutPinId, InPinId),
    /// The node's output to the wire's old input.
    pub tail: (OutPinId, InPinId),
}

impl Splice {
    /// The splice of `out → target` through `node_in` and `node_out`.
    #[must_use]
    pub fn new(out: OutPinId, target: InPinId, node_in: InPinId, node_out: OutPinId) -> Self {
        Self {
            head: (out, node_in),
            tail: (node_out, target),
        }
    }
}

/// One end of a wire moved to another pin (a relink): the end that moved and where it was and
/// now is. The host applies it as one disconnect plus one connect in a single undo step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Relink {
    /// The pin whose end was dragged off.
    pub from: PinKey,
    /// The pin at the other end of the wire (kept).
    pub remote: PinKey,
    /// The pin the dragged end landed on.
    pub to: PinKey,
}

impl Relink {
    /// The wire being relinked, as an `(output, input)` pair.
    #[must_use]
    pub fn wire(&self) -> Option<(OutPinId, InPinId)> {
        match (self.remote, self.from) {
            (PinKey::Out(out), PinKey::In(inp)) | (PinKey::In(inp), PinKey::Out(out)) => Some((out, inp)),
            _ => None,
        }
    }

    /// The wire after the relink, as an `(output, input)` pair.
    #[must_use]
    pub fn relinked(&self) -> Option<(OutPinId, InPinId)> {
        match (self.remote, self.to) {
            (PinKey::Out(out), PinKey::In(inp)) | (PinKey::In(inp), PinKey::Out(out)) => Some((out, inp)),
            _ => None,
        }
    }
}

/// One canvas's wire gestures: the cut stroke in progress and the relink in progress, read from
/// the pointer like [`super::connect_feedback`] (which owns the pin break and the wire yank).
#[derive(Clone, Debug, Default)]
pub struct WireGestures {
    /// The cut stroke being drawn (graph-space samples in order), while Alt is held on empty
    /// canvas.
    stroke: Option<Vec<Pos2>>,
    /// A wire end picked up by a Command drag, until its release.
    relink: Option<Relink>,
    /// The frame the last cut release was reported in (a release is acted on once per frame).
    cut_at: Option<u64>,
    /// The frame the last relink release was reported in.
    relinked_at: Option<u64>,
}

impl WireGestures {
    /// Updates the gestures for this pass. `pins` are the canvas's recorded pins (graph space);
    /// `remotes` the pin wired to `pin` (so a Command drag starting on a wired end is a relink).
    /// An Alt drag that starts on empty canvas grows a cut stroke; releasing it reports the
    /// stroke through [`WireGestures::take_cut`].
    pub fn update(
        &mut self,
        read: &PointerRead,
        to_global: TSTransform,
        pins: &[(PinKey, Pos2)],
        remotes: impl Fn(PinKey) -> Vec<PinKey>,
    ) {
        let origin = read.origin.map(|at| to_global.inverse() * at);
        let pointer = read.pointer.map(|at| to_global.inverse() * at);
        let on_pin = |at: Pos2| pin_at(pins, to_global, to_global * at);

        // The cut stroke: an Alt drag that began on empty canvas.
        if read.dragging && read.alt {
            let started_on_pin = origin.and_then(on_pin).is_some();
            if !started_on_pin && let Some(pointer) = pointer {
                if self.stroke.is_none() {
                    self.stroke = Some(vec![origin.unwrap_or(pointer)]);
                }
                if let Some(stroke) = self.stroke.as_mut() {
                    stroke.push(pointer);
                }
                self.relink = None;
                return;
            }
        }

        // A relink: a Command drag that began on a wired pin.
        if read.dragging
            && read.command
            && let Some(pin) = origin.and_then(on_pin)
            && let Some(remote) = remotes(pin).into_iter().next()
        {
            if self.relink.as_ref().is_none_or(|r| r.from != pin) {
                self.relink = Some(Relink {
                    from: pin,
                    remote,
                    to: pin,
                });
            }
            if let Some(relink) = self.relink.as_mut() {
                relink.to = pointer.and_then(on_pin).unwrap_or(pin);
            }
            self.stroke = None;
            return;
        }

        // No active gesture: clear anything half-done.
        if !read.dragging && !read.released {
            self.stroke = None;
            self.relink = None;
        }
    }

    /// The cut stroke being drawn (for hover feedback: highlight the wires it would cut).
    #[must_use]
    pub fn stroke(&self) -> Option<&[Pos2]> {
        self.stroke.as_deref()
    }

    /// The relink in progress (for a live preview of where the end would land).
    #[must_use]
    pub fn relink(&self) -> Option<&Relink> {
        self.relink.as_ref()
    }

    /// The completed cut stroke when an Alt drag on empty canvas is released this frame, once
    /// per frame. The host removes every wire [`cut_wires`] crosses, in one undo step.
    pub fn take_cut(&mut self, read: &PointerRead) -> Option<Vec<Pos2>> {
        if !read.released || self.cut_at == Some(read.frame) {
            return None;
        }
        let stroke = self.stroke.take()?;
        self.cut_at = Some(read.frame);
        Some(stroke)
    }

    /// The relink when a Command drag off a pin is released this frame, once per frame, if the
    /// release landed on a different pin. The host moves that wire's end, in one undo step.
    pub fn take_relink(&mut self, read: &PointerRead) -> Option<Relink> {
        if !read.released || self.relinked_at == Some(read.frame) {
            return None;
        }
        let relink = self.relink.take()?;
        self.relinked_at = Some(read.frame);
        (relink.from != relink.to).then_some(relink)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::pos2;

    fn inp(node: usize) -> PinKey {
        PinKey::In(InPinId {
            node: egui_snarl::NodeId(node),
            input: 0,
        })
    }

    fn out(node: usize) -> PinKey {
        PinKey::Out(OutPinId {
            node: egui_snarl::NodeId(node),
            output: 0,
        })
    }

    #[test]
    fn point_segment_distance_clamps_to_the_segment() {
        // Perpendicular drop onto the middle.
        assert!(
            (point_segment_distance(pos2(50.0, 30.0), pos2(0.0, 0.0), pos2(100.0, 0.0)) - 30.0).abs() < 1e-5
        );
        // Beyond an endpoint: the distance is to the endpoint.
        assert!(
            (point_segment_distance(pos2(140.0, 30.0), pos2(0.0, 0.0), pos2(100.0, 0.0)) - 50.0).abs() < 1e-5
        );
        // On the segment.
        assert!(point_segment_distance(pos2(50.0, 0.0), pos2(0.0, 0.0), pos2(100.0, 0.0)) < 1e-6);
    }

    #[test]
    fn crossing_segments_have_zero_distance_and_non_crossing_measure_endpoints() {
        // Properly crossing: a shallow X whose four endpoints are far apart.
        assert_eq!(
            segment_segment_distance(
                pos2(0.0, 0.0),
                pos2(100.0, 100.0),
                pos2(0.0, 100.0),
                pos2(100.0, 0.0)
            ),
            0.0
        );
        // Collinear overlap.
        assert_eq!(
            segment_segment_distance(
                pos2(0.0, 0.0),
                pos2(100.0, 0.0),
                pos2(50.0, 0.0),
                pos2(150.0, 0.0)
            ),
            0.0
        );
        // Endpoint touch.
        assert_eq!(
            segment_segment_distance(
                pos2(0.0, 0.0),
                pos2(100.0, 0.0),
                pos2(100.0, 0.0),
                pos2(100.0, 60.0)
            ),
            0.0
        );
        // Disjoint: the nearest endpoints are 20 apart.
        assert!(
            (segment_segment_distance(
                pos2(0.0, 0.0),
                pos2(100.0, 0.0),
                pos2(0.0, 20.0),
                pos2(100.0, 20.0)
            ) - 20.0)
                .abs()
                < 1e-5
        );
    }

    #[test]
    fn cut_wires_returns_each_crossed_wire_once_in_order() {
        // A horizontal stroke crossing two wires and missing a third.
        let stroke = vec![pos2(0.0, 0.0), pos2(100.0, 0.0)];
        let a = vec![pos2(20.0, -50.0), pos2(20.0, 50.0)];
        let miss = vec![pos2(0.0, -40.0), pos2(100.0, -40.0)];
        let b = vec![pos2(80.0, -50.0), pos2(80.0, 50.0)];
        let wires = [
            ("vertical-a", a.as_slice()),
            ("miss", miss.as_slice()),
            ("vertical-b", b.as_slice()),
        ];
        assert_eq!(
            cut_wires(&stroke, wires, WIRE_TOUCH),
            vec!["vertical-a", "vertical-b"]
        );
    }

    #[test]
    fn cut_wires_respects_the_threshold() {
        let stroke = vec![pos2(0.0, 0.0), pos2(100.0, 0.0)];
        // A wire 10 points away is within a threshold of 12 but not of 6.
        let far = vec![pos2(0.0, 10.0), pos2(100.0, 10.0)];
        let wires = [("far", far.as_slice())];
        assert_eq!(cut_wires(&stroke, wires, 12.0), vec!["far"]);
        assert!(cut_wires(&stroke, wires, 6.0).is_empty());
    }

    #[test]
    fn wire_at_returns_the_nearest_wire_within_threshold() {
        let p = pos2(50.0, 0.0);
        let a = vec![pos2(0.0, 0.0), pos2(100.0, 0.0)];
        let b = vec![pos2(0.0, 30.0), pos2(100.0, 30.0)];
        let wires = [("a", a.as_slice()), ("b", b.as_slice())];
        assert_eq!(wire_at(p, wires, WIRE_TOUCH), Some("a"));
        let a = vec![pos2(0.0, 0.0), pos2(100.0, 0.0)];
        assert_eq!(wire_at(pos2(50.0, 50.0), [("a", a.as_slice())], WIRE_TOUCH), None);
    }

    #[test]
    fn splice_wires_the_output_to_the_input_and_the_output_to_the_target() {
        let (a_out, b_in) = (
            OutPinId {
                node: egui_snarl::NodeId(0),
                output: 0,
            },
            InPinId {
                node: egui_snarl::NodeId(1),
                input: 0,
            },
        );
        let (node_in, node_out) = (
            InPinId {
                node: egui_snarl::NodeId(2),
                input: 0,
            },
            OutPinId {
                node: egui_snarl::NodeId(2),
                output: 0,
            },
        );
        let splice = Splice::new(a_out, b_in, node_in, node_out);
        assert_eq!(splice.head, (a_out, node_in), "out -> node.in");
        assert_eq!(splice.tail, (node_out, b_in), "node.out -> old target");
    }

    #[test]
    fn relink_wire_reports_the_old_and_new_wire() {
        let (a_out, b_in, c_in) = (
            OutPinId {
                node: egui_snarl::NodeId(0),
                output: 0,
            },
            InPinId {
                node: egui_snarl::NodeId(1),
                input: 0,
            },
            InPinId {
                node: egui_snarl::NodeId(2),
                input: 0,
            },
        );
        let relink = Relink {
            from: inp(1),
            remote: out(0),
            to: inp(2),
        };
        assert_eq!(relink.wire(), Some((a_out, b_in)));
        assert_eq!(
            relink.relinked(),
            Some((a_out, c_in)),
            "the input end moved, the output stays"
        );
    }

    fn drag(from: Pos2, to: Pos2) -> PointerRead {
        PointerRead {
            origin: Some(from),
            pointer: Some(to),
            dragging: true,
            frame: 1,
            ..PointerRead::default()
        }
    }

    #[test]
    fn an_alt_drag_on_empty_canvas_grows_a_cut_stroke_and_release_reports_it() {
        let pins = vec![(out(0), pos2(100.0, 0.0)), (inp(1), pos2(0.0, 0.0))];
        let mut gestures = WireGestures::default();
        let mut read = drag(pos2(50.0, 80.0), pos2(60.0, 60.0));
        read.alt = true;
        gestures.update(&read, TSTransform::IDENTITY, &pins, |_| Vec::new());
        assert_eq!(gestures.stroke().map(|s| s.len()), Some(2), "origin + one sample");
        let more = drag(pos2(50.0, 80.0), pos2(70.0, 40.0));
        let mut more = PointerRead { alt: true, ..more };
        more.frame = 2;
        gestures.update(&more, TSTransform::IDENTITY, &pins, |_| Vec::new());
        assert_eq!(gestures.stroke().map(|s| s.len()), Some(3));
        let release = PointerRead {
            released: true,
            pointer: Some(pos2(70.0, 40.0)),
            frame: 3,
            ..PointerRead::default()
        };
        let stroke = gestures.take_cut(&release).expect("the stroke is reported");
        assert_eq!(stroke.len(), 3);
        assert!(gestures.stroke().is_none(), "the stroke is consumed");
    }

    #[test]
    fn an_alt_drag_starting_on_a_pin_is_not_a_cut_stroke() {
        let pins = vec![(out(0), pos2(100.0, 0.0)), (inp(1), pos2(0.0, 0.0))];
        let mut gestures = WireGestures::default();
        let mut read = drag(pos2(100.0, 0.0), pos2(120.0, 40.0));
        read.alt = true;
        gestures.update(&read, TSTransform::IDENTITY, &pins, |_| Vec::new());
        assert!(gestures.stroke().is_none(), "a pin drag is not a cut");
    }

    #[test]
    fn a_command_drag_off_a_wired_pin_is_a_relink_and_release_reports_it() {
        let pins = vec![
            (out(0), pos2(100.0, 0.0)),
            (inp(1), pos2(0.0, 0.0)),
            (inp(2), pos2(0.0, 50.0)),
        ];
        let remotes = |pin: PinKey| if pin == inp(1) { vec![out(0)] } else { Vec::new() };
        let mut gestures = WireGestures::default();
        let mut read = drag(pos2(0.0, 0.0), pos2(0.0, 50.0));
        read.command = true;
        gestures.update(&read, TSTransform::IDENTITY, &pins, remotes);
        assert_eq!(gestures.relink().map(|r| r.from), Some(inp(1)));
        assert_eq!(
            gestures.relink().map(|r| r.to),
            Some(inp(2)),
            "the end follows the pointer"
        );
        let release = PointerRead {
            released: true,
            pointer: Some(pos2(0.0, 50.0)),
            command: true,
            frame: 2,
            ..PointerRead::default()
        };
        let relink = gestures.take_relink(&release).expect("the relink is reported");
        assert_eq!((relink.from, relink.to), (inp(1), inp(2)));
        assert!(gestures.take_relink(&release).is_none(), "once per frame");
    }

    #[test]
    fn a_relink_dropped_back_on_its_own_pin_reports_nothing() {
        let pins = vec![(out(0), pos2(100.0, 0.0)), (inp(1), pos2(0.0, 0.0))];
        let remotes = |pin: PinKey| if pin == inp(1) { vec![out(0)] } else { Vec::new() };
        let mut gestures = WireGestures::default();
        let mut read = drag(pos2(0.0, 0.0), pos2(0.0, 0.0));
        read.command = true;
        gestures.update(&read, TSTransform::IDENTITY, &pins, remotes);
        let release = PointerRead {
            released: true,
            pointer: Some(pos2(0.0, 0.0)),
            command: true,
            frame: 2,
            ..PointerRead::default()
        };
        assert!(gestures.take_relink(&release).is_none(), "no move, no relink");
    }
}
