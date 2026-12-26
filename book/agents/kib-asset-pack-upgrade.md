# Install-chunk replacement, DLC staging and pack upgrades

How Regia replaces packaged `Delivery::Install` chunks transactionally, cleans up DLC staging
directories on failure, and migrates `.fpak` archives in `regia upgrade-project` (ADR-16592).

## Transactional install-chunk replacement (`regia_update::content_replace`)

Inside a running game, `ContentManager` mounts packaged `Delivery::Install` chunks (`base.fpak`
and any additional install chunks) from `content/` and refuses to overwrite them while mounted.
`regia_update::content_replace` provides the transactional replacement path for launchers,
patchers and pre-mount startup hooks:

- `ContentReaderGuard::acquire(content_dir)`: acquires a shared reader lock on
  `content_dir/.content-readers.lock` (plus an in-process reader counter). Any live reader causes
  replacement to refuse immediately with `chunk_in_use` before staging or touching any file.
- `replace_install_chunks(content_dir, published, options)`:
  1. Verifies `mounted_chunks` overlap and acquires the exclusive lock on `.content-readers.lock`.
  2. Recovers any interrupted prior swap recorded in `.install-chunk-swap.journal.json`.
  3. Reads `content-manifest.ron` and `content-trust.ron` (failing closed with
     `content_signature_invalid` if the trust file is unreadable).
  4. Verifies the published manifest signature before parsing (`PublishedContent::Directory` or
     `PublishedContent::Host`), checks platform and `compatible_with`, and enforces `sequence`
     rollback protection (`content_manifest_rollback`).
  5. Stages replacement paks into a per-call hidden sibling directory
     (`.install-chunk.<pid>-<n>.staging`) wrapped in an RAII cleanup guard and checks exact file
     length (`chunk_size_mismatch`), `PakReader::open` (`chunk_unreadable`), and full streaming
     BLAKE3 (`chunk_integrity_mismatch`).
  6. Writes `.install-chunk-swap.journal.json` (format version 1) before moving the first live
     file, moves replaced files to `.install-chunk.<pid>-<n>.previous`, renames staged files into
     place with `content-manifest.ron` last, syncs the directory, removes the journal and optional
     stale `content-manifest.adopted.*` files in `install_dir`, and drops the RAII guards.
  7. On any rename or write error, rolls every moved file back from `.previous` in reverse order
     and removes the journal, staging and backup directories.
- `recover_install_chunk_swap(content_dir)`: recovers a package after a crash or power cut while
  `.install-chunk-swap.journal.json` was on disk, restoring original files and cleaning up
  staging/backup folders.

### Error codes (`ContentReplaceError::reason`)

| Code | Meaning |
|---|---|
| `manifest_missing` | Packaged or published `content-manifest.ron` is missing. |
| `manifest_version` | Manifest format version is newer than this build reads. |
| `content_manifest_rollback` | Verified published manifest has a lower `sequence` than the packaged manifest. |
| `content_signature_invalid` | Manifest signature failed verification or `content-trust.ron` did not read. |
| `content_signature_missing` | Package requires signed manifests and the publisher served no `.sig`. |
| `chunk_not_found` | Requested chunk name is not listed in the published manifest. |
| `chunk_not_install` | Requested chunk does not have `delivery: Install`. |
| `chunk_in_use` | An active `ContentReaderGuard`, `mounted_chunks` entry, or mid-swap busy error blocked replacement. |
| `chunk_base_mismatch` | Published manifest is for another platform or an unaccepted build id. |
| `chunk_size_mismatch` | Staged chunk pak length differs from the manifest entry. |
| `chunk_integrity_mismatch` | Staged chunk pak BLAKE3 differs from the manifest entry. |
| `chunk_unreadable` | Staged chunk pak did not open with `PakReader::open`. |
| `source_unreachable` | Published directory or HTTP host could not deliver the manifest or pak. |
| `source_not_supported` | Published host URL scheme is refused (plain `http://` off loopback without override). |
| `bad_params` | Invalid chunk name, manifest syntax, or corrupt swap journal. |
| `io` | Filesystem error (after clean rollback when a swap step failed). |

### Agent-protocol surface

No duplicate RPC verb is added. Inspect and check content updates with the established verbs
documented in [Content chunks](content-chunks.md), [Signed content manifests](content-trust.md),
and [Self-update (agents)](update.md):

- `content.chunks` / `content.check_host` / `content.update` / `content.adopt_dlc`
- `update.status` / `update.check`

```json
{"method": "update.status", "params": {}}
```

```json
{"method": "content.check_host", "params": {"base_url": "http://127.0.0.1:9/game"}}
```

## DLC staging cleanup (`regia_asset_pipeline::chunks::write_dlc`)

`write_dlc` cooks into a per-call `.staging` folder and stages `<dlc>.chunk.ron` there before
publishing. RAII guards remove both the `.staging` and rollback `.previous` directories on every
exit path, and a rename error rolls back any files already moved into the output directory.

## Project upgrade for `.fpak` archives (`regia upgrade-project`)

`regia upgrade-project` registers the `pak` format (`*.fpak`, `FPAK` v1 -> v2) through
`migrate_pak`, calling `regia_asset::upgrade_pak_bytes`. Dry-run reports `v1 -> v2` or
`up to date` without modifying files; `--write` backs up v1 files to `.fpak.bak`, writes valid v2
paks readable by `PakReader::open` with verified per-entry BLAKE3 hashes, leaves current v2 files
untouched, and refuses the run with nothing written when any `.fpak` is corrupt or staging fails.
