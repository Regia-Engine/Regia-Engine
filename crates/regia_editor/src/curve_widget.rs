// SPDX-License-Identifier: MIT
// Portions ported from Fyrox (https://github.com/FyroxEngine/Fyrox, commit 0876f67),
// fyrox-ui/src/curve/mod.rs. Copyright (c) 2019-present Dmitry Stepanov and Fyrox Engine contributors,
// MIT licence (see docs/ported-sources.toml).
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of this software
// and associated documentation files (the "Software"), to deal in the Software without restriction,
// including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense,
// and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so,
// subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all copies or substantial
// portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT
// LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN
// NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY,
// WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE
// SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
//! Shared scalar curve canvas, key list and edit gestures.
//!
//! The canvas takes sampled values and key geometry from the document adapter. Drawing or
//! viewing a curve never mutates the document.

use std::sync::atomic::{AtomicU64, Ordering};

use regia_animation::curve::{Curve, CurveExtrapolation, CurveKeyKind};
use regia_framework::sequencer::Ease;
use regia_framework::sequencer::edit::{KeyEdit, TangentEdit};

use crate::anim::view2d::View2d;
use crate::canvas_keys::{ListKeys, RowKey, list_rows};
use crate::curve_cleanup::{CleanupTool, Retime};
use crate::curve_views::{
    BoxGrab, CleanupParams, CurveDisplay, CurveLayout, Mapped, Mapping, SpanBox, action_to_doc, box_rect,
    drag_retime, grab_at, mappings, paint_box, paint_ghost, span_box,
};
use crate::theme::{ThemeTokens, ui_tokens};

/// Default key hit-box size in egui points.
pub const KEY_SIZE: f32 = 8.0;
/// Default tangent handle distance from its key in egui points.
pub const HANDLE_RADIUS: f32 = 36.0;
/// Default keyboard time step, in seconds.
pub const KEY_TIME_STEP: f32 = 1.0 / 30.0;

pub(crate) const TANGENT_KEY_STEP: f32 = 0.25;
pub(crate) const TANGENT_KEY_COARSE: f32 = 1.0;

static NEXT_GESTURE: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy)]
pub(crate) struct Key {
    pub time: f32,
    pub value: f32,
    pub ease: Ease,
    pub tangent: Option<Tangents>,
}

impl Key {
    fn screen(self, view: &View2d) -> egui::Pos2 {
        view.to_screen(egui::vec2(self.time, self.value))
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Tangents {
    pub slopes: (f32, f32),
    pub visible: (bool, bool),
    pub broken: bool,
}

impl Tangents {
    pub(crate) fn drag(self, side: Side, slope: f32, split: bool) -> TangentEdit {
        if split || self.broken {
            match side {
                Side::In => TangentEdit::Broken(slope, self.slopes.1),
                Side::Out => TangentEdit::Broken(self.slopes.0, slope),
            }
        } else {
            TangentEdit::Aligned(slope)
        }
    }

    fn handles(self) -> impl Iterator<Item = (Side, f32)> {
        [
            (Side::In, self.slopes.0, self.visible.0),
            (Side::Out, self.slopes.1, self.visible.1),
        ]
        .into_iter()
        .filter_map(|(side, slope, visible)| visible.then_some((side, slope)))
    }

    fn average(self) -> f32 {
        self.slopes.0 * 0.5 + self.slopes.1 * 0.5
    }
}

pub(crate) trait Source {
    fn len(&self) -> usize;
    fn key(&self, index: usize) -> Option<Key>;
    // Keys are sorted by time. The widget asks for any index in 0..len.
    fn time(&self, index: usize) -> f32;
    fn sample(&self, time: f32) -> Option<f32>;

    // The keyed time span. Outside it the curve is extrapolated: drawn dimmed and dashed, and
    // nothing there can be picked (the widget only hit-tests keys and their handles).
    fn key_span(&self) -> Option<(f32, f32)> {
        let len = self.len();
        (len > 0).then(|| (self.time(0), self.time(len - 1)))
    }

    fn bounds(&self) -> [f32; 4] {
        (0..self.len()).filter_map(|i| self.key(i)).fold(
            [f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY],
            |b, k| {
                [
                    b[0].min(k.time),
                    b[1].min(k.value),
                    b[2].max(k.time),
                    b[3].max(k.value),
                ]
            },
        )
    }
}

impl Source for Curve {
    fn len(&self) -> usize {
        self.keys.len()
    }

    fn key(&self, index: usize) -> Option<Key> {
        let key = self.keys.get(index)?;
        Some(animation_key(key, key.kind, false))
    }

    fn time(&self, index: usize) -> f32 {
        self.keys[index].location
    }

    fn sample(&self, time: f32) -> Option<f32> {
        Some(self.value_at(time))
    }

    fn bounds(&self) -> [f32; 4] {
        self.bounds()
    }
}

/// A borrowed clip curve. The selected row and background rows both use this sampler.
#[derive(Clone, Copy)]
pub(crate) struct Authored<'a> {
    pub(crate) curve: &'a Curve,
    pub(crate) handles: &'a [regia_animation::curve_tangents::CurveKeyHandles],
}

impl Source for Authored<'_> {
    fn len(&self) -> usize {
        self.curve.keys.len()
    }

    fn key(&self, index: usize) -> Option<Key> {
        use regia_animation::curve_tangents::{TangentMode, resolved_kind};

        let keys = &self.curve.keys;
        let key = keys.get(index)?;
        if self.handles.len() != keys.len() {
            return self.curve.key(index);
        }
        let kind = resolved_kind(keys, self.handles, index);
        let broken = matches!(self.handles[index].mode, TangentMode::Broken | TangentMode::Free);
        Some(animation_key(key, kind, broken))
    }

    fn time(&self, index: usize) -> f32 {
        self.curve.keys[index].location
    }

    fn sample(&self, time: f32) -> Option<f32> {
        Some(regia_animation::curve_tangents::value_at_authored(
            self.curve,
            self.handles,
            time,
        ))
    }

    fn bounds(&self) -> [f32; 4] {
        self.curve.bounds()
    }
}

fn animation_key(key: &regia_animation::curve::CurveKey, kind: CurveKeyKind, broken: bool) -> Key {
    let (ease, tangent) = match kind {
        CurveKeyKind::Constant => (Ease::Step, None),
        CurveKeyKind::Linear => (Ease::Linear, None),
        CurveKeyKind::Cubic {
            left_tangent,
            right_tangent,
        } => (
            Ease::Bezier,
            Some(Tangents {
                slopes: (left_tangent, right_tangent),
                visible: (true, true),
                broken,
            }),
        ),
    };
    Key {
        time: key.location,
        value: key.value,
        ease,
        tangent,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Side {
    In,
    Out,
}

impl Side {
    fn sign(self) -> f32 {
        match self {
            Self::In => -1.0,
            Self::Out => 1.0,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Hit {
    Key(usize),
    Tangent(usize, Side),
}

impl Hit {
    fn index(self) -> usize {
        match self {
            Self::Key(i) | Self::Tangent(i, _) => i,
        }
    }
}

/// The screen position of a tangent handle for `slope`, on the `side` (−1 left, +1 right).
#[must_use]
pub fn handle_position(view: &View2d, key: egui::Pos2, slope: f32, side: f32) -> egui::Pos2 {
    handle_at(view, key, slope, side, HANDLE_RADIUS)
}

fn handle_at(view: &View2d, key: egui::Pos2, slope: f32, side: f32, radius: f32) -> egui::Pos2 {
    let dx = f64::from(view.scale.x);
    let dy = -f64::from(slope) * f64::from(view.scale.y);
    let length = dx.hypot(dy);
    key + egui::vec2((dx / length) as f32, (dy / length) as f32) * radius * side
}

/// The slope a handle dragged to `pointer` encodes (value per second).
#[must_use]
pub fn slope_from_handle(view: &View2d, key: egui::Pos2, pointer: egui::Pos2) -> f32 {
    let d = pointer - key;
    if d.x.abs() < 1e-3 {
        return if d.y < 0.0 { 1e3 } else { -1e3 };
    }
    let slope = -(f64::from(d.y) / f64::from(view.scale.y.max(1e-6)))
        / (f64::from(d.x) / f64::from(view.scale.x.max(1e-6)));
    slope.clamp(f64::from(f32::MIN), f64::from(f32::MAX)) as f32
}

struct Geometry {
    key: f32,
    handle: f32,
}

impl Geometry {
    const DEFAULT: Self = Self {
        key: KEY_SIZE,
        handle: HANDLE_RADIUS,
    };

    fn from_ui(ui: &egui::Ui) -> Self {
        // egui applies UI scale to points through its zoom factor. The theme's interaction
        // height also controls the proportions of hit targets within that point space.
        let height = ui.spacing().interact_size.y;
        Self {
            key: height * (8.0 / 18.0),
            handle: height * 2.0,
        }
    }

    fn key_rect(&self, pos: egui::Pos2) -> egui::Rect {
        egui::Rect::from_center_size(pos, egui::Vec2::splat(self.key))
    }

    fn handle_pos(&self, view: &View2d, key: egui::Pos2, slope: f32, side: Side) -> egui::Pos2 {
        handle_at(view, key, slope, side.sign(), self.handle)
    }
}

pub(crate) fn pick(source: &dyn Source, view: &View2d, pos: egui::Pos2) -> Option<Hit> {
    hit_test(source, view, pos, &Geometry::DEFAULT)
}

fn hit_test(source: &dyn Source, view: &View2d, pos: egui::Pos2, geometry: &Geometry) -> Option<Hit> {
    let mut handle = None;
    let radius = geometry.handle + geometry.key;
    for i in visible_keys(source, view, pos.x - radius, pos.x + radius) {
        let Some(key) = source.key(i) else {
            continue;
        };
        let at = key.screen(view);
        if geometry.key_rect(at).expand(geometry.key * 0.25).contains(pos) {
            return Some(Hit::Key(i));
        }
        if handle.is_none()
            && let Some(tangent) = key.tangent
        {
            handle = tangent.handles().find_map(|(side, slope)| {
                (geometry.handle_pos(view, at, slope, side).distance(pos) <= geometry.key * 0.75)
                    .then_some(Hit::Tangent(i, side))
            });
        }
    }
    handle
}

#[derive(Clone, Copy)]
pub(crate) enum Action {
    Edit(KeyEdit),
    Scrub(f32),
    /// A clean-up tool on keys `span` (inclusive), or on the whole curve when `None`.
    Cleanup {
        tool: CleanupTool,
        span: Option<(usize, usize)>,
    },
    /// Retimes and rescales a key range (the retime box), in document values.
    Retime(Retime),
}

/// A drag of the retime box: what it holds, the box when it started and where it started.
#[derive(Clone, Copy)]
struct BoxDrag {
    grab: BoxGrab,
    gesture: u64,
    start: SpanBox,
    origin: egui::Vec2,
}

#[derive(Clone, Copy)]
struct Drag {
    hit: Hit,
    gesture: u64,
}

pub(crate) struct Output {
    pub action: Option<Action>,
    /// Stable for the drag. Discrete edits never have a gesture ID.
    pub gesture: Option<u64>,
    /// A new drag cannot merge back into an earlier Inspector change.
    pub started: bool,
}

pub(crate) enum KeyList<'a> {
    Animation,
    Sequence {
        track: &'a str,
        step: f32,
        keys: &'a mut ListKeys,
    },
}

pub(crate) struct Background<'a> {
    pub source: &'a dyn Source,
    pub color: egui::Color32,
    pub locked: bool,
}

pub(crate) struct Options<'a> {
    pub playhead: Option<f32>,
    pub background: &'a [Background<'a>],
    pub list: KeyList<'a>,
    pub color: egui::Color32,
    /// The layout and ghost; `None` keeps them in the widget's own memory.
    pub display: Option<&'a mut CurveDisplay>,
    /// Whether the Clean up menu and the retime box are offered (the caller applies
    /// `Action::Cleanup` and `Action::Retime`).
    pub cleanup: bool,
}

/// Records the outcome of a clean-up in the widget `id`'s menu and rewrites its picked key range
/// to the post-edit span (when the clean-up ran on a picked range).
pub(crate) fn record_cleanup(
    ctx: &egui::Context,
    id: egui::Id,
    tool: CleanupTool,
    span: Option<(usize, usize)>,
    report: crate::curve_cleanup::CleanupReport,
) {
    let text = crate::curve_views::report_text(tool, report.before, report.after);
    let next_span = span.map(|_| (report.first, report.last));
    ctx.data_mut(|d| {
        d.insert_temp(id.with("cleanup-report"), text);
        match next_span {
            Some(pair) => {
                d.insert_temp(id.with("span"), pair);
            }
            None => d.remove::<(usize, usize)>(id.with("span")),
        }
    });
}

/// The key range picked with Shift+click, as `(anchor, end)`, kept while it fits the curve.
fn span_of_raw(raw: Option<(usize, usize)>, len: usize) -> Option<(usize, usize)> {
    raw.filter(|&(a, b)| a < len && b < len && a != b)
        .map(|(a, b)| (a.min(b), a.max(b)))
}

/// Height the canvas asks for when its panel has none left, in interact-size rows.
pub(crate) const MIN_CANVAS_ROWS: f32 = 4.5;

#[tracing::instrument(target = "regia_editor", skip_all, name = "curve_widget")]
pub(crate) fn show(
    ui: &mut egui::Ui,
    id: egui::Id,
    source: &dyn Source,
    view: &mut View2d,
    selected: &mut Option<usize>,
    options: Options<'_>,
) -> Output {
    // `doc` is the curve in document values; `source` is the curve as the layout draws it. Key
    // lists and menus read `doc`; the canvas draws and hit-tests `source` and maps its edits back.
    let doc = source;
    if selected.is_some_and(|i| i >= doc.len()) {
        *selected = None;
    }
    let Options {
        playhead,
        background,
        list,
        color,
        display,
        cleanup,
    } = options;
    let display_id = id.with("display");
    let owned_display = display.is_none();
    let mut own_display = None;
    let display = match display {
        Some(display) => display,
        None => own_display.insert(
            ui.data(|d| d.get_temp::<CurveDisplay>(display_id))
                .unwrap_or_default(),
        ),
    };
    let layout = display.layout;
    let drag_id = id.with("drag");
    let box_id = id.with("box-drag");
    let frozen =
        ui.data(|d| d.get_temp::<Drag>(drag_id).is_some() || d.get_temp::<BoxDrag>(box_id).is_some());
    let maps = view_mappings(ui, id.with("maps"), layout, doc, background, frozen);
    let mapped = Mapped {
        inner: doc,
        map: maps.first().copied().unwrap_or(Mapping::IDENTITY),
    };
    let source: &dyn Source = &mapped;
    let mapped_background: Vec<Mapped<'_>> = background
        .iter()
        .zip(maps.iter().skip(1))
        .map(|(other, &map)| Mapped {
            inner: other.source,
            map,
        })
        .collect();
    let background: Vec<Background<'_>> = background
        .iter()
        .zip(&mapped_background)
        .map(|(other, mapped)| Background {
            source: mapped,
            color: other.color,
            locked: other.locked,
        })
        .collect();
    let layout_id = id.with("layout");
    if ui.data(|d| d.get_temp::<CurveLayout>(layout_id)) != Some(layout) {
        ui.data_mut(|d| {
            d.insert_temp(layout_id, layout);
            d.remove::<bool>(id.with("fitted"));
        });
    }
    let span_id = id.with("span");
    let mut span_raw = ui.data(|d| d.get_temp::<(usize, usize)>(span_id));
    let mut span = span_of_raw(span_raw, doc.len());

    let mut inline_keys = ui
        .data(|d| d.get_temp::<ListKeys>(id.with("keys")))
        .unwrap_or_default();
    let (keys, sequence) = match list {
        KeyList::Animation => (&mut inline_keys, None),
        KeyList::Sequence { track, step, keys } => (keys, Some((track, step))),
    };
    keys.retarget(*selected);
    let fit = |view: &mut View2d| {
        let mut b = source.bounds();
        if layout == CurveLayout::Stacked {
            for other in &background {
                let c = other.source.bounds();
                b = [b[0].min(c[0]), b[1].min(c[1]), b[2].max(c[2]), b[3].max(c[3])];
            }
        }
        view.zoom_to_fit(fit_bounds(b), 0.1);
    };
    let mut keyed = None;
    let mut tool = None;
    if let Some((track, _)) = sequence {
        keyed = egui::Panel::left("seq-curve-keys")
            .resizable(true)
            .default_size(ui.spacing().interact_size.x * (220.0 / 40.0))
            .show(ui, |ui| {
                ui.strong(tr!(
                    "ed-curve-widget-keys-of",
                    "Keys of { $track }",
                    track = track
                ));
                ui.weak(tr!(
                    "ed-curve-widget-frame-and-tangent-keys",
                    "Left / Right: one frame · Alt+Up / Down: tangent slope · Delete"
                ));
                let menus = tool_menus(
                    ui,
                    id,
                    (source, doc),
                    view,
                    MenuState {
                        selected: *selected,
                        sequence: true,
                        cleanup,
                        display: &mut *display,
                        span: &mut span,
                    },
                );
                tool = menus.1;
                key_list(ui, id, doc, keys, selected, sequence).or(menus.0)
            })
            .inner;
    }

    let mut size = ui.available_size();
    if sequence.is_none() {
        let row = ui.spacing().interact_size.y + ui.spacing().item_spacing.y;
        size.y -= row * (doc.len().clamp(1, 5) + 1) as f32;
    }
    let min = ui.spacing().interact_size * egui::vec2(3.0, MIN_CANVAS_ROWS);
    // A short panel reports less height than the floor. Raising the request past that
    // remainder places the canvas below the screen, so a pointer on the bottom key never lands.
    let height = if size.y > 1.0 { size.y } else { min.y };
    let size = egui::vec2(size.x.max(min.x), height);
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click_and_drag());
    let count = doc.len();
    let name = if sequence.is_some() {
        tr!(
            "ed-curve-widget-sequence-canvas",
            "Sequence curve, { $count } keys",
            count = count
        )
    } else {
        tr!(
            "ed-curve-widget-canvas",
            "Curve canvas, { $count } keys",
            count = count
        )
    };
    crate::canvas_keys::name_canvas(ui.ctx(), response.id, &name);
    let fit_id = id.with("fitted");
    let fresh = view.rect.width() < 2.0 || ui.data(|d| d.get_temp::<bool>(fit_id)).is_none();
    view.rect = rect;
    if fresh {
        fit(view);
        ui.data_mut(|d| d.insert_temp(fit_id, true));
    }
    if crate::spacemouse_panes::view2d_in_widget(ui, &response, view).is_some_and(|nav| nav.fit) {
        fit(view);
    }
    let geometry = Geometry::from_ui(ui);
    let painter = ui.painter_at(rect);
    let tokens = ui_tokens(ui.ctx());
    painter.rect_filled(rect, 0.0, tokens.well);
    view.paint_grid_with(
        &painter,
        |x| tr!("ed-curve-widget-axis-seconds", "{ $x }s", x = format!("{x:.2}")),
        true,
        tokens.line,
        tokens.muted,
    );
    for other in &background {
        paint_background(&painter, view, &geometry, other);
    }
    if let Some(points) = display.ghost_points(id, doc) {
        paint_ghost(&painter, view, points, mapped.map, tokens.muted);
    }
    paint_selected_curve(
        &painter,
        view,
        source,
        (*selected, keys.focused()),
        &geometry,
        &tokens,
        color,
    );
    let span_box_now = span.filter(|_| cleanup).and_then(|s| span_box(source, s));
    let box_screen = span_box_now.map(|b| box_rect(view, &b, geometry.key));
    if let Some((first, last)) = span {
        paint_span(
            &painter,
            view,
            source,
            (first, last),
            &geometry,
            tokens.accents.select,
        );
    }
    if let Some(rect) = box_screen {
        paint_box(&painter, rect, geometry.key * 0.6, tokens.accents.select);
    }
    if let Some(playhead) = playhead {
        let x = view.to_screen(egui::vec2(playhead, 0.0)).x;
        painter.line_segment(
            [egui::pos2(x, rect.top()), egui::pos2(x, rect.bottom())],
            egui::Stroke::new(1.5, tokens.accents.alert),
        );
    }

    if sequence.is_none() {
        keyed = key_list(ui, id, doc, keys, selected, None);
        let menus = tool_menus(
            ui,
            id,
            (source, doc),
            view,
            MenuState {
                selected: *selected,
                sequence: false,
                cleanup,
                display: &mut *display,
                span: &mut span,
            },
        );
        keyed = keyed.or(menus.0);
        tool = menus.1;
        ui.data_mut(|d| d.insert_temp(id.with("keys"), inline_keys));
    }
    if owned_display {
        let display = display.clone();
        ui.data_mut(|d| d.insert_temp(display_id, display));
    }
    if span.is_none() || span != span_of_raw(span_raw, doc.len()) {
        span_raw = span;
    }

    let mut drag = ui.data(|d| d.get_temp::<Drag>(drag_id));
    let mut box_drag = ui.data(|d| d.get_temp::<BoxDrag>(box_id));
    let mut started = false;
    if response.drag_started_by(egui::PointerButton::Primary) {
        let origin = ui
            .input(|i| i.pointer.press_origin())
            .or(response.interact_pointer_pos());
        drag = origin
            .and_then(|p| hit_test(source, view, p, &geometry))
            .map(|hit| {
                *selected = Some(hit.index());
                started = true;
                Drag {
                    hit,
                    gesture: NEXT_GESTURE.fetch_add(1, Ordering::Relaxed),
                }
            });
        box_drag = None;
        if drag.is_none()
            && let (Some(at), Some(start), Some(rect)) = (origin, span_box_now, box_screen)
            && let Some(grab) = grab_at(rect, at, geometry.key * 0.5)
        {
            started = true;
            box_drag = Some(BoxDrag {
                grab,
                gesture: NEXT_GESTURE.fetch_add(1, Ordering::Relaxed),
                start,
                origin: view.to_value(at),
            });
        }
        ui.data_mut(|d| {
            match drag {
                Some(drag) => {
                    d.insert_temp(drag_id, drag);
                }
                None => d.remove::<Drag>(drag_id),
            }
            match box_drag {
                Some(box_drag) => {
                    d.insert_temp(box_id, box_drag);
                }
                None => d.remove::<BoxDrag>(box_id),
            }
        });
    }
    if response.drag_stopped_by(egui::PointerButton::Primary) || !ui.input(|i| i.pointer.primary_down()) {
        ui.data_mut(|d| {
            d.remove::<Drag>(drag_id);
            d.remove::<BoxDrag>(box_id);
        });
        drag = None;
        box_drag = None;
    }
    let retime_gesture_id = id.with("retime-gesture");
    let tool_gesture = match tool {
        Some((_, true)) => match ui.data(|d| d.get_temp::<u64>(retime_gesture_id)) {
            Some(gesture) => Some((gesture, false)),
            None => {
                let gesture = NEXT_GESTURE.fetch_add(1, Ordering::Relaxed);
                ui.data_mut(|d| d.insert_temp(retime_gesture_id, gesture));
                Some((gesture, true))
            }
        },
        _ => {
            ui.data_mut(|d| d.remove::<u64>(retime_gesture_id));
            None
        }
    };
    ui.data_mut(|d| match span_raw {
        Some(raw) => {
            d.insert_temp(span_id, raw);
        }
        None => d.remove::<(usize, usize)>(span_id),
    });
    if let Some(action) = keyed {
        return Output {
            action: Some(Action::Edit(action)),
            gesture: None,
            started: false,
        };
    }
    if let Some((Some(action), _)) = tool {
        return Output {
            action: Some(action),
            gesture: tool_gesture.map(|g| g.0),
            started: tool_gesture.is_some_and(|g| g.1),
        };
    }
    if let Some(pos) = response.hover_pos() {
        let (scroll, shift, ctrl) =
            ui.input(|i| (i.smooth_scroll_delta.y, i.modifiers.shift, i.modifiers.ctrl));
        let zoom_axes = if shift {
            egui::vec2(1.0, 0.0)
        } else if ctrl {
            egui::vec2(0.0, 1.0)
        } else {
            egui::vec2(1.0, 1.0)
        };
        let (pans, _) = crate::os_input::view2d_gesture_from_ui(ui, view, pos, zoom_axes, true);
        if !pans && scroll != 0.0 {
            let k = (1.0 + scroll * 0.002).clamp(0.5, 2.0);
            let factors = if shift {
                egui::vec2(k, 1.0)
            } else if ctrl {
                egui::vec2(1.0, k)
            } else {
                egui::Vec2::splat(k)
            };
            view.zoom_about(pos, factors);
        }
    }
    if response.dragged_by(egui::PointerButton::Secondary) || response.dragged_by(egui::PointerButton::Middle)
    {
        view.pan(response.drag_delta());
    }
    let action = if response.dragged_by(egui::PointerButton::Primary)
        && let Some(pos) = response.interact_pointer_pos()
    {
        let value = view.to_value(pos);
        let drawn = if let Some(held) = box_drag {
            let delta = value - held.origin;
            let target = drag_retime(&held.start, held.grab, [delta.x, delta.y]);
            span_box(source, (held.start.first, held.start.last))
                .and_then(|now| box_retime(&now, &held.start, target))
                .map(Action::Retime)
        } else {
            match drag.map(|d| d.hit) {
                Some(Hit::Key(i)) => Some(Action::Edit(KeyEdit::Move {
                    index: selected.unwrap_or(i),
                    time: value.x.max(0.0),
                    value: value.y,
                })),
                Some(Hit::Tangent(i, side)) => source.key(i).and_then(|k| {
                    let slope = slope_from_handle(view, k.screen(view), pos);
                    let tangent = k.tangent?.drag(side, slope, ui.input(|i| i.modifiers.alt));
                    Some(Action::Edit(KeyEdit::Tangent { index: i, tangent }))
                }),
                None => Some(Action::Scrub(value.x.max(0.0))),
            }
        };
        drawn.map(|action| action_to_doc(action, mapped.map))
    } else {
        let hit = |p| hit_test(source, view, p, &geometry);
        if response.double_clicked()
            && let Some(pos) = response.interact_pointer_pos()
            && hit(pos).is_none()
        {
            let value = view.to_value(pos);
            let add = Action::Edit(KeyEdit::Add {
                time: value.x.max(0.0),
                value: value.y,
            });
            return Output {
                action: Some(action_to_doc(add, mapped.map)),
                gesture: None,
                started: false,
            };
        }
        if (response.clicked() || response.secondary_clicked())
            && let Some(pos) = response.interact_pointer_pos()
        {
            let key = hit(pos).map(Hit::index);
            if response.clicked() {
                // Shift+click extends a key range from the range's anchor (or the selected key).
                let shift = ui.input(|i| i.modifiers.shift);
                let anchor = span_raw.map(|(anchor, _)| anchor).or(*selected);
                span_raw = match (shift, key, anchor) {
                    (true, Some(key), Some(anchor)) => Some((anchor, key)),
                    _ => None,
                };
                ui.data_mut(|d| match span_raw {
                    Some(raw) => {
                        d.insert_temp(span_id, raw);
                    }
                    None => d.remove::<(usize, usize)>(span_id),
                });
            }
            *selected = key;
        }
        let mut action = None;
        response.context_menu(|ui| {
            action = menu(ui, (source, doc), view, *selected, sequence.is_some()).map(Action::Edit);
        });
        action
    };
    Output {
        action,
        gesture: drag.map(|d| d.gesture).or(box_drag.map(|b| b.gesture)),
        started,
    }
}

/// The per-curve value mappings of `layout` (the edited curve first). Frozen while a drag runs so
/// the view does not rescale under the pointer.
fn view_mappings(
    ui: &egui::Ui,
    maps_id: egui::Id,
    layout: CurveLayout,
    doc: &dyn Source,
    background: &[Background<'_>],
    frozen: bool,
) -> Vec<Mapping> {
    let count = background.len() + 1;
    if layout == CurveLayout::Overlay {
        return vec![Mapping::IDENTITY; count];
    }
    if frozen
        && let Some(maps) = ui
            .data(|d| d.get_temp::<Vec<Mapping>>(maps_id))
            .filter(|maps| maps.len() == count)
    {
        return maps;
    }
    let bounds: Vec<[f32; 4]> = std::iter::once(doc.bounds())
        .chain(background.iter().map(|other| other.source.bounds()))
        .collect();
    let maps = mappings(layout, &bounds);
    ui.data_mut(|d| d.insert_temp(maps_id, maps.clone()));
    maps
}

/// The retime that takes the span from its box `now` to the box a drag of the box `start` asks
/// for (`target`, a retime of `start`), or `None` when nothing would move.
fn box_retime(now: &SpanBox, start: &SpanBox, target: Retime) -> Option<Retime> {
    let to = target.values.map_or([start.v0, start.v1], |(_, to)| to);
    let from = [now.v0, now.v1];
    let values = (from != to).then_some((from, to));
    (values.is_some() || target.start != now.t0 || target.end != now.t1)
        .then_some(Retime { values, ..target })
}

/// What the curve editor's menus read and change besides the view.
struct MenuState<'a> {
    selected: Option<usize>,
    sequence: bool,
    cleanup: bool,
    display: &'a mut CurveDisplay,
    span: &'a mut Option<(usize, usize)>,
}

/// The Key options, Clean up and View menus. Returns a key edit and a clean-up or retime action
/// (with whether a retime field is being dragged).
fn tool_menus(
    ui: &mut egui::Ui,
    id: egui::Id,
    sources: (&dyn Source, &dyn Source),
    view: &mut View2d,
    state: MenuState<'_>,
) -> (Option<KeyEdit>, Option<(Option<Action>, bool)>) {
    let (drawn, doc) = sources;
    let MenuState {
        selected,
        sequence,
        cleanup,
        display,
        span,
    } = state;
    let mut keyed = None;
    let mut tool = None;
    ui.horizontal_wrapped(|ui| {
        keyed = ui
            .menu_button(tr!("ed-curve-widget-key-options", "Key options"), |ui| {
                menu(ui, (drawn, doc), view, selected, sequence)
            })
            .inner
            .flatten();
        if cleanup {
            let params_id = id.with("cleanup-params");
            let mut params = ui
                .data(|d| d.get_temp::<CleanupParams>(params_id))
                .unwrap_or_default();
            let report = ui.data(|d| d.get_temp::<String>(id.with("cleanup-report")));
            tool = ui
                .menu_button(tr!("ed-curve-widget-clean-up", "Clean up"), |ui| {
                    crate::curve_views::cleanup_menu(ui, doc, span, &mut params, report.as_deref())
                })
                .inner;
            ui.data_mut(|d| d.insert_temp(params_id, params));
        }
        ui.menu_button(tr!("ed-curve-widget-view", "View"), |ui| {
            crate::curve_views::view_menu(ui, display);
        });
    });
    (keyed, tool)
}

/// Rings the keys of the picked key range.
fn paint_span(
    painter: &egui::Painter,
    view: &View2d,
    source: &dyn Source,
    span: (usize, usize),
    geometry: &Geometry,
    color: egui::Color32,
) {
    let clip = painter.clip_rect().expand(geometry.key);
    let visible = visible_keys(source, view, clip.left(), clip.right());
    for i in visible.start.max(span.0)..visible.end.min(span.1 + 1) {
        if let Some(key) = source.key(i) {
            painter.rect_stroke(
                geometry.key_rect(key.screen(view)).expand(2.0),
                1.0,
                egui::Stroke::new(1.5, color),
                egui::StrokeKind::Outside,
            );
        }
    }
}

fn menu(
    ui: &mut egui::Ui,
    sources: (&dyn Source, &dyn Source),
    view: &mut View2d,
    selected: Option<usize>,
    sequence: bool,
) -> Option<KeyEdit> {
    let (drawn, doc) = sources;
    if ui
        .button(tr!("ed-curve-widget-zoom-to-fit", "Zoom to fit"))
        .clicked()
    {
        view.zoom_to_fit(fit_bounds(drawn.bounds()), 0.1);
        ui.close();
        return None;
    }
    let index = selected?;
    key_menu(ui, index, doc.key(index)?, sequence)
}

fn key_menu(ui: &mut egui::Ui, index: usize, key: Key, sequence: bool) -> Option<KeyEdit> {
    ui.label(tr!("ed-curve-widget-menu-key", "Key { $i }", i = index));
    let linear = tr!("ed-curve-widget-linear", "Linear");
    let animation_eases = [
        (tr!("ed-curve-widget-constant", "Constant"), Ease::Step),
        (linear.clone(), Ease::Linear),
        (tr!("ed-curve-widget-cubic-flat", "Cubic (flat)"), Ease::Bezier),
    ];
    let sequence_eases = [
        (linear.clone(), Ease::Linear),
        (tr!("ed-curve-widget-step", "Step"), Ease::Step),
        (tr!("ed-curve-widget-smooth", "Smooth"), Ease::Smooth),
        (tr!("ed-curve-widget-bezier", "Bezier"), Ease::Bezier),
    ];
    let eases = if sequence {
        ui.separator();
        ui.label(tr!("ed-curve-widget-ease", "Ease to the next key"));
        sequence_eases.as_slice()
    } else {
        animation_eases.as_slice()
    };
    for (label, ease) in eases {
        if ui.button(label).clicked() {
            ui.close();
            return Some(KeyEdit::Ease { index, ease: *ease });
        }
    }
    if sequence && let Some(tangent) = key.tangent {
        ui.separator();
        ui.label(tr!("ed-curve-widget-tangent", "Tangent"));
        for (label, mode) in [
            (tr!("ed-curve-widget-auto", "Auto"), TangentEdit::Auto),
            (tr!("ed-curve-widget-flat", "Flat"), TangentEdit::Flat),
            (linear, TangentEdit::Linear),
            (
                tr!("ed-curve-widget-aligned", "Aligned"),
                TangentEdit::Aligned(tangent.average()),
            ),
            (
                tr!("ed-curve-widget-broken", "Broken"),
                TangentEdit::Broken(tangent.slopes.0, tangent.slopes.1),
            ),
        ] {
            if ui.button(label).clicked() {
                ui.close();
                return Some(KeyEdit::Tangent { index, tangent: mode });
            }
        }
        ui.separator();
    }
    if ui
        .button(tr!("ed-curve-widget-delete-key", "Delete key"))
        .clicked()
    {
        ui.close();
        return Some(KeyEdit::Remove { index });
    }
    None
}

fn key_list(
    ui: &mut egui::Ui,
    id: egui::Id,
    source: &dyn Source,
    keys: &mut ListKeys,
    selected: &mut Option<usize>,
    sequence: Option<(&str, f32)>,
) -> Option<KeyEdit> {
    let count = source.len();
    let height = if sequence.is_some() {
        ui.available_height().max(ui.spacing().interact_size.y * 3.0)
    } else {
        (ui.spacing().interact_size.y + ui.spacing().item_spacing.y) * count.clamp(1, 5) as f32
    };
    let name = |i| {
        let Some(key) = source.key(i) else {
            return String::new();
        };
        if let Some((track, _)) = sequence {
            return sequence_key_name(track, i, key.time);
        }
        let kind = match key.ease {
            Ease::Step => tr!("ed-curve-widget-kind-constant", "constant"),
            Ease::Linear => tr!("ed-curve-widget-kind-linear", "linear"),
            Ease::Smooth => tr!("ed-curve-widget-kind-smooth", "smooth"),
            Ease::Bezier => tr!("ed-curve-widget-kind-cubic", "cubic"),
        };
        tr!(
            "ed-curve-widget-key-row",
            "Key { $index } of { $count }: { $time } s, value { $value }, { $kind }",
            index = i + 1,
            count = count,
            time = format!("{:.2}", key.time),
            value = format!("{:.2}", key.value),
            kind = kind
        )
    };
    let mut action = None;
    for event in list_rows(ui, id.with("key-list"), keys, count, height, *selected, &name) {
        let edit = match event {
            RowKey::Activate(i) => {
                *selected = Some(i);
                None
            }
            RowKey::Delete(index) => Some(KeyEdit::Remove { index }),
            RowKey::Palette(i) => source.key(i).and_then(|k| {
                let step = sequence.map_or(KEY_TIME_STEP, |(_, step)| step);
                let time = k.time + step;
                Some(KeyEdit::Add {
                    time,
                    value: source.sample(time)?,
                })
            }),
            RowKey::Arrow {
                row,
                dx,
                dy,
                alt,
                coarse,
            } => source.key(row).and_then(|key| {
                if let Some((_, step)) = sequence {
                    if !alt && dx != 0 {
                        Some(KeyEdit::Move {
                            index: row,
                            time: (key.time + dx as f32 * step).max(0.0),
                            value: key.value,
                        })
                    } else if alt && dy != 0 {
                        let step = if coarse {
                            TANGENT_KEY_COARSE
                        } else {
                            TANGENT_KEY_STEP
                        };
                        let slope = key.tangent?.average() - dy as f32 * step;
                        Some(KeyEdit::Tangent {
                            index: row,
                            tangent: TangentEdit::Aligned(slope),
                        })
                    } else {
                        None
                    }
                } else if dx != 0 || alt {
                    let time_step = KEY_TIME_STEP * if coarse { 10.0 } else { 1.0 };
                    let value = if dy == 0 {
                        key.value
                    } else {
                        let step = value_step(source) * if coarse { 4.0 } else { 1.0 };
                        key.value - dy as f32 * step
                    };
                    Some(KeyEdit::Move {
                        index: row,
                        time: (key.time + dx as f32 * time_step).max(0.0),
                        value,
                    })
                } else {
                    None
                }
            }),
            _ => None,
        };
        action = edit.or(action);
    }
    action
}

pub(crate) fn numeric_rows(
    ui: &mut egui::Ui,
    id: egui::Id,
    name: &str,
    source: &dyn Source,
) -> Option<(KeyEdit, bool)> {
    let height = ui.spacing().interact_size.y;
    let mut edit = None;
    egui::ScrollArea::vertical()
        .id_salt(id.with("numeric-keys"))
        .max_height((height + ui.spacing().item_spacing.y) * 6.0)
        .show_rows(ui, height, source.len(), |ui, rows| {
            for index in rows {
                let Some(key) = source.key(index) else {
                    continue;
                };
                let row = tr!(
                    "ed-curve-widget-number-row",
                    "{ $name } key { $index }",
                    name = name,
                    index = index + 1
                );
                ui.push_id(index, |ui| {
                    ui.horizontal(|ui| {
                        let mut time = key.time;
                        let mut value = key.value;
                        let t = number(ui, &mut time, &tr!("ed-curve-widget-time", "t"), &row);
                        let v = number(ui, &mut value, &tr!("ed-curve-widget-value", "v"), &row);
                        if let Some(continuous) = t.or(v) {
                            edit = Some((KeyEdit::Move { index, time, value }, continuous));
                        }
                        if let Some(tangent) = key.tangent {
                            let (mut left, mut right) = tangent.slopes;
                            let a = number(ui, &mut left, &tr!("ed-curve-widget-in", "in"), &row);
                            let b = number(ui, &mut right, &tr!("ed-curve-widget-out", "out"), &row);
                            if let Some(continuous) = a.or(b) {
                                edit = Some((
                                    KeyEdit::Tangent {
                                        index,
                                        tangent: TangentEdit::Broken(left, right),
                                    },
                                    continuous,
                                ));
                            }
                        }
                        let button = ui.add(crate::controls::floor_button(
                            ui,
                            tr!("ed-curve-widget-remove", "Remove"),
                        ));
                        if crate::a11y_audit::name(
                            button,
                            egui::WidgetType::Button,
                            &tr!("ed-curve-widget-remove-row", "Remove { $row }", row = row),
                        )
                        .clicked()
                        {
                            edit = Some((KeyEdit::Remove { index }, false));
                        }
                    })
                });
            }
        });
    edit
}

fn number(ui: &mut egui::Ui, value: &mut f32, label: &str, row: &str) -> Option<bool> {
    let before = *value;
    let response = ui.add(
        egui::DragValue::new(value)
            .speed(0.01)
            .prefix(format!("{label} ")),
    );
    let response = crate::a11y_audit::name(
        response,
        egui::WidgetType::DragValue,
        &tr!(
            "ed-curve-widget-number-control",
            "{ $row } { $label }",
            row = row,
            label = label
        ),
    );
    if !value.is_finite() {
        *value = before;
    }
    (*value != before).then(|| response.dragged())
}

pub(crate) fn sequence_key_name(track: &str, index: usize, time: f32) -> String {
    tr!(
        "ed-curve-widget-sequence-row",
        "{ $track } key { $index } at { $time } s",
        track = track,
        index = index,
        time = format!("{time:.3}")
    )
}

pub(crate) fn value_step(source: &dyn Source) -> f32 {
    let b = source.bounds();
    ((b[3] - b[1]) / 20.0).max(0.01)
}

fn fit_bounds(b: [f32; 4]) -> [f32; 4] {
    let b = if b.iter().all(|v| v.is_finite()) {
        b
    } else {
        [0.0, 0.0, 1.0, 1.0]
    };
    [b[0], b[1], b[2].max(b[0] + 1.0), b[3].max(b[1] + 0.5)]
}

/// Find the key interval covered by a screen range using the document's time order.
fn visible_keys(source: &dyn Source, view: &View2d, left: f32, right: f32) -> std::ops::Range<usize> {
    let scale = f64::from(view.scale.x);
    if !(scale > 0.0 && scale.is_finite()) {
        return 0..source.len();
    }
    let time_at = |x| f64::from(view.position.x) + f64::from(x - view.rect.center().x) / scale;
    let (lo, hi) = (time_at(left), time_at(right));
    let boundary = |before: &dyn Fn(f64) -> bool| {
        let (mut start, mut end) = (0, source.len());
        while start < end {
            let mid = start.midpoint(end);
            if before(f64::from(source.time(mid))) {
                start = mid + 1;
            } else {
                end = mid;
            }
        }
        start
    };
    boundary(&|time| time < lo)..boundary(&|time| time <= hi)
}

pub(crate) fn paint_preview(painter: &egui::Painter, rect: egui::Rect, curve: &Curve) {
    let [t0, v0, t1, v1] = curve.bounds();
    let t1 = t1.max(t0 + 1e-3);
    let v1 = v1.max(v0 + 1e-3).max(1.0);
    let v0 = v0.min(0.0);
    let rect = rect.shrink2(egui::vec2(0.0, 2.0));
    let view = View2d {
        position: egui::vec2(t0.midpoint(t1), v0.midpoint(v1)),
        scale: egui::vec2(rect.width() / (t1 - t0), rect.height() / (v1 - v0)),
        rect,
    };
    let tokens = ui_tokens(painter.ctx());
    sample_line(
        painter,
        &view,
        |t| curve.sample(t),
        egui::Stroke::new(1.0, tokens.accents.select),
    );
}

fn sample_line(
    painter: &egui::Painter,
    view: &View2d,
    sample: impl Fn(f32) -> Option<f32>,
    stroke: egui::Stroke,
) {
    sample_line_split(painter, view, None, sample, stroke);
}

/// How much of a curve's color the extrapolated parts keep.
const EXTRAPOLATED_ALPHA: f32 = 0.45;

/// Samples a curve across the view, one point per two screen points. With a keyed `span`, the
/// parts before and after it are drawn dashed and dimmed so the extrapolation reads apart from
/// the keyed curve.
fn sample_line_split(
    painter: &egui::Painter,
    view: &View2d,
    span: Option<(f32, f32)>,
    sample: impl Fn(f32) -> Option<f32>,
    stroke: egui::Stroke,
) {
    let rect = view.rect;
    let steps = ((rect.width() / 2.0) as usize).clamp(8, 4096);
    let point = |time: f32| {
        let value = sample(time)?;
        value.is_finite().then(|| view.to_screen(egui::vec2(time, value)))
    };
    let times = (0..=steps).map(|i| {
        let x = rect.left() + rect.width() * i as f32 / steps as f32;
        view.to_value(egui::pos2(x, 0.0)).x
    });
    let Some((first, last)) = span.filter(|(a, b)| a.is_finite() && b.is_finite() && a <= b) else {
        let line = times.filter_map(point).collect::<Vec<_>>();
        if line.len() > 1 {
            painter.add(egui::Shape::line(line, stroke));
        }
        return;
    };
    // Each part ends exactly on the key it meets, so the three parts join without a gap.
    let mut before = Vec::new();
    let mut inside = Vec::new();
    let mut after = Vec::new();
    for time in times {
        let part = if time < first {
            &mut before
        } else if time > last {
            &mut after
        } else {
            &mut inside
        };
        part.extend(point(time));
    }
    let (at_first, at_last) = (point(first), point(last));
    before.extend(at_first);
    let inside: Vec<_> = at_first.into_iter().chain(inside).chain(at_last).collect();
    if let Some(p) = at_last {
        after.insert(0, p);
    }
    let dim = egui::Stroke::new(stroke.width, stroke.color.gamma_multiply(EXTRAPOLATED_ALPHA));
    for outside in [before, after] {
        if outside.len() > 1 {
            painter.extend(egui::Shape::dashed_line(&outside, dim, 6.0, 4.0));
        }
    }
    if inside.len() > 1 {
        painter.add(egui::Shape::line(inside, stroke));
    }
}

/// Every curve extrapolation mode, in menu order.
pub(crate) const EXTRAPOLATION_MODES: [CurveExtrapolation; 5] = [
    CurveExtrapolation::Hold,
    CurveExtrapolation::Linear,
    CurveExtrapolation::Loop,
    CurveExtrapolation::LoopWithOffset,
    CurveExtrapolation::PingPong,
];

/// The menu text of an extrapolation mode.
pub(crate) fn extrapolation_label(mode: CurveExtrapolation) -> String {
    match mode {
        CurveExtrapolation::Hold => tr!("ed-curve-widget-extrap-hold", "Hold"),
        CurveExtrapolation::Linear => tr!("ed-curve-widget-extrap-linear", "Linear"),
        CurveExtrapolation::Loop => tr!("ed-curve-widget-extrap-loop", "Loop"),
        CurveExtrapolation::LoopWithOffset => {
            tr!("ed-curve-widget-extrap-loop-offset", "Loop with offset")
        }
        CurveExtrapolation::PingPong => tr!("ed-curve-widget-extrap-ping-pong", "Ping-pong"),
    }
}

/// The before-first-key (`before`) or after-last-key extrapolation picker. Returns the mode
/// picked this frame when it differs from `current`.
pub(crate) fn extrapolation_picker(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    before: bool,
    current: CurveExtrapolation,
) -> Option<CurveExtrapolation> {
    let (label, name) = if before {
        (
            tr!("ed-curve-widget-extrap-before", "Before"),
            tr!(
                "ed-curve-widget-extrap-before-name",
                "Extrapolation before the first key"
            ),
        )
    } else {
        (
            tr!("ed-curve-widget-extrap-after", "After"),
            tr!(
                "ed-curve-widget-extrap-after-name",
                "Extrapolation after the last key"
            ),
        )
    };
    ui.label(label);
    let mut picked = None;
    let combo = egui::ComboBox::from_id_salt(id_salt)
        .selected_text(extrapolation_label(current))
        .show_ui(ui, |ui| {
            for mode in EXTRAPOLATION_MODES {
                if ui
                    .selectable_label(mode == current, extrapolation_label(mode))
                    .clicked()
                    && mode != current
                {
                    picked = Some(mode);
                }
            }
        });
    crate::a11y_audit::name(combo.response, egui::WidgetType::ComboBox, &name);
    picked
}

fn paint_selected_curve(
    painter: &egui::Painter,
    view: &View2d,
    source: &dyn Source,
    selection: (Option<usize>, Option<usize>),
    geometry: &Geometry,
    tokens: &ThemeTokens,
    color: egui::Color32,
) {
    let (selected, focused) = selection;
    sample_line_split(
        painter,
        view,
        source.key_span(),
        |t| source.sample(t),
        egui::Stroke::new(2.0, color),
    );
    let clip = painter.clip_rect().expand(geometry.handle + geometry.key);
    for i in visible_keys(source, view, clip.left(), clip.right()) {
        let Some(key) = source.key(i) else {
            continue;
        };
        let at = key.screen(view);
        if !clip.contains(at) {
            continue;
        }
        if let Some(tangent) = key.tangent {
            for (side, slope) in tangent.handles() {
                let handle = geometry.handle_pos(view, at, slope, side);
                painter.line_segment([at, handle], egui::Stroke::new(1.0, tokens.muted));
                painter.circle_filled(handle, geometry.key * (3.5 / 8.0), tokens.warn);
            }
        }
        let fill = if selected == Some(i) {
            tokens.accents.active
        } else {
            tokens.strong
        };
        let rect = geometry.key_rect(at);
        painter.rect_filled(rect, 1.0, fill);
        if focused == Some(i) {
            crate::canvas_keys::focus_ring(painter, rect);
        }
    }
}

fn paint_background(painter: &egui::Painter, view: &View2d, geometry: &Geometry, other: &Background<'_>) {
    let width = if other.locked { 1.0 } else { 1.5 };
    sample_line_split(
        painter,
        view,
        other.source.key_span(),
        |t| other.source.sample(t),
        egui::Stroke::new(width, other.color),
    );
    let clip = painter.clip_rect().expand(geometry.key);
    for index in visible_keys(other.source, view, clip.left(), clip.right()) {
        if let Some(key) = other.source.key(index) {
            paint_marker(painter, key.screen(view), geometry.key, other.color);
        }
    }
}

fn paint_marker(painter: &egui::Painter, at: egui::Pos2, key_size: f32, color: egui::Color32) {
    if painter.clip_rect().expand(key_size).contains(at) {
        painter.rect_filled(
            egui::Rect::from_center_size(at, egui::Vec2::splat(key_size * 0.6)),
            0.0,
            color,
        );
    }
}

/// Paints a secondary curve and its keys in the given view.
pub fn paint_background_curve(
    painter: &egui::Painter,
    view: &View2d,
    sample: &dyn Fn(f32) -> Option<f32>,
    keys: &[(f32, f32)],
    color: egui::Color32,
    locked: bool,
) {
    let width = if locked { 1.0 } else { 1.5 };
    sample_line(painter, view, sample, egui::Stroke::new(width, color));
    for &(t, v) in keys {
        paint_marker(painter, view.to_screen(egui::vec2(t, v)), KEY_SIZE, color);
    }
}

/// The multi-curve view's per-curve state (spec addendum § 11.3, P-208): which curves are hidden
/// and which are locked. Curves are keyed by a caller-chosen string (`curve:<name>`,
/// `property:<path>`, `track:<index>:<component>`). Every curve is visible and unlocked until the
/// user says otherwise. View state only: never saved, never on the undo stack.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MultiCurve {
    /// Hidden curves.
    pub hidden: std::collections::BTreeSet<String>,
    /// Locked curves: drawn, but their keys cannot be edited.
    pub locked: std::collections::BTreeSet<String>,
    /// Curves drawn alone while this set is non-empty. An empty set draws every curve that is not hidden.
    pub solo: std::collections::BTreeSet<String>,
    /// Time snap step in seconds. Zero is off.
    pub snap_time: f32,
    /// Value snap step. Zero is off.
    pub snap_value: f32,
    /// The layout (overlay, stacked, normalized) and the ghost of the curve before edits.
    pub display: CurveDisplay,
}

impl MultiCurve {
    /// Whether the curve `key` is drawn. A non-empty solo set draws only those curves.
    #[must_use]
    pub fn visible(&self, key: &str) -> bool {
        if !self.solo.is_empty() {
            return self.solo.contains(key);
        }
        !self.hidden.contains(key)
    }

    /// Whether the curve `key` is soloed.
    #[must_use]
    pub fn is_solo(&self, key: &str) -> bool {
        self.solo.contains(key)
    }

    /// Solos or unsolos the curve `key`.
    pub fn set_solo(&mut self, key: &str, solo: bool) {
        if solo {
            self.solo.insert(key.to_string());
        } else {
            self.solo.remove(key);
        }
    }

    /// Whether the curve `key` is locked.
    #[must_use]
    pub fn is_locked(&self, key: &str) -> bool {
        self.locked.contains(key)
    }

    /// Shows or hides the curve `key`.
    pub fn set_visible(&mut self, key: &str, visible: bool) {
        if visible {
            self.hidden.remove(key);
        } else {
            self.hidden.insert(key.to_string());
        }
    }

    /// Locks or unlocks the curve `key`.
    pub fn set_locked(&mut self, key: &str, locked: bool) {
        if locked {
            self.locked.insert(key.to_string());
        } else {
            self.locked.remove(key);
        }
    }
}

/// The curve palette: an ordered list of theme tokens (the three axis colors, then the accents
/// and the data-kind colors), so curve colors follow the theme.
#[must_use]
pub fn curve_palette(tokens: &crate::theme::ThemeTokens) -> Vec<egui::Color32> {
    palette_head(tokens)
        .into_iter()
        .chain(tokens.data_kinds)
        .collect()
}

fn palette_head(tokens: &ThemeTokens) -> [egui::Color32; 8] {
    [
        tokens.overlay.gizmo_x,
        tokens.overlay.gizmo_y,
        tokens.overlay.gizmo_z,
        tokens.accents.active,
        tokens.accents.select,
        tokens.accents.ok,
        tokens.warn,
        tokens.signal,
    ]
}

/// The palette color of the `index`-th curve (wrapping).
#[must_use]
pub fn curve_color(tokens: &crate::theme::ThemeTokens, index: usize) -> egui::Color32 {
    let head = palette_head(tokens);
    let index = index % (head.len() + tokens.data_kinds.len());
    head.get(index)
        .copied()
        .unwrap_or_else(|| tokens.data_kinds[index - head.len()])
}

/// `[t0, v0, t1, v1]` bounds covering every point set (each `(time, value)`), padded so a flat
/// or empty set still frames a visible area. Feed it to `View2d::zoom_to_fit` ("frame all").
#[must_use]
pub fn frame_all<'a>(sets: impl IntoIterator<Item = &'a [(f32, f32)]>) -> [f32; 4] {
    let mut b = [f32::MAX, f32::MAX, f32::MIN, f32::MIN];
    for &(t, v) in sets.into_iter().flatten() {
        if t.is_finite() && v.is_finite() {
            b = [b[0].min(t), b[1].min(v), b[2].max(t), b[3].max(v)];
        }
    }
    if b[0] > b[2] {
        b = [0.0, 0.0, 1.0, 1.0];
    }
    [b[0], b[1], b[2].max(b[0] + 1.0), b[3].max(b[1] + 0.5)]
}

/// A curve's keys as `(time, value)` points.
#[must_use]
pub fn key_points(curve: &Curve) -> Vec<(f32, f32)> {
    curve.keys.iter().map(|k| (k.location, k.value)).collect()
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    #[test]
    fn authored_canvas_samples_weighted_segments_and_keeps_split_slopes() {
        use regia_animation::curve::CurveKey;
        use regia_animation::curve_tangents::{CurveKeyHandles, TangentMode};
        let kind = CurveKeyKind::Cubic {
            left_tangent: 2.0,
            right_tangent: 2.0,
        };
        let curve = Curve::from(vec![CurveKey::new(0.0, 0.0, kind), CurveKey::new(3.0, 0.0, kind)]);
        let handles = [CurveKeyHandles {
            mode: TangentMode::Broken,
            left_weight: 0.5,
            right_weight: 0.5,
        }; 2];
        let view = Authored {
            curve: &curve,
            handles: &handles,
        };
        // At Bezier parameter 1/4, the controls (1.5, 3) and (1.5, -3) give this point.
        let sample = view.sample(0.890625).expect("sample");
        assert!((sample - 0.84375).abs() < 1e-5, "{sample}");
        assert_ne!(sample, curve.value_at(0.890625));
        assert!(view.key(0).expect("key").tangent.expect("handles").broken);
        let missing = Authored {
            curve: &curve,
            handles: &handles[..1],
        };
        assert_eq!(missing.sample(0.890625), curve.sample(0.890625));
        assert!(!missing.key(0).expect("key").tangent.expect("handles").broken);
    }

    struct CountedKeys {
        time_reads: Cell<usize>,
        key_reads: Cell<usize>,
    }

    impl Source for CountedKeys {
        fn len(&self) -> usize {
            1_000_000
        }

        fn key(&self, index: usize) -> Option<Key> {
            self.key_reads.set(self.key_reads.get() + 1);
            Some(Key {
                time: index as f32,
                value: 0.0,
                ease: Ease::Linear,
                tangent: None,
            })
        }

        fn time(&self, index: usize) -> f32 {
            self.time_reads.set(self.time_reads.get() + 1);
            index as f32
        }

        fn sample(&self, _: f32) -> Option<f32> {
            Some(0.0)
        }
    }

    #[test]
    fn curve_widget_pick_only_reads_keys_near_the_pointer() {
        let source = CountedKeys {
            time_reads: Cell::new(0),
            key_reads: Cell::new(0),
        };
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(600.0, 300.0));
        let view = View2d {
            rect,
            position: egui::vec2(500_000.0, 0.0),
            scale: egui::vec2(100.0, 100.0),
        };
        assert!(matches!(
            pick(&source, &view, rect.center()),
            Some(Hit::Key(500_000))
        ));
        assert_eq!(source.key_reads.get(), 1);
        assert!(source.time_reads.get() <= 42, "two logarithmic searches");
    }

    #[test]
    fn curve_widget_responds_to_pinch_zoom() {
        let source = CountedKeys {
            time_reads: Cell::new(0),
            key_reads: Cell::new(0),
        };
        let ctx = egui::Context::default();
        let mut view = View2d {
            rect: egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(600.0, 300.0)),
            position: egui::vec2(1.0, 0.0),
            scale: egui::vec2(100.0, 100.0),
        };
        let mut selected = None;
        let mut run = |view: &mut View2d, events: Vec<egui::Event>| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(600.0, 300.0),
                )),
                events,
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    show(
                        ui,
                        egui::Id::new("pinch-curve"),
                        &source,
                        view,
                        &mut selected,
                        Options {
                            playhead: None,
                            background: &[],
                            list: KeyList::Animation,
                            color: egui::Color32::WHITE,
                            display: None,
                            cleanup: false,
                        },
                    );
                });
            });
            out.textures_delta.clear();
        };
        let at = egui::pos2(340.0, 140.0);
        run(&mut view, vec![egui::Event::PointerMoved(at)]);
        let before = view.scale;
        run(&mut view, vec![egui::Event::Zoom(2.0)]);
        assert!(
            view.scale.x > before.x && view.scale.y > before.y,
            "pinch zooms the 2D curve view: {before:?} -> {:?}",
            view.scale
        );
    }
}
