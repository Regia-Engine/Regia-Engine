# Texture tier packages

Use `regia cook --texture-tier LOW=1024 --texture-tier HIGH=2048 --texture-tier ULTRA=0`
to produce smaller texture downloads without another texture encode (ADR-8059). This is a CLI
cook option; runtime inspection uses the existing agent methods below. No protocol schema changes.

Each tier is a complete directory under `build/paks/<platform>/texture_tiers/<NAME>/`, using the
same chunk names, asset IDs and existing content formats as the ordinary output. `textures.fpak`
in LOW contains reduced textures; a small texture's cooked bytes are unchanged. `ULTRA=0` copies
every original pak byte for byte, and an omitted flag changes no ordinary output. Registry records keep their tags/dependencies and report reduced cooked sizes. Reduced tier manifests
have distinct build IDs and updated file/resume-block hashes; `ULTRA=0` preserves the ordinary manifest too. Both `CookedTexture` (KTX2 mip chains, trimmed without re-encoding) and `CookedImage` (RGBA8 images, box-filtered down to the tier edge) entries are
reduced when a cooked standard material references them from a capped base color, normal,
ORM, emissive or packed detail albedo/normal slot (ADR-8144). References resolve across chunks,
by asset id or manifest path. Unreferenced textures and other material slots remain full size.
UI usage, HDR/float textures, cubes/arrays/volumes, terrain VT tiles and tails, HLOD atlases,
and voxel assets always keep their full cooked bytes, even if a material references them.
Embedded terrain/lightmap data stays as cooked. Author UI textures with
`usage: Some(ui)` in their import settings; a color texture shared with a capped material is
otherwise eligible. No new per-texture setting or source-format migration is required.

## Verification recipe

1. Cook the source once, then run the same cook with the tier flags. Warm-cache inputs stay
   skipped; the tier step copies mip payloads. The full cached chain remains intact.
2. Select LOW's directory as the host's content directory. Keep its manifest, maps and registry
   siblings together. For a downloadable chunk, use `content.set_source` and `content.request`
   for its logical name, then inspect `content.progress` until it is installed/mounted. The
   source must serve that tier's manifest build ID. Do not install full and reduced alternatives
   together. Normal `regia package` selects full output; tier staging is the host's choice.
3. Read `content.chunks` / `content.chunk`: names and asset counts are unchanged, while texture
   chunk sizes and hashes reflect LOW. `content.why` still reports the original assignment rule.
4. Have the host load the texture with `AssetServer::load_texture`, then call
   `assets.status {"asset": "assets/large.png"}` and `assets.cooked_pack {"inspect": true}`.
   Expect `state == "loaded"`, `errors == 0`, a texture pak load and `loads.cache_loads == 0`.
   The automated CLI test performs these inspection calls through the real agent transport
   against a game directory with no sources or cooked cache. The existing `assets.load`
   command and ID-based status lookup require a development cooked manifest, so use the host's
   loader and path-based status for pak-only tests.
5. In a rendered host, `assets.texture_memory` reports resident texture sizes. The runtime cap
   still applies, including when `.meta` disables streaming; it cannot recover discarded mips.

`--lightmap-tiers` can be combined with texture tiers, but remains a separate derivation in
`lightmap_tiers/<tier>/` in the cooked cache plus `lightmap_tiers.json`. It does not pack those
lightmap variants into these directories. A cook that writes at least one tier removes a
`texture_tiers/<NAME>/` directory whose stamp is missing or names another source, when that name
was not requested. A directory whose stamp still matches the ordinary chunk set is left in place.
Each requested directory replaces its old version only after it has been completely written; a
failure leaves that tier's previous version intact and does not remove the others.

## Incremental cooks and stale tiers (ADR-10205)

Every finished tier directory holds a small `texture_tier.stamp` text file: the build id and a
hash of the ordinary content manifest it was cut from (so of every chunk's size and hash and of
the copied map, why, host and trust files), and the tier's name, cap and pak options. A later
cook with the same `--texture-tier` flags over an unchanged source finds a matching stamp, the
manifest, the expected file set and each chunk's length and content digest, and leaves the tier
alone (`texture tier is current` at info level; its paks are still reported). Any recook of the
source, a changed cap or compression, an unexpected file in the directory, a missing or short
chunk, or a chunk whose bytes differ from its digest rebuilds it. Source chunks are hashed when
a tier is built; the skip hashes each tier chunk the same way, so a same-size edit of a tier pak
is rebuilt.

A tier directory you did not ask for in this cook is left alone when its stamp names the ordinary
chunk set beside it. If its stamp names a different source, or it has no stamp (written by an
older Regia), the cook warns `texture_tier_stale` and removes that directory after the requested
tiers have been written. An empty tier list does no I/O and removes nothing.

## Capped sizes, VT tiles and trust

- **Terrain VT tiles are never reduced**, whatever the cap. A cap below 256 therefore leaves the
  256-texel tiles at their cooked size, so the slot index the terrain streamer reads stays true.
  `LOW=128` reduces a material map to 128 and leaves the tiles alone. The same holds at caps of
  256 and above: VT bytes are not part of a tier's saving.
- **A reduced tier's manifest is new, unsigned and compatible with nothing.** Its build id
  differs from the ordinary build's, any existing `content-manifest.ron.sig` was made for other
  bytes, and `compatible_with` is cleared (DLC cooked against the ordinary build does not match it).
  Sign each tier you publish with `regia assets sign build/paks/<platform>/texture_tiers/LOW --key
  <key>` (see [content trust](content-trust.md)), and set `compatible_with` again in the
  manifest the host publishes if DLC must accept the tier. `ULTRA=0` keeps the ordinary manifest
  and build id byte for byte, but the signature file is not copied: sign that directory too.

## CLI failures and warnings

| Code | Cause and action |
|---|---|
| `texture_tier_invalid` | Use `NAME=MAX_EDGE_PX` with an unsigned 32-bit cap, `0` for full resolution. Names: ASCII letter followed by letters/digits/`_`/`-`, up to 40 characters, excluding Windows device names. The flag cannot accompany a cache action. |
| `texture_tier_duplicate` | A name appears twice, ignoring case. Request each tier once. |
| `texture_tier_missing_mip` | Warning: no authored mip meets the edge cap. The entire cooked texture stays byte-identical, and other textures still reduce. Warns once per asset id per cook, across requested tiers and duplicate chunks. Supply a longer source chain to reduce that asset; no strict flag is needed. |
| `texture_tier_supercompressed` | A texture needing reduction has BasisLZ/Zstd/ZLIB or no concrete format. Recook its source to a runtime-supported format. |
| `texture_tier_ktx2` | Invalid container, dimensions, DFD or mip payload. Restore or recook the cached asset. |
| `texture_tier_image` | Invalid cooked RGBA8 image payload (`CookedImage`). Restore or recook the cached asset. |
| `texture_tier_manifest` | Ordinary paks are missing or differ from their manifest. Finish a successful ordinary cook. |
| `texture_tier_stale` | Warning: a `texture_tiers/<NAME>/` directory was not cut from the chunk set beside it (older build id, or no stamp). After the requested tiers are written, that directory is removed. A directory still cut from this source is left in place. |

An eligible texture can therefore exceed the requested cap when its authored chain is too short.
Invalid containers and unsupported supercompression remain errors; they are never treated as a
missing-tail warning. I/O failures include the tier and underlying error. CLI errors exit nonzero; these are CLI
messages, not new RPC error codes. Existing agent failures keep their documented codes in
[cooked packs](cooked-packs.md) and [content chunks](content-chunks.md).

Tests: `cargo test -p regia_asset_pipeline --lib texture_tiers` and
`cargo test -p regia_cli --test texture_tiers`. They cover a 4096 BC7 chain at 1024/2048,
retained mip byte equality, runtime loading, small/full/default byte identity, metadata/alignment,
NPOT/array/cube/block layouts, malformed inputs, manifests, failed-write preservation and agent
inspection. No golden images or GPU card are needed.

The mixed-consumer regression also verifies byte identity for UI, HDR, cubes, HLOD,
voxel-far, terrain VT and unreferenced textures, beside a reduced 4096 material map.
`cargo test -p regia_cli --test texture_tier_missing_tail` packages a parsed one-level 2048 DDS
beside a 4096 BC7 chain and verifies byte identity, retained mip bytes and one warning across
two tiers and duplicate chunks. It packages authored levels directly: the default importer
rebuilds a single ordinary DDS level into a full chain, while multi-level DDS imports can
retain an incomplete authored chain.

## A build profile that ships a tier (ADR-10537)

A `[profiles.<name>]` table in `Regia.toml` can name the texture tier its cook or package ships:

```toml
[profiles.low]
entry_levels = ["levels/main.level.ron"]
texture_tier = "LOW=1024"   # same NAME=MAX_EDGE_PX as --texture-tier
```

### Build profile serialization and CLI override precedence (ADR-15746)

`regia_cli::manifest::BuildProfile` derives both `Serialize` and `Deserialize` (omitting `target`,
`lightmap_tier` and `texture_tier` when `None` so default and pre-existing manifests stay compact
and unchanged). `Manifest::save_profile` validates the profile and updated manifest before
atomically replacing `Regia.toml`, so a malformed `texture_tier` fails with `texture_tier_invalid`
without modifying the file on disk. `regia upgrade-project` preserves `[profiles.<name>] texture_tier`
verbatim across engine-pin updates.

- **`regia cook --profile <name> [--texture-tier NAME=MAX_EDGE_PX...]`**: resolves `[profiles.<name>]`
  before cooking and passes its `texture_tier` to the tier cook when no CLI `--texture-tier` flag is
  given. Passing one or more `--texture-tier` flags on the CLI overrides the profile's `texture_tier`.
  A profile without `texture_tier` (legacy default) and a server profile emit no tier paks; an
  explicit `--texture-tier` on a server profile or with a `cache` action is refused with
  `texture_tier_invalid` before touching the cache or paks.
- **`regia package --profile <name> [--texture-tier NAME=MAX_EDGE_PX]`** (or `agent.package {"profile": "low"}`):
  writes the profile's ordinary `build/profiles/low/paks/<platform>/base.fpak`, derives the effective
  tier chunk set from it into `texture_tiers/<NAME>/` beside it with the same tier cook as
  `regia cook --texture-tier` (same eligibility, codes and warnings as above), and stages that tier's
  `base.fpak` and registry into the package instead of the ordinary pak. Passing `--texture-tier` on
  the CLI overrides `[profiles.<name>] texture_tier` (cleaning any stale tier directory from an
  earlier run) and also applies to built-in client profiles (`dev`, `shipping`). `regia package --dry-run`
  prints `texture tier: <NAME>=<MAX_EDGE_PX> (profile)` or `(cli override)`. Without a tier the
  profile pak is byte for byte what it was before the key existed, and a tier directory an earlier
  run left is removed. A server profile (`target = "server"`) ignores `[profiles.<name>] texture_tier`
  and refuses an explicit CLI `--texture-tier` with `texture_tier_invalid` before clearing staged
  content. A profile stores one tier; for several downloads, use one profile per tier or pass
  multiple `--texture-tier` flags to `regia cook`. No new agent method: check the staged package
  with the inspection recipe above.

A bad value fails the manifest load (and `agent.package` / `regia cook --profile`) with
`texture_tier_invalid` and the context `[profiles.<name>] texture_tier`. Tests:
`cargo test -p regia_cli --lib kib_build_profile_tier`,
`cargo test -p regia_cli --bin regia kib_build_profile_tier`,
`cargo test -p regia_cli --test texture_tiers kib_build_profile_tier`,
`cargo test -p regia_project_upgrade --lib kib_build_profile_tier`, and
`cargo test -p regia_cli --bin regia texture_tier` (the LOW chunk set, save/load round-trip,
CLI override precedence, refusals/rollback, and the pinned v0.7.0 bytes of a profile without the key).
