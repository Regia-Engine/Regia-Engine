# Terrain layer rules (`.layerrules.ron` v1)

Registry name: `terrain-layer-rules`. Additive recipe format (ADR-16093, spec 26 § 10).
`regia_terrain::rules::TerrainRuleSet` reads/writes it. `regia upgrade-project` validates v1
and leaves its bytes unchanged. Other versions are refused; no earlier version exists.
Existing `.terrain.layers.ron`, `.scatter.ron`, `.weights.bin` and `.scatterpaint.bin` do not change.

The root fields are `version: 1`, `seed: u64`, `fallback_layer: u8`, `layers: [LayerRule]`
and `scatter: [ScatterRule]`. Omitted fields other than the version use Rust defaults;
unknown fields are refused. Text is limited to 1 MiB, 64 rules of each kind and 16 ranges
per rule. Rule names are nonempty, at most 256 UTF-8 bytes. Layer indices are 0..7.

LayerRule fields: `name`, `target_layer`, `weight` (finite, nonnegative), `order: i32`,
`ranges`. ScatterRule fields: `name`, `class` (existing scatter class name), `min_spacing`
(finite meters >=0.01), `exclusion_radius` (finite nonnegative meters), `density` (0..1
keep probability), `order`, `ranges`. Scatter mesh selection, scale/rotation jitter and
slope alignment come from the named existing class.

A range is `(input: Height, min: 0.0, max: 100.0, falloff: 2.0)`. All numbers are finite;
min<=max and falloff>=0. Inputs: Height, Slope, Aspect, Curvature, Flow, Deposition,
LooseMaterial, SnowCoverage, SandCoverage, Wetness, Noise, LayerWeight(0..7).
LayerWeight is valid only for scatter; layer rules cannot form cycles.

A range is zero outside [min,max]. Zero falloff makes a hard closed range. Otherwise its
two inside smoothstep ramps multiply; the rule mask is the product of its ranges.
Aspect is clockwise from -Z toward +X in radians, 0 on flat terrain; use two rules for a
band crossing the 0/2pi seam. Units, optional-map alignment and blend arithmetic are in
[the agent guide](../../book/agents/terrain-rules.md). Missing optional signals skip the
entire rule and are reported by name; a present zero raster is distinct from an absent one.

Layer contributions resolve in `(order,list index)` order using a normalized sum.
The zero-sum fallback is explicit. Largest-remainder quantization produces exactly 255
byte units per texel in the existing LayerWeightMap. Scatter has horizontal minimum
spacing, summed-radius external disk exclusions and existing capsule-chain corridors.
Bakes are bounded to 4,194,304 terrain samples; Poisson geometry to 4,194,304 grid cells
and 262,144 points/instances. Increase spacing for larger regions. Refusals never publish
partial output. No dependence on platform libm, hash iteration or parallel reductions.

```ron
(
    version: 1,
    seed: 42,
    fallback_layer: 0,
    layers: [
        (name: "ground", target_layer: 0),
        (name: "steep rock", target_layer: 1, weight: 4.0,
         ranges: [(input: Slope, min: 0.7, max: 1.6, falloff: 0.1)]),
    ],
    scatter: [
        (name: "stones", class: "stones", min_spacing: 2.0,
         ranges: [(input: LayerWeight(1), min: 0.3, max: 1.0, falloff: 0.1)]),
    ],
)
```

The fuzz registry target `terrain-layer-rules` consumes the same loader and canonical
writer. Its v1 corpus fixture and FNV-1a entry freeze the initial shape. `check-formats`
hashes the root, nested structs and input enum including tuple-variant shapes.

Ranges reaching natural signal endpoints omit that inside ramp: 0..1 for coverage, wetness,
noise and baked weights; 0..pi/2 for slope; 0..tau for aspect (so two aspect ranges can meet
at north without a seam hole). Interior thresholds and height/curvature supports keep their ramps.
