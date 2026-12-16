# Feedback bundles (`feedback.capture`, `feedback.list`)

A feedback bundle is one `.zip` in the game's feedback folder (`user://feedback`, for example
`~/.local/share/RegiaEngine/<game>/feedback/` on Linux). On Windows it is the non-roaming
`%LOCALAPPDATA%\RegiaEngine\<game>\feedback\`, so crash minidumps stay on the machine (ADR-525). The player writes one from the in-game prompt. The panic hook writes one
automatically, without a screenshot. An agent writes one with `feedback.capture`. All three
have the same parts, so a bug a player reports can be read the same way as one an agent
captures. The engine uploads nothing (see [Feedback and bug reports](../user-guide/feedback.md)).

## Capture a bundle

```json
{ "jsonrpc": "2.0", "id": 1, "method": "feedback.capture",
  "params": { "category": "visual", "note": "hull flickers at the gate", "screenshot": true } }
```

`category` is `bug`, `performance`, `visual` or `other` (default `other`). With `screenshot`
true (the default) the bundle holds the next presented frame. `timeout_ms` (default 30000) is the
answer deadline; the connection waits that long plus a 5 s grace. The reply arrives once the file is
written, which is about one frame plus the PNG encode on a worker thread:

```json
{ "name": "feedback-2026-10-11_14-02-31-visual.zip",
  "path": "/home/p/.local/share/RegiaEngine/partner/feedback/feedback-2026-10-11_14-02-31-visual.zip",
  "bytes": 2481152, "category": "visual",
  "entries": ["feedback.json", "note.txt", "screenshot.png", "frame_times.csv", "hitch_report.txt",
              "system.txt", "settings.ron", "render_problems.txt", "log_tail.txt", "build_info.json",
              "host.json"] }
```

The reply also has `parts`: what the bundle holds of the game's own files (see below).

A crash bundle (`-crash.zip`) has no `screenshot.png`. It adds `crash.txt`, which holds the
panic message, location, thread and backtrace.

## The game's logs, crashes, replay and content list

A game that set `FeedbackHost::set_files` (see
[Feedback and bug reports](../user-guide/feedback.md#attach-logs-crashes-a-replay-and-the-content-list))
gets its newest log files as `logs/<name>`, its crash files as `crashes/<name>`, its newest replay
as `replay/<name>`, a SHA-256 list of its content folders as `content.txt` and a `README.txt` naming
each part and anything left out. `include` picks the parts: any of `logs`, `crashes`, `replay` and
`content`. Without it the bundle takes every part the game configured; `[]` takes none.

```json
{ "jsonrpc": "2.0", "id": 5, "method": "feedback.capture",
  "params": { "include": ["content"], "screenshot": false } }
```

```json
{ "name": "feedback-2026-10-11_14-05-12-other.zip",
  "path": "/home/p/.local/share/RegiaEngine/mygame/feedback/feedback-2026-10-11_14-05-12-other.zip",
  "bytes": 9216, "category": "other",
  "entries": ["feedback.json", "note.txt", "frame_times.csv", "hitch_report.txt", "system.txt",
              "settings.ron", "render_problems.txt", "log_tail.txt", "build_info.json",
              "host.json", "README.txt", "content.txt"],
  "parts": { "logs": [], "crashes": [], "replay": null, "content_files": 412, "skipped": [] } }
```

| `parts` key | What |
|---|---|
| `logs` | the `logs/<name>` entries, newest first, then the game's extra log files |
| `crashes` | the `crashes/<name>` entries, newest first |
| `replay` | the `replay/<name>` entry, or null |
| `content_files` | files listed in `content.txt` |
| `skipped` | `[{ part, why }]`: a missing or unreadable folder, a file too large, a cap reached, a part dropped to keep the bundle under 256 MiB |

An `include` that is not an array of strings, or names another part, returns invalid params.

| Entry | What |
|---|---|
| `feedback.json` | category, note, UTC time, `map` / `position` (from the host), which parts are present, why the screenshot is missing, hitch verdict, build summary; in a crash bundle, a `crash` summary scrubbed as `crash.txt` is |
| `screenshot.png` | the frame when the prompt opened |
| `frame_times.csv` | the last 30 s: `t_s, frame_ms, cpu_ms, gpu_ms` and per-frame pipelines, bind groups, buffers, textures, blocking polls, inline bakes |
| `hitch_report.txt` | the `specs/27` § 2.4 report over those frames (the same code as `play.hitch_report`) |
| `system.txt` | OS and version, device, CPU model, logical CPUs, RAM, GPU + backend + driver |
| `settings.ron` | the active `GameSettings`, graphics preset included; the value of a secret key (`token`, `password`, `api_key` and the like) becomes `"[redacted]"` and the home directory becomes `~` |
| `render_problems.txt` | `render.problems` at capture time |
| `log_tail.txt` | the newest 400 log records, with the home directory as `~`, secrets and the game's registered secrets (`regia::privacy::add_secret`) as `[redacted]`, and platform account ids as `[account-id]` |
| `build_info.json` | version, git hash, profile, engine, plus the packaged `build_info.json` (glibc floor) under `package` |
| `host.json` | the game's fields (`FeedbackHost`): match id, map, player count, position; a registered secret in a value becomes `[redacted]` |
| `crash.txt` | crash bundles only: the panic message, location, thread and backtrace, hidden as a crash report is (registered secrets, long hex, account ids, home folder) |

The note in `note.txt` and `feedback.json` keeps the player's words, except a registered secret
becomes `[redacted]`. A crash bundle is written from the panic hook, so it reads the secret list
once and waits at most 50 ms; when the list is busy it hides every word of 12 or more characters
with a digit in it, and `crash.txt` ends with a `[registry busy]` line.

## List and open bundles

```json
{ "jsonrpc": "2.0", "id": 2, "method": "feedback.list", "params": {} }
```

The reply is `{ folder, bundles: [{ name, path, bytes, modified_unix_ms, category }], count }`,
oldest first. Crash bundles are included. Pass `name` to open one. That returns each entry's
size and the parsed `feedback.json`:

```json
{ "jsonrpc": "2.0", "id": 3, "method": "feedback.list",
  "params": { "name": "feedback-2026-10-11_14-02-31-visual.zip" } }
```

To read the screenshot or the CSV, unzip the file at `path`. Any zip tool works, because the
entries are stored without compression.

## Checking a fix

1. Reproduce the issue, then call `feedback.capture` with `screenshot: true`.
2. Open the bundle. Read `render_problems.txt`, look at `hitch_report.txt` and the spikes in
   `frame_times.csv`, and check `settings.ron` for the preset.
3. After the fix, capture again and compare the two bundles.

Errors: without `FeedbackPlugin` both methods return `F0003` (not found). An unknown `category`
or a `name` that is not a bundle file name returns invalid params.

## Check what a bundle hides

`privacy.scrub_preview` runs a text through the same redaction as `log_tail.txt` (`mode: "log"`)
or `settings.ron` (`mode: "settings"`), without writing a bundle:

```json
{ "jsonrpc": "2.0", "id": 4, "method": "privacy.scrub_preview",
  "params": { "text": "(\n    token: \"tok-1234\",\n    volume: 0.5,\n)", "mode": "settings" } }
```

The reply's `text` is `(\n    token: "[redacted]",\n    volume: 0.5,\n)`. The rules, and the `crash`
mode, are in [Crash reports](crash-reports.md#what-a-report-hides).


## Saved pipeline cache

Normal captures may include a validated `pipelines/*.fpc` from the last renderer
checkpoint. `feedback.json.pipeline_cache` names it; `pipeline_cache_missing`
explains a failed attachment. Hosts control the byte budget and can opt out.
See [Pipeline caches in feedback and packages](pipeline-cache-harvest.md) for
capture checks, `--pipeline-cache-reference`, limits and driver compatibility.
