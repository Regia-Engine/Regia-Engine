# UIKit scenes, composed text, live screen settings and Bonjour

How an iOS game built with the engine runs under UIKit's scene life cycle, takes text from input
methods that compose, turns while it is open, and lets a development computer find its agent
(spec 140 § 4, § 6.1, § 6.2 and § 6.5). The drills and the surface audit are in
[Mobile lifecycle](mobile-lifecycle.md).

| Method | Permission | What it adds here |
|---|---|---|
| `lifecycle.get` | read | `bonjour` (the advertisement) and `audit.submits_while_suspended` (every GPU submit). |
| `window.get` | read | `mobile_screen` (what the game asked for) and `mobile_screen_applied` (what the open window has). |
| `window.set` | play | `mobile_screen` changes the settings while the window is open. |

## UIKit scenes

Apps built with the iOS 27 SDK must use the scene life cycle; UIKit ends the process at launch
otherwise. The window backend declares one scene delegate class, `RegiaWindowSceneDelegate`, and
every package the engine writes names it in `Info.plist`:

```xml
<key>UIApplicationSceneManifest</key>
<dict>
  <key>UIApplicationSupportsMultipleScenes</key><false/>
  <key>UISceneConfigurations</key>
  <dict>
    <key>UIWindowSceneSessionRoleApplication</key>
    <array><dict>
      <key>UISceneConfigurationName</key><string>Default</string>
      <key>UISceneDelegateClassName</key><string>RegiaWindowSceneDelegate</string>
    </dict></array>
  </dict>
</dict>
```

A hand-made bundle needs the same block; `samples/hello_window/ios/Info.plist` has it. The app keeps
the SDK version the linker wrote into the executable. The packager and `cargo xtask ios-sim-pass`
never rewrite it, and `xcrun vtool -show-build <executable>` shows it.

The game sees no difference: the scene's changes arrive as the same `Resumed` and `Suspended`
events, one of each per change. An app without the scene block still gets them from the application
delegate, on SDKs that allow that.

## GPU work in the background

Metal refuses command buffers from an app in the background. `audit.submits_while_suspended` in
`lifecycle.get` counts every submit made between `Suspended` and `Resumed`. The count is taken where
wgpu hands command buffers to the backend, so it includes bakes, readbacks, uploads and pipeline
warm-ups, whichever code made them. It must stay 0; a submit also adds a
`gpu_submit_while_suspended` violation.

## Composed text

Japanese, Chinese, Korean and other input methods mark text while it is being composed. The text view
behind the software keyboard implements `UITextInput`, so a focused `TextInput` receives the same
`ImeEvent`s as on a desktop:

1. `Enabled` at the first marked text.
2. `Preedit` with the marked text, then `PreeditCursor` with the caret in bytes, at each change.
3. An empty `Preedit`, then `Commit` with the chosen text.
4. `Disabled` when the field loses the focus. An unfinished composition is dropped, not committed.

Plain typing still arrives as `KeyboardInput`. The candidate list follows the field's caret.

## Live screen settings

The `MobileScreen` resource can change at any time; the open window follows on the next frame.
`window.set` changes it from an agent. Only the fields given change:

```json
{"method": "window.set", "params": {"mobile_screen": {"orientation": "portrait"}}}
```

| Field | Values |
|---|---|
| `orientation` | `landscape`, `portrait` or `all`. |
| `defer_system_edge_gestures` | `true`: the first swipe from an edge goes to the game. |
| `hide_home_indicator` | `true`: the home indicator fades out. |

An unknown field or orientation is refused with `window_value_unknown`, and nothing in the call is
applied. `mobile_screen_applied` in the answer is `null` on platforms without these settings; on iOS
it equals `mobile_screen` one frame later. `Info.plist` limits the result: an orientation missing from
`UISupportedInterfaceOrientations` cannot be reached.

A rotation is a resize. `window.get`'s `physical_width` and `physical_height` swap, and
`surfaces.created_total` in `lifecycle.get` stays the same.

## Bonjour

A development build that opens the agent's LAN listener on an iOS device advertises it as
`_regia-agent._tcp`. The instance name and the TXT entry `id` are both the bundle id (the name
is cut to the 63 bytes DNS-SD allows; `id` is whole). The token and the device's name are never
advertised. `lifecycle.get` reports it:

```json
{ "bonjour": { "service": "_regia-agent._tcp", "name": "com.example.game", "port": 7777,
               "advertised": true, "error": null } }
```

`bonjour` is `null` without a LAN listener, which includes every shipping build. On a Mac,
`dns-sd -B _regia-agent._tcp` lists the advertisements.

| `error` | Meaning |
|---|---|
| `bonjour_unsupported` | The platform has no system DNS-SD service (anything but macOS and iOS). |
| `bonjour_invalid` | The bundle id, the port or a TXT entry cannot be advertised. |
| `bonjour_refused` | The system refused. On a device, allow "Local Network" for the app in Settings. |

A failed advertisement does not stop the listener. An answer on the network is a hint, not proof: any
computer there can advertise the same id. The editor uses one only when the console line has not
arrived, only if exactly one private IPv4 address answers on the port of its own launch, and the
agent still asks for the token.

## Checking it

- `cargo test -p regia_platform --lib kib_ios_lifecycle_platform`: the settings, composition, scene
  state and advertisement logic, on any host.
- `cargo test -p regia_render --test kib_ios_lifecycle_platform_submits`: submits outside the frame
  path are counted. It needs a GPU adapter; a software one is enough.
- `cargo xtask ios-sim-pass --udid <simulator>` on a Mac: the packaged app under the real SDK,
  background cycles without a submit, rotations (`IOS-SCREEN` rows) and composed text through UIKit
  into a text field (`IOS-TEXT`, the `ios_text_rows` example of `regia_ui`).
- To type with a real keyboard, start that example with `REGIA_TEXT_LOG=<file>` in its environment. It
  then sends nothing itself, keeps the field focused and appends one
  `{"text": "…", "preedit": "…"}` line for each change.
