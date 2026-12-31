# Spec 12 — Assets: `regia_asset` (runtime) and `regia_asset_pipeline` (desktop tools)

## 1. Concepts

| Term | Meaning |
|---|---|
| Source asset | A file under `assets/` (glTF, PNG, WAV, `.material.ron`, `.level.ron`, ...) |
| `.meta` sidecar | `<file>.meta` RON file next to each source asset: id, importer, settings, sub-asset ids |
| Asset | A typed runtime object (`Texture`, `Mesh`, ...) identified by `AssetId` |
| Sub-asset | An asset produced from part of a source (one glTF → meshes, materials, skeleton, clips, textures) |
| Cooked asset | Platform-specific runtime binary produced by an importer/cooker |
| Pak | Archive of cooked assets for shipping |

## 1a. Provenance
Every `.meta` may carry a `provenance` block: `origin`, `tool` (`hand`, `agent`, `generator`, `import`),
`generator` + `seed`, agent client/session/model, `created_utc`, `reviewer` (`pending`/`owner`/name), plus
project-defined fields declared in `config/provenance.ron` (a partner game adds `foreign_game_file`,
`third_party_mod_file`). Project policy can make `cook --quality final` refuse assets that violate it
(spec 23 § 5). The content browser shows provenance and review state; `regia gen verify` checks
generator reproducibility. Built in ADR-2428: the policy format is `docs/formats/provenance-ron.md` (v1;
required fields per importer id, allowed tools, origins and licences, accepted review states, extension fields),
`regia assets validate` reports it (validator `provenance_policy`), `cook --quality final` and `package` refuse
with `provenance_policy`, and the Content Browser badge shows maker, review state and policy errors.

## 2. Identity and references

- `AssetId(Guid)`: random v4 at first import; never changes when files move or are renamed (the
  `.meta` moves with it — the editor's content browser always moves both; the asset DB detects
  orphaned `.meta` files and re-pairs moved sources by content hash).
- Sub-asset ids: deterministic `Guid` derived from `hash(parent_id, sub_asset_path)` where
  `sub_asset_path` is e.g. `"mesh/Body"`, `"material/Skin"`, `"clip/Run"`; stored in `.meta` so they
  survive re-ordering inside the source file. Renamed sub-assets: importer settings allow manual
  re-mapping; otherwise new id + warning listing broken references.
  As built (ADR-2428): every import takes the `.meta`'s stored id for a path, so editing an entry's
  `path` (keeping its `id`) is the manual re-map; renamed nodes, materials, clips, skeletons, LOD groups and
  variant sets are matched automatically by equal cooked payload, then by a group's sole pair; an unmatched
  one warns `asset_subasset_missing` with its referrers. Orphaned `.meta` files are re-paired before each
  cook by the asset database's source hash (by a unique file name without a database row).
- `AssetRef<T>`: serializable reference (`AssetId` + phantom type). Used in components and assets.
- `Handle<T>`: runtime strong reference (Arc-counted index); `WeakHandle<T>`; `UntypedHandle`.
  Dropping the last strong handle schedules unload after a grace period (default 2 s; 0 in shipping
  low-memory mode).
  *As built (ADR-5611):* `Handle<T>` is a `Copy` slot index plus generation with no reference count
  (`regia_asset::id`); a reload keeps the generation, so handles stay valid (ADR-126). Values of the
  built-in stores leave `Assets<T>` only through `Assets::remove`. The counted handle is the generic
  API's `StrongHandle<T>` / `WeakAssetHandle<T>` (ADR-7202): when the last strong handle drops, the asset
  unloads after a grace counted in frames (default 120, two seconds at 60 Hz; 0 = next frame), and a
  handle taken inside the grace keeps it. *As built (ADR-7256):* the built-in kinds (mesh, texture,
  image, material) take counted handles too (`load::<CpuMesh>(id)`, ...), stored in the same slabs; a
  typed load (`load_mesh`, ...) pins its id, so its uncounted `Handle<T>` stays valid (`is_pinned`).
  `AssetId::new_random` is a v4 GUID; a sub-asset id is BLAKE3 of the parent id and the
  path with the v4 bits set in its little-endian bytes (frozen: every cooked id depends on it).

## 3. Runtime: `AssetServer`

```rust
let tex: Handle<Texture> = assets.load(asset_ref);          // async, returns immediately
let lvl: Handle<Level>   = assets.load_path("levels/intro.level.ron"); // dev convenience; path→id via manifest
match assets.state(&tex) { LoadState::Loading | Loaded | Failed(err) => ... }
assets.get::<Texture>(&tex) -> Option<&Texture>             // via Assets<T> resource
```

- `Assets<T>` resource per asset type stores loaded values; `AssetEvent<T>` (`Added`, `Modified`,
  `Removed`, `LoadFailed`) events.
- Loaders: `trait AssetLoader { type Asset; fn type_tag() -> AssetTypeTag; async fn load(bytes, ctx) -> Result<Self::Asset> }`.
  `LoadContext` allows loading dependencies (returns handles) — dependencies are listed in the cooked
  header so they can be prefetched in parallel.
- Load groups: `assets.load_group(&[refs])` returning `LoadGroupHandle` with progress `0..=1` (used by
  loading screens).
- Path → id manifest: the cooker writes `asset_manifest.bin` (path ↔ id ↔ type) into every pak and the
  dev cache, so `load_path` works everywhere.
- GPU-backed assets (Texture, Mesh) go through a two-step: CPU asset loaded on IoPool → `PrepareAsset`
  in render world uploads to GPU. CPU copy is dropped after upload unless `keep_cpu_data` (needed for
  physics trimesh, picking).
- Memory budget tracking per asset type (bytes, CPU and GPU estimate) exposed to diagnostics.

*As built (ADR-5611).* `AssetServer` loads per type and on the calling thread: `load_mesh`,
`load_texture`, `load_image`, `load_material`, `load_model` by `AssetId`, `load_mesh_path` and
`load_material_path` by path (through `id_for_path` and the manifest), `state(id)` / `mesh_state(&handle)`,
and the `meshes()` / `textures()` / `images()` / `materials()` stores. Streaming and background loads go
through `PakStreamer` and `LoadSets` (§ 5b); loading screens read `LoadSets::load_progress`
(agent `assets.load_progress`). Hot reload reports `AssetReloaded { id, kind }` and `SourceAssetChanged`
(ADR-126). `asset_manifest.bin` is built as written. *As built (ADR-7202):* the generic API exists beside
the typed loads: `AssetLoader { type Asset; type_tag; load(payload, &mut LoadContext); cpu_bytes; kind }`
with a synchronous `load` the server runs on the IO pool (async for the caller); `LoadContext::load::<D>`
returns dependency handles and records the edges (`dependencies_of` / `dependents_of`; a hot reload of a
dependency reloads its users, `LoadedKind::Generic`); `load::<T>(id)` / `load_ref` / `load_path::<T>`
return `StrongHandle<T>` at once (`asset_not_found` for an unlisted path, `asset_no_loader`); the
outcome arrives with `AssetServer::update` (one per frame in `PreUpdate`). `load_group::<T>` returns a
`LoadGroupHandle` whose progress is a `LoadSets` set (`load_group:<n>`), completion latched once
(`LoadGroupCompleted`). `Assets<T>` records `AssetEvent` `Added` / `Modified` / `Removed` (plus the
server's `LoadFailed`) once events are on; the `AssetPlugin` forwards them as messages for the built-in
stores and every registered loader. A per-type CPU budget for generic assets (`set_memory_budget`)
evicts released assets oldest first; agent `assets.handles`. `PrepareAsset` runs on every load and
reload of a generic type, then the loader's `release_cpu_data` strips the CPU copy in place unless
`LoadSettings::keep_cpu_data` (`load_with`). *As built (ADR-7256):* the built-in kinds have loaders
registered at `open`, so counted loads of meshes, textures, images and materials run the same two-step:
`PrepareAsset::prepare` on load, the CPU streams (mesh vertices and indices, KTX2 bytes, RGBA8 pixels)
released after it unless `keep_cpu_data` or the id is pinned by a typed load, and `PrepareAsset::unload`
when the value leaves memory (grace or budget). The per-type budget holds CPU plus GPU bytes
(`budgeted_memory_use`) for every kind; `assets.texture_memory` stays the renderer's report of the
textures it uploads itself (one place per byte). `assets.handles` lists the built-in kinds and reports
reference cycles (Tarjan) as warnings. *As built (ADR-7284):* the renderer's cooked-model path has a counted
form, `regia_render::cooked_model::load_cooked_models_counted`: each part's mesh is a counted `CpuMesh` that
`AssetMeshUploads` uploads once in the frame renderer's vertex layout (the vertices `load_cooked_model`
builds), so the CPU streams go after the upload unless a reader opted in, the per-type budget and
`assets.handles` count the upload once, and the last handle's drop frees it after the grace frames. A
`FrameRenderer` given the uploader (`set_asset_meshes`) draws a `FrameMesh` keyed `asset_mesh_key(id)` with
no CPU vertices straight from those buffers (byte-identical pixels; rigid, undithered draws; the paths that
need CPU vertices, such as visibility-buffer clusters, lightmap UVs and the GI proxy brick, skip it).
`load_cooked_model` itself keeps its CPU `LabMesh`es. Counted texture loads keep a view of a mapped pak's
KTX2 bytes, counted built-in loads record their load forms (`load_forms`, `assets.cooked_pack` `loads`), and
a counted texture whose cooked file became an RGBA8 image (or back) takes the new kind on hot reload (the
count follows the asset; `reload_id` reports the new `LoadedKind`). *As built (ADR-7330):* the ECS path
draws counted meshes too: `regia_render::counted_mesh(handle)` (or `MeshRenderer::counted`) is a stand-in
`Arc<CpuMesh>` with no vertices whose mesh key is the asset's and which holds the handle while it lives, so
the extracted frame carries no CPU vertices and the renderer draws the upload; `CountedMeshPlugin`
registers the renderer's uploaders with the App's asset server and the runtime renderer. Counted textures
have a renderer `PrepareAsset` (`AssetTextureUploads`: KTX2 `CookedTexture` and RGBA8 `CookedImage`,
uploaded once in the color space set before the load, counted by the asset server, freed after the grace);
a material slot holding `MaterialImage::Asset` binds that texture instead of the renderer's own upload. A
counted draw that brings a second UV set with one entry per uploaded vertex (`MeshUv1`, a lightmap
receiver's UV2) gets it as its `uv1` stream, so lightmap receivers (a 1:1 unwrap) and graphs that read
`TexCoord1` draw counted meshes (the cooked mesh format itself has no second UV stream). The mesh cache
never evicts an adopted counted mesh and reports its bytes apart (`CacheBudgets::adopted_mesh_bytes`,
`render.stats` `mesh_cache`). Still needing CPU data, so not drawn from a counted upload: the
visibility-buffer clusters, the GI proxy (signed-distance) brick, skinning, morph targets, LOD chains,
and a lightmap unwrap that splits vertices; load such meshes with `keep_cpu_data`.
*As built (ADR-8610):* a counted texture is one GPU texture with an sRGB and a linear view (wgpu
`view_formats`), and each slot binds the view of its own color space, so one counted image in a
base-color and a mask slot samples like the CPU path's two uploads (`set_srgb` now picks only the space
the mip chain is filtered in; a device without view formats or a format with no sRGB variant keeps one
view). A material entry records the upload serials of the counted textures it binds and is rebuilt when
one moves, so an App material shows a hot-reloaded counted texture on the next frame without a new key.
Material-graph texture slots and the foliage-sway twin's four maps take counted textures
(`GraphTexture::asset`). A counted mesh with a skin of at most `MAX_JOINTS_PER_SKIN` joints uploads its
four strongest influences; a skinned `MeshRenderer` on it skins on the vertex-shader path from the upload
(the joint reach, bind boxes and one-joint fold are measured at the upload), and drawn without joints it
reads identity palette slots and stands at its rest pose; the CPU release drops the skin's per-vertex
influences too (the joint names stay). Still CPU-only for counted meshes: morph
targets, LOD chains, the visibility-buffer clusters, the GI proxy brick and the compute-skinning twin.
*As built (ADR-7428):* LOD chains draw from the counted upload: `MeshLodChain::from_cooked_asset` reads a
counted asset's chain from its cooked payload (no vertex kept), and each LOD, shadow-LOD or cross-fade draw of
a counted `MeshRenderer` shares the adopted vertex buffer and binds its level's index list, uploaded once per
level (LOD 0 binds the upload's own indices; `render.stats` `counted.lod_index_uploads`). A counted base map
that is also a detail, film, parallax or curvature slot of the same material decodes for that slot, and a
counted stand-in respawned between two extractions keeps the adopted entry. Morph targets, the GI proxy brick
and the compute-skinning twin draw from the upload since ADR-7721 (below).

*As built (ADR-7721):* the deformers draw from the counted upload too. Morph targets: the upload packs the
mesh's cooked targets against the vertices it uploads (`AssetMeshUploads::morph_targets`, the set
`MorphTargets::from_cooked` builds on the CPU path), and a morphed counted draw deforms a GPU copy of the
adopted vertex buffer (its span and motion poses start as GPU copies too); `anim.morph_weights`
`renderer.counted`. The compute-skinning twin skins from the adopted vertex buffer (bound as storage where the
upload has it, otherwise a GPU copy) and the four strongest influences it uploaded; `render.skinning`
`last_frame.counted`. The probes size a counted mesh by its upload's box and index count, and bake its
signed-distance brick from a GPU readback of its buffers made on the brick's miss path only (waited for in
synchronous bakes; dropped after the bake; `AssetMeshUploads::gi_readbacks`). Uploaded buffers gain `COPY_SRC`.
A counted emissive mesh adds the probes' emitter clusters from that readback (the same positions, normals
and indices as the kept CPU copy; one readback serves the brick and the emitters, ADR-10462). A counted LOD
or cross-fade variant that carries joints keeps the emitters of the variant that is drawn: the upload's
vertices with that variant's index list (an empty list uses the upload's indices), including both sides of
a cross-fade. The joint palette is not applied. Still not from the upload: a counted LOD or cross-fade
variant is not compute-skinned, and a whole counted mesh that carries joints adds no emitter clusters. No
format changed. *As built (ADR-10621):* the probes trace a counted LOD or cross-fade variant (without
joints, as on the CPU path) under its drawn key with its own brick, baked from the same readback with the
variant's index list (an empty list uses the upload's indices), so the brick is the one the same variant
drawn from CPU vertices gets, byte for byte. The whole mesh and its variants drawn in one frame share one
readback. Morph targets and the whole mesh's brick needed no `keep_cpu_data` since ADR-7721. A prepare
that draws the variant before the upload is resident skips that frame and does not record a failed bake;
the next prepare bakes the brick (ADR-10666).

*As built (ADR-7462):* a counted mesh draws its visibility-buffer clusters from its upload. The meshlet bridge
inserts its `.fmlt` under the stand-in's key (`asset_mesh_key`), checked against the upload's counts
(`FrameRenderer::asset_mesh_counts`). The cluster arena takes the same ranges as for CPU vertices, and the base
vertices are a GPU-owned range that the arena's CPU mirror never writes. One compute pass
(`vis_vertex_repack.wgsl`) fills it from the adopted vertex buffer, which the upload gives `STORAGE` where the
device has the path. A growing arena stream now copies its old buffer on the GPU instead of uploading the mirror.
`render.stats` `counted.vis` reports meshes, clusters, repacks and forward fallbacks. A counted mesh still draws
forward on the visibility-buffer profile in these cases: cluster residency is on, it is drawn as a LOD or
cross-fade variant, it has no cooked meshlets, or its vertex buffer is past the device's storage-binding limit.
The voxel far extension needs CPU vertices, so a counted mesh with a `VoxelFarSource` takes its plain meshlets.
No format changed.

*Hot reload (ADR-7542):* the renderer keeps the cooked meshlets of every counted mesh it admitted (reported as
`counted.vis.kept_meshlet_bytes`), so a reload of the `.fmesh` alone keeps its clusters. When the `.fmesh` and the
`.fmlt` reload in the same update, the fresher meshlets win in either system order: meshlets the bridge inserted
since the admission replace the kept ones. The bridge checks a counted stand-in's `.fmlt` again whenever its mesh
is uploaded again (`FrameRenderer::asset_mesh_upload_serial`) and inserts it again. A counted mesh is admitted
only with a vertex buffer within the device's storage-binding limit.

## 4. Cooked format

```
CookedHeader { magic: b"FCKD", format_version: u32, type_tag: u64 (TypePathHash), asset_id: Guid,
               importer_version: u32, dependencies: Vec<AssetId>, payload_len: u64 }
payload: postcard-serialized metadata + raw aligned blobs (vertex/index buffers, PCM...)
```

`TypePathHash` is FNV-1a of the type path with the engine's crate names in their spelling from before
the rename to Regia Engine (ADR-1429), so tags written by any release stay valid.

Textures are cooked to **KTX2** (inside the payload) so tools can inspect them. Meshes use a custom
layout (§ 7). Each runtime crate defines its own cooked types and loader; the pipeline crate writes them.

## 4a. Content formats and the freeze schedule
Game assets (a partner game) are produced **in parallel** with the engine, mostly by generators. To stop that work
from being thrown away:

| Format | Kind | Usable for production from |
|---|---|---|
| glTF 2.0 (`.glb`/`.gltf`, metallic-roughness PBR, skins, animations) | neutral source | now |
| PNG/TGA/EXR/HDR textures, 16-bit PNG heightfields | neutral source | now |
| WAV (48 kHz) / OGG / FLAC audio | neutral source | now |
| TTF/OTF fonts | neutral source | now |
| `.meta` (ids, import settings, provenance; v2 adds the importer setting `lossless_clips`, v1 migrates with it off, ADR-7819; v3 stores fracture bias, clustering, `support_box` and `sites` inside settings, v2 migrates without the latter two, ADR-10405, ADR-10569; v4 adds `lossless_clip_names` and `BvhRetarget.setup` inside BVH settings, v3 migrates without the names, ADR-13956, ADR-14068; v5 adds static-mesh `attach_points`, v4 migrates without them, ADR-16599, [`docs/formats/meta.md`](../formats/meta.md)) | Regia Engine | M4 (v2 since v0.5.x; v3 in v0.8 format batch 3; v4 in v0.9.1; v5 after it) |
| `.material.ron` (standard + layered material; v2 hard surface, v3 glTF glass/IOR/emission strength, ADR-074; v4 thin film, ADR-1977; v5 weather response, ADR-2032; v6 subsurface scattering, ADR-2049; v7 transmission roughness, ADR-2075; v8 specular and sheen, ADR-14859; v9 physical tile size, card maps, mesh blend width, silhouette parallax, weathering and bent normal, ADR-15797, ADR-16524, ADR-16683, ADR-16670) | Regia Engine | M4 (layers final in M5) |
| `.prefab.ron`, `.level.ron` (scene format v14 since ADR-10079: `LevelTerrain::sample_layout`, `VertexCentered` (the default) or `CellCentered` terrain samples, v13 levels migrate `VertexCentered` (number-only, the same heights); v13 since ADR-2860: `LevelLook::captures`, the level names its local reflection capture bake, and the saved `LocalCapture` component; v12 levels migrate naming none; v12 since ADR-2411: `LevelSettings::terrain`, [`docs/formats/scene-files.md`](../formats/scene-files.md)) | Regia Engine | M6 |
| `.ui.ron` (v2 since v0.1.29: menu widgets, built-in v1 migrator, ADR-1381; v4: text effects, built-in v3 step, ADR-2045; v5: `backdrop_blur`, built-in v4 step, ADR-2129; v6: `repeat`, `converter`, built-in v5 step, ADR-2489; v7: `group_opacity`, `clip_shape`, `mask`, built-in v6 step, ADR-2866; v8: components `component`, `use`, `params`, `bind_root`, `slots`, `slot`, built-in v7 step, ADR-3147; v9: `image`/`mask` named by `asset` or `icon`, `nine_slice`, built-in v8 step, ADR-3148), `UiTheme`, `.ftl` localization | Regia Engine | M7 |
| `.theme.ron` (UI themes: tokens, `extends` chain, widget types and variations; v0 = the pre-v1 `UiTheme` shape, migrated; [`docs/formats/theme-ron.md`](../formats/theme-ron.md), ADR-274, ADR-277, ADR-290) | Regia Engine | v0.1.24; v1 frozen with work item D6 (ADR-290) |
| `.uisettings.ron` (the project's UI settings at `assets/ui/project.uisettings.ron`: DPI curve, layer budget; [`docs/formats/uisettings-ron.md`](../formats/uisettings-ron.md), ADR-2866) | Regia Engine | v0.1.28 |
| `.audiopatch.ron`, `SoundCue`, music stem metadata (`.cue.ron` v2 since v0.1.24: `version` field, migrator from the versionless v1, ADR-272; v3 since integ/v028 adds the sound `caption`, v1 and v2 migrate, ADR-1697; v4 adds the steal policy `Random`, v1 to v3 migrate, ADR-16443; `.music.ron` v2 adds `version`, `segment_bars`, `stingers` and `transitions`, the versionless v1 migrates, ADR-2517, [`docs/formats/music-ron.md`](../formats/music-ron.md)) | Regia Engine | M8 |
| `.animgraph.ron` (v2 inertialized transitions, ADR-203; v3 montage `Slot`, ADR-1870; v4 `ChainIK`, `BodyAim`, `StrideWarp`, `OrientationWarp`, ADR-8475, ADR-8540; v5 `FullBodyIk` and `HandGrip`, format batch 3, the 4 → 5 migrator only bumps the version, ADR-10498; corpus `animgraph/v5.animgraph.ron`) | Regia Engine | M12 |
| terrain layer/scatter rules | Regia Engine | M13 |
| `.vfx.ron` | Regia Engine | M14 |
| `.shots.ron` (camera paths and shot sequences: cuts, fades, FOV and depth-of-field tracks, [`docs/formats/shots-ron.md`](../formats/shots-ron.md)) | Regia Engine | v0.1.22 |
| `.seq.ron` (the sequencer timeline: one master clock of tracks animating a named target's property — float/vec3/bool keys with Bezier tangents — animation-clip, audio (flat or spatial, with a voice time scale, Doppler, occlusion and a pitch-preserving mode), sub-sequence (once or looping) and video sections, event-channel keys, a per-track lock, and markers, spawnable bindings that name a prefab and `restore_on_stop`; v7, v1 to v6 migrate (v4 → v5 turns Doppler off on spatial sections; v5 → v6 adds `Event` keys and `Track::locked`; v6 → v7 adds the optional explicit `length`, ADR-12509), [`docs/formats/seq-ron.md`](../formats/seq-ron.md), ADR-1507, ADR-1880, ADR-2405, ADR-2862, ADR-2948, ADR-3197) | Regia Engine | v0.3.x (data model frozen; the full sequencer is v0.4.0) |
| cooked mesh (`regia_asset::CookedMesh`; v2 skin, `COLOR_0` and sparse morph blocks, ADR-226; v3 `skin_influences` byte, 4 default or 8 opt-in, migrator v1/v2 → v3, ADR-1622; v4 optional `stream_uv1` (`TEXCOORD_1` as `f32x2` LE bytes, ADR-16579) and then optional `deform_weights` block (`unorm8` per vertex from glTF `_DEFORM`, empty = absent, ADR-15400), both in the one version step (ADR-16983), and an optional trailing `stream_curvature` (`CURVATURE`) folded into the same step (ADR-16822), migrator v1/v2/v3 → v4; [`docs/formats/cooked-mesh.md`](../formats/cooked-mesh.md), [`docs/formats/mesh-curvature.md`](../formats/mesh-curvature.md)) | Regia Engine (cooked) | batch v020 |
| cooked model (`regia_asset::CookedModel`, the glTF `model` sub-asset: parts with mesh, material and node name; v2 adds the node table (local and world matrices, parent) and each part's `node_index`, vertices still baked, migrator v1 → v2 with the table empty, ADR-13214; [`docs/formats/cooked-model.md`](../formats/cooked-model.md)) | Regia Engine (cooked) | v0.8.2 (v2 frozen on merge) |
| lightmap (`.flmap`, `regia_asset::lightmap`; v5: RGB9E5, BC6H or ASTC 4×4 HDR atlas, coverage, per-entry UV2 unwrap, optional RGBA8 directions, entry keys and seam figures, optional per-entry clusters, denoise record; v1 to v4 migrate, ADR-860, ADR-1556, ADR-2024, ADR-2107, ADR-2314, [`docs/formats/lightmap.md`](../formats/lightmap.md)) | Regia Engine (baked) | v0.3.0 (versioned and migrated from v1 on) |
| post volume (the reflected `PostVolume` component inside `.level.ron` / `.prefab.ron`; v4 since ADR-15276 (optional photographic overrides; the tone curve `None` is folded into the same version, ADR-16927; corpus `post-volume/v4.ron` and `v4-tonemap-none.ron`), v3 ADR-2323 (convex-hull shape and optional `lut`), v2 ADR-1863 (optional lens overrides), v1 ADR-1464; older versions read unchanged, [`docs/formats/post-volume-v4.md`](../formats/post-volume-v4.md)) | Regia Engine | v0.1.28 |
| `.render_job.ron` (a sequence-driven render-out request: takes by frames, seconds, markers or shots, path tokens, cuts, output settings, a pre-roll cap, a sequence binding table, encoder settings, a product to draw, and the camera, exposure and setup calls of the run; `regia_agent::render_job`, v5, older versions migrate, ADR-1616, ADR-1880, ADR-3369, ADR-2757, ADR-17263, [`docs/formats/render-job-ron.md`](../formats/render-job-ron.md)) | Regia Engine | v0.3.x |
| `.shot.ron` (a list of look-review shots for `seeing.capture_plate`: camera pose or named camera, time of day, profile, size, warm-up, AOVs; `regia_agent::shot_list`, v1, ADR-2463, [`docs/formats/shot-ron.md`](../formats/shot-ron.md)) | Regia Engine | v0.1.28 |
| `.destructible.ron` (destruction level 2 chunk asset: chunks, bonds, material; v1, ADR-1597; v2 adds optional structural load and falling sections with a v1 migrator, ADR-2734, [`docs/formats/destructible.md`](../formats/destructible.md)) | Regia Engine | v0.1.28 (v1 frozen on merge; v2 frozen on merge) |
| `.destructionfx.ron` (destruction effects table: `fx_tag` → sound cue, VFX system, decal, caps; v1, ADR-2734, [`docs/formats/destructionfx-ron.md`](../formats/destructionfx-ron.md)) | Regia Engine | v0.1.28 (v1 frozen on merge) |
| `.fracture.ron` (pre-fractured chunk sets: chunks, joints, render meshes with normals, UVs and tangents; v2 adds the render meshes, v1 migrates, ADR-1567, ADR-1967, [`docs/formats/fracture.md`](../formats/fracture.md)) | Regia Engine | v0.1.28 (v2 frozen on merge) |
| `.vehicle.ron` (vehicle configuration: chassis, drive limits, ray layers, wheels with their tire model, drivetrain, anti-roll, aero, aids; v3, ADR-2301, ADR-2598, ADR-2719, [`docs/formats/vehicle.md`](../formats/vehicle.md)) | Regia Engine | v0.1.28 (v3; v1 and v2 load through the migrator) |
| `.aircraft.ron` (aircraft configuration: mass, panels, engines, gear, the effects of ADR-16843 and the load source with its outer shape and overrides; v2, ADR-3374, ADR-16843, ADR-16987, [`docs/formats/aircraft-ron.md`](../formats/aircraft-ron.md)) | Regia Engine | batch 5 (v2; v1 loads through the migrator) |
| `.vehicle-snapshot.ron` (one vehicle's saved state: chassis, rapier's wheel records, drivetrain, slip tires and transient history; v2, v1 migrates, ADR-3080/4590, [`docs/formats/vehicle-snapshot.md`](../formats/vehicle-snapshot.md)) | Regia Engine | v0.1.28 |
| `.physmat.ron` (physics material: friction, restitution, combine rules, density; colliders name it with `PhysicsMaterialRef`; v1, ADR-2424, [`docs/formats/physmat.md`](../formats/physmat.md)) | Regia Engine | v0.1.28 (v1 frozen on merge) |
| cooked convex hull set (`FCHS` sub-asset `collision/<node>/primitive_<i>` inside a cooked `.fckd`, from the glTF setting `collision: ConvexDecomposition`; derived data, registered as `hull-set` with a layout fingerprint; v1, ADR-2301, [`docs/formats/hull-set.md`](../formats/hull-set.md)) | Regia Engine (cooked) | v0.1.28 (v1 frozen on merge) |
| `.statetree.ron` (AI state trees; v2 adds enter sets, holds, ambient tasks and includes, v1 migrates by rewriting the version, ADR-1639, [`docs/formats/statetree-ron.md`](../formats/statetree-ron.md)) | Regia Engine | v0.1.28 |
| `.smartobject.ron` (smart object definition: activity tags, rules, conditions, behaviors, slots and entrances; v1, ADR-1638, [`docs/formats/smartobject-ron.md`](../formats/smartobject-ron.md)) | Regia Engine | v0.1.28 (v1 frozen on merge) |
| `.utility.ron` (utility AI definition: actions, considerations with response curves, weights, momentum, cooldowns, selection and seed; v1, ADR-2565, [`docs/formats/utility-ron.md`](../formats/utility-ron.md)) | Regia Engine | v0.1.28 (v1 frozen on merge) |
| `.slots.ron` (skeleton slot table: montage slot names and masks; v1, ADR-1644, [`docs/formats/slots-ron.md`](../formats/slots-ron.md)) | Regia Engine | v0.1.28 (v1 frozen on merge) |
| `.montagevar.ron` (montage variant: per-segment clip overrides of a parent montage; v1, ADR-1644, [`docs/formats/montage-variant-ron.md`](../formats/montage-variant-ron.md)) | Regia Engine | v0.1.28 (v1 frozen on merge) |
| `.camera.ron` (data-driven gameplay camera: parameters, input slots, rigs, transitions, director; v1, ADR-1637, [`docs/formats/camera-ron.md`](../formats/camera-ron.md)) | Regia Engine | v0.1.28 (v1 frozen on merge) |
| `config/weather.ron` (the project's weather: effects, presets, model numbers; v2, v1 migrates by rewriting `format_version`, ADR-1847, ADR-16458, [`docs/formats/weather-ron.md`](../formats/weather-ron.md)) | Regia Engine | v0.2.x (v1 frozen on merge) |
| `config/voice_chat.ron` (voice chat project settings: quality, mode, jitter, processing, VAD, channels; v1, ADR-1647, [`docs/formats/voice-chat-ron.md`](../formats/voice-chat-ron.md)) | Regia Engine | v0.1.28 (v1 frozen on merge) |
| `.pgraph.ron`, `.pgvar.ron`, `.pgout` (procedural graphs, graph variants and baked outputs; the `ProcGenerator`, `InstancedMeshSet` and `PaintedPoints` components inside `.level.ron`; v1 each, ADR-1640, specs 62, 63, 67; the agent page [`book/agents/procgen.md`](../../book/agents/procgen.md)); `.pgout` and `ProcGenerator` are v2 since integ/v028 (spec 66 tiles: cell table with tier and cell hash, `ProcGenerator::tiles`; v1 migrates, ADR-1875); `.pgout` is v3 since ADR-2003 (generated meshes, terrain edits, road decals; v1 and v2 migrate) | Regia Engine | v0.1.28 (v1 frozen on merge) |
| content manifest and chunk map (spec 40, v1 each, ADR-1667, [`docs/formats/content-manifest.md`](../formats/content-manifest.md)), install record `content-state.ron` (`content-state` v1, its own check-formats row since ADR-7236, [`docs/formats/content-state.md`](../formats/content-state.md)); `.level.d/` per-entity level directories and `.layers.ron` layer definitions (spec 37, v1 each, ADR-1667, [`docs/formats/level-dir.md`](../formats/level-dir.md), [`docs/formats/layers-ron.md`](../formats/layers-ron.md)) | Regia Engine | v0.1.28 (v1 frozen on merge) |
| chunk reason table `chunk-why.bin` and chunk host record `content-host.ron` (spec 40, v1 each, derived data, ADR-1876, [`docs/formats/chunk-why.md`](../formats/chunk-why.md), [`docs/formats/content-host.md`](../formats/content-host.md)) | Regia Engine | v0.1.28 (v1 frozen on merge) |
| functional tests: the `FunctionalTest` component in `.level.ron`, `.functest.ron` scripts, `<level>.expected.ron` and the `TestReport` JSON (spec 41, v1 each, ADR-1673, [`docs/formats/functional-test.md`](../formats/functional-test.md), [`docs/formats/functest-ron.md`](../formats/functest-ron.md), [`docs/formats/expected-ron.md`](../formats/expected-ron.md), [`docs/formats/test-report.md`](../formats/test-report.md)) | Regia Engine | v0.1.28 (v1 frozen on merge) |
| `.curves.ron` and `.chooser.ron` (curve tables and choosers, spec 51, v1 each, [`docs/formats/curve-table-ron.md`](../formats/curve-table-ron.md), [`docs/formats/chooser-ron.md`](../formats/chooser-ron.md)); `.attrs.ron`, `.effect.ron`, `.ability.ron` (attributes, effects, abilities, spec 53, v1 each, [`docs/formats/attrs-ron.md`](../formats/attrs-ron.md), [`docs/formats/effect-ron.md`](../formats/effect-ron.md), [`docs/formats/ability-ron.md`](../formats/ability-ron.md)); registered by ADR-1695 | Regia Engine | v0.1.28 (v1 frozen on merge) |
| cooked curve tables and choosers (pak entries, cooked v1 each, a cache cooked again at another version, ADR-2012, [`docs/formats/curve-table-ron.md`](../formats/curve-table-ron.md), [`docs/formats/chooser-ron.md`](../formats/chooser-ron.md)) | Regia Engine | v0.1.28 (v1 frozen on merge) |
| `.ragdoll.ron` (ragdoll profile: simulated bones, joint limits, facing axis; v1, ADR-1693, [`docs/formats/ragdoll-ron.md`](../formats/ragdoll-ron.md)) | Regia Engine | v0.1.28 (v1 frozen on merge) |
| `Spline` and `Shape` components in `.level.ron`, `.road.ron` road profiles and the `RoadOf` component (spec 64, v1 each, ADR-1664, [`book/agents/splines.md`](../../book/agents/splines.md)); registered by ADR-1875 | Regia Engine | v0.1.28 (v1 frozen on merge) |
| `.biome.ron` and the `BiomeArea` component (spec 65, v1 each, ADR-1665, [`docs/formats/biome-ron.md`](../formats/biome-ron.md)); `<name>.plants.ron` plant variant index and the `ProcGenAnchor` component (specs 68 and 66, v1 each, ADR-1666) | Regia Engine | v0.1.28 (v1 frozen on merge) |
| `.conv.ron`, `speakers.ron`, `conversation.ron` and `cue_events.ron` (conversations and captions, spec 56, v1 each, ADR-1697, [`docs/formats/conversation-ron.md`](../formats/conversation-ron.md)) | Regia Engine | v0.1.28 (v1 frozen on merge) |
| `.video.ron` and `.videolist.ron` (video sources and playlists, spec 50, v1 each, ADR-1670, [`book/agents/video-playback.md`](../../book/agents/video-playback.md)) | Regia Engine | v0.1.28 (v1 frozen on merge) |
| `.spatialquery.ron` (AI spatial queries, spec 33; v2 adds the `Custom` generator and test, v1 migrates by rewriting the version, ADR-1674, ADR-2709, [`book/agents/spatial-queries.md`](../../book/agents/spatial-queries.md)); registered by ADR-1875 | Regia Engine | v0.1.28 (v1 frozen on merge) |
| `.navlinks.ron` (authored off-mesh links: ends, direction, kind, user id, snap radius, cost scale, filter flags, enable switch, traversal time; v1, ADR-1821, [`docs/formats/navlinks-ron.md`](../formats/navlinks-ron.md)) | Regia Engine | v0.1.28 (v1 frozen on merge) |
| `.navlanes.ron` (authored crowd lanes: centre line, width, speed limit, filter flags, user id, next lanes; v1, ADR-1934, [`docs/formats/navlanes-ron.md`](../formats/navlanes-ron.md)) | Regia Engine | v0.1.28 (v1 frozen on merge) |
| `.motiondb.ron` (motion-matching database sources, spec 52 § 4; v2 adds contact labels and the `foot_contact` / `foot_phase` weights, v1 migrates by rewriting `format_version`, ADR-1831, ADR-2858, [`book/agents/motion-matching.md`](../../book/agents/motion-matching.md), [`docs/formats/motiondb-ron.md`](../formats/motiondb-ron.md)) | Regia Engine | v0.1.28 (v2; v1 loads through the migrator) |
| `.retarget.ron` (retarget setups, spec 85, v1, ADR-1857; v2 since v0.6.0: IK goals at retarget bake, `migrate_retarget`, ADR-8476; no step in format batch 2; v3 in batch 5: optional `solver` and `foot_plant`, ADR-16900) | Regia Engine | v0.1.28 (v1 frozen on merge); v0.6.0 (v2) |
| `.autotile.ron` (2D auto-tiling rules, spec 86, v1, ADR-1889) | Regia Engine | v0.1.28 (v1 frozen on merge) |
| `luamod.ron` (a Lua mod's manifest, spec 84, v1, ADR-1751) | Regia Engine | v0.1.28 (v1 frozen on merge) |
| `.regiademo` (demo recording, RON; v2 adds per-step input timestamps, v1 migrates, [`docs/formats/regiademo.md`](../formats/regiademo.md)) and `.frec` (the same record as a binary match record with a CRC, v1, [`docs/formats/frec.md`](../formats/frec.md)); user data written by games, registered by ADR-1878 (RR-7) | Regia Engine | v0.1.28 (frozen on merge) |
| `loudness.ron` (loudness table: measured loudness and normalization gain per sound; a cook output, derived data; v1, ADR-1855, [`docs/formats/loudness-ron.md`](../formats/loudness-ron.md)) | Regia Engine | v0.5.0 (v1 first) |
| `<map>.scatterpaint.bin` (painted mesh instances, per class and tile; magic `RSPT`, v1, ADR-1936, [`docs/formats/terrain.md`](../formats/terrain.md) § 10) | Regia Engine | v0.1.28 (v1 frozen on merge) |
| `luastate` (Lua mod state, a section inside a save file, spec 84 § 11, v2 adds optional `mount` so a Workshop item restores its own entry, v1 migrates with mount absent, ADR-1943, ADR-10405, [`book/agents/lua-mods.md`](../../book/agents/lua-mods.md)) | Regia Engine | v0.1.28 (v1 frozen on merge; v2 in v0.8 format batch 3) |
| `.texpack.ron` (channel-pack recipe: up to four source images, each output channel a source channel or a constant; v1, ADR-3090, [`docs/formats/texpack-ron.md`](../formats/texpack-ron.md)) | Regia Engine | v0.1.28 (v1 frozen on merge) |
| `config/net.ron` (`net-settings`: network settings, spec 70-77 and 89; v1; registered by ADR-2316, [`docs/formats/net-ron.md`](../formats/net-ron.md)) | Regia Engine | v0.2.x (frozen on merge) |
| `.netprofile.ron` (`netprofile`: replication profiles, spec 75; v1; registered by ADR-2316; v2 adds the optional `extrapolation_gate_m`, v1 migrates with the gate off, ADR-8522, [`docs/formats/netprofile-ron.md`](../formats/netprofile-ron.md)) | Regia Engine | v0.2.x (frozen on merge) |
| `server.toml` (`server-toml`: dedicated server configuration, spec 76; hashed from `SERVER_TOML_KEYS`; v1 when registered, v4 since v0.6.0 (the v4 row below), v5 adds the optional `[net] port_mapping` (ADR-15967; v1 to v4 load through the migrator; corpus `server-toml/v5.ron`); registered by ADR-2316, [`docs/formats/server-toml.md`](../formats/server-toml.md)) | Regia Engine | v0.2.x (frozen on merge) |
| `bans.ron` (`bans`: the server ban list, spec 77 § 7.3; v1; registered by ADR-2316, [`docs/formats/bans-ron.md`](../formats/bans-ron.md)) | Regia Engine | v0.2.x (frozen on merge) |
| `net-manifest.ron` (`net-manifest`: the connect-time content manifest, spec 77; v1; registered by ADR-2316, [`docs/formats/net-manifest-ron.md`](../formats/net-manifest-ron.md)) | Regia Engine | v0.2.x (frozen on merge) |
| `server.key` (`server-key`: a dedicated server's key pair, machine-local; v1; registered by ADR-2316, [`docs/formats/server-key.md`](../formats/server-key.md)) | Regia Engine | v0.2.x (frozen on merge) |
| `*.siminput.ron` (`siminput`: simulated-client inputs, dev only, spec 77 § 10.3; v1; registered by ADR-2316, [`docs/formats/siminput-ron.md`](../formats/siminput-ron.md)) | Regia Engine | v0.2.x (frozen on merge) |
| Lobby keys (`lobby-keys`: the engine's `regia.*` lobby data, spec 89 § 4; layout v2 since ADR-8897 (optional `regia.mode` and `regia.playlist`; v1 reads unchanged), v1 registered by ADR-2316, not a file, no `upgrade-project` entry, [`docs/formats/lobby-keys.md`](../formats/lobby-keys.md)) | Regia Engine | v0.2.x (frozen on merge) |
| `config/xr.ron` (`xr-config`: XR settings, spec 58 § 4.1; v1; registered by ADR-2316, [`docs/formats/xr-config-ron.md`](../formats/xr-config-ron.md)) | Regia Engine | v0.2.x (frozen on merge) |
| `assets/xr/actions.xr.ron` (`xr-actions`: the XR action manifest, spec 58; v1; registered by ADR-2316, [`docs/formats/xr-actions-ron.md`](../formats/xr-actions-ron.md)) | Regia Engine | v0.2.x (frozen on merge) |
| `*.xrsim.ron` (`xrsim`: XR simulator scripts, spec 58; v1; registered by ADR-2316, [`docs/formats/xrsim-ron.md`](../formats/xrsim-ron.md)) | Regia Engine | v0.2.x (frozen on merge) |
| `regia-engine.release.ron` (`engine-release`: the packaged engine release manifest, spec 94 § 4.1; v1; registered by ADR-2316, [`docs/formats/engine-release-ron.md`](../formats/engine-release-ron.md)) | Regia Engine | v0.2.x (frozen on merge) |
| `.session.ron` (`session`: the session harness file, spec 41 § 2.8; v2, v1 migrates by a version rewrite, ADR-2137; registered by ADR-2316, [`docs/formats/session-ron.md`](../formats/session-ron.md)) | Regia Engine | v0.2.x (frozen on merge) |
| `config/validation.ron` (`validation`: asset validation rules, spec 32 §§ 4.4 and 14; v2 adds optional `write_check`, v1 migrates by rewriting the version, ADR-16449; v1 registered by ADR-2316, [`docs/formats/validation-ron.md`](../formats/validation-ron.md)) | Regia Engine | v0.2.x (v1 frozen on merge; v2 in v0.9) |
| `.uianim.ron` (`uianim`: UI animation libraries, ADR-1842; v1, a file without `format_version` reads as v1; registered by ADR-2316, [`docs/formats/uianim-ron.md`](../formats/uianim-ron.md)) | Regia Engine | v0.2.x (frozen on merge) |
| `.table.ron` (`data-table`: data-table sources, ADR-1466; v1, v0 bare lists migrate; the cooked form is `data-table-cooked`; registered by ADR-2316, [`docs/formats/data-table-ron.md`](../formats/data-table-ron.md)) | Regia Engine | v0.2.x (frozen on merge) |
| `config/asset_tags.ron` (`asset-tags`: asset tag rules, ADR-1466; v1; registered by ADR-2316, [`docs/formats/asset-tags-ron.md`](../formats/asset-tags-ron.md)) | Regia Engine | v0.2.x (frozen on merge) |
| `assets/.redirects.ron` and the reserved redirect entry of a pak (`asset-redirects`: old asset paths recorded by moves, ADR-14445; v1; [`docs/formats/asset-redirects-ron.md`](../formats/asset-redirects-ron.md)) | Regia Engine | v0.9.x (frozen on merge) |
| `config/media_catalog.ron` (`media-catalog`: watched folders and the path, content key and size of each media file under them, ADR-16868; v1; [`docs/formats/media-catalog-ron.md`](../formats/media-catalog-ron.md)) | Regia Engine | v0.9.x (format batch 4, frozen on merge) |
| `config/asset_collections.ron` and the personal `.regia/asset_collections.ron` (`asset-collections`: Content Browser collections, favorite folders, folder colors and browser settings, ADR-7759; v2 adds nested, colored collections and v1 migrates by a version rewrite, ADR-14936; [`docs/formats/asset-collections-ron.md`](../formats/asset-collections-ron.md)) | Regia Engine | v0.6.x (frozen on merge) |
| `config/import_presets.ron` (`import-presets`: named importer settings presets per importer kind, ADR-7904; v1; [`docs/formats/import-presets-ron.md`](../formats/import-presets-ron.md)) | Regia Engine | v0.6.x (frozen on merge) |
| `asset_registry.bin`, `<pak>.registry.bin` (`asset-registry`: the cooked asset registry, a cook output; v1; registered by ADR-2316, [`docs/formats/asset-tags-ron.md`](../formats/asset-tags-ron.md)) | Regia Engine | v0.2.x (frozen on merge) |
| `input_overrides.ron` and `input_profiles/<name>.ron` (`input-overrides`: rebound bindings; v4, v1–v3 read as subsets; registered by ADR-2316, [`docs/formats/input-overrides-ron.md`](../formats/input-overrides-ron.md)) | Regia Engine | v0.2.x (frozen on merge) |
| `permutations.json` (`permutations`: the cooked shader-permutation list, ADR-2026, a cook output; v1; registered by ADR-2316, [`docs/formats/permutations.md`](../formats/permutations.md)) | Regia Engine | v0.2.x (frozen on merge) |
| `<id>.convc` (`convc`: cooked conversations, spec 56 § 4.3, a cook output; v1; registered by ADR-2316, [`docs/formats/convc.md`](../formats/convc.md)) | Regia Engine | v0.2.x (frozen on merge) |
| `.fcap` (`fcap`: a level's local reflection capture bake, binary with a CRC, named by `LevelLook::captures`; v1, ADR-2860, [`docs/formats/fcap.md`](../formats/fcap.md)) | Regia Engine (baked) | v0.1.28 (v1 frozen on merge) |
| `.bt.ron` (`bt`: behavior tree definitions; no version field, v1 by `BT_FORMAT_VERSION`; registered by ADR-2316, [`docs/formats/bt-ron.md`](../formats/bt-ron.md)) | Regia Engine | v0.2.x (frozen on merge) |
| The cooked nav cell (`nav-cell`: inside a cell blob, ADR-1934; hashed from `NAV_CELL_LAYOUT`; v2 since ADR-2589 (per-tile links; v1 loads in the loader), not a file, no `upgrade-project` entry; registered by ADR-2316, [`docs/formats/nav-cell.md`](../formats/nav-cell.md)) | Regia Engine | v0.2.x (frozen on merge) |
| `<map>.weights.bin` (`terrain-weights`: painted terrain layer weights; postcard, v1; registered by ADR-2316, [`docs/formats/terrain-weights.md`](../formats/terrain-weights.md)) | Regia Engine | v0.2.x (frozen on merge) |
| `<map>.grassdensity.bin` (`grass-density`: the painted grass density, one 8-bit multiplier per texel over the map; postcard, v1, ADR-2411, [`docs/formats/grass-density.md`](../formats/grass-density.md)) | Regia Engine | v0.4.0 (v1 frozen on merge) |
| `.variant.ron` (prefab variants: a base prefab id and the edits that make the variant; v2 (v1 to v2 adds the optional override `via`, ADR-12507), `prefab-variant` in `check-formats`, ADR-2323, `docs/specs/83-prefab-profiler-volumes.md` § 2.3, [`docs/formats/prefab-variant-v1.md`](../formats/prefab-variant-v1.md)) | Regia Engine | v0.3.x |
| lens effects (the reflected `LensEffects` component inside `.level.ron` / `.prefab.ron`; v1, `lens-effects` in `check-formats`, ADR-3196, [`docs/formats/lens-effects-v1.md`](../formats/lens-effects-v1.md)) | Regia Engine | v0.3.x |
| mesh paint (the reflected `MeshPaint` component inside `.level.ron` / `.prefab.ron`; v1 adds `format_version` and the per-vertex position samples, `mesh-paint` in `check-formats`, ADR-16676, [`docs/formats/mesh-paint-v1.md`](../formats/mesh-paint-v1.md)) | Regia Engine | v0.9.2 |
| physical camera (the reflected `PhysicalCamera` component inside `.level.ron` / `.prefab.ron`; v1, `physical-camera` in `check-formats`, ADR-2323, [`docs/formats/physical-camera-v1.md`](../formats/physical-camera-v1.md)) | Regia Engine | v0.3.x |
| `.rprof.json` (profile captures; diagnostics, never loaded by the engine; v2 since ADR-7325 (the optional per-thread timeline; v0 and v1 read as v2), `profile-capture` in `check-formats`, ADR-2323, [`docs/formats/profile-capture-v2.md`](../formats/profile-capture-v2.md)) | Regia Engine | v0.3.x |
| Product viewer package (`manifest.json` of `regia.viewer_package/1` plus `mesh.rvm`, magic `RVM1`: quantized meshes, recipe, option data, material entries, BLAKE3 hashes; cooked data with no migrator, re-cooked on a version change; v1, ADR-2540, [`docs/formats/viewer-package.md`](../formats/viewer-package.md)) | Regia Engine (cooked) | v0.1.28 (v1 frozen on merge) |
| cooked voxel far proxy (`FVOX` sub-asset `voxels/<node>/primitive_<i>` inside a cooked `.fckd`, from the glTF setting `voxel_far: Some((resolution))`; derived data, recooked on a version change, registered as `voxel-far` with a layout fingerprint; v2 adds a sub-voxel box per voxel, v3 a sampled box error per level, v4 a coverage estimate per level, v1 to v3 still load and `regia upgrade-project` rewrites them, ADR-2445, ADR-2655, ADR-3108, ADR-3227, [`docs/formats/voxel-far.md`](../formats/voxel-far.md)) | Regia Engine (cooked) | v0.1.28 (v4 frozen on merge) |
| `.kind.ron` (entity kind declaration: name, icon, color, description, category, required component type paths, optional code marker; v1, ADR-2488, [`docs/formats/kind-ron.md`](../formats/kind-ron.md)) | Regia Engine | v0.1.28 (v1 frozen on merge) |
| `.ambience.ron` (`ambience`: an ambience, looping beds plus seeded random one-shots; v1, `version` field, `ambience` in `check-formats`, validated by the cook, `upgrade-project` leaves v1 as is; ADR-2721, [`docs/formats/ambience-ron.md`](../formats/ambience-ron.md)) | Regia Engine | v0.2.x (frozen on merge) |
| traversal components (the reflected `TraversalSettings`, `Ladder` and `TraversalJumpPoint` components inside `.level.ron` / `.prefab.ron`; each v1, `traversal-settings`, `traversal-ladder` and `traversal-jump-point` in `check-formats`, ADR-2971, [`docs/formats/traversal-settings.md`](../formats/traversal-settings.md), [`traversal-ladder.md`](../formats/traversal-ladder.md), [`traversal-jump-point.md`](../formats/traversal-jump-point.md)) | Regia Engine | v0.2.x (v1 frozen on merge) |
| `.logic.ron` (logic graph: event → condition → action rules, locals, timer seed; v1, the sequence/net/input arms and world scopes parse but fail compile until phase 3, spec 102, ADR-7201, [`docs/formats/logic-ron.md`](../formats/logic-ron.md)) | Regia Engine | v0.1.28 |
| `.glyphs.ron` (the project's button-prompt glyphs at `assets/input/project.glyphs.ron`: glyph per action per device family; [`docs/formats/input-glyphs-ron.md`](../formats/input-glyphs-ron.md), ADR-7070) | Regia Engine | v0.1.28 |
| `<user config>/regia/editor_prefs.ron` (`editor-prefs`: editor preferences, the editor's own file; v1; registered by ADR-7902 through `regia_core::editor_formats`, [`docs/formats/editor-prefs-ron.md`](../formats/editor-prefs-ron.md)) | Regia Engine (editor) | v0.6.x (frozen on merge) |
| `<user config>/regia/editor_keymap.ron` (`editor-keymap`: editor shortcuts, the editor's own file; v2 since ADR-16754 (optional `mouse` map; v1 migrates by a version rewrite); registered by ADR-7902 through `regia_core::editor_formats`, [`docs/formats/editor-keymap-ron.md`](../formats/editor-keymap-ron.md)) | Regia Engine (editor) | v0.6.x (frozen on merge) |
| `editor_layout.ron` (user default), `.regia/editor_layout.ron`, `layouts/<name>.editor_layout.ron` (`editor-layout`: dock layouts and named layouts, the editor's own file; v5, v1 to v4 migrate by a version rewrite (v2 added `floating`, v3 panel instances, v4 `utility:<id>` utility panel tabs, ADR-12507; v5 closed tabs, the grid, the motion-database window and pinned Inspectors, ADR-15815); registered by ADR-7902 through `regia_core::editor_formats`, [`docs/formats/editor-layout-ron.md`](../formats/editor-layout-ron.md)) | Regia Engine (editor) | v0.6.x (frozen on merge) |
| `<user config>/regia/editor_window_state.ron` (`editor-window-state`: the main window and open documents per project, the editor's own file; v1; registered by ADR-7902 through `regia_core::editor_formats`, [`docs/formats/editor-window-state-ron.md`](../formats/editor-window-state-ron.md)) | Regia Engine (editor) | v0.6.x (frozen on merge) |
| `<user config>/regia/inspector_pins.ron` (`inspector-pins`: pinned Inspector fields, the editor's own file; v1; registered by ADR-7902 through `regia_core::editor_formats`, [`docs/formats/inspector-pins-ron.md`](../formats/inspector-pins-ron.md)) | Regia Engine (editor) | v0.6.x (frozen on merge) |
| `.regia/editor_profile.ron`, `profiles/<name>.editor_profile.ron` (`editor-profile`: editor feature profiles, the editor's own file; v1; registered by ADR-7902 through `regia_core::editor_formats`, [`docs/formats/editor-profile-ron.md`](../formats/editor-profile-ron.md)) | Regia Engine (editor) | v0.6.x (frozen on merge) |
| `.regia/editor_view.ron` (`editor-view-state`: per-project editor view state, the editor's own file; v2 since ADR-12507 (each level keeps its orthographic panes' cameras; migrator 1 -> 2 keeps the perspective camera); registered by ADR-7902 through `regia_core::editor_formats`, [`docs/formats/editor-view-state-ron.md`](../formats/editor-view-state-ron.md)) | Regia Engine (editor) | v0.6.x (frozen on merge) |
| `.regia/viewport_snap.ron` (`viewport-snap`: per-project gizmo snap steps, the editor's own file; v1; registered by ADR-7902 through `regia_core::editor_formats`, [`docs/formats/viewport-snap-ron.md`](../formats/viewport-snap-ron.md)) | Regia Engine (editor) | v0.6.x (frozen on merge) |
| `<user config>/regia/saved_searches.ron` (personal searches and palette favorites) and `config/saved_searches.ron` (shared) (`saved-searches`: universal-search saved searches, ADR-7766, the editor's own file; v1; registered by ADR-7902 through `regia_core::editor_formats`, [`docs/formats/saved-searches-ron.md`](../formats/saved-searches-ron.md)) | Regia Engine (editor) | v0.6.x (frozen on merge) |
| `config/render_layers.ron` (`render-layers`: the project's render layer names, ADR-13580, the editor's own file; v1; registered through `regia_core::editor_formats`, [`docs/formats/render-layers-ron.md`](../formats/render-layers-ron.md)) | Regia Engine (editor) | v0.9.x (frozen on merge) |
| `<user config>/regia/themes/<name>.editor_theme.ron` (`editor-theme`: saved editor themes, ADR-7838, the editor's own file; v1; registered by ADR-7902 through `regia_core::editor_formats`, [`docs/formats/editor-theme-ron.md`](../formats/editor-theme-ron.md)) | Regia Engine (editor) | v0.6.x (frozen on merge) |
| `.levelvariant.ron` (level variants: a base level id and only the differences, resolved by the loader, flattened by `regia package`; v2 (v1 to v2 adds the optional override `via`, ADR-12507), `level-variant` in `check-formats`, ADR-7823, [`docs/formats/level-variant-v1.md`](../formats/level-variant-v1.md)) | Regia Engine | v0.6.0 |
| `<map>.terrain.editlayers` (`terrain-editlayers`: non-destructive terrain edit layers, the base where a layer covers it and each layer's values in 64-sample chunks, plus per-layer material weights and an optional procgen target; postcard, v2, v1 migrates with empty weights and no target, ADR-7825, ADR-8381, [`docs/formats/terrain-editlayers.md`](../formats/terrain-editlayers.md); editor-only, the cooked map holds the flattened result) | Regia Engine | v0.6.0 (v2 frozen on merge) |
| `<map>.terrain.watercarves` (`terrain-watercarves`: the ground each water spline's carve owns, bottom first, with the heights below it; postcard, v1, ADR-16677, [`docs/formats/terrain-watercarves.md`](../formats/terrain-watercarves.md); editor-only, the cooked map holds the carved ground) | Regia Engine | v0.9.x (v1 frozen on merge) |
| `.tilepatterns.ron` (`tilepatterns`: the editor's saved tile patterns of one tileset, next to the tileset image; v1, `version` field, `tilepatterns` in `check-formats` and `regia upgrade-project`, [`docs/formats/tilepatterns-ron.md`](../formats/tilepatterns-ron.md), ADR-7853) | Regia Engine | v0.6.0 (v1 frozen on merge) |
| `<map>.meshlayers.ron` and `<map>.passages.ron` (`terrain-mesh-layers`: the mesh layers and world geometry source and the passage descriptions a `Passages` layer names; RON, v1, ADR-8112, spec 121 § 9.1, [`docs/formats/terrain.md`](../formats/terrain.md) § 12; `regia terrain passages import` converts a partner game's foreign `partner-tunnels/1`, which is never frozen) | Regia Engine | v0.6.0 (v1 frozen on merge) |
| `<map>.meshlayers` (`terrain-mesh-layers-cooked`: the cooked canonical world geometry in `i32` mm, its BLAKE3 `content_hash` the lockstep handshake compares, and the presentation section; postcard after the `RGML` magic, v1, ADR-8112, spec 121 § 9.2, [`docs/formats/terrain.md`](../formats/terrain.md) § 13; a cache: a mismatch recooks; v2 since v0.7: the canonical section's counts at a fixed width behind a hashed head, v1 migrates, ADR-8816) | Regia Engine | v0.6.0 (v1 frozen on merge; v2 in v0.7) |
| `<map>.detnav` (`nav-det-navmesh`: the deterministic navmesh a lockstep authority arms, `NVM2` + `u32` version, polygons with their links, canonical float bits; a partner game's cooked navmesh copied whole, enters at v2; ADR-8174, [`docs/formats/nav-det-navmesh.md`](../formats/nav-det-navmesh.md)) | Regia Engine | v0.6.0 (v2 frozen on merge) |
| `.formation.ron` (`ai-formation`: named formation slots relative to the anchor's facing, with role tags, a spacing scale and a fill order; v1, `format_version`, `ai-formation` in `check-formats` and `regia upgrade-project`, [`docs/formats/formation-ron.md`](../formats/formation-ron.md), ADR-8358) | Regia Engine | v0.6.x (v1 frozen on merge) |
| `.track.ron` (`key-track`: a scripted key track for `regia play-gate`; RON, v1, ADR-8403, [`docs/formats/key-track-ron.md`](../formats/key-track-ron.md); the version is read before the full parse and unknown fields are refused, ADR-8553) | Regia Engine | v0.6.0 (v1 frozen on merge) |
| `.contract.ron` (`delivery-contract`: per-class scale, axes, origin, LOD chain and triangle budgets, plus joints, required nodes, sockets, clips, materials, textures, footprint and socket clearance; v1, ADR-8401, ADR-8450, [`docs/formats/contract-ron.md`](../formats/contract-ron.md); must merge before the v0.6 freeze; unknown fields are refused, ADR-8553) | Regia Engine | v0.6.0 (v1 frozen on merge) |
| `.playlist.ron` (`playlist-ron`: dedicated-server playlist rows of map, mode and options; v1, ADR-8345, [`docs/formats/playlist-ron.md`](../formats/playlist-ron.md); `regia upgrade-project` recognizes it and refuses any other version; the version is read before the full parse, unknown fields and an empty `map_id` are refused, ADR-8553; v2 (format batch 2, ADR-10064): same shape, unknown fields inside `order` refused, the fingerprint covers the `order` variants and payloads; v1 loads as v2 and `regia upgrade-project` rewrites its version line; corpus `playlist-ron/v1.ron` and `v2.ron`; fuzz target `net.playlist_ron`) | Regia Engine | v0.6.0 (v1 frozen on merge); v0.7.0 (v2, batch 2) |
| `server.toml` v4 (`server-toml`: one v4 holds the silence policy `[net] interrupt_ms`, `timeout_ms`, `start_grace_ms` (ADR-7950), the optional `[net] mtu_probing` (ADR-8300) and the optional `levels.playlist`, exclusive with `levels.rotation` (ADR-8345) and the optional `[lockstep]` section (ADR-8558), folded into the unreleased v4 by ADR-8529, ADR-8553 and ADR-7724; v1, v2 and v3 still load and `regia upgrade-project` rewrites them to v4; corpus `server-toml/v4.ron`, `v4-playlist.ron` and `v4-lockstep.ron`, [`docs/formats/server-toml.md`](../formats/server-toml.md)) | Regia Engine | v0.6.0 (v4; v1–v3 load through the migrator) |
| `.assetids.ron` (`asset-ids`: the committed id of each source whose `.meta` is not in version control; v1, ADR-8460, [`docs/formats/assetids-ron.md`](../formats/assetids-ron.md); unknown fields refused, version read first; two rows equal under case folding are refused and an import refuses two sources on disk with one id, ADR-8553) | Regia Engine | v0.6.0 (v1 frozen on merge) |
| `*.desync.ron` (`desync`: the lockstep desync bundle, a diagnostic file, spec 120 § 7.6; v1; registered by ADR-8455, [`docs/formats/desync-ron.md`](../formats/desync-ron.md)) | Regia Engine | v0.6.x (frozen on merge) |
| cooked terrain index (`terrain-index`, `terrain/index` in a cooked map; postcard; v2 adds optional exact heights, holes and a photoreal material (ADR-8024) and then the count mapping (ADR-8471), one v2 (ADR-8619), v1 migrates; v3 (v0.7, ADR-8871) adds the source grid's Z spacing and valid-data mask, v1 and v2 migrate) and final heights (`terrain-final-heights`, `terrain/heights`, v1, ADR-8024; [`docs/formats/terrain.md`](../formats/terrain.md) § 14) | Regia Engine (cooked) | v0.6.0 (frozen on merge) |
| `config/audio.ron` (`audio-buses`: the project bus tree: buses with volume, mute, effect chain and post-fader sends, send buses, named snapshots; v0 = the versionless shape v0.5.0 shipped, migrated by inserting the version; v1 adds `version`, `snapshots` and the `Bypassed` effect, ADR-8105 (g), ADR-8354, [`docs/formats/audio-buses-ron.md`](../formats/audio-buses-ron.md)) | Regia Engine | v0.6.0 (v1 frozen on merge) |
| `config/source_lint.ron` (`source-lint`: project source-lint policy, version 2 since ADR-13212 (v1 migrates), ADR-8248, [`docs/formats/source-lint-ron.md`](../formats/source-lint-ron.md); evidence reports are a separate versioned JSON contract, not this file) | Regia Engine | v1 (new file; `config/validation.ron` is unchanged) |
| `release-chunks.json` (`release-chunks`: chunks under a byte cap, deterministic ustar then zstd, JSON plus TSV and SHA-256; v1, ADR-8404, [`docs/formats/release-chunks.md`](../formats/release-chunks.md); `regia upgrade-project` owns the whole file name) | Regia Engine | v0.6.0 (v1 frozen on merge; must merge before the v0.6 freeze) |
| Finished-match record (`match-result`: `<root>/<utc-date>/<match_id>.json`, JSON `version` 1; host-written, read back as untrusted by `rules.match_results`, `rules.match_result` and `regia server results`; fuzz target `match_result_json`; `regia upgrade-project` probes it by its `format` key; corpus `match-result/v1.json`, [`docs/formats/match-result.md`](../formats/match-result.md); unknown keys refused in every object, a timeline row included, ADR-10064) | Regia Engine | v0.7.0 (v1 frozen in format batch 2, ADR-10064) |
| Take record (`take-record`: `<take stem>.take.json` beside a live-captured take, JSON `record_version` 1; written by `capture.stop`, unknown fields ignored by readers; `regia upgrade-project` probes `record_version`; fuzz target `take_record_json`; corpus `take-record/v1.json`, [`docs/formats/take-record.md`](../formats/take-record.md), ADR-16647) | Regia Engine | v0.9.3 (v1, format batch 4) |
| `.hoverhull.ron` (`hoverhull`: one named hover hull, optional `HoverParams` and `HoverLimits` fields filled from the engine defaults, optional flight-mode name; host-parsed text, lockstep handshake is `regia_detsim::hover::hull_handshake_bytes` (273 bytes: params, flight-mode byte, limits, ADR-8632; ADR-10605 H1b); v1, ADR-8512, [`docs/formats/hoverhull.md`](../formats/hoverhull.md)) | Regia Engine | v0.6 (v1 frozen on merge) |
| `.bike.ron` (`bike`: one named two-wheel bike, every `BikeConfig` field optional and filled from `BikeConfig::default()`, an optional note; tuned in the Vehicle Tuning panel; v1, ADR-8630, [`docs/formats/bike-ron.md`](../formats/bike-ron.md)) | Regia Engine | v0.6 (v1 frozen on merge) |
| `.detutility.ron` (`ai-det-utility`: a deterministic utility catalogue, inputs and options by name with their considerations and response curves; RON, v1, `format_version` peeked before the typed parse, unknown fields refused, `ai-det-utility` in `check-formats` and `regia upgrade-project`, ADR-8609, [`docs/formats/ai-det-utility.md`](../formats/ai-det-utility.md)) | Regia Engine | v0.6.0 (v1 frozen on merge) |
| `heightfield.raster.json` (`terrain-raster-descriptor`: how a count raster sits in the world: X/Z spacing, stored row and column order, sample-center or cell-edge registration, origin, nodata count, valid mask and v2 `missing_data` policy (`"refuse"` \| `"holes"`); JSON, `"raster_descriptor": 2`, v1 loads and migrates with `missing_data: "refuse"`, unknown fields refused; ADR-8542, registered by ADR-8639, bumped to v2 by ADR-16594, [`docs/formats/terrain.md`](../formats/terrain.md) § 14, schema [`terrain-raster-descriptor.schema.json`](../formats/terrain-raster-descriptor.schema.json); a hashed cook input) | Regia Engine | v0.6.0 (v1 frozen on merge); v0.9 (v2, ADR-16594) |
| `heightfield.tiles.json` (`terrain-source-tiles`: a heightfield source in several files: the global count grid, its units, `max_overlap` and each tile's path, origin and size; JSON, `"terrain_source_tiles": 1`, unknown fields refused; ADR-8595, registered by ADR-8639, [`docs/formats/terrain.md`](../formats/terrain.md) § 15, schema [`terrain-source-tiles.schema.json`](../formats/terrain-source-tiles.schema.json); the descriptor and every tile are the cook's ground hash. The overview descriptor `<name>.overview.json` (`terrain-overview`, § 16) is registered at `overview_descriptor` 2, ADR-10404) | Regia Engine | v0.6.0 (v1 frozen on merge) |
| `.rules.ron` (`rules-ron`: a rule set, a match mode as data: skeleton, `extends` (at most 4 ancestors), teams, session overrides field by field (since ADR-8748 also the genre sections `waves`, `race`, `zone`, `elimination` and `victory`, grown inside unreleased v1 under the ADR-8619 rule), win conditions, a typed option schema and the top-level `pause:` policy patch (v2, spec 124 § 18, ADR-10374: every `PausePolicy` field optional, applied over the engine default); v2, ADR-8694, [`docs/formats/rules-ron.md`](../formats/rules-ron.md); the version is read before the typed parse, unknown fields are refused (also inside the shared settings values, ADR-8799, and inside `pause`), the schema fingerprint includes tagged-enum payload fields (ADR-8799) and the pause policy's types, every float is read straight to `f32`, at most 256 KiB; `regia upgrade-project` rewrites a v1 file's version number only and refuses any newer version; fuzz target `ruleset_ron`; option `bind` added inside unreleased v1, ADR-8881; corpus `rules-ron/v1.ron`, `rules-ron/v1-sections.ron`, `rules-ron/v1-binds.ron` and `rules-ron/v2-pause.ron`) | Regia Engine | v0.7.0 (v1, frozen in format batch 2, ADR-10064); v0.8.0 (v2, format batch 3) |
| `*.lsreplay` (`lsreplay`: the lockstep match replay, binary; v1; registered by ADR-8513, [`docs/formats/lsreplay.md`](../formats/lsreplay.md)) | Regia Engine | v0.7.0 (format batch 2; v1 frozen on merge) |
| `hub.toml` (`hub-toml`: lobby hub listen port, key path, caps and per-address and per-identity rate limits; v1, `hub-toml` in `check-formats` and `regia upgrade-project`, [`docs/formats/hub-toml.md`](../formats/hub-toml.md), ADR-8648) | Regia Engine | v0.6.x (v1 frozen on merge) |
| `manifest-<platform>.json.sig` (`release-signature`: the detached Ed25519 signature of a release manifest: format, algorithm, key id, public key, date, manifest SHA-256, signature; JSON, `"format": 1`, unknown fields refused; ADR-8687, registered by ADR-8846, [`docs/formats/release-signature.md`](../formats/release-signature.md); `regia upgrade-project` lists `.json.sig` files that read as this format) | Regia Engine | v0.7.0 (v1 frozen on merge; format batch 2) |
| `.gait.ron` (`gait`: a walker's gait settings: patterns (a preset or explicit offsets and duty) with switch speeds, speed limits, step, lift, clearance, slope and reach limits, settle and turn thresholds, foothold search, ground band, optional posture, the body joint and the legs by joint name with optional hip offset and reach overrides; RON, v1, `format_version` read before the typed parse, unknown fields refused, checked by the stepper's own `GaitParams::validate`, shipped as text and hot reloaded, `gait` in `check-formats` and `regia upgrade-project`, gap G7, [`docs/formats/gait-ron.md`](../formats/gait-ron.md)) | Regia Engine | v0.7 (v1 frozen in v0.7 format batch 2, ADR-10266) |
| `*.netcapture` (`netcapture`: a client capture with timing: socket reads, decrypted connection packets, the server's accept, refusal or goodbye, input stamps, flushes and frame markers, in the client's own milliseconds; binary, magic `RNETCAPT`, v1; spec 120 § 15.5, ADR-8221, landed by ADR-8890, [`docs/formats/netcapture.md`](../formats/netcapture.md); `regia upgrade-project` lists it and never rewrites it; corpus `netcapture/v1.bin`, checked by `regia_net`'s `format_corpus` test; row recorded in `format-hashes.ron` by format batch 2's freeze, ADR-10183) | Regia Engine | v0.7.0 (v1 frozen in format batch 2) |
| `*.vehicleaudio.ron` (`vehicle-audio`: vehicle sound; v2 adds `boost`, `turbo`, `lift`, `crackle`, `blow_off` and `rate_triggers`, migrator v1 → v2 with all of them off; `regia upgrade-project` rewrites the version number; corpus `vehicle-audio/v2.ron`; ADR-17355, [`docs/formats/vehicle-audio.md`](../formats/vehicle-audio.md)) | Regia Engine | next release (v2 frozen on merge) |
| `.level.ron` / `.prefab.ron` scene format v15 (`scene`: `LevelTerrain::grid_origin_m`, `LevelTerrain::world_depth_m` and `LevelLook::band_bounds_final_exposure`; one step from v14, which migrates by re-reading the level settings so a missing field stays absent; ADR-10404, KI-WD-003, KI-WD-004, KI-RN-035; corpus `scene/v15.ron`; fuzz target `scene`) | Regia Engine | v0.8 (v15; v14 and older load through the migrator) |
| `kit.json` (`kit-manifest`: format version and optional grid spacing `grid_m`; JSON, v2; a missing `format_version` is v1 and migrates by inserting `format_version: 2` without inventing `grid_m`; the content field `version` is not this format version; ADR-10404, KI-WD-010; corpus `kit-manifest/v1.json` and `v2.json`; fuzz target `kit.manifest`) | Regia Engine | v0.8 (v2; v1 loads through the migrator) |
| `<name>.overview.json` (`terrain-overview`: the terrain overview descriptor, registered at `overview_descriptor` 2, not reset to 1; a strict reader refuses an unknown top-level key, a version other than 2, or a `descriptor_digest` that does not match; v1 migrates by dropping unknown top-level keys and stamping the digest; the cache reader does not migrate, so a v1 file beside a PNG is a cache miss and bakes again; ADR-10404, KI-WD-014, [`docs/formats/terrain.md`](../formats/terrain.md) § 16; corpus `terrain-overview/v1.json` and `v2.json`; fuzz target `terrain.overview_descriptor`) | Regia Engine | v0.8 (v2 registered; the descriptor version stays 2) |
| `.sight.ron` (`fog-sight`: a team's sight radii by class and by kind; RON, v1, version 0 stamps to v1, unknown fields refused, a bad radius is `fog_sight_invalid`; ADR-10405, [`docs/formats/fog-sight.md`](../formats/fog-sight.md); `regia upgrade-project` rewrites `.sight.ron`; corpus `fog-sight/v0.ron` and `fog-sight/v1.ron`) | Regia Engine | v0.8 (v1 in format batch 3, ADR-10405) |
| `.goap.ron` (`ai-goap`: a GOAP definition, a named fact table (bool and int facts, at most 128 and 16), actions with cost, preconditions, effects and an optional leaf, goals with priority, conditions and weights; RON, v1, `format_version` read before the typed parse, cooked as its canonical text, `ai-goap` in `check-formats` and `regia upgrade-project`, gap BA-1, [`docs/formats/ai-goap.md`](../formats/ai-goap.md)) | Regia Engine | v0.7 (v1 frozen on merge) |
| `.riggraph.ron` (`rig-graph`: a Rig Graph document, the editor's posing rig over one skeleton's joint names: controls (shape, size, space, binding, mode), chains (`TwoBone`, `Fabrik` or `Ccd` with iterations, tolerance and joint limits), constraints (`Point`, `Orient`, `Parent`, `Aim`), the mirror setup and pose presets; RON, v1, `format_version` read before the typed parse, unknown fields refused, the skeleton-free checks of spec 104 § 4 on load (`RigGraphDocument::from_ron_str`) and the skeleton checks in `compile`, canonical writer `RigGraphDocument::to_ron_string`, editor-only (no cook, no runtime reader), `rig-graph` in `check-formats` and `regia upgrade-project`, fuzz target `riggraph`, corpus `rig-graph/v1.ron`, spec 104, [`docs/formats/riggraph-ron.md`](../formats/riggraph-ron.md); the `<name>.riggraph.layout.ron` sidecar is editor-only and not a registry row) | Regia Engine | v0.8 (v1 in format batch 3) |
| `.model.ron` (`modeling-document`: a polygon-modeling document's saved mesh state: the `regia_gen::edit` mesh (positions, UV0, triangles, one material slot per triangle), the seed provenance (`Empty`, `Primitive(shape, size)`, `Blockout(group)`, `Asset(asset)`) and the last export path under `assets/`; no selection, undo or construction history; RON, v1, `format_version` read before the typed parse, unknown fields refused, the kernel's document rules on load (`ModelingDocumentFile::from_ron`), canonical writer `ModelingDocumentFile::to_ron` (every `f32` bit kept), editor-only (no cook, no runtime reader; the exported `.glb` is the cooked source), `modeling-document` in `check-formats` and `regia upgrade-project`, fuzz test `modeling_document_ron_never_panics` in `regia_asset_pipeline`, corpus `modeling-document/v1.ron`, spec 127, ADR-10789, [`docs/formats/model-ron.md`](../formats/model-ron.md)) | Regia Engine | v0.8 (v1 in format batch 3) |
| `config/physics.ron` (`physics-layers`: the project's collision layers, symmetric collision matrix and query matrix; v2 gives each layer a stable `id` (its mask bit and the number `CollisionLayer::index` stores; removing a layer never renumbers the others), `format_version` read before the typed parse, unknown fields refused; v1 (no version field, layers by name) loads with each id equal to its old list index, so no scene changes; ADR-10531 (KI-ED-083), [`docs/formats/physics-layers-ron.md`](../formats/physics-layers-ron.md); corpus `physics-layers/v1.ron` and `v2.ron`, fuzz target `physics-layers`; `regia upgrade-project` row owed to the batch 3 freeze) | Regia Engine | v0.8 (v2 frozen in format batch 3) |
| `*.netdemoset.ron` (`netdemo-set`: a demo that spans level changes: the per-level `.netdemo` recordings of one session in play order, each row with `file` (relative, `/`-separated, ends in `.netdemo`), `level`, `first_tick`, `last_tick` and `header_crc`; RON, v1, `format_version` read before the typed parse, unknown fields refused, 1 to 4,096 segments, at most 1 MiB; canonical writer `NetDemoSet::to_ron_string`; `regia upgrade-project` checks v1 and refuses other versions with `no migrator`; fuzz target `netdemoset`, corpus `netdemo-set/v1.ron`; spec 103 § 15.2, ADR-10868, [`docs/formats/netdemoset-ron.md`](../formats/netdemoset-ron.md)) | Regia Engine | v0.8 (v1 in format batch 3) |
| `.plantdyn.ron` (`plantdyn-ron`: a plant's foliage dynamics source: the mesh, the skeleton source (`PlantExport`, `Skin`, `AutoRig`), the preset by name, the bone budget and mode count, an optional explicit skeleton and per-bone-group overrides; RON, v1, `format_version` read before the typed parse, unknown fields refused; `.plantdyn.bin` (`plantdyn-bin`: the cooked modal model, magic `RPDY`, u32 LE version, fixed layout, no trailing bytes); both v1, `plantdyn-ron` and `plantdyn-bin` in `check-formats` and `regia upgrade-project` (v1 checked and left byte for byte, any other version refused), fuzz targets `plantdyn-ron` and `plantdyn-bin`, corpus `plantdyn-ron/v1.ron` and `plantdyn-bin/v1.bin`, spec 141 § 11.2, ADR-10974, [`docs/formats/plantdyn.md`](../formats/plantdyn.md)) | Regia Engine | v0.9 (v1 in format batch 4, new families) |
| `.blob.ron` (`opaque-blob`: an opaque blob descriptor: a project file (`source`, outside `assets/` or inside it) the cook carries into a pak as it is, wrapped as one FCKD entry at the declared manifest path `path` (not under `assets/`) with the descriptor's `.meta` id; `compress: false` stores it raw (type path `regia_asset::OpaqueBlobStored`), `chunk` places it in that chunk through the `cook_chunk` registry tag; RON, v1, `format_version` read before the typed parse, unknown fields refused, at most 64 KiB; `opaque-blob` in `check-formats` and `regia upgrade-project`, fuzz target `opaque-blob`; ADR-13213, [`docs/formats/opaque-blob.md`](../formats/opaque-blob.md)) | Regia Engine | v0.8 (v1 in format batch 3) |
| Browser game package manifest (`regia-web-package.json`, `regia.web_package/1`: build id, game entry, toolchain, variants, per-file sizes/encodings/BLAKE3, budgets with their sources, endpoints; references packs without changing them; written by `regia package --target web`; v1, ADR-11454, [`docs/formats/web-package.md`](../formats/web-package.md)) | Regia Engine (package output) | v0.9 (v1 frozen on merge) |
| `config/foliage.ron` (`foliage-config`: the project's foliage dynamics settings: the per-tier budgets of spec 141 § 15.1 by name, the forced tier, the T1 distance, the T0 mode count, the trample classes, resistance and rustle settings, `field_drives_sway`; RON, v1, `format_version` read before the typed parse, unknown fields refused, a missing file is the defaults; `foliage-config` in `check-formats` and `regia upgrade-project` (v1 checked and left byte for byte, any other version refused), fuzz target `foliage-config`, corpus `foliage-config/v1.ron`, spec 141 § 11.2, ADR-10994, [`docs/formats/foliage-config.md`](../formats/foliage-config.md)) | Regia Engine | v0.9 (v1 in format batch 4, new family) |
| `.rpman` (`pipeline-manifest`: the pipelines a run created, recorded for a later run to create before its first window: a 48-byte binary frame (magic `RPMF`, u32 LE version, u64 LE body length, BLAKE3 of the body) around a RON body with the device key (backend, PCI vendor and device, driver, driver info, wgpu version, engine build, shader sources hash) and one entry per distinct pipeline (kind, cache key, call site, canonical descriptor text, usage tags, creation count, first and last frame); v1; a cache, not project content: a truncated, corrupt, future-version or other-key file loads empty with a reason and is recorded again, so it has no migrator and is not in `regia upgrade-project`; unknown entry kinds are skipped and counted; `pipeline-manifest` in `check-formats`, fuzz target `pipeline-manifest`, corpus `pipeline-manifest/v1.rpman`, ADR-14654, [`docs/formats/pipeline-manifest.md`](../formats/pipeline-manifest.md)) | Regia Engine | v0.9 (v1, new family) |
| `jewelry.build` JSON (`jewelry-build`: one configured piece, `cart_mode` `storefront_lines` or `manual_line`; v2, a `jewelry.build/1` file still loads and `regia upgrade-project` rewrites the schema id and the v1 cart spelling, ADR-10521, [`docs/formats/jewelry-build.md`](../formats/jewelry-build.md); corpus `jewelry-build/v1.json` and `v2.json`) | Regia Engine | v0.7.0 (v1 frozen); v2 with a v1 migrator |
| The game's update manifest (`update-manifest`: a JSON envelope `{"signed", "signature"}` whose Ed25519 signature covers the game's signing context and the signed text; inside, `"format": 1`, the release version, protocol, minimum launcher, halt switch and message, and one archive (`https://` URL, size, SHA-256) per platform key; at most 64 KiB, nothing inside is read before the signature verifies, a newer `format` is `NewerFormat`; not project content, so not in `regia upgrade-project`; corpus exception (a fixture verifies only under its own key), fuzz test `update_manifest_verify_never_panics` and fuzz target `update.manifest_verify`; ADR-14442, [`docs/formats/update-manifest-v1.md`](../formats/update-manifest-v1.md)) | Regia Engine | v0.9 (v1, new family) |
| `.feelrec` (`feel-recording`: per-tick samples of one scenario run for feel comparison: `regia-feel 1` header, `meta` lines with the required game, scenario, build and tick_hz, `channel <name> <unit>` lines, `row <t> <values>` lines; UTF-8 lines, shortest round-trip decimals, byte-exact round trip; at most 256 channels, 10 000 000 rows, 1 MiB lines; a run output, not planned by `regia upgrade-project`; fuzz target `feel_recording_parse`, corpus `feel-recording/v1.feelrec`, ADR-14443, [`docs/formats/feel-recording-v1.md`](../formats/feel-recording-v1.md)) | Regia Engine | v0.9 (v1, new family) |
| `.feeltol.ron` (`feel-tolerance`: how far a run may drift from a reference run: alignment (`SameTicks`, `Resample`, `LagSearch`), optional window, per-channel abs/rel/RMS limits, named step-response metrics with their own limits; RON, v1, `format_version` read before the typed parse, unknown fields refused; a test input, not planned by `regia upgrade-project`; fuzz target `feel_tolerance_parse`, corpus `feel-tolerance/v1.feeltol.ron`, ADR-14443, [`docs/formats/feel-tolerance-v1.md`](../formats/feel-tolerance-v1.md)) | Regia Engine | v0.9 (v1, new family) |
| Collision model bytes (`collision-model`: one object's deterministic convex collision model, the parts' hulls, face planes, wireframe edges and bounding spheres plus the model's sphere and box; binary, little endian, magic `RGCOLM01` whose last two digits are the version, v1; written by `CollisionModel::encode` and read by `CollisionModel::decode` in `regia_phys_core::geom`, bounded by the input length; not a project file, so no `regia upgrade-project` row; fuzz target `collision_model`, corpus `collision-model/v1.bin`, ADR-14206, [`docs/formats/collision-model.md`](../formats/collision-model.md)) | Regia Engine | v0.9 (v1 in format batch 4, new family) |
| Fracture pieces bytes (`fracture-pieces`: offline-cut fracture pieces for deterministic rigid debris, each with convex hull vertex clouds, local pose in the parent, mass or density, and friction/restitution; binary, little endian, magic `RGFRAC01` whose last two digits are the version, v1; written by `FracturePieces::encode` and read by `FracturePieces::decode` in `regia_phys_core::debris`, bounded by the input length; not a project file, so no `regia upgrade-project` row; fuzz target `fracture_pieces`, corpus `fracture-pieces/v1.bin`, ADR-14320, [`docs/formats/fracture-pieces.md`](../formats/fracture-pieces.md)) | Regia Engine | v0.9 (v1 in format batch 4, new family) |
| `.ragdoll_v2.ron` (`ragdoll-v2`: physics v2 skeleton-to-part asset; v1, ADR-14403, [format reference](../formats/ragdoll-v2-ron.md)) | Regia Engine authored source | v1 frozen on merge; schema registered, integration records the generated hash |
| `.physrec` (`physrec`: one physics capture another machine can open with no project: magic `RGPR`, u32 LE version, id, source, channel byte, byte cap and one frame per recorded step; v1, a short file, a wrong magic, a wrong version and a broken record are distinct errors; a session file, not planned by `regia upgrade-project`; fuzz target `physrec`, corpus `physrec/v1.physrec`, ADR-15324, [`docs/formats/physrec.md`](../formats/physrec.md)) | Regia Engine | v0.9 (v1, new family) |
| `.rgnt` (`playtest-telemetry`: one playtest recorder file from a server, relay or client: magic `RGNT`, u16 LE version, u16 header length, a postcard header (role, run id, sequence, start time, label), then length-prefixed postcard records (one row a second plus timed events); client addresses only as keyed hashes; v1, a file cut by a crash reads as `truncated`, a wrong magic, a newer version and a broken record are distinct errors; run output in a bounded ring, not planned by `regia upgrade-project`; corpus `playtest-telemetry/v1.bin` checked by `regia_net`'s `format_corpus` test, ADR-16174, [`docs/formats/playtest-telemetry.md`](../formats/playtest-telemetry.md)) | Regia Engine | v0.9 (v1, new family) |
| `.regia/history/markers.ron` (`history-markers`: editor-local project history markers linking `marker` versions of open levels and open or dirty asset documents with `format_version` (`version` alias accepted on read), `id`, `name`, `note`, `utc_unix_ms`, `undo_entry`, `author` and `versions`; RON, v1, unknown version rejected by strict parse and skipped with a warning on editor load without overwriting; registered via `regia_core::editor_formats`, fuzz target `editor.history_markers`, corpus `history-markers/v1.ron`, spec 146 § 2.6, ADR-16448, [`docs/formats/history-markers-ron.md`](../formats/history-markers-ron.md)) | Regia Engine (editor-local) | v0.9 (v1, new family) |
| `.garment.ron` (`garment`: a character garment of several cloth layers with stitches, an optional volumetric trim, body colliders, solver parameters and LODs; v1; unknown fields refused at every depth; cooked at run time to an XPBD solver by `CookedGarment` and simulated by `ClothPreview`, no `cooked-` format and no level component yet, ADR-16745; fuzz target `garment-ron`, corpus `garment/v1.garment.ron`, ADR-16642, [`docs/formats/garment.md`](../formats/garment.md)) | Regia Engine | v0.9 (v1, new family) |
| `template.ron` (`template-descriptor`: one project template's descriptor: id, aliases, title, one-line summary, kind, `"2d"`/`"3d"` dimension, gameplay variants, gallery flag, thumbnail path, platforms, feature tags, starter default, constraints, smoke test, `min_engine`; RON, v1, `format_version` read before the typed parse, unknown fields refused; compiled into `regia_templates`, not copied into projects and not planned by `regia upgrade-project`; fuzz-style test `template_ron_never_panics`, corpus `template-descriptor/v1.ron`, spec 143 § 3.4, ADR-15290, [`docs/formats/template-ron.md`](../formats/template-ron.md)) | Regia Engine | v0.9.4 (v1, new family) |
| `.groom.ron` (`groom`: hair groom asset — guide curves with points and per-point widths, root bindings to a skinned mesh (`triangle_id`, `barycentric`, `submesh`), deterministic strand interpolation settings (`strands_per_guide`, `clumping`, `seed`, `root_radius_m`) and per-groom fiber shading parameters (`melanin`, `red_melanin`, `roughness`, `azimuthal_roughness`, `cuticle_tilt`, `per_strand_variation`, `root_color`, `tip_color`); RON, v1, `format_version` peeked before typed parse, unknown fields refused, cooked as canonical validated RON under `regia_asset::GroomAsset` with runtime GPU/simulation buffers derived at load; `groom` in `check-formats` and `regia upgrade-project` (v1 checked and left byte for byte, other versions refused), fuzz target `groom`, corpus `groom/v1.ron`, spec 55 § 11, ADR-15803, [`docs/formats/groom.md`](../formats/groom.md)) | Regia Engine | v0.9 (v1 in format batch 4, new family) |
| `.wfctiles.ron` (`wfc-tileset`, v1, [WFC socket tile sets](wfc-tile-set.md), versionless `edge` files migrate from v0, ADR-15572) | Regia Engine | Batch 4 |
| `.meshbake.ron` ([`meshbake`](../formats/meshbake.md), v1, source hashes and map paths, ADR-15461) | Regia Engine | Batch 4 |
| `.mbk` ([`mbk1`](../formats/mbk1.md), v1, 16-bit and floating point map data, ADR-15461) | Regia Engine | Batch 4 |
| JSON batch manifest and report, any file name ([`meshbakebatch`](../formats/meshbakebatch.md), v1, ADR-16813) | Regia Engine | Batch 4 |
| `<name>.published.json` (`published-tutorials`: the manifest `regia walkthrough` reads: per tutorial the page as it was published, its release, its recording and side file, and an optional `picture_limit`; JSON, `schema` 1 and `kind` read before the typed parse, unknown fields refused; spec 143 § 6.5) | Regia Engine, written by hand | proposed (ADR-16989): additive, new v1, no migrator; a test input, not planned by `regia upgrade-project` and never cooked |

**Old-bytes corpus (ADR-2743).** "The loader keeps reading every older layout" is checked with old bytes:
`crates/regia_agent/tests/fixtures/format-corpus/<format>/v<N>.<ext>` holds a fixture for every version of every
frozen format (old versions are real bytes from history or hand-written from the old struct, marked in the
folder's `index.ron`; never output of today's writer). Each loads, migrates to the current version, reads back
equal, migrates idempotently, and a copy patched to current + 1 is refused with an error naming the version.
`cargo xtask check-formats` fails when a registered format has no fixture for a version from v1 to its current one,
unless `docs/formats/format-corpus-exceptions.ron` lists it with a reason. A bump keeps the old current fixture
and adds a new one (`book/changing-a-content-format.md`).

Rules: every Regia Engine format carries `format_version`; after its freeze milestone a format only changes
with a migrator run by `regia upgrade-project` (tested on a partner game's content); each format gets a JSON
Schema (from reflection) and an example published in `docs/formats/` so generators can target it
before the editor exists. Cooked outputs that ship in paks (the cooked mesh) follow the same rule: a
layout change bumps the payload `format_version`, the loader keeps reading every older layout, and
`upgrade-project` rewrites cooked files in the dev cache. Until a format is frozen, generators should emit neutral sources plus a
small parameter file the generator can re-emit once the format lands.

"Usable now" for glTF means the glTF 2.0 standard as written: metres, +Y up, asset front facing +Z,
metallic-roughness materials. That is what Blender's glTF exporter produces from a model whose nose
points along Blender's −Y, so generators keep modelling as they do today; the importer turns the asset to
Regia Engine's −Z forward (`02-architecture.md` § 3, ADR-009). The remaining conventions the importer relies
on — node naming for authored LODs, sockets and collision meshes, texture channel packing — are
published as `docs/formats/gltf-conventions.md` at the start of M3 and are frozen with the other M4
formats.

**Current release baseline and v0.9 rules (ADR-16090, ADR-11358, ADR-10625).** The current default baseline for
`cargo xtask check-formats` is `docs/formats/format-hashes-v0.9.1.ron` (`xtask/src/check_formats.rs`
`RELEASE_BASELINE`, the v0.9.1 tag's table, ADR-16090; `--since-tag` names another baseline). Under the
one-step-per-release rule (ADR-7724), the next release may move each format at most one version step past v0.9.1. Each
release records its table (`docs/formats/format-hashes-<tag>.ron`) in the commit that moves the workspace version past
the tag, and the plain check fails while the newest release tag merged into `HEAD` shipped a table the baseline does
not hold (book/changing-a-content-format.md). The v0.9 line's earlier baselines were
`docs/formats/format-hashes-v0.8.0.ron` (ADR-11358), `format-hashes-v0.8.1.ron` and, recorded late,
`format-hashes-v0.9.0.ron`. Under ADR-10625 point 1:

- **Format batch 3 (v0.8; rows due Wed 2026-12-16, v0.8 freeze Sat 2026-12-19):** format batch 3 is the last batch
  that may change an existing frozen format (shape change, version bump, migrator); rows are due Wed 2026-12-16 and the
  v0.8 freeze stays Sat 2026-12-19, so no existing format frozen in batches 1–3 may change after Sat 2026-12-19. Those
  are the deadlines ADR-10625 set on 2026-11-23; v0.8.0 was tagged on 2026-11-30, ahead of them, and
  `format-hashes-v0.8.0.ron` is the batch-3 table that tag froze (ADR-11358).
- **Format batch 4 (v0.9 feature freeze Sun 2027-01-10):** format batch 4 freezes at the v0.9 feature freeze on Sun
  2027-01-10 and is **additive only** — it accepts only new format families for kept features (editor wave 2, plugin
  extensions, kept spec-excluded features) whose specs finish after Wed 2026-12-16, and may not change any format frozen
  in batches 1–3. After batch 4 freezes on Sun 2027-01-10, no format is added or changed before v1.0-alpha.

**Historical baselines (v0.6.0–v0.7.2; ADR-7724, ADR-10183, ADR-10373, ADR-11115).** For the v0.6.0 tag, each frozen
format moved at most one version step from the version v0.5.0 shipped (a format already one step ahead could fold a
later additive change into that unreleased version, keeping its frozen fixture plus a second fixture for the new part),
checked against `docs/formats/format-hashes-v0.5.0.ron`. After format batch 2's freeze (ADR-10183), the v0.7 line used
`docs/formats/format-hashes-v0.6.0.ron` (the v0.6.0 tag's table) as its default baseline, moving each format at most
one step past v0.6.0; the v0.8 line used `docs/formats/format-hashes-v0.7.0.ron` (ADR-10373) and then
`docs/formats/format-hashes-v0.7.2.ron` after the v0.7.x forward merge (ADR-11115) until v0.8.0 moved
`RELEASE_BASELINE` to `docs/formats/format-hashes-v0.8.0.ron`.

| Format | v0.5.0 → v0.6.0 | Migrator | `upgrade-project` | Status |
|---|---|---|---|---|
| `audiopatch` | 1 → 2 | number-only | yes | on the line (ADR-7226) |
| `cooked-clip` | 2 → 3 | binary (old clips → `Raw` v3) | yes | on the line (ADR-7227) |
| `pgout` | 3 → 4, plus the prefab-override section folded into v4 | binary | yes | v4 on the line (ADR-7214); overrides planned (ADR-2724) |
| `procgen-painted-points` | 1 → 2 | reflected component step | yes (embedded) | on the line (ADR-7215) |
| `profile-capture` | 1 → 2 | read as current, write | yes | on the line (ADR-7325) |
| `ui` | 10 → 11, plus spec 81 § 10 items folded into v11 | number-only | yes | v11 on the line (ADR-9980); additions planned |
| `vfx` | 7 → 8 | load, re-save | yes | on the line (ADR-7210) |
| `motiondb-cooked` | 2 → 3 | cache: v1/v2 still load | no (re-cooked) | planned (staged 3001) |
| `bake` | 2 → 3 (`extra_suns`) | number-only | yes | planned (staged 3002) |
| `nav-cell` | 2 → 3 (conservative rasterisation, ADR-7558) | cache: v1/v2 still load | no (re-cooked) | planned (w11-fmt-nav-cell-v3) |
| `shots` | 2 → 3 (key times past the shot end, ADR-8640) | number-only | yes | planned (w11-seq-preview-fixes item 4) |
| new v1 | `abilities-cooked`, `content-state`, `data-asset` (v0 editor record migrates, ADR-7257), `glyphs`, `gpu-breadcrumbs`, `logic`, `regiatrace`, `viscells` | first version | per format | on the line or merging |
| `matgraph` | 4 → 5 (the WGSL Code node, ADR-7852) | number-only | yes | on the line (w12-shader-code-node) |
| `matfunc` | 3 → 4 (a Code node in a function) | number-only | yes | on the line (w12-shader-code-node) |
| `terrain-mesh-layers`: `<map>.meshlayers.ron`, the mesh layers and world geometry source, with the `<map>.passages.ron` a `Passages` layer names (same family and version) (ADR-8019 on ADR-7974, spec 121 § 9.1, built by ADR-8112; [`docs/formats/terrain.md`](../formats/terrain.md) § 12) | new v1 | none at v1; a newer file is refused | yes | on the line (work item W-06, ADR-8112) |
| `terrain-mesh-layers-cooked`: `<map>.meshlayers`, the cooked canonical world geometry (i32 mm) and layer chunks (ADR-8019, spec 121 § 9.2, built by ADR-8112; [`docs/formats/terrain.md`](../formats/terrain.md) § 13) | new v1 | cache: a mismatch recooks | listed (derived data, never migrated) | on the line (work item W-06, ADR-8112) |
| `editor-layout` | 2 → 3 (panel instances: `<panel>#<n>` tab ids, per-instance `instances` state, P-003) | number-only, from 1 and 2 | yes (editor-format row) | built: v3 (`crates/regia_editor/src/editor_layout.rs`; ADR-8105 (a), job 3605) |
| `matgraph` | v5 fold: `ParamDecl` `category`, `tooltip`, `range` (min, max, step), P-169 | none new | yes | built: the fold is in the file, now at v6 (`crates/regia_matgraph/src/format.rs`; ADR-8105 (b), job 3613) |
| `sequence` | 5 → 6 (`Event` channel keys; `Track::locked`; solo not saved, P-210/P-217/P-218) | number-only | yes | built: v6 (`crates/regia_framework/src/sequencer/asset.rs`; ADR-8105 (c), job 3618) |
| `uisettings` | 1 → 2 (`scale_mode`, the project scale rule, P-256) | number-only | yes | built (w13-ui-uisettings-screen-fields, ADR-8252; ADR-8105 (d)) |
| `theme` | 1 → 2 (`focus_visible` layer and structured style `rules`, one step, P-272/P-257) | number-only | yes | built: v2 (`crates/regia_ui/src/theme/file.rs`; ADR-8105 (e), job 3624) |
| `ui` | v11 fold (not v12): `back`, `disabled_subtree`, `pivot` (P-266, P-273, P-253) | none new | yes | built (w13-ui-uisettings-screen-fields, ADR-8252; ADR-8105 (f)) |
| `audio-buses` (`config/audio.ron`) | new v1; the versionless shape is v0 (`Bypassed` effects, `snapshots`, P-227) | v0 → v1 inserts `version` | yes (new row) | built: v1 (`crates/regia_audio/src/bus.rs`; ADR-8105 (g), job 3626) |
| `vfx` | v8 fold: `SystemModule::bounds`, authored fixed bounds (P-225) | none new | yes | built: the fold is in v8 (`crates/regia_vfx/src/format.rs`; ADR-8105 (h), job 3627) |
| `logic-graph-ref` | new v1 (reflected component for prefab logic, P-165; `scene` stays 13) | first version | no (scene-embedded) | built: v1 (`crates/regia_ai/src/logic/graph_ref.rs`; ADR-8105 (N2), job 3615) |
| `key-track` | new v1 | none (v1 is the first version) | leaves v1 | this change (ADR-8403); must merge before the v0.6 format freeze; version peek and unknown-field refusal (ADR-8553) |
| `delivery-contract` | new v1 (`.contract.ron`); kit fields folded into v1 before any tag (ADR-8450) | none (first version; serde defaults, no migrator) | yes | must merge before the v0.6 freeze (ADR-8401, ADR-8450); unknown fields refused (ADR-8553) |
| `voxel-field`: `<map>.voxfield`, the integer voxel field of a partner game's D2 volumes (magic `VXFD`; not `.fvox`, which is the voxel far proxy; `body_hash` = `field_hash`; fuzz target `voxfield_decode`, corpus `voxel-field/v1.bin`, [`docs/formats/voxel-field.md`](../formats/voxel-field.md); ADR-8116, ADR-16833, spec 122 § 13) | new v1 | a migrator table from v1 on; a newer file is refused | yes (rewrites older versions; v1 is checked and left as is) | live (v1, new family; ADR-16833) |
| `server-toml` | 3 → 4: silence policy (ADR-7950) and `[net] mtu_probing` (ADR-8300), plus `levels.playlist` (ADR-8345) folded into the same v4 (no v5) | version-line rewrite | yes | on the line (ADR-8529, ADR-8553); corpus `v4.ron` (silence keys) and `v4-playlist.ron` (playlist, MTU) |
| `playlist-ron` | new v1 (`.playlist.ron`) | none (first version); any other version is `no migrator from playlist.ron vN` | yes (refuses other versions) | on the line (ADR-8345); version peek and unknown-field refusal before the freeze (ADR-8553) |
| `asset-ids` | new v1 (`.assetids.ron`) | none (first version, `unmigrated`) | yes | on the line (ADR-8460); case-fold duplicate rows and shared ids of present sources refused before the freeze (ADR-8553) |
| `terrain-index` | 1 → 2 (exact heights, holes, pak-backed material; ADR-8024); new `terrain-final-heights` v1 | loader migrates v1; cooked `.fckd` rewritten | yes (probe by type tag) | on the line (ADR-8024) |
| `terrain-editlayers` | 1 → 2 (material weights and a named procgen target, ADR-8381) | binary (v1 heights kept bit for bit) | yes | on the line (ADR-8381) |
| `release-chunks` | new v1 | `migrate_json` re-encodes v1; a newer file is refused | yes (`release-chunks.json`) | this change (ADR-8404); must merge before the v0.6 freeze |
| `meta` (`<asset>.meta`) | 1 → 2 (the importer setting `lossless_clips`, ADR-7819) | `migrate_meta`: a v1 `settings` drops a `lossless_clips` key no v1 importer honored, otherwise number-only | yes | on the line (ADR-8588 state at integ-v06r 6fe730622, as every row below); **replaces** ADR-7724 row (c)'s "no bump" and the "Not format changes" sentence below for the lossless clip switch |
| `net-settings` (`config/net.ron`) | 2 → 3 (the silence policy: `interrupt_ms`, `timeout_ms`, `start_grace_ms`, ADR-7950) | `migrate_net_settings` | yes | on the line (not in ADR-7724's table) |
| `server-toml` (`server.toml`) | 3 → 4 (the silence policy, ADR-7950; `net.mtu_probing`; `levels.playlist` folded into v4, ADR-8529) | `migrate_server_toml` | yes | on the line (not in ADR-7724's table) |
| `test-report` (the functional-test report JSON) | 1 → 2 (optional per-test `notes`, ADR-7980) | the loader reads v1 (`test_report_migration_sources`) | yes | on the line |
| `editor-layout` | 2 → 3 (the row above) | `editor_migrator`, from 1 and 2 | yes (editor-format row) | on the line (job 3605; ADR-8105 (a)) |
| `sequence` (`.seq.ron`) | 5 → 6 (the row above) | `migrate_sequence`, number-only | yes | on the line (job 3618; ADR-8105 (c)) |
| `theme` (`.theme.ron`) | 1 → 2 (the row above) | `migrate_theme`, number-only | yes | on the line (job 3624; ADR-8105 (e)) |
| earlier rows of this table | `motiondb-cooked` 3, `bake` 3, the `matgraph` `ParamDecl` fold, the `pgout` override fold (ADR-7750), the `ui` v11 spec 81 § 10 fold | as above | as above | on the line (ADR-7724 rows a, b, h, i, l, m landed) |
| new v1 on the line, not listed above | `asset-collections`, `asset-ids`, `assetpkg`, `import-presets`, `launch-profiles`, `layer-file`, `level-variant`, `node-tracks`, `playlist-ron`, `regia-det-golden-1`, `version-probe`, `tilepatterns`, `terrain-editlayers`, `terrain-watercarves`, `ai-formation`, `editor-panel` and the `editor-*` user files (`editor-keymap`, `editor-prefs`, `editor-profile`, `editor-theme`, `editor-view-state`, `editor-window-state`, plus `inspector-pins`, `render-layers`, `saved-searches`, `viewport-snap`) | first version | per format | on the line |
| `nav-det-navmesh` (`<map>.detnav`) | new at v2 (a partner game's v2; no v1 exists, ADR-8174) | first version | per format | on the line |
| `shots` (`.shots.ron`) | 2 → 3 (ADR-8640; ADR-7724 row e) | `migrate_shots` (source 2 added) | yes | landing: w11-seq-preview-fixes fc02c2e2b, PARTIAL (the code writes v3; the branch's `format-hashes.ron` is not updated) |
| `uisettings` (`.uisettings.ron`) | 1 → 2 (`scale_mode`, the project scale rule), with the `ui` v11 fold of `back`, `disabled_subtree`, `pivot` (the rows above) | `migrate_uisettings` | yes | landing: w13-ui-uisettings-screen-fields b88ac51b4, DONE, not merged (ADR-8252) |
| `audio-buses` (`config/audio.ron`) | new v1 (the versionless shape is v0), plus the send `tap` fold (pre/post fader) | `migrate_audio_buses` (v0 → v1) | yes | landing: w13-ui-audio-mixer-chain 74954b57f, PARTIAL (ADR-8354); the tap fold: work item v06-audio-bus-prefader-sends |
| `vfx` (`.vfx.ron`) | v8 fold: `SystemModule::bounds` (the row above) | none new | yes | landing: w13-ui-vfx-bounds 4e5fad718, PARTIAL (ADR-8355; the branch's hash is not updated) |
| `terrain-editlayers` (`<map>.terrain.editlayers`) | 1 → 2 (material weights, a named procgen target; v1 never released) | `migrate_edit_layers` | yes | landing: w13-ui-terrain-layers-v2 110b749b9, PARTIAL (ADR-8381) |
| `logic-graph-ref` | new v1 (the row above; `scene` stays 13) | first version | no (scene-embedded) | landing: w13-ui-prefab-logic c6e910b24, RUNNING (ADR-8566; needs w12-logic-debugger merged) |
| `hoverhull` (`.hoverhull.ron`) | new v1 | `migrate_hoverhull` | yes | landing: buildout-mp-hover-hull-format b27b6517a, RUNNING (ADR-8512) |
| `bike` (`.bike.ron`) | new v1 | `migrate_bike` (brief) | yes | not started: staged v06-bike-hover-tuning; v0.7 if the freeze comes first |
| `source-lint` (`config/source_lint.ron`) | new v1 | `unmigrated` | per format | landing: integ-content-a 99cbcf6d5 (ADR-8248); waits for the content-b roll-up |
| `source-lint` (`config/source_lint.ron`) | 1 → 2 (optional `input_limits` overlay in `defaults`, profiles and asset globs, ADR-13212) | `migrate_source_lint`, number-only; the loader reads v1 (`source_lint_migration_sources`) | yes | landing: work item v082-partner-cook-lint-limits |
| `desync` (the lockstep desync bundle) | new v1 (spec 120 § 7.6, ADR-8455) | first version | per format | landing: integ-v06r-net f7652994c, which merges into the v0.6 line last |
| `netprofile` (`.netprofile.ron`) | 1 → 2 (distance rate tiers, ADR-8031) | `migrate_net_profile` | yes | landing: integ-v06r-net f7652994c |
| `retarget` (`.retarget.ron`) | 1 → 2 (IK goals at retarget bake, ADR-8476) | `migrate_retarget` | yes | landing: integ-v06r-det d935c5fd8 |
| `release-chunks` (`release-chunks.json`) | new v1 | `migrate_release_chunks` | yes | landing: release-chunks 3d9d27d03, DONE (ADR-8404) |
| `decal` (`.decal.ron`) | 2 → 3 (custom textures) | `migrate_decal` | yes | landing: decal-custom-textures c973bab8d, PARTIAL, integration owed (ADR-8121) |
| `terrain-index`, with `terrain-final-heights` | `terrain-index` 1 → 2 (v2 shipped unregistered in v0.5.0); `terrain-final-heights` new v1 (cooked) | `migrate_terrain_index`; final heights are a cache (recooked) | yes; no | landing: partner-terrain-cooked-photoreal 991d2edff, PARTIAL (ADR-8024) |
| `delivery-contract` (`.contract.ron`) | v1 fold: kit fields (the hash moves at the same version; v1 never released) | none new | yes | landing: delivery-contract-b a8dc1ce7b, RUNNING (ADR-8450) |
| `nav-cell` | 2 → 3 (the row above) | cache | no | **owner hold** (ADR-7724 row d: may v0.6.0 re-cook a partner game's navigation?); the registry is at v2 on the line; v0.7 unless the owner answers before the freeze |
| `scene` (`.level.ron`, `.prefab.ron`): TerrainMap cell-centered sample spacing (ADR-7724 row g, plan W-24) | 13 → 14 (v0.7 format batch 2): `LevelTerrain::sample_layout` (`VertexCentered` default, `CellCentered`), with the host API `TerrainMap::with_sample_layout` (ADR-10079) | `migrate_v13_to_v14`, number-only (`respell_level_settings`: a v13 terrain block gains `sample_layout: VertexCentered`) | yes (`scene-level`, `scene-prefab`) | landing: v07-fmt-terrainmap-spacing (ADR-10079); corpus `scene/v14.ron` and `scene/v14-cell-centered.level.ron` |
| `voxel-field` | new v1 (the live row above) | — | — | registered by V-02 (ADR-16833) |
| `audio-buses` v1 fold: send tap (optional per-send `tap: PostFader \| PreFader`, default `PostFader`; P-227) | none new (stays v1) | none (additive, `serde(default)`) | yes (unchanged row) | built: the `tap` field is in v1 (`crates/regia_audio/src/bus.rs`; v06-audio-bus-prefader-sends, ADR-8590; corpus `audio-buses/v1-prefader.ron`) |
| `ai-det-utility` (`.detutility.ron`, the deterministic utility catalogue, ADR-8609; [`docs/formats/ai-det-utility.md`](../formats/ai-det-utility.md)) | new v1 | none (v1 is the first version); a newer file is refused | yes | must merge before the v0.6 format freeze (ADR-8609) |
| `terrain-raster-descriptor`: `heightfield.raster.json`, a count raster's layout (ADR-8542; [`docs/formats/terrain.md`](../formats/terrain.md) § 14) | new v1 | none at v1; a newer file is refused (`terrain_raster_version`) | yes (listed, v1 left in place) | on the line (ADR-8639) |
| `terrain-source-tiles`: `heightfield.tiles.json`, a heightfield in several files (ADR-8595; [`docs/formats/terrain.md`](../formats/terrain.md) § 15) | new v1 | none at v1; a newer file is refused (`terrain_tiles_version`) | yes (listed, v1 left in place) | on the line (ADR-8639) |
| `nav-cell` (v0.7, format batch 2; owner approved 2026-11-19) | 2 → 3: conservative rasterisation, the byte layout and hash unchanged (ADR-8899; the held row above) | cache: v1/v2 still load (warning, re-cook) | no (re-cooked by `regia cook`) | built (w11-fmt-nav-cell-v3, ADR-8899); corpus `nav-cell/v3.bin`; a partner game re-cooks its navigation |
| `release-signature`: `manifest-<platform>.json.sig`, a release manifest's detached signature (ADR-8687; [`docs/formats/release-signature.md`](../formats/release-signature.md)) | new v1 (format batch 2, v0.7) | none at v1; a newer file is refused (`release_signature_newer`) | yes (listed, v1 left in place) | this change (v07-release-sign-hosting, ADR-8846) |
| `gait` (`.gait.ron`, gait settings, gap G7; [`docs/formats/gait-ron.md`](../formats/gait-ron.md)) | new v1 | none (v1 is the first version); a newer file is refused (`gait_version`) | yes (listed, v1 passes through) | frozen in v0.7 format batch 2 (ADR-10266; built by buildout-anim-gait-format, the v0.6 batch closed at 240 formats); corpus `v1.ron` plus `v1-hexapod-switching.ron`, `v1-quadruped.ron`, `v1-biped.ron` cover every pattern variant and optional field; version and hash unchanged |
| `ai-goap` (`.goap.ron`, the GOAP definition, gap BA-1; [`docs/formats/ai-goap.md`](../formats/ai-goap.md)) | new v1 | none (v1 is the first version); a newer file is refused | yes | v0.7 line (buildout-ai-goap-asset-editor) |
| `test-report` (the functional-test report JSON; closes the earlier `test-report` upgrade entry in this table) | 1 → 2 (optional per-test `notes`, ADR-7980) | loader only: `TestReport::from_json` migrates a v1 report whenever it is read | no entry, by reason (ADR-8580; KI-TD-022, ADR-11166): a report is a run output, not project content, and has no suffix of its own, so `regia upgrade-project` does not list or rewrite it; `format_corpus_upgrade` lists it in `NOT_HANDLED` with that reason and `historical_test_reports_migrate_through_the_report_loader` checks the reader against the corpus v1 fixture | closed |
| `test-report` (the functional-test report JSON; supersedes the earlier `test-report` rows in this table) | 1 → 2 (optional per-test `notes`, ADR-7980) | `TestReport::from_json` migrates a v1 report whenever it is read (`historical_test_reports_migrate_through_the_report_loader`) | yes, by JSON probe (ADR-14068, ADR-14436): `format_version`, a `tests` array, string `build`, numeric `seed` and no `format` or `schema` key; a v1 report is rewritten to v2 through `TestReport::from_json`, and `format_corpus_upgrade` sweeps the corpus v1 fixture with the other formats | v0.9 line |
| `update-manifest`: the signed update manifest of `regia_update` (ADR-14442; [`docs/formats/update-manifest-v1.md`](../formats/update-manifest-v1.md)) | new v1 | none at v1; a newer manifest is refused (`NewerFormat`) and the player is told to download the latest release | no entry, by reason: a hosted release file signed per release, not project content | v0.9 line (sprint-games-absorb-update-manifest) |
| `terrain-raster-descriptor`: `heightfield.raster.json`, a count raster's layout (ADR-8542, ADR-16594; [`docs/formats/terrain.md`](../formats/terrain.md) § 14) | 1 → 2 (`missing_data: "refuse" \| "holes"`, default `"refuse"`) | `RasterDescriptor::from_json` migrates v1 in memory (`missing_data: "refuse"`); `migrate_raster_descriptor_json` rewrites v1 → v2; v3+ refused (`terrain_raster_version`) | yes (`migrate_terrain_raster_descriptor`, corpus `v1.json` → `v2.json` verified by `format_corpus_upgrade`) | v0.9 line (ADR-16594) |

Not format changes (no bump): the per-asset lossless clip cook switch and the fracture support box (both importer
settings inside the `.meta` `settings` string). Clip-lint diagnostics (ADR-8549) read cooked-clip v1 through v3 and do not bump the format. Needs a partner game: TerrainMap cell-centred sample spacing. Not in v0.6.0:
field-level optional references (ADR-7236).

Changed before the v0.6 freeze, no version bump (the format is unreleased): `terrain-mesh-layers-cooked` v1's section
zones store the canonical yaw (the lockstep `atan2`: no `-0`, no `-π`), half extents through `m_to_mm` and a
`reverb_size_m` that is never `-0`, so the cooked section bytes and `content_hash` of every map with sections moved
(ADR-8579; the pins were re-cut on x86-64 and aarch64).

**State of the rows (ADR-8588, 2026-11-18).** The rows from `meta` on were appended at integ-v06r 6fe730622. The
lossless clip cook switch is no longer "no bump": it became `meta` 1 → 2 (ADR-7819). The fracture support box is still
no bump. A "landing" row lands before the lead freezes the v0.6 hashes or moves to v0.7; the lead drops or moves its
row when the freeze list is final.

**v0.7 batch (formats added after the v0.6 freeze).** These rows ship in the v0.7 format window; the lead freezes
their hashes with the v0.7 list.

| Format | Change | Migrator | `upgrade-project` | Status |
|---|---|---|---|---|
| `rules-ron` (`.rules.ron`) | new v2 (v1: a rule set, a match mode as data, ADR-8694; genre sections `waves`, `race`, `zone`, `elimination`, `victory` added inside unreleased v1, ADR-8748; v2: the optional top-level `pause:` policy patch, spec 124 § 18, ADR-10374) | v1 (the number only: a v1 file has no `pause` field); any newer version is `no migrator from rules.ron vN` | yes (a v1 file's version is bumped in memory and on disk by `upgrade-project`) | v1 frozen in format batch 2 (ADR-10064; ADR-8799 and ADR-8879 strict readers and fingerprint, ADR-8881 option `bind`); v2 in format batch 3; corpus `rules-ron/v1.ron`, `rules-ron/v1-sections.ron`, `rules-ron/v1-binds.ron`, `rules-ron/v2-pause.ron` |
| `playlist-ron` (`.playlist.ron`) | 1 → 2 (same shape; unknown fields inside `order` refused; the fingerprint gains the `order` variants and their payloads, ADR-10064) | number-only (`migrate_playlist_ron` rewrites the version line; the loader reads v1 as v2); sources `[1]` | yes (rewrites v1 to v2, refuses other versions) | frozen in format batch 2 (ADR-10064); corpus `playlist-ron/v1.ron`, `playlist-ron/v2.ron` |
| `match-result` (finished-match JSON) | new v1 (ADR-8652, ADR-8880; timeline rows refuse unknown keys, ADR-10064, no hash move) | none (first version; the stub refuses every `from`) | yes (probes the `format` key, reports the version, never rewrites) | frozen in format batch 2 (ADR-10064); corpus `match-result/v1.json` |

**Format batch 2 (v0.6.0 → v0.7.0; owner-approved 2026-11-19).** One step per format, each with a migrator from the
version v0.6.0 shipped (ADR-7724's rule; freeze Sat 2026-11-28, `queue/staged/v07/FORMAT-BATCH-2.md`). A second
change to a format already bumped on the line folds into that step.

| Format | v0.6.0 → v0.7.0 | Migrator | `upgrade-project` | Status |
|---|---|---|---|---|
| `terrain-mesh-layers-cooked`: `<map>.meshlayers` (spec 121 § 9.2; [`docs/formats/terrain.md`](../formats/terrain.md) § 13) | 1 → 2: the canonical section stores a hashed head, then the lattice counts as little-endian `u16` (no varints); `content_hash` is the BLAKE3 of the head, which holds one BLAKE3 per 64 KiB block of the counts | binary, in the loader (`cooked::migrate_canonical`: a v1 section decodes to the same value; its `content_hash` is the v2 hash) | yes (`cooked::migrate_file` rewrites the file; the cook pipeline recooks a v1 cache) | on the line (work item w11-index-build, ADR-8816; corpus `terrain-mesh-layers-cooked/v2.bin`) |
| `logic` (`.logic.ron`) | 1 → 2: optional typed `entity_vars` and `world_vars` (P-177, audit row L9) | number-only (`logic_migration_sources` `[1]`) | yes (`migrate_logic` replaces `unmigrated`) | built (v07-fmt-logic-uianim, ADR-8900); corpus `logic/v2.ron`, fuzz `logic-vars` |
| `uianim` (`.uianim.ron`) | 1 → 2: optional frame `events` per animation (the row ADR-8105 lacked) | number-only; a file without `format_version` is re-saved at v2 | yes (`migrate_uianim` replaces `unmigrated`) | built (v07-fmt-logic-uianim, ADR-8900); corpus `uianim/v2.ron`, fuzz `uianim-events` |
| `terrain-index`: `terrain/index` in a cooked map ([`docs/formats/terrain.md`](../formats/terrain.md) § 9b) | 2 → 3: two optional entries after `source_mapping`: `source_spacing_z_m` (the source grid's Z spacing when it differs from X) and `source_valid_mask` (`TerrainValidMaskIndex`: the samples without data, packed bits) | binary, in the loader (`TerrainIndex::from_postcard` decodes a v1 or v2 payload with its own shape; both entries `None`) | yes (`migrate_terrain_index`, probe by type tag; a full cook writes v3, an incremental cook keeps an unchanged terrain's v2 index, which loads) | on the line (work item v07-fmt-terrain-index-v3, ADR-8871; corpus `terrain-index/v3.bin`). The batch plan listed w11-index-build's fixed-width counts under this format: they are `terrain-mesh-layers-cooked` (row above), so this is the only `terrain-index` step |

**As planned for v0.7 (format batch 2, owner 2026-11-19; freeze Sat 2026-11-28; ADR-7724 one-step rule).**

| Format | Change | Migrator | `upgrade-project` | State |
|---|---|---|---|---|
| `gpu-mesh` (the GPU-ready mesh of desktop paks, `regia_asset::gpu_mesh`) | 2 → 3: an optional trailing block after the indices (magic `FGPX`, `u32` length, postcard skin + `skin_influences` + sparse morph targets) so skinned and morphing meshes are stored GPU-ready; stored tangents reused at load (ADR-10080) | the reader reads v1 and v2 in memory (sources `[1, 2]`); a cache: the next cook writes v3 | no: a pak entry, never a project file (`NOT_HANDLED` in the corpus-upgrade test) | work item v07-fmt-gpu-mesh-v3 (ADR-10080); corpus `v2.bin` kept, `v3.bin` added |
| `gpu-mesh` | 3 → 4: the trailing `FGPX` block appends `stream_uv1` (`TEXCOORD_1` `f32x2` LE bytes, empty = absent, ADR-16579) and then `deform_weights` (one unorm8 per vertex, empty = absent, ADR-15400) after the morph targets, so a GPU-ready pak entry keeps the second UV set and the deform weight channel of cooked mesh v4; one version step for both fields (ADR-16983) | the reader reads v1, v2 and v3 in memory (sources `[1, 2, 3]`; a v3 block decodes through a private v3 layout); a cache: the next cook writes v4 | no: a pak entry, never a project file (`NOT_HANDLED` in the corpus-upgrade test) | ADR-16579, ADR-15400, ADR-16983; corpus `v3.bin` kept, `v4.bin` added |

**As planned for v0.7 (format batch 2; freeze Sat 2026-11-28; ADR-7724 one-step rule: one version step per format
since v0.6.0, a later change folds into that step).** Rows are appended by each batch-2 work.

| Format | Change | Migrator | `upgrade-project` | State |
|---|---|---|---|---|
| `decal` (`.decal.ron`) | 2 → 3: optional `texture` (custom cooked RGBA8 image, ADR-8121/8203) and, folded into the same step, optional footstep `surface` (ADR-8829); replaces the v0.6 `decal` row above (v0.6.0 shipped v2) | `migrate_decal_ron`, number-only from 1 and 2 | yes (`decal` row, unchanged) | landing: v07-fmt-decal-v3 (ADR-8829); corpus `decal/v3.ron` and `decal/v3-surface.ron`; the v0.6.0 loader refuses v3 with `decal prefab has version 3, but this engine reads version 2` |
| `lobby-keys` (the `regia.*` lobby data, not a file) | 1 → 2: optional `regia.mode` and `regia.playlist` (ADR-8897); a v1 lobby reads unchanged | none needed (v1 keys are a subset of v2) | no: lobby platform data, never a project file (`NOT_HANDLED` in the corpus-upgrade test) | on the line (playlist rotation, ADR-8897; integ-v07b ADR-10076); corpus `lobby-keys/v1.ron`, `v2.ron` |
| `lsreplay` (`*.lsreplay`, the lockstep match replay) | new v1 (ADR-8513) | none (first version); a newer file is refused | yes (listed, v1 left in place) | on the line (v07-net-land-replay-audit-stats); corpus `lsreplay/v1.bin` |
| `netcapture` (`*.netcapture`, a client capture with timing) | new v1 (ADR-8221, ADR-8890) | none (first version); a newer file is refused | yes (listed, never rewritten) | on the line (v07-net-land-capture-replay); corpus `netcapture/v1.bin`; its `format-hashes.ron` row was missing until the freeze (ADR-10183) |
| `hub-toml` (`hub.toml`, the lobby hub config) | new v1 (ADR-8648; not in the v0.6.0 table) | none (first version) | yes (`hub-toml`, v1 left in place) | on the line (lobby-hub-binary); corpus `hub-toml/v1.toml`, its `FROZEN.txt` line added by the freeze (ADR-10183) |
| `scene` (`.level.ron`, `.prefab.ron`) | 13 → 14: `LevelTerrain::sample_layout` (TerrainMap spacing, ADR-10079; the row in the v0.6 table above) | `migrate_v13_to_v14`, number-only | yes (`scene-level`, `scene-prefab`) | on the line; corpus `scene/v14.ron`, `scene/v14-cell-centered.level.ron` |
| net wire (`REGIA_NET_WIRE_VERSION`, a protocol constant, not a `format-hashes.ron` row) | 5 → 6 (one-round-trip resume, ADR-10067 channel ids) | none: peers of different wire versions refuse each other at the handshake | no (not a file) | on the line |
| `net-settings` (`config/net.ron`) | 3 → 4: `session.rate_control.first_flight` (ADR-10156's first flight, opt-in: default off by the lead's revised ruling, ADR-10231) | `migrate_net_settings`, number-only (source 3 added; a v1 to v3 file loads with the default) | yes (`net-settings`) | on the line (integ-v07-net); corpus `net-settings/v4.ron` |
| `netcapture` (`.netcapture`, new in v0.7) | 1, folded: record kind 11 `handshake` (the handshake's shortest round trip in front of the accept, so a replay anchors its clock as the run did; ADR-10231). Additive: a capture without the record loads and replays as before | none (the version does not move; the format has not shipped) | recognized, rewrites nothing (unchanged) | on the line (integ-v07-net); corpus `netcapture/v1.bin` unchanged; shape hash updated |
| Not on the line at the freeze run (ADR-10183): the Stage B sim-version step (`MATH_BITS_VERSION` still 1; v07-det-atan2-canon), `server-toml` 4 → 5 (only if the `--relay` off switch lands; v07-net-ki-hosting-lobby merged without it), `bake` (`.bake.ron`) 3 → 4 (only if v07-meshlayers-gi-export's ADR picks a shape change; not merged) | — | — | — | each lands with its own one-step row before the freeze run, or waits for batch 3 (v0.8) |
| `hub-toml` (`hub.toml`, the lobby hub config) | 1 → 2: `[relay]`, `[bans]` and `[log]`; a fresh file has `relay.enabled = true` and port 7812; the migrator writes `relay.enabled = false` so a v0.7.0 file does not open the relay port (ADR-10397). A missing `format_version` stays 1. AskReach keys under `[limits]` stay optional and are not inserted | `migrate_hub_toml`, number-only from 1 | yes (`hub-toml`) | on the v0.7.1 line (v071-net-hub-relay, ADR-10397); corpus `hub-toml/v1.toml` kept, `v2.toml` added; fuzz `net.hub_toml` |

**Format batch 3 (v0.7.0 → v0.8.0, proposed; the last batch that may change an existing frozen format, ADR-10625).** New formats of the v0.8 window; the lead
freezes their hashes with the v0.8 list. A second change to a format already bumped on the line folds into that step.

| Format | v0.7.0 → v0.8.0 | Migrator | `upgrade-project` | Status |
|---|---|---|---|---|
| `rig-graph` (`.riggraph.ron`, spec 104) | new v1 (controls, chains, constraints, mirror setup, pose presets) — proposed (ADR-10312) | none (first version); any other version is `no migrator from riggraph.ron vN` | yes (parses and checks v1, refuses other versions) | spec ready; work items R-01-R-05 (briefs 8170-8174); corpus `rig-graph/v1.ron`, fuzz `riggraph`; as built (R-02 `v08-rig-graph-format`): v1 registered (`check-formats` row, `format-hashes.ron` row, `upgrade-project` row, corpus, fuzz target, [`docs/formats/riggraph-ron.md`](../formats/riggraph-ron.md)), the `proposed-formats.ron` entry removed |
| `modeling-document` (`.model.ron`, spec 127) | new v1 (the modeling document's saved mesh, seed provenance and export path; ADR-10789 amends ADR-10315's "no new format" for the saved mesh state only) — proposed (ADR-10789) | none (first version); any other version is `no migrator from model.ron vN` | yes (checks v1 and leaves it byte for byte, refuses other versions) | built (work item `v08-pmodel-document`): `regia_asset_pipeline::modeling_document`, `check-formats` row, `format-hashes.ron` row, `upgrade-project` row, corpus `modeling-document/v1.ron`, fuzz test `modeling_document_ron_never_panics`, [`docs/formats/model-ron.md`](../formats/model-ron.md) |
| `netdemo-set` (`.netdemoset.ron`, spec 103 § 15.2) and `netdemo` view kind 2 (spec 103 § 15.1) | `netdemo-set`: new v1 (the per-level `.netdemo` recordings of one session in play order: `file`, `level`, `first_tick`, `last_tick`, `header_crc`). `netdemo`: view kind `2` (`own`, a client's own stream; a frame's tick at most its chunk's) folded into the unreleased 1 → 2 step of ADR-10748, no second step (O-SPECOUT, ADR-10868) | `netdemo-set`: none (first version); any other version is `no migrator from netdemoset.ron vN`. `netdemo`: ADR-10748's number-only step is unchanged (a v1 file has kinds 0 and 1 only) | `netdemo-set`: yes (parses and checks v1, rewrites nothing, refuses other versions). `netdemo`: unchanged | built (work item v08-specout-format-rows; corpus `netdemo-set/v1.ron`, `netdemo/v2.bin`, `netdemo/v2-own.bin`; fuzz targets `netdemoset`, `netdemo`); the maintainers run `cargo xtask check-formats --update` |
| `jewelry-build` (`jewelry.build` JSON, [`jewelry-build.md`](../formats/jewelry-build.md)) | 1 → 2: neutral `resolution.cart_mode` value `storefront_lines`; other fields unchanged (ADR-10521, ADR-14416) | `migrate_jewelry_build`, sources `[1]`; rewrites the schema id and historical cart spelling only; v1 remains readable, current bytes stay unchanged, unsupported majors are refused | yes (JSON schema-id probe, including escaped ids; idempotent write through `regia_project_upgrade`) | implemented; corpus `jewelry-build/v1.json` unchanged and `v2.json` added; fuzz target `jewelry.build` at 2; other jewelry interfaces and the separate viewer-package formats keep their versions |

**Format batch 3 rows from spec 130 (audio DSP graph, ADR-10313; v0.7.0 → v0.8.0).** Batch 3 is the last batch that
may change an existing frozen format; batch 4, frozen at the v0.9 feature freeze, is additive only (new families, no
change to a format of batches 1 to 3; ADR-10625 point 1). Designed, not built; the v0.8 changes of spec 130 § 12
build them and move each row's status.

| Format | Change | Migrator | `upgrade-project` | Status |
|---|---|---|---|---|
| `dsp-graph` (`config/audio_graph.ron`, the project's DSP graph: control-rate modulators — constant, LFO, seeded stepped random, bus-meter follower, patch parameter, game-set value — and their modulations onto live mixer and patch targets, plus the canvas layout; `audio-buses` and `audiopatch` stay unchanged; spec 130 § 4) | new v1 (version peeked before the typed parse, unknown fields refused, ADR-8553) | none (first version); a newer file is refused | yes (recognizes v1, refuses other versions) | built (work item v08-dsp-format, ADR-10313; `regia_audio::dsp_graph`, `docs/formats/audio-graph-ron.md`, corpus `dsp-graph/v1.ron`, fuzz `dsp_graph_ron`) |
| `hub-toml` (`hub.toml`, the lobby hub config) | 2 → 3: optional `limits.per_address_ceiling_per_sec` and `limits.peers_per_address` (ADR-10900, written as "v2" on the unreleased v0.8 line; renumbered 3 by the v0.7.x forward merge because v0.7.1 shipped its relay as v2, ADR-11115). A v2 file may carry the two keys; a v1 file may not | `migrate_hub_toml`, number-only from 2 (from 1 it also appends the relay off, ADR-10397) | yes (`hub-toml`) | on the line (integ-v08k, ADR-11115); corpus `hub-toml/v3.toml` added, `v2.toml` is the released v0.7.x default |

**Format batch 3 rows from spec 123 (match saves, ADR-10109; v0.7.0 → v0.8.0; historical "last batch that may add
formats" wording superseded by ADR-10625 point 1: batch 3 is the last batch that may change an existing frozen format,
with rows due Wed 2026-12-16 and the v0.8 freeze on Sat 2026-12-19, and batch 4 is additive only until Sun 2027-01-10).**
Designed, not built; the v0.8 changes of spec 123 § 16 build them and move each row's status.

| Format | Change | Migrator | `upgrade-project` | Status |
|---|---|---|---|---|
| `match-save`: `<save>.matchsave`, a saved multiplayer or local match (magic `RMSV`: header, BLAKE3-hashed `world`, `seats`, `rules`, `game:<name>`, `thumbnail`, `pending` and optional `pause` sections, trailing BLAKE3; user data; spec 123 § 4) | new v1 | migrated on read; a newer container is refused (`match_save_newer_format`); the world's sim version follows the game's migrators (spec 123 § 10) | no (user data; `regia match upgrade <file>` rewrites one save) | built (work item v08-msave-format, ADR-10372) |
| `.detlog` (`regia_detsim` input log, `INPUT_LOG_VERSION`) | 1 → 2: header `start_save`, `log_id`, content hash (spec 123 § 11.2); first `format-hashes` row | v1 reads with no start save | no (recordings) | built (work item v08-msave-format, ADR-10372) |
| `lobby-keys` | 2 → 3: optional `regia.save`, `regia.save_label`, `regia.save_tick`, `regia.seats` (spec 123 § 7.1) | v2 reads unchanged | no (not a file) | proposed (ADR-10109) |
| `rules-ron` (`.rules.ron`) | 1 → 2: optional `allow_save` per phase (spec 123 § 12) | number-only | yes | proposed (ADR-10109) |

**As planned for v0.8 (format batch 3; rows due Wed 2026-12-16, freeze Sat 2026-12-19; ADR-7724 one-step rule).**

| Format | Change | Migrator | `upgrade-project` | State |
|---|---|---|---|---|
| `terrain-mesh-layers-cooked`: `<map>.meshlayers` (spec 121 § 9.2 item 2b; [`docs/formats/terrain.md`](../formats/terrain.md) § 13) | 2 → 3: one pages body after the count body (64-byte footprints, 48-byte members, the sparse directory, ground bands, 16-byte ground-tile records, pinned-cell bits), hashed in 65,536-byte blocks whose BLAKE3 list sits in the head (`pages_len`, `pages_hashes`). The lattice axis is not stored. A version 1 or 2 file loads by building those pages; its `content_hash` is the version 3 hash | binary, in the loader (`cooked::migrate_canonical`: decode then encode at version 3) | yes (`upgrade_cooked_mesh_layers` / `cooked::migrate_file`; `regia upgrade-project --write`) | on the line (work item v08-support-pages-format, ADR-10407; corpus `terrain-mesh-layers-cooked/v3.bin`; v1.bin and v2.bin unchanged; no v0.5.0 fixture of this format is in the corpus; fuzz `terrain.mesh_layers_cooked_pages`) |

**Format batch 3 (v0.8; rows due Wed 2026-12-16, freeze Sat 2026-12-19; ADR-7724 one-step rule).**

| Format | Change | Migrator | `upgrade-project` | State |
|---|---|---|---|---|
| `terrain-mesh-layers` (`.meshlayers.ron` and `.passages.ron`, spec 121 § 9.1, spec 26 § 2a.10) | 1 → 2: optional layer fields `render_only` and `cover` (ADR-10408). A passages file steps with no shape change; `TunnelLayout.version` is unchanged | number-only (`rewrite_ron_version`, `mesh_layers_migration_sources` `[1]`). A v1 file reads as v2 | yes (`migrate_terrain_mesh_layers`, both suffixes) | landing: v08-cliff-shells-land (ADR-10408); corpus `terrain-mesh-layers/v2.ron` and `terrain-mesh-layers/v2-passages.ron`; fuzz `terrain.mesh_layers` |

**Format batch 3 (v0.7.0 → v0.8; FORMAT-BATCH-3, KI-ED-072).** One step from the version v0.7.0 shipped
(ADR-7724). FORMAT-BATCH-3 status: `matinst` 2 → 3 landed (ADR-10463). The maintainers run
`cargo xtask check-formats --update` (the schema fingerprint is unchanged; the version constant moved).

| Format | v0.7.0 → v0.8 | Migrator | `upgrade-project` | Status |
|---|---|---|---|---|
| `matinst` (`.matinst.ron`) | 2 → 3: stored fields unchanged; `parent` may name another `.matinst.ron`; `resolve_chain` walks at most 8 instances, child wins, a repeated path is `instance_cycle` (ADR-10463) | number-only (`v2_to_v3`; sources `[1, 2]`); a v1 or v2 file loads as v3; version 4 is `FormatError::NewerVersion` | yes (`migrate_matinst` already loads and resaves; that function is not edited) | landed (work item v08-matinst-chain-v3, ADR-10463); corpus `matinst/v2.ron` still loads, `matinst/v3.ron` added |

**As planned for v0.8 (format batch 3; rows due Wed 2026-12-16, freeze Sat 2026-12-19; ADR-7724 one-step rule).** Rows are appended by each
batch-3 work.

| Format | Change | Migrator | `upgrade-project` | State |
|---|---|---|---|---|
| `pak` (`.fpak`, [`docs/formats/pak.md`](../formats/pak.md)) | 1 → 2: `PakEntry.hash` (u64, the blake3 prefix of the entry's stored bytes), checked on the entry's first read, `pak_entry_corrupt` on a mismatch (KI-WD-049, ADR-10292 (4), ADR-10539) | load: the v1 TOC decodes with `hash == 0` ("not recorded", never checked), sources `[1]`; bytes: `regia_asset::upgrade_pak_bytes` rewrites v1 as v2 (data area and content hash kept); `regia cook` writes v2 | registered as `migrate_pak` calling `upgrade_pak_bytes` (commit `ab619c3462`, ADR-10539, ADR-16592) | built on work branch v08-fpak-entry-hash; corpus `pak/v1.fpak` kept, `pak/v2.fpak` added; upgrade-project dry-run/current/corrupt/rollback/runtime tests added |
| `scatter` (`.scatter.ron`, [`docs/formats/terrain.md`](../formats/terrain.md) § 2) | 2 → 3: optional set-level `placement_origin` (`MapEdge`, the default, or `World(origin, altitude_range)`), read by the runtime field, the forest query and the HLOD cook (KI-WD-040(a), ADR-10530). The cooked payload moves 1 → 2 (the origin is appended to the postcard body) | in the loader: `ScatterSet::from_ron` reads a v2 file with `MapEdge` and stamps v3 (sources `[1, 2]`); `ScatterSet::from_cooked` reads a cooked v1 payload with its own shape (`MapEdge`) | yes (`migrate_scatter`, unchanged: load and re-save) | built (work item v08-scatter-placement-origin, ADR-10530); corpus `scatter/v3.ron` (world-anchored) beside `v2.ron`; a version word of 4 is refused with `unsupported scatter rule version 4, expected 3` |
| `baked-gi` (`.fgiv`) | 5 → 6: a fifth SH record per probe, `GiComponent::ExtraSuns` (`GI_COMPONENTS` 4 → 5, 16 bytes per probe), and `BakeLights::extra_suns` (at most three `BakeSun`), the extra suns' bounce apart from the scene sun's (KI-GI-004 volume half, ADR-10204 decision 3); the renderer's buffer keeps four records, the extra suns folded into the sun bounce, until its lookup reads the fifth | binary, in the reader: v1 to v5 read with a zero `ExtraSuns` record per probe and no extra suns (`migrate_baked_gi_file`, sources `[1, 2, 3, 4, 5]`); `to_bytes_v5` and older refuse extra suns | yes (`baked-gi` row unchanged: `migrate_baked_gi_file`) | landing: v08-fgiv-extra-suns (ADR-10494); corpus `baked-gi/v5.fgiv` (v0.7.0 tag's writer) and `baked-gi/v6.fgiv`; a v0.7 reader refuses v6 with `unsupported baked GI volume version 6 (this build reads 5)` |
| `matgraph` (`.matgraph.ron`) and `matfunc` (`.matfunc.ron`), one step for both | matgraph 5 → 6: optional `SwitchDecl::tiers` (a switch value per render profile name, KI-ED-072) and optional `Node::Code` `outputs` (several typed outputs read as `node.output`, KI-ED-075); matfunc 4 → 5: Code `outputs` inside functions. Both empty by default (the v5 / v4 meaning) and not written when empty; the fingerprints add `serde_variant_shapes::<Node>()` so a struct-variant field is part of the shape | number-only (`v5_to_v6`, `matfunc_v4_to_v5`; sources `[1, 2, 3, 4, 5]` and `[1, 2, 3, 4]`); a newer version word is refused with `NewerVersion` | yes (`migrate_matgraph` / `migrate_matfunc` load and resave; no code change) | built (v08-matgraph-format-v6, ADR-10496; ADR-10203 (5b, 5c)); corpus `matgraph/v6.matgraph.ron`, `matfunc/v5.matfunc.ron` with their `FROZEN.txt` lines; `COOKED_MATGRAPH_VERSION` is 2 (one permutation per distinct tier set; a version 1 payload migrates onto every tier, ADR-15812); `format-hashes.ron` by the lead (`cargo xtask check-formats --update`) |
| `ui` (`.ui.ron`) | 11 → 12: widget variants `lobby_room` (teams, words, `localized`, `manual`), `lobby_chat` (`max_lines`, words, `localized`, `manual`) and `join_status` (stage and failure words, `localized`, `manual`); the rows stay runtime data (N-27's definition half, ADR-10308 decision 6) | `ui_v11_to_v12`, number-only (`ui_migration_sources` adds 11); version 13 is refused | yes (`migrate_ui` calls `regia_ui::upgrade_ui_ron`, unchanged) | built (work item v08-ui-ron-lobby-widgets, ADR-10499); corpus `ui/v12.ui.ron`; the maintainers run `cargo xtask check-formats --update` |
| `audiopatch` (`.audiopatch.ron`) | 2 → 3: `PatchBindingDef.source` is `Component` or `Resource` (serde default `Component`; `Resource` reads the named reflected resource). A v2 file has no `source` and keeps the component binding | `migrate_patch_v2_to_v3` stamps the version; a v1 or v2 file that already sets `source: resource` is refused (`set version: 3`). Sources `[1, 2]` | yes (`migrate_patch` is unchanged: the loader migrates, then `bump_ron_version` stamps `PATCH_VERSION`) | this change (v08-audiopatch-resource-binding, ADR-10469); corpus `audiopatch/v1.ron`, `audiopatch/v2.ron`, `audiopatch/v3.ron`. The maintainers run `cargo xtask check-formats --update` |
| `visual-log` (`<name>.vislog`, a saved visual-log recording; [`docs/formats/visual-log.md`](../formats/visual-log.md)) | new v1: ring limits, dropped count, retained frames with per-entity lines and texts, entity names (KI-ED-105 (b), ADR-10212 § 6, ADR-10532) | none (first version); the migrator slot refuses version 0 (`visual_log_unsupported_version`) and any newer version (`visual_log_newer_version`) | yes (`visual-log`, listed, never rewritten) | built (work item v08-vislog-recording-v1, ADR-10532); corpus `visual-log/v1.vislog`; fuzz target `visual-log`; the maintainers run `cargo xtask check-formats --update` |

**As planned for v0.8 (format batch 3; historical "last batch that may add formats" wording superseded by ADR-10625
point 1: batch 3 is the last batch that may change an existing frozen format, with rows due Wed 2026-12-16 and the v0.8
freeze on Sat 2026-12-19, and batch 4 is additive only until Sun 2027-01-10; ADR-7724 one-step rule).** Rows are
appended by each batch-3 work.

| Format | Change | Migrator | `upgrade-project` | State |
|---|---|---|---|---|
| `physics-layers` (`config/physics.ron`), registered in this step | 1 → 2: `format_version` and `layers: [(id, name)]` (stable ids, KI-ED-083); pairs unchanged (by name). Removing a layer keeps every other id; `CollisionLayer::index` keeps its name and stores the id. No scene change and no scene version bump (scene stays 15) | `LayerFile::migrate_v1` in the loader: each id is the old list index (the index v1 colliders store); sources `[1]`; a version word other than 1 or 2 is refused with the version message | no row yet (`NOT_HANDLED` in `format_corpus_upgrade` with the reason): the runtime and editor read v1 in memory and the editor's first matrix edit writes v2; the `upgrade-project` row is owed to the freeze (the lane did not own `upgrade_project.rs`) | built (v08-phys-layer-stable-ids, ADR-10531); corpus `physics-layers/v1.ron`, `v2.ron` with `FROZEN.txt` lines; fuzz target `physics-layers`; `format-hashes.ron` row added by hand (BLAKE3 of the fingerprint), the lead confirms with `cargo xtask check-formats --update` |
| `opaque-blob` (`.blob.ron`, opaque blob descriptor, ADR-13213; [`docs/formats/opaque-blob.md`](../formats/opaque-blob.md)) | new v1 | none (v1 is the first version); a newer file is refused (`opaque_blob_version`) | yes (listed, v1 passes through) | this change (v082-partner-cook-opaque-entries); corpus `opaque-blob/v1.ron` |
| `terrain-mesh-layers-cooked` (`<map>.meshlayers`, canonical section) | 3 → 4: v4 head is the v3 head plus `origin_mm: [i32; 2]` (lattice center, world mm). `[0, 0]` is the v3 centered lattice. `LatticeConstants` is unchanged. World X/Z = `origin_mm[axis] + vertex_mm(i)` everywhere (sim lattice, presentation triangles, mouth rings, and `MeshLayersCookRequest::origin`), refusing `geom_extent_too_large` when `\|origin_mm[axis] + vertex_mm(i)\| >= 2^24` (ADR-13931) | in memory: v1, v2 and v3 load with `origin_mm = [0, 0]`; `content_hash` is of the migrated v4 section, so a v3 file and a centered v4 cook agree | yes (rewrite v3 to v4 with origin `[0, 0]`) | design only (ADR-13931). Not built. Must land before the 2026-12-19 freeze or the `meshlayers_ground_offset` refusal stays until batch 4 ends |
| `meta` (`.meta`) | 3 → 4 (ADR-13933, ADR-13956, ADR-14068; v3 shipped in v0.8.1): adds `lossless_clip_names` and `BvhRetarget.setup`. A v3 file drops `lossless_clip_names` (v3 importers ignored it); v2 → v3 still drops `support_box` and `sites`. 4 → 5 (ADR-16599; v4 shipped in v0.9.1): adds static-mesh `attach_points: [(name, position, rotation)]`, which a v4 file drops (v4 importers ignored them). Every unrelated setting is preserved | `migrate_v3_to_v4`, `migrate_v4_to_v5` (`settings_without_key`); sources `[1, 2, 3, 4]` | yes (`migrate_meta`, unchanged) | ADR-13933, ADR-13956, ADR-14068, ADR-16599; corpus `meta/v4.ron` + `meta/v5.ron` + FROZEN lines; `meta_schema_fingerprint` includes `attach_points` and its fields |
| `motiondb-cooked` | 3 → 4: `host_distance_clips`, the indices of clips a cook stored arc lengths for even when `distance_matched` is false (ADR-13933). A v3 payload loads as v4 with that list empty and keeps its arc lengths. The source `.motiondb.ron` stays version 2; the names are a cook argument, not a source field | `migrate_cooked_motiondb`; sources `[1, 2, 3]`. A version above 4 is `UnsupportedFormatVersion { supported: 4 }` | yes (the `motiondb-cooked` row; `current` follows `COOKED_MOTIONDB_VERSION`) | ADR-13933; corpus `motiondb-cooked/v4.bin` is `v3.bin` rewritten by the migrator; fuzz target `motiondb-cooked` already tracks the constant. The maintainers run `cargo xtask check-formats --update` |

Layouts that stay out of `format-hashes.ron` (ADR-13931): `outbox.ron` (one install's upload ledger), the layered nav
bake `RLNB` (in-memory bytes behind `LAYERED_NAV_BITS_VERSION` and the bake's `content_hash`), the `GeomState` snapshot
(`SNAPSHOT_VERSION`, a runtime section, not a project file) and the pipeline cache `FPCH` (a device file discarded on
a version or key miss). `lod_classes.toml` version 1 is authored cook input and still needs its own row (additive;
batch 4 may add it). `release-signature` is already registered (ADR-8846).

**Format batch 3, design rows (v0.8.0 → next; ADR-12507; one step from the version v0.8.0 shipped, ADR-7724).**

| Format | Change | Migrator | `upgrade-project` | State |
|---|---|---|---|---|
| `scene` (`.level.ron`, `.prefab.ron`) | 15 → 16: the `LevelFolders` resource (Outliner folders, empty ones included), the `CreationOrdinal` component (Outliner creation order), the `LightLayers` mask on point and spot lights, and the `WaterBody` and `FogVolumeComponent` components; every addition optional, so a v15 file loads unchanged | `migrate_v15_to_v16`, number-only | yes (`scene-level`, `scene-prefab`) | built; corpus `scene/v16.ron`; fuzz target `scene.outliner`; the lead moves the hash |
| `editor-view-state` (`.regia/editor_view.ron`) | 1 → 2: `LevelView.panes` (each orthographic pane's kind and camera by pane index; restored only into a pane of the same kind) | `view_state_migration_sources` `[1]`: a v1 file keeps its perspective camera and has no pane cameras | yes (version rewrite) | built; corpus `editor-view-state/v2.ron` |
| `editor-layout` (`editor_layout.ron`, named layouts) | 3 → 4: utility panel tabs saved as `utility:<id>` (ADR-10216 KI-ED-117 (i)); the shape is unchanged | `layout_migration_sources` `[1, 2, 3]`, number-only | yes (version rewrite) | built; corpus `editor-layout/v4.ron` |
| imported-model prefab (`prefab/model` cooked sub-asset, PO-247) | new cooked sub-asset beside `#model` (`regia_asset::ModelPrefab`, version 1, postcard, read-only by origin; ADR-10191 (5), KI-ED-047) | none (new format) | cooked: the cook rebuilds it | designed, not built (ADR-12507 (5)) |
| `scene` `PrefabOverride.via` (PO-249) | folds into 15 → 16: optional `via: [Guid]` override path, ancestors' local ids outermost first (KI-ED-033/035) | `migrate_v15_to_v16`: absent `via` = empty (every copy) | yes (version rewrite) | format and loader built (ADR-12507 (6a)); corpus `scene/v16.ron`; editor writers not yet |
| `prefab-variant` and `level-variant` (PO-249) | 1 → 2: both embed the scene override record, so `via` changes their shape (their `check-formats` fingerprints include `PrefabOverride`) | `migrate()` arm 1 → 2 (no data change: absent `via` = empty); `regia upgrade-project` loads and re-saves | yes | built (ADR-12507 (6a)); corpus `prefab-variant/v2.ron`, `level-variant/v2.ron`; a level variant keeps `via` and does not use it (level guids are unique) |
| `scene` `EntityRef` (PO-249) | folds into 15 → 16: `Entity` fields written as `EntityRef(guid)` (KI-ED-032); `COOKED_SCENE_VERSION` moves with it | a raw v15 entity id loads as `Entity::PLACEHOLDER` with one warning per file | yes, reports the placeholder count | designed, not built (ADR-12507 (6b)) |
| `animedit` (`.animedit.ron`, [`docs/formats/animedit-ron.md`](../formats/animedit-ron.md)) | 1 → 2: optional per-clip `trim_end` (seconds kept from the trimmed start, a crop) and `time_scale` (a stretch: 2.0 plays the kept range in twice the time), written by the Clip panel's end drag (a plain drag crops, Alt stretches); `apply_to_clip` crops, then scales every track's times (cubic tangents divided by the scale) (ADR-12509, P-213) | number-only (`VersionStep` 1 → 2; a v1 file has neither field) | yes (`migrate_animedit`) | built (work item `v09-ui-parity-nice-formats`); corpus `animedit/v2.ron` + FROZEN line, fuzz fixture `animedit-ron.ron` at v2; the maintainers run `cargo xtask check-formats --update` |
| `sequence` (`.seq.ron`, [`docs/formats/seq-ron.md`](../formats/seq-ron.md)) | 6 → 7: optional `Sequence.length` (seconds; shorter than the content crops playback, longer holds the last state); a v6 file keeps its length derived from the content; the editor's sequence end drag writes it, Alt stretches every time instead (ADR-12509, P-213). Section crop and stretch use the existing `start`, `end`, `offset` and `speed` | number-only (`VersionStep` 6 → 7) | yes (`migrate_sequence`) | built (work item `v09-ui-parity-nice-formats`); corpus `sequence/v7.seq.ron` + FROZEN line, fuzz fixture `seq-events.example.ron` at v7; the maintainers run `cargo xtask check-formats --update` |
| `tilemap` (`.tilemap.ron`, [`docs/formats/tilemap-ron.md`](../formats/tilemap-ron.md)) | 2 → 3: optional `TileDef.scene` (a relative scene or prefab path placed once per painted cell at the cell center, `TileMapAsset::scene_tiles`); the cell's existing flip bits orient it (the eight flip combinations are the four quarter turns with or without a mirror, `TileFlags::orientation`), so no per-cell field is added (ADR-12509, P-248) | number-only (`VersionStep` 2 → 3; a v2 file has no scene tile) | yes (`migrate_tilemap`) | built (work item `v09-ui-parity-nice-formats`); corpus `tilemap/v3.ron` + FROZEN line, fuzz fixture `tilemap.example.ron` at v3; the maintainers run `cargo xtask check-formats --update` |
| `model-prefab` (`prefab/model` sub-asset of every imported model, `regia_asset::ModelPrefab` in an `FCKD` cooked file, [`docs/formats/model-prefab.md`](../formats/model-prefab.md)), registered in this step | new v1: `{ format_version, model }`, the id of the same source's `model` sub-asset (no path, no name); it instantiates as one root named for the source's stem that draws the whole model, opens read-only in the editor and is never saved over; **Create prefab from** (`editor.prefab_from_model`) writes an editable copy. The glTF importer moves to 1.16.0, FBX/OBJ/PLY/STL to 1.4.0 and USD to 1.2.0 so every cache re-imports (ADR-10191 (5), ADR-13582, P-166) | none (first version; a later version bumps the model importers too) | yes (reported current; `model_prefab_file_version` probe skips other cooked types) | built (work item `v09-ui-parity-nice-formats`); corpus `model-prefab/v1.bin` + FROZEN line, fuzz target `model-prefab`; the maintainers run `cargo xtask check-formats --update` |
| `material` (`.material.ron`) | folds into 8 → 9: optional `weathering` (`wear`, `age`, `dirt`, a mask slot and the look of the three layers) and `bent_normal_map`; cooked standard material 10 → 11 carries both (cooked 4 to 10 still load) (ADR-16670) | number-only (`migrate_material_v8_to_v9`; a v8 file has neither, and one that holds either block is refused) | yes | built; corpus `material/v9-weathering.ron`; fuzz target `material`, and `weathering_import` for the glTF extras |

**Format batch 3 designs (PO-252, PO-254, PO-256, PO-257; ADR-13932).** Written, not built. PO-255
(`.fgiv` 5 → 6) already has its row above (ADR-10494). A row that changes a frozen format still needs its
migrator, corpus and `upgrade-project` entry before the v0.8 freeze (2026-12-19). ADR-10625 point 1: this
is the last batch that may change an existing frozen format.

| Format | Change | Migrator | `upgrade-project` | State |
|---|---|---|---|---|
| LP solver (not a file; `OrcaSolver` in the lockstep avoidance step) | new variant `LpV2`: in `agent_line` only, overlap and a surface gap under `ORCA_LP_V2_TICK_MS = 20` of relative travel use `add(v, u)` instead of half of `u`, plus one extra 512 Q-units of inward margin (1024 total) on those planes (ADR-13932 (1)). Do not edit `plane_for`. Acceptance `max_body_overlap == 0` is only under `LpV2`. `StageA` and `Lp` stay, pin `0x6ad94cefd7ba8a30` included | none (opt-in variant; old solvers unchanged) | no (not a file) | designed, not built (ADR-13932) |
| AI rules version (`AiRules.version`, handshake; not its own file) | 2 → 3: `Ringed.candidate_order` `Slot` (default, today's visit order, omitted when `Slot`) or `Nearest` (the k smallest `(dist_sq, slot)` after an uncapped `within_mut` walk, then score; not `first_k_within_by`) (ADR-13932 (2)). `for_version(3)` is `ringed_default` with `Slot`. `Nearest` only when the document writes the field. Version 1 stays the default. Version 2 pins stay | serde default `Slot`; a version word above 3 is `ai_rules_unknown_version` | no (not a file) | designed, not built (ADR-13932) |
| AI cadence wire (`AiCadenceWire`; not a registered file format) | optional `keep_absent: bool`, default false, omitted when false. When true, `due_units` uses the keep-absent queue (ADR-13932 (3)). `due_units` at the default stays | serde default false | no (not a file) | designed, not built (ADR-13932) |
| match-flow pause row (`SeatPauseUse.player` and `MatchFlow.pause_pending_player`; the match-save rules section) | field `player: u64` on the row, default 0. `set_seat_player` stores the key on the seat even when no pause row exists, in `MatchFlow.pause_pending_player` (serde default empty, omitted when no seat has one), so the key round-trips in the rules section. `carry_seat_state` moves that field with the seat. `bump_pauses` and `bump_ticks` copy it onto a new row. Once a row exists, the stored key is `row.player`. A stored key of 0 means unknown only when the row is absent or `row.player` is 0. Reset when `row.player` is non-zero and different, and every `set_seat_player` writes the new key into `row.player`, including on a reset (ADR-13932 (4)). A row `{player: 42, pauses: 1}` and a stored key of 0, then `set_seat_player(7)`, resets pauses and sets `player` to 7. The proof hash gains `player`. `rules_state_schema_fingerprint` gains `player` and `pause_pending_player`. The container version stays 1 | serde default 0 on `player`, omit when 0; `pause_pending_player` omitted when empty | no (not a file; not a `match-save` container bump) | designed, not built (ADR-13932) |
| `cooked-mesh` | far level at cook time (own vertex range; LODs share one vertex array today) and a compact tangent stream (KI-RN-011 (b), KI-RN-016 (b)) | not written | not written | proposed, no change (ADR-13932 (5) option A). Options B (version 4, per-LOD ranges) and C (compact tangents) wait on the owner. After 2026-12-19 neither can be a cooked-mesh shape change |
| `nav-cell` | 3 → 4 layered: `layers: u8` after links, then per extra layer `f32 y`, `f32 ceil`, `u8 area` per cell; v3 loads as one layer (KI-WD-035, ADR-13932 (6) option A) | not written (v3 would load as one layer; sources would gain 3) | no blob rewrite (cells re-cook) | proposed, owner open (ADR-13932 (6)). Option A is the recommendation and must land before 2026-12-19 if accepted. Option B never bumps nav-cell. Option C (defer to v0.9) is illegal after ADR-10625 |

**`.ui.ron` v0.9 step (ADR-14598; one step from the version v0.8.0 shipped, ADR-7724; rows due Wed 2026-12-16).**

| Format | Change | Migrator | `upgrade-project` | State |
|---|---|---|---|---|
| `ui` (`.ui.ron`) | 12 → 13: optional third `list` element `(mode?, selected?)` (`ListSelectionDef`; mode `none`, `single`, `multi`; ADR-10239 § 7a) and text-input filter `named("<name>")` resolved in `UiInputFilters` (`TextFilterDef::Named`; ADR-10239 § 7b); the designer lint codes `list_selection_invalid` and `text_input_filter_unknown` | `ui_v12_to_v13`, number-only (`ui_migration_sources` adds 12); version 14 is refused, and a v12 reader refuses v13 with its version message | yes (`migrate_ui` calls `regia_ui::upgrade_ui_ron`, unchanged) | built (work item v09-edui-092, ADR-14598); corpus `ui/v13.ui.ron`; fuzz target `ui-selection`; `cargo xtask check-formats --update` changes the `ui` row |

**v0.9 editor UI foundation format bundle (ADR-14432; O-FMT4 split: class-(a) frozen format changes land in batch 3, class-(b) new families land in batch 4).**

| Format | Change | Migrator | `upgrade-project` | State |
|---|---|---|---|---|
| `level-dir` (`<name>.level.d/level.ron`) | 1 → 2 (batch 3, VCS-12): optional `LevelDirFile::entity_naming` (`EntityNaming::{Guid, Readable}`, default `Guid`, omitted when `Guid`); readable entity files use `<slug>-<32hex>.entity.ron` | `level_dir_migration_sources` `[1]`; v1 headers read as `EntityNaming::Guid` | yes (`plan_level_dirs` + `upgrade_level_dir`) | built (ADR-14432); corpus `level-dir/v2.ron` |
| `logic` (`.logic.ron`) | 2 → 3 (batch 3, LOG-06): optional `comment_frames: Vec<LogicCommentFrame>` and `reroutes: Vec<LogicReroute>`, empty by default and omitted when empty | `logic_migration_sources` `[1, 2]`, version-only | yes (`migrate_logic`) | built (ADR-14432); corpus `logic/v3.logic.ron` |
| `statetree` (`.statetree.ron`) | 2 → 3 (batch 3, LOG-14): optional `StateDef::enter_bind: BTreeMap<String, ContextBinding>` (`Blackboard(String)` or `OwnerField { component, field }`), empty by default | `state_tree_migration_sources` `[1, 2]`, `migrate_ron_to_latest` | yes (`migrate_statetree`) | built (ADR-14432); corpus `statetree/v3.statetree.ron` |
| `matgraph` (`.matgraph.ron`) | 6 → 7 (batch 3, MAT-07, MAT-10, MAT-11): optional `shared_param_sets`, `layers: Vec<MaterialLayerSlot>`, `Node::SharedParam`, `Node::NamedRerouteDecl`, `Node::NamedRerouteUse` | `v6_to_v7`, sources `[1..=6]` | yes (`migrate_matgraph`) | built (ADR-14432); corpus `matgraph/v7.matgraph.ron` |
| `matfunc` (`.matfunc.ron`) | 5 → 6 (batch 3, MAT-14): optional `category`, `description`, `expose_to_library`, and optional `FunctionInput::{optional, default}` | `matfunc_v5_to_v6`, sources `[1..=5]` | yes (`migrate_matfunc`) | built (ADR-14432); corpus `matfunc/v6.matfunc.ron` |
| `matparams` (`.matparams.ron`, [`docs/formats/matparams-ron.md`](../formats/matparams-ron.md)) | new v1 (batch 4, MAT-07): project-wide shared material parameter set (`MaterialParamSet`, `SharedParamDecl`) | none (first version) | yes (`matparams`, listed) | built (ADR-14432); corpus `matparams/v1.matparams.ron`, fuzz target `matparams` |
| `matlayer` (`.matlayer.ron`, [`docs/formats/matlayer-ron.md`](../formats/matlayer-ron.md)) | new v1 (batch 4, MAT-10): reusable material layer asset (`MaterialLayer`) | none (first version) | yes (`matlayer`, listed) | built (ADR-14432); corpus `matlayer/v1.matlayer.ron`, fuzz target `matlayer` |
| `cooked-clip` (`.fckd`) | 3 → 4 (batch 3, ANI-02, ANI-06): `Notify::duration: Option<f32>`, `NamedCurve::{pre, post}` and `PropertyTrack::{pre, post}` (`CurveExtrapolation`) | binary postcard v1/v2/v3 decoders (`clip_migration_sources` `[1, 2, 3]`) | yes (`migrate_cooked_clip`) | built (ADR-14432); corpus `cooked-clip/v4.fckd` |
| `animedit` (`.animedit.ron`) | additive fold into unreleased v2 (batch 3, ANI-02, ANI-06): `Curve::{pre, post}`, `PropertyTrack::{pre, post}`, `Notify::duration` (all default/omitted) | v1 → v2 unchanged (`animedit_migration_sources` `[1]`) | yes (`migrate_animedit`) | built (ADR-14432); corpus `animedit/v2-extrap-ranged.ron` beside frozen `v2.ron` |
| `drivers` (`.drivers.ron`) | 1 → 2 (batch 3, ANI-02): `Driver::curve` embeds `Curve::{pre, post}` (`CurveExtrapolation`, default `Hold`, omitted when `Hold`) | `DriverSet::from_ron_str` v1 → v2 (`drivers_migration_sources` `[1]`) | yes (`migrate_drivers`) | built (ADR-14432); corpus `drivers/v2.ron` |
| `shots` (`.shots.ron`) | 3 → 4 (batch 3, SEQ-09, SEQ-12 / PO-235): scalar and rotation tail control keys allowed past `shot.duration`; optional `Shot::{takes, active_take}` (`ShotTake`) | `v3 → v4`, sources `[1, 2, 3]` | yes (`migrate_shots`) | built (ADR-14432); corpus `shots/v4.shots.ron` |
| `sequence` (`.seq.ron`) | additive fold into unreleased v7 (batch 3, SEQ-06, SEQ-07, ANI-02): optional `Sequence::folders` (`TrackFolder`), `Track::{folder, pre_extrap, post_extrap}` (`CurveExtrap`), `Channel::Effect(Vec<EffectSection>)` | v1..v6 → v7 unchanged (`sequence_migration_sources` `[1..=6]`) | yes (`migrate_sequence`) | built (ADR-14432); corpus `sequence/v7-folders-effect-extrap.seq.ron` beside frozen `v7.seq.ron` |
| `vfx` (`.vfx.ron`) | 8 → 9 (batch 3, FX-01): optional `SystemModule::{parameters, param_bindings}` (`VfxParamDef`, `VfxParamValue`, `VfxParamBinding`) | `v8 → v9`, sources `[1..=8]` | yes (`migrate_vfx`) | built (ADR-14432); corpus `vfx/v9.vfx.ron` |
| `vfx` (`.vfx.ron`) | 9 → 10 (ADR-7724, ADR-16090): host art (`RenderModule::{texture, uv_rects, material}`, `Premultiplied`, ADR-16083), `RenderModule::graph` (ADR-16099), additive `ShapeDef::Ring { radius }` and optional `UpdateModule::ground_follow` (`GroundFollowDef { reach, height }`, ADR-16077) | `v9 → v10`, sources `[1..=9]`; a v9 file that uses any of them is refused | yes (`migrate_vfx`) | built (ADR-16077, ADR-16083, ADR-16099) |
| `vfx` (`.vfx.ron`) | folded into unreleased v10 (ADR-7724, ADR-17557): optional `RenderModule::motion_vectors` (`MotionVectorsDef { texture, strength }`), omitted when `None` | `v9 → v10` refuses a v9 file that uses it; a v10 file without it loads with none | yes (`migrate_vfx`) | built (ADR-17557); corpus `vfx/v10-motion-vectors.vfx.ron` beside frozen `v10.vfx.ron` |
| `scene` (`.level.ron`, `.prefab.ron`) | folded into unreleased v16 (ADR-15125): optional `LevelEffectInputs` resource and `EffectInputOverrides` component; v15 and a v16 file without them load with no overrides | `migrate_v15_to_v16` stays number-only plus the settings respell; it does not insert the record | yes (`scene-level`, `scene-prefab`; resave does not invent overrides) | built (ADR-15125); corpus `scene/v16-effect-inputs.ron` beside frozen `scene/v16.ron`; fuzz target `scene.effect_inputs` |

**Saved Tests-panel presets (`config/test_presets.ron`, format `test-presets` v1, ADR-15233).** A project file the Tests panel writes and `regia test --preset` reads. Version 1 is the first version: there is no migrator, and `regia upgrade-project` does not rewrite the file (an unreadable file is left unchanged). Format doc [`docs/formats/test-presets-ron.md`](../formats/test-presets-ron.md). Hashed as `test-presets`.
| `render-queue` (`.render_queue.ron`, [`docs/formats/render-queue-ron.md`](../formats/render-queue-ron.md)) | new v1 (batch 4, SEQ-10): ordered batch render queue (`RenderQueue`, `RenderQueueEntry`, `RenderQueueOverrides`) | none (first version) | yes (`render-queue`, listed) | built (ADR-14896); corpus `render-queue/v1.render_queue.ron`, fuzz target `render-queue` |
| `corridor` (`.corridor.ron`, [`docs/formats/corridor-ron.md`](../formats/corridor-ron.md)) | new v1 (batch 4 additive, Terrain R3): spline cut-and-fill corridor profile (`CorridorProfile`, `Superelevation`, `CorridorDitch`, `CutBench`, `VerticalProfile`, `VerticalProfileMode`) | none (first version) | yes (`corridor`, listed, unmigrated v1) | built (ADR-16089); corpus `corridor/v1.ron`, fuzz target `corridor`; `.road.ron` v1 unchanged |
| `editor-keymap` (`editor_keymap.ron`, [`docs/formats/editor-keymap-ron.md`](../formats/editor-keymap-ron.md)) | 1 → 2 (filed for batch 4, DG49): optional `mouse` map, command id → mouse shortcut. Changes a format frozen before batch 4, so it needs the owner's or the lead's yes (ADR-16754 point 10) | number-only; `keymap_migration_sources` `[1]` | yes (`migrate_editor_keymap`) | proposed (ADR-16754); corpus `editor-keymap/v2.ron` beside frozen `v1.ron`, fuzz target `editor.keymap` |

**Format batch 3 data-shape steps (v0.8.1 → next; ADR-15797; one step per format under ADR-7724).**

| Format | Change | Migrator | `upgrade-project` | State |
|---|---|---|---|---|
| `material` (`.material.ron`, [`docs/formats/material.ron.schema.json`](../formats/material.ron.schema.json), [`docs/formats/material-v9.example.ron`](../formats/material-v9.example.ron)) | 8 → 9 (`COOKED_MATERIAL_VERSION` 9 → 10): optional `real_size_mm: Option<[f32; 2]>` (finite positive mm per UV tile) and optional `card_maps: Option<CardMapSlots>` (`strand_map` T2 linear RGBA, `flow_map` T3 linear tangent-space XY; T0 color+alpha reuses `base.base_color_map` and T1 normal XY reuses `base.normal_map`), data shape only (ADR-15797); optional `mesh_blend_px: Option<u32>` (0 to 16 pixels, 0 or absent does not blend; ADR-16524). v8 is `specular` and `sheen` (ADR-14859) | `migrate_material_v8_to_v9`, one step for all three fields; sources `[1, 2, 3, 4, 5, 6, 7, 8]`. A v8 file carrying a v9 field is refused as mislabelled. `CookedStandardMaterial::from_postcard` pads v4..v9 with trailing `None` bytes | yes (`migrate_material`, unchanged: calls `migrate_material_ron_bytes`) | built (ADR-15797, ADR-16524); corpus `material/v9.ron` + `FROZEN.txt`, fuzz fixture `material-v9.example.ron`, `format-hashes.ron` updated |
| `material` (`.material.ron`) | folded into unreleased v9 (ADR-7724, ADR-16683): optional `silhouette_pom: Option<SilhouettePomParams>` (`fade_start`, `fade_end` in metres, `opt_in`, `clip_mask`, `compute_curvature`), beside the v9 `real_size_mm`, `card_maps` and `mesh_blend_px`. `COOKED_MATERIAL_VERSION` 10 → 11 | `migrate_material_v8_to_v9` leaves it absent and refuses a v8 file that sets it. `CookedStandardMaterial::from_postcard` pads v4..v10 | yes (`migrate_material`, unchanged) | built (ADR-16683); corpus `material/v9-silhouette.ron` beside frozen `material/v9.ron` |
| `spring` (`.spring.ron`, [`docs/formats/spring-ron.md`](../formats/spring-ron.md)) | 1 → 2: optional per-joint angle limits `SpringChain::joint_limits: Vec<SpringJointLimit>` (`joint`, `cone_half_angle: Option<f32>` in `0..=π`, `twist_min`/`twist_max: Option<f32>` in `-π..=π` with `twist_min <= twist_max`, all radians; default empty). Data shape only (ADR-15797). Folded into v2 while it is unreleased: optional per-chain `tuning` (frequency in Hz and damping ratio, in place of `stiffness` and `damping`), `stretch` and `root_travel` (ADR-16722) | `migrate_spring`; sources `[1]`. v1 loads with empty `joint_limits` and the other fields off; mislabelled v1 carrying any of them is refused; version 3 is refused | yes (`migrate_spring` replaces `unmigrated`) | built (ADR-15797, ADR-16722); corpus `spring/v2.ron` and `spring/v2-extras.ron` + `FROZEN.txt`, fuzz fixture `spring-ron.ron` at v2, `format-hashes.ron` updated |
| `motiondb` (`.motiondb.ron`, [`docs/formats/motiondb-ron.md`](../formats/motiondb-ron.md)) | 2 → 3: optional per-clip named custom feature channels `EntrySource::custom_features: Vec<CustomFeatureChannel>` (`name`, `value: Scalar(f32) \| Vector(Vec<f32>)`, `weight` default `1.0` in `0..=1000`, consistent shape per name across entries). The cooked side is the `motiondb-cooked` row below. Data shape only (ADR-15797) | `migrate_motiondb`; sources `[1, 2]`. v1 and v2 load with empty `custom_features`; mislabelled v1/v2 carrying them is refused; version 4 is refused | yes (`migrate_motiondb`, unchanged) | built (ADR-15797); corpus `motiondb/v3.ron` + `FROZEN.txt`, fuzz fixture `motiondb.ron` at v3, `format-hashes.ron` updated |
| `motiondb-cooked` (`.fckd` payload, [`docs/formats/motiondb-ron.md`](../formats/motiondb-ron.md)) | 4 → 5: optional trailing postcard `Vec<CookedCustomChannel>` (`name`, `is_vector`, `dims`, `weight`) before the 8-byte FNV-1a hash when `schema.custom_channels` is non-empty (ADR-15976); v0.9.1 shipped version 4, so the change takes its own version (ADR-16752). The importer moves to 1.1.0 so every cache re-cooks | `migrate_cooked_motiondb`; sources `[1, 2, 3, 4]`. A v4 payload has no custom channels: only its version and hash change; a v4 payload with bytes after its body is refused | yes (`motiondb-cooked` row) | built (ADR-15976); corpus `motiondb-cooked/v5.bin`, `v5-custom-features.bin` + `FROZEN.txt`, `format-hashes.ron` updated |
| `atlas` (`.atlas.ron`, [`docs/formats/atlas-ron.md`](../formats/atlas-ron.md)) | 1 → 2: optional `AtlasSource::filter` (`nearest`, the default, or `linear`, which cooks mipmaps) and optional `AtlasSpriteSource::normal` (a relative normal image path) (ADR-15277, ADR-16752) | number-only (`VersionStep` 1 → 2; a v1 file has neither field) | yes (`migrate_atlas` replaces `unmigrated`) | built; corpus `atlas/v2.ron` + `FROZEN.txt`, fuzz fixture `atlas.example.ron` at v2, `format-hashes.ron` updated |
| `tilemap` (`.tilemap.ron`, [`docs/formats/tilemap-ron.md`](../formats/tilemap-ron.md)) | 3 → 4: optional `TilesetDef::properties` (Tiled tileset properties; `regia.filter`, `regia.normal_image`) (ADR-15277, ADR-16752). The importer moves to 1.2.0 because cooked payload v3 carries them and the loader refuses v2 | number-only (`VersionStep` 3 → 4; a v3 file has no tileset properties) | yes (`migrate_tilemap`) | built; corpus `tilemap/v4.ron` + `FROZEN.txt`, fuzz fixture `tilemap.example.ron` at v4, `format-hashes.ron` updated |

**Terrain layer aspect and curvature (ADR-16307, ADR-16314).** `.terrain.layers.ron` moves 5 → 6. One step past the v0.8.1 baseline.

| Format | Change | Migrator | `upgrade-project` | State |
|---|---|---|---|---|
| `terrain-layers` (`.terrain.layers.ron`) | 5 → 6: optional per-layer `aspect` (`AspectFilter`) and `curvature` (`CurvatureFilter`), both default `None`, so a v5 file renders the same | `builtin_migrations` step 5 → 6 sets both to `None` on every layer | yes (`migrate_terrain_layers`: load and re-save) | built (ADR-16307, ADR-16314); the photoreal splat (`layer_weight`) and the reference albedo bake (`weights_full`) evaluate the same filters; corpus `terrain-layers/v6.ron`; fuzz target `terrain-layers` |
| `animedit` (`.animedit.ron`, [`docs/formats/animedit-ron.md`](../formats/animedit-ron.md)) | 2 → 3 (batch 4, ADR-15570; the one exception to ADR-10625, this format only): per-key `handles` (`TangentMode`, left and right weights) on `EditCurve` and `EditPropertyTrack`, omitted when empty. The runtime clip stays linear. No other frozen format changes | `migrate_v2_handles` (`animedit_migration_sources` adds 2); inferred modes, weights `1/3`, bake bit-identical to v2 | yes (`migrate_animedit`) | built (ADR-15570); corpus `animedit/v3.ron` beside frozen `v1.ron` and `v2.ron`; fuzz target `animedit`. Merge before the batch-4 freeze 2027-01-10 |

**v0.9.6 crowd agents at runtime format family set (ADR-15606, ADR-15611, ADR-16641; additive format batch 4 by Sun 2027-01-10, no frozen-format changes; [`docs/formats/crowds.md`](../formats/crowds.md), [Spec 146](146-crowd-agents.md)).**

| Format | Change | Migrator | `upgrade-project` | State |
|---|---|---|---|---|
| `crowd-brain` (`.crowdbrain.ron`, [`docs/formats/crowds.md`](../formats/crowds.md)) | new v1 (batch 4, ADR-15606): fuzzy-logic decision graph (`CrowdBrainDef`: inputs, membership terms, rules, defuzzification, variables) | none (first version) | yes (`crowd-brain`, v1 check) | built (ADR-15606, ADR-16641); corpus `crowd-brain/v1.crowdbrain.ron`, fuzz target `crowd-brain` |
| `crowd-motion-tree` (`.motiontree.ron`, [`docs/formats/crowds.md`](../formats/crowds.md)) | new v1 (batch 4, ADR-15606): crowd action states, transitions with sync markers, additive layers, terrain adaptation (`CrowdMotionTreeDef`) | none (first version) | yes (`crowd-motion-tree`, v1 check) | built (ADR-15606, ADR-16641); corpus `crowd-motion-tree/v1.motiontree.ron`, fuzz target `crowd-motion-tree` |
| `crowd-place` (`.crowdplace.ron`, [`docs/formats/crowds.md`](../formats/crowds.md)) | new v1 (batch 4, ADR-15606): seeded crowd placement generators (area/density, spline, grid, formation) and locators (`CrowdPlacementDef`) | none (first version) | yes (`crowd-place`, v1 check) | built (ADR-15606, ADR-16641); corpus `crowd-place/v1.crowdplace.ron`, fuzz target `crowd-place` |
| `crowd-bake` (`.crowdbake.bin`, [`docs/formats/crowds.md`](../formats/crowds.md)) | new v1 (batch 4, ADR-15606): cooked binary (`RCBK` magic) holding archetype `Mat3x4` clip textures and animated hemi-octahedral impostor atlases | none (cooked derived data; recooked on mismatch) | yes (`crowd-bake`, v1 check) | built (ADR-15606, ADR-16641); corpus `crowd-bake/v1.crowdbake.bin`, fuzz target `crowd-bake` |
| `crowd-archetype` (`.crowdarchetype.ron`, [`docs/formats/crowds.md`](../formats/crowds.md)) | new v1 (batch 4, ADR-16641): authored crowd archetype (`CrowdArchetypeDef`: skeleton, level-of-detail meshes, clips, gaits, sync markers, bake settings) | none (first version) | yes (`crowd-archetype`, v1 check) | built (ADR-16641); corpus `crowd-archetype/v1.crowdarchetype.ron`, fuzz target `crowd-archetype` |

**Guarded project saves (format batch 4, ADR-15973).**

| Format | Change | Migrator | `upgrade-project` | State |
|---|---|---|---|---|
| `project-save` (`.project-save.ron`) | new v1 (batch 4), guarded project manifest and append-only checkpoints | none (first version) | yes (editor format registry) | ADR-15973, corpus and fuzz target `project-save`. [Format](../formats/guarded-project-save.md) |
| `project-lock` (`.project-lock.ron`) | new v1 (batch 4), writer identity | none (first version) | yes (editor format registry) | ADR-15973, corpus and fuzz target `project-lock` |
| `project-undo` (`.project-undo.ron`) | new v1 (batch 4), pending project save before-images | none (first version) | yes (editor format registry) | ADR-15973, corpus and fuzz target `project-undo` |

**Web virtual-geometry pack (ADR-15788, spec 147).** One cooked file beside `.fmlt`, written only when the cook asks for it. The path that reads it stays experimental.

| Format | Change | Migrator | `upgrade-project` | State |
|---|---|---|---|---|
| `<id>.vgpack` (`webvg-pack`, magic `VGPK`, version 1; spec 147 § 3) | new cooked v1. A shape change bumps the version, ships a migrator, and updates `upgrade-project`. Version 0 and any version other than 1 are refused. v1 is checked and left byte for byte | none (v1 is the first version; there is no v0 to rewrite) | yes (listed; v1 passes through; no rewrite) | built (ADR-15788); corpus `webvg-pack/v1.vgpack`; fuzz target `webvg-pack` |
**Web page scene index (ADR-17446, spec 141 § 2.4).** One new file in `regia package --target web` output, additive in batch 4.

| Format | Change | Migrator | `upgrade-project` | State |
|---|---|---|---|---|
| `regia-web-scene.json` (`web-scene`, schema `regia.web_scene/1`, version 1) | new v1. A new field or shape bumps the version, ships a migrator and keeps the old fixture. Unknown fields and newer versions are refused | none (v1 is the first version) | yes (listed; v1 is left byte for byte) | built (ADR-17446); corpus `web-scene/v1.json`; seeded mutation `web_scene_index_never_panics` in `crates/regia_cli/tests/fuzz.rs` |

## 5. Pak files

```
FPAK header: magic b"FPAK", version u32, flags, toc_offset u64, toc_len u64, content_hash [u8;32]
data: per-asset blobs, each aligned to 4096, compressed per block (lz4_flex, 256 KiB blocks) or stored
TOC (postcard): Vec<Entry { id, type_tag, offset, size, compressed_size, block_table_offset }>
               + manifest (path ↔ id) + pak dependencies
```

- Multiple paks mount in order; later paks override earlier ids (patches/DLC — Tier 2 feature, but
  the format supports it from day one). *As built:* the TOC's `dependencies` list orders mounting
  (ADR-5700, ADR-5877) — a stable topological pass puts every listed dependency before the pak
  that declares it (matched by case-folded file name, else stem; an unmatched entry is ignored with a
  debug log). When several mounted paks share the matched name or stem (a downloaded chunk whose
  file is named like a content pak), the entry binds to every one of them, so the dependent mounts
  after all of them (ADR-9705). The paks of a dependency cycle mount as one group, in the incoming order among
  themselves, after every outside dependency of the group and before any pak that depends on it
  (a warning names them); paks no edge constrains keep the content-manifest order, then the file
  name (case-folded), then the path. A chunk mounted at runtime (`mount_chunk_pak`: a download or a
  remount) goes in by that order too, then the whole list is re-sorted with the same rule. A patch pak declares its base in `dependencies`
  instead of needing a file name that sorts after it.
- Desktop: `memmap2` + decompress on IoPool. Android: AAsset streaming reads + decompress.
- *As built (ADR-7971):* compression is chosen per blob. With `compress`, the writer stores a blob raw
  (`compressed_size == size`, no block table) when lz4 does not make it smaller, when it would pass the
  reader's decompression-bomb ratio, or when it saves less than `PakWriteOptions::min_ratio` of the blob
  (default 0, any saving keeps lz4; `regia cook --ship` uses 0.15, so block-compressed textures stay
  raw and are read as views of the mapping). A chunk whose rule says `compress = false` (spec 40 § 2.2)
  is written raw. The format is unchanged: raw and lz4 entries could always mix in one pak.
- Chunking: `Regia.toml` may assign folders to chunks (`base`, `level1`, ...); one pak per chunk.
  Default single pak. Android AAB asset packs map to chunks (Tier 2).
- Fuzz the pak and cooked-header parsers (`cargo fuzz`, see testing doc).

## 5b. Streaming, load sets and memory budgets (instant-load, ADR-093)

- **Mapped paks.** `PakReader::open` keeps the `mmap` (no copy of the file; asset pages fault in on first
  read); entries are indexed by id; `prefetch(id)` issues `madvise(WILLNEED)` for one asset's bytes.
  Every reader of a pak (asset server, terrain tile source, `read_raw`) applies the same zero-copy gate
  (`pak_verify::gate_until_verified`); on Windows the mapped pak's handle denies other writers. Views
  served before a pak is cut in place by another process remain the POSIX trade-off of zero-copy loading.
- **`PakStreamer`.** Per-asset reads + lz4 decompress on a worker thread in request order, prefetching the
  next four requests; finished assets wait in a bounded channel (back-pressure, default 8) so a consumer
  that uploads under a frame budget slows the reader instead of growing RAM. Progress counters; failures
  are marked in the load-set registry.
- **`UploadQueue`** (`regia_render`, render-plugin resource, pumped once per frame before the windows
  draw): buffer writes and texture levels, written in bands of whole block rows within a per-frame time
  budget (1.5 ms default) at the measured upload rate (moving average; at least 256 KiB a frame), no single
  write over 1 MiB. The clock is checked after every write too, so a frame whose writes run slower than the
  estimate stops at the budget (overshoot ≤ one write). A finished upload runs its callback (typically
  `LoadSets::mark_resident`). Create streamed textures off the frame thread: a texture that needs a new
  device-memory block costs ~3 ms to create on NVIDIA (instant-load soak).
- **Load sets.** `LoadSet { name, items: [{ kind, key, ram_bytes, vram_bytes }] }` with kinds texture, mesh,
  material, terrain tile, audio bank, pipeline (a warm job label), other. `LoadSets` (asset-plugin resource,
  shareable across threads): `define`, `mark_resident / mark_evicted / mark_failed`, `is_resident(name)`,
  `load_progress(name)` (per kind, items and bytes), `pending(kind)`, `on_progress` callbacks (run after the registry lock is released, so they may call back
  into `LoadSets`). Asset items
  keyed by asset path follow the asset server's load state each `PreUpdate`; GPU-side owners (uploads, the
  terrain tile cache, the warm queue) mark their own. Agent `assets.load_progress`.
- **Memory budget.** `MemoryBudget { ram, vram }` per `BudgetTier` (minimum = RTX 2080 class: 6.5 GiB VRAM,
  10 GiB RSS; Deck 3 / 5 GiB; Desktop High 10 / 16 GiB); `memory_use(report, sets)` = measured GPU bytes by
  category + RSS + every set's estimated and still-pending bytes; `admit(budget, use, sets, name)` answers
  "can I preload this set now?" from the set's non-resident items. Agent `render.memory_budget`.
- **Staging flush** (ADR-1346). The renderer's queue writes (`write_texture`, `write_buffer`) go through
  wgpu's per-call staging, held until the next submit. Once the bytes written on a thread since its last
  submit reach the cap (128 MiB; `REGIA_STAGING_FLUSH_MIB`, `0` = off; `set_staging_flush_cap`), the
  pending writes are submitted on their own, and the frame path waits for its previous flush: a level's
  first frame holds about two caps of staging, not the level. Pixels are unchanged. Counters in
  `seeing.memory_report` `staging`.
- **Lightmaps per tier** (ADR-3001 decision 5, ADR-3120). A map's `.flmap` is in its load set; a package built for a
  tier (`[profiles.<name>] lightmap_tier`) ships that tier's lightmap, derived from the one bake, and leaves it out when its
  bytes pass the tier's `[lightmaps.tiers.<tier>] budget_mib` (the receivers keep the probe light). `regia cook
  --lightmap-tiers` reports the bytes per tier.
- Cooked-content layout for fast loads: `docs/formats/cooked-pack-guide.md`.

## 6. Asset database (pipeline)

- Lives in the editor and CLI; stored in `.regia/assetdb/index.bin` (postcard, rewritten atomically, after the cooked set is published: "Cooked set publish" below).
  It is a cache: deleting it triggers a full rebuild from sources + `.meta` files. No database dependency.
- Tracks per source: path, `AssetId`, source hash (blake3), settings hash, importer id + version,
  produced sub-assets, dependencies (e.g. material → textures, level → prefabs), cooked outputs per
  platform with their cache keys.
- Cache key = blake3(source bytes ‖ settings ‖ importer version ‖ target platform ‖ dependency cooked
  hashes when the importer embeds them). Identical keys reuse cooked output (also across branches).
  *As built (ADR-5611):* a `DbEntry` holds the source path, `AssetId`, source and settings hashes, importer
  id and version, one cache key and the cooked file; sub-asset ids live in the `.meta`. The DB key is
  blake3 of the source hash, settings hash, importer id and version (plus the ASTC policy revision on
  Android); platforms stay apart by their per-platform cooked directories and ledgers. Dependencies and
  the platform enter the ADR-530 skip key (`cook_inputs`), which hashes every file an importer reads.
- Full scan on editor start (parallel hashing, mtime+size shortcut), then incremental via `notify`.
  The mtime+size shortcut and an import skip keyed on every file an importer reads (glTF, images including EXR/HDR/SVG, audio) are
  ADR-530: an unchanged source is neither re-read nor re-imported.
- Reimport on change; dependents (anything referencing a changed asset whose cooked form embeds it)
  are re-cooked. Errors are recorded per asset and shown in the editor.
- CLI `regia cook --platform X` runs the same DB headless.
- **Shared cook cache** (ADR-2612, off by default): `Regia.toml` `[cook.shared_cache]` `path`, `mode = "read" |
  "read_write"` (or `REGIA_SHARED_COOK_CACHE`, or `regia cook --shared-cache PATH [--read-only]`) names a directory a
  team shares. The importers ADR-530 skips (glTF/GLB, images, DDS, sounds) fetch their cooked outputs from it under a
  key of every importer input plus the engine build id, which includes the C++ cook canary (no machine-local stamp, no
  absolute path; no canary value means no shared cache), and read-write cooks
  publish what they import. Entries verify by hash; a corrupt one is re-cooked with a warning. The last summary is kept
  in the platform's cook ledger; `regia cook cache prune --max-size` trims it least recently used first.

## 7. Importers (Tier 1)

| Source | Produces | Notes |
|---|---|---|
| `.gltf`, `.glb` | Mesh(es), Material(s), Texture(s), Skeleton, AnimationClip(s), Prefab (node hierarchy) | Settings: `scale` (uniform, default 1, baked into the scene-root matrix with the forward yaw; positions and node translations scale, normals are renormalized; a non-finite or non-positive value cooks as 1), `forward: Convert | Keep` (default `Convert`, ADR-009: a 180° turn about +Y is baked into meshes, node transforms, inverse bind matrices and animation tracks, so glTF's +Z front becomes Regia Engine's −Z forward; camera and light nodes are compensated so they still look at the same things down their local −Z; `Keep` does not bake that turn), generate tangents (MikkTSpace) if missing, generate LODs (count, ratios) or use authored LOD meshes, import animations (y/n, clip splitting by time ranges; clips are imported from M12, when `regia_animation` defines their cooked type — M4 imports meshes, materials, textures, skeletons and skins), import materials (or remap to existing), import cameras/lights as entities, merge meshes by material (optional), collision generation (none/convex/trimesh/simplified convex decomposition — Tier 2 for decomposition). |
| `.png .jpg .tga .bmp` | Texture | Settings: usage (`Color` sRGB / `Linear` / `NormalMap` / `Mask` / `UI`), mips (yes/box/Kaiser), max size per platform, compression override, address modes, filtering, `premultiply_alpha`. |
| `.hdr .exr` | Texture (HDR) or Environment (cubemap + prefiltered specular mips + SH9 irradiance) | Equirect → cube conversion and GGX prefiltering on GPU in the importer (wgpu compute) with CPU fallback. |
| `.wav .ogg .flac .mp3` | Sound | Settings: `load_mode` (`Static` decoded PCM / `Streaming` keeps compressed Ogg-Vorbis), resample target, force mono, normalise, loop points. |
| `.ttf .otf .ttc .otc` | Font | Raw files the game reads through `assets://` (cosmic-text loads TTF). Cook and package subset a TrueType font to the shipped locales' characters in retain-glyph-ids mode; settings `subset: auto\|off\|locales([...])`, `extra_chars`, `keep_ascii`, `keep_punctuation`, `keep_pseudo`; CFF, collections and color fonts stay whole with a warning (ADR-2697, `book/agents/font-subset.md`). A subset for an explicit code point list is made on demand with `regia assets font-subset --codepoints` or `editor.font_subset` (ADR-16755). |
| `.wgsl` | Shader | Validated with naga at import; composition via naga_oil `#import`. |
| `.material.ron`, `.prefab.ron`, `.level.ron`, `.animgraph.ron`, `.ui.ron`, `.ftl`, `.data.ron` | Corresponding asset | Engine-native authoring formats; cooked to postcard. |

**Implementation status (ADR-2284 review, 2026-11-02):** the cook always converts (`forward: Convert`); `scale`, `forward: Keep`, camera/light compensation and camera/light import are not implemented on the cook (`Keep` exists only for direct `import_gltf` calls), and the texture, audio, font and WGSL settings below are partly planned: the cooked settings are those in `GltfImporterSettings`, `TextureImporterSettings` and `AudioImporterSettings` (audio: spec 95); `.hdr` and `.exr` cook through `hdr_import`; `.ttf .otf .wgsl` return `UnsupportedExtension`.

### 7.1 Texture compression

| Usage | Desktop | Android |
|---|---|---|
| Color (opaque) | BC7 (or BC1 at "low" quality setting) | ASTC 4x4 (low: 6x6, or 8x8 where 6 does not divide) |
| Color + alpha | BC7 (or BC3 sRGB at low quality when any base-level alpha is below 255) | ASTC 4x4 (low: 6x6 / 8x8) |
| Normal map | BC5 (RG, reconstruct Z) | ASTC 4x4: material maps in astcenc's normal mode (X in RGB, Y in A); terrain arrays as RG (decoded like BC5) |
| Mask/roughness/metal/AO packed | BC7 linear | ASTC 4x4 linear (low: 6x6 / 8x8) |
| Single channel | BC4 | ASTC 4x4 (low: 8x8) |
| HDR | BC6H | ASTC HDR **not** assumed → RGBA16F uncompressed (or RG11B10 for env maps) |
| UI | BC7 sRGB (BC3 sRGB at low quality when any base-level alpha is below 255, otherwise BC1 sRGB). RGBA8 only when `compress: Some(false)` or a side is under 4 px | ASTC or ETC2 sRGB (same `compress: Some(false)` and sub-block exception; not raw RGBA8) |

Every PNG/JPEG cooks this way **by default**, with a full mip chain (work item tex-budget, ADR-130). A glTF image takes the
usage of the material slot it fills; a standalone image takes it from its file-name suffix (`_n`, `_nrm`,
`_normal` → normal map; `_orm`, `_rough`, `_metal`, `_ao`, `_mask`, `_height`, … → linear; else colour). The image's
`.meta` `settings` override it, for the standalone cook and for every glTF that references the image:
`(usage: Some(color|linear|normal|mask|ui), max_size: Some(2048), compress: Some(false), quality: Some(high|low))`.
UI images keep BC7 unless `compress: Some(false)`. ASTC needs level 0 in whole blocks, so a block that does not
divide the edge steps from 6×6 to 8×8, and to 4×4 only when 8 does not divide.

**Android block sizes, by measurement** (work item android-astc, ADR-144; `regia_asset_pipeline` example `astc_survey` on
a partner game's terrain layer sets, 16 maps per usage at the half-size level a mobile tier samples first, astcenc `medium`):

| Usage | BC (desktop) | ASTC 4x4 | 5x5 | 6x6 | 8x8 |
|---|---|---|---|---|---|
| Colour, PSNR dB mean / worst | BC7 51.7 / 43.5 | **53.6 / 47.2** | 47.6 / 38.7 | 42.7 / 32.6 | 38.4 / 26.6 |
| Linear (ORM), PSNR | BC7 47.6 / 40.3 | **50.2 / 42.6** | 45.8 / 38.6 | 43.1 / 36.3 | 40.3 / 33.3 |
| Normal, angle error ° mean / p99 | BC5 1.4 / 5.2 | **1.6 / 5.9** (RG layout 1.9 / 7.6) | 3.1 / 11.3 | 4.1 / 14.9 | 5.7 / 20.3 |
| One channel, PSNR | BC4 50.2 / 43.7 | **66.8 / 58.0** | 54.9 / 48.5 | 49.6 / 43.3 | 44.8 / 38.2 |

ASTC 4x4 matches or beats the desktop cook at the same 8 bits a texel; 6x6 (3.56 bits) costs about 9 dB on colour
(32.6 dB on rock, visible blocking) and nearly triples the normal error, to save a few MiB a layer array at the mobile
tiers. So the default (`quality: high`) is 4x4 for every usage and `quality: low` trades to 6x6 / 8x8. Every ASTC
chain runs down to 1×1 (levels smaller than a block are padded by the encoder). Terrain layer and macro arrays
(`cook_terrain_material(.., "android", ..)`) cook the same way; their normals use the RG layout because the terrain
shader reads every normal array as `.rg`. A desktop-cooked KTX2 can be re-encoded for Android level by level with
`transcode_bcn_ktx2_to_astc` (for pre-cooked packs whose sources are not at hand). Android cache rows key on the ASTC
policy revision, so a policy change recooks only them.

Pre-cooked KTX2 can also be shrunk without sources by dropping top mip levels (byte copy, no re-encode): proposed in
[`ktx2-level-drop.md`](ktx2-level-drop.md) (ADR-271).

**Runtime.** A device uploads every block format it can sample as it is (ASTC on phones, BC on desktop). A map on a
device that cannot sample its format is decoded to RGBA8 on the CPU, every cooked level (at least 4× the block chain,
about 9× for ASTC 6×6, 16× for ASTC 8×8 and 36× for ASTC 12×12; BC and ETC2 4×4 stay in 4–8×; slow loads),
when a decoder exists: BC1, BC2, BC3, BC4 unorm, BC5 unorm and BC7 through `regia_asset::bcn_decode`, ASTC LDR through
`regia_asset::astc_decode`, and unsigned ETC2 / EAC (RGB8, RGB8A1, RGBA8, EAC R11, EAC RG11) through
`regia_asset::etc2_decode` (ADR-2063; original decoders from the Khronos Data Format Specification, the ASTC one
bit-exact with astcenc); terrain arrays take the same fallback. Formats without a decoder stay unbound: signed
BC4, signed BC5, BC6H, HDR ASTC and signed EAC. Either case is a content pack cooked for the wrong platform: it
warns once per format and raises the `render.problems` code `textures_cooked_for_other_platform` (also a
host-checklist difference and `assets.texture_memory.wrong_platform`). `render.get_capabilities` `texture_paths`
says per family (`bc`, `astc`, `etc2`) whether the device takes it `native`, by `cpu_decode` or leaves it `unbound`.
The cook does not write BC2. A host KTX2 file of `BC2_UNORM_BLOCK` or `BC2_SRGB_BLOCK` loads through
`CompressedTexture::from_ktx2` and decodes on the CPU when the device has no BC support (ADR-16490). An
`R8G8B8A8_UNORM` or `R8G8B8A8_SRGB` KTX2 file, or `CompressedTexture::from_rgba8_levels`, is an uncompressed chain
whose explicit levels are uploaded as its mips on every device (ADR-16490).

**ETC2 / EAC (ADR-1379).** For Android GPUs without ASTC the pipeline also writes ETC2 / EAC:
`cook_texture_rgba8_android(.., AndroidTextureFormat::Etc2)` cooks ETC2 RGB8 (RGBA8 when the base level has alpha)
for colour and linear data, EAC R11 for masks and EAC RG11 for normal maps (X, Y; Z rebuilt as for BC5). One bit
rate: 4 bits a texel, 8 with alpha or for normals. The encoder (`etc2_compress.rs`, original code from the Khronos
Data Format Specification) searches the ETC1-compatible individual and differential modes and the ETC2 planar, T and
H modes (ADR-2063) and keeps the one with the least error. The default Android cook stays ASTC. A project selects the Android family and the ASTC block ladder
in `Regia.toml` (ADR-2063):

```toml
[cook.textures.android]
format = "etc2"              # "astc" (default) or "etc2"
astc_profile = "per_texture" # "per_texture" (default: each image's .meta quality), "high" (4x4) or "low" (6x6 / 8x8)
```

The policy covers the generic texture cook (standalone images, glTF material maps, packed detail and aux maps, DDS)
and `cook_terrain_material` (normals EAC RG11, heights EAC R11, the layouts the terrain shader reads). It is part of the
Android cache key (empty for the default, so older caches stay valid). A bad table fails the cook.
`regia cook --size-report [--json]` measures every standalone image and every image of a glTF file as the desktop cook
(BC), ASTC at the project's profile and ETC2 / EAC: chain bytes and level-0 PSNR, with totals
(`book/agents/texture-compression.md`).
`android_format_report` and the `etc2_survey` example print the ASTC and ETC2 bytes of one texture's full chain and
the level-0 PSNR of both.

Encoder: `intel_tex_2`. **Risk check in M4:** if it fails to build on Windows MSVC (or, later, macOS arm64),
use a fallback encoder path (e.g. port of a permissive pure-Rust BCn encoder, or uncompressed in dev
+ cook on a Linux/Windows host) and record an ADR. Encoding is slow: run per texture on
`AsyncComputePool`, cache aggressively, and use a "fast" quality preset for dev cooks.

**Alpha-tested mips (ADR-3090).** A texture `.meta` `alpha_cutoff: Some(c)` (the material's cutoff) keeps
each mip's alpha-test coverage at mip 0's: after the box-filtered chain is built, each level's alpha (red for a
`mask`) is scaled so the fraction of texels at or above `c` is the closest it can be to mip 0's (Castano 2010),
before any encoder runs. Standalone images, glTF-referenced images and `.texpack.ron` outputs honour it; HLOD
proxy atlases with holes opt in. **From the material (ADR-17182):** when the setting is unset, the base color image
of a glTF `alphaMode: MASK` material cooks with that material's `alphaCutoff` (0.5 when the file gives none). An
`alpha_cutoff` in the image's `.meta` always wins, and `Some(0.0)` keeps the plain chain. When MASK materials of one
glTF give one image different cutoffs, the lowest is used and the import warns `mask_cutoff_conflict`, naming the
materials. An image that no MASK material uses as its base color cooks to the same bytes as before. **Channel packing:** a `.texpack.ron`
(`docs/formats/texpack-ron.md`) packs up to four source images into one texture that cooks like a PNG with the
recipe's `.meta` settings; its sources are inputs of the cook key and the live cooker.

**Texture work on the GPU (ADR-16020).** `regia_asset_pipeline::texture_gpu::TextureProcessor` packs channels and
runs effects (invert, levels, channel picks, box blur) on the GPU or on the CPU. Both work on 16-bit unsigned
channels with the same integer arithmetic, so results are bit-identical, and a machine without an adapter takes the
CPU path. A source is converted to the working texels and uploaded once, whichever effects use it; chains stay on the
GPU, and only `read` copies a result back. `regia assets texture-pack` and `texture-effects`, and the editor methods
`asset.texture_pack_export` and `asset.texture_effects`, write the results as PNG files. The cook packs recipes on the
CPU, so cooked bytes and cook keys do not depend on the machine's GPU.

### 7.1a Mip streaming metadata (T2.14, ADR-1942)

A cooked texture carries `regia_asset::MipStreamMeta` in its KTX2 key/value data under `regia.mipstream`
(a postcard value with its own `version`). Readers skip unknown keys, so `CookedTexture`'s frozen shape does
not change and a texture without the key streams by the tier policy alone.

- `detail_px`: the largest edge at which a level differs from the bilinear magnification of the next
  level by more than 2 of 255 in any channel of any texel; at least 16. All slots of a material skip the
  same number of levels, each from its own top, so the streamer keeps a level out of memory only when no
  slot needs the level at that depth.
- `stream` (`false` holds the material at the tier cap) and `min_resident_px` (a higher floor) come from the
  image's `.meta`: `stream: Some(false)`, `stream_min_px: Some(512)`.

`assets.cooked_pack { "inspect": true }` counts the textures that carry it (`mip_metadata_textures`,
`mip_capped_textures`, `unstreamed_textures`).

### 7.1b Shared external glTF images (v0.5.1, ADR-8055)

Project cooks share an external image by its canonical in-project source and normalized effective
RGBA8 texture settings. The standalone image's `.meta` id owns its default settings; other settings
use deterministic `gltf_texture/<settings hash>` variants. Equal variants across models encode once
per cook and publish one manifest/registry row at the image or variant path. Material slots and
cooked header dependencies use the shared ids. Embedded images retain private ids. The cook logs
`shared_texture_settings` when one source needs multiple variants. No frozen format changes.
The settings hash includes the cutoff a MASK material gives its base color image (ADR-17182), so a masked
model and an opaque model of one image get separate cooks. An image that only MASK models use, with no
`alpha_cutoff` in its `.meta`, therefore cooks at a variant path and not at its own id; the cook logs
`shared_texture_unowned` when another asset reads that image by its own id. Setting `alpha_cutoff` in
the `.meta` makes that the image's default, and the models share the image's own id again.
A glTF-referenced L16 source cooks only as a texture unless an import rule or its image `.meta`
sets `heightfield: Some(true)` (ADR-8143). With that explicit setting it also keeps its standalone
Heightfield identity and the glTF RGBA8 views share a separate texture variant. This applies to
same-directory and parent-relative image URIs. Unreferenced L16 sources still default to
heightfields; `heightfield: Some(false)` disables heightfield decoding. The setting lives inside
the existing extensible RON settings string; no container or cooked format changes.

Importer revision 1.14.1 invalidates old glTF cooks, including the initial shared-image implementation. Hosts that persisted old `texture/N` ids or
manifest paths follow the cooked-packs book Upgrade instructions; the glTF `.meta` sub-asset table
still records each image index's current id. Existing paks remain readable without migration.
Identical packed ORM payloads with different FCKD headers still need separate blobs in FPAK v1;
ADR-8055 records the v0.6 header/payload index separation, version bump and migrator design.

### 7.1c Material real-world size and 16-bit height maps (ADR-15974)

- **Physical tile size (`real_size_mm`).** `.material.ron` v8 (`MaterialAssetRon::real_size_mm`) and
  glTF material `extras.real_size_mm` (`[width_mm, height_mm]`, finite positive floats) carry the
  material's physical UV tile dimensions through import and cook into `CookedStandardMaterial`,
  `StandardMaterial::real_size_mm`, and `LabMaterial::real_size_mm`. `None` keeps existing behavior
  bit-for-bit identical. `regia_asset::real_size_mm_to_uv_scale` maps `[w_mm, h_mm]` to
  `[1000.0 / w_mm, 1000.0 / h_mm]` tiles per meter for world-aligned and triplanar mapping.
  glTF importer revision is 1.17.0 so cached glTF sources with `extras.real_size_mm` recook.
- **16-bit material height maps.** A 16-bit PNG (or other 16-bit source the pipeline reads)
  referenced by any `.material.ron` `hard_surface.parallax.height_map` slot cooks to a
  `CookedTexture` carrying an uncompressed KTX2 `VK_FORMAT_R16_UNORM` mip chain
  (`cook_texture_height16`, `write_ktx2_r16_unorm`) unless its `.meta` explicitly sets
  `heightfield: Some(true)`. Unreferenced 16-bit PNGs continue to cook as `regia_asset::Heightfield`
  so terrain and external heightfield paths remain unchanged. At runtime,
  `CompressedTexture::decode_r16()` decodes `R16_UNORM` losslessly into `LabMaterial::height_map_16`
  and the forward renderer uploads packed `(height16, curvature16)` as `Rg16Unorm` (with `Rg16Float`
  fallback when `TEXTURE_FORMAT_16BIT_NORM` is unavailable). No frozen content format changes.

### 7.2 Mesh cooking
- Vertex streams (separate buffers, so depth/shadow passes fetch positions only):
  stream 0 position `f32x3`; stream 1 normal+tangent `snorm16×4` only (octahedral normal xy, a zero,
  and the tangent sign; 8 bytes a vertex — there is no `snorm8x4` alternative);
  stream 2 UV0 `f16×2` only (4 bytes a vertex). A coordinate is always stored as `f16` (outside the
  finite half range it becomes a half infinity); there is no `f32` fallback and no second UV.
  Lightmap UV2 is not a mesh stream: the current `.flmap` keeps it in the geometry section
  (`docs/formats/lightmap.md`).
  stream 3 color `unorm16x4` linear (optional; `COLOR_0`); stream 4 skin: joints `u8x4` (≤ 256 joints) or
  `u16x4`, weights `unorm16x4` summing to exactly 65535, plus an optional second set for 8 influences
  (optional). Joint indices are the cooked skeleton's joint ids; influence slots keep the authored order.
  Morph targets are sparse: per target a name, the moved vertex indices (`u32`), position/normal/tangent
  deltas `f16x3` and the position-delta bounds (cooked mesh v2, ADR-226, `docs/formats/cooked-mesh.md`).
  Cooked mesh v3 (ADR-1622) adds `skin_influences`: 4 by default, 8 when the glTF `.meta` settings say
  `skin_influences: 8` and the skin has a second set (the streams are the same either way).
  Cooked mesh v4 ends with the optional stream 6 (ADR-16822), `stream_curvature` (`CURVATURE` / glTF `_CURVATURE`,
  `f32x2` `[k_t, k_b]` in `1/m`, optional; `docs/formats/mesh-curvature.md`).
- Index `u16` when ≤ 65535 vertices else `u32`.
- meshopt: `optimize_vertex_cache`, `optimize_overdraw` (threshold 1.05), `optimize_vertex_fetch`.
- LODs: `simplify` with attribute-aware weights on normals and UV0 (the same weights as the cluster
  cooker: normal weight 0.05 of the bounding diameter, UV weight 1 times the mesh's world length per
  UV unit), lock borders → up to 4 LODs, each with screen-size
  threshold stored in the mesh; LODs share the vertex buffer where meshopt permits (index-only LODs).
- Bounds: one mesh AABB (`aabb_min`, `aabb_max`) and one bounding sphere (`bounding_sphere`:
  centre xyz, radius in w). Submeshes are an index byte range plus a material slot
  (`index_byte_offset`, `index_byte_length`, `material_slot`). They have no bounds of their own.
- Optional CPU copy for collision (`keep_cpu_data`) and a precomputed BVH for editor picking fallback.

## 8. Hot reload
- Watcher (desktop dev builds and editor only, `notify`; a listing scan on FreeBSD, ADR-16025): source change → asset DB reimport → cooked
  output written → runtime `AssetServer` receives `Reload(id)` → reloads in place, keeping all handles
  valid → `AssetEvent::Modified`. Delivery of `Reload(id)`: an in-process channel in the editor; in a
  standalone dev build, the game's `dev-assets` watcher on the cooked cache, with the asset DB hosted by
  the `regia run` process (this is the only path before the editor exists, M4–M9); a local socket from
  the editor to a dev game it launched is Tier 2.
- Systems that cache derived data (pipelines, physics colliders from meshes) must listen to
  `AssetEvent::Modified` and rebuild.
- *As built (ADR-126, ADR-5611):* the message is `AssetReloaded { id, kind }` for a cooked asset replaced in
  place and `SourceAssetChanged { path, kind }` for a source the runtime reads; owners reload on those
  (`book/user-guide/live-asset-reload.md`). `AssetEvent::Modified` is not sent.
- *As built (ADR-7257):* a data asset (`.data.ron`) loaded with `DataAssets::load_path` is tracked as external, so
  its re-cook arrives as `AssetReloaded { kind: External }`; `data_asset_hot_reload_system` decodes it again under
  the same id and sends `DataAssetReloaded`. A value that no longer decodes keeps the previous one
  (`DataAssets::last_error`, an error entry in `AssetWatchStatus`).
- *Media catalog (ADR-16868):* while a project is open the editor also keeps `config/media_catalog.ron` up to date, if
  the project has one. `regia_asset::media_catalog::watch::MediaWatcher` scans on its own thread at the start and after a
  change of a media file, a folder or the catalog itself. New media is added and media that is gone is marked missing,
  with a notification. Nothing is relinked by the watcher; `assets.media_relink` does that, by content key first and
  then by name and size (`book/agents/media-catalog.md`).

## 9. Acceptance (M4, M11, M16)
- M4: glTF (Khronos sample models: DamagedHelmet, Sponza, FlightHelmet, Fox, CesiumMan) import, cook
  for the host platform and load at runtime; cached recook of an unchanged project is < 1 s for
  1,000 assets; texture hot reload visible within 1 s in a running dev build; `regia preview` shows and
  agent `screenshot(asset)` captures DamagedHelmet; JSON Schema + example for `.meta` and `.material.ron`
  published in `docs/formats/`; `regia upgrade-project` runs a no-op v1 migration through the migrator
  registry.
- M11: move/rename in content browser preserves all references; deleting a referenced asset warns and
  lists referencers.
- M16: `regia cook --platform android` produces ASTC paks; the same project cooks for
  `windows`/`linux` with BCn; pak loads are byte-identical to the dev cache (test).
- M11 as built (ADR-5700): the content browser's Rename / Move… moves a source *and* its `.meta`
  (the asset id never changes, so `asset:<guid>` references need no edit), rewrites the string
  literals that name the old path in referencer files before the rename (ADR-5877: `/` is part
  of a path, field names and comments are never edited), is all-or-nothing (a failed step rolls
  back), and is one undo step (a move back); the agent
  method is `editor.rename_asset` (`book/agents/content-browser.md`). Deleting a referenced asset
  is refused with its referencers listed (`regia_editor` `delete_asset`), and a source moved
  outside the editor keeps its id because the asset DB re-pairs it with its `.meta` by content hash.
- As measured (ADR-5611): the 1,000-asset recook budget is 1 s in a release test binary and 3 s in a debug
  one (`recook_benchmark.rs`, best of three); the "migrator registry" `regia upgrade-project` runs is the
  CLI's frozen-format table (`regia_cli::commands::upgrade_project`), where a current `.meta` plans as up to
  date; `regia_asset::default_registry` is the library form of the same no-op steps.

## 10. Import folder rules (`config/import_rules.ron`, ADR-3321)
*Status (2026-11-06, ADR-3321, proposed):* built — the v1 file (`docs/formats/import-rules-ron.md`),
cook-time resolution and cook-key wiring (`regia_asset_pipeline::import_rules`, `cook_inputs`),
`regia assets import-rules check`, and the agent method `assets.import_rules`.
- A project can give every source under a path glob the same partial importer settings without
  editing each `.meta`: an ordered rule list, each rule a project-relative glob (`` `*` ``, `?`,
  `**`), an optional importer filter, and a partial settings object in the `.meta` settings syntax.
- Precedence, low to high: importer default → file-name inference (a standalone texture's usage
  from its name) → matching rules in file order (later rules win field by field) → the explicit
  fields of the asset's own `.meta`.
- Rules resolve at cook time; the `.meta` keeps only explicit overrides. The matched rules are
  hashed into the source's cook key (ADR-530 local key and ADR-2612 shared key), so editing a rule
  recooks exactly the matching sources. A broken file fails the cook before anything cooks.
- Supported importers today: textures (incl. DDS/HDR), glTF (also via FBX/OBJ conversion), BVH and
  audio. `regia assets import-rules check` reports effective settings per source, the findings
  `import_rule_unused` and `import_rule_unknown_field`, and merged values the importer cannot
  parse. The editor's per-asset settings panel (work item 1482) calls
  `regia_asset_pipeline::import_rules::effective_settings` for the same numbers.

## 11. Runtime access diagnostics (C-11, ADR-8160)

`REGIA_ASSET_TRACE` opts into an append-only log of cooked-cache reads, pak opens
and payload reads, and asset-server manifest resolution. It is sampled once;
unset or empty disables it. Outcomes distinguish success, absence and other
errors, with escaped paths and no timestamps. Diagnostics never change load
results. The read-only `assets.access_trace` agent method exposes bounded recent
rows, counters and sink health. Coverage, syntax and limits are in
[`book/agents/asset-access-trace.md`](../../book/agents/asset-access-trace.md).
No cooked or authored format changes, new dependency, or preload interception.

### v0.6 batch addition: node-tracks v1 (P-11, ADR-8157)

Register `node-tracks` v1, embedded in appended `RawNodes` / `CompressedNodes`
variants of unreleased cooked-clip v3. The preexisting v3 fixtures and both
older payload readers remain supported; old clips have no node body. The
existing cooked-clip migrator and `upgrade-project` path preserve new node
bodies. There is no separate content suffix. Both writers store node channels
losslessly. See [node-tracks](../formats/node-tracks.md). This addition must
merge before the v0.6 format freeze under § 4a / ADR-7724.

## 12. Package parity (C-12, ADR-8428)

`regia package parity` runs one scripted path against the dev tree and against
an extracted package with `REGIA_ASSET_TRACE` set, then diffs the two traces.
A dev open the package does not account for fails the gate. Files in the
package that neither run touched are listed and do not fail. A source the dev
run read counts as present when the package served its cooked equivalent.
`package.parity` is the read-only agent method for a diff of traces the caller
already has. Reports are markdown and JSON. No cooked format changes.
`serde_json`, already a workspace crate, parses glTF image URIs for the diet
check. Details are in
[`book/agents/package-parity.md`](../../book/agents/package-parity.md).

### Cook-time texture tier packages (ADR-8059)

`regia cook --texture-tier NAME=MAX_EDGE_PX` is repeatable and derives complete alternative
chunk sets in `build/paks/<platform>/texture_tiers/<NAME>/`. `0` retains the full chain; no flag
preserves ordinary output. The tier step copies retained KTX2 level payloads from the full cooked
paks without encoding again, updates dimensions/indices/offsets, and preserves IDs and metadata.
The host chooses one set with its existing-format manifest, registry siblings and maps. Chunk
rules and runtime residency caps remain in force; `--lightmap-tiers` is independent. No frozen
schema changes. Scope, failure codes and selection are in `book/agents/texture-tiers.md`; this
is separate from the proposed standalone level-drop tool.

ADR-8144 restricts reduction to 2D LDR textures referenced by ordinary cooked standard
materials' residency-capped slots (base color, normal, ORM, emissive, packed detail albedo/normal).
UI usage, HDR/float, cube/array/volume, generated terrain VT/HLOD/voxel assets and textures
without such a reference keep their full cooked bytes. References are resolved across chunk
manifests, so chunk placement does not decide eligibility. No new frozen fields are needed.
If an eligible authored chain has no mip at or below the cap, retain its entire cooked file
and warn `texture_tier_missing_mip` once per id per tier-writing operation (including multiple
tiers and duplicate chunks). Other textures still reduce. Malformed data and unsupported
supercompression remain errors that preserve the previously published tier.

ADR-10205 (G-05): each finished tier directory carries a `texture_tier.stamp` text sidecar (not a
frozen format: it is a cook-output marker, read only by this step) with the source build id, a
hash of the ordinary content manifest and the copied map/why/host/trust files, and the tier's
name, cap and pak options. A repeat cook with a matching stamp, manifest, file set and chunk
sizes keeps the tier and does not rebuild or re-hash it; a different source or option rebuilds it.
A directory under `texture_tiers/` that was not requested and whose stamp names another source,
or has none, is reported once as `texture_tier_stale` and left in place. `regia assets pak-diff`
skips `texture_tiers/` below its side root, since tier paks are alternatives to the ordinary ones.
Build-profile selection of a tier (`texture_tier` beside `lightmap_tier`) is the `Regia.toml` key
of ADR-10537 (next paragraph).

ADR-10537 lets a build profile ship one tier: `[profiles.<name>] texture_tier = "NAME=MAX_EDGE_PX"` (optional
`Regia.toml` key, `None` when absent; parsed by the same checker, `texture_tier_invalid`). `regia package --profile`
writes the ordinary profile pak, derives that tier's chunk set beside it in `texture_tiers/<NAME>/` with the same tier
cook, and stages the tier's pak instead. Without the key the profile pak is byte-identical to before the key existed.
`Regia.toml` is not a hashed content format, so this is a manifest field, not a format-hashes row.

### Notify binding family (format batch 4, ADR-11403)

`.notifymap.ron` is a new version-1 family (`notify-map`), separate from every frozen
animation asset. See [`notify-map.md`](../formats/notify-map.md). Corpus and fuzz
coverage ship with the family; `regia upgrade-project` recognizes its suffix.
The maintainers record its hash with `cargo xtask check-formats --update` before integration.


### Mesh-layer GI export format resolution (ADR-10675, SP-03, 2026-11-23)

The conditional batch-2/batch-3 `bake` 3 → 4 row is resolved with no shape change:
ADR-10060's exporter uses the existing `meshes[].source` cooked-mesh paths for every
chunk's LOD 0 and writes the open mouths' bands/collars as cooked meshes alongside the
description. The registered `bake` version remains 3, with the existing v0–v2 migration
and corpus. One-sun export text remains the v1 subset; extra suns still use v3. No
format-hashes row changes and no new migrator, corpus file or fuzz target are required.

### Additive terrain rule recipe (ADR-16093)

`.layerrules.ron` (`terrain-layer-rules`, v1) stores input ranges, normalized-sum layer
contributions and minimum-spacing scatter recipes. Existing layer/scatter files cannot
express these input constraints. Outputs remain the existing LayerWeightMap and scatter
instance data. `regia upgrade-project` checks v1 and preserves bytes; no older version
exists. Format contract: [terrain-layer-rules](../formats/terrain-layer-rules.md). Fuzz target
and v1 corpus use the same name; older tables and RELEASE_BASELINE remain unchanged.

### Handoff route subformat (ADR-16153)

`handoff-route` version 2 registers the optional route tail of live handoff announcements
and rosters. Version 1 payloads migrate in memory to direct routes, preserving bytes;
`migrate_handoff_route_payload` also migrates captured payloads. It is not a project
file and has no upgrade-project suffix, like the net wire exception in § 4a.
Corpus: `crates/regia_agent/tests/fixtures/format-corpus/handoff-route/` (both versions,
announcement and roster), loaded by `regia_net`'s handoff and format-corpus tests.
The maintainers record the schema hash with `cargo xtask check-formats --update`.

### Single-file bundle container (ADR-16560)

`regiabundle` version 1 registers the `.regiabundle` transfer container of spec 146 § 9 (a new format family of
batch 4). It is a file a player shares between devices, not project content, so it has no `upgrade-project` entry.
Format contract: [regiabundle](../formats/regiabundle.md). Corpus `regiabundle/v1.bin`, loaded and mutated by
`regia_handoff`'s tests.

### Retarget setup v3 (format batch 5, ADR-16900)

| Format | Step | Migrator | Corpus | State |
| --- | --- | --- | --- | --- |
| `retarget` (`.retarget.ron`) | 2 → 3 (optional `solver` and `foot_plant`; additive, no old field changes meaning) | `migrate_retarget`, number-only from v2; the loader reads v1 and v2 (`retarget_migration_sources`) | yes (`retarget/v3.ron`) | proposed for batch 5; the hash moves with `cargo xtask check-formats --update` |

### Mesh layers source v3 (format batch 5, ADR-16872)

| Format | Step | Migrator | Corpus | State |
| --- | --- | --- | --- | --- |
| `terrain-mesh-layers` (`.meshlayers.ron` and `.passages.ron`) | 2 → 3 (optional `voxel_volumes` and `voxel_seam_mm`; additive, no old field changes meaning; a passages file keeps its shape) | `migrate_terrain_mesh_layers`, number-only from v1 and v2; the loader reads v1 and v2 (`mesh_layers_migration_sources`) | yes (`terrain-mesh-layers/v3.ron`) | proposed for batch 5 |


### Gaussian capture family (format batch 4, ADR-15477)

`gaussian-splat` v1 (`.gsplat`) is an additive world-space capture format, documented in
[`docs/formats/gaussian-splat.md`](../formats/gaussian-splat.md). It stores bounded oriented Gaussians,
linear opacity and degree-0..3 RGB SH, with BLAKE3 integrity. The typed FCKD envelope remains unchanged.
The loader and `regia upgrade-project` validate v1 and refuse unknown versions; there is no older
layout to migrate. Plain 3DGS PLY cooks through the existing PLY reader; glTF files with
`KHR_gaussian_splatting` and `.spz` files cook to the same v1 layout (ADR-16762,
[`docs/specs/gaussian-splats.md`](gaussian-splats.md)). The runtime fuzz target is
`gaussian_splat_parse`.

| Format | Change | Migrator | `upgrade-project` | State |
|---|---|---|---|---|
| `gaussian-splat` (`.gsplat`) | new v1 (batch 4): bounded oriented Gaussians and degree-0..3 RGB SH | `migrate_splat` validates and rewrites v1; other versions refused | yes (validates current files and leaves them unchanged) | built (ADR-15477); corpus `gaussian-splat/v1.gsplat`, fuzz target `gaussian_splat_parse`, schema fingerprint registered |

### Cooked set publish (ADR-16777)

The files directly in `.regia/cooked/<platform>/` (outputs, `*.key`, `cook_keys.bin`, `asset_manifest.bin`,
`asset_registry.bin` and the stream files) are one set. A cook, the live cook and an extension cook change it in three
steps:

1. **Stage.** Every changed output goes to `.cook-staging-<pid>-<n>/set/<name>`, and every removed one gets an empty
   marker in `.cook-staging-<pid>-<n>/removed/<name>`. The cooking thread reads its own staged files.
2. **Switch.** One rename of the staging directory to `.cook-publish/`. This is the only step a reader can notice.
3. **Finish.** The files move to their usual places, the marked ones are deleted and the directory is removed.

`regia_asset::cook_set` resolves a cooked path: the published set first, then the usual place. Readers never repair
anything, so they also work on a read-only volume. Every cook finishes a waiting set before it starts, and deletes staging
directories left by stopped cooks when it holds the exclusive cook lock. `regia_asset_pipeline::settle_cooked_cache` does
the same for commands that list the directory. The asset database is saved after the switch, so it never describes
outputs that were not published; a cook killed between the two repeats that work next time.

A cook of some sources only (the live cook, an extension cook, a recorded terrain) writes back the manifest it read plus
its own rows. Over a damaged `asset_manifest.bin`, or a missing one while the cache holds cooked files or a ledger, it
returns an error that names the full cook (`regia cook`) and leaves the cache as it is; the live cooker of the editor and
`regia run --dev` then runs the full cook once and goes on. A cancelled full cook over such a manifest publishes nothing.

The set does not cover subdirectories of the cache, which hold per-tool caches, or the first cook of a terrain made in the
editor, whose manifest rows come last. Cooked files are not flushed, so the guarantee is about stopped processes. While a
cook runs it needs extra space for the outputs it changed. A reader that keeps an old manifest in memory across a publish
can meet newer files until it reloads.

### Take record (format batch 4, ADR-16647)

`<take stem>.take.json` is a new version-1 family (`take-record`), written by `capture.stop` beside
a live-captured take. No existing format changes. See [`take-record.md`](../formats/take-record.md).
The format-hashes row, corpus file, fuzz target and `regia upgrade-project` row ship with it.

### Video motion capture files (format batch 5, ADR-17670)

| Format | Step | Migrator | Corpus | State |
| --- | --- | --- | --- | --- |
| `mocap-keypoints` (`.keypoints.json`) | new, v1: 2D body points of a video, written by any detector | none (first version); listed by `regia upgrade-project` and left in place | yes (`mocap-keypoints/v1.json`) | proposed for batch 5; the hash is written with `cargo xtask check-formats --update` |
| `mocap-weights` (`.mocapweights.ron`) | new, v1: the networks an import may load, with license, pin and training data | none (first version) | yes (`mocap-weights/v1.mocapweights.ron`) | as above |
| `mocap-lifter` (`.mocaplift`) | new, v1: weights of the lifting network | none (first version) | yes (`mocap-lifter/v1.mocaplift`) | as above |

Contracts: [mocap-keypoints](../formats/mocap-keypoints.md), [mocap-weights](../formats/mocap-weights.md),
[mocap-lifter](../formats/mocap-lifter.md). They are read by the desktop asset pipeline only; the clips an import
writes are ordinary cooked clips.
