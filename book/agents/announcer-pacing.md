# Announcer pacing

ADR-11295. `audio.announce` accepts optional `cooldown_ms` and `minimum_gap_ms` (unsigned 32-bit milliseconds). Parameters configure pacing and then request the line as usual. No parameters means keep current settings. Defaults are zero.

For example `audio.announce {"bank":"callout","line_id":0,"cooldown_ms":2500,"minimum_gap_ms":200}` configures a 2.5-second cooldown shared by the bank's interchangeable variations and 200 milliseconds of silence after completed lines. A successful playback start begins the logical line's cooldown. Rejected, queued or failed starts do not consume it. A request for the playing or queued bank is rejected, including a different variation. Priority interrupts of active lines remain immediate; an idle channel in its gap rejects new requests. The existing low-priority queue retains its chosen index and waits for the gap/cooldown in `Audio::tick`. Ducking releases during silence.

Results retain `outcome`, `bank`, `line_id`, `queued`, `playing_bank` and `playing_line_id`; they add `cooldown_ms` for the requested bank, configured `minimum_gap_ms` and `gap_remaining_ms`. Timing/busy refusals are `outcome: "rejected"`, not protocol errors. Invalid pacing types, negative values, fractional values and values above u32 are `audio_announce_bad_params`. Existing missing audio/bank/index codes are documented in [Announcer lines](audio-announcer.md).

Rust hosts use `Audio::set_announcer_line_cooldown`, `set_announcer_minimum_gap` and `announcer_pacing`. Pure `Announcer` exposes equivalent setters plus `advance` for deterministic steps; no wall clock is read. Invalid/nonpositive pacing steps are ignored. Settings live in memory; no sound/bank content format changes.

Tests: `regia_audio --test announcer_pacing`, `regia_agent --lib audio_announce`. No real output device is needed.

`play.wait_until` and `play.expect` accept `resource: "Announcer"`, exposing `playing_bank`, `playing_line_id`, `queued`, `minimum_gap_ms` and `gap_remaining_ms`. Host-configured durations beyond the u64 millisecond range saturate on protocol readback. The protocol integration test is `regia_agent --test input_audio_protocol`.

After a successful callout request, `play.expect` can verify playback state:

```json
{"assertions":[{"name":"callout started","condition":{"resource":"Announcer","path":"playing_bank","op":"eq","value":"callout"}}]}
```

The assertion reports a failure if the request was rejected, so check the announce result before waiting for a line that was never admitted.
