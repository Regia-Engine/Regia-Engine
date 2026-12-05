# Goal-oriented action planning (GOAP)

<!-- index: GOAP -->
<!-- index: World state -->
<!-- index: Planner -->

`regia_ai::goap` is a planner for agents that choose *what to do next* by chaining actions:
give it the actions an agent can perform (each with preconditions, effects and a cost), the
world as it is now, and a goal as a partial description of the world as it should be. It
returns a minimum-cost sequence of actions that reaches the goal, or says why it cannot.
The formulation is Jeff Orkin's GOAP ("Three States and a Plan", GDC 2006); see
`docs/provenance.md` for the sources. GOAP has no spec file of its own. It ships beside the
behavior trees in [spec 22](../../docs/specs/22-tier2.md). It plans action names. It does not
apply damage, play montages, or move the body. A tree leaf or a character step does that. See
[Combat and abilities](../how-to/play/combat-abilities.md).

GOAP complements behavior trees: a tree decides *that* the agent wants a table, the planner
works out *how* (fetch an axe, chop, craft — or the expensive stick-collecting fallback when
no axe exists), and tree leaf tasks execute the plan steps by action name.

## World state and facts

A `WorldState` is a fixed-size snapshot: up to 128 boolean facts (`MAX_BOOL_FACTS`, a
two-word bitset) plus up to 16 small integer facts (`MAX_INT_FACTS`, counts, resource
amounts). Facts are addressed by index; the meaning of each index is your game's convention.
A consistent bijection of the used boolean and integer indices preserves a planning problem:
relabel the start state, partial goal, and every action precondition and effect together. A
unique minimum-cost plan then keeps the same action-name sequence and cost, and its final state
maps back through the inverse bijection. Equal-cost alternatives need only preserve plan cost
and validity; tie order is deterministic for a fixed action declaration order, not invariant to
fact indices. Successful cache entries remain specific to the start state, goal and options.
A `FactTable` maps blackboard key names to fact indices once, then snapshots a `Blackboard`
into a `WorldState` to plan from (and can write a simulated state back):

```rust
use regia_ai::Blackboard;
use regia_ai::goap::{FactTable, WorldState};

fn snapshot_facts(blackboard: &Blackboard) -> WorldState {
    let mut facts = FactTable::new();
    let _has_axe = facts.add_bool("has_axe").expect("under the 128-fact limit");
    let _wood = facts.add_int("wood").expect("under the 16-fact limit");
    // Later, per planning request:
    facts.snapshot(blackboard)
}
```

Out-of-range fact indices never panic anywhere in the module: reads return the default
(`false` / `0`). Boolean builders and `Goal` ignore an index at or past the table (128 boolean
facts, 16 integer facts). An action's integer precondition or effect at or past 16 is stored, and
`Planner::plan` and `Planner::try_new` return `PlanError::InvalidAction` for that action.

## Actions, goals, planning

```rust
use regia_ai::goap::{Action, Goal, Plan, PlanError, PlanOptions, Planner, WorldState};

fn plan_for_planks() -> Result<Plan, PlanError> {
    // Fact indices: 0 = has_axe, 1 = has_wood, 2 = has_planks.
    let planner = Planner::new(vec![
        Action::new("pick_up_axe", 1.0).sets(0, true),
        Action::new("chop_tree", 2.0).requires(0, true).sets(1, true),
        Action::new("saw_planks", 1.0).requires(1, true).sets(2, true),
    ]);
    let start = WorldState::new();
    let goal = Goal::new().require(2, true);
    let plan = planner.plan(&start, &goal, &PlanOptions::default())?;
    for step in plan.steps() {
        // step.name, step.action_index, step.cost
        let _ = step;
    }
    Ok(plan)
}
```

- An `Action` has boolean preconditions/effects (`requires` / `sets`), optional integer
  preconditions (`requires_int` with an `IntCondition`) and effects (`sets_int` /
  `adds_int`, saturating), and a static cost — or a dynamic cost callback
  (`with_dynamic_cost`) for state-dependent pricing (a shortcut that is only cheap while a
  gate is open). The callback must be a pure, deterministic function of the state returning
  a finite, non-negative cost.
- A `Goal` is partial: only the facts it mentions must match. Per-fact weights
  (`with_weight`, `require_int_weighted`) shape the search heuristic only, never success.
- `Planner::plan` runs a forward A* search with an admissible heuristic (the weighted count
  of unsatisfied goal facts, scaled so it never overestimates), so the returned plan has
  minimum total cost. Ties break deterministically in action-declaration order: the same
  request always returns the same plan.
- Errors are `PlanError::NoPlan` (goal unreachable), `PlanError::LimitReached` (the
  `PlanOptions` node or depth budget ran out first — a plan may still exist) and
  `PlanError::InvalidAction` (empty action name, negative/non-finite cost including from a
  dynamic callback, integer fact out of range). `Planner::try_new` rejects a malformed
  action set at build time. A start state that already satisfies the goal is an empty plan,
  not an error.

`PlanOptions` sets the node budget (`max_nodes`, default 10 000), the plan length cap
(`max_depth`, default 64), the heuristic weight (`1.0` optimal; `0.0` is Dijkstra; above
`1.0` is faster weighted A* with bounded suboptimality) and whether to use the planner's
plan cache. Successful plans are cached by (state, goal, options); `Plan::cache_hit` tells
you a plan came from the cache, and adding an action clears it.

## Executing and replanning

Plans go stale: the axe breaks, another agent takes the wood. Before running each step (or
when the world changes), re-validate the remaining suffix against the current state:

```rust,wrap
# use regia_ai::goap::{Action, Goal, PlanOptions, Planner, WorldState};
# let planner = Planner::new(vec![
#     Action::new("pick_up_axe", 1.0).sets(0, true),
#     Action::new("chop_tree", 2.0).requires(0, true).sets(1, true),
#     Action::new("saw_planks", 1.0).requires(1, true).sets(2, true),
# ]);
# let current_state = WorldState::new();
# let goal = Goal::new().require(2, true);
# let options = PlanOptions::default();
# let plan = planner.plan(&current_state, &goal, &options)?;
# let next_step = 0;
let verdict = plan.validate_remaining(&current_state, next_step);
if !verdict.is_valid() {
    // verdict.first_invalid_step names the step whose preconditions stopped holding.
    let plan = planner.replan(&plan, &current_state, next_step, &goal, &options)?;
}
```

`Plan::validate(&state)` is the whole-plan form. `Planner::replan` keeps the still-valid
suffix unchanged (so an agent does not jitter between equal routes) and only searches
afresh when a precondition actually stopped holding, the suffix no longer reaches the
goal, or the goal changed. `Plan::simulate` gives the state a suffix would reach, which is
handy for debugging and editor previews.

## Limits, ties and cost

- **Depth limit.** `max_depth` is exact: if any plan of at most `max_depth` steps exists, the
  cheapest such plan is returned (within the node budget), even when a cheaper but longer
  plan exists. `LimitReached` from the depth limit means the search ran out of room, not
  that no plan exists.
- **Ties.** Between plans of equal cost, a path with fewer steps to the same state is kept;
  among equal-cost, equal-length plans the earlier-declared actions win. The result never
  depends on hash order or timing.
- **Threads.** `Planner`, `Plan`, `Goal` and `FactTable` are `Send + Sync`, so a planner can
  live in a component or resource; the plan cache is behind a lock.
- **Search effort.** The heuristic counts unsatisfied goal facts, which guides the search
  well when each action changes a few goal facts and poorly in dense domains where many
  actions touch many facts. On a seeded 128-fact, 60-action domain, goals reachable in 4
  actions expand a median of 540 nodes (worst of 20 seeds about 13 000), goals reachable
  in 6 actions a median of 6 700 (worst about 196 000). Keep action sets small per agent,
  keep `max_nodes` as a budget, and treat `LimitReached` as "replan later or fall back".

## On entities: `GoapAgent`

`GoapPlugin` (opt-in, ADR-2565) runs a planner per entity. Build the `Planner` once and share it between agents of a kind; its
plan cache is shared with it. The agent needs a `Blackboard`, which is where its facts come from:

```rust
use std::sync::Arc;

use regia_ai::goap::{Action, FactTable, Goal, Planner};
use regia_ai::{Blackboard, GoapAgent};

fn guard_agent() -> (GoapAgent, Blackboard) {
    let mut facts = FactTable::new();
    let has_wood = facts.add_bool("has_wood").unwrap_or_default();
    let has_table = facts.add_bool("has_table").unwrap_or_default();
    let planner = Arc::new(Planner::new(vec![
        Action::new("gather", 1.0).sets(has_wood, true),
        Action::new("craft", 1.0).requires(has_wood, true).sets(has_table, true),
    ]));
    let goal = Goal::new().require(has_table, true);
    (GoapAgent::new(planner, facts, goal), Blackboard::new())
}
```

Add `GoapPlugin` and spawn both on the entity. Each fixed step in `GoapStep`, before `AiStep`, an agent whose blackboard changed:

1. takes a finished search's result, exactly `GoapSettings::plan_latency_ticks` steps after it started;
2. reads its facts from the blackboard;
3. advances past each step whose effects now hold;
4. searches again when a remaining precondition no longer holds or the goal moved.

The planner does not run actions: game code does. Read the action name from the blackboard key `goap_action`
(`GoapAgent::action_key`), for example from a behavior-tree leaf, and write the effect's fact when the work is done. A valid plan
is kept when a cheaper one appears unless `replan_on_any_change` is set. `GoapAgent::set_goal` changes the goal.

**Budget.** A search stops after `options.max_nodes` expanded nodes (default 2 000) with `limit_reached`, and
`GoapSettings::max_plans_per_tick` limits how many start per step. A search that failed is not repeated until the facts or the
goal change, since it would fail the same way; call `GoapAgent::retry` after raising the budget.

**Determinism.** A search runs on the async compute pool, but its result is taken at a fixed step, never earlier. If the pool has
not finished it by then, the same search runs on the fixed step's thread, bounded by the budget, and gives the same plan. Two runs
replan on the same steps and get the same plans on any machine. Raise `plan_latency_ticks` if `GoapStats::searches_run_inline`
climbs.

`GoapStatus` is the reflected view (`state`, `steps`, `next_step`, `total_cost`, `replans`, `error`). The agent method
`ai.goap_plan` shows the whole plan (it answers `ai_goap_unavailable` without `GoapPlugin`): see
[AI perception](../agents/ai-perception.md).

## Authoring GOAP in RON and the editor

You do not need Rust code to author a planner. A `.goap.ron` file under `assets/` declares the facts, the actions
and the goals by name (format `ai-goap`, version 1; the full schema is `docs/formats/ai-goap.md`):

```ron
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
        (name: "chop", cost: 2.0, requires: [Is("has_axe", true)], effects: [Add("wood", 2)], leaf: Some("game::Chop")),
        (name: "gather_sticks", cost: 3.5, effects: [Add("wood", 1)]),
        (name: "craft_table", cost: 1.0, requires: [Int("wood", Ge, 2)],
         effects: [Set("has_table", true), Add("wood", -2)]),
    ],
    goals: [(name: "table", priority: 2.0, conditions: [Is("has_table", true)])],
)
```

- A fact's name is also the blackboard key the agent reads. `Bool` facts read `BbValue::Bool`; `Int` facts read a
  number clamped to the `i32` range. At most 128 `Bool` and 16 `Int` facts.
- A condition is `Is(fact, bool)` or `Int(fact, Eq | Ne | Lt | Le | Gt | Ge, value)`. An effect is
  `Set(fact, bool)`, `SetInt(fact, value)` or `Add(fact, delta)`.
- `leaf` names the behavior-tree or state-tree task that runs the action. `GoapAgent::current_leaf` returns it for
  the current step, next to the action name in `goap_action`.
- A goal has a `priority` and optional heuristic `weights` per fact. Weights change how the search orders its work,
  never what counts as reaching the goal.

Spawn the agent from the file instead of building the planner in code:

```rust
use regia_ai::{Blackboard, GoapAgent};

fn woodcutter() -> (GoapAgent, Blackboard) {
    // An empty goal name: work toward the highest-priority goal the facts do not satisfy.
    (GoapAgent::from_path("ai/woodcutter.goap.ron", ""), Blackboard::new())
}
```

`GoapPlugin` reads the file on the first fixed step after the agent appears. When you save the file, the agents on
it rebind on the next frame and plan again on the next fixed step. A file that does not load keeps the agents on the
last good version, and `GoapDefs::slot(path).error` says why (`unknown_fact`, `duplicate_name`, `too_many`,
`bad_cost`, `fact_kind_mismatch`, `parse`, `newer_version`, ...). The file plans exactly like the same planner built
in code: facts of each kind are numbered in declaration order, and actions keep their order, which breaks ties
between equal-cost plans.

**In the editor.** **View ▸ Panels ▸ GOAP** (or the palette command `window.open_goap`, or a double click on a
`.goap.ron` in the content browser) opens the GOAP editor. Type a path and click **Open**, or click
**New .goap.ron**.

1. **Facts** lists the fact table. Rename a fact and every condition, effect and weight that uses it follows.
   Change its kind, remove it, or type a name and click **Add fact** (tick **integer** for an `Int` fact).
2. **Actions** lists the actions with their costs. Pick one to edit its name, cost and leaf. Its preconditions and
   effects are chips: click **x** on a chip to remove it, or pick a fact and a value under the chips and click
   **Add condition** or **Add effect**. For an integer fact pick a comparison, or tick **add** for an effect that adds.
   **Up** and **Down** change the order.
3. **Goals** lists the goals with their priorities. Pick one to edit its name, priority, conditions and weights.
4. **Plan from state** has one box per fact. Set the start state, pick a goal (or leave it on "by priority") and
   read the plan the runtime planner finds: its steps, each step's cost and leaf, and the total cost. It plans
   again whenever you change the file, the state or the goal.

The editor refuses a change the game would refuse (a negative cost, two actions with one name, a condition on a
fact the table does not declare) and says why in red. **Save** is one undo step away from every edit: **Undo** in
the toolbar, Ctrl+Z, or `editor.undo`. Agents drive the same panel with `editor.goap_open`, `editor.goap_state`,
`editor.goap_edit`, `editor.goap_preview` and `editor.goap_save`, and check any file with `ai.goap_validate`: see
[GOAP editor (agents)](../agents/goap-editor.md).
