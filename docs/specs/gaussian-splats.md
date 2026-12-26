# Gaussian capture rendering

ADR-15477, v0.9.3 look line. This path imports and renders already trained captures. Training,
COLMAP and capture reconstruction are external. Brush's Apache-2.0 forward kernels are the
port source; `docs/ported-sources.toml` pins the revision and local files.

## Asset and importer

The additive `gaussian-splat` v1 family has no dependency on an existing frozen scene or model
layout. See [the wire specification](../formats/gaussian-splat.md). The PLY importer uses the
existing bounded PLY reader, supports ASCII and both binary endian variants, and maps standard
3DGS attributes into immutable validated records. It requires complete SH bands through degree
three, rejects missing or duplicate properties, and refuses compressed variants. Source coordinates
are preserved. Existing ordinary mesh PLY cooking remains available when 3DGS fields are absent.

Two more source formats cook to the same family (ADR-16762); neither adds a cooked layout or a render
change. `regia_asset_pipeline::splat_import` holds both readers and the shared transform.

### glTF: `KHR_gaussian_splatting`

A `.gltf` or `.glb` file is a capture when a primitive carries the extension or `extensionsRequired`
lists it. A file that lists it only in `extensionsUsed` and has no such primitive stays on the mesh path.

| Input | Handling |
|---|---|
| `mode` | points only |
| `kernel` | `ellipse`; another kernel is refused as unsupported |
| `colorSpace` | `srgb_rec709_display` or `lin_rec709_display`; reported, coefficients stored unchanged. Primitives of one file must agree |
| `projection`, `sortingMethod` | `perspective` and `cameraDistance`; another value is a warning, and the renderer's own projection and order apply |
| `POSITION` and the prefixed `ROTATION`, `SCALE`, `OPACITY` | required, in every component type the extension allows; opacity is linear, and scale is a linear extent in meters |
| `SH_DEGREE_l_COEF_m` | degree 0 required; bands complete and contiguous through degree three |
| nested `extensions` | refused by name when the plain attributes are missing; a warning when they are complete |
| node transforms | applied to position, rotation, extent and the bands above degree zero. A node that shears, mirrors or flattens is refused, since the record cannot express the result |
| skins, morph targets, animations, other custom attributes | left out with a warning |
| ordinary geometry in the same file | refused: one source cooks to one asset |

A file that requires the extension without a valid splat primitive is an error. A zero extent becomes
`1e-7` m, because the cooked record stores strictly positive extents. Coordinates stay in glTF axes
unless the `.meta` sidecar sets `forward` or `scale`, which then act as a root transform.

### SPZ

Versions 1 to 3 (one gzip stream) and version 4 (a table of contents and one Zstandard frame per array)
are read, degree zero through three. Coordinates are RUB, the glTF axes, unless the file's coordinate-system
record names another order; the reader turns the capture into RUB. Every declared size is checked against
the file and against the count limit before allocation, Zstandard windows are limited to 128 MiB, and content
checksums are verified when present. Degree four is refused as unsupported. SPZ takes no import settings.

Quantization is the format's own: positions step by `2^-fractionalBits` m, log extents by 1/16, opacity
by 1/255, base color by 1/38.25, and higher bands by the file's bucket size.

### Limits and errors

A source file may hold 512 MiB and 1,000,000 splats. Errors carry stable codes: `splat_gltf_invalid`,
`splat_gltf_unsupported`, `splat_spz_invalid`, `splat_spz_unsupported`, `splat_limit`, `splat_settings`
and `splat_io`. PLY errors keep their `ply_*` codes.

The runtime has a built-in typed asset loader. `SplatScene` carries an immutable shared asset and
runtime settings; extraction synchronizes it to the window and offscreen renderers. There is one
world-space capture per render world. No saved scene, profile, model or material field is added.

## Forward passes

1. Project the mean and oriented covariance using the homogeneous world-to-clip Jacobian.
   Add 0.3 pixel variance on the diagonal, invert the 2×2 covariance and derive ellipse support
   at alpha 1/255. Cull behind the camera, outside depth range or screen support, or below cutoff.
   Evaluate RGB real SH in the camera-to-mean direction and multiply by HDR pre-exposure.
2. Sort `(nonnegative depth bits, original index)` using eight stable four-bit GPU radix passes.
   Each pass uses 128-thread histograms, a bounded bin/group prefix scan, and stable scatter.
   Stable input order breaks equal-depth ties; invalid records have the final sentinel key.
3. Rasterize 8×8 tiles. Threads cooperatively load 64 sorted candidates, reject support outside
   the tile, compact the batch in depth order, then evaluate accepted ellipses at pixel centers. Each pixel rejects means behind
   opaque depth. Front-to-back premultiplied alpha uses the Brush cutoff and transmittance stop.
4. Composite the premultiplied layer over the mesh plate in linear HDR before the existing
   tonemapper. No hard splat depth is written: translucent meshes retain sorted-alpha limitations.

The candidate stream is bounded by the admitted record budget; it does not allocate an unbounded
per-tile duplicate list. Traversal cost grows with admitted records times tiles. This is an explicit
memory/performance tradeoff, not a claim of the upstream renderer's performance. GPU resources are
retained while asset, budget, device and viewport stay compatible. Timestamp readback is asynchronous.
No CPU sort or CPU raster fallback runs in the production path.

The frame path currently requires single-sample HDR and excludes reflection-probe captures.
Mobile presets default off through their forward-lite tier flag. An explicit override enables them;
a zero count budget disables work. The default budget is 100,000, with at most 1,000,000 stored
records and an additional check against the actual device storage-buffer limit.

## Protocol and acceptance

`splat.load` is a cancellable background job for a project-relative raw or FCKD capture. Publication
happens atomically after complete validation. `splat.inspect` returns count, SH degree, configured
budget and last completed sort/raster times; absent timestamps are null. `editor.splat_inspect` runs an
importer without cooking and reports the source's splat count and SH degree. `splat.set` validates the
whole request before changing runtime settings. See [the agent page](../../book/agents/gaussian-splats.md).

Acceptance compares 10,000 synthetic records on lavapipe against the CPU projection/SH and pixel
reference, checks stable order and permutation, verifies opaque-depth rejection, and verifies the
frame reaches HDR composition and the tonemapper. The cooked format has round-trip, damage,
truncation, version refusal and fuzz checks. Import tests include byte order, arbitrary property
order, SH channel order and real project cooking. The glTF and SPZ tests cook a file built in test code
from a known splat set and compare it with the equivalent PLY cook (glTF, float tolerance) or with the
source splats (SPZ, one quantization step); every truncated prefix of both must be an error, and the
`import.gltf_splat` and `import.spz` fuzz targets run both readers. An image golden may be added only by the reference
host's integration change with an explicit blessing reason.
