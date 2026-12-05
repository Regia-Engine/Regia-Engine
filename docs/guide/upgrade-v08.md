# Upgrading a project to v0.8

This guide covers what changes for a project made with v0.7.x (v0.7.0, v0.7.1 or v0.7.2) when it moves to v0.8. Each
frozen content format moved at most one version step from what v0.7.2 shipped (`docs/specs/12-assets.md` § 4a).
The one-step rule was checked against `docs/formats/format-hashes-v0.7.2.ron` until the v0.8.0 release, and the xtask
test `v080_guide_truth` checks that this guide names every step and every new format in that table's move to the frozen
v0.8.0 table, `docs/formats/format-hashes-v0.8.0.ron` (ADR-11276, ADR-11358). The v0.7 guide (`docs/guide/upgrade-v07.md`) covers the move from v0.6.0.

## 1. The steps

1. Commit or back up the project. `regia upgrade-project --write` keeps a `<file>.bak` next to each file it rewrites.
   `--backup <dir>` also copies the whole project's source files to a dated folder before anything changes.
2. Dry run: `regia upgrade-project --project <dir>` (add `--json` for one machine-readable document). It lists every
   file it recognizes with its version and one of three statuses: `current`, `migrate` (an older version this engine
   upgrades) or an error (a newer version, or a file that does not parse).
3. Upgrade: `regia upgrade-project --project <dir> --write`. A second `--write` changes no byte.
4. Cook again: `regia cook`. Several cooked files moved (section 3), and a v0.8 cook writes them at the new version.
5. Rebuild every client and server together. The net wire is version 7 (section 4), and v0.7 peers cannot join v0.8
   peers.

Files v0.8 writes cannot be read by v0.7.x. Do not hand upgraded files back to a v0.7 build.

A project still on v0.7.0 is two steps behind on `hub-toml` (v0.7.1 shipped v2). Its migrator reads v1 and v2, so
one `--write` is enough.

## 2. Source files `regia upgrade-project --write` rewrites

| Format | v0.7.2 → v0.8 | What changes | What to do |
|---|---|---|---|
| `scene` (`.level.ron`, `.prefab.ron`) | 14 → 15 | Optional terrain `grid_origin_m` and `world_depth_m`, and the look's optional `band_bounds_final_exposure` (ADR-10404) | Run `--write`. Absent fields keep the old meaning (origin `[0, 0]`, depth equal to the width) |
| `animgraph` (`.animgraph.ron`) | 4 → 5 | New nodes `FullBodyIk` (1 to 16 effectors) and `HandGrip` (ADR-10498) | Run `--write` (the version number is the only change) |
| `audiopatch` (`.audiopatch.ron`) | 2 → 3 | A binding's `source` is `Component` (the default) or `Resource`, which reads a named reflected resource (ADR-10469) | Run `--write`. A v1 or v2 file that already says `source: resource` is refused |
| `matgraph` (`.matgraph.ron`) | 5 → 6 | Optional per-render-profile switch values (`SwitchDecl::tiers`) and optional Code-node `outputs` (ADR-10496) | Run `--write`. The cooked material graph stays at v1 |
| `matfunc` (`.matfunc.ron`) | 4 → 5 | Optional Code-node `outputs` inside material functions (ADR-10496) | Run `--write` |
| `matinst` (`.matinst.ron`) | 2 → 3 | Same fields. `parent` may name another `.matinst.ron` (chains up to 8 deep; a repeated path is `instance_cycle`) (ADR-10463) | Run `--write` (the version number is the only change) |
| `meta` (`.meta`) | 2 → 3 | Fracture settings gain optional `bias`, `impact_at`, `clusters` and `spread`, and the `fracture` block gains `support_box` and `sites` (ADR-10405, ADR-10569) | Run `--write` (comments are kept). It drops `support_box` and `sites` from a v2 block that named them, since a v2 importer ignored both |
| `net-settings` (`config/net.ron`) | 4 → 5 | `prediction.max_correction_speed_mps` (default 5 m/s; caps the drawn correction after a loss burst; `0` turns the cap off) (ADR-10900) | Run `--write`. A v1 to v4 file also loads with the default |
| `hub-toml` (`hub.toml`) | 2 → 3 | Optional `limits.per_address_ceiling_per_sec` and `limits.peers_per_address` (ADR-10900, ADR-11115) | Run `--write` (it also reads a v0.7.0 v1 file) |
| `rules-ron` (`.rules.ron`) | 1 → 2 | Optional top-level `pause:` policy patch (ADR-10374) | Run `--write` (the version number is the only change) |
| `scatter` (`.scatter.ron`) | 2 → 3 | Optional set-level `placement_origin` (`MapEdge`, the default, or `World`). The cooked payload moves to v2 (ADR-10530) | Run `--write`, then cook. A cooked v1 payload still loads |
| `soft` (`.soft.ron`) | 1 → 2 | Optional `plasticity`, allowed only on shape-matching models. Cooked `.soft.bin` stays v1 (ADR-10405) | Run `--write` |
| `terrain-mesh-layers` (`<map>.meshlayers.ron`, `<map>.passages.ron`) | 1 → 2 | Optional layer fields `render_only` and `cover`; a passages file steps with no shape change (ADR-10408) | Run `--write`. A v1 file also reads as v2 |
| `ui` (`.ui.ron`) | 11 → 12 | Widgets `lobby_room`, `lobby_chat` and `join_status` (ADR-10499) | Run `--write` (the version number is the only change) |
| `luastate` (`.luastate`, and the Lua section of a save) | 1 → 2 | Each mod's state records its `mount` (ADR-10405) | Nothing for saves: a v1 section decodes with no mount. `--write` rewrites standalone `.luastate` files |

New source formats in v0.8 that `--write` migrates from their unversioned or older shape:

- `kit-manifest` (`<kit>/kit.json`, registered at v2): adds `format_version`, separate from the kit's own `version`,
  and an optional `grid_m` (ADR-10404). A `kit.json` without `format_version` is v1; `--write` inserts the field and
  invents no `grid_m`.
- `terrain-overview` (`<name>.overview.json` beside the overview image, registered at v2, the number the writer
  already stamped since ADR-8871): `--write` migrates a v1 descriptor (ADR-10404). The runtime cache does not
  migrate: a v1 pair is a cache miss and bakes again.
- `fog-sight` (`.sight.ron`, v1): a team's sight radii by class and kind (ADR-10405, ADR-10473). A file with no
  version is stamped v1 by `--write`.

New formats at v1 with nothing to migrate: `ai-goap` (`.goap.ron`), `dsp-graph` (`config/audio_graph.ron`),
`rig-graph` (`.riggraph.ron`, editor only), `modeling-document` (`.model.ron`, editor only), `netdemo-set`
(`*.netdemoset.ron`) and `visual-log` (`*.vislog`). `upgrade-project` lists them and refuses a newer version.

`physics-layers` (`config/physics.ron`, registered at v2) gives each collision layer a stable id. A v1 file (layers by
name, no version) loads as v2 with each id equal to the old list position, and the editor writes v2 on its first
layer-matrix edit. `upgrade-project` does not rewrite it yet (ADR-10531).

## 3. Cooked files, recordings and saves

| Format | v0.7.2 → v0.8 | What to do |
|---|---|---|
| `pak` (`.fpak`) | 1 → 2 | Re-cook: v2 entries carry a content hash checked on first read (`pak_entry_corrupt` on a mismatch, ADR-10539). A v1 pak still loads unchecked, and `--write` also rewrites it |
| `terrain-mesh-layers-cooked` (`<map>.meshlayers`) | 2 → 3 | Re-cook (or `--write`): v3 adds packed support pages (ADR-10407). v1 and v2 files load by building the pages. A v2 file's `content_hash` becomes the v3 hash, so every lockstep peer must run v0.8 |
| `baked-gi` (`.fgiv`) | 5 → 6 | A fifth record per probe for up to three extra suns (ADR-10494). Bake again, or `--write` (an old file reads with an empty extra-sun record). A v0.7 reader refuses v6 |
| `netdemo` (`.netdemo`) | 1 → 2 | Nothing: a v1 file is a valid uncompressed v2 file, and v2 adds compressed chunks and the `own` view (ADR-10748, ADR-10868). `--write` rewrites only the version word |

New in v0.8, nothing to migrate: `match-save` (`<save>.matchsave`, v1; `regia match upgrade <file>` rewrites one save,
spec 123) and `detlog` (`.detlog`, the deterministic-simulation input log, registered at v2: v2 adds the start save,
log id and content hash, and a v1 log still reads with no start save, ADR-10372).

## 4. Not files: the net wire

`REGIA_NET_WIRE_VERSION` is 7 (6 in v0.7.x). Wire 7 reserves the multiplayer pause frames and the spectator connection
class (ADR-10449); every later v0.8 wire change fills those reservations inside wire 7. Peers on different wire
versions refuse each other at the handshake, so ship clients, listen servers and dedicated servers from the same build.
Captures (`.netcapture`), lockstep replays (`.lsreplay`) and net demos belong to the protocol that wrote them.

## 5. Engine-repository files

These are read by `cargo xtask` in the engine repository, never by a project: nothing to do.

| Format | v0.7.2 → v0.8 | What changes |
|---|---|---|
| `perf-budgets` (`docs/perf/budgets.ron`) | 1 → 2 | A new `EventsPerOp` statistic (ADR-10860). An older xtask refuses v2 |
