# Host audio timing and voice budgets

Partner requests R63/R64/R65/R73, ADR-11063. All controls work with the offline mixer.

`audio.set_bus { bus: "World", volume_db: -12, fade_ms: 0 }` submits the composed
snapshot, host mute and existing duck level immediately, before the next frame.
`audio.mix` reports `current_db` and `applied_db`; nonzero fades still advance on ticks.
Positional starts carry distance/path gain in their initial playback data. Retained authored
levels stay separate, so live volume changes and virtual-voice revival apply attenuation once.
No new positional command is required: existing cue/emitter playback uses this behavior.

`audio.music_state` reports a restarted track and fresh clock after output resumes. If the
restart fails (for example, the host removed the Music bus), `track`, `clock_secs` and
`pending` are null and old stems are stopped, so a playlist can request another track. A successful restart starts from
the beginning and keeps intensity; it drops the old pending transition.

Use `audio.voice_budget {}` to see `{ limit, started: null, voices: [{ id, priority,
protected, real }] }`. It requires Play permission because the same method also controls voices:

- `{ "start": "mission_line", "bus": "Voice", "protected": true, "priority": 3 }`
  starts a registered sound and returns `started: id`. `bus` defaults to Voice; `protected`
  defaults to false. A protected voice cannot be evicted by other voices, even higher priority
  speech. New protected starts fail before playback when protected reservations fill the hard
  cap, or the output is suspended. Hosts can defer their FIFO until a reservation frees.
- `{ "voice": id, "priority": 5 }` changes ranking without changing playback cursor. The
  next audio tick reconciles real and virtual voices together. The keep score is
  `1000 * priority + audible_gain` (asset/authored level and distance included); existing
  real voices stay on equal scores. Finite priorities range from
  -1,000,000 to 1,000,000; presets LOW/NORMAL/HIGH/CRITICAL are 0/1/2/3.
- `{ "voice": id, "stop": true }` cancels immediately, freeing the reservation. A host can
  stop the previous radio bark and start its replacement; mission and radio queues stay owned
  by the host. `stop` and `priority` are mutually exclusive, as are `start` and `voice`.

`audio.set_emitter { entity, priority: 2 }` sets runtime emitter priority without restarting
its sound, and `audio.list_emitters` reports `priority`. Set it from host code each load; this
field is not persisted in frozen scene files. An emitter's priority applies to both paths;
its component is authoritative on each sync, so use the component for persistent emitter edits.

Rust hosts use `PlaybackParams::priority: Option<f32>` (None keeps the voice-kind default),
`AudioEmitter::priority`, `Audio::set_voice_priority`, `Audio::start_asset_protected` and
`Audio::voice_budget`. Out-of-range finite Rust priorities clamp to the range; invalid setter
values return an error without changing state. Protected starts return ordinary voice ids,
so the existing pause/resume/stop controls work. Completion frees a reservation; a platform
suspend ends speech like other transient sounds. Stall and live-bus recovery keep plain
protected speech, provided its bus remains. Protection never raises the hard cap.

Errors: `audio_voice_not_found` for a dead control id, `audio_sound_not_found` for an unknown
registered start, `audio_voice_start_failed` for admission/backend failure. Invalid parameter
combinations and numeric ranges return the protocol's `INVALID_PARAMS` (`F0002`); an app
without audio returns `UNSUPPORTED` (`F0013`). Inspect `audio.mix` and `audio.list_emitters`
for output state. Unknown buses fail validation before a sound starts.

When the host replaces a bus layout, deleted saved snapshots leave the active stack
and edited active snapshots retarget their bus levels. Independent host-registered
snapshots survive; a surviving lower snapshot takes over when the top one is deleted.

Zero duration also snaps during active playback. For click-free live level changes,
request a nonzero fade; mute/unmute and voice pause/stop retain their existing declicking.

Live filter cutoffs follow edited or deleted active saved snapshots too; unchanged
cutoffs keep their fades. `errors.explain { code }` explains each voice-budget refusal
and suggests recovery.

<!-- example-calls (ADR-12468) -->
## Example calls

One minimal call per method on this page that is not already shown in a fence above:

```json
audio.voice_budget
```
