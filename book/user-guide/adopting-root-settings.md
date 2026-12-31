# Adopting the engine: root settings

<!-- index: root settings -->
<!-- index: patch_table -->
<!-- index: cxxflags_env -->

A game that builds against Regia Engine in its own Cargo workspace needs a few settings at its
build root. Cargo reads `[patch]` only from the root `Cargo.toml`, and `[env]` and rustflags only
from the `.cargo/config.toml` of the directory a build runs in, its parent directories and
`CARGO_HOME`. An engine crate therefore cannot carry these settings to a game: the game's root
does. A project made with `regia new` has all of them; a game that adds the engine to an existing
workspace usually has none.

Check a project with:

```sh
regia doctor --platform project --project <game folder>
```

A plain `regia doctor` inside a folder that holds a `Regia.toml` runs the same section after the
others. Each section below names the doctor check, what the setting does, what breaks without it
and the fix. `regia upgrade-project --write` writes the patch lines, the `[env]` lines and the
path remaps in one step and keeps a `.bak` of every file it changes; it never overwrites a value
the game set itself. Doctor reports that case as `cxxflags_differs` or `patch_table_mismatch`.

## Engine patch lines

Check: `patch_table` (codes `patch_table_missing`, `patch_table_mismatch`, `engine_sources_mixed`).

**What it does.** The engine builds against its own copies of `egui`, `egui-wgpu`, `naga`, `wgpu-hal`
and `winit`, kept in the engine's `vendor/` folder. The root `[patch.crates-io]` table points Cargo at those copies.

**What breaks without it.** Cargo takes the crates.io releases instead. The game builds, but
shaders and GPU paths the engine fixed in its copies fail or render differently. A patch from
another engine source than the engine dependencies (another folder, repository or tag) mixes two
engine versions.

**Fix.** Run `regia upgrade-project --write`, or add the lines doctor prints to the root
`Cargo.toml`. For an engine in a folder beside the game:

```toml
[patch.crates-io]
egui = { path = "../engine/vendor/egui" }
egui-wgpu = { path = "../engine/vendor/egui-wgpu" }
naga = { path = "../engine/vendor/naga" }
wgpu-hal = { path = "../engine/vendor/wgpu-hal" }
winit = { path = "../engine/vendor/winit" }
```

For an engine from git, use the same repository and the same `tag`, `branch` or `rev` as the
`regia` dependency line. List only the crates that reference has in `vendor/`; releases up to `v0.9.1` have
`naga` and `wgpu-hal` alone, and Cargo refuses a line for a crate it does not find:

```toml
[patch.crates-io]
egui = { git = "https://example.invalid/regia.git", tag = "<tag>" }
egui-wgpu = { git = "https://example.invalid/regia.git", tag = "<tag>" }
naga = { git = "https://example.invalid/regia.git", tag = "<tag>" }
wgpu-hal = { git = "https://example.invalid/regia.git", tag = "<tag>" }
winit = { git = "https://example.invalid/regia.git", tag = "<tag>" }
```

An engine from a registry ships no vendor copies, so this check is information only for it
(`engine_from_registry`).

## C++ cook flags

Check: `cxxflags_env` (codes `cxxflags_missing`, `cxxflags_differs`).

**What it does.** The cook's C++ libraries (mesh simplification, ASTC texture compression) build
through `cc`, which appends `CXXFLAGS_<target>` to every C++ crate's flags. The engine's values
turn off floating-point contraction (`-ffp-contract=off`) and undo astcenc's ISA-specific
invariance define, so every host cooks the same bytes.

**What breaks without it.** A cook on one machine can write different mesh LODs or texture blocks
than the same cook on another, so cooked content, pak hashes and determinism checks differ between
hosts.

**Fix.** Run `regia upgrade-project --write`, or add the lines doctor prints to the `[env]` table
of `.cargo/config.toml` at the game root. There is one line per target; three of the twelve are:

```toml
[env]
CXXFLAGS_x86_64_unknown_linux_gnu = "-ffp-contract=off -UASTCENC_NO_INVARIANCE"
CXXFLAGS_aarch64_unknown_linux_gnu = "-ffp-contract=off -UASTCENC_NO_INVARIANCE"
CXXFLAGS_x86_64_pc_windows_msvc = "/UASTCENC_NO_INVARIANCE"
```

A config in a parent directory or in `CARGO_HOME` counts, and the nearest file wins, as it does
for Cargo. A value that differs from the engine's fails, so correct it by hand.

A second check runs when the cook starts. `regia cook --ship` and `regia package` run a small
canary through both C++ libraries. They stop with `cxx_codegen_differs` when its hash differs
from the engine's builds, and the error message carries the same `[env]` lines. A plain
`regia cook` prints the same message as a warning. The canary is best effort: some builds without
the flags still give the same hash, so the doctor check is the main guard.

## Path remaps

Check: `path_remap` (code `path_remap_missing`).

**What it does.** `--remap-path-prefix` rustflags rewrite directory roots such as `/home` and
`/Users` to `/builder` in `file!()` paths and panic locations, in the game's code and in its
dependencies.

**What breaks without it.** A shipped binary's panic messages and crash reports carry the build
machine's directories, and the account name is part of them.

**Fix.** Run `regia upgrade-project --write`. It adds the engine's `[target.<triple>] rustflags`
remaps to `.cargo/config.toml`. A `RUSTFLAGS` variable replaces config rustflags, so a build that
sets it must list the remaps there too.

## Windows main-thread stack

Check: `windows_stack` (code `windows_stack_missing`).

**What it does.** The game binary's build script sets an 8 MiB main-thread stack on Windows, the
same size Linux gives the main thread.

**What breaks without it.** Windows gives the main thread 1 MiB, and the engine's start-up
overflows it: a debug build stops with `thread 'main' has overflowed its stack` before a window
opens. The check runs on every
host, because the setting lives in the project, wherever it is built from.

**Fix.** `regia upgrade-project --write` refreshes a template launcher's `build.rs`. A game with
its own build script adds this to `fn main()`:

<!-- ignore-reason: build-script body; it reads the CARGO_CFG_* variables Cargo sets only while running build.rs -->
```rust,ignore
if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
    match std::env::var("CARGO_CFG_TARGET_ENV").as_deref() {
        Ok("msvc") => println!("cargo:rustc-link-arg-bins=/STACK:8388608"),
        Ok("gnu") => println!("cargo:rustc-link-arg-bins=-Wl,--stack,8388608"),
        _ => {}
    }
}
```

## Feature SDKs

Check: `feature_sdks` (code `feature_sdk_missing`).

**What it does.** Some engine features build against an outside SDK or tool. Doctor reads the
`features` of the game's `regia`, `regia_steam`, `regia_dlss` and `regia_xess` dependencies, and
the `"<crate>/<feature>"` entries of the game's own `[features]`:

| Feature | Needs | Without it |
|---|---|---|
| `regia/dlss`, `regia_dlss/sdk` | `DLSS_SDK` and `VULKAN_SDK` | the build links a stub: no DLSS (warning) |
| `regia/xess`, `regia_xess/sdk` | `XESS_SDK` | the build links a stub: no XeSS (warning) |
| `regia_steam/steamworks` | `STEAM_SDK_LOCATION` | the build fails (failure) |
| `regia/media-codecs-asm` | `nasm` on `PATH` | the build fails (failure) |

**Fix.** Set the variable doctor names, for example
`export STEAM_SDK_LOCATION=<Steamworks SDK directory>`, or install `nasm`. A feature the game does
not need can be dropped from its feature list instead.

## Dev opt-level

Check: `dev_opt_level` (code `dev_opt_level_unset`, information only).

**What it does.** It builds dependencies optimized in dev builds while the game's own crates stay
quick to compile.

**What breaks without it.** Nothing fails, but a debug game runs well below frame rate, because the
engine, physics and asset decoders build unoptimized. The `debug` line keeps the first build small: with full
debug information, compiling one engine crate can take more memory than a computer with 16 GB has.

**Fix.** Add to the root `Cargo.toml`:

```toml
[profile.dev.package."*"]
opt-level = 2
debug = "line-tables-only"
```

## For agents

The rows are in `regia doctor --json`, in the `project` section, and in the editor's
`editor.project_health` result. The check names and codes are listed in
[Toolchain doctor (agents)](../agents/doctor.md#the-project-section).

Related: [Running your game](../start/running.md), [Checking your machine (doctor)](doctor.md),
[Distribution and upgrades](../agents/distribution-upgrade.md).
