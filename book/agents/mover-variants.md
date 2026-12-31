# Choosing a slide mover variant

A body a controller drives moves through a `regia_phys_core::motion::SlideMover`. Two variants share that trait,
the play-area limits and the ground query. Pick one with the `MoverVariant` setting
(`regia_world_geom::compat::wall_push`); the default is `SweptSlide`. ADR-14920.

| Variant | What it does | Use it for |
|---|---|---|
| `SweptSlide` (`regia_phys_core::motion`, default) | Casts the body's shape along its move, gathers the planes it touches and slides along them. It never ends inside a wall and never moves further than its swept path. | Every new character, vehicle or hull. |
| `DiscWallPush` (`regia_world_geom::compat::wall_push`) | Writes the end position. A floor step over the hull wall height sends the hull back to its last position, a hull too wide for a passage is held at the mouth, a ledge keeps the hull's height, the passage walls push its disc off and the passage lid caps it. | A host whose hulls move by exactly these rules and must match them bit for bit. |

`DiscWallPush` keeps three faults that `SweptSlide` fixes:

- **Thin walls.** A fast hull whose move ends past a thin wall goes through it, because only the end disc is pushed.
- **Uncapped push.** The walls push without a cap, so a hull can move further than its speed allows.
- **Snap back.** A hull can be put back at its last position in one tick.

It is therefore off by default and exempt from the no-teleport acceptance number. Use it for controller bodies only,
never for a dynamic body of the soft-step world. It solves no joint and no rigid contact at position level.

## Picking by setting

```text
use regia_world_geom::compat::wall_push::{DiscWallPush, DiscWallPushParams, HullMover, MoverVariant};
use regia_phys_core::motion::{MoverShape, SlideMover, SweptSlide, SweptSlideParams};

let mut mover = HullMover::pick(
    settings.mover,                       // MoverVariant, saved with the host's settings
    || SweptSlide::new(SweptSlideParams::REGIA, MoverShape::sphere(1.0), &world),
    || DiscWallPush::new(DiscWallPushParams::REGIA, Some(&terrain), &tunnels),
);
let outcome = mover.slide(&ground, &mut body);   // ground: CompatSlideGround or any SlideGround
```

`HullMover::pick` builds only the variant it names, and its `slide` matches calling that mover directly, bit for
bit. Both variants apply `MoveLimits` last: the world ceiling first, then `BoundsRule::ClampXZ`, which holds the
end in the play area and removes the speed across its edge. `MoveLimits::NONE` leaves the end unchanged.

## Settings

`DiscWallPushParams::REGIA` holds Regia's own sizes. `DiscWallPushParams::compat_fixture()` and
`GroundPassParams::compat_fixture()` hold the values a compat host uses; contract C11 pins those. Each setting is
documented in the `wall_push` module docs with its place in the step order:

1. Wall rule.
2. Passage hold.
3. Ledge rule.
4. Crest clamp.
5. Passage confine.
6. Move limits.

`fits_passage(radius, PassageRule)` answers whether a hull may enter a passage. `MoverVariant`, every params struct
and `WallPushBody` implement `DetState` and `StateHash`.

## Height-only floor probe

The wall-slide bisection asks for the floor height at many trial positions but uses the tilt at
only a few. `SlideGround::floor_height_after_motion(from, to)` answers the height alone. Its default
is `floor_after_motion(..).0`, so a custom ground keeps working unchanged. The hover ground view
overrides it with `HoverGround::hover_height_after_motion`, which skips the 4x4 footprint gradient
read. The heights are bit-identical to the full probe, so no determinism hash moves.
`floor_and_tilt_after_motion` still serves the tilt samples.

## Agent surface

The mover is host-owned and has no protocol method. A host reports the variant it runs from its own settings and the
`SlideOutcome` of each step: `branch` is `Crease` when the hull was sent back or held, `Slide` when it was pushed, and
`Clear` when it was left alone.

## Tests

- `cargo test -p regia_world_geom --test compat_contract wall_push`: C11. The tests are
  `wall_push_matches_oracle` (100,000 seeded steps, bits), `wall_push_ground_pass_matches_oracle`,
  `wall_push_hull_slide_and_pace_match_oracle`, `wall_push_slide_is_the_hull_step` and
  `wall_push_bounds_apply_last`.
- `cargo test -p regia_world_geom --test wall_push_mover`. The tests are:
  - `fast_body_crosses_a_thin_wall_only_with_the_wall_push`;
  - `bounds_hold_both_variants`;
  - `the_setting_picks_the_variant`;
  - `blocked_hull_slides_along_the_wall`;
  - `regia_defaults_are_not_the_fixture_values`;
  - `state_round_trips`.
