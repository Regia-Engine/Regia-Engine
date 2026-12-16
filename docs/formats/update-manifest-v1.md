# Signed update manifest (`update-manifest`, v1)

Crate: `regia_update` (`crates/regia_update/src/manifest.rs`), umbrella feature `regia/update`. Decision record:
ADR-14442.

A game that updates itself downloads one small file from a location it chooses, checks it, and decides from it
whether to download a new build. This page is that file. `regia_update` has no network code: the game (or a later
fetch layer) downloads the bytes and hands them to `regia_update::verify`.

## The envelope

One JSON object, at most 64 KiB (`MAX_ENVELOPE`):

```json
{"signed": "<the manifest JSON as one string>", "signature": "<128 lowercase hex digits>"}
```

- `signature` is an Ed25519 signature (RFC 8032) over the game's **signing context** followed by the exact UTF-8
  bytes of `signed`. The default context is the 25 bytes `regia-update-manifest-v1` and a line feed
  (`DEFAULT_CONTEXT`); a game that uses one key for several products gives each its own context, so a manifest
  signed for one never verifies for another, and a signature made for any other purpose never verifies here.
- The game trusts one public key, or two while it rotates to a successor (`Trust`, the same two-key limit as signed
  content). A manifest verifies when either trusted key signed it. Keys are written `ed25519:<64 hex digits>`, the
  text `regia assets keygen` prints (`Trust::from_key_texts`).
- Every member of the envelope is a string. Members other than `signed` and `signature` are ignored; a
  number, `null`, array or object anywhere in the envelope, or an envelope that is not an object, is `Envelope`.
  The envelope is read as a flat map of strings, never as a JSON tree, because it is not yet authenticated.
- Nothing inside `signed` is read before the signature checks out. A missing or malformed signature, or one that no
  trusted key verifies, is `BadSignature`.

## The manifest (the `signed` text)

```json
{"format": 1, "version": "1.4.0", "protocol": 3, "min_launcher": "1.0.0",
 "halt": false, "message": "",
 "platforms": {"linux-x86_64": {"url": "https://example.invalid/partner-game-1.4.0-linux.tar.gz",
                                "size": 1048576, "sha256": "<64 hex digits>"}}}
```

| Field | Type | Rule |
|---|---|---|
| `format` | integer | `1`. A larger number is `NewerFormat` (the player is told to download the latest release); anything else is refused. |
| `version` | string | Semver, an optional leading `v`. The release this manifest offers. |
| `protocol` | integer | `u32`; informational (a menu may show it). |
| `min_launcher` | string | Semver. The oldest launcher that may install this release by itself. |
| `halt` | bool, optional | Kill switch; missing or `null` is `false`. |
| `message` | string, optional | The release owner's note, shown with a halt. Control characters are dropped, at most 200 characters are kept. |
| `platforms` | object | Keys are platform keys (ASCII letters, digits, `-`, `_`, at most 40 bytes), values the archive below. |
| `url` | string | Printable ASCII, at most 2048 bytes, `https://`, or `http://127.0.0.1:<port>/` for a local test server. The path ends in `.tar.gz`, `.tgz` or `.zip` (query and fragment ignored). |
| `size` | integer | Exact archive size, 1 byte to 2 GiB. |
| `sha256` | string | SHA-256 of the whole archive, 64 hex digits. |

Unknown fields are ignored inside the signed text (only the signer can add them). A platform key is
`<os>-<arch>` from Rust's `std::env::consts`, for example `linux-x86_64`, `windows-x86_64`, `macos-aarch64`,
`android-aarch64` (`regia_update::platform_key`).

## The release decision

`regia_update::decide(manifest, current, launcher, platform, bad)`:

1. **Halt.** When `halt` is set, every install that is not newer than `version` stops (the installed release
   included), unless the offer is a prerelease and this build is not.
2. **Up to date.** Nothing newer is offered. Newer means semver precedence: build metadata (`+linux`) never makes a
   release newer, and a prerelease is offered only to a prerelease build.
3. **Known bad.** The offer is the version that was rolled back last on this install (`bad`), compared by
   precedence, so a rebuild that changes only build metadata stays refused.
4. **Launcher too old.** The launcher is older than `min_launcher`.
5. **No build.** No archive for this platform.
6. Otherwise **install** that archive.

## The archive

`regia_update::unpack` reads `.tar.gz` and `.zip` (stored or deflated entries; no encryption, no zip64, no links).
Every entry is listed and checked before the first byte is written: names unsafe on any of the four platforms are
refused on every host (`..`, absolute paths, `\`, `:`, `<>"|?*`, NUL and control characters, a trailing dot or
space, Windows reserved names such as `CON` and `COM1.txt`), as are names that differ only in case, a file that is
also a folder, more than 20 000 entries, more than 8 GiB unpacked, and a zip whose central directory disagrees with
its local headers or whose entries overlap. One shared top folder is stripped. Entries are written into
`<dest>.unpacking` and renamed to `<dest>` at the end; a failure removes the scratch folder.

## Version rules

A field added, renamed or moved changes the fingerprint in `cargo xtask check-formats` and bumps `format`. There is
no migrator: a manifest is written per release by the release owner (`regia_update::sign`, feature `signing`), so a
new format is written by the newer tool and older launchers report `NewerFormat`. It is not project content, so
`regia upgrade-project` does not list it. There is no corpus fixture (a fixture verifies only under the key that
signed it; `format-corpus-exceptions.ron`); `crates/regia_update/tests/fuzz.rs` and the `update.manifest_verify`
fuzz target sign their own fixture and mutate it.
