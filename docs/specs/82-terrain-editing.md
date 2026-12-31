# 82 — Terrain editing completion and wind groundwork

Status: proposed (ADR-1853). Plan item: **terrain editing** (sculpt, paint, holes, scatter brush), `master-plan.md` v0.3.x (b),
and `22-tier2.md` § T2.5 (sculpt raise/lower/smooth/flatten/**noise/ramp**, paint layers, **import/export 16-bit PNG/RAW**); plus
the groundwork for "foliage wind and grass at scale" (`versions.md` v0.4.0, N18). Crates: `regia_terrain`, `regia_agent`,
`regia_editor`.

No reviewed public spec set covers this item: the Regia docs are the source. Sources used: the Regia specs named here, the
code on `main`, and public papers (§ 11). No other engine's text, names or settings.

## 1. Built baseline (main, 2026-10-29)

Already on `main`, and not rebuilt here:

| Piece | Where | Notes |
|---|---|---|
| Brush core: Raise, Lower, Flatten, Assign, Smooth; circle and rectangle; hardness; threaded and synchronous strokes agree bit for bit | `regia_terrain::brush` (ported from Fyrox, MIT) | each sample written once per stroke from its original value |
| Stroke glue: dirty rect to the GPU, min/max pyramid, per-stroke undo, incremental re-cook of touched cook tiles | `regia_terrain::edit` (`apply_stroke`, `TerrainEdits`, `StrokeUndo`, `recook_tiles`) | |
| Painted layer weights | `regia_terrain::layer_paint`, `TerrainPaint` | |
| Editor tool: `T`, `[` `]`, `-` `=`, `1`..`5`, Shift inverts, one undo per stroke, brush outline | `regia_editor::terrain_tool` | |
| Agent: `terrain.stroke` | `regia_agent::terrain` | `book/agents/terrain-editing.md` |
| Holes: named holes, `terrain.set_hole`, `holes.ron` v2 | ADR-1595 | agent only: no editor mode, and nothing but `upgrade-project` wrote the file |
| Runtime height patches (`TerrainHeightPatches`, `terrain.patch_heights`) | ADR-1595 | `specs/25` § 7.4 / H4 |
| Grass density edits (`TerrainGrassHandle::scale_density`) | ADR-1400 | the grass "scatter brush" |
| Grass sway | `grass.wgsl` | one fixed wind direction `(1, 0.3)`, per-class amplitude and frequency, a global `sway_scale` |

What is missing, and what this spec adds:

1. **Noise and Ramp sculpt modes** (T2.5).
2. **Heightmap export and import**: a save writes only the cooked `.fckd`; the authoring source (the 16-bit PNG) never
   sees a sculpt, so a re-import from source loses every edit. T2.5 asks for 16-bit PNG and RAW both ways.
3. **Wind as data**: the grass's wind direction is a shader constant. Foliage wind (v0.4.0) needs one wind every swaying
   thing reads, on the GPU and on the CPU.
4. **Holes in the editor, and saved**: a hole cut in a session was lost with it (§ 6, § 5).

## 2. Noise and Ramp brush modes

`regia_terrain::brush::BrushMode` gains two variants:

```rust
/// Add seeded value noise in `-amount..=amount` (metres for heights, weight fraction for layers).
Noise { amount: f32, wavelength: f32, seed: u32 },
/// Blend toward the line from `start` to `end` (sample coordinates, column then row): the target at a
/// sample is `start_value`..`end_value` by the sample's projection onto the segment, clamped to it.
Ramp { start: [f32; 2], end: [f32; 2], start_value: f32, end_value: f32 },
```

- **Noise.** `result = original.raise(alpha · amount · (2 · value_noise2(col / wavelength, row / wavelength, seed) − 1))`.
  `wavelength` is in samples (≥ 0.5). `regia_terrain::noise::value_noise2` (quintic fade, integer hash) is the source, so the
  same seed gives the same field on every machine (integer lattice, `f32` interpolation in a fixed order).
- **Ramp.** With `d = end − start`: `t = clamp(dot(p − start, d) / dot(d, d), 0, 1)` (`t = 0` when `|d|² < 1e-6`),
  `target = start_value + (end_value − start_value) · t`, `result = original.lerp_to(target, alpha)`. A ramp stroke stamps at the
  start and smears to the end, so the brush width is the ramp width and the hardness its shoulder.
- `BrushMode::name` returns `"noise"` and `"ramp"`; `inverted()` negates the noise amount and swaps the ramp's ends.
- `validate_brush` refuses a non-finite `amount`, a `wavelength` below 0.5 or non-finite, and non-finite ramp values.
- Helper: `regia_terrain::ramp_mode(map, from_xz, to_xz, from_height, to_height) -> BrushMode` converts world XZ metres into
  sample coordinates; `None` heights take the map's bilinear height at that end.
- Both modes run through the existing stroke path, so they get one undo step, the dirty-rect upload and the incremental
  re-cook for free.

## 3. Heightmap export and import

Module `regia_terrain::height_io` (runtime crate, no new dependency):

```rust
pub enum RawEndian { Little, Big }
pub fn encode_r16(hf: &Heightfield, endian: RawEndian) -> Vec<u8>;
pub fn decode_r16(bytes: &[u8], width: u32, height: u32, endian: RawEndian) -> Result<Heightfield, HeightIoError>;
pub fn square_side(byte_len: usize) -> Option<u32>;               // RAW without a size: a square grid
pub struct HeightExport { pub heightfield: Heightfield, pub clamped_low: u64, pub clamped_high: u64 }
pub fn export_heights(map: &TerrainMap) -> HeightExport;          // TerrainMap::to_heightfield + clamp counts
pub fn import_heights(terrain: &mut Terrain, edits: &mut TerrainEdits, hf: &Heightfield) -> Result<HeightImport, HeightIoError>;
pub struct HeightImport { pub changed: u64, pub dirty: DirtyRect, pub undo: Option<StrokeUndo> }
pub const MAX_IMPORT_UNDO_SAMPLES: usize = 1 << 22;
```

- Encoding is the map's own 16-bit grid: `round((h − offset) · 65535 / scale)` clamped (`TerrainMap::to_heightfield`); the
  import is its inverse (`TerrainMap::new`'s formula), so export → import is the identity on every sample a save could hold.
- Row 0 of the file is the map's row 0 (the −Z edge), as the cooker's PNG import reads it (`import_png_height`).
- An import must match the map's size (`HeightIoError::SizeMismatch` names both). It writes only changed samples, notes
  the dirty rectangle and edit cells on `TerrainEdits` (GPU upload, unsaved tiles) and returns one undo record of the
  changed samples (16 bytes each). Above `MAX_IMPORT_UNDO_SAMPLES` changed samples (64 MiB of undo) the import still applies
  and `undo` is `None`; an import that changes nothing also returns `undo: None`. `dirty` bounds the changed samples (empty
  when none changed) and is the agent reply's `dirty` (ADR-5815).
- PNG: 16-bit grayscale, big-endian samples as the PNG standard requires, written and read by `regia_agent` (which already
  links `png`). RAW `.r16`: headerless, little-endian by default.
- Files are written atomically (temporary file in the same directory, then rename).

### 3.1 Formats

No new Regia format. `.png` (16-bit gray) and `.r16` are external interchange formats with no `format_version`; the frozen
cooked heightfield (`.fckd`) and `holes.ron` v2 are unchanged. `<map>.weights.bin` is the existing `LayerWeightMap` blob
(`LAYER_WEIGHTS_FORMAT_VERSION` 1, unchanged), now also a file: a later shape change bumps that version with a migrator, as
`specs/12` § 4a asks. Migration: none needed.

## 4. Wind (groundwork)

Module `regia_terrain::wind`:

```rust
#[derive(Resource, Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TerrainWind {
    pub direction: [f32; 2],   // XZ, need not be unit; default [1.0, 0.3]
    pub strength: f32,         // multiplies every sway amplitude, 0..=4, default 1
    pub frequency_scale: f32,  // multiplies every sway frequency, 0.1..=4, default 1
    pub gust: f32,             // weight of the second harmonic, 0..=1, default 0.35
    pub style: WindStyle,      // Classic (default, the formula below) or Natural (ADR-2446)
}
impl TerrainWind {
    pub fn usable_direction(direction: [f32; 2]) -> bool;                  // finite, length in 1e-6..=1e6
    pub fn clamped(self) -> Self;
    pub fn unit_direction(&self) -> [f32; 2];
    pub fn gust_wave(&self, phase: f32, hz: f32, time_s: f32) -> f32;      // sin(w + phase) + gust · sin(2.3 w + 1.7 phase)
    pub fn sway_offset(&self, pos_xz: [f32; 2], jitter: f32, amplitude_hz: [f32; 2], sway_scale: f32, s: f32, time_s: f32) -> [f32; 2];
}
```

- Later additions (ADR-5815 records them here): `style` and `natural_offset` (the opt-in natural sway, ADR-2446),
  `gpu_words` (the `wind` vec4 the shader reads), `steered_by` / `couple_scene_wind` (a scene wind steers this one,
  ADR-2028 addendum and ADR-2032). `GrassParams` has grown since (288 bytes now); the size is pinned against the parsed WGSL
  (`gpu::grass::tests::gpu_structs_match_the_parsed_wgsl_layout`).
- The default reproduces the old shader constant exactly (direction `(1, 0.3)` normalized on the GPU, factors of 1, the
  0.35 second harmonic), so every existing grass image is unchanged.
- `TerrainGrassHandle::{set_wind, wind}` carry it to the bound `GrassLayer`, which packs it into a new `wind: vec4<f32>`
  of `GrassParams` (`direction.x, direction.z, frequency_scale, gust`) and multiplies `strength` into the sway scale.
- `TerrainPlugin` copies a changed `TerrainWind` resource into the world's `TerrainGrassHandle` each frame (no work when
  unchanged).
- `sway_offset` is the CPU mirror of the blade's sway: future foliage (scatter meshes) and gameplay (cloth, audio) read
  the same wind. The sun-cascade pass draws the rest pose while the sway clock is still; once the clock moves, the cascades named by the dynamic-caster class draw the swayed blade (spec 88 § 2.4).
- Wind is visual only and never feeds the simulation; it is a function of `(position, time)` with no state, so two renders
  with the same clock sway the same.

## 5. Agent-protocol surface

| Method | Params | Reply | Codes |
|---|---|---|---|
| `terrain.stroke` (extended) | `mode: "noise"` with `strength` (m), `wavelength` (m, default 8 samples), `seed`; `mode: "ramp"` with `center` → `to` (or the last `path` point), optional `from_height`, `to_height` | as before | `F0003` |
| `terrain.export_heights` | `path`, `format` (`"png"` / `"r16"`, default by extension), `endian` (`"little"` / `"big"`), `entity` | `{entity, path, format, width, height, bytes, clamped_low, clamped_high}` | `height_io_bad_format`, `height_io_write` |
| `terrain.import_heights` | `path`, `format`, `endian`, `width`/`height` (RAW; default a square from the byte count), `entity` | `{entity, path, format, width, height, changed, undoable, dirty}` | `height_io_bad_format`, `height_io_read`, `height_io_decode`, `height_io_size_mismatch` |
| `terrain.save_holes` | `path` (a map or level file, or a `.holes.ron` name, under the project root) | `{path, bytes, shapes, named}` | `holes_write` |
| `terrain.save_paint` | `path` (a map or level file, or a `.weights.bin` name), `entity` | `{entity, path, width, height, layers, bytes}` | `F0003`, `height_io_write` |
| `terrain.load_paint` | `path`, `entity` | `{entity, path, width, height, layers}` | `F0003`, `height_io_read`, `height_io_decode`, `height_io_size_mismatch` |
| `terrain.wind` | none | the `TerrainWind` in effect, `unit_direction`, `grass_linked` | |
| `terrain.set_wind` | any of `direction` `[x, z]`, `strength`, `frequency_scale`, `gust`, `style` (ADR-2446) | the clamped `TerrainWind` | `wind_bad_direction`, `wind_bad_style` |

An import is logged to `TerrainStrokeLog` like a stroke, so the editor turns it into one undo step.

Paths are relative to the project root, without `..`, and may not leave it through a symlink: the deepest part of the path
that exists is resolved and checked, for an import and for an export that would create directories. A file over
`2 · 16384² + 1 MiB` bytes (a `.weights.bin` for `terrain.load_paint`: `2^30 + 1 MiB`, the largest weight map
`terrain.save_paint` can write, ADR-5815) is refused before it is read (`height_io_decode`).

Guide pages: `book/agents/terrain-editing.md` (new sections: noise, ramp, export/import) and `book/agents/terrain-wind.md`.

## 6. Editor

- Hotkey `6` selects Noise (strength in metres, seed advances each stroke so repeated strokes do not stack the same field);
  `7` selects Ramp: press at the start, drag, release at the end; the stroke runs on release from the press point to the
  release point with the heights under both ends.
- The status line shows the new mode names.
- Hotkey `8` selects Hole. A click cuts a round hole of the brush's size; a drag (longer than a quarter of the radius) cuts a
  slot along it as wide as the brush (`HoleShape::segment`); Shift removes the named hole under the release point. Ids are
  the lowest free `editor_hole_<n>`. Each edit is one undo entry (`TerrainHoleCommand`), through the linked draw's
  `TerrainHoles` when there is one, else on the `Terrain`.
- The editor does not load `<map>.holes.ron` with a level, so the first hole edit of a session merges the file in (named
  holes by id, unnamed footprints when the session has none): a save cannot drop them. A file that exists and cannot be
  read refuses the edit, so it is never replaced.
- **One save.** `level_io::save_level_and_terrain` is the save behind Save, Save As, saving on close and `editor.save_level`:
  the level, the re-cooked tiles (`save_terrain_edits`), `<map>.holes.ron` after a hole edit (`save_terrain_holes`) and
  `<map>.weights.bin` after a paint edit (`save_terrain_paint`), atomically, next to the level. A level has one of each
  file, so holes or paint unsaved on two terrains refuse the save instead of keeping the last writer (ADR-1957). Before this the UI's saves wrote
  the level alone, so a sculpt survived only an agent's `editor.save_level`, and nothing wrote painted weights. The autosave
  stays `save_level_file`: a recovery copy must not touch the cooked heightfield or the level's files.
- Reply fields of `editor.save_level`: `terrain_tiles_recooked`, `terrain_holes_file`, `terrain_paint_file`.
- A level does not reference a terrain: a `Terrain` in the editor comes from the host, which also inserts
  `TerrainCookTarget`, `TerrainPaint` and loads the holes and weights files. See § 12.

## 7. Determinism

- Noise: integer lattice hash plus `f32` interpolation in a fixed order: the same seed, brush and path give bit-identical
  heights on one build (cross-platform bitwise equality of `f32` arithmetic is not promised; the exported 16-bit file is the
  shareable result).
- Ramp, import, export: pure functions of the map and the inputs.
- Wind: stateless function of position and clock.

## 8. Tests and acceptance

- `brush`: noise is zero-mean over a large stamp, bounded by `amount`, reproducible by seed and different across seeds;
  ramp writes the interpolated heights along its axis at full alpha and leaves samples outside the brush; inverted modes.
- `edit::validate_brush` refuses bad noise and ramp parameters.
- `height_io`: R16 round trip in both endians; export → import is the identity; size mismatch refused; clamp counts;
  import undo restores the map bit for bit; the undo cap keeps the record at the limit and returns `None` one sample past it,
  with the heights applied.
- `wind`: the default equals the legacy constant formula; direction normalization; `clamped` repairs non-finite input;
  `GrassParams` stays 16-byte aligned and matches the WGSL size (shader parse test).
- Agent: noise and ramp strokes, export → import round trip through PNG and R16 files in a unique temp dir, size mismatch
  code, wind get/set and its push into the grass handle, a symlink cannot leave the project root, an oversize file is
  refused before it is read.
- Editor: a threaded Noise stroke matches the synchronous path bit for bit. Hole mode: click, drag, undo, redo, Shift removal,
  a linked draw; a save keeps the holes on disk, follows undo, writes nothing without an edit, and never replaces a broken file.
- `terrain.save_holes`: the file loads back, closed holes keep their state, a bad path and a failed write get their codes.
- `terrain.save_paint` / `terrain.load_paint`: a round trip into a fresh terrain, the upload mark, the unsaved mark, a grid
  mismatch, a missing and a broken file. Editor: the weights file is written only after a paint edit.
- The Save path itself (`EditorShell::save_level`): a sculpt, a hole and a paint stroke reach their files.
- No golden changes: the default wind reproduces the old shader.

## 9. Platforms

Pure Rust and WGSL; no platform code. Linux, Windows and Android aarch64 build the same code (`cargo ndk -t arm64-v8a
check -p regia`). The editor parts are desktop-only, as the editor is. File export on Android goes through the agent's
paths like any other agent file write.

## 10. Performance budget

- Noise and Ramp cost what Flatten costs per sample plus one noise lookup: inside the existing stroke budget.
- Export/import: one pass over the map (4097² ≈ 16.8 M samples: one allocation of 32 MiB for the file); editor-time only,
  under a `tracing` span.
- Wind: one 16-byte uniform field, written with the grass params each frame; no new pass.

## 11. Provenance

- Value noise with a quintic fade: K. Perlin, "Improving Noise", SIGGRAPH 2002 (already the source of `noise.rs`).
- Ramp: linear interpolation along a segment projection (standard vector algebra).
- RAW 16-bit heightmaps: headerless row-major unsigned 16-bit samples (the common interchange layout);
  PNG 16-bit grayscale: W3C PNG Specification (Third Edition), § 7.1 (big-endian samples), § 11.2.2 (IHDR bit depth 16).
- Grass sway as a sum of two sines phased by position along the wind: the blade model already in `grass.wgsl`
  (ADR-1400); wind as one shared parameter block read by every swaying thing is in-house design.

## 12. Out of scope

Each row below is parked under O-SPECOUT (ADR-10625) unless it names a lane or says it is built:

- ~~Foliage (scatter mesh) sway and the dynamic-caster shadow class (v0.4.0, N18)~~: built, spec 88 (ADR-2028).
- A wind field that varies in space: built since (spec 141, ADR-11450); wind volumes stay parked (O-SPECOUT,
  ADR-10625). Weather is built since, spec 99 (ADR-1847).
- Hole painting as a raster brush (holes are shapes, ADR-1595).
- A level that names its terrain, so the stock editor can open one without a host. It needs a field in the frozen
  `.level.ron` and a loader; until then `TerrainCookTarget` and the holes and weights files stay the host's to wire.
- A grass density brush. Grass density edits stay on `terrain.set_grass` and `TerrainGrassHandle::scale_density`: the density
  mask is baked at load and has no saved form, so a brush would lose its work on reload. It needs a sidecar format (a
  `format_version`, a migrator row) and a replay at load. Mesh-instance painting (T2.5) is § 13.
- Erosion and other simulation brushes; the 2-point ramp gizmo beyond press/release.

## 13. Painted mesh instances (ADR-1936)

The T2.5 line "painted instances (density, scale/rotation jitter, slope/height filters) stored per tile; GPU instanced with
per-cell culling and distance fade". Module `regia_terrain::scatter::painted`.

**Storage.** `PaintedScatter`: per class (by name), a mesh path table and a map of 64 m tiles anchored at the world origin, each
an `Arc` of instances sorted by id. A clone shares the tiles, so a snapshot costs one pointer per tile and an edit copies the
tiles it touches. `PaintedInstance`: `id`, `mesh`, `flags`, `position`, `normal`, `yaw`, `scale`, `shade`, `tilt`. Classes and meshes
are names and paths, so reordering a `.scatter.ron` moves nothing; what the set no longer names is kept and not drawn. Tilt and
shade are stored as draws and resolved against the class at placement, so a class edit restyles what was painted. `flags` is
reserved for per-instance foliage wind (spec 88): v1 writes 0 and keeps what it reads. Wind itself is not in this section.

**Brush.** `ScatterBrush`: class, mode (paint or erase), shape, hardness, strength, density (per square meter), scale `[min, max]`
(a multiplier on the class's scale), slope and height filters, `min_distance`, seed. `ScatterBrush::for_class` takes the filters
from the class; the class's layer mask, exclusions and holes rule always apply.

**Candidates.** A grid of cell `1 / sqrt(density)` meters anchored at the world origin. Cell `(cx, cz)` draws ten values from PCG32
seeded by a SplitMix64 mix of the set seed, the class name's FNV-1a hash, the brush seed, the cell size and the coordinate. Its
position is `(cell index + draw) · cell`, and its id a second mix of the same inputs. Coverage at a candidate is the brush
falloff (`CircleRaster` / `RectRaster` strength through `apply_hardness`) at the nearest point of each path segment, maximized over
the path. A candidate is placed when its draw is below `coverage · strength`, it passes the filters and its id is not in its tile. So
density is a target, a repeated stroke adds nothing, and a path cut into segments gives the same set as the whole path (with
`min_distance` 0; with it, the order of arrival decides who is kept).

**Erase.** Removes instances under the brush that pass the filters, each by its own draw (seeded by its id and the brush seed)
against `coverage · strength`.

**Journal.** A stroke returns `StrokeUndo::Scatter(ScatterStroke)`: the instances added and removed, with the mesh table. It
goes on `TerrainStrokeLog` from the agent and on the editor's undo stack through `TerrainStrokeCommand`; `StrokeUndo::restore`
gains a `scatter` argument. An undo restores the bytes of the store. A drag in the editor is one entry (`ScatterStroke::merge`).

**Drawing.** `ScatterField::set_painted(&PaintedScatter)` compares the store's generation (a process-wide counter) and returns when
it has that store. Otherwise it diffs tile `Arc`s by pointer, drops the field tiles and pending placements under changed storage
tiles and keeps a snapshot; `update` places those tiles again. `place_tile` appends the painted instances of its box to the seeded
ones as `build_instance` sees them, so culling, LOD, fade, shadows, contact and impostors are the existing path. The GPU impostor
layer re-uploads on a painted edit, because a tile id does not show that a tile's content changed. `extract_runtime_scatter` syncs
the store of the terrain with the lowest entity id.

**Seating.** Instances keep height and normal. `TerrainEdits` tracks a re-seat rectangle (`note`, `note_scatter`) and
`reseat_painted_scatter` (`TerrainPlugin`, `Update`) re-seats what lies in it, two samples wider for the lookup reach. Tiles nothing
moved in are not copied, and re-seating after an undone sculpt gives the old bytes. A sculpt does not re-run filters.

**File.** `<map>.scatterpaint.bin`: `docs/formats/terrain.md` § 10. The same instances give the same bytes. It ships raw beside the map.

**Limits.** 4 Mi candidates per stroke, 16 Mi instances per store, density 64 per square meter, brush reach 4096 m, 2 GiB read.

**Agent.** `terrain.scatter_stroke`, `terrain.scatter_paint`, `terrain.save_scatter_paint`, `terrain.load_scatter_paint`
(`book/agents/terrain-scatter-paint.md`), codes `scatter_paint_*`, guide topic `terrain-scatter-paint`.

**Editor.** Hotkey `9` selects Scatter: `-` `=` density, `,` `.` class, Shift erases, instances appear as the drag goes, one undo entry.
It needs a scatter set (`RuntimeScatter` or `ScatterPaintSet`). `frame_effects` loads the level's file, once per level and terrain;
`save_terrain_scatter` writes it from every save, after an edit or when the level has no file yet. A file that cannot be read refuses
edits and is never replaced. `editor.save_level` replies `terrain_scatter_file`.

**Tests.** `regia_terrain::scatter::painted::tests`, `crates/regia_terrain/tests/scatter_paint.rs` (the field, tiles, the journal, the ECS
frame, sculpt re-seat, a lavapipe frame), `regia_agent::terrain_scatter_paint::tests`, `regia_editor::terrain_tool::tests` (mode 9, undo,
save and load, a broken file), `regia_editor::shell::tests::save_level_saves_what_the_terrain_tool_edited`.

**Not here.** Foliage wind on instances (spec 88, `flags` keeps the format open). Filters against painted layer weights (layer masks read
the procedural weights, as seeded placement does). A class picker panel in the editor. Stroke previews. Per-instance edits (move one tree).

## 14. Terrain editing remainder (ADR-2411)

Built after § 12 listed them as out of scope: the level that names its terrain and the grass density brush, plus editor UI
for § 3's heightmap export/import and for `.scatter.ron` rules. `<map>.weights.bin` was already registered (ADR-2316).

- **The level names its terrain.** Scene format v12: `LevelSettings::terrain` (`layers`, `map`, `world_width_m`,
  `height_scale_m`, `height_offset_m`; `docs/formats/scene-files.md`). `regia_terrain::level_terrain` loads it from the
  cooked heightfield (`terrain/heightfield` under the layer file's map id) and the side files under `map` (empty: the level's
  own name); `LevelTerrainPlugin` is the opt-in runtime system. The editor builds it when the level opens, with a
  `TerrainCookTarget`, and every side file follows `map`. A v11 level migrates naming none: same side files, the host's
  heightfield, the same terrain. § 6's last bullet and § 12's first out-of-scope item are superseded.
- **Grass density.** `regia_terrain::grass_density::GrassDensityPaint` and `<map>.grassdensity.bin` v1
  (`docs/formats/grass-density.md`): a deterministic brush with exact undo, read by the grass bake as per-class multipliers.
  Editor Terrain mode `0`, one undo entry per drag, written by every save after an edit. § 12's grass density item is
  superseded; a live GPU re-bake per stroke stays with the host.
- **Editor Terrain panel** (`regia_editor::terrain_panel`, `Panel::Terrain`): level terrain status, heightmap Export/Import
  (16-bit PNG and RAW; the height scaling is `docs/formats/terrain.md` § 11), the density target, the scatter rule editor
  (fields by name, add/remove class, canonical RON save).
- **Agent:** `terrain.level_terrain`, `set_level_terrain`, `load_level_terrain`, `grass_density_stroke`,
  `undo_grass_density`, `redo_grass_density`, `grass_density`, `save_grass_density`, `load_grass_density`,
  `scatter_rules`, `set_scatter_rule` (`book/agents/level-terrain.md`).
- **Tests:** `regia_scene::format::tests` (v11 → v12, validation), `crates/regia_terrain/tests/level_terrain.rs` (an old
  level migrates and loads the same terrain by digest; a named map; error codes; the plugin), `regia_terrain::grass_density::tests`,
  `regia_editor::terrain_panel::tests` (heightmap round trip through PNG and RAW both endians; density determinism and undo;
  the viewport drag; the scatter panel's headless edit and canonical save; the level terrain load), `regia_agent::terrain_level::tests`,
  `regia_cli` upgrade-project (v11 level to v12; the density version probe), the fuzz targets `scene.terrain` and
  `terrain.grass_density`.

## 15. As built: New terrain (ADR-7727)

The editor creates a terrain: Terrain panel ▸ **New terrain…**, Content ▸ New ▸ **Terrain…** and the editor method
`editor.terrain_create` (`regia_editor::terrain_create`). Sizes `2^n + 1` from 129 to 4097 samples a side, cell sizes
0.25–4 m, a height range, layers (grass, rock and dirt with starter content, else `ground`), or a 16-bit PNG/RAW to start
from (Import as new keeps its samples). The files follow `docs/formats/terrain.md` § 9 in `assets/<folder>/<name>/`; the
cook runs as the cancellable job `terrain_create:<n>` from a staging folder, so a cancel leaves nothing; the level's
`LevelSettings::terrain` then names it as one undo step (undo keeps the files) and the editor builds it. Tests:
`regia_editor::terrain_create::tests` (a 129² create loads through the runtime loader, sculpts and undoes; a cancel at each
check leaves no output; the agent and the dialog write the same bytes; the refusal codes; import as new keeps the
samples), `crates/regia_editor/tests/terrain_create.rs` (the dispatcher, `terrain.level_terrain`, an async job).

## 15. Non-destructive edit layers (ADR-7825, P-236)

- **Model.** A terrain may carry a stack of named edit layers over its base heights (`regia_terrain::edit_layers`). Blends:
  add (`opacity × delta`) and set (toward the layer's height by `coverage × opacity`). The terrain is the base folded through
  every enabled layer, bottom first; consecutive add layers are summed in `f64` in layer-id order, so their order is irrelevant;
  a set layer's position matters. Up to 32 layers; a layer can be hidden, locked, faded and reordered.
- **Strokes.** Every height stroke (editor tool, `terrain.stroke`, height edits drained from the stroke log) writes the active
  layer or the base: it lands on the map as before, then its change is moved into the layer and its samples are rewritten from
  the fold. Undo restores map and layer bit for bit. A locked, hidden or fully transparent target refuses the stroke.
- **Recompute.** Show/hide, opacity, reorder and delete recompute only the changed layer's bounds; the stack counts recomputed
  samples. Flatten into base bakes the enabled layers into the base without changing a bit of the map.
- **Files.** `<map>.terrain.editlayers` v2 beside the level (`docs/formats/terrain-editlayers.md`); v1 loads through the migrator
  with the same height bits, no weights and no procgen target. The cooked heightfield holds the flattened result and does not
  change format. A file whose height fold no longer matches the cooked map is refused as stale.
- **Weights.** Each sample's material weights are the base plus every enabled layer's opacity-scaled signed delta. Negative
  channels clamp to 0, then the channels are divided by their sum. A sum of 0 is channel 0 at weight 1 (ADR-8381).
- **Procgen.** A layer may name a procgen graph and output. Publish writes that layer only; cleanup removes values from that
  layer only. A brush on an owned layer is refused until the target is detached. Detach is undoable.
- **Agents.** `terrain.edit_layers`, `terrain.edit_layer_create`, `terrain.edit_layer_set`, `terrain.edit_layer_delete`,
  `terrain.edit_layer_reorder`, `terrain.edit_layer_flatten`, `terrain.edit_layer_weights`,
  `terrain.edit_layer_paint_weights`, `terrain.edit_layer_procgen`; `terrain.stroke { edit_layer }`
  (`book/agents/terrain-editing.md`).
- **Tests.** `regia_terrain::edit_layers::tests` (add layers add up, toggle exactness, reorder for add and set, bit-exact undo,
  regional recompute, cooked map equals a hand-flattened map, flatten, refusals, the sidecar round trip and its refusals,
  `weight_layers_renormalize_to_one`, `brush_on_owned_layer_is_refused_until_detached`,
  `a_v1_file_migrates_with_identical_heights`, `weights_and_procgen_target_save_reload_and_undo`),
  `regia_procgen` `a_procgen_edit_lands_in_its_layer`,
  `regia_editor::terrain_layers::tests` (tool strokes into the active layer with undo/redo, panel toggles as undo steps, the
  keyboard path, the sidecar beside the level), `regia_agent::terrain_edit_layers::tests`, the fuzz target
  `terrain.edit_layers`.

### Unlayered writer preservation (ADR-8202)

Runtime height bands and procedural publications update the base of an existing edit stack.
The stack retains the last composed heights in memory, detects direct map changes before a
regional recompute, and absorbs their displacement into the base. Stack operations reconcile
the map before taking undo snapshots; editor save reconciles before writing the v2 sidecar.
Undoing a prior layer operation preserves later unlayered base edits. Named-layer strokes
and their undo update the composed-height bookkeeping so they are not counted as base edits.
A Set layer can cover the base while enabled. ADR-8381 accepts the weight rule and the persisted
procgen target that ADR-8202 deferred, as one v1 → v2 sidecar bump.

### Material publication and viewport weight strokes (ADR-11252, P-236)

Authored edit-layer weight samples publish their existing normalized fold to `TerrainPaint`,
quantized to eight-bit channels. The previous and current sparse sample keys participate when
restoring undo snapshots, deleting or flattening layers, so removed deltas return to the base
mix. Samples outside those keys are unchanged. Material changes mark the existing paint dirty
rectangle and unsaved flag; the editor writes the flattened result in terrain-weights v1 beside
the terrain-editlayers v2 sidecar. Neither frozen shape changes.

The viewport weight brush still samples and previews through its existing brush thread. On
completion, its channel displacement becomes a signed delta in the active edit layer, divided
by that layer's opacity. The authored before/after channel vectors travel with the stroke's undo
record. Restore the authored values and republish the fold after undo or redo. Height and weight
strokes share the active layer's hidden, transparent, locked and procgen-ownership refusals.

Before first authoring a world-backed material sample, capture its existing visible
procedural/painted mix in the existing v2 base-weight data. Runtime capture bookkeeping follows
older undo snapshots, and material stroke records retain that base for redo across creation.
This preserves the original appearance under hide and undo without capturing the whole grid.
The missing-base channel-0 rule remains unchanged for uncaptured pure stacks and older files.

The viewport and `terrain.stroke` use `prepare_weight_stroke` for a material stroke's active
layer validation and painted-map initialization/extension. This supports fresh edit-layer
terrains without requiring a weights file. Terrains without edit layers retain their existing
low-level painted-map requirements. No agent method, parameter or error code is added.

The Layers panel's **Paint weight** action activates the material brush with its current
channel and selects that terrain. It does not author a sample or create an undo step until
the user strokes the viewport. The action is disabled when the active edit layer refuses
painting; the coordinate-based agent weight operation remains an explicit point edit.

Normal-draw bridge (ADR-11347): the editor uploads TerrainPaint when constructing its
shared GPU draw, includes painted-map changes and edit generations in the draw revision,
and retains authored maps in independent capture snapshots. Both band-color and photoreal
shading blend normalized procedural weights with authored coverage before material
shading, including outside a painted channel's procedural band. The existing cooked
splat-pack API keeps its band-multiplier semantics. A blank authored sample leaves the
procedural appearance intact. Samples align with heightfield endpoints; no content or
binding layout changes. The process regression covers material visibility, zero opacity,
restored opacity and saved-weight reload with the sculpt tool inactive. Final acceptance
results are recorded in progress and the work report.

## 16. Whole-terrain erosion with maps (ADR-16079)

`regia_terrain::erode_terrain` erodes a full terrain or a region of it and returns the new heights
with seven by-product maps. The CPU result is the contract: a compute version must match it within a
tolerance that its own ADR records.

- **Water.** The pipe-model grid of ADR-15404 (`erosion_maps`), one step at a time. Rain follows a
  pattern (`uniform`, `patches`, `highland`) whose weights average 1, so a pattern moves the rain
  without changing its amount. An optional still water level takes water and sediment in. A terrain
  run uses three terms that `grid_erode` does not: the capacity takes the bed slope along the water's
  direction, so water that runs uphill out of a hollow lays sediment down; it is scaled by
  `min(depth / channel_depth_m, 1)`, so cutting gathers in channels; and `flow` sums the volume that
  ran through a sample, so a still pool does not count as flow.
- **Settling.** A pair of neighbors (eight directions, diagonal steps longer by √2) whose drop is
  above `distance · tan(talus angle)` moves half of the excess from the higher to the lower sample.
  The sweep runs over eight groups of disjoint pairs in a fixed order, so each group can run on
  several threads with the same result. A sweep also runs after every `settle_every` water steps.
  Settling stops when every pair is within `settle_tolerance_m` or at `settle_sweeps`; the result
  says which (`settled`, `max_excess_m`).
- **Materials.** One talus angle, or one per material index. The editor takes the strongest terrain
  layer of each sample. A pair uses the angle of its higher sample, the ground that would slide.
- **Maps.** `flow`, `wetness`, `deposit`, `wear`, `talus`, `slope_failure`, `loose`
  (`TerrainErosionMap`). The ids are stable. `deposit - wear + talus - slope_failure` is the height
  change of every sample. `loose` is that sum, never below 0. `wetness` has the absolute range 0 to 1;
  the others are scaled by their largest value when saved. Masks use the existing 16-bit grayscale
  raster; nothing about the format changes.
- **Wetness.** The share of water a sample held late in the run, compared with the depth that the
  same rain and evaporation give a flat cell, eased from twice to four times that depth. Ground
  under the water level is 1. Wetness then spreads outward, losing `distance / wet_reach_m` along
  the ground and `climb / wet_rise_m` upward.
- **Regions.** `ErosionWindow` holds the rectangle that changes and the padded window that is
  simulated. The change eases in from each side of the rectangle that meets unchanged ground and is
  scaled by an optional mask.
- **Determinism.** `f64` heights, per-row random streams, deterministic trigonometry. Output bytes do not
  depend on the thread count; a hash test pins them.
- **Editor.** Job `terrain_erosion:<n>` (one at a time) on copies of the heights, mask and layers.
  The end is one undo step of heights and maps, through the active edit layer. A job whose ground
  changed under it applies nothing. The maps are session state until they are saved.
- **Agents.** `editor.terrain_erode`, `editor.terrain_erosion_status`, `editor.terrain_erosion_maps`,
  `editor.terrain_erosion_save`; guide page `book/agents/terrain-erosion-maps.md`.
- **Memory.** Estimated at 72 bytes per simulated sample, refused above 4 GiB in the editor.
- **Tests.** `regia_terrain` `tests/terrain_erosion.rs` (talus limit, mass conservation, sediment
  budget, depth limit, map ranges and the height identity, region and mask, cancel, fixed output bytes),
  `regia_editor` `tests/terrain_erosion_job.rs` (undo of heights and maps, cancel, an edit during the
  run, region and mask, saved masks read back, refusals, edit layers).

## 17. Spline cut-and-fill corridors (ADR-16089)

Roads, rail beds, canals, levees and ramps carved into or built above a terrain along a spline
with real cut banks, fill embankments, catch points, non-destructive edit-layer output, mask
rasters and earthwork volume tables. Module `regia_terrain::corridor`. Existing frozen
`.road.ron` v1 (`regia_procgen::road`) is unchanged.

### 16.1 Cross-section profile (`<name>.corridor.ron` v1)

Format name `corridor`, `CORRIDOR_FORMAT_VERSION = 1` (`docs/formats/corridor-ron.md`).
All geometric dimensions are stored in `f64` meters or percent and validated before use:

- `bed_half_width_left_m`, `bed_half_width_right_m`: half-widths of the bed on the left (`o < 0`)
  and right (`o > 0`) of the centerline (`>= 0`, `<= 1000`, at least one `> 0` or total `>= 0`).
- `cross_fall_pct`: outward crown slope in percent (`-50..=50`, default `2.0`). Positive drops
  away from the centerline (`-c · |o|` where `c = cross_fall_pct / 100`); negative forms a
  trough.
- `superelevation`: optional `Superelevation { factor_m, max_pct }` (`factor_m >= 0`, `max_pct` in
  `0..=50`). From signed horizontal curvature `kappa` (positive turning right), the banking
  slope is `e = clamp(kappa · factor_m, -max_pct / 100, max_pct / 100)`. Transition from crown
  uses `t = min(1, |e| / max(|c|, 1e-9))` when `c != 0` else `1`, giving bed height relative to
  centerline `y_bed(o) = (1 - t) · (-c · |o|) + t · (-e · o)`: a right turn raises the left
  (outside) edge and lowers the right (inside) edge.
- `ditch`: optional `CorridorDitch { width_m, depth_m }` (`width_m > 0`, `depth_m >= 0`). Placed
  immediately outside each bed edge over `u in (0, width_m]`: linear foreslope over
  `[0, width_m / 2]` from the bed edge height down by `depth_m`, then flat invert over
  `[width_m / 2, width_m]` at `y_edge - depth_m`. The section half-width on each side is
  `W_sec = bed_half_width + ditch.width_m` (or `bed_half_width` when `ditch` is `None`).
- `cut_slope_hv`, `fill_slope_hv`: separate horizontal-to-vertical bank slope ratios `H:V`
  (`0.05..=20.0`, defaults `1.5` and `2.0`).
- `max_cut_m`, `max_fill_m`: maximum allowed cut below ground and fill above ground (`> 0`,
  `<= 1000`, defaults `30.0`).
- `cut_bench`: optional `CutBench { interval_m, width_m }` (`interval_m > 0`, `width_m > 0`).
  Every `interval_m` of cut rise above the section edge inserts a flat horizontal bench of
  `width_m`. For horizontal distance `d >= 0` past the section edge with pitch
  `P = interval_m · cut_slope_hv + width_m`, `k = floor(d / P)`, `r = d - k · P`:
  `h_cut(d) = k · interval_m + min(r / cut_slope_hv, interval_m)`. Without a bench,
  `h_cut(d) = d / cut_slope_hv`.
- `catch_rounding_m`: optional parabolic catch-point rounding width (`0..=50`, default `0.0`).

### 16.2 Horizontal alignment and vertical profile

- **Horizontal alignment:** reuses `regia_scene::spline::Spline` (`TangentMode::Auto` is
  centripetal Catmull-Rom after Yuksel, Schaefer and Keyser 2011). The spline is transformed into
  world space and projected onto XZ (`y = 0`) for true horizontal stationing `s in [0, L]` at
  fixed sample spacing `sample_spacing_m` (default `1.0` m, `f64`). At each station `i`: XZ
  position `c_i`, unit tangent `t_i`, unit right normal `r_i = (-t_i.z, t_i.x)`, and signed
  horizontal curvature `kappa_i` from centered finite differences of unit tangents.
- **Vertical profile (`VerticalProfile`):**
  - `mode`: `FollowGround` (samples terrain bilinear height along the centerline plus
    `elevation_offset_m`, optional symmetric moving-average `smooth_window_m`) or `SplineY` (uses
    the world spline's own Y elevation plus `elevation_offset_m`).
  - `max_grade_pct`: maximum longitudinal grade (`0.1..=100.0`, default `8.0`, `g_max = max_grade_pct / 100`).
    Enforced by the exact `O(N)` McShane-Whitney Lipschitz envelope midpoint:
    lower envelope `L[i] = min(z[i], L[i±1] + g_max · ds)`, upper envelope
    `U[i] = max(z[i], U[i±1] - g_max · ds)`, `z*(s) = 0.5 · (L(s) + U(s))`. Any profile already
    within `max_grade_pct` (flat or constant-grade planes) is preserved bit for bit.
  - Parabolic vertical curves (`vertical_curve_k_m`, default `15.0` m per 1% grade change; `0.0`
    disables): Ramer-Douglas-Peucker simplification (`vpi_tolerance_m`, default `0.05` m) extracts
    grade-break VPIs (every chord preserves `|G| <= g_max`), and each interior VPI with algebraic
    grade difference `A = |G_2 - G_1| · 100` receives a symmetric parabolic curve of length
    `L_k = K · A` (clamped so adjacent curves never overlap):
    `z(x) = z_PVC + G_1 · x + ((G_2 - G_1) / (2 · L_k)) · x^2` for `x in [0, L_k]`.
- **Station/offset lookup:** per grid cell `(col, row)` at world XZ `(x, z)` in `f64`, find the
  nearest point on the sampled horizontal centerline polyline (ties broken by smallest segment
  index). For open splines, cells strictly past the start (`(p - p_0) · t_0 < -1e-9`) or end
  (`(p - p_N) · t_N > 1e-9`) are outside the footprint. Signed offset is `o = (p - q) · r` (using
  the signed magnitude at interior convex bends so the bank wraps cleanly).

### 16.3 Catch-point rule, clamping, edit layer and masks

- At each station `i` and each side (left/right), the section edge `(W_sec, y_hinge)` is compared
  against terrain height `g(0)` at the edge:
  - `g(0) > y_hinge` (cut): march outward along the cross-section ray in `f64` steps of
    `0.5 · min(dx, dz)` until `y_hinge + h_cut(d) >= g(d)`, then refine the first crossing by 32
    bisection iterations to obtain `d_catch`.
  - `g(0) < y_hinge` (fill): march outward until `y_hinge - d / fill_slope_hv <= g(d)` and bisect
    to obtain `d_catch`.
  - `g(0) == y_hinge`: `d_catch = 0`.
  - Interpolated catch distance along each segment determines the footprint boundary and the
    left/right catch-line polylines for preview.
- Per cell inside the footprint:
  - If `|o| <= W_sec`: `y_design` is the bed/ditch section height.
  - Else (`d = |o| - W_sec > 0`): if `d > d_catch + h_r` (where `h_r = min(0.5 · catch_rounding_m, d_catch)`),
    the cell is outside the footprint and left unchanged bit for bit. Inside `d <= d_catch - h_r`,
    `y_design` is the cut or fill slope line (leaving ground unchanged if already daylighted
    locally). In the catch-rounding band `[d_catch - h_r, d_catch + h_r]` (`h_r > 0`), a parabolic
    fillet `delta_round(t) = delta_0 · (1 - t)^2` (`t = (d - (d_catch - h_r)) / (2 · h_r)`)
    blends `C^1`-smoothly from the slope line to the natural ground.
  - Clamp `delta = y_design - y_ground` to `[-max_cut_m, +max_fill_m]`. Any clamped cell records
    its station, clamp kind (`Cut` / `Fill`) and excess depth in `clamped_stations`.
- **Apply:** writes only modified cells into a new (or named) `EditLayerBlend::Add` layer on
  `TerrainEditLayers`, recomputes the dirty rectangle into `Terrain::map`, refreshes
  `Terrain::minmax` and `TerrainEdits`, and pushes one `EditLayerLogEntry::Stack` so the apply is
  non-destructive and undoable in a single step. Cells outside the footprint are untouched bit for
  bit.
- **Mask rasters (`CorridorMasks`):** three `width × height` row-major `u8` (`0..=255`) rasters
  aligned 1:1 with the heightfield: `cut_mask` (lowered cells), `fill_mask` (raised cells) and
  `bank_mask` (cut/fill slope cells outside the bed). Convertible directly to `DensityMap` (scatter)
  and `RegionMask`, optionally written as 8-bit grayscale PNGs, stored in `TerrainCorridorMasks`
  on the terrain entity, and optionally painted to a material channel in the edit layer's weights.

### 16.4 Earthwork volumes and discretization bound

- **Cell-sum volume:** `V_cut_cell = sum_{delta < 0} (-delta) · A_cell`,
  `V_fill_cell = sum_{delta > 0} (+delta) · A_cell` in `f64` in strict row-major order, with
  boundary sample weights (`0.5` on map edges, `0.25` on corners; `1.0` for all interior cells).
- **Average-end-area (AEA) table & mass-haul ordinate:** at each station `s_i`, integrate
  `A_cut(s_i)` and `A_fill(s_i)` laterally across `[-W_left, +W_right]` using exact breakpoints
  (bed edges, ditch edges, catch points, rounding limits) and sub-cell trapezoidal steps. Between
  consecutive stations `s_{i-1}, s_i` with `ds = s_i - s_{i-1}`:
  `dV_cut = 0.5 · (A_cut(s_{i-1}) + A_cut(s_i)) · ds`,
  `dV_fill = 0.5 · (A_fill(s_{i-1}) + A_fill(s_i)) · ds`,
  `mass_haul_ordinate[i] = cumulative_cut[i] - cumulative_fill[i]`.
- **Derived discretization bound:** for cell diagonal `h = sqrt(dx^2 + dz^2)`, end areas `A_0, A_N`
  (zero for closed splines), footprint boundary cells `B` (4-neighbor outside footprint), lateral
  slope kink factor `M_slope = max(1 / cut_slope_hv, 1 / fill_slope_hv) + 1`, and curvature terms:
  `bound = h · (A_0 + A_N) + 0.5 · A_cell · sum_{p in B} |delta(p)| + 0.5 · sum_i |kappa_i| · W_i · (A_cut_i + A_fill_i) · ds_i + 0.25 · h^2 · L · M_slope`.
  `|V_cut_cell - V_cut_aea| <= bound` and `|V_fill_cell - V_fill_aea| <= bound`.

### 16.5 Agent protocol and editor UI

- **Agent methods** (`regia_agent::terrain_corridor`, guide page `book/agents/terrain-corridor.md`,
  error codes `corridor_*`): `terrain.corridor_preview` (read), `terrain.corridor_apply` (edit),
  `terrain.corridor_volumes` (read). Two-segment `<area>.<name>` names follow the protocol
  invariant (ADR-16089).
- **Editor:** Corridor section in the Terrain panel (`regia_editor::terrain_corridor`): pick spline
  entity, pick/load `.corridor.ron` profile (or edit fields inline), toggle viewport preview of
  footprint and left/right catch lines, apply as one undoable edit layer, inspect the station
  earthwork volume and mass-haul table.
- **Determinism:** pure `f64` math in fixed order, no `HashMap`, no parallel reduction variance.
  `CorridorResult::determinism_hash` computes a BLAKE3 digest over modified heights, masks,
  volumes and clamped stations.

### 16.6 Road-linked corridors (ADR-16096)

Frozen `.road.ron` v1 (`regia_procgen::road::RoadProfile`, spec 64 § 7.1) and `RoadOf` v1 are not
modified. Linking happens strictly from the corridor side via an optional `source_road` field on
`<name>.corridor.ron` v1 (`CorridorRoadSource`, `docs/formats/corridor-ron.md`) and road-reference
parameters on the agent and editor entry points:

- **Source selector (`CorridorRoadSource`):**
  - `road_asset`: project-relative path to a `.road.ron` v1 file (must be non-empty, relative, and
    confined to the project root). A missing or unreadable road asset is reported as a structured
    error (`corridor_road_not_found` / `corridor_road_parse_error`), never a panic.
  - `road_name`: optional entity `Name` filter (`None` matches every scene entity carrying both
    `Spline` and `RoadOf` whose `profile == road_asset`).
  - `station_range_m`: optional `[start_m, end_m]` horizontal station slice along each matched road
    spline (`0 <= start_m < end_m <= 1_000_000`). `None` grades the full road length.
  - `extra_width_m`: additional width added to each bed half-width beyond the road's carriageway
    and shoulders (`0..=500`, default `0.0`).
  - `sync_cross_section`: when `true` (default), derives `bed_half_width_left_m = width_m / 2 +
    shoulders_m.0 + extra_width_m`, `bed_half_width_right_m = width_m / 2 + shoulders_m.1 +
    extra_width_m`, and `cross_fall_pct = cross_slope_pct` from the loaded `.road.ron` asset.
- **Re-derivation on road edit:** the road resolver computes a deterministic BLAKE3
  `road_revision_hash` over every matched road entity's id, `Spline` control points/tangents/closed
  flag, world transform bits, `.road.ron` file bytes, and active `CorridorProfile`. Editing any
  linked road spline or `.road.ron` asset changes the revision hash and deterministically re-derives
  the corridor footprint, heights, masks and `determinism_hash`. The editor's Corridor panel polls
  this revision hash to keep live preview synchronized automatically when `live_road_sync` is
  enabled.
- **Agent parameters:** `terrain.corridor_preview`, `terrain.corridor_apply`, and
  `terrain.corridor_volumes` accept `road_asset`, `road_entity`, `road_entities`, `road_name`,
  `station_range_m`, and `include_connected_roads` (in addition to `profile.source_road`, which
  resolves automatically when neither `spline_entity` nor `points` is passed).

### 16.7 Multi-road junction blending rule and height-step bound (ADR-16096)

When two or more linked roads meet (crossing, T-junction, Y-fork, or multi-arm cluster), evaluating
branches independently and adding deltas or hard-switching by priority would double-carve overlaps
or leave vertical steps at bed edges and T-ends. Multi-branch evaluation
(`evaluate_corridor_network`) blends overlapping cut-and-fill surfaces deterministically in `f64`
through three stages:

1. **Detection & clustering (XZ):** find all segment crossings between ordered branch pairs
   `a < b` and all open-end T-junction meets where an endpoint of branch `a` lies within
   `W_sec(b) + margin(a) + 0.5 m` of branch `b` (or within `W_sec(a) + W_sec(b) + max(margin) +
   0.5 m` of another open endpoint). For T-ends with a non-zero gap to the met centerline, extend a
   straight connector to the meet point on branch `b` so the centerline joins without an open
   notch. Cluster meets whose junction zones overlap by deterministic union-find into clusters
   `J = 0, 1, ...` with center `c_J` (arithmetic mean of meet XZ points).
2. **Junction elevation table & cross-section wash-out:** for each cluster `J` with participating
   branches `B_J`:
   - Common elevation `y_J` is the section-width-weighted average of participating branches'
     pre-junction vertical elevations at their meet stations `s_{J,b}`:
     `y_J = sum_{b in B_J} W_b · y_b^{(0)}(s_{J,b}) / sum_{b in B_J} W_b`
     where `W_b = W_sec_left(b) + W_sec_right(b)`.
   - Branch `b`'s junction core half-length along its centerline covers the oblique overlap
     parallelogram plus its junction margin:
     `R_core(J, b) = max_{b' != b} ((W_sec(b') + W_sec(b) · |cos theta|) / max(|sin theta|, 0.25)) + margin(b) + max_{m in J} ||c_m - c_J||`.
   - Longitudinal transition length
     `L_trans(J, b) = max(2 · R_core(J, b), |y_J - y_b^{(0)}(s_{J,b})| / g_max(b), 4 · h_cell)`.
   - Define the `C^2` quintic Hermite core weight `beta(s) = 1` for `|s - s_{J,b}| <= R_core`,
     `beta(s) = 1 - u^3 · (10 - 15u + 6u^2)` for `u = (|s - s_{J,b}| - R_core) / L_trans in (0, 1)`,
     and `0` outside. Blend `y_b(s) = (1 - beta) · y_b^{(0)}(s) + beta · y_J`, and scale
     `cross_fall_pct`, `superelevation`, and `ditch.depth_m` by `alpha(s) = 1 - beta(s)` so crown,
     banking, and ditches wash out smoothly to a level, ditch-free intersection table at `y_J`
     across every overlapping bed.
3. **Per-cell partition-of-unity surface composition:** at each heightfield cell `p`:
   - If only one branch covers `p`, use its exact delta and masks (bit-identical to single-corridor
     evaluation).
   - If two or more branches cover `p`:
     - **Bed-priority zone:** for any branch with `|o_b| < W_sec(b)`, define
       `B_b = S(|o_b| / W_sec(b))` where `S(t) = 1 - t^2 · (3 - 2t)` (`1` at centerline, `C^1`-smoothly
       `0` at the section edge). Whenever `sum_b B_b > 0`, combine deltas with normalized weights
       `w_b = B_b / sum_k B_k` (so a crossing road's bank never bumps or dips an active road's bed,
       while overlapping beds at the junction table share `y_J` with zero step across bed edges).
     - **Shared bank zone:** when no branch has `B_b > 0` (`|o_b| >= W_sec(b)` for all covering
       branches), compose banks by exact cut/fill envelope: `delta = min(0, min_b delta_b) +
       max(0, max_b delta_b)` (lower envelope for overlapping cuts, upper envelope for overlapping
       fills, continuous zero-crossing where cut and fill banks meet). Because `min` and `max`
       preserve the Lipschitz slope constant `max_b(slope_b)` and vanish cleanly at every outer
       daylight catch point (`delta_b -> 0`), overlapping banks match each bed edge without
       steepening or steps.
- **Stated junction step tolerance:** for every detected junction `J`, `CorridorJunction` records
  `max_bed_step_m` (max height difference between 4-adjacent roadbed cells inside `R_core`) and
  `max_excess_step_m` (max excess height jump above the natural grid design slope
  `max(g_max, 1/cut_slope_hv, 1/fill_slope_hv, ditch_foreslope, bed_cross_slope) · h_grid` across
  all 4-adjacent footprint cells within the junction blend zone). Under this rule,
  `max_bed_step_m <= 0.02 m` inside the level junction core and `max_excess_step_m <= 0.05 m`
  across the full junction transition and overlapping cut-and-fill banks.

## 18. Body imprints in loose ground (ADR-16982)

A dynamic body that presses or slides on loose ground edits the runtime height grid through
`TerrainDeformation` (ADR-16495). The edit keeps the sum of sample heights in integer millimeters.

- **Input.** One `ImprintContact` per body and fixed step: footprint (box or disc, center, half sizes,
  axis), load in newtons, slip velocity. `regia_framework::terrain_imprint` builds them from physics
  contact forces for bodies with `TerrainImprinter`.
- **No edit** while `load / footprint area <= firmness_pa` of the material under the footprint center.
- **Depth.** `max_depth_m * (p - firmness_pa) / p` below the unpressed surface (a least-squares plane of
  the footprint samples without earlier imprint changes), reached at `sink_rate_m_per_s`.
- **Operation.** `DeformOp::Imprint`: cut the footprint to the floor plane, lay the cut in a ring of
  `rim_width_m`, leaned ahead of a sliding body (`rim_share`, `slip_full_speed_m_per_s`). Largest-remainder
  integer distribution; a limited rim sample passes its share on; the remainder returns under the
  footprint. Sum of heights before = sum after, for every operation and every step.
- **Settle.** The changed samples wake a window that the integer slump (ADR-16530) relaxes on the CPU in
  `FixedUpdate` until no sample moves; the window then sleeps.
- **Consumers.** Draw: every step through a linked draw, otherwise with each published window. Collision
  and navigation: once per settled window and every `publish_awake_steps` steps while a window stays awake.
- **Determinism.** Contacts are handled in ascending body id; one journal entry per step; no float
  transcendental in the edit path; replaying the journal reproduces the heights without the contacts.
- **Settings.** `ImprintSettings`, off by default; per-material `firmness_pa`, `rim_share`,
  `max_depth_m`. No field is added to `.terrain.layers.ron`.
- **Agent surface.** `terrain.imprint_config`, `terrain.imprint_state`; `terrain.deform_state` lists
  imprint operations. Error `imprint_config_out_of_range`.
- **Acceptance** (`crates/regia_terrain/tests/imprint.rs`): `press_conserves_volume`,
  `drag_makes_a_furrow_with_berms`, `sinking_stops`, `light_body_leaves_no_mark`,
  `tile_border_keeps_volume`, `replay_gives_the_same_heights`, `undo_restores_exactly`,
  `imprint_off_is_bit_identical`, `feet_wheels_and_props_dent_the_sand_height`,
  `walking_crowd_stays_in_the_step_budget`. Budget: 32 bodies dragging at once under 0.5 ms of CPU per fixed step
  (`cargo run --release -p regia_terrain --example imprint_cost`).
- **Out of scope.** Particles and dust, footprint decals, fluids and mud flow, voxel terrain, wheel-soil
  traction.
