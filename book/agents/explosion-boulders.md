# Thrown rocks

A blast on the ground throws a few large rocks as real rigid bodies
(`regia_framework::explosion::boulders`, ADR-17542). They bounce, roll, come to rest, sleep and stay for the
level's life. A later blast wakes and throws them again. The many small stones stay on the closed-form
path of [mesh debris](debris-impact.md).

`BoulderPlugin` is in no default plugin set. Add it after `PhysicsPlugin` and
[`ExplosionPlugin`](explosion.md). Every `ExplosionEvent` (or `gameplay.explode`) with solid static ground
less than one crater radius under it then throws rocks. An air burst, or a charge too small for a rock of
`min_size_m`, throws none.

```rust,wrap
# use regia_app::prelude::*;
# use regia_framework::explosion::ExplosionPlugin;
# use regia_framework::explosion::boulders::{BoulderPlugin, BoulderSettings};
# use regia_physics::PhysicsPlugin;
# use regia_render::QualityTier;
# let app: &mut App = todo!();
# let tier = QualityTier::High;
app.add_plugins((PhysicsPlugin, ExplosionPlugin, BoulderPlugin));
app.insert_resource(BoulderSettings::for_tier(tier)); // counts for the quality tier
```

## What a blast throws

For a charge of `W` kg the crater is `D = 0.8 W^(1/3)` m across. The largest rock is `0.25 D^0.7` m long and
the `i`-th largest is `i^(-1/3)` of that. Rocks leave at about 45 degrees. Ground near the centre leaves fast
and ground at the rim slowly, and the largest rocks are the slowest. 8 t of TNT gives a 16 m crater, a
largest rock of 1.7 m and 195 rocks over 0.3 m, of which `per_blast` (the largest) are thrown. `docs/provenance.md` names the
sources. The same seed gives the same rocks.

## A later blast

A rock is pushed when the blast front reaches it, not when the charge goes off: 8 t reach a rock at 100 m
after about 0.16 s. The push follows the law of [explosions](explosion.md#the-law) (`radius`, `impulse`,
`falloff`, `occlusion`), and rocks in flight are pushed too. A blast does not push the rocks it throws. With
`occlusion` on, a wall shields a rock, but a bump in the ground does not: the ray may also start one crater
radius above the charge. Every other body is still pushed on the step of the blast.

## The cap

At most `max` rocks exist. A new blast makes room by removing rocks of the oldest blast first and, within a
blast, the farthest from the viewers first. A rock a viewer may see is never removed: the new blast throws
fewer instead (`refused`). The viewers are the scene's cameras. A server or a lockstep game clears
`BoulderViews::follow_cameras` and fills `BoulderViews::views` itself, because removal depends on them. A
[`DebrisBudget`](destruction-debris.md) in the world also caps what each blast throws; the host resets its
frame allowance.

| Level | Tiers | `per_blast` | `max` | `min_size_m` | `small_stones` | `glow_steps` |
|---|---|---|---|---|---|---|
| `cheap` | Mobile, Deck, Very Low, Low | 8 | 24 | 0.4 | 48 | 6 |
| `medium` | Medium | 24 | 96 | 0.3 | 192 | 16 |
| `high` | High (default) | 48 | 200 | 0.3 | 384 | 32 |
| `ultra` | Ultra | 96 | 400 | 0.3 | 768 | 64 |

## Glow

Off by default: debris does not glow (ADR-1497). With `glow` the rocks leave at `start_k` kelvin and cool by
radiation, so a rock twice as long glows twice as long. `hot_share` is how much of the rock is hot. At the
default 0.05 a 1 m rock is dark after about 4 minutes, at 1 (hot right through) after 80. The brightness is
that of a grey body at that temperature, so in daylight only the first seconds show. No flame, no
trail, and the rocks light nothing.

## Who decides

The rule of [explosions](explosion.md): only an authoritative world throws, pushes and removes rocks. A
replica does none of it (`skipped_replica`) and plays only the small stones. **Not replicated:** the rocks,
their poses and velocities, sleep, temperature, removal, and the settings. A game that wants the rocks on its
clients replicates the bodies itself. Rocks are not written to a save either.

## `gameplay.boulders`

`{ level?, per_blast?, max?, min_size_m?, small_stones?, glow_steps?, glow?, start_k?, hot_share?, poses? }`.
Sets what is given, all or nothing, then reports. `level` is `cheap`, `medium`, `high` or `ultra`; other
fields apply on top of it, and it keeps the heat. Settings count from the next blast. `start_k` and
`hot_share` need `glow`. `per_blast: 0` stops new rocks and leaves the ones there.

Result: `{ settings, rocks, asleep, fronts, digest, counts: { thrown, refused, kicked, shielded, removed,
lost, skipped_replica }, poses }`. `fronts` counts blast fronts still on their way to a rock. `digest` (a
decimal string) is equal for equal poses, so two runs with the same seeds can be compared at rest
(`asleep == rocks`). `lost` counts rocks that fell 500 m under their ground. With `poses: true`, `poses` lists
`{ id, blast, entity, size_m, position, speed, asleep, kelvin }`, oldest first.

| Reason | Meaning |
|---|---|
| `bad_boulder_setting` | a value of the wrong type or out of range (`F0002`); nothing changed |
| `no_boulder_plugin` | the app has no `BoulderPlugin` (`F0016`, unsupported) |

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
gameplay.boulders {"level": "high", "max": 200, "glow": true, "poses": false}
```
