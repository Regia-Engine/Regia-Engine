# Find the first divergent tick in a saved simulation

Use `sim.resim` (MCP tool `sim_resim`) to run a game's Strict step on a private copy
of a checkpoint. The live world and the playback cursor stay where they are. This
method reads a deterministic input log written by `regia_detsim::replay::InputLog::encode`.
For rows already in a running world, use [sim.desync_rows](desync-hash-ecs.md).

## Run a check

Run `cargo run -p regia_agent --example resim` for a headless example. It changes one
order in a saved arena match and checks that the result names `units` at tick 17.

Save the state **before** tick T with `state::snapshot(&sim, T)`. Carry it in the log
with `set_start_snapshot`, or save it separately. Record each tick with
`replay::step_recorded(&mut sim, inputs, &mut log, true)` to keep its system hashes.

```json
sim.resim {"path":"saved/session.detlog","window_ticks":600}
sim.resim {"path":"saved/session.detlog","snapshot":"saved/at-1200.snap","ring":"saved/session.ring","window_ticks":120}
```

The second call compares ticks 1200 through 1319 when those inputs exist. The snapshot
supplies the start tick, so pass a checkpoint at any tick in the log. The first input
used is the one at that tick. The method stops at the earliest difference, the end of
the log or the tick limit, whichever comes first.

| Parameter | Meaning |
|---|---|
| `path` | Saved input log. The host looks up its simulator by the recorded state tag. |
| `window_ticks` | Maximum number of steps, an integer from 1 through 10,000. |
| `snapshot` | Optional framed state. Overrides the checkpoint carried by the log. |
| `ring` | Optional bytes from `state::to_bytes(&ring)` for a `SystemRing<N>` captured after the steps. When supplied, this is the reference for every tick. |

The method requires the `assets` permission. All three paths follow the
[replay read rules](safety.md). Relative paths start at
the project root. Absolute paths must stay inside the project, the system temp directory,
an output root or a configured replay root. Use regular files of at most 64 MiB each.

A ring retains up to 240 ticks. Save a ring from the same run and with the same system
order as the log. Save only complete folds, since the ring codec omits diagnostic flags
and raw float words. For a longer window, omit `ring` and record system words at every
tick. A sparse log needs a covering ring to locate the **first** difference.

## Interpret the result

If the second call finds a change at tick 1213, `passed` is false, `start_tick` is 1200,
`ticks_run` is 14 and `last_agreed` is 1212. `first_diverging_tick` is 1213. `system`
names the first differing system in registration order. `systems` lists all systems
that differ there. `desync_report` shows the recorded and recomputed words in hex.
When the first step differs, `last_agreed` is null.

On success, `passed` is true, `systems` is empty, and `first_diverging_tick`, `system`
and `desync_report` are null. Check `ticks_run` before inferring how much of the log
agreed. The comparison covers canonical per-system folds. A game-specific wire checksum
can cover other fields. Games that override `DetInputSim::system_hashes` with different
words should pass a ring populated by `SystemRing::record` after each live step.

## Connect the game's step

The host can replay the built-in AI arena. To enable a game, register its
`DetInputSim<N>` implementation in the agent world. The simulator's step must follow
the same Strict rules and use the same system order as the recording.

<!-- ignore-reason: the game supplies GameSim, its system count and the agent world -->
```rust,ignore
use regia_agent::ResimHooks;
use regia_detsim::replay::ReplayHook;

let mut hooks = ResimHooks::default();
hooks.0.register(Box::new(ReplayHook::<GameSim, 2>::new()))?;
world.insert_resource(hooks);
```

The Rust callback API lets a game inspect each state as it steps. A saved log is
decoded once. The hook borrows its inputs and compares the recorded ring in place.

<!-- ignore-reason: the game supplies its Strict step, checkpoint, input log and recorded ring -->
```rust,ignore
use regia_detsim::replay::Resim;

let report = Resim { window_ticks: 120 }.run(
    &checkpoint, &log, Some(&ring),
    |sim: &mut GameSim, inputs| sim.strict_step(inputs),
)?;
if let Some(first) = report.systems.first() {
    println!("tick {} changed in {}", first.first_tick, first.system);
}
```

For an offline tool that already has a `DesyncReplayRegistry`, look up the hook by
the input log's tag and call `DesyncReplay::resim` with the saved bytes. A hook that
only implements whole-log playback returns `unsupported_resim`. The method never
falls back to replaying the prefix before the checkpoint.

## Errors

A refused check gives no agreement verdict. The method reports invalid parameters as
`F0002`. For file and simulation errors inspect `data.reason` and the message for
the path or tick.

| Code | Action |
|---|---|
| `F0002` | Supply the required paths and a positive integer tick count in range. |
| `path_outside_project`, `resim_read` | Check the allowed roots, file type, size and read access. |
| `unknown_sim`, `unsupported_resim`, `wrong_sim`, `system_count` | Load a matching game build and register its replay hook. |
| `no_snapshot`, `bad_window`, `tick_gap`, `seat_order` | Use a checkpoint within the log and contiguous inputs in seat order. |
| `missing_hashes`, `partial_hashes` | Supply complete system folds for the window. Check for ring eviction or a failed serializer. |
| `truncated`, `length_limit`, `bad_version`, `bad_tag`, `trailing_bytes`, `bad_value`, `bad_hash` | Check the recording bytes, codec version and read limits. |
