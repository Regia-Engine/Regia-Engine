# Regia Companion — Store Preparation Packet

Store preparation documentation for **Regia Companion** (Android / Google Play and iOS / Apple App Store).
No store account creation, submission, or release-key generation happens in this repository; this packet
prepares every required metadata artifact ahead of the Sphenisca Regia LLC store accounts.

- **App Name:** Regia Companion
- **Publisher:** Sphenisca Regia LLC
- **Package / Bundle ID:** `org.regiaengine.companion` (Android `applicationId` and iOS `CFBundleIdentifier`)
- **Scope:** Game-agnostic utility for any Regia Engine game from any studio (ships no game content)
- **Source Location:** `samples/companion_app/` (`samples/companion_app/Regia.toml`)
- **Decision Record:** ADR-16863 (`docs/decisions.md`), spec 146 (`docs/specs/146-companion-handoff.md`)

## Contents

| Document | Covers |
|---|---|
| [listing-draft.md](listing-draft.md) | Google Play and Apple App Store titles, subtitles, short/full descriptions, keywords, categories |
| [privacy-answers.md](privacy-answers.md) | Google Play Data Safety questionnaire, Apple App Store Privacy Nutrition Label ("Data Not Collected"), and privacy policy draft |
| [app-store-review-notes.md](app-store-review-notes.md) | Apple App Review and Google Play review notes (ships no game content, camera/local-network usage, scoped storage, test instructions) |
| [screenshots-list.md](screenshots-list.md) | Required Play Store and App Store device sizes and screen-by-screen shot list |
| [third-party-notices.md](third-party-notices.md) | Open-source and bundled icon asset notices (all 27 SVGs with exact SHA-256 and licence identifiers per ADR-16630) |

## Platform and SDK Requirements

### Google Play (Android)

- **Target SDK:** API level **35** (Android 15), configured in `samples/companion_app/Regia.toml` (`target_sdk = 35`, `compileSdk = 35`), matching current Google Play target API level requirements for new app submissions.
- **Minimum SDK:** API level **29** (Android 10, Vulkan 1.1+ baseline).
- **ABI:** 64-bit `arm64-v8a` (Play 64-bit requirement). Note: verify 16 KB ELF page-size alignment with the NDK r28+ toolchain before uploading the shipping `.aab`.
- **Category / Manifest Flags:** `android:isGame="false"`, `android:appCategory="productivity"` (utility/tools app, not a game).
- **Permissions Declared:** `INTERNET` (LAN transfer), `VIBRATE`, `ACCESS_NETWORK_STATE`. **No `CAMERA` permission** is declared (QR scanning uses Google Play Services' Google Code Scanner). **No external storage permissions** (`READ_EXTERNAL_STORAGE` / `WRITE_EXTERNAL_STORAGE` / `MANAGE_EXTERNAL_STORAGE`) are declared; bundles are handed to target games via `androidx.core.content.FileProvider` (`org.regiaengine.companion.fileprovider`) and `FLAG_GRANT_READ_URI_PERMISSION`.
- **Backup:** `android:allowBackup="false"` (staged multi-gigabyte bundles are never backed up to cloud storage).

### Apple App Store (iOS)

- **Minimum OS:** iOS **16.0** (`MinimumOSVersion = 16.0`), universal iPhone and iPad (`UIDeviceFamily = [1, 2]`).
- **Entitlements & Capabilities:** No Apple Push Notifications, no iCloud, no HealthKit, no location, no background fetch, and no managed multicast entitlement (`DNSServiceBrowse` via `libSystem` handles Bonjour discovery).
- **Required `Info.plist` Keys:**
  - `NSCameraUsageDescription`: plain US-English explanation for scanning pairing QR codes.
  - `NSLocalNetworkUsageDescription`: plain US-English explanation for LAN transfer from the player's computer.
  - `NSBonjourServices`: `["_regia-handoff._tcp"]`.
  - `UTExportedTypeDeclarations` / `CFBundleDocumentTypes`: `org.regiaengine.bundle` (`.regiabundle`, `public.data`, `LSSupportsOpeningDocumentsInPlace = false`).
- **iCloud Backup Exclusion:** Staging directory and staged bundles are marked `NSURLIsExcludedFromBackupKey = true`.

## Release Signing Placeholders (No Keys Committed)

Until the Sphenisca Regia LLC Google Play Console and Apple Developer Organization accounts exist, all
builds in development and CI use **debug / ad-hoc signing only**. Never create, commit, or store
release signing keys, keystores, passwords, or provisioning profiles in this repository, and never
modify Mac keychains from automated jobs.

### Android release build (owner-run after Play Console setup)

Export the environment variables referenced in `samples/companion_app/Regia.toml` on the owner's signing
machine (using Play App Signing with an upload key):

```sh
export REGIA_COMPANION_ANDROID_KEYSTORE="/secure/path/to/companion-upload.jks"
export REGIA_COMPANION_ANDROID_KEYSTORE_PASSWORD="<owner-secret>"
export REGIA_COMPANION_ANDROID_KEY_ALIAS="companion-upload"
export REGIA_COMPANION_ANDROID_KEY_PASSWORD="<owner-secret>"
regia package --platform android --profile shipping --format aab --project samples/companion_app
```

### iOS release build (owner-run after Apple Organization account setup)

Export the environment variables referenced in `samples/companion_app/Regia.toml` on the maintainers' Mac
with the Sphenisca Regia LLC Apple Distribution certificate and App Store provisioning profile for
`org.regiaengine.companion`:

```sh
export REGIA_COMPANION_APPLE_TEAM_ID="<10-CHAR-TEAM-ID>"
export REGIA_COMPANION_APPLE_SIGN_IDENTITY="Apple Distribution: Sphenisca Regia LLC (<TEAM-ID>)"
export REGIA_COMPANION_APPLE_PROFILE="/secure/path/to/RegiaCompanion_AppStore.mobileprovision"
regia package --platform ios --device --profile shipping --project samples/companion_app
```
