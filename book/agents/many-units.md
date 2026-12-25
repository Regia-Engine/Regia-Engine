# Many units: transforms and audio (agents)

A scene with hundreds of moving units, each a root with a few child parts that fire sounds, puts
two costs on every frame: transform propagation and the audio start path. This page covers the
settings that bound both and the readouts an agent checks them with (ADR-16076).

## Transform propagation

`propagate_transforms` recomputes only the subtrees of roots that changed. The default walk is
serial; on the measured hosts it beats the parallel walk at army sizes, because the dirty scan and
the write-back stay on the calling thread.

### Parallel transform propagation

`PropagationParallelConfig { min_dirty_roots, min_nodes, max_workers }` opts in to the batched walk,
with the same output at any worker count. The default resource walks serially. See
[Transform propagation](transform-propagation.md) for the settings and how to measure.

`play.get_diagnostics` `propagation` carries three more keys next to the counters:

| Key | Meaning |
|---|---|
| `parallel` | Whether the last walk fanned out across the compute pool. |
| `workers` | Workers the last walk used, the calling thread included. |
| `dirty_roots` | Dirty roots the last walk descended from. |

## Audio start path

Three rules keep a burst of sound starts cheap:

- **Inaudible positional plays make no voice.** A cue played `At` a position, and a one-shot started
  at a position, is dropped before any voice or instance exists when the listener is beyond the
  emitter's `max_distance` with full spatial blend, and no ground path can reach the listener. A
  partly flat emitter (`spatial_blend < 1`) is never culled by distance. The play returns `None`.
- **Positional cue plays have a start limit per tick.** At most `DEFAULT_CUE_STARTS_PER_TICK` (8)
  plays of one cue start per audio tick when they are placed `At` a position or `On` an entity;
  the rest return `None`. Flat plays have no default limit. `Audio::set_cue_starts_per_tick(name,
  limit)` overrides one cue for every placement (`None` is unlimited),
  `clear_cue_starts_per_tick` removes the override and `set_default_cue_starts_per_tick` changes the
  default.
- **The budget check is bounded.** A start only searches for a victim when the real-voice bound is
  over `voice_limit`, and the tick's reconcile selects the kept voices without sorting all of them,
  so its cost follows the voices that change, not the number of voices requested.

Which plays start and which voices stay real are deterministic for the same calls in the same
order.

`audio.voice_budget` returns `stats` (also `Audio::voice_budget_stats`, a `VoiceStats`):

```json
audio.voice_budget {}
→ { "limit": 64, "started": null, "voices": [ ... ],
    "stats": { "real": 64, "virtual": 152, "culled_inaudible": 310, "rate_limited": 42,
               "budget_scans": 0, "cue_starts_per_tick": 8 } }
```

| Key | Meaning |
|---|---|
| `real`, `virtual` | Live voices with and without an output instance. |
| `culled_inaudible` | Positional plays dropped as inaudible since start-up. |
| `rate_limited` | Cue plays the start limit refused since start-up. |
| `budget_scans` | Starts that searched the whole budget for a victim since start-up. |
| `cue_starts_per_tick` | The default positional start limit, `null` when unlimited. |

The counters are cumulative and do not depend on timing, so a test can read them before and after
a burst and assert the difference.

## Benches

`cargo run --release -p regia_scene --example propagate_army -- 800 240` times propagation for 800
units of three parts at 1, 2, 4, 8 and pool-sized worker bounds in both modes.
`cargo run --release -p regia_audio --example audio_army -- 200 240 6` times 200 units with
looping engines firing weapon and impact cues and prints `VoiceStats`.
