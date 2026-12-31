# iOS devices: reaching the agent over Wi-Fi

An iPhone or iPad has no `adb forward`, so a Mac cannot reach the agent's loopback listener on the device. A dev
build started with a dev launch that names the Mac gets a **LAN dev listener** instead (spec 140 § 6.5, ADR-10755).
iOS is a supported game platform (ADR-10926). The dev launch and its LAN listener are a development path: the LAN
listener exists only when the app is started with a dev launch that names the Mac.

## Starting the game with a dev launch

The dev launch is the same `v1.…` value Android passes in its intent extra (ADR-8472), given on the command line
after `--regia-dev-launch`:

```sh
xcrun devicectl device process launch --device <udid> --console <bundle id> \
    --regia-dev-launch v1.p47811.t<64 hex token>.h<hex of "<lan-host>">
```

| Field | Meaning |
|---|---|
| `p<port>` | The port the listener binds on the device (1024..=65535). |
| `t<token>` | The one-time token the host made (32..=128 lowercase hex digits). |
| `h<hex>` | The dev host's IP address, its text as lowercase hex. Needs `p` and `t`. |

With `h`, the game binds the device's address on the route to that host, prints
`regia agent listening <device ip>:<port> (dev host <host>)` to stdout (the `--console` output shows it), and
accepts connections **only from that host**, which must still present the token. Without `h` nothing changes: the
listener stays on loopback.

## Connecting from the host

`regia_agent::client::Client::connect_remote(addr, token)` dials the printed address. It admits only private
addresses (IPv4 RFC 1918 or link-local, IPv6 unique-local or link-local). `Client::connect` and `endpoint.json`
still refuse every non-loopback host. After the connection, every method works as on the desktop, for example
`agent.hello`, `seeing.screenshot`, `play.hitch_report`, `memory.report`, `thermal.get`, `lifecycle.get` and
`lifecycle.drill`.

The `device_pass` example runs the device pass rows over this connection:

```sh
cargo run -p regia_agent --example device_pass -- <lan-host> <token> out/ \
    --soak-minutes 10 --profile MobileLow --drill 50 --watch-secs 120
```

`--call METHOD JSON` (repeatable) sends any agent method with its params before the soak, in order, and saves the
answer; for example `--call thermal.set_override '{"status":"critical"}'` drives the thermal governor's render
scale down to compare fill cost on one device.

## The Local Network permission

The first time the game listens on the network, iOS asks "Allow … to find and connect to devices on your local
network?". Someone holding the device taps **Allow** once per app install. Until then, or after a refusal,
connections fail. A refusal is changed in Settings › Privacy & Security › Local Network. Installing a new build
over the same bundle id keeps the answer; uninstalling the app forgets it. While the prompt is on
screen the app is inactive: a connection opens but requests time out (`F0006`, "the app may be paused by the OS").

The Mac has the same kind of permission. An unsigned host tool started over ssh (such as `device_pass`) may get
"No route to host" when it dials the device, while Apple's own tools connect. Relay through `/usr/bin/nc` on the
Mac (a loopback port forwarded to the device address) or run the tool from Terminal and allow it there.

## While the agent drives the device

A dev launch with a LAN host keeps the screen on (`KeepScreenOn`, `UIApplication.idleTimerDisabled`): nobody
touches a device that the agent drives, and the idle timer would otherwise lock it and suspend the app. On iOS the
window is the whole screen, so `seeing.screenshot` returns the screen's native size (1320x2868 on an iPhone 17 Pro
Max in portrait) and size or windowed-mode requests are refused as on Android.

## Reading performance and memory on a device

- iOS runs the renderer's mobile paths, as Android does: the Mobile presets draw with the lite forward shader and at
  their render scale. The scale needs the post stack (or TAAU): a game with the post stack off draws native pixels at
  any scale, and the log says so once ("render scale ... not applied"; the thermal governor's line ends with
  "(not applied: post stack and TAAU off)"). `render_scale_permille` in the frame summary is the scale the frame
  really drew at; check it before comparing frame times across scales.
- `memory.report`'s `gpu.device_allocated_bytes` is the GPU memory the device holds (Metal's `currentAllocatedSize`;
  `gpu.available` stays `false` on Metal, which has no allocator report). Next to `process.footprint_bytes` and
  `process.available_bytes` it tells GPU growth from CPU growth.
- On a ProMotion device (120 Hz) the window asks the panel for its full rate when it opens, and the frame pacer's rate
  hint lowers it. The app's `Info.plist` must set `CADisableMinimumFrameDurationOnPhone` to `true` for an iPhone to
  go above 60 Hz (the device plist in `samples/hello_window/ios/` does).

## Codes

| Code | Where | Meaning |
|---|---|---|
| `dev_launch_bad_host` | dev launch decode (logged, launch ignored) | `h` is not an IP literal on a private network. |
| `dev_launch_agent_incomplete` | dev launch decode | A port without a token, a token without a port, or a host without both. |
| `agent_peer_refused` | device log | A connection from any address but the dev host was closed before the handshake. |
| `agent_local_network_denied` | device log | Nothing connected to the LAN listener within 30 s; on iOS, check the Local Network permission. |
| `agent_listener_rebound` | device log | Eight accepts in a row failed (iOS closes a backgrounded app's listening socket) and the listener was bound again on the same address; reconnect after the app is back in the foreground. |

## Limits

- The Bonjour advertisement ([`_regia-agent._tcp`](kib-ios-lifecycle-platform.md#bonjour)) names the app and its
  port, never the token. It is a hint for finding the address; the console line stays the first source.
- The app is unreachable while iOS has it in the background (suspended); reconnect after it comes back.
- Signing uses a free personal team: profiles expire after 7 days and at most three of your apps fit on one device.
