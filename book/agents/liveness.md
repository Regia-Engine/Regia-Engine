# When the app does not answer

An agent must not wait on an app that cannot answer. Each wait of the agent protocol has a limit, and each
limit has its own answer. Error codes are in `error.data.error_code` ([Error codes](error-codes.md)).

| Code | What happened | What to do |
|---|---|---|
| `no_frame` | The app draws no frames: its window is minimized or covered, or one step takes too long | Bring the window back, or wait, then send the request again |
| `window_hidden` | The app runs, but the window was not drawn | Bring the window back, or use target `offscreen` or `camera` |
| `readback_timeout` | The GPU did not finish copying the image | Look at `logs.read`, then send the request again |
| `screenshot_too_large` | The image is over the limit of one readback | Make the window smaller, or use target `offscreen` with a smaller size |

## Requests that need a frame

These methods need a drawn frame: `seeing.screenshot`, `seeing.capture_sequence`, `seeing.contact_sheet`,
`seeing.flash_check`, `play.frame`, `demo.screenshot_at`, `feedback.capture` and `telemetry.screenshot_mark`.
A call of one of them through `agent.call_tool` counts too.

When the app makes no progress for 1.8 seconds, the caller gets `no_frame` within 2 seconds. The request is
withdrawn at the same moment. It does not run when frames come back, so sending it again cannot run it twice.

These are not a stall:

- The app is still starting and has drawn fewer than two frames.
- The app is answering other agent requests.
- One long frame is in progress, and the call has a `timeout_ms` above the limit. Pass `timeout_ms` for a
  capture during a slow load.

A request that needs no frame keeps its normal timeout (`request_timeout` and `timeout_ms`,
[The agent protocol](protocol.md)).

## Hidden windows

A window capture of a window that is never presented ends with `window_hidden` after 1.8 seconds, or after the
call's `timeout_ms` when that is longer. An `entity` that names no window is refused at once.
`feedback.capture` writes its bundle without the picture instead ([Feedback](feedback.md)).

## Large images

One readback holds at most 256 MiB, which is 8192 x 8192 pixels. A larger image is refused with
`screenshot_too_large` before any memory is allocated. It is not made smaller, because a smaller image
would no longer match a reference image pixel by pixel. A window readback that takes over 20 seconds ends
with `readback_timeout`.

## Connecting

The handshake has 2 seconds and 1 MiB in total, on the server and in the Rust client. A peer that sends
nothing, sends too slowly or sends too much is cut off.

When another process already owns the agent folder or its local socket, the start does not wait for it. The log
and `agent.hello` name the owner:

```json,ignore
{ "endpoint_conflict": { "pid": 41213, "started_unix_ms": 1767139200000 } }
```

`started_unix_ms` is the owner's start time in milliseconds since 1970. It is absent when it is not known. It tells
a live owner from another process that got the same id later. Set `REGIA_AGENT_DIR` to give each process
its own folder.

## In a host with its own frame loop

A host that runs `App::update` needs nothing. A host that draws without it marks each frame, so its requests
are not taken for a stall:

<!-- ignore-reason: fragment: `clock` is the host's own frame clock -->
```rust,ignore
let _frame = clock.host_frame();
// draw and present; the frame ends when the guard is dropped
```

`regia_agent::frame_watch::FrameClock` comes from the resource that holds the request queue:
`RenderOutBoard::frames` or `ToolTokens::frames`.
