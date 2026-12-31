// SPDX-License-Identifier: MPL-2.0
//! Node docs and rule sentences (spec 143 § 4.3): the engine's own [`TaskDoc`] for every task it
//! registers under `logic::` and `rules::` (plus the scene reference and move actions), and the
//! one-sentence reading of a rule that the editor shows on each rule card and returns in
//! `editor.logic_state` (`rules[].sentence`).
//!
//! The table is plain data, like [`super::ENGINE_TASKS`]: an editor that never runs the bridge
//! plugins still shows these docs, and [`crate::BtTaskRegistry::doc`] falls back to it for a path
//! nobody documented with `register_doc`.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use super::def::{ActionDef, Binding, LogicEvent, RuleDef};
use crate::state_tree::{CompareOp, Condition, Literal};
use crate::task::{ParamDoc, ParamKind, TaskDoc};

/// The palette group of tasks with no doc.
pub const UNDOCUMENTED_CATEGORY: &str = "Other";

fn target_param() -> ParamDoc {
    ParamDoc::new(
        "target",
        ParamKind::Entity,
        "The entity it acts on; empty means this graph's own entity, `event/other` the other party of the event",
    )
}

static ENGINE_DOCS: LazyLock<BTreeMap<&'static str, TaskDoc>> = LazyLock::new(|| {
    let mut docs = BTreeMap::new();
    docs.insert(
        "logic::SetBlackboard",
        TaskDoc::new(
            "Variables",
            "Set variable",
            "Set, add to or append to a blackboard key",
        )
        .param(
            ParamDoc::new(
                "key",
                ParamKind::Key,
                "The key: `local/x`, `world/<board>/x` or an entity key",
            )
            .with_default(Literal::String("key".into())),
        )
        .param(
            ParamDoc::new("op", ParamKind::Text, "`set` (default), `increment` or `append`")
                .with_default(Literal::String("set".into())),
        )
        .param(ParamDoc::new(
            "value",
            ParamKind::Text,
            "The value written, added or appended (any literal, or a key it is copied from)",
        )),
    );
    docs.insert(
        "logic::EmitEvent",
        TaskDoc::new(
            "Events",
            "Send event",
            "Send a named event to an entity's logic graph (delivered on its next tick)",
        )
        .param(
            ParamDoc::new("event", ParamKind::Text, "The event name")
                .with_default(Literal::String("event".into())),
        )
        .param(target_param()),
    );
    docs.insert(
        "logic::EnableEntity",
        TaskDoc::new("Entities", "Enable entity", "Turn an entity back on").param(target_param()),
    );
    docs.insert(
        "logic::DisableEntity",
        TaskDoc::new(
            "Entities",
            "Disable entity",
            "Turn an entity off (it stops ticking and drawing)",
        )
        .param(target_param()),
    );
    docs.insert(
        "logic::PlaySequence",
        TaskDoc::new(
            "Sequences",
            "Play sequence",
            "Play a sequence on a bound target; its markers come back as sequence-marker events",
        )
        .param(
            ParamDoc::new("sequence", ParamKind::Asset, "The sequence to play")
                .with_default(Literal::String("sequence.seq.ron".into()))
                .with_asset_kind("sequence"),
        )
        .param(target_param())
        .param(ParamDoc::new(
            "bind",
            ParamKind::Text,
            "The binding name the target takes in the sequence (default `target`)",
        ))
        .presentation(),
    );
    docs.insert(
        "logic::StopSequence",
        TaskDoc::new(
            "Sequences",
            "Stop sequence",
            "Stop the sequences this graph started (one, or all)",
        )
        .param(
            ParamDoc::new(
                "sequence",
                ParamKind::Asset,
                "The sequence to stop; empty stops all",
            )
            .with_default(Literal::String("sequence.seq.ron".into()))
            .with_asset_kind("sequence"),
        )
        .presentation(),
    );
    docs.insert(
        "logic::PlayCue",
        TaskDoc::new(
            "Audio",
            "Play cue",
            "Play a sound cue, flat, at a position or on an entity's emitter",
        )
        .param(
            ParamDoc::new("cue", ParamKind::Asset, "The sound cue")
                .with_default(Literal::String("cue.cue.ron".into()))
                .with_asset_kind("cue"),
        )
        .param(ParamDoc::new(
            "target",
            ParamKind::Entity,
            "An entity whose emitter the cue follows; empty plays it flat",
        ))
        .presentation(),
    );
    docs.insert(
        "logic::SetEffectInput",
        TaskDoc::new(
            "Effects",
            "Set effect input",
            "Set an input of an entity's effect to a number or a color, at once or over a blend",
        )
        .param(
            ParamDoc::new("input", ParamKind::Text, "The effect input's name")
                .with_default(Literal::String("input".into())),
        )
        .param(
            ParamDoc::new(
                "value",
                ParamKind::Number,
                "The number it is set to; bind a key that holds a vector to set a color (red, green, blue)",
            )
            .with_default(Literal::Float(1.0)),
        )
        .param(ParamDoc::new(
            "blend_s",
            ParamKind::Number,
            "Seconds a number takes to reach the value, written with a decimal point (default 0.0, at once)",
        ))
        .param(target_param()),
    );
    docs.insert(
        "logic::ClearEffectInput",
        TaskDoc::new(
            "Effects",
            "Clear effect input",
            "Drop the value set while playing: the input goes back to its placed or default value",
        )
        .param(
            ParamDoc::new("input", ParamKind::Text, "The effect input's name")
                .with_default(Literal::String("input".into())),
        )
        .param(target_param()),
    );
    docs.insert(
        "logic::CallLua",
        TaskDoc::new(
            "Scripting",
            "Call Lua",
            "Call a global function of a Lua mod with the other parameters as a table",
        )
        .param(ParamDoc::new("mod", ParamKind::Text, "The Lua mod's id"))
        .param(ParamDoc::new(
            "function",
            ParamKind::Text,
            "The global function to call",
        )),
    );
    docs.insert(
        "rules::AddScore",
        TaskDoc::new(
            "Match rules",
            "Add match score",
            "Add points to a team's or a seat's score",
        )
        .param(
            ParamDoc::new(
                "points",
                ParamKind::Int,
                "The points (negative takes points away)",
            )
            .with_default(Literal::Int(1)),
        )
        .param(ParamDoc::new(
            "team",
            ParamKind::Int,
            "The team whose score changes",
        ))
        .param(ParamDoc::new(
            "seat",
            ParamKind::Int,
            "A seat of that team: its ledger score changes instead",
        ))
        .param(ParamDoc::new(
            "entity",
            ParamKind::Entity,
            "An entity: the score of the seat it holds changes instead",
        )),
    );
    docs.insert(
        "rules::EndMatch",
        TaskDoc::new(
            "Match rules",
            "End match",
            "End the match (or the round) with a winner",
        )
        .param(ParamDoc::new(
            "team",
            ParamKind::Int,
            "The winning team (default 0, none)",
        ))
        .param(ParamDoc::new(
            "reason",
            ParamKind::Text,
            "Why it ended (default `ended`; any end-reason word)",
        )),
    );
    docs.insert(
        "rules::SetTeam",
        TaskDoc::new("Match rules", "Set team", "Move an entity to a team")
            .param(ParamDoc::new("team", ParamKind::Int, "The new team"))
            .param(ParamDoc::new(
                "entity",
                ParamKind::Entity,
                "The entity that moves; empty means this graph's own entity",
            )),
    );
    docs.insert(
        "rules::SetSpawnEnabled",
        TaskDoc::new(
            "Match rules",
            "Set spawn enabled",
            "Take a player start out of spawn selection or put it back",
        )
        .param(ParamDoc::new(
            "entity",
            ParamKind::Entity,
            "The player start; empty means this graph's own entity",
        ))
        .param(ParamDoc::new("on", ParamKind::Bool, "On (default) or off").with_default(Literal::Bool(true))),
    );
    docs.insert(
        "rules::LockObjective",
        TaskDoc::new(
            "Match rules",
            "Lock objective",
            "Lock or unlock an objective on the board",
        )
        .param(ParamDoc::new("id", ParamKind::Int, "The objective's id"))
        .param(
            ParamDoc::new("on", ParamKind::Bool, "Locked (default) or unlocked")
                .with_default(Literal::Bool(true)),
        ),
    );
    docs.insert(
        super::RESOLVE_ENTITY_TASK,
        TaskDoc::new(
            "Entities",
            "Find scene entity",
            "Look up a placed scene entity by its GUID and write it to an entity key",
        )
        .param(ParamDoc::new(
            "guid",
            ParamKind::Text,
            "The entity's stable scene GUID",
        ))
        .param(ParamDoc::new(
            "into",
            ParamKind::Key,
            "The entity key the entity is written to",
        )),
    );
    docs.insert(
        crate::MOVE_TO_TASK,
        TaskDoc::new(
            "Movement",
            "Move to",
            "Move toward the blackboard's move target (its inputs are blackboard keys)",
        ),
    );
    docs
});

/// The engine's doc of `task_path`, for the built-in `logic::*` tasks, the integration actions, the
/// match-rules tasks, `scene.resolve_entity` and the move leaf.
#[must_use]
pub fn engine_task_doc(task_path: &str) -> Option<&'static TaskDoc> {
    ENGINE_DOCS.get(task_path)
}

/// Every engine task doc, by path.
pub fn engine_task_docs() -> impl Iterator<Item = (&'static str, &'static TaskDoc)> {
    ENGINE_DOCS.iter().map(|(path, doc)| (*path, doc))
}

/// The palette label of `task_path`: its doc's label, else the path.
#[must_use]
pub fn task_label<'a>(task_path: &'a str, doc: Option<&'a TaskDoc>) -> &'a str {
    doc.map_or(task_path, |d| d.label.as_str())
}

/// The palette group of `task_path`: its doc's category, else [`UNDOCUMENTED_CATEGORY`].
#[must_use]
pub fn task_category(doc: Option<&TaskDoc>) -> &str {
    doc.map_or(UNDOCUMENTED_CATEGORY, |d| d.category.as_str())
}

fn literal_text(lit: &Literal) -> String {
    match lit {
        Literal::Bool(b) => b.to_string(),
        Literal::Int(i) => i.to_string(),
        Literal::Float(f) => f.to_string(),
        Literal::String(s) => s.clone(),
    }
}

fn binding_text(b: &Binding) -> String {
    match b {
        Binding::Literal(lit) => literal_text(lit),
        Binding::BbRef(key) => key.clone(),
    }
}

fn event_text(event: &LogicEvent) -> String {
    match event {
        LogicEvent::Start => "the graph starts".to_string(),
        LogicEvent::Timer { every_ticks, .. } => format!("every **{every_ticks}** ticks"),
        LogicEvent::BlackboardChanged { key } => format!("`{key}` changes"),
        LogicEvent::EntityEvent(name) => format!("**{name}**"),
        LogicEvent::OnSequenceMarker { sequence, marker } => {
            format!("marker **{marker}** of `{sequence}`")
        }
        LogicEvent::OnNetMessage { message } => format!("net message **{message}**"),
        LogicEvent::InputAction { action } => format!("input **{action}**"),
    }
}

fn op_text(op: CompareOp) -> &'static str {
    match op {
        CompareOp::Lt => "<",
        CompareOp::Le => "<=",
        CompareOp::Gt => ">",
        CompareOp::Ge => ">=",
        CompareOp::Eq => "=",
        CompareOp::Ne => "!=",
    }
}

fn condition_text(c: &Condition) -> Option<String> {
    Some(match c {
        Condition::Always => return None,
        Condition::Key(k) => format!("`{k}`"),
        Condition::Has(k) => format!("`{k}` is set"),
        Condition::Compare { key, op, value } => format!("`{key}` {} {value}", op_text(*op)),
        Condition::Text { key, value } => format!("`{key}` is \"{value}\""),
        Condition::Not(inner) => format!(
            "not ({})",
            condition_text(inner).unwrap_or_else(|| "always".into())
        ),
        Condition::All(items) => {
            let parts: Vec<String> = items.iter().filter_map(condition_text).collect();
            if parts.is_empty() {
                return None;
            }
            parts.join(" and ")
        }
        Condition::Any(items) => {
            let parts: Vec<String> = items.iter().filter_map(condition_text).collect();
            if parts.is_empty() {
                return None;
            }
            format!("({})", parts.join(" or "))
        }
    })
}

/// One action's phrase: its label in bold, then the values of its documented non-target
/// parameters in doc order (an undocumented task shows its path and every `set` value in key
/// order), then "on `<target>`" when it acts on another entity.
fn action_text(action: &ActionDef, doc: Option<&TaskDoc>) -> String {
    let mut out = format!("**{}**", task_label(&action.task, doc));
    let mut values: Vec<String> = Vec::new();
    match doc {
        Some(doc) => {
            for p in &doc.params {
                if p.kind == ParamKind::Entity {
                    continue;
                }
                if let Some(b) = action.set.get(&p.key) {
                    values.push(format!("`{}`", binding_text(b)));
                }
            }
        }
        None => {
            for (k, b) in &action.set {
                if k != "target" {
                    values.push(format!("`{}`", binding_text(b)));
                }
            }
        }
    }
    for v in values {
        out.push(' ');
        out.push_str(&v);
    }
    if let Some(target) = action.set.get("target") {
        out.push_str(&format!(" on `{}`", binding_text(target)));
    }
    out
}

/// The plain-language reading of `rule` (spec 143 § 4.3.5): "When **trigger_enter** and
/// `entity/has_key`, then **Open door**, then **Play cue** `door_open`". `doc_of` resolves a task
/// path to its doc (usually [`crate::BtTaskRegistry::doc`]); undocumented tasks read by path.
#[must_use]
pub fn rule_sentence<'d>(rule: &RuleDef, doc_of: impl Fn(&str) -> Option<&'d TaskDoc>) -> String {
    let mut out = format!("When {}", event_text(&rule.event));
    if let Some(cond) = condition_text(&rule.condition) {
        out.push_str(" and ");
        out.push_str(&cond);
    }
    if rule.actions.is_empty() {
        out.push_str(", do nothing");
    }
    for action in &rule.actions {
        out.push_str(", then ");
        out.push_str(&action_text(action, doc_of(&action.task)));
    }
    out
}

/// Checks a typed parameter value against `doc` (the `set_action_param` edit op): the key must be
/// documented and the literal must fit its kind.
///
/// # Errors
///
/// `(code, message)`: `unknown_param` for a key the doc does not list, `param_type` for a literal
/// that does not fit (any literal for an entity parameter, which binds from a key).
pub fn check_param(
    task: &str,
    doc: &TaskDoc,
    key: &str,
    value: &Literal,
) -> Result<(), (&'static str, String)> {
    let Some(param) = doc.param_doc(key) else {
        let known: Vec<&str> = doc.params.iter().map(|p| p.key.as_str()).collect();
        return Err((
            "unknown_param",
            format!(
                "{task} has no documented parameter {key:?} (it has: {})",
                known.join(", ")
            ),
        ));
    };
    if param.kind.accepts(value) {
        return Ok(());
    }
    let hint = if param.kind == ParamKind::Entity {
        "; bind an entity with set_binding and a BbRef such as \"event/other\""
    } else {
        ""
    };
    Err((
        "param_type",
        format!(
            "{task} parameter {key:?} is {}, not {}{hint}",
            param.kind.name(),
            literal_kind(value)
        ),
    ))
}

fn literal_kind(value: &Literal) -> &'static str {
    match value {
        Literal::Bool(_) => "a bool",
        Literal::Int(_) => "an int",
        Literal::Float(_) => "a float",
        Literal::String(_) => "a string",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_engine_logic_and_rules_task_has_a_doc() {
        let mut paths: Vec<&str> = super::super::BUILTIN_TASKS.to_vec();
        paths.extend(super::super::INTEGRATION_ACTIONS.iter().map(|t| t.task));
        paths.extend(super::super::ENGINE_TASKS.iter().map(|(p, _)| *p));
        for path in paths {
            let doc = engine_task_doc(path).unwrap_or_else(|| panic!("{path} has no doc"));
            assert!(!doc.label.is_empty() && !doc.category.is_empty(), "{path}");
        }
        // The template's presentation marks agree with the docs.
        for t in &super::super::INTEGRATION_ACTIONS {
            assert_eq!(
                engine_task_doc(t.task).map(|d| d.presentation),
                Some(t.presentation),
                "{}",
                t.task
            );
        }
    }

    #[test]
    fn a_sentence_reads_the_event_condition_and_actions() {
        let rule = RuleDef {
            name: "open".into(),
            event: LogicEvent::EntityEvent("trigger_enter".into()),
            priority: 0,
            cooldown_ticks: 0,
            condition: Condition::Key("entity/has_key".into()),
            actions: vec![
                ActionDef {
                    task: "game::OpenDoor".into(),
                    set: BTreeMap::new(),
                },
                ActionDef {
                    task: "logic::PlayCue".into(),
                    set: [(
                        "cue".to_string(),
                        Binding::Literal(Literal::String("door_open".into())),
                    )]
                    .into_iter()
                    .collect(),
                },
            ],
        };
        let mut open = TaskDoc::new("Doors", "Open door", "Opens it");
        open.params.clear();
        let sentence = rule_sentence(&rule, |path| {
            if path == "game::OpenDoor" {
                // Leaked so the closure can hand out a `'static` doc in the test.
                Some(&*Box::leak(Box::new(open.clone())))
            } else {
                engine_task_doc(path)
            }
        });
        assert_eq!(
            sentence,
            "When **trigger_enter** and `entity/has_key`, then **Open door**, then **Play cue** `door_open`"
        );
    }

    #[test]
    fn check_param_refuses_unknown_keys_and_wrong_types() {
        let doc = engine_task_doc("rules::AddScore").expect("doc");
        assert!(check_param("rules::AddScore", doc, "points", &Literal::Int(5)).is_ok());
        assert_eq!(
            check_param("rules::AddScore", doc, "points", &Literal::String("five".into())).map_err(|e| e.0),
            Err("param_type")
        );
        assert_eq!(
            check_param("rules::AddScore", doc, "nope", &Literal::Int(1)).map_err(|e| e.0),
            Err("unknown_param")
        );
        assert_eq!(
            check_param("rules::AddScore", doc, "entity", &Literal::Int(1)).map_err(|e| e.0),
            Err("param_type")
        );
    }
}
