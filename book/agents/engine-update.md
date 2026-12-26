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

On Windows, a binary that is running is moved aside, never written over. When another process holds it open
without delete sharing, the new copy waits in `.regia-update/pending/` and `--apply-pending` swaps it later
(`scheduled` lists those names). macOS installs from the `.dmg`. `--verify-only --artifact <name>.dmg` checks a
downloaded dmg, and an in-place install of a dmg is `unsupported_artifact`.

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

`--rollback`: `install_dir`, `rolled_back` (`from`, `to` and `files`, as in `previous` below). `--apply-pending`: `install_dir`,
`replaced`, `scheduled`. No flag: `version` (this build), `install_dir`, `previous` (`from`, `to`, `files` with
`name`, `had_old` and `scheduled`, or `null`), `pending` (names) and `pinned_keys` (the number of keys pinned in
this build).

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
| `bad_name` | A file to replace has an unsafe name, or a name is repeated |
| `swap_failed` | A swap failed part way; the old files are back |
| `swap_failed_unrecovered` | A swap failed and the undo also failed, or the journal is unreadable; `.regia-update/previous/` holds the old files |
| `no_previous` | `--rollback` with no kept version |
| `rollback_failed` | A kept file could not be put back |

## Trust keys

The release signer key is pinned in `regia_cli::commands::engine_update::PINNED_RELEASE_KEYS`. Making and keeping
that key is the release owner's step: see [Release signing](../user-guide/release-signing.md). Until a key is
pinned, pass the release's public key with `--trust-key`.

## Tests

`cargo test -p regia_update --features test-support --lib` covers the signature and sums rules (tampered file,
wrong signer, legacy signature, truncated download, unsafe names) and the swap (a running binary on both host kinds,
a refused Windows move aside and its later apply, a failure part way, a cut-off swap, rollback).
`cargo test -p regia_cli --test engine_update_cli` runs the command end to end with a throwaway key.
