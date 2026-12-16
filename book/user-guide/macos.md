# macOS

<!-- index: macOS -->
<!-- index: Metal -->
<!-- index: Cursor grab -->

macOS on Apple Silicon (M1 and later, macOS 13 Ventura or newer) is a shipping platform (ADR-8821). The
games you build with Regia Engine package as an arm64 `.app` inside a `.dmg`. There is no Intel build and
no universal binary. Until the Apple Developer account exists, packages are ad-hoc signed and not
notarized: players approve the app once (see [Installing an unsigned game](#installing-an-unsigned-game)).

The Mac pass for each release candidate is recorded in its report. For v0.1.22 on an Apple M5 (32 GB,
macOS 26.6, Metal 4) with Homebrew `rustc` 1.99.1, the whole workspace built and 4979 of 5006 test cases
passed (472 test binaries, 38 ignored). The current list of Metal failures is in the newest Mac pass report.

## Check the Mac

```sh
regia doctor --platform macos
```

It checks the Xcode command-line tools (`xcode-select -p`), rustup with the toolchain that
`rust-toolchain.toml` pins and the `aarch64-apple-darwin` target, `/usr/bin/codesign` and
`/usr/bin/hdiutil`, and `xcrun notarytool` when the project sets `[platforms.macos] notarize = true`. A
Homebrew `rustc` without rustup is a warning (`macos_rustup_missing`): it builds, but not with the pinned
compiler. Install rustup, run `rustup show` in the project, and put `~/.cargo/bin` before Homebrew on
`PATH`. The codes are listed in [Toolchain doctor (agents)](../agents/doctor.md).

## Package a game

On the Mac, in the project:

```sh
regia package --platform macos                      # dist/macos/<Name>.app and dist/macos/<slug>-macos.dmg
regia package --platform macos --format app         # the .app only
regia package --platform macos --profile shipping   # symbols in dist/macos/symbols/<exe>.dSYM
```

Any other host stops with `package_needs_macos_host` before it cooks or builds: the link needs the Apple
SDK. The package:

- builds `cargo build --target aarch64-apple-darwin` with `MACOSX_DEPLOYMENT_TARGET=13.0`;
- puts the executable in `<Name>.app/Contents/MacOS/` and the paks, raw assets, notices, `sbom.json` and
  `build_info.json` in `Contents/Resources/` (the game finds them there on its own);
- writes `Contents/Info.plist` (bundle id from `[project] id`, version, `build_number`, minimum macOS
  13.0, Retina support, the Games category, the Local Network usage string, and the microphone usage
  string only when the game turns on voice chat) and `Contents/Resources/AppIcon.icns` from the project icon PNG;
- signs the bundle ad-hoc (`codesign --sign -`; Apple Silicon runs no unsigned code) and checks the
  signature;
- makes a compressed disk image with the app and an `Applications` link.
- with `--profile shipping`, audits the finished `.app` and then the `.dmg` itself: it mounts the image
  read-only (`hdiutil attach -readonly -nobrowse`), checks that its root holds only the app and the
  `Applications` link, runs the build-machine string check on the executable inside the image and the
  package hygiene policy plus the host-string gate on the app as it sits in the image, unmounts it, and
  writes `<slug>-macos.dmg.hygiene-receipt.json` beside the image. `regia package --json` reports that
  receipt as `final_audit` (artifact kind `dmg`, `verified` true while the image is unchanged).

`[platforms.macos]` in `Regia.toml`:

```toml
[platforms.macos]
icon = "assets/branding/icon.png"            # default: assets/branding/icon.png, then assets/icon.png
render_profile = "DesktopHigh"
microphone_usage = "Talk to your squad."     # only used when voice chat is on
sign_identity = "env:REGIA_MACOS_IDENTITY"   # Developer ID; not used yet (ad-hoc signature)
notarize = false
notary_profile = "env:REGIA_NOTARY_PROFILE"  # xcrun notarytool keychain profile
```

`regia package --platform macos --sign-dry-run` prints the commands a signed release will run (Developer
ID signature with the hardened runtime, the disk image and its signature, `notarytool submit` and
`stapler staple`), with `env:` settings shown as `$VAR`. It builds nothing and works on any host. The
dedicated server has no macOS package (`server_platform_unsupported`).

### Package error codes

| Code | When |
|---|---|
| `package_needs_macos_host` | `regia package --platform macos` on Linux or Windows (before any cook or build). |
| `server_platform_unsupported` | `--server --platform macos`: no dedicated-server package for macOS (exit code 2). |
| `macos_bundle_id_invalid` | `[project] id` is no bundle identifier (ASCII letters, digits, `-`, `.`; `_` is mapped to `-`). |
| `macos_version_invalid` | `[project] version` does not start with a number. |
| `macos_app_name_invalid` | `[project] name` cannot name a bundle directory (empty, `.`, `..`, control characters). |
| `macos_plist_text_invalid` | A value for `Info.plist` holds a character an XML property list cannot carry. |
| `macos_icon_invalid` | `[platforms.macos] icon` is not a file, or the icon is not a readable image. |
| `macos_bundle_invalid` | The finished bundle fails the layout check (a stray file in `Contents/MacOS`, a missing `Info.plist` or icon sizes). |
| `package_macos_dmg_layout` | Shipping: the mounted `.dmg` holds something besides the app and the `Applications` link to `/Applications`, or lacks one of them. |
| `macos_notarize_needs_identity` | `notarize = true` without `sign_identity` (`--sign-dry-run`). |
| `macos_notary_profile_missing` | `notarize = true` without `notary_profile` (`--sign-dry-run`). |

## Installing an unsigned game

A downloaded game that is not notarized does not open with a double-click the first time: macOS says it
cannot check the app for malicious software. To open it:

1. Open the `.dmg` and drag the app onto `Applications`.
2. Double-click the app in Applications. macOS refuses to open it; click **Done** (or **OK**).
3. Open **System Settings > Privacy & Security**, scroll to **Security**, and click **Open Anyway** next to
   the message about the app. Confirm with your password or Touch ID, then click **Open Anyway** again.

The same steps, the measured Gatekeeper verdicts and the scripted clean-Mac check are on [Installing a game on a
Mac](install-macos.md).

macOS remembers the choice; later launches open normally. Only do this for a build you trust (your own,
or one from its developer). `spctl -a -vv <app>` reports such an app as `rejected` until it is signed with a
Developer ID and notarized.

`CursorGrab::Confined` is not available, so a Confined request is sent as Locked and logged once
per process. Locked stays Locked. Spec 11: every `Window` entity becomes an operating-system
window, the same as on Linux (ADR-14074).

Install and day-to-day development on Linux are [Linux](linux.md) and
[Installing Regia Engine](../start/install.md). `regia doctor --platform macos` runs on the Mac
(Xcode command-line tools and `spirv-val`).

## What is macOS-specific

- **Platform services** live in `regia_platform::platform::macos` (`crates/regia_platform/src/platform/macos.rs`):
  opening a URL through `/usr/bin/open` (not waited for), the locale from the environment and then
  the user's `AppleLanguages` and `AppleLocale` defaults (GUI launches carry no `LANG`), OS information from `sw_vers` and
  `sysctl`, and `_exit` for the clean-exit watchdog. The Linux module, which used Wayland and X11
  window attributes, no longer compiles for macOS, and `with_app_id` does nothing there.
- **Graphics backend.** `instance_backends()` is Metal on macOS. wgpu's Vulkan backend needs a loader
  a Mac does not have.
- **Metal workarounds**, none of which change Linux, Windows or Android output:
  - The exposure histogram uses one workgroup array instead of 64 scalar workgroup variables
    (`HIST_WORKGROUP_ARRAY`), because Metal allows 31 threadgroup arguments.
  - The frame GPU timer is off where `TIMESTAMP_QUERY_INSIDE_ENCODERS` is missing: Apple GPUs sample
    timestamps at pass boundaries only. Frame timing reports the `fallback_no_timestamps` notice.
  - The terrain impostor shader no longer needs `SHADER_EARLY_DEPTH_TEST`.
- **Pipeline cache.** wgpu 30 has no pipeline cache on Metal, so every launch compiles its pipelines
  (62 boot pipelines took 485 ms and 48 game pipelines 377 ms in `boot_probe` on the M5).
- **Paths.** `host_platform()` is `macos`, so dev cooks land in `.regia/cooked/macos`. The source
  watcher reports changed paths under the root it was given (FSEvents reports real paths; `/var` is
  `/private/var`), and the soak memory probe reads `ps -o rss=`.

## Build and test the engine

```sh
cargo check --workspace
cargo test --workspace
```

Install Rust with rustup (the repository pins 1.99.0; the Homebrew 1.99.1 compiler also works for
tests, and the doctor warns about it). Install SPIRV-Tools (`spirv-val`) if you want the SPIR-V validation tests to run.

## The Mac pass (`cargo xtask mac-pass`)

`cargo xtask mac-pass` measures the budget matrix's `mac-m5` rows (`docs/perf-budgets.md`) in one
command and writes one verdict per row (ADR-10542). It builds and signs no package and needs no
Apple account. Run it on the Mac from the repository root, on wall power, with the console
unlocked and the display on:

```sh
cargo xtask mac-pass --dry-run      # the steps, their exact commands and the verdict slots; any host
cargo xtask mac-pass                # the pass; results in docs/evidence/mac/<UTC date>/
cargo xtask mac-pass --read docs/evidence/mac/<date>/budgets.json   # the verdict, anywhere
```

The steps run in this order:

| Step | What it runs | Row |
|---|---|---|
| `build` | `cargo build --release --locked -p regia_cli -p regia_editor -p showcase` | none |
| `window` | the showcase windowed at Desktop Low; after `--window-warm-secs` (20), `--window-summaries` (3) reads of `telemetry.get_last_summary` about 10 s apart | `mac-m5.frame.window_low` (frame p50, informational) |
| `first-frame` | `regia new proj`, then the editor launched `--editor-runs` (3) times with `--normal-mode` (a killed earlier run must not put it in safe mode, which starts no agent listener); launch to the first `agent.hello` answer | `mac-m5.first-frame` (slowest run, the cold one; ≤ 3000 ms) |
| `memory` | the headless showcase at 640x360; `seeing.memory_report` `rss_bytes` after frame 30 | `mac-m5.memory` (MB; ≤ 1500) |
| `bench` | `regia bench synthetic_atrium --size 1920x1080 --preset desktop-high --json` | `mac-m5.frame.bench_high` (wall p50, informational) |

The windowed step runs right after the build because the console locks over a long pass. When
`ioreg` reports the session locked, the window row is `not_measured` and the pass goes on: unlock
the Mac and rerun `--only window --skip-build`. The pass keeps the Mac awake for its own lifetime
with `caffeinate -s -i -w <pid>`.

The output folder holds `budgets.json` and `budgets.tsv` (the `android-pass` shape: `budget`,
`limit`, `unit`, `measured`, `verdict`, `detail`, plus `metric`, `step` and `command`), a host
header (macOS version, chip, memory, power source, thermal state) and one folder per step with its
logs and the agent answers. Verdicts: `pass` or `fail` against the row's bar, `recorded` for an
informational row with a number, `not_measured` with the reason. A step that crashes, times out or
never answers fails its row. The exit code is 0 when every row passed or was recorded, 1 when a
row failed and 2 when a row has no number. `--dry-run` writes only the two verdict files (every
slot `not_measured`) into `target/mac-pass/dry-run/` and builds or launches nothing.

Options: `--only <steps>` (comma-separated), `--skip-build`, `--bin-dir <dir>` (default
`<target dir>/release`), `--out <dir>`, `--any-host` (try the harness off macOS; the numbers are
then not the Mac's).

## Known failures

The 27 failing cases are not gated, and none is hidden or re-blessed:

- Golden images that differ on Metal. Goldens are lavapipe images; they are not re-blessed for Metal.
- Tests that encode a Vulkan capability set: timestamps inside encoders, allocator reports,
  `MULTI_DRAW_INDIRECT_COUNT`, forced early depth tests.
- Tests that need `spirv-val`, which is not installed on the test Mac (8 tests fail with "No such
  file").
- The editor hot-reload fixture test `hot_fixture_edits_keep_reflected_state`: the baseline load is
  refused with "engine changed". Hot reload is not verified on macOS.

## Native crash records

A native crash (a SIGSEGV in a Metal driver thread, a stack overflow, an `abort`) writes an in-process record that
the next launch turns into a log line, a `logs://crash-<time>-native.txt` report and, with `FeedbackPlugin`, a crash
bundle (ADR-10151). No setup and no early call in `main` are needed. To try it: run the game once with
`REGIA_CRASH_TEST=segv:3`, then again without it. Details: [Crash reports](../agents/crash-reports.md#macos-native-crash-records).

## Not verified on macOS

Frame-rate budgets, Vulkan SPIR-V validation, SpaceMouse (the `hid` backend has no macOS
implementation), Steam, audio devices, the Android and Windows builds from a Mac, and a launch on
macOS 13 (the minimum is set, not yet tested on that release).

For the rest of the platform story see [Android](android.md) and [Steam Deck](steam-deck.md); the
CI and device matrix is in `docs/06-testing-and-ci.md` § 8.

## The editor

The editor follows the Mac conventions (Cmd shortcuts, the menu bar, trackpad gestures, Retina): see
[the editor on macOS](editor-guide/macos.md).
