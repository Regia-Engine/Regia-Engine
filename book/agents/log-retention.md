# Peer log retention

Peer sessions keep a bounded recovery tail. They also have an explicit retention policy
(ADR-8552). The policy names how many sessions may remain, how many bytes those sessions
and their recovery evidence may occupy, how large one human or checkpoint segment may
grow, how long one human line may be, and how many directory entries one scan may
classify.

The editor uses these same agent methods. There is no separate `editor.*` retention
method. `logs.retention_prune` changes the disk and needs the `edit_scene` permission.
The other three methods are read-only. Their `root` is relative to the project, or absolute under
the project, the temp directory or an `output_roots` entry; any other place is `path_outside_project`
([Request paths](safety.md#request-paths)).

## Defaults

| Cap | Default |
|---|---|
| `max_sessions` | 128 owned session directories |
| `max_total_bytes` | 256 MiB (268435456), owned sessions plus `unclean-*` and `pending-*` |
| `max_file_bytes` | 8 MiB (8388608) per human or checkpoint segment |
| `max_line_bytes` | 8 KiB (8192) per human line, including the newline |
| `max_scan_entries` | 4096 directory entries per scan |

A zero `max_file_bytes` or `max_line_bytes` is raised to 2 so one record can be stored.
A zero `max_scan_entries` is raised to 1. A zero `max_sessions` is kept: an explicit
prune removes every eligible session, and creating another session fails while an owned
session remains that the policy will not delete.

`SessionOptions.retention` is the session layer. `log-retention.project.ron` in the log
root overrides it. `log-retention.host.ron` overrides the project file. A missing file
is not an override. Each file is RON with optional fields:

```
(
    max_sessions: Some(32),
    max_total_bytes: Some(67108864),
    max_file_bytes: Some(1048576),
    max_line_bytes: Some(1024),
    max_scan_entries: Some(512),
)
```

Omit a field to keep the layer underneath. Invalid RON is `retention_io`. The agent
methods load the project and host files over the built-in defaults. They do not see a
live `SessionOptions`, so `layer` in the status report is `default`, `project`, or
`host`.

## What is never deleted

Prune removes a directory only when all of these hold:

- The directory name is `<session>-peer<id>`, `logger.meta` matches that name, and `ready` exists.
- The `clean` marker exists. `finish` publishes it only after the files sync.
- `active.lock` is free. A live lease is left alone.
- No child name starts with `export`.

These stay on disk even when the cap is already exceeded:

- A session whose lease is held.
- A session with no `clean` marker, including one that was dropped or that failed a write.
- Export evidence.
- `unclean-*` recovery reports and `pending-*` staging directories.
- Files and directories this logger did not publish, including symlinks.

If those leftovers still exceed `max_sessions` or `max_total_bytes`, the call answers
`retention_refused` after it has removed every eligible session. It does not delete the
leftovers to make the cap fit. Creating a new session uses the same rule and reserves
one session and 4096 bytes for the directory it is about to create. When the reserve
does not fit, create fails with `retention_refused` and does not create the directory.

## Scans, rotation, and disk full

A scan that sees another root entry after `max_scan_entries`, or that cannot finish a
per-session byte walk inside that budget, reports `scan_incomplete`. It deletes nothing
and does not publish an unclean marker. `check_previous` returns an error instead of
claiming that no unclean session exists.

Human logs rotate. The live file stays `session.log`. Closed pieces are
`session.NNNNNN.log`. Checkpoint rows stay `{tick} {hash:016x}` with no header. Closed
checkpoint pieces are `{trace}.NNNNNN.hash`. `segments.manifest` and a `.meta` sidecar
per segment name the order. A human line that does not fit the line or file cap is cut
on a character boundary, ends with `~`, and counts as one truncated record. A checkpoint
row wider than `max_file_bytes` is refused and the session is not marked clean.

`logger.meta`, segment sidecars, the manifest, and the `clean` marker are written to a
temporary sibling, synced, and renamed. A full disk or an injected metadata failure
removes the temporary file, does not rename, and does not publish `clean`.

## Methods

`logs.retention_status` takes `root` and returns the winning caps, `layer`,
`owned_sessions`, `total_bytes`, `scan_complete`, `entries_visited`, and
`names_retained`.

`logs.retention_inspect` takes `root` and an optional `session`. `session` is a session
id or a `<session>-peer<id>` directory name. The result is `sessions`, one object per
owned directory, with `name`, `peer`, `clean`, `live`, `export`, `eligible`, and
`bytes`.

`logs.retention_prune_preview` takes `root`. It fills `deleted`, `deleted_names`, and
`eligible_order` with the plan and deletes nothing. `refused` may be true in that body.

`logs.retention_prune` takes `root`. It performs that plan. `refused` after the deletes
is the error `retention_refused`.

## Errors

| Code | When |
|---|---|
| `retention_root` | `root` is missing, empty, or not a directory. |
| `retention_io` | The directory or an overlay could not be read, or the overlay is not RON. |
| `retention_not_owned` | `session` matches no owned directory. |
| `scan_incomplete` | The scan budget stopped the listing. Nothing was deleted. |
| `retention_refused` | Eligible sessions were removed and preserved evidence is still over the cap. |

A parameter of the wrong JSON type is the universal `F0002` and is not listed on the
method. `scan_incomplete` and `retention_refused` do not return the report as a success
result. The message carries the counts.

## Workflow

```json
{ "method": "logs.retention_status", "params": { "root": "peer-logs" } }
```

```json
{ "method": "logs.retention_inspect", "params": { "root": "peer-logs", "session": "match-001" } }
```

```json
{ "method": "play.wait_until", "params": { "condition": { "logs_contain": "retention truncated_lines=" } } }
```

```json
{ "method": "play.expect", "params": { "assertions": [
  { "name": "retention census", "condition": { "logs_contain": "retention deleted=" } }
] } }
```

`finish` pushes `retention truncated_lines=` and `rotations=` on target
`regia_core::log::retention`. Every prune, including the census inside `create`, pushes
`retention deleted=`. `logs.read` with that target returns the same lines.

The command line is `regia log status`, `regia log inspect`, `regia log prune-preview`,
and `regia log prune`, each with `--root PATH`. `inspect` also takes `--session NAME`.
`--json` prints the report. The same error codes are the start of a failed command's
message.

This page does not add crash triage or log upload.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
logs.retention_prune {"root": "peer-logs"}
logs.retention_prune_preview {"root": "peer-logs"}
```
