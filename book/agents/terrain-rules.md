# Terrain rule layers and scatter

Use `editor.terrain_rules` in the terrain tools to author and bake layer rules, and
`editor.terrain_scatter_rules` for scatter using the same recipe. Both methods accept:

| Parameter | Meaning |
|---|---|
| `op` | `state` (default), `configure`, `preview`, `apply`, `status`, `cancel`, `load`, `save` |
| `entity` | Terrain entity id; omitted selects the terrain shown in the panel |
| `rules` | Full TerrainRuleSet object for configure; omitted recipe fields use defaults |
| `path` | Project-relative `.layerrules.ron` path for load/save |
| `inputs` | Optional aligned arrays: `flow`, `deposition`, `loose_material`, `snow_coverage`, `sand_coverage`, `wetness`; null explicitly removes a signal |
| `rule` | Zero-based list index for the selected grayscale mask preview |
| `live_preview`, `scatter` | Configure the panel's live-preview toggle and material/scatter tab |
| `corridors` | Additional existing ScatterExclusion objects: `points` in world XZ and `radius` in meters |
| `external` | Scatter only: disks from other sets, each with `position: [x,z]` and a nonnegative `radius` in meters |

`state` returns the recipe and last job. Configure replaces the session recipe as an undo
entry. Preview/apply return a cancellable `terrain_rules:<n>` job; `status` polls publication
and returns `running`, `done`, `cancelled` or `failed`. `agent.job_status` also sees it.
`editor.cancel_job` or `op: cancel` cancels; cancelled work publishes nothing. The editor
polls each frame, and refuses publication if terrain, maps, rules, weights, edit layers
(including the active target), scatter or roads
changed while the worker ran. Finish a terrain stroke before starting a bake.

```json
{"jsonrpc":"2.0","id":1,"method":"editor.terrain_rules","params":{"entity":1,"op":"configure","rules":{"version":1,"seed":42,"fallback_layer":0,"layers":[{"name":"ground","target_layer":0},{"name":"rock","target_layer":1,"weight":4.0,"ranges":[{"input":"Slope","min":0.7,"max":1.6,"falloff":0.1}]}],"scatter":[]}}}
```

Then call `editor.terrain_rules` with `op: preview, rule: 1`. Inspect the completed job's
`result`: `hash`, `missing`, `rule_missing`, `width`, `height`, `rgba` (unlit layer-color
result) and `mask` (grayscale bytes) at most 128 samples on either axis. `sum_units: 255`
means every full-resolution texel contains exactly 255 integer weight units. Preview does
not edit the terrain. `op: apply` bakes the full map into the existing LayerWeightMap and
adds one undo step; `undoable` is false for a no-op. Existing save paths persist the weights.
With edit layers, the active target compensates other layers and its opacity; locked,
hidden, procgen-owned or unrepresentable targets refuse the complete bake.

Rules are summed in `(order,list index)` order. A rule contributes its `weight` times the
product of its input masks to `target_layer`. Normalize all contributions; zero total uses
`fallback_layer`. Quantize by largest remainders, lower layer index breaking ties, so byte
weights sum to 255. All values use fixed-order arithmetic and deterministic PCG32 noise.

Each range has a closed support `[min,max]`. `falloff: 0` is a hard test. A positive falloff
uses cubic smoothstep ramps **inside** both ends, multiplied together. Slope rock begins
only above its lower support. Inputs and units:

| Input | Unit/source |
|---|---|
| `Height` | Terrain height, meters |
| `Slope` | Radians from up |
| `Aspect` | Downslope heading clockwise from -Z toward +X, radians; flat = 0; use two rules for a band crossing 0/2pi |
| `Curvature` | R6 signed height Laplacian, inverse meters; positive in hollows |
| `Flow` | R1 raw accumulated discharge/contributing-area units, as reported by the source map |
| `Deposition`, `LooseMaterial` | R1 material meters |
| `SnowCoverage`, `SandCoverage`, `Wetness` | R6 0..1 |
| `Noise` | Seeded per-sample 0..1 PCG32 value |
| `LayerWeight(0..7)` | Baked material 0..1; scatter only; JSON spelling `{"LayerWeight":1}` |

The editor automatically consumes the selected terrain's R1 erosion maps and R6 cover maps.
`inputs` overrides individual sources; omitted keys retain automatic sources. A missing
optional input skips the **whole** rule and appears in `missing` with rule index/name and
all absent signal names. A present zero raster still runs a range that includes zero.
Malformed, negative, non-finite or misaligned rasters are errors. Layer rules cannot read
baked weights (cycles are refused). Maps are session snapshots: regenerate them after terrain
edits, or supply aligned exported source arrays. No implicit resampling is performed.

For scatter, load an existing `.scatter.ron` set in the terrain tools. Add recipe scatter
rules naming an existing class. The class supplies meshes, slope/height filters, density
assets/noise, hole/capsule exclusions, alignment and scale/yaw/tilt jitter. The core Rust API
accepts named density maps; the editor loads referenced project-relative grayscale 8/16-bit
PNG density assets with the existing terrain source decoder. Missing assets are errors.
Encoded assets share a 64 MiB snapshot budget and decode at most 4,194,304 samples each. Bake layer weights first to use LayerWeight inputs.

`min_spacing` is horizontal Poisson-disk spacing in meters. `density` is the fraction of the
geometric point set retained at a full input mask, 0..1; it is not an exact count per area.
The complete geometric set is masked afterwards, so disconnected suitable islands can both
receive instances. `exclusion_radius` is a disk radius against other rules/sets. Two disk
radii add; rules sharing a class also retain the larger minimum spacing; road/corridor radius adds the rule radius. Class exclusions retain their existing
meaning. Scene terrain splines automatically contribute their evaluated width/falloff
capsules; profiled RoadOf splines include carriageway, shoulders and flatten/falloff reach. The Rust API accepts external points with individual radii and corridor chains.
Existing painted instances are external obstacles. Clearances apply to centers in XZ.
Supply `external` to include an offline instance list from another set; its disk radii add to
each rule's clearance. The editor includes painted instances and scene roads automatically.

Scatter preview returns `count`, a hash over all instance fields, up to 1024 instance samples
and a top-down result image. Apply writes the existing painted-scatter instance data, retaining
original jitter draws for the existing foliage renderer and save path. A repeated session bake
replaces its previous generated ids and preserves other painted instances. Its undo restores
exact prior storage; redo reproduces it. Ordinary independently seeded scatter remains governed
by its own set; use a class with ordinary `density: 0` when this recipe owns all its placement.

Limits: 1 MiB recipe text; 64 rules per kind; 16 ranges per rule; 4,194,304 terrain samples;
4,194,304 Poisson grid cells; 262,144 geometric/output instances. Increase spacing to reduce
the grid. Editor apply also uses the existing undo material-vector budget (524,288 terrain
samples at eight channels). Refusals leave scene data intact.

Both operations require EditScene permission, including preview/configuration. Stable error
code: `terrain_rules_invalid` for invalid settings, missing assets, path suffixes, work/undo budgets,
locked targets or stale publication. Missing optional signals are successful diagnostics.
Shared project-root and boundary refusals retain the standard file errors described in
[Request paths](safety.md#request-paths).
Cancel ends the job `cancelled`, not failed. Use the job event with the standard protocol:

```json
{"jsonrpc":"2.0","id":2,"method":"play.wait_until","params":{"condition":{"events_contain":{"kind":"terrain_rules","contains":"terrain_rules:1 done"}},"timeout_ms":60000}}
```

Then `play.expect` can assert the same event:

```json
{"jsonrpc":"2.0","id":4,"method":"play.expect","params":{"assertions":[{"name":"rules ready","condition":{"events_contain":{"kind":"terrain_rules","contains":"terrain_rules:1 done"}}}]}}
```

`agent.guide {"topic":"terrain-rules"}` discovers
this workflow. Persistence and fuzz contract: [terrain-layer-rules v1](../../docs/formats/terrain-layer-rules.md).

Scatter preview uses the same recipe after configuring at least one scatter rule and loading
its class set:

```json
{"jsonrpc":"2.0","id":3,"method":"editor.terrain_scatter_rules","params":{"entity":1,"op":"preview","rule":0}}
```

Ranges reaching natural signal endpoints omit that inside ramp: 0..1 for coverage, wetness,
noise and baked weights; 0..pi/2 for slope; 0..tau for aspect (so two aspect ranges can meet
at north without a seam hole). Interior thresholds and height/curvature supports keep their ramps.
