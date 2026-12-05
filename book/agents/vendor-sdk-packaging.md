# Vendor SDKs in packages

`regia package` can ship the DLSS and XeSS runtimes inside a desktop package (ADR-10122, building on ADR-4758
and ADR-7820). Nothing from a vendor SDK is ever in the repository or in a default package: each vendor is an
explicit opt-in that names an SDK directory outside the repository.

## Opting in

| Vendor | Opt-in | SDK directory | Packages |
|---|---|---|---|
| DLSS Super Resolution | `REGIA_PACKAGE_DLSS=1`, `DLSS_SDK=<abs SDK root>`, `REGIA_DLSS_NOTICES=<abs complete runtime notices>` | `lib/Windows_x86_64/rel/nvngx_dlss.dll`, `lib/Linux_x86_64/rel/libnvidia-ngx-dlss.so.<version>`, `LICENSE.txt` | Windows and Linux x86_64 clients |
| XeSS Super Resolution | `REGIA_PACKAGE_XESS=1`, `XESS_SDK=<abs SDK root>` | `bin/libxess.dll`, `LICENSE.txt`, `third-party-programs.txt` | Windows clients |

```text
REGIA_PACKAGE_DLSS=1 DLSS_SDK=C:/sdks/dlss REGIA_DLSS_NOTICES=C:/sdks/dlss-runtime-notices.txt \
REGIA_PACKAGE_XESS=1 XESS_SDK=C:/sdks/xess \
regia package --platform windows --profile shipping --project <game>
```

Both opt-ins are checked before the cook and the build. The same variables (`DLSS_SDK`, `XESS_SDK`) are what the
vendor bindings' build scripts read, so one environment builds and packages.

## What a package with a vendor SDK contains

- **The runtime beside the executable**, bytes unchanged (the vendor's signature stays valid). Only the Super
  Resolution library is taken; frame generation, ray reconstruction, low latency, DX11 and `dev` libraries are never
  staged. On Linux an AppImage keeps it beside the binary in `usr/bin`.
- **The SDK's own licence files beside it**: `NVIDIA-DLSS-LICENSE.txt` and `NVIDIA-DLSS-THIRD-PARTY-NOTICES.txt`;
  `INTEL-XESS-LICENSE.txt` and `INTEL-XESS-THIRD-PARTY-PROGRAMS.txt`.
- **A section per vendor at the end of `THIRD_PARTY_NOTICES.md`**: the runtime's file name, version, size and BLAKE3
  hash, then each licence file verbatim in a text block.
- **`vendor_sdks` in `build_info.json`**, one row per runtime:

```json
"vendor_sdks": [
  { "vendor": "dlss", "file": "nvngx_dlss.dll", "version": "310.9.16", "bytes": 12345678,
    "blake3": "<64 hex digits>", "licence_files": ["NVIDIA-DLSS-LICENSE.txt", "NVIDIA-DLSS-THIRD-PARTY-NOTICES.txt"] }
]
```

`version` is the numeric suffix of a versioned Linux library, else the file version of a Windows DLL's version
resource, else `unknown`. A package without a vendor runtime has no `vendor_sdks` key.

- **A game linked with the bindings.** When the game's package (the project's `Cargo.toml` or `launcher/Cargo.toml`)
  depends on `regia` directly, the build adds `--features regia/dlss` / `regia/xess` after the profile's own features.
  Otherwise the command warns, and the game must enable the bindings through its own features: a game without them
  reports `sdk_not_bundled` even with the runtime beside it.

The command prints one reminder per package that ships a vendor runtime: redistribution was approved by the owner
(O-08), and any pre-commercial-release notification a vendor's licence asks for is an maintainer step at release time.
The command sends nothing.

## Checking a package

Start the packaged game with `REGIA_DLSS_PATH` and `REGIA_XESS_PATH` unset and call `render.get_upscalers`. The
vendor row's `runtime.found` is the staged file and `runtime.beside_exe` is `true`; `unavailable_code` is not
`sdk_not_bundled` (see [Upscalers](upscalers.md)). The runtime always looks beside the executable before the
variable's directory, and never in the working directory (`RuntimeLibrary::locate_beside`).

## Errors

| Code | Meaning |
|---|---|
| `vendor_sdk_licence_missing` | The SDK directory has no licence file, or an empty one (`LICENSE.txt`; for XeSS also `third-party-programs.txt`). The package ships the SDK's licence text verbatim and refuses an SDK without it |
| `dlss_package_invalid` | DLSS opt-in problems other than the licence: a value other than `0`/`1`, a server or Android package, a relative or missing path, a missing or empty release runtime or notice file, a runtime outside `rel`, or staging IO |
| `xess_package_invalid` | XeSS opt-in problems other than the licence: a value other than `0`/`1`, a non-Windows or server package, a relative path, a missing or empty runtime, a `libxess.dll` that resolves to another library, or staging IO |
