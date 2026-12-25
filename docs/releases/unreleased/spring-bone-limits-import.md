# v0.9: spring-bone angle limits, `.spring.ron` import/cook, and agent limit controls

Enforces `.spring.ron` v2 per-joint cone and twist angle limits in the Verlet spring-bone solver,
adds a validated `.spring.ron` import and cook path in `regia_asset_pipeline`, and adds agent
methods to read and set per-joint limits at runtime (ADR-15980).

## New

- **Runtime cone and twist angle limits (`regia_animation::spring`, ADR-15980).**
  - `SpringChain::joint_limits` (`cone_half_angle`, `twist_min`, `twist_max`, all radians) is now
    enforced deterministically inside the fixed-step Verlet constraint solve.
  - Cone limits clamp each limited bone segment into the cone around its animated rest direction in
    the parent's simulated frame while preserving bone length.
  - Twist limits clamp each limited joint's local rotation twist about its bone axis (relative to
    the bind pose via swing-twist decomposition) into `[twist_min, twist_max]` while leaving bone
    lengths and tip positions invariant.
  - Chains without `joint_limits` (including all `.spring.ron` v1 setups) execute the unconstrained
    path bit-identically.
- **`.spring.ron` import and asset-pipeline cook (`regia_asset_pipeline::spring_cook`, ADR-15980).**
  - Added `spring_cook::{SPRING_IMPORTER, SPRING_TYPE_PATH, SpringCookError, is_spring_ron, import_spring_ron, import_spring_ron_file, validate_spring_against_skeleton, cook_spring_ron}`.
  - Wired `.spring.ron` into `cook_project` and live cooking (`live::cooks_to_fckd`) so externally
    authored v1 and v2 files validate without panicking, cook into canonical v2 RON bytes under
    type path `regia_animation::SpringBoneSetup`, and return clear `spring_*` error codes when
    malformed.
- **Agent methods (`regia_agent`, ADR-15980).**
  - Added `anim.spring_limits_get` (read per-joint limits for a rig, chain, or single joint).
  - Added `anim.spring_limits_set` (set or clear `cone_half_angle`, `twist_min`, `twist_max` per
    joint with upfront validation and preserved simulation state).
- **Documentation.**
  - Added [Authoring spring-bone setups (`.spring.ron`)](../../book/how-to/create/spring-bones-authoring.md)
    for out-of-process tools and sibling apps, and updated `book/agents/spring-bones.md`,
    `docs/formats/spring-ron.md`, and `docs/specs/17-animation.md`.

## Changed

- `anim.spring_list` now includes `"joint_limits"` on every chain entry (additive field).
- `SpringBoneSetup::validate` now also rejects negative or non-finite LOD distances, collider
  offsets/radii/capsule tails, non-finite gravity or negative `hit_radius`, out-of-range
  `stiffness`/`damping` (`0..=1`), empty collider joint names, and empty or duplicate joint names
  within a chain.

## Fixed

- None.

## Upgrade

- **Host-visible API additions (non-breaking):**
  - New public module `regia_asset_pipeline::spring_cook` with `SPRING_IMPORTER`, `SPRING_TYPE_PATH`,
    `SpringCookError`, `is_spring_ron`, `import_spring_ron`, `import_spring_ron_file`,
    `validate_spring_against_skeleton`, and `cook_spring_ron`.
  - New agent-protocol methods `anim.spring_limits_get` and `anim.spring_limits_set`, and additive
    `"joint_limits"` field in `anim.spring_list` chain objects.
- **Stricter `.spring.ron` validation:** externally authored `.spring.ron` files with negative
  collider radii, negative `hit_radius`, `stiffness`/`damping` outside `0..=1`, non-finite vectors,
  or duplicate joint names in one chain are now rejected with `SpringError::Invalid` (and
  `spring_invalid` during cook). Valid v1 and v2 setups are unaffected.

## Known issues

- VRM `VRMC_springBone` 1.0 import is out of scope for this change pending owner approval.
- Integration with seek-deterministic spring checkpoints (`v092-spring-bones-seek`, ADR-15347)
  should include `chain.joint_limits` in `setup_fingerprint` when both branches merge.
