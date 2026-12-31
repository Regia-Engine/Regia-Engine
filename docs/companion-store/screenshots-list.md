# Regia Companion — Store Screenshots List

Required screenshot captures before store submission (US English, clean status bars, zero partner
game names or proprietary third-party game art — use generic synthetic demo game names such as
`Sandbox Harbor` or `Demo World`).

## Required Store Dimensions

### Google Play
- **Phone (required, 2–8 screenshots, 9:16 portrait):** `1080 × 1920` px or `1280 × 2856` px (Pixel 9 Pro).
- **7-inch Tablet (recommended, 9:16 or 16:9):** `1200 × 1920` px.
- **10-inch Tablet (recommended, 16:10):** `1600 × 2560` px.
- **Feature Graphic (required):** `1024 × 500` px PNG/JPEG (Regia Companion mark + short tagline on dark slate).
- **App Icon (required):** `512 × 512` px 32-bit PNG (no rounded-corner mask baked in; Play applies adaptive mask).

### Apple App Store
- **6.9" iPhone Display (required):** `1320 × 2868` px (or `1290 × 2796` px for 6.7" fallback).
- **6.5" iPhone Display (fallback if needed):** `1284 × 2778` px.
- **13" iPad Display (required because `UIDeviceFamily = [1, 2]`):** `2064 × 2752` px (portrait).
- **App Icon:** `1024 × 1024` px opaque RGB PNG (no alpha channel).

## Shot List (5 Store Frames per Form Factor)

| # | Screen | State to Capture | Caption Draft (US English) |
|---|---|---|---|
| 1 | **Home (populated)** | 2–3 generic demo games in the game list (`Demo World`, `Coastal Sandbox`), prominent **Scan Pairing QR Code** CTA, `LAN Direct` pill visible | "Scan a pairing QR code to pull verified bundles over local Wi-Fi." |
| 2 | **Receiving (active)** | Active multi-GB transfer at ~62%, progress bar filled, `Encrypted LAN transfer (ChaCha20-Poly1305)` note, peer LAN IP shown, **Cancel Transfer** button visible | "Fast, end-to-end sealed LAN transfers with live progress." |
| 3 | **Receiving (resuming)** | `Resuming from partial file` indicator (`sync` icon) after reconnect/pause, preserving committed chunks | "Automatic chunk-level resume if Wi-Fi drops." |
| 4 | **Hand-off Result** | `Bundle Verified` hero with SHA-256 prefix, target package ID, and platform primary button (**Send to Game** on Android screenshots / **Open Share Sheet** on iOS screenshots) | "Verify SHA-256 and hand straight to your game—then auto-clean." |
| 5 | **Settings** | **Storage Used** card (`0 B staged`), **Clear Cache** button, **Privacy: Zero Data Collected** card, and **About & Licences** row | "Zero data collected. Local network only." |

## Capture Notes

- Capture Android shots on the dedicated test Pixel 9 Pro (`TESTPHONE0002L`) with `adb exec-out screencap -p` after `adb shell cmd statusbar` / Demo Mode clean clock (`9:41` / `12:00`, full Wi-Fi and battery).
- Capture iOS shots from the Xcode Simulator (`iPhone 18 Pro Max` / `iPad Pro 13-inch`) via `xcrun simctl io booted screenshot <out.png>` with status bar override (`xcrun simctl status_bar booted override --time 9:41 --wifiBars 3 --batteryState charged --batteryLevel 100`).
- Use `companion.navigate` in dev builds to position deterministic states cleanly without hand-editing pixels.
