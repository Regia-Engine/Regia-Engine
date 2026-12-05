# Check the native boot splash

A windowed host can insert a `BootSplash` built with `with_native_present()` before running
the app. On a visible X11, Wayland or Windows primary window the renderer submits its image,
text and opaque background as soon as the window exists. The renderer starts creating the
graphics instance and device after submission. The primary window keeps its unfinished
splash at full opacity through the swapchain handoff. The host calls `finish()` when its next screen is ready. Its usual
fade-out and duration cap apply when that happens during GPU startup.

Request the timeline with read permission after the app starts answering agent calls.

```json
{"jsonrpc":"2.0","id":1,"method":"render.boot_timeline","params":{}}
```

Read the `marks` array in order. A successful software present gives `resumed`,
`native_splash_present`, `instance_start`, `instance`, `device`, `surface`, then `first_present`
for the swapchain. In a multiwindow host, `first_present` records the first swapchain
submission on any window. The two instance marks bracket the graphics instance constructor. Subtract
the native mark's `ms` from the device mark's `ms` to measure how much
device initialization the branding covered. These are application submission times. The OS
compositor controls when pixels reach the display. On Windows the sample's clock starts at
its first mark in `main`. To measure Windows launch-to-brand time, set
`REGIA_JSON_LOG` to a fresh trace file. Subtract the process creation time
(`$process.StartTime.ToUniversalTime()` in PowerShell) from the UTC `wall` on the
`boot: native_splash_present` event. Linux measures process age directly.

With an explicitly hidden or deferred window, an already-created device, Android, Apple
platforms, an unsupported X11 visual, or a native transfer failure, the swapchain presents
the splash. The timeline records
`native_splash_fallback` for this attempted boot. An Android host can supply pre-device artwork
through its activity launch theme. A headless app has no window to present to.

Use the windowed `boot_probe --exit-on-first-present` with a fresh `REGIA_PIPELINE_CACHE_DIR` to reproduce.
Its `BOOT_PROBE` report captures the handoff before the sample waits for game-scene warm-up. Set the driver cache to a fresh private
directory as well when measuring driver-cold startup. Repeat with a second empty cache and
`--swapchain-splash` for a comparison on the same executable. Hosts can inspect the baked-in guide
through `agent.guide` with topic `native-boot-splash`.
