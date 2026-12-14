# Editor soak and monkey run (`cargo xtask editor-soak`)

ADR-11339. Code: `crates/regia_editor/tests/editor_soak.rs`, `crates/regia_editor/tests/monkey.rs`,
`xtask/src/editor_soak.rs`.

The M18 stability check for the editor has two blocks, and each block reports its own crash counter:

| Block | What runs | Input |
|---|---|---|
| 1. Editor soak | `tests/editor_soak.rs` | One fixed input script, replayed for many iterations |
| 2. Monkey run | `tests/monkey.rs` (ADR-3290, [Monkey test](editor.md#monkey-test-replaying-a-failure)) | Random input from deterministic seeds |

Both are test tools. They change no editor behavior and add no agent method: the script calls the editor's own `editor.*`
methods (`editor.spawn`, `editor.set_transform`, `editor.duplicate`, `editor.select`, `editor.undo`, `editor.redo`,
`editor.save_level`) and sends the rest as window input.

```text
cargo xtask editor-soak                                    # both blocks: 200 iterations, 50 seeds x 5,000 steps
cargo xtask editor-soak --iterations 20 --monkey-seeds 4 --monkey-steps 300
cargo xtask editor-soak --only soak                        # one block
cargo test -p regia_editor --test editor_soak              # block 1 at the gate size (with its planted-fault checks)
cargo test -p regia_editor --release --test editor_soak -- --iterations 200
cargo test -p regia_editor --test editor_soak -- --iterations 3 --plant panic@1
```

## Block 1: the fixed script

Each iteration runs the same `SCRIPT` table over the editor shell, drawing real egui frames in the editor binary's
per-frame order. One iteration:

1. Every built-in panel comes forward and draws.
2. `editor.spawn` creates "Soak Rock" and "Soak Lamp" (the lamp under the rock).
3. A click on the rock's Outliner row selects it; the Inspector draws it.
4. `editor.set_transform` moves, turns and scales it; F, E, R and W in the viewport frame it and cycle the gizmo modes.
5. `editor.duplicate` copies it with its child; the copy is selected and the Delete key in the Outliner deletes it.
6. Ctrl+Z and Ctrl+Y undo and redo the delete, then `editor.undo` and `editor.redo` do the same.
7. The lamp is selected and renamed in place: F2, Ctrl+A, typing "Soak Lamp Renamed", Enter.
8. The toolbar's Play runs for 30 frames, Stop ends it.
9. `editor.save_level` saves `assets/levels/soak.level.ron`; the window shrinks to 640x480 and back.

Count and state steps check that each edit did what it should (for example two "Soak Rock" entities after the duplicate
and one after the Delete key, the bound rock selected after the Outliner click, and the rock's `Transform.translation`
updated after `editor.set_transform`), so an edit that silently stopped working fails the soak instead of passing it.

After every step: no panic, every `Transform` and `GlobalTransform` of the edit and play worlds finite, the undo and
redo stacks within their cap, no egui ID clash warning. At the end of every iteration the soak undoes back to the
iteration's start and checks:

- the scene snapshot is the same text as at the iteration's start (snapshot or serialization errors fail the check);
- the level saved from that restored scene is byte-identical to the one the first iteration saved;
- the edit world has as many live entities as after the first iteration (nothing grows per iteration).

## Counters

The result line is the same shape for both blocks:

```text
editor-soak: result: crashes=0 invariant_failures=0 iterations=200 clean=200 steps=... frames=... restarts=0
monkey: result: crashes=0 invariant_failures=0 runs=50 steps=5000 total_steps=250000
monkey: result: crashes=0 invariant_failures=0 runs=9 total_steps=1980
```

- `crashes`: block 1 counts steps that panicked (and an editor that panicked or failed while it was being built). The
  soak does not stop at a crash: it abandons the iteration, builds a fresh editor (a user restarting it) and runs the
  next iteration, so the counter counts every crash the script reaches. Block 2 counts seeds whose run ended in a panic.
- `invariant_failures`: failed checks (block 1 also counts a missing click target, a failed method call, a count or
  selection/transform check that does not hold, and a cleanup failure if autosave writes stay in flight or a temp folder
  remains). Block 2 prints `total_steps=` for the sum of steps actually run, and prints `steps=` only when every run
  executed that same step count.

A block passes when its process exits 0 and its result line says `crashes=0 invariant_failures=0`.

The gate run of block 1 (`cargo test -p regia_editor --test editor_soak`, no arguments) first proves the counter
counts: a panic planted in iteration 0 of a two-iteration run must give exactly one crash with iteration 1 clean, and a
NaN `Transform` planted the same way exactly one invariant failure. Then it runs three iterations.

## `cargo xtask editor-soak`

Runs block 1 and then block 2 in release builds, each in its own process, and always runs block 2 whatever block 1
did. It writes `summary.md` (one row per block: verdict, crashes, invariant failures, exit code, command),
`result.json`, `soak.log` and `monkey.log` under `target/editor-soak/<UTC time>/`, and exits 0 only when both blocks
passed.

| Flag | Meaning |
|---|---|
| `--iterations <n>` | Block 1's iterations (default 200). |
| `--monkey-seeds <n>` | Block 2's seeds, counted from `--first-seed` (default 50). |
| `--monkey-steps <n>` | Block 2's steps per seed (default 5000). |
| `--first-seed <seed>` | Block 2's first seed (decimal or `0x` hex). |
| `--only soak\|monkey` | Run one block. |
| `--debug` | Dev profile instead of release. |
| `--out <dir>` | Output folder. |

Selected block sizes must be nonzero. Contiguous monkey seed ranges whose exclusive end overflows `u64` are rejected
before either block starts; invalid requests cannot produce an empty zero-crash proof. Arguments belonging to a block
excluded by `--only` are not used.

Verdicts per block: `PASS`; `FAIL` (a counter is not 0, or the process exited non-zero or by a signal); `NO RESULT`
(the block printed no result line; a failure too, never a silent pass).

## Reading a failure

Block 1 prints each failure with its iteration, script step, kind and the kept project folder:

```text
editor-soak: iteration 7 step 23: CRASH Key { panel: Outliner, key: Delete, modifiers: ... }: panic: ...
  project: /tmp/regia-test-.../editor-soak-...
  replay: cargo test -p regia_editor --test editor_soak -- --iterations 8
```

The script is fixed, so `--iterations <iteration + 1>` reaches the same step again. Block 2's failures print the seed,
the step, the last 40 actions and the replay command (see [Monkey test](editor.md#monkey-test-replaying-a-failure)).
