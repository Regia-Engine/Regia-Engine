# Client-side contact prediction for pushed replicated props

Opt-in client-side prediction for pushed replicated rigid bodies (`ReplicatedBody`, ADR-16963):
crates, barrels and other physical props move immediately on the pushing client instead of waiting
a full round trip, reconcile smoothly against server authority, and leave games that do not opt in
unchanged.

## New

- **Opt-in pushed-prop prediction (`ReplicatedBody::predict`, `ReplicatedBody::with_prediction`).**
  Replicated rigid bodies with `predict: true` (default `false`) enter a per-client prediction set
  when touched or pre-swept by the local client's predicted character or vehicle, along with
  contacting opt-in neighbor props up to the configured contact-graph hop depth (default `2`, so
  pushing the bottom of a three-crate stack admits all three crates).
- **Bounded per-client prediction set and policy (`BodyPredictionPolicy`, `select_body_prediction_set`).**
  Caps simultaneous predicted props per client (default `16`, range `0..=256`; `0` disables
  globally). Past the cap, the farthest props stay or return to kinematic proxies and report
  refusal reason `cap_exceeded`. Props return to kinematic proxies after `quiet_ticks` (default
  `20`, range `1..=600`) consecutive quiet ticks without active pusher contact.
- **Selective subset simulation, checkpoint replay and rate-clamped smoothing.**
  In-set props simulate as dynamic bodies inside a strict `PhysicsPrediction` world stepped via
  `World::step_body_subset`; non-set proxies interact as moving kinematic obstacles. Server
  disagreements restore bit-exact checkpoints and replay recorded inputs, while entry,
  reconciliation and exit transitions blend through `CorrectionSmoother` so drawn motion stays
  continuous.
- **Agent protocol surface (`net.set_body_prediction` and extended `net.bodies`).**
  `net.bodies` adds top-level `predicted`, `refused`, `prediction_policy` and `prediction_stats`
  fields, and per-row `role` (`proxy` or `predicted`), `ticks_in_set`, `last_correction_m` and
  `refused_reason`. `net.set_body_prediction { cap?, depth?, quiet_ticks? }` inspects or updates
  the client policy, rejecting invalid bounds with `net_body_prediction_out_of_range`.

## Changed

- `PhysicsPrediction` adds `new_strict`, `spawn_static_collider`, `upsert_entity_body`,
  `remove_entity_body`, `set_kinematic_target`, `set_entity_kinematics`, `apply_entity_impulse`,
  `entity_kinematics`, `entity_mass`, `step_active_subset`, `capture_checkpoint`,
  `restore_checkpoint`, `state_hash`, `smooth_entity_transition`, `display_for`,
  `smoother_offset_m`, `clear_smoother_entity`, `set_smoothing_settings` and
  `entity_island_neighbors`.
- `PredictionDriver::replay_from` replays recorded inputs from a held tick back to the present.
- `config/net.ron` folds `prediction.tiered` into unreleased format version 6 alongside
  `prediction.input_delay` (ADR-16727, ADR-17213), migrating versions 1–5 to version 6.

## Fixed

- None.

## Upgrade

- **Struct literals for `ReplicatedBody`:** add `predict: false` (or `..ReplicatedBody::default()`)
  if constructing `ReplicatedBody` with a struct literal without defaults.
- **Struct literals / destructuring for `NetBodyRow` and `NetBodyReport`:** `NetBodyRow` adds
  `ticks_in_set`, `last_correction_m` and `refused_reason`; `NetBodyReport` adds `predicted`,
  `refused`, `prediction_policy` and `prediction_stats`.
- **Exhaustive matches on `PredictionFacadeError`:** new variants `UnsupportedShape` and
  `SnapshotFailed(String)` were added.
- **No wire protocol change:** client pushed-prop prediction adds no client authority claims and
  does not bump the network wire protocol version.

## Known issues

- Multi-player contested-prop server ownership validation and handback are not included in this
  change and remain separate server work; two clients pushing the same prop rely on server
  reconciliation.
- Whole-world rigid-body rollback, ragdolls, destruction and multi-player jointed prop graphs are
  out of scope.
