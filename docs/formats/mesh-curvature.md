# Mesh curvature vertex attribute (`CURVATURE` / `_CURVATURE`)

Optional per-vertex directional curvature stream consumed by curved silhouette parallax occlusion
mapping (`ADR-16822`, `regia_asset::curvature`, `regia_render::silhouette_pom`). This page is the
app-writable contract for external exporters and content generators.

## Contract

| Property | Specification |
|---|---|
| Logical attribute name | `CURVATURE` (`regia_asset::CURVATURE_ATTRIBUTE_NAME`) |
| glTF 2.0 attribute name | `_CURVATURE` (`regia_asset::GLTF_CURVATURE_ATTRIBUTE_NAME`) |
| Component count & order | 2 components: `[k_t, k_b]` (`x = k_t` along tangent `T`, `y = k_b` along bitangent `B = (N × T) * w`) |
| Element type | Signed IEEE-754 `f32` (`VEC2` of `FLOAT`, glTF componentType `5126`) |
| Cooked storage | `CookedMesh::stream_curvature` (stream 6, format v4): tightly packed little-endian `f32x2` (8 bytes per vertex), empty when absent |
| Runtime vertex stream | Optional vertex buffer slot 1 (`@location(7)` `vec2<f32>` in `SILHOUETTE_CURVATURE` shader variants; `regia_render::MeshCurvature`) |
| Units | `1/m` (inverse metres in object space, matching `POSITION` metres) |
| Sign convention | Positive (`> 0`) = convex (surface bends away from outward normal `+N`); negative (`< 0`) = concave (surface bends toward `+N`); `0` = flat |
| Non-finite handling | `NaN` or `±inf` is sanitized to `0.0` during packing and cooking |
| Fallback when missing | Exact flat Part A silhouette POM path (no `SILHOUETTE_CURVATURE` shader variant compiled or bound; output is byte-identical to a build without curved silhouettes) |

## Local quadric formula

At a vertex with orthonormal tangent frame `(T, B, N)` in object space, `CURVATURE = [k_t, k_b]`
defines the local quadratic surface beneath the vertex in tangent-space metres `(u, v)`:

```text
z(u, v) = -0.5 * (k_t * u^2 + k_b * v^2)
```

Canonical examples (outward normals):

- **Sphere of radius `r` m:** `k_t = +1/r`, `k_b = +1/r`.
- **Cylinder of radius `r` m** (tangent `T` around circumference, bitangent `B` along axis):
  `k_t = +1/r`, `k_b = 0.0` (or `[0.0, +1/r]` when `T` runs along the axis).
- **Flat plane:** `k_t = 0.0`, `k_b = 0.0`.
- **Concave bowl of radius `r` m** (inward normals): `k_t = -1/r`, `k_b = -1/r`.

Under a node transform or uniform import scale `s > 0`, object-space curvature scales as
`k_scaled = k / s` (`regia_asset::scale_curvatures`). In the vertex shader, arbitrary model-matrix
axis scales `(S_t, S_b, S_n)` convert object-space curvature to world space as
`k_t_world = k_t * S_n / (S_t * S_t)` and `k_b_world = k_b * S_n / (S_b * S_b)`.

## Curved ray march and silhouette discard

Along an inward tangent-space view ray `p(r) = (-v_t r, -v_b r, -v_n r)` (ray distance `r >= 0` in
metres, `v_n = |N · V|`), Euler's directional curvature along the ray's tangent projection is:

```text
k_v = k_t * v_t^2 + k_b * v_b^2
```

The ray's depth below the curved base quadric is:

```text
d(r) = v_n * r - 0.5 * k_v * r^2
```

With relief depth `H = pom_scale` (metres):

- When `v_n^2 - 2 * k_v * H >= 0`, the ray reaches the inner relief boundary `d = H` at
  `r_max = 2 * H / (v_n + sqrt(v_n^2 - 2 * k_v * H))`.
- When `k_v > 0` and `v_n^2 - 2 * k_v * H < 0` (grazing ray near a convex silhouette), the ray
  reaches peak depth `v_n^2 / (2 * k_v) < H` and exits the outer shell at `r_exit = 2 * v_n / k_v`.
  If the marched heightfield never rises to intersect the ray before `r_exit`, the ray leaves the
  curved surface and the fragment executes `discard` (silhouette clipping).

When `|k_t| < 1e-6` and `|k_b| < 1e-6`, the shader and CPU reference fall back to the flat Part A
march (`silhouette_pom::evaluate`).

## glTF export and cook-time fitting

External exporters write `_CURVATURE` as a `VEC2` `FLOAT` attribute on each primitive that wants
curved silhouettes. Its element count must equal `POSITION`'s vertex count, and the accessor must be
`VEC2` of `FLOAT`; either mismatch is an import error naming `_CURVATURE`.

**Tangent frame.** The importer does not read a primitive's `TANGENT` attribute. It generates MikkTSpace
tangents from `POSITION`, `NORMAL` and `TEXCOORD_0`, and `[k_t, k_b]` is measured along that generated
frame: `k_t` along `T` (the direction of increasing U), `k_b` along `B = (N × T) * w`. An exporter with
curvatures in another frame (principal directions, or its own tangents) must resolve them into this one
first. The import cannot detect a different frame.

**Node scale.** Node transforms are baked into the vertices, and the import divides the authored values by
the mean of the node's three world axis scales. That is exact for uniform scale only; apply a non-uniform
scale to the mesh before writing `_CURVATURE`.

**UV scale.** The march moves the UV by the ray's tangent-space travel in metres, so it reads one UV unit
as one metre of surface. At another texel density the outline still follows the quadric, but the height
samples along a grazing ray are taken too far apart or too close together.

Assets that do not author `_CURVATURE` keep an empty curvature stream by default. Opting in at cook
time computes `[k_t, k_b]` from mesh positions, normals, tangents, and triangle indices via a
per-vertex one-ring least-squares fit of normal change (`regia_asset::compute_vertex_curvatures`):

- File-wide in `.meta` `GltfImporterSettings`: `compute_curvature: true` (default `false`).
- Per mesh node in `.meta` `MeshImportSettings`: `meshes: [(mesh: "rock", compute_curvature: true)]` (default `false`).

A material's `silhouette_pom: (compute_curvature: true, ...)` in `.material.ron` is stored and
round-trips, but no cook step reads it: a mesh is cooked without loading the materials assigned to it.
Set the option in the mesh's `.meta`.

Authored `_CURVATURE` attributes are never overwritten by the cook-time fit.

## Packaging

The GPU-ready pak form of a mesh (`docs/formats/cooked-pack-guide.md`) has no curvature slot. A mesh
whose `stream_curvature` is not empty therefore stays in the compact form in every pak, so the stream
is never dropped. It pays the compact form's load cost (vertex packing and tangents at load time).

## Runtime attach

Loading a mesh returns the stream in `regia_asset::CpuMesh::curvatures` (empty when the asset has
none). The engine does not attach it to an entity by itself: code that spawns the mesh inserts the
component next to its `MeshRenderer`.

```rust
if !mesh.curvatures.is_empty() {
    entity.insert(regia_render::MeshCurvature(Arc::new(mesh.curvatures.clone())));
}
```

- The stream's length must equal the mesh's vertex count, in the mesh's vertex order.
- The renderer keeps one stream per mesh. Entities that share a mesh share the stream, so clone one
  `Arc` for all of them.
- Coarser color LODs reuse the same stream, because they index the same vertices.
- `material.set_silhouette_pom` with `compute_curvature: true` inserts the component from the entity's
  current mesh instead; `false` removes it. `material.silhouette_pom` reports `has_curvature`,
  `curvature_vertices` and `curved_active`, which shows whether the curved path is in use.

## References

- M. M. Oliveira and F. Policarpo, "An Efficient Representation for Surface Details", UFRGS
  Technical Report RP-351, 2005 (per-vertex quadric relief mapping).
- S. Rusinkiewicz, "Estimating Curvatures and Their Derivatives on Triangle Meshes", 3DPVT 2004
  (one-ring Weingarten normal-change least-squares fit).
