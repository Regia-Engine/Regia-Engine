# Render a Gaussian capture

<!-- index: Gaussian splats -->
<!-- index: PLY -->
<!-- index: SPZ -->
<!-- index: KHR_gaussian_splatting -->

1. Export the capture as one of these files. Use meters and the intended world coordinate system.
   - a plain 3DGS `.ply` with position, log scale, WXYZ rotation, logit opacity and degree-0..3 SH fields;
   - a `.gltf` or `.glb` whose point primitives use `KHR_gaussian_splatting`;
   - an `.spz` file, version 1 to 4, up to degree 3.
2. Put the file under `assets/`, then run `regia cook --project .`. Keep the generated `.meta`
   sidecar with the source. The cooked manifest identifies the file as a `SplatAsset`.
3. In a running project with the agent protocol, call `splat.load` with the project-relative
   path of that manifest entry's `.fckd` file. Poll the returned job with `agent.job_status`.
4. Call `splat.set {"enabled":true,"max_splats":10000}` and aim the camera at the capture.
   The runtime draws it into the single-sample HDR frame before tonemapping.
5. Inspect `splat.inspect`. `count` is the resident count; `rendered_count` is the budgeted
   count. GPU `sort_ms` and `raster_ms` arrive after completed timestamp readback, or remain
   null when unsupported.

SH colors enter the linear HDR frame as radiance. For a visual check, pin the camera exposure
and use a dark background so the tonemapper preserves the capture's color differences.

The default budget is 100,000. Start smaller for dense captures. On Mobile profiles the default
is off; opt in explicitly after measuring the target device. `enabled:null` restores the profile
default and `max_splats:0` disables work.

A Rust host may insert `regia_render::gaussian_splats::SplatScene` into the world. The runtime
extracts the capture and its settings automatically. Hosts managing a `FrameRenderer` directly
call `set_gaussian_splats` with the extracted state before drawing. An entity transform does
not move a world-space capture.

Opaque meshes hide farther splats. Nearer splats blend over the mesh plate, while overlapping
translucent meshes remain subject to sorted-alpha approximations. This is a rendering/import
path; capture training is external. See [agent commands and errors](../../agents/gaussian-splats.md).

To check a file before cooking it, call `editor.splat_inspect` with its `path`. It reports the splat
count, the SH degree and what the importer leaves out. Keep splats and ordinary meshes in separate
glTF files: a file that holds both is refused.
