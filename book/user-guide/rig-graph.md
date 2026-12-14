# Rig Graph: posing with controls

A **Rig Graph** lets you pose a character by moving a few controls instead of turning joints one at
a time. Drag a hand and the arm bends to follow; turn the chest and everything above it turns with
it. The rig lives in a `.riggraph.ron` file next to the character. It names joints by name, so one
file works on any skeleton that uses the same joint names.

A Rig Graph is an editor tool. Poses you make with it stay in the editor (or in the file, as presets);
nothing from a Rig Graph runs in a shipping game.

## What is in a rig

- **Chains** are runs of joints that solve together: a **TwoBone** chain for an arm or leg (upper,
  lower, end joint), or a **Fabrik** or **Ccd** chain for a spine, neck or tail of any length.
- **Controls** are the handles you move. An **IK effector** drags the end of a chain, an **IK pole**
  picks which way the elbow or knee points, and an **FK** control turns (or, for a hips control,
  moves) one joint directly. Each control can switch between FK and IK without the pose jumping.
- **Constraints** tie controls together: **Point**, **Orient**, **Parent** and **Aim**, each with a
  weight, applied in the order listed.
- An optional **mirror** setup pairs left and right by name (`_l` with `_r`, for example), so a pose
  can be flipped to the other side, and dragging one hand can move the other to the mirrored place
  (**Mirror follow**).
- **Pose presets** are named poses stored in the file.

A rig for a game-style biped (`upperarm_l`, `lowerarm_l`, `hand_l`, `thigh_l`, …):

```ron
(
    format_version: 1,
    mirror: Some((
        axis: X,
        pairs: [
            ("_l", "_r"),
        ],
    )),
    chains: [
        (
            name: "ArmL",
            root: "upperarm_l",
            tip: "hand_l",
            solver: TwoBone,
            iterations: None,
            tolerance: None,
            limits: None,
        ),
        // ArmR, LegL, LegR and a Fabrik Spine follow the same shape.
    ],
    controls: [
        (
            name: "hand_l",
            shape: Box,
            size: 0.06,
            color: None,
            space: Joint(
                joint: "hand_l",
                offset: (
                    translation: (0.0, 0.0, 0.0),
                    rotation: (0.0, 0.0, 0.0, 1.0),
                    scale: (1.0, 1.0, 1.0),
                ),
            ),
            binding: IkEffector(
                chain: "ArmL",
            ),
            mode: Ik,
            mirror_of: Some("hand_r"),
        ),
        // ...
    ],
    constraints: [],
    poses: [],
)
```

The full file is `samples/anim_lab/assets/biped.riggraph.ron`; every field is described in
`docs/formats/riggraph-ron.md`. The editor writes the file in one fixed layout, so saving an
unchanged rig gives the same bytes and version control shows only real edits.

## Posing in the editor

Open **View ▸ Panels ▸ Rig Graph**. Type a path and press **Open** for an existing `.riggraph.ron`,
or **New** for a starter rig (two-bone arm chains, IK hand controls, an FK chest control and a
left/right mirror) when the character uses the demo biped's joint names, or an empty rig otherwise. A `.riggraph.ron` also opens from a double click in the Content Browser.
The rig poses the Animation editor's preview character, or the demo biped when none is loaded.

- Pick a control in the list, then drag it in the viewport, or use the **+X/−X/+Y/−Y/+Z/−Z** nudge
  buttons (IK controls move 5 cm, FK controls turn 10°).
- **FK** and **IK** switch the selected control's mode. The pose does not move when you switch.
- **Mirror pose** flips the whole pose left to right. **Mirror follow** makes a drag on one side
  solve the other side to the mirrored target.
- **Reset pose** goes back to the bind pose. **Seed <clip>** starts from a frame of one of the
  character's clips.
- Type a name and press **Save preset** to keep the pose in the file. **Apply <name>** brings it
  back and **Delete <name>** removes it. Presets are edits to the file, so save afterwards.
- Every gesture is one **Ctrl+Z** step. The panel works from the keyboard: Tab into the viewport,
  then the arrow keys move the selected control in the view plane (Shift+Up/Down along the depth
  axis), and Enter or Space selects the next control.

The pose row shows a 64-bit pose hash. Two poses with the same hash are the same pose, bit for bit.

## Results you can count on

- **Repeatable.** The same rig, starting pose and control moves give the same pose on every
  platform, bit for bit: the solvers run a fixed number of iterations and use the engine's
  deterministic math.
- **Mirror twice, get the original.** Mirroring a pose and mirroring it again gives back exactly
  the pose you started with.
- **Presets restore exactly.** A saved preset applied to the bind pose gives the same pose hash as
  the pose you saved, including after the file is closed and reopened.

## The anim_lab sample

`samples/anim_lab` runs a Rig Graph case on the demo humanoid with no downloaded content. It loads
`assets/biped.riggraph.ron`, poses the left hand, left foot and head (mirror follow solves the right
arm and leg), mirrors the pose, saves it as a preset, writes the file and reads it back, and applies
the preset. Its line in the lab's output reads:

```
anim_lab: rig graph 20 joints, 11 controls, 5 chains: 5 chain solves, worst residual ... m, mirror world error ..., pose <hash>
```

The test `cargo test -p anim_lab --test rig_graph_acceptance` checks the same run: every chain
reaches its target within 1 mm, the pose hash matches the library's own solve of the same inputs,
the mirror round trip is exact, and the preset restores the pose.

To time the solve on your machine, run the lab with `--rig-graph-budget`. It needs no downloads:
it builds a 60-joint rig (the demo humanoid plus five four-joint fingers on each hand) with 30
controls and 6 chains, runs 20,000 warm solve passes and prints the mean time per pass. The editor's
target for that size of rig is 0.5 ms per solve on a desktop.

```
cargo run -p anim_lab -- --rig-graph-budget
```

## For agents and scripts

Every panel action is also an agent method under the `riggraph.*` prefix: `riggraph.open`,
`riggraph.state`, `riggraph.control`, `riggraph.chain`, `riggraph.constraint`, `riggraph.mirror`,
`riggraph.pose`, `riggraph.solve` and `riggraph.save`. An agent edit and a panel edit are the same
edit, and each is one undo step. Parameters, results and error codes are on the
[Rig Graph (agents)](../agents/rig-graph.md) page.

## Limits

- Editor only: a game cannot load or solve a `.riggraph.ron` at run time.
- Posing happens in the panel's own front or side view. The level viewport's transform gizmo does
  not pose a rig yet, and chains and constraints are listed in the panel but edited in the file or
  through `riggraph.chain` and `riggraph.constraint`.
- A preset stores every joint of the pose, so a preset made on one skeleton applies only to
  skeletons with the same joint names.
- Seeding a pose from a running game (`riggraph.pose` op `snapshot`) is not available yet.
