# HLOD scatter voxel proxies

A forest placed as terrain scatter reaches the horizon of a streamed world through its HLOD proxies (ADR-3253, spec 78
§§ 11.4 to 11.7). The stream cook places the scatter exactly as the runtime does, voxelizes the trees under each HLOD
node into a voxel proxy, and the runtime draws that proxy where the HLOD cut draws the node, with no scatter instance
data resident. Far proxies can also cast shadows into the far sun cascades.

## Cooking a level with scatter

Scatter is not part of a level file: a game spawns its terrain and scatter itself. The host hands them to the stream
cook the way it hands its terrain to the nav cook:

<!-- ignore-reason: illustration of host-side cook wiring, not a compiling example (StreamAssets fields abbreviated) -->
```rust,ignore
use regia_asset_pipeline::stream_cook::{StreamScatter, WithScatter, cook_streamed_level};

let mut forest = StreamScatter::from_cooked(&cooked_scatter_ron, terrain_map)?;
forest.origin = [512.0, 0.0, 512.0]; // where the terrain's center sits in the world
let assets = WithScatter { assets: &cache_assets, scatter: vec![forest], resolution: 32 };
cook_streamed_level(level, &scene, &registry, &assets, Some(&cache_dir), "maps/forest.level.ron")?;
```

- Every streaming cell with trees becomes a leaf of the HLOD tree, even with no entity in it (no cell blob).
- Each node with trees under it gets a voxel proxy (`hlod/<node>/voxels`, the `voxel-far` format) at `resolution`
  voxels along the node's longest axis (default 32), so parents have coarser voxels.
- `StreamScatter::coverage` (an alpha texture and cutoff) voxelizes leaf cards through their alpha test, so cut-away
  card area does not fill voxels.
- The cook writes the **HLOD voxel table** (`.wvoxels`) beside the world index. A level without scatter writes none,
  and its cooked files are byte for byte what they were.
- The report (`StreamReport`) counts `voxel_proxies`, `voxel_bytes` and `scatter_instances`.

Cook warnings: `stream_hlod_scatter_mesh` (a scatter mesh with no cooked triangles; its instances are skipped),
`stream_hlod_scatter_failed` (a set that does not place, such as a missing density map),
`stream_hlod_voxel_failed` (a node whose triangles do not voxelize).

Tuning: give the scatter classes a `fade_end` at least as far as the leaf switch distance (about 0.9 of
`load_radius_m`), or trees between the two draw in neither.

## At run time

`open_streamed_level` reads the table; a host that opens from its own bytes calls
`WorldStreaming::set_hlod_voxels(level, table)`. Each kept voxel node gets an `HlodProxyVoxels` entity beside its
`HlodProxyMesh` entity; the renderer draws the finest voxel level as boxes colored per voxel. A node draws once both
its mesh and its voxels are loaded (`HlodProxyResidency`, `HlodVoxelResidency`).

Near the viewer, a scatter-only cell draws `Full`: nothing from HLOD, the scatter runtime's own trees. Far away its
voxel proxy draws.

## Proxy shadows

Off by default. Turn them on with the resource:

<!-- ignore-reason: settings construction abbreviated; the page shows the shape, the schema text holds the fields -->
```rust,ignore
app.insert_resource(regia_render::HlodProxyShadows { enabled: true, ..Default::default() });
```

The active render tier picks how many sun cascades a proxy may draw into: Desktop High, Desktop Ultra and Cinematic 2,
Desktop Low and the Deck 1, the mobile tiers 0. A proxy casts as a bounded caster (`ShadowCast::Local`, its radius as
its shadow's reach), so it only reaches the cascades and pages at its distance: the near cascades, where full-detail
cells cast their own shadows, never see a far proxy.

## Proxy budget

`hlod_budget_bytes` (spec 78 § 11.4) never evicts a proxy that is on screen or that the cut asks for; it bounds the
prefetched parents and fallbacks. 0 means no prefetch: a switch loads its proxy on demand and, for those frames, draws
the nearest loaded ancestor. The cell you stand in is never covered by a root proxy for want of budget.

## `world.hlod_proxy`

Reads the cooked world index and, beside it, the voxel table. Per node:

```json
{"jsonrpc":"2.0","id":1,"method":"world.hlod_proxy","params":{"level":"<guid>","node":3}}
{"jsonrpc":"2.0","id":1,"result":{"nodes":[{ "node": 3, "level": 0, "cell": "2_2", "mesh": null, "color": null, "proxy_bytes": 41230, "atlas": null,
  "kinds": ["voxel"],
  "voxel": { "proxy": "…", "instances": 52, "voxels": 1830, "voxel_size_m": 3.4, "bytes": 40112 },
  "casts_shadow": true }]}}
```

Top level: `voxel_proxies` (nodes with a voxel proxy), `shadow_cascades` (cascades a proxy casts into here, 0 when
off) and `shadows: { enabled, tier, cascades }` from the live `HlodProxyShadows` and render profile.

`kinds` lists `mesh` (a merged, simplified mesh proxy), `atlas` (a baked atlas on it, ADR-2483) and `voxel` (the voxel
proxy of the scatter). `casts_shadow` is true when proxy shadows are on for this tier and the node draws anything.

### Error codes

| Code | Meaning | What to do |
|---|---|---|
| `hlod_index_unreadable` | The cooked world index is missing or is not one. | Cook the level; pass `level` or `path`. |
| `hlod_no_proxies` | The level cooked without HLOD. | Give `LevelStreaming` an `hlod` block and cook again. |
| `hlod_node_unknown` | `node` is past the tree. | Call without `node` to list the nodes. |
| `hlod_voxels_unreadable` | The voxel table beside the index does not read. | Cook again; a table from a newer build needs that build. |

## Checking a forest

1. Cook, then `world.hlod_proxy {"level": "<guid>"}`: every scatter cell's leaf has `voxel` with `instances > 0`.
2. Fly the camera far out (`seeing.screenshot`): the forest stays on the horizon past the scatter and impostor range.
3. With `HlodProxyShadows` on, a far hill of trees shadows the ground beyond it; `casts_shadow` is true.

Bounds measured by the tests (lavapipe, fixed camera): a cell's voxel proxy covers every pixel its trees cover, no
proxy pixel lies more than a voxel diagonal outside them, and the covered area is at most the trees' grown by one
voxel edge (1.72 times the trees' for sparse crowns at 450 m: the proxy reads fuller than the trees far away). The
proxy shadow bound (within 4 screen pixels of the full-detail caster's shadow) has a test that has not run yet.

## Canopy skin

`StreamAssets::scatter_proxy_shape` is `Boxes` unless a host asks for `Skin` (ADR-16415). Boxes stay the default.
A skin is a cooked mesh at `hlod/<node>/skin`, not a new renderer: the HLOD step spawns `HlodProxyMesh` and
`HlodCanopySkin`, and that marker satisfies the node's voxel residency. `world.hlod_proxy` names it on the voxel
object as `shape` (`boxes` or `skin`). `assets.voxel_far` reports `proxy_shape: boxes` for a voxel proxy; the skin's
shape is the HLOD node's, because the skin is a mesh.

The `.wvoxels` table is format v2. A v1 table loads as boxes. `regia upgrade-project` rewrites it. The cook warns
`stream_hlod_skin_over_budget` and keeps boxes for a node whose skin is empty or has more than twice that node's
exposed box faces. A skin file larger than the box file, or an extract longer than 1.5 times the voxel step, is
logged and still ships when the triangle budget holds.

Coverage bars on the same 450 m readback as the box test: sparse crowns cover at most 1.25 times the trees, and a
dense crown covers every tree pixel within one pixel. The box test and its bars are unchanged.

## Canopy crowns

`ScatterProxyShape::Crowns` (ADR-16649) is opt-in as the skin is. The cook simplifies each source mesh to one hull and
a trunk, 22 to 72 triangles, and writes the node's trees as instances of them at `hlod/<node>/crowns` (format
`canopy-crowns`, `docs/formats/canopy-crowns.md`). The runtime expands the file into one mesh when it loads, so a node
is still one draw. `world.hlod_proxy` reports `shape: crowns`, and `voxels` and `voxel_size_m` still describe the voxel
proxy the node was measured against.

A node ships the finest hulls that draw no more triangles than its boxes, in a file no larger than theirs. When none
fits (a parent node of a large forest, or very dense scatter) the node keeps its boxes. The cook raises one
`stream_hlod_crowns_over_budget` warning per level, with the number of leaf nodes that kept boxes and the first one's
sizes; the log names every node, parents too, at info level.

How much of the boxes' luminance change at the switch is left (RTX 5080, 2560×1440, mean over the pixels either draws,
lower is better, the bar is 0.7):

| Trees | Noon | Morning |
|---|---|---|
| Solid crowns | 0.23 | 0.27 |
| 70 alpha-tested leaf cards each | 0.55 to 0.59 | 0.78 to 0.82 |

The range is against boxes with the crowns' matte surface and with the default material the runtime gives them. The hull
of a leaf-card tree has the right outline and mean color, but a smooth lit and dark side where the cards are lit one by
one. Boxes stay the default for that reason; look at your own trees in low sun before you choose crowns.

The hulls are fitted to views near the horizon. A mesh with several separate crowns becomes one hull, and a view from
high above shows a coarser outline than the boxes' grid would suggest.

A build that does not know shape 2 refuses the whole voxel table and draws the level without scatter proxies, so cook
crowns only for hosts of the same build.

A node that ships a skin or crowns has no voxel proxy, so the far canopy medium (ADR-16450) gets no density from it.
