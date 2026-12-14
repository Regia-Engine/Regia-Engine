# Live hang watchdog

`regia_platform::lifeline::LifelinePlugin` opts a host into live hang detection. Its independent
thread watches heartbeat progress even while the frame thread is stuck. The defaults report a
stall after 3 seconds without progress, or 45 seconds during loading. A second request at 30
seconds captures up to 256 stack frames per thread (loading waits until 45 seconds for both).
The lifeline and existing exit/world-drop deadline threads block the sampling signal after startup; the
lifeline startup handshake completes after its mask is installed. Its identity remains in stack
reports with `NoResponse`, since an asynchronous unwind must not disable the hard-exit path.
Install the sampler before starting watchdogs. Each stage happens once per stall. A heartbeat rearms the watch for the next stall. The counters
are diagnostic observations, not simulation state or precise scheduling measurements.

Add the plugin after configuring `ExitMode`, `FastExitSettings` or `CleanExitSettings`. It attempts
to install stack sampling; a host reserving a different signal installs its sampler first. A
custom runner may instead insert `Lifeline::start(Settings::default())?`, keep its `Handle`, and
call `heartbeat()` at each progress boundary. Custom hosts also poll the quit flag in their
loop and call their selected exit API. `set_loading(true)` selects the loading allowance;
set it back to false after loading. Call `set_paused(true)` for intentional suspension, then
false before resuming progress. The platform runner does this for OS suspension/resume and intentional lazy/frozen event waits. It rearms before dispatching events, so a blocked event handler or frame is still watched. An installed
lifeline bounds long lazy/frozen event waits to 100 ms to notice signal quits; only a pending
quit forces a frame, so those timer wakes do not change the idle render cadence. A custom
host that waits indefinitely for input must pause the watch around that intentional wait.

The diagnostic worker has a bounded queue and never runs on the watchdog thread. It saves stacks
through the existing privacy scrubber and atomic crash-report store. `diagnostics.crash_reports`
lists and reads the resulting `hang: lifeline stall` and `hang: lifeline deep stall` reports;
`CrashReporter` retains its existing consent and upload policy. Linux GNU and Android have stack
sampling; unsupported platforms still save a report saying sampling is unavailable. Missing log
configuration or disk write failures leave the successful `reports` count unchanged. `dropped`
counts diagnostic jobs refused by a busy/disconnected worker. A manual `stack_sampling::request`
(or its opt-in SIGUSR1 handler) is consumed by the same worker as a deep snapshot.

## Agent status

```json
{"jsonrpc":"2.0","id":1,"method":"diagnostics.lifeline","params":{}}
```

MCP tool: `lifeline`, permission: `read`, no parameters, no feature-specific error codes.
With no lifeline resource the result is `{"available":false,"status":null}`. With one installed:

```json
{"available":true,"status":{"heartbeats":12,"polls":4,"loading":false,"paused":false,"quit":false,"stalled":false,"stalls":0,"deep_dumps":0,"reports":0,"dropped":0}}
```

Reading status never injects a stall or quits the app. Fields are individually atomic; a report
may finish while status is being read. `polls` proves the independent watchdog is running;
`heartbeats` proves the frame/host has made progress. An agent request cannot be answered while
the frame is hung; inspect the saved report after recovery or the next launch.

## Quit and teardown

All signals and host requests use `Handle::quit_flag()`, one sticky `Arc<AtomicBool>`. A signal
handler only stores true with `Ordering::Release`. Linux/Android/macOS hosts can opt into
`install_quit_signals()` (SIGINT and SIGTERM, occupied dispositions refused); Windows console
hosts can assign the same Arc to `console_ctrl::ConsoleFlags::shutdown`. No handler captures
stacks, logs, or accesses the world. The plugin polls the flag in `First` and requests the selected
exit. Ordinary `request_quit` and primary-window close also set that flag when `ClosePolicy`
actually chooses to exit; a confirmation dialog does not arm the quit deadline. Repeated signals do not reset the watchdog's deadline. Linux/Android/macOS signal handlers are
process lifetime: install at startup, coordinate other signal users, and keep their code loaded.

Fast exit uses `FastExitSettings::hard_deadline` and its failure code. Clean exit uses only its
explicit `CleanExitSettings::watchdog`; the default has no destructive quit deadline. An explicit
`lifeline::Settings::quit_after` can cover a signal received while the frame is already hung; this
opts into potentially interrupting a save. Do not opt in for an editor that must finish saving.
The normal exit entry points supply their selected mode's budgets. Lifeline never replaces or
extends the v0.8 world-drop deadline or data-safety barrier. That teardown watch remains responsible
for naming and ending an explicitly opted-in stuck drop. A hard quit can end the process before an in-flight diagnostic report finishes. Dropping Lifeline stops its polling
without waiting for diagnostic IO; the existing exit watchdogs continue to cover teardown.

## Deterministic acceptance

`cargo test -p regia_platform --lib lifeline` injects monotonic durations and heartbeat sequences:
3/30-second stalls, 45-second loading, recovery, pause/resume, a quit during progress/loading/pause,
no implicit clean deadline, shared signal flag, exit-entry budget selection, crash-store publication,
and a hard quit while the diagnostic worker is deliberately blocked. It uses no sleeps
or wall-time performance assertions. `cargo test -p regia_agent --lib lifeline` checks that the
status surface reads actual heartbeat/loading/pause state without mutating it.
