# Browser game package (`web-package`, `regia.web_package/1`)

A Regia game packaged for web browsers as a folder of static files (spec 141 § 2, ADR-11454).
Written by `regia package --target web` (alias `--platform web`); read and checked by
`regia_cli::web_package` (`parse_manifest`, `verify_package`). Registry name `web-package`,
version 1. It is a new envelope: it references cooked content packs by path and BLAKE3 hash
and never changes their frozen layouts. This is not the product viewer package
([`viewer-package.md`](viewer-package.md)); the two never share files.

## Files

| Path | Role | Fetched by the game |
|---|---|---|
| `index.html` | `bootstrap`: generated loader (ADR-11301 platform resource) | first, by every client |
| `regia-web-package.json` | this manifest | no (W02); the assets phase adds it to the startup closure when its loader reads it |
| `single/game.js`, `single/game.wasm` | `glue` / `wasm` of the `single` variant | at startup |
| `single/game.wasm.br`, `.gz`, `single/game.js.br`, `.gz` | `encoded`: shipping only; served instead of the original with `Content-Encoding` | instead of the original |
| `threaded/` | absent until the threads phase (W07); the manifest records the variant as `absent` | never |
| `regia-web-scene.json` | `eager_pack`: the scene index of a page pack ([`web-scene.md`](web-scene.md), ADR-17446) | at startup |
| `packs/<stem>-<hash>.<ext>.c<5 digits>` | `eager_pack` for the chunks of the startup set, `lazy_pack` for the rest (page packs) | per role |
| `host/_headers`, `host/nginx.conf` | `host`: generated header recipes | never |
| `host/diagnostics.html` | `host`: reports isolation, SAB, Worker, WebGPU and the served headers | never |
| `host/size-report.txt` | `host`: the size and budget report | never |
| `LICENSE.md`, `THIRD_PARTY_NOTICES.md`, `CREDITS.txt`, `sbom.json`, ... | `notice` | never |

## `regia-web-package.json`

Pretty-printed JSON with a trailing LF. Field order is fixed by the types; no field depends on
the clock or the build host's paths, so the same inputs and tools write the same bytes.

| Field | Meaning |
|---|---|
| `schema` | `"regia.web_package/1"` |
| `format_version` | `1`; read before the full parse, a newer manifest is refused as `web_package_newer` |
| `build_id` | first 32 hex digits of BLAKE3 over `path NUL blake3 LF` of every `files[]` record in order |
| `profile` | the `--profile` name (`dev` or `shipping`) |
| `development` | `true` for `--profile dev`: never deploy publicly |
| `game` | `{package, cdylib, export}`; `export` is `start_web(canvas, backend, frames)` |
| `toolchain` | `{rustc, cargo_profile, rustflags, wasm_bindgen, optimizer, brotli}`; `rustflags` records the packager's host-independent flags (the final-cdylib `--max-memory` linker flag; raw host `RUSTFLAGS` are omitted so build-host paths never enter the manifest, ADR-11666); `optimizer` is `{"applied": {version, args}}` or `"skipped_development"` (`--skip-wasm-opt`); `brotli` is null when transfer sizes are gzip only (dev) |
| `capabilities` | what the bootstrap needs before instantiating a variant |
| `variants[]` | `{name: "single" \| "threaded", state}`; `state` is `{"present": {wasm, glue, initial_memory, maximum_memory}}` (bytes, from the module's memory section; `maximum_memory` null when undeclared) or `{"absent": {reason}}` |
| `files[]` | every file except the manifest, sorted by path: `{path, role, bytes, gzip_bytes, brotli_bytes, blake3}`. `role` is `"bootstrap"`, `{"glue": variant}`, `{"wasm": variant}`, `{"encoded": {of, encoding}}`, `"host"`, `"notice"`, `"eager_pack"` or `"lazy_pack"` |
| `packs[]` | `{path, blake3, bytes}` of every chunk file under `packs/`; empty without `[web.page]` |
| `budgets` | `{limits[], measures[]}` below |
| `endpoints[]` | origins from `Regia.toml [web] endpoints`, sorted |

### Budgets

`limits[]` has one `{item, target, limit, source}` per item; `source` is `default` or the exact
`Regia.toml [web.budgets] <key> = <MiB>` line that changed it. `measures[]` has
`{item, variant, measured, limit, within_target, within_limit, files}`: the bootstrap once
(`variant` null), then five items for each present variant. A client downloads one variant, so
each is measured on its own. Transfer sizes are Brotli quality 11 (gzip in dev packages without a
Brotli encoder); a chunk file counts at its size on disk, because it ships without an encoded copy. A measure over its hard limit fails staging (`web_budget_exceeded`).

| Item | What is counted | Default target / limit | `[web.budgets]` key |
|---|---|---:|---|
| `startup_wasm` | bootstrap + the variant's glue + wasm, transferred | 8 / 16 MiB | `startup_wasm_mib` |
| `bootstrap` | `index.html`, raw | 4 / 8 KiB | none (ADR-11301) |
| `first_playable` | every file the variant fetches eagerly, transferred | 24 / 32 MiB | `first_playable_mib` |
| `complete_content` | every file the variant can fetch, transferred | 96 / 128 MiB | `complete_content_mib` |
| `initial_memory` | initial linear memory | 64 / 128 MiB | `initial_memory_mib` |
| `maximum_memory` | maximum linear memory (4 GiB when undeclared) | 512 / 512 MiB | `maximum_memory_mib` |

## Example

```json
{
  "schema": "regia.web_package/1",
  "format_version": 1,
  "build_id": "4f1c2a9d0e7b65a3c8d1f0e2b9a47c13",
  "profile": "shipping",
  "development": false,
  "game": {
    "package": "hello_window",
    "cdylib": "hello_window",
    "export": "start_web"
  },
  "toolchain": {
    "rustc": "rustc 1.99.0",
    "cargo_profile": "web-release",
    "rustflags": "",
    "wasm_bindgen": "wasm-bindgen 0.2.129",
    "optimizer": {
      "applied": {
        "version": "wasm-opt version 133 (version_133)",
        "args": [
          "-Oz",
          "--strip-debug"
        ]
      }
    },
    "brotli": "brotli 1.2.1"
  },
  "capabilities": [
    "webassembly",
    "webgpu|webgl2"
  ],
  "variants": [
    {
      "name": "single",
      "state": {
        "present": {
          "wasm": "single/game.wasm",
          "glue": "single/game.js",
          "initial_memory": 1114112,
          "maximum_memory": 536870912
        }
      }
    },
    {
      "name": "threaded",
      "state": {
        "absent": {
          "reason": "the threaded artifact is built by the threads phase (spec 141 § 4, plan W07), not yet implemented"
        }
      }
    }
  ],
  "files": [
    {
      "path": "index.html",
      "role": "bootstrap",
      "bytes": 1203,
      "gzip_bytes": 640,
      "brotli_bytes": 512,
      "blake3": "0b9f1c4e5d3a2b1c0f9e8d7c6b5a49382716051f0e1d2c3b4a5968778695a4b3"
    },
    {
      "path": "single/game.js",
      "role": {
        "glue": "single"
      },
      "bytes": 48211,
      "gzip_bytes": 9876,
      "brotli_bytes": 8456,
      "blake3": "1c2d3e4f5a6b7c8d9e0f1a2b3c4d5e6f7a8b9c0d1e2f3a4b5c6d7e8f9a0b1c2d"
    },
    {
      "path": "single/game.wasm",
      "role": {
        "wasm": "single"
      },
      "bytes": 6291456,
      "gzip_bytes": 2097152,
      "brotli_bytes": 1572864,
      "blake3": "2d3e4f5a6b7c8d9e0f1a2b3c4d5e6f7a8b9c0d1e2f3a4b5c6d7e8f9a0b1c2d3e"
    },
    {
      "path": "single/game.wasm.br",
      "role": {
        "encoded": {
          "of": "single/game.wasm",
          "encoding": "br"
        }
      },
      "bytes": 1572864,
      "gzip_bytes": 1572900,
      "brotli_bytes": 1572870,
      "blake3": "3e4f5a6b7c8d9e0f1a2b3c4d5e6f7a8b9c0d1e2f3a4b5c6d7e8f9a0b1c2d3e4f"
    },
    {
      "path": "host/_headers",
      "role": "host",
      "bytes": 900,
      "gzip_bytes": 400,
      "brotli_bytes": 350,
      "blake3": "4f5a6b7c8d9e0f1a2b3c4d5e6f7a8b9c0d1e2f3a4b5c6d7e8f9a0b1c2d3e4f5a"
    }
  ],
  "packs": [],
  "budgets": {
    "limits": [
      {
        "item": "startup_wasm",
        "target": 8388608,
        "limit": 16777216,
        "source": "default"
      },
      {
        "item": "first_playable",
        "target": 25165824,
        "limit": 41943040,
        "source": "Regia.toml [web.budgets] first_playable_mib = 40"
      }
    ],
    "measures": [
      {
        "item": "first_playable",
        "variant": "single",
        "measured": 1581832,
        "limit": 41943040,
        "within_target": true,
        "within_limit": true,
        "files": [
          "index.html",
          "single/game.js",
          "single/game.wasm"
        ]
      }
    ]
  },
  "endpoints": [
    "wss://relay.example.com:4433"
  ]
}
```

## Versioning

v1 is the first version (ADR-11454); there is no migrator. `regia upgrade-project` lists
`regia-web-package.json` files at their version and changes nothing. A new field or shape is a
version bump with a migrator and a new corpus fixture
(`crates/regia_agent/tests/fixtures/format-corpus/web-package/`). The corpus and the seeded
mutation test (`crates/regia_cli/tests/fuzz.rs`, `web_package_manifest_never_panics`) run in
`regia_cli` because the format's types live there.
