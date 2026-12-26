# Signed content manifests and chunk size budgets

A game that downloads chunks ([Content chunks](content-chunks.md)) trusts the content manifest it fetches: the manifest
holds the BLAKE3 hash of every chunk, so whoever serves the manifest decides what the game installs. `https://`
authenticates the connection to the host, not the studio that published the build. A CDN, a mirror or a compromised
static host can serve any manifest it likes. Signed manifests close that gap (ADR-2710): the studio signs each
manifest offline with a private Ed25519 key, and the game adopts a fetched manifest only when the signature verifies
under a public key it shipped with.

This page also covers the chunk size-budget gate for CI (`regia assets chunks --max-size`) and the `https://` shared
cook cache ([Shared cook cache](cook-cache.md)).

## Set up signing

1. Make a key pair, outside the project:

   ```sh
   regia assets keygen --out ~/.config/regia/keys/mygame-content.key
   ```

   It writes the private key (owner-only: mode 0600 on Unix, a DACL for this account, `SYSTEM` and `Administrators`
   on Windows; never replacing an existing file) and prints the key id and the public key, `ed25519:<64 hex digits>`. A path inside the project directory is refused with
   `content_key_in_project`: the key would be committed and shipped. Keep it in a password manager or a secrets store
   too; a lost key means shipping a build that trusts a new one.
2. List the public key in `Regia.toml`:

   ```toml
   [content]
   base_url = "https://cdn.example.com/mygame"
   trusted_keys = ["ed25519:3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c"]
   signature_policy = "required"   # or "optional" while hosts start publishing signatures
   ```

   `regia cook` and `regia package` write the keys to `content-trust.ron` next to the content manifest
   (`docs/formats/content-trust.md`). At most two keys: the current one and the next one.
3. After `regia package`, sign the manifest you upload:

   ```sh
   regia assets sign dist/linux/chunks --key ~/.config/regia/keys/mygame-content.key
   ```

   It writes `content-manifest.ron.sig` next to `content-manifest.ron` (`docs/formats/content-signature.md`), checks
   that the signature verifies, and warns when the key is not in the project's `trusted_keys`. Upload both files to
   `<base_url>/<build_id>/`. Re-sign after any change to the manifest: the signature covers its exact bytes.

**Rotating a key.** Ship a build whose `trusted_keys` lists the old and the new key. Once players have it, sign with
the new key. A later build may drop the old key.

## What the game does

At startup `ContentManager` reads `content-trust.ron` from the content directory. Without it nothing changes: fetched
manifests are accepted over `https://` (and over plain `http://` from this machine only, ADR-2138).

With it, `ContentManager::update_from_host` (agent: `content.update`) fetches `<base_url>/latest.ron`, the named
build's `content-manifest.ron` and its `content-manifest.ron.sig`, and checks the signature against the manifest's
bytes **before** it parses the manifest. Then the manifest must be for this platform and a build this game accepts
(its own or one in `compatible_with`). A verified manifest whose `sequence` is lower than the running one is refused
with `content_manifest_rollback` (ADR-14077). An equal sequence still adopts, including two v1 files that both read
as sequence 0. Only then is it adopted: chunks whose hash changed read `NeedsUpdate` (an
`install` chunk shipped in the package too, since only a fetched copy may replace it), mounted chunks whose hash did
not change stay mounted, and the `http` source moves to the new build's folder. When the signature verifies, the
install directory keeps the exact signed bytes in `content-manifest.adopted.ron`, the signature in
`content-manifest.adopted.ron.sig`, and the BLAKE3 of the packaged manifest bytes in
`content-manifest.adopted.packaged-hash`. Those files are written before the running manifest changes. The packaged
`content-manifest.ron` stays in place. The next open uses the adopted bytes only when the signature verifies against
this content directory's trust record, the platform matches, the packaged manifest accepts the adopted build, and
either the adopted sequence is strictly greater or the sequences are equal and the packaged bytes are unchanged. A
lower sequence never wins. A missing signature, a failed check, or a trust record that did not read keeps the
packaged manifest. Sidecar `<chunk>.chunk.ron` files beside the packaged manifest are applied to whichever manifest
wins.

An update that adopts a manifest that is not verified (`unsigned` under `optional`, or `not_configured`) removes the
three adopted files before the running manifest changes, so the next open uses the packaged manifest, not an older
signed build. A packaged `content-manifest.ron` that does not read for any reason other than "not found" fails the
update with `io`. Every adopted or install-directory entry file is read with a 16 MiB cap
(`MAX_MANIFEST_FILE_BYTES`, the host-fetch cap): a larger adopted manifest keeps the packaged one (with a warning),
and a larger `<chunk>.chunk.ron` is skipped unread.

The open checks the adopted build against the **packaged** manifest's `compatible_with`; a fetch checks against the
**running** one. So a chain A (packaged) → B → C, where C lists B but not A, is adopted live and refused after a
restart, and the game falls back to A. Keep every shipped packaged build in `compatible_with` when you chain updates
(ADR-14194).

On any failure, including a failure to write those install-directory files, the running manifest, every chunk state
and the sources are unchanged, and the error is one of the codes below. A trust record that does not read (newer
version, a bad key, three keys) refuses every update: the game never falls back to unsigned content because its
trust record broke.

A signed DLC entry is `<build_id>/<chunk>.chunk.ron` plus `<chunk>.chunk.ron.sig`, checked under a different domain
than the manifest (`regia-content-chunk-entry-v1`) so a manifest signature cannot be replayed as an entry.
`ContentManager::adopt_signed_dlc_from_host` writes those exact bytes under the install directory before it adds the
entry, and the next open checks the signature before it lists the chunk (agent: `content.adopt_dlc`). Replacing an
`install` chunk inside a package directory runs outside active readers through
`regia_update::content_replace::replace_install_chunks`
([Install-chunk replacement and pack upgrades](kib-asset-pack-upgrade.md)).

## Agent methods

| Method | Class | Params and result |
|---|---|---|
| `content.update` | play | `{ base_url? }` (default: the game's content base URL). Fetch, verify, adopt. Returns `{ previous, build_id, changed, removed, signature }`. Refused while any chunk is queued, waiting for an unmetered network (`WaitingForUnmetered`), downloading, verifying or paused, or when a mounted chunk would change (`chunk_in_use`: unmount it first). Waits for the host, so call it from a launcher, a loading screen or a tool, not every frame. |
| `content.adopt_dlc` | play | `{ chunk, base_url? }` (default `base_url`: the game's content base URL). Fetch `<build_id>/<chunk>.chunk.ron` and its `.sig` for the running build, verify under `regia-content-chunk-entry-v1`, write both under the install directory, add the chunk. Returns `{ chunk, build_id, file, size, delivery, state }`. Needs a trust record: an unsigned entry is always refused. `bad_params` for a missing `chunk`, no base URL, or a chunk the manifest already lists. |
| `content.check_host` | read | `{ base_url }`: unchanged, plus `signature`; with trusted keys it fails with the signature codes below, like `content.update`, but adopts nothing. |

```json
{ "jsonrpc": "2.0", "id": 1, "method": "content.adopt_dlc", "params": { "chunk": "expansion_1" } }
```

`signature` is `{ state, key_id, policy, trusted_keys }`: `state` is `verified` (with the signing `key_id`),
`unsigned` (policy `optional`, no signature on the host) or `not_configured` (the game trusts no key); `trusted_keys`
lists the key ids the game trusts.

## Error codes

| Code | Where | Meaning and fix |
|---|---|---|
| `content_signature_invalid` | `content.update`, `content.check_host`, `content.adopt_dlc`, `update_from_host` | The `.sig` file is malformed, names a key the game does not trust, or does not match the manifest bytes; or `content-trust.ron` did not read; or the build lacks the `content-signing` feature. Re-sign the uploaded manifest with a trusted key; check that the CDN serves the files unmodified. |
| `content_signature_missing` | same, `content.adopt_dlc`, `adopt_signed_dlc_from_host` | The game requires signatures and the host serves no `content-manifest.ron.sig`, or a DLC entry has no trust record or no `.sig`. Upload it, or use `signature_policy = "optional"` for the switch-over of manifests. A host DLC entry always needs a signature. |
| `content_manifest_rollback` | `content.update`, `content.check_host`, `update_from_host` | The signature verified and the fetched manifest's `sequence` is below the running one. Publish a new manifest with a higher sequence. |
| `chunk_in_use` | `content.update`, `content.adopt_dlc` | A chunk is in flight or mounted with a changed hash. Wait, or unmount. |
| `io` | `content.update`, `content.adopt_dlc` | An install-directory file (adopted manifest, signature, packaged hash, DLC entry) did not write or remove, or the packaged `content-manifest.ron` did not read for a reason other than "not found". The running manifest is unchanged. Check the install directory's permissions and free space. |
| `content_key_in_project` | `regia assets keygen`, `regia assets sign` | The private key path is inside the project directory (symlinks resolved). Use a path outside every repository. |
| `content_size_budget` | `regia assets chunks --budget`, cook, package | A chunk or the total is over its budget (CLI exit 1). See [Chunk size budgets](content-budgets.md). |
| `content_size_unmeasured` | same | Disk measure and a chunk has no pak yet. Cook or package first, or measure `cooked`. |
| `content_size_stale` | same | A pak exists but is not the current build's (length, BLAKE3, build id or target). Cook or package again. |
| `content_size_unknown` | same | The manifest or a pak could not be read. |
| `content_size_overflow` | same | The sum of the chunks overflowed 64 bits. |
| `content_budget_policy` | same, Project Settings, `editor.content_chunks_set_budget` | `[content.budgets]` is malformed (unknown key, bad size or measure). |
| `content_budget_baseline` | `regia assets chunks --baseline` | The baseline report is another version, target or measure. |

`content.update` also answers the host codes of `content.check_host` ([Content chunks](content-chunks.md)):
`bad_params` (no `base_url` and no configured one), `manifest_missing`, `chunk_base_mismatch` (another platform or a
build the game does not accept), `source_not_supported` and `source_unreachable`. `content.adopt_dlc` answers
`manifest_missing` (the app has no content manifest or no `ContentPlugin`, or the host serves no manifest),
`source_not_supported` and `source_unreachable` the same way.

## Chunk size budgets in CI

```sh
regia assets chunks --platform android --budget --json
regia assets chunks --platform android --max-size 150MiB --max-total 1GiB --json   # explicit overrides
```

The limits are the project's `[content.budgets]` policy (per project, per target, per chunk) with the flags as
explicit overrides; the cook and the package enforce the same policy. Each chunk is measured (`--measure disk`, the
default: the pak's bytes bound to the current build; `--measure cooked`: the decompressed cooked bytes, which are not
a resident-memory or VRAM estimate; `memory` is the old name). Any problem prints the table (or the JSON) and exits 1
with the first problem's code. The policy, precedence, evidence and JSON are on
[Chunk size budgets](content-budgets.md).

## `https://` shared cook cache

`[cook.shared_cache] path = "https://cache.example.com/regia"` stores entries over TLS with the same layout and the
same whole-entry semantics as `http://` and the directory backend. Set `REGIA_SHARED_COOK_CACHE_AUTH` (for example
`Bearer <token>`) to send an `Authorization` header; it is never logged and never sent over plain `http://` to another
machine. Details on [Shared cook cache](cook-cache.md).

## Verification recipe

1. `regia assets keygen --out /tmp/k/content.key` (outside the project), add the key to `[content] trusted_keys`,
   `regia package`, `regia assets sign dist/<platform>/chunks --key /tmp/k/content.key`.
2. Serve the folder (`regia content serve`) under `<build_id>/` with a `latest.ron`, run the game, and call
   `content.check_host { base_url }`: `signature.state` is `verified`.
3. Change one byte of the served manifest: `content.update` answers `content_signature_invalid` and
   `content.chunks` still shows the old `build_id`.
4. Delete the `.sig`: `content_signature_missing` under `required`.

## Not built yet

- Hot-replacing the mounted `base` chunk while an active reader holds it open: `content.update` refuses a live
  change to mounted `base` with `chunk_in_use`. Replacing `install` chunks inside the package directory runs
  outside active readers via `regia_update::content_replace::replace_install_chunks` (ADR-16592,
  [Install-chunk replacement and pack upgrades](kib-asset-pack-upgrade.md)).
- A private certificate authority for the `https://` cook cache (web PKI roots only).

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
content.update {"base_url": "http://127.0.0.1:9/game"}
```
