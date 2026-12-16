# Spec 104 — Rig Graph: editor posing over the existing solvers (`regia_animation::rig_graph`)

Status: proposed (ADR-10312). v0.8 editor wave 2, plan item E-12, the deferred editor feature
P-205 of ADR-7752 ("rig controls and posing in the level viewport"). The plan's decision 4
(whether wave 2 is in v0.8 "complete") is answered: the owner ruled editor wave 2 in on
2026-11-23 (O-WAVE2, ADR-10625 point 4). This spec is the spec-first requirement of ADR-7752's
deferral list.

## 1. Need and scope

Posing a character by hand in the editor today means rotating joints in the Skeleton viewer's
joint tree — numeric, no manipulators, no bend-preserving IK, nothing that survives a skeleton
re-import, and nothing an agent can drive. The engine already ships the solvers a posing rig
needs (`ik::solve_two_bone`, `chain_ik::solve_chain` with FABRIK and CCD, `aim_ik`, joint
limits, poles: spec 17 § 3); what is missing is the **authoring layer** that turns them into a
mouse-driven, document-backed workflow.

This spec defines the **Rig Graph**: a document of manipulators (**controls**) bound to joints
and chains of an imported skeleton, with FK and IK posing, a small constraint stack, mirroring,
pose presets, a Rig Graph editor panel, **posing in the level viewport** (P-205), and the
agent surface (`riggraph.*`). It reuses the existing solvers unchanged; it adds no new solver.

**Editor-only in v0.8.** A Rig Graph document is an authoring asset. The runtime's posing path
stays the anim graph's IK nodes (spec 17 § 3) and the drivers document (`.drivers.ron`); nothing
here runs in a shipping game. Runtime Rig Graphs and pose-to-clip keying are named follow-ups
(§ 14).

In scope: the document and its format; the deterministic solve (FK, IK, constraints, mirror);
the panel and viewport interaction; undo; the agent surface; pose presets; acceptance.
Out of scope: § 14.

## 2. What exists (at base `07fe7e6e76`)

- Solvers as pure functions on a `Pose` (local-space SoA TRS buffer, `regia_animation::pose`):
  `ik::solve_two_bone` (analytic two-bone with pole), `chain_ik::solve_chain` (FABRIK or CCD,
  any chain length, `JointLimit` cone/hinge sets, pole, iteration cap), `aim_ik::solve_body_aim_with`.
  All are deterministic, allocation-free once warm, and already graph nodes (`.animgraph.ron` v4).
- Editor animation tooling (spec 17 § 5, `book/agents/animation-editor.md`): Anim Graph, Clip and
  Skeleton panels; the preview rig (`editor.anim_rig`: built-in biped "demo", a selected entity's
  `SkinnedMesh` + clips, or a `.glb`); `editor.sample_into` (sample a clip into joint entities and
  read TRS back); the timeline widget; a 64-bit pose hash in the recorder.
- The authoring sidecar `.animedit.ron` v1 (sockets, IK chain *names*, notifies, curves; the
  two-bone chains there feed graph nodes — they do not pose anything by themselves).
- Drivers `.drivers.ron` v1 (twist chains, helpers, driver curves, pose-space correctives) —
  runtime rig *responses*, not manipulators.
- Editor conventions this spec follows: every edit is one entry on the shared undo stack;
  graph-like documents keep canvas positions in an editor-only `.layout.ron`; panels are
  capturable offscreen (`editor.capture_panel`); agent edits and panel edits write the same bytes.

## 3. Terms and model

- **Control** — a named transform manipulator the user grabs. It has a *rest transform* in a
  *space*, a *binding* to the skeleton, a *mode* (FK or IK), a draw *shape*, and a *mirror*
  partner. Controls are the only posing interface: joints are never picked directly.
- **Chain** — a named root→tip parent chain of joints, with `solver: TwoBone | Fabrik | Ccd`,
  `iterations`, `tolerance` and the same `JointLimit` sets the graph's `ChainIK` uses. An
  `IkEffector` control bound to a chain drives its target; an `IkPole` control drives its pole.
- **Constraint** — a relation between two controls (`on` and `target` are both control names;
  validation rule 4 of § 4), evaluated after FK/IK in listed order. Four kinds in v0.8:
  `Point`, `Orient`, `Parent`, `Aim` (§ 5.4).
- **Working pose** — the editor-session pose being manipulated: a `Pose` over the rig's skeleton,
  seeded from a *source* (`Bind`, `Clip { clip, time }`, `Graph { graph, parameters,
  advance_steps }` — the Anim Graph preview's own evaluation, so an animator poses *on top of*
  a graph-driven pose — or the current snapshot), owned by the Rig Graph panel, never written
  to the level's entities (the preview rig renders it), and restored exactly across undo.
  Presets store only `Bind` or `Clip` sources (a graph pose is reproducible but expensive to
  pin; the preset keeps full TRS anyway, and a `Graph` seed is a session action).
- **Mode switch** — flipping a control (or a selection) between FK and IK with no pose pop
  (§ 6).

One Rig Graph document is authored against one skeleton's joint names, as a standalone asset
(`rigs/hero.riggraph.ron`). Joint *names*, not indices: a re-import that keeps names keeps the
rig working (an index-based document would silently mis-bind), and two characters that share a
naming scheme can share a rig.

## 4. The `.riggraph.ron` v1 document

Loader `regia_animation::rig_graph::RigGraphDocument::from_ron_str`, registry name
`rig-graph`, format **v1** (first version; frozen like every content format, spec 12 § 4a).
Format batch 3 row: § 13. Versioning rules as `animedit`: peek `format_version`, refuse newer,
run registered migrators (none at v1).

```ron
(
    format_version: 1,
    // Mirror setup; None = no mirroring offered.
    mirror: Some((
        axis: X,                       // reflection plane normal through the skeleton origin
        pairs: [("_l", "_r")],         // one simultaneous swap of delimited segments (§ 5.5)
    )),
    chains: [
        (
            name: "ArmL",
            root: "upperarm_l", tip: "hand_l",
            solver: TwoBone,            // TwoBone needs root..tip of exactly 3 joints
            // Fabrik | Ccd may use any length; iterations capped 1..=256 by the loader
            iterations: None,           // None = the Rig Graph default (TwoBone: 1 pass; Fabrik/Ccd: 16; the graph node's is 24)
            tolerance: None,            // meters; None = 1e-4 (the Rig Graph default; the graph node's is 1e-3)
            limits: None,               // same shape as the graph's ChainIK: None | Uniform | PerJoint
        ),
        (name: "Spine", root: "pelvis", tip: "head", solver: Fabrik, iterations: Some(24),
         tolerance: None, limits: None),
    ],
    controls: [
        (
            name: "hand_l",
            shape: Box,                 // Null | Box | Sphere | Circle | Arrow; draw-only
            size: 0.06,                 // meters at rest; viewport scales with distance
            color: None,                // None = theme default; else 0..1 rgb hint
            space: Joint(joint: "hand_l",
                         offset: (translation: (0.0, 0.0, 0.0), rotation: (0.0, 0.0, 0.0, 1.0),
                                  scale: (1.0, 1.0, 1.0))),   // or World(offset)
            binding: IkEffector(chain: "ArmL"),
            mode: Ik,                   // Fk | Ik
            mirror_of: None,            // derived (§ 5.5), never authored: the save writes the derived partner
        ),
        (
            name: "arm_pole_l", shape: Sphere, size: 0.04,
            space: Joint(joint: "upperarm_l",
                         offset: (translation: (0.0, 0.2, 0.0), rotation: (0.0, 0.0, 0.0, 1.0),
                                  scale: (1.0, 1.0, 1.0))),
            binding: IkPole(chain: "ArmL"), mode: Ik, mirror_of: None,
        ),
        (
            name: "spine_01_fk", shape: Circle, size: 0.08,
            space: Joint(joint: "spine_01",
                         offset: (translation: (0.0, 0.0, 0.0), rotation: (0.0, 0.0, 0.0, 1.0),
                                  scale: (1.0, 1.0, 1.0))),
            binding: Fk(joint: "spine_01", translate: false),  // translate: true (default false) also
            mode: Fk, mirror_of: None,                          // lets an FK drag move the joint; the skeleton's root always may (§ 5.2)
        ),
    ],
    constraints: [
        (
            name: "spine_aims_hand", on: "spine_01_fk", kind: Aim(
                target: "hand_l", axis: (0.0, 0.0, -1.0), up: None),
            weight: 1.0, enabled: true, maintain_offset: true,
        ),
    ],
    poses: [
        // Named presets: full local TRS per joint over a named source.
        (name: "aim_idle", source: Bind, joints: [ (joint: "spine_01", rotation: (0,0,0,1), translation: (0,0,0), scale: (1,1,1)), /* … */ ]),
    ],
)
```

Validation refuses a bad document. `RigGraphDocument::from_ron_str` is the `&str` loader (the
`AnimEditDocument::from_ron_str` shape) and takes no skeleton, so it reports only the load
errors marked below. A check that needs the skeleton runs in `compile(&skeleton)` and is not a
load error of that function.

1. Unique control, chain, constraint and pose names (`duplicate_control`, `duplicate_chain`,
   `duplicate_constraint`, `duplicate_pose`). Load error.
2. Every `IkEffector`/`IkPole` chain name exists in this document (`unknown_chain`). Load error.
   Whether a `space::Joint` joint, an `Fk` joint or a chain root or tip exists on the target
   skeleton (`unknown_joint`) is not a load error: `from_ron_str` has no skeleton argument, and
   the check runs in `compile(&skeleton)` only.
3. A chain's root..tip is a parent chain (`chain_not_a_chain`, the same check the graph's
   `ChainIK` runs), and `TwoBone` covers exactly three joints (`chain_not_two_bone`). Both walk
   the skeleton, so both fail `compile(&skeleton)` and neither is a load error of `from_ron_str`.
4. Constraint `on`/`target` names resolve to controls (`unknown_control`); the constraint graph
   is acyclic (`cyclic_constraint`). Load errors.
5. `iterations` in 1..=256, `tolerance` finite and > 0, `weight` in [0, 1] (`bad_setting`).
   Load error.
6. Mirror pairs are disjoint (`bad_mirror`, a load error). A token matches a name only as § 5.5
   defines it: delimited by the start or the end of the name or by `_`. `hand_left` is not the
   partner of `hand_right` under `("_l", "_r")`.
7. No two chains share the same root and tip (`duplicate_chain_span`), and a chain has at most
   one `IkEffector` and at most one `IkPole` control (`duplicate_binding`): both keep the chain
   and pole partners of § 5.5 unique. Load errors.
8. With `mirror` set, checked at `compile(&skeleton)`: every joint's partner (§ 5.5's `swap`)
   is in the skeleton, and the partner map respects the hierarchy, so the partner of a joint's
   parent is the parent of the joint's partner, and a root's partner is a root (`bad_mirror`).
   Without this the local-TRS route of § 5.5 would not equal the world-space definition. A
   control whose partner control (§ 5.5) exists must bind the mirror of what it binds (an `Fk`
   control the partner joint, an `IkEffector` or `IkPole` control the partner chain) with the
   same binding kind and `space` kind, and a loaded `mirror_of` must equal the derived partner
   or be `None` when there is none (`bad_mirror`).

Unknown fields are refused (the v4 IK record rule of spec 17 § 3: a misspelled field is a load
error, never a silent default). `mode` is meaningful for `Fk` and `IkEffector` bindings only; an
`IkPole` control is always IK-side (its `mode` field is ignored). Documents validate against a
*skeleton*: `compile(&skeleton)` resolves names once to indices (`CompiledRigGraph`, mirroring
`CompiledRig` of the driver system) and evaluates without name lookups. Layout (canvas/panel
ordering) lives in the
editor-only `<name>.riggraph.layout.ron` beside the asset, safe to delete, unversioned beyond
`format_version: 1` — the animgraph layout precedent, not a registry row.

*As built (work item R-02 `v08-rig-graph-format`, ADR-10751).* The format lives in
`regia_animation::rig_graph::format`, re-exported from `rig_graph`: `RIGGRAPH_FORMAT`
(`"rig-graph"`), `RIGGRAPH_FORMAT_VERSION` (1), `RIGGRAPH_SUFFIX`, `RIGGRAPH_LAYOUT_SUFFIX`,
`RigGraphDocument::from_ron_str(text)` and `to_ron_string()`, `RigGraphLoadError` with `code()`,
`riggraph_schema_fingerprint`, `riggraph_migration_sources` (empty) and `check_riggraph_ron`
(`regia upgrade-project`'s check). The loader reads only v1; any other version, v0 included,
is `no migrator from riggraph.ron vN`. Not-a-v1-document failures (syntax, a missing or unknown
field, the version) carry `invalid_document`; a refused document carries its rule's code. The
loader also compares the text's keys against the canonical re-encoding, so an extra key inside
a reused shared type (a `LocalBind` offset, a `JointLimit` payload) is refused here, although
those types' own formats ignore it. Every field is written on save; an omitted list or `Option`
reads as empty or `None`. Page: `docs/formats/riggraph-ron.md`; fuzz target `riggraph`; corpus
`rig-graph/v1.ron`.

## 5. Evaluation (deterministic solve)

`rig_graph::solve(compiled, working_pose, inputs) -> Pose` is a pure function: same pose and
inputs, same output, on every platform (f32 ops in a fixed order; the solvers it calls are
already held to that bar). One solve pass, in order:

1. **Seed** — the working pose starts from its source (bind pose, a clip sample at a time, or
   the snapshot handed in).
2. **FK** — for every `Fk`-mode control with an input this pass: the input (a target world or
   parent-space TRS from the gizmo or the agent) is converted into the bound joint's *local* TRS
   through the control's space (`Joint` space: relative to the joint's current parent frame;
   `World`: through the rig root's world transform). Rotation and scale always; translation only
   where the binding allows it — the skeleton's root joint, or `translate: true` on the `Fk`
   binding (default `false`) — so a stray drag cannot stretch limbs.
3. **IK** — for every `Ik`-mode `IkEffector` with a target this pass, chains in document order:
   `TwoBone` → `solve_two_bone` (pole from that chain's `IkPole` control if it moved, else the
   current elbow line); `Fabrik`/`Ccd` → `solve_chain` with the chain's `iterations`
   (Rig Graph default 16) and `tolerance` (Rig Graph default 1e-4 m — this document's own
   `None` defaults; the graph `ChainIK` node's serde defaults are 24 and 1e-3), joint limits
   applied by the solver. An unreachable target leaves the solver's best convergence (the
   existing solvers' behavior; the residual is reported, § 9).
4. **Constraints** — in listed order, each with `weight` and `maintain_offset` (the offset from
   the control's rest relationship, captured at compile time or when the constraint was added):
   `Point` moves the control's position to the target's (offset kept), `Orient` rotates to the
   target's, `Parent` composes the target's TRS before the control's own offset (a temporary
   space override), `Aim` rotates the control so its `axis` (default −Z, the engine convention)
   points at the target control's position, `up` optional. A constraint on an `IkEffector`
   re-solves its chain once (bounded: each chain re-solves at most once per pass; later
   constraints see the earlier result, matching the driver system's document-order rule).
5. **Mirror** — if the pass moved a control that has a mirror partner, the partner chain is
   solved to the mirrored goal: the moved control's target, expressed in the skeleton-root frame,
   put through the sign-flip table below.

   *Partners* (derived once at compile time from `mirror.pairs`, each unique by § 4 rules 7-8).
   A joint's partner is the joint map `m` below. A control's partner is the control named
   `swap(name)`, or none when no control has that name. A chain's partner is **the** chain
   whose root is `m(root)` and whose tip is `m(tip)` (at most one, because no two chains share a
   root and tip); when there is none, the chain has no partner. Its pole partner is the partner
   chain's single `IkPole` control. A chain whose root and tip are their own partners (a
   centerline chain such as `Spine`) is its own partner: the pass does not mirror-follow it, and
   only the whole-pose mirror (`riggraph.pose { op: "mirror" }`) reflects its joints. A chain or
   control without a partner is never mirror-followed.

   *Definition.* The mirror plane passes through the skeleton origin with normal `axis` (X, Y or
   Z of the skeleton-root frame); R is the reflection through it. The mirrored pose `p′` is the
   pose whose world transforms are `W′(j) = R · W(m(j)) · R` for every joint `j`, where `m` is
   the joint partner map below.

   *Route (pinned, bit-exact).* The solve never derives local TRS from mirrored world matrices
   (world→local through f32 matrix or quaternion inverses does not round-trip bit-exactly). It
   mirrors local TRS directly: `L′(j) = R · L(m(j)) · R` for every joint, each joint's local TRS
   taken relative to its parent and a root joint's relative to the skeleton-root frame (the plane
   passes through that frame's origin, so there is no offset term). Because the partner map
   respects the hierarchy (§ 4 rule 8: the partner of a joint's parent is the parent of its
   partner), this equals the world-space definition in exact arithmetic. For an axis-aligned R the
   similarity is sign flips only:

   | `axis` | translation `(x, y, z)` → | rotation quaternion `(x, y, z, w)` → | scale |
   |---|---|---|---|
   | `X` | `(−x, y, z)` | `(x, −y, −z, w)` | copied |
   | `Y` | `(x, −y, z)` | `(−x, y, −z, w)` | copied |
   | `Z` | `(x, y, −z)` | `(−x, −y, z, w)` | copied |

   (The rotation column is `q′ = f ⊗ q ⊗ f⁻¹` with `f` the 180° rotation about the plane normal;
   as matrices `R = −F`, so `R·Q·R = F·Q·F`.) No normalization, no hemisphere flip of `q`, no
   arithmetic but negation: IEEE 754 negation is exact and is its own inverse on every value,
   signed zeros and NaN payloads included, and the token swap is an involution (`m(m(j)) = j`),
   so `mirror(mirror(p)) == p` holds bit for bit (compared with `f32::to_bits`). That is the
   pinned oracle (§ 12.2), with no epsilon. The world-space equality
   `W′(j) = R · W(m(j)) · R` is a separate check after FK accumulation, with a stated tolerance
   of 1e-5 (meters on translation, absolute on each rotation-matrix entry): it compares
   accumulated f32 products, so it is not a bit-exact claim.

   *Joint partner map.* `m(j)` is the joint named `swap(name(j))`, where `swap` replaces every
   matched token by the other token of the same pair, all pairs at once (one simultaneous
   substitution over the original name, never a second pass over names already rewritten). A
   token matches only when it is delimited by the start or the end of the name or by `_`.
   `hand_left` is not the partner of `hand_right` under `("_l", "_r")`: `_l` is not a delimited
   segment of `hand_left`, and `_r` is not a delimited segment of `hand_right`. A substring
   replace of `_l` would rewrite `hand_left` and still pass the test vector below, so that
   non-match is part of the rule. A name that holds no matching token is its own partner: a
   centerline joint such as `pelvis` mirrors onto itself, its local TRS reflected by the table.
   A name whose swap is a different name that is not in the skeleton fails `compile` with
   `bad_mirror` (§ 4 rule 8).

   *Test vector* (the R-01 unit test checks it bit for bit). `axis: X`, `pairs: [("_l", "_r")]`,
   a three-joint skeleton with root `pelvis` and children `hand_l` and `hand_r`; local TRS in,
   local TRS out:

   | Joint | Input translation / rotation / scale | Mirrored (from its partner) |
   |---|---|---|
   | `hand_l` | `(0.25, -1.5, -0.0)` / `(0.5, 0.5, 0.5, 0.5)` / `(1.0, 2.0, 1.0)` | from `hand_r`: `(0.125, 0.0, 3.0)` / `(0.0, -0.0, -0.0, 1.0)` / `(1.0, 1.0, 1.0)` |
   | `hand_r` | `(-0.125, 0.0, 3.0)` / `(0.0, 0.0, 0.0, 1.0)` / `(1.0, 1.0, 1.0)` | from `hand_l`: `(-0.25, -1.5, -0.0)` / `(0.5, -0.5, -0.5, 0.5)` / `(1.0, 2.0, 1.0)` |
   | `pelvis` | `(0.0, 1.0, 0.0)` / `(0.0, 0.70710677, 0.0, 0.70710677)` / `(1.0, 1.0, 1.0)` | from itself: `(-0.0, 1.0, 0.0)` / `(0.0, -0.70710677, -0.0, 0.70710677)` / `(1.0, 1.0, 1.0)` |

   Mirroring the output again gives the input bit for bit, signs of zeros included (`pelvis`'s
   translation x goes `0.0 → -0.0 → 0.0`; `hand_r`'s identity rotation comes back as
   `(0.0, 0.0, 0.0, 1.0)`, not `(0.0, -0.0, -0.0, 1.0)`).

The pass is what a gizmo drag runs (once per pointer move) and what `riggraph.solve` runs
(once per call). Nothing wall-clock, no convergence loops with unbounded iterations, no
allocation after warm-up (the SoA pose and scratch FK buffers are reused; the solvers already
promise this). Solves carry a `tracing` span (`rig_graph::solve`); a full-body interactive
solve budget is in § 10.

## 6. FK/IK switching (no pop)

- **FK → IK**: the chain solves *to where it already is*. The effector control's target is
  seeded from the current pose's tip world transform (the control snaps to the tip; the pose
  hash does not change — the acceptance pins this).
- **IK → FK**: the solved local rotations of the chain's joints are written into their `Fk`
  bindings' rest-relative values, and the effector's target is discarded. The pose hash does not
  change either.
- A mode switch is one undo entry and one document field (`mode`), recorded per control.
  Switching a *selection* is one entry for the whole selection.
- An `IkEffector` whose chain has no `IkPole` control keeps the current bend (pole derived from
  the pre-solve joint line) — switching modes never changes the bend direction.

## 7. Editor surface

**Rig Graph panel** (a new panel beside Anim Graph/Clip/Skeleton, `editor.capture_panel {
panel: "rig_graph" }`): opens/creates one `.riggraph.ron` against the current preview rig
(the same `editor.anim_rig` sources); a control tree (chains as groups), an inspector for the
selected control (name, shape, size, space, binding, mode, mirror partner), the chains and
constraints lists, the pose-preset row (save current working pose under a name; apply; rename;
delete), the source picker (Bind / Clip+time / Graph preview / snapshot), and the mirror toggle. Every widget
is a focusable control with a keyboard path (the panel a11y rules of spec 19).

**Viewport posing (P-205).** With a rig selected and the Rig Graph tool active, controls draw
at their world transforms in the level viewport (shape per control, `size` in meters scaled by
distance, theme-colored, mirror partners tinted). Interaction:

- Picking: ray vs the control's shape bounds, nearest wins; `Alt`-click pick-through selects the
  control behind. Selected controls show the standard transform gizmo (translate for `IkEffector`
  and `IkPole`, rotate for `Fk`, both for `World`-space FK roots).
- A drag is *one* undo entry on release (the same `finished` rule as the timeline's drags); the
  working pose updates per pointer move (a solve per move), the preview rig renders it live.
- Double-click a joint-chain segment selects its chain's effector; the mode buttons (or `Tab`
  over a selection) switch FK/IK per § 6.
- View modes: Controls / Bind skeleton / Both; hide per control (the eye in the tree, an
  editor-view state, not the document).
- The working pose is never written into level entities; it lives in the panel (and undo stack)
  until saved as a preset, mirrored, reset to the source, or exported (§ 9 `riggraph.pose`).
- Keying (ANI-05, ADR-13254): the working pose keys into a clip of the preview rig at one time,
  one undo entry restoring the whole clip: by default the clip and time it was seeded from (else
  the Clip panel's) and the joints that differ from the clip there; or the joints of named
  controls; or every joint (`riggraph.key`). The gizmo list and the pick are `riggraph.viewport`
  and `riggraph.pick`.
- Pointer gestures (ADR-13591): controls draw as outlines at their pick size with a 6-point
  on-screen floor (the pick uses the same floor). A press on a control starts a move on the plane
  through it facing the camera (translating controls and skeleton-root FK controls, the "both"
  handle) or a turn about the camera's axis through it (FK controls; `Shift` turns a root); `Esc`
  cancels with nothing pushed; `K` keys the pose (as `riggraph.key {}`) and says so on the panel's
  message line and in a notification. Keys act while the pointer is over the pane and no widget other
  than the pane has the keyboard (ADR-14214): `K` while the pane holds it or no widget does; `Tab`
  only while the pane came into the frame with it (egui then moves the focus on). With no widget
  holding the keyboard, `Tab` gives the focus to the first focusable widget of the frame and switches
  nothing; the `Tab` that moves the keyboard focus onto the pane, or off a badge inside it, only moves
  the focus.
  The rig stands at `riggraph.viewport`'s `rig_to_world` (identity by default), not
  over a level entity. `riggraph.gesture` drives the same gestures with level-space rays.

**Undo.** One entry per: control add/remove/rename/re-bind, mode switch (per selection), drag
(release), constraint add/remove/edit, chain edit, preset save/apply/rename/delete, source
change. The shared stack, so `editor.undo` interleaves correctly with level edits.

## 8. Runtime role

None in v0.8. The document is desktop-editor-only (`regia_editor`, `regia_asset_pipeline` — the
editor-crate dependency rule of AGENTS.md § 5). `regia_animation::rig_graph` (types, compile,
solve) is runtime-safe code with no editor dependency, so a later runtime posing feature can
adopt it without a move; nothing under `regia_animation` may depend on `regia_editor`.

## 9. Agent surface (rule 8; book page `book/agents/rig-graph.md`)

The `riggraph.*` prefix is fixed (project ruling, ADR-10625); the method names after it are
planned names (ADR-7752's convention: the building lane confirms each and records it on the agent
page and in `book/COVERAGE.md`). All are served by the editor (`editor_not_running` elsewhere),
all edits one undo entry each, all state readable headless:

- `riggraph.open { path?, create?, rig?: "demo"|"selected"|"gltf" }` — open or create the
  document against a preview rig; returns `{ path, skeleton, valid, error, counts }`.
- `riggraph.state { joints? }` — document summary (controls with mode/space/binding/shape,
  chains, constraints, presets, validation) plus the working pose's source and 64-bit pose hash.
- `riggraph.control { op: "add"|"remove"|"rename"|"set"|"mode", … }` — author controls
  (`set` shallow-merges like `editor.anim_set_node`; `mode` takes a list of controls for a
  one-entry selection switch).
- `riggraph.chain { op: "add"|"remove"|"set", name, root, tip, solver, iterations?, tolerance?,
  limits? }`.
- `riggraph.constraint { op: "add"|"remove"|"set", name, on, kind, weight?, enabled?,
  maintain_offset? }`.
- `riggraph.pose { op: "get"|"set"|"bind"|"clip"|"graph"|"snapshot"|"mirror"|"reset"|"preset", … }` —
  `get { joints? }` returns the same joint TRS shape `editor.sample_into` returns; `set { joint,
  translation?, rotation?, scale? }` writes one joint's local TRS (one undo entry per call);
  `clip { clip, time }` seeds; `graph { graph?, params?, advance? }` seeds from the Anim Graph
  preview's evaluation (the same evaluator `editor.anim_preview` runs, fixed 60 Hz steps at the
  preview's default speed 1.0 — the speed slider does not scale a seed — so
  the same inputs give the same seed); `preset { op: "apply"|"save"|"rename"|"delete", name }`.
- `riggraph.solve { control, translation?, rotation?, steps? }` — the headless drag: moves one
  control (fixed `steps`, default 1, 1..=64 — deterministic sub-stepping for large moves), runs
  one solve pass per step, returns `{ pose_hash, moved: [joints], residual_m }` (the chain
  solver's final tip distance; `None` for pure-FK controls).
- `riggraph.save { path? }` — canonical RON (byte-identical re-save of an unchanged document).

Error codes (lowercase ascii, on the book page): `rig_not_open`, `invalid_document`,
`duplicate_control`, `duplicate_chain`, `duplicate_chain_span`, `duplicate_binding`,
`duplicate_constraint`, `duplicate_pose`,
`unknown_control`, `unknown_chain`, `unknown_constraint`, `unknown_joint`, `unknown_preset`,
`chain_not_a_chain`, `chain_not_two_bone`, `cyclic_constraint`, `bad_setting`, `bad_mirror`,
`solve_diverged` (a `steps` run whose per-step joint move exceeds 1 m — a numeric blow-up guard).

COVERAGE rows and the `book/agents/rig-graph.md` page (parameters, error codes, an end-to-end
build-a-rig-and-pose example) ship with work item R-04 (§ 13); `book/SUMMARY.md` gets the page row.
`editor.capture_panel`'s panel list grows by `rig_graph` (schema-additive).

## 10. Performance and determinism notes

- Targets (recorded, not gates, until measured on the test machine): one full-body interactive solve
  (60 joints, 30 controls, 6 chains) ≤ 0.5 ms desktop (the editor is desktop only, spec 19
  § 10.20); viewport control drawing ≤ 0.1 ms per frame at 100 controls (gizmo lines, no
  meshes) — both under `tracing` spans (`rig_graph::solve`, `rig_graph::draw`).
- Determinism: fixed iteration counts (never derived from frame time); identical inputs give
  bit-identical poses across platforms for the solve path (the solvers' f32 ordering is already
  pinned by their tests; the constraint pass composes in listed order).
- No per-frame allocation when warm; the working pose and scratch FK buffers are owned by the
  panel and reused across solves.
- Tests use counters, fixed steps and the pose hash; no wall-clock asserts, no sleeps.

## 11. What is stored, where

| Thing | Where | Frozen? |
|---|---|---|
| Controls, chains, constraints, mirror setup, pose presets | `.riggraph.ron` v1 (registry `rig-graph`, batch 3 row § 13) | yes, from v1 |
| Working pose | editor session + undo stack only; exportable as a preset or through `riggraph.pose` | no (never on disk alone) |
| Panel/canvas layout | `<name>.riggraph.layout.ron` (editor-only, deletable) | no (animgraph-layout precedent) |
| View state (hidden controls, view mode) | editor view state (spec 19's per-user per-project rule) | no |

Authored sockets and two-bone chain *names* stay in `.animedit.ron` v1: a Rig Graph chain is a
separate record (different lifetime, shared by FK posing and IK). The panel's "import chains"
button copies an `animedit` chain's joints into Rig Graph chains on request, never implicitly.

## 12. Tests and acceptance (each new test fails on the base: nothing here exists)

1. **Format** (R-02): a v1 document round-trips byte-identically through canonical RON; unknown
   fields, duplicate names, cycles and out-of-range settings each fail
   `RigGraphDocument::from_ron_str` with their named error. `unknown_joint` and
   `chain_not_a_chain` are not errors of that `&str` loader: they need the skeleton and fail
   `compile(&skeleton)` (§ 4 rules 2-3, § 12.2). The corpus fixture `rig-graph/v1.ron` loads;
   the fuzz target `riggraph` (parse + validate) runs 5 s clean; `regia upgrade-project`
   recognizes the suffix.
2. **Solve** (R-01): on a 3-joint two-bone fixture, an `IkEffector` move reaches a reachable
   target within 1 mm (the spec 17 § 6 IK bar) and keeps the pole side; a `Fabrik` spine chain
   reaches within its tolerance at pinned iterations; a constraint pass applies in order
   (two constraints, each observable alone); `mirror(mirror(p)) == p` bit-exact (`f32::to_bits`)
   over 1,000 seeded poses of the demo biped; the § 5.5 test vector matches bit for bit; a
   hand-mirrored asymmetric fixture pose matches hand-computed joint values; the mirrored pose's
   world transforms equal `R · W(m(j)) · R` within the § 5.5 tolerance of 1e-5; a skeleton whose
   partner map breaks the hierarchy fails `compile` with `bad_mirror`; a missing joint name fails
   `compile(&skeleton)` with `unknown_joint`, and a root..tip that is not a parent chain fails
   it with `chain_not_a_chain` (neither code is a `from_ron_str` load error); with mirrored `ArmL`/`ArmR`
   chains and a centerline `Spine`, moving `hand_l` solves exactly `ArmR` as its partner and
   leaves `Spine` alone; a document with two chains over the same root and tip fails with
   `duplicate_chain_span`.
3. **Mode switch** (R-01): FK→IK and IK→FK leave the pose hash unchanged on the same fixture;
   the undo stack restores the mode fields.
4. **Panel/viewport** (R-03): picking selects the nearest control under a seeded ray (the
   existing gizmo test harness); a scripted drag is one undo entry; `editor.capture_panel`
   renders the panel offscreen; every panel control has a keyboard path (the a11y tree test);
   the source picker offers Bind / Clip+time / Graph preview / snapshot, and a Graph seed
   re-seeds the working pose from the preview's evaluation with the § 12.5 hash oracle.
5. **Agent** (R-04): the end-to-end test builds the biped's arm-chain + spine rig and poses it
   through `riggraph.*` only (open → chain → control → solve → mirror → preset → save), then
   re-opens the file and reads the same state; every error code above fires once through the
   dispatcher; `editor.undo` reverts each edit class; `riggraph.pose { op: "graph" }` with the
   preview graph's params and steps (preview speed 1.0) seeds a working pose whose hash equals
   the Anim Graph preview's evaluated pose for the same inputs (posing on top of the graph,
   plan line E-12).
6. **Acceptance sample** (R-05): the `anim_lab` sample gains a Rig Graph case (build a rig for
   the sample biped, pose it, mirror, save a preset, reload, hash-equal); the measured solve
   budget of § 10 is recorded in `docs/progress.md` with the host.

## 13. Lanes

| Id | Lane | Builds | Sections | After | h |
|---|---|---|---|---|---|
| R-01 | `v08-rig-graph-solve` | `regia_animation::rig_graph`: document types, compile, FK/IK solve over the existing solvers, constraints, mirror, presets; unit tests of § 12.2-12.3 | § 3-§ 6, § 10 | spec merged (O-WAVE2 in, ADR-10625) | 4-5 |
| R-02 | `v08-rig-graph-format` | `.riggraph.ron` v1: loader `RigGraphDocument::from_ron_str` and canonical writer `to_ron_string`, registry row, migrator table, `upgrade-project`, corpus fixture, fuzz target, `docs/formats/riggraph-ron.md`, spec 12 batch 3 row | § 4, § 11, § 12.1 | R-01 | 3-4 |
| R-03 | `v08-rig-graph-editor` | Rig Graph panel + viewport posing (P-205), picking, gizmo, view modes, undo, `NewAssetKind`/open kinds, capture kind | § 7, § 12.4 | R-02 (opens and saves through R-02's `from_ron_str`/`to_ron_string`) | 4-5 |
| R-04 | `v08-rig-graph-agent` | `riggraph.*` methods, `book/agents/rig-graph.md`, COVERAGE + SUMMARY rows, error codes, headless drag | § 9, § 12.5 | R-03 | 3-4 |
| R-05 | `v08-rig-graph-acceptance` | `anim_lab` case, budget measurement, user-guide page, fragment truth pass | § 10, § 12.6 | R-02, R-04 | 3 |

Briefs staged as `queue/staged/v08/8170-v08-rig-graph-solve.job` … `8174-v08-rig-graph-acceptance.job`
(R-01 = 8170 … R-05 = 8174). About 17-23 work hours. The chain is serial:
R-01 → R-02 → R-03 → R-04 → R-05. R-03 waits for R-02 because the panel opens and saves documents
through R-02's `RigGraphDocument::from_ron_str` and `to_ron_string`.
Cross-cutting: R-02 adds a format row and fuzz target (the
lead runs `cargo xtask check-formats --update`; the contributor removes the `rig-graph` entry from
`docs/formats/proposed-formats.ron` in the same commit, per ADR-8019, and runs the fuzz-targets
and upgrade-project coverage tests); R-04 adds agent methods (the maintainers run `cargo xtask manual`
and `cargo xtask agent-snapshot --update`); R-03 grows the panel list (`book_cli_coverage`
untouched — no CLI subcommand).

**Spec 12 format batch 3 row** (appended by this change, `docs/specs/12-assets.md` § 4a):

| Format | v0.7.0 → v0.8.0 | Migrator | `upgrade-project` | Status |
|---|---|---|---|---|
| `rig-graph` (`.riggraph.ron`, spec 104) | new v1 (controls, chains, constraints, mirror, pose presets) | none (first version); any other version is `no migrator from riggraph.ron vN` | yes (parses and checks v1, refuses other versions) | spec ready (ADR-10312); work items R-01-R-05 (8170-8174); corpus `rig-graph/v1.ron`, fuzz `riggraph` |

## 14. Out of scope / follow-ups (each needs its own spec or an owner call)

Each row below is parked under O-SPECOUT (ADR-10625) unless it names a lane or says it is built:

- **Runtime Rig Graphs** (posing during play through this document): the anim graph's IK nodes
  and drivers are the runtime path; revisiting this is a vNext decision with a netcode-impact
  review (a posed rig is presentation state).
- **Pose-to-clip keying** (writing the working pose into a clip's keys at a time): the export
  shape here is `riggraph.pose`'s TRS list, the same as `editor.sample_into`; keying is a clip
  authoring feature of its own (spec 17 § 5's clip tools).
- More constraint kinds (IK-vs-Pole blending, twist, springy offsets), spline/ribbon controls,
  control shape libraries, onion skins of past poses, posing on the Crowd/retarget stacks.
- BodyAim-style posing chains (the runtime `BodyAim` node exists; a posing equivalent is a
  follow-up if the turret-posing case is asked for).

## 15. Sources

Design derived from public sources only (cleanroom § 2; no proprietary source consulted; terms
are Regia's own):

- Aristidou, A. & Laszlo, J. (2011). *FABRIK: A fast, iterative solver for the inverse
  kinematics problem.* Graphical Models 73(5), 243-260 — the `Fabrik` chain solver (already the
  engine's; reused unchanged).
- Wang, L.-C. T. & Chen, C. C. (1991). *A combined optimization method for solving the inverse
  kinematics problems of mechanical manipulators.* IEEE Trans. Robotics and Automation 7(4) —
  the CCD iteration (already the engine's; reused unchanged).
- Buss, S. R. (2004). *Introduction to Inverse Kinematics with Jacobian Transpose, Pseudoinverse
  and Damped Least-Squares methods.* Survey, UCSD — two-bone analytic solutions and pole
  handling context (the engine's `solve_two_bone` predates this spec).
- Public DCC rigging user documentation (behavior only: what a control, an FK/IK switch and a
  point/orient/parent/aim constraint *do* from a user's view) — workflow shape, no identifiers,
  no text, no engine named in Regia docs.
- Regia's own design: the document model, constraint pass order and `maintain_offset`, the
  mirror (defined in world space, computed on local TRS by the § 5.5 sign-flip route), mode-switch pop-freeze, pose presets, the agent surface, and
  the composition with the existing solvers (provenance row appended by this change;
  `docs/provenance.md`).
