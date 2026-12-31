# Guarded project save

The editor writes three version 1 RON records under `.regia/guarded/`. A project without
a head manifest starts at revision zero. The records are editor metadata and do not change
the level or project settings formats. ADR-15973 specifies the commit and locking rules.

| Record | Contents |
| --- | --- |
| `manifest.project-save.ron` | `format_version: u32`, positive `revision: u64`, and `files`, a sorted map of saved project-relative paths to their BLAKE3 digests. Later saves retain earlier paths and remove deleted entries. |
| `checkpoints/<revision>.project-save.ron` | The exact published manifest bytes. The filename uses 20 decimal digits. Each distinct saved byte sequence has an immutable file in `objects/<digest>`. |
| `owner.project-lock.ron` | `format_version`, `user`, `host`, and positive `pid: u32`. The host defines where the PID can be probed. |
| `pending.project-undo.ron` | `format_version`, prior `revision`, the map `before` of changed paths to their previous optional digests, and `manifest_digest` of the prospective manifest object. `None` identifies a previously absent path. |

A digest is the 64-character lowercase hex encoding of BLAKE3 over the exact file bytes.
Paths use forward slashes. Parent traversal, absolute paths, reserved editor metadata and
symlinks are refused. A cooked terrain payload under `.regia/cooked/<platform>/<asset-id>.fckd`
(or the legacy state directory) may be part of a level save. Each record is limited to 16 MiB. Readers reject unknown versions
and fields. The corpus directories are `project-save`, `project-lock` and `project-undo`.

A writer compares its loaded revision with the published head before starting a save.
It installs the before-images and new payloads, publishes the pending record, replaces
the working files, then atomically replaces the head. It installs the checkpoint using
create-only publication before removing the pending record. Reopening after interruption
restores the working files if the old head survived, or completes the checkpoint if the new
head survived. If a working file has another value, recovery reports the affected path
so its external edits can be preserved.

Projects using the legacy `.ferrite/` state directory keep their first guarded history there,
including after unrelated caches create `.regia/`. An open refuses two competing histories.

The operating-system locks use stable files named `open.lease` and `writer.lease`.
Leave both files in place between sessions. Writable storage must support file locking,
atomic replacement and same-directory hard links. On a shared filesystem the lock manager
must coordinate the participating hosts. A writer reclaims an abandoned record only after
confirming a dead local process. A remote or indeterminate owner continues to hold the project.

Per-user recent-project records do not advance the project revision. If a reader's user
data directory is inside the project, its agent uses a private temporary directory outside
the project for its endpoint and audit log.
