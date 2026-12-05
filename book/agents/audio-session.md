# Audio session and interruptions

On iOS every app's audio goes through one `AVAudioSession`. Its **category** decides whether the
game mixes with the player's own music and whether the Silent switch mutes it. An
**interruption** (a phone call, an alarm, Siri) takes the session away for a while. Regia sets
the category before the first output stream opens. It pauses the output when an interruption
begins and restarts it when the interruption ends (spec 140 § 6.4, ADR-10925).

The same state machine runs on every platform, so you can test a game's interruption handling
on a desktop with `audio.simulate_interruption`. Only iOS talks to `AVAudioSession`. Elsewhere
the category is recorded and reported, but not applied.

| Method | Permission | What it does |
|---|---|---|
| `audio.session` | read | The category, whether it was applied, the interruption state and count, the last route. |
| `audio.simulate_interruption` | play | Queue an interruption (`began` or `ended`) for the next frame. |

## Choosing the category

| Category | Other apps' audio | Silent switch and screen lock |
|---|---|---|
| `ambient` (default) | keeps playing, mixed with the game | silence the game |
| `solo_ambient` (the iOS default) | stops | silence the game |
| `playback` | stops | do not silence the game |

`Regia.toml` names the category under `[platforms.ios] audio_session` (spec 140 § 5.1). Any other
value is refused with `manifest_ios_audio_session`. In code, insert the resource before adding
the audio plugin:

```rust
use regia::prelude::App;

fn configure(app: &mut App) {
    app.insert_resource(regia_audio::AudioSession::new(regia_audio::AudioSessionCategory::Playback));
    app.add_plugins(regia::DefaultPlugins);
}
```

## Read the session

```json
{ "method": "audio.session" }
→ { "available": true, "platform": "ios", "category": "ambient", "category_applied": true,
    "active": true, "interrupted": false, "interruption_count": 0, "restart_pending": false,
    "restarts": 0, "pending_interruptions": 0, "last_route": "Speaker", "last_error": null,
    "output_suspended": false }
```

| Field | Meaning |
|---|---|
| `category_applied` | iOS accepted the category (`setCategory`, then `setActive`). Always `false` off iOS. |
| `active` | The output may play: no interruption, and the last restart worked. |
| `interrupted` | An interruption has begun and not ended. No resume path re-opens the output: not the lifecycle `Resumed`, not the hidden-window gate, not the resume or stall-watchdog retries, not a resume a render-out take deferred. |
| `interruption_count` | Interruptions begun since start. |
| `restart_pending` | An interruption ended while the app was suspended, or its restart failed. The next `Resumed` restarts it. |
| `restarts` | Successful restarts after an interruption. |
| `last_route` | The first output port's type (`Speaker`, `Headphones`, `BluetoothA2DPOutput`, ...). iOS only; `null` elsewhere. |
| `last_error` | The last session error text, for example a refused category. |

Without `regia_audio::AudioPlugin` (a headless server), the answer is `{ "available": false }`.

## Simulate an interruption

```json
{ "method": "audio.simulate_interruption", "params": { "phase": "began" } }
→ { "queued": "began", "session": { …, "pending_interruptions": 1 } }
```

The event is applied on the next frame, exactly as an event from the iOS observer would be.
`began` pauses the output and counts the interruption. A second `began` before the end does
nothing. `ended` (with an optional `should_resume`, default `true`) reactivates the session and
re-opens the output. A game restarts its own audio whatever the hint says. While the app is
suspended, the restart waits for the next `Resumed`, which first applies any event queued while
frames were stopped (a `began` there keeps the output paused). While every window is hidden (or
the app's activity is paused), `ended` reactivates the session but the output stays paused until
the window shows again: the end releases only the interruption's hold. An `ended` with no
`began` before it does nothing.

A check an agent can run (IOS-14):

1. `audio.session`: `category` is the configured one, `interrupted` is `false`.
2. `audio.simulate_interruption { "phase": "began" }`, then wait one frame (`play.step`).
3. `audio.session`: `interrupted` is `true`, `interruption_count` has grown by 1, and
   `output_suspended` is `true`.
4. `audio.simulate_interruption { "phase": "ended" }`, then wait one frame.
5. `audio.session`: `interrupted` is `false`, `active` is `true`, `restarts` has grown by 1, and
   `output_suspended` is `false`.

| Error `data.code` | Meaning |
|---|---|
| `audio_session_missing` | The app has no audio session (no `AudioPlugin`). |

A missing or unknown `phase`, or a `should_resume` that is not a boolean, is `INVALID_PARAMS`
(`F0002`).

## On a device

A real interruption reaches the app as `AVAudioSessionInterruptionNotification`. To make one,
start a call or a timer alarm on the device, or ask Siri something. The same fields change. The
console shows `audio interruption began: output paused` and, after it ends,
`audio interruption ended: session reactivated, output restarted`. A route change, such as
headphones unplugged, goes through the existing device-change path and updates `last_route` at
the next restart.

See also: [mobile lifecycle](mobile-lifecycle.md) (the surface audit, `submits_while_suspended`)
and [iOS devices](ios-device.md).
