// SPDX-License-Identifier: MPL-2.0
//! Generated card exports use the same packing and encoders as runtime cards.
use regia_asset_pipeline::TextureCookQuality;
use regia_asset_pipeline::card_maps::{
    CardMapSources, CardMipPolicy, cook_card_albedo, cook_card_maps, import_card_maps,
};
use regia_render::hair::cards::{ALL, CardMaps, DEPTH, ROOT, pack_channels};
use regia_render::{GraphTexture, LabTexture};

#[test]
fn packing_tracks_independent_fallbacks_and_rejects_wrong_lengths() {
    let (texture, mask) = pack_channels(2, 1, [Some(&[0, 255]), Some(&[64, 128]), None, None]).expect("pack");
    assert_eq!(mask, ROOT | DEPTH);
    assert_eq!(texture.rgba, [0, 64, 128, 128, 255, 128, 128, 128]);
    assert!(pack_channels(2, 1, [Some(&[0]), None, None, None]).is_err());
    assert!(pack_channels(0, 1, [None; 4]).is_err());
}

#[test]
fn separate_pngs_pack_in_export_order_without_srgb_conversion() {
    let dir = regia_test_utils::unique_temp_dir("card_maps");
    let paths = ["root.png", "depth.png", "id.png", "rough.png"].map(|n| dir.join(n));
    for (path, byte) in paths.iter().zip([32, 64, 96, 128]) {
        image::GrayImage::from_pixel(8, 8, image::Luma([byte]))
            .save(path)
            .expect("png");
    }
    let maps = import_card_maps(&CardMapSources {
        root_to_tip: Some(paths[0].clone()),
        depth: Some(paths[1].clone()),
        strand_id: Some(paths[2].clone()),
        roughness: Some(paths[3].clone()),
        ..Default::default()
    })
    .expect("import");
    assert_eq!(maps.channels, ALL);
    let tex = maps.strand.as_ref().expect("packed");
    assert!(!tex.srgb);
    assert_eq!(&tex.image.rgba[..4], &[32, 64, 96, 128]);
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn desktop_card_data_uses_linear_bc7_and_flow_bc5() {
    let mut maps = CardMaps::EMPTY;
    maps.strand = Some(GraphTexture::rgba(
        LabTexture {
            width: 8,
            height: 8,
            rgba: [16, 32, 64, 192].repeat(64),
        },
        false,
    ));
    maps.flow = Some(GraphTexture::rgba(
        LabTexture {
            width: 8,
            height: 8,
            rgba: [255, 128, 128, 255].repeat(64),
        },
        false,
    ));
    let cooked = cook_card_maps(&maps, "desktop", TextureCookQuality::High).expect("cook");
    let format = |data: &[u8]| u32::from_le_bytes(data[12..16].try_into().expect("format"));
    assert_eq!(format(&cooked.strand.as_ref().expect("strand").ktx2), 145);
    assert_eq!(format(&cooked.flow.as_ref().expect("flow").ktx2), 141);
    assert_eq!(cooked.channels, ALL);
    let runtime = cooked.runtime_maps().expect("runtime maps");
    assert_eq!(runtime.flags(), 31);
    assert_eq!(runtime.strand.as_ref().expect("strand").image.width, 8);
    assert!(!runtime.flow.as_ref().expect("flow").srgb);
    let decoded = runtime
        .flow
        .as_ref()
        .expect("flow")
        .compressed
        .as_ref()
        .expect("BC5")
        .decode_level_rgba8(0)
        .expect("portable fallback");
    assert!(
        decoded
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .all(|p| p[0] > 250 && p[1].abs_diff(128) < 3)
    );
}

#[test]
fn temporal_and_cutoff_mips_are_explicit_and_color_remains_srgb() {
    let texture = LabTexture {
        width: 8,
        height: 8,
        rgba: (0..64u32)
            .flat_map(|i| [80, 120, 40, if i.is_multiple_of(4) { 255 } else { 0 }])
            .collect(),
    };
    for policy in [CardMipPolicy::Temporal, CardMipPolicy::Cutoff(0.5)] {
        let cooked = cook_card_albedo(&texture, policy, "desktop", TextureCookQuality::High).expect("albedo");
        assert_eq!(
            u32::from_le_bytes(cooked.ktx2[12..16].try_into().expect("format")),
            146
        );
        assert_eq!(
            u32::from_le_bytes(cooked.ktx2[40..44].try_into().expect("mips")),
            4
        );
    }
}

#[test]
fn packed_channels_survive_separate_overrides_and_bad_exports_are_rejected() {
    let dir = regia_test_utils::unique_temp_dir("card_override");
    let packed = dir.join("strand.png");
    let scalar = dir.join("root.png");
    image::RgbaImage::from_pixel(8, 8, image::Rgba([1, 2, 3, 4]))
        .save(&packed)
        .expect("packed");
    image::GrayImage::from_pixel(8, 8, image::Luma([77]))
        .save(&scalar)
        .expect("scalar");
    let sources = CardMapSources {
        strand: Some(packed),
        root_to_tip: Some(scalar.clone()),
        channels: DEPTH,
        ..Default::default()
    };
    let maps = import_card_maps(&sources).expect("override");
    assert_eq!(maps.channels, ROOT | DEPTH);
    assert_eq!(&maps.strand.expect("strand").image.rgba[..4], &[77, 2, 3, 4]);
    image::GrayImage::from_pixel(4, 4, image::Luma([77]))
        .save(&scalar)
        .expect("bad size");
    assert!(matches!(
        import_card_maps(&sources),
        Err(regia_asset_pipeline::card_maps::CardMapError::Dimensions)
    ));
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn temporal_mips_preserve_mean_and_fixed_cutoff_mips_use_existing_coverage_scaling() {
    use regia_asset_pipeline::alpha_coverage::{coverage, preserve_coverage};
    // Each 2x2 source footprint has 0, 1, 2 or 4 opaque texels. The half-size mip therefore
    // contains 0, 63, 127 and 255, with source coverage 7/16. Fixed cutoff would retain only 1/4.
    let mut rgba = vec![0; 8 * 8 * 4];
    for block_y in 0..4 {
        for block_x in 0..4 {
            let count = if block_x == 3 { 4 } else { block_x };
            for i in 0..count {
                let x = block_x * 2 + i % 2;
                let y = block_y * 2 + i / 2;
                rgba[(y * 8 + x) * 4 + 3] = 255;
            }
        }
    }
    let texture = LabTexture {
        width: 8,
        height: 8,
        rgba,
    };
    let temporal = cook_card_albedo(
        &texture,
        CardMipPolicy::Temporal,
        "desktop",
        TextureCookQuality::High,
    )
    .expect("temporal");
    let fixed = cook_card_albedo(
        &texture,
        CardMipPolicy::Cutoff(0.5),
        "desktop",
        TextureCookQuality::High,
    )
    .expect("cutoff");
    let temporal = regia_render::CompressedTexture::from_cooked(&temporal)
        .expect("read temporal")
        .decode_level_rgba8(1)
        .expect("temporal mip");
    let fixed = regia_render::CompressedTexture::from_cooked(&fixed)
        .expect("read fixed")
        .decode_level_rgba8(1)
        .expect("fixed mip");
    let average = |bytes: &[u8]| {
        bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|p| f32::from(p[3]) / 255.0)
            .sum::<f32>()
            / (bytes.len() / 4) as f32
    };
    assert!(
        (average(&temporal.rgba) - 0.4375).abs() < 0.02,
        "probability mip retains mean alpha"
    );
    let mut chain = vec![(8, 8, texture.rgba), (4, 4, temporal.rgba.clone())];
    preserve_coverage(&mut chain, 3, 0.5);
    assert_eq!(
        coverage(&fixed.rgba, 3, 0.5),
        coverage(&chain[1].2, 3, 0.5),
        "card cook uses the established guarded coverage target"
    );
}

#[test]
fn mobile_flow_keeps_xy_in_rg_including_its_portable_decode() {
    let maps = CardMaps {
        flow: Some(GraphTexture::rgba(
            LabTexture {
                width: 8,
                height: 8,
                rgba: [220, 90, 0, 255].repeat(64),
            },
            false,
        )),
        ..CardMaps::EMPTY
    };
    let cooked = cook_card_maps(&maps, "android", TextureCookQuality::High).expect("mobile RG cook");
    let runtime = cooked.runtime_maps().expect("runtime RG");
    let tex = runtime.flow.expect("flow");
    let decoded = tex
        .compressed
        .expect("ASTC")
        .decode_level_rgba8(0)
        .expect("portable ASTC decode");
    for pixel in decoded.rgba.as_chunks::<4>().0 {
        assert!(pixel[0].abs_diff(220) < 8, "flow X: {pixel:?}");
        assert!(pixel[1].abs_diff(90) < 8, "flow Y must not read alpha: {pixel:?}");
    }
}
