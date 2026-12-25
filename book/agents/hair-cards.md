# Hair cards

Hair, eyebrows, lashes, fur and foliage drawn as alpha-tested cards get a strand shading model
from the standard material: two Kajiya-Kay highlight lobes, light through the strands, a
root-to-tip colour and alpha ramp, and an alpha strategy. The feature is `LabMaterial::hair`
(`HairFactors`). It defaults off, and a material without it shades exactly as before. The
decision is ADR-245; the papers are in `docs/provenance.md`.

## What is shaded

| Factor | Effect |
|---|---|
| `primary_shift`, `primary_exponent`, `primary_strength` | The first lobe: a tight line, takes the light's colour |
| `secondary_shift`, `secondary_exponent`, `secondary_strength` | The shifted, broader lobe, takes the hair colour |
| `shift_noise`, `streak_density` | Per-strand jitter of both shifts across the card's `u`, so the highlight breaks into streaks |
| `transmission` | Wraps the diffuse cosine, so a card lit from behind glows instead of going black |
| `root_color`, `tip_color`, `root_alpha`, `tip_alpha`, `ramp_start`, `ramp_end` | Multipliers on base colour and alpha, blended along the card's `v` (`ramp_start` above `ramp_end` flips it) |
| `alpha` | `Hashed`, `Sorted` or `Coverage` (below) |

The strand direction is the mesh **tangent** (glTF `TANGENT`), root to tip, and `v` runs root
(0) to tip (1) by default. Cards need tangents; a card with none shades its diffuse and ramp
but no highlight.

## Alpha strategies

- **`Hashed`** (default): the material is alpha tested. On a TSR or TAA frame the threshold is a
  per-pixel, per-frame hash, the same in the depth prepass and the colour pass, so TSR's
  accumulation turns it into fractional coverage. Without TSR it is the hard cutoff
  (`LabMaterial::alpha_cutoff`). Cards write depth, so they need no sorting.
- **`Sorted`**: the material draws in the sorted alpha-blend pass, back to front, with no depth
  writes. Soft tips, no TSR needed; overlapping cards need the draw order to be right. The
  order-independent pass excludes hair cards, so turning that pass on does not change them.
- **`Coverage`**: alpha-to-coverage on multisampled frames. This build has no coverage
  pipeline, so it draws as `Hashed` (ADR-245).

`HairFactors::apply_alpha_mode` writes the matching `alpha_mode` and cutoff on the material;
the renderer also derives the mode itself (`hair::effective_alpha_mode`).

## Shadows

A hair card casts its shadow through its alpha test, using the translucency maps (see
[Translucent shadows](translucent-shadows.md)): the ramp alpha is tested against the cutoff, so
the shadow has the card's strands and not its square outline. Every preset but Mobile Low has
the maps (Mobile High one cascade, Desktop Low and up two or more plus local lights); Mobile Low
casts no hair shadow.

## Agent methods

`render.hair_get {entity}` reads the factors. `render.hair_set {entity, ...}` patches them; any
patch turns hair on, and `enabled: false` turns it off and keeps the tuning. Turning it off
also puts back the alpha mode and cutoff the material had before `render.hair_set` turned hair
on (an opaque mesh is opaque again). The entity gets its own copy of the material, so other
instances of the shared material keep their look.

```json
{"method": "render.hair_set", "params": {"entity": 4294967297, "tip_color": [0.3, 0.2, 0.1],
  "tip_alpha": 0.3, "ramp": [0.2, 0.9], "alpha": "hashed"}}
```

Then `seeing.screenshot` to look at it. Graph surfaces, including foliage sway adoption, apply
the same hair ramp and alpha strategy. Baked maps reserve graph texture slots 4 and 5.

## Authoring in Rust

```rust,ignore
let mut material = LabMaterial::default();
material.hair = HairFactors {
    tip_color: [0.35, 0.28, 0.22],
    tip_alpha: 0.35,
    ..HairFactors::strands()
};
material
    .hair
    .apply_alpha_mode(&mut material.alpha_mode, &mut material.alpha_cutoff);
```

## Tests

`cargo test -p regia_render --test hair_cards` renders a card mesh: pixels change only for the
material that enables hair, the lobes add a highlight, the ramp darkens the tip, the strategies
draw, and the shadow follows the alpha test. `REGIA_PREVIEW=/tmp/hair` also writes the
look-dev fan (hair off and on). `--test hair_cards_warm` checks that no pipeline is created
after warm-up.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
render.hair_get {"entity": 4294967297}
```


## Baked card maps

The export contract Tincal follows for card assets (ADR-15545) is:

| Export | Channels | Color space / preferred desktop compression |
|---|---|---|
| T0 color | RGB color, A opacity | sRGB RGB, linear alpha / BC7 |
| T1 normal | XY, existing `normal_map` | linear / BC5 |
| T2 card strand | R root-to-tip, G optical depth, B strand ID, A perceptual roughness | linear RGBA / BC7 |
| T3 flow | XY direction in the mesh tangent/bitangent frame, `encoded = direction * 0.5 + 0.5` | linear / BC5 |

Root is 0, tip is 1; R replaces v for both ramps and root darkening. Depth 0 is exposed,
1 is deepest; reflected light is multiplied by `exp(-depth_scale * depth)`. This is cheap
baked layer occlusion, not a light-space deep shadow map. Strand ID is a normalized scalar,
constant along a strand; it replaces the procedural shift jitter and adds hue/value variation.
Roughness 0 is tight and 1 is broad: the primary exponent is `clamp(2/r^4-2, 1, 2048)` with
r clamped to 0.04..1, and the secondary preserves its authored exponent ratio. Both blend
with their original exponents by `roughness_strength`.

Flow XY is normalized after sampling, with Z = 0. `(1, 0)` (encoded `(1, 0.5)`) follows the
mesh tangent. `(0, 1)` follows `cross(normal, tangent) * tangent.w`; tangent handedness must
match the mesh. A nearly neutral encoded `(0.5, 0.5)` falls back to the mesh tangent. Use
atlas padding around alpha edges. Do not gamma-encode T1, T2 or T3. Android uses the existing
ASTC/ETC2/EAC cook; flow keeps XY in RG, including ASTC, rather than the normal-map swizzle.

`LabMaterial::card_maps` (`hair::cards::CardMaps`) holds T2 and T3 as `GraphTexture`, accepting
raw pixels, cooked chains, shared, dynamic or counted images. Hair must be enabled. Its
`channels` mask enables T2 fields independently: R=1, G=2, B=4, A=8. Bits without a T2 texture
are inactive. With no maps, the tangent, v ramp, hash noise and authored exponents behave as
before. A missing depth map has visibility 1. Mapped cards reserve material/graph texture
slots 4 and 5 and the edge-wear constants; do not combine their maps with detail maps or edge
wear. Material binding layouts and the GPU record stay the same size. Full-mode adapters
keep the same pipeline family. Adreno/per-frame mode uses the existing variant system's
`card_maps` block for mapped cards or temporal hair; the proven base-shader ceiling stays
unchanged. Optional lighting blocks may be trimmed by the existing budget fitter to retain
the card model. `render.forward_variants` reports the selected block set.

| Factor | Range | Default |
|---|---|---|
| `root_darkening` | 0..1, amount at ramp root | 0 |
| `depth_scale` | 0..8, optical-depth scale | 1 |
| `hue_variation` | 0..1, bounded cyclic RGB tint by ID | 0.08 |
| `value_variation` | 0..1, brightness spread centered at ID 0.5 | 0.12 |
| `roughness_strength` | 0..1, mapped lobe-width blend | 1 |

### Import and mip policy

`regia_asset_pipeline::card_maps::import_card_maps(&CardMapSources)` accepts T2/T3 paths or
separate `root_to_tip`, `depth`, `strand_id` and `roughness` image paths. Separate images use
their R channel without gamma conversion, must have matching dimensions, and override their
packed channel. Missing channels retain independent shader fallbacks. `cook_card_maps` writes
existing KTX2 payloads; `cooked.runtime_maps()?` binds them through the existing native/portable
decode path and keeps the channel mask. Set `material.hair = HairFactors::strands()` and
`material.card_maps = cooked.runtime_maps()?` to attach the export. Runtime-only
card tuning does not add a persistent `.material.ron` field in this release.

`cook_card_albedo` makes the alpha mip choice explicit:

- `CardMipPolicy::Temporal` (default) keeps average opacity for Hashed under TSR/TAA or Sorted.
  Hashing is temporal for hair even if general TAA masked-material hashing is off. The depth
  prepass and color pass use the same threshold. Do not coverage-scale these probability mips.
- `CardMipPolicy::Cutoff(0.5)` reuses Castaño-style coverage-preserving mips for fixed-cutoff
  frames and matching alpha-tested shadows. Supply the material's actual cutoff.

A fixed-cutoff chain and a temporal-probability chain are separate authoring choices: one
chain cannot preserve both hard-cutoff coverage and average opacity. Coverage mode continues
to resolve to Hashed under ADR-245. A real alpha-to-coverage pipeline requires an MSAA frame;
this release does not claim it, including on single-sample frames.

### Inspect and set

`render.hair_get` returns `card_maps` with both texture dimensions, encoding/compression flags,
channel mask, active channel booleans and factors. `render.hair_set` patches `card_maps` and
turns hair on. Omitted fields keep their values; `strand: null` or `flow: null` removes one
map, and `card_maps: null` resets all maps/factors. Raw agent maps are linear RGBA8 images,
with each edge in 1..256; larger imported assets use the Rust importer/texture APIs.

```json
render.hair_set {"entity":4294967297,"card_maps":{"strand":{"width":1,"height":1,"rgba":[0,64,128,160]},"flow":{"width":1,"height":1,"rgba":[255,128,0,255]},"channels":15,"root_darkening":0.3,"depth_scale":1.5,"hue_variation":0.08,"value_variation":0.12,"roughness_strength":1.0}}
```

Validation is atomic: a bad map or factor leaves the entity material and its shared source
unchanged. New errors: `card_map_dimensions` (size/length), `card_map_image` (image shape or
non-byte pixels), `card_map_params` (unknown fields, channel bits or factor range). Existing
entity and scalar errors remain the hair methods' existing protocol errors.

### Sway and generated lab

`FoliageSway::adopt` works with these cards. The mapped card's tangent and bitangent are
transformed by the position offset's differential (symmetric 1/64 m central difference, ADR-15781),
then flow is resolved in that deformed frame. The highlight follows the bend rather than the rest pose.

`cargo test -p regia_render --test card_maps_frames` checks every map in a lab frame,
channel-off/hair-off controls, thin minified strands on TAA, and a swaying flow highlight
against the CPU-deformed card. Set `REGIA_CARD_MAP_PREVIEW=<dir>` and run
`generated_hair_and_grass_card_lab_sample` to write `hair-grass-card-maps.png`: a generated
hair-card set and swaying grass-card set, no third-party assets and no golden images.
`--test card_maps_cpu` checks the CPU mirrors; `cargo test -p regia_asset_pipeline --test
card_maps` checks separate-map import, packing and compression. Agent hair unit tests check
inspect/set, omitted fields, invalid requests, clearing and shared-material isolation.


The Mobile lite path keeps its existing standard-surface fallback for hair. Select the full
forward path (`FrameRenderer::set_forward_lite(Some(ForwardLite::Off))`) or a graph material,
such as foliage adoption, when the strand model is needed on those tiers.
