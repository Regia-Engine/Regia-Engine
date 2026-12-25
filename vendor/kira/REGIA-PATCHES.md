# Regia patches to kira 0.12.5 (MIT OR Apache-2.0, upstream tesselode/kira)

Portions ported from kira (https://github.com/tesselode/kira), version 0.12.5.
Copyright (c) Andrew Minnich and contributors. MIT OR Apache-2.0; used under MIT.
The complete vendored source distribution is under `vendor/kira/`; the licence texts are in `LICENSE`.

Upstream 0.12.5 (and 0.12.6, same code) restarts its cpal output stream from a thread of its own when the
default device changes or the stream reports `DeviceNotAvailable`/`StreamInvalidated`, and unwraps the restart.
When the device cannot be reopened (an unplug race) that thread panics: an abort under Regia's shipping
`panic = "abort"`, and permanent silence otherwise (the renderer was lost with the failed stream). Changes, all in
`src/backend/cpal/desktop/stream_manager.rs`, each marked `Regia patch`:

1. `start_stream`: when `build_output_stream` or `play` fails, the renderer that the dropped data callback sends back
   is put into `State::Idle` again (upstream left the manager `Empty`), and the error is returned.
2. `check_stream`: both restart paths (disconnection error, default-device change) no longer unwrap; a failed start
   leaves the manager idle. A disconnection error queued behind a failed restart does not stop a stream that is not
   running (upstream `stop_stream` panics then).
3. `check_stream`: while the manager is idle after a failed restart, every check (500 ms) tries the default device
   again (`restart_on_default_device`).
4. `StreamManager::custom_device` (ADR-8784): `expect(dead_code)` on macOS only. The default-device check, the field's
   only reader, is compiled out on macOS (kira issue 38), so this path dependency warned in every macOS build.

Regia's own `AudioStallWatchdog` (ADR-8830) still covers a stream that stops rendering without an error.
Entries in `docs/decisions.md`: ADR-8830, ADR-8784.
5. `Parameter::set` (ADR-11063, partner request R63): fixed, immediate, zero-duration commands align
   current and previous raw values before retaining the existing tween state. Block-rate
   consumers therefore apply the new value from their first sample instead of adding an
   implicit one-chunk ramp. Delayed/modulated values and nonzero-duration fades are unchanged.
   The original MIT/Apache-2.0 licensing is retained; this is an independent Regia adaptation.

6. `CpalBackendSettings::stream_thread_init` (ADR-12393): an optional `fn()` that the output stream's data
   callback calls once, on its first call, on the stream's own thread. Plumbed through `CpalBackend` (`desktop.rs`)
   and `StreamManager` (`stream_manager.rs`); every stream the manager starts or restarts calls it again on its new
   thread. `None` (the default) calls nothing; the wasm32 backend ignores it. Regia uses it on Windows, where kira's
   `cpal-realtime` feature is off, to register the thread with MMCSS and revert the registration when the thread
   ends (cpal's own registration is never reverted and leaks one kernel handle per stream).

7. Wasm-only `CpalBackend::output_stream` (ADR-11302): original borrowed stream accessor for the initialized
   WebAudio output, retaining the existing SendWrapper's creating-thread checks. Lets Regia invoke the actual
   cpal context's activation/lifecycle promises; does not create a separate mixer or change native output.
   The original addition uses the fork's MIT OR Apache-2.0 license (used under MIT).

8. Stream thread stop (ADR-16176): `StreamManagerController::stop` (`desktop/stream_manager.rs`) unparks the
   stream-manager thread and waits up to 2 s for it to end, so the OS stream and the renderer are dropped before
   `CpalBackend`'s drop returns. Upstream only set a flag that the thread read after its 500 ms sleep, so fast
   suspend/resume cycles kept one dead stream and mixer alive per cycle. The thread now parks until its next
   check deadline instead of sleeping. `live_stream_threads()` (re-exported as
   `kira::backend::cpal::live_stream_threads`) counts the stream threads that have not ended yet.

9. Streaming decode prefill and a larger ring buffer (ADR-16334): `DecodeScheduler::start` prefills the frame
   ring buffer synchronously (decoding up to the buffer's worth of frames) before it spawns the decode thread,
   and the buffer is sized to 1.5 s of audio at the decoder's sample rate (capped at 96 000 frames) instead of a
   fixed 16 384 frames. A stream that starts right before or during a load hitch (which starves the decode
   thread while the machine is saturated) already holds buffered audio, so the mixer does not underrun.
   Upstream kept the buffer at 16 384 frames (about 0.34 s at 48 kHz) and seeded it with a single zero frame.
   The original MIT/Apache-2.0 licensing is retained; this is an independent Regia adaptation.
