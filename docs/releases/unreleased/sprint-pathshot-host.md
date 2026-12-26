# Regia Engine v0.9: one supported host for path shots

## New

- `regia editor --headless --render-job FILE [--level LEVEL]` renders a `.render_job.ron` over a level and exits. It is
  the supported process for rendering planned camera shots: a ready line, an exit line with a `render` block, the usual
  agent endpoint, and exit codes 0 done, 1 not started, 2 bad input, 3 render failed, 4 cancelled, 5 no GPU
  (ADR-16650, proposed; `book/agents/path-shot-host.md`).

## Fixed

- A render-out job in the editor, Sequence > Render movie included, draws the open level at the job's camera on every
  frame. It drew the frame a viewport had extracted last, or failed when there was none.
- A headless editor no longer removes the endpoint file of another app that started in the same project after it.

## Changed

- `regia render --sequence`, `--queue` and `--job` are documented as internal. They work as before.

## Upgrade

- Rust: `regia_editor::headless::HeadlessOptions` has a new field `render_job`. `regia_cli::commands::editor::EditorArgs` has new fields `render_job` and `level`. A struct literal of either type must name the new fields. `ExitCause` stays private to the editor crate, so an external match does not see `RenderJob`.
- Scripts that start `regia render` to draw a camera path over a level should move to the new command.

## Known issues

- Rendering needs a GPU adapter. Without one the command exits with code 5 and writes no frames.
