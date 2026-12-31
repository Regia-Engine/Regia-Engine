# 80 — Material graph editor (T2.4 remainder)

Status: proposed (ADR-2318). Version line: v0.4.0 "content creation" (`docs/versions.md`), master plan row
"Material graph + editor" (`docs/master-plan.md`). Parent spec: `specs/22-tier2.md` T2.4; contract: `specs/13` § 7.

## 1. Purpose

`regia_matgraph` already has everything T2.4 asks for on the engine side: the `.matgraph.ron` format (v2: math,
texture sampling, UV ops, time, world/view vectors, Fresnel, parameters, functions, static switches, world position
offset), compile errors that name their node, instances, the permutation cache, the cooked form, the runtime and
the `material.graph_*` agent methods. What T2.4 still lacks is the **editor**: "a node graph producing WGSL ...
live preview + compile errors mapped back to nodes". This spec adds that editor and nothing in the runtime.

## 2. What is built

A desktop-only editor module `regia_editor::matgraph_editor` (the editor is desktop-only, AGENTS.md § 5):

1. **Document model** (`model.rs`, pure, no egui): the open `MaterialGraph` plus canvas positions, with typed
   edit operations — add, replace, remove, rename (references follow), connect, disconnect, set or clear a surface
   output, move, replace the params / textures / switches / shading blocks. Operations refuse bad names; a graph
   that does not compile is still a valid document (the errors are shown, not enforced), as with
   `material.graph_set`.
2. **Pin model** (in `regia_matgraph::pins`): `Node::input_slots()` names every input slot of a node kind in
   order (`["a", "b", "t"]` for `Lerp`, the optional `lod` of `Sample`, a `Call`'s argument names), and
   `Node::set_input(slot, value)` rewires one. `inputs()` / `map_inputs()` are unchanged. A disconnected required
   input holds the empty name `""`, which the compiler already reports as an error on that node.
3. **Diagnostics**: every edit compiles the graph (`compile_unvalidated_with`, the fast path, no shader
   composition) and maps each `CompileError` to a canvas target: a node (`"rgb"`), the node a function-expansion
   error came from (`"worn/out"` → `"worn"`), a declaration (`"param:tint"`), an output slot (`"output:normal"`),
   or the whole graph. The canvas paints a node with errors red and lists its messages under it.
4. **Undo**: each edit is a snapshot command (`MatGraphEdit`) on the editor's shared `UndoStack`, so `editor.undo`
   and Ctrl+Z revert graph edits in order with level edits. Node drags coalesce into one entry per node. An entry
   belongs to the document it was made in: after another graph is opened it does nothing, so an undo cannot write
   one graph's snapshot over another. Opening over unsaved work: the panel warns on the first press of New or Open,
   and `editor.matgraph_open` answers `discarded_unsaved: true`.
5. **Canvas** (`panel.rs`): an egui-snarl canvas (`egui-snarl` is already a workspace dependency, used by the
   anim graph editor). One output pin per node; one input pin per slot; a **Surface** sink node with the eight
   surface outputs. Right-click the canvas to add a node by kind; right-click a node to delete, duplicate or wire
   it to an output. The side panel edits the selected node as RON (any field of any kind), the declaration
   blocks as RON, and shows the live preview.
6. **Live preview**: the graph's material on the built-in sphere through the editor's frame renderer (the same
   renderer the Material panel and thumbnails use; inline pipeline build, so the first preview frame draws the
   graph). The preview compiles with full validation (`compile_with`); textures load from the project. A preview
   that cannot compile keeps the last good image and says why.
7. **Noise node (format v4)**: T2.4 lists noise, which no node provided. `Noise { input, octaves }` is
   fractal gradient noise (`Float`, 0..1) at a `Float`, `Vec2` or `Vec3` position, 1–8 octaves. The gradient
   lattice uses an integer hash of the cell (no permutation table, no texture), so every device and both
   stages pick the same lattice gradients (the blend is float math); it may feed `world_position_offset`.
   `Wind` is the v3 node. `Noise` is the v4 node: `.matgraph.ron` is v4 and
   `.matfunc.ron` (which holds nodes too) is v3; the `3 → 4` and matfunc `2 → 3` steps only move the version (migrators registered, rows in
   `regia upgrade-project`). Graphs without noise generate the same code and pipeline keys as before.
8. **Layout sidecar** `<graph>.matgraph.layout.ron`: `(format_version: 2, positions: { "node": (x, y) }, comments:
   [...], reroutes: [...])`. Editor-only, never cooked, safe to delete (nodes without a position are laid out by
   depth). It follows the `.animgraph.layout.ron` precedent; it is not a frozen content format (`specs/12` § 4a
   lists content the runtime reads). v2 (ADR-9700) added comment frames and edge reroute points with serde
   defaults, so v1 files load with neither; a reader seeing a newer version ignores the file and lays out by depth.

## 3. API shape

```rust
// regia_matgraph::pins (new, additive)
impl Node {
    pub fn input_slots(&self) -> Vec<(String, Option<&str>)>;     // (slot name, wired node or None)
    pub fn set_input(&mut self, slot: &str, node: Option<String>) -> Result<(), String>;
    pub fn default_of(kind: &str) -> Option<Node>;                  // a new node of a kind, inputs unwired
    pub const KINDS: &[&str];                                       // every kind `default_of` accepts
}
impl SurfaceOutputs {
    pub const SLOTS: [&str; 8];
    pub fn get(&self, slot: &str) -> Option<&str>;
    pub fn set(&mut self, slot: &str, node: Option<String>) -> Result<(), String>;
    pub fn rename(&mut self, from: &str, to: Option<&str>) -> usize;   // rewire or clear outputs naming `from`
}

// regia_editor::matgraph_editor
pub struct MatGraphDoc { pub graph: MaterialGraph, pub layout: BTreeMap<String, [f32; 2]> }
pub struct MatGraphEditor { pub path, pub doc, pub revision, pub diagnostics, pub toast, .. } // world resource
pub struct Diagnostics { pub ok: bool, pub errors: Vec<Diagnostic>, pub key: Option<u64>, pub graph_hash: Option<u64>,
                         pub warnings: Vec<String>, pub signatures, pub stale }   // for_target(&Target) -> messages
pub struct Diagnostic { pub target: Target, pub source: Option<String>, pub message: String }
pub enum Target { Graph, Node(String), Param(String), Texture(String), Switch(String), Function(String), Output(String) }
pub fn edit(world: &mut World, label: &str, merge_key: Option<String>, f: impl FnOnce(&mut MatGraphDoc) -> Result<R, String>) -> Result<R, String>;
pub fn layout_path(graph: &Path) -> PathBuf;
pub fn matgraph_editor_panel(ui: &mut egui::Ui, world: &mut World, device: Option<&RenderDevice>);
```

Refined by the code (ADR-5814): `Diagnostics` keeps the errors in compiler order, each with its canvas target and the
compiler's own target string (`"worn/out"`), and answers per target through `for_target`; it also carries the
graph hash, the warnings (switch count, stale calls) and the § 11 signatures and stale calls. `Target` also names a
static switch declaration (`"switch:x"`) and a function definition (`"function:x"`).

## 4. Agent-protocol surface

Editor-side methods (`regia_editor::matgraph_editor::agent`, page `book/agents/material-graph-editor.md`):

| Method | Does |
|---|---|
| `editor.matgraph_open { path?, create? }` | Open a `.matgraph.ron` (and its layout) or start a new graph |
| `editor.matgraph_state { ron? }` | Nodes with kind, position, input slots and their errors; outputs; declarations; `ok`, `errors`, `dirty`, `revision` |
| `editor.matgraph_edit { op, ... }` | One edit: `add`, `set`, `remove`, `rename`, `connect`, `disconnect`, `output`, `move`, `params`, `textures`, `switches`, `shading` |
| `editor.matgraph_compile { include_wgsl?, switches? }` | Full compile with validation: `key`, `graph_hash`, param and texture slots, errors by node, permutation count, the shipped permutation policy per profile (`policy`, § 6) |
| `editor.matgraph_preview { width?, height? }` | Render the preview sphere: PNG (base64), mean and center color |
| `editor.matgraph_save { path? }` | Save graph and layout atomically |

Mutating methods use `Permission::EditScene` and land on the undo stack. Errors use the shared codes `F0002` (bad
parameters, unknown op), `F0003` (no graph open) and `F0011` (no GPU for the preview), plus the method codes
`matgraph_edit_refused` (an edit the model refuses), `matgraph_preview_failed` and `matgraph_save_failed`.

## 5. Determinism

Edits are pure functions of the document; the compile is deterministic (`graph_hash` and `key` are structural).
Layout positions for nodes without one are a function of the node's depth from the outputs and its name order,
not of map iteration order or time. The preview uses the editor frame quality (no jitter) and time 0.

## 6. Shader-permutation policy (`master-plan` § 5.5a)

The editor adds no shader axis: a graph is one `material_surface` splice per permutation, and permutations come
only from static switches. `editor.matgraph_compile` reports `permutations` (2^switches, the bound the cook's
enumeration will list, saturating) and refuses no graph; the state and the canvas warn when a graph declares more
than `PERMUTATION_WARN_SWITCHES` = 4 switches (16 permutations), the point where one graph alone takes a large share
of a profile's pipeline budget.

The policy itself shipped in v0.2.8 (ADR-2026, `regia_render::permutation_policy`): the cook lists every graph
pipeline set per render profile, `ship_check` holds each profile to its budget, and a shipping build draws an
unlisted graph with the standard surface. The editor keeps that policy in force and does not add to it:
`editor.matgraph_compile` answers `policy`, the shipped `enumerate_profile` run over the open graph's own
permutations (every switch combination, at most `POLICY_MAX_PERMUTATIONS` = 64) for each real-time preset of a
desktop or Android package (`platform_presets`), with that profile's default `PermutationBudget` and
`CompileCostModel`. It reports per profile the sets, pipelines, modules, estimated cold compile time and whether
this graph alone would exceed the budget (`model::policy_cost`). Recut on v034 (2026-11-02): this paragraph replaces
the earlier "out of scope" note, which predates the shipped policy.

## 7. Tests and acceptance

- `regia_matgraph`: `Noise` in both stages passes naga and `spirv-val` (`all_nodes`), octave and input-type
  errors name the node; a v2 graph and a v1 function keep their nodes and load at the current versions
  (matgraph v4, matfunc v3).
- `regia_editor` preview: a noise base color gives many gray levels on the sphere, a constant few (GPU, skips
  without one).
- `regia_matgraph` unit tests: `input_slots` and `set_input` cover every kind; `set_input` then `inputs()` agree;
  `default_of` for every name in `KINDS` round-trips through RON; `SurfaceOutputs::get/set` for every slot.
- `regia_editor` unit tests (model): add/connect/disconnect/remove/rename keep references consistent; rename
  rewrites outputs and inputs; a removed node's dependants carry an error naming them; diagnostics map
  a `worn/out` error to the call node `worn` (the prefix is the call node's name); layout sidecar round-trips; open → edit → save → reopen is identical.
- Agent tests: open a fixture, wire a graph through `editor.matgraph_edit`, `editor.matgraph_state` reports
  `ok: true` and the edges; `editor.undo` reverts the last edit; a broken edge reports the node; `save` writes both
  files; `editor.matgraph_preview` renders a lit sphere on lavapipe (skips with no adapter).
- No golden images: the preview test checks coverage and that a red base color reads red.
- Recut on v034 (2026-11-02): `regia_matgraph` `default_graphs_unchanged` pins the WGSL digests and pipeline keys
  of the shipped graphs (the three asset graphs, the format example, an inline-function graph in both switch
  states) to their v034 values, so the v3 bump is proven not to move a default material; `policy_cost` runs the
  shipped enumeration per profile; a headless panel test drives the agent (open, add, connect, compile, save,
  reopen) and draws the panel over the same document; agent paths outside the project and graph texture or
  function paths with `..` or an absolute path are refused.

## 8. Platforms

Linux, Windows: the editor builds as today. Android aarch64: the editor is not built; `regia_matgraph`'s new
`Node` helpers are plain Rust and build everywhere (the Android check `cargo ndk -t arm64-v8a check -p regia`
covers `regia` and does not include the editor). macOS: a shipping platform (ADR-8821; `crates/regia_platform/src/platform/macos.rs`), no change.

## 9. Performance budget

The fast compile on each edit is under 1 ms for a 50-node graph (the `graph_build_speed` test bounds the compile
path already); it runs only when the revision changes, never per frame. The preview renders only when the
compiled key, parameters or panel size change (≤ 1 render per edit, editor quality, 256² default). The panel
draw has a `tracing` span.

## 10. Out of scope

Further node kinds (Voronoi / cellular noise, gradient-of-noise normals), the cook-time pipeline enumeration
and budget (§ 6), and live debugging of graph values in a running game (PIE). Per-node previews (§ 12) are the
editor's view of intermediate values (ADR-9700). (The function canvas and instance editing in the canvas, listed
here before, are § 11; the preview on custom meshes is § 12.)

## 11. Function canvas, instances in the canvas, collapse and expand (ADR-2490)

Added on v036 (2026-11-04), editor only (no format change):

1. **Tabs.** The editor holds several documents (graph, function, instance), one tab each; undo follows the
   tab its step was made in. `editor.matgraph_open` replaces the active tab as before.
2. **Function canvas.** A `.matfunc.ron` opens with its `Input` nodes and an **Outputs** sink; the node tools
   are the graph's. It compiles in a generated harness that borrows a calling graph's declarations (`context`,
   default the graph tab it was opened from); errors map to its nodes and outputs. The signature (inputs,
   output names) is one undoable edit; save writes the function and its layout sidecar.
3. **Signatures in callers.** A `Call` node's pins follow its function's signature (file functions too). A call
   that no longer fits is stale (a warning on the node and in `stale`); **Fix signature** rewires it (one
   undo step). `editor.matgraph_function_users` lists the project's graphs that use a function file.
4. **Collapse / expand.** A selection becomes a function (inline or a new `.matfunc.ron`), replaced by one
   `Call` per output that keeps the output node's name; the compiled WGSL of a single-output collapse equals
   the code before (comments aside). Expand is the inverse. Each is one undo step (a written function file
   included).
5. **Instances.** A `.matinst.ron` opens on its parent's graph read-only; overridden parameters are
   highlighted and edited on their `Param` nodes and in the side panel; save writes the instance file only,
   exactly as `MaterialInstance::to_ron` writes it. (Built since, w8-editor-smalls-z: the Content
   Browser's New ▸ **Material instance** picks the parent graph and creates the file with exactly those
   bytes — `editor.create_asset { kind: "material_instance", path, parent }`; § 11.5 of the book page
   `book/agents/content-browser.md`.)
6. **Agent.** `editor.matgraph_function_open/_signature/_collapse/_expand/_fix/_users`,
   `editor.matgraph_instance_open/_set`, `editor.matgraph_tabs`; codes `matgraph_collapse_invalid`,
   `matgraph_expand_invalid`, `matgraph_read_only`, `matgraph_instance_invalid`. (Since
   w8-editor-smalls-z: `editor.matgraph_find`, the non-mutating twin of the canvas node search
   `editor.matgraph_search` — same listing, no `add` — so a read-only agent can list results.)

Tests: a collapse (inline and to a file) leaves the normalized WGSL unchanged and expand restores it; a
signature change marks both users stale and the fix rewires one; an instance override written from the canvas
equals the instance API's bytes and the parent is never written; undo restores the graph, instance and
function-file bytes; undo of a parked tab's step edits that tab.

## 12. Stage 2: preview shapes, typed inspector, canvas productivity, per-node previews, level hookup (ADR-9700)

Added for v0.6.0 Stage 2 (2026-11-12), editor only (no `.matgraph.ron` / `.matfunc.ron` change):

1. **Preview shapes.** The graph preview and the Material panel draw on a sphere, a cube, a plane or a project
   `.glb` / `.gltf` (its first part, centered and scaled to the frame, at most 250 000 vertices); dragging the image
   orbits the camera and a slider turns the light. A mesh that fails to load keeps the last image and says why.
2. **Typed inspector.** The selected node's values are typed rows (`inspector::fields` / `set_field`): drag values
   and a color picker for constants, dropdowns for names and enums, the texture picker with a thumbnail, the
   parameter's default with its type's widget, `Noise` octaves clamped to 1..8, a function picker for `Call`. Each
   change is one edit; a drag coalesces. RON stays as an Advanced row.
3. **Canvas productivity.** Fuzzy node search (Space or Tab on the canvas); a wire dropped into empty space opens it
   filtered to the kinds that can take the wire and wires the new node. Copy, cut and paste within and across tabs
   (RON of the nodes and relative positions; clashing names renamed, references follow, references outside the
   copy unwired). Shift+drag box select; align and distribute. Comment frames and reroute points in the layout
   sidecar v2 (§ 2.8).
4. **Per-node previews.** A toggle shows a swatch per node: the node routed to an unlit base color in a derived
   graph (fast compile path), rendered only when the revision changes, capped per frame, cached by pipeline key. As built (ADR-7451): the
   cache holds at most `NODE_PREVIEW_SWATCH_CAP` (256) swatches, least recently used out first.
5. **Level hookup.** Apply to selection assigns the open graph or instance to the selected meshes'
   `MeshSource.material` (the content browser's drop edit, one undo step; as built, ADR-7451: all owners are
   captured before any changes, so a refused owner leaves every owner unchanged and no undo step); the Content Browser's New menu makes
   material graphs and functions.
6. **Agent.** `editor.matgraph_preview { shape, mesh?, yaw?, pitch?, light_yaw? }`, `editor.material_preview`,
   `editor.matgraph_node_fields`, `editor.matgraph_node_set`, `editor.matgraph_search`, `editor.matgraph_clipboard`,
   `editor.matgraph_arrange`, `editor.matgraph_annotate`, `editor.matgraph_node_preview`,
   `editor.matgraph_apply_to_selection`, `editor.create_asset { kind: "material_graph" | "material_function" }`;
   codes `matgraph_preview_mesh_failed`, `matgraph_node_missing`, `matgraph_apply_refused`, `material_preview_failed`.

Tests (`matgraph_editor/s2_tests.rs`, the panel test): a red base color reads red with coverage on the cube, the
plane and a project mesh (lavapipe; skips with no adapter); the typed rows and the RON path give identical nodes for
every kind in `Node::KINDS`; a 3-node selection pasted into a second tab compiles to the same normalized WGSL; a v1
layout loads under v2 and v2 round-trips byte for byte; a `Noise` node's swatch has many gray levels and a
constant's few; undo restores the graph and layout bytes for paste, cut, a typed field, align, a comment, a reroute
and a search-add; a headless panel test drives open, search-add, a typed edit, copy and paste, apply to selection
and save.

### 12.1 Canvas finish (ADR-9970, v0.6.0 Stage 2 follow-up)

As built (2026-11-12), editor only, layout sidecar still v2 (no new field):

1. **Rerouted wires.** An input with reroute points that is wired to an existing node gets no egui-snarl wire; the
   canvas draws it as one curve from the output pin through the points, in order, to the input pin
   (`matgraph_editor::canvas::reroute_path`, a uniform Catmull-Rom curve with level phantom ends). egui-snarl 0.12 has
   no wire hook, so the pins record where snarl placed them and the curve is painted into a shape slot reserved
   behind the nodes. Points drag on the canvas (one undo step per drag); double-click adds a point after one,
   right-click removes one. Agent twin: `editor.matgraph_annotate { op: "reroute_set" }`.
2. **Comment frames.** The header strip (28 canvas points) moves the frame and the nodes inside it (a node is inside
   when its position, its top-left corner, lies in the frame at the start of the drag); edges and corners resize it
   (at least 40 points a side); double-click edits the text. One undo step per drag. The side list stays. Agent twin:
   `comment_set { index, rect | min + max, move_nodes? }` (answers `moved`).
3. **Material panel preview.** Rendered only when (material value, shape and mesh path, yaw, pitch, light turn,
   size) changes; a failed render waits for one of those to change too.

*Superseded by § 12.2 (ADR-7730): wire clicks are built.* Not built: adding a reroute point by clicking a plain wire (snarl owns wire hits; points come from
`reroute_set` or by double-clicking a point), disconnecting a rerouted wire by right-clicking the wire (right-click the input
pin's menu or Clear in the side list).

### 12.2 Gaps closed (ADR-7730, w11)

As built (2026-11-14), editor only except item 3, no format change:

1. **Live function tabs.** A graph or instance compiles a function file that is open in a function tab from the
   tab's definition, saved or not (diagnostics, compile, preview, swatches, policy count); a function tab is checked
   against its calling graph's open tab as it is now, else the graph read when it opened (§ 11.2's snapshot). A
   function tab previews its calling graph with its definition (else its first output, unlit).
2. **Wire clicks.** The canvas draws plain wires as cubic Béziers it can reconstruct (snarl `Bezier3`, a fixed frame)
   and hit-tests them by subdivision, and rerouted wires as their polylines: a click adds a reroute point, a
   right-click on a rerouted wire disconnects it. This replaces § 12.1's "Not built" paragraph.
3. **Shared expansions.** `regia_matgraph`'s lowering gives calls of one function with the same arguments one
   expansion, so a multi-output collapse equals the code before (§ 11.4's single-output rule now holds for any).
4. **WGSL view and Function users** in the side column, the panel twins of `editor.matgraph_compile { include_wgsl }`
   and `editor.matgraph_function_users`.
5. **Visible swatches** are pinned: § 12.4's cap evicts only swatches of off-screen nodes.

### 12.3 Preset conversion and normal-map variance (ADR-13386)

The Material panel converts preset `.material.ron` files to editable `.matgraph.ron` files through
`editor.material_convert_to_graph` (`book/agents/material-analyzer-convert.md`). Factors become
parameters, maps become sample nodes, and unsupported inherited or shading state is reported in
`lost`. A direct tangent-space `UnpackNormal` normal output preserves the standard surface's
filtered normal-map variance: the generated roughness uses the existing Toksvig helper and frame
specular-AA gate and floor. The sample is reused; no saved format changes. Normal expressions
that explicitly blend, scale, or supply world-space normals keep their existing authored response.
Acceptance: a converted textured material matches the preset preview for packed and occlusion-only
ORM, masked and blended opacity, and normal/emissive maps; constant-normal graphs gain no variance term.

## 13. Graph cleanup, ignored outputs and texture defaults (ADR-13418)

Editor only, no format change. Code: `crates/regia_editor/src/matgraph_editor/tidy.rs` (world commands and pure
helpers) and `agent_tidy.rs` (agent methods).

1. **Graph cleanup.** A node is *reachable* when a sink slot (a surface output of a graph, a named output of a
   function) or a layer entry's mask reads it, directly, through the inputs of other reachable nodes, or through a
   named reroute (a usage reads its declaration). Clean up removes every other node,
   with its canvas position and reroute points, as one undo step ("clean up graph"). A function keeps its `Input`
   nodes, which show the signature on the canvas even while nothing reads them. Refused: an instance (read-only),
   and a document with nodes whose sink and layer masks read nothing (cleanup would empty it; wire an output first). Nothing to
   remove pushes no undo entry. Surfaces: the toolbar's **Clean up** button (after Redo; the status line answers
   "Removed N unused nodes") and `editor.matgraph_cleanup { dry_run? }`.
2. **Ignored outputs.** The surface outputs that the shading does not read are dimmed on the canvas sink (weak text
   color for the pin and its label), and a tooltip on the pin gives the reason:
   - `unlit: true`: metallic, roughness, normal, occlusion and emissive (the unlit path writes base color only;
     alpha and world position offset still apply);
   - `alpha_mode: Opaque`: alpha (Mask, Blend, Premultiplied and Additive read it).
   A dimmed pin still accepts a wire, so switching the mode back does not lose work. A function tab has no surface
   outputs and dims nothing; an instance tab follows its parent's shading. The list is computed from the shading
   alone (eight slots, no graph walk) once per canvas draw, in the `matgraph_ignored_outputs` trace span. Agent
   twin: `editor.matgraph_ignored_outputs`, which also says whether each ignored output is wired.
3. **Texture defaults.** A data output takes one channel of a texture: occlusion R, roughness G, metallic B (the
   packed occlusion-roughness-metallic layout; a grayscale map has the same value in all three), and normal through
   `UnpackNormal`. When a wire into the sink makes a data output read a `Sample` or `Triplanar` node, the editor:
   - inserts a `Swizzle { channels: "<c>" }` (or `UnpackNormal`) between the sample and the output, placed 180
     canvas points right of the sample;
   - switches the texture declaration to `Linear`, unless base color or emissive also samples the same texture (it
     keeps its current color space; if that is `Srgb`, the status line says which output keeps it).
   An output that already reads one channel of a sample (a one-channel `Swizzle`) or its decode only gets the color
   space. The wire and the defaults are two undo steps, so one undo keeps the raw wire. Base color, emissive, alpha
   and world position offset are never changed. Instances are refused (read-only); functions are left alone (their
   textures are the caller's). Surfaces: every sink wire on the canvas (drag, node menu "Drive output", keyboard
   connect), and `editor.matgraph_texture_defaults { slot }` after a raw `matgraph_edit { op: "output" }`.

## 14. Project-wide shared material values (MAT-07, ADR-14897)

Builds on the frozen `.matparams.ron` v1 and `.matgraph.ron` v7 schemas (ADR-14432) with no saved-format bump.

1. **GPU uniform table (`regia_render::shared_material_params`).** One 16 KiB uniform buffer
   (`array<vec4<f32>, 1024>`, `@group(2) @binding(9)`, within the downlevel uniform limit on all
   platforms) holds all loaded shared parameter sets, with slot 0 reserved as `[0.0; 4]`. Each graph
   material's uniform block appends `shared_bases: vec4<u32>` holding up to four set base offsets
   (`MAX_SHARED_PARAM_SETS = 4`). Only dirty slot ranges upload via `queue.write_buffer` on frame
   prepare; steady frames perform zero uploads, rebuild no pipelines or bind groups, and bump
   `material_epoch` only when values or set bases actually change.
2. **Compiler (`regia_matgraph::compile`).** `Node::SharedParam { set, name, ty }` resolves against
   loaded `.matparams.ron` sets and emits `shared_params[min(material.shared_bases[set_slot] + entry_slot, 1023u)]`
   with the matching component swizzle. Reading a fifth distinct set fails compile with a
   binding-budget diagnostic naming the node. A set marked missing from disk compiles with each
   entry's last known default baked as a constant literal and records a warning. Values never enter
   shader keys (`GraphCode::key`).
3. **Runtime registry and scopes (`regia_matgraph::shared_values`).** `SharedMaterialValues` holds
   live sets keyed by path/name, indexed by stable `SharedSetId` / `SharedEntryId`. Unknown set or
   entry writes return structured errors without panicking and log once per unknown name; type
   mismatches and non-finite components are rejected. Sets carry `SharedParamScope::Project` (persists
   across level reloads) or `SharedParamScope::Level` (reset to asset defaults when `LevelLoaded`
   fires; levels may declare level-scoped sets via `LevelSharedParamSet`).
4. **Editor document model and undo (`regia_editor::matgraph_editor::shared_values`).**
   `SharedValuesEditor` opens, creates, edits, and saves `.matparams.ron` files on the editor's single
   global `UndoStack` (with `merge_key` coalescing for default drags). Default edits push directly to
   `SharedMaterialValues` and `RuntimeRenderer` with zero graph compiles. Renaming an entry rewrites
   every referencing `Node::SharedParam` across open tabs and project `.matgraph.ron` files in one
   undoable command; deleting a read entry converts every reading node into a constant node holding the
   entry's last default in one undoable command so undo restores both the entry and every reader.
5. **Agent surface (`book/agents/shared-material-values.md`).** Runtime: `render.shared_value_get`,
   `render.shared_value_set`, `render.shared_value_reset`. Editor: `editor.shared_values_create`,
   `editor.shared_values_open`, `editor.shared_values_state`, `editor.shared_values_edit`,
   `editor.shared_values_save`, `editor.shared_value_refs`, plus `editor.matgraph_edit { op: "shared_sets" }`.
   Interactive egui panels, node dropdown/swatch widgets, instance read-only lists, and Content Browser
   integration ship in Part B.

## 14. Material layer stacks (ADR-14904)

Builds on the `.matlayer.ron` v1 and `.matgraph.ron` v7 schemas (ADR-14432) without modifying any frozen content
format. Core composition lives in `regia_matgraph::layer_stack`, cook integration in
`regia_asset_pipeline::matgraph_cook`, and editor document/agent helpers in
`regia_editor::matgraph_editor::{layer_stack, agent_layers}`.

1. **Reusable layer assets and stack ordering.** A material graph lists up to `MAX_MATERIAL_LAYERS` (8)
   `MaterialLayerSlot` entries in `MaterialGraph::layers`, stored in bottom-to-top priority order. Index `0` is the
   anchored base layer: it stays enabled, stays at index `0`, cannot be moved or displaced, and cannot be removed
   while upper entries exist. Each slot references a project-relative `.matlayer.ron` asset and stores its own
   display name, optional blend reference (`blend`), optional owning-graph scalar mask node (`mask_node`), scalar
   weight in `0..=1`, enabled toggle, and per-slot parameter/texture overrides.
2. **Scoped symbol isolation.** During stack composition, every node, parameter, texture, static switch, function,
   and named reroute inside an active layer entry is renamed into a deterministic per-entry namespace. Parameters
   take the canonical name `layer_<slot>__<param>` (bounded to 64 ASCII identifier characters) and textures take
   `layer_<slot>__<texture>`. Two entries referencing the same `.matlayer.ron` asset therefore receive distinct
   uniform slots and overrides and never interfere with each other.
3. **Channel-by-channel stack composition.** Active entries are folded sequentially from index `0` up to the top:
   - Index `0` initializes the eight surface channels (`base_color`, `alpha`, `metallic`, `roughness`, `normal`,
     `occlusion`, `emissive`, `world_position_offset`).
   - Disabled entries are omitted from the fold while preserving every field and override in the saved document.
   - For each active upper entry (`index >= 1`), composition determines a scalar blend factor:
     - When neither `blend` nor `mask_node` is set and `weight == 1.0`, the entry overwrites the accumulated surface
       channels completely (channels left unwired by the replacing layer reset to their surface contract defaults).
     - Otherwise, an optional blend function (inline in `graph.functions` or a project-relative `.matfunc.ron`
       asset, which may declare `below_<slot>`, `layer_<slot>`, `mask`, or `weight` inputs and returns `alpha` or a
       single `Float` output), optional `mask_node`, and scalar `weight` are combined and clamped via `Saturate` to
       `[0, 1]`. Each surface channel referenced by either side is interpolated with `Lerp`, and `normal` is
       renormalized (`Normalize`) after linear interpolation rather than left unnormalized.
   - Unused surface channels across all active entries remain unwired so vertex-offset or normal passes are not
     emitted unnecessarily.
4. **Shared surface inputs.** Any surface channel wired on the owning graph's `output` acts as a shared input
   delivered to every layer in the stack. A layer reads a shared channel with `Node::Input("<slot>")` (falling back
   to that channel's surface contract default when the owning graph leaves it unwired); layers without `Node::Input`
   nodes are unaffected.
5. **Limits, error handling, and previews.** Composition enforces at most 8 entries, checks total texture bindings
   against `GRAPH_TEXTURE_SLOTS` (7) and parameter slots against `MAX_PARAMS` (15) entry-by-entry (naming the entry
   that crosses the cap), rejects layers with zero wired outputs (falling back to entry `0` in full preview while
   reporting diagnostics), and skips missing upper `.matlayer.ron` files with a warning in lenient editor mode.
   `LayerPreviewMode` supports `Full`, `Solo(index)` (composing only entry `index`, matching standalone
   `layer_to_standalone_graph`), and `Mask(index)` (routing entry `index`'s clamped blend alpha as unlit grayscale).
6. **Instances and shader permutations.** Because `.matinst.ron` v3 carries `params`, `textures`, and `switches`,
   an instance of a stacked material overrides any layer's exposed `layer_<slot>__<param>` parameter or
   `layer_<slot>__<texture>` texture without altering the compiled shader key or permutation hash. Structural stack
   edits (add, remove, move, toggle, asset swap) live on `.matgraph.ron` v7 and report `permutation_changed`.
7. **Editor agent surface.** `editor.matgraph_stack_get` inspects the stack, resolved symbol names, binding counts,
   and diagnostics; `editor.matgraph_stack_edit { op: "add" | "remove" | "move" | "set", ... }` performs one
   undoable stack edit on the editor's single global undo stack; `editor.matgraph_preview` adds `solo` and `mask`
   parameters. Error codes: `matgraph_layer_refused`, `matgraph_layer_preview_invalid`.
8. **The stack section of the details column (ADR-15152).** A graph tab, and an instance tab whose parent has a
   stack, shows a "Layer stack" section under the preview. It is drawn by
   `regia_editor::matgraph_editor::layer_panel` and reads one composed stack per document revision (no composition
   or file read on a frame that changes nothing).
   - Rows run top to bottom, so the row drawn first is the entry that wins where layers overlap; entry `0` is drawn
     last and labelled as the base. Each row has a thumbnail of the entry alone (its solo surface on the preview
     sphere, rendered on the preview thread once per document change; none without a GPU device), a drag handle, a visibility checkbox, the selectable entry name, a
     "missing layer" marker when its asset cannot be read, and Up, Down and Remove buttons. The base row has no drag
     handle, and its visibility, Up, Down and Remove controls are disabled (Remove is enabled when the base is the
     only entry). A row dropped onto entry `0`, or entry `0` dragged anywhere, changes nothing and says nothing.
   - The Add row takes a project-relative `.matlayer.ron` path. Add inserts above the selected entry (on top when
     nothing is selected; as the base when the stack is empty) and is disabled, with a hover reason, at eight
     entries.
   - The selected entry shows its name, layer asset, blend, mask node and weight fields (the base shows name and
     asset only) and a parameter group named after the entry: each parameter and texture the layer declares, with
     an override toggle and a typed value. Values are stored on that entry, so two entries of one layer asset keep
     separate values.
   - The preview row offers "Full stack", "Solo" (the entry's own surface) and "Show mask" (the entry's blend
     alpha as grayscale; not on the base). The mode is view state that picks the graph the preview thread renders;
     it returns to the full stack when its entry is removed. While a new image compiles, the last good image stays
     up with a "compiling" marker.
   - A "New shader" badge shows after an edit that changed the compiled shader key (a structural edit on the graph);
     a parameter override, on a graph entry or on an instance, leaves the key and the badge alone.
   - On an instance tab the rows are read-only structure (no drag, Add, Remove or reorder: structure lives on the
     parent). The selected entry's parameters show as inherited or overridden by the instance
     (`layer_<slot>__<param>`); "Reset layer" clears that entry's instance overrides and "Reset stack to parent"
     clears every layer override of the instance, each as one undo step.
   - Every change is one command on the editor's global undo stack; weight and value drags coalesce per field.
     Selection, the preview mode and text drafts never touch the stack. Every control has an accessible name and a
     `tr!` key, colors come from theme tokens, and the section's draw carries the `matgraph_layer_stack_panel` span.
   - Agent twins: the rows and fields are `editor.matgraph_stack_edit` (`add`, `remove`, `move`, `set`), the list is
     `editor.matgraph_stack_get`, the preview modes are `editor.matgraph_preview { solo | mask }`, and instance
     overrides and resets are `editor.matgraph_instance_set` with the scoped names.


## 14. Hold-letter placement (MAT-17, ADR-14367)

The Material Graph toolbar offers a four-entry session map from ASCII letters to constant,
add, multiply and texture-sample nodes. Defaults: V → Float, A → Add, M → Mul, T → Sample.
Rebinding a letter reassigns it and leaves its former kind unbound. Hold exactly one mapped
letter without modifiers and primary-click empty canvas to add its node at the inverse-
transformed pointer position. Nodes, wires, frame grips, popups, focused controls and read-only
instances do not take this gesture. Placement is the existing search-add command, one step
on the global undo stack. Bindings are tab session settings, off undo and not serialized.
`editor.matgraph_key_click { key?, kind?, at? }` reads/rebinds the map or performs placement.
The existing node palette remains the keyboard placement route.

## 16. Layered arrangement and nested frames (MAT-04, MAT-12)

The shared graph kit accepts node bounds, directed connections and a pinned-node set.
Arrange uses the current selection, or all nodes when selection is empty. Sources precede
consumers in columns. Strongly connected nodes share a column; disconnected nodes still
receive stable slots. Stable ID order breaks ties, with old vertical positions preserving
reading order. Column width and row height include node bounds and positive gaps. The
operation preserves unselected nodes, frame rectangles and nodes inside pinned frames.
Each host applies all changed node positions as one command on the global undo stack.
The algorithm runs on request, not every frame, and bounds interactive graph size.

A frame contains another frame when both of the child's corners are inside the parent's
bounds and their rectangles differ. Membership is captured before a move. A parent move
translates all contained frames and nodes once, including nodes in several nested frames.
Resizing changes bounds without carrying contents. Pins prevent frame drags and protect
contents during arrangement; pins are session view state, not saved content.

Material frames expose a theme palette and numeric sRGB channel controls with accessible
names and keyboard editing. The existing sidecar v2 `color` field saves the selected tint;
no field or version changes. Nesting is inferred from existing bounds, not a saved parent ID.
The existing annotation method sets tint and moves nested frames; the shared graph method
adds `auto_arrange`. Arrangement preserves pins and all frame metadata.
