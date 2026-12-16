// SPDX-License-Identifier: MPL-2.0
//! The integration actions' palette templates (spec 102 § 13 P3, ADR-10294): the task paths the
//! umbrella crate's `regia::logic_bridge` registers for the sequencer and audio cues, with the
//! parameters a new action node starts with. Plain data: `regia_ai` gains no sequencer or audio
//! dependency, and the editor palette lists these actions even where no game registry is loaded.

use std::collections::BTreeMap;

use super::def::Binding;
use crate::state_tree::Literal;

/// One integration action a palette offers: its task path, whether it only drives local sight and
/// sound (spec 102 § 8), a one-line summary, and the `set` entries a new node starts with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogicActionTemplate {
    /// The task path the bridge registers (`logic::PlaySequence`).
    pub task: &'static str,
    /// A presentation action (runs on proxies; sim actions do not).
    pub presentation: bool,
    /// One line for palettes and tooltips.
    pub summary: &'static str,
    /// The parameters a new node starts with, as `(key, placeholder string literal)`.
    pub params: &'static [(&'static str, &'static str)],
}

impl LogicActionTemplate {
    /// The template's parameters as `set` bindings (string literals).
    #[must_use]
    pub fn set(&self) -> BTreeMap<String, Binding> {
        self.params
            .iter()
            .map(|(k, v)| {
                (
                    (*k).to_string(),
                    Binding::Literal(Literal::String((*v).to_string())),
                )
            })
            .collect()
    }
}

/// The sequencer and audio-cue actions of `regia::logic_bridge` (feature `logic` + `client`), in
/// palette order. Optional parameters the bridge also reads: `target` (an entity; default the
/// graph's entity) and `bind` (default `"target"`) for `PlaySequence`; `target` (an entity whose
/// emitter the cue follows) or `at` (a world position) for `PlayCue`.
pub const INTEGRATION_ACTIONS: [LogicActionTemplate; 3] = [
    LogicActionTemplate {
        task: "logic::PlaySequence",
        presentation: true,
        summary: "Play a sequence on a bound target; its markers come back as sequence-marker events",
        params: &[("sequence", "sequence.seq.ron")],
    },
    LogicActionTemplate {
        task: "logic::StopSequence",
        presentation: true,
        summary: "Stop the sequences this graph started (one name, or all)",
        params: &[("sequence", "sequence.seq.ron")],
    },
    LogicActionTemplate {
        task: "logic::PlayCue",
        presentation: true,
        summary: "Play a sound cue, flat, at a position or on an entity's emitter",
        params: &[("cue", "cue.cue.ron")],
    },
];

/// The other task paths the engine's plugins register, `(path, parameters)`: the blackboard-driven
/// move leaf `crate::AiPlugin` registers ([`crate::MOVE_TO_TASK`], ADR-8293; its inputs are
/// blackboard keys, not parameters), its scene entity reference action
/// ([`super::RESOLVE_ENTITY_TASK`], ADR-14363), and from `regia::logic_bridge::register_tasks` the Lua call
/// action (feature `lua`) and the match-rules tasks. An editor that does not run those plugins knows
/// them by this list; a test in the umbrella crate checks it against a registry they filled.
pub const ENGINE_TASKS: [(&str, &[&str]); 10] = [
    (crate::MOVE_TO_TASK, &[]),
    (super::RESOLVE_ENTITY_TASK, &["guid", "into"]),
    ("logic::CallLua", &["mod", "function"]),
    ("rules::AddScore", &["points", "team", "seat", "entity"]),
    ("rules::EndMatch", &["team", "reason"]),
    ("rules::SetTeam", &["team", "entity"]),
    ("rules::SetSpawnEnabled", &["entity", "on"]),
    ("rules::LockObjective", &["id", "on"]),
    ("logic::SetEffectInput", &["input", "value", "blend_s", "target"]),
    ("logic::ClearEffectInput", &["input", "target"]),
];

/// The integration template for `task`, if it is one.
#[must_use]
pub fn integration_action(task: &str) -> Option<&'static LogicActionTemplate> {
    INTEGRATION_ACTIONS.iter().find(|t| t.task == task)
}

/// Stands in for an integration task where only the task path matters (`logic_edit::validate`
/// without a game registry): never ticked by a running graph, it fails if it ever is.
struct UncheckedIntegration;

impl crate::BtTask for UncheckedIntegration {
    fn tick(&mut self, _ctx: &mut crate::BtContext<'_>) -> crate::BtStatus {
        crate::BtStatus::Failure
    }
}

/// A registry that knows only the integration task paths (with their presentation marks), for
/// checking a document where no game registry is loaded: the editor never loads the bridge, so its
/// actions are known there the way the built-in `logic::*` tasks are.
pub(crate) fn integration_stub_registry() -> crate::BtTaskRegistry {
    let mut registry = crate::BtTaskRegistry::default();
    for template in &INTEGRATION_ACTIONS {
        registry.register_factory(template.task, || Box::new(UncheckedIntegration));
        if template.presentation {
            registry.mark_presentation(template.task);
        }
    }
    registry
}

/// [`integration_stub_registry`] plus a stand-in for each path of `known` (task paths a caller
/// found declared elsewhere, such as the editor's scan of the game code): only the path is checked.
pub(crate) fn known_task_registry<'a>(known: impl IntoIterator<Item = &'a str>) -> crate::BtTaskRegistry {
    let mut registry = integration_stub_registry();
    for path in known {
        if registry.construct(path).is_none() {
            registry.register_factory(path, || Box::new(UncheckedIntegration));
        }
    }
    registry
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use crate::logic_edit::{LogicGraphDoc, LogicSeverity, validate};

    const DOC: &str = r#"LogicGraphDef(
  format_version: 1,
  rules: [
    ( name: "creaked",
      event: OnSequenceMarker(sequence: "door.seq.ron", marker: "creak"),
      actions: [ ( task: "logic::PlayCue", set: { "cue": Literal(String("creak.cue.ron")) } ) ]),
    ( name: "open",
      event: InputAction(action: "interact"),
      actions: [
        ( task: "logic::PlaySequence", set: { "sequence": Literal(String("door.seq.ron")) } ),
        ( task: "logic::StopSequence", set: { "sequence": Literal(String("door.seq.ron")) } ),
      ]),
    ( name: "custom", event: Start, actions: [ ( task: "game::Custom", set: {} ) ]),
  ],
)"#;

    /// Without a game registry the integration actions validate as the built-ins do, another task
    /// path stays an `unknown_task` warning, and a loaded registry without the bridge still
    /// refuses them (an error, as for any unregistered task).
    #[test]
    fn validation_without_a_registry_knows_the_integration_actions() {
        let doc = LogicGraphDoc::from_ron(DOC, &BTreeMap::new()).expect("parses");
        let issues = validate(&doc, None);
        let rules: Vec<(&str, &str, LogicSeverity)> = issues
            .iter()
            .map(|i| (i.rule.as_deref().unwrap_or(""), i.code, i.severity))
            .collect();
        assert_eq!(
            rules,
            vec![("custom", "unknown_task", LogicSeverity::Warning)],
            "{issues:?}"
        );
        // An empty registry is no registry.
        assert_eq!(validate(&doc, Some(&crate::BtTaskRegistry::default())), issues);

        let mut game = crate::BtTaskRegistry::default();
        game.register_factory("game::Custom", || Box::new(super::UncheckedIntegration));
        let issues = validate(&doc, Some(&game));
        let rules: Vec<(&str, &str, LogicSeverity)> = issues
            .iter()
            .map(|i| (i.rule.as_deref().unwrap_or(""), i.code, i.severity))
            .collect();
        assert_eq!(
            rules,
            vec![
                ("creaked", "unknown_task", LogicSeverity::Error),
                ("open", "unknown_task", LogicSeverity::Error),
            ],
            "{issues:?}"
        );
    }
}
