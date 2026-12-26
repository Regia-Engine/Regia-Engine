# Material graphs

A material graph (`.matgraph.ron`, format v4, `docs/formats/matgraph-ron.md`) is a node graph that
compiles to the forward pass's `material_surface` function. The graph decides the surface (base
color, normal, roughness, metallic, occlusion, emissive, alpha); the lighting (sun, local lights,
IBL, GI, clearcoat, multi-scatter) is the engine's one hand-written code path, so a graph material
lights exactly like a standard one. Instances (`.matinst.ron`) override a graph's parameters and
textures without new shader code: instances that override only parameters and textures share the
graph's pipelines (a static-switch override selects another permutation).

## Read and list

`material.graph_get` with no `name` lists the library (`{ graphs: [{ name, revision, nodes, params,
textures }], cache }`). With a `name` it returns the graph three ways: `ron` (the file text),
`graph` (JSON, the shape `material.graph_set` accepts) and a flat `nodes` list
(`{ name, kind, inputs, texture }`) that is the quickest way to see the wiring.

## Create and edit

`material.graph_set { name, ron }` (or `graph` as JSON) creates or replaces a graph. To edit in
place, send only what changes:

```json
{ "name": "paint",
  "nodes": { "vcol": "VertexColor",
             "rgb":  { "Swizzle": { "input": "vcol", "channels": "rgb" } },
             "base": { "Mul": ["tint", "rgb"] },
             "old_node": null },
  "output": { "base_color": "base" } }
```

`nodes` upserts by name (`null` deletes), `output` sets slots (`null` clears one); `params`,
`textures` and `shading` replace those blocks whole. Every call compiles and answers
`{ revision, ok, key, errors: [{ node, message }] }`; a graph that does not compile is still stored,
so you can fix a node error with the next edit. `ron` is migrated to format v4 before it is stored.
`graph` JSON is not: `format_version` must already be 4, or the compile error is
`format_version N (migrate to v4 first)` and a later `nodes` edit leaves that version in place.
Errors name the node (`"rgb"`), a declaration
(`"param:tint"`, `"texture:albedo"`) or an output (`"output:base_color"`).

## Compile

`material.compile { name, include_wgsl, tier }` returns the layout the renderer binds.
`tier` is optional (`MobileLow`, `MobileHigh`, `DesktopLow`, `DesktopHigh`, `DesktopUltra`, `Deck`,
`Cinematic`). Switches without an override take that tier's value; the answer's `tier` is `null` when the
call omits it. An unknown tier is `invalid_params` and does not compile. Without `tier` the call is:
`params: [{ name, slot, type }]` (uniform `vec4` slots 1–15; slot 0 is time),
`textures: [{ name, slot, binding, color_space }]` (seven slots), `node_types`, the pipeline `key`,
`graph_hash`, `cache_hit` and, with `include_wgsl: true`, the generated WGSL. Graphs with the same
structure and switch values share one compile (`graph_hash`, the hash of that permutation) and one
pipeline set (`key`); parameter values and texture paths never trigger a recompile. A switch
override is another permutation with its own `graph_hash`.

It also returns the expansion's size (ADR-4901): `lowered_nodes` (flat nodes and aliases after the
switches and functions resolve) and `function_calls` (every nesting level counted), with
`limits: { max_lowered_nodes, max_static_switches }`.

Every entry of `errors` (from `material.compile` and `material.graph_set`) is
`{ node, message, code, authored_node }`. `code` is one of `node`, `param`, `texture`, `switch`,
`function`, `output`, `graph` and `generated_code_invalid`. `authored_node` is the node of the graph
the error belongs to: for a node inside an expanded function (`node: "big/half"`) it is the call
node `big`. Only `code: "node"` has one. `generated_code_invalid` is the one failure no authored
node maps to: generated code a host shader rejects, an engine bug. The compile fails on it and the
cook fails with it, so it is never dropped.

```text
→ material.compile { "name": "f" }
← { "ok": false, "errors": [{ "node": "big/half", "message": "unknown node `missing`",
     "code": "node", "authored_node": "big" }], ... }
```

## A graph

```ron,matgraph
(
    format_version: 4,
    name: "dusty_metal",
    params: [
        (name: "tint", value: Color((0.55, 0.56, 0.58))),
        (name: "dust", value: Color((0.42, 0.27, 0.16))),
        (name: "tiles", value: Float(0.5)),
    ],
    textures: [(name: "grime", path: "textures/grime.png", color_space: Linear)],
    nodes: {
        "tint": Param("tint"),
        "dust": Param("dust"),
        "tiles": Param("tiles"),
        "grime": Triplanar(texture: "grime", scale: "tiles", sharpness: 4.0),
        "grime_r": Swizzle(input: "grime", channels: "r"),
        "n": WorldNormal,
        "up": Swizzle(input: "n", channels: "y"),
        "settle": Mul("up", "grime_r"),
        "mask": Saturate("settle"),
        "base": Lerp(a: "tint", b: "dust", t: "mask"),
        "metallic": OneMinus("mask"),
        "rough_lo": Float(0.35),
        "rough_hi": Float(0.95),
        "roughness": Lerp(a: "rough_lo", b: "rough_hi", t: "mask"),
    },
    output: (base_color: Some("base"), metallic: Some("metallic"), roughness: Some("roughness")),
)
```

Node kinds: inputs (`TexCoord`, `VertexColor`, `WorldPosition`, `WorldNormal`, `ViewDirection`,
`CameraDistance`, `Time`, `Wind`, `Param`, `Float`/`Vec2`/`Vec3`/`Vec4`), textures (`Sample` with an optional
`lod`, `Triplanar`, `UvTransform`, `Parallax`), math (`Add`, `Sub`, `Mul`, `Div`, `Min`, `Max`, `Pow`,
`Dot`, `Lerp`, `Smoothstep`, `Saturate`, `OneMinus`, `Abs`, `Normalize`, `Length`, `Swizzle`,
`Append`), noise (`Noise(input: "uv", octaves: 4)`, v4: fractal gradient noise in 0..1 at a `Float`, `Vec2`
or `Vec3` position, 1–8 octaves) and shading (`Fresnel`, `HeightBlend`, `UnpackNormal`, `NormalStrength`, `BlendNormals` with
`Rnm`, `Udn` or `Whiteout`). `Add`, `Sub`, `Mul`, `Div`, `Min`, `Max` and `Pow` accept a `Float` beside a
vector; other widths must match. `Lerp`'s `t` may be a `Float` or the same width as the edges. `Dot` needs
two vectors of one width (a `Float` is an error).
Surface outputs are typed: `base_color`, `emissive` and `normal` take `Vec3` (use `Swizzle` on a sample),
the rest (`alpha`, `metallic`, `roughness`, `occlusion`) `Float`; `normal` is tangent space unless
the `output` block sets `normal_space: World` (it is not a `shading` field).

`WorldPosition`, `Triplanar` (which projects the world position) and `ObjectPosition` are world positions, also
in a streamed world whose floating origin has moved (spec 78 § 12, ADR-2435): a triplanar rock, world noise or a
wind phase stays on the same world point across a rebase. The compiler's output does not add the origin itself; the
renderer adds it when it composes the graph, from the highest parameter slot the graph does not read
(`regia_render::surface_graph::graph_origin_slot`). A graph that reads a world or object position and also reads
all 15 parameter slots does not compile (`graph`): at most 14 parameters may be read together with a position, so
one slot stays free for the origin. A graph that reads no position may still declare 15 parameters. Far from the
world's zero (beyond about 16 km) these positions have under a millimeter of `f32` precision, as they had before a
rebase. A double-sided back face negates the tangent frame (`SurfaceInput.facing` is 1 on a front face and -1 on
a back face), the same rule as the hand-written normal map.

## Switches, functions, vertex offset (v2)

This sample is a v2 file. `MaterialGraph::from_ron` and `regia upgrade-project --write` migrate it to v4
(the step only moves the version).

```ron,matgraph
(
    format_version: 2,
    name: "swaying_panel",
    params: [
        (name: "tint", value: Color((0.6, 0.62, 0.65))),
        (name: "sway", value: Vec3((0.0, 0.0, 0.08))),
    ],
    switches: [(name: "weathered", default: true)],
    functions: {
        "weather": Inline((
            inputs: [(name: "c", ty: Vec3)],
            nodes: { "c": Input("c"), "rust": Vec3((0.45, 0.22, 0.1)), "k": Float(0.35),
                     "out": Lerp(a: "c", b: "rust", t: "k") },
            outputs: { "out": "out" },
        )),
    },
    nodes: {
        "tint": Param("tint"),
        "worn": Call(function: "weather", args: { "c": "tint" }),
        "base": Switch(switch: "weathered", on: "worn", off: "tint"),
        "t": Time,
        "obj": ObjectPosition,
        "phase_x": Swizzle(input: "obj", channels: "x"),
        "phase": Add("t", "phase_x"),
        "wave": Sin("phase"),
        "uv": TexCoord,
        "height": Swizzle(input: "uv", channels: "y"),
        "amount": Mul("wave", "height"),
        "sway": Param("sway"),
        "offset": Mul("sway", "amount"),
    },
    output: (base_color: Some("base"), world_position_offset: Some("offset")),
    shading: (max_vertex_offset: 0.1),
)
```

- **Static switches** pick a branch at compile time: an instance sets `switches: { "weathered":
  false }` and gets its own permutation (`material.compile` reports the `key`).
- **Functions** expand in place under the call node's name (a call node `worn` names an error inside
  it `worn/out`); they can live
  in a `.matfunc.ron` file (`functions: { "weather": File("assets/materials/weather.matfunc.ron") }`).
- **`world_position_offset`** moves vertices in every pass: the surface, its depth, its shadow and
  its motion vectors stay together. No eye-dependent nodes or `Parallax` may feed it. Set
  `shading.max_vertex_offset` so culling keeps the displaced mesh.
- **`TexCoord1`** reads the mesh's second UV set (`FrameMesh::uv1`, the `MeshUv1` component), or
  the first set when the mesh has none.

## Switches per render tier and Code nodes with several outputs (v6)

`.matgraph.ron` v6 and `.matfunc.ron` v5 (format batch 3, ADR-10496) add two optional fields. A v5
graph or a v4 function loads unchanged and saves at the new version; an engine before v0.8 refuses a
v6 graph with a version message.

- **`tiers`** on a switch gives it a value per render tier:
  `switches: [(name: "detail", default: false, tiers: { "DesktopUltra": true, "MobileLow": false })]`.
  Keys are the render profile names (`MobileLow`, `MobileHigh`, `DesktopLow`, `DesktopHigh`,
  `DesktopUltra`, `Deck`, `Cinematic`), spelled exactly; any other key is refused at load
  (a message naming the switch and the tier) and at compile (code `switch`). A compile
  for a tier (`regia_matgraph::compile::compile_with_tier`, the editor's
  `editor.matgraph_compile { tier }`) takes an instance override first, then the tier's value, then
  `default`. Tiers whose values agree share one permutation and one pipeline `key`. The cook
  (`COOKED_MATGRAPH_VERSION` 2) stores one permutation per distinct tier set. A version 1 cooked payload
  migrates by repeating its single permutation on every tier. `material.compile` takes optional `tier`.
- **`outputs`** on a Code node gives it several typed outputs:

```ron
"split": Code(
    inputs: [(name: "x", ty: Float, node: "u")],
    output: Float,
    outputs: [(name: "rough", ty: Float), (name: "tint", ty: Vec3)],
    code: "rough = saturate(x * 0.5);\ntint = vec3<f32>(x, 1.0 - x, 0.5);",
),
```

  The body assigns each output (each starts at zero) and does not `return`; `output` is ignored.
  Every reader names one output as `node.output`: a node input (`Saturate("split.rough")`), a
  surface output (`base_color: Some("split.tint")`), a function output (`outputs: { "s": "wave.s" }`)
  or a `Call` argument. The node runs once however many readers it has. Reading `split` alone, an
  output it does not declare (`split.c`) or `.x` of a node without outputs is an error on the
  reader. Output names follow the input-name rules (at most 8 outputs, no clash with an input or
  texture name; `code_signature` otherwise). A failing node previews magenta on every output.

## Wind (v3)

`Wind` is the scene wind as a `Vec2`: meters per second on world X (`x`) and world Z (`y`). The
renderer writes it beside the material clock (graph parameter slot 0 `zw`, set by
`FrameRenderer::set_foliage_wind`; zero when nothing sets it), and it reads the same in the
surface and the vertex stage. A graph that reads `Wind` is time-reading (`material.compile`
answers `uses_time: true`), which is what makes the renderer write the slot. This plant bends
along the wind, more toward its top, with a gust that varies per instance:

```ron,matgraph
(
    format_version: 4,
    name: "reed_sway",
    nodes: {
        "wind": Wind,
        "t": Time,
        "op": ObjectPosition,
        "wp": WorldPosition,
        "opx": Swizzle(input: "op", channels: "x"),
        "freq": Float(3.1415927),
        "tw": Mul("t", "freq"),
        "arg": Add("tw", "opx"),
        "s": Sin("arg"),
        "gust_amp": Float(0.2),
        "gust_var": Mul("s", "gust_amp"),
        "gust_base": Float(0.8),
        "gust": Add("gust_base", "gust_var"),
        "wpy": Swizzle(input: "wp", channels: "y"),
        "opy": Swizzle(input: "op", channels: "y"),
        "rel": Sub("wpy", "opy"),
        "inv_height": Float(0.5),
        "h_lin": Mul("rel", "inv_height"),
        "h": Saturate("h_lin"),
        "h2": Mul("h", "h"),
        "wx": Swizzle(input: "wind", channels: "x"),
        "wz": Swizzle(input: "wind", channels: "y"),
        "zero": Float(0.0),
        "wxy": Append("wx", "zero"),
        "w3": Append("wxy", "wz"),
        "stiffness": Float(0.02),
        "bend": Mul("w3", "stiffness"),
        "gusty": Mul("bend", "gust"),
        "offset": Mul("gusty", "h2"),
        "leaf": Vec3((0.18, 0.32, 0.08)),
    },
    output: (base_color: Some("leaf"), world_position_offset: Some("offset")),
    shading: (max_vertex_offset: 0.8),
)
```

The offset is `wind · 0.02 · gust · h²` meters, with `h` the height above the object's origin over
2 m: at the renderer's 40 m/s wind limit and a full gust that is 0.8 m, so
`shading.max_vertex_offset` is 0.8. The gust's 2 s period divides the clock's lap, so it loops
without a seam ([Material clock and wind](material-clock.md)). A surface output can read the wind
too, for example `Length("wind")` to tint leaves in a storm. `Wind` is the v3 node and `Noise` is the
v4 node. v2 and v3 graphs load with the same nodes at v4, and
`regia upgrade-project --write` rewrites `.matgraph.ron` files at v4 and `.matfunc.ron` files at
v3 (the function format holds the same node set).

## In a game

A `MaterialGraphRef { path }` component on an entity with a `MeshRenderer` draws it with the
cooked graph or instance at `path` (`MaterialGraphPlugin`; scene files:
`"regia_matgraph::runtime::MaterialGraphRef": (path: "assets/materials/hull.matinst.ron")`).
Cooked graphs load without a compile; a recook plus the dev cooked watcher hot-reloads every
entity using the asset. New graphs are prewarmed on the renderer's worker threads and a level
load waits for them, so the first frame of a level draws every graph with no pipeline built on
the frame thread (`FrameRenderer::material_graph_stats`: `built_on_frame_path` stays 0). A graph
met for the first time mid-level draws with the standard surface until its pipelines land
(`fallback_draws`), unless its material is blended (see below). Graph draws use the GPU-driven
instanced path like other materials (`FrameRenderer::draw_stats`: `graph_instanced`).

## While a graph's pipelines build

A graph whose pipeline set is still building (or that the permutation guard refused) cannot draw
its own surface. What the draw does instead is `LabMaterial::graph_fallback`
(`regia_render::GraphFallback`, ADR-13210):

| Policy | Opaque and masked draws | Blended, premultiplied and additive draws |
|---|---|---|
| `auto` (default) | the standard surface (`fallback_draws`) | left out of every pass, shadows included (`skipped_draws`) |
| `standard` | the standard surface | the standard surface |
| `skip` | left out | left out |

`auto` keeps an opaque wall in place while its graph builds, and keeps a blended pane whose graph
paints its color (a black or placeholder base with the look in the graph) from drawing as an
opaque-looking slab of the base color for the frames the set takes to build. The policy reads the
material's own alpha mode, not the mode a ghost or x-ray override raises a draw to. Once the set
is ready the graph draws as before, and a blended graph's translucent shadow casts again from the
same frame.

`FrameRenderer::material_graph_readiness(&material)` says whether a material's graph draws on the
target of the renderer's last frame: `NoGraph`, `Ready`, `Pending` (requested, building),
`Refused` (by the permutation guard), `Failed` or `NotRequested` (no draw asked for it on that
target yet). `FrameRenderer::graph_ready(&material)` is true on `Ready` or `NoGraph`. The draw list
applies the policy by itself, so a host does not need to gate its draws on the query; it suits a
loading screen or a fade that waits for a look.

```json
{ "method": "material.graph_fallback", "params": { "entity": 4294967301 } }
```

```json
{ "entity": 4294967301, "graph": true, "policy": "auto", "alpha_mode": 2, "skips": true,
  "readiness": "pending", "renderer": { "fallback_draws": 0, "skipped_draws": 3 } }
```

- `skips` is true when the policy leaves this material's draw out while its set is not ready (a
  material without a graph never skips).
- `readiness` is `null` without a `RuntimeRenderer`; `renderer` holds the renderer's counts since
  it started.

```json
{ "method": "material.set_graph_fallback", "params": { "entity": 4294967301, "policy": "standard" } }
```

answers `{ entity, before, after }`, each `{ graph, policy, alpha_mode, skips }`. The entity gets
its own copy of the material, so entities sharing the old one keep their policy. An entity drawn
through a `MaterialGraphRef` gets its material from the cooked asset with `auto`; a policy set on
it lasts until the asset loads or hot-reloads again.

Errors: F0003 when the entity has no `MeshRenderer`; F0002 for a missing or unknown `policy`
(`auto`, `standard` or `skip`).

## Check the result on screen

The renderer draws a graph material through the same frame as everything else, so the
`seeing.*` tools apply unchanged. The parity test renders two hand-written materials and their
graph rebuilds on lavapipe and requires every channel within 1/255 (they match exactly):
`cargo test -p regia_matgraph --test parity`. The runtime paths (instancing, prewarm, vertex
offset in every pass, the second UV set) are `cargo test -p regia_matgraph --test
runtime_paths`; the cook and hot reload are `cargo test -p regia_asset_pipeline --test
matgraph_cook`. Frames: `docs/evidence/material-graph/`, `docs/evidence/matgraph-runtime/`.

## Limits

At most 15 parameters (14 when the graph also reads a world or object position, so the floating origin keeps a
slot), 7 textures and 8 nested function calls per graph; two UV sets. At most
16 static switches per graph (`MAX_STATIC_SWITCHES`: up to 65,536 code permutations, of which the
cook compiles only the ones the graph and its instances pick), and at most 4096 flat nodes after the
functions expand (`MAX_LOWERED_NODES`). A function called many times, nested a few levels, grows
exponentially, so the expansion stops at the bound with one error on the authored call node
(ADR-4901). The vertex
offset does not bend normals. Decal receivers and the editor's material preview draw a
vertex-offset mesh at its rest position.

## Checking foreground emission across the sky

For an additive hologram, compare screenshots of the same fixed camera and
exposure with the emitting mesh visible and hidden. Keep any opaque backing
present in both frames. Check regions on both sides of the terrain/sky silhouette;
the holo must change pixels on each side. Repeat with an airless black sky and
with the backing hidden. A foreground opaque occluder must still hide the holo.
Use the existing material graph and scene-edit methods; no new protocol method
is needed (ADR-7963). The independent lavapipe regression is
`cargo test -p regia_render --test holo_over_sky -- --nocapture`.

`render.graph` continues to expose the existing `forward` and `atmosphere` steps.
The forward step includes the physical sky background before transparency;
`atmosphere` retains aerial perspective and its weather veil. Accordingly,
`forward_ms` includes the background and `atmosphere_ms` measures the remaining
late atmosphere work. See the [world-space holo contract](../systems/material-graph.md#foreground-holograms-and-ui-in-world-space).

## Instance chains

`.matinst.ron` is format version 3 (ADR-10463). The stored fields are the same as v2. `1 → 2` and
`2 → 3` only move the version, so a v1 or v2 file loads and `regia upgrade-project --write` resaves
it at version 3. A file whose `format_version` is 4 is refused before the body is read.

`parent` may name a graph (a `.matgraph.ron` path or a library name) or another instance. A parent
that ends with `.matinst.ron` (that suffix, case-sensitive) is an instance. `resolve_chain` walks
those parents, at most 8 instances counting the one it starts from, and merges the maps. The caller
passes the path of the instance already in hand. That path counts as seen, so a chain that returns
to it is `instance_cycle` and the walk does not load it again. The check runs before the depth cap:
eight files in a ring are `instance_cycle` on the start path, and a ninth new file is
`instance_chain_depth` and is not loaded. A key on the child wins over the same key on a parent. A
key set on no instance keeps the graph default when the merged instance is applied to the graph.
The walk stops at the first parent that is not an instance; that string is the merged instance's
`parent`.

There is no new agent method. A cook or a tool that walks a chain reports these codes (lowercase
ascii, digits and `_`):

| Code | When |
|---|---|
| `instance_cycle` | The walk sees one `.matinst.ron` path twice. The path of the instance already in hand counts as the first sight, including a file whose parent is itself. That file is not loaded again. |
| `instance_chain_depth` | The next parent would be a ninth instance. That file is not loaded. |
| `instance_parent` | The loader could not read a parent instance. |
| `unknown_param` | An override names no parameter of the graph. |
| `type_mismatch` | An override's type is not the graph's type (`Color` and `Vec3` may still stand in for each other). |
| `not_finite` | An override component is NaN or infinite. |
| `unknown_texture` | A texture override names no declared texture. |
| `unknown_switch` | A switch override names no declared static switch. |

The material editor's reparent picker still lists graphs. Resolving a chain at cook time is a
follow-up for the lead: after `MaterialInstance::from_ron`, call
`regia_matgraph::instance::resolve_chain(&inst, path, &mut |parent_path| { ... })`, where `path`
is the file just read, then read the graph at the resolved parent. This page does not add that
call.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
material.compile {"include_wgsl": false, "name": "paint"}
material.graph_get {"name": "paint"}
```
