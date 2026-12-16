# Material tint copies

`LabMaterial::tinted(base_color, emissive, emissive_intensity) -> Option<LabMaterial>`
also works through the `CpuMaterial` alias. Use it when a downstream model viewer
needs an occasional material variant that it can retain and reuse.

The helper replaces all three authored factors: linear base RGBA (including alpha),
linear emissive RGB, and emissive scale. It does **not** multiply them by the source
factors. The standard surface still multiplies factors by textures, and emission
uses `emissive[channel] * emissive_intensity`. Alpha mode and cutoff stay unchanged:
replacing alpha does not select a blend mode. Finite values are not clamped, including
negative values and values above one. NaN, infinity, and a non-finite emissive
color-times-scale product return `None` before any clone. Other source fields are
preserved without validation. A surface graph retains its function and parameters
and may ignore these standard factors.

```rust,wrap
use regia_render::CpuMaterial;

let source = CpuMaterial::default();
let tinted = source.tinted([0.2, 0.8, 1.0, 0.5], [0.1, 0.2, 0.4], 2.0);
if let Some(tinted) = tinted {
    // Retain the copy for the material variant's lifetime.
    assert_eq!(tinted.base_color[3], 0.5);
    assert_eq!(source.base_color[3], 1.0);
}
```

## Ownership and cost

The helper uses the existing derived `Clone`. Every ordinary `LabTexture.rgba`
`Vec<u8>` gets its own allocation and a full byte copy, including slots overridden
by compressed maps or a graph. Across those slots, time and added payload storage
are O(total owned bytes). A single 1024×1024 RGBA8 image copies 4 MiB; eleven such
slots copy 44 MiB. These are byte counts, not timing measurements.

Existing `Arc`-backed surface graphs, compressed resources and shared-image handles
retain their shared ownership. The helper neither changes `Clone` nor converts
ordinary textures to shared storage. See the public Rust [Clone contract](https://doc.rust-lang.org/std/clone/trait.Clone.html)
and [Arc ownership](https://doc.rust-lang.org/std/sync/struct.Arc.html).

For per-frame hover or selection, use `RenderOverride::tinted`: that component
multiplies the drawn surface tint through per-instance data, preserving the shared
material and its GPU bind group. Wire placed-model tint selection through that path;
do not clone a material every frame. Its emissive override is display-referred
and additive, distinct from this helper's scene-linear material emission.

## Agent factor preview

`material.tint_preview` (MCP `material_tint_preview`, permission `read`) calls the
same helper on an existing mesh entity and returns source and tinted factor values.
It is a CPU diagnostic, not an image render. It counts against the existing
`heavy_rate_limit_per_second` budget (default 60 calls per second). It does not install a material, mutate
the source, edit an asset, or create an undo entry. Its temporary copy has the clone
cost described above; do not poll it every frame.

```json
{"method":"material.tint_preview","params":{"entity":4294967296,"base_color":[0.5,1.0,0.0,0.75],"emissive":[1.0,0.0,0.5],"emissive_intensity":2.0}}
```

Use a mesh id from `scene.query_entities`. All four parameters are required. The
result is `{ entity, source, tinted, applied: false }`; each factor record contains
`base_color`, `emissive`, `emissive_intensity`, `alpha_mode`, `alpha_cutoff`, and
`surface_graph` (boolean). The source record shows authored values before the copy.
A second call reads the same source unless something else has edited that material.
`agent.guide { topic: "material-tint" }` describes this workflow in the running app.

| Error | Meaning |
|---|---|
| `F0002` / JSON-RPC `-32602` | Missing or wrongly shaped factors, nonnumeric channels, values outside finite f32, or an overflowing emissive product. Base color needs four channels; emissive needs three. |
| `F0003` / JSON-RPC `-32001` | The entity is absent or has no `MeshRenderer`. |
| `F0007` / JSON-RPC `-32003` | Heavy-call rate limit reached. |
| `F0012` / JSON-RPC `-32005` | The caller lacks `read` permission. |

## Deterministic checks

- `cargo test -p regia_render --lib lab_frame`: replacement semantics including alpha,
  unchanged source and unrelated fields, all ordinary texture slots copied, existing
  graph/compressed resources shared, and non-finite inputs refused without a panic.
- `cargo test -p regia_agent --test material_tint`: the public dispatcher returns both
  factor sets, preserves material identity, and refuses invalid input.

No image output changes by default; no golden files need to be created or blessed.
