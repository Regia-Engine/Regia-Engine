# Driving an app in the iOS Simulator (agents)

iOS is a supported game platform (spec 140, ADR-10926; the Simulator bring-up is ADR-10443 and ADR-10753), not one
of the gating targets: Linux lanes do not cross-compile it, and it is checked on the Mac like macOS. An app running in
the iOS Simulator speaks the same agent protocol as a desktop app. The Simulator shares the Mac's file system and its
loopback interface, so a client on the Mac reads the app's `endpoint.json` and connects to `ws://127.0.0.1:<port>`
directly. No port forward is needed.

This page uses no new method. It shows where the endpoint lives and which existing methods cover the Simulator
rows.

## Build, package, launch

On the Mac (Xcode with an iOS Simulator runtime, rustup with `aarch64-apple-ios-sim`):

```sh
IPHONEOS_DEPLOYMENT_TARGET=16.0 cargo build --target aarch64-apple-ios-sim -p hello_window
mkdir -p hello_window.app
cp target/aarch64-apple-ios-sim/debug/hello_window hello_window.app/
cp samples/hello_window/ios/Info.plist hello_window.app/
codesign --force --sign - hello_window.app
xcrun simctl boot <udid>; xcrun simctl bootstatus <udid> -b
xcrun simctl install <udid> hello_window.app
export REGIA_AUTOMATION_TOKEN=$(openssl rand -hex 32)   # the run's grant (agent-seat.md)
export SIMCTL_CHILD_REGIA_AUTOMATION_TOKEN=$REGIA_AUTOMATION_TOKEN SIMCTL_CHILD_REGIA_AUTOMATION_METHODS='*'
xcrun simctl launch --stdout=out.log --stderr=err.log <udid> dev.regia.hello
```

`Info.plist` must declare `UIApplicationSceneManifest` with the delegate class `RegiaWindowSceneDelegate`, as
`regia package` writes it. Without it an app linked against the iOS 27 SDK exits at launch with "UIScene life cycle
is required for apps built with this SDK" ([UIKit scenes](kib-ios-lifecycle-platform.md#uikit-scenes)).

## Finding the endpoint

A packaged app has no project directory, so the agent server writes its endpoint and token to the app's data
container. `REGIA_AGENT_DIR` is not applied in that case.

```sh
data=$(xcrun simctl get_app_container <udid> dev.regia.hello data)
export REGIA_AGENT_DIR="$data/Library/Application Support/RegiaEngine/hello_window/agent"
cargo run -p regia_agent --example smoke -- .      # the v0 smoke, with the same grant
```

## The Simulator rows

`cargo run -p regia_agent --example ios_sim_rows -- --udid <udid> --bundle dev.regia.hello --app hello_window
--out <dir>` finds the endpoint itself and checks the following rows:

| Row | Methods | Check |
|---|---|---|
| IOS-11 | `agent.hello` | protocol version, frame ≥ 120 |
| IOS-11 | `play.pause`, `seeing.screenshot`, `play.resume` | The engine screenshot and `xcrun simctl io <udid> screenshot` agree on the center color within 12/255 per channel, and neither is black |
| IOS-12 | `lifecycle.drill { "cycles": 50 }`, `lifecycle.get` | `drill.pending` reaches 0, `audit.clean`, resumes grew by 50 |
| IOS-12 | `lifecycle.get` | 5 real background and foreground cycles: launch `com.apple.Preferences`, then relaunch the bundle id. The resume count grows by one per cycle, and the audit stays clean |
| IOS-11 | `quit.request` | `will_exit` is true and the process ends |

It writes `ios-sim-rows.json` and both screenshots to `<dir>`. On iOS, winit ignores the event loop's `exit()`, so
the runner runs the clean exit and ends the process itself (ADR-10753).

## Known limits

- The Simulator's Metal device allows 23 sampled textures per shader stage and lacks indirect execution, base
  vertex, cube-array textures and comparison samplers. The boot pipeline warm job fails on the lab forward layout
  and logs `pipeline warm job canonical frame failed`; the clear-only sample keeps running.
- On iOS the window is the screen: size and mode requests are refused with `window_size_fixed`, as on Android.
- Physical devices need a different path: a LAN listener and `connect_remote` (spec 140 § 6.5).
