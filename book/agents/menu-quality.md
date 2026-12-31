# Live-menu quality and upload admission

`AutoQualityPlugin` can benchmark the actual menu scene, including its current output size,
while input and presentation continue. This policy is opt-in (ADR-11293).

Insert `regia_framework::auto_quality::menu_runtime::MenuQuality::default()` before the plugin
(or at runtime). Set `phase` to `MenuQualityPhase::Menu` while the live menu is shown,
`Match` during a live match, and `Inactive` between scenes/matches. Set `scene_ready` only when
the previous frame actually presented real scene content. During loading/suspend within a live
match, keep `phase: Match` and set `scene_ready: false`: unpresented frames do not feed the
governor or apply its pending reduction. Set
`installed_ceiling` to the highest installed content tier and `upload_budget` to the host's
limits. A player-selected preset takes precedence over automatic changes. Set phase/readiness
signals in `PreUpdate`, or before `App::update`, so the policy observes them before settings
apply and rendering. Mark an inactive/menu boundary between matches; custom frame hosts can
use `MatchGovernor::end_match` directly.

The existing GPU table supplies the starting tier. With this resource present, menu sampling
replaces the optional three-second offscreen confirmation probe. Four five-second windows
measure unclamped wall frame time, using a fresh GPU timestamp to choose the scale lever when
available. A window uses medians to resist isolated preload hitches. It honors `AutoQuality.target_fps`
(and the tier default when absent); custom hosts can use `MenuBench::with_target_fps` or
`evaluate_menu_at_fps`. At the desktop default it lowers scale toward
60 fps (40 fps fallback); below 75% it lowers the tier instead. It never raises the GPU plan.
A host already running a lower scale keeps it. Installed data caps every automatic choice.
Menu warm jobs, game-frame warm/prepare holds, and upload deferrals postpone sampling.
The installed ceiling also caps cached automatic plans before any scene is ready.

`MatchGovernor` observes ten-second match windows. A median above 50 ms queues one step down;
additional slow windows can queue more steps. The current match keeps its settings. Leaving
`Match` consumes the queued reduction before the next match. Reset/rebench does not override a
manual preset. A completed result uses the existing diagnostic probe record with
`clock: "menu_wall"`; its `frames` counts accepted menu frames and p50/p95 describe the last closed window.
GPU name, PCI identity, driver and output size invalidate automatic results and restart from
a fresh table plan, clearing the old environment's automatic scale cut. A saved result
for the same GPU/output is adopted without running the bench again.

## Agent inspection and retry

```json
{"method": "quality.get_detected", "params": {}}
```

```json
{"method": "quality.detect", "params": {}}
```

The second call is mutating and uses the existing `edit_scene` permission.

`quality.get_detected` adds:

- `menu`: null without the opt-in resource; otherwise `phase`, `scene_ready`,
  `installed_ceiling`, `benching`, `windows_done`, `pending_match_tier`, and the last
  `{tier, scale}` pick.
- `menu_upload`: null without a configured runtime renderer; otherwise `held_draws`, `meshes`,
  `materials`, `bytes`, `backed_off`, and `waiting_for_warm` for the last prepare call.

Use `quality.detect {}` to reset the GPU plan and request a fresh menu benchmark. It takes
effect on the next update and deliberately replaces a manual preset, as it did before this
extension. A dry run (`adapter`, `apply: false`) changes nothing. Existing errors remain:
`invalid_params` for malformed parameters, `not_found` without the required device/settings/
auto-quality resource. No new error codes or agent methods are added.

For a new run requested with `quality.detect`, use `quality.get_detected` after a ready menu
has presented, wait until
`menu.benching` is false and `menu.windows_done` is 4, then inspect `menu.pick`. After a slow
match, inspect `pending_match_tier` before returning to the menu and verify the settings change
only at the boundary. An adopted saved result may have `windows_done: 0` and `benching: false`;
inspect `detected.probe` and `render.get_profile` instead of waiting for new windows in that case.
Host readiness is a product signal; the agent does not invent a menu or
fake frames.

## Custom frame hosts and R66 prepare

A custom host can use `MenuBench`, `MenuSample`, `evaluate_menu` and `MatchGovernor` directly,
feeding deterministic completed-frame durations. Before preparing/drawing its borrowed
`FrameScene`, call `MenuUploadRamp::prepare(scene, last_frame_ms, queue_progress)` or configure
`FrameRenderer::configure_menu_uploads(Some(budget), last_frame_ms, menu_warm_ready)` before
`render_into`. The ECS menu policy configures `RuntimeRenderer` automatically. The common
renderer entry filters before frame setup; a future R66 ActiveFrame prepare can use the same
borrowed-scene filter (the v0.8 base has no ActiveFrame type).

The ramp admits new material/mesh keys under byte and count budgets. Bytes include RGBA slots,
compressed mip chains, surface graph textures, vertices, indices and secondary UVs. One
oversize draw may land alone; a zero byte or relevant count budget holds new draws. Already
admitted draws remain visible even during backoff. Four consecutive slow-frame backoffs are
followed by one admission frame so a persistently slow host still progresses. Budgeting is per
render call/view. Warm workers and explicit blocking scopes bypass the filter without marking
payloads resident on the live renderer.

Rebuild the complete draw list each frame; filtering is temporary. Stable nonzero keys must
identify immutable payloads for the ramp's lifetime. Zero keys are ephemeral and are charged
each call. Call `reset_menu_uploads`/`MenuUploadRamp::reset` on map replacement, cache eviction
or device loss. The renderer reseeds admission from its actual caches on each prepare, so a warm handoff
does not hide resident payloads and evicted payloads spend the budget again. A custom host can
call `MenuUploadRamp::mark_resident` after independently confirming residency. Shader hot reload
preserves configuration and resets admission. Disabling the
ramp discards admission state. The ramp limits payload admission, not allocations in other
subsystems or pipeline builds; keep the existing `FrameLoadBudget` for those.

## Deterministic checks

```sh
cargo test -p regia_framework --lib auto_quality::menu
cargo test -p regia_render --lib menu_upload
cargo test -p regia_agent_core -p regia_agent_render -p regia_agent_sim -p regia_agent_world --lib quality
cargo test -p regia_framework --test menu_cached_ceiling
```

These cover wall/GPU lever choice, installed caps, empty/invalid samples, phase/readiness,
GPU/output invalidation, persistence adoption, manual precedence, deferred match steps, shared
materials, oversize payloads, warm bypass and bounded backoff. No golden image is changed.
