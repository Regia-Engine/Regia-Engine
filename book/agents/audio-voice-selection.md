# Parallel voice selection and culling

ADR-16274. The audio voice-selection/culling contract for many emitters heard by one listener.

`regia_audio::voice_selection` scores a batch of `VoiceRequest`s (vehicles, shots, one-shots and
loops) against a single listener and keeps the top `cap` voices that clear the audibility
threshold. Each request scores by priority first, then by the audible level folded from the
distance rolloff (`min_distance`/`max_distance` and the `RolloffCurve`), so a nearer emitter
ranks higher. Equal-distance, equal-priority ties break in submission order, so the selection
is deterministic.

- `select_serial(listener, requests, cap, threshold_gain)` is the reference: it scores on the
  calling thread.
- `select_parallel(listener, requests, cap, threshold_gain, workers)` scores a batch of more
  than 5000 requests in `workers` chunks on `regia_core::tasks::ComputePool`. A batch of 5000
  requests or fewer is scored on the calling thread. Either way it runs the *same* stable
  selection, so its `selected` indices match `select_serial` exactly.

Both return a `VoiceSelection` with the selected request indices (in request order) and a
`VoiceSelectionStats` of `candidates`, `active`, `culled`, `selection_only_ns`, `scored`,
`playing` and `stolen`. Their `onsets` stay empty: those two functions do not take clocks.
A host that retains a `SoundInstanceId` per request keeps the handle of every selected index
and drops the rest.

ADR-16443 adds the onset-aware pair used for recorded scenes of 64, 256 and 1024 candidates:

- `select_unbatched(listener, requests, clocks, cap, threshold_gain)` scores one request at a
  time and runs the full stable sort. It is the reference.
- `select_batched(...)` scores four requests before the next four, then keeps the same top-cap
  set with a partition instead of sorting the whole batch. The selected indices and each
  selected voice's onset sample match `select_unbatched`.

`clocks` lines up with `requests`. A missing clock is onset 0. The onset is
`round(max(cursor_secs, 0) * sample_rate)` (half away from zero). A non-finite cursor, a
non-finite product, a product past `u64::MAX`, or a zero rate is sample 0. `VoiceClock.playing`
does not change the onset; the caller uses it when it steps clocks between frames.

On the pure selector, `scored` equals `candidates` (every request is scored), `playing` equals
`active` (voices that kept a slot), and `stolen` is the audible voices that lost the cap.
Inaudible requests are culled and are not stolen. `culled` stays `candidates - active`.

`audio.voice_selection {}` reports the latest frame. When `Audio` has reconciled
(`VoiceFrameCounts.frame_ready`), `candidates`, `scored`, `playing` and `stolen` come from that
reconcile. Otherwise they come from a recorded `VoiceSelectionReport`. A world with neither
returns the counters zeroed and `ran: false`.

- `ran` — true after a reconcile or a recorded pass.
- `candidates` — voices or requests submitted.
- `scored` — voices scored. Reconcile scores every candidate.
- `playing` — audible voices that kept a slot, including virtual voices that will revive.
- `stolen` — on the mixer, real audible voices that lost their slot. On a report with no
  reconciled `Audio`, audible requests that lost the cap.
- `active` / `culled` — from the report when one is recorded; otherwise `playing` and
  `candidates - playing`.
- `selection_only_ns`, `cap`, `workers` — from the report. Zero when only a reconcile ran.

A host records a standalone pass by inserting a `VoiceSelectionReport` (from a `VoiceSelection`,
with the cap and worker count). The selection functions themselves are pure and do not require
the resource. A reconcile and a report in the same world: the four frame counts come from
`Audio`, and `active`, `culled`, `selection_only_ns`, `cap` and `workers` stay on the report.

## Determinism

The parallel and serial paths share one `stable_select`, so a test pins
`select_parallel(...) == select_serial(...)` for 500, 2000 and 5000 requests at caps 32, 64 and
128 with 2, 4 and 8 workers, plus equal-distance tie order, priority-over-distance and
inaudible culling. A second test pins `select_batched` against `select_unbatched` for recorded
scenes of 64, 256 and 1024 candidates at caps 8 and 32: the same selected indices and the same
onset sample on every selected voice. Only `selection_only_ns` is timing, and it is not part of
the contract.

## Serial cutover

Chunked scoring did not beat the serial loop at 500, 2000 or 5000 requests (five-run medians,
caps 32, 64 and 128, workers 2, 4 and 8, three sweeps). `select_parallel` therefore scores on
the calling thread for a batch of 5000 requests or fewer, and on the compute pool above that.
The selected indices do not change at that boundary.

<!-- example-calls (ADR-12468) -->
## Example call

```text
audio.voice_selection {}
```

A world with no recorded pass and no reconciled `Audio` returns `ran: false` and zero counters.
After a pass of 500 requests kept to a cap of 32 with 4 workers, the same call returns
`ran: true`, `candidates: 500`, `scored: 500`, `playing: 32`, `active: 32`, `culled: 468`,
`cap: 32`, `workers: 4`, and the measured `selection_only_ns`. `stolen` is the audible requests
that lost the cap.
