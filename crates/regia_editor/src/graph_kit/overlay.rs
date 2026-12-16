// SPDX-License-Identifier: MPL-2.0
//! Canvas overlays for an egui-snarl canvas driven by a [`CanvasLayout`]: pins that record where
//! they were drawn, comment frames painted behind the nodes, wires drawn through their reroute
//! points, and the grips that move and resize frames and move, add and remove points.
//!
//! egui-snarl 0.12 has no wire hook, so a host leaves a rerouted connection out of its snarl and
//! draws it here between the two recorded pin centers (ADR-9970). The layout is view state: the
//! grips edit it in place and never touch the document or its undo stack. A frame header drag
//! reports [`LayoutEvent::FrameGrabbed`] and [`LayoutEvent::FrameMoved`] so the host can move
//! the nodes inside the frame through its own document edits.

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use egui::{Color32, Pos2, Rect, Vec2};
use egui_snarl::ui::{PinInfo, PinWireInfo, SnarlPin, SnarlStyle};
use egui_snarl::{InPinId, OutPinId};

use super::frames::{COMMENT_HEADER, COMMENT_MIN_SIZE, FrameGrip, drag_frame, frame_grips};
use super::layout::{CanvasLayout, CommentFrame};
use super::reroute::{REROUTE_GRIP, reroute_path};

/// Room left around the nodes when a frame is fitted to them (canvas points).
pub const FRAME_PAD: f32 = 16.0;

/// Radius of a drawn reroute point (canvas points).
pub const POINT_RADIUS: f32 = 5.0;

/// Pin centers (graph space) and wire colors recorded while snarl draws the pins.
#[derive(Debug, Default)]
pub struct PinMap {
    inputs: HashMap<InPinId, (Pos2, Color32)>,
    outputs: HashMap<OutPinId, (Pos2, Color32)>,
}

impl PinMap {
    /// Where the input pin was drawn this frame, with its wire color.
    #[must_use]
    pub fn input(&self, id: InPinId) -> Option<(Pos2, Color32)> {
        self.inputs.get(&id).copied()
    }

    /// Where the output pin was drawn this frame, with its wire color.
    #[must_use]
    pub fn output(&self, id: OutPinId) -> Option<(Pos2, Color32)> {
        self.outputs.get(&id).copied()
    }

    /// Every recorded pin with its center (graph space): inputs then outputs, each sorted by node
    /// and pin index so the order is stable between frames.
    #[must_use]
    pub fn pins(&self) -> Vec<(PinKey, Pos2)> {
        let mut inputs: Vec<(InPinId, Pos2)> = self.inputs.iter().map(|(id, (at, _))| (*id, *at)).collect();
        inputs.sort_by_key(|(id, _)| (id.node.0, id.input));
        let mut outputs: Vec<(OutPinId, Pos2)> =
            self.outputs.iter().map(|(id, (at, _))| (*id, *at)).collect();
        outputs.sort_by_key(|(id, _)| (id.node.0, id.output));
        inputs
            .into_iter()
            .map(|(id, at)| (PinKey::In(id), at))
            .chain(outputs.into_iter().map(|(id, at)| (PinKey::Out(id), at)))
            .collect()
    }

    /// Records a pin's center (graph space) and wire color, for a canvas that draws its own pins.
    pub fn record(&mut self, key: PinKey, at: Pos2, color: Color32) {
        match key {
            PinKey::In(id) => self.inputs.insert(id, (at, color)),
            PinKey::Out(id) => self.outputs.insert(id, (at, color)),
        };
    }

    /// Forgets every recorded pin (call before a canvas draw so hidden nodes leave no pins).
    pub fn clear(&mut self) {
        self.inputs.clear();
        self.outputs.clear();
    }
}

/// A [`PinMap`] shared between the snarl viewer (which records) and the host (which reads after
/// the canvas is drawn).
pub type SharedPins = Arc<Mutex<PinMap>>;

/// The pin map behind `pins`. A poisoned lock still yields the map: it only holds positions.
pub fn lock(pins: &SharedPins) -> MutexGuard<'_, PinMap> {
    pins.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Which pin a [`RecordedPin`] is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PinKey {
    /// An input pin.
    In(InPinId),
    /// An output pin.
    Out(OutPinId),
}

/// A pin that draws as its inner pin (a [`PinInfo`] unless the host has its own pin) and records
/// where it was drawn in a [`SharedPins`].
pub struct RecordedPin<P = PinInfo> {
    info: P,
    key: PinKey,
    map: SharedPins,
}

impl<P: SnarlPin> RecordedPin<P> {
    /// A pin drawn as `info` whose center and wire color are recorded under `key` in `map`.
    #[must_use]
    pub fn new(info: P, key: PinKey, map: SharedPins) -> Self {
        Self { info, key, map }
    }
}

impl<P: SnarlPin> SnarlPin for RecordedPin<P> {
    fn pin_rect(&self, x: f32, y0: f32, y1: f32, size: f32) -> Rect {
        self.info.pin_rect(x, y0, y1, size)
    }

    fn draw(
        self,
        snarl_style: &SnarlStyle,
        style: &egui::Style,
        rect: Rect,
        painter: &egui::Painter,
    ) -> PinWireInfo {
        let wire = self.info.draw(snarl_style, style, rect, painter);
        let mut map = lock(&self.map);
        match self.key {
            PinKey::In(id) => map.inputs.insert(id, (rect.center(), wire.color)),
            PinKey::Out(id) => map.outputs.insert(id, (rect.center(), wire.color)),
        };
        wire
    }
}

/// The colors a comment frame is painted in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameStyle {
    /// The translucent body.
    pub fill: Color32,
    /// The outline.
    pub stroke: Color32,
    /// The title text.
    pub text: Color32,
    /// Reroute points.
    pub point: Color32,
}

impl FrameStyle {
    /// The frame colors of the current theme (`ThemeTokens::well`, `line`, `text`, `signal`).
    #[must_use]
    pub fn of(ctx: &egui::Context) -> Self {
        let tokens = crate::theme::ui_tokens(ctx);
        Self {
            fill: tokens.well.gamma_multiply(0.55),
            stroke: tokens.line,
            text: tokens.text,
            point: tokens.signal,
        }
    }
}

/// The rectangle of a frame's bounds.
#[must_use]
pub fn frame_rect(frame: &CommentFrame) -> Rect {
    Rect::from_min_max(
        egui::pos2(frame.min[0], frame.min[1]),
        egui::pos2(frame.max[0], frame.max[1]),
    )
}

/// Paints every frame of `layout` (graph space, call from `draw_background` so they sit behind
/// the nodes). The frame `hide_title` (one whose title is being edited) draws without its title.
#[tracing::instrument(
    target = "regia_editor",
    skip_all,
    level = "trace",
    name = "graph_paint_frames"
)]
pub fn paint_frames<W: Ord>(
    painter: &egui::Painter,
    layout: &CanvasLayout<W>,
    style: &FrameStyle,
    hide_title: Option<u32>,
) {
    for (id, frame) in layout.frames() {
        let rect = frame_rect(frame);
        let fill = layout.color(id).map_or(style.fill, |[r, g, b]| {
            Color32::from_rgb(r, g, b).gamma_multiply(0.35)
        });
        painter.rect_filled(rect, 6.0, fill);
        painter.rect_stroke(
            rect,
            6.0,
            egui::Stroke::new(1.5, style.stroke),
            egui::StrokeKind::Inside,
        );
        if hide_title == Some(id) {
            continue;
        }
        painter.text(
            rect.min + egui::vec2(8.0, 6.0),
            egui::Align2::LEFT_TOP,
            &frame.title,
            egui::FontId::proportional(15.0),
            style.text,
        );
    }
}

/// A grip drag in progress, kept by the host between frames.
#[derive(Clone, Debug, PartialEq)]
pub enum LayoutDrag<W> {
    /// A frame grip is held.
    Frame {
        /// The frame.
        id: u32,
        /// The grip.
        grip: FrameGrip,
        /// The frame's minimum corner at the press.
        min: [f32; 2],
        /// The frame's maximum corner at the press.
        max: [f32; 2],
        /// The press (graph space).
        origin: Pos2,
    },
    /// A reroute point is held.
    Point {
        /// The wire.
        wire: W,
        /// The point's index.
        index: usize,
        /// The wire's points at the press.
        points: Vec<[f32; 2]>,
        /// The press (graph space).
        origin: Pos2,
    },
}

/// Something a grip did that the host may answer.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum LayoutEvent {
    /// A frame's header was pressed: the host notes which nodes the frame holds now.
    FrameGrabbed(u32),
    /// A frame's header drag moved it `travel` from the press (graph space): the host moves the
    /// nodes it noted at [`LayoutEvent::FrameGrabbed`] by the same travel.
    FrameMoved {
        /// The frame.
        frame: u32,
        /// Travel from the press.
        travel: Vec2,
    },
    /// A frame's header was double-clicked: the host opens its title for editing.
    RenameFrame(u32),
}

/// The canvas a [`layout_grips`] call draws on and reads input from.
#[derive(Clone, Copy)]
pub struct GripCanvas<'a> {
    /// The snarl layer's painter (graph space), as `draw_background` gets it.
    pub painter: &'a egui::Painter,
    /// The canvas transform snarl reported this frame (`SnarlViewer::current_transform`).
    pub to_global: egui::emath::TSTransform,
    /// Seeds the grips' egui ids (one per canvas).
    pub salt: egui::Id,
    /// Draws the points but registers no grips.
    pub read_only: bool,
    /// The point grips' hover text.
    pub point_hint: &'a str,
    /// The reroute point color.
    pub point_color: Color32,
}

/// Registers the frame and reroute point grips of `layout` on the snarl layer (call from
/// `draw_background`, after the canvas response and before the nodes: grips win over panning and
/// nodes win over grips), draws the points of each wire `live` accepts, and applies their drags
/// to `layout`. Frame drags resize or move the frame; point drags move the point, a double-click
/// adds a point after it and a secondary click removes it.
#[tracing::instrument(
    target = "regia_editor",
    skip_all,
    level = "trace",
    name = "graph_layout_grips"
)]
pub fn layout_grips<W: Ord + Clone + Hash + std::fmt::Debug>(
    canvas: GripCanvas<'_>,
    layout: &mut CanvasLayout<W>,
    drag: &mut Option<LayoutDrag<W>>,
    live: impl Fn(&W) -> bool,
) -> Vec<LayoutEvent> {
    let painter = canvas.painter;
    let ctx = painter.ctx().clone();
    let mut ui = egui::Ui::new(
        ctx.clone(),
        canvas.salt.with("grips"),
        egui::UiBuilder::new()
            .layer_id(painter.layer_id())
            .max_rect(painter.clip_rect()),
    );
    ui.set_clip_rect(painter.clip_rect());
    let from_global = canvas.to_global.inverse();
    let (press, latest) = ctx.input(|i| (i.pointer.press_origin(), i.pointer.latest_pos()));
    let travel = match (drag.as_ref(), latest) {
        (Some(LayoutDrag::Frame { origin, .. } | LayoutDrag::Point { origin, .. }), Some(latest)) => {
            (from_global * latest) - *origin
        }
        _ => Vec2::ZERO,
    };
    let origin = press.map_or(Pos2::ZERO, |p| from_global * p);
    let mut events = Vec::new();
    if !canvas.read_only {
        let frames: Vec<(u32, CommentFrame)> = layout.frames().map(|(id, f)| (id, f.clone())).collect();
        for (id, frame) in &frames {
            for (k, (grip, rect)) in frame_grips(frame.min, frame.max).into_iter().enumerate() {
                let sense = if grip == FrameGrip::Move {
                    egui::Sense::click_and_drag()
                } else {
                    egui::Sense::drag()
                };
                let r = ui.interact(rect, canvas.salt.with(("frame", *id, k)), sense);
                if r.hovered() || r.dragged() {
                    ctx.set_cursor_icon(grip.cursor());
                }
                r.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, &frame.title));
                if layout.is_pinned(*id) {
                    continue;
                }
                if grip == FrameGrip::Move && r.double_clicked() {
                    events.push(LayoutEvent::RenameFrame(*id));
                }
                if r.drag_started() {
                    *drag = Some(LayoutDrag::Frame {
                        id: *id,
                        grip,
                        min: frame.min,
                        max: frame.max,
                        origin,
                    });
                    if grip == FrameGrip::Move {
                        events.push(LayoutEvent::FrameGrabbed(*id));
                    }
                } else if r.dragged()
                    && let Some(LayoutDrag::Frame {
                        id: held,
                        grip: held_grip,
                        min,
                        max,
                        ..
                    }) = drag.as_ref()
                    && held == id
                    && *held_grip == grip
                {
                    let (min, max) = drag_frame(*min, *max, grip, travel);
                    let moved = CommentFrame {
                        title: frame.title.clone(),
                        min,
                        max,
                    };
                    if grip == FrameGrip::Move {
                        let current = layout.frame(*id).map_or(frame.min, |f| f.min);
                        if layout
                            .move_frame(*id, [min[0] - current[0], min[1] - current[1]])
                            .is_ok()
                        {
                            events.push(LayoutEvent::FrameMoved { frame: *id, travel });
                        }
                    } else {
                        let _ = layout.set_frame(*id, moved);
                    }
                }
                if r.drag_stopped() {
                    *drag = None;
                }
            }
        }
    }
    let wires: Vec<(W, Vec<[f32; 2]>)> = layout
        .reroutes()
        .filter(|(wire, _)| live(wire))
        .map(|(wire, points)| (wire.clone(), points.to_vec()))
        .collect();
    for (wire, points) in wires {
        for (i, p) in points.iter().enumerate() {
            let center = egui::pos2(p[0], p[1]);
            painter.circle_filled(center, POINT_RADIUS, canvas.point_color);
            if canvas.read_only {
                continue;
            }
            let rect = Rect::from_center_size(center, Vec2::splat(2.0 * REROUTE_GRIP));
            let r = ui
                .interact(
                    rect,
                    canvas.salt.with(("point", &wire, i)),
                    egui::Sense::click_and_drag(),
                )
                .on_hover_text(canvas.point_hint);
            if r.hovered() || r.dragged() {
                ctx.set_cursor_icon(egui::CursorIcon::Grab);
            }
            if r.drag_started() {
                *drag = Some(LayoutDrag::Point {
                    wire: wire.clone(),
                    index: i,
                    points: points.clone(),
                    origin,
                });
            } else if r.dragged()
                && let Some(LayoutDrag::Point {
                    wire: held,
                    index,
                    points: start,
                    ..
                }) = drag.as_ref()
                && *held == wire
                && *index == i
            {
                let mut moved = start.clone();
                if let Some(q) = moved.get_mut(i) {
                    *q = [q[0] + travel.x, q[1] + travel.y];
                }
                let _ = layout.set_points(wire.clone(), moved);
            } else if r.double_clicked() {
                let mut added = points.clone();
                added.insert(i + 1, [p[0] + 40.0, p[1]]);
                let _ = layout.set_points(wire.clone(), added);
            } else if r.secondary_clicked() {
                let mut removed = points.clone();
                removed.remove(i);
                let _ = layout.set_points(wire.clone(), removed);
            }
            if r.drag_stopped() {
                *drag = None;
            }
        }
    }
    events
}

/// The color halfway between two wire ends' colors.
#[must_use]
pub fn mix(a: Color32, b: Color32) -> Color32 {
    Color32::from_rgba_premultiplied(
        a.r().midpoint(b.r()),
        a.g().midpoint(b.g()),
        a.b().midpoint(b.b()),
        a.a().midpoint(b.a()),
    )
}

/// The ends of a rerouted wire: the output pin's center and color, then the input pin's.
pub type WireEnds = (Pos2, Color32, Pos2, Color32);

/// Draws each wire of `layout` that has points and whose ends `ends` finds, from its output pin
/// through its points to its input pin ([`reroute_path`]), into the shape slot `slot` reserved in
/// `draw_background` (above the frames, behind the nodes). Returns each drawn wire's path.
pub fn draw_rerouted<W: Ord>(
    slot: Option<(egui::Painter, egui::layers::ShapeIdx)>,
    layout: &CanvasLayout<W>,
    ends: impl Fn(&W) -> Option<WireEnds>,
    width: f32,
) -> Vec<(&W, Vec<Pos2>)> {
    let mut drawn = Vec::new();
    let mut shapes = Vec::new();
    for (wire, points) in layout.reroutes().filter(|(_, p)| !p.is_empty()) {
        let Some((from, from_color, to, to_color)) = ends(wire) else {
            continue;
        };
        let points: Vec<Pos2> = points.iter().map(|p| egui::pos2(p[0], p[1])).collect();
        let path = reroute_path(from, &points, to);
        shapes.push(egui::Shape::line(
            path.clone(),
            egui::Stroke::new(width, mix(from_color, to_color)),
        ));
        drawn.push((wire, path));
    }
    if let Some((painter, idx)) = slot {
        painter.set(idx, egui::Shape::Vec(shapes));
    }
    drawn
}

/// A frame titled `title` fitted around `rects` (node rectangles, graph space) with
/// [`FRAME_PAD`] around them and room for the header above. `None` for no rectangles.
#[must_use]
pub fn frame_around(rects: impl IntoIterator<Item = Rect>, title: impl Into<String>) -> Option<CommentFrame> {
    let bounds = rects.into_iter().reduce(|a, b| a.union(b))?;
    let min = [
        bounds.min.x - FRAME_PAD,
        bounds.min.y - FRAME_PAD - COMMENT_HEADER,
    ];
    let max = [
        (bounds.max.x + FRAME_PAD).max(min[0] + COMMENT_MIN_SIZE),
        (bounds.max.y + FRAME_PAD).max(min[1] + COMMENT_MIN_SIZE),
    ];
    Some(CommentFrame {
        title: title.into(),
        min,
        max,
    })
}

/// The frame `frame` moved by `delta` (a keyboard nudge).
#[must_use]
pub fn nudged(frame: &CommentFrame, delta: [f32; 2]) -> CommentFrame {
    CommentFrame {
        title: frame.title.clone(),
        min: [frame.min[0] + delta[0], frame.min[1] + delta[1]],
        max: [frame.max[0] + delta[0], frame.max[1] + delta[1]],
    }
}

/// The point halfway between two pins: where a wire's first reroute point goes.
#[must_use]
pub fn midpoint(from: Pos2, to: Pos2) -> [f32; 2] {
    [from.x.midpoint(to.x), from.y.midpoint(to.y)]
}
