# Regia patches to egui-wgpu 0.36.2 (MIT OR Apache-2.0, upstream emilk/egui, `crates/egui-wgpu/`)

Portions ported from egui-wgpu (https://github.com/emilk/egui/tree/main/crates/egui-wgpu), version 0.36.2.
Copyright (c) the egui authors. MIT OR Apache-2.0; used under MIT.
The complete vendored source distribution is under `vendor/egui-wgpu/` (the crates.io archive of 0.36.2, sha256
`5cef1f6d1bba40b09a4d0d62cb822b81030922cfbf65c5373398c3a3caafc5bd`, the checksum `Cargo.lock` held); the
licence texts are in `LICENSE.MIT` and `LICENSE.APACHE`. The root `Cargo.toml` points `[patch.crates-io] egui-wgpu`
here, so `regia_editor` (and `samples/product_viewer`) build this copy. Removed from the archive:
`.cargo_vcs_info.json`, `Cargo.toml.orig`, `Cargo.lock`, `.cargo-ok`. Added: `rustfmt.toml`
(`disable_all_formatting`, as `vendor/naga` and `vendor/wgpu-hal`: `cargo fmt --all` reaches path dependencies),
`LICENSE.MIT`, `LICENSE.APACHE` (the archive omits them; they are the standard MIT and Apache-2.0 texts).
Added `[dev-dependencies] pollster` and `wgpu` with the `noop` feature, so the no-panic tests run on wgpu's
headless NOOP backend.

The two changes below are small, self-contained backports of the robustness fixes in the egui 0.37 development
branch (the "surface fit" and "lost-device buffer upload" patches), each marked `Regia patch (ADR-15385)`.
They do not change egui-wgpu's public behavior beyond replacing a panic with a returned error / a skipped frame,
and adding two additive `WgpuError` variants.

## Surface fit and startup error scopes (E2+E3)

`Surface::configure` rejects a surface larger than the device's `max_texture_dimension_2d`, and wgpu reports
that as an uncaptured validation error, which panics by default. A window bigger than the GPU's limit (restored
at a larger monitor's scale, stretched across monitors, …) closed the app before its window appeared; wgpu's GL
backend also timed out at startup on some drivers (`ConfigureSurfaceError::GpuWaitTimeout`), again before app
code could install an error handler.

Changes, all in `src/winit.rs` and `src/lib.rs`:

1. `winit.rs`: a public `surface_fit(width, height, max_side)` returns the surface size and the draw factor that
   keeps neither side over `max_side`; both sides shrink by one factor, the longer side becomes exactly
   `max_side`, and a non-zero side never becomes zero.
2. `winit.rs`: `SurfaceState` stores `default_config` (the surface's `get_default_config` answer, queried once at
   install — the capability query behind it costs milliseconds on some drivers and does not change with size),
   the window's own `window_width`/`window_height`, and the `render_scale`.
3. `winit.rs`: `install_surface` and `resize_and_generate_depth_texture_view_and_msaa_view` configure the
   surface at the fitted size; `paint_and_update_textures` multiplies `pixels_per_point` by `render_scale` so
   egui draws the whole window into the smaller surface.
4. `winit.rs`: a public `catch_errors(device, f)` helper wraps `f` in wgpu validation, out-of-memory and internal
   error scopes and returns the first error instead of handing it to wgpu's panicking uncaptured-error handler.
5. `winit.rs`: `add_surface` runs `install_surface` inside `catch_errors` and returns
   `WgpuError::ConfigureSurface` on failure, keeping nothing for the window (eframe's caller can fall back, e.g.
   to OpenGL).
6. `lib.rs`: `RenderState::create` runs `Renderer::new` inside `catch_errors` and returns
   `WgpuError::CreateRenderer` on failure; `WgpuError` gains the additive `ConfigureSurface(wgpu::Error)` and
   `CreateRenderer(wgpu::Error)` variants (both `#[cfg(feature = "winit")]`).

## No-panic mesh upload on a lost device or full VRAM

`queue.write_buffer_with` returns `None` when wgpu cannot stage the upload (a lost device, or a staging
allocation refused under memory pressure), and 0.36.2 panicked on it.

Changes, all in `src/renderer.rs`:

1. `Renderer` gains a `mesh_upload_failed` flag.
2. `update_buffers` no longer panics: a `None` staging buffer logs once per failure episode (an `error` only on
   the first frame of a failure), marks the mesh upload failed, drops the failed buffer's capacity so it is
   recreated, and skips the rest of the mesh upload (paint callbacks still prepare and paint).
3. `render` skips `Primitive::Mesh` jobs while `mesh_upload_failed` is set, until the next successful upload
   clears it.

Tests (`src/renderer.rs` `#[cfg(test)]` and `src/winit.rs` `#[cfg(test)]`), all headless on wgpu's NOOP backend:
`a_lost_device_skips_the_meshes_instead_of_panicking`, `failed_mesh_uploads_keep_callbacks_and_recreate_the_failed_buffers`,
and `surface_fit_keeps_windows_within_the_limit`.

Entries in `docs/decisions.md`: ADR-15385.
