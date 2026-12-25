# Upload accounting and material preparation (agents)

A renderer uploads three kinds of things the first time it meets them: a mesh's geometry, a
material's textures and bind groups, and the texture mips the streaming pass brings in later. Each
`FrameRenderer` keeps cumulative counters of those uploads, and a host can move a material's upload
from the first frame that draws it to a load step of its own (ADR-16490).

## Methods

| Method | Params | Result |
|---|---|---|
| `render.upload_stats` | `{}` | `{ mesh_uploads, mesh_bytes, mesh_upload_cpu_ms, material_uploads, material_bytes, material_upload_cpu_ms, texture_bytes, texture_upload_cpu_ms }` |

The counters start at zero when the renderer is created and only grow. Read them before and after
a step and subtract to see what the step uploaded. Reading them is a copy of eight numbers: it never
waits on the GPU and does not change the order of any upload. A shader reload keeps the same totals.
An app without a `RuntimeRenderer` gets error `F0003`.

```json
{"jsonrpc":"2.0","id":1,"method":"render.upload_stats","params":{}}
```

```json
{"mesh_uploads":12,"mesh_bytes":4718592,"mesh_upload_cpu_ms":3.1,"material_uploads":4,"material_bytes":5591040,"material_upload_cpu_ms":9.8,"texture_bytes":5591040,"texture_upload_cpu_ms":7.2}
```

## What each counter covers

- **`mesh_*`**: geometry uploads. One mesh's vertex and index buffers count as one upload, and so
  do its lightmap UV stream and each LOD index buffer of a cooked mesh.
- **`material_*`**: first-use material builds. The bytes are everything the build wrote: its
  textures (every CPU mip, or the streamed start mips when a texture streaming policy is on), its
  uniform block and its stream bookkeeping. The CPU time covers building the textures, samplers,
  bind groups and the texture stream.
- **`texture_*`**: texture bytes and CPU time inside material builds plus the per-frame streaming
  pass that uploads finer mips later.

The scopes overlap on purpose: a material's texture bytes are in both `material_bytes` and
`texture_bytes`, so `material_bytes - texture_bytes` (over the same interval, with no streaming
pass in it) is the non-texture part of the builds. The times are CPU time spent encoding uploads on
the calling thread. The GPU copy time is not counted; read it from the GPU pass timings
(`play.hitch_report`).

Not counted: per-frame uniforms and instance data, rewrites of an existing material's parameters,
dynamic and video textures, the renderer's own start-up tables, and `regia_render::UploadQueue`,
which keeps its own `UploadStats`. The renderer runs no upload worker of its own: every counted
upload runs on the thread that calls into the renderer.

## Preparing materials before the first draw

`SceneReadiness::prepare` compiles the pipelines a scene needs, but the first frame that draws a
new material still builds the material's textures, bind groups and texture stream. A host that
knows its materials at load time moves that work into the load step:

<!-- ignore-reason: needs a RenderDevice and a renderer from a running host -->
```rust,ignore
use std::sync::Arc;
use regia_render::{CpuMaterial, FrameRenderer, RenderDevice};

fn load_step(renderer: &mut FrameRenderer, device: &RenderDevice, materials: &[Arc<CpuMaterial>]) {
    let before = renderer.upload_stats();
    renderer.prepare_materials(device, materials).expect("prepare");
    let uploaded = renderer.upload_stats().since(&before);
    println!("{} materials, {} bytes", uploaded.material_uploads, uploaded.material_bytes);
}
```

`prepare_materials` builds each material under the same key a draw uses and pins it, so the cache
does not evict it before it is drawn; `unpin_keys` releases the pins. Publish the texture streaming
policy first (`publish_texture_streaming_policy`): without one, the build uploads every mip whole,
as a draw with streaming off would. It also warms the material's pipeline variants. It does not
advance the frame.

To check it from the agent side, read `render.upload_stats` before the first frame that draws the
prepared materials and after it: `material_uploads` and `material_bytes` do not move.

Related: [Texture streaming before the first draw (agents)](texture-streaming-policy.md),
[Memory per subsystem (agents)](memory.md).
