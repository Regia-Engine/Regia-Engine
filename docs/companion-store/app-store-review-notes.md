# Regia Companion — App Store & Play Store Review Notes

- **App:** Regia Companion (`org.regiaengine.companion`)
- **Publisher:** Sphenisca Regia LLC

---

## Apple App Store Review Notes

Paste into App Store Connect -> App Review Information -> Notes:

> **Overview & No Bundled Game Content:**
> Regia Companion is a standalone local-network file transfer utility for players of desktop and mobile games built with Regia Engine (from any studio). The app ships **no games, no DLC, no third-party media, no executable code downloads, no user accounts, and no in-app purchases**. It only transfers player-owned data bundles directly from the user's own computer to an already-installed Regia Engine game on the same local Wi-Fi network.
>
> **How to Review:**
> 1. Launch the app to inspect the Home screen (empty game list, Scan Pairing QR Code button, Enter Pairing Code Manually drawer) and Settings screen (Storage Used, Clear Cache, Privacy summary, and About & Licences).
> 2. Tapping **Scan Pairing QR Code** requests camera permission (only when initiated by the user) to scan a `regia-companion:1?...` QR code shown on the player's own computer. If camera permission is declined or unavailable, the app automatically falls back to **Enter Pairing Code Manually**.
> 3. To test a live local transfer on a LAN, run the open-source `handoff_demo serve` helper from the Regia Engine repository on a computer on the same Wi-Fi network and scan the printed QR code (or type its 64-hex key). Once verified, Regia Companion packs a `.regiabundle` file (UTType `org.regiaengine.bundle`) and opens the standard iOS share sheet so the user can hand it to an installed compatible game or Files app.
> 4. Once the user confirms import, Regia Companion deletes its temporary staged copy immediately.
>
> **Permission Justifications:**
> - **Camera (`NSCameraUsageDescription`):** Opened solely on user tap to scan a one-time pairing QR code on the user's computer. No photos or videos are saved or uploaded. Declining permission falls back cleanly to manual code entry.
> - **Local Network (`NSLocalNetworkUsageDescription`) & Bonjour (`_regia-handoff._tcp`):** Used solely during user-initiated transfers to discover and pull a player-owned bundle directly from the user's computer over local Wi-Fi with per-chunk ChaCha20-Poly1305 encryption. The app never listens in the background and makes zero cloud connections.
> - **iOS Data Storage Guidelines:** All temporary staging and partial resume files are written under `Documents/inbox/` with `NSURLIsExcludedFromBackupKey = true` so multi-gigabyte bundles are never uploaded to iCloud Backup.
>
> **Sign-in Required:** No. No demo credentials are needed.

---

## Google Play Review Notes

Include in Play Console -> App Content -> App Access / Reviewer Notes (if requested):

> - **Access:** All functionality is accessible without login, account creation, or payment.
> - **No Game Content Shipped:** Regia Companion is a game-agnostic LAN transfer tool for games built on Regia Engine. It ships no games or third-party assets.
> - **Permissions & Scoped Storage:**
>   - No `CAMERA` permission is requested; QR scanning uses `com.google.android.gms:play-services-code-scanner`.
>   - No external storage permissions are requested. The app stages transfers inside its own app-private internal storage (`files/handoff/`) and hands verified files to the target game via an explicit `org.regiaengine.companion.IMPORT_BUNDLE` intent with an `androidx.core.content.FileProvider` content URI (`org.regiaengine.companion.fileprovider`), the `org.regiaengine.companion.EXTRA_MANIFEST` JSON extra, and `FLAG_GRANT_READ_URI_PERMISSION`. It never writes into another app's storage.
>   - `<queries>` declares only the `org.regiaengine.companion.IMPORT_BUNDLE` intent action so the app can hand off bundles to installed compatible Regia Engine games on Android 11+ without `QUERY_ALL_PACKAGES`.
>   - Verified bundles are deleted from companion storage after the game confirms import.
