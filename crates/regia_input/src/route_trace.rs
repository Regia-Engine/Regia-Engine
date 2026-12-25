// SPDX-License-Identifier: MPL-2.0
//! Session ring of input routing records (spec 11 § 11, ADR-16405).
//!
//! The ring is off until a caller enables it. While it is off, action evaluation takes one
//! `enabled()` branch and does not scan devices, and the record buffer stays empty. While it is
//! on, the same evaluation that writes [`crate::Actions`] appends one record per press, release
//! or stick-axis threshold crossing for player 0. UI layer and focus hops are filled later by
//! `regia_ui`; this crate does not depend on it.

use std::collections::{BTreeSet, HashSet};

use regia_app::prelude::bevy_ecs::system::SystemParam;
use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_platform::{GamepadAxis, GamepadButton, MouseButton, TouchPhase};

use crate::actions::{ActionPhase, DeviceAssignment};
use crate::config::{DeviceClass, InputConfig, InputContext, InputSource};
use crate::device::{Keyboard, Mouse};
use crate::gamepad::{BUTTON_THRESHOLD, Gamepads};
use crate::injection::InputInjection;
use crate::pointer_claims::{PointerClaims, mouse_button_name};
use crate::touch::Touches;
use crate::ui_routing::UiPointerGate;

/// Default number of frames a record is kept.
pub const DEFAULT_WINDOW: u64 = 600;
/// Largest window `input.route_trace` accepts.
pub const MAX_WINDOW: u64 = 3_600;
/// Default and maximum number of records one query returns.
pub const DEFAULT_QUERY_LIMIT: usize = 200;
/// Largest `limit` `input.route_query` accepts. Same as [`DEFAULT_QUERY_LIMIT`].
pub const MAX_QUERY_LIMIT: usize = 200;
/// Hard cap on stored records, independent of the frame window.
pub const MAX_RECORDS: usize = 8_192;
/// Default look-back for `input.route_why`.
pub const DEFAULT_WHY_FRAMES: u64 = 120;

/// A device the trace records. Injection is recorded whenever the trace is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TraceDevice {
    /// Physical keyboard.
    Keyboard,
    /// Gamepad buttons and stick axes.
    Gamepad,
    /// Mouse buttons.
    Pointer,
    /// Touches.
    Touch,
}

impl TraceDevice {
    /// The protocol name (`keyboard`, `gamepad`, `pointer`, `touch`).
    pub fn name(self) -> &'static str {
        match self {
            Self::Keyboard => "keyboard",
            Self::Gamepad => "gamepad",
            Self::Pointer => "pointer",
            Self::Touch => "touch",
        }
    }

    /// Parses a protocol name.
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "keyboard" => Some(Self::Keyboard),
            "gamepad" => Some(Self::Gamepad),
            "pointer" => Some(Self::Pointer),
            "touch" => Some(Self::Touch),
            _ => None,
        }
    }
}

/// One hop on an edge's route.
#[derive(Debug, Clone, PartialEq)]
pub struct RouteHop {
    /// `pointer_gate`, `ui_layer`, `ui_focus`, `context` or `action`.
    pub stage: String,
    /// Context name, layer name, widget label, action name, or empty for the pointer gate.
    pub name: String,
    /// What this stage did (`passed`, `consumed`, `matched`, `unbound`,
    /// `blocked_by_consume_lower`, `not_reached`, or an action phase).
    pub result: String,
    /// Context priority. Absent for every other stage.
    pub priority: Option<i32>,
    /// Input-layer mode (`game_only`, `ui_only`, `ui_and_game`). Set on `ui_layer` only.
    pub mode: Option<String>,
    /// Focused widget id (`Entity::to_bits`). Set on `ui_focus` when something is focused.
    pub widget: Option<u64>,
}

/// The stage that stopped the edge, when one did.
#[derive(Debug, Clone, PartialEq)]
pub struct RouteConsumer {
    /// `pointer_gate`, `context` or `ui_focus`.
    pub stage: String,
    /// Context name, widget label, or empty for the pointer gate.
    pub name: String,
    /// Widget id when the consumer is focus.
    pub widget: Option<u64>,
}

/// One recorded edge.
#[derive(Debug, Clone, PartialEq)]
pub struct RouteRecord {
    /// `Time::frame_count` of the evaluation that wrote the record.
    pub frame: u64,
    /// Which evaluation of that frame (0 on the first). Fixed steps and the zero-delta fallback
    /// do not both run on the same frame.
    pub step: u32,
    /// `keyboard`, `gamepad`, `pointer`, `touch` or `inject`.
    pub device: String,
    /// Physical source: a key name, `mouse:<button>`, `pad<id>:<control>`, `touch:<id>` or
    /// `inject:<action>`.
    pub physical: String,
    /// `pressed` or `released`.
    pub edge: String,
    /// Hops in evaluation order.
    pub route: Vec<RouteHop>,
    /// The action the edge produced, when a context matched or the edge is an injection.
    pub action: Option<String>,
    /// The stage that stopped the edge. None when the edge reached no binding and nothing else
    /// took it.
    pub consumer: Option<RouteConsumer>,
}

/// What a UI annotation pass knows about the current frame.
///
/// `regia_ui` fills this after focus navigation and passes it to [`RouteTrace::annotate_ui`].
#[derive(Debug, Clone, PartialEq)]
pub struct UiFrameNote {
    /// Top input layer's accessible label, or `layer` when the stack is empty or unlabeled.
    pub layer_name: String,
    /// Top layer mode: `game_only`, `ui_only` or `ui_and_game`.
    pub mode: String,
    /// Focused widget's accessible label, or `widget` when nothing is focused or it has no label.
    pub focus_name: String,
    /// Focused widget id, when something is focused.
    pub widget: Option<u64>,
    /// Physical names the focus pass took this frame.
    pub focus_physicals: Vec<String>,
}

/// A filter over stored records. A limit above [`MAX_QUERY_LIMIT`] is clamped by [`RouteTrace::query`].
#[derive(Debug, Clone, PartialEq)]
pub struct RouteQuery {
    /// Inclusive first frame. Absent means no lower bound.
    pub since_frame: Option<u64>,
    /// Inclusive last frame. Absent means no upper bound.
    pub until_frame: Option<u64>,
    /// Keep records whose action is this name, whose physical is bound to it, or whose physical
    /// is `inject:<action>`.
    pub action: Option<String>,
    /// Keep records with this physical name.
    pub physical: Option<String>,
    /// Most recent records to return, after the other filters.
    pub limit: usize,
}

/// Devices the trace records. Injection is separate and always on.
#[derive(Debug, Clone, Copy)]
struct DeviceFilter {
    keyboard: bool,
    gamepad: bool,
    pointer: bool,
    touch: bool,
}

impl DeviceFilter {
    fn all() -> Self {
        Self {
            keyboard: true,
            gamepad: true,
            pointer: true,
            touch: true,
        }
    }

    fn from_devices(devices: &[TraceDevice]) -> Self {
        let mut filter = Self {
            keyboard: false,
            gamepad: false,
            pointer: false,
            touch: false,
        };
        for device in devices {
            match device {
                TraceDevice::Keyboard => filter.keyboard = true,
                TraceDevice::Gamepad => filter.gamepad = true,
                TraceDevice::Pointer => filter.pointer = true,
                TraceDevice::Touch => filter.touch = true,
            }
        }
        filter
    }

    fn names(self) -> Vec<&'static str> {
        let mut names = Vec::new();
        if self.keyboard {
            names.push(TraceDevice::Keyboard.name());
        }
        if self.gamepad {
            names.push(TraceDevice::Gamepad.name());
        }
        if self.pointer {
            names.push(TraceDevice::Pointer.name());
        }
        if self.touch {
            names.push(TraceDevice::Touch.name());
        }
        names
    }
}

/// What kind of physical an in-progress edge is. Used to match bindings without reparsing.
#[derive(Debug, Clone)]
enum EdgeKind {
    Key(String),
    Mouse(MouseButton),
    PadButton {
        id: u64,
        button: GamepadButton,
    },
    PadAxis {
        id: u64,
        axis: GamepadAxis,
    },
    Touch(u64),
    /// The action name lives on the edge's physical (`inject:<action>`), not here.
    Inject,
}

/// One edge collected before context hops are known.
struct PendingEdge {
    device_ord: u8,
    device: &'static str,
    physical: String,
    edge: &'static str,
    kind: EdgeKind,
    /// Claims masked this mouse button, so no context evaluates it.
    claimed: bool,
    hops: Vec<RouteHop>,
    matched_action: Option<String>,
    consumer: Option<RouteConsumer>,
}

/// Edges of one evaluation, owned so the trace borrow ends before context sampling continues.
pub(crate) struct TracePass {
    edges: Vec<PendingEdge>,
    step: u32,
}

/// Devices and config the collector reads. Packed so the collector is not a long argument list.
pub(crate) struct EdgeView<'a> {
    pub keyboard: &'a Keyboard,
    pub raw_mouse: &'a Mouse,
    pub gamepads: &'a Gamepads,
    pub touches: Option<&'a Touches>,
    pub gate: Option<&'a UiPointerGate>,
    pub claims: Option<&'a PointerClaims>,
    pub injection: &'a InputInjection,
    pub enabled: &'a [&'a str],
    pub frame: u64,
}

/// The routing ring (spec 11 § 11, ADR-16405). Inserted by [`crate::InputPlugin`], disabled,
/// with an empty record buffer.
#[derive(Debug, Clone, Resource)]
pub struct RouteTrace {
    enabled: bool,
    window: u64,
    filter: DeviceFilter,
    records: Vec<RouteRecord>,
    /// Stick axes currently past the threshold. Absent means at rest, so a quiet pad does not
    /// grow the map. Keyed `pad<id>:<axis>`.
    axis_hot: BTreeSet<String>,
    /// Injected actions whose value is currently non-zero.
    inject_hot: BTreeSet<String>,
    /// Touches the trace has already recorded as down, so a held `Started` phase is one edge.
    touch_down: BTreeSet<u64>,
    step: u32,
    step_frame: Option<u64>,
}

/// Optional inputs the route trace reads during action evaluation.
///
/// One system parameter so [`crate::evaluate_actions`] and
/// [`crate::evaluate_actions_unless_stepped`] stay within the system-parameter limit. A Bevy
/// system accepts at most 16 parameters, and the zero-step fallback was already at 15 before
/// the ring existed. Hosts do not construct this; [`crate::InputPlugin`] registers the systems.
#[derive(SystemParam)]
pub struct RouteTraceParams<'w> {
    /// The session ring. Absent when [`crate::InputPlugin`] is not installed.
    pub trace: Option<ResMut<'w, RouteTrace>>,
    /// Live touches, so a UI-owned touch can mark the pointer gate. Absent without the resource.
    pub touches: Option<Res<'w, Touches>>,
    /// Live-tuning panel gate, bundled here so `evaluate_actions_unless_stepped` stays within
    /// the 16-parameter system limit.
    pub panel: Option<Res<'w, crate::PanelInputGate>>,
}

impl Default for RouteTrace {
    fn default() -> Self {
        Self {
            enabled: false,
            window: DEFAULT_WINDOW,
            filter: DeviceFilter::all(),
            records: Vec::new(),
            axis_hot: BTreeSet::new(),
            inject_hot: BTreeSet::new(),
            touch_down: BTreeSet::new(),
            step: 0,
            step_frame: None,
        }
    }
}

impl RouteTrace {
    /// Whether recording is on.
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// The frame window.
    pub fn window(&self) -> u64 {
        self.window
    }

    /// Protocol names of the devices being recorded, in stable order. Empty while off is not
    /// special: the filter is remembered, and injection is not listed here.
    pub fn devices(&self) -> Vec<&'static str> {
        self.filter.names()
    }

    /// Stored records, oldest first.
    pub fn records(&self) -> &[RouteRecord] {
        &self.records
    }

    /// Capacity of the record buffer. Zero while recording is off.
    pub fn record_capacity(&self) -> usize {
        self.records.capacity()
    }

    /// Stick axes the trace is treating as held past the threshold.
    pub fn axis_tracked(&self) -> usize {
        self.axis_hot.len()
    }

    /// Turns recording on. `window` is clamped to `1..=MAX_WINDOW`. `devices` of `None` records
    /// all four devices. An empty slice records no device edges (injection is still recorded).
    pub fn enable(&mut self, window: u64, devices: Option<&[TraceDevice]>) {
        self.enabled = true;
        self.window = window.clamp(1, MAX_WINDOW);
        self.filter = match devices {
            Some(devices) => DeviceFilter::from_devices(devices),
            None => DeviceFilter::all(),
        };
    }

    /// Turns recording off and drops the record buffer, so the capacity returns to 0.
    pub fn disable(&mut self) {
        self.enabled = false;
        self.records = Vec::new();
        self.axis_hot.clear();
        self.inject_hot.clear();
        self.touch_down.clear();
        self.step = 0;
        self.step_frame = None;
    }

    /// Collects this evaluation's edges. The caller invokes this only when [`Self::enabled`] is
    /// true. Context hops are added with [`TracePass::note_context`], then [`Self::commit`].
    pub(crate) fn collect_edges(&mut self, view: &EdgeView<'_>) -> TracePass {
        let step = self.note_step(view.frame);
        let mut edges = Vec::new();
        if self.filter.keyboard {
            push_keyboard(&mut edges, view);
        }
        if self.filter.gamepad {
            self.push_gamepad(&mut edges, view);
        }
        if self.filter.pointer {
            push_pointer(&mut edges, view);
        }
        if self.filter.touch {
            self.push_touch(&mut edges, view);
        }
        self.push_inject(&mut edges, view);
        edges.sort_by(|left, right| {
            left.device_ord
                .cmp(&right.device_ord)
                .then_with(|| left.physical.cmp(&right.physical))
                .then_with(|| left.edge.cmp(right.edge))
        });
        TracePass { edges, step }
    }

    /// Writes `pass` into the ring using the phases evaluation stored, then drops records outside
    /// the window and past [`MAX_RECORDS`].
    pub(crate) fn commit(
        &mut self,
        frame: u64,
        pass: TracePass,
        phase_of: impl Fn(&str) -> Option<ActionPhase>,
    ) {
        for mut edge in pass.edges {
            let action = edge.matched_action.take();
            if let Some(name) = &action {
                let phase = phase_of(name).map(phase_label).unwrap_or("idle");
                edge.hops.push(hop("action", name, phase, None, None, None));
            }
            self.records.push(RouteRecord {
                frame,
                step: pass.step,
                device: edge.device.to_owned(),
                physical: edge.physical,
                edge: edge.edge.to_owned(),
                route: edge.hops,
                action,
                consumer: edge.consumer,
            });
        }
        let window = self.window;
        self.records
            .retain(|record| frame.saturating_sub(record.frame) < window);
        if self.records.len() > MAX_RECORDS {
            let drop_count = self.records.len() - MAX_RECORDS;
            self.records.drain(..drop_count);
        }
    }

    /// Inserts `ui_layer` and `ui_focus` after `pointer_gate` on this frame's records that do not
    /// already have them. A context consumer is left in place; focus becomes the consumer only
    /// when nothing else stopped the edge.
    pub fn annotate_ui(&mut self, frame: u64, note: &UiFrameNote) {
        if !self.enabled {
            return;
        }
        for record in &mut self.records {
            if record.frame != frame {
                continue;
            }
            if record.route.iter().any(|item| item.stage == "ui_layer") {
                continue;
            }
            let focus_taken = note.focus_physicals.iter().any(|name| name == &record.physical);
            let layer = hop(
                "ui_layer",
                &note.layer_name,
                "passed",
                None,
                Some(note.mode.clone()),
                None,
            );
            let focus = hop(
                "ui_focus",
                &note.focus_name,
                if focus_taken { "consumed" } else { "passed" },
                None,
                None,
                note.widget,
            );
            let at = usize::from(
                record
                    .route
                    .first()
                    .is_some_and(|item| item.stage == "pointer_gate"),
            );
            record.route.insert(at, focus);
            record.route.insert(at, layer);
            if record.consumer.is_none() && focus_taken {
                record.consumer = Some(RouteConsumer {
                    stage: "ui_focus".to_owned(),
                    name: note.focus_name.clone(),
                    widget: note.widget,
                });
            }
        }
    }

    /// Records matching `query`, oldest first, at most `query.limit` of the most recent.
    pub fn query(&self, query: &RouteQuery, config: &InputConfig) -> Vec<RouteRecord> {
        let matched: Vec<&RouteRecord> = self
            .records
            .iter()
            .filter(|record| query_matches(record, query, config))
            .collect();
        let limit = query.limit.min(MAX_QUERY_LIMIT);
        let start = matched.len().saturating_sub(limit);
        matched[start..].iter().copied().cloned().collect()
    }

    /// The newest record in the last `within_frames` frames whose action is `action` or whose
    /// physical is `inject:<action>`. `frame` is the current `Time::frame_count`.
    pub fn latest_for_action(&self, action: &str, within_frames: u64, frame: u64) -> Option<&RouteRecord> {
        let inject = format!("inject:{action}");
        self.records.iter().rev().find(|record| {
            frame.saturating_sub(record.frame) < within_frames
                && (record.action.as_deref() == Some(action) || record.physical == inject)
        })
    }

    fn note_step(&mut self, frame: u64) -> u32 {
        if self.step_frame == Some(frame) {
            self.step = self.step.saturating_add(1);
        } else {
            self.step = 0;
            self.step_frame = Some(frame);
        }
        self.step
    }

    fn push_gamepad(&mut self, edges: &mut Vec<PendingEdge>, view: &EdgeView<'_>) {
        for (id, pad) in view.gamepads.pads() {
            for (button, state) in &pad.buttons {
                if state.just_pressed {
                    edges.push(pending_pad_button(id, *button, true, view));
                }
                if state.just_released {
                    edges.push(pending_pad_button(id, *button, false, view));
                }
            }
            for axis in STICK_AXES {
                let value = pad.axis(*axis);
                let key = format!("pad{id}:{}", gamepad_axis_label(*axis));
                let hot = value.abs() > BUTTON_THRESHOLD;
                let was = self.axis_hot.contains(&key);
                if was != hot {
                    edges.push(pending_pad_axis(id, *axis, hot, view));
                }
                if hot {
                    self.axis_hot.insert(key);
                } else {
                    self.axis_hot.remove(&key);
                }
            }
        }
    }

    fn push_touch(&mut self, edges: &mut Vec<PendingEdge>, view: &EdgeView<'_>) {
        let Some(touches) = view.touches else {
            return;
        };
        for point in touches.iter() {
            match point.phase {
                TouchPhase::Started => {
                    if self.touch_down.insert(point.id) {
                        edges.push(pending_touch(point.id, true, view));
                    }
                }
                TouchPhase::Ended | TouchPhase::Cancelled => {
                    if self.touch_down.remove(&point.id) {
                        edges.push(pending_touch(point.id, false, view));
                    }
                }
                TouchPhase::Moved => {
                    self.touch_down.insert(point.id);
                }
            }
        }
    }

    fn push_inject(&mut self, edges: &mut Vec<PendingEdge>, view: &EdgeView<'_>) {
        let driven = view.injection.driven_actions(view.frame);
        let mut seen = BTreeSet::new();
        for (name, value) in &driven {
            let hot = *value != Vec3::ZERO;
            let was = self.inject_hot.contains(*name);
            if was != hot {
                edges.push(pending_inject(name, hot, view));
            }
            if hot {
                self.inject_hot.insert((*name).to_owned());
            } else {
                self.inject_hot.remove(*name);
            }
            seen.insert(*name);
        }
        let missing: Vec<String> = self
            .inject_hot
            .iter()
            .filter(|name| !seen.contains(name.as_str()))
            .cloned()
            .collect();
        for name in missing {
            self.inject_hot.remove(&name);
            edges.push(pending_inject(&name, false, view));
        }
    }
}

impl TracePass {
    /// One context, using the consume set from before this context's own marks.
    pub(crate) fn note_context(
        &mut self,
        context_name: &str,
        context: &InputContext,
        consumed: &HashSet<&InputSource>,
        assignment: DeviceAssignment,
        gate: Option<&UiPointerGate>,
        panel: Option<&crate::PanelInputGate>,
    ) {
        for edge in &mut self.edges {
            let (result, action) =
                context_result(edge, context_name, context, consumed, assignment, gate, panel);
            if result == "matched" && edge.matched_action.is_none() {
                edge.matched_action = action;
                edge.consumer = Some(RouteConsumer {
                    stage: "context".to_owned(),
                    name: context_name.to_owned(),
                    widget: None,
                });
            }
            edge.hops.push(hop(
                "context",
                context_name,
                result,
                Some(context.priority),
                None,
                None,
            ));
        }
    }
}

/// Whether `record` is about `action`: its action field, an `inject:<action>` physical, or a
/// physical that some context binds to `action`.
pub fn concerns_action(record: &RouteRecord, action: &str, config: &InputConfig) -> bool {
    if record.action.as_deref() == Some(action) || record.physical == format!("inject:{action}") {
        return true;
    }
    config.contexts.values().any(|context| {
        context.bindings.iter().any(|binding| {
            binding.action == action && physical_matches_source(&record.physical, &binding.input)
        })
    })
}

/// Physical labels of bindings that write `action`, sorted and unique. A stick binding contributes
/// both of its axes. Injection is not a binding and is not listed.
pub fn bound_physicals(config: &InputConfig, action: &str) -> Vec<String> {
    let mut labels = BTreeSet::new();
    for context in config.contexts.values() {
        for binding in &context.bindings {
            if binding.action != action {
                continue;
            }
            labels.extend(source_labels(&binding.input));
        }
    }
    labels.into_iter().collect()
}

/// Protocol name of a gamepad button (`South`, `DPadUp`, ...).
pub fn gamepad_button_label(button: GamepadButton) -> &'static str {
    match button {
        GamepadButton::South => "South",
        GamepadButton::East => "East",
        GamepadButton::West => "West",
        GamepadButton::North => "North",
        GamepadButton::LeftShoulder => "LeftShoulder",
        GamepadButton::RightShoulder => "RightShoulder",
        GamepadButton::LeftTrigger => "LeftTrigger",
        GamepadButton::RightTrigger => "RightTrigger",
        GamepadButton::LeftStick => "LeftStick",
        GamepadButton::RightStick => "RightStick",
        GamepadButton::DPadUp => "DPadUp",
        GamepadButton::DPadDown => "DPadDown",
        GamepadButton::DPadLeft => "DPadLeft",
        GamepadButton::DPadRight => "DPadRight",
        GamepadButton::Start => "Start",
        GamepadButton::Select => "Select",
        GamepadButton::Mode => "Mode",
        GamepadButton::Raw(_) => "Raw",
    }
}

/// Protocol name of a gamepad axis (`LeftStickX`, `DPadY`, ...).
pub fn gamepad_axis_label(axis: GamepadAxis) -> &'static str {
    match axis {
        GamepadAxis::LeftStickX => "LeftStickX",
        GamepadAxis::LeftStickY => "LeftStickY",
        GamepadAxis::RightStickX => "RightStickX",
        GamepadAxis::RightStickY => "RightStickY",
        GamepadAxis::LeftTrigger => "LeftTrigger",
        GamepadAxis::RightTrigger => "RightTrigger",
        GamepadAxis::DPadX => "DPadX",
        GamepadAxis::DPadY => "DPadY",
        GamepadAxis::Raw(_) => "Raw",
    }
}

const STICK_AXES: &[GamepadAxis] = &[
    GamepadAxis::LeftStickX,
    GamepadAxis::LeftStickY,
    GamepadAxis::RightStickX,
    GamepadAxis::RightStickY,
];

fn phase_label(phase: ActionPhase) -> &'static str {
    match phase {
        ActionPhase::Started => "started",
        ActionPhase::Ongoing => "ongoing",
        ActionPhase::Triggered => "triggered",
        ActionPhase::Completed => "completed",
        ActionPhase::Canceled => "canceled",
        ActionPhase::Idle => "idle",
    }
}

fn hop(
    stage: &str,
    name: &str,
    result: &str,
    priority: Option<i32>,
    mode: Option<String>,
    widget: Option<u64>,
) -> RouteHop {
    RouteHop {
        stage: stage.to_owned(),
        name: name.to_owned(),
        result: result.to_owned(),
        priority,
        mode,
        widget,
    }
}

fn query_matches(record: &RouteRecord, query: &RouteQuery, config: &InputConfig) -> bool {
    if query.since_frame.is_some_and(|since| record.frame < since) {
        return false;
    }
    if query.until_frame.is_some_and(|until| record.frame > until) {
        return false;
    }
    if query
        .physical
        .as_ref()
        .is_some_and(|physical| record.physical != *physical)
    {
        return false;
    }
    if query
        .action
        .as_ref()
        .is_some_and(|action| !concerns_action(record, action, config))
    {
        return false;
    }
    true
}

fn context_result(
    edge: &PendingEdge,
    context_name: &str,
    context: &InputContext,
    consumed: &HashSet<&InputSource>,
    assignment: DeviceAssignment,
    gate: Option<&UiPointerGate>,
    panel: Option<&crate::PanelInputGate>,
) -> (&'static str, Option<String>) {
    if matches!(edge.kind, EdgeKind::Inject) {
        return ("unbound", None);
    }
    if edge.claimed {
        return ("not_reached", None);
    }
    let binding = context
        .bindings
        .iter()
        .find(|binding| source_matches(&binding.input, &edge.kind));
    let Some(binding) = binding else {
        return ("unbound", None);
    };
    if !assignment_allows(assignment, &edge.kind) {
        return ("not_reached", None);
    }
    if consumed.iter().any(|source| source_matches(source, &edge.kind)) {
        return ("blocked_by_consume_lower", None);
    }
    if gate.is_some_and(|gate| gate.hides(context_name, &binding.input)) {
        return ("not_reached", None);
    }
    if panel.is_some_and(|panel| panel.hides(context_name, &binding.input)) {
        return ("not_reached", None);
    }
    ("matched", Some(binding.action.clone()))
}

fn assignment_allows(assignment: DeviceAssignment, kind: &EdgeKind) -> bool {
    match kind {
        EdgeKind::Key(_) => assignment.allows(DeviceClass::Keyboard),
        EdgeKind::Mouse(_) => assignment.allows(DeviceClass::Mouse),
        EdgeKind::PadButton { id, .. } | EdgeKind::PadAxis { id, .. } => match assignment {
            DeviceAssignment::Any => true,
            DeviceAssignment::Gamepad(pad) => pad == *id,
            _ => false,
        },
        EdgeKind::Touch(_) => matches!(assignment, DeviceAssignment::Any | DeviceAssignment::Touch),
        EdgeKind::Inject => true,
    }
}

fn source_matches(source: &InputSource, kind: &EdgeKind) -> bool {
    match (source, kind) {
        (InputSource::Key(key), EdgeKind::Key(name)) => key.as_str() == name,
        (
            InputSource::Keys2D {
                up,
                down,
                left,
                right,
            },
            EdgeKind::Key(name),
        ) => [up, down, left, right].iter().any(|key| key.as_str() == name),
        (InputSource::MouseButton(button), EdgeKind::Mouse(edge)) => button == edge,
        (InputSource::GamepadButton(button), EdgeKind::PadButton { button: edge, .. }) => button == edge,
        (InputSource::GamepadStick(stick), EdgeKind::PadAxis { axis, .. }) => {
            stick.x() == *axis || stick.y() == *axis
        }
        (InputSource::GamepadAxis(bound), EdgeKind::PadAxis { axis, .. }) => bound == axis,
        _ => false,
    }
}

fn physical_matches_source(physical: &str, source: &InputSource) -> bool {
    if let Some(name) = physical.strip_prefix("mouse:") {
        return matches!(source, InputSource::MouseButton(button) if mouse_button_name(*button) == name);
    }
    if let Some(rest) = physical.strip_prefix("pad") {
        let Some((_, name)) = rest.split_once(':') else {
            return false;
        };
        return match source {
            InputSource::GamepadButton(button) => gamepad_button_label(*button) == name,
            InputSource::GamepadStick(stick) => {
                gamepad_axis_label(stick.x()) == name || gamepad_axis_label(stick.y()) == name
            }
            InputSource::GamepadAxis(axis) => gamepad_axis_label(*axis) == name,
            _ => false,
        };
    }
    if physical.starts_with("touch:") || physical.starts_with("inject:") {
        return false;
    }
    match source {
        InputSource::Key(key) => key.as_str() == physical,
        InputSource::Keys2D {
            up,
            down,
            left,
            right,
        } => [up, down, left, right].iter().any(|key| key.as_str() == physical),
        _ => false,
    }
}

fn source_labels(source: &InputSource) -> Vec<String> {
    match source {
        InputSource::Key(key) => vec![key.as_str().to_owned()],
        InputSource::Keys2D {
            up,
            down,
            left,
            right,
        } => vec![
            up.as_str().to_owned(),
            down.as_str().to_owned(),
            left.as_str().to_owned(),
            right.as_str().to_owned(),
        ],
        InputSource::MouseButton(button) => vec![format!("mouse:{}", mouse_button_name(*button))],
        InputSource::MouseDelta => vec!["mouse:delta".to_owned()],
        InputSource::GamepadButton(GamepadButton::Raw(code)) => {
            vec![format!("gamepad:Raw({code:#x})")]
        }
        InputSource::GamepadButton(button) => {
            vec![format!("gamepad:{}", gamepad_button_label(*button))]
        }
        InputSource::GamepadStick(stick) => vec![
            format!("gamepad:{}", gamepad_axis_label(stick.x())),
            format!("gamepad:{}", gamepad_axis_label(stick.y())),
        ],
        InputSource::GamepadAxis(GamepadAxis::Raw(code)) => {
            vec![format!("gamepad:AxisRaw({code:#x})")]
        }
        InputSource::GamepadAxis(axis) => vec![format!("gamepad:{}", gamepad_axis_label(*axis))],
        InputSource::GamepadGyro { .. } => vec!["gamepad:gyro".to_owned()],
        InputSource::MouseWheel { axis, direction } => {
            vec![format!("mouse:wheel:{axis:?}:{direction:?}")]
        }
        InputSource::MouseWheelAxis(axis) => vec![format!("mouse:wheel_axis:{axis:?}")],
    }
}

fn pointer_gate(kind: &EdgeKind, view: &EdgeView<'_>) -> (&'static str, bool) {
    match kind {
        EdgeKind::Mouse(button) => {
            let claimed = view.claims.is_some_and(|claims| claims.is_claimed(*button));
            if claimed {
                return ("consumed", true);
            }
            let hides_some = view
                .gate
                .is_some_and(|gate| gate.ui_consumed && view.enabled.iter().any(|name| !gate.exempt(name)));
            if hides_some {
                ("consumed", false)
            } else {
                ("passed", false)
            }
        }
        EdgeKind::Touch(id) => {
            let owned = view.gate.is_some_and(|gate| gate.owns_touch(*id))
                || view.touches.is_some_and(|touches| touches.ui_owned(*id));
            if owned {
                ("consumed", false)
            } else {
                ("passed", false)
            }
        }
        _ => ("passed", false),
    }
}

fn start_edge(
    device_ord: u8,
    device: &'static str,
    physical: String,
    pressed: bool,
    kind: EdgeKind,
    view: &EdgeView<'_>,
) -> PendingEdge {
    let (gate_result, claimed) = pointer_gate(&kind, view);
    let consumer = (gate_result == "consumed").then(|| RouteConsumer {
        stage: "pointer_gate".to_owned(),
        name: String::new(),
        widget: None,
    });
    PendingEdge {
        device_ord,
        device,
        physical,
        edge: if pressed { "pressed" } else { "released" },
        kind,
        claimed,
        hops: vec![hop("pointer_gate", "", gate_result, None, None, None)],
        matched_action: None,
        consumer,
    }
}

fn push_keyboard(edges: &mut Vec<PendingEdge>, view: &EdgeView<'_>) {
    let mut names = BTreeSet::new();
    names.extend(view.keyboard.just_pressed_names());
    names.extend(view.keyboard.just_released_names());
    for name in names {
        let pressed = view.keyboard.just_pressed(name.as_str());
        let released = view.keyboard.just_released(name.as_str());
        if pressed {
            edges.push(start_edge(
                0,
                "keyboard",
                name.clone(),
                true,
                EdgeKind::Key(name.clone()),
                view,
            ));
        }
        if released {
            edges.push(start_edge(
                0,
                "keyboard",
                name.clone(),
                false,
                EdgeKind::Key(name),
                view,
            ));
        }
    }
}

fn mouse_rank(button: MouseButton) -> u32 {
    match button {
        MouseButton::Left => 0,
        MouseButton::Right => 1,
        MouseButton::Middle => 2,
        MouseButton::Back => 3,
        MouseButton::Forward => 4,
        MouseButton::Other(code) => 5 + u32::from(code),
    }
}

fn push_pointer(edges: &mut Vec<PendingEdge>, view: &EdgeView<'_>) {
    let mut buttons: Vec<MouseButton> = view
        .raw_mouse
        .just_pressed
        .iter()
        .chain(view.raw_mouse.just_released.iter())
        .copied()
        .collect();
    buttons.sort_by_key(|button| mouse_rank(*button));
    buttons.dedup();
    for button in buttons {
        let name = format!("mouse:{}", mouse_button_name(button));
        if view.raw_mouse.just_pressed(button) {
            edges.push(start_edge(
                2,
                "pointer",
                name.clone(),
                true,
                EdgeKind::Mouse(button),
                view,
            ));
        }
        if view.raw_mouse.just_released(button) {
            edges.push(start_edge(
                2,
                "pointer",
                name,
                false,
                EdgeKind::Mouse(button),
                view,
            ));
        }
    }
}

fn pending_pad_button(id: u64, button: GamepadButton, pressed: bool, view: &EdgeView<'_>) -> PendingEdge {
    start_edge(
        1,
        "gamepad",
        format!("pad{id}:{}", gamepad_button_label(button)),
        pressed,
        EdgeKind::PadButton { id, button },
        view,
    )
}

fn pending_pad_axis(id: u64, axis: GamepadAxis, pressed: bool, view: &EdgeView<'_>) -> PendingEdge {
    start_edge(
        1,
        "gamepad",
        format!("pad{id}:{}", gamepad_axis_label(axis)),
        pressed,
        EdgeKind::PadAxis { id, axis },
        view,
    )
}

fn pending_touch(id: u64, pressed: bool, view: &EdgeView<'_>) -> PendingEdge {
    start_edge(
        3,
        "touch",
        format!("touch:{id}"),
        pressed,
        EdgeKind::Touch(id),
        view,
    )
}

fn pending_inject(action: &str, pressed: bool, view: &EdgeView<'_>) -> PendingEdge {
    let mut edge = start_edge(
        4,
        "inject",
        format!("inject:{action}"),
        pressed,
        EdgeKind::Inject,
        view,
    );
    // Injection is not a device the gate routes. The action is the injected name.
    edge.matched_action = Some(action.to_owned());
    edge.consumer = None;
    if let Some(gate_hop) = edge.hops.first_mut() {
        gate_hop.result = "passed".to_owned();
    }
    edge.claimed = false;
    edge
}
