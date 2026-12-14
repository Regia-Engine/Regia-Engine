// SPDX-License-Identifier: MPL-2.0
//! End-to-end web content cook and progressive pak streaming acceptance (spec 141 § 5, plan W04,
//! ADR-11329): cooks real pre-cooked BC / ETC2 / ASTC / RGBA8 KTX2 variants without changing
//! frozen native formats, packs them into an unchanged v2 `.fpak` via `write_pak`, builds a
//! `WebPakIndex`, streams them through `WebAssetLoader` + `MemoryWebIo`, and verifies format
//! selection, sRGB/linear preservation, RG8 normal packing, pixel accuracy and mip-drop budgets.

use regia_asset::bcn_decode::BcnKind;
use regia_asset::etc2_decode::Etc2Format;
use regia_asset::web::testing::{MemoryServerMode, MemoryWebIo};
use regia_asset::web::{
    WebAssetLoader, WebAssetRole, WebContentPlan, WebGpuTextureCaps, WebPakIndex, WebRangeMode,
    WebTextureDecode, WebTextureEncoding, WebTextureTarget, decode_verified_ktx2_level,
    decode_verified_pak_entry, inspect_ktx2, plan_web_texture,
};
use regia_asset::{AssetId, AssetManifest, ManifestEntry, TextureCookUsage, cooked_file_name};
use regia_asset_pipeline::pak_writer::{PakWriteOptions, write_pak};
use regia_asset_pipeline::web_cook::{WebTextureCookConfig, cook_web_texture_variants, web_texture_usage};
use regia_asset_pipeline::{TextureCookError, TextureCookQuality};
use regia_core::id::TypePathHash;

fn solid_rgba(w: u32, h: u32, px: [u8; 4]) -> Vec<u8> {
    px.into_iter()
        .cycle()
        .take((w as usize) * (h as usize) * 4)
        .collect()
}

#[test]
fn web_texture_cook_variants_and_fpak_streaming_preserve_semantics_end_to_end() {
    let tmp = regia_test_utils::unique_temp_dir("web_cook_e2e");
    let cooked_dir = tmp.join("cooked");
    std::fs::create_dir_all(&cooked_dir).expect("create cooked dir");

    let albedo_px = [220u8, 120, 40, 255];
    let normal_px = [160u8, 96, 255, 255];
    let albedo_rgba = solid_rgba(16, 16, albedo_px);
    let normal_rgba = solid_rgba(16, 16, normal_px);

    let cfg = WebTextureCookConfig {
        bc: true,
        etc2: true,
        astc: true,
        rgba8_fallback: true,
        quality: TextureCookQuality::High,
    };
    let albedo_variants = cook_web_texture_variants(16, 16, &albedo_rgba, TextureCookUsage::ColorSrgb, &cfg)
        .expect("cook albedo variants");
    let normal_variants = cook_web_texture_variants(16, 16, &normal_rgba, TextureCookUsage::NormalMap, &cfg)
        .expect("cook normal variants");

    assert_eq!(albedo_variants.len(), 4);
    assert_eq!(normal_variants.len(), 4);
    for v in &albedo_variants {
        assert!(v.info.srgb, "albedo {} must stay sRGB", v.label);
        assert_eq!((v.info.width, v.info.height, v.info.levels), (16, 16, 5));
    }
    for v in &normal_variants {
        assert!(!v.info.srgb, "normal {} must stay linear", v.label);
        assert_eq!((v.info.width, v.info.height, v.info.levels), (16, 16, 5));
    }
    assert_eq!(
        normal_variants[0].info.encoding,
        WebTextureEncoding::Bc(BcnKind::Bc5)
    );
    assert_eq!(
        normal_variants[1].info.encoding,
        WebTextureEncoding::Etc2(Etc2Format::Rg11)
    );

    // Pack every cooked KTX2 variant into a real, unchanged v2 .fpak with LZ4 compression on.
    let type_path = "regia_asset::CookedTexture".to_owned();
    let type_tag = TypePathHash::of(&type_path);
    let mut pak_entries = Vec::new();
    let mut manifest = AssetManifest::default();

    for (stem, variants) in [("albedo", &albedo_variants), ("normal", &normal_variants)] {
        for v in variants {
            let path = format!("assets/tex/{stem}_{}.ktx2", v.label);
            let id = AssetId::sub_asset(AssetId::NIL, &path);
            std::fs::write(cooked_dir.join(cooked_file_name(id)), &v.ktx2).expect("write cooked blob");
            pak_entries.push((id, type_tag));
            manifest.entries.push(ManifestEntry {
                path,
                id,
                type_path: type_path.clone(),
            });
        }
    }

    let pak_path = tmp.join("web_demo.fpak");
    write_pak(
        &pak_path,
        &cooked_dir,
        &pak_entries,
        &manifest,
        &PakWriteOptions {
            compress: true,
            chunk_name: "web_demo".to_owned(),
            dependencies: Vec::new(),
            min_ratio: 0.0,
        },
    )
    .expect("write real v2 fpak");

    let pak_bytes = std::fs::read(&pak_path).expect("read fpak");
    let web_pak =
        WebPakIndex::from_pak_bytes("web_demo.fpak", &pak_bytes, 4096).expect("index unchanged fpak for web");
    assert_eq!(web_pak.entries.len(), 8);

    // Build a WebContentPlan from the indexed .fpak and stream all entries in ChunkFiles mode.
    let assets: Vec<_> = web_pak
        .entries
        .iter()
        .map(|e| e.to_asset_entry("web_demo.fpak", WebAssetRole::Visual, Vec::new(), None))
        .collect();
    let startup: Vec<String> = web_pak.entries.iter().map(|e| e.path.clone()).collect();
    let plan = WebContentPlan {
        game_id: "demo".to_owned(),
        origin: "https://play.example".to_owned(),
        build: "bweb1".to_owned(),
        generation: 1,
        base_url: "/bweb1/packs".to_owned(),
        range_mode: WebRangeMode::ChunkFiles,
        max_in_flight: 4,
        packs: vec![web_pak.chunks.clone()],
        assets,
        startup,
        cells: Vec::new(),
    };

    let mut io = MemoryWebIo::new(MemoryServerMode::IgnoresRange);
    for (name, bytes) in web_pak
        .chunks
        .split_chunk_files(&pak_bytes)
        .expect("split chunks")
    {
        io.serve(format!("/bweb1/packs/{name}"), bytes.to_vec());
    }

    let mut loader = WebAssetLoader::new(plan, &mut io).expect("valid plan");
    for _ in 0..24 {
        loader.step(&mut io);
    }
    assert!(loader.is_playable(), "{:?}", loader.status());
    assert_eq!(io.open_ops(), 0);

    // Decode every verified entry back from the .fpak and confirm KTX2 inspection matches.
    let mut fetched_albedo = Vec::new();
    let mut fetched_normal = Vec::new();
    for (stem, dst) in [("albedo", &mut fetched_albedo), ("normal", &mut fetched_normal)] {
        for label in ["bc", "etc2", "astc", "rgba8"] {
            let path = format!("assets/tex/{stem}_{label}.ktx2");
            let entry = web_pak.entry_by_path(&path).expect("pak entry exists");
            let verified = loader.take_verified(&path).expect("verified asset");
            let raw = decode_verified_pak_entry(&verified, entry, 16 << 20).expect("decompress entry");
            let info = inspect_ktx2(&raw).expect("valid ktx2 after pak round-trip");
            dst.push((raw, info));
        }
    }

    let albedo_infos: Vec<_> = fetched_albedo.iter().map(|(_, i)| *i).collect();
    let normal_infos: Vec<_> = fetched_normal.iter().map(|(_, i)| *i).collect();
    let albedo_usage = web_texture_usage(TextureCookUsage::ColorSrgb);
    let normal_usage = web_texture_usage(TextureCookUsage::NormalMap);

    // Desktop BC, Mobile ETC2, Mobile ASTC all pick their native variants with intact semantics.
    for (caps, expected_variant) in [
        (
            WebGpuTextureCaps {
                bc: true,
                ..Default::default()
            },
            0usize,
        ),
        (
            WebGpuTextureCaps {
                etc2: true,
                ..Default::default()
            },
            1usize,
        ),
        (
            WebGpuTextureCaps {
                astc: true,
                ..Default::default()
            },
            2usize,
        ),
    ] {
        let ap = plan_web_texture(&albedo_infos, albedo_usage, caps, 64 << 20).expect("albedo plan");
        assert_eq!(
            (ap.variant, ap.decode, ap.srgb, ap.first_level, ap.levels),
            (expected_variant, WebTextureDecode::Upload, true, 0, 5)
        );
        let np = plan_web_texture(&normal_infos, normal_usage, caps, 64 << 20).expect("normal plan");
        assert_eq!(
            (np.variant, np.decode, np.srgb, np.first_level, np.levels),
            (expected_variant, WebTextureDecode::Upload, false, 0, 5)
        );
    }

    // WebGL2 without compressed texture extensions (using only the compressed variants [bc, etc2, astc]):
    // albedo CPU-decodes BC7 -> sRGB RGBA8, normal CPU-decodes BC5 -> linear RG8.
    let rg_caps = WebGpuTextureCaps {
        rg8: true,
        ..Default::default()
    };
    let ap_cpu = plan_web_texture(&albedo_infos[..3], albedo_usage, rg_caps, 64 << 20).expect("cpu albedo");
    assert_eq!(ap_cpu.variant, 0);
    assert_eq!(ap_cpu.decode, WebTextureDecode::CpuDecode);
    assert_eq!(ap_cpu.target, WebTextureTarget::Rgba8 { srgb: true });

    // Exercise `decode_verified_ktx2_level` end-to-end on real encoder output through a second
    // verified loader pass over the decompressed KTX2 blobs.
    let bc_albedo_bytes = &fetched_albedo[0].0;
    let bc_normal_bytes = &fetched_normal[0].0;
    let mut raw_pack = Vec::new();
    let a_off = 0u64;
    let a_len = bc_albedo_bytes.len() as u64;
    raw_pack.extend_from_slice(bc_albedo_bytes);
    let n_off = raw_pack.len() as u64;
    let n_len = bc_normal_bytes.len() as u64;
    raw_pack.extend_from_slice(bc_normal_bytes);
    raw_pack.resize(raw_pack.len().max(4096), 0);

    let p2 = WebContentPlan {
        game_id: "demo".to_owned(),
        origin: "https://play.example".to_owned(),
        build: "bweb2".to_owned(),
        generation: 2,
        base_url: "/bweb2/packs".to_owned(),
        range_mode: WebRangeMode::Range,
        max_in_flight: 4,
        packs: vec![regia_asset::web::WebChunkIndex::build("raw.fpak", &raw_pack, 4096).expect("idx")],
        assets: vec![
            regia_asset::web::WebAssetEntry {
                id: "albedo_bc".to_owned(),
                pack: "raw.fpak".to_owned(),
                offset: a_off,
                len: a_len,
                role: WebAssetRole::Visual,
                deps: Vec::new(),
                low_variant: None,
            },
            regia_asset::web::WebAssetEntry {
                id: "normal_bc".to_owned(),
                pack: "raw.fpak".to_owned(),
                offset: n_off,
                len: n_len,
                role: WebAssetRole::Visual,
                deps: Vec::new(),
                low_variant: None,
            },
        ],
        startup: vec!["albedo_bc".to_owned(), "normal_bc".to_owned()],
        cells: Vec::new(),
    };
    let mut io2 = MemoryWebIo::new(MemoryServerMode::Ranges);
    io2.serve("/bweb2/packs/raw.fpak", raw_pack);
    let mut loader2 = WebAssetLoader::new(p2, &mut io2).expect("valid plan");
    for _ in 0..10 {
        loader2.step(&mut io2);
    }
    assert!(loader2.is_playable());

    let va = loader2.take_verified("albedo_bc").expect("verified albedo");
    let vn = loader2.take_verified("normal_bc").expect("verified normal");
    let dec_albedo = decode_verified_ktx2_level(&va, &ap_cpu, 0).expect("decode bc7 level 0");
    assert_eq!(dec_albedo.len(), 16 * 16 * 4);
    for px in dec_albedo.as_chunks::<4>().0 {
        for (c, (got, want)) in px.iter().zip(albedo_px).enumerate() {
            assert!(
                got.abs_diff(want) <= 12,
                "albedo channel {c}: got {got}, expected {want}"
            );
        }
    }

    let np_cpu = plan_web_texture(&normal_infos[..3], normal_usage, rg_caps, 64 << 20).expect("cpu normal");
    assert_eq!(np_cpu.target, WebTextureTarget::Rg8);
    assert!(!np_cpu.srgb);
    let dec_normal = decode_verified_ktx2_level(&vn, &np_cpu, 0).expect("decode bc5 -> rg8 level 0");
    assert_eq!(dec_normal.len(), 16 * 16 * 2);
    for px in dec_normal.as_chunks::<2>().0 {
        assert!(px[0].abs_diff(normal_px[0]) <= 6, "normal X: {}", px[0]);
        assert!(px[1].abs_diff(normal_px[1]) <= 6, "normal Y: {}", px[1]);
    }

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn web_texture_cook_variants_refuses_empty_config_and_bad_buffer() {
    let empty = WebTextureCookConfig {
        bc: false,
        etc2: false,
        astc: false,
        rgba8_fallback: false,
        quality: TextureCookQuality::High,
    };
    let rgba = solid_rgba(8, 8, [10, 20, 30, 255]);
    assert!(cook_web_texture_variants(8, 8, &rgba, TextureCookUsage::ColorSrgb, &empty).is_err());

    let cfg = WebTextureCookConfig::default();
    assert!(matches!(
        cook_web_texture_variants(8, 8, &rgba[..16], TextureCookUsage::ColorSrgb, &cfg),
        Err(TextureCookError::BadBuffer { .. })
    ));
    assert!(matches!(
        cook_web_texture_variants(
            2,
            2,
            &solid_rgba(2, 2, [1, 2, 3, 255]),
            TextureCookUsage::ColorSrgb,
            &cfg
        ),
        Err(TextureCookError::TooSmall { .. })
    ));

    // RGBA8-only fallback works even for 2x2 textures and keeps the full 2-level mip chain.
    let rgba_only = WebTextureCookConfig {
        bc: false,
        etc2: false,
        astc: false,
        rgba8_fallback: true,
        quality: TextureCookQuality::High,
    };
    let tiny = cook_web_texture_variants(
        2,
        2,
        &solid_rgba(2, 2, [40, 80, 120, 255]),
        TextureCookUsage::ColorSrgb,
        &rgba_only,
    )
    .expect("2x2 rgba8 fallback");
    assert_eq!(tiny.len(), 1);
    assert_eq!(tiny[0].label, "rgba8");
    assert_eq!(tiny[0].info.encoding, WebTextureEncoding::Rgba8);
    assert_eq!(
        (tiny[0].info.width, tiny[0].info.height, tiny[0].info.levels),
        (2, 2, 2)
    );
    assert!(tiny[0].info.srgb);
}
