# Spec 28: Log contract between Regia Engine and its host games

Status: **agreed, 2026-10-14** (Regia Engine draft, a partner game review with amendments (a)–(f) folded in below). Implementation: Regia Engine in a lane after v0.1.8 (target v0.1.9, before the 10-17 alpha),
a partner game in its own lane. Purpose: tester logs that both sides' tools (Regia Engine `xtask alpha-triage`, a partner game's triage)
read without guessing, and that answer "what went wrong on this PC" in minutes.

Ground truth used for this draft: the first Windows tester logs (v0.0.4 on v0.1.6), the owner's 10-hour session,
and this week's diagnoses (tunnel-hole cost, cache thrash, shader waits, audio drop-outs, stalls, quit freezes).
Today's logs are compact (~0.4 MB per 20-minute session) and already carried every one of those diagnoses; this
contract fixes the friction, it does not redesign the logs.

## 1. Files (the host owns names and folders)
Unchanged split, one addition:
| File | Writer | Content |
|---|---|---|
| `<app>-<stamp>-<pid>.log` | host | human-readable lines |
| `<app>-<stamp>-<pid>.jsonl` | host's `tracing` sink (`regia_telemetry::json_layer`) | one JSON object per line: engine + game events |
| `console-*.log` | host | stdout/stderr |
| `match/<map>-N.jsonl` | host | per-match game records |
| `stall-*/`, crash bundles | host / engine | report, events, last lines, dump |
| **`summary.json` (new)** | engine writes the record, host chooses the path (default next to the `.jsonl`, same stem) | one record per session, § 4 |

## 2. Line format (shared)
- Every JSON line keeps `t_ms`, `wall` (UTC ISO-8601), `level`, `target`, `msg`, `fields`.
- **`fields.data` is a nested JSON object** when the field's text is JSON. `regia::frame_summary` and
  `regia::hitch` carry that object only. Every other target also writes the same text as the string
  `fields.data_json` (the v0.1.9 compatibility copy). A parser that reads only `fields.data_json` gets no
  record for those two targets; they still have nested `fields.data`. `data_json` is removed in a later
  breaking release. Parsers should accept both shapes.
- Engine targets stay stable: `regia::session`, `regia::boot`, `regia::frame_summary`, `regia::hitch`,
  `regia::gpu_error`, `regia::device_lost`, `regia::surface`, `regia::problems`, `regia::stream`, plus the
  new `regia::phase` (§ 3) and `regia::exit` (§ 5).
- Game targets stay under the game's prefix (`partner::…`).

## 3. Phase markers (new, shared target `regia::phase`)
One event per transition, `data`: `{phase, name?, ms?, …}`. Engine-emitted (it knows them) and host-emitted
(through `regia_telemetry::phase(name, data)`), same target so one tool reads both:
| Phase | Emitted by | Data |
|---|---|---|
| `boot_done` | engine | first presented frame: `ms` since process start |
| `shaders_ready` | engine | warm done: `pipelines`, `ms`, `ms_each`, `cache` (`hit`/`miss`), `threads` |
| `menu_ready` | **host** | |
| `scene_load_start` / `scene_load_end` | engine (scene warm, ADR-190) + host `name` (map) | end: `ms`, `mb_uploaded`, `pipelines`, `meshes` |
| `scene_ready` | engine, on the prepare's first present | `warms`, `rounds_without_pipelines` (successful zero-pipeline rounds, including mesh-only rounds), `pipelines`, `mb_uploaded`, `meshes`, `ms`, `first_present_ms`, `presented` |
| `match_start` / `match_end` | **host** | `name` (map), end: `ms`, result fields at the host's choice |
| `quit_start` / `quit_done` | engine (clean exit, ADR-188) | done: per-step `ms` (§ 5) |

## 4. `summary.json` (new, written at clean exit; also on a caught panic when possible)
One object; every section optional when unknown. Engine fills all but `host`.
- **Hard locks never reach clean exit** (and those sessions matter most). The engine writes `summary.partial.json`
  every 60 s (the first one 5 s after the header; write to a temp file, then atomic rename) and the final `summary.json` at clean exit. On start, if the
  previous session's folder has a partial and no final, or a partial newer than the final, or a final whose `exit.clean` is false, the new session's summary gets
  `"previous_exit": {"clean": false, "last_partial": <that partial's contents without its own `previous_exit`>}` and the engine emits a WARN
  `regia::phase` event `previous_session_unclean`.
- `display.monitors[]` lists every monitor (native mode, refresh, scale, HDR) and marks the one in use.
- `frames_by_map`: the same percentiles per map (map names from the host's `scene_load_*` / `match_*` markers).
- `settings`: also `upscaler` (the one actually used), `auto_plan` (the first-launch choice, ADR-157). The host adds
  `data_tier` under `host`.
- `host` is a free-form object the host fills through `TelemetryHost`; recommended keys: `app`, `version`, `git`,
  `build`, `data_tier`, and `network` (`role`, `peers`, `rtt_p50_ms`, `rtt_p95_ms`, `loss_pct`, `desyncs`).
- `shaders`: also `backend` and `driver_cache` (`on`/`off`/`unknown`, when detectable).

Example:
```json
{
  "schema": 1,
  "regia": {"version": "0.1.9", "git": "…", "profile": "release"},
  "host": {"app": "partner", "version": "0.0.5", "git": "…", "build": "high"},
  "system": {"os": "Windows 11 25H2", "cpu": "AMD Ryzen 7 7800X3D", "cpu_threads": 16, "ram_gb": 32,
             "gpu": "NVIDIA GeForce RTX 4080", "vendor": "0x10de", "driver": "617.42", "backend": "vulkan", "vram_gb": 16},
  "display": {"width": 3440, "height": 1440, "refresh_hz": 144, "mode": "fullscreen", "present": "immediate", "hdr": true},
  "settings": {"preset": "high", "render_scale": 0.75, "aa": "taau", "gi": "ambient"},
  "session": {"seconds": 1240, "frames": 51234, "maps": ["bore_twelve", "switchbacks"]},
  "frames": {"p50_ms": 18.2, "p95_ms": 31.0, "p99_ms": 54.0, "over_33ms_pct": 6.1, "over_50ms_pct": 1.2, "bound": "cpu"},
  "hitches": {"count": 284, "suppressed": 12, "top_causes": [["terrain_upload", 41], ["emissive_lights", 22]]},
  "stalls": [{"t_s": 349.7, "ms": 3120, "phase": "scene_load"}],
  "memory": {"vram_peak_gb": 7.6, "rss_peak_gb": 17.0, "texture_budget_exceeded": true},
  "shaders": {"pipelines": 146, "ms_each": 85, "cache": "miss"},
  "audio": {"suspends": 0, "throttle_suspends": 0},
  "errors": {"gpu_errors": 0, "device_lost": 0, "surface_errors": 0, "panics": 0},
  "exit": {"clean": true, "ms": 255, "watchdog": false}
}
```
`xtask alpha-triage` reads `summary.json` first and the `.jsonl` for detail.

## 5. Engine changes (Regia Engine lane, v0.1.9)
1. `fields.data` nested (`data_json` on every target except `regia::frame_summary` and `regia::hitch`).
2. Session header gains `cpu` (model), `ram_gb`, `vram_gb` (device-local), `os_version`.
3. `regia::phase` events (§ 3) and `regia_telemetry::phase()` for hosts.
4. `summary.json` writer (§ 4), called from the clean exit (ADR-188) after the last frame summary; path from
   `TelemetryOptions` (default: same folder and stem as the JSONL sink).
5. The frame profiler (per-system and host spans) on by default in `DefaultPlugins`; a host that installs its own
   subscriber gets a one-line warning if the layer is missing. Default host-span prefix: the executable's file stem (lower-cased, non-alphanumerics become `_`) followed by `::`, plus `partner::`; a stem that starts with `regia` or a well-known dependency's name (`wgpu`, `tracing`, …) gives none (ADR-194, ADR-5630); a launcher whose binary name differs from the game crate calls `regia_core::profiling::set_host_span_prefixes` with the crate path.
6. `regia::exit` event with the clean-exit step timings (ADR-188).
7. Already in v0.1.8: stall and hitch durations are real (no longer clamped at 250 ms); shader summary line.
8. Privacy: user home paths in engine messages are written as `~` (e.g. `C:\Users\<name>\…` → `~\…`).
9. `alpha-triage`: reads `summary.json`, nested `data`, and `regia::phase`.

## 6. A partner game changes (accepted by a partner game; lane LOG_LAYOUT_1014)
1. Stall-watchdog stack samples go **only** into the stall bundle (`stall-*/`), not the main `.log`/`.jsonl`
   (the owner's 10-hour session had thousands of "stack … repeated Nx" lines).
2. Emit `menu_ready`, `match_start`/`match_end` (with map `name`) and the map name for `scene_load_start` through
   `regia_telemetry::phase`.
3. Fill `summary.json`'s `host` section through `TelemetryHost` (app, version, git, build tier).
4. Include `summary.json` in the log-upload zip and name the zip with its stem.
5. Repeated warnings (e.g. the texture-budget warning) once per change, not every few seconds.
6. Keep `partner::header` and `regia::session` consistent; drop fields that duplicate the engine's.

A partner game also keeps one JSONL (its own targets `partner::net`, `audio`, `sim_audit`, `match` next to the engine's), makes the
human `.log` a concise events view, scrubs home paths in its own messages, and writes the `regia::phase` shape itself
behind one function until v0.1.9's `regia_telemetry::phase` exists.

## 7. Resolved questions
- `summary.json` location and name: accepted.
- Missing fields: added in § 4 (partials, monitors, per-map frames, upscaler/auto_plan/data_tier, network, shader backend).
- One release of `data_json`: enough, except `regia::frame_summary` and `regia::hitch` never write it.

## 8. Offline triage (C-13, ADR-8035)

`regia logs triage PATH... [--out NEW_DIR] [--json]` analyzes extracted upload folders,
individual JSONL files, ZIPs and complete `.partNNofMM.zip` sets. `logs.triage` supplies the same
analyzer with text bundles without filesystem access. See [the agent guide](../../book/agents/logs-triage.md)
for input shapes, settings, diagnostic interpretation and stable errors. No existing event or
summary schema changes. Triage reads frame timings from `data.frame_ms.p50` and `data.frame_ms.p99`,
then legacy `p50_ms` / `p99_ms`, then tracing fields recorded beside `data`. Folder-per-session
`summary.json` and `summary.partial.json` are summaries. Source byte ranges remain distinct from scrubbed output offsets.

## 9. Performance gate (C-14, ADR-8429)

`regia logs perf-gate --thresholds FILE LOG...` and `logs.perf_gate` judge play-phase session
summaries (`regia::summary`, `summary`, and telemetry `regia::frame_summary`) against a thresholds
TOML. Hidden and loading frames are excluded. A baseline summary can fail the gate on frame-time
regression. `--run` judges trace captures with a separate nearest-rank percentile. No existing
event or summary schema changes. `perf-gate.toml` is operator configuration, not a frozen content
format.

## 10. Opt-in log sharing with the Regia team (project decision 2026-11-23, ADR-10631)

Regia Engine keeps every log on the user's machine unless the user says yes. The owner's rule: Regia may send its
crash and error logs to the Regia team **only if the user opts in**; it asks once during setup, and **the default is
no**. No answer, a damaged settings file, or an unsupported platform all mean no. Packaged games built with Regia never
send anything to the Regia team: sharing covers Regia's own tools (the `regia` CLI and the editor), with the
developer's consent, never a game's players.

### 10.1 Consent

- **The question**, asked once during install (the `log_sharing` consent of the user `AGENTS.md`, and
  `regia logs ask` on a terminal): "Send crash and error logs to the Regia team? (default: no)". `regia new` asks it
  on a terminal when it was never answered; without a terminal it prints one line saying sharing is off and how to
  turn it on, and asks nothing.
- **Where the answer lives:** the user's Regia config, never the project: `<user config>/regia/log-sharing.txt`
  (`<user config>` is the editor's: `%APPDATA%` on Windows, `$XDG_CONFIG_HOME` or `~/.config` elsewhere;
  `REGIA_CONFIG_DIR` overrides it). The first variable that is set decides. When it holds a network, device or
  verbatim path, or none is set, there is no folder: sharing stays off and nothing is written (ADR-16830). It is a
  small `key = value` text file (`version`, `send_logs = yes|no`, `install`, `tester`, `answered_unix`) read
  fail-closed: only an exact `send_logs = yes` turns sharing on. It is user settings bookkeeping, like the editor's
  startup markers, not a project content format.
- **Install id:** `regia logs on` makes a random UUID (v4 layout) and stores it in that file; `regia logs off`
  deletes it. Its first 8 characters are what the relay shows. It identifies an install, not a person or a machine.
- **Android and iOS:** not offered. `regia logs on` refuses (`logs_unsupported_platform`) and nothing is sent.

### 10.2 What is sent, and what never is

A report is one zip of at most 9,961,472 bytes (9.5 MiB) holding only:

- Regia's own session logs (`YYYY-MM-DD_HH-MM-SS[_N].log`) and crash reports (`crash-*.txt`; hang and device-lost
  reports use the same name, with a `hang:` or `device_lost` headline) from the log folders of the `regia` CLI and the editor
  (`<user data>/RegiaEngine/regia/logs` and `<user data>/RegiaEngine/regia-editor/logs`; files directly in those
  folders, no subfolders, no symlinks);
- `doctor.txt`, the `regia doctor --redact` text, when the CLI builds the report;
- `manifest.json`: app, version, platform, OS name, reason, the time range covered, and the list of files with sizes.

Never: project assets, source files, scenes, save games, screenshots or feedback bundles (`feedback-*.zip` holds a
screenshot), recordings, or any other file. The selection is an allowlist of names in the two folders; everything
else is skipped and the skip is counted, never read. Files are read capped, and when the whole set is over the limit
the **oldest lines go first** (oldest file first, from its top), so the newest lines and every crash report's end stay.
A crash report's end is its last whole lines within 4 KiB (at least its last line); it is cut only when no other line
is left, oldest first, so the zip always fits (ADR-10772).

### 10.3 Scrubbing (before anything is zipped)

Every file and every manifest field goes through one scrubber, applied line by line, idempotent and never adding a
line break:

| Found | Becomes |
|---|---|
| this user's home folder in any spelling `regia_core::privacy` knows (either separator, JSON-escaped, `file://`, percent-encoded) | `~` |
| another account's home: `/home/<name>/`, `/Users/<name>/`, `C:\Users\<name>\` (a name with spaces too), also percent-encoded (`%2Fhome%2F<name>%2F`) | `<home>/<user>` |
| the login name as a word | `<user>` |
| the machine's host name (`HOSTNAME`, `COMPUTERNAME`, `/etc/hostname`) as a word | `<host>` |
| IPv4 and IPv6 addresses | `<ip>` |
| URLs with credentials (`scheme://user:pass@host`) | `scheme://<credentials>@host` |
| tokens: `Authorization: Bearer`/`Basic` values, `sk-…`, `sk-ant-…`, `ghp_`/`gho_`/`github_pat_…`, `hf_…`, `xai-…`, `AKIA…`, JWTs, Discord webhook URLs, the agent endpoint token (`token=` queries, `REGIA_AGENT_TOKEN`, `regia-agent-token`) | `<token>` |
| `password=`, `secret=`, `api_key=`, `token=` style assignments and other values `regia_core::privacy::redact_secrets` knows | `[redacted]` |
| email addresses | `[email]` |

The `summary` the user types and the `tester` login go through the same scrubber (`tester` is the GitHub login the
user gave on purpose and is kept as given after scrubbing).

### 10.4 Transport

`POST https://regiaengine.com/api/logs` (`REGIA_LOG_URL` overrides it for tests and is never documented to users),
`multipart/form-data` with two parts:

- `manifest`: JSON `{ app: "regia", version, platform: "linux"|"windows"|"macos", reason, install?, tester?, summary? }`;
  `version` matches `[0-9A-Za-z.+_-]{1,40}`, `summary` is one line of at most 300 characters, `tester` at most 40;
- `file`: the zip (`application/zip`).

`User-Agent: regia/<version>` and nothing else that identifies the machine. HTTPS only; plain `http://` only to a
loopback host (the tests' mock server). Redirects are never followed.

Reasons: `crash`, `failed-job`, `stall`, `unclean`, `periodic`, `quit`, `manual` (the relay's set). Regia uses
`crash` (a new crash report), `stall` (a new report whose headline is `hang`), `unclean` (the editor did not finish its previous run and
left no report), and `manual` (`regia logs send`); the others are accepted by the code for the relay's schema and
reserved.

| Status | Regia does |
|---|---|
| 202 | sent; the report leaves the outbox |
| 400, 413 | dropped (sending it again would fail again) and the reason logged once locally |
| 429, 5xx, no network, timeout | kept in the outbox and retried on later launches with backoff 1, 5, 30 minutes, then hourly |
| anything else | dropped and logged |

### 10.5 When it sends

- Only when sharing is on, except `regia logs send` (one report on demand after the user saw what it holds). Every
  outbox flush reads the consent again: while it reads no, automatic reports stay queued and are not posted, and only
  `manual` reports leave (ADR-10772).
- **Never from inside a crashing process.** The panic hook only writes its report (as today). On the **next launch**
  of the editor, a background thread looks for crash and hang reports it has not sent before (their names are kept in
  `sent.txt` beside the outbox) and for an unclean previous exit, queues one report per launch with the matching
  reason, and flushes the outbox. The first frame never waits for the network.
- The `regia` CLI flushes the outbox only in `regia logs send`, so other commands never wait on the network.

### 10.6 Outbox

`<user data>/RegiaEngine/log-relay/outbox/` (`REGIA_LOG_RELAY_DIR` overrides the `log-relay` folder for tests): one
`<id>.zip`, `<id>.json` (the manifest) and `<id>.try` (`attempts next_due_unix`) per report, each written to a temporary
name and renamed. At most 16 reports and 50 MB; the oldest go first when a new one would pass either limit. A report
whose files are damaged is dropped. `regia logs off` deletes the whole outbox, the install id and `sent.txt`, so
nothing queued while sharing was on leaves after the user said no.

### 10.7 User controls

| Command | Does |
|---|---|
| `regia logs ask` | asks the question on a terminal and saves the answer (no terminal: `logs_needs_terminal`) |
| `regia logs on [--tester LOGIN]` | turns sharing on and makes the install id |
| `regia logs off` | turns sharing off, deletes the install id, `sent.txt` and the outbox |
| `regia logs status [--json]` | the setting, the install id's first 8 characters, the config path, the outbox |
| `regia logs send [--summary TEXT] [--yes] [--dry-run] [--json]` | builds one report, lists every file with its size and the manifest, asks "Send this report? [y/N]" (skipped by `--yes`; no terminal and no `--yes`: `logs_send_needs_confirm`), sends it whatever the setting. `--dry-run` shows the list and sends nothing |
| `regia doctor` | a `log sharing` row with the current setting |

Agent protocol: `logs.sharing_status` (read), `logs.sharing_set` and `logs.send` (permission `review`: not in the
default profile, so an assistant cannot turn sharing on or send a report by itself; it asks the user and runs the CLI,
or the user grants `review`). `logs.send` without `confirm: true` only previews. Guide page:
`book/agents/log-sharing.md`; user page: `book/user-guide/log-sharing.md` ("What Regia sends (only if you say yes)").

## 11. GPU telemetry activation (v0.8, ADR-10917)

Enabled telemetry starts the existing asynchronous named-pass timer when timestamp queries are
supported, in windowed and Android games without an agent. `TelemetryOptions.gpu_timing` (default
true) opts out of automatic activation. Telemetry off does not activate timing. Live frames,
periodic frame summaries and hitch records add `gpu_timing_reason` (null with a measured sample):
`timestamp_query_unsupported`, `timestamp_query_not_enabled`, `timing_disabled`, `no_render_device`,
`no_renderer` or `sample_pending`. Existing sample counts, source identities, delayed hitch pairing
and `bound_reason` are unchanged. No sample means no measured GPU duration, not zero GPU work.
