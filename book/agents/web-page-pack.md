# Page packs: a scene for a web page (agents)

A page pack is the folder `regia package --target web` writes for a website: the game's wasm, its JavaScript loader, a
manifest and one cooked scene in chunk files (ADR-17446). This page shows how to build one and how to serve it.

A game reads its own page pack with [`WebPagePack`](#read-the-pack-in-your-game). The engine does not put the scene on
screen by itself yet: your game decodes the assets and draws them.

## Build one

Cook the project first ([Cook a project](../how-to/create/cook-a-project.md)), then name the scene and the cooked files
in `Regia.toml`:

```toml
[web.page]
name = "beach"
scene = "assets/scenes/beach.glb#prefab/model"
packs = ["cooked/beach.fpak"]
geometry = ["cooked/rocks.vgpack"]
startup = ["assets/textures/", "assets/sounds/waves.ogg"]
```

| Key | Meaning |
|---|---|
| `name` | scene name: letters, digits, `.`, `_`, `-` |
| `scene` | the asset to open first, by its path in the cooked files |
| `packs` | cooked `.fpak` files, relative to the project; at least one |
| `geometry` | cooked web geometry packs (`.vgpack`); optional, shipped without being read |
| `startup` | asset paths, or folders ending in `/`, that load before the scene is shown; optional |

```sh
regia package --target web --profile shipping --project my_game --out dist/web
```

A glTF model cooks to several assets. `#prefab/model` is the one that holds its node tree. `regia cook` does not pack
`.level.ron` files, so a level cannot be the `scene` of a pack it wrote: the package is refused with
`web_page_scene_missing`.

The tools, budgets and checks are those of [Browser games](web-games.md#packaging). Source assets in `assets/` stay on
the build machine.

## Layout

| Path | What it is |
|---|---|
| `index.html` | a small page that starts the game |
| `single/game.js` | the JavaScript loader: a module that exports the wasm setup and `start_web` |
| `single/game.wasm` | the game |
| `regia-web-package.json` | the manifest: every file with its size and hash ([format](../../docs/formats/web-package.md)) |
| `regia-web-scene.json` | the scene index: assets, chunk hashes and the startup set ([format](../../docs/formats/web-scene.md)) |
| `packs/*.c00000` and on | the cooked files, in chunks of at most 256 KiB |
| `host/_headers` | the response headers, as a `_headers` file |
| `host/nginx.conf` | the same headers for nginx |
| `host/diagnostics.html` | a page that reports what the host sends |

A shipping package also has `.br` and `.gz` copies of the loader and the wasm.

## Serve it

A page is cross-origin isolated only when the host sends the right headers. Without them the browser turns off shared
memory and precise timers.

| Header | Value | Where |
|---|---|---|
| `Cross-Origin-Opener-Policy` | `same-origin` | the page |
| `Cross-Origin-Embedder-Policy` | `require-corp` | the page |
| `Cross-Origin-Resource-Policy` | `same-origin` | every file the page loads |

The recipes send all three on every file, which is valid and simpler to set up. They also set the content types, and
the caching: `packs/` files are cached for a year because their names carry a hash, everything else is checked again on
each visit.

1. Serve over HTTPS. `localhost` works without it.
2. Give the host the headers:
   - **A static host that reads `_headers`:** copy `host/_headers` to the root of the site's asset folder. If the package
     sits in a subfolder such as `/demos/beach/`, put that folder in front of every path in the file.
   - **nginx:** include `host/nginx.conf` in the `server` block. For a subfolder, put the folder in front of the
     `location ^~ /packs/` and `location = /` paths.
   - **A Worker or another program that builds responses:** set the headers in its code. A `_headers` file usually
     applies only to files the host serves by itself.
3. Open `host/diagnostics.html` on the real host. `crossOriginIsolated` must be `true` and no row may say `WRONG`.

### Put the scene in your own page

The page with the canvas is the one that has to be isolated, so send the first two headers with **that** page. Then:

```html
<canvas id="game" width="1280" height="720"></canvas>
<script type="module">
  import init, { start_web } from "/demos/beach/single/game.js";
  await init({ module_or_path: new URL("/demos/beach/single/game.wasm", location.href) });
  await start_web(document.getElementById("game"), "auto", 0);
</script>
```

Isolation affects the whole page:

- Every image, script, font and frame from another origin needs its own `Cross-Origin-Resource-Policy: cross-origin`
  header, or CORS and a `crossorigin` attribute. The browser blocks the rest.
- The page loses contact with popups it opens on other origins, such as sign-in windows. Put the demo on a page without
  them.
- A page inside an `iframe` is isolated only when the outer page is isolated too and the frame has
  `allow="cross-origin-isolated"`.

If the package is on another origin than the page, change `Cross-Origin-Resource-Policy` to `cross-origin` (or
`same-site` for a subdomain) in the recipe and add CORS headers for the page's origin.

## Read the pack in your game

`regia_asset::web::WebPagePack` (wasm32 only) opens the package that serves the page:

```rust
#[cfg(target_arch = "wasm32")]
async fn open_beach() -> Result<regia_asset::PakReader, Box<dyn std::error::Error>> {
    use regia_asset::PakReader;
    use regia_asset::web::WebPagePack;

    // The package folder, a name for the game's storage, and the generation.
    let mut pack = WebPagePack::open("./", "beach", 1).await?;
    pack.install().await?; // the startup set is verified and cached
    let file = pack.scene().packs[0].file.clone();
    let cooked = pack.load_pack(&file).await?; // the whole .fpak, joined from its chunks
    let len = cooked.bytes().len() as u64;
    Ok(PakReader::from_bytes(cooked.into_bytes(), &file, len)?)
}
```

- `load(path)` returns one asset's stored bytes; `decode_verified_pak_entry` decodes them. `request` and `step` stream
  assets from a frame loop without waiting.
- Every chunk is checked against the hash in the scene index before any code sees it, and a joined file against its
  whole-file hash. A damaged chunk is fetched once more.
- Verified chunks are kept in the browser's Cache API, so a second visit does not fetch them again. This needs HTTPS or
  `localhost`.
- `generation` must grow with each package you publish. An older one is refused with `web_generation_stale`.
  Tabs that open the same package at the same moment all load it, whichever tab installs it first.
- The manifest and the scene index are fetched on every visit, so a page pack does not start offline.
- Chunks of earlier generations stay in the browser's storage until the browser or the visitor clears it.
- `loader().status()` is the report to show or log: phase, counters and failed chunks.

## Read the scene index in code

`regia_asset::web::WebPageScene` reads the index on every platform, wasm32 included. Use it with your own `WebIo`:

```rust
use regia_asset::web::{WebAssetLoader, WebIo, WebPageScene};

fn open_scene(
    index: &str,
    build_id: &str,
    generation: u64,
    io: &mut dyn WebIo,
) -> Result<WebAssetLoader, Box<dyn std::error::Error>> {
    let scene = WebPageScene::parse(index)?;
    let plan = scene.to_plan("beach", "https://example.com", build_id, generation, "/demos/beach/packs")?;
    Ok(WebAssetLoader::new(plan, io)?)
}
```

`build_id` comes from `regia-web-package.json`. `WebPageScene::parse_published` reads both files and refuses an index
the manifest does not record.

## Error codes

| Code | Meaning |
|---|---|
| `web_config_invalid` | `[web.page]` has an unknown key, a bad name, or a path that leaves the project or has the wrong extension |
| `web_page_pack_missing` | a file in `packs` or `geometry` cannot be read |
| `web_page_scene_missing` | `scene` is in none of the cooked files |
| `web_page_invalid` | a cooked file cannot be indexed, or a `startup` item matches nothing |
| `web_headers_invalid` | the recipe leaves a file without an isolation header |
| `web_package_integrity` | a chunk is missing or differs from the scene index |
| `web_generation_stale` | the browser already has this or a newer generation installed from another build |
| `web_storage_failed` | the browser refused its storage: an insecure page, a private window or a full quota |
| `web_offline_miss` | a chunk is not cached and the browser is offline |
| `web_fetch_failed`, `web_fetch_status` | a file did not load |
| `web_chunk_hash_mismatch`, `web_chunk_size_mismatch` | a chunk is damaged on the host |
| `web_scene_newer` | the scene index was written by a newer engine |
| `web_scene_missing` | reported by `WebPageScene::build` for a scene in none of its files |
