// SPDX-License-Identifier: MPL-2.0
//! The page pack fixture game: loads every asset of its own package in the browser and reports the
//! hash of each decoded one. It draws nothing.

use std::collections::BTreeMap;

use regia_asset::pak::PakReader;
use regia_asset::web::{WebPagePack, decode_verified_pak_entry};
use wasm_bindgen::prelude::*;

fn fail(error: impl std::fmt::Display) -> JsValue {
    JsValue::from_str(&error.to_string())
}

fn hash(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

/// Installs the package as `generation`, then reads the scene through the loader and every cooked file
/// as a pak. Returns `{scene, files, status}` as JSON; rejects with the loader's error text.
#[wasm_bindgen]
pub async fn read_page_pack(generation: u32) -> Result<String, JsValue> {
    let mut pack = WebPagePack::open("./", "web_page_fixture", u64::from(generation))
        .await
        .map_err(fail)?;
    pack.install().await.map_err(fail)?;
    let scene = pack.scene().scene.clone();
    let entry = pack
        .scene()
        .asset(&scene)
        .ok_or_else(|| fail("no scene"))?
        .entry
        .clone();
    let stored = pack.load(&scene).await.map_err(fail)?;
    let decoded = decode_verified_pak_entry(&stored, &entry, 1 << 20).map_err(fail)?;
    let names: Vec<String> = pack.scene().packs.iter().map(|p| p.file.clone()).collect();
    let mut files = BTreeMap::new();
    for name in names {
        let joined = pack.load_pack(&name).await.map_err(fail)?.into_bytes();
        if !name.ends_with(".fpak") {
            files.insert(name, hash(&joined));
            continue;
        }
        let len = joined.len() as u64;
        let pak = PakReader::from_bytes(joined, &name, len).map_err(fail)?;
        for asset in pak.manifest() {
            let bytes = pak.read_decompressed(asset.id).map_err(fail)?;
            files.insert(asset.path.clone(), hash(&bytes));
        }
    }
    let report = serde_json::json!({
        "scene": hash(&decoded),
        "files": files,
        "status": pack.loader().status(),
    });
    Ok(report.to_string())
}

/// The entry the package's page calls.
#[wasm_bindgen]
pub async fn start_web(
    _canvas: web_sys::HtmlCanvasElement,
    _backend: String,
    _frames: u32,
) -> Result<(), JsValue> {
    read_page_pack(1).await.map(drop)
}
