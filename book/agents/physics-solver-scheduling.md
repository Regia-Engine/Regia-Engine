# Physics solver priorities and island substeps

Physics v2 supports optional priority classes and island substep requests (ADR-14396). Existing
scenes keep the same solve order and state hashes when they request neither feature.

## Agent workflow

Spawn a rig with `ragdoll.spawn_from_skeleton {}`. Use its returned `id`:

```json
{
  "method": "ragdoll.set_strength",
  "params": {
    "id": 1,
    "solver": { "substep_multiplier": 4, "priorities": true },
    "steps": 60
  }
}
```

`solver` is optional. Inside it, omitted fields retain their settings:

| Field | Values | Meaning |
|---|---|---|
| `substep_multiplier` | `1`, `2`, `4` | Multiply the world's base substep count for every island connected to a requesting joint or dynamic part. `1` removes that request. |
| `priorities` | `false`, `true` | Use the ragdoll's leaf-to-root priority keys, saturated at class 3; `false` resets those joints to class 0. |

Both `ragdoll.set_strength` and `ragdoll.part_poses` return a `solver` object:
`substep_multiplier` (largest parent-joint or dynamic-part request), `effective_multiplier` (maximum across its parts' islands),
`joint_priorities` (part order, roots zero), and `overflow_constraints` (whole-world awake graph).
Fixed parts carry no body request. Every dynamic part and parent joint carries the requested
multiplier, including disconnected roots.
All counts concern the solver world's current graph; a positive `steps` value updates that graph.

Error `ragdoll_v2_bad_solver` means the object, field name, multiplier, boolean, or core handle is
invalid. A malformed solver request is rejected before applying strength or stepping. Existing
`F0003` and `ragdoll_v2_not_found` errors still apply to missing or unknown ids. Other strength and
pose errors are listed in [Physics v2 ragdolls](ragdoll-v2.md).

## Island isolation

A stack 5 meters from the ragdoll on shared **static** ground keeps its body bits when the ragdoll
requests more substeps. If they touch, they become one island and both use the larger multiplier;
the stack's bits can change. Kinematic bodies link their touching islands too. Removed constraints
leave a conservative island until the existing persistent-island split runs.

More substeps resolve limits more frequently. They do not raise an explicitly low joint stiffness:
`JointDef::constraint_hertz` remains a cap supplied by the host.

## Host API and graph order

`regia_phys_core::solver::schedule` exports `SubstepMultiplier`, `JointSchedule`, `ScheduleError`,
and `ScheduleStats`. Use `World::set_joint_schedule`, `set_body_substep_multiplier`, and
`set_contact_priority`. Contact priority applies to every child-shape contact of the named body
pair. Getters include `joint_schedule`, `body_substep_multiplier`, `island_substep_multiplier`,
`joint_color`, `contact_colors`, and `solver_schedule_stats`.

Priorities are four classes, `0..=3`, solved in ascending order. A single active class keeps the
original 24-color graph (23 regular colors and serial overflow) for each single-class island.
Within a multi-class island, classes divide the 23 regular colors into contiguous bands, reserving
each band's highest color for constraints against static or kinematic bodies. Disconnected islands
may reuse the same colors in different classes: they share no writable body. Joints and contacts
of a higher class still run after both kinds in lower classes globally. Each class solves its
overflow before its regular colors; single-class islands retain their original joint-then-contact
order. Fewer available colors can increase serial overflow; inspect the per-class counts before
choosing priorities. Occupancy counts cover the whole awake world, rather than a single palette.

`RagdollV2World::set_solver_schedule` and `solver_schedule` expose the same controls and readback
to hosts. Scheduling is stored in the core World's `DetState` and `StateHash` as the optional
`SCHD` snapshot section, written only when a request differs from the default, so unscheduled
worlds keep their snapshot bytes and hashes. Saved content formats are unchanged.

A step run with a vehicle substep hook solves every island at the base substep rate; substep
requests take effect again on the next step without a hook. Priority bands still apply.

A world that holds an articulation (`World::create_articulation`, ADR-16988) runs every step as a
hooked step, because its trees are brought up to date with their link bodies inside the substeps.
Substep requests are stored and saved as usual and take effect again once the world holds no
articulation. Priority bands still apply. See
[articulation links in the world](phys-core.md#articulation-links-in-the-world).

## Verification

`cargo test -p regia_phys_core --test priority_substeps -- --nocapture` checks static-last colors,
priority bands, island isolation and merging, chain stretch, default equality, and snapshot replay.
The ignored `color_band_overflow_measurements` test prints occupancy for 20,000 boxes and 30 ragdolls.
Agent acceptance: `cargo test -p regia_agent_sim --lib ragdoll_v2::tests -- --nocapture`.

The 40-link, 100:1 end-mass fixture measures 3.14592%, 0.78589%, and 0.19634% peak total stretch
at 1x, 2x, and 4x respectively (600 ticks at 60 Hz, 4 base substeps, 240 Hz joint stiffness cap).
Worst-link stretch at 4x
is 0.22278%. No post-projection pass is implemented because substeps meet the acceptance bar.

Scheduling inspection reads only the requested persistent island and allocates no temporary
worldwide multiplier array. Stable priority-band recoloring retains its graph buffers
(ADR-14464); the solver still uses temporary constraint batches.

Dispatcher acceptance: `cargo test -p regia_agent --test physics_solver_scheduling`.
Allocation acceptance: `cargo test -p regia_physics --test solver_schedule_allocations`.

A distant priority island sleeping at a different tick must not change another island's palette
or stage order. Priority ranges are allocated per island (ADR-14464); single-class islands retain
the original full palette while other islands use bands. The
`distant_substeps_preserve_busy_island_when_priority_island_sleeps` regression exercises this
transition with crowded constraints and checks every unrequested body bit at every tick.

A priority edit that collapses an active multi-class island to one class restores its full palette
immediately. The rebuilt graph is saved even when a snapshot is taken before the next step; other
islands retain their existing colors and contact order.
