# Physics v2 ragdoll asset

Registry name: `ragdoll-v2`. File suffix: `.ragdoll_v2.ron`. Initial version: **1**, authored source,
frozen on merge (ADR-14403). The type is `regia_physics::ragdoll_v2::RagdollV2Asset`.

The root fields, in serialization order, are `format_version: u32`, `stabilize: bool`,
`self_collision: bool`, `substeps: u32`, `constraint_hertz: f32`,
`constraint_damping_ratio: f32`, and `parts: Vec<RagdollV2PartAsset>`.
Each part stores `bone: String`, `shape: RagdollV2ShapeAsset`, `mass: f32`, and
`limits: Option<RagdollV2LimitsAsset>`.

Shapes are `Sphere(radius)`, `Capsule(half_length, radius, axis: [f32; 3])`, and
`Box(half_extents: [f32; 3])`, serialized as RON struct variants. Limits store `twist_axis`,
`plane_axis`, `normal_half_cone_deg`, `plane_half_cone_deg`, `twist_min_deg`, `twist_max_deg`,
`max_friction_torque`, `motor_frequency_hz`, `motor_damping_ratio`, and `max_motor_torque`.
The two axes are `[f32; 3]`; the remaining fields are `f32`. Angles are degrees in the asset;
runtime core angles are radians. Names refer to joints in the supplied animation skeleton.

`RagdollV2Asset::from_ron_str` rejects unsupported versions and empty part lists. Building the rig
also validates the skeleton hierarchy, names and generated body/joint definitions. Successful creation
is atomic; an error leaves no parts in the physics world. Masses must be finite; positive masses make
dynamic parts, and nonpositive masses make static parts. Shape dimensions are clamped to the documented
minimums by `RagdollV2ShapeAsset::to_core_shape`.

`ragdoll_v2_schema_fingerprint()` includes the root, part and limit fields, shape variant names,
and each variant's payload field names. `regia upgrade-project` recognizes this suffix and reports
version 1 as current. There is no older content version to migrate. Any future wire-shape change
must increment the version and add a loader and project-upgrade migration step in the same change.

The agent's `ragdoll.spawn_from_skeleton` accepts the same document as `asset_ron`;
[the agent guide](../../book/agents/ragdoll-v2.md) describes spawning and inspection.

The authored `substeps` must be positive and match `RagdollV2World::world.def().substeps` at spawn.
The shared World defaults to eight substeps. To use another count, configure its `WorldDef` before
spawning; an asset cannot silently change the integration accuracy of existing ragdolls.
