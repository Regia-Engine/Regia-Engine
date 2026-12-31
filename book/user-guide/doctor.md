# Checking your machine with `regia doctor`

<!-- index: regia doctor -->
<!-- index: Doctor -->
<!-- index: verify-paks -->

`regia doctor` looks for everything a build needs and prints, for each problem, the command that fixes it.

```console
$ regia doctor                      # this machine, Rust, this host's desktop, the GPU probe, Android
$ regia doctor --platform android   # SDK, NDK, JDK, Gradle, adb, cargo-ndk, Rust targets
$ regia doctor --platform windows   # cross builds from Linux: cargo-xwin, MSVC target, clang-cl
$ regia doctor --platform all --json
$ regia doctor --json --redact      # safe to paste: no home path, user name or GPU UUIDs
```

## What each platform checks

| Platform | Checks |
|---|---|
| (always, every platform) | This machine (`host`): the OS and architecture, the CPU's cores and threads, total and available RAM, every GPU adapter (name, vendor and device id, VRAM, backend, driver, discrete, integrated or software), the graphics APIs the adapters use, and whether a display is present |
| (every platform but `gpu`) | `rustc`, `cargo`, `rustup`, free disk space where `--project` builds |
| linux | Vulkan driver and devices, `spirv-val`. A FreeBSD host (14 or later, x86_64) runs these checks by default, with `pkg install` commands as the fixes |
| windows | On Windows: the Vulkan loader. From Linux: `cargo-xwin`, the `x86_64-pc-windows-msvc` target, `clang-cl` |
| android | SDK path (`ANDROID_HOME`), SDK platform and build tools, NDK r27 or newer, JDK 17+, Gradle, `adb` and attached devices, `cargo-ndk`, the Android Rust targets |
| deck | `cargo-zigbuild` and zig 0.14+ |
| macos | Xcode command-line tools, rustup with `aarch64-apple-darwin`, `codesign`, `hdiutil`, `xcrun notarytool` when notarizing, and `spirv-val` (on the Mac only) |
| gpu | Every adapter and its ray-tracing support (information only) |
| project | The game's root build settings: the engine patch lines, the `CXXFLAGS_<target>` lines, a path remap, the Windows stack size, the SDKs its engine features need, and the dev opt-level. On by default when `--project` (default `.`) holds a `Regia.toml`. See [Adopting the engine: root settings](adopting-root-settings.md) |

Each line is `ok`, `WARN` (some workflows need it), `FAIL` (this platform cannot build) or blank (a fact).
Run the `fix:` commands, then run the doctor again.

## What your machine can do

The `[This machine]` block comes first. It warns when the machine will be slow to build on (`cpu_few_threads` under
4 threads, `ram_low` under 16 GiB of RAM), fails when the editor cannot be built (`ram_too_low` under 8 GiB) or no GPU
is found (`gpu_none`), and says when only a software rasterizer is present (`gpu_software_only`: everything works,
slowly) or when a laptop gives the editor its integrated GPU although it has a discrete one (`gpu_discrete_unused`,
with the setting that changes it). A machine sold with 16 GB or 8 GB reports a little less, because the firmware, the
kernel and an integrated GPU keep some of it, so the RAM checks allow 1 GiB under those sizes.

On a Mac, an Apple Silicon machine (M1 or later) on macOS 13 Ventura or later is a supported host and its `os` row
is plain `ok`. An Intel Mac fails with `os_arch_unsupported` (Regia Engine has no Intel macOS build), and macOS 12
or older fails with `os_too_old` (packages are built for macOS 13.0). Packages from a Mac are ad-hoc signed until
Developer ID signing is available; the `macos` section checks the signing tools.

The `[Recommended]` block comes last:

```text
[Recommended]
  adapter: NVIDIA GeForce RTX 4070 (Vulkan)
  quality tier: High (nvidia_rtx_5070_4070, by_class)
  install tier: high
  build jobs: 12; a cold build of the editor takes about 25-45 min (estimate)
  reason: NVIDIA GeForce RTX 4070, 12 GB → High (nvidia_rtx_5070_4070, by_class)
```

- **adapter** is the GPU the editor and your games use: the one Regia picks when it starts (discrete before
  integrated, software last).
- **quality tier** is the tier a game picks on its first launch on this GPU. The doctor uses the same table and the
  same rule as the game ([Automatic quality](auto-quality.md)), so they agree.
- **install tier** is the smallest built-in install tier that allows that quality tier: `minimal` for Very Low and
  Low, `low` for Medium, `high` for High, `ultra` for Ultra.
- **build jobs** is the number of CPU threads, capped so each build job has 2 GiB of available RAM.
- **cold build** is a rough estimate from the table below, not a measurement: the first build of the engine and the
  editor from nothing (later builds only rebuild what changed and take seconds to minutes).

| Build jobs | Cold build of the editor (minutes, estimate) |
|---|---|
| 32 or more | 12 to 25 |
| 24 to 31 | 15 to 30 |
| 16 to 23 | 20 to 40 |
| 12 to 15 | 25 to 45 |
| 8 to 11 | 35 to 70 |
| 6 or 7 | 50 to 90 |
| 4 or 5 | 70 to 140 |
| 1 to 3 | 150 to 300 |

With no GPU at all there is no recommendation.

## Sharing the report

`--redact` replaces your home directory with `~` and your user name with `<user>`, and removes GPU UUIDs, in every
line of the report (text and `--json`). Use it whenever you paste the report somewhere, including to an AI assistant:
what you give an assistant goes wherever it sends it.

## Disk space

The doctor warns under 15 GiB free (`disk_low`) and fails under 2 GiB (`disk_full`) on the volume that holds the
project. A cold engine build and an Android package take many GiB: `cargo clean`, or set `CARGO_TARGET_DIR` on a
larger volume.

## Exit codes

`0` every check ran and nothing failed (warnings are fine), `1` a check failed, `2` bad arguments, `3` nothing failed
but a check could not run. A check that could not run is marked `????`: a tool it needs is missing or did not answer,
or it needs another computer (iOS checks need a Mac). It says nothing about whether that part works; follow its `fix:`
line and run the doctor again. `--json` prints the same checks for tools; the schema, every code and the pak-verification form are in [Toolchain doctor (agents)](../agents/doctor.md).

## Pak integrity (`--verify-paks`)

```console
$ regia doctor --verify-paks dist/linux/<slug>/content
$ regia doctor --verify-paks dist/linux/<slug>/content --json
```

This checks the whole-file content hash of every `.fpak` in that directory and runs no other doctor
check. A matching hash is `[ok]`. A pak with no content hash is `[--]` (unhashed) and is not a
failure. A mismatch is `[FAIL]`. One or more corrupt paks is a non-zero exit, with a count. `--json`
prints schema 1, `kind` `regia_doctor_paks`, `ok`, `corrupt`, and `paks`.

Related: [Installing Regia Engine](../start/install.md), [Linux](linux.md), [Android](android.md),
[Package a game](../how-to/platforms/package-a-game.md).
