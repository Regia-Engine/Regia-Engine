# `.spring.ron`: spring-bone setup (format v2)

Loader: `regia_animation::SpringBoneSetup::from_ron_str` (validates names and ranges; newer versions are rejected).
Put it next to the skeleton's source (`Fox.glb.spring.ron`) and give the rig
`SpringBones::new(setup)`. Frozen like every content format (`docs/specs/12-assets.md` § 4a): `format_version`,
a migrator (`regia_animation::migrate_spring`, v1 → v2) and the `spring` entry in `docs/formats/format-hashes.ron`;
`regia upgrade-project` knows the suffix and migrates v1 to v2. Every field except `name`, `joints`, `joint` (inside
`joint_limits`) and `shape` has a default.

**v2 (ADR-15797)** adds optional per-joint angle limits on each chain (`joint_limits: Vec<SpringJointLimit>`, default
empty). Each entry names a joint belonging to that chain's `joints` and carries optional radians bounds:
`cone_half_angle` in `[0, π]`, `twist_min` in `[-π, π]`, and `twist_max` in `[-π, π]` (`twist_min <= twist_max` when
both are set). Omitted fields leave that degree of freedom unconstrained. A v1 file has no `joint_limits` and loads
as v2 unchanged.

**v2 (ADR-16722)** also adds three optional fields on each chain, all off by default:

| Field | Default | Meaning |
|---|---|---|
| `tuning` | `None` | `Some((frequency_hz: …, damping_ratio: …))` describes the spring in swings per second (> 0) and damping ratio (0..100: 0 swings forever, 1 settles fastest without overshoot). It replaces `stiffness` and `damping`, which are then ignored. The frequency has effect up to a quarter of the step rate. |
| `stretch` | `0.0` | Share of its length (0..0.9) each bone may lengthen or shorten by. |
| `root_travel` | `0.0` | Metres the first joint may leave its animated position when the rig's motion changes or an impulse hits it. |

v1 → v2 only raises the version: a v1 file has none of these fields and moves as before. A file with
`format_version: 1` that uses one of them is refused.

```ron
(
    format_version: 2,
    step_hz: 60.0,                       // fixed internal step
    lod: (reduced_distance: 12.0, reduced_step_hz: 30.0, freeze_distance: 40.0),
    chains: [(
        name: "ponytail",
        joints: ["tail_0", "tail_1", "tail_2"],   // root first, each the child of the previous
        stiffness: 0.15,                 // 0..1 per step; 1 keeps the animated pose
        damping: 0.1,                    // 0..1 velocity lost per step
        gravity_dir: (0.0, -1.0, 0.0),
        gravity_power: 9.81,             // m/s^2
        hit_radius: 0.02,
        colliders: ["head", "neck"],
        enabled: true,
        joint_limits: [                  // v2, optional per-joint angle limits (radians)
            (joint: "tail_0", cone_half_angle: Some(0.6), twist_min: Some(-0.25), twist_max: Some(0.25)),
            (joint: "tail_1", cone_half_angle: Some(0.9)),
        ],
    ), (
        name: "antenna",
        joints: ["antenna_0", "antenna_1"],
        tuning: Some((frequency_hz: 4.0, damping_ratio: 0.2)),   // replaces stiffness and damping
        stretch: 0.1,                    // 0..0.9 of its length a bone may lengthen or shorten by
        root_travel: 0.02,               // metres the first joint may leave its animated position
    )],
    colliders: [
        (name: "head", joint: "head", offset: (0.0, 0.08, 0.0), shape: Sphere(radius: 0.11)),
        (name: "neck", joint: "neck", shape: Capsule(radius: 0.05, tail: (0.0, 0.1, 0.0))),
    ],
)
```

The first joint of a chain is rotated to follow the second; every later joint is simulated. Without `stretch` and
`root_travel` only rotations are written: the first joint keeps its animated position and every bone its length.
When `joint_limits` is present (ADR-15980), each limited joint's bone direction is clamped inside its
`cone_half_angle` around the animated rest direction in the parent's simulated frame during the fixed Verlet
constraint step, and its bone-axis twist relative to the bind pose is clamped to `[twist_min, twist_max]`. The
clamps keep the bone's length (with `stretch`, the length it has at that moment). Chains with empty `joint_limits`
(including all v1 files) execute the unconstrained path bit-identically.

**Pipeline cook (ADR-15980):** `regia cook` (`regia_asset_pipeline::spring_cook`) validates `.spring.ron` v1 and
v2 files without panicking and cooks them as canonical v2 RON bytes under type path
`regia_animation::SpringBoneSetup` (importer `"spring_ron"`).

Details: `book/agents/spring-bones.md`, `book/how-to/create/spring-bones-authoring.md`, ADR-237, ADR-15797,
ADR-15980, ADR-16722.
