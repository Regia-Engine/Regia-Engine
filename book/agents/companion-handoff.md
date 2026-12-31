# Companion handoff

A desktop game serves a player-owned bundle on the LAN. A paired device pulls it. The library is `regia_handoff` (spec 146, ADR-16512). `AgentPlugin` registers these methods on the `AgentExtension`.

The QR payload is the only secret. Chunks are sealed. The first HTTP request must carry an HMAC of that key. A request that does not is refused, and the bundle file is not opened. The sender proves the same key over the manifest (ADR-17639). A receive from a sender that does not, such as a game built before that change, ends with a `failed` event of reason `manifest_unproven` and leaves the inbox as it was: update the sending game. The key expires on the idle timeout (default 600 seconds) or when the transfer completes.

Nothing listens until `handoff.serve`. One session holds either a serve or a receive. A second start returns `handoff_busy`.

## Methods

| Method | Params | Result | Permission |
|---|---|---|---|
| `handoff.serve` | `path`, `game_id`, `package_id`, `game_display_name`, `name`, `kind`, `kind_version`, `rules_id`, `min_game_version`; optional `packages`, `chunk_size`, `port`, `idle_timeout_secs`, `sha256` | `{ uri, port, expiry_unix, qr: { size }, short_code }` | play |
| `handoff.status` | none | `{ running, role, events, scanner, camera_permission, inbox }` | read |
| `handoff.cancel` | none | `{ cancelled: true }` | play |
| `handoff.receive` | `uri` or `key_hex`; optional `dest_dir` (required on desktop, defaults to `Documents/inbox` on iOS) | `{ started: true }` | play |

- `path` is the plaintext file, relative to the project or absolute under the project or the temp directory; any other place is `path_outside_project` ([Request paths](safety.md#request-paths)). The method refuses with `handoff_io` when the file is missing or is not a regular file. When `sha256` is omitted, the method hashes the file.
- `game_id` is the stable game id and must match the manifest the serve builds.
- `package_id` is the package id of the app that should receive the bundle. It is written into the pairing URI.
- `game_display_name` is the name shown while the bundle is in flight.
- `name` is the single path segment written into the receiver inbox.
- `kind` is a game-defined tag. `kind_version` is its integer revision.
- `rules_id` identifies the rules the bundle was built with. `min_game_version` is the oldest game version that can unpack it.
- `packages` is an object with keys `android`, `ios`, `windows`, `linux`, and `macos`. A missing key is an empty string. Any other key is `unknown_field`.
- `chunk_size` is the plaintext bytes per chunk. The default is 1048576. The maximum is 4194304.
- `port` is the TCP port. `0`, the default, asks the operating system for a port.
- `idle_timeout_secs` is how long the serve stays up after the last successful response. The default is 600.
- `uri` is the pairing URI `handoff.serve` returned. `key_hex` is the 64-hex pairing key for the typed-code mDNS fallback path; supply either `uri` or `key_hex`, not both. `dest_dir` is an existing directory used as the inbox, under the project, the temp directory or an `output_roots` entry, or the platform's own inbox; any other place is `path_outside_project` (required on desktop; defaults to `<Container>/Documents/inbox` on iOS).
- `short_code` is the first eight hex characters of the key, so a person can confirm a key they typed. Typing the full 64-hex key uses mDNS to find the address. The key is not in the discovery record.
- `role` is `serve`, `receive`, or `idle`. `events` since the previous `handoff.status` use `kind`: `peer_connected`, `progress`, `completed`, `cancelled`, `timed_out`, `error`, `connecting`, `verified`, `failed`. On iOS, `events` also drains inbound `.regiabundle` share-sheet imports.
- `scanner` is `{ supported, available, fallback_reason, state, error }`. `camera_permission` is `not_determined`, `authorized`, `denied`, `restricted`, or `unavailable`. On Android `state` is `idle`, `scanning`, `scanned`, `cancelled`, or `failed` from the Google Code Scanner bridge; on desktop it is `unavailable`.
- `inbox` is `{ path, excluded_from_backup, entries }`, where `path` is the active receive inbox (`Documents/inbox/` on iOS, app-private `files/inbox/` on Android, or `null` when unconfigured on desktop) and `entries` lists verified files `{ name, size }` (omitting `.regia-part`, `.regia-bits`, and `.tmp`).

On Windows, allow the bound port through the firewall or the phone cannot connect. The serve binds IPv4 on all interfaces.

The verified file is the inbox path in the `verified` event. The game unpacks it with its own code.

## iOS

On iOS (iPhone, iPad, and the iOS Simulator; ADR-16560), `regia_handoff::platform::ios` wires the receiver into UIKit, AVFoundation, Foundation, and Apple's system Bonjour service without any Swift or Objective-C source files.

### Info.plist keys

`regia package --platform ios` writes these keys automatically:

- **Every Regia game** (so any game can receive `.regiabundle` files from the share sheet or Files app):
  - `UTExportedTypeDeclarations`: exports `org.regiaengine.bundle` with filename extension `regiabundle` conforming to `public.data`.
  - `CFBundleDocumentTypes`: claims `org.regiaengine.bundle` with `CFBundleTypeRole` `Viewer` and `LSHandlerRank` `Owner`.
  - `LSSupportsOpeningDocumentsInPlace`: `false` (`NO`), so iOS hands the app a private copy in `Documents/Inbox/` before invoking `application:openURL:options:` or `scene:openURLContexts:`.
- **Games that embed the handoff receiver** (`[platforms.ios] handoff = true`, or auto-detected when `Cargo.toml` depends on `regia_handoff`):
  - `NSCameraUsageDescription`: plain US-English reason string (overridable with `[platforms.ios] camera_usage`).
  - `NSLocalNetworkUsageDescription`: plain US-English reason string (overridable with `[platforms.ios] local_network_usage`).
  - `NSBonjourServices`: includes `_regia-handoff._tcp` (plus `_regia-agent._tcp` when the agent dev listener is active).

### Camera scanning, fallback, and inbox

- `regia_handoff::platform::scanner_availability()` checks video capture hardware and `AVCaptureDevice` authorization status (`camera_permission`). `regia_handoff::platform::present_qr_scanner` presents a live `AVCaptureSession` + `AVCaptureMetadataOutput` (`AVMetadataObjectTypeQRCode`) modal with a Cancel button.
- When the camera is absent (iOS Simulator), denied, or restricted, `present_qr_scanner` returns `ScanOutcome::FallbackTypedCode` so the game offers typed 64-hex key entry over Bonjour (`BundleReceiver::start_typed`). Bonjour browsing on iOS uses `libSystem`'s `DNSServiceBrowse` / `DNSServiceResolve` / `DNSServiceGetAddrInfo` so physical devices do not need Apple's managed multicast entitlement.
- Received and imported files are stored in `<Container>/Documents/inbox/` with `NSURLIsExcludedFromBackupKey = true` so multi-gigabyte bundles are never uploaded to iCloud Backup.

### Background lifecycle

- The receiver runs on its own thread independent of the Metal surface; when UIKit suspends the surface, the receiver stays alive.
- On `UIApplicationDidEnterBackgroundNotification`, `regia_handoff` begins a `UIApplication` background task (`org.regiaengine.handoff.chunk`) so the chunk in flight finishes, `sync_data`s, and commits its bitmap bit before ending the task and pausing.
- On `UIApplicationWillEnterForegroundNotification` / `UIApplicationDidBecomeActiveNotification`, the receiver wakes and skips already-verified chunks. If iOS terminates the process in the background, restarting `BundleReceiver::start` resumes from `.regia-part` and `.regia-bits`.

### Inbound `.regiabundle` import

- A `.regiabundle` container (version 1) wraps a `regia-bundle/1` JSON manifest and exact payload bytes in one file (`RGBNDL\0\0` magic, little-endian `u32` version `1`, little-endian `u32` manifest length `1..=65536`, UTF-8 manifest JSON, exact payload).
- Call `regia_handoff::platform::install_open_url_handler(game_id, inbox_dir, callback)` at startup (done automatically by `AgentPlugin` in dev builds). Incoming files from `openURL:` / `openURLContexts:` or cold-launch `Documents/Inbox/` are verified for header, container version, `regia-bundle/1` schema, matching `game_id`, exact byte length, and whole-file SHA-256 before atomic rename into `Documents/inbox/` and raising `Verified { path, manifest }`. Files without a manifest or with a mismatched `game_id` are refused without writing to the inbox.

### App Store review notes (local network and camera)

- **Local network:** explain to App Review that the app discovers only the player's own desktop companion server (`_regia-handoff._tcp`) on the local Wi-Fi network to transfer player-owned game data directly over LAN with no cloud relay and no background listening.
- **Camera:** explain that the camera is opened only when the player taps the QR transfer button to scan the one-time pairing code displayed on their own computer; no photo or video is stored or uploaded, and manual code entry works if permission is declined.
- **iCloud backup:** point out that transferred bundles live under `Documents/inbox/` with `NSURLIsExcludedFromBackupKey = true` in compliance with iOS Data Storage Guidelines.

## Android (shim, intent, scoped storage)

Every Regia game packaged with `regia package --platform android` receives the Android handoff shim in `RegiaActivity.java` and `AndroidManifest.xml` (ADR-16558). All manifest validation, streaming, SHA-256 verification, and resume logic runs in Rust (`regia_handoff`).

- **QR scanner (no `CAMERA` permission).** The generated Gradle project links `com.google.android.gms:play-services-code-scanner:16.1.0`. Calling `EmbeddableReceiver::start_qr_scan()` invokes Google Play Services' scanner activity over the existing `regia_platform` JNI bridge (`regiaHandoffStartScan` / `regiaHandoffScanState` / `regiaHandoffTakeScanResult`). No `android.permission.CAMERA` is declared or requested.
- **Manual fallback.** Calling `EmbeddableReceiver::start_typed_code(key_hex)` resolves a matching `_regia-handoff._tcp.local.` service for the game's `game_id` over mDNS and pulls using the typed 64-hex key.
- **App-private inbox & scoped storage.** `EmbeddableReceiver::for_android(game_id)` resolves `<internal_data_path>/inbox` (`files/inbox/` inside the app's private sandbox). Neither the game nor the companion ever writes into another app's `Android/media/` directory.
- **Inbound `IMPORT_BUNDLE` intent.** `AndroidManifest.xml` declares intent filters for action `org.regiaengine.companion.IMPORT_BUNDLE` with `content://` data URIs (`*/*` and untyped). `RegiaActivity` captures both `onCreate` and `onNewIntent` (`launchMode="singleTask"`) and detaches the read file descriptor via `ContentResolver.openFileDescriptor(uri, "r").detachFd()`. Rust validates `org.regiaengine.companion.EXTRA_MANIFEST` and rejects missing manifests (`manifest_missing`) or mismatched `game_id` (`game_id_mismatch`) before opening the URI, then streams into `files/inbox/`, verifies exact length and SHA-256, atomically renames, and emits `ReceiveEvent::Verified { path, manifest }`.
- **Lifecycle & Wi-Fi drop resilience.** Store `EmbeddableReceiver` in an ECS `Resource` (never tied to the wgpu surface). The background receive thread survives `onPause` / `onResume` surface destruction and retries mid-transfer disconnects for up to 60 seconds (`DEFAULT_RECONNECT_WINDOW`) while skipping already-committed chunks recorded in `.regia-bits`.
- **Permissions.** `IMPORT_BUNDLE` requires zero Android permissions on the game. Direct LAN QR/mDNS receive inside a shipping APK requires `permissions = ["android.permission.INTERNET"]` under `[platforms.android]` in `Regia.toml` (debug builds already include `INTERNET` for the agent server).

To test `IMPORT_BUNDLE` from a sender APK that exposes a `FileProvider`, launch the game with a read grant (`FLAG_GRANT_READ_URI_PERMISSION`, flag bit `1`):

```text
adb -s <serial> shell am start \
  -a org.regiaengine.companion.IMPORT_BUNDLE \
  -n <game.package>/.RegiaActivity \
  -d content://<sender.authority>/bundles/bundle.bin \
  -t application/octet-stream \
  --es org.regiaengine.companion.EXTRA_MANIFEST '<regia-bundle/1 JSON>' \
  -f 1
```

A store companion app is a later change. The verified file is the inbox path in the `verified` event. The game unpacks it with its own code.

## Errors

| `data.reason` | When | Protocol code |
|---|---|---|
| `handoff_bad_params` | A required field is missing or empty, or the manifest or URI is not acceptable | F0002 |
| `invalid_value` | A value has the wrong JSON type, or an integer is out of range | F0002 |
| `unknown_field` | The object has a key the method does not take | F0002 |
| `handoff_busy` | A serve or a receive is already running in this session | F0002 |
| `handoff_expired` | The pairing key's expiry is already past | F0002 |
| `handoff_not_running` | `handoff.cancel` found no transfer | F0003 |
| `handoff_io` | The file is missing, or a socket or directory failed | F0001 |

<!-- example-calls (ADR-12468) -->
## Example calls

```json
handoff.cancel
handoff.receive {"uri": "regia-companion:1?v=1&g=sample.game&p=org.example.sample&a=127.0.0.1&port=9&k=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef&e=4102444800&m=%2Fmanifest", "dest_dir": "inbox"}
handoff.serve {"path": "bundle.bin", "game_id": "sample.game", "package_id": "org.example.sample", "game_display_name": "Sample", "name": "save.bin", "kind": "save", "kind_version": 1, "rules_id": "rules.sample", "min_game_version": "1", "packages": {"android": "org.example.sample", "ios": "", "windows": "", "linux": "", "macos": ""}, "chunk_size": 1048576, "port": 0, "idle_timeout_secs": 600}
handoff.status
```
