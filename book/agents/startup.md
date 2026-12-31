# Start-up report (agents)

One method reports what this launch decided while it started. ADR-16006 holds the design. `AgentPlugin` installs it
in every app that has the agent (`regia_agent::install_builtin_extensions`).

| Method | Permission | Params | Result |
|---|---|---|---|
| `startup.report` | read | none | `{ ladder, start, rung, attempts: [{ rung, error }], record, backend_choice, picked_failure: { backend, error, offer }, open_files: { outcome, soft }, update_checks_disabled }` |

## The graphics start-up ladder

When the window's GPU adapter or device cannot be created, start-up does not end. It tries the next rung:

| Rung | What it asks for |
|---|---|
| `preferred` | The platform's backends and the default adapter pick (Vulkan first where Vulkan and DX12 are both open). |
| `other_native` | The other native backend: DX12 on Windows. Other platforms have one native backend and skip this rung. |
| `reduced` | The preferred backends with the `Mobile` minimum-spec limits and optional features. A buggy driver path is less likely to be hit there. |
| `software` | The software fallback adapter (lavapipe, WARP). |

The rung that worked is written to `gpu-startup-rung` in the settings folder (a game's `user://`, the editor's user
config folder) together with the engine version. The next launch starts on that rung, so a broken driver costs one
failed attempt, not one per launch. A record written by another engine version is ignored. The editor's safe mode
starts on `reduced` at the highest, and `--normal-mode` removes the record. When every rung fails, the record is
removed and the launch is refused with `no_usable_gpu` (below).

A device lost while the game runs is not a ladder step. It follows the GPU device-loss path.

| Environment variable | Effect |
|---|---|
| `REGIA_GPU_LADDER_FAIL=<rung>[,<rung>...]` | The named rungs fail at once without touching the GPU. Use it to test the ladder, or to force a lower rung. |
| `REGIA_GPU_LADDER_RESET=1` | Ignore the record for this launch and start on `preferred`. |

## A backend the user picked

The ladder steps down only from `BackendChoice::Auto`. The user's pick always wins (ADR-16870): when a
`BackendChoice::UserPicked` backend fails to start, Regia does not switch on its own. It names the failed backend and
offers the next safer choice, and the host or the user decides.

| Choice | What starts | When it fails |
|---|---|---|
| `Auto` (the default) | The ladder above. | The next rung. |
| `UserPicked(backend)` | That backend only, once. The recorded rung is neither followed nor changed. | An error with the backend, its failure and an offer: DX12 after Vulkan on Windows, otherwise `Auto`. |

A windowed game passes its player's setting as a resource before the first window opens. Pass `UserPicked` only for a
backend the player chose, never for a default of the game's own:

<!-- ignore-reason: fragment of a game's setup: `app` and `settings` come from the game -->
```rust,ignore
use regia_render::startup_ladder::{BackendChoice, BackendPickFallback};

let choice = BackendChoice::parse(&settings.graphics_backend).unwrap_or_default(); // auto, vulkan, dx12, metal
app.insert_resource(choice);
// Optional: decide in the game what a failed pick starts instead. Return `None` to refuse the launch.
app.insert_resource(BackendPickFallback::new(|failure| Some(failure.offer)));
```

Without a `BackendPickFallback`, a failed pick refuses the launch with `picked_backend_failed` (below) and exit
status 3. With one, the game starts on the answer, and an agent sees the failure in two places: `picked_failure` in
`startup.report`, and one `graphics_backend_failed` record in `events.read` ([Logs and events](events.md)).
`StartupLadder::climb_or_ask` gives hosts that create their own device the same rule.

The editor's setting is the preference `graphics.backend` (`auto`, `vulkan`, `dx12`, `metal`; Preferences, Viewport,
Graphics backend), read when the window opens. A value the user set is a pick; the default is `Auto`.
`regia-editor --graphics-backend <name>` wins over the preference for one launch, so `--graphics-backend auto` starts
the editor again after a pick that fails. Safe mode keeps the pick and lowers only the limits. A headless editor or
game has no window device and ignores the choice.

## The device-lost hook belongs to Regia

Regia owns the device and its device-lost hook: a host or sibling app never calls
`wgpu::Device::set_device_lost_callback` on a Regia device. It registers through `gpu_health::on_device_lost`. wgpu
keeps one callback per device, so setting another one silently turns off Regia's own device-loss handling.

## `startup.report`

| Field | Meaning |
|---|---|
| `ladder` | `false` in a process that has not created a window device (headless hosts never do). In that case `start`, `rung` and `record` are `null` and `attempts` is empty. |
| `start` | The rung the ladder started on: `preferred`, or the recorded rung. |
| `rung` | The rung that worked, or `null` when none did. |
| `attempts` | Every rung tried, in order. `error` is the rung's failure as one line, or `null` for the rung that worked. |
| `record` | The path of the rung record file, or `null` when the host has no settings folder. |
| `backend_choice` | The choice the last climb ran for: `auto`, or the picked backend (`vulkan`, `dx12`, `metal`). `null` without a ladder. |
| `picked_failure` | The last picked backend that did not start in this process: `{ backend, error, offer }`. `offer` is the next safer choice, a backend or `auto`. `null` when no pick failed. |
| `open_files.outcome` | `raised`, `already_enough`, `failed`, `unsupported` (Windows, Android, iOS, the web) or `not_run`. |
| `open_files.soft` | The soft open-files limit after start-up, or `null` where there is none. |
| `update_checks_disabled` | `true` when `--no-update-check` or `REGIA_NO_UPDATE_CHECK=1` turned off every network update check for this run. |

```json
{"method": "startup.report", "params": {}}
{"result": {"ladder": true, "start": "preferred", "rung": "reduced", "attempts": [{"rung": "preferred", "error": "failure injected by REGIA_GPU_LADDER_FAIL"}, {"rung": "reduced", "error": null}], "record": "/home/me/.local/share/MyGame/gpu-startup-rung", "backend_choice": "auto", "picked_failure": null, "open_files": {"outcome": "raised", "soft": 8192}, "update_checks_disabled": false}}
```

## The open-files limit

At start, Linux, macOS and FreeBSD raise the soft open-files limit toward `min(hard limit, 8192)` (macOS caps it at
10240). Other platforms do nothing. When the soft limit is still below 256 after the raise, the launch is refused
with `too_few_file_handles`.

## Launch refusals

A launch that cannot start says why in one line on stderr and in the log, as an `ERROR` event with target
`regia_platform::launch` and a `code` field. The process then exits with status 3. It does not panic and does not
leave a blank window behind.

| Code | Why |
|---|---|
| `instance_locked` | Another instance holds the single-instance lock. Hosts that use `regia_platform::single_instance` turn its error into this refusal. |
| `no_usable_gpu` | Every rung of the graphics start-up ladder failed. The message names each rung's error. |
| `picked_backend_failed` | The graphics backend the user picked did not start. The message names the backend, its error and the next safer choice. |
| `too_few_file_handles` | The soft open-files limit stays below 256 even after the raise. |
| `safe_mode` | A safe-mode decision stopped the launch. |

## `--no-update-check`

`regia-editor --no-update-check`, `regia --no-update-check <command>` and a game started with `--no-update-check`
(or with `REGIA_NO_UPDATE_CHECK=1`) make no network update check in that run. `regia_update::Updates::start_check`
returns `false`, so the check on start does not run and `update.check` answers `started: false`.

## Errors

`startup.report` takes no parameter. Any parameter gets `F0002`, with `data.reason` set to `unknown_field` for a
named parameter or `invalid_value` for a value that is not an object.

See also [Self-update (agents)](update.md).
