# Fast iterate: push changed assets into a launched game

Fast iterate (P-300 part 1, ADR-10223) is the one-keypress loop for content on a launched game: cook
what changed, send only the cooked files whose content changed, and let the game swap them in. It
works for a standalone launch and for an Android launch (**Launch on device**), where it is meant to
be used: the APK is installed once, and every later material, texture or mesh change reaches the
device without packaging or installing again.

- **Keyboard:** **Ctrl+Alt+U** (palette command `launch.fast_iterate_push`, "Fast iterate: push
  changed assets to the launched game"; rebind it like any palette command).
- **Agent:** `editor.fast_iterate_push`, then `editor.fast_iterate_status`.

Each push writes one Output Log line under `regia_editor::fast_iterate`, for example
`[launch 3] fast iterate #2: pushed 1 of 214 cooked files (5120 bytes) in 840 ms (cook 610, hash 12,
transfer 190, reload 4)`.

## What one push does

1. **Cook.** The project is cooked for the launch's platform: `android` for a device launch, the
   host's for a standalone launch. The cook is incremental, so only sources that changed since the
   last cook are cooked again (the same cooker the launch's asset pusher uses,
   `Launcher::push_cooker`).
2. **Hash.** The platform's cooked cache (`<id>.fckd` files) is listed. A file whose size and
   modified time are what the editor last saw keeps its known hash; every other file is read and
   hashed (BLAKE3).
3. **Diff.** A file is sent when its content hash differs from what the launched game has, or when the
   game does not have it. A recook that wrote the same bytes is not sent. A deleted cooked file is not
   sent either: the game keeps its copy until it restarts.
4. **Send and reload.** Each changed file goes over the game's agent connection as `assets.push
   { asset, data }` (`book/agents/asset-push.md`). A device game is reached through the launch's adb
   forward (`book/agents/editor-launch.md`, "Device transport"). The game writes the file into its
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
| `fast_iterate_no_transport` | The running Android launch has no agent transport (its adb forward did not open). Launch a dev build again. |
| `fast_iterate_busy` | A push is already running. |
| `fast_iterate_spawn_failed` | The worker thread could not start. |

## Limits

- One push runs at a time. The launch's own asset pusher (ADR-7836) keeps running beside it, so a
  live-cooker rebuild can still reach the game on its own. Fast iterate is the explicit,
  hash-checked, timed path.
- A file over 16 MiB is not pushed (it fails with the reason). Relaunch to see it.
- Levels are not pushed: relaunch for a level change.
- The APK without packaged content that reads every asset from the editor host (P-300 part 2) is
  not built yet. Until then a device launch installs the full APK once, and fast iterate pushes the
  changes on top of it.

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
