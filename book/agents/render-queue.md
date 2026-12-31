# Render queue (editor and headless CLI)

**Sequence ▸ Render Queue** opens the dockable **Render Queue** panel (`render_queue`) for batch-rendering multiple
sequences and saved `.render_job.ron` files in order (ADR-14896). Queues save as `.render_queue.ron`
(v1, `docs/formats/render-queue-ron.md`) and run either inside the editor or headless from the command
line with `regia render --queue` / `regia render --sequence`, sharing one job-resolution and
render-out pipeline so frames and frame hashes match across the panel, the CLI, and agents.

## The Render Queue panel

- **Working copy:** loading a `.render_queue.ron` populates an in-memory working copy. Edits stay
  unsaved until you explicitly click **Save** (or call `editor.render_queue_save`).
- **Undo:** adding, removing, reordering, duplicating, enabling/disabling, and editing overrides all
  push onto the editor's single global undo stack without marking the open level dirty. View state
  (selection, separate-process toggle, input fields) stays off the undo stack.
- **Adding jobs:** type a `.seq.ron` or `.render_job.ron` path and click **Add sequence** / **Add job**,
  or drag `.seq.ron` and `.render_job.ron` assets from the Content Browser into the queue area.
- **Overrides:** select any job row to override its display name, output folder (`out`), file name
  pattern (`path`, default `{take}/{take}`), format (`png`, `exr`, `raw`, `webm`, `ffv1`, `prores`,
  `dnxhr`), frame range (`start`, `end`, or **to the end**), resolution (`width`, `height`), frame
  rate (`fps`), and optional headless `level` path.
- **Execution:** **Render all** validates that at least one job is enabled and that no two enabled
  jobs collide on the same output folder, path pattern, and format; collisions refuse the batch
  before any frame renders. Enabled jobs then run sequentially, one at a time, reporting `queued`,
  `running` (frame count, elapsed time, and estimated remaining time), `done` (output folder and
  manifest), `failed` (named error code and message), or `cancelled`.
- **Failures and cancel:** a failed job records its error and lets the remaining jobs continue; the
  final summary lists all failures. **Cancel** (or `editor.cancel_task { id: "render_queue" }`) stops
  the active job at the next frame boundary, keeps whole frames already written on disk, and marks
  every remaining queued job `cancelled`.
- **In-process vs separate process:** in-process runs snapshot unsaved sequence edits from the
  Sequence Curves panel (leaving the saved file untouched). Separate-process mode requires saved
  assets and refuses to start—listing every unsaved asset—if the queue, open level, or any referenced
  sequence has unsaved edits. When launched, the separate child process streams bounded stdout,
  stderr, and frame progress back into each owning job row (including partial lines, per-job
  failures, and cancellation cleanup) without bleeding output across jobs or subsequent runs.
  `regia render --queue` prints `job N (name): <frame>/<frames> frames` when the output frame
  changes and flushes stdout after every status line, because a pipe is block-buffered. A child
  that exits without a `done`, `failed` or `cancelled` line for an open job marks that job failed.

## Agent methods

- `editor.render_queue_state` (read-only) returns `{ version, task, path, dirty, name, selected,
  separate_process, entries, run_state, jobs, summary, process_command, last_error }`.
- `editor.render_queue_edit { op, sequence?, job?, index?, to?, enabled?, name?, level?, overrides? }`
  (`edit_scene`) mutates the working copy as one global undo entry. Supported `op` values:
  - `add`: requires `sequence` (`.seq.ron`) or `job` (`.render_job.ron`); optional `name`, `enabled`,
    `level`, `overrides`.
  - `remove`: requires `index`.
  - `move`: requires `index` and `to`.
  - `duplicate`: requires `index`.
  - `set_enabled`: requires `index` and `enabled`.
  - `set_overrides`: requires `index`; optional `name`, `level`, and `overrides` (`{ out, path,
    format, start, end, width, height, fps, bindings }`).
  - `clear`: removes all entries.
  - `set_name`: requires `name`.
- `editor.render_queue_load { path }` (`edit_scene`) loads a project-relative `.render_queue.ron`
  into the working copy.
- `editor.render_queue_save { path? }` (`edit_scene`) writes the working copy atomically to `path`
  (or the currently loaded path).
- `editor.render_queue_start { separate_process?, dry_run? }` (`edit_scene`) validates and starts all
  enabled jobs in order. With `dry_run: true`, checks conflicts and unsaved assets without rendering.
- `editor.render_queue_cancel` (`edit_scene`) cancels the active queue run at the next frame boundary
  and marks remaining queued jobs cancelled.

```json
{"method": "editor.render_queue_edit", "params": {"op": "add", "sequence": "assets/cine/intro.seq.ron", "overrides": {"out": "renders/intro", "width": 1280, "height": 720, "fps": 24}}}
{"method": "editor.render_queue_save", "params": {"path": "assets/cine/batch.render_queue.ron"}}
{"method": "editor.render_queue_load", "params": {"path": "assets/cine/batch.render_queue.ron"}}
{"method": "editor.render_queue_start", "params": {}}
{"method": "editor.render_queue_state", "params": {}}
{"method": "editor.render_queue_cancel", "params": {}}
```

## Headless command line (`regia render`)

> Internal: this is the panel's separate process, not a host to build on. It does not draw the meshes a level names by
> `MeshSource`, and its output lines and exit codes may change. To render a camera path over a level from another
> program, use the [path-shot host](path-shot-host.md).

Run a single sequence or a saved queue document with no editor and no window:

```bash
regia render --project . --sequence assets/cine/intro.seq.ron \
  --out-dir renders/intro --format png --width 1280 --height 720 --fps 24 --start 0 --end 48

regia render --project . --queue assets/cine/batch.render_queue.ron
```

Options for `--sequence` and `--queue`:

- `--project <DIR>`: project root (default `.`).
- `--sequence <PATH>`: project-relative `.seq.ron` to render headless.
- `--queue <PATH>`: `.render_queue.ron` document to execute in order.
- `--level <PATH>`: optional project-relative `.level.ron` or `.level.d` loaded into the headless
  world (entries may also specify their own `level`).
- `--out-dir <DIR>`, `--format <FMT>`, `--start <N>`, `--end <N>`, `--width <PX>`, `--height <PX>`,
  `--fps <N>`, `--pattern <PAT>`: single-sequence overrides.
- `--dry-run`: validate conflicts and print the JSON plan without rendering.
- `--job-timeout-s <N>`: cancel a single job after `N` seconds (`0` disables the limit).

Standard output prints one status line per job (`queued`, `done`, `failed`, `cancelled`, or
`disabled`) followed by `queue summary: done=<d> failed=<f> cancelled=<c> disabled=<dis>`. Exit codes
match `regia render --job`: `0` (all enabled jobs succeeded), `2` (invalid file, empty queue, or
output conflict), `3` (one or more jobs failed), `4` (cancelled), `1` (host error).

## Errors

Refusals return `F0002` (`F0003` without an open project) with lowercase `data.reason`:

| Reason | When |
| --- | --- |
| `render_queue_no_project` | no project is open |
| `render_queue_bad_path` | path does not end in `.render_queue.ron` or escapes the project |
| `path_outside_project` | output folder or pattern is empty, absolute, or escapes the project |
| `render_queue_io` | reading or writing the queue file failed |
| `render_queue_version` | `.render_queue.ron` version is newer than supported (v1) |
| `render_queue_parse` | `.render_queue.ron` syntax error |
| `render_queue_invalid` | queue cap exceeded or entry field validation failed |
| `render_queue_bad_index` | entry index out of range |
| `render_queue_bad_sequence` | sequence path is missing, unreadable, or invalid `.seq.ron` |
| `render_queue_bad_job` | `.render_job.ron` path is missing, unreadable, or invalid |
| `render_queue_bad_format` | output format is not one of the supported formats |
| `render_queue_bad_range` | `end` is not greater than `start` |
| `render_queue_bad_size` | resolution outside `1..=16384` or fps outside `1..=1000` |
| `render_queue_output_error` | output directory could not be created |
| `render_queue_empty` | queue has no enabled jobs |
| `render_queue_busy` | another render-out or render queue is already running |
| `render_queue_output_conflict` | two enabled jobs target the same output folder, pattern, and format (`data.conflicts` lists them) |
| `render_queue_unsaved_assets` | separate-process mode requested while queue, level, or referenced sequences have unsaved edits (`data.unsaved` lists them) |
| `render_queue_no_gpu` | headless CLI could not acquire a Vulkan/GPU adapter |
| `render_queue_timeout` | headless CLI job exceeded the frame guard |
| `render_queue_spawn_failed` | separate-process render executable could not be spawned |
| `render_queue_process_failed` | separate-process child exited or could not be waited on before a queued job started, or a non-zero exit failed the running job. Exit 0 uses this code for jobs that were still queued |
| `render_queue_process_job_failed` | a job line had no usable reason code, or a running job was still open when the child exited 0 without a `done`, `failed` or `cancelled` line |
| `render_queue_process_lost` | active separate-process child handle was missing during tick |

To render one scene with a camera move instead of a sequence, see [headless scene render](scene-render.md).
