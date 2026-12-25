# Swapchain, HDR output and host paths (agents)

Each window's swapchain is planned from the surface capabilities, `OutputSettings` (present policy
and HDR request), the window's present mode, the backend and what the display reports about HDR
(ADR-525). `render.swapchain` reports the plan and the reasons behind it. `platform.paths` reports
where the app keeps its files on the host. Guide topic: `agent.guide {"topic": "swapchain"}`.

## `render.swapchain`

No parameters. Read-only. Returns `{ windows, count, unfocused_frame_callback }`, one entry per live window
surface, ordered by window entity. A headless app has no window surfaces and answers
`{ "windows": [], "count": 0, "unfocused_frame_callback": true }`. `unfocused_frame_callback` is
`regia_render::swapchain::FrameCallbackSettings::unfocused` (see [Wayland frame callbacks](#wayland-frame-callbacks)).

| Field | Meaning |
|---|---|
| `window` | Window entity bits. |
| `backend` | `vulkan`, `dx12`, `metal` (wgpu backend name). |
| `size` | `[width, height]` of the configured swapchain, in pixels. |
| `format`, `color_space` | wgpu names, for example `Bgra8UnormSrgb` / `Auto` (SDR), `Rgb10a2Unorm` / `Bt2100Pq` (HDR10), `Rgba16Float` / `ExtendedSrgbLinear` (scRGB). |
| `present_mode` | What the engine asked wgpu for (may be `AutoVsync` or `AutoNoVsync`). |
| `present_mode_effective` | The concrete mode after wgpu resolves an `Auto` mode: `AutoVsync` is `FifoRelaxed`, else `Fifo`; `AutoNoVsync` is `Immediate`, else `Mailbox`, else `Fifo`. |
| `alpha_mode` | `Opaque` whenever the surface lists it. |
| `frame_latency` | Frames the CPU may queue ahead of the display (2; `REGIA_FRAME_LATENCY` sets 1 to 3 for an A/B run, see below). |
| `copy_src` | The swapchain can be read back (screenshots). |
| `requested` | `{ present: vsync / uncapped / vrr / mailbox / fifo, window_present: vsync / vsync_relaxed / immediate, hdr: sdr / hdr10 / scrgb }`. |
| `hdr_active` | The configured color space is HDR. |
| `hdr_fallback` | Why an HDR request was configured as SDR: `not_offered` (the surface does not list the format and color space pair), `display_sdr` (the display is not in an HDR mode, for example Windows HDR is off) or `hdr_unsupported_on_backend` (the backend cannot express an HDR swapchain in wgpu 30: GL, the browser backend; ADR-10221). `null` otherwise. |
| `offered` | `{ present_modes, hdr }`: what the surface lists. |
| `display` | `{ hdr_mode, peak_nits, full_frame_nits, min_nits, sdr_white_nits, bits_per_color }`. Windows reports these through DXGI for DX12 and Vulkan alike; other platforms report `null` (unknown, not "SDR"). |

```json
{"jsonrpc": "2.0", "id": 1, "method": "render.swapchain"}
```

### The rules (ADR-525)

- **SDR** (the default) is the first sRGB format with the `Auto` color space, as before.
- **HDR on an SDR display.** DX12 lists its HDR color spaces whether or not Windows HDR is on, and
  the desktop compositor would tone-map an HDR swapchain back down to SDR. When the display reports
  `hdr_mode: false`, an HDR request is configured as SDR with `hdr_fallback: "display_sdr"`. While
  HDR is requested, the display is read again every 120 frames, so switching Windows HDR on or off
  while the game runs reconfigures the swapchain.
- **HDR pairs** are looked up in the surface's per-format color spaces, so a format the surface lists
  only with an HDR color space is still found.
- **VRR on DX12** presents with `Immediate`: sync interval 0 with tearing allowed, which is what
  variable refresh needs on a DXGI flip-model swapchain. Without tearing support it takes `Mailbox`.
  Vulkan, on Windows too, keeps `Mailbox` first.
- **Mailbox** (`PresentPolicy::Mailbox`, ADR-10907): no tearing and no wait for the display, at any
  refresh rate. `Mailbox` wherever the surface lists it, on every backend (on DX12 a flip-model
  swapchain presenting with sync interval 0 and no tearing flag), else `Fifo`; never `Immediate`. Pair
  it with a frame cap, or the GPU renders frames the display never shows. Check it with
  `render.swapchain`: `requested.present` is `mailbox` and `present_mode_effective` `Mailbox` (or `Fifo`
  where the surface has no mailbox).
- **Strict FIFO** (`PresentPolicy::Fifo`, ADR-14603): always `Fifo`, whatever the window's
  `present_mode` asks for and whatever else the surface offers. The plain vsync policy resolves to
  `FifoRelaxed` where the surface lists it, which tears a frame that misses the vertical blank; a game
  that must never tear (or that compares frame pacing across machines) asks for `Fifo`. Every surface
  supports `Fifo`. Check it with `render.swapchain`: `requested.present` is `fifo` and
  `present_mode_effective` `Fifo`; `settings.get` reports `vsync_note: "host_fifo_policy"` when the vsync
  setting is off. Frame generation is the one exception: while it runs, a FIFO window presents with
  `Mailbox` where the surface lists it (two presents per tick on FIFO would halve the rendered rate), which
  does not tear either; `present_mode_effective` reports `Mailbox` until generation stops.
- **Display luminance.** When the platform reports no display luminance (desktop), the display's
  peak and minimum nits from this report fill `DisplayLuminance`, and a calibration still at its
  platform default takes them (see [Display calibration](display-calibration.md)).

### HDR10 on Windows (ADR-10221)

- **DX12** configures HDR10 as `Rgb10a2Unorm` with `Bt2100Pq` (wgpu applies it with
  `IDXGISwapChain3::SetColorSpace1`); the pair is listed on every DX12 surface.
- **Vulkan** configures the same pair when the driver lists `VK_COLOR_SPACE_HDR10_ST2084_EXT` for
  `A2B10G10R10_UNORM_PACK32`; a driver that does not list it gives `hdr_fallback: "not_offered"`.
- **GL** (never opened by the engine) and the browser backend have no PQ color space in wgpu 30:
  `hdr_fallback: "hdr_unsupported_on_backend"`, checked before the display state.
- The display's HDR state comes from DXGI on both backends, so the same monitor reports the same
  `display` numbers under DX12 and Vulkan.

### PQ test plate

`regia_render::pq_plate` draws a known plate (a 16-step grey ramp from 0 to 10 000 cd/m² and eight
color patches, defined in absolute luminance) through the display stage's HDR10 encoder into an
`Rgb10a2Unorm` target, reads it back before scan-out and decodes each patch to cd/m²
(`PqPlateReport::table`). A plate passes when every channel of every texel is within one 10-bit code
value of the reference (Rec.709 to Rec.2020 by BT.2087, then the ST 2084 inverse EOTF, in `f64`). The
`hdr_pq_plate` example runs it on the swapchain texture of a real HDR10 window:

```text
cargo run -p regia_render --example hdr_pq_plate -- --backend dx12 [--frames 300] [--ignore-display]
cargo run -p regia_render --example hdr_pq_plate -- --backend vulkan
```

It prints the surface's (format, color space) pairs, the DXGI display report before and after
configure, the plan, the configured swapchain and the plate table. Exit code 0 is a passing plate, 1 a
failing plate or an error, 2 an SDR fallback (the code is printed). `--ignore-display` plans with an
unknown display state, so DX12 configures PQ with Windows HDR off (the compositor tone-maps it; the
read-back still measures the encoder). There is no agent method for the plate: run the example and read
its output; `render.swapchain` reports the same plan for a game window.

### Typical loop

1. `render.set_calibration {"hdr": true}` to request HDR10.
2. `render.swapchain`: check `hdr_active`. If it is `false`, `hdr_fallback` says why.
3. `seeing.screenshot` as usual: HDR frames are captured as their SDR rendition.

## `platform.paths`

No parameters. Read-only. Returns the app's host directories (`null` when not configured):

| Field | Meaning |
|---|---|
| `os` | `std::env::consts::OS` (`linux`, `windows`, `android`, `macos`). |
| `data_dir` | The data root from `REGIA_DATA_DIR` or `regia_platform::paths::set_data_dir`, `null` when neither is set (and always on Android). With a root, `user`, `cache` and `logs` are its `user`, `cache` and `logs` folders. |
| `user`, `cache`, `logs` | Host paths of `user://`, `cache://`, `logs://`. On Windows `user://` is `%APPDATA%\RegiaEngine\<exe>` and `cache://` is `%LOCALAPPDATA%\RegiaEngine\<exe>`. |
| `crash_reports` | Where panic text reports go (`logs://`, read them with `diagnostics.crash_reports`). |
| `feedback` | The feedback folder: feedback bundles, crash bundles and native-crash minidumps. On Windows, with the standard `user://`, it is the non-roaming `%LOCALAPPDATA%\RegiaEngine\<exe>\feedback`, so dumps never sync with a roaming profile. |
| `saved_games` | The Windows `Saved Games` folder; `null` elsewhere. |
| `pipeline_cache` | `{ dir, backend, state, skipped }`. `state` is `active`, `backend_unsupported` (DX12 and Metal: wgpu 30 has no pipeline cache there, and the GPU driver keeps its own shader cache), `driver_skipped` (Intel's Windows Vulkan driver, v0.2.15, ADR-3288: the first cold compile of the Desktop High pipelines with the engine cache attached crashed inside the driver on an N150 laptop; the driver's own disk cache keeps warm launches as fast; `REGIA_PIPELINE_CACHE=1` attaches the engine cache to re-test a new driver), `no_device`, `no_directory` or `disabled` (`REGIA_PIPELINE_CACHE=0`). `skipped` is the driver rule's reason in words, `null` otherwise. |

```json
{"jsonrpc": "2.0", "id": 2, "method": "platform.paths"}
```

## Wayland frame callbacks

A focused window does not ask for Wayland's frame callback on any present mode, so its frames overlap as on
X11 and Windows. On `Fifo` or `FifoRelaxed` the swapchain paces the loop; with vsync off (`Immediate`, `Mailbox`)
only the frame cap does, also on a compositor that throttles frame callbacks. Unfocused windows request callbacks
by default, including during the boot splash (`swapchain::wants_frame_callback`, ADR-1750 and ADR-8170).
After the application loses focus, the continuous runner services the game on a timer, even when the compositor
withholds every callback. A background presentation opportunity can refresh a Linux Vulkan Immediate or
Mailbox window if an image is ready. FIFO and FIFO-relaxed keep the last image while unfocused. A focused window under a blanked panel keeps rendering. See [focus-loss diagnostics](telemetry.md#diagnosing-focus-loss-stalls).

## Frame latency A/B (ADR-10922)

`REGIA_FRAME_LATENCY=1` (or `2`, `3`) sets the maximum frame latency every window swapchain of the process is
configured with: DXGI `SetMaximumFrameLatency` on DX12, the swapchain image count on Vulkan. Anything else, or unset,
keeps 2. It is read once per process and logged as a warning, and `render.swapchain` `frame_latency` shows what the
window took. It exists to measure one binary both ways (PresentMon's display latency, `play.hitch_report`), not as a
setting: the default does not change with it.

A test harness that measures a window it does not focus inserts
`regia_render::swapchain::FrameCallbackSettings { unfocused: false }` (ADR-10907): unfocused windows then skip the
callback as a focused one does. This setting controls compositor callbacks. The background update and
presentation deadlines still apply after an observed focus loss. `render.swapchain` reports the setting
as `unfocused_frame_callback`.
