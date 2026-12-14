# Wingman plans and mode-bot orders (agents)

[Deterministic squads and mode bots](det-ai-squads.md) describes the two lockstep layers in `regia_detsim::ai`: the
wingman layer (a commander's order turned into per-unit plans) and the mode bots (goal orders for free-for-all,
arena, king of the hill and capture the flag). This page covers the two agent methods that run those functions on
a snapshot you pass in the call (ADR-12576 (1)).

Both methods are stateless and read-only (permission `read`, cost light). They do not read the running world, and
nothing is stored. The handler calls the same function a lockstep game runs (`route` and `mode_orders`), so the same
call answers the same numbers on every host. Use them to check what a squad order or a mode bot will do before you
wire it into a game, or to explain a bot's choice from a logged snapshot.

| Method | Calls | Result |
|---|---|---|
| `ai.wingman_plan` | `regia_detsim::ai::route` | `{ command, stance, plans, missing }` |
| `ai.mode_orders` | `regia_detsim::ai::mode_orders` | `{ mode, orders, dead }` |

## The snapshot

`ai.wingman_plan` takes `world.units`, a list of at most 256 units. Each unit needs `id`, `team` and `pos`
(`[x, y, z]` in meters). Optional fields:

| Field | Default | Meaning |
|---|---|---|
| `yaw` | 0 | Facing in radians; forward is `(sin yaw, cos yaw)` |
| `vel` | `[0, 0, 0]` | Velocity in meters per second (a moving leader's slots lead it) |
| `hull_pct` | 1 | Hull fraction, 0 to 1 |
| `radius` | the engine default | Body radius in meters, above 0 |
| `is_unit` | true | `false` for a structure |
| `on_foot` | false | A pilot out of their vehicle |
| `is_commander` | false | The team's commander hull (`escort_commander` and `follow` resolve to it) |
| `weapons_free` | true | The unit's own fire flag |
| `stance` | `aggressive` | `aggressive`, `defensive` or `hold_fire` |
| `reup` | `none` | `none`, `repair` or `supply`: a Re-up point for its team |

`world.tick` and `world.world_seed` are optional integers (default 0). Ids must be unique. The handler sorts the
units by id, so the order you list them in does not change the answer.

## Plan a wingman order

`command.kind` is one of the 18 kinds below. Each kind's extra fields are in brackets.

| Kind | Fields |
|---|---|
| `follow` | `leader`, `formation?` (`line`, `wedge`, `column` or `loose`; default `wedge`), `close?` (default false) |
| `advance`, `flank`, `regroup` | `leader` |
| `escort` | `leader` |
| `attack_target` | `target` |
| `attack_at_will`, `escort_commander`, `collect_scrap`, `retreat`, `cease_fire`, `weapons_free` | none |
| `hold` | `point?` (default `[0, 0, 0]`: hold where the unit stands; an explicit `[0, 0, 0]` is the same in-place sentinel, so the map origin cannot be named) |
| `defend_point` | `point` |
| `defend_entity` | `entity` |
| `patrol` | `a`, `b`, `toward_b?` (default true) |
| `pickup_pilot` | `pilot` |
| `stance` | `stance` (`aggressive`, `defensive` or `hold_fire`) |

`units` lists the entity ids the order goes to. Slots go to the ids in sorted order, so `[3, 2]` and `[2, 3]` give
the same plans. A repeated id counts once. An id that is not in the snapshot is listed in `missing`.

```json
{"method":"ai.wingman_plan","params":{"world":{"units":[{"id":1,"team":1,"pos":[0.0,0.0,0.0],"is_commander":true},{"id":2,"team":1,"pos":[4.0,0.0,-12.0]},{"id":3,"team":1,"pos":[-4.0,0.0,-12.0]}]},"command":{"kind":"attack_target","target":9},"units":[3,2,7]}}
```

The result has one plan per id in `units` that is also in the snapshot:

```json
{
  "command": "attack_target",
  "stance": null,
  "plans": [
    { "id": 2, "slot": 0, "steer": { "point": [4.0, 0.0, -12.0], "arrive_m": 8.0, "anchor_vel": [0.0, 0.0, 0.0] }, "fire": "target_only", "fire_target": 9, "callout": "engaging", "option_bias": "focus_fire", "report": null },
    { "id": 3, "slot": 1, "steer": { "point": [-4.0, 0.0, -12.0], "arrive_m": 8.0, "anchor_vel": [0.0, 0.0, 0.0] }, "fire": "target_only", "fire_target": 9, "callout": "engaging", "option_bias": "focus_fire", "report": null }
  ],
  "missing": [7]
}
```

Target 9 is not in the snapshot, so each unit holds where it stands (`arrive_m` 8) and may shoot only 9 when it
appears. Id 7 is listed in `missing`. The same snapshot with `{"kind":"follow","leader":1,"formation":"wedge"}` and
`units: [2, 3]` puts unit 2 on the wedge's right arm at `[14, 0, -28]` and unit 3 on its left at `[-14, 0, -28]`
(`arrive_m` 2.5, callout `ack`, option `regroup`, `fire` `weapons_free`).

| Key | Meaning |
|---|---|
| `command` | The `command.kind` you sent |
| `stance` | The stance a `stance` order sets, else `null` |
| `id` | The unit |
| `slot` | Its rank among the sorted ids (its formation slot) |
| `steer` | `{ point, arrive_m, anchor_vel }`: where it goes, how close counts as arrived, and the moving anchor's velocity; `null` when the order does not move it |
| `fire` | `weapons_free`, `cease_fire` or `target_only` |
| `fire_target` | The only entity it may shoot when `fire` is `target_only`, else `null` |
| `callout` | The voice line key (`ack`, `engaging`, ...), or `null` |
| `option_bias` | The tactics option the order favors (`push`, `hold`, `flank`, `focus_fire`, ...), or `null` |
| `report` | The unit's own hull report key (`need_repair` or `hull_critical`), or `null`. The snapshot has no ammo field, so ammo reports never appear here |

A plan is the order, not the motion. The game's `drive` still applies the allied keep-out, the Re-up override (a
unit at 30 % hull walks to its Re-up point under any order) and the friendly-fire check. See
[Deterministic squads and mode bots](det-ai-squads.md#orders-to-plans).

## Order mode bots

`mode` is `ffa`, `arena`, `koth` or `ctf`. `bots` lists at most 256 bots, each with `id`, `team` and `pos`, and
optionally `hull_pct` (default 1), `level` (`easy`, `medium` or `hard`; default `medium`) and `carrying_flag`
(default false). The rest of the snapshot is optional:

| Param | Meaning |
|---|---|
| `contacts` | `[{ id, team, pos }]`: the contacts every bot knows |
| `hill` | `{ min, max, center? }`: the hill volume. Required for `koth`; `center` defaults to the box center |
| `flags` | `[{ team, base, pos?, carrier?, at_base? }]`: one per team for `ctf`; `pos` defaults to `base`, `at_base` to "no carrier" |
| `pickups` | `[[x, y, z]]`: pickup positions, read by `ffa` and `arena` |
| `tick`, `world_seed` | Integers, default 0 |

```json
{"method":"ai.mode_orders","params":{"mode":"koth","bots":[{"id":1,"team":1,"pos":[0.0,0.0,0.0]},{"id":2,"team":2,"pos":[60.0,0.0,0.0]},{"id":3,"team":2,"pos":[70.0,0.0,0.0],"hull_pct":0.0}],"hill":{"min":[25.0,-2.0,-5.0],"max":[35.0,4.0,5.0]}}}
```

```json
{
  "mode": "koth",
  "orders": [
    { "id": 1, "goal": [38.0, 1.0, 0.0], "focus_enemy": null, "koth": "contest", "ctf": null },
    { "id": 2, "goal": [38.0, 1.0, 0.0], "focus_enemy": null, "koth": "contest", "ctf": null }
  ],
  "dead": [3]
}
```

Bot 3 is at hull 0, so it gets no order. Bots 1 and 2 each lead their team, so both contest the hill from the same
ring slot, 8 m from its center (`[30, 1, 0]`) along +x.

| Key | Meaning |
|---|---|
| `mode` | The mode you sent |
| `id` | The bot (orders come in entity-id order) |
| `goal` | The point the bot heads for |
| `focus_enemy` | The contact it focuses, or `null` |
| `koth` | `hold`, `contest` or `rotate` in `koth`, else `null` |
| `ctf` | `attack`, `defend` or `escort` in `ctf`, else `null` |
| `dead` | Bots at `hull_pct` 0: they get no order |

## Errors

| Code | When |
|---|---|
| `bad_params` | A field is missing, has the wrong type, is not finite or is out of range; an id appears twice; more than 256 entries; `koth` without a `hill`; `hill.min` above `hill.max` on an axis. `data.field` names the field (`world.units[1].hull_pct`, `bots`, `hill`, ...). |
| `unknown_command` | `command.kind` is not one of the 18 kinds. `data.known` lists them. |

Both codes are lowercase ASCII with underscores.
