# 146 — Companion handoff

A desktop game binds one TCP port, seals a player-owned bundle, and shows a QR code. A paired device reads that code and pulls the bundle over the LAN. Decision: ADR-16512. Crate: `regia_handoff`.

This spec is the embeddable serve and receive library. The store app, the phone camera, and the universal-link host files are later work. Until the publisher accounts exist, device builds use debug signing.

## 1. Roles

- **Serve** runs on desktop (Linux, Windows, macOS). Nothing listens until `BundleServer::start`.
- **Receive** runs on Android, iOS, and desktop. It writes only into a directory the caller passes (the game's app-private inbox).
- The game unpacks a verified file with its own code. The library does not interpret `kind`.

## 2. Manifest

Schema string `regia-bundle/1`. JSON object, unknown fields rejected. Fields:

| Field | Meaning |
|---|---|
| `schema` | `regia-bundle/1` |
| `game_id` | Stable game id |
| `game_display_name` | Name shown while the bundle is in flight |
| `packages` | `{ android, ios, windows, linux, macos }`, each a string. Empty means that platform has no package |
| `name` | Single path segment written into the inbox. No slash, backslash, colon, NUL, or `..` |
| `size` | Plaintext size in bytes |
| `sha256` | Lowercase or mixed-case hex SHA-256 of the plaintext |
| `chunk_size` | Plaintext bytes per chunk, `1..=4194304`. Default 1048576 |
| `kind` | Game-defined tag |
| `kind_version` | Game-defined revision |
| `rules_id` | Rules the bundle was built with |
| `min_game_version` | Oldest game version that can unpack it |

Chunk count is `size.div_ceil(chunk_size)`, at most 1,048,576. A manifest of size 0 is refused when the inbox has a file of its name, in a receive (`protocol`) and in both imports (`bad_manifest`). The server uses `size` from the manifest. It does not trust the file length.

## 3. Pairing URI

```
regia-companion:1?v=1&g=<game>&p=<package>&a=<ip>[,<ip>...]&port=<port>&k=<64 hex>&e=<unix>&m=<path>
```

| Key | Meaning |
|---|---|
| `v` | `1` |
| `g` | Game id |
| `p` | Package id of the app that should receive the bundle |
| `a` | IPv4 addresses, comma-separated. LAN addresses first, `127.0.0.1` last. 32 at most |
| `port` | TCP port, not zero |
| `k` | 256-bit key, 64 hex characters |
| `e` | Unix seconds when the key stops being accepted |
| `m` | Absolute manifest path, default `/manifest` |

Parsing is total: hostile input returns an error and does not panic. The URI is at most 8192 bytes. Unknown query keys and duplicates are rejected. The manifest path starts with `/`, has no space, `?`, `#`, `\`, or NUL, has no `..` segment, and is not `/chunk` or `/chunk/...`. Non-unreserved bytes are percent-encoded.

The short code is the first eight hex characters of the key. A person types the 64-hex key; mDNS supplies the address, port, game id, and path. The key is not in the TXT record. The short code only confirms what was typed.

## 4. Serve

`BundleServer::start(BundleOffer) -> Result<ServeHandle, HandoffError>`.

`BundleOffer` carries `path`, `manifest`, `game_id` (must match the manifest), `package_id`, `port` (`Ephemeral` or `Fixed`; zero means ephemeral), and `idle_timeout`.

The handle exposes `payload()`, `port()`, `qr_modules()`, `qr_rgba(scale, quiet_zone)`, `poll()`, `cancel()`, and `chunk_requests()`. Drop cancels and joins.

`poll` returns `PeerConnected`, `Progress { sent, total }`, `Completed`, `Cancelled`, `TimedOut`, or `Error { message }`. A frame calls `poll`. The span is `handoff.serve_poll`.

The listener is IPv4 `0.0.0.0`. The server stops on completion, cancel, key expiry, or idle timeout. Idle resets only after a successful response. The default idle time is 10 minutes. `Duration::ZERO` times out on the first wait. Completion means the manifest was fetched, every chunk index was sent at least once, and the peer closed the connection of the last of these replies cleanly, which it does after the last byte. When that connection breaks, the server keeps running and sends the reply again on request. An empty bundle completes after the manifest GET.

## 5. HTTP

One HTTP/1.1 request per connection, `Connection: close`, `Content-Length` set. `GET` only. No query string.

Both sides give each request one total deadline, an idle limit of 30 seconds without a byte, and a look at the cancel flag at least every few milliseconds. Drop of a handle does not wait for a stalled peer. The limits:

| What | Limit |
|---|---|
| Request headers, and the reply to a peer that has not proved the key | 5 s |
| Response, on either side | 30 s plus the body length at 8 KiB/s (158 s for a chunk of 1 MiB, 542 s for 4 MiB) |
| TCP connect to one address (the cancel flag is not seen during it) | 1.5 s |

A transfer has no total limit, so a slow one that keeps moving finishes.

The `Authorization` header is `Regia-HMAC` plus 64 hex characters. The proof is HMAC-SHA256 of `regia-handoff/1\n`, the game id, `\n`, and the manifest path, keyed by the QR secret. A missing or wrong proof is `403` with an empty body. The bundle file is not opened. A later `404` (missing file, bad chunk index) also has an empty body and does not reset the idle timer.

`GET <manifest path>` returns the manifest JSON from memory, with the header `Regia-Manifest-Proof: 2 <64 hex>` (ADR-17639). `2` is the exchange version. The hex is HMAC-SHA256, keyed by the QR secret, of `regia-handoff manifest\n`, the exchange version, `\n`, the game id, `\n`, the manifest path, `\n`, and the manifest bytes. The receiver checks it before it parses the manifest or touches the inbox: no proof of this version is `manifest_unproven`, a wrong one is `tampered`. A sender from before version 2 is refused; a receiver from before version 2 ignores the header. `GET /chunk/<n>` returns the sealed chunk. `n` is a decimal `u32`.

## 6. Chunks

HKDF-SHA256, salt `regia-handoff/1`, info `chunk-key`, 32-byte output. ChaCha20-Poly1305. The 12-byte nonce is the chunk index as a little-endian `u64` followed by four zero bytes. The tag is 16 bytes appended to the ciphertext. A failed open is `tampered`. The receiver does not try another address after `403` (`refused`) or a tampered chunk.

## 7. Receive

`BundleReceiver::start(payload, dest_dir)` and `start_request(payload, ReceiveRequest)`. `ReceiveRequest.stop_after_new_chunks` stops after that many newly downloaded chunks and emits `Failed { reason: "paused" }`. `Some(0)` pauses before the network. That cap is how a test kills the receiver without deleting the partial file.

`poll` returns `Connecting`, `Progress { received, total }`, `Verified { path, manifest }` (`manifest` is `Box<BundleManifest>`), or `Failed { reason }`. The span is `handoff.recv_poll`.

Reason tokens: `expired`, `refused`, `tampered`, `hash_mismatch`, `cancelled`, `paused`, `io`, `protocol`, `manifest_unproven`, `no_address`.

The receiver tries each address in the payload (connect timeout 1.5 s). After one address returns HTTP 200, later requests in that receive try it first and use the other addresses only when it fails. mDNS runs only after every address fails. Browse is short. The service type is `_regia-handoff._tcp.local.`. TXT keys are `game`, `path`, and `exp` (unix seconds). The secret is not advertised. If registration fails, serve still works.

Partial files are `{name}.regia-part` and `{name}.regia-bits`. The bitmap is magic `RGHB`, version `1`, chunk count, then bits (the low bit of each byte is the low index). A bitmap that is missing, longer than its chunk count needs, or whose magic, version, or count does not match, starts the partial file over. After `hash_mismatch` the bitmap is removed and the partial file stays, so the next receive starts over. An import removes the bitmap before it overwrites the partial file. A bit is set only after the chunk is written and `sync_data`'d. The whole-file digest covers exactly `size` bytes. Extra trailing bytes are `hash_mismatch`. The `.part` file is renamed to `name` only when the digest matches. On Windows the file handle is dropped before the rename.

## 8. QR image

`QrModules` is the module grid (`size`, row-major `dark`). `to_rgba(scale, quiet_zone)` builds an opaque image. Dark is `(0, 0, 0, 255)`, light is `(255, 255, 255, 255)`. `scale` is `1..=64`. `quiet_zone` is `0..=32`. `scale` of zero is an error. `to_ascii` uses two characters per module.

## 9. Single-file `.regiabundle` container, iOS handoff, and Android `IMPORT_BUNDLE` (ADR-16558, ADR-16560)

For iOS share-sheet and Files-app import, a `.regiabundle` container packs an unmodified `regia-bundle/1` manifest and its plaintext payload into one file:

| Offset | Size | Field | Rule |
|---|---|---|---|
| `0` | 8 | Magic | ASCII `RGBNDL\0\0` |
| `8` | 4 | `version` | Little-endian `u32`, must be `1` |
| `12` | 4 | `manifest_len` | Little-endian `u32`, `1..=65536` |
| `16` | `manifest_len` | `manifest_json` | UTF-8 `regia-bundle/1` JSON (`BundleManifest`, unmodified schema) |
| `16 + manifest_len` | `manifest.size` | `payload` | Exact plaintext bytes; file length must equal `16 + manifest_len + manifest.size` |

`import_regiabundle(source, expected_game_id, inbox_dir)` refuses any file without this header, any unknown container version, any invalid `regia-bundle/1` manifest, any `game_id != expected_game_id`, any length mismatch, or any SHA-256 mismatch before committing `inbox_dir/{manifest.name}`.

The container is a frozen format (`regiabundle` in `cargo xtask check-formats`, [`docs/formats/regiabundle.md`](../formats/regiabundle.md)): a shape change needs a new version, a migrator and a corpus fixture.

### iOS receiver (`platform/ios.rs`)

- **Info.plist (`regia package --platform ios`):** every Regia game exports UTType `org.regiaengine.bundle` (extension `regiabundle`, conforms to `public.data`), declares `CFBundleDocumentTypes` with `LSHandlerRank` `Owner`, and sets `LSSupportsOpeningDocumentsInPlace` to `false`. Games with companion handoff enabled (`[platforms.ios] handoff = true` or a `regia_handoff` dependency) also emit `NSCameraUsageDescription`, `NSLocalNetworkUsageDescription`, and `_regia-handoff._tcp` in `NSBonjourServices`.
- **QR scanner:** `AVCaptureSession` + `AVCaptureMetadataOutput` (`AVMetadataObjectTypeQRCode`) through `objc2` (no Swift or Objective-C source files). When no video camera exists (Simulator) or camera permission is denied/restricted, `present_qr_scanner` delivers `ScanOutcome::FallbackTypedCode` so the game uses the typed 64-hex key over Bonjour (`DNSServiceBrowse` / `DNSServiceResolve` / `DNSServiceGetAddrInfo` via `libSystem`, avoiding raw multicast sockets on physical devices). One scan runs at a time: a second `present_qr_scanner` gets `ScanOutcome::Unavailable { reason: "busy" }`, and swiping the scanner away is `Cancelled`. One Bonjour search takes 10 s at most, looks at 32 services at most, and ends within half a second of a cancel.
- **Inbox and backup:** received and imported files live under `<Container>/Documents/inbox/` with `NSURLIsExcludedFromBackupKey = true`.
- **Inbound open-URL:** `install_open_url_handler` hooks `application:openURL:options:` on the active `UIApplicationDelegate` and `scene:openURLContexts:` on connected `UISceneDelegate`s, and drains cold-launch files from `Documents/Inbox/`. A file that arrives there before the handler is installed stays until it is. Imports run one after another on a worker thread, never on UIKit's main thread. Verified imports emit `ReceiveEvent::Verified { path, manifest }`.
- **Background lifecycle:** `UIApplicationDidEnterBackgroundNotification` starts a `UIApplication` background task (`org.regiaengine.handoff.chunk`) so the current chunk finishes and commits its bitmap bit before ending the task and pausing; foregrounding resumes and skips verified chunks. The surface drops on background; the receiver survives.

### Android receive and `IMPORT_BUNDLE` (ADR-16558)

`EmbeddableReceiver` wraps `BundleReceiver`, platform scanner polling (`platform/android.rs` via `regia_platform::handoff`), and inbound `IMPORT_BUNDLE` intent handling behind one frame-polled type (`handoff.embed_poll` span) with no GPU or window handles, so transfers survive Android `onPause`/`onResume` surface destruction.

- **Inbox.** `EmbeddableReceiver::for_android(game_id)` creates and writes into `<internal_data_path>/inbox` (`files/inbox/`). Scoped storage is respected: neither the game nor the companion writes into another app's `Android/media/`.
- **QR scanner.** The generated Gradle project (`crates/regia_cli/templates/android/`) links `com.google.android.gms:play-services-code-scanner:16.1.0` without declaring `android.permission.CAMERA`. `RegiaActivity` launches `GmsBarcodeScanning` on the UI thread and exposes pollable state/result helpers to Rust over the existing `regia_platform` JNI bridge.
- **Mid-file Wi-Fi drop resilience.** Once a transfer has received at least one HTTP 200 response, transient socket errors retry with capped backoff for `DEFAULT_RECONNECT_WINDOW` (60 s, cancelable via `Condvar`), re-trying direct addresses and mDNS discovery while skipping chunks already committed in `.regia-bits`.
- **Inbound `IMPORT_BUNDLE` intent.** `AndroidManifest.xml` declares intent filters for action `org.regiaengine.companion.IMPORT_BUNDLE` (`content://` URIs, with or without MIME type) on `RegiaActivity`. `onCreate` and `onNewIntent` queue `(uri, extra_manifest)` pairs where the manifest extra key is `org.regiaengine.companion.EXTRA_MANIFEST`. Rust validates the manifest and checks `manifest.game_id == expected_game_id` and refuses any URI that is not `content://` (`protocol`), which an explicit intent can carry past the filters, before calling `ContentResolver.openFileDescriptor(uri, "r").detachFd()` over JNI; missing manifests (`manifest_missing`) and mismatched game ids (`game_id_mismatch`) are refused without opening the URI. Valid streams are copied into `files/inbox/<name>.regia-part`, verified for exact byte count and SHA-256, atomically renamed to `files/inbox/<name>`, and raise `ReceiveEvent::Verified { path, manifest }`.

## 9a. Store handoff (later changes)

App groups on iOS apply only when both apps are on the same team. The pairing URI will also be a universal link and an App Link on `regiaengine.com` (later lane).

The companion keeps a game list taken from manifests and deletes a bundle after the game confirms import. It does not upload the bundle.

## 10. Agent methods

| Method | Permission | Role |
|---|---|---|
| `handoff.serve` | play | Start a serve. Hashes the file when `sha256` is omitted |
| `handoff.status` | read | Poll events (including inbound iOS imports) and report scanner availability/state, `camera_permission`, and `inbox` info/entries |
| `handoff.cancel` | play | Cancel the running serve or receive |
| `handoff.receive` | play | Pull a pairing `uri` or typed `key_hex` over mDNS into `dest_dir` (defaulting to `Documents/inbox` on iOS and app-private `files/inbox` on Android) |

Details, error codes, and the Windows firewall note are in `book/agents/companion-handoff.md`.

## 11. Errors

`HandoffError`: `BadManifest`, `BadPayload`, `Expired`, `Refused`, `Tampered`, `HashMismatch`, `Cancelled`, `Busy`, `NotRunning`, `Qr`, `Protocol`, `NoAddress`, `Io`. Library paths that can fail on a file, a socket, or a caller string return this error. They do not panic.
