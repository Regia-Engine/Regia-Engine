// SPDX-License-Identifier: MPL-2.0
//! Shared pointer results for a node canvas: an Alt cut against the curve the canvas draws, and a
//! shift-drag that hits comment frames and folded points the snarl selection does not contain.
//!
//! Alt is destructive and Command moves, the same split as [`super::wire_gestures`]. A cut is one
//! undo step in the host: this module returns the crossed keys and does not edit the document.

use std::collections::BTreeSet;

use egui::{Pos2, Rect};

use egui_snarl::{InPinId, OutPinId};

use super::bezier5;
use super::overlay::PinKey;
use super::wire_gestures::{self, Relink, Splice, WIRE_TOUCH, WireGestures};

/// The position recorded for `key`, when the canvas drew that pin this frame.
#[must_use]
pub fn recorded_pos(pins: &[(PinKey, Pos2)], key: PinKey) -> Option<Pos2> {
    pins.iter().find(|(pin, _)| *pin == key).map(|(_, at)| *at)
}

/// Keys of the wires `stroke` crosses, within [`WIRE_TOUCH`] of the Bézier a default snarl style
/// draws from each wire's pins. Keys stay in `wires` order, each at most once.
#[must_use]
pub fn plan_cut<K: Clone>(stroke: &[Pos2], wires: impl IntoIterator<Item = (K, Pos2, Pos2)>) -> Vec<K> {
    let owned: Vec<(K, Vec<Pos2>)> = wires
        .into_iter()
        .map(|(key, from, to)| (key, bezier5::polyline(from, to)))
        .collect();
    wire_gestures::cut_wires(
        stroke,
        owned.iter().map(|(key, line)| (key.clone(), line.as_slice())),
        WIRE_TOUCH,
    )
}

/// Updates the cut gesture stored at `id` and returns the stroke when an Alt drag on empty canvas
/// is released this frame. The host maps that stroke through [`plan_cut`].
pub fn take_released_stroke(
    ctx: &egui::Context,
    id: egui::Id,
    read: &super::connect_feedback::PointerRead,
    to_global: egui::emath::TSTransform,
    pins: &[(PinKey, Pos2)],
    remotes: impl Fn(PinKey) -> Vec<PinKey>,
) -> Option<Vec<Pos2>> {
    let mut gestures = ctx.data(|data| data.get_temp::<WireGestures>(id).unwrap_or_default());
    gestures.update(read, to_global, pins, remotes);
    let stroke = gestures.take_cut(read);
    ctx.data_mut(|data| data.insert_temp(id, gestures));
    stroke
}

/// The relink stored at `id` when a Command drag off a pin is released this frame.
///
/// Call this on the same frame as [`take_released_stroke`], after it, and with the same `id`.
/// The stroke pass updates the gesture; this pass reports the relink once and writes the
/// gesture back.
pub fn take_released_relink(
    ctx: &egui::Context,
    id: egui::Id,
    read: &super::connect_feedback::PointerRead,
) -> Option<Relink> {
    let mut gestures = ctx.data(|data| data.get_temp::<WireGestures>(id).unwrap_or_default());
    let relink = gestures.take_relink(read);
    ctx.data_mut(|data| data.insert_temp(id, gestures));
    relink
}

/// The wire before the relink and the wire after it, each as `(output, input)`.
///
/// `None` when either end of the pair is two pins of the same side.
#[must_use]
pub fn relink_pair(relink: &Relink) -> Option<((OutPinId, InPinId), (OutPinId, InPinId))> {
    Some((relink.wire()?, relink.relinked()?))
}

/// The wire nearest `at` within [`WIRE_TOUCH`] of the Bézier a default snarl style draws.
///
/// Keys stay as the host passed them. Ties go to the first wire.
#[must_use]
pub fn wire_under<K: Clone>(at: Pos2, wires: impl IntoIterator<Item = (K, Pos2, Pos2)>) -> Option<K> {
    let _span = tracing::trace_span!(target: "regia_editor", "graph.wire_under").entered();
    let owned: Vec<(K, Vec<Pos2>)> = wires
        .into_iter()
        .map(|(key, from, to)| (key, bezier5::polyline(from, to)))
        .collect();
    wire_gestures::wire_at(
        at,
        owned.iter().map(|(key, line)| (key.clone(), line.as_slice())),
        WIRE_TOUCH,
    )
}

/// The splice of the wire nearest `at` through `node_in` and `node_out`.
///
/// A wire already attached to the dropped node is skipped. `None` when no remaining wire
/// comes within [`WIRE_TOUCH`] of the drawn curve.
#[must_use]
pub fn plan_splice(
    at: Pos2,
    wires: impl IntoIterator<Item = (OutPinId, InPinId, Pos2, Pos2)>,
    node_in: InPinId,
    node_out: OutPinId,
) -> Option<Splice> {
    let rows: Vec<(OutPinId, InPinId, Pos2, Pos2)> = wires.into_iter().collect();
    let keyed = rows
        .iter()
        .enumerate()
        .filter_map(|(index, (out, inp, from, to))| {
            if out.node == node_out.node || inp.node == node_in.node {
                None
            } else {
                Some((index, *from, *to))
            }
        });
    let index = wire_under(at, keyed)?;
    let (out, inp, _, _) = rows[index];
    Some(Splice::new(out, inp, node_in, node_out))
}

/// Nodes a rectangle selects that a point test misses: `frames` whose rectangles overlap `rect`
/// (edges included), plus `points` whose positions lie inside `rect` (edges included).
///
/// `rect` is `[x0, y0, x1, y1]` and may be inverted. A frame hits when the two rectangles overlap,
/// so a box over a note's body selects the note even when it misses the note's top-left corner.
#[must_use]
pub fn layout_box_hits<K: Ord>(
    rect: [f32; 4],
    frames: impl IntoIterator<Item = (K, [f32; 2], [f32; 2])>,
    points: impl IntoIterator<Item = (K, [f32; 2])>,
) -> BTreeSet<K> {
    let [x0, y0, x1, y1] = rect;
    let (min_x, max_x) = (x0.min(x1), x0.max(x1));
    let (min_y, max_y) = (y0.min(y1), y0.max(y1));
    let mut hits = BTreeSet::new();
    for (id, min, max) in frames {
        let overlap_x = min[0] <= max_x && max[0] >= min_x;
        let overlap_y = min[1] <= max_y && max[1] >= min_y;
        if overlap_x && overlap_y {
            hits.insert(id);
        }
    }
    for (id, at) in points {
        if (min_x..=max_x).contains(&at[0]) && (min_y..=max_y).contains(&at[1]) {
            hits.insert(id);
        }
    }
    hits
}

/// Shift-drag on `response`, in the graph space of `to_global`. Returns the layout nodes inside
/// the drag when the pointer is released, after the drag has moved past item spacing. `None` while
/// the drag is short, not a shift-drag, or hits nothing.
pub fn shift_layout_hits<K: Clone + Ord>(
    ui: &egui::Ui,
    response: &egui::Response,
    to_global: egui::emath::TSTransform,
    frames: &[(K, [f32; 2], [f32; 2])],
    points: &[(K, [f32; 2])],
) -> Option<BTreeSet<K>> {
    let ctx = &response.ctx;
    let (start, position, released) = ctx.input(|input| {
        (
            (input.modifiers.shift && input.pointer.primary_pressed())
                .then(|| input.pointer.interact_pos())
                .flatten()
                .filter(|pos| response.interact_rect.contains(*pos)),
            input.pointer.interact_pos(),
            input.pointer.primary_released(),
        )
    });
    let id = response.id.with("layout-marquee");
    let from = ctx.data_mut(|data| {
        if let Some(start) = start {
            data.insert_temp(id, start);
        }
        let from = data.get_temp::<Pos2>(id);
        if released {
            data.remove::<Pos2>(id);
        }
        from
    })?;
    let to = position?;
    let style = ui.style();
    if (from - to).length_sq() <= style.spacing.item_spacing.length_sq() {
        return None;
    }
    let rect = Rect::from_two_pos(from, to).intersect(response.interact_rect);
    let stroke = style.visuals.selection.stroke;
    ui.painter().rect_stroke(
        rect,
        style.visuals.widgets.active.corner_radius,
        stroke,
        egui::StrokeKind::Inside,
    );
    if !released {
        return None;
    }
    let inverse = to_global.inverse();
    let a = inverse * rect.min;
    let b = inverse * rect.max;
    let hits = layout_box_hits(
        [a.x, a.y, b.x, b.y],
        frames.iter().cloned(),
        points.iter().cloned(),
    );
    (!hits.is_empty()).then_some(hits)
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::pos2;

    #[test]
    fn kib_editor_graph_interaction_cut_stroke_follows_the_drawn_curve() {
        // The vertical wire's drawn curve reaches about x = 18. A stroke from (0, 16) to
        // (48, 16) crosses that curve for every family, and misses a wire that stays at x = 400.
        let stroke = vec![pos2(0.0, 16.0), pos2(48.0, 16.0)];
        let from = pos2(0.0, 0.0);
        let to = pos2(0.0, 200.0);
        let wires = [
            ("material", from, to),
            ("animation", from, to),
            ("procedural", from, to),
            ("dsp", from, to),
            ("logic", from, to),
            ("rig", from, to),
            ("far", pos2(400.0, 0.0), pos2(400.0, 200.0)),
        ];
        let cut = plan_cut(&stroke, wires);
        assert_eq!(
            cut,
            vec!["material", "animation", "procedural", "dsp", "logic", "rig"]
        );
    }

    #[test]
    fn kib_editor_graph_interaction_box_hits_a_note_body_and_a_folded_point() {
        // Note frame [-40, 0]..[160, 80]. The box misses the note corner (-40, 0) and covers
        // the body plus the folded point (100, 0).
        let hits = layout_box_hits(
            [50.0, -1.0, 120.0, 40.0],
            [(20_u32, [-40.0, 0.0], [160.0, 80.0])],
            [(10_u32, [100.0, 0.0]), (11_u32, [200.0, 0.0])],
        );
        assert_eq!(hits, BTreeSet::from([20, 10]));
    }

    #[test]
    fn kib_editor_graph_interaction_backward_wire_is_hit_at_the_fold() {
        // Output (200, 100) to input (0, 100). The quintic folds to about (108, 120).
        // The straight pin row (100, 100) is off that curve.
        let from = pos2(200.0, 100.0);
        let to = pos2(0.0, 100.0);
        let wires = [("back", from, to), ("far", pos2(400.0, 0.0), pos2(400.0, 200.0))];
        assert_eq!(wire_under(pos2(108.0, 120.0), wires), Some("back"));
        assert_eq!(wire_under(pos2(100.0, 100.0), wires), None);
    }

    #[test]
    fn kib_editor_graph_interaction_plan_splice_splits_the_crossed_wire() {
        let out = OutPinId {
            node: egui_snarl::NodeId(1),
            output: 0,
        };
        let inp = InPinId {
            node: egui_snarl::NodeId(2),
            input: 0,
        };
        let node_in = InPinId {
            node: egui_snarl::NodeId(9),
            input: 0,
        };
        let node_out = OutPinId {
            node: egui_snarl::NodeId(9),
            output: 0,
        };
        let wires = [(out, inp, pos2(200.0, 100.0), pos2(0.0, 100.0))];
        let splice = plan_splice(pos2(108.0, 120.0), wires, node_in, node_out).expect("fold hits");
        assert_eq!(splice.head, (out, node_in));
        assert_eq!(splice.tail, (node_out, inp));
        assert!(plan_splice(pos2(100.0, 100.0), wires, node_in, node_out).is_none());
        // A wire already on the dropped node is not spliced into itself.
        let self_wire = [(node_out, inp, pos2(200.0, 100.0), pos2(0.0, 100.0))];
        assert!(plan_splice(pos2(108.0, 120.0), self_wire, node_in, node_out).is_none());
    }

    #[test]
    fn kib_editor_graph_interaction_relink_pair_moves_one_end() {
        use super::super::overlay::PinKey;
        let relink = Relink {
            from: PinKey::In(InPinId {
                node: egui_snarl::NodeId(1),
                input: 0,
            }),
            remote: PinKey::Out(OutPinId {
                node: egui_snarl::NodeId(0),
                output: 0,
            }),
            to: PinKey::In(InPinId {
                node: egui_snarl::NodeId(2),
                input: 0,
            }),
        };
        let (old, new) = relink_pair(&relink).expect("one end moved");
        assert_eq!(old.0.node, egui_snarl::NodeId(0));
        assert_eq!(old.1.node, egui_snarl::NodeId(1));
        assert_eq!(new.1.node, egui_snarl::NodeId(2));
    }

    #[test]
    fn kib_editor_graph_interaction_released_relink_uses_the_stroke_id() {
        use super::super::connect_feedback::PointerRead;
        use super::super::overlay::PinKey;
        let ctx = egui::Context::default();
        let id = egui::Id::new("kib-relink");
        let pins = vec![
            (
                PinKey::Out(OutPinId {
                    node: egui_snarl::NodeId(0),
                    output: 0,
                }),
                pos2(0.0, 0.0),
            ),
            (
                PinKey::In(InPinId {
                    node: egui_snarl::NodeId(1),
                    input: 0,
                }),
                pos2(0.0, 40.0),
            ),
            (
                PinKey::In(InPinId {
                    node: egui_snarl::NodeId(2),
                    input: 0,
                }),
                pos2(0.0, 80.0),
            ),
        ];
        let remotes = |pin: PinKey| {
            if pin
                == (PinKey::In(InPinId {
                    node: egui_snarl::NodeId(1),
                    input: 0,
                }))
            {
                vec![PinKey::Out(OutPinId {
                    node: egui_snarl::NodeId(0),
                    output: 0,
                })]
            } else {
                Vec::new()
            }
        };
        let drag = PointerRead {
            origin: Some(pos2(0.0, 40.0)),
            pointer: Some(pos2(0.0, 80.0)),
            dragging: true,
            command: true,
            frame: 1,
            ..PointerRead::default()
        };
        assert!(
            take_released_stroke(
                &ctx,
                id,
                &drag,
                egui::emath::TSTransform::IDENTITY,
                &pins,
                remotes
            )
            .is_none()
        );
        let release = PointerRead {
            origin: Some(pos2(0.0, 40.0)),
            pointer: Some(pos2(0.0, 80.0)),
            released: true,
            command: true,
            frame: 2,
            ..PointerRead::default()
        };
        assert!(
            take_released_stroke(
                &ctx,
                id,
                &release,
                egui::emath::TSTransform::IDENTITY,
                &pins,
                remotes
            )
            .is_none()
        );
        let relink = take_released_relink(&ctx, id, &release).expect("same id reports the relink");
        let (_, new) = relink_pair(&relink).expect("pair");
        assert_eq!(new.1.node, egui_snarl::NodeId(2));
        assert!(take_released_relink(&ctx, id, &release).is_none());
    }
}
