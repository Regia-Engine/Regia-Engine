# Release signing

Every engine release publishes `SHA256SUMS` and `SHA256SUMS.minisig` next to its archives. `regia update` refuses
to install, and `regia update --verify-only` refuses to pass, any archive whose hash is not in a `SHA256SUMS`
signed by a trusted key (ADR-15344). This page is the release owner's checklist. The engine, its tests and its
agents never make, store or use the real key.

## Make the key (once)

1. On an offline machine, install the stock `minisign` tool.
2. Run `minisign -G -p regia-release.pub -s regia-release.key` and give a strong password. Do not pass `-W`: the
   secret key stays encrypted.
3. Keep `regia-release.key` and its password off every repository, CI system and shared drive. Keep an offline
   backup in a second place.
4. `regia-release.pub` holds an untrusted comment line and the public key line (`RW...`). Only the public key line
   goes into the engine.

## Pin the public key

Put the public key line into `PINNED_RELEASE_KEYS` in `crates/regia_cli/src/commands/engine_update.rs` through a
reviewed change. The unit test `this_build_pins_at_most_two_keys_that_parse` fails when a pinned line does not
parse or when more than two are pinned. Until a key is pinned, every update needs `--trust-key`.

## Sign each release

In the folder that holds the release archives:

```bash
sha256sum regia-v<ver>-linux-x86_64.tar.gz regia-v<ver>-windows-x64.zip regia-v<ver>-macos-arm64.dmg > SHA256SUMS
minisign -Sm SHA256SUMS -s regia-release.key -t "regia v<ver>"
```

`minisign -Sm` writes `SHA256SUMS.minisig` in the prehashed mode, which `regia update` requires. The `-t` text is the
trusted comment: it is signed, and `regia update --json` prints it as `trusted_comment`. Upload both files with the
archives. Check the result before publishing:

```bash
regia update --from . --verify-only --trust-key regia-release.pub --artifact regia-v<ver>-linux-x86_64.tar.gz
```

## Publish files under their digest (optional)

A file named after its SHA-256 never changes under its name, so a cache can keep it for good and a half-uploaded release
cannot mix two versions. Rename each archive to its digest from `SHA256SUMS` and keep the ending, for example
`3b7c....tar.gz`. Leave the readable names in `SHA256SUMS`: `regia update` finds the file under either name. Upload the
files first and `SHA256SUMS` with its signature last.

## Rotate the key

1. Make the new key as above.
2. Pin both public key lines (the limit is two) and ship a release signed with the old key.
3. Sign later releases with the new key. Builds that pin both accept them.
4. Once the builds that pin only the old key are retired, remove the old line in a reviewed change.

A key that leaks is removed from `PINNED_RELEASE_KEYS` at once, and the next release is signed with a new key.
Builds that pin only the leaked key must be replaced by hand.

## Games

A game's own self-updater uses its own Ed25519 keys (`regia update keygen`, [Ship self-updates](../how-to/ship-self-updates.md)).
A game release can also publish a minisign-signed `SHA256SUMS` for players who download by hand, made the same way
with the game's own minisign key. `regia update --from DIR --verify-only --trust-key <game key> --artifact <archive>`
checks it.
