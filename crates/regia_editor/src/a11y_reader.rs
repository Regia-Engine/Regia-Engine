// SPDX-License-Identifier: MPL-2.0
//! What a screen reader says as focus moves through the editor (ADR-13109, KI-AU-011).
//!
//! The OS adapters (AT-SPI, UI Automation, NSAccessibility) hand a reader each focused node's
//! name, role, value and states; the reader speaks them, after the names of the panes and
//! toolbars focus has just entered. [`announce`] builds that utterance from an AccessKit node by
//! the same naming rule the adapters share (`a11y_bridge::spoken_name`, ADR-8587), and
//! [`utterance`] prefixes the containers entered since the previous stop.
//!
//! With the `accesskit` feature, `a11y_bridge::after_frame` calls `observe` after each frame:
//! when the platform tree's focus moved, the stop goes into the `ReaderLog` resource (a ring of
//! the last [`LOG_CAPACITY`] stops), which `editor.a11y_speech` answers. A test or an agent walks
//! the editor with Tab and reads every stop a person would hear, without a reader on the host;
//! the session with a real reader stays the acceptance check (`docs/accessibility-review.md`
//! § 10).

use egui::accesskit::{Node, NodeId, Role, Toggled};

/// The stops the `ReaderLog` keeps; older stops drop first.
pub const LOG_CAPACITY: usize = 256;

/// The words a reader speaks for `role`, or `None` for a role it does not voice (plain text, a
/// generic container).
#[must_use]
pub fn role_words(role: Role) -> Option<String> {
    match role {
        Role::TextInput
        | Role::MultilineTextInput
        | Role::SearchInput
        | Role::PasswordInput
        | Role::EmailInput
        | Role::NumberInput
        | Role::PhoneNumberInput
        | Role::UrlInput => Some("edit text".to_owned()),
        Role::Toolbar => Some("tool bar".to_owned()),
        Role::Unknown
        | Role::GenericContainer
        | Role::Label
        | Role::TextRun
        | Role::Paragraph
        | Role::Abbr
        | Role::Strong
        | Role::Emphasis
        | Role::Code => None,
        other => Some(words(&format!("{other:?}"))),
    }
}

/// `CheckBox` as `check box`: the role's Debug name split at its capitals, lower case.
fn words(camel: &str) -> String {
    let mut out = String::with_capacity(camel.len() + 4);
    for (i, c) in camel.chars().enumerate() {
        if c.is_uppercase() && i > 0 {
            out.push(' ');
        }
        out.extend(c.to_lowercase());
    }
    out
}

/// Whether `role` is a text field (its value is the text, "blank" when empty).
fn is_text_field(role: Role) -> bool {
    role_words(role).as_deref() == Some("edit text")
}

/// Whether a toggled `role` reads as checked or not (else as pressed or not).
fn is_check(role: Role) -> bool {
    matches!(
        role,
        Role::CheckBox | Role::Switch | Role::RadioButton | Role::MenuItemCheckBox | Role::MenuItemRadio
    )
}

/// A number as a reader speaks it: no trailing zeros, at most three decimals.
fn number(value: f64) -> String {
    let text = format!("{value:.3}");
    let text = text.trim_end_matches('0').trim_end_matches('.');
    if text == "-0" {
        "0".to_owned()
    } else {
        text.to_owned()
    }
}

/// The value part of `node`'s announcement, if it has one a reader speaks.
fn value_words(node: &Node) -> Option<String> {
    let role = node.role();
    // Do not inspect password content, including whether it is empty (ADR-13276).
    if role == Role::PasswordInput {
        return Some("protected".to_owned());
    }
    if is_text_field(role) {
        return Some(match node.value() {
            Some(text) if !text.is_empty() => text.to_owned(),
            _ => "blank".to_owned(),
        });
    }
    match role {
        Role::SpinButton | Role::Slider | Role::ProgressIndicator | Role::ScrollBar | Role::Meter => node
            .numeric_value()
            .map(number)
            .or_else(|| node.value().map(str::to_owned)),
        Role::ComboBox | Role::ListBox => node.value().map(str::to_owned),
        _ => None,
    }
}

/// The state words of `node` ("checked", "pressed", "selected", "collapsed", "unavailable").
fn state_words(node: &Node) -> Vec<&'static str> {
    let role = node.role();
    let mut out = Vec::new();
    if let Some(toggled) = node.toggled() {
        out.push(match (is_check(role), toggled) {
            (true, Toggled::True) => "checked",
            (true, Toggled::False) => "not checked",
            (true, Toggled::Mixed) => "partially checked",
            (false, Toggled::True) => "pressed",
            (false, Toggled::False) => "not pressed",
            (false, Toggled::Mixed) => "partially pressed",
        });
    }
    if node.is_selected() == Some(true) {
        out.push("selected");
    }
    match node.is_expanded() {
        Some(true) => out.push("expanded"),
        Some(false) => out.push("collapsed"),
        None => {}
    }
    if node.is_read_only() && is_text_field(role) {
        out.push("read only");
    }
    if node.is_disabled() {
        out.push("unavailable");
    }
    out
}

/// What a reader says when `node` takes focus: its spoken name, its role, its value, its
/// states and, when set and not blank, its description, comma separated ("translation x, spin
/// button, 2.5"; "on, check box, checked"; "Search the Outliner, edit text, blank"). `lookup`
/// resolves the nodes it is labelled by. Password fields contribute `protected` without reading
/// their value.
#[must_use]
pub fn announce<'a>(node: &Node, lookup: impl Fn(NodeId) -> Option<&'a Node>) -> String {
    let mut parts: Vec<String> = Vec::new();
    let name = crate::a11y_bridge::os_name(node, lookup);
    if !name.trim().is_empty() {
        parts.push(name.trim().to_owned());
    }
    if let Some(role) = role_words(node.role()) {
        parts.push(role);
    }
    if let Some(value) = value_words(node) {
        parts.push(value);
    }
    parts.extend(state_words(node).into_iter().map(str::to_owned));
    if let Some(description) = node.description() {
        let description = description.trim();
        if !description.is_empty() {
            parts.push(description.to_owned());
        }
    }
    parts.join(", ")
}

/// Whether a reader names `role` as a place when focus enters it ("Inspector, pane").
#[must_use]
pub fn is_context(role: Role) -> bool {
    matches!(
        role,
        Role::Pane
            | Role::Toolbar
            | Role::Dialog
            | Role::AlertDialog
            | Role::Window
            | Role::Menu
            | Role::MenuBar
            | Role::TabList
            | Role::Group
            | Role::Region
            | Role::Form
    )
}

/// The named context containers holding `id`, outermost first, the tree's root excluded:
/// `parent` gives each node's parent, `lookup` the node.
#[must_use]
pub fn context_chain<'a>(
    id: NodeId,
    root: Option<NodeId>,
    parent: impl Fn(NodeId) -> Option<NodeId>,
    lookup: impl Fn(NodeId) -> Option<&'a Node> + Copy,
) -> Vec<NodeId> {
    let mut chain = Vec::new();
    let mut at = parent(id);
    // A malformed tree cannot loop: a chain is never longer than the walk's bound.
    let mut steps = 0usize;
    while let Some(here) = at {
        steps += 1;
        if steps > 4096 || Some(here) == root {
            break;
        }
        if let Some(node) = lookup(here)
            && is_context(node.role())
            && !crate::a11y_bridge::os_name(node, lookup).trim().is_empty()
        {
            chain.push(here);
        }
        at = parent(here);
    }
    chain.reverse();
    chain
}

/// The full utterance at a stop: the announcement of every container in `chain` that is not in
/// `previous` (outermost first), then the focused node's, joined with ". ".
#[must_use]
pub fn utterance<'a>(
    node: &Node,
    chain: &[NodeId],
    previous: &[NodeId],
    lookup: impl Fn(NodeId) -> Option<&'a Node> + Copy,
) -> String {
    let mut parts: Vec<String> = chain
        .iter()
        .filter(|id| !previous.contains(id))
        .filter_map(|id| lookup(*id).map(|container| announce(container, lookup)))
        .collect();
    parts.push(announce(node, lookup));
    parts.join(". ")
}

#[cfg(feature = "accesskit")]
pub use speech::{ReaderLog, ReaderStop, methods, observe};

#[cfg(feature = "accesskit")]
mod speech {
    use std::collections::{HashMap, VecDeque};

    use egui::accesskit::NodeId;
    use regia_agent::protocol::{INVALID_PARAMS, RpcError};
    use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
    use regia_ecs::prelude::*;
    use regia_platform::accessibility::{AccessKitBridge, PlatformTree};
    use serde_json::{Value, json};

    use super::LOG_CAPACITY;

    /// An editor agent handler.
    type Handler = fn(&mut World, &Value) -> Result<Value, RpcError>;

    /// One focus stop: what a reader says when focus lands on `node`.
    #[derive(Debug, Clone, PartialEq)]
    pub struct ReaderStop {
        /// The stop's sequence number, from 0, one per focus move.
        pub seq: u64,
        /// The bridge frame the move showed in (`EditorA11y::frames_sent`).
        pub frame: u64,
        /// The focused node's id in the platform tree.
        pub node: u64,
        /// The focused node's AccessKit role, as `editor.a11y_tree` writes it.
        pub role: String,
        /// The focused node's spoken name (empty when it has none).
        pub name: String,
        /// The names of the panes and toolbars holding the node, outermost first.
        pub within: Vec<String>,
        /// The names of the panes and toolbars focus entered with this move, outermost first.
        pub entered: Vec<String>,
        /// The whole utterance: the entered containers, then the node.
        pub says: String,
    }

    /// The reader's speech log, a resource of the edit world: the focus stops the platform tree
    /// went through, newest last, at most [`LOG_CAPACITY`].
    #[derive(Resource, Debug, Clone, Default)]
    pub struct ReaderLog {
        stops: VecDeque<ReaderStop>,
        next_seq: u64,
        focus: Option<NodeId>,
        chain: Vec<NodeId>,
    }

    impl ReaderLog {
        /// The kept stops, oldest first.
        pub fn stops(&self) -> impl Iterator<Item = &ReaderStop> {
            self.stops.iter()
        }

        /// The sequence number the next stop gets.
        #[must_use]
        pub fn next_seq(&self) -> u64 {
            self.next_seq
        }

        /// The newest stop, the one focus is on.
        #[must_use]
        pub fn current(&self) -> Option<&ReaderStop> {
            self.stops.back()
        }

        /// Records the stop at `tree`'s focus when it moved since the last call.
        fn record(&mut self, tree: &PlatformTree, frame: u64) {
            let Some(focus) = tree.focus else { return };
            if self.focus == Some(focus) {
                return;
            }
            let Some(node) = tree.get(focus) else { return };
            let _span = tracing::trace_span!("editor_a11y_reader_stop").entered();
            let parents: HashMap<NodeId, NodeId> = tree
                .depth_first()
                .into_iter()
                .filter_map(|(id, parent)| parent.map(|p| (id, p)))
                .collect();
            let lookup = |id| tree.get(id);
            let chain = super::context_chain(focus, tree.root, |id| parents.get(&id).copied(), lookup);
            let within = chain
                .iter()
                .filter_map(|id| tree.get(*id))
                .map(|container| crate::a11y_bridge::os_name(container, lookup))
                .collect();
            let entered = chain
                .iter()
                .filter(|id| !self.chain.contains(id))
                .filter_map(|id| tree.get(*id))
                .map(|container| crate::a11y_bridge::os_name(container, lookup))
                .collect();
            let says = super::utterance(node, &chain, &self.chain, lookup);
            let stop = ReaderStop {
                seq: self.next_seq,
                frame,
                node: focus.0,
                role: format!("{:?}", node.role()),
                name: crate::a11y_bridge::os_name(node, lookup),
                within,
                entered,
                says,
            };
            self.next_seq += 1;
            if self.stops.len() == LOG_CAPACITY {
                self.stops.pop_front();
            }
            self.stops.push_back(stop);
            self.focus = Some(focus);
            self.chain = chain;
        }
    }

    /// After a frame's tree went through `bridge`: logs the focus stop when focus moved. A frame
    /// without a move costs one comparison.
    pub fn observe(world: &mut World, bridge: &AccessKitBridge, frame: u64) {
        let mut log = world.get_resource_or_insert_with(ReaderLog::default);
        bridge.with_platform_tree(|tree| log.record(tree, frame));
    }

    fn stop_json(stop: &ReaderStop) -> Value {
        json!({
            "seq": stop.seq,
            "frame": stop.frame,
            "node": stop.node,
            "role": stop.role,
            "name": stop.name,
            "within": stop.within,
            "entered": stop.entered,
            "says": stop.says,
        })
    }

    /// `editor.a11y_speech`: the stops since `since` (all kept stops without it).
    fn editor_a11y_speech(world: &mut World, params: &Value) -> Result<Value, RpcError> {
        let since = match params.get("since") {
            None | Some(Value::Null) => 0,
            Some(value) => value.as_u64().ok_or_else(|| {
                RpcError::new(
                    INVALID_PARAMS,
                    "invalid_since",
                    "since must be a whole number of 0 or more",
                    "pass the next value of the previous editor.a11y_speech answer",
                )
            })?,
        };
        let log = world.get_resource_or_insert_with(ReaderLog::default);
        let oldest = log.stops().next().map_or(log.next_seq(), |s| s.seq);
        let entries: Vec<Value> = log.stops().filter(|s| s.seq >= since).map(stop_json).collect();
        Ok(json!({
            "focus": log.current().map(stop_json),
            "entries": entries,
            "next": log.next_seq(),
            "dropped": since < oldest,
        }))
    }

    /// The speech log method.
    #[must_use]
    pub fn methods() -> Vec<(MethodSchema, Handler)> {
        vec![(
            MethodSchema {
                name: "editor.a11y_speech",
                tool: "a11y_speech",
                description: "What a screen reader says at each focus stop in the editor window (ADR-13109): the focused node's spoken name, role, value and states, then its description when that is not blank, after the panes and toolbars focus entered, as the OS adapter hands them to the reader. The editor logs a stop whenever the accessibility tree's focus moves (while a reader is connected, or after editor.a11y_keep_tree { on: true }); the last 256 stops are kept. Read only. Pass since (the previous answer's next) for the new stops.",
                params: &[ParamSchema {
                    name: "since",
                    kind: "integer",
                    required: false,
                    description: "Only stops with this sequence number or later (the previous answer's next).",
                }],
                result: "{ focus, entries: [{ seq, frame, node, role, name, within, entered, says }], next, dropped }",
                mutating: false,
                permission: Permission::Read,
            },
            editor_a11y_speech as Handler,
        )]
    }
}
