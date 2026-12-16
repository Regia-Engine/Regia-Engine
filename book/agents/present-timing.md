# Present timing

ADR-14604. Code: `regia_render::present_timing` (`PresentTimes`, `PresentStamp`, `PresentTimeSource`,
`estimate_next_present`, `present_with_timing`), `regia_platform::Monitors::current_refresh_period`.

A frame pacer needs three things from the display: when each frame was presented, how long one refresh
lasts, and when the next frame can reach the screen. The renderer keeps all three in the `PresentTimes`
resource for the primary window.

## For game code

```rust
use regia::prelude::*;
use regia_render::PresentTimes;

fn pace(mut times: ResMut<PresentTimes>) {
    for stamp in times.take() {
        // stamp.frame: the Time::frame_count of the presented frame
        // stamp.at: an Instant; stamp.source: Cpu or Vulkan
    }
    let period = times.refresh_period();                       // Option<Duration>
    let next = times.next_present_estimate(std::time::Instant::now());
}
```

- `take()` drains the stamps recorded since the last call, oldest first. Stamps are monotonic: a stamp
  earlier than the previous one is dropped and counted (`out_of_order`). At most 256 stamps wait for
  `take()`; older ones are dropped and counted (`overflowed`).
- `refresh_period()` is the driver's refresh cycle when it reports one, else the current mode of the
  monitor the primary window is on (`Monitors::current_refresh_period`, from the reported millihertz rate,
  so a 59.94 Hz mode gives 16.683 ms). `refresh_period_source()` says which.
- `next_present_estimate(now)` is the first `last + k × period` (k ≥ 1) that is not before `now`, where
  `last` is the newest stamp. `estimate_next_present(last, period, now)` is the same rule as a function.

### Sources

| Source | Where | What the time means |
|---|---|---|
| `Vulkan` | Linux and Android, Vulkan, when the adapter offers `VK_GOOGLE_display_timing` | The driver's `actualPresentTime`: when the display started to show the frame. Arrives one or more frames after its present. |
| `Vulkan` | Linux and Android, Vulkan, when the adapter offers `VK_KHR_present_wait` but not display timing (desktop NVIDIA and Mesa) | When a poll before or after a later present first found the frame shown: never before the display showed it, late by at most one poll interval. |
| `Cpu` | Everywhere else, and on a driver that reports no past presentation | `Instant::now()` right after the present call returned: when the swapchain took the frame. With FIFO it trails the display by up to the swapchain's queue depth. |

The renderer asks a windowed device for `VULKAN_GOOGLE_DISPLAY_TIMING` when the adapter has it. Each
primary-window present is tagged with a present id (no earliest-present time, so presentation is
unchanged), and the past presentation timings are read after each present. The extension reports times on
`CLOCK_MONOTONIC` on Linux and Android, the clock `Instant` reads, so the stamps are placed on the same
timeline as the game's own `Instant`s. A driver time more than 2 s from now is treated as another clock and
the swapchain falls back to CPU stamps. So does a swapchain whose driver has not reported any of its first 16
presents. A present the driver never reports (a frame a mailbox swapchain replaced) has no stamp and is
counted in `unreported`.

Without display timing, the engine's wgpu-hal enables `VK_KHR_present_id` and `VK_KHR_present_wait` on a
windowed device when the adapter has both. Each primary-window present carries a present id, and
`vkWaitForPresentKHR` is polled with a zero timeout before and after each present. When one poll finds several
presents shown, only the newest is stamped (the others are counted in `unreported`), since their times cannot be
told apart. A game that builds upstream wgpu-hal (its root `Cargo.toml` lacks the engine's `[patch.crates-io]`)
has no present-wait source.

`REGIA_PRESENT_TIMING=cpu` keeps both extensions off and every stamp a CPU stamp.

A host that presents its own surface (a `FrameRenderer` embedding) calls
`present_with_timing(&mut times, &device, &surface, frame, texture)` in place of `queue.present(texture)`,
and `times.surface_replaced()` after it creates a new surface or device (a new swapchain can reuse a
dropped one's handle; the window renderer does this itself for the primary window).

Not yet: Wayland `wp_presentation` and DXGI frame statistics as sources, and driver times on Windows.

## Agent method

| Method | Permission | What it does |
|---|---|---|
| `render.present_times` | read | The primary window's present stamps, their source, the refresh period and the next-present estimate. |

`render.present_times` answers `{ "present": false }` without the renderer, else
`{ present, source, driver_timing, refresh_period_ms, refresh_period_source, next_present_in_ms,
mean_interval_ms, presents, recorded, pending, overflowed, out_of_order, unreported, stamps }`. `stamps` holds
the last 120 stamps, oldest first, each `{ frame, source, age_ms, interval_ms }` (`age_ms` before now,
`interval_ms` after the previous stamp, `null` on the first). Reading does not drain the stamps that `take()`
returns.

<!-- not-a-request -->
```json
{ "present": true, "source": "vulkan", "driver_timing": true, "refresh_period_ms": 16.67,
  "refresh_period_source": "driver", "next_present_in_ms": 9.1, "mean_interval_ms": 16.67,
  "presents": 600, "recorded": 598, "pending": 0, "overflowed": 0, "out_of_order": 0, "unreported": 0,
  "stamps": [{ "frame": 598, "source": "vulkan", "age_ms": 24.2, "interval_ms": 16.67 }] }
```

To check which source a build uses:

```sh
regia agent call render.present_times '{}'   # source cpu or vulkan, refresh_period_ms
```

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
render.present_times
```
