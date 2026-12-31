# Toolchain doctor (agents)

`regia doctor` checks the toolchains a platform needs and prints a fix for each problem. `--json` prints the same
checks as one JSON document, for an agent that sets up a machine or explains a failed build (ADR-1379).

```console
$ regia doctor                       # the host, Rust, this host's desktop, Android (warnings only), the GPU probe
$ regia doctor --platform windows    # cross-build tools on Linux; the Vulkan loader on Windows
$ regia doctor --platform deck --json
$ regia doctor --platform ios --project .   # on the Mac: Xcode, Simulator, rustup targets, signing, devices
$ regia doctor --platform all --json
$ regia doctor --platform gpu --json --redact   # what the machine is, safe to quote
$ regia doctor --platform project --project . --json   # a game project's root settings alone
```

The `host` section runs on every platform, `gpu` included (spec 125 § 6.2, ADR-10134). It says what the machine is
in one command: OS, CPU, RAM, one row per GPU adapter, the graphics APIs and the display. The top-level `recommended`
object names the adapter the editor and games will use and the quality tier a game picks on it at first launch,
computed by the same code the game runs (`regia_render::quality::detect` with the built-in GPU tier table).

`--platform` takes `linux`, `windows`, `android`, `macos`, `ios`, `deck`, `gpu`, `project` or `all`. Any other value is an error
that lists these. The exit code is `0` when every check ran and none failed (warnings do not count), `1` when a check
fails, `3` when none failed but a check could not run, and `2` when the arguments are wrong (an unknown `--platform`;
clap's own usage errors also exit 2), so `regia doctor && regia package ...` stops on all but the first. Tool checks run in `--project` (default `.`), so a `rust-toolchain.toml` there picks the
toolchain whose version and targets are reported. When `--project` holds a `Regia.toml`, a run without
`--platform` (or with `all`) adds the [`project` section](#the-project-section); `--platform project` runs it
alone, with `host`.

## The JSON document (schema 1)

```json
{
  "schema": 1,
  "kind": "regia_doctor",
  "host": "linux",
  "ok": false,
  "sections": ["host", "rust", "windows", "gpu"],
  "failed": ["cargo_xwin_missing"],
  "incomplete": [],
  "warnings": 1,
  "checks": [
    {"section": "host", "name": "gpu", "status": "ok", "code": "ok",
     "detail": "#0 NVIDIA GeForce RTX 4070 (vendor 0x10de, device 0x2786), 12 GB VRAM, Vulkan, discrete, driver ...; the editor and games use this one",
     "fix": null},
    {"section": "rust", "name": "rustc", "status": "ok", "code": "ok", "detail": "rustc 1.99.0 (...)", "fix": null},
    {"section": "windows", "name": "cargo-xwin", "status": "fail", "code": "cargo_xwin_missing",
     "detail": "not found; ...", "fix": "cargo install cargo-xwin --locked"}
  ],
  "recommended": {
    "adapter": "NVIDIA GeForce RTX 4070 (Vulkan)",
    "vendor_id": 4318,
    "device_id": 10118,
    "quality_tier": "High",
    "install_tier": "high",
    "rule": "nvidia_rtx_5070_4070",
    "evidence": "by_class",
    "reason": "NVIDIA GeForce RTX 4070, 12 GB → High (nvidia_rtx_5070_4070, by_class)",
    "build_jobs": 12,
    "cold_build_minutes": [25, 45]
  }
}
```

The document is still schema 1: `host` (in `sections` and as each host check's `section`), `recommended`,
`incomplete` and a check's `required` are additive, and no key changed its name or type. The top-level `"host"` key is still the OS name.

`status` is `ok`, `warn`, `fail`, `incomplete` or `info`. Every `warn`, `fail` and `incomplete` has a `fix`. `info` is
never a problem (the GPU ray-tracing probe's results).

`incomplete` means the check could not run: the tool it asks is missing or did not answer, the file cannot be read, or
this host cannot do the check (iOS signing on Linux). What the check would have found is not known, so it is never
shown as a pass (ADR-16774). The text report tags it `????`. The top-level `incomplete` array lists the codes of all
incomplete checks. `ok` is true only when no check failed and every required check ran.

An incomplete check with `"required": false` does not change `ok` or the exit code: `vulkaninfo_missing` (building and
running need no `vulkaninfo`) and the Android rows of a run that did not ask for Android. The key is left out
everywhere else.

## The `host` section

| Check `name` | Detail | Codes |
|---|---|---|
| `os` | OS version (distribution and kernel, Windows edition and build, FreeBSD userland and kernel release, macOS version), architecture, OS id | `ok`, `os_unsupported`, `os_arch_unsupported`, `os_too_old`, `os_version_unknown` |
| `cpu` | model, physical cores (when the OS says), logical threads | `ok`, `cpu_few_threads` |
| `memory` | total RAM, and available RAM where the OS reports it (Linux) | `ok`, `ram_low`, `ram_too_low`, `ram_unreadable` |
| `gpu` (one row per adapter, `#index` first) | name, PCI vendor and device id, VRAM, backend, class (`discrete`, `integrated`, `virtual`, `other`, `software`), driver; the row of the adapter `recommended` names ends with "the editor and games use this one" | `ok`, `gpu_software_only`, `gpu_discrete_unused`, `gpu_none` (one row, no adapter) |
| `graphics_api` | the backends the adapters were created with (`Vulkan`, `Dx12`, `Metal`) | `ok`, `vulkan_missing`, `dx12_missing` |
| `display` | Linux and FreeBSD: `Wayland (<WAYLAND_DISPLAY>)` or `X11 (<DISPLAY>)`; Windows and macOS: always present | `ok`, `display_none` |

## `recommended`

`null` when the machine has no adapter. Otherwise:

| Key | Meaning |
|---|---|
| `adapter` | `<name> (<backend>)` of the adapter a device created now would take: the `REGIA_GPU_*` request, else Regia's default pick, else the high-performance request. When that cannot be asked (no answer), the best adapter: discrete, then integrated, then virtual and unclassified, software last; on equal class the most VRAM; then the first listed (Vulkan before DX12). |
| `vendor_id`, `device_id` | The adapter's PCI ids as numbers, for comparing with the running editor's adapter. |
| `quality_tier` | `regia_render::quality::detect(adapter, GpuTierTable::builtin())`: the tier a game picks on its first launch, by `QualityTier` name (`VeryLow`, `Low`, `Medium`, `High`, `Ultra`; `Deck` on a Steam Deck). The first-launch confirmation probe may still step it down once on the real scene. |
| `install_tier` | The smallest built-in install tier whose `preset_max` allows `quality_tier`: VeryLow and Low → `minimal`, Medium → `low`, High → `high`, Ultra → `ultra` (Deck → `low`). |
| `rule`, `evidence` | The GPU table row that matched (or `fallback`) and its evidence kind (`measured`, `by_class`, `guess`, `fallback`). |
| `reason` | The detector's one line, as the game logs it. |
| `build_jobs` | Logical threads, capped so each job has 2 GiB of available RAM (total RAM where available RAM is not reported). At least 1. |
| `cold_build_minutes` | `[low, high]` from a fixed table keyed by `build_jobs` (below). An estimate printed for planning, never measured by the doctor. |

| `build_jobs` | `cold_build_minutes` |
|---|---|
| 32+ | `[12, 25]` |
| 24-31 | `[15, 30]` |
| 16-23 | `[20, 40]` |
| 12-15 | `[25, 45]` |
| 8-11 | `[35, 70]` |
| 6-7 | `[50, 90]` |
| 4-5 | `[70, 140]` |
| 1-3 | `[150, 300]` |

The text report prints the same object as a `[Recommended]` block, after the summary line.

## `--redact`

`--redact` rewrites every `detail` and `fix`, and `recommended.adapter` and `recommended.reason`, in the text and the
JSON report: the home directory (`HOME`, or `USERPROFILE` on Windows) becomes `~`, the user name (`USER` or
`USERNAME`) becomes `<user>` where it stands alone (not inside a longer word; both matches ignore letter case, so a distribution or host named after the user is caught), and anything shaped like a UUID (adapter
UUIDs) becomes `<uuid>`. Quote doctor output only with `--redact`. It does not apply to `--verify-paks`.

## Codes

Codes are lowercase ASCII, digits and `_`, and stable: a script may match on them.

| Section | Code | Status | Meaning |
|---|---|---|---|
| any | `ok` | ok / info | Found and usable, or a fact. |
| host | `os_unsupported` | fail | Not Linux or Windows on x86_64 or aarch64, not FreeBSD on x86_64, and not macOS on Apple Silicon. |
| host | `os_arch_unsupported` | fail | FreeBSD on aarch64 (ADR-15360), or macOS on x86_64 (an Intel Mac, or an x86_64 build under Rosetta): macOS ships for Apple Silicon only, `aarch64-apple-darwin` (ADR-8821). Replaces `os_testing_only`. |
| host | `os_too_old` | fail | FreeBSD older than 14, by the lower of its userland and kernel releases (ADR-15360), or macOS older than 13 Ventura on Apple Silicon: packages target macOS 13.0 (ADR-8821 item 2). An unknown FreeBSD version is not flagged. Replaces `os_testing_only`. |
| host | `os_version_unknown` | incomplete | `sw_vers` did not answer, so the macOS version was not compared with the minimum. |
| host | `cpu_few_threads` | warn | Under 4 logical threads: a cold build takes hours. |
| host | `ram_low` | warn | Under 16 GiB of RAM (15 GiB reported): parallel builds are limited. |
| host | `ram_too_low` | fail | Under 8 GiB of RAM (7 GiB reported): the editor build does not fit. |
| host | `ram_unreadable` | incomplete | The total RAM could not be read. Compare it with the 8 GiB minimum by hand. |
| host | `gpu_software_only` | warn | Only a software rasterizer (lavapipe, WARP): everything works, slowly. |
| host | `gpu_discrete_unused` | warn | The adapter a device takes is integrated while the machine has a discrete GPU; the fix names the OS setting (or `REGIA_GPU_NAME`). |
| host | `gpu_none` | fail | No adapter on Vulkan, Direct3D 12 or Metal. `recommended` is `null`. |
| host | `vulkan_missing` | fail (Linux, FreeBSD) / warn (Windows) | No Vulkan adapter: Linux and FreeBSD render through Vulkan only; Windows falls back to Direct3D 12. |
| host | `dx12_missing` | warn | Windows without a Direct3D 12 adapter, the fallback backend. |
| host | `display_none` | warn | Linux or FreeBSD without `WAYLAND_DISPLAY` or `DISPLAY`: the editor window needs a desktop; `regia editor --headless` and games under `xvfb-run` work. |
| rust | `rustc_missing`, `cargo_missing` | fail | The tool did not run. |
| rust, windows, android | `rustup_missing` | warn (rust) / incomplete (a target check) | No rustup: distro rustc builds desktop targets, cross targets need rustup. |
| linux | `vulkan_no_device` | fail | `vulkaninfo` lists no device. On a FreeBSD host this section runs too, under the same name `linux`; its text heading is "FreeBSD desktop (Vulkan)" and its fixes name FreeBSD packages. |
| linux | `vulkaninfo_missing` | incomplete, not required | A driver manifest is installed, `vulkaninfo` is not. |
| linux | `vulkan_missing` | fail | No `vulkaninfo` and no driver manifest. |
| linux, macos | `spirv_val_missing` | warn | The SPIR-V validation tests need `spirv-val`. |
| windows (on Windows) | `vulkan_loader_missing` | warn | No `vulkan-1.dll`; Regia Engine falls back to Direct3D 12. |
| linux, windows, macos (the host's own section) | `editor_launcher_missing` | info | The Regia Editor is not in this desktop's app launcher: `regia editor install-launcher` adds it ([Editor launcher](editor-launcher.md), ADR-20000). |
| windows (cross) | `cargo_xwin_missing` | fail | Windows packages cross-build with cargo-xwin. |
| windows (cross) | `windows_target_missing` | fail | `rustup target add x86_64-pc-windows-msvc`. |
| windows (cross) | `clang_cl_missing` | warn | cargo-xwin compiles C/C++ dependencies with clang-cl and lld-link. |
| deck | `deck_needs_linux` | fail | The Deck bundle builds on Linux only (or use `xtask dist --from`). |
| deck | `cargo_zigbuild_missing` | fail | Builds against glibc 2.31 need cargo-zigbuild. |
| deck | `zig_missing`, `zig_too_old` | fail | cargo-zigbuild needs zig 0.14 or newer. |
| macos (off the Mac) | `macos_needs_mac` | incomplete | macOS packages build on a Mac (Apple Silicon, ADR-8821); run the doctor there. Replaces `macos_testing_only` (ADR-8827). |
| macos (on the Mac) | `xcode_clt_missing` | fail | `xcode-select --install`. |
| macos (on the Mac) | `macos_rustup_missing` | warn | rustc without rustup (Homebrew rust): the pinned toolchain of `rust-toolchain.toml` is not used. The detail names the compiler found. |
| macos (on the Mac) | `macos_target_missing` | fail | `rustup target add aarch64-apple-darwin`. |
| macos (on the Mac) | `codesign_missing`, `hdiutil_missing` | fail | `/usr/bin/codesign` or `/usr/bin/hdiutil` is missing: the package signs ad-hoc and makes the `.dmg` with them. |
| macos (on the Mac) | `notarytool_missing` | fail | Only when `[platforms.macos] notarize = true` in `--project`: `xcrun notarytool` did not run. |
| android | `android_sdk_missing`, `android_ndk_missing` | fail | SDK not found / no NDK r27+. |
| android | `jdk_missing`, `gradle_missing`, `adb_missing` | fail | The packaging tools. |
| android | `cargo_ndk_missing` | fail | Android builds run through cargo-ndk. |
| rust | `disk_low` | warn | Under 15 GiB free on the volume holding `--project`; a cold build wants that much. |
| rust | `disk_full` | fail | Under 2 GiB free there. Run `cargo clean` or set `CARGO_TARGET_DIR` on a larger volume. |
| rust | `disk_unreadable` | incomplete | The free space of `--project` could not be read (the folder does not exist, or the OS did not answer). |
| android | `android_platform_missing`, `android_build_tools_missing` | fail | The SDK has no `platforms/` or `build-tools/` entry: `sdkmanager "platforms;android-35"` / `"build-tools;35.0.0"`. |
| android | `android_ndk_too_old` | fail | The NDK is older than r27. |
| android | `android_target_missing` | fail | `rustup target add aarch64-linux-android` (or `x86_64-linux-android`). |
| android (with `--project`) | `android_keystore_missing` | warn | The project's `Regia.toml` has `[platforms.android]` but no `keystore`: `regia package --platform android --profile shipping` fails (AGP 8 never debug-signs a release build). The fix names the four signing keys `regia new` writes commented out (`env:REGIA_ANDROID_KEYSTORE`, `env:REGIA_ANDROID_KEYSTORE_PASSWORD`, `env:REGIA_ANDROID_KEY_ALIAS`, `env:REGIA_ANDROID_KEY_PASSWORD`). No row for a project without the table. |
| android (with `--project`) | `android_keystore_env_unset` | warn | `keystore = "env:VAR"` and `VAR` is unset or empty. |
| android (with `--project`) | `android_keystore_not_found` | warn | The keystore path (literal, or the value of its `env:VAR`) is not a file, or is relative: the packager writes it verbatim into the generated Gradle project, where a relative `storeFile` resolves inside that project. |
| windows | `dxc_pair_missing` | warn | No `dxcompiler.dll` with `dxil.dll` in `REGIA_DXC_DIR` (or its `bin/x64`) or, on Windows, the Windows SDK's `Redist\D3D\x64`: Windows packages ship without the pair and Direct3D 12 falls back to FXC. The fix names the DXC release download and `REGIA_DXC_DIR` (ADR-10121). The `ok` row says where the pair was found (`regia_dxc_dir` or `windows_sdk`). |
| windows | `dxc_pair_incomplete` | warn | A folder holds one file of the pair but not the other; packages ship both or neither. |
| ios (off the Mac) | `ios_needs_macos` | incomplete | iOS apps build, sign and install on a Mac with Xcode; run the doctor there. |
| ios | `xcode_missing` | fail | No full Xcode (`xcode-select -p` points at the command-line tools, or `xcodebuild` did not run): install Xcode, `sudo xcode-select -s /Applications/Xcode.app`, open it once. |
| ios | `ios_runtime_missing` | warn / incomplete (the tool did not answer) | No available iOS Simulator runtime (Xcode > Settings > Components). Device builds still work. |
| ios | `ios_rustup_missing` | fail | rustc without rustup: the iOS standard library comes from rustup. |
| ios | `ios_target_missing` | fail | `rustup target add aarch64-apple-ios aarch64-apple-ios-sim`. |
| ios | `ios_identity_missing` | warn / incomplete (the tool did not answer) | No Apple Development identity in the keychain: add your Apple ID in Xcode > Settings > Accounts (a free personal team works for testing). Simulator builds sign ad-hoc and need none. |
| ios | `ios_profile_missing` | warn | No development profile for the project's bundle id (any profile, without a project): the fix is the throwaway-Xcode-project step of the [iOS guide](../user-guide/ios.md). |
| ios | `ios_profile_expired` | warn | The profile has expired (personal-team profiles last 7 days): make it again the same way. |
| ios | `ios_profile_missing_device` | warn | A paired, Developer-Mode device is not in the project's profile: run the throwaway project on that device once. |
| ios | `ios_profile_unreadable` | warn | Without a project: a `.mobileprovision` that `security cms -D` or the profile parser refused. |
| ios | `ios_devicectl_failed` | incomplete | `xcrun devicectl list devices` did not run (Xcode 15 or newer). |
| ios | `ios_device_missing` | warn | No iPhone or iPad is paired with this Mac. The Simulator still works. |
| ios | `ios_device_not_ready` | warn | A device is not paired, or Developer Mode is off (Settings > Privacy & Security > Developer Mode, then restart). |
| ios | `ios_signing_env_unset` | warn | `[platforms.ios] team_id`, `sign_identity` or `profile` is `env:VAR` and `VAR` is not set in this shell. |
| ios | `ios_profile_path_missing` | warn | `[platforms.ios] profile` names a path that is not a file. |
| project | `patch_table_missing` | fail | The root `Cargo.toml` has no `[patch.crates-io]` line for the engine's `naga` or `wgpu-hal`: the game builds the crates.io release instead of the engine's copy. The fix is `regia upgrade-project --write`, with the exact lines. |
| project | `patch_table_mismatch` | fail | A patch line names another source than the engine dependencies (another path, repository, tag or rev). The fix is the exact replacement line. |
| project | `engine_sources_mixed` | fail | The engine dependencies name more than one source, so no patch source matches them all. |
| project | `engine_dependency_unreadable` | incomplete | A manifest's engine dependency line could not be read; the detail names it. |
| project | `engine_from_registry`, `no_engine_dependency` | info | The engine comes from a registry (no vendored copies to patch), or no manifest depends on it. |
| project | `engine_path_unresolved` | incomplete | The engine dependency's `path` leads nowhere, so the `[patch]` lines were not compared with the vendored copies. |
| gpu | `ray_tracing_no_adapter` | incomplete | The probe found no GPU adapter to ask. Install the GPU's driver and run it again. |
| project | `cxxflags_missing` | warn | An engine `CXXFLAGS_<triple>` line is not set in any `.cargo/config.toml` a build reads: the cook's C++ may build with FP contraction or without astcenc's invariance (ADR-7878). |
| project | `cxxflags_differs` | fail | The nearest configuration sets an engine `CXXFLAGS_<triple>` to another value. The fix is the exact line. |
| project | `path_remap_missing` | warn | No `--remap-path-prefix` rustflag in the configuration or `RUSTFLAGS`: shipped panic messages carry the build machine's directories (ADR-10370). |
| project | `windows_stack_missing` | warn | No game binary's build script (and no configuration) sets the 8 MiB Windows main-thread stack (ADR-5181). Checked on every host. |
| project | `no_game_binary` | info | No binary crate depends on the engine. |
| project | `feature_sdk_missing` | fail / warn | An enabled engine feature's SDK or tool is missing; the detail names the variable. `steamworks` without `STEAM_SDK_LOCATION` and `media-codecs-asm` without `nasm` fail (the build fails); `dlss` without `DLSS_SDK` or `VULKAN_SDK` and `xess` without `XESS_SDK` warn (the build links a stub that reports the upscaler unavailable). |
| project | `dev_opt_level_unset` | info | No `[profile.dev.package."*"] opt-level`: dependencies build unoptimized in dev builds, and a debug game runs well below frame rate. The fix is the two lines. |

`--verify-paks DIR` checks the integrity of every `.fpak` in `DIR` (exit 1 when one is corrupt). With `--json` it prints

```json
{"schema": 1, "kind": "regia_doctor_paks", "ok": true, "corrupt": 0,
 "paks": [{"path": "content/base.fpak", "status": "ok", "detail": null}]}
```

where `status` is `ok`, `unhashed` (no content hash to check) or `corrupt` (`detail` says why).

## The `ios` section

`regia doctor --platform ios` (spec 140 § 5.3, ADR-10926) runs the host, Rust and iOS sections. On the Mac it has one
row per item `regia package --platform ios` and `regia install-ios` need, each with the owner action when it is
missing. Only `xcode_missing`, `ios_rustup_missing` and `ios_target_missing` fail the command: everything else
(signing, profiles, devices, Simulator runtimes) is a warning, because a Simulator build needs none of it. A row whose
tool did not answer is `incomplete`. Off the Mac the section is one `incomplete` row, `ios_needs_macos`.

| Check `name` | Detail |
|---|---|
| `xcode` | `Xcode 27.2 Build version 27B52` (the `xcodebuild -version` lines) |
| `simulator-runtimes` | the available iOS runtimes (`iOS 27.2, iOS 18.3`) |
| `aarch64-apple-ios`, `aarch64-apple-ios-sim` | `rustup target installed` (or one `rustup` row when rustup is missing) |
| `signing-identity` | `2 identity(ies): Apple Development: <name> (SHA-1 3f2a9c10…); ...` |
| `profile <bundle id>` (one per profile, at most 12) | `bundle id com.example.game, team QW12ER34TY, expires 2026-12-01, 1 device(s), get-task-allow true` |
| `device <UDID>` (one per paired iPhone or iPad) | `iPhone 17 Pro Max, iOS 27.2.1, paired, Developer Mode enabled, connection wired` |
| `[platforms.ios] team_id` / `sign_identity` / `profile` (with a project that sets them) | `env:REGIA_IOS_TEAM_ID is set`, `set in Regia.toml`, or the profile path |

With `--project`, the profile rows cover only profiles for the project's bundle id (`[project] id`, `_` read as
`-`), and a profile row warns `ios_profile_missing_device` when a paired device with Developer Mode on is not in the
profile. Without a project every readable profile is listed. Profiles are read from
`~/Library/Developer/Xcode/UserData/Provisioning Profiles` and `~/Library/MobileDevice/Provisioning Profiles` with
`security cms -D`.

**Nothing personal is printed.** A signing identity shows only its kind and the first 8 hex digits of its SHA-1,
never the name or Apple ID e-mail after the colon. A profile shows its bundle id, team id, expiry and device count,
never its name or team name. A device shows its model, UDID and OS version, never its name. An `env:` setting says
whether the variable is set, never its value, and a literal `sign_identity` is reported only as set. Add `--redact`
too before quoting the report (it hides the home directory and user name in paths).

## The `project` section

The build-root settings a game needs (ADR-14773). Cargo reads `[patch]` only from the root `Cargo.toml` and `[env]`
and rustflags only from the `.cargo/config.toml` files of the build directory, its parents and `CARGO_HOME`, so an
engine crate cannot carry them: the game's own root does. The section reads those files directly (no `cargo
metadata`, no network) and has one row per check, named by its check id:

| Check `name` | What it reads | Passes when |
|---|---|---|
| `patch_table` | the root `Cargo.toml`, every engine dependency line | `naga` and `wgpu-hal` are patched from the engine's source: `<engine>/vendor/<crate>` for a path engine (the copies that exist), the same repository and tag, branch or rev for a git engine |
| `cxxflags_env` | `[env]` of the configuration chain, nearest first | every engine `CXXFLAGS_<triple>` is set with the engine's value |
| `path_remap` | `[build]` and `[target.*]` of the chain, `RUSTFLAGS` | some `--remap-path-prefix` rustflag is set |
| `windows_stack` | the build script of each binary crate that depends on the engine, the chain | `main_stack_link_arg`, `/STACK:` or `--stack` appears |
| `feature_sdks` | `features` on `regia`, `regia_steam`, `regia_dlss`, `regia_xess`, and `"<crate>/<feature>"` entries of the game's `[features]` | each enabled SDK feature's variable is set (`nasm --version` runs for `media-codecs-asm`) |
| `dev_opt_level` | the root `Cargo.toml` | `[profile.dev.package."*"] opt-level` is set (otherwise an `info` row) |

The `editor.project_health` method runs the same doctor, so these rows also show in the editor's project health list.
How to set each value, and what breaks without it: [Adopting the engine: root settings](../user-guide/adopting-root-settings.md).

The cook checks the C++ settings once more at run time: `regia cook --ship` and `regia package` refuse with
`cxx_codegen_differs` when the binary's C++ cook code answers the determinism canary
(`regia_asset_pipeline::determinism::cxx_canary`) with another value than the engine's builds, and print the
`[env]` lines that fix it; a plain `regia cook` prints the same as a warning. The canary is best effort (an x86_64
build without `-mfma` does not contract either way), so `cxxflags_env` is the primary guard.

## Exit codes

| Code | Meaning |
|---|---|
| 0 | Every required check ran and none failed (or every pak is intact). |
| 1 | At least one check failed (a `host` failure too: `gpu_none`, `ram_too_low`, `os_unsupported`, `os_arch_unsupported`, `os_too_old`, `vulkan_missing` on Linux and FreeBSD), a pak is corrupt, or the directory has no paks. The failed codes are in the error line and in `failed`. |
| 2 | Usage error: unknown `--platform`, or an argument clap rejects. |
| 3 | No check failed, but at least one required check could not run. The codes are in the error line and in `incomplete`. `--platform all` exits 3 on every host but a Mac, because the macOS and iOS checks need one. |

The text and JSON reports go to stdout, the error line to stderr, so `regia doctor --json | jq` stays valid on failure.

Related: [Installing Regia Engine](../start/install.md), [Test bundles](../user-guide/test-bundles.md),
[Android](../user-guide/android.md), [iOS](../user-guide/ios.md).
