// SPDX-License-Identifier: MPL-2.0
//! Process-wide accounting across shared owners, manual reports and loading checkpoints.

use regia_render::host_memory::{
    HostMemoryBudget, HostMeshStore, host_memory_counters, set_host_budget_override,
};
use regia_render::{CpuRetention, ReloadedImage, SharedImage};

static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn only_rebuildable_sources_are_evicted_and_live_totals_follow_ownership() {
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let start = host_memory_counters();
    let budget = HostMemoryBudget {
        cpu_mesh_bytes: u64::MAX,
        cpu_texture_bytes: 64,
    };
    let mut meshes = HostMeshStore::new(budget);
    meshes.trim_loading();
    let keep = SharedImage::rgba(2, 2, vec![1; 16], true)
        .expect("keep")
        .with_reload(|| Err("unused".into()));
    let unbacked = SharedImage::rgba(2, 2, vec![2; 16], false)
        .expect("unbacked")
        .cpu_retention(CpuRetention::AfterUpload);
    let reloadable = SharedImage::rgba(2, 2, vec![3; 16], true)
        .expect("backed")
        .cpu_retention(CpuRetention::AfterUpload)
        .with_reload(|| {
            Ok(ReloadedImage {
                rgba: vec![3; 16],
                compressed: None,
            })
        });
    let second_owner = reloadable.clone();
    let held = reloadable.pixels();
    meshes.set_cpu_texture_bytes(16);
    assert_eq!(
        host_memory_counters().decoded_texture_bytes - start.decoded_texture_bytes,
        48
    );
    assert_eq!(
        host_memory_counters().cpu_texture_bytes - start.cpu_texture_bytes,
        64
    );

    set_host_budget_override(Some(HostMemoryBudget {
        cpu_mesh_bytes: 0,
        cpu_texture_bytes: 0,
    }));
    assert!(keep.source_resident() && unbacked.source_resident());
    assert!(!reloadable.source_resident() && !second_owner.source_resident());
    assert_eq!(&*held, &[3; 16], "the reader owns its reference");
    let after = host_memory_counters();
    assert_eq!(after.dropped_bytes - start.dropped_bytes, 16);
    assert_eq!(after.decoded_texture_bytes - start.decoded_texture_bytes, 32);
    assert_eq!(after.retained_host_bytes() - start.retained_host_bytes(), 48);
    assert_eq!(after.upload_staging_bytes, 0);
    assert_eq!(second_owner.reload_source(), Ok(true));
    assert_eq!(reloadable.pixels().as_ref(), &[3; 16]);
    assert_eq!(host_memory_counters().reread_bytes - start.reread_bytes, 16);
    check_cooked_backing_under_zero_cap();
    drop((held, reloadable, second_owner, keep, unbacked, meshes));
    assert_eq!(
        host_memory_counters().retained_host_bytes(),
        start.retained_host_bytes()
    );
    set_host_budget_override(None);
}

fn check_cooked_backing_under_zero_cap() {
    let root = regia_test_utils::unique_temp_dir("reloadable-texture-source");
    let platform = regia_asset::current_platform();
    let cache = regia_asset::cooked_cache_dir(&root, &platform);
    std::fs::create_dir_all(&cache).expect("cache dir");
    let server = regia_asset::AssetServer::open(regia_asset::AssetServerSettings {
        project_root: root.clone(),
        platform,
        content_dir: None,
    })
    .expect("asset server");
    let id = regia_asset::AssetId::new_random();
    let path = cache.join(regia_asset::cooked_file_name(id));
    let cooked = regia_asset::CookedImage {
        width: 2,
        height: 2,
        rgba8: vec![29; 16],
    };
    let payload = cooked.to_postcard().expect("image payload");
    let bytes = regia_asset::encode_cooked_file(
        &regia_asset::CookedHeader {
            format_version: regia_asset::COOKED_FORMAT_VERSION,
            type_tag: regia_asset::AssetTypeTag::image().0,
            asset_id: id,
            importer_version: 1,
            dependencies: Vec::new(),
            payload_len: payload.len() as u64,
        },
        &payload,
    )
    .expect("cooked wrapper");
    std::fs::write(&path, &bytes).expect("backing");
    let cooked_image = regia_render::cooked_model::load_reloadable_texture(
        std::sync::Arc::new(server.payload_reader()),
        id,
        true,
    )
    .expect("cooked image");
    assert!(!cooked_image.source_resident());
    std::fs::remove_file(&path).expect("unavailable backing");
    assert!(cooked_image.reload_source().is_err());
    assert!(!cooked_image.source_resident());
    std::fs::write(&path, bytes).expect("restore backing");
    assert_eq!(cooked_image.reload_source(), Ok(true));
    assert_eq!(cooked_image.pixels().as_ref(), &[29; 16]);
    drop((cooked_image, server));
    std::fs::remove_dir_all(root).expect("clean cache");
}

#[test]
fn concurrent_readers_rebuild_one_cold_image_once() {
    use std::sync::{Arc, Barrier};
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let image = SharedImage::from_reload(4, 4, true, || {
        Ok(ReloadedImage {
            rgba: vec![7; 64],
            compressed: None,
        })
    })
    .cpu_retention(CpuRetention::Keep);
    let start = Arc::new(Barrier::new(8));
    let readers = (0..8)
        .map(|_| {
            let start = start.clone();
            let image = image.clone();
            std::thread::spawn(move || {
                start.wait();
                let rebuilt = image.reload_source().expect("shared reload");
                assert_eq!(&*image.pixels(), &[7; 64]);
                rebuilt
            })
        })
        .collect::<Vec<_>>();
    let reads = readers
        .into_iter()
        .map(|r| usize::from(r.join().expect("reader")))
        .sum::<usize>();
    assert_eq!(reads, 1);
    assert_eq!(image.reload_count(), 1);
}

#[test]
fn explicit_cpu_reads_displace_older_sources_while_the_scene_owns_every_image() {
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let baseline = host_memory_counters().decoded_texture_bytes;
    set_host_budget_override(Some(HostMemoryBudget {
        cpu_mesh_bytes: u64::MAX,
        cpu_texture_bytes: 128,
    }));
    let scene = (0..12)
        .map(|value| {
            SharedImage::from_reload(4, 4, true, move || {
                Ok(ReloadedImage {
                    rgba: vec![value; 64],
                    compressed: None,
                })
            })
        })
        .collect::<Vec<_>>();
    for (index, image) in scene.iter().enumerate() {
        assert_eq!(image.reload_source(), Ok(true));
        assert_eq!(image.pixels().as_ref(), &[index as u8; 64]);
        assert!(host_memory_counters().decoded_texture_bytes - baseline <= 128);
    }
    drop(scene);
    assert_eq!(host_memory_counters().decoded_texture_bytes, baseline);
    set_host_budget_override(None);
}

#[test]
fn a_compressed_chain_and_its_rgba_fallback_are_charged_and_restored_together() {
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let baseline = host_memory_counters().decoded_texture_bytes;
    let rebuild = || {
        let chain = regia_render::CompressedTexture {
            width: 4,
            height: 4,
            format: wgpu::TextureFormat::Bc1RgbaUnorm,
            levels: vec![vec![1; 8].into(), vec![2; 8].into()],
            normal_layout: regia_render::NormalLayout::Xyz,
            mip_stream: None,
        };
        Ok(ReloadedImage {
            rgba: vec![12; 64],
            compressed: Some(std::sync::Arc::new(chain)),
        })
    };
    set_host_budget_override(Some(HostMemoryBudget::UNLIMITED));
    let image = SharedImage::from_reload(4, 4, false, rebuild);
    assert_eq!(image.reload_source(), Ok(true));
    assert_eq!(host_memory_counters().decoded_texture_bytes - baseline, 80);
    set_host_budget_override(Some(HostMemoryBudget {
        cpu_mesh_bytes: 0,
        cpu_texture_bytes: 79,
    }));
    assert_eq!(image.source_bytes(), 0);
    assert!(image.compressed().is_none());
    assert_eq!(image.reload_source(), Ok(true));
    assert_eq!(image.pixels().as_ref(), &[12; 64]);
    let chain = image.compressed().expect("restored mip chain");
    assert_eq!(chain.levels[1].as_ref(), &[2; 8]);
    drop(image);
    assert_eq!(host_memory_counters().decoded_texture_bytes, baseline);
    set_host_budget_override(None);
}
