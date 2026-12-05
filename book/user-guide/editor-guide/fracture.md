# Fracture

Panel id: `fracture`.

The **Fracture** tab breaks a box or a project mesh into chunks for destruction: pick the
source, set the fracture and cook settings, preview the chunks (exploded in the viewport if you
like), then save a `.fracture.ron` plus a `.destructible.ron`, or write the settings into the
mesh's `.meta` so the cook fractures it. Depth: [Fracture (agents)](../../agents/fracture.md).

| Action | Control | Agent method |
|---|---|---|
| Read the panel | the tab | `editor.fracture_panel_get` |
| Source | **Box** or **Project mesh** | `editor.fracture_panel_set` |
| Settings | The fields (chunk count, seed, half extents, ...) | `editor.fracture_panel_set` |
| Preview the chunks | **Preview** | `editor.fracture_panel_run`; `editor.fracture_preview` fractures without the panel |
| Show in the viewport, explode | **Show in the viewport**, the **Explode** slider | `editor.fracture_panel_set` |
| Save | **Save** | `editor.fracture_panel_save` |
| Cook it from the mesh | **Apply to .meta** | `editor.fracture_panel_apply_meta` |

The tab has no keyboard shortcuts; every control takes focus with Tab. The three **Half
extents** fields share one label; see [Editor accessibility](accessibility.md).

More fracture tools (support picking, a test break in the editor, the bond view, placing in the
level) are on work branch `v06-fracture-tool`;
this page gains them at the v0.6 integration.

## Draw pieces from your own simulation

Add `DestructionDrawPlugin` and register the cooked `DestructionMeshSet` by asset name in
`DestructionMeshes`. Spawn one entity per piece with a `Transform` and a
`HostChunk { asset, chunk, lod, broken_at }`. Order an `Update` pose writer before
`DestructionDrawSet` so particles spawn at this frame's socket pose. The LOD clamps to the
last available level. Set `broken_at` from `Time::elapsed()` when the piece breaks.
Changing the transform moves the existing draws. Removing the component retires them.

The transform places **asset-space** vertices. If your simulation gives you the world pose
of the chunk's centroid, put that pose on a parent, then give the host chunk a local
translation equal to minus the cooked centroid. A socket authored in asset space can then
use its authored coordinates directly on a child of the host chunk.

<!-- ignore-reason: system-body fragment; `commands`, `time`, the pose and the centroid come from the caller's system -->
```rust,ignore
let body = commands.spawn(simulated_centroid_pose).id();
let piece = commands.spawn((
    ChildOf(body),
    Transform::from_translation(-cooked_centroid),
    HostChunk { asset: "ceramic".into(), chunk: index, lod: 0, broken_at: time.elapsed() },
)).id();
commands.spawn((
    ChildOf(piece),
    socket_local_transform,
    HostChunkSocket { system: "sparks".into(), lifetime_secs: 1.5, seed },
));
```

Set `HostChunkHeat.0[asset]` using the map's `insert` method with a
`BreakHeat { heat_emissive, heat_seconds }` row. The original cut material stays shared.
Each cut gets a display-linear RGB addition that decreases linearly to zero on the gameplay
clock. Outer surfaces keep their original material. A missing row leaves the cut unheated.

Add `DestructionFxPlugin` with your existing effect table. Write a `HostBreakMoment`
message for each bond break, or call `DestructionFxPlayer::plan_host` to consume plans
yourself. To attach an effect, give a direct child of the host chunk a transform and
`HostChunkSocket { system, lifetime_secs, seed }`. Enable `destruction-fx` for playback.
For visible particles, register the named systems in the world's `VfxScene`, install
`VfxPlugin` to advance them and `VfxRuntimePlugin` to render them. A headless planner can
read `DestructionFxPlayer::plays` and its counters without either VFX plugin.
Socket emission follows the child's world pose, fades from
the break instant and stops on expiry or removal. Already emitted particles finish their
authored lifetimes. [Sample and agent checks](../../agents/host-chunks.md)
