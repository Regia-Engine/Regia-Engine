# Headless scene render

Give Regia a scene, a camera move and output settings, and get frames or a video back, with no
editor and no window (ADR-16819). The same request works in three places: one command, a local URL
that a tool posts to, and an agent method in a running app. Frames, encoders and the manifest are
those of [render-out](render-out.md) and [render jobs](render-jobs.md). Guide topic:
`agent.guide {"topic": "scene_render"}`.

| Method | Params | Result |
|---|---|---|
| `render.scene` | `camera`, `scene?`, `name?`, `out?`, `output?`, `start?`, `end?`, `dry_run?` | The answer of [`render.out_job`](render-jobs.md): the started job and its `plan`, or with `dry_run` only the plan |

## Which one to use

| You want | Use |
|---|---|
| One render from a script | `regia render --camera MOVE --level SCENE`, or `--request FILE` |
| Many renders from another program | `regia render --serve` and its URL |
| The scene that is open in a running app or editor | `render.scene` |

`regia render --job` is different: it drives an app that already runs. `regia render --queue` and
`--sequence` render sequences ([render queue](render-queue.md)).

## The request

```json
{
  "scene": "assets/levels/room.level.ron",
  "camera": "assets/cine/flyover.shots.ron",
  "name": "flyover",
  "out": "renders/flyover",
  "output": { "width": 1920, "height": 1080, "fps": 30, "format": "png" },
  "start": 0,
  "end": 90
}
```

| Field | Default | Meaning |
|---|---|---|
| `scene` | see below | Project-relative `.level.ron` or `.level.d`. |
| `camera` | required | A project-relative `.shots.ron` file, or the shot sequence itself as an object ([camera paths](camera-paths.md)). An object without `version` is read as the current version. |
| `name` | `scene` | File stem of the frames or the video, and of the manifest: 1 to 64 letters, digits, `_`, `-` or `.`. |
| `out` | `renders/<name>` | Output folder, below the project, the temp folder or an `output_roots` entry. |
| `output` | 1920 × 1080, 30 fps, PNG | The `output` settings of a [render job](render-jobs.md): size, rate, `format`, `supersample`, `encode` and the rest. |
| `start`, `end` | the whole move | Frames of the move, from `start` up to and without `end`. |

- An unknown key is refused, so a misspelt setting never renders with a default.
- The command line uses `--level`, then the project's default level, when a request has no `scene`.
  The URL needs `scene`. `render.scene` renders the open scene.
- For a video set `"format": "webm"`: AV1, encoded in the process, no other program needed.

## The command

```sh
regia render --project . --level assets/levels/room.level.ron \
  --camera assets/cine/flyover.shots.ron --width 1280 --height 720 --fps 30 --out-dir renders/flyover
regia render --project . --camera assets/cine/flyover.shots.ron --format webm
regia render --project . --request flyover.json
regia render --project . --request flyover.json --dry-run
```

It prints the path of the manifest on stdout and its progress on stderr. `--dry-run` checks the
request, prints the plan as JSON and writes nothing. With `--camera` the name is the file's stem. With `--request`
everything but the scene comes from the file. `--job-timeout-s` stops a render that takes too long.

| Exit | Meaning |
|---|---|
| 0 | Done. |
| 1 | Another error, such as a project folder that does not exist. |
| 2 | The request was refused. Nothing was rendered. |
| 3 | The render failed. |
| 4 | The render was cancelled. |

## The URL

```sh
regia render --project . --serve                     # 127.0.0.1, any free port
regia render --project . --serve 127.0.0.1:7010      # a fixed port
```

The service writes `<project>/.regia/agent/render_http.json` when it listens:

```json
{ "url": "http://127.0.0.1:7010/v1/renders", "token_file": "…/render_http_token", "pid": 4242, "loopback": true }
```

Read the token from `token_file` and send it with every request:

```sh
AUTH="Authorization: Bearer $(cat .regia/agent/render_http_token)"
curl -s -H "$AUTH" -H 'Content-Type: application/json' -d @flyover.json http://127.0.0.1:7010/v1/renders
curl -s -H "$AUTH" http://127.0.0.1:7010/v1/renders/1
```

| Request | Answer |
|---|---|
| `POST /v1/renders` | 202 and the queued render |
| `GET /v1/renders` | `{ "renders": […] }`, oldest first |
| `GET /v1/renders/<id>` | One render |
| `GET /v1/renders/<id>/files/<name>` | The bytes of one of its files |
| `DELETE /v1/renders/<id>` | Cancels it: at once while it waits, at the next frame while it runs |

A render is `{ id, status, scene, name, out, frame, frames, url }`. `status` is `queued`, `running`,
`cancelling`, `done`, `failed` or `cancelled`. A `done` render has `files: [{ name, bytes, url }]`, with the
manifest last. A `failed` one has `error: { code, message }`.

- Renders run one at a time, in order, each in an app of its own. Up to 16 may wait.
- The service remembers the last 64 finished renders. Older files stay on disk.
- One request per connection.

### Who may call it

- The service listens on loopback. Any other address needs `--allow-remote`; the traffic is plain
  HTTP, so put it behind a tunnel or a TLS proxy.
- Every request needs the token. Each launch makes a new one unless `--token-file` names your own.
- A web page's `Origin` is refused unless it is a loopback one or named with `--allow-origin`.
- Starting and cancelling need the project's `edit_scene` permission. A read-only project can list renders and fetch files.
- A body may hold 1 MiB (`--max-body`). It is read after the token and the size are checked.
- The deadlines and the cap of 16 connections are the [transport limits](transport-limits.md): 10 s
  for the request head, 60 s for its body, 60 s to take the reply. A file is sent in 1 MiB parts, each
  with a deadline of its own.

## In a running app

`render.scene` renders the scene that is open and starts at once. Poll `render.out_progress` and stop with
`render.out_cancel`, as for a render job. It never opens another scene, because that would drop
unsaved changes: a `scene` that is not open is refused with `scene_not_open`.

## What is drawn

The command and the service draw a level's built-in shapes and its models with standard materials.
They cook the project's assets first when the level uses any. A scene that names something they cannot
load or draw fails and says what it is; there is no picture with a part missing.

Not drawn yet:

- skinned models, and materials that are not `.material.ron`: refused by name;
- streamed cells and baked lightmaps: left out.

`render.scene` draws what the running app draws.

## Errors

A refused request has one of these codes. The agent method answers `F0002` with the code in
`data.reason`, the URL answers 400 with it, and the command prints it and exits with 2.

| Code | When |
|---|---|
| `scene_render_invalid` | A field is missing, of the wrong type or out of range, or the frame range is empty. |
| `scene_render_unknown_key` | A key the request does not have; the message lists the known ones. |
| `scene_render_bad_camera` | The camera move does not parse or validate. |
| `scene_render_bad_output` | Render-out refuses the output settings. |
| `scene_render_not_found` | The scene, camera or request file cannot be read. |
| `path_outside_project` | A path leaves the project or, for `out`, the allowed roots. |
| `golden_path_denied` | `out` is a folder of golden images. |
| `media_encode_unavailable` | `webm` in a build without the encoder. |
| `scene_not_open` | `render.scene` only: `scene` is not the open one. |
| `unknown_aov`, `aov_format_unsupported` | `render.scene` only: the render job it starts refuses an `aovs` entry or the `aov_format`, as in [render-out](render-out.md). The request check normally refuses both first, with `scene_render_bad_output`. |

A render that started and failed (exit 3, status `failed`) has a render-out code or one of these:

| Code | When |
|---|---|
| `render_no_gpu` | No graphics adapter and no software Vulkan driver. |
| `scene_load_failed` | The scene file does not load. |
| `scene_missing_assets` | The scene names assets the project does not have. |
| `scene_mesh_not_found`, `scene_material_not_found` | A model or material is missing or does not cook. |
| `scene_mesh_unsupported`, `scene_material_unsupported` | A skinned model, or a material that is not a standard one. |
| `scene_cook_failed` | The project's assets could not be cooked. |
| `render_worker_stopped` | The render thread stopped before the render ended. |

The URL answers `{ "error": { "reason", "message" } }`. `reason` is a 400 code from above or one of these:

| Status | Code | When |
|---|---|---|
| 400 | `bad_json` | The body is not JSON. |
| 401 | `unauthorized` | No token, or a wrong one. |
| 403 | `origin_forbidden`, `host_forbidden` | A foreign web page, or a foreign `Host` on a loopback bind. |
| 403 | `permission_denied` | The project's permissions do not allow it. |
| 404 | `not_found`, `render_not_found`, `file_not_found` | No such path, render or file. |
| 405 | `method_not_allowed` | `Allow` names the methods. |
| 408 | `request_read_timeout` | The request did not arrive in time. |
| 409 | `output_busy` | A waiting or running render writes the same `out` and `name`, letter case ignored. |
| 413 | `body_too_large` | The body is over `--max-body`. |
| 400, 406, 411, 415, 431 | see [MCP over HTTP](mcp-http.md) | The request is not well-formed HTTP with a JSON body and a `Content-Length`. |
| 503 | `queue_full`, `too_many_connections`, `service_stopping` | Try again later. |

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`).

```json
render.scene {"camera": "cinematics/flyover.shots.ron", "name": "flyover", "output": {"width": 1280, "height": 720}, "dry_run": true}
```
