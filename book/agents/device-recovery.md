# Recovering from a lost GPU device

A driver reset, a TDR, an unplugged eGPU or a laptop suspend can lose the GPU device. By default
the engine ends the app with exit code 3 and a crash report (`gpu_health`, ADR-171). A game can
opt in to recreating the device and its window surfaces instead (partner request R72, ADR-11031).

```rust,wrap
# use regia::prelude::*;
# let mut app = App::new();
app.insert_resource(regia_render::DeviceRecovery { max_attempts: 1 });

fn on_device(mut events: MessageReader<regia_render::DeviceEvent>) {
    for e in events.read() {
        match e {
            regia_render::DeviceEvent::Lost { reason, .. } => warn!("GPU device lost: {reason}"),
            regia_render::DeviceEvent::Recovered { needs_reload, .. } => {
                // Rebuild the game's own GPU objects; reload `needs_reload` assets.
            }
            // After max_attempts the app ends with the device-lost exit, as before.
            regia_render::DeviceEvent::Failed { .. } => {}
        }
    }
}
```

## What a recovery does

1. `DeviceEvent::Lost { reason, message, attempt }`.
2. The dead device's error and loss callbacks become no-ops; the renderer drops what holds its
   objects: the window surfaces and swapchains (destroyed, so each window takes a new swapchain),
   frame generation's images and passes, the runtime frame renderer, the pipeline warm queue
   (replaced), the parked warm renderers (every host `GameFrameWarm` setting is kept), the boot
   splash, the upload queue, the counted-asset uploaders and the screenshot buffers. A scene
   prepare that had already presented settles its background tier: `render.scene_ready` reports
   `future_variants: "failed"` for a tier that was still `waiting` or `queued` (those variants
   build on first use). The loss flag clears.
3. The `DeviceRecoveryHooks` run in registration order. The engine's VFX runtime
   (`regia_vfx.runtime`) and water (`regia_terrain.water`) drop their GPU state there and build it
   again on the new device, and so does the runtime UI overlay (`regia_ui.overlay`, below). A
   plugin adds its own with
   `regia_render::add_device_recovery_hook(app, "name", |world| { world.remove_resource::<MyGpu>(); })`.
4. A new device and the window surfaces are created as at start-up (a windowless app gets a
   headless device); the pipeline warm starts again.
5. `DeviceEvent::Recovered { attempt, device_id, reset, needs_reload }`, or
   `DeviceEvent::Failed { reason }` and the exit when no device could be made
   (`device_create_failed: ...`). A loss after the last attempt sends
   `Failed { reason: "attempts_exhausted" }` and exits.

What uploads again by itself: meshes and materials whose CPU data is in the world
(`MeshRenderer`'s `Arc<CpuMesh>`/`Arc<CpuMaterial>`, `SharedImage` with its bytes or a reload
source). What does not: counted assets whose CPU copy the asset server dropped
(`needs_reload: ["counted_assets"]`: reload them with `AssetServer::reload_id`), GPU objects the
game made, settings the host applied to the old `RuntimeRenderer` (apply them again on
`Recovered`), and state a plugin installed into the old renderer once without a hook.

The engine's own once-installed renderer state has hooks (ADR-11089), listed in `reset`:

| Hook | What comes back on the new renderer |
|---|---|
| `regia_render.local_captures` | every `LocalCapture` entity is placed again (a baked `.fcap` is used again; others render their faces again) |
| `regia_render.lightmap_receivers` | the lightmap receivers' baked clusters (visibility buffer) are inserted again |
| `regia_framework.baked_gi_level` | the open level's baked-GI volume, its split parts and its setting overrides, from the loaded volume (no file read) |
| `regia_framework.lightmap_level` | the level's lightmap warm request (the lightmap itself is handed over every frame) |
| `regia_framework.meshlet_bridge` | every cooked meshlet payload is inserted again, from the loaded payloads |

Streamed levels' baked-GI layers need no hook: they are handed over whenever the renderer's list
differs. A host or plugin drives one hook by name with
`DeviceRecoveryHooks::hook(name)` (tests use it to check a plugin's reset without losing a device).

## Plugins that cannot follow a new device yet

A plugin whose GPU objects cannot be rebuilt declares it with
`regia_render::block_device_recovery(app, name)` or, when the objects exist only after its first
draw, `block_device_recovery_when(app, name, |world| ...)`. While one blocks, a loss is not
recovered: `DeviceEvent::Failed { reason: "not_recoverable: <names>" }` and the usual exit (never a
new device meeting the old one's objects, which wgpu reports as a fatal validation error).

## The runtime UI (ADR-11054)

The UI overlay follows a new device. While `DeviceRecovery::max_attempts > 0` (read when the app
starts, and again whenever the resource changes), its renderer keeps a CPU copy of every image it
uploads (static images: their bytes; dynamic ones such as video frames and fog: the last picture,
shared, not copied). Its recovery hook drops every GPU object (pipelines, glyph-atlas textures,
image textures, group layers, the backdrop blur, the window's and every world-panel or camera
target's buffers) and queues the kept images and the glyph pages (whose pixels stay on the CPU)
to upload again; the next draw builds the rest on the new device. World-panel and camera-target
passes register again on the new frame renderer.

Not restored: image views the game registered (`UiRenderer::add_image_view`, a render-to-texture
camera's view): register them again on `Recovered`. An image uploaded while keeping was off (the
game set `DeviceRecovery` after the UI had drawn, for example with `render.set_device_recovery`)
has no copy: `regia_ui.overlay` then blocks the recovery (`blocking` lists it) until the image's
owner queues it again. A host that drives its own `UiRenderer` calls
`set_keep_images_for_recovery(true)` and `reset_gpu_for_device_recovery()` (it returns a
`UiGpuReset`: images restored, views dropped, images lost, atlas pages).

## `render.device_recovery` / `render.set_device_recovery`

`render.device_recovery {}` → `{ max_attempts, attempts, recovered, failed, device_lost,
device_id, last_reason, last_failure, last_device_ids, last_reset, last_needs_reload, hooks,
blockers, blocking, ui_overlay }` (read). `ui_overlay` is `{ keeps_images, unrestorable_images,
device_resets }` for an app with `regia_ui` (null otherwise): whether the overlay keeps image
copies, how many uploaded images have none (non-zero means `regia_ui.overlay` blocks), and how
many device resets it has done. `render.set_device_recovery { max_attempts }` (0 to 16; edit-scene permission) sets it
from the next loss, not persisted; error `device_recovery_bad_param`.

```json
{"jsonrpc":"2.0","id":1,"method":"render.set_device_recovery","params":{"max_attempts":1}}
```

Force a loss for a test with `render.fault_inject` (builds with the `test-hooks` feature) or
`wgpu::Device::destroy` from host code.

## Verify

`cargo test -p regia --test device_recovery` destroys a headless device under a running
`DefaultPlugins` app with `max_attempts: 1`: `Lost` then `Recovered` with a new device identity,
frames keep running, the warm restarted, every registered hook ran; a second loss sends
`Failed { reason: "attempts_exhausted" }` and the app exits with code 3 and one crash bundle. On a
card it goes through the card's driver: Vulkan on the test machine's RTX 5080, DX12 on the Windows
a test machine (`REGIA_GPU_INDEX` set to the DX12 adapter: `regia gpus` lists them, DX12 after
Vulkan), Metal on the Mac. Its `ui` child shows a panel and a picture with `regia_ui` before the
loss and reads both back from the new device after it.

A windowed run with a real swapchain: `hello_window --device-loss-probe N` sets
`max_attempts: 1`, destroys the device at frame N and logs one verdict line 120 frames after the
recovery, `device_loss_probe: PASS ...` (the app exits 0) or `device_loss_probe: FAIL ...` (exit
code 1, or the device-lost exit when the recovery failed). PASS needs one recovery, no failure, a
primary-window present on the new device, a live surface and no lost-surface streak; the line also
lists the device identities, the hooks that ran and the surface create/drop counts. On Android
the launch intent carries the frame instead:
`adb shell am start -n <package>/<activity> --es regia_device_loss_probe 300`, then read the
verdict with `adb logcat`.

<!-- example-calls (ADR-12468) -->
## Example calls

One minimal call per method on this page that is not already shown in a fence above:

```json
render.device_recovery
```
