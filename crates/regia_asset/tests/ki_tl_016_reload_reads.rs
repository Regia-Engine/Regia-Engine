// SPDX-License-Identifier: MPL-2.0
//! KI-TL-016 (ADR-11421): a hot reload reads its cooked payload once. The kind probe used to read
//! the cache file (or pak entry) and then `load_image` / `load_texture` / the unknown-kind
//! loader read it again, so `load_stats` counted every reload twice.
//!
//! One test per process: the load counters are process-wide atomics, and this binary runs
//! nothing else that loads assets.

use regia_asset::AssetId;
use regia_asset::load_stats::load_stats;
use regia_asset::{
    AssetServer, AssetServerSettings, AssetTypeTag, COOKED_FORMAT_VERSION, CookedHeader, CookedImage,
    LoadedKind, cooked_cache_dir, cooked_file_name, encode_cooked_file, pack_importer_version,
};

fn cooked_image(id: AssetId, rgba8: Vec<u8>) -> Vec<u8> {
    let payload = CookedImage {
        width: 1,
        height: 1,
        rgba8,
    }
    .to_postcard()
    .expect("postcard");
    let header = CookedHeader {
        format_version: COOKED_FORMAT_VERSION,
        type_tag: AssetTypeTag::image().0,
        asset_id: id,
        importer_version: pack_importer_version(1, 0, 0),
        dependencies: vec![],
        payload_len: payload.len() as u64,
    };
    encode_cooked_file(&header, &payload).expect("encode")
}

#[test]
fn ki_tl_016_image_reload_reads_once() {
    let tmp = regia_test_utils::unique_temp_dir("ki-tl-016-reload-reads");
    let cache = cooked_cache_dir(&tmp, "linux");
    std::fs::create_dir_all(&cache).expect("cache");
    let loaded = AssetId::new_random();
    let unknown = AssetId::new_random();
    std::fs::write(
        cache.join(cooked_file_name(loaded)),
        cooked_image(loaded, vec![1, 2, 3, 4]),
    )
    .expect("write");
    let mut server = AssetServer::open(AssetServerSettings {
        project_root: tmp.clone(),
        platform: "linux".to_string(),
        content_dir: None,
    })
    .expect("open");
    server.load_image(loaded).expect("first load");

    // A loaded image: the reload probes the kind and decodes from one read.
    std::fs::write(
        cache.join(cooked_file_name(loaded)),
        cooked_image(loaded, vec![5, 6, 7, 8]),
    )
    .expect("rewrite");
    let before = load_stats();
    assert_eq!(server.reload_id(loaded).expect("reload"), Some(LoadedKind::Image));
    let delta = load_stats().since(before);
    assert_eq!(
        delta.files_read, 1,
        "one read per reload of a loaded image: {delta:?}"
    );
    let handle = server.images().handle_for_id(loaded).expect("still loaded");
    let image = server.images().get(&handle).expect("live value");
    assert_eq!(image.rgba8, vec![5, 6, 7, 8], "the new bytes are live");

    // An id never loaded before (its kind is unknown): also one read.
    std::fs::write(
        cache.join(cooked_file_name(unknown)),
        cooked_image(unknown, vec![9, 9, 9, 9]),
    )
    .expect("write");
    let before = load_stats();
    assert_eq!(
        server.reload_id(unknown).expect("reload"),
        Some(LoadedKind::Image)
    );
    let delta = load_stats().since(before);
    assert_eq!(
        delta.files_read, 1,
        "one read per reload of an unknown id: {delta:?}"
    );

    let _ = std::fs::remove_dir_all(&tmp);
}
