# Regia Companion — Privacy & Data Safety Answers

- **App:** Regia Companion (`org.regiaengine.companion`)
- **Publisher:** Sphenisca Regia LLC

Regia Companion operates strictly on the user's local network (LAN). It never connects to external
servers, never uploads files, never requires an account, and embeds zero analytics, advertising, or
telemetry SDKs.

---

## Google Play Data Safety Form Answers

| Question | Answer | Notes |
|---|---|---|
| Does your app collect or share any of the required user data types? | **No** | Neither Sphenisca Regia LLC nor any third party receives data from the app. |
| Is all of the user data collected by your app encrypted in transit? | **N/A (No data collected)** | Note: local LAN bundle transfers between the user's own PC and phone are encrypted with per-chunk ChaCha20-Poly1305 keyed from the one-time QR secret. |
| Do you provide a way for users to request that their data is deleted? | **N/A (No data collected)** | Users can also clear local staged cache files at any time in Settings -> Clear Cache; staged bundles are deleted automatically after confirmed hand-off. |
| Does your app collect Location, Personal info, Financial info, Health, Messages, Photos/videos, Audio, Files/docs, Calendar, Contacts, App activity, Web browsing, App info/performance, or Device IDs? | **No** for every category | Staged game bundles are user-initiated local transfers kept only in app-private storage until handed off to the game and deleted. |
| Does your app use camera permission? | **No** | On Android, QR scanning is delegated to Google Play Services (`play-services-code-scanner`), so the app does not declare `android.permission.CAMERA`. |

---

## Apple App Store Privacy Nutrition Label Answers

| Question | Answer | Notes |
|---|---|---|
| Do you or your third-party partners collect data from this app? | **No, we do not collect data from this app.** | Resulting App Store badge: **Data Not Collected**. |
| Data Used to Track You | **None** | App does not access IDFA, does not link user/device data with third-party data, and does not show ads. |
| Data Linked to You | **None** | No user accounts or server storage. |
| Data Not Linked to You | **None** | No telemetry, crash reporting, or diagnostics are transmitted off-device. |
| Required Reason APIs (`PrivacyInfo.xcprivacy` check) | Review before store submission | Verify standard Rust `std` filesystem timestamp / disk-space calls against Apple's current Required Reason API list when generating the final App Store archive. |

---

## Privacy Policy Draft (for `regiaengine.com/privacy/companion`)

**Regia Companion Privacy Policy**
Publisher: Sphenisca Regia LLC

1. **No Data Collection:** Regia Companion does not collect, store on external servers, sell, or share any personal information, usage analytics, crash diagnostics, or device identifiers.
2. **Local Network Transfers Only:** When you scan a pairing QR code or enter a pairing key, Regia Companion connects directly over your local Wi-Fi network to the desktop application displaying that code. Transfers are encrypted end-to-end on your local network using a one-time key from the pairing code and are never routed through Sphenisca Regia LLC servers.
3. **Camera Access:** On iOS, camera access is requested only when you tap Scan Pairing QR Code so the app can read the local pairing QR code. Camera frames are processed strictly on-device to detect QR codes and are never recorded, saved, or transmitted. On Android, QR scanning is handled by Google Play Services without granting camera permission to Regia Companion.
4. **On-Device Storage:** Regia Companion temporarily stores an incoming bundle in app-private storage while verifying its SHA-256 digest and handing it off to the target game. Temporary staging files are excluded from cloud backups and deleted after import is confirmed (or whenever you tap Clear Cache in Settings). A small local `games.json` list of paired game names and package IDs stays solely on your device and can be removed by uninstalling the app.
5. **Contact:** Privacy questions may be sent to Sphenisca Regia LLC via the contact address published on `regiaengine.com`.
