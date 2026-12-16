# Packaging with your own scripts

A game that builds and packages with its own scripts (a CI workflow, a shell or PowerShell script, an
installer tool) still needs two things `regia package` does for it: the build variables it sets for
the game's `cargo build`, and the runtime files it copies next to the executable. Two commands print
and stage exactly those, so a script can keep its own layout and still ship what `regia package`
ships. Neither command changes how `regia package` itself packages.

| Command | What it gives a script |
|---|---|
| `regia build-env` | The variables `regia package` sets for the game's cargo build, and with `--with-config` its `--config` values |
| `regia runtime-files` | The DLLs, shared libraries and licence files `regia package` copies into the package |
| `regia::build_info!()` | The game crate's own version in crash reports, with or without the two commands |

## `regia build-env`

```text
regia build-env [--project DIR] [--profile shipping|release|dev] [--target TRIPLE]
                [--format kv|sh|ps1|github|json|args] [--with-config] [--json]
```

It prints the pairs `regia package` puts in the environment of the game's cargo build. The values come
from the same function the package build calls, so the two cannot drift apart.

| Variable | When | What it prevents |
|---|---|---|
| `REGIA_GIT_HASH` | `shipping`, `release` | Crash reports and the About box saying `git: unknown`: a crate cannot read its own commit without it. A set `REGIA_GIT_HASH` in the calling environment wins over `git rev-parse` |
| `REGIA_BUILD_VERSION` | `shipping`, `release` | The engine's version standing in for the game's in crash reports and telemetry: the value is `[project] version` from `Regia.toml` |
| `REGIA_BUILD_PROFILE` | `shipping`, `release` | A shipping build reporting itself as `dev` or the wrong profile |
| `MACOSX_DEPLOYMENT_TARGET=13.0` | a `*-apple-darwin` target | A binary that refuses to start on macOS 13 because the linker took the build Mac's own version |
| `IPHONEOS_DEPLOYMENT_TARGET=16.0` | an `*-apple-ios*` target | The same for iOS 16 |

`--profile` is a profile of the project's `Regia.toml` (`shipping` and `dev` always exist). `release`
is for a script that runs `cargo build --release`: the shipping variables labelled `release`, without
the engine's shipping profile values. `dev` prints only the deployment target lines.

`--with-config` adds the `--config` values of the shipping build:

- **The path remap**, `target.<triple>.rustflags=[...]`: `--remap-path-prefix` flags that keep your home
  folder, the cargo registry and the build folder out of the binary's panic messages and debug info,
  plus `-Wl,-rpath,$ORIGIN` on Linux so the executable finds `libsteam_api.so` and other libraries
  beside it. The variable formats print it as `CARGO_TARGET_<TRIPLE>_RUSTFLAGS`. A `RUSTFLAGS`
  variable in the environment overrides that variable entirely (cargo reads one or the other), so
  unset `RUSTFLAGS` in the build step.
- **The engine's shipping profile** (`profile.shipping.*`), only when the workspace `Cargo.toml` has no
  `[profile.shipping]` table. Cargo cannot define a profile from the environment, so the variable
  formats print the table on stderr for you to add to `Cargo.toml`; `--format args` prints it as
  `--config` arguments.

| Format | Output |
|---|---|
| `kv` (default) | `NAME=value` lines |
| `sh` | `export NAME='value'` lines for `eval "$(...)"` |
| `ps1` | `$env:NAME = 'value'` lines for `Invoke-Expression` |
| `github` | Lines to append to `$GITHUB_ENV` (a value with a newline uses the `NAME<<EOF` form) |
| `args` | The `--config` arguments only, one per line, for `cargo build` |
| `json` | One JSON object (the same as `--json`) |

### sh

```sh
eval "$(regia build-env --profile shipping --target x86_64-unknown-linux-gnu --format sh --with-config)"
unset RUSTFLAGS
cargo build --profile shipping --target x86_64-unknown-linux-gnu -p my_game
mkdir -p dist/linux
cp target/x86_64-unknown-linux-gnu/shipping/my_game dist/linux/
regia runtime-files --platform linux --out dist/linux
```

1. `eval "$(regia build-env ...)"`: the build identity (no `git: unknown` in crash reports, the game's
   version instead of the engine's) and the path remap (no home folder in the binary, `$ORIGIN` rpath).
2. `unset RUSTFLAGS`: keeps a CI-wide `RUSTFLAGS` from silently replacing the remap.
3. `cargo build --profile shipping`: the profile the variables were printed for. Add the
   `[profile.shipping]` table the stderr note prints, or the build fails with an unknown profile.
4. `regia runtime-files`: the Steam library when `regia_steam/steamworks` is on, so the package starts on
   a machine without the Steam SDK.

### PowerShell

```powershell
regia build-env --profile shipping --target x86_64-pc-windows-msvc --format ps1 --with-config | Out-String | Invoke-Expression
Remove-Item Env:RUSTFLAGS -ErrorAction SilentlyContinue
cargo build --profile shipping --target x86_64-pc-windows-msvc -p my_game
New-Item -ItemType Directory -Force dist\windows | Out-Null
Copy-Item target\x86_64-pc-windows-msvc\shipping\my_game.exe dist\windows\
$env:REGIA_DXC_DIR = 'C:\sdk\dxc'   # the unzipped DirectX Shader Compiler release
regia runtime-files --platform windows --out dist\windows
```

1. `regia build-env ... | Invoke-Expression`: the build identity and the path remap, as in the sh script.
2. `Remove-Item Env:RUSTFLAGS`: the same guard as `unset RUSTFLAGS`.
3. `$env:REGIA_DXC_DIR`: where `regia runtime-files` finds `dxcompiler.dll` and `dxil.dll`. Without the
   pair Direct3D 12 falls back to FXC, which cannot compile every engine shader.
4. `regia runtime-files --platform windows`: the DXC pair and its licence files (`DXC-*`), the Steam
   library, and the DLSS and XeSS runtimes when the game turns those features on.

In GitHub Actions, `regia build-env --format github --with-config >> "$GITHUB_ENV"` sets the variables
for every later step.

## `regia runtime-files`

```text
regia runtime-files --platform windows|linux|macos --out DIR [--project DIR] [--json]
```

It copies into `DIR` the files `regia package` would copy for that platform, from your own SDK folders,
with the same checks. It reads the game's `Cargo.toml` (or `launcher/Cargo.toml`) to see which features
are on, and writes nothing a `regia package` output would not hold.

| Files | When | From |
|---|---|---|
| `dxcompiler.dll`, `dxil.dll`, `DXC-*` licence files, a `THIRD_PARTY_NOTICES.md` section | `--platform windows`, unless `REGIA_PACKAGE_DXC=0` or the game turns on `static-dxc` | `REGIA_DXC_DIR` (a Windows host also searches the installed Windows SDK) |
| `steam_api64.dll` or `libsteam_api.so` | `regia_steam/steamworks` is on (Windows or Linux) | `STEAM_SDK_LOCATION` |
| The DLSS runtime and its notices | the game turns on `dlss` and `REGIA_PACKAGE_DLSS=1` | `DLSS_SDK`, `REGIA_DLSS_NOTICES` ([Vendor SDKs in packages](../agents/vendor-sdk-packaging.md)) |
| The XeSS runtime and its licence | the game turns on `xess` and `REGIA_PACKAGE_XESS=1` | `XESS_SDK` |

Every input is checked before the first copy, so a missing SDK leaves `DIR` untouched. Where
`regia package` warns and builds a package without the DXC pair, `regia runtime-files` fails: a script
that asked for the runtime files wants all of them. The error carries the same fix text the package
prints. Nothing from these SDKs is in the engine repository; the command copies them from your folders.

## `regia::build_info!()`

```rust,wrap
# use regia_app::prelude::App;
# let mut app = App::new();
app.insert_resource(regia::build_info!());
```

Insert it in your game's plugin (or in `regia::run_with`'s configure closure). The macro expands in your
crate, so it reads your crate's `CARGO_PKG_VERSION`, and the `REGIA_BUILD_VERSION`, `REGIA_GIT_HASH` and
`REGIA_BUILD_PROFILE` your crate was built with. `DefaultPlugins` hands it to the crash reporter, which
uses it only for a field the engine's own build left unset. A game built with plain `cargo build` then
reports its own version, not the engine's.

The commit hash still needs `regia build-env`, `regia package` or a `cargo:rustc-env=REGIA_GIT_HASH=...`
line in your build script: without one of them the report says `git: unknown`.

## Error codes

Both commands take `--json` and then print one JSON object: `{"ok": true, ...}` on success, or
`{"ok": false, "error": {"code", "message"}}` with a non-zero exit code.

| Code | Meaning |
|---|---|
| `build_env_project_missing` | `--project` does not exist |
| `build_env_manifest_invalid` | `Regia.toml` is missing or does not parse |
| `build_env_profile_unknown` | `--profile` is not `release` or a profile of `Regia.toml` |
| `build_env_config_not_env` | `--with-config` with a variable format, and a remapped path has whitespace: use `--format args` or `--json` |
| `build_env_failed` | Any other failure (for example cargo could not locate the workspace) |
| `runtime_files_project_missing` | `--project` does not exist |
| `runtime_files_manifest_invalid` | The game's `Cargo.toml` does not parse |
| `runtime_files_out_invalid` | `--out` cannot be created |
| `dxc_pair_missing` | No `dxcompiler.dll` and `dxil.dll` pair was found; the message ends with the fix `regia package` prints |
| `dxc_package_invalid` | `REGIA_PACKAGE_DXC` is not `0` or `1`, `REGIA_DXC_DIR` is relative or holds only one of the two DLLs, a DLL is not x64, or no licence file sits beside the pair |
| `dlss_package_invalid`, `xess_package_invalid` | The vendor opt-in is set and the SDK path or its files are wrong |
| `vendor_sdk_licence_missing` | A vendor SDK folder has no licence or notices file |
| `steam_sdk_missing` | `regia_steam/steamworks` is on and `STEAM_SDK_LOCATION` is unset |
| `runtime_files_failed` | Any other failure (a copy failed) |

Agents: [Build variables and runtime files (agents)](../agents/build-env-runtime-files.md).
