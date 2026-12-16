# Feedback bundle, format 1

A feedback bundle is one zip file, `feedback-<UTC time>-<category>.zip`, written by
`regia_framework::feedback` into the game's feedback folder (`user://feedback`). Entries are
stored without compression, so any zip tool opens it. `feedback.json` `format` is `1`. The whole
archive stays under 256 MiB (`MAX_BUNDLE_BYTES`). The engine writes it on the player's machine and
uploads nothing.

## Entries

The engine's own entries, in archive order:

| Entry | Present | What |
|---|---|---|
| `feedback.json` | always | the summary below |
| `note.txt` | always | the player's note; registered secrets become `[redacted]` |
| `screenshot.png` | when a screenshot was taken | the frame on screen (RGBA8 PNG); crash bundles have none |
| `frame_times.csv` | always | the last `window_s` seconds of frames: time, frame, CPU and GPU ms, per-frame device creates |
| `hitch_report.txt` | always | the hitch report over those frames |
| `system.txt` | always | OS, device, CPU, RAM, GPU, backend and driver |
| `settings.ron` | always | the active `GameSettings`; secret-key values and registered secrets hidden |
| `render_problems.txt` | always | the renderer's problems at capture time |
| `log_tail.txt` | always | the newest log records, through the log scrub |
| `build_info.json` | always | version, git hash, profile, engine; the packaged `build_info.json` under `package` |
| `host.json` | always | the game's `FeedbackHost` fields; registered secrets hidden |
| `crash.txt` | crash bundles | panic or native-crash details, through the crash-report scrub |
| `gpu_breadcrumbs.json` | GPU error bundles | the GPU breadcrumb report |
| `pipelines/<name>.fpc` | when attached | the last saved pipeline cache for this GPU and driver |
| `minidump.dmp` | native crash bundles | the minidump |

The game's own files, present only when the game set `FeedbackHost::set_files` and the capture's
`include` keeps the part (crash bundles never carry them):

| Entry | What |
|---|---|
| `README.txt` | every part below, the folder it came from (home folder as `~`, account folder names hidden) and everything left out, with the reason |
| `logs/<name>` | the newest `keep_logs` (3) files of the log folders whose names match the folder's pattern, newest first, then each extra log file. Text: the last 8 MiB, cut at the start of a line and then led by `[...earlier lines left out...]`; invalid UTF-8 replaced; through the crash-report scrub (registered secrets, tokens, e-mail addresses, account ids, home folder); a `[registry busy]` line when the secret registry could not be read in time |
| `crashes/<name>` | the newest `keep_crashes` (5) files of the crash folders matching the crash names (default `crash-*.txt` and `*.dmp`). A `.dmp` is copied byte for byte up to 48 MiB; any other is text, treated as a log |
| `replay/<name>` | the newest replay file of all the replay folders (by extension; any file when none is given), byte for byte up to 48 MiB. Replays are not scrubbed |
| `content.txt` | the content list below |

A name that repeats is written as `<folder>/2-<name>`, `3-<name>` and so on. Path separators in a
name become `_`. A larger file than its limit is not copied and is named in `README.txt`.

### `content.txt`

```
Content and mods
================
SHA-256, size in bytes and path of each file.

[base] ~/games/mygame/data
5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03  6  top.txt
(too large to hash)  300000000  movies/intro.webm
```

One section per content folder, `[label] <folder>`, then one line per regular file:
lower-case hex SHA-256, two spaces, the size in bytes, two spaces, the path below the folder with `/`
separators. Lines are sorted by path (byte order). A section with no files reads `(no files)`; a
folder that is missing reads `(folder missing)`. With no content folders the file ends with
`(no content folders given)`. The walk:

- does not follow symbolic links (each one is named in `README.txt`);
- lists folders at most 8 levels below the content folder (deeper folders are named);
- lists at most 4000 files across all content folders, taken in name order; past the cap the last
  section ends with `(more files not listed)`;
- does not hash a file over 256 MiB: its hash column reads `(too large to hash)`; an unreadable
  file reads `(unreadable: <kind>)`.

The home folder, account folder names and registered secrets are hidden in the whole file.

## `feedback.json`

A JSON object. Keys: `format` (1), `category`, `note`, `unix_ms`, `time_utc`, `crash` (null or a
summary scrubbed as `crash.txt`), `map`, `position`, `screenshot`, `screenshot_missing`, `frames`,
`window_s`, `hitch_verdict`, `gpu_errors`, `pipeline_cache`, `pipeline_cache_missing`, `build`,
`render_timing`, `files` (every entry after `feedback.json`, in archive order), `privacy`, and
`parts`:

```json
"parts": {
  "logs": ["logs/game.log", "logs/game-1.log"],
  "crashes": ["crashes/crash-2026-12-01_10-00-00.txt"],
  "replay": "replay/match-2.rpl",
  "content_files": 412,
  "skipped": [{ "part": "logs", "why": "~/mygame/old-logs: folder missing" }]
}
```

`parts` is always present; a bundle without the game's files has empty lists, `replay` null,
`content_files` 0. `skipped[].part` is `logs`, `crashes`, `replay` or `content`. At most 100
reasons are listed; one more line counts the rest.

## Size cap

When the encoded archive would pass 256 MiB, the writer drops, in order: the replay, the pipeline
cache, logs oldest first, then crash files oldest first (five 48 MiB minidumps pass the cap alone).
Each drop is named in `README.txt` and `parts.skipped` (`<entry>: left out, the bundle size cap was
reached`). The engine's own entries always stay, so the bundle stays within what `read_bundle`
opens.
