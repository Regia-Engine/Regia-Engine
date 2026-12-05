# Terrain tile atlas: a map's own per-tile surface

A tiled map gives each heightfield tile one rectangle of an atlas image, in one of eight
orientations, with hundreds of distinct tiles per map: too many for a splat layer stack.
`TerrainSharedDraw::set_tile_atlas` (and `TerrainGpu::set_tile_atlas`) installs that surface on the
terrain pass (ADR-11442, partner request R1). The tile's texel replaces the layer stack's albedo on
every LOD level, on the shared and offscreen passes and on both material paths (the flat-colour
layer path and the photoreal material path). Lighting, shadows, fog, scorch marks, road decals and
the surface weather apply on top as usual.

<!-- ignore-reason: fragment of a host's terrain setup: the shared draw, the decoded atlas and the tile rectangles come from the game -->
```rust,ignore
use regia_terrain::{TileAtlas, TileRect};

fn install(draw: &mut regia_terrain::gpu::TerrainSharedDraw, atlas_rgba: regia_terrain::Rgba8Image,
           rects: &[([f32; 4], u8)]) -> Result<(), regia_terrain::TerrainError> {
    let atlas = TileAtlas {
        albedo: atlas_rgba, // sRGB RGBA8
        normal: None,       // optional tangent-space normal atlas, same layout
        params: None,       // optional AO / roughness / height atlas, same layout
        samples_per_tile: 4,
        // One entry per tile, row-major from the map's -X/-Z corner.
        tiles: rects.iter().map(|&(rect, orientation)| TileRect { rect, orientation }).collect(),
        max_texels: 0, // 0: each rectangle's own texel size, rounded up to a power of two
    };
    draw.set_tile_atlas(Some(&atlas))
}
```

## Inputs

- `albedo`: the atlas, sRGB RGBA8.
- `normal` (optional): tangent-space normal maps in the same layout. Red is the image's +u (right),
  green its −v (up the image, the glTF convention), blue out of the surface. The pass turns the
  frame with the tile's orientation and lays it on the heightfield normal, and the result replaces
  the shading normal. Without it the pass keeps its own normal.
- `params` (optional), linear: red ambient occlusion (indirect light only, like glTF occlusion),
  green perceptual roughness, blue height (stored, not shaded yet), alpha unused. Without it the
  layer stack's roughness stays and there is no tile AO.
- `samples_per_tile`: height samples along a tile's side (1 to 255). The grid has
  `ceil((width − 1) / samples_per_tile)` columns and `ceil((depth − 1) / samples_per_tile)` rows,
  and `tiles` must hold exactly `cols × rows` entries.
- `TileRect { rect: [u0, v0, w, h], orientation }`: the rectangle in normalised atlas UV (v down the
  image) and an orientation code 0 to 7.

### Orientation codes

`regia_terrain::tile_atlas::orient(code, (a, b))` maps a point of the drawn tile (`a` along +X,
`b` along +Z, both 0 to 1) to the point of the tile's image it shows. Bit 2 mirrors first
(`a → 1 − a`); bits 0-1 then give that many quarter turns, each `(a, b) → (b, 1 − a)`. Code 0 is
the identity, and the eight codes are the eight mirror and turn combinations of a square. A game
whose format numbers them differently finds each of its codes once by comparing its own mapping
with `orient` at two corners. The shader runs the same mapping.

## Filtering and borders

The atlas is never sampled as one image. Each distinct rectangle is resampled into its own layer of
a texture array, with its own mip chain, so a tile's mips hold only that tile's texels. Nothing
bleeds from the atlas neighbour of a rectangle, however far the mips go. Inside a tile the read is
kept half a texel from the layer's edge, so the bilinear filter never wraps. Far away, where a tile
covers about a pixel (the last two mip levels of its layer), the pass blends the means of the four
tiles around the point by its place between their centres. That is what a mip of the whole map
would hold, so the ground stays continuous across tile borders instead of shimmering between whole
tile colours. Albedo layers hold sRGB bytes and are filtered in that encoding, then decoded.

## Tiers

The layer side is the largest rectangle's texel size rounded up to a power of two, capped by
`max_texels` and by the draw's tier cap: `set_tile_atlas_side_cap(tile_atlas_side_cap(preset))`
gives 256 on desktop presets, 128 on the Deck and Mobile High, 64 on Mobile Low. Each step down is
a quarter of the memory. Set the cap before `set_tile_atlas`. The array needs
`index layers + slots × (1 + normal + params)` layers, at most the device's
`max_texture_array_layers` (2048 on the engine's Mobile floor). The pass adds one sampled texture
binding (group 1, binding 24) and no uniform.

## Agent method

| Method | Permission | What it does |
|---|---|---|
| `terrain.tile_atlas` | read | `{ installed, installs, cols, rows, samples_per_tile, slots, side, layers, normal, params, bytes, half_extent, size, sample_max, hit }`. With `at: [x, z]` (world metres) `hit` is `{ col, row, tile: { rect, orientation }, local, image, atlas_uv }`, the tile, the point in it and the atlas UV the pass reads there, or `null` outside the map. |

Insert `TerrainSharedDraw::tile_atlas_handle()` as a resource before boxing the draw; the draw
updates it on every `set_tile_atlas`.

```sh
regia agent call terrain.tile_atlas '{"at": [120.0, -40.0]}' --project <project>
```

Errors: `F0003` without the handle resource, or with a handle not linked to a draw; `F0002` for an
`at` that is not two finite numbers. Host errors from `set_tile_atlas` (a `TerrainError::TileAtlas`)
carry a stable code from `TileAtlasError::code`: `tile_atlas_bad_image` (no texels, or bytes that
do not match the size), `tile_atlas_size_mismatch` (a normal or parameter atlas of another size),
`tile_atlas_bad_samples_per_tile`, `tile_atlas_tile_count` (the list does not cover the grid),
`tile_atlas_bad_tile` (a rectangle outside the unit square, empty or not finite, or an orientation
of 8 or more), `tile_atlas_too_many_layers`. A refused atlas leaves the previous one (or none)
installed.

## What a good frame looks like

Seen from above, every tile shows its own image in its own orientation, with sharp borders between
tiles up close (one tile's colour never smears into the next) and a smooth blend of tile colours far
away. No colour that only appears in the atlas next to a used rectangle may appear on the ground.
`crates/regia_terrain/tests/tile_atlas.rs` checks orientation (a mirror swaps a left/right split, a
quarter turn makes it top/bottom), bleeding near a border and far away, and refusal.

## Limits

- The ground look's static snow and wet mud on the photoreal path are replaced by the tile albedo
  (the surface weather still applies on top).
- The height channel is stored but not used for blending or parallax yet.
- Holes and tunnel meshes show the tiles where the terrain pass draws; a game's own tunnel mesh
  keeps its own material.
