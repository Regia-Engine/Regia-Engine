// SPDX-License-Identifier: MPL-2.0
//! The shared curve editor's advanced views and tool menus (book `agents/curve-cleanup.md`,
//! ADR-13589): the overlay, stacked and normalized layouts, the ghost of the curve before edits,
//! the retime box around a key range, and the Clean up and View menus.
//!
//! A layout is a per-curve linear value mapping (`value * scale + offset`). The widget draws and
//! hit-tests every curve through `Mapped`, and maps an edit back to document values before it
//! leaves the widget (`action_to_doc`), so the adapters never see layout coordinates. While a
//! drag runs the mapping is frozen, so a key dragged past the curve's old range does not make
//! the normalized view rescale under the pointer.
//!
//! All of this is view state: never saved, never on the undo stack.

use regia_framework::sequencer::edit::{KeyEdit, TangentEdit};

use crate::anim::view2d::View2d;
use crate::curve_cleanup::{
    CleanupTool, DEFAULT_PERIOD, DEFAULT_RATE, DEFAULT_TOLERANCE, MAX_BAKE_RATE, Retime,
};
use crate::curve_widget::{Action, Key, Source, Tangents};

/// Uniform samples a ghost keeps (the curve's keys are added when there are no more of them).
pub(crate) const GHOST_SAMPLES: usize = 1024;

/// Height of one lane of the stacked layout, in normalized units (a lane is 1 tall plus a gap).
pub(crate) const STACK_PITCH: f32 = 1.25;

/// How the curve editor lays out the curves it draws.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CurveLayout {
    /// Every curve in its own values, on one shared value axis.
    #[default]
    Overlay,
    /// Each curve scaled to 0..1 and given its own lane, the edited curve at the bottom.
    Stacked,
    /// Each curve scaled to 0..1 on one shared axis, so curves of different ranges compare.
    Normalized,
}

impl CurveLayout {
    /// Every layout, in menu order.
    pub const ALL: [Self; 3] = [Self::Overlay, Self::Stacked, Self::Normalized];

    /// The agent name (`overlay`, `stacked`, `normalized`).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Overlay => "overlay",
            Self::Stacked => "stacked",
            Self::Normalized => "normalized",
        }
    }

    /// The layout called `name`.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|l| l.name() == name)
    }

    fn label(self) -> String {
        match self {
            Self::Overlay => tr!("ed-curve-views-overlay", "Overlay"),
            Self::Stacked => tr!("ed-curve-views-stacked", "Stacked"),
            Self::Normalized => tr!("ed-curve-views-normalized", "Normalized"),
        }
    }
}

/// The shared curve editor's view options: the layout and the ghost of the curve before edits.
/// View state only: never saved, never on the undo stack.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CurveDisplay {
    /// How curves are laid out.
    pub layout: CurveLayout,
    /// Whether the editor draws a ghost of the edited curve as it was when the ghost was taken.
    pub ghost: bool,
    ghost_line: Option<GhostLine>,
}

#[derive(Clone, Debug, PartialEq)]
struct GhostLine {
    /// The widget the ghost belongs to: another curve (another widget) takes a new ghost.
    owner: egui::Id,
    /// `[time, value]` points in document values, sorted by time.
    points: Vec<[f32; 2]>,
}

impl CurveDisplay {
    /// Turns the ghost on or off. Turning it on takes a new ghost the next time the curve is
    /// drawn.
    pub fn set_ghost(&mut self, on: bool) {
        self.ghost = on;
        self.ghost_line = None;
    }

    /// Drops the current ghost; the next draw takes a new one from the curve as it is then.
    pub fn reset_ghost(&mut self) {
        self.ghost_line = None;
    }

    /// Whether a ghost has been taken.
    #[must_use]
    pub fn has_ghost(&self) -> bool {
        self.ghost && self.ghost_line.is_some()
    }

    /// The ghost of the widget `owner`'s curve, taken from `source` now when there is none (or
    /// the ghost belongs to another widget). `None` while the ghost is off.
    pub(crate) fn ghost_points(&mut self, owner: egui::Id, source: &dyn Source) -> Option<&[[f32; 2]]> {
        if !self.ghost {
            return None;
        }
        if self.ghost_line.as_ref().is_none_or(|g| g.owner != owner) {
            self.ghost_line = Some(GhostLine {
                owner,
                points: capture_ghost(source),
            });
        }
        self.ghost_line.as_ref().map(|g| g.points.as_slice())
    }
}

/// A ghost polyline of `source`: [`GHOST_SAMPLES`] uniform samples over its keys, plus every key
/// when there are no more keys than samples (so corners stay sharp).
pub(crate) fn capture_ghost(source: &dyn Source) -> Vec<[f32; 2]> {
    let len = source.len();
    if len == 0 {
        return Vec::new();
    }
    let (t0, t1) = (source.time(0), source.time(len - 1));
    let mut points: Vec<[f32; 2]> = (0..=GHOST_SAMPLES)
        .filter_map(|i| {
            let t = t0 + (t1 - t0) * i as f32 / GHOST_SAMPLES as f32;
            source.sample(t).filter(|v| v.is_finite()).map(|v| [t, v])
        })
        .collect();
    if len <= GHOST_SAMPLES {
        points.extend((0..len).filter_map(|i| source.key(i)).map(|k| [k.time, k.value]));
    }
    points.sort_by(|a, b| a[0].total_cmp(&b[0]));
    points.dedup_by(|a, b| a[0] == b[0] && a[1] == b[1]);
    points
}

/// A linear value mapping from document values to layout values.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Mapping {
    pub scale: f32,
    pub offset: f32,
}

impl Mapping {
    pub(crate) const IDENTITY: Self = Self {
        scale: 1.0,
        offset: 0.0,
    };

    pub(crate) fn to_view(self, v: f32) -> f32 {
        v * self.scale + self.offset
    }

    pub(crate) fn to_doc(self, v: f32) -> f32 {
        (v - self.offset) / self.scale
    }
}

/// One mapping per curve (`bounds[i]` is curve `i`'s `[t0, v0, t1, v1]`; curve 0 is the edited
/// one) for `layout`.
pub(crate) fn mappings(layout: CurveLayout, bounds: &[[f32; 4]]) -> Vec<Mapping> {
    bounds
        .iter()
        .enumerate()
        .map(|(lane, b)| {
            if layout == CurveLayout::Overlay {
                return Mapping::IDENTITY;
            }
            let (lo, hi) = (b[1], b[3]);
            let mut map = if !(lo.is_finite() && hi.is_finite()) {
                Mapping::IDENTITY
            } else if hi - lo > 1e-6 {
                Mapping {
                    scale: 1.0 / (hi - lo),
                    offset: -lo / (hi - lo),
                }
            } else {
                // A flat curve sits in the middle of its lane.
                Mapping {
                    scale: 1.0,
                    offset: 0.5 - lo,
                }
            };
            if layout == CurveLayout::Stacked {
                map.offset += lane as f32 * STACK_PITCH;
            }
            map
        })
        .collect()
}

/// A source drawn through a value mapping.
pub(crate) struct Mapped<'a> {
    pub inner: &'a dyn Source,
    pub map: Mapping,
}

impl Source for Mapped<'_> {
    fn len(&self) -> usize {
        self.inner.len()
    }

    fn key(&self, index: usize) -> Option<Key> {
        let key = self.inner.key(index)?;
        Some(Key {
            value: self.map.to_view(key.value),
            tangent: key.tangent.map(|t| Tangents {
                slopes: (t.slopes.0 * self.map.scale, t.slopes.1 * self.map.scale),
                ..t
            }),
            ..key
        })
    }

    fn time(&self, index: usize) -> f32 {
        self.inner.time(index)
    }

    fn sample(&self, time: f32) -> Option<f32> {
        self.inner.sample(time).map(|v| self.map.to_view(v))
    }

    fn bounds(&self) -> [f32; 4] {
        let b = self.inner.bounds();
        let (a, c) = (self.map.to_view(b[1]), self.map.to_view(b[3]));
        [b[0], a.min(c), b[2], a.max(c)]
    }
}

/// `action` with its values mapped from layout values back to document values.
pub(crate) fn action_to_doc(action: Action, map: Mapping) -> Action {
    if map == Mapping::IDENTITY {
        return action;
    }
    let slope = |s: f32| s / map.scale;
    match action {
        Action::Edit(KeyEdit::Move { index, time, value }) => Action::Edit(KeyEdit::Move {
            index,
            time,
            value: map.to_doc(value),
        }),
        Action::Edit(KeyEdit::Add { time, value }) => Action::Edit(KeyEdit::Add {
            time,
            value: map.to_doc(value),
        }),
        Action::Edit(KeyEdit::Tangent { index, tangent }) => Action::Edit(KeyEdit::Tangent {
            index,
            tangent: match tangent {
                TangentEdit::Aligned(s) => TangentEdit::Aligned(slope(s)),
                TangentEdit::Broken(a, b) => TangentEdit::Broken(slope(a), slope(b)),
                other => other,
            },
        }),
        Action::Retime(r) => Action::Retime(Retime {
            values: r.values.map(|(from, to)| {
                (
                    [map.to_doc(from[0]), map.to_doc(from[1])],
                    [map.to_doc(to[0]), map.to_doc(to[1])],
                )
            }),
            ..r
        }),
        other => other,
    }
}

/// The box around keys `first..=last`, in the values the widget draws.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct SpanBox {
    pub first: usize,
    pub last: usize,
    pub t0: f32,
    pub t1: f32,
    pub v0: f32,
    pub v1: f32,
    /// Time of the key before the span, if any.
    pub prev: Option<f32>,
    /// Time of the key after the span, if any.
    pub next: Option<f32>,
}

/// The box around the keys of `span`, or `None` when the span is not inside the curve.
pub(crate) fn span_box(source: &dyn Source, span: (usize, usize)) -> Option<SpanBox> {
    let (first, last) = span;
    if first > last || last >= source.len() {
        return None;
    }
    let (mut v0, mut v1) = (f32::MAX, f32::MIN);
    for i in first..=last {
        let k = source.key(i)?;
        v0 = v0.min(k.value);
        v1 = v1.max(k.value);
    }
    Some(SpanBox {
        first,
        last,
        t0: source.time(first),
        t1: source.time(last),
        v0,
        v1,
        prev: first.checked_sub(1).map(|i| source.time(i)),
        next: (last + 1 < source.len()).then(|| source.time(last + 1)),
    })
}

/// Which part of the retime box a drag holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BoxGrab {
    /// The left edge: retimes the span about its end.
    Left,
    /// The right edge: retimes the span about its start.
    Right,
    /// The bottom edge: scales values about the top.
    Bottom,
    /// The top edge: scales values about the bottom.
    Top,
    /// Inside: moves the keys in time and value.
    Body,
}

/// The retime box on screen, padded so a one-key or flat span still has a grabbable box.
pub(crate) fn box_rect(view: &View2d, b: &SpanBox, pad: f32) -> egui::Rect {
    let a = view.to_screen(egui::vec2(b.t0, b.v0));
    let c = view.to_screen(egui::vec2(b.t1, b.v1));
    egui::Rect::from_two_pos(a, c).expand(pad)
}

/// What a press at `pos` grabs of the box `rect`: an edge within `margin`, else the inside.
pub(crate) fn grab_at(rect: egui::Rect, pos: egui::Pos2, margin: f32) -> Option<BoxGrab> {
    if !rect.expand(margin).contains(pos) {
        return None;
    }
    let near = |a: f32, b: f32| (a - b).abs() <= margin;
    Some(if near(pos.x, rect.left()) {
        BoxGrab::Left
    } else if near(pos.x, rect.right()) {
        BoxGrab::Right
    } else if near(pos.y, rect.top()) {
        BoxGrab::Top
    } else if near(pos.y, rect.bottom()) {
        BoxGrab::Bottom
    } else if rect.contains(pos) {
        BoxGrab::Body
    } else {
        return None;
    })
}

/// Shortest span a retime leaves (seconds), and the closest a retimed key comes to a neighbor.
const MIN_SPAN: f32 = 1e-3;

/// The retime a drag of `grab` by `delta` (`[time, value]` in drawn values) makes of the box `b`,
/// clamped so the span keeps its order and stays between its neighbors.
pub(crate) fn drag_retime(b: &SpanBox, grab: BoxGrab, delta: [f32; 2]) -> Retime {
    let lo = b.prev.map_or(0.0, |p| p + MIN_SPAN);
    let hi = b.next.map_or(f32::MAX, |n| n - MIN_SPAN);
    let (dt, dv) = (delta[0], delta[1]);
    let one = b.first == b.last;
    let (mut start, mut end) = (b.t0, b.t1);
    let mut to = [b.v0, b.v1];
    match grab {
        BoxGrab::Left if !one => start = (b.t0 + dt).clamp(lo.min(b.t1 - MIN_SPAN), b.t1 - MIN_SPAN),
        BoxGrab::Right if !one => end = (b.t1 + dt).clamp(b.t0 + MIN_SPAN, hi.max(b.t0 + MIN_SPAN)),
        BoxGrab::Bottom => to[0] = (b.v0 + dv).min(b.v1 - 1e-6),
        BoxGrab::Top => to[1] = (b.v1 + dv).max(b.v0 + 1e-6),
        _ => {
            let shift = dt.clamp(lo - b.t0, (hi - b.t1).max(lo - b.t0));
            start = b.t0 + shift;
            end = b.t1 + shift;
            to = [b.v0 + dv, b.v1 + dv];
        }
    }
    Retime {
        first: b.first,
        last: b.last,
        start,
        end,
        values: (to != [b.v0, b.v1]).then_some(([b.v0, b.v1], to)),
    }
}

/// Paints the retime box and its edge grips.
pub(crate) fn paint_box(painter: &egui::Painter, rect: egui::Rect, grip: f32, color: egui::Color32) {
    painter.rect_stroke(rect, 0.0, egui::Stroke::new(1.0, color), egui::StrokeKind::Middle);
    for at in [
        rect.left_center(),
        rect.right_center(),
        rect.center_top(),
        rect.center_bottom(),
    ] {
        painter.rect_filled(
            egui::Rect::from_center_size(at, egui::Vec2::splat(grip)),
            0.0,
            color,
        );
    }
}

/// Paints the ghost `points` (document values) through `map`, dashed, only where it is on
/// screen.
pub(crate) fn paint_ghost(
    painter: &egui::Painter,
    view: &View2d,
    points: &[[f32; 2]],
    map: Mapping,
    color: egui::Color32,
) {
    let rect = view.rect;
    let (left, right) = (
        view.to_value(rect.left_top()).x,
        view.to_value(rect.right_top()).x,
    );
    let lo = points.partition_point(|p| p[0] < left).saturating_sub(1);
    let hi = (points.partition_point(|p| p[0] <= right) + 1).min(points.len());
    let line: Vec<egui::Pos2> = points
        .get(lo..hi)
        .unwrap_or(&[])
        .iter()
        .map(|p| view.to_screen(egui::vec2(p[0], map.to_view(p[1]))))
        .collect();
    if line.len() > 1 {
        painter.extend(egui::Shape::dashed_line(
            &line,
            egui::Stroke::new(1.0, color),
            6.0,
            4.0,
        ));
    }
}

/// The parameters of the Clean up menu's tools (view state, kept per widget).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct CleanupParams {
    pub rate: f32,
    pub tolerance: f32,
    pub period: f32,
}

impl Default for CleanupParams {
    fn default() -> Self {
        Self {
            rate: DEFAULT_RATE,
            tolerance: DEFAULT_TOLERANCE,
            period: DEFAULT_PERIOD,
        }
    }
}

/// The readout a clean-up leaves: the tool and the key count before and after.
pub(crate) fn report_text(tool: CleanupTool, before: usize, after: usize) -> String {
    tr!(
        "ed-curve-views-report",
        "{ $tool }: { $before } → { $after } keys",
        tool = tool_label(tool),
        before = before,
        after = after
    )
}

fn tool_label(tool: CleanupTool) -> String {
    match tool {
        CleanupTool::Bake { .. } => tr!("ed-curve-views-bake", "Bake"),
        CleanupTool::Reduce { .. } => tr!("ed-curve-views-reduce", "Reduce keys"),
        CleanupTool::Smooth => tr!("ed-curve-views-smooth", "Smooth"),
        CleanupTool::FixFlips { .. } => tr!("ed-curve-views-fix-flips", "Fix rotation flips"),
        CleanupTool::RemoveRedundant => tr!("ed-curve-views-remove-redundant", "Remove redundant keys"),
    }
}

fn named(response: egui::Response, kind: egui::WidgetType, name: &str) -> egui::Response {
    crate::a11y_audit::name(response, kind, name)
}

/// A labeled number field with an accessible name; returns whether it changed and whether it is
/// being dragged.
fn field(
    ui: &mut egui::Ui,
    value: &mut f32,
    label: &str,
    speed: f64,
    range: std::ops::RangeInclusive<f32>,
) -> (bool, bool) {
    let before = *value;
    let response = ui.add(
        egui::DragValue::new(value)
            .speed(speed)
            .range(range)
            .prefix(format!("{label} ")),
    );
    let response = named(response, egui::WidgetType::DragValue, label);
    if !value.is_finite() {
        *value = before;
    }
    (*value != before, response.dragged())
}

/// The Clean up menu: the key range, the five tools and the numeric retime box, all in document
/// values (`source`). Returns the action and whether a retime field is being dragged.
pub(crate) fn cleanup_menu(
    ui: &mut egui::Ui,
    source: &dyn Source,
    span: &mut Option<(usize, usize)>,
    params: &mut CleanupParams,
    report: Option<&str>,
) -> (Option<Action>, bool) {
    let count = source.len();
    let mut action = None;
    match *span {
        Some((first, last)) => ui.label(tr!(
            "ed-curve-views-span",
            "Keys { $first }–{ $last } of { $count }",
            first = first + 1,
            last = last + 1,
            count = count
        )),
        None => ui.label(tr!(
            "ed-curve-views-span-all",
            "All { $count } keys (Shift+click keys to pick a range)",
            count = count
        )),
    };
    if count >= 2 {
        ui.horizontal(|ui| {
            let (mut first, mut last) =
                span.map_or((1.0, count as f32), |(a, b)| ((a + 1) as f32, (b + 1) as f32));
            let top = count as f32;
            let a = field(
                ui,
                &mut first,
                &tr!("ed-curve-views-first", "First key"),
                0.1,
                1.0..=top,
            );
            let b = field(
                ui,
                &mut last,
                &tr!("ed-curve-views-last", "Last key"),
                0.1,
                1.0..=top,
            );
            if a.0 || b.0 {
                let (f, l) = (
                    (first.round() as usize).saturating_sub(1),
                    (last.round() as usize).saturating_sub(1),
                );
                *span = Some((f.min(l), f.max(l)));
            }
        });
        ui.horizontal(|ui| {
            if ui
                .button(tr!("ed-curve-views-select-all", "Select all keys"))
                .clicked()
            {
                *span = Some((0, count - 1));
            }
            if ui
                .button(tr!("ed-curve-views-clear-range", "Clear key range"))
                .clicked()
            {
                *span = None;
            }
        });
    }
    ui.separator();
    let mut tool = None;
    ui.horizontal(|ui| {
        field(
            ui,
            &mut params.rate,
            &tr!("ed-curve-views-rate", "Keys per second"),
            0.5,
            1.0..=MAX_BAKE_RATE,
        );
        if ui
            .button(tool_label(CleanupTool::Bake { rate: params.rate }))
            .clicked()
        {
            tool = Some(CleanupTool::Bake { rate: params.rate });
        }
    });
    ui.horizontal(|ui| {
        field(
            ui,
            &mut params.tolerance,
            &tr!("ed-curve-views-tolerance", "Tolerance"),
            0.001,
            0.0..=f32::MAX,
        );
        if ui
            .button(tool_label(CleanupTool::Reduce {
                tolerance: params.tolerance,
            }))
            .clicked()
        {
            tool = Some(CleanupTool::Reduce {
                tolerance: params.tolerance,
            });
        }
    });
    if ui.button(tool_label(CleanupTool::Smooth)).clicked() {
        tool = Some(CleanupTool::Smooth);
    }
    ui.horizontal(|ui| {
        field(
            ui,
            &mut params.period,
            &tr!("ed-curve-views-period", "Period"),
            1.0,
            1e-3..=f32::MAX,
        );
        if ui
            .button(tool_label(CleanupTool::FixFlips {
                period: params.period,
            }))
            .clicked()
        {
            tool = Some(CleanupTool::FixFlips {
                period: params.period,
            });
        }
    });
    if ui.button(tool_label(CleanupTool::RemoveRedundant)).clicked() {
        tool = Some(CleanupTool::RemoveRedundant);
    }
    if let Some(tool) = tool {
        action = Some(Action::Cleanup { tool, span: *span });
    }
    if let Some(text) = report {
        ui.weak(text);
    }
    ui.separator();
    ui.label(tr!("ed-curve-views-retime-box", "Retime box"));
    let whole = (0, count.saturating_sub(1));
    let mut dragging = false;
    if let Some(b) = span_box(source, span.unwrap_or(whole)) {
        ui.horizontal(|ui| {
            let (mut start, mut end, mut low, mut high) = (b.t0, b.t1, b.v0, b.v1);
            let s = field(
                ui,
                &mut start,
                &tr!("ed-curve-views-start", "Start"),
                0.01,
                0.0..=f32::MAX,
            );
            let e = field(
                ui,
                &mut end,
                &tr!("ed-curve-views-end", "End"),
                0.01,
                0.0..=f32::MAX,
            );
            let l = field(
                ui,
                &mut low,
                &tr!("ed-curve-views-low", "Low"),
                0.01,
                f32::MIN..=f32::MAX,
            );
            let h = field(
                ui,
                &mut high,
                &tr!("ed-curve-views-high", "High"),
                0.01,
                f32::MIN..=f32::MAX,
            );
            dragging = s.1 || e.1 || l.1 || h.1;
            if s.0 || e.0 || l.0 || h.0 {
                let retime = Retime {
                    first: b.first,
                    last: b.last,
                    start,
                    end,
                    values: (low != b.v0 || high != b.v1).then_some(([b.v0, b.v1], [low, high])),
                };
                action = Some(Action::Retime(retime));
            }
        });
    }
    (action, dragging)
}

/// The View menu: the layout and the ghost.
pub(crate) fn view_menu(ui: &mut egui::Ui, display: &mut CurveDisplay) {
    for layout in CurveLayout::ALL {
        ui.radio_value(&mut display.layout, layout, layout.label());
    }
    ui.separator();
    let mut ghost = display.ghost;
    if ui
        .checkbox(
            &mut ghost,
            tr!("ed-curve-views-ghost", "Ghost of the curve before edits"),
        )
        .changed()
    {
        display.set_ghost(ghost);
    }
    if ui
        .add_enabled(
            display.ghost,
            egui::Button::new(tr!("ed-curve-views-reset-ghost", "Take a new ghost")),
        )
        .clicked()
    {
        display.reset_ghost();
    }
}

#[cfg(test)]
mod tests {
    use regia_animation::curve::{Curve, CurveKey, CurveKeyKind};

    use super::*;

    fn curve(points: &[(f32, f32)]) -> Curve {
        Curve::from(
            points
                .iter()
                .map(|&(t, v)| CurveKey::new(t, v, CurveKeyKind::Linear))
                .collect::<Vec<_>>(),
        )
    }

    #[test]
    fn curve_views_layouts_map_each_curve_into_its_own_range() {
        let a = curve(&[(0.0, -10.0), (1.0, 10.0)]);
        let b = curve(&[(0.0, 100.0), (1.0, 300.0)]);
        let bounds = [Source::bounds(&a), Source::bounds(&b)];
        assert_eq!(
            mappings(CurveLayout::Overlay, &bounds),
            vec![Mapping::IDENTITY; 2]
        );
        let n = mappings(CurveLayout::Normalized, &bounds);
        assert_eq!(n[0].to_view(-10.0), 0.0);
        assert_eq!(n[0].to_view(10.0), 1.0);
        assert_eq!(n[1].to_view(300.0), 1.0);
        let s = mappings(CurveLayout::Stacked, &bounds);
        assert_eq!(s[0].to_view(10.0), 1.0);
        assert_eq!(s[1].to_view(100.0), STACK_PITCH);
        // A drawn value maps back to the document value.
        let m = Mapped { inner: &b, map: s[1] };
        assert_eq!(m.bounds(), [0.0, STACK_PITCH, 1.0, STACK_PITCH + 1.0]);
        let edit = Action::Edit(KeyEdit::Move {
            index: 1,
            time: 1.0,
            value: STACK_PITCH + 0.5,
        });
        let Action::Edit(KeyEdit::Move { value, .. }) = action_to_doc(edit, s[1]) else {
            panic!("a move stays a move");
        };
        assert!((value - 200.0).abs() < 1e-3);
    }

    #[test]
    fn curve_views_ghost_keeps_the_curve_before_edits() {
        let owner = egui::Id::new("ghost-test");
        let mut display = CurveDisplay::default();
        let mut c = curve(&[(0.0, 0.0), (1.0, 1.0)]);
        assert!(display.ghost_points(owner, &c).is_none());
        display.set_ghost(true);
        let before = display
            .ghost_points(owner, &c)
            .map(<[_]>::to_vec)
            .unwrap_or_default();
        assert!(before.len() > GHOST_SAMPLES);
        c.keys[1].value = 5.0;
        // The ghost stays the curve it was taken from until it is reset.
        assert_eq!(
            display.ghost_points(owner, &c).map(<[_]>::to_vec),
            Some(before.clone())
        );
        display.reset_ghost();
        let after = display
            .ghost_points(owner, &c)
            .map(<[_]>::to_vec)
            .unwrap_or_default();
        assert_eq!(after.last(), Some(&[1.0, 5.0]));
        // Another widget's curve takes its own ghost.
        assert_ne!(
            display
                .ghost_points(egui::Id::new("other"), &curve(&[(0.0, 2.0), (1.0, 2.0)]))
                .map(<[_]>::to_vec),
            Some(after)
        );
    }

    #[test]
    fn curve_views_retime_box_drags_stay_between_neighbors() {
        let c = curve(&[(0.0, 0.0), (1.0, 1.0), (2.0, 3.0), (4.0, 0.0)]);
        let b = span_box(&c, (1, 2)).expect("two selected keys span a box");
        assert_eq!((b.t0, b.t1, b.v0, b.v1), (1.0, 2.0, 1.0, 3.0));
        let r = drag_retime(&b, BoxGrab::Right, [0.5, 0.0]);
        assert_eq!((r.start, r.end, r.values), (1.0, 2.5, None));
        // The right edge stops short of the next key.
        let r = drag_retime(&b, BoxGrab::Right, [9.0, 0.0]);
        assert!(r.end < 4.0 && r.end > 3.99);
        // The left edge stops short of the previous key.
        let r = drag_retime(&b, BoxGrab::Left, [-5.0, 0.0]);
        assert!(r.start > 0.0 && r.start < 0.01);
        let r = drag_retime(&b, BoxGrab::Top, [0.0, 1.0]);
        assert_eq!(r.values, Some(([1.0, 3.0], [1.0, 4.0])));
        let r = drag_retime(&b, BoxGrab::Body, [0.25, -1.0]);
        assert_eq!(
            (r.start, r.end, r.values),
            (1.25, 2.25, Some(([1.0, 3.0], [0.0, 2.0])))
        );
        let rect = egui::Rect::from_min_max(egui::pos2(10.0, 10.0), egui::pos2(110.0, 60.0));
        assert_eq!(grab_at(rect, egui::pos2(11.0, 30.0), 4.0), Some(BoxGrab::Left));
        assert_eq!(grab_at(rect, egui::pos2(60.0, 58.0), 4.0), Some(BoxGrab::Bottom));
        assert_eq!(grab_at(rect, egui::pos2(60.0, 30.0), 4.0), Some(BoxGrab::Body));
        assert_eq!(grab_at(rect, egui::pos2(200.0, 30.0), 4.0), None);
    }
}
