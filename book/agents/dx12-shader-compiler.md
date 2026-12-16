# Direct3D 12 shader compiler (DXC pair)

Guide topic: `agent.guide {"topic": "dx12-shader-compiler"}`.

On Direct3D 12, wgpu compiles the engine's shaders with DXC (Shader Model 6) when the executable
links it (the `static-dxc` feature) or when `dxcompiler.dll` loads (it looks beside the executable
first, then `PATH`), and with FXC (`d3dcompiler_47.dll`, Shader Model 5.1) otherwise. FXC compiles
and renders the shipped forward shaders without overflowing its stack (ADR-5971, re-measured in
ADR-14544), but cold compilation is much slower than DXC (~94–150 s versus ~18–44 s on a desktop
RTX 3080 Ti). Every Windows package therefore ships the DXC pair, `dxcompiler.dll` and `dxil.dll`,
beside the executable by default, and FXC stays the fallback only when the pair is missing
(ADR-10121). Vulkan is still the first backend on Windows; the pair matters when the game runs on
Direct3D 12.

## Packaging

`regia package --platform windows` looks for the pair in this order:

1. `REGIA_DXC_DIR` (absolute): an unzipped DXC release from
   <https://github.com/microsoft/DirectXShaderCompiler/releases>, either the release root (the
   files are in its `bin\x64`) or any folder holding both files.
2. On a Windows host, the Windows SDK: `C:\Program Files (x86)\Windows Kits\10\Redist\D3D\x64`,
   then the `C:\Program Files` twin.

Found: both files are copied unchanged beside the exe, with the licence texts that came with them,
verbatim, as `DXC-<name>` (from a release: its `LICENSE-*` / `LICENCE-*` files; from the SDK: the
newest `Licenses\<version>\sdk_license.rtf` and `sdk_third_party_notices.rtf`). The staged
`THIRD_PARTY_NOTICES.md` gains a `Direct3D 12 shader compiler (bundled, ADR-10121)` section with one
row per file (bytes, BLAKE3, the licence files). `build_info.json` gets a `dx12` object:

```json
"dx12": {
  "compiler": "dxc",
  "source": "regia_dxc_dir",
  "files": [{ "name": "dxcompiler.dll", "bytes": 22274872, "blake3": "…" }, { "name": "dxil.dll", … }],
  "licenses": ["DXC-LICENCE-MIT.txt", "DXC-LICENSE-LLVM.txt", "DXC-LICENSE-MS.txt"],
  "note": "…"
}
```

`source` is `regia_dxc_dir` or `windows_sdk`. Not found: the package still builds, prints the warning
`dxc_pair_missing: …` with the exact fix (download the release, set `REGIA_DXC_DIR`), and records
`"compiler": "fxc"`, `"source": null`, empty `files` (a `static-dxc` exe still uses its linked DXC).
`REGIA_PACKAGE_DXC=0` packages without the pair on purpose, without the warning. A dedicated server
package has no renderer and no pair.

Errors (`dxc_package_invalid`, the package stops before the cook): `REGIA_DXC_DIR` is relative,
holds one file of the pair but not the other, a file is not an x64 PE image (an arm64 or x86 folder
was given), or no licence text is found beside the pair; `REGIA_PACKAGE_DXC` is neither `0` nor `1`.

Never commit the DLLs or their licence texts to a project repository; point `REGIA_DXC_DIR` at the
release on the build host.

## Doctor

`regia doctor --platform windows` has a `dxc` row in the `windows` section, with the same lookup:
`ok` names the folder and `regia_dxc_dir` or `windows_sdk`; `dxc_pair_missing` (warn) and
`dxc_pair_incomplete` (warn, one file only) carry the fix. See [Toolchain doctor](doctor.md).

## At run time

`render.get_capabilities` reports `dx12_compiler`:

| Value | Meaning |
|---|---|
| `"dxc"` | DX12 compiles with DXC: the exe links `static-dxc`, or the process loaded `dxcompiler.dll` (the bundled pair). |
| `"fxc"` | DX12 compiles with FXC: no DXC was found. Shaders compile at Shader Model 5.1, but cold compilation is much slower than DXC (ADR-14544). |
| `null` | The device is not on DX12 (Vulkan, Metal). |

`render.get_capabilities` also reports `notices`, the active startup entries from
`regia_render::RenderNotices` (ADR-14544). Each entry is `{ code, message, estimated_first_load_secs }`:

| `code` | When active | `estimated_first_load_secs` |
|---|---|---|
| `"dx12_fxc"` | DX12 using the FXC fallback (`dx12_compiler == "fxc"`). | `null` |
| `"dx12_cold_shader_cache"` | DX12 started without a warm DXIL disk cache (empty cache directory at start, cache disabled, or upstream `wgpu-hal`). | `30` (DXC) or `125` (FXC) |
| `"upstream_wgpu_hal"` | Native backend (`Vulkan`, `Dx12`, `Metal`) built against upstream `wgpu-hal` rather than the engine's vendored copy. | `null` |

```json
render.get_capabilities {}
→ {
  "backend": "Dx12",
  "dx12_compiler": "fxc",
  "notices": [
    {
      "code": "dx12_fxc",
      "message": "Direct3D 12 is using the Shader Model 5.1 FXC fallback...",
      "estimated_first_load_secs": null
    },
    {
      "code": "dx12_cold_shader_cache",
      "message": "First launch on Direct3D 12 with the FXC fallback is compiling shaders...",
      "estimated_first_load_secs": 125
    }
  ],
  ...
}
```

The log says the same once per device: `DX12 shader compiler: dxc (Shader Model 6)` (info) or
`DX12 shader compiler: fxc fallback (Shader Model 5.1): …` (warning). To prove a package runs DXC,
start it on DX12 (`REGIA_GPU_NAME` naming a DX12 adapter, see [GPU selection](gpu-selection.md)),
call `render.get_capabilities`, and check `backend` is `Dx12`, `dx12_compiler` is `"dxc"`, and
`notices` contains no `"dx12_fxc"` entry.

No new error code on the protocol: `render.get_capabilities` fails only as before (no render device).

## What DX12 costs against Vulkan (ADR-10866)

Measured on the Intel N150 laptop with `regia bench synthetic_atrium --preset desktop-low --size 1280x720`, one
binary, both backends interleaved:

- **Start-up.** Four forward-family pipelines (`lab blend`, the two `gpu driven forward (instanced)` sets,
  `lab transmit add (depth)`) take about 7 s each on DX12 and under 0.5 s on Vulkan with a warm driver cache. DXC
  turns the 352 KB forward HLSL into DXIL in about 3 s, and wgpu 30 keeps no DXIL between launches (its DX12
  pipeline cache is a no-op), so every launch pays it. `REGIA_PIPELINE_TIMING=1` prints each pipeline over 5 ms as
  `PIPELINE_TIMING <ms> ms "<label>" on <thread>` on stderr.
- **GPU frame.** The forward pass is 87.5 ms p50 on DX12 and 37.7 ms on Vulkan. The bindless level does not change
  it; the sun's soft-shadow filter costs 6.8 ms of it on DX12 and 1.7 ms on Vulkan (`REGIA_SUN_SHADOW_PCF_ONLY=1`).
  In `synthetic_cubes` (no point lights) the forward pass is 19.6 ms on DX12 and 11.2 ms on Vulkan, and the GPU cull
  compute pass 0.80 against 0.40 ms, while post-processing costs the same: most shader work runs 1.75-2x slower on
  this driver's DX12 path, more with many lights.

Vulkan stays the default on Windows; DX12 is the fallback when no Vulkan adapter is usable.

### Shader runtime checks A/B

`REGIA_SHADER_RUNTIME_CHECKS` creates the frame renderer's and the GPU-driven forward modules with fewer of wgpu's
runtime checks, to measure what they cost per backend:

| Value | Effect |
|---|---|
| unset (default) | Every check: naga adds bounds checks (on DX12 a `GetDimensions` and a clamp per runtime-sized buffer access) and a counter to every loop. |
| `bounds_off` | No added bounds checks; loop counters stay. |
| `loops_off` | No loop counters; bounds checks stay. |
| `off` | Neither. |

Measured on the N150 (forward pass p50, 900 frames, 3 interleaved runs each): every check on, DX12 87.35 ms and
Vulkan 37.71 ms; `bounds_off` 87.38 / 37.65; `loops_off` 83.15 / 34.42; `off` 83.11 / 34.62. Bounds checks cost
nothing measurable; the loop counters cost 3-4 ms on both backends. The checks are not why DX12 is slower.

**Measurement only.** A shader that indexes out of range is undefined behavior without the checks. The process logs a
warning once when the variable is set. `render.get_capabilities` reports the state as `shader_runtime_checks`
(`checked`, `bounds_off`, `loops_off` or `off`):

```sh
REGIA_SHADER_RUNTIME_CHECKS=off regia bench synthetic_atrium --preset desktop-low --size 1280x720 --json
regia agent call render.get_capabilities '{}'   # "shader_runtime_checks": "checked" by default
```

### Material anisotropy A/B

`REGIA_MATERIAL_ANISOTROPY` (`1`, `2`, `4`, `8` or `16`) sets the material sampler's anisotropy clamp for one process
(default 8; `1` is plain trilinear). It is read once, before the first frame, and logs a warning when set.
`render.get_capabilities` reports the clamp in use as `material_anisotropy`. Use it on textured scenes: the
`synthetic_atrium` bench scene has no textures, and 1, 4 and 8 measured the same there on both backends.

```sh
REGIA_MATERIAL_ANISOTROPY=1 regia bench <scene> --json
```


### On an NVIDIA card (ADR-10922)

The same measurement on an RTX 3080 Ti (driver 610.88, Core i7-8700K, 3 interleaved 900-frame runs per backend):

| Scene, preset, size | GPU frame p50 DX12 / Vulkan | Forward pass p50 | Warm start-up residual |
|---|---|---|---|
| `synthetic_atrium`, Desktop High, 2560x1440 | 11.02 / 10.00 ms | 4.16 / 3.81 ms | 33-40 s / 2.6 s |
| `synthetic_atrium`, Desktop Low, 1280x720 | 1.43 / 1.37 ms | 0.90 / 0.80 ms | 15 s / 2.0-2.4 s |
| `synthetic_cubes`, Desktop High, 2560x1440 | 7.99 / 8.05 ms | 2.04 / 2.11 ms | 32-37 s / 2.3-3.1 s |

On this card DX12 costs 0-10 % more GPU time, so the N150's 2x is the Intel DX12 driver's. The start-up cost is not:
the four forward-family pipelines still take 4.7-5.6 s each through DXC on a desktop CPU. With
`REGIA_SHADER_RUNTIME_CHECKS=off` the 1440p forward pass is slower here (4.92 / 4.05 ms), so the checks stay on.

### Start-up in a game (ADR-10922)

Boot-to-idle (`render.pipeline_warm` `idle`) of `showcase` on the same desktop: about 54 s on DX12 against 4.1-4.7 s
on Vulkan, warm. With `REGIA_PIPELINE_TIMING=1` most of the DX12 time is the terrain's colour pipelines, 3.8-5.0 s of
DXC each. `TerrainGpu::warm_shared` builds its independent sets side by side, so they share the cores instead of
queueing on one thread. Read your own boot the same way:

```sh
REGIA_PIPELINE_TIMING=1 <game> 2> boot.log      # PIPELINE_TIMING <ms> ms "<label>" on <thread>
regia agent call render.pipeline_warm '{}'       # "idle": true once the boot warm is done
```

### The shader cache on disk (ADR-10973)

DX12 has no pipeline cache in wgpu 30, so before ADR-10973 every launch compiled every pipeline's HLSL with DXC again.
The engine now keeps the compiler's output on disk under `<pipeline cache dir>/dxil` (the patched wgpu-hal in
`vendor/wgpu-hal`). A file is reused only when its whole key matches: the adapter and its driver version, the
compiler build (DXC's version and commit; for FXC, a digest of the loaded `d3dcompiler_47.dll`), the flags the
compiler really gets, target, entry point and the full HLSL text (ADR-11044). When the driver version or the
compiler build cannot be read, nothing is read from or written to the disk: every pipeline compiles. The directory
keeps at most 64 MiB; a write past that removes the least recently used files (a hit counts as a use). Check it
from an agent:

```sh
regia agent call render.get_capabilities '{}'   # "dx12_shader_cache": { "dir", "hits", "misses", "writes", "evicted", "limit_bytes" }
REGIA_DXIL_CACHE=0 <game>                        # off, for an A/B: every pipeline compiles
```

The first launch after a shader change compiles (misses) and writes; the next one reads it (hits). The counts are
also in the exit log: `DX12 shader cache: <hits> read from disk, <misses> compiled, <writes> written`.

The disk cache lives in the engine's vendored wgpu-hal. A game whose root `Cargo.toml` lacks the engine's
`[patch.crates-io]` table does not build on a native target (`engine_patch_table_missing`, ADR-14772) unless it
turns on the `upstream-wgpu-hal` feature; such a build has no disk cache (`dx12_shader_cache` is null). Ask the
running game which copies it has:

```sh
regia agent call render.get_capabilities '{}'   # "wgpu_hal": "vendored", "naga": "vendored" (or "upstream")
```

The fix is the table: `regia upgrade-project --write` (book/agents/distribution-upgrade.md).
