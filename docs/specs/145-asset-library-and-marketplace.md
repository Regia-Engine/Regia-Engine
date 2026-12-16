# 145 — Asset library and marketplace

Status: proposed (ADR-15279). Phase 1 (the free library) is planned for v0.9.5, before v1.0-alpha. Phase 2 (the
paid marketplace) is designed here and built in v1.0.x, after the company is registered. Every phase 2 item that needs
a server or spending money is marked **OWNER APPROVAL** and is built only after the owner approves that item.

This spec replaces the parked S-24 row ("Marketplace", spec 57 § 11, O-SPECOUT, ADR-10625 point 4). The owner
decision of 2026-12-12 unparks it: build the free catalog first, then add paid listings with a revenue share once the
company exists.

## 0. Terms and scope

- **Library**: the free catalog of phase 1. Users browse it, install from it and update from it. The names are
  `regia library` (CLI), `library.*` (agent methods) and the **Library** panel (editor).
- **Marketplace**: phase 2. The same catalog plus paid entries, seller accounts, checkout, payouts and a revenue
  share.
- **Index**: a public git repository of entry manifests. CI turns it into a signed **snapshot** that clients read
  over HTTPS.
- **Entry**: one published version of one item. Its kind is one of `plugin`, `editor_addon`, `asset_pack`, `template`
  or `sample`.
- **Author handle**: the publisher's name in the catalog. It matches `publisher` in `regia-plugin.toml` (spec 57
  § 2.1) and the publisher field of the installed add-on record.

The same tools for agent and user (owner, 2026-12-12; spec 23 § 1). The CLI, the editor panel and the agent methods
are three front ends over one engine, `regia_library`. Every panel button maps to an agent method with the same
parameters and the same error codes (§ 6.3). A game maker can do everything without an agent, everything through an
agent, or mix the two.

Gameplay stays Rust and the logic graph. The library distributes Rust extensions (spec 57), out-of-process editor
add-ons (spec 19 § 9, ADR-1523), content and templates. It adds no scripting language.

Non-goals for phase 1: accounts, payments, ratings, install counters, telemetry, a server of our own, malware
scanning claims, and runtime downloads inside shipped games (games use spec 40 chunks and spec 94 updates for that).

## 1. Building blocks this spec reuses

| Block | Where | Used for |
|---|---|---|
| Signed envelope, Ed25519 over a signing context, pinned key list | `regia_update::manifest::{Trust, verify}`, `regia_update::sign` (ADR-14442) | Snapshot signature (§ 2.6) |
| SHA-256 of files and readers | `regia_update::digest` | Download and screenshot hashes |
| Safe `.tar.gz` reader: name checks, no links, entry and size caps | `regia_update::archive` (ADR-14442) | Unpacking every entry archive |
| HTTPS fetch with rustls, budgets, `User-Agent` | `regia_update::fetch::Http` | Snapshot and archive downloads |
| Release trust chain: signed `SHA256SUMS`, pinned signer key, verify before swap, atomic swap, rollback | work item `v092-release-trust-chain` | Key handling model and the "verify, then swap" install order |
| `regia plugin install/uninstall/update`, tool manifest format 2 `[requires] regia`, installed record with package hash and `publisher` | work item `v094-addon-package` | Installing `plugin` and `editor_addon` entries |
| Add-on manager in the Extensions panel | work item `v094-addon-manager-dock` | Shows installed add-on entries and their grants |
| Extension manifest, trust model, capability grants | spec 57 § 2, § 2.7 | Plugins stay trusted code; installed is not enabled |
| Starter pack layout: `pack.ron`, `*.provenance.ron`, `licenses.ron`, idempotent install by hash | spec 61 § 4 | Asset pack layout and install rules |
| Template manifest `template.ron` | spec 61 § 2.2, § 2.3 | Template entries |
| Asset validator, `regia assets`, `ship_check` | spec 32 § 4.4, § 4.7, § 7 | CI content checks |
| Engine version, `regia-engine.release.ron` | spec 94 § 2, § 4.1 | Engine range checks |
| Frozen formats need a version bump and a migrator | spec 12 § 4a | Entry, snapshot and lockfile formats (§ 2.9, § 9) |

## 2. Phase 1: the index

### 2.1 Hosting and cost

The index is one public git repository, `regia-library`, in the engine's GitHub organization. It holds:

```
regia-library/
  entries/<author>/<package>/<version>.entry.toml   one file per published version
  authors/<author>.toml                             GitHub logins allowed to publish as <author>
  policy/licenses.toml                              the SPDX allow-list (§ 3)
  policy/deny.toml                                  cargo-deny license policy for plugin dependency graphs
  policy/hosts.toml                                 download hosts accepted for archives and screenshots
  .github/workflows/                                CI (§ 4), GitHub-hosted runners only
  CONTRIBUTING.md, CODEOWNERS, SECURITY.md, TAKEDOWN.md
```

CI publishes the signed snapshot to the repository's GitHub Pages site. Clients read it over HTTPS. There is no server
of our own and no running cost: the repository, Pages and Actions minutes are free for a public repository. The
engine's own seed content (§ 7) is hosted as release assets of `regia-library`, which is also free.

Maintainer steps (no spending): create the repository, enable Pages, generate the catalog signing key (§ 2.6) and store it
as an Actions secret, and name the maintainers in `CODEOWNERS`.

Self-hosted runners are never used on this public repository. A pull request could run code on them.

### 2.2 Entry manifest, format 1

Entries are TOML, like `regia-plugin.toml` and `<id>.tool.toml`, because authors write them by hand in pull requests.
Path: `entries/<author>/<package>/<version>.entry.toml`. The path must agree with `id` and `version` inside the file.

```toml
format_version = 1
id       = "regia.starter_core"          # "<author>.<package>"
name     = "Starter pack: core"          # display name, <= 64 chars
kind     = "asset_pack"                  # plugin | editor_addon | asset_pack | template | sample
version  = "1.0.0"                       # semver; a published version never changes (§ 2.4)
engine   = ">=0.9.5, <2.0.0"             # semver range of engine versions (spec 94 § 2)
license  = "CC0-1.0"                     # SPDX expression, checked against policy/licenses.toml (§ 3)
author   = "regia"                       # author handle (§ 2.3)
summary  = "Neutral props, materials, sounds and UI for prototypes."   # <= 160 chars
description = "..."                      # optional, plain text, <= 4 KiB
source_url  = "https://github.com/..."   # where the source or editable originals live; https only
tags     = ["starter", "props", "materials", "audio"]   # <= 12 tags, [a-z0-9-], each <= 24 chars
size     = 48213504                      # unpacked bytes, for the install prompt

[[download]]
url    = "https://github.com/.../starter_core-1.0.0.tar.gz"
sha256 = "<64 hex digits>"
bytes  = 21734410                        # archive bytes
# platform = "windows-x86_64"            # editor_addon only; absent means every platform

[[screenshot]]                           # 0 to 8
url    = "https://github.com/.../starter_core-1.png"
sha256 = "<64 hex digits>"
alt    = "Crates, barrels and a ground material under daylight."   # required, for screen readers

[[requires]]                             # optional: other entries this one needs
id      = "regia.ui_extras"
version = ">=1.2, <2"

[generator]                              # optional: the assets were produced by a generator tool
tool           = "example-mesh-generator"
tool_version   = "3.1.0"
settings       = "seed=42 style=lowpoly lod=3"   # free text <= 1 KiB, or settings_sha256 for long settings
output_license = "CC0-1.0"               # must equal or be allowed by `license`
notes          = "Generated, then hand-reviewed."   # optional, <= 512 bytes
```

Field rules:

| Field | Rule | Error code |
|---|---|---|
| `format_version` | `1`. A newer value is `manifest_too_new` (same meaning as spec 57 § 2.1). | `manifest_too_new` |
| `id` | `<author>.<package>`. `package` matches `[a-z0-9_]{1,48}`. For `plugin`, `package` equals the `id` in the archive's `regia-plugin.toml`. | `entry_bad_id` |
| `kind` | One of the five kinds (§ 2.5). | `entry_bad_kind` |
| `version` | Strict semver. Pre-release versions are listed but never chosen unless asked for by exact version. | `entry_bad_version` |
| `engine` | A `semver::VersionReq` that some released engine version satisfies. For `plugin`, it must lie inside the manifest's `[engine] min_version/max_version` (spec 57 § 2.1). For `editor_addon`, it must overlap the tool manifest's `[requires] regia`. | `entry_bad_engine_range` |
| `license` | A valid SPDX expression accepted by § 3. The library spells its keys `license` (US English); it reads spec 57's `regia-plugin.toml` key under that file's own spelling, `licence`. | `license_refused` |
| `author` | An existing `authors/<author>.toml` that lists the pull request author (§ 2.3). | `author_not_allowed` |
| `source_url`, `download.url`, `screenshot.url` | `https://` only (`regia_update::manifest::url_acceptable`). Archives and screenshots must be on a host in `policy/hosts.toml`. | `entry_bad_url` |
| `download` | Exactly one entry without `platform`, or one per declared platform for `editor_addon`. Archive bytes at most 2 GiB (`regia_update::manifest::MAX_ARCHIVE`). `.tar.gz` only. | `entry_bad_download` |
| `screenshot` | PNG, at most 1 MiB, at most 2048 px per side, `alt` not blank. | `entry_bad_screenshot` |
| `generator` | Optional. `tool` and `tool_version` are required when present. `output_license` passes § 3. | `entry_bad_generator` |
| `yanked` | Set only by maintainers (§ 4.4). Never present in a submission. | `entry_yank_not_allowed` |
| Unknown keys | Error in the index (CI), warning `unknown_field` in clients (forward reading, as in spec 57). | `unknown_field` |

The `generator` block records how generated assets were made: the tool name and version, its settings and the
license of its output. It never names a person or a partner organization. Generated content enters the library as
ordinary content under an allowed license. The panel shows the block as "Generated with `<tool> <version>`".

### 2.3 Author handles

`authors/<author>.toml` lists the GitHub logins that may publish under the handle. The handle matches
`[a-z0-9][a-z0-9-]{1,38}`. The first entry under a new handle adds this file in the same pull request, and a
maintainer must approve it. The handles `regia`, `official`, `engine`, `admin` and `staff` are reserved for the
project. A handle never changes owner without a maintainer-approved pull request that both the old and new logins
approve, or a takedown decision (§ 4.5).

For `plugin` and `editor_addon` entries, `publisher` in the archive's manifest must equal `author`. The v0.9.5 install
record stores the publisher and the package hash, and `regia plugin update` warns when either changes. The library
asks for the same confirmation (§ 5.5).

### 2.4 Versions are immutable

A published `<version>.entry.toml` never changes, except that maintainers can add a `yanked` table. CI refuses any
other edit to a file that exists on `main` (`entry_immutable`). A fix ships as a new version. CI also checks the
bytes every week (§ 4.3): if the download behind a published hash has changed, the entry is yanked as
`hash_changed`. Clients have always refused the changed bytes, because the hash in the signed snapshot no longer
matches.

### 2.5 Kinds and what the archive holds

| Kind | Archive root | Installs to | Scope |
|---|---|---|---|
| `plugin` | One extension directory: `regia-plugin.toml`, `Cargo.toml`, `src/`, `LICENSE`. Source only; Android takes source extensions only (spec 57). | Through `regia plugin install` into the user extensions folder, or `--vendor` into `<project>/extensions/<package>/` | Project lockfile |
| `editor_addon` | One add-on directory: `regia-plugin.toml` with `[[editor_tool]]` (work item `v094-addon-package`), the `<id>.tool.toml` (format 2) and the platform's binaries | Through `regia plugin install` into the user extensions folder | Project lockfile (the add-on is pinned; its grants stay in `Regia.toml [extensions.grants]`) |
| `asset_pack` | The spec 61 § 4 pack layout: `pack.ron`, source assets, `*.meta`, `*.provenance.ron`, `licenses.ron`, `ATTRIBUTION.md` when any license needs attribution | `<project>/assets/library/<author>/<package>/` | Project lockfile |
| `template` | One template directory with `template.ron` (spec 61 § 2.2) | User templates folder `<user data>/regia/templates/<author>.<package>/`, listed by the new-project wizard | User record |
| `sample` | One complete project | A new folder given by `--into <dir>`, like `regia new` | User record |

Every archive holds a `LICENSE` (or `licenses.ron` for packs) at its root. The CI checks in § 4 run per kind.

### 2.6 The snapshot and its signature

On every merge to `main`, and on a weekly schedule, the publish workflow builds one snapshot from `entries/`:

```
https://<pages-host>/regia-library/snapshot/v1/index.json
```

The file is the `regia_update` envelope `{"signed": "<snapshot JSON>", "signature": "<128 hex>"}`. The signature is
Ed25519 over the signing context `regia-library-snapshot-v1\n` followed by the exact bytes of `signed`. Because the
context is separate, a release-manifest signature never verifies as a snapshot, and a snapshot signature never
verifies as a release manifest. The snapshot inside:

```json
{"format": 1, "serial": 812, "commit": "<40 hex>", "expires_unix": 1799020800,
 "entries": [ { ...normalized entry, every field of § 2.2... } ]}
```

- `serial` goes up by one for every published snapshot. A client never accepts a lower serial than the one it has
  cached (`index_rollback`). This stops a replay of an old snapshot that still lists a yanked version.
- `expires_unix` is 30 days after signing. The weekly job re-signs, so an honest snapshot never expires. A client
  that downloads an expired snapshot refuses it (`index_expired`). That stops a mirror or proxy from holding back new
  yanks. A cached snapshot still works offline after it expires: it is marked stale, and nothing new is downloaded
  through it.
- Envelope cap: 32 MiB, against the 64 KiB update-manifest cap. The library calls a generalized
  `regia_update::manifest::verify_envelope(bytes, trust, max_bytes)` that this spec's lane adds. `verify` keeps its
  current behavior.

**The catalog key is not the release key.** The release key signs engine releases and never reaches CI (work item
`v092-release-trust-chain`). The catalog key signs snapshots inside GitHub-hosted Actions. It lives only in a
repository secret that the publish workflow reads. That workflow runs on `push` to `main` and on `schedule`, never
on `pull_request` or `pull_request_target`, so no code from a pull request can reach the key. The engine pins up to
`regia_asset::content::MAX_TRUSTED_KEYS` catalog keys in `regia_library::DEFAULT_INDEX`: the current key and the
next one. A key rotation ships in an engine release; the old key is dropped one release later. If the key is
compromised, the owner revokes it in a patch release, and clients that have not updated keep trusting it until they
do. § 10 lists that risk.

The owner generates the key (`regia library keygen`, a wrapper over `regia_update::sign::SigningKey::generate` that
prints the public key text and writes the seed to a file the owner chooses). No key is written into the repository.

### 2.7 More than one index

`Regia.toml` may add indexes, for example a studio's private catalog:

```toml
[library]
offline = false                          # true: never touch the network (§ 5.6)

[[library.index]]
name = "studio"
url  = "https://catalog.example.studio/snapshot/v1/index.json"
keys = ["ed25519:<64 hex>"]              # pinned for this index; required
```

Ids from each extra index get the prefix `<index name>/` (for example `studio/acme.props`), so two indexes cannot
claim the same id. The default index has no prefix. `regia library` treats every index in the same way.

### 2.8 Client cache

`<user data>/regia/library/` holds `snapshots/<index>/index.json` (the last verified envelope and its serial),
`archives/<sha256>.tar.gz` (content-addressed, shared by every project) and `thumbs/<sha256>.png`. The archive cache
is what makes offline reinstalls and `sync --locked` without a network work. `regia library cache clean [--older-than
<days>]` deletes archives that no lockfile row and no user-record row on the machine pins.

### 2.9 Formats added

| Format | Kind | File | Version |
|---|---|---|---|
| Library entry manifest | Index source (TOML) | `entries/**/<version>.entry.toml` | 1 (2 adds `[commerce]`, § 9) |
| Library snapshot | Signed JSON envelope | `snapshot/v1/index.json` | 1 |
| Library lockfile | Project file (TOML) | `<project>/regia-library.lock` | 1 |
| Library user record | User file (TOML) | `<user data>/regia/library/installed.toml` | 1 |

All four are new format families. Under ADR-10625 they must be in format batch 4 (rows and hashes by Sun 2027-01-10),
or they ship marked unstable and freeze in v1.0.x. Each gets a `docs/formats/` page, a corpus fixture and a fuzz
target.

## 3. License policy

Only licenses that allow redistribution and commercial use are accepted. CI checks this automatically; a maintainer
cannot override it in a review.

`policy/licenses.toml` (the default; the owner may add licenses of the same nature):

| SPDX id | Accepted for | Notes |
|---|---|---|
| `CC0-1.0` | everything | Preferred for assets. |
| `CC-BY-3.0`, `CC-BY-4.0` | assets, templates, samples | Attribution required. The archive must hold `ATTRIBUTION.md`. Install adds its lines to the project's credits (§ 5.3). |
| `MIT`, `MIT-0` | everything | `MIT-0` is preferred for template code. |
| `Apache-2.0` | everything | A `NOTICE` file is carried into the install folder. |
| `MPL-2.0` | everything | File-level copyleft: changed MPL files stay under MPL. A game that uses them can still be sold. |
| `BSD-2-Clause`, `BSD-3-Clause` | everything | |
| `OFL-1.1` | font files inside an `asset_pack`, `template` or `sample` only | Needed for the starter pack's fonts (spec 61 § 4.3). Fonts may be bundled in a sold game; the font may not be sold by itself. |

Expression rules (`regia_library::license::accept`):

- `A AND B`: every operand must be accepted.
- `A OR B`: at least one operand must be accepted. The client shows "Available under `<accepted operand>`" and
  records that operand in the lockfile as `license_used`.
- `WITH <exception>`: refused unless the pair is listed in the policy. The default lists none.
- `LicenseRef-*`, `NOASSERTION`, `NONE` and unknown ids: refused.
- Refused by not being on the list, with a specific message: GPL, LGPL and AGPL (copyleft), CC-BY-SA (share-alike),
  every `-NC` license (no commercial use), every `-ND` license (no derivatives, which blocks use in a game), and any
  custom or proprietary license.

The check runs at several levels. The entry's `license` and the `generator.output_license` are checked. Inside the
archive, each pack's `licenses.ron` and every `*.provenance.ron` license are checked, and so is a plugin's
`Cargo.toml` `license`. For a plugin, the full dependency graph is checked with `cargo deny check licenses` against
`policy/deny.toml`, which mirrors the engine's own allow-list (docs/03). An archive whose inner licenses are not all
covered by the entry's expression is refused (`license_mismatch`).

Starter content stays stricter. Entries authored by `regia` from the starter pack (§ 7) also obey spec 61 § 4.3
(CC0-1.0 assets, MIT-0 code, OFL-1.1 fonts; no CC-BY).

## 4. Curation

### 4.1 Submission

A submission is a pull request that adds `entries/<author>/<package>/<version>.entry.toml`, plus
`authors/<author>.toml` for a new handle. The archive is hosted by the author on a host listed in
`policy/hosts.toml`; by default that means GitHub release assets, plus the other public forges the owner adds. The
`regia library new-entry <archive>` command writes a filled-in manifest from an archive: it computes the hash, size
and kind, and reads the inner manifests. `regia library check-entry <file>` runs the CI checks locally (§ 4.2).

### 4.2 CI checks on every pull request

These run on GitHub-hosted runners on `pull_request` (no secrets, read-only token), by calling the released engine
CLI pinned in the workflow:

| # | Check | Command | Refusal code |
|---|---|---|---|
| C1 | Schema, id and path agree, the file is new or only gains `yanked` from a maintainer | `regia library check-entry --schema` | `entry_*`, `entry_immutable` |
| C2 | The pull request author is listed in `authors/<author>.toml`; a new handle needs a maintainer | workflow step, GitHub API | `author_not_allowed` |
| C3 | Download: host allowed, size and SHA-256 agree, the archive unpacks through `regia_update::archive` (no links, no absolute or `..` names, entry and size caps) | `regia library check-entry --download` | `hash_mismatch`, `archive_refused` |
| C4 | Licenses (§ 3): entry, generator block, inner files, and `cargo deny` for plugins | `regia library check-entry --licenses` | `license_refused`, `license_mismatch` |
| C5 | Content: for `asset_pack`, `template` and `sample`, unpack into a scratch project and run the spec 32 validator with zero errors; samples also pass `ship_check` | `regia assets validate --json` | `assets_invalid` |
| C6 | Plugins build: `regia plugin check`, then `cargo build` against the oldest and the newest released engine inside `engine`, on Linux. Editor add-ons: the tool manifest parses, `[requires] regia` overlaps `engine`, and every declared platform has an archive. The Linux binary passes the tool handshake smoke (start, protocol hello, stop). | `regia library check-entry --build` | `plugin_build_failed`, `addon_manifest_invalid` |
| C7 | Screenshots: PNG, hash, size, dimensions, `alt` | `regia library check-entry --screenshots` | `entry_bad_screenshot` |
| C8 | `requires` resolve to entries in the index | `regia library check-entry --requires` | `requires_unresolved` |

Code from a submission (C5's import of its assets, C6's build and handshake) runs only on an ephemeral GitHub-hosted
runner that has no secrets. The library makes no claim that an entry is free of malware. The panel says in plain
words that plugins and editor add-ons are code from their author, run with the user's privileges (spec 57 § 2.7).

A maintainer approves every merge (`CODEOWNERS`). A green CI run is necessary but not enough: the reviewer checks
that the description matches the content and that the screenshots are honest.

### 4.3 Post-merge and scheduled jobs

- **Publish** (`push` to `main`): build, sign and deploy the snapshot to Pages. This is the only job that reads the
  catalog key.
- **Weekly** (`schedule`): fetch every non-yanked download and screenshot. A mismatch or a missing file opens a
  maintainer pull request that yanks the entry with reason `hash_changed` or `unreachable`. Then re-sign the snapshot
  so `expires_unix` moves forward.
- **Engine release** (manual dispatch after each engine tag): re-run C6 for every non-yanked plugin whose `engine`
  range includes the new version, and open an issue for each failure. The entry stays listed, because its range is
  the author's claim. Its `engine` range can only be narrowed by a new version.

### 4.4 Yanking

A maintainer pull request adds the yank table:

```toml
[yanked]
reason = "security"   # broken | security | license | takedown | author_request | hash_changed | unreachable
note   = "Archive replaced upstream; see SECURITY.md advisory 2027-003."
```

| Reason | Search and new installs | Locked installs (`sync --locked`) | Already installed |
|---|---|---|---|
| `broken`, `author_request`, `unreachable` | hidden | still allowed, with warning `entry_yanked` | kept, flagged in `outdated` |
| `security`, `hash_changed` | hidden | refused, `entry_withdrawn` | kept, flagged as a security warning in the panel and CLI; never deleted automatically |
| `license`, `takedown` | hidden | refused, `entry_withdrawn` | kept on disk (removing a user's files remotely is not the library's job), with a warning to remove them |

### 4.5 Takedown

`TAKEDOWN.md` describes the process: a notice to the project contact address, a yank with reason `takedown` within
two business days of a complete notice, the author's counter-notice, and a repeat-infringer rule (a handle with two
upheld takedowns loses publishing rights). The repository is hosted on GitHub, so GitHub's own process also applies.
Archives live on the author's host; a takedown yanks the entry, and the hosts handle their own copies. Phase 2 adds a
registered DMCA agent (§ 8.6, OWNER APPROVAL, a filing fee).

## 5. Install

### 5.1 One engine, three front ends

`regia_library` is a desktop tool crate, like `regia_asset_pipeline`. `regia_cli` and `regia_editor` depend on it.
No runtime crate does (AGENTS.md § 5, "the editor is desktop-only"). It owns snapshot sync and verification, search,
dependency resolution, install, update, remove, the lockfile and the cache. The CLI prints its results; with `--json`
it prints one JSON object per command, the same shape as the agent result. The panel calls the library directly on a
worker thread. Agent methods run the CLI as a job (§ 6.1).

### 5.2 CLI

```
regia library sync                         fetch and verify every index snapshot
regia library search <query> [--kind K] [--tag T] [--license L] [--all-engines] [--json]
regia library info <id> [--version V]
regia library install <id>[@<version>] [--vendor] [--into <dir>] [--archive <file>] [--yes]
regia library update [<id>] [--accept-changes]
regia library outdated
regia library remove <id> [--force]
regia library list                         installed entries (project + user)
regia library lock check                   lockfile vs installed files
regia library sync --locked                install exactly the lockfile (CI, teammates)
regia library credits                      write <project>/CREDITS.library.md from installed entries
regia library cache clean [--older-than <days>]
regia library new-entry <archive> | check-entry <file> [--schema|--download|--licenses|--build|--screenshots|--requires]
regia library keygen --out <seed-file>     maintainer step; prints the public key text
```

Version choice: the newest non-yanked, non-pre-release version whose `engine` range contains the running engine
version (`regia_core::engine_version`) and whose `requires` resolve. If no version fits, the command fails with
`engine_incompatible` and names the newest version and its range.

### 5.3 Install steps (no code runs at install)

1. Resolve the entry and its `requires`, in order, from the verified snapshot. Show kind, license, author, size,
   generator block and, for code kinds, the code warning. Ask for confirmation, or take `--yes` / `confirm: true`.
2. Take the archive from the cache by SHA-256, or download it into the cache. Download budget: the `regia_update`
   fetch defaults, with progress. Verify SHA-256 against the snapshot. A mismatch deletes the file
   (`hash_mismatch`).
3. Unpack into a staging folder next to the destination with `regia_update::archive::unpack`. No links, no absolute
   names, no `..`, entry and size caps.
4. Validate the staged files: the inner manifest parses (`regia-plugin.toml`, `template.ron`, `pack.ron`), the ids
   agree with the entry, and the inner licenses pass § 3. Nothing is executed. There is no `build.rs`, no cargo
   call, no tool start and no import hook. Plugins compile only when the user enables them, through spec 57 (`build`
   permission, capability review). Editor add-ons start only after the user grants them (work item
   `v094-addon-package`, R8 grants).
5. Swap the staged folder into place with one rename. For code kinds, hand the staged folder to
   `regia plugin install`, which writes its own install record.
6. Write the lockfile row or the user record, and add `ATTRIBUTION.md` lines (CC-BY, Apache `NOTICE`) to the credits
   list that `regia library credits` writes out.

**Installed is not enabled.** A plugin or add-on installed from the library is off until the user enables it.

Asset packs follow the spec 61 § 4.4 rules: installs are idempotent by content hash, asset ids stay stable through
the shipped `.meta` files, and a file the user changed is not overwritten (`skipped_modified`). A template already
bundled with the engine (spec 61) installs as a no-op, `already_bundled`, unless the library version is newer.

### 5.4 Lockfile

`<project>/regia-library.lock`, written by the library, meant to be committed:

```toml
format_version = 1

[[entry]]
id           = "regia.starter_core"
version      = "1.0.0"
kind         = "asset_pack"
index        = "default"
sha256       = "<64 hex digits of the archive>"
license_used = "CC0-1.0"
installed_to = "assets/library/regia/starter_core"

[[entry]]
id           = "acme.dialogue"
version      = "2.3.1"
kind         = "plugin"
index        = "default"
sha256       = "<64 hex>"
license_used = "MIT"
installed_to = "user:extensions/dialogue"   # "user:" = the user extensions folder; vendored plugins use a project path
publisher    = "acme"
```

Project-scoped kinds (`plugin`, `editor_addon`, `asset_pack`) are locked. Templates and samples are user-level and
live in the user record. `regia library sync --locked` installs exactly these versions and hashes from the cache or
the network, and never takes a newer version. A locked version missing from the snapshot fails with `lock_mismatch`.
A yanked one follows § 4.4. A hash that differs from the snapshot fails with `hash_mismatch`.

### 5.5 Update

`update` picks a newer version under § 5.2. When the new version changes `author`/`publisher` or `license`, or adds
code to a pack that had none, the command stops with `changes_need_review` and lists the changes. `--accept-changes`
(panel: a confirmation dialog) continues. Asset pack updates keep files the user changed (`skipped_modified`) and
report them.

### 5.6 Offline use

Everything except `sync` and downloads works from the last verified snapshot and the archive cache. The snapshot's
age is shown, and `stale` is set after `expires_unix`. `--offline`, or `[library] offline = true` in `Regia.toml`,
stops all network access. A command that needs the network then fails with `library_offline` and names the archive
it needed. Installing from a local archive works offline: `regia library install --archive <file> <id>@<version>`
checks the file against the cached snapshot's hash.

### 5.7 Clean uninstall

`regia library remove <id>`:

- `asset_pack`: refuses with `in_use` while project files reference the pack's asset ids, using the spec 32 reference
  graph (`DependencyGraph::referrers`), unless `--force` is given. It deletes unchanged files, keeps changed ones (reported as `kept_modified`),
  removes empty folders, and removes the lockfile row and the credits lines.
- `plugin`, `editor_addon`: runs `regia plugin uninstall` (which disables first) and removes the lockfile row. The
  grants in `Regia.toml` stay, as spec 57 defines.
- `template`, `sample`: a template folder is deleted. A sample project is the user's own project once created, so
  `remove` only drops the user record.

The archive cache is left alone. After `remove`, `regia library lock check` reports no difference.

### 5.8 Privacy

Phase 1 sends two kinds of request: a GET for each snapshot and a GET for each archive or screenshot. The
`User-Agent` is `regia-library/<engine version>`. Requests carry no project name, no user id and no telemetry, and
nothing is counted. The first `sync` tells the user once that archives come from the hosts listed for each entry,
and that those hosts see the requester's IP address.

## 6. Agent and editor surfaces

### 6.1 Agent methods (spec 23)

Protocol handlers never touch the network (spec 23 § 5, "Sandbox"). Methods that need the network run
`regia library … --json` as a job, the way `agent.cook` runs `regia cook --json` (ADR-7217). The handler starts the
child process; the child makes the requests. Jobs stream progress lines and end with the CLI's JSON object.

| Method | Kind | Permission | Params | Result keys |
|---|---|---|---|---|
| `library.status` | read | read | — | `indexes[] {name, serial, age_s, stale, offline}`, `cache_bytes` |
| `library.search` | read (cached snapshot) | read | `query`, `kind?`, `tags?`, `license?`, `all_engines=false`, `page=0`, `page_size=25` (<= 100) | `results[] {id, name, kind, version, license, author, summary, compatible, installed}`, `total` |
| `library.info` | read | read | `id`, `version?` | every entry field, `versions[]`, `installed_version`, `yanked` |
| `library.installed` | read | read | — | `entries[]` from the lockfile and the user record |
| `library.outdated` | read | read | — | `entries[] {id, installed, newest_compatible, changes[]}` |
| `library.lock_check` | read | read | — | `ok`, `differences[]` |
| `library.sync` | job `library_sync:<n>` | `network` | — | as `library.status` |
| `library.install` | job `library_install:<n>` | `assets`; plus `build` for `plugin`/`editor_addon`; plus `network` unless cached | `id`, `version?`, `vendor?`, `into?`, `confirm: true` | `installed[] {id, version, installed_to}`, `skipped_modified[]`, `credits_changed` |
| `library.update` | job | as install | `id?`, `accept_changes?`, `confirm: true` | `updated[]`, `changes_need_review[]`, `skipped_modified[]` |
| `library.remove` | mutating, offline | `assets` (+ `build` for code kinds) | `id`, `force?`, `confirm: true` | `removed[]`, `kept_modified[]` |
| `editor.library_panel` | view | read | `action: open\|close\|select`, `id?` | `open`, `selected` |

`network` is a new permission. It is not in the default profile; a user grants it in `.regia/agent.toml` or through
the editor's agent settings. No tool scope can grant it (the same rule as `tools`, ADR-1523). A mutating call without
`confirm: true` fails with `confirm_required`. On Android and iOS every `library.*` method returns
`library_desktop_only`.

Error codes (lowercase snake_case): `library_offline`, `library_desktop_only`, `index_unverified`, `index_rollback`,
`index_expired`, `entry_not_found`, `version_not_found`, `engine_incompatible`, `requires_unresolved`,
`license_refused`, `license_mismatch`, `hash_mismatch`, `archive_refused`, `download_failed`, `install_conflict` (an
installed plugin with the same id from another entry), `in_use`, `changes_need_review`, `entry_yanked` (warning),
`entry_withdrawn`, `lock_mismatch`, `confirm_required`, `manifest_too_new`, `unknown_field` (warning).

`book/agents/library.md` documents each method, its params, result keys, errors and recovery, with
`agent-examples` runs. `book/COVERAGE.md` gets one row per method. The new methods follow the editor-method checklist
(GUIDE_TOPICS, the allowed lists, schema).

### 6.2 Editor: the Library panel (desktop only)

`Window ▸ Library`, the Command Palette `window.library`, and a "More in the Library" link in the new-project wizard
and in the add-on manager all open the same panel.

- Top: a search field, kind tabs (All, Plugins, Editor add-ons, Asset packs, Templates, Samples), filters (license,
  tag, "compatible with this engine" on by default), the index status (age, stale, offline badge) and a `Sync`
  button.
- Results: a row-virtualized grid of cards showing the thumbnail, name, author, kind badge, license badge and an
  "Installed" or "Update available" badge. Thumbnails come from `thumbs/` and are decoded on a worker thread at most
  256 px per side, so the UI never decodes PNG on the main thread.
- Details pane: the screenshots with their `alt` text, the description, license (and attribution notice), author,
  source link, size, `requires`, the "Generated with …" line, the version list with yanks, and the code warning for
  code kinds. Buttons: `Install`, `Update`, `Remove`, `Open source page`, and `Reveal in Content Browser` for packs.
- Install and update show the same confirmation as the CLI, with a checkbox to accept listed changes, and a progress
  bar with cancel.

The panel calls `regia_library` directly. The parity test (§ 11) checks that each button and each agent method
produce the same lockfile and the same files. Every control has an accessible name, is reachable with Tab and uses
theme tokens. The panel lays out without clipped text at UI scales 1.0, 1.5 and 2.0. Search over 10,000 cached
entries stays under 5 ms in a release build (in-memory token index, built once per snapshot). `tracing` spans cover
sync, verify, unpack and the index build.

### 6.3 Same tools for everyone

| Action | CLI | Panel | Agent |
|---|---|---|---|
| Browse | `search`, `info` | grid, details | `library.search`, `library.info` |
| Install | `install` | `Install` | `library.install` |
| Update | `update`, `outdated` | `Update`, badges | `library.update`, `library.outdated` |
| Remove | `remove` | `Remove` | `library.remove` |
| Reproduce | `sync --locked`, `lock check` | lockfile status line | `library.lock_check` |
| Refresh | `sync` | `Sync` | `library.sync` |

## 7. Seeding: what is in the library on day one

All seed entries use the author handle `regia`. Their archives are release assets of `regia-library`, tagged
`content-<package>-<version>`. CI checks them like any other submission.

| Entry | Kind | License | Source |
|---|---|---|---|
| `regia.starter_core` | asset_pack | CC0-1.0 (fonts OFL-1.1) | spec 61 starter pack `core` |
| `regia.template_blank`, `_quick`, `_2d`, `_first_person`, `_third_person`, `_top_down`, `_ui_only`, `_net_game` | template | MIT-0 code, CC0-1.0 assets | spec 61 template matrix |
| `regia.sample_<name>` | sample | MIT-0 code, CC0-1.0 assets | the `samples/` projects the getting-started path picks for new users. The sample game of spec 61 § 3 was dropped (ADR-8588) and is added only if it is revived. |
| `regia.dialogue`, `regia.ui_extras` | plugin | MIT-0 | the example manifests of spec 57 § 4, packaged |
| `regia.tool_example` | editor_addon | MIT-0 | a minimal out-of-process tool (spec 19 § 9), built per desktop platform |
| generated asset packs made with generator tools | asset_pack | CC0-1.0 or MIT-0 | ordinary entries with a `[generator]` block and a generic provenance note |

Templates and the sample also ship inside the engine (spec 61). In the library they are found from one place and can
be updated between engine releases.

## 8. Phase 2: the paid marketplace (designed now, built in v1.0.x)

Phase 2 starts after the company is registered (early January). The design keeps phase 1 working unchanged: free
entries stay free, keep format 1 and never need an account.

### 8.1 Seller accounts and listings

- A seller is an author handle (§ 2.3) that has also completed seller onboarding: identity and payout details
  collected by the payment provider (§ 8.4), never by Regia's repository. Acceptance of the seller agreement is
  recorded.
- Recommended, no server: a listing is still a pull request that adds a format 2 entry with a `[commerce]` table
  (§ 9). The archive is not public. It is uploaded to the payment provider's file delivery, or to storage that Regia
  controls (**OWNER APPROVAL**, § 8.8 S1). The `download.sha256` stays in the public entry, so buyers can still check
  the bytes.
- The same CI checks run, against a review copy the seller uploads to a private review location (C3 to C7 need the
  bytes). Paid entries also need a `refund_policy` acknowledgment and at least one screenshot.

### 8.2 Pricing

Prices are in USD, from 0.99 to 999.99, in steps of 0.01. Regional prices and currency conversion come from the
provider. Sales and discounts are optional `[commerce.sale]` windows with a start, an end and a percent; at most 4
per year per entry. A price of 0 is not a paid entry: free entries use format 1.

### 8.3 What the buyer gets: license tiers (proposed, maintainers and counsel decide)

| Tier | Who may use it | Shipping rights |
|---|---|---|
| Standard (per seat) | One named person, in any number of projects | Ship the item inside any number of packaged games (cooked or packed into the game's content), commercially, with no royalty. Do not redistribute the item's source files on their own or inside another asset pack, template or sample. |
| Project (unlimited seats) | Everyone working on one named project | As Standard, limited to that project and its sequels, patches and DLC |

Code entries (plugins, add-ons) use the same tiers. Their source may ship inside a game's source release only when
the game's own source is not a competing asset or tool product. The library shows the tier text on the details page
and in the lockfile (`license_used = "LicenseRef-Regia-Marketplace-Standard"`, accepted only for format 2 entries
that have `[commerce]`).

### 8.4 Payments and tax: options (no vendor commitment)

As a marketplace, Regia sells other people's goods. In many places, including EU VAT rules for digital services sold
through platforms and the marketplace-facilitator laws of many US states, the platform is treated as the supplier for
tax purposes. That pushes toward a design where one party is the seller of record for every sale. Counsel must
confirm this for the company's real situation before launch.

| Option | How it works | Who handles VAT and sales tax | What Regia must do | Server needed |
|---|---|---|---|---|
| A. Merchant of record (MoR) reselling the catalog | The MoR sells to the buyer and is the seller of record. It pays Regia, and Regia pays sellers. | The MoR calculates, collects and remits tax in the countries it covers. | Confirm that the MoR's terms allow reselling third-party digital goods. Pay sellers: seller tax forms (for example W-9/W-8 in the US), payout fees, payout schedule. | None for checkout and tax. Payouts are a back-office process. |
| B. Payment processor with connected accounts | Each seller onboards as a connected account. A charge is split at payment time into the seller's share and Regia's fee. The processor runs identity checks and payouts. | The processor may calculate tax as an add-on service, but registering and filing stay with Regia (as the marketplace) or the seller. That means OSS/VAT registration and filings in US states above their thresholds, possibly through a tax-compliance service. | Tax registration and filings (or a paid compliance service, **OWNER APPROVAL**). Handle disputes. | A small webhook endpoint to grant entitlements after payment (**OWNER APPROVAL**, § 8.8 S1). |
| C. Link-out only | The catalog lists a paid entry with a link to the seller's own storefront. Regia handles no money. | The seller and the seller's provider. | Nothing financial. The cut needs a referral agreement or invoicing, which is weak and hard to enforce. | None |

Examples in each category, not evaluated: MoR services for digital goods (A); general processors with marketplace or
connected-account products (B); storefront platforms that sellers already use (C). Recommendation: **A**, if a MoR's
terms allow a multi-seller catalog; otherwise **B** with a tax-compliance service. C is the fallback if neither works
by launch.

### 8.5 Entitlements and DRM-free downloads

- After a purchase, the buyer gets a license key (A: from the MoR's license-key feature; B: from the S1 endpoint).
  The client stores it in the OS credential store, never in the project or the lockfile.
  `regia library login <key>` and the panel's "Add purchase" dialog take it. Agents never see keys: `library.*`
  results show only `owned: true|false`.
- The key is used only to get a download URL for the archive (through the provider's license API, or S1). The
  archive is a plain `.tar.gz`, checked against the public `sha256`. There is no runtime check, no online
  activation, and nothing in the game or editor ever calls home for a paid item. Builds, CI caches and offline
  reinstalls from the archive cache work like free entries.
- `sync --locked` on a teammate's machine needs that teammate's own seat key (Standard tier) or the project key
  (Project tier). Without one it fails with `entitlement_required` and names the entry. The archive cache can be
  shared inside a studio under the Project tier.

### 8.6 Refunds, takedown and disputes (proposed)

- Refunds: within 14 days of purchase when the item was not downloaded, or when it does not work as described on a
  compatible engine version. Where the law gives a wider right (for example consumer withdrawal rules), that wins.
  When the MoR's policy is stricter for buyers, it applies. A refund revokes the key. Already downloaded files stay
  on the buyer's disk, but the license ends.
- Takedown: the § 4.5 process plus a registered DMCA agent for the company (**OWNER APPROVAL**: a filing fee and a
  renewal). A takedown yanks the entry, stops new sales and holds the seller's balance for that entry until the
  notice is resolved.
- Chargebacks: handled by the provider. Fraud losses come out of Regia's share, not the seller's, unless the seller
  caused them.

### 8.7 Reviews and ratings

Only verified buyers can review (one per purchase, editable, the seller can reply once). Options: (a) the provider's
own review feature, if it has one; (b) a small review service (**OWNER APPROVAL**, § 8.8 S3); (c) no ratings, with
links to the entry's issue tracker. Free entries never get ratings, because phase 1 has no accounts. Recommendation:
(c) at launch, then (b) when the volume justifies it.

### 8.8 Revenue split and spending items

The split is a parameter, not a constant: `policy/commerce.toml` in the index, read by CI and shown on every listing.

```toml
seller_share_bps = 8800        # proposed: sellers get 88 %, Regia 12 %
fees_inside_regia_share = true # payment and MoR fees come out of Regia's 12 %, not the seller's 88 %
free_listing_fee_bps = 0       # free listings are always free
# founding_seller = { seller_share_bps = 9500, months = 6, listed_before = "YYYY-MM-DD" }   # optional offer, proposed
```

Reference points (public figures): one large engine store pays sellers 88 %; another engine store pays 70 %; a large
indie storefront lets sellers choose the store's share, defaulting to 10 %. The proposal is **88/12, with payment
fees inside Regia's share**. It is written as proposed; the maintainers decide. Note the cost: with fees inside the 12 %,
a MoR fee in the usual single-digit-percent range leaves Regia a few percent per sale.

Items that need owner approval, each decided on its own:

| # | Item | Kind | When |
|---|---|---|---|
| S1 | Entitlement/download endpoint and private archive storage (only if the provider's file delivery and license keys are not used) | server + monthly cost | Option B, or A without file delivery |
| S2 | Seller web portal (instead of pull-request listings) | server | Only if PR listings prove too hard for sellers |
| S3 | Review service | server | Later, § 8.7 |
| P1 | MoR or processor fees | per-transaction spending | Any paid option |
| P2 | Tax-compliance service, registrations and filings | spending | Option B |
| P3 | DMCA agent registration | spending (small fee) | Before paid launch |
| P4 | Counsel: seller agreement, buyer EULA tiers, refund terms, tax position | spending | Before paid launch |
| P5 | Business bank account for payouts | account | Option A |

## 9. Paid entries without a format break

- **Entry format 2** adds one optional table, `[commerce]`:

  ```toml
  format_version = 2
  # ... every format 1 field ...
  license = "LicenseRef-Regia-Marketplace-Standard"

  [commerce]
  price_usd   = "24.99"                 # string, two decimals, avoids float rounding
  tiers       = ["standard", "project"]
  project_price_usd = "99.00"           # required when "project" is offered
  listing     = "<provider listing id>"
  storefront  = "https://..."           # checkout page; https only
  refund_policy_ack = true
  ```

- `migrate_entry_v1_to_v2` (in `regia_library::format`) is lossless: every v1 field carries over, and a v2 entry
  without `[commerce]` is a free entry. CI and the format 2 reader use it. A v2 file without `[commerce]` is refused
  in the index (`entry_needless_v2`), so free entries stay at format 1 and older clients keep reading them.
- **Snapshots split by format:** the publish job writes `snapshot/v1/index.json` with free entries only, all in
  format 1, exactly as before, and `snapshot/v2/index.json` with every entry. Engines from before phase 2 keep
  reading v1, never see a paid entry and never hit `manifest_too_new`. Engines from phase 2 on read v2.
- The lockfile and the user record do not change: a paid entry is pinned by the same id, version and hash. Keys are
  never written to project files. `regia upgrade-project` has nothing to migrate.
- The license check (§ 3) accepts `LicenseRef-Regia-Marketplace-*` ids only in format 2 entries that have
  `[commerce]`.

## 10. Risks

| Risk | Mitigation |
|---|---|
| Catalog key leaks from CI | Key used only by publish and schedule jobs, never on PR events. It is separate from the release key. Two pinned keys allow rotation in a patch release. Clients that have not updated still trust the old key until they do. |
| An author swaps archive bytes after merge | The hash is pinned in the signed snapshot, the client refuses changed bytes, and the weekly job yanks the entry. |
| Malicious plugin or add-on code | Installed is not enabled. Enabling goes through spec 57's build permission and capability review, and add-on grants. The panel states the trust model plainly. The library claims no scanning. |
| License laundering (CC-BY-NC sources inside a CC0 pack) | Inner license checks, the generator block's `output_license`, human review, the `license` yank and takedown. |
| Link rot | Weekly reachability job; the archive cache keeps locked projects working. |
| Schedule (v0.9.5 change budget) | § 12 sizes phase 1 at 10.5 lane-days (critical path 6). § 12.3 lists the cut order. |

## 11. Acceptance (phase 1)

Every item below fails on base `e660c6eb6f` (no `regia_library`, no `regia library` command, no `library.*` methods,
no Library panel).

1. `regia_library::format` round-trips the § 2.2 example. Each row of the field-rules table refuses with its code.
   Unknown keys warn in client mode and fail in index mode.
2. The license policy accepts every allow-list id and the listed `OR` cases, and refuses GPL-3.0, LGPL-2.1,
   AGPL-3.0, CC-BY-SA-4.0, CC-BY-NC-4.0, CC-BY-ND-4.0, `LicenseRef-Custom` and `NOASSERTION`. `MIT OR GPL-3.0` is
   accepted with `license_used = "MIT"`. OFL-1.1 is refused outside font files.
3. Snapshot verification: a test key signs a snapshot and it verifies. A tampered `signed` fails `index_unverified`.
   A release-context signature fails. A lower serial fails `index_rollback`. An expired download fails
   `index_expired`. An expired cached snapshot still searches with `stale: true`.
4. Install of a fixture asset pack from a local test server (`regia_update::test_server`) puts the files under
   `assets/library/`, writes the lockfile row, and is idempotent. A second install changes nothing; a changed file
   gives `skipped_modified`. A wrong hash gives `hash_mismatch` and leaves no files. An archive with a link, an
   absolute name or a `..` name gives `archive_refused` and leaves no files.
5. Plugin install calls `regia plugin install` and leaves the plugin disabled. No process starts and no cargo runs
   during install; a test spawn hook counts zero child processes besides the download.
6. `remove` restores the project tree byte for byte (a fixture tree hash, before install and after remove), except
   for kept changed files. `in_use` refuses while a level references a pack asset.
7. `sync --locked` on a fresh cache directory with the network off and the archive cache seeded installs the locked
   set. With the cache empty it fails `library_offline` and names the archive.
8. Yank behavior table (§ 4.4): one test per row.
9. Agent: each `library.*` method answers with the documented keys. `library.install` without `confirm` fails
   `confirm_required`, and without the `network` permission (archive not cached) fails as denied. The book page and
   COVERAGE rows exist (`cargo xtask book-check`).
10. Parity: installing through the panel (headless editor, button press) and through `library.install` produces
    identical lockfiles and file trees.
11. Panel: screenshots at UI scale 1.0, 1.5 and 2.0 through the agent protocol, keyboard-only install, and search
    over 10,000 synthetic entries under 5 ms (release build, measured; the dev-build test bound is 50 ms).
12. Index CI: the workflows run against a fixture index with one good entry and one entry per refusal code, and each
    gets the expected verdict. `actionlint` passes. The publish workflow has no `pull_request` trigger.
13. Seed: every § 7 entry passes `regia library check-entry` (all checks) on Linux.

Android and iOS: the library does not build into runtime crates. `cargo ndk -t arm64-v8a check -p regia` still passes,
and `library.*` returns `library_desktop_only` in a device-side protocol test.

## 12. Implementation lanes

### 12.1 Phase 1 (pre-alpha, v0.9.5)

| # | Lane | Scope | Size | Depends on | Crates | Acceptance (fails on base) |
|---|---|---|---|---|---|---|
| 1 | `v095-library-format` | New crate `regia_library`. Entry v1, snapshot v1, lockfile v1 and user record v1 types, parse and validate. License policy and SPDX expression check. `verify_envelope` with a size cap in `regia_update`. `docs/formats` pages, corpus fixtures, fuzz targets, format-hash rows (batch 4). docs/03 row. | M, 2 lane-days | — | `regia_library` (new), `regia_update` | § 11 items 1–3 |
| 2 | `v095-library-client` | Sync, cache, search, resolve, install, update, remove, lockfile, offline, credits. CLI `regia library …` with `--json`. Code kinds delegate to `regia plugin install`. | M, 2 lane-days | 1; `v094-addon-package` merged | `regia_library`, `regia_cli` | § 11 items 4–8 |
| 3 | `v095-library-agent` | `library.*` methods as CLI jobs, the `network` permission, schema, `book/agents/library.md`, COVERAGE rows, agent-examples | S, 1 lane-day | 2 | `regia_agent`, `regia_editor` (job host), book | § 11 item 9 |
| 4 | `v095-library-panel` | Library panel, wizard link, add-on manager link, thumbnails on a worker thread, accessibility, `editor.library_panel` | M, 2 lane-days | 2 (3 for the parity test); `v094-addon-manager-dock` | `regia_editor` | § 11 items 10–11 |
| 5 | `v095-library-index-ci` | The index repository content, prepared in the engine repo under `tools/library-index/` for the owner to push: workflows (PR checks C1–C8, publish, weekly, engine-release), `check-entry`/`new-entry`/`keygen` subcommands, policy files, CONTRIBUTING/TAKEDOWN/SECURITY | M, 2 lane-days | 1 (and 2 for `check-entry --download`) | `regia_cli`, `regia_library`, CI YAML | § 11 item 12 |
| 6 | `v095-library-seed` | Package the § 7 seed entries, write their entry files, run every check | S–M, 1.5 lane-days | 5; spec 61 templates and starter pack built | `tools/library-index/`, packaging scripts in xtask | § 11 item 13 |

Total: **10.5 lane-days.** The critical path is 1 → 2 → 4 = 6 lane-days; lane 5 runs beside lane 2, and lanes 3 and
6 beside lane 4. Maintainer steps (§ 2.1) are needed before the first real publish, not before the lanes start: lanes test
with a test key and a local test server.

### 12.2 Phase 2 (v1.0.x, after the company is registered and the § 8 decisions)

Phase 2 lanes are named `v10x-market-*`, not `v095-`, because they are not part of v0.9.5.

| # | Lane | Scope | Size | Depends on | Crates | Acceptance |
|---|---|---|---|---|---|---|
| 7 | `v10x-market-format` | Entry format 2 with `[commerce]`, `migrate_entry_v1_to_v2`, snapshot v2 alongside v1, `LicenseRef-Regia-Marketplace-*` rule, `policy/commerce.toml` | S, 1 lane-day | phase 1 | `regia_library`, `tools/library-index` | v1 clients read `snapshot/v1` unchanged; v2 round-trips; `entry_needless_v2` |
| 8 | `v10x-market-entitlements` | License-key storage in the OS credential store, `regia library login`, provider license API client for download URLs, `entitlement_required`, `owned` in results, panel "Add purchase" | M, 2 lane-days | 7; § 8.4 option chosen | `regia_library`, `regia_cli`, `regia_editor` | A paid fixture installs with a test key and refuses without one; keys never appear in project files or agent results |
| 9 | `v10x-market-checkout` | Panel Buy button opening the provider checkout, receipt return, sale windows, price display | M, 2 lane-days | 8 | `regia_editor`, `regia_library` | A provider sandbox purchase ends with the item owned (a provider sandbox account is an maintainer step) |
| 10 | `v10x-market-seller-flow` | Private review copy upload, seller onboarding checklist, paid-entry CI, payout report export | M–L, 3 lane-days | 7; S1 decision | `tools/library-index`, CI YAML | Paid-entry PR fixture passes and fails on the right codes |
| 11 | `v10x-market-backend` | **Only if S1 is approved**: webhook to entitlement endpoint, private storage, signed short-lived download URLs | L, 4 lane-days | S1 approval | a new service outside the engine workspace | Endpoint tests against the provider sandbox |
| 12 | `v10x-market-legal-docs` | Drafts for counsel: seller agreement, buyer license tiers, refund terms, takedown with DMCA agent | S, 1 lane-day (docs) | P4 | docs | Counsel review recorded by the owner |

Phase 2 total: **9 lane-days without the backend; 13 with it.**

### 12.3 If v0.9.5 runs over budget

Cut in this order, keeping the visual path for new users: (1) lane 6's add-on and plugin seeds move to v1.0.x (the
templates, sample and starter pack stay); (2) the weekly and engine-release jobs of lane 5 move to v1.0.x (the PR
checks and publish stay); (3) the panel's screenshot gallery falls back to the first screenshot only. The panel
itself, the CLI and the agent methods are not cut. The maintainers asked that new users have a visual path.

## 13. Project decisions and questions

Decided (2026-12-12): free catalog first and before the alpha; paid listings with a revenue share after the company
is registered; agent and user use the same tools; visual path plus agent; Rust stays, with no new scripting language.

Open, for the owner:

1. Revenue split: 88/12 with fees inside Regia's share (proposed), or another value. Founding-seller offer: yes or no,
   and its terms.
2. The license allow-list as written, including OFL-1.1 for fonts only, and CC-BY with mandatory attribution.
3. The payment option (§ 8.4 A, B or C), after counsel's tax opinion.
4. The license tiers and shipping rights (§ 8.3), after counsel.
5. The spending items S1–S3 and P1–P5, each on its own.
6. Maintainers for the index repository besides the owner.

Phase 1 maintainer steps (no spending): create `regia-library`, enable Pages, generate the catalog key and store it as an
Actions secret, put the public key text into the lane 1 constant, and name the maintainers.

Source: an original composition of Regia's own specs (23, 32, 40, 57, 61, 94, 138) and crates (`regia_update`).
Public references: the SPDX License List and expression syntax (spdx.org), Semantic Versioning 2.0.0, Ed25519 (RFC
8032, through `ring`), and the public specification of The Update Framework for the snapshot serial and expiry
rules (rollback and freeze protection). No other engine's store or source is used as a model.
