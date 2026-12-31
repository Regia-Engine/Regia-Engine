// SPDX-License-Identifier: MPL-2.0
//! GPU channel packing and texture effects (ADR-16020): the GPU and CPU packs of one recipe are the
//! same bytes, a machine without an adapter writes the same file on the CPU, several effects on one
//! source share one upload, and a chain of effects stays on the GPU.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use image::ImageEncoder;
use regia_asset_pipeline::texture_gpu::{
    BoxBlur, ChannelMask, EffectOutput, Levels, SourceImage, TextureBackend, TextureBackendChoice,
    TextureEffect, TextureEncoding, TextureProcessor, export_effects, export_texpack,
};
use regia_asset_pipeline::texture_pack::{pack_rgba8, pack_rgba8_with};
use regia_render::{RenderDevice, RenderError};

/// A deterministic image whose four channels take every byte value in an unrelated order.
fn noise(width: u32, height: u32, seed: u32) -> Vec<u8> {
    let mut state = seed | 1;
    (0..width as usize * height as usize * 4)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            (state >> 11) as u8
        })
        .collect()
}

fn write_png(path: &Path, width: u32, height: u32, rgba: &[u8]) {
    let mut out = Vec::new();
    image::codecs::png::PngEncoder::new(&mut out)
        .write_image(rgba, width, height, image::ExtendedColorType::Rgba8)
        .expect("png encode");
    std::fs::write(path, out).expect("png");
}

/// An ORM recipe: occlusion from a luma, roughness from an inverted gloss map of another size,
/// metalness from a channel of the occlusion file, constant alpha.
const RECIPE: &str = r#"(
    format_version: 1,
    sources: { "ao": "rock_ao.png", "gloss": "rock_gloss.png" },
    r: Source(source: "ao", channel: "luma"),
    g: Source(source: "gloss", channel: "g", invert: true),
    b: Source(source: "ao", channel: "b"),
    a: Constant(1.0),
)"#;

fn write_fixture(root: &Path) -> PathBuf {
    std::fs::create_dir_all(root).expect("root");
    write_png(&root.join("rock_ao.png"), 67, 41, &noise(67, 41, 7));
    write_png(&root.join("rock_gloss.png"), 32, 20, &noise(32, 20, 99));
    let recipe = root.join("rock.texpack.ron");
    std::fs::write(&recipe, RECIPE).expect("recipe");
    recipe
}

fn gpu() -> TextureProcessor {
    let device = RenderDevice::shared_headless().expect("a GPU or software adapter");
    TextureProcessor::with_device(&device, TextureBackendChoice::Gpu)
}

#[test]
fn the_gpu_and_cpu_orm_packs_are_the_same_bytes() {
    let root = regia_test_utils::unique_temp_dir("texture-gpu-pack-parity");
    let recipe = write_fixture(&root);
    let reference = pack_rgba8(&recipe).expect("cpu pack");

    let processor = gpu();
    let (packed, backend) = pack_rgba8_with(&recipe, &processor).expect("gpu pack");
    assert_eq!(backend, TextureBackend::Gpu);
    assert_eq!((packed.width, packed.height), (67, 41));
    assert!(packed == reference, "the GPU pack differs from the CPU pack");
    assert_eq!(
        processor.stats().readbacks,
        1,
        "only the packed result is read back"
    );
}

#[test]
fn the_gpu_orm_pack_of_separate_maps_matches_the_gltf_pack() {
    let (w, h) = (33, 19);
    let occlusion = noise(w, h, 3);
    let metallic_roughness = noise(w, h, 5);
    let source = |px: &[u8]| SourceImage::new(w, h, px.to_vec()).expect("source");
    let (ao, mr) = (source(&occlusion), source(&metallic_roughness));
    let processor = gpu();
    for (ao, mr) in [(Some(&ao), Some(&mr)), (None, Some(&mr)), (Some(&ao), None)] {
        let want = regia_asset_pipeline::pack_orm_rgba8(w, h, ao.map(|s| s.rgba8()), mr.map(|s| s.rgba8()));
        let got = processor.pack_orm(ao, mr).expect("gpu orm");
        assert_eq!(got.backend, TextureBackend::Gpu);
        assert!(got.rgba8 == want, "ORM pack differs");
    }
    assert_eq!(
        processor.stats().uploads,
        2,
        "each map uploads once over the three packs"
    );
}

#[test]
fn without_an_adapter_the_cpu_writes_the_same_file() {
    let root = regia_test_utils::unique_temp_dir("texture-gpu-pack-no-adapter");
    let recipe = write_fixture(&root);
    let on_gpu = export_texpack(&recipe, &root.join("gpu.png"), &gpu()).expect("gpu export");
    assert_eq!(on_gpu.backend, TextureBackend::Gpu);

    let absent = || Err(RenderError::GpuSelection("no adapter in this test".into()));
    let processor = TextureProcessor::open_with(TextureBackendChoice::Auto, absent).expect("auto falls back");
    let on_cpu = export_texpack(&recipe, &root.join("cpu.png"), &processor).expect("cpu export");
    assert_eq!(on_cpu.backend, TextureBackend::Cpu);
    assert!(
        processor
            .fallback()
            .expect("a reason")
            .contains("no adapter in this test")
    );
    let read = |name: &str| std::fs::read(root.join(name)).expect("png");
    assert!(read("gpu.png") == read("cpu.png"), "the two files differ");

    let error = TextureProcessor::open_with(TextureBackendChoice::Gpu, absent)
        .err()
        .expect("an explicit GPU request does not fall back");
    assert_eq!(error.code(), "texture_gpu_no_adapter");
}

/// Names the fixture directory for [`packs_with_no_vulkan_driver`].
#[cfg(target_os = "linux")]
const CHILD_DIR: &str = "REGIA_TEST_TEXTURE_GPU_NO_DRIVER_DIR";

/// Run by [`a_process_with_no_vulkan_driver_packs_on_the_cpu`] with no Vulkan driver to load.
#[cfg(target_os = "linux")]
#[test]
fn packs_with_no_vulkan_driver() {
    let Some(root) = std::env::var_os(CHILD_DIR).map(PathBuf::from) else {
        return;
    };
    let processor = TextureProcessor::open(TextureBackendChoice::Auto).expect("auto falls back");
    let export = export_texpack(
        &root.join("rock.texpack.ron"),
        &root.join("child.png"),
        &processor,
    )
    .expect("export");
    assert_eq!(export.backend, TextureBackend::Cpu);
    assert!(processor.fallback().expect("a reason").contains("adapter"));
}

#[cfg(target_os = "linux")]
#[test]
fn a_process_with_no_vulkan_driver_packs_on_the_cpu() {
    let root = regia_test_utils::unique_temp_dir("texture-gpu-pack-no-driver");
    let recipe = write_fixture(&root);
    export_texpack(&recipe, &root.join("gpu.png"), &gpu()).expect("gpu export");
    let missing = root.join("no-such-icd.json");
    let out = std::process::Command::new(std::env::current_exe().expect("test binary"))
        .args(["--exact", "packs_with_no_vulkan_driver", "--nocapture"])
        .env(CHILD_DIR, &root)
        .env("VK_ICD_FILENAMES", &missing)
        .env("VK_DRIVER_FILES", &missing)
        // A card run sets this to make a missing adapter a panic; the child has none on purpose.
        .env("REGIA_REQUIRE_ADAPTER", "0")
        .output()
        .expect("child");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let read = |name: &str| std::fs::read(root.join(name)).expect("png");
    assert!(read("gpu.png") == read("child.png"), "the two files differ");
}

fn invert() -> TextureEffect {
    TextureEffect::Invert {
        channels: ChannelMask::RGB,
    }
}

fn levels() -> TextureEffect {
    TextureEffect::Levels(Levels {
        in_black: 0.1,
        in_white: 0.8,
        out_black: 1.0,
        out_white: 0.2,
        channels: ChannelMask::RGB,
    })
}

fn blur() -> TextureEffect {
    TextureEffect::BoxBlur(BoxBlur {
        radius: 3,
        wrap: true,
    })
}

#[test]
fn three_effects_on_one_source_upload_it_once() {
    let root = regia_test_utils::unique_temp_dir("texture-gpu-effects-upload");
    std::fs::create_dir_all(&root).expect("root");
    let source = root.join("height.png");
    write_png(&source, 48, 30, &noise(48, 30, 21));
    let outputs: Vec<EffectOutput> = [("a", invert()), ("b", levels()), ("c", blur())]
        .into_iter()
        .map(|(name, effect)| EffectOutput {
            out: root.join(format!("{name}.png")),
            effects: vec![effect],
            encoding: TextureEncoding::Linear,
        })
        .collect();
    let processor = gpu();
    export_effects(&source, TextureEncoding::Linear, &outputs, &processor).expect("effects");
    let stats = processor.stats();
    assert_eq!(stats.uploads, 1, "one converted upload: {stats:?}");
    assert_eq!(
        stats.uploads_shared, 2,
        "the other two effects reuse it: {stats:?}"
    );
    assert_eq!(stats.readbacks, 3, "one per written file: {stats:?}");

    for output in &outputs {
        let got = std::fs::read(&output.out).expect("gpu file");
        export_effects(
            &source,
            TextureEncoding::Linear,
            std::slice::from_ref(output),
            &TextureProcessor::cpu(),
        )
        .expect("cpu effects");
        assert!(
            got == std::fs::read(&output.out).expect("cpu file"),
            "{:?}",
            output.effects
        );
    }
}

#[test]
fn a_two_effect_chain_does_no_readback() {
    let source: Arc<SourceImage> = SourceImage::new(40, 24, noise(40, 24, 11)).expect("source");
    let processor = gpu();
    let image = processor
        .apply(&source, TextureEncoding::Srgb, &[levels(), blur()])
        .expect("chain");
    assert_eq!(image.backend(), TextureBackend::Gpu);
    let stats = processor.stats();
    assert_eq!(
        (stats.uploads, stats.readbacks, stats.readback_bytes),
        (1, 0, 0),
        "{stats:?}"
    );

    let got = processor.read(&image, TextureEncoding::Srgb).expect("read");
    assert_eq!(
        processor.stats().readbacks,
        1,
        "reading the result is the only readback"
    );
    let cpu = TextureProcessor::cpu();
    let image = cpu
        .apply(&source, TextureEncoding::Srgb, &[levels(), blur()])
        .expect("cpu chain");
    let want = cpu.read(&image, TextureEncoding::Srgb).expect("cpu read");
    assert!(
        got.rgba8 == want.rgba8,
        "the GPU chain differs from the CPU chain"
    );
}
