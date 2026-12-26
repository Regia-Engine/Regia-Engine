# `.matgraph.ron` (v6), `.matinst.ron` (v3) and `.matfunc.ron` (v5)

Material graphs compile to the forward pass's `material_surface` function (`docs/specs/13-renderer.md`
§ 7, `docs/specs/22-tier2.md` T2.4). Crate: `regia_matgraph`. Agent guide:
`book/agents/material-graph.md`. Examples: `matgraph.example.ron` (the hard-surface hull panel),
`matinst.example.ron`.

## Graph (`.matgraph.ron`, `MATGRAPH_FORMAT_VERSION = 6`)

| Field | Type | Meaning |
|---|---|---|
| `format_version` | u32 | 6. A newer file is rejected before its body is read; older files run the migrator chain (`1 → 2` only moves the version: every v2 field is optional; `2 → 3` only moves the version: v3 only adds the `Wind` node; `3 → 4` only moves the version: v4 only adds the `Noise` node; `4 → 5` only moves the version: v5 only adds the `Code` node; `5 → 6` only moves the version: v6 only adds the optional switch `tiers` and Code `outputs`, ADR-10496). |
| `name` | string | Display name (not part of the generated code). |
| `domain` | `Surface` or `Particle`, v8 | The output domain (ADR-16099), default `Surface` (every earlier file). `Particle` cooks the graph for `.vfx.ron` `render.graph` billboards: inputs `Input("uv")` (Vec2, v grows down the sprite), `Input("color")` (Vec4, the particle color), `Input("age")` (normalized 0..1), `Input("frame")` and `Input("frame_blend")` (Float, the flipbook frame and its cross-fade), `Time` and baked `Param`s; outputs `base_color`, `alpha` and `emissive`. Compile refuses, naming the node or output: lit-only nodes (`WorldPosition`, `WorldNormal`, `ViewDirection`, `CameraDistance`, `ObjectPosition`, `Fresnel`, `Parallax`, `Triplanar`, `UnpackNormal`, `NormalStrength`, `BlendNormals`), `TexCoord1`, `Sample` and `Code` texture inputs, `Wind`, `SharedParam`, surface `Input`s, and every output other than those three. `v7 → v8` only moves the version. |
| `params` | `[(name, value, category?, tooltip?, range?)]` | Up to 15 parameters, in uniform-slot order. `value` is `Float(x)`, `Vec2((x, y))`, `Vec3(..)`, `Vec4(..)` or `Color((r, g, b))` (linear); its variant is the parameter's type. v5 fold (ADR-8105 (b)), editor-only, ignored by compile: `category` (string, default empty = ungrouped), `tooltip` (string, default empty), `range: Some((min, max, step))` (`step` default 0 = continuous; default `None` = unbounded). The loader refuses a non-finite bound, `min >= max`, a step outside `0..=max - min` and a default outside the range. |
| `textures` | `[(name, path, color_space)]` | Up to 7 textures, in slot order. `color_space`: `Srgb` (colour) or `Linear` (data). `path` is the default image. |
| `switches` | `[(name, default, tiers?)]`, v2 | Static switches: compile-time booleans. A `Switch(switch, on, off)` node takes `on` or `off`; only that branch is emitted. Each combination is its own permutation (code, pipeline key). v6 (KI-ED-072, ADR-10496): `tiers: {"DesktopUltra": true, ...}`, a value per render tier, keyed by the render profile names the preview's Tier picker lists (`MobileLow`, `MobileHigh`, `DesktopLow`, `DesktopHigh`, `DesktopUltra`, `Deck`, `Cinematic`; exact spelling; any other key is refused at load). A compile for a tier (`compile::compile_with_tier`) takes an instance override, else the tier's value, else `default`; tiers that agree share one permutation. Default empty, not written. The cook (`COOKED_MATGRAPH_VERSION` 2, ADR-15812) stores one permutation per distinct tier switch set. A version 1 cooked payload migrates by repeating its single permutation on every tier. |
| `functions` | map name → `Inline(function)` or `File("assets/….matfunc.ron")`, v2 | Material functions (sub-graphs) that `Call` nodes expand in place. A `File` is resolved by the loader and the cook (`MaterialGraph::resolve_function_files`). |
| `nodes` | map name → node | Inputs refer to other nodes by name; names are `[A-Za-z0-9_]`, ≤ 64 chars. Unreachable nodes are allowed and not emitted. |
| `output` | struct | `base_color` (Vec3), `alpha`, `metallic`, `roughness`, `occlusion` (Float), `normal` (Vec3), `emissive` (Vec3): `Some("node")` or absent (contract default: 0.8 grey, 1, 0, 0.5, 1, geometric normal, 0). `normal_space`: `Tangent` (default) or `World`. v2: `world_position_offset` (Vec3, metres): evaluated per vertex in every pass (forward, depth prepass, shadows, motion vectors); eye-dependent nodes (`ViewDirection`, `CameraDistance`, `Fresnel`) and `Parallax` may not feed it; a `Sample` without `lod` reads level 0 there. |
| `shading` | struct, optional | `alpha_mode` (`Opaque`, `Mask(cutoff)`, `Blend`, `Premultiplied`, `Additive`), `unlit`, `clearcoat`, `clearcoat_roughness`, `anisotropy`, `anisotropy_rotation`, `specular_occlusion` (default true), `multi_scatter` (default true), v2 `max_vertex_offset` (metres; culling and shadow bounds grow by it). These drive the shared lighting and render state, not the graph code. |

Unknown fields are errors. Node kinds and their types are listed in the agent guide; the compiler
reports type errors per node. v2 nodes: `TexCoord1` (second UV set; the first when the mesh has
none), `ObjectPosition` (Vec3), `Sin`, `Cos`, `Frac`, `Switch(switch, on, off)`,
`Call(function, args: {input: node}, output: Some("name"))` (`output` may be omitted when the
function has one), and `Input("name")` (inside a function only). v3 node: `Wind` (Vec2), the
scene wind in m/s on world X (`x`) and Z (`y`) that the host writes beside the material clock
(graph parameter slot 0 `zw`; zero when the host sets none). It reads the same value in the
surface and the vertex stage (one value per frame), and a graph that reads it is time-reading
(the renderer writes slot 0 only into graphs that read `Time` or `Wind`).

v4 node (ADR-2318):
`Noise(input: "p", octaves: 4)`: fractal gradient noise, `Float` in 0..1, sampled at a `Float`, `Vec2`
or `Vec3` position (one unit is one noise cell); `octaves` 1–8 (default 1), each at twice the frequency
and half the amplitude. The lattice hash is integer arithmetic, so every device picks the same gradients (the blend is float math).
It may feed `world_position_offset`.

v5 node (ADR-7852):
`Code(inputs: [(name: "a", ty: Float, node: "u"), ...], textures: ["albedo"], output: Float, code: "return a * b + c;")`:
the body of a WGSL function. Its parameters are `inputs` in order (`node` is the wired node, `""` or absent while
unwired; the wired node must have exactly `ty`), then each of `textures` (declared graph textures) as a
`texture_2d<f32>` of its name and the graph's sampler as `material_sampler`; it returns `output`. The compiler emits
it as a uniquely named function (`mg_code_<n>`, `mgv_code_<n>` per vertex). `#include "name.wgsl"` lines (each its own
line; a plain file name) read `shaders/include/<name>` from the project into the compiled copy only; a
`#resolved "name" <lines>` block is what that copy appends and is reserved. naga checks the node before any pipeline
is built; the rules (no entry points, no module-scope variables or bindings, no `override`, balanced braces, input
names not starting with `mg_` or `__`, at most 16 KiB of code, 16 inputs, 8 includes) and the diagnostics are in the
agent guide (`book/agents/material-graph-editor.md`). A node that fails refuses to compile and cook; the editor
previews it magenta. A Code node with texture inputs may not feed `world_position_offset`.

v6 (KI-ED-075, ADR-10496): a Code node may declare several outputs,
`Code(inputs: [...], output: Float, outputs: [(name: "rough", ty: Float), (name: "tint", ty: Vec3)], code: "rough = x;\ntint = vec3<f32>(x);")`.
With `outputs` (at most 8; names like input names, distinct from the inputs and textures) the function declares each
output as a zero-initialized local variable on its first line, the body assigns them (and does not `return`), and the
compiler closes the function with `return <function>_out(...)`, a struct of one field per output; `output` is then
ignored. Readers (node inputs, surface outputs, function outputs, `Call` arguments) name one output as `node.output`
(`"split.tint"`): node names never contain `.`. Reading the node without an output, an output it does not declare, or
`.x` of a node without outputs is an error at the reader. A failing multi-output node previews magenta on every output.
Empty `outputs` (the default, not written) is the single-output node of v5.

## Function (`.matfunc.ron`, `MATFUNC_FORMAT_VERSION = 5`)

| Field | Type | Meaning |
|---|---|---|
| `format_version` | u32 | 5 (required in a file, optional inline). `1 → 2`, `2 → 3`, `3 → 4` and `4 → 5` only move the version: the node set is part of this format; v2 adds the `Wind` node with matgraph v3, v3 adds the `Noise` node with matgraph v4, v4 adds the `Code` node with matgraph v5, v5 adds Code `outputs` with matgraph v6 (ADR-10496). |
| `name` | string | Display name. |
| `inputs` | `[(name, ty)]` | `ty` is `Float`, `Vec2`, `Vec3` or `Vec4`; each `Call` argument is checked against it. |
| `nodes` | map name → node | `Input("name")` reads an argument. `Param` and texture names refer to the calling graph's declarations; `Call` may use the calling graph's other functions (no recursion, at most 8 deep). |
| `outputs` | map name → node | A node name, or `node.output` of a Code node with several outputs (v5). |

A call expands under the call node's name, so a call node `worn` names an error inside it `worn/out`.

## Instance (`.matinst.ron`, `MATINST_FORMAT_VERSION = 3`)

| Field | Type | Meaning |
|---|---|---|
| `format_version` | u32 | 3 (same version rules; `1 → 2` and `2 → 3` only move the version). |
| `parent` | string | The graph (path or library name), or another instance. A parent that ends with `.matinst.ron` (case-sensitive) is an instance. |
| `params` | map name → value | Overrides; the variant must match the parent's (`Color` and `Vec3` are interchangeable). |
| `textures` | map name → path | Image overrides for declared textures. |
| `switches` | map name → bool, v2 | Static switch overrides: selects the compiled permutation. |

`resolve_chain(start, start_path, load)` walks a parent that names another `.matinst.ron`, at most
8 instances counting the start. `start_path` is the path of the instance already in hand. It counts
as visited, so a ring that returns to it is `instance_cycle` and that file is not loaded again. The
cycle check runs before the depth cap. A key set on the child wins over the same key on a parent; a
key nobody sets keeps the graph default. The walk stops at the first parent that is not an instance
(a graph path or a library name). A path seen twice is `instance_cycle`. A ninth new instance is
`instance_chain_depth` and is not loaded.
A loader failure is `instance_parent`. v1 and v2 files load as v3; a file whose `format_version` is 4
is rejected. Stored fields are unchanged.

Parameter and texture overrides never change code, so all instances of a graph with the same
switch values share one compiled function and one pipeline set.

## Cooked form

`regia cook` compiles every `.matgraph.ron` and `.matinst.ron` (instance overrides win, then each
render tier's switch value, then the declared default), validates the code in every host shader,
and writes `regia_matgraph::CookedMaterialGraph` (postcard, `COOKED_MATGRAPH_VERSION = 2`): the
no-tier WGSL, the parameter block, texture bindings, the shading block, and one permutation per
distinct tier switch set (`permutations`, `level_branches`, `selected_level`). Tiers that resolve
to the same switches share one permutation. A version 1 payload has no permutation table; loading
it builds one permutation listed for every render tier and selects `high`, without compiling.
A version newer than 2 is refused before the body is decoded. Each texture is also cooked as an
RGBA8 sub-asset `<image path>#rgba8`. `.matfunc.ron` files cook into the graphs that call them;
editing one recooks them. A game loads graphs through the asset server
(`MaterialGraphRef` → `GraphMaterials`) without compiling: no graph compile and no WGSL validation
at run time. The active permutation is the one `selected_level` names.

## GPU binding contract

The generated function reads `material.graph[i]` (an `array<vec4<f32>, 16>` appended to the material
uniform; slot 0 `x` = time in seconds, `y` = the previous frame's time, `zw` = the scene wind in m/s on world X and Z, slot *n* = parameter *n*) and the seven material textures
(`albedo_tex`, `normal_tex`, `occlusion_tex`, `emissive_tex`, `detail_tex`, `detail_normal`,
`aux_tex`, in slot order) through `tex_samp`. The renderer splices it into `lab_forward.wgsl` under
`MATERIAL_GRAPH` (`regia_render::surface_graph`). A vertex stage, `fn
material_vertex_offset(in: VertexOffsetInput) -> vec3<f32>`, is spliced into `lab_forward.wgsl`,
`lab_shadow.wgsl` and `velocity.wgsl` under `MATERIAL_GRAPH_VERTEX`; a graph that reads
`TexCoord1` compiles with `MATERIAL_GRAPH_UV1` and draws with a second vertex stream (`f32x2`,
buffer slot 1, location 7). Changing this contract is a format change.

## Freeze rules

All three formats are registered in `docs/formats/format-hashes.ron` (`cargo xtask check-formats`)
and in `regia upgrade-project`. A shape change bumps the version and adds a step to
`regia_matgraph::format::builtin_migrations` / `builtin_function_migrations` /
`instance::builtin_instance_migrations`.

## Editor layout sidecar

The material graph editor (`docs/specs/80-matgraph-remainder.md`, ADR-2318) writes
`<graph>.matgraph.layout.ron` next to each graph it saves: `(format_version: 1, positions: { "node":
(x, y) })`, canvas positions keyed by node name. It is editor-only (never cooked, not read at run time),
is not a frozen content format and is not in `format-hashes.ron`, and is safe to delete: nodes without a
position are laid out by depth from the surface outputs. A file with a newer `format_version` is ignored.

## Floating origin and back faces

A graph may declare 15 parameters. One that also reads `WorldPosition`, `ObjectPosition` or `Triplanar` may
read at most 14 of them: the compiler rejects a position read that uses every slot `material.graph[1]` through
`material.graph[15]`, because the renderer needs one unread slot for the floating origin (spec 78 § 12,
ADR-2435, ADR-5005). A parameter the graph declares and never reads leaves its slot free.

`SurfaceInput` ends with `facing: f32` (1 on a front face, -1 on a back face). Generated tangent-space normals
multiply the tangent by it, so a double-sided back face uses the front frame negated. This is the shader
function's argument list, not a `.matgraph.ron` schema change. A graph cooked before this facing field was
added keeps its old surface text until it is recooked.
