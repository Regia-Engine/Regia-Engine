# Alpha coverage and channel packing

Two texture cook features for foliage and packed material maps (ADR-3090), with two read-only agent
methods to check them.

## Alpha-tested mips keep their coverage

An alpha-tested texture (leaf cards, fences, hair cards) draws a texel where its alpha reaches the
material's cutoff. Each mip box-filters the level above, so opaque leaves average with the gaps
between them and fall under the cutoff: every smaller mip passes fewer texels, and a far canopy
thins out until it disappears.

The cook corrects this when it knows the cutoff. It takes the cutoff from the first of these that
gives one:

1. `alpha_cutoff` in the image's `.meta` `settings`. It always wins.
2. The glTF material: the base color image of an `alphaMode: MASK` material uses the material's
   `alphaCutoff`, or 0.5 when the file gives none (ADR-17182). Nothing needs to be written.

Set it by hand for an image no glTF `MASK` material uses, or to override the material:

```ron
(alpha_cutoff: Some(0.5))
```

`alpha_cutoff: Some(0.0)` turns the correction off and keeps the plain box-filtered chain.

When `MASK` materials in one glTF use the same image with different cutoffs, the lowest one is used,
because it keeps the most texels, and the import warns `mask_cutoff_conflict` with the names of the
materials. Set `alpha_cutoff` in the image's `.meta` to choose the value yourself.

With a cutoff, the cook scales each mip's alpha so the fraction of texels at or above the cutoff
matches mip 0's (Castano, "Computing Alpha Mipmaps", 2010): within 2 % on every level of 8×8 texels
or more, and as close as one texel allows on the smallest ones. The scaling runs before compression,
so BC7, BC3, ASTC and ETC2 / EAC all get the corrected chain. The setting reads alpha, or red for a
texture cooked as `usage: Some(mask)`; a normal map ignores it.

It works on standalone images (PNG, JPEG, TGA, BMP), on images a glTF references (the image's own
`.meta`), and on `.texpack.ron` outputs. An image with no setting that no `MASK` material uses as its
base color cooks to the same bytes as without this feature, and so do the images of `OPAQUE` and
`BLEND` materials. The cutoff is part of the cook key, so changing it recooks the texture (and the
glTF that uses it), and changing nothing does not.

A cutoff that comes from a material belongs to that model's cook of the image. If the image's `.meta`
gives no `alpha_cutoff`, the masked cook gets a `#gltf_texture/<settings hash>` variant path and id,
and an opaque model of the same image keeps the image's own. When only `MASK` models use the image, its
own id has no cooked file: an asset that reads the image directly gets the cook warning
`shared_texture_unowned`. Set `alpha_cutoff` in the `.meta` to put the cook back on the image's own id.

HLOD proxy atlases with holes opt in on their own: their base colour cooks with the proxy's cutout
cutoff (0.5).

An uncompressed texture (`compress: Some(false)`) keeps a single level; the renderer builds its mips
at load, without this correction.

## Channel-pack recipes

A `.texpack.ron` builds one texture from up to four source images, each output channel a source's
channel (optionally inverted) or a constant. See [the format page](../../docs/formats/texpack-ron.md)
for every field and error code. The packed texture cooks like a PNG with the recipe's `.meta`
settings, and every source is a cook input: editing one recooks the recipe, live.

## `assets.texture_coverage`

```json
{ "method": "assets.texture_coverage", "params": { "asset": "assets/trees/oak_leaves.png" } }
```

Decodes every mip of a cooked texture with the runtime's CPU decoders and reports the fraction of
texels at or above the cutoff. Params: `asset` (path or id, required), `cutoff` (in (0, 1]; default
the `.meta`'s `alpha_cutoff`, else the lowest cutoff of the cooked `MASK` materials that use the
texture as their base color, else 0.5), `channel` (`a` or `r`; default alpha, red for a mask).
The `.meta` read is capped: a sidecar larger than 1 MiB counts as setting no cutoff (the call is
read-scoped, so a huge planted sidecar is never read whole), and `cutoff_source` then reports
`param`, `material` or `default`.

For shared external glTF images, pass the image path (for example `assets/trees/oak_leaves.png`),
its `#gltf_texture/<settings hash>` variant path, or the current texture id from a material slot or
the model's `.meta` sub-asset table. The old `<gltf>#texture/<n>` manifest path remains valid
for private images (embedded images or external sources outside the project). Recook before resolving migrated ids; see [cooked packs](cooked-packs.md).

The answer: `levels: [{ level, width, height, coverage, mean }]`, `mip0_coverage`, `max_drop` (the
largest difference from mip 0 among levels of 64 texels or more), `preserved` (`max_drop` within
2 %), `cutoff`, `cutoff_source` (`param`, `meta`,
`material` or `default`), `usage`, `format`, `channel`.

A texture with `preserved: false` and a falling coverage is a canopy that will thin out at distance.
Recook a model that an older version cooked; otherwise add `alpha_cutoff` to the image's `.meta` and
recook. With `alpha_cutoff: Some(0.0)` and a `MASK` material, `cutoff_source` is `material` (the cutoff
the shader tests) and `preserved: false` is expected.

Error codes:

| Code | When |
|---|---|
| `F0016` | No asset server, no manifest entry for the asset, or no cooked file. |
| `texture_coverage_bad_param` | `cutoff` is not a number in (0, 1], or `channel` is not `a` or `r`. |
| `texture_coverage_not_texture` | The asset is not a cooked texture or image, or it is a normal map. |
| `texture_coverage_undecodable` | The format has no CPU decoder (BC6H, HDR ASTC) or a level does not decode. |

## `assets.texpack_dry_run`

```json
{ "method": "assets.texpack_dry_run", "params": { "path": "assets/rocks/rock_orm.texpack.ron" } }
```

Checks a recipe without cooking: the parse, each channel (`ao.r`, `1 - gloss.r`, `0.25`), every
source with its size (image headers only, nested recipes followed) and whether it is resized, the
output size, the usage and every input file. A recipe that would fail the cook answers
`{ ok: false, code, message }` with its `texpack_*` code (the list is on the format page:
`texpack_parse`, `texpack_version`, `texpack_bad_sources`, `texpack_unknown_source`,
`texpack_bad_channel`, `texpack_bad_constant`, `texpack_bad_path`, `texpack_missing_source`,
`texpack_decode`, `texpack_size_mismatch`, `texpack_bad_size`, `texpack_cycle`).

Error codes of the call itself:

| Code | When |
|---|---|
| `texpack_dry_run_bad_param` | `path` is missing or does not end in `.texpack.ron`. |
| `F0002` (`path_outside_project`) | `path` leaves the project. |
