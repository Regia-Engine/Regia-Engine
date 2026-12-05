# `.riggraph.ron` — Rig Graph document (format v1)

Loader: `regia_animation::rig_graph::RigGraphDocument::from_ron_str`. Canonical writer:
`RigGraphDocument::to_ron_string` (an unchanged document re-saves byte for byte). Registry name
`rig-graph`, spec 104 (ADR-10312), format batch 3 (v0.8). A Rig Graph document is the editor's
posing rig: controls bound to the joints and chains of one skeleton, a constraint stack, an
optional mirror setup and pose presets, addressed by joint *names* so a re-import that keeps the
names keeps the rig working. It is an authoring asset (`rigs/hero.riggraph.ron`); nothing reads it
in a shipping game.

Frozen like every content format (`docs/specs/12-assets.md` § 4a): the loader reads
`format_version` before the typed parse (a newer file is refused by its number even when its body
no longer parses), reads v1 only (there is no migrator yet; any other version is
`no migrator from riggraph.ron vN`), refuses unknown fields at any depth (a misspelled field is a
load error, never a silent default), and `cargo xtask check-formats` hashes the serde shape
(`rig-graph` in `docs/formats/format-hashes.ron`). `regia upgrade-project` checks a v1 file
(it must load) and leaves it byte for byte. Fuzz target `riggraph` (parse, validate, write);
corpus `crates/regia_agent/tests/fixtures/format-corpus/rig-graph/v1.ron`.

```ron
(
    format_version: 1,
    // None = no mirroring offered. One simultaneous swap of the paired tokens; a token matches
    // only as a segment delimited by the start or end of the name or by `_`.
    mirror: Some((
        axis: X,
        pairs: [("_l", "_r")],
    )),
    chains: [
        // TwoBone covers exactly three joints (root, middle, tip). Fabrik and Ccd take any length.
        (name: "ArmL", root: "upperarm_l", tip: "hand_l", solver: TwoBone,
         iterations: None, tolerance: None, limits: None),
        (name: "ArmR", root: "upperarm_r", tip: "hand_r", solver: TwoBone,
         iterations: None, tolerance: None, limits: None),
        // iterations 1..=256 (None = 16); tolerance in meters, finite and > 0 (None = 1e-4).
        // limits: None | Uniform(<limit>) | PerJoint([(joint, limit)]), the graph ChainIK shape.
        (name: "Spine", root: "pelvis", tip: "head", solver: Fabrik, iterations: Some(24),
         tolerance: None, limits: Some(Uniform(Cone(max_swing: 0.6, min_twist: -0.3, max_twist: 0.3)))),
    ],
    controls: [
        (
            name: "hand_l",
            shape: Box,                  // Null | Box | Sphere | Circle | Arrow (draw only)
            size: 0.06,                  // meters at rest
            color: None,                 // None = theme default, else Some((r, g, b)) in 0..1
            // Joint(joint, offset) relative to a joint, or World(offset) in the rig-root frame.
            space: Joint(joint: "hand_l", offset: (translation: (0.0, 0.0, 0.0),
                         rotation: (0.0, 0.0, 0.0, 1.0), scale: (1.0, 1.0, 1.0))),
            binding: IkEffector(chain: "ArmL"),  // Fk(joint, translate) | IkEffector(chain) | IkPole(chain)
            mode: Ik,                    // Fk | Ik (an IkPole control is always IK-side)
            mirror_of: Some("hand_r"),   // derived by the editor, never authored
        ),
        (
            name: "hand_r", shape: Box, size: 0.06, color: None,
            space: Joint(joint: "hand_r", offset: (translation: (0.0, 0.0, 0.0),
                         rotation: (0.0, 0.0, 0.0, 1.0), scale: (1.0, 1.0, 1.0))),
            binding: IkEffector(chain: "ArmR"), mode: Ik, mirror_of: Some("hand_l"),
        ),
        (
            name: "arm_pole_l", shape: Sphere, size: 0.04, color: Some((1.0, 0.6, 0.1)),
            space: Joint(joint: "upperarm_l", offset: (translation: (0.0, 0.2, 0.0),
                         rotation: (0.0, 0.0, 0.0, 1.0), scale: (1.0, 1.0, 1.0))),
            binding: IkPole(chain: "ArmL"), mode: Ik, mirror_of: None,
        ),
        (
            name: "spine_01_fk", shape: Circle, size: 0.08, color: None,
            space: Joint(joint: "spine_01", offset: (translation: (0.0, 0.0, 0.0),
                         rotation: (0.0, 0.0, 0.0, 1.0), scale: (1.0, 1.0, 1.0))),
            // translate: true lets an FK drag move the joint (default false; the root always may).
            binding: Fk(joint: "spine_01", translate: false), mode: Fk, mirror_of: None,
        ),
    ],
    constraints: [
        // Point(target) | Orient(target) | Parent(target) | Aim(target, axis, up); applied after
        // FK and IK in listed order. weight in [0, 1].
        (name: "spine_aims_hand", on: "spine_01_fk",
         kind: Aim(target: "hand_l", axis: (0.0, 0.0, -1.0), up: None),
         weight: 1.0, enabled: true, maintain_offset: true),
    ],
    poses: [
        // Full local TRS per joint over a source: Bind or Clip(clip, time).
        (name: "aim_idle", source: Bind, joints: [
            (joint: "spine_01", rotation: (0.0, 0.0, 0.0, 1.0), translation: (0.0, 0.0, 0.0),
             scale: (1.0, 1.0, 1.0)),
        ]),
        (name: "walk_contact", source: Clip(clip: "Walk", time: 0.25), joints: []),
    ],
)
```

The example is authored against a skeleton `pelvis` → `spine_01` → `head`, with
`upperarm_l` → `lowerarm_l` → `hand_l` and `upperarm_r` → `lowerarm_r` → `hand_r` under
`spine_01` (the test `loads_the_published_format_example` compiles it).

Every field is written by the canonical writer; an omitted list reads as empty and an omitted
`Option` as `None` (`translate` reads as `false`), and the next save writes them out. Floats are
written in their shortest round-trip form.

## Validation

`from_ron_str` takes text only, so it runs the checks a document can fail on its own. Each refusal
carries the lowercase code of spec 104 § 9 (`RigGraphLoadError::code`):

| Code | Load error of `from_ron_str` |
|---|---|
| `invalid_document` | not RON, a missing or wrong-typed field, an unknown field, a missing `format_version`, or any version but 1 |
| `duplicate_control`, `duplicate_chain`, `duplicate_constraint`, `duplicate_pose` | two controls, chains, constraints or presets share a name |
| `duplicate_chain_span` | two chains share the same root and tip |
| `duplicate_binding` | a chain has a second `IkEffector` or a second `IkPole` control |
| `unknown_chain` | an `IkEffector` or `IkPole` names a chain the document lacks |
| `unknown_control` | a constraint's `on` or `target` names a control the document lacks |
| `cyclic_constraint` | the constraints form a cycle (a control constrained to itself included; disabled constraints count) |
| `bad_setting` | `iterations` outside 1..=256, `tolerance` not finite or not > 0, `weight` outside [0, 1] or not finite |
| `bad_mirror` | the mirror pairs overlap (a token in two pairs, or a pair of one token twice) |

The checks that need the target skeleton run in `RigGraphDocument::compile(&skeleton)`, which
resolves names to indices once (`CompiledRigGraph`). They are not load errors of the `&str`
loader:

| Code | `compile(&skeleton)` error |
|---|---|
| `unknown_joint` | a `Joint` space, an `Fk` joint, a chain root or tip, or a preset joint is not in the skeleton |
| `chain_not_a_chain` | a chain's tip is not a descendant of its root |
| `chain_not_two_bone` | a `TwoBone` chain does not cover exactly three joints |
| `bad_mirror` | with `mirror` set: a joint's partner is missing, the partner map breaks the hierarchy, a partner control binds something other than the mirror of what its partner binds, or `mirror_of` differs from the derived partner |

## Layout sidecar

The editor writes `<name>.riggraph.layout.ron` beside a document (panel and canvas ordering). It
is editor-only, unversioned beyond `format_version: 1`, safe to delete, and not a registry format:
`regia upgrade-project` and `check-formats` ignore it (the `.animgraph.layout.ron` precedent).

## Agent surface

The `riggraph.*` agent methods (`riggraph.open`, `riggraph.state`, `riggraph.control`,
`riggraph.chain`, `riggraph.constraint`, `riggraph.mirror`, `riggraph.pose`, `riggraph.solve`,
`riggraph.save`) open and save documents through these two functions, and every document edit they
make passes `validate()` before it is kept (spec 104 § 9, ADR-10790; reference on
`book/agents/rig-graph.md`).
