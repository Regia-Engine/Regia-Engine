# Regia Companion app (agents)

`samples/companion_app` is the standalone, game-agnostic **Regia Companion** store app for Android and iOS
(`org.regiaengine.companion`, publisher Sphenisca Regia LLC; ADR-16863, spec 146). It is built with Regia
(`regia_quick` UI) and uses `regia_handoff` directly with no fork of the receiver code.

The companion app never uploads data and collects no analytics, accounts, or tracking identifiers. It scans
a pairing QR code (or accepts a typed 64-hex key over mDNS/Bonjour), pulls and verifies a sealed LAN bundle
with chunk-level resume, records the game's display name, icon SHA-256 hash, and package id locally in
`games.json`, hands the verified file to the installed game (Android explicit `IMPORT_BUNDLE` intent with a
`FileProvider` read grant; iOS share sheet for `.regiabundle` UTType `org.regiaengine.bundle`), and deletes
the staged bundle after import confirmation.

## Build and run

```sh
# Desktop development run (uses desktop test sink for hand-off)
cargo run -p companion_app -- --data-dir /tmp/companion-data --sink-dir /tmp/companion-sink

# Headless desktop integration tests (serve -> receive -> resume -> forward -> delete-after-confirm)
cargo test -p companion_app --test companion_flow

# Debug-signed Android APK (FileProvider + IMPORT_BUNDLE sender, no CAMERA permission)
regia package --platform android --abi arm64-v8a --project samples/companion_app

# Ad-hoc signed iOS Simulator bundle (AVFoundation QR + .regiabundle share sheet)
regia package --platform ios --sim --project samples/companion_app
```

Store preparation documents live under `docs/companion-store/`. Release signing keys are environment-variable
placeholders only (`samples/companion_app/Regia.toml`) and are never committed.

## Screens

1. **Home:** Local game list derived from verified `regia-bundle/1` manifests (display name, package id,
   icon hash, transfer count), primary **Scan Pairing QR Code** button, and **Enter Pairing Code Manually**
   drawer.
2. **Receiving:** Live progress bar, received/total bytes, peer LAN IP, **Resume State** badge
   (`fresh`, `resuming_partial`, `reconnecting`, `paused`), and **Cancel** / **Resume** buttons.
3. **Hand-off Result:** Verification summary (game display name, bundle name, SHA-256 prefix, target
   package id), platform hand-off button (**Send to Game** on Android, **Open Share Sheet** on iOS,
   **Deliver to Game** on desktop), **Confirm Import & Delete Copy**, and retry/done actions.
4. **Settings:** **Storage Used** (staged bytes, partial resume bytes, file count), **Clear Cache**,
   zero-data-collection privacy card, and **About & Licences** (publisher, Regia Engine MPL-2.0 notice, and
   the bundled house/editor icon SHA-256 licence inventory under ADR-16630).

## Agent methods

Registered on `AgentExtension` in dev builds (`feature = "agent"`, enabled by default on desktop and
omitted in shipping store builds with `--no-default-features`).

| Method | Params | Result | Permission |
|---|---|---|---|
| `companion.state` | none | `{ app, screen, settings_section, storage, games, transfer, privacy }` | read |
| `companion.games` | none | `{ games }` | read |
| `companion.transfer` | none | `{ phase, active, resume_state, game_id, game_display_name, package_id, bundle_name, sha256, received_bytes, total_bytes, peer_address, error, staged_path, awaiting_confirm, can_resume, result_detail }` | read |
| `companion.receive` | `uri` or `key_hex`; optional `stop_after_new_chunks` | `{ started, transfer }` | play |
| `companion.resume` | none | `{ resumed, transfer }` | play |
| `companion.cancel` | none | `{ cancelled }` | play |
| `companion.forward` | none | `{ outcome, transfer }` | play |
| `companion.confirm_import` | none | `{ confirmed, freed_bytes, transfer }` | play |
| `companion.clear_cache` | none | `{ cleared, freed_bytes, storage }` | play |
| `companion.navigate` | `screen` (`home`, `receiving`, `result`, `settings`, `about`) | `{ screen, settings_section }` | play |

- `games` entries carry `{ game_id, display_name, icon_hash, package_id, packages, last_bundle_name, last_bundle_size, last_handoff_unix, handoff_count }`.
- `storage` carries `{ staged_bytes, partial_bytes, file_count }`.
- `privacy` always reports `{ collects_data: false, uploads_bundles: false }`.
- `stop_after_new_chunks` pauses the receive cleanly after that many newly committed chunks while keeping `.regia-part` and `.regia-bits`, allowing deterministic resume checks via `companion.resume`.
- `companion.confirm_import` deletes the staged bundle (and any `.regiabundle` container) and returns `freed_bytes`.

## Error codes

| `data.reason` | When | Protocol code |
|---|---|---|
| `companion_bad_params` | Missing or invalid parameter, URI, key, or screen name | F0002 |
| `companion_busy` | A receive, scan, or hand-off is already active | F0002 |
| `companion_expired` | The pairing URI's expiry timestamp has passed | F0002 |
| `companion_no_pending_bundle` | `companion.forward` or `companion.confirm_import` called with no staged verified bundle | F0003 |
| `companion_no_paused_transfer` | `companion.resume` called without a paused or interrupted transfer | F0003 |
| `companion_not_running` | `companion.cancel` called when nothing is running | F0003 |
| `companion_target_package_missing` | The verified manifest has no target package id for the active platform | F0002 |
| `companion_handoff_failed` | Platform intent launch or share-sheet presentation failed | F0002 |
| `companion_transfer_active` | `companion.clear_cache` refused while a transfer is actively downloading | F0002 |
| `companion_io` | Local filesystem or JSON persistence error | F0001 |
| `unknown_field` | Params object includes a key the method does not accept | F0002 |
| `invalid_value` | Parameter value has the wrong JSON type or range | F0002 |

## Example calls

```json,ignore
companion.state
companion.games
companion.transfer
companion.receive {"uri": "regia-companion:1?v=1&g=studio.alpha.game&p=org.example.alpha&a=127.0.0.1&port=9&k=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef&e=4102444800&m=%2Fmanifest", "stop_after_new_chunks": 1}
companion.resume
companion.forward
companion.confirm_import
companion.clear_cache
companion.navigate {"screen": "settings"}
companion.cancel
```
