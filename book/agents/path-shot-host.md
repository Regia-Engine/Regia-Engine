# Path-shot host: render planned camera shots

To render a camera path over a level from a program, a script or a farm, start **one** process:

```sh
regia editor --headless --render-job assets/cine/path.render_job.ron --level assets/maps/arena.level.ron --project path/to/game
regia-editor --headless --render-job assets/cine/path.render_job.ron --level assets/maps/arena.level.ron --project path/to/game
```

It opens the level, renders the job, writes the shot files and the manifest, and exits with a code that says
how it went. This is the supported host for that task (ADR-16650): its flags, ready line, exit line, exit codes
and endpoint are kept stable. The other commands that take a camera path are internal, see
[below](#the-other-render-commands).

- `--render-job FILE`: a [`.render_job.ron`](render-jobs.md) in the project, by its project-relative path. Its
  `shots` file is the camera path; its `sequence` animates the level.
- `--level LEVEL`: the level to render, by its project-relative path. Without it the project's startup level is
  rendered; a project without one needs the flag, since there is nothing to draw (exit code 3).
- The other flags of the [headless editor](headless-editor.md) apply. `--render-job` needs `--headless`, and does not
  run with `--safe-mode`.

## A tiny job

`assets/cine/path.shots.ron`, a one-second slide (time in seconds, positions in meters):

```ron
(version: 3, name: "path", fps: 30.0, shots: [
    (name: "slide", duration: 1.0, camera: (
        path: (interp: Linear, keys: [
            (time: 0.0, position: (0.0, 0.0, 4.0)),
            (time: 1.0, position: (40.0, 0.0, 4.0)),
        ], look_at: Track([
            (time: 0.0, position: (0.0, 0.0, 0.0)),
            (time: 1.0, position: (40.0, 0.0, 0.0)),
        ])),
        fov: [(time: 0.0, value: 40.0)])),
])
```

`assets/cine/path.render_job.ron`, four frames of it:

```ron
(version: 2, name: "path", shots: Some("assets/cine/path.shots.ron"),
    out: "renders", output: (width: Some(48), height: Some(32), fps: Some(4), hud: Some(false)),
    takes: [(name: "all", range: Whole)])
```

The run writes `renders/all/all_000000.png` to `all_000003.png` and the manifest.

## The ready line

The first JSON line on stdout, printed once the agent server listens and before the level opens:

```json
{"event":"ready","pid":4242,"endpoint":"/p/.regia/agent/endpoint.json","url":"ws://127.0.0.1:41234","project":"/p","adapter":{"name":"llvmpipe (LLVM 19.1.7, 256 bits)","backend":"vulkan","device_type":"cpu"}}
```

Read stdout line by line, parse the lines that start with `{`, and ignore keys you do not know. `adapter` is `null`
when there is no GPU; the run then ends with exit code 5. A process that ends without a ready line did not start:
its exit code is 1, or 2 for bad flags or a project that does not open, and stderr says why.

## The exit line and the exit codes

The last JSON line on stdout:

```json
{"event":"exit","cause":"render_job","frames":9,"saved":[],"failed":[],"autosaved":null,"status":0,"render":{"file":"assets/cine/path.render_job.ron","level":"assets/maps/arena.level.ron","job":1,"status":"done","code":null,"message":null,"hint":null,"frames":4,"written":4,"manifest":"renders/path_render_out.json"}}
```

`render.status` is `done`, `cancelled`, `failed` or `refused`. `render.frames` is the length of the timeline,
`render.written` the number of shot frames written over all takes, `render.manifest` the manifest's path (`null`
when nothing started). `render.code`, `message` and `hint` name the problem when the status is not `done`.

| Exit code | Meaning | `render.code` |
|---|---|---|
| 0 | Done: every frame of every take is written. | `null` |
| 1 | The host did not start (no editor binary, a failure before the ready line). | no exit line |
| 2 | Bad input: the flags, the project, the level or the job. Nothing was rendered. | `level_not_found`, `level_unreadable`, `no_project`, `render_job_no_camera`, or a [job error](render-jobs.md#error-codes) |
| 3 | The render failed, or its output could not be created. Frames already written stay. | `render_failed`, or the refusal's code |
| 4 | Cancelled: `render.out_cancel`, `agent.shutdown`, a signal, `--exit-after-frames`. The manifest lists the frames written. | `render_cancelled` |
| 5 | No GPU adapter (or `--no-gpu`), or the GPU was lost during the render. | `editor_headless`, `device_lost` |

A process that crashed or was killed has another code (on Unix a signal, which has none) and prints no exit line.

`render_job_no_camera`: the job has no `shots` and the level has no `Camera` entity, so there is nothing to render
from; or the job's `camera` names an entity that is no window camera. A job with `shots` needs no camera in the
level: the host adds one for the run.

A job can name the level camera to use (`camera`), a fixed exposure (`exposure_ev`) and protocol calls to make
first (`setup`), so the host needs no client beside it: see
[render jobs](render-jobs.md#the-camera-the-exposure-and-setup-calls-v5-adr-17263).

## Talking to it while it renders

The host advertises its agent endpoint like every running app ([protocol.md](protocol.md#connecting)):
`<project>/.regia/agent/endpoint.json` with the `token` file beside it, or the folder `REGIA_AGENT_DIR` names. The
ready line's `endpoint` is that file. The file goes when the process exits.

```sh
regia agent call render.out_progress '{}' --project path/to/game   # frame, frames, status, takes
regia agent call render.out_cancel '{}' --project path/to/game     # exit code 4
```

To render several jobs, start the host once per job, or start `regia editor --headless` without `--render-job` and
drive it with `editor.open_level`, `render.out_job`, `render.out_progress` and `agent.shutdown`.

## Limits

- The host saves nothing: no level, no autosave, no view state. Edits an agent makes during the render are dropped
  unless it saves them itself.
- The level needs something to draw: a mesh or a `Terrain`. A level without either fails with exit code 3 and the
  message `nothing to capture offscreen`.
- Meshes draw at their highest level of detail.
- `{date}` in a job's paths is refused with `render_job_no_date`: the host passes no date, so that two runs of a job
  write the same files.
- Hides made in the editor (H, isolate) do not apply to meshes. `Visibility: Hidden` and unloaded layers do.

## The other render commands

Both stay for their own tasks. They are internal as path-shot hosts: they print no ready line, and their output and
exit codes may change.

| Command | What it is for | Why it is not the host |
|---|---|---|
| `regia render --sequence FILE`, `--queue FILE` | The [Render Queue](render-queue.md) panel's separate process. | It has no editor, so it does not draw the meshes a level names by `MeshSource`. |
| `regia render --job FILE` | Sends a [job](render-jobs.md) to an app that already runs; draws `product` jobs itself. | It starts no app, so it opens no level and has no endpoint. |
