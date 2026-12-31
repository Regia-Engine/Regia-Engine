// SPDX-License-Identifier: MPL-2.0
//! A flipbook's motion-vector sheet (`smoke_mv.png` beside `smoke.png`, `.vfx.ron` v10
//! `render.motion_vectors`) cooks as linear data by its name, and the RGBA8 cook particle art
//! uses keeps every vector byte: 128, no motion, stays 128.

use image::ImageEncoder;
use regia_asset::{AssetServer, AssetServerSettings, MetaSidecar};
use regia_asset_pipeline::{CookOptions, cook_project, host_platform};

const SIDE: u32 = 32;

/// A 2 × 2 sheet: still, right, up and a gradient that covers every byte value.
fn vectors() -> Vec<u8> {
    let mut out = Vec::new();
    for y in 0..SIDE {
        for x in 0..SIDE {
            let ramp = ((y % 16) * 16 + x % 16) as u8;
            out.extend_from_slice(&match (x < 16, y < 16) {
                (true, true) => [128, 128, 0, 255],
                (false, true) => [255, 128, 0, 255],
                (true, false) => [128, 1, 0, 255],
                (false, false) => [ramp, 255 - ramp, 0, 255],
            });
        }
    }
    out
}

fn png(pixels: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    image::codecs::png::PngEncoder::new(&mut out)
        .write_image(pixels, SIDE, SIDE, image::ExtendedColorType::Rgba8)
        .expect("encode png");
    out
}

#[test]
fn a_motion_vector_sheet_cooks_as_linear_data_and_round_trips_uncompressed() {
    if host_platform() == "android" {
        return;
    }
    let root = std::env::temp_dir().join(format!("regia_mv_cook_{}", uuid::Uuid::new_v4()));
    let assets = root.join("assets");
    std::fs::create_dir_all(&assets).expect("assets");
    std::fs::write(assets.join("smoke.png"), png(&vectors())).expect("sheet");
    std::fs::write(assets.join("smoke_mv.png"), png(&vectors())).expect("compressed vectors");
    let raw = assets.join("fire_mv.png");
    std::fs::write(&raw, png(&vectors())).expect("raw vectors");
    let mut meta = MetaSidecar::new("png", regia_asset::AssetId::new_random());
    meta.settings = Some("(compress: Some(false))".to_string());
    std::fs::write(
        regia_asset::meta_path_for(&raw),
        meta.to_ron_string().expect("meta ron"),
    )
    .expect("write meta");

    let report = cook_project(CookOptions::for_host(root.clone())).expect("cook");
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let mut server = AssetServer::open(AssetServerSettings {
        project_root: root.clone(),
        platform: host_platform().to_string(),
        content_dir: None,
    })
    .expect("server");

    // KTX2 `vkFormat`: 146 is BC7 sRGB, 145 BC7 linear.
    let mut vk_format = |rel: &str| {
        let id = server.id_for_path(rel).expect("in the manifest");
        let handle = server.load_texture(id).expect("a cooked texture");
        let ktx2 = &server.textures().get(&handle).expect("texture").ktx2;
        u32::from_le_bytes([ktx2[12], ktx2[13], ktx2[14], ktx2[15]])
    };
    assert_eq!(vk_format("assets/smoke.png"), 146, "the flipbook is colour");
    assert_eq!(
        vk_format("assets/smoke_mv.png"),
        145,
        "its vectors are linear data"
    );

    let id = server.id_for_path("assets/fire_mv.png").expect("id");
    let handle = server.load_image(id).expect("an RGBA8 image");
    let image = server.images().get(&handle).expect("image");
    assert_eq!((image.width, image.height), (SIDE, SIDE));
    assert!(image.rgba8 == vectors(), "every vector byte survives the cook");
    let _ = std::fs::remove_dir_all(&root);
}
