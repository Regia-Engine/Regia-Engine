# Hover fleet disc-parity contact mode

A ground-plane disc-push contact mode for `regia_detsim::hover::host::HoverFleet` (ADR-15576),
run right after `HoverFleet::step_all` as an alternative to the oriented-box pass
(`HoverFleet::resolve_contacts`, ADR-10747).

The disc mode delegates pair separation, equal-mass hull velocity exchange, tangent slide, static
rebound, role and anchor rules, tunnel floor bands, airborne foot clearance and foot crush
detection directly to `regia_phys_core::collide::response::DiscPushSolver` (ADR-14921), and adds
the deterministic ram and smash damage formula `floor(c^2 * m * K / divisor)`.

Existing `HoverFleet::step_all`, `HoverFleet::resolve_contacts` and every committed determinism
golden keep their exact bits.

## Selecting a contact mode

`FleetContactMode` picks between `FleetContactMode::Obb` (oriented-box SAT impulses) and
`FleetContactMode::Disc` (ground-plane disc parity). Call either the direct disc entry points
(`HoverFleet::resolve_disc_contacts`, `HoverFleet::resolve_disc_contacts_with`) or the unified
dispatcher (`HoverFleet::resolve_contacts_mode` with `FleetContactRequest::{Obb, Disc}`).

- **Roles (`DiscRole`):** `Hull` (moving vehicle), `Foot` (character on foot), `Building` (fixed
  structure) and `Wreck` (settled wreck or debris chunk). Fleet hulls and external `DiscActor`s
  participate in the same pass, ordered by ascending `EntityId` (`DiscPassOrder::ByEntityId`) so
  pair visit order matches `DiscPushSolver` even when hulls, pilots, buildings and wrecks have
  interleaved ids.
- **Anchors:**
  - A parked hull (`parked: true`) holds its ground as static against every moving body except a
    mobile anchor (`anchor: true`).
  - A mobile anchor holds its ground against moving hulls and parked hulls while yielding to
    buildings and wrecks; two mobile anchors never collide.
  - Structures and parked hulls never collide with each other; foot characters never collide with
    buildings or mobile anchors here.
- **Tunnel floors (`DiscFloorRule`):** `Flat` (height-blind), `SameLayer` (Regia default: bodies
  on different `layer` ids never meet) or `Bands { below_m, above_m, tall_above_m }` (compat
  preset: `4.0`, `6.0`, `40.0` m; bodies both on open ground `layer == 0` always meet, and any
  pair involving a covered passage `layer != 0` meets only when their vertical bands overlap).
  The pass reads `layer` and never writes it: refresh it from each hull's current position before
  every pass, or a hull that was pushed into a passage is still judged by the floor it left.
- **Airborne foot clearance:** when either side of a pair involving a `Foot` character is
  `airborne` (automatically synced from `HoverBody::state.airborne` when `HullDiscState::airborne`
  is `None`), pairs with `|y_a - y_b|` above `airborne_clear_mover_m` (against moving bodies;
  compat `3.5` m) or `airborne_clear_fixed_m` (against fixed sides; compat `12.0` m) pass without
  colliding.
- **Foot crush (`check_crush`):** runs `DiscPushSolver::crush` after the push pass, reporting
  moving hulls faster than `crush_speed_m_s` within `crush_layer_gap_m` vertically and
  `hull.radius + crush_foot_reach_m` horizontally (skipping foot id index `0`).
- **Response rules:** `ResponseRule::EnergySafe` (Regia default) clamps response coefficients to
  `[0, 1]` and falls back to an inelastic response whenever a pair would gain horizontal kinetic
  energy; `ResponseRule::Legacy` (compat preset) keeps exact compat arithmetic.

## Ram and smash damage formula

For every pushed contact with pre-response closing speed `c > min_closing_m_s` (and excluding
`DiscRole::Foot` unless `RamDamageParams::include_foot` is `true`), `RamDamageParams` computes
damage for each side in strict IEEE `f32` source order without fused multiply-add:

1. Select `K = static_k` when either side is static or anchored under `disc_static_flags`
   (matching `DiscPushSolver`'s role and anchor rules), else `K = dynamic_k`.
2. Select `(mass_for_a_kg, mass_for_b_kg)` via `RamMassRule`:
   - `StrikerOrSelfOnStatic` (default): dynamic pairs use the striker's mass `(m_b, m_a)`;
     static pairs use the moving body's mass on both sides.
   - `SelfMass`: `(m_a, m_b)`.
   - `CombinedMass`: `(m_a + m_b)` (moving mass on static pairs).
   - `MinPositiveMass`: `det_min(m_a, m_b)` (moving mass on static pairs).
   - `ReducedMass`: `(m_a * m_b) / (m_a + m_b)` (moving mass on static pairs).
3. For each side, evaluate `ram_damage_raw(c, m, K, divisor, max_damage)`:
   - Non-finite or `<= 0` inputs yield `0`.
   - `c2 = c * c`, `energy_term = c2 * m`, `scaled = energy_term * K`, `quotient = scaled / divisor`.
   - Positive overflow saturates to `max_damage`; otherwise `quotient.floor()` is clamped to
     `[0, max_damage]`.

`RamDamageParams::default()` carries Regia's own defaults (`dynamic_k = 0.2`, `static_k = 0.3`,
`divisor = 10_000.0`, `min_closing_m_s = 4.0`). `RamDamageParams::compat_fixture()` carries the
compat constants (`dynamic_k = 0.25`, `static_k = 0.375`, `divisor = 10_000.0`,
`min_closing_m_s = 0.0`).

<!-- ignore-reason: regia_detsim is not a dependency of the book snippet crate; the unit tests of regia_detsim::hover::host::disc run the same calls -->
```rust,ignore
use regia_detsim::hover::host::{
    DiscActor, DiscRole, EntityId, FleetHull, HoverBody, HoverDiscOutput, HoverDiscScratch,
    HoverDiscSetup, HoverFleet, HullDiscCollider, LibmBare,
};
use regia_detsim::hover::HoverParams;

let mut fleet = HoverFleet::new(vec![FleetHull::new(HoverParams::DEFAULT_HULL, 2.0, 1.0)]);
let mut a = HoverBody::new([0.0, 0.0, 0.0]);
a.state.velocity = [20.0, 0.0, 0.0];
fleet.push(a, 0);

let colliders = [HullDiscCollider {
    radius_m: 2.5,
    mass_kg: 30_000.0,
    role: DiscRole::Hull,
    anchor: false,
}];
let mut actors = [DiscActor::building(
    EntityId { index: 901, generation: 0 },
    [10.0, 0.0, 0.0],
    9.0,
    0,
)];
let setup = HoverDiscSetup {
    colliders: &colliders,
    ..HoverDiscSetup::compat_fixture()
};
let mut scratch = HoverDiscScratch::with_capacity(8);
let mut out = HoverDiscOutput::with_capacity(16);
let stats = fleet.resolve_disc_contacts_with(
    LibmBare,
    &setup,
    &mut actors,
    &mut scratch,
    &mut |_, _| true,
    &mut |_, _| true,
    &mut out,
)?;
assert_eq!(stats.rams, 1);
assert_eq!(out.rams[0].damage_a, 450);
```

Reuse `HoverDiscScratch` and `HoverDiscOutput` (`out.clear()`) across ticks to keep the disc pass
free of heap allocations on the tick path.

Rust error codes (`HoverDiscError::code`): `bad_disc_collider`, `bad_disc_actor`,
`bad_disc_params`, `bad_ram_params`, `disc_state_length_mismatch`, `duplicate_disc_id`. Nothing is
mutated on an error.

## `detsim.hover_fleet_disc_collide`

Stateless: steps up to 32 hover hulls and up to 64 external disc actors for up to 10000 ticks at
60 Hz.

- `hulls` (required): `[{ pos: [x, z] | [x, y, z], vel?, yaw?, type?, id?, role?, parked?, anchor?, airborne?, tall?, layer?, input?: [throttle, strafe, steer] }]`. A 3-element `pos` keeps that hull's vertical reference at `pos[1]` (for tunnel layers).
- `hull_types`: up to 8 `{ half_length, half_width, radius_m, mass_kg, role, anchor, params }`.
- `actors`: up to 64 `{ id?, pos: [x, y, z], vel?, radius_m?, mass_kg?, role ("hull"|"foot"|"building"|"wreck"), parked?, anchor?, airborne?, tall?, layer? }`.
- `preset`: `"default"` (`EnergySafe` + `PinnedLibm`) or `"compat"` (`compat_fixture` + `LibmBare`).
- `disc`: optional overrides on `DiscPushParams` (`push_share`, `degenerate_dist_m`, `exchange_restitution`, `slide_keep`, `slide_sign_min_m_s`, `static_restitution`, `bounce_min_m_s`, `pair_speed_ceiling_m_s`, `airborne_clear_mover_m`, `airborne_clear_fixed_m`, `floor` (`"flat"`, `"same_layer"`, or `{ below_m, above_m, tall_above_m }`), `crush_speed_m_s`, `crush_layer_gap_m`, `crush_foot_reach_m`, `rule` (`"legacy"` or `"energy_safe"`)).
- `ram`: optional `RamDamageParams` overrides (`dynamic_k`, `static_k`, `divisor`, `min_closing_m_s`, `max_damage`, `mass_rule`, `include_foot`), or `false` to skip ram damage.
- `check_crush` (default `true`), `floor_y` (default `0.0`), `steps` (1..=10000, default `60`).

Result: `{ steps, dt, preset, hulls, actors, contacts: { count, first_tick, list }, rams: { count, total_damage, list }, crushes: { count, list }, stats: { overlapping, pushed, energy_limited }, digest }`. Each list carries up to 256 entries with their tick; `digest` is FNV-1a over every hull and actor pose/velocity bits plus `total_damage`.

```json
{ "method": "detsim.hover_fleet_disc_collide", "params": {
  "preset": "compat",
  "hull_types": [{ "radius_m": 2.5, "mass_kg": 30000.0 }],
  "hulls": [
    { "id": 10, "pos": [-15.0, 0.0], "yaw": 1.5707964, "input": [1.0, 0.0, 0.0] },
    { "id": 20, "pos": [0.0, -15.0], "input": [1.0, 0.0, 0.0] }
  ],
  "steps": 120 } }
```

Errors (`data.code`):

| Code | When |
|---|---|
| `hover_bad_params` | A hull type, actor, preset, disc setting, ram setting or entity id is invalid; `data.field` names it and `data.reason` carries `bad_disc_collider`, `bad_disc_actor`, `bad_disc_params`, `bad_ram_params`, `duplicate_disc_id`, `bad_preset`, `bad_role`, `bad_rule`, `bad_mass_rule`, `bad_floor_rule`, `too_many`, `unknown_field`, `wrong_type`, `out_of_range` or a hover parameter code. |
| `hover_bad_input` | A position, velocity, yaw or input array is malformed or non-finite. |
| `hover_steps_limit` | `steps` is 0 or above 10000. |

## Limits

- The disc pass is `O(n^2)` over the combined hull + actor count (matching `DiscPushSolver`); it
  is sized for match-scale fleets and structures rather than multi-thousand-body crowds.
- Damage application, health subtraction, destruction states and team-specific pair vetoes stay in
  the game: the pass reports `ContactRecord`s, `DiscRam`s and crush records and takes `allow_pair`
  and `allow_crush` callbacks.
- `detsim.hover_fleet_disc_collide` steps hulls on flat per-hull floor heights; full terrain
  heightfields and tunnel collision meshes are passed through `HoverFleet::step_all`'s
  `FloorSampler` from Rust.
