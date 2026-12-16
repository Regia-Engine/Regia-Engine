# Profiling a launched or remote game

Regia profiles separate-process launches, attached Android devices, and private-LAN game instances
through one shared **Sessions** model (`regia_editor::remote_sessions`, ADR-14889) paired with the
external **Tracy Profiler GUI** (`v0.14.1`, matching the workspace's `tracy-client-sys 0.30.0`,
`tracy-client 0.19.0`, and `tracing-tracy 0.12.0` protocol).

- The editor's **Profiler** panel polls the chosen instance over the agent protocol (`profiler.frame`,
  `profiler.timeline`, `profiler.counters`, `memory.report`), surfacing cross-thread play attribution
  (`pie_frame` / `audio_callback` / asset loader / render thread) and audio mix time (`mix_load`).
- **Open in Tracy** spawns the user-configured Tracy Profiler GUI executable aimed at a
  Tracy-enabled instance's host and port. Both tools can observe the same instance simultaneously.
- Shipping builds without the agent server remain invisible by design.

## Installing and configuring Tracy (`v0.14.1`)

Download or build **Tracy Profiler GUI `v0.14.1`** (BSD-3-Clause, external tool; never linked into
engine binaries) so its wire protocol matches `tracy-client-sys 0.30.0`. Configure its executable path
in Editor Preferences under **Profiling → Tracy profiler executable** (`profiling.tracy_path`).
Because this preference names a program the editor spawns, `editor.prefs_set` refuses agent writes
(`OWNER_ONLY_PREFS`); set it in the editor UI or user preferences file.

Launching with `profiling: "tracy"` builds the game with `--features tracy` (dev build), enables the
agent server, and assigns each instance on the same host a distinct `TRACY_PORT` (starting at `8086`).
Instances built without the `tracy` feature report `tracy: false` and refuse **Open in Tracy** with:
`build without Tracy; relaunch with Profiling: Tracy`.

## Sessions, discovery, and selection

- **Groups**: sessions appear in four buckets: `this_editor` (launches owned by this editor),
  `my_other_launches` (same OS user on another host), `other_users`, and `standalone` (independent
  processes and manual `host:port` entries).
- **Lifecycle**: up to 64 instances are tracked. An instance that stops answering for 5 s becomes
  `lost` and is removed after 60 s. A restarted launched process reports a new `instance_id` with
  its `REGIA_SESSION_ID` and rejoins its session.
- **Opt-in LAN discovery**: off by default (`profiling.lan_discovery = false`). When enabled, the
  editor sends at most one UDP discovery ping every 2 s on private LAN / loopback addresses only
  (public IP addresses are always refused).
- **Selection and tool pins**: selecting instances drives the Profiler source picker, merged Output
  Log lines (tagged `[instance]` and ordered by each instance's uptime, never cross-host wall clock),
  Console command fan-out (separate answer per instance), and Tests targeting. Any tool (`profiler`,
  `log`, `console`, `tests`) can be pinned to keep its targets when selection changes.
- **Shared device claims**: advisory team coordination (`editor.device_claim`). Launching onto a
  device claimed by another user fails with `launch_device_claimed` naming the holder. Claims lapse
  automatically after 10 minutes without a heartbeat.

## `agent.hello` identity

A running instance's `agent.hello` result adds `instance_id` (new on each process start),
`uptime_ms`, `tracy`, `tracy_port` (null when Tracy is off), `build_kind` (`debug`, `dev`, or
`shipping-with-agent`, or `REGIA_BUILD_KIND` when that variable is set), `host_user`, and
`session_id` (`REGIA_SESSION_ID`, or null when unset).

## Methods

| Method | Permission | What it does |
|---|---|---|
| `editor.sessions {}` | read | Lists sessions grouped into `this_editor`, `my_other_launches`, `other_users`, and `standalone`, with instance reports, states, selection, tool pins, device claims, discovery state, and `tracy_gui_version` (`0.14.1`). |
| `editor.session_select { instances?, tool?, pin? }` | read | Selects a subset of tracked `instances` to drive unpinned tools (connecting the Profiler worker when `profiler` is unpinned), and optionally pins or unpins `tool` (`profiler`, `log`, `console`, `tests`). |
| `editor.session_add { address, token?, name? }` | read | Manually adds a `host:port` (or `ws://host:port`) instance. Invalid or non-LAN addresses stay listed with their `error` text. |
| `editor.discovery { on }` | read | Enables (`true`) or disables (`false`) opt-in LAN instance discovery and updates `profiling.lan_discovery`. |
| `editor.tracy_open { instance }` | read | Spawns the configured Tracy Profiler GUI executable with `-a <host> -p <port>` for `instance`, returning `{ ok, instance, host, port, command, tracy_gui_version }`. |
| `editor.device_claim { device, action, user?, host? }` | read | Claims (`action: "claim"`) or releases (`action: "release"`) an advisory shared-device lock for `device`. |

Examples:

```json
{"method":"editor.sessions","params":{}}
{"method":"editor.discovery","params":{"on":true}}
{"method":"editor.session_add","params":{"address":"127.0.0.1:4100","name":"Local Dev"}}
{"method":"editor.session_select","params":{"instances":["inst-1","inst-2"],"tool":"profiler","pin":false}}
{"method":"editor.tracy_open","params":{"instance":"inst-1"}}
{"method":"editor.device_claim","params":{"device":"pixel-9","action":"claim"}}
```

## Error codes

| Code | When |
|---|---|
| `session_bad_param` | Missing or wrong-typed parameter (`instances`, `tool`, `pin`, `address`, `token`, `name`, `on`, `instance`, `device`, `user`, `host`). |
| `session_instance_not_found` | An id in `instances` or `instance` is not in the tracked instance list. |
| `tracy_not_enabled` | Target instance was built without the `tracy` feature (`build without Tracy; relaunch with Profiling: Tracy`). |
| `tracy_path_unset` | `profiling.tracy_path` is empty; configure the Tracy v0.14.1 executable path first. |
| `tracy_spawn_failed` | Spawning the configured Tracy executable failed; `data.command` lists the exact argv tried and selection is unchanged. |
| `device_already_claimed` | Another user holds an active claim on `device`; the message names the holder. |
| `device_not_claimed` | Attempted to release a device not claimed by the requester. |
| `device_bad_action` | `editor.device_claim` `action` is not `"claim"` or `"release"`. |
| `session_profiler_connect_failed` | Connecting the Profiler worker to a selected remote instance failed. |
| `launch_device_claimed` | `editor.launch` refused because another user holds an active claim on the target device. |
| `capture_no_session` | `editor.frame_capture` `source` is `process` or `remote` and no instance is selected. |
| `capture_session_unreachable` | The selected instance has no prepared frame summary. The editor does not open a socket. |
| `console_remote_unreachable` | A console line was fanned out and that instance had no prepared reply. The editor does not open a socket. |

## Sessions panel

**Window → Sessions** lists the four groups (**This editor**, **My other launches**, **Other users**,
**Standalone**). A live row is a selectable. A lost row uses the theme's weak text color and keeps
its error under the name. A refused `host:port` stays in **Standalone** with that error. **LAN
discovery** is a toggle (off until the user turns it on). **Add** inserts the address field.
**Open in Tracy** is disabled, with the text `build without Tracy; relaunch with Profiling: Tracy`,
until the selected instance was built with Tracy. A failed spawn shows a notice and leaves the
selection as it was. **Claim** and **Release** use the selected instance's device name.

The address field, the toggle, **Add**, each instance row, **Open in Tracy**, **Claim** and
**Release** are keyboard controls with accessible names. Colors and sizes come from the theme,
including interface scale.

Selecting rows drives the Profiler source list, the Output Log (lines tagged `[instance]`, ordered
by each instance's uptime), the Console (one reply per instance) and the Tests panel. Each of those
tools has a **Pin** control. A pin is view state: it is not an undo step and it is not written into
the launch-profile file.

**Launch Profiles** shows **Profiling** as **Off**, **Editor profiler** or **Tracy** for the draft
profile name. That choice is view state on the session list, keyed by the profile name. It does not
change `config/launch_profiles.ron`.

## Frame summary

| Method | Permission | What it does |
|---|---|---|
| `render.capture_frame {}` | read | This process's prepared frame summary: `passes`, `draws`, `width`, `height`, and `source` (`process`). Every count is zero when nothing was prepared. It does not copy a GPU image and it does not replay draws. |

`editor.frame_capture` `start` accepts `source` `process` or `remote` in addition to `viewport` and
`play_window`. Those two sources read the prepared summary of the first profiler target, or the
first selected instance. The reply's `remote_capture` object is that summary. `state` is `frozen`
while it is held. No draw is replayed from this path (`draw_replay_unsupported` stays the pass
limit it already was).

```json
{"method":"render.capture_frame","params":{}}
{"method":"editor.frame_capture","params":{"action":"start","source":"process"}}
{"method":"editor.frame_capture","params":{"action":"start","source":"remote"}}
```

## Whole-mip preview

A GPU resource preview of a mip larger than 256 pixels on the long side is point-sampled on the GPU
into a fitted image first. The CPU staging copy is that fitted image (`Rgba32Float`, 16 bytes per
texel, rows padded to the copy alignment), not the full mip. A mip that already fits is staged at
its own texel size. The preview reports the original mip width and height beside the fitted image.

