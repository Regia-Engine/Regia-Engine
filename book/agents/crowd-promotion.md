# Crowd promotion (agents)

ADR-10992. Module `regia_framework::crowd_promotion`; the crowd itself is `regia_animation::CrowdAnimation`
([retargeting and crowds](retarget-crowds.md)).

A crowd agent is cheap: a shared gait pose on an LOD interval, drawn with skinned instancing. A full character
(movement, prediction, abilities, ragdoll) is expensive. Crowd promotion turns one agent into a full character when
a player comes near (or gameplay asks), and turns it back into an agent when the players leave.

- `crowd.promote { agent }` promotes an agent now.
- `crowd.demote { entity }` demotes a promoted character now (`entity` is the link or its character body).
- `crowd.promotion_status` reads the settings, the promoted list and the counters.
- `render.set_debug_view { mode: "crowd_lod" }` draws the crowd by LOD tier and promotion state.

## Setting it up

<!-- ignore-reason: illustrative App setup snippet referencing game-defined hooks and prefabs -->
```rust,ignore
app.add_plugins((CrowdAnimationPlugin, CrowdPromotionPlugin));
app.insert_resource(CrowdPromotion {
    radius_m: 12.0,          // promote within this distance of a player
    demote_radius_m: 18.0,   // start the demotion timer beyond this distance
    demote_after_s: 3.0,     // T: seconds beyond demote_radius_m before a demotion
    max_promoted: 16,        // cap
    blend_s: 0.25,           // the animator's fade from the crowd pose
    archetype_prefab: Some("prefabs/townsfolk.prefab.ron".into()),
});
app.insert_resource(CrowdPromotionHooks {
    on_promote: Some(|world, entity, handoff| { /* add the character's components */ }),
    on_placed: Some(|world, entity, handoff| { /* mount the mesh; handoff.pivot is final here */ }),
    on_demote: Some(|world, entity| { /* remove them */ }),
});
// Each player's pawn.
commands.spawn((Transform::from_translation(at), CrowdPromotionPlayer));
// Optional: each agent's record entity. On a server, add `Replicated` to it.
commands.spawn((Transform::default(), CrowdAgentLink { agent: 7 }));
```

- An agent within `radius_m` of a player is promoted, nearest first (ties by agent id), until `max_promoted`
  characters are promoted.
- Gameplay promotes an agent with `promote_agent(world, agent, PromotionReason::Gameplay)` (now) or
  `CrowdPromotionState::request(agent, reason)` (at the next fixed step), for example when it is damaged or talked
  to. A request skips the radius check. It does not skip the cap.
- A promoted character that has been farther than `demote_radius_m` from every player for `demote_after_s` is
  demoted (`demote_after_s <= 0` demotes as soon as the character leaves `demote_radius_m`, never while near a
  player). An explicit demote (`crowd.demote`, `demote_entity`, or `CrowdPromotionState::request_demotion`) stays
  demoted until the agent leaves `radius_m` of every player (or is explicitly promoted again). A character whose
  entity is despawned is demoted where it was last seen.
- The pass runs in the fixed step (`NetSet::Gameplay` with `net`), after the crowd step, only on a server or offline.
  It runs only in apps that add `CrowdPromotionPlugin`, so other schedules and their determinism pins do not change.

## Hand-off

On the promoted step:

- The link entity's `Transform` takes the agent's position bit for bit, and its heading as `det_yaw_quat(yaw)`. It
  stays at the agent's feet for the whole promotion.
- `on_promote` runs on the link. `CrowdHandoff::pivot` is still zero there, because the capsule is not placed yet.
  This holds on the server, offline and on a client.
- When `on_promote` adds `CharacterMovement`, the engine spawns a **character body** and moves the character's
  capsule components onto it: `Character`, `CharacterMovement`, `CharacterInput`, `CharacterState`,
  `CharacterAnchored`, `CharacterSteppedExternally`, `RootMotionDriven`, `SampledRootMotion` and
  `regia_physics::CharacterBody`, `CharacterTraversal` and `TraversalSettings`. A `RootMotionDriven` with
  `rig: None` gets `rig: Some(link)`, because the link keeps the `Animator`.
  - A `Ragdoll` stays on the link, next to the rig. While it is limp or active, the body's capsule waits (no step, zero
    velocity), as it does for a ragdoll on the character itself.
  - A `FootPlacement` on the link (with `character: None`, or naming the link) gets `character: Some(body)`, so the
    feet read the body's `CharacterState`. `sync_foot_grounded` also resolves a link's body for a placement added
    later. Demotion sets it back to `None`.
  - The body's `Transform` is the capsule centre, `radius + half_height` above the feet, so the first character step
    sits on the ground without a vertical pop. If `on_promote` moved the link's `Transform` itself, the body takes
    that position instead and the link goes back to the feet.
  - `CrowdHandoff::pivot` records the offset from the feet to the capsule centre. It is zero without a body.
  - The link carries `CrowdCharacterBody { body }`, and the body carries `CrowdBodyOf { link, agent }`.
    `CrowdPromotionState::body_of(agent)` returns the body.
  - Each fixed step, the link takes the body's position minus the pivot (the feet) and the body's rotation. Step the
    character, and write its `CharacterInput`, on the body.
  - When another system moves the link's `Transform` (a ragdoll recovery that moves the rig origin, a teleport), the
    body follows the link instead: it takes the link's position plus the pivot and the link's rotation.
- `on_placed` runs on the link after the placement. Its `handoff.pivot`, and the stored `CrowdHandoff`, are final. A
  feet-origin `SkinnedMesh` on the link goes at the link's origin, because the link is at the feet. On the body it
  goes at `-handoff.pivot`.
- A `CharacterState` added by the hook (on the body, when there is one) takes the agent's velocity bit for bit. When
  the crowd agent is on the ground, the character starts with `grounded = true` and `MovementMode::Walking`, so the
  first character step does not fire a spurious landing.
- The rig's `JointGlobals` and `SkinPalette` are set to the crowd's matrices, so the first frame shows the crowd's
  pose (any pre-existing pair on the link entity is saved and restored on demotion; inserted pairs are removed).
- An `Animator` on the entity fades from the crowd's local pose to its own over `blend_s`. The crowd pose has
  weight 1 on the promoted frame, then follows a smoothstep down to 0.
- `CrowdGaitTable` maps each archetype's gaits to graph targets (`state`, plus float `params` such as
  `("Speed", 1.3)`). The promotion sets those parameters on the character's animator.
- The crowd agent is suspended: it is no longer stepped or counted. Its `CrowdMember` rigs are hidden in the same
  step. `CrowdHiddenByPromotion` keeps their old `Visibility`.
- Components already on the agent's entity, such as health or the game's own state, stay where they are.

`CrowdHandoff` is the transition record: `agent`, `position`, `velocity`, `yaw`, `archetype`, `gait`, `weight`,
`phase`, `tier` and `pivot`.

On demotion, `on_demote` runs first on the link, and the position is sampled afterward. If the hook moved the link's
`Transform`, the crowd agent resumes there. Otherwise it resumes at the body's capsule centre minus
`CrowdHandoff::pivot`, which is also written to the link, or at the link's `Transform` when there is no body. The engine
then despawns the body. The crowd agent takes the character's velocity (its `CharacterState`, else the motion of the
last step) and heading. `JointGlobals` and `SkinPalette` inserted by promotion are removed (or
restored to their pre-promotion values), and the `CrowdMember` rigs are shown again. The crowd picks the gait from
the speed and continues from the phase the agent had when it was promoted.

## Network

- The server owns promotion. On a client, the fixed-step pass and the agent methods do nothing.
  The methods answer `crowd_client_side`.
- An agent is promoted on its `CrowdAgentLink` entity, so the character keeps the agent's `NetId`. The client sees
  no despawn and no spawn. Its proxy keeps interpolating from where it was, so the promotion step does not snap.
  Relevance and priority treat the character like any other replicated entity.
- The link's replicated `Transform` stays at the agent's feet while it is promoted. The capsule height lives only on
  the server's character body, which is not replicated. A client therefore never interpolates across a 1.2 m step at
  the promotion or the demotion, and the client's crowd agent stays on the ground.
- `CrowdAgentLink`, `CrowdPromoted` and `CrowdHandoff` are replicated components. `CrowdPromotionPlugin` registers
  them on both sides. They are added to the protocol hash, so a peer without the plugin is refused at the handshake
  with `protocol_mismatch`. No new message kind and no version bump.
- While the agent is not promoted, the server writes its link's `Transform` only on the steps its LOD interval
  updates it. A tier with `interval: 8` therefore sends the agent's state every 8th step.
- The client feeds each link's interpolated position into its own crowd every frame (`PostUpdate`, after
  `NetSet::Interpolate`). An agent on a long interval moves on every frame, not every 8th.
- When `CrowdPromoted` arrives, the client copies its local crowd agent's `JointGlobals`, `SkinPalette` and
  `CrowdPoseHandoff`, suspends and hides its crowd instance, and runs its `CrowdPromotionHooks::on_promote` hook (to
  spawn the client's character mesh/prefab) with a zero `pivot`, as on the server. The same hook can serve both
  sides.
  - When the hook adds `CharacterMovement`, the client moves the same components to a character body, as the server
    does, and marks the body `CharacterSteppedExternally`. The client never steps or sweeps that capsule: the
    server steps it. Each frame the body takes the link's interpolated position plus the pivot, and the link's
    rotation.
  - The pivot is the replicated one, or `radius + half_height` before the server's hand-off arrives.
  - The client then applies the hand-off to the body's `CharacterState` (or the link's, without a body), applies
    `CrowdGaitTable` parameters, and runs `on_placed`. Its `pivot`, and the stored `CrowdHandoff`, are the body's
    pivot, or the replicated pivot without a body.
- When `CrowdPromoted` is removed, the client runs `CrowdPromotionHooks::on_demote`, despawns the client body,
  cleans up or restores `JointGlobals`/`SkinPalette`, resumes and unhides its crowd instance, and hands back the
  link's heading (`det_yaw_of` of `Transform.rotation`) via `CrowdAnimator::set_playback` so a stationary turned
  character keeps its facing. A client body whose link is despawned is despawned too.
- The client's crowd must be built with the same agents in the same order as the server's: the agent id names the
  same agent on both sides.

## Status

```json
{"method": "crowd.promotion_status"}
→ { "agents": 240, "step": 912, "radius_m": 12.0, "demote_radius_m": 18.0, "demote_after_s": 3.0,
    "max_promoted": 16, "blend_s": 0.25, "archetype_prefab": "prefabs/townsfolk.prefab.ron",
    "promoted": [ { "agent": 17, "entity": 4294967330, "body": 4294967412, "reason": "proximity",
                    "at_step": 640, "outside_s": 0.0, "position": [3.1, 0.0, -2.4] } ],
    "promotions": 5, "demotions": 4, "cap_refusals": 0 }
```

- `reason` is `proximity` (a player came near), `gameplay` (a request from game code) or `agent` (`crowd.promote`).
- `body` is the character body's entity id, or `null` when `on_promote` added no `CharacterMovement`.
- `outside_s` is how long the character has been beyond `demote_radius_m`. It is demoted when this reaches
  `demote_after_s`.
- `cap_refusals` counts promotions refused because `max_promoted` was reached.

```json
{"method": "crowd.promote", "params": {"agent": 12}}
→ { "agent": 12, "entity": 4294967310, "promoted": 2, "max_promoted": 16 }

{"method": "crowd.demote", "params": {"entity": 4294967310}}
→ { "agent": 12, "entity": 4294967310, "position": [3.4, 0.0, -2.0] }
```

A check for an agent: call `crowd.promote` for an agent, read `anim.crowd_status { agent }` (the agent stops
counting in `per_tier`), `wait_until` some frames, then call `crowd.demote` with the returned entity. The agent's
`position` in `anim.crowd_status` now equals the demote result's `position`.

## Debug view

`render.set_debug_view { mode: "crowd_lod" }` keeps lit shading and turns on `CrowdDebugView`. Any other mode turns
it off, and `render.get_debug_view` reports `crowd_lod` while it is on.

- Each agent is drawn as a vertical tick in its LOD tier's color: tier 0 green, 1 yellow, 2 orange, 3 red, deeper
  tiers gray.
- A promoted character is drawn magenta.
- Each player gets two circles: the promotion radius (yellow) and the demotion radius (dark yellow).

The overlay uses the default gizmo group. `regia_framework::crowd_promotion::crowd_debug_rows` returns the same data
without drawing.

## Errors

The reason code is in `error.data.code`, and the message repeats it as a `[code]` prefix.

| Code | Method | Meaning |
|---|---|---|
| `crowd_cap_reached` | `crowd.promote` | `max_promoted` characters are already promoted. |
| `crowd_not_agent` | `crowd.promote` | There is no crowd agent with that index. |
| `crowd_already_promoted` | `crowd.promote` | The agent is already promoted. |
| `crowd_not_promoted` | `crowd.demote` | The entity is not a promoted crowd character. |
| `crowd_not_running` | all | The app has no `CrowdAnimation` or no `CrowdPromotion` resource. |
| `crowd_client_side` | `crowd.promote`, `crowd.demote` | Called on a network client. The server owns promotion. |
| `bad_agent` | `crowd.promote` | `agent` is not a non-negative integer. |
| `bad_entity` | `crowd.demote` | `entity` is not an entity id. |

Log target: `crowd.promotion_refused` (debug), for a request or proximity promotion that was refused, with the code.
