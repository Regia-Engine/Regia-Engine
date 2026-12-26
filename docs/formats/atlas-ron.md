# .atlas.ron — Frozen sprite atlas v2

Spec: `docs/specs/22-tier2.md` § T2.10. Code: `regia_2d::atlas` (`AtlasSource`, cooked
`SpriteAtlas`), cook: `regia_asset_pipeline::atlas_cook`. Example:
[`atlas.example.ron`](atlas.example.ron).

An `.atlas.ron` lists the images to pack into one sprite atlas. `regia cook` packs them with
`texture_packer`'s skyline packer (deterministic order: tallest, widest, name) into as many pages of
at most `max_size` pixels as needed and writes a cooked `SpriteAtlas`. Version **2** (v2 added
`filter` and `normal`, both optional; a v1 file reads unchanged and `regia upgrade-project` rewrites
its version number), hashed by `cargo xtask check-formats`.

```
AtlasSource {
    version: u32,          // 2
    max_size: u32 = 2048,  // largest page side (≥ 16)
    padding: u32 = 1,      // transparent pixels between sprites
    extrude: u32 = 0,      // edge pixels repeated outwards (no bleed when scaled/filtered)
    trim: bool = false,    // pack only the opaque bounds; source size and offset are kept
    filter: nearest | linear = nearest,  // v2; linear cooks mipmaps and extrude >= 1
    sprites: [AtlasSpriteSource],
}
AtlasSpriteSource {
    name: String,                     // unique; with `grid`: name_0, name_1, … (row by row)
    image: String,                    // relative to the .atlas.ron
    pivot: (f32, f32) = (0.5, 0.5),   // (0,0) = bottom-left, (1,1) = top-right
    nine_slice: Option<(u32, u32, u32, u32)> = None,   // (left, top, right, bottom) borders
    grid: Option<(u32, u32)> = None,  // cut into cells of this size
    normal: Option<String> = None,   // v2, normal image; absent looks for image_n beside the color image
}
```

9-slice sprites are never trimmed. A grid cell that is fully transparent becomes a 1×1 transparent
sprite with the cell's source size. Editing any listed image recooks the atlas.

`filter` defaults to nearest, which is what a v1 file means. The cook
clamps each page edge to `min(max_size, 4096)` on Android and iOS and `min(max_size, 8192)` on
desktop. A sprite that does not fit that edge spills onto another page. It is not scaled down.
A linear atlas is packed with mipmaps and at least one extruded edge pixel. Extrude 0 on a linear
atlas is raised to 1 and the cook logs `atlas_extrude_linear`. Nearest atlases stay one mip level.

`normal` is an optional relative path to a tangent-space normal image (+Y up, linear, not sRGB).
When it is absent, the cook uses `name_n` beside the color image (`hero.png` → `hero_n.png`) if
that file exists. The normal image must be the same size as the color image; a mismatch is
refused with `atlas_normal_size`. The cook writes the normals as a second cooked atlas beside the
source, `name.normal.atlas.ron`, using the existing cooked `SpriteAtlas` shape and the color
pages' rectangles. Sprites with no normal are omitted from that atlas.

An Aseprite source (`.aseprite`/`.ase`, ADR-3358) cooks through the same packer without an
`.atlas.ron`: each animation tag becomes one horizontal strip sprite (frames left to right, in
playback order) named by the tag, with a slice's 9-slice and pivot attached when it covers the
tag. Clip timing (per-frame durations, repeat counts) is not atlas data; the cook's
`import_reports.json` carries it for the agent method `import.report`
(`book/agents/import-report.md`).

Cooked `SpriteAtlas` (type path `regia_2d::SpriteAtlas`, postcard): pages (uncompressed RGBA8) and
sprites sorted by name, each with `page`, `rect` (packed, trimmed), `source_size`, `trim_offset`,
`pivot` and `nine_slice`.

**SVG sprites (ADR-3350).** A sprite's `image` may be an `.svg`. It is rasterized at cook time at the UI scales 1x (the
document's own size) and 2x and becomes two sprites named `<name>@<height px>` (for example `home@24` and `home@48`), the
`name@pixels` form `regia_ui::icons::IconAtlas` reads; the `nine_slice` borders are written for 1x and double for 2x. No field
changed, so the version stays 1. `grid` on an SVG sprite is an error (`svg_atlas_unsupported`).
