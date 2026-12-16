// SPDX-License-Identifier: MPL-2.0
//! A project that never moved an asset writes the same pak bytes as a build without asset path
//! redirects (ADR-14445): the paks of a fixed cooked cache hash to constants recorded from the
//! build before the redirect table existed. The test uses only API that predates redirects, so the
//! same file runs against both builds.

use std::collections::BTreeMap;
use std::path::PathBuf;

use regia_asset::{AssetId, AssetManifest, ManifestEntry};
use regia_asset_pipeline::pack_cooked_directory_report;
use regia_core::id::Guid;

/// BLAKE3 of each pak, `<file name> <hex>` per line: the single base pak, then the two chunk paks.
const EXPECTED: &str = concat!(
    "base.fpak acd17a20eccfb73a99b636361e1c2920142a871ea2720c3ce75052acfdff6b30\n",
    "chunk_first.fpak 792c7e5e68c439f07931f0f30e7076f8ff460303d23c25b11790c8d570daac09\n",
    "chunk_second.fpak b78268fc3ca2f387931bcb34cfee65bb7525480bc420f11f78fa0325184b8741",
);

fn temp_project(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("regia-pak-bytes-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

#[test]
fn pak_bytes_without_redirects_match_the_pre_redirect_build() {
    let root = temp_project("fixed");
    std::fs::create_dir_all(root.join("assets")).expect("assets dir");
    let cache = regia_asset::cooked_cache_dir(&root, "linux");
    std::fs::create_dir_all(&cache).expect("cache dir");
    let mut manifest = AssetManifest::default();
    for (path, n, body) in [
        (
            "assets/b.png",
            0x5d0c_8a3e_4b1f_4c62_9e07_3a41_c2d8_7f10_u128,
            "first cooked asset",
        ),
        (
            "assets/c.png",
            0x1a2b_3c4d_5e6f_4a1b_8c2d_3e4f_5a6b_7c8d_u128,
            "second cooked asset",
        ),
    ] {
        let id = AssetId(Guid::from_u128(n));
        std::fs::write(cache.join(regia_asset::cooked_file_name(id)), body.repeat(64)).expect("cooked");
        manifest.entries.push(ManifestEntry {
            path: path.to_owned(),
            id,
            type_path: "regia_asset::CookedData".to_owned(),
        });
    }
    manifest.write_to_cache(&cache).expect("manifest");

    let mut lines = Vec::new();
    let single = pack_cooked_directory_report(&cache, &root.join("single"), &BTreeMap::new(), true, false)
        .expect("single pak");
    let chunks: BTreeMap<String, Vec<String>> = [
        ("first".to_owned(), vec!["assets/b*".to_owned()]),
        ("second".to_owned(), vec!["assets/c*".to_owned()]),
    ]
    .into_iter()
    .collect();
    let chunked = pack_cooked_directory_report(&cache, &root.join("chunked"), &chunks, true, false)
        .expect("chunk paks");
    for pak in single.paks.iter().chain(&chunked.paks) {
        let bytes = std::fs::read(pak).expect("read pak");
        let name = pak
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        lines.push(format!("{name} {}", blake3::hash(&bytes).to_hex()));
    }
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(lines.join("\n"), EXPECTED);
}
