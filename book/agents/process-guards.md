# Fast quit and single instance

Two process guards for shipped games (ADR-8833): a quit that takes the window away at once and ends
the process without tearing the world down, and one running instance per user.

## Fast quit

The default quit is the clean exit: stop background GPU work, leave fullscreen, wait for the GPU,
drop the surfaces, the world and the device, save the pipeline cache (see [frame loop and
quitting](loop.md)). With a large world partly in swap, or on a slow laptop, that can take seconds
with the window still on screen. `ExitMode::Fast` takes another path:

1. **Hide**, in the frame the quit arrives: every OS window is taken off screen (X11 unmap, Win32
   `SW_HIDE`, macOS `orderOut`, Wayland a null buffer commit), the renderer stops presenting, and the
   host's hide hooks run (`ExitHooks::on_fast_hide`). A hard deadline is armed (3 s, exit code 5).
2. **Flush**, at the end of that frame: every flush job (`ExitHooks::add_flush`: a save, the pipeline
   cache, a network leave) runs on its own thread, all in parallel, inside the flush budget (1.5 s).
   Files registered with `regia_platform::keep_file_on_fast_exit` are synced to disk. A job still
   running at the budget is left behind.
3. **End**: one summary line goes to the log and stdout, stdio is flushed, and the process ends with
   `_exit` (Linux, macOS, Android) or `TerminateProcess` (Windows). No world, renderer or device is
   dropped; the OS frees the memory and the GPU driver frees its objects in bulk.

A game opts in for every quit (window close, `AppExit`, `regia::request_clean_exit`) by inserting the
resource:

```rust,wrap
# let mut app = regia_app::App::new();
app.insert_resource(regia_platform::ExitMode::Fast)
    .insert_resource(regia_platform::FastExitSettings::default()); // budgets, optional
```

or quits fast once from a `&mut World` handler with
`regia_platform::request_fast_exit(world, code, "reason", 0)`. A host loop without the platform
runner calls `regia_platform::poll_fast_exit(&mut app)` after each update; if it never does, the
`AppExit` the request also writes ends it the clean way.

What persists must be written by a flush job or synced by `keep_file_on_fast_exit`: nothing is
dropped, so `Drop` impls do not run. The engine registers two flush jobs itself:

- `pipeline cache`: the renderer's pipeline cache file;
- `save`: with `regia_framework`'s `SaveFlowPlugin`, the save requests still queued when the quit
  arrives (`SaveRequest::Save`, `QuickSave` and `Delete` written that frame are written to the
  storage backend; loads are dropped). No job is added when nothing is queued.

The engine default stays `ExitMode::Clean`. Projects from `regia new` quit fast in release builds:
the game plugin inserts `ExitMode::Fast` under `cfg!(not(debug_assertions))` (the `quick` template
through `regia_quick::Builder::exit_mode`, the `net_game` client in its setup; its server stays
clean), so debug builds and the editor keep the clean exit. Delete that line to keep the clean exit
everywhere.

### `quit.request { mode: "fast" }`

The agent's `quit.request` takes an optional `mode`: `clean` (the default, like closing the window,
`ClosePolicy` decides) or `fast` (the host's decision, `ClosePolicy` does not apply):

```json
{ "mode": "fast" }
→ { "window": null, "will_exit": true, "handled_by": "engine", "mode": "fast",
    "requested_frame": 412, "flush_frame": 413, "windows_hidden": 1 }
```

The windows are hidden at once; the flush and the process end come one frame later, so this reply
leaves the socket first. The connection then closes. Check it in the app's log:
`regia fast exit: requested by agent quit.request ...` then
`regia fast exit: code=0 reason="agent quit.request" frame=412 windows_hidden=1 flush_ms=<ms> steps=<name>:ok:<ms>,...`
(`timeout` instead of `ok` for a job cut at the budget). The process exit code is 0, or 5 if the hard
deadline ended it.

If the app thread is blocked and never takes an authorized `quit.request { mode: "fast" }` within
the request's deadline (30 s, or `timeout_ms` plus 5 s), both the WebSocket and local transports
answer `F0006` ("no answer within ... ms; the process ends now with exit code 5") and arm the exit
watchdog (~250 ms grace, exit code 5, no fast-exit flush; ADR-14183, ADR-14627). Callers without
`play` permission (or scoped tokens without `quit.request` and `play`, in a project whose profile does
not grant `play`, or revoked before the deadline), requests already claimed by
the app thread for its own fast-exit flush, and processes already inside a deliberate/fast exit
flush get plain `F0006` instead so an active flush is never cut short.

| Error | When |
|---|---|
| `INVALID_PARAMS` (`F0002`) | `mode` is not a string, or not `clean` or `fast`. |
| `TIMEOUT` (`F0006`) | The app thread did not answer in time. For an authorized, unclaimed `mode: "fast"` request when no exit flush has begun, the message notes that the process ends with exit code 5 (~250 ms grace, no flush). |

## Single instance

`regia_platform::SingleInstanceLock::acquire(app_id, wait)` takes a per-user, per-app lock at start-up.
A second start of the same app by the same user waits up to `wait` for the first to leave (a
relaunch), then is refused with `SingleInstanceError::AlreadyRunning`, which names the running
instance's pid; the host prints it and exits with `EXIT_ALREADY_RUNNING` (75). On Windows the running
instance's window is raised first.

```rust,wrap
# use std::time::Duration;
let _instance = match regia_platform::SingleInstanceLock::acquire("my-game", Duration::from_secs(4)) {
    Ok(lock) => lock, // keep it alive for the whole run
    Err(err) => {
        eprintln!("{err}");
        std::process::exit(regia_platform::EXIT_ALREADY_RUNNING);
    }
};
```

| Platform | Lock | Where |
|---|---|---|
| Linux | `flock` | `$XDG_RUNTIME_DIR/<app>.instance.lock` (else the temp dir with the uid in the name) |
| macOS | `flock` | the per-user `$TMPDIR` |
| Windows | `LockFileEx` | `%LOCALAPPDATA%\RegiaEngine\instance\<app>.instance.lock` |
| Android | none | one task per app is the OS's rule (the activity's launch mode); `acquire` returns an OS-managed guard |

The OS releases the lock when the process ends, crashes included, so a crashed game never blocks the
next start. The holder's pid sits in `<lock>.pid`; a clean release removes it, so a pid found there
while the lock is free belongs to an instance that died holding it. The new instance takes it over and
reports it (`took_over_from()`, a warning in the log). On a file system without locks the pid record
decides alone: a live pid refuses the start, a dead one is taken over.

`REGIA_ALLOW_MULTI_INSTANCE=1` skips the lock (test runs that start several copies).

| Code | Meaning |
|---|---|
| `already_running` | Another live instance holds the lock (`SingleInstanceError::AlreadyRunning`). |
| `instance_lock_io` | The lock file could not be created or opened (`SingleInstanceError::Io`). |

## A slow drop at quit (ADR-10973)

The clean exit leaves fullscreen and hides every window as soon as it starts (ADR-11044; before, right after the
swapchains dropped), so whatever the teardown does next happens
without a window on screen. The world's resources then drop one at a time; one that takes longer than
`CleanExitSettings::slow_drop_warning` (500 ms) is named while it runs, and the exit summary lists the slowest:

```text
regia exit: 1 window(s) hidden [win32: hidden]
regia exit: still dropping my_game::Loader after 500 ms (the exit waits for it)
regia exit: the world's teardown is still running after 2000 ms, in the drop of my_game::Loader (2000 ms so far)
```

By default the teardown runs to its end, however long it takes: a drop may be writing a save or flushing a
recording, so the exit never cuts it short (ADR-11044). The windows are already hidden, at the start of the exit
(after leaving fullscreen), so the quit looks done at once. A host that prefers a bounded exit opts in with
`CleanExitSettings { world_drop_deadline: Some(d), .. }`: at the end of the process a teardown still running after
`d` then ends the process with `watchdog_exit_code`, a failure code (default 5; 0 is replaced by 5), never with
success. A fast exit whose flush job is still running at its budget also exits with
`FastExitSettings::deadline_exit_code` instead of 0. The `regia::exit` event's data has `windows_hidden`
and `slow_drops: [{ name, ms }]`. Try it with `cargo run -p regia --example slow_drop_exit -- --hold-ms 15000`.


## A quit during a pipeline compile (ADR-10990)

A compile cannot be interrupted, and on a DX12 cold start one takes seconds. The clean exit waits for one at most
`CleanExitSettings::compile_wait` (500 ms, `regia_platform::DEFAULT_COMPILE_WAIT`), then abandons it: the process
ends as a deliberate exit, without exit handlers, instead of waiting. Workers that may be abandoned this way are
spawned with `GpuWorkerBuilder::abandoned_at_exit` (the warm queue's and the material-graph workers); any other GPU
worker is still waited for within the shared budget. See [warm waits](warm-wait.md).

## GPU teardown after the window is gone (ADR-16433)

Hiding the window does not keep Windows from marking the process not responding. The window handle
stays alive until the event loop dispatches destruction, and the clean exit used to drop GPU
resources on that same thread before the loop could pump. The desktop runner now runs the exit
through the surface step, drops the OS window handles, pumps destruction (the existing drain, at
most eight turns), and only then drops GPU resources, the device and the pipeline cache. A resource
destructor still runs, so a save is not skipped. iOS does not return to a pump, so it keeps the
single full sequence.

The exit logs one line per stage, and an info span `gpu_shutdown` with the field `stage`:

```text
regia exit: OS windows released; GPU teardown waits for the event loop to pump destruction
regia exit: gpu stage surface took 1.2 ms
regia exit: gpu stage pipelines took 40.0 ms
regia exit: gpu stage buffers/textures took 800.0 ms
regia exit: gpu stage device/queue took 30.0 ms
regia exit: gpu driver stages surface 0.0 ms (0 calls, 0 skipped), pipelines 12.0 ms (40 calls, 0 skipped), buffers/textures 700.0 ms (2000 calls, 0 skipped), device/queue 20.0 ms (1 calls, 0 skipped)
regia exit: drop renderers and GPU resources took 900.0 ms
```

The renderer frees bind groups and pipelines before buffers and textures. Those objects name the
allocations; destroying the allocations first makes the driver wait on memory that is still in use.

`CleanExitSettings::skip_gpu_teardown` (default `false`) skips the driver calls after the last
present. Native GPU objects and the device, including its memory allocator, are leaked. The
operating system reclaims them when the process exits: WDDM frees the process's device and
allocations on Windows, the kernel closes the DRM or NVIDIA file descriptors on Linux and Android,
and the kernel releases Metal devices and IOSurface objects on macOS. The ICD's process-exit detach
is not relied on. The default path still destroys the device before those handlers (ADR-5794). The
pipeline cache is read first. User-data destructors, the cache save and the log flush still run.
The mode does not end the process; the host returns from `main`. There is no agent method. Set the
field in Rust before the exit, as with `world_drop_deadline`.

On Windows the default log filter also drops the `audio_thread_priority` target
(`default_filter()`). `DEFAULT_FILTER` itself is unchanged, and `REGIA_LOG` still overrides it.
