// SPDX-License-Identifier: MPL-2.0
//! Live connect feedback and pin modifiers shared by every node-graph canvas (LOG-08, LOG-09).
//!
//! While a wire is dragged out of a pin, every pin it could land on gets a ring in the theme's
//! signal color, and a pin under the pointer that would refuse it gets an error ring with the
//! reason (wrong direction, same node, type mismatch, cycle, busy pin, read-only graph) next to
//! the pointer, before the button is released. The host decides each pair through its own model
//! (a trial edit on a copy); this module only reads the pointer, caches the verdicts for one drag
//! and paints.
//!
//! The same pointer read carries the two pin modifiers: Alt + click on a pin breaks every wire on
//! it ([`ConnectFeedback::take_break`]), and a Command drag out of a wired pin picks its wires up
//! to move them ([`ConnectFeedback::take_yank_release`] reports the pick-up when the button is
//! released, so the host can fold the removal of the old wires into the same undo step as the new
//! connection, or remove them alone when the wire is dropped on empty canvas).
//!
//! egui-snarl 0.12 keeps its drag state private, so the drag is read from the pointer: a primary
//! press that started on a recorded pin and has become a drag. Pins are recorded in graph space
//! ([`super::overlay::RecordedPin`]) and mapped to the screen with the canvas transform.

use egui::emath::TSTransform;
use egui::{Pos2, Stroke};
use egui_snarl::{InPinId, NodeId, OutPinId};

use super::overlay::{PinKey, PinMap};

/// How near (screen points) the pointer must be to a pin's center to be on it.
pub const PIN_HIT: f32 = 9.0;

/// The most pins judged for one drag; a larger canvas judges the pins nearest the press first.
pub const MAX_TARGETS: usize = 512;

/// Ring radius (screen points at zoom 1) drawn around a judged pin.
pub const RING_RADIUS: f32 = 8.0;

/// A drag from an output to an output, or from an input to an input.
pub const WRONG_DIRECTION: &str = "wrong_direction";
/// Both ends on the same node.
pub const SAME_NODE: &str = "same_node";
/// The value the output carries does not fit the input.
pub const TYPE_MISMATCH: &str = "type_mismatch";
/// The wire would close a loop.
pub const CYCLE: &str = "cycle";
/// The pin takes one wire and keeping the existing one is required.
pub const PIN_BUSY: &str = "pin_busy";
/// The graph cannot be edited (an instance view, a read-only file).
pub const READ_ONLY: &str = "read_only";

/// Every reason code a [`Refusal`] carries.
pub const REASONS: [&str; 6] = [
    WRONG_DIRECTION,
    SAME_NODE,
    TYPE_MISMATCH,
    CYCLE,
    PIN_BUSY,
    READ_ONLY,
];

/// Why a wire may not land on a pin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    /// One of [`REASONS`].
    pub reason: &'static str,
    /// The host's message (what the model said).
    pub message: String,
}

impl Refusal {
    /// A refusal for `reason` with `message`.
    #[must_use]
    pub fn new(reason: &'static str, message: impl Into<String>) -> Self {
        Self {
            reason,
            message: message.into(),
        }
    }
}

/// Whether a wire may land: `Ok(())`, or why not.
pub type Verdict = Result<(), Refusal>;

/// The heading a refusal reason is shown under.
#[must_use]
pub fn reason_heading(reason: &str) -> String {
    match reason {
        WRONG_DIRECTION => tr!(
            "ed-graph-kit-connect-wrong-direction",
            "Wrong direction: connect an output to an input"
        ),
        SAME_NODE => tr!(
            "ed-graph-kit-connect-same-node",
            "A node cannot connect to itself"
        ),
        TYPE_MISMATCH => tr!("ed-graph-kit-connect-type-mismatch", "Type mismatch"),
        CYCLE => tr!("ed-graph-kit-connect-cycle", "This wire would make a cycle"),
        PIN_BUSY => tr!("ed-graph-kit-connect-pin-busy", "This pin already has a wire"),
        READ_ONLY => tr!("ed-graph-kit-connect-read-only", "This graph is read-only"),
        _ => tr!("ed-graph-kit-connect-refused", "This wire cannot connect here"),
    }
}

/// The snarl node a pin belongs to.
#[must_use]
pub fn node_of(key: PinKey) -> NodeId {
    match key {
        PinKey::In(id) => id.node,
        PinKey::Out(id) => id.node,
    }
}

/// Judges a wire dragged from `source` landing on `target`: the direction and same-node checks
/// every graph shares, then the host's `verdict` for an output-input pair.
pub fn judge(
    source: PinKey,
    target: PinKey,
    verdict: &mut impl FnMut(OutPinId, InPinId) -> Verdict,
) -> Verdict {
    let (out, inp) = match (source, target) {
        (PinKey::Out(out), PinKey::In(inp)) | (PinKey::In(inp), PinKey::Out(out)) => (out, inp),
        _ => {
            return Err(Refusal::new(
                WRONG_DIRECTION,
                tr!(
                    "ed-graph-kit-connect-wrong-direction-detail",
                    "Both ends are the same kind of pin."
                ),
            ));
        }
    };
    if out.node == inp.node {
        return Err(Refusal::new(
            SAME_NODE,
            tr!(
                "ed-graph-kit-connect-same-node-detail",
                "Wire an output to an input of another node."
            ),
        ));
    }
    verdict(out, inp)
}

/// The pointer state a canvas pass reads once (plain data so tests can build it).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PointerRead {
    /// Where the primary button went down (screen), while it is down or on the release frame.
    pub origin: Option<Pos2>,
    /// The pointer (screen).
    pub pointer: Option<Pos2>,
    /// The primary button is down and the press has become a drag.
    pub dragging: bool,
    /// The primary button was released this frame.
    pub released: bool,
    /// The primary button clicked (pressed and released without a drag) this frame.
    pub clicked: bool,
    /// Command (Ctrl, or Cmd on macOS) is held.
    pub command: bool,
    /// Alt (Option on macOS) is held.
    pub alt: bool,
    /// The frame number: a click is acted on once per frame even when egui runs the pass twice.
    pub frame: u64,
}

impl PointerRead {
    /// Reads the pointer from `ctx`.
    #[must_use]
    pub fn read(ctx: &egui::Context) -> Self {
        let frame = ctx.cumulative_frame_nr();
        ctx.input(|i| {
            let p = &i.pointer;
            Self {
                origin: p.press_origin(),
                pointer: p.latest_pos(),
                dragging: p.primary_down() && p.is_decidedly_dragging(),
                released: p.primary_released(),
                clicked: p.primary_clicked(),
                command: i.modifiers.command,
                alt: i.modifiers.alt,
                frame,
            }
        })
    }
}

/// The recorded pins of `map` as `(pin, graph-space center)`, inputs then outputs, each in a
/// stable order.
#[must_use]
pub fn pins_of(map: &PinMap) -> Vec<(PinKey, Pos2)> {
    map.pins()
}

/// The pin nearest `screen` within [`PIN_HIT`] (scaled with the zoom, never below the bare hit).
#[must_use]
pub fn pin_at(pins: &[(PinKey, Pos2)], to_global: TSTransform, screen: Pos2) -> Option<PinKey> {
    let reach = PIN_HIT * to_global.scaling.max(1.0);
    pins.iter()
        .map(|(key, at)| (*key, (to_global * *at).distance(screen)))
        .filter(|(_, d)| *d <= reach)
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(key, _)| key)
}

/// Wires picked up by a Command drag out of a wired pin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Yank {
    /// The pin the drag started on.
    pub pin: PinKey,
    /// The pins at the other end of its wires (the dragged wires now start there).
    pub remotes: Vec<PinKey>,
}

impl Yank {
    /// The picked-up wires as `(output, input)` pairs.
    #[must_use]
    pub fn wires(&self) -> Vec<(OutPinId, InPinId)> {
        self.remotes
            .iter()
            .filter_map(|remote| match (self.pin, *remote) {
                (PinKey::In(inp), PinKey::Out(out)) | (PinKey::Out(out), PinKey::In(inp)) => Some((out, inp)),
                _ => None,
            })
            .collect()
    }
}

/// One canvas's connect feedback: the current drag's sources and the verdict for each pin,
/// computed once per drag and graph revision.
#[derive(Clone, Debug, Default)]
pub struct ConnectFeedback {
    /// The revision and sources the verdicts were computed for.
    key: Option<(u64, Vec<PinKey>)>,
    /// The judged pins and their verdicts (at most [`MAX_TARGETS`]).
    verdicts: Vec<(PinKey, Verdict)>,
    /// The pin under the pointer while dragging, with its verdict.
    hovered: Option<(PinKey, Verdict)>,
    /// The wires a Command drag picked up, until the release.
    yank: Option<Yank>,
    /// The frame the last Alt + click break was reported in.
    broke_at: Option<u64>,
    /// The frame the last yank release was reported in.
    released_at: Option<u64>,
}

impl ConnectFeedback {
    /// Updates the feedback for this pass. `pins` are the canvas's recorded pins (graph space),
    /// `remotes` the pins wired to a pin (for a Command pick-up) and `verdict` the host's decision
    /// for an output-input pair. Verdicts are recomputed only when the drag's sources or the
    /// graph `revision` change.
    pub fn update(
        &mut self,
        read: &PointerRead,
        to_global: TSTransform,
        revision: u64,
        pins: &[(PinKey, Pos2)],
        remotes: impl Fn(PinKey) -> Vec<PinKey>,
        mut verdict: impl FnMut(OutPinId, InPinId) -> Verdict,
    ) {
        let _span = tracing::trace_span!("graph.connect_feedback").entered();
        let pressed = read.origin.and_then(|origin| pin_at(pins, to_global, origin));
        if read.dragging
            && let Some(pin) = pressed
        {
            if read.command && self.yank.as_ref().is_none_or(|y| y.pin != pin) {
                let wired = remotes(pin);
                self.yank = (!wired.is_empty()).then_some(Yank { pin, remotes: wired });
            }
        } else if !read.released {
            self.yank = None;
        }
        let sources: Vec<PinKey> = match (&self.yank, pressed) {
            _ if !read.dragging => Vec::new(),
            (Some(yank), _) => yank.remotes.clone(),
            (None, Some(_)) if read.command => Vec::new(),
            (None, Some(pin)) => vec![pin],
            (None, None) => Vec::new(),
        };
        if sources.is_empty() {
            self.key = None;
            self.verdicts.clear();
            self.hovered = None;
            return;
        }
        let key = (revision, sources);
        if self.key.as_ref() != Some(&key) {
            self.verdicts = judge_all(&key.1, pins, to_global, read.origin, &mut verdict);
            self.key = Some(key);
        }
        self.hovered = read
            .pointer
            .and_then(|at| pin_at(pins, to_global, at))
            .and_then(|pin| self.verdict(pin).map(|v| (pin, v.clone())));
    }

    /// Whether a wire is being dragged with feedback.
    #[must_use]
    pub fn active(&self) -> bool {
        self.key.is_some()
    }

    /// The verdict for a wire landing on `pin` in the current drag.
    #[must_use]
    pub fn verdict(&self, pin: PinKey) -> Option<&Verdict> {
        self.verdicts.iter().find(|(key, _)| *key == pin).map(|(_, v)| v)
    }

    /// The pins the current drag may land on.
    pub fn allowed(&self) -> impl Iterator<Item = PinKey> + '_ {
        self.verdicts
            .iter()
            .filter(|(_, v)| v.is_ok())
            .map(|(key, _)| *key)
    }

    /// The pin under the pointer while dragging, and its verdict.
    #[must_use]
    pub fn hovered(&self) -> Option<(PinKey, &Verdict)> {
        self.hovered.as_ref().map(|(key, v)| (*key, v))
    }

    /// The wires a Command drag has picked up (while the drag lasts).
    #[must_use]
    pub fn yank(&self) -> Option<&Yank> {
        self.yank.as_ref()
    }

    /// The pin clicked with Alt held this frame, once per frame: the host breaks every wire on
    /// it.
    pub fn take_break(
        &mut self,
        read: &PointerRead,
        to_global: TSTransform,
        pins: &[(PinKey, Pos2)],
    ) -> Option<PinKey> {
        if !(read.clicked && read.alt) || self.broke_at == Some(read.frame) {
            return None;
        }
        let pin = pin_at(pins, to_global, read.pointer?)?;
        self.broke_at = Some(read.frame);
        Some(pin)
    }

    /// The picked-up wires when the button is released this frame, once per frame, with the pin
    /// the release landed on (if any). The host removes the old wires, in the same undo step as
    /// the connection the canvas makes on a pin.
    pub fn take_yank_release(
        &mut self,
        read: &PointerRead,
        to_global: TSTransform,
        pins: &[(PinKey, Pos2)],
    ) -> Option<(Yank, Option<PinKey>)> {
        if !read.released || self.released_at == Some(read.frame) {
            return None;
        }
        let yank = self.yank.take()?;
        self.released_at = Some(read.frame);
        let landed = read.pointer.and_then(|at| pin_at(pins, to_global, at));
        Some((yank, landed))
    }

    /// Paints the rings and, over a refusing pin, the reason by the pointer.
    pub fn paint(&self, ctx: &egui::Context, to_global: TSTransform, pins: &[(PinKey, Pos2)]) {
        if !self.active() {
            return;
        }
        let tokens = crate::theme::ui_tokens(ctx);
        let painter = ctx.layer_painter(egui::LayerId::new(
            egui::Order::Foreground,
            egui::Id::new("graph-connect-feedback"),
        ));
        let radius = RING_RADIUS * to_global.scaling.max(0.5);
        let center = |pin: PinKey| {
            pins.iter()
                .find(|(key, _)| *key == pin)
                .map(|(_, at)| to_global * *at)
        };
        for pin in self.allowed() {
            if let Some(at) = center(pin) {
                painter.circle_stroke(at, radius, Stroke::new(2.0, tokens.signal));
            }
        }
        let Some((pin, Err(refusal))) = self.hovered() else {
            return;
        };
        if let Some(at) = center(pin) {
            painter.circle_stroke(at, radius * 1.2, Stroke::new(2.5, tokens.error));
        }
        let Some(pointer) = ctx.pointer_latest_pos() else {
            return;
        };
        let heading = reason_heading(refusal.reason);
        egui::Area::new(egui::Id::new("graph-connect-feedback-reason"))
            .order(egui::Order::Tooltip)
            .fixed_pos(pointer + egui::vec2(14.0, 14.0))
            .interactable(false)
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.label(egui::RichText::new(&heading).color(tokens.error).strong());
                    if !refusal.message.is_empty() {
                        ui.label(refusal.message.as_str());
                    }
                });
            });
    }
}

/// Judges `sources` against up to [`MAX_TARGETS`] pins, the pins nearest the press first. A pin
/// is allowed when every source may land on it; otherwise it keeps the first refusal.
fn judge_all(
    sources: &[PinKey],
    pins: &[(PinKey, Pos2)],
    to_global: TSTransform,
    origin: Option<Pos2>,
    verdict: &mut impl FnMut(OutPinId, InPinId) -> Verdict,
) -> Vec<(PinKey, Verdict)> {
    let mut order: Vec<&(PinKey, Pos2)> = pins.iter().filter(|(key, _)| !sources.contains(key)).collect();
    if order.len() > MAX_TARGETS
        && let Some(origin) = origin
    {
        order.sort_by(|a, b| {
            (to_global * a.1)
                .distance_sq(origin)
                .total_cmp(&(to_global * b.1).distance_sq(origin))
        });
    }
    order
        .into_iter()
        .take(MAX_TARGETS)
        .map(|(target, _)| {
            let v = sources
                .iter()
                .map(|source| judge(*source, *target, verdict))
                .find(Result::is_err)
                .unwrap_or(Ok(()));
            (*target, v)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inp(node: usize) -> PinKey {
        PinKey::In(InPinId {
            node: NodeId(node),
            input: 0,
        })
    }

    fn out(node: usize) -> PinKey {
        PinKey::Out(OutPinId {
            node: NodeId(node),
            output: 0,
        })
    }

    /// Node 0's out pin at (100, 0); node 1's in pin at (0, 0); node 2's in pin at (0, 50); node
    /// 0's in pin at (90, 0).
    fn pins() -> Vec<(PinKey, Pos2)> {
        vec![
            (out(0), Pos2::new(100.0, 0.0)),
            (inp(1), Pos2::new(0.0, 0.0)),
            (inp(2), Pos2::new(0.0, 50.0)),
            (inp(0), Pos2::new(80.0, 0.0)),
            (out(1), Pos2::new(20.0, 0.0)),
        ]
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

    /// Node 2 takes no wire from node 0 (a cycle in this toy model).
    fn toy(out: OutPinId, inp: InPinId) -> Verdict {
        if out.node == NodeId(0) && inp.node == NodeId(2) {
            Err(Refusal::new(CYCLE, "loop"))
        } else {
            Ok(())
        }
    }

    #[test]
    fn log08_drag_lights_valid_pins_and_names_the_refusal() {
        let mut fb = ConnectFeedback::default();
        let read = drag(Pos2::new(100.0, 0.0), Pos2::new(1.0, 50.0));
        fb.update(&read, TSTransform::IDENTITY, 3, &pins(), |_| Vec::new(), toy);
        assert!(fb.active());
        let allowed: Vec<PinKey> = fb.allowed().collect();
        assert_eq!(allowed, vec![inp(1)], "only node 1's input may take the wire");
        assert_eq!(
            fb.verdict(inp(2))
                .and_then(|v| v.as_ref().err())
                .map(|r| r.reason),
            Some(CYCLE)
        );
        assert_eq!(
            fb.verdict(inp(0))
                .and_then(|v| v.as_ref().err())
                .map(|r| r.reason),
            Some(SAME_NODE)
        );
        assert_eq!(
            fb.verdict(out(1))
                .and_then(|v| v.as_ref().err())
                .map(|r| r.reason),
            Some(WRONG_DIRECTION)
        );
        let (pin, verdict) = fb.hovered().expect("pointer is over node 2's input");
        assert_eq!(pin, inp(2));
        assert_eq!(verdict.as_ref().err().map(|r| r.reason), Some(CYCLE));
    }

    #[test]
    fn log08_verdicts_are_computed_once_per_drag_and_revision() {
        let mut fb = ConnectFeedback::default();
        let calls = std::cell::Cell::new(0);
        let count = |o: OutPinId, i: InPinId| {
            calls.set(calls.get() + 1);
            toy(o, i)
        };
        for x in [0.0, 1.0, 2.0] {
            let read = drag(Pos2::new(100.0, 0.0), Pos2::new(x, 0.0));
            fb.update(&read, TSTransform::IDENTITY, 7, &pins(), |_| Vec::new(), count);
        }
        assert_eq!(
            calls.get(),
            2,
            "two output-input pairs judged once for the whole drag"
        );
        let read = drag(Pos2::new(100.0, 0.0), Pos2::new(0.0, 0.0));
        fb.update(&read, TSTransform::IDENTITY, 8, &pins(), |_| Vec::new(), count);
        assert_eq!(calls.get(), 4, "a new revision judges again");
    }

    #[test]
    fn log08_no_feedback_without_a_drag_from_a_pin() {
        let mut fb = ConnectFeedback::default();
        let away = drag(Pos2::new(500.0, 500.0), Pos2::new(0.0, 0.0));
        fb.update(&away, TSTransform::IDENTITY, 1, &pins(), |_| Vec::new(), toy);
        assert!(!fb.active(), "a drag from empty canvas is not a wire");
        let idle = PointerRead {
            pointer: Some(Pos2::new(0.0, 0.0)),
            ..PointerRead::default()
        };
        fb.update(&idle, TSTransform::IDENTITY, 1, &pins(), |_| Vec::new(), toy);
        assert!(!fb.active());
        assert!(fb.hovered().is_none());
    }

    #[test]
    fn log08_pin_hit_follows_the_zoom() {
        let zoomed = TSTransform::new(egui::vec2(10.0, 0.0), 2.0);
        // Node 1's in pin (0, 0) is at (10, 0) on screen; reach is PIN_HIT * 2 = 18.
        assert_eq!(pin_at(&pins(), zoomed, Pos2::new(10.0, -15.0)), Some(inp(1)));
        assert_eq!(pin_at(&pins(), zoomed, Pos2::new(10.0, -20.0)), None);
        // At 1x zoom (reach 9), the same 15-point offset misses every pin.
        let unzoomed = TSTransform::new(egui::vec2(10.0, 0.0), 1.0);
        assert_eq!(pin_at(&pins(), unzoomed, Pos2::new(10.0, -15.0)), None);
    }

    #[test]
    fn log08_every_reason_has_a_heading() {
        for reason in REASONS {
            assert!(!reason_heading(reason).is_empty());
            assert!(reason.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'));
        }
    }

    #[test]
    fn log09_alt_click_breaks_the_clicked_pin_once_per_frame() {
        let mut fb = ConnectFeedback::default();
        let click = PointerRead {
            pointer: Some(Pos2::new(1.0, 1.0)),
            clicked: true,
            alt: true,
            frame: 4,
            ..PointerRead::default()
        };
        assert_eq!(
            fb.take_break(&click, TSTransform::IDENTITY, &pins()),
            Some(inp(1))
        );
        assert_eq!(
            fb.take_break(&click, TSTransform::IDENTITY, &pins()),
            None,
            "second pass of the frame"
        );
        let plain = PointerRead {
            alt: false,
            frame: 5,
            ..click
        };
        assert_eq!(
            fb.take_break(&plain, TSTransform::IDENTITY, &pins()),
            None,
            "no Alt, no break"
        );
    }

    #[test]
    fn log09_command_drag_picks_up_the_wire_and_reports_the_release() {
        let mut fb = ConnectFeedback::default();
        let remotes = |pin: PinKey| if pin == inp(2) { vec![out(1)] } else { Vec::new() };
        let mut read = drag(Pos2::new(0.0, 50.0), Pos2::new(0.0, 20.0));
        read.command = true;
        fb.update(&read, TSTransform::IDENTITY, 1, &pins(), remotes, toy);
        let yank = fb.yank().cloned().expect("the wire into node 2 is picked up");
        assert_eq!(
            yank.wires(),
            vec![(
                OutPinId {
                    node: NodeId(1),
                    output: 0
                },
                InPinId {
                    node: NodeId(2),
                    input: 0
                }
            )]
        );
        // The dragged wire now starts at node 1's output: node 0's input may take it.
        assert!(fb.allowed().any(|p| p == inp(0)));
        assert_eq!(
            fb.verdict(inp(1))
                .and_then(|v| v.as_ref().err())
                .map(|r| r.reason),
            Some(SAME_NODE)
        );
        let release = PointerRead {
            origin: Some(Pos2::new(0.0, 50.0)),
            pointer: Some(Pos2::new(80.0, 1.0)),
            released: true,
            command: true,
            frame: 2,
            ..PointerRead::default()
        };
        fb.update(&release, TSTransform::IDENTITY, 1, &pins(), remotes, toy);
        let (got, landed) = fb
            .take_yank_release(&release, TSTransform::IDENTITY, &pins())
            .expect("the release reports the pick-up");
        assert_eq!(got, yank);
        assert_eq!(landed, Some(inp(0)));
        assert!(
            fb.take_yank_release(&release, TSTransform::IDENTITY, &pins())
                .is_none()
        );
    }

    #[test]
    fn log09_command_drag_from_an_unwired_pin_is_not_a_wire() {
        let mut fb = ConnectFeedback::default();
        let mut read = drag(Pos2::new(0.0, 0.0), Pos2::new(50.0, 0.0));
        read.command = true;
        fb.update(&read, TSTransform::IDENTITY, 1, &pins(), |_| Vec::new(), toy);
        assert!(fb.yank().is_none());
        assert!(!fb.active());
    }
}
