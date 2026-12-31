# Installed ICC profiles (agents)

`platform.icc_profiles` lists the ICC color profiles installed on the host, after checking that each file is what its
header says it is (ADR-16019). The engine does not apply them; a tool that converts colors can offer them by name.
Guide topic: `agent.guide {"topic": "swapchain"}`.

## `platform.icc_profiles`

No parameters. Read-only. It reads the profile folders from disk during the call, so call it once and keep the answer.

```json
{"method": "platform.icc_profiles", "params": {}}
```

Returns `{ folders, profiles, rejected, duplicates, truncated }`:

- `folders`: the folders looked in, user folders first on Linux. A folder that does not exist is simply empty.
- `profiles`: `{ name, path, class, version, color_space, pcs, size, id, id_checked }`. `id` is the MD5 the ICC
  specification defines for a profile, in hex. `id_checked` is true when the header carries an id and it matched the
  content; false when the header carries none, so `id` was only computed.
- `rejected`: `{ path, code, error }` for each file that failed a check.
- `duplicates`: files left out because a profile with the same content is already listed.
- `truncated`: the scan stopped at a limit (3 folder levels, 1000 profiles, 100,000 entries).

| Code | Meaning |
|---|---|
| `too_short` | smaller than a header and a tag count |
| `bad_signature` | no `acsp` signature in the header |
| `size_mismatch` | the header's size is not the file's size |
| `unknown_class` | the device class is not one the specification names |
| `profile_id_mismatch` | the header's id is not the MD5 of the content: the file was changed or damaged |
| `too_large` | over 32 MiB, not read |
| `read_failed` | the file could not be read |

## Folders per OS

| OS | Folders |
|---|---|
| Linux | `$XDG_DATA_HOME/icc`, `~/.color/icc`, `color/icc` under each of `$XDG_DATA_DIRS`, `/usr/local/share` and `/usr/share`, `/var/lib/color/icc` |
| Windows | `%SystemRoot%\System32\spool\drivers\color` |
| macOS | `Library/ColorSync/Profiles` under `/System`, `/` and the home folder |
| Android, iOS, web | none: the list is empty |

In Rust: `regia_platform::icc::installed_icc_profiles()`, or `scan_icc_dirs(&folders)` for folders of your own.
