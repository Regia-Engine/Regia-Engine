# `assets/.redirects.ron` (asset path redirects, v1)

Spec: `docs/specs/12-assets.md` § 4a. Proposed in ADR-14445. Registered in `cargo xtask check-formats` and
`regia upgrade-project` as `asset-redirects`.

`regia_asset::project_ops::move_asset` writes one entry per move: the old path, the moved asset's id
and its new path. When a path lookup (`AssetServer::id_for_path`, `load_path`) misses the manifest,
the asset server consults this table and logs one `info` line per old path (target `regia::asset`).
A path the manifest knows always resolves to that asset; a redirect never shadows it.

```ron
(
    format_version: 1,            // must be at most 1
    redirects: [                  // optional; written sorted by `from`
        (
            from: "assets/props/crate_old.png",            // the old path
            id: "5d0c8a3e-4b1f-4c62-9e07-3a41c2d87f10",    // the moved asset (nil when it had no .meta)
            to: "assets/props/crate.png",                  // where it is now
        ),
    ],
)
```

- Paths are project relative with the `assets/` prefix; a path without it, or with `\` separators,
  is normalized on load. An entry whose `from` equals its `to` is dropped.
- Chains collapse when a move is recorded: `a -> b` then `b -> c` stores `a -> c` and `b -> c`.
  A chain written by hand collapses on load (a nil id takes the id of the next hop), so every
  lookup is one hop and a re-save writes the collapsed table.
- Entries that form a cycle (`a -> b`, `b -> a`), or lead into one, are refused on load with an
  error naming the paths (ADR-14505). Merging tables (paks, then the project file) drops the
  entries that would close a cycle and logs them as a warning.
- Moving an asset onto a path that has a redirect removes that redirect. Moving it straight back
  (`b -> a` after `a -> b`) records nothing, so an undo leaves no entry.
- An empty table deletes the file. The file is hidden, so the import scan, the cook's source
  discovery and the content browser skip it.
- At most 16 MiB; a newer `format_version` is refused with an error naming the version.

## In a pak

The cook carries the table into each pak as one reserved entry: id
`72656469-7265-6374-0000-000000000001`, type path `regia_asset::Redirects`, bytes in the RON form
above. Each pak holds only the redirects whose asset it contains, so a chunked build splits the
table across its chunks. A pak with no such redirects has no entry, and its bytes are what they
were before redirects existed. A table that does not parse, or holds a cycle, fails the cook
(`PakWriteError::Redirects`, ADR-14505) rather than shipping without it. Texture and lightmap tier
paks do not carry the entry; the base or chunk pak that holds the asset does.

The asset server merges the entries of every mounted pak, then the project's own file (the project
wins for the same old path).
