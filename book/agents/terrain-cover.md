# Snow, sand and shoreline cover maps

Use `editor.terrain_cover` from the Terrain tools' **Cover maps** section. The operation
uses the selected terrain unless `entity` names one. It never changes terrain heights.

```json
{"jsonrpc":"2.0","id":1,"method":"editor.terrain_cover","params":{"op":"generate","kind":"snow","settings":{"depth_m":0.3,"slide_limit_deg":45,"sun_direction":[0.3,0.8,0.5],"wind_direction":[1,0]}}}
```

Generation returns `{job,state:"running"}`. Wait with `agent.job_status {id:job}` and
`play.wait_until`/`expect` on the job state, or call `editor.terrain_cover {op:"status"}`.
The job publishes on the editor's next job tick. `editor.cancel_job {id:job}` cancels it;
cancelled or stale-input work leaves previous maps in place. Only one cover job runs at a time.
The maximum terrain size is 4,194,304 samples. Finish an active sculpt/paint stroke first.

Snow settings (meters unless named otherwise): `depth_m` 0.3, `coverage_depth_m` 0.1,
`altitude_min_m` -100, `altitude_fade_m` 100, `sun_direction` [0.3,0.8,0.5], `sun_melt` 0.5,
`slide_limit_deg` 45, `wind_direction` [1,0], `wind_strength` 0.5, `curvature_strength` 2.
Directions are normalized; wind points toward where air travels; [0,0] means calm.
The sun direction must be nonzero. `wind_strength` and `sun_melt` are 0..1;
`curvature_strength` is nonnegative. Slopes are 0..<90 degrees.
Snow keeps to high, shaded and sheltered ground; unstable supply moves to a downhill foot.

```json
{"op":"generate","kind":"sand","settings":{"repose_angle_deg":33,"depth_m":0.2}}
```

Sand defaults: `depth_m` 0.2, `coverage_depth_m` 0.1, `repose_angle_deg` 33,
`wind_direction` [1,0], `wind_strength` 0.8, `curvature_strength` 3.
It accumulates in hollows and lee slopes, exposing rock above repose or under strong scour.
Optional `flow` (0..1), `deposition` (meters) and `loose_material` (meters) arrays are
row-major, exactly aligned to terrain samples. These are the R1 hookup; none is required.
Other tools can pass the same slices through `regia_terrain::cover::CoverInputs`.

```json
{"op":"generate","kind":"wetness","water_entity":4294967296,"settings":{"capillary_rise_m":1,"recent_swash_m":0,"shore_reach_m":20}}
```

`water_entity` must hold the body's existing `WaterShore` bake; omit it or use null for automatic discovery.
Wetness saturates below its waterline, falls over the positive capillary rise and optional
nonnegative recent-swash extension, and is limited to the field and horizontal shore reach.
Fine sand can use a 2-meter rise; coarser ground can use 0.5 meters. No swash simulation runs.
The ground look consumes wetness per texel using the frame's existing darkening and gloss.
Snow and sand coverage also tint the ground. No maps means no added ground-look shader code.
Rust render hosts pack `TerrainCoverMaps::packed(&map)` and install the image with
`TerrainSharedDraw::set_cover_maps(Some(&image))`; pass `None` to clear it. The editor
performs this upload automatically for its terrain draw. Other hosts own that upload step.

Inspect with `{op:"state"}`. Choose `map`: `snow_depth`, `snow_coverage`, `sand_depth`,
`sand_coverage` or `wetness`. `{op:"preview",map:"wetness"}` returns min/max/hash and a
nearest-sample grayscale preview (at most 128 pixels per side, `values_u16`). The UI shows
this map as a grayscale image. Coverage and wetness use 0..1; depth is meters.

```json
{"op":"export","map":"snow_depth","path":"assets/maps/snow-depth.png","white":2}
{"op":"export","map":"snow_coverage","path":"assets/maps/snow-cover.png"}
{"op":"bake","map":"snow_coverage","layer":1}
```

Export writes existing 16-bit grayscale PNG masks atomically. `white` is positive, defaults
to 1, and means meters at white for depth. Decode as `sample / 65535 * white`;
values above white clip, so choose a scale at least the reported maximum to retain depth.
Keep the scale in the tool/host settings; no new engine format is introduced. Masks are
compatible with existing procgen mask input and the rule-driven layer hookup.

Bake replaces the selected existing paint channel with 8-bit coverage, leaving other channels
as the existing paint/edit-layer rules require. Use the Paint layers section to create/fill a
channel first. Coverage and wetness can bake; depth needs an explicit conversion first.
One global undo entry restores the paint and edit-layer contributions exactly. Layer weights
persist on normal level save. `{op:"clear"}` removes session cover shading; it leaves exported
PNGs and baked weights. Session maps must be regenerated after reopening a level.
Maps are offline snapshots; regenerate them after changing terrain heights or the shoreline bake.

All refusals use `terrain_cover_invalid` with a field/state explanation and this guide hint.
This includes bad settings or directions, absent terrain/map/shore/channel, input mismatch,
resource limits, unknown operation/map, bad paths, active strokes and stale generation.
A failed background job has `state:"failed"`; a cancellation has `state:"cancelled"`.
Project path validation can also return the existing project/path refusal codes.

Verify with `cargo test -p regia_terrain --test cover_maps`, the lavapipe
`cover_wet_band` image test, and `cargo test -p regia_editor --lib terrain_cover`.
Use `editor.terrain_cover` through the editor agent extension, then `expect` the job and
preview statistics; capture the terrain viewport after the job publishes for visual review.

`{op:"configure",kind:"snow",settings:{...},map:"snow_depth",white:2}` stages panel
settings without generating. `state.panel` reports them, including file, paint channel and optional
water body. The normal UI writes the same settings. Worker transitions emit `terrain_cover`
events containing `<job> running`, `<job> done`, `<job> failed` or `<job> cancelled`, suitable
for `play.wait_until` and `play.expect` with an `events_contain` condition. If a shore bake is
replaced while wetness generates, the result is refused along with stale terrain input.

Without an explicit `water_entity`, wetness uses a shore on the terrain itself, or discovers
its associated `TerrainWater` body. If several associated baked bodies exist, the lowest
entity id wins; name a body explicitly to choose another one.

The grayscale map preview works while sculpting. Turn off the active sculpt brush to see
cover shading in the material viewport; the existing sculpt preview mesh stands in for the
shared terrain material while that brush is active.
