# iOS packaging and install (agents)

How an agent builds, installs and launches an iOS game and reads the results (spec 140 § 5, ADR-10926). Everything
runs on a Mac; any other host answers `ios_needs_macos`. Users sign with their own Apple team; never write a team,
identity or profile into a committed file (use `env:VAR` in `Regia.toml`), and never print an identity's name.

## Package: `regia package --platform ios --json`

```sh
regia package --project <p> --platform ios --sim --format app --json
regia package --project <p> --platform ios --device [<UDID>] --format ipa --json
```

The last stdout line is one object (spec 21 § 1): `{"ok": true, "artifact": ".../dist/ios/<Name>.app", "platform":
"ios", "profile": "dev", "build_info": ".../<Name>.app/build_info.json", ...}`, or `{"ok": false, "error": {"code",
"message"}}`. With `--format ipa` the `artifact` is the `.ipa` and `build_info` names the file in the `.app`
beside it (`dist/ios/<Name>.app/build_info.json`), the bundle the archive was made from. An iOS refusal keeps its documented code in `error.code` (`ios_needs_macos`, `ios_profile_expired`, …, the
table below), as `install-ios --json` does; other failures say `package_failed`. `build_info.json` adds `ios_target` (`simulator` | `device`), `ios_min` (`16.0`),
`audio_session`, `signature` (`adhoc` | `development`) and, on devices, `ios_team` and `ios_profile_expires`.

Signing a device build: `[platforms.ios] profile` (a path relative to the project, or `env:VAR`) is used as is;
without it the newest valid profile for the bundle id in Xcode's profile folders that lists `--device <UDID>` is
chosen (pass the UDID: a bare `--device` cannot check the device). The signature claims the exact App ID with the
profile's own App ID prefix (it can differ from the team id) and the team id, keeps the profile's concrete
entitlements, turns a covering wildcard (`TEAM.*` keychain group) into the App ID and drops other wildcards.

Check a bundle without a Mac: `package_ios::check_app_bundle` (unit-tested) reads the same layout the package
writes; on the Mac, `plutil -lint <app>/Info.plist` and `codesign --verify --deep --strict <app>`.

## Install and launch: `regia install-ios --json`

```sh
regia install-ios --project <p> [--sim [<UDID>] | --device <UDID>] [--app <path.app> | --no-build]
                  [--dev-launch <value>] [--arg <a>]... [--no-console] --json
regia install-ios --project <p> --device <UDID> --uninstall --json
```

The result line is printed as soon as the app runs, before its console:
`{"ok": true, "target": "simulator", "udid": "...", "bundle_id": "com.example.game", "pid": 41234, "app": "..."}`.
On a device `pid` comes from `devicectl`'s launch result. With the console attached, when that file has no pid, the
command looks for the app's executable in the device's process list (up to three short tries); `pid` is `null` only when
both name no process, which never fails the launch. With the
console, every later line is the app's stdout and stderr, on stderr. `--dev-launch` is a
`regia_framework::dev_launch::DevLaunch` encoding; it reaches the app as `--regia-dev-launch <value>`.

- **Simulator agent:** the app listens on `127.0.0.1:<port>` of the Mac. With a dev launch you know the port and
  token; without one, `install-ios` copies the app's `endpoint.json` and token into `<p>/.regia/agent/`, so
  `regia agent call agent.hello --project <p>` works. A bare `--sim` picks a booted iPhone, else an iPhone of the
  newest runtime, by its device type (a renamed iPhone Simulator still counts).
- **Device agent:** give the dev launch an `h<hex>` host field (the Mac's LAN address); the app prints
  `regia agent listening <addr>:<port>` on its console, and `Client::connect_remote` connects (see
  [devices over Wi-Fi](ios-device.md)).

## Toolchain: `regia doctor --platform ios --json`

Rows for Xcode, Simulator runtimes, the two rustup targets, signing identities (kind and SHA-1 prefix only),
profiles (bundle id, team, expiry, device count), paired devices (model, UDID, Developer Mode) and the
`[platforms.ios]` `env:` settings (set or not, never the value). With `[platforms.ios] profile` set, the row
`profile ([platforms.ios] profile)` checks that file the way `regia package` will (bundle id, expiry, the paired
devices) instead of listing Xcode's profiles. See [toolchain doctor](doctor.md).

## Error codes

| Code | Meaning | Fix |
|---|---|---|
| `ios_needs_macos` | not a Mac | run on a Mac with Xcode |
| `ios_identity_missing` | a device build without `[platforms.ios] sign_identity` | set it (`env:REGIA_IOS_IDENTITY`) |
| `ios_signing_env_unset` | a `[platforms.ios]` `env:VAR` is not set | export the variable |
| `ios_profile_missing` | no valid development profile for the bundle id | run an Xcode project with that bundle id on the device once |
| `ios_profile_expired` | the profile's expiry has passed | renew it (personal-team profiles last 7 days) |
| `ios_profile_missing_device` | the profile does not list the `--device` UDID | register the device, renew the profile |
| `ios_profile_bundle_mismatch` | the configured profile is for another bundle id | use the profile for `[project] id` |
| `ios_profile_team_mismatch` | the profile's team is not `[platforms.ios] team_id` | fix one of them |
| `ios_profile_invalid` | a profile that does not decode | replace the file |
| `ios_plist_text_invalid` | a manifest text holds a character XML cannot carry | edit the text |
| `ios_plist_invalid` | a property list that does not parse | — |
| `ios_icon_invalid` | `[platforms.ios] icon` is missing or not an image | fix the path |
| `ios_bundle_invalid` | the assembled bundle fails the layout check | a packaging bug: report it |
| `ios_sign_failed` | codesign refused (locked keychain, wrong identity) | unlock the keychain; `regia doctor --platform ios` |
| `ios_ipa_too_large` | the bundle exceeds 32-bit ZIP limits | — |
| `ios_ipa_invalid` | an `.ipa` that does not read back | — |
| `ios_simulator_missing` | no iOS Simulator, or the named UDID is not available | add a runtime in Xcode |
| `install_ios_failed` | any other install or launch failure | read `message` |
| `manifest_ios_orientation`, `manifest_ios_devices`, `manifest_ios_audio_session`, `manifest_ios_local_network`, `manifest_ios_team_id` | a bad `[platforms.ios]` value | use a listed value |

The editor's Launch targets `ios-simulator` and `ios-device` are documented on [editor launch](editor-launch.md).
