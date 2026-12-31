# Gameplay kit (agents)

The **gameplay kit** (`regia_kit`, re-exported as `regia::kit` with the `kit` Cargo feature) is a set
of ready-made components that make a scene playable through [logic graph](logic-graph.md) rules:
movers, trigger volumes, health and damage, pickups and inventories, countdowns, and the game's
score, lives and won/lost state. Each component raises named events into the logic graph on its
entity, and every kit action is a `kit::` task a rule can run. Add `regia_kit::KitPlugin` (after
`AiPlugin`) to turn it on.

The kit runs in `FixedUpdate` in the `KitStep` set, after physics and before the logic graphs, so a
rule sees an event the same step it is raised. Kit actions are deterministic (fixed-step time, no
wall clock, entity-bit order).

## Components

| Component | What it does | Events it raises |
|---|---|---|
| `KitInputMap` | Marks a player; reads its move and jump actions into `KitMoveInput`; mirrors each `mirrored` action into the entity key `input/<action>` | — |
| `KitMover3d` | A kinematic character mover (`FirstPerson`, `ThirdPerson` or `TopDown`; `speed`, `jump`, `gravity`) driven by `KitMoveInput`; stands on physics colliders or the `KitSettings::ground_plane` | `landed` (`event/amount` = landing speed), `jumped`, `fell_out` (below `KitSettings::fell_out_y`) |
| `KitCameraFollow` | Moves the camera toward its target plus an offset (presentation; `Update`) | — |
| `KitTrigger` | A sphere or box (3D) or a circle or rectangle (2D, in the XY plane) volume; `filter` is `Player`, `Team(n)` or `Tag(name)` | `trigger_enter`, `trigger_exit` (`event/other` = the entity) |
| `KitHealth` | `max`, `team`, `invulnerable_s`; mirrors `health` into the entity board | `damaged` (`event/other` = source, `event/amount` = damage), `healed`, `died` |
| `KitDamageOnTouch` + `KitHitbox` | Damages other teams' health entities its hitbox touches | (the target raises `damaged` / `died`) |
| `KitPickup` | `item`, `amount`, `respawn_s` (0 = never) | `collected` on the pickup (`event/other` = collector, `event/amount` = amount) |
| `KitInventory` | Item counts; mirrors `items/<item>` into the entity board | `picked_up` on the collector (`event/other` = pickup) |
| `KitGameState` (resource) | `score`, `lives`, `state` (`Running`, `Paused`, `Won`, `Lost`); mirrored into the `game` world board | `game_won`, `game_lost` (on every graph with a rule on them) |
| `KitCountdowns` (resource) | Named countdowns, mirrored into `world/game/<key>` | `timer_done` on the owner (`event/value` = the key) |

Condition keys: `entity/grounded`, `entity/health`, `entity/items/<item>`, `entity/input/<action>`,
`world/game/score`, `world/game/lives`, `world/game/state` and `world/game/<countdown key>`.

## Tasks

Every task takes an optional `target` (an entity; default: the graph's own entity). Numbers accept
`Int` or `Float`; flags accept `Bool` or a nonzero `Int`. Each has a public function in
`regia_kit::api` with the same behavior.

| Task | Parameters | What it does |
|---|---|---|
| `kit::SetInputEnabled` | `enabled` | Turns a player's input reading on or off |
| `kit::SetMoveEnabled` | `enabled` | Turns a mover on or off |
| `kit::SetSpeed` | `speed` | Sets a mover's walk speed |
| `kit::Teleport` | `to` (Vec3 or entity) or `x`, `y`, `z` | Moves the target and clears its velocity |
| `kit::Launch` | `x`, `y`, `z` | Adds a velocity to a mover (a jump pad, a knockback); the horizontal part lasts until it lands |
| `kit::MoveTo` | `to` or `x`, `y`, `z`; `speed` | Walks toward a point; runs over several steps until it arrives |
| `kit::FacePoint` | `to` or `x`, `y`, `z` | Turns the target to face a point (yaw only) |
| `kit::SetTriggerEnabled` | `enabled` | Turns a trigger on or off |
| `kit::Damage` | `amount`, `source` | Damages a `KitHealth` (refused while invulnerable or dead) |
| `kit::Heal` | `amount` | Heals up to `max` (not when dead) |
| `kit::SetHealth` | `value` | Sets health; above zero revives |
| `kit::Kill` | `source` | Sets health to zero and raises `died` |
| `kit::GiveItem` | `item`, `amount` | Adds items to a `KitInventory` |
| `kit::TakeItem` | `item`, `amount` | Removes items; fails when there are too few |
| `kit::Wait` | `seconds` | Waits in fixed-step time (does not advance while paused) |
| `kit::StartCountdown` | `key`, `seconds` | Starts or restarts a named countdown owned by the graph's entity |
| `kit::StopCountdown` | `key` | Stops a countdown without raising `timer_done` |
| `kit::AddScore` | `amount` | Adds to the score (negative subtracts) |
| `kit::AddLives` | `amount` | Adds to the lives |
| `kit::Win` | — | Sets the state to `Won` and raises `game_won` |
| `kit::Lose` | — | Sets the state to `Lost` and raises `game_lost` |
| `kit::Pause` | `paused` | Pauses or resumes the game state (every kit system and `kit::Wait` stop while paused) |

## Example rules

```ron
(format_version: 3, rules: [
    (name: "spikes", event: EntityEvent("trigger_enter"), actions: [
        (task: "kit::Damage", set: { "amount": Literal(Float(25.0)), "target": BbRef("event/other") }),
    ]),
    (name: "coin", event: EntityEvent("collected"), actions: [
        (task: "kit::AddScore", set: { "amount": Literal(Int(1)) }),
    ]),
])
```

## Agent surface

- `play.wait_until` reads the kit's game state as a resource predicate:
  `{ "resource": "KitGameState", "path": "score", "op": "gte", "value": 5 }`. Any resource registered
  with `#[reflect(Resource)]` works the same way by short or full type path.
- `logic.world { "board": "game" }` shows the mirrored score, lives, state and countdowns.
- `scene.get_entity` shows each kit component's reflected fields (`KitHealth.current`,
  `KitInventory.items`, `KitTrigger.inside`).
- `regia_kit::kit_event_sources()` lists each component's events for an editor's "+ Rule" menu.

## Performance

With no event firing, a kit step allocates nothing (`cargo test -p regia_kit --test kit_alloc`).
Each delivered event owns its name (one allocation), and an inventory count change writes its
`items/<item>` key. Every kit system has a `tracing` span (`kit.*`).
