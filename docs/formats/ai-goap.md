# .goap.ron: GOAP definition (v1)

Gap BA-1. Code: `regia_ai::goap_asset` (`GoapDef`, `GoapAsset`, `GoapDefs`, `load_goap_definition`). Guide:
`book/user-guide/goap.md` ("Authoring GOAP in RON and the editor") and `book/agents/goap-editor.md`. Registry
name `ai-goap`. Version 1 is new: there is no migrator and `regia upgrade-project` has nothing to rewrite (the
version is registered so a version 2 can migrate). The `format_version` is read before the typed parse: above 1
is refused as `newer_version`, 0 as `unsupported_version`.

A file is the data a game would otherwise write in code with `regia_ai::goap::{Action, Goal, Planner,
FactTable}`. `GoapDef::compile` builds exactly that planner and fact table; the runtime types are unchanged.
The asset pipeline cooks the file (importer `goap`, type path `regia_ai::goap_asset::GoapDef`, registry tag
`kind: goap`) to its canonical text after the same checks, so a file that would be refused at load fails the
cook. `GoapPlugin` reads a `.goap.ron` for every `GoapAgent::from_path(path, goal)` and reloads it when the
source changes; agents on the file replan on the next fixed step.

## Schema

```
GoapDef {
    format_version: u32,              // 1
    name: String = "",                // free text
    facts: [GoapFactDef] = [],        // the fact table
    actions: [GoapActionDef] = [],    // at most 256, declaration order is the tie-break order
    goals: [GoapGoalDef] = [],        // at most 64
}
GoapFactDef {
    name: String,                     // unique among facts, non-empty; also the blackboard key
    kind: Bool | Int,                 // at most 128 Bool and 16 Int facts
}
GoapActionDef {
    name: String,                     // unique among actions, non-empty
    cost: f32,                        // finite, at least 0
    requires: [GoapCondDef] = [],     // all must hold
    effects: [GoapEffectDef] = [],    // bool effects assign; int effects apply in order after them
    leaf: Option<String> = None,      // the behavior-tree or state-tree task that runs it; not empty
}
GoapGoalDef {
    name: String,                     // unique among goals, non-empty
    priority: f32 = 0.0,              // finite; higher wins when an agent names no goal
    conditions: [GoapCondDef] = [],
    weights: {String: f32} = {},      // heuristic weight per fact the goal has a condition on; > 0, finite
}
GoapCondDef = Is(fact, bool)          // a Bool fact equals the value
            | Int(fact, Eq | Ne | Lt | Le | Gt | Ge, i32)
GoapEffectDef = Set(fact, bool)       // a Bool fact
              | SetInt(fact, i32)     // an Int fact is assigned
              | Add(fact, i32)        // an Int fact grows (saturating)
```

Unknown fields are refused (`parse`), so a typo never silently drops a list.

## Fact indices

Fact `i` of each kind is the `i`-th fact of that kind in declaration order, whatever the other kind's facts
between them: in `[a: Bool, n: Int, b: Bool]`, `a` is bool fact 0, `b` bool fact 1 and `n` int fact 0. The
`FactTable` the compiler returns maps the names back, and snapshots a blackboard by those names.

## Goals

A `GoapAgent` with a goal name works toward that goal. With an empty name it works toward the highest-priority
goal its facts do not satisfy, ties to the earlier declaration (`GoapAsset::pick_goal`); when every goal holds it
keeps the last one. A weight shapes the search only, never what counts as success (the runtime's
`Goal::with_weight` and `Goal::require_int_weighted`); an unlisted fact weighs 1.

## Checks and codes

In file order: version, names (`empty_name`, `duplicate_name` per list), caps (`too_many`), every condition and
effect names a declared fact (`unknown_fact`) of the right kind (`fact_kind_mismatch`), one list never asks two
values of one Bool fact (`conflicting_condition`), costs (`bad_cost`), priorities (`bad_priority`), weights
(`bad_weight`). Text over 1 MiB is `text_too_large`.

## Example

```
(
    format_version: 1,
    name: "woodcutter",
    facts: [
        (name: "has_axe", kind: Bool),
        (name: "axe_available", kind: Bool),
        (name: "wood", kind: Int),
        (name: "has_table", kind: Bool),
    ],
    actions: [
        (name: "pick_up_axe", cost: 1.0, requires: [Is("axe_available", true)],
         effects: [Set("has_axe", true), Set("axe_available", false)], leaf: Some("game::PickUpAxe")),
        (name: "chop", cost: 2.0, requires: [Is("has_axe", true)], effects: [Add("wood", 2)]),
        (name: "gather_sticks", cost: 3.5, effects: [Add("wood", 1)]),
        (name: "craft_table", cost: 1.0, requires: [Int("wood", Ge, 2)],
         effects: [Set("has_table", true), Add("wood", -2)]),
    ],
    goals: [(name: "table", priority: 2.0, conditions: [Is("has_table", true)])],
)
```

The frozen fixture is `crates/regia_agent/tests/fixtures/format-corpus/ai-goap/v1.ron`; the fuzz target
`ai.goap` reads it.
