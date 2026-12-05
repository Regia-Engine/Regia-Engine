# Terrain virtual texture tiers

The [terrain virtual texture](terrain-vt.md) turns on by itself only where it was measured: Desktop
Low, on Linux, on a discrete card with 6 GB or more, from any vendor (AMD since v0.8). The
quality detector's terrain policy lets a game opt into more: Desktop High and Windows. Every opt-in
is off by default, so the shipped presets render exactly as before.

## Methods

- `quality.get_terrain_vt_policy` reads the policy and what it decides:
  - `policy`: `{ high, windows, unmeasured_vendors }`, all `false` by default.
  - `excluded_vendors`: PCI vendors without a measurement. Empty (`[]`) since v0.8; it was
    `["0x1002"]` (AMD) before.
  - `min_vram_mb.low` (6144) and `min_vram_mb.high` (11776): the card memory each tier needs.
  - `high_budget_bytes`: the most GPU memory the texture may take on Desktop High (768 MiB).
  - `os`, `render_tier`, `lever` (the profile's `terrain_budget.virtual_texture`).
  - `late_depth`: the profile's `terrain_budget.vt_late_depth`. The detector sets it with the
    lever only under `windows`, so a DX12 device takes the late-depth path only when asked.
  - `decides`: what the policy decides for the running GPU and tier (`null` before the render
    device exists).
- `quality.set_terrain_vt_policy { high?, windows?, unmeasured_vendors? }` changes the given
  opt-ins and keeps the others. It stores the policy for every later preset change and re-decides
  the lever on the running tier at once (`lever` in the result; `null` when there is no render
  device yet). A lever the host set against the old policy (on or off) keeps the host's value.
  The policy is not saved with the settings: a game sets it at startup.
- `terrain.vt` also reports `depth_test`:
  - `early`: forced early depth tests (Vulkan). Any settings run.
  - `late`: no forced early depth tests (DX12, Metal). Only settings with
    `late_depth_fallback: true` run. The render profile's lever runs them only with
    `terrain_budget.vt_late_depth` (set under `windows`); without it the terrain shades in full,
    as before.
  - `unsupported`: too few bind groups or buffer slots.
- `terrain.set_vt` accepts `late_depth_fallback` in `settings`.

## What each opt-in does

| Opt-in | Effect | Measured? |
|---|---|---|
| `high` | Desktop High also gets the texture, on discrete cards with at least 11.5 GB (a 12 GB card qualifies, a 10 GB one does not). Medium and Ultra never do. | Memory: yes (lavapipe, see below). Frame time: not yet. |
| `windows` | Windows builds qualify like Linux ones. Vulkan runs as on Linux. DX12 runs the late-depth path and reads the card's memory from DXGI. | Quality on an RTX 3080 Ti: Vulkan as on Linux; DX12 0.7 to 1.4 dB lower (ADR-10227). Frame time: not yet. |
| `unmeasured_vendors` | Vendors in `excluded_vendors` qualify. The list is empty since v0.8, so this opt-in changes nothing today. | Not needed: AMD is measured (see below). |

## AMD cards (since v0.8)

Until v0.8, AMD cards were left out of the default. That was a missing measurement, not a known
fault: the RX 7900 could not be run on the day the default shipped. Two runs lifted it
(ADR-10960):

- RADV on the Steam Deck (Van Gogh): every `terrain_vt` test passes, and its quality table matches
  lavapipe and an RTX 5090 within 0.15 dB (ADR-10227).
- RADV on an RX 7900 XTX (Mesa 26.3.1): the quality table equals the Deck's row within 0.01 dB in
  all six cells. With the cache, the terrain's forward time at 4x and 1080p is 1.476 ms, against
  1.582 ms without it (median of 8 runs; single runs vary by about 0.4 ms). The `terrain_vt`,
  `terrain_vt_tiers` and `terrain_vt_crater` tests pass under the Khronos validation layer.

So an AMD discrete card with 6 GB or more now gets the texture on Desktop Low under Linux, like
any other vendor. A review of the texture's code found nothing AMD-specific:

- derivatives are taken in uniform control flow;
- atlas reads use explicit LODs;
- the feedback atomics are safe in helper lanes;
- no subgroup size is assumed;
- every format and limit used is far below what RADV offers.

On lavapipe with the Khronos validation layer the texture's tests report no validation message
of their own. Run the same check on a new vendor's card before removing it from
`excluded_vendors`:

```text
VK_INSTANCE_LAYERS=VK_LAYER_KHRONOS_validation \
VK_KHRONOS_VALIDATION_DEBUG_ACTION=VK_DBG_LAYER_ACTION_LOG_MSG \
VK_KHRONOS_VALIDATION_LOG_FILENAME=/tmp/vt-validation.log \
cargo test -p regia_terrain --test terrain_vt --test terrain_vt_tiers -- --test-threads=1
grep -c "Validation Error" /tmp/vt-validation.log
```

All tests should pass. On the RX 7900 XTX the log holds one finding,
`SYNC-HAZARD-WRITE-AFTER-WRITE` (10 times): a known renderer-wide finding on the forward pass's
blended draws. It is not specific to the texture or to AMD.

## Quality against the per-pixel surface

The whole-surface cache stands in for the per-pixel terrain surface past 24 m. The test
`terrain_vt` measures how close it stays, as PSNR over the pixels it serves (ADR-10227):

| Anisotropy | Mid view | Wide view |
|---|---|---|
| 0 (isotropic) | 44.5 dB | 41.8 dB |
| 4 (Desktop Low, Deck) | 42.8 dB | 38.4 dB |
| 8 (Desktop High) | 42.0 dB | 37.5 dB |

- Lavapipe, an RTX 5090, RADV and Windows Vulkan (RTX 3080 Ti) give the same numbers within 0.1 dB.
  DX12 (late depth) measures 0.7 to 1.4 dB lower on the same card.
- Under anisotropic filtering, the cache reads one pair of LODs at the footprint's long axis.
  Before ADR-10227 it took two lookups, each one LOD finer. That measured 37.1 dB (mid) and
  35.5 dB (wide) at 4x.
- `the_cache_keeps_parity_under_anisotropic_filtering` keeps both views at 4x above 38 dB.
- One lookup is also cheaper. At 4x and 1080p, the terrain's forward time with the cache is
  0.68 ms on an RTX 5090 (0.91 ms without it). On the Steam Deck it is 32.5 ms (37.5 ms without
  it). The test `vt_forward_cost_on_this_adapter` measures it.

To print the whole table on a device (PSNR, SSIM and the device's run-to-run floor):

```text
cargo test -p regia_terrain --test terrain_vt -- --ignored --exact quality_parity_table --nocapture
```

Each row starts with `VT-PARITY`. On Windows, `REGIA_GPU_INDEX` selects the DX12 adapter. DX12
runs the late-depth path.

## The late-depth path (DX12, Metal)

The texture's colour pass writes page requests from the fragment shader. With forced early depth
tests, only visible fragments run it. Without them, the depth test happens after the shader:

- **The frame is the same.** The test `terrain_vt_tiers` checks this against the uncached frame
  and the early-depth frame.
- **Hidden fragments still run the shader and request pages.** More pages become resident, and
  the hit rate also counts hidden fragments.
- **The cost is higher.** It has not been measured on a DX12 or Metal driver.

## Budget on Desktop High

High uses the same settings as Low. The atlas is 671 MB, plus a few MB of page tables and
buffers. `terrain_vt_tiers` draws Desktop High frames with the lever on and reads every
`terrain vt` allocation from the allocator report. The test checks two things:

- the total holds the atlas and stays within `high_budget_bytes`;
- no frame bakes more pages than `bakes_per_frame` and `rebakes_per_frame` allow.

## Errors

`quality.set_terrain_vt_policy` answers `F0002` (bad params) when:

- the params are not an object with at least one field;
- a field is not a boolean;
- a field is unknown (known: `high`, `windows`, `unmeasured_vendors`).

A refused call changes nothing.

## Example calls

Example calls (`regia agent call <method> '<params json>'`):

```text
quality.get_terrain_vt_policy {}
quality.set_terrain_vt_policy {"high": true}
terrain.vt {}
terrain.set_vt {"enabled": true, "settings": {"late_depth_fallback": true}}
```
