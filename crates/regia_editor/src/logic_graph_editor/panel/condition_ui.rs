// SPDX-License-Identifier: MPL-2.0
//! The condition node's structured editor (KI-ED-076/077, ADR-10208): a kind picker, the key,
//! operator, constant and text fields of each leaf test, and the terms of `all`, `any` and `not`
//! as nested rows, so a condition is built without typing RON. Each commit is one `SetCondition`
//! (the op `editor.logic_edit` takes), so undo, validation and the agent see no difference.
//! The RON text field stays under **Advanced**.

use regia_ai::state_tree::{CompareOp, Condition};

use super::{NodeId, PanelState};

/// The kinds a condition (or one term of it) can be.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Always,
    Key,
    Has,
    Compare,
    Text,
    Not,
    All,
    Any,
}

impl Kind {
    const ALL: [Self; 8] = [
        Self::Always,
        Self::Key,
        Self::Has,
        Self::Compare,
        Self::Text,
        Self::Not,
        Self::All,
        Self::Any,
    ];

    fn of(condition: &Condition) -> Self {
        match condition {
            Condition::Always => Self::Always,
            Condition::Key(_) => Self::Key,
            Condition::Has(_) => Self::Has,
            Condition::Compare { .. } => Self::Compare,
            Condition::Text { .. } => Self::Text,
            Condition::Not(_) => Self::Not,
            Condition::All(_) => Self::All,
            Condition::Any(_) => Self::Any,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Always => "always",
            Self::Key => "key is true",
            Self::Has => "key is present",
            Self::Compare => "number compare",
            Self::Text => "text equals",
            Self::Not => "not",
            Self::All => "all of",
            Self::Any => "any of",
        }
    }
}

const OPS: [(CompareOp, &str); 6] = [
    (CompareOp::Lt, "<"),
    (CompareOp::Le, "<="),
    (CompareOp::Eq, "=="),
    (CompareOp::Ne, "!="),
    (CompareOp::Ge, ">="),
    (CompareOp::Gt, ">"),
];

/// The key a leaf names (kept when the kind changes between leaves that have one).
fn key_of(condition: &Condition) -> String {
    match condition {
        Condition::Key(k) | Condition::Has(k) => k.clone(),
        Condition::Compare { key, .. } | Condition::Text { key, .. } => key.clone(),
        _ => String::new(),
    }
}

/// `condition` turned into `kind`: leaves keep their key; a leaf becomes the one term of `all`,
/// `any` or `not`; a composite turned into a composite keeps its terms.
fn into_kind(condition: &Condition, kind: Kind) -> Condition {
    let key = key_of(condition);
    let terms = || match condition {
        Condition::All(v) | Condition::Any(v) => v.clone(),
        Condition::Not(inner) => vec![(**inner).clone()],
        Condition::Always => Vec::new(),
        leaf => vec![leaf.clone()],
    };
    match kind {
        Kind::Always => Condition::Always,
        Kind::Key => Condition::Key(key),
        Kind::Has => Condition::Has(key),
        Kind::Compare => Condition::Compare {
            key,
            op: CompareOp::Eq,
            value: 0.0,
        },
        Kind::Text => Condition::Text {
            key,
            value: String::new(),
        },
        Kind::Not => Condition::Not(Box::new(terms().into_iter().next().unwrap_or(Condition::Always))),
        Kind::All => Condition::All(terms()),
        Kind::Any => Condition::Any(terms()),
    }
}

/// A text field over `current` that commits on Enter or focus loss: the draft is kept per
/// `(node, field)` while it is edited. Returns the committed text.
pub(super) fn text_field(
    ui: &mut egui::Ui,
    state: &mut PanelState,
    node: NodeId,
    field: &str,
    current: &str,
    name: &str,
) -> Option<String> {
    let key = (node, field.to_string());
    let draft = state
        .drafts
        .entry(key.clone())
        .or_insert_with(|| current.to_string());
    let response = ui.add(crate::controls::floor_text_line(ui, draft));
    let response = crate::a11y_audit::name(response, egui::WidgetType::TextEdit, name);
    if response.lost_focus() {
        let text = state.drafts.remove(&key).unwrap_or_default();
        return (text != current).then_some(text);
    }
    None
}

/// The spoken-name suffix of the term at `path` (empty for the root).
fn suffix(path: &str) -> String {
    if path.is_empty() {
        String::new()
    } else {
        format!(" ({path})")
    }
}

/// Draws the structured editor of `condition` (the term at `path`, empty for the node's own) and
/// returns the new term when one field was committed or a button pressed.
pub(super) fn condition_editor(
    ui: &mut egui::Ui,
    state: &mut PanelState,
    node: NodeId,
    path: &str,
    condition: &Condition,
) -> Option<Condition> {
    let spoken = suffix(path);
    let mut out = None;
    let kind = Kind::of(condition);
    let mut chosen = kind;
    let combo = egui::ComboBox::from_id_salt(("logic-cond-kind", node, path))
        .selected_text(kind.label())
        .show_ui(ui, |ui| {
            for k in Kind::ALL {
                if ui.selectable_label(kind == k, k.label()).clicked() {
                    chosen = k;
                }
            }
        });
    crate::a11y_audit::name(
        combo.response,
        egui::WidgetType::ComboBox,
        &tr!(
            "ed-logic-graph-editor-condition-kind",
            "Condition kind{ $spoken }",
            spoken = spoken
        ),
    );
    if chosen != kind {
        out = Some(into_kind(condition, chosen));
    }
    match condition {
        Condition::Always => {}
        Condition::Key(key) => {
            if let Some(text) = text_field(
                ui,
                state,
                node,
                &format!("cond:{path}:key"),
                key,
                &format!("Condition key{spoken}"),
            ) {
                out = Some(Condition::Key(text));
            }
        }
        Condition::Has(key) => {
            if let Some(text) = text_field(
                ui,
                state,
                node,
                &format!("cond:{path}:key"),
                key,
                &format!("Condition key{spoken}"),
            ) {
                out = Some(Condition::Has(text));
            }
        }
        Condition::Compare { key, op, value } => {
            if let Some(text) = text_field(
                ui,
                state,
                node,
                &format!("cond:{path}:key"),
                key,
                &format!("Condition key{spoken}"),
            ) {
                out = Some(Condition::Compare {
                    key: text,
                    op: *op,
                    value: *value,
                });
            }
            ui.horizontal(|ui| {
                let mut chosen_op = *op;
                let shown = OPS.iter().find(|(o, _)| o == op).map_or("==", |(_, s)| *s);
                let combo = egui::ComboBox::from_id_salt(("logic-cond-op", node, path))
                    .selected_text(shown)
                    .show_ui(ui, |ui| {
                        for (o, label) in OPS {
                            if ui.selectable_label(*op == o, label).clicked() {
                                chosen_op = o;
                            }
                        }
                    });
                crate::a11y_audit::name(
                    combo.response,
                    egui::WidgetType::ComboBox,
                    &tr!(
                        "ed-logic-graph-editor-condition-operator",
                        "Condition operator{ $spoken }",
                        spoken = spoken
                    ),
                );
                if chosen_op != *op {
                    out = Some(Condition::Compare {
                        key: key.clone(),
                        op: chosen_op,
                        value: *value,
                    });
                }
                let mut v = *value;
                let field = ui.add(egui::DragValue::new(&mut v).speed(0.1));
                let field = crate::a11y_audit::named_drag_value(
                    field,
                    &tr!(
                        "ed-logic-graph-editor-condition-value",
                        "Condition value{ $spoken }",
                        spoken = spoken
                    ),
                    f64::from(v),
                );
                if field.changed() && v.is_finite() {
                    out = Some(Condition::Compare {
                        key: key.clone(),
                        op: *op,
                        value: v,
                    });
                }
            });
        }
        Condition::Text { key, value } => {
            if let Some(text) = text_field(
                ui,
                state,
                node,
                &format!("cond:{path}:key"),
                key,
                &format!("Condition key{spoken}"),
            ) {
                out = Some(Condition::Text {
                    key: text,
                    value: value.clone(),
                });
            }
            if let Some(text) = text_field(
                ui,
                state,
                node,
                &format!("cond:{path}:text"),
                value,
                &format!("Condition text{spoken}"),
            ) {
                out = Some(Condition::Text {
                    key: key.clone(),
                    value: text,
                });
            }
        }
        Condition::Not(inner) => {
            ui.indent(("logic-cond-not", node, path), |ui| {
                if let Some(c) = condition_editor(ui, state, node, &format!("{path}not"), inner) {
                    out = Some(Condition::Not(Box::new(c)));
                }
            });
        }
        Condition::All(items) | Condition::Any(items) => {
            let is_all = matches!(condition, Condition::All(_));
            let rebuild = |terms: Vec<Condition>| {
                if is_all {
                    Condition::All(terms)
                } else {
                    Condition::Any(terms)
                }
            };
            ui.indent(("logic-cond-terms", node, path), |ui| {
                let mut remove = None;
                for (i, item) in items.iter().enumerate() {
                    let term = format!("{path}{}.", i + 1);
                    ui.horizontal(|ui| {
                        ui.label(tr!("ed-logic-graph-editor-term", "term { $n }", n = i + 1));
                        let button = ui.add(crate::controls::floor_button(ui, "\u{1f5d9}"));
                        let button = crate::a11y_audit::name(
                            button,
                            egui::WidgetType::Button,
                            &tr!(
                                "ed-logic-graph-editor-remove-term",
                                "Remove term { $n }{ $spoken }",
                                n = i + 1,
                                spoken = spoken
                            ),
                        );
                        if button.clicked() {
                            remove = Some(i);
                        }
                    });
                    if let Some(c) = condition_editor(ui, state, node, &term, item) {
                        let mut terms = items.clone();
                        terms[i] = c;
                        out = Some(rebuild(terms));
                    }
                }
                if let Some(i) = remove {
                    let mut terms = items.clone();
                    terms.remove(i);
                    out = Some(rebuild(terms));
                }
                let add = ui.button(tr!("ed-logic-graph-editor-add-term", "Add term"));
                let add = crate::a11y_audit::name(
                    add,
                    egui::WidgetType::Button,
                    &tr!(
                        "ed-logic-graph-editor-add-term-2",
                        "Add term{ $spoken }",
                        spoken = spoken
                    ),
                );
                if add.clicked() {
                    let mut terms = items.clone();
                    terms.push(Condition::Always);
                    out = Some(rebuild(terms));
                }
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_kind_change_keeps_the_key_and_wraps_a_leaf() {
        let leaf = Condition::Key("door".into());
        assert_eq!(into_kind(&leaf, Kind::Has), Condition::Has("door".into()));
        assert_eq!(
            into_kind(&leaf, Kind::Compare),
            Condition::Compare {
                key: "door".into(),
                op: CompareOp::Eq,
                value: 0.0
            }
        );
        assert_eq!(
            into_kind(&leaf, Kind::All),
            Condition::All(vec![Condition::Key("door".into())])
        );
        assert_eq!(
            into_kind(&Condition::Not(Box::new(leaf.clone())), Kind::Any),
            Condition::Any(vec![leaf.clone()])
        );
        assert_eq!(
            into_kind(&Condition::All(vec![leaf]), Kind::Always),
            Condition::Always
        );
    }
}
