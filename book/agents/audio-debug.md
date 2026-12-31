# Audio session analysis (agents)

The editor's **Audio Mixer** dock has a **Session analysis** section (ADR-13425) for listening tests: while
**Capture** is on it records when each voice starts and stops on a timeline you can scrub, mutes or solos the
voices a text filter selects, and shows the final mix as an oscilloscope, a band spectrum and a loudness history.
While you play in the editor it analyzes the play world's mixer; otherwise the edit world's, when it has one. The
section never edits the project: the session, the filter and the cursor are view state, so nothing here is an undo
step, and its mutes never change an authored volume.

## What it records

- **Events.** While capture is on, `regia_audio::Audio` records every voice start and stop directly at the voice
  registry (`Audio::set_voice_event_log` / `Audio::drain_voice_events`) in a bounded FIFO ring
  (`VOICE_EVENT_LOG_CAP`, 4096 events, zero cost when capture is off), and the editor drains it each frame in exact
  order of host observation. The editor timestamps drained events together at the current pump time. Voices already
  playing when capture starts are logged as starts at `0.0` s. Short-lived voices that
  start and finish between two editor frames are still captured with both `start` and `stop`. The panel log keeps the
  newest 4096 events; `events_total` counts every event of the session (including overflows) and `dropped_events`
  counts events dropped by the bounded source ring if the editor fell behind (ADR-16590).
- **Live voices.** Each voice's kind (`one_shot`, `emitter`, `music`, `announcer`, `voice_chat`, `patch_layer`, `protected_speech`), bus, cue, label, volume, whether it is
  real or virtual, its age, whether the filter matches it and whether the section has muted it.
- **Final mix.** The mixer's analysis tap (`Audio::set_analysis_tap`) copies the master output, after the limiter,
  into a ring the editor drains each frame (mono, the average of both channels). The oscilloscope shows the newest
  1024 samples; the spectrum transforms the same block with a Hann window and a radix-2 FFT and shows 48 log-spaced
  bands from 20 Hz to Nyquist, each band the loudest bin it covers, in dBFS of a sine's amplitude. If the editor
  falls behind and the ring fills, the tap drops incoming samples and `dropped_samples` counts them.
- **Loudness.** The program meter (EBU R128, [Program loudness](audio-program-loudness.md)) is read each frame; a
  history point (momentary and short-term LUFS) is kept every 0.1 s for the last minute. Capture turns the program
  meter on if it was off and turns it off again when capture stops.

## Filter, mute and solo

The filter is whitespace-separated terms. A voice matches when any term appears, ASCII case-insensitive, in its
label, bus, cue or kind; an empty filter matches every voice. **All sound** only highlights matches; **Mute
matches** silences them; **Solo matches** silences every voice that does not match. The silencing is a debug mute in
`regia_audio` (`Audio::set_voice_debug_mute`): the voice keeps running at its authored volume underneath, a game's own
volume changes and fades still apply, and lifting the mute brings it back at that volume. New voices that match are
muted the frame they appear. Turning capture off, or leaving the world for play, lifts every mute the section set.

## Timeline and cursor

The timeline marks starts above its middle and stops below. Click or drag it (or use the **Cursor** slider) to put
the cursor on a session second; the **Live voices** list then shows the voices alive at that second, rebuilt from the
log. **Live** returns to following the newest frame. **Clear** drops the retained session immediately, including when capture is off. The next capture update starts a
new clock.

Keyboard: Tab reaches **Capture**, **Clear**, the filter, the three mode buttons, the cursor slider and **Live**;
Space toggles and presses; ArrowLeft and ArrowRight step the slider. The timeline itself is the mouse route of the
slider. Controls follow `appearance.ui_scale`.

## Methods

| Method | Params | Result |
|---|---|---|
| `editor.audio_debug_get` | `events?` (newest events to return, default 200, at most 4096), `at?` (session second for `alive_at`, default the cursor) | the session state below |
| `editor.audio_debug_set` | `capture?`, `filter?` (at most 256 bytes), `mode?` (`off`, `mute`, `solo`), `cursor_secs?` (a number scrubs, `null` follows live), `clear?` | the session state below, with no events |

The session state: `{ capture, source, now_secs, cursor_secs, filter, mode, sample_rate, dropped_samples, voices: [{
id, kind, bus, cue, label, volume_db, real, age_secs, debug_muted, matches }], muted_voices, events_total,
dropped_events, events: [{ t, kind, voice, voice_kind, bus, cue, label }], alive_at: { t, voices } | null, scope: {
samples, peak, rms }, spectrum: [{ hz, db }], loudness: { momentary_lufs, short_term_lufs, integrated_lufs,
true_peak_db, history: [[t, momentary, short_term]] } }`. `source` is `play`, `edit` or `none` (no mixer). A loudness
figure that is silent reads `null`. Outside play both methods analyze the edit world before they answer; while playing
the editor frame does it.

```json
{ "method": "editor.audio_debug_set", "params": { "capture": true, "filter": "footstep", "mode": "solo" } }
→ { "capture": true, "source": "edit", "mode": "solo", "filter": "footstep", "events_total": 2, "muted_voices": [7] }
```

```json
{ "method": "editor.audio_debug_get", "params": { "events": 20 } }
→ { "source": "edit", "now_secs": 3.2, "events_total": 2,
    "events": [ { "t": 0.0, "kind": "start", "voice": 7, "voice_kind": "one_shot", "bus": "Music", "cue": null, "label": "theme" } ],
    "spectrum": [ { "hz": 21.5, "db": -120.0 } ], "alive_at": null }
```

Check it: start two looping sounds on different buses, `editor.audio_debug_set { capture: true, filter: "music",
mode: "solo" }`, wait a few frames, then `editor.audio_debug_get`: the voice on the other bus reads `debug_muted:
true`, the loudest `spectrum` band sits near the music voice's pitch, and `editor.audio_debug_set { capture: false }`
lifts the mute.

Errors (`data.reason`, with `data.hint` pointing here):

| Code | When |
|---|---|
| `audio_debug_bad_mode` | `mode` is not `off`, `mute` or `solo`. |
| `audio_debug_bad_value` | `events` is not a whole number, `filter` is not a string or is longer than 256 bytes, or `cursor_secs` is negative or not a number. |

Tests: `cargo test -p regia_editor --lib audio_debug_panel` (`event_diff_logs_starts_and_stops_in_id_order`,
`filter_matches_any_term_in_label_bus_cue_or_kind`, `spectrum_puts_a_sine_in_its_band_at_its_level`,
`capture_logs_voices_solos_the_filter_and_feeds_scope_spectrum_and_loudness`,
`agent_set_and_get_drive_the_session`, `section_draws_with_and_without_a_session`,
`clear_while_capture_is_off_discards_history_and_restarts_once`) and `cargo test -p regia_audio
--test audio_debug`.
