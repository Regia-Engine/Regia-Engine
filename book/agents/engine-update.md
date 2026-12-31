# Engine update and release verification

`regia update` without a subcommand updates the engine's own binaries (`regia`, `regia-editor`) from a
downloaded release folder, checks a release without installing it, rolls back to the kept version, and reports
what is kept or scheduled (ADR-15344). The subcommands `keygen`, `manifest` and `verify` are the game
self-update tools and are unchanged ([Ship self-updates](../how-to/ship-self-updates.md)).

```bash
regia update --from DIR --verify-only [--trust-key KEY]... [--artifact NAME] [--json]
regia update --from DIR [--trust-key KEY]... [--artifact NAME] [--install-dir DIR] [--json]
regia update --rollback [--install-dir DIR] [--json]
regia update --apply-pending [--install-dir DIR] [--json]
regia update [--install-dir DIR] [--json]
regia update --from DIR --generations ROOT [--trust-key KEY]... [--artifact NAME] [--json]
regia update --generations ROOT [--rollback] [--json]
regia update --check-url URL [--trust-key KEY]... [--artifact NAME] [--json]
```

## What is checked, in order

1. `DIR/SHA256SUMS` and `DIR/SHA256SUMS.minisig` are read with size caps (1 MiB and 4 KiB).
2. The signature's key id picks one trusted key. The trusted keys are the keys pinned in the build plus every
   `--trust-key`. At most two keys are trusted at a time. `--trust-key` takes a minisign public key line
   (`RW...`) or the path of a minisign `.pub` file.
3. The signature and its global signature over the trusted comment are checked. Only then is `SHA256SUMS` parsed.
   The legacy non-prehashed minisign mode is refused.
4. The archive is chosen: `--artifact NAME`, or the one listed entry that ends `-linux-x86_64.tar.gz` (Linux
   x86-64) or `-windows-x64.zip` (Windows x86-64).
5. An install first copies the archive to `<install>/.regia-update/download-<pid>.part`, so the file checked is the
   file unpacked. `--verify-only` reads the archive where it is.
6. The archive's SHA-256 is streamed and compared with its signed line. A changed or cut-short file fails here, and
   the copy is removed. `--verify-only` stops here and writes nothing.
7. The archive is unpacked into `<install>/.regia-update/unpacked-<pid>/` with the safe unpacker. `regia` (and
   `regia-editor` when present, with `.exe` on Windows) are taken from the top of the archive or its one top
   folder.
8. Each binary is staged, re-hashed, journaled and swapped. The replaced files are kept in
   `<install>/.regia-update/previous/` for `--rollback`.

On Windows the install folder is turned into its verbatim form (`\\?\C:\...`) once, and the check, the unpacking, the
swap and the rollback all use that form, so a long install path is written where it was checked. `install_dir` in the
results is the plain form. A named pipe, a device or a folder in the place of a release file is refused at once
(ADR-16830).

On Windows, a binary that is running is moved aside, never written over. When another process holds it open
without delete sharing, the new copy waits in `.regia-update/pending/` and `--apply-pending` swaps it later
(`scheduled` lists those names). macOS installs from the `.dmg`. `--verify-only --artifact <name>.dmg` checks a
downloaded dmg, and an in-place install of a dmg is `unsupported_artifact`.

## Files named after their digest

A release file may be published under its SHA-256 instead of its readable name: `<64 hex digits>.tar.gz`. `SHA256SUMS`
still lists the readable name, and `--artifact` still takes it. `--from DIR` uses the digest-named file when the folder
has one. A file whose content is not the digest in its name is refused (`name_not_digest`), and so is a signed list that
gives such a name another digest.

## Generations: whole releases side by side

`--generations ROOT` installs into a folder that keeps complete releases beside each other instead of swapping files in
the install folder. `ROOT` must be an absolute path or relative to the current folder; it is created when absent.

- The archive is verified as above, unpacked into `ROOT/generations/<sha256>/`, and flushed to disk. Then
  `ROOT/current.json` is replaced with one rename. A run that stops earlier leaves the old release current and unchanged.
- The current and the previous release are kept. `--rollback` switches back; a second rollback switches forward again.
- `regia update --generations ROOT --json` reports `current`, `current_dir` and `previous`. Start `regia` and
  `regia-editor` from `current_dir`. Nothing starts them from there by itself.
- Close programs that run from an older release before you install twice: only two releases are kept.

## Check a release site

`--check-url URL` fetches `URL/SHA256SUMS` and `URL/SHA256SUMS.minisig`, verifies them and reports what they list. It
downloads no archive and writes nothing. The address layout is provisional (ADR-16852). The check proves who signed the
list; it does not prove that the list is the newest one.

## Agent method

`release.published_check { dir, trust_keys }` (tool `release_published_check`, read-only, editor host) makes the same
checks over a folder. `trust_keys` is an array of one or two minisign public key lines; pinned keys are not used.

```json
{"method": "release.published_check", "params": {"dir": "/abs/release", "trust_keys": ["RW..."]}}
```

Result: `ok`, `dir`, `signer`, `trusted_comment`, `files`, `checked`, `missing` and `problem_count`. Each file has `name`,
`object` (its digest name), `sha256` and `state`: `ok`, `missing`, `name_not_digest`, `hash_mismatch` or `io`. `ok` is true
when at least one listed file is in the folder and none of those is refused. Files that are absent are only counted.
Errors: `release_dir`, `no_pinned_key` (an empty `trust_keys`), `too_many_keys`, `bad_key`, `bad_signature_file`,
`wrong_signer`, `bad_signature`, `bad_sums`, `name_not_digest`, `io`, and `F0002` for a missing parameter.

## JSON results

Every result has `ok`. A failure prints `{"ok": false, "error": {"code": "...", "message": "..."}}` on stdout and
exits 1. A usage error (conflicting flags) exits 2.

`--from` (with or without `--verify-only`):

| Key | Meaning |
|---|---|
| `verified` | `true`: the signature and the archive hash passed |
| `artifact`, `sha256`, `size` | The checked archive, its signed SHA-256 (lowercase hex) and its byte size |
| `signer` | The signature's key id, 16 uppercase hex digits |
| `trusted_comment` | The signed trusted comment |
| `entries` | The number of lines in `SHA256SUMS` |
| `installed` | `false` for `--verify-only`, `true` after a swap |
| `install_dir`, `replaced`, `scheduled`, `kept` | After a swap: the folder, the names swapped now, the names waiting for `--apply-pending`, and the version kept for rollback |

`--from DIR --generations ROOT`: the keys above down to `entries`, then `installed` (`false` when that release was already
current), `generations` (`ROOT`), `current` (`id`, `name`), `current_dir` and `previous` (`id`, `name`, or `null`).
`--generations ROOT` with or without `--rollback`: `generations`, `current`, `current_dir`, `previous`. `--check-url`:
`verified`, `url`, `signer`, `trusted_comment`, `entries`, and `artifact`, `object` and `sha256` of this host's archive
(`null` when the list has none).

`--rollback` without `--generations`: `install_dir`, `rolled_back` (`from`, `to` and `files`, as in `previous` below).
`--apply-pending`: `install_dir`, `replaced`, `scheduled`. No flag: `version` (this build), `install_dir`, `previous`
(`from`, `to`, `files` with `name`, `had_old` and `scheduled`, or `null`), `pending` (names) and `pinned_keys` (the
number of keys pinned in this build).

## Error codes

| Code | Meaning |
|---|---|
| `no_pinned_key` | No key is pinned in this build and no `--trust-key` was given |
| `too_many_keys` | More than two trusted keys |
| `bad_key` | A trusted key does not parse as a minisign Ed25519 public key |
| `bad_signature_file` | `SHA256SUMS.minisig` is missing, too large, malformed, or uses the legacy mode |
| `wrong_signer` | The signature's key id is not one of the trusted keys |
| `bad_signature` | The key id is trusted but the signature or the global signature does not verify |
| `bad_sums` | `SHA256SUMS` is missing, too large, or has a malformed, unsafe or repeated line |
| `not_listed` | `--artifact` names a file that `SHA256SUMS` does not list |
| `hash_mismatch` | A file's SHA-256 differs from its signed line (changed, cut short, or changed after staging) |
| `io` | A read or write failed |
| `unsupported_host` | No `--artifact` and this host has no release archive name to pick |
| `no_artifact` | No listed entry matches this host |
| `ambiguous_artifact` | More than one listed entry matches this host; pass `--artifact` |
| `unsupported_artifact` | The archive is not `.tar.gz`/`.tgz` or `.zip` (a `.dmg` can only be checked) |
| `unpack_failed` | The archive does not unpack safely |
| `binary_missing` | The archive has no `regia` binary at the top or in its one top folder |
| `bad_install_dir` | On Windows, `--install-dir` is a device name (`\\.\...`), not a folder |
| `bad_name` | A file to replace has an unsafe name, or a name is repeated |
| `swap_failed` | A swap failed part way; the old files are back |
| `swap_failed_unrecovered` | A swap failed and the undo also failed, or the journal is unreadable; `.regia-update/previous/` holds the old files |
| `no_previous` | `--rollback` with no kept version |
| `rollback_failed` | A kept file could not be put back |
| `name_not_digest` | A file or list entry is named after a SHA-256 its content does not have |
| `not_published` | `--check-url`: the address has no `SHA256SUMS` or no `SHA256SUMS.minisig` |
| `list_unreachable` | `--check-url`: a network failure, a web page instead of a file, or a file over its size cap |
| `program_missing` | The archive to install as a generation has no `regia` |
| `busy` | Another install or rollback works in the same `--generations` folder |
| `bad_pointer` | `current.json` is damaged or from a newer version |
| `generation_missing` | The generation to switch back to is no longer complete |

## Trust keys

The release signer key is pinned in `regia_cli::commands::engine_update::PINNED_RELEASE_KEYS`. Making and keeping
that key is the release owner's step: see [Release signing](../user-guide/release-signing.md). Until a key is
pinned, pass the release's public key with `--trust-key`.

## Tests

`cargo test -p regia_update --features test-support --lib` covers the signature and sums rules (tampered file,
wrong signer, legacy signature, truncated download, unsafe names) and the swap (a running binary on both host kinds,
a refused Windows move aside and its later apply, a failure part way, a cut-off swap, rollback).
The same command covers digest names, the fetched list and generations (a switch cut off at every stage).
`cargo test -p regia_cli --test engine_update_cli` runs the command end to end with a throwaway key, also in an
install folder with a path longer than 300 characters and with a named pipe in the release folder.
