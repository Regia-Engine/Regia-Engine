# Build variables and runtime files (agents)

`regia build-env --json` and `regia runtime-files --json` give an agent that drives a game's own build
script what `regia package` would set and stage, as one JSON object each (ADR-14831). They are CLI
commands, not agent-protocol methods: run them in the project directory. The person-facing page is
[Packaging with your own scripts](../user-guide/packaging-own-scripts.md).

## `regia build-env --json`

```sh
regia build-env --profile shipping --target aarch64-apple-darwin --json
```

```json
{
  "ok": true,
  "profile": "shipping",
  "target": "aarch64-apple-darwin",
  "env": [
    {"name": "REGIA_GIT_HASH", "value": "abc1234"},
    {"name": "REGIA_BUILD_VERSION", "value": "0.3.0"},
    {"name": "REGIA_BUILD_PROFILE", "value": "shipping"},
    {"name": "MACOSX_DEPLOYMENT_TARGET", "value": "13.0"}
  ],
  "config": ["target.aarch64-apple-darwin.rustflags=[\"--remap-path-prefix=...\"]"],
  "cargo_args": ["--config", "target.aarch64-apple-darwin.rustflags=[\"--remap-path-prefix=...\"]"]
}
```

- `env`: the variables `regia package` sets for the game's cargo build, in its order. Set every pair in
  the build step's environment.
- `config`: the `--config` values of the same build: the path remap of a shipping or release build, then
  the engine's `profile.shipping.*` values when the workspace has no `[profile.shipping]` table.
- `cargo_args`: `config` as `cargo build` arguments (`--config`, value, ...). Pass them as separate
  arguments, never through a shell string: a remapped path may hold spaces.
- `target`: `null` without `--target`; the remap then names this host's triple.

`--profile dev` gives only the deployment target lines (an Apple target) and no `config`. The other
formats (`--format kv|sh|ps1|github|args`) print the same values as text.

## `regia runtime-files --json`

```sh
REGIA_DXC_DIR=/sdk/dxc regia runtime-files --platform windows --out dist/windows --json
```

```json
{
  "ok": true,
  "platform": "windows",
  "out": "dist/windows",
  "files": ["dxcompiler.dll", "dxil.dll", "DXC-LICENSE-MIT.txt"],
  "staged": [{"kind": "dxc", "compiler": "dxc", "source": "regia_dxc_dir", "files": [...],
              "licenses": ["DXC-LICENSE-MIT.txt"], "note": "..."}],
  "skipped": []
}
```

- `files`: the runtime and licence files written into `out`. A staged DXC pair also adds its section to
  `out/THIRD_PARTY_NOTICES.md` (created when absent), as the package does.
- `staged`: one row per source: `kind` is `dxc`, `steamworks`, `dlss` or `xess`. The `dxc` row is the
  package's `build_info.json` shader-compiler row (`files` with `name`, `bytes` and `blake3`). The vendor rows carry
  `vendor`, `file`, `version`, `bytes`, `blake3` and `licence_files`, as in the package's
  `build_info.json`.
- `skipped`: what was not staged and why (`REGIA_PACKAGE_DXC=0`, `static-dxc`, a feature on without its
  opt-in variable, or a platform with no such file).

The command resolves every input before it copies anything, so a failure leaves `out` untouched. Read
`error.code` on failure; the codes are listed on the
[person-facing page](../user-guide/packaging-own-scripts.md#error-codes). `dxc_pair_missing` and
`steam_sdk_missing` need the user's SDK folder: report the message's fix to the user; never download
an SDK on their behalf.

## Checks

- `regia build-env` matches the package build: test `shipping_env_matches_the_package_build_call`.
- The macOS lines and the JSON object through the binary: test `build_env_prints_the_macos_shipping_lines`.
- The DXC pair and licences through the binary: test `runtime_files_stages_the_dxc_pair_and_licences`;
  a missing pair: `a_missing_pair_fails_with_the_package_fix`.
- `regia::build_info!()` in crash reports: tests `game_build_fills_the_version_the_engine_left_unset` and
  `registered_game_version_reaches_detect`.
