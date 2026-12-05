# Panic-safe GPU shutdown (R88)

Renderer apps register process cleanup on `App::run`'s stack. It stops warm queues and joins
workers before releasing their GPU state, both on normal return and on panic unwind. The
normal platform exit still owns the ordered world/renderer/device teardown. The atexit warm
hook never drops GPU objects, even when an app bypasses shutdown.

A host that catches a panic can call `regia::shutdown_all()` after the app unwinds, before
returning from main or resuming the panic. Repeating it is harmless. Release any host-owned
world/renderers on that ordinary stack too. Never call it from a TLS destructor or an atexit
hook. Abort and process::exit do not unwind the app guard.

No new agent method or error code is introduced. While the app is live, use
`render.pipeline_warm` to inspect workers and queued/running jobs; use the existing clean-exit
reports to inspect normal teardown. An agent connection ends with its app, so panic subprocess
exit status is the acceptance evidence: 101 for a Rust panic, 0 for normal return, never abort
134. The `panic_shutdown` integration test checks both and asserts that workers were joined
before the panic resumes. Run it on Linux, native Windows-GNU and macOS.

App/plugin integrations can register non-panicking, repeatable process-resource callbacks with
`App::on_run_cleanup`. They run in registration order after the runner drops its app.

During unwind, cleanup also uses the existing `finish_exit(101, ...)` worker gate. A worker
still running after the shared budget ends with code 101 before driver exit handlers run.
The subprocess regression includes a channel-blocked registered worker and a zero budget;
it requires that termination before the panic can return to the catcher. No sleep or elapsed
time assertion is used. Ordinary explicit cleanup after a caught panic leaves the final exit
status under host control.
