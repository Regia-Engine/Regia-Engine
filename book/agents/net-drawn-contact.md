# Net drawn contact (agents)

Contact-lead drawn pose blending for remote entities in contact with a locally predicted entity (`regia_net`,
ADR-17379). Guide topic `net-drawn-contact`.

A client draws its locally controlled vehicle or character from client prediction (`own_tick`), while drawing every
remote entity from the interpolation buffer (`6..=17` ticks in the past). When the predicted entity shoves or rams a
remote entity, both the authoritative server and the client's predicted world keep the two hulls apart, yet the drawn
picture clips the local hull inside the lagged remote hull. Contact-lead blending draws **only** remote entities
flagged in (or approaching) contact by blending smoothly between their interpolated snapshot pose (`weight = 0.0`) and
their predicted pose (`weight = 1.0`), leaving every other remote entity untouched and bit-identical.

## External-simulation API (`ExternalInterpolator`)

```text
// 1. Before sampling, flag only remote entities approaching or in contact:
//    lag_offset_m is how far behind its predicted pose the entity is interpolated. It keeps the ramp long
//    enough that a body being shoved (closing speed near zero) is never drawn back through the hull.
let lag_offset_m = interp.lag_offset_m(remote_key, &predicted_fields).unwrap_or(0.0);
let weight =
    regia_net::contact_approach_weight(separation_m, closing_speed_mps, lag_offset_m, tick_gap, tick_hz);
interp.lead(remote_key, weight);

// 2. Sample each remote entity (unled entities take the bit-identical sample_view fast path):
let drawn_tick = interp.sample_with(remote_key, own_render_tick, &predicted_fields, &mut out);

// 3. When contact ends, set weight to 0.0 (or call clear_lead / set_leads):
//    advance(dt_ticks) blends out over blend_out_half_life_ms (40 ms) capped by
//    max_correction_speed_mps (5 m/s) so the entity never pops back.
interp.clear_lead(remote_key);
```

Publish stats for `net.drawn_contact` by inserting `NetContactLeadStats` and calling:

```text
interp.publish_contact_lead_stats("world", tick, &mut world.resource_mut::<NetContactLeadStats>());
```

## ECS API (`regia_net::interp`)

Insert or update `NetContactLead { weight, predicted_tick, predicted_pose, predicted_velocity }` on a remote proxy
entity. `net_interpolate` blends the proxy's `Transform` smoothly and maintains `NetDrawnViewTick` while contact lead
is active (including during smooth blend-out after `weight` drops to `0.0` or `NetContactLead` is removed). Unflagged
proxies execute the existing interpolation path bit-identically. For the `lag_offset_m` argument of
`contact_approach_weight`, call `regia_net::contact_lag_offset_m(&world, entity, predicted_translation)`.

## Lag-compensation rule

**Every shot aimed at a remote entity MUST report the tick that entity was actually drawn at**, not the shared
interpolation playback tick:

- External path: report the `Option<f64>` returned by `ExternalInterpolator::sample_with` (or `drawn_tick(key)`). On
  the server, bound it with `regia_net::bounded_view_time_with_lead(drawn_tick, playback_tick, server_now, limits,
  max_lead_ticks)` before calling `HitHistory::raycast_targets`. Backward rewind stays capped by `max_hold_ticks`;
  forward lead is bounded by `max_lead_ticks` and never exceeds `server_now`.
- ECS path: read `regia_net::drawn_view_tick(&world, entity)` (returns `NetDrawnViewTick::tick` while active, else
  `InterpClock::interp_tick`). On the server, validate hit claims against contact-led targets with
  `LagCompensation::validate_claim_with_lead(shooter, &claim, muzzle, &filter, max_lead_ticks)`, or trace via
  `LagCompensation::at_tick(NetTickFrac(drawn_tick))`.

At `weight == 0.0`, the drawn tick equals the interpolated view tick; at `weight == 1.0`, it equals `render_tick` /
`predicted_tick`; in between, it equals `interp_tick + (predicted_tick - interp_tick) * weight`.

## `net.drawn_contact`

Params: `{}` for ECS state and all published external interpolators, or `{ "label": "<label>" }` to filter the
`external` list to one published label. Read-only, no socket.

Result: `{ ecs: <object | null>, external: [...] }`.

| Key | Meaning |
|---|---|
| `ecs` | Live ECS `NetInterpolation` contact-lead report (`null` when `NetInterpolation` is absent). |
| `external[]` | Published `ExternalInterpolator` snapshots from `NetContactLeadStats`, sorted by `label`. |
| `config` | Active `ContactLeadConfig`: `tick_hz`, `blend_in_ticks`, `blend_out_half_life_ms`, `max_correction_speed_mps`. |
| `active_entities` | Remote entities currently carrying a non-zero lead weight or blending out. |
| `lead_entries`, `lead_exits` | Cumulative transitions into contact lead and completed blend-outs back to `0.0`. |
| `blended_samples`, `unled_samples` | Drawn samples blended toward a predicted pose vs. unled fast-path samples. |
| `max_blend_out_step_m` | Largest single-frame correction displacement during blend-out (meters); stays within the correction speed cap. |
| `max_active_weight` | Highest effective weight among currently active entities (`0.0` when none). |
| `entities[]` | Active entities with `entity` (ECS only), `net_id`, `weight`, `target`, `drawn_tick`, `interp_tick`, `predicted_tick`. |

## Error codes

| Code | When |
|---|---|
| `drawn_contact_bad_params` | Params are not an object, contain an unknown key, or `label` is not a non-empty string. |
| `drawn_contact_unknown` | No external contact-lead snapshot is published under `label` (call with `{}` to list labels). |

## Checking it

- `cargo test -p regia_net --no-default-features --test drawn_contact -- --nocapture`: two-body ram scenarios across
  0, 40, 80 and 150 ms RTT verifying drawn overlap (`<= 0.01 m` up to 80 ms, `<= 0.21 m` at 150 ms), blend-out
  correction cap, bystander bit-identity, lag-compensation hit accuracy, and unchanged sim digests.
- `cargo test -p regia_net --test drawn_contact_ecs`: ECS `NetContactLead`, `NetDrawnViewTick`, `drawn_view_tick`,
  bystander bit-identity, and `LagCompensation::validate_claim_with_lead`.
- `cargo test -p regia_net_soak --test drawn_contact_soak`: multi-ram soak under loss and jitter.
- `cargo test -p regia_agent_world --lib net_drawn_contact`: agent method, schema contract, and error codes.

<!-- example-calls (ADR-12468) -->
## Example calls

```json
net.drawn_contact {}
net.drawn_contact {"label": "world"}
```
