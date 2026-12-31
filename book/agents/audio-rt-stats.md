# Real-time audio callback counters (agents)

`audio.rt_stats` reads the counters the real-time audio callback keeps for itself. The callback
does not wait on a lock the game thread holds. When a shared buffer is busy it counts a miss,
writes a short linear fade from the last good block down to silence, and returns. A published
value is swapped in with a try-read; the previous value is dropped on the game thread.

The four callback counters only increase, and they are process-wide: a later call is greater than
or equal to an earlier one in the same process. `device` describes this app's output device.

## Method

`audio.rt_stats {}` (read-only, permission `read`, no parameters). MCP tool `audio_rt_stats`.

| Field | Meaning |
|---|---|
| `misses` | Try-locks and full hand-off queues the callback refused to wait on. |
| `fades` | Blocks the callback replaced with a fade to silence. |
| `callback_allocs` | Heap allocations observed while the callback scope was entered. |
| `callbacks` | Callback scopes entered (one per entry from depth zero). |
| `device.generation` | The open request whose device is installed, counted from 1. `0` while none is installed: the output is suspended, or it runs on the offline renderer. |
| `device.requests` | Device open requests this output has made. |
| `device.cancelled` | Opens that finished after a newer request or a suspend. Their device was dropped, not installed. |

```json
{"method": "audio.rt_stats", "params": {}}
```

A successful result looks like:

```json
{"misses": 0, "fades": 0, "callback_allocs": 0, "callbacks": 12,
 "device": {"generation": 1, "requests": 1, "cancelled": 0}}
```

To see that a device was opened again, compare `device.generation` before and after: a suspend sets
it to 0 and the resume installs a higher one. The mixer backend restarting its own stream after the
system's default device changed is not an open request and does not move it.
`audio.list_emitters.output` counts the suspends and resumes themselves.

The four callback counters are recorded on the game thread as a debug span named `audio.rt_stats`.
The callback itself does not emit a tracing span.

## What may run in the callback

Mixing, Regia's own effects and hand-offs that never wait. No plugin processing runs on the audio
thread: Regia hosts no audio plugins, and a host for them has to run the plugin on a thread of its
own and hand finished blocks over, because plugin code may lock, allocate or crash.

## Errors

| Code | Meaning |
|---|---|
| `F0013` | No `Audio` resource in this app (`AudioPlugin` is absent). |

`F0013` is `UNSUPPORTED`. The fix is to add `regia_audio::AudioPlugin` (`regia::DefaultPlugins`
includes it). Unknown parameters are ignored: the method takes none, and a call still returns the
counters when audio is present.
