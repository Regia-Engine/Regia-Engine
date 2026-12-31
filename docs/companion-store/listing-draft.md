# Regia Companion — Store Listing Draft (US English)

- **Publisher:** Sphenisca Regia LLC
- **Package / Bundle ID:** `org.regiaengine.companion`
- **Pricing:** Free (no in-app purchases, no ads, no subscriptions)
- **Content Rating / Age Rating:** Everyone / 4+ (utility app; ships no game content)

---

## Google Play Store Draft

### App Name (max 30 characters)
`Regia Companion` (15 chars)

### Short Description (max 80 characters)
`Transfer player-owned game bundles over local Wi-Fi to Regia Engine games.` (74 chars)

### Full Description (max 4,000 characters)

Regia Companion transfers player-owned data bundles from your computer to Regia Engine games installed on your phone or tablet over your local Wi-Fi network.

How it works:
1. Open a Regia Engine game on your computer and start a local bundle hand-off to display a one-time pairing QR code.
2. Open Regia Companion on your phone and tap Scan Pairing QR Code (or enter the pairing code manually over local network discovery).
3. Regia Companion pulls the bundle directly from your computer over LAN using per-chunk encryption (ChaCha20-Poly1305) and verifies the complete file with SHA-256. If your Wi-Fi drops mid-transfer, committed chunks stay saved locally so the transfer resumes from where it stopped.
4. Once verified, tap Send to Game to hand the bundle directly to the installed game using Android's secure content-URI read grant.
5. After the game confirms import, Regia Companion deletes its temporary staged copy automatically to free space on your device.

Works with any Regia Engine game:
- Game-agnostic utility supporting games from any studio that implements the Regia companion hand-off protocol.
- Keeps a simple on-device list of games you have transferred bundles for (display name, package ID, and icon hash from each bundle manifest).
- Ships no games, maps, or third-party content of its own.

Private by design:
- Local network only: bundles travel directly from your computer to your phone without cloud storage or relay servers.
- Zero data collected: no accounts, no analytics, no telemetry, no advertising SDKs, and no tracking.
- No camera permission required on Android (uses Google Play Services' built-in code scanner) and no broad external storage permissions.

### Category & Tags
- **Category:** Tools
- **Contact / Support Website:** `https://regiaengine.com/companion` (placeholder until site page publishes)
- **Privacy Policy URL:** `https://regiaengine.com/privacy/companion` (placeholder until site page publishes)

---

## Apple App Store Draft

### App Name (max 30 characters)
`Regia Companion` (15 chars)

### Subtitle (max 30 characters)
`Local Wi-Fi Game Bundle Helper` (30 chars)

### Promotional Text (max 170 characters)
`Scan a one-time QR code on your computer to transfer verified, player-owned bundles directly over local Wi-Fi to your installed Regia Engine games.` (147 chars)

### Description

Regia Companion transfers player-owned data bundles from your desktop computer to Regia Engine games installed on your iPhone or iPad over your local Wi-Fi network.

Simple, local, verified transfers:
- Scan the one-time pairing QR code displayed by your desktop game, or enter the pairing key manually using local Bonjour discovery.
- Transfers run directly over your local Wi-Fi with per-chunk ChaCha20-Poly1305 encryption and full-file SHA-256 verification.
- Resumable downloads: if you switch apps or your Wi-Fi drops, verified chunks are preserved so transfers pick up without starting over.
- Hands the verified `.regiabundle` file directly to your installed game through the standard iOS share sheet.
- Deletes its temporary staged copy once import is confirmed, and excludes temporary staging files from iCloud Backup.

Built for any Regia Engine game:
- Works with any game built on Regia Engine from any studio.
- Keeps a local, on-device list of games taken from verified bundle manifests.
- Ships no games or downloadable store content inside the app.

Zero data collection:
- No accounts or sign-in.
- No cloud uploads or relay servers.
- No analytics, crash tracking, or advertising identifiers.

### Keywords (max 100 characters, comma-separated)
`regia,companion,lan,transfer,wifi,bundle,qr,scanner,local,file,game,utility` (75 chars)

### Category
- **Primary Category:** Utilities
- **Secondary Category:** None
