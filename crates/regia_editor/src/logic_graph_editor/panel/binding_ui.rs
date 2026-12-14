// SPDX-License-Identifier: MPL-2.0
//! The event node's and the action parameters' pickers (LOG-11, KI-ED-077, ADR-13127): an event is
//! a kind picker plus that kind's fields (a known event name, a declared variable, tick counts), and
//! a parameter binding is picked from the graph's variables (with their types), the project's
//! event names, or a typed value. Each commit is one `SetEvent` or `SetBinding` (the ops
//! `editor.logic_edit` takes), so undo, validation and the agent see no difference. The RON text
//! fields stay under **Advanced**.

use regia_ai::logic::{Binding, LogicEvent};
use regia_ai::state_tree::Literal;

use super::{NodeId, PanelState};
use crate::logic_graph_editor::bindings::{BindingVariable, ParamKind};
use crate::logic_graph_editor::variables::VarType;

/// What the pickers offer for the open graph (built once per document and catalog revision).
#[derive(Debug, Default)]
pub(crate) struct BindingView {
    /// Known event names (the catalog's and the graph's own).
    pub events: Vec<String>,
    /// The graph's variables a binding may read.
    pub variables: Vec<BindingVariable>,
    /// Whether the project has a game crate (New handler can write there).
    pub handlers: bool,
}

/// The kinds an event arm can be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EventKind {
    Start,
    Timer,
    KeyChanged,
    Entity,
    Marker,
    Net,
    Input,
}

impl EventKind {
    pub(super) const ALL: [Self; 7] = [
        Self::Start,
        Self::Timer,
        Self::KeyChanged,
        Self::Entity,
        Self::Marker,
        Self::Net,
        Self::Input,
    ];

    pub(super) fn of(event: &LogicEvent) -> Self {
        match event {
            LogicEvent::Start => Self::Start,
            LogicEvent::Timer { .. } => Self::Timer,
            LogicEvent::BlackboardChanged { .. } => Self::KeyChanged,
            LogicEvent::EntityEvent(_) => Self::Entity,
            LogicEvent::OnSequenceMarker { .. } => Self::Marker,
            LogicEvent::OnNetMessage { .. } => Self::Net,
            LogicEvent::InputAction { .. } => Self::Input,
        }
    }

    fn label(self) -> String {
        match self {
            Self::Start => tr!("ed-logic-graph-editor-binding-kind-start", "start"),
            Self::Timer => tr!("ed-logic-graph-editor-binding-kind-timer", "timer"),
            Self::KeyChanged => tr!("ed-logic-graph-editor-binding-kind-key-changed", "key changed"),
            Self::Entity => tr!("ed-logic-graph-editor-binding-kind-entity-event", "entity event"),
            Self::Marker => tr!(
                "ed-logic-graph-editor-binding-kind-sequence-marker",
                "sequence marker"
            ),
            Self::Net => tr!("ed-logic-graph-editor-binding-kind-net-message", "net message"),
            Self::Input => tr!("ed-logic-graph-editor-binding-kind-input-action", "input action"),
        }
    }
}

/// The name an event arm carries (the event, key, sequence, message or action), empty for none.
fn event_text(event: &LogicEvent) -> String {
    match event {
        LogicEvent::Start | LogicEvent::Timer { .. } => String::new(),
        LogicEvent::BlackboardChanged { key } => key.clone(),
        LogicEvent::EntityEvent(name) => name.clone(),
        LogicEvent::OnSequenceMarker { sequence, .. } => sequence.clone(),
        LogicEvent::OnNetMessage { message } => message.clone(),
        LogicEvent::InputAction { action } => action.clone(),
    }
}

/// `event` turned into `kind`: the name it carries moves to the new kind's name field; a timer
/// starts at 60 ticks (one second of the fixed step); the same kind is returned unchanged.
pub(super) fn event_into_kind(event: &LogicEvent, kind: EventKind) -> LogicEvent {
    if EventKind::of(event) == kind {
        return event.clone();
    }
    let text = event_text(event);
    match kind {
        EventKind::Start => LogicEvent::Start,
        EventKind::Timer => LogicEvent::Timer {
            every_ticks: 60,
            jitter_ticks: 0,
        },
        EventKind::KeyChanged => LogicEvent::BlackboardChanged { key: text },
        EventKind::Entity => LogicEvent::EntityEvent(text),
        EventKind::Marker => LogicEvent::OnSequenceMarker {
            sequence: text,
            marker: String::new(),
        },
        EventKind::Net => LogicEvent::OnNetMessage { message: text },
        EventKind::Input => LogicEvent::InputAction { action: text },
    }
}

/// A combo box over `options` (`(value, label)`), showing the label of `current` (or `current`
/// itself when it is not listed). Returns the picked value when it differs from `current`.
fn pick(
    ui: &mut egui::Ui,
    salt: impl std::hash::Hash + std::fmt::Debug,
    current: &str,
    options: &[(String, String)],
    name: &str,
) -> Option<String> {
    let mut out = None;
    let shown = options.iter().find(|(value, _)| value == current).map_or_else(
        || {
            if current.is_empty() {
                tr!("ed-logic-graph-editor-binding-none", "(none)")
            } else {
                current.to_string()
            }
        },
        |(_, label)| label.clone(),
    );
    let combo = egui::ComboBox::from_id_salt(salt)
        .selected_text(shown)
        .show_ui(ui, |ui| {
            if options.is_empty() {
                ui.weak(tr!("ed-logic-graph-editor-binding-none-known", "None known"));
            }
            for (value, label) in options {
                if ui.selectable_label(value == current, label).clicked() && value != current {
                    out = Some(value.clone());
                }
            }
        });
    crate::a11y_audit::name(combo.response, egui::WidgetType::ComboBox, name);
    out
}

fn variable_options(view: &BindingView) -> Vec<(String, String)> {
    view.variables
        .iter()
        .map(|v| (v.key.clone(), v.label()))
        .collect()
}

fn event_options(view: &BindingView) -> Vec<(String, String)> {
    view.events.iter().map(|e| (e.clone(), e.clone())).collect()
}

/// A labeled `u32` drag value; returns the new value when it changed.
fn ticks_field(ui: &mut egui::Ui, value: u32, min: u32, name: &str) -> Option<u32> {
    ui.horizontal(|ui| {
        ui.label(name);
        let mut v = value;
        let response = ui.add(egui::DragValue::new(&mut v).range(min..=u32::MAX));
        crate::a11y_audit::named_drag_value(response, name, f64::from(v))
            .changed()
            .then_some(v)
    })
    .inner
}

/// The event node's event: a kind picker, then the kind's fields. Returns the new event to commit
/// (one `SetEvent`).
pub(super) fn event_editor(
    ui: &mut egui::Ui,
    state: &mut PanelState,
    node: NodeId,
    event: &LogicEvent,
    view: &BindingView,
) -> Option<LogicEvent> {
    let mut out = None;
    let kind = EventKind::of(event);
    let combo = egui::ComboBox::from_id_salt(("logic-event-kind", node))
        .selected_text(kind.label())
        .show_ui(ui, |ui| {
            for k in EventKind::ALL {
                if ui.selectable_label(k == kind, k.label()).clicked() && k != kind {
                    out = Some(event_into_kind(event, k));
                }
            }
        });
    crate::a11y_audit::name(
        combo.response,
        egui::WidgetType::ComboBox,
        &tr!("ed-logic-graph-editor-binding-event-kind", "Event kind"),
    );
    let text = |ui: &mut egui::Ui, state: &mut PanelState, field: &str, current: &str, name: &str| {
        ui.horizontal(|ui| {
            ui.label(name);
            super::condition_ui::text_field(ui, state, node, field, current, name)
        })
        .inner
    };
    match event {
        LogicEvent::Start => {}
        LogicEvent::Timer {
            every_ticks,
            jitter_ticks,
        } => {
            if let Some(v) = ticks_field(
                ui,
                *every_ticks,
                1,
                &tr!("ed-logic-graph-editor-binding-every-ticks", "Every (ticks)"),
            ) {
                out = Some(LogicEvent::Timer {
                    every_ticks: v,
                    jitter_ticks: *jitter_ticks,
                });
            }
            if let Some(v) = ticks_field(
                ui,
                *jitter_ticks,
                0,
                &tr!("ed-logic-graph-editor-binding-jitter-ticks", "Jitter (ticks)"),
            ) {
                out = Some(LogicEvent::Timer {
                    every_ticks: *every_ticks,
                    jitter_ticks: v,
                });
            }
        }
        LogicEvent::BlackboardChanged { key } => {
            if let Some(k) = pick(
                ui,
                ("logic-event-key", node),
                key,
                &variable_options(view),
                &tr!("ed-logic-graph-editor-binding-changed-key", "Changed key"),
            ) {
                out = Some(LogicEvent::BlackboardChanged { key: k });
            }
        }
        LogicEvent::EntityEvent(name) => {
            if let Some(n) = pick(
                ui,
                ("logic-event-name", node),
                name,
                &event_options(view),
                &tr!("ed-logic-graph-editor-binding-event-name", "Event name"),
            ) {
                out = Some(LogicEvent::EntityEvent(n));
            }
            if let Some(n) = text(
                ui,
                state,
                "event:new-name",
                "",
                &tr!("ed-logic-graph-editor-binding-new-event-name", "New event name"),
            ) && !n.trim().is_empty()
            {
                out = Some(LogicEvent::EntityEvent(n.trim().to_string()));
            }
        }
        LogicEvent::OnSequenceMarker { sequence, marker } => {
            if let Some(s) = text(
                ui,
                state,
                "event:sequence",
                sequence,
                &tr!("ed-logic-graph-editor-binding-sequence", "Sequence"),
            ) {
                out = Some(LogicEvent::OnSequenceMarker {
                    sequence: s,
                    marker: marker.clone(),
                });
            }
            if let Some(m) = text(
                ui,
                state,
                "event:marker",
                marker,
                &tr!("ed-logic-graph-editor-binding-marker", "Marker"),
            ) {
                out = Some(LogicEvent::OnSequenceMarker {
                    sequence: sequence.clone(),
                    marker: m,
                });
            }
        }
        LogicEvent::OnNetMessage { message } => {
            if let Some(m) = text(
                ui,
                state,
                "event:message",
                message,
                &tr!("ed-logic-graph-editor-binding-message", "Message"),
            ) {
                out = Some(LogicEvent::OnNetMessage { message: m });
            }
        }
        LogicEvent::InputAction { action } => {
            if let Some(a) = text(
                ui,
                state,
                "event:action",
                action,
                &tr!("ed-logic-graph-editor-binding-input-action", "Input action"),
            ) {
                out = Some(LogicEvent::InputAction { action: a });
            }
        }
    }
    out
}

/// Whether a binding reads a variable (`BbRef`) or holds a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    Value,
    Variable,
}

impl Mode {
    pub(super) fn of(binding: &Binding) -> Self {
        match binding {
            Binding::Literal(_) => Self::Value,
            Binding::BbRef(_) => Self::Variable,
        }
    }
}

/// `binding` switched to `mode`: a value becomes a read of the first declared variable (an empty
/// key when there is none, which validation reports); a variable becomes an empty text value. The
/// same mode is returned unchanged.
pub(super) fn binding_into_mode(binding: &Binding, mode: Mode, variables: &[BindingVariable]) -> Binding {
    if Mode::of(binding) == mode {
        return binding.clone();
    }
    match mode {
        Mode::Value => Binding::Literal(Literal::String(String::new())),
        Mode::Variable => Binding::BbRef(variables.first().map(|v| v.key.clone()).unwrap_or_default()),
    }
}

/// The text of a string literal binding (empty otherwise).
fn literal_text(binding: &Binding) -> String {
    match binding {
        Binding::Literal(Literal::String(s)) => s.clone(),
        _ => String::new(),
    }
}

/// A literal's type picker and value field. Returns the new literal to commit.
fn value_editor(
    ui: &mut egui::Ui,
    state: &mut PanelState,
    node: NodeId,
    field: &str,
    literal: &Literal,
    name: &str,
) -> Option<Literal> {
    let mut out = None;
    let ty = VarType::of(literal);
    ui.horizontal(|ui| {
        let combo = egui::ComboBox::from_id_salt(("logic-binding-type", node, field))
            .selected_text(ty.name())
            .show_ui(ui, |ui| {
                for t in VarType::ALL {
                    if ui.selectable_label(t == ty, t.name()).clicked() && t != ty {
                        out = Some(t.convert(literal));
                    }
                }
            });
        crate::a11y_audit::name(
            combo.response,
            egui::WidgetType::ComboBox,
            &tr!(
                "ed-logic-graph-editor-binding-value-type",
                "{ $name } type",
                name = name
            ),
        );
        match literal {
            Literal::Bool(b) => {
                let mut v = *b;
                if ui
                    .checkbox(&mut v, tr!("ed-logic-graph-editor-binding-true", "true"))
                    .changed()
                {
                    out = Some(Literal::Bool(v));
                }
            }
            Literal::Int(i) => {
                let mut v = *i;
                let response = ui.add(egui::DragValue::new(&mut v));
                if crate::a11y_audit::named_drag_value(response, name, v as f64).changed() {
                    out = Some(Literal::Int(v));
                }
            }
            Literal::Float(f) => {
                let mut v = *f;
                let response = ui.add(egui::DragValue::new(&mut v).speed(0.1));
                if crate::a11y_audit::named_drag_value(response, name, f64::from(v)).changed() {
                    out = Some(Literal::Float(v));
                }
            }
            Literal::String(s) => {
                if let Some(t) = super::condition_ui::text_field(ui, state, node, field, s, name) {
                    out = Some(Literal::String(t));
                }
            }
        }
    });
    out
}

/// One action parameter's binding, edited by what the parameter holds (`kind`): a key name or a
/// fixed word from a list, an entity from the graph's variables, an event name from the known
/// events, or any value (a typed literal or a variable). Returns the binding to commit (one
/// `SetBinding`).
pub(super) fn binding_editor(
    ui: &mut egui::Ui,
    state: &mut PanelState,
    node: NodeId,
    key: &str,
    binding: &Binding,
    kind: ParamKind,
    view: &BindingView,
) -> Option<Binding> {
    let mut out = None;
    let salt = ("logic-binding", node, key.to_string());
    match kind {
        ParamKind::Key => {
            if let Some(k) = pick(ui, salt, &literal_text(binding), &variable_options(view), key) {
                out = Some(Binding::Literal(Literal::String(k)));
            }
        }
        ParamKind::Choice(words) => {
            let options: Vec<(String, String)> = words
                .iter()
                .map(|w| ((*w).to_string(), (*w).to_string()))
                .collect();
            if let Some(w) = pick(ui, salt, &literal_text(binding), &options, key) {
                out = Some(Binding::Literal(Literal::String(w)));
            }
        }
        ParamKind::Entity => {
            let current = match binding {
                Binding::BbRef(k) => k.clone(),
                Binding::Literal(_) => String::new(),
            };
            if let Some(k) = pick(ui, salt, &current, &variable_options(view), key) {
                out = Some(Binding::BbRef(k));
            }
        }
        ParamKind::Event | ParamKind::Asset | ParamKind::Any => {
            let mode = Mode::of(binding);
            ui.horizontal(|ui| {
                for (m, label) in [
                    (
                        Mode::Value,
                        tr!("ed-logic-graph-editor-binding-mode-value", "value"),
                    ),
                    (
                        Mode::Variable,
                        tr!("ed-logic-graph-editor-binding-mode-variable", "variable"),
                    ),
                ] {
                    if ui.selectable_label(mode == m, label).clicked() && mode != m {
                        out = Some(binding_into_mode(binding, m, &view.variables));
                    }
                }
            });
            match binding {
                Binding::BbRef(k) => {
                    if let Some(k) = pick(ui, salt, k, &variable_options(view), key) {
                        out = Some(Binding::BbRef(k));
                    }
                }
                Binding::Literal(_) if kind == ParamKind::Event => {
                    if let Some(e) = pick(ui, salt, &literal_text(binding), &event_options(view), key) {
                        out = Some(Binding::Literal(Literal::String(e)));
                    }
                }
                Binding::Literal(literal) => {
                    if let Some(l) = value_editor(ui, state, node, &format!("value:{key}"), literal, key) {
                        out = Some(Binding::Literal(l));
                    }
                }
            }
        }
    }
    out
}

/// The binding a newly added parameter starts with: the first choice of a fixed list, a read of the
/// first declared variable for an entity, else an empty text value.
pub(super) fn default_binding(kind: ParamKind, variables: &[BindingVariable]) -> Binding {
    match kind {
        ParamKind::Choice(words) => Binding::Literal(Literal::String(
            words.first().map_or_else(String::new, |w| (*w).to_string()),
        )),
        ParamKind::Entity => Binding::BbRef(variables.first().map(|v| v.key.clone()).unwrap_or_default()),
        _ => Binding::Literal(Literal::String(String::new())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logic_graph_editor::variables::VarScope;

    fn var(key: &str) -> BindingVariable {
        BindingVariable {
            key: key.to_string(),
            ty: Some(VarType::Int),
            scope: VarScope::Local,
        }
    }

    #[test]
    fn an_event_keeps_its_name_across_kinds() {
        let e = LogicEvent::EntityEvent("door_opened".into());
        assert_eq!(
            event_into_kind(&e, EventKind::Input),
            LogicEvent::InputAction {
                action: "door_opened".into()
            }
        );
        assert_eq!(
            event_into_kind(&e, EventKind::Timer),
            LogicEvent::Timer {
                every_ticks: 60,
                jitter_ticks: 0
            }
        );
        assert_eq!(event_into_kind(&e, EventKind::Entity), e);
        for kind in EventKind::ALL {
            assert_eq!(EventKind::of(&event_into_kind(&e, kind)), kind);
        }
    }

    #[test]
    fn a_binding_switches_between_value_and_variable() {
        let value = Binding::Literal(Literal::Int(3));
        let vars = [var("local/health")];
        assert_eq!(
            binding_into_mode(&value, Mode::Variable, &vars),
            Binding::BbRef("local/health".into())
        );
        assert_eq!(binding_into_mode(&value, Mode::Value, &vars), value);
        assert_eq!(
            binding_into_mode(&Binding::BbRef("x".into()), Mode::Value, &vars),
            Binding::Literal(Literal::String(String::new()))
        );
        assert_eq!(
            binding_into_mode(&value, Mode::Variable, &[]),
            Binding::BbRef(String::new())
        );
    }

    #[test]
    fn new_parameters_start_with_a_kind_fitting_binding() {
        let vars = [var("target")];
        assert_eq!(
            default_binding(ParamKind::Choice(&["set", "increment"]), &vars),
            Binding::Literal(Literal::String("set".into()))
        );
        assert_eq!(
            default_binding(ParamKind::Entity, &vars),
            Binding::BbRef("target".into())
        );
        assert_eq!(
            default_binding(ParamKind::Any, &vars),
            Binding::Literal(Literal::String(String::new()))
        );
    }
}
