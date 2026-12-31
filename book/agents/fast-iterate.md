# Fast iterate: push changed assets into a launched game

Fast iterate (P-300 part 1, ADR-10223) is the one-keypress loop for content on a launched game: cook
what changed, send only the cooked files whose content changed, and let the game swap them in. It
works for a standalone launch and for an Android or iOS launch (**Launch on device**), where it is
meant to be used: the app is installed once, and every later material, texture or mesh change reaches the
device without packaging or installing again.

- **Keyboard:** **Ctrl+Alt+U** (palette command `launch.fast_iterate_push`, "Fast iterate: push
  changed assets to the launched game"; rebind it like any palette command).
- **Agent:** `editor.fast_iterate_push`, then `editor.fast_iterate_status`.

Each push writes one Output Log line under `regia_editor::fast_iterate`, for example
`[launch 3] fast iterate #2: pushed 1 of 214 cooked files (5120 bytes) in 840 ms (cook 610, hash 12,
transfer 190, reload 4)`.

## What one push does

1. **Cook.** The project is cooked for the launch's platform: `android` or `ios` for a device
   launch, the host's for a standalone launch. The cook is incremental, so only sources that changed since the
   last cook are cooked again (the same cooker the launch's asset pusher uses,
   `Launcher::push_cooker`).
2. **Hash.** The platform's cooked cache (`<id>.fckd` files) is listed. A file whose size and
   modified time are what the editor last saw keeps its known hash; every other file is read and
   hashed (BLAKE3).
3. **Diff.** A file is sent when its content hash differs from what the launched game has, or when the
   game does not have it. A recook that wrote the same bytes is not sent. A deleted cooked file is not
   sent either: the game keeps its copy until it restarts.
4. **Send and reload.** Each changed file goes over the game's agent connection as `assets.push
   { asset, data }` (`book/agents/asset-push.md`). An Android game is reached through the launch's adb
   forward (`book/agents/editor-launch.md`, "Device transport"), an iOS game over the Mac's loopback
   (Simulator) or the LAN (device). The game writes the file into its
   cooked cache, serves the id from there over its packaged content, and hot-reloads the asset before
   it answers: handles stay valid, GPU copies rebuild, and the next frame shows the change.

What the game has starts as the **baseline**: the cooked cache at the moment the launch reached
*running* (what the game was built or packaged from), hashed on a worker thread while the game
starts. After each push the editor records what arrived. A file that failed to arrive is sent again
on the next push.

## `editor.fast_iterate_push { wait_ms? }`

Starts one push on a worker thread. Permission class: **Assets**. `wait_ms` (0..=1000, default 1000)
is how long the call waits for the report; the handler runs on the editor thread, so it never waits
longer than 1 s. A push still running then answers `pending: true`; poll `editor.fast_iterate_status`.

```json
{ "method": "editor.fast_iterate_push", "params": {} }
→ { "run": 2, "pending": false, "report": {
      "run": 2, "launch": 3, "target": "android", "platform": "android", "ok": true,
      "pushed": ["0d7c1f6e-2b9a-4c3e-8f51-6a2d9e4b7c10"], "pushed_count": 1, "bytes": 5120,
      "unchanged": 213, "scanned": 214, "hashed": 1, "failed": [],
      "cook_error": null, "connect_error": null,
      "timing_ms": { "cook": 610.2, "hash": 12.4, "transfer": 190.1, "reload": 4.0, "total": 840.3 } } }
```

| Field | Meaning |
|---|---|
| `pushed` | The ids sent, in id order. |
| `unchanged` | Cooked files whose content the game already has. |
| `scanned`, `hashed` | Cooked files listed, and how many of them were read and hashed. |
| `failed` | `{ asset, error }` per file that did not arrive (too large, unreadable, the game refused it or the connection failed). |
| `cook_error` | Why the cook failed. The files it did cook are still pushed. |
| `connect_error` | Why no connection to the game opened. Nothing was sent. |
| `timing_ms.cook` | The cook. |
| `timing_ms.hash` | Listing and hashing the cooked cache. |
| `timing_ms.transfer` | The `assets.push` round trips less the game's reload time. |
| `timing_ms.reload` | The game's own reload time, as each answer reports it (`reload_us`). |
| `timing_ms.total` | From the start of the cook to the last answer. |

A push that finds nothing changed sends nothing and opens no connection.

## `editor.fast_iterate_status`

`{ running, runs, launch, baseline, last }`: the running push's run number (or `null`), how many
pushes ran in this session, the launch whose game is tracked, the baseline state (`none`,
`scanning`, `ready`, `in_push`) and the last report (the `report` object above).

## Error codes

| Code | When |
|---|---|
| `fast_iterate_no_project` | No project is open. |
| `fast_iterate_no_launch` | No launch is running. Start one with `editor.launch`. |
| `fast_iterate_no_transport` | The running launch has no agent transport: the adb forward did not open (Android), or the app has not said where it listens (iOS). Wait until `editor.launch_status` shows `agent`, or launch a dev build again. |
| `fast_iterate_busy` | A push is already running. |
| `fast_iterate_spawn_failed` | The worker thread could not start. |

## Limits

- One push runs at a time. The launch's own asset pusher (ADR-7836) keeps running beside it, so a
  live-cooker rebuild can still reach the game on its own. Fast iterate is the explicit,
  hash-checked, timed path.
- A file over 16 MiB is not pushed (it fails with the reason). Relaunch to see it.
- Levels are not pushed: relaunch for a level change.
- A normal device launch installs the full APK, then fast iterate pushes changes on top of it.
  For host-served cooked ids with a content-less dev APK, use the opt-in profile below.

## Testing it

- `cargo test -p regia_editor --lib fast_iterate`: `delta_push_sends_only_changed_cooked_files`
  pushes against a fake device directory. Only the edited and the new cooked files arrive, a recook
  with the same bytes is not sent, a second push sends nothing, and a failed send is sent again.
- `cargo test -p regia_editor --test fast_iterate_reload game_reloads_pushed_asset`: a headless
  desktop game stands in for the device. It draws a counted cooked texture from its own data dir.
  One push sends only the changed texture over its agent connection, and the next
  `seeing.screenshot` shows the new color. It needs a GPU adapter (lavapipe works).
- `cargo test -p regia_editor --test editor_launch editor_fast_iterate_push`: an Android launch on a
  fake adb device. The push cooks for `android`, sends the changed and new files through the
  forwarded agent directory, and a push with nothing changed sends nothing.

## Host-served cooked assets (ADR-11360, P-300/P-342)

An Android dev launch profile with `package: false` reuses an installed dev APK and reads cooked
ids from the editor. Prepare that APK explicitly, once per native-code or raw bootstrap change:

```sh
regia package --platform android --profile dev --format apk --no-content --abi arm64-v8a --json
adb -s <test-device> install -r <artifact>
```

`--no-content` removes cooked paks and store asset packs from staging, including paks from a
previous package. Raw bootstrap assets (levels, UI documents and configuration), notices and build
facts remain in the APK. The switch is refused for shipping, non-Android and AAB packages. It
enables the runtime's `regia/dev-assets` and `regia/agent` features and adds the Android Internet permission
to APK staging (loopback TCP requires it), without editing the project manifest. Install an APK built by this engine version;
an older app cannot decode the remote-cache intent fields.

Save an Android launch profile with `build_profile: "dev"`, `package: false` and `cook:
"incremental"`, then use the selected profile in the Launch bar, the launch command, or
`editor.launch { "profile": "Phone" }`. These share the same launcher. `cook: "full"` rebuilds
the Android cache; `cook: "skip"` requires an existing valid cache manifest. The profile's start
level and extra arguments still travel through the launch intent. The launcher starts a fresh
process (`am start -S`) so an existing activity cannot keep an earlier cache capability. Shipping package-off profiles
answer `launch_profile_unsupported`.

The launcher owns a loopback listener over the Android cooked cache. It serves the manifest and
canonical cooked ids, checks a per-launch token, rejects paths and files outside the cache, and
limits responses to 256 MiB. Each connection has 5-second read/write timeouts. `adb reverse`
exposes that host port on device loopback; the `regia.dev_launch` intent opts in with `r<port>`
and `k<token>`. Shipping runtimes ignore dev-launch intents. The port and token are never stored
in a project or frozen content file. `dev_launch_remote_incomplete` means one of the remote port
and token fields was absent; existing bad-port, bad-token and repeated-field errors also apply.

New loads and payload readers fetch current host bytes. A failed fetch never falls back to a
previous install's cooked cache or extracted paks. `assets.push` retains precedence for ids it
already replaced, so Ctrl+Alt+U / `editor.fast_iterate_push` still refresh loaded content. The
runtime's existing `assets.list`, `assets.load` and `assets.status` methods inspect remote assets;
`assets.list` adds `dev_source: "remote"` in this mode. Before reporting Running, the launcher
requires that acknowledgment through the handed-over agent transport (up to 60 seconds on its
worker). An APK that answers without it is stopped with `launch_start_failed`; transport/startup
failures also refuse the launch and release both mappings. This prevents an older or differently
built APK from silently using packaged assets. The staged dev APK enables the agent even when
the game disabled default features.

For remote assets,
`cooked_bytes` is unknown (`null`) until a local pushed override exists. Stop removes the reverse
mapping and joins the host worker. Startup failure and normal exit also release them.

Raw bootstrap assets still require a new APK when changed; host serving covers cooked ids.
Native-code reload, a deployment time bar, and device/Windows acceptance evidence are separate
from the deterministic tests. See the batch-16 work report for measured checks.

Startup cancellation also handles a lost reverse-allocation reply: the launcher snapshots
mappings for its host endpoint and removes newly added device ports after canceling the
client. Preexisting mappings are retained. A failed cleanup inspection is reported in the
launch log; removal failures are logged even when adb exits unsuccessfully.

The env-gated `device_material_change_round` test in `fast_iterate_reload` requires `REGIA_FAST_ITERATE_PROJECT`, `REGIA_FAST_ITERATE_AGENT_DIR`, `REGIA_FAST_ITERATE_EDIT`, `REGIA_FAST_ITERATE_FROM`, and `REGIA_FAST_ITERATE_TO`. It atomically edits and restores the fixture source, sends the delta to the device, and requires the captured center pixel to change. It records cook/push/visible timings without a time-limit assertion. For an isolated explicit-push measurement, start the editor with `REGIA_ASSET_WATCH=0`; this keeps the live cooker from racing the test's explicit cook and restore. Use a dedicated installed fixture and its launch-owned agent endpoint.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
editor.fast_iterate_status
```
