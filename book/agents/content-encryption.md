# Content encryption (agents)

A build profile can seal its packaged content so the `.fpak` files in a shipped game are not readable
with a plain archive tool (ADR-13430). It is off by default and opt-in per profile.

**What it protects, and what it does not.** The game must open its own paks, so the key is built into
the game executable. Anyone willing to take the executable apart can recover the key. Sealing deters
casual extraction of assets from a shipped build; it is not copy protection and not DRM.

## Turning it on

In `Regia.toml`:

```toml
[profiles.release]
entry_levels = ["levels/main.level.ron"]
encrypt_content = true
```

`regia package --profile release` then:

1. cooks and stages the content as usual and runs the ship checks on the plain paks;
2. seals every staged `.fpak` with XChaCha20-Poly1305 in 64 KiB chunks (the header, the chunk index and the
   last-chunk flag are authenticated, so a truncated, reordered or edited pak fails to open);
3. runs shipping package hygiene and final-artifact receipt checks by authenticating and unsealing the staged
   `.fpak` files with the profile content key so every pak entry is still audited before shipping (ADR-13703);
4. builds the game with the key compiled in, and the runtime opens the sealed paks with it.

Server profiles (`target = "server"`) ignore `encrypt_content` and warn: a dedicated server runs on
machines you control. `--container` with an encrypting profile is refused with
`content_encryption_container_unsupported`.

## Where the key lives

The key is 32 random bytes, written as 64 hex digits. It never lives inside the project, and no command
writes it to a log. The package build looks in this order:

| Source | `source` in results | Notes |
|---|---|---|
| `REGIA_CONTENT_KEY` | `env` | 64 hex digits. For CI secrets. |
| `REGIA_CONTENT_KEY_FILE` | `env_file` | Path to a key file. Refused when the path is inside the project or a Git repository. |
| `<user config dir>/content-keys/<project id>.key` | `user_file` | Created by `generate_key`; mode 0600 on Unix, owner-only ACL on Windows. |

A key file holds one line of 64 hex digits; lines starting with `#` and blank lines are ignored.
Results and error messages name the source, the path and an 8-byte `key_id` derived from the key, never the key.

Back the key file up outside the project. Paks sealed with a key open only with that key; a lost key
means rebuilding the game with a new one.

## `editor.content_encryption`

| Param | Kind | Meaning |
|---|---|---|
| `op` | string | `status` (default), `set` or `generate_key`. |
| `profile` | string | For `set`: the `[profiles.<name>]` to change. |
| `on` | boolean | For `set`: seal this profile's pak (`true`) or ship it in the clear (`false`). |

Result keys: `status` returns `project_id`, `profiles` (`name`, `encrypt_content`, `server`), `key`
(`found`, `source`, `path`, `key_id`, `user_file`, `error_code`, `error`) and `note`; `set` returns `profile`,
`encrypt_content`, `changed` and, when turning it on, `key`; `generate_key` returns `path`, `key_id` and `note`.

```json
{"method":"editor.content_encryption","params":{"op":"status"}}
```

Example result:

<!-- not-a-request -->
```json
{ "project_id": "com.example.sealed",
    "profiles": [ { "name": "demo", "encrypt_content": false, "server": false } ],
    "key": { "found": false, "source": null, "path": null, "key_id": null,
             "user_file": "/home/me/.config/regia/content-keys/com.example.sealed.key",
             "error_code": "content_encryption_no_key", "error": "content_encryption_no_key: ..." },
    "note": "A key built into a game deters casual extraction of its paks; it is not copy protection." }
```

`set` rewrites `Regia.toml` through the same load, validation and save as Project Settings, and is one
entry on the editor's undo stack: undo writes back the file's previous text. Turning a profile off removes
the `encrypt_content` line rather than writing `false`. Setting the value a profile already has changes
nothing and pushes no entry (`changed: false`).

```json
{"method":"editor.content_encryption","params":{"op":"set","profile":"demo","on":true}}
```

Example result:

<!-- not-a-request -->
```json
{ "profile": "demo", "encrypt_content": true, "changed": true,
    "key": { "found": true, "source": "user_file", "path": "/home/me/.config/regia/content-keys/com.example.sealed.key",
             "key_id": "3f9c0a1b22d4e5f6", "user_file": "/home/me/.config/regia/content-keys/com.example.sealed.key",
             "error_code": null, "error": null } }
```

`generate_key` writes a new random key to the per-user file and never replaces an existing one. It changes
no project file, so it is not an undo step.

```json
{"method":"editor.content_encryption","params":{"op":"generate_key"}}
```

Example result:

<!-- not-a-request -->
```json
{ "path": "/home/me/.config/regia/content-keys/com.example.sealed.key", "key_id": "3f9c0a1b22d4e5f6",
    "note": "Back this file up outside the project: paks sealed with this key open only with it." }
```

## Error codes

| Code | Meaning |
|---|---|
| `content_encryption_no_project` | No project is open, or its `Regia.toml` cannot be read. |
| `content_encryption_bad_manifest` | `Regia.toml` does not parse, omits a non-empty `[project] id`, or fails Project Settings validation. |
| `content_encryption_bad_params` | `op` is not `status`, `set` or `generate_key`, or `set` lacks `profile` or a boolean `on`. |
| `content_encryption_unknown_profile` | `Regia.toml` has no `[profiles.<name>]` table. |
| `content_encryption_no_key` | No key in the environment, the key-file variable or the per-user file. |
| `content_encryption_bad_key` | A key is not exactly 64 hex digits (the text is not echoed). |
| `content_encryption_key_in_project` | A key file path is inside the project directory or a Git repository (including repository siblings of a nested project). |
| `content_encryption_key_unreadable` | A key file cannot be read or written, or the system random source failed. |
| `config_dir_unresolved`, `config_dir_remote` | Neither key variable is set, and there is no per-user folder for the key file ([Editor preferences](editor-preferences.md)); no key is written elsewhere. |
| `content_encryption_key_exists` | `generate_key` found a key file already there. |
| `content_encryption_container_unsupported` | `regia package --container` with an encrypting profile. |

## Runtime

`regia_asset` opens a sealed pak with the key built in at compile time (`REGIA_CONTENT_KEY_EMBED`, set
only by `regia package`), or one installed with `regia_asset::pak_seal::install_content_key`. A sealed
pak opened without a key fails with `PakError::Sealed` (`SealError::NoKey`); the wrong key fails with `SealError::WrongKey`. A sealed pak is decrypted whole
into memory when opened, so it is not memory-mapped.

The registry and loose raw assets (including levels, fonts and raw media) stay plain. Encryption
wraps the staged pak files. The sealed envelope is not yet registered as a frozen format.

## Project Settings UI

In the editor, **Project Settings → Packaging → Content encryption** (ADR-14154) exposes the same
controls and shares the exact `Regia.toml` write path and global undo stack as
`editor.content_encryption`:

- **Embedded-key notice:** always visible in the section, stating that a key built into a game deters
  casual extraction and is not copy protection or DRM.
- **Key status:** shows whether a key is found, its source (`REGIA_CONTENT_KEY`,
  `REGIA_CONTENT_KEY_FILE`, or per-user key file), its file path (when file-backed), and its 8-byte
  `key_id` — never the key itself. Key resolution is cached across frames and refreshed when the
  project, `[project] id`, `Regia.toml` revision, or an explicit user action changes.
- **Generate key / Refresh key status:** creates a new per-user key file outside the repository
  (disabled when the per-user key file already exists so existing keys are never replaced; stays off
  the undo stack) or re-checks the environment and key file on demand.
- **Build profiles:** virtualized list of every `[profiles.<name>]` table with one checkbox per
  profile. Toggling a profile writes `Regia.toml` atomically as one global undo step. Server profiles
  (`target = "server"`) cannot be turned on and warn if `encrypt_content = true` was set by hand.
- **Accessibility and theming:** every string is localized (`ed-content-encryption-*`), colors and
  spacing come from editor theme tokens respecting `ui_scale`, and every button and checkbox is
  keyboard-reachable (Tab / Space / Enter) with a spoken AccessKit name.

Package hygiene decrypts sealed `.fpak` files in memory during shipping packaging and profile-scoped
`--audit-dir` / `--audit-artifact` runs (charged against `[package_hygiene] max_memory_bytes`, default
32 MiB; raise that limit if a sealed pak exceeds it). Auditing a final artifact without a key records
sealed `.fpak` containers as uninspected (`encrypted`), which fails under `strict_containers = true`.

Background pak verification authenticates sealed chunks while retaining the verifier's configured
read-rate budget. The unthrottled direct integrity-check API remains unthrottled.
