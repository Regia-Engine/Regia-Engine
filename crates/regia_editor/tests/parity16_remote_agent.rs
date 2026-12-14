// SPDX-License-Identifier: MPL-2.0
//! Remote cooked assets through the runtime agent dispatcher, without a GPU or device.

use regia_agent::{LocalReply, call_local};
use regia_asset::dev_source::{CacheHost, DevSource};
use regia_asset::{AssetId, AssetManifest, AssetServer, AssetServerSettings, ManifestEntry};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

fn call(world: &mut World, method: &str, params: Value) -> Value {
    match call_local(world, method, params, Some("parity16")) {
        LocalReply::Done(result) => result.unwrap_or_else(|e| panic!("{method}: {e:?}")),
        LocalReply::Pending(_) => panic!("{method} is synchronous"),
    }
}

fn image(id: AssetId, rgba: [u8; 4]) -> Vec<u8> {
    let payload = regia_asset::CookedImage {
        width: 1,
        height: 1,
        rgba8: rgba.to_vec(),
    }
    .to_postcard()
    .expect("image");
    regia_asset::encode_cooked_file(
        &regia_asset::CookedHeader {
            format_version: regia_asset::COOKED_FORMAT_VERSION,
            type_tag: regia_asset::AssetTypeTag::image().0,
            asset_id: id,
            importer_version: regia_asset::pack_importer_version(1, 0, 0),
            dependencies: vec![],
            payload_len: payload.len() as u64,
        },
        &payload,
    )
    .expect("cooked file")
}

#[test]
fn remote_assets_list_load_and_status_use_the_host_and_keep_a_pushed_override() {
    let root = regia_test_utils::unique_temp_dir("parity16-runtime-agent");
    let cache = root.join("host");
    std::fs::create_dir_all(&cache).expect("host cache");
    let id = AssetId::new_random();
    let file = cache.join(regia_asset::cooked_file_name(id));
    std::fs::write(&file, image(id, [10, 20, 30, 255])).expect("image");
    AssetManifest {
        entries: vec![ManifestEntry {
            path: "assets/images/remote.png".into(),
            id,
            type_path: "regia_asset::CookedImage".into(),
        }],
    }
    .write_to_cache(&cache)
    .expect("manifest");
    let host = CacheHost::start(&cache, "a".repeat(64)).expect("host");
    let server = AssetServer::open_with_source(
        AssetServerSettings {
            project_root: root.join("device"),
            platform: "android".into(),
            content_dir: None,
        },
        DevSource::Remote(host.remote()),
    )
    .expect("remote source");
    let mut world = World::new();
    world.insert_resource(server);
    let listed = call(&mut world, "assets.list", json!({}));
    assert_eq!(listed["count"], 1);
    assert_eq!(listed["dev_source"], "remote");
    assert_eq!(listed["assets"][0]["id"], id.to_string());
    let params = json!({"asset": id.to_string()});
    call(&mut world, "assets.load", params.clone());
    let status = call(&mut world, "assets.status", params.clone());
    assert_eq!(status["state"], "loaded");
    assert!(status["cooked_bytes"].is_null());
    {
        let server = world.resource::<AssetServer>();
        let handle = server.images().handle_for_id(id).expect("loaded handle");
        assert_eq!(
            server.images().get(&handle).expect("image").rgba8,
            [10, 20, 30, 255]
        );
    }
    let replacement = image(id, [40, 50, 60, 255]);
    world
        .resource_mut::<AssetServer>()
        .accept_push(id, &replacement)
        .expect("push");
    // Change the host too: the pushed override must still win in the typed loader.
    std::fs::write(cache.join("change.tmp"), image(id, [70, 80, 90, 255])).expect("temporary image");
    std::fs::rename(cache.join("change.tmp"), &file).expect("publish image");
    call(&mut world, "assets.load", params.clone());
    let server = world.resource::<AssetServer>();
    let handle = server.images().handle_for_id(id).expect("same id");
    assert_eq!(
        server.images().get(&handle).expect("pushed image").rgba8,
        [40, 50, 60, 255]
    );
    assert_eq!(
        call(&mut world, "assets.status", params)["cooked_bytes"],
        replacement.len()
    );
    drop(world);
    drop(host);
    std::fs::remove_dir_all(root).expect("cleanup");
}
