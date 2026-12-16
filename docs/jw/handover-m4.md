# JW-M4 Engine Handover Note — Product Viewer Track

Status: **READY (engine side)** for integration with a downstream jewelry app on stand-in kits and published contract fixtures. Data-dependent validation (real kits for the 16 pilot pieces, fancy-cut sparkle against real photography, gem and metal color calibration, and physical-device mobile browser runs) remains open and is itemized in [§ 4](#4-known-issues-and-data-blocked-work).

Spec: [`docs/specs/42-product-viewer.md`](../specs/42-product-viewer.md). Contract reference: [`docs/formats/jewelry-contracts.md`](../formats/jewelry-contracts.md). Agent guides: [`book/agents/configurator-contracts.md`](../../book/agents/configurator-contracts.md), [`book/agents/configurator.md`](../../book/agents/configurator.md), [`book/agents/viewer-pack.md`](../../book/agents/viewer-pack.md), [`book/agents/viewer-view.md`](../../book/agents/viewer-view.md), [`book/agents/viewer-renderer.md`](../../book/agents/viewer-renderer.md), [`book/agents/product-looks.md`](../../book/agents/product-looks.md), [`book/agents/web-player.md`](../../book/agents/web-player.md), [`book/agents/product-viewer.md`](../../book/agents/product-viewer.md), and [`book/agents/capture-hooks.md`](../../book/agents/capture-hooks.md).

## Scope delivered on the engine side

All six product viewer deliverables (JW-L1 through JW-L6), scripted capture hooks (JW-L7), the v0.9 remaining viewer items (ADR-11567), and the startup overlay plus offline PWA deployment (ADR-11224, ADR-12321) are built in the workspace:

- **`regia_configurator`**: JSON Schema 2020-12 contract validator, RFC 8785 canonical hashing, option-graph 1.2.0 `resolve()`, `Configurator` state/refusal runtime, and `jewelry.build/1` writer. No file system or thread dependencies in the core; compiles on desktop, Android, and `wasm32-unknown-unknown`.
- **`regia_viewer`**: lean forward renderer constrained to `wgpu::Limits::downlevel_webgl2_defaults()` on every backend (uniform buffers and textures only, 16 KiB material uniform buffer cap, zero pipeline creations after open), baked `.renv` studio environment loader/baker, and headless RGBA8 still capture.
- **`regia_looks`**: cheap data-driven material shaders (`Metal`, `Anodized`, `Gem`, `Cabochon`, `Opal`, `Frosted`), `Brilliant` and `Step` virtual gem pavilions, sandblast grain, offline anodize LUT baker, and generic stand-in cuts/library.
- **`regia_viewer_view`**: platform-free damped drag/pinch/pan/zoom/fling controller clamped to the recipe's `view_range` (including pan restricted to `zoom > 1.0` and `rock` spring-back on release).
- **`regia_viewer_pack`**: `regia.viewer_package/1` v2 static folder cook and verifier, `mesh.rvm` v2 quantized mesh binary with sparse morph targets, pure-Rust RFC 7932 Brotli `.br` siblings, cost-field stripping, sub-cap size reporting, v1-to-v2 migration, and `--pwa` offline shell deployment.
- **`regia_web`**: `wasm32-unknown-unknown` `wasm-bindgen` player (`RegiaViewer`) supporting WebGPU with WebGL2 fallback, lazy `requestAnimationFrame` loop (zero draws while idle), startup failure overlay, and deterministic capture (`setDeterministic`, `step`, `frameHash`).
- **`samples/product_viewer`**: native desktop and Android app hosting `regia_web::Player` with an `egui` option panel, touch drag/pinch/double-tap, Vulkan pipeline cache on disk, GLES fallback, `adb push` and pinned LAN `https://` package loading, and optional dev-only `viewer_app.*` agent methods.
- **`regia_cli` & `regia_agent`**: `regia viewer pack|verify|standin`, `regia render --job` (`.render_job.ron` v4 `product` block), `regia package --platform android`, `regia upgrade-project`, and the `configurator.*`, `viewer.*`, and `looks.*` agent methods.

---

## 1. Part kit requirements for the viewer (`jewelry.part_kit/1`)

A part kit is an open-kit folder (`kit.json`, `.glb` geometry files, optional `sockets.json`, and `SHA256SUMS`) produced outside Regia and consumed by `regia_configurator` and `regia viewer pack`. Full schema: [`docs/formats/jewelry-part-kit.schema.json`](../formats/jewelry-part-kit.schema.json) (mirrored byte-identically in `crates/regia_configurator/assets/jewelry-part-kit.schema.json`) and [`docs/formats/jewelry-part-kit.md`](../formats/jewelry-part-kit.md).

### 1.1 Contract version, encoding, and units

| Property | Requirement |
|---|---|
| `schema` | Exact constant `"jewelry.part_kit/1"` (major version `1`; registry name `jewelry-part-kit`) |
| Encoding | UTF-8 JSON, sorted keys, LF line endings; `additionalProperties: false` on every object (unknown fields are refused with `contract_unknown_field`) |
| `units` | Exact constant `"mm"` — all lengths, coordinates, offsets, bounding boxes, edge radii, and parameters are in millimeters |
| Angles & rotations | Angles in degrees; quaternions as unit-length `[x, y, z, w]`; `front_axis` and facet normals as unit-length 3-vectors |
| Gem-local frame | Origin at the girdle center, `+z` toward the table, `+y` along the length (for example, the point of a marquise or pear), `+x` across the width, in millimeters |
| File & facet caps | File size <= 64 MiB; up to 1,024 `parts`, 1,024 `gem_cuts`, 4,096 `files`, 512 facets per cut, and 32,768 total facet planes across the kit |
| House isolation | `house` is either a supplier slug (`^[a-z0-9][a-z0-9-]{0,39}$`) or `"shared"` for generic parts/cuts. A product can only combine its own `house` with `"shared"` |

### 1.2 Required fields in `kit.json`

**Top-level required fields:**

- `schema`: `"jewelry.part_kit/1"`
- `kit_id`: `^[a-z0-9][a-z0-9_.-]{0,63}$` (matches the kit folder name)
- `kit_version`: integer `>= 1`
- `regia_min_version`: semantic version string `x.y.z`
- `house`: supplier slug or `"shared"`
- `units`: `"mm"`
- `parts`: array of part records (0..=1,024)
- `gem_cuts`: array of gem cut records (0..=1,024)
- `files`: array of `{ "path": "<relative/path>", "sha256": "sha256:<64 lowercase hex>" }` (0..=4,096). Every `parts[].glb` and `gem_cuts[].mesh_ref.glb` must appear in `files[]`; paths must be `/`-separated with no leading `/`, no leading `.`, and no `..`.

**Required fields per `parts[]` entry:**

| Field | Type / allowed values |
|---|---|
| `part_id` | Unique string (`^[a-z0-9][a-z0-9_.-]{0,63}$`) |
| `kind` | One of: `post`, `threadless_pin`, `end_base`, `setting`, `prong_head`, `bezel`, `chain`, `link`, `hoop`, `clicker`, `bead`, `clasp`, `jump_ring`, `bail`, `relief`, `tube`, `mesh_part` |
| `params` | Array (0..=32) of `{ name, unit: "mm", min, max, step, default, realized_by, variants?, target? }`. `realized_by` is `variant_mesh`, `morph`, or `bone_scale`. `variant_mesh` requires `variants: [{ value, node }]` within `[min, max]`; `morph` and `bone_scale` require non-null `target` (morph target name in GLB `extras.targetNames`, or axis/uniform scale target `x`/`y`/`z`/`xy`/`xz`/`yz`/`uniform`) |
| `glb` | Relative path listed in `files[]` |
| `node` | glTF node name inside `glb` (1..=200 chars) |
| `sockets` | Array (0..=256) of `{ socket_id, kind, transform: { translation_mm: [x,y,z], rotation_quat: [x,y,z,w] }, size_mm: [1..=3 positive numbers] }`. Socket `kind` is one of: `gem_seat`, `thread_male`, `thread_female`, `pin`, `jump_ring`, `chain_end`, `bail` |
| `material_slots` | Array (0..=64) of `{ slot_id, role }`. `role` is one of: `metal`, `gem`, `enamel`, `opal`, `other` |
| `lods` | Array (0..=8) of `{ level: 0..=7, screen_size: (0, 1], node, tri_count }`. Levels must strictly increase and `screen_size` must strictly decrease. Hidden generic parts (`post`, `threadless_pin`, `end_base`) are cooked from their last LOD |
| `bbox_mm` | `{ min: [x,y,z], max: [x,y,z] }` with `min <= max` per axis |
| `tri_count` | Non-negative integer |
| `edge_radius_min_mm` | Positive number — **conditionally required** on every part that has at least one `material_slots[]` entry with `role: "metal"` |
| `source` | One of: `parametric`, `photo`, `caliper`, `hand_sculpt` |
| `accuracy` | One of: `front_exact`, `plausible` |
| `front_axis` | Unit 3-vector `[x, y, z]` |
| `provenance` | `{ by }` (required id), optional `method` (free text, 1..=200 chars), optional `numbers` (map of key -> source tag) |

**Required fields per `gem_cuts[]` entry:**

| Field | Type / allowed values |
|---|---|
| `cut_id` | Unique string (`^[a-z0-9][a-z0-9_.-]{0,63}$`) |
| `cut_type` | One of the 16 allowed strings in [§ 1.3](#13-allowed-cut_type-values) |
| `size_mm` | `[length]` for round cuts, `[length, width]` otherwise, optional third `depth` element; all strictly positive mm |
| `proportions` | `{ table_pct, crown_angle_deg, pavilion_angle_deg, girdle_pct, length_to_width }` plus optional nullable `crown_height_pct` and `pavilion_depth_pct` (in % of width) |
| `facets` | Ordered array (0..=512) of `{ kind, normal: [x,y,z], offset_mm }`, never decimated. Each plane is `normal · x <= offset_mm` in the gem-local frame. `kind` is one of: `table`, `crown`, `star`, `bezel`, `upper_girdle`, `girdle`, `lower_girdle`, `pavilion`, `culet`, `step`, `other` |
| `convex` | Boolean |
| `mesh_ref` | `{ glb, node }` or `null`. **Required** (non-null) when `convex` is `false` or `facets` is empty; `glb` must be listed in `files[]` |
| `symmetry` | `{ n_fold: 1..=64, mirror: bool }` |
| `girdle_finish` | One of: `polished`, `faceted`, `frosted` |
| `max_bounces_hint` | Optional integer `1..=64`, accepted and ignored (the viewer has no bounce loops) |

### 1.3 Allowed `cut_type` values

`jewelry-part-kit.schema.json` allows exactly 16 `cut_type` values:

| `cut_type` | Viewer shader family | `regia viewer pack` fallback if omitted from kit |
|---|---|---|
| `round_brilliant` | `Brilliant` (Tolkowsky cone pavilion) | Built-in simplified fallback (`round_brilliant` / `round`) |
| `marquise` | `Brilliant` | Built-in simplified fallback |
| `pear` | `Brilliant` | Built-in simplified fallback |
| `oval` | `Brilliant` | Built-in simplified fallback |
| `princess` | `Step` (four-sided chevron pavilion) | Built-in simplified fallback (`princess` / `square`) |
| `emerald` | `Step` | None — kit must supply cut |
| `asscher` | `Step` | None — kit must supply cut |
| `baguette` | `Step` | None — kit must supply cut |
| `tapered_baguette` | `Brilliant` (current fallback; not in `Step` match list) | None — kit must supply cut |
| `heart` | `Brilliant` (concave notch requires `mesh_ref` in contract) | None — kit must supply cut (see [§ 4.2](#42-engine-and-tooling-known-issues)) |
| `trillion` | `Brilliant` | None — kit must supply cut |
| `cushion` | `Brilliant` | None — kit must supply cut |
| `radiant` | `Brilliant` | None — kit must supply cut |
| `rose` | `Brilliant` | None — kit must supply cut |
| `cabochon` | `Cabochon` (smooth dome shader) | None — kit must supply shape (see [§ 4.2](#42-engine-and-tooling-known-issues)) |
| `other` | `Brilliant` | None — kit must supply cut |

### 1.4 Semantic validation checks beyond the schema

`configurator.contract_check` (and `configurator.open_product` with `validate: true`) runs semantic checks on every part kit:

- Unique `part_id`, `cut_id`, `files[].path`, and per-part `socket_id`, `slot_id`, and `params[].name` (`contract_duplicate_id`).
- Every referenced `glb` exists in `files[]` (`contract_unknown_reference`).
- Metal parts carry `edge_radius_min_mm` (`contract_missing_field`); parameter bounds satisfy `min <= default <= max` with `step` inside range (`contract_bad_range`).
- Unit-length socket quaternions, `front_axis`, and facet normals (`contract_bad_transform`, `contract_bad_normal`); valid `bbox_mm` (`contract_bad_range`); strictly ordered LODs (`contract_bad_lods`).
- Convex gem cuts are clipped from a bounding box by every facet plane in order: they must close a bounded solid (`contract_cut_unbounded`), leave a non-empty volume (`contract_cut_empty`), produce a positive-area face for every facet (`contract_cut_redundant_facet`), match `size_mm` within 1% (at least 0.01 mm, `contract_cut_size_mismatch`), and match optional `crown_height_pct` / `pavilion_depth_pct` within 1 percentage point (`contract_cut_proportions_mismatch`).
- A cut with no facets and no `mesh_ref` is refused (`contract_cut_no_facets`).
- **Float precision advice for kit exporters:** serialize facet normals, `offset_mm`, and `size_mm` as the shortest decimal that round-trips to the exact IEEE 754 `f32` (not rounded to 6 decimals) so convex meshing reproduces identical triangle counts without sub-micron corner slivers.

### 1.5 Companion inputs alongside the part kit

To cook or open a configurable product, the viewer pairs one or more part kits with:

- **Piece recipe (`jewelry.piece_recipe/1`)**: binds parts, gem slots, `view_range`, `camera_default`, `drives`, `values`, and `no_visual` groups.
- **Option graph record (`jewelry.option_graph/1`, v1.2.0 rules)**: defines axes, variants, add-ons, `geometry_role`, `geometry_pick`, slotted gem groups (`slot:<slot>`), and optional `slots[].positions_norm`. Every cost/markup field is stripped during packing; Regia never prices.
- **Material library (`jewelry.material_library/1`)**: maps option labels via `catalogue_facets` (`"<Group>=<Label>"`) to `conductor`, `anodized`, `gem_dielectric`, `gem_special`, or `finish` data blocks.

---

## 2. Loading, checking, and switching kits through `regia_agent`

All engine-side methods run over the standard `regia_agent` JSON-RPC surface (`regia agent call <method> '<params json>'` or over the socket/MCP bridge). Check `agent.hello` for capability markers `configurator_contracts_v1`, `configurator_runtime_v1`, and `viewer_view_pack_v1`.

### 2.1 Exact method reference

| Method | Permission | Purpose |
|---|---|---|
| `configurator.contract_schema` | Read | Lists all known `jewelry.*` interfaces and refusal reasons, or returns the shipped JSON Schema 2020-12 for one `interface` (`part_kit`, `material_library`, `build`, `product_package`) |
| `configurator.contract_check` | Read | Validates a JSON `document` (optional `interface`, optional published `schema`, optional project-relative `package_dir` for package manifests) against schema + semantic checks; invalid documents return `{ ok: false, errors: [...] }` |
| `configurator.open_product` | Assets (mutating) | Opens a product from a content directory (`root`, `snapshot_id`, `library_version`, `kits: [...]`, optional explicit `option_graph`/`recipe`/`library` overrides) or inline `documents`; validates contracts (`validate: true`), enforces tenant/house isolation, starts on the first sold build, or reopens a saved `build`. Calling it again with a different `kits` list or `product_key` switches kits or products |
| `configurator.options` | Read | Lists every option group (axes then add-ons) with one-step-away `selectable` flags, `reason`/`conflicts`, `applies`, `look_only`, `no_visual`, and `material_id` |
| `configurator.set_pick` | Play (mutating) | Applies a pick (`group`, `value`, optional `adjust: true`). Strict mode refuses unsold combinations (`configurator_not_sold`) without mutating state; adjust mode drops the fewest conflicting picks (`dropped`) and fills required open groups (`filled`) |
| `configurator.resolve` | Read | Runs option-graph 1.2.0 `resolve()` on optional `picks` (or current picks) without changing state; returns `orderable`, `variant_key`, `sku`, `cart_mode`, `cart_lines` / `made_to_order_line`, `statement`, `geometry_key`, `reasons`, `details`, `caveats`, `listing` |
| `configurator.build` | Play (mutating) | Emits a contract-validated `jewelry.build/1` with canonical `build_hash`, clamped camera, and zero cost/client data |
| `viewer.pack_verify` | Read | Verifies a cooked `regia.viewer_package/1` folder (`dir`, project-relative; accepts raw files or `.br` siblings): sizes, BLAKE3 hashes, `package_hash`, `mesh.rvm` v1/v2 decode, JSON parse, and sub-cap size report |
| `viewer.view_simulate` | Read | Simulates pointer/wheel/frame/settle events through `regia_viewer_view` against `recipe` or `view_range` + `camera_default`, proving bounds and idle settlement |
| `viewer.capabilities` | Read | Reports shader families, material kinds, fixed pipeline count, lookup atlas size, `max_uniform_buffer_bytes` (16,384), and `.renv` version (no GPU needed) |
| `viewer.env_info` | Read | Parses a `.renv` studio environment file (`path`) and checks it against the 1,500,000-byte studio budget |
| `viewer.render_still` | Play (mutating) | Renders headless RGBA8 still of either the stand-in stud (`materials`) or a cooked `package` with `picks`, `view` (`tilt_deg`, `turn_deg`, `distance_mm`, `zoom`, `pan_mm`), `env`, `exposure`, `contact_shadow`, and optional output `path` PNG; returns `hash`, `pipelines`, `stats`, `shown_view`, `clamped_params` |
| `looks.list` / `looks.material` / `looks.cut` / `looks.render_board` | Read (Play for `render_board`) | Inspects built-in stand-in materials, generates a kit-shaped `gem_cuts[]` entry (`looks.cut { "kit": true }`), or renders the headless look board |
| `editor.open_kit` | Read | Opens an open-kit folder in the editor's Kit panel, returning manifest, LODs, sockets, `SHA256SUMS` checksum verdicts, and an optional render |

**Sample-host extension methods (`viewer_app.*`, dev builds of `samples/product_viewer` with `--features agent` only; absent from sideloaded shipping APKs):**
`viewer_app.packages`, `viewer_app.open_package { "slug": "..." }`, `viewer_app.fetch_package { "url": "..." }`, `viewer_app.options`, `viewer_app.set_pick`, `viewer_app.build`, `viewer_app.view`, `viewer_app.set_view`, `viewer_app.reset_view`, `viewer_app.touch`, `viewer_app.set_deterministic`, `viewer_app.step`, `viewer_app.stats`, and `viewer_app.stats_clear`.

### 2.2 Example `regia_agent` session: check, load, pick, build, switch kit, and render

The JSON-RPC sequence below validates a part kit, loads a product with an initial kit, exercises picks and build generation, switches to a revised design kit, and verifies and renders a cooked package. On the command line, pass each method and params object to `regia agent call <method> '<params>'`.

```json
// 1. Validate a part kit document against jewelry.part_kit/1 and all semantic checks
{
  "method": "configurator.contract_check",
  "params": {
    "interface": "part_kit",
    "document": {
      "schema": "jewelry.part_kit/1",
      "kit_id": "shared-basic",
      "kit_version": 1,
      "regia_min_version": "0.2.15",
      "house": "shared",
      "units": "mm",
      "parts": [],
      "gem_cuts": [],
      "files": []
    }
  }
}
```

Expected result: `{ "ok": true, "interface": "part_kit", "schema_id": "jewelry.part_kit/1", "errors": [] }` (or `ok: false` with `{ code, reason, path, message }` entries such as `contract_cut_size_mismatch` or `contract_missing_field`).

```json
// 2. Open a product with the shared kit from a content root laid out as
//    optiongraph/, recipes/, kits/, materials/, exchange/
{
  "method": "configurator.open_product",
  "params": {
    "product_key": "house-a/p0001",
    "root": "content/jewelry-out",
    "snapshot_id": "2026-11-05-000000000000",
    "library_version": "1",
    "kits": ["kits/shared/shared-basic/kit.json"],
    "tenant_id": "shop:example-shop",
    "tenant_houses": ["house-a"],
    "validate": true
  }
}
```

Inspect `look.unmapped` in the response: any missing part or gem cut appears as `part:<ref>` or `cut:<slot>:<cut>`.

```json
// 3. Query selectable options and apply a pick (adjust: true drops conflicting picks)
{ "method": "configurator.options", "params": {} }

{
  "method": "configurator.set_pick",
  "params": { "group": "Material", "value": "14K Yellow Gold", "adjust": true }
}

// 4. Dry-run resolve without mutating state, then emit a validated jewelry.build/1
{
  "method": "configurator.resolve",
  "params": {
    "picks": { "Material": "14K Yellow Gold", "Gem": "Clear A", "Gem Size": "3x1.5mm" }
  }
}

{
  "method": "configurator.build",
  "params": { "wear_preset": "default", "output_gamut": "srgb" }
}
```

```json
// 5. Switch kits: call configurator.open_product again with a design kit added beside
//    the shared kit (or a new kit version). Pass `build` to re-verify a saved build.
{
  "method": "configurator.open_product",
  "params": {
    "product_key": "house-a/p0001",
    "root": "content/jewelry-out",
    "snapshot_id": "2026-11-05-000000000000",
    "library_version": "1",
    "kits": [
      "kits/shared/shared-basic/kit.json",
      "kits/house-a/marquise-bezel-v2/kit.json"
    ],
    "tenant_id": "shop:example-shop",
    "tenant_houses": ["house-a"],
    "validate": true
  }
}
```

Confirm `look.unmapped` is empty and `read` lists the newly loaded kit paths.

```json
// 6. Verify a cooked viewer package (project-relative dir) and render a headless still
{
  "method": "viewer.pack_verify",
  "params": { "dir": "packages/house-a-p0001" }
}

{
  "method": "viewer.render_still",
  "params": {
    "package": "packages/house-a-p0001",
    "picks": { "Material": "14K Yellow Gold", "Gem": "Clear A" },
    "width": 512,
    "height": 512,
    "view": { "tilt_deg": 12.0, "turn_deg": -8.0, "zoom": 1.25, "pan_mm": [0.5, 0.0] },
    "contact_shadow": 0.35,
    "path": "stills/house-a-p0001.png"
  }
}
```

To switch between cooked packages in an agent-enabled viewer app build (`samples/product_viewer` with `--features agent`), list and open by slug:

```json
{ "method": "viewer_app.packages", "params": {} }
{ "method": "viewer_app.open_package", "params": { "slug": "house-a-p0001-v2" } }
```

---

## 3. Package, web, and Android build commands

### 3.1 Product packages and studio environments (`regia viewer`)

```sh
# Generate generic stand-in kit, recipes, material library, cooked packages, and demo page
regia viewer standin -o out/standin --pack

# Cook a product package from a part kit + piece recipe (+ extra kits, option record, materials)
# Writes manifest.json, mesh.rvm (v2), recipe.json, options.json (cost-stripped),
# materials.json, optional textures/, and RFC 7932 .br siblings beside every file.
regia viewer pack kits/house-a/design-kit recipes/house-a/design.json \
  --kit kits/shared/shared-parts \
  --option-graph optiongraph/<snapshot>/houses/house-a/products/p0001.json \
  --materials materials/1/library.json \
  --max-texture-px 512 \
  --strict-budget \
  -o out/packages/house-a-p0001

# Verify a cooked package (sizes, BLAKE3 hashes, package_hash, mesh.rvm, JSON)
regia viewer verify out/packages/house-a-p0001 --json

# Migrate older viewer-package v1 folders (mesh.rvm v1) to v2
regia upgrade-project

# Bake a custom studio environment (.renv; hard cap 1,500,000 bytes)
cargo run -p regia_viewer --bin regia_viewer_bake_env -- studio.hdr out/studio/env.renv --face 64 --mips 5 --samples 256
# Or bake the procedural default studio:
cargo run -p regia_viewer --bin regia_viewer_bake_env -- --studio out/studio/env.renv
```

**Size budgets checked by `--strict-budget` and `viewer.env_info`:**

- Total product package: **3,000,000 B** hard cap (`BUDGET_BYTES`; typical target <= 1.0 MB)
- Quantized mesh (`mesh.rvm`): **2,000,000 B** hard cap (`MESH_BUDGET_BYTES`)
- JSON (`recipe.json`, `options.json`, `materials.json`, compressed when available): **600,000 B** hard cap (`JSON_BUDGET_BYTES`)
- Studio environment (`env.renv`): **1,500,000 B** hard cap (`STUDIO_BUDGET_BYTES`)

### 3.2 Web player (`regia_web`) and offline PWA (`--pwa`)

```sh
# One-time toolchain setup (wasm-bindgen-cli version must match Cargo.lock exactly)
rustup target add wasm32-unknown-unknown
cargo install wasm-bindgen-cli --version 0.2.129 --locked

# Build web player (web-release profile, wasm-bindgen, wasm-opt -Oz if on PATH, size report)
# Target <= 2,000,000 B Brotli; command fails above 3,000,000 B Brotli.
cargo xtask web-player --out dist/web-player

# Equivalent direct cargo + wasm-bindgen build (without xtask):
cargo build -p regia_web --target wasm32-unknown-unknown --profile web-release
wasm-bindgen --target web --no-typescript --out-dir dist/web-player \
  target/wasm32-unknown-unknown/web-release/regia_web.wasm

# Package an installable offline viewer application (adds index.html, manifest.webmanifest,
# scoped content-hash sw.js, startup-error.html, 192/512 PNG icons, player files, optional studio)
regia viewer pack kits/house-a/design-kit recipes/house-a/design.json \
  --kit kits/shared/shared-parts \
  --option-graph optiongraph/<snapshot>/houses/house-a/products/p0001.json \
  --materials materials/1/library.json \
  -o dist/site --pwa --web-player dist/web-player --studio out/studio

# Compile-check wasm32 shared crates
cargo check -p regia_web -p regia_viewer -p regia_configurator --target wasm32-unknown-unknown

# Browser smoke tests (Chromium headless, Firefox on Xvfb, and Android Chrome via ADB)
REGIA_WEB_DIST=dist/web-player REGIA_JW_REQUIRE_BROWSER=1 \
  cargo test -p regia_web --test browser_smoke -- --nocapture
REGIA_WEB_DIST=dist/web-player REGIA_FIREFOX=/path/to/firefox REGIA_JW_REQUIRE_FIREFOX=1 \
  cargo test -p regia_web --test browser_smoke the_player_runs_in_firefox -- --nocapture
REGIA_WEB_DIST=dist/web-player REGIA_WEB_ADB_SERIAL=<serial> REGIA_WEB_BACKEND=webgl2 \
  REGIA_WEB_ANDROID_BROWSER=com.android.chrome \
  cargo test -p regia_web --test browser_smoke on_a_phone -- --ignored --nocapture
```

### 3.3 Android viewer (`samples/product_viewer`) and desktop host

```sh
# Debug-signed sideload APK (arm64-v8a)
regia package --platform android --abi arm64-v8a --project samples/product_viewer

# Shipping signed APK (keys supplied via environment variables only, never committed)
REGIA_ANDROID_KEYSTORE=<keystore-file> \
REGIA_ANDROID_KEYSTORE_PASSWORD=<store-pw> \
REGIA_ANDROID_KEY_ALIAS=<alias> \
REGIA_ANDROID_KEY_PASSWORD=<key-pw> \
  regia package --platform android --profile shipping --format apk --project samples/product_viewer

# Compile-check Android library target; optional dev-only agent build (links full engine)
cargo ndk -t arm64-v8a check -p product_viewer_android
cargo ndk -t arm64-v8a build -p product_viewer_android --features agent

# Install, initialize package folders, push cooked package, and launch
adb -s <serial> install -r samples/product_viewer/dist/android/*.apk
adb -s <serial> shell am start -n com.regiaengine.samples.product_viewer/.RegiaActivity
adb -s <serial> push out/packages/house-a-p0001 \
  /sdcard/Android/data/com.regiaengine.samples.product_viewer/files/packages/

# Optional launch extras:
#   --es regia_package <slug>
#   --es regia_package_url https://<lan-host>/products/a1/#sha256=<cert-der-sha256-hex>
#   --es regia_backend gl|vulkan|auto
#   --es regia_samples 1|4

# Desktop viewer run (Linux/Windows/macOS development)
cargo run -p product_viewer -- --packages out/packages --open house-a-p0001
```

### 3.4 Offline video capture and downstream contract test commands

```sh
# Offline scripted video capture from a .render_job.ron (v4) with a `product` block
regia render --job capture/swap.render_job.ron --project . --dry-run
regia render --job capture/swap.render_job.ron --project .

# Validate published exchange schemas, fixtures, option graphs, and pilot vectors
JEWELRY_OUT=/path/to/out REGIA_JW_PILOT=/path/to/pilot.json REGIA_JW_CONTRACT_REQUIRED=1 \
  cargo test -p regia_configurator --test exchange
REGIA_JW_GRAPH=/path/to/optiongraph/<snapshot> REGIA_JW_PILOT=/path/to/pilot.json \
  REGIA_JW_PILOT_VECTORS=/path/to/resolve_vectors.jsonl \
  cargo test -p regia_configurator --test real_catalogue
```

---

## 4. Known issues and data-blocked work

### 4.1 Data-blocked items (remaining JW-M3 validation)

1. **Real-kit testing for the 16 pilot pieces:** All 16 pilot option-graph records (option graph 1.2.0) and all 695 `resolve_vectors.jsonl` vectors pass `regia_configurator` tests, and 2 pilot recipes were validated against published schemas. However, 14 of the 16 pilot pieces lacked recipes and none had real part kits when the engine side closed. Full real-kit cooking, geometry-key assembly checks, size-budget measurements, and on-device visual verification across all 16 pilot pieces wait on upstream part kits and recipes.
2. **Fancy-cut sparkle against real photography:** The cheap gem shader currently has two virtual pavilions: `Brilliant` (an 8-main / 16-lower-half Tolkowsky cone) and `Step` (a four-sided chevron pyramid used for `princess`, `emerald`, `asscher`, and `baguette`). Marquise, pear, oval, heart, trillion, cushion, radiant, tapered baguette, and rose cuts all draw with the `Brilliant` virtual pavilion, so fancy cuts sparkle like a stretched round brilliant rather than their own pavilions. Bright crown facets on princess cuts can also flash white at certain tilt angles. Tuning fancy-cut sparkle requires real kits and reference piece photography.
3. **Gem and metal color tuning:** In `regia_looks`'s built-in stand-in library (`data/library-looks.json`), only fine gold, platinum, silver, and titanium use published F0 measurements; karat golds (14K/18K/24K yellow, rose, white), rhodium, niobium, steel, anodize curves, opals, and every colored stone are by-eye estimates (`status: "estimate"`). Replacing estimates with photo-fitted (`calibration.method: "photo_fit"`) entries in the downstream `jewelry.material_library/1` waits on calibrated material photography.
4. **Physical mobile browser and PWA installation runs:** Automated Chromium (headless) and Firefox (Xvfb) software-rendering suites pass, including startup overlay and offline PWA return-visit/update tests. Real phone **mobile browser** timings (Android Chrome on reference and mid-range phones) and physical-device PWA installation checks (Android Chrome Install and iOS Safari Add to Home Screen) have not been executed yet.

### 4.2 Engine and tooling known issues

1. **Two product package schemas (ADR-2640):** `regia viewer pack`, `regia_web`, `samples/product_viewer`, and `viewer.pack_verify` currently write and read `regia.viewer_package/1` (v2). The contract schema `jewelry.product_package/1` is validated only on fixtures until a dedicated follow-up aligns the packer with the contract schema (adding `snapshot_id`, `regia_min_version`, `package_version`, and flat texture names).
2. **Socket placement (`at.socket`) not yet resolved:** `regia_web::product` places parts from `at.origin_mm`, `z_axis`, and `up`. A recipe part positioned only via `at.socket` records a warning in `stats().problems` and falls back to the identity transform. Kits relying on socket chaining need runtime socket resolution added before shipping.
3. **Multi-stone gem slots (`count > 1` and `pattern`):** `regia_web::product` currently emits one stone transform per gem slot (`at`), waiting for recipe pattern layouts to be standardized. Option-graph 1.2.0 `slots[].positions_norm` is propagated on `configurator` `look.gems[]` for photo overlays and capture tools, is not exposed in the web player's JS `options()`/`build()` API, and does not drive 3D stone placement.
4. **`gem_cuts[].mesh_ref` not yet loaded by `regia viewer pack`:** `jewelry.part_kit/1` validates `mesh_ref` for concave cuts (such as `heart`) and mesh-backed cabochons, but `regia_viewer_pack::cook` currently constructs gem slot meshes exclusively by half-space intersection of `facets[]`. Concave or mesh-only cuts cannot be cooked as a `gem_slots[]` entry until `cook.rs` adds GLB `mesh_ref` loading (or they are modeled as a part mesh).
5. **Single material slot per kit part:** `regia viewer pack` assigns each cooked part mesh to its first `material_slots[]` entry and emits a warning if a part declares multiple slots.
6. **Kit `SHA256SUMS` not checked by `regia viewer pack`:** `editor.open_kit` verifies `SHA256SUMS` on input kits; `regia viewer pack` does not yet verify `SHA256SUMS` on input kit folders (it writes and verifies BLAKE3 hashes on the cooked package).
7. **Pure-Rust Brotli decoder omits the RFC 7932 static dictionary:** Intentional 122 KB Wasm size savings; `.br` siblings generated by `regia viewer pack` never reference the static dictionary, while externally compressed `.br` files that reference the static dictionary fail with `pack_bad_brotli`.
8. **WebGPU edge cases:** WebGPU device-loss recovery shares the WebGL2 context-restore code path but has no automated browser test (browsers expose no scriptable WebGPU device-loss trigger). On WebGPU, `ViewerRenderer::new` cannot synchronously pop a wgpu error scope, so pipeline/shader validation failures surface via the uncaptured-error handler rather than returning `Err(ViewerError::Device)`.
9. **Android APK packaging details:** Shipping APKs (~20.3 MB) currently bundle `libregia_web.so` (~0.66 MiB) because `cargo-ndk` copies every workspace `cdylib`. Incremental packaging in a reused Gradle tree can leave unused space in the APK zip; measure release sizes from a clean build. On Vulkan, the first launch after install or GPU driver update compiles pipelines; later launches load the on-disk pipeline cache. On GLES (`regia_backend=gl`), caching relies solely on the driver's own cache.
10. **Low-end tablet performance floor:** On an Adreno 504 / 2 GB RAM tablet, the viewer runs reliably (Vulkan and GLES fallback both work), but drag stays around 15 fps and option switches take 103–157 ms due to GPU pixel fill rate; turning off 4× MSAA does not reach 30 fps, and dynamic resolution scaling is not implemented.
11. **Rounded kit planes (6 decimals):** Input kits whose facet planes are rounded to 6 decimal places can produce small sliver-triangle count differences during convex meshing (solid volume and depth match).
12. **Stricter-than-reference `resolve()` rules (ADR-2558 § 3):** Three intentional strictness differences from the upstream option-graph reference implementation are not covered by the 695 vectors; published exchange `build/1` fixtures also require a manual refresh whenever an option-graph snapshot changes.
13. **Studio environment bake at startup:** The standalone `regia_looks` procedural studio bakes on the CPU at startup; production deployments should serve a pre-baked `.renv` studio package (`studio/`).

---

## 5. Device and size numbers to date (with dates)

All measurements below were collected on **synthetic stand-in packages** (not the 16 real pilot pieces) and are recorded in `docs/perf-log.md`, `docs/progress.md`, and `docs/formats/viewer-package.md`.

### 5.1 Bundle, package, and APK sizes

| Date | Artifact | Measured size | Target / cap (spec 42 § 8.5) |
|---|---|---|---|
| 2026-11-04 | Web player (`regia_web`, `web-release` + `wasm-opt -Oz`): `regia_web_bg.wasm` | 2,663,192 B raw / **822,524 B Brotli** | <= 2.0 MB Brotli target / 3.0 MB cap |
| 2026-11-04 | Web player glue JS (`regia_web.js`) | **18,174 B Brotli** (**~0.84 MB** combined with Wasm) | Combined <= 2.0 MB Brotli target |
| 2026-11-04 | Stand-in package: marquise bezel end (no textures) | 38,551 B raw (12,687 B gzip) | <= 1.0 MB typical / 3.0 MB cap |
| 2026-11-04 | Stand-in package: round prong end (no textures) | 66,091 B raw (20,383 B gzip) | <= 1.0 MB typical / 3.0 MB cap |
| 2026-11-04 | Stand-in package: dangle ring (no textures) | 100,226 B raw (60,146 B gzip) | <= 1.0 MB typical / 3.0 MB cap |
| 2026-11-04 | Default baked studio environment (`.renv`, 64² base, 5 mips) | ~131 KB raw | <= 1.5 MB cap |
| 2026-11-05 | Android shipping APK (`arm64-v8a`, fat LTO, stripped) | **20.3 MB** (dev APK: 29.2–30.3 MB) | No hard cap set |

### 5.2 Desktop browser automated verification

| Date | Browser / backend | Result |
|---|---|---|
| 2026-11-04 | Headless Chromium (software WebGL2, WebGPU, `auto`, 2× DPR, no-GPU failure) | Pass; zero pending rAF, zero draws, and zero requests across 20 idle frames |
| 2026-11-05 | Firefox 159.0.1 on Xvfb (llvmpipe WebGL2, lavapipe WebGPU, `auto`, 2× DPR, no-GPU, demo page) | Pass (277 checks); WebGPU frame matches Chromium by eye |

### 5.3 Android viewer device measurements

All phone and tablet passes used stand-in packages (marquise bezel end unless noted), portrait orientation unless noted, with the debug manifest's `showWhenLocked` where needed to draw over the keyguard. Targets (spec 42 § 10): 60 fps dragging on Pixel 6, never below 30 fps on a mid-range phone, option switch <= 100 ms p95, product open <= 2 s, idle CPU/GPU near zero with 0 draws.

| Date | Device (GPU, OS) | Build / shaders / backend | Drag frame interval (ms) | Option switch (ms) | Cold first frame (ms) | Warm-cache first frame (ms) | Idle CPU / GPU / presents | Memory PSS (MB) |
|---|---|---|---|---|---|---|---|---|
| 2026-11-04 | Fairphone 5 (Adreno 643, Android 15) | Dev APK, starting-point shaders, Vulkan | p50 16.5 / p95 20.5 / max 62.0 (1,725 frames) | Not measured | 505–1,348 (5 runs) | N/A | 0.53% of 1 core (32 s) | 75.8 |
| 2026-11-05 | Fairphone 5 (Adreno 643, Android 15) | Dev APK, starting-point shaders, Vulkan (pass 2) | p50 16.4 / p95 20.6 / max 33.4 (1,193 frames) | p50 21.4 / p95 33.6 / max 34.3 (50 taps) | 466–505 (5 runs); LAN HTTPS download: 908; offline airplane mode: 423 | N/A | 0.55% of 1 core (62 s), 0 presents | 153.5 |
| 2026-11-05 | Fairphone 5 (Adreno 643, Android 15) | Dev APK, `regia_looks` shaders, Vulkan | p50 16.7 / p95 19.0 / max 24.2 (1,197 frames) | p50 20.2 / p95 27.7 / max 34.5 (30 taps) | 1,281–1,344 (5 runs; ~820 ms shader compile) | N/A | — | 168.4 |
| 2026-11-05 | Pixel 6 (Mali-G78, Android 17, 60 Hz) | Dev APK, `regia_looks` shaders, Vulkan (2 passes) | p50 16.6 / p95 19.1–19.3 / max 23.8–28.0 | p50 14.2–14.3 / p95 21.4–27.8 / max 27.1–36.2 (50 taps) | 808–875 (pkg open 5.9–22.7) | N/A | 1.48–1.62% of 1 core (64–65 s), **0 GPU work periods** (60 s Perfetto), 0 presents (drag GPU: 18.9% active) | 88.3–150.2 |
| 2026-11-05 | Pixel 9 Pro (Mali-G715, Android 17, 60 Hz) | Dev APK, `regia_looks` shaders, Vulkan | p50 16.6 / p95 18.3 / max 24.3 (1,342 frames) | p50 10.4 / p95 14.6 / max 15.5 (50 taps) | 807–866 (5 runs; pkg open 21.9–24.9) | N/A | 0.68% of 1 core (38 s), 0 presents; battery current idle 233–239 mA vs keyguard 202–256 mA (drag 363–408 mA) | 154.8 |
| 2026-11-05 | Galaxy Tab A 8.0 (Adreno 504, Android 15, 2 GB, floor) | Dev APK, `regia_looks`, Vulkan 4× MSAA | p50 65.4–66.4 / p95 67.4–68.3 / max 92.9 (~15 fps) | p50 108.3–119.7 / p95 136.6 / max 155.4 | 5,642–5,983 (5 runs; ~3,123 ms pipelines) | 998–1,250 (`viewer_pipelines_ms` 202–260) | 0.29% of 1 core (42 s), 0 presents | 95.0 (survived 1 `LowMemory`) |
| 2026-11-05 | Galaxy Tab A 8.0 (Adreno 504, Android 15, 2 GB) | Dev APK, `regia_looks`, Vulkan 1× MSAA (`regia_samples=1`) | p50 50.1 / p95 66.8 | p50 103.0 / max 136.4 (18 taps) | — | 942–957 (`viewer_pipelines_ms` 202–228) | — | — |
| 2026-11-05 | Galaxy Tab A 8.0 (Adreno 504, Android 15, 2 GB) | Dev APK, `regia_looks`, GLES 4× MSAA (`regia_backend=gl`) | p50 61.9 / p95 63.8 | p50 122.7 / max 157.4 (18 taps) | 4,051 (driver cache cold; 3,383 ms pipelines) | 886 (driver cache warm; 160 ms pipelines) | — | — |
| 2026-11-05 | Pixel 6 (Mali-G78, Android 17) | **Shipping code** (fat LTO, stripped) + Vulkan pipeline cache | p50 16.6 / p95 19.0 / max 25.4 (1,218 frames) | p50 11.7 / p95 18.6 / max 27.0 (50 taps) | — | **133–156** (5 runs) | 1.35% of 1 core (65 s), 0 presents | 138.4 |
| 2026-11-05 | Fairphone 5 (Adreno 643, Android 15) | **Shipping code** (fat LTO, stripped) + Vulkan pipeline cache | p50 16.7 / p95 19.2 / max 27.3 (1,219 frames) | p50 18.0 / p95 25.3 / max 26.7 (50 taps) | — | **216–233** (5 runs) | 0.43% of 1 core (62 s), 0 presents | 146.4 |
| 2026-11-05 | Pixel 9 Pro (Mali-G715, Android 17) | **Shipping code** + Vulkan pipeline cache (105 KB cache file) | — | — | — | **192–226** (1 outlier at 1,001; `viewer_pipelines_ms` 37–50) | — | — |
| 2026-11-05 | Galaxy Tab A 8.0 (Adreno 504, Android 15) | **Shipping code** + Vulkan pipeline cache (154 KB cache file) | p50 54.0 | — | 4,000 (cache removed; 2,616 ms pipelines) | **919–1,004** (3 runs; `viewer_pipelines_ms` 154–204) | — | — |

**Additional on-device functional checks verified on 2026-11-05:**

- **Multi-touch pinch and double-tap reset** (Pixel 6 and Fairphone 5): two-finger spread/close zoomed smoothly to bounds, and double-tap returned to the start frame with 0 pixels differing.
- **Refused and empty packages** (Pixel 6 and Fairphone 5): `product_not_orderable` rendered the refusal status and product list over the plain backdrop with 0 idle presents, survived suspend/resume with 0 pixels differing, and recovered immediately when tapping a valid package (28.5 ms open).
- **Offline download and airplane mode** (Fairphone 5): pinned LAN HTTPS download verified and installed 5 files (193 ms open); subsequent launch in airplane mode opened offline in 5.2 ms (first frame 423 ms, pick switch 14.8 ms).
- **GLES fallback and lifecycle** (Galaxy Tab A 8.0): `regia_backend=gl` rendered the piece and panel, applied picks, and recreated the surface cleanly across home/back suspend and resume.

**Not yet measured:** mobile browser (Android Chrome / iOS Safari) frame, switch, and cold/warm open times on physical phones; real-kit performance across the 16 pilot pieces; and physical-device PWA installation passes.
