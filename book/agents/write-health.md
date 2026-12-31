# Write health (agents)

A project can live on a network share, and a cook can be stopped halfway. `editor.write_health` says what
the editor worked around because of either one. It takes no parameters and has read permission.

```json
{"jsonrpc":"2.0","id":1,"method":"editor.write_health","params":{}}
```

```json
{
  "sync_unsupported": { "count": 4, "last": { "path": "/mnt/share/arena/levels/arena.level.ron", "error": "Operation not supported (os error 95)" } },
  "mode_skipped": { "count": 0, "last": null },
  "rename_retried": { "count": 0, "last": null },
  "waiting_sets": []
}
```

| Field | What it counts or lists | What to do |
|---|---|---|
| `sync_unsupported` | Saves on a volume that cannot flush a file. The save succeeded. A power cut soon after it can lose the file. | Keep a backup or commit often when the project stays on that share. |
| `mode_skipped` | Saves on a volume that keeps no permission bits. The save succeeded and the old file's bits were not copied. | Nothing. |
| `rename_retried` | Refused tries of a replace because another program held the target open. Each save tries up to six times over about 0.3 s. | When a save fails after its last try, close the program that holds `last.path`. |
| `waiting_sets` | Platforms whose cooked cache holds a complete set that a stopped cook published and did not move into place. | Nothing: readers already use that set. The next cook of the platform moves it. |

The three counts belong to this editor process and start at zero. `last` is the newest case of its kind,
with the path and the operating system's error, or `null`. The log holds one warning per kind and repeats at
debug level.

A full volume, a lost connection and a denied write still fail the save with an error, and the old file stays
as it was. The method itself has no error codes of its own.

## Cooked sets

A cook writes its outputs, their keys and the manifest into a staging directory in
`.regia/cooked/<platform>/` and publishes them with one rename. A cook that stops before the rename leaves the
previous set. One that stops after it leaves the new set. Either way `regia run`, the editor and
`regia package` read a complete set.

A tool that reads cooked files itself goes through `regia_asset::cook_set::read` (or `resolve` for a path), because a
published set may still be in `.cook-publish/`. A command that lists the directory can call
`regia_asset_pipeline::settle_cooked_cache` first, which moves a waiting set into place.

## Check a repair

To check that an interrupted cook is repaired, call `editor.write_health`, cook the platform it names in
`waiting_sets`, and call it again. The platform is gone from the list.
