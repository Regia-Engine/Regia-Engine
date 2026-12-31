# Guarded project save

After opening a project, call `editor.project_lock` with `{}`. This read-permission method
returns the loaded `revision`, `read_only`, `holder` and an optional `notice`. The holder has
a user, host, PID and record format version. A stale local writer takeover appears in the
notice. A live writer can continue working while a second editor inspects the project.
An agent resolving its project through `REGIA_PROJECT_DIR` or the current directory
uses the same lease. Use the reader's ready event to locate its private endpoint.

```json
{"jsonrpc":"2.0","id":1,"method":"editor.project_lock","params":{}}
```

For a writable session, call `editor.save_level` with a project-relative path or omit the
path to save the open level in place. Its result includes the committed revision. The write
form of `editor.save_all` returns the current revision along with its per-document results.
Shell documents can be queued for a later frame. Query `editor.project_lock` again after
those writes. In a standalone world without a project session the save revision is null.

| Error data code | Action |
| --- | --- |
| `project_read_only` | Display the holder's user and host. Reopen after the writer closes. Inspecting the project and listing dirty documents remain available. |
| `project_revision_conflict` | The session's `loaded_revision` and the current `disk_revision` are in the error data. Call `editor.save_project_as` or reopen to load the disk revision. |
| `project_save_failed` | Read the error message for the path or integrity failure. Preserve the project metadata when investigating an interrupted save. |

`editor.save_project_as` takes `{"dest":"<new project directory>"}` with Assets permission.
Pass an absolute path to a fresh directory outside the original, under the system temporary
directory or a configured output root. Its parent must already exist. Its result
contains the copy's root and revision. Open the copy to continue editing it. The original
session keeps its unsaved edits. A saved `editor.project_settings_set` also returns its
current project revision. For example, on a machine whose temporary directory is `/tmp`, this call saves the edited level into a fresh copy.

```json
{"jsonrpc":"2.0","id":2,"method":"editor.save_project_as","params":{"dest":"/tmp/scene-revision-copy"}}
```

Each successful guarded write leaves a checkpoint under `.regia/guarded/checkpoints/`.
Hosts that provide their own editor commands can hold a `regia_editor::guarded_save::ProjectSession`
and call `check_revision`, `save` or `save_as` with the complete changes for one document.
