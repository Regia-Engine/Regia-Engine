# Regia patches to wgpu-hal 30.0.1 (MIT OR Apache-2.0, upstream gfx-rs/wgpu, `wgpu-hal/`)

Portions ported from wgpu-hal (https://github.com/gfx-rs/wgpu/tree/trunk/wgpu-hal), version 30.0.1.
Copyright (c) the gfx-rs developers. MIT OR Apache-2.0; used under MIT.
The complete vendored source distribution is under `vendor/wgpu-hal/` (the crates.io archive of 30.0.1, sha256
`b6b7fb58561a792bc237628ba0792e332de418fefe145f13b5ed8201e6d52f58`, the checksum `Cargo.lock` held); the licence
texts are in `LICENSE.MIT` and `LICENSE.APACHE`. The root `Cargo.toml` points `[patch.crates-io] wgpu-hal` here, so
wgpu and wgpu-core build this copy. Removed from the archive: `.cargo_vcs_info.json`, `.cargo-ok`,
`Cargo.toml.orig`, and (ADR-11044, AGENTS.md rule 2: no GLSL or HTML source in the repository)
`examples/raw-gles.em.html` (the emscripten page of the `raw-gles` example; no build reads it) and
`src/gles/shaders/{clear,srgb_present}.{vert,frag}`, whose text is now the Rust constants `REGIA_CLEAR_VERT`,
`REGIA_CLEAR_FRAG` (`src/gles/adapter.rs`) and `REGIA_SRGB_PRESENT_VERT`, `REGIA_SRGB_PRESENT_FRAG`
(`src/gles/web.rs`), byte for byte, in place of the four `include_str!`. Added: `rustfmt.toml`
(`disable_all_formatting`, as `vendor/naga`: `cargo fmt --all` reaches path dependencies). Port record:
`docs/ported-sources.toml`; dependency row: `docs/03-workspace-and-dependencies.md`.

## DX12 shader bytecode disk cache (ADR-10973)

Upstream keeps the bytecode DXC (or FXC) makes in a per-device, in-memory cache only (`Device::shader_cache`), and
the DX12 backend has no pipeline cache in wgpu 30 (`create_pipeline_cache` does nothing). So every DX12 launch ran
the HLSL compiler for every pipeline again: 4-7 s for each large fragment shader on an i7-8700K and on an Intel N150
, and a partner game's loading screen took 220-234 s on DX12 against 33-68 s on Vulkan on the same
RTX 3080 Ti, where the Vulkan driver's own disk cache serves the warm launches.

Changes, each marked `Regia patch (ADR-10973)`:

1. `src/dx12/regia_dxil_cache.rs` (new): `set_dxil_disk_cache_dir`, `dxil_disk_cache_dir`, `dxil_disk_cache_stats`
   (re-exported from `wgpu_hal::dx12`), and the cache entry: one file per compiled shader, named by an FNV-1a 64 hash
   of its key, holding a magic, the whole key, the bytecode's FNV-1a 64 checksum and the bytecode. A read returns the
   bytecode only when the stored key equals the asked one and the checksum matches (a hash collision, a cut or a
   damaged file is a miss); a write goes to a unique temporary file that
   is renamed into place. Every I/O failure is a miss; nothing fails a pipeline.
2. `src/dx12/shader_compilation.rs`: `CompilerContainer::regia_cache_identity` (ADR-11044): `dxc` / `static-dxc`
   `<major>.<minor> commit <count> <hash>` (`IDxcVersionInfo`, `IDxcVersionInfo2`), or `fxc d3dcompiler_47 <bytes>
   <FNV-1a 64>` of the loaded DLL; measured once per compiler, `None` when it cannot be read (no disk cache then).
   `compile_fxc` and `compile_dxc` take their debug flags from `regia_dxil_cache::emits_debug_info`.
3. `src/dx12/device.rs` `load_shader`: after an in-memory miss, the key (adapter and driver; compiler identity; the
   debug and 16-bit flags the compiler gets; `-HV 2018`; the target profile; the entry point; the full HLSL text naga
   wrote) is looked up on disk; a hit becomes `CompiledShader::Precompiled` (the variant upstream already uses for
   DXIL passthrough), a miss compiles as before and writes the result. No key without both identities.
4. `src/dx12/mod.rs`: the module and its re-exports; the `regia_dxil_adapter` field of `Adapter` and `Device`.
5. `src/dx12/adapter.rs` (ADR-11044): `expose` builds `regia_dxil_adapter`
   (`<vendor>:<device> subsys <id> rev <n> driver <a.b.c.d>`, `None` without a driver version); `open` hands it to
   the device.
6. `src/gles/adapter.rs`, `src/gles/web.rs` (ADR-11044): the four GLSL programs as Rust constants (above).

The cache directory is bounded (ADR-11044): `set_dxil_disk_cache_limit` / `dxil_disk_cache_limit`, default
`DEFAULT_DXIL_DISK_CACHE_LIMIT` (64 MiB); a write past it removes the least recently used files (a hit refreshes the
modification time) down to three quarters, never the file just written; old-schema and leftover temporary files
count and go first; `DxilDiskCacheStats::evicted` counts removals.

Off until a host calls `set_dxil_disk_cache_dir(Some(dir))`; `regia_render` does so on DX12 devices with
`<pipeline cache dir>/dxil` (`REGIA_DXIL_CACHE=0` keeps it off). The next wgpu bump upstreams or drops the patch (below).

## Test seam (ADR-10985, ADR-11044)

`Entry::new` and `Entry::for_compilation` (the flag projection of `Device::load_shader`) are platform-neutral, so
`crates/regia_core/tests/dxil_cache_review.rs` compiles this module on Linux and drives the real file I/O: the key,
corruption, the FXC/DXC debug projection, the adapter and compiler parts and the size bound.

## At the next wgpu bump: upstream or drop (ADR-11044 § 4)

Not a re-apply by default. With the GPU/UI coupling group (`docs/03` § 2): drop this patch if upstream wgpu-hal has a
DX12 pipeline or shader bytecode cache by then, and use that; otherwise the owner proposes the hook upstream (a
host-supplied bytecode cache in `Device::load_shader`), and this patch is re-applied for that one bump only while the
proposal is open; if upstream declines, retire the vendored crate: cook DXIL ahead of time and create the modules
through wgpu's DXIL passthrough. Unchanged upstream code keeps upstream's lints (direct `cargo clippy` on this crate
reports two `needless_late_init` in `dx12/command.rs` and `dx12/device.rs`; the gate does not lint path
dependencies outside the workspace).

## Metal initial hidden drawable (ADR-11342, ADR-11635)

The occlusion guard in `src/metal/surface.rs` prevents a window created hidden from
presenting the frame that its host waits for before reveal. `regia_initial_acquire.rs`
(original Regia policy code) permits up to `HIDDEN_ATTEMPTS` (3) occluded attempts per surface
while no drawable has been returned. The allowance is spent only when `nextDrawable` returns a
drawable (visible or not): from then on every occluded attempt is refused at once, and visible
acquisitions continue normally (ADR-11635; before it, the one attempt was spent before
`nextDrawable` ran, so a failed or unattached first acquire left the window hidden for good). A
new surface gets its own allowance. `src/metal/mod.rs` stores that policy only on macOS; iOS and
other backends are unchanged. The renderer's real-primary-present acknowledgment still controls
reveal. Portable tests: `cargo test -p regia_core --test metal_initial_acquire`. Native acceptance
additionally requires `stage_cycle --cycles 50` on the Mac. Remove/re-evaluate at the coupled wgpu
bump if upstream supports an initial hidden present. Existing upstream MIT/Apache-2.0 notices and
the original vendored port record remain in force; no upstream fix was copied.

An unattached layer's acquire counts as visible: it is not filtered, and only a returned drawable
ends the bootstrap, so a later attachment to a hidden window still has its hidden attempts when
the unattached acquires returned none. Unattached rendering remains unfiltered as upstream.

## Vulkan swapchain release with a texture still held (ADR-12288)

After a device loss wgpu-core keeps the surface texture a frame acquired (its `present` and `discard` return on the
invalid device before they take it) and drops it only after `unconfigure`, so `release_resources` in
`src/vulkan/swapchain/native.rs` met that texture's acquire and present semaphores still shared and panicked on its
`Arc::into_inner(..).expect(..)`. A semaphore still held is now left to its holder (one semaphore of a lost device,
logged with `log::warn!`) and the release goes on, so the swapchain and the `VkSurfaceKHR` are destroyed and the native
window is free for the recovered device's swapchain (`regia_render` device recovery drops the window surfaces instead
of leaking them). The rule is `src/vulkan/swapchain/regia_release.rs` (original Regia code); portable tests:
`cargo test -p regia_core --test vulkan_swapchain_release`. Re-evaluate at the coupled wgpu bump if upstream releases a
swapchain whose texture is still held without panicking.

## Metal surface sublayer detach (ADR-12302)

`Instance::create_surface` (`src/metal/mod.rs`) gets its layer from raw-window-metal, which adds a new `CAMetalLayer`
as a sublayer of the view's layer unless the view's own layer is one. Upstream never removed it, so the view's layer
kept every recreated surface's old layer and its drawables (on the Mac, stage changes grew the IOSurface footprint by
about three drawables per surface). The patch stores `regia_owned_sublayer` (`!Layer::pre_existing()`) on the
`Surface`, and `Drop for Surface` (`src/metal/surface.rs`) calls `removeFromSuperlayer` on the main thread, or queues
it there with `performSelectorOnMainThread:withObject:waitUntilDone:NO` from any other thread. Layers passed in by the
caller (`create_surface_from_layer`) are never detached. Verified on the Mac with `stage_cycle` and an outside
`footprint` sampler (ADR-12302 record). At the next wgpu bump: drop the patch if upstream detaches the layer itself,
otherwise propose it upstream and re-apply. Original Regia code; upstream MIT/Apache-2.0 notices are unchanged.

## Host API level for direct dependents (ADR-12561)

Cargo applies `[patch]` only from the root manifest of a build, so a game that depends on the engine by path or git
builds upstream wgpu-hal 30.0.1 unless its own root repeats the engine's `[patch.crates-io]` entries, and code calling
the patched API (`dx12::set_dxil_disk_cache_dir` and the rest of the DXIL disk cache) did not compile there (E0425
on `x86_64-pc-windows-msvc`). `Cargo.toml` now declares `links = "regia_wgpu_hal"` and `build.rs` prints
`cargo:api=1`; Cargo passes that to the build scripts of direct dependents as `DEP_REGIA_WGPU_HAL_API`. Upstream
wgpu-hal has no `links` key, so the variable is absent there. `regia_render` depends on wgpu-hal directly (no new crate
in the graph) only to read it, and sets `cfg(regia_vendored_wgpu_hal)` when the level is 1 or more; the DX12 disk cache
calls compile only under that cfg. Level 2 adds the pipeline descriptor observer. Level 3 adds Vulkan present id and present wait (ADR-14604). Level 4 adds the queue submission observer. Level 1 is the DXIL disk cache API (ADR-10973, ADR-11044); a patch that adds API
a dependent calls raises the level. At the next wgpu bump drop the key with the patches it describes.

## Pipeline descriptor observation (ADR-13206)

The dynamic device forwards successful render and compute creations to an optional observer, along with the shader and layout creations that they reference. This lets a packaging run capture a host-installed pass through the same interface as an engine pass. Retain this hook on an upgrade until the public wgpu device offers selective pipeline recording.

## Vulkan read-only depth/stencil `STORE_OP_NONE` (ADR-13716)

When a render pass attaches depth/stencil read-only (`depth_ops: None`), `wgpu-core` transitions the image to `VK_IMAGE_LAYOUT_DEPTH_STENCIL_READ_ONLY_OPTIMAL` with read-only synchronization, but `wgpu-hal`'s `AttachmentOps` has no `NONE` store flag and `conv::map_attachment_ops` maps `AttachmentOps::STORE` to `VK_ATTACHMENT_STORE_OP_STORE` (and `STORE_DISCARD` to `DONT_CARE`). Under Vulkan, both store ops perform a `VK_ACCESS_2_DEPTH_STENCIL_ATTACHMENT_WRITE_BIT` access at `VK_PIPELINE_STAGE_2_LATE_FRAGMENT_TESTS_BIT` during `vkCmdEndRenderPass`, causing VVL `SYNC-HAZARD-WRITE-AFTER-WRITE` on every read-only depth pass (`forward blended`, OIT, decals, refraction) across lavapipe, NVIDIA, and RADV. `src/vulkan/regia_read_only_depth_store.rs` (original Regia code) checks whether `VK_ATTACHMENT_STORE_OP_NONE` is valid (effective Vulkan API version >= 1.3, or `VK_KHR_load_store_op_none`, `VK_EXT_load_store_op_none`, `VK_KHR_dynamic_rendering`, or `VK_QCOM_render_pass_store_ops` enabled on Vulkan < 1.3; `adapter.rs` requests the first available extension on `< 1.3` and re-checks `enabled_extensions` in `device_from_raw`). When supported and the depth/stencil layout is `DEPTH_STENCIL_READ_ONLY_OPTIMAL`, `DeviceShared::make_render_pass` (`src/vulkan/device.rs`) sets `store_op` and `stencil_store_op` to `VK_ATTACHMENT_STORE_OP_NONE`. Portable tests: `cargo test -p regia_core --test vulkan_read_only_depth_store`. Re-evaluate at the coupled wgpu bump if upstream adds `AttachmentOps::STORE_NONE` or uses `VK_ATTACHMENT_STORE_OP_NONE` for read-only depth attachments.

## Vulkan present id and present wait (ADR-14604)

Upstream wgpu-hal exposes `VK_GOOGLE_display_timing` for present times but neither `VK_KHR_present_id` nor `VK_KHR_present_wait`, the only present-time interface desktop NVIDIA and Mesa drivers offer. `src/vulkan/regia_present_wait.rs` (original Regia code) holds a process-wide request, `vulkan::set_present_wait_wanted`, that `regia_render` turns on before it opens a windowed device. With it on, `Adapter::open_with_callback` (`src/vulkan/adapter.rs`) enables both extensions and chains `VkPhysicalDevicePresentIdFeaturesKHR` and `VkPhysicalDevicePresentWaitFeaturesKHR` when the device enables `VK_KHR_swapchain`, the adapter lists both extensions and `vkGetPhysicalDeviceFeatures2` reports both features. The native swapchain (`src/vulkan/swapchain/native.rs`) loads `vkWaitForPresentKHR` on such a device, chains a `VkPresentIdKHR` to a present the host tagged with `vulkan::Surface::regia_set_next_present_id`, and `vulkan::Surface::regia_wait_for_present` calls `vkWaitForPresentKHR` under the surface's swapchain lock, which acquire and present also take (the specification makes the swapchain externally synchronized for the call). `vulkan::Surface::regia_present_wait_enabled` tells the host whether a surface can be timed this way. The API level is 3. Portable tests: `cargo test -p regia_core --test vulkan_present_wait`. At the next wgpu bump: drop the patch if upstream wgpu exposes present id and present wait (or the newer `VK_EXT_present_timing`), otherwise re-apply it.

## Mesa buffer size cap on FreeBSD (ADR-16069)

Upstream caps `max_buffer_size` at `i32::MAX` on Linux and Android for every vendor but NVIDIA, because of Mesa. FreeBSD runs the same Mesa drivers, so `src/vulkan/adapter.rs` applies the cap to `target_os = "freebsd"` too. No other target changes. At the next wgpu bump: drop the patch if upstream covers FreeBSD, otherwise re-apply it.

## Shutdown-stage timing and the opt-in GPU leak (ADR-16433)

`src/regia_exit.rs` (original Regia code) wraps every `DynDevice` destroy, `DynQueue::wait_for_idle`,
`DynSurface::unconfigure` and `DynSurface::discard_texture`. Each call adds its driver time to one of
four stages (`surface`, `pipelines`, `buffers/textures`, `device/queue`). When
`regia_exit::set_skip_gpu_teardown(true)` is set, those calls `mem::forget` the native object and do
not enter the driver. The engine forgets the whole device afterwards, because the device's allocator
would otherwise free memory blocks that still back the leaked objects. The default is off: destroys
run as upstream wrote them. A browser build counts the calls without timing them, because
`std::time::Instant::now` traps there. Portable tests: `cargo test --manifest-path vendor/wgpu-hal/Cargo.toml --lib regia_exit`.
Re-evaluate at the coupled wgpu bump; upstream has no equivalent skip, so re-apply the wrappers.

## Linux Vulkan acquire poll (ADR-15942)

API level 4 adds `vulkan::Surface::regia_poll_next_acquire` on Linux. The configured native
swapchain consumes the request once. It uses zero nanoseconds for both the previous submission's
fence and `vkAcquireNextImageKHR`. A busy image may return `VK_NOT_READY` for a zero timeout.
The HAL reports a timeout and keeps the acquire semaphore index for the next attempt. Revisit
this patch when wgpu exposes a per-call timeout on its safe surface API.

## Queue submission observer (spec 140 § 4 rule 1)

iOS ends an app that submits GPU work in the background, so the engine counts submits made while it is suspended. The renderer's own queue wrapper cannot see a bake or a readback that submits on the `wgpu::Queue` directly. `src/submit_observer.rs` (original Regia code) holds one process-wide `fn()`, and the blanket `DynQueue::submit` in `src/dynamic/queue.rs`, which wgpu-core calls for every submission of every native backend, calls it first. `regia_render` installs the counter when it creates an instance. The API level is 5. Test: `cargo test -p regia_render --test kib_ios_lifecycle_platform_submits`. At the next wgpu bump: re-apply it unless wgpu offers a submission callback.
