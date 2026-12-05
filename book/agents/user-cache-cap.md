# User cache cap (agents)

`platform.cache_cap` reports the byte cap on the user disk cache (`cache://`) and, when asked,
deletes the oldest unpinned files until the tree fits. Guide topic: `agent.guide {"topic":
"user-cache-cap"}`.

The cap covers the whole `cache://` root, including caches added later. It does not cover project
cook (`.regia/cooked`), shader caches, or editor thumbnails. Those live in the project, not in
the user cache. A shipped content tree is not mounted at `cache://` and is not walked.

## `platform.cache_cap`

The method is mutating because `enforce` and `cap_gib` change disk state. A call with no
parameters only reports. Permission: `read`.

| Parameter | Meaning |
|---|---|
| `enforce` | Optional boolean. `true` deletes oldest unpinned files in the mounted cache until the tree is within the cap. Omitted or `false` leaves files in place. |
| `cap_gib` | Optional integer. Stores a gibibyte setting (`0` clears it and uses the default). Environment variables still win over the stored setting. |

| Field | Meaning |
|---|---|
| `cap_bytes` | The cap in bytes after environment and setting resolution. |
| `cap_gib` | The cap in whole gibibytes when `cap_bytes` divides evenly, otherwise `null`. |
| `source` | `env_bytes`, `env_gib`, `setting`, or `default`. |
| `setting_gib` | The stored setting. `0` means the default is in use unless an environment variable wins. |
| `root` | Host path of the bound cache, or `null` when no cache is mounted and nothing has bound one. |
| `bytes`, `files` | Regular files under `root` after this call. Links are not counted. |
| `over_cap` | `bytes` is greater than `cap_bytes` (every remaining file is pinned, or a file could not be removed). |
| `pinned` | Files this process has written under the cache root since the root was bound. |
| `enforced` | Whether this call deleted or tried to delete. |
| `evicted_files`, `evicted_bytes` | What this call removed. Both are `0` when `enforce` is not set. |

```json
{"jsonrpc": "2.0", "id": 1, "method": "platform.cache_cap"}
```

```json
{"jsonrpc": "2.0", "id": 2, "method": "platform.cache_cap", "params": {"cap_gib": 8, "enforce": true}}
```

## How the cap is chosen

1. `REGIA_CACHE_CAP_BYTES`, when it is a positive integer (exact bytes). The legacy prefix is read
   when the current name is unset.
2. `REGIA_CACHE_CAP_GB`, when it is a positive integer (gibibytes).
3. `cap_gib` in `user://cache-cap.txt` when it is greater than zero. The file is one line,
   `cap_gib=<integer>`. It lives under the user directory so eviction cannot delete it.
4. Otherwise 20 GiB.

A missing file, a blank value, zero, or text that is not a positive integer is skipped. Gibibyte
values saturate instead of wrapping.

## What is kept

- Files this process has written under the bound cache root stay for the rest of the run, even
  when the tree is still over the cap. A `cache://` write pins the file. The scan runs when the
  cache is mounted, after a pipeline-cache save that lands inside the cache root, and when
  `enforce` is true. It does not run on every write.
- Symbolic links are not cache entries. They are not followed and they are not deleted, so a link
  cannot move a deletion outside the cache root.
- The cache root directory itself is never removed. Empty directories under it are removed only
  after a file was deleted.
- Equal modification times break ties by path, ascending, so the same tree always loses the same
  file.

## Errors

| Code | When |
|---|---|
| `cache_cap_bad_params` | `cap_gib` is not a whole number of gibibytes from 0 through 4294967295. |
| `cache_cap_io` | The cache tree or the setting file could not be read or written. |

A parameter of the wrong JSON type is the usual invalid-parameters error. `cap_gib` must be an
integer and `enforce` must be a boolean.
