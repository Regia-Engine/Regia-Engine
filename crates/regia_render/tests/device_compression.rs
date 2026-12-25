// SPDX-License-Identifier: MPL-2.0
//! Engine devices enable the block-compressed texture features their adapter has, and the
//! frame then draws a material's pre-compressed map instead of falling back to RGBA8.
//!
//! Regression: `RenderDevice::new` never requested `TEXTURE_COMPRESSION_BC` (nor ASTC or
//! ETC2), so every engine-created device (the runtime's, a partner game's shell) uploaded uncompressed
//! maps; only harnesses that requested BC themselves got the compressed path.

use std::sync::Arc;

use regia_render::{
    CompressedMaps, CompressedTexture, DirectionalLightUniform, FogSettings, FrameMesh, FrameQuality,
    FrameRenderer, FrameScene, LabMaterial, LabVertex, RenderDevice,
};

const SIZE: u32 = 32;

fn device() -> RenderDevice {
    RenderDevice::headless().unwrap_or_else(|err| panic!("no headless GPU device (lavapipe?): {err}"))
}

/// Serialises device creation and teardown across this binary's test threads: concurrent
/// Vulkan device churn can live-lock the NVIDIA driver (615.71; ADR-1438). Each test holds it
/// for its whole body (declared first, so the device drops while it is held).
static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn the_device_enables_every_compression_feature_the_adapter_has() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let adapter = device.adapter.features();
    let enabled = device.device.features();
    for feature in [
        wgpu::Features::TEXTURE_COMPRESSION_BC,
        wgpu::Features::TEXTURE_COMPRESSION_ASTC,
        wgpu::Features::TEXTURE_COMPRESSION_ETC2,
    ] {
        assert_eq!(
            enabled.contains(feature),
            adapter.contains(feature),
            "{feature:?}: adapter has it = {}, device enabled it = {}",
            adapter.contains(feature),
            enabled.contains(feature)
        );
    }
    assert_eq!(
        device.capabilities.texture_compression_bc,
        adapter.contains(wgpu::Features::TEXTURE_COMPRESSION_BC)
    );
}

fn quad() -> Vec<LabVertex> {
    [[-2.0f32, -2.0], [2.0, -2.0], [2.0, 2.0], [-2.0, 2.0]]
        .into_iter()
        .map(|[x, z]| LabVertex {
            position: [x, 0.0, z],
            normal: [0.0, 1.0, 0.0],
            uv: [(x + 2.0) / 4.0, (z + 2.0) / 4.0],
            tangent: [1.0, 0.0, 0.0, 1.0],
            color: [1.0; 4],
            joints: [0; 4],
            weights: [0.0; 4],
        })
        .collect()
}

fn render(device: &RenderDevice, material: &LabMaterial) -> Vec<u8> {
    let vertices = quad();
    let indices = [0u32, 2, 1, 0, 3, 2];
    let scene = FrameScene {
        width: SIZE,
        height: SIZE,
        eye: [0.0, 3.0, 0.01],
        target: [0.0, 0.0, 0.0],
        fov_y: 1.1,
        near: 0.05,
        far: 50.0,
        depth_prepass: false,
        directional_shadows: false,
        ibl: false,
        exposure_ev: 0.0,
        ambient_lux: 0.0,
        double_sided: true,
        post: None,
        fog: FogSettings::default(),
        directional: DirectionalLightUniform::new([0.0, -1.0, 0.0], [1.0, 1.0, 1.0], 1.0),
        local_lights: &[],
        quality: FrameQuality::LAB,
        meshes: vec![FrameMesh {
            is_static: false,
            mesh_key: 1,
            material_key: 1,
            object_key: 1,
            vertices: &vertices,
            indices: &indices,
            material,
            model: regia_core::glam::Mat4::IDENTITY.to_cols_array_2d(),
            joints: &[],
            receiver_layer: 0,
            shadow: regia_render::ShadowCast::All,
            uv1: &[],
            lod_dither: 0.0,
        }],
    };
    FrameRenderer::new()
        .render_offscreen(device, &scene)
        .unwrap_or_else(|err| panic!("frame: {err}"))
        .pixels
}

/// Mean (r, g, b) of the frame.
fn mean_rgb(pixels: &[u8]) -> [f64; 3] {
    let mut sum = [0.0f64; 3];
    let n = pixels.len() / 4;
    for p in pixels.as_chunks::<4>().0 {
        for c in 0..3 {
            sum[c] += f64::from(p[c]);
        }
    }
    sum.map(|s| s / n.max(1) as f64)
}

#[test]
fn an_engine_device_draws_the_bc_map_not_the_rgba8_fallback() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    if !device
        .adapter
        .features()
        .contains(wgpu::Features::TEXTURE_COMPRESSION_BC)
    {
        eprintln!("skip: the adapter has no BC texture compression");
        return;
    }
    // One 4×4 BC1 block, solid pure red: colour0 = RGB565 0xF800 > colour1 = 0, every index 0.
    let red_block = vec![0x00, 0xF8, 0x00, 0x00, 0, 0, 0, 0];
    let map = CompressedTexture {
        format: wgpu::TextureFormat::Bc1RgbaUnormSrgb,
        width: 4,
        height: 4,
        levels: vec![red_block.into()],
        normal_layout: regia_render::NormalLayout::Xyz,
        mip_stream: None,
    };
    let material = LabMaterial {
        albedo: None,
        roughness: 0.8,
        metallic: 0.0,
        compressed: Some(Arc::new(CompressedMaps {
            albedo: Some(map),
            ..CompressedMaps::default()
        })),
        ..LabMaterial::default()
    };
    let [r, g, b] = mean_rgb(&render(&device, &material));
    // The fallback (no BC on the device) samples the white default and prints grey.
    assert!(
        r > 2.0 * g.max(b) + 10.0,
        "the frame drew the BC1 red map (mean rgb {r:.0} {g:.0} {b:.0}); a gray frame is the RGBA8 fallback"
    );
}

/// The phone path (ADR-1749): the Android cook writes ASTC, and the arena APK has no textures, so
/// `cargo xtask android-pass` cannot see a map drawn. Built for aarch64 and run on the phone
/// (`cargo ndk -t arm64-v8a test -p regia_render --test device_compression --no-run`, then the
/// binary from `/data/local/tmp`); it skips on an adapter without ASTC.
#[test]
fn an_engine_device_draws_the_astc_map_not_the_rgba8_fallback() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    if !device
        .adapter
        .features()
        .contains(wgpu::Features::TEXTURE_COMPRESSION_ASTC)
    {
        eprintln!("skip: the adapter has no ASTC texture compression");
        return;
    }
    // One ASTC 4×4 void-extent block (Khronos Data Format Specification, ASTC "void-extent
    // blocks"): bits 0-8 = 0x1FC, bit 9 = 0 (LDR), bits 10-11 = 1, the extent all ones (no
    // extent), then R, G, B, A as UNORM16: pure red, opaque.
    let red_block = vec![
        0xFC, 0xFD, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00, 0x00, 0x00, 0x00, 0xFF, 0xFF,
    ];
    let map = CompressedTexture {
        format: wgpu::TextureFormat::Astc {
            block: wgpu::AstcBlock::B4x4,
            channel: wgpu::AstcChannel::UnormSrgb,
        },
        width: 4,
        height: 4,
        levels: vec![red_block.into()],
        normal_layout: regia_render::NormalLayout::Xyz,
        mip_stream: None,
    };
    let material = LabMaterial {
        albedo: None,
        roughness: 0.8,
        metallic: 0.0,
        compressed: Some(Arc::new(CompressedMaps {
            albedo: Some(map),
            ..CompressedMaps::default()
        })),
        ..LabMaterial::default()
    };
    let [r, g, b] = mean_rgb(&render(&device, &material));
    assert!(
        r > 2.0 * g.max(b) + 10.0,
        "the frame drew the ASTC red map (mean rgb {r:.0} {g:.0} {b:.0}); a gray frame is the RGBA8 fallback"
    );
}

/// A material whose only map is one solid 4×4 block of `format`.
fn solid_block_material(format: wgpu::TextureFormat, block: Vec<u8>) -> LabMaterial {
    LabMaterial {
        albedo: None,
        roughness: 0.8,
        metallic: 0.0,
        compressed: Some(Arc::new(CompressedMaps {
            albedo: Some(CompressedTexture {
                format,
                width: 4,
                height: 4,
                levels: vec![block.into()],
                normal_layout: regia_render::NormalLayout::Xyz,
                mip_stream: None,
            }),
            ..CompressedMaps::default()
        })),
        ..LabMaterial::default()
    }
}

/// The three families' red blocks: BC1, an ASTC void-extent, an ETC2 individual-mode block
/// (base colours 0xF, 0, 0; modifier +2).
fn red_blocks() -> [(wgpu::TextureFormat, Vec<u8>); 3] {
    [
        (
            wgpu::TextureFormat::Bc1RgbaUnormSrgb,
            vec![0x00, 0xF8, 0x00, 0x00, 0, 0, 0, 0],
        ),
        (
            wgpu::TextureFormat::Astc {
                block: wgpu::AstcBlock::B4x4,
                channel: wgpu::AstcChannel::UnormSrgb,
            },
            vec![
                0xFC, 0xFD, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00, 0x00, 0x00, 0x00, 0xFF,
                0xFF,
            ],
        ),
        (
            wgpu::TextureFormat::Etc2Rgb8UnormSrgb,
            vec![0xFF, 0, 0, 0, 0, 0, 0, 0],
        ),
    ]
}

/// The loader's choice end to end (ADR-2063): on a device clamped to a profile that lacks a family
/// (Pascal: no ASTC or ETC2; Mobile: no BC) the frame draws the map through the CPU decode, on one
/// that has it through the blocks, and `texture_path` names which. Either way the frame shows the
/// map's red, not the white default a missing map samples, and the two paths agree within a few
/// levels. On lavapipe (BC only) BC takes both paths and ASTC and ETC2 always decode; on a phone
/// (built as the ASTC test above says) ASTC and ETC2 take both paths and BC always decodes.
#[test]
fn a_frame_draws_a_map_natively_or_decoded_by_the_adapter_features() {
    use regia_render::compressed_texture::{TexturePath, texture_path};
    use regia_render::minspec::MinspecProfile;
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut frames: Vec<(wgpu::TextureFormat, TexturePath, [f64; 3])> = Vec::new();
    for profile in [MinspecProfile::Pascal, MinspecProfile::Mobile] {
        let device = RenderDevice::headless_with_profile(profile)
            .unwrap_or_else(|err| panic!("{profile:?} device: {err}"));
        for (format, block) in red_blocks() {
            let path = texture_path(format, device.device.features());
            assert_ne!(path, TexturePath::Unbound, "{format:?} has a decoder");
            let [r, g, b] = mean_rgb(&render(&device, &solid_block_material(format, block)));
            assert!(
                r > 2.0 * g.max(b) + 10.0,
                "{profile:?} {format:?} ({path:?}) drew the red map (mean rgb {r:.0} {g:.0} {b:.0})"
            );
            frames.push((format, path, [r, g, b]));
        }
    }
    // Pascal lacks ASTC and ETC2 and Mobile lacks BC whatever the adapter has, so each family took
    // the decode at least once.
    for (format, _) in red_blocks() {
        assert!(
            frames
                .iter()
                .any(|(f, path, _)| *f == format && *path == TexturePath::CpuDecode),
            "{format:?} never decoded: {frames:?}"
        );
    }
    // Where the adapter has the family too, both paths drew it: the same red.
    for (format, path, rgb) in &frames {
        for (_, _, other) in frames.iter().filter(|(f, p, _)| f == format && p != path) {
            let delta = rgb
                .iter()
                .zip(other)
                .map(|(a, b)| (a - b).abs())
                .fold(0.0f64, f64::max);
            assert!(delta < 4.0, "{format:?}: decoded and native differ by {delta:.1}");
        }
    }
}

/// A 2D KTX2 file of `format` holding `levels` (level 0 first, stored in that order), no
/// supercompression.
fn ktx2_file(format: ktx2::Format, width: u32, height: u32, levels: &[Vec<u8>]) -> Vec<u8> {
    use ktx2::dfd::{Basic, Block};
    use ktx2::{Header, Index, LevelIndex};
    let (basic, type_size) = Basic::from_format(format).expect("dfd");
    let dfd_body = Block::Basic(basic).to_vec();
    let dfd_total_len = 4u32 + dfd_body.len() as u32;
    let dfd_offset = Header::LENGTH + levels.len() * LevelIndex::LENGTH;
    let data_offset = dfd_offset + dfd_total_len as usize;
    let mut at = data_offset as u64;
    let index: Vec<LevelIndex> = levels
        .iter()
        .map(|level| {
            let entry = LevelIndex {
                byte_offset: at,
                byte_length: level.len() as u64,
                uncompressed_byte_length: level.len() as u64,
            };
            at += level.len() as u64;
            entry
        })
        .collect();
    let header = Header {
        format: Some(format),
        type_size,
        pixel_width: width,
        pixel_height: height,
        pixel_depth: 0,
        layer_count: 0,
        face_count: 1,
        level_count: levels.len() as u32,
        supercompression_scheme: None,
        index: Index {
            dfd_byte_offset: dfd_offset as u32,
            dfd_byte_length: dfd_total_len,
            kvd_byte_offset: data_offset as u32,
            kvd_byte_length: 0,
            sgd_byte_offset: 0,
            sgd_byte_length: 0,
        },
    };
    let mut out = Vec::new();
    out.extend_from_slice(&header.as_bytes());
    for level in &index {
        out.extend_from_slice(&level.as_bytes());
    }
    out.extend_from_slice(&dfd_total_len.to_le_bytes());
    out.extend_from_slice(&dfd_body);
    for level in levels {
        out.extend_from_slice(level);
    }
    out
}

/// A material whose only map is `map`, in the base color slot.
fn map_material(map: CompressedTexture, alpha_mask: bool) -> LabMaterial {
    LabMaterial {
        albedo: None,
        roughness: 0.8,
        metallic: 0.0,
        alpha_mode: if alpha_mask {
            regia_render::ALPHA_MASK
        } else {
            regia_render::ALPHA_OPAQUE
        },
        alpha_cutoff: 0.5,
        compressed: Some(Arc::new(CompressedMaps {
            albedo: Some(map),
            ..CompressedMaps::default()
        })),
        ..LabMaterial::default()
    }
}

/// [`render`] looking straight down from `height` above the quad.
fn render_from(device: &RenderDevice, material: &LabMaterial, height: f32) -> Vec<u8> {
    let vertices = quad();
    let indices = [0u32, 2, 1, 0, 3, 2];
    let scene = FrameScene {
        width: SIZE,
        height: SIZE,
        eye: [0.0, height, 0.001],
        target: [0.0, 0.0, 0.0],
        fov_y: 1.1,
        near: 0.05,
        far: 50.0,
        depth_prepass: false,
        directional_shadows: false,
        ibl: false,
        exposure_ev: 0.0,
        ambient_lux: 0.0,
        double_sided: true,
        post: None,
        fog: FogSettings::default(),
        directional: DirectionalLightUniform::new([0.0, -1.0, 0.0], [1.0, 1.0, 1.0], 1.0),
        local_lights: &[],
        quality: FrameQuality::LAB,
        meshes: vec![FrameMesh {
            is_static: false,
            mesh_key: 1,
            material_key: 1,
            object_key: 1,
            vertices: &vertices,
            indices: &indices,
            material,
            model: regia_core::glam::Mat4::IDENTITY.to_cols_array_2d(),
            joints: &[],
            receiver_layer: 0,
            shadow: regia_render::ShadowCast::All,
            uv1: &[],
            lod_dither: 0.0,
        }],
    };
    FrameRenderer::new()
        .render_offscreen(device, &scene)
        .unwrap_or_else(|err| panic!("frame: {err}"))
        .pixels
}

/// Mean (r, g, b) of the frame's central 4×4 pixels.
fn center_rgb(pixels: &[u8]) -> [f64; 3] {
    let mut sum = [0.0f64; 3];
    let half = SIZE / 2;
    for y in half - 2..half + 2 {
        for x in half - 2..half + 2 {
            let at = ((y * SIZE + x) * 4) as usize;
            for c in 0..3 {
                sum[c] += f64::from(pixels[at + c]);
            }
        }
    }
    sum.map(|s| s / 16.0)
}

/// A 4-level RGBA8 KTX2 chain whose levels are red, green, blue and white keeps its own levels:
/// close up the frame samples level 0 (red), and from the height where one pixel covers four
/// level-0 texels (LOD 2) it samples level 2 (blue). The texture is 64 texels across the 4 m quad
/// (16 a meter); looking straight down with a vertical field of view of 1.1 rad over 32 pixels, a
/// pixel spans `2 h tan(0.55) / 32` m, so LOD 2 (4 texels a pixel) is at `h = 4 / (16 · 2 ·
/// tan(0.55) / 32) ≈ 6.53 m`.
#[test]
fn an_rgba8_ktx2_mip_chain_samples_the_level_its_distance_selects() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let colors: [[u8; 4]; 4] = [
        [255, 0, 0, 255],
        [0, 255, 0, 255],
        [0, 0, 255, 255],
        [255, 255, 255, 255],
    ];
    let levels: Vec<Vec<u8>> = colors
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let edge = 64usize >> i;
            c.repeat(edge * edge)
        })
        .collect();
    let file = ktx2_file(ktx2::Format::R8G8B8A8_SRGB, 64, 64, &levels);
    let map = CompressedTexture::from_ktx2(&file).unwrap_or_else(|err| panic!("rgba8 ktx2: {err}"));
    assert_eq!(map.levels.len(), 4);
    let material = map_material(map, false);
    let device = device();
    let lod2_height = 4.0 / (16.0 * 2.0 * 0.55f32.tan() / SIZE as f32);
    let [r, g, b] = center_rgb(&render_from(&device, &material, 1.0));
    assert!(
        r > 2.0 * g.max(b) + 10.0,
        "close up the frame samples level 0 (red): center rgb {r:.0} {g:.0} {b:.0}"
    );
    let [r, g, b] = center_rgb(&render_from(&device, &material, lod2_height));
    assert!(
        b > 2.0 * r.max(g) + 10.0,
        "at {lod2_height:.2} m the frame samples level 2 (blue): center rgb {r:.0} {g:.0} {b:.0}"
    );
}

/// An 8×8 BC2 level (four blocks): colors blue (c0 = 0x001F) and red (c1 = 0xF800), so `c0 <=
/// c1` (BC2 still uses the four-color palette), every index and every alpha nibble in turn.
fn bc2_level() -> Vec<u8> {
    let mut level = Vec::new();
    for block in 0..4u8 {
        let mut alpha = 0u64;
        for t in 0..16u64 {
            // 0, 15, 8, 1 and back, shifted per block: below, above and near the 0.5 cutoff.
            let nibble = [0u64, 15, 8, 1][((t + u64::from(block)) % 4) as usize];
            alpha |= nibble << (4 * t);
        }
        level.extend_from_slice(&alpha.to_le_bytes());
        level.extend_from_slice(&[0x1F, 0x00, 0x00, 0xF8]);
        let indices: u32 = (0..16)
            .map(|t: u32| ((t / 2 + u32::from(block)) % 4) << (2 * t))
            .sum();
        level.extend_from_slice(&indices.to_le_bytes());
    }
    level
}

/// [`bc2_level`] decoded by hand from the S3TC definition: four colors (`c0`, `c1`, `(2 c0 +
/// c1) / 3`, `(c0 + 2 c1) / 3`) and alpha = nibble × 17.
fn bc2_reference() -> Vec<u8> {
    let palette = [[0u8, 0, 255], [255, 0, 0], [85, 0, 170], [170, 0, 85]];
    let mut rgba = vec![0u8; 8 * 8 * 4];
    for block in 0..4u32 {
        let (bx, by) = (block % 2, block / 2);
        for t in 0..16u32 {
            let nibble = [0u8, 15, 8, 1][((t + block) % 4) as usize];
            let index = ((t / 2 + block) % 4) as usize;
            let (x, y) = (bx * 4 + t % 4, by * 4 + t / 4);
            let at = ((y * 8 + x) * 4) as usize;
            rgba[at..at + 3].copy_from_slice(&palette[index]);
            rgba[at + 3] = nibble * 17;
        }
    }
    rgba
}

/// A BC2 KTX2 map draws on a device with BC (the blocks as they are) and on one without (the CPU
/// decode), and both frames match, within 1/255 in every channel of every pixel, the frame drawn
/// from the hand-decoded RGBA8 reference. The map is alpha-masked so the explicit alpha shows.
#[test]
fn a_bc2_ktx2_map_draws_natively_and_decoded_like_the_reference() {
    use regia_render::compressed_texture::{TexturePath, texture_path};
    use regia_render::minspec::MinspecProfile;
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let file = ktx2_file(ktx2::Format::BC2_SRGB_BLOCK, 8, 8, &[bc2_level()]);
    let bc2 = CompressedTexture::from_ktx2(&file).unwrap_or_else(|err| panic!("bc2 ktx2: {err}"));
    assert_eq!(bc2.format, wgpu::TextureFormat::Bc2RgbaUnormSrgb);
    let reference = CompressedTexture {
        format: wgpu::TextureFormat::Rgba8UnormSrgb,
        width: 8,
        height: 8,
        levels: vec![bc2_reference().into()],
        normal_layout: regia_render::NormalLayout::Xyz,
        mip_stream: None,
    };
    let mut paths = Vec::new();
    for profile in [MinspecProfile::Pascal, MinspecProfile::Mobile] {
        let device = RenderDevice::headless_with_profile(profile)
            .unwrap_or_else(|err| panic!("{profile:?} device: {err}"));
        let path = texture_path(bc2.format, device.device.features());
        assert_ne!(path, TexturePath::Unbound, "{profile:?}: BC2 has a CPU decoder");
        let want = render(&device, &map_material(reference.clone(), true));
        let got = render(&device, &map_material(bc2.clone(), true));
        let worst = want
            .iter()
            .zip(&got)
            .map(|(a, b)| a.abs_diff(*b))
            .max()
            .unwrap_or(0);
        assert!(
            worst <= 1,
            "{profile:?} ({path:?}): the BC2 frame differs from the reference by {worst}/255"
        );
        // The mask keeps some texels and drops others: the frame is not one flat color.
        let distinct: std::collections::HashSet<&[u8]> = got.chunks(4).collect();
        assert!(
            distinct.len() > 4,
            "{profile:?}: the frame is nearly flat ({} colors)",
            distinct.len()
        );
        paths.push(path);
    }
    // Mobile lacks BC whatever the adapter has; Pascal draws the blocks where the adapter has BC.
    assert_eq!(paths[1], TexturePath::CpuDecode);
    eprintln!("bc2 paths: Pascal {:?}, Mobile {:?}", paths[0], paths[1]);
}
