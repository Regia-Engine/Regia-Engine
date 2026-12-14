# Announcer line the simulation chose

ADR-8010. The simulation can choose which variation of an announcer bank plays. The audio
announcer then plays that clip. When the caller does not name an index, rotation still picks,
and it does not repeat one of the last two plays.

## Where it acts

`Audio::announce_line(bank, line_id)` indexes the bank registered with
`Audio::register_announcer_bank`. `Audio::announce(bank)` is unchanged: rotation picks.
Priority, the single low-priority queue slot and the Voice-bus duck are the same either way
([audio](../user-guide/audio.md)). An index outside the bank, or an unknown bank, is refused
before the priority decision, so a line that is already playing keeps going. A queued
low-priority line keeps the index and plays that clip when the channel frees. The index that
started is `Audio::announcer_line`: the bank id and the variation.

A sim-bridge route can name the same index. `Announcer(line: "score", line_id: Some(1))` plays
variation 1 of the bank `score`. A route that leaves `line_id` out still loads and still
rotates. See [sim bridge](../systems/sim-bridge.md).

## Method

- `audio.announce { bank, line_id? }`. `bank` is the bank id (at most 128 bytes). `line_id` is
  the zero-based variation. Omit it and rotation picks. Returns
  `{ outcome, bank, line_id, queued, playing_bank, playing_line_id }`.
  `outcome` is `started`, `preempted`, `queued` or `rejected`. `rejected` means the announcer
  is busy with something at least as important; that is a result, not an error. `line_id` in
  the result is the index the call asked for (`null` when it asked rotation to pick).
  `playing_line_id` is the variation that is up. Mutating; permission `play`.

```json
{"method": "audio.announce", "params": {"bank": "callout", "line_id": 1}}
{"method": "audio.announce", "params": {"bank": "callout"}}
```

## Errors

| Code | Meaning |
|---|---|
| `audio_announce_bad_params` | The parameters are not `{ bank, line_id? }`, `bank` is not a string, or `line_id` is not an integer |
| `audio_announce_no_audio` | The app has no `Audio` resource |
| `audio_announce_unknown_bank` | No announcer bank is registered under `bank` |
| `audio_announce_bad_line` | `line_id` is outside that bank; the line already playing stays |

Unknown keys are rejected. A negative `line_id`, or one that is not an integer, is
`audio_announce_bad_params`.

Optional pacing parameters `cooldown_ms` and `minimum_gap_ms` (unsigned 32-bit milliseconds) configure logical-line cooldown and inter-line silence on `audio.announce`; see [Announcer pacing](announcer-pacing.md). Timing and duplicate refusals report `outcome: "rejected"`.
