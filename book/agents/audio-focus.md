# Focus-loss audio policy (agents)

`regia_audio::AudioFocusPolicy` controls what the audio output gate (`audio_output_gate`) does when
the primary window loses OS focus while remaining visible:

- `KeepPlaying` (default): audio keeps playing when unfocused. Hidden-window and slow-frame pauses
  still apply.
- `Suspend`: suspends the audio output stream on the focus-loss edge (only after the primary window
  has been focused at least once, so headless runs and pre-focus frames stay live) and resumes on
  refocus through the gate's retry path.
- `Duck { db }`: lowers the master bus by `db` decibels (negative, `-100..=0`) while unfocused
  (after first focus) and restores the user's master bus level on refocus.

Hidden-window (`SurfacesHidden`, Android `ActivityState.paused`) and slow-frame (`AudioThrottle`)
rules always take precedence over `AudioFocusPolicy`: refocusing a hidden or throttled window does
not resume output, and hiding an unfocused window under `Duck` still suspends output.

## Settings surface

`GameSettings.audio.focus_policy` persists the choice in RON settings files (missing in older files:
`KeepPlaying`) and can be read or changed through `settings.get` / `settings.set` at path
`"audio.focus_policy"`:

```json
{"method": "settings.set", "params": {"path": "audio.focus_policy", "value": "Suspend"}}
{"method": "settings.set", "params": {"path": "audio.focus_policy", "value": {"Duck": {"db": -12.0}}}}
```

## Methods

- `audio.state {}` (read-only, permission `read`): returns the active `focus_policy`,
  `persisted_focus_policy` (`null` when `GameSettings` is absent), `focus` (`focused`,
  `ever_focused`, `holding`, `duck_db`), and `output` (`suspended`, `gate_held`, `headless`,
  `suspend_count`, `resume_count`, `throttle`).
- `audio.set_focus_policy { policy, db? }` (mutating, permission `play`): sets `policy` to
  `"keep_playing"`, `"suspend"`, or `"duck"` (which requires `db` in `-100..=0`). Updates the live
  `AudioFocusPolicy` resource and `GameSettings.audio.focus_policy` when present. Returns
  `{ before, after, persisted }`.

```json
{"method": "audio.state", "params": {}}
{"method": "audio.set_focus_policy", "params": {"policy": "suspend"}}
{"method": "audio.set_focus_policy", "params": {"policy": "duck", "db": -12.0}}
{"method": "audio.set_focus_policy", "params": {"policy": "keep_playing"}}
```

## Errors

| Code | Meaning |
|---|---|
| `F0013` | No `Audio` resource in this app (`AudioPlugin` is absent). |
| `audio_focus_policy_bad_params` | Missing or invalid `policy`, missing or out-of-range `db` (must be `-100..=0`), `db` supplied for a non-duck policy, or an unknown parameter key. |
