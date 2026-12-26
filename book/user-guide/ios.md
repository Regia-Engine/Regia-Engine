# iOS (iPhone and iPad)

Regia Engine games run on iPhone and iPad (ADR-10926, spec 140). You build, sign, install and launch them from a
Mac, with the `regia` command line or the editor's **Launch** menu. The editor itself stays on the desktop.

| | |
|---|---|
| Devices | iPhone and iPad with an Apple GPU of family 7 or later (A14, iPhone 12, and newer) for full speed; older devices on iOS 16 run with lower frame rates |
| Minimum OS | iOS 16.0 (iPadOS 16.0) |
| Rust targets | `aarch64-apple-ios` (devices), `aarch64-apple-ios-sim` (the Simulator on an Apple-silicon Mac) |
| Build host | a Mac with Xcode; any other host refuses with `ios_needs_macos` |
| Signing | **your own** Apple team. A free personal team is enough to run on your own devices |

## One-time setup on the Mac

1. **Install Xcode** (the full app, not only the Command Line Tools), open it once, then select it:
   `sudo xcode-select -s /Applications/Xcode.app`.
2. **Add an iOS Simulator runtime:** Xcode > Settings > Components > iOS.
3. **Install rustup and the iOS targets** (Homebrew's `rustc` has no iOS standard library):
   `rustup target add aarch64-apple-ios aarch64-apple-ios-sim`.
4. Check it all: `regia doctor --platform ios`. Every missing item names what to do.

For devices you also need, once:

5. **Your Apple ID in Xcode:** Xcode > Settings > Accounts > add. A free Apple ID gives you a *personal team*.
6. **Developer Mode on the device:** Settings > Privacy & Security > Developer Mode, then restart the device.
7. **Pair the device** with the Mac (connect it, tap *Trust*), and check it in Xcode > Window > Devices and
   Simulators.
8. **A development profile for your bundle id** (`[project] id` in `Regia.toml`): create an empty iOS App project
   in Xcode *outside your game's folder*, give it the same bundle identifier and your team, pick your device and
   press Run once. Xcode registers the device and makes the profile. `regia` finds it in Xcode's profile folders
   (or set `[platforms.ios] profile` to a `.mobileprovision` path, relative to the project folder, or `env:VAR`;
   `regia doctor --platform ios` then checks that file).
9. The first time the game runs on a device, iOS asks you to trust the developer: Settings > General > VPN & Device
   Management > your developer > Trust.

Personal-team profiles last 7 days, and a personal team can have at most 3 apps on a device. When a profile
expires, `regia package` stops with `ios_profile_expired`; repeat step 8 to renew it.

## Configure the game

`Regia.toml` (all keys are optional; full list in spec 21 § 2):

```toml
[platforms.ios]
orientation = "landscape"                 # landscape | portrait | all
devices = "all"                           # all | iphone | ipad
icon = "assets/branding/icon.png"         # a 1024x1024 PNG; the home-screen sizes are made for you
team_id = "env:REGIA_IOS_TEAM_ID"         # your team id (Xcode > Settings > Accounts)
sign_identity = "env:REGIA_IOS_IDENTITY"  # "Apple Development: <your name>" or its SHA-1
```

Keep personal values out of committed files: `env:NAME` reads an environment variable. `security find-identity -v
-p codesigning` lists your identities.

## Package

```sh
regia package --platform ios --sim                  # dist/ios/<Name>.app for the Simulator (ad-hoc signed)
regia package --platform ios --device               # for devices, signed with your team
regia package --platform ios --device <UDID> --format ipa   # check the profile lists that device; also write the .ipa
```

The package cooks the `ios` platform (the same ASTC textures and mobile settings as Android), builds with
`IPHONEOS_DEPLOYMENT_TARGET=16.0`, writes `Info.plist`, the icons and `build_info.json`, signs the bundle and checks
the signature (`codesign --verify --deep --strict`). A shipping profile also writes the `.dSYM` under
`dist/ios/symbols/`. Without `--sim` or `--device`, a project that sets `sign_identity` builds for devices and any
other for the Simulator.

The bundle is flat:

```
dist/ios/<Name>.app/
  <exe>  Info.plist  PkgInfo  AppIcon60x60@2x.png  AppIcon60x60@3x.png  AppIcon76x76@2x~ipad.png  AppIcon83.5x83.5@2x~ipad.png
  content/  assets/  build_info.json  CREDITS.txt  sbom.json  (notices)
  embedded.mobileprovision        devices only
  _CodeSignature/
dist/ios/<slug>-ios.ipa           --format ipa
```

## Install and run

```sh
regia install-ios                         # package, install and launch on the Simulator, stream the console
regia install-ios --device <UDID>         # the same on a paired device (xcrun devicectl list devices)
regia install-ios --sim --no-build        # install the last package
regia install-ios --device <UDID> --uninstall
```

`--json` prints one result line when the app runs (`target`, `udid`, `bundle_id`, `pid`), then the console goes to
stderr. On the Simulator the game's agent endpoint is copied into the project's `.regia/agent/`, so
`regia agent call agent.hello` reaches it.

## From the editor

Pick **iOS Simulator** or **iOS device** in the Launch menu (on a Mac). The editor packages, installs and launches,
then connects the agent: over loopback on the Simulator, over Wi-Fi on a device (the device asks once for Local
Network access; tap *Allow*).

A saved launch profile can target either one (Window → Launch Profiles): it keeps the build profile, the device, the
start level and the game's arguments. While a dev build runs, edited assets reach the app without packaging again;
**Ctrl+Alt+U** pushes everything that changed at once.

## Limits

- App Store and TestFlight upload are not part of Regia Engine yet. The executable declares the SDK it was built
  with, and the package declares UIKit's scene life cycle, which the iOS 27 SDK requires.
- One window: iPad multiple-window (several scenes of one game) is not supported.
- Icons are loose PNG files, enough for development installs.
- No hot reload, native plugins, Steam, DLSS, XeSS or OpenXR on iOS (spec 140 § 11).

Agents: [iOS packaging and install (agents)](../agents/ios-packaging.md), [the Simulator](../agents/ios-simulator.md),
[devices over Wi-Fi](../agents/ios-device.md), [toolchain doctor](../agents/doctor.md).
