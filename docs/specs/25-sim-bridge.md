# Spec 25 — External-simulation bridge

A general engine feature, the **sim bridge**, for any game whose authority lives outside Regia Engine's
ECS: the simulation owns its state, its clock and its netcode, and Regia Engine is the presentation shell
(render, input, audio, UI, cameras, VFX). Sections are numbered as the code cites them.

## 3. General feature: `regia_framework::sim_bridge`

```rust
pub trait ExternalSim: Send + 'static {
    type Snapshot: SimSnapshot;          // render-ready entity set for one frame
    type Event: Send + Sync + 'static;   // audio/VFX/UI events since last drain (sent as ECS messages)
    fn submit_input(&mut self, input: &BridgeInput);                 // axes + queued edges + commands
    fn read_snapshot(&mut self, frame_time: Duration, out: &mut Self::Snapshot) -> SnapshotTick;
    fn drain_events(&mut self, out: &mut Vec<Self::Event>);
}
pub trait SimSnapshot: Default + Send + Sync + 'static {   // stored in a resource
    fn for_each_entity(&self, f: impl FnMut(SimEntityView<'_>));     // id (stable u32/u64), kind key, team, pose, extra
}
```

`SimBridgePlugin<S>`:
- `PreUpdate`: collect input from the action map → `submit_input` (never blocks; the sim samples on its
  own clock). `read_snapshot` with the frame time (the sim interpolates — the shell displays).
- **Entity reconciliation:** `SimEntityMap` (sim id ↔ `Entity`). New ids spawn the prefab registered for
  their kind key in a `KindRegistry` asset (`config/kinds.ron`: kind key → prefab, e.g.
  `"tank"` → `prefabs/units/tank.prefab.ron`); vanished ids despawn (optionally via a "death" prefab
  swap driven by events); poses write `Transform` directly (no Regia Engine-side interpolation unless
  configured). Per-kind `PresentationScript`s read the extra fields (damage zones, lean, turret yaw,
  team colour) to drive materials, sockets, animation parameters and audio parameters.
- **Events:** each drained event is sent as `SimEvent<S::Event>`; a data-driven `EventRouter` asset maps
  event kinds to VFX emitters, sound cues, decals, camera shakes, UI toasts and announcer lines, so most
  reactions need no code. *As built (ADR-7210): the bridge applies all six; effects and decals go where
  `ExternalSim::event_place` says (a position or a sim entity), variations follow a seed derived from the
  event stream, and every outcome is counted in `RoutedReactionStats`. As built (ADR-7490): a sound cue of
  a placed event plays spatially at that position (a default emitter, the seeded variation kept; an
  out-of-range position counts as `sounds_refused`), an unplaced one still plays flat. As built
  (ADR-7549): `SoundCue` takes an optional `max_distance` (meters; RON may leave it out) that replaces the
  default emitter's 50 m range, for battlefield-scale events heard from far away; without it the default
  range applies, and a value that is not finite and positive falls back to it.*
- **No feedback path:** nothing in the bridge writes to the sim except `submit_input`. Presentation is
  allowed to be nondeterministic.
- **Legged units (ADR-8474):** the sim owns the body and gameplay footsteps; `step_gait_driven` places presentation feet from the sim body each frame.
- **Coordinates:** the `ExternalSim` implementation converts the sim's axes and units to Regia Engine's
  (`02-architecture.md` § 3) in one place, covered by a test; nothing downstream converts again. For
  a partner game this is **not** the identity (ADR-8012):
  its sim world is left-handed (+X east, +Y up, +Z north), so its shell reflects X at the boundary,
  `render = (−x, y, z)` for positions, offsets and velocities, rotations by quaternion conjugation
  `(w, x, y, z) → (w, x, −y, −z)` (a proper rotation, never a negative scale) and yaw `θ → −θ`; the reflection
  is its own inverse for picking rays. Its glTF meshes (meters, +Y up, forward −Z) are
  already right-handed and are not mirrored; only placement goes through the conversion. Do not assume the
  sim's zero-yaw heading either (a sim may use +Z as its forward), so a
  test pins it with a known pose.
  *Built (ADR-8456): `SimBridgeSettings::handedness` = `SimHandedness::LeftHandedReflectX` applies exactly this
  reflection once in the bridge (snapshot poses of both published frames and `EventPlace::At`; the sim does not convert
  again), and `SimHandedness::RightHanded`, the default, converts nothing. `regia_framework::sim_coords` carries the
  helpers and the winding flip (`mirror_mesh_winding`, `SimHandedness::mirror_mesh`) for meshes a sim authors in its own
  frame; placed meshes stay unmirrored as above. A per-kind blend policy (`KindEntry::blend`: lerp, snap, hold), a
  teleport distance and the presentation delay pose entities between the two published frames (`sim_blend`).*
- **Hot reload (ADR-015, option b):** the sim does not live in the reloaded game library. Its crate is
  built as its own dylib that links `regia_dylib`, loaded once. The handle sits in an engine-owned
  resource that hot-reload teardown never touches, and the game library holds only presentation.
  Editing the sim needs an editor restart, like engine code. A thread the *game* itself spawns still
  stops and joins in `on_unload` and restarts from the restored snapshot in `on_load` (`specs/20` § 4).
- *As built (ADR-8083): `regia_framework::sim_host::ThreadedSimHost` runs a `FixedStepSim` on its own thread at a fixed
  tick (or on granted ticks) and publishes the last two frames as one consistent pair (`prev`, `curr`, both ticks, both
  times, a sequence); it implements `ExternalSim`, so a game hands it to `SimBridgePlugin`. Agents read and drive it with
  `sim.host_status`, `sim.host_hold` and `sim.host_step`.*
- Frame-rate independence test helper: run the shell at 30 fps and uncapped; assert the sim-side input
  and network counters match within 2% (rule A1) — exposed as an agent-protocol check.
- Regia Engine CI uses `samples/sim_bridge` with a small deterministic mock sim (hover discs on a heightfield)
  so the feature is tested without any game repository.

## Built support the bridge uses

| # | Item | Contents | Status |
|---|---|---|---|
| 10 | Deterministic sim kit | `regia_detsim` (`math` on `libm =0.2.16`, tick constants, desync hash, deterministic ids and broadphase, hover step); `cargo xtask det-scan` | built (`crates/regia_detsim/src/lib.rs`, `xtask/src/det_scan.rs`; ADR-8012 A-4, A-5, ADR-8013) |
| 11 | World geometry for the sim | `regia_world_geom` (GPU-free, ECS-free query an external sim links; shape in spec 121) | built (`crates/regia_world_geom/src/lib.rs`; ADR-8012 A-5, ADR-8050) |
