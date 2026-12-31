# Spec 21 — Tooling (`regia_cli`) and packaging

## 1. `regia` CLI

```
regia new <name> [--template blank|first_person|third_person|top_down|quick|net_game] [--path DIR]
regia editor [PROJECT_DIR] [--headless]  # runs the regia-editor binary on the project; --headless: no window (specs/23 § 2, ADR-2412)
regia editor --headless --render-job FILE [--level L]   # the supported path-shot host (ADR-16650): renders a .render_job.ron over a level and exits 0 done, 1 not started, 2 bad input, 3 failed, 4 cancelled, 5 no GPU
regia run [--release] [--dev] [--level L] [--json]   # desktop dev run of launcher; --dev = live asset reload (specs/12 § 8, ADR-126); --level = start in L (REGIA_START_LEVEL, opened after the game's Startup)
regia preview <asset> [--exit-after-frames N] # windowed standalone asset viewer (M4, specs/12 § 9)
regia cook --platform <linux|windows|android|macos> [--quality fast|final] [--clean] [--json]     # macos: BC textures like the other desktops (ADR-8821, ADR-8827)
regia cook ... [--ship | --gpu-meshes] | --pack-report   # cooked packs (ADR-1594): GPU-ready desktop meshes, cooked-pack check + build/paks/<p>/cooked_pack.json; --pack-report re-checks existing paks
regia cook ... [--shared-cache PATH [--read-only] | --no-shared-cache]   # shared cook cache (ADR-2612): fetch other machines' cooked outputs, publish this cook's
regia cook cache prune --max-size SIZE | stats [--json] [--shared-cache PATH]   # trim the shared cook cache (least recently used first) or print its totals and the last cook's summary
regia package --platform <p> [--profile dev|shipping] [--format apk|aab|dir|tar|appimage|zip|app|dmg] [--out DIR] [--json]
regia package --platform macos --sign-dry-run   # print the codesign / hdiutil / notarytool / stapler commands of a release (ADR-8827)
regia install-android [--device ID]   # package + adb install + launch + logcat
regia doctor [--platform p]           # checks toolchains and prints fixes
regia prepare --cache-dir DIR [--shipped-dir DIR] [--salt S] [--profile NAME] [--threads N] [--timeout-secs N] [--no-nice] [--force | --check | --status]   # headless shader warm + stamp; stdout is JSON lines (exit 2 from --check when a prepare is still needed)
regia clean [--cache|--all] [--dry-run] [--json]   # default: cook + asset-db caches; --cache adds shader/pipeline caches; --all adds build/, dist/, target/ (ADR-2631)
regia upgrade-project                 # migrates project files to the current engine version
regia mcp [--project DIR] [--attach|--headless [--no-gpu]] [--http [ADDR]]   # MCP server for AI agents (specs/23 § 2): --attach (the default) attaches to a running app; --headless starts a headless editor when none answers (ADR-2821); --http serves Streamable HTTP with a bearer token (ADR-2346)
regia mcp token [--url]               # print the running `regia mcp --http` bearer token or URL
regia agent call <method> [json]      # one-off agent-protocol call (scripts, CI)
regia gen run <name> | verify [<name>] # run / verify generators (specs/23 § 6, ADR-2412; diagnostics ADR-11340)
regia steam upload --branch <b> [--live]   # steamcmd upload of a --steam package (specs/24)
regia update --from DIR [--verify-only] [--trust-key KEY|FILE]... [--artifact NAME] [--install-dir DIR] [--json]   # engine self-update from a release folder: minisign-signed SHA256SUMS, then the archive hash, then an atomic swap that keeps the old binaries (§ 7, ADR-15344)
regia update --rollback | --apply-pending [--install-dir DIR] [--json]   # put the kept version back; put in place binaries a Windows update scheduled because they were in use
```
- Pure Rust; uses `std::process::Command` for cargo, gradle, adb, codesign. Human output by default,
  `--json` for CI/editor integration. As built (ADR-7217): `regia cook` (a plain cook too, not only its
  `--stats`/`--size-report`/`--lightmap-tiers` reports), `regia package` and `regia run` print exactly one
  compact JSON object on one stdout line at the end (`ok`; `artifact` for package and run; `ok: false` with
  `error: {code, message}` on failure) and send every other line, child processes' stdout included, to stderr
  (`book/user-guide/packaging.md` § Machine-readable output). `regia prepare` is the exception: its stdout is always JSON lines
  (a launcher progress bar); human text stays on stderr. The editor calls the same library functions (`regia_cli` is a
  thin `main.rs` over a `regia_cli::commands` module — move that module into a library crate
  `regia_tools` if the editor needs it, via ADR).

## 2. Project manifest `Regia.toml`
```toml
[project]
name = "My Game"
id = "com.example.mygame"           # reverse-DNS; used for Android applicationId, macOS bundle id, user data dir
version = "1.0.0"
build_number = 1                     # Android versionCode, macOS CFBundleVersion
engine = "0.1"
startup_level = "levels/main_menu.level.ron"
organization = "Example Studio"

[platforms.android]
min_sdk = 29
target_sdk = 35
orientation = "sensor_landscape"
abis = ["arm64-v8a"]                 # add "x86_64" for emulator builds
permissions = []                     # e.g. "android.permission.INTERNET"
icon = "assets/branding/icon.png"    # launcher icon; a configured path that is missing fails
                                     # the package naming it (android_icon_missing); without the
                                     # key, assets/branding/icon.png then assets/icon.png are used
adaptive_icon_foreground = "assets/branding/icon_fg.png"   # same rules; icon_fg.png then
                                     # icon_foreground.png are the conventional locations
keystore = "env:REGIA_ANDROID_KEYSTORE"   # never a committed path to a key; env or file outside repo
render_profile = "MobileHigh"
cargo_package = "android"            # cargo package of the Android cdylib (lib name "main"), ADR-012

[platforms.windows]
icon = "assets/branding/icon.png"    # embedded into the exe's resources by the build script, and
                                     # the icon of the Linux tar/AppImage package; a configured path
                                     # that is missing fails the package naming it
                                     # (package_icon_missing); without the key, the conventional
                                     # locations above are used
render_profile = "DesktopHigh"        # written to the package's build_info.json (all platforms, ADR-2631)

[platforms.macos]                    # read by `regia package --platform macos` (ADR-8821, ADR-8827)
icon = "assets/branding/icon.png"
render_profile = "DesktopHigh"
sign_identity = "env:REGIA_MACOS_IDENTITY"   # optional; unset = ad-hoc signature
notarize = false                     # true needs sign_identity and notary_profile
notary_profile = "env:REGIA_NOTARY_PROFILE"  # optional; the `xcrun notarytool` keychain profile
microphone_usage = "Talk to your squad."     # optional; NSMicrophoneUsageDescription when voice chat is on

[platforms.ios]                      # read by `regia package --platform ios`, `install-ios`, `doctor` (spec 140 § 5.1, ADR-10926)
orientation = "landscape"            # landscape | portrait | all (manifest_ios_orientation)
devices = "all"                      # all | iphone | ipad: UIDeviceFamily (manifest_ios_devices)
render_profile = "MobileHigh"        # optional; unset = picked per device at run time
icon = "assets/branding/icon.png"    # 1024x1024 source; the home-screen sizes are written in Rust
audio_session = "ambient"            # ambient | solo_ambient | playback (manifest_ios_audio_session)
team_id = "env:REGIA_IOS_TEAM_ID"    # YOUR Apple team (a free personal team works for testing); env:VAR or the 10-character id
sign_identity = "env:REGIA_IOS_IDENTITY"  # device builds: "Apple Development: <name>" or the identity's SHA-1
profile = "env:REGIA_IOS_PROFILE"    # optional .mobileprovision; unset = the newest valid one for [project] id in Xcode's folders
local_network = "dev"                # dev (builds with the agent) | always (LAN games) | never (manifest_ios_local_network)
local_network_usage = "…"            # optional NSLocalNetworkUsageDescription text
microphone_usage = "…"               # optional; NSMicrophoneUsageDescription when voice chat is on

[platforms.linux]
formats = ["tar", "appimage"]         # tar | dir | appimage (appimagetool on PATH or REGIA_APPIMAGETOOL, ADR-2631)
render_profile = "DesktopHigh"

[cook]
chunks = { base = ["**"] }
texture_quality = "final"

[runtime]                            # optional, all keys default off (ADR-7070, docs/formats/regia-toml-runtime.md)
pause_on_focus_loss = false          # pause gameplay time while the window is out of focus
keep_screen_on = false               # Android FLAG_KEEP_SCREEN_ON while the game runs
```
As built (ADR-7217): `texture_quality` is `"final"` (default) or `"draft"`; the CLI manifest refuses any other
value and the cook reads it (`regia_asset_pipeline::ProjectTextureQuality`). `draft` cooks every texture whose
`.meta` names no `quality` at the low quality (BC1/BC3, the low ASTC ladder) instead of the high one (BC7, ASTC
4×4); the cache keys on it only when it is `draft`, so existing caches stay valid. Terrain layers keep their fixed
quality.

## 3. Templates (`crates/regia_templates/templates/`, ADR-1485)
Each template is a directory with `{{name}}`, `{{id}}`, `{{crate_name}}` placeholders; `regia new`
copies and substitutes. Contents follow `02-architecture.md` § 10, plus a `README.md` for the user,
`.gitignore`, starter assets with permissive licences (CC0) and a starter level.
Templates are tested in CI: `regia new` → `regia package --platform linux` → run headless smoke.
The shipped ids are `blank`, `first_person`, `third_person`, `top_down` (spec 91: overhead camera,
screen-relative movement, F5/F9 quicksave) `quick` and `net_game` (alias `net-game`); `regia_templates::TEMPLATE_IDS` lists all six.

## 4. Packaging per platform

### Common steps
1. `regia cook --platform P --quality final` → paks.
2. `cargo build --profile shipping -p launcher --target T` (or `-p android` via cargo-ndk).
3. Assemble output layout, write `build_info.json` (version, git hash if any, engine version, date, and the `Regia.toml`
   keys the running game reads: `startup_level`, `loading_screen`, `boot`, `game`, `runtime`, `game2d`,
   `render.low_memory_step_down`). A named profile that does not ship `startup_level` writes the first entry level it
   ships instead (ADR-17809).
4. Shipping profile: LTO fat, codegen-units 1, `panic = abort`, `debug = "line-tables-only"`,
   `strip = "none"` (cargo does not strip). `regia package` extracts a symbolication artifact into
   `dist/<p>/symbols/` and strips the shipped binary: Linux runs `objcopy --only-keep-debug` to keep
   `<name>.debug` (address-resolvable — symbolicate with `addr2line -C -e symbols/<name>.debug -f <addr>`)
   then `objcopy --strip-all`; Windows copies the MSVC linker's `<name>.pdb` to `symbols/<name>.pdb`
   (the exe is not stripped — MSVC writes all debug info into the `.pdb`, so there is nothing embedded
   in the exe to strip; `strip = "none"` is correct). A missing artifact fails the package.
   `split-debuginfo = "packed"` is deliberately not used: after `strip = "symbols"` the packed
   `.dwp`'s `DW_AT_low_pc` is unresolved, so `addr2line` cannot resolve addresses (rustc 1.99;
   ADR-032). **Android** shipping builds copy the unstripped `lib<name>.so` of each ABI out of the
   cargo-ndk output into `dist/android/symbols/<abi>/` before Gradle runs (AGP strips the copy in
   the APK), with `symbols.json` (format_version 1: version, build number, per ABI the file, GNU
   build id and size); symbolicate with `ndk-stack -sym dist/android/symbols/<abi>` or
   `llvm-addr2line -C -f -e dist/android/symbols/<abi>/lib<name>.so <pc>` (ADR-2631).
   `[platforms.<p>] render_profile` (a render profile preset name) is written to the package's
   `build_info.json` as `render_profile`.
   Every template's root `Cargo.toml` defines this `[profile.shipping]` with the engine workspace's
   values. A project made before the templates carried it gets the same profile through `--config
   profile.shipping.<key>=…` on the cargo (and cargo-ndk) build; a project that defines the table keeps
   its own (ADR-5627).

### Build profiles
`regia package --profile <name>` takes `dev`, `shipping` or a `[profiles.<name>]` table of `Regia.toml`:
```toml
[profiles.demo]
base = "shipping"                       # cargo profile: "shipping" (default) or "dev"
entry_levels = ["levels/main.level.ron"]  # required; paths under assets/
include = ["ui/**"]                     # extra globs (`*`, `?`, `**`) shipped beyond the closure
exclude = ["levels/debug*"]             # removed; the closure walk does not follow into them
features = []                           # cargo --features for the game package
no_default_features = false             # cargo --no-default-features
allow_agent = false                     # playtest builds only
target = "server"                       # optional: a dedicated-server profile (spec 76 § 3)
texture_tier = "LOW=1024"               # optional: ship that texture tier's pak (ADR-10537; a server ignores it)
```
The package ships the **dependency closure** of the entry levels: cooked assets through the dependency list in each cooked
header; raw files (levels, UI layouts, other `assets://` data) through the **root resolver the chunk cook shares**
(`regia_asset_pipeline::closure_roots`, ADR-8477). Roots are the entry levels, every top-level `ui/*.ui.ron` (loaded at
start), the `*.procgen/` bakes of every level reached, and the `include` globs, which are also how content loaded only by
name (a level opened from a menu, a texture picked in code) is declared as an explicit dynamic root. UI layouts are read
through their typed image/mask fields; levels through their decoded RON string literals (escapes and `\u{..}` decoded), a
string naming a raw file, a cooked asset path, an asset id or a level id; unknown text formats through the legacy generic
quoted-string scan, labeled `fallback` and reported as incomplete typed coverage; binary files are not scanned. A malformed
level or layout (`content_root_malformed`), an unreadable file (`content_root_unreadable`), a missing entry level
(`content_root_missing`) or a raw file over 256 MiB (`content_root_limit`) fails the package. `[project] startup_level` and
chunk `entry` globs go through the same resolver, so equivalent profile and chunk declarations ship the same cooked ids;
`--dry-run`, `regia assets chunks --json` (`roots`) and `regia assets why` (`root`) show why each root exists (`kind`,
`declared_by`, `via`, `boot`). The profile gets its own pak (`build/profiles/<name>/paks/<platform>/base.fpak`) and only
its raw files are copied. `--dry-run` cooks if needed, prints the closure file by file with sizes, the totals and what was left
out, then stops. **Nothing is obfuscated, and nothing is encrypted unless the profile opts in**: a profile decides which
files ship, and anyone can unpack a plain `.fpak`. With `encrypt_content = true` (ADR-13430, book
`agents/content-encryption.md`) the staged paks are sealed with the project content key (XChaCha20-Poly1305, 64 KiB
chunks) and the game is built with that key; the key comes from `REGIA_CONTENT_KEY`, `REGIA_CONTENT_KEY_FILE` or the
per-user `content-keys/<project id>.key`, never from a file inside the project. A key shipped inside the game deters
casual extraction; it is not copy protection. Server profiles ignore the flag.
Built-in `dev` and `shipping` ship every asset, as before.

**Cook diet** (ADR-8461, as built; book `agents/cook-diet.md`): `[content.diet]` (and `[profiles.<name>.diet]`, whose keys
replace) holds `texture_caps = [{ glob, max_edge }]` (the first match wins; `default_max_edge`, default 4096, for the rest),
`max_triangles` (default 1 500 000), `variants = [{ glob, pick = "first" | "seeded" }]` with `seed`, and `path_aliases =
[{ from, to }]`. The cook applies the texture caps per source (keyed in the cache). A named profile's pak applies the triangle
ceiling (the finest LOD of the mesh with the most triangles at its current level drops until the total fits; never a last
LOD) and the variant picks, and writes `diet-report.json` beside the pak (`assets.diet_report`). Without a diet table
nothing changes.

`ship_check` (shipping builds, every platform) fails a package that contains a **stray pak** (any `.fpak` other than
`content/base.fpak`), **editor content** (anything under `editor/` or `.regia/`, `*.editor.ron`, `*.autosave[.ron]`), or the
**agent server**, the editor or the dev asset watcher in the binary (desktop: byte markers in the staged binary; an
explicit `agent` / `dev-assets` / `editor` feature on `regia` in the game's `Cargo.toml`). The binary-marker and
`Cargo.toml` feature findings fail a named build profile and only warn on the plain `shipping` profile (ADR-604: games on
`regia`'s default features shipped that way before profiles existed). `allow_agent = true` on a named
profile permits the agent server for playtest builds. A game that links `regia` with its default features links the agent
server, so shipping games use `default-features = false` (see ADR for build profiles).

Every package also ships the cooked shader-permutation list as `content/permutations.json` beside the paks (ADR-2026,
`docs/formats/permutations.md`), and a profile over its permutation budget fails a shipping package.

### Boot movies
An optional `[boot]` table lists startup movies (spec 50 § 2.7, ADR-2410); absent means none, and the keys are additive
(no manifest version bump). `regia_framework::boot_movies::BootMoviesPlugin` reads it:
```toml
[boot]
movies = ["movies/studio.video.ron", "movies/intro.webm"]  # project paths, played in order before the first level
skippable_after = 1.0                                      # seconds of each movie before skip_video works
```

### Shipping-binary checks
Shipping builds pass `--remap-path-prefix` for `$HOME`, the cargo home, the workspace and the target
dir (as one `--config target.<triple>.rustflags=[…]`, which cargo joins with the config files' and
cargo-xwin's / cargo-zigbuild's flags). A plain `cargo build` gets the same home-directory remap from
`.cargo/remap-rustc` (ADR-10606) unless that prefix is already on the rustc command. Shipping builds bake `REGIA_GIT_HASH` / `REGIA_BUILD_VERSION` /
`REGIA_BUILD_PROFILE` (crash reports). After staging, `regia package` fails the package when the
binary contains the build machine's workspace, home or cargo-home path, or the dev asset watcher
(`dev-assets`; `regia_render::shader_reload::engine_shader_dir` is `None` without that feature, so no
source path is embedded). Linux additionally checks the glibc floor (the newest `GLIBC_x.y` in the
binary's version-needed table, read from the ELF bytes since ADR-8835, must be ≤ the floor) and reports `NEEDED` libraries the Steam runtime lacks (ADR-148).
Windows additionally reads the staged exe's PE header (`Subsystem` of the optional header): a console
program (`IMAGE_SUBSYSTEM_WINDOWS_CUI`) warns on the plain `shipping` profile and fails a named build
profile, because Windows opens a console window beside the game (ADR-2306). The templates' launchers,
the quick app and the net client carry
`#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]`; the dedicated server
stays a console program.

### Linux
`dist/linux/<Name>/{<name> (binary), content/*.fpak, lib/ (none expected), <name>.desktop, icon.png}` →
tar.gz. Shipping packages are linked against **glibc 2.31**, the baseline of Steam Linux Runtime 3.0
("sniper", Debian 11, which Steam and the Steam Deck use for native Linux games): `regia package`
builds with `cargo zigbuild --target <arch>-unknown-linux-gnu.2.31` (zig supplies the old glibc's
symbol stubs; `--glibc VERSION|host` overrides, dev packages default to `host`) and links an
`$ORIGIN` rpath so `libsteam_api.so` and any bundled library load from the binary's directory. X11,
Wayland and the Vulkan loader are `dlopen`ed; ALSA, udev and D-Bus are linked and provided by the
runtime. The package is verified by running it inside the runtime (`SteamLinuxRuntime_sniper/run --
./<name>`), see the packaging guide. This replaces building inside the sniper SDK container (ADR-148):
same baseline, no container engine needed on the build machine.

**Build containers** (`--container steam-sniper|debian12`, C-26, ADR-8835, amends ADR-148): where C or
C++ dependencies must also come from the old distribution, the binary builds inside a container instead
of with cargo-zigbuild. `steam-sniper` is the Steam Linux Runtime 3.0 SDK (glibc 2.31, `CC=clang`,
`CXX=clang++`), `debian12` Debian 12 (glibc 2.36). The base image is pinned by digest; the first run
builds `localhost/regia-build-<profile>:<rustc>-<digest12>` from it with the host's Rust version
(`--container-image` runs a prepared image, pinned by digest or a local version tag, never `latest`).
podman, else docker (`REGIA_CONTAINER_TOOL`), is found at run time (`container_tool_missing`
otherwise). The workspace and `--container-mount` directories are mounted read-only at their host
paths (`cargo build --locked`); the target directory and cargo home are
`<target>/container/<profile>/{target,cargo-home}`. The glibc floor is the profile's; `--glibc` must
match it and `--steam` needs `steam-sniper` (`container_glibc_conflict`). Error codes are listed on the
packaging guide page.

**AppImage** (`--format appimage` or `formats = ["tar", "appimage"]`): the staged package becomes an AppDir
(`AppRun` 0755, `<slug>.desktop` with `Type`, `Name`, `Exec=<bin>`, `Icon=<slug>`, `Categories=Game;`,
`<slug>.png`, `.DirIcon`, `usr/bin/<bin>` with `content/`, `assets/` and `build_info.json` beside it) and
`appimagetool` writes `<slug>-<arch>.AppImage`. The tool comes from `REGIA_APPIMAGETOOL` or `PATH`; it is
never downloaded, and a missing tool fails before the build with `appimagetool_missing`. An icon is required
(`appimage_icon_missing`): the package's `icon.png` is `[platforms.windows] icon` when configured (the
desktop icon; a configured path that is missing fails naming it, `package_icon_missing`), else
`assets/branding/icon.png` or `assets/icon.png`.

### Windows
`dist/windows/<Name>/{<Name>.exe, content/*.fpak}` → zip. Exe icon + version info via `winresource`
(ADR-2645): every game executable crate of a template (`launcher/build.rs`, the quick crate's `build.rs`, the net game's
`client/build.rs` and `server/build.rs`, ADR-5617) has the same build script. It does nothing unless `CARGO_CFG_TARGET_OS` is `windows`. Then it embeds
a multi-size ICO (16/32/48/256, PNG-compressed entries), written from `[platforms.windows] icon` (else
`assets/branding/icon.png`, `assets/icon.png`, else a generated placeholder), and a VERSIONINFO: ProductName and
FileDescription from `[project] name`, CompanyName from `organization`, and FileVersion, ProductVersion and the fixed file
version from `[project] version`. With no resource compiler (`rc.exe`; `llvm-rc` on a cross build) it prints a cargo
warning and the build continues. `winresource`, `png` and `toml` are build-dependencies of the generated crates only.
`regia upgrade-project --write` adds the script to a game executable crate that has no build script (an edited or custom
one is never replaced). After staging, `regia package` reads the exe's resource directory (`ship_check::check_windows_resources`):
it needs `RT_GROUP_ICON` with its `RT_ICON` images and an `RT_VERSION` whose FileVersion matches `[project] version`. It
warns on dev and plain shipping packages and fails a named build profile. `#![windows_subsystem = "windows"]` in release builds
(the templates' `cfg_attr`, checked by `ship_check`; see Shipping-binary checks, ADR-2306).
Built on Windows (MSVC) in CI; cross-compiling from Linux is optional (cargo-xwin), not required.
Proton: the Windows build picks a Vulkan adapter first (`gpu_select::enumerate`; DX12 only when no
Vulkan adapter exists), and under Proton Wine's `winevulkan` forwards Vulkan to the host driver, so
DXVK (D3D9–11) is never involved and VKD3D-Proton (D3D12) only in that no-Vulkan fallback. The native
Linux depot remains the supported Linux/Deck path; Proton is the players' override.

`regia package --platform windows --sign` Authenticode-signs every shipped exe after staging and before
`build_info.json` (ADR-10416). On Windows the program is `signtool`. On Linux it is `osslsigncode` when
that program is installed. The PKCS#12 path and password come from `REGIA_WINDOWS_CERT` and
`REGIA_WINDOWS_CERT_PASSWORD`, or from `[platforms.windows]` `sign_cert` and `sign_password` (`env:VAR`
or a literal). Printed commands and errors name those variables and never the values. The signer requests
an RFC 3161 timestamp (`REGIA_WINDOWS_TIMESTAMP_URL`, else `timestamp_url`, else
`http://timestamp.digicert.com`) and then verifies the signature. signtool's summary
`Number of files successfully Verified: 0`, WinVerifyTrust `0x80096010`, or text that says the
signature did not verify is `windows_sign_verify_failed`, even when the certificate subject and
thumbprint can still be read. A chain this machine does not trust is still a signature and is
accepted with a warning. `build_info.json` records
`signer_subject` and `signer_thumbprint` (SHA-1, uppercase hexadecimal, no separators). `--sign-dry-run`
prints the sign and verify commands and does not cook. `--sign` on a platform other than Windows fails
with `windows_sign_platform` before the cook. A missing path or password fails with
`windows_sign_cert_missing`. A server package signs the server exe, `regia-lobby-hub.exe` and, with
`--with-relay`, `regia-relay.exe`.

### macOS (Apple Silicon; ADR-8821, ADR-8827)
Built on a Mac only: any other host gets `package_needs_macos_host` before the cook (the Apple SDK the
link needs is licensed for Apple hardware, ADR-8821 item 6). `--dry-run` and `--sign-dry-run` run anywhere.
1. `cargo build --profile <p> --target aarch64-apple-darwin -p <game>` with `MACOSX_DEPLOYMENT_TARGET=13.0`
   in that call's environment (never a root `.cargo/config.toml`). arm64 only: no Intel build, no universal
   binary, no Rosetta claim. Shipping: `dsymutil` keeps `symbols/<exe>.dSYM` beside the package and
   `strip -S -x` strips the staged copy; the build-machine-string and feature checks run as on Windows.
2. The flat staging a Linux package has (binary, `content/*.fpak`, `assets/`, notices, `sbom.json`,
   `build_info.json` with `macos_min` and `signature: "adhoc"`) passes the hygiene check, then moves into
   `<Name>.app`: `Contents/MacOS/<exe>` (nothing else: codesign treats every file there as code),
   `Contents/Resources/{content, assets, AppIcon.icns, build_info.json, notices, sbom.json}`,
   `Contents/Info.plist`, `Contents/PkgInfo`. The runtime reads shipped files from `Contents/Resources`
   when its executable sits in a bundle's `Contents/MacOS` (`regia_core::package_dir`).
3. `Info.plist` is an XML plist written in Rust, keys sorted, values escaped (control characters refused):
   `CFBundleIdentifier` (manifest id, `_` → `-`), `CFBundleShortVersionString` (the numeric
   `major.minor.patch` prefix of the version), `CFBundleVersion` (`build_number`), `CFBundleExecutable`,
   `CFBundleName`/`CFBundleDisplayName`, `CFBundleIconFile` (`AppIcon.icns`), `CFBundlePackageType` `APPL`,
   `LSMinimumSystemVersion` `13.0`, `NSHighResolutionCapable`, `LSApplicationCategoryType`
   `public.app-category.games`, `NSLocalNetworkUsageDescription` (always: macOS 15 and later refuse a LAN
   broadcast or a LAN host with `EHOSTUNREACH` until the player allows Local Network access, and ask with
   this text; ADR-10942), and `NSMicrophoneUsageDescription` only when the game's `Cargo.toml` turns
   on `regia`'s `voice-net` or `voice-opus` feature.
4. `AppIcon.icns` is written in Rust from the project PNG (`[platforms.macos] icon`, then
   `assets/branding/icon.png`, `assets/icon.png`, else a placeholder): PNG entries `icp4`, `icp5`, `ic11`,
   `ic12`, `ic07`, `ic13`, `ic08`, `ic14`, `ic09`, `ic10` (16 to 1024 px).
5. Signed last, ad-hoc: `xattr -cr <app>` (codesign refuses Finder info and resource forks), then
   `codesign --force --sign - --timestamp=none <app>` and `codesign --verify --strict`
   (arm64 executables need a signature to run; an edit after signing breaks it). The final-artifact
   hygiene receipt covers the `.app` directory; its allowance paths are bundle-relative
   (`Contents/Resources/...`).
6. `--format dmg` (default): `hdiutil create -volname <Name> -srcfolder <folder with the .app and an
   Applications link> -ov -format UDZO dist/macos/<slug>-macos.dmg`. `--format app` stops after step 5.
   Shipping then audits the image, the shipped artifact (ADR-10608): `hdiutil attach -readonly -nobrowse
   -noautoopen -quiet -mountpoint dist/macos/<slug>-dmg-audit`, the volume root must hold exactly the
   `.app` and the `Applications` → `/Applications` link (`package_macos_dmg_layout`), the
   build-machine-string check runs on `Contents/MacOS/<exe>` inside the image, and the `.app` in the image
   gets the final-artifact audit plus the host-string gate; the receipt `<slug>-macos.dmg.hygiene-receipt.json`
   (`artifact_kind` `dmg`) binds the image's BLAKE3 and size. The volume is detached (`-force` on a refusal)
   whatever the audit found; a dev package only removes a stale receipt.
7. Developer ID signing waits for the Apple account (ADR-8821 item 4). The hook is in place:
   `sign_identity`, `notarize` and `notary_profile` (`env:VAR` references only) drive `--sign-dry-run`, which
   prints `codesign --force --options runtime --timestamp --sign <id>`, verify, the disk image, its
   signature, `xcrun notarytool submit --keychain-profile <profile> --wait` and `xcrun stapler staple`.
   Until that lands, users approve the app once in System Settings > Privacy & Security
   (`book/user-guide/macos.md`).
The dedicated server is not packaged for macOS (`server_platform_unsupported`, spec 76 § 3).

### Android
1. `cargo ndk -t arm64-v8a [-t x86_64] --platform <min_sdk> -o build/android/app/src/main/jniLibs build --profile shipping -p android`.
2. Generate/refresh Gradle project `build/android/` from the engine's template (kept in
   `crates/regia_cli/templates/android/`): `settings.gradle.kts`, `app/build.gradle.kts` (AGP version
   pinned, `androidx.games:games-activity` dependency matching the `android-activity` crate's
   GameActivity version, `noCompress += "fpak"`), `AndroidManifest.xml` (activity
   `com.google.androidgamesdk.GameActivity` subclass `RegiaActivity` — a ~10-line Java/Kotlin file,
   the only non-Rust code), icons (`[platforms.android] icon` → `res/mipmap-mdpi/ic_launcher.png`,
   `adaptive_icon_foreground` → `ic_launcher_foreground.png`; without the keys the conventional
   `assets/branding/` locations are scanned, and a configured path that is missing fails the
   package naming it, `android_icon_missing`), orientation,
   permissions, `android:hasCode` as needed, `appCategory="game"`, `isGame="true"`.
3. Copy paks and `permutations.json` into `app/src/main/assets/content/`.
4. `./gradlew assembleRelease` (APK) or `bundleRelease` (AAB), signing from env-provided keystore;
   debug keystore for dev builds.
5. `regia install-android`: `adb install -r`, `adb shell am start`, stream `adb logcat` filtered by pid.

Pinned in the template (ADR-013; `asset-delivery` 2.2.2 joins them for projects with store asset packs, ADR-1876): AGP 8.13.2, Gradle 8.14.3, `games-activity` 4.4.0, `appcompat` 1.7.0, Kotlin
BOM 1.8.22. No Gradle wrapper jar is committed; the CLI finds Gradle as `REGIA_GRADLE` → `gradle` on PATH →
a cached distribution (≥ 8.13). M1 builds debug APKs only (`assembleDebug`, AGP debug keystore); every
manifest gets the engine permissions (`VIBRATE`) plus the project's.

`regia doctor --platform android` verifies: rustup + targets (`aarch64-linux-android`,
`x86_64-linux-android`), `cargo-ndk`, `ANDROID_HOME` with platform + build-tools, NDK r27+ (`ANDROID_NDK_HOME`),
JDK 17, `adb` reachable.

### iOS (test bring-up, ADR-10442)
`regia package --platform ios` (the `.app`, `Info.plist`, signing modes, `.ipa`) and `regia install-ios`: `specs/140-ios.md` § 5.

### Engine test bundles (`cargo xtask dist`, ADR-868)
Repository tooling, not a game package: `cargo xtask dist --target windows|deck` bundles engine binaries
(default `vfx_lab`) for a Windows PC or a Steam Deck without a Rust toolchain there.
- Layout: `target/dist/<target>/regia-<target>-<version>/{<bins>, licenses/{LICENSE, THIRD_PARTY_NOTICES.md},
  content/pipelines/*.fpc (optional), README.txt, dist-manifest.json}`, plus a stored zip (Windows) or ustar tar
  (Deck) of that folder, and `symbols/<crate>.pdb` beside it.
- Build: Windows uses cargo-xwin off Windows and cargo on Windows. The Deck uses
  `cargo zigbuild --target x86_64-unknown-linux-gnu.2.31` and runs on Linux only.
- `dist-manifest.json` (schema 1) lists every file with its size, BLAKE3 hash and mode, the binary checks and the
  run-time folders (user, logs, crash dumps, cache, pipeline cache, shipped pipeline caches).
- Binary checks: a Windows exe's PE imports must be Windows DLLs, the Visual C++ runtime (reported), `vulkan-1.dll`
  or bundled DLLs. A Deck binary's glibc must be at most 2.31; libraries outside the Steam runtime are reported.
- `--dry-run` plans without writing, and `--verify` checks a folder or archive against its manifest.

The MSVC PDB carries the crate name: cargo replaces hyphens with underscores, so `my-game.exe` has `my_game.pdb`.
Both `regia package` and `dist` look for that name first.

## 5. Crash reporting (Tier 1 minimum)
- Panic hook writes `logs://crash-<timestamp>.txt` (panic message, backtrace, build_info, OS info, last
  200 log lines). On next launch, the game can query `regia_platform::crash::pending()` to show or
  send the pending reports. Sending is **opt-in crash and match-log upload (off by default)**: the
  `regia_crash` reporter (`regia::crash`, umbrella `crash` feature) POSTs pending crash reports and
  a game-provided match log to a configured endpoint only when the game sets an endpoint and gives
  consent. Production endpoints are `https://`, enabled by `regia_crash`'s `tls` feature (ureq +
  rustls); without it only `http://` works and `https://` is refused.
- Desktop native crash minidumps: Tier 2.
- Symbolication: Linux `symbols/<name>.debug`, Windows `symbols/<name>.pdb`, Android
  `symbols/<abi>/lib<name>.so` + `symbols.json` (§ 4 Common steps); see the packaging guide.

## 6. Acceptance (M16)
- From a clean clone, CI produces: Linux tar.gz, Windows zip (built and smoke-tested in the owner's
  Windows VM, `06` § 8), Android APK + AAB
  for `samples/sim_bridge` (repeated for `samples/third_person` in M20), each launching and running a
  60-second automated smoke test (scripted
  input playback) with zero errors in the log. Android smoke test on emulator (x86_64) in CI plus a
  manual run on the physical reference device recorded in progress.md.
- Shipping build sizes recorded; Android APK for the sample < 150 MB.

### Configurable package hygiene (ADR-8062, C-09)

Every profile validates the optional `[package_hygiene]` table in `Regia.toml` through a
bounded, redacting reader before general manifest decoding. Shipping builds enforce it on
staged desktop/server packages and Android assets, native
libraries and AAB asset packs before archiving. The table configures literal strings,
Rust regex patterns, word/substring/regex deny terms, reviewed rule/path exceptions and
resource limits. Secret signatures are enabled by default. Dev builds retain developer
strings. `regia package --platform P --audit-dir DIR --json` audits an extracted directory
without building or writing, for any profile. `agent.package {audit_dir, confirm: true}`
is the same operation with a project-relative path and the existing job/permission rules.
The [agent guide](../../book/agents/package-hygiene.md) specifies every field, default,
matching rule, finding and error. Configurable rules may use explicit ids. An allowance
stores the BLAKE3 digest of the rule it was reviewed against, so reordering rules does not
move the waiver and a changed body becomes finding `allowance_obsolete`. Legacy positional
lists still load; `Policy::migrated` freezes their current index into those ids and does not
retarget a digest onto a different row. `hygiene.policy_digest` is the effective policy
digest and contains no rule text. `Policy::effective` is the same model for a later editor
policy job. The public Rust surface lives in `regia_cli::package_hygiene`. This is project
configuration, not a frozen content format under specs/12 § 4a, so it does not take the v0.6
format bump. Defaults are unchanged: empty project rules, secret signatures on, email
scanning off. No frozen runtime or cooked-content schema changes.

### Audit memory budget (ADR-8244)

The same table also sets `max_memory_bytes`, `scan_window_bytes`, `max_matcher_bytes` and
`max_work`. Literals and bounded patterns stream through a window whose overlap is one byte
shorter than the widest streamed pattern, so a match that crosses a window edge keeps the
offset of a contiguous scan. Unbounded patterns, including the default secret signatures, run
on the whole input when it fits in `max_memory_bytes` and otherwise fail closed with
`incomplete_reason` `unbounded_regex`; they are not split. Matcher cost is reserved before
each rule is compiled and a rule past `max_matcher_bytes` is not compiled. A mapped pak is
not charged. An owned pak buffer and a decoded entry are not retained together past the
memory budget. A declared entry larger than that budget fails before decompression. A file
whose size or modification time changes during the audit fails closed. Reports carry
`complete`, `incomplete_reason`, `limits`, `peak_memory_bytes` and `work`. A finished scan
with findings is a policy failure (`complete` true). `complete` false means the audit did
not check every selected byte. Project Settings reads and writes the six ceilings without
rewriting the rest of `[package_hygiene]`. No frozen format changes.

### Packaged startup configuration (v0.5.1, ADR-7893)

`build_info.json` carries the selected platform's optional `render_profile` and the project's
optional `[boot]` object. Desktop reads it beside the executable, independently of the current
working directory; Android reads it from the APK assets root. The exact render preset is applied
before Startup: player settings > package > saved or first-launch Auto > runtime default.
Explicit Auto-detect replaces it for this launch. Package defaults are never persisted as player
settings. Explicit BootMovies/plugin config wins over a loose manifest, then packaged boot data;
an empty loose list disables the packaged list. Invalid metadata warns without blocking startup.
The existing profile/quality/boot agent status methods report the configuration origin. This is
an additive build-report change (ADR-1594), not a frozen asset format change.

### Engine licence notice and credit (ADR-10225)

Every package (Linux, Windows, Android, dedicated server) carries, beside `THIRD_PARTY_NOTICES.md`:
`REGIA-ENGINE-NOTICE.txt` (the MPL-2.0 notice, the engine version and the engine source location, MPL § 3.2:
`[package] engine_source_url`, else the engine's setting, the public repository
`https://github.com/Regia-Engine/Regia-Engine` (ADR-10254); a `shipping` package warns while a project still sets the
old placeholder `<release host>`, the "not set" value), `REGIA-ENGINE-LICENSE.txt` (the MPL text) and
`CREDITS.txt` (the project's own `CREDITS.txt`, then "Made with Regia Engine" unless `--no-engine-credit` or
`[package] engine_credit = false`). The credit is a default, not a licence condition; the notice and the licence
text are always written. The engine's `LICENSE` is not copied as such; a game workspace's own `LICENSE.md` is.

### Stage preparation (ADR-8427, C-10)

Shipping preparation, before the content audit, rewrites absolute build paths in text
assets (`.json`, `.ron`, `.gltf`, `.txt`), drops internal notes under `content` unless
`[package] legal_notices` keeps them, rejects files outside `[package] stage_allow` when
that key is set, and refuses a shipped binary that carries `regia-dev-feature`,
`regia-cheat-hook`, or accepts `--regia-dev-probe` / `--regia-cheat-probe`. `[package_hygiene]
path_scrub` is `rewrite` (default), `reject` or `off`. Binary files are not rewritten.
`--audit-dir` reports the same rule IDs and does not write, delete or execute. Dev
packages skip preparation and the content audit. Rule IDs: `build_path`, `dev_flag`,
`stage_allow`, `internal_notes`. Completed rewrites and drops are report `actions`.

### Executable host-string gate (ADR-10354)

Every staged executable (detected by magic: ELF, PE, Mach-O, WebAssembly) is scanned for
private build-machine strings: the build machines' host names, the user and directory roots of
this network (`/home/`, `/media/`, `/srv/`, `/models/`), LAN addresses (`192.168.`) and
tailnet names. A hit is rule `host_string` (source `content`, the binary's byte offset;
never the matched text or a filename that could itself carry a host). The source of every
hit is removed instead where possible: engine data files name no private host, the
workspace's `.cargo/config.toml` remaps build-machine directory roots out of `file!()` and
panic locations. rustc does not remap `env!` values, so runtime code resolves the sample
directory when the program runs (ADR-10606) instead of embedding it. A plain `cargo build`
runs `.cargo/remap-rustc`, which appends the build account's home directory mapped to
`/builder` unless that prefix is already present (`regia package` passes it, then more
specific prefixes that stay last). Reviewed false positives are exact `[[allow]]` entries (staged path,
exact printable run, reason) in a TOML file named by the optional `[package]
host_strings_allow` key of `Regia.toml` (project-relative; no default exceptions). The
standalone check over any built executable is
`regia_cli::package_hygiene::check_executable_strings`, run by `cargo xtask host-strings`
(default: the release `hello_window` sample, built on demand; CI runs it).

The same gate reads every Mach-O's symbol table (thin, or each slice of a universal file): the
linker's debug map, `N_OSO` stabs that name every object file and archive member by absolute
path (the builder's home under any account name; `--remap-path-prefix` does not reach them), is
rule `debug_map` at the first entry's offset, and no `host_strings_allow` entry waives it
(ADR-12065). `regia package --platform macos|ios --profile shipping` runs `dsymutil` on the cargo
output first (the `.dSYM` under `symbols/` needs the map), then `strip -S -x` on the staged copy,
so its executables have none. The engine's macOS release builds set
`CARGO_PROFILE_RELEASE_STRIP=debuginfo` (not `[profile.release] strip`, which on Windows MSVC
would drop the PDB); `cargo xtask host-strings` builds its default sample that way on a Mac.

Projects created by `regia new` and by the editor's project scaffold ship those same
directory-root remaps in `.cargo/config.toml` (ADR-10370). The creator appends
`--remap-path-prefix=<this machine's home>=/builder` as the last `rustflags` entry of
every target. rustc applies the last matching prefix, so the account name under a
generic root does not survive a plain `cargo build`. Copying a template without
`regia new` does not add that last line. `RUSTFLAGS` still replaces the config flags.
`env!` values are still not remapped: runtime code reads `CARGO_MANIFEST_DIR` from
the environment (or the layout around the executable) instead of
`env!("CARGO_MANIFEST_DIR")`.

### Package parity (ADR-8428, C-12)

`regia package parity` diffs a dev access trace and a package access trace
along one scripted path (`--script`, or two already written traces). Exit 1
means a dev open is missing from the package. Never-touched package files and
cooked equivalents are reported; cooked equivalents count as present. Drift
is reported and fails only with `--strict-drift`. `--classify` reports how a
traced process touched files in an extracted tree. The agent method is
`package.parity`. No frozen format changes.

### Named-profile dependency integrity (ADR-8360, CT-24)

A profile's `exclude` still stops traversal, but excluding a required cooked dependency now
fails shipping with `content_dependency_missing` and its root-to-edge path. The existing
`optional_references` registry tag can identify a known target as deliberately optional.
Both registry edges and cooked-header edges are checked; missing cooked files and unknown IDs
are distinct diagnostics. A corrupt registry is `content_registry_invalid`, even with cook
validation `Off` or `Warn`. This adds no profile keys or frozen-format fields.
### Editor policy workflow (ADR-8399)

Project Settings and `editor.package_hygiene_set` share one commit. The patch may replace
`rules`, replace `allow` (JSON key `allowances`), set the positive integer ceilings
including `max_entries` and `max_findings`, and set `scan_names`, `scan_secrets` and
`scan_emails`. Those flags are the target policy. There is no new TOML key: `Policy`
denies unknown fields. Validation runs before the write. An invalid or duplicate rule id,
an allowance without a reason and a relative scope, or a ceiling that puts the scan window
above the memory budget leaves the file bytes unchanged. A successful save preserves keys
the patch does not model and records undo. `save: false` previews and does not record undo.
The editor fills each allowance `definition` with the ADR-8247 digest and does not link
`regia_cli` or scan file bytes itself.

`editor.package_hygiene_audit` starts `regia package --audit-dir` on a project-relative
directory through the existing job service (`hygiene_audit:<n>`). It requires `confirm: true`
and the build permission, does not build a package, and does not publish a staging folder.
Cancel drops the generation so a late process cannot publish a clean result. Status copies
at most 128 scrubbed findings into Problems (opaque `location_id`, rule id, source, offset).
`receipt.status` is `absent` unless the CLI JSON already carries a receipt object under
`receipt`, `hygiene.receipt`, `report.receipt` or `report.hygiene.receipt`. A staging result
is not a final-artifact receipt. The first Done status of a generation emits one
`hygiene_review` host event for `play.wait_until` and `play.expect`. No frozen format
changes, and the defaults are unchanged.

### Final-artifact audit and receipts (ADR-8348, CT-16)

After the archive (or dir format) is produced, a shipping package audits the generated
artifact itself: ZIP/APK/AAB, tar, tar.gz and nested `.fpak` containers are read in place up
to `max_container_depth` (default 3), with the same entry, byte, memory and work budgets,
and nothing is extracted. The chunk files of a web page pack are joined and read as the file they
split (ADR-17446). Duplicate and traversal names, corrupt or ambiguous records and
over-limit content fail closed; encrypted entries and unsupported containers are listed as
uninspected and refused under `strict_containers = true`. A pass writes
`<artifact>.hygiene-receipt.json` beside the artifact (schema `regia.package_hygiene.receipt`
version 1), bound to the artifact's BLAKE3, the policy digest, the container settings and the
tool version; the artifact itself is never modified. `regia package --json` reports it as
`final_audit`. `regia package --audit-artifact FILE [--verify-receipt RECEIPT]` and
`agent.package {audit_artifact}` audit or verify without building or writing. The receipt is a
tool output, not a frozen content format.

### Crash and package proof extensions (ADR-11298)

`regia logs crash-triage` and `logs.triage {mode: "crashes"}` classify and group supplied
crash bundles by normalized project frame, panic kind and build version. `package.parity`
adds read-only `pixels` and `player` modes. `regia package parity --pixels` can capture six
camera stills and one chase still through a game-specific agent call plan, and compare
mean absolute RGB error / 255 against 0.03. Optional Linux syscall tracing observes opens
outside AssetServer without a preload library. Every forbidden literal absent from the
provided dev binary is reported as a dead rule and fails the player proof. Contracts,
limits and platform requirements: `book/agents/crash-triage.md`, `book/agents/package-parity.md`.

## 7. Launch, load and install-size measuring (ADR-16385)

Status: proposed, not built. Lane SPEEDBARS.

Regia records editor start-up in rounds (`docs/perf-log.md` "Start-up and editor launch": warm launch to first
viewport picture 2.75 s median on the `third_person` project, the build server under load), has a level-load budget with no
tool behind it (`docs/perf-budgets.md` `n150.load.sample_level`, tool gap G-01; spec 06 § 4: ≤ 1.5 s desktop, ≤ 4 s
Android), and measures the shipped game binary (`cargo xtask binary-size`, ADR-3188, a `planned` nightly row). It does
not measure launch-to-playing, does not track the editor install size, and runs none of these on a schedule. This
section adds the tools and bars. Every bar records for three releases before it fails anything, and no bar is set
from another engine's published numbers.

### 7.1 Launch to playing

- **Editor flags.** `regia editor --project P --play-on-start [--exit-after-play-frames N]` opens the project's
  default level, starts play once the level is loaded, and exits N play frames after the first presented play frame
  (default 1), saving nothing. With `--timing-stamp PATH` it writes:

```json
{"format": "launch-timing", "version": 1, "process_start_unix_ms": 0, "window_shown_ms": 0,
 "level_loaded_ms": 0, "play_started_ms": 0, "first_play_present_ms": 0,
 "binary": "<path>", "binary_hash": "<blake3>", "project": "<path>", "gpu": "<adapter name>", "cold": false}
```

  `process_start_unix_ms` is the OS's process start time (Linux `/proc/self/stat` start time; Windows
  `GetProcessTimes`; macOS `proc_pidinfo`), so time before `main` counts. The other fields are milliseconds after it,
  from a monotonic clock. The stamp is a measuring output, never read by the engine.
- **Tool.** `cargo xtask launch-to-play [--project P] [--runs 7] [--cold] [--json] [--check]` runs the editor `runs + 1`
  times (the first run warms the caches and is dropped), reads the stamps and reports the median and min-max of each
  interval. `--cold` evicts the binary, its libraries and the project tree from the page cache before each run
  (`posix_fadvise(POSIX_FADV_DONTNEED)` on every file, no root needed) and empties the engine pipeline cache and the
  driver shader cache directories it knows; on Windows and macOS, where unprivileged eviction is not available, it
  reports `cold_unavailable` and records nothing.
- **Bar (proposed).** Warm launch to first presented play frame, `third_person` template, median of 7: ≤ 3.0 s on the
  the test machine 5080 and on the test Mac. Cold: recorded only. Starting point: the 2.75 s warm launch to first viewport
  recorded above plus spec 19's play-start budget. The bar is checked against `docs/ci/launch-baseline.toml` (one row per
  host and GPU) only after three releases of records.

### 7.2 Level load

- The showcase stamp gains `level_load_wall_ms` (monotonic clock, from the load request to the first frame with every
  streamed cell of the start region resident), beside the existing fixed-step counts. It is kept out of every
  determinism hash and golden.
- `cargo xtask level-load [--level L] [--runs 7] [--json] [--check]` loads the reference level with rendering on (load includes GPU
  uploads, so a no-render run would under-count) and reports the median. This closes tool
  gap G-01; `docs/perf-budgets.md` `n150.load.sample_level` gets its tool column.
- **Bar.** The existing spec 06 § 4 values: ≤ 1.5 s desktop, ≤ 4 s Android (the TEST Pixel 9 Pro). Hosts: the test machine,
  the test Mac, the TEST Pixel 9 Pro through its device lane.

### 7.3 Install size

- `cargo xtask dist-size [--target T] [--json] [--check] [--update]` builds the editor plus engine distribution
  archive the release job builds, then reports the archive bytes, the unpacked install-tree bytes, and the 20 largest
  files. Budgets live in `docs/ci/dist-size.toml` (`format_version = 1`, the same row shape and tolerance rules as
  `docs/ci/size-budgets.toml`; registered the way that file is).
- **Bar.** Per target (Linux, Windows; macOS on the Mac): the recorded size + 5 % per release, plus an absolute ceiling
  set from the first recording and changed only with an ADR. The shipped game keeps ADR-3188's budgets and 3 %
  tolerance.
- `cargo xtask binary-size --check` moves from `planned` to an active row in `docs/ci/nightly-jobs.toml`, and
  `dist-size --check` joins it, both on the build server CPU leg (Linux) and mini-windows (Windows).

### 7.4 Formats, guide, tests

**Frozen format impact.** None of the frozen content formats change. `launch-timing` v1 and `docs/ci/dist-size.toml`
v1 are new measuring and CI files; if `cargo xtask check-formats` tracks CI files the lane registers both with their
sample hashes. The showcase stamp gains an optional field (`#[serde(default)]`); if the stamp is a versioned format the
lane bumps it under spec 12 § 4a.

**Guide pages.** `book/agents/startup-idle.md` gains `launch-to-play` and the stamp; `book/user-guide/binary-size.md`
gains `dist-size`; `book/agents/perf-budgets.md` links `level-load` from the G-01 row. COVERAGE rows for the new
editor flags.

**Tests and acceptance.**

1. Unit: the stamp parser and the median/min-max code on fixed inputs; `--cold` on a temp tree evicts every file (read
   back with `mincore` shows none resident).
2. Integration: `regia editor --play-on-start --exit-after-play-frames 1 --timing-stamp` on the `third_person`
   template exits 0 and writes a stamp whose intervals are in order.
3. Recording: the lane runs `launch-to-play --runs 7` on the test machine and on the test Mac, `level-load --runs 7` on the
   the test machine, and `dist-size` on Linux, and records the numbers and hosts in `docs/perf-log.md`.
4. Nightly: both size rows run once on the nightly hosts and report green against the first recording.

**Effort.** One lane, 5–7 h calendar on one work sessions, plus runs on the test machine (about 1 h), mini-windows (about 1 h
for the Windows dist build) and the test Mac (about 1 h, owed as a Mac check if the Mac is away): editor flags and stamp
2 h, the three xtask commands 2 h, tests and the nightly rows 1 h, the rest runs and build waits.

## 8. Release trust chain and updates (ADR-15344)

One trust chain covers the engine and editor binaries and the games built with them. Nothing is unpacked or swapped
before its signature and its hash check pass, and every swap keeps the version it replaced.

### 8.1 What a release publishes

Every engine release publishes, next to its archives (`regia-<tag>-linux-x86_64.tar.gz`,
`regia-<tag>-windows-x64.zip`, `regia-<tag>-macos-arm64.dmg`):
- `SHA256SUMS`: one GNU `sha256sum` line per asset, `<64 lowercase hex>  <name>` (a `*` binary marker is accepted).
- `SHA256SUMS.minisig`: a minisign signature of `SHA256SUMS` in the prehashed mode (Ed25519 over the BLAKE2b-512 of
  the file, plus a global signature over the signature and its trusted comment). The legacy non-prehashed mode is
  refused.

The signer key is pinned in the engine (`regia_cli::commands::engine_update::PINNED_RELEASE_KEYS`): at most two keys,
so a rotation can publish under the new key while builds that pin only the old key are retired. The key is chosen by
its minisign key id. A signature whose id is not pinned is `wrong_signer`. A signature that names a pinned id but
does not verify under it is `bad_signature`.

**Maintainer step.** Generating and keeping the private key is the release owner's job and is never done by the engine,
its tests or an agent. Make the key with the stock `minisign -G` on an offline machine, keep the secret key
password-protected and out of every repository, sign each release with `minisign -Sm SHA256SUMS`, and put the public
key line into `PINNED_RELEASE_KEYS` through a reviewed change. `book/user-guide/release-signing.md` is the checklist.
Until a key is pinned, every update needs `--trust-key`. Tests sign with a throwaway key made from a fixed seed
(`regia_update::sums::test_signer`, feature `test-support`).

### 8.2 Verify before anything changes

`regia_update::sums::verify(sums, signature, signers)`:
1. Bounds: `SHA256SUMS` ≤ 1 MiB, the signature ≤ 4 KiB, at most 4096 lines, at most two signers.
2. Reads the key id from the signature and picks the pinned signer with that id.
3. Checks the signature and the global signature. Only then is a single line of `SHA256SUMS` parsed.
4. Parses strictly. Each line is UTF-8, CRLF is tolerated and blank lines are skipped. The name is one plain file
   name that every host accepts (no separator, no `..`, no Windows-reserved character, no control character, no
   trailing dot or space, at most 255 bytes). A malformed, unsafe or repeated name refuses the whole file
   (`bad_sums`).

`SignedSums::check_file(name, path)` streams the file's SHA-256 and compares it with the signed line. A changed file
and a cut-short download both fail as `hash_mismatch`. A name the file does not list is `not_listed`.

### 8.3 Atomic swap with rollback (`regia_update::replace`)

On Windows `Replacer::new` and `Install::new` turn `root` into its verbatim form (`\\?\C:\...`) once, and every path
of the check, the staging, the swap and the rollback is derived from that form. An install path longer than
`MAX_PATH`, or one with a name the plain form would normalize, is therefore written where it was checked (ADR-16830).
Files are read through `regia_core::regular_file`, so a pipe or a device in the place of a file is an error and not a
wait.

`Replacer::new(root, work_dir)` replaces named files in `root` and uses `root/<work_dir>/` (the engine uses
`.regia-update/`) for `incoming/`, `previous/`, `pending/`, `failed/` and the `journal.json`, `previous.json` and
`pending.json` records.
1. **Stage**: each new file is copied to `incoming/<name>.part`, synced, re-hashed against the expected SHA-256
   (a mismatch stops here with nothing in `root` touched), marked executable where asked, then renamed into place.
2. **Journal**: `journal.json` is written and synced before the first rename. A run that is cut off is undone by the
   next `Replacer` call (`recover`). A damaged journal is set aside as `journal.json.bad` and reported, never guessed at.
3. **Swap per file**:
   - Unix: hard-link the live file into `previous/`, then rename the staged copy over the live name. The live name
     is never missing, and a running binary keeps its inode.
   - Windows: rename the live file into `previous/` (Windows allows that for a running image), then rename the
     staged copy onto the now free name. A file still at the live name is never renamed onto or written over.
     When the move aside is refused (sharing violation or access denied: another process holds the file open
     without delete sharing), the staged copy moves to `pending/` and is recorded in `pending.json`.
     `apply_pending` re-hashes and swaps it at a later start (`regia update --apply-pending`).
   - Any other failure undoes the files already swapped and reports `swap_failed`, or `swap_failed_unrecovered`
     when the undo itself fails.
4. **Keep**: `previous.json` records the versions (`from`, `to`) and, per file, whether an old copy existed and
   whether the new one is still scheduled. `roll_back` moves each new file to `failed/` and the kept one back (a file
   that was new is removed, a still-scheduled copy is dropped) and then deletes the record, so a second rollback is
   `no_previous`. The next update replaces the kept version. Old Windows images in `previous/` are deleted then,
   once nothing runs them.

The Windows rules are a pure function of the host kind (`plan`, `when_refused`). `Replacer::with_host(Host::Windows)`
runs them on any machine, and the unit tests cover a running binary, a refused move aside and its later apply, a
failure part way and a cut-off swap on both host kinds.

### 8.4 `regia update` for the engine

`regia update --from DIR` verifies `DIR/SHA256SUMS` and its signature, then picks the archive. That is `--artifact
NAME`, or else the one entry ending `-linux-x86_64.tar.gz` (Linux x86-64) or `-windows-x64.zip` (Windows x86-64).
`--verify-only` stops after the hash check and writes nothing. Otherwise the archive is first copied into the work
folder and that copy is hashed, so the file that passed the check is the file unpacked. It is unpacked with the safe
unpacker (`regia_update::archive`) into the work folder, and `regia` and `regia-editor` (with the platform's
executable suffix, at the top of the archive or in its one top folder) are swapped into the folder of the running
`regia` (`--install-dir` overrides it). `--rollback` puts the kept version back. With no flag, `regia update` prints
the kept version, anything scheduled and whether a key is pinned. `--json` prints one object (`ok`, or `ok: false`
with `error: {code, message}`) and shows the install folder in its plain spelling. A device name as `--install-dir` is
`bad_install_dir`. The codes are listed in `book/agents/engine-update.md`. macOS installs from the
`.dmg` and does not update an app bundle in place: `regia update --from DIR --artifact <name>.dmg --verify-only`
checks a downloaded dmg.

### 8.5 Exported games

A game's self-updater (`regia_update::Install`, ADR-14442, ADR-14850) uses the same order with its own trust root.
The game pins one or two Ed25519 keys and a signing context (`Trust`). The release manifest is verified before it is
parsed. `Http::download` checks the size and SHA-256 that the signed manifest names before it returns. The archive
is unpacked into staging. The journaled swap keeps `previous/` for rollback and marks a failed version bad. A game
release may also publish a signed `SHA256SUMS` for players who download by hand. `regia update --from DIR
--verify-only --trust-key <the game's minisign key> --artifact <archive>` checks it. The engine
path reads a folder the user downloaded: over the network the engine reads only the signed list (`regia update
--check-url`, § 10.3), never an archive.

## 9. Release evidence, check states and pinned downloads (ADR-16774)

### 9.1 Release evidence

`release-scenarios.toml` (`release_scenarios = 1`) is the catalog: named release scenarios, each with the inputs it
needs pinned by SHA-256. `release-evidence.json` (format `release-evidence` v1, `docs/formats/release-evidence.md`)
lies in the release directory and records, per scenario, pass or fail, the fixtures it used and the release files it
ran against, each with its SHA-256. `regia_release_chunks::release_checksum` is the only function that computes the
digests of the manifests, the evidence and the check.

`regia release evidence record` writes a result after hashing the fixtures against the catalog and the files against
the listing. The listing is every release manifest in the directory plus `SHA256SUMS`. A result for another tag or
commit is dropped, not kept beside the new one. `regia release evidence check` refuses a release when

- a catalog scenario has no result, or a failed one;
- the evidence is for another tag or commit, or for other fixtures than the catalog pins;
- a recorded digest is not the listed digest, or the file on disk has another one;
- a listed file was in no scenario's run.

`regia release upload` runs the check before it contacts a backend. Without a catalog it says that nothing was
checked, and `--require-evidence` refuses. A publish script that uploads on its own runs
`regia release evidence check` between writing `SHA256SUMS` (§ 8.1) and its first upload. The evidence is not signed:
it binds results to files, and § 8 proves who published the files. The agent method `release.evidence` is the check.

### 9.2 Doctor check states

A `regia doctor` check that ran ends as pass (`ok`, or `warn` with advice) or `fail`. A check that could not run is
`incomplete`, with its own tag in the text (`????`), its own status and list in the JSON, and exit code 3 when nothing
failed. It is never counted as a pass. A check the asked platforms do not need carries `required: false` and does not
decide the outcome. Codes and exit codes: `book/agents/doctor.md`.

### 9.3 Pinned digests of build-time downloads

`crates/regia_pins/pins/native-pins.sha256` lists the SHA-256 of every file that a build script or `cargo xtask`
takes from outside the repository and then links or tests with. `cargo xtask fetch-test-assets` checks each download
and each cached file, and keeps none that differs. The build script of `regia_dlss` (feature `sdk`) checks the vendor
library before it is linked: a mismatch fails the build; an SDK version the list does not name is a build warning,
because the user supplies that SDK. A build uses no network for the check.

The list is checked against a sigstore bundle under a compiled trust root (`regia_pins::SIGNER`). The certificate
must chain to the pinned authority and have been valid for code signing at the time the pinned transparency log
recorded; the log's signature must cover this list's digest, signature and certificate; and the identity and its
issuer must be the pinned ones. A changed list, another root or a missing bundle is an error, and no file is accepted.
The check does not read the certificate transparency timestamp in the certificate or the log's inclusion proof.

**Maintainer step.** Signing needs the release owner's identity and is never done by the engine, its tests or an agent.
Until it is done `SIGNER` is `None`: the digests are enforced, the list has no signature, and `fetch-test-assets` says
so. To turn the signature check on:

1. Review the list, then sign the exact bytes of `native-pins.sha256` with a sigstore client. The bundle must be the
   JSON sigstore bundle (v0.1 to v0.3) with the signing certificate, a `hashedrekord` log entry and its signed entry
   timestamp (`inclusionPromise`). A bundle that carries only an RFC 3161 timestamp is refused.
2. Take `trusted_root.json` from the sigstore client's verified trust-root update, not from a web page.
3. Commit both beside the list, and set `SIGNER` to `PinnedSigner { trusted_root: include_str!(..), bundle:
   Some(include_str!(..)), identity: .., issuer: .. }`, where `identity` is the email address or workflow URI in the
   certificate and `issuer` is the identity provider's URL. Both become public with the signature.
4. Run `cargo test -p regia_pins`. `the_committed_list_opens_with_the_compiled_signer` checks the real bundle.

Every later change of the list needs a new bundle in the same commit, or every use of the list fails.

## 10. Program starts, CI supply and published files (ADR-16852)

### 10.1 How shipped code starts programs

- By full path. `regia_core::program::command("git")` finds the name in the absolute folders of `PATH`; relative and
  empty entries are skipped, so the current folder is never searched. `command_at` takes a path or a name from a
  setting. `system_program` gives a tool in the Windows system folder.
- Never through a script host (`sh -c`, `cmd /c`, PowerShell, a `.bat` or `.cmd` file). Arguments are passed as
  separate values.
- `cargo xtask check-process-starts` reads `crates/*/src` without tests. Rules: `bare-name`, `script-host`,
  `script-line`. `docs/ci/process-starts.toml` holds the crates that never ship and the starts that must stay, each with
  a reason. An unused row fails the check. Starts of a variable the file does not bind to a literal are counted in the
  summary line, not judged.

### 10.2 CI downloads and installer scripts

`cargo xtask check-supply` reads `.github`, `docs/ci`, `scripts` and `tools` for downloads, and also the asset, crate and
packaging folders for installer definitions. Rules:

- `unpinned-download`: a step downloads a file and does not compare it with a SHA-256 written in the same step;
- `piped-download`: a download goes straight into another program;
- `installer-script`: an installer with a script action (custom action, run section, package script), or a shell script
  written by engine code.

`docs/ci/supply.toml` holds the exceptions with reasons. Both checks run in `cargo xtask preflight` and in CI.

### 10.3 Digest-named files and generations

**Published files.** `regia_update::published` names a file `<sha256><extension>`. `read_list` and `fetch_list` verify the
signed `SHA256SUMS` (§ 8.2), then refuse a list that gives a digest-shaped name another digest. `check_object` and
`check_folder` refuse a file whose content is not the digest in its name (`name_not_digest`). A folder may hold a listed
file under either name.

**Generations.** `regia update --from DIR --generations ROOT` verifies as in § 8.4 and then:

1. takes `ROOT/lock` (a second run answers `busy`);
2. copies the archive to `ROOT/download.part` and hashes that copy;
3. unpacks it into `ROOT/generations/<sha256>.staged/`, checks that `regia` is there, and flushes files and folders;
4. renames the folder to `ROOT/generations/<sha256>/`;
5. replaces `ROOT/current.json` with one rename. This is the only switch.

A run stopped before step 5 leaves the old generation current and untouched; the next install clears the rest. After
the switch the current and the previous generation stay and older ones are removed. `--generations ROOT --rollback`
points back at the previous one. `--generations ROOT` alone reports. `current.json` (format 1) holds `current` and
`previous`, each with `id` (the SHA-256) and `name`. A launcher takes the folder from `current_dir` in the JSON report.

**The list of a release site (PROVISIONAL).** `regia update --check-url URL` fetches `URL/SHA256SUMS` and
`URL/SHA256SUMS.minisig` and verifies them. It requests nothing else and downloads no archive, because the list has no
file sizes to bound a download with. It also cannot tell an old signed list from the newest one.

The agent method `release.published_check { dir, trust_keys }` makes the checks of this section over a folder.

## 11. Command-line conventions and the gate's job image (ADR-16920)

### 11.1 Exit codes and arguments

- 0: the command did what it was asked. 1: it ran and failed. 2: the command line was refused and nothing ran.
- An unknown command or flag is refused with 2, a message on stderr and an empty stdout. No command ignores one.
- A command with more codes has a row in `regia_project_upgrade::cli_reference::COMMAND_EXIT_CODES`.

### 11.2 One console

Commands write through `regia_project_upgrade::console`, whose `println!` family replaces the standard one in the CLI. In a
normal run the text goes to the process's streams at once. `console::capture(out, err, body)` sends it to the two given
writers, and child processes started through `process::status` go there too. The tests run every command this way:
`run(args, out, err) -> ExitCode`.

Not captured: `regia editor` (it hands the process over), the protocol streams of `regia mcp` and `agent --stdio`, and
children that are started with inherited streams (the download of `regia bench`, the processes of `regia server`).

### 11.3 Completions and the command reference

`regia completions <bash|zsh|fish|powershell|elvish>` prints the script made from the parser. `cli_commands.json` is the
parser's command list (words, usage, flags) as committed data; a test fails when it differs from the parser. The agent
method `cli.commands { command? }` answers from it. `regia package parity` reads its own arguments, so its row is
written by hand and tested against what it accepts.

### 11.4 MPL sources

`cargo xtask check-mpl` fails on MPL source from another project: a file with the MPL notice text, an MPL file with a
copyright holder's name, an MPL package under `vendor/` or behind `[patch]`, and an MPL dependency without a review row in
`docs/03-workspace-and-dependencies.md` § 4f. It cannot recognize copied code whose header was removed.

### 11.5 The gate's job image

`tools/ci-runner/Containerfile` defines the environment of the gate's Linux jobs for the private farm and gate hosts: the
packages the workflows install, the pinned toolchain and the cargo tools. The base image is pinned by digest and every
download by SHA-256; `check-supply` reads container definitions and has the rule `unpinned-image`. No workflow uses the
image, it holds no runner agent and no secret, and it is left out of the public export.
